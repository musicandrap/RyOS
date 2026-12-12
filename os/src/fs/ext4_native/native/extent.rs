//! ext4 Extent Tree — 逻辑块→物理块映射（彻底重写）
//!
//! ★ 重写文件系统 Phase F3: extent tree 完整实现
//!
//! 不可替代性（前因）:
//!   旧实现 ensure_block_mapped 在 extent tree 根叶满 4 个 entry 就返回 None，
//!   文件上限仅 ~16KB（4 块）；ee_len 恒为 1（无法利用连续性）；
//!   无 free_extent（truncate/unlink 无法释放）。
//!   本重写:
//!   - 支持 depth-0（根叶 4 extent）和 depth-1（根索引 4 个，每索引指向一个叶块），
//!     单文件容量大幅扩展、远超旧 ~16KB 上限（depth-1 理论上限 4 index × 340 extent/叶 × 32768 块 × 4K ≈ 170GB）。
//!   - ee_len 反映连续物理块，顺序写时合并 extent（减少 entry 占用）。
//!   - 提供 free_all_extents（unlink 释放）和 truncate_to（截断释放）。
//!   - 所有 I/O 经 BlockCache（命中不碰设备锁）。
//!
//! 锁约定: 调用方持 InodeLock；extent 操作内部不改其他 inode。

extern crate alloc;

use super::block_cache::BlockCache;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec,
    vec::Vec,
};

/// Extent header 魔数
pub const EXT4_EXT_MAGIC: u16 = 0xF30A;

/// EXT4_EXTENTS_FL 标志
const EXT4_EXTENTS_FL: u32 = 0x80000;
const EXT4_INLINE_DATA_FL: u32 = 0x1000_0000;
const EXT4_S_IFREG: u16 = 0x8000;
const EXT4_PHYSICAL_BLOCK_LIMIT: u64 = 1u64 << 48;

/// Runtime extent insertion failure.  Allocation failures are reported
/// separately from malformed trees so callers can preserve ENOSPC vs EIO.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtentError {
    NoSpace,
    Corrupt,
}

/// Physical ownership required by an inode-scoped durability cutoff.  Extent
/// nodes are exact metadata blocks; data extents remain compact ranges until
/// BlockCache installs the finite sync pins.
#[derive(Default)]
pub struct ExtentSyncLayout {
    pub exact_blocks: BTreeSet<u64>,
    pub data_ranges: Vec<(u64, u64)>,
}

/// Extent header（位于 i_block[0..3]，12 bytes）
#[derive(Clone, Copy)]
pub struct Ext4ExtentHeader {
    pub eh_magic: u16,
    pub eh_entries: u16,
    pub eh_max: u16,
    pub eh_depth: u16,
    pub eh_generation: u32,
}

/// 叶子节点中的 extent
#[derive(Clone, Copy)]
pub struct Ext4Extent {
    pub ee_block: u32,
    pub ee_len: u16,
    pub ee_start_hi: u16,
    pub ee_start_lo: u32,
}

/// 索引节点中的 extent index
#[derive(Clone, Copy)]
pub struct Ext4ExtentIdx {
    pub ei_block: u32,
    pub ei_leaf_lo: u32,
    pub ei_leaf_hi: u16,
}

impl Ext4ExtentHeader {
    pub fn from_i_block(i_block: &[u32; 15]) -> Self {
        let raw = i_block_as_bytes(i_block, 12);
        Self::from_bytes(&raw)
    }
    pub fn from_bytes(b: &[u8]) -> Self {
        Self {
            eh_magic: u16::from_le_bytes([b[0], b[1]]),
            eh_entries: u16::from_le_bytes([b[2], b[3]]),
            eh_max: u16::from_le_bytes([b[4], b[5]]),
            eh_depth: u16::from_le_bytes([b[6], b[7]]),
            eh_generation: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        }
    }
    pub fn write_bytes(&self, b: &mut [u8]) {
        b[0..2].copy_from_slice(&self.eh_magic.to_le_bytes());
        b[2..4].copy_from_slice(&self.eh_entries.to_le_bytes());
        b[4..6].copy_from_slice(&self.eh_max.to_le_bytes());
        b[6..8].copy_from_slice(&self.eh_depth.to_le_bytes());
        b[8..12].copy_from_slice(&self.eh_generation.to_le_bytes());
    }
    pub fn is_leaf(&self) -> bool {
        self.eh_depth == 0
    }
}

impl Ext4Extent {
    pub fn physical_block(&self) -> u64 {
        (self.ee_start_lo as u64) | ((self.ee_start_hi as u64) << 32)
    }
    pub fn length(&self) -> u16 {
        if self.ee_len > 32768 {
            self.ee_len - 32768
        } else {
            self.ee_len
        }
    }
    pub fn is_unwritten(&self) -> bool {
        self.ee_len > 32768
    }
    pub fn parse(b: &[u8]) -> Self {
        Self {
            ee_block: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            ee_len: u16::from_le_bytes([b[4], b[5]]),
            ee_start_hi: u16::from_le_bytes([b[6], b[7]]),
            ee_start_lo: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        }
    }
    pub fn write_bytes(&self, b: &mut [u8]) {
        b[0..4].copy_from_slice(&self.ee_block.to_le_bytes());
        b[4..6].copy_from_slice(&self.ee_len.to_le_bytes());
        b[6..8].copy_from_slice(&self.ee_start_hi.to_le_bytes());
        b[8..12].copy_from_slice(&self.ee_start_lo.to_le_bytes());
    }
}

/// A checked extent lookup must preserve the initialized/unwritten bit.  An
/// unwritten extent owns physical blocks, but its logical contents are zero
/// until a writer has initialized the addressed range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtentMapping {
    Initialized(u64),
    Unwritten(u64),
}

/// Explicit lookup policy selected once by the owning inode.
///
/// `Fast` is legal only after a complete canonical-tree validation or a
/// successful canonical rebuild.  It follows one predecessor child per level
/// and binary-searches the leaf without any linear proof or fallback.
/// `Legacy` never trusts ordering/index minima and walks every child/entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtentLookupMode {
    Fast,
    Legacy,
}

impl ExtentMapping {
    pub fn physical(self) -> u64 {
        match self {
            Self::Initialized(block) | Self::Unwritten(block) => block,
        }
    }

    pub fn is_unwritten(self) -> bool {
        matches!(self, Self::Unwritten(_))
    }
}

impl Ext4ExtentIdx {
    pub fn leaf_block(&self) -> u64 {
        (self.ei_leaf_lo as u64) | ((self.ei_leaf_hi as u64) << 32)
    }
    pub fn parse(b: &[u8]) -> Self {
        Self {
            ei_block: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            ei_leaf_lo: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            ei_leaf_hi: u16::from_le_bytes([b[8], b[9]]),
        }
    }
    pub fn write_bytes(&self, b: &mut [u8]) {
        b[0..4].copy_from_slice(&self.ei_block.to_le_bytes());
        b[4..8].copy_from_slice(&self.ei_leaf_lo.to_le_bytes());
        b[8..10].copy_from_slice(&self.ei_leaf_hi.to_le_bytes());
    }
}

fn i_block_as_bytes(i_block: &[u32; 15], len: usize) -> &[u8] {
    let raw = unsafe { core::slice::from_raw_parts(i_block.as_ptr() as *const u8, 60) };
    &raw[..len]
}

fn i_block_as_bytes_mut(i_block: &mut [u32; 15]) -> &mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(i_block.as_mut_ptr() as *mut u8, 60) }
}

/// Update the checksum tail of one external extent-tree node.  Linux derives
/// the inode-local seed from filesystem seed + inode number + generation, then
/// covers the node bytes through `eh_max` entries.  The inline i_block root
/// has no extent tail and never enters this helper.
fn update_extent_node_checksum(
    sb: &super::superblock::Ext4SuperBlock,
    inode: &super::inode_table::Ext4InodeDisk,
    buf: &mut [u8],
) -> Result<(), ExtentError> {
    if !sb.has_metadata_checksum() {
        return Ok(());
    }
    if inode.inode_number == 0 || buf.len() < 12 {
        return Err(ExtentError::Corrupt);
    }
    let header = Ext4ExtentHeader::from_bytes(&buf[..12]);
    let tail = 12usize
        .checked_add(
            (header.eh_max as usize)
                .checked_mul(12)
                .ok_or(ExtentError::Corrupt)?,
        )
        .ok_or(ExtentError::Corrupt)?;
    if tail.checked_add(4).ok_or(ExtentError::Corrupt)? > buf.len() {
        return Err(ExtentError::Corrupt);
    }
    let mut checksum = super::superblock::crc32c(
        sb.metadata_checksum_seed(),
        &inode.inode_number.to_le_bytes(),
    );
    checksum = super::superblock::crc32c(checksum, &inode.i_generation.to_le_bytes());
    checksum = super::superblock::crc32c(checksum, &buf[..tail]);
    buf[tail..tail + 4].copy_from_slice(&checksum.to_le_bytes());
    Ok(())
}

fn store_extent_node(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &super::superblock::Ext4SuperBlock,
    inode: &super::inode_table::Ext4InodeDisk,
    cache: &BlockCache,
    block: u64,
    mut buf: Vec<u8>,
) {
    update_extent_node_checksum(sb, inode, &mut buf)
        .expect("internally built ext4 extent node cannot be checksummed");
    cache.store_block(bdev, block, buf);
}

fn is_blockless_sparse_regular(inode: &super::inode_table::Ext4InodeDisk) -> bool {
    inode.file_type_bits() == EXT4_S_IFREG
        && inode.i_blocks_lo == 0
        && inode.i_flags & EXT4_INLINE_DATA_FL == 0
        && inode.i_block.iter().all(|block| *block == 0)
}

/// Version-aware read-side mapping used while truncate may prune and free
/// external nodes.  Every device address is range-checked before I/O and the
/// caller's generation predicate is checked before and after each external
/// node read.  A generation change is reported as `Corrupt`; the caller
/// distinguishes it by re-reading its version and retries.
pub fn map_block_stable(
    bdev: &dyn crate::devices::BlockDevice,
    inode: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    logical_block: u32,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
    mode: ExtentLookupMode,
) -> Result<Option<ExtentMapping>, ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    if !inode.has_extents() {
        return Ok(None);
    }
    let raw = i_block_as_bytes(&inode.i_block, 60);
    let header = Ext4ExtentHeader::from_bytes(&raw[..12]);
    if header.eh_depth > 2 || validate_header(&header, header.eh_depth, 4).is_err() {
        return Err(ExtentError::Corrupt);
    }
    if header.is_leaf() {
        return find_in_leaf_stable(raw, &header, logical_block, sb, stable, mode);
    }
    if mode == ExtentLookupMode::Fast {
        let Some(position) = index_predecessor(raw, &header, logical_block) else {
            return if stable() {
                Ok(None)
            } else {
                Err(ExtentError::Corrupt)
            };
        };
        let off = 12 + position * 12;
        let child = Ext4ExtentIdx::parse(&raw[off..off + 12]).leaf_block();
        if !valid_fs_block(sb, child) {
            return Err(ExtentError::Corrupt);
        }
        return search_node_stable(
            bdev,
            cache,
            sb,
            child,
            header.eh_depth - 1,
            logical_block,
            stable,
            mode,
        );
    }

    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let child = Ext4ExtentIdx::parse(&raw[off..off + 12]).leaf_block();
        if !valid_fs_block(sb, child) {
            return Err(ExtentError::Corrupt);
        }
        if let Some(mapping) = search_node_stable(
            bdev,
            cache,
            sb,
            child,
            header.eh_depth - 1,
            logical_block,
            stable,
            mode,
        )? {
            return Ok(Some(mapping));
        }
    }
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    Ok(None)
}

#[inline]
fn valid_fs_block(sb: &super::superblock::Ext4SuperBlock, block: u64) -> bool {
    block >= sb.first_data_block as u64
        && block < sb.blocks_count
        && block < EXT4_PHYSICAL_BLOCK_LIMIT
}

fn find_in_leaf_stable(
    buf: &[u8],
    header: &Ext4ExtentHeader,
    logical_block: u32,
    sb: &super::superblock::Ext4SuperBlock,
    stable: &dyn Fn() -> bool,
    mode: ExtentLookupMode,
) -> Result<Option<ExtentMapping>, ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    if mode == ExtentLookupMode::Fast {
        let Some(position) = leaf_predecessor(buf, header, logical_block) else {
            return if stable() {
                Ok(None)
            } else {
                Err(ExtentError::Corrupt)
            };
        };
        let off = 12 + position * 12;
        let ext = Ext4Extent::parse(&buf[off..off + 12]);
        let len = ext.length() as u64;
        let logical_end = (ext.ee_block as u64)
            .checked_add(len)
            .ok_or(ExtentError::Corrupt)?;
        let physical = ext.physical_block();
        let physical_end = physical.checked_add(len).ok_or(ExtentError::Corrupt)?;
        if !valid_fs_block(sb, physical)
            || physical_end > sb.blocks_count
            || physical_end > EXT4_PHYSICAL_BLOCK_LIMIT
        {
            return Err(ExtentError::Corrupt);
        }
        let mapping = if (logical_block as u64) < logical_end {
            let physical = physical + (logical_block - ext.ee_block) as u64;
            Some(if ext.is_unwritten() {
                ExtentMapping::Unwritten(physical)
            } else {
                ExtentMapping::Initialized(physical)
            })
        } else {
            None
        };
        return if stable() {
            Ok(mapping)
        } else {
            Err(ExtentError::Corrupt)
        };
    }

    // Compatibility path for images written by the former append-only extent
    // insertion.  `buf` is immutable, so one generation check at each boundary
    // is sufficient even though every entry must be examined.
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let ext = Ext4Extent::parse(&buf[off..off + 12]);
        let len = ext.length() as u64;
        let logical_end = (ext.ee_block as u64)
            .checked_add(len)
            .ok_or(ExtentError::Corrupt)?;
        let physical_end = ext
            .physical_block()
            .checked_add(len)
            .ok_or(ExtentError::Corrupt)?;
        if len == 0
            || logical_end > u32::MAX as u64 + 1
            || !valid_fs_block(sb, ext.physical_block())
            || physical_end > sb.blocks_count
            || physical_end > EXT4_PHYSICAL_BLOCK_LIMIT
        {
            return Err(ExtentError::Corrupt);
        }
        if logical_block as u64 >= ext.ee_block as u64 && (logical_block as u64) < logical_end {
            let physical = ext.physical_block() + (logical_block - ext.ee_block) as u64;
            if !stable() || !valid_fs_block(sb, physical) {
                return Err(ExtentError::Corrupt);
            }
            return Ok(Some(if ext.is_unwritten() {
                ExtentMapping::Unwritten(physical)
            } else {
                ExtentMapping::Initialized(physical)
            }));
        }
    }
    if stable() {
        Ok(None)
    } else {
        Err(ExtentError::Corrupt)
    }
}

fn leaf_predecessor(buf: &[u8], header: &Ext4ExtentHeader, logical_block: u32) -> Option<usize> {
    let entries = header.eh_entries as usize;
    let mut left = 0usize;
    let mut right = entries;
    while left < right {
        let middle = left + (right - left) / 2;
        let off = 12 + middle * 12;
        let start = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        if start <= logical_block {
            left = middle + 1;
        } else {
            right = middle;
        }
    }
    left.checked_sub(1)
}

