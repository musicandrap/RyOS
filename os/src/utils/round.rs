//! 页地址向上/向下取整的便捷函数
#![allow(missing_docs)]

use crate::config::PAGE_SIZE;

/// 页内偏移掩码（低 12 位），等价于 PAGE_SIZE - 1。
pub const PAGE_MASK: usize = 0xFFF;

/// 判断 `offset` 是否恰好落在页边界上。
pub fn is_page_aligned(offset: usize) -> bool {
    offset % PAGE_SIZE == 0
}

/// 将 `offset` 向下对齐到所在页的起始地址（清除低 12 位）。
pub fn round_down_to_page(offset: usize) -> usize {
    offset & !PAGE_MASK
}

/// 将 `offset` 向上对齐到下一个页边界。
///
/// 先加满一页的偏移再向下取整，即可得到 ceil 语义。
pub fn round_up_to_page(offset: usize) -> usize {
    round_down_to_page(offset + PAGE_MASK)
}
