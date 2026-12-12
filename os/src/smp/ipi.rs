//! 处理器间中断(Inter-HartCpu Interrupt, IPI)处理。
//!
//! IPI 类型:
//! - `TlbShootdown`:请求目标核刷写(flush)针对某一特定地址(或全部)的 TLB 表项。
//! - `Resched`:请求目标核重新调度。
//! - `IoWake`:只唤醒正在 WFI 等设备的目标核，不污染 need_resched。
//!
//! 消息以 per-CPU 无锁原子量传递。针对不同地址的多个 TLB 击落若发生竞态，
//! 会被合并成一次全量刷写——保守但始终安全。
//!
//! ★ TLB 待处理状态编码进**单个** `AtomicUsize`（取代旧的"全量标志 + 地址槽"两个原子量）：
//!   值 0 = 无待处理；bit0 置位 = 全量刷写；bit1 置位 = 刷写高位编码的
//!   ASID 全部地址；其余非 0 值 = 待刷的单个页地址。页地址天然页对齐
//!   （低 12 位为 0），故低位可安全借作标志，与真实地址不冲突。
//!   合一的意义：接收端一次 `swap` 即取走全部 TLB 状态，消除旧版"先读全量标志、再读地址"
//!   两次独立 swap 之间被新请求插入而漏读的窗口。

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::sync::cache_aligned::CacheAligned;
use hal::board::MAX_PROCESSORS;
use hal::instruction::{Instruction, InstructionHal};

// HART_ONLINE/targets 使用 usize 位图；编译期阻止板级配置超出表示范围。
const _: () = assert!(MAX_PROCESSORS <= usize::BITS as usize);

/// `tlb` 字段里标记"全量刷写"的位（借用页对齐地址恒为 0 的最低位）。
const TLB_FLUSH_ALL: usize = 1;
/// 只刷新编码在高位的目标 ASID 全地址空间。
#[cfg(all(
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
const TLB_FLUSH_ASID: usize = 1 << 1;

/// IPI 消息种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpiKind {
    /// TLB 击落:目标核必须刷写针对给定地址的 TLB(0 表示刷写全部)。
    TlbShootdown,
    /// 重新调度请求。
    Resched,
    /// I/O 完成门铃：只让目标核退出 WFI，不请求任务切换。
    IoWake,
}

#[cfg(feature = "perfdiag")]
pub type TlbDrainOrigin = crate::diag::perf::TlbDrainOrigin;
#[cfg(not(feature = "perfdiag"))]
pub type TlbDrainOrigin = ();

pub mod tlb_drain_origin {
    use super::TlbDrainOrigin;
    #[cfg(feature = "perfdiag")]
    pub const IPI: TlbDrainOrigin = crate::diag::perf::TlbDrainOrigin::Ipi;
    #[cfg(not(feature = "perfdiag"))]
    pub const IPI: TlbDrainOrigin = ();
    #[cfg(feature = "perfdiag")]
    pub const SPIN_LOCK: TlbDrainOrigin = crate::diag::perf::TlbDrainOrigin::SpinLock;
    #[cfg(not(feature = "perfdiag"))]
    pub const SPIN_LOCK: TlbDrainOrigin = ();
    #[cfg(feature = "perfdiag")]
    pub const TLB_ACK: TlbDrainOrigin = crate::diag::perf::TlbDrainOrigin::TlbAck;
    #[cfg(not(feature = "perfdiag"))]
    pub const TLB_ACK: TlbDrainOrigin = ();
    #[cfg(feature = "perfdiag")]
    pub const PAGE_WAIT: TlbDrainOrigin = crate::diag::perf::TlbDrainOrigin::PageWait;
    #[cfg(not(feature = "perfdiag"))]
    pub const PAGE_WAIT: TlbDrainOrigin = ();
}

