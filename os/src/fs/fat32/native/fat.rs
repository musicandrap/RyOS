//! FAT 表访问 + 簇分配器。
//!
//! FAT 表是 FAT 文件系统的"块位图等价物"——一张全局链表(簇→下一簇),每个文件的
//! 分配/释放/跟链都要碰它。读类操作(read_entry/follow_chain)不持分配器锁——块缓存
//! 自带分片锁、且 FAT 写经 modify_block RMW 保留高 4 位;只有 alloc/free/truncate
//! 这类"挑空闲簇 + 改 next_free/free_count"才在 FatAllocator 锁内进行(全局串行点)。

use alloc::vec::Vec;

use super::bpb::Bpb;
use crate::devices::BlockDevice;
use crate::fs::ext4_native::native::block_cache::BlockCache;

/// FAT32 表项掩码（高 4 位保留，不属簇号）。
pub const FAT32_MASK: u32 = 0x0FFF_FFFF;
/// 链尾标记（>= 此值即 EOC）。
pub const EOC: u32 = 0x0FFF_FFF8;
/// 坏簇标记。
pub const BAD_CLUSTER: u32 = 0x0FFF_FFF7;
/// 空闲簇。
pub const FREE_CLUSTER: u32 = 0x0000_0000;

/// 读簇 cl 的 FAT 表项（已掩去高 4 位）。不持分配器锁。
pub fn read_entry(bdev: &dyn BlockDevice, cache: &BlockCache, bpb: &Bpb, cl: u32) -> u32 {
    let (sector, off) = bpb.fat_entry_sector_off(cl);
    let data = cache.read_block(bdev, sector);
    let raw = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
    raw & FAT32_MASK
}

/// 写簇 cl 的 FAT 表项 = val（保留高 4 位），镜像到全部 num_fats 份 FAT。不持分配器锁。
pub fn write_entry(bdev: &dyn BlockDevice, cache: &BlockCache, bpb: &Bpb, cl: u32, val: u32) {
    let byte = cl as u64 * 4;
    let sec_in_fat = byte / bpb.bytes_per_sector as u64;
    let off = (byte % bpb.bytes_per_sector as u64) as usize;
    for f in 0..bpb.num_fats as u64 {
        let sector = bpb.fat_start_sector as u64 + f * bpb.fat_size_32 as u64 + sec_in_fat;
        cache.modify_block(bdev, sector, |buf| {
            let old = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            let merged = (old & !FAT32_MASK) | (val & FAT32_MASK);
            let b = merged.to_le_bytes();
            buf[off..off + 4].copy_from_slice(&b);
        });
    }
}

/// 跟随簇链：从 start 开始返回完整簇序列（含 start，不含 EOC 标记本身）。
/// 以 total_clusters+2 为上界防御坏 FAT 的环。不持分配器锁。
pub fn follow_chain(bdev: &dyn BlockDevice, cache: &BlockCache, bpb: &Bpb, start: u32) -> Vec<u32> {
    let mut chain = Vec::new();
    let mut cur = start;
    let bound = bpb.total_clusters as usize + 2;
    while cur >= 2 && cur < EOC && cur != BAD_CLUSTER && chain.len() < bound {
        chain.push(cur);
        cur = read_entry(bdev, cache, bpb, cur);
    }
    chain
}

/// 取簇链中第 n 个簇（n 从 0 计，n=0 即 start）。越界返回 None。不持分配器锁。
/// 比 follow_chain 省内存：只走到第 n 步。
pub fn nth_cluster(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    start: u32,
    n: usize,
) -> Option<u32> {
    let mut cur = start;
    let mut i = 0;
    let bound = bpb.total_clusters as usize + 2;
    while cur >= 2 && cur < EOC && cur != BAD_CLUSTER {
        if i == n {
            return Some(cur);
        }
        cur = read_entry(bdev, cache, bpb, cur);
        i += 1;
        if i > bound {
            break;
        }
    }
    None
}

/// 簇分配器：仅承载 FSInfo 的两个提示量。alloc/free/truncate 在持有本结构锁时调用。
pub struct FatAllocator {
    /// 下次分配的搜索起点（FSInfo @0x1EC）。
    pub next_free: u32,
    /// 空闲簇计数（FSInfo @0x1E8；0xFFFFFFFF=未知）。
    pub free_count: u32,
}

impl FatAllocator {
    pub fn new(next_free: u32, free_count: u32) -> Self {
        Self {
            next_free,
            free_count,
        }
    }

