use crate::{
    fs::vfs::{file::PollEvents, File},
    net::{socket::Socket, SaFamily},
    sync::mutex::SpinNoIrqLock,
    syscall::{net::SocketType, SysError},
    task::fs::FdInfo,
    utils::{get_waker, RingBuffer},
};
use alloc::{collections::vec_deque::VecDeque, sync::Arc, vec::Vec};
use core::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};
use spin::Mutex;

#[cfg(feature = "field_trace")]
static SOCAT_SOCKETPAIR_POLL_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Linux `struct ucred` carried by `SCM_CREDENTIALS`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketCredentials {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// One ancillary-data record attached to the first byte of a stream write.
/// File descriptions, rather than integer descriptor numbers, cross the
/// socket boundary; recvmsg installs fresh numbers in the receiving table.
#[derive(Clone)]
pub struct SocketAncillary {
    pub rights: Vec<FdInfo>,
    pub credentials: Option<SocketCredentials>,
}

impl SocketAncillary {
    pub fn is_empty(&self) -> bool {
        self.rights.is_empty() && self.credentials.is_none()
    }
}

struct QueuedAncillary {
    /// Bytes already queued ahead of the byte carrying this control record.
    bytes_before: usize,
    value: SocketAncillary,
}

/// 把 waker 登记进等待队列。
///
/// ★ [git OOM 修复·net_outbound 门控] 出站特性下先以 `will_wake` 去重，
///   防止 select/poll 高频轮询令 VecDeque 无界膨胀；默认路径行为不变（无条件入队）。
#[inline]
fn enqueue_waker(slot: &Mutex<VecDeque<Waker>>, waker: &Waker) {
    let mut queue = slot.lock();
    // ★ 去重改为【无条件】:recv/send 的重试循环 + 抢占虚假唤醒会让同一任务反复 re-poll 就绪 future、
    //   反复登记同一 waker;不去重则两次数据事件之间队列无界膨胀(原仅 net_outbound 下防 select 轮询,
    //   现所有构建同样需要)。队列在每次数据/空间事件时被 drain 清空,常态极短,线性扫描代价可忽略。
    if queue.iter().any(|w| w.will_wake(waker)) {
        return;
    }
    queue.push_back(waker.clone());
}

/// 逐个弹出并唤醒队列中的全部 waker，直至清空。
#[inline]
fn drain_and_wake(slot: &Mutex<VecDeque<Waker>>) {
    while let Some(w) = slot.lock().pop_front() {
        w.wake();
    }
}
// ★[借鉴·Chronix] 下 17 行沿用自 Chronix:os/src/net/socketpair.rs

pub struct BufferEndpoint {
    buffer: Mutex<RingBuffer>,
    read_wakers: Mutex<VecDeque<Waker>>,
    write_wakers: Mutex<VecDeque<Waker>>,
    ancillary: VecDeque<QueuedAncillary>,
}

impl BufferEndpoint {
    pub fn new(capacity: usize) -> Self {
        Self {
            buffer: Mutex::new(RingBuffer::new(capacity)),
            read_wakers: Mutex::new(VecDeque::new()),
            write_wakers: Mutex::new(VecDeque::new()),
            ancillary: VecDeque::new(),
        }
    }
}
/// socketpair 两端共享的元信息，统管正反两条方向上的数据缓冲。
pub struct SocketPairMeta {
    // 数据流向：end1 写、end2 读
    end1: BufferEndpoint,
    // 数据流向：end2 写、end1 读
    end2: BufferEndpoint,
    // shutdown(2) 是半关闭：读、写方向必须独立记录。
    // close(2) 的最后一个引用离开时同时关闭两个方向。
    end1_read_shutdown: bool,
    end1_write_shutdown: bool,
    end2_read_shutdown: bool,
    end2_write_shutdown: bool,
    end1_passcred: bool,
    end2_passcred: bool,
}

/// socketpair 背后的共享实体，定位上类比 PipeInode。
pub struct SocketPairInternal {
    meta: SpinNoIrqLock<SocketPairMeta>,
}

impl SocketPairInternal {
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            meta: SpinNoIrqLock::new(SocketPairMeta {
                end1: BufferEndpoint::new(capacity),
                end2: BufferEndpoint::new(capacity),
                end1_read_shutdown: false,
                end1_write_shutdown: false,
                end2_read_shutdown: false,
                end2_write_shutdown: false,
                end1_passcred: false,
                end2_passcred: false,
            }),
        })
    }
}

