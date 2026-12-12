//! ext4 目录项管理（彻底重写）
//!
//! ★ 重写文件系统 Phase F3: dirent 增删查，支持目录扩块与标准 rec_len 语义。
//!
//! 不可替代性（前因）:
//!   旧实现 add_entry 仅在"最后一块剩余空间足够"时写入，空间不足**静默失败**，
//!   目录填满后 create/link 全部丢失；remove_entry 只置 inode=0 不扩展前一项 rec_len
//!   （死洞永不复用）；find_entry 每次全量 read_dir 再线性扫；read_dir 过滤了 `./..`
//!   （违反 POSIX readdir）。
//!   本重写:
//!   - 现有块插入与目录扩块严格分离：本模块只修改已映射数据块或构造新块初值；
//!     extent/size 的扩展由唯一运行态 inode 在版本与锁保护下发布。
//!   - remove_entry: 标准"扩展前一项 rec_len 覆盖被删项"算法，空间可复用。
//!   - find_entry: 边读块边匹配，命中即返回（不强制读全目录）。
//!   - read_dir: 保留 `.`/`..`（POSIX）。
//!   - 所有 I/O 经 BlockCache。
//!
//! 锁约定: 无独立目录锁；运行态写调用方按 data_resize_lock → 相关 block group
//! 锁 → disk_inode 锁进入。只读冷入口使用显式 Legacy extent lookup。

extern crate alloc;

use alloc::{string::String, string::ToString, vec, vec::Vec};

use super::block_cache::BlockCache;
use super::group_desc::Ext4GroupDescriptor;
use super::inode_table::Ext4InodeDisk;
use super::superblock::Ext4SuperBlock;

// dirent 文件类型
pub const EXT4_FT_UNKNOWN: u8 = 0;
pub const EXT4_FT_REG_FILE: u8 = 1;
pub const EXT4_FT_DIR: u8 = 2;
pub const EXT4_FT_CHRDEV: u8 = 3;
pub const EXT4_FT_BLKDEV: u8 = 4;
pub const EXT4_FT_FIFO: u8 = 5;
pub const EXT4_FT_SOCK: u8 = 6;
pub const EXT4_FT_SYMLINK: u8 = 7;

const EXT4_DIR_ENTRY_TAIL_SIZE: usize = 12;
const EXT4_DIR_ENTRY_TAIL_FT: u8 = 0xDE;

#[inline]
fn dirent_usable_end(sb: &Ext4SuperBlock) -> Option<usize> {
    let block_size = sb.block_size();
    if sb.has_metadata_checksum() {
        block_size.checked_sub(EXT4_DIR_ENTRY_TAIL_SIZE)
    } else {
        Some(block_size)
    }
}

/// Install ext4's fake 12-byte directory entry tail and checksum.  The
/// checksum covers the filesystem seed, owning directory inode/generation and
/// every byte before the tail; the tail checksum field itself is excluded.
fn write_dirent_tail(
    sb: &Ext4SuperBlock,
    dir_inode_num: u32,
    generation: u32,
    buf: &mut [u8],
) -> bool {
    if !sb.has_metadata_checksum() {
        return true;
    }
    let Some(tail) = buf.len().checked_sub(EXT4_DIR_ENTRY_TAIL_SIZE) else {
        return false;
    };
    buf[tail..tail + 4].fill(0);
    buf[tail + 4..tail + 6].copy_from_slice(&(EXT4_DIR_ENTRY_TAIL_SIZE as u16).to_le_bytes());
    buf[tail + 6] = 0;
    buf[tail + 7] = EXT4_DIR_ENTRY_TAIL_FT;
    let mut checksum =
        super::superblock::crc32c(sb.metadata_checksum_seed(), &dir_inode_num.to_le_bytes());
    checksum = super::superblock::crc32c(checksum, &generation.to_le_bytes());
    checksum = super::superblock::crc32c(checksum, &buf[..tail]);
    buf[tail + 8..tail + 12].copy_from_slice(&checksum.to_le_bytes());
    true
}

