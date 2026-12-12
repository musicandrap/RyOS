//! 系统调用层实现
//!
//! 所有系统调用都汇聚到唯一入口 [`syscall()`]。当用户态通过 `ecall`
//! 指令请求一次系统调用时就会进入这里：CPU 此时抛出 “Environment call
//! from U-mode” 异常，由 [`crate::trap::trap_handler`] 的相应分支接管。
//!
//! 设计上每个系统调用都拆成独立函数，命名规则是前缀 `sys_` 加上调用名。
//! 这类函数分散在各个子模块里，新增系统调用时也应遵循同样的写法。

#[derive(FromRepr, Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
#[allow(non_camel_case_types)]
pub enum SyscallNum {
    SYSCALL_IO_SETUP = 0,
    SYSCALL_IO_DESTROY = 1,
    SYSCALL_IO_SUBMIT = 2,
    SYSCALL_IO_CANCEL = 3,
    SYSCALL_IO_GETEVENTS = 4,
    SYSCALL_SETXATTR = 5,
    SYSCALL_LSETXATTR = 6,
    SYSCALL_FSETXATTR = 7,
    SYSCALL_GETXATTR = 8,
    SYSCALL_LGETXATTR = 9,
    SYSCALL_FGETXATTR = 10,
    SYSCALL_LISTXATTR = 11,
    SYSCALL_LLISTXATTR = 12,
    SYSCALL_FLISTXATTR = 13,
    SYSCALL_REMOVEXATTR = 14,
    SYSCALL_LREMOVEXATTR = 15,
    SYSCALL_FREMOVEXATTR = 16,
    SYSCALL_GETCWD = 17,
    SYSCALL_LOOKUP_DCOOKIE = 18,
    SYSCALL_EVENTFD = 19,
    SYSCALL_EPOLL_CREATE1 = 20,
    SYSCALL_EPOLL_CTL = 21,
    SYSCALL_EPOLL_PWAIT = 22,
    SYSCALL_DUP = 23,
    SYSCALL_DUP3 = 24,
    SYSCALL_FCNTL = 25,
    SYSCALL_INOTIFY_INIT1 = 26,
    SYSCALL_INOTIFY_ADD_WATCH = 27,
    SYSCALL_INOTIFY_RM_WATCH = 28,
    SYSCALL_IOCTL = 29,
    SYSCALL_IOPRIO_SET = 30,
    SYSCALL_IOPRIO_GET = 31,
    SYSCALL_FLOCK = 32,
    SYSCALL_MKNODAT = 33,
    SYSCALL_MKDIR = 34,
    SYSCALL_UNLINKAT = 35,
    SYSCALL_SYMLINKAT = 36,
    SYSCALL_LINKAT = 37,
    SYSCALL_RENAMEAT = 38,
    SYSCALL_UMOUNT2 = 39,
    SYSCALL_MOUNT = 40,
    SYSCALL_PIVOT_ROOT = 41,
    SYSCALL_NFSSERVCTL = 42,
    SYSCALL_STATFS = 43,
    SYSCALL_FSTATFS = 44,
    SYSCALL_TRUNCATE = 45,
    SYSCALL_FTRUNCATE = 46,
    SYSCALL_FALLOCATE = 47,
    SYSCALL_FACCESSAT = 48,
    SYSCALL_CHDIR = 49,
    SYSCALL_FCHDIR = 50,
    SYSCALL_CHROOT = 51,
    SYSCALL_FCHMOD = 52,
    SYSCALL_FCHMODAT = 53,
    SYSCALL_FCHOWNAT = 54,
    SYSCALL_FCHOWN = 55,
    SYSCALL_OPENAT = 56,
    SYSCALL_CLOSE = 57,
    SYSCALL_VHANGUP = 58,
    SYSCALL_PIPE = 59,
    SYSCALL_QUOTACTL = 60,
    SYSCALL_GETDENTS = 61,
    SYSCALL_LSEEK = 62,
    SYSCALL_READ = 63,
    SYSCALL_WRITE = 64,
    SYSCALL_READV = 65,
    SYSCALL_WRITEV = 66,
    SYSCALL_PREAD = 67,
    SYSCALL_PWRITE = 68,
    SYSCALL_PREADV = 69,
    SYSCALL_PWRITEV = 70,
    SYSCALL_SENDFILE = 71,
    SYSCALL_PSELECT6 = 72,
    SYSCALL_PPOLL = 73,
    SYSCALL_SIGNALFD = 74,
    SYSCALL_VMSPLICE = 75,
    SYSCALL_SPLICE = 76,
    SYSCALL_TEE = 77,
    SYSCALL_READLINKAT = 78,
    SYSCALL_FSTATAT = 79,
    SYSCALL_FSTAT = 80,
    SYSCALL_SYNC = 81,
    SYSCALL_FSYNC = 82,
    SYSCALL_FDATASYNC = 83,
    SYSCALL_SYNC_FILE_RANGE = 84,
    SYSCALL_TIMERFD_CREATE = 85,
    SYSCALL_UNSHARE = 97,
    SYSCALL_TIMERFD_SETTIME = 86,
    SYSCALL_TIMERFD_GETTIME = 87,
    SYSCALL_UTIMENSAT = 88,
    SYSCALL_ACCT = 89,
    SYSCALL_CAPGET = 90,
    SYSCALL_CAPSET = 91,
    SYSCALL_PERSONALITY = 92,
    SYSCALL_EXIT = 93,
    SYSCALL_EXIT_GROUP = 94,
    // 第七次改动-11：把 `waitid(2)` 的调用号纳入表中。
    // 改前：94 号 `SYSCALL_EXIT_GROUP` 之后径直跳到 96 号 `SYSCALL_SET_TID_ADDRESS`。
    // 改后：插入 95 号 `SYSCALL_WAITID`，分发时负责把 `siginfo_t` 回填给用户。
    // 缘由：报告 P1-1 指出 waitid 是进程/信号场景的空白；当 glibc 偏好 waitid 路径而我们
    //   没登记时会直接 ENOSYS，拖累 exec/wait 一类 LTP 用例的长尾得分。
    SYSCALL_WAITID = 95,
    SYSCALL_SET_TID_ADDRESS = 96,
    SYSCALL_FUTEX = 98,
    SYSCALL_SET_ROBUST_LIST = 99,
    SYSCALL_GET_ROBUST_LIST = 100,
    SYSCALL_NANOSLEEP = 101,
    SYSCALL_GETITIMER = 102,
    SYSCALL_SETITIMER = 103,
    SYSCALL_KEXEC_LOAD = 104,
    SYSCALL_INIT_MODULE = 105,
    SYSCALL_DELETE_MODULE = 106,
    SYSCALL_TIMER_CREATE = 107,
    SYSCALL_TIMER_GETTIME = 108,
    SYSCALL_TIMER_GETOVERRUN = 109,
    SYSCALL_TIMER_SETTIME = 110,
    SYSCALL_TIMER_DELETE = 111,
    SYSCALL_CLOCK_SETTIME = 112,
    SYSCALL_CLOCK_GETTIME = 113,
    SYSCALL_CLOCK_GETRES = 114,
    SYSCALL_CLOCK_NANOSLEEP = 115,
    SYSCALL_SYSLOG = 116,
    SYSCALL_PTRACE = 117,
    SYSCALL_SCHED_SETPARAM = 118,
    SYSCALL_SCHED_SETSCHEDULER = 119,
    SYSCALL_SCHED_GETSCHEDULER = 120,
    SYSCALL_SCHED_GETPARAM = 121,
    SYSCALL_SCHED_SETAFFINITY = 122,
    SYSCALL_SCHED_GETAFFINITY = 123,
    SYSCALL_YIELD = 124,
    SYSCALL_SCHED_GET_PRIORITY_MAX = 125,
    SYSCALL_SCHED_GET_PRIORITY_MIN = 126,
    SYSCALL_SCHED_RR_GET_INTERVAL = 127,
    SYSCALL_RESTART_SYSCALL = 128,
    SYSCALL_KILL = 129,
    SYSCALL_TKILL = 130,
    SYSCALL_TGKILL = 131,
    SYSCALL_SIGALTSTACK = 132,
    SYSCALL_RT_SIGSUSPEND = 133,
    SYSCALL_RT_SIGACTION = 134,
    SYSCALL_RT_SIGPROCMASK = 135,
    SYSCALL_RT_SIGPENDING = 136,
    SYSCALL_RT_SIGTIMEDWAIT = 137,
    SYSCALL_RT_SIGQUEUEINFO = 138,
    SYSCALL_RT_SIGRETURN = 139,
    SYSCALL_SETPRIORITY = 140,
    SYSCALL_GETPRIORITY = 141,
    SYSCALL_REBOOT = 142,
    SYSCALL_SETREGID = 143,
    SYSCALL_SETGID = 144,
    SYSCALL_SETREUID = 145,
    SYSCALL_SETUID = 146,
    SYSCALL_SETRESUID = 147,
    SYSCALL_GETRESUID = 148,
    SYSCALL_SETRESGID = 149,
    SYSCALL_GETRESGID = 150,
    SYSCALL_SETFSUID = 151,
    SYSCALL_SETFSGID = 152,
    SYSCALL_TIMES = 153,
    SYSCALL_SETPGID = 154,
    SYSCALL_GETPGID = 155,
    // 第七次改动-12：补上 `getsid(2)` 的调用号。
    // 改前：155 号 `SYSCALL_GETPGID` 后直接接到 157 号 `SYSCALL_SETSID`。
    // 改后：新增 156 号 `SYSCALL_GETSID`，分发到 `sys_getsid`。
    // 缘由：报告 P0-6 把 getsid 归入会话管理缺口；补齐后 glibc 探测会话时不会再撞上 ENOSYS。
    SYSCALL_GETSID = 156,
    SYSCALL_SETSID = 157,
    SYSCALL_GETGROUPS = 158,
    SYSCALL_SETGROUPS = 159,
    SYSCALL_UNAME = 160,
    SYSCALL_SETHOSTNAME = 161,
    SYSCALL_SETDOMAINNAME = 162,
    SYSCALL_GETRLIMIT = 163,
    SYSCALL_SETRLIMIT = 164,
    SYSCALL_GETRUSAGE = 165,
    SYSCALL_UMASK = 166,
    SYSCALL_PRCTL = 167,
    SYSCALL_GETCPU = 168,
    SYSCALL_GETTIMEOFDAY = 169,
    SYSCALL_SETTIMEOFDAY = 170,
    SYSCALL_ADJTIMEX = 171,
    SYSCALL_GETPID = 172,
    SYSCALL_GETPPID = 173,
    SYSCALL_GETUID = 174,
    SYSCALL_GETEUID = 175,
    SYSCALL_GETGID = 176,
    SYSCALL_GETEGID = 177,
    SYSCALL_GETTID = 178,
    SYSCALL_SYSINFO = 179,
    SYSCALL_MQ_OPEN = 180,
    SYSCALL_MQ_UNLINK = 181,
    SYSCALL_MQ_TIMEDSEND = 182,
    SYSCALL_MQ_TIMEDRECEIVE = 183,
    SYSCALL_MQ_NOTIFY = 184,
    SYSCALL_MQ_GETSETATTR = 185,
    SYSCALL_MSGGET = 186,
    SYSCALL_MSGCTL = 187,
    SYSCALL_MSGRCV = 188,
    SYSCALL_MSGSND = 189,
    SYSCALL_SEMGET = 190,
    SYSCALL_SEMCTL = 191,
    SYSCALL_SEMTIMEDOP = 192,
    SYSCALL_SEMOP = 193,
    SYSCALL_SHMGET = 194,
    SYSCALL_SHMCTL = 195,
    SYSCALL_SHMAT = 196,
    SYSCALL_SHMDT = 197,
    SYSCALL_SOCKET = 198,
    SYSCALL_SOCKETPAIR = 199,
    SYSCALL_BIND = 200,
    SYSCALL_LISTEN = 201,
    SYSCALL_ACCEPT = 202,
    SYSCALL_CONNECT = 203,
    SYSCALL_GETSOCKNAME = 204,
    SYSCALL_GETPEERNAME = 205,
    SYSCALL_SENDTO = 206,
    SYSCALL_RECVFROM = 207,
    SYSCALL_SETSOCKOPT = 208,
    SYSCALL_GETSOCKOPT = 209,
    SYSCALL_SHUTDOWN = 210,
    SYSCALL_SENDMSG = 211,
    SYSCALL_RECVMSG = 212,
    SYSCALL_READAHEAD = 213,
    SYSCALL_BRK = 214,
    SYSCALL_MUNMAP = 215,
    SYSCALL_MREMAP = 216,
    SYSCALL_ADDKEY = 217,
    SYSCALL_REQUEST_KEY = 218,
    SYSCALL_KEYCTL = 219,
    SYSCALL_CLONE = 220,
    SYSCALL_EXEC = 221,
    SYSCALL_MMAP = 222,
    SYSCALL_FADVISE64 = 223,
    SYSCALL_SWAPON = 224,
    SYSCALL_SWAPOFF = 225,
    SYSCALL_MPROTECE = 226,
    SYSCALL_MSYNC = 227,
    SYSCALL_MLOCK = 228,
    SYSCALL_MUNLOCK = 229,
    SYSCALL_MLOCKALL = 230,
    SYSCALL_MUNLOCKALL = 231,
    SYSCALL_MINCORE = 232,
    SYSCALL_MADSIVE = 233,
    SYSCALL_REMAP_FILE_PAGES = 234,
    SYSCALL_MBIND = 235,
    SYSCALL_GET_MEMPOLICY = 236,
    SYSCALL_SET_MEMPOLICY = 237,
    SYSCALL_MIGRATE_PAGES = 238,
    SYSCALL_MOVE_PAGES = 239,
    SYSCALL_RT_TGSIGQUEUEINFO = 240,
    SYSCALL_PERF_EVENT_OPEN = 241,
    SYSCALL_ACCEPT4 = 242,
    SYSCALL_RECVMMSG = 243,
    SYSCALL_ARCH_FLUSH_ICACHE = 259,
    SYSCALL_WAITPID = 260,
    SYSCALL_PRLIMIT64 = 261,
    SYSCALL_FANOTIFY_INIT = 262,
    SYSCALL_FANOTIFY_MARK = 263,
    SYSCALL_NAME_TO_HANDLE_AT = 264,
    SYSCALL_OPEN_BY_HANDLE_AT = 265,
    SYSCALL_CLOCKADJTIME = 266,
    SYSCALL_SYNCFS = 267,
    SYSCALL_SETNS = 268,
    SYSCALL_SENDMMSG = 269,
    SYSCALL_PROCESS_VM_READV = 270,
    SYSCALL_PROCESS_VM_WRITEV = 271,
    SYSCALL_KCMP = 272,
    SYSCALL_FINIT_MODULE = 273,
    SYSCALL_SCHED_SETATTR = 274,
    SYSCALL_SCHED_GETATTR = 275,
    SYSCALL_RENAMEAT2 = 276,
    SYSCALL_SECCOMP = 277,
    SYSCALL_GETRANDOM = 278,
    SYSCALL_MEMFD_CREATE = 279,
    SYSCALL_BPF = 280,
    SYSCALL_USERFAULTFD = 282,
    SYSCALL_MEMBARRIER = 283,
    SYSCALL_MLOCK2 = 284,
    SYSCALL_COPY_FILE_RANGE = 285,
    SYSCALL_PREADV2 = 286,
    SYSCALL_PWRITEV2 = 287,
    SYSCALL_PKEY_DISABLEACCESS = 288,
    SYSCALL_PKEYALLOC = 289,
    SYSCALL_PKEYFREE = 290,
    SYSCALL_STATX = 291,
    SYSCALL_IO_PGETEVENTS = 292,
    /// rseq requires migration/signal critical-section abort semantics.  Keep
    /// the ABI explicitly recognized but honestly unsupported so libc takes
    /// its safe fallback without entering the unknown-syscall logging path.
    SYSCALL_RSEQ = 293,
    SYSCALL_KEXEC_FILE_LOAD = 294,
    SYSCALL_EXECVEAT = 281,
    // 第七次改动-13：把 pidfd/io_uring/新版 Mount API/close_range 这批较新的调用号补全。
    // 改前：新 syscall 仅登记了 `IO_URING_SETUP/OPEN_TREE/FSOPEN/FSPICK/PIDFD_OPEN/CLONE3/FACCESSAT2`。
    // 改后：再加上 `PIDFD_SEND_SIGNAL/IO_URING_ENTER/IO_URING_REGISTER/MOVE_MOUNT/FSCONFIG/FSMOUNT`
    //   与 `CLOSE_RANGE/PIDFD_GETFD`。
    // 缘由：报告 P0-6/P2-2 强调 fd 类型覆盖优先于宽泛重构；登记齐这些后，LTP 的 fd 枚举
    //   与 glibc 探测路径不会再因未知 syscall 而被提前 ENOSYS 掐断。
    SYSCALL_PIDFD_SEND_SIGNAL = 424,
    SYSCALL_IO_URING_SETUP = 425,
    SYSCALL_IO_URING_ENTER = 426,
    SYSCALL_IO_URING_REGISTER = 427,
    SYSCALL_OPEN_TREE = 428,
    SYSCALL_MOVE_MOUNT = 429,
    SYSCALL_FSOPEN = 430,
    SYSCALL_FSCONFIG = 431,
    SYSCALL_FSMOUNT = 432,
    SYSCALL_FSPICK = 433,
    SYSCALL_PIDFD_OPEN = 434,
    SYSCALL_CLONE3 = 435,
    SYSCALL_CLOSE_RANGE = 436,
    SYSCALL_OPENAT2 = 437,
    SYSCALL_PIDFD_GETFD = 438,
    SYSCALL_FACCESSAT2 = 439,
    SYSCALL_PROCESS_MADVISE = 440,
    SYSCALL_EPOLL_PWAIT2 = 441,
    SYSCALL_QUOTACTL_FD = 443,
    SYSCALL_MOUNT_SETATTR = 442,
    /// Stateful secret-memory fd backed by anonymous tmpfs pages.
    SYSCALL_MEMFD_SECRET = 447,
    SYSCALL_PROCESS_MRELEASE = 448,
    SYSCALL_LANDLOCK_CREATE_RULESET = 444,
    SYSCALL_LANDLOCK_ADD_RULE = 445,
    SYSCALL_LANDLOCK_RESTRICT_SELF = 446,
    /// Linux futex2 vector wait ABI.
    SYSCALL_FUTEX_WAITV = 449,
    SYSCALL_SET_MEMPOLICY_HOME_NODE = 450,
    SYSCALL_CACHESTAT = 451,
    /// Linux generic ABI: unlike fchmodat(53), fchmodat2 has a fourth flags
    /// argument.  Keeping the two numbers separate is essential because the
    /// fourth register of syscall 53 is unspecified caller state.
    SYSCALL_FCHMODAT2 = 452,
    SYSCALL_MAP_SHADOW_STACK = 453,
    /// Linux futex2 bitset wake ABI.
    SYSCALL_FUTEX_WAKE = 454,
    /// Linux futex2 single-word wait ABI.
    SYSCALL_FUTEX_WAIT = 455,
    /// Linux futex2 compare-and-requeue ABI.
    SYSCALL_FUTEX_REQUEUE = 456,
    SYSCALL_STATMOUNT = 457,
    SYSCALL_LISTMOUNT = 458,
    SYSCALL_MSEAL = 462,
    SYSCALL_LSM_GET_SELF_ATTR = 459,
    SYSCALL_LSM_SET_SELF_ATTR = 460,
    SYSCALL_LSM_LIST_MODULES = 461,
    SYSCALL_SETXATTRAT = 463,
    SYSCALL_GETXATTRAT = 464,
    SYSCALL_LISTXATTRAT = 465,
    SYSCALL_REMOVEXATTRAT = 466,
    SYSCALL_IO_PGETEVENTS_TIME64 = 416,
}

