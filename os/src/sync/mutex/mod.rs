/// spin_mutex
pub mod spin_mutex;
pub mod spin_rw_mutex;

use hal::instruction::{Instruction, InstructionHal};
use hal::util::sie_guard::SieGuard;

use self::spin_mutex::SpinMutex;
use self::spin_rw_mutex::RwSpinLock;

// ── 互斥型自旋锁的对外别名 ──────────────────────────────────
/// 普通自旋锁
pub type SpinLock<T> = SpinMutex<T, Spin>;
/// 关中断自旋锁（持锁期间屏蔽中断）
pub type SpinNoIrqLock<T> = SpinMutex<T, SpinNoIrq>;

/// ★ SpinSmpLock: SMP 优化的自旋锁。SMP：自旋期间可临时开中断做有用功；单核：完全等于 SpinNoIrqLock，零行为变化。
#[cfg(feature = "smp")]
pub type SpinSmpLock<T> = SpinMutex<T, SpinSmp>;
#[cfg(not(feature = "smp"))]
pub type SpinSmpLock<T> = SpinMutex<T, SpinNoIrq>;

// ── 读写型自旋锁的对外别名 ──────────────────────────────────
/// 普通读写自旋锁
pub type SpinRwLock<T> = RwSpinLock<T, Spin>;
/// 关中断读写自旋锁
pub type SpinNoIrqRwLock<T> = RwSpinLock<T, SpinNoIrq>;

/// ★ SpinSmpRwLock: SMP 优化的读写自旋锁。单核：完全等于 SpinNoIrqRwLock，零行为变化。
#[cfg(feature = "smp")]
pub type SpinSmpRwLock<T> = RwSpinLock<T, SpinSmp>;
#[cfg(not(feature = "smp"))]
pub type SpinSmpRwLock<T> = RwSpinLock<T, SpinNoIrq>;

/// 自旋锁 / 睡眠锁等互斥原语共用的底层支撑钩子。
///
/// 不同锁语义（是否关中断、SMP 是否让中断等）通过实现该 trait 注入，
/// 锁主体（`SpinMutex` / `RwSpinLock`）则保持与具体语义无关。
pub trait MutexSupport {
    /// 加锁期间需要随身携带的守卫数据（如关中断状态快照）。
    type GuardData;
    /// 进入 `lock()` / `try_lock()` 之前调用，产出守卫数据。
    fn before_lock() -> Self::GuardData;
    /// `MutexGuard` 析构（释放锁）时调用。
    fn after_unlock(_: &mut Self::GuardData);
    /// 复制守卫数据（锁升级等场景需要）。
    fn clone(_: &Self::GuardData) -> Self::GuardData;

    // ═══ ★ Phase A: 自旋优化方法（带默认实现，单核/普通锁零开销不受影响） ═══
    /// 自旋等待期间是否可以临时开中断做有用功。仅 SpinSmp 覆盖为 true。
    #[inline(always)]
    fn supports_spin_optimization() -> bool {
        false
    }

    /// 在自旋窗口中执行有用功（临时开中断 + cpu_relax）。仅 SpinSmp 覆盖。
    #[inline(always)]
    fn spin_yield(_: &mut Self::GuardData) {}
}

/// 最朴素的自旋语义：不碰中断状态，守卫数据为空。
pub struct Spin;

impl MutexSupport for Spin {
    // 无需保存任何状态。
    type GuardData = ();
    #[inline(always)]
    fn before_lock() -> Self::GuardData {}
    #[inline(always)]
    fn after_unlock(_: &mut Self::GuardData) {}
    #[inline(always)]
    fn clone(_: &Self::GuardData) -> Self::GuardData {}
}

/// 关中断自旋语义：加锁时关中断、解锁时按快照恢复，避免持锁中断重入。
pub struct SpinNoIrq;

impl MutexSupport for SpinNoIrq {
    // SieGuard 在构造时关中断并记录原状态，析构时恢复。
    type GuardData = SieGuard;

    #[inline(always)]
    fn before_lock() -> Self::GuardData {
        SieGuard::new()
    }

    // ★ 不插入 dbar 0：与 net—ryos（LA 全部测试通过）保持一致。
    //   实测表明 dbar 0 反而恶化了 LA QEMU TCG 下的时序——每次锁释放增加
    //   数百周期延迟，改变 TCG 翻译块边界行为，使 timer 中断注入窗口更不可预测。
    //   真正的卡死根因是 TCP_BUF_SIZE=64KB 导致的协作调度饥饿，非内存可见性。
    #[inline(always)]
    fn after_unlock(_: &mut Self::GuardData) {}