/// 从 mode 推导 dirent 文件类型
pub fn mode_to_dirent_type(mode: u16) -> u8 {
    match mode & 0xF000 {
        0x8000 => EXT4_FT_REG_FILE,
        0x4000 => EXT4_FT_DIR,
        0xA000 => EXT4_FT_SYMLINK,
        0x2000 => EXT4_FT_CHRDEV,
        0x6000 => EXT4_FT_BLKDEV,
        0x1000 => EXT4_FT_FIFO,
        0xC000 => EXT4_FT_SOCK,
        _ => EXT4_FT_UNKNOWN,
    }
}

fn map_initialized_directory_block(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    inode: &Ext4InodeDisk,
    logical_block: u32,
    cache: &BlockCache,
) -> Option<u64> {
    match super::extent::map_block_stable(
        bdev,
        inode,
        sb,
        logical_block,
        cache,
        &|| true,
        super::extent::ExtentLookupMode::Legacy,
    ) {
        Ok(Some(super::extent::ExtentMapping::Initialized(block))) => Some(block),
        // Directories must never interpret an unwritten block's stale physical
        // bytes as dirents.  Corruption is likewise contained before data I/O.
        Ok(Some(super::extent::ExtentMapping::Unwritten(_))) | Ok(None) | Err(_) => None,
    }
}

/// 读取目录内容: 返回 (文件名, inode号, 文件类型) 列表。
/// ★ 经 BlockCache 读数据块；保留 `.`/`..`（POSIX readdir 必需）。
pub fn read_dir(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    cache: &BlockCache,
) -> Vec<(String, u32, u8)> {
    let block_size = sb.block_size();
    let dir_inode = Ext4InodeDisk::read(bdev, sb, groups, dir_inode_num, cache);
    let dir_size = dir_inode.size() as usize;
    let blocks_needed = if dir_size == 0 {
        0
    } else {
        (dir_size + block_size - 1) / block_size
    };

    let mut entries = Vec::new();
    for logical_block in 0..blocks_needed as u32 {
        if let Some(phys_block) =
            map_initialized_directory_block(bdev, sb, &dir_inode, logical_block, cache)
        {
            let buf = cache.read_block_shared(bdev, phys_block);
            parse_dirents(&buf, &mut entries);
        }
    }
    entries
}

fn parse_dirents(buf: &[u8], entries: &mut Vec<(String, u32, u8)>) {
    let mut offset = 0;
    while offset + 8 <= buf.len() {
        let inode = u32::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]);
        let rec_len = u16::from_le_bytes([buf[offset + 4], buf[offset + 5]]) as usize;
        let name_len = buf[offset + 6] as usize;
        let file_type = buf[offset + 7];

        if rec_len == 0 || rec_len < 8 {
            break;
        }

        if inode != 0 && name_len > 0 && offset + 8 + name_len <= buf.len() {
            let name_bytes = &buf[offset + 8..offset + 8 + name_len];
            let name = core::str::from_utf8(name_bytes).unwrap_or("").to_string();
            if !name.is_empty() {
                entries.push((name, inode, file_type));
            }
        }
        offset += rec_len;
    }
}

/// 在目录中查找指定名称的条目（边读块边匹配，命中即返回）。
pub fn find_entry(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    name: &str,
    cache: &BlockCache,
) -> Option<u32> {
    let block_size = sb.block_size();
    let dir_inode = Ext4InodeDisk::read(bdev, sb, groups, dir_inode_num, cache);
    let dir_size = dir_inode.size() as usize;
    let blocks_needed = if dir_size == 0 {
        0
    } else {
        (dir_size + block_size - 1) / block_size
    };

    for logical_block in 0..blocks_needed as u32 {
        if let Some(phys_block) =
            map_initialized_directory_block(bdev, sb, &dir_inode, logical_block, cache)
        {
            let buf = cache.read_block_shared(bdev, phys_block);
            let (found, _examined) = find_in_block(&buf, name);
            if let Some(ino) = found {
                return Some(ino);
            }
        }
    }
    None
}

