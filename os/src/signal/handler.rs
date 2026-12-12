//! 默认信号处置（disposition）实现。
//!
//! 每个信号在内核里都有一个“当前处置”，决定进程收到它时的反应。
//! POSIX 默认动作共五类：Term（终止）、Ign（忽略）、Core（终止并转储）、
//! Stop（暂停）、Cont（恢复）。本文件分别给出这五类各自的内核处理函数，
//! 并提供按信号号反查默认处理函数的 `get_default_handler`。

use hal::trap::TrapContextHal;
use log::*;

use crate::{
    signal::{
        SigSet, SIGABRT, SIGBUS, SIGCHLD, SIGCONT, SIGFPE, SIGILL, SIGQUIT, SIGRTMAX, SIGSEGV,
        SIGSTOP, SIGSYS, SIGTRAP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGWINCH, SIGXCPU, SIGXFSZ,
    },
    task::current_task,
    utils::{dyn_future, Async},
};

/// 表示处置无效（出错）的哨兵值
pub const SIG_ERR: usize = usize::MAX;
/// 处置为“采用默认动作”。遇到该值需经 get_default_handler
/// 把它解析成对应信号的默认处理函数入口。
pub const SIG_DFL: usize = 0;
/// 处置为“忽略该信号”
pub const SIG_IGN: usize = 1;

pub type SigHandler = fn(i32);

/// Term 动作：直接终止进程。
pub fn term_sig_handler(signo: i32) {
    let current = current_task().unwrap().clone();
    #[cfg(feature = "lifecycle_diag")]
    {
        let (members, alive) = current.with_thread_group(|group| (group.len(), group.get_alive()));
        crate::diag::lifecycle::default_term(
            current.tid(),
            current.pid(),
            signo as usize,
            members,
            alive,
        );
    }
    #[cfg(feature = "cagentdiag")]
    {
        crate::diag::cagent::tracked_signal(current.tid(), "default-term", signo as usize);
        let raw_status = (current.exit_code() & 0xff80) | ((signo as usize) & 0x7f);
        crate::diag::cagent::tracked_exit_source(current.tid(), "signal-term", raw_status);
    }
    #[cfg(feature = "diag")]
    {
        let cx = current.get_trap_cx();
        crate::diag::record4(
            crate::diag::EvKind::FatalSig,
            current.gettid() as u64,
            signo as u64,
            *cx.sepc() as u64,
            *cx.tp() as u64,
        );
    }
    // 退出码低 7 位写入信号号，保留原退出码高位（0xff80 掩码），随后整组退出。
    let exit_code = (current.exit_code() & 0xff80) | ((signo as usize) & 0x7f);
    current.do_group_exit(exit_code);
}

/// Ign 动作：什么也不做，丢弃该信号。
pub fn ign_sig_handler(_signo: i32) {
    // 空实现：忽略意味着既不终止也不暂停，直接返回。
}

/// Core 动作：终止进程，并（理论上）落盘 core dump。
/// core dump 即进程终止瞬间的内存映像快照文件。
pub fn core_sig_handler(signo: i32) {
    let current = current_task().unwrap().clone();
    #[cfg(feature = "cagentdiag")]
    if signo as usize == SIGABRT {
        hal::println!(
            "[ABRTDIAG core-enter] tid={} pid={}",
            current.tid(),
            current.pid(),
        );
    }
    #[cfg(feature = "cagentdiag")]
    {
        crate::diag::cagent::tracked_signal(current.tid(), "default-core", signo as usize);
        let raw_status = (signo as usize & 0x7f) | 0x80;
        crate::diag::cagent::tracked_exit_source(current.tid(), "signal-core", raw_status);
    }
    #[cfg(feature = "diag")]
    {
        let cx = current.get_trap_cx();
        crate::diag::record4(
            crate::diag::EvKind::FatalSig,
            current.gettid() as u64,
            signo as u64,
            *cx.sepc() as u64,
            *cx.tp() as u64,
        );
    }
    info!(
        "[core_sig_handler]: task {} recv sig {}, terminated and coredump",
        current.gettid(),
        signo
    );

    // 退出码低 7 位为信号号，再置 0x80 位表示发生了 core dump，然后整组退出。
    current.do_group_exit((signo as usize & 0x7f) | 0x80);
    // TODO: 暂未真正生成 core dump 文件，后续可补。
}

