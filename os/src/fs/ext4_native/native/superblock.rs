//! ext4 SuperBlock 解析
//!
//! ★ 重写文件系统 Phase F1: 从磁盘读取 ext4 superblock
//! 不可替代性: lwext4 C 库不可重入，其"读"操作也修改全局 block cache。
//! 重写为纯 Rust 实现，所有操作通过 block_device 直接读写，无全局状态。
//! per-inode 锁实现真正的多核并发。

use core::mem;
use hal::addr::PhysAddr;

use super::block_cache::BlockCache;

/// ext4 魔数
const EXT4_MAGIC: u16 = 0xEF53;

/// ext4 SuperBlock 原始字节布局（偏移 1024 处，长度 1024）——仅声明我们关心的字段。
/// 注意：本结构当前【未被使用】（真正的解析见下方 read() 手工字节偏移），且字段偏移有误。
#[repr(C, packed)]
pub struct Ext4SuperBlockRaw {
    pub s_inodes_count: u32,         // 偏移 0
    pub s_blocks_count_lo: u32,      // 偏移 4
    pub s_r_blocks_count_lo: u32,    // 偏移 8
    pub s_free_blocks_count_lo: u32, // 偏移 12
    pub s_free_inodes_count: u32,    // 偏移 16
    pub s_first_data_block: u32,     // 偏移 20
    pub s_log_block_size: u32,       // 偏移 24
    _reserved0: [u8; 4],             // 偏移 28
    pub s_blocks_per_group: u32,     // 偏移 32
    pub s_inodes_per_group: u32, // 真实盘上偏移 40；本结构声明漏了 4 字节（s_clusters_per_group），此字段实际落 36、s_magic 落 52。本结构未被使用，实际解析走下方手工字节偏移
    _reserved1: [u8; 12],        // 偏移 44-55
    pub s_magic: u16,            // 偏移 56
    _padding0: [u8; 2],          // 偏移 58
    _reserved2: [u8; 28],        // 偏移 60-87
    pub s_inode_size: u16,       // 偏移 88
    _reserved3: [u8; 164],       // 偏移 90-253
    pub s_desc_size: u16,        // 偏移 254
                                 // 其余字段按需添加
}

/// 解析后的 SuperBlock
pub struct Ext4SuperBlock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub free_blocks_count: u64,
    pub free_inodes_count: u32,
    pub first_data_block: u32,
    pub log_block_size: u32,
    pub blocks_per_group: u32,
    pub clusters_per_group: u32,
    pub inodes_per_group: u32,
    pub inode_size: u16,
    pub desc_size: u16,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    pub uuid: [u8; 16],
    pub checksum_seed: u32,
}

