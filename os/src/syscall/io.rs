//! 输入输出类系统调用的内核侧落地

use alloc::{boxed::Box, string::ToString};
use alloc::{
    collections::{btree_map::BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use async_trait::async_trait;
use core::{
    cmp,
    future::Future,
    mem,
    num::NonZeroI64,
    pin::Pin,
    ptr::read,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll},
    time::Duration,
    usize,
};
use hal::instruction::{Instruction, InstructionHal};
use log::SetLoggerError;

use spin::{Lazy, Mutex};
use universal_hash::generic_array::functional;
use virtio_drivers::device::socket::SocketError;
use xmas_elf::reader;

use super::{SysError, SysResult};
use crate::fs::tmpfs::dentry::TmpDentry;
use crate::{
    fs::{
        vfs::{file::PollEvents, inode::InodeMode, File, FileShared},
        OpenFlags,
    },
    mm::UserMutPtr,
    signal::{
        msg_queue::{
            MqNotifyReg, MsgQAttr, MsgQError, MsgQueue, MsgQueueObject, Sigevent, MQ_FLAG_NONBLOCK,
            SIGEV_NONE, SIGEV_SIGNAL,
        },
        SigSet, SIGKILL, SIGSTOP,
    },
    sync::mutex::SpinNoIrqLock,
    task::{
        current_task,
        fs::{FdFlags, FdInfo},
        signal::SignalIntrFut,
        task::TaskBlock,
    },
    timer::{
        ffi::TimeSpec,
        get_current_time_duration,
        timed_task::{PendingFut, TimedTaskFut, TimedTaskRes},
    },
    utils::{suspend_now, user_path_to_string, DualSelect, SelectSide},
};
// 用户态指针编组与 fd 取文件统一走 uaccess 层，避免各 handler 重复实现
// `current_task → vm.lock → ensure_* → ok_or(EFAULT)` 流程。
// errno 优先级与并发锁时序保持原状（详见各 handler 内注释）。
use super::uaccess::{
    fd_downcast, fd_file, read_val, reader, reader_slice, try_kernel_bytes, write_val, writer,
    writer_slice,
};

#[cfg(feature = "field_trace")]
static SOCAT_PSELECT_PROBE_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Restores both the temporary signal mask and task run state on every exit,
/// including EFAULT after an asynchronous wait and future cancellation.
struct WaitSignalGuard {
    task: Arc<TaskBlock>,
    previous: SigSet,
    active: SigSet,
    restore_on_drop: bool,
}

impl WaitSignalGuard {
    fn install(task: Arc<TaskBlock>, requested: Option<SigSet>) -> Self {
        let previous = task.sig_manager.lock().get_sigmask();
        let mut active = requested.unwrap_or(previous);
        active.remove(SigSet::SIGKILL | SigSet::SIGSTOP);
        task.sig_manager.lock().set_sigmask(active);
        task.set_interruptable();
        task.set_wake_up_sigs(!active);
        Self {
            task,
            previous,
            active,
            restore_on_drop: true,
        }
    }

    fn mask(&self) -> SigSet {
        self.active
    }

    fn defer_restore_to_signal(mut self) {
        self.task.arm_wait_sigmask_restore(self.previous);
        self.restore_on_drop = false;
    }
}

impl Drop for WaitSignalGuard {
    fn drop(&mut self) {
        self.task.set_running();
        if self.restore_on_drop {
            self.task.sig_manager.lock().set_sigmask(self.previous);
        }
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[allow(missing_docs)]
pub struct PollFd {
    /// 需要观察的那个文件描述符
    fd: i32,
    /// 用户请求关注哪些事件
    events: PollEvents,
    /// 内核写回的真实发生事件
    revents: PollEvents,
}
/// 针对一批文件做轮询的异步任务
pub struct PPollFuture {
    /// Original pollfd slot, requested events and open-file description.
    /// Keeping the original slot is essential because negative/invalid fds
    /// are omitted from this compact watch list.
    polls: Vec<(usize, PollEvents, Arc<dyn File>)>,
}

impl Future for PPollFuture {
    type Output = Vec<(usize, PollEvents)>;

    fn poll(
        self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
        let me = unsafe { self.get_unchecked_mut() };
        // ★ Bug #44 修复：每经过一次 poll 都需要亲自踢一下网络后端。
        // 否则在 ppoll/pselect 挂起的这段时间里，新到的网络帧没人去消费，TCP 的状态机就推不动了
        // （路径大致是：对端发包 → 帧卡在 loopback_queue → 无人 poll → 数据进不到 rx_buf）。
        // ★ [C3] 仅当确有 fd 被监视时才驱动网络栈：无 fd 的 ppoll（纯超时睡眠）无需空驱网络栈
        //   （否则在忙轮询睡眠下会高频空转整个协议栈）；net 另有 per-core NetIrqTask 驱动。
        if !me.polls.is_empty() {
            crate::net::get_backend().poll();
        }

        let waker = cx.waker().clone();
        // ★ waker 驱动：在判断是否就绪的同时，把当前 waker 登记进 socket 的事件源（替代死循环忙轮询）
        let fired: Vec<(usize, PollEvents)> = me
            .polls
            .iter()
            .filter_map(|(slot, interest, handle)| {
                match unsafe {
                    Pin::new_unchecked(&mut handle.poll_with_waker(*interest, &waker)).poll(cx)
                } {
                    Poll::Pending => unreachable!(),
                    Poll::Ready(got) => (!got.is_empty()).then_some((*slot, got)),
                }
            })
            .collect();
        // ★ 纯事件驱动：waker 已由 poll_with_waker 注册到各 socket 事件源，直接挂起等唤醒，
        //   不再 wake_by_ref 自重排空转。根因（current_task() 的 &Arc 跨 await 悬垂）已修复
        //   （改为 .clone() 持有 owned Arc），跨核唤醒不再触发 UAF。见 project_select_busypoll_pathology。
        match fired.is_empty() {
            true => Poll::Pending,
            false => Poll::Ready(fired),
        }
    }
}

/// syscall: ppoll
/// 阻塞等待，直到指定的一组文件描述符中有任意一个达到可进行 I/O 的状态。
pub async fn sys_ppoll(
    fds: usize,
    nfds: usize,
    timeout_ts: usize,
    sigmask: usize,
    sigsetsize: usize,
) -> SysResult {
    if nfds > i32::MAX as usize {
        return Err(SysError::EINVAL);
    }
    let cur = current_task().unwrap().clone();
    let nofile_limit = cur.rlimits.lock()[crate::syscall::misc::Resource::NOFILE as usize].rlim_cur;
    if nfds > nofile_limit {
        return Err(SysError::EINVAL);
    }

    // 把用户态那批 PollFd 拷一份到内核，处理完再整体写回。
    // ★ 编组收敛：写探测句柄改由 writer_slice 取（句柄不持锁，可在锁外续用），
    //   errno 顺序仍是「nfds<0 的 EINVAL → fds 不可写的 EFAULT」不变。
    drop(writer_slice::<PollFd>(fds, nfds)?);
    let fd_input = reader_slice::<PollFd>(fds, nfds)?;
    let mut pollfds = Vec::new();
    pollfds
        .try_reserve_exact(nfds)
        .map_err(|_| SysError::ENOMEM)?;
    pollfds.extend_from_slice(fd_input.to_ref());
    drop(fd_input);

    // 各点读相互独立、原本各自单独取一次 vm 锁；这里逐个塌缩为 read_val（探测可读 + 拷出），
    // 时序等价（仍是一访问一加解锁），且 EFAULT(不可读) 仍先于 EINVAL(ts 非法) 触发。
    let deadline = match timeout_ts {
        0 => None,
        p => {
            let ts = read_val::<TimeSpec>(p)?;
            if !ts.is_valid() {
                return Err(SysError::EINVAL);
            }
            Some(ts)
        }
    };

    let req_mask = match sigmask {
        0 => None,
        p => {
            if sigsetsize != core::mem::size_of::<SigSet>() {
                return Err(SysError::EINVAL);
            }
            Some(read_val::<SigSet>(p)?)
        }
    };

    // 逐个把合法 fd 对应的文件加入待轮询集合；非法的就地标记 INVAL。
    let mut watch_list = Vec::<(usize, PollEvents, Arc<dyn File>)>::new();
    watch_list
        .try_reserve_exact(nfds)
        .map_err(|_| SysError::ENOMEM)?;
    for (slot, pf) in pollfds.iter_mut().enumerate() {
        pf.revents = PollEvents::empty();
        // fd<0 的槽位整段跳过（不取文件、不标 INVAL）；其余照旧逐个 fd_file 探测。
        let Ok(fd) = usize::try_from(pf.fd) else {
            continue;
        };
        // fd_file 取文件失败一律折成 INVAL revents（不暴露具体 errno），与原 `_ =>` 臂等价。
        if let Ok(f) = fd_file(fd) {
            watch_list.push((slot, pf.events, f));
        } else {
            pf.revents |= PollEvents::INVAL;
        }
    }

    let invalid_n = pollfds
        .iter()
        .filter(|p| p.revents.contains(PollEvents::INVAL))
        .count();
    if invalid_n != 0 {
        // POLLNVAL makes poll nonblocking, but it does not suppress readiness
        // on the other descriptors in the same array.  Snapshot every valid
        // entry once so the return count and revents match Linux when an
        // invalid and a ready fd are mixed in one call.
        if !watch_list.is_empty() {
            crate::net::get_backend().poll();
        }
        let mut ready_n = invalid_n;
        for (slot, interest, file) in &watch_list {
            let ready = file.base_poll(*interest).await;
            pollfds[*slot].revents |= ready;
            ready_n += (!ready.is_empty()) as usize;
        }
        writer_slice::<PollFd>(fds, nfds)?
            .to_mut()
            .copy_from_slice(&pollfds);
        return Ok(ready_n as isize);
    }

    let wait_guard = WaitSignalGuard::install(cur.clone(), req_mask);
    let use_mask = wait_guard.mask();

    let make_sig_fut = || SignalIntrFut {
        task: cur.clone(),
        mask: use_mask,
    };

    // nfds == 0：没有 fd 要看，退化成纯睡眠 / 纯信号等待。
    if nfds == 0 {
        let Some(dl) = deadline else {
            let _ = make_sig_fut().await;
            wait_guard.defer_restore_to_signal();
            return Err(SysError::EINTR);
        };

        let winner =
            DualSelect::new(TimedTaskFut::new(dl.into(), PendingFut {}), make_sig_fut()).await;
        return match winner {
            SelectSide::Output1(_) => {
                writer_slice::<PollFd>(fds, nfds)?
                    .to_mut()
                    .copy_from_slice(&pollfds);
                Ok(pollfds.iter().filter(|p| !p.revents.is_empty()).count() as isize)
            }
            SelectSide::Output2(_) => {
                wait_guard.defer_restore_to_signal();
                Err(SysError::EINTR)
            }
        };
    }

    let poll_fut = PPollFuture { polls: watch_list };

    // 有 fd 要看：超时分支多挂一个定时器，无超时分支只跟信号竞争。
    let done_list = match deadline {
        Some(dl) => {
            match DualSelect::new(TimedTaskFut::new(dl.into(), poll_fut), make_sig_fut()).await {
                SelectSide::Output1(TimedTaskRes::OK(rdy)) => rdy,
                SelectSide::Output1(TimedTaskRes::TimedOut) => {
                    writer_slice::<PollFd>(fds, nfds)?
                        .to_mut()
                        .copy_from_slice(&pollfds);
                    return Ok(0);
                }
                SelectSide::Output2(_) => {
                    wait_guard.defer_restore_to_signal();
                    return Err(SysError::EINTR);
                }
            }
        }
        None => match DualSelect::new(poll_fut, make_sig_fut()).await {
            SelectSide::Output1(rdy) => rdy,
            SelectSide::Output2(_) => {
                wait_guard.defer_restore_to_signal();
                return Err(SysError::EINTR);
            }
        },
    };

    let n_ready = done_list.len();
    for (pos, ev) in done_list.into_iter() {
        pollfds[pos].revents |= ev;
    }
    writer_slice::<PollFd>(fds, nfds)?
        .to_mut()
        .copy_from_slice(&pollfds);

    drop(wait_guard);
    Ok(n_ready as isize)
    // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/syscall/io.rs
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
/// fd set struct
pub struct FdSet {
    /// a set of bits representing the file descriptors status
    pub fds_bits: [usize; FD_SET_LEN],
}
/// fd set size
pub const FD_SET_SIZE: usize = 1024;
/// fd set length
pub const FD_SET_LEN: usize = FD_SET_SIZE / (8 * core::mem::size_of::<usize>());

// ★ 第七次改动-0：为 pselect6 的第六个参数补一个 ABI 包装结构。
//   改动前：根本没有 `PSelect6SigMaskArg`，`sys_pselect6` 把第六参数直接解读成 `*const SigSet`。
//   改动后：定义出 `{ sigmask, sigsetsize }` 这对字段，正好和 Linux 内核里 pselect6 第六参数的内存布局一致。
//   为什么要改：LTP 的 pselect 用例是经由 libc wrapper 发起的，实际传进来的是这个包装结构体的地址；
//   缺了它，后面解析信号 mask 就会出错。本轮先把这个 ABI 结构补齐，再在 syscall 入口处去读它。
#[derive(Clone, Copy)]
#[repr(C)]
struct PSelect6SigMaskArg {
    sigmask: usize,
    sigsetsize: usize,
}

impl FdSet {
    /// clear all bits in the set
    pub fn clear(&mut self) {
        self.fds_bits.fill(0);
    }
    /// 把指定 fd 放进集合：算出它落在数组的哪一个字、字内的第几位，再把那一位置 1
    pub fn mark_fd(&mut self, fd: usize) {
        let (word, off) = (fd / 64, fd % 64);
        self.fds_bits[word] |= 1usize << off;
    }
    /// 判断给定 fd 是否已经在集合中被置位
    pub fn is_set(&self, fd: usize) -> bool {
        let (word, off) = (fd / 64, fd % 64);
        self.fds_bits[word] & (1usize << off) != 0
    }
}

/// 同时盯住多个文件描述符，挂起到其中一个（或多个）对某类 I/O
/// 操作（比如可读入数据）变为“就绪”为止。
// ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/syscall/io.rs
pub async fn sys_pselect6(
    nfds: i32,
    readfds_ptr: usize,
    writefds_ptr: usize,
    exceptfds_ptr: usize,
    timeout_ptr: usize,
    sigmask_ptr: usize,
) -> SysResult {
    if nfds < 0 || nfds as usize > FD_SET_SIZE {
        return Err(SysError::EINVAL);
    }
    let tsk = current_task().unwrap().clone();
    let nofile_limit = tsk.rlimits.lock()[crate::syscall::misc::Resource::NOFILE as usize].rlim_cur;
    if nfds as usize > nofile_limit {
        return Err(SysError::EINVAL);
    }

    // 依次验证可写并按值导入三个输入集合。所有句柄都在首次 await 前释放；醒来后
    // 再重新探测并写回，避免另一线程 munmap 后仍使用旧裸指针。
    let import_set = |ptr: usize| -> Result<Option<FdSet>, SysError> {
        if ptr == 0 {
            return Ok(None);
        }
        drop(writer::<FdSet>(ptr)?);
        Ok(Some(read_val::<FdSet>(ptr)?))
    };
    let rd_set = import_set(readfds_ptr)?;
    let wr_set = import_set(writefds_ptr)?;
    let ex_set = import_set(exceptfds_ptr)?;

    let tmo = match timeout_ptr {
        0 => None,
        p => Some(read_val::<TimeSpec>(p)?),
    };

    // ★ 第七次改动-1：按照 Linux pselect6 的 ABI 来拆第六参数。
    //   改动前：直接 `Some(UserMutPtr::new(sigmask_ptr as *const SigSet).ensure_read(...)? )`。
    //   改动后：先把第六参数当成 `{ sigmask: *const kernel_sigset_t, sigsetsize }` 解出来，
    //   校验过 sigsetsize 之后，才去读取真正的 SigSet。
    //   为什么要改：LTP 的 `pselect01/pselect01_64` 走的是 libc 调用 Linux `pselect6` 的 ABI；glibc/musl
    //   传进来的是包装结构体的地址，而非裸的 sigset_t 指针。老写法会把包装结构的首字段
    //   错当成信号位图来读，结果 mask/timeout/EINTR 这几条路径都跟 Linux 对不上。本轮属于 P0-4 的
    //   小步纠偏，并不去重构整个信号系统，只把官方 pselect 入口的 ABI 修对。
    // ★ 编组收敛：外层包装结构按值拷出（read_val），内层 SigSet 仍取读句柄（reader，留待后续
    //   .to_ref()）。校验顺序逐字保留：先 EFAULT(读包装结构) → sigmask==0 早退 →
    //   EINVAL(sigsetsize 不符) → 再 EFAULT(读内层 SigSet)，与原分支一一对应。
    let fresh_mask = match sigmask_ptr {
        0 => None,
        p => {
            let mask_arg = read_val::<PSelect6SigMaskArg>(p)?;
            match mask_arg.sigmask {
                0 => None,
                sp => {
                    if mask_arg.sigsetsize != core::mem::size_of::<SigSet>() {
                        return Err(SysError::EINVAL);
                    }
                    Some(read_val::<SigSet>(sp)?)
                }
            }
        }
    };

    // 把三个输入 fd_set 折算成逐 fd 的事件集合：read→IN、write→OUT、
    // ★ 第七次改动-2：except→PRI（exceptfds 也参与轮询，以触发异常条件）。
    //   改动前：只取 readfds/writefds，exceptfds 仅在返回前被 clear，根本没参与轮询事件。
    //   为什么要改：rustfly 的 `sys_pselect6` 会把 exceptfds 算进事件集合；官方 select 语义要求
    //   exceptfds 能触发异常条件。本轮把这条低风险语义补上，免得 pselect 长尾因 fd_set 同步不全丢分。
    let mut watch = Vec::<(usize, PollEvents, Arc<dyn File>)>::with_capacity(nfds as usize);
    for fdi in 0..nfds as usize {
        let mut evs = PollEvents::empty();
        for (set, bit) in [
            (rd_set.as_ref(), PollEvents::IN),
            (wr_set.as_ref(), PollEvents::OUT),
            (ex_set.as_ref(), PollEvents::PRI),
        ] {
            evs.set(bit, set.is_some_and(|set| set.is_set(fdi)));
        }
        if evs.is_empty() {
            continue;
        }
        let fobj = tsk.with_fd_table(|tb| tb.get_file(fdi))?;
        watch.push((fdi, evs, fobj));
    }

    let wait_guard = WaitSignalGuard::install(tsk.clone(), fresh_mask);
    let intr_fut = SignalIntrFut {
        task: tsk.clone(),
        mask: wait_guard.mask(),
    };
    let psel_fut = PSelectFuture { polls: watch };

    let outcome = match tmo {
        Some(tmo) => {
            if !tmo.is_valid() {
                return Err(SysError::EINVAL);
            }
            match DualSelect::new(TimedTaskFut::new(tmo.into(), psel_fut), intr_fut).await {
                SelectSide::Output1(TimedTaskRes::OK(rdy)) => rdy,
                SelectSide::Output1(TimedTaskRes::TimedOut) => {
                    let empty = FdSet {
                        fds_bits: [0; FD_SET_LEN],
                    };
                    for ptr in [readfds_ptr, writefds_ptr, exceptfds_ptr] {
                        if ptr != 0 {
                            write_val(ptr, empty)?;
                        }
                    }
                    return Ok(0);
                }
                SelectSide::Output2(_) => {
                    wait_guard.defer_restore_to_signal();
                    return Err(SysError::EINTR);
                }
            }
        }
        None => match DualSelect::new(psel_fut, intr_fut).await {
            SelectSide::Output1(rdy) => rdy,
            SelectSide::Output2(_) => {
                wait_guard.defer_restore_to_signal();
                return Err(SysError::EINTR);
            }
        },
    };

    drop(wait_guard);

    let empty = FdSet {
        fds_bits: [0; FD_SET_LEN],
    };
    let mut rd_out = (readfds_ptr != 0).then_some(empty);
    let mut wr_out = (writefds_ptr != 0).then_some(empty);
    let mut ex_out = (exceptfds_ptr != 0).then_some(empty);

    // 每个就绪 fd 在对应集合中分别标位，但返回值只按描述符计数。
    // 同一个 fd 同时可读、可写仍只贡献 1；Linux select(2) 的结果不是
    // 三个集合中置位数的总和。
    // ★ 第七次改动-3：PRI 命中要写回 exceptfds，确保三个集合双向同步。
    //   改动前：只按 IN/HUP 写回 readfds、只按 OUT 写回 writefds，exceptfds 一直保持 clear。
    //   pselect 的三个 fd_set 都必须双向同步，否则处于异常条件的 fd 会被内核默默吞掉。
    let mut count = 0;
    for (fdi, evs) in outcome {
        // 表驱动：读集按 IN|HUP 命中、写集按 OUT、异常集按 PRI；
        // 各集分别标位，最后仅为该 fd 累加一次。
        let lanes = [
            (
                rd_set.as_ref().is_some_and(|set| set.is_set(fdi))
                    && evs.intersects(PollEvents::IN | PollEvents::HUP | PollEvents::RDHUP),
                rd_out.as_mut(),
            ),
            (
                wr_set.as_ref().is_some_and(|set| set.is_set(fdi)) && evs.contains(PollEvents::OUT),
                wr_out.as_mut(),
            ),
            (
                ex_set.as_ref().is_some_and(|set| set.is_set(fdi)) && evs.contains(PollEvents::PRI),
                ex_out.as_mut(),
            ),
        ];
        let mut descriptor_ready = false;
        for (hit, sink) in lanes {
            if let (true, Some(set)) = (hit, sink) {
                set.mark_fd(fdi);
                descriptor_ready = true;
            }
        }
        count += descriptor_ready as isize;
    }
    #[cfg(feature = "field_trace")]
    {
        let comm = crate::syscall::misc::task_comm_string(&tsk);
        if comm.starts_with("socat") {
            let seq = SOCAT_PSELECT_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
            if seq < 512 {
                crate::println!(
                    "[SOCAT_PSELECT_PROBE] seq={} tid={} nfds={} count={} in=({:#x},{:#x},{:#x}) out=({:#x},{:#x},{:#x}) timeout={}",
                    seq,
                    tsk.gettid(),
                    nfds,
                    count,
                    rd_set.as_ref().map_or(0, |set| set.fds_bits[0]),
                    wr_set.as_ref().map_or(0, |set| set.fds_bits[0]),
                    ex_set.as_ref().map_or(0, |set| set.fds_bits[0]),
                    rd_out.as_ref().map_or(0, |set| set.fds_bits[0]),
                    wr_out.as_ref().map_or(0, |set| set.fds_bits[0]),
                    ex_out.as_ref().map_or(0, |set| set.fds_bits[0]),
                    timeout_ptr != 0,
                );
            }
        }
    }
    for (ptr, output) in [
        (readfds_ptr, rd_out),
        (writefds_ptr, wr_out),
        (exceptfds_ptr, ex_out),
    ] {
        if let Some(output) = output {
            write_val(ptr, output)?;
        }
    }
    Ok(count)
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/io.rs
}

/// select future for aysnc select system call
pub struct PSelectFuture {
    polls: Vec<(usize, PollEvents, Arc<dyn File>)>,
}

impl Future for PSelectFuture {
    type Output = Vec<(usize, PollEvents)>;

    /// 返回那些已经就绪的项构成的向量；若一个都没就绪，则返回 `Poll::Pending`。
    ///
    /// ★ 修复：在没有任何事件就绪时，不能简单地返回 Poll::Pending 然后就此永远睡死。
    /// 原因是网络栈里 socket 状态的变化并没有配套的 waker 通知机制，
    /// 一旦返回 Pending，就再没有谁能把这个 future 重新唤醒。
    /// 对策是：每次 poll 都主动驱动一遍网络栈，并借助 wake_by_ref 把自己重新排进调度。
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let me = unsafe { self.get_unchecked_mut() };
        #[cfg(feature = "field_trace")]
        let control_watch = me.polls.iter().find_map(|(fd, events, file)| {
            let socket = file.downcast_ref::<crate::net::socket::Socket>()?;
            let crate::net::socket::Sock::TCP(tcp) = &socket.sk else {
                return None;
            };
            let handle = tcp.handle()?;
            let local = tcp.local_addr().ok()?;
            let remote = tcp.peer_addr().ok()?;
            (local.port == 12865 || remote.port == 12865)
                .then_some((*fd, *events, handle, local, remote))
        });
        #[cfg(feature = "field_trace")]
        if let Some((fd, events, handle, local, remote)) = control_watch {
            let task = crate::task::current_task();
            let tid = task.as_ref().map_or(0, |task| task.gettid());
            crate::println!(
                "[NETWAIT PSELECT_POLL] tid={} fd={} handle={} {} <-> {} events={:#x} watched={}",
                tid,
                fd,
                handle,
                local,
                remote,
                events.bits(),
                me.polls.len(),
            );
        }
        // ★ Bug #44 修复：每回 poll 这个 Future 时都得把网络栈推一下
        // 道理和 PPollFuture 一样：pselect 挂起期间没人去处理网络帧
        // ★ [C3] 仅当确有 fd 被监视时才驱动网络栈：无 fd 的 pselect（iozone 屏障用 select(0,NULL...) 当
        //   usleep）无需空驱网络栈；net 另有 per-core NetIrqTask 驱动。
        if !me.polls.is_empty() {
            crate::net::get_backend().poll();
        }

        let waker = cx.waker().clone();
        // ★ waker 驱动：在探测就绪与否的同时，把 waker 登记到 socket 事件源（取代纯忙轮询）
        let hits: Vec<(usize, PollEvents)> = me
            .polls
            .iter()
            .filter_map(|(fdi, interest, handle)| {
                match unsafe {
                    Pin::new_unchecked(&mut handle.poll_with_waker(*interest, &waker)).poll(cx)
                } {
                    Poll::Pending => unreachable!(),
                    Poll::Ready(got) => {
                        // HUP/ERR may be reported regardless of the poll mask,
                        // but select must never manufacture a bit in an fd_set
                        // the caller did not supply for that descriptor.  In
                        // particular, a HUP on a write-only watch must not be
                        // returned in readfds.
                        let mut selected = PollEvents::empty();
                        if interest.contains(PollEvents::IN) {
                            selected |=
                                got & (PollEvents::IN | PollEvents::HUP | PollEvents::RDHUP);
                        }
                        if interest.contains(PollEvents::OUT) {
                            selected |= got & PollEvents::OUT;
                        }
                        if interest.contains(PollEvents::PRI) {
                            selected |= got & PollEvents::PRI;
                        }
                        (!selected.is_empty()).then_some((*fdi, selected))
                    }
                }
            })
            .collect();
        // ★ 纯事件驱动：waker 已注册到各 socket 事件源，直接挂起等唤醒（根因 current_task &Arc
        //   跨 await 悬垂已修），不再 wake_by_ref 空转。
        #[cfg(feature = "field_trace")]
        if let Some((fd, _events, handle, local, remote)) = control_watch {
            let task = crate::task::current_task();
            let tid = task.as_ref().map_or(0, |task| task.gettid());
            crate::println!(
                "[NETWAIT PSELECT_RESULT] tid={} fd={} handle={} {} <-> {} ready={} hits={}",
                tid,
                fd,
                handle,
                local,
                remote,
                hits.iter().any(|(hit_fd, _)| *hit_fd == fd),
                hits.len(),
            );
        }
        if hits.is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(hits)
        }
    }
}

bitflags! {
    // 对应内核头文件 <uapi/linux/eventpoll.h> 中的定义
    // ★[借鉴·Chronix] 下 23 行沿用自 Chronix:os/src/syscall/io.rs
    pub struct EPollEvents: u32 {
        const EPOLLIN	    = 0x00000001;
        const EPOLLPRI	    = 0x00000002;
        const EPOLLOUT	    = 0x00000004;
        const EPOLLERR	    = 0x00000008;
        const EPOLLHUP	    = 0x00000010;
        const EPOLLNVAL	    = 0x00000020;
        const EPOLLRDNORM	= 0x00000040;
        const EPOLLRDBAND	= 0x00000080;
        const EPOLLWRNORM	= 0x00000100;
        const EPOLLWRBAND	= 0x00000200;
        const EPOLLMSG	    = 0x00000400;
        const EPOLLRDHUP	= 0x00002000;
        // input flags
        const EPOLL_URING_WAKE  = 0x08000000;
        const EPOLLEXCLUSIVE    = 0x10000000;
        const EPOLLWAKEUP       = 0x20000000;
        const EPOLLONESHOT      = 0x40000000;
        const EPOLLET           = 0x80000000;
    }
}

impl EPollEvents {
    // 去掉那些仅作输入用途的控制标志
    pub fn remove_input(&mut self) -> Self {
        let input_only = [
            EPollEvents::EPOLL_URING_WAKE,
            EPollEvents::EPOLLEXCLUSIVE,
            EPollEvents::EPOLLWAKEUP,
            EPollEvents::EPOLLONESHOT,
            EPollEvents::EPOLLET,
        ]
        .into_iter()
        .fold(EPollEvents::empty(), |acc, f| acc | f);
        self.difference(input_only)
        // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/syscall/io.rs
    }
}

#[derive(Clone, Copy)]
#[repr(C, packed(4))]
pub struct EPollEvent {
    events: EPollEvents,
    _pad: u32,
    data: u64,
}

// RV64/LA64 expose a 16-byte event with data at offset 8, but the UAPI
// object's alignment is only 4 bytes (Go's riscv64 runtime models this as
// Events + 4-byte pad + [8]byte Data).  packed(4) preserves both facts and
// accepts valid 4-byte-aligned user buffers without shifting Data.
const _: () = assert!(core::mem::size_of::<EPollEvent>() == 16);
const _: () = assert!(core::mem::align_of::<EPollEvent>() == 4);

#[derive(Clone)]
pub struct EPollFd {
    file: Weak<dyn File>,
    event: EPollEvent,
}

type EPollKey = (usize, usize);

fn epoll_key(fd: usize, file: &Arc<dyn File>) -> EPollKey {
    (fd, Arc::as_ptr(file) as *const () as usize)
}

static NEXT_EPOLL_ID: AtomicUsize = AtomicUsize::new(1);
static EPOLL_GRAPH_LOCK: Mutex<()> = Mutex::new(());

// epoll 机制对应的内核实例
pub struct EPollInstance {
    interest: SpinNoIrqLock<BTreeMap<EPollKey, EPollFd>>,
    ready: SpinNoIrqLock<VecDeque<(EPollKey, EPollEvent)>>,
    /// `EPOLLONESHOT` 条目在一次事件交付后保持禁用，直到 `MOD` 重新装载。
    oneshot_disabled: SpinNoIrqLock<BTreeSet<EPollKey>>,
    // 每 fd 上次上报的就绪位与事件代数，用于 EPOLLET 只报告新边沿。
    // 这是 epoll 的基础 ABI，不得随网络诊断 feature 开关而改变。
    et_last: SpinNoIrqLock<BTreeMap<EPollKey, (EPollEvents, usize)>>,
    id: usize,
    file_inner: FileShared,
}

impl EPollInstance {
    pub fn new(fd_flags: FdFlags) -> Self {
        let _ = fd_flags;

        Self {
            interest: SpinNoIrqLock::new(BTreeMap::new()),
            ready: SpinNoIrqLock::new(VecDeque::new()),
            oneshot_disabled: SpinNoIrqLock::new(BTreeSet::new()),
            et_last: SpinNoIrqLock::new(BTreeMap::new()),
            id: NEXT_EPOLL_ID.fetch_add(1, Ordering::Relaxed),
            file_inner: FileShared {
                dentry: TmpDentry::new("", None),
                offset: AtomicUsize::new(0),
                // close-on-exec belongs to FdInfo, not the shared open-file
                // description.
                flags: SpinNoIrqLock::new(OpenFlags::empty()),
            },
        }
    }

    pub fn add(&self, fd: usize, event: EPollEvent, file: Arc<dyn File>) -> Result<(), SysError> {
        use alloc::collections::btree_map::Entry;
        let key = epoll_key(fd, &file);
        match self.interest.lock().entry(key) {
            Entry::Occupied(mut slot) => {
                if slot.get().file.upgrade().is_some() {
                    return Err(SysError::EEXIST);
                }
                slot.insert(EPollFd {
                    file: Arc::downgrade(&file),
                    event,
                });
            }
            Entry::Vacant(slot) => {
                slot.insert(EPollFd {
                    file: Arc::downgrade(&file),
                    event,
                });
            }
        }
        self.et_last.lock().remove(&key); // 新注册:清陈旧 ET 状态,保证首个边沿被上报
        self.oneshot_disabled.lock().remove(&key);
        self.ready.lock().retain(|(ready_key, _)| *ready_key != key);
        Ok(())
    }

    fn remove_key(&self, key: EPollKey) -> Result<(), SysError> {
        self.interest.lock().remove(&key).ok_or(SysError::ENOENT)?;
        self.et_last.lock().remove(&key);
        self.oneshot_disabled.lock().remove(&key);
        self.ready.lock().retain(|(ready_key, _)| *ready_key != key);
        Ok(())
    }

    pub fn remove(&self, fd: usize, file: &Arc<dyn File>) -> Result<(), SysError> {
        self.remove_key(epoll_key(fd, file))
    }

    pub fn modify(
        &self,
        fd: usize,
        event: EPollEvent,
        file: &Arc<dyn File>,
    ) -> Result<(), SysError> {
        let key = epoll_key(fd, file);
        let mut tbl = self.interest.lock();
        let entry = tbl.get_mut(&key).ok_or(SysError::ENOENT)?;
        entry.event = event;
        drop(tbl);
        self.oneshot_disabled.lock().remove(&key);
        self.et_last.lock().remove(&key);
        self.ready.lock().retain(|(ready_key, _)| *ready_key != key);
        Ok(())
    }

    fn snapshot(&self) -> Result<Vec<(EPollKey, EPollFd)>, SysError> {
        let mut entries = Vec::new();
        loop {
            let table = self.interest.lock();
            if entries.capacity() < table.len() {
                let needed = table.len() - entries.capacity();
                drop(table);
                entries
                    .try_reserve_exact(needed)
                    .map_err(|_| SysError::ENOMEM)?;
                continue;
            }
            entries.extend(table.iter().map(|(&key, entry)| (key, entry.clone())));
            return Ok(entries);
        }
    }

    fn enqueue_ready(&self, mut fired: Vec<(EPollKey, EPollEvent)>) -> Result<(), SysError> {
        loop {
            let mut ready = self.ready.lock();
            let needed = ready
                .len()
                .checked_add(fired.len())
                .ok_or(SysError::ENOMEM)?;
            if ready.capacity() >= needed {
                ready.extend(fired);
                return Ok(());
            }
            drop(ready);

            let mut expanded = VecDeque::new();
            expanded
                .try_reserve_exact(needed)
                .map_err(|_| SysError::ENOMEM)?;
            let mut ready = self.ready.lock();
            if expanded.capacity() < ready.len().saturating_add(fired.len()) {
                continue;
            }
            expanded.extend(ready.drain(..));
            expanded.extend(fired.drain(..));
            *ready = expanded;
            return Ok(());
        }
    }

    /// 把至多 `maxevents` 个就绪项搬入内核 Vec。容量在 drain 前以 fallible
    /// 方式取得，分配失败不会丢 ready 队列中的事件。
    pub fn take_ready(&self, maxevents: usize) -> Result<Vec<EPollEvent>, SysError> {
        let mut output = Vec::new();
        output
            .try_reserve_exact(maxevents.min(self.ready.lock().len()))
            .map_err(|_| SysError::ENOMEM)?;
        while output.len() < maxevents {
            let Some((key, event)) = self.ready.lock().pop_front() else {
                break;
            };
            let alive = self
                .interest
                .lock()
                .get(&key)
                .and_then(|entry| entry.file.upgrade())
                .is_some();
            if alive {
                output.push(event);
            } else {
                let _ = self.remove_key(key);
            }
        }
        Ok(output)
    }
}

unsafe impl Send for EPollInstance {}
unsafe impl Sync for EPollInstance {}

#[async_trait]
impl File for EPollInstance {
    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EBADF)
    }
    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EBADF)
    }
    async fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EBADF)
    }
    async fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        let _ = (offset, buf);
        Err(SysError::EBADF)
    }
    fn readable(&self) -> bool {
        false
    }
    fn writable(&self) -> bool {
        false
    }
    fn file_inner(&self) -> &FileShared {
        &self.file_inner
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if !events.contains(PollEvents::IN) {
            return PollEvents::empty();
        }
        if !self.ready.lock().is_empty() {
            return PollEvents::IN;
        }
        let Ok(entries) = self.snapshot() else {
            return PollEvents::ERR;
        };
        for (_, entry) in entries {
            if let Some(file) = entry.file.upgrade() {
                if !file.epoll(entry.event.events).await.is_empty() {
                    return PollEvents::IN;
                }
            }
        }
        PollEvents::empty()
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        if !events.contains(PollEvents::IN) {
            return PollEvents::empty();
        }
        if !self.ready.lock().is_empty() {
            return PollEvents::IN;
        }
        let Ok(entries) = self.snapshot() else {
            return PollEvents::ERR;
        };
        for (_, entry) in entries {
            if let Some(file) = entry.file.upgrade() {
                if !file
                    .epoll_with_waker(entry.event.events, waker)
                    .await
                    .is_empty()
                {
                    return PollEvents::IN;
                }
            }
        }
        PollEvents::empty()
    }
}