/// Stop 动作：把进程（整个线程组）挂起为暂停态。
pub fn stop_sig_handler(signo: i32) {
    let current = current_task().unwrap().clone();
    info!(
        "[stop_sig_handler]: task {} recv sig {}, stop",
        current.gettid(),
        signo
    );

    // 暂停作用于整个线程组：逐个置为 stopped，并指定仅 SIGCONT 能将其唤醒。
    current.with_thread_group(|tg| {
        tg.iter().for_each(|thread| {
            thread.set_stopped();
            thread.set_wake_up_sigs(SigSet::SIGCONT);
        });
    });
    let leader = current.get_leader();
    leader.publish_wait_status(((signo as usize & 0xff) << 8) | 0x7f);
    leader.notify_parent();
}

/// Cont 动作：若进程此前被暂停，则令其恢复运行。
pub fn cont_sig_handler(signo: i32) {
    let current = current_task().unwrap().clone();
    info!(
        "[cont_sig_handler]: task {} recv sig {}, continue",
        current.gettid(),
        signo
    );

    // 只把处于暂停态的线程恢复为运行态并唤醒，已在运行的保持不动。
    let mut resumed = false;
    current.with_thread_group(|tg| {
        for thread in tg.iter() {
            if !thread.is_stopped() {
                continue;
            }
            thread.set_running();
            thread.wake();
            resumed = true;
        }
    });
    // “已继续”状态已在 SIGCONT 的即时恢复点发布；这里仅补齐同组其余线程。
    let _ = resumed;
}

// 以下三张表枚举了“默认动作不是 Term”的信号。
// 凡未落入任一表（含全部实时信号）的，一律按默认动作 Term 处理——
// 这与 Linux 对未捕获实时信号的约定一致。

/// 默认动作为 Core（终止并产生 core dump）的信号集合
const CORE_SIGNALS: &[usize] = &[
    SIGQUIT, SIGILL, SIGTRAP, SIGABRT, SIGBUS, SIGFPE, SIGSEGV, SIGXCPU, SIGXFSZ, SIGSYS,
];

/// 默认动作为 Ign（直接忽略）的信号集合
const IGNORE_SIGNALS: &[usize] = &[SIGCHLD, SIGURG, SIGWINCH];

/// 查询信号的 Linux 默认处置是否为忽略。
///
/// 处置身份必须作为数据保存；Rust/LLVM 可为同一源函数生成不同实例或
/// thunk，因此不能通过函数指针数值相等性判断 SIG_IGN。
#[inline]
pub fn default_is_ignored(signo: usize) -> bool {
    IGNORE_SIGNALS.contains(&signo)
}

/// 默认动作为 Stop（暂停进程）的信号集合
const STOP_SIGNALS: &[usize] = &[SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU];

/// 查询给定信号号默认绑定的处理函数（即其默认动作所对应的入口）。
///
/// 采用分类表查找而非逐一 match：先看是否落在 Core/Ign/Stop 三类，
/// 再单独处理 Cont（仅 SIGCONT），其余统统回落到 Term。
pub fn get_default_handler(signo: usize) -> usize {
    assert!(signo <= SIGRTMAX);

    let handler_fn: SigHandler = if signo == SIGCONT {
        cont_sig_handler
    } else if CORE_SIGNALS.contains(&signo) {
        core_sig_handler
    } else if IGNORE_SIGNALS.contains(&signo) {
        ign_sig_handler
    } else if STOP_SIGNALS.contains(&signo) {
        stop_sig_handler
    } else {
        // 含 SIGHUP/SIGINT/SIGKILL/SIGTERM 等以及所有实时信号
        term_sig_handler
    };

    handler_fn as *const SigHandler as usize
}