fn index_predecessor(buf: &[u8], header: &Ext4ExtentHeader, logical_block: u32) -> Option<usize> {
    let entries = header.eh_entries as usize;
    let mut left = 0usize;
    let mut right = entries;
    while left < right {
        let middle = left + (right - left) / 2;
        let off = 12 + middle * 12;
        let key = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        if key <= logical_block {
            left = middle + 1;
        } else {
            right = middle;
        }
    }
    left.checked_sub(1)
}

fn search_node_stable(
    bdev: &dyn crate::devices::BlockDevice,
    cache: &BlockCache,
    sb: &super::superblock::Ext4SuperBlock,
    block: u64,
    expected_depth: u16,
    logical_block: u32,
    stable: &dyn Fn() -> bool,
    mode: ExtentLookupMode,
) -> Result<Option<ExtentMapping>, ExtentError> {
    let (buf, header) =
        read_extent_node_checked_shared(bdev, cache, sb, block, expected_depth, stable)?;
    if expected_depth == 0 {
        return find_in_leaf_stable(&buf, &header, logical_block, sb, stable, mode);
    }

    if mode == ExtentLookupMode::Fast {
        let Some(position) = index_predecessor(&buf, &header, logical_block) else {
            return if stable() {
                Ok(None)
            } else {
                Err(ExtentError::Corrupt)
            };
        };
        let off = 12 + position * 12;
        let child = Ext4ExtentIdx::parse(&buf[off..off + 12]).leaf_block();
        if !valid_fs_block(sb, child) {
            return Err(ExtentError::Corrupt);
        }
        if let Some(mapping) = search_node_stable(
            bdev,
            cache,
            sb,
            child,
            expected_depth - 1,
            logical_block,
            stable,
            mode,
        )? {
            return Ok(Some(mapping));
        }
        return if stable() {
            Ok(None)
        } else {
            Err(ExtentError::Corrupt)
        };
    }
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let child = Ext4ExtentIdx::parse(&buf[off..off + 12]).leaf_block();
        if !valid_fs_block(sb, child) {
            return Err(ExtentError::Corrupt);
        }
        if let Some(mapping) = search_node_stable(
            bdev,
            cache,
            sb,
            child,
            expected_depth - 1,
            logical_block,
            stable,
            mode,
        )? {
            return Ok(Some(mapping));
        }
    }
    if stable() {
        Ok(None)
    } else {
        Err(ExtentError::Corrupt)
    }
}

/// Validate an external extent node before and after its physical I/O.  Every
/// writer, reader and resize helper uses this gate rather than following raw
/// child pointers through the legacy unchecked mapper.
fn read_extent_node_checked(
    bdev: &dyn crate::devices::BlockDevice,
    cache: &BlockCache,
    sb: &super::superblock::Ext4SuperBlock,
    block: u64,
    expected_depth: u16,
    stable: &dyn Fn() -> bool,
) -> Result<(Vec<u8>, Ext4ExtentHeader), ExtentError> {
    let (buf, header) =
        read_extent_node_checked_shared(bdev, cache, sb, block, expected_depth, stable)?;
    Ok((buf.as_ref().clone(), header))
}

/// Read-only counterpart used by mapping/validation walks.  It returns after
/// the BlockCache shard lock has been released, so recursive extent traversal
/// never nests cache locks; concurrent metadata mutation is isolated by COW.
fn read_extent_node_checked_shared(
    bdev: &dyn crate::devices::BlockDevice,
    cache: &BlockCache,
    sb: &super::superblock::Ext4SuperBlock,
    block: u64,
    expected_depth: u16,
    stable: &dyn Fn() -> bool,
) -> Result<(Arc<Vec<u8>>, Ext4ExtentHeader), ExtentError> {
    if !stable() || !valid_fs_block(sb, block) {
        return Err(ExtentError::Corrupt);
    }
    let buf = cache.read_block_shared(bdev, block);
    if !stable() || buf.len() < 12 {
        return Err(ExtentError::Corrupt);
    }
    let header = Ext4ExtentHeader::from_bytes(&buf[..12]);
    let capacity = (buf.len() - 12) / 12;
    validate_header(&header, expected_depth, capacity)?;
    Ok((buf, header))
}

#[derive(Clone, Copy)]
struct LogicalSpan {
    min: u64,
    max_end: u64,
}

fn validate_canonical_leaf(
    buf: &[u8],
    header: &Ext4ExtentHeader,
    sb: &super::superblock::Ext4SuperBlock,
    physical_claimed: &mut Vec<BlockRange>,
) -> Result<(bool, Option<LogicalSpan>), ExtentError> {
    let mut canonical = true;
    let mut minimum = u64::MAX;
    let mut maximum_end = 0u64;
    let mut previous_start = 0u64;
    let mut previous_end = 0u64;
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let extent = Ext4Extent::parse(&buf[off..off + 12]);
        let len = extent.length() as u64;
        let start = extent.ee_block as u64;
        let end = start.checked_add(len).ok_or(ExtentError::Corrupt)?;
        let physical = extent.physical_block();
        let physical_end = physical.checked_add(len).ok_or(ExtentError::Corrupt)?;
        if len == 0
            || end > u32::MAX as u64 + 1
            || !valid_fs_block(sb, physical)
            || physical_end > sb.blocks_count
            || physical_end > EXT4_PHYSICAL_BLOCK_LIMIT
        {
            return Err(ExtentError::Corrupt);
        }
        physical_claimed.push(BlockRange {
            start: physical,
            len,
        });
        if i != 0 && (start <= previous_start || start < previous_end) {
            canonical = false;
        }
        previous_start = start;
        previous_end = end;
        minimum = minimum.min(start);
        maximum_end = maximum_end.max(end);
    }
    let span = if minimum == u64::MAX {
        None
    } else {
        Some(LogicalSpan {
            min: minimum,
            max_end: maximum_end,
        })
    };
    Ok((canonical, span))
}

#[allow(clippy::too_many_arguments)]
fn validate_canonical_node(
    bdev: &dyn crate::devices::BlockDevice,
    cache: &BlockCache,
    sb: &super::superblock::Ext4SuperBlock,
    block: u64,
    depth: u16,
    stable: &dyn Fn() -> bool,
    physical_claimed: &mut Vec<BlockRange>,
) -> Result<(bool, Option<LogicalSpan>), ExtentError> {
    if !valid_fs_block(sb, block) {
        return Err(ExtentError::Corrupt);
    }
    physical_claimed.push(BlockRange {
        start: block,
        len: 1,
    });
    let (buf, header) = read_extent_node_checked_shared(bdev, cache, sb, block, depth, stable)?;
    if depth == 0 {
        return validate_canonical_leaf(&buf, &header, sb, physical_claimed);
    }

    let mut canonical = header.eh_entries != 0;
    let mut first_min = None;
    let mut previous_key = 0u32;
    let mut previous_max_end = 0u64;
    for position in 0..header.eh_entries as usize {
        let off = 12 + position * 12;
        let index = Ext4ExtentIdx::parse(&buf[off..off + 12]);
        if position != 0 && index.ei_block <= previous_key {
            canonical = false;
        }
        previous_key = index.ei_block;
        let (child_canonical, child_span) = validate_canonical_node(
            bdev,
            cache,
            sb,
            index.leaf_block(),
            depth - 1,
            stable,
            physical_claimed,
        )?;
        canonical &= child_canonical;
        let Some(child_span) = child_span else {
            canonical = false;
            continue;
        };
        if index.ei_block as u64 != child_span.min {
            canonical = false;
        }
        if position != 0 && previous_max_end > child_span.min {
            canonical = false;
        }
        if first_min.is_none() {
            first_min = Some(child_span.min);
        }
        previous_max_end = previous_max_end.max(child_span.max_end);
    }
    Ok((
        canonical,
        first_min.map(|min| LogicalSpan {
            min,
            max_end: previous_max_end,
        }),
    ))
}

/// Perform the one complete structural/canonical check used to resolve an
/// inode's runtime `Unknown` state.  This is never called again after the inode
/// publishes either `Fast` or `Legacy`.
pub fn extent_tree_is_canonical(
    bdev: &dyn crate::devices::BlockDevice,
    inode: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
) -> Result<bool, ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    // A genuinely blockless sparse regular inode has no extent graph to order.
    // Reads map it as holes and the first writer installs a canonical empty
    // root.  Inline payloads, symlinks and legacy direct maps are not extent
    // trees and must not be silently classified as a fast empty mapping.
    if !inode.has_extents() {
        return if is_blockless_sparse_regular(inode) {
            Ok(true)
        } else {
            Err(ExtentError::Corrupt)
        };
    }
    let root = i_block_as_bytes(&inode.i_block, 60);
    let header = Ext4ExtentHeader::from_bytes(&root[..12]);
    if header.eh_depth > 2 {
        return Err(ExtentError::Corrupt);
    }
    validate_header(&header, header.eh_depth, 4)?;
    let mut physical_claimed = Vec::new();
    let canonical = if header.is_leaf() {
        validate_canonical_leaf(root, &header, sb, &mut physical_claimed)?.0
    } else {
        let mut canonical = header.eh_entries != 0;
        let mut first_min = None;
        let mut previous_key = 0u32;
        let mut previous_max_end = 0u64;
        for position in 0..header.eh_entries as usize {
            let off = 12 + position * 12;
            let index = Ext4ExtentIdx::parse(&root[off..off + 12]);
            if position != 0 && index.ei_block <= previous_key {
                canonical = false;
            }
            previous_key = index.ei_block;
            let (child_canonical, child_span) = validate_canonical_node(
                bdev,
                cache,
                sb,
                index.leaf_block(),
                header.eh_depth - 1,
                stable,
                &mut physical_claimed,
            )?;
            canonical &= child_canonical;
            let Some(child_span) = child_span else {
                canonical = false;
                continue;
            };
            if index.ei_block as u64 != child_span.min {
                canonical = false;
            }
            if position != 0 && previous_max_end > child_span.min {
                canonical = false;
            }
            if first_min.is_none() {
                first_min = Some(child_span.min);
            }
            previous_max_end = previous_max_end.max(child_span.max_end);
        }
        canonical && first_min.is_some()
    };
    physical_claimed.sort_unstable_by_key(|range| range.start);
    for pair in physical_claimed.windows(2) {
        let previous_end = pair[0]
            .start
            .checked_add(pair[0].len)
            .ok_or(ExtentError::Corrupt)?;
        if previous_end > pair[1].start {
            return Err(ExtentError::Corrupt);
        }
    }
    if stable() {
        Ok(canonical)
    } else {
        Err(ExtentError::Corrupt)
    }
}

