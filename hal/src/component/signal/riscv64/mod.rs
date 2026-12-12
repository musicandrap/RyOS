// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/signal/riscv64/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
//! riscv implement for signal HAL

///// signal context

use super::UContextHal;
use crate::{
    constant::{Constant, ConstantsHal},
    trap::TrapContext,
};

core::arch::global_asm!(include_str!("trampoline.S"));

#[derive(Clone, Copy, Debug)]
#[repr(C, align(16))]
/// machine state
pub struct MContext {
    pub user_x: [usize; 32],
    pub fpstate: [usize; 66],
}

impl MContext {
    pub fn get_tp(&self) -> usize {
        self.user_x[4]
    }
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
/// UContext:
pub struct UContext {
    /// (todos) some flags?
    pub uc_flags: usize,
    /// when return from this UContext
    /// use the pointed UContext to restore
    pub uc_link: usize,
    /// the SigStack current context using
    pub uc_stack: SigStack,
    /// the current context block list: SigSet
    pub uc_sigmask: usize,
    /// Linux reserves a total of 128 bytes for the signal mask.  The active
    /// RV64 mask is one word; the remainder must stay zero and leaves
    /// `uc_mcontext` at its ABI-mandated 16-byte boundary.
    pub uc_sig_pad: [u8; 120],
    /// save machine state
    pub uc_mcontext: MContext,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
/// signal stack
pub struct SigStack {
    /// base address of stack
    pub ss_sp: usize,
    /// flags
    pub ss_flags: i32,
    /// stack size (num of bytes)
    pub ss_size: usize,
}

impl SigStack {
    pub fn new() -> Self {
        Self {
            ss_sp: 0,
            ss_flags: 0,
            ss_size: 0,
        }
    }
}

impl UContextHal for UContext {
    fn frame_start(stack_top: usize) -> Option<usize> {
        Some(stack_top.checked_sub(core::mem::size_of::<Self>())? & !0xf)
    }

    fn save_current_context(
        old_blocked_sigs: usize,
        previous_context: usize,
        alt_stack_sp: usize,
        alt_stack_flags: i32,
        alt_stack_size: usize,
        cx: &TrapContext,
    ) -> Self {
        let uc_stack = SigStack {
            ss_sp: alt_stack_sp,
            ss_flags: alt_stack_flags,
            ss_size: alt_stack_size,
        };
        let mut fpstate = [0usize; 66];
        for (dst, src) in fpstate[..32].iter_mut().zip(cx.user_fx.fx.iter()) {
            *dst = src.to_bits() as usize;
        }
        fpstate[32] = cx.user_fx.fcsr as usize;
        let mut ucx = Self {
            uc_flags: 0,
            uc_link: previous_context,
            uc_stack: uc_stack,
            uc_sigmask: old_blocked_sigs,
            uc_sig_pad: [0; 120],
            uc_mcontext: MContext {
                user_x: cx.x,
                fpstate,
            },
        };
        ucx.uc_mcontext.user_x[0] = cx.sepc;
        ucx
    }

    fn restore_old_context(&self, cx: &mut TrapContext) -> bool {
        // Linux requires both the reserved word and the terminating extension
        // header to be zero when no vector extension record follows.
        if self.uc_mcontext.fpstate[64] >> 32 != 0 || self.uc_mcontext.fpstate[65] != 0 {
            return false;
        }

        let mut fx = [0f64; 32];
        for (dst, src) in fx.iter_mut().zip(self.uc_mcontext.fpstate[..32].iter()) {
            *dst = f64::from_bits(*src as u64);
        }

        cx.sepc = self.uc_mcontext.user_x[0];
        cx.x[0] = 0;
        cx.x[1..].copy_from_slice(&self.uc_mcontext.user_x[1..]);
        cx.user_fx.fx = fx;
        cx.user_fx.fcsr = self.uc_mcontext.fpstate[32] as u32;
        cx.user_fx.need_save = 0;
        cx.user_fx.need_restore = 1;
        cx.user_fx.signal_dirty = 0;
        true
    }

    fn previous_context(&self) -> usize {
        self.uc_link
    }

    fn saved_alt_stack(&self) -> (usize, i32, usize) {
        (
            self.uc_stack.ss_sp,
            self.uc_stack.ss_flags,
            self.uc_stack.ss_size,
        )
    }
}

const _: () = {
    assert!(core::mem::size_of::<SigStack>() == 24);
    assert!(core::mem::align_of::<MContext>() == 16);
    assert!(core::mem::size_of::<MContext>() == 784);
    assert!(core::mem::offset_of!(UContext, uc_sigmask) == 40);
    assert!(core::mem::offset_of!(UContext, uc_mcontext) == 176);
    assert!(core::mem::size_of::<UContext>() == 960);
};

pub fn sigreturn_trampoline_addr() -> usize {
    Constant::SIGRET_TRAMPOLINE_BOTTOM
}