impl Ext4SuperBlock {
    /// 从块设备读取 superblock
    /// superblock 位于字节偏移 1024，占用 1 个块（块大小 >= 1024）或 2 个扇区
    pub fn read(bdev: &dyn crate::devices::BlockDevice) -> Self {
        // superblock 在字节偏移 1024 = 扇区 2
        let mut buf = [0u8; 1024];
        // 读取扇区 2 和 3（每个扇区 512 bytes）
        bdev.direct_read_block(2, &mut buf[..512]);
        bdev.direct_read_block(3, &mut buf[512..]);

        // 解析关键字段
        // 注意: packed struct 读取需要小心对齐，直接用字节偏移读取更安全
        let inodes_count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let blocks_count_lo = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let free_blocks_count_lo = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let free_inodes_count = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let first_data_block = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let log_block_size = u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]);
        let blocks_per_group = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
        let clusters_per_group = u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]);
        let inodes_per_group = u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]);
        let magic = u16::from_le_bytes([buf[56], buf[57]]);
        let inode_size = u16::from_le_bytes([buf[88], buf[89]]);
        let desc_size_raw = u16::from_le_bytes([buf[254], buf[255]]);
        let feature_compat = u32::from_le_bytes(buf[0x5C..0x60].try_into().unwrap());
        let feature_incompat = u32::from_le_bytes(buf[0x60..0x64].try_into().unwrap());
        let feature_ro_compat = u32::from_le_bytes(buf[0x64..0x68].try_into().unwrap());
        let uuid = buf[0x68..0x78].try_into().unwrap();
        let checksum_seed = u32::from_le_bytes(buf[0x270..0x274].try_into().unwrap());

        // blocks_count 64-bit: 低 32 在偏移 4，高 32 在偏移 0x150
        let blocks_count_hi = u32::from_le_bytes([buf[0x150], buf[0x151], buf[0x152], buf[0x153]]);
        let free_blocks_hi = u32::from_le_bytes([buf[0x158], buf[0x159], buf[0x15a], buf[0x15b]]);

        assert_eq!(magic, EXT4_MAGIC, "ext4 magic mismatch: {:#x}", magic);

        let block_size = 1024usize << log_block_size;
        let inode_size = if inode_size == 0 { 128 } else { inode_size };
        let desc_size = if desc_size_raw == 0 {
            32
        } else {
            desc_size_raw
        };

        log::info!(
            "[Ext4Native] superblock: inodes={}, blocks={}, free_blocks={}, free_inodes={}, \
             block_size={}, blocks_per_group={}, clusters_per_group={}, inodes_per_group={}, inode_size={}, desc_size={}",
            inodes_count,
            (blocks_count_lo as u64) | ((blocks_count_hi as u64) << 32),
            (free_blocks_count_lo as u64) | ((free_blocks_hi as u64) << 32),
            free_inodes_count,
            block_size,
            blocks_per_group,
            clusters_per_group,
            inodes_per_group,
            inode_size,
            desc_size
        );

        Self {
            inodes_count,
            blocks_count: (blocks_count_lo as u64) | ((blocks_count_hi as u64) << 32),
            free_blocks_count: (free_blocks_count_lo as u64) | ((free_blocks_hi as u64) << 32),
            free_inodes_count,
            first_data_block,
            log_block_size,
            blocks_per_group,
            clusters_per_group,
            inodes_per_group,
            inode_size,
            desc_size,
            feature_compat,
            feature_incompat,
            feature_ro_compat,
            uuid,
            checksum_seed,
        }
    }

    /// 块大小（bytes）
    #[inline(always)]
    pub fn block_size(&self) -> usize {
        1024usize << self.log_block_size
    }

    /// 每 group 的块数
    #[inline(always)]
    pub fn blocks_per_group(&self) -> usize {
        self.blocks_per_group as usize
    }

    /// Number of allocation clusters represented by a block bitmap.  This is
    /// equal to blocks_per_group on normal ext4 filesystems and differs for
    /// bigalloc; Linux checksums exactly this many bitmap bits.
    #[inline(always)]
    pub fn clusters_per_group(&self) -> usize {
        self.clusters_per_group as usize
    }

    /// 每 group 的 inode 数
    #[inline(always)]
    pub fn inodes_per_group(&self) -> usize {
        self.inodes_per_group as usize
    }

    /// inode 结构大小（bytes）
    #[inline(always)]
    pub fn inode_size(&self) -> usize {
        self.inode_size as usize
    }

    /// group descriptor 大小（bytes）
    #[inline(always)]
    pub fn desc_size(&self) -> usize {
        self.desc_size as usize
    }

    #[inline(always)]
    pub fn supports_xattr(&self) -> bool {
        self.feature_compat & 0x0008 != 0
    }

    #[inline(always)]
    pub fn has_metadata_checksum(&self) -> bool {
        self.feature_ro_compat & 0x0400 != 0
    }

    pub fn metadata_checksum_seed(&self) -> u32 {
        if self.feature_incompat & 0x2000 != 0 {
            self.checksum_seed
        } else {
            crc32c(!0, &self.uuid)
        }
    }

    /// 总 group 数
    pub fn group_count(&self) -> usize {
        let total_blocks = self.blocks_count as usize;
        let bpg = self.blocks_per_group();
        (total_blocks + bpg - 1) / bpg
    }

    /// group descriptor table 的起始字节偏移
    /// GDT 在 superblock 所在块之后
    pub fn gdt_offset_bytes(&self) -> usize {
        let block_size = self.block_size();
        if block_size == 1024 {
            // 块大小 1024: superblock 在块 1，GDT 在块 2
            2 * block_size
        } else {
            // 块大小 >= 4096: superblock 在块 0，GDT 在块 1
            block_size
        }
    }

    /// 指定 group 的 inode 号范围: (起始 inode 号, 结束 inode 号)
    pub fn group_inode_range(&self, group: usize) -> (u32, u32) {
        let start = (group * self.inodes_per_group()) as u32 + 1; // inode 号从 1 开始
        let end = start + self.inodes_per_group() as u32;
        (start, end)
    }

    /// inode 号所在的 group
    pub fn inode_group(&self, inode_num: u32) -> usize {
        ((inode_num - 1) as usize) / self.inodes_per_group()
    }

    /// inode 在 group 内的索引
    pub fn inode_index_in_group(&self, inode_num: u32) -> usize {
        ((inode_num - 1) as usize) % self.inodes_per_group()
    }

    /// Block group that owns a physical filesystem block.
    pub fn block_group(&self, block: u64) -> Option<usize> {
        let first = self.first_data_block as u64;
        if block < first || block >= self.blocks_count || self.blocks_per_group == 0 {
            return None;
        }
        Some(((block - first) / self.blocks_per_group as u64) as usize)
    }
}

const fn crc32c_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut index = 0usize;
    while index < tables[0].len() {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0x82F6_3B78 & (0u32.wrapping_sub(crc & 1)));
            bit += 1;
        }
        tables[0][index] = crc;
        index += 1;
    }
    let mut slice = 1usize;
    while slice < tables.len() {
        index = 0;
        while index < tables[slice].len() {
            let crc = tables[slice - 1][index];
            tables[slice][index] = (crc >> 8) ^ tables[0][(crc & 0xff) as usize];
            index += 1;
        }
        slice += 1;
    }
    tables
}

