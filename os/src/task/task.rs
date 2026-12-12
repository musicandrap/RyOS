//! 任务控制块 [`TaskBlock`] 的具体实现代码。
//!
#![allow(missing_docs)]

use super::fs::FdTable;
use super::manager::{PROCESS_GROUP_MANAGER, TASK_MANAGER};
use super::{schedule, tid_alloc, INITPROC};
use crate::fs::devfs::{loop_dev::cleanup_loop_device_on_task_exit, tty::TTY};
use crate::fs::vfs::{Dentry, DCACHE};
use crate::fs::{vfs::File, Stdin, Stdout};
use crate::mm::vm::{self, MemAccessKind, UserAddrSpaceOps};
use crate::mm::{
    copy_out_str, translate_uva_checked, UserAddrSpace, UserMutPtr, UserReadPtr, UserScalarPtr,
    KVMSPACE,
};
use crate::processor::context::{EnvContext, SumGuard};
use crate::processor::processor::{current_processor, PROCESSORS};
use crate::signal::{
    KSignalAct, SigAltStack, SigInfo, SigSet, SignalState, SIGCHLD, SIGKILL, SIGSTOP,
};
use crate::sync::mutex::spin_mutex::MutexGuard;
use crate::sync::mutex::{MutexSupport, SpinNoIrq, SpinNoIrqLock, SpinSmpLock, SpinSmpRwLock};
use crate::sync::UPSafeCell;
use crate::syscall::futex::{
    futex_pi_owner_died, futex_wake_key, FutexHashKey, RobustList, RobustListHead,
    FUTEX_OWNER_DIED, FUTEX_TID_MASK, FUTEX_WAITERS,
};
use crate::syscall::process::CloneFlags;
use crate::syscall::SysError;
#[cfg(feature = "smp")]
use crate::task::namespace::CgroupNamespace;
use crate::task::namespace::{
    IpcNamespace, MountNamespace, NetworkNamespace, PidNamespace, UserNamespace,
};
use crate::task::utils::{user_stack_init, AT_EGID, AT_EUID, AT_GID, AT_SECURE, AT_UID};
use crate::task::vfork::VforkDone;
use crate::task::{current_task, INITPROC_PID};
use crate::timer::get_current_time_duration;
use crate::timer::recoder::TimeRecorder;
use crate::timer::timer::{ITimer, PosixTimerRegistry};
use crate::utils::{suspend_forever, ForceSend};
use alloc::collections::btree_map::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use alloc::{fmt, format, task, vec};
use hal::addr::{PhysAddrHal, PhysPageNum, PhysPageNumHal, VirtAddr, VirtAddrHal, VirtPageNumHal};
use hal::constant::{Constant, ConstantsHal};
use hal::instruction::{Instruction, InstructionHal};
use hal::pagetable::PageTableHal;
use hal::println;
use hal::trap::{TrapContext, TrapContextHal};
use xmas_elf::reader::Reader;
// ★[借鉴·Chronix] 下 20 行沿用自 Chronix:os/src/task/task.rs
use super::tid::{PGid, Pid, Tid, TidAddress, TidHandle};
use crate::{
    generate_atomic_accessors, generate_option_with_methods, generate_state_methods,
    generate_upsafecell_accessors, generate_with_methods,
};
use alloc::slice;
use alloc::{string::String, vec::*};
use core::any::Any;
use core::arch::global_asm;
use core::ops::Deref;
use core::ptr::{null, null_mut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8};
use core::time::Duration;
use core::{
    cell::RefMut,
    ops::DerefMut,
    ptr::slice_from_raw_parts_mut,
    sync::atomic::{AtomicI32, AtomicUsize, Ordering},
    task::Waker,
};
use hal::signal::*;
use log::*;
use virtio_drivers::PAGE_SIZE;

#[cfg(feature = "cagentdiag")]
static CAGENTDIAG_EXIT_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 为 Arc<Spin> 起一个简短的类型别名。
/// ★ SMP：这里用的是 SpinSmpLock —— 它在自旋等锁的间隙允许临时放开中断去干别的活；
///   而在单核构建中，SpinSmpLock 退化成与 SpinNoIrqLock 等同，编译出来的二进制毫无差别。
pub type Shared<T> = Arc<SpinSmpLock<T>>;

/// 用户地址空间专用的共享锁。VMA/PTE 修改仍取写锁，已驻留
/// 页的 uaccess 元数据校验可在同一进程的多个线程间并行。
pub type UserVmSpace = Arc<SpinSmpRwLock<UserAddrSpace>>;

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum VmProfile {
    Mmap = 0,
    Munmap,
    Mprotect,
    Brk,
    ForkCow,
    UserFault,
    KernelFault,
    FutexKey,
    Other,
}

/// perfdiag：`perf::record_vmlock` 的站点编号。
///
/// 只有 8 个槽（`perf::VM_LOCK_SITES`），按「本轮要回答的问题」分配：
/// 缺页 / mmap / mprotect / munmap / brk / uaccess / futex / 其它。
/// `ForkCow`、`KernelFault` 与页表切换慢路径并入 [`OTHER`]——它们的调用频度
/// 比缺页低两个数量级，单开一槽只会挤掉真正的热点。
#[cfg(feature = "perfdiag")]
pub(crate) mod vmlock_site {
    /// 用户缺页：`trap` 层的 `VmProfile::UserFault`，本轮写锁的主要持有者。
    pub const FAULT: usize = 0;
    pub const MMAP: usize = 1;
    pub const MPROTECT: usize = 2;
    pub const MUNMAP: usize = 3;
    pub const BRK: usize = 4;
    /// 纯读取用：`with_vm_space` / `get_user_token` 这类 uaccess 元数据校验。
    pub const UACCESS: usize = 5;
    pub const FUTEX: usize = 6;
    /// ForkCow / KernelFault / Other / `switch_page_table` 首次激活慢路径。
    pub const OTHER: usize = 7;
}

/// 把调用方自报的 [`VmProfile`] 折叠到 [`vmlock_site`] 的 8 个槽位。
#[cfg(feature = "perfdiag")]
#[inline(always)]
fn vmlock_site_of(profile: VmProfile) -> usize {
    match profile {
        VmProfile::UserFault => vmlock_site::FAULT,
        VmProfile::Mmap => vmlock_site::MMAP,
        VmProfile::Mprotect => vmlock_site::MPROTECT,
        VmProfile::Munmap => vmlock_site::MUNMAP,
        VmProfile::Brk => vmlock_site::BRK,
        VmProfile::FutexKey => vmlock_site::FUTEX,
        VmProfile::ForkCow | VmProfile::KernelFault | VmProfile::Other => vmlock_site::OTHER,
    }
}

#[cfg(feature = "perfdiag")]
pub struct PerfWaitGuard<'a> {
    task: &'a TaskBlock,
}

#[cfg(feature = "perfdiag")]
impl Drop for PerfWaitGuard<'_> {
    fn drop(&mut self) {
        self.task.perf_wait_end();
    }
}

#[inline]
pub fn new_user_vm_space(space: UserAddrSpace) -> UserVmSpace {
    Arc::new(SpinSmpRwLock::new(space))
}

/// 所有 Zombie 任务共享的只含内核高半映射的空地址空间。
///
/// 退出线程不会再返回用户态；这张根只用于兜住已经入队、随后因
/// lifecycle gate 立即结束的最后一次 poll，以及 `/proc/<pid>/maps`
/// 对 Zombie 的空视图。过去每个退出任务各建一张空根，父进程 reap
/// 时又逐张析构并触发 TLB 回收；hackbench 的 400 个 worker 因而把
/// 一次退出风暴放大成第二轮 400 次根页表分配/释放。静态槽持有一份
/// Arc 到关机，所有 Zombie 只克隆它，不存在逐任务回收事务。
static ZOMBIE_VM_SPACE: SpinNoIrqLock<Option<UserVmSpace>> = SpinNoIrqLock::new(None);

fn shared_zombie_vm_space() -> Option<UserVmSpace> {
    if let Some(space) = ZOMBIE_VM_SPACE.lock().as_ref().cloned() {
        return Some(space);
    }

    // 分配与内核页表快照不能放在全局槽锁内；多个 CPU 首次并发退出
    // 最多各建一个候选，只有胜者进入静态槽，落选的从未激活空根可
    // 安全立即析构。OOM 时仍沿用旧策略：不替换原 mm，等待父进程 reap。
    let candidate = new_user_vm_space(crate::mm::vm::user_space_from_kernel_snapshot()?);
    let mut slot = ZOMBIE_VM_SPACE.lock();
    if slot.is_none() {
        *slot = Some(candidate);
    }
    slot.as_ref().cloned()
}

/// Owned snapshot of a task's current user address space.
///
/// `exec` and terminal `exit_mm` replace the outer `Arc` stored in the TCB.
/// A borrowed handle cannot be made sound merely by making it `!Send`: an
/// async future may retain a hart-local `'static` task reference and the
/// replacement can release the old address space while that handle is still
/// live.  Keeping an owned snapshot makes the lifetime explicit and lets the
/// existing `vm_space_slot` serialize cloning against replacement.
pub struct VmSpaceRef(UserVmSpace);

impl VmSpaceRef {
    /// 取回底层 Arc 的引用（`Arc::ptr_eq` / `Arc::as_ptr` 这类关联函数用）。
    #[inline(always)]
    pub fn as_arc(&self) -> &UserVmSpace {
        &self.0
    }
    /// Return the already-owned snapshot without another reference-count RMW.
    #[inline]
    pub fn into_arc(self) -> UserVmSpace {
        self.0
    }
}

impl Deref for VmSpaceRef {
    type Target = SpinSmpRwLock<UserAddrSpace>;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &**self.as_arc()
    }
}

/// 为 Option<Arc<Spin>> 起一个简短的类型别名。
pub type SharedOption<T> = Option<Arc<SpinSmpLock<T>>>;

/// Per-thread registration installed by `rseq(2)`.
///
/// The userspace control block itself remains user-owned.  The kernel keeps
/// only the immutable registration tuple and the last CPU published to it;
/// every return to userspace revalidates the mapping before touching it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RseqRegistration {
    pub addr: usize,
    pub len: usize,
    pub signature: u32,
    pub last_cpu: Option<usize>,
    pub abort_pending: bool,
}

/// Architecture-neutral bookkeeping for one in-flight ptrace instruction
/// step. LoongArch uses only `source_pc`; RISC-V additionally saves the
/// temporary software breakpoint so every cancellation path can restore the
/// exact user bytes before the trace relationship changes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PtraceSingleStep {
    pub source_pc: usize,
    pub breakpoint_pc: usize,
    pub breakpoint_pa: usize,
    pub original_instruction: u32,
    pub breakpoint_len: u8,
}

/// Per-thread ptrace ownership.  The weak tracer reference prevents a trace
/// relation from keeping either process alive after normal exit.
#[derive(Default)]
pub(crate) struct PtraceState {
    pub tracer: Option<Weak<TaskBlock>>,
    pub options: usize,
    pub syscall_stops: bool,
    /// PTRACE_SINGLESTEP has been accepted and must be armed only at the final
    /// return-to-user safe point, after an injected signal may have replaced
    /// the saved PC with a signal-handler entry.
    pub single_step_requested: bool,
    /// A syscall-entry stop already represents execution of the trapping
    /// instruction. Resuming with SINGLESTEP completes that one instruction
    /// by running the syscall body and stopping at its exit boundary.
    pub single_step_syscall_exit: bool,
    /// The pending SIGTRAP stop was produced by instruction stepping and must
    /// expose siginfo.si_code=TRAP_TRACE rather than a generic child code.
    pub single_step_report: bool,
    /// Active hardware/software stepping state.
    pub single_step: Option<PtraceSingleStep>,
    /// A cross-CPU request is consumed at the tracee's next user trap
    /// boundary, where changing the saved user context is safe.
    pub stop_requested: Option<usize>,
    /// The pending stop came from an ordinary signal-delivery point rather
    /// than ATTACH/INTERRUPT or a synthetic ptrace event.  In that case
    /// `last_siginfo` already contains the original queued siginfo and must
    /// not be replaced by the generic stop record.
    pub signal_delivery_stop: bool,
    /// One signal selected by PTRACE_CONT/SYSCALL/SINGLESTEP/DETACH for actual
    /// delivery.  The next matching dequeue bypasses ptrace interception;
    /// otherwise an injected signal would immediately stop again forever.
    pub injected_signal: Option<usize>,
    /// Non-zero for a synthetic ptrace event stop (fork/clone/vfork/exec...).
    /// It is encoded in wait status bits 16..23 exactly as Linux does.
    pub stop_event: usize,
    pub event_message: usize,
    pub last_siginfo: Option<SigInfo>,
    pub orig_a0: usize,
    /// `PTRACE_SYSCALL` alternates entry and exit stops.  `false` means the
    /// next syscall boundary is entry, `true` means it is exit.
    pub syscall_stop_is_exit: bool,
    /// Last reported syscall-stop kind: 0=none, 1=entry, 2=exit, 3=seccomp.
    pub last_syscall_stop: u8,
    /// `SECCOMP_RET_DATA` captured for PTRACE_GET_SYSCALL_INFO.
    pub last_seccomp_ret_data: u32,
    /// True only while this task is in a ptrace-stop.  Unlike the generic
    /// stopped task bit, SIGCONT must not clear this state behind the tracer.
    pub ptrace_stopped: bool,
    pub seized: bool,
    /// Exit code held while a PTRACE_EVENT_EXIT stop is visible to the tracer.
    /// The scheduler consumes it only after the tracer resumes the task.
    pub exit_pending: Option<usize>,
}

/// State required by Linux's internal restart_syscall path.  Deadlines are
/// stored in the kernel monotonic clock domain, so time spent stopped by job
/// control is charged exactly once instead of restarting a fresh timeout.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RestartBlock {
    Sleep {
        deadline: Duration,
        rem_ptr: usize,
        write_remaining: bool,
    },
    FutexWait {
        uaddr: usize,
        futex_op: i32,
        val: u32,
        timeout_ptr: usize,
        uaddr2: usize,
        val3: u32,
        /// Deadline in the clock selected by `realtime_clock`; `None` is an
        /// unbounded wait.
        deadline: Option<Duration>,
        realtime_clock: bool,
    },
}

/// 把给定值包成共享对象返回。
pub fn new_shared<T>(data: T) -> Shared<T> {
    Arc::new(SpinSmpLock::new(data))
}
/// 把给定的可选值包成共享的可选对象返回。
pub fn new_shared_option<T>(data: Option<T>) -> SharedOption<T> {
    if let Some(payload) = data {
        Some(Arc::new(SpinSmpLock::new(payload)))
    } else {
        None
    }
}

