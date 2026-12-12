//! 调度 / 优先级 / CPU 亲和相关系统调用。
//!
//! 用户内存的探测与编组一律走 [`super::uaccess`] 收敛层（writer/reader/
//! read_val/write_val），故本文件主体只表达业务与 errno 顺序，不再手写
//! `current_task → lock vm_space → UserMutPtr::ensure_*` 的样板链。

use core::sync::atomic::Ordering;

use super::uaccess::{read_val, reader_slice, write_val, writer};
use super::{SysError, SysResult};
use crate::sync::mutex::SpinNoIrqLock;
use crate::task::{
    current_task,
    manager::{PROCESS_GROUP_MANAGER, TASK_MANAGER},
    task::{CpuMask, TaskBlock},
};
use crate::timer::ffi::TimeSpec;
use alloc::sync::Arc;

// ─── 本文件内部小工具（仅供本文件 handler 复用，不改变任何对外行为）───

/// 解析 syscall 的目标任务：pid==0 取调用者自身，否则按 tid 查表，查不到为 ESRCH。
fn resolve_target(caller: &Arc<TaskBlock>, pid: usize) -> Result<Arc<TaskBlock>, SysError> {
    match pid {
        0 => Ok(caller.clone()),
        tid => TASK_MANAGER
            .get_task(caller.resolve_namespace_pid(tid).ok_or(SysError::ESRCH)?)
            .ok_or(SysError::ESRCH),
    }
}

/// 当前平台上「全部 CPU 允许」的位掩码（bit i = 核 i）。
fn all_cpus_mask() -> usize {
    let count = crate::mm::nr_cpus().min(usize::BITS as usize);
    if count == usize::BITS as usize {
        usize::MAX
    } else {
        (1usize << count) - 1
    }
}

/// 把候选优先级钳制到 [MIN_PRIORITY, MAX_PRIORITY] 闭区间。
fn clamp_priority(candidate: i32) -> i32 {
    candidate.clamp(MIN_PRIORITY, MAX_PRIORITY)
}

/// 内核存储的优先级 → getpriority 语义的 nice 值（2*NZERO - prio）。
fn nice_value(priority: i32) -> isize {
    (2 * NZERO - priority) as isize
}

/// 枚举指定 ruid 名下所有 leader 任务。
fn user_leaders(target_uid: usize) -> impl Iterator<Item = Arc<TaskBlock>> {
    TASK_MANAGER
        .tasks_group()
        .into_iter()
        .filter(move |t| t.is_leader() && t.ruid() as usize == target_uid)
}

/// 给一个 leader 的整个线程组统一写入 `new_priority`。
fn apply_priority(leader: &Arc<TaskBlock>, new_priority: i32) {
    leader.with_thread_group(|tg| {
        tg.iter()
            .for_each(|thread| thread.set_priority(new_priority));
    });
}

/// 取目标进程组内全部 leader（弱引用升级 + is_leader 过滤），找不到组为 ESRCH。
fn group_leaders(pgid: usize) -> Result<alloc::vec::Vec<Arc<TaskBlock>>, SysError> {
    let group = PROCESS_GROUP_MANAGER
        .get_group(pgid)
        .ok_or(SysError::ESRCH)?;
    Ok(group
        .iter()
        .filter_map(|t| t.upgrade())
        .filter(|t| t.is_leader())
        .collect())
}

