// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/trap/loongarch64/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
use core::{arch::asm, fmt::Debug};

use log::{info, warn};
use loongArch64::register::{
    self,
    estat::{Exception, Interrupt, Trap},
};

use crate::{
    constant::{Constant, ConstantsHal},
    instruction::{Instruction, InstructionHal},
    println,
};

use super::{FloatContextHal, TrapContextHal, TrapType, TrapTypeHal};

core::arch::global_asm!(include_str!("trap.S"));

const USER_EXT_MASK: usize = 0x7;
const ECODE_FPD: usize = 0x0f;
const ECODE_SXD: usize = 0x10;
const ECODE_ASXD: usize = 0x11;
const CPUCFG2_FP: usize = 1 << 0;
const CPUCFG2_LSX: usize = 1 << 6;
const CPUCFG2_LASX: usize = 1 << 7;
const REQUIRED_SAVE_REGISTERS: usize = 8;
const KERNEL_TRAP_FRAME_SIZE: usize = 24 * core::mem::size_of::<usize>();
const USER_PRMD_BITS: usize = (register::CpuMode::Ring3 as usize) | (1 << 2);
const UART_ADDR: usize = 0x8000_0000_1fe0_01e0;
const POWEROFF_REG_MMIO: usize = 0x8000_0000_100e_001c;
const POWEROFF_VALUE: u8 = 0x34;
const RAW_UART_POLL_LIMIT: usize = 4096;

/// Exact layout written by `__trap_emergency_entry` in `trap.S`.
///
/// The fatal path deliberately owns a tiny private stack and never enters the
/// regular panic/console machinery: those paths take locks, flush the async
/// ring and walk the corrupted normal stack.
#[repr(C)]
struct EmergencyTrapFrame {
    reason: usize,
    previous_state: usize,
    bad_sp: usize,
    stack_low: usize,
    stack_high: usize,
    era: usize,
    badv: usize,
    badi: usize,
    estat: usize,
    prmd: usize,
    ra: usize,
    fp: usize,
    tp: usize,
    t0: usize,
    t1: usize,
    cpuid: usize,
}

const _: () =
    assert!(core::mem::size_of::<EmergencyTrapFrame>() == 16 * core::mem::size_of::<usize>());
const _: () =
    assert!(core::mem::size_of::<EmergencyTrapFrame>() <= crate::entry::EMERGENCY_TRAP_STACK_SIZE);

#[inline(always)]
unsafe fn raw_uart_byte(byte: u8) {
    let uart = UART_ADDR as *mut u8;
    let mut polls = 0usize;
    while polls < RAW_UART_POLL_LIMIT {
        if unsafe { uart.add(5).read_volatile() } & (1 << 5) != 0 {
            unsafe { uart.write_volatile(byte) };
            return;
        }
        polls += 1;
        core::hint::spin_loop();
    }
}

#[inline(always)]
unsafe fn raw_uart_bytes(bytes: &[u8]) {
    let mut index = 0usize;
    while index < bytes.len() {
        unsafe { raw_uart_byte(bytes[index]) };
        index += 1;
    }
}

#[inline(always)]
unsafe fn raw_uart_hex(value: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    unsafe { raw_uart_bytes(b"0x") };
    let mut shift = usize::BITS as usize;
    while shift != 0 {
        shift -= 4;
        let digit = (value >> shift) & 0xf;
        unsafe { raw_uart_byte(HEX[digit]) };
    }
}

#[inline(always)]
unsafe fn raw_uart_field(name: &[u8], value: usize) {
    unsafe {
        raw_uart_byte(b' ');
        raw_uart_bytes(name);
        raw_uart_byte(b'=');
        raw_uart_hex(value);
    }
}

/// Last-resort endpoint for a kernel exception whose normal stack is no
/// longer trustworthy.  This function is intentionally allocation-free,
/// lock-free and bounded: even a wedged UART cannot prevent poweroff.
#[unsafe(no_mangle)]
#[inline(never)]
unsafe extern "C" fn __la_trap_stack_fatal(frame: *const EmergencyTrapFrame) -> ! {
    let frame = unsafe { &*frame };
    unsafe {
        raw_uart_bytes(b"\n[LA-TRAP-STACK-FATAL]");
        raw_uart_field(b"cpu", frame.cpuid);
        raw_uart_field(b"reason", frame.reason);
        raw_uart_field(b"state", frame.previous_state);
        raw_uart_field(b"sp", frame.bad_sp);
        raw_uart_field(b"low", frame.stack_low);
        raw_uart_field(b"high", frame.stack_high);
        raw_uart_field(b"era", frame.era);
        raw_uart_field(b"badv", frame.badv);
        raw_uart_field(b"badi", frame.badi);
        raw_uart_field(b"estat", frame.estat);
        raw_uart_field(b"prmd", frame.prmd);
        raw_uart_field(b"ra", frame.ra);
        raw_uart_field(b"fp", frame.fp);
        raw_uart_field(b"tp", frame.tp);
        raw_uart_field(b"t0", frame.t0);
        raw_uart_field(b"t1", frame.t1);
        raw_uart_byte(b'\n');
        (POWEROFF_REG_MMIO as *mut u8).write_volatile(POWEROFF_VALUE);
    }
    loop {
        core::hint::spin_loop();
    }
}

