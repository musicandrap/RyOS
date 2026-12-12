// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/board/riscv64.rs —— 原样保留 / 仅微调,特此声明并致谢。
pub const MMIO: &[(usize, usize)] = &[
    (0x0010_0000, 0x00_2000), // VIRT_TEST/RTC  in virt machine
    (0x1000_0000, 0x00_0100), // UART in virt machine
    //(0x1000_1000, 0x00_1000), // Virtio Block in virt machine
    (0x1000_2000, 0x00_0200), // Virtio Net in virt machine
];

// ★[决赛] 上限取 16(与 LA 侧对齐)。在线核数按 boot FDT /cpus 实测,`-smp N` 时只唤醒 N 核,
//   per-CPU 静态数组按本上限定容。取 16 而非 8 的理由:官方 2026-07-25 把 LA 从 -smp 8 改成
//   -smp 12,当时 LA 的上限还是 8 → `cpus.clamp(1, MAX_PROCESSORS)` 把 12 静默钳成 8、
//   白扔 1/3 算力且日志毫无提示。RV 当前是 -smp 8 用不到,但留出余量后官方再调参不必改代码。
//   超过 31 会移位溢出(os/src/task/task.rs 有编译期自检)。
pub const MAX_PROCESSORS: usize = 16;

#[cfg(not(feature = "vf2"))]
core::arch::global_asm! {
    "
    .section .rodata
    .global _dtb_start
    .global _dtb_end
    _dtb_start:
        .incbin \"hal/src/board/dtbs/riscv64-qemu.dtb\"
    _end_end:
    "
}

#[cfg(feature = "vf2")]
core::arch::global_asm! {
    "
    .section .rodata
    .global _dtb_start
    .global _dtb_end
    _dtb_start:
        .incbin \"hal/src/board/dtbs/jh7110-starfive-visionfive-2-v1.3b.dtb\"
    _end_end:
    "
}
