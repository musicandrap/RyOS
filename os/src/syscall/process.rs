//! 与进程管理相关的系统调用实现

use super::uaccess::{fd_file, read_val, reader_slice, write_val, writer_slice};
use crate::config::PAGE_SIZE;
use crate::fs::utils::ExecFileReader;
use crate::fs::vfs::dentry::global_find_dentry;
use crate::fs::vfs::inode::InodeMode;
use crate::fs::vfs::DentryState;
use crate::fs::AtFlags;
use crate::fs::{vfs::file::open_file, OpenFlags};
use crate::mm::translate_uva_checked;
use crate::mm::vm::{KernVmSpaceHal, MemAccessKind, UserAddrSpaceOps};
use crate::mm::UserMutPtr;
use crate::processor::context::SumGuard;
use crate::processor::processor::{
    current_processor, current_task, current_trap_cx, current_user_token, PROCESSORS,
};
use crate::signal::{LinuxSigInfo, SigInfo, SigSet, SIGCHLD, SIGCONT, SIGKILL, SIGSTOP, SIGTRAP};
use crate::syscall::at_helper1;
use crate::task::manager::{TaskTable, PROCESS_GROUP_MANAGER, TASK_MANAGER};
use crate::task::schedule::spawn_user_task;
use crate::task::task::{PtraceSingleStep, RseqRegistration, TaskBlock, UserVmSpace};
use crate::task::INITPROC;
use crate::timer::get_current_time_duration;
use crate::timer::recoder::TimeRecorder;
use crate::utils::{suspend_now, user_path_to_string_with_lock};
use alloc::string::ToString;
use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::ops::{Add, DerefMut};
use core::ptr::null;
use core::sync::atomic::Ordering;
use hal::addr::{PhysAddrHal, PhysPageNumHal, VirtAddr, VirtAddrHal, VirtPageNumHal};
use hal::constant::{Constant, ConstantsHal};
use hal::instruction::{Instruction, InstructionHal};
use hal::pagetable::PageTableHal;
use hal::println;
use hal::trap::{TrapContext, TrapContextHal};
use log::info;
use log::warn;
use xmas_elf::reader::Reader; // ★[LTP access02] 需以 trait 方法 read()/len() peek 文件首字节判 shebang

use super::{misc::Rusage, SysError, SysResult};
#[cfg(target_arch = "loongarch64")]
use crate::sync::mutex::SpinNoIrqLock;
#[cfg(target_arch = "loongarch64")]
use alloc::collections::BTreeMap;
#[cfg(target_arch = "loongarch64")]
use lazy_static::lazy_static;

