//! ext4 Group Descriptor 解析
//!
//! ★ 重写文件系统 Phase F1: block group descriptor
//! 每个 group descriptor 描述一个 block group 的 bitmap 和 inode table 位置。

extern crate alloc;

use alloc::{vec, vec::Vec};

use super::superblock::{crc32c, Ext4SuperBlock};

const BLOCK_BITMAP_CSUM_LO: usize = 0x18;
const INODE_BITMAP_CSUM_LO: usize = 0x1A;
const GROUP_DESC_CSUM: usize = 0x1E;
const BLOCK_BITMAP_CSUM_HI: usize = 0x38;
const INODE_BITMAP_CSUM_HI: usize = 0x3A;

pub(crate) const EXT4_BG_INODE_UNINIT: u16 = 0x0001;
pub(crate) const EXT4_BG_INODE_ZEROED: u16 = 0x0004;

#[inline]
fn descriptor_mut<'a>(
    sb: &Ext4SuperBlock,
    gdt_block: &'a mut [u8],
    offset: usize,
) -> Option<&'a mut [u8]> {
    gdt_block.get_mut(offset..offset.checked_add(sb.desc_size())?)
}

/// Set the metadata_csum checksum of one group descriptor in its on-disk
/// representation.  Linux seeds CRC32C with the filesystem checksum seed,
/// then covers the little-endian group number and the complete descriptor
/// with bg_checksum treated as zero; only the low 16 bits are stored.
pub(crate) fn update_descriptor_checksum(sb: &Ext4SuperBlock, group: usize, descriptor: &mut [u8]) {
    if !sb.has_metadata_checksum()
        || descriptor.len() < sb.desc_size()
        || sb.desc_size() < GROUP_DESC_CSUM + 2
    {
        return;
    }
    let desc_size = sb.desc_size();
    let mut checksum = crc32c(sb.metadata_checksum_seed(), &(group as u32).to_le_bytes());
    checksum = crc32c(checksum, &descriptor[..GROUP_DESC_CSUM]);
    checksum = crc32c(checksum, &[0, 0]);
    checksum = crc32c(checksum, &descriptor[GROUP_DESC_CSUM + 2..desc_size]);
    descriptor[GROUP_DESC_CSUM..GROUP_DESC_CSUM + 2]
        .copy_from_slice(&(checksum as u16).to_le_bytes());
}

#[inline]
fn bitmap_checksum(sb: &Ext4SuperBlock, bitmap: &[u8], bytes: usize) -> Option<u32> {
    let data = bitmap.get(..bytes)?;
    Some(crc32c(sb.metadata_checksum_seed(), data))
}

/// Update the inode-bitmap checksum fields and then the descriptor checksum.
/// Both updates operate on the caller's resident bitmap/GDT transaction.
pub(crate) fn update_inode_bitmap_metadata(
    sb: &Ext4SuperBlock,
    group: usize,
    bitmap: &[u8],
    gdt_block: &mut [u8],
    offset: usize,
) {
    if !sb.has_metadata_checksum() {
        return;
    }
    let Some(checksum) = bitmap_checksum(sb, bitmap, sb.inodes_per_group() / 8) else {
        return;
    };
    let Some(descriptor) = descriptor_mut(sb, gdt_block, offset) else {
        return;
    };
    descriptor[INODE_BITMAP_CSUM_LO..INODE_BITMAP_CSUM_LO + 2]
        .copy_from_slice(&(checksum as u16).to_le_bytes());
    if sb.desc_size() >= INODE_BITMAP_CSUM_HI + 2 {
        descriptor[INODE_BITMAP_CSUM_HI..INODE_BITMAP_CSUM_HI + 2]
            .copy_from_slice(&((checksum >> 16) as u16).to_le_bytes());
    }
    update_descriptor_checksum(sb, group, descriptor);
}

