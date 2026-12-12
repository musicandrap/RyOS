// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/signal/loongarch64/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
//! loongarch implement for signal HAL

///// signal context

use super::UContextHal;
use crate::{
    addr::VirtAddr,
    constant::{Constant, ConstantsHal},
    trap::{FloatContextHal, TrapContext},
};

core::arch::global_asm!(include_str!("trampoline.S"));

#[derive(Clone, Copy, Debug)]
#[repr(C, align(16))]
/// machine state
pub struct MContext {
    pub sc_pc: u64,
    pub user_r: [u64; 32],
    pub sc_flags: u32,
    pub sc_pad: u32,
}

impl MContext {
    pub fn get_tp(&self) -> usize {
        self.user_r[2] as usize
    }
}

const SC_USED_FP: u32 = 1;
const LASX_CTX_MAGIC: u32 = 0x4153_5801;
const LASX_RECORD_SIZE: u32 = 1056;

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct SctxInfo {
    pub magic: u32,
    pub size: u32,
    pub padding: u64,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct LasxContext {
    pub regs: [[u64; 4]; 32],
    pub fcc: u64,
    pub fcsr: u32,
    pub reserved: u32,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct ExtContext {
    pub info: SctxInfo,
    pub lasx: LasxContext,
    pub end: SctxInfo,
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
    /// Linux reserves 128 bytes for sigset growth; RV64/LA64 currently use
    /// the first word and leave the remaining bytes zero.
    pub uc_sig_pad: [u8; 120],
    /// save machine state
    pub uc_mcontext: MContext,
    /// Linux LoongArch places a variable extension chain immediately after
    /// `sigcontext`.  RyOS always reserves enough room for one full LASX
    /// record, but emits only END when the interrupted task never used FP.
    pub uc_extcontext: ExtContext,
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
        let candidate = stack_top.checked_sub(core::mem::size_of::<Self>())?;
        // `uc_extcontext.info` is at offset 448.  Making the ucontext address
        // 16 (mod 32) puts the following LASX payload (offset 464) on its
        // mandatory 32-byte boundary.
        let mut base = (candidate & !0x1f) | 0x10;
        if base > candidate {
            base = base.checked_sub(0x20)?;
        }
        Some(base)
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
        let mut regs = [[0u64; 4]; 32];
        for (dst, src) in regs.iter_mut().zip(cx.user_fx.f.iter()) {
            dst[0] = src[0] as u64;
            dst[1] = (src[0] >> 64) as u64;
            dst[2] = src[1] as u64;
            dst[3] = (src[1] >> 64) as u64;
        }
        let initialized = cx.user_fx.initialized != 0;
        let fcc = u64::from_le_bytes(cx.user_fx.fcc);
        Self {
            uc_flags: 0,
            uc_link: previous_context,
            uc_stack: uc_stack,
            uc_sigmask: old_blocked_sigs,
            uc_sig_pad: [0; 120],
            uc_mcontext: MContext {
                sc_pc: cx.era as u64,
                user_r: cx.r.map(|reg| reg as u64),
                sc_flags: if initialized { SC_USED_FP } else { 0 },
                sc_pad: 0,
            },
            uc_extcontext: ExtContext {
                info: SctxInfo {
                    magic: if initialized { LASX_CTX_MAGIC } else { 0 },
                    size: if initialized { LASX_RECORD_SIZE } else { 0 },
                    padding: 0,
                },
                lasx: LasxContext {
                    regs,
                    fcc,
                    fcsr: cx.user_fx.fcsr,
                    reserved: 0,
                },
                end: SctxInfo {
                    magic: 0,
                    size: 0,
                    padding: 0,
                },
            },
        }
    }

    fn restore_old_context(&self, cx: &mut TrapContext) -> bool {
        let uses_fp = self.uc_mcontext.sc_flags & SC_USED_FP != 0;
        if uses_fp {
            if self.uc_extcontext.info.magic != LASX_CTX_MAGIC
                || self.uc_extcontext.info.size != LASX_RECORD_SIZE
                || self.uc_extcontext.info.padding != 0
                || self.uc_extcontext.lasx.reserved != 0
                || self.uc_extcontext.end.magic != 0
                || self.uc_extcontext.end.size != 0
                || self.uc_extcontext.end.padding != 0
            {
                return false;
            }
        } else if self.uc_extcontext.info.magic != 0
            || self.uc_extcontext.info.size != 0
            || self.uc_extcontext.info.padding != 0
        {
            return false;
        }

        let mut user_fx = crate::trap::FloatContext::new();
        if uses_fp {
            for (dst, src) in user_fx
                .f
                .iter_mut()
                .zip(self.uc_extcontext.lasx.regs.iter())
            {
                dst[0] = src[0] as u128 | ((src[1] as u128) << 64);
                dst[1] = src[2] as u128 | ((src[3] as u128) << 64);
            }
            user_fx.fcc = self.uc_extcontext.lasx.fcc.to_le_bytes();
            user_fx.fcsr = self.uc_extcontext.lasx.fcsr;
            user_fx.initialized = 1;
            user_fx.need_restore = 1;
        }

        cx.era = self.uc_mcontext.sc_pc as usize;
        cx.r[0] = 0;
        for (dst, src) in cx.r[1..]
            .iter_mut()
            .zip(self.uc_mcontext.user_r[1..].iter())
        {
            *dst = *src as usize;
        }
        cx.user_fx = user_fx;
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
    assert!(core::mem::size_of::<MContext>() == 272);
    assert!(core::mem::size_of::<SctxInfo>() == 16);
    assert!(core::mem::size_of::<LasxContext>() == 1040);
    assert!(core::mem::size_of::<ExtContext>() == 1072);
    assert!(core::mem::offset_of!(UContext, uc_sigmask) == 40);
    assert!(core::mem::offset_of!(UContext, uc_mcontext) == 176);
    assert!(core::mem::offset_of!(MContext, sc_pc) == 0);
    assert!(core::mem::offset_of!(MContext, user_r) == 8);
    assert!(core::mem::offset_of!(MContext, sc_flags) == 264);
    assert!(
        core::mem::offset_of!(UContext, uc_mcontext) + core::mem::offset_of!(MContext, user_r)
            == 184
    );
    assert!(
        core::mem::offset_of!(UContext, uc_mcontext) + core::mem::offset_of!(MContext, sc_flags)
            == 440
    );
    assert!(core::mem::offset_of!(UContext, uc_extcontext) == 448);
    assert!(core::mem::size_of::<UContext>() == 1520);
};

pub fn sigreturn_trampoline_addr() -> usize {
    VirtAddr::from(Constant::SIGRET_TRAMPOLINE_BOTTOM).0
}
