//! signal related syscall

use core::task::Waker;
use core::time::Duration;

use super::uaccess::{read_val, write_val};
use super::{SysError, SysResult};
use crate::processor::context::SumGuard;
use crate::processor::processor::current_processor;
use crate::processor::processor::current_trap_cx;
use crate::signal::*;
use crate::sync::mutex::SpinNoIrqLock;
use crate::task::manager::{PROCESS_GROUP_MANAGER, TASK_MANAGER};
use crate::task::task::TaskBlock;
use crate::task::{current_task, INITPROC_PID};
use crate::timer::ffi::TimeSpec;
use crate::timer::get_current_time_duration;
use crate::timer::timed_task::suspend_timeout;
use crate::utils::suspend_now;
use crate::{processor, timer};
use alloc::collections::binary_heap::BinaryHeap;
use alloc::collections::vec_deque::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use hal::instruction::{Instruction, InstructionHal};
use hal::println;
use hal::{signal::*, trap::TrapContextHal};
use log::*;

/// 构造一条「来自用户态 kill 路径」的 SigInfo（si_code = USER）。
fn make_user_siginfo(signo: i32, sender_pid: usize, sender_uid: u32) -> SigInfo {
    SigInfo {
        si_signo: signo as usize,
        si_code: SigInfo::USER,
        si_pid: Some(sender_pid),
        si_uid: sender_uid,
        ..SigInfo::default()
    }
}

/// 向某进程级目标投递信号；signo 为 0 时只做存在性探测、不实际投递。
fn deliver_process_signal(target: &Arc<TaskBlock>, signo: i32, sender_pid: usize, sender_uid: u32) {
    if signo != 0 {
        let visible_sender = target.pid_namespace().visible_id(sender_pid).unwrap_or(0);
        target.recv_sigs_process_level(make_user_siginfo(signo, visible_sender, sender_uid));
    }
}

pub(crate) fn may_signal(caller: &Arc<TaskBlock>, target: &Arc<TaskBlock>, signo: i32) -> bool {
    if Arc::ptr_eq(caller, target)
        || caller.euid() == 0
        || caller.has_capability(crate::task::cap::CapSet::Kill)
    {
        return true;
    }
    let sender_ids = [caller.ruid(), caller.euid()];
    let target_ids = [target.ruid(), target.euid(), target.suid()];
    sender_ids
        .iter()
        .any(|sender| target_ids.iter().any(|target| sender == target))
        || signo as usize == SIGCONT && caller.sid() == target.sid()
}

fn queued_user_siginfo(
    signo: i32,
    sender_pid: usize,
    sender_uid: u32,
    user: LinuxSigInfo,
) -> Result<SigInfo, SysError> {
    if user.si_signo != signo {
        return Err(SysError::EINVAL);
    }
    if user.si_code >= 0 {
        return Err(SysError::EPERM);
    }
    let low = user._pad[3] as u32 as usize;
    #[cfg(target_pointer_width = "64")]
    let value = low | ((user._pad[4] as u32 as usize) << 32);
    #[cfg(not(target_pointer_width = "64"))]
    let value = low;
    Ok(SigInfo {
        si_signo: signo as usize,
        si_code: SigInfo::QUEUE,
        si_pid: Some(sender_pid),
        si_uid: sender_uid,
        si_value: value,
        ..SigInfo::default()
    })
}