// 等待 socketpair 变为可读状态的 Future
// ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/net/socketpair.rs
pub struct SocketPairReadFuture {
    internal: Arc<SocketPairInternal>,
    is_first_end: bool,
    registered: Option<Waker>,
}

impl SocketPairReadFuture {
    pub fn new(internal: Arc<SocketPairInternal>, is_first_end: bool) -> Self {
        Self {
            internal,
            is_first_end,
            registered: None,
        }
    }
}

// --- 读方向就绪轮询 ---
impl Future for SocketPairReadFuture {
    type Output = PollEvents;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let internal = this.internal.clone();
        let shared = internal.meta.lock();
        // end1 持有者读 end2 流，反之亦然。本端 SHUT_RD 或
        // 对端 SHUT_WR/close 都会使空缓冲后的读变成 EOF。
        let source = if this.is_first_end {
            &shared.end2
        } else {
            &shared.end1
        };
        let read_shutdown = if this.is_first_end {
            shared.end1_read_shutdown
        } else {
            shared.end2_read_shutdown
        };
        let writer_left = if this.is_first_end {
            shared.end2_write_shutdown
        } else {
            shared.end1_write_shutdown
        };

        if let Some(old) = this.registered.take() {
            source
                .read_wakers
                .lock()
                .retain(|queued| !queued.will_wake(&old));
        }

        // 缓冲锁需贯穿整个 poll（含 waker 登记），以与发送侧串行。
        let data = source.buffer.lock();
        if read_shutdown {
            return Poll::Ready(PollEvents::HUP);
        }
        if !data.is_empty() {
            return Poll::Ready(PollEvents::IN);
        }
        if writer_left {
            // 缓冲已空且写入端不复存在，上报 HUP
            return Poll::Ready(PollEvents::HUP);
        }
        // 暂无数据但对端尚在，挂上 waker 进入等待
        enqueue_waker(&source.read_wakers, cx.waker());
        this.registered = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for SocketPairReadFuture {
    fn drop(&mut self) {
        if let Some(registered) = self.registered.take() {
            let mut shared = self.internal.meta.lock();
            let source = if self.is_first_end {
                &shared.end2
            } else {
                &shared.end1
            };
            source
                .read_wakers
                .lock()
                .retain(|queued| !queued.will_wake(&registered));
        }
    }
}

// --- 写方向就绪轮询 ---
// ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/net/socketpair.rs
pub struct SocketPairWriteFuture {
    internal: Arc<SocketPairInternal>,
    is_first_end: bool,
    registered: Option<Waker>,
}

impl SocketPairWriteFuture {
    pub fn new(internal: Arc<SocketPairInternal>, is_first_end: bool) -> Self {
        Self {
            internal,
            is_first_end,
            registered: None,
        }
    }
}

impl Future for SocketPairWriteFuture {
    type Output = PollEvents;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let internal = this.internal.clone();
        let shared = internal.meta.lock();
        // 本端 SHUT_WR，或对端 SHUT_RD/close，都使后续写入 EPIPE。
        let sink = if this.is_first_end {
            &shared.end1
        } else {
            &shared.end2
        };
        let write_shutdown = if this.is_first_end {
            shared.end1_write_shutdown
        } else {
            shared.end2_write_shutdown
        };
        let reader_left = if this.is_first_end {
            shared.end2_read_shutdown
        } else {
            shared.end1_read_shutdown
        };

        if let Some(old) = this.registered.take() {
            sink.write_wakers
                .lock()
                .retain(|queued| !queued.will_wake(&old));
        }

        if write_shutdown || reader_left {
            // 读取端已离场，写操作必然 EPIPE，故 poll 返回 ERR
            return Poll::Ready(PollEvents::ERR);
        }