impl TrapTypeHal for TrapType {
    fn get() -> Self {
        get_trap_type()
    }

    fn get_debug() -> (Self, usize) {
        (get_trap_type(), loongArch64::register::era::read().raw())
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct TrapContext {
    /// user-to-kernel should save:
    /// general regs[0..31]
    pub(crate) r: [usize; 32], // 0 ~ 31
    /// CSR PRMD
    pub(crate) prmd: register::prmd::Prmd, // 32
    /// CSR era (sepc)
    pub(crate) era: usize, // 33

    /// kernel-to-user should save:
    pub(crate) kernel_ctx: KernelContext, // 34 ~ 46

    /// float registers
    pub(crate) user_fx: FloatContext, // 47 ~ 79
    /// used in multi_core
    pub(crate) stored: usize, // 80
                              // /// used for signal, when using SA_RESTART flag, need to restore last user arg0
                              // pub(crate) last_user_arg0: usize, // 81
}

impl Debug for TrapContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TrapContext")
            .field("r", &self.r)
            .field("era", &self.era)
            .field("kernel_ctx", &self.kernel_ctx)
            .field("user_fx", &self.user_fx)
            .field("stored", &self.stored)
            .finish()
    }
}

#[allow(unused)]
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct KernelContext {
    /// stack point
    pub(crate) sp: usize, // 0
    /// return address
    pub(crate) ra: usize, // 1
    /// static registers
    pub(crate) s: [usize; 9], // 2 ~ 10
    /// frame pointer
    pub(crate) fp: usize, // 11
    /// thread pointer
    pub(crate) tp: usize, // 12
}

#[derive(Clone, Copy, Debug)]
#[repr(C, align(32))]
pub struct FloatContext {
    // FP/LSX/LASX 共享同一组逐级扩展寄存器。任务首次使用其中任意一种
    // 后统一按完整 LASX xr0-31 保存，避免在 FPU→LSX→LASX 升级时泄露
    // 其他任务尚未覆盖的高半寄存器。
    pub(crate) f: [[u128; 2]; 32],
    pub(crate) fcsr: u32, // 32*32
    // FCC0..FCC7 是独立的浮点条件位，fcmp 与 bcnez/bceqz 之间
    // 可能被 timer 抢占；不保存会让恢复后的分支读到其他任务的条件。
    pub(crate) fcc: [u8; 8],
    pub(crate) need_save: u8,
    pub(crate) need_restore: u8,
    /// 是否已经初始化过本任务的扩展现场。为 0 的任务永不保存/恢复。
    pub(crate) initialized: u8,
}

impl TrapContextHal for TrapContext {
    fn syscall_id(&self) -> usize {
        self.r[11]
    }

    fn syscall_arg_nth(&self, n: usize) -> usize {
        assert!(n < 6);
        self.r[4 + n]
    }

    fn arg_nth(&self, n: usize) -> usize {
        if n < 8 {
            self.r[4 + n]
        } else {
            panic!("unsupported arguments number")
        }
    }

    fn set_arg_nth(&mut self, n: usize, arg: usize) {
        if n < 8 {
            self.r[4 + n] = arg
        } else {
            panic!("unsupported arguments number")
        }
    }

    fn ret_nth(&self, n: usize) -> usize {
        if n < 2 {
            self.r[4 + n]
        } else {
            panic!("unsupported return number")
        }
    }

    fn set_ret_nth(&mut self, n: usize, ret: usize) {
        if n < 2 {
            self.r[4 + n] = ret;
        } else {
            panic!("unsupported return number")
        }
    }

    fn user_gpr(&self, n: usize) -> usize {
        assert!(n < 32);
        self.r[n]
    }

    fn set_user_gpr(&mut self, n: usize, value: usize) {
        assert!(n < 32);
        if n != 0 {
            self.r[n] = value;
        }
    }

    fn set_syscall_id(&mut self, syscall_id: usize) {
        self.r[11] = syscall_id;
    }

    fn ra(&mut self) -> &mut usize {
        &mut self.r[1]
    }

    fn sp(&mut self) -> &mut usize {
        &mut self.r[3]
    }

    fn tp(&mut self) -> &mut usize {
        &mut self.r[2]
    }

    fn sepc(&mut self) -> &mut usize {
        &mut self.era
    }

