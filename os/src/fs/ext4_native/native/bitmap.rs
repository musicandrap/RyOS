//! ext4 Bitmap 管理 — inode/block 分配释放
//!
//! ★ 重写文件系统 Phase F3: bitmap 操作（彻底重写）
//!
//! 不可替代性（前因）:
//!   旧实现 alloc_inode/alloc_block 找到空闲位后**不置位**（分配但未标记），
//!   多核并发会重复分配同一 inode/block；且无 free_inode/free_block（永久泄漏）；
//!   group_desc 的 free 计数从不更新（过早 ENOSPC）。
//!   本重写: alloc_* 完成完整原子序列（查找+置位+减计数+回写 desc），
//!   新增 free_*（清位+加计数），全部经 BlockCache.modify_block 保证一致性。
//!
//! 锁约定:
//!   调用方必须持有对应 group 的 GroupBitmapLock（见 mod.rs），保证同 group
//!   的 alloc/free 互斥；不同 group 可并行（操作不同 bitmap 块）。
//!   BlockCache.modify_block 内部持 SpinSmpLock，锁内纯内存，不跨 await。

use super::block_cache::BlockCache;
use super::group_desc::{
    update_block_bitmap_metadata, update_inode_bitmap_metadata, Ext4GroupDescriptor,
};
use super::superblock::Ext4SuperBlock;
use core::sync::atomic::{AtomicUsize, Ordering};
use hal::{
    board::MAX_PROCESSORS,
    instruction::{Instruction, InstructionHal},
};

use crate::sync::CacheAligned;

/// Allocation-group hints are deliberately per-CPU and cache-line isolated.
/// They are advisory only; sharing one global RMW made every compiler create
/// and fallback block allocation bounce the same cache line across all eight
/// harts before reaching the already-sharded authoritative group locks.
static INODE_GROUP_CURSOR: [CacheAligned<AtomicUsize>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicUsize::new(usize::MAX)) }; MAX_PROCESSORS];
static BLOCK_GROUP_CURSOR: [CacheAligned<AtomicUsize>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicUsize::new(usize::MAX)) }; MAX_PROCESSORS];

#[inline(always)]
fn local_cursor(
    cursors: &'static [CacheAligned<AtomicUsize>; MAX_PROCESSORS],
) -> (&'static AtomicUsize, usize) {
    let hart = Instruction::get_tp();
    let index = if hart < MAX_PROCESSORS { hart } else { 0 };
    (&cursors[index], index)
}

#[inline(always)]
fn cursor_start(cursor: &AtomicUsize, hart: usize, group_count: usize) -> usize {
    let hint = cursor.load(Ordering::Relaxed);
    if hint == usize::MAX {
        // Seed the first allocation wave by hart so eight workers do not all
        // serialize on group zero before their private hints have history.
        hart % group_count
    } else {
        hint % group_count
    }
}

#[inline]
fn group_desc_location(sb: &Ext4SuperBlock, group: usize) -> (u64, usize) {
    let byte = sb.gdt_offset_bytes() + group * sb.desc_size();
    ((byte / sb.block_size()) as u64, byte % sb.block_size())
}

#[inline]
fn write_free_blocks_count(buf: &mut [u8], off: usize, desc_size: usize, count: u32) {
    buf[off + 12..off + 14].copy_from_slice(&(count as u16).to_le_bytes());
    if desc_size >= 64 {
        buf[off + 44..off + 46].copy_from_slice(&((count >> 16) as u16).to_le_bytes());
    }
}

#[inline]
fn write_free_inodes_count(buf: &mut [u8], off: usize, desc_size: usize, count: u32) {
    buf[off + 14..off + 16].copy_from_slice(&(count as u16).to_le_bytes());
    if desc_size >= 64 {
        buf[off + 46..off + 48].copy_from_slice(&((count >> 16) as u16).to_le_bytes());
    }
}

#[inline]
fn publish_inode_allocation_state(
    buf: &mut [u8],
    off: usize,
    desc_size: usize,
    local_inode: usize,
    inodes_per_group: usize,
    current_unused: u32,
) -> (u16, u32) {
    let mut flags = u16::from_le_bytes([buf[off + 18], buf[off + 19]]);
    flags &= !super::group_desc::EXT4_BG_INODE_UNINIT;
    buf[off + 18..off + 20].copy_from_slice(&flags.to_le_bytes());

    let after = inodes_per_group.saturating_sub(local_inode.saturating_add(1)) as u32;
    let unused = core::cmp::min(current_unused, after);
    buf[off + 28..off + 30].copy_from_slice(&(unused as u16).to_le_bytes());
    if desc_size >= 64 {
        buf[off + 50..off + 52].copy_from_slice(&((unused >> 16) as u16).to_le_bytes());
    }
    (flags, unused)
}