// 给当前任务挂一个新的 epoll 实例，按指定 FdFlags 落进 fd 表并返回分配到的 fd。
fn install_epoll(flags: FdFlags) -> SysResult {
    let tsk = current_task().unwrap().clone();
    // ★[fd竞态根治] alloc+install 单闭包原子化(详见 sys_openat)。
    let new_fd = tsk.with_mut_fd_table(|t| {
        let fd = t.alloc_fd()?;
        t.put_file(fd, FdInfo::new(Arc::new(EPollInstance::new(flags)), flags))?;
        Ok::<usize, SysError>(fd)
    })?;
    log::info!("task {} get epoll instance fd {}", tsk.tid(), new_fd);
    Ok(new_fd as isize)
}

pub fn sys_epoll_create(size: isize) -> SysResult {
    if size <= 0 {
        return Err(SysError::EINVAL);
    }
    install_epoll(FdFlags::empty())
}

pub fn sys_epoll_create1(flags: usize) -> SysResult {
    const EPOLL_CLOEXEC: usize = OpenFlags::O_CLOEXEC.bits() as usize;
    match flags {
        0 => sys_epoll_create(1),
        EPOLL_CLOEXEC => install_epoll(FdFlags::CLOEXEC),
        _ => Err(SysError::EINVAL),
    }
}

