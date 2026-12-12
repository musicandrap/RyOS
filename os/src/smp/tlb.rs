//! TLB 击落(TLB Shootdown)：跨核 TLB 一致性维护。
//!
//! 基本原理：
//! 1. 修改页表项(PTE)。
//! 2. 本地 hart 立即刷写(flush)其 TLB。
//! 3. 向所有其他 hart 广播 IPI。
//! 4. 其他 hart 在收到 IPI 时刷写各自的 TLB。
//!
//! 在修改一个既有 PTE 之后(解除映射、变更权限)，应使用 `tlb_shootdown_addr`。
//! 对于新建映射(其他核上不可能存在过期的 TLB 表项)，应使用 `local_flush_current_tlb_addr`。

use hal::instruction::{Instruction, InstructionHal};
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
use hal::timer::{Timer, TimerHal};

#[cfg(feature = "smp")]
use crate::processor::processor::current_processor;
#[cfg(feature = "smp")]
use crate::smp::ipi::{broadcast_ipi_except, IpiKind};
#[cfg(feature = "smp")]
use crate::sync::mutex::SpinSmpLock;
#[cfg(feature = "smp")]
use core::sync::atomic::{AtomicUsize, Ordering};

/// TLB 击落成因标签。
///
/// perfdiag 关闭时它是 `()`（零尺寸）——参数、结构体字段与整条传递链在正式版
/// 被编译器完全消除，真正零开销；开启时它就是 [`crate::diag::perf::TlbCause`]。
/// 调用方两套编译共用同一份代码，只需写 [`cause`] 里的常量。
#[cfg(feature = "perfdiag")]
pub type ShootCause = crate::diag::perf::TlbCause;
/// `cagentdiag` 只需要辨认 EXIT 生命周期，不编译完整 perfdiag。
#[cfg(all(not(feature = "perfdiag"), feature = "cagentdiag"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ShootCause {
    Brk,
    Munmap,
    Mprotect,
    Cow,
    FaultAround,
    Exec,
    Exit,
    Other,
}
/// 见 perfdiag 版本的说明。
#[cfg(not(any(feature = "perfdiag", feature = "cagentdiag")))]
pub type ShootCause = ();

/// TLB 击落成因常量。
///
/// **现状**：`smp/` 内部无法判别一次击落到底源自 brk/munmap/mprotect/COW/
/// fault-around/exec——这些语境只有 mm 层（`mm/vm/uvm.rs` 及其调用者）知道。
/// 因此本轮所有内部入口一律传 [`OTHER`]，并为每个公共入口预留了 `_cause`
/// 变体：mm 层日后把 `tlb_shootdown_*_cause(..., cause::MUNMAP)` 接上，
/// 直方图即自动按真实成因分列，`smp/` 侧无需再改。
pub mod cause {
    use super::ShootCause;

    macro_rules! define_causes {
        ($($name:ident => $variant:ident),* $(,)?) => {
            $(
                #[cfg(feature = "perfdiag")]
                pub const $name: ShootCause = crate::diag::perf::TlbCause::$variant;
                #[cfg(all(not(feature = "perfdiag"), feature = "cagentdiag"))]
                pub const $name: ShootCause = ShootCause::$variant;
                #[cfg(not(any(feature = "perfdiag", feature = "cagentdiag")))]
                pub const $name: ShootCause = ();
            )*
        };
    }

    define_causes! {
        BRK => Brk,
        MUNMAP => Munmap,
        MPROTECT => Mprotect,
        COW => Cow,
        FAULT_AROUND => FaultAround,
        EXEC => Exec,
        EXIT => Exit,
        OTHER => Other,
    }
}

/// 自旋点普查站点 id。**号码不在这里分配**——唯一的分配表是
/// `crate::diag::perf::spin_site`，此处只做别名。
#[cfg(all(feature = "smp", feature = "perfdiag"))]
const SPIN_SITE_TLB_ACK: usize = crate::diag::perf::spin_site::TLB_ACK;
/// 见 [`SPIN_SITE_TLB_ACK`]。
#[cfg(all(feature = "smp", feature = "perfdiag"))]
const SPIN_SITE_TLB_SUBMIT_LOCK: usize = crate::diag::perf::spin_site::TLB_SUBMIT_LOCK;

/// 权限撤销/映射替换的全局完成序列。它与帧回收 CORE_EPOCH
/// 完全独立：前者证明这次页表修改已在所有在线核 flush，后者只证明
/// 物理帧延迟回收的宽限期。
#[cfg(feature = "smp")]
static TLB_SYNC_GENERATION: AtomicUsize = AtomicUsize::new(0);

/// LA CAgent 生命周期取证只跟踪前 32 次 EXIT 击落，覆盖启动命令与
/// 10 个并发测试子进程，同时严格限制 UART 扰动。
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_EXIT_TLB_SEQ: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_SUBMIT_OWNER: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_PHASE: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_CAUSE: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_KIND: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_ASID: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_VADDR: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_TARGETS: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_WAIT_CPU: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(usize::MAX) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_TLB_GENERATION: [AtomicUsize; hal::board::MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; hal::board::MAX_PROCESSORS];
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_LA_ROOT_PARK: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_LA_ROOT_REUSE: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_LA_ROOT_WRITE: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_LA_ROOT_UNPARK: AtomicUsize = AtomicUsize::new(0);

/// 180 秒看门狗的只读 TLB 首现场。phase:
/// 0=idle, 1=local flush, 2=waiting submit lock, 3=publishing mailbox,
/// 4=waiting ACK。正常击落不打印逐阶段行，避免同步 UART 改变竞态。
#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
pub fn cagentdiag_dump_state() {
    hal::println!(
        "[CAGENTDIAG tlb-state] submit_owner={} la_root_park/reuse/write/unpark={}/{}/{}/{}",
        CAGENTDIAG_TLB_SUBMIT_OWNER.load(Ordering::Acquire),
        CAGENTDIAG_LA_ROOT_PARK.load(Ordering::Relaxed),
        CAGENTDIAG_LA_ROOT_REUSE.load(Ordering::Relaxed),
        CAGENTDIAG_LA_ROOT_WRITE.load(Ordering::Relaxed),
        CAGENTDIAG_LA_ROOT_UNPARK.load(Ordering::Relaxed),
    );
    for cpu in 0..crate::mm::nr_cpus().min(hal::board::MAX_PROCESSORS) {
        let phase = CAGENTDIAG_TLB_PHASE[cpu].load(Ordering::Acquire);
        if phase == 0 {
            continue;
        }
        hal::println!(
            "[CAGENTDIAG tlb-state] cpu={} phase={} cause={} kind={} asid={} vaddr={:#x} \
             targets={:#x} wait_cpu={} gen={}",
            cpu,
            phase,
            CAGENTDIAG_TLB_CAUSE[cpu].load(Ordering::Relaxed),
            CAGENTDIAG_TLB_KIND[cpu].load(Ordering::Relaxed),
            CAGENTDIAG_TLB_ASID[cpu].load(Ordering::Relaxed),
            CAGENTDIAG_TLB_VADDR[cpu].load(Ordering::Relaxed),
            CAGENTDIAG_TLB_TARGETS[cpu].load(Ordering::Relaxed),
            CAGENTDIAG_TLB_WAIT_CPU[cpu].load(Ordering::Relaxed),
            CAGENTDIAG_TLB_GENERATION[cpu].load(Ordering::Relaxed),
        );
    }
}

/// 精确刷新引入后，“更大 ACK 自动覆盖较小代数”只在较小
/// 请求已先进入每个目标核邮箱时才成立。若 g 分配代数后被
/// 另一核 h 超车，h 只刷一页却 ACK h>g，迟到的 g 不能误以为
/// 自己已被覆盖。这把锁只串行“分配代数 + 发布到全部目标邮箱”
/// 的极短窗口，绝不覆盖本地 flush 或 ACK 等待。因而代数顺序就是
/// 邮箱发布顺序：重叠请求要么按序处理，要么在单槽中升级 full。
#[cfg(feature = "smp")]
static TLB_SUBMIT_LOCK: SpinSmpLock<()> = SpinSmpLock::new(());

// ★ [ASID 阶段2] per-cpu「当前核激活的用户地址空间 ASID」。enable() 切入用户页表时写入；
//   TLB 击落(总是针对当前核当前任务的 vmspace)据此自取 asid 做精确 sfence，无需把 asid 穿过
//   VmRegion 的每个方法。远端经 IPI 收到该 asid，sfence(asid,vaddr) 不受其自身当前 asid 影响。
#[cfg(all(
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
static CURRENT_ASID: [crate::sync::cache_aligned::CacheAligned<core::sync::atomic::AtomicUsize>;
    hal::board::MAX_PROCESSORS] = [const {
    crate::sync::cache_aligned::CacheAligned::new(core::sync::atomic::AtomicUsize::new(0))
}; hal::board::MAX_PROCESSORS];

/// enable() 切入用户页表时记录本核当前 ASID（供击落取用）。
#[cfg(all(
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
pub fn set_current_asid(asid: usize) {
    let cpu = Instruction::get_tp();
    // RV 的活动-ASID 击落协议依赖此发布与失效代数构成全序。
    #[cfg(target_arch = "riscv64")]
    CURRENT_ASID[cpu].store(asid, core::sync::atomic::Ordering::SeqCst);
    // LA 同样用“先发布当前 ASID、后读取失效代数”的握手，把同步 IPI
    // 收窄到正在运行目标 mm 的 CPU；非活动核在下次切入时惰性补刷。
    #[cfg(target_arch = "loongarch64")]
    CURRENT_ASID[cpu].store(asid, core::sync::atomic::Ordering::SeqCst);
}