/// Outer None means transient descriptor/cache contention; inner None means
/// this group had no allocatable inode after authoritative recheck.
fn try_alloc_inode_in_group(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    group_idx: usize,
    inodes_per_group: usize,
) -> Option<Option<u32>> {
    let snapshot = fs.try_snapshot_group(group_idx)?;
    if snapshot.free_inodes() == 0 {
        return Some(None);
    }
    let bitmap_block = snapshot.inode_bitmap_block();
    let (gdt_block, gdt_off) = group_desc_location(sb, group_idx);
    let _ = cache.read_block_shared(bdev, bitmap_block);
    let _ = cache.read_block_shared(bdev, gdt_block);

    let mut gd = fs.try_lock_group_desc_mut(group_idx)?;
    if gd.free_inodes() == 0 || gd.inode_bitmap_block() != bitmap_block {
        return Some(None);
    }
    let local_start = fs.inode_bitmap_cursors[group_idx].load(Ordering::Relaxed) % inodes_per_group;
    let current_free = gd.free_inodes();
    let current_unused = gd.itable_unused();
    let inode_uninit = gd.flags & super::group_desc::EXT4_BG_INODE_UNINIT != 0;
    assert!(
        !inode_uninit || gd.flags & super::group_desc::EXT4_BG_INODE_ZEROED != 0,
        "ext4 cannot publish an uninitialized inode table"
    );
    let result = cache.modify_two_resident(bitmap_block, gdt_block, |bitmap, gdt| {
        let group_first = group_idx.saturating_mul(inodes_per_group);
        let remaining = (sb.inodes_count as usize).saturating_sub(group_first);
        let valid_bits = core::cmp::min(
            core::cmp::min(inodes_per_group, remaining),
            bitmap.len() * 8,
        );
        if valid_bits == 0 {
            return None;
        }
        if inode_uninit {
            // An uninitialized inode bitmap is allowed to contain zeroes in
            // the bytes beyond s_inodes_per_group.  Once INODE_UNINIT is
            // cleared those bits become ordinary padding and ext4 requires
            // every one of them to be set.  Build the complete initialized
            // image before publishing its descriptor flag/checksum.
            bitmap.fill(0xFF);
            let whole = valid_bits / 8;
            bitmap[..whole].fill(0);
            if valid_bits % 8 != 0 {
                bitmap[whole] = !((1u8 << (valid_bits % 8)) - 1);
            }
        }
        for step in 0..valid_bits {
            let local = (local_start + step) % valid_bits;
            let byte_idx = local / 8;
            let mask = 1u8 << (local % 8);
            if bitmap[byte_idx] & mask == 0 {
                bitmap[byte_idx] |= mask;
                let new_free = current_free.saturating_sub(1);
                write_free_inodes_count(gdt, gdt_off, sb.desc_size(), new_free);
                let (new_flags, new_unused) = publish_inode_allocation_state(
                    gdt,
                    gdt_off,
                    sb.desc_size(),
                    local,
                    inodes_per_group,
                    current_unused,
                );
                update_inode_bitmap_metadata(sb, group_idx, bitmap, gdt, gdt_off);
                return Some((local, new_free, new_flags, new_unused));
            }
        }
        None
    })?;
    if let Some((local_inode, new_free, new_flags, new_unused)) = result {
        gd.free_inodes_lo = new_free as u16;
        gd.free_inodes_hi = (new_free >> 16) as u16;
        gd.flags = new_flags;
        gd.set_itable_unused(new_unused);
        fs.inode_bitmap_cursors[group_idx]
            .store((local_inode + 1) % inodes_per_group, Ordering::Relaxed);
        let global = (group_idx * inodes_per_group + local_inode) as u32 + 1;
        drop(gd);
        super::superblock::adjust_free_inodes_count(bdev, sb, cache, -1);
        return Some(Some(global));
    }
    Some(None)
}

// ===== inode bitmap =====

