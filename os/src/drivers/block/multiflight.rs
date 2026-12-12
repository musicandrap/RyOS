//! SMP VirtIO block request engine.
//!
//! A submitted descriptor must never borrow a task future's stack: user tasks
//! may migrate and a signal may cancel their future while the device still owns
//! the descriptor.  Every request therefore owns stable heap buffers and is
//! retained by the token table until `pop_used` has finished.  The caller's
//! buffer is copied only before a write is submitted or after a read completes.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
#[cfg(feature = "perfdiag")]
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering as AtomicOrdering};
use core::{
    cell::UnsafeCell,
    future::{poll_fn, Future},
    pin::Pin,
    task::{Context, Poll, Waker},
};

use hal::instruction::{Instruction, InstructionHal};
use virtio_drivers::device::blk::{BlkReq, BlkResp, VirtIOBlk};
use virtio_drivers::transport::Transport;

use crate::drivers::dma::VirtioHal;
use crate::sync::mutex::SpinNoIrqLock;

const BLK_QUEUE_SIZE: usize = 16;
/// Eight requests are enough to hide QEMU's single-queue latency without
/// letting a completion burst monopolize the pump.  Request/response/data and
/// indirect descriptor storage are all stable heap allocations and are mapped
/// directly by VirtioHal, so this limit no longer consumes bounce-frame credit.
const MAX_INFLIGHT: usize = 8;
/// 限制单个请求的 data bounce 大小；更大的 BlockDevice 调用在入队层
/// 分成连续扇区请求，避免单请求占尽全局额度或因预算断言崩溃。
const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// 在飞字节窗口：`MAX_INFLIGHT` 只限条数，8×64KiB=512KiB 在飞会把一个前台读
/// 压在半兆写数据后面（当初注释里明确否决的 32×4KiB=128KiB 的四倍）。已提交
/// 未回收的数据字节达到该水位后，**异步回写写请求**不再提交、继续排 pending；
/// 前台同步读/写与 flush 屏障不受此限（优先级更高，且必须能穿过窗口）。
/// 判据用「当前水位 ≥ 窗口」而不是「加上本请求会超」：水位为 0 时永远放行，
/// 因而单个请求再大也不会被自己挡住，不存在窗口自锁。
const WRITEBACK_INFLIGHT_BYTES: usize = 256 * 1024;
/// 读优先插队额度：一条**已在队列里的回写**最多被多少个前台同步读抢到前面。
/// 额度只在「成功提交一个写请求」时补满，而写与写之间严格保持 FIFO，因此下一个
/// 被提交的写永远就是当前队首那个写——它自己的提交才会补满额度。于是每条回写
/// 一生中被插队的次数上界恰好是这个常数（见 `try_read_jump` 的防饿死论证）。
/// 取 8 = `MAX_INFLIGHT`：最坏情况「一个设备窗口的读」可以抢到一条回写前面。
const READ_JUMP_CREDIT: u32 = 8;
const NO_SYNC_CPU: usize = usize::MAX;
const MAX_POLL_BACKOFF: usize = 32;
/// 自旋点普查站点号。**号码不在这里分配**——唯一的分配表是
/// `crate::diag::perf::spin_site`，此处只做别名。（旧注释声称「块层占 12..14」，
/// 与实际用的 5/6/14 矛盾，且 10..13 已归分配器所有，已删。）
#[cfg(feature = "perfdiag")]
const SPIN_SITE_WAIT_SYNC_IRQ: usize = crate::diag::perf::spin_site::BLK_WAIT_SYNC_IRQ;
#[cfg(feature = "perfdiag")]
const SPIN_SITE_WAIT_SYNC_POLL: usize = crate::diag::perf::spin_site::BLK_WAIT_SYNC_POLL;
#[cfg(feature = "perfdiag")]
const SPIN_SITE_PUMP_POLL: usize = crate::diag::perf::spin_site::BLK_PUMP_POLL;

#[derive(Clone, Copy, Eq, PartialEq)]
enum WaitStrategy {
    /// The device has a routed interrupt (RV MMIO or LA PCI INTx).  The hard
    /// IRQ only acknowledges the source and wakes the process-context pump.
    Interrupt,
    /// Fallback for a transport whose interrupt could not be routed.  A
    /// single kernel pump polls while requests are in flight and yields
    /// between probes.
    Poll,
}

#[derive(Clone, Copy)]
enum RequestKind {
    Read,
    Write,
    Flush,
}

struct RequestBuffers {
    req: BlkReq,
    resp: BlkResp,
    data: Box<[u8]>,
}

struct Completion {
    result: Option<Result<(), virtio_drivers::Error>>,
    waiter: Option<Waker>,
    cancelled: bool,
    sync_cpu: usize,
}

/// Stable storage shared by the hardware token table and the waiting future.
///
/// `buffers` is touched by the CPU only while submitting, or after the used
/// element is visible while completing.  Those two phases are serialized by
/// `Engine::state`; the waiting future reads data only after `Completion`
/// publishes a result under its lock.
struct IoRequest {
    kind: RequestKind,
    /// A Flush request is always a software FIFO fence.  This bit only says
    /// whether satisfying that fence additionally needs a device command.
    device_flush: bool,
    sector: usize,
    /// 数据段长度的不可变副本。提交/回收路径要在持 `Engine::state` 锁时统计在飞
    /// 字节；从 `buffers` 里读 `data.len()` 会和引擎侧的 `&mut` 借用重叠，故单独存。
    bytes: usize,
    /// 前台（同步等待）请求标记。`set_sync_cpu` 置位，提交路径据此放行优先级更高
    /// 的请求，避免在 state 锁内再取 completion 锁。
    synchronous: core::sync::atomic::AtomicBool,
    buffers: UnsafeCell<RequestBuffers>,
    completion: SpinNoIrqLock<Completion>,
    #[cfg(feature = "perfdiag")]
    enqueued_at: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    submitted_at: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_profile: AtomicU8,
    #[cfg(feature = "perfdiag")]
    perf_class: AtomicU8,
    #[cfg(feature = "perfdiag")]
    perf_origin_class: AtomicU8,
}

// SAFETY: the only interior-mutated field is `buffers`.  The engine state lock
// serializes submit/complete access, and a future can read it only after the
// completion lock has published the terminal result.
unsafe impl Send for IoRequest {}
unsafe impl Sync for IoRequest {}

impl IoRequest {
    fn read(sector: usize, len: usize) -> Arc<Self> {
        assert_ne!(len, 0);
        Arc::new(Self {
            kind: RequestKind::Read,
            device_flush: false,
            sector,
            bytes: len,
            synchronous: core::sync::atomic::AtomicBool::new(false),
            buffers: UnsafeCell::new(RequestBuffers {
                req: BlkReq::default(),
                resp: BlkResp::default(),
                data: vec![0u8; len].into_boxed_slice(),
            }),
            completion: SpinNoIrqLock::new(Completion {
                result: None,
                waiter: None,
                cancelled: false,
                sync_cpu: NO_SYNC_CPU,
            }),
            #[cfg(feature = "perfdiag")]
            enqueued_at: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            submitted_at: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_profile: AtomicU8::new(0),
            #[cfg(feature = "perfdiag")]
            perf_class: AtomicU8::new(0),
            #[cfg(feature = "perfdiag")]
            perf_origin_class: AtomicU8::new(u8::MAX),
        })
    }

