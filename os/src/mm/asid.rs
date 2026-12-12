//! RISC-V 与 LoongArch 用户地址空间标识符（ASID）管理。
//!
//! RV 通过 satp.WARL 探测可用位宽，启动期间分配全局唯一且不复用的 ASID；
//! 耗尽后回退 ASID 0 并在切换时本地全刷。LA 的硬件 ASID 只有 10 bit，
//! 采用 per-CPU 分配器与软件世代回卷，并把硬件世代、页表失效代数和当前 CPU
//! 一同纳入 lazy-root 快路校验。两种实现共享“标签复用前必须完成失效”的不变量，
//! 但不能机械套用彼此的分配策略。

use crate::sync::mutex::SpinNoIrqLock;

#[cfg(target_arch = "riscv64")]
use core::sync::atomic::{AtomicU64, Ordering};

const ASID_FIELD_MASK: usize = 0xffff;
const ASID_SHIFT: usize = 44;
const ASID_GENERATION: u64 = 1;

/// 每个全局唯一 RV ASID 的共享 TLB 观察状态。低
/// `MAX_PROCESSORS` 位表示本代中已经刷过该 ASID 的 CPU，
/// 高位是页表失效代数。失效方用一次 CAS 推进代数并
/// 原子清空观察位，不存在“新代清位后旧代标记回写”的窗口。
///
/// 这仍然只占 512 KiB，但同一 mm 的所有线程与任务迁移
/// 共享每 CPU 的观察结果，不再为每个 TaskBlock 重复全刷。
#[cfg(target_arch = "riscv64")]
const RV_OBSERVED_BITS: u32 = hal::board::MAX_PROCESSORS as u32;
#[cfg(target_arch = "riscv64")]
const _: () = assert!(RV_OBSERVED_BITS != 0 && RV_OBSERVED_BITS < 64);
#[cfg(target_arch = "riscv64")]
const RV_OBSERVED_MASK: u64 = (1u64 << RV_OBSERVED_BITS) - 1;
#[cfg(target_arch = "riscv64")]
const RV_GENERATION_MASK: u64 = u64::MAX >> RV_OBSERVED_BITS;
#[cfg(target_arch = "riscv64")]
// ASID 在整个启动周期中唯一且从不复用：新分配的标签在任何 CPU
// 上都不可能存在旧翻译，因此初代可直接视为全核已观察。首次真实
// PTE 失效依然会用 CAS 推进代数并清空全部位。这避免 BuildStorm 中
// 每个新进程在每个首访 CPU 上都做一次无意义的全 ASID flush。
const RV_INITIAL_TLB_STATE: u64 = (ASID_GENERATION << RV_OBSERVED_BITS) | RV_OBSERVED_MASK;

#[cfg(target_arch = "riscv64")]
static ASID_TLB_STATE: [AtomicU64; ASID_FIELD_MASK + 1] =
    [const { AtomicU64::new(RV_INITIAL_TLB_STATE) }; ASID_FIELD_MASK + 1];

/// 一次 RV ASID 失效的精确令牌。`prior_observed` 是推进
/// `generation` 之前的观察位：精确单页刷新只能将先前
/// 已观察旧代的 CPU 推进到新代，否则会掩盖更早的漏刷。
#[cfg(target_arch = "riscv64")]
#[derive(Clone, Copy, Debug)]
pub struct RvTlbInvalidation {
    generation: u64,
    prior_observed: usize,
}

#[cfg(target_arch = "riscv64")]
impl RvTlbInvalidation {
    #[inline]
    pub const fn generation(self) -> u64 {
        self.generation
    }

    #[inline]
    pub const fn was_observed(self, cpu: usize) -> bool {
        self.prior_observed & (1usize << cpu) != 0
    }
}

#[cfg(target_arch = "riscv64")]
struct AsidState {
    next: u16,
    max: u16,
    probed: bool,
    exhausted: bool,
}

#[cfg(target_arch = "riscv64")]
static ASID_STATE: SpinNoIrqLock<AsidState> = SpinNoIrqLock::new(AsidState {
    next: 1,
    max: 0,
    probed: false,
    exhausted: false,
});