/// ★ 4.4 分配一个空闲 inode（逐个锁单 group → 置位+计数）。
/// 前因: 旧实现接收 `&mut [GroupDescriptor]` 整表，锁整表串行。
/// 现实现只锁候选 group，且检查+修改共用一次 authoritative guard。
/// 调用方须持 GroupBitmapLock[selected_group]。
pub fn alloc_inode(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
) -> Option<u32> {
    let inodes_per_group = sb.inodes_per_group();
    if inodes_per_group == 0 {
        return None;
    }
    let group_count = fs.groups.len();
    if group_count == 0 {
        return None;
    }
    let (group_cursor, hart) = local_cursor(&INODE_GROUP_CURSOR);
    let start = cursor_start(group_cursor, hart, group_count);
    loop {
        let mut saw_contention = false;
        for off in 0..group_count {
            let group_idx = (start + off) % group_count;
            match try_alloc_inode_in_group(bdev, sb, fs, cache, group_idx, inodes_per_group) {
                Some(Some(inode)) => {
                    // Keep a CPU in its successful allocation arena.  This
                    // preserves bitmap/GDT cache locality and avoids making
                    // every create bounce to a different descriptor cacheline.
                    group_cursor.store(group_idx, Ordering::Relaxed);
                    return Some(inode);
                }
                Some(None) => {}
                None => saw_contention = true,
            }
        }
        if !saw_contention {
            return None;
        }
        core::hint::spin_loop();
    }
}

/// ★ 4.4 释放一个 inode（锁该 group → 清位+加计数）。
pub fn free_inode(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    inode_num: u32,
) {
    assert!(inode_num >= 1);
    let group = sb.inode_group(inode_num);
    let local_inode = sb.inode_index_in_group(inode_num);
    loop {
        let snapshot = match fs.snapshot_group(group) {
            Some(gd) => gd,
            None => return,
        };
        let bitmap_block = snapshot.inode_bitmap_block();
        let (gdt_block, gdt_off) = group_desc_location(sb, group);
        let _ = cache.read_block_shared(bdev, bitmap_block);
        let _ = cache.read_block_shared(bdev, gdt_block);
        let mut gd = match fs.lock_group_desc_mut(group) {
            Some(gd) => gd,
            None => return,
        };
        if gd.inode_bitmap_block() != bitmap_block {
            continue;
        }
        let current_free = gd.free_inodes();
        let changed = match cache.modify_two_resident(bitmap_block, gdt_block, |bitmap, gdt| {
            let byte_idx = local_inode / 8;
            let bit = local_inode % 8;
            if byte_idx >= bitmap.len() {
                return None;
            }
            let mask = 1u8 << bit;
            if bitmap[byte_idx] & mask == 0 {
                return None;
            }
            bitmap[byte_idx] &= !mask;
            let new_free = current_free.saturating_add(1);
            write_free_inodes_count(gdt, gdt_off, sb.desc_size(), new_free);
            update_inode_bitmap_metadata(sb, group, bitmap, gdt, gdt_off);
            Some(new_free)
        }) {
            Some(changed) => changed,
            None => continue,
        };
        if let Some(new_free) = changed {
            gd.free_inodes_lo = new_free as u16;
            gd.free_inodes_hi = (new_free >> 16) as u16;
            drop(gd);
            super::superblock::adjust_free_inodes_count(bdev, sb, cache, 1);
        }
        return;
    }
}

// ===== block bitmap =====