// LoongArch instruction-breakpoint registers are per-CPU rather than
// per-task. Remember which tracee last programmed slot zero on each CPU so a
// migrated or interleaved tracee can restore its own configuration before ERTN.
#[cfg(target_arch = "loongarch64")]
lazy_static! {
    static ref PTRACE_LA_STEP_OWNER: SpinNoIrqLock<BTreeMap<usize, usize>> =
        SpinNoIrqLock::new(BTreeMap::new());
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_la_step_owner_is(cpu: usize, tid: usize) -> bool {
    PTRACE_LA_STEP_OWNER.lock().get(&cpu).copied() == Some(tid)
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_la_step_owner_set(cpu: usize, tid: usize) {
    PTRACE_LA_STEP_OWNER.lock().insert(cpu, tid);
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_la_step_owner_remove(tid: usize) {
    PTRACE_LA_STEP_OWNER.lock().retain(|_, owner| *owner != tid);
}

const RSEQ_FLAG_UNREGISTER: u32 = 1;
const RSEQ_ABI_SIZE: usize = core::mem::size_of::<RseqAbi>();

const PTRACE_O_TRACESYSGOOD: usize = 1 << 0;
const PTRACE_O_TRACEFORK: usize = 1 << 1;
const PTRACE_O_TRACEVFORK: usize = 1 << 2;
const PTRACE_O_TRACECLONE: usize = 1 << 3;
const PTRACE_O_TRACEEXEC: usize = 1 << 4;
const PTRACE_O_TRACEVFORKDONE: usize = 1 << 5;
const PTRACE_O_TRACEEXIT: usize = 1 << 6;
const PTRACE_O_TRACESECCOMP: usize = 1 << 7;
const PTRACE_O_EXITKILL: usize = 1 << 20;
const PTRACE_O_SUSPEND_SECCOMP: usize = 1 << 21;
const PTRACE_O_MASK: usize = PTRACE_O_TRACESYSGOOD
    | PTRACE_O_TRACEFORK
    | PTRACE_O_TRACEVFORK
    | PTRACE_O_TRACECLONE
    | PTRACE_O_TRACEEXEC
    | PTRACE_O_TRACEVFORKDONE
    | PTRACE_O_TRACEEXIT
    | PTRACE_O_TRACESECCOMP
    | PTRACE_O_EXITKILL
    | PTRACE_O_SUSPEND_SECCOMP;

const PTRACE_EVENT_FORK: usize = 1;
const PTRACE_EVENT_VFORK: usize = 2;
const PTRACE_EVENT_CLONE: usize = 3;
const PTRACE_EVENT_EXEC: usize = 4;
const PTRACE_EVENT_VFORK_DONE: usize = 5;
const PTRACE_EVENT_EXIT: usize = 6;
const PTRACE_EVENT_SECCOMP: usize = 7;
const PTRACE_EVENT_STOP: usize = 128;

#[derive(Clone, Copy)]
#[repr(C)]
struct PtraceSyscallInfo {
    op: u8,
    pad: [u8; 3],
    arch: u32,
    instruction_pointer: u64,
    stack_pointer: u64,
    /// Linux's entry/exit/seccomp union.  The seccomp member has 60 meaningful
    /// bytes and 8-byte alignment, so the public C structure occupies 88 B.
    data: [u64; 8],
}

#[derive(Clone, Copy)]
#[repr(C)]
struct PtraceRseqConfiguration {
    rseq_abi_pointer: u64,
    rseq_abi_size: u32,
    signature: u32,
}

#[cfg(target_arch = "riscv64")]
const AUDIT_ARCH_NATIVE: u32 = 0xc000_00f3;
#[cfg(target_arch = "loongarch64")]
const AUDIT_ARCH_NATIVE: u32 = 0xc000_0102;

/// Complete Linux userspace control block used by current 64-bit glibc.
#[derive(Clone, Copy, Debug)]
#[repr(C, align(32))]
struct RseqAbi {
    cpu_id_start: u32,
    cpu_id: u32,
    rseq_cs: u64,
    flags: u32,
    node_id: u32,
    mm_cid: u32,
}

#[derive(Clone, Copy, Debug)]
#[repr(C, align(32))]
struct RseqCriticalSection {
    version: u32,
    flags: u32,
    start_ip: u64,
    post_commit_offset: u64,
    abort_ip: u64,
}

/// Register or unregister the calling thread's restartable-sequence area.
pub fn sys_rseq(addr: usize, len: usize, flags: u32, signature: u32) -> SysResult {
    let task = current_task().unwrap().clone();
    if flags & !RSEQ_FLAG_UNREGISTER != 0 {
        return Err(SysError::EINVAL);
    }
    if flags == RSEQ_FLAG_UNREGISTER {
        let mut slot = task.rseq.lock();
        let registered = slot.as_ref().ok_or(SysError::EINVAL)?;
        if registered.addr != addr || registered.len != len || registered.signature != signature {
            return Err(SysError::EINVAL);
        }
        *slot = None;
        return Ok(0);
    }
    if len < RSEQ_ABI_SIZE || addr & 31 != 0 {
        return Err(SysError::EINVAL);
    }
    writer_slice::<u8>(addr, RSEQ_ABI_SIZE)?;
    let mut slot = task.rseq.lock();
    if slot.is_some() {
        return Err(SysError::EBUSY);
    }
    let cpu = current_processor().id();
    let mut abi = read_val::<RseqAbi>(addr)?;
    abi.cpu_id_start = cpu as u32;
    abi.cpu_id = cpu as u32;
    abi.node_id = 0;
    abi.mm_cid = 0;
    write_val(addr, abi)?;
    *slot = Some(RseqRegistration {
        addr,
        len,
        signature,
        last_cpu: Some(cpu),
        abort_pending: false,
    });
    Ok(0)
}

/// Publish the current CPU and redirect an interrupted critical section to
/// its userspace abort handler. The mapping is revalidated on every write.
pub(crate) fn rseq_prepare_user(task: &Arc<TaskBlock>) {
    let cpu = current_processor().id();
    let mut slot = task.rseq.lock();
    let Some(mut registration) = *slot else {
        return;
    };
    registration.abort_pending |= registration.last_cpu != Some(cpu);

    let mut abi = match read_val::<RseqAbi>(registration.addr) {
        Ok(abi) => abi,
        Err(_) => {
            *slot = None;
            return;
        }
    };
    if registration.abort_pending && abi.rseq_cs != 0 {
        if let Ok(cs) = read_val::<RseqCriticalSection>(abi.rseq_cs as usize) {
            let start = cs.start_ip as usize;
            let post_commit = start.checked_add(cs.post_commit_offset as usize);
            let abort_ip = cs.abort_ip as usize;
            let signature_matches = abort_ip
                .checked_sub(core::mem::size_of::<u32>())
                .and_then(|sig_addr| read_val::<u32>(sig_addr).ok())
                == Some(registration.signature);
            let pc = *task.get_trap_cx().sepc();
            if cs.version == 0
                && cs.flags == 0
                && post_commit.is_some_and(|end| pc >= start && pc < end)
                && signature_matches
            {
                *task.get_trap_cx().sepc() = abort_ip;
            }
        }
        abi.rseq_cs = 0;
    }
    abi.cpu_id_start = cpu as u32;
    abi.cpu_id = cpu as u32;
    abi.node_id = 0;
    abi.mm_cid = 0;
    if write_val(registration.addr, abi).is_err() {
        *slot = None;
        return;
    }
    registration.last_cpu = Some(cpu);
    registration.abort_pending = false;
    *slot = Some(registration);
}

#[derive(Clone, Copy)]
#[repr(C)]
struct PtraceIoVec {
    base: usize,
    len: usize,
}

#[cfg(target_arch = "riscv64")]
#[derive(Clone, Copy)]
#[repr(C)]
struct LinuxPtraceRegs {
    pc: usize,
    x1_to_x31: [usize; 31],
}

#[cfg(target_arch = "loongarch64")]
#[derive(Clone, Copy)]
#[repr(C)]
struct LinuxPtraceRegs {
    regs: [usize; 32],
    orig_a0: usize,
    csr_era: usize,
    csr_badv: usize,
    reserved: [usize; 10],
}

#[cfg(target_arch = "riscv64")]
fn ptrace_regs_snapshot(target: &Arc<TaskBlock>) -> LinuxPtraceRegs {
    let context = target.get_trap_cx();
    let mut regs = LinuxPtraceRegs {
        pc: *context.sepc(),
        x1_to_x31: [0; 31],
    };
    for register in 1..32 {
        regs.x1_to_x31[register - 1] = context.user_gpr(register);
    }
    regs
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_regs_snapshot(target: &Arc<TaskBlock>) -> LinuxPtraceRegs {
    let context = target.get_trap_cx();
    let mut regs = LinuxPtraceRegs {
        regs: [0; 32],
        orig_a0: target.ptrace.lock().orig_a0,
        csr_era: *context.sepc(),
        csr_badv: 0,
        reserved: [0; 10],
    };
    for register in 0..32 {
        regs.regs[register] = context.user_gpr(register);
    }
    regs
}

#[cfg(target_arch = "riscv64")]
fn ptrace_regs_apply(target: &Arc<TaskBlock>, regs: &LinuxPtraceRegs) {
    let context = target.get_trap_cx();
    *context.sepc() = regs.pc;
    for register in 1..32 {
        context.set_user_gpr(register, regs.x1_to_x31[register - 1]);
    }
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_regs_apply(target: &Arc<TaskBlock>, regs: &LinuxPtraceRegs) {
    target.ptrace.lock().orig_a0 = regs.orig_a0;
    let context = target.get_trap_cx();
    *context.sepc() = regs.csr_era;
    for register in 1..32 {
        context.set_user_gpr(register, regs.regs[register]);
    }
}

fn bytes_of<T>(value: &T) -> &[u8] {
    unsafe {
        core::slice::from_raw_parts((value as *const T).cast::<u8>(), core::mem::size_of::<T>())
    }
}

fn bytes_of_mut<T>(value: &mut T) -> &mut [u8] {
    unsafe {
        core::slice::from_raw_parts_mut((value as *mut T).cast::<u8>(), core::mem::size_of::<T>())
    }
}

fn ptrace_get_regs(target: &Arc<TaskBlock>, destination: usize) -> SysResult {
    if destination == 0 {
        return Err(SysError::EFAULT);
    }
    write_val(destination, ptrace_regs_snapshot(target))?;
    Ok(0)
}

fn ptrace_set_regs(target: &Arc<TaskBlock>, source: usize) -> SysResult {
    if source == 0 {
        return Err(SysError::EFAULT);
    }
    let regs = read_val::<LinuxPtraceRegs>(source)?;
    ptrace_regs_apply(target, &regs);
    Ok(0)
}

fn ptrace_get_regset(target: &Arc<TaskBlock>, note: usize, iovec_ptr: usize) -> SysResult {
    const NT_PRSTATUS: usize = 1;
    if note != NT_PRSTATUS {
        return Err(SysError::EINVAL);
    }
    let mut iovec = read_val::<PtraceIoVec>(iovec_ptr)?;
    let regs = ptrace_regs_snapshot(target);
    let register_bytes = bytes_of(&regs);
    let copied = iovec.len.min(register_bytes.len());
    if copied != 0 {
        writer_slice::<u8>(iovec.base, copied)?
            .to_mut()
            .copy_from_slice(&register_bytes[..copied]);
    }
    iovec.len = copied;
    write_val(iovec_ptr, iovec)?;
    Ok(0)
}

fn ptrace_set_regset(target: &Arc<TaskBlock>, note: usize, iovec_ptr: usize) -> SysResult {
    const NT_PRSTATUS: usize = 1;
    if note != NT_PRSTATUS {
        return Err(SysError::EINVAL);
    }
    let iovec = read_val::<PtraceIoVec>(iovec_ptr)?;
    let mut regs = ptrace_regs_snapshot(target);
    let register_bytes = bytes_of_mut(&mut regs);
    let copied = iovec.len.min(register_bytes.len());
    if copied == 0 || copied % core::mem::size_of::<usize>() != 0 {
        return Err(SysError::EINVAL);
    }
    register_bytes[..copied].copy_from_slice(reader_slice::<u8>(iovec.base, copied)?.to_ref());
    ptrace_regs_apply(target, &regs);
    Ok(0)
}

fn ptrace_get_syscall_info(
    target: &Arc<TaskBlock>,
    user_size: usize,
    destination: usize,
) -> SysResult {
    if destination == 0 && user_size != 0 {
        return Err(SysError::EFAULT);
    }
    let state = target.ptrace.lock();
    let op = state.last_syscall_stop;
    let orig_a0 = state.orig_a0;
    let seccomp_ret_data = state.last_seccomp_ret_data;
    drop(state);

    let context = target.get_trap_cx();
    let mut info = PtraceSyscallInfo {
        op,
        pad: [0; 3],
        arch: AUDIT_ARCH_NATIVE,
        instruction_pointer: *context.sepc() as u64,
        stack_pointer: *context.sp() as u64,
        data: [0; 8],
    };
    let required = match op {
        1 => {
            info.data[0] = context.syscall_id() as u64;
            info.data[1] = orig_a0 as u64;
            for argument in 1..6 {
                info.data[argument + 1] = context.syscall_arg_nth(argument) as u64;
            }
            80
        }
        2 => {
            let retval = context.syscall_arg_nth(0) as isize;
            info.data[0] = retval as u64;
            info.data[1] = u64::from((-4095..0).contains(&retval));
            // offsetofend(struct ptrace_syscall_info, exit.is_error)
            33
        }
        3 => {
            info.data[0] = context.syscall_id() as u64;
            info.data[1] = orig_a0 as u64;
            for argument in 1..6 {
                info.data[argument + 1] = context.syscall_arg_nth(argument) as u64;
            }
            info.data[7] = u64::from(seccomp_ret_data);
            // offsetofend(struct ptrace_syscall_info, seccomp.ret_data)
            84
        }
        _ => 24,
    };
    let copied = user_size.min(required);
    if copied != 0 {
        writer_slice::<u8>(destination, copied)?
            .to_mut()
            .copy_from_slice(&bytes_of(&info)[..copied]);
    }
    Ok(required as isize)
}

fn ptrace_queue_event(task: &Arc<TaskBlock>, option: usize, event: usize, message: usize) -> bool {
    let mut state = task.ptrace.lock();
    if state.tracer.as_ref().and_then(Weak::upgrade).is_none() || state.options & option == 0 {
        return false;
    }
    state.event_message = message;
    state.stop_event = event;
    state.stop_requested = Some(SIGTRAP);
    true
}

/// Establish the inherited trace relationship before the child is runnable,
/// then queue the parent's fork/clone/vfork event stop.  The child consumes
/// its initial SIGSTOP at its first safe user boundary.
fn ptrace_fork_event(parent: &Arc<TaskBlock>, child: &Arc<TaskBlock>, flags: CloneFlags) {
    let (tracer, options, event, option) = {
        let state = parent.ptrace.lock();
        let Some(tracer) = state.tracer.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let (event, option) = if flags.contains(CloneFlags::VFORK) {
            (PTRACE_EVENT_VFORK, PTRACE_O_TRACEVFORK)
        } else if flags.contains(CloneFlags::THREAD) {
            (PTRACE_EVENT_CLONE, PTRACE_O_TRACECLONE)
        } else {
            (PTRACE_EVENT_FORK, PTRACE_O_TRACEFORK)
        };
        (tracer, state.options, event, option)
    };
    if options & option == 0 {
        return;
    }
    {
        let mut child_state = child.ptrace.lock();
        child_state.tracer = Some(Arc::downgrade(&tracer));
        child_state.options = options;
        child_state.stop_requested = Some(SIGSTOP);
        child.set_ptrace_active(true);
    }
    let event_tid = tracer.pid_namespace().visible_id(child.tid()).unwrap_or(0);
    let queued = ptrace_queue_event(parent, option, event, event_tid);
    debug_assert!(queued);
}

pub(crate) fn ptrace_exec_event(task: &Arc<TaskBlock>, former_tid: usize) {
    // Linux reports a successful traced exec in this order:
    // syscall-entry -> PTRACE_EVENT_EXEC -> syscall-exit.  Keep the in-flight
    // syscall phase intact and publish the event while exec is still inside
    // the syscall future; the trap return path will publish the matching exit
    // stop after this function resumes.
    let visible_tid = task
        .ptrace
        .lock()
        .tracer
        .as_ref()
        .and_then(Weak::upgrade)
        .and_then(|tracer| tracer.pid_namespace().visible_id(former_tid))
        .unwrap_or(0);
    if ptrace_queue_event(task, PTRACE_O_TRACEEXEC, PTRACE_EVENT_EXEC, visible_tid) {
        return;
    }
    // Without TRACEEXEC Linux first publishes the normal execve syscall-exit
    // stop, then delivers the legacy post-exec SIGTRAP as an ordinary signal.
    // Queueing it through the signal path prevents it from replacing the
    // syscall-exit stop at the same return boundary.
    if task
        .ptrace
        .lock()
        .tracer
        .as_ref()
        .and_then(Weak::upgrade)
        .is_some()
    {
        task.recv_sigs_process_level(SigInfo {
            si_signo: SIGTRAP,
            si_code: SigInfo::USER,
            si_pid: Some(task.pid()),
            ..SigInfo::default()
        });
    }
}

fn ptrace_vfork_done_event(task: &Arc<TaskBlock>, child_tid: usize) {
    let visible_tid = task
        .ptrace
        .lock()
        .tracer
        .as_ref()
        .and_then(Weak::upgrade)
        .and_then(|tracer| tracer.pid_namespace().visible_id(child_tid))
        .unwrap_or(0);
    let _ = ptrace_queue_event(
        task,
        PTRACE_O_TRACEVFORKDONE,
        PTRACE_EVENT_VFORK_DONE,
        visible_tid,
    );
}

/// A dying tracer must not leave stopped tracees permanently unreachable.
/// EXITKILL follows Linux's opt-in contract; all other relationships detach
/// and resume without injecting a signal.
pub(crate) fn ptrace_tracer_exit(tracer: &Arc<TaskBlock>) {
    for tracee in TASK_MANAGER.tasks_group() {
        let owned_before_cleanup = tracee
            .ptrace
            .lock()
            .tracer
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|owner| Arc::ptr_eq(&owner, tracer));
        if owned_before_cleanup {
            if let Err(error) = ptrace_cancel_single_step(&tracee) {
                log::warn!(
                    "dying tracer could not restore tracee {} single-step state: {:?}",
                    tracee.tid(),
                    error
                );
            }
        }
        let exitkill = {
            let mut state = tracee.ptrace.lock();
            let owned = state
                .tracer
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|owner| Arc::ptr_eq(&owner, tracer));
            if !owned {
                continue;
            }
            let exitkill = state.options & PTRACE_O_EXITKILL != 0;
            let exit_pending = state.exit_pending;
            *state = Default::default();
            state.exit_pending = exit_pending;
            tracee.set_ptrace_active(exit_pending.is_some());
            exitkill
        };
        if exitkill {
            tracee.recv_sigs_process_level(SigInfo {
                si_signo: SIGKILL,
                si_code: SigInfo::KERNEL,
                si_pid: Some(tracer.pid()),
                ..SigInfo::default()
            });
        }
        tracee.set_running();
        tracee.wake();
    }
}

/// Turn the first exit attempt into a Linux PTRACE_EVENT_EXIT stop.  A later
/// call after PTRACE_CONT consumes `exit_pending` and is allowed to perform the
/// real teardown.  This keeps the tracee's memory and registers inspectable
/// during the event stop without making the synchronous exit path block.
pub(crate) fn ptrace_defer_exit(task: &Arc<TaskBlock>, code: usize) -> bool {
    if let Err(error) = ptrace_cancel_single_step(task) {
        log::warn!(
            "exiting tracee {} could not restore single-step state: {:?}",
            task.tid(),
            error
        );
    }
    let tracer = {
        let mut state = task.ptrace.lock();
        if state.exit_pending.take().is_some() {
            return false;
        }
        let Some(tracer) = state.tracer.as_ref().and_then(Weak::upgrade) else {
            return false;
        };
        if state.options & PTRACE_O_TRACEEXIT == 0 {
            return false;
        }
        state.exit_pending = Some(code);
        state.event_message = code;
        state.stop_event = PTRACE_EVENT_EXIT;
        state.last_syscall_stop = 0;
        state.ptrace_stopped = true;
        state.last_siginfo = Some(SigInfo {
            si_signo: SIGTRAP,
            si_code: SigInfo::CLD_TRAPPED,
            si_pid: Some(task.pid()),
            ..SigInfo::default()
        });
        tracer
    };
    task.publish_wait_status((PTRACE_EVENT_EXIT << 16) | (SIGTRAP << 8) | 0x7f);
    task.set_stopped();
    tracer.recv_sigs_process_level(SigInfo {
        si_signo: SIGCHLD,
        si_code: SigInfo::CLD_TRAPPED,
        si_pid: Some(task.pid()),
        ..SigInfo::default()
    });
    true
}

/// Called by the scheduler after a stopped task has been resumed.  The pending
/// code remains in PtraceState until `do_exit` consumes it, preventing a
/// spurious wake from bypassing or duplicating process teardown.
pub(crate) fn ptrace_finish_pending_exit(task: &Arc<TaskBlock>) -> bool {
    if !task.ptrace_active() {
        return false;
    }
    let code = task.ptrace.lock().exit_pending;
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::fast_ptrace_finish(code.is_none());
    if let Some(code) = code {
        task.do_exit(code);
        return true;
    }
    false
}

/// Stop a tracee only at a saved-user-context boundary.  Cross-CPU attach and
/// interrupt requests set `stop_requested`; the next timer, syscall or other
/// user trap consumes it here.  PTRACE_SYSCALL stops before and after each
/// syscall while preserving the user's register image for the tracer.
/// Returns true only when this invocation actually published the requested
/// syscall entry/exit stop.  An overlapping signal/event stop can consume the
/// same trap boundary first; the syscall entry caller uses this result to
/// honor PTRACE_SYSCALL if the tracer enabled it while handling that stop.
pub(crate) async fn ptrace_trap_stop(task: &Arc<TaskBlock>, syscall_phase: Option<bool>) -> bool {
    if !task.ptrace_active() {
        return false;
    }
    // `Some(false)` is a syscall-entry boundary, `Some(true)` is a
    // syscall-exit boundary, and `None` is an event/signal/interrupt stop.
    // The trap call site knows this fact authoritatively.  Inferring it by
    // toggling the preceding stop breaks as soon as a tracer enables
    // PTRACE_SYSCALL while the tracee is already stopped inside execve.
    let syscall_boundary = syscall_phase.is_some();
    // Exit is a one-way terminal transition.  In particular, the syscall
    // future that emitted PTRACE_EVENT_EXIT must never overwrite Zombie with
    // a later syscall-exit/interrupt stop after the scheduler finishes the
    // pending teardown.
    if task.is_zombie() || task.exit_has_started() {
        return false;
    }
    let cancel_interrupted_step = {
        let state = task.ptrace.lock();
        state.stop_requested.is_some()
            && (state.single_step_requested
                || state.single_step_syscall_exit
                || state.single_step.is_some())
    };
    if cancel_interrupted_step {
        if let Err(error) = ptrace_cancel_single_step(task) {
            log::warn!(
                "ptrace event could not cancel task {} single-step state: {:?}",
                task.tid(),
                error
            );
        }
    }
    let (tracer, signal, event, syscall_stops, phase_before, phase_after, last_stop) = {
        let mut state = task.ptrace.lock();
        if task.is_zombie() || task.exit_has_started() {
            return false;
        }
        let Some(tracer) = state.tracer.as_ref().and_then(Weak::upgrade) else {
            #[cfg(feature = "lifecycle_diag")]
            crate::diag::lifecycle::fast_ptrace_stop(true);
            state.tracer = None;
            state.stop_requested = None;
            state.stop_event = 0;
            task.set_ptrace_active(state.exit_pending.is_some());
            return false;
        };
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::fast_ptrace_stop(false);
        let requested = state.stop_requested.take();
        let syscall_stops = state.syscall_stops;
        let phase_before = state.syscall_stop_is_exit;
        let signal_delivery_stop = core::mem::take(&mut state.signal_delivery_stop);
        let single_step_syscall = syscall_boundary && state.single_step_syscall_exit;
        let signal = requested.or_else(|| {
            single_step_syscall.then_some(SIGTRAP).or_else(|| {
                (syscall_boundary && state.syscall_stops).then_some(
                    SIGTRAP
                        | if state.options & PTRACE_O_TRACESYSGOOD != 0 {
                            0x80
                        } else {
                            0
                        },
                )
            })
        });
        let Some(signal) = signal else {
            return false;
        };
        let event = if requested.is_some() || single_step_syscall {
            core::mem::take(&mut state.stop_event)
        } else {
            let is_exit = syscall_phase.expect("syscall stop without an explicit phase");
            state.last_syscall_stop = if is_exit { 2 } else { 1 };
            state.syscall_stop_is_exit = is_exit;
            0
        };
        if event == PTRACE_EVENT_SECCOMP {
            state.last_syscall_stop = 3;
        } else if requested.is_some() || single_step_syscall {
            state.last_syscall_stop = 0;
        }
        if single_step_syscall {
            state.single_step_syscall_exit = false;
            state.single_step_report = true;
        }
        let siginfo_code = if core::mem::take(&mut state.single_step_report) {
            2 // TRAP_TRACE
        } else if event != 0 {
            ((event << 8) | SIGTRAP) as i32
        } else if syscall_boundary {
            (signal & 0xff) as i32
        } else {
            SigInfo::CLD_TRAPPED
        };
        if !signal_delivery_stop {
            state.last_siginfo = Some(SigInfo {
                si_signo: signal & 0x7f,
                si_code: siginfo_code,
                si_pid: Some(task.pid()),
                ..SigInfo::default()
            });
        }
        state.ptrace_stopped = true;
        (
            tracer,
            signal,
            event,
            syscall_stops,
            phase_before,
            state.syscall_stop_is_exit,
            state.last_syscall_stop,
        )
    };

    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::ptrace_stop(
        task.tid(),
        syscall_boundary,
        event,
        signal,
        syscall_stops,
        phase_before,
        phase_after,
        last_stop,
        task.get_status() as usize,
        "publish",
    );

    // Keep the terminal-state check adjacent to publication as well.  This
    // closes the cross-CPU window between dropping ptrace state and changing
    // the scheduler-visible task state.
    if task.is_zombie() || task.exit_has_started() {
        return false;
    }

    task.publish_wait_status((event << 16) | ((signal & 0xff) << 8) | 0x7f);
    task.set_stopped();
    tracer.recv_sigs_process_level(SigInfo {
        si_signo: SIGCHLD,
        si_code: SigInfo::CLD_TRAPPED,
        si_pid: Some(task.pid()),
        ..SigInfo::default()
    });
    while task.is_stopped() && !task.is_zombie() {
        suspend_now().await;
    }
    #[cfg(feature = "lifecycle_diag")]
    {
        let (syscall_stops, phase, last_stop) = {
            let state = task.ptrace.lock();
            (
                state.syscall_stops,
                state.syscall_stop_is_exit,
                state.last_syscall_stop,
            )
        };
        crate::diag::lifecycle::ptrace_stop(
            task.tid(),
            syscall_boundary,
            event,
            signal,
            syscall_stops,
            phase,
            phase,
            last_stop,
            task.get_status() as usize,
            "resume",
        );
    }
    syscall_boundary && last_stop != 0
}

/// Convert an ordinary pending signal into a Linux ptrace signal-delivery
/// stop.  The signal has already been dequeued from the normal queue; its full
/// siginfo is retained until the tracer chooses a signal (or zero) when it
/// resumes the tracee.
pub(crate) fn ptrace_intercept_signal(task: &Arc<TaskBlock>, signal: SigInfo) -> bool {
    if signal.si_signo == SIGKILL {
        return false;
    }
    let mut state = task.ptrace.lock();
    if state.tracer.as_ref().and_then(Weak::upgrade).is_none() {
        return false;
    }
    if state.injected_signal == Some(signal.si_signo) {
        state.injected_signal = None;
        return false;
    }
    // An event/interrupt stop already owns this return-to-user boundary.  Put
    // the signal back into the regular queue instead of overwriting that stop.
    if state.stop_requested.is_some() {
        return false;
    }
    state.last_siginfo = Some(signal);
    state.stop_event = 0;
    state.stop_requested = Some(signal.si_signo);
    state.signal_delivery_stop = true;
    true
}

/// Apply PTRACE_O_TRACESECCOMP before a filtered system call.  Returning false
/// means no tracer requested the event and SECCOMP_RET_TRACE must degrade to
/// ENOSYS as required by Linux.
pub(crate) async fn ptrace_seccomp_stop(task: &Arc<TaskBlock>, data: usize) -> bool {
    task.ptrace.lock().last_seccomp_ret_data = data as u32;
    if !ptrace_queue_event(task, PTRACE_O_TRACESECCOMP, PTRACE_EVENT_SECCOMP, data) {
        return false;
    }
    ptrace_trap_stop(task, None).await;
    true
}

fn ptrace_word(target: &Arc<TaskBlock>, addr: usize) -> Result<usize, SysError> {
    let mut bytes = [0u8; core::mem::size_of::<usize>()];
    target.with_mut_vm_space(|space| {
        if space.range_has_secretmem(VirtAddr::from(addr), bytes.len()) {
            return Err(SysError::EIO);
        }
        for (offset, byte) in bytes.iter_mut().enumerate() {
            let va = VirtAddr::from(addr.checked_add(offset).ok_or(SysError::EFAULT)?);
            let pa =
                translate_uva_checked(space, va, MemAccessKind::READ).ok_or(SysError::EFAULT)?;
            *byte = unsafe { *pa.get_ref::<u8>() };
        }
        Ok::<(), SysError>(())
    })?;
    Ok(usize::from_ne_bytes(bytes))
}

#[inline]
fn ptrace_sync_instruction_cache() -> SysResult {
    // RFENCE must target online harts only. Passing the board's compile-time
    // maximum makes OpenSBI reject masks that include absent harts under
    // smaller `-smp` configurations.
    #[cfg(feature = "smp")]
    let targets = crate::smp::tlb::hart_online_mask();
    #[cfg(not(feature = "smp"))]
    let targets = 1usize << Instruction::get_tp();
    #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
    let synchronized = crate::smp::ipi::sync_instruction_cache(targets);
    #[cfg(not(all(feature = "smp", target_arch = "loongarch64")))]
    let synchronized = Instruction::sync_instruction_cache(targets);
    if synchronized {
        Ok(0)
    } else {
        Err(SysError::EIO)
    }
}

fn ptrace_write_word(target: &Arc<TaskBlock>, addr: usize, value: usize) -> SysResult {
    let bytes = value.to_ne_bytes();
    let result = target.with_mut_vm_space(|space| {
        if space.range_has_secretmem(VirtAddr::from(addr), bytes.len()) {
            return Err(SysError::EIO);
        }
        for (offset, byte) in bytes.iter().enumerate() {
            let va = VirtAddr::from(addr.checked_add(offset).ok_or(SysError::EFAULT)?);
            let pa =
                translate_uva_checked(space, va, MemAccessKind::WRITE).ok_or(SysError::EFAULT)?;
            unsafe { *pa.get_mut::<u8>() = *byte };
        }
        Ok(0)
    });
    result?;
    ptrace_sync_instruction_cache()
}

#[cfg(target_arch = "riscv64")]
fn ptrace_read_instruction_bytes(
    target: &Arc<TaskBlock>,
    addr: usize,
    length: usize,
) -> Result<u32, SysError> {
    debug_assert!(matches!(length, 2 | 4));
    target.with_mut_vm_space(|space| {
        let mut bytes = [0u8; 4];
        for (offset, byte) in bytes[..length].iter_mut().enumerate() {
            let va = VirtAddr::from(addr.checked_add(offset).ok_or(SysError::EFAULT)?);
            let pa =
                translate_uva_checked(space, va, MemAccessKind::EXECUTE).ok_or(SysError::EFAULT)?;
            *byte = unsafe { *pa.get_ref::<u8>() };
        }
        Ok(u32::from_le_bytes(bytes))
    })
}

#[cfg(target_arch = "riscv64")]
fn ptrace_instruction_pa(target: &Arc<TaskBlock>, addr: usize) -> Result<usize, SysError> {
    target.with_mut_vm_space(|space| {
        translate_uva_checked(space, VirtAddr::from(addr), MemAccessKind::EXECUTE)
            .map(|pa| pa.0)
            .ok_or(SysError::EFAULT)
    })
}

/// Debug writes intentionally bypass the VMA's W bit after validating that
/// the address is executable. This is the same privilege required by
/// PTRACE_POKETEXT; the exact bytes are retained and restored before the
/// tracee can leave single-step mode.
#[cfg(target_arch = "riscv64")]
fn ptrace_write_instruction_bytes(
    target: &Arc<TaskBlock>,
    addr: usize,
    value: u32,
    length: usize,
) -> SysResult {
    debug_assert!(matches!(length, 2 | 4));
    let bytes = value.to_le_bytes();
    target.with_mut_vm_space(|space| {
        for (offset, byte) in bytes[..length].iter().enumerate() {
            let va = VirtAddr::from(addr.checked_add(offset).ok_or(SysError::EFAULT)?);
            let pa =
                translate_uva_checked(space, va, MemAccessKind::EXECUTE).ok_or(SysError::EFAULT)?;
            unsafe { *pa.get_mut::<u8>() = *byte };
        }
        Ok(0)
    })?;
    ptrace_sync_instruction_cache()?;
    Ok(0)
}

#[inline]
fn sign_extend(value: usize, bits: usize) -> isize {
    ((value << (usize::BITS as usize - bits)) as isize) >> (usize::BITS as usize - bits)
}

/// Decode the architecturally visible successor of one RV64GC instruction.
/// This mirrors Linux's RISC-V kgdb step decoder and includes all compressed
/// control-flow forms valid on RV64.
#[cfg(target_arch = "riscv64")]
fn ptrace_riscv_next_pc(target: &Arc<TaskBlock>, pc: usize, instruction: u32) -> usize {
    let cx = target.get_trap_cx();
    if instruction & 0x3 != 0x3 {
        let insn = instruction as u16;
        let quadrant = insn & 0x3;
        let funct3 = (insn >> 13) & 0x7;
        if quadrant == 0x2
            && ((insn >> 12) & 0xf == 0x8 || (insn >> 12) & 0xf == 0x9)
            && (insn >> 2) & 0x1f == 0
            && (insn >> 7) & 0x1f != 0
        {
            return cx.user_gpr(((insn >> 7) & 0x1f) as usize) & !1;
        }
        if quadrant == 0x1 && funct3 == 0x5 {
            let raw = (((insn as usize >> 12) & 1) << 11)
                | (((insn as usize >> 11) & 1) << 4)
                | (((insn as usize >> 9) & 0x3) << 8)
                | (((insn as usize >> 8) & 1) << 10)
                | (((insn as usize >> 7) & 1) << 6)
                | (((insn as usize >> 6) & 1) << 7)
                | (((insn as usize >> 3) & 0x7) << 1)
                | (((insn as usize >> 2) & 1) << 5);
            return pc.wrapping_add_signed(sign_extend(raw, 12));
        }
        if quadrant == 0x1 && matches!(funct3, 0x6 | 0x7) {
            let raw = (((insn as usize >> 12) & 1) << 8)
                | (((insn as usize >> 10) & 0x3) << 3)
                | (((insn as usize >> 5) & 0x3) << 6)
                | (((insn as usize >> 3) & 0x3) << 1)
                | (((insn as usize >> 2) & 1) << 5);
            let register = 8 + ((insn as usize >> 7) & 0x7);
            let zero = cx.user_gpr(register) == 0;
            if (funct3 == 0x6 && zero) || (funct3 == 0x7 && !zero) {
                return pc.wrapping_add_signed(sign_extend(raw, 9));
            }
        }
        return pc.wrapping_add(2);
    }

    match instruction & 0x7f {
        0x63 => {
            let raw = (((instruction as usize >> 31) & 1) << 12)
                | (((instruction as usize >> 7) & 1) << 11)
                | (((instruction as usize >> 25) & 0x3f) << 5)
                | (((instruction as usize >> 8) & 0xf) << 1);
            let lhs = cx.user_gpr(((instruction >> 15) & 0x1f) as usize);
            let rhs = cx.user_gpr(((instruction >> 20) & 0x1f) as usize);
            let taken = match (instruction >> 12) & 0x7 {
                0 => lhs == rhs,
                1 => lhs != rhs,
                4 => (lhs as isize) < (rhs as isize),
                5 => (lhs as isize) >= (rhs as isize),
                6 => lhs < rhs,
                7 => lhs >= rhs,
                _ => false,
            };
            if taken {
                pc.wrapping_add_signed(sign_extend(raw, 13))
            } else {
                pc.wrapping_add(4)
            }
        }
        0x6f => {
            let raw = (((instruction as usize >> 31) & 1) << 20)
                | (((instruction as usize >> 12) & 0xff) << 12)
                | (((instruction as usize >> 20) & 1) << 11)
                | (((instruction as usize >> 21) & 0x3ff) << 1);
            pc.wrapping_add_signed(sign_extend(raw, 21))
        }
        0x67 if (instruction >> 12) & 0x7 == 0 => {
            let base = cx.user_gpr(((instruction >> 15) & 0x1f) as usize);
            let immediate = sign_extend((instruction >> 20) as usize, 12);
            base.wrapping_add_signed(immediate) & !1
        }
        _ => pc.wrapping_add(4),
    }
}

#[cfg(target_arch = "riscv64")]
fn ptrace_riscv_plan(target: &Arc<TaskBlock>) -> Result<PtraceSingleStep, SysError> {
    let source_pc = *target.get_trap_cx().sepc();
    let half = ptrace_read_instruction_bytes(target, source_pc, 2)?;
    let source_len = if half & 0x3 == 0x3 { 4 } else { 2 };
    let source = ptrace_read_instruction_bytes(target, source_pc, source_len)?;
    let breakpoint_pc = ptrace_riscv_next_pc(target, source_pc, source);
    let target_half = ptrace_read_instruction_bytes(target, breakpoint_pc, 2)?;
    let breakpoint_len = if target_half & 0x3 == 0x3 { 4 } else { 2 };
    let original_instruction =
        ptrace_read_instruction_bytes(target, breakpoint_pc, breakpoint_len)?;
    let breakpoint_pa = ptrace_instruction_pa(target, breakpoint_pc)?;
    Ok(PtraceSingleStep {
        source_pc,
        breakpoint_pc,
        breakpoint_pa,
        original_instruction,
        breakpoint_len: breakpoint_len as u8,
    })
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_arch_plan(target: &Arc<TaskBlock>) -> Result<PtraceSingleStep, SysError> {
    if !hal::trap::ptrace_single_step_supported() {
        return Err(SysError::EIO);
    }
    let pc = *target.get_trap_cx().sepc();
    Ok(PtraceSingleStep {
        source_pc: pc,
        breakpoint_pc: pc,
        breakpoint_pa: 0,
        original_instruction: 0,
        breakpoint_len: 0,
    })
}

#[cfg(target_arch = "riscv64")]
fn ptrace_arch_plan(target: &Arc<TaskBlock>) -> Result<PtraceSingleStep, SysError> {
    ptrace_riscv_plan(target)
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_loongarch_instruction(target: &Arc<TaskBlock>, pc: usize) -> Result<u32, SysError> {
    target.with_mut_vm_space(|space| {
        let mut bytes = [0u8; 4];
        for (offset, byte) in bytes.iter_mut().enumerate() {
            let va = VirtAddr::from(pc.checked_add(offset).ok_or(SysError::EFAULT)?);
            let pa =
                translate_uva_checked(space, va, MemAccessKind::EXECUTE).ok_or(SysError::EFAULT)?;
            *byte = unsafe { *pa.get_ref::<u8>() };
        }
        Ok(u32::from_le_bytes(bytes))
    })
}

/// Linux treats a branch back to its own PC as one completed instruction.
/// When FWPS.SKIP is unreliable for an instruction at the saved source PC we
/// retry it, except for these genuine self loops, which must stop immediately
/// or the tracee would run forever.
#[cfg(target_arch = "loongarch64")]
fn ptrace_loongarch_is_self_loop(target: &Arc<TaskBlock>, pc: usize) -> bool {
    let Ok(instruction) = ptrace_loongarch_instruction(target, pc) else {
        // The watch exception proves the PC was executable immediately before
        // entry. A concurrent unmap means it cannot be retried safely.
        return true;
    };
    let opcode = instruction >> 26;
    match opcode {
        0x14 | 0x15 => instruction & 0x03ff_ffff == 0, // b / bl 0
        0x10 | 0x11 | 0x12 => {
            // beqz/bnez/bceqz/bcnez: immediate_h[4:0], immediate_l[15:0].
            instruction & 0x1f == 0 && (instruction >> 10) & 0xffff == 0
        }
        0x16..=0x1b => (instruction >> 10) & 0xffff == 0,
        0x13 => {
            let rj = ((instruction >> 5) & 0x1f) as usize;
            let immediate = sign_extend(((instruction >> 10) & 0xffff) as usize, 16);
            target
                .get_trap_cx()
                .user_gpr(rj)
                .wrapping_add_signed(immediate.wrapping_mul(4))
                == pc
        }
        _ => false,
    }
}

#[cfg(target_arch = "riscv64")]
fn ptrace_riscv_emulate_self_loop(target: &Arc<TaskBlock>, step: PtraceSingleStep) {
    let instruction = step.original_instruction;
    let pc = step.source_pc;
    let cx = target.get_trap_cx();
    if instruction & 0x3 != 0x3 {
        let insn = instruction as u16;
        let funct4 = (insn >> 12) & 0xf;
        if insn & 0x3 == 0x2 && funct4 == 0x9 && (insn >> 2) & 0x1f == 0 {
            cx.set_user_gpr(1, pc.wrapping_add(2));
        }
    } else if matches!(instruction & 0x7f, 0x6f | 0x67) {
        let rd = ((instruction >> 7) & 0x1f) as usize;
        cx.set_user_gpr(rd, pc.wrapping_add(4));
    }
}

/// Restore an active software/hardware step before any ptrace command changes
/// the saved context or releases the tracee. Repeated calls are idempotent.
pub(crate) fn ptrace_cancel_single_step(target: &Arc<TaskBlock>) -> SysResult {
    let (step, was_pending) = {
        let mut state = target.ptrace.lock();
        let was_pending = state.single_step_requested || state.single_step_syscall_exit;
        state.single_step_requested = false;
        state.single_step_syscall_exit = false;
        state.single_step_report = false;
        (state.single_step.take(), was_pending)
    };
    #[cfg(target_arch = "riscv64")]
    if let Some(step) = step {
        if step.breakpoint_len != 0 {
            ptrace_write_instruction_bytes(
                target,
                step.breakpoint_pc,
                step.original_instruction,
                step.breakpoint_len as usize,
            )?;
        }
    }
    #[cfg(target_arch = "loongarch64")]
    {
        if step.is_some() || was_pending {
            // The ptrace request runs in the tracer's context and can execute
            // on a different CPU. Only clear the tracee's saved PWE bit here;
            // the per-CPU slot is harmless while PWE is clear and will be
            // overwritten by the next tracee that owns it.
            hal::trap::ptrace_single_step_disarm_context(target.get_trap_cx());
            ptrace_la_step_owner_remove(target.tid());
        }
    }
    #[cfg(target_arch = "riscv64")]
    let _ = was_pending;
    Ok(0)
}

fn ptrace_may_access(tracer: &Arc<TaskBlock>, target: &Arc<TaskBlock>) -> bool {
    if tracer.euid() == 0 || tracer.has_capability(crate::task::cap::CapSet::SysPtrace) {
        return true;
    }
    crate::syscall::misc::task_dumpable(target)
        && tracer.euid() == target.ruid()
        && tracer.euid() == target.euid()
        && tracer.euid() == target.suid()
}

/// Arm a requested step at the last safe point before user return. Signal
/// delivery runs before this call and may replace the PC, so the successor is
/// always decoded from the context that will actually execute.
pub(crate) async fn ptrace_prepare_single_step(target: &Arc<TaskBlock>) {
    let (mut requested, active, traced) = {
        let state = target.ptrace.lock();
        (
            state.single_step_requested,
            state.single_step,
            state.tracer.as_ref().and_then(Weak::upgrade).is_some(),
        )
    };
    if !traced {
        if requested || active.is_some() {
            if let Err(error) = ptrace_cancel_single_step(target) {
                log::warn!(
                    "orphaned tracee {} could not cancel single-step state: {:?}",
                    target.tid(),
                    error
                );
            }
        }
        return;
    }
    if !requested {
        #[cfg(target_arch = "loongarch64")]
        {
            if let Some(mut step) = active {
                let cpu = Instruction::get_tp();
                let current_pc = *target.get_trap_cx().sepc();
                // breakpoint_len==1 denotes the in-flight LL/SC continuation;
                // no scheduler await exists on that path, so preserving FWPS
                // and KLO is both necessary and safe. In all other cases a
                // signal may have replaced PC even on the same CPU.
                if ptrace_la_step_owner_is(cpu, target.tid())
                    && (step.breakpoint_len == 1 || current_pc == step.source_pc)
                {
                    return;
                }
                assert!(
                    hal::trap::ptrace_single_step_arm(
                        target.get_trap_cx(),
                        current_pc,
                        current_pc == step.source_pc,
                    ),
                    "LoongArch instruction breakpoint disappeared while stepping"
                );
                step.source_pc = current_pc;
                step.breakpoint_pc = current_pc;
                step.breakpoint_pa = cpu;
                ptrace_la_step_owner_set(cpu, target.tid());
                target.ptrace.lock().single_step = Some(step);
            }
            return;
        }
        #[cfg(target_arch = "riscv64")]
        {
            if let Some(step) = active {
                let current_pc = *target.get_trap_cx().sepc();
                if current_pc == step.source_pc || current_pc == step.breakpoint_pc {
                    return;
                }
                // Signal delivery replaced the saved PC after the old
                // breakpoint was planted. Restore it, then fall through and
                // decode the handler's first instruction without recursively
                // constructing an async future.
                if let Err(error) = ptrace_cancel_single_step(target) {
                    log::warn!(
                        "signal delivery could not relocate task {} breakpoint: {:?}",
                        target.tid(),
                        error
                    );
                }
                requested = true;
            } else {
                return;
            }
        }
    }
    debug_assert!(requested);

    let mut step = match ptrace_arch_plan(target) {
        Ok(step) => step,
        Err(_) => {
            {
                let mut state = target.ptrace.lock();
                state.single_step_requested = false;
                state.single_step_report = true;
                state.stop_requested = Some(SIGTRAP);
            }
            ptrace_trap_stop(target, None).await;
            return;
        }
    };

    #[cfg(target_arch = "riscv64")]
    {
        if step.breakpoint_pc == step.source_pc {
            ptrace_riscv_emulate_self_loop(target, step);
            {
                let mut state = target.ptrace.lock();
                state.single_step_requested = false;
                state.single_step_report = true;
                state.stop_requested = Some(SIGTRAP);
            }
            ptrace_trap_stop(target, None).await;
            return;
        }
        let breakpoint = if step.breakpoint_len == 2 {
            0x9002 // C.EBREAK
        } else {
            0x0010_0073 // EBREAK
        };
        if ptrace_write_instruction_bytes(
            target,
            step.breakpoint_pc,
            breakpoint,
            step.breakpoint_len as usize,
        )
        .is_err()
        {
            // The bytes are written before RFENCE.I reports firmware failure;
            // never leave an unowned EBREAK behind on that error path.
            let _ = ptrace_write_instruction_bytes(
                target,
                step.breakpoint_pc,
                step.original_instruction,
                step.breakpoint_len as usize,
            );
            {
                let mut state = target.ptrace.lock();
                state.single_step_requested = false;
                state.single_step_report = true;
                state.stop_requested = Some(SIGTRAP);
            }
            ptrace_trap_stop(target, None).await;
            return;
        }
    }
    #[cfg(target_arch = "loongarch64")]
    {
        assert!(
            hal::trap::ptrace_single_step_arm(target.get_trap_cx(), step.source_pc, true),
            "LoongArch instruction breakpoint disappeared while stepping"
        );
        step.breakpoint_pa = Instruction::get_tp();
        ptrace_la_step_owner_set(step.breakpoint_pa, target.tid());
    }

    let retained = {
        let mut state = target.ptrace.lock();
        if state.tracer.as_ref().and_then(Weak::upgrade).is_some() {
            state.single_step_requested = false;
            state.single_step = Some(step);
            true
        } else {
            state.single_step_requested = false;
            false
        }
    };
    if !retained {
        // A tracer can exit between the deferred request and this final arm.
        // Roll back the architecture resource directly: ptrace state no
        // longer owns `step`, so the generic cancellation path cannot find it.
        #[cfg(target_arch = "riscv64")]
        if let Err(error) = ptrace_write_instruction_bytes(
            target,
            step.breakpoint_pc,
            step.original_instruction,
            step.breakpoint_len as usize,
        ) {
            log::warn!(
                "orphaned RISC-V tracee {} could not restore breakpoint: {:?}",
                target.tid(),
                error
            );
        }
        #[cfg(target_arch = "loongarch64")]
        {
            hal::trap::ptrace_single_step_cancel(target.get_trap_cx());
            ptrace_la_step_owner_remove(target.tid());
        }
    }
}

/// Consume a breakpoint caused by PTRACE_SINGLESTEP. A software breakpoint
/// can be visible briefly through a shared executable page; a non-owner waits
/// until the owner restores the instruction and then retries the same PC.
pub(crate) async fn ptrace_breakpoint_trap(target: &Arc<TaskBlock>) -> bool {
    #[cfg(target_arch = "riscv64")]
    {
        let pc = *target.get_trap_cx().sepc();
        let own = target.ptrace.lock().single_step;
        if own.is_some() {
            if let Err(error) = ptrace_cancel_single_step(target) {
                log::warn!(
                    "single-step trap could not restore task {} instruction: {:?}",
                    target.tid(),
                    error
                );
            }
            {
                let mut state = target.ptrace.lock();
                state.single_step_report = true;
                state.stop_requested = Some(SIGTRAP);
            }
            ptrace_trap_stop(target, None).await;
            return true;
        }

        let mut waited_for_foreign_step = false;
        loop {
            let pa = match ptrace_instruction_pa(target, pc) {
                Ok(pa) => pa,
                Err(_) => return false,
            };
            let foreign_active = TASK_MANAGER.tasks_group().into_iter().any(|candidate| {
                candidate
                    .ptrace
                    .lock()
                    .single_step
                    .is_some_and(|step| step.breakpoint_pa == pa)
            });
            if !foreign_active {
                // The original trap came from another tracee's temporary
                // breakpoint. It has now been restored, so retry the same PC
                // instead of manufacturing a process-directed SIGTRAP.
                return waited_for_foreign_step;
            }
            waited_for_foreign_step = true;
            suspend_now().await;
        }
    }
    #[cfg(target_arch = "loongarch64")]
    {
        if target.ptrace.lock().single_step.is_none() {
            return false;
        }
        match hal::trap::ptrace_single_step_trap(target.get_trap_cx()) {
            1 => {
                let mut state = target.ptrace.lock();
                let Some(step) = state.single_step.as_mut() else {
                    drop(state);
                    hal::trap::ptrace_single_step_cancel(target.get_trap_cx());
                    ptrace_la_step_owner_remove(target.tid());
                    return false;
                };
                step.breakpoint_len = 1;
                return true;
            }
            0 => {
                if let Err(error) = ptrace_cancel_single_step(target) {
                    log::warn!(
                        "LoongArch BREAK could not cancel task {} stepping: {:?}",
                        target.tid(),
                        error
                    );
                }
            }
            2 => {
                let Some(step) = target.ptrace.lock().single_step else {
                    hal::trap::ptrace_single_step_cancel(target.get_trap_cx());
                    ptrace_la_step_owner_remove(target.tid());
                    return false;
                };
                let pc = *target.get_trap_cx().sepc();
                if pc == step.source_pc && !ptrace_loongarch_is_self_loop(target, pc) {
                    hal::trap::ptrace_single_step_retry_current();
                    return true;
                }
                hal::trap::ptrace_single_step_cancel(target.get_trap_cx());
            }
            _ => unreachable!(),
        }
        ptrace_la_step_owner_remove(target.tid());
        {
            let mut state = target.ptrace.lock();
            state.single_step = None;
            state.single_step_report = true;
            state.stop_requested = Some(SIGTRAP);
        }
        ptrace_trap_stop(target, None).await;
        true
    }
}

fn ptrace_signal(target: &Arc<TaskBlock>, signo: usize, sender: &Arc<TaskBlock>) -> SysResult {
    if signo > crate::signal::SIGRTMAX {
        return Err(SysError::EIO);
    }
    if signo != 0 {
        target.ptrace.lock().injected_signal = Some(signo);
        target.recv_sigs_process_level(SigInfo {
            si_signo: signo,
            si_code: SigInfo::USER,
            si_pid: Some(sender.pid()),
            ..SigInfo::default()
        });
    }
    Ok(0)
}

/// Core ptrace process-control and memory-access requests.
///
/// Register-set encoding remains architecture specific and is deliberately
/// rejected instead of exposing the internal TrapContext as a false Linux ABI.
pub fn sys_ptrace(request: usize, pid: usize, addr: usize, data: usize) -> SysResult {
    const PTRACE_TRACEME: usize = 0;
    const PTRACE_PEEKTEXT: usize = 1;
    const PTRACE_PEEKDATA: usize = 2;
    const PTRACE_PEEKUSER: usize = 3;
    const PTRACE_POKETEXT: usize = 4;
    const PTRACE_POKEDATA: usize = 5;
    const PTRACE_POKEUSER: usize = 6;
    const PTRACE_CONT: usize = 7;
    const PTRACE_KILL: usize = 8;
    const PTRACE_SINGLESTEP: usize = 9;
    const PTRACE_GETREGS: usize = 12;
    const PTRACE_SETREGS: usize = 13;
    const PTRACE_ATTACH: usize = 16;
    const PTRACE_DETACH: usize = 17;
    const PTRACE_SYSCALL: usize = 24;
    const PTRACE_SETOPTIONS: usize = 0x4200;
    const PTRACE_GETEVENTMSG: usize = 0x4201;
    const PTRACE_GETSIGINFO: usize = 0x4202;
    const PTRACE_SETSIGINFO: usize = 0x4203;
    const PTRACE_GETREGSET: usize = 0x4204;
    const PTRACE_SETREGSET: usize = 0x4205;
    const PTRACE_SEIZE: usize = 0x4206;
    const PTRACE_INTERRUPT: usize = 0x4207;
    const PTRACE_LISTEN: usize = 0x4208;
    const PTRACE_GETSIGMASK: usize = 0x420a;
    const PTRACE_SETSIGMASK: usize = 0x420b;
    const PTRACE_GET_SYSCALL_INFO: usize = 0x420e;
    const PTRACE_GET_RSEQ_CONFIGURATION: usize = 0x420f;

    let tracer = current_task().ok_or(SysError::ESRCH)?.clone();
    if request == PTRACE_TRACEME {
        let parent = tracer
            .parent()
            .and_then(|parent| parent.upgrade())
            .ok_or(SysError::ESRCH)?;
        let mut state = tracer.ptrace.lock();
        if state.tracer.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(SysError::EPERM);
        }
        state.tracer = Some(Arc::downgrade(&parent));
        tracer.set_ptrace_active(true);
        return Ok(0);
    }

    let target = TASK_MANAGER
        .get_task(tracer.resolve_namespace_pid(pid).ok_or(SysError::ESRCH)?)
        .ok_or(SysError::ESRCH)?;
    if target.is_zombie() {
        return Err(SysError::ESRCH);
    }
    if Arc::ptr_eq(&target, &tracer) {
        return Err(SysError::EPERM);
    }
    if matches!(request, PTRACE_ATTACH | PTRACE_SEIZE) {
        if !ptrace_may_access(&tracer, &target) {
            return Err(SysError::EPERM);
        }
        let mut state = target.ptrace.lock();
        if state.tracer.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(SysError::EPERM);
        }
        if request == PTRACE_SEIZE && data & !PTRACE_O_MASK != 0 {
            return Err(SysError::EINVAL);
        }
        state.tracer = Some(Arc::downgrade(&tracer));
        state.options = if request == PTRACE_SEIZE { data } else { 0 };
        state.seized = request == PTRACE_SEIZE;
        state.syscall_stops = false;
        state.syscall_stop_is_exit = false;
        state.last_syscall_stop = 0;
        state.stop_requested = (request == PTRACE_ATTACH).then_some(SIGSTOP);
        target.set_ptrace_active(true);
        drop(state);
        if request == PTRACE_ATTACH {
            target.wake();
        }
        return Ok(0);
    }

    let traced_by_caller = target
        .ptrace
        .lock()
        .tracer
        .as_ref()
        .and_then(Weak::upgrade)
        .is_some_and(|owner| Arc::ptr_eq(&owner, &tracer));
    if !traced_by_caller {
        return Err(SysError::ESRCH);
    }

    // With the exception of INTERRUPT, all requests below operate on or
    // resume a saved user context and therefore require a stable ptrace-stop.
    // PTRACE_SEIZE deliberately leaves the tracee running; rejecting access
    // here prevents unlocked TrapContext reads/writes from racing another CPU.
    if request != PTRACE_INTERRUPT && !target.ptrace.lock().ptrace_stopped {
        return Err(SysError::EIO);
    }

    #[cfg(feature = "lifecycle_diag")]
    {
        let state = target.ptrace.lock();
        crate::diag::lifecycle::ptrace_request(
            tracer.tid(),
            target.tid(),
            request,
            data,
            state.last_syscall_stop,
            state.syscall_stop_is_exit,
        );
    }

    match request {
        PTRACE_PEEKTEXT | PTRACE_PEEKDATA => Ok(ptrace_word(&target, addr)? as isize),
        PTRACE_POKETEXT | PTRACE_POKEDATA => {
            ptrace_cancel_single_step(&target)?;
            ptrace_write_word(&target, addr, data)
        }
        PTRACE_PEEKUSER => {
            if addr % core::mem::size_of::<usize>() != 0 {
                return Err(SysError::EIO);
            }
            let regs = ptrace_regs_snapshot(&target);
            let bytes = bytes_of(&regs);
            let end = addr
                .checked_add(core::mem::size_of::<usize>())
                .ok_or(SysError::EIO)?;
            if end > bytes.len() {
                return Err(SysError::EIO);
            }
            let mut word = [0u8; core::mem::size_of::<usize>()];
            word.copy_from_slice(&bytes[addr..end]);
            Ok(usize::from_ne_bytes(word) as isize)
        }
        PTRACE_POKEUSER => {
            ptrace_cancel_single_step(&target)?;
            if addr % core::mem::size_of::<usize>() != 0 {
                return Err(SysError::EIO);
            }
            let mut regs = ptrace_regs_snapshot(&target);
            let bytes = bytes_of_mut(&mut regs);
            let end = addr
                .checked_add(core::mem::size_of::<usize>())
                .ok_or(SysError::EIO)?;
            if end > bytes.len() {
                return Err(SysError::EIO);
            }
            bytes[addr..end].copy_from_slice(&data.to_ne_bytes());
            ptrace_regs_apply(&target, &regs);
            Ok(0)
        }
        PTRACE_GETREGS => ptrace_get_regs(&target, data),
        PTRACE_SETREGS => {
            ptrace_cancel_single_step(&target)?;
            ptrace_set_regs(&target, data)
        }
        PTRACE_GETREGSET => ptrace_get_regset(&target, addr, data),
        PTRACE_SETREGSET => {
            ptrace_cancel_single_step(&target)?;
            ptrace_set_regset(&target, addr, data)
        }
        PTRACE_GET_SYSCALL_INFO => ptrace_get_syscall_info(&target, addr, data),
        PTRACE_GETSIGMASK => {
            if addr != core::mem::size_of::<SigSet>() {
                return Err(SysError::EINVAL);
            }
            write_val(data, target.sig_manager.lock().blocked_sigs)?;
            Ok(0)
        }
        PTRACE_SETSIGMASK => {
            if addr != core::mem::size_of::<SigSet>() {
                return Err(SysError::EINVAL);
            }
            let mut mask = read_val::<SigSet>(data)?;
            mask.remove(SigSet::SIGKILL | SigSet::SIGSTOP);
            target.sig_manager.lock().blocked_sigs = mask;
            Ok(0)
        }
        PTRACE_GET_RSEQ_CONFIGURATION => {
            let registration = *target.rseq.lock();
            let config = PtraceRseqConfiguration {
                rseq_abi_pointer: registration.map_or(0, |entry| entry.addr as u64),
                rseq_abi_size: registration.map_or(0, |entry| entry.len as u32),
                signature: registration.map_or(0, |entry| entry.signature),
            };
            let required = core::mem::size_of::<PtraceRseqConfiguration>();
            let copied = addr.min(required);
            if copied != 0 {
                writer_slice::<u8>(data, copied)?
                    .to_mut()
                    .copy_from_slice(&bytes_of(&config)[..copied]);
            }
            Ok(required as isize)
        }
        PTRACE_SINGLESTEP => {
            if !target.is_stopped() {
                return Err(SysError::EIO);
            }
            if data > crate::signal::SIGRTMAX {
                return Err(SysError::EIO);
            }
            ptrace_cancel_single_step(&target)?;
            let syscall_entry = target.ptrace.lock().last_syscall_stop == 1;
            if !syscall_entry {
                // Validate the final decode/mapping while the ptrace request
                // can still report EIO/EFAULT synchronously. The actual arm
                // is deferred until after an injected signal is delivered.
                let _ = ptrace_arch_plan(&target)?;
            }
            {
                let mut state = target.ptrace.lock();
                state.syscall_stops = false;
                state.syscall_stop_is_exit = false;
                state.last_syscall_stop = 0;
                state.stop_requested = None;
                state.stop_event = 0;
                state.ptrace_stopped = false;
                state.single_step_syscall_exit = syscall_entry;
                state.single_step_requested = !syscall_entry;
            }
            ptrace_signal(&target, data, &tracer)?;
            target.set_running();
            target.wake();
            Ok(0)
        }
        PTRACE_CONT | PTRACE_SYSCALL => {
            ptrace_cancel_single_step(&target)?;
            {
                let mut state = target.ptrace.lock();
                state.syscall_stops = request == PTRACE_SYSCALL;
                state.last_syscall_stop = 0;
                state.stop_requested = None;
                state.stop_event = 0;
                state.ptrace_stopped = false;
            }
            ptrace_signal(&target, data, &tracer)?;
            target.set_running();
            target.wake();
            Ok(0)
        }
        PTRACE_KILL => {
            ptrace_cancel_single_step(&target)?;
            target.ptrace.lock().ptrace_stopped = false;
            ptrace_signal(&target, SIGKILL, &tracer)?;
            target.set_running();
            target.wake();
            Ok(0)
        }
        PTRACE_DETACH => {
            ptrace_cancel_single_step(&target)?;
            {
                let mut state = target.ptrace.lock();
                let exit_pending = state.exit_pending;
                *state = Default::default();
                state.exit_pending = exit_pending;
                target.set_ptrace_active(exit_pending.is_some());
            }
            ptrace_signal(&target, data, &tracer)?;
            target.set_running();
            target.wake();
            Ok(0)
        }
        PTRACE_SETOPTIONS => {
            if data & !PTRACE_O_MASK != 0 {
                return Err(SysError::EINVAL);
            }
            target.ptrace.lock().options = data;
            Ok(0)
        }
        PTRACE_GETEVENTMSG => {
            write_val::<usize>(data, target.ptrace.lock().event_message)?;
            Ok(0)
        }
        PTRACE_GETSIGINFO => {
            let info = target.ptrace.lock().last_siginfo.ok_or(SysError::EINVAL)?;
            write_val(data, LinuxSigInfo::from(info))?;
            Ok(0)
        }
        PTRACE_SETSIGINFO => {
            let user = read_val::<LinuxSigInfo>(data)?;
            if user.si_signo <= 0 || user.si_signo as usize > crate::signal::SIGRTMAX {
                return Err(SysError::EINVAL);
            }
            target.ptrace.lock().last_siginfo = Some(SigInfo {
                si_signo: user.si_signo as usize,
                si_code: user.si_code,
                si_pid: (user._pad[1] > 0).then_some(user._pad[1] as usize),
                ..SigInfo::default()
            });
            Ok(0)
        }
        PTRACE_INTERRUPT => {
            let mut state = target.ptrace.lock();
            if !state.seized {
                return Err(SysError::EIO);
            }
            // PTRACE_SEIZE deliberately has a distinct synthetic stop.  A
            // plain SIGTRAP is a signal-delivery stop and tracers are allowed
            // to inject it back; PTRACE_EVENT_STOP tells strace/gdb that no
            // userspace signal exists and must not be reinjected.
            state.stop_event = PTRACE_EVENT_STOP;
            state.stop_requested = Some(SIGTRAP);
            drop(state);
            target.wake();
            Ok(0)
        }
        PTRACE_LISTEN => {
            if !target.ptrace.lock().seized {
                return Err(SysError::EIO);
            }
            // LISTEN is a non-executing group-stop state. Any interrupted
            // instruction-step state must be removed before SIGCONT can make
            // the tracee runnable through the signal wake path.
            ptrace_cancel_single_step(&target)?;
            target.ptrace.lock().ptrace_stopped = true;
            target.set_stopped();
            target.set_wake_up_sigs(SigSet::SIGCONT | SigSet::SIGKILL);
            Ok(0)
        }
        _ => Err(SysError::EOPNOTSUPP),
    }
}

#[cfg(feature = "cagentdiag")]
static CAGENTDIAG_WAIT_SEQ: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
/// 第一个被观察到同时拥有至少 5 个子进程的 wait4 调用者。
/// CAgent 的协调 Bash 会一次拉起 10 个后台测试；记住它后，即使全局
/// 128 条额度已耗尽，也持续跟踪其最后几个子进程的回收。
#[cfg(feature = "cagentdiag")]
static CAGENTDIAG_COORDINATOR_TID: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// 当 CAgent 协调 Bash 只剩少量子进程时，打印父进程表与子线程组的只读快照。
/// 这里故意不尝试“修复”状态：若最后一个条目是常驻 LLM server，就能证明
/// Bash 仍在等待不属于 TEST_PIDS 的进程；若它已 Zombie/alive=0 却不可回收，
/// 则是内核 ReapState 发布链路的关键不变量遭到破坏，应在定位后直接断言。
#[cfg(feature = "cagentdiag")]
fn cagentdiag_dump_wait_children(parent: &Arc<TaskBlock>, call_id: usize) {
    let children = parent.children();
    for child in children.values() {
        let group = child.thread_group.lock();
        println!(
            "[CAGENTDIAG wait-child] id={} parent={} child={} state={} zombie={} exit={} \
             group_alive={} group_len={} group_exiting={} group_exit={} reap_state={}",
            call_id,
            parent.tid(),
            child.tid(),
            child.get_status() as u8,
            child.is_zombie(),
            child.exit_code(),
            group.get_alive(),
            group.len(),
            group.group_exiting,
            group.group_exit_code,
            group.reap_state_code(),
        );
    }
}

/// 自旋点普查站点号。**号码不在这里分配**——唯一的分配表是
/// `crate::diag::perf::spin_site`，此处只做别名。（旧注释声称「syscall 层取
/// 8..10」，与实际用的 2 矛盾，已删。）
///
/// wait4 的等待循环是**挂起**而非忙等（`suspend_now().await`），所以这里只记
/// 「空转唤醒次数」、tick 恒传 0：把睡眠时长塞进自旋普查会把这张表读废。
/// 关注点是分母——若空转唤醒次数与真正回收的子进程数同量级，说明 SIGCHLD
/// 的投递/合并在制造无效唤醒风暴，那本身就是长尾的一种形态。
#[cfg(feature = "perfdiag")]
const SPIN_SITE_WAIT4_RETRY: usize = crate::diag::perf::spin_site::PROC_WAIT4_SPURIOUS;

bitflags! {
    /// clone(2) 调用使用的位标志，数值与 <bits/sched.h> 保持一致
    pub struct CloneFlags: u64 {
        /// 地址空间（VM）由父子两侧共用
        const VM = 0x0000100;
        /// ★[onsite·RV vfork真因] vfork:父进程挂起直到子 exec/exit,子共享父地址空间+栈。
        ///   原缺此位 → clone(CLONE_VM|CLONE_VFORK) 只识别 CLONE_VM 而共享栈却不挂起父,
        ///   父子并发写共享栈 → 父返回地址帧被子覆盖 → vim/gcc/rustc 派生子进程时段错。
        const VFORK = 0x0004000;
        /// 文件系统相关信息在父子间共享
        const FS = 0x0000200;
        /// 已打开文件的描述符表父子共享
        const FILES = 0x0000400;
        /// 信号处理例程在父子间共享
        const SIGHAND = 0x00000800;
        /// 若置位则向父进程返回一个 pidfd
        const PIDFD = 0x00001000;
        /// 新任务沿用调用方的父进程
        const PARENT = 0x00008000;
        /// 把新任务归入相同的线程组
        const THREAD = 0x00010000;
        /// 沿用 SVID 的 SEM_UNDO 行为
        const SYSVSEM = 0x00040000;
        /// 配置线程局部存储（TLS）
        const SETTLS = 0x00080000;
        /// 在复制 MM 之前先将 TID 写回父进程的用户缓冲区
        const PARENT_SETTID = 0x00100000;
        /// 记录用于退出时清零的内存地址及退出 futex
        const CHILD_CLEARTID = 0x00200000;
        /// 子任务侧把自身 TID 写入用户缓冲区
        const CHILD_SETTID = 0x01000000;
        /// 采用 detached 模式创建
        const DETACHED = 0x00400000;
        /// 阻止 tracer 进程对其进行追踪
        const UNTRACED = 0x00800000;
        /// 新建一个 cgroup 命名空间
        const NEWCGROUP = 0x02000000;
        /// 新建挂载命名空间
        const NEWNS = 0x00020000;
        /// 新建一个 utsname 命名空间
        const NEWUTS = 0x04000000;
        /// 新建一个 IPC 命名空间
        const NEWIPC = 0x08000000;
        /// 新建一个 user 命名空间
        const NEWUSER = 0x10000000;
        /// 新建一个 pid 命名空间
        const NEWPID = 0x20000000;
        /// 新建一个 network 命名空间
        const NEWNET = 0x40000000;
        /// 复制 I/O 上下文
        const IO = 0x80000000 ;
        /// clone3 通过 cgroup fd 选择初始 cgroup
        const INTO_CGROUP = 0x200000000;
        /// 兼容旧版本的标志掩码
        const LEGACY_FLAGS = 0xffffffff ;
    }
}

pub fn sys_unshare(flags: u64) -> SysResult {
    const SUPPORTED: u64 = CloneFlags::FILES.bits()
        | CloneFlags::FS.bits()
        | CloneFlags::NEWNS.bits()
        | CloneFlags::NEWUTS.bits()
        | CloneFlags::NEWIPC.bits()
        | CloneFlags::NEWUSER.bits()
        | CloneFlags::NEWPID.bits()
        | CloneFlags::NEWNET.bits()
        | CloneFlags::NEWCGROUP.bits();
    if flags & !(SUPPORTED | CloneFlags::SYSVSEM.bits()) != 0 {
        return Err(SysError::EINVAL);
    }
    if flags & CloneFlags::SYSVSEM.bits() != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    #[cfg(not(feature = "smp"))]
    if flags & CloneFlags::NEWCGROUP.bits() != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let privileged_namespaces = CloneFlags::NEWNS.bits()
        | CloneFlags::NEWUTS.bits()
        | CloneFlags::NEWIPC.bits()
        | CloneFlags::NEWPID.bits()
        | CloneFlags::NEWNET.bits()
        | CloneFlags::NEWCGROUP.bits();
    // Creating a user namespace is available to an unprivileged caller.  If
    // combined with other namespace flags Linux creates NEWUSER first, so the
    // caller owns the new user namespace for the remaining operations.
    if task.euid() != 0
        && flags & privileged_namespaces != 0
        && flags & CloneFlags::NEWUSER.bits() == 0
    {
        return Err(SysError::EPERM);
    }
    if flags & CloneFlags::FILES.bits() != 0 {
        task.unshare_fd_table();
    }
    // Linux makes CLONE_NEWNS imply CLONE_FS so changing cwd/root/mount view
    // cannot leak through a previously shared fs_struct.
    if flags & (CloneFlags::FS.bits() | CloneFlags::NEWNS.bits()) != 0 {
        task.unshare_fs_context();
    }
    if flags & CloneFlags::NEWNS.bits() != 0 {
        task.unshare_mount_namespace();
    }
    if flags & CloneFlags::NEWUTS.bits() != 0 {
        task.unshare_uts_namespace();
    }
    if flags & CloneFlags::NEWIPC.bits() != 0 {
        task.unshare_ipc_namespace();
    }
    if flags & CloneFlags::NEWNET.bits() != 0 {
        task.unshare_network_namespace();
    }
    if flags & CloneFlags::NEWPID.bits() != 0 {
        task.unshare_pid_namespace().map_err(|_| SysError::EINVAL)?;
    }
    #[cfg(feature = "smp")]
    if flags & CloneFlags::NEWCGROUP.bits() != 0 {
        task.unshare_cgroup_namespace();
    }
    if flags & CloneFlags::NEWUSER.bits() != 0 {
        task.unshare_user_namespace();
    }
    Ok(0)
}

pub fn sys_setns(fd: usize, nstype: u64) -> SysResult {
    const SUPPORTED: u64 = CloneFlags::NEWNS.bits()
        | CloneFlags::NEWUTS.bits()
        | CloneFlags::NEWIPC.bits()
        | CloneFlags::NEWUSER.bits()
        | CloneFlags::NEWPID.bits()
        | CloneFlags::NEWNET.bits()
        | CloneFlags::NEWCGROUP.bits();
    if nstype & !SUPPORTED != 0 {
        return Err(SysError::EINVAL);
    }
    #[cfg(not(feature = "smp"))]
    if nstype & CloneFlags::NEWCGROUP.bits() != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    if task.euid() != 0 {
        return Err(SysError::EPERM);
    }
    let file = fd_file(fd)?;
    let (target, selected) = if let Some(namespace) =
        file.downcast_ref::<crate::fs::procfs::selfdir::pid_dir::NamespaceFile>()
    {
        if nstype != 0 && nstype != namespace.kind() {
            return Err(SysError::EINVAL);
        }
        (namespace.target(), namespace.kind())
    } else {
        if nstype == 0 {
            return Err(SysError::EINVAL);
        }
        (crate::syscall::fd::pidfd_target(fd)?, nstype)
    };
    if selected & CloneFlags::NEWNS.bits() != 0 {
        task.unshare_fs_context();
        task.join_mount_namespace(&target);
    }
    if selected & CloneFlags::NEWUTS.bits() != 0 {
        task.join_uts_namespace(&target);
    }
    if selected & CloneFlags::NEWIPC.bits() != 0 {
        task.join_ipc_namespace(&target);
    }
    if selected & CloneFlags::NEWNET.bits() != 0 {
        task.join_network_namespace(&target);
    }
    if selected & CloneFlags::NEWPID.bits() != 0 {
        task.join_pid_namespace_for_children(&target);
    }
    #[cfg(feature = "smp")]
    if selected & CloneFlags::NEWCGROUP.bits() != 0 {
        task.join_cgroup_namespace(&target);
    }
    if selected & CloneFlags::NEWUSER.bits() != 0 {
        task.join_user_namespace(&target);
    }
    Ok(0)
}

bitflags! {
    /// wait 家族调用的选项位，数值取自 <bits/waitflags.h>
    pub struct WaitOptions: i32 {
        /// 没有可回收的子进程时不阻塞，直接返回
        const WNOHANG = 0x00000001;
        /// 连同处于 stopped 状态的子进程一并报告
        const WUNTRACED = 0x00000002;
        /// 连同被 continue 唤醒的子进程一并报告
        const WCONTINUED = 0x00000008;
        /// waitid 专用：观察状态但不消费/回收。
        const WNOWAIT = 0x01000000;
        /// 只等待由调用线程本身创建的子进程。
        const WNOTHREAD = 0x20000000;
        /// 同时等待普通 SIGCHLD 子进程与 clone 子进程。
        const WALL = 0x40000000;
        /// 只等待退出信号不是 SIGCHLD 的 clone 子进程。
        const WCLONE = 0x80000000u32 as i32;
    }
}

/// 取得调用进程的 pid
pub fn sys_getpid() -> SysResult {
    let me = current_task().unwrap();
    Ok(me.namespace_pid() as isize)
}
/// 取得调用线程的 tid
pub fn sys_gettid() -> SysResult {
    let me = current_task().unwrap();
    Ok(me.namespace_tid() as isize)
}

pub fn sys_kcmp(
    lhs_pid: usize,
    rhs_pid: usize,
    cmp_kind: i32,
    lhs_idx: usize,
    rhs_idx: usize,
) -> SysResult {
    const KCMP_FILE: i32 = 0;
    const KCMP_VM: i32 = 1;
    const KCMP_FILES: i32 = 2;

    // 两个 pid 都必须能解析到现存任务，否则按 ESRCH 处理
    let caller = current_task().ok_or(SysError::ESRCH)?.clone();
    let lookup = |p| {
        TASK_MANAGER
            .get_task(caller.resolve_namespace_pid(p).ok_or(SysError::ESRCH)?)
            .ok_or(SysError::ESRCH)
    };
    let first_task = lookup(lhs_pid)?;
    let second_task = lookup(rhs_pid)?;

    // 内核语义：相同记 0，不同记 1
    let verdict = |same: bool| Ok(if same { 0 } else { 1 });

    match cmp_kind {
        KCMP_FILE => {
            let a = first_task.with_fd_table(|fdt| fdt.get_file(lhs_idx))?;
            let b = second_task.with_fd_table(|fdt| fdt.get_file(rhs_idx))?;
            verdict(Arc::ptr_eq(&a, &b))
        }
        // MOD-PROC-002: KCMP_VM —— 判断两者地址空间是否相同（同进程即指向同一 UserVmSpace）
        KCMP_VM => {
            let first_vm = first_task.get_vm_space();
            let second_vm = second_task.get_vm_space();
            verdict(Arc::ptr_eq(first_vm.as_arc(), second_vm.as_arc()))
        }
        // MOD-PROC-002: KCMP_FILES —— 判断两者 fd 表是否相同（clone/fork 之后即同一 Shared<FdTable>）
        KCMP_FILES => verdict(Arc::ptr_eq(
            &first_task.fd_table_snapshot(),
            &second_task.fd_table_snapshot(),
        )),
        _ => Err(SysError::EINVAL),
    }
}

pub fn sys_setuid(uid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    let old_ids = (caller.ruid(), caller.euid(), caller.suid());
    if uid < 0 {
        return Err(SysError::EINVAL);
    }
    log::warn!("task {} set its uid to {}", caller.tid(), uid);
    if caller.euid() == 0 || caller.has_capability(crate::task::cap::CapSet::Setuid) {
        caller.set_ruid(uid);
        caller.set_suid(uid);
    } else if uid != caller.ruid() && uid != caller.suid() {
        return Err(SysError::EPERM);
    }
    caller.set_euid(uid);
    caller.set_fsuid(uid);
    adjust_capabilities_after_uid_change(&caller, old_ids);
    Ok(0)
}

pub fn sys_setgid(gid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    if gid < 0 {
        return Err(SysError::EINVAL);
    }
    if caller.euid() == 0 || caller.has_capability(crate::task::cap::CapSet::Setgid) {
        caller.set_rgid(gid);
        caller.set_sgid(gid);
    } else if gid != caller.rgid() && gid != caller.sgid() {
        return Err(SysError::EPERM);
    }
    caller.set_egid(gid);
    caller.set_fsgid(gid);
    Ok(0)
}

pub fn sys_setresgid(rgid: i32, egid: i32, sgid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    if [rgid, egid, sgid].into_iter().any(|id| id < -1) {
        return Err(SysError::EINVAL);
    }
    let privileged = caller.euid() == 0 || caller.has_capability(crate::task::cap::CapSet::Setgid);
    if !privileged {
        let permitted = [caller.rgid(), caller.egid(), caller.sgid()];
        if [rgid, egid, sgid]
            .into_iter()
            .any(|id| id != -1 && !permitted.contains(&id))
        {
            return Err(SysError::EPERM);
        }
    }
    // -1 表示该项保持不变，逐项判定后再写入；用 (值, 写入器) 表把三项收敛成一遍循环。
    let writers: [(i32, fn(&Arc<TaskBlock>, i32)); 3] = [
        (rgid, |t, v| t.set_rgid(v)),
        (egid, |t, v| t.set_egid(v)),
        (sgid, |t, v| t.set_sgid(v)),
    ];
    writers
        .into_iter()
        .filter(|&(req, _)| req != -1)
        .for_each(|(req, apply)| apply(&caller, req));
    if egid != -1 {
        caller.set_fsgid(egid);
    }
    Ok(0)
}

pub fn sys_setregid(rgid: i32, egid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    let old_rgid = caller.rgid();
    let old_egid = caller.egid();
    let old_sgid = caller.sgid();

    if rgid < -1 || egid < -1 {
        return Err(SysError::EINVAL);
    }
    let privileged = old_egid == 0 || caller.has_capability(crate::task::cap::CapSet::Setgid);
    if !privileged
        && ((rgid != -1 && rgid != old_rgid && rgid != old_egid)
            || (egid != -1 && ![old_rgid, old_egid, old_sgid].contains(&egid)))
    {
        return Err(SysError::EPERM);
    }

    if rgid != -1 {
        caller.set_rgid(rgid);
    }
    if egid != -1 {
        caller.set_egid(egid);
        caller.set_fsgid(egid);
    }
    // 设了 rgid，或把 egid 改成了非旧 rgid 的值时，需要顺带更新 sgid
    let touch_sgid = rgid != -1 || matches!(egid, e if e != -1 && e != old_rgid);
    if touch_sgid {
        caller.set_sgid(if egid == -1 { old_egid } else { egid });
    }
    Ok(0)
}

pub fn sys_setresuid(ruid: i32, euid: i32, suid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    if [ruid, euid, suid].into_iter().any(|id| id < -1) {
        return Err(SysError::EINVAL);
    }
    let old_ids = (caller.ruid(), caller.euid(), caller.suid());
    let privileged = caller.euid() == 0 || caller.has_capability(crate::task::cap::CapSet::Setuid);
    if !privileged {
        let permitted = [old_ids.0, old_ids.1, old_ids.2];
        if [ruid, euid, suid]
            .into_iter()
            .any(|id| id != -1 && !permitted.contains(&id))
        {
            return Err(SysError::EPERM);
        }
    }
    // 同 setresgid：仅对 != -1 的项做更新，三元组同样表驱动
    let writers: [(i32, fn(&Arc<TaskBlock>, i32)); 3] = [
        (ruid, |t, v| t.set_ruid(v)),
        (euid, |t, v| t.set_euid(v)),
        (suid, |t, v| t.set_suid(v)),
    ];
    for (req, apply) in writers {
        if req != -1 {
            apply(&caller, req);
        }
    }
    if euid != -1 {
        caller.set_fsuid(euid);
    }
    adjust_capabilities_after_uid_change(&caller, old_ids);
    Ok(0)
}

pub fn sys_setreuid(ruid: i32, euid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    let old_ruid = caller.ruid();
    let old_euid = caller.euid();
    let old_suid = caller.suid();

    if ruid < -1 || euid < -1 {
        return Err(SysError::EINVAL);
    }
    let privileged = old_euid == 0 || caller.has_capability(crate::task::cap::CapSet::Setuid);
    if !privileged
        && ((ruid != -1 && ruid != old_ruid && ruid != old_euid)
            || (euid != -1 && ![old_ruid, old_euid, old_suid].contains(&euid)))
    {
        return Err(SysError::EPERM);
    }

    if ruid != -1 {
        caller.set_ruid(ruid);
    }
    if euid != -1 {
        caller.set_euid(euid);
        caller.set_fsuid(euid);
    }
    // 设了 ruid，或 euid 改到非旧 ruid 的值，则 sgid 等价物（suid）也要刷新
    if ruid != -1 || (euid != -1 && euid != old_ruid) {
        caller.set_suid(match euid {
            -1 => old_euid,
            e => e,
        });
    }
    adjust_capabilities_after_uid_change(&caller, (old_ruid, old_euid, old_suid));
    Ok(0)
}

/// Apply Linux's common credential/capability transitions. RyOS does not yet
/// expose securebits/PR_SET_KEEPCAPS, so leaving every root UID clears the
/// permitted/effective sets; dropping only euid clears effective, and
/// restoring euid 0 restores effective from permitted.
fn adjust_capabilities_after_uid_change(task: &Arc<TaskBlock>, old: (i32, i32, i32)) {
    let new = (task.ruid(), task.euid(), task.suid());
    let (mut effective, mut permitted, inheritable) = task.capability_sets();
    if [old.0, old.1, old.2].contains(&0) && ![new.0, new.1, new.2].contains(&0) {
        effective = 0;
        if !task.keep_capabilities() {
            permitted = 0;
        }
    } else if old.1 == 0 && new.1 != 0 {
        effective = 0;
    } else if old.1 != 0 && new.1 == 0 {
        effective = permitted;
    }
    task.set_capability_sets(effective, permitted, inheritable);
}

/// setfsuid/setfsgid deliberately return the previous value.  An unprivileged
/// caller may only select one of its real/effective/saved/filesystem IDs;
/// Linux reports failure by leaving the value unchanged rather than errno.
pub fn sys_setfsuid(uid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    let old = caller.fsuid();
    let allowed = caller.euid() == 0
        || caller.has_capability(crate::task::cap::CapSet::Setuid)
        || [caller.ruid(), caller.euid(), caller.suid(), old].contains(&uid);
    if uid >= 0 && allowed {
        caller.set_fsuid(uid);
    }
    Ok(old as isize)
}

pub fn sys_setfsgid(gid: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    let old = caller.fsgid();
    let allowed = caller.euid() == 0
        || caller.has_capability(crate::task::cap::CapSet::Setgid)
        || [caller.rgid(), caller.egid(), caller.sgid(), old].contains(&gid);
    if gid >= 0 && allowed {
        caller.set_fsgid(gid);
    }
    Ok(old as isize)
}

pub fn sys_getresuid(ruid_ptr: usize, euid_ptr: usize, suid_ptr: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    // 三个指针逐个探测可写后写回对应 uid；任一探测失败即 EFAULT。
    // 每个 write_val 单独取一次地址空间锁，与逐项独立写回的时序一致；
    // 这里把 (ptr, val) 三元组排成数组按序逐个 write_val，? 在首个失败处短路，
    // 锁的获取次数/顺序与 EFAULT 优先级与原先三条独立语句逐字一致。
    for (ptr, val) in [
        (ruid_ptr, caller.ruid()),
        (euid_ptr, caller.euid()),
        (suid_ptr, caller.suid()),
    ] {
        write_val(ptr, val)?;
    }
    Ok(0)
}

pub fn sys_getresgid(rgid_ptr: usize, egid_ptr: usize, sgid_ptr: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    // 与 getresuid 对称：rgid/egid/sgid 三段逐个探测+写回，单写各自取锁。
    // 同样表驱动按序 write_val，? 首错短路；锁次数/顺序/EFAULT 优先级保持不变。
    let pairs = [
        (rgid_ptr, caller.rgid()),
        (egid_ptr, caller.egid()),
        (sgid_ptr, caller.sgid()),
    ];
    pairs
        .into_iter()
        .try_for_each(|(ptr, val)| write_val(ptr, val))?;
    Ok(0)
}

/// 让当前进程以指定退出码结束
pub fn sys_exit(exit_code: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    info!(
        "[sys_exit] task {} exited with exit code {}",
        caller.tid(),
        exit_code
    );
    // wait(2) 约定：低 8 位携带退出码，左移 8 位放进状态字
    let raw_status = (exit_code as usize & 0xFF) << 8;
    #[cfg(feature = "cagentdiag")]
    crate::diag::cagent::tracked_exit_source(caller.tid(), "exit", raw_status);
    caller.do_exit(raw_status);
    Ok(0)
}

/// 系统调用：set_tid_address
/// 该调用始终成功，并总是返回调用线程自身的 tid。
pub fn sys_set_tid_address(tid_ptr: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    info!("set task {} tid address: {tid_ptr:#x}", caller.tid());
    caller.tid_address().clear_child_tid = Some(tid_ptr);
    Ok(caller.namespace_tid() as isize)
}

/// fork 出一个新进程
pub fn sys_fork() -> isize {
    let parent = current_task().unwrap().clone();
    if parent
        .vfork_done
        .as_ref()
        .is_some_and(|completion| !completion.is_done())
    {
        return -SysError::EINVAL.code();
    }
    // A deadline entity owns admitted CBS bandwidth.  Cloning it without
    // reset-on-fork would duplicate that reservation without a new admission
    // test, so Linux rejects the operation with EAGAIN.
    if parent.sched_policy() == 6 && !parent.sched_reset_on_fork() {
        return -SysError::EAGAIN.code();
    }
    // [5.4] fork 可因 cgroup PID 上限失败 → 返 -EAGAIN。
    let child = match parent.fork(CloneFlags { bits: 0 }) {
        Ok(c) => c,
        Err(e) => return -e.code(),
    };
    let child_pid = parent
        .pid_namespace()
        .visible_id(child.pid())
        .expect("new child missing from parent PID namespace");
    #[cfg(feature = "cagentdiag")]
    crate::diag::cagent::tracked_fork(parent.tid(), child.tid(), 0);
    // 子任务切换回去后会立刻返回，所以这里要先调整它的 trap 上下文
    // 此前已推进过 pc，无需再跳到下一条指令；子进程从 fork 返回值应为 0
    child.get_trap_cx().set_arg_nth(0, 0);
    ptrace_fork_event(&parent, &child, CloneFlags { bits: 0 });
    // 把新任务投入调度器
    spawn_user_task(child);
    child_pid as isize
}

/// clone3 公用路径：父子双方都已 fork 完毕后，依据标志位完成栈替换、tid 写回与 TLS 设置。
/// riscv64 / loongarch64 仅在 sys_clone 形参顺序上有别，这里统一承接 tls 与 child_tid。
fn clone_finalize(
    parent: &Arc<TaskBlock>,
    child: &Arc<TaskBlock>,
    clone_flags: CloneFlags,
    stack: VirtAddr,
    parent_tid: VirtAddr,
    tls: VirtAddr,
    child_tid: VirtAddr,
    exit_signal: usize,
) -> Result<isize, SysError> {
    child.get_trap_cx().set_ret_nth(0, 0);
    let child_tid_val = child.tid();
    let parent_visible_tid = parent
        .pid_namespace()
        .visible_id(child_tid_val)
        .expect("new child missing from parent PID namespace");
    child.set_exit_signal(if child.is_leader() { exit_signal } else { 0 });
    parent.get_trap_cx().set_ret_nth(0, parent_visible_tid);
    // 如果指定了栈，替换子任务的栈指针
    if stack.0 != 0 {
        *child.get_trap_cx().sp() = stack.0;
        // An explicit clone stack does not contain the parent's active signal
        // frames.  Keeping that chain would make a later trampoline restore
        // a context from the unrelated parent stack.
        child.set_sig_ucontext_ptr(0);
    }

    // 把子 tid 写到 vaddr 处的辅助闭包：探测失败按指定 errno 返回
    let put_u32 = |owner: &Arc<TaskBlock>,
                   vaddr: usize,
                   value: u32,
                   fault: SysError|
     -> Result<(), SysError> {
        UserMutPtr::new(vaddr as *mut u32)
            .ensure_write(&mut owner.get_vm_space().lock())
            .ok_or(fault)?
            .write(value);
        Ok(())
    };

    // CLONE_PIDFD is committed before the child becomes runnable.  Any later
    // user-copy failure removes the descriptor and lets the caller roll back
    // the still-unstarted child.
    let installed_pidfd = if clone_flags.contains(CloneFlags::PIDFD) {
        let fd = crate::syscall::fd::install_pidfd_for_task(child, 0)?;
        if let Err(error) = put_u32(parent, parent_tid.0, fd as u32, SysError::EFAULT) {
            crate::syscall::fd::rollback_installed_pidfd(fd);
            return Err(error);
        }
        Some(fd)
    } else {
        None
    };

    let rollback_pidfd = || {
        if let Some(fd) = installed_pidfd {
            crate::syscall::fd::rollback_installed_pidfd(fd);
        }
    };

    // 处理父侧与子侧的 tid 写回
    if clone_flags.contains(CloneFlags::PARENT_SETTID) {
        if let Err(error) = put_u32(
            parent,
            parent_tid.0,
            parent_visible_tid as u32,
            SysError::EFAULT,
        ) {
            rollback_pidfd();
            return Err(error);
        }
    }
    if clone_flags.contains(CloneFlags::CHILD_SETTID) {
        // Publish from the child context immediately before its first return
        // to userspace.  A bad child pointer cannot roll back an already
        // visible child from the parent side.
        child.tid_address().set_child_tid = Some(child_tid.0);
    }
    if clone_flags.contains(CloneFlags::CHILD_CLEARTID) {
        child.tid_address().clear_child_tid = Some(child_tid.0);
    }
    // 其余标志位待补充
    let ftls = if clone_flags.contains(CloneFlags::SETTLS) {
        *child.get_trap_cx().tp() = tls.0;
        tls.0
    } else {
        0
    };
    // ★[彻底广撒网·TLS假设直击] 记新线程(tid,tls):与 [USERFAULT] 的 tp dump 对照——若某线程崩于
    //   0x8/0x10 且其 tp≠这里的 tls(或为0),即坐实"LA弱内存序下 tp 写未在 child 恢复上下文前对其核可见"。
    #[cfg(feature = "diag")]
    crate::diag::record(
        crate::diag::EvKind::ThreadNew,
        child_tid_val as u64,
        ftls as u64,
    );
    #[cfg(feature = "cagentdiag")]
    crate::diag::cagent::tracked_fork(parent.tid(), child_tid_val, clone_flags.bits as usize);
    ptrace_fork_event(parent, child, clone_flags);
    spawn_user_task(child.clone());
    // ★[深撒·clone3卡死定位] 记【父线程】clone 完成(a=父tid,b=创建的子tid)。log20 tid322/387 卡 Running
    //   sys435:若时间线上有本父的 ThreadNew 却【无】此 clone_ret → 卡在 spawn_user_task/返回路径(内核);
    //   若有此 clone_ret → clone3 已返回、卡在用户态自旋(upc 不变=从没被抢占,pending_exit 够不着)。
    #[cfg(feature = "diag")]
    crate::diag::record(
        crate::diag::EvKind::CloneRet,
        parent.tid() as u64,
        child_tid_val as u64,
    );
    Ok(parent_visible_tid as isize)
}

/// 撤销已经构造并登记、但尚未成功投入调度器的 clone 子任务。
///
/// 不能走 do_exit：用户还没有观察到一个可运行的子任务，因而不应产生 SIGCHLD、
/// zombie 或 robust-list 副作用。各全局表逐把锁摘除，最后由 Arc/TaskBlock RAII
/// 归还 PID、cgroup 记账和 TID。
fn rollback_unstarted_clone(
    caller: &Arc<TaskBlock>,
    child: &Arc<TaskBlock>,
    clone_flags: CloneFlags,
) {
    if !clone_flags.contains(CloneFlags::THREAD) {
        if let Some(actual_parent) = child.parent().and_then(|parent| parent.upgrade()) {
            actual_parent.remove_child(child.tid());
        } else {
            caller.remove_child(child.tid());
        }
        PROCESS_GROUP_MANAGER.remove(child);
        crate::syscall::misc::prctl_process_exit(child.pid());
        crate::syscall::mm::pkey_process_exit(child.pid());
    }
    child.thread_group.lock().remove(child);
    TASK_MANAGER.remove_task(child.tid());
}

fn validate_clone_namespaces(flags: CloneFlags) -> Result<(), SysError> {
    #[cfg(not(feature = "smp"))]
    if flags.contains(CloneFlags::NEWCGROUP) {
        return Err(SysError::EOPNOTSUPP);
    }
    if flags.contains(CloneFlags::NEWNS) && flags.contains(CloneFlags::FS)
        || flags.contains(CloneFlags::NEWIPC) && flags.contains(CloneFlags::SYSVSEM)
        || flags.intersects(
            CloneFlags::NEWNS
                | CloneFlags::NEWUTS
                | CloneFlags::NEWIPC
                | CloneFlags::NEWUSER
                | CloneFlags::NEWPID
                | CloneFlags::NEWNET
                | CloneFlags::NEWCGROUP,
        ) && flags.contains(CloneFlags::THREAD)
        || flags.contains(CloneFlags::NEWUSER) && flags.contains(CloneFlags::FS)
        || flags.contains(CloneFlags::NEWPID) && flags.contains(CloneFlags::PARENT)
    {
        return Err(SysError::EINVAL);
    }
    Ok(())
}

fn decode_clone_flags(flags: u64) -> Result<(CloneFlags, usize), SysError> {
    const CSIGNAL: u64 = 0xff;
    let exit_signal = (flags & CSIGNAL) as usize;
    if exit_signal > crate::signal::SIGRTMAX {
        return Err(SysError::EINVAL);
    }
    let clone_flags = CloneFlags::from_bits(flags & !CSIGNAL).ok_or(SysError::EINVAL)?;
    if clone_flags.contains(CloneFlags::THREAD) && exit_signal != 0
        || clone_flags.contains(CloneFlags::PIDFD)
            && clone_flags
                .intersects(CloneFlags::THREAD | CloneFlags::PARENT_SETTID | CloneFlags::DETACHED)
    {
        return Err(SysError::EINVAL);
    }
    validate_clone_namespaces(clone_flags)?;
    Ok((clone_flags, exit_signal))
}

fn check_clone_namespace_privilege(task: &TaskBlock, flags: CloneFlags) -> Result<(), SysError> {
    let privileged = CloneFlags::NEWNS
        | CloneFlags::NEWUTS
        | CloneFlags::NEWIPC
        | CloneFlags::NEWPID
        | CloneFlags::NEWNET
        | CloneFlags::NEWCGROUP;
    if task.euid() != 0 && flags.intersects(privileged) && !flags.contains(CloneFlags::NEWUSER) {
        return Err(SysError::EPERM);
    }
    Ok(())
}

/// 依据 clone 标志位创建新的进程/线程
#[cfg(target_arch = "riscv64")]
pub async fn sys_clone(
    flags: u64,
    stack: VirtAddr,
    parent_tid: VirtAddr,
    tls: VirtAddr,
    child_tid: VirtAddr,
) -> SysResult {
    #[cfg(feature = "diag")]
    crate::diag::wide::N_CLONE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let (clone_flags, exit_signal) = decode_clone_flags(flags)?;
    let parent = current_task().unwrap().clone();
    check_clone_namespace_privilege(&parent, clone_flags)?;
    if parent
        .vfork_done
        .as_ref()
        .is_some_and(|completion| !completion.is_done())
    {
        return Err(SysError::EINVAL);
    }
    if parent.sched_policy() == 6 && !parent.sched_reset_on_fork() {
        return Err(SysError::EAGAIN);
    }
    #[cfg(feature = "smp")]
    let clone_ticket = if clone_flags.contains(CloneFlags::THREAD) {
        Some(parent.enter_thread_clone()?)
    } else {
        None
    };
    let child = parent.fork(clone_flags)?; // [5.4] cgroup PID 上限超限返 EAGAIN
                                           // riscv64 上 CHILD_SETTID 写回失败按 EINVAL 上报
    let ret = match clone_finalize(
        &parent,
        &child,
        clone_flags,
        stack,
        parent_tid,
        tls,
        child_tid,
        exit_signal,
    ) {
        Ok(ret) => ret,
        Err(error) => {
            rollback_unstarted_clone(&parent, &child, clone_flags);
            return Err(error);
        }
    };
    #[cfg(feature = "smp")]
    drop(clone_ticket);
    finish_vfork(&child, clone_flags).await;
    if clone_flags.contains(CloneFlags::VFORK) {
        ptrace_vfork_done_event(&parent, child.tid());
    }
    Ok(ret)
}

/// 依据 clone 标志位创建新的进程/线程
#[cfg(target_arch = "loongarch64")]
pub async fn sys_clone(
    flags: u64,
    stack: VirtAddr,
    parent_tid: VirtAddr,
    child_tid: VirtAddr,
    tls: VirtAddr,
) -> SysResult {
    #[cfg(feature = "diag")]
    crate::diag::wide::N_CLONE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let (clone_flags, exit_signal) = decode_clone_flags(flags)?;
    let parent = current_task().unwrap().clone();
    check_clone_namespace_privilege(&parent, clone_flags)?;
    if parent
        .vfork_done
        .as_ref()
        .is_some_and(|completion| !completion.is_done())
    {
        return Err(SysError::EINVAL);
    }
    if parent.sched_policy() == 6 && !parent.sched_reset_on_fork() {
        return Err(SysError::EAGAIN);
    }
    #[cfg(feature = "smp")]
    let clone_ticket = if clone_flags.contains(CloneFlags::THREAD) {
        Some(parent.enter_thread_clone()?)
    } else {
        None
    };
    let child = parent.fork(clone_flags)?; // [5.4] cgroup PID 上限超限返 EAGAIN
                                           // loongarch64 上 CHILD_SETTID 写回失败按 EFAULT 上报
    let ret = match clone_finalize(
        &parent,
        &child,
        clone_flags,
        stack,
        parent_tid,
        tls,
        child_tid,
        exit_signal,
    ) {
        Ok(ret) => ret,
        Err(error) => {
            rollback_unstarted_clone(&parent, &child, clone_flags);
            return Err(error);
        }
    };
    #[cfg(feature = "smp")]
    drop(clone_ticket);
    // LA Phase2 plugin A/B showed that one child-first opportunity cuts IPI
    // traffic by 73% and TLB-sync work by 68% for the compiler workload.  The
    // opportunity is useful only when another online CPU can run the child.
    // On a true single-core build, yielding after every fork lets a newly born
    // CPU-bound child run before the parent finishes constructing the rest of
    // a process batch.  Besides destroying fork-batch throughput, that made
    // hackbench receive SIGINT while its next 40-worker group was only partly
    // constructed, leaving workers outside its committed cleanup count.
    //
    // Compile this scheduling policy only into SMP kernels and retain a
    // runtime online-CPU guard for an SMP-capable image booted with `-smp 1`.
    // CLONE_VM threads remain untouched and vfork keeps its stronger
    // wait-until-exec/exit contract.
    #[cfg(feature = "smp")]
    if crate::mm::nr_cpus() > 1
        && !clone_flags.intersects(CloneFlags::VM | CloneFlags::THREAD | CloneFlags::VFORK)
    {
        crate::utils::async_utils::yield_now().await;
    }
    finish_vfork(&child, clone_flags).await;
    if clone_flags.contains(CloneFlags::VFORK) {
        ptrace_vfork_done_event(&parent, child.tid());
    }
    Ok(ret)
}

/// ★[真vfork] vfork(CLONE_VFORK)语义:父进程在此【挂起】,直到子进程 execve(换到全新地址
///   空间)或 exit 时唤醒。这是"子共享父地址空间(零拷贝)"能安全成立的前提——父挂起期间
///   只有子在共享空间/栈上运行,不并发。非 vfork(含普通 fork/线程 clone)立即返回、零开销。
async fn finish_vfork(child: &Arc<TaskBlock>, flags: CloneFlags) {
    if flags.contains(CloneFlags::VFORK) {
        // 字段构造后不可变；clone 出独立 Arc 再跨 await。
        if let Some(vfd) = child.vfork_done.as_ref().cloned() {
            vfd.wait().await;
        }
    }
}

const MAX_ARG_STRLEN: usize = PAGE_SIZE * 32;

#[derive(Default)]
struct ExecArgBudget {
    string_bytes: usize,
    argc: usize,
    envc: usize,
}

impl ExecArgBudget {
    fn commit_if_within_limit(
        &mut self,
        string_bytes: usize,
        argc: usize,
        envc: usize,
    ) -> Result<(), SysError> {
        let pointer_count = argc.max(1).checked_add(envc).ok_or(SysError::E2BIG)?;
        let pointer_bytes = pointer_count
            .checked_mul(core::mem::size_of::<usize>())
            .ok_or(SysError::E2BIG)?;
        let total = string_bytes
            .checked_add(pointer_bytes)
            .ok_or(SysError::E2BIG)?;
        if total > Constant::USER_STACK_SIZE / 4 {
            return Err(SysError::E2BIG);
        }
        self.string_bytes = string_bytes;
        self.argc = argc;
        self.envc = envc;
        Ok(())
    }

    fn charge_filename(&mut self, bytes_including_nul: usize) -> Result<(), SysError> {
        let string_bytes = self
            .string_bytes
            .checked_add(bytes_including_nul)
            .ok_or(SysError::E2BIG)?;
        self.commit_if_within_limit(string_bytes, self.argc, self.envc)
    }

    fn charge(&mut self, bytes_including_nul: usize, is_argv: bool) -> Result<(), SysError> {
        let string_bytes = self
            .string_bytes
            .checked_add(bytes_including_nul)
            .ok_or(SysError::E2BIG)?;
        let argc = self
            .argc
            .checked_add(is_argv as usize)
            .ok_or(SysError::E2BIG)?;
        let envc = self
            .envc
            .checked_add((!is_argv) as usize)
            .ok_or(SysError::E2BIG)?;
        self.commit_if_within_limit(string_bytes, argc, envc)
    }

    fn replace_argv0(
        &mut self,
        old_bytes_including_nul: usize,
        new_bytes_including_nul: usize,
    ) -> Result<(), SysError> {
        let string_bytes = self
            .string_bytes
            .checked_sub(old_bytes_including_nul)
            .and_then(|bytes| bytes.checked_add(new_bytes_including_nul))
            .ok_or(SysError::E2BIG)?;
        self.commit_if_within_limit(string_bytes, self.argc, self.envc)
    }
}

fn try_owned_bytes(bytes: &[u8]) -> Result<Vec<u8>, SysError> {
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(|_| SysError::ENOMEM)?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

/// exec 参数收集的短读侧标量拷贝。映射在解引用期间由
/// vm_space 读锁稳定，真缺页由统一快路升级写锁后重验。
fn exec_read_user<T: Copy>(vm: &UserVmSpace, ptr: *const T) -> Result<T, SysError> {
    let addr = ptr as usize;
    if addr % core::mem::align_of::<T>() != 0 {
        return Err(SysError::EFAULT);
    }
    crate::mm::UserAddrSpace::with_readable_user_range(
        vm,
        VirtAddr(addr),
        core::mem::size_of::<T>(),
        |kernel_src| unsafe { (kernel_src as *const T).read() },
    )
    .map_err(|_| SysError::EFAULT)
}

/// 只扫描长度，不在 vm_space 锁内分配。每页的字节解引用
/// 都由短读锁覆盖，页边界之间立即释放，避免大字符串
/// 长时间关中断。
fn exec_cstr_len(
    vm: &UserVmSpace,
    start: *const u8,
    max_len_including_nul: usize,
) -> Result<usize, SysError> {
    let mut cursor = start as usize;
    let mut length = 0usize;
    loop {
        let page_left = Constant::PAGE_SIZE - (cursor & (Constant::PAGE_SIZE - 1));
        let remaining = max_len_including_nul
            .checked_sub(length)
            .filter(|&left| left != 0)
            .ok_or(SysError::E2BIG)?;
        let scan_len = page_left.min(remaining);
        let nul = crate::mm::UserAddrSpace::with_readable_user_range(
            vm,
            VirtAddr(cursor),
            scan_len,
            |kernel_src| unsafe {
                core::slice::from_raw_parts(kernel_src, scan_len)
                    .iter()
                    .position(|&byte| byte == 0)
            },
        )
        .map_err(|_| SysError::EFAULT)?;
        if let Some(in_page) = nul {
            return length.checked_add(in_page).ok_or(SysError::E2BIG);
        }
        length = length.checked_add(scan_len).ok_or(SysError::E2BIG)?;
        if length >= max_len_including_nul {
            return Err(SysError::E2BIG);
        }
        cursor = cursor.checked_add(scan_len).ok_or(SysError::EFAULT)?;
    }
}

/// 目标 Vec 已在锁外完成容量分配和清零；锁内只执行
/// 不可失败的按页 memcpy，不触碰全局内核堆。
fn exec_copy_user_bytes(
    vm: &UserVmSpace,
    start: *const u8,
    output: &mut [u8],
) -> Result<(), SysError> {
    let mut copied = 0usize;
    while copied < output.len() {
        let src = (start as usize)
            .checked_add(copied)
            .ok_or(SysError::EFAULT)?;
        let page_left = Constant::PAGE_SIZE - (src & (Constant::PAGE_SIZE - 1));
        let take = page_left.min(output.len() - copied);
        crate::mm::UserAddrSpace::with_readable_user_range(
            vm,
            VirtAddr(src),
            take,
            |kernel_src| unsafe {
                core::ptr::copy_nonoverlapping(kernel_src, output.as_mut_ptr().add(copied), take);
            },
        )
        .map_err(|_| SysError::EFAULT)?;
        copied += take;
    }
    Ok(())
}

/// 从用户态以 NULL 结尾的字节串指针数组依次复制 argv/envp。参数不是 UTF-8
/// 文本；逐项上限及共享 ARG_MAX 预算都在任何不可回退的大分配之前检查。
fn collect_exec_args(
    caller: &Arc<TaskBlock>,
    mut cursor: UserMutPtr<UserMutPtr<u8>>,
    budget: &mut ExecArgBudget,
    is_argv: bool,
) -> Result<Vec<Vec<u8>>, SysError> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let vm_space = caller.get_vm_space();
    // 整个 argv/envp 收集只做一次 SUM 0→1/1→0；vm_space 读锁
    // 仍严格按标量/页释放，不跨越任何分配。
    let _sum_guard = SumGuard::new();
    loop {
        if cursor.is_null() {
            break;
        }
        let user_string =
            exec_read_user(vm_space.as_arc(), unsafe { cursor.to_raw_ptr_unchecked() })?;
        if user_string.is_null() {
            break;
        }
        let user_string_ptr = unsafe { user_string.to_raw_ptr_unchecked() };
        let len = exec_cstr_len(vm_space.as_arc(), user_string_ptr, MAX_ARG_STRLEN)?;
        budget.charge(len.checked_add(1).ok_or(SysError::E2BIG)?, is_argv)?;
        out.try_reserve(1).map_err(|_| SysError::ENOMEM)?;
        let mut owned = Vec::new();
        owned.try_reserve_exact(len).map_err(|_| SysError::ENOMEM)?;
        owned.resize(len, 0);
        exec_copy_user_bytes(vm_space.as_arc(), user_string_ptr, &mut owned)?;
        out.push(owned);
        // User addresses are not Rust allocations, so raw-pointer `add(1)`
        // would impose an in-bounds allocation precondition that the kernel
        // cannot prove for hostile argv/envp.  Advance as checked integer
        // address arithmetic; the next locked range probe remains the
        // authority for whether that user pointer slot is mapped/readable.
        let next = (unsafe { cursor.to_raw_ptr_unchecked() } as usize)
            .checked_add(core::mem::size_of::<UserMutPtr<u8>>())
            .ok_or(SysError::EFAULT)?;
        cursor = UserMutPtr::new(next as *const UserMutPtr<u8>);
    }
    Ok(out)
}

fn rewrite_script_argv(
    argv: &mut Vec<Vec<u8>>,
    budget: &mut ExecArgBudget,
    interpreter_argv0: &[u8],
    optional_arg: Option<&[u8]>,
    script_path: &[u8],
) -> Result<(), SysError> {
    let old_argv0_len = argv.first().map_or(1, |arg| arg.len() + 1);
    let interpreter = try_owned_bytes(interpreter_argv0)?;
    let optional = optional_arg.map(try_owned_bytes).transpose()?;
    let script = try_owned_bytes(script_path)?;
    budget.replace_argv0(old_argv0_len, script_path.len() + 1)?;
    budget.charge(interpreter_argv0.len() + 1, true)?;
    if let Some(arg) = optional_arg {
        budget.charge(arg.len() + 1, true)?;
    }
    argv.try_reserve(1 + optional.is_some() as usize)
        .map_err(|_| SysError::ENOMEM)?;
    argv[0] = script;
    argv.insert(0, interpreter);
    if let Some(arg) = optional {
        argv.insert(1, arg);
    }
    Ok(())
}

const SHEBANG_PREFIX_LIMIT: usize = 256;

struct ShebangCommand {
    interpreter: String,
    optional_arg: Option<Vec<u8>>,
}

/// 解析 Linux 脚本入口：`#!interpreter [optional-arg]`。可选参数保持为一个整体，
/// 例如 `#!/usr/bin/env bash` 必须得到 `/usr/bin/env`, `bash`，不能退化为 BusyBox sh。
fn parse_shebang(reader: &ExecFileReader) -> Result<Option<ShebangCommand>, SysError> {
    if reader.len() < 2 {
        return Ok(None);
    }
    let prefix_len = reader.len().min(SHEBANG_PREFIX_LIMIT);
    let prefix = reader.read(0, prefix_len);
    if !prefix.starts_with(b"#!") {
        return Ok(None);
    }

    let terminator = prefix.iter().position(|byte| matches!(*byte, b'\n' | 0));
    if terminator.is_none() && reader.len() > prefix_len {
        return Err(SysError::ENOEXEC);
    }
    let mut body = &prefix[2..terminator.unwrap_or(prefix.len())];
    while matches!(body.first(), Some(b' ' | b'\t')) {
        body = &body[1..];
    }
    while matches!(body.last(), Some(b' ' | b'\t' | b'\r')) {
        body = &body[..body.len() - 1];
    }
    if body.is_empty() {
        return Err(SysError::ENOEXEC);
    }

    let interpreter_end = body
        .iter()
        .position(|byte| matches!(*byte, b' ' | b'\t'))
        .unwrap_or(body.len());
    let interpreter_bytes = &body[..interpreter_end];
    if interpreter_bytes.is_empty() || interpreter_bytes[0] != b'/' {
        return Err(SysError::ENOEXEC);
    }
    let interpreter = core::str::from_utf8(interpreter_bytes)
        .map_err(|_| SysError::ENOEXEC)?
        .to_string();

    let mut rest = &body[interpreter_end..];
    while matches!(rest.first(), Some(b' ' | b'\t')) {
        rest = &rest[1..];
    }
    let optional_arg = if rest.is_empty() {
        None
    } else {
        Some(try_owned_bytes(rest)?)
    };
    Ok(Some(ShebangCommand {
        interpreter,
        optional_arg,
    }))
}

/// execve() executes the program referred to by pathname.  This
/// causes the program that is currently being run by the calling
/// process to be replaced with a new program, with newly initialized
/// stack, heap, and (initialized and uninitialized) data segments.
/// more details, see: https://man7.org/linux/man-pages/man2/execve.2.html
/// ★[决赛·官方盘] 解析可用的 busybox 路径。官方 Debian 环境盘的 busybox 在 /glibc、/musl 下；本地
///   make test 盘在 /riscv/musl、/loongarch/musl 下。原硬编码 /riscv/musl/busybox 在官方盘缺失，会让
///   脚本(.sh / shebang)经 execve 前插 busybox 时 ENOENT。按存在性依次探测，全无则回退到本架构默认路径。
fn resolve_busybox_path() -> String {
    #[cfg(target_arch = "riscv64")]
    const CANDS: &[&str] = &["/glibc/busybox", "/musl/busybox", "/riscv/musl/busybox"];
    #[cfg(target_arch = "loongarch64")]
    const CANDS: &[&str] = &["/glibc/busybox", "/musl/busybox", "/loongarch/musl/busybox"];
    for p in CANDS {
        if matches!(global_find_dentry(p), Ok(d) if d.state() != DentryState::NEGATIVE) {
            return p.to_string();
        }
    }
    CANDS[CANDS.len() - 1].to_string()
}

#[cfg(feature = "cagentdiag")]
#[inline]
fn is_nested_qemu_loader(path: &str) -> bool {
    path.starts_with("/opt/qemu-")
        && path
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("ld-linux-") && name.ends_with(".so.1"))
}

/// 记录一次 exec 的 ELF 形状：程序头总数进 `ExecSegments`，其中真正会落成
/// 映射的 PT_LOAD 段数进 `ExecMmaps`。
///
/// 动机：rustc/cargo 一轮派生数千进程，每个进程的装载成本 = 段数 × (建映射 +
/// TLB)。若某类二进制的段数意外地多，这份放大就藏在 exec 里。exec 本身罕见
/// （每进程一次），故**全量**记录、不降采样。
///
/// 换算口径：`[PX] misc` 打的是 16 秒窗口内的累计和；除以同窗口 exec 次数即
/// 得每次 exec 的平均段数。exec 次数见 `[PX] syscall-top` 的 `nr221`，那是 1/8
/// 抽样值，需乘 8 还原。三条 exec 路径（shebang 解释器 / busybox 兜底 / 直接
/// ELF）都挂了探针，故 shebang 脚本会各记一次解释器的形状，符合实际装载动作。
#[cfg(feature = "perfdiag")]
fn record_exec_shape<T: xmas_elf::reader::Reader + ?Sized>(elf: &xmas_elf::ElfFile<'_, T>) {
    let mut segments = 0usize;
    let mut loads = 0usize;
    for phdr in elf.program_iter() {
        segments += 1;
        if matches!(phdr.get_type(), Ok(xmas_elf::program::Type::Load)) {
            loads += 1;
        }
    }
    crate::diag::perf::add_counter(crate::diag::perf::Counter::ExecSegments, segments);
    crate::diag::perf::add_counter(crate::diag::perf::Counter::ExecMmaps, loads);
}

async fn execve_common(
    dirfd: isize,
    pathname: usize,
    argv: usize,
    envp: usize,
    at_flags: AtFlags,
) -> SysResult {
    let caller = current_task().unwrap().clone();
    // Copy the executable pathname through page-at-a-time physical aliases.
    // LoongArch may retain a paired-TLB negative/stale entry after software
    // has made the leaf readable; dereferencing the raw user VA while holding
    // the mm write lock then recursively faults and self-deadlocks in the
    // kernel fault handler.  The shared helper is already used by openat and
    // has passed RV regression; it preserves RV semantics while avoiding the
    // LA-only hardware-TLB dependency.
    let caller_vm = caller.get_vm_space();
    let mut prog_path = user_path_to_string_with_lock(
        UserMutPtr::new(pathname as *const u8),
        &caller_vm,
    )?;
    #[cfg(feature = "cagentdiag")]
    let nested_loader_probe = is_nested_qemu_loader(&prog_path);
    #[cfg(feature = "cagentdiag")]
    {
        let image = prog_path.rsplit('/').next().unwrap_or("");
        if image == "agent_lite" {
            crate::diag::cagent::agent_exec_started();
        }
        let parent = caller
            .parent()
            .and_then(|weak| weak.upgrade())
            .map_or(0, |task| task.tid());
        crate::diag::cagent::tracked_exec(caller.tid(), parent, &prog_path);
    }

    #[cfg(feature = "diag")]
    crate::diag::wide::N_EXECVE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

    // ★[LTP execve03] ENAMETOOLONG：任一路径分量超过 NAME_MAX(255) 即失败，须先于 at_helper 解析，
    //   否则 260 字符的单分量会被建成 NEGATIVE dentry 而误返 ENOENT。合法路径分量 <=255，零回归。
    if prog_path.split('/').any(|comp| comp.len() > 255) {
        return Err(SysError::ENAMETOOLONG);
    }

    // argv/envp 共用 4 MiB ARG_MAX 预算，且逐字符串最多 32 页（均含 NUL）。
    let mut arg_budget = ExecArgBudget::default();
    arg_budget.charge_filename(prog_path.len().checked_add(1).ok_or(SysError::E2BIG)?)?;
    let mut arg_list = collect_exec_args(
        &caller,
        UserMutPtr::new(argv as *const UserMutPtr<u8>),
        &mut arg_budget,
        true,
    )?;
    let env_list = collect_exec_args(
        &caller,
        UserMutPtr::new(envp as *const UserMutPtr<u8>),
        &mut arg_budget,
        false,
    )?;
    // Linux 对 argv==NULL/argv[0]==NULL 注入一个空 argv[0]，避免向新程序发布 argc=0。
    if arg_list.is_empty() {
        arg_budget.charge(1, true)?;
        arg_list.try_reserve(1).map_err(|_| SysError::ENOMEM)?;
        arg_list.push(Vec::new());
    }
    #[cfg(feature = "lifecycle_diag")]
    if prog_path.rsplit('/').next() == Some("perf") {
        for (index, arg) in arg_list.iter().take(24).enumerate() {
            crate::println!(
                "[LCD perf-argv] tid={} index={} value={}",
                caller.tid(),
                index,
                core::str::from_utf8(arg).unwrap_or("<nonutf8>"),
            );
        }
    }
    #[cfg(feature = "cagentdiag")]
    {
        let arg_text = |index: usize| {
            arg_list
                .get(index)
                .and_then(|arg| core::str::from_utf8(arg).ok())
                .unwrap_or("<missing-or-nonutf8>")
        };
        crate::diag::cagent::tracked_exec_args(
            caller.tid(),
            &prog_path,
            arg_list.len(),
            arg_text(0),
            arg_text(1),
            arg_text(2),
        );
    }

    let caller = current_task().unwrap().clone();
    // pathname has already been copied and validated above.  Re-entering
    // at_helper here used to copy the same user string a second time while
    // taking the whole address-space lock, which serialised concurrent execs
    // from cargo/rustc for no semantic benefit.
    let target_dentry =
        at_helper1(caller.clone(), dirfd, &prog_path, at_flags).map_err(|error| {
            #[cfg(feature = "cagentdiag")]
            if nested_loader_probe {
                crate::println!(
                    "[CDIAG loader-exec] path={} stage=resolve error={:?}",
                    prog_path,
                    error,
                );
            }
            error
        })?;
    if prog_path.is_empty() {
        prog_path = target_dentry.path();
    }
    // 打开目标文件
    log::info!(
        "[sys_execve]: try to open file at path {}",
        target_dentry.path()
    );
    // 解析到 NEGATIVE dentry 直接当作不存在
    if target_dentry.state() == DentryState::NEGATIVE {
        #[cfg(feature = "cagentdiag")]
        if nested_loader_probe {
            crate::println!(
                "[CDIAG loader-exec] path={} stage=dentry error=ENOENT",
                prog_path,
            );
        }
        return Err(SysError::ENOENT);
    }
    crate::syscall::landlock::check_path(
        &caller,
        &target_dentry,
        crate::syscall::landlock::ACCESS_FS_EXECUTE,
    )?;
    let caller = current_task().unwrap().clone();
    let exe_file = target_dentry
        .clone()
        .open(OpenFlags::empty())
        .ok_or(SysError::EACCES)?;
    // A malformed ELF layout is an executable-format failure, not a bad
    // syscall argument.  ExecFileReader validates bounded metadata before
    // xmas-elf sees it, so preserve execve(2)'s ENOEXEC contract here.
    let elf_reader = ExecFileReader::new(exe_file.clone()).map_err(|_| {
        #[cfg(feature = "cagentdiag")]
        if nested_loader_probe {
            crate::println!(
                "[CDIAG loader-exec] path={} stage=reader error=ENOEXEC",
                prog_path,
            );
        }
        SysError::ENOEXEC
    })?;
    // shebang 优先于扩展名：按脚本声明的解释器执行，并把可选参数作为单个 argv 项。
    if let Some(command) = parse_shebang(&elf_reader)? {
        rewrite_script_argv(
            &mut arg_list,
            &mut arg_budget,
            command.interpreter.as_bytes(),
            command.optional_arg.as_deref(),
            prog_path.as_bytes(),
        )?;
        let interpreter_dentry = global_find_dentry(&command.interpreter)?;
        if interpreter_dentry.state() == DentryState::NEGATIVE {
            return Err(SysError::ENOENT);
        }
        crate::syscall::landlock::check_path(
            &caller,
            &interpreter_dentry,
            crate::syscall::landlock::ACCESS_FS_EXECUTE,
        )?;
        let interpreter_file = interpreter_dentry
            .open(OpenFlags::empty())
            .ok_or(SysError::EACCES)?;
        let interpreter_reader =
            ExecFileReader::new(interpreter_file.clone()).map_err(|_| SysError::ENOEXEC)?;
        let interpreter_elf =
            xmas_elf::ElfFile::new(&interpreter_reader).map_err(|_| SysError::ENOEXEC)?;
        #[cfg(feature = "perfdiag")]
        record_exec_shape(&interpreter_elf);
        caller
            .exec(
                &interpreter_elf,
                Some(interpreter_file),
                prog_path.as_bytes(),
                None,
                None,
                None,
                arg_list,
                env_list,
            )
            .await?;
        return Ok(0);
    }
    // 兼容无 shebang 的历史 `.sh` 测例：仍由 BusyBox sh 兜底。
    if prog_path.ends_with(".sh") {
        let bb_path = resolve_busybox_path();
        rewrite_script_argv(
            &mut arg_list,
            &mut arg_budget,
            b"busybox",
            Some(b"sh"),
            prog_path.as_bytes(),
        )?;
        let bb_dentry = global_find_dentry(&bb_path)?;
        if bb_dentry.state() == DentryState::NEGATIVE {
            return Err(SysError::ENOENT);
        }
        crate::syscall::landlock::check_path(
            &caller,
            &bb_dentry,
            crate::syscall::landlock::ACCESS_FS_EXECUTE,
        )?;
        let bb_file = bb_dentry.open(OpenFlags::empty()).ok_or(SysError::EACCES)?;
        let bb_reader = ExecFileReader::new(bb_file.clone()).map_err(|_| SysError::ENOEXEC)?;
        let bb_elf = xmas_elf::ElfFile::new(&bb_reader).map_err(|_| SysError::ENOEXEC)?;
        #[cfg(feature = "perfdiag")]
        record_exec_shape(&bb_elf);
        caller
            .exec(
                &bb_elf,
                Some(bb_file),
                prog_path.as_bytes(),
                None,
                None,
                None,
                arg_list,
                env_list,
            )
            .await?;
        return Ok(0);
    }
    // ★[LTP execve03] EACCES：可执行文件必须具备执行权限位（root 亦需至少一个 x 位），须先于 ENOEXEC。
    //   fake(0444) 无任何执行位 → EACCES。脚本分支已在前面完成解释器替换，不走此处；
    //   真实 ELF 二进制均 0755，通过执行位校验。
    crate::syscall::fs::check_dentry_access(
        &caller,
        &target_dentry,
        crate::syscall::fs::X_OK,
        true,
    )
    .map_err(|error| {
        #[cfg(feature = "cagentdiag")]
        if nested_loader_probe {
            crate::println!(
                "[CDIAG loader-exec] path={} stage=permission error={:?}",
                prog_path,
                error,
            );
        }
        error
    })?;
    // ★[LTP execve03] ENOEXEC：文件存在且可执行但格式无法识别（如零长文件 execve03 0755）→ ENOEXEC，
    //   而非 EINVAL。execve(2) 规定对无法识别的可执行格式返回 ENOEXEC。
    let elf_image = xmas_elf::ElfFile::new(&elf_reader).map_err(|parse_err| {
        log::warn!(
            "[sys_execve] file: {} err: {}",
            target_dentry.name(),
            parse_err
        );
        #[cfg(feature = "cagentdiag")]
        if nested_loader_probe {
            crate::println!(
                "[CDIAG loader-exec] path={} stage=elf error=ENOEXEC",
                prog_path,
            );
        }
        SysError::ENOEXEC
    })?;
    #[cfg(feature = "perfdiag")]
    record_exec_shape(&elf_image);
    let target_inode = target_dentry.inode().ok_or(SysError::EACCES)?;
    let target_inner = target_inode.inode_inner();
    let target_mode = target_inner.mode();
    let exec_euid = target_mode
        .contains(InodeMode::SET_UID)
        .then(|| target_inner.uid() as i32);
    let exec_egid = target_mode
        .contains(InodeMode::SET_GID)
        .then(|| target_inner.gid() as i32);
    let exec_capabilities = crate::syscall::fs::inode_file_capabilities(&target_inode)?.map(
        |file_caps| {
            let (_, _, inheritable) = caller.capability_sets();
            // RyOS currently has a single initial capability bounding domain.
            // Apply Linux's file-capability transform for that domain: file
            // permitted plus the intersection of process/file inheritable;
            // the effective flag promotes exactly the resulting permitted set.
            let permitted = file_caps.permitted | (inheritable & file_caps.inheritable);
            let effective = if file_caps.effective { permitted } else { 0 };
            (effective, permitted, inheritable)
        },
    );
    let exec_result = caller
        .exec(
            &elf_image,
            Some(exe_file),
            prog_path.as_bytes(),
            exec_euid,
            exec_egid,
            exec_capabilities,
            arg_list,
            env_list,
        )
        .await;
    #[cfg(feature = "cagentdiag")]
    if nested_loader_probe {
        match &exec_result {
            Ok(()) => crate::println!(
                "[CDIAG loader-exec] path={} stage=commit result=ok",
                prog_path,
            ),
            Err(error) => crate::println!(
                "[CDIAG loader-exec] path={} stage=commit error={:?}",
                prog_path,
                error,
            ),
        }
    }
    exec_result?;
    Ok(0)
}

pub async fn sys_execve(pathname: usize, argv: usize, envp: usize) -> SysResult {
    execve_common(
        AtFlags::AT_FDCWD.bits() as isize,
        pathname,
        argv,
        envp,
        AtFlags::empty(),
    )
    .await
}

pub async fn sys_execveat(
    dirfd: isize,
    pathname: usize,
    argv: usize,
    envp: usize,
    flags: i32,
) -> SysResult {
    let allowed = (AtFlags::AT_EMPTY_PATH | AtFlags::AT_SYMLINK_NOFOLLOW).bits();
    if flags & !allowed != 0 {
        return Err(SysError::EINVAL);
    }
    let at_flags = AtFlags::from_bits(flags).ok_or(SysError::EINVAL)?;
    execve_common(dirfd, pathname, argv, envp, at_flags).await
}

/// waitpid() 会挂起调用线程，直到 pid 参数所指定的子进程状态发生变化。
/// 默认仅等待已终止的子进程，但可通过 options 参数改变这一行为（见下）。
/// pid < -1：等待进程组 ID 等于 pid 绝对值的任意子进程。
/// pid = -1：等待任意一个子进程。
/// pid = 0 ：等待进程组 ID 与调用方在调用时刻相同的任意子进程。
/// pid > 0 ：等待进程 ID 恰为 pid 的那个子进程。
enum WaitableChild {
    Exited(Arc<TaskBlock>, bool),
    StateChange(Arc<TaskBlock>, usize),
}

fn find_waitable_child(
    task: &Arc<TaskBlock>,
    pid: isize,
    options: WaitOptions,
) -> Result<Option<WaitableChild>, SysError> {
    // ★[LTP waitpid04] pid < -1 等待进程组 |pid| 的子进程:若该进程组根本不存在 → ESRCH
    //   (Linux find_get_pid 失败),须先于 children.is_empty() 的 ECHILD 判定。
    //   waitpid04 传 INT_MIN 期望 ESRCH;现状此路径先命中 is_empty→ECHILD(或落 _ 臂 EINVAL),从不 ESRCH。
    //   通过集里的 wait 用例(wait402 传正 pid、waitpid01/03 传正 pid 真子进程)均不走 pid<-1,零回归。
    if pid < -1 {
        let pgid = pid.checked_neg().ok_or(SysError::ESRCH)? as usize;
        if crate::task::manager::PROCESS_GROUP_MANAGER
            .get_group(pgid)
            .is_none()
        {
            return Err(SysError::ESRCH);
        }
    }
    let tracees: Vec<Arc<TaskBlock>> = TASK_MANAGER
        .tasks_group()
        .into_iter()
        .filter(|candidate| {
            candidate
                .ptrace
                .lock()
                .tracer
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|tracer| Arc::ptr_eq(&tracer, task))
        })
        .collect();
    let child_map = task.children();
    if child_map.is_empty() && tracees.is_empty() {
        return Err(SysError::ECHILD);
    }
    // Claim under the child thread-group lock.  Merely cloning a Ready child
    // lets two parent threads both reap it; Ready -> Claimed gives exactly one
    // waiter ownership until success or an explicit user-copy rollback.
    let try_event = |c: &Arc<TaskBlock>| {
        let mut group = c.thread_group.lock();
        if c.is_zombie() && group.get_alive() == 0 {
            if options.contains(WaitOptions::WNOWAIT) {
                return Some(WaitableChild::Exited(c.clone(), false));
            }
            if group.try_claim_reap() {
                return Some(WaitableChild::Exited(c.clone(), true));
            }
        }
        drop(group);
        // A ptrace stop is always reportable to its tracer, even when the
        // tracee is also the tracer's natural child and wait4() did not request
        // WUNTRACED.  Previously natural children took this closure with
        // `stopped=false` and were then deliberately excluded from the separate
        // tracee scan below.  PTRACE_TRACEME + exec therefore stopped correctly
        // in the child while strace's initial wait4(pid, ..., 0) slept forever.
        let traced_by_waiter = c
            .ptrace
            .lock()
            .tracer
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|tracer| Arc::ptr_eq(&tracer, task));
        let stopped = options.contains(WaitOptions::WUNTRACED) || traced_by_waiter;
        let continued = options.contains(WaitOptions::WCONTINUED);
        let raw = c.raw_wait_status();
        let status = if options.contains(WaitOptions::WNOWAIT) {
            c.peek_wait_status(stopped, continued)
        } else {
            c.take_wait_status(stopped, continued)
        };
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::ptrace_wait(
            task.tid(),
            c.tid(),
            raw,
            stopped,
            traced_by_waiter,
            status.unwrap_or(0),
            "child",
        );
        status.map(|status| WaitableChild::StateChange(c.clone(), status))
    };
    // A ptrace stop is visible to the tracer even without WUNTRACED.  A
    // tracee that is also a natural child is handled by `try_event` only once.
    let try_trace_event = |c: &Arc<TaskBlock>| {
        let raw = c.raw_wait_status();
        let status = if options.contains(WaitOptions::WNOWAIT) {
            c.peek_wait_status(true, options.contains(WaitOptions::WCONTINUED))
        } else {
            c.take_wait_status(true, options.contains(WaitOptions::WCONTINUED))
        };
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::ptrace_wait(
            task.tid(),
            c.tid(),
            raw,
            true,
            true,
            status.unwrap_or(0),
            "tracee",
        );
        status.map(|status| WaitableChild::StateChange(c.clone(), status))
    };
    let child_matches_kind = |candidate: &Arc<TaskBlock>| {
        if options.contains(WaitOptions::WNOTHREAD)
            && !candidate
                .parent()
                .and_then(|parent| parent.upgrade())
                .is_some_and(|parent| Arc::ptr_eq(&parent, task))
        {
            return false;
        }
        if options.contains(WaitOptions::WALL) {
            return true;
        }
        let clone_child = candidate.exit_signal() != SIGCHLD;
        clone_child == options.contains(WaitOptions::WCLONE)
    };
    let tracee_matches = |candidate: &Arc<TaskBlock>| match pid {
        -1 => true,
        target if target > 0 => candidate.tid() == target as usize,
        0 => candidate.pgid() == task.pgid(),
        target => candidate.pgid() == (-target) as usize,
    };
    let natural_matches =
        |candidate: &Arc<TaskBlock>| child_matches_kind(candidate) && tracee_matches(candidate);
    if !child_map.values().any(|child| natural_matches(child))
        && !tracees.iter().any(|tracee| tracee_matches(tracee))
    {
        return Err(SysError::ECHILD);
    }
    match pid {
        -1 => Ok(child_map
            .values()
            .filter(|candidate| natural_matches(candidate))
            .find_map(try_event)
            .or_else(|| {
                tracees
                    .iter()
                    .filter(|candidate| {
                        !child_map
                            .get(&candidate.tid())
                            .is_some_and(|child| child_matches_kind(child))
                    })
                    .find_map(try_trace_event)
            })),
        target_pid if target_pid > 0 => {
            if let Some(found) = child_map.get(&(target_pid as usize)) {
                if child_matches_kind(found) {
                    return Ok(try_event(found));
                }
            }
            tracees
                .iter()
                .find(|candidate| candidate.tid() == target_pid as usize)
                .map_or(Err(SysError::ECHILD), |found| Ok(try_trace_event(found)))
        }
        0 => Ok(child_map
            .values()
            .filter(|candidate| natural_matches(candidate))
            .find_map(try_event)
            .or_else(|| {
                tracees
                    .iter()
                    .filter(|candidate| tracee_matches(candidate))
                    .find_map(try_trace_event)
            })),
        target_pid => {
            let pgid = target_pid.checked_neg().ok_or(SysError::ESRCH)? as usize;
            Ok(child_map
                .values()
                .filter(|candidate| candidate.pgid() == pgid && child_matches_kind(candidate))
                .find_map(try_event)
                .or_else(|| {
                    tracees
                        .iter()
                        .filter(|candidate| tracee_matches(candidate))
                        .find_map(try_trace_event)
                }))
        }
    }
}