        let data = sink.buffer.lock();
        if !data.is_full() {
            return Poll::Ready(PollEvents::OUT);
        }
        // 缓冲写满而对端尚在，挂上写 waker 等待空位
        enqueue_waker(&sink.write_wakers, cx.waker());
        this.registered = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for SocketPairWriteFuture {
    fn drop(&mut self) {
        if let Some(registered) = self.registered.take() {
            let mut shared = self.internal.meta.lock();
            let sink = if self.is_first_end {
                &shared.end1
            } else {
                &shared.end2
            };
            sink.write_wakers
                .lock()
                .retain(|queued| !queued.will_wake(&registered));
        }
    }
}

// 下方是 socketpair 端点连接对象的实现

pub struct SocketPairConnection {
    pub internal: Arc<SocketPairInternal>,
    pub is_first_end: bool, // 区分当前持有的是 socket1 还是 socket2
    peer_credentials: SocketCredentials,
}

impl SocketPairConnection {
    pub(crate) fn paired(
        capacity: usize,
        first_peer_credentials: SocketCredentials,
        second_peer_credentials: SocketCredentials,
    ) -> (Self, Self) {
        let internal = SocketPairInternal::new(capacity);
        (
            Self {
                internal: internal.clone(),
                is_first_end: true,
                peer_credentials: first_peer_credentials,
            },
            Self {
                internal,
                is_first_end: false,
                peer_credentials: second_peer_credentials,
            },
        )
    }

    pub async fn recv(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        let (got, _discarded_control) = self.recv_with_ancillary(buf).await?;
        Ok(got)
    }

    /// Receive stream bytes together with every control record whose carrier
    /// byte is consumed by this read. Plain read/recv deliberately drops the
    /// returned records, matching Linux's close-on-undelivered-rights rule.
    pub async fn recv_with_ancillary(
        &self,
        buf: &mut [u8],
    ) -> Result<(usize, Vec<SocketAncillary>), SysError> {
        // 对端已挂断且无残留数据 => EOF（0 字节）。
        // ★[信号可打断] 阻塞等对端数据时用 SignalIntrFut 竞争:未屏蔽信号先到则回 EINTR,让卡在
        //   socketpair recv 的进程(hackbench 子进程)可被 SIGTERM/SIGKILL 杀掉并回收。无信号时行为同原 await。
        // ★[SMP 假 EOF 根治] 就绪(IN)与真正取数之间存在放锁窗口,字节可能被并发读者(如 cargo -j8 的
        //   jobserver 令牌管道:多个 rustc helper 同时阻塞读同一 socketpair)抢走。旧实现窗口后读到 0
        //   字节直接 Ok(0)——对 POSIX 语义是【假 EOF】:jobserver helper 把它当"管道已关"永久退出
        //   token 循环 → 该 rustc 再也拿不到并行令牌、coordinator 条件变量永等 → cargo 全树死锁
        //   (buildstorm 0/237)。对齐 pipefs::read 的已验证形态:锁内重读,抢空未关则【重新等待】。
        loop {
            let _ready_ev = crate::task::signal::interruptible_await(SocketPairReadFuture::new(
                self.internal.clone(),
                self.is_first_end,
            ))
            .await
            .map_err(|_| SysError::EINTR)?;
            let mut shared = self.internal.meta.lock();
            // 本端读取的是对端写来的那条缓冲。
            let read_shutdown = if self.is_first_end {
                shared.end1_read_shutdown
            } else {
                shared.end2_read_shutdown
            };
            let writer_left = if self.is_first_end {
                shared.end2_write_shutdown
            } else {
                shared.end1_write_shutdown
            };
            let lane = if self.is_first_end {
                &mut shared.end2
            } else {
                &mut shared.end1
            };
            let mut inbound = lane.buffer.lock();

            if read_shutdown {
                return Ok((0, Vec::new()));
            }

            // HUP is advisory while bytes remain queued.  Linux stream
            // sockets deliver the complete queued prefix before EOF; treating
            // IN|HUP as immediate EOF loses a child's final output when it
            // writes and exits before the peer runs (socat EXEC is a concrete
            // reproducer).  The locked writer_left check below is the
            // authoritative EOF decision after the buffer has been drained.
            let got = inbound.read(buf);
            if got > 0 {
                let mut delivered = Vec::new();
                while lane
                    .ancillary
                    .front()
                    .is_some_and(|record| record.bytes_before < got)
                {
                    delivered.push(lane.ancillary.pop_front().unwrap().value);
                }
                for record in lane.ancillary.iter_mut() {
                    record.bytes_before -= got;
                }
                // 读走数据腾出空间:唤醒【全部】等写者(队列里可能混有 poll/select 的 waker,
                // 只弹一个可能把唤醒名额耗在轮询者身上、真正的写者饿死——与 pipefs 同款 wake-all)。
                drain_and_wake(&lane.write_wakers);
                return Ok((got, delivered));
            }
            if writer_left {
                return Ok((0, Vec::new()));
            }
            // 缓冲被并发读者抢空且对端仍在 → 释放锁,回到循环头重新等下一次可读。
        }
    }

