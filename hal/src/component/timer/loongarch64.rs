// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/timer/loongarch64.rs —— 原样保留 / 仅微调,特此声明并致谢。
use loongArch64::register;

use core::sync::atomic::{AtomicUsize, Ordering};

use super::{Timer, TimerHal};

impl TimerHal for Timer {
    #[inline(always)]
    fn read() -> usize {
        let mut counter: usize;
        unsafe {
            core::arch::asm!(
            "rdtime.d {},{}",
            out(reg)counter,
            out(reg)_,
            );
        }
        counter
    }
    #[inline]
    fn set_timer(timer: usize) {
        let cur = Timer::read();
        let init_val = if cur > timer {
            4
        } else {
            (timer - cur + 3) & !3
        };
        register::tcfg::set_init_val(init_val);
        register::ticlr::clear_timer_interrupt();
        register::tcfg::set_en(true);
        register::tcfg::set_periodic(true);
    }

    #[inline(always)]
    fn acknowledge_timer(_next_timer: usize) {
        // TCFG 以 periodic 模式自动重装；每拍只需清除中断状态。
        register::ticlr::clear_timer_interrupt();
    }

    #[inline]
    fn get_timer_freq() -> usize {
        static TIMER_FREQ: AtomicUsize = AtomicUsize::new(0);
        // 这里只缓存一个独立标量，没有随频率发布的其它初始化状态；Relaxed 已足够。
        // get_current_time_duration 在每次 trap/switch 都会调用，避免为永不变化的频率
        // 在 LA 热路径反复执行 acquire/release 屏障。
        let cached = TIMER_FREQ.load(Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        let detected = loongArch64::time::get_timer_freq();
        TIMER_FREQ.store(detected, Ordering::Relaxed);
        detected
    }
}