/// Install the canonical empty extent root for a genuinely blockless regular
/// inode.  A sparse regular file may have non-zero i_size while owning no
/// blocks, so size is preserved.  Inline data, symlinks and any legacy direct
/// pointer are rejected because replacing i_block would lose payload.
pub fn initialize_empty_extent_tree(
    inode: &mut super::inode_table::Ext4InodeDisk,
) -> Result<(), ExtentError> {
    if inode.has_extents() {
        return Ok(());
    }
    if !is_blockless_sparse_regular(inode) {
        return Err(ExtentError::Corrupt);
    }
    inode.i_block.fill(0);
    let header = Ext4ExtentHeader {
        eh_magic: EXT4_EXT_MAGIC,
        eh_entries: 0,
        eh_max: 4,
        eh_depth: 0,
        eh_generation: 0,
    };
    header.write_bytes(&mut i_block_as_bytes_mut(&mut inode.i_block)[..12]);
    inode.i_flags |= EXT4_EXTENTS_FL;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_rebuild_node(
    bdev: &dyn crate::devices::BlockDevice,
    cache: &BlockCache,
    sb: &super::superblock::Ext4SuperBlock,
    block: u64,
    depth: u16,
    stable: &dyn Fn() -> bool,
    physical_claimed: &mut BTreeMap<u64, u64>,
    logical_claimed: &mut BTreeMap<u64, u64>,
    metadata: &mut Vec<u64>,
    extents: &mut Vec<Ext4Extent>,
) -> Result<(), ExtentError> {
    claim_physical_range(physical_claimed, sb, block, 1)?;
    metadata.push(block);
    let (buf, header) = read_extent_node_checked_shared(bdev, cache, sb, block, depth, stable)?;
    if depth == 0 {
        for position in 0..header.eh_entries as usize {
            let off = 12 + position * 12;
            let extent = Ext4Extent::parse(&buf[off..off + 12]);
            let len = extent.length() as u64;
            claim_logical_range(logical_claimed, extent.ee_block as u64, len)?;
            claim_physical_range(physical_claimed, sb, extent.physical_block(), len)?;
            extents.push(extent);
        }
        return Ok(());
    }
    for position in 0..header.eh_entries as usize {
        let off = 12 + position * 12;
        let index = Ext4ExtentIdx::parse(&buf[off..off + 12]);
        collect_rebuild_node(
            bdev,
            cache,
            sb,
            index.leaf_block(),
            depth - 1,
            stable,
            physical_claimed,
            logical_claimed,
            metadata,
            extents,
        )?;
    }
    Ok(())
}

fn rollback_rebuild_allocations(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    allocated: Vec<u64>,
) {
    for block in allocated.into_iter().rev() {
        let released = super::bitmap::free_block(bdev, sb, fs, cache, block);
        assert!(released, "extent rebuild rollback lost allocated block");
    }
}

/// Prepared copy-on-write replacement for one legacy extent graph.  Every
/// external node in `new_nodes` lives in a freshly allocated block; the old
/// graph remains byte-for-byte untouched until the caller publishes the new
/// inode root.
pub struct CanonicalExtentTransaction {
    new_root: [u32; 15],
    new_nodes: Vec<(u64, Vec<u8>)>,
    new_metadata: Vec<u64>,
    old_metadata: Vec<u64>,
    released_data: Vec<BlockRange>,
    new_i_blocks_lo: u32,
    published: bool,
}

impl CanonicalExtentTransaction {
    /// Store the complete new external graph, then install its root and exact
    /// metadata accounting in the caller's locked in-memory inode.  This phase
    /// has no fallible operation; the caller must persist the inode before
    /// invoking `commit_cleanup`.
    pub fn publish(
        &mut self,
        bdev: &dyn crate::devices::BlockDevice,
        sb: &super::superblock::Ext4SuperBlock,
        inode: &mut super::inode_table::Ext4InodeDisk,
        cache: &BlockCache,
    ) {
        assert!(!self.published, "extent COW transaction published twice");
        assert_eq!(
            self.new_nodes.len(),
            self.new_metadata.len(),
            "extent COW did not prepare every allocated metadata node"
        );
        for (block, buf) in self.new_nodes.drain(..) {
            store_extent_node(bdev, sb, inode, cache, block, buf);
        }
        inode.i_block = self.new_root;
        inode.i_blocks_lo = self.new_i_blocks_lo;
        self.published = true;
    }

    /// Complete a published transaction only after the caller has persisted
    /// the new inode root.  All old external nodes can now be released without
    /// any on-disk or runtime root referring to them.
    pub fn commit_cleanup(
        self,
        bdev: &dyn crate::devices::BlockDevice,
        sb: &super::superblock::Ext4SuperBlock,
        fs: &super::Ext4FileSystem,
        cache: &BlockCache,
    ) {
        assert!(
            self.published,
            "extent COW cleanup before inode-root publication"
        );
        for block in self.old_metadata {
            let released = super::bitmap::free_block(bdev, sb, fs, cache, block);
            assert!(
                released,
                "canonical extent COW found free old metadata block"
            );
        }
        release_ranges(bdev, sb, fs, cache, self.released_data);
    }

    /// Abort a transaction which has not published its inode root.  Only the
    /// fresh COW blocks are released; the old root and every old node remain
    /// unchanged and reachable.
    pub fn abort(
        self,
        bdev: &dyn crate::devices::BlockDevice,
        sb: &super::superblock::Ext4SuperBlock,
        fs: &super::Ext4FileSystem,
        cache: &BlockCache,
    ) {
        assert!(
            !self.published,
            "cannot abort a published extent COW transaction"
        );
        rollback_rebuild_allocations(bdev, sb, fs, cache, self.new_metadata);
    }
}

struct CollectedExtentGraph {
    generation: u32,
    old_metadata: Vec<u64>,
    extents: Vec<Ext4Extent>,
}

fn collect_extent_graph(
    bdev: &dyn crate::devices::BlockDevice,
    inode: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
) -> Result<CollectedExtentGraph, ExtentError> {
    if !stable() || !inode.has_extents() {
        return Err(ExtentError::Corrupt);
    }
    let root = i_block_as_bytes(&inode.i_block, 60);
    let root_header = Ext4ExtentHeader::from_bytes(&root[..12]);
    if root_header.eh_depth > 2 {
        return Err(ExtentError::Corrupt);
    }
    validate_header(&root_header, root_header.eh_depth, 4)?;

    let mut physical_claimed = BTreeMap::new();
    let mut logical_claimed = BTreeMap::new();
    let mut old_metadata = Vec::new();
    let mut extents = Vec::new();
    if root_header.is_leaf() {
        for position in 0..root_header.eh_entries as usize {
            let off = 12 + position * 12;
            let extent = Ext4Extent::parse(&root[off..off + 12]);
            let len = extent.length() as u64;
            claim_logical_range(&mut logical_claimed, extent.ee_block as u64, len)?;
            claim_physical_range(&mut physical_claimed, sb, extent.physical_block(), len)?;
            extents.push(extent);
        }
    } else {
        for position in 0..root_header.eh_entries as usize {
            let off = 12 + position * 12;
            let index = Ext4ExtentIdx::parse(&root[off..off + 12]);
            collect_rebuild_node(
                bdev,
                cache,
                sb,
                index.leaf_block(),
                root_header.eh_depth - 1,
                stable,
                &mut physical_claimed,
                &mut logical_claimed,
                &mut old_metadata,
                &mut extents,
            )?;
        }
    }
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    extents.sort_unstable_by_key(|extent| extent.ee_block);
    let mut normalized = Vec::with_capacity(extents.len());
    for extent in extents {
        push_extent_run(
            &mut normalized,
            extent.ee_block as u64,
            extent.physical_block(),
            extent.length() as u64,
            extent.is_unwritten(),
        )?;
    }
    Ok(CollectedExtentGraph {
        generation: root_header.eh_generation,
        old_metadata,
        extents: normalized,
    })
}

fn prepare_extent_rewrite(
    bdev: &dyn crate::devices::BlockDevice,
    inode: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
    graph: CollectedExtentGraph,
    extents: Vec<Ext4Extent>,
    released_data: Vec<BlockRange>,
) -> Result<CanonicalExtentTransaction, ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    let block_size = sb.block_size();
    let leaf_capacity = (block_size.saturating_sub(12)) / 12;
    if leaf_capacity == 0 {
        return Err(ExtentError::Corrupt);
    }
    let leaf_count = if extents.len() <= 4 {
        0
    } else {
        extents.len().saturating_add(leaf_capacity - 1) / leaf_capacity
    };
    let mid_capacity = leaf_capacity;
    let mid_count = if leaf_count <= 4 {
        0
    } else {
        leaf_count.saturating_add(mid_capacity - 1) / mid_capacity
    };
    if mid_count > 4 {
        return Err(ExtentError::NoSpace);
    }
    let required_metadata = leaf_count + mid_count;
    let removed_data_blocks = released_data.iter().try_fold(0u64, |total, range| {
        total.checked_add(range.len).ok_or(ExtentError::Corrupt)
    })?;
    let without_old_metadata = checked_i_blocks_sub(
        inode.i_blocks_lo,
        graph.old_metadata.len() as u64,
        block_size,
    )?;
    let without_released_data =
        checked_i_blocks_sub(without_old_metadata, removed_data_blocks, block_size)?;
    let new_i_blocks = checked_i_blocks_add(without_released_data, required_metadata, block_size)?;

    let mut new_metadata = Vec::with_capacity(required_metadata);
    while new_metadata.len() < required_metadata {
        match alloc_tracked_block(bdev, sb, fs, cache, None, &mut new_metadata) {
            Ok(_) => {}
            Err(error) => {
                rollback_rebuild_allocations(bdev, sb, fs, cache, new_metadata);
                return Err(error);
            }
        }
    }

    let prepared = (|| -> Result<([u32; 15], Vec<(u64, Vec<u8>)>), ExtentError> {
        if extents.len() <= 4 {
            let mut root = [0u32; 15];
            let header = Ext4ExtentHeader {
                eh_magic: EXT4_EXT_MAGIC,
                eh_entries: 0,
                eh_max: 4,
                eh_depth: 0,
                eh_generation: graph.generation.wrapping_add(1),
            };
            header.write_bytes(&mut i_block_as_bytes_mut(&mut root)[..12]);
            rewrite_leaf_node(i_block_as_bytes_mut(&mut root), header, &extents)?;
            return Ok((root, Vec::new()));
        }

        let leaf_blocks = &new_metadata[..leaf_count];
        let mut nodes = Vec::with_capacity(required_metadata);
        let mut leaf_indexes = Vec::with_capacity(leaf_count);
        for (position, chunk) in extents.chunks(leaf_capacity).enumerate() {
            let block = leaf_blocks[position];
            nodes.push((block, make_leaf_node(block_size, chunk)?));
            leaf_indexes.push(extent_index(chunk[0].ee_block, block));
        }
        if leaf_count <= 4 {
            let root = make_root_indexes(1, graph.generation.wrapping_add(1), &mut leaf_indexes)?;
            return Ok((root, nodes));
        }

        let mid_blocks = &new_metadata[leaf_count..required_metadata];
        let mut root_indexes = Vec::with_capacity(mid_count);
        for (position, chunk) in leaf_indexes.chunks(mid_capacity).enumerate() {
            let block = mid_blocks[position];
            let mut indexes = chunk.to_vec();
            let minimum = indexes[0].ei_block;
            nodes.push((block, make_index_node(block_size, 1, &mut indexes)?));
            root_indexes.push(extent_index(minimum, block));
        }
        let root = make_root_indexes(2, graph.generation.wrapping_add(1), &mut root_indexes)?;
        Ok((root, nodes))
    })();
    let (new_root, nodes) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            rollback_rebuild_allocations(bdev, sb, fs, cache, new_metadata);
            return Err(error);
        }
    };
    if !stable() {
        rollback_rebuild_allocations(bdev, sb, fs, cache, new_metadata);
        return Err(ExtentError::Corrupt);
    }
    Ok(CanonicalExtentTransaction {
        new_root,
        new_nodes: nodes,
        new_metadata,
        old_metadata: graph.old_metadata,
        released_data,
        new_i_blocks_lo: new_i_blocks,
        published: false,
    })
}

/// Prepare a copy-on-write canonical depth-0/1/2 replacement for a
/// structurally valid legacy tree.  The caller holds the inode's data-resize
/// and disk-inode locks and has made its data generation odd.  This function
/// never mutates `inode` or any old external node.
pub fn prepare_canonical_extent_tree(
    bdev: &dyn crate::devices::BlockDevice,
    inode: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
) -> Result<CanonicalExtentTransaction, ExtentError> {
    let graph = collect_extent_graph(bdev, inode, sb, cache, stable)?;
    let extents = graph.extents.clone();
    prepare_extent_rewrite(
        bdev,
        inode,
        sb,
        fs,
        cache,
        stable,
        graph,
        extents,
        Vec::new(),
    )
}

/// Logical extent transformation used by the block-aligned core of
/// fallocate(2).  Byte-granular boundary clearing is performed by the inode
/// before publishing one of these metadata transactions.
#[derive(Clone, Copy)]
pub enum ExtentRangeEdit {
    Punch { start: u64, end: u64 },
    MarkUnwritten { start: u64, end: u64 },
    Collapse { start: u64, end: u64 },
    Insert { at: u64, blocks: u64 },
}

/// Prepare an atomic COW replacement of the complete extent graph.  Removed
/// data blocks are deliberately retained until the new inode root is durable;
/// a crash can therefore leak old blocks but can never publish pointers to
/// already reallocated storage.
pub fn prepare_extent_range_edit(
    bdev: &dyn crate::devices::BlockDevice,
    inode: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
    edit: ExtentRangeEdit,
) -> Result<CanonicalExtentTransaction, ExtentError> {
    let graph = collect_extent_graph(bdev, inode, sb, cache, stable)?;
    let mut rewritten = Vec::with_capacity(graph.extents.len().saturating_add(2));
    let mut released_data = Vec::new();

    match edit {
        ExtentRangeEdit::Punch { start, end }
        | ExtentRangeEdit::MarkUnwritten { start, end }
        | ExtentRangeEdit::Collapse { start, end }
            if start >= end =>
        {
            return Err(ExtentError::Corrupt);
        }
        ExtentRangeEdit::Insert { blocks: 0, .. } => return Err(ExtentError::Corrupt),
        _ => {}
    }

    for extent in graph.extents.iter().copied() {
        let logical = extent.ee_block as u64;
        let len = extent.length() as u64;
        let logical_end = logical.checked_add(len).ok_or(ExtentError::Corrupt)?;
        let physical = extent.physical_block();
        let unwritten = extent.is_unwritten();

        match edit {
            ExtentRangeEdit::Punch { start, end } => {
                if logical_end <= start || logical >= end {
                    push_extent_run(&mut rewritten, logical, physical, len, unwritten)?;
                    continue;
                }
                let overlap_start = core::cmp::max(logical, start);
                let overlap_end = core::cmp::min(logical_end, end);
                if logical < overlap_start {
                    push_extent_run(
                        &mut rewritten,
                        logical,
                        physical,
                        overlap_start - logical,
                        unwritten,
                    )?;
                }
                released_data.push(BlockRange {
                    start: physical + (overlap_start - logical),
                    len: overlap_end - overlap_start,
                });
                if overlap_end < logical_end {
                    push_extent_run(
                        &mut rewritten,
                        overlap_end,
                        physical + (overlap_end - logical),
                        logical_end - overlap_end,
                        unwritten,
                    )?;
                }
            }
            ExtentRangeEdit::MarkUnwritten { start, end } => {
                if logical_end <= start || logical >= end {
                    push_extent_run(&mut rewritten, logical, physical, len, unwritten)?;
                    continue;
                }
                let overlap_start = core::cmp::max(logical, start);
                let overlap_end = core::cmp::min(logical_end, end);
                if logical < overlap_start {
                    push_extent_run(
                        &mut rewritten,
                        logical,
                        physical,
                        overlap_start - logical,
                        unwritten,
                    )?;
                }
                push_extent_run(
                    &mut rewritten,
                    overlap_start,
                    physical + (overlap_start - logical),
                    overlap_end - overlap_start,
                    true,
                )?;
                if overlap_end < logical_end {
                    push_extent_run(
                        &mut rewritten,
                        overlap_end,
                        physical + (overlap_end - logical),
                        logical_end - overlap_end,
                        unwritten,
                    )?;
                }
            }
            ExtentRangeEdit::Collapse { start, end } => {
                let shift = end - start;
                if logical_end <= start {
                    push_extent_run(&mut rewritten, logical, physical, len, unwritten)?;
                    continue;
                }
                if logical >= end {
                    push_extent_run(&mut rewritten, logical - shift, physical, len, unwritten)?;
                    continue;
                }
                let overlap_start = core::cmp::max(logical, start);
                let overlap_end = core::cmp::min(logical_end, end);
                if logical < overlap_start {
                    push_extent_run(
                        &mut rewritten,
                        logical,
                        physical,
                        overlap_start - logical,
                        unwritten,
                    )?;
                }
                released_data.push(BlockRange {
                    start: physical + (overlap_start - logical),
                    len: overlap_end - overlap_start,
                });
                if overlap_end < logical_end {
                    push_extent_run(
                        &mut rewritten,
                        overlap_end - shift,
                        physical + (overlap_end - logical),
                        logical_end - overlap_end,
                        unwritten,
                    )?;
                }
            }
            ExtentRangeEdit::Insert { at, blocks } => {
                if logical_end <= at {
                    push_extent_run(&mut rewritten, logical, physical, len, unwritten)?;
                } else if logical >= at {
                    let shifted = logical.checked_add(blocks).ok_or(ExtentError::NoSpace)?;
                    push_extent_run(&mut rewritten, shifted, physical, len, unwritten)?;
                } else {
                    push_extent_run(&mut rewritten, logical, physical, at - logical, unwritten)?;
                    let shifted = at.checked_add(blocks).ok_or(ExtentError::NoSpace)?;
                    push_extent_run(
                        &mut rewritten,
                        shifted,
                        physical + (at - logical),
                        logical_end - at,
                        unwritten,
                    )?;
                }
            }
        }
    }

    prepare_extent_rewrite(
        bdev,
        inode,
        sb,
        fs,
        cache,
        stable,
        graph,
        rewritten,
        released_data,
    )
}

/// Collect the complete current extent graph under the caller's stable inode
/// resize/version boundary.  This is intentionally a checked walk rather than
/// a logical-block loop: sparse files stay O(number of extents), and depth-2
/// metadata nodes themselves become explicit fsync targets.
pub fn collect_sync_layout(
    bdev: &dyn crate::devices::BlockDevice,
    inode: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
) -> Result<ExtentSyncLayout, ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    if !inode.has_extents() {
        return Ok(ExtentSyncLayout::default());
    }
    let root = i_block_as_bytes(&inode.i_block, 60);
    let root_header = Ext4ExtentHeader::from_bytes(&root[..12]);
    if root_header.eh_depth > 2 {
        return Err(ExtentError::Corrupt);
    }
    validate_header(&root_header, root_header.eh_depth, 4)?;

    let mut layout = ExtentSyncLayout::default();
    let mut logical_claims = BTreeMap::new();
    let mut physical_claims = BTreeMap::new();
    if root_header.is_leaf() {
        collect_sync_leaf(
            root,
            &root_header,
            sb,
            stable,
            &mut logical_claims,
            &mut physical_claims,
            &mut layout.data_ranges,
        )?;
    } else {
        let indexes = parse_indexes_checked(root, &root_header, sb)?;
        for index in indexes {
            collect_sync_node(
                bdev,
                cache,
                sb,
                index.leaf_block(),
                root_header.eh_depth - 1,
                stable,
                &mut logical_claims,
                &mut physical_claims,
                &mut layout,
            )?;
        }
    }
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    layout.data_ranges.sort_unstable_by_key(|range| range.0);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(layout.data_ranges.len());
    for (start, len) in layout.data_ranges.drain(..) {
        if let Some(last) = merged.last_mut() {
            if last.0.checked_add(last.1) == Some(start) {
                last.1 = last.1.checked_add(len).ok_or(ExtentError::Corrupt)?;
                continue;
            }
        }
        merged.push((start, len));
    }
    layout.data_ranges = merged;
    Ok(layout)
}