// ★ [S1+S2 lazy-TLB] per-cpu「本核硬件仍惰性驻留着某用户低半根」。
// switch_out 不回内核根时置 true；switch_in / WFI / 同步 full shootdown
// 在真正切根后清除。地址空间帧只有在全在线核 full ACK 后才回收，因此
// 「允许释放页表帧 ⟹ 所有 parked 核已 unpark」是必须保持的生命周期不变量。
#[cfg(all(
    feature = "lazytlb",
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
static HART_SATP_PARKED: [crate::sync::cache_aligned::CacheAligned<
    core::sync::atomic::AtomicBool,
>; hal::board::MAX_PROCESSORS] = [const {
    crate::sync::cache_aligned::CacheAligned::new(core::sync::atomic::AtomicBool::new(false))
}; hal::board::MAX_PROCESSORS];

/// LA 当前硬件 `(PGDL, ASID)` 的软件镜像。低 48 位是 PGDL，
/// [57:48] 是 ASID；0 表示已经切回 KVM/ASID0。它只由本核在
/// 关中断的上下文切换或 unpark 临界区中写，原子只用于与诊断/
/// 生命周期屏障建立明确发布顺序。
#[cfg(all(feature = "lazytlb", target_arch = "loongarch64", feature = "smp"))]
static HART_LA_ACTIVE_CONTEXT: [crate::sync::cache_aligned::CacheAligned<
    core::sync::atomic::AtomicUsize,
>; hal::board::MAX_PROCESSORS] = [const {
    crate::sync::cache_aligned::CacheAligned::new(core::sync::atomic::AtomicUsize::new(0))
}; hal::board::MAX_PROCESSORS];

/// [S1] switch_out 保留用户 satp、不回内核根时标记本核 parked。
#[cfg(all(
    feature = "lazytlb",
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
#[inline]
pub fn park_user_satp() {
    let cpu = Instruction::get_tp();
    #[cfg(target_arch = "loongarch64")]
    debug_assert_ne!(
        HART_LA_ACTIVE_CONTEXT[cpu].load(core::sync::atomic::Ordering::Acquire),
        0,
        "LA lazy root parked without an active user context",
    );
    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    CAGENTDIAG_LA_ROOT_PARK.fetch_add(1, Ordering::Relaxed);
    HART_SATP_PARKED[cpu].store(true, core::sync::atomic::Ordering::Release);
}

/// 已明确切回内核根后清除 parked。LA 同时清掉硬件上下文的软件镜像。
#[cfg(all(
    feature = "lazytlb",
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
#[inline]
pub fn clear_park() {
    let cpu = Instruction::get_tp();
    #[cfg(target_arch = "loongarch64")]
    HART_LA_ACTIVE_CONTEXT[cpu].store(0, core::sync::atomic::Ordering::Release);
    HART_SATP_PARKED[cpu].store(false, core::sync::atomic::Ordering::Release);
}

/// LA 写入新的用户 PGDL/ASID 后发布其软件镜像，并把 parked 转为 running。
#[cfg(all(feature = "lazytlb", target_arch = "loongarch64", feature = "smp"))]
#[inline]
pub fn publish_la_active_context(packed: usize) {
    debug_assert_ne!(packed, 0);
    let cpu = Instruction::get_tp();
    #[cfg(feature = "cagentdiag")]
    CAGENTDIAG_LA_ROOT_WRITE.fetch_add(1, Ordering::Relaxed);
    HART_LA_ACTIVE_CONTEXT[cpu].store(packed, core::sync::atomic::Ordering::Release);
    HART_SATP_PARKED[cpu].store(false, core::sync::atomic::Ordering::Release);
}

/// LA 快路只在“硬件仍 parked 着完全相同的 `(PGDL, ASID)`”时省略 CSR。
/// 调用点处于关中断切换段，CAS 仍用于把状态转移写成单一不可分割事件。
#[cfg(all(feature = "lazytlb", target_arch = "loongarch64", feature = "smp"))]
#[inline]
pub fn try_reuse_la_parked_context(packed: usize) -> bool {
    if packed == 0 {
        return false;
    }
    let cpu = Instruction::get_tp();
    if HART_LA_ACTIVE_CONTEXT[cpu].load(core::sync::atomic::Ordering::Acquire) != packed {
        return false;
    }
    let reused = HART_SATP_PARKED[cpu]
        .compare_exchange(
            true,
            false,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
        )
        .is_ok();
    #[cfg(feature = "cagentdiag")]
    if reused {
        CAGENTDIAG_LA_ROOT_REUSE.fetch_add(1, Ordering::Relaxed);
    }
    reused
}

/// [安全网] 若本核仍 parked，在同步 full shootdown / 进 WFI 前先切回内核根。
/// swap(false) 保证「谁把 true 换成 false，谁负责这次回内核」的单次性。
#[cfg(all(
    feature = "lazytlb",
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
))]
#[inline]
pub fn unpark_to_kernel_if_needed() {
    let cpu = Instruction::get_tp();
    // swap(false)→切回内核根必须对 IPI 原子。否则 IPI 落在两者之间时，重入路径看到
    // parked=false 会跳过 CSR 切换，却仍可能为同步 full shootdown 回 ACK；发起方随后释放
    // 旧页表根，本核硬件仍指向它，形成 UAF。SieGuard 让“撤销 parked 标记并切根”不可分割。
    //   ★勿删★:内核 trap 的 IPI 路径中断本就关(no-op),但【用户 trap 的 IPI 路径】在
    //   trap/mod.rs 里已 enable_interrupt,handle_ipi→advance_core_epoch_on_flush→本函数是在
    //   中断【开】下跑的,SieGuard 在那条路上实打实关中断挡 IPI——不是冗余。删掉它 UAF 经用户 trap 复活。
    let _sie = hal::util::sie_guard::SieGuard::new();
    if HART_SATP_PARKED[cpu].swap(false, core::sync::atomic::Ordering::AcqRel) {
        #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
        CAGENTDIAG_LA_ROOT_UNPARK.fetch_add(1, Ordering::Relaxed);
        let ks = crate::mm::KERNEL_SATP.load(core::sync::atomic::Ordering::Acquire);
        assert_ne!(ks, 0, "lazy root unpark before KERNEL_SATP initialization");
        set_current_asid(0);
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!("csrw satp, {}", in(reg) ks, options(nostack));
        }
        #[cfg(target_arch = "loongarch64")]
        {
            hal::instruction::set_page_table_root_and_asid(ks, 0);
            HART_LA_ACTIVE_CONTEXT[cpu].store(0, core::sync::atomic::Ordering::Release);
        }
    }
}

// lazytlb 关闭（或非 RV/LA SMP）时 helper 为 no-op，使 feature-off
// 保持原行为并让跨架构调用点无需散落 cfg。
#[cfg(not(all(
    feature = "lazytlb",
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
)))]
#[inline(always)]
pub fn park_user_satp() {}
#[cfg(not(all(
    feature = "lazytlb",
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
)))]
#[inline(always)]
pub fn clear_park() {}
#[cfg(not(all(
    feature = "lazytlb",
    feature = "smp",
    any(target_arch = "riscv64", target_arch = "loongarch64")
)))]
#[inline(always)]
pub fn unpark_to_kernel_if_needed() {}
#[cfg(not(all(feature = "lazytlb", target_arch = "loongarch64", feature = "smp")))]
#[inline(always)]
pub fn publish_la_active_context(_packed: usize) {}
#[cfg(not(all(feature = "lazytlb", target_arch = "loongarch64", feature = "smp")))]
#[inline(always)]
pub fn try_reuse_la_parked_context(_packed: usize) -> bool {
    false
}

/// 一个地址空间的 TLB 失效作用域。`fallback_mask` 是永不清位的
/// resident 集合；RV 非零全局 ASID 可安全收窄为“此刻正在运行该 ASID”
/// 的 CPU，ASID0 与其他架构继续使用保守集合。
#[derive(Clone, Copy)]
pub struct TlbScope {
    fallback_mask: usize,
    #[cfg(target_arch = "riscv64")]
    asid: u16,
    /// 指向目标 UserAddrSpace 的 per-CPU versioned LA contexts。scope
    /// 只在持该 mm 锁的同步 TLB 事务中存活，flush 返回前所有 IPI 已 ACK。
    #[cfg(target_arch = "loongarch64")]
    la_contexts: *const core::sync::atomic::AtomicU64,
}

impl TlbScope {
    #[inline]
    pub const fn conservative(fallback_mask: usize) -> Self {
        Self {
            fallback_mask,
            #[cfg(target_arch = "riscv64")]
            asid: 0,
            #[cfg(target_arch = "loongarch64")]
            la_contexts: core::ptr::null(),
        }
    }

    #[cfg(all(feature = "smp", target_arch = "riscv64"))]
    #[inline]
    pub const fn for_rv_asid(fallback_mask: usize, asid: u16) -> Self {
        Self {
            fallback_mask,
            asid,
        }
    }

    #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
    #[inline]
    pub const fn for_la_contexts(
        fallback_mask: usize,
        contexts: *const core::sync::atomic::AtomicU64,
    ) -> Self {
        Self {
            fallback_mask,
            la_contexts: contexts,
        }
    }

    #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
    #[inline]
    fn la_asid_for_cpu(self, cpu: usize) -> Option<usize> {
        if self.la_contexts.is_null() {
            return None;
        }
        let context = unsafe { &*self.la_contexts.add(cpu) }.load(Ordering::Acquire);
        crate::mm::asid::la_context_asid_if_current(cpu, context)
    }