fn write_wait_rusage(
    _task: &Arc<TaskBlock>,
    res_task: &Arc<TaskBlock>,
    rusage_ptr: usize,
) -> Result<(), SysError> {
    // 空指针表示调用方不索取 rusage
    if rusage_ptr == 0 {
        return Ok(());
    }
    let (user_time, sys_time) = res_task.with_time_recorder(TimeRecorder::time_pair);
    let usage_rec = Rusage {
        ru_utime: user_time.into(),
        ru_stime: sys_time.into(),
        ru_maxrss: res_task.peak_rss_pages().saturating_mul(PAGE_SIZE / 1024),
        ..Rusage::default()
    };
    // task 即当前调用任务（wait_common 传入 &caller），write_val 锁的是同一地址空间。
    write_val(rusage_ptr, usage_rec)?;
    Ok(())
}

fn reap_waited_child(
    task: &Arc<TaskBlock>,
    res_task: Arc<TaskBlock>,
    exit_code_ptr: usize,
    rusage_ptr: usize,
) -> SysResult {
    #[cfg(feature = "cagentdiag")]
    crate::diag::cagent::tracked_wait_status(
        task.tid(),
        res_task.tid(),
        exit_code_ptr,
        res_task.exit_code(),
    );
    // User copies are the only recoverable failures after a claim.  Do them
    // before mutating accounting/tables; on failure hand ownership back and
    // wake sibling waiters so another valid call can claim the child.
    let copy_result = (|| -> Result<(), SysError> {
        if exit_code_ptr != 0 {
            write_val(exit_code_ptr, res_task.exit_code() as i32)?;
        }
        write_wait_rusage(task, &res_task, rusage_ptr)
    })();
    if let Err(error) = copy_result {
        res_task.thread_group.lock().release_reap_claim();
        task.wake_process_waiters(SIGCHLD);
        return Err(error);
    }
    #[cfg(feature = "cagentdiag")]
    crate::diag::cagent::tracked_wait_copy(
        task.tid(),
        res_task.tid(),
        exit_code_ptr,
        res_task.exit_code(),
    );

    // Update parent accounting only after all fallible user copies succeeded,
    // otherwise a retry would count the same child twice.
    let child_time = res_task.with_time_recorder(TimeRecorder::time_pair);
    task.with_mut_time_recorder(|recorder| recorder.update_child_time(child_time));
    task.record_reaped_child_peak_rss(res_task.peak_rss_pages());

    // Snapshot member tids and complete Claimed -> Reaped before taking the
    // parent's children lock.  This avoids the inverse order of
    // find_waitable_child (parent.children -> child.thread_group).
    let member_tids: Vec<usize> = {
        let mut child_tg = res_task.thread_group.lock();
        let tids = child_tg.iter_tid().copied().collect();
        child_tg.finish_reap();
        child_tg.clear();
        tids
    };
    for tid in member_tids {
        TASK_MANAGER.remove_task(tid);
    }

    let child_tid = res_task.tid();
    let visible_pid = task
        .pid_namespace()
        .visible_id(res_task.pid())
        .ok_or(SysError::ECHILD)?;
    task.remove_child(child_tid);
    // ★[pgrp retain 反转] 从进程组摘除的应是被回收的僵尸子进程,而非等待方父进程;旧的反转
    //   谓词下传 &task 恰好"保父清子"负负得正,谓词修正后若仍传父进程会把活着的父从组里删掉。
    PROCESS_GROUP_MANAGER.remove(&res_task);
    // Waker 只能由承载该任务的 UserTaskFut 在 Poll::Ready 时清理。Zombie 发布早于 future 收口，
    // 父核可能立即来到 reap；这里跨核清 Waker 会与最后一次 poll/wake 竞争。
    // [framediag] 此处 strong_count 可能包含尚未完成收口的 future，只作为瞬时水位记录。
    #[cfg(feature = "framediag")]
    crate::mm::diag::on_reap(alloc::sync::Arc::strong_count(&res_task));
    // A competing wait4 may currently be asleep because this child was in
    // Claimed state.  Wake it to observe either ECHILD (specific/last child) or
    // continue waiting for another child, without fabricating a second signal.
    task.wake_process_waiters(SIGCHLD);
    Ok(visible_pid as isize)
}