/// syscall:
/// sets the CPU affinity mask of the thread whose ID is pid to the value specified by mask.
/// If pid is zero, then the calling process is used.
/// The argument cpusetsize is the length (in bytes) of the data pointed to by mask.
/// Normally this argument would be specified as sizeof(cpu_set_t).
/// (TODO) If the process specified by pid is not currently running on one of the CPUs specified in mask,
/// then that process is migrated to one of the CPUs specified in mask.
pub fn sys_sched_setaffinity(pid: usize, cpusetsize: usize, mask_ptr: usize) -> SysResult {
    log::info!(
        "sys_sched_setaffinity: pid {pid} cpusetsize {cpusetsize} mask {:#x}",
        mask_ptr
    );
    let cur_task = current_task().unwrap().clone();

    // 守卫式：缓冲区不足以容纳一个 CpuMask 时直接拒绝（EINVAL 先于 EFAULT，与原实现一致）。
    if cpusetsize < size_of::<CpuMask>() {
        return Err(SysError::EINVAL);
    }

    let task = resolve_target(&cur_task, pid)?;
    check_sched_target_permission(&cur_task, &task)?;
    // 非 leader 不再阻断（hack the cyclictest）：保持放行行为。
    let _ = task.is_leader();

    // todo: handle when pid is 0 , which means calling processor is used but now we have opened all the processors
    // uaccess::read_val 内部完成「探测可读(EFAULT) + 拷出一个 CpuMask」，与原 ensure_read+to_ref 等价。
    let mask = read_val::<CpuMask>(mask_ptr)?;

    // ★ cpu_allowed 本就是 CPU 位掩码（bit i = 允许核 i）。直接取用户传入的原始位、截到有效核
    //   范围即可支持任意掩码（如 0b11=核0+1），且不再对非 {1,2,4,8,15} 的掩码 panic（旧实现的崩溃点）。
    let full = all_cpus_mask();
    let requested = mask.bits() & full;
    if requested == 0 {
        return Err(SysError::EINVAL);
    }
    // Linux deadline admission is performed for the whole root scheduling
    // domain.  A deadline task may not subsequently escape that admission
    // set by narrowing its affinity mask.
    if task_sched_policy(&task) == SCHED_DEADLINE && requested != full {
        return Err(SysError::EPERM);
    }

    task.set_cpu_allowed(requested);
    #[cfg(feature = "smp")]
    {
        let running_cpu = task.processor_id();
        if !task.allows_cpu(running_cpu) {
            task.wake();
            if running_cpu < crate::mm::nr_cpus() {
                crate::smp::ipi::send_ipi(running_cpu, crate::smp::ipi::IpiKind::Resched, 0, 0);
            }
        }
    }
    Ok(0)
}

/// syscall: sched_getaffinity
/// sets the CPU affinity mask of the process whose ID is pid to the value specified by mask.
/// If pid is zero, then the calling process is used.
/// The argument cpusetsize is the length (in bytes) of the data pointed to by mask.
/// Normally this argument would be specified as sizeof(cpu_set_t).
/// On success, the raw sched_getaffinity() system call returns
/// the size (in bytes) of the cpumask_t data type
/// that is used internally by the kernel to represent the CPU set bit mask.
pub fn sys_sched_getaffinity(pid: usize, cpusetusize: usize, mask_ptr: usize) -> SysResult {
    log::info!(
        "sys_sched_getaffinity pid {pid} cpusetsize {cpusetusize} mask {:#x}",
        mask_ptr
    );

    // errno 顺序与原实现一致：先探测可写(EFAULT)，再做 size 校验(EINVAL)，最后查任务(ESRCH)。
    // uaccess::writer 只在建立句柄时探测、并不持有 vm_space 锁，故可先拿句柄、最后再 write。
    let out = writer::<CpuMask>(mask_ptr)?;

    if cpusetusize < size_of::<CpuMask>() {
        return Err(SysError::EINVAL);
    }

    let cur_task = current_task().unwrap().clone();
    let task = resolve_target(&cur_task, pid)?;
    // ★ 直接由存储的位掩码构造 CpuMask（截断到已定义位），对任意掩码都能回报、不再 panic。
    let real_full = all_cpus_mask();
    let allowed = task.cpu_allowed() & real_full;
    let cpu_mask = CpuMask::from_bits_truncate(allowed);
    log::info!("cpu mask {:?}", cpu_mask);
    out.write(cpu_mask);
    Ok(size_of::<CpuMask>() as isize)
}
const SCHED_OTHER: usize = 0;
const SCHED_FIFO: usize = 1;
const SCHED_RR: usize = 2;
const SCHED_BATCH: usize = 3;
const SCHED_IDLE: usize = 5;
const SCHED_DEADLINE: usize = 6;
const SCHED_RESET_ON_FORK: usize = 0x4000_0000;
const SCHED_FLAG_RESET_ON_FORK: u64 = 0x01;
const RT_PRIORITY_MIN: i32 = 1;
const RT_PRIORITY_MAX: i32 = 99;
const DEADLINE_MIN_NS: u64 = 1024;
const DEADLINE_UTIL_SCALE: u64 = 1_000_000_000;
// Match Linux's root-domain bandwidth reserve: at most 95% of each CPU may
// be admitted as deadline bandwidth, leaving capacity for RT and fair work.
const DEADLINE_CAPACITY_PPB_PER_CPU: u64 = 950_000_000;
static DEADLINE_ADMITTED_PPB: SpinNoIrqLock<u64> = SpinNoIrqLock::new(0);

