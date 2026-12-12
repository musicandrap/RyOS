//! 真单核构建的宽域诊断门面。
//!
//! `/proc/stat`、`/proc/vmstat` 与若干正确性断言需要少量全局计数，但单核内核
//! 不应因此编译跨核队列扫描、WFI 来源归因或 SMP 诊断状态机。这里保留相同的
//! 公共接口：有稳定语义的标量继续计数，其余诊断入口为空操作。

use core::sync::atomic::{AtomicUsize, Ordering};

macro_rules! counters {
    ($($name:ident),+ $(,)?) => {
        $(pub static $name: AtomicUsize = AtomicUsize::new(0);)+
    };
}

counters!(
    BLK_SUBMIT,
    BLK_FINISH,
    BLK_SIGNAL,
    BLK_PUMP_WAKE,
    BLK_PUMP_POLL,
    BLK_LAST_INFLIGHT,
    BLK_LAST_PENDING,
    PLACEHOLDER_LIVE,
    PLACEHOLDER_WAITERS,
    N_FSYNC_SKIPPED,
    FAULT_ANON,
    FAULT_ANON_READ,
    FAULT_ANON_WRITE,
    FAULT_FILE,
    N_CLONE,
    N_EXECVE,
    WFI_SLEEP_CNT,
    WFI_SLEEP_SUM_US,
    WFI_WOKE_WITH_WORK,
    WFI_LONG_AND_WORK,
    WFI_WOKE_BY_TICK,
    WFI_TICK_AND_WORK,
    TIMER_FIRE_CNT,
    TIMER_OVERSHOOT_US,
    SYNCIO_CNT,
    SYNCIO_US,
    PC_HIT_READY,
    PC_HIT_INFLIGHT,
    PC_MISS_COLD,
    CTXT_SWITCHES,
    PGFAULT,
    PGMAJFAULT,
    LOOPBACK_PUSH,
    LOOPBACK_DRAIN,
    ACCEPT_BLOCK,
    CONNECT_BLOCK,
    SOCK_WAKE,
);

#[inline(always)]
pub fn record_syscall(_tid: usize, _id: usize) {}

#[inline(always)]
pub fn record_syscall_ret(_tid: usize, _id: usize) {}

#[inline(always)]
pub fn record_wfi_wake_source(by_tick: bool, work_on_wake: bool) {
    if by_tick {
        WFI_WOKE_BY_TICK.fetch_add(1, Ordering::Relaxed);
        if work_on_wake {
            WFI_TICK_AND_WORK.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[inline(always)]
pub fn record_timer_overshoot(overshoot_us: usize) {
    TIMER_FIRE_CNT.fetch_add(1, Ordering::Relaxed);
    TIMER_OVERSHOOT_US.fetch_add(overshoot_us, Ordering::Relaxed);
}

#[inline(always)]
pub fn record_sync_io(us: usize) {
    SYNCIO_CNT.fetch_add(1, Ordering::Relaxed);
    SYNCIO_US.fetch_add(us, Ordering::Relaxed);
}

#[inline(always)]
pub fn record_wfi_sleep(us: usize, work_on_wake: bool) {
    WFI_SLEEP_CNT.fetch_add(1, Ordering::Relaxed);
    WFI_SLEEP_SUM_US.fetch_add(us, Ordering::Relaxed);
    if work_on_wake {
        WFI_WOKE_WITH_WORK.fetch_add(1, Ordering::Relaxed);
    }
}

macro_rules! no_op_dumps {
    ($($name:ident),+ $(,)?) => {
        $(#[inline(always)] pub fn $name(_tag: &str) {})+
    };
}

no_op_dumps!(
    census_dump,
    blk_counters_dump,
    placeholder_dump,
    timer_overshoot_dump,
    sync_io_dump,
    wfi_reason_dump,
    page_cache_dump,
    pie_dump,
    net_counters_dump,
);
