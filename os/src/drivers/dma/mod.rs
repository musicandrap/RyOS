//! Per-architecture VirtIO DMA HAL.
//!
//! Each supported ISA supplies its own `virtio_drivers::Hal` implementation;
//! the matching backend is selected at compile time and its items are
//! re-exported here so callers see a single `VirtioHal` regardless of target.

#[cfg(target_arch = "riscv64")]
mod riscv64;
#[cfg(target_arch = "riscv64")]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;
#[cfg(target_arch = "loongarch64")]
pub use loongarch64::*;

/// Zero-sized marker the VirtIO driver crate parameterizes its HAL over.
pub struct VirtioHal;