/// per-CPU 的待处理 IPI 状态(无锁原子量)。
struct PerCpuIpi {
    /// 待处理 TLB 击落（单字段编码）：0=无；bit0(`TLB_FLUSH_ALL`) 置位=全量；
    /// bit1=高位 ASID 的全地址刷新；其余非 0=待刷单页。冲突升级为 bit0 全量。
    tlb: AtomicUsize,
    /// 待完成的同步 TLB 屏障代数。多个请求只保留最大代数；
    /// 接收核完成该代数要求的精确或全量刷新后才更新 `tlb_ack_gen`。
    tlb_pending_gen: AtomicUsize,
    /// 本核已完成的最大同步 TLB 屏障代数。
    tlb_ack_gen: AtomicUsize,
    /// 待处理的重新调度请求。
    resched: AtomicBool,
    /// 待处理的纯 I/O 唤醒；handler 只清位，硬件 IPI 本身已经完成唤醒。
    io_wake: AtomicBool,
    /// Pending/acknowledged process memory-barrier generations.  They are
    /// separate from TLB generations: membarrier orders ordinary userspace
    /// memory even when no page-table entry changes.
    barrier_pending_gen: AtomicUsize,
    barrier_ack_gen: AtomicUsize,
    /// LoongArch IBAR is hart-local.  These generations provide the remote
    /// rendezvous required after executable bytes are modified.
    icache_pending_gen: AtomicUsize,
    icache_ack_gen: AtomicUsize,
}

impl PerCpuIpi {
    const fn new() -> Self {
        Self {
            tlb: AtomicUsize::new(0),
            tlb_pending_gen: AtomicUsize::new(0),
            tlb_ack_gen: AtomicUsize::new(0),
            resched: AtomicBool::new(false),
            io_wake: AtomicBool::new(false),
            barrier_pending_gen: AtomicUsize::new(0),
            barrier_ack_gen: AtomicUsize::new(0),
            icache_pending_gen: AtomicUsize::new(0),
            icache_ack_gen: AtomicUsize::new(0),
        }
    }
}

/// 将原子值单调推进到至少 `value`，并返回本次观察到的旧值。
/// 不用普通 store，避免并发、嵌套 IPI 或迟到请求使 pending/ACK 代数回退。
#[inline]
fn atomic_update_max(slot: &AtomicUsize, value: usize, success: Ordering) -> usize {
    let mut observed = slot.load(Ordering::Acquire);
    while observed < value {
        match slot.compare_exchange_weak(observed, value, success, Ordering::Acquire) {
            Ok(_) => return observed,
            Err(actual) => observed = actual,
        }
    }
    observed
}

/// 向目标核发布一个必须完成的全量 TLB 屏障。
///
/// 页表写入由发起方的全局 generation RMW 以 Release 发布；这里的
/// Release 再把该 happens-before 链传到目标核的 Acquire swap。
pub fn submit_tlb_sync(target_cpu: usize, generation: usize) {
    debug_assert!(target_cpu < MAX_PROCESSORS);
    debug_assert!(generation != 0);
    let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
    let ack_before = ipi.tlb_ack_gen.load(Ordering::Acquire);
    if ack_before >= generation {
        return;
    }
    // 同步协议现在允许 generation 携带一个精确页请求，因此
    // 全量请求也必须在页槽明确置 FULL，不能再只靠 generation
    // 隐式表示。仍是先刷新种类、后发布代数；两步间被取走
    // 只会使后续 generation+empty 安全退化为 full。
    let _ = ipi.tlb.fetch_or(TLB_FLUSH_ALL, Ordering::AcqRel);
    let pending_before = atomic_update_max(&ipi.tlb_pending_gen, generation, Ordering::AcqRel);
    #[cfg(feature = "diag")]
    crate::diag::record4(
        crate::diag::EvKind::TlbSyncSubmit,
        generation as u64,
        target_cpu as u64,
        pending_before as u64,
        ack_before as u64,
    );
    // mailbox 已非空时，先前把它从 0 提升的提交者会负责敲门；本次只需
    // 把最大代数向前推进。接收核一次 full flush 后 ACK 最大代数，依靠
    // 全局 generation 的 AcqRel 链同时覆盖此前所有页表写。
    if pending_before == 0 {
        Instruction::send_ipi(target_cpu);
    }
}