    /// RV 已知非零 ASID 的失效准备。必须在全部 PTE 写入后
    /// 调用：先原子推进代数并清观察位，再扫描活动 ASID。
    /// 与切入路径的 SeqCst `CURRENT_ASID` 发布/状态读取配对。
    #[cfg(all(feature = "smp", target_arch = "riscv64"))]
    fn begin_rv_invalidation(self) -> (usize, crate::mm::asid::RvTlbInvalidation) {
        debug_assert!(self.asid != 0);
        let invalidation = crate::mm::asid::invalidate_tlb(self.asid);
        let mut mask = 0usize;
        for cpu in 0..hal::board::MAX_PROCESSORS {
            if CURRENT_ASID[cpu].load(Ordering::SeqCst) == self.asid as usize {
                mask |= 1usize << cpu;
            }
        }
        (mask, invalidation)
    }

    /// 保守作用域与 LA context 的失效准备。RV 非零 ASID
    /// 必须走 `begin_rv_invalidation`，以便精确令牌与击落请求一起传递。
    #[inline]
    #[cfg(feature = "smp")]
    fn begin_invalidation(self) -> usize {
        #[cfg(target_arch = "loongarch64")]
        if !self.la_contexts.is_null() {
            let mut mask = 0usize;
            for cpu in 0..hal::board::MAX_PROCESSORS {
                let Some(asid) = self.la_asid_for_cpu(cpu) else {
                    continue;
                };
                // ASID0 无法区分地址空间，维持 resident 全刷退化。
                if asid == 0 {
                    return self.fallback_mask;
                }
                crate::mm::asid::invalidate_la_tlb(cpu, asid);
                if CURRENT_ASID[cpu].load(Ordering::SeqCst) == asid {
                    mask |= 1usize << cpu;
                }
            }
            return mask;
        }
        self.fallback_mask
    }
}

/// 针对单个地址的本地 TLB 刷写。
/// 用于**新建映射**——此时其他核上不可能存在过期的 TLB 表项。
#[inline(always)]
pub fn local_flush_tlb_addr(vaddr: usize) {
    #[cfg(feature = "perfdiag")]
    crate::diag::perf::record_tlb_flush(crate::diag::perf::TlbFlushKind::PageLocal, 1);
    unsafe {
        Instruction::tlb_flush_addr(vaddr);
    }
}

/// 针对当前核正在使用的用户地址空间刷新单页。
///
/// RV64 SMP 会给地址空间分配非零 ASID；HAL 的 `tlb_flush_addr`
/// 把数值 0 放入普通寄存器作为 rs2，语义是“仅 ASID 0”，
/// 不能刷掉当前非零 ASID 下的负缓存/旧翻译。惰性缺页装入
/// PTE 后统一走这个入口。LA 和非 SMP 保持既有 HAL 行为。
#[inline(always)]
pub fn local_flush_current_tlb_addr(vaddr: usize) {
    #[cfg(all(target_arch = "riscv64", feature = "smp"))]
    {
        let cpu = Instruction::get_tp();
        let asid = CURRENT_ASID[cpu].load(Ordering::Relaxed);
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_tlb_flush(crate::diag::perf::TlbFlushKind::PageLocal, 1);
        unsafe {
            sfence_vma_asid(asid, vaddr);
        }
    }
    #[cfg(all(target_arch = "loongarch64", feature = "smp"))]
    {
        let cpu = Instruction::get_tp();
        let asid = CURRENT_ASID[cpu].load(Ordering::Relaxed);
        if asid == 0 {
            unsafe {
                Instruction::tlb_flush_all();
            }
        } else {
            unsafe {
                la_invtlb_asid_addr(asid, vaddr);
            }
        }
    }
    #[cfg(not(any(
        all(target_arch = "riscv64", feature = "smp"),
        all(target_arch = "loongarch64", feature = "smp")
    )))]
    {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_tlb_flush(crate::diag::perf::TlbFlushKind::PageLocal, 1);
        unsafe {
            Instruction::tlb_flush_addr(vaddr);
        }
    }
}

/// 一次清除当前用户地址空间的本核翻译。用于同一把
/// vm_space 写锁下批量安装多张新 PTE：既有的 invalid/negative
/// TLB 缓存必须失效，但每页一次屏障是纯税。
#[inline(always)]
pub fn local_flush_current_tlb_all() {
    #[cfg(all(target_arch = "riscv64", feature = "smp"))]
    {
        let cpu = Instruction::get_tp();
        let asid = CURRENT_ASID[cpu].load(Ordering::Relaxed);
        // asid==0（内核 / 尚未分配标签）时 `sfence.vma x0, x0` 语义上是全局全刷，
        // 与非零 ASID 的整表作废代价不同，必须分开记，否则 global_full 会被系统性低估。
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_tlb_flush(
            if asid == 0 {
                crate::diag::perf::TlbFlushKind::GlobalFull
            } else {
                crate::diag::perf::TlbFlushKind::AsidFull
            },
            0,
        );
        unsafe {
            sfence_vma_all_asid(asid);
        }
    }
    #[cfg(all(target_arch = "loongarch64", feature = "smp"))]
    {
        let cpu = Instruction::get_tp();
        let asid = CURRENT_ASID[cpu].load(Ordering::Relaxed);
        if asid == 0 {
            unsafe {
                Instruction::tlb_flush_all();
            }
        } else {
            unsafe {
                la_invtlb_all_asid(asid);
            }
        }
    }
    #[cfg(not(any(
        all(target_arch = "riscv64", feature = "smp"),
        all(target_arch = "loongarch64", feature = "smp")
    )))]
    {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_tlb_flush(crate::diag::perf::TlbFlushKind::GlobalFull, 0);
        unsafe {
            Instruction::tlb_flush_all();
        }
    }
}

/// ★ [ASID 阶段2] os 层【精确】单页击落：`sfence.vma vaddr, asid`（rs2=asid 寄存器，非 x0 →
/// 仅作用该 ASID 的该页 TLB 项）。HAL 的 `tlb_flush_addr` 写死 asid=0 刷不到 asid!=0 的项，
/// 故 os 自带此 asm（不改 HAL 实现，属"在 os 层换调用方式"的允许绕法）。仅 riscv64。
#[cfg(all(target_arch = "riscv64", feature = "smp"))]
#[inline(always)]
pub(crate) unsafe fn sfence_vma_asid(asid: usize, vaddr: usize) {
    core::arch::asm!("sfence.vma {0}, {1}", in(reg) vaddr, in(reg) asid, options(nostack));
}

/// 清除本核某个 RV ASID 的全部地址翻译。`rs1` 必须是硬编码
/// `x0`；把数值 0 放进普通寄存器只表示虚地址 0。
#[cfg(all(target_arch = "riscv64", feature = "smp"))]
#[inline(always)]
pub(crate) unsafe fn sfence_vma_all_asid(asid: usize) {
    core::arch::asm!("sfence.vma x0, {0}", in(reg) asid, options(nostack));
}

/// 清除本核某个 LA ASID 的全部 G=0 翻译（INVTLB op 0x4）。
#[cfg(all(target_arch = "loongarch64", feature = "smp"))]
#[inline(always)]
pub(crate) unsafe fn la_invtlb_all_asid(asid: usize) {
    core::arch::asm!(
        "dbar 0",
        "invtlb 0x4, {asid}, $r0",
        asid = in(reg) asid,
        options(nostack)
    );
}

/// 清除本核某个 LA ASID 的一对 4K 小页翻译（INVTLB op 0x5）。
#[cfg(all(target_arch = "loongarch64", feature = "smp"))]
#[inline(always)]
pub(crate) unsafe fn la_invtlb_asid_addr(asid: usize, vaddr: usize) {
    let pair_addr = vaddr & !(crate::config::PAGE_SIZE * 2 - 1);
    core::arch::asm!(
        "dbar 0",
        "invtlb 0x5, {asid}, {addr}",
        asid = in(reg) asid,
        addr = in(reg) pair_addr,
        options(nostack)
    );
}

/// 发布 LA invalid→valid 新叶后的本地 TLB 收口。
///
/// 软件 refill 会把 `V=0` PTE 填成负项。仅当搜索命中且故障半项仍为
/// `V=0` 时，才以权威页表中的偶/奇 PTE 原位覆盖；搜索缺失、槽位状态不符、
/// ASID0 或非 SMP 构建一律回到原 `invtlb`/全刷路径。调用者必须持当前地址
/// 空间的独占 guard，且只可用于 invalid→valid；既有有效 PTE 的权限或 PPN
/// 修改不得调用本函数。
#[cfg(target_arch = "loongarch64")]
#[inline]
pub fn local_publish_new_tlb_pair(vaddr: usize, even_pte: usize, odd_pte: usize) {
    #[cfg(feature = "smp")]
    {
        let cpu = Instruction::get_tp();
        let asid = CURRENT_ASID[cpu].load(Ordering::Relaxed);
        if asid != 0
            && unsafe { hal::instruction::replace_negative_tlb_pair(vaddr, even_pte, odd_pte) }
        {
            return;
        }
    }
    local_flush_current_tlb_addr(vaddr);
}

