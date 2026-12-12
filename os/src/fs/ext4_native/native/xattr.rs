//! Native ext4 extended attributes.
//!
//! Reads both Linux inode-body and external-block EAs.  Mutations publish one
//! private external EA block and clear the inode-body copy, so an inode cache
//! eviction or a later mount reconstructs exactly the same attribute table.

use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::syscall::SysError;

use super::{
    bitmap,
    inode_table::{self, Ext4InodeDisk},
    superblock::crc32c,
    Ext4FileSystem,
};

const EXT4_XATTR_MAGIC: u32 = 0xEA02_0000;
const EXTERNAL_HEADER_SIZE: usize = 32;
const ENTRY_FIXED_SIZE: usize = 16;
const EXT4_XATTR_REFCOUNT_MAX: u32 = 1024;
static EA_REF_BUSY: AtomicBool = AtomicBool::new(false);

struct EaRefGuard;

impl EaRefGuard {
    fn acquire() -> Self {
        while EA_REF_BUSY
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}

impl Drop for EaRefGuard {
    fn drop(&mut self) {
        EA_REF_BUSY.store(false, Ordering::Release);
    }
}

#[inline]
fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn prefixed_name(index: u8, suffix: &[u8]) -> Result<String, SysError> {
    let suffix = core::str::from_utf8(suffix).map_err(|_| SysError::EIO)?;
    let mut out = match index {
        0 => String::new(),
        1 => String::from("user."),
        2 if suffix.is_empty() => return Ok(String::from("system.posix_acl_access")),
        3 if suffix.is_empty() => return Ok(String::from("system.posix_acl_default")),
        4 => String::from("trusted."),
        5 => String::from("lustre."),
        6 => String::from("security."),
        7 => String::from("system."),
        8 if suffix.is_empty() => return Ok(String::from("system.richacl")),
        _ => return Err(SysError::EIO),
    };
    out.push_str(suffix);
    Ok(out)
}

fn indexed_name(name: &str) -> Result<(u8, &[u8]), SysError> {
    if name == "system.posix_acl_access" {
        return Ok((2, &[]));
    }
    if name == "system.posix_acl_default" {
        return Ok((3, &[]));
    }
    if name == "system.richacl" {
        return Ok((8, &[]));
    }
    for (prefix, index) in [
        ("security.", 6),
        ("trusted.", 4),
        ("system.", 7),
        ("lustre.", 5),
        ("user.", 1),
    ] {
        if let Some(suffix) = name.strip_prefix(prefix) {
            if suffix.is_empty() || suffix.len() > u8::MAX as usize {
                return Err(SysError::ERANGE);
            }
            return Ok((index, suffix.as_bytes()));
        }
    }
    if name.is_empty() || name.len() > u8::MAX as usize {
        Err(SysError::ERANGE)
    } else {
        // Preserve Linux/e2fsprogs-created index-0 names even though the
        // syscall namespace gate never permits users to create new ones.
        Ok((0, name.as_bytes()))
    }
}

/// Parse entries in either an inode-body area or an external EA block.
fn parse_entries(
    bytes: &[u8],
    mut entry: usize,
    value_base: usize,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), SysError> {
    let mut first_value = bytes.len();
    while entry.checked_add(4).is_some_and(|end| end <= bytes.len()) {
        if bytes[entry..entry + 4] == [0; 4] {
            return if entry + 4 <= first_value {
                Ok(())
            } else {
                Err(SysError::EIO)
            };
        }
        let name_len = bytes[entry] as usize;
        let name_index = bytes[entry + 1];
        let value_off = u16::from_le_bytes([bytes[entry + 2], bytes[entry + 3]]) as usize;
        let value_inum = u32::from_le_bytes(bytes[entry + 4..entry + 8].try_into().unwrap());
        let value_size =
            u32::from_le_bytes(bytes[entry + 8..entry + 12].try_into().unwrap()) as usize;
        let entry_size = ENTRY_FIXED_SIZE
            .checked_add(align4(name_len))
            .ok_or(SysError::EIO)?;
        let entry_end = entry.checked_add(entry_size).ok_or(SysError::EIO)?;
        let name_end = entry
            .checked_add(ENTRY_FIXED_SIZE + name_len)
            .ok_or(SysError::EIO)?;
        if (name_len == 0 && !matches!(name_index, 2 | 3 | 8))
            || entry_end > bytes.len()
            || name_end > bytes.len()
        {
            return Err(SysError::EIO);
        }
        // EA_INODE stores large values in a second inode.  The native driver
        // does not implement that ext4 feature and must not pretend the bytes
        // are inline.
        if value_inum != 0 {
            return Err(SysError::EOPNOTSUPP);
        }
        let value_start = value_base.checked_add(value_off).ok_or(SysError::EIO)?;
        let value_end = value_start.checked_add(value_size).ok_or(SysError::EIO)?;
        if value_off & 3 != 0 || value_end > bytes.len() {
            return Err(SysError::EIO);
        }
        if value_size != 0 {
            first_value = first_value.min(value_start);
        }
        let name = prefixed_name(
            name_index,
            &bytes[entry + ENTRY_FIXED_SIZE..entry + ENTRY_FIXED_SIZE + name_len],
        )?;
        if out
            .insert(name, bytes[value_start..value_end].to_vec())
            .is_some()
        {
            return Err(SysError::EIO);
        }
        entry = entry_end;
    }
    Err(SysError::EIO)
}

fn external_checksum(fs: &Ext4FileSystem, block: u64, bytes: &[u8]) -> u32 {
    let mut checksum = crc32c(fs.superblock.metadata_checksum_seed(), &block.to_le_bytes());
    checksum = crc32c(checksum, &bytes[..16]);
    checksum = crc32c(checksum, &[0; 4]);
    crc32c(checksum, &bytes[20..])
}

fn validate_external_block(fs: &Ext4FileSystem, block: u64, bytes: &[u8]) -> Result<(), SysError> {
    let refs = bytes
        .get(4..8)
        .map(|raw| u32::from_le_bytes(raw.try_into().unwrap()))
        .unwrap_or(0);
    if bytes.len() < EXTERNAL_HEADER_SIZE
        || u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != EXT4_XATTR_MAGIC
        || refs == 0
        || refs > EXT4_XATTR_REFCOUNT_MAX
        || u32::from_le_bytes(bytes[8..12].try_into().unwrap()) != 1
    {
        return Err(SysError::EIO);
    }
    if fs.superblock.has_metadata_checksum() {
        let stored = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        if stored != external_checksum(fs, block, bytes) {
            return Err(SysError::EIO);
        }
    }
    Ok(())
}

pub fn load(
    fs: &Ext4FileSystem,
    inode_number: u32,
    disk: &Ext4InodeDisk,
) -> Result<BTreeMap<String, Vec<u8>>, SysError> {
    let mut out = BTreeMap::new();
    let inode_size = fs.superblock.inode_size();
    if inode_size >= 132 {
        let gd = fs.snapshot_group_of_inode(inode_number);
        let index = fs.superblock.inode_index_in_group(inode_number);
        let byte =
            gd.inode_table_block() as usize * fs.superblock.block_size() + index * inode_size;
        let block_number = (byte / fs.superblock.block_size()) as u64;
        let offset = byte % fs.superblock.block_size();
        let block = fs
            .block_cache
            .read_block_shared(&*fs.block_device, block_number);
        let raw = &block[offset..offset + inode_size];
        let extra = u16::from_le_bytes([raw[128], raw[129]]) as usize;
        if let Some(inline) = raw.get(128usize.saturating_add(extra)..) {
            if inline.len() >= 4
                && u32::from_le_bytes(inline[..4].try_into().unwrap()) == EXT4_XATTR_MAGIC
            {
                // For inode-body attributes e_value_offs is relative to the
                // first entry byte immediately after the four-byte magic.
                parse_entries(inline, 4, 4, &mut out)?;
            }
        }
    }
    let block = disk.xattr_block();
    if block != 0 {
        if block < fs.superblock.first_data_block as u64 || block >= fs.superblock.blocks_count {
            return Err(SysError::EIO);
        }
        let bytes = fs.block_cache.read_block_shared(&*fs.block_device, block);
        validate_external_block(fs, block, &bytes)?;
        parse_entries(&bytes, EXTERNAL_HEADER_SIZE, 0, &mut out)?;
    }
    Ok(out)
}

fn encode_external(
    fs: &Ext4FileSystem,
    block: u64,
    attrs: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<u8>, SysError> {
    let block_size = fs.superblock.block_size();
    let mut bytes = vec![0u8; block_size];
    bytes[0..4].copy_from_slice(&EXT4_XATTR_MAGIC.to_le_bytes());
    bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
    bytes[8..12].copy_from_slice(&1u32.to_le_bytes());

    let mut entry = EXTERNAL_HEADER_SIZE;
    let mut value_cursor = block_size;
    let mut ordered = Vec::with_capacity(attrs.len());
    for (name, value) in attrs {
        let (index, suffix) = indexed_name(name)?;
        ordered.push((index, suffix, value));
    }
    // External ext4 EA entries have an on-disk order independent of the full
    // logical key: index, suffix length, then suffix bytes.
    ordered.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.len().cmp(&right.1.len()))
            .then_with(|| left.1.cmp(right.1))
    });
    for (index, suffix, value) in ordered {
        let entry_size = ENTRY_FIXED_SIZE + align4(suffix.len());
        value_cursor = value_cursor
            .checked_sub(value.len())
            .map(|start| start & !3)
            .ok_or(SysError::ENOSPC)?;
        if entry
            .checked_add(entry_size + 4)
            .is_none_or(|end| end > value_cursor)
            || (!value.is_empty() && value_cursor > u16::MAX as usize)
        {
            return Err(SysError::ENOSPC);
        }
        bytes[entry] = suffix.len() as u8;
        bytes[entry + 1] = index;
        let value_off = if value.is_empty() {
            0
        } else {
            value_cursor as u16
        };
        bytes[entry + 2..entry + 4].copy_from_slice(&value_off.to_le_bytes());
        bytes[entry + 8..entry + 12].copy_from_slice(&(value.len() as u32).to_le_bytes());
        bytes[entry + ENTRY_FIXED_SIZE..entry + ENTRY_FIXED_SIZE + suffix.len()]
            .copy_from_slice(suffix);
        if !value.is_empty() {
            bytes[value_cursor..value_cursor + value.len()].copy_from_slice(value);
        }
        entry += entry_size;
    }
    if fs.superblock.has_metadata_checksum() {
        let checksum = external_checksum(fs, block, &bytes);
        bytes[16..20].copy_from_slice(&checksum.to_le_bytes());
    }
    Ok(bytes)
}