const EPOLL_CTL_ADD: usize = 1;
const EPOLL_CTL_DEL: usize = 2;
const EPOLL_CTL_MOD: usize = 3;

fn epoll_target_supported(tgt: &Arc<dyn File>) -> bool {
    // Anonymous event sources commonly use a tmpfs FILE inode merely as a
    // FileShared anchor.  Admit only types that implement real readiness;
    // ordinary files/directories and inert anonymous handles remain EPERM.
    if tgt.downcast_ref::<crate::syscall::fd::EventFd>().is_some()
        || tgt.downcast_ref::<crate::net::socket::Socket>().is_some()
        || tgt.downcast_ref::<crate::syscall::fd::SignalFd>().is_some()
        || tgt.downcast_ref::<crate::syscall::fd::PidFd>().is_some()
        || tgt
            .downcast_ref::<crate::syscall::fd::InotifyFile>()
            .is_some()
        || tgt
            .downcast_ref::<crate::syscall::fd::FanotifyFile>()
            .is_some()
        || tgt
            .downcast_ref::<crate::timer::timer::TimerFdFile>()
            .is_some()
        || tgt.downcast_ref::<MsgQueue>().is_some()
        || tgt.downcast_ref::<EPollInstance>().is_some()
        || tgt
            .downcast_ref::<crate::syscall::userfaultfd::UserfaultFd>()
            .is_some()
        || tgt
            .downcast_ref::<crate::syscall::perf_event::PerfEventFile>()
            .is_some()
        || tgt
            .downcast_ref::<crate::syscall::seccomp::SeccompListener>()
            .is_some()
    {
        return true;
    }
    let Ok(node) = tgt.inode() else {
        return false;
    };
    let kind = node.inode_type();
    [InodeMode::FIFO, InodeMode::CHAR, InodeMode::SOCKET].contains(&kind)
}

