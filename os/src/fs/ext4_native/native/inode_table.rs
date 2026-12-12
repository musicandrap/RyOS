//! ext4 Inode 磁盘结构读写
//!
//! ★ 重写文件系统 Phase F1: inode table 读取/写入

use super::group_desc::Ext4GroupDescriptor;
use super::superblock::Ext4SuperBlock;

/// Exact cache block containing an inode-table record.  inode_size divides the
/// supported ext4 block sizes, so records never cross a block boundary.
pub fn inode_table_block(sb: &Ext4SuperBlock, gd: &Ext4GroupDescriptor, inode_num: u32) -> u64 {
    let index_in_group = sb.inode_index_in_group(inode_num);
    let inode_byte_offset =
        gd.inode_table_block() as usize * sb.block_size() + index_in_group * sb.inode_size();
    (inode_byte_offset / sb.block_size()) as u64
}

/// ext4 inode 磁盘结构（关键字段）
#[derive(Clone)]
pub struct Ext4InodeDisk {
    /// Runtime owner identity used by checksummed external metadata blocks.
    /// This is not a field in the on-disk inode record.
    pub inode_number: u32,
    pub i_mode: u16,
    pub i_uid_lo: u16,
    pub i_size_lo: u32,
    pub i_atime: u32,
    pub i_ctime: u32,
    pub i_mtime: u32,
    pub i_dtime: u32,
    pub i_gid_lo: u16,
    pub i_links_count: u16,
    pub i_blocks_lo: u32,
    pub i_flags: u32,
    pub i_generation: u32,
    pub i_block: [u32; 15], // extent tree 根 / legacy 块指针
    pub i_file_acl_lo: u32,
    pub i_size_hi: u32, // 偏移 0x6c
    pub i_file_acl_hi: u16,
    pub i_uid_hi: u16,
    pub i_gid_hi: u16,
    pub clear_inline_xattrs: bool,
    pub xattr_checksum_dirty: bool,
}

/// EXT4 extent 标志
const EXT4_EXTENTS_FL: u32 = 0x80000;

impl Ext4InodeDisk {
    /// 读取指定 inode 号的磁盘结构
    /// ★ groups 切片可能只含 inode 所在的那个 group（from_ref 单元素），也可能含全部。
    ///   按 group 索引取 groups[group]，若越界说明调用方传了错误的切片——不应 panic，
    ///   而是从磁盘直接读该 group 的 descriptor（兜底）。
    /// 从一段【含本 inode 起始字节】的缓冲解析字段（d[0..] 即 inode 首字节,长度 >= inode_size）。
    fn from_bytes(d: &[u8], inode_size: usize, inode_number: u32) -> Self {
        let i_mode = u16::from_le_bytes([d[0], d[1]]);
        let i_uid_lo = u16::from_le_bytes([d[2], d[3]]);
        let i_size_lo = u32::from_le_bytes([d[4], d[5], d[6], d[7]]);
        let i_atime = u32::from_le_bytes([d[8], d[9], d[10], d[11]]);
        let i_ctime = u32::from_le_bytes([d[12], d[13], d[14], d[15]]);
        let i_mtime = u32::from_le_bytes([d[16], d[17], d[18], d[19]]);
        let i_dtime = u32::from_le_bytes([d[20], d[21], d[22], d[23]]);
        let i_gid_lo = u16::from_le_bytes([d[24], d[25]]);
        let i_links_count = u16::from_le_bytes([d[26], d[27]]);
        let i_blocks_lo = u32::from_le_bytes([d[28], d[29], d[30], d[31]]);
        let i_flags = u32::from_le_bytes([d[32], d[33], d[34], d[35]]);
        let i_generation = if inode_size >= 104 {
            u32::from_le_bytes([d[0x64], d[0x65], d[0x66], d[0x67]])
        } else {
            0
        };
        let mut i_block = [0u32; 15];
        for i in 0..15 {
            let off = 40 + i * 4;
            i_block[i] = u32::from_le_bytes([d[off], d[off + 1], d[off + 2], d[off + 3]]);
        }
        // 256B inode 内,这些高位字段恒在范围内（inode 不跨 4096 块,缓冲足够长）。
        let i_file_acl_lo = if inode_size >= 108 {
            u32::from_le_bytes([d[0x68], d[0x69], d[0x6A], d[0x6B]])
        } else {
            0
        };
        let i_size_hi = if inode_size >= 112 {
            u32::from_le_bytes([d[0x6C], d[0x6D], d[0x6E], d[0x6F]])
        } else {
            0
        };
        let i_file_acl_hi = if inode_size >= 120 {
            u16::from_le_bytes([d[0x76], d[0x77]])
        } else {
            0
        };
        let i_uid_hi = if inode_size >= 122 {
            u16::from_le_bytes([d[0x78], d[0x79]])
        } else {
            0
        };
        let i_gid_hi = if inode_size >= 124 {
            u16::from_le_bytes([d[0x7A], d[0x7B]])
        } else {
            0
        };
        Self {
            inode_number,
            i_mode,
            i_uid_lo,
            i_size_lo,
            i_atime,
            i_ctime,
            i_mtime,
            i_dtime,
            i_gid_lo,
            i_links_count,
            i_blocks_lo,
            i_flags,
            i_generation,
            i_block,
            i_file_acl_lo,
            i_size_hi,
            i_file_acl_hi,
            i_uid_hi,
            i_gid_hi,
            clear_inline_xattrs: false,
            xattr_checksum_dirty: false,
        }
    }