#[derive(Clone, Copy)]
#[repr(C)]
struct SchedParam {
    sched_priority: i32,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct SchedAttr {
    size: u32,
    sched_policy: u32,
    sched_flags: u64,
    sched_nice: i32,
    sched_priority: u32,
    sched_runtime: u64,
    sched_deadline: u64,
    sched_period: u64,
}

const SCHED_ATTR_SIZE: usize = size_of::<SchedAttr>();
const _: () = assert!(SCHED_ATTR_SIZE == 48);

fn validate_sched_request(policy: usize, priority: i32) -> Result<(), SysError> {
    match policy {
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE if priority == 0 => Ok(()),
        SCHED_FIFO | SCHED_RR if (RT_PRIORITY_MIN..=RT_PRIORITY_MAX).contains(&priority) => Ok(()),
        // SCHED_DEADLINE is configured only through sched_setattr(), whose
        // ABI carries runtime/deadline/period.  sched_setscheduler() has no
        // way to provide those parameters.
        SCHED_DEADLINE => Err(SysError::EINVAL),
        _ => Err(SysError::EINVAL),
    }
}

fn task_sched_policy(task: &TaskBlock) -> usize {
    task.sched_policy() as usize
}

fn deadline_utilization_ppb(runtime_ns: u64, period_ns: u64) -> u64 {
    (((runtime_ns as u128) * DEADLINE_UTIL_SCALE as u128 + period_ns as u128 - 1)
        / period_ns as u128) as u64
}

fn reserve_deadline_bandwidth(
    task: &TaskBlock,
    runtime_ns: u64,
    period_ns: u64,
) -> Result<u64, SysError> {
    let new_share = deadline_utilization_ppb(runtime_ns, period_ns);
    let old_share = task.deadline_utilization_ppb();
    let capacity = DEADLINE_CAPACITY_PPB_PER_CPU.saturating_mul(crate::mm::nr_cpus() as u64);
    let mut admitted = DEADLINE_ADMITTED_PPB.lock();
    let candidate = admitted.saturating_sub(old_share).saturating_add(new_share);
    if candidate > capacity {
        return Err(SysError::EBUSY);
    }
    *admitted = candidate;
    Ok(new_share)
}

pub(crate) fn release_deadline_bandwidth(share_ppb: u64) {
    let mut admitted = DEADLINE_ADMITTED_PPB.lock();
    assert!(
        *admitted >= share_ppb,
        "deadline admission accounting underflow"
    );
    *admitted -= share_ppb;
}

fn apply_sched_request(task: &TaskBlock, policy: usize, priority: i32, reset_on_fork: bool) {
    let old_deadline_share = task.take_deadline_utilization_ppb();
    if old_deadline_share != 0 {
        release_deadline_bandwidth(old_deadline_share);
    }
    task.clear_deadline();
    task.set_sched_policy(policy as u8);
    task.set_rt_priority(priority as u8);
    task.set_sched_reset_on_fork(reset_on_fork);
    #[cfg(feature = "smp")]
    {
        let cpu = task.processor_id();
        task.wake();
        if cpu < crate::mm::nr_cpus()
            && cpu != crate::processor::processor::current_processor().id()
        {
            crate::smp::ipi::send_ipi(cpu, crate::smp::ipi::IpiKind::Resched, 0, 0);
        }
    }
}

fn apply_deadline_request(
    task: &TaskBlock,
    runtime_ns: u64,
    relative_deadline_ns: u64,
    period_ns: u64,
    reset_on_fork: bool,
) -> Result<(), SysError> {
    let admitted_share = reserve_deadline_bandwidth(task, runtime_ns, period_ns)?;
    task.configure_deadline(runtime_ns, relative_deadline_ns, period_ns, admitted_share);
    task.set_rt_priority(0);
    task.set_sched_reset_on_fork(reset_on_fork);
    // Release publishes the fully initialized CBS state to enqueue paths.
    task.set_sched_policy(SCHED_DEADLINE as u8);
    #[cfg(feature = "smp")]
    {
        let cpu = task.processor_id();
        task.wake();
        if cpu < crate::mm::nr_cpus()
            && cpu != crate::processor::processor::current_processor().id()
        {
            crate::smp::ipi::send_ipi(cpu, crate::smp::ipi::IpiKind::Resched, 0, 0);
        }
    }
    Ok(())
}

fn check_sched_target_permission(
    caller: &Arc<TaskBlock>,
    target: &Arc<TaskBlock>,
) -> Result<(), SysError> {
    if caller.euid() == 0 || caller.has_capability(crate::task::cap::CapSet::SysNice) {
        return Ok(());
    }
    if caller.euid() == target.euid() || caller.euid() == target.ruid() {
        Ok(())
    } else {
        Err(SysError::EPERM)
    }
}

fn check_realtime_permission(
    caller: &Arc<TaskBlock>,
    policy: usize,
    priority: i32,
) -> Result<(), SysError> {
    if !matches!(policy, SCHED_FIFO | SCHED_RR) {
        return Ok(());
    }
    if caller.euid() == 0 || caller.has_capability(crate::task::cap::CapSet::SysNice) {
        return Ok(());
    }
    let limit =
        crate::syscall::misc::task_rlimit(caller, crate::syscall::misc::Resource::RTPRIO).rlim_cur;
    if priority as usize > limit {
        Err(SysError::EPERM)
    } else {
        Ok(())
    }
}

fn check_policy_transition_permission(
    caller: &Arc<TaskBlock>,
    target: &Arc<TaskBlock>,
    policy: usize,
    reset_on_fork: bool,
) -> Result<(), SysError> {
    if caller.euid() == 0 || caller.has_capability(crate::task::cap::CapSet::SysNice) {
        return Ok(());
    }
    // reset-on-fork is a privilege containment promise.  Once installed, an
    // unprivileged task may preserve it but cannot clear it.
    if target.sched_reset_on_fork() && !reset_on_fork {
        return Err(SysError::EPERM);
    }
    // Entering SCHED_IDLE is an unprivileged downgrade; leaving it is a
    // priority elevation and therefore requires CAP_SYS_NICE.
    if task_sched_policy(target) == SCHED_IDLE && policy != SCHED_IDLE {
        return Err(SysError::EPERM);
    }
    // Linux currently reserves SCHED_DEADLINE admission to CAP_SYS_NICE.
    if policy == SCHED_DEADLINE {
        return Err(SysError::EPERM);
    }
    Ok(())
}

pub fn sys_sched_setscheduler(pid: usize, policy: usize, param: usize) -> SysResult {
    let cur_task = current_task().unwrap().clone();
    let target_task = resolve_target(&cur_task, pid)?;
    check_sched_target_permission(&cur_task, &target_task)?;
    let reset_on_fork = policy & SCHED_RESET_ON_FORK != 0;
    let policy = policy & !SCHED_RESET_ON_FORK;
    let sched_prio = read_val::<SchedParam>(param)?.sched_priority;
    #[cfg(feature = "field_trace")]
    crate::println!(
        "[SCHED_TRACE setscheduler] caller={} target={} raw_pid={} policy={} priority={} reset_on_fork={}",
        cur_task.tid(),
        target_task.tid(),
        pid,
        policy,
        sched_prio,
        reset_on_fork
    );
    validate_sched_request(policy, sched_prio)?;
    check_policy_transition_permission(&cur_task, &target_task, policy, reset_on_fork)?;
    check_realtime_permission(&cur_task, policy, sched_prio)?;
    apply_sched_request(&target_task, policy, sched_prio, reset_on_fork);
    Ok(0)
}

pub fn sys_sched_getscheduler(pid: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    let target = resolve_target(&caller, pid)?;
    let policy = task_sched_policy(&target)
        | usize::from(target.sched_reset_on_fork()) * SCHED_RESET_ON_FORK;
    #[cfg(feature = "field_trace")]
    crate::println!(
        "[SCHED_TRACE getscheduler] caller={} target={} raw_pid={} policy={}",
        caller.tid(),
        target.tid(),
        pid,
        policy
    );
    Ok(policy as isize)
}

pub fn sys_sched_getparam(pid: usize, param: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    let target = resolve_target(&caller, pid)?;
    let priority = target.rt_priority() as i32;
    #[cfg(feature = "field_trace")]
    crate::println!(
        "[SCHED_TRACE getparam] caller={} target={} raw_pid={} priority={} out={:#x}",
        caller.tid(),
        target.tid(),
        pid,
        priority,
        param
    );
    write_val(
        param,
        SchedParam {
            sched_priority: priority,
        },
    )?;
    Ok(0)
}

pub fn sys_sched_setparam(pid: usize, param: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    let target = resolve_target(&caller, pid)?;
    check_sched_target_permission(&caller, &target)?;
    let priority = read_val::<SchedParam>(param)?.sched_priority;
    let policy = task_sched_policy(&target);
    validate_sched_request(policy, priority)?;
    check_policy_transition_permission(&caller, &target, policy, target.sched_reset_on_fork())?;
    check_realtime_permission(&caller, policy, priority)?;
    apply_sched_request(&target, policy, priority, target.sched_reset_on_fork());
    Ok(0)
}

pub fn sys_sched_get_priority_max(policy: usize) -> SysResult {
    match policy {
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => Ok(0),
        SCHED_FIFO | SCHED_RR => Ok(RT_PRIORITY_MAX as isize),
        _ => Err(SysError::EINVAL),
    }
}

pub fn sys_sched_get_priority_min(policy: usize) -> SysResult {
    match policy {
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => Ok(0),
        SCHED_FIFO | SCHED_RR => Ok(RT_PRIORITY_MIN as isize),
        _ => Err(SysError::EINVAL),
    }
}

pub fn sys_sched_rr_get_interval(pid: usize, interval: usize) -> SysResult {
    let caller = current_task().unwrap().clone();
    let target = resolve_target(&caller, pid)?;
    let quantum = if task_sched_policy(&target) == SCHED_RR {
        TimeSpec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        }
    } else {
        TimeSpec::default()
    };
    write_val(interval, quantum)?;
    Ok(0)
}