/// Publish a batch of invalid→valid LA leaf PTEs and invalidate only the
/// distinct 8 KiB TLB pairs that contain them.
///
/// `pair_addrs` must already be pair-aligned and deduplicated by the caller.
/// One `dbar` orders the whole PTE batch before all following INVTLB
/// operations; repeating that barrier for every pair would add no ordering.
#[cfg(target_arch = "loongarch64")]
#[inline]
pub fn local_flush_current_tlb_pairs(pair_addrs: &[usize]) {
    if pair_addrs.is_empty() {
        return;
    }
    #[cfg(feature = "smp")]
    {
        let cpu = Instruction::get_tp();
        let asid = CURRENT_ASID[cpu].load(Ordering::Relaxed);
        unsafe {
            if asid == 0 {
                // ASID zero is the pre-tag/kernel context.  A pair operation
                // cannot safely stand in for its global translations.
                Instruction::tlb_flush_all();
                return;
            }
            core::arch::asm!("dbar 0", options(nostack));
            for &pair_addr in pair_addrs {
                debug_assert_eq!(pair_addr & (crate::config::PAGE_SIZE * 2 - 1), 0);
                core::arch::asm!(
                    "invtlb 0x5, {asid}, {addr}",
                    asid = in(reg) asid,
                    addr = in(reg) pair_addr,
                    options(nostack)
                );
            }
        }
    }
    #[cfg(not(feature = "smp"))]
    unsafe {
        // The non-SMP LA build does not maintain the per-CPU ASID contract.
        Instruction::tlb_flush_all();
    }
}

/// 清除本核某个 RV ASID 的全部翻译。注意 rs1 必须是寄存器 x0；把数值
/// 0 放进普通寄存器只表示虚拟地址 0，不能代替“所有地址”。
#[cfg(all(target_arch = "riscv64", feature = "smp"))]
#[inline(always)]
pub fn local_flush_tlb_asid(asid: usize) {
    #[cfg(feature = "perfdiag")]
    {
        crate::diag::perf::record_tlb_flush(
            if asid == 0 {
                crate::diag::perf::TlbFlushKind::GlobalFull
            } else {
                crate::diag::perf::TlbFlushKind::AsidFull
            },
            0,
        );
    }
    unsafe {
        sfence_vma_all_asid(asid);
    }
}

/// 本地全量 TLB 刷写。
#[inline(always)]
pub fn local_flush_tlb_all() {
    #[cfg(feature = "perfdiag")]
    crate::diag::perf::record_tlb_flush(crate::diag::perf::TlbFlushKind::GlobalFull, 0);
    unsafe {
        Instruction::tlb_flush_all();
    }
}

/// 在所有在线核完成一次同步全量 TLB 屏障。
///
/// 这是权限撤销的完成性根基：页表修改在全局 generation RMW 之前，
/// RMW 的 Release 把它发布给各核 mailbox；目标核 Acquire 取走请求、flush，
/// 然后 Release ACK。等待方不使用固定次数超时，并主动排空自己的 TLB mailbox，
/// 因此在持 SpinSmp/vm_space 锁、关中断的交叉击落中也不会形成 ACK 环。
#[cfg(feature = "smp")]
#[derive(Clone, Copy)]
enum SyncFlushKind {
    Full,
    /// 已知唯一非零 RV ASID 的批量 PTE 变更。
    #[cfg(target_arch = "riscv64")]
    RvAsid {
        asid: usize,
        invalidation: crate::mm::asid::RvTlbInvalidation,
    },
    /// 仅用于已知非零、本次启动内唯一的 RV ASID 单页替换。
    #[cfg(target_arch = "riscv64")]
    RvPage {
        asid: usize,
        vaddr: usize,
        invalidation: crate::mm::asid::RvTlbInvalidation,
    },
    /// Small local batch: preserve the current hart's hot ASID entries by
    /// issuing a handful of precise sfence operations.  Remote harts still
    /// receive one ASID-wide mailbox request, avoiding N IPIs/mailbox slots.
    #[cfg(target_arch = "riscv64")]
    RvSmall {
        asid: usize,
        addrs: [usize; TLB_SMALL_BATCH],
        len: u8,
        invalidation: crate::mm::asid::RvTlbInvalidation,
    },
    /// LA ASID 是 per-CPU 的；contexts 指向目标 mm 的每核 versioned 槽。
    #[cfg(target_arch = "loongarch64")]
    LaAsid {
        scope: TlbScope,
    },
    #[cfg(target_arch = "loongarch64")]
    LaPage {
        scope: TlbScope,
        vaddr: usize,
    },
    /// LA 小批失效：本核逐个刷新已经按 8 KiB TLB pair 对齐、去重的地址，
    /// 远端仍各提交一次 ASID-full。这样不扩大 mailbox 协议，也不会把一批
    /// 地址拆成多轮 IPI/ACK。
    #[cfg(target_arch = "loongarch64")]
    LaSmall {
        scope: TlbScope,
        addrs: [usize; TLB_SMALL_BATCH],
        len: u8,
    },
}

/// ACK 死等的自旋上限。跨核 IPI 往返正常在数千 tick 量级，这里留了六个数量级的余量：
/// 只有目标核**根本不会再 ACK**（卡在不排空邮箱的关中断自旋里）时才可能触及。
/// 触发即 panic —— 用户明确要求：宁可炸得清楚，也不要静默挂死整轮评测。
#[cfg(feature = "smp")]
const TLB_ACK_PANIC_SPINS: u64 = 2_000_000_000;