    /// 读取指定 inode 号的磁盘结构。★ [写回] 运行期经 block_cache 读穿（命中纯内存,锁内零块 IO）。
    pub fn read(
        bdev: &dyn crate::devices::BlockDevice,
        sb: &Ext4SuperBlock,
        groups: &[Ext4GroupDescriptor],
        inode_num: u32,
        cache: &super::block_cache::BlockCache,
    ) -> Self {
        assert!(inode_num >= 1, "inode number must be >= 1");
        let group = sb.inode_group(inode_num);
        let gd = if groups.len() == 1 {
            // Native callers normally pass `from_ref(snapshot_group_of_inode)`:
            // that sole descriptor already belongs to `inode_num`, regardless
            // of its global group number.  Indexing this one-element slice by
            // the global number made every inode outside group 0 re-read the
            // descriptor block through the fallback path.
            &groups[0]
        } else if group < groups.len() {
            &groups[group]
        } else {
            log::trace!(
                "[inode_table] group {} not in slice (len={}), reading from cache",
                group,
                groups.len()
            );
            return read_direct_from_disk(bdev, sb, group, inode_num, cache);
        };
        let index_in_group = sb.inode_index_in_group(inode_num);
        let inode_size = sb.inode_size();
        let block_size = sb.block_size();
        let inode_byte_offset =
            gd.inode_table_block() as usize * block_size + index_in_group * inode_size;
        // inode_size(=256) 整除 block_size(=4096) → inode 永不跨 4096 块,单块读即可。
        let block_num = (inode_byte_offset / block_size) as u64;
        let in_block_off = inode_byte_offset % block_size;
        let block = cache.read_block_shared(bdev, block_num);
        Self::from_bytes(&block[in_block_off..], inode_size, inode_num)
    }

    /// ★ 调试: 打印 inode 关键字段
    pub fn debug_log(&self, inode_num: u32) {
        log::info!(
            "[inode] num={} mode={:#o} size={} nlink={} flags={:#x} has_extents={} i_block[0..3]={:#x},{:#x},{:#x}",
            inode_num,
            self.i_mode,
            self.size(),
            self.i_links_count,
            self.i_flags,
            self.has_extents(),
            self.i_block[0],
            self.i_block[1],
            self.i_block[2]
        );
    }

    /// 文件大小（64-bit）
    #[inline(always)]
    pub fn size(&self) -> u64 {
        (self.i_size_lo as u64) | ((self.i_size_hi as u64) << 32)
    }

    /// 硬链接数
    #[inline(always)]
    pub fn nlink(&self) -> u16 {
        self.i_links_count
    }

    /// 是否使用 extent tree
    #[inline(always)]
    pub fn has_extents(&self) -> bool {
        (self.i_flags & EXT4_EXTENTS_FL) != 0
    }