    fn write(sector: usize, data: &[u8]) -> Arc<Self> {
        assert_ne!(data.len(), 0);
        Self::write_owned(sector, data.to_vec().into_boxed_slice())
    }

    fn write_owned(sector: usize, data: Box<[u8]>) -> Arc<Self> {
        assert_ne!(data.len(), 0);
        let bytes = data.len();
        Arc::new(Self {
            kind: RequestKind::Write,
            device_flush: false,
            sector,
            bytes,
            synchronous: core::sync::atomic::AtomicBool::new(false),
            buffers: UnsafeCell::new(RequestBuffers {
                req: BlkReq::default(),
                resp: BlkResp::default(),
                data,
            }),
            completion: SpinNoIrqLock::new(Completion {
                result: None,
                waiter: None,
                cancelled: false,
                sync_cpu: NO_SYNC_CPU,
            }),
            #[cfg(feature = "perfdiag")]
            enqueued_at: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            submitted_at: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_profile: AtomicU8::new(0),
            #[cfg(feature = "perfdiag")]
            perf_class: AtomicU8::new(0),
            #[cfg(feature = "perfdiag")]
            perf_origin_class: AtomicU8::new(u8::MAX),
        })
    }

    #[cfg(feature = "perfdiag")]
    fn write_owned_profile(sector: usize, data: Box<[u8]>, origin_class: u8) -> Arc<Self> {
        let request = Self::write_owned(sector, data);
        request
            .perf_origin_class
            .store(origin_class, AtomicOrdering::Relaxed);
        request
    }

    fn flush(device_flush: bool) -> Arc<Self> {
        Arc::new(Self {
            kind: RequestKind::Flush,
            device_flush,
            sector: 0,
            bytes: 0,
            synchronous: core::sync::atomic::AtomicBool::new(false),
            buffers: UnsafeCell::new(RequestBuffers {
                req: BlkReq::default(),
                resp: BlkResp::default(),
                data: Vec::new().into_boxed_slice(),
            }),
            completion: SpinNoIrqLock::new(Completion {
                result: None,
                waiter: None,
                cancelled: false,
                sync_cpu: NO_SYNC_CPU,
            }),
            #[cfg(feature = "perfdiag")]
            enqueued_at: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            submitted_at: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_profile: AtomicU8::new(0),
            #[cfg(feature = "perfdiag")]
            perf_class: AtomicU8::new(0),
            #[cfg(feature = "perfdiag")]
            perf_origin_class: AtomicU8::new(u8::MAX),
        })
    }

    fn set_sync_cpu(&self, cpu: usize) {
        // 先发布优先级标记再写 sync_cpu：两者都只在入队前设置，提交路径读到
        // 标记即可跳过在飞字节窗口。
        self.synchronous
            .store(cpu != NO_SYNC_CPU, core::sync::atomic::Ordering::Relaxed);
        self.completion.lock().sync_cpu = cpu;
    }

    /// 该请求是否要被在飞字节窗口节流：只有「异步写」（即块缓存回写类）受限，
    /// 前台同步读写与 flush 屏障一律放行。
    #[inline(always)]
    fn is_throttled_writeback(&self) -> bool {
        matches!(self.kind, RequestKind::Write)
            && !self.synchronous.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// 读优先的唯一插队候选：前台同步读（`read_blocks` 走 `wait_sync` 的那条）。
    /// 异步读由 executor 挂起等待，不占着调用者的核，没有插队的必要。
    #[inline(always)]
    fn is_priority_read(&self) -> bool {
        matches!(self.kind, RequestKind::Read)
            && self.synchronous.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// 读**绝不可**越过的队列元素：
    /// * `Flush` —— FIFO 持久化屏障。`direct_flush` 的语义是「排在它前面的写全部
    ///   落盘」，[A1] 同扇区保序（block_cache.rs 的 `direct_flush` + `direct_write`）
    ///   整个建立在它之上，越过即退回静默 ext4 损坏。
    /// * 同步写 —— [A1] 屏障的另一半。哪怕读越过它在数据上无害，把它也算作屏障
    ///   可以让「插队只跳过异步回写」这条不变量在一个 O(1) 计数里成立。
    #[inline(always)]
    fn is_read_barrier(&self) -> bool {
        match self.kind {
            RequestKind::Flush => true,
            RequestKind::Write => self.synchronous.load(core::sync::atomic::Ordering::Relaxed),
            RequestKind::Read => false,
        }
    }

    #[cfg(feature = "perfdiag")]
    fn prepare_perf_sample(&self) {
        let synchronous = self.completion.lock().sync_cpu != NO_SYNC_CPU;
        let task = crate::processor::processor::current_task();
        let direct_class = task.map(|task| task.perf_exec_class()).unwrap_or(0);
        let origin_class = self.perf_origin_class.load(AtomicOrdering::Relaxed);
        let class = if origin_class == u8::MAX {
            direct_class
        } else {
            origin_class as usize
        };
        // ExecClass::None is a valid user task state (early boot, pre-exec and
        // previously misclassified clone workers).  Kernel/background origin
        // is determined by the absence of a current user task, not by class 0.
        let user_context = task.is_some();
        let profile = match self.kind {
            RequestKind::Flush => crate::diag::perf::BlockProfile::Flush,
            RequestKind::Read if synchronous => crate::diag::perf::BlockProfile::SyncRead,
            RequestKind::Write if synchronous => crate::diag::perf::BlockProfile::SyncWrite,
            RequestKind::Read if !user_context => crate::diag::perf::BlockProfile::KernelAsyncRead,
            RequestKind::Write if !user_context => {
                crate::diag::perf::BlockProfile::KernelAsyncWrite
            }
            RequestKind::Read => crate::diag::perf::BlockProfile::UserAsyncRead,
            RequestKind::Write => crate::diag::perf::BlockProfile::UserAsyncWrite,
        };
        self.perf_profile
            .store(profile as u8, AtomicOrdering::Relaxed);
        self.perf_class.store(class as u8, AtomicOrdering::Relaxed);
        if crate::diag::perf::block_should_sample(profile, self.sector, class) {
            self.enqueued_at
                .store(crate::diag::perf::ticks(), AtomicOrdering::Release);
        }
    }

    #[cfg(feature = "perfdiag")]
    #[inline(always)]
    fn perf_profile(&self) -> crate::diag::perf::BlockProfile {
        crate::diag::perf::BlockProfile::from_raw(
            self.perf_profile.load(AtomicOrdering::Relaxed) as usize
        )
    }

    #[cfg(feature = "perfdiag")]
    #[inline(always)]
    fn perf_is_sampled(&self) -> bool {
        self.enqueued_at.load(AtomicOrdering::Relaxed) != 0
    }

    fn is_cancelled(&self) -> bool {
        self.completion.lock().cancelled
    }

    fn cancel_wait(&self) {
        let mut completion = self.completion.lock();
        // Once a persistence fence has been linearized into the engine FIFO it
        // must survive cancellation of the syscall future.  Otherwise a signal
        // could silently remove a pending fsync barrier and let later writes
        // pass it.  Detaching the waiter is sufficient; the queue/slot Arc owns
        // the request until its software or device completion.
        if !matches!(self.kind, RequestKind::Flush) {
            completion.cancelled = true;
        }
        completion.waiter = None;
    }

    fn poll_result(&self, cx: &Context<'_>) -> Poll<Result<(), virtio_drivers::Error>> {
        let mut completion = self.completion.lock();
        if let Some(result) = completion.result.take() {
            return Poll::Ready(result);
        }
        if completion
            .waiter
            .as_ref()
            .map_or(true, |old| !old.will_wake(cx.waker()))
        {
            completion.waiter = Some(cx.waker().clone());
        }
        Poll::Pending
    }

    fn take_sync_result(&self) -> Option<Result<(), virtio_drivers::Error>> {
        self.completion.lock().result.take()
    }

    fn finish(&self, result: Result<(), virtio_drivers::Error>) {
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::block_finish();
        #[cfg(feature = "diag")]
        crate::diag::wide::BLK_FINISH.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "perfdiag")]
        {
            let start = self.enqueued_at.load(AtomicOrdering::Relaxed);
            if start != 0 {
                let now = crate::diag::perf::ticks();
                let submitted = self.submitted_at.load(AtomicOrdering::Relaxed);
                let device_ticks = if submitted == 0 {
                    0
                } else {
                    now.wrapping_sub(submitted)
                };
                crate::diag::perf::record_block_finish(
                    crate::diag::perf::BlockProfile::from_raw(
                        self.perf_profile.load(AtomicOrdering::Relaxed) as usize,
                    ),
                    self.perf_class.load(AtomicOrdering::Relaxed) as usize,
                    device_ticks,
                    now.wrapping_sub(start),
                );
            }
        }
        let (waiter, sync_cpu) = {
            let mut completion = self.completion.lock();
            assert!(
                completion.result.is_none(),
                "virtio-blk request completed twice"
            );
            completion.result = Some(result);
            (completion.waiter.take(), completion.sync_cpu)
        };

        // Waking can re-enter the executor.  Never invoke it while holding the
        // completion or virtqueue lock.
        if let Some(waiter) = waiter {
            waiter.wake();
        }
        if sync_cpu != NO_SYNC_CPU {
            let current = Instruction::get_tp();
            if sync_cpu != current
                && sync_cpu < crate::mm::nr_cpus()
                && crate::smp::tlb::hart_online_mask() & (1usize << sync_cpu) != 0
            {
                crate::smp::ipi::send_ipi(sync_cpu, crate::smp::ipi::IpiKind::IoWake, 0, 0);
            }
        }
    }

