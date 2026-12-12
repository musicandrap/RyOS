//! 内存管理子系统
//!
//! 这里汇集了内存相关的所有机制：RV64（SV39）与 LA64 双架构的分页式虚拟内存，
//! 以及帧分配器、页表、映射区段、内存集合等全部组成部分。
//!
//! 每个任务或进程都持有一个 memory_set，用来管理自己的虚拟地址空间。

/// 帧与堆分配器
pub mod allocator;
mod page_table;
// [framediag] 帧泄漏排查工具：统计地址空间生灭，并快照全局与 per-CPU 空闲帧。
// 仅在开启 framediag feature（会顺带启用 smp）时参与编译，平时不产生任何开销。
#[cfg(feature = "framediag")]
pub mod diag;
use core::ops::Deref;
/// 虚拟内存
pub mod vm;

/// [ASID] RISC-V 与 LoongArch ASID 分配器（仅 SMP；上下文切换免刷 TLB）。
#[cfg(feature = "smp")]
pub mod asid;

mod user;

pub use user::*;

use hal::constant::{Constant, ConstantsHal};
use vm::{KernVmArea, KernVmSpaceHal};

pub use page_table::*;

#[allow(missing_docs)]
pub type PageTable = hal::pagetable::PageTable<allocator::FrameAllocator>;
#[allow(missing_docs)]
pub type FrameTracker = hal::common::FrameTracker<allocator::FrameAllocator>;
#[allow(missing_docs)]
pub type KernVmSpace = vm::KernVmSpace;
#[allow(missing_docs)]
pub type UserAddrSpace = vm::UserAddrSpace;

pub struct MmioMapper;

impl hal::mapper::MmioMapperHal for MmioMapper {
    #[cfg(target_arch = "riscv64")]
    fn map_mmio_area(&self, range: core::ops::Range<usize>) -> core::ops::Range<usize> {
        use hal::println;
        // 把物理区间的两端各自“抬升”到内核地址空间，得到对应的内核虚地址
        let kbase = Constant::KERNEL_ADDR_SPACE.start;
        let vaddr_lo = hal::addr::VirtAddr::from(range.start | kbase);
        let vaddr_hi = hal::addr::VirtAddr::from(range.end | kbase);
        // 以可读可写的寄存器映射类型登记这段区域
        let mmio_area = KernVmArea::new(
            vaddr_lo..vaddr_hi,
            vm::KernVmAreaType::MemMappedReg,
            hal::pagetable::MapPerm::R | hal::pagetable::MapPerm::W,
        );
        KVMSPACE.lock().push_area(mmio_area, None);
        vaddr_lo.0..vaddr_hi.0
    }

    #[cfg(target_arch = "loongarch64")]
    fn map_mmio_area(&self, range: core::ops::Range<usize>) -> core::ops::Range<usize> {
        const DMW: usize = 0x8000_0000_0000_0000;
        (range.start | DMW)..(range.end | DMW)
    }
}

use super::sync::mutex::SpinNoIrqLock;
lazy_static::lazy_static! {
    #[allow(missing_docs)]
    pub static ref KVMSPACE: SpinNoIrqLock<KernVmSpace> = SpinNoIrqLock::new(KernVmSpace::new());
}

/// 内核页表根缓存：RV 保存 satp，LA 保存 PGDL。内核地址空间根启动后固定，
/// switch_out 可无锁切回内核页表，免去每次任务切出都争用 KVMSPACE。
/// 0 表示尚未初始化，此时回退加锁路径。
pub static KERNEL_SATP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

// ═══════════════════════════════════════════════════════════════════
// ★[决赛 -smp 8 -m 8G] boot FDT 实测:内存末尾与在线核数。
//   常量 Constant::MEMORY_END / board::MAX_PROCESSORS 只作【上限】;真实规格由 qemu 生成的
//   boot FDT 的 /memory reg 与 /cpus 实测,-m 1G/-m 8G、-smp 1..8 同一二进制均正确启动。
//   DTB 来源:riscv64 = OpenSBI a1(hal::entry::boot_dtb_pa);loongarch64 = qemu virt 直启
//   固定落点 PA 0x10_0000(容器 qemu 10.0.2 `info roms` 实测,name="fdt")。
//   探测失败(魔数不符/无节点)回退到旧 1G 语义值,行为与改造前完全一致。
// ═══════════════════════════════════════════════════════════════════

/// 实测物理内存末尾 PA(不含 DMW/直映前缀)。0 = 尚未探测(理论上不发生:mm::init 最先探测)。
static MEM_END_PA: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// 实测在线 CPU 数(boot FDT /cpus 子节点数,钳到 MAX_PROCESSORS)。
static NR_CPUS: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(hal::board::MAX_PROCESSORS);