/// 向目标核发布一个必须 ACK 的 ASID 单页 TLB 屏障。
///
/// 发布顺序是正确性的核心：先把 `(asid, vaddr)` 放进页邮箱，
/// 再发布 generation。接收核因旧 IPI 在两步之间取走页请求时，
/// 后续只会看到 `generation + empty` 并安全退化成 full flush；
/// 反向发布则可能让 ACK 越过尚未入队的页请求。多个不同
/// 页/ASID 的并发请求会由既有单槽协议自动升级为 full flush。
#[cfg(all(
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
pub fn submit_tlb_sync_page(target_cpu: usize, generation: usize, vaddr: usize, asid: usize) {
    debug_assert!(target_cpu < MAX_PROCESSORS);
    debug_assert!(generation != 0);
    debug_assert!(vaddr != 0 && vaddr & (crate::config::PAGE_SIZE - 1) == 0);
    debug_assert!(asid != 0);
    let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
    let ack_before = ipi.tlb_ack_gen.load(Ordering::Acquire);
    if ack_before >= generation {
        return;
    }

    // 必须先页请求、后代数，见函数注释。返回值无需单独
    // 敲门：pending generation 首次从 0 发布的提交者统一负责。
    let _ = submit_tlb_shootdown(target_cpu, vaddr, asid);
    let pending_before = atomic_update_max(&ipi.tlb_pending_gen, generation, Ordering::AcqRel);
    #[cfg(feature = "diag")]
    crate::diag::record4(
        crate::diag::EvKind::TlbSyncSubmit,
        generation as u64,
        target_cpu as u64,
        pending_before as u64,
        ack_before as u64,
    );
    if pending_before == 0 {
        Instruction::send_ipi(target_cpu);
    }
}

/// 发布必须 ACK 的 ASID 全地址刷新。仅对“唯一非零
/// ASID 已知”的地址空间批量 PTE 修改开放。单槽上任何
/// 并发请求都保守升级为 global-full，不尝试在邮箱中合并多
/// ASID/多种类语义。
#[cfg(all(
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
pub fn submit_tlb_sync_asid(target_cpu: usize, generation: usize, asid: usize) {
    debug_assert!(target_cpu < MAX_PROCESSORS);
    debug_assert!(generation != 0);
    debug_assert!(asid != 0);
    let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
    let ack_before = ipi.tlb_ack_gen.load(Ordering::Acquire);
    if ack_before >= generation {
        return;
    }

    let packed = (asid << TLB_ASID_SHIFT) | TLB_FLUSH_ASID;
    // 先发布刷新种类，再发布代数。槽非空即说明存在
    // 另一个可能不同的页/ASID请求，直接升级 global-full。
    if ipi
        .tlb
        .compare_exchange(0, packed, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        ipi.tlb.fetch_or(TLB_FLUSH_ALL, Ordering::AcqRel);
    }
    let pending_before = atomic_update_max(&ipi.tlb_pending_gen, generation, Ordering::AcqRel);
    #[cfg(feature = "diag")]
    crate::diag::record4(
        crate::diag::EvKind::TlbSyncSubmit,
        generation as u64,
        target_cpu as u64,
        pending_before as u64,
        ack_before as u64,
    );
    if pending_before == 0 {
        Instruction::send_ipi(target_cpu);
    }
}

/// 读取目标核已完成的最大 TLB 屏障代数。
#[inline]
pub fn tlb_ack_generation(target_cpu: usize) -> usize {
    debug_assert!(target_cpu < MAX_PROCESSORS);
    let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
    ipi.tlb_ack_gen.load(Ordering::Acquire)
}

/// ACK 自旋的失败快路只需要判断“是否仍未完成”，不需要每一轮都建立
/// 与目标核 Release ACK 的同步边。调用方看到候选成功后必须再用
/// [`tlb_ack_generation`] 做一次 Acquire 验证，之后才可回收页表/数据帧。
#[inline(always)]
pub fn tlb_ack_generation_relaxed(target_cpu: usize) -> usize {
    debug_assert!(target_cpu < MAX_PROCESSORS);
    let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
    ipi.tlb_ack_gen.load(Ordering::Relaxed)
}

/// CAgent 专项取证：只读目标核 mailbox 的 `(request, pending_generation)`。
/// ACK 由 [`tlb_ack_generation`] 单独读取。原子快照可能跨越接收核的
/// `swap`，所以它只用于判断“尚未取件”还是“已取件未 ACK”，绝不参与协议。
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
#[inline]
pub fn tlb_diag_snapshot(target_cpu: usize) -> (usize, usize) {
    assert!(
        target_cpu < MAX_PROCESSORS,
        "cagentdiag TLB snapshot target out of range"
    );
    let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
    (
        ipi.tlb.load(Ordering::Acquire),
        ipi.tlb_pending_gen.load(Ordering::Acquire),
    )
}