/// 表示一个任务（进程或线程）。
pub struct TaskBlock {
    // ! 创建后即固定、不再变动的字段
    /// 本任务的唯一标识
    pub tid: TidHandle,
    /// Non-leaders keep the thread-group leader alive for their whole TCB
    /// lifetime.  This is a one-way edge: ThreadSet contains only Weak member
    /// references, so it cannot form an Arc cycle.
    pub leader: Option<Arc<TaskBlock>>,
    /// 本任务自身是否就是线程组的组长
    pub is_leader: bool,
    // ! 仅在自己的执行上下文里改写，且仅当前任务会去访问
    pub trap_context: UPSafeCell<TrapContext>,
    /// 等待事件时挂起本任务、事件就绪后唤醒它所用的 waker。
    /// 首次 poll、跨核信号/futex 唤醒与完成态清理可并发，必须由 SMP 安全锁保护。
    pub waker: SpinNoIrqLock<Option<Waker>>,
    /// 保存线程 ID 的那块地址
    pub tid_address: UPSafeCell<TidAddress>,
    /// 记录本任务时间统计的记录器
    pub time_recorder: SpinNoIrqLock<TimeRecorder>,
    /// 本任务涉及的 futex 列表。
    pub robust: SpinNoIrqLock<UserMutPtr<RobustListHead>>,
    /// Restartable-sequences registration is per-thread and is neither
    /// inherited by clone nor preserved by exec.
    pub(crate) rseq: SpinNoIrqLock<Option<RseqRegistration>>,
    pub(crate) ptrace: SpinNoIrqLock<PtraceState>,
    /// Lock-free negative hint for the overwhelmingly common untraced path.
    /// `false` is authoritative; `true` may be conservatively stale until the
    /// next ptrace boundary cleans up a dead Weak tracer.
    ptrace_active: AtomicBool,
    pub(crate) restart_block: SpinNoIrqLock<Option<RestartBlock>>,
    /// Original mask for sigsuspend/ppoll/pselect/epoll_pwait.  Linux keeps
    /// the temporary mask active through signal selection and stores this
    /// value in the signal frame; rt_sigreturn restores it afterwards.
    pub(crate) saved_wait_sigmask: SpinNoIrqLock<Option<SigSet>>,
    /// ★[真vfork] vfork(CLONE_VFORK)子任务的父挂起完成量。构造后不可变；
    ///   子 execve(换新空间后)或 exit 时幂等 complete() 唤醒挂起的父。其余任务恒 None。
    pub vfork_done: Option<Arc<VforkDone>>,
    // ! 仅本任务自身可写，但允许其他任务读取
    /// 本任务的退出码
    pub exit_code: AtomicUsize,
    /// Signal delivered to the parent when this process becomes waitable.
    /// Threads carry zero; process children default to SIGCHLD and clone(2)/
    /// clone3(2) may replace it before the child is made runnable.
    exit_signal: AtomicUsize,
    /// 尚未被 wait4/waitpid 消费的非终止状态：停止编码或 0xffff（继续）。
    /// 只在进程组长上发布，0 表示当前没有待报告事件。
    wait_status: AtomicUsize,
    /// Per-thread software perf counters.  Process-wide readers aggregate
    /// these over the live thread group; inherited events additionally walk
    /// the child-process tree in perf_event.rs.
    perf_context_switches: AtomicU64,
    perf_cpu_migrations: AtomicU64,
    perf_page_faults: AtomicU64,
    perf_major_faults: AtomicU64,
    perf_last_cpu: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_exec_class: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_exec_start: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_exec_user_base_ns: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_exec_kernel_base_ns: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_wait_started: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_wait_woken: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_wait_reason: AtomicUsize,
    #[cfg(feature = "perfdiag")]
    perf_wait_pending: AtomicBool,
    /// 本任务运行的那个 ELF 文件
    pub elf: Shared<Option<Arc<dyn File>>>,
    /// NUL-separated argument vector exposed through `/proc/<pid>/cmdline`.
    /// Threads share it; fork snapshots it; a successful exec replaces it.
    cmdline: Shared<Vec<u8>>,
    /// Set only after this process has committed an exec since its most recent
    /// fork.  Threads share the flag; a forked process starts clear.  Job
    /// control uses it to enforce setpgid's parent-before-child-exec window.
    execed_since_fork: Arc<AtomicBool>,
    #[allow(unused)]
    /// 用户栈起始地址，建线程时会用到
    pub base_size: AtomicUsize,
    /// 本任务当前所处的状态
    /// 运行状态是单字节独立状态机，读写不与其他字段做复合修改。
    /// 旧 SpinNoIrqLock 使每个 syscall/trap 的三个 lifecycle_gate 都要反复
    /// 关/恢复中断；AtomicU8 以 Release/Acquire 发布终态数据，且并发
    /// stop/continue/exit 仍与旧锁一样由最后一次状态写入决定。
    pub task_status: AtomicU8,
    // ! 本任务以及其他任务都可能写入
    /// 本任务的用户态虚拟地址空间
    vm_space: UPSafeCell<UserVmSpace>,
    /// 保护 vm_space 外层 Arc 的克隆与替换。内部地址空间由其自身的 SpinSmpRwLock 保护；
    /// 读者只在此锁下克隆 Arc，随后即可在锁外进行较长的页表操作。
    vm_space_slot: SpinNoIrqLock<()>,
    /// 指向父任务
    pub parent: Shared<Option<Weak<TaskBlock>>>,
    /// 所有子任务的集合
    pub children: Shared<BTreeMap<Pid, Arc<TaskBlock>>>,
    /// 本任务的文件描述符表
    pub fd_table: SpinNoIrqLock<Shared<FdTable>>,
    /// Process-wide resource limits. Threads share the table; fork copies it.
    pub rlimits: Shared<[crate::syscall::misc::RLimit; 16]>,
    /// Process-wide resident-set high-water mark in pages. Threads share the
    /// counter; a forked process starts at the resident size inherited by COW.
    peak_rss_pages: Arc<AtomicUsize>,
    /// Largest resident-set high-water mark among children already reaped by
    /// this process, used by `getrusage(RUSAGE_CHILDREN)`.
    children_peak_rss_pages: Arc<AtomicUsize>,
    /// 本任务所属的线程组
    pub thread_group: Shared<ThreadSet>,
    /// 所属进程组的 id
    pub pgid: Shared<PGid>,
    /// 所属会话的 id；同一线程组共享，fork 子进程继承数值快照。
    pub sid: Shared<Pid>,
    /// 通过信号管理器集中处理本任务的全部信号
    pub sig_manager: Shared<SignalState>,
    /// Lock-free negative hint for the common no-signal return path. `false`
    /// is authoritative; a stale `true` only takes the original locked path.
    signal_pending_hint: AtomicBool,
    /// 处理信号期间指向用户上下文 ucontext 的指针。
    pub sig_ucontext_ptr: AtomicUsize,
    /// Per-thread alternate signal stack configuration.  Keeping it in the
    /// TCB gives fork/clone/exec/exit an explicit lifetime and avoids a global
    /// tid-keyed side table surviving task destruction or tid reuse.
    sigaltstack: SpinNoIrqLock<SigAltStack>,
    /// CAgent 退出链专项取证：本线程是否实际接收过 SIGTERM。
    ///
    /// 仅诊断构建存在。它把“服务端已进入 SIGTERM 用户处理函数”与随后
    /// `exit_group` / `do_exit` 的生命周期事件串成同一条线程级因果链，
    /// 避免固定大小的全局 syscall 追踪表因 tid 槽冲突把陈旧的 syscall 94
    /// 误认成当前现场。正式评分构建完全不含该字段与读写。
    #[cfg(feature = "cagentdiag")]
    pub cagentdiag_term_seen: AtomicBool,
    /// 当前工作目录所对应的 dentry
    pub cwd: SpinNoIrqLock<Shared<Arc<dyn Dentry>>>,
    /// Per-`fs_struct` pathname root used by chroot; unlike a mount namespace
    /// root, changing it must not affect unrelated processes sharing mounts.
    pub fs_root: SpinNoIrqLock<Shared<Arc<dyn Dentry>>>,
    /// Mount lookup view shared by ordinary fork/thread clones.  A new mount
    /// namespace replaces this Arc with a deep snapshot of the mount table.
    pub mount_ns: SpinNoIrqLock<Shared<MountNamespace>>,
    /// UTS identity shared by ordinary fork/thread clones.
    pub uts_ns: SpinNoIrqLock<Shared<crate::syscall::misc::UtsManager>>,
    /// SysV/POSIX IPC name and object visibility domain.
    ipc_ns: SpinNoIrqLock<Arc<IpcNamespace>>,
    /// Network object visibility domain.  A freshly created namespace starts
    /// without access to the host-backed IP device; AF_UNIX remains usable in
    /// its own isolated address registry.
    net_ns: SpinNoIrqLock<Arc<NetworkNamespace>>,
    /// Credential/capability ownership domain.
    user_ns: SpinNoIrqLock<Arc<UserNamespace>>,
    /// Namespace in which this task is visible and the namespace selected for
    /// future children.  They differ after unshare/setns(CLONE_NEWPID).
    pid_ns: SpinNoIrqLock<Arc<PidNamespace>>,
    pid_ns_for_children: SpinNoIrqLock<Arc<PidNamespace>>,
    /// Visible cgroup-tree root; task resource accounting remains attached to
    /// `cgroup` and is intentionally not moved by CLONE_NEWCGROUP.
    #[cfg(feature = "smp")]
    cgroup_ns: SpinNoIrqLock<Arc<CgroupNamespace>>,
    /// 本任务的间隔（interval）定时器。
    pub itimers: Shared<[ITimer; 3]>,
    /// Process-wide POSIX timer namespace.  Every CLONE_THREAD member shares
    /// this Arc; a forked process receives a fresh empty registry.
    pub posix_timers: Shared<PosixTimerRegistry>,
    /// [3.4] 虚拟运行时间（依权重累计的运行纳秒数）：local 就绪队列拿它当排序键，从而在每个核上实现按权重的公平调度。
    /// 它取代了 osr 原先使用的 PELT sche_entity；仅在 SMP 构建下生效。
    #[cfg(feature = "smp")]
    pub vruntime: core::sync::atomic::AtomicU64,
    /// [5.x] 所属资源隔离组：任务一律归属某个 cgroup，fork 时从父任务继承 cgroup（含 CPU 加权 vruntime
    /// 与带宽配额）。默认归入 ROOT_CGROUP（不加任何限制，零回归）。仅 SMP 下用（单核无 cgroup 概念，统一等权公平）。
    #[cfg(feature = "smp")]
    pub cgroup: alloc::sync::Arc<crate::cgroup::Cgroup>,
    /// [5.4] 本进程的 PID 名额记在哪个 cgroup 上（= fork 时父任务的 cgroup）。仅 leader（新进程）有值；
    /// 线程与 initproc 为 None（不单独占 PID 名额）。消亡时据此 uncharge_pid，与 try_charge_pid RAII 配对。仅 SMP。
    #[cfg(feature = "smp")]
    pub pid_charged_to: Option<alloc::sync::Arc<crate::cgroup::Cgroup>>,
    /// [5.5] 本任务已向其 cgroup 记账的【缺页 owned 物理页数】（匿名/COW/私有文件写所分配的私有页）。
    /// 缺页时 +1（current_task 计费到 self.cgroup），exec 重建地址空间时归还并清零，TCB Drop 时归还。
    /// 单线程进程精确；多线程共享地址空间时为近似（各线程记各自缺页，线程退出即还，略偏松）。仅 SMP。
    #[cfg(feature = "smp")]
    pub mem_charged: AtomicUsize,
    /// 实时优先级：取 0 即普通任务，1~99 为实时优先级。SMP 调度器
    /// 使用它排队；单核也保留该 ABI 状态，供 sched_getparam 正确回报。
    pub rt_priority: core::sync::atomic::AtomicU8,
    /// rt-mutex PI 的瞬时捐赠，不改动用户可见的基础调度参数。
    pi_rt_priority: core::sync::atomic::AtomicU8,
    /// 捐赠后的 nice+20；`i32::MAX` 表示当前没有普通优先级捐赠。
    pi_nice_priority: AtomicI32,
    /// Per-thread Linux scheduling policy (OTHER/FIFO/RR/BATCH/IDLE/DEADLINE).
    pub sched_policy: core::sync::atomic::AtomicU8,
    /// SCHED_RESET_ON_FORK is a one-generation promise: the parent retains
    /// it, while every newly cloned task receives a sanitized policy/nice and
    /// never inherits the flag itself.
    pub sched_reset_on_fork: AtomicBool,
    /// SCHED_DEADLINE/CBS parameters and live state, all in nanoseconds.
    /// The configuration is published before `sched_policy` becomes
    /// DEADLINE; thereafter the task future is the sole writer of remaining
    /// runtime and the enqueue closure only advances an expired period.
    pub deadline_runtime_ns: AtomicU64,
    pub deadline_relative_ns: AtomicU64,
    pub deadline_period_ns: AtomicU64,
    pub deadline_remaining_ns: AtomicU64,
    pub deadline_absolute_ns: AtomicU64,
    pub deadline_replenish_ns: AtomicU64,
    /// Admission share in parts per billion.  This is also the RAII token
    /// returned to the root-domain admission controller when the TCB dies.
    pub deadline_utilization_ppb: AtomicU64,
    /// ★ SMP-safe：exec 触发的跨核终止标志。由执行 exec 的那个核负责置位，目标线程则在自己核的 trap 流程中读取它，
    /// 以此避开跨核访问 UPSafeCell 所带来的数据竞争。仅 SMP 下使用。
    #[cfg(feature = "smp")]
    pub pending_exit: AtomicBool,
    /// `do_exit` 的单次所有权闸门。
    ///
    /// RunState::Zombie 只能在全部清理完成后发布；在任务已经从 ThreadSet
    /// 摘除、但尚未发布 Zombie 的窗口，另一条 fatal-signal/exit 路径仍可能
    /// 再次进入。第一个调用者独占退出事务，禁止重复扣减 alive 或摘除成员。
    exit_started: AtomicBool,
    /// 同一线程组共享的 exec/clone 串行门。exec 关闭入口并等待构造中的线程登记完成后，
    /// 才枚举并终止兄弟，避免“已复制旧 VM、尚未进入 thread_group”的新线程漏过提交屏障。
    #[cfg(feature = "smp")]
    exec_gate: Arc<ExecGate>,
    /// ★[fork 饿死修复] 新生标志：任务【首次】被调度入队前为 true。fork 出的子任务尚未在任何核跑过、
    /// 无缓存亲和，首次入队应【可被偷】(stealable)，让空闲核兜底捞起，避免被硬钉在繁忙核 local 队列饿死
    /// (iozone-t / lmbench 多进程在忙核上互等的根因)。调度闭包首次取用即清零，此后回归正常(唤醒/让出
    /// 仍按缓存亲和入 non-stealable)，故不动既有 net 等热路径行为。仅 SMP。
    #[cfg(feature = "smp")]
    pub fresh_spawn: AtomicBool,
    /// 本任务缓存架构页表根 token，服务 `switch_page_table` 的无锁快路径：
    /// RV 保存 satp，LA 保存 PGDL 与 ASID 的 packed 值。exec 换页表时
    /// RV 清空 packed token，LA 清空缓存代数，下一次切入回退到加锁慢路重算。
    #[cfg(feature = "smp")]
    pub satp_cache: AtomicUsize,
    #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
    pub satp_cache_gen: core::sync::atomic::AtomicU64,
    #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
    pub la_asid_cache_gen: core::sync::atomic::AtomicU64,
    /// 本任务被准许运行在哪些 cpu 上
    pub cpu_allowed: AtomicUsize,
    /// 本任务当前处于哪个处理器
    pub processor_id: AtomicUsize,
    /// 本任务的优先级
    pub priority: AtomicI32,
    pub ruid: AtomicI32,
    pub euid: AtomicI32,
    pub suid: AtomicI32,
    pub rgid: AtomicI32,
    pub egid: AtomicI32,
    pub sgid: AtomicI32,
    /// Supplementary groups are a process credential: threads share them,
    /// fork snapshots them, and exec preserves them.
    pub supplementary_groups: Shared<Vec<u32>>,
    /// Filesystem credentials are separate from the effective credentials.
    /// Permission checks and inode ownership use these two values; signal and
    /// process-identity checks continue to use euid/egid.
    pub fsuid: AtomicI32,
    pub fsgid: AtomicI32,
    /// Per-thread Linux capability sets.  Linux currently defines 41 bits, so
    /// one u64 preserves the complete v3 userspace ABI without allocation.
    pub cap_effective: AtomicU64,
    pub cap_permitted: AtomicU64,
    pub cap_inheritable: AtomicU64,
    /// `PR_SET_KEEPCAPS`: preserve the permitted set while all root UIDs are
    /// dropped. The bit is inherited by clone/fork and cleared by exec.
    pub keep_capabilities: AtomicBool,
    /// Linux personality word and I/O priority value are inherited by clone.
    pub personality: AtomicU32,
    pub ioprio: AtomicU32,
    pub timerslack_ns: AtomicUsize,
    pub timerslack_default_ns: AtomicUsize,
    pub pdeathsig: AtomicU32,
    /// P2a：SECCOMP 模式缓存 —— 改用 AtomicU32 缓存，免去每次进系统调用入口都要走一遍
    /// SpinNoIrqLock 加 BTreeMap 查表的代价。
    pub seccomp_mode: AtomicU32,
    /// Once set, privilege gains across exec and unprivileged seccomp filter
    /// installation remain disabled for this task and all descendants.
    pub no_new_privs: AtomicBool,
    /// Verified classic-BPF seccomp programs.  Each thread owns its chain;
    /// fork/clone copy the immutable programs, while SECCOMP_FILTER_FLAG_TSYNC
    /// explicitly publishes a new program to every member of the group.
    pub seccomp_filters: SpinNoIrqLock<Vec<Arc<crate::syscall::seccomp::SeccompFilter>>>,
    /// Per-thread Landlock domain.  Every clone inherits an immutable snapshot,
    /// later restrict_self() calls only append to the calling thread, and exec
    /// preserves the resulting restrictions.
    pub landlock_domain: SpinNoIrqLock<Vec<Arc<crate::syscall::landlock::LandlockLayer>>>,
    /// membarrier registrations belong to the address space: threads share
    /// them, while a new process receives an inherited snapshot.
    pub membarrier_state: Arc<AtomicU32>,
    /// File creation mask.  CLONE_FS and threads share it; fork receives an
    /// independent snapshot, matching Linux fs_struct semantics.
    pub umask: Arc<AtomicU32>,
}

static PI_BOOSTED_TASKS: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "smp")]
struct PidChargeGuard(Option<Arc<crate::cgroup::Cgroup>>);

#[cfg(feature = "smp")]
impl PidChargeGuard {
    fn take(&mut self) -> Option<Arc<crate::cgroup::Cgroup>> {
        self.0.take()
    }
}

#[cfg(feature = "smp")]
impl Drop for PidChargeGuard {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            group.uncharge_pid();
        }
    }
}

/// 容纳同一进程下所有线程的集合。
pub struct ThreadSet {
    members: BTreeMap<Tid, Weak<TaskBlock>>,
    alive: usize,
    /// Number of members that have consumed their `alive` slot but have not
    /// finished `mm_release`, address-space detachment, and Zombie publication.
    ///
    /// `alive == 0` alone is not a reap barrier: concurrent `exit_group`
    /// recipients can decrement it in one order and finish cleanup in another.
    /// The parent may observe `Ready` only after this counter also reaches zero.
    exit_cleanup_inflight: usize,
    /// Number of SMP members that have started `do_exit` but whose user future
    /// has not yet completed its terminal scheduler switch-out.
    ///
    /// Resource cleanup and scheduler detachment are separate lifecycle
    /// boundaries.  Publishing `Ready` after cleanup alone lets a waiter reap
    /// the address space while the last hart is still restoring interrupts
    /// from that address space.  The final waiter-visible transition therefore
    /// also requires this counter to reach zero.
    #[cfg(feature = "smp")]
    scheduler_exit_inflight: usize,
    /// The unique member that observes `alive == 0` performs process-wide
    /// cleanup.  Reap publication additionally requires that transaction to
    /// have completed.
    process_cleanup_done: bool,
    pub group_exiting: bool,
    pub group_exit_code: usize,
    /// The parent may reap the process only after the last exiting thread has
    /// finished process-wide cleanup.  `alive == 0` alone is too early: it is
    /// published at the beginning of `do_exit`, while that thread still needs
    /// the leader, children and shared file table.
    reap_state: ReapState,
}

/// Process-wide wait/reap ownership.  The child thread-group lock protects all
/// transitions, so at most one concurrent waiter can own a zombie process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReapState {
    Exiting,
    Ready,
    Claimed,
    Reaped,
}

#[cfg(feature = "smp")]
struct ExecGate {
    state: SpinNoIrqLock<ExecGateState>,
}

#[cfg(feature = "smp")]
struct ExecGateState {
    closed: bool,
    group_exiting: bool,
    clone_inflight: usize,
}

#[cfg(feature = "smp")]
impl ExecGate {
    fn new() -> Self {
        Self {
            state: SpinNoIrqLock::new(ExecGateState {
                closed: false,
                group_exiting: false,
                clone_inflight: 0,
            }),
        }
    }

    /// admission 的检查与计数必须在同一把锁下线性化；两个独立原子在 RV/LA
    /// 弱内存序下无法排除 exec 与 clone 同时漏看对方的 store-buffering 结果。
    fn enter_clone(self: &Arc<Self>) -> Result<CloneTicket, SysError> {
        let mut state = self.state.lock();
        if state.closed || state.group_exiting {
            return Err(SysError::EAGAIN);
        }
        state.clone_inflight += 1;
        Ok(CloneTicket { gate: self.clone() })
    }

    fn begin_exec(&self) -> Result<ExecGateGuard<'_>, SysError> {
        let mut state = self.state.lock();
        if state.closed || state.group_exiting {
            return Err(SysError::EAGAIN);
        }
        state.closed = true;
        Ok(ExecGateGuard { gate: self })
    }

    /// Permanently close CLONE_THREAD admission before group member
    /// enumeration.  Registration is separately linearized by the ThreadSet
    /// lock: a constructor that pushes first is enumerated, while one that
    /// reaches `try_push` after group exit is rejected with EAGAIN.
    fn begin_group_exit(&self) {
        let mut state = self.state.lock();
        state.group_exiting = true;
        state.closed = true;
    }

    fn clone_inflight(&self) -> usize {
        self.state.lock().clone_inflight
    }
}

#[cfg(feature = "smp")]
pub(crate) struct CloneTicket {
    gate: Arc<ExecGate>,
}

#[cfg(feature = "smp")]
impl Drop for CloneTicket {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock();
        debug_assert!(state.clone_inflight != 0);
        state.clone_inflight -= 1;
    }
}

#[cfg(feature = "smp")]
struct ExecGateGuard<'a> {
    gate: &'a ExecGate,
}

#[cfg(feature = "smp")]
impl Drop for ExecGateGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock();
        state.closed = state.group_exiting;
    }
}

impl ThreadSet {
    /// 创建一个空的线程组。
    pub fn new() -> Self {
        Self {
            members: BTreeMap::new(),
            alive: 0,
            exit_cleanup_inflight: 0,
            #[cfg(feature = "smp")]
            scheduler_exit_inflight: 0,
            process_cleanup_done: false,
            group_exiting: false,
            group_exit_code: 0,
            reap_state: ReapState::Exiting,
        }
    }
    /// 给出组内当前的线程总数。
    pub fn len(&self) -> usize {
        self.members.len()
    }
    /// cagentdiag 的只读状态码：0=Exiting, 1=Ready, 2=Claimed, 3=Reaped。
    /// 不向普通内核暴露内部枚举，也不允许诊断代码修改回收状态。
    #[cfg(feature = "cagentdiag")]
    pub fn reap_state_code(&self) -> u8 {
        match self.reap_state {
            ReapState::Exiting => 0,
            ReapState::Ready => 1,
            ReapState::Claimed => 2,
            ReapState::Reaped => 3,
        }
    }
    /// 把一个任务添加到组里。
    pub fn push(&mut self, member: Arc<TaskBlock>) {
        assert!(
            !self.group_exiting && self.reap_state == ReapState::Exiting,
            "[ThreadSet::push] tid {} into exiting group",
            member.tid(),
        );
        self.push_admitted(member);
    }
    /// Register a newly constructed clone under the same lock that serializes
    /// `do_group_exit` member enumeration.
    ///
    /// Losing this race is a recoverable clone admission failure, not an
    /// internal invariant violation: a caller may legally enter clone just
    /// before another thread starts exit_group.  If registration wins first,
    /// exit_group will enumerate and signal the child; if exit_group wins
    /// first, registration returns EAGAIN and the unstarted TCB is dropped.
    pub fn try_push(&mut self, member: Arc<TaskBlock>) -> Result<(), SysError> {
        if self.group_exiting || self.reap_state != ReapState::Exiting {
            return Err(SysError::EAGAIN);
        }
        self.push_admitted(member);
        Ok(())
    }
    fn push_admitted(&mut self, member: Arc<TaskBlock>) {
        let counts_as_alive = matches!(member.is_zombie(), false);
        assert!(
            !self.members.contains_key(&member.tid()),
            "[ThreadSet::push] duplicate tid {}",
            member.tid(),
        );
        self.alive += counts_as_alive as usize;
        self.members.insert(member.tid(), Arc::downgrade(&member));
        assert!(
            self.alive <= self.members.len(),
            "[ThreadSet::push] alive {} > members {}",
            self.alive,
            self.members.len(),
        );
    }
    /// 把一个任务从组里删除。
    pub fn remove(&mut self, member: &TaskBlock) {
        let counts_as_alive = matches!(member.is_zombie(), false);
        if counts_as_alive {
            assert!(
                self.alive != 0,
                "[ThreadSet::remove] live tid {} with alive=0",
                member.tid(),
            );
            self.alive -= 1;
        }
        assert!(
            self.members.remove(&member.tid()).is_some(),
            "[ThreadSet::remove] missing tid {}",
            member.tid(),
        );
        assert!(
            self.alive <= self.members.len(),
            "[ThreadSet::remove] alive {} > members {}",
            self.alive,
            self.members.len(),
        );
    }
    /// Remove a non-final thread after `do_exit` has already decremented
    /// `alive`, but before its scheduler-visible Zombie store.
    ///
    /// The ordinary `remove` derives liveness from the task state and therefore
    /// must not be used in this narrow interval: doing so would subtract the
    /// same thread twice.  Keeping this as a separate, asserted operation makes
    /// the accounting transition explicit instead of weakening `remove`.
    pub fn remove_already_not_alive(&mut self, member: &TaskBlock) {
        assert!(
            !member.is_leader(),
            "[ThreadSet::remove_already_not_alive] leader tid {}",
            member.tid(),
        );
        assert!(
            self.members.remove(&member.tid()).is_some(),
            "[ThreadSet::remove_already_not_alive] missing tid {}",
            member.tid(),
        );
        assert!(
            self.alive <= self.members.len(),
            "[ThreadSet::remove_already_not_alive] alive {} > members {}",
            self.alive,
            self.members.len(),
        );
    }
    pub fn add_alive(&mut self, delta: usize) {
        match self.alive + delta > self.members.len() {
            true => panic!("[ThreadSet::add_alive] alive > len"),
            false => self.alive += delta,
        }
    }
    /// Start one member's unique exit transaction.
    ///
    /// The returned bit elects the unique process-cleanup owner.  It says only
    /// that this caller consumed the final live slot; other members may still
    /// be inside their already-started exit transactions.
    pub fn begin_exit_cleanup(&mut self, tid: Tid) -> bool {
        assert!(
            self.reap_state == ReapState::Exiting,
            "[ThreadSet::begin_exit_cleanup] tid {} after reap state {:?}",
            tid,
            self.reap_state,
        );
        assert!(
            self.alive != 0,
            "[ThreadSet::begin_exit_cleanup] tid {} with alive=0 inflight={}",
            tid,
            self.exit_cleanup_inflight,
        );
        assert!(
            self.members.contains_key(&tid),
            "[ThreadSet::begin_exit_cleanup] unregistered tid {} alive={} inflight={}",
            tid,
            self.alive,
            self.exit_cleanup_inflight,
        );
        self.alive -= 1;
        self.exit_cleanup_inflight = self
            .exit_cleanup_inflight
            .checked_add(1)
            .expect("[ThreadSet::begin_exit_cleanup] inflight overflow");
        #[cfg(feature = "smp")]
        {
            self.scheduler_exit_inflight = self
                .scheduler_exit_inflight
                .checked_add(1)
                .expect("[ThreadSet::begin_exit_cleanup] scheduler inflight overflow");
        }
        let process_cleanup_owner = self.alive == 0;
        if process_cleanup_owner {
            assert!(
                !self.process_cleanup_done,
                "[ThreadSet::begin_exit_cleanup] process cleanup already done",
            );
        }
        process_cleanup_owner
    }
    pub fn get_alive(&self) -> usize {
        self.alive
    }
    /// Publish completion of the unique process-wide cleanup transaction.
    pub fn mark_process_cleanup_done(&mut self, tid: Tid) {
        assert_eq!(
            self.alive, 0,
            "[ThreadSet::mark_process_cleanup_done] tid {} while process still has live threads",
            tid,
        );
        assert!(
            !self.process_cleanup_done,
            "[ThreadSet::mark_process_cleanup_done] duplicate owner tid {}",
            tid,
        );
        self.process_cleanup_done = true;
    }
    /// Finish one member's exit transaction.
    ///
    /// On a non-SMP build, exactly one caller receives `true` after closing the
    /// final cleanup.  On SMP, cleanup alone cannot publish `Ready`; the final
    /// terminal scheduler switch-out owns that transition instead.
    pub fn finish_exit_cleanup(&mut self, tid: Tid) -> bool {
        assert!(
            self.exit_cleanup_inflight != 0,
            "[ThreadSet::finish_exit_cleanup] tid {} with inflight=0",
            tid,
        );
        self.exit_cleanup_inflight -= 1;
        if self.alive != 0 || self.exit_cleanup_inflight != 0 {
            return false;
        }
        assert!(
            self.process_cleanup_done,
            "[ThreadSet::finish_exit_cleanup] tid {} closed exits before process cleanup",
            tid,
        );
        self.try_publish_reap_ready(tid, "exit cleanup")
    }

    /// Close one SMP task's terminal scheduler transaction.
    ///
    /// This is called only after `switch_out_current_task` has restored the
    /// kernel root, saved architectural state and returned from interrupt
    /// restoration.  Consequently a parent that observes `Ready` can no longer
    /// race address-space destruction against an exiting hart.
    #[cfg(feature = "smp")]
    pub fn finish_scheduler_exit(&mut self, tid: Tid) -> bool {
        assert!(
            self.scheduler_exit_inflight != 0,
            "[ThreadSet::finish_scheduler_exit] tid {} with scheduler inflight=0",
            tid,
        );
        self.scheduler_exit_inflight -= 1;
        self.try_publish_reap_ready(tid, "scheduler exit")
    }