const CRC32C_TABLES: [[u32; 256]; 8] = crc32c_tables();

/// ext4 uses the reflected Castagnoli CRC with the running seed left in its
/// kernel-internal (non-final-xor) representation.  Bitmap checksums cover up
/// to one filesystem block on every allocation/free, so use the equivalent
/// slicing-by-8 table rather than eight polynomial steps per byte.  The
/// reflected little-endian recurrence is bit-for-bit identical for arbitrary
/// running seeds; the byte tail retains the canonical recurrence.
pub fn crc32c(mut crc: u32, mut bytes: &[u8]) -> u32 {
    while bytes.len() >= 8 {
        let first = crc ^ u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let second = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        crc = CRC32C_TABLES[7][(first & 0xff) as usize]
            ^ CRC32C_TABLES[6][((first >> 8) & 0xff) as usize]
            ^ CRC32C_TABLES[5][((first >> 16) & 0xff) as usize]
            ^ CRC32C_TABLES[4][(first >> 24) as usize]
            ^ CRC32C_TABLES[3][(second & 0xff) as usize]
            ^ CRC32C_TABLES[2][((second >> 8) & 0xff) as usize]
            ^ CRC32C_TABLES[1][((second >> 16) & 0xff) as usize]
            ^ CRC32C_TABLES[0][(second >> 24) as usize];
        bytes = &bytes[8..];
    }
    for &byte in bytes {
        let index = ((crc as u8) ^ byte) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLES[0][index];
    }
    crc
}

const SUPERBLOCK_BYTES: usize = 1024;
const SB_FREE_BLOCKS_LO: usize = 0x0C;
const SB_FREE_INODES: usize = 0x10;
const SB_FREE_BLOCKS_HI: usize = 0x158;
const SB_CHECKSUM: usize = 0x3FC;

#[inline]
fn checked_adjust_u64(value: u64, delta: i64) -> u64 {
    if delta < 0 {
        value
            .checked_sub(delta.unsigned_abs())
            .expect("ext4 free-count underflow")
    } else {
        value
            .checked_add(delta as u64)
            .expect("ext4 free-count overflow")
    }
}

/// Update one superblock allocation counter in the same resident cache that
/// owns bitmap/GDT mutations.  `modify_block` serializes independent groups'
/// deltas, so no read-modify-write update can be lost.
fn adjust_superblock_counter(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    cache: &BlockCache,
    free_blocks_delta: i64,
    free_inodes_delta: i64,
) {
    let block_size = sb.block_size();
    assert!(block_size >= SUPERBLOCK_BYTES);
    let block = (1024 / block_size) as u64;
    let offset = 1024 % block_size;
    cache.modify_block(bdev, block, |buf| {
        let raw = &mut buf[offset..offset + SUPERBLOCK_BYTES];
        if free_blocks_delta != 0 {
            let lo = u32::from_le_bytes(
                raw[SB_FREE_BLOCKS_LO..SB_FREE_BLOCKS_LO + 4]
                    .try_into()
                    .unwrap(),
            );
            let hi = u32::from_le_bytes(
                raw[SB_FREE_BLOCKS_HI..SB_FREE_BLOCKS_HI + 4]
                    .try_into()
                    .unwrap(),
            );
            let value = checked_adjust_u64((lo as u64) | ((hi as u64) << 32), free_blocks_delta);
            raw[SB_FREE_BLOCKS_LO..SB_FREE_BLOCKS_LO + 4]
                .copy_from_slice(&(value as u32).to_le_bytes());
            raw[SB_FREE_BLOCKS_HI..SB_FREE_BLOCKS_HI + 4]
                .copy_from_slice(&((value >> 32) as u32).to_le_bytes());
        }
        if free_inodes_delta != 0 {
            let value =
                u32::from_le_bytes(raw[SB_FREE_INODES..SB_FREE_INODES + 4].try_into().unwrap());
            let value = checked_adjust_u64(value as u64, free_inodes_delta);
            let value = u32::try_from(value).expect("ext4 free inode count overflow");
            raw[SB_FREE_INODES..SB_FREE_INODES + 4].copy_from_slice(&value.to_le_bytes());
        }
        if sb.has_metadata_checksum() {
            let checksum = crc32c(!0, &raw[..SB_CHECKSUM]);
            raw[SB_CHECKSUM..SB_CHECKSUM + 4].copy_from_slice(&checksum.to_le_bytes());
        }
    });
}

pub(crate) fn adjust_free_blocks_count(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    cache: &BlockCache,
    delta: i64,
) {
    adjust_superblock_counter(bdev, sb, cache, delta, 0);
}

pub(crate) fn adjust_free_inodes_count(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    cache: &BlockCache,
    delta: i64,
) {
    adjust_superblock_counter(bdev, sb, cache, 0, delta);
}