    /// The caller has observed completion under `completion`, so the engine no
    /// longer accesses this buffer and an immutable view is sound.
    unsafe fn data(&self) -> &[u8] {
        &(*self.buffers.get()).data
    }
}

struct RequestWait {
    request: Arc<IoRequest>,
    finished: bool,
}

impl Future for RequestWait {
    type Output = Result<(), virtio_drivers::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Clone first so the immutable field borrow cannot overlap the state
        // mutation below on compilers with more conservative NLL behavior.
        let request = self.request.clone();
        match request.poll_result(cx) {
            Poll::Ready(result) => {
                self.finished = true;
                Poll::Ready(result)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for RequestWait {
    fn drop(&mut self) {
        if !self.finished {
            // The token table (or software pending queue) retains the request.
            // Dropping a task future therefore only detaches its waiter; it can
            // never free memory still reachable by DMA.
            self.request.cancel_wait();
        }
    }
}

struct PumpEventState {
    pending: bool,
    waiter: Option<Waker>,
}

struct PumpEvent {
    state: SpinNoIrqLock<PumpEventState>,
}

impl PumpEvent {
    const fn new() -> Self {
        Self {
            state: SpinNoIrqLock::new(PumpEventState {
                pending: false,
                waiter: None,
            }),
        }
    }

    fn signal(&self) {
        let waiter = {
            let mut state = self.state.lock();
            state.pending = true;
            state.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    async fn wait(&self) {
        poll_fn(|cx| {
            let mut state = self.state.lock();
            if state.pending {
                state.pending = false;
                return Poll::Ready(());
            }
            if state
                .waiter
                .as_ref()
                .map_or(true, |old| !old.will_wake(cx.waker()))
            {
                state.waiter = Some(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }
}

struct State<T: Transport> {
    driver: VirtIOBlk<VirtioHal, T>,
    slots: [Option<Arc<IoRequest>>; BLK_QUEUE_SIZE],
    pending: VecDeque<Arc<IoRequest>>,
    inflight: usize,
    /// 已提交给设备、尚未回收的请求数据字节数（读与写都计入，flush 为 0）。
    /// 条数窗口 `MAX_INFLIGHT` 之外的第二道闸：见 [`WRITEBACK_INFLIGHT_BYTES`]。
    inflight_bytes: usize,
    /// A flush is an ordering fence, not an ordinary parallel request.  While
    /// true, later FIFO entries remain pending until the barrier completes.
    flush_inflight: bool,
    /// `pending` 中 [`IoRequest::is_read_barrier`] 为真的条数。读插队只在它为 0
    /// 时允许——那等价于「队列里没有任何读不可越过的元素」，于是插到队首这一步
    /// 天然不会跨过屏障，无需 O(n) 扫描。
    pending_barriers: usize,
    /// `pending` 中异步回写（[`IoRequest::is_throttled_writeback`]）的条数。为 0
    /// 时插队没有意义（前面只有别的读），也就不去动队列、不去记探针。
    pending_writebacks: usize,
    /// 读插队剩余额度，见 [`READ_JUMP_CREDIT`]。提交一个写请求即补满。
    read_jump_credit: u32,
}

impl<T: Transport> State<T> {
    /// `pending` 的**唯一**入队/出队通道。三个分类计数必须与队列内容逐条配平，
    /// 因此禁止在别处直接 `pending.push_*` / `pending.pop_*`。
    #[inline]
    fn pending_class_add(&mut self, request: &Arc<IoRequest>) {
        if request.is_read_barrier() {
            self.pending_barriers += 1;
        } else if request.is_throttled_writeback() {
            self.pending_writebacks += 1;
        }
    }

    #[inline]
    fn pending_class_sub(&mut self, request: &Arc<IoRequest>) {
        if request.is_read_barrier() {
            self.pending_barriers = self
                .pending_barriers
                .checked_sub(1)
                .expect("virtio-blk pending barrier underflow");
        } else if request.is_throttled_writeback() {
            self.pending_writebacks = self
                .pending_writebacks
                .checked_sub(1)
                .expect("virtio-blk pending writeback underflow");
        }
    }

    #[inline]
    fn pending_push_back(&mut self, request: Arc<IoRequest>) {
        self.pending_class_add(&request);
        self.pending.push_back(request);
    }

    #[inline]
    fn pending_push_front(&mut self, request: Arc<IoRequest>) {
        self.pending_class_add(&request);
        self.pending.push_front(request);
    }

    #[inline]
    fn pending_pop_front(&mut self) -> Option<Arc<IoRequest>> {
        let request = self.pending.pop_front()?;
        self.pending_class_sub(&request);
        Some(request)
    }

    /// 该前台同步读是否可以插到队首。三个条件缺一不可：
    /// 1. `pending_barriers == 0`：队列里没有 Flush / 同步写，插到队首不越过屏障；
    /// 2. `pending_writebacks != 0`：确实有回写挡在前面，否则插队是空动作；
    /// 3. `read_jump_credit != 0`：防饿死额度未耗尽。
    ///
    /// 已经**提交**出去的 Flush（`flush_inflight`）不计入 `pending_barriers`，这是
    /// 对的：此时 `pending` 里剩下的全都是该 Flush 之后才入队的请求，读排在它们中间
    /// 任何位置都仍在 Flush 之后，不构成越过。
    #[inline]
    fn try_read_jump(&mut self, request: &Arc<IoRequest>) -> bool {
        if !request.is_priority_read()
            || self.pending_barriers != 0
            || self.pending_writebacks == 0
            || self.read_jump_credit == 0
        {
            return false;
        }
        self.read_jump_credit -= 1;
        true
    }
}

struct Progress {
    has_work: bool,
}

struct Engine<T: Transport + Send + 'static> {
    state: SpinNoIrqLock<State<T>>,
    wait_strategy: WaitStrategy,
    event: PumpEvent,
}

/// 让「不知道 transport 类型的调用方」也能把块引擎推一把。
///
/// 引擎按 `Transport` 泛型单态化（RV 是 MMIO、LA 是 PCI），而需要自驱的调用方
/// 位于 fs 层，拿不到也不该拿到具体类型；用对象安全 trait 把泛型抹掉，注册表
/// 才能统一存放。
pub(super) trait EngineDriver {
    /// 推进一次虚拟队列：回收 used、补提交 pending。调用方只关心"推过了"，
    /// 还有没有剩活由它自己的完成条件判断，故不返回 `Progress`。
    fn drive(&self);
    /// LA PCI INTx 偶尔会漏掉队列尾部完成通知。timer IRQ 只做无阻塞状态检查，
    /// 确有在飞请求时唤醒进程上下文 pump，绝不在中断里操作 virtqueue。
    fn kick_if_work(&self);
}

impl<T: Transport + Send + 'static> EngineDriver for Engine<T> {
    fn drive(&self) {
        let _ = self.progress(None);
    }

    fn kick_if_work(&self) {
        let has_work = self.state.try_lock().map_or(false, |state| {
            state.inflight != 0 || !state.pending.is_empty()
        });
        if has_work {
            self.event.signal();
        }
    }
}

/// 已构造的块引擎注册表。存在的理由：绑核 pump 只在 hart0 上跑，若某个核正在
/// 同步自旋等一次 I/O，而那个核恰好就是 hart0，pump 就永远排不上队，轮询式
/// 块 I/O 会整体停摆。自旋方能从这里拿到引擎自己推进，就不再依赖调度器。
///
/// 只增不删（设备一旦注册就活到关机），因此按下标遍历是安全的。
static SYNC_DRIVERS: SpinNoIrqLock<Vec<Arc<dyn EngineDriver + Send + Sync>>> =
    SpinNoIrqLock::new(Vec::new());

/// pump 心跳：`pump()` 外层循环每被唤醒一轮 +1。给自旋方一个"pump 究竟还在不在
/// 跑"的可观测量——计数长期不动，说明承载 pump 的核被谁占死了。
static PUMP_BEATS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// 把所有已注册引擎各推进一次。
///
/// **不得持 `SYNC_DRIVERS` 锁跨越 `drive()`**：`drive` 内部要取引擎的 state 锁，
/// 而 pump / 提交路径可能已经握着 state 锁并（将来）来取注册表锁；持锁调用会把
/// 这两把锁凑成一对反序获取，直接死锁。因此每轮只在锁内 clone 出一个 `Arc`
/// （仅一次引用计数增减，无堆分配），出锁后再驱动。
pub fn drive_engines_once() {
    let mut index = 0usize;
    loop {
        let driver = {
            let drivers = SYNC_DRIVERS.lock();
            match drivers.get(index) {
                Some(driver) => driver.clone(),
                None => return,
            }
        };
        driver.drive();
        index += 1;
    }
}

/// 只在 LA BSP 的现有 100 Hz timer tick 调用：无阻塞检查每个引擎，必要时给
/// completion pump 一个去重 kick。正常 PCI IRQ 仍是主路径；这里仅封住尾部
/// 中断丢失后 used ring 永久无人检查的正确性缺口。
pub fn kick_engines_if_work() {
    let mut index = 0usize;
    loop {
        let driver = {
            let Some(drivers) = SYNC_DRIVERS.try_lock() else {
                return;
            };
            match drivers.get(index) {
                Some(driver) => driver.clone(),
                None => return,
            }
        };
        driver.kick_if_work();
        index += 1;
    }
}

/// 读取 pump 心跳计数。
pub fn pump_beats() -> usize {
    PUMP_BEATS.load(core::sync::atomic::Ordering::Relaxed)
}

impl<T: Transport + Send + 'static> Engine<T> {
    fn enqueue(&self, request: Arc<IoRequest>) {
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::block_enqueue();
        #[cfg(feature = "perfdiag")]
        request.prepare_perf_sample();
        // Insert and submit under one state-lock acquisition.  The old path
        // locked once for push_back and immediately locked the same queue again
        // in progress(), doubling interrupt masking and cacheline traffic for
        // every filesystem request.
        self.progress(Some(request));
        // 轮询后端必须在提交后立即启动 pump。中断后端（RV MMIO 与已正确
        // 解析 PCI INTx 的 LA）等待设备 IRQ；抢先唤醒只会制造一次确定为空
        // 的 kernel-task poll，且常伴随跨核 IPI。队满时 pending 工作由现有
        // inflight 请求的完成 IRQ 带动重试。LA 的尾完成丢中断风险另由 CPU0
        // 既有 100 Hz 去重 kick 封口，不把所有提交退化回主动轮询。
        #[cfg(feature = "diag")]
        crate::diag::wide::BLK_SUBMIT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if matches!(self.wait_strategy, WaitStrategy::Poll) {
            #[cfg(feature = "diag")]
            crate::diag::wide::BLK_SIGNAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            self.event.signal();
        }
    }

    /// Drain used heads in device completion order, then fill newly freed queue
    /// slots from the software pending queue.  All `complete_*` calls happen in
    /// task/process context, never in a hard interrupt.
    fn progress(&self, enqueued: Option<Arc<IoRequest>>) -> Progress {
        // At most MAX_INFLIGHT normal requests can complete in one pass.  Keep
        // those hand-offs on the stack: the old Vec's first push allocated
        // from the global heap while holding the virtqueue state lock for every
        // completion burst.  Submission failures are exceptional and retain a
        // separate cold Vec so the common path has no allocator/queue nesting.
        let mut completed: [Option<(Arc<IoRequest>, Result<(), virtio_drivers::Error>)>;
            MAX_INFLIGHT] = core::array::from_fn(|_| None);
        let mut completed_len = 0usize;
        let mut deferred_finishes: Vec<(Arc<IoRequest>, Result<(), virtio_drivers::Error>)> =
            Vec::new();
        let has_work = {
            let mut state = self.state.lock();
            if let Some(request) = enqueued {
                #[cfg(feature = "perfdiag")]
                let sampled = request.perf_is_sampled();
                #[cfg(feature = "perfdiag")]
                let profile = request.perf_profile();
                #[cfg(feature = "perfdiag")]
                let priority_read = request.is_priority_read();
                // 读优先：前台同步读若被一串异步回写挡在后面，插到队首。
                let jumped = state.try_read_jump(&request);
                if jumped {
                    state.pending_push_front(request);
                } else {
                    state.pending_push_back(request);
                }
                #[cfg(feature = "perfdiag")]
                if jumped {
                    crate::diag::perf::inc_counter(crate::diag::perf::Counter::BlkReadJumpedQueue);
                } else if priority_read && state.pending_writebacks != 0 {
                    // 有回写挡路却没能插队：屏障在队列里，或额度已被前面的读用完。
                    crate::diag::perf::inc_counter(
                        crate::diag::perf::Counter::BlkReadBlockedByWrite,
                    );
                }
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::record_blk_inflight_bytes(state.inflight_bytes);
                #[cfg(feature = "perfdiag")]
                if sampled {
                    // 插队后本请求在队首，身前 0 条；否则在队尾，身前 len-1 条。
                    let pending_ahead = if jumped {
                        0
                    } else {
                        state.pending.len().saturating_sub(1)
                    };
                    let background_writes_ahead = state
                        .slots
                        .iter()
                        .flatten()
                        .chain(state.pending.iter().take(pending_ahead))
                        .filter(|queued| {
                            matches!(
                                queued.perf_profile(),
                                crate::diag::perf::BlockProfile::KernelAsyncWrite
                            )
                        })
                        .count();
                    crate::diag::perf::record_block_enqueue_depth(
                        profile,
                        pending_ahead,
                        state.inflight,
                        background_writes_ahead,
                    );
                }
            }

            while let Some(token) = state.driver.peek_used() {
                #[cfg(feature = "cagentdiag")]
                crate::diag::cagent::block_used();
                let slot = token as usize;
                assert!(
                    slot < BLK_QUEUE_SIZE,
                    "virtio-blk returned invalid used token"
                );
                let request = state.slots[slot]
                    .as_ref()
                    .cloned()
                    .expect("virtio-blk used token has no live request");
                let buffers = unsafe { &mut *request.buffers.get() };
                let result = unsafe {
                    match request.kind {
                        RequestKind::Read => state.driver.complete_read_blocks(
                            token,
                            &buffers.req,
                            &mut buffers.data,
                            &mut buffers.resp,
                        ),
                        RequestKind::Write => state.driver.complete_write_blocks(
                            token,
                            &buffers.req,
                            &buffers.data,
                            &mut buffers.resp,
                        ),
                        RequestKind::Flush => {
                            state
                                .driver
                                .complete_flush(token, &buffers.req, &mut buffers.resp)
                        }
                    }
                };
                state.slots[slot] = None;
                state.inflight = state
                    .inflight
                    .checked_sub(1)
                    .expect("virtio-blk inflight underflow");
                // 与提交处的 `+= request.bytes` 严格配对；用 saturating 而非
                // checked，是不想为一个纯节流用的计数新增 panic 面。
                state.inflight_bytes = state.inflight_bytes.saturating_sub(request.bytes);
                if matches!(request.kind, RequestKind::Flush) {
                    debug_assert!(state.flush_inflight);
                    state.flush_inflight = false;
                }
                assert!(
                    completed_len < MAX_INFLIGHT,
                    "virtio-blk completion batch overflow"
                );
                completed[completed_len] = Some((request, result));
                completed_len += 1;
            }

            while state.inflight < MAX_INFLIGHT {
                if state.flush_inflight {
                    break;
                }
                if state.pending.front().map_or(false, |request| {
                    matches!(request.kind, RequestKind::Flush)
                        && state
                            .slots
                            .iter()
                            .flatten()
                            .any(|request| matches!(request.kind, RequestKind::Write))
                }) {
                    // All earlier requests have already left `pending`; wait
                    // only for those predecessors, never for later producers.
                    break;
                }
                // 在飞字节窗口：队首是回写类写请求且水位已达上限时整体停手。
                // 这里**必须**保持严格 FIFO——绕过队首去提交后面的请求会让
                // 写与写、写与 flush 屏障乱序，那是 ext4 数据损坏级的风险。
                // 停手的代价只是「等一个完成」：完成后在同一次 progress 里先
                // 补上这条回写，紧跟其后的前台读随即也会提交（读不受窗口限），
                // 而它此时排队等待的写数据量已从 512KiB 量级降到 256KiB。
                // `inflight == 0 ⟹ inflight_bytes == 0`（提交与回收严格配对），
                // 所以水位为正时必有在飞请求会回来重驱动本循环，不会僵死。
                if state.inflight_bytes >= WRITEBACK_INFLIGHT_BYTES
                    && state
                        .pending
                        .front()
                        .map_or(false, |request| request.is_throttled_writeback())
                {
                    break;
                }
                let Some(request) = state.pending_pop_front() else {
                    break;
                };
                if request.is_cancelled() {
                    continue;
                }

                // Absence of VIRTIO_BLK_F_FLUSH means there is no device
                // command to send, but the request must still act as a
                // completion fence.  Reaching the FIFO front after the check
                // above proves that every preceding write has completed.  It
                // can therefore complete in software and later requests may be
                // submitted from this same locked linearization point.
                if matches!(request.kind, RequestKind::Flush) && !request.device_flush {
                    deferred_finishes.push((request, Ok(())));
                    continue;
                }

                let buffers = unsafe { &mut *request.buffers.get() };
                let result = unsafe {
                    match request.kind {
                        RequestKind::Read => state.driver.read_blocks_nb(
                            request.sector,
                            &mut buffers.req,
                            &mut buffers.data,
                            &mut buffers.resp,
                        ),
                        RequestKind::Write => state.driver.write_blocks_nb(
                            request.sector,
                            &mut buffers.req,
                            &buffers.data,
                            &mut buffers.resp,
                        ),
                        RequestKind::Flush => {
                            state.driver.flush_nb(&mut buffers.req, &mut buffers.resp)
                        }
                    }
                };
                match result {
                    Ok(token) => {
                        #[cfg(feature = "cagentdiag")]
                        crate::diag::cagent::block_submit();
                        let slot = token as usize;
                        assert!(slot < BLK_QUEUE_SIZE, "virtio-blk returned invalid token");
                        assert!(
                            state.slots[slot].is_none(),
                            "virtio-blk token reused before completion"
                        );
                        state.slots[slot] = Some(request.clone());
                        state.inflight += 1;
                        state.inflight_bytes += request.bytes;
                        // 防饿死额度补满点：写请求真正上了设备才补。写与写严格
                        // FIFO，所以这里被提交的写就是刚刚那些插队读所绕过的那条，
                        // 于是「一条回写被插队次数 ≤ READ_JUMP_CREDIT」成立。
                        if matches!(request.kind, RequestKind::Write) {
                            state.read_jump_credit = READ_JUMP_CREDIT;
                        }
                        #[cfg(feature = "perfdiag")]
                        {
                            let enqueued = request.enqueued_at.load(AtomicOrdering::Relaxed);
                            if enqueued != 0 {
                                let submitted = crate::diag::perf::ticks();
                                request
                                    .submitted_at
                                    .store(submitted, AtomicOrdering::Relaxed);
                                crate::diag::perf::record_block_queue(
                                    crate::diag::perf::BlockProfile::from_raw(
                                        request.perf_profile.load(AtomicOrdering::Relaxed) as usize,
                                    ),
                                    submitted.wrapping_sub(enqueued),
                                );
                            }
                        }
                        if matches!(request.kind, RequestKind::Flush) {
                            state.flush_inflight = true;
                        }
                    }
                    Err(virtio_drivers::Error::QueueFull) => {
                        #[cfg(feature = "perfdiag")]
                        crate::diag::perf::inc_counter(crate::diag::perf::Counter::BlkQueueFull);
                        state.pending_push_front(request);
                        break;
                    }
                    Err(error) => {
                        deferred_finishes.push((request, Err(error)));
                    }
                }
                if state.flush_inflight {
                    break;
                }
            }

            #[cfg(feature = "perfdiag")]
            crate::diag::perf::observe_block_queue(state.inflight, state.pending.len());
            #[cfg(feature = "diag")]
            crate::diag::wide::BLK_LAST_INFLIGHT
                .store(state.inflight, core::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "diag")]
            crate::diag::wide::BLK_LAST_PENDING
                .store(state.pending.len(), core::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::block_state(state.inflight, state.pending.len());
            state.inflight != 0 || !state.pending.is_empty()
        };

        for (request, result) in completed.into_iter().take(completed_len).flatten() {
            request.finish(result);
        }
        for (request, result) in deferred_finishes {
            request.finish(result);
        }
        Progress { has_work }
    }

    async fn pump(self: Arc<Self>) {
        loop {
            self.event.wait().await;
            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::block_pump();
            // 心跳：外层循环每转一轮记一次。与 BLK_PUMP_WAKE 语义相同但**不受
            // 诊断开关约束**，因为自旋方要在正式构建里靠它判断 pump 是否还活着。
            PUMP_BEATS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "diag")]
            crate::diag::wide::BLK_PUMP_WAKE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            // 每次被唤醒后统计一次本轮轮询消耗，唤醒结束时单次汇报，热路上没有
            // 全局原子（per-hart 本地累加）。
            #[cfg(feature = "perfdiag")]
            let poll_start = crate::diag::perf::ticks();
            #[cfg(feature = "perfdiag")]
            let mut polled = false;
            loop {
                let progress = self.progress(None);
                if !progress.has_work {
                    break;
                }
                match self.wait_strategy {
                    WaitStrategy::Interrupt => {
                        // An IRQ (or a new submission) will signal the event.
                        // Do not turn the RV pump into a polling task.
                        break;
                    }
                    WaitStrategy::Poll => {
                        // Exactly this one per-device task performs normal LA
                        // polling.  Request futures remain parked.
                        #[cfg(feature = "diag")]
                        crate::diag::wide::BLK_PUMP_POLL
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        #[cfg(feature = "perfdiag")]
                        {
                            polled = true;
                        }
                        crate::utils::async_utils::yield_now().await;
                    }
                }
            }
            #[cfg(feature = "perfdiag")]
            if polled {
                crate::diag::perf::record_spin_site(
                    SPIN_SITE_PUMP_POLL,
                    crate::diag::perf::ticks().wrapping_sub(poll_start),
                );
            }
        }
    }

    /// 内联自驱地等一个已入队请求完成：每轮都自己调 `progress` 推进虚拟队列，
    /// 不依赖 pinned pump 或任何异步任务被调度，因此单核、以及「本核正是承载
    /// pump 的 hart0」两种情形下都不会自锁。
    fn wait_sync(&self, request: &Arc<IoRequest>) -> Result<(), virtio_drivers::Error> {
        // [取证·同步块IO] 这条路上整个 hart 被 WFI 停住,【不产生上下文切换】,
        //   所以它既不进 SW_BLOCK 也不进 executor 的 WFI 探针,却一定被 QEMU 插件
        //   算进空转。插件 800,903 次 WFI 减去 executor 探针的 100,606 次,
        //   差出来的 70 万次就在这里。次数与时长单独记账,才不会又出现口径盲区。
        let syncio_t0 = crate::timer::get_current_time_us();
        let mut poll_backoff: usize = 1;
        // [自我监测] 楔死探针的轮数计数(每 512 轮读一次时钟判超时,见下)。
        let mut wedge_probe_rounds = 0usize;
        #[cfg(feature = "perfdiag")]
        let mut wait_loops = 0usize;
        // 纯停等（WFI / spin backoff）累计 tick，不含 progress() 里的实际推进
        // 工作；这样自旋点普查看到的才是真正浪费掉的时间。
        #[cfg(feature = "perfdiag")]
        let mut spin_ticks = 0usize;
        #[cfg(feature = "perfdiag")]
        let enter = crate::diag::perf::ticks();
        loop {
            if let Some(result) = request.take_sync_result() {
                #[cfg(feature = "perfdiag")]
                self.finish_wait_sync_perf(request, wait_loops, spin_ticks, enter);
                #[cfg(feature = "diag")]
                crate::diag::wide::record_sync_io(
                    crate::timer::get_current_time_us().wrapping_sub(syncio_t0),
                );
                return result;
            }
            self.progress(None);
            if let Some(result) = request.take_sync_result() {
                #[cfg(feature = "perfdiag")]
                self.finish_wait_sync_perf(request, wait_loops, spin_ticks, enter);
                #[cfg(feature = "diag")]
                crate::diag::wide::record_sync_io(
                    crate::timer::get_current_time_us().wrapping_sub(syncio_t0),
                );
                return result;
            }
            #[cfg(feature = "perfdiag")]
            {
                wait_loops = wait_loops.wrapping_add(1);
            }
            // [自我监测·2026-07-26] 本循环是全内核最大的诊断盲区:关中断上下文里等一个
            //   块请求完成,若请求永不完成(描述符丢失/完成被吞),这里就是无声楔死的第一现场
            //   ——正是 0 号核静默停摆 41 分钟那类事故的头号嫌疑路径,此前零探针。
            //   正常等待均值 64μs(实测 70 万次);10 秒 = 高出五个数量级,只可能是真楔死。
            //   每 512 轮才读一次时钟,常态零负担。
            wedge_probe_rounds = wedge_probe_rounds.wrapping_add(1);
            if wedge_probe_rounds % 512 == 0 {
                let waited = crate::timer::get_current_time_us().wrapping_sub(syncio_t0);
                if waited > 10_000_000 {
                    panic!(
                        "[blk] wait_sync 楔死:等待 {}ms 未完成(正常均值64μs)。\
                         submit={} finish={} —— 块请求丢失,第一现场",
                        waited / 1000,
                        crate::diag::wide::BLK_SUBMIT.load(core::sync::atomic::Ordering::Relaxed),
                        crate::diag::wide::BLK_FINISH.load(core::sync::atomic::Ordering::Relaxed),
                    );
                }
            }
            #[cfg(feature = "perfdiag")]
            let spin_start = crate::diag::perf::ticks();
            match self.wait_strategy {
                WaitStrategy::Interrupt => {
                    Instruction::wait_for_interrupt();
                }
                WaitStrategy::Poll => {
                    for _ in 0..poll_backoff {
                        core::hint::spin_loop();
                    }
                    poll_backoff = poll_backoff.saturating_mul(2).min(MAX_POLL_BACKOFF);
                }
            }
            #[cfg(feature = "perfdiag")]
            {
                spin_ticks =
                    spin_ticks.wrapping_add(crate::diag::perf::ticks().wrapping_sub(spin_start));
            }
        }
    }

    /// `wait_sync` 的诊断收尾：等待轮数、纯停等 tick、前台同步读总等待，各记一次。
    /// 只做常数次本核累加，热路上没有跨核原子。
    #[cfg(feature = "perfdiag")]
    fn finish_wait_sync_perf(
        &self,
        request: &Arc<IoRequest>,
        wait_loops: usize,
        spin_ticks: usize,
        enter: usize,
    ) {
        if wait_loops != 0 {
            crate::diag::perf::record_spin_site(
                match self.wait_strategy {
                    WaitStrategy::Interrupt => SPIN_SITE_WAIT_SYNC_IRQ,
                    WaitStrategy::Poll => SPIN_SITE_WAIT_SYNC_POLL,
                },
                spin_ticks,
            );
        }
        // wait_sync 只服务同步调用方，故此处的 Read 必是前台同步读。
        if matches!(request.kind, RequestKind::Read) {
            let waited = crate::diag::perf::ticks().wrapping_sub(enter);
            crate::diag::perf::add_counter(crate::diag::perf::Counter::BlkFgReadWaitTicks, waited);
            // 总量回答"一共等了多久"，直方图回答"是均匀地慢，还是被写回 run
            // 偶发地堵出长尾"——读优先要压掉的正是后者。
            crate::diag::perf::record_blk_read_wait(waited as u64);
        }
    }
}

pub(super) struct SmpVirtIOBlock<T: Transport + Send + 'static> {
    engine: Arc<Engine<T>>,
}

impl<T: Transport + Send + 'static> SmpVirtIOBlock<T> {
    pub(super) fn new_interrupt(driver: VirtIOBlk<VirtioHal, T>) -> Self {
        Self::new(driver, WaitStrategy::Interrupt)
    }

    pub(super) fn new_polling(driver: VirtIOBlk<VirtioHal, T>) -> Self {
        Self::new(driver, WaitStrategy::Poll)
    }

    fn new(driver: VirtIOBlk<VirtioHal, T>, wait_strategy: WaitStrategy) -> Self {
        assert_eq!(driver.virt_queue_size() as usize, BLK_QUEUE_SIZE);
        let engine = Arc::new(Engine {
            state: SpinNoIrqLock::new(State {
                driver,
                slots: core::array::from_fn(|_| None),
                pending: VecDeque::new(),
                inflight: 0,
                inflight_bytes: 0,
                flush_inflight: false,
                pending_barriers: 0,
                pending_writebacks: 0,
                read_jump_credit: READ_JUMP_CREDIT,
            }),
            wait_strategy,
            event: PumpEvent::new(),
        });
        // 登记到自驱表。注册发生在 spawn pump 之前：此刻本引擎已经能接收提交，
        // 若先起 pump 后注册，中间窗口里的同步等待就还是只能干等调度器。
        SYNC_DRIVERS
            .lock()
            .push(engine.clone() as Arc<dyn EngineDriver + Send + Sync>);
        let pump = engine.clone();
        // 单设备 completion pump 固定 BSP：LA 轮询让出不再进 stealable；
        // RV IRQ 唤醒也不会在每次完成时踢一个随机空闲核。pump 只在
        // submit/complete 短临界区内运行，请求 future 仍可在全部用户核并发。
        crate::task::schedule::spawn_kernel_task_pinned(0, async move {
            pump.pump().await;
        });
        Self { engine }
    }

    #[inline]
    pub(super) fn capacity(&self) -> u64 {
        self.engine.state.lock().driver.capacity()
    }

    pub(super) fn enable_interrupts(&self) {
        self.engine.state.lock().driver.enable_interrupts();
    }

    /// Synchronous shutdown fence.  The executor has stopped, so request
    /// Wakers can no longer perform completion bookkeeping; drive the same
    /// virtqueue state machine locally until both hardware and software queues
    /// are empty.  Request memory remains owned by slots/pending throughout.
    pub(super) fn drain_async_io(&self) {
        let mut poll_backoff = 1usize;
        loop {
            if !self.engine.progress(None).has_work {
                return;
            }
            match self.engine.wait_strategy {
                WaitStrategy::Interrupt => Instruction::wait_for_interrupt(),
                WaitStrategy::Poll => {
                    for _ in 0..poll_backoff {
                        core::hint::spin_loop();
                    }
                    poll_backoff = poll_backoff.saturating_mul(2).min(MAX_POLL_BACKOFF);
                }
            }
        }
    }

    /// Hard IRQ half: acknowledge the level source and wake the process-context
    /// pump.  Descriptor recycling, DMA copy-back and frame deallocation are
    /// deliberately forbidden here.
    pub(super) fn handle_irq(&self) {
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::block_irq();
        let _ = self.engine.state.lock().driver.ack_interrupt();
        self.engine.event.signal();
    }

    pub(super) fn read_blocks(&self, block_id: usize, buf: &mut [u8]) {
        if crate::executor::IO_WFI_READY.load(core::sync::atomic::Ordering::Acquire) {
            let mut sector = block_id;
            for chunk in buf.chunks_mut(MAX_REQUEST_BYTES) {
                let request = IoRequest::read(sector, chunk.len());
                request.set_sync_cpu(Instruction::get_tp());
                self.engine.enqueue(request.clone());
                self.engine
                    .wait_sync(&request)
                    .expect("Error when reading VirtIOBlk");
                chunk.copy_from_slice(unsafe { request.data() });
                sector += chunk.len().div_ceil(crate::config::BLOCK_SIZE);
            }
        } else {
            let mut state = self.engine.state.lock();
            assert_eq!(
                state.inflight, 0,
                "runtime block request reached startup path"
            );
            assert!(
                state.pending.is_empty(),
                "pending block request reached startup path"
            );
            state
                .driver
                .read_blocks(block_id, buf)
                .expect("Error when reading VirtIOBlk");
        }
    }

    pub(super) fn write_blocks(&self, block_id: usize, buf: &[u8]) {
        if crate::executor::IO_WFI_READY.load(core::sync::atomic::Ordering::Acquire) {
            let mut sector = block_id;
            for chunk in buf.chunks(MAX_REQUEST_BYTES) {
                let request = IoRequest::write(sector, chunk);
                request.set_sync_cpu(Instruction::get_tp());
                self.engine.enqueue(request.clone());
                self.engine
                    .wait_sync(&request)
                    .expect("Error when writing VirtIOBlk");
                sector += chunk.len().div_ceil(crate::config::BLOCK_SIZE);
            }
        } else {
            let mut state = self.engine.state.lock();
            assert_eq!(
                state.inflight, 0,
                "runtime block request reached startup path"
            );
            assert!(
                state.pending.is_empty(),
                "pending block request reached startup path"
            );
            state
                .driver
                .write_blocks(block_id, buf)
                .expect("Error when writing VirtIOBlk");
        }
    }

    pub(super) fn read_blocks_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let engine = self.engine.clone();
        Box::pin(async move {
            let mut sector = block_id;
            for chunk in buf.chunks_mut(MAX_REQUEST_BYTES) {
                // Async side effects start on first poll, matching `async fn`.
                let request = IoRequest::read(sector, chunk.len());
                engine.enqueue(request.clone());
                RequestWait {
                    request: request.clone(),
                    finished: false,
                }
                .await
                .expect("Error when reading VirtIOBlk");
                chunk.copy_from_slice(unsafe { request.data() });
                sector += chunk.len().div_ceil(crate::config::BLOCK_SIZE);
            }
        })
    }

    pub(super) fn write_blocks_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = crate::devices::DevResult<()>> + Send + 'a>> {
        let engine = self.engine.clone();
        Box::pin(async move {
            let mut sector = block_id;
            for chunk in buf.chunks(MAX_REQUEST_BYTES) {
                let request = IoRequest::write(sector, chunk);
                engine.enqueue(request.clone());
                RequestWait {
                    request,
                    finished: false,
                }
                .await
                .map_err(crate::devices::as_dev_err)?;
                sector += chunk.len().div_ceil(crate::config::BLOCK_SIZE);
            }
            Ok(())
        })
    }