fn find_in_block(buf: &[u8], name: &str) -> (Option<u32>, usize) {
    let mut offset = 0;
    let mut examined = 0usize;
    while offset + 8 <= buf.len() {
        let inode = u32::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]);
        let rec_len = u16::from_le_bytes([buf[offset + 4], buf[offset + 5]]) as usize;
        let name_len = buf[offset + 6] as usize;
        if rec_len == 0 || rec_len < 8 {
            break;
        }
        examined += 1;
        if inode != 0
            && name_len > 0
            && offset + 8 + name_len <= buf.len()
            && name.len() == name_len
        {
            let entry_name =
                core::str::from_utf8(&buf[offset + 8..offset + 8 + name_len]).unwrap_or("");
            if entry_name == name {
                return (Some(inode), examined);
            }
        }
        offset += rec_len;
    }
    (None, examined)
}

/// Try to add a dirent to an already mapped directory block.  This function
/// never reads or rewrites the inode table and never mutates the extent tree;
/// directory growth is owned by the unique runtime `Ext4NativeInode`.
///
/// `Ok(true)` means the entry was installed, `Ok(false)` means every existing
/// block was full, and `Err` means the canonical mapping/data invariant failed.
pub fn try_add_entry_existing(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    dir_inode_num: u32,
    dir_inode: &Ext4InodeDisk,
    name: &str,
    target_inode: u32,
    file_type: u8,
    cache: &BlockCache,
    stable: &dyn Fn() -> bool,
    mode: super::extent::ExtentLookupMode,
) -> Result<bool, super::extent::ExtentError> {
    let block_size = sb.block_size();
    let name_len = name.len();
    let entry_len = ((8 + name_len + 3) & !3).max(12);
    let usable_end = dirent_usable_end(sb).ok_or(super::extent::ExtentError::Corrupt)?;
    if block_size == 0 || name_len == 0 || name_len > 255 || entry_len > usable_end {
        return Err(super::extent::ExtentError::Corrupt);
    }
    let dir_size = dir_inode.size() as usize;
    let blocks = if dir_size == 0 {
        0
    } else {
        dir_size
            .checked_add(block_size - 1)
            .ok_or(super::extent::ExtentError::Corrupt)?
            / block_size
    };
    let blocks = u32::try_from(blocks).map_err(|_| super::extent::ExtentError::Corrupt)?;

    // 1. Append-heavy build directories almost always have room in their
    // current tail block.  Probe it first (O(1)); only on failure scan older
    // blocks so inode=0 holes left by unlink remain reusable.
    if blocks != 0 {
        let last = blocks - 1;
        let visit = |logical_block: u32| -> Result<bool, super::extent::ExtentError> {
            let mapping = super::extent::map_block_stable(
                bdev,
                dir_inode,
                sb,
                logical_block,
                cache,
                stable,
                mode,
            )?;
            let phys_block = match mapping {
                Some(super::extent::ExtentMapping::Initialized(block)) => block,
                Some(super::extent::ExtentMapping::Unwritten(_)) | None => {
                    return Err(super::extent::ExtentError::Corrupt);
                }
            };
            Ok(try_add_entry_in_block(
                bdev,
                cache,
                phys_block,
                sb,
                dir_inode_num,
                dir_inode.i_generation,
                name,
                target_inode,
                file_type,
                entry_len,
            ))
        };
        if visit(last)? {
            return Ok(true);
        }
        for logical_block in 0..last {
            if visit(logical_block)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Build the complete initial contents of a newly mapped directory block.
/// Passing it into `ensure_block_mapped` makes data initialization part of the
/// same publication transaction as the new extent.
pub fn make_entry_block(
    sb: &Ext4SuperBlock,
    dir_inode_num: u32,
    generation: u32,
    name: &str,
    target_inode: u32,
    file_type: u8,
) -> Result<Vec<u8>, super::extent::ExtentError> {
    let name_len = name.len();
    let entry_len = ((8 + name_len + 3) & !3).max(12);
    let block_size = sb.block_size();
    let usable_end = dirent_usable_end(sb).ok_or(super::extent::ExtentError::Corrupt)?;
    if block_size == 0
        || name_len == 0
        || name_len > 255
        || entry_len > usable_end
        || usable_end > u16::MAX as usize
    {
        return Err(super::extent::ExtentError::Corrupt);
    }
    let mut buf = vec![0u8; block_size];
    buf[0..4].copy_from_slice(&target_inode.to_le_bytes());
    buf[4..6].copy_from_slice(&(usable_end as u16).to_le_bytes());
    buf[6] = name_len as u8;
    buf[7] = file_type;
    buf[8..8 + name_len].copy_from_slice(name.as_bytes());
    if !write_dirent_tail(sb, dir_inode_num, generation, &mut buf) {
        return Err(super::extent::ExtentError::Corrupt);
    }
    Ok(buf)
}

/// 尝试在指定块中添加条目（收缩块尾条目 rec_len 或复用 inode=0 死洞）。成功返回 true。
fn try_add_entry_in_block(
    bdev: &dyn crate::devices::BlockDevice,
    cache: &BlockCache,
    phys_block: u64,
    sb: &Ext4SuperBlock,
    dir_inode_num: u32,
    generation: u32,
    name: &str,
    target_inode: u32,
    file_type: u8,
    need_len: usize,
) -> bool {
    let mut buf = cache.read_block(bdev, phys_block);
    let Some(usable_end) = dirent_usable_end(sb) else {
        return false;
    };
    let mut offset = 0;
    while offset + 8 <= usable_end {
        let rec_len = u16::from_le_bytes([buf[offset + 4], buf[offset + 5]]) as usize;
        if rec_len == 0 || rec_len < 8 {
            break;
        }
        let inode = u32::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]);
        let name_len = buf[offset + 6] as usize;
        let real_len = ((8 + name_len + 3) & !3).max(12);

        // 块尾条目尾部空闲: 分裂
        if (offset + rec_len == usable_end) && (rec_len >= real_len + need_len) {
            let new_off = offset + real_len;
            let new_rec_len = rec_len - real_len;
            buf[offset + 4..offset + 6].copy_from_slice(&(real_len as u16).to_le_bytes());
            buf[new_off..new_off + 4].copy_from_slice(&target_inode.to_le_bytes());
            buf[new_off + 4..new_off + 6].copy_from_slice(&(new_rec_len as u16).to_le_bytes());
            buf[new_off + 6] = name.len() as u8;
            buf[new_off + 7] = file_type;
            buf[new_off + 8..new_off + 8 + name.len()].copy_from_slice(name.as_bytes());
            if !write_dirent_tail(sb, dir_inode_num, generation, &mut buf) {
                return false;
            }
            cache.store_block(bdev, phys_block, buf); // ★[dirent 写回]
            return true;
        }
        // 复用 inode=0 死洞
        if inode == 0 && rec_len >= need_len {
            buf[offset..offset + 4].copy_from_slice(&target_inode.to_le_bytes());
            buf[offset + 4..offset + 6].copy_from_slice(&(rec_len as u16).to_le_bytes());
            buf[offset + 6] = name.len() as u8;
            buf[offset + 7] = file_type;
            buf[offset + 8..offset + 8 + name.len()].copy_from_slice(name.as_bytes());
            if !write_dirent_tail(sb, dir_inode_num, generation, &mut buf) {
                return false;
            }
            cache.store_block(bdev, phys_block, buf); // ★[dirent 写回]
            return true;
        }
        offset += rec_len;
    }
    false
}

/// ★ Phase F3: 从目录中删除指定名称的条目（标准 rec_len 扩展算法）。
/// 块首项置 inode=0；否则扩展前一项 rec_len 覆盖目标项。返回是否找到并删除。
pub fn remove_entry(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    name: &str,
    cache: &BlockCache,
) -> bool {
    remove_entry_impl(bdev, sb, groups, dir_inode_num, name, None, cache)
}

/// Remove `name` only when its authoritative dirent still names
/// `expected_inode`.  Namespace operations already know the VFS target; doing
/// the name+inode validation in the mutation scan avoids a preceding full
/// `find_entry` pass while preserving the stale-target race check.
pub fn remove_entry_if_inode(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    name: &str,
    expected_inode: u32,
    cache: &BlockCache,
) -> bool {
    remove_entry_impl(
        bdev,
        sb,
        groups,
        dir_inode_num,
        name,
        Some(expected_inode),
        cache,
    )
}

fn remove_entry_impl(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    name: &str,
    expected_inode: Option<u32>,
    cache: &BlockCache,
) -> bool {
    let block_size = sb.block_size();
    let dir_inode = Ext4InodeDisk::read(bdev, sb, groups, dir_inode_num, cache);
    let dir_size = dir_inode.size() as usize;
    let blocks = if dir_size == 0 {
        0
    } else {
        (dir_size + block_size - 1) / block_size
    };

    for logical_block in 0..blocks as u32 {
        if let Some(phys_block) =
            map_initialized_directory_block(bdev, sb, &dir_inode, logical_block, cache)
        {
            if remove_in_block(
                bdev,
                sb,
                cache,
                phys_block,
                dir_inode_num,
                dir_inode.i_generation,
                name,
                expected_inode,
            ) {
                return true;
            }
        }
    }
    false
}

/// Replace the inode and type of an existing named entry in place.
/// The caller serializes updates to the containing directory.
pub fn replace_entry(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    name: &str,
    target_inode: u32,
    file_type: u8,
    cache: &BlockCache,
) -> bool {
    let block_size = sb.block_size();
    let dir_inode = Ext4InodeDisk::read(bdev, sb, groups, dir_inode_num, cache);
    let dir_size = dir_inode.size() as usize;
    let blocks = if dir_size == 0 {
        0
    } else {
        (dir_size + block_size - 1) / block_size
    };

    for logical_block in 0..blocks as u32 {
        if let Some(phys_block) =
            map_initialized_directory_block(bdev, sb, &dir_inode, logical_block, cache)
        {
            if replace_in_block(
                bdev,
                sb,
                cache,
                phys_block,
                dir_inode_num,
                dir_inode.i_generation,
                name,
                target_inode,
                file_type,
            ) {
                return true;
            }
        }
    }
    false
}

/// Check directory emptiness from authoritative ext4 dirents.  The caller
/// holds the directory's namespace/group serialization; `.` and `..` are the
/// only entries allowed for an overwrite victim.
pub fn is_empty_dir(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    cache: &BlockCache,
) -> bool {
    read_dir(bdev, sb, groups, dir_inode_num, cache)
        .iter()
        .all(|(name, _, _)| matches!(name.as_str(), "." | ".."))
}

/// Change a moved directory's `..` entry only if it still points to the
/// expected old parent.  The expected-value check makes runtime rollback
/// deterministic instead of overwriting an unrelated concurrent update.
pub fn replace_dotdot(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    dir_inode_num: u32,
    expected_parent: u32,
    new_parent: u32,
    cache: &BlockCache,
) -> bool {
    if find_entry(bdev, sb, groups, dir_inode_num, "..", cache) != Some(expected_parent) {
        return false;
    }
    replace_entry(
        bdev,
        sb,
        groups,
        dir_inode_num,
        "..",
        new_parent,
        EXT4_FT_DIR,
        cache,
    )
}

fn replace_in_block(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    cache: &BlockCache,
    phys_block: u64,
    dir_inode_num: u32,
    generation: u32,
    name: &str,
    target_inode: u32,
    file_type: u8,
) -> bool {
    let mut buf = cache.read_block(bdev, phys_block);
    let Some(usable_end) = dirent_usable_end(sb) else {
        return false;
    };
    let mut offset = 0;
    while offset + 8 <= usable_end {
        let inode = u32::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]);
        let rec_len = u16::from_le_bytes([buf[offset + 4], buf[offset + 5]]) as usize;
        let name_len = buf[offset + 6] as usize;
        if rec_len == 0 || rec_len < 8 {
            break;
        }
        if inode != 0
            && name_len == name.len()
            && offset + 8 + name_len <= buf.len()
            && &buf[offset + 8..offset + 8 + name_len] == name.as_bytes()
        {
            buf[offset..offset + 4].copy_from_slice(&target_inode.to_le_bytes());
            buf[offset + 7] = file_type;
            if !write_dirent_tail(sb, dir_inode_num, generation, &mut buf) {
                return false;
            }
            cache.store_block(bdev, phys_block, buf);
            return true;
        }
        offset += rec_len;
    }
    false
}