fn epoll_nesting_valid(target: &Arc<EPollInstance>, parent_id: usize) -> Result<bool, SysError> {
    const MAX_NEST_DEPTH: usize = 5;
    let mut stack = Vec::new();
    stack.try_reserve_exact(8).map_err(|_| SysError::ENOMEM)?;
    // The prospective parent is depth 1; the target begins at depth 2.
    stack.push((target.clone(), 2usize));
    let mut visited = BTreeSet::new();
    while let Some((instance, depth)) = stack.pop() {
        if instance.id == parent_id || depth > MAX_NEST_DEPTH {
            return Ok(false);
        }
        if !visited.insert(instance.id) {
            continue;
        }
        for (_, entry) in instance.snapshot()? {
            let Some(file) = entry.file.upgrade() else {
                continue;
            };
            if let Ok(child) = file.downcast_arc::<EPollInstance>() {
                stack.try_reserve(1).map_err(|_| SysError::ENOMEM)?;
                stack.push((child, depth + 1));
            }
        }
    }
    Ok(true)
}

pub fn sys_epoll_ctl(epfd: usize, op: usize, fd: usize, event_ptr: usize) -> SysResult {
    // ★ 第六次改动-7：放开限制，允许 `EPOLL_CTL_DEL` 传入 NULL 的 event 指针。
    //   改动前：`if fd == epfd || event_ptr == 0 { return Err(EINVAL) }`，
    //   随后 `match op { EPOLL_CTL_DEL => epoll_inst.remove(fd)?, ... }`。
    //   改动后：只有 `ADD/MOD` 才强制要求 `event_ptr != 0` 并去读用户态的 event；`DEL` 压根不碰 event 指针。
    //   为什么要改：rustfly 的 `sys_epoll_ctl` 遵循 Linux 语义，仅在 ADD/MOD 时校验 event；而 LTP 的 `epoll_ctl*`
    //   会测到 `EPOLL_CTL_DEL(epfd, fd, NULL)` 这种调用。老实现会提前抛 EINVAL，使删除路径的错误码
    //   跟真实内核对不上，还可能连累 pselect/epoll 的回归项。本轮只做这一处局部纠正，风险很小。
    if fd == epfd {
        return Err(SysError::EINVAL);
    }
    if !matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_DEL | EPOLL_CTL_MOD) {
        return Err(SysError::EINVAL);
    }
    // ★ fd 链收敛：epfd 走 fd_downcast（fd 表错误透传 + 类型不符→EINVAL，与原 downcast_ref().ok_or(EINVAL)
    //   等价）；目标 fd 走 fd_file（仅取 Arc<dyn File>，沿用 fd 表自身错误码）。
    let inst = fd_downcast::<EPollInstance>(epfd)?;
    let fobj = fd_file(fd)?;

    // ADD / MOD 都要读用户态 event 并做目标可 poll 校验；DEL 不碰 event 指针。
    // 校验顺序不动：先 EPERM(目标不可 poll) 再 EFAULT(读 event)。
    let needs_event = matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_MOD);
    if needs_event && !epoll_target_supported(&fobj) {
        return Err(SysError::EPERM);
    }
    let ev = needs_event
        .then(|| read_val::<EPollEvent>(event_ptr))
        .transpose()?;
    if let Some(event) = ev {
        // EPollEvent has 4-byte UAPI alignment.  Copy the packed
        // member before invoking bitflags methods so Rust never creates an
        // unaligned reference into the user-layout object.
        let event_flags = event.events;
        if event_flags.bits() & !EPollEvents::all().bits() != 0 {
            return Err(SysError::EINVAL);
        }
        if event_flags.contains(EPollEvents::EPOLL_URING_WAKE)
            || event_flags.contains(EPollEvents::EPOLLEXCLUSIVE)
        {
            return Err(SysError::EOPNOTSUPP);
        }
    }

    match op {
        EPOLL_CTL_ADD => {
            let _graph = EPOLL_GRAPH_LOCK.lock();
            if let Ok(target_epoll) = fobj.clone().downcast_arc::<EPollInstance>() {
                if !epoll_nesting_valid(&target_epoll, inst.id)? {
                    return Err(SysError::ELOOP);
                }
            }
            inst.add(fd, ev.ok_or(SysError::EINVAL)?, fobj)
        }
        EPOLL_CTL_DEL => inst.remove(fd, &fobj),
        EPOLL_CTL_MOD => inst.modify(fd, ev.ok_or(SysError::EINVAL)?, &fobj),
        _ => return Err(SysError::EINVAL),
    }?;
    Ok(0)
}