#[cfg(feature = "smp")]
fn tlb_sync_mask(requested_mask: usize, flush_kind: SyncFlushKind, cause: ShootCause) {
    let self_cpu = current_processor().id();
    let mut targets = requested_mask & hart_online_mask() & !(1usize << self_cpu);
    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    {
        let (kind, asid, vaddr) = match flush_kind {
            SyncFlushKind::Full => (1, 0, 0),
            SyncFlushKind::LaAsid { scope } => (2, scope.la_asid_for_cpu(self_cpu).unwrap_or(0), 0),
            SyncFlushKind::LaPage { scope, vaddr } => {
                (3, scope.la_asid_for_cpu(self_cpu).unwrap_or(0), vaddr)
            }
            SyncFlushKind::LaSmall {
                scope,
                addrs,
                len: _,
            } => (4, scope.la_asid_for_cpu(self_cpu).unwrap_or(0), addrs[0]),
        };
        CAGENTDIAG_TLB_CAUSE[self_cpu].store(cause as usize, Ordering::Relaxed);
        CAGENTDIAG_TLB_KIND[self_cpu].store(kind, Ordering::Relaxed);
        CAGENTDIAG_TLB_ASID[self_cpu].store(asid, Ordering::Relaxed);
        CAGENTDIAG_TLB_VADDR[self_cpu].store(vaddr, Ordering::Relaxed);
        CAGENTDIAG_TLB_TARGETS[self_cpu].store(targets, Ordering::Relaxed);
        CAGENTDIAG_TLB_WAIT_CPU[self_cpu].store(usize::MAX, Ordering::Relaxed);
        CAGENTDIAG_TLB_GENERATION[self_cpu].store(0, Ordering::Relaxed);
        CAGENTDIAG_TLB_PHASE[self_cpu].store(1, Ordering::Release);
    }
    // LA 的 resident 位永不清；若某个旧 context 所在的软件世代已
    // 回卷，本核当时已经 global-full，旧 mm 翻译必然不存在，可跳过 IPI。
    #[cfg(target_arch = "loongarch64")]
    if let SyncFlushKind::LaAsid { scope }
    | SyncFlushKind::LaPage { scope, .. }
    | SyncFlushKind::LaSmall { scope, .. } = flush_kind
    {
        for cpu in 0..hal::board::MAX_PROCESSORS {
            if targets & (1usize << cpu) != 0 && scope.la_asid_for_cpu(cpu).is_none() {
                targets &= !(1usize << cpu);
            }
        }
    }
    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    let cagentdiag_id = if cause == ShootCause::Exit {
        let id = CAGENTDIAG_EXIT_TLB_SEQ.fetch_add(1, Ordering::Relaxed);
        (id < 32).then_some(id)
    } else {
        None
    };
    match flush_kind {
        SyncFlushKind::Full => {
            // [sync_free 改造] epoch 记账已删;unpark 不变量保留——本核全刷前先回内核根,
            //   不能带着 parked 用户根去刷(刷完 parked 根依旧游离,而其帧可能即将被还)。
            unpark_to_kernel_if_needed();
            unsafe {
                Instruction::tlb_flush_all();
            }
        }
        #[cfg(target_arch = "riscv64")]
        SyncFlushKind::RvAsid { asid, invalidation } => {
            debug_assert!(asid != 0);
            unsafe {
                sfence_vma_all_asid(asid);
            }
            // 全 ASID 刷新覆盖该 CPU 上所有更早的漏刷，
            // 因而无论旧观察位是否为 1 都可以标记新代。
            let _ = crate::mm::asid::mark_tlb_observed(
                asid as u16,
                self_cpu,
                invalidation.generation(),
            );
        }
        #[cfg(target_arch = "riscv64")]
        SyncFlushKind::RvPage {
            asid,
            vaddr,
            invalidation,
        } => {
            debug_assert!(asid != 0);
            debug_assert!(vaddr != 0 && vaddr & (crate::config::PAGE_SIZE - 1) == 0);
            unsafe {
                sfence_vma_asid(asid, vaddr);
            }
            // 精确页只能把“旧代已经完整观察”的 CPU
            // 推到新代。否则保留清位，下次切入用全 ASID 刷新补齐。
            if invalidation.was_observed(self_cpu) {
                let _ = crate::mm::asid::mark_tlb_observed(
                    asid as u16,
                    self_cpu,
                    invalidation.generation(),
                );
            }
        }
        #[cfg(target_arch = "riscv64")]
        SyncFlushKind::RvSmall {
            asid,
            addrs,
            len,
            invalidation,
        } => {
            debug_assert!(asid != 0);
            for &vaddr in &addrs[..len as usize] {
                unsafe {
                    sfence_vma_asid(asid, vaddr);
                }
            }
            // Precise local invalidation may advance the generation only if
            // this CPU had fully observed the predecessor generation.
            if invalidation.was_observed(self_cpu) {
                let _ = crate::mm::asid::mark_tlb_observed(
                    asid as u16,
                    self_cpu,
                    invalidation.generation(),
                );
            }
        }
        #[cfg(target_arch = "loongarch64")]
        SyncFlushKind::LaAsid { scope } => {
            if requested_mask & (1usize << self_cpu) != 0 {
                let asid = scope.la_asid_for_cpu(self_cpu).unwrap_or(0);
                if asid == 0 {
                    unsafe {
                        Instruction::tlb_flush_all();
                    }
                } else {
                    unsafe {
                        la_invtlb_all_asid(asid);
                    }
                }
            }
        }
        #[cfg(target_arch = "loongarch64")]
        SyncFlushKind::LaPage { scope, vaddr } => {
            if requested_mask & (1usize << self_cpu) != 0 {
                let asid = scope.la_asid_for_cpu(self_cpu).unwrap_or(0);
                if asid == 0 {
                    unsafe {
                        Instruction::tlb_flush_all();
                    }
                } else {
                    unsafe {
                        la_invtlb_asid_addr(asid, vaddr);
                    }
                }
            }
        }
        #[cfg(target_arch = "loongarch64")]
        SyncFlushKind::LaSmall { scope, addrs, len } => {
            debug_assert!((2..=TLB_SMALL_BATCH as u8).contains(&len));
            if requested_mask & (1usize << self_cpu) != 0 {
                let asid = scope.la_asid_for_cpu(self_cpu).unwrap_or(0);
                if asid == 0 {
                    unsafe {
                        Instruction::tlb_flush_all();
                    }
                } else {
                    // `TlbBatch::add` 已按 LA 的 8 KiB pair 对齐并去重；
                    // 这里每个 pair 恰好一次精确失效，不重复清相邻 4 KiB 页。
                    for &vaddr in &addrs[..len as usize] {
                        unsafe {
                            la_invtlb_asid_addr(asid, vaddr);
                        }
                    }
                }
            }
        }
    }
    #[cfg(feature = "perfdiag")]
    {
        // 每次击落记一条：成因 + 涉及页数 + 目标核数 + 是否真的惊动了远端。
        // 位置刻意选在 LA 过滤与本地 flush 之后、`targets == 0` 早退之前——
        // 「本核自己就够了」的击落也必须计入，否则 remote 比例会被系统性高估。
        // pages 的口径：整表刷新记 0（页数无意义），精确刷新记真实页数。
        let pages = match flush_kind {
            SyncFlushKind::Full => 0,
            #[cfg(target_arch = "riscv64")]
            SyncFlushKind::RvAsid { .. } => 0,
            #[cfg(target_arch = "riscv64")]
            SyncFlushKind::RvPage { .. } => 1,
            #[cfg(target_arch = "riscv64")]
            SyncFlushKind::RvSmall { len, .. } => len as usize,
            #[cfg(target_arch = "loongarch64")]
            SyncFlushKind::LaAsid { .. } => 0,
            #[cfg(target_arch = "loongarch64")]
            SyncFlushKind::LaPage { .. } => 1,
            #[cfg(target_arch = "loongarch64")]
            SyncFlushKind::LaSmall { len, .. } => len as usize,
        };
        crate::diag::perf::record_tlb_cause(
            cause,
            pages,
            targets.count_ones() as usize,
            targets != 0,
        );
        // 粒度分类：与 `record_tlb_cause`（为什么刷）正交，回答「刷得多狠」。
        // 记在同一处而不是散到上面每个 match 分支里，是为了共用已经算好的
        // `pages`，也为了不往 LA 专属分支里插代码——LA 这里只做只读判定。
        // `None` 表示本核这次并没有真的执行刷新（LA 的 requested_mask 未含本核）。
        let flush_class =
            match flush_kind {
                SyncFlushKind::Full => Some(crate::diag::perf::TlbFlushKind::GlobalFull),
                #[cfg(target_arch = "riscv64")]
                SyncFlushKind::RvAsid { .. } => Some(crate::diag::perf::TlbFlushKind::AsidFull),
                #[cfg(target_arch = "riscv64")]
                SyncFlushKind::RvPage { .. } | SyncFlushKind::RvSmall { .. } => {
                    Some(crate::diag::perf::TlbFlushKind::PageLocal)
                }
                #[cfg(target_arch = "loongarch64")]
                SyncFlushKind::LaAsid { scope } => (requested_mask & (1usize << self_cpu) != 0)
                    .then(|| match scope.la_asid_for_cpu(self_cpu).unwrap_or(0) {
                        0 => crate::diag::perf::TlbFlushKind::GlobalFull,
                        _ => crate::diag::perf::TlbFlushKind::AsidFull,
                    }),
                #[cfg(target_arch = "loongarch64")]
                SyncFlushKind::LaPage { scope, .. } | SyncFlushKind::LaSmall { scope, .. } => {
                    (requested_mask & (1usize << self_cpu) != 0).then(|| {
                        match scope.la_asid_for_cpu(self_cpu).unwrap_or(0) {
                            0 => crate::diag::perf::TlbFlushKind::GlobalFull,
                            _ => crate::diag::perf::TlbFlushKind::PageLocal,
                        }
                    })
                }
            };
        if let Some(class) = flush_class {
            // 整刷一律传 0：页数对它们没有意义，混进去会污染 pages 的平均值。
            let class_pages = match class {
                crate::diag::perf::TlbFlushKind::PageLocal => pages,
                _ => 0,
            };
            crate::diag::perf::record_tlb_flush(class, class_pages);
        }
    }
    // generation 只是远端 mailbox ACK 的编号。当本次仅需本核
    // 刷新时，上面的本地屏障已完成全部语义；若仍去争用
    // 全局代数缓存行，会让大量单线程 COW/unmap 彼此干扰。
    // begin_invalidation/ASID generation 已由调用方在进入本函数前发布。
    if targets == 0 {
        #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
        CAGENTDIAG_TLB_PHASE[self_cpu].store(0, Ordering::Release);
        return;
    }

    // [perfdiag] 提交锁（s9）与 ACK 等待（s8）都**不采样**。理由：走到这里本来
    // 就要做一趟跨核 IPI 往返（动辄上千 tick），两次读时钟是可忽略的噪声；而
    // 只有全量计数才能把「TLB 等待吃掉多少墙钟」直接和运行时长相比——采样值
    // 需要乘回采样率，反而失去这层可比性。
    #[cfg(feature = "perfdiag")]
    let submit_wait_start = crate::diag::perf::ticks();

    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    CAGENTDIAG_TLB_PHASE[self_cpu].store(2, Ordering::Release);
    let generation = {
        let submit_guard = TLB_SUBMIT_LOCK.lock();
        #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
        {
            CAGENTDIAG_TLB_SUBMIT_OWNER.store(self_cpu + 1, Ordering::Release);
            CAGENTDIAG_TLB_PHASE[self_cpu].store(3, Ordering::Release);
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_spin_site(
            SPIN_SITE_TLB_SUBMIT_LOCK,
            crate::diag::perf::ticks().wrapping_sub(submit_wait_start),
        );
        // AcqRel RMW 串联全部 PTE 写的发布链；提交锁进一步保证
        // 代数顺序与【所有目标核】邮箱发布顺序完全一致。
        let generation = TLB_SYNC_GENERATION
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        assert!(generation != 0, "TLB synchronization generation wrapped");

        #[cfg(feature = "diag")]
        crate::diag::record4(
            crate::diag::EvKind::TlbSyncBegin,
            generation as u64,
            self_cpu as u64,
            targets as u64,
            hart_online_mask() as u64,
        );
        for cpu in 0..hal::board::MAX_PROCESSORS {
            if targets & (1usize << cpu) != 0 {
                match flush_kind {
                    SyncFlushKind::Full => crate::smp::ipi::submit_tlb_sync(cpu, generation),
                    #[cfg(target_arch = "riscv64")]
                    SyncFlushKind::RvAsid { asid, .. } => {
                        crate::smp::ipi::submit_tlb_sync_asid(cpu, generation, asid)
                    }
                    #[cfg(target_arch = "riscv64")]
                    SyncFlushKind::RvPage { asid, vaddr, .. } => {
                        crate::smp::ipi::submit_tlb_sync_page(cpu, generation, vaddr, asid)
                    }
                    #[cfg(target_arch = "riscv64")]
                    SyncFlushKind::RvSmall { asid, .. } => {
                        crate::smp::ipi::submit_tlb_sync_asid(cpu, generation, asid)
                    }
                    #[cfg(target_arch = "loongarch64")]
                    SyncFlushKind::LaAsid { scope } => {
                        match scope.la_asid_for_cpu(cpu) {
                            Some(0) => crate::smp::ipi::submit_tlb_sync(cpu, generation),
                            Some(asid) => {
                                crate::smp::ipi::submit_tlb_sync_asid(cpu, generation, asid)
                            }
                            // 过滤与提交之间该 CPU 可能因另一个 mm 的 ASID
                            // 分配发生世代回卷；回卷已全刷，这里再 full 并 ACK
                            // 可闭合竞窗，绝不能因二次读取变化而 panic。
                            None => crate::smp::ipi::submit_tlb_sync(cpu, generation),
                        }
                    }
                    #[cfg(target_arch = "loongarch64")]
                    SyncFlushKind::LaPage { scope, vaddr } => match scope.la_asid_for_cpu(cpu) {
                        Some(0) => crate::smp::ipi::submit_tlb_sync(cpu, generation),
                        Some(asid) => {
                            crate::smp::ipi::submit_tlb_sync_page(cpu, generation, vaddr, asid)
                        }
                        None => crate::smp::ipi::submit_tlb_sync(cpu, generation),
                    },
                    #[cfg(target_arch = "loongarch64")]
                    SyncFlushKind::LaSmall { scope, .. } => match scope.la_asid_for_cpu(cpu) {
                        Some(0) => crate::smp::ipi::submit_tlb_sync(cpu, generation),
                        Some(asid) => {
                            // 单槽 mailbox 放不下多个 pair；与 RV Small 相同，
                            // 远端一次 ASID-full 覆盖整批，只需一轮 IPI/ACK。
                            crate::smp::ipi::submit_tlb_sync_asid(cpu, generation, asid)
                        }
                        None => crate::smp::ipi::submit_tlb_sync(cpu, generation),
                    },
                }
            }
        }
        drop(submit_guard);
        #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
        CAGENTDIAG_TLB_SUBMIT_OWNER.store(0, Ordering::Release);
        generation
    };
    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    {
        CAGENTDIAG_TLB_GENERATION[self_cpu].store(generation, Ordering::Relaxed);
        CAGENTDIAG_TLB_PHASE[self_cpu].store(4, Ordering::Release);
    }
    #[cfg(any(feature = "diag", feature = "perfdiag"))]
    let mut total_wait = 0usize;
    // [perfdiag] 等【全部】目标核 ACK 的整段墙钟。区间含循环体内的
    // mark_tlb_observed 记账（相对 IPI 往返可忽略），不含前面的提交与本地 flush。
    #[cfg(feature = "perfdiag")]
    let ack_wait_start = crate::diag::perf::ticks();
    for cpu in 0..hal::board::MAX_PROCESSORS {
        if targets & (1usize << cpu) == 0 {
            continue;
        }
        // ★[2026-07-26 死锁自证] ACK 自旋原本是**无界**的：目标核一旦永不 ACK
        //   （例如它卡在不排空邮箱的关中断纯自旋里），本核就静默烧满一个核，
        //   评测日志里只表现为"某核 100% 却毫无输出"，无从定位。
        //   现加硬上限并 panic：宁可炸得清清楚楚，也不要静默挂死一整轮评测。
        //   阈值取得足够大，正常的跨核 IPI 往返（数千 tick）绝不可能触及。
        let mut ack_spins: u64 = 0;
        #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
        CAGENTDIAG_TLB_WAIT_CPU[self_cpu].store(cpu, Ordering::Release);
        #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
        let cagentdiag_ack_deadline =
            Timer::read().saturating_add(Timer::get_timer_freq().saturating_mul(5));
        loop {
            // 失败轮询无需反复执行 Acquire/dbar；Relaxed 只作候选判断。
            // 一旦观察到完成，必须用 Acquire 复核目标核的 Release ACK，
            // 建立 flush-before-reclaim 的同步边后才能退出。
            if crate::smp::ipi::tlb_ack_generation_relaxed(cpu) >= generation
                && crate::smp::ipi::tlb_ack_generation(cpu) >= generation
            {
                break;
            }
            // ACK 等待承担“双向 shootdown 互助”义务：两核同时发起同步失效时，
            // 双方都必须每轮权威取走本核 mailbox。这里不能使用普通等待点的
            // Relaxed 空快检；LA Phase1 的 101/446 插件 A/B 已证明，空快检虽
            // 消除了 drain 热点，却把 tlb_sync_mask 放大约 7.2 倍。
            //
            // SpinLock/PageWait 仍可使用 poll_tlb_mailbox 的空快路；它们不是
            // 两个同步发起方相互等待 ACK 的协议核心。
            crate::smp::ipi::drain_tlb_ack_mailbox(crate::smp::ipi::tlb_drain_origin::TLB_ACK);
            core::hint::spin_loop();
            ack_spins = ack_spins.wrapping_add(1);
            #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
            if let Some(id) = cagentdiag_id {
                if ack_spins == 1_000_000 || ack_spins == 10_000_000 {
                    let (request, pending) = crate::smp::ipi::tlb_diag_snapshot(cpu);
                    hal::println!(
                        "[CAGENTDIAG tlb-ack-stall] id={} cpu={} wait_cpu={} gen={} ack={} request={:#x} pending={} spins={} targets={:#x} online={:#x}",
                        id,
                        self_cpu,
                        cpu,
                        generation,
                        crate::smp::ipi::tlb_ack_generation(cpu),
                        request,
                        pending,
                        ack_spins,
                        targets,
                        hart_online_mask(),
                    );
                }
            }
            // 专项复现中 5 秒仍未完成一次同步 ACK 已足以证明关键活性不变量
            // 被破坏，立即 panic 保留首现场。每 4096 轮才读硬件时钟，避免
            // 探针本身显著放大正常 IPI 往返；正式构建仍使用原 2e9 自旋阈值。
            #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
            if ack_spins & 0xfff == 0 && Timer::read() >= cagentdiag_ack_deadline {
                let ack = crate::smp::ipi::tlb_ack_generation(cpu);
                let (request, pending) = crate::smp::ipi::tlb_diag_snapshot(cpu);
                panic!(
                    "[CAGENTDIAG tlb-ack-timeout] cpu={} wait_cpu={} cause={} kind={} asid={} \
                     vaddr={:#x} gen={} ack={} request={:#x} pending={} online={:#x} \
                     targets={:#x} spins={}",
                    self_cpu,
                    cpu,
                    CAGENTDIAG_TLB_CAUSE[self_cpu].load(Ordering::Relaxed),
                    CAGENTDIAG_TLB_KIND[self_cpu].load(Ordering::Relaxed),
                    CAGENTDIAG_TLB_ASID[self_cpu].load(Ordering::Relaxed),
                    CAGENTDIAG_TLB_VADDR[self_cpu].load(Ordering::Relaxed),
                    generation,
                    ack,
                    request,
                    pending,
                    hart_online_mask(),
                    targets,
                    ack_spins,
                );
            }
            if ack_spins >= TLB_ACK_PANIC_SPINS {
                panic!(
                    "[tlb] ACK 死等超限: 本核 {} 等 cpu{} 的 generation>={}，实际 {}，已自旋 {} 轮。\
                     targets={:#x} online={:#x} —— 目标核多半卡在不排空 TLB 邮箱的关中断自旋里",
                    self_cpu,
                    cpu,
                    generation,
                    crate::smp::ipi::tlb_ack_generation(cpu),
                    ack_spins,
                    targets,
                    hart_online_mask(),
                );
            }
            #[cfg(any(feature = "diag", feature = "perfdiag"))]
            {
                total_wait = total_wait.wrapping_add(1);
                #[cfg(feature = "diag")]
                if total_wait == 1_000_000 || total_wait == 10_000_000 {
                    crate::diag::record4(
                        crate::diag::EvKind::LockStall,
                        generation as u64,
                        cpu as u64,
                        crate::smp::ipi::tlb_ack_generation(cpu) as u64,
                        total_wait as u64,
                    );
                }
            }
        }
        // ACK 表明该 CPU 的 mailbox 刷新已经完成。标记仍使用
        // ASID 精确令牌：若等待期间又有新失效，CAS 会拒绝迟到回写。
        #[cfg(target_arch = "riscv64")]
        match flush_kind {
            SyncFlushKind::RvAsid { asid, invalidation } => {
                let _ =
                    crate::mm::asid::mark_tlb_observed(asid as u16, cpu, invalidation.generation());
            }
            SyncFlushKind::RvPage {
                asid, invalidation, ..
            } if invalidation.was_observed(cpu) => {
                let _ =
                    crate::mm::asid::mark_tlb_observed(asid as u16, cpu, invalidation.generation());
            }
            SyncFlushKind::RvSmall {
                asid, invalidation, ..
            } => {
                // Remote delivery is ASID-wide, so it fully observes the new
                // generation regardless of the previous observed bit.
                let _ =
                    crate::mm::asid::mark_tlb_observed(asid as u16, cpu, invalidation.generation());
            }
            _ => {}
        }
    }
    #[cfg(feature = "perfdiag")]
    {
        let ack_wait = crate::diag::perf::ticks().wrapping_sub(ack_wait_start);
        crate::diag::perf::add_counter(crate::diag::perf::Counter::TlbWaitTicks, ack_wait);
        crate::diag::perf::record_spin_site(SPIN_SITE_TLB_ACK, ack_wait);
        crate::diag::perf::observe_tlb_wait(total_wait);
    }
    #[cfg(feature = "diag")]
    crate::diag::record4(
        crate::diag::EvKind::TlbSyncEnd,
        generation as u64,
        self_cpu as u64,
        targets as u64,
        total_wait as u64,
    );
    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    CAGENTDIAG_TLB_PHASE[self_cpu].store(0, Ordering::Release);
}

#[cfg(feature = "smp")]
#[inline]
fn tlb_sync_all_online(cause: ShootCause) {
    tlb_sync_mask(usize::MAX, SyncFlushKind::Full, cause);
}

/// TLB 击落(TLB Shootdown)：在所有核上刷写某个特定地址。
///
/// 应在修改一个既有 PTE **之后**调用(解除映射、写时复制(CoW)权限变更等)。
/// SMP 情形下：本地刷写 + 向所有其他核广播 IPI。
/// 非 SMP 情形下：仅本地刷写(行为无任何改变)。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_addr(vaddr: usize) {
    tlb_shootdown_addr_cause(vaddr, cause::OTHER)
}