    /// 分配一个空闲簇：从 next_free 起扫描(回绕到 2),命中即标 EOC;若给了 prev 则把
    /// prev 的表项指向新簇(接到链尾)。返回新簇号。无空闲返回 None。
    /// 调用方须持有 FatAllocator 锁。
    pub fn alloc_cluster(
        &mut self,
        bdev: &dyn BlockDevice,
        cache: &BlockCache,
        bpb: &Bpb,
        prev: Option<u32>,
    ) -> Option<u32> {
        let total = bpb.total_clusters;
        if total == 0 {
            return None;
        }
        let start = if self.next_free < 2 || self.next_free > total + 1 {
            2
        } else {
            self.next_free
        };
        // 从 start 扫到末尾，再从 2 扫到 start-1（一圈）。
        let mut cl = start;
        let mut scanned = 0u32;
        let found = loop {
            if scanned > total {
                break None;
            }
            if read_entry(bdev, cache, bpb, cl) == FREE_CLUSTER {
                break Some(cl);
            }
            cl += 1;
            if cl > total + 1 {
                cl = 2;
            }
            scanned += 1;
        };
        let new_cl = found?;
        // 标记新簇为链尾，再把 prev 接上（顺序：先 EOC 再回链，避免中途崩溃产生悬挂链）。
        write_entry(bdev, cache, bpb, new_cl, EOC);
        if let Some(p) = prev {
            write_entry(bdev, cache, bpb, p, new_cl);
        }
        self.next_free = if new_cl + 1 > total + 1 {
            2
        } else {
            new_cl + 1
        };
        if self.free_count != 0xFFFF_FFFF && self.free_count > 0 {
            self.free_count -= 1;
        }
        Some(new_cl)
    }

    /// 释放从 start 起的整条簇链，返回释放簇数。调用方须持锁。
    pub fn free_chain(
        &mut self,
        bdev: &dyn BlockDevice,
        cache: &BlockCache,
        bpb: &Bpb,
        start: u32,
    ) -> u32 {
        if start < 2 {
            return 0;
        }
        let chain = follow_chain(bdev, cache, bpb, start);
        for &cl in &chain {
            write_entry(bdev, cache, bpb, cl, FREE_CLUSTER);
        }
        let n = chain.len() as u32;
        if self.free_count != 0xFFFF_FFFF {
            self.free_count = self.free_count.saturating_add(n);
        }
        if let Some(&first) = chain.first() {
            if first < self.next_free {
                self.next_free = first.max(2);
            }
        }
        n
    }

    /// 截断簇链，仅保留前 keep_clusters 个簇：保留簇的最后一个标 EOC，其余释放。
    /// keep_clusters==0 → 整链释放(返回的首簇应被调用方置 0)。返回释放簇数。调用方须持锁。
    pub fn truncate_chain(
        &mut self,
        bdev: &dyn BlockDevice,
        cache: &BlockCache,
        bpb: &Bpb,
        start: u32,
        keep_clusters: u32,
    ) -> u32 {
        if start < 2 {
            return 0;
        }
        let chain = follow_chain(bdev, cache, bpb, start);
        if keep_clusters as usize >= chain.len() {
            return 0;
        }
        // 保留 [0, keep)，释放 [keep, len)。
        if keep_clusters > 0 {
            let last_keep = chain[keep_clusters as usize - 1];
            write_entry(bdev, cache, bpb, last_keep, EOC);
        }
        let mut freed = 0u32;
        for &cl in &chain[keep_clusters as usize..] {
            write_entry(bdev, cache, bpb, cl, FREE_CLUSTER);
            freed += 1;
        }
        if self.free_count != 0xFFFF_FFFF {
            self.free_count = self.free_count.saturating_add(freed);
        }
        if let Some(&first_freed) = chain.get(keep_clusters as usize) {
            if first_freed < self.next_free {
                self.next_free = first_freed.max(2);
            }
        }
        freed
    }
}

/// 读 FSInfo 扇区,返回 (next_free, free_count)。校验签名,失败回退 (2, 0xFFFFFFFF)。
pub fn read_fsinfo(bdev: &dyn BlockDevice, cache: &BlockCache, bpb: &Bpb) -> (u32, u32) {
    if bpb.fs_info_sector == 0 || bpb.fs_info_sector == 0xFFFF {
        return (2, 0xFFFF_FFFF);
    }
    let data = cache.read_block(bdev, bpb.fs_info_sector as u64);
    let lead = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let trail = u32::from_le_bytes([data[0x1FC], data[0x1FD], data[0x1FE], data[0x1FF]]);
    if lead != 0x4161_5252 || trail != 0xAA55_0000 {
        return (2, 0xFFFF_FFFF);
    }
    let free_count = u32::from_le_bytes([data[0x1E8], data[0x1E9], data[0x1EA], data[0x1EB]]);
    let next_free = u32::from_le_bytes([data[0x1EC], data[0x1ED], data[0x1EE], data[0x1EF]]);
    let next_free = if next_free < 2 || next_free > bpb.total_clusters + 1 {
        2
    } else {
        next_free
    };
    (next_free, free_count)
}

/// 回写 FSInfo 的 free_count/next_free（best-effort；签名不符则跳过）。
pub fn write_fsinfo(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    next_free: u32,
    free_count: u32,
) {
    if bpb.fs_info_sector == 0 || bpb.fs_info_sector == 0xFFFF {
        return;
    }
    cache.modify_block(bdev, bpb.fs_info_sector as u64, |buf| {
        let lead = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if lead != 0x4161_5252 {
            return;
        }
        buf[0x1E8..0x1EC].copy_from_slice(&free_count.to_le_bytes());
        buf[0x1EC..0x1F0].copy_from_slice(&next_free.to_le_bytes());
    });
}