    fn app_init_context(entry: usize, sp: usize, argc: usize, argv: usize, envp: usize) -> Self {
        // PRMD is live, per-CPU exception state: hardware overwrites it on
        // every ordinary interrupt.  The old code changed PRMD.PPLV first,
        // then disabled interrupts and copied the register.  A timer in that
        // window replaced the requested PLV3 with PLV0, causing a fresh ELF
        // to execute in kernel mode.  Construct the saved user state directly
        // instead; context creation must not mutate CPU interrupt/trap state.
        let mut cs = Self {
            r: [0usize; 32],
            // Return to PLV3 with interrupts enabled.  PWE remains disabled.
            prmd: register::prmd::Prmd::from(USER_PRMD_BITS),
            era: entry,
            kernel_ctx: KernelContext::new(),
            user_fx: FloatContext::new(),
            stored: 0,
        };
        *cs.sp() = sp;
        cs.set_arg_nth(0, argc);
        cs.set_arg_nth(1, argv);
        cs.set_arg_nth(2, envp);
        cs
    }

    fn save_to(&mut self, idx: usize, v: usize) {
        assert!(idx == 0);
        self.stored = v;
    }

    fn load_from(&mut self, idx: usize) -> usize {
        assert!(idx == 0);
        self.stored
    }

    fn mark_fx_save(&mut self) {
        // `hal::trap::restore()` 会在下一次用户陷入时沿 TrapContext 中保存的
        // kernel ra 返回；此方法紧接着执行，且硬件尚未重新开中断。因此
        // ESTAT 与 self.prmd 都仍精确属于刚结束的这段用户运行，不需要
        // 任何可能被抢占/迁移错配的 per-CPU pending 标志或裸 owner 指针。
        // 已初始化任务的 EUEN 恒开启，先走这个最热分支，避免每次普通
        // syscall/timer 都额外读取 ESTAT；只有 EUEN 全关的冷任务才解码
        // 是否正好命中首次 FPD/SXD/ASXD。
        let euen = register::euen::read();
        let used_extended_state = euen.fpe() || euen.sxe() || euen.asxe();
        if used_extended_state {
            assert!(
                self.user_fx.initialized != 0,
                "LoongArch user extensions enabled without an initialized context"
            );
            self.user_fx.need_save = 1;
            return;
        }
        let ecode = register::estat::read().ecode();
        if matches!(ecode, ECODE_FPD | ECODE_SXD | ECODE_ASXD) {
            assert_eq!(
                self.prmd.pplv(),
                register::CpuMode::Ring3 as usize,
                "extension-disabled trap returned through a non-user context"
            );
            self.user_fx.activate_first_use();
        }
    }

    fn fx_yield_task(&mut self) {
        self.user_fx.yield_task();
    }

    fn fx_encounter_signal(&mut self) {
        self.user_fx.encounter_signal();
    }

    fn fx_restore(&mut self) {
        self.user_fx.restore();
    }

    // fn save_last_user_arg0(&mut self) {
    //     self.last_user_arg0 = self.r[4];
    // }

    // fn restore_last_user_arg0(&mut self) {
    //     self.r[4] = self.last_user_arg0;
    // }
}

/// Whether the implementation exposes at least one instruction-breakpoint
/// register. QEMU's LoongArch `virt` CPU does; retaining the runtime check
/// avoids claiming SINGLESTEP on hardware that cannot provide it.
pub fn ptrace_single_step_supported() -> bool {
    let count: usize;
    unsafe {
        core::arch::asm!("csrrd {count}, 0x380", count = out(reg) count, options(nostack));
    }
    count & 0x3f != 0
}

/// Arm slot zero as Linux does for PTRACE_SINGLESTEP: match the whole user
/// address space, skip the saved current PC once, then trap on the following
/// instruction fetch. The saved PRMD.PWE bit makes the watch facility active
/// only while this context executes in PLV3.
pub fn ptrace_single_step_arm(cx: &mut TrapContext, pc: usize, skip_current: bool) -> bool {
    if !ptrace_single_step_supported() {
        return false;
    }
    let addr = pc;
    let mask = Constant::USER_ADDR_SPACE.end - 1;
    let ctrl = 0x10usize; // instruction breakpoint enabled for PLV3
    let asid = 0usize;
    let clear = 1usize;
    unsafe {
        core::arch::asm!(
            "csrwr {addr}, 0x390",
            "csrwr {mask}, 0x391",
            "csrwr {ctrl}, 0x392",
            "csrwr {asid}, 0x393",
            "csrwr {clear}, 0x381",
            "dbar 0",
            addr = inout(reg) addr => _,
            mask = inout(reg) mask => _,
            ctrl = inout(reg) ctrl => _,
            asid = inout(reg) asid => _,
            clear = inout(reg) clear => _,
            options(nostack),
        );
    }
    if skip_current {
        let skip = 1usize << 16;
        unsafe {
            core::arch::asm!(
                "csrwr {skip}, 0x381",
                skip = inout(reg) skip => _,
                options(nostack),
            );
        }
    }
    cx.prmd = register::prmd::Prmd::from(cx.prmd.raw() | (1 << 3));
    true
}

