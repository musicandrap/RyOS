// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:hal/src/util/sie_guard.rs

use crate::component::instruction::{Instruction, InstructionHal};
/// Sie Guard
pub struct SieGuard(bool);

impl SieGuard {
    /// Construct a SieGuard
    pub fn new() -> Self {
        Self(unsafe {
            let sie_before = Instruction::is_interrupt_enabled();
            // Nested kernel locks and interrupt/trap paths already run with IE
            // clear.  Rewriting the architecture status CSR for every inner
            // guard is both redundant and expensive under QEMU.  Only the
            // outermost enabled guard needs to perform the transition; Drop
            // already restores IE only when `sie_before` was true.
            if sie_before {
                Instruction::disable_interrupt();
            }
            sie_before
        })
    }

    /// ★ Phase A (SMP): 返回进入前中断是否开启。用于 lock() 自旋循环中判断是否可临时开中断。
    #[cfg(feature = "smp")]
    pub fn was_enabled(&self) -> bool {
        self.0
    }

    /// ★ Phase A (SMP): 临时开中断（自旋窗口中响应 timer/网络中断）。
    /// # Safety
    /// 调用者必须确保在 CAS 重试前调用 redisable() 重新禁中断。
    #[cfg(feature = "smp")]
    pub unsafe fn temporarily_enable(&mut self) {
        Instruction::enable_interrupt();
    }

    /// ★ Phase A (SMP): 重新禁中断（与 temporarily_enable 配对）。
    /// # Safety
    /// 必须在 CAS 操作之前调用，确保进入临界区的原子性。
    #[cfg(feature = "smp")]
    pub unsafe fn redisable(&mut self) {
        Instruction::disable_interrupt();
    }
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:hal/src/util/sie_guard.rs
}
impl Drop for SieGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                Instruction::enable_interrupt();
            }
        }
    }
}
