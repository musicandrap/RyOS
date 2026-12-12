//! Synchronization and interior mutability primitives
pub mod up;

pub use up::UPSafeCell;

extern crate alloc;
/// safe cell type for uniprocessor systems
pub mod mutex;

/// 缓存行对齐包装器：消除 per-CPU 数组相邻槽的伪共享
pub mod cache_aligned;
pub use cache_aligned::CacheAligned;

pub mod lazy;

/// [SMP] 异步互斥量（CAS + waker，跨 await 安全）。多核下用于 TCP 连接缓冲等场景，单核不编译。
#[cfg(feature = "smp")]
pub mod async_mutex;