fn complete_wait_event(
    parent: &Arc<TaskBlock>,
    event: WaitableChild,
    status_ptr: usize,
    rusage_ptr: usize,
) -> Result<(isize, usize), SysError> {
    match event {
        WaitableChild::Exited(child, true) => {
            let status = child.exit_code();
            reap_waited_child(parent, child, status_ptr, rusage_ptr).map(|pid| (pid, status))
        }
        WaitableChild::Exited(child, false) => {
            let status = child.exit_code();
            if status_ptr != 0 {
                write_val(status_ptr, status as i32)?;
            }
            write_wait_rusage(parent, &child, rusage_ptr)?;
            Ok((
                parent
                    .pid_namespace()
                    .visible_id(child.pid())
                    .ok_or(SysError::ECHILD)? as isize,
                status,
            ))
        }
        WaitableChild::StateChange(child, status) => {
            if status_ptr != 0 {
                write_val(status_ptr, status as i32)?;
            }
            if rusage_ptr != 0 {
                write_val(rusage_ptr, Rusage::default())?;
            }
            Ok((
                parent
                    .pid_namespace()
                    .visible_id(child.pid())
                    .ok_or(SysError::ECHILD)? as isize,
                status,
            ))
        }
    }
}

async fn wait_common(
    pid: isize,
    exit_code_ptr: usize,
    option: i32,
    rusage_ptr: usize,
) -> Result<(isize, usize), SysError> {
    let wait_opts = WaitOptions::from_bits(option).ok_or(SysError::EINVAL)?;
    let caller = current_task().unwrap().clone();
    let pid = if pid > 0 {
        caller
            .resolve_namespace_pid(pid as usize)
            .ok_or(SysError::ECHILD)? as isize
    } else if pid < -1 {
        let local = pid.checked_neg().ok_or(SysError::ESRCH)? as usize;
        -(caller.resolve_namespace_pid(local).ok_or(SysError::ESRCH)? as isize)
    } else {
        pid
    };
    #[cfg(feature = "cagentdiag")]
    let cagentdiag_call = CAGENTDIAG_WAIT_SEQ.fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "cagentdiag")]
    let cagentdiag_children = caller.children().len();
    #[cfg(feature = "cagentdiag")]
    if cagentdiag_children >= 5 {
        let _ = CAGENTDIAG_COORDINATOR_TID.compare_exchange(
            0,
            caller.tid(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
    #[cfg(feature = "cagentdiag")]
    let cagentdiag_trace = cagentdiag_call < 8
        || cagentdiag_call.is_power_of_two()
        || caller.tid() == crate::task::INITPROC_PID
        || CAGENTDIAG_COORDINATOR_TID.load(Ordering::Acquire) == caller.tid();
    #[cfg(feature = "cagentdiag")]
    if cagentdiag_trace {
        println!(
            "[CAGENTDIAG wait-enter] id={} tid={} cpu={} pid={} children={}",
            cagentdiag_call,
            caller.tid(),
            Instruction::get_tp(),
            pid,
            cagentdiag_children,
        );
    }
    #[cfg(feature = "smp")]
    log::info!("[wait_common] ENTER tid={} pid={}", caller.tid(), pid);
    // 快路径：进入时已有可回收子进程或待报告的停止/继续状态，直接返回。
    if let Some(ready_child) = find_waitable_child(&caller, pid, wait_opts)? {
        #[cfg(feature = "cagentdiag")]
        if cagentdiag_trace {
            println!(
                "[CAGENTDIAG wait-fast-reap] id={} tid={} child={}",
                cagentdiag_call,
                caller.tid(),
                match &ready_child {
                    WaitableChild::Exited(child, _) | WaitableChild::StateChange(child, _) =>
                        child.tid(),
                },
            );
        }
        return complete_wait_event(&caller, ready_child, exit_code_ptr, rusage_ptr);
    }
    // WNOHANG 下无可回收子进程立刻返 0，不阻塞
    if wait_opts.contains(WaitOptions::WNOHANG) {
        return Ok((0, 0));
    }

    log::debug!("[sys_waitpid]: TCB {} waiting for SIGCHLD", caller.gettid());
    let reaped_child = loop {
        caller.set_interruptable();
        let blocked = caller.with_sig_manager(|mgr| mgr.blocked_sigs);
        caller.set_wake_up_sigs(!blocked | SigSet::SIGCHLD);

        // ★[丢唤醒补偿·解除门控] 子进程可能在上面 find_waitable_child 与 set_interruptable 之间
        //   do_exit→notify_parent→recv_sigs,但当时本任务尚未 interruptable → recv_sigs 入队
        //   SIGCHLD 却跳过 wake();SIGCHLD 合并(SigManager)又使后续子退出不再补唤醒 → 永久挂起。
        //   挂起【前】再查一次可回收子进程(此时 interruptable 已置位,窗口已闭合),已可回收则不睡直接回收。
        //   镜像 futex 睡前复检 pending 的做法。原修复仅 cfg(net_outbound):该竞态窗口在单核也真实
        //   存在(窗口内定时器中断→check_preempt 让出→子进程恰在此间隙退出),故解除门控、全构建生效。
        if let Some(child) = find_waitable_child(&caller, pid, wait_opts)? {
            caller.set_running();
            break child;
        }
        if caller.exit_requested() {
            caller.set_running();
            return Err(SysError::EINTR);
        }

        #[cfg(feature = "cagentdiag")]
        if cagentdiag_trace {
            if cagentdiag_children <= 3 {
                cagentdiag_dump_wait_children(&caller, cagentdiag_call);
            }
            println!(
                "[CAGENTDIAG wait-sleep] id={} tid={} cpu={} pid={}",
                cagentdiag_call,
                caller.tid(),
                Instruction::get_tp(),
                pid,
            );
        }
        suspend_now().await;
        #[cfg(feature = "cagentdiag")]
        if cagentdiag_trace {
            println!(
                "[CAGENTDIAG wait-wake] id={} tid={} cpu={} pid={}",
                cagentdiag_call,
                caller.tid(),
                Instruction::get_tp(),
                pid,
            );
        }
        caller.set_running();
        if caller.exit_requested() {
            return Err(SysError::EINTR);
        }

        // ★[wait4 丢唤醒根治·配套] 醒来后【先】查可回收子进程:SIGCHLD 的 siginfo 可能被进程级
        //   路由投给了组内另一个线程(本线程只收到裸 wake,pending 队列为空)。先前"无 SIGCHLD 即
        //   EINTR"会把这种唤醒误判成打断;而纯虚假唤醒(抢占等)则应继续睡而非 EINTR。
        if let Some(found) = find_waitable_child(&caller, pid, wait_opts)? {
            #[cfg(feature = "cagentdiag")]
            if cagentdiag_trace {
                println!(
                    "[CAGENTDIAG wait-wake-reap] id={} tid={} child={}",
                    cagentdiag_call,
                    caller.tid(),
                    match &found {
                        WaitableChild::Exited(child, _) | WaitableChild::StateChange(child, _) =>
                            child.tid(),
                    },
                );
            }
            break found;
        }
        // 有 SIGCHLD 但子进程尚不可回收(如线程组还有存活成员)→ 消费掉并继续睡。
        let pending = caller.dequeue_expected_signal(SigSet::SIGCHLD);
        if let Some(sig) = pending {
            log::debug!(
                "[sys_waitpid] task {} get signal: {}",
                caller.gettid(),
                sig.si_signo
            );
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::record_spin_site(SPIN_SITE_WAIT4_RETRY, 0);
            continue;
        }
        // 无 SIGCHLD 且无可回收子进程:存在其他未屏蔽 pending 信号才算真打断(EINTR);
        // 否则为虚假唤醒,回到循环头重新挂起。
        if caller.with_sig_manager(|m| m.has_actionable_pending(m.blocked_sigs)) {
            log::warn!(
                "[sys_waitpid] task {} wake up by unexpected signal",
                caller.tid()
            );
            return Err(SysError::EINTR);
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_spin_site(SPIN_SITE_WAIT4_RETRY, 0);
    };

    #[cfg(feature = "smp")]
    log::info!("[wait_common] EXIT tid={} observed child", caller.tid());
    complete_wait_event(&caller, reaped_child, exit_code_ptr, rusage_ptr)
}

pub async fn sys_wait4(
    pid: isize,
    exit_code_ptr: usize,
    option: i32,
    rusage_ptr: usize,
) -> SysResult {
    let result = wait_common(pid, exit_code_ptr, option, rusage_ptr).await?;
    // On a one-CPU SMP build the reaping parent can immediately exec its next
    // child while an already-woken peer is still queued.  Give that peer one
    // scheduler hand-off after a real reap.  Multi-core guests make progress
    // on another hart and deliberately keep the existing path byte-for-byte.
    if result.0 > 0 && crate::mm::nr_cpus() == 1 {
        crate::utils::async_utils::yield_now().await;
    }
    Ok(result.0)
}

pub async fn sys_waitpid(pid: isize, exit_code_ptr: usize, option: i32) -> SysResult {
    wait_common(pid, exit_code_ptr, option, 0)
        .await
        .map(|result| result.0)
}

pub async fn sys_waitid(
    idtype: i32,
    id: usize,
    infop: usize,
    options: i32,
    rusage_ptr: usize,
) -> SysResult {
    // ★ 第七次改动-24：把 waitid(2) 桥接到现成的 waitpid 上以保持兼容。
    //   背景：原先只有 sys_waitpid(pid, status, options)，缺少 waitid，glibc 的 wait/exec
    //         路径有可能命中 ENOSYS。
    //   做法：支持 P_ALL/P_PID/P_PGID 以及 WEXITED/WNOHANG/WNOWAIT 等基础参数；等待成功后
    //         向用户写回 LinuxSigInfo { si_signo=SIGCHLD, si_code=CLD_EXITED, ... }。
    //   原因：报告 P1-1 指出 waitid 面向进程/信号相关用例。直接复用已稳定的 waitpid 回收
    //         逻辑，可迅速满足 glibc wrapper 对 waitid 的依赖，又不必大改进程生命周期管理。
    const P_ALL: i32 = 0;
    const P_PID: i32 = 1;
    const P_PGID: i32 = 2;
    const P_PIDFD: i32 = 3;
    const WNOHANG: i32 = 0x00000001;
    const WSTOPPED: i32 = 0x00000002;
    const WEXITED: i32 = 0x00000004;
    const WCONTINUED: i32 = 0x00000008;
    const WNOWAIT: i32 = 0x01000000;
    // 必须显式带 WEXITED，且不得出现已知集合之外的位
    let valid_opts = WNOHANG | WSTOPPED | WEXITED | WCONTINUED | WNOWAIT;
    if options & (WSTOPPED | WEXITED | WCONTINUED) == 0 || options & !valid_opts != 0 {
        return Err(SysError::EINVAL);
    }
    // 把 idtype/id 折算成 waitpid 的 pid 语义
    let mapped_pid = match idtype {
        P_ALL => -1,
        P_PID if id != 0 && id <= i32::MAX as usize => id as isize,
        P_PID => return Err(SysError::EINVAL),
        P_PGID if id == 0 => 0,
        P_PGID if id <= i32::MAX as usize => -(id as isize),
        P_PGID => return Err(SysError::EINVAL),
        P_PIDFD => {
            let (target, nonblock) = crate::syscall::fd::pidfd_wait_target(id)?;
            if nonblock && !target.is_zombie() && options & WNOHANG == 0 {
                return Err(SysError::EAGAIN);
            }
            target.pid() as isize
        }
        _ => return Err(SysError::EINVAL),
    };
    // Probe siginfo before a successful wait can reap the child.  The common
    // wait path performs the rusage copy before committing its reap claim.
    if infop != 0 {
        drop(super::uaccess::writer::<LinuxSigInfo>(infop)?);
    }
    let wait_options = options & (WNOHANG | WSTOPPED | WCONTINUED | WNOWAIT);
    let (reaped_pid, raw_status) = wait_common(mapped_pid, 0, wait_options, rusage_ptr).await?;
    // 仅当用户提供了 infop 才回填 siginfo
    if infop != 0 {
        let mut sig_info = LinuxSigInfo::default();
        // reaped_pid == 0 多见于 WNOHANG 未命中，此时保持全零结构
        if reaped_pid != 0 {
            sig_info.si_signo = SIGCHLD as i32;
            let (code, status) = if raw_status == 0xffff {
                (SigInfo::CLD_CONTINUED, crate::signal::SIGCONT as i32)
            } else if raw_status & 0xff == 0x7f {
                (SigInfo::CLD_STOPPED, ((raw_status >> 8) & 0xff) as i32)
            } else if raw_status & 0x7f == 0 {
                (SigInfo::CLD_EXITED, ((raw_status >> 8) & 0xff) as i32)
            } else if raw_status & 0x80 != 0 {
                (SigInfo::CLD_DUMPED, (raw_status & 0x7f) as i32)
            } else {
                (SigInfo::CLD_KILLED, (raw_status & 0x7f) as i32)
            };
            sig_info.si_code = code;
            sig_info._pad[1] = reaped_pid as i32;
            sig_info._pad[3] = status;
        }
        write_val(infop, sig_info)?;
    }
    Ok(0)
}
/// 立即让出 CPU 给其他进程
pub async fn sys_yield() -> SysResult {
    crate::utils::async_utils::yield_now().await;
    Ok(0)
}
/// 调整堆的大小
pub fn sys_brk(addr: VirtAddr) -> SysResult {
    let caller = current_task().unwrap().clone();
    let limit =
        crate::syscall::misc::task_rlimit(&caller, crate::syscall::misc::Resource::AS).rlim_cur;
    if limit != crate::syscall::misc::RLIM_INFINITY {
        let (mapped, old) =
            caller.with_vm_space(|space| (space.mapped_bytes(), space.heap_break()));
        let growth = addr.0.saturating_sub(old.0);
        if mapped.saturating_add(growth) > limit {
            return Ok(old.0 as isize);
        }
    }
    let (old, future_lock, locked) = caller.with_vm_space(|space| {
        (
            space.heap_break(),
            space.future_lock_mode(),
            space.locked_bytes(),
        )
    });
    if addr < old
        && caller.with_vm_space(|space| {
            space.range_has_seal(addr.floor().start_addr(), old.0.saturating_sub(addr.0))
        })
    {
        return Ok(old.0 as isize);
    }
    if addr > old
        && future_lock != crate::mm::vm::VmLockMode::Unlocked
        && caller.euid() != 0
        && !caller.has_capability(crate::task::cap::CapSet::IpcLock)
    {
        let memlock =
            crate::syscall::misc::task_rlimit(&caller, crate::syscall::misc::Resource::MEMLOCK)
                .rlim_cur;
        if locked.saturating_add(addr.0 - old.0) > memlock {
            return Ok(old.0 as isize);
        }
    }
    let new_brk = caller.with_mut_vm_space(|space| {
        let result = space.reset_heap_break(addr);
        if result == addr && addr > old && future_lock == crate::mm::vm::VmLockMode::Locked {
            let first = old.ceil().start_addr();
            let last = addr.ceil().start_addr();
            if first < last && space.populate_lock_range(first, last.0 - first.0).is_err() {
                let rollback = space.reset_heap_break(old);
                assert_eq!(rollback, old, "locked brk population rollback failed");
                return old.0;
            }
        }
        result.0
    }) as isize;
    Ok(new_brk)
}

/// 系统调用：getppid
pub fn sys_getppid() -> SysResult {
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::fast_getppid();
    let caller = current_task().unwrap().clone();
    if caller.namespace_pid() == 1 {
        return Ok(0);
    }
    // A parent outside the caller's namespace is intentionally invisible.
    let ppid = caller
        .parent()
        .and_then(|parent| parent.upgrade())
        .and_then(|parent| caller.pid_namespace().visible_id(parent.pid()))
        .unwrap_or(0);
    Ok(ppid as isize)
}
pub fn sys_getsid(pid: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    let target = match pid {
        0 => caller.clone(),
        other => TASK_MANAGER
            .get_task(caller.resolve_namespace_pid(other).ok_or(SysError::ESRCH)?)
            .ok_or(SysError::ESRCH)?,
    };
    Ok(caller
        .pid_namespace()
        .visible_id(target.sid())
        .ok_or(SysError::ESRCH)? as isize)
}

/// 查询指定进程的进程组 id
pub fn sys_getpgid(pid: usize) -> SysResult {
    log::debug!(
        "[sys_getpgid]: caller pgid: {}, target pid: {}",
        current_task().unwrap().pgid(),
        pid
    );
    // pid == 0 查询自身，否则按 pid 解析目标任务（同 getsid 的解析骨架）
    let caller = current_task().unwrap().clone();
    let target = match pid {
        0 => caller.clone(),
        other => TASK_MANAGER
            .get_task(caller.resolve_namespace_pid(other).ok_or(SysError::ESRCH)?)
            .ok_or(SysError::ESRCH)?,
    };
    let result = caller
        .pid_namespace()
        .visible_id(target.pgid())
        .ok_or(SysError::ESRCH)?;
    #[cfg(feature = "field_trace")]
    crate::println!(
        "[PGRP_TRACE] op=getpgid caller={} query={} target={} result={} sid={}",
        current_task().unwrap().tid(),
        pid,
        target.tid(),
        result,
        target.sid(),
    );
    Ok(result as isize)
}
/// 设置指定进程的进程组 id
pub fn sys_setpgid(pid: usize, pgid: usize) -> SysResult {
    if (pid as isize) < 0 || (pgid as isize) < 0 {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().unwrap().get_leader();
    let target = if pid == 0 || pid == caller.namespace_pid() {
        caller.clone()
    } else {
        let candidate = TASK_MANAGER
            .get_task(caller.resolve_namespace_pid(pid).ok_or(SysError::ESRCH)?)
            .ok_or(SysError::ESRCH)?;
        if !candidate.is_leader() {
            return Err(SysError::ESRCH);
        }
        let direct_child = candidate
            .parent()
            .and_then(|parent| parent.upgrade())
            .map(|parent| Arc::ptr_eq(&parent.get_leader(), &caller))
            .unwrap_or(false);
        if !direct_child {
            return Err(SysError::ESRCH);
        }
        if candidate.execed_since_fork() {
            return Err(SysError::EACCES);
        }
        candidate
    };
    let requested = if pgid == 0 {
        target.pid()
    } else {
        caller.resolve_namespace_pid(pgid).ok_or(SysError::EPERM)?
    };
    if target.sid() != caller.sid() || target.pid() == target.sid() {
        return Err(SysError::EPERM);
    }
    if !PROCESS_GROUP_MANAGER.move_task_to_group(&target, requested) {
        return Err(SysError::EPERM);
    }
    #[cfg(feature = "field_trace")]
    crate::println!(
        "[PGRP_TRACE] op=setpgid caller={} target={} requested={} result={}",
        current_task().unwrap().tid(),
        target.tid(),
        requested,
        target.pgid(),
    );
    Ok(0)
}
/// exit_group —— 结束进程内的全部线程
pub fn sys_exit_group(exit_code: i32) -> SysResult {
    let caller = current_task().unwrap().clone();
    let raw_status = (exit_code as usize & 0xFF) << 8;
    #[cfg(feature = "cagentdiag")]
    crate::diag::cagent::tracked_exit_source(caller.tid(), "exit_group", raw_status);
    #[cfg(feature = "cagentdiag")]
    if caller
        .cagentdiag_term_seen
        .load(core::sync::atomic::Ordering::Acquire)
    {
        println!(
            "[CAGENTDIAG term-exit-group-syscall] tid={} cpu={} code={}",
            caller.tid(),
            Instruction::get_tp(),
            exit_code,
        );
    }
    caller.do_group_exit(raw_status);
    Ok(0)
}

/// 系统调用：getuid
/// 返回调用进程的真实用户 ID。
/// 此类函数恒成功，且不会改动 errno。
/// 待办
pub fn sys_getuid() -> SysResult {
    Ok(current_task().unwrap().clone().ruid() as isize)
}

/// 系统调用：geteuid
/// 返回调用进程的有效用户 ID。
/// 待办
pub fn sys_geteuid() -> SysResult {
    Ok(current_task().unwrap().clone().euid() as isize)
}

pub fn sys_getgid() -> SysResult {
    Ok(current_task().unwrap().clone().rgid() as isize)
}

/// 系统调用：getegid
/// getegid() 返回调用进程的有效组 ID。
/// 待办
pub fn sys_getegid() -> SysResult {
    Ok(current_task().unwrap().clone().egid() as isize)
}

pub fn sys_getgroups(size: usize, list: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    let groups = caller.supplementary_groups();
    if size == 0 {
        return Ok(groups.len() as isize);
    }
    if size < groups.len() {
        return Err(SysError::EINVAL);
    }
    if groups.is_empty() {
        return Ok(0);
    }
    let group_buf = writer_slice::<u32>(list, groups.len())?;
    group_buf.to_mut().copy_from_slice(&groups);
    Ok(groups.len() as isize)
}

pub fn sys_setgroups(size: usize, list: usize) -> SysResult {
    const NGROUPS_MAX: usize = 65_536;
    let caller = current_task().unwrap().clone();
    if size > NGROUPS_MAX {
        return Err(SysError::EINVAL);
    }
    if caller.euid() != 0 && !caller.has_capability(crate::task::cap::CapSet::Setgid) {
        return Err(SysError::EPERM);
    }
    let groups: Vec<u32> = if size > 0 {
        reader_slice::<u32>(list, size)?.to_ref().to_vec()
    } else {
        Vec::new()
    };
    if groups.iter().any(|&gid| gid == u32::MAX) {
        return Err(SysError::EINVAL);
    }
    caller.set_supplementary_groups(groups);
    Ok(0)
}

/// 系统调用：setsid
pub fn sys_setsid() -> SysResult {
    let caller = current_task().unwrap().clone();
    let pid = caller.pid();
    let visible_pid = caller
        .pid_namespace()
        .visible_id(pid)
        .ok_or(SysError::ESRCH)?;
    let leader = caller.get_leader();
    if !PROCESS_GROUP_MANAGER.create_session(&leader) {
        return Err(SysError::EPERM);
    }
    #[cfg(feature = "field_trace")]
    crate::println!(
        "[PGRP_TRACE] op=setsid caller={} pid={} pgid={} sid={}",
        caller.tid(),
        pid,
        leader.pgid(),
        leader.sid(),
    );
    Ok(visible_pid as isize)
}
/// long syscall(SYS_clone3, struct clone_args *cl_args, size_t size);
/// glibc 未给 clone3() 提供 wrapper，因此必须经由 syscall(2) 调用。
pub async fn sys_clone3(cl_args_ptr: usize, size: usize) -> SysResult {
    // 结构体大小做上下界把关：过大 E2BIG、过小 EINVAL —— 必须先于读结构体，
    // 校验顺序为 E2BIG → EINVAL(size) → EFAULT(read)，与原实现一致。
    // 把上界、下界两道闸折进一个按序求值的 match：先判 >PAGE_SIZE，再判 <VER0。
    match size {
        s if s > PAGE_SIZE => return Err(SysError::E2BIG),
        s if s < CLONE_ARGS_SIZE_VER0 => return Err(SysError::EINVAL),
        _ => {}
    }
    // ★[LTP clone302] 只读用户声明的 size 字节(不足处补零),不要恒读 size_of::<CloneArgs>()。
    //   原 read_val::<CloneArgs>() 定长读完整结构,在 LTP 的 64B guarded buffer 上越界访问 →
    //   误报 EFAULT,吞掉了本该返回的 EINVAL(sighand-no-VM / thread-no-sighand / fs-newns /
    //   invalid signal / zero-stack-size / invalid-stack 六例全挂)。正常调用方缓冲区 >= size,
    //   读满后补零、语义不变;'extra size'(size 越界1字节)仍在读到守卫字节时正确 EFAULT。
    let mut args: CloneArgs = unsafe { core::mem::zeroed() };
    let copy_len = size.min(core::mem::size_of::<CloneArgs>());
    {
        let src = reader_slice::<u8>(cl_args_ptr, copy_len)?;
        let bytes = src.to_ref();
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                &mut args as *mut CloneArgs as *mut u8,
                copy_len,
            );
        }
    }
    if size > core::mem::size_of::<CloneArgs>() {
        let extension = reader_slice::<u8>(
            cl_args_ptr
                .checked_add(core::mem::size_of::<CloneArgs>())
                .ok_or(SysError::EFAULT)?,
            size - core::mem::size_of::<CloneArgs>(),
        )?;
        if extension.to_ref().iter().any(|&byte| byte != 0) {
            return Err(SysError::E2BIG);
        }
    }
    // ★[LTP clone302] Linux clone3 参数合法性:非法 flag 组合 / 越界 exit_signal /
    //   stack 与 stack_size 不一致 → EINVAL(先于 fork)。只拦截明确非法的组合,
    //   合法 clone3/clone 调用不命中任何一条,照走原逻辑,零回归。
    const CLONE_NEWNS: u64 = 0x0002_0000;
    const CLONE_INTO_CGROUP: u64 = CloneFlags::INTO_CGROUP.bits();
    const CSIGNAL: u64 = 0x0000_00ff;
    let f = args.flags;
    let bad_args =
        // clone3 keeps the termination signal in exit_signal, never in flags.
        (f & CSIGNAL != 0)
        // CLONE_SIGHAND 必须与 CLONE_VM 同置
        || (f & CloneFlags::SIGHAND.bits() != 0 && f & CloneFlags::VM.bits() == 0)
        // CLONE_THREAD 必须与 CLONE_SIGHAND 同置
        || (f & CloneFlags::THREAD.bits() != 0 && f & CloneFlags::SIGHAND.bits() == 0)
        // CLONE_NEWNS 与 CLONE_FS 互斥
        || (f & CLONE_NEWNS != 0 && f & CloneFlags::FS.bits() != 0)
        // exit_signal 必须落在有效信号范围(<= CSIGNAL)
        || (args.exit_signal & !CSIGNAL != 0)
        || args.exit_signal > crate::signal::SIGRTMAX as u64
        // stack 与 stack_size 必须同为 0 或同非 0
        || ((args.stack == 0) != (args.stack_size == 0))
        || (f & CLONE_INTO_CGROUP == 0 && args.cgroup != 0)
        || (f & CloneFlags::PIDFD.bits() != 0
            && f
                & (CloneFlags::THREAD | CloneFlags::PARENT_SETTID | CloneFlags::DETACHED).bits()
                != 0);
    if bad_args {
        return Err(SysError::EINVAL);
    }
    if f & CLONE_INTO_CGROUP != 0 {
        // RyOS has namespace-visible cgroup identity but no cgroupfs object
        // fd/accounting migration backend.  Do not claim the placement was
        // applied merely because the flag is understood.
        return Err(SysError::EOPNOTSUPP);
    }
    if args.set_tid_size != 0 {
        // Requested PID installation requires namespace-aware PID allocation
        // and CAP_CHECKPOINT_RESTORE checks, neither of which may be emulated
        // by silently accepting the array.
        return Err(SysError::EOPNOTSUPP);
    }
    // ★[LTP utsname04] 非特权进程(euid!=0)创建新命名空间(CLONE_NEWNS/UTS/IPC/PID/NET/CGROUP)
    //   需 CAP_SYS_ADMIN,否则 EPERM(CLONE_NEWUSER 例外,不在掩码内)。utsname04 先 setresuid(nobody)
    //   再 clone(CLONE_NEWUTS) 期望 EPERM;现状 NEWUTS 是合法 flag,fork 成功返子 pid → TFAIL。
    //   utsname03 以 root(euid=0)同样 CLONE_NEWUTS 且期望成功,euid 门控确保其不受影响。
    const CLONE_NEW_NS_MASK: u64 = 0x0002_0000  // NEWNS
        | 0x0200_0000  // NEWCGROUP
        | 0x0400_0000  // NEWUTS
        | 0x0800_0000  // NEWIPC
        | 0x2000_0000  // NEWPID
        | 0x4000_0000; // NEWNET
    if f & CLONE_NEW_NS_MASK != 0
        && f & CloneFlags::NEWUSER.bits() == 0
        && current_task().unwrap().euid() != 0
    {
        return Err(SysError::EPERM);
    }
    // ★[LTP clone302] CLONE_PIDFD 要求把 pidfd 写回 args.pidfd 指向的用户 int：
    //   置位时先探测该地址可写,不可写 → EFAULT(先于 fork)。LTP 'invalid pidfd' 用例
    //   传入 guarded bad addr 期望 EFAULT;现状 CLONE_PIDFD 是合法 flag,fork 直接成功返子 pid → TFAIL。
    //   合法调用方给出可写指针，子任务创建后会分配稳定 pidfd 并写回该位置。
    if f & CloneFlags::PIDFD.bits() != 0 {
        writer_slice::<i32>(args.pidfd, 1)?;
    }
    // 栈以最低地址 + 大小推出栈顶交给 sys_clone
    let stack_top = VirtAddr::from(
        args.stack
            .checked_add(args.stack_size)
            .ok_or(SysError::EOVERFLOW)?,
    );
    let ptid_addr = VirtAddr::from(if f & CloneFlags::PIDFD.bits() != 0 {
        args.pidfd
    } else {
        args.parent_tid
    });
    let tls_addr = VirtAddr::from(args.tls);
    let ctid_addr = VirtAddr::from(args.child_tid);
    #[cfg(target_arch = "riscv64")]
    let child_pid = sys_clone(
        args.flags | args.exit_signal,
        stack_top,
        ptid_addr,
        tls_addr,
        ctid_addr,
    )
    .await?;
    #[cfg(target_arch = "loongarch64")]
    let child_pid = sys_clone(
        args.flags | args.exit_signal,
        stack_top,
        ptid_addr,
        ctid_addr,
        tls_addr,
    )
    .await?;
    Ok(child_pid)
}

// 各字段含义：
//   flags：       新进程的标志位。除 CSIGNAL 与 CLONE_DETACHED 外其余均合法。
//   pidfd：       若设置 CLONE_PIDFD，则在此返回一个 pidfd。
//   child_tid：   若设置 CLONE_CHILD_SETTID，子进程的 TID 会写入子进程内存。
//   parent_tid：  若设置 CLONE_PARENT_SETTID，子进程的 TID 会写入父进程内存。
//   exit_signal： 子进程退出时发给父进程的信号。
//   stack：       指定子进程栈的位置。注意 stack 应指向最低地址，栈方向由内核决定，
//                 并据 stack_size 适当设置。
//   stack_size：  子进程栈的大小。
//   tls：         若设置 CLONE_SETTLS，则将 tls 描述符设为该值。
//   set_tid：     指向一个 *pid_t 数组，数组大小由 set_tid_size 指定。该数组用于为新建
//                 进程挑选 PID/TID：首元素对应最内层 PID 命名空间的 PID，其余元素依次对应
//                 上一级父 PID 命名空间。若数组条目少于当前嵌套的 PID 命名空间数，则仅设置
//                 相应命名空间内的 PID。
//   set_tid_size：set_tid 所指数组的大小，不得超过内核对嵌套 PID 命名空间数量的上限。
//   cgroup：      若指定 CLONE_INTO_CGROUP，则将其设为该 cgroup 的文件描述符。
/// 供 clone3() 使用的 clone_args 结构
/// struct clone_args —— clone3 系统调用的参数
// ★[借鉴·Chronix] 下 21 行沿用自 Chronix:os/src/syscall/process.rs
#[derive(Debug, Copy, Clone)]
#[repr(C)]
struct CloneArgs {
    pub flags: u64,
    pub pidfd: usize,
    pub child_tid: usize,
    pub parent_tid: usize,
    pub exit_signal: u64,
    pub stack: usize,
    pub stack_size: usize,
    pub tls: usize,
    pub set_tid: usize,
    pub set_tid_size: usize,
    pub cgroup: u64,
}
const _: () = assert!(core::mem::size_of::<CloneArgs>() == 88);

const CLONE_ARGS_SIZE_VER0: usize = 64;
const _CLONE_ARGS_SIZE_VER1: usize = 80; /* 第二个公开版本结构体的大小 */
const _CLONE_ARGS_SIZE_VER2: usize = 88; /* 第三个公开版本结构体的大小 */