/// 仅排空当前核的 TLB mailbox，不处理 Resched，不进入调度器。
///
/// SpinSmp 在持 vm_space 锁/关中断等 ACK 时也会调用它，使两个核同时
/// 发起击落时能相互确认，而不依赖硬件中断在关中断窗口中重入。
fn drain_claimed_tlb_mailbox(
    origin: TlbDrainOrigin,
    cpu: usize,
    ipi: &PerCpuIpi,
    generation: usize,
) {
    #[cfg(not(feature = "perfdiag"))]
    let _ = origin;
    let pending = ipi.tlb.swap(0, Ordering::Acquire);
    let ack_before = ipi.tlb_ack_gen.load(Ordering::Acquire);
    #[cfg(feature = "cagentdiag")]
    if generation != 0 || pending != 0 {
        hal::println!(
            "[CAGENTDIAG tlb-drain] cpu={} stage=enter gen={} pending={:#x} ack={}",
            cpu,
            generation,
            pending,
            ack_before,
        );
    }
    #[cfg(feature = "diag")]
    if generation != 0 || pending != 0 {
        crate::diag::record4(
            crate::diag::EvKind::TlbSyncDrain,
            cpu as u64,
            generation as u64,
            pending as u64,
            ack_before as u64,
        );
    }
    let needs_generation_flush = generation != 0 && generation > ack_before;
    // 同步代数带着唯一 (ASID, VA) 时，架构精确失效指令就是
    // 该代数所需的完成性证明；页槽为空（可能在两步发布
    // 之间被旧 IPI 取走）或槽冲突升级时才退化 full。
    let generation_needs_full =
        needs_generation_flush && (pending == 0 || pending & TLB_FLUSH_ALL != 0);
    #[cfg(feature = "perfdiag")]
    let mailbox_state = match (generation != 0, pending != 0) {
        (false, false) => crate::diag::perf::TlbMailboxState::Empty,
        (true, false) => crate::diag::perf::TlbMailboxState::GenerationOnly,
        (false, true) => crate::diag::perf::TlbMailboxState::PayloadOnly,
        (true, true) => crate::diag::perf::TlbMailboxState::GenerationAndPayload,
    };
    #[cfg(feature = "perfdiag")]
    let mailbox_action = if generation_needs_full || pending & TLB_FLUSH_ALL != 0 {
        crate::diag::perf::TlbMailboxAction::Full
    } else if pending != 0 && pending & TLB_FLUSH_ASID != 0 {
        crate::diag::perf::TlbMailboxAction::Asid
    } else if pending != 0 {
        crate::diag::perf::TlbMailboxAction::Page
    } else {
        crate::diag::perf::TlbMailboxAction::Noop
    };
    #[cfg(feature = "perfdiag")]
    let mut ack_advanced = false;
    if generation_needs_full || pending & TLB_FLUSH_ALL != 0 {
        // 同步回收要求保留 unpark 不变量：全刷前先回内核根并清 parked。
        // 发起方取得 ACK 后会立即归还帧，目标核不得继续持有游离用户根。
        crate::smp::tlb::unpark_to_kernel_if_needed();
        #[cfg(feature = "cagentdiag")]
        hal::println!(
            "[CAGENTDIAG tlb-drain] cpu={} stage=unparked gen={}",
            cpu,
            generation,
        );
        unsafe {
            Instruction::tlb_flush_all();
        }
        #[cfg(feature = "cagentdiag")]
        hal::println!(
            "[CAGENTDIAG tlb-drain] cpu={} stage=flushed gen={}",
            cpu,
            generation,
        );
        if generation != 0 {
            let old = atomic_update_max(&ipi.tlb_ack_gen, generation, Ordering::Release);
            #[cfg(not(feature = "perfdiag"))]
            let _ = old;
            #[cfg(feature = "perfdiag")]
            {
                ack_advanced = old < generation;
            }
            #[cfg(feature = "diag")]
            crate::diag::record4(
                crate::diag::EvKind::TlbSyncAck,
                cpu as u64,
                generation as u64,
                ack_before as u64,
                ipi.tlb_ack_gen.load(Ordering::Acquire) as u64,
            );
        }
    } else if pending != 0 {
        #[cfg(target_arch = "riscv64")]
        unsafe {
            let asid = pending >> TLB_ASID_SHIFT;
            if pending & TLB_FLUSH_ASID != 0 {
                crate::smp::tlb::sfence_vma_all_asid(asid);
            } else {
                let vaddr = pending & TLB_VADDR_MASK;
                crate::smp::tlb::sfence_vma_asid(asid, vaddr);
            }
        }
        #[cfg(target_arch = "loongarch64")]
        unsafe {
            let asid = pending >> TLB_ASID_SHIFT;
            if pending & TLB_FLUSH_ASID != 0 {
                crate::smp::tlb::la_invtlb_all_asid(asid);
            } else {
                let vaddr = pending & TLB_VADDR_MASK;
                crate::smp::tlb::la_invtlb_asid_addr(asid, vaddr);
            }
        }
        #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
        unsafe {
            Instruction::tlb_flush_addr(pending);
        }
        // 精确刷新只证明本次单页页表修改已完成，不能冒充全地址空间失效。
        if generation != 0 {
            let old = atomic_update_max(&ipi.tlb_ack_gen, generation, Ordering::Release);
            #[cfg(not(feature = "perfdiag"))]
            let _ = old;
            #[cfg(feature = "perfdiag")]
            {
                ack_advanced = old < generation;
            }
            #[cfg(feature = "diag")]
            crate::diag::record4(
                crate::diag::EvKind::TlbSyncAck,
                cpu as u64,
                generation as u64,
                ack_before as u64,
                ipi.tlb_ack_gen.load(Ordering::Acquire) as u64,
            );
        }
    }
    #[cfg(feature = "cagentdiag")]
    if generation != 0 || pending != 0 {
        hal::println!(
            "[CAGENTDIAG tlb-drain] cpu={} stage=end gen={} ack={}",
            cpu,
            generation,
            ipi.tlb_ack_gen.load(Ordering::Acquire),
        );
    }
    #[cfg(feature = "perfdiag")]
    crate::diag::perf::record_tlb_mailbox(origin, mailbox_state, mailbox_action, ack_advanced);
}

