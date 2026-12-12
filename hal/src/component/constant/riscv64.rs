// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/constant/riscv64.rs —— 原样保留 / 仅微调,特此声明并致谢。
use super::{Constant, ConstantsHal};

impl ConstantsHal for Constant {
    const KERNEL_ENTRY_PA: usize = 0x8020_0000;

    const KERNEL_ADDR_SPACE: core::ops::Range<usize> = 0xffff_ffc0_0000_0000..0xffff_ffff_ffff_ffff;

    const USER_ADDR_SPACE: core::ops::Range<usize> = 0x0000_0000_0000_0000..0x0000_0040_0000_0000;

    const VA_WIDTH: usize = 39;

    const PA_WIDTH: usize = 56;

    // Linux RISC-V HWCAP uses the alphabetic ISA-extension bit positions.
    // The official QEMU `virt` CPU exposes IMAFDC:
    // A(0) | C(2) | D(3) | F(5) | I(8) | M(12) = 0x112d.
    const ELF_HWCAP: usize = 0x112d;

    const PAGE_SIZE: usize = 4096;

    const PAGE_SIZE_BITS: usize = 12;

    const PG_LEVEL: usize = 3;

    const PTE_WIDTH: usize = 64;

    // ★[决赛 -m 8G] 物理内存【上限】1G→8G:qemu virt RAM 基址 0x8000_0000,-m 8G 时占
    //   [0x8000_0000, 0x2_8000_0000)。实际内存末尾由 boot FDT /memory 节点实测(os mm::probe_boot_fdt),
    //   本常量仅作钳制上限,-m 1G 时按实测 0xC000_0000 初始化,双规格均可启动。
    // ★[决赛 -m 16G · 2026-07-25 官方改参] 0x2_8000_0000(=RAM 基址 2G + 8G)→ 0x8_0000_0000。
    //   本常量是 `probe_boot_fdt` 里 `mem_end.clamp(_, MEMORY_END & pa_mask)` 的【上限】:
    //   官方已把 RV 改成 `-m 16G`,旧值会把 16G 物理内存钳回 8G,【一半内存直接不要】。
    //   新值 32G(RAM 基址 2G 起 ⇒ 可用 30G)留一档余量,官方再调参不必改代码。
    //   实际可用量仍以 boot FDT /memory 实测为准,本值只封顶。
    //   连带影响:boot 直映页表按 `MEMORY_END>>30` 铺 1G 巨页(entry/riscv64.rs),索引到 287,
    //   512 项表放得下;多映不存在的物理页不访问即不生效(该处原注释已说明)。
    const MEMORY_END: usize = 0x8_0000_0000;

    const SIGRET_TRAMPOLINE_SIZE: usize = Self::PAGE_SIZE;
    const SIGRET_TRAMPOLINE_TOP: usize = Self::KERNEL_STACK_BOTTOM - Self::PAGE_SIZE;

    const KERNEL_STACK_SIZE: usize = 16 * 4096;
    const KERNEL_STACK_TOP: usize = Self::KERNEL_ADDR_SPACE.end - Self::PAGE_SIZE + 1;

    // range of kernel vm must align to huge page size
    const KERNEL_VM_SIZE: usize = 0x2_0000_0000;
    const KERNEL_VM_TOP: usize = Self::KERNEL_ADDR_SPACE.end - 0x8000_0000 + 1;

    const USER_STACK_SIZE: usize = 4096 * 4096;

    const USER_STACK_TOP: usize = Self::USER_ADDR_SPACE.end - Self::PAGE_SIZE;

    // put the file mmap area under user stack
    const USER_FILE_END: usize = Self::USER_STACK_BOTTOM - Self::PAGE_SIZE;
    const USER_FILE_SIZE: usize = 0x2_0000_0000;

    // put the share mmap area under file mmap area
    const USER_SHARE_END: usize = Self::USER_FILE_BEG - Self::PAGE_SIZE;
    const USER_SHARE_SIZE: usize = 0x2_0000_0000;

    const DL_INTERP_OFFSET: usize = 0x20_0000_0000;
}