/// Classify a slot-zero single-step watch exception. LL/SC is one logical
/// atomic operation on Linux/LoongArch: preserve LLBit and keep stepping until
/// the matching SC has completed instead of exposing the pair half-finished.
/// Return 0 for an unrelated software BREAK, 1 while an LL/SC pair must keep
/// running, and 2 when the hardware step completed.
pub fn ptrace_single_step_trap(cx: &mut TrapContext) -> u8 {
    let status: usize;
    unsafe {
        core::arch::asm!("csrrd {status}, 0x381", status = out(reg) status, options(nostack));
    }
    if status & 1 == 0 {
        return 0;
    }
    let llbctl: usize;
    unsafe {
        core::arch::asm!("csrrd {llbctl}, 0x60", llbctl = out(reg) llbctl, options(nostack));
    }
    if llbctl & 1 != 0 {
        let skip = 1usize << 16;
        let keep_ll = 1usize << 2;
        unsafe {
            core::arch::asm!(
                "csrwr {skip}, 0x381",
                "csrwr {keep_ll}, 0x60",
                skip = inout(reg) skip => _,
                keep_ll = inout(reg) keep_ll => _,
                options(nostack),
            );
        }
        return 1;
    }
    2
}

/// Some LoongArch instructions (notably fld.d/fst.d on affected cores) can
/// still raise the watch exception at the PC marked with FWPS.SKIP. Reassert
/// SKIP so that instruction executes before the next watch exception.
pub fn ptrace_single_step_retry_current() {
    let skip = 1usize << 16;
    unsafe {
        core::arch::asm!(
            "csrwr {skip}, 0x381",
            skip = inout(reg) skip => _,
            options(nostack),
        );
    }
}

/// Disable slot zero and remove watch-enable from the saved user context.
pub fn ptrace_single_step_cancel(cx: &mut TrapContext) {
    let clear = 1usize;
    let zero = 0usize;
    unsafe {
        core::arch::asm!(
            "csrwr {clear}, 0x381",
            "csrwr {zero}, 0x392",
            "dbar 0",
            clear = inout(reg) clear => _,
            zero = inout(reg) zero => _,
            options(nostack),
        );
    }
    cx.prmd = register::prmd::Prmd::from(cx.prmd.raw() & !(1 << 3));
}

/// Prevent this saved context from enabling the per-CPU watch facility on its
/// next ERTN.  This variant deliberately does not touch the current CPU's
/// breakpoint CSRs: a tracer may cancel a stopped tracee from a different CPU,
/// whose slot zero can belong to an unrelated tracee.
pub fn ptrace_single_step_disarm_context(cx: &mut TrapContext) {
    cx.prmd = register::prmd::Prmd::from(cx.prmd.raw() & !(1 << 3));
}

impl FloatContextHal for FloatContext {
    fn new() -> Self {
        unsafe { core::mem::zeroed() }
    }

    fn save(&mut self) {
        if self.need_save == 0 {
            return;
        }
        assert!(
            self.initialized != 0,
            "saving an uninitialized LoongArch extension context"
        );
        self.need_save = 0;
        let last_euen = set_user_extensions(true);
        self.save_registers();
        write_euen(last_euen);
    }

    fn restore(&mut self) {
        if self.initialized == 0 {
            assert_eq!(
                self.need_restore, 0,
                "fresh LoongArch extension context marked for restore"
            );
            set_user_extensions(false);
            return;
        }

        if self.need_restore != 0 {
            self.need_restore = 0;
            let last_euen = set_user_extensions(true);
            self.restore_registers();
            // 用户即将继续执行，保持扩展开启；只保留与扩展无关的 EUEN 位。
            write_euen((last_euen & !USER_EXT_MASK) | USER_EXT_MASK);
        } else {
            set_user_extensions(true);
        }
    }

    fn yield_task(&mut self) {
        self.save();
        self.need_restore = self.initialized;
        // executor/kernel code must never inherit userspace's extension enable.
        // A stray kernel FP/LSX/LASX instruction will now trap at PLV0 and panic
        // instead of silently corrupting the parked user's registers.
        set_user_extensions(false);
    }

    fn encounter_signal(&mut self) {
        self.save();
        // fork clones TrapContext after this hook.  Marking both parent and
        // clone for restore guarantees that the child cannot start on stale
        // registers from whichever CPU first schedules it.
        self.need_restore = self.initialized;
    }
}