pub mod aio;
pub mod bpf;
pub mod compat;
pub mod fd;
pub mod fs;
/// 快速用户态互斥（futex）相关
pub mod futex;
pub mod io;
pub mod io_uring;
/// 进程间通信
pub mod ipc;
pub mod landlock;
pub mod misc;
pub mod mm;
/// 网络相关的系统调用
pub mod net;
pub mod perf_event;
pub mod process;
pub mod reboot;
/// 调度器相关的系统调用
pub mod sche;
pub mod seccomp;
pub mod signal;
/// 系统调用错误码
pub mod sys_error;
pub mod time;
/// 用户态内存 / fd 访问的自研收敛层
pub mod uaccess;
pub mod userfaultfd;
pub use self::sys_error::SysError;
use crate::ipc::sysv::{
    sys_msgctl, sys_msgget, sys_msgrcv, sys_msgsnd, sys_semctl, sys_semget, sys_semtimedop,
};
use crate::{
    fs::RenameFlags,
    mm::{UserMutPtr, UserScalarPtr},
    signal::{SigSet, SignalAct},
    syscall::{
        fd::{
            sys_eventfd, sys_inotify_add_watch, sys_inotify_init1, sys_inotify_rm_watch,
            sys_memfd_create, sys_memfd_secret, sys_pidfd_getfd, sys_pidfd_open,
            sys_pidfd_send_signal, sys_signalfd,
        },
        mm::{sys_process_vm_readv, sys_process_vm_writev},
    },
    task::current_task,
    timer::ffi::{TimeVal, Tms},
    utils::{timer::TimerGuard, ForceSend},
};
use aio::*;
use alloc::format;
use bpf::sys_bpf;
pub use fs::*;
use futex::{
    sys_futex, sys_futex_requeue, sys_futex_wait, sys_futex_waitv, sys_futex_wake,
    sys_get_robust_list, sys_set_robust_list, FUTEX_OWNER_DIED, FUTEX_TID_MASK, FUTEX_WAITERS,
};
use hal::{addr::VirtAddr, println, trap::TrapContextHal};
use io::*;
use io_uring::{sys_io_uring_enter, sys_io_uring_register, sys_io_uring_setup};
use ipc::sysv::{sys_shmat, sys_shmctl, sys_shmdt, sys_shmget};
use landlock::{
    sys_landlock_add_rule, sys_landlock_create_ruleset, sys_landlock_restrict_self,
    sys_lsm_get_self_attr, sys_lsm_list_modules, sys_lsm_set_self_attr,
};
use misc::*;
use mm::{
    sys_cachestat, sys_madvise, sys_map_shadow_stack, sys_mincore, sys_mlock, sys_mlock2,
    sys_mlockall, sys_mmap, sys_mprotect, sys_mremap, sys_mseal, sys_msync, sys_munlock,
    sys_munlockall, sys_munmap, sys_pkey_alloc, sys_pkey_free, sys_pkey_mprotect,
    sys_process_madvise, sys_process_mrelease, sys_remap_file_pages,
};
use net::*;
use perf_event::sys_perf_event_open;
pub use process::*;
pub use reboot::*;
pub use sche::*;
pub use signal::*;
use strum::FromRepr;
pub use time::*;
use userfaultfd::sys_userfaultfd;
/// 系统调用的返回结果：成功时是 Ok(返回值)，失败时是 Err(错误码)
pub type SysResult = Result<isize, SysError>;