fn collect_sync_node(
    bdev: &dyn crate::devices::BlockDevice,
    cache: &BlockCache,
    sb: &super::superblock::Ext4SuperBlock,
    block: u64,
    depth: u16,
    stable: &dyn Fn() -> bool,
    logical_claims: &mut BTreeMap<u64, u64>,
    physical_claims: &mut BTreeMap<u64, u64>,
    layout: &mut ExtentSyncLayout,
) -> Result<(), ExtentError> {
    if !layout.exact_blocks.insert(block) {
        return Err(ExtentError::Corrupt);
    }
    let (buf, header) = read_extent_node_checked_shared(bdev, cache, sb, block, depth, stable)?;
    if depth == 0 {
        return collect_sync_leaf(
            &buf,
            &header,
            sb,
            stable,
            logical_claims,
            physical_claims,
            &mut layout.data_ranges,
        );
    }
    for index in parse_indexes_checked(&buf, &header, sb)? {
        collect_sync_node(
            bdev,
            cache,
            sb,
            index.leaf_block(),
            depth - 1,
            stable,
            logical_claims,
            physical_claims,
            layout,
        )?;
    }
    Ok(())
}

fn collect_sync_leaf(
    buf: &[u8],
    header: &Ext4ExtentHeader,
    sb: &super::superblock::Ext4SuperBlock,
    stable: &dyn Fn() -> bool,
    logical_claims: &mut BTreeMap<u64, u64>,
    physical_claims: &mut BTreeMap<u64, u64>,
    ranges: &mut Vec<(u64, u64)>,
) -> Result<(), ExtentError> {
    let (entries, _) = parse_leaf_entries_checked(buf, header, sb, u32::MAX, stable)?;
    for extent in entries {
        let len = extent.length() as u64;
        claim_logical_range(logical_claims, extent.ee_block as u64, len)?;
        claim_physical_range(physical_claims, sb, extent.physical_block(), len)?;
        ranges.push((extent.physical_block(), len));
    }
    Ok(())
}

/// ★ Phase F3: 确保指定逻辑块已映射。
///
/// Strong ownership contract:
/// - `Ok(phys)`: the returned block is mapped; this function owns and commits
///   every data/metadata allocation and updates `i_blocks` for all of them.
/// - `Err(_)`: `inode_disk` is restored to its entry snapshot and every block
///   allocated by this call has been freed.  The caller must not free anything.
/// - an already mapped block is returned without allocation or accounting.
///
/// `goal` is used only for the data block; extent-node blocks use ordinary
/// allocation.  The caller serializes mutation of `inode_disk` and persists it
/// with `write_inode` after success.
pub fn ensure_block_mapped(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    logical_block: u32,
    cache: &BlockCache,
    goal: Option<u64>,
    initial_contents: Option<Vec<u8>>,
    unwritten: bool,
    stable: &dyn Fn() -> bool,
    mode: ExtentLookupMode,
) -> Result<u64, ExtentError> {
    let block_size = sb.block_size();

    // A new RyOS inode is initialized with a valid empty extent root by
    // create().  Silently replacing an invalid root on an existing inode would
    // orphan all blocks reachable from the old tree, so reject it instead.
    let root = Ext4ExtentHeader::from_i_block(&inode_disk.i_block);
    if !inode_disk.has_extents()
        || root.eh_magic != EXT4_EXT_MAGIC
        || root.eh_depth > 2
        || root.eh_max == 0
        || root.eh_max > 4
        || root.eh_entries > root.eh_max
        || root.eh_entries > 4
    {
        return Err(ExtentError::Corrupt);
    }
    if let Some(mapping) =
        map_block_stable(bdev, inode_disk, sb, logical_block, cache, stable, mode)?
    {
        return match mapping {
            ExtentMapping::Initialized(physical) => Ok(physical),
            ExtentMapping::Unwritten(physical) if unwritten => Ok(physical),
            // Directory growth and hole insertion must never write stale
            // contents through an unwritten mapping.  Regular-file writes use
            // initialize_unwritten_block(), which performs zero-based RMW and
            // publishes the initialized split only after the data is ready.
            ExtentMapping::Unwritten(_) => Err(ExtentError::Corrupt),
        };
    }

    let before = inode_disk.clone();
    let mut allocated = Vec::new();
    let data_phys = match alloc_tracked_block(bdev, sb, fs, cache, goal, &mut allocated) {
        Ok(block) => block,
        Err(error) => return Err(error),
    };
    let contents = match initial_contents {
        Some(contents) if contents.len() == block_size => contents,
        Some(_) => {
            rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
            return Err(ExtentError::Corrupt);
        }
        None => vec![0u8; block_size],
    };
    if !stable() || !valid_fs_block(sb, data_phys) {
        rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
        return Err(ExtentError::Corrupt);
    }
    let preflight = match prepare_insertion(
        bdev,
        inode_disk,
        sb,
        logical_block,
        data_phys,
        cache,
        unwritten,
        stable,
    ) {
        Ok(preflight) => preflight,
        Err(error) => {
            rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
            return Err(error);
        }
    };
    let expected_allocations = match 1usize.checked_add(preflight.metadata_blocks) {
        Some(allocations) => allocations,
        None => {
            rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
            return Err(ExtentError::NoSpace);
        }
    };
    let prechecked_i_blocks =
        match checked_i_blocks_add(inode_disk.i_blocks_lo, expected_allocations, block_size) {
            Ok(account) => account,
            Err(error) => {
                rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
                return Err(error);
            }
        };
    // Publish a complete, zero-based cache image before any extent leaf or
    // inode root can make the block reachable.  This prevents a concurrent
    // runtime reader from observing bytes left by the previous owner without
    // forcing every ordinary first write through to the device.  As elsewhere
    // in this non-journaled write-back path, crash ordering is not guaranteed;
    // unwritten-extent conversion uses the stronger write-through protocol.
    if !unwritten {
        cache.store_block(bdev, data_phys, contents);
    }
    match ensure_with_block(
        bdev,
        inode_disk,
        sb,
        fs,
        logical_block,
        cache,
        data_phys,
        &mut allocated,
        stable,
        preflight,
    ) {
        Ok(()) => {
            assert_eq!(
                allocated.len(),
                expected_allocations,
                "extent insertion allocation count diverged from preflight"
            );
            let committed_i_blocks =
                checked_i_blocks_add(inode_disk.i_blocks_lo, allocated.len(), block_size)
                    .expect("prechecked extent insertion i_blocks overflowed during commit");
            assert_eq!(
                committed_i_blocks, prechecked_i_blocks,
                "extent insertion i_blocks result diverged from preflight"
            );
            inode_disk.i_blocks_lo = committed_i_blocks;
            Ok(data_phys)
        }
        Err(error) => {
            *inode_disk = before;
            rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
            Err(error)
        }
    }
}

fn checked_i_blocks_add(
    current: u32,
    blocks: usize,
    block_size: usize,
) -> Result<u32, ExtentError> {
    if block_size % 512 != 0 {
        return Err(ExtentError::Corrupt);
    }
    let sectors_per_block = u32::try_from(block_size / 512).map_err(|_| ExtentError::NoSpace)?;
    if sectors_per_block == 0 {
        return Err(ExtentError::Corrupt);
    }
    let blocks = u32::try_from(blocks).map_err(|_| ExtentError::NoSpace)?;
    let sectors = blocks
        .checked_mul(sectors_per_block)
        .ok_or(ExtentError::NoSpace)?;
    current.checked_add(sectors).ok_or(ExtentError::NoSpace)
}

fn checked_i_blocks_sub(current: u32, blocks: u64, block_size: usize) -> Result<u32, ExtentError> {
    if block_size % 512 != 0 {
        return Err(ExtentError::Corrupt);
    }
    let sectors_per_block = u64::try_from(block_size / 512).map_err(|_| ExtentError::Corrupt)?;
    if sectors_per_block == 0 {
        return Err(ExtentError::Corrupt);
    }
    let sectors = blocks
        .checked_mul(sectors_per_block)
        .ok_or(ExtentError::Corrupt)?;
    let sectors = u32::try_from(sectors).map_err(|_| ExtentError::Corrupt)?;
    current.checked_sub(sectors).ok_or(ExtentError::Corrupt)
}

/// Allocate one block owned by the current insertion transaction.  Only this
/// list is freed on rollback: walking the partially upgraded tree would also
/// visit and incorrectly free pre-existing file data.
fn alloc_tracked_block(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    goal: Option<u64>,
    allocated: &mut Vec<u64>,
) -> Result<u64, ExtentError> {
    let block =
        super::bitmap::alloc_block_goal(bdev, sb, fs, cache, goal).ok_or(ExtentError::NoSpace)?;
    if !valid_fs_block(sb, block) {
        let released = super::bitmap::free_block(bdev, sb, fs, cache, block);
        assert!(
            released,
            "extent allocator returned an unencodable block and rollback failed"
        );
        return Err(ExtentError::Corrupt);
    }
    allocated.push(block);
    Ok(block)
}

fn ensure_with_block(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    logical_block: u32,
    cache: &BlockCache,
    new_phys: u64,
    allocated: &mut Vec<u64>,
    stable: &dyn Fn() -> bool,
    preflight: InsertionPreflight,
) -> Result<(), ExtentError> {
    if !stable() || !valid_fs_block(sb, new_phys) {
        return Err(ExtentError::Corrupt);
    }
    let raw = i_block_as_bytes_mut(&mut inode_disk.i_block);
    let mut header = Ext4ExtentHeader::from_bytes(&raw[..12]);
    if header.eh_magic != EXT4_EXT_MAGIC
        || header.eh_depth > 2
        || header.eh_max == 0
        || header.eh_max > 4
        || header.eh_entries > header.eh_max
        || header.eh_entries > 4
    {
        return Err(ExtentError::Corrupt);
    }

    if header.is_leaf() {
        if preflight.leaf_block.is_some() {
            return Err(ExtentError::Corrupt);
        }
        match try_root_leaf_insert(inode_disk, &mut header, preflight.entries, stable)? {
            LeafInsert::Done => return Ok(()),
            LeafInsert::Full(entries) => {
                return upgrade_to_depth1(
                    bdev, inode_disk, sb, fs, cache, entries, allocated, stable,
                );
            }
        }
    }

    insert_into_indexed_tree(
        bdev,
        inode_disk,
        sb,
        fs,
        logical_block,
        cache,
        allocated,
        stable,
        preflight,
    )
}

/// Insert one initialized block into an inline root leaf.  The former code
/// appended by arrival time, which violated ext4's increasing-ee_block
/// invariant for random-offset writes.
fn try_root_leaf_insert(
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    header: &mut Ext4ExtentHeader,
    entries: Vec<Ext4Extent>,
    stable: &dyn Fn() -> bool,
) -> Result<LeafInsert, ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    let raw = i_block_as_bytes_mut(&mut inode_disk.i_block);
    if entries.len() <= header.eh_max as usize && entries.len() <= 4 {
        rewrite_leaf_node(raw, *header, &entries)?;
        *header = Ext4ExtentHeader::from_bytes(&raw[..12]);
        Ok(LeafInsert::Done)
    } else {
        Ok(LeafInsert::Full(entries))
    }
}

/// Upgrade an inline root leaf after inserting the fifth non-mergeable extent.
/// All entries are already canonical, so one external leaf can hold the whole
/// set and the root index key is its exact minimum.
fn upgrade_to_depth1(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    entries: Vec<Ext4Extent>,
    allocated: &mut Vec<u64>,
    stable: &dyn Fn() -> bool,
) -> Result<(), ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    let leaf_phys = alloc_tracked_block(bdev, sb, fs, cache, None, allocated)?;
    let block_size = sb.block_size();
    let old_header = Ext4ExtentHeader::from_i_block(&inode_disk.i_block);
    let leaf_buf = make_leaf_node(block_size, &entries)?;
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    let mut indexes = vec![extent_index(entries[0].ee_block, leaf_phys)];
    let root = make_root_indexes(1, old_header.eh_generation.wrapping_add(1), &mut indexes)?;
    store_extent_node(bdev, sb, inode_disk, cache, leaf_phys, leaf_buf);
    inode_disk.i_block = root;
    Ok(())
}

/// 叶内插入结果。
enum LeafInsert {
    /// The node was rewritten in place.
    Done,
    /// Canonical entries no longer fit and must be split by the parent.
    Full(Vec<Ext4Extent>),
}

#[inline]
fn merge_adjacent_extents(left: &mut Ext4Extent, right: Ext4Extent) -> bool {
    let left_len = left.length() as u64;
    let right_len = right.length() as u64;
    let max_len = if left.is_unwritten() {
        32767u64
    } else {
        32768u64
    };
    if left.is_unwritten() != right.is_unwritten()
        || left.ee_block as u64 + left_len != right.ee_block as u64
        || left.physical_block() + left_len != right.physical_block()
        || left_len + right_len > max_len
    {
        return false;
    }
    *left = make_extent(
        left.ee_block as u64,
        left.physical_block(),
        left_len + right_len,
        left.is_unwritten(),
    )
    .expect("validated adjacent extents produced an invalid merged extent");
    true
}

fn updated_leaf_entries(
    buf: &[u8],
    header: &Ext4ExtentHeader,
    sb: &super::superblock::Ext4SuperBlock,
    logical_block: u32,
    new_phys: u64,
    unwritten: bool,
    stable: &dyn Fn() -> bool,
) -> Result<Vec<Ext4Extent>, ExtentError> {
    if !header.is_leaf() || !stable() || !valid_fs_block(sb, new_phys) {
        return Err(ExtentError::Corrupt);
    }
    let (mut entries, existing) =
        parse_leaf_entries_checked(buf, header, sb, logical_block, stable)?;
    if existing.is_some()
        || entries.iter().any(|extent| {
            let start = extent.physical_block();
            let end = start + extent.length() as u64;
            new_phys >= start && new_phys < end
        })
    {
        return Err(ExtentError::Corrupt);
    }
    let insert_at = entries.partition_point(|extent| extent.ee_block < logical_block);
    entries.insert(
        insert_at,
        Ext4Extent {
            ee_block: logical_block,
            ee_len: if unwritten { 32769 } else { 1 },
            ee_start_hi: (new_phys >> 32) as u16,
            ee_start_lo: (new_phys & 0xFFFFFFFF) as u32,
        },
    );

    let mut merged_at = insert_at;
    if merged_at != 0 {
        let right = entries[merged_at];
        if merge_adjacent_extents(&mut entries[merged_at - 1], right) {
            entries.remove(merged_at);
            merged_at -= 1;
        }
    }
    if merged_at + 1 < entries.len() {
        let right = entries[merged_at + 1];
        if merge_adjacent_extents(&mut entries[merged_at], right) {
            entries.remove(merged_at + 1);
        }
    }
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    Ok(entries)
}

fn sort_indexes_strict(indexes: &mut Vec<Ext4ExtentIdx>) -> Result<(), ExtentError> {
    indexes.sort_unstable_by_key(|index| index.ei_block);
    for pair in indexes.windows(2) {
        if pair[0].ei_block == pair[1].ei_block {
            return Err(ExtentError::Corrupt);
        }
    }
    Ok(())
}

fn index_predecessor_or_first(indexes: &[Ext4ExtentIdx], logical_block: u32) -> Option<usize> {
    if indexes.is_empty() {
        return None;
    }
    let mut left = 0usize;
    let mut right = indexes.len();
    while left < right {
        let middle = left + (right - left) / 2;
        if indexes[middle].ei_block <= logical_block {
            left = middle + 1;
        } else {
            right = middle;
        }
    }
    Some(left.checked_sub(1).unwrap_or(0))
}