    /// uid
    #[inline(always)]
    pub fn uid(&self) -> u32 {
        (self.i_uid_lo as u32) | ((self.i_uid_hi as u32) << 16)
    }

    /// gid
    #[inline(always)]
    pub fn gid(&self) -> u32 {
        (self.i_gid_lo as u32) | ((self.i_gid_hi as u32) << 16)
    }

    #[inline(always)]
    pub fn xattr_block(&self) -> u64 {
        (self.i_file_acl_lo as u64) | ((self.i_file_acl_hi as u64) << 32)
    }

    #[inline(always)]
    pub fn set_xattr_block(&mut self, block: u64) {
        self.i_file_acl_lo = block as u32;
        self.i_file_acl_hi = (block >> 32) as u16;
        self.xattr_checksum_dirty = true;
    }

    pub fn clear_inline_xattrs(&mut self) {
        self.clear_inline_xattrs = true;
        self.xattr_checksum_dirty = true;
    }

    /// 文件类型（mode 的高 4 bits）
    #[inline(always)]
    pub fn file_type_bits(&self) -> u16 {
        self.i_mode & 0xF000
    }

    /// 权限位（mode 的低 12 bits）
    #[inline(always)]
    pub fn perm_bits(&self) -> u16 {
        self.i_mode & 0x0FFF
    }
}

/// ★ 4.4 兜底：当 groups 切片不含目标 group（from_ref 单元素场景）时，
/// 从磁盘直接读该 group 的 descriptor，再读 inode。
fn read_direct_from_disk(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    group: usize,
    inode_num: u32,
    cache: &super::block_cache::BlockCache,
) -> Ext4InodeDisk {
    // 运行期兜底：经 cache 读 descriptor + inode（IO_WFI 已就绪,读穿命中纯内存）。
    let gd = super::group_desc::Ext4GroupDescriptor::read(bdev, sb, group, cache);
    let index_in_group = sb.inode_index_in_group(inode_num);
    let inode_size = sb.inode_size();
    let block_size = sb.block_size();
    let inode_byte_offset =
        gd.inode_table_block() as usize * block_size + index_in_group * inode_size;
    let block_num = (inode_byte_offset / block_size) as u64;
    let in_block_off = inode_byte_offset % block_size;
    let block = cache.read_block_shared(bdev, block_num);
    Ext4InodeDisk::from_bytes(&block[in_block_off..], inode_size, inode_num)
}

