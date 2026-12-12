//! /proc/meminfo 内容生成
//! ★[决赛·CAgent] 去假数据:原为硬编码 15.5G 常量(思路参考 phoenix/Chronix),busybox free/top
//!   读到的总量与 -m 8G 实际不符。现改为每次 read 实时统计——
//!   MemTotal 取帧分配器 init 时的 FDT 实测总帧数;MemFree = 全局帧池剩余 + 各核帧缓存暂存;
//!   Cached 取 FilePageCache 全局页计数(PAGE_RECLAIM);MemAvailable ≈ MemFree + Cached
//!   (页缓存干净页可回收,Linux 同义近似)。无交换分区,Swap 系列为 0;单位后缀按
//!   Linux 规范为 " kB"。

use alloc::format;
use alloc::string::String;

use hal::constant::{Constant, ConstantsHal};

use crate::fs::tmpfs::inode::InodeContent;

/// /proc/meminfo(动态内容:每次 read 调 serialize() 时实时统计,同 netinfo 模式)
pub struct MemInfo;

impl MemInfo {
    pub const fn new() -> Self {
        Self
    }
}

impl InodeContent for MemInfo {
    fn serialize(&self) -> String {
        const PAGE_KB: usize = Constant::PAGE_SIZE / 1024;
        let total_kb = crate::mm::allocator::total_frames() * PAGE_KB;
        let free_kb = (crate::mm::allocator::remaining_frames()
            + crate::mm::allocator::percpu_cache_total())
            * PAGE_KB;
        let free_kb = free_kb.min(total_kb);
        let cached_kb = crate::fs::page::reclaim::PAGE_RECLAIM.total_pages() * PAGE_KB;
        let avail_kb = (free_kb + cached_kb).min(total_kb);
        let mut out = String::new();
        out += &format!("MemTotal:       {:8} kB\n", total_kb);
        out += &format!("MemFree:        {:8} kB\n", free_kb);
        out += &format!("MemAvailable:   {:8} kB\n", avail_kb);
        out += &format!("Buffers:        {:8} kB\n", 0);
        out += &format!("Cached:         {:8} kB\n", cached_kb);
        out += &format!("SwapCached:     {:8} kB\n", 0);
        out += &format!("SwapTotal:      {:8} kB\n", 0);
        out += &format!("SwapFree:       {:8} kB\n", 0);
        out += &format!("Shmem:          {:8} kB\n", 0);
        out += &format!("Slab:           {:8} kB\n", 0);
        out
    }
}
