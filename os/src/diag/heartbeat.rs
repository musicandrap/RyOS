//! [观测] timer-IRQ 心跳（feature `heartbeat`，默认关）。
//!
//! 定时器中断周期输出每核用户任务 poll 增量，用于区分运行缓慢与调度停滞。
//! 这里只保留定长原子计数和 UART 直写；不在中断中排空控制台、遍历任务/网络状态或读取资源统计。

#[cfg(feature = "heartbeat")]
mod imp {
    use core::fmt::Write;
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use hal::board::MAX_PROCESSORS;
    use hal::instruction::{Instruction, InstructionHal};

    /// 每核用户任务 poll 计数。
    static SCHED_TICKS: [AtomicU64; MAX_PROCESSORS] = [const { AtomicU64::new(0) }; MAX_PROCESSORS];
    /// 上一次心跳的 poll 计数快照。
    static LAST: [AtomicU64; MAX_PROCESSORS] = [const { AtomicU64::new(0) }; MAX_PROCESSORS];
    /// 全局定时器 tick 计数。
    static HB_TICKS: AtomicUsize = AtomicUsize::new(0);

    /// 心跳周期（约 1 秒量级，只用于趋势观测）。
    const HB_PERIOD: usize = crate::config::PREEMPT_TICK_HZ * MAX_PROCESSORS;

    /// 记录本核完成一次用户任务 poll。
    #[inline]
    pub fn record_schedule() {
        let cpu = Instruction::get_tp();
        if cpu < MAX_PROCESSORS {
            SCHED_TICKS[cpu].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 把 fmt 写入定长栈缓冲，避免在中断中分配内存。
    struct BufW<'a> {
        buf: &'a mut [u8],
        pos: usize,
    }

    impl Write for BufW<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for &b in s.as_bytes() {
                if self.pos < self.buf.len() {
                    self.buf[self.pos] = b;
                    self.pos += 1;
                }
            }
            Ok(())
        }
    }

    /// 定时器中断中的最小心跳：周期输出每核 poll 增量。
    pub fn on_timer_tick() {
        let n = HB_TICKS.fetch_add(1, Ordering::Relaxed);
        if n % HB_PERIOD != 0 {
            return;
        }

        let cpu = Instruction::get_tp();
        let mut buf = [0u8; 384];
        let mut w = BufW {
            buf: &mut buf,
            pos: 0,
        };
        let _ = write!(w, "[HB n={}]", n);
        for i in 0..MAX_PROCESSORS {
            let cur = SCHED_TICKS[i].load(Ordering::Relaxed);
            let last = LAST[i].swap(cur, Ordering::Relaxed);
            let delta = cur.wrapping_sub(last);
            let _ = write!(w, " c{}=+{}", i, delta);
        }
        let _ = write!(w, " (hb-cpu={})\r\n", cpu);
        let len = w.pos;
        hal::console::console_emit_direct(&buf[..len]);
    }
}

#[cfg(feature = "heartbeat")]
#[inline]
pub fn record_schedule() {
    imp::record_schedule()
}

#[cfg(feature = "heartbeat")]
#[inline]
pub fn on_timer_tick() {
    imp::on_timer_tick()
}

#[cfg(not(feature = "heartbeat"))]
#[inline(always)]
pub fn record_schedule() {}

#[cfg(not(feature = "heartbeat"))]
#[inline(always)]
pub fn on_timer_tick() {}