pub fn sys_sched_setattr(pid: usize, attr_ptr: usize, flags: usize) -> SysResult {
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let declared_size = read_val::<u32>(attr_ptr)? as usize;
    if declared_size < SCHED_ATTR_SIZE || declared_size > 4096 {
        return Err(SysError::E2BIG);
    }
    if declared_size > SCHED_ATTR_SIZE {
        let extension =
            reader_slice::<u8>(attr_ptr + SCHED_ATTR_SIZE, declared_size - SCHED_ATTR_SIZE)?;
        if extension.to_ref().iter().any(|byte| *byte != 0) {
            return Err(SysError::E2BIG);
        }
    }
    let attr = read_val::<SchedAttr>(attr_ptr)?;
    if attr.sched_flags & !SCHED_FLAG_RESET_ON_FORK != 0 {
        return Err(SysError::EINVAL);
    }
    let policy = attr.sched_policy as usize;
    let priority = attr.sched_priority as i32;
    if policy != SCHED_DEADLINE {
        validate_sched_request(policy, priority)?;
    } else if priority != 0 {
        return Err(SysError::EINVAL);
    }
    if !(MIN_PRIORITY - NZERO..=MAX_PRIORITY - NZERO).contains(&attr.sched_nice) {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().unwrap().clone();
    let target = resolve_target(&caller, pid)?;
    check_sched_target_permission(&caller, &target)?;
    check_policy_transition_permission(
        &caller,
        &target,
        policy,
        attr.sched_flags & SCHED_FLAG_RESET_ON_FORK != 0,
    )?;
    let reset_on_fork = attr.sched_flags & SCHED_FLAG_RESET_ON_FORK != 0;
    if policy == SCHED_DEADLINE {
        let period = if attr.sched_period == 0 {
            attr.sched_deadline
        } else {
            attr.sched_period
        };
        if attr.sched_runtime < DEADLINE_MIN_NS
            || attr.sched_deadline < DEADLINE_MIN_NS
            || period < DEADLINE_MIN_NS
            || attr.sched_runtime >= (1u64 << 63)
            || attr.sched_deadline >= (1u64 << 63)
            || period >= (1u64 << 63)
            || attr.sched_runtime > attr.sched_deadline
            || attr.sched_deadline > period
        {
            return Err(SysError::EINVAL);
        }
        if target.cpu_allowed() & all_cpus_mask() != all_cpus_mask() {
            return Err(SysError::EPERM);
        }
        apply_deadline_request(
            &target,
            attr.sched_runtime,
            attr.sched_deadline,
            period,
            reset_on_fork,
        )?;
    } else {
        check_realtime_permission(&caller, policy, priority)?;
        apply_sched_request(&target, policy, priority, reset_on_fork);
    }
    if matches!(policy, SCHED_OTHER | SCHED_BATCH) {
        target.set_priority(NZERO + attr.sched_nice);
    }
    Ok(0)
}

pub fn sys_sched_getattr(pid: usize, attr_ptr: usize, size: usize, flags: usize) -> SysResult {
    if flags != 0 || size < SCHED_ATTR_SIZE || size > 4096 {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().unwrap().clone();
    let target = resolve_target(&caller, pid)?;
    let policy = task_sched_policy(&target);
    let (deadline_runtime, deadline_relative, deadline_period) = target.deadline_params();
    write_val(
        attr_ptr,
        SchedAttr {
            size: SCHED_ATTR_SIZE as u32,
            sched_policy: policy as u32,
            sched_flags: if target.sched_reset_on_fork() {
                SCHED_FLAG_RESET_ON_FORK
            } else {
                0
            },
            sched_nice: if matches!(policy, SCHED_OTHER | SCHED_BATCH) {
                target.priority().load(Ordering::Acquire) - NZERO
            } else {
                0
            },
            sched_priority: target.rt_priority() as u32,
            sched_runtime: if policy == SCHED_DEADLINE {
                deadline_runtime
            } else {
                0
            },
            sched_deadline: if policy == SCHED_DEADLINE {
                deadline_relative
            } else {
                0
            },
            sched_period: if policy == SCHED_DEADLINE {
                deadline_period
            } else {
                0
            },
        },
    )?;
    Ok(0)
}

const PRIO_PROCESS: usize = 0;
const PRIO_PGRP: usize = 1;
const PRIO_USER: usize = 2;
const MIN_PRIORITY: i32 = 0;
const MAX_PRIORITY: i32 = 39;
const NZERO: i32 = 20;
///
// ★[LTP setpriority02] 非特权(euid!=0)调用者的权限闸门:
//   EPERM —— 目标进程 ruid 与调用者 euid/ruid 均不同(改别人的进程);
//   EACCES —— 试图把 nice 调低(提高优先级,new_priority < 当前存储优先级)。
//   root(euid==0)一律放行,保 setpriority01(needs_root,可降到 nice -20)不回归。
fn check_setpriority_perm(
    caller: &Arc<TaskBlock>,
    target: &Arc<TaskBlock>,
    new_priority: i32,
) -> Result<(), SysError> {
    if caller.euid() == 0 {
        return Ok(());
    }
    let towner = target.ruid();
    // 目标属于别的用户 → EPERM(先于 EACCES,与 Linux 顺序一致)。
    if caller.euid() != towner && caller.ruid() != towner {
        return Err(SysError::EPERM);
    }
    // 非特权提升优先级(降 nice)→ EACCES。
    if new_priority < target.priority().load(Ordering::SeqCst) {
        return Err(SysError::EACCES);
    }
    Ok(())
}
pub fn sys_set_priority(which: usize, who: usize, process_priority: i32) -> SysResult {
    let task = current_task().unwrap().clone();
    let new_priority = clamp_priority(NZERO + process_priority);

    match which {
        PRIO_PROCESS => {
            let target_task = match who == 0 || who == task.namespace_pid() {
                true => task.clone(),
                false => TASK_MANAGER
                    .get_task(task.resolve_namespace_pid(who).ok_or(SysError::ESRCH)?)
                    .ok_or(SysError::ESRCH)?,
            };
            // ★[LTP setpriority02] 改优先级前做权限校验(EPERM/EACCES)。
            check_setpriority_perm(&task, &target_task, new_priority)?;
            // PRIO_PROCESS 保留逐线程日志（与原行为一致：每个线程打一行）。
            target_task.with_thread_group(|tg| {
                tg.iter().for_each(|thread| {
                    log::info!("now new priority is {}", new_priority);
                    thread.set_priority(new_priority);
                });
            });
            Ok(0)
        }
        PRIO_PGRP => {
            let target_pgid = if who == 0 {
                task.pgid()
            } else {
                task.resolve_namespace_pid(who).ok_or(SysError::ESRCH)?
            };
            let leaders = group_leaders(target_pgid)?;
            // ★[LTP setpriority02] 组内任一目标不允许即整体失败(EPERM/EACCES)。
            for leader in &leaders {
                check_setpriority_perm(&task, leader, new_priority)?;
            }
            leaders
                .into_iter()
                .for_each(|leader| apply_priority(&leader, new_priority));
            Ok(0)
        }
        PRIO_USER => {
            let target_uid = if who == 0 { task.ruid() as usize } else { who };
            let mut matched = false;
            for leader in user_leaders(target_uid) {
                matched = true;
                apply_priority(&leader, new_priority);
            }
            if matched {
                Ok(0)
            } else {
                Err(SysError::ESRCH)
            }
        }
        _ => {
            log::warn!("[sys_set_priority] invalid which value");
            Err(SysError::EINVAL)
        }
    }
}

///
pub fn sys_get_priority(which: usize, who: usize) -> SysResult {
    let task = current_task().unwrap().clone();
    match which {
        PRIO_PROCESS => {
            let target_task = match who == 0 || who == task.namespace_pid() {
                true => task,
                false => TASK_MANAGER
                    .get_task(task.resolve_namespace_pid(who).ok_or(SysError::ESRCH)?)
                    .ok_or(SysError::ESRCH)?,
            };
            let priority = target_task.priority().load(Ordering::SeqCst);
            Ok(nice_value(priority))
        }
        PRIO_PGRP => {
            let target_pgid = if who == 0 {
                task.pgid()
            } else {
                task.resolve_namespace_pid(who).ok_or(SysError::ESRCH)?
            };
            let mut min_priority = MAX_PRIORITY;
            let mut matched = false;
            for leader in group_leaders(target_pgid)? {
                matched = true;
                let priority = leader.priority().load(Ordering::SeqCst);
                log::info!("priority is {}", priority);
                min_priority = min_priority.min(priority);
                log::info!("min_priority is {}", min_priority);
            }
            match matched {
                true => Ok(nice_value(min_priority)),
                false => Err(SysError::ESRCH),
            }
        }
        PRIO_USER => {
            let target_uid = if who == 0 { task.ruid() as usize } else { who };
            let mut min_priority = MAX_PRIORITY;
            let mut matched = false;
            for leader in user_leaders(target_uid) {
                matched = true;
                let priority = leader.priority().load(Ordering::SeqCst);
                min_priority = min_priority.min(priority);
            }
            match matched {
                true => Ok(nice_value(min_priority)),
                false => Err(SysError::ESRCH),
            }
        }
        _ => {
            log::warn!("[sys_set_priority] invalid which value");
            Err(SysError::EINVAL)
        }
    }
}

pub fn sys_getcpu(cpu_ptr: usize, node_ptr: usize) -> SysResult {
    use hal::instruction::{Instruction, InstructionHal};
    let cpu = Instruction::get_tp() as u32;
    // ★[onsite·W28] cpu/node 均为可选 out 参数,NULL 时跳过写入 —— glibc sched_getcpu() 常以
    //   node=NULL 调用,原实现无条件 write_val(NULL) → EFAULT。NULL 判空后只写非空指针。
    if cpu_ptr != 0 {
        write_val::<u32>(cpu_ptr, cpu)?;
    }
    if node_ptr != 0 {
        write_val::<u32>(node_ptr, 0)?;
    }
    Ok(0)
}
