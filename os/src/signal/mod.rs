//! 内核信号子模块
#![allow(missing_docs)]

mod action;
mod handler;
mod manager;
pub mod msg_queue;
pub use action::*;
pub use handler::*;
pub use manager::*;

// 标准信号
/// 控制终端检测到挂断，或控制进程已终止
pub const SIGHUP: usize = 1;
/// 来自键盘的中断
pub const SIGINT: usize = 2;
/// 来自键盘的退出请求
pub const SIGQUIT: usize = 3;
/// 非法指令
pub const SIGILL: usize = 4;
/// 跟踪/断点陷阱
pub const SIGTRAP: usize = 5;
/// 由 abort(3) 触发的中止信号
pub const SIGABRT: usize = 6;
/// 总线错误（非法内存访问）
pub const SIGBUS: usize = 7;
/// 错误的算术运算
pub const SIGFPE: usize = 8;
/// 杀死信号
pub const SIGKILL: usize = 9;
/// 用户自定义信号 1
pub const SIGUSR1: usize = 10;
/// 无效的内存引用
pub const SIGSEGV: usize = 11;
/// 用户自定义信号 2
pub const SIGUSR2: usize = 12;
/// 管道破裂：向无读者的管道写入；参见 pipe(7)
pub const SIGPIPE: usize = 13;
/// 来自 alarm(2) 的定时器信号
pub const SIGALRM: usize = 14;
/// 终止信号
pub const SIGTERM: usize = 15;
/// 协处理器栈错误（已弃用）
pub const SIGSTKFLT: usize = 16;
/// 子进程已停止或已终止
pub const SIGCHLD: usize = 17;
/// 若处于停止状态则继续运行
pub const SIGCONT: usize = 18;
/// 停止进程
pub const SIGSTOP: usize = 19;
/// 在终端键入的停止
pub const SIGTSTP: usize = 20;
/// 后台进程的终端输入
pub const SIGTTIN: usize = 21;
/// 后台进程的终端输出
pub const SIGTTOU: usize = 22;
/// 套接字上出现紧急情况（4.2BSD）
pub const SIGURG: usize = 23;
/// CPU 时间超限（4.2BSD）；
/// 参见 setrlimit(2)
pub const SIGXCPU: usize = 24;
/// 文件大小超限（4.2BSD）；
/// 参见 setrlimit(2)
pub const SIGXFSZ: usize = 25;
/// 虚拟闹钟（4.2BSD）
pub const SIGVTALRM: usize = 26;
/// 性能分析定时器到期
pub const SIGPROF: usize = 27;
/// 窗口尺寸变化信号（4.3BSD, Sun）
pub const SIGWINCH: usize = 28;
/// 现可进行 I/O（4.2BSD）
pub const SIGIO: usize = 29;
/// 电源故障（System V）
pub const SIGPWR: usize = 30;
/// 非法的系统调用（SVr4）
pub const SIGSYS: usize = 31;

// 实时信号区段：编号 32~64，共 33 个，由内核独立编排，
// 可用区间的上下界分别由 SIGRTMIN / SIGRTMAX 给出。
/// 实时信号最小编号
pub const SIGRTMIN: usize = 32;
/// SIGRTMIN 之上的第一个实时信号
pub const SIGRT_1: usize = SIGRTMIN + 1;
/// 实时信号最大编号
pub const SIGRTMAX: usize = 64;

pub const SS_ONSTACK: i32 = 1;
pub const SS_DISABLE: i32 = 2;
pub const SS_AUTODISARM: i32 = 1_i32 << 31;
pub const MINSIGSTKSZ: usize = 2048;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SigAltStack {
    pub ss_sp: usize,
    pub ss_flags: i32,
    pub ss_size: usize,
}

impl SigAltStack {
    pub const fn disabled() -> Self {
        Self {
            ss_sp: 0,
            ss_flags: SS_DISABLE,
            ss_size: 0,
        }
    }

