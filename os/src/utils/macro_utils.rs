//! 宏工具集
//!
//! 收纳一些用于消除样板代码、批量展开的声明宏。

/// 为「内部状态被锁包裹」的结构体批量生成访问器。
///
/// 典型场景是这样的结构体：
/// ```ignore
/// struct XX { inner: SomeLock<XXInner> }
/// ```
/// 对传入的每个 `字段名 : 字段锁内类型`，宏会展开出一对方法：
/// - `with_<字段>`：拿只读引用进闭包；
/// - `with_mut_<字段>`：拿可变引用进闭包。
/// 两者都在闭包返回后立即释放锁。
#[macro_export]
// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/utils/macro_utils.rs
macro_rules! with_methods {
    ($($name:ident : $ty:ty),+) => {
        paste::paste! {
            $(
                pub fn [<with_ $name>]<T>(&self, f: impl FnOnce(&$ty) -> T) -> T {
                    f(&self.$name.lock())
                }
                pub fn [<with_mut_ $name>]<T>(&self, f: impl FnOnce(&mut $ty) -> T) -> T {
                    f(&mut self.$name.lock())
                }
            )+
        }
    };
}