    /// 从本端点把数据发出去（send 实现）
    pub async fn send(&self, buf: &[u8]) -> Result<usize, SysError> {
        self.send_with_ancillary(buf, None).await
    }

    /// Send bytes and atomically attach ancillary state to the first byte
    /// actually committed to the stream. A failed/interrupted write never
    /// leaves a detached descriptor record behind.
    pub async fn send_with_ancillary(
        &self,
        buf: &[u8],
        mut ancillary: Option<SocketAncillary>,
    ) -> Result<usize, SysError> {
        if buf.is_empty() {
            // Linux stream ancillary data needs a carrier byte. Keeping the
            // ownership here makes a zero-byte send a no-op and closes any
            // duplicated descriptions on return.
            return Ok(0);
        }
        // ★[信号可打断] 阻塞等对端腾出空间时可被未屏蔽信号打断→EINTR(卡 socketpair send 亦可被杀)。
        // ★[SMP 零字节写根治] 就绪(OUT)与真正写入之间的放锁窗口里,空位可能被并发写者抢满,旧实现
        //   此时 put=0 直接 Ok(0)——POSIX 对非零长度写绝不返回 0;jobserver 令牌写回若吞成 0 字节,
        //   令牌凭空蒸发,全部 helper 永等 token 即全局死锁。同 recv:锁内重试,抢满未关则重新等空位。
        loop {
            let ready_ev = crate::task::signal::interruptible_await(SocketPairWriteFuture::new(
                self.internal.clone(),
                self.is_first_end,
            ))
            .await
            .map_err(|_| SysError::EINTR)?;

            // 对端读取侧已关 => 管道断裂，EPIPE。
            if ready_ev.contains(PollEvents::ERR) {
                return Err(SysError::EPIPE);
            }

            let mut shared = self.internal.meta.lock();
            // 锁内复核对端存活(就绪与写入之间对端可能刚关闭)。
            let write_shutdown = if self.is_first_end {
                shared.end1_write_shutdown
            } else {
                shared.end2_write_shutdown
            };
            let reader_left = if self.is_first_end {
                shared.end2_read_shutdown
            } else {
                shared.end1_read_shutdown
            };
            if write_shutdown || reader_left {
                return Err(SysError::EPIPE);
            }
            // 本端写入自己的方向缓冲，对端将从同一条缓冲读取。
            let lane = if self.is_first_end {
                &mut shared.end1
            } else {
                &mut shared.end2
            };
            let mut outbound = lane.buffer.lock();

            let queued_before = outbound.len();
            let put = outbound.write(buf);
            if put > 0 {
                if let Some(value) = ancillary.take().filter(|value| !value.is_empty()) {
                    lane.ancillary.push_back(QueuedAncillary {
                        bytes_before: queued_before,
                        value,
                    });
                }
                // 写入新数据:唤醒【全部】等读者(理由同 recv 侧 wake-all)。
                drain_and_wake(&lane.read_wakers);
                return Ok(put);
            }
            // 空位被并发写者抢满且对端仍在 → 释放锁,重新等待可写。
        }
    }