/// Exact read-only plan for one initialized extent insertion.
///
/// The data block has already been reserved, so this pass can validate the
/// complete target leaf, perform the insertion/merge exactly once, and count
/// all metadata allocations.  Commit consumes the staged entries directly;
/// it must not repeat the leaf parse and physical-range sort on this hot path.
struct InsertionPreflight {
    metadata_blocks: usize,
    leaf_block: Option<u64>,
    entries: Vec<Ext4Extent>,
}

fn prepare_insertion(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    logical_block: u32,
    new_phys: u64,
    cache: &BlockCache,
    unwritten: bool,
    stable: &dyn Fn() -> bool,
) -> Result<InsertionPreflight, ExtentError> {
    let root_header = Ext4ExtentHeader::from_i_block(&inode_disk.i_block);
    validate_header(&root_header, root_header.eh_depth, 4)?;
    if root_header.eh_depth > 2 {
        return Err(ExtentError::Corrupt);
    }
    if root_header.is_leaf() {
        let entries = updated_leaf_entries(
            i_block_as_bytes(&inode_disk.i_block, 60),
            &root_header,
            sb,
            logical_block,
            new_phys,
            unwritten,
            stable,
        )?;
        return Ok(InsertionPreflight {
            metadata_blocks: usize::from(entries.len() > root_header.eh_max as usize),
            leaf_block: None,
            entries,
        });
    }

    let mut root_indexes =
        parse_indexes_checked(i_block_as_bytes(&inode_disk.i_block, 60), &root_header, sb)?;
    sort_indexes_strict(&mut root_indexes)?;
    let root_position =
        index_predecessor_or_first(&root_indexes, logical_block).ok_or(ExtentError::Corrupt)?;
    if root_header.eh_depth == 1 {
        let leaf_block = root_indexes[root_position].leaf_block();
        let (leaf_buf, leaf_header) =
            read_extent_node_checked(bdev, cache, sb, leaf_block, 0, stable)?;
        let entries = updated_leaf_entries(
            &leaf_buf,
            &leaf_header,
            sb,
            logical_block,
            new_phys,
            unwritten,
            stable,
        )?;
        if entries.len() <= leaf_header.eh_max as usize {
            return Ok(InsertionPreflight {
                metadata_blocks: 0,
                leaf_block: Some(leaf_block),
                entries,
            });
        }
        let metadata_blocks = if root_indexes.len() < root_header.eh_max as usize {
            1
        } else {
            2
        };
        return Ok(InsertionPreflight {
            metadata_blocks,
            leaf_block: Some(leaf_block),
            entries,
        });
    }

    let mid_block = root_indexes[root_position].leaf_block();
    let (mid_buf, mid_header) = read_extent_node_checked(bdev, cache, sb, mid_block, 1, stable)?;
    let mut mid_indexes = parse_indexes_checked(&mid_buf, &mid_header, sb)?;
    sort_indexes_strict(&mut mid_indexes)?;
    let mid_position =
        index_predecessor_or_first(&mid_indexes, logical_block).ok_or(ExtentError::Corrupt)?;
    let leaf_block = mid_indexes[mid_position].leaf_block();
    let (leaf_buf, leaf_header) = read_extent_node_checked(bdev, cache, sb, leaf_block, 0, stable)?;
    let entries = updated_leaf_entries(
        &leaf_buf,
        &leaf_header,
        sb,
        logical_block,
        new_phys,
        unwritten,
        stable,
    )?;
    if entries.len() <= leaf_header.eh_max as usize {
        return Ok(InsertionPreflight {
            metadata_blocks: 0,
            leaf_block: Some(leaf_block),
            entries,
        });
    }
    let metadata_blocks = if mid_indexes.len() < mid_header.eh_max as usize {
        1
    } else if root_indexes.len() < root_header.eh_max as usize {
        2
    } else {
        return Err(ExtentError::NoSpace);
    };
    Ok(InsertionPreflight {
        metadata_blocks,
        leaf_block: Some(leaf_block),
        entries,
    })
}

fn apply_preflight_leaf_insert(
    leaf_buf: &mut [u8],
    leaf_header: Ext4ExtentHeader,
    entries: Vec<Ext4Extent>,
    stable: &dyn Fn() -> bool,
) -> Result<LeafInsert, ExtentError> {
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    if entries.len() <= leaf_header.eh_max as usize {
        rewrite_leaf_node(leaf_buf, leaf_header, &entries)?;
        Ok(LeafInsert::Done)
    } else {
        Ok(LeafInsert::Full(entries))
    }
}

/// Insert into a depth-1 or depth-2 tree while staging every metadata image.
/// No existing node is published until all required leaf/middle/root capacity
/// and allocations have succeeded, so the outer allocation rollback remains
/// valid on every error path.
fn insert_into_indexed_tree(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    logical_block: u32,
    cache: &BlockCache,
    allocated: &mut Vec<u64>,
    stable: &dyn Fn() -> bool,
    preflight: InsertionPreflight,
) -> Result<(), ExtentError> {
    let block_size = sb.block_size();
    let root_header = Ext4ExtentHeader::from_i_block(&inode_disk.i_block);
    validate_header(&root_header, root_header.eh_depth, 4)?;
    if root_header.eh_depth == 0 || root_header.eh_depth > 2 {
        return Err(ExtentError::Corrupt);
    }
    let root_raw = i_block_as_bytes(&inode_disk.i_block, 60);
    let mut root_indexes = parse_indexes_checked(root_raw, &root_header, sb)?;
    sort_indexes_strict(&mut root_indexes)?;
    let root_position =
        index_predecessor_or_first(&root_indexes, logical_block).ok_or(ExtentError::Corrupt)?;

    let mut existing_nodes: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut new_nodes: Vec<(u64, Vec<u8>)> = Vec::new();
    let planned_leaf = preflight.leaf_block.ok_or(ExtentError::Corrupt)?;
    let planned_entries = preflight.entries;

    if root_header.eh_depth == 1 {
        let leaf_block = root_indexes[root_position].leaf_block();
        if leaf_block != planned_leaf {
            return Err(ExtentError::Corrupt);
        }
        let (mut leaf_buf, leaf_header) =
            read_extent_node_checked(bdev, cache, sb, leaf_block, 0, stable)?;
        match apply_preflight_leaf_insert(&mut leaf_buf, leaf_header, planned_entries, stable)? {
            LeafInsert::Done => {
                let minimum = Ext4Extent::parse(&leaf_buf[12..24]).ee_block;
                update_index_min(&mut root_indexes, leaf_block, minimum)?;
                sort_indexes_strict(&mut root_indexes)?;
                existing_nodes.push((leaf_block, leaf_buf));
            }
            LeafInsert::Full(entries) => {
                let capacity = (block_size.saturating_sub(12)) / 12;
                let (left, right) =
                    split_for_two_nodes(&entries, leaf_header.eh_max as usize, capacity)?;
                let new_leaf = alloc_tracked_block(bdev, sb, fs, cache, None, allocated)?;
                rewrite_leaf_node(&mut leaf_buf, leaf_header, &left)?;
                let right_buf = make_leaf_node(block_size, &right)?;
                update_index_min(&mut root_indexes, leaf_block, left[0].ee_block)?;
                root_indexes.push(extent_index(right[0].ee_block, new_leaf));
                sort_indexes_strict(&mut root_indexes)?;
                existing_nodes.push((leaf_block, leaf_buf));
                new_nodes.push((new_leaf, right_buf));
            }
        }

        let new_root = if root_indexes.len() <= root_header.eh_max as usize {
            let mut root = inode_disk.i_block;
            rewrite_index_node(
                i_block_as_bytes_mut(&mut root),
                root_header,
                &mut root_indexes,
            )?;
            root
        } else {
            // Five leaf indexes fit in one external middle node.  Moving all of
            // them down together preserves their global logical partition.
            let mid_block = alloc_tracked_block(bdev, sb, fs, cache, None, allocated)?;
            let mid_buf = make_index_node(block_size, 1, &mut root_indexes)?;
            let mut indexes = vec![extent_index(root_indexes[0].ei_block, mid_block)];
            let root =
                make_root_indexes(2, root_header.eh_generation.wrapping_add(1), &mut indexes)?;
            new_nodes.push((mid_block, mid_buf));
            root
        };
        if !stable() {
            return Err(ExtentError::Corrupt);
        }
        for (block, buf) in new_nodes {
            store_extent_node(bdev, sb, inode_disk, cache, block, buf);
        }
        for (block, buf) in existing_nodes {
            store_extent_node(bdev, sb, inode_disk, cache, block, buf);
        }
        inode_disk.i_block = new_root;
        return Ok(());
    }

    // depth-2: root -> middle index -> leaf.
    let mid_block = root_indexes[root_position].leaf_block();
    let (mut mid_buf, mid_header) =
        read_extent_node_checked(bdev, cache, sb, mid_block, 1, stable)?;
    let mut mid_indexes = parse_indexes_checked(&mid_buf, &mid_header, sb)?;
    sort_indexes_strict(&mut mid_indexes)?;
    let mid_position =
        index_predecessor_or_first(&mid_indexes, logical_block).ok_or(ExtentError::Corrupt)?;
    let leaf_block = mid_indexes[mid_position].leaf_block();
    if leaf_block != planned_leaf {
        return Err(ExtentError::Corrupt);
    }
    let (mut leaf_buf, leaf_header) =
        read_extent_node_checked(bdev, cache, sb, leaf_block, 0, stable)?;
    match apply_preflight_leaf_insert(&mut leaf_buf, leaf_header, planned_entries, stable)? {
        LeafInsert::Done => {
            let minimum = Ext4Extent::parse(&leaf_buf[12..24]).ee_block;
            update_index_min(&mut mid_indexes, leaf_block, minimum)?;
            sort_indexes_strict(&mut mid_indexes)?;
            existing_nodes.push((leaf_block, leaf_buf));
        }
        LeafInsert::Full(entries) => {
            let capacity = (block_size.saturating_sub(12)) / 12;
            let (left, right) =
                split_for_two_nodes(&entries, leaf_header.eh_max as usize, capacity)?;
            let new_leaf = alloc_tracked_block(bdev, sb, fs, cache, None, allocated)?;
            rewrite_leaf_node(&mut leaf_buf, leaf_header, &left)?;
            let right_buf = make_leaf_node(block_size, &right)?;
            update_index_min(&mut mid_indexes, leaf_block, left[0].ee_block)?;
            mid_indexes.push(extent_index(right[0].ee_block, new_leaf));
            sort_indexes_strict(&mut mid_indexes)?;
            existing_nodes.push((leaf_block, leaf_buf));
            new_nodes.push((new_leaf, right_buf));
        }
    }

    if mid_indexes.len() <= mid_header.eh_max as usize {
        rewrite_index_node(&mut mid_buf, mid_header, &mut mid_indexes)?;
        update_index_min(&mut root_indexes, mid_block, mid_indexes[0].ei_block)?;
        sort_indexes_strict(&mut root_indexes)?;
        let mut root = inode_disk.i_block;
        rewrite_index_node(
            i_block_as_bytes_mut(&mut root),
            root_header,
            &mut root_indexes,
        )?;
        existing_nodes.push((mid_block, mid_buf));
        if !stable() {
            return Err(ExtentError::Corrupt);
        }
        for (block, buf) in new_nodes {
            store_extent_node(bdev, sb, inode_disk, cache, block, buf);
        }
        for (block, buf) in existing_nodes {
            store_extent_node(bdev, sb, inode_disk, cache, block, buf);
        }
        inode_disk.i_block = root;
        return Ok(());
    }

    if root_indexes.len() >= root_header.eh_max as usize {
        return Err(ExtentError::NoSpace);
    }
    let mid_capacity = (block_size.saturating_sub(12)) / 12;
    let (mut left_indexes, mut right_indexes) =
        split_for_two_nodes(&mid_indexes, mid_header.eh_max as usize, mid_capacity)?;
    let new_mid = alloc_tracked_block(bdev, sb, fs, cache, None, allocated)?;
    rewrite_index_node(&mut mid_buf, mid_header, &mut left_indexes)?;
    let right_mid_buf = make_index_node(block_size, 1, &mut right_indexes)?;
    update_index_min(&mut root_indexes, mid_block, left_indexes[0].ei_block)?;
    root_indexes.push(extent_index(right_indexes[0].ei_block, new_mid));
    sort_indexes_strict(&mut root_indexes)?;
    let mut root = inode_disk.i_block;
    rewrite_index_node(
        i_block_as_bytes_mut(&mut root),
        root_header,
        &mut root_indexes,
    )?;
    existing_nodes.push((mid_block, mid_buf));
    new_nodes.push((new_mid, right_mid_buf));
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    for (block, buf) in new_nodes {
        store_extent_node(bdev, sb, inode_disk, cache, block, buf);
    }
    for (block, buf) in existing_nodes {
        store_extent_node(bdev, sb, inode_disk, cache, block, buf);
    }
    inode_disk.i_block = root;
    Ok(())
}

struct MidLocation {
    block: u64,
    buf: Vec<u8>,
    header: Ext4ExtentHeader,
    indexes: Vec<Ext4ExtentIdx>,
}

enum UnwrittenLeafLocation {
    Root {
        header: Ext4ExtentHeader,
        entries: Vec<Ext4Extent>,
        target: usize,
    },
    External {
        root_header: Ext4ExtentHeader,
        root_indexes: Vec<Ext4ExtentIdx>,
        leaf_block: u64,
        leaf_buf: Vec<u8>,
        leaf_header: Ext4ExtentHeader,
        entries: Vec<Ext4Extent>,
        target: usize,
        mid: Option<MidLocation>,
    },
}

struct UnwrittenCommit {
    physical: u64,
    new_nodes: Vec<(u64, Vec<u8>)>,
    existing_nodes: Vec<(u64, Vec<u8>)>,
    new_i_block: Option<[u32; 15]>,
}

fn parse_indexes_checked(
    buf: &[u8],
    header: &Ext4ExtentHeader,
    sb: &super::superblock::Ext4SuperBlock,
) -> Result<Vec<Ext4ExtentIdx>, ExtentError> {
    if header.is_leaf() {
        return Err(ExtentError::Corrupt);
    }
    let mut indexes = Vec::with_capacity(header.eh_entries as usize);
    let mut children = Vec::with_capacity(header.eh_entries as usize);
    let mut previous_key = None;
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let idx = Ext4ExtentIdx::parse(&buf[off..off + 12]);
        let child = idx.leaf_block();
        if !valid_fs_block(sb, child)
            || previous_key.is_some_and(|previous| idx.ei_block <= previous)
        {
            return Err(ExtentError::Corrupt);
        }
        previous_key = Some(idx.ei_block);
        children.push(child);
        indexes.push(idx);
    }
    children.sort_unstable();
    if children.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(ExtentError::Corrupt);
    }
    Ok(indexes)
}