    #[inline]
    pub fn is_disabled(self) -> bool {
        self.ss_flags == SS_DISABLE
    }

    #[inline]
    pub fn end(self) -> Option<usize> {
        (!self.is_disabled())
            .then(|| self.ss_sp.checked_add(self.ss_size))
            .flatten()
    }

    /// Linux treats an SP in `(ss_sp, ss_sp + ss_size]` as running on the
    /// downward-growing alternate stack.
    #[inline]
    pub fn contains_sp(self, sp: usize) -> bool {
        self.end().map_or(false, |end| self.ss_sp < sp && sp <= end)
    }

    /// Export the configured stack together with the dynamic state observed
    /// at `sp`.  `SS_ONSTACK` is output-only and never stored as configuration.
    #[inline]
    pub fn reported_at(self, sp: usize) -> Self {
        if self.is_disabled() {
            Self::disabled()
        } else if self.contains_sp(sp) {
            Self {
                ss_flags: SS_ONSTACK,
                ..self
            }
        } else {
            self
        }
    }
}

impl Default for SigAltStack {
    fn default() -> Self {
        Self::disabled()
    }
}

bitflags! {
    /// 信号集合：每个标志位对应一个信号号（位 n-1 表示信号 n）。
    pub struct SigSet: usize {
        // ===== 1~31：POSIX 标准信号 =====
        // ★[借鉴·Chronix] 下 32 行沿用自 Chronix:os/src/signal/mod.rs
        const SIGHUP    = 1 << (SIGHUP -1);
        const SIGINT    = 1 << (SIGINT - 1);
        const SIGQUIT   = 1 << (SIGQUIT - 1);
        const SIGILL    = 1 << (SIGILL - 1);
        const SIGTRAP   = 1 << (SIGTRAP - 1);
        const SIGABRT   = 1 << (SIGABRT - 1);
        const SIGBUS    = 1 << (SIGBUS - 1);
        const SIGFPE    = 1 << (SIGFPE - 1);
        const SIGKILL   = 1 << (SIGKILL - 1);
        const SIGUSR1   = 1 << (SIGUSR1 - 1);
        const SIGSEGV   = 1 << (SIGSEGV - 1);
        const SIGUSR2   = 1 << (SIGUSR2 - 1);
        const SIGPIPE   = 1 << (SIGPIPE - 1);
        const SIGALRM   = 1 << (SIGALRM - 1);
        const SIGTERM   = 1 << (SIGTERM - 1);
        const SIGSTKFLT = 1 << (SIGSTKFLT- 1);
        const SIGCHLD   = 1 << (SIGCHLD - 1);
        const SIGCONT   = 1 << (SIGCONT - 1);
        const SIGSTOP   = 1 << (SIGSTOP - 1);
        const SIGTSTP   = 1 << (SIGTSTP - 1);
        const SIGTTIN   = 1 << (SIGTTIN - 1);
        const SIGTTOU   = 1 << (SIGTTOU - 1);
        const SIGURG    = 1 << (SIGURG - 1);
        const SIGXCPU   = 1 << (SIGXCPU - 1);
        const SIGXFSZ   = 1 << (SIGXFSZ - 1);
        const SIGVTALRM = 1 << (SIGVTALRM - 1);
        const SIGPROF   = 1 << (SIGPROF - 1);
        const SIGWINCH  = 1 << (SIGWINCH - 1);
        const SIGIO     = 1 << (SIGIO - 1);
        const SIGPWR    = 1 << (SIGPWR - 1);
        const SIGSYS    = 1 << (SIGSYS - 1);

        // ===== 32~64：实时信号（按编号顺序铺开各比特位）=====
        // ★[借鉴·Chronix] 下 36 行沿用自 Chronix:os/src/signal/mod.rs
        const SIGRTMIN  = 1 << (SIGRTMIN- 1);
        const SIGRT_1   = 1 << (SIGRT_1 - 1);
        const SIGRT2    = 1 << (34 - 1);
        const SIGRT3    = 1 << (35 - 1);
        const SIGRT4    = 1 << (36 - 1);
        const SIGRT5    = 1 << (37 - 1);
        const SIGRT6    = 1 << (38 - 1);
        const SIGRT7    = 1 << (39 - 1);
        const SIGRT8    = 1 << (40 - 1);
        const SIGRT9    = 1 << (41 - 1);
        const SIGRT10    = 1 << (42 - 1);
        const SIGRT11    = 1 << (43 - 1);
        const SIGRT12   = 1 << (44 - 1);
        const SIGRT13   = 1 << (45 - 1);
        const SIGRT14   = 1 << (46 - 1);
        const SIGRT15   = 1 << (47 - 1);
        const SIGRT16   = 1 << (48 - 1);
        const SIGRT17   = 1 << (49 - 1);
        const SIGRT18   = 1 << (50 - 1);
        const SIGRT19   = 1 << (51 - 1);
        const SIGRT20   = 1 << (52 - 1);
        const SIGRT21   = 1 << (53 - 1);
        const SIGRT22   = 1 << (54 - 1);
        const SIGRT23   = 1 << (55 - 1);
        const SIGRT24   = 1 << (56 - 1);
        const SIGRT25   = 1 << (57 - 1);
        const SIGRT26   = 1 << (58 - 1);
        const SIGRT27   = 1 << (59 - 1);
        const SIGRT28   = 1 << (60 - 1);
        const SIGRT29   = 1 << (61 - 1);
        const SIGRT30   = 1 << (62 - 1);
        const SIGRT31   = 1 << (63 - 1);
        const SIGMAX   = 1 << (SIGRTMAX - 1);
    }
}