    #[inline(always)]
    fn clone(a: &Self::GuardData) -> Self::GuardData {
        // SieGuard 不可 Clone，这里按位复制其状态快照（仅含布尔标志，复制安全）。
        unsafe { core::mem::transmute_copy(a) }
    }
}

// ═══════════════════════════════════════════════════════════════════
// ★ Phase A: SpinSmp — SMP 优化的自旋锁 Support（仅 smp feature 下存在）
// ═══════════════════════════════════════════════════════════════════
// 自旋期间可临时开中断，允许中断响应（防活锁检测饥饿）。仅用于保证不会在中断
// 上下文中获取的锁。单核下 SpinSmp 不存在，SpinSmpLock<T> = SpinNoIrqLock<T>。
#[cfg(feature = "smp")]
pub struct SpinSmp;

/// SpinSmp 在一次加锁尝试中携带的中断快照与 TLB mailbox 探测轮次。
/// 轮次只在真正进入慢自旋的 `spin_yield` 中递增，不给无争用拿锁快路
/// 增加任何原子操作。
#[cfg(feature = "smp")]
pub struct SpinSmpGuard {
    irq: SieGuard,
    tlb_polls: usize,
}

#[cfg(feature = "smp")]
impl MutexSupport for SpinSmp {
    type GuardData = SpinSmpGuard;

    #[inline(always)]
    fn before_lock() -> Self::GuardData {
        SpinSmpGuard {
            irq: SieGuard::new(),
            tlb_polls: 0,
        }
    }

    #[inline(always)]
    fn after_unlock(_: &mut Self::GuardData) {}

    #[inline(always)]
    fn clone(a: &Self::GuardData) -> Self::GuardData {
        SpinSmpGuard {
            irq: unsafe { core::mem::transmute_copy(&a.irq) },
            tlb_polls: a.tlb_polls,
        }
    }

    #[inline(always)]
    fn supports_spin_optimization() -> bool {
        true
    }

    #[inline(always)]
    fn spin_yield(guard: &mut Self::GuardData) {
        // ★ 解耦 spin_yield 与 work-stealing：仅"临时开中断 + cpu_relax"，绝不偷取任务
        //   （偷任务会把自旋竞争放大为 livelock）。work-stealing 保留在 idle 路径。
        //
        // ★ 嵌套安全闸门：只有当本锁是在"中断本就开着"时获取的，才可在自旋窗口临时开中断。
        //   若获取时中断已关（嵌套在外层 SpinNoIrq 临界区内，或本身处于中断上下文），贸然开
        //   中断会击穿外层的关中断不变量 → 可能重入外层锁而死锁。这种情况下退化为纯 cpu_relax。
        //   有了这道闸门，SpinSmpLock 即成为 SpinNoIrqLock 的"严格安全替身"：在常见的中断开
        //   启路径享受自旋让中断的收益，在嵌套/中断上下文则永不打开本应关闭的中断。
        if guard.irq.was_enabled() {
            // 1. 临时开中断 — 让 timer tick / IPI 得以响应（防止活锁检测饥饿）
            unsafe {
                guard.irq.temporarily_enable();
            }
            // 2. cpu_relax — 硬件省电提示，减少总线争用
            core::hint::spin_loop();
            // 3. 重新禁中断 — 为 CAS 重试做准备
            unsafe {
                guard.irq.redisable();
            }
        } else {
            // 获取时中断已关：保持关闭，仅做硬件省电提示。
            core::hint::spin_loop();
        }
        // 不管硬件中断能否打开，都主动排空【仅 TLB】mailbox。
        // vm_space 锁会关中断；若 A/B 核同时持各自锁等对方击落 ACK，
        // 只靠 IPI handler 就会形成环。这里不处理 Resched、不调度任务，
        // 因此不破坏外层锁/关中断不变式。
        crate::smp::ipi::poll_tlb_mailbox(
            crate::smp::ipi::tlb_drain_origin::SPIN_LOCK,
            guard.tlb_polls,
        );
        guard.tlb_polls = guard.tlb_polls.wrapping_add(1);
    }
}
