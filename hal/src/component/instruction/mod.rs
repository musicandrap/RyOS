pub trait InstructionHal {
    unsafe fn tlb_flush_addr(vaddr: usize);
    unsafe fn tlb_flush_all();
    unsafe fn enable_interrupt();
    unsafe fn disable_interrupt();
    unsafe fn is_interrupt_enabled() -> bool;
    unsafe fn enable_timer_interrupt();
    unsafe fn enable_external_interrupt();
    /// ★ IPI kick: Enable Supervisor Software Interrupt (for receiving IPI)
    unsafe fn enable_software_interrupt();
    /// ★ IPI kick: Clear pending Supervisor Software Interrupt
    unsafe fn clear_software_interrupt();
    unsafe fn clear_sum();
    unsafe fn set_sum();
    /// shutdown is unsafe, because it will not trigger drop
    unsafe fn shutdown(failure: bool) -> !;
    fn hart_start(hartid: usize, opaque: usize);
    /// ★ IPI kick: Send IPI to a specific hart via SBI sPI extension
    fn send_ipi(hartid: usize);
    fn set_tp(hartid: usize);
    fn get_tp() -> usize;
    fn set_float_status_clean();
    /// Publish modified executable bytes to subsequent instruction fetches.
    fn sync_instruction_cache(hart_mask: usize) -> bool;
    /// 进入低功耗等待状态，直到下一个中断唤醒
    /// RISC-V: wfi, LoongArch: idle
    fn wait_for_interrupt();
}

pub struct Instruction;

#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused)]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;

#[cfg(target_arch = "loongarch64")]
pub use loongarch64::*;