fn parse_leaf_entries_checked(
    buf: &[u8],
    header: &Ext4ExtentHeader,
    sb: &super::superblock::Ext4SuperBlock,
    logical_block: u32,
    stable: &dyn Fn() -> bool,
) -> Result<(Vec<Ext4Extent>, Option<usize>), ExtentError> {
    if !header.is_leaf() || !stable() {
        return Err(ExtentError::Corrupt);
    }
    let mut entries = Vec::with_capacity(header.eh_entries as usize);
    let mut physical = Vec::with_capacity(header.eh_entries as usize);
    let mut target = None;
    let mut previous_logical_end = 0u64;
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let ext = Ext4Extent::parse(&buf[off..off + 12]);
        let len = ext.length() as u64;
        let logical = ext.ee_block as u64;
        let end = logical.checked_add(len).ok_or(ExtentError::Corrupt)?;
        let physical_start = ext.physical_block();
        let physical_end = physical_start
            .checked_add(len)
            .ok_or(ExtentError::Corrupt)?;
        if len == 0
            || end > u32::MAX as u64 + 1
            || (i != 0 && logical < previous_logical_end)
            || !valid_fs_block(sb, physical_start)
            || physical_end > sb.blocks_count
            || physical_end > EXT4_PHYSICAL_BLOCK_LIMIT
        {
            return Err(ExtentError::Corrupt);
        }
        previous_logical_end = end;
        if logical_block as u64 >= ext.ee_block as u64 && (logical_block as u64) < end {
            if target.replace(i).is_some() {
                return Err(ExtentError::Corrupt);
            }
        }
        physical.push(BlockRange {
            start: physical_start,
            len,
        });
        entries.push(ext);
    }
    physical.sort_unstable_by_key(|range| range.start);
    for pair in physical.windows(2) {
        let previous_end = pair[0]
            .start
            .checked_add(pair[0].len)
            .ok_or(ExtentError::Corrupt)?;
        if previous_end > pair[1].start {
            return Err(ExtentError::Corrupt);
        }
    }
    if stable() {
        Ok((entries, target))
    } else {
        Err(ExtentError::Corrupt)
    }
}

fn locate_unwritten_leaf(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    logical_block: u32,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
) -> Result<UnwrittenLeafLocation, ExtentError> {
    if !stable() || !inode_disk.has_extents() {
        return Err(ExtentError::Corrupt);
    }
    let root = i_block_as_bytes(&inode_disk.i_block, 60);
    let root_header = Ext4ExtentHeader::from_bytes(&root[..12]);
    if root_header.eh_depth > 2 {
        return Err(ExtentError::Corrupt);
    }
    validate_header(&root_header, root_header.eh_depth, 4)?;
    if root_header.is_leaf() {
        let (entries, target) =
            parse_leaf_entries_checked(root, &root_header, sb, logical_block, stable)?;
        let target = target.ok_or(ExtentError::Corrupt)?;
        if !entries[target].is_unwritten() {
            return Err(ExtentError::Corrupt);
        }
        return Ok(UnwrittenLeafLocation::Root {
            header: root_header,
            entries,
            target,
        });
    }

    let root_indexes = parse_indexes_checked(root, &root_header, sb)?;
    if root_header.eh_depth == 1 {
        for idx in &root_indexes {
            let leaf_block = idx.leaf_block();
            let (leaf_buf, leaf_header) =
                read_extent_node_checked(bdev, cache, sb, leaf_block, 0, stable)?;
            let (entries, target) =
                parse_leaf_entries_checked(&leaf_buf, &leaf_header, sb, logical_block, stable)?;
            if let Some(target) = target {
                if !entries[target].is_unwritten() {
                    return Err(ExtentError::Corrupt);
                }
                return Ok(UnwrittenLeafLocation::External {
                    root_header,
                    root_indexes,
                    leaf_block,
                    leaf_buf,
                    leaf_header,
                    entries,
                    target,
                    mid: None,
                });
            }
        }
        return Err(ExtentError::Corrupt);
    }

    for root_idx in &root_indexes {
        let mid_block = root_idx.leaf_block();
        let (mid_buf, mid_header) =
            read_extent_node_checked(bdev, cache, sb, mid_block, 1, stable)?;
        let mid_indexes = parse_indexes_checked(&mid_buf, &mid_header, sb)?;
        let fast = index_predecessor(&mid_buf, &mid_header, logical_block);
        let mut positions = Vec::with_capacity(mid_indexes.len());
        if let Some(position) = fast {
            positions.push(position);
        }
        for position in 0..mid_indexes.len() {
            if Some(position) != fast {
                positions.push(position);
            }
        }
        for position in positions {
            let leaf_block = mid_indexes[position].leaf_block();
            let (leaf_buf, leaf_header) =
                read_extent_node_checked(bdev, cache, sb, leaf_block, 0, stable)?;
            let (entries, target) =
                parse_leaf_entries_checked(&leaf_buf, &leaf_header, sb, logical_block, stable)?;
            if let Some(target) = target {
                if !entries[target].is_unwritten() {
                    return Err(ExtentError::Corrupt);
                }
                return Ok(UnwrittenLeafLocation::External {
                    root_header,
                    root_indexes,
                    leaf_block,
                    leaf_buf,
                    leaf_header,
                    entries,
                    target,
                    mid: Some(MidLocation {
                        block: mid_block,
                        buf: mid_buf,
                        header: mid_header,
                        indexes: mid_indexes,
                    }),
                });
            }
        }
    }
    Err(ExtentError::Corrupt)
}

fn make_extent(
    logical: u64,
    physical: u64,
    len: u64,
    unwritten: bool,
) -> Result<Ext4Extent, ExtentError> {
    let max_len = if unwritten { 32767 } else { 32768 };
    let logical_end = logical.checked_add(len).ok_or(ExtentError::Corrupt)?;
    let physical_end = physical.checked_add(len).ok_or(ExtentError::Corrupt)?;
    if len == 0
        || len > max_len
        || logical > u32::MAX as u64
        || physical > 0x0000_FFFF_FFFF_FFFF
        || logical_end > u32::MAX as u64 + 1
        || physical_end > 0x0001_0000_0000_0000
    {
        return Err(ExtentError::Corrupt);
    }
    let encoded = if unwritten {
        len as u16 + 32768
    } else {
        len as u16
    };
    Ok(Ext4Extent {
        ee_block: logical as u32,
        ee_len: encoded,
        ee_start_hi: (physical >> 32) as u16,
        ee_start_lo: physical as u32,
    })
}

fn push_extent_run(
    output: &mut Vec<Ext4Extent>,
    mut logical: u64,
    mut physical: u64,
    mut len: u64,
    unwritten: bool,
) -> Result<(), ExtentError> {
    let max_len = if unwritten { 32767u64 } else { 32768u64 };
    if let Some(last) = output.last_mut() {
        let last_len = last.length() as u64;
        if last.is_unwritten() == unwritten
            && last.ee_block as u64 + last_len == logical
            && last.physical_block() + last_len == physical
            && last_len < max_len
        {
            let take = core::cmp::min(max_len - last_len, len);
            *last = make_extent(
                last.ee_block as u64,
                last.physical_block(),
                last_len + take,
                unwritten,
            )?;
            logical += take;
            physical += take;
            len -= take;
        }
    }
    while len != 0 {
        let take = core::cmp::min(max_len, len);
        output.push(make_extent(logical, physical, take, unwritten)?);
        logical += take;
        physical += take;
        len -= take;
    }
    Ok(())
}

fn split_unwritten_entry(
    entries: &[Ext4Extent],
    target: usize,
    logical_block: u32,
) -> Result<(Vec<Ext4Extent>, u64), ExtentError> {
    let source = *entries.get(target).ok_or(ExtentError::Corrupt)?;
    if !source.is_unwritten() {
        return Err(ExtentError::Corrupt);
    }
    let source_start = source.ee_block as u64;
    let source_len = source.length() as u64;
    let source_end = source_start + source_len;
    let target_logical = logical_block as u64;
    if target_logical < source_start || target_logical >= source_end {
        return Err(ExtentError::Corrupt);
    }
    let target_physical = source.physical_block() + (target_logical - source_start);
    let mut pieces = Vec::with_capacity(entries.len() + 2);
    for (position, ext) in entries.iter().enumerate() {
        if position != target {
            push_extent_run(
                &mut pieces,
                ext.ee_block as u64,
                ext.physical_block(),
                ext.length() as u64,
                ext.is_unwritten(),
            )?;
            continue;
        }
        let prefix = target_logical - source_start;
        if prefix != 0 {
            push_extent_run(
                &mut pieces,
                source_start,
                source.physical_block(),
                prefix,
                true,
            )?;
        }
        push_extent_run(&mut pieces, target_logical, target_physical, 1, false)?;
        let suffix = source_end - target_logical - 1;
        if suffix != 0 {
            push_extent_run(
                &mut pieces,
                target_logical + 1,
                target_physical + 1,
                suffix,
                true,
            )?;
        }
    }
    pieces.sort_unstable_by_key(|ext| ext.ee_block);
    let mut normalized = Vec::with_capacity(pieces.len());
    for ext in pieces {
        push_extent_run(
            &mut normalized,
            ext.ee_block as u64,
            ext.physical_block(),
            ext.length() as u64,
            ext.is_unwritten(),
        )?;
    }
    Ok((normalized, target_physical))
}

fn rewrite_leaf_node(
    buf: &mut [u8],
    mut header: Ext4ExtentHeader,
    entries: &[Ext4Extent],
) -> Result<(), ExtentError> {
    let capacity = (buf.len().saturating_sub(12)) / 12;
    if !header.is_leaf()
        || header.eh_max as usize > capacity
        || entries.len() > header.eh_max as usize
    {
        return Err(ExtentError::Corrupt);
    }
    let clear_entries = core::cmp::max(header.eh_entries as usize, entries.len());
    buf[12..12 + clear_entries * 12].fill(0);
    for (position, ext) in entries.iter().enumerate() {
        let off = 12 + position * 12;
        ext.write_bytes(&mut buf[off..off + 12]);
    }
    header.eh_entries = entries.len() as u16;
    header.eh_generation = header.eh_generation.wrapping_add(1);
    header.write_bytes(&mut buf[..12]);
    Ok(())
}

fn make_leaf_node(block_size: usize, entries: &[Ext4Extent]) -> Result<Vec<u8>, ExtentError> {
    let max = (block_size.saturating_sub(12)) / 12;
    if max == 0 || max > u16::MAX as usize || entries.len() > max {
        return Err(ExtentError::Corrupt);
    }
    let mut buf = vec![0u8; block_size];
    let header = Ext4ExtentHeader {
        eh_magic: EXT4_EXT_MAGIC,
        eh_entries: 0,
        eh_max: max as u16,
        eh_depth: 0,
        eh_generation: 0,
    };
    header.write_bytes(&mut buf[..12]);
    rewrite_leaf_node(&mut buf, header, entries)?;
    Ok(buf)
}

fn extent_index(logical: u32, child: u64) -> Ext4ExtentIdx {
    Ext4ExtentIdx {
        ei_block: logical,
        ei_leaf_lo: child as u32,
        ei_leaf_hi: (child >> 32) as u16,
    }
}

fn update_index_min(
    indexes: &mut [Ext4ExtentIdx],
    child: u64,
    logical: u32,
) -> Result<(), ExtentError> {
    let mut found = false;
    for idx in indexes {
        if idx.leaf_block() == child {
            if found {
                return Err(ExtentError::Corrupt);
            }
            idx.ei_block = logical;
            found = true;
        }
    }
    if found {
        Ok(())
    } else {
        Err(ExtentError::Corrupt)
    }
}

fn rewrite_index_node(
    buf: &mut [u8],
    mut header: Ext4ExtentHeader,
    indexes: &mut Vec<Ext4ExtentIdx>,
) -> Result<(), ExtentError> {
    let capacity = (buf.len().saturating_sub(12)) / 12;
    if header.is_leaf()
        || header.eh_max as usize > capacity
        || indexes.len() > header.eh_max as usize
    {
        return Err(ExtentError::Corrupt);
    }
    sort_indexes_strict(indexes)?;
    let clear_entries = core::cmp::max(header.eh_entries as usize, indexes.len());
    buf[12..12 + clear_entries * 12].fill(0);
    for (position, idx) in indexes.iter().enumerate() {
        let off = 12 + position * 12;
        idx.write_bytes(&mut buf[off..off + 12]);
    }
    header.eh_entries = indexes.len() as u16;
    header.eh_generation = header.eh_generation.wrapping_add(1);
    header.write_bytes(&mut buf[..12]);
    Ok(())
}

fn make_index_node(
    block_size: usize,
    depth: u16,
    indexes: &mut Vec<Ext4ExtentIdx>,
) -> Result<Vec<u8>, ExtentError> {
    let max = (block_size.saturating_sub(12)) / 12;
    if depth == 0 || max == 0 || max > u16::MAX as usize || indexes.len() > max {
        return Err(ExtentError::Corrupt);
    }
    let mut buf = vec![0u8; block_size];
    let header = Ext4ExtentHeader {
        eh_magic: EXT4_EXT_MAGIC,
        eh_entries: 0,
        eh_max: max as u16,
        eh_depth: depth,
        eh_generation: 0,
    };
    header.write_bytes(&mut buf[..12]);
    rewrite_index_node(&mut buf, header, indexes)?;
    Ok(buf)
}

fn make_root_indexes(
    depth: u16,
    generation: u32,
    indexes: &mut Vec<Ext4ExtentIdx>,
) -> Result<[u32; 15], ExtentError> {
    if depth == 0 || depth > 2 || indexes.len() > 4 {
        return Err(ExtentError::Corrupt);
    }
    let mut i_block = [0u32; 15];
    let header = Ext4ExtentHeader {
        eh_magic: EXT4_EXT_MAGIC,
        eh_entries: 0,
        eh_max: 4,
        eh_depth: depth,
        eh_generation: generation,
    };
    header.write_bytes(&mut i_block_as_bytes_mut(&mut i_block)[..12]);
    rewrite_index_node(i_block_as_bytes_mut(&mut i_block), header, indexes)?;
    Ok(i_block)
}

fn split_for_two_nodes<T: Clone>(
    entries: &[T],
    old_limit: usize,
    new_limit: usize,
) -> Result<(Vec<T>, Vec<T>), ExtentError> {
    if entries.len() < 2 || old_limit == 0 || new_limit == 0 {
        return Err(ExtentError::Corrupt);
    }
    let minimum_first = entries.len().saturating_sub(new_limit).max(1);
    let maximum_first = core::cmp::min(old_limit, entries.len() - 1);
    if minimum_first > maximum_first {
        return Err(ExtentError::NoSpace);
    }
    let midpoint = entries.len() / 2;
    let first_len = core::cmp::max(minimum_first, core::cmp::min(midpoint, maximum_first));
    Ok((entries[..first_len].to_vec(), entries[first_len..].to_vec()))
}