    pub fn set_passcred(&self, enabled: bool) {
        let mut shared = self.internal.meta.lock();
        if self.is_first_end {
            shared.end1_passcred = enabled;
        } else {
            shared.end2_passcred = enabled;
        }
    }

    pub fn peer_wants_credentials(&self) -> bool {
        let shared = self.internal.meta.lock();
        if self.is_first_end {
            shared.end2_passcred
        } else {
            shared.end1_passcred
        }
    }

    pub fn peer_credentials(&self) -> SocketCredentials {
        self.peer_credentials
    }

    /// poll 事件检测实现
    pub async fn poll(&self, events: PollEvents) -> PollEvents {
        let my_waker = get_waker().await;
        let shared = self.internal.meta.lock();

        // 本端读取对端写来的流、写入自身方向流；锁的获取次序必须与历史一致：
        // 先 inbound/outbound 缓冲，再 read/write 等待队列。
        let (rx, tx) = if self.is_first_end {
            (&shared.end2, &shared.end1)
        } else {
            (&shared.end1, &shared.end2)
        };
        let (read_shutdown, peer_write_shutdown, write_shutdown, peer_read_shutdown) =
            if self.is_first_end {
                (
                    shared.end1_read_shutdown,
                    shared.end2_write_shutdown,
                    shared.end1_write_shutdown,
                    shared.end2_read_shutdown,
                )
            } else {
                (
                    shared.end2_read_shutdown,
                    shared.end1_write_shutdown,
                    shared.end2_write_shutdown,
                    shared.end1_read_shutdown,
                )
            };

        let inbound = rx.buffer.lock();
        let outbound = tx.buffer.lock();
        let mut read_q = rx.read_wakers.lock();
        let mut write_q = tx.write_wakers.lock();

        let mut ready_set = PollEvents::empty();
        // Linux socketpair 半关闭语义：对端 SHUT_WR 后，本端读取方向
        // 是“可读 EOF + RDHUP”，不是整条连接 HUP。只有对端读写两半都
        // 关闭时才额外报 HUP。IN/RDHUP 遵循订阅，HUP 则始终上报。
        if read_shutdown {
            ready_set |= PollEvents::HUP;
        } else {
            let eof = peer_write_shutdown && inbound.is_empty();
            if events.contains(PollEvents::IN) && (!inbound.is_empty() || eof) {
                ready_set |= PollEvents::IN;
            }
            if events.contains(PollEvents::RDHUP) && peer_write_shutdown {
                ready_set |= PollEvents::RDHUP;
            }
            if peer_write_shutdown && peer_read_shutdown {
                ready_set |= PollEvents::HUP;
            }
        }
        // 写侧：本端已 SHUT_WR 或对端已 SHUT_RD 则 ERR。
        ready_set |= if write_shutdown || peer_read_shutdown {
            PollEvents::ERR
        } else if events.contains(PollEvents::OUT) && !outbound.is_full() {
            PollEvents::OUT
        } else {
            PollEvents::empty()
        };

        // 关心但尚未就绪的方向上登记 waker。
        // ★ [git OOM 修复·net_outbound 门控] 出站下 will_wake 去重防 select 高频轮询致 VecDeque 无界增长。
        let want_in = events.contains(PollEvents::IN)
            && !ready_set.contains(PollEvents::IN | PollEvents::HUP);
        let want_out = events.contains(PollEvents::OUT)
            && !ready_set.contains(PollEvents::OUT | PollEvents::ERR);

        if want_in {
            let dup = read_q.iter().any(|w| w.will_wake(&my_waker));
            if !dup {
                read_q.push_back(my_waker.clone());
            }
        }
        if want_out {
            let dup = write_q.iter().any(|w| w.will_wake(&my_waker));
            if !dup {
                write_q.push_back(my_waker);
            }
        }

        #[cfg(feature = "field_trace")]
        let probe_snapshot = (
            inbound.len(),
            outbound.len(),
            read_shutdown,
            peer_write_shutdown,
            write_shutdown,
            peer_read_shutdown,
        );
        drop(read_q);
        drop(write_q);
        drop(inbound);
        drop(outbound);
        drop(shared);

        #[cfg(feature = "field_trace")]
        if let Some(task) = crate::task::current_task() {
            let comm = crate::syscall::misc::task_comm_string(task);
            if comm.starts_with("socat") || comm == "cat" {
                let seq = SOCAT_SOCKETPAIR_POLL_SEQ.fetch_add(1, Ordering::Relaxed);
                if seq < 512 {
                    crate::println!(
                        "[SOCAT_SOCKETPAIR_POLL] seq={} tid={} comm={} first={} events={:#x} ready={:#x} in={} out={} rd_shut={} peer_wr_shut={} wr_shut={} peer_rd_shut={}",
                        seq,
                        task.gettid(),
                        comm,
                        self.is_first_end,
                        events.bits(),
                        ready_set.bits(),
                        probe_snapshot.0,
                        probe_snapshot.1,
                        probe_snapshot.2,
                        probe_snapshot.3,
                        probe_snapshot.4,
                        probe_snapshot.5,
                    );
                }
            }
        }

        ready_set
    }

