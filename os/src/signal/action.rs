//! sigaction 相关的数据结构：用户态 ABI 布局与内核包装。

use hal::println;

use super::*;

#[derive(Debug, Clone, Copy)]
#[repr(C)]
/// 与用户态 `struct sigaction` 对应的 ABI 布局（riscv-linux）。
/// 字段顺序固定，受 #[repr(C)] 约束，不可调整。
pub struct SignalAct {
    /// 信号处理入口地址（即 sa_handler）
    pub sa_handler: usize,
    /// 处理行为的修饰标志位，取值见 SignalActFlag
    pub sa_flags: u32,
    /// 由 C 库内部使用的 restorer 地址，应用层勿用
    pub sa_restorer: usize,
    /// 执行处理函数期间临时屏蔽的信号集
    pub sa_mask: [SigSet; 1],
}

bitflags! {
    /// sa_flags 位掩码：逐位控制信号处理的细节行为。
    pub struct SignalActFlag : u32 {
        /// 仅对 SIGCHLD 生效：子进程停止时不通知父进程
        const SA_NOCLDSTOP = 1;
        /// 仅对 SIGCHLD 生效：子进程退出后不保留为僵尸
        const SA_NOCLDWAIT = 2;
        /// 使用三参数处理函数形态（int, siginfo_t*, void*）
        const SA_SIGINFO = 4;
        /// 在 sigaltstack(2) 注册的备用栈上执行处理函数
        const SA_ONSTACK = 0x08000000;
        /// BSD 兼容语义：信号打断的可重启系统调用自动重发
        const SA_RESTART = 0x10000000;
        /// 处理期间不自动屏蔽当前信号（除非已列入 sa_mask）
        const SA_NODEFER = 0x40000000;
        /// 进入处理函数后立即把该信号处置复位为默认
        const SA_RESETHAND = 0x80000000;
        /// 内部标志：C 库用它表示 sa_restorer 是信号跳板地址，非应用层所用
        const SA_RESTORER = 0x04000000;
    }
}

#[derive(Debug, Clone, Copy)]
/// 内核内部使用的 sigaction 包装：在 SignalAct 之外附带来源标记。
pub struct KSignalAct {
    /// 透传给用户态 ABI 的底层 sigaction
    pub sa: SignalAct,
    /// true 表示用户通过 rt_sigaction 显式设置；false 表示内核默认处置
    pub is_user: bool,
    /// 当前处置是否忽略；不依赖函数指针地址判断。
    pub is_ignored: bool,
}

impl KSignalAct {
    /// 以信号 `signo` 的默认处置构造一个 KSignalAct。
    /// `is_user_defined` 标记其来源，sa_mask/sa_flags/sa_restorer 全部清零。
    pub fn new(signo: usize, is_user_defined: bool) -> Self {
        let empty_mask = SigSet::from_bits(0).unwrap();
        let sa = SignalAct {
            sa_handler: get_default_handler(signo),
            sa_flags: 0,
            sa_restorer: 0,
            sa_mask: [empty_mask; 1],
        };
        Self {
            sa,
            is_user: is_user_defined,
            is_ignored: default_is_ignored(signo),
        }
    }
}