/// 按 RISC-V 特权规范探测 satp.ASIDLEN：保持 MODE/PPN 不变，把 ASID 位写成全 1，
/// 读回实际实现位后恢复原 satp。锁会关闭本地中断；恢复后全刷一次，清除探测标签
/// 期间可能形成的 TLB 项，避免该标签日后首次分配时看到旧翻译。
#[cfg(target_arch = "riscv64")]
fn probe_asid_max() -> u16 {
    let original: usize;
    let observed: usize;
    unsafe {
        core::arch::asm!("csrr {}, satp", out(reg) original, options(nostack));
        let probe = original | (ASID_FIELD_MASK << ASID_SHIFT);
        core::arch::asm!("csrw satp, {}", in(reg) probe, options(nostack));
        core::arch::asm!("csrr {}, satp", out(reg) observed, options(nostack));
        core::arch::asm!("csrw satp, {}", in(reg) original, options(nostack));
        core::arch::asm!("sfence.vma x0, x0", options(nostack));
    }
    ((observed >> ASID_SHIFT) & ASID_FIELD_MASK) as u16
}

/// 分配一个本次启动期间唯一的 ASID。硬件标签耗尽（或 ASIDLEN=0）后返回 0；
/// 调用方必须对 ASID 0 的每次地址空间切换执行本地全量 TLB 刷新。
#[cfg(target_arch = "riscv64")]
pub fn alloc_asid() -> (u16, u64) {
    let mut state = ASID_STATE.lock();
    if !state.probed {
        state.max = probe_asid_max();
        state.probed = true;
        state.exhausted = state.max == 0;
    }
    if state.exhausted {
        return (0, ASID_GENERATION);
    }

    let asid = state.next;
    if asid >= state.max {
        state.exhausted = true;
    } else {
        state.next = asid + 1;
    }
    (asid, ASID_GENERATION)
}

/// ASID 不再回卷复用，因此整个启动周期只有一个世代。
#[inline]
#[cfg(target_arch = "riscv64")]
pub const fn current_generation() -> u64 {
    ASID_GENERATION
}

// ★★[2026-07-26 楔死第二根因·ASID 退休表]
// 现场(r3,QEMU monitor 实抓): 快路径 csrw 了一张【已销毁地址空间】的根 → 取指风暴。
// 机制: task.satp_cache 存的是根 token 的【裸整数】,不持 Arc,拦不住帧释放;
//   而 ASID 本次启动永不复用 ⇒ 全量刷后 (cpu,asid) 的 observed 恒真 ⇒
//   快路径三条件(satp!=0 && asid!=0 && observed)全过,把死根写回 satp。
//   exec 只清【自己】的 satp_cache,兄弟线程的缓存整数无人清。
// 修: 地址空间销毁时把其 ASID 永久【退休】;快路径多查一位,退休即弃缓存走慢路
//   (慢路从当前 vm_space 重算,且有"根表必须映射内核高半区"断言兜底)。
// 8KB 位图,一次 Relaxed load + 位测,快路径代价可忽略。
#[cfg(all(target_arch = "riscv64", feature = "smp"))]
static ASID_RETIRED: [core::sync::atomic::AtomicU64; 1024] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 1024];

/// 地址空间销毁时调用:该 ASID 从此不得再经快路径装入 satp。
#[cfg(all(target_arch = "riscv64", feature = "smp"))]
pub fn retire_asid(asid: u16) {
    if asid != 0 {
        ASID_RETIRED[(asid >> 6) as usize].fetch_or(1u64 << (asid & 63), Ordering::Release);
    }
}

/// 快路径检查:true = 该 ASID 的地址空间已销毁,缓存的 satp 是死根,必须走慢路。
#[cfg(all(target_arch = "riscv64", feature = "smp"))]
#[inline]
pub fn asid_retired(asid: u16) -> bool {
    ASID_RETIRED[(asid >> 6) as usize].load(Ordering::Acquire) & (1u64 << (asid & 63)) != 0
}

#[cfg(target_arch = "riscv64")]
#[inline]
pub fn rv_tlb_state(cpu: usize, asid: u16) -> (u64, bool) {
    debug_assert!(cpu < hal::board::MAX_PROCESSORS);
    if asid == 0 {
        return (ASID_GENERATION, false);
    }
    // 必须与 CURRENT_ASID 的 SeqCst 发布/扫描同序：切入者
    // 要么被失效方扫到并同步击落，要么在这里看到已清位的新代。
    let state = ASID_TLB_STATE[asid as usize].load(Ordering::SeqCst);
    let generation = state >> RV_OBSERVED_BITS;
    let observed = state & (1u64 << cpu) != 0;
    (generation, observed)
}