/// 对 epoll 实例里的各个 fd 做轮询：
/// 从 interest 列表逐个探测，
/// 一旦某个 fd 满足条件，就把它转入 ready 列表。
pub struct EPollFuture {
    epoll_inst: Arc<EPollInstance>,
}

impl Future for EPollFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let waker = cx.waker().clone();
        let mut fired = Vec::new();
        let entries = match self.epoll_inst.snapshot() {
            Ok(entries) => entries,
            Err(_) => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        };
        if fired.try_reserve_exact(entries.len()).is_err() {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if !entries.is_empty() {
            crate::net::get_backend().poll();
        }
        for (key, entry) in entries {
            if self.epoll_inst.oneshot_disabled.lock().contains(&key) {
                continue;
            }
            let Some(file) = entry.file.upgrade() else {
                let _ = self.epoll_inst.remove_key(key);
                continue;
            };
            let want = entry.event.events;
            // ★ waker 驱动：epoll 同样把 waker 注册进 socket 事件源（取代纯忙轮询）
            let got = match unsafe {
                Pin::new_unchecked(&mut file.epoll_with_waker(want, &waker)).poll(cx)
            } {
                Poll::Pending => continue,
                Poll::Ready(got) => got,
            };

            // EPOLLET 边沿触发——只上报相对上次"新出现"的就绪位。tokio/mio 用
            //   EPOLLET 注册 eventfd/socket 且不 drain eventfd;水平触发每轮重复上报 → epoll_pwait 空转。
            let report = if want.contains(EPollEvents::EPOLLET) {
                let mut et = self.epoll_inst.et_last.lock();
                let epoch = file.readiness_epoch();
                let (last, last_epoch) = et.get(&key).copied().unwrap_or((EPollEvents::empty(), 0));
                et.insert(key, (got, epoch));
                if epoch != 0 {
                    // eventfd 等事件源直接发布“无→有”代数；同一代只上报一次。
                    if epoch != last_epoch {
                        got
                    } else {
                        EPollEvents::empty()
                    }
                } else {
                    // 尚未提供代数的 socket/pipe 保留原有快照算法。
                    got.difference(last)
                }
            } else {
                got
            };

            if !report.is_empty() {
                let mut out_ev = entry.event;
                out_ev.events = report;
                fired.push((key, out_ev));
                if want.contains(EPollEvents::EPOLLONESHOT) {
                    self.epoll_inst.oneshot_disabled.lock().insert(key);
                }
            }
        }

        // ★ 纯事件驱动：epoll_with_waker 已注册 waker，直接挂起等唤醒（根因已修），不再空转。
        if fired.is_empty() {
            return Poll::Pending;
        }
        if self.epoll_inst.enqueue_ready(fired).is_err() {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(())
    }
}