impl FloatContext {
    fn save_registers(&mut self) {
        unsafe {
            let mut _t: usize = 1; // as long as not x0
            core::arch::asm!("
                xvst  $xr0, {0},  0*32
                xvst  $xr1, {0},  1*32
                xvst  $xr2, {0},  2*32
                xvst  $xr3, {0},  3*32
                xvst  $xr4, {0},  4*32
                xvst  $xr5, {0},  5*32
                xvst  $xr6, {0},  6*32
                xvst  $xr7, {0},  7*32
                xvst  $xr8, {0},  8*32
                xvst  $xr9, {0},  9*32
                xvst $xr10, {0}, 10*32
                xvst $xr11, {0}, 11*32
                xvst $xr12, {0}, 12*32
                xvst $xr13, {0}, 13*32
                xvst $xr14, {0}, 14*32
                xvst $xr15, {0}, 15*32
                xvst $xr16, {0}, 16*32
                xvst $xr17, {0}, 17*32
                xvst $xr18, {0}, 18*32
                xvst $xr19, {0}, 19*32
                xvst $xr20, {0}, 20*32
                xvst $xr21, {0}, 21*32
                xvst $xr22, {0}, 22*32
                xvst $xr23, {0}, 23*32
                xvst $xr24, {0}, 24*32
                xvst $xr25, {0}, 25*32
                xvst $xr26, {0}, 26*32
                xvst $xr27, {0}, 27*32
                xvst $xr28, {0}, 28*32
                xvst $xr29, {0}, 29*32
                xvst $xr30, {0}, 30*32
                xvst $xr31, {0}, 31*32
                movfcsr2gr {1}, $fcsr0
                st.w  {1}, {0}, 32*32
                movcf2gr {1}, $fcc0
                st.b  {1}, {0}, 32*32+4
                movcf2gr {1}, $fcc1
                st.b  {1}, {0}, 32*32+5
                movcf2gr {1}, $fcc2
                st.b  {1}, {0}, 32*32+6
                movcf2gr {1}, $fcc3
                st.b  {1}, {0}, 32*32+7
                movcf2gr {1}, $fcc4
                st.b  {1}, {0}, 32*32+8
                movcf2gr {1}, $fcc5
                st.b  {1}, {0}, 32*32+9
                movcf2gr {1}, $fcc6
                st.b  {1}, {0}, 32*32+10
                movcf2gr {1}, $fcc7
                st.b  {1}, {0}, 32*32+11
            ",
            in(reg) self,
            inout(reg) _t
            );
        }
    }

    fn restore_registers(&mut self) {
        unsafe {
            let mut _t: usize = 1; // as long as not x0
            core::arch::asm!("
                xvld  $xr0, {0},  0*32
                xvld  $xr1, {0},  1*32
                xvld  $xr2, {0},  2*32
                xvld  $xr3, {0},  3*32
                xvld  $xr4, {0},  4*32
                xvld  $xr5, {0},  5*32
                xvld  $xr6, {0},  6*32
                xvld  $xr7, {0},  7*32
                xvld  $xr8, {0},  8*32
                xvld  $xr9, {0},  9*32
                xvld $xr10, {0}, 10*32
                xvld $xr11, {0}, 11*32
                xvld $xr12, {0}, 12*32
                xvld $xr13, {0}, 13*32
                xvld $xr14, {0}, 14*32
                xvld $xr15, {0}, 15*32
                xvld $xr16, {0}, 16*32
                xvld $xr17, {0}, 17*32
                xvld $xr18, {0}, 18*32
                xvld $xr19, {0}, 19*32
                xvld $xr20, {0}, 20*32
                xvld $xr21, {0}, 21*32
                xvld $xr22, {0}, 22*32
                xvld $xr23, {0}, 23*32
                xvld $xr24, {0}, 24*32
                xvld $xr25, {0}, 25*32
                xvld $xr26, {0}, 26*32
                xvld $xr27, {0}, 27*32
                xvld $xr28, {0}, 28*32
                xvld $xr29, {0}, 29*32
                xvld $xr30, {0}, 30*32
                xvld $xr31, {0}, 31*32
                ld.w  {1}, {0}, 32*32
                movgr2fcsr $fcsr0, {1}
                ld.bu {1}, {0}, 32*32+4
                movgr2cf $fcc0, {1}
                ld.bu {1}, {0}, 32*32+5
                movgr2cf $fcc1, {1}
                ld.bu {1}, {0}, 32*32+6
                movgr2cf $fcc2, {1}
                ld.bu {1}, {0}, 32*32+7
                movgr2cf $fcc3, {1}
                ld.bu {1}, {0}, 32*32+8
                movgr2cf $fcc4, {1}
                ld.bu {1}, {0}, 32*32+9
                movgr2cf $fcc5, {1}
                ld.bu {1}, {0}, 32*32+10
                movgr2cf $fcc6, {1}
                ld.bu {1}, {0}, 32*32+11
                movgr2cf $fcc7, {1}
            ",
            in(reg) self,
            inout(reg) _t
            );
        }
    }

    /// 首次用户 FPD/SXD/ASXD 的同步处理。完整的零/继承现场必须先加载，
    /// 再允许原指令重试，避免把前一个任务的向量高位暴露给新任务。
    fn activate_first_use(&mut self) {
        assert_eq!(
            self.initialized, 0,
            "extension-unavailable trap for an initialized LoongArch context"
        );
        assert_eq!(
            self.need_restore, 0,
            "uninitialized LoongArch context unexpectedly needs restore"
        );
        let last_euen = set_user_extensions(true);
        self.restore_registers();
        self.initialized = 1;
        // 即便 trap 尾立刻抢占，switch-out 也必须保存这份已归属本任务的现场。
        self.need_save = 1;
        // trap handler 仍在 PLV0 执行；保持扩展关闭。下一次 trap_return
        // 的 restore() 才为这个已经初始化的用户任务重新开启。
        write_euen(last_euen);
    }
}