fn build_unwritten_commit(
    inode_disk: &super::inode_table::Ext4InodeDisk,
    block_size: usize,
    location: UnwrittenLeafLocation,
    logical_block: u32,
    allocated: &[u64],
) -> Result<UnwrittenCommit, ExtentError> {
    match location {
        UnwrittenLeafLocation::Root {
            header,
            entries,
            target,
        } => {
            let (updated, physical) = split_unwritten_entry(&entries, target, logical_block)?;
            if updated.len() <= header.eh_max as usize {
                if !allocated.is_empty() {
                    return Err(ExtentError::Corrupt);
                }
                let mut i_block = inode_disk.i_block;
                rewrite_leaf_node(i_block_as_bytes_mut(&mut i_block), header, &updated)?;
                return Ok(UnwrittenCommit {
                    physical,
                    new_nodes: Vec::new(),
                    existing_nodes: Vec::new(),
                    new_i_block: Some(i_block),
                });
            }
            let leaf_block = *allocated.first().ok_or(ExtentError::Corrupt)?;
            if allocated.len() != 1 {
                return Err(ExtentError::Corrupt);
            }
            let leaf_buf = make_leaf_node(block_size, &updated)?;
            let mut root_indexes = vec![extent_index(updated[0].ee_block, leaf_block)];
            let root = make_root_indexes(1, header.eh_generation, &mut root_indexes)?;
            Ok(UnwrittenCommit {
                physical,
                new_nodes: vec![(leaf_block, leaf_buf)],
                existing_nodes: Vec::new(),
                new_i_block: Some(root),
            })
        }
        UnwrittenLeafLocation::External {
            root_header,
            mut root_indexes,
            leaf_block,
            mut leaf_buf,
            leaf_header,
            entries,
            target,
            mid,
        } => {
            let (updated, physical) = split_unwritten_entry(&entries, target, logical_block)?;
            if updated.len() <= leaf_header.eh_max as usize {
                if !allocated.is_empty() {
                    return Err(ExtentError::Corrupt);
                }
                rewrite_leaf_node(&mut leaf_buf, leaf_header, &updated)?;
                return Ok(UnwrittenCommit {
                    physical,
                    new_nodes: Vec::new(),
                    existing_nodes: vec![(leaf_block, leaf_buf)],
                    new_i_block: None,
                });
            }

            let leaf_capacity = (block_size.saturating_sub(12)) / 12;
            let (left, right) =
                split_for_two_nodes(&updated, leaf_header.eh_max as usize, leaf_capacity)?;
            let new_leaf = *allocated.first().ok_or(ExtentError::Corrupt)?;
            rewrite_leaf_node(&mut leaf_buf, leaf_header, &left)?;
            let new_leaf_buf = make_leaf_node(block_size, &right)?;
            let mut new_nodes = vec![(new_leaf, new_leaf_buf)];
            let mut existing_nodes = vec![(leaf_block, leaf_buf)];

            match mid {
                None => {
                    update_index_min(&mut root_indexes, leaf_block, left[0].ee_block)?;
                    root_indexes.push(extent_index(right[0].ee_block, new_leaf));
                    if root_indexes.len() <= root_header.eh_max as usize {
                        if allocated.len() != 1 {
                            return Err(ExtentError::Corrupt);
                        }
                        let mut root = inode_disk.i_block;
                        rewrite_index_node(
                            i_block_as_bytes_mut(&mut root),
                            root_header,
                            &mut root_indexes,
                        )?;
                        return Ok(UnwrittenCommit {
                            physical,
                            new_nodes,
                            existing_nodes,
                            new_i_block: Some(root),
                        });
                    }
                    let new_mid = *allocated.get(1).ok_or(ExtentError::Corrupt)?;
                    if allocated.len() != 2 {
                        return Err(ExtentError::Corrupt);
                    }
                    let mid_buf = make_index_node(block_size, 1, &mut root_indexes)?;
                    let first = Ext4ExtentIdx::parse(&mid_buf[12..24]).ei_block;
                    let mut new_root_indexes = vec![extent_index(first, new_mid)];
                    let root =
                        make_root_indexes(2, root_header.eh_generation, &mut new_root_indexes)?;
                    new_nodes.push((new_mid, mid_buf));
                    Ok(UnwrittenCommit {
                        physical,
                        new_nodes,
                        existing_nodes,
                        new_i_block: Some(root),
                    })
                }
                Some(mut mid) => {
                    update_index_min(&mut mid.indexes, leaf_block, left[0].ee_block)?;
                    mid.indexes.push(extent_index(right[0].ee_block, new_leaf));
                    if mid.indexes.len() <= mid.header.eh_max as usize {
                        if allocated.len() != 1 {
                            return Err(ExtentError::Corrupt);
                        }
                        rewrite_index_node(&mut mid.buf, mid.header, &mut mid.indexes)?;
                        existing_nodes.push((mid.block, mid.buf));
                        return Ok(UnwrittenCommit {
                            physical,
                            new_nodes,
                            existing_nodes,
                            new_i_block: None,
                        });
                    }
                    if root_indexes.len() >= root_header.eh_max as usize {
                        return Err(ExtentError::NoSpace);
                    }
                    let new_mid = *allocated.get(1).ok_or(ExtentError::Corrupt)?;
                    if allocated.len() != 2 {
                        return Err(ExtentError::Corrupt);
                    }
                    mid.indexes.sort_unstable_by_key(|idx| idx.ei_block);
                    let mid_capacity = (block_size.saturating_sub(12)) / 12;
                    let (mut left_indexes, mut right_indexes) = split_for_two_nodes(
                        &mid.indexes,
                        mid.header.eh_max as usize,
                        mid_capacity,
                    )?;
                    rewrite_index_node(&mut mid.buf, mid.header, &mut left_indexes)?;
                    let new_mid_buf = make_index_node(block_size, 1, &mut right_indexes)?;
                    update_index_min(&mut root_indexes, mid.block, left_indexes[0].ei_block)?;
                    root_indexes.push(extent_index(right_indexes[0].ei_block, new_mid));
                    let mut root = inode_disk.i_block;
                    rewrite_index_node(
                        i_block_as_bytes_mut(&mut root),
                        root_header,
                        &mut root_indexes,
                    )?;
                    new_nodes.push((new_mid, new_mid_buf));
                    existing_nodes.push((mid.block, mid.buf));
                    Ok(UnwrittenCommit {
                        physical,
                        new_nodes,
                        existing_nodes,
                        new_i_block: Some(root),
                    })
                }
            }
        }
    }
}

fn conversion_metadata_blocks(
    location: &UnwrittenLeafLocation,
    logical_block: u32,
) -> Result<usize, ExtentError> {
    let (updated_len, leaf_max) = match location {
        UnwrittenLeafLocation::Root {
            header,
            entries,
            target,
        } => (
            split_unwritten_entry(entries, *target, logical_block)?
                .0
                .len(),
            header.eh_max as usize,
        ),
        UnwrittenLeafLocation::External {
            leaf_header,
            entries,
            target,
            ..
        } => (
            split_unwritten_entry(entries, *target, logical_block)?
                .0
                .len(),
            leaf_header.eh_max as usize,
        ),
    };
    if updated_len <= leaf_max {
        return Ok(0);
    }
    match location {
        UnwrittenLeafLocation::Root { .. } => Ok(1),
        UnwrittenLeafLocation::External {
            root_header,
            mid: None,
            ..
        } => {
            if root_header.eh_entries < root_header.eh_max {
                Ok(1)
            } else {
                Ok(2)
            }
        }
        UnwrittenLeafLocation::External {
            root_header,
            mid: Some(mid),
            ..
        } => {
            if mid.header.eh_entries < mid.header.eh_max {
                Ok(1)
            } else if root_header.eh_entries < root_header.eh_max {
                Ok(2)
            } else {
                Err(ExtentError::NoSpace)
            }
        }
    }
}

/// Initialize one block inside an unwritten extent.  `block_data` must contain
/// the complete logical block (partial writers build it from zeros, never from
/// stale disk contents).  Metadata capacity is allocated before data is
/// touched; the data block is installed before the initialized extent split is
/// published, so readers observe either logical zeros or the completed block.
pub fn initialize_unwritten_block(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    logical_block: u32,
    cache: &BlockCache,
    block_data: Vec<u8>,
    stable: &dyn Fn() -> bool,
) -> Result<u64, ExtentError> {
    if block_data.len() != sb.block_size() || !stable() {
        return Err(ExtentError::Corrupt);
    }
    let location = locate_unwritten_leaf(bdev, inode_disk, sb, logical_block, cache, stable)?;
    let needed = conversion_metadata_blocks(&location, logical_block)?;
    let prechecked_i_blocks =
        checked_i_blocks_add(inode_disk.i_blocks_lo, needed, sb.block_size())?;
    let before = inode_disk.clone();
    let mut allocated = Vec::with_capacity(needed);
    for _ in 0..needed {
        if let Err(error) = alloc_tracked_block(bdev, sb, fs, cache, None, &mut allocated) {
            rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
            return Err(error);
        }
    }
    let commit = match build_unwritten_commit(
        inode_disk,
        sb.block_size(),
        location,
        logical_block,
        &allocated,
    ) {
        Ok(commit) => commit,
        Err(error) => {
            *inode_disk = before;
            rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
            return Err(error);
        }
    };
    if !stable() || !valid_fs_block(sb, commit.physical) {
        *inode_disk = before;
        rollback_rebuild_allocations(bdev, sb, fs, cache, allocated);
        return Err(ExtentError::Corrupt);
    }
    assert_eq!(
        allocated.len(),
        needed,
        "unwritten conversion allocation count diverged from preflight"
    );
    let committed_i_blocks =
        checked_i_blocks_add(inode_disk.i_blocks_lo, allocated.len(), sb.block_size())
            .expect("prechecked unwritten conversion i_blocks overflowed during commit");
    assert_eq!(
        committed_i_blocks, prechecked_i_blocks,
        "unwritten conversion i_blocks result diverged from preflight"
    );

    // Commit phase has no fallible operation.  Readers are excluded by the odd
    // inode generation until the caller persists inode_disk and publishes the
    // following even generation.
    // Persist the complete zero-based block before any initialized extent
    // metadata becomes visible.  Even without a journal, a crash can therefore
    // leave this range either unwritten (logical zero) or initialized with safe
    // data, never initialized over stale preallocation contents.
    cache.write_block(bdev, commit.physical, &block_data);
    for (block, buf) in commit.new_nodes {
        store_extent_node(bdev, sb, inode_disk, cache, block, buf);
    }
    for (block, buf) in commit.existing_nodes {
        store_extent_node(bdev, sb, inode_disk, cache, block, buf);
    }
    if let Some(i_block) = commit.new_i_block {
        inode_disk.i_block = i_block;
    }
    inode_disk.i_blocks_lo = committed_i_blocks;
    Ok(commit.physical)
}

#[derive(Clone, Copy)]
struct BlockRange {
    start: u64,
    len: u64,
}

/// Claim a physical range while validating a tree.  Besides bounds checking,
/// this catches duplicate child pointers and overlapping extents before the
/// destructive pass can double-free a block.
fn claim_physical_range(
    claimed: &mut BTreeMap<u64, u64>,
    sb: &super::superblock::Ext4SuperBlock,
    start: u64,
    len: u64,
) -> Result<(), ExtentError> {
    let end = start.checked_add(len).ok_or(ExtentError::Corrupt)?;
    if len == 0
        || start < sb.first_data_block as u64
        || end > sb.blocks_count
        || end > EXT4_PHYSICAL_BLOCK_LIMIT
    {
        return Err(ExtentError::Corrupt);
    }
    if let Some((_, previous_end)) = claimed.range(..=start).next_back() {
        if *previous_end > start {
            return Err(ExtentError::Corrupt);
        }
    }
    if let Some((next_start, _)) = claimed.range(start..).next() {
        if *next_start < end {
            return Err(ExtentError::Corrupt);
        }
    }
    claimed.insert(start, end);
    Ok(())
}

fn claim_logical_range(
    claimed: &mut BTreeMap<u64, u64>,
    start: u64,
    len: u64,
) -> Result<(), ExtentError> {
    let end = start.checked_add(len).ok_or(ExtentError::Corrupt)?;
    if len == 0 || end > u32::MAX as u64 + 1 {
        return Err(ExtentError::Corrupt);
    }
    if let Some((_, previous_end)) = claimed.range(..=start).next_back() {
        if *previous_end > start {
            return Err(ExtentError::Corrupt);
        }
    }
    if let Some((next_start, _)) = claimed.range(start..).next() {
        if *next_start < end {
            return Err(ExtentError::Corrupt);
        }
    }
    claimed.insert(start, end);
    Ok(())
}

fn validate_header(
    header: &Ext4ExtentHeader,
    expected_depth: u16,
    capacity: usize,
) -> Result<(), ExtentError> {
    if header.eh_magic != EXT4_EXT_MAGIC
        || header.eh_depth != expected_depth
        || header.eh_max == 0
        || header.eh_max as usize > capacity
        || header.eh_entries > header.eh_max
        || header.eh_entries as usize > capacity
    {
        return Err(ExtentError::Corrupt);
    }
    Ok(())
}

fn validate_leaf(
    buf: &[u8],
    header: &Ext4ExtentHeader,
    sb: &super::superblock::Ext4SuperBlock,
    physical_claimed: &mut BTreeMap<u64, u64>,
    logical_claimed: &mut BTreeMap<u64, u64>,
) -> Result<(), ExtentError> {
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let ext = Ext4Extent::parse(&buf[off..off + 12]);
        let len = ext.length() as u64;
        let logical_end = ext.ee_block as u64 + len;
        if len == 0 || logical_end > u32::MAX as u64 + 1 {
            return Err(ExtentError::Corrupt);
        }
        claim_logical_range(logical_claimed, ext.ee_block as u64, len)?;
        claim_physical_range(physical_claimed, sb, ext.physical_block(), len)?;
    }
    Ok(())
}

fn validate_extent_node(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &super::superblock::Ext4SuperBlock,
    cache: &BlockCache,
    block: u64,
    expected_depth: u16,
    physical_claimed: &mut BTreeMap<u64, u64>,
    logical_claimed: &mut BTreeMap<u64, u64>,
    stable: &dyn Fn() -> bool,
) -> Result<(), ExtentError> {
    claim_physical_range(physical_claimed, sb, block, 1)?;
    let (buf, header) =
        read_extent_node_checked_shared(bdev, cache, sb, block, expected_depth, stable)?;
    if expected_depth == 0 {
        return validate_leaf(&buf, &header, sb, physical_claimed, logical_claimed);
    }
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let idx = Ext4ExtentIdx::parse(&buf[off..off + 12]);
        validate_extent_node(
            bdev,
            sb,
            cache,
            idx.leaf_block(),
            expected_depth - 1,
            physical_claimed,
            logical_claimed,
            stable,
        )?;
    }
    Ok(())
}

/// Read-only preflight.  No inode, extent node, or bitmap is changed until the
/// whole depth-0/1/2 tree has passed structural and ownership validation.
fn validate_extent_tree(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
) -> Result<(), ExtentError> {
    if !stable() || !inode_disk.has_extents() {
        return Err(ExtentError::Corrupt);
    }
    let raw = i_block_as_bytes(&inode_disk.i_block, 60);
    let header = Ext4ExtentHeader::from_bytes(&raw[..12]);
    if header.eh_depth > 2 {
        return Err(ExtentError::Corrupt);
    }
    validate_header(&header, header.eh_depth, 4)?;
    let mut physical_claimed = BTreeMap::new();
    let mut logical_claimed = BTreeMap::new();
    if header.is_leaf() {
        return validate_leaf(
            raw,
            &header,
            sb,
            &mut physical_claimed,
            &mut logical_claimed,
        );
    }
    for i in 0..header.eh_entries as usize {
        let off = 12 + i * 12;
        let idx = Ext4ExtentIdx::parse(&raw[off..off + 12]);
        validate_extent_node(
            bdev,
            sb,
            cache,
            idx.leaf_block(),
            header.eh_depth - 1,
            &mut physical_claimed,
            &mut logical_claimed,
            stable,
        )?;
    }
    Ok(())
}

struct LeafPrune {
    changed: bool,
    min_logical: Option<u32>,
    free_ranges: Vec<BlockRange>,
}

