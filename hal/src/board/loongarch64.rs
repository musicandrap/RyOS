// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/board/loongarch64.rs —— 原样保留 / 仅微调,特此声明并致谢。
pub const MMIO: &[(usize, usize)] = &[
    (0x0010_0000, 0x00_2000), // VIRT_TEST/RTC  in virt machine
    (0x1000_1000, 0x00_1000), // Virtio Block in virt machine
                              // (0x1fe0_01e0, 0x00_0100), // UART in virt machine
];

// ★[决赛 -smp 12 · 2026-07-25 官方改参] 上限 8→16。官方 LA 启动参数已改为 `-m 36G -smp 12`,
//   而在线核数取 `cpus.clamp(1, MAX_PROCESSORS)`(os/src/mm/mod.rs)——上限留 8 会把 12 核直接
//   钳成 8,那 4 个核【永远不被唤醒】,等于白扔 1/3 算力。取 16 而非 12 是留一档余量,
//   官方若再调参不必改代码。per-CPU 静态数组按本上限定容(bool/计数器/ring,代价可忽略);
//   (超过 31 会移位溢出)。实际在线核数仍按 boot FDT /cpus 实测。
pub const MAX_PROCESSORS: usize = 16;

core::arch::global_asm! {
    "
    .section .rodata
    .global _dtb_start
    .global _dtb_end
    _dtb_start:
        .incbin \"hal/src/board/dtbs/loongarch64-qemu.dtb\"
    _end_end:
    "
}