/// ★ Phase F3: 将 inode 写回磁盘
/// ★ 4.4 修复：groups 切片越界时从磁盘直接读 group descriptor（而非静默 return 丢失写）
pub fn write_inode(
    bdev: &dyn crate::devices::BlockDevice,
    sb: &Ext4SuperBlock,
    groups: &[Ext4GroupDescriptor],
    inode_num: u32,
    inode: &Ext4InodeDisk,
    cache: &super::block_cache::BlockCache,
) {
    assert!(inode_num >= 1);
    let group = sb.inode_group(inode_num);
    let gd_owned;
    let gd: &Ext4GroupDescriptor = if groups.len() == 1 {
        &groups[0]
    } else if group < groups.len() {
        &groups[group]
    } else {
        gd_owned = super::group_desc::Ext4GroupDescriptor::read(bdev, sb, group, cache);
        &gd_owned
    };
    let index_in_group = sb.inode_index_in_group(inode_num);
    let inode_size = sb.inode_size();
    let block_size = sb.block_size();
    let inode_byte_offset =
        gd.inode_table_block() as usize * block_size + index_in_group * inode_size;
    // inode_size(=256) 整除 block_size(=4096) → inode 永不跨块；单块 RMW（modify_block 原子+写回,锁内零块 IO）。
    let block_num = (inode_byte_offset / block_size) as u64;
    let in_block_off = inode_byte_offset % block_size;
    let can_write_size_hi = inode_size >= 128;
    cache.modify_block(bdev, block_num, |buf: &mut [u8]| {
        let d = &mut buf[in_block_off..in_block_off + inode_size];
        d[0..2].copy_from_slice(&inode.i_mode.to_le_bytes());
        d[2..4].copy_from_slice(&inode.i_uid_lo.to_le_bytes());
        d[4..8].copy_from_slice(&inode.i_size_lo.to_le_bytes());
        d[8..12].copy_from_slice(&inode.i_atime.to_le_bytes());
        d[12..16].copy_from_slice(&inode.i_ctime.to_le_bytes());
        d[16..20].copy_from_slice(&inode.i_mtime.to_le_bytes());
        // ★ 补写 i_dtime(偏移20)：原 direct 路径从不写它(靠保留旧扇区侥幸),改 modify_block 后须显式写,
        //   使 unlink(nlink=0) 设置的删除时间真正生效——修复既有读写不一致隐患。
        d[20..24].copy_from_slice(&inode.i_dtime.to_le_bytes());
        d[24..26].copy_from_slice(&inode.i_gid_lo.to_le_bytes());
        d[26..28].copy_from_slice(&inode.i_links_count.to_le_bytes());
        d[28..32].copy_from_slice(&inode.i_blocks_lo.to_le_bytes());
        d[32..36].copy_from_slice(&inode.i_flags.to_le_bytes());
        for i in 0..15 {
            let off = 40 + i * 4;
            d[off..off + 4].copy_from_slice(&inode.i_block[i].to_le_bytes());
        }
        if inode_size >= 104 {
            d[0x64..0x68].copy_from_slice(&inode.i_generation.to_le_bytes());
        }
        if inode_size >= 108 {
            d[0x68..0x6C].copy_from_slice(&inode.i_file_acl_lo.to_le_bytes());
        }
        if can_write_size_hi {
            d[0x6C..0x70].copy_from_slice(&inode.i_size_hi.to_le_bytes());
        }
        if inode_size >= 120 {
            d[0x76..0x78].copy_from_slice(&inode.i_file_acl_hi.to_le_bytes());
        }
        if inode_size >= 122 {
            d[0x78..0x7A].copy_from_slice(&inode.i_uid_hi.to_le_bytes());
        }
        if inode_size >= 124 {
            d[0x7A..0x7C].copy_from_slice(&inode.i_gid_hi.to_le_bytes());
        }
        if inode.clear_inline_xattrs && inode_size >= 132 {
            let extra = u16::from_le_bytes([d[0x80], d[0x81]]) as usize;
            if let Some(region) = d.get_mut(128usize.saturating_add(extra)..) {
                region.fill(0);
            }
        }
        if sb.has_metadata_checksum() && inode_size >= 126 {
            // ext4's inode checksum covers the inode number and generation in
            // addition to the complete on-disk inode with checksum fields
            // cleared.  Every inode mutation (not only xattr changes) must
            // refresh it before the inode-table block is exposed to writeback.
            d[0x7C..0x7E].fill(0);
            let has_hi = inode_size >= 132 && u16::from_le_bytes([d[0x80], d[0x81]]) >= 4;
            if has_hi {
                d[0x82..0x84].fill(0);
            }
            let mut checksum =
                super::superblock::crc32c(sb.metadata_checksum_seed(), &inode_num.to_le_bytes());
            checksum = super::superblock::crc32c(checksum, &d[0x64..0x68]);
            checksum = super::superblock::crc32c(checksum, d);
            d[0x7C..0x7E].copy_from_slice(&(checksum as u16).to_le_bytes());
            if has_hi {
                d[0x82..0x84].copy_from_slice(&((checksum >> 16) as u16).to_le_bytes());
            }
        }
    });
}

impl Ext4InodeDisk {
    pub fn empty(_inode_size: usize) -> Self {
        Self {
            inode_number: 0,
            i_mode: 0,
            i_uid_lo: 0,
            i_size_lo: 0,
            i_atime: 0,
            i_ctime: 0,
            i_mtime: 0,
            i_dtime: 0,
            i_gid_lo: 0,
            i_links_count: 0,
            i_blocks_lo: 0,
            i_flags: 0,
            i_generation: 0,
            i_block: [0; 15],
            i_file_acl_lo: 0,
            i_size_hi: 0,
            i_file_acl_hi: 0,
            i_uid_hi: 0,
            i_gid_hi: 0,
            clear_inline_xattrs: false,
            xattr_checksum_dirty: false,
        }
    }
}
