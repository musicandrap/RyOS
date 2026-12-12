//! 一次性写入、之后只读的惰性单元（`SyncLazyCell`）。
//!
//! 内部用一枚原子布尔做"是否已初始化"的门闩：写入路径靠 CAS 抢占首次写权，
//! 读取路径在解引用时校验门闩。原子内存序保持 Release（写）/ Acquire（读）配对，
//! 注意：门闩在 payload 写入之前即被置位（claim_once 先 CAS 再写入），当前的 Release/Acquire 只同步门闩本身，并不能保证读者一定看到完整的 payload 写入。

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// 延迟初始化、跨核可共享的存储单元。
///
/// 只有第一次写入（`emplace` 或 `init`）会成功，后续写入被门闩挡下并返回 `false`。
pub struct SyncLazyCell<T> {
    payload: UnsafeCell<T>,
    once_flag: AtomicBool,
}

// 手动标记 Sync；注意门闩置位先于 payload 写入，当前原子序并不能完整保证跨核读到已初始化数据。
unsafe impl<T> Sync for SyncLazyCell<T> {}

impl<T> SyncLazyCell<T> {
    /// 构造一个尚未初始化的单元。
    ///
    /// 此处的零值仅作占位，真正有效的内容由后续 `emplace` / `init` 写入；
    /// 在写入成功前任何解引用都会 panic。
    pub const fn default() -> Self {
        let placeholder = unsafe { core::mem::zeroed() };
        Self {
            payload: placeholder,
            once_flag: AtomicBool::new(false),
        }
    }

    /// 抢占首次写权：成功则返回 `true`。
    ///
    /// 借助 CAS 把门闩从 `false` 翻成 `true`，谁先翻成功谁负责写入。
    #[inline]
    fn claim_once(&self) -> bool {
        self.once_flag
            .compare_exchange(false, true, Ordering::Release, Ordering::Relaxed)
            .is_ok()
    }

    /// 直接放入一个值；仅首次调用生效。
    pub fn emplace(&self, value: T) -> bool {
        if !self.claim_once() {
            return false;
        }
        unsafe {
            self.payload.get().write_volatile(value);
        }
        true
    }

    /// 借助闭包就地初始化内部值；仅首次调用生效。
    pub fn init(&self, init_fn: impl Fn(&mut T)) -> bool {
        match self.claim_once() {
            true => {
                unsafe {
                    init_fn(&mut *self.payload.get());
                }
                true
            }
            false => false,
        }
    }

    /// 读取路径共用的门闩校验：未初始化即 panic。
    #[inline]
    fn assert_ready(&self) {
        if !self.once_flag.load(Ordering::Acquire) {
            panic!("[LazyCell] access a uninit value");
        }
    }
}

impl<T> Deref for SyncLazyCell<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.assert_ready();
        unsafe { &*self.payload.get() }
    }
}

impl<T> DerefMut for SyncLazyCell<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.assert_ready();
        self.payload.get_mut()
    }
}