/// 单次 CSR 写配置 FPE/SXE/ASXE，并返回修改前的完整 EUEN。
#[inline]
fn set_user_extensions(enable: bool) -> usize {
    let old = register::euen::read().raw();
    let new = if enable {
        old | USER_EXT_MASK
    } else {
        old & !USER_EXT_MASK
    };
    if new != old {
        write_euen(new);
    }
    old
}

#[inline]
fn write_euen(value: usize) {
    unsafe {
        asm!(
            "csrwr {value}, 0x2",
            value = inout(reg) value => _,
            options(nostack)
        );
    }
}

impl KernelContext {
    fn new() -> Self {
        Self {
            sp: 0,
            ra: 0,
            s: [0usize; 9],
            fp: 0,
            tp: 0,
        }
    }
}

pub fn init() {
    assert_save_register_support();
    assert_user_extension_support();
    publish_trap_stack_state();
    set_kernel_trap_entry();
}

/// The naked entry uses SAVE0..SAVE7 (CSR 0x30..0x37).  LoongArch exposes
/// their implemented count through PRCFG1.SAVENum; accessing beyond that
/// count is architecturally not a usable scratch register.
fn assert_save_register_support() {
    let prcfg1: usize;
    unsafe {
        asm!(
            "csrrd {prcfg1}, 0x21",
            prcfg1 = lateout(reg) prcfg1,
            options(nostack, nomem),
        );
    }
    let save_registers = prcfg1 & 0xf;
    assert!(
        save_registers >= REQUIRED_SAVE_REGISTERS,
        "LoongArch trap entry needs SAVE0..SAVE7, PRCFG1.SAVENum={}",
        save_registers,
    );
}

/// Publish all per-CPU addresses consumed by the naked trap entry before
/// making that entry reachable through EENTRY.
///
/// KSave CSRs are CPU-local, so the assembly can recover even while `$tp`
/// still contains a userspace TLS value.  The ordinary entry is installed
/// only after every field and the idle state have been written.
fn publish_trap_stack_state() {
    assert!(
        !unsafe { Instruction::is_interrupt_enabled() },
        "LoongArch trap entry must be installed with interrupts disabled"
    );
    let cpu = Instruction::get_tp();
    let (stack_low, stack_high) = crate::entry::boot_stack_bounds(cpu)
        .expect("LoongArch CPU id exceeds the boot-stack table");
    let (emergency_low, emergency_high) = crate::entry::emergency_trap_stack_bounds(cpu)
        .expect("LoongArch CPU id exceeds the emergency-stack table");
    let current_sp: usize;
    unsafe {
        asm!("move {sp}, $sp", sp = lateout(reg) current_sp, options(nomem));
    }
    assert_eq!(
        current_sp & 0xf,
        0,
        "LoongArch kernel stack is not 16-byte aligned"
    );
    assert!(
        current_sp >= stack_low + KERNEL_TRAP_FRAME_SIZE && current_sp <= stack_high,
        "LoongArch kernel SP is outside its per-CPU boot stack"
    );
    assert_eq!(
        emergency_low & (crate::entry::EMERGENCY_TRAP_STACK_SIZE - 1),
        0,
        "LoongArch emergency trap stack is not page aligned"
    );
    assert_eq!(
        emergency_high - emergency_low,
        crate::entry::EMERGENCY_TRAP_STACK_SIZE,
        "LoongArch emergency trap stack has the wrong size"
    );
    assert!(
        stack_high <= emergency_low || emergency_high <= stack_low,
        "LoongArch normal and emergency trap stacks overlap"
    );

    let mut low = stack_low;
    let mut high = stack_high;
    let mut emergency_top = emergency_high;
    unsafe {
        asm!(
            "csrwr {low}, 0x33",
            "csrwr {high}, 0x34",
            "csrwr {emergency_top}, 0x35",
            "csrwr $zero, 0x31",
            "csrwr $zero, 0x32",
            "csrwr $zero, 0x36",
            "csrwr $zero, 0x37",
            "dbar 0",
            low = inout(reg) low => _,
            high = inout(reg) high => _,
            emergency_top = inout(reg) emergency_top => _,
            options(nostack),
        );
    }
}

/// 当前上下文格式统一保存完整 256-bit LASX 寄存器，因此启动时必须
/// 明确验证每个在线 CPU 都具备 FP、LSX 与 LASX。若未来要支持只具备
/// FP/LSX 的硬件，应实现按 CPUCFG 能力分层的 64/128/256-bit 保存格式；
/// 不能让内核在第一次 `xvld/xvst` 时才以非法指令随机崩溃。
fn assert_user_extension_support() {
    let index = 2usize;
    let features: usize;
    unsafe {
        asm!(
            "cpucfg {features}, {index}",
            features = out(reg) features,
            index = in(reg) index,
            options(nostack, nomem)
        );
    }
    let required = CPUCFG2_FP | CPUCFG2_LSX | CPUCFG2_LASX;
    assert_eq!(
        features & required,
        required,
        "LoongArch CPU lacks required FP/LSX/LASX support: CPUCFG.2={:#x}",
        features,
    );
}