/// Update the block-bitmap checksum fields and then the descriptor checksum.
pub(crate) fn update_block_bitmap_metadata(
    sb: &Ext4SuperBlock,
    group: usize,
    bitmap: &[u8],
    gdt_block: &mut [u8],
    offset: usize,
) {
    if !sb.has_metadata_checksum() {
        return;
    }
    let Some(checksum) = bitmap_checksum(sb, bitmap, sb.clusters_per_group() / 8) else {
        return;
    };
    let Some(descriptor) = descriptor_mut(sb, gdt_block, offset) else {
        return;
    };
    descriptor[BLOCK_BITMAP_CSUM_LO..BLOCK_BITMAP_CSUM_LO + 2]
        .copy_from_slice(&(checksum as u16).to_le_bytes());
    if sb.desc_size() >= BLOCK_BITMAP_CSUM_HI + 2 {
        descriptor[BLOCK_BITMAP_CSUM_HI..BLOCK_BITMAP_CSUM_HI + 2]
            .copy_from_slice(&((checksum >> 16) as u16).to_le_bytes());
    }
    update_descriptor_checksum(sb, group, descriptor);
}

/// Group Descriptor（64-byte 版本，s_desc_size=64）
/// ★ 4.4 加 Clone derive（snapshot_group 快照需要）
#[derive(Clone)]
pub struct Ext4GroupDescriptor {
    pub block_bitmap_lo: u32, // block bitmap 起始块号（低32）
    pub inode_bitmap_lo: u32, // inode bitmap 起始块号
    pub inode_table_lo: u32,  // inode table 起始块号
    pub free_blocks_lo: u16,  // 空闲块数
    pub free_inodes_lo: u16,  // 空闲 inode 数
    pub used_dirs_lo: u16,    // 已用目录数
    pub flags: u16,
    pub itable_unused_lo: u16,
    pub block_bitmap_hi: u32, // block bitmap（高32，64-bit 特性）
    pub inode_bitmap_hi: u32,
    pub inode_table_hi: u32,
    pub free_blocks_hi: u16,
    pub free_inodes_hi: u16,
    pub used_dirs_hi: u16,
    pub itable_unused_hi: u16,
}

impl Ext4GroupDescriptor {
    /// 从一段【含本 descriptor 起始字节】的缓冲解析字段（d[0..] 即 descriptor 首字节）。
    fn from_bytes(d: &[u8], desc_size: usize) -> Self {
        let block_bitmap_lo = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
        let inode_bitmap_lo = u32::from_le_bytes([d[4], d[5], d[6], d[7]]);
        let inode_table_lo = u32::from_le_bytes([d[8], d[9], d[10], d[11]]);
        let free_blocks_lo = u16::from_le_bytes([d[12], d[13]]);
        let free_inodes_lo = u16::from_le_bytes([d[14], d[15]]);
        let used_dirs_lo = u16::from_le_bytes([d[16], d[17]]);
        let flags = u16::from_le_bytes([d[18], d[19]]);
        let itable_unused_lo = u16::from_le_bytes([d[28], d[29]]);
        let (
            block_bitmap_hi,
            inode_bitmap_hi,
            inode_table_hi,
            free_blocks_hi,
            free_inodes_hi,
            used_dirs_hi,
            itable_unused_hi,
        ) = if desc_size >= 64 {
            (
                u32::from_le_bytes([d[32], d[33], d[34], d[35]]),
                u32::from_le_bytes([d[36], d[37], d[38], d[39]]),
                u32::from_le_bytes([d[40], d[41], d[42], d[43]]),
                u16::from_le_bytes([d[44], d[45]]),
                u16::from_le_bytes([d[46], d[47]]),
                u16::from_le_bytes([d[48], d[49]]),
                u16::from_le_bytes([d[50], d[51]]),
            )
        } else {
            (0, 0, 0, 0, 0, 0, 0)
        };
        Self {
            block_bitmap_lo,
            inode_bitmap_lo,
            inode_table_lo,
            free_blocks_lo,
            free_inodes_lo,
            used_dirs_lo,
            flags,
            itable_unused_lo,
            block_bitmap_hi,
            inode_bitmap_hi,
            inode_table_hi,
            free_blocks_hi,
            free_inodes_hi,
            used_dirs_hi,
            itable_unused_hi,
        }
    }