pub async fn sys_epoll_pwait(
    epfd: usize,
    events_ptr: usize,
    maxenvets: usize,
    timeout: isize,
    sigmask_ptr: usize,
    sigsetsize: usize,
) -> SysResult {
    let tsk = current_task().unwrap().clone();
    // ★ fd 链收敛：fd_downcast 等价于 get_file(epfd)? + downcast_arc(EINVAL)；
    //   维持「fd 表错误透传 → maxenvets 的 EINVAL → out_buf 的 EFAULT」三段顺序。
    let inst = fd_downcast::<EPollInstance>(epfd)?;
    if (maxenvets as isize) <= 0 {
        return Err(SysError::EINVAL);
    }
    drop(writer_slice::<EPollEvent>(events_ptr, maxenvets)?);
    let requested_mask = if sigmask_ptr == 0 {
        None
    } else {
        if sigsetsize != core::mem::size_of::<SigSet>() {
            return Err(SysError::EINVAL);
        }
        Some(read_val::<SigSet>(sigmask_ptr)?)
    };

    // 先看一眼 ready 列表，非空就立刻返回
    // Reacquire a page-locking user pointer immediately before draining the
    // ready queue.  The initial probe cannot survive an intervening wait or a
    // concurrent unmap; this handle keeps the destination valid until copyout
    // has committed, so EFAULT never consumes epoll readiness.
    let output = writer_slice::<EPollEvent>(events_ptr, maxenvets)?;
    let prefetched = inst.take_ready(maxenvets)?;
    if !prefetched.is_empty() {
        output.to_mut()[..prefetched.len()].copy_from_slice(&prefetched);
        return Ok(prefetched.len() as isize);
    }
    drop(output);

    // ready 列表为空，进入等待：timeout 语义按毫秒数解读（-1 永久，0 立刻，<-1 非法）。
    let tmo = match timeout {
        -1 => None,
        0 => {
            // Linux 的零超时仍会做一次非阻塞就绪扫描。旧实现直接返回 0，
            // 使仍未 drain 的水平触发 eventfd 在第二次 epoll_wait 中消失。
            let mut once = EPollFuture {
                epoll_inst: inst.clone(),
            };
            let fired = core::future::poll_fn(|cx| {
                let state = Pin::new(&mut once).poll(cx);
                Poll::Ready(matches!(state, Poll::Ready(())))
            })
            .await;
            if !fired {
                return Ok(0);
            }
            let output = writer_slice::<EPollEvent>(events_ptr, maxenvets)?;
            let ready = inst.take_ready(maxenvets)?;
            output.to_mut()[..ready.len()].copy_from_slice(&ready);
            return Ok(ready.len() as isize);
        }
        ms if ms < -1 => return Err(SysError::EINVAL),
        ms => Some(TimeSpec::from_ms(ms as usize)),
    };

    // 临时换上调用方给定的信号屏蔽字（剔除 KILL/STOP），返回前还原。
    let wait_guard = WaitSignalGuard::install(tsk.clone(), requested_mask);
    let cur_mask = wait_guard.mask();

    let intr_fut = SignalIntrFut {
        task: tsk.clone(),
        mask: cur_mask,
    };
    let ep_fut = EPollFuture {
        epoll_inst: inst.clone(),
    };

    // 有超时则三方竞争（定时器 / epoll / 信号），否则只在 epoll 与信号间竞争。
    // 两条路径醒来后的收尾完全一致：复位运行态、还原屏蔽字，再据胜者决定 drain 或 EINTR。
    let interrupted = match tmo {
        Some(tmo) => {
            let timed_fut = TimedTaskFut::new(tmo.into(), ep_fut);
            matches!(
                DualSelect::new(timed_fut, intr_fut).await,
                SelectSide::Output2(_)
            )
        }
        None => matches!(
            DualSelect::new(ep_fut, intr_fut).await,
            SelectSide::Output2(_)
        ),
    };
    if interrupted {
        wait_guard.defer_restore_to_signal();
        return Err(SysError::EINTR);
    }
    let output = writer_slice::<EPollEvent>(events_ptr, maxenvets)?;
    let ready = inst.take_ready(maxenvets)?;
    drop(wait_guard);
    output.to_mut()[..ready.len()].copy_from_slice(&ready);
    Ok(ready.len() as isize)
}

/// 与消息队列相关的类型与状态
type MqName = (u64, alloc::string::String);

struct MqRegistry {
    queues: BTreeMap<MqName, Arc<MsgQueueObject>>,
}

static MQ_REGISTRY: Lazy<Mutex<MqRegistry>> = Lazy::new(|| {
    Mutex::new(MqRegistry {
        queues: BTreeMap::new(),
    })
});

/// Remove the POSIX-mqueue name table owned by a dying IPC namespace. Open
/// descriptors retain their `Arc<MsgQueueObject>` and remain usable.
pub(crate) fn ipc_namespace_exit(namespace_id: u64) {
    MQ_REGISTRY
        .lock()
        .queues
        .retain(|(owner, _), _| *owner != namespace_id);
}

fn valid_mq_name(name: &str) -> Result<(), SysError> {
    const NAME_MAX: usize = 255;
    if name.len() < 2 || !name.starts_with('/') || name[1..].contains('/') {
        return Err(SysError::EINVAL);
    }
    if name.len() - 1 > NAME_MAX {
        return Err(SysError::ENAMETOOLONG);
    }
    Ok(())
}

fn mq_open_allowed(object: &MsgQueueObject, task: &TaskBlock, flags: OpenFlags) -> bool {
    if task.euid() == 0 {
        return true;
    }
    let class = if task.euid() == object.owner_uid {
        (object.mode >> 6) & 0o7
    } else if task.egid() == object.owner_gid
        || task.in_supplementary_group(object.owner_gid as u32)
    {
        (object.mode >> 3) & 0o7
    } else {
        object.mode & 0o7
    };
    (!flags.readable() || class & 0o4 != 0) && (!flags.writable() || class & 0o2 != 0)
}