    fn try_publish_reap_ready(&mut self, tid: Tid, boundary: &'static str) -> bool {
        if self.alive != 0 || self.exit_cleanup_inflight != 0 {
            return false;
        }
        #[cfg(feature = "smp")]
        if self.scheduler_exit_inflight != 0 {
            return false;
        }
        assert!(
            self.process_cleanup_done,
            "[ThreadSet::try_publish_reap_ready] tid {} reached {} before process cleanup",
            tid, boundary,
        );
        assert_eq!(
            self.reap_state,
            ReapState::Exiting,
            "[ThreadSet::try_publish_reap_ready] invalid transition at {}",
            boundary,
        );
        self.reap_state = ReapState::Ready;
        true
    }
    /// Atomically acquire the unique right to report and reap this process.
    pub fn try_claim_reap(&mut self) -> bool {
        if self.reap_state != ReapState::Ready {
            return false;
        }
        self.reap_state = ReapState::Claimed;
        true
    }
    /// A user-copy failure must make the child waitable again.
    pub fn release_reap_claim(&mut self) {
        assert_eq!(
            self.reap_state,
            ReapState::Claimed,
            "[ThreadSet::release_reap_claim] claim ownership lost",
        );
        self.reap_state = ReapState::Ready;
    }
    /// Finish a successful unique reap operation.
    pub fn finish_reap(&mut self) {
        assert_eq!(
            self.reap_state,
            ReapState::Claimed,
            "[ThreadSet::finish_reap] claim ownership lost",
        );
        self.reap_state = ReapState::Reaped;
    }
    /// 给出一个可遍历组内全部任务的迭代器。
    pub fn iter(&self) -> impl Iterator<Item = Arc<TaskBlock>> + '_ {
        self.members
            .values()
            .flat_map(|member_ref| Weak::upgrade(member_ref))
    }

    /// 给出一个可遍历组内每个任务 tid 的迭代器。
    pub fn iter_tid(&self) -> impl Iterator<Item = &Tid> + '_ {
        self.members.iter().map(|(tid, _)| tid)
    }

    pub fn clear(&mut self) {
        assert_eq!(
            self.alive, 0,
            "[ThreadSet::clear] process still has live threads",
        );
        assert_eq!(
            self.exit_cleanup_inflight, 0,
            "[ThreadSet::clear] exit cleanup still in flight",
        );
        #[cfg(feature = "smp")]
        assert_eq!(
            self.scheduler_exit_inflight, 0,
            "[ThreadSet::clear] scheduler exit still in flight",
        );
        assert!(
            self.process_cleanup_done,
            "[ThreadSet::clear] process cleanup not complete",
        );
        self.members.clear();
    }
}

impl Drop for TaskBlock {
    fn drop(&mut self) {
        if self.is_leader {
            crate::syscall::misc::prctl_process_reap(self.tid());
        }
        self.pid_namespace().unregister(self.tid());
        #[cfg(feature = "cagentdiag")]
        hal::println!(
            "[CAGENTDIAG tcb-drop] tid={} cpu={} stage=enter",
            self.tid(),
            Instruction::get_tp(),
        );
        #[cfg(feature = "framediag")]
        crate::mm::diag::tcb_drop();
        // [5.4] PID 上限：归还 fork 时记下的名额（RAII 配对，无论经哪条退出路径 Arc 归零必触发一次）。
        #[cfg(feature = "smp")]
        if let Some(g) = &self.pid_charged_to {
            g.uncharge_pid();
        }
        // [5.5] 内存上限：归还本任务缺页时记下的 owned 物理页名额（与 try_charge_mem RAII 配对）。
        #[cfg(feature = "smp")]
        self.cgroup
            .uncharge_mem(self.mem_charged.load(Ordering::Relaxed));
        let deadline_share = self.deadline_utilization_ppb.swap(0, Ordering::AcqRel);
        if deadline_share != 0 {
            crate::syscall::sche::release_deadline_bandwidth(deadline_share);
        }
        if self.pi_rt_priority.load(Ordering::Relaxed) != 0
            || self.pi_nice_priority.load(Ordering::Relaxed) != i32::MAX
        {
            PI_BOOSTED_TASKS.fetch_sub(1, Ordering::Release);
        }
        #[cfg(feature = "cagentdiag")]
        hal::println!(
            "[CAGENTDIAG tcb-drop] tid={} cpu={} stage=body-end",
            self.tid(),
            Instruction::get_tp(),
        );
    }
}

impl TaskBlock {
    pub fn cmdline_snapshot(&self) -> Vec<u8> {
        self.cmdline.lock().clone()
    }

    generate_upsafecell_accessors!(
        // trap_cx_ppn: PhysPageNum,
        tid_address: TidAddress
    );
    generate_with_methods!(
        time_recorder: TimeRecorder,
        children: BTreeMap<Pid, Arc<TaskBlock>>,
        thread_group: ThreadSet,
        sig_manager: SignalState,
        itimers: [ITimer;3],
        posix_timers: PosixTimerRegistry
    );
    #[inline]
    pub(crate) fn signal_maybe_pending(&self) -> bool {
        self.signal_pending_hint.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn mark_signal_maybe_pending(&self) {
        self.signal_pending_hint.store(true, Ordering::Release);
    }

    /// Publish the exact queue state while the caller holds sig_manager.
    #[inline]
    pub(crate) fn publish_signal_pending_state(&self, state: &SignalState) {
        self.signal_pending_hint
            .store(state.has_pending(), Ordering::Release);
    }

    /// Consume one signal while maintaining the return-to-user negative hint.
    pub(crate) fn dequeue_expected_signal(&self, expected: SigSet) -> Option<SigInfo> {
        let mut state = self.sig_manager.lock();
        let result = state.dequeue_expected_one(expected);
        self.publish_signal_pending_state(&state);
        result
    }
    #[inline]
    pub fn sigaltstack(&self) -> SigAltStack {
        *self.sigaltstack.lock()
    }
    #[inline]
    pub fn set_sigaltstack(&self, stack: SigAltStack) {
        *self.sigaltstack.lock() = stack;
    }
    #[inline]
    pub fn record_peak_rss_pages(&self, pages: usize) {
        self.peak_rss_pages.fetch_max(pages, Ordering::Relaxed);
    }
    #[inline]
    pub fn peak_rss_pages(&self) -> usize {
        self.peak_rss_pages.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn record_reaped_child_peak_rss(&self, pages: usize) {
        self.children_peak_rss_pages
            .fetch_max(pages, Ordering::Relaxed);
    }
    #[inline]
    pub fn reaped_children_peak_rss_pages(&self) -> usize {
        self.children_peak_rss_pages.load(Ordering::Relaxed)
    }
    /// Mark an active restartable sequence for abort before the next return
    /// to userspace. Timer preemption and signal delivery share this bit;
    /// migration is also detected from the last CPU published to userspace.
    #[inline]
    pub(crate) fn rseq_mark_abort(&self) {
        if let Some(registration) = self.rseq.lock().as_mut() {
            registration.abort_pending = true;
        }
    }
    #[inline]
    pub(crate) fn install_restart_block(&self, block: RestartBlock) {
        *self.restart_block.lock() = Some(block);
    }
    #[inline]
    pub(crate) fn take_restart_block(&self) -> Option<RestartBlock> {
        self.restart_block.lock().take()
    }
    #[inline]
    pub(crate) fn has_restart_block(&self) -> bool {
        self.restart_block.lock().is_some()
    }
    #[inline]
    pub(crate) fn clear_restart_block(&self) {
        *self.restart_block.lock() = None;
    }
    #[inline]
    pub(crate) fn arm_wait_sigmask_restore(&self, mask: SigSet) {
        let previous = self.saved_wait_sigmask.lock().replace(mask);
        assert!(
            previous.is_none(),
            "nested temporary signal-mask restoration"
        );
    }
    #[inline]
    pub(crate) fn take_wait_sigmask_restore(&self) -> Option<SigSet> {
        self.saved_wait_sigmask.lock().take()
    }
    #[inline]
    pub(crate) fn clear_wait_sigmask_restore(&self) {
        self.saved_wait_sigmask.lock().take();
    }
    /// [3.4] 读出虚拟运行时间（也就是 local 队列用的排序键）
    #[cfg(feature = "smp")]
    #[inline]
    pub fn get_vruntime(&self) -> u64 {
        self.vruntime.load(Ordering::Relaxed)
    }
    /// [3.4] 将一段运行时长按权重折算后累加到 vruntime 上：dt_ns 经 dt * 1024 / weight 换算得到增量。
    /// 这里的 weight 来自 cgroup.cpu.weight（即该 cgroup 的 CPU 份额）：weight 越大，vruntime 涨得越慢，
    /// 因而在 local 队列里排得越靠前，最终分到更多 CPU。cgroup 权重默认为 1024，对应等权公平（零回归）。仅 SMP。
    #[cfg(feature = "smp")]
    #[inline]
    pub fn add_vruntime(&self, dt_ns: u64) {
        // Linux CFS prio_to_weight for nice -20..19.  `priority` stores
        // nice+20 (0..39), so it indexes this table directly.
        const NICE_WEIGHT: [u32; 40] = [
            88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100,
            4904, 3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172,
            137, 110, 87, 70, 56, 45, 36, 29, 23, 18, 15,
        ];
        let cgroup_share = self.cgroup.cpu.weight.load(Ordering::Relaxed).max(1);
        let policy = self.sched_policy();
        let task_share = if policy == 5 {
            // SCHED_IDLE uses Linux's dedicated idle weight and ignores nice.
            3u64
        } else {
            let index = self.effective_priority().clamp(0, 39) as usize;
            NICE_WEIGHT[index] as u64
        };
        let increment = if cgroup_share == 1024 && task_share == 1024 {
            dt_ns
        } else {
            let numerator = (dt_ns as u128).saturating_mul(1024 * 1024);
            let denominator = (cgroup_share as u128)
                .saturating_mul(task_share as u128)
                .max(1);
            (numerator / denominator).min(u64::MAX as u128) as u64
        };
        // A task future has exactly one poll owner: async-task never runs the
        // same Runnable concurrently, so only that owner advances vruntime.
        // Placement code on other CPUs merely samples it.  An atomic RMW here
        // therefore bought no lost-update protection, yet forced an LL/SC on
        // every userspace poll (and ownership transfer after migration).
        // Publish the single-writer update with ordinary atomic load/store;
        // Relaxed retains the existing heuristic snapshot semantics.
        let current = self.vruntime.load(Ordering::Relaxed);
        self.vruntime
            .store(current.wrapping_add(increment), Ordering::Relaxed);
    }
    /// [R7] 取得实时优先级（调度器据此确定出队顺序及是否抢占）
    pub fn rt_priority(&self) -> u8 {
        self.rt_priority.load(Ordering::Acquire)
    }
    pub(crate) fn effective_rt_priority(&self) -> u8 {
        self.rt_priority()
            .max(self.pi_rt_priority.load(Ordering::Acquire))
    }
    pub(crate) fn effective_priority(&self) -> i32 {
        self.priority
            .load(Ordering::Acquire)
            .min(self.pi_nice_priority.load(Ordering::Acquire))
    }
    pub(crate) fn set_pi_priority(&self, rt: u8, nice: i32) -> bool {
        let old_rt = self.pi_rt_priority.swap(rt, Ordering::AcqRel);
        let old_nice = self.pi_nice_priority.swap(nice, Ordering::AcqRel);
        let old_boosted = old_rt != 0 || old_nice != i32::MAX;
        let new_boosted = rt != 0 || nice != i32::MAX;
        match (old_boosted, new_boosted) {
            (false, true) => {
                PI_BOOSTED_TASKS.fetch_add(1, Ordering::Release);
            }
            (true, false) => {
                PI_BOOSTED_TASKS.fetch_sub(1, Ordering::Release);
            }
            _ => {}
        }
        old_rt != rt || old_nice != nice
    }
    pub(crate) fn has_pi_boost(&self) -> bool {
        self.pi_rt_priority.load(Ordering::Acquire) != 0
            || self.pi_nice_priority.load(Ordering::Acquire) != i32::MAX
    }
    pub(crate) fn pi_boosts_active() -> bool {
        PI_BOOSTED_TASKS.load(Ordering::Acquire) != 0
    }
    /// [R7] 设置实时优先级
    pub fn set_rt_priority(&self, prio: u8) {
        self.rt_priority.store(prio, Ordering::Release);
    }
    pub fn sched_policy(&self) -> u8 {
        self.sched_policy.load(Ordering::Acquire)
    }
    pub fn set_sched_policy(&self, policy: u8) {
        self.sched_policy.store(policy, Ordering::Release);
    }
    pub fn sched_reset_on_fork(&self) -> bool {
        self.sched_reset_on_fork.load(Ordering::Acquire)
    }
    pub fn set_sched_reset_on_fork(&self, enabled: bool) {
        self.sched_reset_on_fork.store(enabled, Ordering::Release);
    }
    #[inline]
    pub fn deadline_utilization_ppb(&self) -> u64 {
        self.deadline_utilization_ppb.load(Ordering::Acquire)
    }
    #[inline]
    pub fn take_deadline_utilization_ppb(&self) -> u64 {
        self.deadline_utilization_ppb.swap(0, Ordering::AcqRel)
    }
    pub fn configure_deadline(
        &self,
        runtime_ns: u64,
        relative_deadline_ns: u64,
        period_ns: u64,
        utilization_ppb: u64,
    ) {
        self.deadline_runtime_ns
            .store(runtime_ns, Ordering::Relaxed);
        self.deadline_relative_ns
            .store(relative_deadline_ns, Ordering::Relaxed);
        self.deadline_period_ns.store(period_ns, Ordering::Relaxed);
        self.deadline_remaining_ns.store(0, Ordering::Relaxed);
        self.deadline_absolute_ns.store(0, Ordering::Relaxed);
        self.deadline_replenish_ns.store(0, Ordering::Relaxed);
        self.deadline_utilization_ppb
            .store(utilization_ppb, Ordering::Release);
    }
    pub fn clear_deadline(&self) {
        self.deadline_runtime_ns.store(0, Ordering::Relaxed);
        self.deadline_relative_ns.store(0, Ordering::Relaxed);
        self.deadline_period_ns.store(0, Ordering::Relaxed);
        self.deadline_remaining_ns.store(0, Ordering::Relaxed);
        self.deadline_absolute_ns.store(0, Ordering::Relaxed);
        self.deadline_replenish_ns.store(0, Ordering::Relaxed);
    }
    #[inline]
    pub fn deadline_params(&self) -> (u64, u64, u64) {
        (
            self.deadline_runtime_ns.load(Ordering::Acquire),
            self.deadline_relative_ns.load(Ordering::Acquire),
            self.deadline_period_ns.load(Ordering::Acquire),
        )
    }
    #[inline]
    pub fn deadline_absolute(&self) -> u64 {
        self.deadline_absolute_ns.load(Ordering::Acquire)
    }
    /// Prepare a CBS entity for enqueue and return
    /// `(absolute_deadline, eligible_at)`.  A blocked-to-runnable wake applies
    /// the CBS density test; a self-requeue merely preserves the current job.
    pub fn prepare_deadline_enqueue(&self, now_ns: u64, blocked_wake: bool) -> (u64, u64) {
        let runtime = self.deadline_runtime_ns.load(Ordering::Acquire);
        let relative = self.deadline_relative_ns.load(Ordering::Relaxed);
        let period = self.deadline_period_ns.load(Ordering::Relaxed);
        debug_assert!(runtime != 0 && runtime <= relative && relative <= period);

        let mut absolute = self.deadline_absolute_ns.load(Ordering::Relaxed);
        let mut remaining = self.deadline_remaining_ns.load(Ordering::Relaxed);
        let expired = absolute == 0 || now_ns >= absolute;
        let density_exceeded = blocked_wake
            && !expired
            && (remaining as u128).saturating_mul(period as u128)
                > (runtime as u128).saturating_mul((absolute - now_ns) as u128);
        if expired || density_exceeded {
            absolute = now_ns.saturating_add(relative);
            remaining = runtime;
            self.deadline_absolute_ns.store(absolute, Ordering::Relaxed);
            self.deadline_remaining_ns
                .store(remaining, Ordering::Relaxed);
            self.deadline_replenish_ns.store(0, Ordering::Relaxed);
        }

        if remaining == 0 {
            let mut replenish = self.deadline_replenish_ns.load(Ordering::Relaxed);
            if replenish == 0 {
                replenish = absolute;
                self.deadline_replenish_ns
                    .store(replenish, Ordering::Relaxed);
            }
            if now_ns >= replenish {
                // Catch up across delayed timer ticks without granting more
                // than one fresh CBS budget at a time.
                while absolute <= now_ns {
                    absolute = absolute.saturating_add(period);
                }
                self.deadline_absolute_ns.store(absolute, Ordering::Relaxed);
                self.deadline_remaining_ns.store(runtime, Ordering::Relaxed);
                self.deadline_replenish_ns.store(0, Ordering::Relaxed);
                return (absolute, now_ns);
            }
            return (absolute, replenish);
        }
        (absolute, now_ns)
    }
    /// Charge one userspace residency interval to the CBS budget.
    pub fn charge_deadline_runtime(&self, ran_ns: u64) {
        if self.sched_policy() != 6 {
            return;
        }
        let remaining = self.deadline_remaining_ns.load(Ordering::Relaxed);
        let next = remaining.saturating_sub(ran_ns);
        self.deadline_remaining_ns.store(next, Ordering::Relaxed);
        if next == 0 {
            let absolute = self.deadline_absolute_ns.load(Ordering::Relaxed);
            self.deadline_replenish_ns
                .store(absolute, Ordering::Release);
        }
    }
    #[inline]
    pub fn capability_sets(&self) -> (u64, u64, u64) {
        (
            self.cap_effective.load(Ordering::Acquire),
            self.cap_permitted.load(Ordering::Acquire),
            self.cap_inheritable.load(Ordering::Acquire),
        )
    }
    #[inline]
    pub fn set_capability_sets(&self, effective: u64, permitted: u64, inheritable: u64) {
        self.cap_permitted.store(permitted, Ordering::Release);
        self.cap_inheritable.store(inheritable, Ordering::Release);
        self.cap_effective.store(effective, Ordering::Release);
    }
    #[inline]
    pub fn keep_capabilities(&self) -> bool {
        self.keep_capabilities.load(Ordering::Acquire)
    }
    #[inline]
    pub fn set_keep_capabilities(&self, keep: bool) {
        self.keep_capabilities.store(keep, Ordering::Release);
    }
    #[inline]
    pub fn has_capability(&self, capability: crate::task::cap::CapSet) -> bool {
        self.cap_effective.load(Ordering::Acquire) & (1u64 << capability as u32) != 0
    }
    pub fn supplementary_groups(&self) -> Vec<u32> {
        self.supplementary_groups.lock().clone()
    }
    pub fn set_supplementary_groups(&self, groups: Vec<u32>) {
        *self.supplementary_groups.lock() = groups;
    }
    #[inline]
    pub fn in_supplementary_group(&self, gid: u32) -> bool {
        self.supplementary_groups
            .lock()
            .iter()
            .any(|&member| member == gid)
    }
    /// ★[fork 饿死修复] 取用并清除"新生"标志：返回是否为首次入队(true 仅首次)。调度闭包据此让
    /// 刚 fork、还没在任何核跑过的子任务首次入队走 stealable，空闲核可兜底捞起，免在忙核 local 饿死。
    #[cfg(feature = "smp")]
    #[inline]
    pub fn take_fresh_spawn(&self) -> bool {
        // This bit is monotonic for the whole task lifetime: construction sets
        // it once and the first schedule consumes it.  The old unconditional
        // swap performed a cache-line-owning RMW on every later preemption,
        // syscall suspension and I/O/futex wake even though the value could
        // never become true again.  A false load is therefore authoritative;
        // a stale true only falls through to the same swap and is harmless.
        if !self.fresh_spawn.load(Ordering::Relaxed) {
            return false;
        }
        self.fresh_spawn.swap(false, Ordering::AcqRel)
    }
    generate_atomic_accessors!(
        exit_code: usize,
        exit_signal: usize,
        sig_ucontext_ptr: usize,
        cpu_allowed: usize,
        processor_id: usize,
        euid: i32,
        ruid: i32,
        suid: i32,
        rgid: i32,
        egid: i32,
        sgid: i32,
        fsuid: i32,
        fsgid: i32,
        personality: u32,
        ioprio: u32,
        timerslack_ns: usize,
        timerslack_default_ns: usize,
        pdeathsig: u32,
        seccomp_mode: u32
    );
    generate_state_methods!(
        Ready,
        Running,
        Zombie,
        Stopped,
        Interruptable,
        UnInterruptable
    );
    /// 发布一次供父进程 wait4/waitpid 消费的停止/继续状态。
    pub fn publish_wait_status(&self, status: usize) {
        debug_assert!(status != 0);
        self.wait_status.store(status, Ordering::Release);
    }

    #[inline]
    pub(crate) fn raw_wait_status(&self) -> usize {
        self.wait_status.load(Ordering::Acquire)
    }

    /// 仅在调用者请求的类别匹配时原子消费状态，避免 WNOHANG 轮询重复报告。
    pub fn take_wait_status(&self, want_stopped: bool, want_continued: bool) -> Option<usize> {
        let status = self.wait_status.load(Ordering::Acquire);
        let matches =
            (want_stopped && status & 0xff == 0x7f) || (want_continued && status == 0xffff);
        if !matches {
            return None;
        }
        self.wait_status
            .compare_exchange(status, 0, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| status)
    }

    /// 查看但不消费一次停止/继续状态，供 `waitid(..., WNOWAIT)` 使用。
    pub fn peek_wait_status(&self, want_stopped: bool, want_continued: bool) -> Option<usize> {
        let status = self.wait_status.load(Ordering::Acquire);
        ((want_stopped && status & 0xff == 0x7f) || (want_continued && status == 0xffff))
            .then_some(status)
    }
    /// 取进程 id：本身是进程则返回自己的 id，是线程则返回其组长的 id
    pub fn pid(self: &Arc<Self>) -> Pid {
        match self.is_leader() {
            true => self.tid.0,
            false => self.get_leader().tid.0,
        }
    }
    /// 取任务 id
    pub fn gettid(&self) -> usize {
        self.tid.0
    }
    /// 取所属进程组的 id
    pub fn pgid(&self) -> PGid {
        *self.pgid.lock()
    }
    /// 写入所属进程组的 id
    pub fn set_pgid(&self, pgid: PGid) {
        *self.pgid.lock() = pgid
    }
    /// 取所属会话 id。
    pub fn sid(&self) -> Pid {
        *self.sid.lock()
    }
    /// 更新同一线程组共享的会话 id。
    pub fn set_sid(&self, sid: Pid) {
        *self.sid.lock() = sid
    }
    pub fn execed_since_fork(&self) -> bool {
        self.execed_since_fork.load(Ordering::Acquire)
    }
    /// 取任务 id
    pub fn tid(&self) -> Tid {
        self.tid.0
    }
    /// 取本任务的 trap_cx
    pub fn get_trap_cx(&self) -> &mut TrapContext {
        self.trap_context.exclusive_access()
    }
    /// 取本任务的用户态 token
    pub fn get_user_token(&self) -> usize {
        let vm_space = self.get_vm_space();
        #[cfg(feature = "perfdiag")]
        let probe = crate::diag::perf::vmlock_should_sample(vmlock_site::UACCESS)
            .then(crate::diag::perf::ticks);
        let guard = vm_space.rlock();
        #[cfg(feature = "perfdiag")]
        let acquired = probe.map(|_| crate::diag::perf::ticks());
        let token = guard.get_page_table().get_token();
        drop(guard);
        #[cfg(feature = "perfdiag")]
        if let (Some(started), Some(acquired)) = (probe, acquired) {
            crate::diag::perf::record_vmlock(
                vmlock_site::UACCESS,
                crate::diag::perf::VmLockKind::Read,
                acquired.wrapping_sub(started) as u64,
                crate::diag::perf::ticks().wrapping_sub(acquired) as u64,
            );
        }
        token
    }
    /// 把 CLONE_THREAD 的构造期纳入同组 exec 屏障。票据必须由 syscall 层
    /// 持有到用户指针校验、全局登记及首次入队全部完成（或完整回滚）为止。
    #[cfg(feature = "smp")]
    pub(crate) fn enter_thread_clone(&self) -> Result<CloneTicket, SysError> {
        self.exec_gate.enter_clone()
    }
    /// 取本任务当前状态
    pub fn get_status(&self) -> RunState {
        RunState::from_raw(self.task_status.load(Ordering::Acquire))
    }

    /// Whether the one-way process teardown transaction has already begun.
    /// Once this becomes true no debugger stop may publish `Stopped` again,
    /// otherwise a completed exit can be resurrected and become unreapable.
    #[inline]
    pub(crate) fn exit_has_started(&self) -> bool {
        self.exit_started.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub(crate) fn ptrace_active(&self) -> bool {
        self.ptrace_active.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub(crate) fn set_ptrace_active(&self, active: bool) {
        self.ptrace_active.store(active, Ordering::Release);
    }

    /// Cheap authoritative negative test used at the scheduler's repeated
    /// user-boundary safety points.  Every state that needs waiting or
    /// teardown still enters the full asynchronous lifecycle gate.
    #[inline(always)]
    pub(crate) fn lifecycle_needs_slow_path(&self) -> bool {
        let state = self.task_status.load(Ordering::Acquire);
        let needed = state == RunState::Zombie as u8
            || state == RunState::Stopped as u8
            || self.exit_requested()
            || self.ptrace_active();
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::fast_lifecycle(!needed);
        needed
    }

    #[cfg(feature = "perfdiag")]
    #[inline]
    pub fn perf_exec_class(&self) -> usize {
        self.perf_exec_class.load(Ordering::Relaxed)
    }

    #[cfg(feature = "perfdiag")]
    fn perf_cpu_time_ns(&self) -> (usize, usize) {
        let (user, kernel) = self.with_time_recorder(TimeRecorder::time_pair);
        let to_ns = |duration: Duration| {
            duration
                .as_secs()
                .saturating_mul(1_000_000_000)
                .saturating_add(duration.subsec_nanos() as u64) as usize
        };
        (to_ns(user), to_ns(kernel))
    }

    #[cfg(feature = "perfdiag")]
    pub(crate) fn perf_live_kernel_ns(&self) -> usize {
        let duration = self.with_time_recorder(TimeRecorder::live_kernel_time);
        duration
            .as_secs()
            .saturating_mul(1_000_000_000)
            .saturating_add(duration.subsec_nanos() as u64) as usize
    }

    #[cfg(feature = "perfdiag")]
    pub fn perf_wait_begin(&self, reason: crate::diag::perf::WaitReason) {
        if !crate::diag::perf::wait_should_sample(reason, self.tid()) {
            self.perf_wait_started.store(0, Ordering::Relaxed);
            return;
        }
        self.perf_wait_reason
            .store(reason as usize, Ordering::Relaxed);
        self.perf_wait_woken.store(0, Ordering::Relaxed);
        self.perf_wait_pending.store(false, Ordering::Relaxed);
        self.perf_wait_started
            .store(crate::diag::perf::ticks(), Ordering::Release);
    }

    #[cfg(feature = "perfdiag")]
    pub fn perf_wait_scope(&self, reason: crate::diag::perf::WaitReason) -> PerfWaitGuard<'_> {
        self.perf_wait_begin(reason);
        PerfWaitGuard { task: self }
    }

    #[cfg(feature = "perfdiag")]
    pub fn perf_wait_mark_woken(&self) {
        if self.perf_wait_started.load(Ordering::Acquire) == 0 {
            return;
        }
        let now = crate::diag::perf::ticks();
        let _ = self
            .perf_wait_woken
            .compare_exchange(0, now, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// Called after an outer user future returns Pending.  If the future was
    /// already woken and then re-blocked, close that cycle here and start a
    /// fresh one so spurious futex/poll wakes do not turn into fake runqueue
    /// delay.
    #[cfg(feature = "perfdiag")]
    pub fn perf_wait_mark_pending(&self) {
        let start = self.perf_wait_started.load(Ordering::Acquire);
        if start == 0 {
            return;
        }
        self.perf_wait_pending.store(true, Ordering::Release);
        let woken = self.perf_wait_woken.swap(0, Ordering::AcqRel);
        if woken == 0 {
            return;
        }
        let now = crate::diag::perf::ticks();
        crate::diag::perf::record_exec_wait(
            self.perf_exec_class(),
            crate::diag::perf::WaitReason::from_raw(self.perf_wait_reason.load(Ordering::Relaxed)),
            woken.wrapping_sub(start),
            now.wrapping_sub(woken),
        );
        self.perf_wait_started.store(now, Ordering::Release);
    }

    #[cfg(feature = "perfdiag")]
    pub fn perf_wait_end(&self) {
        let start = self.perf_wait_started.swap(0, Ordering::AcqRel);
        let pending = self.perf_wait_pending.swap(false, Ordering::AcqRel);
        let woken = self.perf_wait_woken.swap(0, Ordering::AcqRel);
        let reason = crate::diag::perf::WaitReason::from_raw(
            self.perf_wait_reason.swap(0, Ordering::AcqRel),
        );
        if start == 0 || !pending || reason == crate::diag::perf::WaitReason::None {
            return;
        }
        let now = crate::diag::perf::ticks();
        let wake = if woken == 0 { now } else { woken };
        crate::diag::perf::record_exec_wait(
            self.perf_exec_class(),
            reason,
            wake.wrapping_sub(start),
            now.wrapping_sub(wake),
        );
    }
    /// 切换至本任务所属的页表
    pub unsafe fn switch_page_table(&self) {
        // ★[多核 sysbench 修复] 架构专用无锁页表切换快路：同进程多线程共享同一
        //   地址空间；旧实现每次切换都取 vm_space 排他锁再 enable() → 全核串行在同一把锁上,
        //   正是 sysbench cpu 多线程不随核数扩展(316/374/414/314)的真凶。页表根 token 在地址空间生命周期内
        //   固定；非零 ASID 在本次启动期间不复用，故共享 CPU×ASID 观察位有效时可直接
        //   写 satp。exec 会把 satp_cache 清零并回退加锁重算；ASID 0 仍在每次切换后全刷。
        #[cfg(all(target_arch = "riscv64", feature = "smp"))]
        {
            use core::sync::atomic::Ordering;
            let satp = self.satp_cache.load(Ordering::Acquire);
            let asid = ((satp >> 44) & 0xFFFF) as u16;
            // 必须先以 SeqCst 发布“本核即将运行该 ASID”，再读取失效代数。
            // 这样页表失效方要么在扫描 CURRENT_ASID 时看到本核并同步击落，
            // 要么它的 generation++ 排在本次读取之前、迫使我们走慢路刷新。
            // 反序会留下“读到旧代数但尚未发布 ASID”的漏扫窗口。
            let cpu = Instruction::get_tp();
            crate::smp::tlb::set_current_asid(asid as usize);
            // ★★[2026-07-26 已知缺口·勿按 resident 位图收窄击落] 本快路径【直接写 satp,
            //   不登记 resident】——登记要取 vm_space 锁,而这条快路径存在的全部意义
            //   就是绕开那把全核串行的锁(它曾是多线程不随核数扩展的真凶),不能加回来。
            //   后果:mm 的 resident_cpus 系统性漏记本核。因此【任何回收/击落都不得
            //   按该位图收窄】——退出回收已改为无条件全核击落(smp/tlb.rs 有完整现场记录:
            //   收窄一次即当晚复现整机递归缺页风暴)。新增定向击落前务必先读那段注释。
            let (_, observed) = crate::mm::asid::rv_tlb_state(cpu, asid);
            // ★★[2026-07-26 楔死第二根因] 第四个条件:ASID 未退休。satp_cache 是裸整数,
            //   地址空间销毁(exec 后兄弟线程/退出竞态)后它指向已释放复用的根;ASID 永不
            //   复用使 observed 恒真,前三条件拦不住 ⇒ csrw 死根 ⇒ 取指风暴(r3 实抓定罪)。
            //   退休即弃缓存走慢路,慢路带断言。详见 mm/asid.rs 的退休表注释。
            if satp != 0 && asid != 0 && observed && !crate::mm::asid::asid_retired(asid) {
                // ★[S2 lazy-TLB] observed=true ⇒ 本核该 asid 的 TLB 与页表一致(无待处理失效)。此时若硬件
                //   satp 已等于目标(switch_out 惰性驻留未回内核根,或上一 poll 即同 mm),cur==satp 则跳过
                //   csrw,省掉一次 satp 整表刷(QEMU TCG);cur!=satp(切到别的 mm)才写。两种情况都清 parked:
                //   satp 现由正在运行的任务合法持有,不再是"游离驻留"。lazytlb 关时保持无条件 csrw 原样。
                #[cfg(feature = "lazytlb")]
                {
                    let cur: usize;
                    unsafe {
                        core::arch::asm!("csrr {}, satp", out(reg) cur, options(nostack, nomem));
                    }
                    if cur != satp {
                        unsafe {
                            core::arch::asm!("csrw satp, {}", in(reg) satp, options(nostack));
                        }
                    }
                    crate::smp::tlb::clear_park();
                }
                #[cfg(not(feature = "lazytlb"))]
                unsafe {
                    core::arch::asm!("csrw satp, {}", in(reg) satp, options(nostack));
                }
            } else {
                let vm_space = self.get_vm_space();
                // RV ensure_asid 的“分配标签 + 发布代数”是一个整体；
                // 首次激活仍取写锁，防止同 mm 两个线程同时分配不同 ASID。
                #[cfg(feature = "perfdiag")]
                let probe = crate::diag::perf::vmlock_should_sample(vmlock_site::OTHER)
                    .then(crate::diag::perf::ticks);
                let guard = vm_space.lock();
                #[cfg(feature = "perfdiag")]
                let acquired = probe.map(|_| crate::diag::perf::ticks());
                let satp = guard.activate_and_satp();
                drop(guard);
                #[cfg(feature = "perfdiag")]
                if let (Some(started), Some(acquired)) = (probe, acquired) {
                    crate::diag::perf::record_vmlock(
                        vmlock_site::OTHER,
                        crate::diag::perf::VmLockKind::Write,
                        acquired.wrapping_sub(started) as u64,
                        crate::diag::perf::ticks().wrapping_sub(acquired) as u64,
                    );
                }
                self.satp_cache.store(satp, Ordering::Release);
                // ★[S2 lazy-TLB] 慢路径 activate_and_satp 已把硬件 satp 写成用户根,清 parked。
                #[cfg(feature = "lazytlb")]
                crate::smp::tlb::clear_park();
            }
        }
        #[cfg(all(target_arch = "loongarch64", feature = "smp"))]
        {
            use core::sync::atomic::Ordering;
            const PGDL_MASK: usize = (1usize << 48) - 1;
            const ASID_SHIFT: usize = 48;

            let cpu = Instruction::get_tp();
            let packed = self.satp_cache.load(Ordering::Acquire);
            let asid = (packed >> ASID_SHIFT) & 0x3ff;
            // 与失效方的 SeqCst generation++/CURRENT_ASID 扫描配对：
            // 要么本核被同步击落，要么下面必读到新代数并走慢路补刷。
            crate::smp::tlb::set_current_asid(asid);
            let cur_gen = crate::mm::asid::la_cache_generation(cpu, asid);
            let current_asid_generation = crate::mm::asid::la_software_generation(cpu);
            if self.satp_cache_gen.load(Ordering::Acquire) == cur_gen
                && self.la_asid_cache_gen.load(Ordering::Acquire) == current_asid_generation
            {
                let pgdl = packed & PGDL_MASK;
                // lazy-root 命中要求硬件仍 parked 着完全相同的
                // (PGDL, ASID)，仅“缓存代数有效”不足以证明可省 CSR。
                // full shootdown/WFI 会把 active 镜像清零，使这里可靠回退。
                if !crate::smp::tlb::try_reuse_la_parked_context(packed) {
                    hal::instruction::set_page_table_root_and_asid(pgdl, asid);
                    if asid == 0 {
                        unsafe {
                            Instruction::tlb_flush_all();
                        }
                    }
                    crate::smp::tlb::publish_la_active_context(packed);
                }
            } else {
                let vm_space = self.get_vm_space();
                let (packed, mapping_gen, asid_gen) = vm_space.lock().activate_and_pgdl();
                self.satp_cache.store(packed, Ordering::Release);
                self.satp_cache_gen.store(mapping_gen, Ordering::Release);
                self.la_asid_cache_gen.store(asid_gen, Ordering::Release);
            }
        }
        #[cfg(not(any(
            all(target_arch = "riscv64", feature = "smp"),
            all(target_arch = "loongarch64", feature = "smp")
        )))]
        self.get_vm_space().lock().enable();
    }
    /// 在短临界区中取得地址空间 Arc 快照，避免 exec 替换外层 Arc 时的数据竞争。
    ///
    /// 这是**冷路径**版本：真的复制一份引用计数。只有在句柄要跨 `.await`
    /// 保活、或要存进结构体/返回给调用者时才该用它。
    #[inline]
    pub fn get_vm_space_arc(&self) -> UserVmSpace {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc_counter(crate::diag::perf::Counter::VmSpaceArcClone);
        let _slot = self.vm_space_slot.lock();
        self.vm_space.get_ref().clone()
    }

    /// Take an owned address-space snapshot.
    ///
    /// The short slot lock pairs with the two replacement sites in `exec` and
    /// `do_exit`; page-table work happens after the slot lock is released.
    #[inline]
    pub fn get_vm_space(&self) -> VmSpaceRef {
        VmSpaceRef(self.get_vm_space_arc())
    }
    pub fn with_vm_space<T>(&self, op: impl FnOnce(&UserAddrSpace) -> T) -> T {
        let vm_space = self.get_vm_space();
        // 闸门必须先于时钟读：TCG 下真正贵的是 `ticks()`，1/64 命中才付这两次读。
        #[cfg(feature = "perfdiag")]
        let probe = crate::diag::perf::vmlock_should_sample(vmlock_site::UACCESS)
            .then(crate::diag::perf::ticks);
        let guard = vm_space.rlock();
        #[cfg(feature = "perfdiag")]
        let acquired = probe.map(|_| crate::diag::perf::ticks());
        let result = op(&guard);
        // 显式 drop 只是把原来的「函数体结束时隐式析构」写出来，位置不变；
        // 这样 hold 的口径才包含放锁本身，且两种构建的语义逐字相同。
        drop(guard);
        #[cfg(feature = "perfdiag")]
        if let (Some(started), Some(acquired)) = (probe, acquired) {
            crate::diag::perf::record_vmlock(
                vmlock_site::UACCESS,
                crate::diag::perf::VmLockKind::Read,
                acquired.wrapping_sub(started) as u64,
                crate::diag::perf::ticks().wrapping_sub(acquired) as u64,
            );
        }
        result
    }
    pub fn with_mut_vm_space<T>(&self, op: impl FnOnce(&mut UserAddrSpace) -> T) -> T {
        self.with_mut_vm_space_tag(VmProfile::Other, op)
    }

    pub fn with_mut_vm_space_tag<T>(
        &self,
        vm_profile: VmProfile,
        op: impl FnOnce(&mut UserAddrSpace) -> T,
    ) -> T {
        let vm_space = self.get_vm_space();
        #[cfg(feature = "perfdiag")]
        let vm_op = crate::diag::perf::VmOp::from_raw(vm_profile as usize);
        #[cfg(feature = "perfdiag")]
        let perf_wait_start = crate::diag::perf::vm_sample_begin(vm_op);
        // 新探针：与上面的 `vm_sample_begin` 用不同盐、独立序列（1/128 vs 1/64），
        // 两者同时命中的概率约 1/8192，不会互相放大观察者效应。它多出来的信息是
        // 「读锁/写锁分列 + maxwait + 每核本地存储（旧探针走的是全局 AMO）」。
        #[cfg(feature = "perfdiag")]
        let site = vmlock_site_of(vm_profile);
        #[cfg(feature = "perfdiag")]
        let probe = crate::diag::perf::vmlock_should_sample(site).then(crate::diag::perf::ticks);
        #[cfg(feature = "perfdiag")]
        let mut user_fault_probe = matches!(vm_profile, VmProfile::UserFault)
            .then(crate::diag::perf::user_fault_lock_begin);
        let mut guard = vm_space.lock();
        #[cfg(feature = "perfdiag")]
        if let Some(probe) = user_fault_probe.as_mut() {
            crate::diag::perf::user_fault_lock_acquired(probe);
        }
        #[cfg(feature = "perfdiag")]
        let perf_acquired = perf_wait_start.map(|start| (start, crate::diag::perf::ticks()));
        #[cfg(feature = "perfdiag")]
        let acquired = probe.map(|_| crate::diag::perf::ticks());
        let result = op(&mut guard);
        #[cfg(feature = "perfdiag")]
        if let Some((started, acquired)) = perf_acquired {
            crate::diag::perf::record_vm_sample(
                vm_op,
                acquired.wrapping_sub(started),
                crate::diag::perf::ticks().wrapping_sub(acquired),
            );
        }
        #[cfg(feature = "perfdiag")]
        if let (Some(started), Some(acquired)) = (probe, acquired) {
            crate::diag::perf::record_vmlock(
                site,
                crate::diag::perf::VmLockKind::Write,
                acquired.wrapping_sub(started) as u64,
                crate::diag::perf::ticks().wrapping_sub(acquired) as u64,
            );
        }
        // 新闭合探针必须把放锁本身计入 hold；原有两组统计仍保持原口径。
        drop(guard);
        #[cfg(feature = "perfdiag")]
        if let Some(probe) = user_fault_probe {
            crate::diag::perf::user_fault_lock_finish(probe);
        }
        #[cfg(not(feature = "perfdiag"))]
        let _ = vm_profile;
        result
    }
    /// 取父任务
    pub fn parent(&self) -> Option<Weak<Self>> {
        self.parent.lock().clone()
    }
    /// 取子任务集合
    pub fn children(&self) -> impl DerefMut<Target = BTreeMap<Tid, Arc<Self>>> + '_ {
        self.children.lock()
    }
    /// 登记一个子任务
    pub fn add_child(&self, child: Arc<TaskBlock>) {
        self.children.lock().insert(child.gettid(), child);
    }
    /// 摘除一个子任务
    pub fn remove_child(&self, pid: usize) {
        self.children.lock().remove(&pid);
    }
    /// 询问本任务是不是线程组组长
    pub fn is_leader(&self) -> bool {
        self.is_leader
    }
    /// 取得线程组组长引用的一个克隆
    pub fn get_leader(self: &Arc<Self>) -> Arc<Self> {
        match self.is_leader() {
            true => self.clone(),
            false => self.leader.as_ref().unwrap().clone(),
        }
    }