pub fn drain_tlb_mailbox(origin: TlbDrainOrigin) {
    let cpu = current_cpu_id();
    let ipi = unsafe { &PER_CPU_IPI[cpu] };
    // Acquire 取走发布的最大代数；完成对应精确或全量刷新后才用 Release 发布 ACK。
    let generation = ipi.tlb_pending_gen.swap(0, Ordering::Acquire);
    drain_claimed_tlb_mailbox(origin, cpu, ipi, generation);
}

/// 同步 shootdown 的 ACK 等待专用排空入口。
///
/// ACK 自旋必须每轮权威消费 generation，不能使用可能错过发布的 Relaxed
/// 提示位。绝大多数轮次 generation 为零，此时一次 Acquire swap 已经完成
/// 权威检查；只有观察到 payload-only（发布者正处于“先 payload、后
/// generation”的两步窗口，或遗留的非同步请求）才进入完整排空。这样保留
/// 双向 shootdown 的互助活性，同时删除空轮次中的第二次 Acquire swap、ACK
/// load 和完整动作分类。
#[inline(always)]
pub fn drain_tlb_ack_mailbox(origin: TlbDrainOrigin) {
    let cpu = current_cpu_id();
    let ipi = unsafe { &PER_CPU_IPI[cpu] };
    let generation = ipi.tlb_pending_gen.swap(0, Ordering::Acquire);
    if generation == 0 && ipi.tlb.load(Ordering::Relaxed) == 0 {
        return;
    }
    drain_claimed_tlb_mailbox(origin, cpu, ipi, generation);
}

