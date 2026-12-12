// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/timer/riscv64.rs —— 原样保留 / 仅微调,特此声明并致谢。
//! riscv implementation for timer HAL

use super::{Timer, TimerHal};

use core::sync::atomic::{AtomicU8, Ordering};
use riscv::register::time;

// ═══════════════════════════════════════════════════════════════════════════
// ★[2026-07-26] Sstc：S 态直接写 stimecmp 设定时器，免掉每次 sbi_set_timer 的 M 态往返
//
// 动机(实测,非推理):8 核 × 100Hz ⇒ 每秒 800 次 set_timer,每次都要 ecall 进 OpenSBI。
//   QEMU 插件实测一轮 939,571 次 SBI 调用、固件态 201.1 秒、**占总墙钟 1.8%**。
//   而同一台机器的 Linux 启动日志白纸黑字:
//     Boot HART ISA Extensions : sstc,...
//     riscv-timer: Timer interrupt in S-mode is available via sstc extension
//   ——它用了我们没用。这不是设计取舍,是开关没打开。
//
// 安全性:stimecmp(CSR 0x14D)在不支持 Sstc 的机器上写入会触发非法指令异常;
//   若无条件写,不支持的环境直接开机 panic = 整轮归零。因此**必须探测**。
//   探测手法:临时把 stvec 指向一段"把 sepc 加 4 后返回"的桩,试写一次;
//   若落进桩里就说明不支持,回退 SBI。探测只在 BSP 早期做一次,零热路径代价。
// ═══════════════════════════════════════════════════════════════════════════

/// 0=未探测 1=支持 Sstc 2=不支持(回退 SBI)
static SSTC: AtomicU8 = AtomicU8::new(0);

const CSR_STIMECMP: u16 = 0x14D;

// 探测桩:非法指令落到这里,把 sepc+4 跳过那条 csrw 再 sret 回去。
// 用全局 asm 而非 #[naked] fn:后者要 nightly 特性且 repr(align) 在函数上不稳定;
// 全局 asm 里用 .align 2(RISC-V 即 4 字节)最直接,stvec Direct 模式要求基址 4 对齐。
core::arch::global_asm!(
    ".section .text",
    ".align 2",
    ".globl sstc_probe_trap",
    "sstc_probe_trap:",
    "csrr t0, sepc",
    "addi t0, t0, 4",
    "csrw sepc, t0",
    "li   t1, 2",        // 标记"不支持"
    "csrw sscratch, t1", // 借 sscratch 传出结果(探测期间无人用它)
    "sret",
);

unsafe extern "C" {
    fn sstc_probe_trap();
}

/// 在 BSP 早期调用一次:探测 Sstc 是否可用并记录结果。
/// 必须在中断使能之前、trap 入口装好之前/之后均可(本函数自己接管 stvec 再还原)。
pub fn probe_sstc() {
    use riscv::register::stvec::{self, TrapMode};
    unsafe {
        let saved_stvec: usize = stvec::read().bits();
        let saved_sscratch: usize;
        core::arch::asm!("csrr {}, sscratch", out(reg) saved_sscratch);
        core::arch::asm!("csrw sscratch, zero");
        stvec::write(sstc_probe_trap as usize, TrapMode::Direct);
        // 试写一个"永不到期"的值:即使支持也不会立刻产生中断。
        core::arch::asm!(
            "csrw {csr}, {val}",
            csr = const CSR_STIMECMP,
            val = in(reg) usize::MAX,
        );
        let flag: usize;
        core::arch::asm!("csrr {}, sscratch", out(reg) flag);
        // 还原现场
        core::arch::asm!("csrw sscratch, {}", in(reg) saved_sscratch);
        core::arch::asm!("csrw stvec, {}", in(reg) saved_stvec);
        SSTC.store(if flag == 2 { 2 } else { 1 }, Ordering::Release);
    }
}

/// 供上层打印/诊断:是否走 Sstc 快路。
pub fn sstc_enabled() -> bool {
    SSTC.load(Ordering::Relaxed) == 1
}

impl TimerHal for Timer {
    #[inline(always)]
    fn read() -> usize {
        time::read()
    }
    #[inline]
    fn set_timer(timer: usize) {
        // 未探测(0)也走 SBI:探测前的那几次设定时器不值得为它冒险。
        if SSTC.load(Ordering::Relaxed) == 1 {
            unsafe {
                core::arch::asm!(
                    "csrw {csr}, {val}",
                    csr = const CSR_STIMECMP,
                    val = in(reg) timer,
                    options(nostack),
                );
            }
        } else {
            sbi_rt::set_timer(timer as _);
        }
    }
    #[inline]
    fn get_timer_freq() -> usize {
        return 10000000;
    }
}