/// 信号集合掩码运算的三种动作分派标签。
/// `add_sig` / `contain_sig` / `remove_sig` 的差异仅在最终落到
/// 哪个 bitflags 原语上，故先归并为统一的位计算管线再按标签分流。
#[derive(Clone, Copy)]
enum SigBitOp {
    /// 置位（insert）
    Insert,
    /// 测位（contains），返回值经 Apply 透传
    Probe,
    /// 清位（remove）
    Strip,
}

impl SigSet {
    /// 把 1..=64 的信号号映射为对应的单比特掩码。
    /// 信号 n 占用第 (n-1) 位，与 Linux 的 sigset 布局一致。
    #[inline]
    fn bit_of(signo: usize) -> SigSet {
        let shift = signo - 1;
        let raw: usize = 1 << shift;
        match SigSet::from_bits(raw) {
            Some(mask) => mask,
            None => panic!("called `Option::unwrap()` on a `None` value"),
        }
    }

    /// 统一的位运算分派：先算出掩码，再按 `op` 落到具体的 bitflags 原语。
    /// 仅 `Probe` 关心返回值，其余两路恒返回 `false`。
    #[inline]
    fn dispatch_bit(&mut self, signo: usize, op: SigBitOp) -> bool {
        let mask = Self::bit_of(signo);
        match op {
            SigBitOp::Insert => {
                self.insert(mask);
                false
            }
            SigBitOp::Probe => self.contains(mask),
            SigBitOp::Strip => {
                self.remove(mask);
                false
            }
        }
    }

    pub fn add_sig(&mut self, signo: usize) {
        let _ = self.dispatch_bit(signo, SigBitOp::Insert);
    }

    pub fn contain_sig(&self, signo: usize) -> bool {
        let mut probe = *self;
        probe.dispatch_bit(signo, SigBitOp::Probe)
    }