pub fn sys_mq_open(name_ptr: usize, oflag: i32, mode: u32, attr_ptr: usize) -> SysResult {
    let tsk = current_task().unwrap().clone();
    let uid = tsk.euid();
    let gid = tsk.egid();
    let name_ptr_u = UserMutPtr::new(name_ptr as *const u8);

    let qname = user_path_to_string(name_ptr_u, &mut tsk.get_vm_space().lock())?;
    valid_mq_name(&qname)?;

    let allowed = OpenFlags::O_ACCMODE
        | OpenFlags::O_CREAT
        | OpenFlags::O_EXCL
        | OpenFlags::O_NONBLOCK
        | OpenFlags::O_CLOEXEC;
    if oflag & !allowed.bits() != 0 || oflag & OpenFlags::O_ACCMODE.bits() == 3 {
        return Err(SysError::EINVAL);
    }
    let raw_flags = OpenFlags::from_bits(oflag).ok_or(SysError::EINVAL)?;
    let status_flags = raw_flags.access_mode() | (raw_flags & OpenFlags::O_NONBLOCK);
    let want_create = raw_flags.contains(OpenFlags::O_CREAT);

    let namespace_name = (tsk.ipc_namespace().id(), qname);
    let mut object = MQ_REGISTRY.lock().queues.get(&namespace_name).cloned();
    if let Some(existing) = object.as_ref() {
        if want_create && raw_flags.contains(OpenFlags::O_EXCL) {
            return Err(SysError::EEXIST);
        }
        if !mq_open_allowed(existing, &tsk, status_flags) {
            return Err(SysError::EACCES);
        }
    } else if !want_create {
        return Err(SysError::ENOENT);
    } else {
        // Never hold the namespace spin mutex while touching userspace or
        // allocating the queue.  Recheck at insertion to close concurrent
        // creators without leaking the RLIMIT_MSGQUEUE charge.
        let mut attr = if attr_ptr == 0 {
            MsgQAttr {
                mq_flags: 0,
                mq_maxmsg: MQ_DEFAULT_MAXMSG,
                mq_msgsize: MQ_DEFAULT_MSGSIZE,
                mq_curmsgs: 0,
                __reserved: [0; 4],
            }
        } else {
            read_val::<MsgQAttr>(attr_ptr)?
        };
        attr.mq_flags = 0; // POSIX ignores attr.mq_flags at creation.
        attr.mq_curmsgs = 0;
        if !attr.is_valid() {
            return Err(SysError::EINVAL);
        }
        // Match the default Linux mqueue sysctls for unprivileged creators.
        // A privileged creator may use the implementation's larger hard
        // bounds enforced by MsgQAttr::is_valid().
        if uid != 0 && (attr.mq_maxmsg > MQ_DEFAULT_MAXMSG || attr.mq_msgsize > MQ_DEFAULT_MSGSIZE)
        {
            return Err(SysError::EINVAL);
        }
        let limit = tsk.rlimits.lock()[crate::syscall::misc::Resource::MSGQUEUE as usize].rlim_cur;
        let create_mode = (mode & 0o777) & !tsk.umask.load(Ordering::Relaxed);
        let candidate = MsgQueueObject::try_new(attr, uid, gid, create_mode, limit)?;
        let mut registry = MQ_REGISTRY.lock();
        object = match registry.queues.entry(namespace_name) {
            alloc::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(candidate.clone());
                Some(candidate)
            }
            alloc::collections::btree_map::Entry::Occupied(slot) => {
                if raw_flags.contains(OpenFlags::O_EXCL) {
                    return Err(SysError::EEXIST);
                }
                Some(slot.get().clone())
            }
        };
    }

    let object = object.ok_or(SysError::ENOENT)?;
    if !mq_open_allowed(&object, &tsk, status_flags) {
        return Err(SysError::EACCES);
    }
    let mq: Arc<dyn File> = Arc::new(MsgQueue::open(object, status_flags));

    let new_fd = tsk.with_mut_fd_table(|tab| -> SysResult {
        let new_fd = tab.alloc_fd()?;
        tab.put_file(
            new_fd,
            FdInfo::new(
                mq,
                if raw_flags.contains(OpenFlags::O_CLOEXEC) {
                    FdFlags::CLOEXEC
                } else {
                    FdFlags::empty()
                },
            ),
        )?;
        Ok(new_fd as isize)
    })?;
    Ok(new_fd)
}

// ------------------------ sys_mq_unlink ------------------------
pub fn sys_mq_unlink(name_ptr: usize) -> SysResult {
    let tsk = current_task().unwrap().clone();
    let name_ptr_u = UserMutPtr::new(name_ptr as *const u8);

    let qname = user_path_to_string(name_ptr_u, &mut tsk.get_vm_space().lock())?;
    valid_mq_name(&qname)?;
    let uid = tsk.euid();
    let namespace_name = (tsk.ipc_namespace().id(), qname);
    let mut reg = MQ_REGISTRY.lock();
    let Some(mq) = reg.queues.get(&namespace_name) else {
        return Err(SysError::ENOENT);
    };
    if uid != 0 && mq.owner_uid != uid {
        return Err(SysError::EPERM);
    }
    reg.queues.remove(&namespace_name);
    Ok(0)
}

// 把 MsgQError 翻译成 SysError 的辅助函数
fn map_mq_error(err: MsgQError) -> SysError {
    use MsgQError::*;
    match err {
        WouldBlock => SysError::EAGAIN,
        TimedOut => SysError::ETIMEOUT,
        MsgTooBig => SysError::EMSGSIZE,
        PermissionDenied => SysError::EACCES,
        InvalidHandle => SysError::EBADF,
        Interrupted => SysError::EINTR,
    }
}

// --- 1. mq_getsetattr ---
// POSIX 分别有 mq_getattr 与 mq_setattr，这里把两者合到一个入口里实现。
// 注意：POSIX 的 mq_setattr 只能改 mq_flags，其余字段的改动一律忽略。
pub fn sys_mq_getsetattr(handle: usize, new_attr_ptr: usize, old_attr_ptr: usize) -> SysResult {
    let tsk = current_task().unwrap().clone();
    let mq = fd_file(handle)?
        .downcast_arc::<MsgQueue>()
        .map_err(|_| SysError::EBADF)?;
    // ★ 并发保持：本函数原本一次性持有 vm_space 锁，在同一锁内做 old/new 两次用户内存访问；
    //   故此处【刻意不】下放到 read_val/write_val（那会变成两次独立加解锁）——保留持锁 + 内联
    //   UserMutPtr，锁的范围/时长与原文件逐字一致。
    let vm_space = tsk.get_vm_space();
    let mut vmspace = vm_space.lock();

    // old_attr_ptr 非空时，快照当前属性（curmsgs 取实时队列长度）回写到用户空间。
    if old_attr_ptr != 0 {
        let sink = UserMutPtr::new(old_attr_ptr as *mut MsgQAttr)
            .ensure_write(&mut vmspace) // 这里之前把 ensure_write 误拼成了 ensure_writee
            .ok_or(SysError::EFAULT)?;
        sink.write(mq.attr());
    }

    // new_attr_ptr 非空时，从用户空间读出新属性；POSIX 语义下只有 mq_flags 会被采纳。
    if new_attr_ptr != 0 {
        let incoming = *UserMutPtr::new(new_attr_ptr as *const MsgQAttr)
            .ensure_read(&mut vmspace)
            .ok_or(SysError::EFAULT)?
            .to_ref();
        if incoming.mq_flags != 0 && incoming.mq_flags != MQ_FLAG_NONBLOCK {
            return Err(SysError::EINVAL);
        }
        let mut flags = mq.flags();
        flags.set(OpenFlags::O_NONBLOCK, incoming.mq_flags == MQ_FLAG_NONBLOCK);
        mq.set_flags(flags);
    }

    Ok(0)
}

pub fn sys_mq_notify(handle: usize, sevp_ptr: usize) -> SysResult {
    let tsk = current_task().unwrap().clone();
    // mq_notify is process-scoped.  Keep the thread-group leader rather than
    // the registering thread so a short-lived worker exiting does not silently
    // discard a still-live process registration.
    let process = tsk.get_leader();
    let mq = fd_file(handle)?
        .downcast_arc::<MsgQueue>()
        .map_err(|_| SysError::EBADF)?;

    // sevp 为空即注销通知，提前收工。
    if sevp_ptr == 0 {
        let mut guard = mq.object.inner.lock();
        if guard
            .notify
            .as_ref()
            .is_some_and(|registration| registration.owner_pid != process.pid())
        {
            return Err(SysError::EBUSY);
        }
        guard.notify = None;
        return Ok(0);
    }

    // 要注册通知，先把 sigevent 结构读进来（对应 libc::sigevent）。
    // 这是单点读、原本即独占一次 vm 锁；read_val 后再取 mq.inner 锁，加锁顺序与原文件一致。
    let ev = read_val::<Sigevent>(sevp_ptr)?;

    // ★ MOD-SIGNAL-001：对于尚不支持的 sigev_notify 类型（比如 SIGEV_THREAD），
    // 返回 ENOSYS 而非 EINVAL。glibc 会拿这个来探测内核能力；返回 ENOSYS 能让 glibc
    // 平滑地退回到 SIGEV_SIGNAL 兜底方案，而不是直接 abort。
    if !matches!(ev.sigev_notify, SIGEV_SIGNAL | SIGEV_NONE) {
        log::warn!("unsupported sigev_notify: {}", ev.sigev_notify);
        return Err(SysError::ENOSYS);
    }
    if ev.sigev_notify == SIGEV_SIGNAL
        && (ev.sigev_signo <= 0 || ev.sigev_signo as usize > crate::signal::SIGRTMAX)
    {
        return Err(SysError::EINVAL);
    }

    // 同一队列只允许一份注册：已有则 EBUSY。
    let mut guard = mq.object.inner.lock();
    if guard.notify.as_ref().is_some_and(|registration| {
        registration
            .task
            .upgrade()
            .is_some_and(|task| !task.is_zombie() && !task.exit_requested())
    }) {
        return Err(SysError::EBUSY);
    }
    guard.notify = Some(MqNotifyReg {
        task: Arc::downgrade(&process),
        owner_pid: process.pid(),
        event: ev,
    });
    Ok(0)
}