/// 在本地全 ASID 刷新或同步击落 ACK 完成后，将指定
/// CPU 标记为已观察 `generation`。若期间又有新失效，
/// generation 不同即拒绝回写，调用方不得把 false 当成成功。
#[cfg(target_arch = "riscv64")]
pub fn mark_tlb_observed(asid: u16, cpu: usize, generation: u64) -> bool {
    debug_assert!(asid != 0);
    debug_assert!(cpu < hal::board::MAX_PROCESSORS);
    let slot = &ASID_TLB_STATE[asid as usize];
    let bit = 1u64 << cpu;
    let mut observed = slot.load(Ordering::Acquire);
    loop {
        if observed >> RV_OBSERVED_BITS != generation {
            return false;
        }
        if observed & bit != 0 {
            return true;
        }
        match slot.compare_exchange_weak(
            observed,
            observed | bit,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => observed = actual,
        }
    }
}

/// 在 PTE 写入之后发布一次目标 ASID 的失效代数。SeqCst 与
/// `CURRENT_ASID` 的 SeqCst 发布/扫描形成全序：切入者要么被本次同步
/// 击落看见，要么必然读到新代数并在进入用户态前自行 flush。
#[cfg(target_arch = "riscv64")]
pub fn invalidate_tlb(asid: u16) -> RvTlbInvalidation {
    debug_assert!(asid != 0);
    let slot = &ASID_TLB_STATE[asid as usize];
    let mut old = slot.load(Ordering::SeqCst);
    loop {
        let current = old >> RV_OBSERVED_BITS;
        let next = current
            .checked_add(1)
            .expect("RV ASID TLB generation wrapped");
        assert!(next <= RV_GENERATION_MASK, "RV ASID TLB generation wrapped");
        // 推进代数与清空 CPU mask 必须是同一次 CAS。分开写会让
        // 旧代的迟到 mark 在新代清位后重新置位，产生假快路。
        let new = next << RV_OBSERVED_BITS;
        match slot.compare_exchange_weak(old, new, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                return RvTlbInvalidation {
                    generation: next,
                    prior_observed: (old & RV_OBSERVED_MASK) as usize,
                };
            }
            Err(actual) => old = actual,
        }
    }
}

// ── LoongArch per-CPU versioned ASID ──
// LA 只有 10 位硬件 ASID。全局“永不复用”在 1023 个 exec/fork 后就会
// 永久退化到 ASID0，对 BuildStorm 不可接受。每核独立分配与回卷则不需要
// 跨核停机：回卷发生在本核已切回 KVM/ASID0 的关中断切换点，先本地
// full flush，再在新软件世代中复用数字标签。其他核的 TLB/ASID 命名空间
// 相互独立。
#[cfg(target_arch = "loongarch64")]
const LA_ASID_HW_BITS: u32 = 10;
#[cfg(target_arch = "loongarch64")]
const LA_ASID_HW_MASK: u64 = (1u64 << LA_ASID_HW_BITS) - 1;

#[cfg(target_arch = "loongarch64")]
struct LaAsidState {
    next: u16,
    max: u16,
    generation: u64,
    probed: bool,
}

#[cfg(target_arch = "loongarch64")]
impl LaAsidState {
    const fn new() -> Self {
        Self {
            next: 1,
            max: 0,
            generation: 1,
            probed: false,
        }
    }
}

#[cfg(target_arch = "loongarch64")]
static LA_ASID_STATES: [SpinNoIrqLock<LaAsidState>; hal::board::MAX_PROCESSORS] =
    [const { SpinNoIrqLock::new(LaAsidState::new()) }; hal::board::MAX_PROCESSORS];

#[cfg(target_arch = "loongarch64")]
static LA_ASID_GENERATIONS: [core::sync::atomic::AtomicU64; hal::board::MAX_PROCESSORS] =
    [const { core::sync::atomic::AtomicU64::new(1) }; hal::board::MAX_PROCESSORS];

#[cfg(target_arch = "loongarch64")]
const LA_ASID_SLOTS: usize = 1usize << LA_ASID_HW_BITS;

/// 每核、每硬件 ASID 的页表失效代数。一次新分配和每次 PTE
/// 失效都会推进槽位；任务的无锁切换缓存据此在非活动核惰性补刷。
#[cfg(target_arch = "loongarch64")]
static LA_ASID_TLB_GENERATIONS: [core::sync::atomic::AtomicU64;
    hal::board::MAX_PROCESSORS * LA_ASID_SLOTS] =
    [const { core::sync::atomic::AtomicU64::new(1) }; hal::board::MAX_PROCESSORS * LA_ASID_SLOTS];

#[cfg(target_arch = "loongarch64")]
const LA_CACHE_GENERATION_MASK: u64 = (1u64 << 56) - 1;

#[cfg(target_arch = "loongarch64")]
#[inline]
fn la_tlb_slot(cpu: usize, asid: usize) -> &'static core::sync::atomic::AtomicU64 {
    &LA_ASID_TLB_GENERATIONS[cpu * LA_ASID_SLOTS + asid]
}