    /// 实时解析本任务的调度落核目标：返回 0..MAX_PROCESSORS 表示绑定该核；
    /// 返回 MAX_PROCESSORS 表示无亲和（任意核可调度）。
    /// ★ 修两个 bug：① 实时读 `cpu_allowed`，使 `sched_setaffinity` 之后下一次重调度即生效
    ///   （旧实现 `turn_cpu_mask_id` 在 spawn 时一次性快照，之后改亲和不生效）；
    ///   ② 对任意合法掩码不再 panic（旧实现只认 {1,2,4,8,15}，掩码=3 这类多位部分集会 panic 内核）。
    pub fn resolve_target_core(&self, rebalance: bool) -> usize {
        let count = crate::mm::nr_cpus().min(usize::BITS as usize);
        let full = if count == usize::BITS as usize {
            usize::MAX
        } else {
            (1usize << count) - 1
        };
        let mask = self.cpu_allowed() & full;
        // 全集 → 无亲和，交由调度器自由落核；部分多位集合优先保留
        // 任务上一次运行核，避免错误退化为恒绑最低位 CPU。
        match mask {
            0 => hal::board::MAX_PROCESSORS,
            m if m == full => hal::board::MAX_PROCESSORS,
            m if m.is_power_of_two() => m.trailing_zeros() as usize,
            m => {
                let previous = self.processor_id();
                if !rebalance && previous < count && m & (1usize << previous) != 0 {
                    previous
                } else {
                    // fresh fork 与阻塞唤醒在允许集合内轮转；普通 yield
                    // 保留合法旧核，兼顾负载扩散与缓存局部性。
                    static AFFINITY_CURSOR: AtomicUsize = AtomicUsize::new(0);
                    let start = AFFINITY_CURSOR.fetch_add(1, Ordering::Relaxed) % count;
                    (0..count)
                        .map(|offset| (start + offset) % count)
                        .find(|&cpu| m & (1usize << cpu) != 0)
                        .unwrap_or_else(|| m.trailing_zeros() as usize)
                }
            }
        }
    }
    /// 当前任务是否允许在指定 CPU 上运行。空掩码沿用系统调用层的兼容语义，视为不限制；
    /// 其余情况直接检查对应位，支持任意多位亲和掩码。
    #[cfg(feature = "smp")]
    #[inline]
    pub fn allows_cpu(&self, cpu: usize) -> bool {
        let count = crate::mm::nr_cpus().min(usize::BITS as usize);
        let full = if count == usize::BITS as usize {
            usize::MAX
        } else {
            (1usize << count) - 1
        };
        let mask = self.cpu_allowed() & full;
        cpu < count && mask & (1usize << cpu) != 0
    }
    ///
    pub fn priority(&self) -> AtomicI32 {
        AtomicI32::new(self.priority.load(Ordering::SeqCst))
    }

    ///
    pub fn set_priority(&self, priority: i32) {
        self.priority.store(priority, Ordering::SeqCst);
    }

    /// 把当前任务从共享的 fd table 里拆出来独享一份，供 `close_range(..., CLOSE_RANGE_UNSHARE)` 使用。
    ///
    /// 仅替换当前任务自己持有的 `fd_table` 指针；那些还在共用旧表的父任务、兄弟任务都不会被波及。
    pub fn unshare_fd_table(self: &Arc<Self>) {
        let current = self.fd_table_snapshot();
        let snapshot = current.lock().clone();
        *self.fd_table.lock() = new_shared(snapshot);
    }

    pub fn unshare_fs_context(&self) {
        let cwd = self.cwd_snapshot();
        let root = self.fs_root_snapshot();
        let cwd_snapshot = cwd.lock().clone();
        let root_snapshot = root.lock().clone();
        *self.cwd.lock() = new_shared(cwd_snapshot);
        *self.fs_root.lock() = new_shared(root_snapshot);
    }

    pub fn unshare_mount_namespace(self: &Arc<Self>) {
        let namespace = self.mount_namespace();
        let snapshot = namespace.lock().clone();
        *self.mount_ns.lock() = new_shared(snapshot);
    }

    pub fn unshare_uts_namespace(self: &Arc<Self>) {
        let namespace = self.uts_namespace();
        let snapshot = namespace.lock().clone();
        *self.uts_ns.lock() = new_shared(snapshot);
    }

    pub fn unshare_ipc_namespace(&self) {
        *self.ipc_ns.lock() = IpcNamespace::child();
    }

    pub fn unshare_network_namespace(&self) {
        *self.net_ns.lock() = NetworkNamespace::child();
    }

    pub fn unshare_user_namespace(&self) {
        let parent = self.user_namespace();
        *self.user_ns.lock() = UserNamespace::child(parent, self.euid() as u32);
    }

    /// CLONE_NEWPID affects only subsequently created children; the caller
    /// cannot move itself because its PID is already observable in its current
    /// namespace.
    pub fn unshare_pid_namespace(&self) -> Result<(), ()> {
        let parent = self.pid_namespace();
        if !Arc::ptr_eq(&parent, &self.child_pid_namespace()) {
            return Err(());
        }
        *self.pid_ns_for_children.lock() = PidNamespace::child(parent);
        Ok(())
    }