/// Await a deliberately cold, oversized syscall future through one pointer.
///
/// An async dispatcher's storage is the size of its largest live branch.  A
/// handful of rarely used handlers (exec and the message-oriented network
/// calls) were therefore making *every* trap carry and move roughly 1.5 KiB,
/// even though BuildStorm never calls most of them.  Allocate only those cold
/// branches after they are selected; frequent read/write/mmap calls stay
/// inline and pay no allocation.
///
/// `Box::try_new` is intentional: userspace-triggerable heap exhaustion is a
/// recoverable resource error, not a broken kernel invariant.
macro_rules! await_cold_syscall {
    ($future:expr) => {{
        match alloc::boxed::Box::try_new($future) {
            Ok(future) => alloc::boxed::Box::into_pin(future).await,
            Err(_) => Err(SysError::ENOMEM),
        }
    }};
}

// [2026-07-26 删除·sys_cgroup_set] 自研演示 syscall(5000):它是 cgroup CPU 配额/IO 令牌桶
// 唯一的写入口,enforcement 已全链删除;mem/pids/weight 的记账结构保留但不再有设置口。

/// 将少数带 `#[cfg]` 门控的派发臂从主分发链中单独抽出（CGROUP_SET 仅 SMP；
/// SCHED_SETSCHEDULER 在 SMP / 非 SMP 下各有不同实现）。主链无法在 `else if`
/// 上挂条件编译属性，因此由本 helper 用 `match` 承接这些分支并返回 `Some(..)`，
/// 其余一律返回 `None` 交回主链处理。
#[inline]
fn dispatch_gated(call: SyscallNum, args: &[usize; 6]) -> Option<SysResult> {
    use SyscallNum::*;
    let hit = match call {
        SYSCALL_SCHED_SETSCHEDULER => sys_sched_setscheduler(args[0], args[1], args[2]),
        _ => return None,
    };
    Some(hit)
}

/// syscall 入口探针（`perfdiag` 专属，正式版整模块不编译，零开销）。
///
/// 两件事共用同一对时钟读，避免在极热的统一入口上读两遍时间：
/// 1. **spawn 三分**：59/220/435 罕见但正是 250-670ms 长尾的头号嫌疑，
///    一律**全量**计量——长尾事件几秒才一次，任何降采样都会把它抽没。
/// 2. **syscall 耗时排行**：其余 syscall 走 1/8 本核 xorshift 抽样。抽样对
///    所有号码一视同仁，故「按总 tick 降序」的名次不受抽样影响，只是打印的
///    绝对值是 1/8 的估计值（`record_syscall_ticks` 的文档已声明此口径）。
///
/// 热路径开销：一次 `tp` 读 + 一次**本核独占缓存行**的 load/store（非 AMO）。
/// 未命中抽样且非 spawn 三分时连时钟都不读。绝不触碰任何跨核共享原子——
/// 历史上全局原子计数曾把工作负载改变 5 倍。
#[cfg(feature = "perfdiag")]
mod perf_syscall_probe {
    use core::sync::atomic::{AtomicU64, Ordering};

    use hal::board::MAX_PROCESSORS;
    use hal::instruction::{Instruction, InstructionHal};

    use crate::diag::perf::{self, Counter};
    use crate::sync::CacheAligned;

    /// syscall-top 抽样掩码：`state & MASK == 0` → 1/8 命中。
    const TOP_SAMPLE_MASK: u64 = 7;

    /// 每核独占缓存行上的 xorshift 状态；写者永远只有本核。
    static TOP_RNG: [CacheAligned<AtomicU64>; MAX_PROCESSORS] =
        [const { CacheAligned::new(AtomicU64::new(0)) }; MAX_PROCESSORS];

    /// 入口处采下的一次观测。`None` 表示本次调用完全不计量。
    #[derive(Clone, Copy)]
    pub struct Probe {
        start: usize,
        /// 命中 spawn 三分时携带 (次数计数器, tick 计数器)。
        spawn: Option<(Counter, Counter)>,
        /// 是否进 syscall 总耗时排行。
        top: bool,
    }

    /// syscall 号 → spawn 三分计数器。原先 59/220/435 被 `SyscallFamily::Spawn`
    /// 合并成一类，无法区分长尾来自 pipe2 还是 clone；这里拆成三对独立计数。
    #[inline(always)]
    fn spawn_counters(syscall_id: usize) -> Option<(Counter, Counter)> {
        match syscall_id {
            59 => Some((Counter::SysPipe2, Counter::SysPipe2Ticks)),
            220 => Some((Counter::SysClone, Counter::SysCloneTicks)),
            435 => Some((Counter::SysClone3, Counter::SysClone3Ticks)),
            _ => None,
        }
    }