/// Compact one leaf around `keep_blocks`, trimming a crossing extent and
/// returning compact physical suffix ranges for the ownership-release pass.
fn prune_leaf(buf: &mut [u8], keep_blocks: u64) -> LeafPrune {
    let mut header = Ext4ExtentHeader::from_bytes(&buf[..12]);
    let old_entries = header.eh_entries as usize;
    let mut write_pos = 0usize;
    let mut changed = false;
    let mut min_logical: Option<u32> = None;
    let mut free_ranges = Vec::new();

    for i in 0..old_entries {
        let off = 12 + i * 12;
        let mut ext = Ext4Extent::parse(&buf[off..off + 12]);
        let logical_start = ext.ee_block as u64;
        let old_len = ext.length() as u64;
        let logical_end = logical_start + old_len;

        if logical_start >= keep_blocks {
            free_ranges.push(BlockRange {
                start: ext.physical_block(),
                len: old_len,
            });
            changed = true;
            continue;
        }

        if logical_end > keep_blocks {
            let kept_len = keep_blocks - logical_start;
            free_ranges.push(BlockRange {
                start: ext.physical_block() + kept_len,
                len: old_len - kept_len,
            });
            let unwritten = ext.ee_len > 32768;
            ext.ee_len = kept_len as u16 + if unwritten { 32768 } else { 0 };
            changed = true;
        }

        min_logical = Some(match min_logical {
            Some(current) => core::cmp::min(current, ext.ee_block),
            None => ext.ee_block,
        });
        if write_pos != i {
            changed = true;
        }
        let dst = 12 + write_pos * 12;
        ext.write_bytes(&mut buf[dst..dst + 12]);
        write_pos += 1;
    }

    if write_pos != old_entries {
        buf[12 + write_pos * 12..12 + old_entries * 12].fill(0);
        header.eh_entries = write_pos as u16;
        header.write_bytes(&mut buf[..12]);
    }
    LeafPrune {
        changed,
        min_logical,
        free_ranges,
    }
}

fn planned_leaf_removals(buf: &[u8], keep_blocks: u64) -> Result<(u64, bool), ExtentError> {
    let mut staged = buf.to_vec();
    let prune = prune_leaf(&mut staged, keep_blocks);
    let mut removed = 0u64;
    for range in prune.free_ranges {
        removed = removed.checked_add(range.len).ok_or(ExtentError::Corrupt)?;
    }
    Ok((removed, prune.min_logical.is_some()))
}

/// Exact read-only count of data and external metadata blocks which the
/// destructive prune will release.  `validate_extent_tree` has already proved
/// ownership and structure; this pass mirrors only the keep/empty decisions.
fn planned_prune_blocks(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    cache: &BlockCache,
    keep_blocks: u64,
    stable: &dyn Fn() -> bool,
) -> Result<u64, ExtentError> {
    let root = i_block_as_bytes(&inode_disk.i_block, 60);
    let root_header = Ext4ExtentHeader::from_bytes(&root[..12]);
    if root_header.is_leaf() {
        let planned = planned_leaf_removals(root, keep_blocks)?.0;
        return if stable() {
            Ok(planned)
        } else {
            Err(ExtentError::Corrupt)
        };
    }

    let root_indexes = parse_indexes_checked(root, &root_header, sb)?;
    let mut removed = 0u64;
    for root_index in root_indexes {
        let root_child = root_index.leaf_block();
        if root_header.eh_depth == 1 {
            let (leaf, _) =
                read_extent_node_checked_shared(bdev, cache, sb, root_child, 0, stable)?;
            let (data, nonempty) = planned_leaf_removals(&leaf, keep_blocks)?;
            removed = removed.checked_add(data).ok_or(ExtentError::Corrupt)?;
            if !nonempty {
                removed = removed.checked_add(1).ok_or(ExtentError::Corrupt)?;
            }
            continue;
        }

        let (mid, mid_header) =
            read_extent_node_checked_shared(bdev, cache, sb, root_child, 1, stable)?;
        let mid_indexes = parse_indexes_checked(&mid, &mid_header, sb)?;
        let mut nonempty_leaves = 0usize;
        for mid_index in mid_indexes {
            let leaf_block = mid_index.leaf_block();
            let (leaf, _) =
                read_extent_node_checked_shared(bdev, cache, sb, leaf_block, 0, stable)?;
            let (data, nonempty) = planned_leaf_removals(&leaf, keep_blocks)?;
            removed = removed.checked_add(data).ok_or(ExtentError::Corrupt)?;
            if nonempty {
                nonempty_leaves += 1;
            } else {
                removed = removed.checked_add(1).ok_or(ExtentError::Corrupt)?;
            }
        }
        if nonempty_leaves == 0 {
            removed = removed.checked_add(1).ok_or(ExtentError::Corrupt)?;
        }
    }
    if stable() {
        Ok(removed)
    } else {
        Err(ExtentError::Corrupt)
    }
}

fn same_index(a: &Ext4ExtentIdx, b: &Ext4ExtentIdx) -> bool {
    a.ei_block == b.ei_block && a.ei_leaf_lo == b.ei_leaf_lo && a.ei_leaf_hi == b.ei_leaf_hi
}

/// Sort and compact an index node.  Returns whether bytes actually changed so
/// an untouched metadata block need not be dirtied merely because truncate
/// scanned it.
fn rewrite_indexes(buf: &mut [u8], indexes: &mut Vec<Ext4ExtentIdx>) -> bool {
    indexes.sort_unstable_by_key(|idx| idx.ei_block);
    let mut header = Ext4ExtentHeader::from_bytes(&buf[..12]);
    let old_entries = header.eh_entries as usize;
    let mut changed = old_entries != indexes.len();
    for (i, idx) in indexes.iter().enumerate() {
        let off = 12 + i * 12;
        if i >= old_entries || !same_index(&Ext4ExtentIdx::parse(&buf[off..off + 12]), idx) {
            changed = true;
        }
        idx.write_bytes(&mut buf[off..off + 12]);
    }
    if indexes.len() < old_entries {
        buf[12 + indexes.len() * 12..12 + old_entries * 12].fill(0);
    }
    if changed {
        header.eh_entries = indexes.len() as u16;
        header.write_bytes(&mut buf[..12]);
    }
    changed
}

fn init_empty_extent_root(inode_disk: &mut super::inode_table::Ext4InodeDisk, generation: u32) {
    inode_disk.i_block.fill(0);
    Ext4ExtentHeader {
        eh_magic: EXT4_EXT_MAGIC,
        eh_entries: 0,
        eh_max: 4,
        eh_depth: 0,
        eh_generation: generation,
    }
    .write_bytes(&mut i_block_as_bytes_mut(&mut inode_disk.i_block)[..12]);
    inode_disk.i_flags |= EXT4_EXTENTS_FL;
}

fn release_ranges(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    ranges: Vec<BlockRange>,
) -> u64 {
    let mut removed = 0u64;
    for range in ranges {
        let freed = super::bitmap::free_block_range(bdev, sb, fs, cache, range.start, range.len);
        assert_eq!(
            freed, range.len,
            "validated extent range was not fully allocated during release"
        );
        removed = removed
            .checked_add(freed)
            .expect("validated extent release count overflowed");
    }
    removed
}

fn release_metadata_blocks(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    blocks: Vec<u64>,
) -> u64 {
    let removed = blocks.len() as u64;
    for block in blocks {
        assert!(
            super::bitmap::free_block(bdev, sb, fs, cache, block),
            "validated extent metadata block was already free"
        );
    }
    removed
}

/// Destructive pass after validation.  Children are first rewritten without
/// removed mappings, then their data is released; parent pointers are compacted
/// before now-empty child metadata blocks become allocatable again.
fn prune_extent_tree(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    keep_blocks: u64,
) -> u64 {
    let root_header = Ext4ExtentHeader::from_i_block(&inode_disk.i_block);
    let generation = root_header.eh_generation.wrapping_add(1);
    let mut removed = 0u64;

    if root_header.is_leaf() {
        let prune = prune_leaf(i_block_as_bytes_mut(&mut inode_disk.i_block), keep_blocks);
        removed = removed
            .checked_add(release_ranges(bdev, sb, fs, cache, prune.free_ranges))
            .expect("validated inline extent prune count overflowed");
        return removed;
    }

    let old_root = i_block_as_bytes(&inode_disk.i_block, 60).to_vec();
    let mut new_root = Vec::new();
    let mut empty_mids = Vec::new();

    for root_pos in 0..root_header.eh_entries as usize {
        let off = 12 + root_pos * 12;
        let mut root_idx = Ext4ExtentIdx::parse(&old_root[off..off + 12]);
        let child_block = root_idx.leaf_block();

        if root_header.eh_depth == 1 {
            let mut leaf_buf = cache.read_block(bdev, child_block);
            let prune = prune_leaf(&mut leaf_buf, keep_blocks);
            if prune.changed {
                store_extent_node(bdev, sb, inode_disk, cache, child_block, leaf_buf);
            }
            removed = removed
                .checked_add(release_ranges(bdev, sb, fs, cache, prune.free_ranges))
                .expect("validated extent prune count overflowed");
            if let Some(minimum) = prune.min_logical {
                root_idx.ei_block = minimum;
                new_root.push(root_idx);
            } else {
                empty_mids.push(child_block);
            }
            continue;
        }

        // depth-2 root: child is a depth-1 middle index block.
        let mut mid_buf = cache.read_block(bdev, child_block);
        let mid_header = Ext4ExtentHeader::from_bytes(&mid_buf[..12]);
        let old_mid = mid_buf.clone();
        let mut new_mid = Vec::new();
        let mut empty_leaves = Vec::new();

        for mid_pos in 0..mid_header.eh_entries as usize {
            let mid_off = 12 + mid_pos * 12;
            let mut leaf_idx = Ext4ExtentIdx::parse(&old_mid[mid_off..mid_off + 12]);
            let leaf_block = leaf_idx.leaf_block();
            let mut leaf_buf = cache.read_block(bdev, leaf_block);
            let prune = prune_leaf(&mut leaf_buf, keep_blocks);
            if prune.changed {
                store_extent_node(bdev, sb, inode_disk, cache, leaf_block, leaf_buf);
            }
            removed = removed
                .checked_add(release_ranges(bdev, sb, fs, cache, prune.free_ranges))
                .expect("validated depth-2 extent prune count overflowed");
            if let Some(minimum) = prune.min_logical {
                leaf_idx.ei_block = minimum;
                new_mid.push(leaf_idx);
            } else {
                empty_leaves.push(leaf_block);
            }
        }

        let mid_changed = rewrite_indexes(&mut mid_buf, &mut new_mid);
        if mid_changed {
            store_extent_node(bdev, sb, inode_disk, cache, child_block, mid_buf);
        }
        removed = removed
            .checked_add(release_metadata_blocks(bdev, sb, fs, cache, empty_leaves))
            .expect("validated extent metadata prune count overflowed");
        if let Some(first) = new_mid.first() {
            root_idx.ei_block = first.ei_block;
            new_root.push(root_idx);
        } else {
            empty_mids.push(child_block);
        }
    }

    if new_root.is_empty() {
        init_empty_extent_root(inode_disk, generation);
    } else {
        rewrite_indexes(i_block_as_bytes_mut(&mut inode_disk.i_block), &mut new_root);
    }
    removed
        .checked_add(release_metadata_blocks(bdev, sb, fs, cache, empty_mids))
        .expect("validated extent root prune count overflowed")
}

fn shrink_extent_tree_checked(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    keep_blocks: u64,
    stable: &dyn Fn() -> bool,
) -> Result<u64, ExtentError> {
    validate_extent_tree(bdev, inode_disk, sb, cache, stable)?;
    let planned = planned_prune_blocks(bdev, inode_disk, sb, cache, keep_blocks, stable)?;
    let prechecked_i_blocks =
        checked_i_blocks_sub(inode_disk.i_blocks_lo, planned, sb.block_size())?;
    if !stable() {
        return Err(ExtentError::Corrupt);
    }
    let removed = prune_extent_tree(bdev, inode_disk, sb, fs, cache, keep_blocks);
    assert_eq!(
        removed, planned,
        "extent prune released a different block count than preflight"
    );
    let committed_i_blocks = checked_i_blocks_sub(inode_disk.i_blocks_lo, removed, sb.block_size())
        .expect("prechecked truncate i_blocks underflowed during commit");
    assert_eq!(
        committed_i_blocks, prechecked_i_blocks,
        "truncate i_blocks result diverged from preflight"
    );
    inode_disk.i_blocks_lo = committed_i_blocks;
    Ok(removed)
}

/// Release all data and extent-node blocks for an inode that is being destroyed.
/// A corrupt tree is left untouched rather than partially freed.
pub fn free_all_extents(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
) {
    if !inode_disk.has_extents() {
        return;
    }
    match shrink_extent_tree_checked(bdev, inode_disk, sb, fs, cache, 0, &|| true) {
        Ok(_) => {
            inode_disk.i_block.fill(0);
            inode_disk.i_flags &= !EXT4_EXTENTS_FL;
            inode_disk.i_blocks_lo = 0;
        }
        Err(_) => {
            log::error!("[ext4] refusing partial free of a corrupt extent tree");
        }
    }
}

/// Resize an extent-backed inode.  Shrink removes/shortens every extent beyond
/// the new EOF, prunes empty leaf/middle nodes, and zeroes the surviving block's
/// tail.  Extension allocates no blocks and therefore never changes i_blocks.
pub fn truncate_to(
    bdev: &dyn crate::devices::BlockDevice,
    inode_disk: &mut super::inode_table::Ext4InodeDisk,
    sb: &super::superblock::Ext4SuperBlock,
    fs: &super::Ext4FileSystem,
    cache: &BlockCache,
    new_size_bytes: usize,
    stable: &dyn Fn() -> bool,
    mode: ExtentLookupMode,
) -> Result<(), ExtentError> {
    let old_size = inode_disk.size();
    let new_size = new_size_bytes as u64;
    let block_size = sb.block_size() as u64;

    if new_size >= old_size && new_size != 0 {
        // Existing files never own blocks wholly beyond EOF after the shrink
        // path below.  Zero the only possibly surviving old partial block so a
        // later extension cannot expose stale tail bytes; do not allocate holes.
        if new_size > old_size && old_size % block_size != 0 {
            let logical = old_size / block_size;
            if logical <= u32::MAX as u64 {
                if let Some(ExtentMapping::Initialized(physical)) =
                    map_block_stable(bdev, inode_disk, sb, logical as u32, cache, stable, mode)?
                {
                    let from = (old_size % block_size) as usize;
                    let to = core::cmp::min(new_size, (logical + 1) * block_size) as usize
                        - (logical * block_size) as usize;
                    if from < to {
                        cache.modify_block(bdev, physical, |data| data[from..to].fill(0));
                    }
                }
            }
        }
        return Ok(());
    }

    let keep_blocks = new_size / block_size + u64::from(new_size % block_size != 0);
    shrink_extent_tree_checked(bdev, inode_disk, sb, fs, cache, keep_blocks, stable)?;

    if new_size % block_size != 0 {
        let logical = new_size / block_size;
        if logical <= u32::MAX as u64 {
            if let Some(ExtentMapping::Initialized(physical)) =
                map_block_stable(bdev, inode_disk, sb, logical as u32, cache, stable, mode)?
            {
                let from = (new_size % block_size) as usize;
                cache.modify_block(bdev, physical, |data| data[from..].fill(0));
            }
        }
    }
    Ok(())
}