    /// shutdown(2) 的方向语义：0=SHUT_RD，1=SHUT_WR，2=SHUT_RDWR。
    pub fn shutdown(&self, how: u8) -> Result<(), SysError> {
        if how > 2 {
            return Err(SysError::EINVAL);
        }
        let mut shared = self.internal.meta.lock();
        // Rights queued on the stream are owning references.  Once this end
        // gives up its read half they can never be delivered, so detach them
        // under the metadata lock and drop them only after releasing it.
        let mut discarded_rights = VecDeque::new();

        let shut_read = how == 0 || how == 2;
        let shut_write = how == 1 || how == 2;
        if self.is_first_end {
            if shut_read && !shared.end1_read_shutdown {
                shared.end1_read_shutdown = true;
                discarded_rights = core::mem::take(&mut shared.end2.ancillary);
                // end1 不再读 end2 流：唤醒本端读者与对端写者。
                drain_and_wake(&shared.end2.read_wakers);
                drain_and_wake(&shared.end2.write_wakers);
            }
            if shut_write && !shared.end1_write_shutdown {
                shared.end1_write_shutdown = true;
                // end1 不再写 end1 流：唤醒本端写者与对端读者。
                drain_and_wake(&shared.end1.write_wakers);
                drain_and_wake(&shared.end1.read_wakers);
            }
        } else {
            if shut_read && !shared.end2_read_shutdown {
                shared.end2_read_shutdown = true;
                discarded_rights = core::mem::take(&mut shared.end1.ancillary);
                drain_and_wake(&shared.end1.read_wakers);
                drain_and_wake(&shared.end1.write_wakers);
            }
            if shut_write && !shared.end2_write_shutdown {
                shared.end2_write_shutdown = true;
                drain_and_wake(&shared.end2.write_wakers);
                drain_and_wake(&shared.end2.read_wakers);
            }
        }
        drop(shared);
        drop(discarded_rights);
        Ok(())
    }

    /// 最后一个描述符引用离开时，完整关闭本端。
    pub fn close(&self) {
        let _ = self.shutdown(2);
    }
}

impl Drop for SocketPairConnection {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn make_socketpair(
    domain: SaFamily,
    sk_type: SocketType,
    capacity: usize,
    non_block: bool,
    protocol: u8,
    credentials: SocketCredentials,
) -> (Arc<Socket>, Arc<Socket>) {
    let (first, second) = SocketPairConnection::paired(capacity, credentials, credentials);

    // 用同一句把一端的 Socket 造好并挂上对应的连接对象。
    let build = |connection: SocketPairConnection| {
        let mut sock = Socket::new(domain, sk_type, non_block, protocol);
        sock.sk = super::socket::Sock::SocketPair(connection);
        Arc::new(sock)
    };

    let sock_a = build(first);
    let sock_b = build(second);
    (sock_a, sock_b)
}