    pub fn remove_sig(&mut self, signo: usize) {
        let _ = self.dispatch_bit(signo, SigBitOp::Strip);
    }
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
/// Unix 信号信息结构体
pub struct SigInfo {
    /// 信号编号
    pub si_signo: usize,
    /// 标识信号来源的 si_code
    pub si_code: i32,
    /// 发送方的进程 pid
    pub si_pid: Option<usize>,
    /// 发送方/子进程的真实用户 ID。
    pub si_uid: u32,
    /// 同步故障对应的用户虚拟地址（SIGSEGV/SIGILL/SIGBUS/SIGFPE/SIGTRAP）。
    pub si_addr: usize,
    /// SIGCHLD 的退出码或致命/停止信号号。
    pub si_status: i32,
    /// Raw `sigval` payload.  POSIX timers preserve the user-provided union
    /// exactly; ordinary signals leave it at zero.
    pub si_value: usize,
    /// POSIX timer namespace ID (`si_timerid`).
    pub si_timerid: i32,
    /// POSIX timer overruns reported with this delivery (`si_overrun`).
    pub si_overrun: i32,
    /// errno payload used by SIGSYS/seccomp and other kernel-generated forms.
    pub si_errno: i32,
    /// SIGSYS instruction address and decoded syscall identity.
    pub si_call_addr: usize,
    pub si_syscall: i32,
    pub si_arch: u32,
}

impl SigInfo {
    // —— si_code：标识信号来源类别 ——
    /// 用户态主动发出：kill / sigsend / raise
    pub const USER: i32 = 0;
    /// 内核内部某处触发
    pub const KERNEL: i32 = 0x80;
    /// 经 sigqueue 排队送达
    pub const QUEUE: i32 = -1;
    /// POSIX 定时器超时触发
    pub const TIMER: i32 = -2;
    /// 实时消息队列状态变更触发
    pub const MESGQ: i32 = -3;
    /// 异步 I/O（AIO）完成触发
    pub const ASYNCIO: i32 = -4;
    /// 排队中的 SIGIO 触发
    pub const SIGIO: i32 = -5;
    /// tkill 系统调用触发
    pub const TKILL: i32 = -6;
    /// execve() 收尾时清理同组其余线程触发
    pub const DETHREAD: i32 = -7;
    /// glibc 异步名字解析结束触发
    pub const ASYNCNL: i32 = -60;

    // 同步硬件异常的 si_code。数值按各信号自己的 Linux 命名空间解释。
    pub const ILL_ILLOPC: i32 = 1;
    pub const SEGV_MAPERR: i32 = 1;
    pub const SEGV_ACCERR: i32 = 2;

