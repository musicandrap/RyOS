//! 块设备相关驱动

mod mmc;
mod mmio_blk;
#[cfg(feature = "smp")]
mod multiflight;
mod pci_blk;

use core::sync::atomic::AtomicUsize;

pub use mmc::MMCBlock;
pub use mmio_blk::VirtIOMMIOBlock;
pub use pci_blk::VirtIOPCIBlock;

pub static BLK_ID: AtomicUsize = AtomicUsize::new(0);

/// 在当前核上把所有块引擎各推进一次。
///
/// 给内核里的同步自旋等待方（如 page cache 的 `wait_ready`）用：绑核 pump 只在
/// hart0 上跑，自旋方若恰好占着 hart0，pump 永远排不上队，轮询式块 I/O 会整体
/// 停摆。自旋方每轮自己推一把就绕开了这条依赖。
///
/// multiflight 引擎只在 smp 下编译，而调用方两种构建都要能编过，故此处包一层。
#[cfg(feature = "smp")]
pub fn drive_block_engines_once() {
    multiflight::drive_engines_once();
}

/// LA PCI completion IRQ 的 100 Hz 去重兜底；RV 继续完全依赖其 MMIO IRQ。
#[cfg(all(feature = "smp", target_arch = "loongarch64"))]
pub fn kick_block_engines_if_work() {
    multiflight::kick_engines_if_work();
}

/// 单核构建没有 multiflight 引擎（同步路径本就自己调 progress），空实现。
#[cfg(not(feature = "smp"))]
pub fn drive_block_engines_once() {}

/// 块 pump 的心跳计数，供自旋方判断 pump 是否还在被调度。
#[cfg(feature = "smp")]
pub fn block_pump_beats() -> usize {
    multiflight::pump_beats()
}

/// 单核构建没有 pump 任务，恒 0。
#[cfg(not(feature = "smp"))]
pub fn block_pump_beats() -> usize {
    0
}