    /// ★ [写回] 运行期读 descriptor：经 block_cache 读穿（命中纯内存,不碰设备锁/不做锁内 IO）。
    pub fn read(
        bdev: &dyn crate::devices::BlockDevice,
        sb: &super::superblock::Ext4SuperBlock,
        group: usize,
        cache: &super::block_cache::BlockCache,
    ) -> Self {
        let desc_size = sb.desc_size();
        let desc_byte_offset = sb.gdt_offset_bytes() + group * desc_size;
        let block_size = sb.block_size();
        let block_num = (desc_byte_offset / block_size) as u64;
        let in_block_off = desc_byte_offset % block_size;
        // desc_size(=64) 整除 block_size(=4096) → descriptor 永不跨 4096 块边界,单块读即可。
        let block = cache.read_block_shared(bdev, block_num);
        Self::from_bytes(&block[in_block_off..], desc_size)
    }

    /// ★ 启动期(mount)专用：直接 sector IO 读 descriptor。
    ///   mount 在 BlockCache 建立之前、且 IO_WFI 未就绪(WFI 块 IO 不可用)，必须走 vendor 同步直读。
    pub fn read_direct(
        bdev: &dyn crate::devices::BlockDevice,
        sb: &super::superblock::Ext4SuperBlock,
        group: usize,
    ) -> Self {
        let desc_size = sb.desc_size();
        let desc_byte_offset = sb.gdt_offset_bytes() + group * desc_size;
        let sector = desc_byte_offset / 512;
        let in_sector_offset = desc_byte_offset % 512;
        let mut buf = [0u8; 512];
        bdev.direct_read_block(sector, &mut buf);
        Self::from_bytes(&buf[in_sector_offset..], desc_size)
    }

    /// Startup bulk reader.  Descriptors are 32/64 bytes and many share one
    /// sector; `read_direct` per group therefore re-read the same sector up to
    /// sixteen times.  Read each ext4 block once and parse every descriptor it
    /// contains, keeping boot-time synchronous VirtIO submissions bounded by
    /// GDT blocks rather than group count.
    pub fn read_all_direct(
        bdev: &dyn crate::devices::BlockDevice,
        sb: &super::superblock::Ext4SuperBlock,
        group_count: usize,
    ) -> Vec<Self> {
        let desc_size = sb.desc_size();
        let block_size = sb.block_size();
        if desc_size == 0 || block_size == 0 || block_size % desc_size != 0 {
            return (0..group_count)
                .map(|group| Self::read_direct(bdev, sb, group))
                .collect();
        }
        let gdt_start = sb.gdt_offset_bytes();
        let mut groups = Vec::with_capacity(group_count);
        let mut group = 0usize;

        while group < group_count {
            let desc_offset = gdt_start + group * desc_size;
            let block_base = desc_offset / block_size * block_size;
            let mut block = vec![0u8; block_size];
            bdev.direct_read_block(block_base / 512, &mut block);

            while group < group_count {
                let offset = gdt_start + group * desc_size;
                if offset < block_base || offset + desc_size > block_base + block_size {
                    break;
                }
                let in_block = offset - block_base;
                groups.push(Self::from_bytes(&block[in_block..], desc_size));
                group += 1;
            }
        }
        groups
    }

    /// block bitmap 的完整块号（64-bit）
    pub fn block_bitmap_block(&self) -> u64 {
        (self.block_bitmap_lo as u64) | ((self.block_bitmap_hi as u64) << 32)
    }

    /// inode bitmap 的完整块号
    pub fn inode_bitmap_block(&self) -> u64 {
        (self.inode_bitmap_lo as u64) | ((self.inode_bitmap_hi as u64) << 32)
    }

    /// inode table 的完整块号
    pub fn inode_table_block(&self) -> u64 {
        (self.inode_table_lo as u64) | ((self.inode_table_hi as u64) << 32)
    }

    /// 空闲块数
    pub fn free_blocks(&self) -> u32 {
        (self.free_blocks_lo as u32) | ((self.free_blocks_hi as u32) << 16)
    }

    /// 空闲 inode 数
    pub fn free_inodes(&self) -> u32 {
        (self.free_inodes_lo as u32) | ((self.free_inodes_hi as u32) << 16)
    }

