// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/signal/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
//! Hardware abstract layer for signal context switching

use super::trap::TrapContext;

pub trait UContextHal {
    /// Return the ABI-aligned start address for a signal `ucontext_t`.
    ///
    /// The architecture implementation owns the alignment rule because
    /// LoongArch LASX signal records require a stronger placement constraint
    /// than the base `ucontext_t` type itself expresses.
    fn frame_start(stack_top: usize) -> Option<usize>;

    /// save current signal context
    /// include: blocked signals, current user_x
    fn save_current_context(
        old_blocked_sigs: usize,
        previous_context: usize,
        alt_stack_sp: usize,
        alt_stack_flags: i32,
        alt_stack_size: usize,
        cx: &TrapContext,
    ) -> Self;

    /// restore to old trap context using the ucontext
    ///
    /// `false` means userspace supplied a malformed architecture extension
    /// record.  Implementations validate the complete frame before mutating
    /// the live trap context.
    fn restore_old_context(&self, cx: &mut TrapContext) -> bool;

    /// Kernel-maintained nesting link.  A signal handler may edit its frame,
    /// just as on Linux; a forged link can at worst make that task's next
    /// sigreturn fail validation, never become a kernel pointer dereference.
    fn previous_context(&self) -> usize;

    /// Return the `stack_t` snapshot carried by this user frame.
    fn saved_alt_stack(&self) -> (usize, i32, usize);
}

#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused)]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;

#[cfg(target_arch = "loongarch64")]
#[allow(unused)]
pub use loongarch64::*;