/// 带成因标签的 [`tlb_shootdown_addr`]。行为与之逐字相同，只多带一个
/// 诊断标签；正式版里 `cause` 是 ZST，整条链被编译器消除。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_addr_cause(vaddr: usize, cause: ShootCause) {
    let _ = vaddr;
    // 这些路径可以修改非当前任务的 mm（例如 process_vm_writev 预触发
    // 远端 COW），因此绝不从当前核猜 ASID。在 API 还没有全链路显式 mm/asid
    // token 之前，安全退化为同步全量 flush；比击落错地址空间更保守但正确。
    tlb_sync_all_online(cause);
}

/// TLB 击落(TLB Shootdown)：在所有核上执行全量刷写。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_all() {
    tlb_shootdown_all_cause(cause::OTHER)
}

/// 带成因标签的 [`tlb_shootdown_all`]。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_all_cause(cause: ShootCause) {
    tlb_sync_all_online(cause);
}

/// 只同步可能缓存目标 mm 翻译的 CPU。调用者必须传入单调
/// resident mask（CPU 一旦激活过该 mm 就永不清位）；本地核无论
/// 位图状态都会先 full flush。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_mask(resident_mask: usize) {
    tlb_shootdown_mask_cause(resident_mask, cause::OTHER)
}

/// 带成因标签的 [`tlb_shootdown_mask`]。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_mask_cause(resident_mask: usize, cause: ShootCause) {
    tlb_sync_mask(resident_mask, SyncFlushKind::Full, cause);
}

