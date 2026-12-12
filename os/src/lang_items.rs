//! Kernel panic handling: dump diagnostics then power down.

use core::{arch::asm, panic::PanicInfo};
use hal::addr::VirtAddr;
use hal::instruction::{Instruction, InstructionHal};
use hal::{
    addr::VirtAddrHal,
    constant::{Constant, ConstantsHal},
    println,
};
use log::*;

/// Entry invoked on an unrecoverable failure; never returns.
/// panic 进行中标志。用户态 stdout(Serial::write)看到它即静默丢弃输出——
/// 否则健康核上的 rustc/cargo 还在往同一个 UART 灌字节(走 Serial 自己那把锁,
/// 与内核 println 的锁不互斥),会把 panic 第一现场逐字节搅碎。
/// 2026-07-26 实测:活性看门狗好不容易抓到楔死核,panic 信息却被搅得没法读。
pub static PANIC_IN_PROGRESS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // ★先立旗:让所有核的用户 stdout 立刻闭嘴,第一现场只属于 panic 输出。
    PANIC_IN_PROGRESS.store(true, core::sync::atomic::Ordering::Release);
    // ★ SMP: 关异步控制台路径 + 同步全清 ring，保证崩溃信息不丢（非 SMP 下两者为 no-op）。
    // 这里的顺序是硬性要求：先切回同步输出，再把环形缓冲区里残留的字节冲刷干净。
    #[cfg(feature = "smp")]
    {
        hal::console::console_set_async(false);
        hal::console::console_flush();
    }

    #[cfg(feature = "diag")]
    crate::diag::freeze_and_dump();

    hal::util::backtrace();

    // 优先打印精确的源码位置；拿不到位置时退化为仅打印消息。
    match info.location() {
        Some(location) => error!(
            "[kernel] Panicked at {}:{} {}",
            location.file(),
            location.line(),
            info.message()
        ),
        None => error!("[kernel] Panicked: {}", info.message()),
    }

    unsafe { Instruction::shutdown(true) }
}