/// Install the single ordinary-exception entry used for both PLV3 and PLV0.
///
/// `__trap_common` reads PRMD.PPLV before touching the interrupted register
/// set and dispatches to the existing user/kernel save paths.  Unlike the old
/// scheme, this is initialization state rather than per-trap mutable state.
pub fn set_kernel_trap_entry() {
    unsafe extern "C" {
        fn __trap_common();
    }
    // VS belongs to the same routing state as EENTRY.  With interrupts still
    // disabled, publish the mode first and the new entry address last.
    register::ecfg::set_vs(0);
    register::eentry::set_eentry(__trap_common as usize);
}

/// Compatibility alias for the architecture-neutral HAL surface.
///
/// LoongArch no longer has a distinct user EENTRY.  Hot paths must not call
/// this function; `init()` installs the fixed common entry once.
pub fn set_user_trap_entry() {
    set_kernel_trap_entry();
}

fn set_user_rw_trap_entry() {
    unsafe extern "C" {
        fn __user_rw_trap_vector();
    }
    register::eentry::set_eentry(__user_rw_trap_vector as usize);
    register::ecfg::set_vs(1);
}

/// 诊断构建在进入普通 Rust trap 分发前抓取 LA 原始异常现场。
/// 返回 (ESTAT, BADV, BADI, ERA)，不改变任何 CSR。
#[inline]
pub fn diag_trap_snapshot() -> (usize, usize, usize, usize) {
    (
        register::estat::read().raw(),
        register::badv::read().raw(),
        register::badi::read().inst() as usize,
        register::era::read().raw(),
    )
}

pub unsafe fn try_read_user(uaddr: *const u8) -> Result<(), TrapType> {
    const LOAD_PAGE_FAULT: usize = 1;
    // EENTRY 与 ECFG.VS 必须作为一个不可被异步中断观察到的整体切换。
    // 同步的用户访存异常不受 CRMD.IE 影响，仍会进入下面的专用探针向量；
    // timer/IPI 则被延迟到恢复原向量以后，避免它们落入探针入口而跳过内核指令。
    let _irq_guard = crate::util::sie_guard::SieGuard::new();
    let mut is_ok: usize = ((uaddr as usize) & !(Constant::PAGE_SIZE - 1)) | 1;
    let ecode: usize;
    let old_eentry = register::eentry::read();
    let old_ecfg = register::ecfg::read();
    let _prmd: usize;
    set_user_rw_trap_entry();
    asm!(
        "
        .equ PRMD,  0x1
        csrrd {0}, PRMD
        ld.bu $zero, $a0, 0
        csrwr {0}, PRMD
        ",
        out(reg) _prmd,
        inlateout("$a0") is_ok,
        out("$a1") ecode,
        options(nostack, preserves_flags)
    );
    register::eentry::set_eentry(old_eentry.eentry());
    register::ecfg::set_vs(old_ecfg.vs());

    if is_ok == 0 {
        if ecode == LOAD_PAGE_FAULT {
            return Err(TrapType::LoadPageFault(uaddr as usize));
        } else {
            return Err(TrapType::Other);
        }
    }

    Ok(())
}

pub unsafe fn try_write_user(uaddr: *const u8) -> Result<(), TrapType> {
    const LOAD_PAGE_FAULT: usize = 1;
    const WRITE_PAGE_FAULT: usize = 2;
    const PAGE_MODIFY_FAULT: usize = 4;
    // 与 try_read_user 相同：禁止 timer/IPI 看见半切换的 EENTRY/VS 组合。
    let _irq_guard = crate::util::sie_guard::SieGuard::new();
    let mut is_ok: usize = uaddr as usize;
    let ecode: usize;
    let old_eentry = register::eentry::read();
    let old_ecfg = register::ecfg::read();
    let _prmd: usize;
    set_user_rw_trap_entry();
    asm!(
        "
        .equ PRMD,  0x1
        csrrd {0}, PRMD
        ld.b $a1, $a0, 0
        st.b $a1, $a0, 0
        csrwr {0}, PRMD
        ",
        out(reg) _prmd,
        inlateout("$a0") is_ok,
        out("$a1") ecode,
        options(nostack, preserves_flags)
    );

    register::eentry::set_eentry(old_eentry.eentry());
    register::ecfg::set_lie(old_ecfg.lie());
    register::ecfg::set_vs(old_ecfg.vs());

    if is_ok == 0 {
        if ecode == LOAD_PAGE_FAULT {
            return Err(TrapType::LoadPageFault(uaddr as usize));
        } else if ecode == WRITE_PAGE_FAULT || ecode == PAGE_MODIFY_FAULT {
            return Err(TrapType::StorePageFault(uaddr as usize));
        } else {
            return Err(TrapType::Other);
        }
    }

    Ok(())
}