    #[cfg(feature = "smp")]
    pub fn unshare_cgroup_namespace(&self) {
        *self.cgroup_ns.lock() = CgroupNamespace::child(self.cgroup.clone());
    }

    pub fn join_mount_namespace(self: &Arc<Self>, target: &Arc<Self>) {
        *self.mount_ns.lock() = target.mount_namespace();
    }

    pub fn join_uts_namespace(self: &Arc<Self>, target: &Arc<Self>) {
        *self.uts_ns.lock() = target.uts_namespace();
    }

    pub fn join_ipc_namespace(&self, target: &Arc<Self>) {
        *self.ipc_ns.lock() = target.ipc_namespace();
    }

    pub fn join_network_namespace(&self, target: &Arc<Self>) {
        *self.net_ns.lock() = target.network_namespace();
    }

    pub fn join_user_namespace(&self, target: &Arc<Self>) {
        *self.user_ns.lock() = target.user_namespace();
    }

    pub fn join_pid_namespace_for_children(&self, target: &Arc<Self>) {
        *self.pid_ns_for_children.lock() = target.pid_namespace();
    }

    #[cfg(feature = "smp")]
    pub fn join_cgroup_namespace(&self, target: &Arc<Self>) {
        *self.cgroup_ns.lock() = target.cgroup_namespace();
    }

    pub fn mount_namespace(&self) -> Shared<MountNamespace> {
        self.mount_ns.lock().clone()
    }

    pub fn uts_namespace(&self) -> Shared<crate::syscall::misc::UtsManager> {
        self.uts_ns.lock().clone()
    }

    pub fn ipc_namespace(&self) -> Arc<IpcNamespace> {
        self.ipc_ns.lock().clone()
    }

    pub fn network_namespace(&self) -> Arc<NetworkNamespace> {
        self.net_ns.lock().clone()
    }

    pub fn user_namespace(&self) -> Arc<UserNamespace> {
        self.user_ns.lock().clone()
    }

    pub fn pid_namespace(&self) -> Arc<PidNamespace> {
        self.pid_ns.lock().clone()
    }

    pub fn child_pid_namespace(&self) -> Arc<PidNamespace> {
        self.pid_ns_for_children.lock().clone()
    }

    #[cfg(feature = "smp")]
    pub fn cgroup_namespace(&self) -> Arc<CgroupNamespace> {
        self.cgroup_ns.lock().clone()
    }

    pub fn namespace_tid(&self) -> usize {
        self.pid_namespace()
            .visible_id(self.tid())
            .expect("live task missing from its PID namespace")
    }

    pub fn namespace_pid(self: &Arc<Self>) -> usize {
        let global = self.pid();
        self.pid_namespace()
            .visible_id(global)
            .expect("live process missing from its PID namespace")
    }

    pub fn resolve_namespace_pid(&self, local: usize) -> Option<usize> {
        self.pid_namespace().resolve(local)
    }

    pub fn fd_table_snapshot(&self) -> Shared<FdTable> {
        self.fd_table.lock().clone()
    }
    pub fn cwd_snapshot(&self) -> Shared<Arc<dyn Dentry>> {
        self.cwd.lock().clone()
    }
    pub fn fs_root_snapshot(&self) -> Shared<Arc<dyn Dentry>> {
        self.fs_root.lock().clone()
    }

    pub fn with_fd_table<T>(&self, op: impl FnOnce(&FdTable) -> T) -> T {
        let table = self.fd_table_snapshot();
        let guard = table.lock();
        op(&guard)
    }

    pub fn with_mut_fd_table<T>(&self, op: impl FnOnce(&mut FdTable) -> T) -> T {
        let table = self.fd_table_snapshot();
        let mut guard = table.lock();
        op(&mut guard)
    }
}

impl TaskBlock {
    /// 依据 elf 数据建立一个全新任务
    pub fn new<T: Reader + ?Sized>(
        elf: &xmas_elf::ElfFile<'_, T>,
        elf_file: Option<Arc<dyn File>>,
    ) -> Result<Arc<Self>, SysError> {
        // 提醒：得先分配内核栈，再分配用户页表
        // 先在内核空间里取一个 pid 和一段内核栈
        let allocated_tid = tid_alloc()?;
        let group_id = allocated_tid.0;
        // 按 elf 的程序头、trampoline、trap 上下文、用户栈拼出 memory_set
        let (user_vm, mut stack_top, elf_entry, _auxv) =
            UserAddrSpace::from_elf(&elf, elf_file.clone())?;
        let initial_rss_pages = user_vm.resident_pages();

        // 让 argc 归零
        stack_top -= 8;
        // *translated_refmut(user_vm.get_page_table().get_token(), stack_top as *mut usize) = 0;

        // initproc 要把工作目录初始化为根 dentry
        let root_node = {
            let dcache = DCACHE.rlock();
            Arc::clone(dcache.get("/").unwrap())
        };

        // 把初始 trap 上下文与新进程的"出厂默认"凭证先各自落到具名绑定上，使下方的结构体字面量
        // 退化成 `字段: 绑定` 的直填形式（求值次序与原先逐字段构造完全一致，只是提前一步）。
        let initial_trap = TrapContext::app_init_context(elf_entry, stack_top, 0, 0, 0);
        let home_processor = current_processor().id();
        let (init_priority, init_uid, init_gid): (i32, i32, i32) = (20, 0, 0);
        let init_timerslack: usize = 50_000;

        let created_tcb = Arc::new(Self {
            tid: allocated_tid,
            leader: None,
            is_leader: true,
            trap_context: UPSafeCell::new(initial_trap),
            waker: SpinNoIrqLock::new(None),
            tid_address: UPSafeCell::new(TidAddress::new()),
            time_recorder: SpinNoIrqLock::new(TimeRecorder::new()),
            exit_code: AtomicUsize::new(0),
            exit_signal: AtomicUsize::new(SIGCHLD),
            wait_status: AtomicUsize::new(0),
            perf_context_switches: AtomicU64::new(0),
            perf_cpu_migrations: AtomicU64::new(0),
            perf_page_faults: AtomicU64::new(0),
            perf_major_faults: AtomicU64::new(0),
            perf_last_cpu: AtomicUsize::new(usize::MAX),
            #[cfg(feature = "perfdiag")]
            perf_exec_class: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_exec_start: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_exec_user_base_ns: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_exec_kernel_base_ns: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_started: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_woken: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_reason: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_pending: AtomicBool::new(false),
            base_size: AtomicUsize::new(stack_top),
            task_status: AtomicU8::new(RunState::Ready as u8),
            vm_space: UPSafeCell::new(new_user_vm_space(user_vm)),
            vm_space_slot: SpinNoIrqLock::new(()),
            parent: new_shared(None),
            children: new_shared(BTreeMap::new()),
            fd_table: SpinNoIrqLock::new(new_shared(FdTable::new())),
            rlimits: new_shared(crate::syscall::misc::default_rlimits()),
            peak_rss_pages: Arc::new(AtomicUsize::new(initial_rss_pages)),
            children_peak_rss_pages: Arc::new(AtomicUsize::new(0)),
            thread_group: new_shared(ThreadSet::new()),
            pgid: new_shared(group_id),
            sid: new_shared(group_id),
            sig_manager: new_shared(SignalState::new()),
            signal_pending_hint: AtomicBool::new(false),
            sig_ucontext_ptr: AtomicUsize::new(0),
            sigaltstack: SpinNoIrqLock::new(SigAltStack::disabled()),
            #[cfg(feature = "cagentdiag")]
            cagentdiag_term_seen: AtomicBool::new(false),
            cwd: SpinNoIrqLock::new(new_shared(root_node.clone())),
            fs_root: SpinNoIrqLock::new(new_shared(root_node)),
            mount_ns: SpinNoIrqLock::new(new_shared(MountNamespace::new({
                let dc = DCACHE.rlock();
                Arc::clone(dc.get("/").expect("root dentry must exist"))
            }))),
            uts_ns: SpinNoIrqLock::new(new_shared(crate::syscall::misc::UtsManager::new())),
            ipc_ns: SpinNoIrqLock::new(IpcNamespace::root()),
            net_ns: SpinNoIrqLock::new(NetworkNamespace::root()),
            user_ns: SpinNoIrqLock::new(UserNamespace::root()),
            pid_ns: SpinNoIrqLock::new(PidNamespace::root()),
            pid_ns_for_children: SpinNoIrqLock::new(PidNamespace::root()),
            elf: new_shared(elf_file),
            cmdline: new_shared(Vec::new()),
            execed_since_fork: Arc::new(AtomicBool::new(false)),
            itimers: new_shared([ITimer::ZERO; 3]),
            posix_timers: new_shared(PosixTimerRegistry::new()),
            robust: SpinNoIrqLock::new(UserMutPtr::new(null_mut())),
            rseq: SpinNoIrqLock::new(None),
            ptrace: SpinNoIrqLock::new(PtraceState::default()),
            ptrace_active: AtomicBool::new(false),
            restart_block: SpinNoIrqLock::new(None),
            saved_wait_sigmask: SpinNoIrqLock::new(None),
            vfork_done: None,
            #[cfg(feature = "smp")]
            vruntime: core::sync::atomic::AtomicU64::new(0),
            // [5.x] initproc 作为最初的任务，挂到根 cgroup 之下（不加限制，零回归）
            #[cfg(feature = "smp")]
            cgroup: crate::cgroup::ROOT_CGROUP.clone(),
            #[cfg(feature = "smp")]
            cgroup_ns: SpinNoIrqLock::new(CgroupNamespace::root(
                crate::cgroup::ROOT_CGROUP.clone(),
            )),
            // [5.4] 根进程不占任何父 cgroup 的 PID 名额
            #[cfg(feature = "smp")]
            pid_charged_to: None,
            // [5.5] 内存计费从 0 起
            #[cfg(feature = "smp")]
            mem_charged: AtomicUsize::new(0),
            rt_priority: core::sync::atomic::AtomicU8::new(0),
            pi_rt_priority: core::sync::atomic::AtomicU8::new(0),
            pi_nice_priority: AtomicI32::new(i32::MAX),
            sched_policy: core::sync::atomic::AtomicU8::new(0),
            sched_reset_on_fork: AtomicBool::new(false),
            deadline_runtime_ns: AtomicU64::new(0),
            deadline_relative_ns: AtomicU64::new(0),
            deadline_period_ns: AtomicU64::new(0),
            deadline_remaining_ns: AtomicU64::new(0),
            deadline_absolute_ns: AtomicU64::new(0),
            deadline_replenish_ns: AtomicU64::new(0),
            deadline_utilization_ppb: AtomicU64::new(0),
            #[cfg(feature = "smp")]
            pending_exit: AtomicBool::new(false),
            exit_started: AtomicBool::new(false),
            #[cfg(feature = "smp")]
            exec_gate: Arc::new(ExecGate::new()),
            #[cfg(feature = "smp")]
            fresh_spawn: AtomicBool::new(true),
            #[cfg(feature = "smp")]
            satp_cache: AtomicUsize::new(0),
            #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
            satp_cache_gen: core::sync::atomic::AtomicU64::new(0),
            #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
            la_asid_cache_gen: core::sync::atomic::AtomicU64::new(0),
            // ★[决赛 -smp 8] 初值"允许全部核"由 MAX_PROCESSORS 推导(原硬编码 15=4 核全集)。
            cpu_allowed: AtomicUsize::new(CpuMask::CPU_ALL.bits()),
            processor_id: AtomicUsize::new(home_processor),
            priority: AtomicI32::new(init_priority),
            suid: AtomicI32::new(init_uid),
            euid: AtomicI32::new(init_uid),
            ruid: AtomicI32::new(init_uid),
            sgid: AtomicI32::new(init_gid),
            rgid: AtomicI32::new(init_gid),
            egid: AtomicI32::new(init_gid),
            supplementary_groups: new_shared(Vec::new()),
            fsuid: AtomicI32::new(init_uid),
            fsgid: AtomicI32::new(init_gid),
            cap_effective: AtomicU64::new((1u64 << 41) - 1),
            cap_permitted: AtomicU64::new((1u64 << 41) - 1),
            cap_inheritable: AtomicU64::new(0),
            keep_capabilities: AtomicBool::new(false),
            personality: AtomicU32::new(0),
            ioprio: AtomicU32::new(0),
            timerslack_ns: AtomicUsize::new(init_timerslack),
            timerslack_default_ns: AtomicUsize::new(init_timerslack),
            pdeathsig: AtomicU32::new(0),
            seccomp_mode: AtomicU32::new(0),
            no_new_privs: AtomicBool::new(false),
            seccomp_filters: SpinNoIrqLock::new(Vec::new()),
            landlock_domain: SpinNoIrqLock::new(Vec::new()),
            membarrier_state: Arc::new(AtomicU32::new(0)),
            umask: Arc::new(AtomicU32::new(0o022)),
        });
        // created_tcb.get_trap_cx().set_arg_nth(0, stack_top); // 把 a0 设成 stack_top
        created_tcb.with_mut_thread_group(|group| group.push(Arc::clone(&created_tcb)));
        Ok(created_tcb)
    }

    ///
    pub fn set_waker(&self, waker: Waker) {
        let old = self.waker.lock().replace(waker);
        drop(old);
    }

    /// 克隆当前任务的 Waker；锁只覆盖 Option 的读取。
    pub fn waker(&self) -> Option<Waker> {
        self.waker.lock().clone()
    }

    /// 完成态清空 Waker；返回值由调用方在锁外析构。
    pub fn take_waker(&self) -> Option<Waker> {
        self.waker.lock().take()
    }
    ///
    pub fn wake(&self) {
        let cur_waker = self.waker();
        // ★[修复 panic] waker 为 None 说明任务【尚未首次运行】——新建线程还在就绪队列里,
        //   schedule.rs 只在首次 poll 时才 set_waker(get_waker())。这类任务本就可运行,待调度自会
        //   处理待决信号(如 do_group_exit 对组内成员发的 SIGKILL),无需唤醒。旧代码直接 unwrap,
        //   会在 pthread 新建线程尚未运行就遭 exit_group 的时序下 panic(libcbench b_pthread 实测)。
        if let Some(w) = cur_waker {
            w.wake();
        }
    }

    /// 同组 exec 是否已请求本任务在自己的安全边界退出。单核构建没有跨核终止位。
    #[inline]
    pub fn exit_requested(&self) -> bool {
        #[cfg(feature = "smp")]
        {
            return self.pending_exit.load(Ordering::Acquire);
        }
        #[cfg(not(feature = "smp"))]
        false
    }