pub struct PreparedXattr {
    old_block: u64,
    block: u64,
}

/// Allocate/validate and durably populate the EA block without holding the
/// inode metadata spin lock.  The inode's xattr transaction lock keeps the old
/// pointer stable until `commit` publishes it.
pub fn prepare(
    fs: &Ext4FileSystem,
    old: u64,
    attrs: &BTreeMap<String, Vec<u8>>,
) -> Result<PreparedXattr, SysError> {
    if !fs.superblock.supports_xattr() {
        return Err(SysError::EOPNOTSUPP);
    }
    // Validate capacity and namespace encoding before allocating anything.
    let _ = encode_external(fs, 0, attrs)?;

    if old != 0 {
        let old_bytes = fs.block_cache.read_block_shared(&*fs.block_device, old);
        validate_external_block(fs, old, &old_bytes)?;
    }
    if attrs.is_empty() {
        return Ok(PreparedXattr {
            old_block: old,
            block: 0,
        });
    }
    // Always copy-on-write, even for a private predecessor.  The new EA block
    // reaches stable storage before the inode pointer is dirtied; the old block
    // remains allocated until a later sync makes that pointer durable.  This
    // prevents a torn multi-sector xattr update from destroying the last valid
    // copy and also handles Linux-shared EA blocks without in-place mutation.
    let block = bitmap::alloc_block(&*fs.block_device, &fs.superblock, fs, &fs.block_cache)
        .ok_or(SysError::ENOSPC)?;
    let encoded = match encode_external(fs, block, attrs) {
        Ok(encoded) => encoded,
        Err(error) => {
            if block != old {
                let _ = bitmap::free_block(
                    &*fs.block_device,
                    &fs.superblock,
                    fs,
                    &fs.block_cache,
                    block,
                );
            }
            return Err(error);
        }
    };
    // The EA payload reaches the device before a newly allocated pointer can
    // become visible in the inode.  The predecessor is never overwritten in
    // place and remains valid until the filesystem-level sync cutoff retires it.
    fs.block_cache
        .write_block(&*fs.block_device, block, &encoded);
    Ok(PreparedXattr {
        old_block: old,
        block,
    })
}

