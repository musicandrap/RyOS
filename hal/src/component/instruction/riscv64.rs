// ★[借鉴·Chronix] 下 34 行沿用自 Chronix:hal/src/component/instruction/riscv64.rs
use core::arch::asm;

use riscv::register;

use crate::{
    constant::{Constant, ConstantsHal},
    println,
};

use super::{Instruction, InstructionHal};

impl InstructionHal for Instruction {
    unsafe fn tlb_flush_addr(vaddr: usize) {
        riscv::asm::sfence_vma(0, vaddr);
    }

    unsafe fn tlb_flush_all() {
        riscv::asm::sfence_vma_all();
    }

    unsafe fn enable_interrupt() {
        register::sstatus::set_sie();
    }

    unsafe fn disable_interrupt() {
        register::sstatus::clear_sie();
    }

    unsafe fn is_interrupt_enabled() -> bool {
        register::sstatus::read().sie()
    }

    unsafe fn enable_timer_interrupt() {
        register::sie::set_stimer();
    }
    unsafe fn enable_external_interrupt() {
        register::sie::set_sext();
    }
    /// ★ IPI kick: Enable Supervisor Software Interrupt for receiving IPI
    unsafe fn enable_software_interrupt() {
        register::sie::set_ssoft();
    }
    /// ★ IPI kick: Clear pending Supervisor Software Interrupt
    unsafe fn clear_software_interrupt() {
        // riscv 0.11.1 的 sip::clear_ssoft() 误写 CSR 0x104(sie)，会在处理
        // 首个 IPI 后关闭 SSIE，令后续 TLB shootdown 永久等不到 ACK。
        // 直接清 sip.SSIP（CSR 0x144 bit 1），与新版 riscv crate 一致。
        asm!("csrci sip, 2");
        // ★[借鉴·Chronix] 下 23 行沿用自 Chronix:hal/src/component/instruction/riscv64.rs
    }
    unsafe fn clear_sum() {
        register::sstatus::clear_sum();
    }

    unsafe fn set_sum() {
        register::sstatus::set_sum();
    }

    unsafe fn shutdown(failure: bool) -> ! {
        use sbi_rt::{NoReason, Shutdown, SystemFailure, system_reset};
        println!("[CINPHAL] system shutdown, failure: {}", failure);
        if !failure {
            system_reset(Shutdown, NoReason);
        } else {
            system_reset(Shutdown, SystemFailure);
        }
        unreachable!()
    }

    fn hart_start(hartid: usize, opaque: usize) {
        sbi_rt::hart_start(hartid, Constant::KERNEL_ENTRY_PA, opaque);
    }

    /// ★ IPI kick: Send IPI to a specific hart via SBI sPI extension
    fn send_ipi(hartid: usize) {
        // hart_mask is a bitmask, hart_mask_base is the starting hartid
        // To send to a single hart: set bit 0 in mask, base = target hartid
        sbi_rt::send_ipi(1, hartid);
    }

    fn wait_for_interrupt() {
        unsafe { core::arch::asm!("wfi") };
    }

    // ★[借鉴·Chronix] 下 28 行沿用自 Chronix:hal/src/component/instruction/riscv64.rs
    #[inline(always)]
    fn set_tp(hartid: usize) {
        unsafe {
            asm!(
               "mv tp, {}",
               in(reg) hartid,
            )
        }
    }

    #[inline(always)]
    fn get_tp() -> usize {
        let tp: usize;
        unsafe {
            asm!(
                "mv {}, tp",
                out(reg) tp,
            );
        }
        tp
    }

    fn set_float_status_clean() {
        unsafe {
            register::sstatus::set_fs(register::sstatus::FS::Clean);
        }
    }

    fn sync_instruction_cache(hart_mask: usize) -> bool {
        // FENCE.I is hart-local. A traced task may migrate after its tracer
        // plants a software breakpoint, so publish the change to every hart
        // that this kernel can bring online before the task resumes.
        riscv::asm::fence_i();
        let result = sbi_rt::remote_fence_i(hart_mask, 0);
        result.error == 0
    }
}