/// 在【指定 group】的位图里,从 `local_start` 局部块号起找一个空闲块并置位;成功返回全局块号。
/// local_start 之前的位一律跳过(仅影响首个 goal group,让分配从 goal 处向后延展)。
fn try_alloc_in_group(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    group_idx: usize,
    local_start: usize,
    wrap: bool,
) -> Option<Option<u64>> {
    let blocks_per_group = sb.blocks_per_group();
    let snapshot = fs.try_snapshot_group(group_idx)?;
    if snapshot.free_blocks() == 0 {
        return Some(None);
    }
    let bitmap_block = snapshot.block_bitmap_block();
    let (gdt_block, gdt_off) = group_desc_location(sb, group_idx);
    let _ = cache.read_block_shared(bdev, bitmap_block);
    let _ = cache.read_block_shared(bdev, gdt_block);
    let mut gd = fs.try_lock_group_desc_mut(group_idx)?;
    if gd.free_blocks() == 0 || gd.block_bitmap_block() != bitmap_block {
        return Some(None);
    }
    let current_free = gd.free_blocks();
    let result = cache.modify_two_resident(bitmap_block, gdt_block, |data, gdt| {
        let group_first =
            sb.first_data_block as u64 + (group_idx as u64).saturating_mul(blocks_per_group as u64);
        let remaining = sb.blocks_count.saturating_sub(group_first) as usize;
        // A corrupt last-group bitmap may leave padding bits clear.  Never turn
        // one of those bits into an out-of-device cache or data I/O address.
        let max_bits = core::cmp::min(core::cmp::min(blocks_per_group, remaining), data.len() * 8);
        if max_bits == 0 {
            return None;
        }
        // The final block group can be shorter than blocks_per_group.  Its
        // persistent next-fit hint may therefore point into bitmap padding;
        // wrapped scans must normalize the hint to the actual valid range or
        // they can falsely report ENOSPC while lower valid bits remain free.
        let scan_start = if wrap {
            local_start % max_bits
        } else {
            if local_start >= max_bits {
                return None;
            }
            local_start
        };
        let scan_len = if wrap {
            max_bits
        } else {
            max_bits - scan_start
        };
        for step in 0..scan_len {
            let local = if wrap {
                (scan_start + step) % max_bits
            } else {
                scan_start + step
            };
            let byte_idx = local / 8;
            let mask = 1u8 << (local % 8);
            if data[byte_idx] & mask == 0 {
                data[byte_idx] |= mask;
                let new_free = current_free.saturating_sub(1);
                write_free_blocks_count(gdt, gdt_off, sb.desc_size(), new_free);
                update_block_bitmap_metadata(sb, group_idx, data, gdt, gdt_off);
                return Some((local, new_free));
            }
        }
        None
    })?;
    if let Some((local_block, new_free)) = result {
        let global_block = sb.first_data_block as u64
            + (group_idx as u64).saturating_mul(blocks_per_group as u64)
            + local_block as u64;
        if global_block >= sb.blocks_count {
            return Some(None);
        }

        gd.free_blocks_lo = new_free as u16;
        gd.free_blocks_hi = (new_free >> 16) as u16;
        fs.block_bitmap_cursors[group_idx]
            .store((local_block + 1) % blocks_per_group, Ordering::Relaxed);
        drop(gd);
        super::superblock::adjust_free_blocks_count(bdev, sb, cache, -1);

        // The quarantine invariant says a clear bit cannot have old DMA in
        // flight.  Enforce it instead of a release-disabled debug assertion:
        // if an older image violates the invariant, keep this freshly-set bit
        // quarantined and let the reaper return it rather than exposing a block
        // that a late DMA could overwrite.
        return if cache.prepare_allocated_block(global_block) {
            Some(Some(global_block))
        } else {
            None
        };
    }
    Some(None)
}

/// ★ 4.4 分配一个空闲数据块（逐个锁单 group → 置位+计数）。
pub fn alloc_block(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
) -> Option<u64> {
    alloc_block_goal(bdev, sb, fs, cache, None)
}

/// ★[extent depth-1 假 ENOSPC 根治·局部性分配] 带 goal 提示的块分配。
/// goal=文件上一逻辑块的物理块+1:优先从 goal 所在 group、goal 偏移处向后取,使【同文件顺序写】
/// 拿到物理连续的块 → extent 自动合并(一条 extent 覆盖整段),单文件 extent 数从"每块一条"骤降到
/// "每连续段一条"。根治"盘尚有 9.8G 却因 extent 树 depth-1(4 index×340/叶=1360 上限)满而假报
/// No space"的链接失败。goal 落空(该 group 满/无 goal)即回退【原全局首次适配】,零行为回归。
pub fn alloc_block_goal(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    goal: Option<u64>,
) -> Option<u64> {
    let blocks_per_group = sb.blocks_per_group();
    if blocks_per_group == 0 {
        return None;
    }
    // ① 先试 goal 所在 group,从 goal 局部偏移起找连续块。
    if let Some(g) = goal {
        let rel = (g as usize).saturating_sub(sb.first_data_block as usize);
        let goal_group = rel / blocks_per_group;
        let goal_local = rel % blocks_per_group;
        if goal_group < fs.groups.len() {
            if let Some(Some(b)) =
                try_alloc_in_group(bdev, sb, fs, cache, goal_group, goal_local, false)
            {
                return Some(b);
            }
        }
    }
    // ② 回退：从上次成功组的下一组轮转，逐组快照并二次重检。
    let group_count = fs.groups.len();
    if group_count == 0 {
        return None;
    }
    let (group_cursor, hart) = local_cursor(&BLOCK_GROUP_CURSOR);
    loop {
        let start = cursor_start(group_cursor, hart, group_count);
        let mut saw_contention = false;
        for off in 0..group_count {
            let group_idx = (start + off) % group_count;
            let local_start =
                fs.block_bitmap_cursors[group_idx].load(Ordering::Relaxed) % blocks_per_group;
            match try_alloc_in_group(bdev, sb, fs, cache, group_idx, local_start, true) {
                Some(Some(block)) => {
                    group_cursor.store(group_idx, Ordering::Relaxed);
                    return Some(block);
                }
                Some(None) => {}
                None => saw_contention = true,
            }
        }
        if !saw_contention {
            // A large unlink may have logically released blocks whose old DMA
            // is only now becoming reclaimable.  Do not report transient
            // ENOSPC before giving the quarantine reaper one synchronous pass.
            if cache.has_pending_block_frees() {
                super::block_cache::request_background_writeback();
                if reap_pending_block_frees(bdev, sb, fs, cache, 64) != 0 {
                    continue;
                }
            }
            return None;
        }
        core::hint::spin_loop();
    }
}

