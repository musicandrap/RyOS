// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/constant/loongarch64.rs —— 原样保留 / 仅微调,特此声明并致谢。
use super::{Constant, ConstantsHal};

impl ConstantsHal for Constant {
    const KERNEL_ENTRY_PA: usize = 0x8000_0000;

    const KERNEL_ADDR_SPACE: core::ops::Range<usize> = 0x9000_0000_0000_0000..0x9001_0000_0000_0000;

    const USER_ADDR_SPACE: core::ops::Range<usize> = 0x0000_0000_0000_0000..0x0000_8000_0000_0000;

    const PA_WIDTH: usize = 48;

    const VA_WIDTH: usize = 48;

    // Linux uapi asm/hwcap.h: HWCAP_LOONGARCH_UAL = 1 << 2.
    //
    // QEMU's LoongArch TCG backend refuses to start unless getauxval(AT_HWCAP)
    // advertises UAL.  The competition `virt` CPU is a server-class LoongArch
    // CPU with unaligned access support; returning zero here made a nested
    // qemu-system-loongarch64 reject the host before booting its guest.
    //
    // Advertise only the capability required and guaranteed by this platform.
    // FP/LSX/LASX remain unadvertised until their full userspace ABI is audited.
    const ELF_HWCAP: usize = 1 << 2;

    const PAGE_SIZE: usize = 4096;

    const PAGE_SIZE_BITS: usize = 12;

    const PG_LEVEL: usize = 4;

    const PTE_WIDTH: usize = 64;

    // ★[决赛 -m 8G] 物理内存【上限】1G→8G:qemu la virt 高段 RAM 基址 0x8000_0000,低段 256M 在 0;
    //   -m 8G 时高段占 [0x8000_0000, 0x2_7000_0000)(8G-256M)。地址高位 0x9000_... 为 DMW1 缓存窗前缀,
    //   PhysAddr::from 按 PA_WIDTH=48 截掉。实际内存末尾由 boot FDT /memory 节点实测(os mm::probe_boot_fdt,
    //   qemu 直启把 FDT 放在 PA 0x10_0000),本常量仅作钳制上限,-m 1G 实测 0xB000_0000,双规格均可启动。
    // ★[决赛 -m 36G · 2026-07-25 官方改参] 掩码后 0x2_7000_0000(9.75G)→ 0xA_0000_0000(40G)。
    //   `probe_boot_fdt` 取 `MEMORY_END & ((1<<PA_WIDTH)-1)`(LA PA_WIDTH=48)作物理内存上限;
    //   官方已把 LA 改成 `-m 36G`,旧值会把 36G 钳回 9.75G,【扔掉 26G】。40G 留一档余量。
    const MEMORY_END: usize = 0x9000_000A_0000_0000;

    const SIGRET_TRAMPOLINE_SIZE: usize = Self::PAGE_SIZE;
    const SIGRET_TRAMPOLINE_TOP: usize = 0x0000_ffff_ffff_f000;

    const KERNEL_STACK_SIZE: usize = 16 * 4096;
    const KERNEL_STACK_TOP: usize = Self::KERNEL_ADDR_SPACE.end;

    const KERNEL_VM_SIZE: usize = 0x2_0000_0000;
    const KERNEL_VM_TOP: usize = 0x0000_ffff_ffff_ffff;
    const KERNEL_VM_BOTTOM: usize = Self::KERNEL_VM_TOP - Self::KERNEL_VM_SIZE + 1;

    const USER_STACK_SIZE: usize = 4096 * 4096;

    const USER_STACK_TOP: usize = Self::USER_ADDR_SPACE.end - Self::PAGE_SIZE;

    // put the file mmap area under user stack
    const USER_FILE_END: usize = Self::USER_STACK_BOTTOM;
    const USER_FILE_SIZE: usize = 0x2_0000_0000;

    // put the share mmap area under file mmap area
    const USER_SHARE_END: usize = Self::USER_FILE_BEG;
    const USER_SHARE_SIZE: usize = 0x2_0000_0000;

    const DL_INTERP_OFFSET: usize = 0x20_0000_0000;
}