/// 对已知地址空间执行一次同步失效。RV 非零唯一 ASID 只等待当前活动核，
/// 非活动核由 ASID 代数在下次切入前惰性补刷；其余情形保守退化。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_scope(scope: TlbScope) {
    tlb_shootdown_scope_cause(scope, cause::OTHER)
}

/// 带成因标签的 [`tlb_shootdown_scope`]。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_scope_cause(scope: TlbScope, cause: ShootCause) {
    #[cfg(target_arch = "riscv64")]
    if scope.asid != 0 {
        let asid = scope.asid as usize;
        let (targets, invalidation) = scope.begin_rv_invalidation();
        tlb_sync_mask(targets, SyncFlushKind::RvAsid { asid, invalidation }, cause);
        return;
    }
    #[cfg(target_arch = "loongarch64")]
    if !scope.la_contexts.is_null() {
        let targets = scope.begin_invalidation();
        tlb_sync_mask(targets, SyncFlushKind::LaAsid { scope }, cause);
        return;
    }
    tlb_sync_mask(scope.begin_invalidation(), SyncFlushKind::Full, cause);
}

/// 对已知地址空间的【单页映射替换】执行同步失效。
/// RV 非零唯一 ASID 会在本地和正在运行该 ASID 的远端核上
/// 精确刷新 `(asid, vaddr)` 并等待 ACK；ASID0、LA 与其他架构仍保守
/// 全量刷新。不得用于批量 PTE 修改或无法证明目标 mm 的路径。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_scope_addr(scope: TlbScope, vaddr: usize) {
    tlb_shootdown_scope_addr_cause(scope, vaddr, cause::OTHER)
}

/// 带成因标签的 [`tlb_shootdown_scope_addr`]。
#[cfg(feature = "smp")]
pub fn tlb_shootdown_scope_addr_cause(scope: TlbScope, vaddr: usize, cause: ShootCause) {
    #[cfg(target_arch = "riscv64")]
    if scope.asid != 0 && vaddr != 0 {
        let asid = scope.asid as usize;
        let (targets, invalidation) = scope.begin_rv_invalidation();
        tlb_sync_mask(
            targets,
            SyncFlushKind::RvPage {
                asid,
                vaddr,
                invalidation,
            },
            cause,
        );
        return;
    }
    #[cfg(target_arch = "loongarch64")]
    if !scope.la_contexts.is_null() && vaddr != 0 {
        let targets = scope.begin_invalidation();
        tlb_sync_mask(targets, SyncFlushKind::LaPage { scope, vaddr }, cause);
        return;
    }
    let _ = vaddr;
    tlb_sync_mask(scope.begin_invalidation(), SyncFlushKind::Full, cause);
}

// ── 非 SMP 桩实现(行为无任何改变) ──

#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn tlb_shootdown_addr(vaddr: usize) {
    unsafe {
        Instruction::tlb_flush_addr(vaddr);
    }
}

/// 非 SMP 下没有击落协议、也没有 per-hart 探针，`cause` 直接丢弃。
/// 保留同名同签名只为让 mm 层两套编译共用一份调用点。
#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn tlb_shootdown_addr_cause(vaddr: usize, _cause: ShootCause) {
    tlb_shootdown_addr(vaddr)
}

#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn tlb_shootdown_all() {
    unsafe {
        Instruction::tlb_flush_all();
    }
}

/// 见 [`tlb_shootdown_addr_cause`]。
#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn tlb_shootdown_all_cause(_cause: ShootCause) {
    tlb_shootdown_all()
}

// ═══════════════════════════════════════════════════════════════════
// ★ 批量 TLB Shootdown — 整批只执行一次同步屏障
// ═══════════════════════════════════════════════════════════════════
//
// 不可替代性:
//   原实现在 clone_cow / unmap 中对每页单独调用 tlb_shootdown_addr，
//   每页产生 MAX_PROCESSORS-1 次 SBI ecall IPI。
//   fork N 页 → N×(MAX_PROCESSORS-1) 次 IPI → hackbench 400 进程 → IPI 风暴。
//
// TlbBatch 只记录本批是否修改过既有映射；flush 时执行一次同步全量屏障。
// 这样既不会逐页发送 IPI，也不会从当前任务猜测被修改地址空间的 ASID。

/// TLB 批量操作收集器。
/// 在 clone_cow / unmap / mprotect 等多页变更场景中记录修改，
/// 完成后调用 flush() 一次性执行同步屏障，避免逐页 IPI。
pub struct TlbBatch {
    #[cfg(feature = "smp")]
    state: TlbBatchState,
    #[cfg(feature = "smp")]
    scope: TlbScope,
    /// 诊断成因标签。正式版是 ZST，结构体布局与原来逐字节相同。
    cause: ShootCause,
    #[cfg(not(feature = "smp"))]
    addrs: alloc::vec::Vec<usize>,
}

#[cfg(feature = "smp")]
#[derive(Clone, Copy)]
enum TlbBatchState {
    Clean,
    Small {
        addrs: [usize; TLB_SMALL_BATCH],
        len: u8,
    },
    Many,
}

#[cfg(feature = "smp")]
const TLB_SMALL_BATCH: usize = 8;

