// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/timer/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
//! Timer Hardware abstraction layer

pub struct Timer;

pub trait TimerHal {
    /// get current time
    fn read() -> usize;
    /// set next time interrupt
    fn set_timer(timer: usize);
    /// acknowledge a timer interrupt; one-shot implementations re-arm at `next_timer`.
    #[inline]
    fn acknowledge_timer(next_timer: usize) {
        Self::set_timer(next_timer);
    }
    /// get timer freq
    fn get_timer_freq() -> usize;
}

#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused)]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;

#[cfg(target_arch = "loongarch64")]
pub use loongarch64::*;