/// Queue a signal with a `sigval` payload to a process.
pub fn sys_rt_sigqueueinfo(pid: isize, signo: i32, info_ptr: usize) -> SysResult {
    if pid <= 0 || signo <= 0 || signo as usize > SIGRTMAX {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().unwrap().clone();
    let target = TASK_MANAGER
        .get_task(
            caller
                .resolve_namespace_pid(pid as usize)
                .ok_or(SysError::ESRCH)?,
        )
        .ok_or(SysError::ESRCH)?;
    if !target.is_leader() || target.is_zombie() {
        return Err(SysError::ESRCH);
    }
    if !may_signal(&caller, &target, signo) {
        return Err(SysError::EPERM);
    }
    let sender = target.pid_namespace().visible_id(caller.pid()).unwrap_or(0);
    let info = queued_user_siginfo(
        signo,
        sender,
        caller.ruid() as u32,
        read_val::<LinuxSigInfo>(info_ptr)?,
    )?;
    target.recv_sigs_process_level(info);
    Ok(0)
}

/// Queue a signal with a `sigval` payload to one specific thread.
pub fn sys_rt_tgsigqueueinfo(tgid: isize, tid: isize, signo: i32, info_ptr: usize) -> SysResult {
    if tgid <= 0 || tid <= 0 || signo <= 0 || signo as usize > SIGRTMAX {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().unwrap().clone();
    let target = TASK_MANAGER
        .get_task(
            caller
                .resolve_namespace_pid(tid as usize)
                .ok_or(SysError::ESRCH)?,
        )
        .ok_or(SysError::ESRCH)?;
    if caller.pid_namespace().visible_id(target.pid()) != Some(tgid as usize) || target.is_zombie()
    {
        return Err(SysError::ESRCH);
    }
    if !may_signal(&caller, &target, signo) {
        return Err(SysError::EPERM);
    }
    let sender = target.pid_namespace().visible_id(caller.pid()).unwrap_or(0);
    let info = queued_user_siginfo(
        signo,
        sender,
        caller.ruid() as u32,
        read_val::<LinuxSigInfo>(info_ptr)?,
    )?;
    target.recv_sigs(info);
    Ok(0)
}

/// syscall: kill —— 按 pid 语义向进程/进程组投递信号。
/// pid 的四种取值（0 / -1 / <-1 / >0）分别对应当前组、全体、指定组、单进程。
pub fn sys_kill(pid: isize, signo: i32) -> SysResult {
    // 守卫：signo 越界直接 EINVAL。
    if signo < 0 || signo as usize > SIGRTMAX {
        return Err(SysError::EINVAL);
    }
    let cur_task = current_task().unwrap().clone();
    let sender_pid = cur_task.pid();
    let sender_uid = cur_task.ruid() as u32;
    #[cfg(feature = "field_trace")]
    if signo as usize == SIGTTIN || signo as usize == SIGTTOU {
        crate::println!(
            "[PGRP_TRACE] op=kill caller={} caller_pid={} caller_pgid={} target={} signo={}",
            cur_task.tid(),
            sender_pid,
            cur_task.pgid(),
            pid,
            signo,
        );
    }
    log::info!(
        "[sys_kill]: task {} sending signo: {} to pid: {}",
        cur_task.tid(),
        signo,
        pid
    );

    // 遍历某进程组中的所有组长进程并投递，返回是否命中任意目标。
    let fanout_group = |gid: usize| -> SysResult {
        let group = PROCESS_GROUP_MANAGER
            .get_group(gid)
            .ok_or(SysError::ESRCH)?;
        let leaders = group
            .into_iter()
            .filter_map(|w| w.upgrade())
            .filter(|p| p.is_leader());
        let mut exists = false;
        let mut delivered = false;
        for leader in leaders {
            if leader.is_zombie() || cur_task.pid_namespace().visible_id(leader.pid()).is_none() {
                continue;
            }
            exists = true;
            if may_signal(&cur_task, &leader, signo) {
                delivered = true;
                deliver_process_signal(&leader, signo, sender_pid, sender_uid);
            }
        }
        match (exists, delivered) {
            (_, true) => Ok(0),
            (true, false) => Err(SysError::EPERM),
            (false, false) => Err(SysError::ESRCH),
        }
    };

    match pid {
        // 当前进程组。
        0 => fanout_group(cur_task.pgid()),
        // 除 init 外的所有组长进程。
        -1 => {
            let mut exists = false;
            let mut delivered = false;
            TASK_MANAGER.for_each_task(|task| {
                if !task.is_leader()
                    || task.is_zombie()
                    || cur_task.pid_namespace().visible_id(task.pid()).is_none()
                    || cur_task.pid_namespace().visible_id(task.pid()) == Some(1)
                {
                    return;
                }
                exists = true;
                if may_signal(&cur_task, task, signo) {
                    delivered = true;
                    deliver_process_signal(task, signo, sender_pid, sender_uid);
                }
            });
            match (exists, delivered) {
                (_, true) => Ok(0),
                (true, false) => Err(SysError::EPERM),
                (false, false) => Err(SysError::ESRCH),
            }
        }
        // 指定进程组（gid = -pid）。
        _ if pid < -1 => {
            let local = pid.checked_neg().ok_or(SysError::EINVAL)? as usize;
            fanout_group(
                cur_task
                    .resolve_namespace_pid(local)
                    .ok_or(SysError::ESRCH)?,
            )
        }
        // 单个进程。
        _ if pid > 0 => match cur_task
            .resolve_namespace_pid(pid as usize)
            .and_then(|global| TASK_MANAGER.get_task(global))
        {
            None => {
                #[cfg(feature = "lifecycle_diag")]
                crate::diag::lifecycle::kill(sender_pid, pid, signo, "missing", usize::MAX);
                Err(SysError::ESRCH)
            }
            Some(task) if !task.is_leader() => {
                #[cfg(feature = "lifecycle_diag")]
                crate::diag::lifecycle::kill(
                    sender_pid,
                    pid,
                    signo,
                    "nonleader",
                    task.get_status() as usize,
                );
                Err(SysError::ESRCH)
            }
            Some(task) => {
                #[cfg(feature = "lifecycle_diag")]
                crate::diag::lifecycle::kill(
                    sender_pid,
                    pid,
                    signo,
                    "hit",
                    task.get_status() as usize,
                );
                if !may_signal(&cur_task, &task, signo) {
                    Err(SysError::EPERM)
                } else {
                    deliver_process_signal(&task, signo, sender_pid, sender_uid);
                    Ok(0)
                }
            }
        },
        // 其余取值（理论上不可达）按未命中处理。
        _ => Err(SysError::ESRCH),
    }
}

/// Validate a user-provided `stack_t` and turn its dynamic output flags into
/// persistent configuration.  `SS_ONSTACK` is accepted only from the
/// `ucontext_t` snapshot consumed by rt_sigreturn; it is never a valid
/// sigaltstack(2) input mode.
fn normalize_sigaltstack(
    mut stack: SigAltStack,
    from_ucontext: bool,
) -> Result<SigAltStack, SysError> {
    match stack.ss_flags {
        SS_DISABLE => return Ok(SigAltStack::disabled()),
        0 | SS_AUTODISARM => {}
        SS_ONSTACK if from_ucontext => stack.ss_flags = 0,
        _ => return Err(SysError::EINVAL),
    }
    if stack.ss_size < MINSIGSTKSZ {
        return Err(SysError::ENOMEM);
    }
    stack
        .ss_sp
        .checked_add(stack.ss_size)
        .ok_or(SysError::ENOMEM)?;
    Ok(stack)
}

pub fn sys_sigaltstack(new_stack: usize, old_stack: usize) -> SysResult {
    let task = current_task().unwrap().clone();
    let current_sp = *current_trap_cx(current_processor()).sp();
    let configured = task.sigaltstack();

    // Read and validate the new value before writing `old_stack`: userspace
    // may legally alias the two pointers, and the input must not be replaced
    // by our output before it is consumed.
    let incoming = if new_stack == 0 {
        None
    } else {
        if configured.contains_sp(current_sp) {
            // SS_AUTODISARM clears the configuration on handler entry, so
            // that mode intentionally does not trip this guard.
            return Err(SysError::EPERM);
        }
        Some(normalize_sigaltstack(
            read_val::<SigAltStack>(new_stack)?,
            false,
        )?)
    };

    // SS_ONSTACK is a property of the interrupted SP, not persistent state.
    if old_stack != 0 {
        write_val(old_stack, configured.reported_at(current_sp))?;
    }
    if let Some(incoming) = incoming {
        task.set_sigaltstack(incoming);
    }
    Ok(0)
}

/// syscall: rt_sigaction —— 查询或安装某信号的处置（sigaction）。
pub fn sys_rt_sigaction(
    signo: i32,
    action: *const SignalAct,
    old_action: *mut SignalAct,
    sigsetsize: usize,
) -> SysResult {
    log::debug!(
        "[sys_rt_sigaction]: sig {}, new act ptr {:#x}, old act ptr {:#x}, act size {}, sigsetsize {}",
        signo,
        action as usize,
        old_action as usize,
        core::mem::size_of::<SignalAct>(),
        sigsetsize,
    );
    // 守卫一：sigsetsize 必须与内核 SigSet 等宽。
    match sigsetsize == core::mem::size_of::<SigSet>() {
        true => {}
        false => return Err(SysError::EINVAL),
    }
    // 守卫二：信号号越界，或试图改写不可捕获的 KILL/STOP，均为 EINVAL。
    let signo_usize = signo as usize;
    let accepted = signo > 0
        && signo_usize <= SIGRTMAX
        && !matches!(signo_usize, x if x == SIGKILL || x == SIGSTOP);
    if let false = accepted {
        info!("[sys_rt_sigaction]: error");
        return Err(SysError::EINVAL);
    }

    let task = current_task().unwrap().clone();
    let _sum_guard = SumGuard::new();

    // action 与 old_action 允许别名。必须先把新值完整拷入内核，
    // 否则先回写旧值会覆盖调用者正准备安装的新处置。
    let incoming = if action.is_null() {
        None
    } else {
        Some(read_val::<SignalAct>(action as usize)?)
    };

    let exported = if old_action.is_null() {
        None
    } else {
        Some({
            let sig_manager = task.sig_manager.lock();
            let cur = &sig_manager.sig_handler[signo_usize];
            let mut sa = cur.sa;
            if cur.is_ignored {
                sa.sa_handler = SIG_IGN;
            } else if !cur.is_user {
                sa.sa_handler = SIG_DFL;
            }
            sa
        })
    };

    // 第一步：若调用方索要旧处置，则回写。内核默认处置对外统一呈现为 SIG_DFL。
    log::debug!("[sys_rt_sigaction]: writing old action");
    if let Some(exported) = exported {
        write_val(old_action as usize, exported)?;
    }

    // 第二步：未提供新处置则直接结束。
    log::debug!("[sys_rt_sigaction]: reading new action");
    let mut sig_action = match incoming {
        Some(action) => action,
        None => return Ok(0),
    };
    // 依据用户给的 sa_handler 取值，区分默认/忽略/出错/自定义四种情况。
    let new_sigaction = match sig_action.sa_handler as usize {
        SIG_DFL => KSignalAct::new(signo_usize, false),
        // ★[onsite·vim] SIG_ERR(-1)：vim 恢复旧处置时会把先前 signal() 返回的 -1 传回。
        //   Linux 不特判该值(照普通 handler 存储、成功返回)；此前 todo!() 会直接内核 panic。
        SIG_ERR => KSignalAct {
            sa: sig_action,
            is_user: true,
            is_ignored: false,
        },
        // 忽略：把入口替换成内核的忽略处理函数，并标记为非用户态。
        SIG_IGN => {
            sig_action.sa_handler = ign_sig_handler as *const () as usize;
            KSignalAct {
                sa: sig_action,
                is_user: false,
                is_ignored: true,
            }
        }
        _other => KSignalAct {
            sa: sig_action,
            is_user: true,
            is_ignored: false,
        },
    };
    log::debug!(
        "[sys_rt_sigaction]: sig {}, set new sig handler {:#x}, sa_mask {:?}, sa_flags: {:#x}, sa_restorer: {:#x}",
        signo,
        new_sigaction.sa.sa_handler as *const usize as usize,
        new_sigaction.sa.sa_mask[0],
        new_sigaction.sa.sa_flags,
        new_sigaction.sa.sa_restorer,
    );
    task.set_sigaction(signo_usize, new_sigaction);
    Ok(0)
}

const SIGBLOCK: i32 = 0;
const SIGUNBLOCK: i32 = 1;
const SIGSETMASK: i32 = 2;

/// syscall: rt_sigprocmask —— 读取并/或修改调用线程的阻塞信号掩码。
pub fn sys_rt_sigprocmask(
    how: i32,
    set: *const SigSet,
    old_set: *mut SigSet,
    sigset_size: usize,
) -> SysResult {
    if sigset_size != core::mem::size_of::<SigSet>() {
        return Err(SysError::EINVAL);
    }
    log::debug!("[sys_rt_sigprocmask]: how: {}", how);
    let task = current_task().unwrap().clone();

    // 若需要，先把当前掩码导出给 old_set。
    let old_mask = task.sig_manager.lock().blocked_sigs;
    if let dst @ 1.. = old_set as usize {
        write_val(dst, old_mask)?;
        debug!("[sys_rt_sigprocmask] old set: {:?}", old_mask);
    }

    // set 为空指针表示只查询不修改。
    let set = match set as usize {
        0 => {
            debug!("arg set is null");
            return Ok(0);
        }
        ptr => ptr,
    };

    // 不可阻塞的两个信号，用于多处剔除。
    let unblockable = SigSet::SIGKILL | SigSet::SIGSTOP;

    // 读入新掩码，并剔除不可阻塞的 SIGKILL/SIGSTOP。
    let mut new_sig_mask = read_val::<SigSet>(set as usize)?;
    new_sig_mask.remove(unblockable);

    log::debug!(
        "[sys_rt_sigprocmask] how {}, new sig mask: {:?}",
        how,
        new_sig_mask
    );

    // 按 how 把 new_sig_mask 并入/移出/整体替换当前掩码。
    let mut sig_manager = task.sig_manager.lock();
    let blocked = &mut sig_manager.blocked_sigs;
    match how {
        SIGBLOCK => *blocked |= new_sig_mask,
        SIGUNBLOCK => blocked.remove(new_sig_mask),
        SIGSETMASK => *blocked = new_sig_mask,
        _ => return Err(SysError::EINVAL),
    }
    // 兜底再清一次，确保 KILL/STOP 永远不在掩码里。
    blocked.remove(unblockable);
    Ok(0)
}

/// syscall: rt_sigreturn —— 用户处理函数结束后经跳板回到此处，恢复被打断的现场。
pub fn sys_rt_sigreturn() -> SysResult {
    log::debug!("[sys_rt_sigreturn]: into");
    let _sum_guard = SumGuard::new();
    let task = current_task().unwrap().clone();

    // 取出此前压栈保存的 ucontext 指针；为 0 说明并非从信号处理返回，属非法。
    let ucontext = match task.sig_ucontext_ptr() {
        0 => return Err(SysError::EINVAL),
        ptr => read_val::<UContext>(ptr)?,
    };

    // Validate the complete generic portion before architecture restoration
    // mutates the live trap context.
    let (ss_sp, ss_flags, ss_size) = ucontext.saved_alt_stack();
    let restored_altstack = normalize_sigaltstack(
        SigAltStack {
            ss_sp,
            ss_flags,
            ss_size,
        },
        true,
    )?;

    // 先完整验证并还原架构现场，再发布 mask/嵌套帧链。用户可修改
    // ucontext 中的寄存器和 FP/SIMD 值，但格式错误不能留下半恢复现场。
    // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/syscall/signal.rs
    let cx = current_trap_cx(current_processor());
    if !ucontext.restore_old_context(cx) {
        return Err(SysError::EINVAL);
    }

    let mut restored_mask = SigSet::from_bits_truncate(ucontext.uc_sigmask);
    restored_mask.remove(SigSet::SIGKILL | SigSet::SIGSTOP);
    task.sig_manager.lock().blocked_sigs = restored_mask;
    task.set_sigaltstack(restored_altstack);
    task.set_sig_ucontext_ptr(ucontext.previous_context());
    Ok(cx.arg_nth(0) as isize)
}

/// sigpending() returns the set of signals that are pending for
/// delivery to the calling thread (i.e., the signals which have been
/// raised while blocked).  The mask of pending signals is returned in
/// set.
pub fn sys_rt_sigpending(set_ptr: *mut SigSet, sigset_size: usize) -> SysResult {
    if sigset_size != core::mem::size_of::<SigSet>() {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap().clone();
    // 取出当前挂起（已产生但因被屏蔽尚未处理）的信号集，回写给用户。
    let pending = task.with_mut_sig_manager(|m| m.pending_sigs());
    write_val(set_ptr as usize, pending)?;
    Ok(0)
}

/// suspends execution of the calling thread until one
/// of the signals in set is pending (If one of the signals in set is
/// already pending for the calling thread, sigwaitinfo() will return
/// immediately.)
/// - `set`: Suspend the execution of the process until a signal in `set`
///   that arrives
/// - `info`: If it is not NULL, the buffer that it points to is used to
///   return a structure of type siginfo_t containing information about the
///   signal.
/// - `timeout`: specifies the interval for which the thread is suspended
///   waiting for a signal.
/// On success, sigtimedwait() returns a signal number
///
/// Linux generic ABI 的第四个参数是内核 sigset 字节数；不校验它会
/// 让错误 libc ABI 被静默接受。超时是相对时长，进入等待前转成单调
/// 绝对截止点，每次虚假唤醒后重算剩余时间，不会提前返回 EAGAIN。
pub async fn sys_rt_sigtimedwait(
    set_ptr: usize,
    info_ptr: usize,
    timeout_ptr: usize,
    sigset_size: usize,
) -> SysResult {
    if sigset_size != core::mem::size_of::<SigSet>() {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap().clone();
    let mut set = read_val::<SigSet>(set_ptr)?;
    // 等待集合里的 SIGKILL/SIGSTOP 无意义，剔除之。
    let unblockable = SigSet::SIGKILL | SigSet::SIGSTOP;
    set.remove(unblockable);

    // 先按值拷入相对超时，不让用户指针跨越 await。
    let deadline = match timeout_ptr {
        0 => None,
        ptr => {
            let timeout = read_val::<TimeSpec>(ptr)?;
            if !timeout.is_valid() {
                return Err(SysError::EINVAL);
            }
            let relative: core::time::Duration = timeout.into();
            Some(
                get_current_time_duration()
                    .checked_add(relative)
                    .ok_or(SysError::EINVAL)?,
            )
        }
    };

    // 等待集内信号即使被调用者阻塞也必须唤醒 sigtimedwait；
    // 等待集外的未阻塞、可处置信号同样唤醒，但返回 EINTR。
    let blocked = task.with_sig_manager(|m| m.blocked_sigs);
    task.set_interruptable();
    task.set_wake_up_sigs(set | !blocked);

    loop {
        if let Some(si) = task.dequeue_expected_signal(set) {
            task.set_running();
            if let ptr @ 1.. = info_ptr {
                write_val(ptr, LinuxSigInfo::from(si))?;
            }
            return Ok(si.si_signo as isize);
        }
        if task.exit_requested() || task.with_sig_manager(|m| m.has_actionable_pending(blocked)) {
            task.set_running();
            return Err(SysError::EINTR);
        }

        match deadline {
            None => suspend_now().await,
            Some(absolute) => {
                let now = get_current_time_duration();
                if now >= absolute {
                    task.set_running();
                    return Err(SysError::EAGAIN);
                }
                let remaining = suspend_timeout(&task, absolute - now).await;
                // `suspend_timeout` 也可被信号或执行器虚假唤醒。只有在
                // 权威单调时钟真正越过截止点时才能判定超时。
                if remaining.is_zero() && get_current_time_duration() >= absolute {
                    // 给同一时刻到达的目标信号一次最后出队机会。
                    if let Some(si) = task.dequeue_expected_signal(set) {
                        task.set_running();
                        if let ptr @ 1.. = info_ptr {
                            write_val(ptr, LinuxSigInfo::from(si))?;
                        }
                        return Ok(si.si_signo as isize);
                    }
                    task.set_running();
                    return Err(SysError::EAGAIN);
                }
            }
        }
        // 未命中任何完成条件即为虚假唤醒，保留等待登记回到
        // 循环顶部；顶部始终先处理目标信号/中断信号，再判定超时。
    }
}

/// syscall: rt_sigsuspend
/// temporarily replaces the signal mask of the calling thread with the mask
/// given by mask and then suspends the thread until delivery of a signal
/// whose action is to invoke a signal handler or to terminate a process
///
/// If the signal terminates the process, then sigsuspend() does not return.
/// If the signal is caught, then sigsuspend() returns after the signal
/// handler returns, and the signal mask is restored to the state before
/// the call to sigsuspend().
///
/// It is not possible to block SIGKILL or SIGSTOP; specifying these signals
/// in mask, has no effect on the thread's signal mask.
/// sigsuspend() always returns -1, normally with the error EINTR.
pub async fn sys_rt_sigsuspend(mask_ptr: usize, sigset_size: usize) -> SysResult {
    if sigset_size != core::mem::size_of::<SigSet>() {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap().clone();
    let mut mask = read_val::<SigSet>(mask_ptr)?;
    log::info!(
        "[sys_rt_sigsuspend] task {} use mask {:?} suspend",
        task.tid(),
        mask
    );
    // SIGKILL/SIGSTOP 不受临时掩码影响，先去掉。
    mask.remove(SigSet::SIGSTOP | SigSet::SIGKILL);

    // 临时换上给定掩码，把被替换掉的原掩码取回以便事后还原。
    let oldmask = task.with_mut_sig_manager(|m| {
        let saved = m.blocked_sigs;
        m.blocked_sigs = mask;
        saved
    });

    // Wait only for an unblocked signal whose disposition can act.  A signal
    // explicitly present in the temporary mask stays blocked even when it has
    // a user handler, and ignored signals cannot fabricate EINTR.
    task.set_interruptable();
    task.set_wake_up_sigs(!mask);
    crate::task::signal::SignalIntrFut {
        task: task.clone(),
        mask,
    }
    .await;

    // Do not restore here.  The syscall boundary still has to select and
    // deliver the signal under the temporary mask.  check_and_handle stores
    // oldmask in the signal frame; rt_sigreturn performs the restoration.
    task.arm_wait_sigmask_restore(oldmask);
    task.set_running();
    Err(SysError::EINTR)
}

/// syscall: tkill —— tgkill 的过时前身，只能指定目标 tid。
/// 由于 tid 会在线程退出后被回收复用，可能误投到错误线程，新代码应改用 tgkill。
pub fn sys_tkill(tid: isize, sig: i32) -> SysResult {
    info!("[sys_tkill] {} {}", tid, sig);
    // 守卫：信号号越界或目标 tid 非正都判 EINVAL。
    if sig < 0 || sig as usize > SIGRTMAX || tid <= 0 {
        return Err(SysError::EINVAL);
    }
    let cur_task = current_task().unwrap().clone();
    let target = TASK_MANAGER
        .get_task(
            cur_task
                .resolve_namespace_pid(tid as usize)
                .ok_or(SysError::ESRCH)?,
        )
        .ok_or(SysError::ESRCH)?;
    if target.is_zombie() {
        return Err(SysError::ESRCH);
    }
    if !may_signal(&cur_task, &target, sig) {
        return Err(SysError::EPERM);
    }
    // sig 为 0 仅做存在性探测，不真正投递。
    if sig != 0 {
        target.recv_sigs(SigInfo {
            si_signo: sig as usize,
            si_code: SigInfo::TKILL,
            si_pid: Some(
                target
                    .pid_namespace()
                    .visible_id(cur_task.pid())
                    .unwrap_or(0),
            ),
            si_uid: cur_task.ruid() as u32,
            ..SigInfo::default()
        });
    }
    Ok(0)
}

/// syscall: tgkill —— 向线程组 tgid 中 tid 指定的那个线程精确投递信号。
/// 与 kill(2) 不同：kill 面向整个进程、由任意线程接收，tgkill 则定位到具体线程。
pub fn sys_tgkill(tgid: isize, tid: isize, signo: i32) -> SysResult {
    info!("[sys_tgkill] {} {} {}", tgid, tid, signo);
    // 守卫：信号号越界、tgid/tid 非正一律 EINVAL。
    if signo < 0 || signo as usize > SIGRTMAX || tgid <= 0 || tid <= 0 {
        return Err(SysError::EINVAL);
    }
    let cur_task = current_task().unwrap().clone();

    // 先按 tid 定位线程，再核对其所属线程组 == tgid，二者任一不符即 ESRCH。
    let target = TASK_MANAGER
        .get_task(
            cur_task
                .resolve_namespace_pid(tid as usize)
                .ok_or(SysError::ESRCH)?,
        )
        .ok_or(SysError::ESRCH)?;
    if cur_task.pid_namespace().visible_id(target.pid()) != Some(tgid as usize) {
        return Err(SysError::ESRCH);
    }
    // ★[LTP tgkill03] 已退出(zombie)的线程视为不存在 → ESRCH。RyOS 的 do_exit 只置 zombie、
    //   不把非组长线程从 TASK_MANAGER 摘除,故一个已 join 的"僵死"线程仍能被 get_task 命中;
    //   tgkill 对它应报 ESRCH(defunct tid 用例),而非 0。目标为活线程时不触发,不影响正常投递。
    if target.is_zombie() {
        return Err(SysError::ESRCH);
    }
    if !may_signal(&cur_task, &target, signo) {
        return Err(SysError::EPERM);
    }

    // signo 为 0 时仅校验、不投递。
    if signo != 0 {
        target.recv_sigs(SigInfo {
            si_signo: signo as usize,
            si_code: SigInfo::TKILL,
            si_pid: Some(
                target
                    .pid_namespace()
                    .visible_id(cur_task.pid())
                    .unwrap_or(0),
            ),
            si_uid: cur_task.ruid() as u32,
            ..SigInfo::default()
        });
    }
    Ok(0)
}