    // —— SIGCHLD 专用的 si_code，描述子进程的状态变迁 ——
    /// 子进程正常 exit 退出
    pub const CLD_EXITED: i32 = 1;
    /// 子进程被信号 kill
    pub const CLD_KILLED: i32 = 2;
    /// 子进程异常终止（伴随 core dump）
    pub const CLD_DUMPED: i32 = 3;
    /// 被 trace 的子进程命中陷阱
    pub const CLD_TRAPPED: i32 = 4;
    /// 子进程进入停止态
    pub const CLD_STOPPED: i32 = 5;
    /// 停止态的子进程被恢复
    pub const CLD_CONTINUED: i32 = 6;
    /// SIGCHLD si_code 的取值上界
    // ★[借鉴·Chronix] 上 12 行沿用自 Chronix:os/src/signal/mod.rs
    pub const NSIGCHLD: i32 = 6;
}

#[derive(Default, Copy, Clone)]
#[repr(C)]
pub struct LinuxSigInfo {
    pub si_signo: i32,
    pub si_errno: i32,
    pub si_code: i32,
    pub _pad: [i32; 29],
    _align: [u64; 0],
}

impl LinuxSigInfo {
    pub fn queued_value(&self) -> usize {
        let low = self._pad[3] as u32 as usize;
        #[cfg(target_pointer_width = "64")]
        {
            return low | ((self._pad[4] as u32 as usize) << 32);
        }
        #[cfg(not(target_pointer_width = "64"))]
        low
    }
}

const _: () = {
    assert!(core::mem::size_of::<LinuxSigInfo>() == 128);
    assert!(core::mem::align_of::<LinuxSigInfo>() == 8);
    assert!(core::mem::offset_of!(LinuxSigInfo, si_signo) == 0);
    assert!(core::mem::offset_of!(LinuxSigInfo, si_errno) == 4);
    assert!(core::mem::offset_of!(LinuxSigInfo, si_code) == 8);
    assert!(core::mem::offset_of!(LinuxSigInfo, _pad) == 12);
};

/// Prefix model of the real RV64/LA64 Linux timer siginfo variant.  The union
/// is pointer-aligned, so its four-byte preamble gap is part of the ABI even
/// though LinuxSigInfo exposes the tail as a flat i32 pad.  Official glibc and
/// musl toolchains for both targets report 16/20/24 for these three fields.
#[repr(C)]
struct LinuxTimerSigInfoPrefix {
    si_signo: i32,
    si_errno: i32,
    si_code: i32,
    _union_align: i32,
    si_timerid: i32,
    si_overrun: i32,
    si_value: usize,
}

const _: () = {
    assert!(core::mem::offset_of!(LinuxTimerSigInfoPrefix, si_timerid) == 16);
    assert!(core::mem::offset_of!(LinuxTimerSigInfoPrefix, si_overrun) == 20);
    assert!(core::mem::offset_of!(LinuxTimerSigInfoPrefix, si_value) == 24);
};

impl From<SigInfo> for LinuxSigInfo {
    fn from(info: SigInfo) -> Self {
        let mut user = Self::default();
        user.si_signo = info.si_signo as i32;
        user.si_code = info.si_code;
        if info.si_code == SigInfo::TIMER {
            // The RV64/LA64 union is 8-byte aligned: `_pad[0]` is the preamble
            // gap, then timerid@16, overrun@20 and sigval@24.
            user._pad[1] = info.si_timerid;
            user._pad[2] = info.si_overrun;
            user._pad[3] = info.si_value as u32 as i32;
            #[cfg(target_pointer_width = "64")]
            {
                user._pad[4] = (info.si_value >> 32) as u32 as i32;
            }
        } else if info.si_signo == SIGSYS && info.si_code == 1 {
            // siginfo_t::_sigsys: union starts at offset 16 on both 64-bit
            // targets, followed by syscall number and AUDIT_ARCH.
            user.si_errno = info.si_errno;
            user._pad[1] = info.si_call_addr as u32 as i32;
            #[cfg(target_pointer_width = "64")]
            {
                user._pad[2] = (info.si_call_addr >> 32) as u32 as i32;
            }
            user._pad[3] = info.si_syscall;
            user._pad[4] = info.si_arch as i32;
        } else if info.si_signo == SIGCHLD {
            // siginfo_t::_sigchld: pid@16, uid@20, status@24.
            user._pad[1] = info.si_pid.unwrap_or(0) as i32;
            user._pad[2] = info.si_uid as i32;
            user._pad[3] = info.si_status;
        } else if matches!(info.si_signo, SIGILL | SIGTRAP | SIGFPE | SIGSEGV | SIGBUS) {
            // siginfo_t::_sigfault: fault address begins at offset 16.
            user._pad[1] = info.si_addr as u32 as i32;
            #[cfg(target_pointer_width = "64")]
            {
                user._pad[2] = (info.si_addr >> 32) as u32 as i32;
            }
        } else if matches!(info.si_code, SigInfo::QUEUE | SigInfo::MESGQ) {
            // rt/queued layout: pid@16, uid@20, sigval@24.
            user._pad[1] = info.si_pid.unwrap_or(0) as i32;
            user._pad[2] = info.si_uid as i32;
            user._pad[3] = info.si_value as u32 as i32;
            #[cfg(target_pointer_width = "64")]
            {
                user._pad[4] = (info.si_value >> 32) as u32 as i32;
            }
        } else {
            user._pad[1] = info.si_pid.unwrap_or(0) as i32;
            user._pad[2] = info.si_uid as i32;
        }
        user
    }
}