/// 探测失败时的回退内存末尾(= 改造前嵌入 DTB 时代的 1G 值)。
#[cfg(target_arch = "riscv64")]
const MEM_END_FALLBACK_PA: usize = 0xc000_0000;
#[cfg(target_arch = "loongarch64")]
const MEM_END_FALLBACK_PA: usize = 0xb000_0000;

/// 实测物理内存末尾 PA。帧分配器上界、内核直映区上界、pstore 落点均以此为准。
pub fn mem_end_pa() -> usize {
    let v = MEM_END_PA.load(core::sync::atomic::Ordering::Acquire);
    if v != 0 {
        v
    } else {
        MEM_END_FALLBACK_PA
    }
}

/// 实测在线 CPU 数(1..=MAX_PROCESSORS)。副核唤醒、/proc/cpuinfo 以此为准。
pub fn nr_cpus() -> usize {
    NR_CPUS.load(core::sync::atomic::Ordering::Acquire)
}

// ══════════════════════════════════════════════════════════════════════════════
/// 解析 boot FDT,提取内存末尾与 CPU 数。仅 BSP 在 mm::init 最先调用一次
/// (此刻帧分配器未动、FDT 所在页帧不可能已被覆写;boot 页表直映已覆盖 MEMORY_END 上限内全部 PA)。
fn probe_boot_fdt() {
    use core::sync::atomic::Ordering;
    let pa_mask = (1usize << Constant::PA_WIDTH) - 1;
    let limit = Constant::MEMORY_END & pa_mask;

    #[cfg(target_arch = "riscv64")]
    let dtb_pa = hal::entry::boot_dtb_pa();
    #[cfg(target_arch = "loongarch64")]
    let dtb_pa = 0x10_0000usize;

    if dtb_pa == 0 || dtb_pa >= limit {
        return; // 无 DTB → 走回退值
    }
    let dtb_va = dtb_pa | Constant::KERNEL_ADDR_SPACE.start;
    let fdt = match unsafe { fdt::Fdt::from_ptr(dtb_va as *const u8) } {
        Ok(f) => f,
        Err(_) => return, // 魔数/结构不符 → 走回退值
    };

    // /memory(可能多个,la 有低段 256M + 高段两节点):取全部 reg 区间末尾的最大值。
    let mut mem_end = 0usize;
    for node in fdt.all_nodes() {
        if !(node.name == "memory" || node.name.starts_with("memory@")) {
            continue;
        }
        if let Some(regs) = node.reg() {
            for r in regs {
                if let Some(size) = r.size {
                    mem_end = mem_end.max((r.starting_address as usize & pa_mask) + size);
                }
            }
        }
    }
    if mem_end != 0 {
        MEM_END_PA.store(mem_end.clamp(MEM_END_FALLBACK_PA, limit), Ordering::Release);
    }

    // /cpus:在线核数(-smp N),钳到 [1, MAX_PROCESSORS]。
    let cpus = fdt.cpus().count();
    if cpus != 0 {
        NR_CPUS.store(cpus.clamp(1, hal::board::MAX_PROCESSORS), Ordering::Release);
    }

    // 一行启动证据(无条件打印,与 CINPHAL 横幅同级):-m/-smp 实测结果,排障时可直接对账。
    hal::println!(
        "[boot] fdt @ {:#x}: mem_end_pa={:#x}, cpus={}",
        dtb_pa,
        mem_end_pa(),
        nr_cpus()
    );
}

/// 完成内存子系统的初始化：先就绪两个分配器，再启用内核地址空间页表
pub fn init() {
    // ★ 最先实测 -m/-smp(需在帧分配器与 KVMSPACE 初始化之前,两者都消费实测值)
    probe_boot_fdt();
    // 堆分配器与帧分配器须先于地址空间映射就位
    allocator::init_heap();
    allocator::init_frame_allocator();
    // ★[帧死锁根治] 紧接着预留应急 DMA 帧(此刻内存未占、连续帧充裕),供块设备写回在帧耗尽时借用。
    allocator::init_emergency_dma();
    // 切换到内核地址空间（装载内核页表）
    let kvm = KVMSPACE.lock();
    vm::KernVmSpaceHal::enable(kvm.deref());
    // ★[多核 sysbench 修复] enable() 刚把 satp 写成内核页表 token,读回缓存,供 switch_out 无锁复用。
    #[cfg(target_arch = "riscv64")]
    {
        let satp: usize;
        unsafe {
            core::arch::asm!("csrr {}, satp", out(reg) satp, options(nostack));
        }
        KERNEL_SATP.store(satp, core::sync::atomic::Ordering::Release);
    }
    #[cfg(target_arch = "loongarch64")]
    {
        let pgdl = hal::instruction::page_table_root();
        KERNEL_SATP.store(pgdl, core::sync::atomic::Ordering::Release);
    }
}