/// Publish an already populated EA block in the inode metadata.  No device I/O
/// or bitmap allocation occurs while the caller holds `disk_inode`.
pub fn commit(
    fs: &Ext4FileSystem,
    inode_number: u32,
    disk: &mut Ext4InodeDisk,
    prepared: PreparedXattr,
) -> Option<u64> {
    assert_eq!(
        disk.xattr_block(),
        prepared.old_block,
        "ext4 xattr pointer changed outside the transaction gate"
    );
    if prepared.block != prepared.old_block {
        disk.set_xattr_block(prepared.block);
        if prepared.old_block == 0 && prepared.block != 0 {
            disk.i_blocks_lo = disk
                .i_blocks_lo
                .checked_add((fs.superblock.block_size() / 512) as u32)
                .expect("ext4 xattr block count overflow");
        } else if prepared.old_block != 0 && prepared.block == 0 {
            disk.i_blocks_lo = disk
                .i_blocks_lo
                .checked_sub((fs.superblock.block_size() / 512) as u32)
                .expect("ext4 xattr block count underflow");
        }
    }
    disk.clear_inline_xattrs();
    disk.xattr_checksum_dirty = true;
    let gd = fs.snapshot_group_of_inode(inode_number);
    inode_table::write_inode(
        &*fs.block_device,
        &fs.superblock,
        core::slice::from_ref(&gd),
        inode_number,
        disk,
        &fs.block_cache,
    );
    (prepared.old_block != 0 && prepared.block != prepared.old_block).then_some(prepared.old_block)
}

/// Release an inode's external EA reference during final inode reclamation.
/// Shared Linux-created blocks retain their other owners; private RyOS blocks
/// return to the block bitmap.
pub fn release(fs: &Ext4FileSystem, block: u64) -> Result<(), SysError> {
    if block == 0 {
        return Ok(());
    }
    let _ref_transaction = EaRefGuard::acquire();
    let mut bytes = fs
        .block_cache
        .read_block_shared(&*fs.block_device, block)
        .as_ref()
        .clone();
    validate_external_block(fs, block, &bytes)?;
    let refs = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if refs == 0 {
        return Err(SysError::EIO);
    }
    if refs == 1 {
        if !bitmap::free_block(
            &*fs.block_device,
            &fs.superblock,
            fs,
            &fs.block_cache,
            block,
        ) {
            return Err(SysError::EIO);
        }
    } else {
        bytes[4..8].copy_from_slice(&(refs - 1).to_le_bytes());
        if fs.superblock.has_metadata_checksum() {
            bytes[16..20].fill(0);
            let checksum = external_checksum(fs, block, &bytes);
            bytes[16..20].copy_from_slice(&checksum.to_le_bytes());
        }
        fs.block_cache.write_block(&*fs.block_device, block, &bytes);
    }
    Ok(())
}