    /// 分阶段替换当前任务映像；等待兄弟线程退出时协作让出执行器。
    pub async fn exec<T: Reader + ?Sized>(
        self: &Arc<Self>,
        elf: &xmas_elf::ElfFile<'_, T>,
        elf_file: Option<Arc<dyn File>>,
        exec_path: &[u8],
        exec_euid: Option<i32>,
        exec_egid: Option<i32>,
        exec_capabilities: Option<(u64, u64, u64)>,
        argv: Vec<Vec<u8>>,
        envp: Vec<Vec<u8>>,
    ) -> Result<(), SysError> {
        let prepared_cmdline = {
            let total = argv
                .iter()
                .fold(0usize, |sum, arg| sum.saturating_add(arg.len() + 1));
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(total)
                .map_err(|_| SysError::ENOMEM)?;
            for arg in &argv {
                bytes.extend_from_slice(arg);
                bytes.push(0);
            }
            bytes
        };
        // prepare：候选 ELF、用户栈和 trap context 全部在旧映像仍完整时构造。
        let (mut new_vm, stack_top, entry_point, mut aux_vec) =
            UserAddrSpace::from_elf(elf, elf_file.clone())?;
        let committed_euid = exec_euid.unwrap_or_else(|| self.euid());
        let committed_egid = exec_egid.unwrap_or_else(|| self.egid());
        let secure_exec = exec_euid.is_some() || exec_egid.is_some() || exec_capabilities.is_some();
        for entry in aux_vec.iter_mut() {
            entry.value = match entry.aux_type {
                AT_UID => self.ruid() as usize,
                AT_EUID => committed_euid as usize,
                AT_GID => self.rgid() as usize,
                AT_EGID => committed_egid as usize,
                AT_SECURE => secure_exec as usize,
                _ => entry.value,
            };
        }

        #[cfg(feature = "smp")]
        let charge_before = self.mem_charged.load(Ordering::Relaxed);
        let stack = match user_stack_init(&mut new_vm, stack_top, exec_path, argv, envp, aux_vec) {
            Ok(stack) => stack,
            Err(error) => {
                #[cfg(feature = "smp")]
                {
                    let after = self.mem_charged.load(Ordering::Relaxed);
                    let added = after.saturating_sub(charge_before);
                    if added != 0 {
                        self.mem_charged.fetch_sub(added, Ordering::Relaxed);
                        self.cgroup.uncharge_mem(added);
                    }
                }
                return Err(error);
            }
        };
        #[cfg(feature = "smp")]
        let prepared_charge = self
            .mem_charged
            .load(Ordering::Relaxed)
            .saturating_sub(charge_before);

        let mut fresh_trap_cx = TrapContext::app_init_context(
            entry_point,
            stack.sp,
            stack.argc,
            stack.argv,
            stack.envp,
        );
        // RISC-V 与 LoongArch glibc `_start` 都把入口 a0 解释为动态加载器的
        // rtld_fini 回调。内核直接启动 ELF 时没有该回调，必须清零；argc 仍由初始用户栈提供。
        fresh_trap_cx.set_arg_nth(0, 0);
        let new_space = new_user_vm_space(new_vm);

        // A software single-step breakpoint belongs to the old image.  Restore
        // it before the irreversible de-thread phase; a user-mapping failure
        // must leave the old process and all siblings alive.
        if let Err(error) = crate::syscall::process::ptrace_cancel_single_step(self) {
            #[cfg(feature = "smp")]
            if prepared_charge != 0 {
                self.mem_charged
                    .fetch_sub(prepared_charge, Ordering::Relaxed);
                self.cgroup.uncharge_mem(prepared_charge);
            }
            return Err(error);
        }

        // quiesce：先关闭同组 CLONE_THREAD 入口，再等已经开始构造的线程完成登记。
        #[cfg(feature = "smp")]
        let _exec_guard = match self.exec_gate.begin_exec() {
            Ok(guard) => guard,
            Err(error) => {
                if prepared_charge != 0 {
                    self.mem_charged
                        .fetch_sub(prepared_charge, Ordering::Relaxed);
                    self.cgroup.uncharge_mem(prepared_charge);
                }
                return Err(error);
            }
        };
        #[cfg(feature = "smp")]
        while self.exec_gate.clone_inflight() != 0 {
            crate::utils::async_utils::yield_now().await;
        }

        #[cfg(feature = "smp")]
        {
            let mut wake_list: Vec<Arc<Self>> = Vec::new();
            self.with_thread_group(|group| {
                for sibling in group.iter() {
                    if sibling.tid() != self.tid() && !sibling.is_zombie() {
                        sibling.pending_exit.store(true, Ordering::Release);
                        wake_list.push(sibling.clone());
                        crate::smp::ipi::send_ipi(
                            sibling.processor_id(),
                            crate::smp::ipi::IpiKind::Resched,
                            0,
                            0,
                        );
                    }
                }
            });
            // wake 可能同步进入调度闭包并读取 thread_group，必须放在组锁之外。
            for sibling in &wake_list {
                sibling.wake();
            }
            wake_list.clear();

            #[cfg(feature = "heartbeat")]
            let wait_begin = crate::timer::get_current_time_duration();
            #[cfg(feature = "heartbeat")]
            let mut last_report = wait_begin;
            loop {
                let remaining = self.with_thread_group(|group| {
                    let mut count = 0;
                    for sibling in group.iter() {
                        if sibling.tid() != self.tid() && !sibling.is_zombie() {
                            count += 1;
                            // 阻塞 future 不都把 RunState 标成 Interruptable；eventfd/MQ/UART
                            // 等待也必须被重新 poll，才能在各自安全取消点观察 pending_exit。
                            wake_list.push(sibling.clone());
                        }
                    }
                    count
                });
                for sibling in &wake_list {
                    sibling.wake();
                }
                wake_list.clear();
                if remaining == 0 {
                    break;
                }

                #[cfg(feature = "heartbeat")]
                {
                    let now = crate::timer::get_current_time_duration();
                    if now.saturating_sub(last_report) >= Duration::from_secs(1) {
                        last_report = now;
                        log::warn!(
                            "[EXEC-WAIT] tid={} elapsed_ms={} remaining={}",
                            self.tid(),
                            now.saturating_sub(wait_begin).as_millis(),
                            remaining,
                        );
                    }
                }
                crate::utils::async_utils::yield_now().await;
            }

            // 正常（leader 发起）exec 可立即摘除所有死兄弟，释放它们持有的旧 VM
            // 与 cgroup 记账。非 leader 发起时暂时保留旧 leader 作为 pid/parent/pgrp
            // 锚点，但仍清理其余死线程；直接删除 leader 会破坏进程 PID、父子关系、
            // 进程组锚点及全局 PID 查找。
            let preserved_leader = (!self.is_leader()).then(|| self.pid());
            let dead = {
                let mut group = self.thread_group.lock();
                let dead: Vec<Arc<Self>> = group
                    .iter()
                    .filter(|sibling| {
                        sibling.tid() != self.tid()
                            && sibling.is_zombie()
                            && preserved_leader != Some(sibling.tid())
                    })
                    .collect();
                for sibling in &dead {
                    group.remove(sibling);
                }
                dead
            };
            if !dead.is_empty() {
                // fork 出的进程把 parent 记为实际调用线程，而同组线程共享 children 表。
                // 立即释放死兄弟前，把这些弱父指针迁到 exec 调用者；否则子进程退出时
                // Weak 升级失败，SIGCHLD/wait 唤醒会永久丢失。
                let children = self.children.lock();
                for child in children.values() {
                    let mut parent = child.parent.lock();
                    let owned_by_dead_sibling = parent
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .map_or(false, |old_parent| {
                            dead.iter().any(|sibling| Arc::ptr_eq(sibling, &old_parent))
                        });
                    if owned_by_dead_sibling {
                        *parent = Some(Arc::downgrade(self));
                    }
                }
            }
            for sibling in dead {
                TASK_MANAGER.remove_task(sibling.tid());
            }
        }
        #[cfg(not(feature = "smp"))]
        {
            let siblings: Vec<Arc<Self>> = {
                let group = self.thread_group.lock();
                group.iter().filter(|s| s.tid() != self.tid()).collect()
            };
            for sibling in siblings {
                sibling.do_exit(0);
            }
        }

        // robust-list 与 clear_child_tid 必须仍按旧地址空间解释。
        self.mm_release();

        // userfaultfd registrations name ranges in the old mm.  A retained
        // non-CLOEXEC userfaultfd context survives, but its old registrations
        // and sleeping faults must be retired before publishing the new mm.
        crate::syscall::userfaultfd::userfaultfd_exec(self.pid());

        // commit：先发布新 Arc，再在同一关中断临界区安装上下文并切根。
        // old_space 保活到硬件切离之后，禁止活动页表根提前进入回收。
        let activate_here = current_task()
            .map(|task| Arc::ptr_eq(&task, self))
            .unwrap_or(false);
        let new_guard = new_space.lock();
        let new_rss_pages = new_guard.resident_pages();
        let old_space = {
            let _slot = self.vm_space_slot.lock();
            core::mem::replace(self.vm_space.exclusive_access(), new_space.clone())
        };
        // RV 不再使用 per-task TLB generation 作为快路标记，因此 exec
        // 替换 mm 时必须直接作废旧 satp。否则本次 enable 虽安装了
        // 新根，任务下次切回仍可走 shared-observed 快路装回旧 mm。
        #[cfg(all(feature = "smp", target_arch = "riscv64"))]
        self.satp_cache.store(0, Ordering::Release);
        #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
        self.satp_cache_gen.store(0, Ordering::Release);
        #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
        self.la_asid_cache_gen.store(0, Ordering::Release);
        *self.get_trap_cx() = fresh_trap_cx;
        if activate_here {
            new_guard.enable();
        }
        drop(new_guard);
        drop(old_space);
        self.record_peak_rss_pages(new_rss_pages);

        // File privilege bits take effect atomically with the new image.  Do
        // this only after every fallible prepare step has succeeded, while
        // still preceding userspace entry and the exec notification.
        if let Some(uid) = exec_euid {
            self.set_euid(uid);
            self.set_suid(uid);
            self.set_fsuid(uid);
        }
        if let Some(gid) = exec_egid {
            self.set_egid(gid);
            self.set_sgid(gid);
            self.set_fsgid(gid);
        }
        if let Some((effective, permitted, inheritable)) = exec_capabilities {
            self.set_capability_sets(effective, permitted, inheritable);
        }

        let old_elf = {
            let mut slot = self.elf.lock();
            core::mem::replace(&mut *slot, elf_file)
        };
        drop(old_elf);
        *self.cmdline.lock() = prepared_cmdline;
        let retired = self.with_mut_fd_table(|fd_table| fd_table.do_close_on_exec());
        for entry in &retired {
            crate::syscall::fs::release_posix_locks_for_file(self.pid(), &entry.file);
            crate::syscall::fd::notify_inotify_close(&entry.file);
        }
        drop(retired);
        self.with_mut_sig_manager(|sig_manager| sig_manager.reset_on_exec());
        crate::syscall::misc::prctl_process_exec(self.pid());
        self.set_keep_capabilities(false);
        self.execed_since_fork.store(true, Ordering::Release);
        // The old image's user signal frames ceased to exist with old_space.
        self.set_sig_ucontext_ptr(0);
        // execve starts the new image with no alternate signal stack.
        self.set_sigaltstack(SigAltStack::disabled());
        *self.rseq.lock() = None;
        *self.restart_block.lock() = None;
        self.clear_wait_sigmask_restore();
        // POSIX timers are not preserved by execve.  This process-wide epoch
        // bump also prevents callbacks already queued in TIMER_MANAGER from
        // matching a newly created timer after IDs restart at zero.
        self.with_mut_posix_timers(|registry| registry.invalidate_all());

        // 只归还旧映像的计费；prepare 已实际分配的候选栈页继续保留名额。
        #[cfg(feature = "smp")]
        {
            let total = self.mem_charged.swap(prepared_charge, Ordering::Relaxed);
            debug_assert!(total >= prepared_charge);
            self.cgroup
                .uncharge_mem(total.saturating_sub(prepared_charge));
        }

        // Publish PTRACE_EVENT_EXEC only after the new image, descriptors and
        // signal state are committed, but before a vfork parent is released.
        crate::syscall::perf_event::notify_exec(self);
        crate::syscall::process::ptrace_exec_event(self, self.tid());

        // vfork 父进程只能在 VM、trap、FD 与信号状态全部提交后恢复。
        if let Some(vfd) = self.vfork_done.as_ref() {
            vfd.complete();
        }
        #[cfg(feature = "perfdiag")]
        {
            let now = crate::diag::perf::ticks();
            let (user_ns, kernel_ns) = self.perf_cpu_time_ns();
            let previous_start = self.perf_exec_start.swap(now, Ordering::Relaxed);
            let previous_class = self.perf_exec_class.swap(
                crate::diag::perf::classify_exec(exec_path) as usize,
                Ordering::Relaxed,
            );
            let previous_user = self.perf_exec_user_base_ns.swap(user_ns, Ordering::Relaxed);
            let previous_kernel = self
                .perf_exec_kernel_base_ns
                .swap(kernel_ns, Ordering::Relaxed);
            if previous_start != 0 {
                crate::diag::perf::record_exec_sample(
                    previous_class,
                    now.wrapping_sub(previous_start),
                    user_ns.saturating_sub(previous_user),
                    kernel_ns.saturating_sub(previous_kernel),
                );
            }
        }
        Ok(())
    }
    ///
    pub fn fork(self: &Arc<TaskBlock>, flag: CloneFlags) -> Result<Arc<TaskBlock>, SysError> {
        // [framediag] 统计 fork 选址点的调用次数，并每满 64 次记录一份帧账快照。
        #[cfg(feature = "framediag")]
        crate::mm::diag::on_fork();
        if !flag.contains(CloneFlags::THREAD) {
            let limit =
                self.rlimits.lock()[crate::syscall::misc::Resource::NPROC as usize].rlim_cur;
            if limit != crate::syscall::misc::RLIM_INFINITY {
                let uid = self.ruid();
                let processes = TASK_MANAGER
                    .tasks_group()
                    .into_iter()
                    .filter(|task| task.is_leader && task.ruid() == uid && !task.is_zombie())
                    .count();
                if processes >= limit {
                    return Err(SysError::EAGAIN);
                }
            }
        }
        // 在内核空间里取一个 pid 和一段内核栈
        let child_tid = tid_alloc()?;
        if flag.contains(CloneFlags::THREAD) && !self.pid_namespace().accepts_children() {
            return Err(SysError::ENOMEM);
        }
        // [5.4] PID 上限强制：新进程（非线程）向【父 cgroup】记一个名额，超 pids_max 则回滚返 EAGAIN。
        //   放在最前（仅 tid 已分配）：early-return 时 child_tid(TidHandle) 自动 drop 归还 tid，无泄漏。
        //   线程（CLONE_THREAD）与 initproc 不占名额。pids_max=0（默认/根）永不拒绝 → 零回归。
        #[cfg(feature = "smp")]
        let mut pid_charge = PidChargeGuard(if !flag.contains(CloneFlags::THREAD) {
            if !self.cgroup.try_charge_pid() {
                return Err(SysError::EAGAIN);
            }
            Some(self.cgroup.clone())
        } else {
            None
        });
        // ---- 持有父 PCB 的锁
        let child_status = AtomicU8::new(self.get_status() as u8);
        let child_leader;
        let child_is_leader;
        let child_parent;
        let child_children;
        let child_group;
        let child_pgid;
        let child_sid;
        let child_cwd;
        let child_fs_root;
        let child_mount_ns;
        let child_uts_ns;
        let child_ipc_ns;
        let child_net_ns;
        let child_user_ns;
        let child_pid_ns;
        let child_pid_ns_for_children;
        #[cfg(feature = "smp")]
        let child_cgroup_ns;
        let child_itimers;
        let child_posix_timers;
        let child_elf;
        let child_cmdline;
        let child_execed_since_fork;
        let child_umask;
        let child_rlimits;
        let child_peak_rss_pages;
        let child_children_peak_rss_pages;
        let child_membarrier_state;
        let child_supplementary_groups;
        #[cfg(feature = "smp")]
        let child_exec_gate;
        // fork/clone 都继承调用线程当下的 signal disposition 与 mask，
        // 只有 pending 集必须清空。线程组内的 disposition 仍由
        // TaskBlock::set_sigaction 广播维持共享语义。
        let child_sig_manager = new_shared(SignalState::from_another(&self.sig_manager.lock()));

        if flag.contains(CloneFlags::THREAD) {
            child_is_leader = false;
            child_leader = Some(self.get_leader());
            child_parent = self.get_leader().parent.clone();
            child_children = self.children.clone();
            child_group = self.thread_group.clone();
            child_pgid = self.pgid.clone();
            child_sid = self.sid.clone();
            child_cwd = SpinNoIrqLock::new(self.cwd_snapshot());
            child_fs_root = SpinNoIrqLock::new(self.fs_root_snapshot());
            child_mount_ns = SpinNoIrqLock::new(self.mount_namespace());
            child_uts_ns = SpinNoIrqLock::new(self.uts_namespace());
            child_ipc_ns = SpinNoIrqLock::new(self.ipc_namespace());
            child_net_ns = SpinNoIrqLock::new(self.network_namespace());
            child_user_ns = SpinNoIrqLock::new(self.user_namespace());
            child_pid_ns = SpinNoIrqLock::new(self.pid_namespace());
            child_pid_ns_for_children = SpinNoIrqLock::new(self.child_pid_namespace());
            #[cfg(feature = "smp")]
            {
                child_cgroup_ns = SpinNoIrqLock::new(self.cgroup_namespace());
            }
            child_itimers = self.itimers.clone();
            child_posix_timers = self.posix_timers.clone();
            child_elf = self.elf.clone();
            child_cmdline = self.cmdline.clone();
            child_execed_since_fork = self.execed_since_fork.clone();
            child_umask = self.umask.clone();
            child_rlimits = self.rlimits.clone();
            child_peak_rss_pages = self.peak_rss_pages.clone();
            child_children_peak_rss_pages = self.children_peak_rss_pages.clone();
            child_membarrier_state = self.membarrier_state.clone();
            child_supplementary_groups = self.supplementary_groups.clone();
            #[cfg(feature = "smp")]
            {
                child_exec_gate = self.exec_gate.clone();
            }
        } else {
            child_is_leader = true;
            child_leader = None;
            // ★[LTP clone08] CLONE_PARENT：新任务沿用【调用方的父进程】作为父，而非以调用方为父。
            //   否则 test_clone_parent 里 grandchild.getppid() 会是中间 fork 子进程而非 main → TFAIL。
            //   非 CLONE_PARENT（普通 fork/clone）仍以 self 为父，字节等价、零回归。
            let effective_parent = if flag.contains(CloneFlags::PARENT) {
                self.parent()
                    .and_then(|w| w.upgrade())
                    .unwrap_or_else(|| INITPROC.clone())
            } else {
                self.clone()
            };
            child_parent = new_shared(Some(Arc::downgrade(&effective_parent)));
            child_children = new_shared(BTreeMap::new());
            child_group = new_shared(ThreadSet::new());
            child_pgid = new_shared(*self.pgid.lock());
            child_sid = new_shared(*self.sid.lock());
            let parent_cwd = self.cwd_snapshot();
            child_cwd = SpinNoIrqLock::new(if flag.contains(CloneFlags::FS) {
                parent_cwd
            } else {
                new_shared(self.cwd())
            });
            let parent_root = self.fs_root_snapshot();
            child_fs_root = SpinNoIrqLock::new(if flag.contains(CloneFlags::FS) {
                parent_root
            } else {
                new_shared(self.fs_root())
            });
            let parent_mount_ns = self.mount_namespace();
            let child_mount_value = if flag.contains(CloneFlags::NEWNS) {
                let snapshot = parent_mount_ns.lock().clone();
                new_shared(snapshot)
            } else {
                parent_mount_ns
            };
            child_mount_ns = SpinNoIrqLock::new(child_mount_value);
            let parent_uts_ns = self.uts_namespace();
            let child_uts_value = if flag.contains(CloneFlags::NEWUTS) {
                let snapshot = parent_uts_ns.lock().clone();
                new_shared(snapshot)
            } else {
                parent_uts_ns
            };
            child_uts_ns = SpinNoIrqLock::new(child_uts_value);
            child_ipc_ns = SpinNoIrqLock::new(if flag.contains(CloneFlags::NEWIPC) {
                IpcNamespace::child()
            } else {
                self.ipc_namespace()
            });
            child_net_ns = SpinNoIrqLock::new(if flag.contains(CloneFlags::NEWNET) {
                NetworkNamespace::child()
            } else {
                self.network_namespace()
            });
            child_user_ns = SpinNoIrqLock::new(if flag.contains(CloneFlags::NEWUSER) {
                UserNamespace::child(self.user_namespace(), self.euid() as u32)
            } else {
                self.user_namespace()
            });
            let selected_pid_ns = if flag.contains(CloneFlags::NEWPID) {
                PidNamespace::child(self.pid_namespace())
            } else {
                self.child_pid_namespace()
            };
            if !selected_pid_ns.accepts_children() {
                return Err(SysError::ENOMEM);
            }
            child_pid_ns = SpinNoIrqLock::new(selected_pid_ns.clone());
            child_pid_ns_for_children = SpinNoIrqLock::new(selected_pid_ns);
            #[cfg(feature = "smp")]
            {
                child_cgroup_ns = SpinNoIrqLock::new(if flag.contains(CloneFlags::NEWCGROUP) {
                    CgroupNamespace::child(self.cgroup.clone())
                } else {
                    self.cgroup_namespace()
                });
            }
            child_itimers = new_shared([ITimer::ZERO; 3]);
            // POSIX timers are process resources but are not inherited across
            // fork/vfork.  Only CLONE_THREAD shares the parent's namespace.
            child_posix_timers = new_shared(PosixTimerRegistry::new());
            child_elf = new_shared(self.elf.lock().clone());
            child_cmdline = new_shared(self.cmdline_snapshot());
            child_execed_since_fork = Arc::new(AtomicBool::new(false));
            child_umask = if flag.contains(CloneFlags::FS) {
                self.umask.clone()
            } else {
                Arc::new(AtomicU32::new(self.umask.load(Ordering::Relaxed)))
            };
            child_rlimits = new_shared(*self.rlimits.lock());
            child_peak_rss_pages = Arc::new(AtomicUsize::new(
                self.with_vm_space(|space| space.resident_pages()),
            ));
            child_children_peak_rss_pages = Arc::new(AtomicUsize::new(0));
            child_membarrier_state = Arc::new(AtomicU32::new(
                self.membarrier_state.load(Ordering::Acquire),
            ));
            child_supplementary_groups = new_shared(self.supplementary_groups());
            #[cfg(feature = "smp")]
            {
                child_exec_gate = Arc::new(ExecGate::new());
            }
        }
        let child_vm_space;
        // ★[真vfork] CLONE_VM(真线程 CLONE_THREAD 或 vfork CLONE_VFORK)一律【共享】父地址空间
        //   (Arc clone,O(1) 零拷贝)。vfork 的安全由【父挂起】保证:见 sys_clone 的 VFORK 分支
        //   await(vfork_done)+ exec/exit 的 complete() 唤醒——父挂起期间子独占共享栈跑到 execve
        //   (换全新空间,见 exec() 的地址空间替换)后才唤醒父,零并发
        //   写栈、零 200MB CoW 拷贝。历史段错真因是"共享了却不挂父",补上父挂起即根治;回到零拷贝
        //   共享是巨型进程(rustc/cargo)派生链接器提速 ~500× 的关键。真 fork(无 CLONE_VM)仍走
        //   下面 CoW 两阶段拷贝。
        if flag.contains(CloneFlags::VM) {
            child_vm_space = UPSafeCell::new(self.get_vm_space_arc());
        } else {
            // ★[fork 关中断 livelock 修复] 两阶段复制地址空间(取代 from_existed 整段持锁)：
            //   阶段1 持父 vm_space 锁(关中断)只 cow_snapshot——改父 PTE 只读 + 浅 clone frames,
            //   不建子页表/不分配中间页表帧,关中断窗口短;阶段2【锁外、中断本就开】build_child_from_cow
            //   建子页表 map(分配帧)。这样分配帧时 spin_yield 处于 was_enabled=true 的合法层级、能正常
            //   临时开中断 → 定时器/IPI 不断档,根除"高并发 fork 大地址空间致 4 核同陷
            //   关中断窗口、连定时器都停"的全核 livelock。
            let (cow_areas, child_brk, shm_attachments) = self
                .with_mut_vm_space_tag(VmProfile::ForkCow, |parent_vm| parent_vm.cow_snapshot());
            // ★[OOM 不陪葬] 建子地址空间可能因物理帧耗尽失败(旧代码在页表层 unwrap 崩内核)。
            //   现按 POSIX 语义把它变成 fork 失败:父进程收 ENOMEM,子任务的 pid/内核栈随
            //   提前返回析构归还,内核继续运行。
            let child_space =
                UserAddrSpace::build_child_from_cow(cow_areas, child_brk, shm_attachments)
                    .map_err(|_| SysError::ENOMEM)?;
            child_vm_space = UPSafeCell::new(new_user_vm_space(child_space));
        }
        let parent_fd_table = self.fd_table_snapshot();
        let may_share_files = flag.contains(CloneFlags::FILES)
            && (flag.contains(CloneFlags::VM) || !parent_fd_table.lock().contains_secretmem());
        let child_fd_value = if may_share_files {
            parent_fd_table
        } else {
            let snapshot = parent_fd_table.lock().clone_for_fork();
            new_shared(snapshot)
        };
        let child_fd_table = SpinNoIrqLock::new(child_fd_value);
        // ★[真vfork] vfork 子任务持有完成量,子 execve/exit 时唤醒挂起的父;非 vfork 恒 None。
        let child_vfork_done = if flag.contains(CloneFlags::VFORK) {
            Some(VforkDone::new())
        } else {
            None
        };
        // fork/clone 发生在用户陷入后，此时最新 FP/SIMD/FCC 状态仍在
        // 当前 CPU 的硬件寄存器中，TrapContext 缓冲可能还是上一次切出值。
        // 先快照硬件上下文再复制给子任务，否则子进程会继承过期浮点/
        // 向量状态。父任务的 need_save 同时被清除，已落盘的缓冲仍可供后续切出。
        let child_trap_context = {
            let parent_trap_context = self.get_trap_cx();
            parent_trap_context.fx_encounter_signal();
            parent_trap_context.clone()
        };
        let child_tcb = Arc::new(TaskBlock {
            tid: child_tid,
            leader: child_leader,
            is_leader: child_is_leader,
            trap_context: UPSafeCell::new(child_trap_context),
            waker: SpinNoIrqLock::new(None),
            tid_address: UPSafeCell::new(TidAddress::new()),
            time_recorder: SpinNoIrqLock::new(TimeRecorder::new()),
            exit_code: AtomicUsize::new(0),
            exit_signal: AtomicUsize::new(if child_is_leader { SIGCHLD } else { 0 }),
            wait_status: AtomicUsize::new(0),
            perf_context_switches: AtomicU64::new(0),
            perf_cpu_migrations: AtomicU64::new(0),
            perf_page_faults: AtomicU64::new(0),
            perf_major_faults: AtomicU64::new(0),
            perf_last_cpu: AtomicUsize::new(usize::MAX),
            #[cfg(feature = "perfdiag")]
            // clone/fork children initially execute the same image as their
            // parent.  CLONE_THREAD workers may never exec at all, so clearing
            // this field mislabeled rustc/linker worker CPU and I/O as kernel
            // background work for their entire lifetime.
            perf_exec_class: AtomicUsize::new(self.perf_exec_class()),
            #[cfg(feature = "perfdiag")]
            perf_exec_start: AtomicUsize::new(crate::diag::perf::ticks()),
            #[cfg(feature = "perfdiag")]
            perf_exec_user_base_ns: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_exec_kernel_base_ns: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_started: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_woken: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_reason: AtomicUsize::new(0),
            #[cfg(feature = "perfdiag")]
            perf_wait_pending: AtomicBool::new(false),
            base_size: AtomicUsize::new(0),
            task_status: child_status,
            vm_space: child_vm_space,
            vm_space_slot: SpinNoIrqLock::new(()),
            parent: child_parent,
            children: child_children,
            fd_table: child_fd_table,
            rlimits: child_rlimits,
            peak_rss_pages: child_peak_rss_pages,
            children_peak_rss_pages: child_children_peak_rss_pages,
            thread_group: child_group,
            pgid: child_pgid,
            sid: child_sid,
            sig_manager: child_sig_manager,
            // Children start with an empty pending queue even when signal
            // dispositions and the blocked mask are inherited.
            signal_pending_hint: AtomicBool::new(false),
            // fork/vfork from a signal handler must let the child return
            // through the copied user signal-frame chain.  clone with an
            // explicit replacement stack clears this in clone_finalize.
            sig_ucontext_ptr: AtomicUsize::new(self.sig_ucontext_ptr()),
            // fork/vfork inherit the calling thread's alternate stack.
            // Linux disables it only for a clone sharing VM without vfork
            // (the pthread-style new-thread case).
            sigaltstack: SpinNoIrqLock::new(
                if flag.contains(CloneFlags::VM) && !flag.contains(CloneFlags::VFORK) {
                    SigAltStack::disabled()
                } else {
                    self.sigaltstack()
                },
            ),
            #[cfg(feature = "cagentdiag")]
            cagentdiag_term_seen: AtomicBool::new(false),
            cwd: child_cwd,
            fs_root: child_fs_root,
            mount_ns: child_mount_ns,
            uts_ns: child_uts_ns,
            ipc_ns: child_ipc_ns,
            net_ns: child_net_ns,
            user_ns: child_user_ns,
            pid_ns: child_pid_ns,
            pid_ns_for_children: child_pid_ns_for_children,
            elf: child_elf,
            cmdline: child_cmdline,
            execed_since_fork: child_execed_since_fork,
            itimers: child_itimers,
            posix_timers: child_posix_timers,
            robust: SpinNoIrqLock::new(UserMutPtr::new(null_mut())),
            rseq: SpinNoIrqLock::new(None),
            ptrace: SpinNoIrqLock::new(PtraceState::default()),
            ptrace_active: AtomicBool::new(false),
            restart_block: SpinNoIrqLock::new(None),
            saved_wait_sigmask: SpinNoIrqLock::new(None),
            vfork_done: child_vfork_done,
            // [3.4] fork 产生的子任务，其 vruntime 以父任务当前值为起点（防止 vruntime=0 的新任务抢跑）
            #[cfg(feature = "smp")]
            vruntime: core::sync::atomic::AtomicU64::new(self.get_vruntime()),
            // [5.x] cgroup 归属规则：线程（!child_is_leader，CLONE_THREAD）与父共用同一 cgroup（同进程归同组）；
            //   而新进程（child_is_leader，fork）会另建自己的子 cgroup（继承父配额=默认不限 → 零回归），
            //   这样"针对某进程设限"就只作用在它自己身上。
            #[cfg(feature = "smp")]
            cgroup: if child_is_leader {
                crate::cgroup::Cgroup::new_child(&self.cgroup)
            } else {
                self.cgroup.clone()
            },
            #[cfg(feature = "smp")]
            cgroup_ns: child_cgroup_ns,
            // [5.4] PID 名额归属：leader 记在父 cgroup（上方已 try_charge），线程为 None。
            #[cfg(feature = "smp")]
            pid_charged_to: pid_charge.take(),
            // [5.5] 子任务内存计费从 0 起（fork 走 COW 不分配 owned 页；线程共享地址空间各记各的缺页）
            #[cfg(feature = "smp")]
            mem_charged: AtomicUsize::new(0),
            rt_priority: core::sync::atomic::AtomicU8::new(if self.sched_reset_on_fork()
                && matches!(self.sched_policy(), 1 | 2 | 6)
            {
                0
            } else {
                self.rt_priority.load(Ordering::Relaxed)
            }),
            pi_rt_priority: core::sync::atomic::AtomicU8::new(0),
            pi_nice_priority: AtomicI32::new(i32::MAX),
            sched_policy: core::sync::atomic::AtomicU8::new(if self.sched_reset_on_fork()
                && matches!(self.sched_policy(), 1 | 2 | 6)
            {
                0
            } else {
                self.sched_policy.load(Ordering::Relaxed)
            }),
            sched_reset_on_fork: AtomicBool::new(false),
            // A deadline task is not allowed to clone unless reset-on-fork
            // is active; therefore every child starts without a CBS token.
            deadline_runtime_ns: AtomicU64::new(0),
            deadline_relative_ns: AtomicU64::new(0),
            deadline_period_ns: AtomicU64::new(0),
            deadline_remaining_ns: AtomicU64::new(0),
            deadline_absolute_ns: AtomicU64::new(0),
            deadline_replenish_ns: AtomicU64::new(0),
            deadline_utilization_ppb: AtomicU64::new(0),
            #[cfg(feature = "smp")]
            pending_exit: AtomicBool::new(false),
            exit_started: AtomicBool::new(false),
            #[cfg(feature = "smp")]
            exec_gate: child_exec_gate,
            // ★ fork 出的子任务天然"新生"：首次入队走 stealable，空闲核可兜底捞起，杜绝忙核 local 饿死。
            #[cfg(feature = "smp")]
            fresh_spawn: AtomicBool::new(true),
            #[cfg(feature = "smp")]
            satp_cache: AtomicUsize::new(0),
            #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
            satp_cache_gen: core::sync::atomic::AtomicU64::new(0),
            #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
            la_asid_cache_gen: core::sync::atomic::AtomicU64::new(0),
            // fork/clone 必须继承调用者 affinity；重置为 CPU_ALL 不仅违背
            // Linux 语义，还会让受限构建线程逃到用户明确排除的 CPU。
            cpu_allowed: AtomicUsize::new(self.cpu_allowed()),
            processor_id: AtomicUsize::new(self.processor_id()),
            priority: AtomicI32::new(if self.sched_reset_on_fork()
                && self.priority.load(Ordering::Relaxed) < 20
            {
                20
            } else {
                self.priority.load(Ordering::Relaxed)
            }),
            suid: AtomicI32::new(self.suid()),
            euid: AtomicI32::new(self.euid()),
            ruid: AtomicI32::new(self.ruid()),
            sgid: AtomicI32::new(self.sgid()),
            rgid: AtomicI32::new(self.rgid()),
            egid: AtomicI32::new(self.egid()),
            supplementary_groups: child_supplementary_groups,
            fsuid: AtomicI32::new(self.fsuid()),
            fsgid: AtomicI32::new(self.fsgid()),
            cap_effective: AtomicU64::new(self.cap_effective.load(Ordering::Acquire)),
            cap_permitted: AtomicU64::new(self.cap_permitted.load(Ordering::Acquire)),
            cap_inheritable: AtomicU64::new(self.cap_inheritable.load(Ordering::Acquire)),
            keep_capabilities: AtomicBool::new(self.keep_capabilities()),
            personality: AtomicU32::new(self.personality()),
            ioprio: AtomicU32::new(self.ioprio()),
            timerslack_ns: AtomicUsize::new(self.timerslack_ns()),
            timerslack_default_ns: AtomicUsize::new(self.timerslack_ns()),
            pdeathsig: AtomicU32::new(self.pdeathsig()),
            // Published atomically with thread-group insertion below.
            seccomp_mode: AtomicU32::new(0),
            no_new_privs: AtomicBool::new(self.no_new_privs.load(Ordering::Acquire)),
            seccomp_filters: SpinNoIrqLock::new(Vec::new()),
            landlock_domain: SpinNoIrqLock::new(self.landlock_domain.lock().clone()),
            membarrier_state: child_membarrier_state,
            umask: child_umask,
        });
        // 除非创建的是线程，否则把它登记为子任务
        // ★[LTP clone08] 登记到子任务【实际的父】(CLONE_PARENT 下为祖父)——以 child 的 parent 字段为准，
        //   而非无条件 self，否则祖父的 children 里没有该子、无法被 wait/reap。
        if !flag.contains(CloneFlags::THREAD) {
            match child_tcb.parent().and_then(|w| w.upgrade()) {
                Some(p) => p.add_child(child_tcb.clone()),
                None => self.add_child(child_tcb.clone()),
            }
        }
        // 记录用户态计时起点
        child_tcb.with_mut_time_recorder(|recorder| {
            recorder.update_user_start(get_current_time_duration())
        });
        crate::syscall::seccomp::inherit_filters_and_publish(self, &child_tcb, || {
            child_tcb.thread_group.lock().try_push(child_tcb.clone())
        })?;
        if child_tcb.is_leader() {
            if !PROCESS_GROUP_MANAGER.inherit_task_group(self, &child_tcb) {
                child_tcb.thread_group.lock().remove(&child_tcb);
                if let Some(parent) = child_tcb.parent().and_then(|weak| weak.upgrade()) {
                    parent.remove_child(child_tcb.tid());
                }
                return Err(SysError::EAGAIN);
            }
        }
        if let Err(error) = child_tcb
            .pid_namespace()
            .register_and_publish(child_tcb.tid(), || TASK_MANAGER.add_task(&child_tcb))
        {
            child_tcb.thread_group.lock().remove(&child_tcb);
            if let Some(parent) = child_tcb.parent().and_then(|weak| weak.upgrade()) {
                parent.remove_child(child_tcb.tid());
            }
            return Err(error);
        }
        if child_tcb.is_leader() {
            crate::syscall::misc::prctl_process_fork(self.pid(), child_tcb.pid());
            crate::syscall::mm::pkey_process_fork(self.pid(), child_tcb.pid());
        }
        Ok(child_tcb)
    }

