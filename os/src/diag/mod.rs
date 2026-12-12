//! [6.2/6.x] 诊断与可观测性子系统（飞行记录仪等）。
//!
//! 前因：内核诊断只有 panic backtrace，对 SMP 并发 bug 几乎无用（见 flight_recorder.rs）。
//! 后果：收敛成统一 diag 模块；当前提供 per-core 飞行记录仪，故障时 dump 跨核因果时间线。

/// 现场专项探针。
///
/// 用法：`crate::self_diag!("sched", "pid={} stage=pending", pid);`
/// `self_diag` feature 关闭时，整个输出块在编译期消失；开启时直接使用统一控制台，
/// 不依赖全局 `log` 等级，因此可以与 ERROR/WARN/INFO 任意组合。
#[macro_export]
macro_rules! self_diag {
    ($tag:literal, $fmt:literal $(, $($arg:tt)+)?) => {{
        #[cfg(feature = "self_diag")]
        {
            $crate::println!(
                "[SELF_DIAG {}] {}",
                $tag,
                format_args!($fmt $(, $($arg)+)?)
            );
        }
    }};
}

pub mod flight_recorder;
// [DIAG·临时取证] 宽域探针，取证后整块删除。
#[cfg(feature = "smp")]
pub mod wide;
// 真单核只保留内核统计所需的原子计数与同签名空操作，不编译跨核队列普查、
// WFI 归因和其它 SMP 取证代码。
pub mod pstore;
#[cfg(not(feature = "smp"))]
#[path = "wide_single.rs"]
pub mod wide;
// [观测] timer-IRQ 心跳：定时器中断里直写 UART 打各核进度，不依赖调度器（feature `heartbeat`，默认关）。
pub mod heartbeat;
// [活性看门狗] 核间心跳互督：某核 10 秒收不到 timer 中断(关中断楔死)即被别核 panic 点名。
// **常开**——每核每 10ms 一次原子写 + 每 1.28s 一次只读巡查，零热路径代价；换来的是
// 把「静默挂死整轮评测」变成「10 秒内带核号的第一现场报错」。
#[cfg(feature = "smp")]
pub mod liveness;
// [性能剖面] 每核无锁累计 + 低频聚合直写；feature `perfdiag` 默认关闭。
#[cfg(feature = "perfdiag")]
pub mod perf;
// [bring-up] NETCHECK:内核内主动 TCP 连公网自检(feature `netcheck`,隐含 net_outbound,默认关)。
#[cfg(feature = "netcheck")]
pub mod netcheck;
// [题一专项] COW/文件 I/O 固定环；仅失败时输出最近窗口。
#[cfg(feature = "cagentdiag")]
pub mod cagent;
// [单核生命周期专项] kill / signal / exit 因果链；正式构建完全剔除。
#[cfg(feature = "lifecycle_diag")]
pub mod lifecycle;

pub use flight_recorder::{dump, freeze, freeze_and_dump, record, record4, EvKind};

// [6.3] lockdep：运行期锁依赖图 + 死锁环检测（feature-gated，默认关闭、release 不激活）。
#[cfg(feature = "lockdep")]
pub mod lockdep;