/// 重复等待点的 mailbox 探测。
///
/// 不能按固定间隔跳过探测：LA Phase1 的同工作量插件 A/B 表明，每 32 轮
/// 才看一次会延迟两个同时 shootdown 核之间的互助 ACK，使 `tlb_sync_mask`
/// 从 10.88B 放大到 33.16B 条指令。
///
/// 但普通锁/页等待点每轮无条件进入权威 drain 同样昂贵：完整 Phase1 中
/// 约 8.75 亿次调用，至少 97.5% 是空 mailbox，却仍执行两个 Acquire swap、
/// dbar 和完整函数框架。这里先用 Relaxed load 做候选快检；只有任一槽非空
/// 才进入原有 Acquire/Release 协议。Relaxed 零值不是完成性证明：与发布
/// 并发时，本轮可以返回，但提交方随后会敲 IPI，下一轮也会再次探测；IPI
/// handler 仍无条件调用 `drain_tlb_mailbox`，不会丢掉唯一门铃。
///
/// `tlb_sync_mask` 的 ACK 等待不经过此入口，而是每轮直接权威 drain。
/// 两个同步发起方互等 ACK 时必须立即互助，不能承受候选快检引入的延迟。
#[inline(always)]
pub fn poll_tlb_mailbox(origin: TlbDrainOrigin, _polls: usize) {
    let cpu = current_cpu_id();
    debug_assert!(cpu < MAX_PROCESSORS);
    let ipi = unsafe { &PER_CPU_IPI[cpu] };
    if ipi.tlb_pending_gen.load(Ordering::Relaxed) == 0 && ipi.tlb.load(Ordering::Relaxed) == 0 {
        return;
    }
    drain_tlb_mailbox(origin);
}

/// per-CPU 的待处理 IPI 槽位。以 hart/CPU ID 为索引。
// resched/tlb/io mailbox 都是跨核写、本核清的高频字段。PerCpuIpi 的自然大小小于
// 两条 cache line，紧排会让相邻 CPU 的 mailbox 共享边界 cache line；多核 cargo 下
// 不相关的 IPI 因而互相失效缓存。每核独占 cache line 后消息协议与原子顺序完全不变。
static mut PER_CPU_IPI: [CacheAligned<PerCpuIpi>; MAX_PROCESSORS] =
    [const { CacheAligned::new(PerCpuIpi::new()) }; MAX_PROCESSORS];

static MEMORY_BARRIER_GEN: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_arch = "loongarch64")]
static ICACHE_BARRIER_GEN: AtomicUsize = AtomicUsize::new(0);

/// Execute local DBAR/IBAR on every selected online LoongArch hart and wait
/// for acknowledgement.  This is the software equivalent of RISC-V SBI's
/// remote_fence_i and is required by ptrace POKETEXT across task migration.
#[cfg(target_arch = "loongarch64")]
pub fn sync_instruction_cache(hart_mask: usize) -> bool {
    let generation = ICACHE_BARRIER_GEN
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    if generation == 0 {
        return false;
    }
    let self_cpu = current_cpu_id();
    let online = crate::smp::tlb::hart_online_mask();
    let targets = hart_mask & online;
    if targets & (1usize << self_cpu) != 0
        && !Instruction::sync_instruction_cache(1usize << self_cpu)
    {
        return false;
    }
    for cpu in 0..MAX_PROCESSORS {
        if cpu == self_cpu || targets & (1usize << cpu) == 0 {
            continue;
        }
        let ipi = unsafe { &PER_CPU_IPI[cpu] };
        if atomic_update_max(&ipi.icache_pending_gen, generation, Ordering::AcqRel) == 0 {
            Instruction::send_ipi(cpu);
        }
    }
    for cpu in 0..MAX_PROCESSORS {
        if cpu == self_cpu || targets & (1usize << cpu) == 0 {
            continue;
        }
        let ipi = unsafe { &PER_CPU_IPI[cpu] };
        while ipi.icache_ack_gen.load(Ordering::Acquire) < generation {
            core::hint::spin_loop();
        }
    }
    true
}