/// Complete a set of already-quarantined, cache-safe blocks from one group.
/// Cache I/O happens before descriptor acquisition; the critical section only
/// performs resident memory updates and the final D -> quarantine hand-off.
fn commit_pending_free_group(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    group: usize,
    blocks: &[u64],
) -> usize {
    if blocks.is_empty() {
        return 0;
    }
    let snapshot = match fs.snapshot_group(group) {
        Some(gd) => gd,
        None => return 0,
    };
    let bitmap_block = snapshot.block_bitmap_block();
    let (gdt_block, gdt_off) = group_desc_location(sb, group);
    let _ = cache.read_block_shared(bdev, bitmap_block);
    let _ = cache.read_block_shared(bdev, gdt_block);
    let mut gd = match fs.lock_group_desc_mut(group) {
        Some(gd) => gd,
        None => return 0,
    };
    if gd.block_bitmap_block() != bitmap_block {
        return 0;
    }
    let first = sb.first_data_block as u64;
    let bpg = sb.blocks_per_group() as u64;
    let current_free = gd.free_blocks();
    let changed = match cache.modify_two_resident(bitmap_block, gdt_block, |bitmap, gdt| {
        let mut freed = 0u32;
        for block in blocks {
            let local = ((*block - first) % bpg) as usize;
            let byte_idx = local / 8;
            if byte_idx >= bitmap.len() {
                continue;
            }
            let mask = 1u8 << (local % 8);
            if bitmap[byte_idx] & mask != 0 {
                bitmap[byte_idx] &= !mask;
                freed = freed.saturating_add(1);
            }
        }
        let new_free = current_free.saturating_add(freed);
        write_free_blocks_count(gdt, gdt_off, sb.desc_size(), new_free);
        update_block_bitmap_metadata(sb, group, bitmap, gdt, gdt_off);
        (freed, new_free)
    }) {
        Some(changed) => changed,
        None => return 0,
    };
    gd.free_blocks_lo = changed.1 as u16;
    gd.free_blocks_hi = (changed.1 >> 16) as u16;
    drop(gd);
    if changed.0 != 0 {
        super::superblock::adjust_free_blocks_count(bdev, sb, cache, changed.0 as i64);
    }
    // Remove even already-clear duplicates so malformed input cannot make the
    // reaper spin forever.  Count changes still reflect only 1 -> 0 bits.
    cache.complete_block_frees(blocks);
    blocks.len()
}

/// Reap a bounded number of asynchronous block frees.  Returns quarantine
/// entries completed (not bitmap bits changed), which is the useful progress
/// signal for the background loop.
pub fn reap_pending_block_frees(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    budget: usize,
) -> usize {
    let pending = cache.pending_block_frees(budget);
    let mut ready = alloc::vec::Vec::with_capacity(pending.len());
    for block in pending {
        if cache.try_discard_pending_block(block) {
            ready.push(block);
        }
    }
    let first = sb.first_data_block as u64;
    let bpg = sb.blocks_per_group() as u64;
    if bpg == 0 {
        return 0;
    }
    let mut completed = 0usize;
    let mut begin = 0usize;
    while begin < ready.len() {
        let group = ((ready[begin] - first) / bpg) as usize;
        let mut end = begin + 1;
        while end < ready.len() && ((ready[end] - first) / bpg) as usize == group {
            end += 1;
        }
        completed += commit_pending_free_group(bdev, sb, fs, cache, group, &ready[begin..end]);
        begin = end;
    }
    completed
}

// [2026-07-26 删除] drain_pending_block_frees:唯一调用者是已删的关机全量落盘;
// 它还是无上界无超时的关中断自旋(审查 S2),残留即关机路径无声空转到评测超时。

