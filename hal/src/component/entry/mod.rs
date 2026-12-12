// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/entry/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
// Declare the _main_for_arch exists.

use core::{arch::global_asm, sync::atomic::AtomicUsize};

use super::constant::{Constant, ConstantsHal};
unsafe extern "Rust" {
    pub(crate) unsafe fn _main_for_arch(id: usize, first: bool) -> bool;
}

/// Boot Stack Size.
/// TODO: reduce the boot stack size. Map stack in boot step.
pub const BOOT_STACK_SIZE: usize = Constant::KERNEL_STACK_SIZE;
pub const MAX_PROCESSORS: usize = crate::board::MAX_PROCESSORS;
#[cfg(target_arch = "loongarch64")]
pub(crate) const EMERGENCY_TRAP_STACK_SIZE: usize = 4096;

/// CINPHAL Is Not Poly Hardware Abstraction Layer
const BANNER: &str = r" ________  ___  ________   ________  ___  ___  ________  ___          
|\   ____\|\  \|\   ___  \|\   __  \|\  \|\  \|\   __  \|\  \         
\ \  \___|\ \  \ \  \\ \  \ \  \|\  \ \  \\\  \ \  \|\  \ \  \        
 \ \  \    \ \  \ \  \\ \  \ \   ____\ \   __  \ \   __  \ \  \       
  \ \  \____\ \  \ \  \\ \  \ \  \___|\ \  \ \  \ \  \ \  \ \  \____  
   \ \_______\ \__\ \__\\ \__\ \__\    \ \__\ \__\ \__\ \__\ \_______\
    \|_______|\|__|\|__| \|__|\|__|     \|__|\|__|\|__|\|__|\|_______|";

/// Boot Stack. Per-hart size is [BOOT_STACK_SIZE]; total size is MAX_PROCESSORS * BOOT_STACK_SIZE.
#[unsafe(link_section = ".bss.stack")]
pub(crate) static mut BOOT_STACK: [u8; MAX_PROCESSORS * BOOT_STACK_SIZE] =
    [0; MAX_PROCESSORS * BOOT_STACK_SIZE];

/// LoongArch ordinary-exception entry cannot rely on the interrupted kernel
/// stack: a corrupt/overflowed SP would fault again while the prologue is
/// saving registers.  Keep one physically direct-mapped, page-aligned fatal
/// stack per CPU.  It is used only to print a bounded raw diagnostic and power
/// the machine off; normal traps never touch it.
#[cfg(target_arch = "loongarch64")]
#[repr(C, align(4096))]
struct EmergencyTrapStacks([u8; MAX_PROCESSORS * EMERGENCY_TRAP_STACK_SIZE]);

#[cfg(target_arch = "loongarch64")]
#[unsafe(link_section = ".bss.emergency_trap_stack")]
static mut EMERGENCY_TRAP_STACKS: EmergencyTrapStacks =
    EmergencyTrapStacks([0; MAX_PROCESSORS * EMERGENCY_TRAP_STACK_SIZE]);

#[cfg(target_arch = "loongarch64")]
pub(crate) fn boot_stack_bounds(cpu: usize) -> Option<(usize, usize)> {
    if cpu >= MAX_PROCESSORS {
        return None;
    }
    let base = core::ptr::addr_of!(BOOT_STACK).cast::<u8>() as usize;
    let low = base.checked_add(cpu.checked_mul(BOOT_STACK_SIZE)?)?;
    Some((low, low.checked_add(BOOT_STACK_SIZE)?))
}

#[cfg(target_arch = "loongarch64")]
pub(crate) fn emergency_trap_stack_bounds(cpu: usize) -> Option<(usize, usize)> {
    if cpu >= MAX_PROCESSORS {
        return None;
    }
    let base = core::ptr::addr_of!(EMERGENCY_TRAP_STACKS).cast::<u8>() as usize;
    let low = base.checked_add(cpu.checked_mul(EMERGENCY_TRAP_STACK_SIZE)?)?;
    Some((low, low.checked_add(EMERGENCY_TRAP_STACK_SIZE)?))
}

#[unsafe(link_section = ".data")] // store in data section, to avoid clear_bss() changing it
pub(crate) static RUNNING_PROCESSOR: AtomicUsize = AtomicUsize::new(0);

// ★[决赛 -m 8G] 固件递交的 boot DTB【物理地址】。riscv64: OpenSBI 经 a1 传入,BSP 在 rust_main
//   捕获(副核经 hart_start opaque=0 进入,不覆写)。loongarch64 直启无寄存器约定,恒 0,由 os 侧
//   按 qemu virt 固定落点 PA 0x10_0000 探测。0 = 未提供。
#[unsafe(link_section = ".data")]
pub(crate) static BOOT_DTB_PA: AtomicUsize = AtomicUsize::new(0);

/// 固件递交的 boot DTB 物理地址(0=未提供)。用于按 -m 实测内存大小/在线核数。
pub fn boot_dtb_pa() -> usize {
    BOOT_DTB_PA.load(core::sync::atomic::Ordering::Acquire)
}

/// clear BSS segment
fn clear_bss() {
    unsafe extern "C" {
        fn sbss();
        fn ebss();
    }
    let sbss = sbss as usize;
    let ebss = ebss as usize;
    unsafe {
        let mem = core::slice::from_raw_parts_mut(sbss as *mut u8, ebss as usize - sbss as usize);
        mem.fill(0);
    }
}

#[linkage = "weak"]
#[unsafe(export_name = "_main_for_arch")]
unsafe extern "C" fn default_main(_id: usize, _first: bool) -> bool {
    false
}

#[macro_export]
macro_rules! define_entry {
    ($main_fn: ident) => {
        #[unsafe(export_name = "_main_for_arch")]
        fn hal_defined_main(id: usize, first: bool) -> bool {
            $main_fn(id, first)
        }
    };
}

#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused)]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;

#[cfg(target_arch = "loongarch64")]
pub use loongarch64::*;