    fn futex_wake(&self, addr: usize, shared: bool, vm: &mut UserAddrSpace) {
        let hash_key = if shared {
            if let Some(phys) =
                translate_uva_checked(vm, VirtAddr::from(addr), MemAccessKind::WRITE)
            {
                FutexHashKey::Shared { paddr: phys }
            // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/task/task.rs
            } else {
                // ★[诊断] 线程退出的 CLEARTID shared wake 因翻译失败被丢——若 joiner 正等此 key 即死锁。
                #[cfg(feature = "heartbeat")]
                crate::syscall::futex::ftrace::rec(
                    crate::syscall::futex::ftrace::EXITF,
                    self.tid() as u32,
                    addr as u64,
                    1,
                    0,
                );
                return;
            }
        } else {
            FutexHashKey::Private {
                mm: self.get_raw_vm_ptr(),
                vaddr: addr.into(),
            }
        };

        #[cfg(feature = "heartbeat")]
        {
            let woken = futex_wake_key(&hash_key, 1).unwrap_or(0);
            crate::syscall::futex::ftrace::rec(
                crate::syscall::futex::ftrace::EXITW,
                self.tid() as u32,
                crate::syscall::futex::key_hash(&hash_key),
                if shared { 1 } else { 0 },
                woken as u32,
            );
        }
        #[cfg(not(feature = "heartbeat"))]
        if futex_wake_key(&hash_key, 1).is_ok() {}
    }

    fn handle_futex_death(
        &self,
        addr: UserMutPtr<AtomicU32>,
        pi: bool,
        pending_op: bool,
        vm: &mut vm::UserAddrSpace,
    ) -> Result<(), ()> {
        let writable = addr.ensure_write(vm).ok_or(())?;
        let word = writable.to_ref();
        if pi {
            let virtual_addr = word as *const _ as usize;
            let private_key = FutexHashKey::Private {
                mm: self.get_raw_vm_ptr(),
                vaddr: virtual_addr.into(),
            };
            let shared_key =
                translate_uva_checked(vm, VirtAddr::from(virtual_addr), MemAccessKind::WRITE)
                    .map(|paddr| FutexHashKey::Shared { paddr });
            return futex_pi_owner_died(
                private_key,
                shared_key,
                word,
                self.tid(),
                self.namespace_tid(),
            )
            .map_err(|_| ());
        }
        let mut prev = word.load(Ordering::Acquire);
        let mut next;
        let mut holder;
        loop {
            holder = prev & FUTEX_TID_MASK;
            if pending_op && !pi && holder == 0 {
                info!("[handle_futex_death] pending_op: {writable:?}");
                self.futex_wake(word as *const _ as usize, false, vm);
                self.futex_wake(word as *const _ as usize, true, vm);
                return Ok(());
            }
            if holder as usize != self.namespace_tid() {
                return Ok(());
            }
            next = (prev & FUTEX_WAITERS) | FUTEX_OWNER_DIED;
            match word.compare_exchange(prev, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => break,
                Err(observed) => prev = observed,
            }
        }
        info!(
            "kernel set futex {:?} form {:#x} to {:#x}",
            writable, prev, next
        );
        if prev & FUTEX_WAITERS != 0 {
            self.futex_wake(word as *const _ as usize, false, vm);
            self.futex_wake(word as *const _ as usize, true, vm);
        }
        Ok(())
    }

    fn exit_robust_list(&self) -> Result<(), ()> {
        let _sum_guard = SumGuard::new();
        // list_head：指向用户空间的二级指针
        fn fetch_robust_entry(
            list_head: UserMutPtr<UserMutPtr<RobustList>>,
            space: &mut UserAddrSpace,
        ) -> Option<(UserMutPtr<RobustList>, bool)> {
            let raw = *list_head.cast::<usize>().ensure_read(space)?.to_ref();
            let parsed = (UserMutPtr::new((raw & !1) as *const _), raw & 1 != 0);
            return Some(parsed);
        }
        // robust-list 指针可被 ptrace/get_robust_list 跨核读取。先在短临界区内
        // 取出并清空，再去锁用户地址空间，避免 robust 锁与 VM 锁嵌套。
        let robust_head = {
            let mut robust = self.robust.lock();
            let head = *robust;
            robust.reset(null_mut());
            head
        };
        // 未调用 set_robust_list 的线程以 NULL 表示“没有 robust list”。不能把 NULL
        // 交给通用 uaccess 后再靠“第 0 页通常未映射”间接判错：某些合法 ELF（现场赛
        // Alpine 的 BusyBox）确实包含覆盖 VA 0 的 PT_LOAD，此时 ensure_read 会成功，
        // 随后的内核解引用就会在 SUM 关闭后读空地址并触发 kernel page fault。
        // Linux ABI 在这里要求直接无操作返回；显式分流也让 exec 首进程不依赖 ELF 布局。
        if robust_head.is_null() {
            return Ok(());
        }
        let list_head = robust_head
            .ensure_read(&mut self.get_vm_space().lock())
            .ok_or(())?;

        info!(
            "[exit_robust_list] task: {} robust list head: {:#x}",
            self.tid(),
            list_head.to_ref() as *const _ as usize
        );
        let (mut node, mut node_pi) = fetch_robust_entry(
            UserMutPtr::new(&list_head.to_ref().list.next as *const _),
            &mut self.get_vm_space().lock(),
        )
        .ok_or(())?;

        let offset = list_head.to_ref().futex_offset;

        let (pending_node, pending_pi) = fetch_robust_entry(
            UserMutPtr::new(&list_head.to_ref().list_op_pending as *const _),
            &mut self.get_vm_space().lock(),
        )
        .ok_or(())?;

        let mut succ_node: UserMutPtr<RobustList>;
        let mut succ_pi: bool;
        let mut budget: usize = 2048;
        while node != &(list_head.to_ref().list) {
            (succ_node, succ_pi) = fetch_robust_entry(
                UserMutPtr::new(unsafe { &node.to_ref_unchecked().next } as *const _),
                &mut self.get_vm_space().lock(),
            )
            .ok_or(())?;
            info!(
                "[exit_robust_list] task: {} entry: {:?} futex: {:?}",
                self.tid(),
                node,
                (node.clone().cast::<u8>() + offset).cast::<AtomicU32>()
            );
            if node != pending_node {
                if self
                    .handle_futex_death(
                        (node.cast::<u8>() + offset).cast(),
                        node_pi,
                        false,
                        &mut self.get_vm_space().lock(),
                    )
                    .is_err()
                {
                    return Err(());
                }
            }

            node = succ_node;
            node_pi = succ_pi;
            budget -= 1;
            if budget == 0 {
                break;
            }
        }
        if !pending_node.is_null() {
            let _ = pending_node
                .clone()
                .ensure_read(&mut self.get_vm_space().lock())
                .ok_or(())?;
            self.handle_futex_death(
                (pending_node.cast::<u8>() + offset).cast(),
                pending_pi,
                true,
                &mut self.get_vm_space().lock(),
            )?;
        }
        Ok(())
    }