/// Claim and free one short range from one group.  Descriptor serialization
/// covers claim -> bitmap commit, closing the duplicate-free ABA while every
/// cache operation inside the lock is strictly non-blocking.
fn free_group_batch(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    group: usize,
    start_block: u64,
    count: usize,
) -> u64 {
    let snapshot = match fs.snapshot_group(group) {
        Some(gd) => gd,
        None => return 0,
    };
    let bitmap_block = snapshot.block_bitmap_block();
    let (gdt_block, gdt_off) = group_desc_location(sb, group);
    let _ = cache.read_block_shared(bdev, bitmap_block);
    let _ = cache.read_block_shared(bdev, gdt_block);

    let mut ready = alloc::vec::Vec::with_capacity(count);
    let mut gd = match fs.lock_group_desc_mut(group) {
        Some(gd) => gd,
        None => return 0,
    };
    if gd.block_bitmap_block() != bitmap_block {
        return 0;
    }
    let mut deferred = 0u64;
    for offset in 0..count {
        let block = start_block + offset as u64;
        match cache.claim_block_free(block) {
            super::block_cache::BlockFreeClaim::Ready => ready.push(block),
            super::block_cache::BlockFreeClaim::Deferred => deferred += 1,
            super::block_cache::BlockFreeClaim::AlreadyDeferred => {}
        }
    }
    if ready.is_empty() {
        return deferred;
    }

    let first = sb.first_data_block as u64;
    let bpg = sb.blocks_per_group() as u64;
    let current_free = gd.free_blocks();
    let changed = match cache.modify_two_resident(bitmap_block, gdt_block, |bitmap, gdt| {
        let mut freed = 0u32;
        for block in &ready {
            let local = ((*block - first) % bpg) as usize;
            let byte_idx = local / 8;
            if byte_idx >= bitmap.len() {
                continue;
            }
            let mask = 1u8 << (local % 8);
            if bitmap[byte_idx] & mask != 0 {
                bitmap[byte_idx] &= !mask;
                freed = freed.saturating_add(1);
            }
        }
        let new_free = current_free.saturating_add(freed);
        write_free_blocks_count(gdt, gdt_off, sb.desc_size(), new_free);
        update_block_bitmap_metadata(sb, group, bitmap, gdt, gdt_off);
        (freed, new_free)
    }) {
        Some(changed) => changed,
        None => {
            // Metadata eviction raced the prefetch.  Preserve every ownership
            // bit and move the already-invalidated cache entries to quarantine.
            cache.defer_claimed_block_frees(&ready);
            return deferred + ready.len() as u64;
        }
    };
    gd.free_blocks_lo = changed.1 as u16;
    gd.free_blocks_hi = (changed.1 >> 16) as u16;
    drop(gd);
    if changed.0 != 0 {
        super::superblock::adjust_free_blocks_count(bdev, sb, cache, changed.0 as i64);
    }
    deferred + changed.0 as u64
}

pub fn free_block(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    block_num: u64,
) -> bool {
    if block_num < sb.first_data_block as u64 || block_num >= sb.blocks_count {
        return false;
    }
    let bpg = sb.blocks_per_group() as u64;
    if bpg == 0 {
        return false;
    }
    let group = ((block_num - sb.first_data_block as u64) / bpg) as usize;
    free_group_batch(bdev, sb, fs, cache, group, block_num, 1) == 1
}

pub fn free_block_range(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    start_block: u64,
    len: u64,
) -> u64 {
    // 64 cache-only claims bound descriptor residency while retaining a 64x
    // reduction in bitmap/GDT RMW traffic for Cargo target-tree deletion.
    const FREE_BATCH_BLOCKS: u64 = 64;
    let first = sb.first_data_block as u64;
    let Some(end_block) = start_block.checked_add(len) else {
        return 0;
    };
    let bpg = sb.blocks_per_group() as u64;
    if len == 0 || bpg == 0 || start_block < first || end_block > sb.blocks_count {
        return 0;
    }

    let mut current = start_block;
    let mut total = 0u64;
    while current < end_block {
        let relative = current - first;
        let group = (relative / bpg) as usize;
        let local = relative % bpg;
        let count = core::cmp::min(
            core::cmp::min(end_block - current, FREE_BATCH_BLOCKS),
            bpg - local,
        ) as usize;
        total += free_group_batch(bdev, sb, fs, cache, group, current, count);
        current += count as u64;
    }
    total
}