impl TlbBatch {
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "smp")]
            state: TlbBatchState::Clean,
            #[cfg(feature = "smp")]
            scope: TlbScope::conservative(usize::MAX),
            cause: cause::OTHER,
            #[cfg(not(feature = "smp"))]
            addrs: alloc::vec::Vec::new(),
        }
    }

    /// 为一个已知地址空间收集批量失效，避免对从未运行该
    /// mm 的核发 IPI。位图必须是单调 resident mask。
    #[cfg(feature = "smp")]
    pub fn new_for_mask(target_mask: usize) -> Self {
        Self {
            state: TlbBatchState::Clean,
            scope: TlbScope::conservative(target_mask),
            cause: cause::OTHER,
        }
    }

    /// 为一个已知地址空间收集批量失效。作用域在 flush 时（即 PTE
    /// 更新完成后）才解析，不能在构造时过早快照活动 CPU。
    #[cfg(feature = "smp")]
    pub fn new_for_scope(scope: TlbScope) -> Self {
        Self {
            state: TlbBatchState::Clean,
            scope,
            cause: cause::OTHER,
        }
    }

    /// 给本批打上成因标签（诊断用，**不影响任何刷新行为**）。
    ///
    /// 预留给 mm 层：`TlbBatch::new_for_scope(..).with_cause(cause::MUNMAP)`
    /// 之后，`[PX] tlb-cause` 一行即按真实成因分列。默认 [`cause::OTHER`]。
    #[inline(always)]
    pub fn with_cause(mut self, cause: ShootCause) -> Self {
        self.cause = cause;
        self
    }

    /// [`with_cause`](Self::with_cause) 的原地版本。
    #[inline(always)]
    pub fn set_cause(&mut self, cause: ShootCause) {
        self.cause = cause;
    }

    /// 添加一个待刷新的虚拟地址（页对齐）
    pub fn add(&mut self, _vaddr: usize) {
        #[cfg(feature = "smp")]
        {
            #[cfg(target_arch = "loongarch64")]
            let aligned = _vaddr & !(crate::config::PAGE_SIZE * 2 - 1);
            #[cfg(not(target_arch = "loongarch64"))]
            let aligned = _vaddr & !(crate::config::PAGE_SIZE - 1);
            self.state = match self.state {
                TlbBatchState::Clean => {
                    let mut addrs = [0usize; TLB_SMALL_BATCH];
                    addrs[0] = aligned;
                    TlbBatchState::Small { addrs, len: 1 }
                }
                TlbBatchState::Small { mut addrs, len } => {
                    if addrs[..len as usize].contains(&aligned) {
                        TlbBatchState::Small { addrs, len }
                    } else if (len as usize) < TLB_SMALL_BATCH {
                        addrs[len as usize] = aligned;
                        TlbBatchState::Small {
                            addrs,
                            len: len + 1,
                        }
                    } else {
                        TlbBatchState::Many
                    }
                }
                TlbBatchState::Many => TlbBatchState::Many,
            };
        }
        #[cfg(not(feature = "smp"))]
        self.addrs.push(_vaddr);
    }

    /// 执行批量刷新。
    /// SMP: 本批非空时在目标核上同步刷新——非零 ASID / 有 LA 上下文时按 ASID 精确刷(单页或整 ASID)，仅 ASID0 或无 LA 上下文时退化为全量 flush。
    /// 非SMP: 仅本地 flush。
    #[cfg(feature = "smp")]
    pub fn flush(self) {
        let state = self.state;
        if matches!(state, TlbBatchState::Clean) {
            return;
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_tlb_batch_size(match state {
            TlbBatchState::Clean => 0,
            TlbBatchState::Small { len, .. } => len as usize,
            TlbBatchState::Many => TLB_SMALL_BATCH + 1,
        });
        if let TlbBatchState::Small { addrs, len: 1 } = state {
            tlb_shootdown_scope_addr_cause(self.scope, addrs[0], self.cause);
            return;
        }
        #[cfg(target_arch = "riscv64")]
        if let TlbBatchState::Small { addrs, len } = state {
            if self.scope.asid != 0 {
                let asid = self.scope.asid as usize;
                let (targets, invalidation) = self.scope.begin_rv_invalidation();
                tlb_sync_mask(
                    targets,
                    SyncFlushKind::RvSmall {
                        asid,
                        addrs,
                        len,
                        invalidation,
                    },
                    self.cause,
                );
                return;
            }
        }
        #[cfg(target_arch = "riscv64")]
        if self.scope.asid != 0 {
            let asid = self.scope.asid as usize;
            let (targets, invalidation) = self.scope.begin_rv_invalidation();
            tlb_sync_mask(
                targets,
                SyncFlushKind::RvAsid { asid, invalidation },
                self.cause,
            );
            return;
        }
        #[cfg(target_arch = "loongarch64")]
        if let TlbBatchState::Small { addrs, len } = state {
            if !self.scope.la_contexts.is_null() {
                let targets = self.scope.begin_invalidation();
                tlb_sync_mask(
                    targets,
                    SyncFlushKind::LaSmall {
                        scope: self.scope,
                        addrs,
                        len,
                    },
                    self.cause,
                );
                return;
            }
        }
        #[cfg(target_arch = "loongarch64")]
        if !self.scope.la_contexts.is_null() {
            let targets = self.scope.begin_invalidation();
            tlb_sync_mask(
                targets,
                SyncFlushKind::LaAsid { scope: self.scope },
                self.cause,
            );
            return;
        }
        tlb_sync_mask(
            self.scope.begin_invalidation(),
            SyncFlushKind::Full,
            self.cause,
        );
    }

    /// 非SMP: 仅本地 flush
    #[cfg(not(feature = "smp"))]
    pub fn flush(self) {
        for vaddr in &self.addrs {
            unsafe {
                Instruction::tlb_flush_addr(*vaddr);
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════
// 地址空间销毁：有界批量同步 TLB ACK 后释放物理帧
// ═══════════════════════════════════════════════════════════════════
#[cfg(feature = "smp")]
mod sync_free {
    // ═══════════════════════════════════════════════════════════════════
    // ★[2026-07-31 结构替换] 无界 epoch/limbo 与逐进程同步回收
    // → 有界 StrongArc 批次 + 全在线核同步 ACK。
    //
    // 为什么换掉整套 epoch 机制(GLOBAL_EPOCH/CORE_EPOCH/FRAME_LIMBO/quiescent_tick):
    //   ① 它的排水条件是 min(所有在线核 epoch)——一个核在关中断自旋里楔死,全系统
    //     帧回收就永久冻结。2026-07-26 实测:0 号核第 9 分钟楔死后,limbo 无声积压
    //     3400 万条记账(约 522MB),41 分钟后死于"堆里拿不出 64MB 连续块",而物理内存
    //     92% 空闲。死因离病灶四层远,第一现场早已丢失。
    //   ② 它在重复付费:旧 defer_free 每次退出本来就广播全核全刷,
    //     刷表的钱付了,帧却还要进 limbo 等宽限——记账的钱又付一遍。
    //   ③ munmap 一直就是"同步 ACK(submit_tlb_sync)→ 立即还帧"模式,从没用过 limbo。
    //     本次只是把退出/exec 这条特例统一到既有实践。
    //
    // 新模型:地址空间先退休 ASID/context、拆出全部帧，并把 StrongArc
    //   放入最多 512 帧的同步批次；达到阈值后做一次【全在线核 Full + ACK】，
    //   所有 stale TLB / parked satp 都被清除后整批还帧。它不依赖 resident
    //   准确性，也不猜测 CSR 切换瞬间的 active ASID；积压严格小于 2 MiB，
    //   不可能复现旧 epoch 的无界增长。
    //
    // 保留:HART_ONLINE 在线位图(tlb_sync_mask/IPI 广播都在用,与回收无关)。
    // ═══════════════════════════════════════════════════════════════════
    use crate::mm::FrameTracker;
    use crate::sync::mutex::SpinNoIrqLock;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use hal::board::MAX_PROCESSORS;
    use hal::util::smart_point::StrongArc;

    /// ★ 在线核位图：位 i=1 表示 hart i 已上线（进入调度前由各核置位）。
    ///   IPI 广播与同步刷都只打在线核——否则 qemu `-smp N<4` 时会给离线核发 IPI 死等。
    static HART_ONLINE: AtomicUsize = AtomicUsize::new(0);

    /// 退出回收的同步批次。帧在进入这里后仍由 StrongArc 保活；达到
    /// 阈值时一次全在线核 Full shootdown 覆盖批次中所有已退休地址
    /// 空间，ACK 后统一释放。阈值把最坏延迟占用严格限制在 2 MiB，
    /// 不再依赖某个核推进 epoch，也不存在无界 limbo。
    const EXIT_BATCH_FRAMES: usize = 512;
    static EXIT_FRAME_BATCH: SpinNoIrqLock<Vec<StrongArc<FrameTracker>>> =
        SpinNoIrqLock::new(Vec::new());

    /// 各核进入调度循环前登记上线。
    pub fn mark_hart_online(hart: usize) {
        if hart < MAX_PROCESSORS {
            HART_ONLINE.fetch_or(1usize << hart, Ordering::Release);
        }
    }

    /// 在线核位图快照。
    #[inline]
    pub fn hart_online_mask() -> usize {
        HART_ONLINE.load(Ordering::Acquire)
    }

    /// 地址空间销毁(exit/exec)的唯一回收入口。
    ///
    /// ★★[2026-07-26 血的教训] 这里不能用该 mm 的 resident 位图收窄。首版
    /// 按 resident_mask 收窄,当晚即被猎捕抓到整机楔死:
    ///   · `mark_resident_here` 只在 activate_and_satp(慢路径)调用;
    ///     task.rs 的 satp_cache 快路径【直接写 satp、从不登记】⇒ resident 位图系统性漏记;
    ///   · 漏记的核在 lazy-TLB 下仍 parked 着这张用户根,却收不到击落 IPI;
    ///   · 帧被释放复用成别的数据 ⇒ 该核下一次 trap 在 trap 入口取指缺页 ⇒
    ///     sepc=stvec=stval 的【递归缺页风暴】,中断永远进不来,核静默死亡。
    ///   实测现场:cpu0 pc=stvec=__trap_from_kernel, scause=12(取指缺页),
    ///           satp=0x800ac000000dde1b(用户根), ra=activate_and_satp+0x48。
    /// 因此真实回收仍坚持全在线核 ACK，不按 resident/当前 ASID 收窄。
    /// 性能优化发生在另一个维度：把一批已经退休、且帧仍被 StrongArc
    /// 保活的地址空间合并成一次 Full shootdown。这样不会引入
    /// old→new CSR 切换窗口，也把 hackbench 400 进程退出从数百轮
    /// 串行 IPI/ACK 压缩为按帧阈值触发的少量批次。
    pub fn free_frames_after_shootdown(
        _resident_mask_unused: usize,
        frames: impl IntoIterator<Item = StrongArc<FrameTracker>>,
    ) {
        // 仅 1 核在线:无别核 stale TLB(本核路径自身已刷),直接还。
        if HART_ONLINE.load(Ordering::Acquire).count_ones() <= 1 {
            drop(frames.into_iter());
            return;
        }

        let incoming: Vec<_> = frames.into_iter().collect();
        if incoming.is_empty() {
            return;
        }
        let retired = {
            let mut pending = EXIT_FRAME_BATCH.lock();
            pending.extend(incoming);
            if pending.len() < EXIT_BATCH_FRAMES {
                return;
            }
            core::mem::take(&mut *pending)
        };

        super::tlb_sync_mask(usize::MAX, super::SyncFlushKind::Full, super::cause::EXIT);
        drop(retired); // ACK 已齐,末次引用在此统一还帧
    }
}
#[cfg(feature = "smp")]
pub use sync_free::{free_frames_after_shootdown, hart_online_mask, mark_hart_online};

// 非 SMP：无别核 → 无 stale TLB 问题；同步击落退化为立即 drop（还帧）。flush 由调用方负责。
#[cfg(not(feature = "smp"))]
pub fn free_frames_after_shootdown(
    _resident_mask: usize,
    frames: impl IntoIterator<Item = hal::util::smart_point::StrongArc<crate::mm::FrameTracker>>,
) {
    let _drained: alloc::vec::Vec<_> = frames.into_iter().collect(); // 立即 drop → 还帧
}
#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn mark_hart_online(_hart: usize) {}