    /// Owned counterpart used by the ext4 writeback cache.  Normal filesystem
    /// blocks fit in one request, so the snapshot allocation moves directly
    /// into IoRequest and remains DMA-stable through completion.  Oversized
    /// callers retain the existing bounded-request compatibility path.
    pub(super) fn write_blocks_owned_async<'a>(
        &'a self,
        block_id: usize,
        data: Box<[u8]>,
    ) -> Pin<Box<dyn Future<Output = crate::devices::DevResult<()>> + Send + 'a>> {
        let engine = self.engine.clone();
        Box::pin(async move {
            if data.is_empty() {
                return Ok(());
            }
            if data.len() <= MAX_REQUEST_BYTES {
                let request = IoRequest::write_owned(block_id, data);
                engine.enqueue(request.clone());
                RequestWait {
                    request,
                    finished: false,
                }
                .await
                .map_err(crate::devices::as_dev_err)?;
                return Ok(());
            }

            let mut sector = block_id;
            for chunk in data.chunks(MAX_REQUEST_BYTES) {
                let request = IoRequest::write(sector, chunk);
                engine.enqueue(request.clone());
                RequestWait {
                    request,
                    finished: false,
                }
                .await
                .map_err(crate::devices::as_dev_err)?;
                sector += chunk.len().div_ceil(crate::config::BLOCK_SIZE);
            }
            Ok(())
        })
    }

    #[cfg(feature = "perfdiag")]
    pub(super) fn write_blocks_owned_async_profile<'a>(
        &'a self,
        block_id: usize,
        data: Box<[u8]>,
        origin_class: u8,
    ) -> Pin<Box<dyn Future<Output = crate::devices::DevResult<()>> + Send + 'a>> {
        let engine = self.engine.clone();
        Box::pin(async move {
            if data.is_empty() {
                return Ok(());
            }
            if data.len() <= MAX_REQUEST_BYTES {
                let request = IoRequest::write_owned_profile(block_id, data, origin_class);
                engine.enqueue(request.clone());
                RequestWait {
                    request,
                    finished: false,
                }
                .await
                .map_err(crate::devices::as_dev_err)?;
                return Ok(());
            }
            let mut sector = block_id;
            for chunk in data.chunks(MAX_REQUEST_BYTES) {
                let request = IoRequest::write(sector, chunk);
                request
                    .perf_origin_class
                    .store(origin_class, AtomicOrdering::Relaxed);
                engine.enqueue(request.clone());
                RequestWait {
                    request,
                    finished: false,
                }
                .await
                .map_err(crate::devices::as_dev_err)?;
                sector += chunk.len().div_ceil(crate::config::BLOCK_SIZE);
            }
            Ok(())
        })
    }

    /// FIFO device barrier.  This is a normal request token in the same queue,
    /// not a drain-until-idle loop: target writes already enqueued are before
    /// it and unrelated writes arriving later are behind it, so sustained
    /// compiler I/O cannot starve fsync.
    /// [同步屏障] `flush_async` 的同步孪生：把同一枚 Flush 请求排进同一条 FIFO，
    /// 然后**内联自驱**地等它完成，不 await、不依赖 pump 或后台回写任务被调度，
    /// 因此可以在持锁的同步上下文里调用而不死锁。
    ///
    /// 有界性：Flush 只是队列里的一枚普通令牌，它只等排在它之前、已经进入队列的
    /// 请求（设备侧至多 `MAX_INFLIGHT`=8 条在飞），此后新来的请求一律排在它后面，
    /// 因此持续的写入流量不会把它饿死，也不会退化成 drain-until-idle 的活锁。
    ///
    /// 启动期（`IO_WFI_READY == false`）走的是 virtio 同步阻塞路径，写本就已经
    /// 顺序落盘，直接返回即可——此时也没有执行器可供自驱。
    pub(super) fn direct_flush(&self) {
        if !crate::executor::IO_WFI_READY.load(core::sync::atomic::Ordering::Acquire) {
            return;
        }
        #[cfg(feature = "perfdiag")]
        let start = crate::diag::perf::ticks();
        let supported = self.engine.state.lock().driver.flush_supported();
        let request = IoRequest::flush(supported);
        request.set_sync_cpu(Instruction::get_tp());
        self.engine.enqueue(request.clone());
        self.engine
            .wait_sync(&request)
            .expect("Error when flushing VirtIOBlk");
        #[cfg(feature = "perfdiag")]
        {
            crate::diag::perf::inc_counter(crate::diag::perf::Counter::BlkDirectFlush);
            crate::diag::perf::add_counter(
                crate::diag::perf::Counter::BlkDirectFlushTicks,
                crate::diag::perf::ticks().wrapping_sub(start),
            );
        }
    }

    pub(super) fn flush_async<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = crate::devices::DevResult<()>> + Send + 'a>> {
        let engine = self.engine.clone();
        let supported = engine.state.lock().driver.flush_supported();
        Box::pin(async move {
            let request = IoRequest::flush(supported);
            engine.enqueue(request.clone());
            RequestWait {
                request,
                finished: false,
            }
            .await
            .map_err(crate::devices::as_dev_err)
        })
    }
}
