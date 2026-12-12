//! WakerCell — 安全唤醒器
//!
//! 职责：原子 waker 注册/取消/唤醒
//! 依赖：无外部依赖

use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "field_trace")]
use core::sync::atomic::{AtomicU64, AtomicUsize};
use core::task::Waker;

use crate::sync::mutex::SpinNoIrqLock;

#[cfg(feature = "field_trace")]
static FIELD_WAITERS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// 标记正在等待 netperf 控制连接的任务，供调度层只追踪这些任务，避免广域日志淹没现场。
#[cfg(feature = "field_trace")]
pub fn field_mark_waiter(tid: usize) {
    let slot = (tid / 64) % FIELD_WAITERS.len();
    FIELD_WAITERS[slot].fetch_or(1u64 << (tid % 64), Ordering::AcqRel);
}

#[cfg(feature = "field_trace")]
pub fn field_is_waiter(tid: usize) -> bool {
    let slot = (tid / 64) % FIELD_WAITERS.len();
    FIELD_WAITERS[slot].load(Ordering::Acquire) & (1u64 << (tid % 64)) != 0
}

/// 调度探针总预算，防止异常自唤醒时日志本身把系统拖死。
#[cfg(feature = "field_trace")]
static FIELD_SCHED_BUDGET: AtomicUsize = AtomicUsize::new(4096);

#[cfg(feature = "field_trace")]
pub fn field_take_sched_budget() -> bool {
    FIELD_SCHED_BUDGET
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            (left != 0).then_some(left - 1)
        })
        .is_ok()
}

/// 安全唤醒器：原子 waker 注册/取消/唤醒，无竞态
pub struct WakerCell {
    /// 当前注册的单个 waker。
    ///
    /// 旧实现用 `AtomicPtr<Box<Waker>>`，每次 epoll 探测每个 fd 都会
    /// 分配一个 Box、替换后再释放一个 Box。Phase2 指令画像显示这些
    /// 分配/释放以及 Waker 析构已进入最热基本块。短临界区把 Waker
    /// 直接保存在槽内，既保留跨核与中断重入保护，也完全移除注册路径
    /// 的堆分配。
    waker: SpinNoIrqLock<Option<Waker>>,
    /// 标记是否有待唤醒
    pending: AtomicBool,
}

impl WakerCell {
    /// 创建空的 WakerCell
    pub const fn new() -> Self {
        Self {
            waker: SpinNoIrqLock::new(None),
            pending: AtomicBool::new(false),
        }
    }

    /// 注册 waker，替换旧的。
    ///
    /// 若槽里仍是同一任务上一轮 poll 留下的 Waker，只释放旧副本，不把
    /// 正在 poll 的任务再次入队；只有等待者确实换成了另一个任务时才唤醒
    /// 旧等待者。这样保留单槽替换语义，同时消除 epoll/eventfd/UDP 在每次
    /// register 时制造的同任务自唤醒。
    /// ★ Bug #47 修复：如果 wake() 在 register() 之前执行了（竞态），pending 标志为 true
    /// 此时 register 后立即 wake，确保不丢失唤醒
    pub fn register(&self, waker: &Waker) {
        let (old, arrived_early) = {
            let mut slot = self.waker.lock();
            let old = slot.replace(waker.clone());
            let arrived_early = if self.pending.swap(false, Ordering::AcqRel) {
                slot.take()
            } else {
                None
            };
            (old, arrived_early)
        };

        // 绝不在槽锁内调用 wake：调度器可能立即 poll 并再次注册同一个
        // cell，锁外唤醒避免重入自锁。
        if let Some(old_waker) = old {
            if !old_waker.will_wake(waker) {
                old_waker.wake();
            }
        }
        // wake 在 register 之前到达：注册完成后立即补偿唤醒。
        if let Some(registered) = arrived_early {
            registered.wake();
        }
    }

    /// 兼容旧调用点的名字；所有单槽注册现在都采用相同的去自唤醒语义。
    #[inline]
    pub fn register_latest(&self, waker: &Waker) {
        self.register(waker);
    }

    /// 现场探针只读快照：槽内是否已有等待者、是否记录了早到事件。
    ///
    /// 这不是同步原语，两个值只用于把 register/wake 的实际交错写入日志；
    /// 正确性仍完全由 `register`/`wake` 自身的锁与原子序保证。
    #[cfg(feature = "field_trace")]
    pub fn trace_snapshot(&self) -> (bool, bool) {
        (
            self.waker.lock().is_some(),
            self.pending.load(Ordering::Acquire),
        )
    }

    /// 取消注册，丢弃 waker
    pub fn cancel(&self) {
        let old = self.waker.lock().take();
        drop(old);
    }

    /// 唤醒已注册的 waker（若存在），并标记 pending
    /// ★ Bug #47 修复：先标记 pending=true，再取 waker
    /// 如果 register() 在 wake() 之后执行，register 会检测到 pending 并自动唤醒
    pub fn wake(&self) {
        let _ = self.wake_inner();
    }

    /// 与 `wake` 完全相同，同时向现场探针报告本次是否真正取到了已注册 Waker。
    #[cfg(feature = "field_trace")]
    pub fn wake_observed(&self) -> bool {
        self.wake_inner()
    }

    fn wake_inner(&self) -> bool {
        self.pending.store(true, Ordering::Release);
        let registered = self.waker.lock().take();
        let had_registered = registered.is_some();
        if registered.is_some() {
            self.pending.store(false, Ordering::Release);
        }
        // 同 register：Waker 回调必须在槽锁之外执行。
        if let Some(waker) = registered {
            waker.wake();
        }
        had_registered
    }
}

impl Drop for WakerCell {
    fn drop(&mut self) {
        self.cancel();
    }
}