fn remove_in_block(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    cache: &BlockCache,
    phys_block: u64,
    dir_inode_num: u32,
    generation: u32,
    name: &str,
    expected_inode: Option<u32>,
) -> bool {
    let mut buf = cache.read_block(bdev, phys_block);
    let Some(usable_end) = dirent_usable_end(sb) else {
        return false;
    };
    let mut offset = 0;
    let mut prev_off: Option<usize> = None;
    while offset + 8 <= usable_end {
        let inode = u32::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]);
        let rec_len = u16::from_le_bytes([buf[offset + 4], buf[offset + 5]]) as usize;
        let name_len = buf[offset + 6] as usize;
        if rec_len == 0 || rec_len < 8 {
            break;
        }
        if inode != 0
            && expected_inode.is_none_or(|expected| inode == expected)
            && name_len > 0
            && offset + 8 + name_len <= buf.len()
            && name.len() == name_len
        {
            let entry_name =
                core::str::from_utf8(&buf[offset + 8..offset + 8 + name_len]).unwrap_or("");
            if entry_name == name {
                if let Some(po) = prev_off {
                    let prev_rec = u16::from_le_bytes([buf[po + 4], buf[po + 5]]) as usize;
                    let new_rec = prev_rec + rec_len;
                    buf[po + 4..po + 6].copy_from_slice(&(new_rec as u16).to_le_bytes());
                } else {
                    buf[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());
                }
                if !write_dirent_tail(sb, dir_inode_num, generation, &mut buf) {
                    return false;
                }
                cache.store_block(bdev, phys_block, buf); // ★[dirent 写回]
                return true;
            }
        }
        prev_off = Some(offset);
        offset += rec_len;
    }
    false
}