    /// 已用目录数
    pub fn used_dirs(&self) -> u32 {
        (self.used_dirs_lo as u32) | ((self.used_dirs_hi as u32) << 16)
    }

    pub fn itable_unused(&self) -> u32 {
        (self.itable_unused_lo as u32) | ((self.itable_unused_hi as u32) << 16)
    }

    pub fn set_itable_unused(&mut self, count: u32) {
        self.itable_unused_lo = count as u16;
        self.itable_unused_hi = (count >> 16) as u16;
    }

    /// 增加 used_dirs 计数
    pub fn inc_used_dirs(&mut self) {
        let cur = self.used_dirs();
        let new = cur + 1;
        self.used_dirs_lo = new as u16;
        self.used_dirs_hi = (new >> 16) as u16;
    }

    /// 减少 used_dirs 计数
    pub fn dec_used_dirs(&mut self) {
        let cur = self.used_dirs();
        let new = cur.saturating_sub(1);
        self.used_dirs_lo = new as u16;
        self.used_dirs_hi = (new >> 16) as u16;
    }
}

/// Exact filesystem block containing one group descriptor.
pub fn group_desc_block(sb: &super::superblock::Ext4SuperBlock, group: usize) -> u64 {
    ((sb.gdt_offset_bytes() + group * sb.desc_size()) / sb.block_size()) as u64
}

/// ★ Phase F3: 把 group descriptor 写回磁盘（bitmap 计数变化后调用）
/// 不可替代性: alloc/free inode/block 后必须回写 desc 的 free_inodes/free_blocks，
/// 否则下次 alloc 因 free 计数为 0 误判跳过该 group，过早 ENOSPC。
pub fn write_group_desc(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &super::superblock::Ext4SuperBlock,
    group: usize,
    gd: &Ext4GroupDescriptor,
    cache: &super::block_cache::BlockCache,
) {
    let desc_size = sb.desc_size();
    let desc_byte_offset = sb.gdt_offset_bytes() + group * desc_size;
    let block_size = sb.block_size();
    let block_num = (desc_byte_offset / block_size) as u64;
    let in_block_off = desc_byte_offset % block_size;
    // desc_size(=64) 整除 block_size(=4096) → descriptor 永不跨块；单块 RMW（modify_block 分片锁原子 +
    // 写回标脏,锁内零块 IO）。同块多 descriptor 的并发 RMW 由 modify_block 的分片锁串行化,无丢更新。
    let write_hi = desc_size >= 64;
    cache.modify_block(bdev, block_num, |buf: &mut [u8]| {
        let d = &mut buf[in_block_off..in_block_off + desc_size];
        d[0..4].copy_from_slice(&gd.block_bitmap_lo.to_le_bytes());
        d[4..8].copy_from_slice(&gd.inode_bitmap_lo.to_le_bytes());
        d[8..12].copy_from_slice(&gd.inode_table_lo.to_le_bytes());
        d[12..14].copy_from_slice(&gd.free_blocks_lo.to_le_bytes());
        d[14..16].copy_from_slice(&gd.free_inodes_lo.to_le_bytes());
        d[16..18].copy_from_slice(&gd.used_dirs_lo.to_le_bytes());
        d[18..20].copy_from_slice(&gd.flags.to_le_bytes());
        d[28..30].copy_from_slice(&gd.itable_unused_lo.to_le_bytes());
        if write_hi {
            d[32..36].copy_from_slice(&gd.block_bitmap_hi.to_le_bytes());
            d[36..40].copy_from_slice(&gd.inode_bitmap_hi.to_le_bytes());
            d[40..44].copy_from_slice(&gd.inode_table_hi.to_le_bytes());
            d[44..46].copy_from_slice(&gd.free_blocks_hi.to_le_bytes());
            d[46..48].copy_from_slice(&gd.free_inodes_hi.to_le_bytes());
            d[48..50].copy_from_slice(&gd.used_dirs_hi.to_le_bytes());
            d[50..52].copy_from_slice(&gd.itable_unused_hi.to_le_bytes());
        }
        update_descriptor_checksum(sb, group, d);
    });
}
