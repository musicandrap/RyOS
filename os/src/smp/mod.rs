//! SMP(对称多处理，Symmetric Multi-Processing)支撑模块。
//!
//! - [`ipi`]：用于跨核通信的处理器间中断(Inter-HartCpu Interrupt, IPI)处理。(仅 SMP)
//! - [`tlb`]：用于维护跨核 TLB 一致性的 TLB 击落(TLB Shootdown)。

#[cfg(feature = "smp")]
pub mod ipi;
pub mod tlb;
