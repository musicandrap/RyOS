//! [framediag] 帧泄漏诊断：统计地址空间生灭、空闲帧与 per-CPU 缓存快照。
//! 仅 `framediag` feature 编译,默认零开销。用法:
//!   单核运行若要观察 SMP per-CPU 帧缓存，使用
//!   在显式诊断构建中启用 `FRAMEDIAG=1` 跑 fork 密集负载；
//!   普通 `SMP=1` 是不编译 `smp` feature 的真单核构建。
//!
//! 判读:
//!   - `free + cache` 应随 fork/exit 大体回到原水位；持续下降且 `uvm_live` 不降意味着真泄漏。
//!   - `uvm_live` 持续增长 → 地址空间没被 drop(TCB 残留引用)→ 页表+数据帧整体泄漏。
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub static UVM_NEW: AtomicUsize = AtomicUsize::new(0); // UserAddrSpace 构造(new + from_existed)
pub static UVM_DROP: AtomicUsize = AtomicUsize::new(0); // UserAddrSpace::Drop 次数
pub static FORKS: AtomicUsize = AtomicUsize::new(0);
pub static TCB_DROP: AtomicUsize = AtomicUsize::new(0); // TaskBlock::Drop 次数
pub static REAPS: AtomicUsize = AtomicUsize::new(0); // reap_waited_child 次数
pub static LAST_REAP_SC: AtomicUsize = AtomicUsize::new(0); // 上次 reap 时子 TCB 的 Arc::strong_count
pub static MAX_REAP_SC: AtomicUsize = AtomicUsize::new(0); // reap 时见过的最大 strong_count

#[inline]
pub fn uvm_new() {
    UVM_NEW.fetch_add(1, Relaxed);
}

#[inline]
pub fn tcb_drop() {
    TCB_DROP.fetch_add(1, Relaxed);
}

/// reap 时调用,记录被 reap 子 TCB 的 Arc 强引用计数(移除 TASK_MANAGER+children 之后)。
/// 若 >1 → 有残留引用持有它(就是泄漏的环),它在 reap 返回后也不会归零 → 不 drop。
#[inline]
pub fn on_reap(strong_count: usize) {
    REAPS.fetch_add(1, Relaxed);
    LAST_REAP_SC.store(strong_count, Relaxed);
    MAX_REAP_SC.fetch_max(strong_count, Relaxed);
}

#[inline]
pub fn uvm_drop() {
    UVM_DROP.fetch_add(1, Relaxed);
}

/// fork 选址点每次调用:计数 + 每 64 次打一帧账快照。
pub fn on_fork() {
    let n = FORKS.fetch_add(1, Relaxed) + 1;
    if n % 64 == 0 {
        snapshot(n);
    }
}

/// 打印当前帧账。
pub fn snapshot(forks: usize) {
    let free = crate::mm::allocator::remaining_frames();
    let cache = crate::mm::allocator::percpu_cache_total();
    let drops = UVM_DROP.load(Relaxed);
    let uvm_live = UVM_NEW.load(Relaxed).saturating_sub(drops);
    let tcb_drop = TCB_DROP.load(Relaxed);
    let reaps = REAPS.load(Relaxed);
    let reap_sc = LAST_REAP_SC.load(Relaxed);
    let reap_sc_max = MAX_REAP_SC.load(Relaxed);
    hal::println!(
        "[framediag] fork={} free={} +cache={} sum={} | uvm_live={} uvm_drop={} | tcb_drop={} reaps={} reap_sc={}(max{})",
        forks, free, cache, free + cache, uvm_live, drops,
        tcb_drop, reaps, reap_sc, reap_sc_max
    );
}