/// Execute an expedited memory barrier on every online CPU and wait until
/// each target acknowledges it.  The mailbox publication and ACK form the
/// inter-processor release/acquire chain required by membarrier(2).
pub fn memory_barrier_all() {
    core::sync::atomic::fence(Ordering::SeqCst);
    let generation = MEMORY_BARRIER_GEN
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    assert_ne!(generation, 0, "memory-barrier generation wrapped to zero");
    let self_cpu = current_cpu_id();
    let online = crate::smp::tlb::hart_online_mask();
    for cpu in 0..MAX_PROCESSORS {
        if cpu == self_cpu || online & (1usize << cpu) == 0 {
            continue;
        }
        let ipi = unsafe { &PER_CPU_IPI[cpu] };
        if atomic_update_max(&ipi.barrier_pending_gen, generation, Ordering::AcqRel) == 0 {
            Instruction::send_ipi(cpu);
        }
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    for cpu in 0..MAX_PROCESSORS {
        if cpu == self_cpu || online & (1usize << cpu) == 0 {
            continue;
        }
        let ipi = unsafe { &PER_CPU_IPI[cpu] };
        while ipi.barrier_ack_gen.load(Ordering::Acquire) < generation {
            core::hint::spin_loop();
        }
    }
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// 获取当前 CPU 的 IPI 槽位。
fn current_cpu_id() -> usize {
    Instruction::get_tp()
}

/// ★ [ASID 阶段2] 单字段 `tlb` 编码升级为同时携带 ASID：
///   bit0=全量；否则 bits[47:0]=页地址(页对齐, bit0=0)、bits[63:48]=ASID(16位)。
///   RV 用户 VA < 2^39，LA 用户 VA < 2^47，均低于 2^48，
///   因而可安全借 bits[63:48] 装 ASID，互不冲突。
const TLB_ASID_SHIFT: usize = 48;
const TLB_VADDR_MASK: usize = (1usize << TLB_ASID_SHIFT) - 1;

/// 向 `target_cpu` 提交一个 TLB 击落请求（写入单字段 `tlb` 编码，含 ASID）。
///
/// 返回值表示本次是否把 mailbox 从空变为非空、因而需要触发硬件门铃。
/// 接收端用 `swap(0)` 取走请求；若它恰好在提交方 CAS/fetch_or 之间清空
/// mailbox，后续 RMW 会观察到旧值 0 并重新敲门，因此合并不会丢失唤醒。
fn submit_tlb_shootdown(target_cpu: usize, vaddr: usize, asid: usize) -> bool {
    // SAFETY: target_cpu < MAX_PROCESSORS（由调用方保证）。
    let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
    if vaddr == 0 {
        // 显式全量请求：直接置全量位（保留可能已存在的地址位无妨，接收端全量优先）。
        ipi.tlb.fetch_or(TLB_FLUSH_ALL, Ordering::AcqRel) == 0
    } else {
        // vaddr 必为页对齐（bit0 恒 0），否则会与全量标志位冲突。
        debug_assert!(vaddr & TLB_FLUSH_ALL == 0);
        let packed = vaddr | (asid << TLB_ASID_SHIFT);
        // 槽为空(0)则填入该(地址,asid)；已被占用（已有项或已全量）则升级为全量刷写
        // （单槽放不下两个不同 (vaddr,asid)，保守合并为全量始终安全）。
        if ipi
            .tlb
            .compare_exchange(0, packed, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            true
        } else {
            // 若接收端在失败的 CAS 后取走旧请求，这次 fetch_or 会从 0
            // 重新建立全量请求并返回 true，确保新的门铃不会被错误合并。
            ipi.tlb.fetch_or(TLB_FLUSH_ALL, Ordering::AcqRel) == 0
        }
    }
}

/// 以给定的 kind/vaddr 向 `target_cpu` 发送一个 IPI。
///
/// 先写入待处理消息,随后触发硬件 IPI。
pub fn send_ipi(target_cpu: usize, kind: IpiKind, vaddr: usize, asid: usize) {
    debug_assert!(target_cpu < MAX_PROCESSORS);
    let should_ring = match kind {
        IpiKind::TlbShootdown => submit_tlb_shootdown(target_cpu, vaddr, asid),
        IpiKind::Resched => {
            // SAFETY: target_cpu < MAX_PROCESSORS
            let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
            // 邮箱已挂起时无需重复触发硬件门铃；handler 的 swap(false)
            // 与这里的 swap(true) 闭合竞态，不会丢失重新调度请求。
            // 发送方只发布门铃；返回的旧 bool 仅用来判断是否首个
            // 提交，不消费 handler 的任何数据，因此不需要 Acquire 半边。
            !ipi.resched.swap(true, Ordering::Release)
        }
        IpiKind::IoWake => {
            // 与 Resched 分槽：磁盘完成只需把等待核从 WFI 拉起，不能顺带打断其时间片。
            let ipi = unsafe { &PER_CPU_IPI[target_cpu] };
            !ipi.io_wake.swap(true, Ordering::Release)
        }
    };
    if should_ring {
        #[cfg(feature = "diag")]
        crate::diag::record(
            crate::diag::EvKind::IpiSend,
            target_cpu as u64,
            vaddr as u64,
        );
        Instruction::send_ipi(target_cpu);
    }
}

/// 向除 `self_cpu` 以外的所有核广播一个 IPI。
pub fn broadcast_ipi_except(self_cpu: usize, kind: IpiKind, vaddr: usize, asid: usize) {
    // ★[单核 IPI 风暴根治] 只向【在线】核广播:-smp N<MAX 时未上线的核(单核 -smp1 时 hart1/2/3)根本不
    //   存在,若照发 → 每次 TLB shootdown 都向不存在的核狂发 IPI → cpu0 陷入 IPI 风暴活锁(单核 iperf
    //   收发触发大量页操作时直接死卡)。在线 mask 由各核 boot 时 mark_hart_online 建立(进调度前)。
    let online = crate::smp::tlb::hart_online_mask();
    for cpu in 0..MAX_PROCESSORS {
        if cpu != self_cpu && (online & (1usize << cpu)) != 0 {
            send_ipi(cpu, kind, vaddr, asid);
        }
    }
}

/// IPI 中断处理函数入口点。
///
/// 当接收到 `TrapType::SoftwareInterrupt` 时,由陷入处理函数(trap handler)调用。
/// 读取并清除当前 CPU 的所有待处理 IPI 状态。
pub fn handle_ipi() {
    let cpu = current_cpu_id();
    #[cfg(feature = "cagentdiag")]
    hal::println!("[CAGENTDIAG ipi] cpu={} stage=enter", cpu);
    // [6.2] 飞行记录仪埋点：记录"本核收到 IPI"——与 IpiSend 配对即可还原跨核 IPI 因果链
    #[cfg(feature = "diag")]
    crate::diag::record(crate::diag::EvKind::IpiRecv, cpu as u64, 0);
    // SAFETY: cpu 取自 tp 寄存器,是当前 hart ID,始终为合法索引。
    let ipi = unsafe { &PER_CPU_IPI[cpu] };

    // --- TLB 击落 ---
    drain_tlb_mailbox(tlb_drain_origin::IPI);

    // --- expedited userspace memory barrier ---
    let barrier_generation = ipi.barrier_pending_gen.swap(0, Ordering::Acquire);
    if barrier_generation != 0 {
        core::sync::atomic::fence(Ordering::SeqCst);
        atomic_update_max(&ipi.barrier_ack_gen, barrier_generation, Ordering::Release);
    }

    #[cfg(target_arch = "loongarch64")]
    {
        let generation = ipi.icache_pending_gen.swap(0, Ordering::Acquire);
        if generation != 0 {
            let _ = Instruction::sync_instruction_cache(1usize << cpu);
            atomic_update_max(&ipi.icache_ack_gen, generation, Ordering::Release);
        }
    }

    // --- 重新调度 ---
    // 接收方需要获取 producer 在门铃前的发布，但清位不向
    // producer 发布 payload。Acquire 已足够；RMW modification order 仍保证
    // “先清则后续提交重敲门，先置则本次消费”。
    if ipi.resched.swap(false, Ordering::Acquire) {
        // [perfdiag·无效功] 重调度 IPI 的"空跑"率：唤醒方先把任务塞进目标核
        // 队列、再敲门，因此本核在这里看到**空队列**就意味着这一趟跨核中断
        // 白打了——任务已被别的核偷走/提前消费，或者压根没入队。
        // 用 try_lock：中断上下文里绝不允许自旋等队列锁（会与持锁被中断的
        // 本核直接死锁）；抢不到锁就放弃这次观测，宁可少记也不改变时序。
        #[cfg(feature = "perfdiag")]
        {
            let idle = crate::processor::processor::current_processor()
                .try_unwrap_with_mut_task_queue(|queue| queue.is_empty());
            if idle == Some(true) {
                crate::diag::perf::inc_counter(crate::diag::perf::Counter::ReschedIpiNoWork);
            }
        }
        // 在本核触发重新调度
        crate::processor::processor::current_processor().set_need_resched();
    }

    // --- I/O 完成门铃 ---
    // 无需设置任何调度状态；进入本 handler 的硬件 IPI 已经使目标核退出 WFI。
    let _ = ipi.io_wake.swap(false, Ordering::Acquire);
    #[cfg(feature = "cagentdiag")]
    hal::println!("[CAGENTDIAG ipi] cpu={} stage=end", cpu);
}
