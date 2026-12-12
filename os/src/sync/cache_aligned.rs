//! 缓存行对齐包装器 `CacheAligned<T>`。
//!
//! 多核下大量 per-CPU 状态以 `[T; NR_CPUS]` 紧凑数组形式存放、各核以 `tp` 为索引各写各的槽。
//! 若 `T` 比缓存行小（如 `AtomicU64`=8B），相邻核的槽会落在同一条 64B 缓存行上，一核写入
//! 就让其它核的该行失效（false sharing / 缓存行弹跳），把"本该无争用的 per-CPU 写"退化成
//! 跨核同步开销。把每个槽用本包装器撑到独占一条缓存行即可消除这种伪共享。
//!
//! 用法：`static A: [CacheAligned<AtomicU64>; N] = [const { CacheAligned::new(AtomicU64::new(0)) }; N];`
//! 借助 `Deref`/`DerefMut`，`A[i].load(..)` 这类访问可直接透传到内部 `T`，调用点几乎无需改动。

use core::ops::{Deref, DerefMut};

/// 把 `T` 撑到独占一条 64 字节缓存行，消除 per-CPU 数组相邻槽之间的伪共享。
#[repr(align(64))]
pub struct CacheAligned<T>(pub T);

impl<T> CacheAligned<T> {
    /// 包装一个值（`const fn`，可用于 `static` 数组的常量初始化）。
    #[inline(always)]
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// 取出内部值（消费包装器）。
    #[inline(always)]
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for CacheAligned<T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for CacheAligned<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Default> Default for CacheAligned<T> {
    #[inline(always)]
    fn default() -> Self {
        Self(T::default())
    }
}
