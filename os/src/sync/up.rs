//! 单处理器内部可变性封装：在确保不存在并发访问的前提下，
//! 免去显式 `unsafe` 即可拿到内部数据的可变借用。

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};

/// 把一份静态数据藏进 `UnsafeCell`，对外提供无需 `unsafe` 的访问入口。
///
/// 前提：仅在单处理器（无真正并发）的场合使用本类型。
/// 想要可变借用时，走 `exclusive_access`。
pub struct UPSafeCell<T> {
    /// 真正被托管的数据
    inner: UnsafeCell<T>,
}

impl<T> UPSafeCell<T> {
    /// 运行时构造。调用方有责任保证该实例只在单处理器环境下被触及。
    pub fn new(payload: T) -> Self {
        UPSafeCell {
            inner: UnsafeCell::new(payload),
        }
    }

    /// 同 `new`，但可在 const 上下文（如 `static` 初始化）中调用。
    pub const fn const_new(payload: T) -> Self {
        UPSafeCell {
            inner: UnsafeCell::new(payload),
        }
    }

    /// 返回内部数据的可变引用（单核假设下独占成立）。
    pub fn exclusive_access(&self) -> &mut T {
        unsafe { &mut *self.inner.get() }
    }

    /// 返回内部数据的不可变引用。
    pub fn get_ref(&self) -> &T {
        unsafe { &*self.inner.get() }
    }

    /// 暴露指向内部数据的裸指针。
    pub fn get(&self) -> *mut T {
        self.inner.get()
    }
}

// 单核语义下不存在数据竞争，故手动标记可跨线程共享。
unsafe impl<T> Sync for UPSafeCell<T> {}
// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/sync/up.rs

impl<T> Deref for UPSafeCell<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.get_ref()
    }
}

impl<T> DerefMut for UPSafeCell<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.exclusive_access()
    }
}