fn abs_timespec_to_rel_timeout(ts: &TimeSpec) -> Option<Duration> {
    let target: Duration = (*ts).into();
    // POSIX mq_timed{send,receive} 的截止点属于 CLOCK_REALTIME，不是
    // 自启动单调时钟。把 Unix 纪元时间与 monotonic 相减会把几秒超时
    // 误延长到数十年。
    let now: Duration = crate::timer::get_current_realtime().into();
    Some(target.checked_sub(now).unwrap_or(Duration::ZERO))
}

const MQ_DEFAULT_MAXMSG: usize = 10;
const MQ_DEFAULT_MSGSIZE: usize = 8192;
const MQ_PRIO_MAX: usize = 32768;

/// 解析 mq_timed{send,receive} 共用的超时参数：
/// - 空指针 → None（无限阻塞）；
/// - 非法 TimeSpec → EINVAL；
/// - 合法绝对时间 → 折算成相对时长（已过期则为 0）。
fn mq_read_rel_timeout(
    tsk: &Arc<TaskBlock>,
    timeout_ptr: usize,
) -> Result<Option<Duration>, SysError> {
    if timeout_ptr == 0 {
        return Ok(None);
    }
    let probe = UserMutPtr::new(timeout_ptr as *const TimeSpec)
        .ensure_read(&mut tsk.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    let ts = probe.to_ref();
    if !ts.is_valid() {
        return Err(SysError::EINVAL);
    }
    // abs_timespec_to_rel_timeout 永不返回 None，这里保险地把 None 也兜成 0。
    Ok(Some(
        abs_timespec_to_rel_timeout(ts).unwrap_or(Duration::from_secs(0)),
    ))
}

pub async fn sys_mq_timedsend(
    handle: usize,
    msg_ptr: usize,
    msg_len: usize,
    msg_prio: usize,
    timeout_ptr: usize,
) -> SysResult {
    let tsk = current_task().unwrap().clone();
    // ★ fd 链收敛：此 handler 的类型不符映射 EBADF（非 EINVAL），故【不】用固定 EINVAL 的
    //   fd_downcast，改 fd_file（fd 表错误透传）+ 自带 map_err(EBADF)，errno 与原文件一致。
    let mq = fd_file(handle)?
        .downcast_arc::<MsgQueue>()
        .map_err(|_| SysError::EBADF)?;

    if !mq.writable() {
        return Err(SysError::EBADF);
    }
    let max_sz = mq.object.inner.lock().attr.mq_msgsize;
    // 守卫：优先级越界 EINVAL；单条消息超出队列上限 EMSGSIZE。
    if msg_prio >= MQ_PRIO_MAX {
        return Err(SysError::EINVAL);
    }
    if msg_len > max_sz {
        return Err(SysError::EMSGSIZE);
    }

    // 队列满时 mq_timedsend 会挂起；发送前必须把消息复制到内核，不能把可被并发
    // munmap 的用户切片跨越 await 交给 future。
    let msg_slice = reader_slice::<u8>(msg_ptr, msg_len)?;
    let mut payload = try_kernel_bytes(msg_len)?;
    payload.copy_from_slice(msg_slice.to_ref());
    drop(msg_slice);

    // 2. 把绝对超时折算成相对时长（空指针即无限等待）。
    let tmo = mq_read_rel_timeout(&tsk, timeout_ptr)?;
    // 3. 阻塞执行异步发送（这段逻辑保持原样）
    block_on_mq(mq.mq_timedsend(payload, msg_prio as u32, tmo)).await?;
    Ok(0)
}

// --- 4. sys_mq_timedreceive / sys_mq_receive（重构版） ---
pub async fn sys_mq_timedreceive(
    handle: usize,
    msg_ptr: usize,
    msg_len: usize,
    msg_prio_ptr: usize,
    timeout_ptr: usize,
) -> SysResult {
    let tsk = current_task().unwrap().clone();
    // ★ fd 链收敛：同 send，类型不符映射 EBADF，用 fd_file + map_err(EBADF) 而非固定 EINVAL 的 fd_downcast。
    let mq = fd_file(handle)?
        .downcast_arc::<MsgQueue>()
        .map_err(|_| SysError::EBADF)?;

    // POSIX 要求接收缓冲至少容纳队列的 mq_msgsize；这项校验
    // 先于取消息，保证 EMSGSIZE 不改变队列状态。
    if !mq.readable() {
        return Err(SysError::EBADF);
    }
    let max_sz = mq.object.inner.lock().attr.mq_msgsize;
    if msg_len < max_sz {
        return Err(SysError::EMSGSIZE);
    }

    // Validate both destinations before a potentially blocking wait.  They
    // are revalidated after wake as another thread may unmap them meanwhile.
    drop(writer_slice::<u8>(msg_ptr, msg_len)?);
    if msg_prio_ptr != 0 {
        drop(writer::<u32>(msg_prio_ptr)?);
    }

    // 1. 算出超时时长（与 send 共用同一段解析逻辑）
    let tmo = mq_read_rel_timeout(&tsk, timeout_ptr)?;

    let pending = block_on_mq(mq.mq_timedreceive(tmo)).await?;

    // 3.1 把收到的消息体写回用户缓冲区
    // 两处写回原本即各自独占一次 vm 锁的点写；逐个塌缩为 writer_slice / write_val（一访问一加解锁），
    // 时序与 EFAULT 触发点都与原文件等价。
    writer_slice::<u8>(msg_ptr, pending.data().len())?
        .to_mut()
        .copy_from_slice(pending.data());

    // 3.2 必要时把消息优先级写回用户空间
    if msg_prio_ptr != 0 {
        write_val(msg_prio_ptr, pending.priority())?;
    }

    // 成功路径下返回收到的消息长度
    let received = pending.data().len();
    pending.commit();
    Ok(received as isize)
}

async fn block_on_mq<T, F>(fut: F) -> Result<T, SysError>
where
    F: core::future::Future<Output = Result<T, MsgQError>> + Send,
{
    match crate::task::signal::interruptible_await(fut).await {
        Err(()) => Err(SysError::EINTR),
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(map_mq_error(error)),
    }
}

pub async fn sys_epoll_pwait2(
    epfd: usize,
    events_ptr: usize,
    maxenvets: usize,
    timeout_ptr: usize,
    sigmask_ptr: usize,
    sigsetsize: usize,
) -> SysResult {
    let tsk = current_task().unwrap().clone();
    // ★ fd 链收敛：同 pwait，fd_downcast 维持「fd 表错误透传 → maxenvets EINVAL → out_buf EFAULT」。
    let inst = fd_downcast::<EPollInstance>(epfd)?;
    if (maxenvets as isize) <= 0 {
        return Err(SysError::EINVAL);
    }
    drop(writer_slice::<EPollEvent>(events_ptr, maxenvets)?);

    let tmo = if timeout_ptr == 0 {
        None
    } else {
        let tval = read_val::<TimeSpec>(timeout_ptr)?;
        if !tval.is_valid() {
            return Err(SysError::EINVAL);
        }
        Some(tval)
    };
    let requested_mask = if sigmask_ptr == 0 {
        None
    } else {
        if sigsetsize != core::mem::size_of::<SigSet>() {
            return Err(SysError::EINVAL);
        }
        Some(read_val::<SigSet>(sigmask_ptr)?)
    };

    // 先扫一眼 ready 列表，不空就直接返回
    let output = writer_slice::<EPollEvent>(events_ptr, maxenvets)?;
    let prefetched = inst.take_ready(maxenvets)?;
    if !prefetched.is_empty() {
        output.to_mut()[..prefetched.len()].copy_from_slice(&prefetched);
        return Ok(prefetched.len() as isize);
    }
    drop(output);

    // ready 列表为空，转入等待：超时这里是一个用户态 TimeSpec 指针（与 pwait 的毫秒整数不同）。
    // 编组收敛为 read_val（按值拷出）；EFAULT(不可读) 仍先于 EINVAL(tval 非法)。
    // 临时换上调用方给定的信号屏蔽字（剔除 KILL/STOP），返回前还原。
    let wait_guard = WaitSignalGuard::install(tsk.clone(), requested_mask);
    let cur_mask = wait_guard.mask();

    let intr_fut = SignalIntrFut {
        task: tsk.clone(),
        mask: cur_mask,
    };
    let ep_fut = EPollFuture {
        epoll_inst: inst.clone(),
    };

    // 有超时则三方竞争（定时器 / epoll / 信号），否则只在 epoll 与信号间竞争；
    // 两条路径醒来后的收尾相同：复位运行态、还原屏蔽字，再据胜者 drain 或返回 EINTR。
    let interrupted = match tmo {
        Some(tmo) => matches!(
            DualSelect::new(TimedTaskFut::new(tmo.into(), ep_fut), intr_fut).await,
            SelectSide::Output2(_)
        ),
        None => matches!(
            DualSelect::new(ep_fut, intr_fut).await,
            SelectSide::Output2(_)
        ),
    };
    if interrupted {
        wait_guard.defer_restore_to_signal();
        return Err(SysError::EINTR);
    }
    let output = writer_slice::<EPollEvent>(events_ptr, maxenvets)?;
    let ready = inst.take_ready(maxenvets)?;
    drop(wait_guard);
    output.to_mut()[..ready.len()].copy_from_slice(&ready);
    Ok(ready.len() as isize)
}