    /// 本核 xorshift64 抽样。tp 越界（早期 bring-up）时直接不抽。
    #[inline(always)]
    fn sample_top() -> bool {
        let cpu = Instruction::get_tp();
        if cpu >= MAX_PROCESSORS {
            return false;
        }
        let mut state = TOP_RNG[cpu].load(Ordering::Relaxed);
        if state == 0 {
            state = 0x2545_f491_4f6c_dd1d ^ (cpu as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        TOP_RNG[cpu].store(state, Ordering::Relaxed);
        state & TOP_SAMPLE_MASK == 0
    }

    #[inline(always)]
    pub fn begin(syscall_id: usize) -> Option<Probe> {
        let spawn = spawn_counters(syscall_id);
        let top = sample_top();
        (spawn.is_some() || top).then(|| Probe {
            start: perf::ticks(),
            spawn,
            top,
        })
    }

    /// 记录的是**墙钟**耗时：handler 内的 await 若被调度出去，这段离核时间也
    /// 计入。追长尾要的正是这个口径——250-670ms 的尾巴不可能是纯 CPU 时间。
    #[inline(always)]
    pub fn end(syscall_id: usize, probe: Option<Probe>) {
        let Some(probe) = probe else { return };
        let elapsed = perf::ticks().wrapping_sub(probe.start);
        if let Some((calls, ticks)) = probe.spawn {
            perf::inc_counter(calls);
            perf::add_counter(ticks, elapsed);
        }
        if probe.top {
            perf::record_syscall_ticks(syscall_id, elapsed);
        }
    }
}

/// 按 `syscall_id` 及其参数处理一次系统调用异常
pub async fn syscall(mut syscall_id: usize, mut args: [usize; 6]) -> isize {
    // 宽域 syscall 轨迹只属于显式 DIAG 构建；官方路径不承担原子记账。
    #[cfg(feature = "diag")]
    if let Some(t) = current_task() {
        crate::diag::wide::record_syscall(t.tid(), syscall_id);
    }
    // exec 已要求本线程退出时，不得再启动一个新的、可能带副作用的 syscall。
    // 这里只拦截“尚未开始”的调用，不丢弃正在进行中的 future，因此不破坏取消安全性。
    if current_task().map_or(false, |task| task.exit_requested()) {
        return -SysError::EINTR.code();
    }
    // ★ Safety Point ②：系统调用入口——若进入处理前被抢占，先让出
    if crate::processor::processor::preempt_requested() {
        crate::processor::check_preempt().await;
    }
    // [2026-07-26 删除·cgroup CPU 配额闸口] 原此处按 cgroup 配额睡到周期结束。
    //   本负载唯一写入口是自研 SYSCALL_CGROUP_SET(已一并删除),配额恒 0、闸口恒放行——
    //   每次 syscall 白付一次判断。删。
    // ★下面这句 exit 复查是【承重墙】,不是防御性冗余:check_preempt().await 是上一个真让出点,
    //   exec 终止请求可能恰在让出期间到达;这是 SMP 构建里 await 之后唯一一次复查,
    //   删了它 = exec 后残魂继续跑 syscall = 静默活锁(审查 A3 特别标注)。无 cfg,两种构建同走。
    if current_task().map_or(false, |task| task.exit_requested()) {
        return -SysError::EINTR.code();
    }
    use SyscallNum::*;
    // 将 syscall 编号转换为枚举；未知编号记录告警并返回 ENOSYS。
    let mut call = match SyscallNum::from_repr(syscall_id) {
        Some(call) => call,
        None => {
            log::warn!("Syscall number not included: {syscall_id}");
            return -SysError::ENOSYS.code();
        }
    };

    /*
     * [LTP优化记录-20260509-P1-seccomp-strict]
     * [LTP优化记录-20260514-P2a-seccomp-cache]
     * SECCOMP_MODE_STRICT 模式：仅放行 read/write/exit/exit_group/rt_sigreturn。
     * 对应 LTP：prctl04.c:239 —— TCONF "kernel doesn't support PR_GET/SET_SECCOMP"。
     * 一旦进入 SECCOMP_MODE_STRICT，凡不在白名单内的 syscall 都由 SIGKILL 终止线程组。
     * P2a：改用 TCB 里的 AtomicU32 做缓存，省去每次 syscall 都去查 SpinNoIrqLock<BTreeMap>。
     */
    // 此后到分发之间没有 await，直接借用当前 TCB 读原子缓存。
    // 旧代码每个 syscall 都 Arc::clone 后立即 drop，白做两次引用计数 RMW。
    if current_task().map_or(0, |task| task.seccomp_mode()) == 1 {
        // SECCOMP_MODE_STRICT：只允许 read(63)、write(64)、exit(93)、exit_group(94)、rt_sigreturn(139)
        // 严格模式的安全不变量是“不得继续运行”，不能用 errno 伪装成可恢复失败。
        if !matches!(call as usize, 63 | 64 | 93 | 94 | 139) {
            if let Some(task) = current_task() {
                task.clone()
                    .do_group_exit((crate::signal::SIGKILL & 0x7f) | 0x80);
            }
            return -SysError::EINTR.code();
        }
    }
    if let Some(task) = current_task()
        .filter(|task| task.seccomp_mode() == 2)
        .cloned()
    {
        use seccomp::SeccompDecision;
        match seccomp::evaluate(&task, syscall_id, &args).await {
            SeccompDecision::Allow => {}
            SeccompDecision::Errno(errno) => return -errno,
            SeccompDecision::Value(value) => return value,
            SeccompDecision::Trap(data) => {
                seccomp::deliver_trap(&task, syscall_id, data);
                return -SysError::ENOSYS.code();
            }
            SeccompDecision::Trace(data) => {
                if !process::ptrace_seccomp_stop(&task, data).await {
                    return -SysError::ENOSYS.code();
                }
                // A ptrace supervisor may rewrite both the syscall number and
                // all six argument registers at the seccomp event stop.  The
                // dispatcher must execute that architectural state, not the
                // stale copies captured before the stop.
                let trap = task.get_trap_cx();
                syscall_id = trap.syscall_id();
                for (index, argument) in args.iter_mut().enumerate() {
                    *argument = trap.syscall_arg_nth(index);
                }
                drop(trap);
                call = match SyscallNum::from_repr(syscall_id) {
                    Some(call) => call,
                    None => return -SysError::ENOSYS.code(),
                };
            }
            SeccompDecision::KillThread => {
                task.clone().do_exit(crate::signal::SIGSYS & 0x7f);
                return -SysError::EINTR.code();
            }
            SeccompDecision::KillProcess => {
                task.clone().do_group_exit(crate::signal::SIGSYS & 0x7f);
                return -SysError::EINTR.code();
            }
        }
    }

    #[cfg(feature = "perfdiag")]
    let perf_syscall_sample = current_task().and_then(|task| {
        crate::diag::perf::syscall_sample_begin(
            syscall_id,
            task.perf_exec_class(),
            task.perf_live_kernel_ns(),
        )
    });
    // spawn 三分 + syscall 总耗时排行。必须紧贴分发，才不会把上面的
    // check_preempt/配额闸口误算进单个 syscall 的耗时。
    #[cfg(feature = "perfdiag")]
    let perf_entry_probe = perf_syscall_probe::begin(syscall_id);

    // syscall 号与 handler 在此一一对应；带 `#[cfg]` 的分支先由 `dispatch_gated`
    // 处理，其余分支保持统一的参数顺序和返回语义。全部已登记变体均在此覆盖，
    // 最末分支只用于维护枚举穷尽性。
    let result = if let Some(hit) = dispatch_gated(call, &args) {
        hit
    } else {
        match call {
            // 第六次改动-6：xattr 这一族 syscall 由无状态的 sys_temp 改接真实实现。
            // 改前：
            //   SYSCALL_SETXATTR => sys_temp(call),
            //   SYSCALL_GETXATTR => sys_temp(call),
            //   ...
            // 改后：
            //   分别接到 `sys_setxattr/sys_getxattr/sys_listxattr/sys_removexattr` 以及它们的 l/f 变体。
            // 缘由：rustfly 的 19000+ LTP 规模仰仗大量“可保持状态、可校验 errno”的文件系统细粒度语义。
            //   一味返回 0 会让 LTP 的 xattr 正向/负向断言失真；接上真实实现后即可救回
            //   `setxattr01/fgetxattr01/listxattr03` 等扩展属性相关的可得分项。
            SYSCALL_SETXATTR => sys_setxattr(
                args[0] as *const u8,
                args[1] as *const u8,
                args[2],
                args[3],
                args[4] as i32,
            ),
            SYSCALL_LSETXATTR => sys_lsetxattr(
                args[0] as *const u8,
                args[1] as *const u8,
                args[2],
                args[3],
                args[4] as i32,
            ),
            SYSCALL_FSETXATTR => sys_fsetxattr(
                args[0],
                args[1] as *const u8,
                args[2],
                args[3],
                args[4] as i32,
            ),
            SYSCALL_GETXATTR => {
                sys_getxattr(args[0] as *const u8, args[1] as *const u8, args[2], args[3])
            }
            SYSCALL_LGETXATTR => {
                sys_lgetxattr(args[0] as *const u8, args[1] as *const u8, args[2], args[3])
            }
            SYSCALL_FGETXATTR => sys_fgetxattr(args[0], args[1] as *const u8, args[2], args[3]),
            SYSCALL_LISTXATTR => sys_listxattr(args[0] as *const u8, args[1], args[2]),
            SYSCALL_LLISTXATTR => sys_llistxattr(args[0] as *const u8, args[1], args[2]),
            SYSCALL_FLISTXATTR => sys_flistxattr(args[0], args[1], args[2]),
            SYSCALL_REMOVEXATTR => sys_removexattr(args[0] as *const u8, args[1] as *const u8),
            SYSCALL_LREMOVEXATTR => sys_lremovexattr(args[0] as *const u8, args[1] as *const u8),
            SYSCALL_FREMOVEXATTR => sys_fremovexattr(args[0], args[1] as *const u8),
            SYSCALL_SETXATTRAT => sys_setxattrat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3] as *const u8,
                args[4],
                args[5],
            ),
            SYSCALL_GETXATTRAT => sys_getxattrat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3] as *const u8,
                args[4],
                args[5],
            ),
            SYSCALL_LISTXATTRAT => sys_listxattrat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3],
                args[4],
            ),
            SYSCALL_REMOVEXATTRAT => sys_removexattrat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3] as *const u8,
            ),
            SYSCALL_LOOKUP_DCOOKIE => compat::sys_lookup_dcookie(args[0], args[1], args[2]),
            SYSCALL_IO_SETUP => sys_io_setup(args[0], args[1]),
            SYSCALL_IO_DESTROY => sys_io_destroy(args[0]),
            SYSCALL_IO_SUBMIT => {
                await_cold_syscall!(sys_io_submit(args[0], args[1] as isize, args[2]))
            }
            SYSCALL_IO_CANCEL => sys_io_cancel(args[0], args[1], args[2]),
            SYSCALL_IO_GETEVENTS => {
                await_cold_syscall!(sys_io_getevents(
                    args[0],
                    args[1] as isize,
                    args[2] as isize,
                    args[3],
                    args[4],
                ))
            }
            SYSCALL_GETCWD => sys_getcwd(args[0] as usize, args[1] as usize),
            SYSCALL_EVENTFD => sys_eventfd(args[0], args[1]),
            SYSCALL_EPOLL_CREATE1 => sys_epoll_create1(args[0]),
            SYSCALL_EPOLL_CTL => sys_epoll_ctl(args[0], args[1], args[2], args[3]),
            SYSCALL_EPOLL_PWAIT => {
                sys_epoll_pwait(
                    args[0],
                    args[1],
                    args[2],
                    args[3] as isize,
                    args[4],
                    args[5],
                )
                .await
            }
            SYSCALL_DUP => sys_dup(args[0] as usize),
            SYSCALL_DUP3 => sys_dup3(args[0] as usize, args[1] as usize, args[2] as u32),
            // inotify 使用真实 instance fd，flags 决定 CLOEXEC/NONBLOCK。
            SYSCALL_INOTIFY_INIT1 => sys_inotify_init1(args[0]),
            SYSCALL_INOTIFY_ADD_WATCH => sys_inotify_add_watch(args[0], args[1], args[2] as u32),
            SYSCALL_INOTIFY_RM_WATCH => sys_inotify_rm_watch(args[0], args[1] as i32),
            SYSCALL_FCNTL => sys_fnctl(args[0], args[1] as isize, args[2]).await,
            SYSCALL_IOCTL => {
                if seccomp::is_listener_fd(args[0]) {
                    seccomp::listener_ioctl(args[0], args[1], args[2]).await
                } else {
                    sys_ioctl(args[0], args[1], args[2])
                }
            }
            SYSCALL_IOPRIO_SET => sys_ioprio_set(args[0] as i32, args[1] as i32, args[2] as u32),
            SYSCALL_IOPRIO_GET => sys_ioprio_get(args[0] as i32, args[1] as i32),
            SYSCALL_MKNODAT => sys_mknodat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3],
            ),
            SYSCALL_FLOCK => sys_flock(args[0], args[1]).await,
            SYSCALL_OPENAT => sys_openat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3] as u32,
            ),
            SYSCALL_MKDIR => sys_mkdirat(args[0] as isize, args[1] as *const u8, args[2] as usize),
            SYSCALL_UNLINKAT => {
                sys_unlinkat(args[0] as isize, args[1] as *const u8, args[2] as i32)
            }
            SYSCALL_SYMLINKAT => {
                sys_symlinkat(args[0] as *const u8, args[1] as isize, args[2] as *const u8)
            }
            SYSCALL_LINKAT => sys_linkat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as isize,
                args[3] as *const u8,
                args[4] as i32,
            ),
            SYSCALL_RENAMEAT => sys_renameat2(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as isize,
                args[3] as *const u8,
                0,
            ),
            SYSCALL_MOUNT => sys_mount(
                args[0] as *const u8,
                args[1] as *const u8,
                args[2] as *const u8,
                args[3] as u32,
                args[4] as usize,
            ),
            SYSCALL_PIVOT_ROOT => sys_pivot_root(args[0] as *const u8, args[1] as *const u8),
            SYSCALL_NFSSERVCTL => compat::sys_nfsservctl(args[0], args[1], args[2]),
            SYSCALL_STATFS => sys_statfs(args[0], args[1]),
            SYSCALL_FSTATFS => sys_fstatfs(args[0], args[1]),
            SYSCALL_TRUNCATE => sys_truncate(args[0] as *const u8, args[1]),
            SYSCALL_FTRUNCATE => sys_ftruncate(args[0], args[1]),
            SYSCALL_FALLOCATE => sys_fallocate(args[0], args[1] as i32, args[2], args[3]),
            SYSCALL_FACCESSAT => sys_faccessat(
                args[0] as isize,
                args[1] as *const u8,
                args[2],
                args[3] as i32,
            ),
            SYSCALL_UMOUNT2 => sys_umount2(args[0] as *const u8, args[1] as u32),
            SYSCALL_CHDIR => sys_chdir(args[0] as *const u8),
            SYSCALL_FCHDIR => sys_fchdir(args[0]),
            // 第七次改动-32：`chroot` 由 sys_temp 改接带路径/目录校验的实现。
            // 改前：SYSCALL_CHROOT => sys_temp(...)。
            // 改后：SYSCALL_CHROOT => sys_chroot(args[0] as *const u8)。
            // 缘由：P0-5 要求 chroot 不再让 ENOENT/ENOTDIR/EFAULT 这些用例假装成功。
            SYSCALL_CHROOT => sys_chroot(args[0] as *const u8),
            SYSCALL_UNSHARE => sys_unshare(args[0] as u64),
            SYSCALL_FCHMOD => sys_fchmod(args[0] as isize, args[1] as u32),
            SYSCALL_FCHMODAT => {
                sys_fchmodat(args[0] as isize, args[1] as *const u8, args[2] as u32, 0)
            }
            SYSCALL_FCHOWNAT => sys_fchownat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as i32,
                args[3] as i32,
                args[4] as i32,
            ),
            SYSCALL_FCHOWN => sys_fchown(args[0] as isize, args[1] as i32, args[2] as i32),
            SYSCALL_CLOSE => sys_close(args[0]),
            SYSCALL_VHANGUP => sys_vhangup(),
            SYSCALL_PIPE => sys_pipe2(args[0] as *mut i32, args[1] as u32),
            SYSCALL_QUOTACTL => compat::sys_quotactl(args[0], args[1], args[2], args[3]),
            SYSCALL_GETDENTS => sys_getdents64(args[0], args[1], args[2]),
            SYSCALL_LSEEK => sys_lseek(args[0], args[1] as isize, args[2]),
            SYSCALL_READ => sys_read(args[0], args[1], args[2]).await,
            SYSCALL_WRITE => sys_write(args[0], args[1], args[2]).await,
            SYSCALL_READV => sys_readv(args[0], args[1], args[2]).await,
            SYSCALL_WRITEV => sys_writev(args[0], args[1], args[2]).await,
            SYSCALL_PREAD => sys_pread(args[0], args[1], args[2], args[3]).await,
            SYSCALL_PWRITE => sys_pwrite(args[0], args[1], args[2], args[3]).await,
            SYSCALL_PREADV => sys_preadv(args[0], args[1], args[2], args[3]).await,
            SYSCALL_PWRITEV => sys_pwritev(args[0], args[1], args[2], args[3]).await,
            SYSCALL_SENDFILE => sys_sendfile(args[0], args[1], args[2], args[3]).await,
            SYSCALL_PPOLL => sys_ppoll(args[0], args[1], args[2], args[3], args[4]).await,
            SYSCALL_SIGNALFD => sys_signalfd(args[0] as isize, args[1], args[2], args[3]),
            SYSCALL_PSELECT6 => {
                await_cold_syscall!(sys_pselect6(
                    args[0] as i32,
                    args[1],
                    args[2],
                    args[3],
                    args[4],
                    args[5],
                ))
            }
            SYSCALL_VMSPLICE => sys_vmsplice(args[0], args[1], args[2], args[3] as u32).await,
            SYSCALL_SPLICE => {
                sys_splice(args[0], args[1], args[2], args[3], args[4], args[5] as i32).await
            }
            SYSCALL_TEE => sys_tee(args[0], args[1], args[2], args[3] as u32).await,
            SYSCALL_READLINKAT => {
                sys_readlinkat(args[0] as isize, args[1] as *const u8, args[2], args[3])
            }
            SYSCALL_FSTATAT => sys_fstatat(
                args[0] as isize,
                args[1] as *const u8,
                args[2],
                args[3] as i32,
            ),
            SYSCALL_FSTAT => sys_fstat(args[0], args[1]),
            SYSCALL_UTIMENSAT => sys_utimensat(
                args[0] as isize,
                args[1] as *const u8,
                args[2],
                args[3] as i32,
            ),
            SYSCALL_CAPGET => sys_capget(args[0], args[1]),
            SYSCALL_CAPSET => sys_capset(args[0], args[1]),
            SYSCALL_PTRACE => sys_ptrace(args[0], args[1], args[2], args[3]),
            SYSCALL_PERSONALITY => sys_personality(args[0] as u32),
            SYSCALL_EXIT => sys_exit(args[0] as i32),
            SYSCALL_WAITID => {
                sys_waitid(args[0] as i32, args[1], args[2], args[3] as i32, args[4]).await
            }
            SYSCALL_SET_TID_ADDRESS => sys_set_tid_address(args[0]),
            SYSCALL_EXIT_GROUP => sys_exit_group(args[0] as i32),
            SYSCALL_FUTEX => {
                // FUTEX_REQUEUE(3)/FUTEX_CMP_REQUEUE(4)：剥掉 PRIVATE(128)/CLOCK_REALTIME(256)
                // 等修饰位后判 op。只在入口读参数，不进 futex.rs（该文件归其它 agent）。
                #[cfg(feature = "perfdiag")]
                if matches!(args[1] & 0x7f, 3 | 4) {
                    crate::diag::perf::inc_counter(crate::diag::perf::Counter::FutexRequeue);
                }
                sys_futex(
                    args[0],
                    args[1] as _,
                    args[2] as _,
                    ForceSend(args[3] as _),
                    args[4],
                    args[5] as _,
                )
                .await
            }
            SYSCALL_SET_ROBUST_LIST => sys_set_robust_list(args[0] as _, args[1]),
            SYSCALL_GET_ROBUST_LIST => {
                sys_get_robust_list(args[0] as _, args[1] as _, args[2] as _)
            }
            SYSCALL_KEXEC_LOAD => compat::sys_kexec_load(args[0], args[1], args[2], args[3]),
            SYSCALL_INIT_MODULE => compat::sys_init_module(args[0], args[1], args[2]),
            SYSCALL_DELETE_MODULE => compat::sys_delete_module(args[0], args[1]),
            SYSCALL_TIMER_CREATE => sys_timer_create(args[0], args[1], args[2]),
            SYSCALL_TIMER_DELETE => sys_timer_delete(args[0]),
            SYSCALL_TIMER_GETTIME => sys_timer_gettime(args[0], args[1]),
            SYSCALL_TIMER_SETTIME => sys_timer_settime(args[0], args[1], args[2], args[3]),
            SYSCALL_TIMER_GETOVERRUN => sys_timer_getoverrun(args[0]),
            SYSCALL_NANOSLEEP => sys_nanosleep(args[0].into(), args[1].into()).await,
            SYSCALL_GETITIMER => sys_getitimer(args[0], args[1]),
            SYSCALL_SETITIMER => sys_setitimer(args[0], args[1], args[2]),
            SYSCALL_CLOCK_SETTIME => sys_clock_settime(args[0], args[1]),
            SYSCALL_CLOCK_GETTIME => sys_clock_gettime(args[0], args[1]),
            SYSCALL_CLOCK_GETRES => sys_clock_getres(args[0], args[1]),
            SYSCALL_CLOCK_NANOSLEEP => {
                sys_clock_nanosleep(args[0], args[1], args[2], args[3]).await
            }
            SYSCALL_SYSLOG => sys_syslog(args[0], args[1], args[2]),
            SYSCALL_SCHED_SETAFFINITY => sys_sched_setaffinity(args[0], args[1], args[2]),
            SYSCALL_SCHED_GETAFFINITY => sys_sched_getaffinity(args[0], args[1], args[2]),
            SYSCALL_SCHED_GETSCHEDULER => sys_sched_getscheduler(args[0]),
            SYSCALL_SCHED_GETPARAM => sys_sched_getparam(args[0], args[1]),
            SYSCALL_SCHED_SETPARAM => sys_sched_setparam(args[0], args[1]),
            SYSCALL_SCHED_GET_PRIORITY_MAX => sys_sched_get_priority_max(args[0]),
            SYSCALL_SCHED_GET_PRIORITY_MIN => sys_sched_get_priority_min(args[0]),
            SYSCALL_SCHED_RR_GET_INTERVAL => sys_sched_rr_get_interval(args[0], args[1]),
            SYSCALL_RESTART_SYSCALL => sys_restart_syscall().await,
            SYSCALL_YIELD => sys_yield().await,
            SYSCALL_KILL => sys_kill(args[0] as isize, args[1] as i32),
            SYSCALL_TKILL => sys_tkill(args[0] as isize, args[1] as i32),
            SYSCALL_TGKILL => sys_tgkill(args[0] as isize, args[1] as isize, args[2] as i32),
            SYSCALL_SIGALTSTACK => sys_sigaltstack(args[0], args[1]),
            SYSCALL_RT_SIGSUSPEND => sys_rt_sigsuspend(args[0], args[1]).await,
            SYSCALL_RT_SIGACTION => sys_rt_sigaction(
                args[0] as i32,
                args[1] as *const SignalAct,
                args[2] as *mut SignalAct,
                args[3],
            ),
            SYSCALL_RT_SIGPROCMASK => sys_rt_sigprocmask(
                args[0] as i32,
                args[1] as *const SigSet,
                args[2] as *mut SigSet,
                args[3],
            ),
            SYSCALL_RT_SIGPENDING => sys_rt_sigpending(args[0] as *mut SigSet, args[1]),
            SYSCALL_RT_SIGRETURN => sys_rt_sigreturn(),
            SYSCALL_SETPRIORITY => sys_set_priority(args[0], args[1] as usize, args[2] as i32),
            SYSCALL_GETPRIORITY => sys_get_priority(args[0], args[1] as usize),
            SYSCALL_RT_SIGTIMEDWAIT => {
                sys_rt_sigtimedwait(args[0], args[1], args[2], args[3]).await
            }
            SYSCALL_RT_SIGQUEUEINFO => {
                sys_rt_sigqueueinfo(args[0] as isize, args[1] as i32, args[2])
            }
            SYSCALL_REBOOT => sys_reboot(args[0] as _, args[1] as _, args[2] as _, args[3]).await,
            SYSCALL_SETRESUID => sys_setresuid(args[0] as i32, args[1] as i32, args[2] as i32),
            SYSCALL_GETRESUID => sys_getresuid(args[0], args[1], args[2]),
            SYSCALL_SETRESGID => sys_setresgid(args[0] as i32, args[1] as i32, args[2] as i32),
            SYSCALL_GETRESGID => sys_getresgid(args[0], args[1], args[2]),
            SYSCALL_SETFSUID => sys_setfsuid(args[0] as i32),
            SYSCALL_SETFSGID => sys_setfsgid(args[0] as i32),
            SYSCALL_TIMES => sys_times(args[0]),
            SYSCALL_UNAME => sys_uname(args[0]),
            SYSCALL_UMASK => sys_umask(args[0] as i32),
            SYSCALL_PRCTL => sys_prctl(args[0], args[1], args[2], args[3], args[4]),
            SYSCALL_GETCPU => sys_getcpu(args[0], args[1]),
            SYSCALL_RSEQ => sys_rseq(args[0], args[1], args[2] as u32, args[3] as u32),
            SYSCALL_GETTIMEOFDAY => sys_gettimeofday(args[0], args[1]),
            // ★[LTP gettimeofday01] 传入 tz(args[1]) 以便校验坏 tz 指针返回 EFAULT
            SYSCALL_SETTIMEOFDAY => sys_settimeofday(args[0], args[1]),
            SYSCALL_GETPID => sys_getpid(),
            SYSCALL_GETPPID => sys_getppid(),
            SYSCALL_GETUID => sys_getuid(),
            SYSCALL_GETEUID => sys_geteuid(),
            SYSCALL_GETGID => sys_getgid(),
            SYSCALL_GETEGID => sys_getegid(),
            SYSCALL_GETTID => sys_gettid(),
            SYSCALL_GETSID => sys_getsid(args[0]),
            SYSCALL_SETSID => sys_setsid(),
            // 第七次改动-36：getgroups/setgroups 由 sys_temp 改接带身份组校验的实现。
            // 改前：SYSCALL_GETGROUPS/SETGROUPS => sys_temp(...)。
            // 改后：分别接到 `sys_getgroups/sys_setgroups`。
            // 缘由：P0-5 要求组管理能真正写回、并对坏指针返回正确 errno，从而把 access 权限模型闭环。
            SYSCALL_GETGROUPS => sys_getgroups(args[0], args[1]),
            SYSCALL_SETGROUPS => sys_setgroups(args[0], args[1]),
            SYSCALL_SYSINFO => sys_sysinfo(args[0]),
            SYSCALL_MQ_GETSETATTR => sys_mq_getsetattr(args[0], args[1], args[2]),
            SYSCALL_MQ_NOTIFY => sys_mq_notify(args[0], args[1]),
            SYSCALL_MQ_OPEN => sys_mq_open(args[0], args[1] as i32, args[2] as u32, args[3]),
            SYSCALL_MQ_TIMEDSEND => {
                sys_mq_timedsend(args[0], args[1], args[2], args[3], args[4]).await
            }
            SYSCALL_MQ_TIMEDRECEIVE => {
                sys_mq_timedreceive(args[0], args[1], args[2], args[3], args[4]).await
            }
            SYSCALL_MQ_UNLINK => sys_mq_unlink(args[0]),
            // 第七次改动-37：SysV 消息队列由 sys_temp 改成有状态实现。
            // 改前：SYSCALL_MSGGET/MSGCTL/MSGRCV/MSGSND => sys_temp(...)。
            // 改后：分别接到 `sys_msgget/sys_msgctl/sys_msgrcv/sys_msgsnd`。
            // 缘由：P0-6 要求消息队列形成 send/receive/ctl 的状态链；无状态地返回成功会让正向读写断言落空。
            SYSCALL_MSGGET => sys_msgget(args[0] as i32, args[1] as i32),
            SYSCALL_MSGCTL => sys_msgctl(args[0] as i32, args[1] as i32, args[2]),
            SYSCALL_MSGRCV => {
                sys_msgrcv(
                    args[0] as i32,
                    args[1],
                    args[2],
                    args[3] as isize,
                    args[4] as i32,
                )
                .await
            }
            SYSCALL_MSGSND => sys_msgsnd(args[0] as i32, args[1], args[2], args[3] as i32).await,
            SYSCALL_SEMGET => sys_semget(args[0] as i32, args[1], args[2] as i32),
            SYSCALL_SEMCTL => sys_semctl(args[0] as i32, args[1], args[2] as i32, args[3]),
            SYSCALL_SEMTIMEDOP => {
                await_cold_syscall!(sys_semtimedop(args[0] as i32, args[1], args[2], args[3]))
            }
            SYSCALL_SEMOP => {
                await_cold_syscall!(sys_semtimedop(args[0] as i32, args[1], args[2], 0))
            }
            SYSCALL_SHMGET => sys_shmget(args[0] as _, args[1] as _, args[2] as _),
            SYSCALL_SHMCTL => sys_shmctl(
                args[0] as _,
                args[1] as _,
                UserMutPtr::new(args[2] as *mut _),
            ),
            SYSCALL_SHMAT => sys_shmat(args[0] as _, VirtAddr::from(args[1]), args[2] as _),
            SYSCALL_SHMDT => sys_shmdt(VirtAddr::from(args[0])),
            SYSCALL_SETPGID => sys_setpgid(args[0], args[1]),
            SYSCALL_GETPGID => sys_getpgid(args[0]),
            SYSCALL_CLONE => {
                sys_clone(
                    args[0] as u64,
                    args[1].into(),
                    args[2].into(),
                    args[3].into(),
                    args[4].into(),
                )
                .await
            }
            SYSCALL_CLONE3 => sys_clone3(args[0], args[1]).await,
            SYSCALL_WAITPID => sys_wait4(args[0] as isize, args[1], args[2] as i32, args[3]).await,
            SYSCALL_SETHOSTNAME => sys_sethostname(args[0], args[1]).await,
            SYSCALL_SETDOMAINNAME => sys_setdomainname(args[0], args[1]),
            SYSCALL_PRLIMIT64 => sys_prlimit64(args[0], args[1] as i32, args[2], args[3]),
            SYSCALL_SETRLIMIT => sys_prlimit64(0, args[0] as i32, args[1], 0),
            SYSCALL_GETRUSAGE => sys_getrusage(args[0] as i32, args[1]),
            SYSCALL_EXEC => {
                await_cold_syscall!(sys_execve(args[0], args[1], args[2]))
            }
            SYSCALL_EXECVEAT => {
                await_cold_syscall!(sys_execveat(
                    args[0] as isize,
                    args[1],
                    args[2],
                    args[3],
                    args[4] as i32,
                ))
            }
            SYSCALL_BRK => sys_brk(VirtAddr::from(args[0])),
            SYSCALL_MUNMAP => sys_munmap(VirtAddr::from(args[0]), args[1]),
            SYSCALL_MMAP => sys_mmap(
                VirtAddr::from(args[0]),
                args[1],
                args[2] as i32,
                args[3] as i32,
                args[4],
                args[5],
            ),
            SYSCALL_FADVISE64 => sys_fadvise(args[0], args[1], args[2], args[3] as i32),
            SYSCALL_MREMAP => sys_mremap(
                VirtAddr::from(args[0]),
                args[1],
                args[2],
                args[3] as i32,
                args[4],
            ),
            SYSCALL_FANOTIFY_INIT => sys_fanotify_init(args[0] as u32, args[1] as u32),
            // 改动 P0-3-3：让 fanotify_mark 接到 errno 兼容的实现。
            // 改前：SYSCALL_FANOTIFY_MARK => sys_temp(...)。
            // 改后：SYSCALL_FANOTIFY_MARK => sys_fanotify_mark(args[0], args[1] as u32, args[2], args[3], args[4])。
            // 缘由：`sys_temp` 恒返回 0，会让 `fanotify14.c` 里所有 `TST_EXP_FAIL_ARR` 负向断言挂掉；
            //   补上最小校验后先把错误码分数救回来，真正的事件队列留到 `fanotify01` 后续阶段。
            SYSCALL_FANOTIFY_MARK => {
                sys_fanotify_mark(args[0], args[1] as u32, args[2], args[3], args[4])
            }
            SYSCALL_NAME_TO_HANDLE_AT => sys_name_to_handle_at(
                args[0] as isize,
                args[1] as *const u8,
                args[2],
                args[3],
                args[4] as i32,
            ),
            SYSCALL_OPEN_BY_HANDLE_AT => sys_open_by_handle_at(args[0], args[1], args[2] as i32),
            SYSCALL_CLOCKADJTIME => sys_clock_adjtime(args[0], args[1]),
            SYSCALL_SENDMMSG => {
                await_cold_syscall!(sys_sendmmsg(args[0], args[1], args[2], args[3]))
            }
            SYSCALL_PROCESS_VM_READV => {
                sys_process_vm_readv(args[0] as i32, args[1], args[2], args[3], args[4], args[5])
            }
            SYSCALL_PROCESS_VM_WRITEV => {
                sys_process_vm_writev(args[0] as i32, args[1], args[2], args[3], args[4], args[5])
            }
            SYSCALL_KCMP => sys_kcmp(args[0], args[1], args[2] as i32, args[3], args[4]),
            SYSCALL_SCHED_GETATTR => sys_sched_getattr(args[0], args[1], args[2], args[3]),
            SYSCALL_SCHED_SETATTR => sys_sched_setattr(args[0], args[1], args[2]),
            SYSCALL_RENAMEAT2 => sys_renameat2(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as isize,
                args[3] as *const u8,
                args[4] as i32,
            ),
            SYSCALL_SECCOMP => sys_seccomp(args[0], args[1], args[2]),
            SYSCALL_GETRANDOM => sys_getrandom(args[0], args[1], args[2]),
            SYSCALL_GETRLIMIT => sys_getrlimit(args[0] as i32, args[1]),
            // ★[LTP preadv202/pwritev202] glibc/LTP 按内核 ABI 传参:preadv2/pwritev2 = (fd,iov,iovcnt,pos_l,pos_h,flags)。
            //   pos_l(args[3])在 64 位上已是完整符号偏移(LO_HI_LONG 低半 = (long)off),pos_h(args[4])冗余;
            //   真实 flags 在 args[5]。旧代码误把 args[4](pos_h)当 flags,导致 flag=-1 收不到 → 无法报 EOPNOTSUPP。
            SYSCALL_PREADV2 => {
                sys_preadv2(args[0], args[1], args[2], args[3], args[5] as i32).await
            }
            SYSCALL_PWRITEV2 => {
                sys_pwritev2(args[0], args[1], args[2], args[3], args[5] as i32).await
            }
            SYSCALL_PKEY_DISABLEACCESS => {
                sys_pkey_mprotect(args[0].into(), args[1], args[2] as i32, args[3])
            }
            SYSCALL_PKEYALLOC => sys_pkey_alloc(args[0], args[1]),
            SYSCALL_PKEYFREE => sys_pkey_free(args[0]),
            SYSCALL_STATX => sys_statx(
                args[0] as _,
                args[1] as _,
                args[2] as _,
                args[3] as _,
                args[4].into(),
            ),
            SYSCALL_SOCKET => sys_socket(args[0], args[1] as i32, args[2]),
            SYSCALL_SOCKETPAIR => sys_socketpair(args[0], args[1], args[2], args[3]),
            SYSCALL_BIND => sys_bind(args[0], args[1], args[2]),
            SYSCALL_LISTEN => sys_listen(args[0], args[1]),
            SYSCALL_ACCEPT => sys_accept(args[0], args[1], args[2]).await,
            SYSCALL_CONNECT => {
                await_cold_syscall!(sys_connect(args[0], args[1], args[2]))
            }
            SYSCALL_GETSOCKNAME => sys_getsockname(args[0], args[1], args[2]),
            SYSCALL_GETPEERNAME => sys_getpeername(args[0], args[1], args[2]),
            SYSCALL_SENDTO => {
                await_cold_syscall!(sys_sendto(
                    args[0], args[1], args[2], args[3], args[4], args[5],
                ))
            }
            SYSCALL_RECVFROM => {
                await_cold_syscall!(sys_recvfrom(
                    args[0], args[1], args[2], args[3], args[4], args[5],
                ))
            }
            SYSCALL_SETSOCKOPT => sys_setsockopt(args[0], args[1], args[2], args[3], args[4]),
            SYSCALL_GETSOCKOPT => sys_getsockopt(args[0], args[1], args[2], args[3], args[4]),
            SYSCALL_SHUTDOWN => sys_shutdown(args[0], args[1]),
            SYSCALL_SENDMSG => {
                await_cold_syscall!(sys_sendmsg(args[0], args[1], args[2]))
            }
            SYSCALL_RECVMSG => {
                await_cold_syscall!(sys_recvmsg(args[0], args[1], args[2]))
            }
            SYSCALL_READAHEAD => sys_readahead(args[0], args[1], args[2]),
            SYSCALL_MPROTECE => sys_mprotect(args[0].into(), args[1], args[2] as _),
            SYSCALL_MUNLOCK => sys_munlock(args[0].into(), args[1]),
            SYSCALL_MLOCKALL => sys_mlockall(args[0] as i32),
            SYSCALL_MUNLOCKALL => sys_munlockall(),
            SYSCALL_MINCORE => sys_mincore(args[0].into(), args[1], args[2]),
            SYSCALL_MADSIVE => sys_madvise(args[0].into(), args[1], args[2] as i32),
            SYSCALL_REMAP_FILE_PAGES => {
                sys_remap_file_pages(args[0].into(), args[1], args[2], args[3], args[4])
            }
            SYSCALL_SWAPON => compat::sys_swapon(args[0], args[1]),
            SYSCALL_SWAPOFF => compat::sys_swapoff(args[0]),
            SYSCALL_MBIND => {
                compat::sys_mbind(args[0], args[1], args[2] as i32, args[3], args[4], args[5])
            }
            SYSCALL_GET_MEMPOLICY => {
                compat::sys_get_mempolicy(args[0], args[1], args[2], args[3], args[4])
            }
            SYSCALL_SET_MEMPOLICY => compat::sys_set_mempolicy(args[0] as i32, args[1], args[2]),
            SYSCALL_MIGRATE_PAGES => {
                compat::sys_migrate_pages(args[0] as isize, args[1], args[2], args[3])
            }
            SYSCALL_MOVE_PAGES => compat::sys_move_pages(
                args[0] as isize,
                args[1],
                args[2],
                args[3],
                args[4],
                args[5],
            ),
            SYSCALL_IO_PGETEVENTS | SYSCALL_IO_PGETEVENTS_TIME64 => {
                await_cold_syscall!(sys_io_pgetevents(
                    args[0],
                    args[1] as isize,
                    args[2] as isize,
                    args[3],
                    args[4],
                    args[5],
                ))
            }
            SYSCALL_PERF_EVENT_OPEN => sys_perf_event_open(
                args[0],
                args[1] as isize,
                args[2] as i32,
                args[3] as isize,
                args[4],
            ),
            SYSCALL_RT_TGSIGQUEUEINFO => {
                sys_rt_tgsigqueueinfo(args[0] as isize, args[1] as isize, args[2] as i32, args[3])
            }
            SYSCALL_ACCEPT4 => sys_accept4(args[0], args[1], args[2], args[3]).await,
            SYSCALL_RECVMMSG => {
                await_cold_syscall!(sys_recvmmsg(args[0], args[1], args[2], args[3], args[4]))
            }
            SYSCALL_ARCH_FLUSH_ICACHE => compat::sys_arch_flush_icache(args[0], args[1], args[2]),
            SYSCALL_SYNC => {
                // [async-future 瘦身] sys_sync 的 future(~8.3KB, 内联 ext4 刷盘链)是 syscall() 巨型
                //   状态机的最胖臂,把整条 run_tasks/user_trap_handler future 撑到 8431B,每次陷入
                //   (syscall/缺页/时钟)都要 memcpy 搬一遍(实测占内核 memcpy 84%/38.5GB)。Box::pin 后
                //   状态机只存 8B 瘦指针,syscall() future 8416→~1559B,每陷入拷贝 8431→~1574B。
                //   sync(2) 编译期几乎不调 → 堆分配在冷路径,热路径(read/write/mmap)零新增成本。
                //   用具体类型(非 dyn)保留 Send auto-trait,executor 跨核 spawn 约束不破。
                await_cold_syscall!(sys_sync())
            }
            SYSCALL_FSYNC => sys_fsync(args[0]).await,
            SYSCALL_FDATASYNC => sys_fdatasync(args[0]).await,
            SYSCALL_SYNC_FILE_RANGE => {
                await_cold_syscall!(sys_sync_file_range(
                    args[0],
                    args[1] as isize,
                    args[2] as isize,
                    args[3] as u32,
                ))
            }
            SYSCALL_SYNCFS => {
                await_cold_syscall!(sys_syncfs(args[0]))
            }
            SYSCALL_SETNS => sys_setns(args[0], args[1] as u64),
            SYSCALL_TIMERFD_CREATE => sys_timerfd_create(args[0], args[1]),
            SYSCALL_TIMERFD_SETTIME => sys_timerfd_settime(args[0], args[1], args[2], args[3]),
            SYSCALL_TIMERFD_GETTIME => sys_timerfd_gettime(args[0], args[1]),
            SYSCALL_MSYNC => sys_msync(args[0].into(), args[1], args[2] as i32).await,
            SYSCALL_MLOCK => sys_mlock(args[0].into(), args[1]),
            SYSCALL_MEMBARRIER => sys_membarrier(args[0] as i32, args[1] as u32, args[2]),
            SYSCALL_MLOCK2 => sys_mlock2(args[0].into(), args[1], args[2] as i32),
            SYSCALL_COPY_FILE_RANGE => {
                sys_copy_file_range(args[0], args[1], args[2], args[3], args[4], args[5] as u32)
                    .await
            }
            // pidfd_send_signal 走 pidfd 的稳定对象身份；io_uring 三个入口则连接
            // 真实的共享 SQ/CQ、操作执行和资源注册实现，不再用 ENOSYS 跳过测试。
            SYSCALL_PIDFD_SEND_SIGNAL => {
                sys_pidfd_send_signal(args[0], args[1] as i32, args[2], args[3])
            }
            SYSCALL_IO_URING_SETUP => sys_io_uring_setup(args[0] as u32, args[1]),
            SYSCALL_IO_URING_ENTER => {
                await_cold_syscall!(sys_io_uring_enter(
                    args[0],
                    args[1] as u32,
                    args[2] as u32,
                    args[3] as u32,
                    args[4],
                    args[5],
                ))
            }
            SYSCALL_IO_URING_REGISTER => {
                sys_io_uring_register(args[0], args[1] as u32, args[2], args[3] as u32)
            }
            SYSCALL_SETREGID => sys_setregid(args[0] as i32, args[1] as i32),
            SYSCALL_SETGID => sys_setgid(args[0] as i32),
            SYSCALL_SETREUID => sys_setreuid(args[0] as i32, args[1] as i32),
            SYSCALL_SETUID => sys_setuid(args[0] as i32),
            // 第七次改动-40：密钥管理由 sys_temp 改为最小的 serial 实现。
            // 改前：SYSCALL_ADDKEY/REQUEST_KEY/KEYCTL => sys_temp(...)。
            // 改后：分别接到 `sys_add_key/sys_request_key/sys_keyctl`。
            // 缘由：P0-5 要求 keyctl/add_key 不再只是空存根，免得 LTP 因 ENOSYS 或假成功而直接判败。
            SYSCALL_ADDKEY => sys_add_key(args[0], args[1], args[2], args[3], args[4]),
            SYSCALL_REQUEST_KEY => sys_request_key(args[0], args[1], args[2], args[3]),
            SYSCALL_KEYCTL => sys_keyctl(args[0], args[1], args[2], args[3], args[4]),
            SYSCALL_ACCT => compat::sys_acct(args[0]),
            SYSCALL_ADJTIMEX => sys_adjtimex(args[0]),
            // BPF 命令直达状态化 map/program/BTF 对象。
            SYSCALL_BPF => sys_bpf(args[0], args[1], args[2]),
            SYSCALL_FINIT_MODULE => compat::sys_finit_module(args[0], args[1], args[2]),
            SYSCALL_KEXEC_FILE_LOAD => {
                compat::sys_kexec_file_load(args[0], args[1] as isize, args[2], args[3], args[4])
            }
            SYSCALL_USERFAULTFD => sys_userfaultfd(args[0]),
            SYSCALL_FACCESSAT2 => sys_faccessat2(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as i32,
                args[3] as i32,
            ),
            SYSCALL_SET_MEMPOLICY_HOME_NODE => {
                compat::sys_set_mempolicy_home_node(args[0], args[1], args[2], args[3])
            }
            SYSCALL_OPENAT2 => {
                sys_openat2(args[0] as isize, args[1] as *const u8, args[2], args[3])
            }
            SYSCALL_EPOLL_PWAIT2 => {
                sys_epoll_pwait2(args[0], args[1], args[2], args[3], args[4], args[5]).await
            }
            SYSCALL_QUOTACTL_FD => compat::sys_quotactl_fd(args[0], args[1], args[2], args[3]),
            // 现代 mount API 与 pidfd 使用各自的真实内核对象。
            SYSCALL_MOVE_MOUNT => sys_move_mount(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as isize,
                args[3] as *const u8,
                args[4] as u32,
            ),
            SYSCALL_FSOPEN => sys_fsopen(args[0], args[1] as u32),
            SYSCALL_FSCONFIG => sys_fsconfig(args[0], args[1], args[2], args[3], args[4]),
            SYSCALL_FSMOUNT => sys_fsmount(args[0], args[1] as u32, args[2] as u32),
            SYSCALL_PIDFD_OPEN => sys_pidfd_open(args[0], args[1]),
            SYSCALL_CLOSE_RANGE => sys_close_range(args[0], args[1], args[2] as u32),
            SYSCALL_PIDFD_GETFD => sys_pidfd_getfd(args[0], args[1], args[2]),
            SYSCALL_FSPICK => sys_fspick(args[0] as isize, args[1] as *const u8, args[2] as u32),
            SYSCALL_MEMFD_CREATE => sys_memfd_create(args[0], args[1]),
            SYSCALL_MEMFD_SECRET => sys_memfd_secret(args[0]),
            SYSCALL_PROCESS_MADVISE => {
                sys_process_madvise(args[0], args[1], args[2], args[3] as i32, args[4])
            }
            SYSCALL_PROCESS_MRELEASE => sys_process_mrelease(args[0], args[1]),
            SYSCALL_CACHESTAT => sys_cachestat(args[0], args[1], args[2], args[3]),
            SYSCALL_MAP_SHADOW_STACK => sys_map_shadow_stack(args[0].into(), args[1], args[2]),
            SYSCALL_MSEAL => sys_mseal(args[0].into(), args[1], args[2]),
            SYSCALL_LANDLOCK_CREATE_RULESET => {
                sys_landlock_create_ruleset(args[0], args[1], args[2] as u32)
            }
            SYSCALL_LANDLOCK_ADD_RULE => {
                sys_landlock_add_rule(args[0], args[1] as u32, args[2], args[3] as u32)
            }
            SYSCALL_LANDLOCK_RESTRICT_SELF => sys_landlock_restrict_self(args[0], args[1] as u32),
            SYSCALL_FUTEX_WAITV => {
                sys_futex_waitv(args[0], args[1], args[2] as u32, args[3], args[4]).await
            }
            SYSCALL_FCHMODAT2 => sys_fchmodat(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3] as i32,
            ),
            SYSCALL_FUTEX_WAKE => {
                sys_futex_wake(args[0], args[1] as u64, args[2] as i32, args[3] as u32)
            }
            SYSCALL_FUTEX_WAIT => {
                sys_futex_wait(
                    args[0],
                    args[1] as u64,
                    args[2] as u64,
                    args[3] as u32,
                    args[4],
                    args[5],
                )
                .await
            }
            SYSCALL_FUTEX_REQUEUE => {
                sys_futex_requeue(args[0], args[1] as u32, args[2] as i32, args[3] as i32)
            }
            SYSCALL_OPEN_TREE => {
                sys_open_tree(args[0] as isize, args[1] as *const u8, args[2] as u32)
            }
            SYSCALL_MOUNT_SETATTR => sys_mount_setattr(
                args[0] as isize,
                args[1] as *const u8,
                args[2] as u32,
                args[3],
                args[4],
            ),
            SYSCALL_STATMOUNT => sys_statmount(args[0], args[1], args[2], args[3] as u32),
            SYSCALL_LISTMOUNT => sys_listmount(args[0], args[1], args[2], args[3] as u32),
            SYSCALL_LSM_GET_SELF_ATTR => {
                sys_lsm_get_self_attr(args[0] as u32, args[1], args[2], args[3] as u32)
            }
            SYSCALL_LSM_SET_SELF_ATTR => {
                sys_lsm_set_self_attr(args[0] as u32, args[1], args[2] as u32, args[3] as u32)
            }
            SYSCALL_LSM_LIST_MODULES => sys_lsm_list_modules(args[0], args[1], args[2] as u32),
            _ => {
                // 全部已登记的 SyscallNum 变体均在上方覆盖；此处理论不可达，仅为补全 if-else 链。
                unreachable!("unhandled syscall variant: {:?}", call)
            }
        }
    };
    // syscall 结果在统一出口转换：失败分支返回负 errno，成功分支原样返回。
    #[cfg(feature = "perfdiag")]
    perf_syscall_probe::end(syscall_id, perf_entry_probe);
    #[cfg(feature = "perfdiag")]
    if let (Some(sample), Some(task)) = (perf_syscall_sample, current_task()) {
        crate::diag::perf::syscall_sample_finish(sample, task.perf_live_kernel_ns());
    }
    // 现场探针只记录 fd/网络关键 syscall 的硬错误出口。它不在官方/普通构建中，
    // 也不为成功调用或 EAGAIN/EINTR 记账；因此可以定位 Wget/Git/TLS 最终暴露
    // 的 errno，又不会用 INFO 级全链路日志改变 TCP 竞态时序。参数按原始
    // 寄存器值保留，便于反查 fd、flags 与用户指针。
    #[cfg(feature = "field_trace")]
    if let Err(error) = result {
        if matches!(
            call,
            SyscallNum::SYSCALL_CLOSE
                | SyscallNum::SYSCALL_FCNTL
                | SyscallNum::SYSCALL_IOCTL
                | SyscallNum::SYSCALL_READ
                | SyscallNum::SYSCALL_WRITE
                | SyscallNum::SYSCALL_READV
                | SyscallNum::SYSCALL_WRITEV
                | SyscallNum::SYSCALL_PPOLL
                | SyscallNum::SYSCALL_PSELECT6
                | SyscallNum::SYSCALL_SOCKET
                | SyscallNum::SYSCALL_CONNECT
                | SyscallNum::SYSCALL_SENDTO
                | SyscallNum::SYSCALL_RECVFROM
                | SyscallNum::SYSCALL_SETSOCKOPT
                | SyscallNum::SYSCALL_GETSOCKOPT
                | SyscallNum::SYSCALL_SHUTDOWN
                | SyscallNum::SYSCALL_SENDMSG
                | SyscallNum::SYSCALL_RECVMSG
        ) && !matches!(error, SysError::EAGAIN | SysError::EINTR)
        {
            let tid = current_task().map_or(usize::MAX, |task| task.tid());
            println!(
                "[FIELD_FD_ERROR] tid={} syscall={} call={:?} error={:?} args={:#x?}",
                tid, syscall_id, call, error, args
            );
        }
    }
    result.map_or_else(|code| -code.code(), |value| value)
}

/// 空操作占位实现
pub fn sys_temp(syscall_id: SyscallNum) -> SysResult {
    log::warn!("[sys_temp]: syscall {:?} unimplement", syscall_id);
    Ok(0)
}