fn get_trap_type() -> TrapType {
    let estat = register::estat::read();
    let badv = register::badv::read().raw();
    let ecode = estat.ecode();
    if matches!(ecode, ECODE_FPD | ECODE_SXD | ECODE_ASXD) {
        // 禁用异常只允许作为用户任务的首次使用闸门。若内核触发，
        // 返回 Other 让 kernel_trap_handler panic，不能 Processed 后
        // 原地重试并把内核 Bug 伪装成可恢复事件。
        if register::prmd::read().pplv() != register::CpuMode::Ring3 as usize {
            log::error!(
                "kernel extension-disabled trap: ecode={:#x} era={:#x} badi={:#x}",
                ecode,
                register::era::read().raw(),
                register::badi::read().inst(),
            );
            return TrapType::Other;
        }
        return TrapType::Processed;
    }
    match estat.cause() {
        Trap::Exception(Exception::Breakpoint) => TrapType::Breakpoint,
        Trap::Exception(Exception::Syscall) => TrapType::Syscall,
        Trap::Exception(Exception::LoadPageFault) => TrapType::LoadPageFault(badv),
        Trap::Exception(Exception::StorePageFault) => TrapType::StorePageFault(badv),
        Trap::Exception(Exception::FetchPageFault) => TrapType::InstructionPageFault(badv),
        // LoongArch reports present-but-disallowed leaves with distinct
        // exceptions.  Feed them into the same locked VM fault path as the
        // corresponding not-present faults; that path performs the
        // authoritative VMA/PTE permission check and delivers SIGSEGV on a
        // genuine protection violation.  Leaving these as `Other` turned an
        // ordinary userspace permission fault into a kernel panic on LA.
        Trap::Exception(Exception::PageNonReadableFault) => TrapType::LoadPageFault(badv),
        Trap::Exception(Exception::PageNonExecutableFault) => {
            TrapType::InstructionPageFault(badv)
        }
        // Linux/LoongArch treats PPI like the other page-protection
        // exceptions and lets the VM fault handler decide whether the VMA is
        // accessible.  The architecture does not encode load/store/fetch in
        // this exception, so use the read/protection path (the same default as
        // Linux) rather than escalating a userspace access to `Other`.
        Trap::Exception(Exception::PagePrivilegeIllegal) => TrapType::LoadPageFault(badv),
        // The shared trap layer already implements Linux-style SIGILL
        // delivery.  Wire both LA illegal-instruction classes to it instead
        // of falling through to the fatal unknown-trap path.
        Trap::Exception(Exception::InstructionNotExist)
        | Trap::Exception(Exception::InstructionPrivilegeIllegal) => {
            TrapType::IllegalInstruction(register::badi::read().inst() as usize)
        }
        // ALE 是用户地址本身非法/不满足访问约束，不是内核无法识别的陷阱。
        // 统一送入用户缺页失败路径，由任务收到 SIGSEGV；若它来自内核态，
        // kernel_trap_handler 仍会因无法修复该地址而 panic，不会吞掉内核错误。
        Trap::Exception(Exception::MemoryAccessAddressError) => TrapType::LoadPageFault(badv),
        Trap::Interrupt(Interrupt::Timer) => TrapType::Timer,
        // ★ IPI(核间中断):SMP 下其它核发来的重调度 kick。映射为 SoftwareInterrupt，
        //   交由 trap 分发的 SoftwareInterrupt 分支清挂起位（clear_software_interrupt）并
        //   handle_ipi；否则落入下方 catch-all 被当作 Other 直接 panic —— 这正是单核能跑、
        //   SMP 一启动核间互发 IPI 即崩的根因。
        Trap::Interrupt(Interrupt::IPI) => TrapType::SoftwareInterrupt,
        Trap::Interrupt(Interrupt::HWI0)
        | Trap::Interrupt(Interrupt::HWI1)
        | Trap::Interrupt(Interrupt::HWI2)
        | Trap::Interrupt(Interrupt::HWI3)
        | Trap::Interrupt(Interrupt::HWI4)
        | Trap::Interrupt(Interrupt::HWI5)
        | Trap::Interrupt(Interrupt::HWI6)
        | Trap::Interrupt(Interrupt::HWI7) => TrapType::ExternalInterrupt,
        // PTE dirty/COW 的判定必须在 os 的 vm_space 锁内完成。旧实现直接从
        // 当前 PGDL 构造页表并做无锁 PTE RMW，会与另一核的 fork W→RO/PPN
        // 替换互相覆盖，重新放出 writable stale mapping。
        Trap::Exception(Exception::PageModifyFault) => TrapType::StorePageFault(badv),
        _ => {
            log::error!(
                "TrapType::Other cause: {:?} badv: {:#x} badi: {:#x} era: {:#x}",
                estat.cause(),
                badv,
                register::badi::read().inst(),
                register::era::read().raw()
            );
            TrapType::Other
        }
    }
}

pub fn restore(cx: &mut TrapContext) {
    unsafe extern "C" {
        fn __restore(cx: usize);
    }
    unsafe {
        __restore(cx as *mut _ as _);
    }
}