/// 在 PTE 写入之后推进指定 CPU/ASID 的惰性失效代数。
#[cfg(target_arch = "loongarch64")]
pub fn invalidate_la_tlb(cpu: usize, asid: usize) -> u64 {
    use core::sync::atomic::Ordering;
    let next = la_tlb_slot(cpu, asid)
        .fetch_add(1, Ordering::SeqCst)
        .checked_add(1)
        .expect("LA ASID TLB generation wrapped");
    assert!(
        next <= LA_CACHE_GENERATION_MASK,
        "LA ASID TLB cache generation wrapped"
    );
    next
}

/// 为指定 mm 在当前 CPU 取得一个有效上下文。`old_context` 来自该 mm
/// 的 per-CPU 槽，格式为 generation<<10 | hw_asid。
#[cfg(target_arch = "loongarch64")]
pub fn la_context_for_cpu(cpu: usize, old_context: u64) -> u64 {
    use core::sync::atomic::Ordering;
    use hal::instruction::{Instruction, InstructionHal};

    let mut state = LA_ASID_STATES[cpu].lock();
    if !state.probed {
        let width = hal::instruction::hardware_asid_width().min(LA_ASID_HW_BITS as usize);
        state.max = if width == 0 {
            0
        } else {
            ((1u16 << width) - 1) as u16
        };
        state.probed = true;
    }
    if state.max == 0 {
        return state.generation << LA_ASID_HW_BITS;
    }

    let old_asid = (old_context & LA_ASID_HW_MASK) as u16;
    let old_generation = old_context >> LA_ASID_HW_BITS;
    if old_asid != 0 && old_generation == state.generation {
        return old_context;
    }

    if state.next > state.max {
        // 当前 CPU 此刻处于 KVM/ASID0 切换段；清除本核所有旧世代
        // 翻译后才允许数字 ASID 复用。不影响任何其他 CPU。
        unsafe {
            Instruction::tlb_flush_all();
        }
        state.generation = state
            .generation
            .checked_add(1)
            .expect("LA ASID generation wrapped");
        state.next = 1;
        LA_ASID_GENERATIONS[cpu].store(state.generation, Ordering::Release);
    }

    let asid = state.next;
    state.next += 1;
    // 即使数字 ASID 来自回卷后的复用，任务缓存也必须观察到一个
    // 新代数并在首次切入前走慢路。本核回卷 full 保证旧翻译已清。
    invalidate_la_tlb(cpu, asid as usize);
    (state.generation << LA_ASID_HW_BITS) | asid as u64
}

/// 任务切换快路的无锁有效标记：同时编码 CPU 与本核 ASID 世代。
#[cfg(target_arch = "loongarch64")]
#[inline]
pub fn la_cache_generation(cpu: usize, asid: usize) -> u64 {
    use core::sync::atomic::Ordering;
    ((cpu as u64 + 1) << 56)
        | (la_tlb_slot(cpu, asid).load(Ordering::SeqCst) & LA_CACHE_GENERATION_MASK)
}

/// Task 快路还必须绑定本核软件 ASID 世代。回卷后同一 mm 的另一个
/// 线程可能先把共享 context 换成新 ASID；只比较旧 slot cookie 会让
/// 尚未复用的旧数字标签被错误重新装回。
#[cfg(target_arch = "loongarch64")]
#[inline]
pub fn la_software_generation(cpu: usize) -> u64 {
    use core::sync::atomic::Ordering;
    ((cpu as u64 + 1) << 56) | LA_ASID_GENERATIONS[cpu].load(Ordering::Acquire)
}

#[cfg(target_arch = "loongarch64")]
#[inline]
pub const fn la_context_asid(context: u64) -> usize {
    (context & LA_ASID_HW_MASK) as usize
}

/// 若 `context` 仍属于该 CPU 当前的软件世代，返回其硬件 ASID。
/// `Some(0)` 表示硬件没有 ASID、调用方必须全刷；`None` 表示该 mm
/// 从未在本核运行或旧世代已在回卷时全刷，因而无需再发 IPI。
#[cfg(target_arch = "loongarch64")]
#[inline]
pub fn la_context_asid_if_current(cpu: usize, context: u64) -> Option<usize> {
    use core::sync::atomic::Ordering;
    let generation = context >> LA_ASID_HW_BITS;
    if generation == 0 || generation != LA_ASID_GENERATIONS[cpu].load(Ordering::Acquire) {
        None
    } else {
        Some(la_context_asid(context))
    }
}