    fn mm_release(&self) {
        #[cfg(feature = "cagentdiag")]
        if self.cagentdiag_term_seen.load(Ordering::Acquire) {
            println!(
                "[CAGENTDIAG term-mm-release] tid={} cpu={} stage=enter",
                self.tid(),
                Instruction::get_tp(),
            );
        }
        match self.tid_address_ref().clear_child_tid {
            Some(tid_addr) if tid_addr != 0 && (tid_addr & 3) == 0 => {
                #[cfg(feature = "cagentdiag")]
                if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                    println!(
                        "[CAGENTDIAG term-mm-release] tid={} cpu={} stage=clear-child-tid addr={:#x}",
                        self.tid(),
                        Instruction::get_tp(),
                        tid_addr,
                    );
                }
                let tid_slot = UserMutPtr::new(tid_addr as *mut AtomicU32);
                if let Some(writable_slot) = tid_slot.ensure_write(&mut self.get_vm_space().lock())
                {
                    writable_slot.to_mut().store(0, Ordering::Release);
                }
                self.futex_wake(tid_addr, false, &mut self.get_vm_space().lock());
                self.futex_wake(tid_addr, true, &mut self.get_vm_space().lock());
                self.tid_address().clear_child_tid = None;
            }
            _ => {}
        }
        #[cfg(feature = "cagentdiag")]
        if self.cagentdiag_term_seen.load(Ordering::Acquire) {
            println!(
                "[CAGENTDIAG term-mm-release] tid={} cpu={} stage=robust-enter",
                self.tid(),
                Instruction::get_tp(),
            );
        }
        let _ = self.exit_robust_list();
        #[cfg(feature = "cagentdiag")]
        if self.cagentdiag_term_seen.load(Ordering::Acquire) {
            println!(
                "[CAGENTDIAG term-mm-release] tid={} cpu={} stage=done",
                self.tid(),
                Instruction::get_tp(),
            );
        }
    }

    pub fn do_exit(self: &Arc<Self>, code: usize) {
        if self.is_zombie() {
            return;
        }
        if crate::syscall::process::ptrace_defer_exit(self, code) {
            return;
        }
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::exit_enter(
            self.tid(),
            self.pid(),
            code,
            self.get_status() as usize,
        );
        // Zombie 必须晚发布，不能兼任“退出已开始”。fatal signal、exit_group
        // 或已入队的重复 runnable 可能在前一位调用者完成清理前再次到达。
        // CAS 将完整退出事务收敛为唯一所有者；失败者不得再修改 ThreadSet、
        // TASK_MANAGER、地址空间或父子关系。
        if self
            .exit_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            #[cfg(feature = "cagentdiag")]
            println!(
                "[ABRTDIAG exit-duplicate] tid={} cpu={} code={}",
                self.tid(),
                Instruction::get_tp(),
                code,
            );
            return;
        }
        // A tracer owns no tracee lifetime.  Detach or deliver EXITKILL before
        // this task disappears so a stopped tracee cannot remain orphaned.
        crate::syscall::process::ptrace_tracer_exit(self);
        #[cfg(feature = "cagentdiag")]
        if self.cagentdiag_term_seen.load(Ordering::Acquire) {
            println!(
                "[CAGENTDIAG term-exit-enter] tid={} cpu={} code={}",
                self.tid(),
                Instruction::get_tp(),
                code,
            );
        }
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::tracked_task_exit(self.tid());
        #[cfg(feature = "perfdiag")]
        {
            let now = crate::diag::perf::ticks();
            let (user_ns, kernel_ns) = self.perf_cpu_time_ns();
            let start = self.perf_exec_start.swap(0, Ordering::Relaxed);
            let class = self.perf_exec_class.swap(0, Ordering::Relaxed);
            let user_base = self.perf_exec_user_base_ns.swap(0, Ordering::Relaxed);
            let kernel_base = self.perf_exec_kernel_base_ns.swap(0, Ordering::Relaxed);
            if start != 0 {
                crate::diag::perf::record_exec_sample(
                    class,
                    now.wrapping_sub(start),
                    user_ns.saturating_sub(user_base),
                    kernel_ns.saturating_sub(kernel_base),
                );
            }
        }
        if self.tid() == INITPROC_PID {
            log::info!("[do_exit] initproc exited, shutting down gracefully");
            unsafe { Instruction::shutdown(false) }
        }
        log::info!("[do_exit] task {} exiting", self.tid());
        self.exit_code.store(code, Ordering::Release);
        #[cfg(feature = "diag")]
        crate::diag::record(
            crate::diag::EvKind::ThreadExit,
            self.tid() as u64,
            code as u64,
        );
        let mut group = self.thread_group.lock();
        let no_more_alive = group.begin_exit_cleanup(self.tid());
        if group.get_alive() == 0 && !group.group_exiting {
            group.group_exiting = true;
            group.group_exit_code = code;
        }
        let final_exit_code = group.group_exit_code;
        #[cfg(feature = "cagentdiag")]
        if final_exit_code == ((crate::signal::SIGABRT & 0x7f) | 0x80) {
            println!(
                "[ABRTDIAG exit-begin] tid={} cpu={} owner={} alive={} inflight={} members={} task={:#x} sig={:#x} sig_strong={}",
                self.tid(),
                Instruction::get_tp(),
                no_more_alive,
                group.alive,
                group.exit_cleanup_inflight,
                group.len(),
                Arc::as_ptr(self) as usize,
                Arc::as_ptr(&self.sig_manager) as usize,
                Arc::strong_count(&self.sig_manager),
            );
        }
        drop(group);
        if no_more_alive {
            crate::syscall::fs::release_all_posix_locks(self.pid());
            crate::syscall::fd::notify_pidfd_exit(self);
        }
        #[cfg(feature = "cagentdiag")]
        let cagentdiag_id = if no_more_alive {
            let id = CAGENTDIAG_EXIT_SEQ.fetch_add(1, Ordering::Relaxed);
            // agent_lite 的整个子树和所有非零状态必须完整打印，不得采样；
            // 只有无关的成功退出继续使用首项/2^N 抽样控制串口规模。
            (crate::diag::cagent::tracked_agent_root(self.tid()) != 0
                || crate::diag::cagent::tracked_shutdown_chain(self.tid())
                || final_exit_code != 0
                || id < 8
                || id.is_power_of_two())
            .then_some(id)
        } else {
            None
        };
        #[cfg(feature = "cagentdiag")]
        if no_more_alive {
            crate::diag::cagent::tracked_exit_source(self.tid(), "do_exit-final", final_exit_code);
        }
        #[cfg(feature = "cagentdiag")]
        if let Some(id) = cagentdiag_id {
            println!(
                "[CAGENTDIAG exit-enter] id={} tid={} cpu={} code={}",
                id,
                self.tid(),
                Instruction::get_tp(),
                final_exit_code,
            );
        }
        if no_more_alive {
            #[cfg(feature = "cagentdiag")]
            if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                println!(
                    "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=timers-enter",
                    self.tid(),
                    Instruction::get_tp(),
                );
            }
            // A zombie leader can remain strongly owned by its parent until
            // wait4 reaps it.  Explicitly invalidate process timers here so a
            // periodic callback cannot keep rescheduling throughout that
            // zombie interval merely because its Weak process owner upgrades.
            self.with_mut_posix_timers(|registry| registry.invalidate_all());
            #[cfg(feature = "cagentdiag")]
            if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                println!(
                    "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=timers-done",
                    self.tid(),
                    Instruction::get_tp(),
                );
            }
        }
        self.mm_release();
        #[cfg(feature = "cagentdiag")]
        if final_exit_code == ((crate::signal::SIGABRT & 0x7f) | 0x80) {
            println!(
                "[ABRTDIAG exit-mm-done] tid={} cpu={}",
                self.tid(),
                Instruction::get_tp(),
            );
        }

        // ★[僵尸泄漏根治·对齐 Linux release_task] 非组长线程退出后立即自摘表。
        //
        // 实测（perfdiag `[PX] zomb-cls`）：僵尸 100% 是非组长线程（leader=0），
        // 且同一进程的多个 tid 一起堆积；全程走势为「活任务数恒定、僵尸 3→120
        // 单调爬升」，约 1 个/crate，BuildStorm 段 8% 的任务退出后永不摘表。
        //
        // 根因：全仓 `remove_task` 只有 3 个调用点，`do_exit` 自己不摘任何东西，
        // 唯一正常出口是父进程 reap 整个进程（`find_waitable_child` 要求
        // `is_zombie && alive == 0`，即**单个死线程永远不会被独立回收**）。
        // rustc 用线程池、进程活几十秒，期间死线程持续堆积 ⇒ 无界泄漏。
        // 每个滞留僵尸还钉住 TCB 与整份 TrapContext（`mm_release` 只清
        // clear_child_tid/robust list，不释放地址空间）。
        //
        // Linux 的 `release_task` 正是在非 leader 线程退出时立即释放。这里对齐。
        //
        // 三个约束缺一不可：
        //   ① 只对**非组长**：组长要留着让父进程 wait4 取退出码。
        //   ② 只对**非最后一个存活线程**：最后一个承载整进程退出语义。
        //   ③ **members 与 TASK_MANAGER 必须同时摘**：reap 侧
        //      (`reap_waited_child`) 是先从 `iter_tid()` 收集 tid 再逐个
        //      `remove_task`，只摘一处会让两者不一致。
        // pthread_join 不受影响：它走 `mm_release` 里的 clear_child_tid futex
        // 唤醒，不查任务表。tgkill 到已退出线程返回 ESRCH，正是期望语义。
        // 锁序与 reap 侧一致（thread_group → 释放 → TASK_MANAGER，不嵌套）；
        // 本线程仍被正在执行的 future 持有的 Arc 保活，摘表不会导致提前析构。
        let remove_nonfinal_member = !no_more_alive && !self.is_leader();
        // 尚未释放父进程的 vfork 子必须仍是独立单线程进程；成功
        // exec 后完成位已单调置位，但历史 Arc 会继续留在 TCB 中，
        // 此后该普通进程可以合法创建线程。
        // sys_clone rejects creating descendants while an unfinished vfork
        // completion owns the shared parent VM.  If a pre-existing or raced
        // state nevertheless reaches exit, keep the parent blocked until the
        // final member releases the VM instead of panicking the kernel.
        if self
            .vfork_done
            .as_ref()
            .is_some_and(|vfd| !vfd.is_done() && !no_more_alive)
        {
            log::error!(
                "multi-threaded vfork child {} exiting before final VM user",
                self.tid()
            );
        }
        #[cfg(feature = "cagentdiag")]
        if self.cagentdiag_term_seen.load(Ordering::Acquire) {
            println!(
                "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=vm-empty-enter",
                self.tid(),
                Instruction::get_tp(),
            );
        }

        // ★[FIX #1 · 对齐 Linux exit_mm/exit_mmap] 退出即释放本任务对地址空间的强引用，
        //   立刻归还页表 + 匿名/COW 帧，而不是拖到父进程 wait4 reap（TCB 最后一个 Arc 落地）
        //   才释放。rustc 用线程池、进程活几十秒，其间"已结束但未回收"的僵尸线程会一直钉住
        //   数 GB 常驻内存 ⇒ -j12 因此 OOM。这里把释放点从 reap 提前到 exit。
        //
        //   为什么必须**每个退出线程都换出**（而非只在最后一个线程做）：CLONE_THREAD 线程组
        //   的每个成员各自在 vm_space 字段持有同一个 mm 的一份 Arc 克隆。只要哪个死线程的
        //   字段还攥着旧 Arc，refcount 就到不了 0、mm 永不释放——直到所有兄弟 TCB 在 reap 时
        //   一并析构，等于没提前。所以每个线程退出时都必须放掉自己那一份（正是 Linux 每个
        //   线程 exit_mm 递减 mm_users 的语义）。
        //
        //   安全性完全托付给 Arc 引用计数 + `Drop for UserAddrSpace`：
        //   * 替换旧 Arc 只在这是该 mm 的**最后一个强引用**时才触发其 Drop。CLONE_VM 兄弟、
        //     CLONE_THREAD 线程组、vfork 父都各持一份同一个 Arc，refcount>1 时替换只做 -1、
        //     不释放，兄弟/父安然无恙——正是任务要求的"drop the ref; frees only if last"。
        //   * `Drop for UserAddrSpace`（uvm.rs）本就是 reap 时走的同一条销毁路径：它先处理
        //     MAP_SHARED 脏页并按 RV 需要退休 ASID，再切离本核活动根、收集用户帧和页表帧，最后同步
        //     击落所有在线核并等待 ACK，确认没有硬件翻译仍能访问这些帧后才立即归还。
        //     因此把释放点提前到 exit 不会弱化 stale-TLB-after-free 的保护。
        //   * COW 帧是 `StrongArc` 共享的：放掉本任务这一份只递减引用计数，仍被子进程页表
        //     映射的帧不会被抽走。
        //
        //   时序约束（缺一不可，均已满足）：在 `mm_release`（clear_child_tid / robust list
        //   仍需读旧用户内存）与 vfork 父恢复之后——此后本任务不再触碰用户内存。换入一个空壳
        //   地址空间（仅一枚根页表帧；僵尸绝不会再被调度激活）而非置空，使 `get_vm_space()`
        //   对僵尸仍返回合法（空）空间：wait4 只读 exit_code、pthread_join 走 mm_release 的
        //   clear_child_tid futex 唤醒、procfs 读 /proc/<pid>/maps 得到空表——与 Linux 僵尸
        //   语义一致，零 panic 风险。锁序：短临界区仅持 `vm_space_slot`（与跨核 procfs 的
        //   `get_vm_space_arc` Owned 慢路互斥），旧 Arc 的 Drop 在锁外发生。
        // ★[OOM 不陪葬] 置空僵尸地址空间要一枚根页表帧。帧耗尽时【放弃这项优化】、
        //   保留原地址空间(等父进程 wait4 回收时一并释放),而不是为一枚帧 panic 整机。
        // ★★[2026-07-26 楔死根因·实测定罪] 空壳【必须】带内核高半区,不能用裸 try_new。
        //   上面那句"僵尸绝不会再被调度激活"的假设是错的:退出线程可能还有一个 Runnable
        //   挂在就绪队列里被再 poll 一次 → switch_page_table 激活这个空壳 →
        //   根表内核高半区全零 → 下一条取指就在 stvec 缺页 → sepc=stvec=stval 的
        //   【递归取指缺页风暴】,中断永远进不来,该核静默死亡。
        //   实测现场(r4): satp=0x80067000000c0151 asid=103 根PPN=0xc0151 根表下标258,
        //     本页表该项 bits=0x0(从未拷贝) 而内核页表同项 bits=0x2b46d001(有效)。
        //     bits 全零而非乱值,正好排除"帧被复用",把根因钉死在创建路径。
        //   代价:一次 256 项 PTE memcpy(2KB),每线程退出一次,可忽略。
        let released_space = {
            let _slot = self.vm_space_slot.lock();
            #[cfg(feature = "cagentdiag")]
            if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                println!(
                    "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=vm-slot-locked",
                    self.tid(),
                    Instruction::get_tp(),
                );
            }
            shared_zombie_vm_space().map(|empty| {
                #[cfg(feature = "cagentdiag")]
                if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                    println!(
                        "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=vm-empty-ready",
                        self.tid(),
                        Instruction::get_tp(),
                    );
                }
                #[cfg(feature = "cagentdiag")]
                if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                    println!(
                        "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=vm-arc-ready",
                        self.tid(),
                        Instruction::get_tp(),
                    );
                }
                let released = core::mem::replace(self.vm_space.exclusive_access(), empty);
                #[cfg(feature = "cagentdiag")]
                if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                    println!(
                        "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=vm-replaced",
                        self.tid(),
                        Instruction::get_tp(),
                    );
                }
                released
            })
        };
        #[cfg(feature = "cagentdiag")]
        if let Some(id) = cagentdiag_id {
            println!(
                "[CAGENTDIAG exit-drop-begin] id={} tid={} cpu={} replaced={}",
                id,
                self.tid(),
                Instruction::get_tp(),
                released_space.is_some(),
            );
        }
        drop(released_space);
        #[cfg(feature = "cagentdiag")]
        if final_exit_code == ((crate::signal::SIGABRT & 0x7f) | 0x80) {
            println!(
                "[ABRTDIAG exit-vm-done] tid={} cpu={} process_owner={}",
                self.tid(),
                Instruction::get_tp(),
                no_more_alive,
            );
        }
        #[cfg(feature = "cagentdiag")]
        if let Some(id) = cagentdiag_id {
            println!(
                "[CAGENTDIAG exit-drop-end] id={} tid={} cpu={}",
                id,
                self.tid(),
                Instruction::get_tp(),
            );
        }

        let process_pid = self.pid();
        let leader = self.get_leader();
        if no_more_alive {
            let pid_namespace = self.pid_namespace();
            if pid_namespace.parent().is_some() && self.namespace_pid() == 1 {
                pid_namespace.mark_init_exiting(process_pid);
                // Namespace init is the reaper and lifetime anchor. Once it
                // exits, Linux makes every process visible in this namespace
                // (including nested descendants) unconditionally fatal and
                // rejects later forks into the dead namespace.
                for target in TASK_MANAGER.tasks_group() {
                    if !target.is_leader()
                        || target.pid() == process_pid
                        || pid_namespace.visible_id(target.pid()).is_none()
                        || target.is_zombie()
                    {
                        continue;
                    }
                    #[cfg(feature = "smp")]
                    target.pending_exit.store(true, Ordering::Release);
                    target.recv_sigs_process_level(SigInfo {
                        si_signo: SIGKILL,
                        si_code: SigInfo::KERNEL,
                        si_pid: Some(0),
                        ..SigInfo::default()
                    });
                }
            }
            crate::ipc::sysv::sem_process_exit(
                process_pid as i32,
                self.namespace_pid() as i32,
                self.ipc_namespace().id(),
            );
            crate::syscall::aio::aio_process_exit(process_pid);
            crate::syscall::compat::compat_process_exit(process_pid);
            crate::syscall::misc::prctl_process_exit(process_pid);
            crate::syscall::misc::keyring_process_exit(process_pid);
            crate::syscall::mm::pkey_process_exit(process_pid);
            crate::syscall::userfaultfd::userfaultfd_process_exit(process_pid);
            cleanup_loop_device_on_task_exit(process_pid);
            self.with_mut_children(|kids| {
                if kids.is_empty() {
                    return;
                }
                let new_parent = crate::syscall::misc::find_child_reaper(self);

                // Publish adopted children as one transaction.  Keep the new
                // parent's children table locked until every child points back
                // to it, so a waiter can never observe a half-reparented tree.
                // Insert before changing parent: an exiting child that still
                // notifies the old parent is covered by the post-update zombie
                // snapshot below; one that observes the new parent is already
                // visible in the new table when its notification is delivered.
                let mut adopted = new_parent.children.lock();
                adopted.extend(kids.clone());
                for kid in kids.values() {
                    *kid.parent.lock() = Some(Arc::downgrade(&new_parent));
                }
                let any_zombie = kids.values().any(|kid| kid.is_zombie());
                kids.clear();
                drop(adopted);

                // Notify only after the new table becomes observable.  Signal
                // bitmap coalescing is now harmless: every zombie covered by
                // this wake is already discoverable by find_waitable_child.
                if any_zombie {
                    new_parent.recv_sigs_process_level(SigInfo {
                        si_signo: SIGCHLD,
                        si_code: SigInfo::CLD_EXITED,
                        si_pid: None,
                        ..SigInfo::default()
                    });
                }
            });
            // ★[退出串行化修复] 不在持 fd_table 锁期间析构 File：clear() 会就地 drop 所有 Arc<File>，
            //   触发 Ext4NativeInode::drop → flush_dirty_pages → 同步 WFI 块 I/O，整段持锁；多进程
            //   并发退出(iozone -t4 收尾)时被钉在各自 fd_table 锁上跨慢 I/O。改 mem::take 把条目搬出锁外，
            //   锁立刻释放，File drop / inode flush 在锁外发生，恢复退出期并行。
            let drained = self.with_mut_fd_table(|ft| core::mem::take(&mut ft.fd_table));
            for entry in drained.iter().flatten() {
                crate::syscall::fd::notify_inotify_close(&entry.file);
            }
            drop(drained);
            // wait4 reports the process leader stored in the parent's children
            // map.  If another worker is the last thread, publish the final
            // group exit status to that leader before making it claimable.
            leader.exit_code.store(final_exit_code, Ordering::Release);
        }

        // Every member publishes Zombie only after its own futex/VM cleanup.
        // Keep the thread-group lock from this store through the possible
        // Ready/SIGCHLD transition: find_waitable_child takes the same lock, so
        // the parent cannot clear the group while another exit transaction is
        // still running or before the wakeup has been queued.
        let mut exit_group = self.thread_group.lock();
        #[cfg(feature = "cagentdiag")]
        if self.cagentdiag_term_seen.load(Ordering::Acquire) {
            println!(
                "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=zombie-publish",
                self.tid(),
                Instruction::get_tp(),
            );
        }
        self.set_zombie();
        if remove_nonfinal_member {
            // Stay visible to exec/group iteration until every per-thread
            // cleanup step is complete and Zombie is published.
            exit_group.remove_already_not_alive(self);
        }
        if no_more_alive {
            exit_group.mark_process_cleanup_done(self.tid());
        }
        let publish_reap_ready = exit_group.finish_exit_cleanup(self.tid());
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::exit_zombie(
            self.tid(),
            process_pid,
            final_exit_code,
            publish_reap_ready,
            exit_group.len(),
            exit_group.get_alive(),
        );
        #[cfg(feature = "cagentdiag")]
        if final_exit_code == ((crate::signal::SIGABRT & 0x7f) | 0x80) {
            println!(
                "[ABRTDIAG exit-finish] tid={} cpu={} publish_ready={} alive={} inflight={} members={}",
                self.tid(),
                Instruction::get_tp(),
                publish_reap_ready,
                exit_group.alive,
                exit_group.exit_cleanup_inflight,
                exit_group.len(),
            );
        }
        if publish_reap_ready {
            // vfork completion and SIGCHLD belong to the process, not to the
            // member that happened to consume the final live slot.  Under
            // concurrent exit_group the last cleanup finisher can be a
            // different thread, so use the retained leader Arc.
            if let Some(vfd) = leader.vfork_done.as_ref().filter(|vfd| !vfd.is_done()) {
                vfd.complete();
            }
            #[cfg(feature = "cagentdiag")]
            if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                println!(
                    "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=reap-ready",
                    self.tid(),
                    Instruction::get_tp(),
                );
            }
            leader.notify_parent_with_pid(process_pid);
            #[cfg(feature = "cagentdiag")]
            if self.cagentdiag_term_seen.load(Ordering::Acquire) {
                println!(
                    "[CAGENTDIAG term-exit-stage] tid={} cpu={} stage=parent-notified",
                    self.tid(),
                    Instruction::get_tp(),
                );
            }
            #[cfg(feature = "cagentdiag")]
            if let Some(id) = cagentdiag_id {
                println!(
                    "[CAGENTDIAG exit-published] id={} tid={} cpu={} pid={}",
                    id,
                    self.tid(),
                    Instruction::get_tp(),
                    process_pid,
                );
            }
        }
        // Releasing the no-IRQ guard may immediately deliver a pending timer
        // interrupt.  Zombie is now authoritative for this member; if Ready
        // was published, every sibling cleanup and process-wide teardown is
        // authoritative as well.
        drop(exit_group);
        if remove_nonfinal_member {
            crate::task::manager::TASK_MANAGER.remove_task(self.tid());
        }
    }

    pub fn do_group_exit(self: &Arc<Self>, mut code: usize) {
        #[cfg(feature = "smp")]
        self.exec_gate.begin_group_exit();
        #[cfg(feature = "cagentdiag")]
        if self.cagentdiag_term_seen.load(Ordering::Acquire) {
            let (alive, members, exiting) = self
                .with_thread_group(|group| (group.get_alive(), group.len(), group.group_exiting));
            println!(
                "[CAGENTDIAG term-group-exit] tid={} cpu={} code={} alive={} members={} exiting={}",
                self.tid(),
                Instruction::get_tp(),
                code,
                alive,
                members,
                exiting,
            );
        }
        let targets = {
            let mut group = self.thread_group.lock();
            if group.group_exiting {
                code = group.group_exit_code;
                Vec::new()
            } else {
                group.group_exiting = true;
                group.group_exit_code = code;
                group
                    .iter()
                    .filter(|member| member.tid() != self.tid() && !member.is_zombie())
                    .collect::<Vec<_>>()
            }
        };
        #[cfg(feature = "cagentdiag")]
        let abrt_group_exit = code == ((crate::signal::SIGABRT & 0x7f) | 0x80);
        #[cfg(feature = "cagentdiag")]
        if abrt_group_exit {
            println!(
                "[ABRTDIAG group-enter] tid={} cpu={} targets={}",
                self.tid(),
                Instruction::get_tp(),
                targets.len(),
            );
        }
        let process_pid = self.pid();
        for member in targets {
            // Wake may synchronously enter scheduler code that observes the
            // thread group.  Never call it while holding the group lock.
            if member.is_zombie() {
                continue;
            }
            #[cfg(feature = "cagentdiag")]
            if abrt_group_exit {
                println!(
                    "[ABRTDIAG group-signal-begin] source={} target={} target_cpu={} state={}",
                    self.tid(),
                    member.tid(),
                    member.processor_id(),
                    member.get_status() as u8,
                );
            }
            #[cfg(feature = "smp")]
            member.pending_exit.store(true, Ordering::Release);
            member.recv_sigs(SigInfo {
                si_signo: SIGKILL,
                si_code: SigInfo::KERNEL,
                si_pid: Some(process_pid),
                ..SigInfo::default()
            });
            #[cfg(feature = "cagentdiag")]
            if abrt_group_exit {
                println!(
                    "[ABRTDIAG group-signal-end] source={} target={}",
                    self.tid(),
                    member.tid(),
                );
            }
        }
        #[cfg(feature = "cagentdiag")]
        if abrt_group_exit {
            println!(
                "[ABRTDIAG group-self-exit] tid={} cpu={}",
                self.tid(),
                Instruction::get_tp(),
            );
        }
        self.do_exit(code)
    }

    /// Publish the process exit only after this task has completely detached
    /// from its executing hart.  `do_exit` deliberately stops at `Exiting` on
    /// SMP; this scheduler-side boundary closes the second half of the
    /// lifecycle transaction.
    #[cfg(feature = "smp")]
    pub(crate) fn finish_scheduler_exit(self: &Arc<Self>) -> bool {
        let publish_reap_ready = {
            let mut group = self.thread_group.lock();
            group.finish_scheduler_exit(self.tid())
        };
        publish_reap_ready
    }

    /// Complete the externally visible half of the final scheduler exit.
    ///
    /// The caller has already committed `ReapState::Ready` with interrupts
    /// disabled, then restored interrupts.  Waker scheduling and cross-hart
    /// notification must happen only in this latter phase.
    #[cfg(feature = "smp")]
    pub(crate) fn publish_scheduler_exit(self: &Arc<Self>) {
        let process_pid = self.pid();
        let leader = self.get_leader();
        if let Some(vfd) = leader.vfork_done.as_ref().filter(|vfd| !vfd.is_done()) {
            vfd.complete();
        }
        #[cfg(feature = "cagentdiag")]
        println!(
            "[CAGENTDIAG scheduler-exit-published] tid={} cpu={} pid={}",
            self.tid(),
            Instruction::get_tp(),
            process_pid,
        );
        leader.notify_parent_with_pid(process_pid);
    }

    pub fn get_raw_vm_ptr(&self) -> usize {
        let vm_space = self.get_vm_space();
        Arc::as_ptr(vm_space.as_arc()) as usize
    }
}

/// 统计一个任务（进程）的耗时
impl TaskBlock {
    /// Account one real scheduler switch-in and, after the first placement,
    /// a migration only when the selected CPU actually changes.
    #[inline]
    pub fn record_perf_switch(&self, cpu: usize) {
        self.perf_context_switches.fetch_add(1, Ordering::Relaxed);
        let previous = self.perf_last_cpu.swap(cpu, Ordering::Relaxed);
        if previous != usize::MAX && previous != cpu {
            self.perf_cpu_migrations.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Account one user page fault.
    #[inline]
    pub fn record_perf_page_fault(&self) {
        self.perf_page_faults.fetch_add(1, Ordering::Relaxed);
    }

    /// Promote the current fault to a major fault once real backing I/O starts.
    #[inline]
    pub fn record_perf_major_fault(&self) {
        self.perf_major_faults.fetch_add(1, Ordering::Relaxed);
    }

    /// Return process-wide software counters by summing the live thread group.
    pub fn process_perf_counters(&self) -> (u64, u64, u64, u64) {
        let detached = (
            self.perf_context_switches.load(Ordering::Relaxed),
            self.perf_cpu_migrations.load(Ordering::Relaxed),
            self.perf_page_faults.load(Ordering::Relaxed),
            self.perf_major_faults.load(Ordering::Relaxed),
        );
        self.with_thread_group(|group| {
            let counters = group.iter().fold((0, 0, 0, 0), |acc, member| {
                (
                    acc.0 + member.perf_context_switches.load(Ordering::Relaxed),
                    acc.1 + member.perf_cpu_migrations.load(Ordering::Relaxed),
                    acc.2 + member.perf_page_faults.load(Ordering::Relaxed),
                    acc.3 + member.perf_major_faults.load(Ordering::Relaxed),
                )
            });
            // A perf fd pins its target after the final thread has detached
            // from ThreadSet.  The TaskBlock still contains the final software
            // counters and must remain readable until the perf fd is closed.
            if group.len() == 0 {
                detached
            } else {
                counters
            }
        })
    }

    /// 把进程内全部线程的时间对（用户态、内核态）累加求和
    pub fn process_time_pair(&self) -> (Duration, Duration) {
        let detached = self.with_time_recorder(TimeRecorder::time_pair);
        self.with_thread_group(|group| -> (Duration, Duration) {
            group
                .iter()
                .map(|member| member.with_time_recorder(TimeRecorder::time_pair))
                .reduce(|acc, cur| (acc.0 + cur.0, acc.1 + cur.1))
                .unwrap_or(detached)
        })
    }
    /// 把进程内全部线程的用户态耗时累加求和
    pub fn process_user_time(&self) -> Duration {
        let detached = self.with_time_recorder(TimeRecorder::user_time);
        self.with_thread_group(|group| -> Duration {
            group
                .iter()
                .map(|member| member.with_time_recorder(TimeRecorder::user_time))
                .reduce(core::ops::Add::add)
                .unwrap_or(detached)
        })
    }
    /// 把进程内全部线程的 cpu 耗时累加求和
    pub fn process_cpu_time(&self) -> Duration {
        let detached = self.with_time_recorder(TimeRecorder::processor_time);
        self.with_thread_group(|group| -> Duration {
            group
                .iter()
                .map(|member| member.with_time_recorder(TimeRecorder::processor_time))
                .reduce(core::ops::Add::add)
                .unwrap_or(detached)
        })
    }
}

#[derive(Copy, Clone, PartialEq)]
#[repr(u8)]
///
pub enum RunState {
    /// 已就绪，等待被调度运行
    Ready,
    /// 正在运行中
    Running,
    /// 已退出（exit），但 TCB 尚未被回收
    Zombie,
    /// 因收到停止信号而被挂停
    Stopped,
    /// 正在等待事件，且可被中断
    Interruptable,
    /// 正在等待事件，但不可被中断
    UnInterruptable,
}

impl RunState {
    #[inline(always)]
    fn from_raw(raw: u8) -> Self {
        match raw {
            value if value == Self::Ready as u8 => Self::Ready,
            value if value == Self::Running as u8 => Self::Running,
            value if value == Self::Zombie as u8 => Self::Zombie,
            value if value == Self::Stopped as u8 => Self::Stopped,
            value if value == Self::Interruptable as u8 => Self::Interruptable,
            value if value == Self::UnInterruptable as u8 => Self::UnInterruptable,
            _ => panic!("invalid task run state: raw={raw}"),
        }
    }
}

bitflags! {
    // ★[决赛 -smp 8] 4 核→8 核:全部位由 MAX_PROCESSORS 推导(CPU_ALL = (1<<N)-1),不再硬编码 0b1111。
    #[repr(C)]
    pub struct CpuMask: usize {
        const CPU0 = 0b0000_0001;
        const CPU1 = 0b0000_0010;
        const CPU2 = 0b0000_0100;
        const CPU3 = 0b0000_1000;
        const CPU4 = 0b0001_0000;
        const CPU5 = 0b0010_0000;
        const CPU6 = 0b0100_0000;
        const CPU7 = 0b1000_0000;
        // ★[决赛 LA -smp 12 · 2026-07-25] 补 CPU8..CPU15:官方 LA 已改 -smp 12,
        //   MAX_PROCESSORS 抬到 16,下方编译期自检要求具名位覆盖到上限。
        const CPU8 = 1usize << 8;
        const CPU9 = 1usize << 9;
        const CPU10 = 1usize << 10;
        const CPU11 = 1usize << 11;
        const CPU12 = 1usize << 12;
        const CPU13 = 1usize << 13;
        const CPU14 = 1usize << 14;
        const CPU15 = 1usize << 15;
        const CPU_ALL = (1usize << hal::board::MAX_PROCESSORS) - 1;
    }
}
// 编译期自检:CpuMask 单核位必须覆盖 MAX_PROCESSORS(上限再抬时在此报错提醒补位)。
const _: () = assert!(hal::board::MAX_PROCESSORS <= 16);

/// 把 cpu 编号换算成对应的掩码
/// ★[决赛 -smp 8] 由 MAX_PROCESSORS 推导:id<N → 1<<id;id==N → 全集(历史语义:无亲和);越界 → 0。
pub fn get_cpu_mask(id: usize) -> usize {
    if id < hal::board::MAX_PROCESSORS {
        1usize << id
    } else if id == hal::board::MAX_PROCESSORS {
        CpuMask::CPU_ALL.bits()
    } else {
        0
    }
}
/// 把 cpu 掩码换算回对应的编号
/// ★[决赛 -smp 8] 由 MAX_PROCESSORS 推导:全集 → MAX_PROCESSORS(无亲和);单一位 → 该核号;
///   其余(多位部分集/0) → 0,语义与原表驱动等价。
pub fn turn_cpu_mask_to_id(mask: usize) -> usize {
    if mask == CpuMask::CPU_ALL.bits() {
        hal::board::MAX_PROCESSORS
    } else if mask != 0 && mask & (mask - 1) == 0 && mask <= CpuMask::CPU_ALL.bits() {
        mask.trailing_zeros() as usize
    } else {
        0
    }
}