/// ★ Phase F3: 初始化一个新目录的数据块（写入 `.` 和 `..`）。
pub fn init_dir_block(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    cache: &BlockCache,
    phys_block: u64,
    self_inode: u32,
    generation: u32,
    parent_inode: u32,
) {
    let block_size = sb.block_size();
    let usable_end = dirent_usable_end(sb).expect("ext4 directory block too small");
    let mut buf = vec![0u8; block_size];
    // `.`: offset 0
    let dot_len = 12usize;
    buf[0..4].copy_from_slice(&self_inode.to_le_bytes());
    buf[4..6].copy_from_slice(&(dot_len as u16).to_le_bytes());
    buf[6] = 1;
    buf[7] = EXT4_FT_DIR;
    buf[8] = b'.';
    // `..`: offset 12，rec_len 覆盖剩余
    let dotdot_rec = usable_end - dot_len;
    buf[dot_len..dot_len + 4].copy_from_slice(&parent_inode.to_le_bytes());
    buf[dot_len + 4..dot_len + 6].copy_from_slice(&(dotdot_rec as u16).to_le_bytes());
    buf[dot_len + 6] = 2;
    buf[dot_len + 7] = EXT4_FT_DIR;
    buf[dot_len + 8] = b'.';
    buf[dot_len + 9] = b'.';
    assert!(write_dirent_tail(sb, self_inode, generation, &mut buf));
    cache.store_block(bdev, phys_block, buf); // ★[dirent 写回]
}
