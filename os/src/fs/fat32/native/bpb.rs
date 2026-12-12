//! FAT32 BPB / 引导扇区解析 + 派生几何量。
//!
//! native FAT 的"超级块几何"。只读引导扇区(扇区 0),解析出簇/扇区布局,
//! 之后所有 簇<->扇区 换算、FAT 表定位都基于本结构(挂载后不可变)。

use crate::devices::BlockDevice;

/// FAT32 卷的几何信息（解析自引导扇区 BPB，挂载后只读）。
#[derive(Clone)]
pub struct Bpb {
    /// 每扇区字节数（@0x0B，u16）。块缓存的块大小即取该值（通常 512）。
    pub bytes_per_sector: u32,
    /// 每簇扇区数（@0x0D，u8）。
    pub sectors_per_cluster: u32,
    /// 保留扇区数（@0x0E，u16）= FAT 表起始扇区。
    pub reserved_sector_count: u32,
    /// FAT 表份数（@0x10，u8），通常为 2，写 FAT 需镜像到全部。
    pub num_fats: u32,
    /// 单个 FAT 表占用扇区数（@0x24，u32）。
    pub fat_size_32: u32,
    /// 根目录起始簇（@0x2C，u32），通常为 2。
    pub root_cluster: u32,
    /// FSInfo 扇区号（@0x30，u16），通常为 1。
    pub fs_info_sector: u32,
    /// 卷总扇区数（@0x20，u32）。
    pub total_sectors_32: u32,

    // ── 解析时一次性派生 ──
    /// FAT#0 起始扇区 = reserved_sector_count。
    pub fat_start_sector: u32,
    /// 数据区起始扇区 = reserved + num_fats*fat_size_32（FAT32 根目录在数据区，无独立根目录扇区）。
    pub data_start_sector: u32,
    /// 可用簇总数。
    pub total_clusters: u32,
    /// 簇大小（字节）= bytes_per_sector * sectors_per_cluster。
    pub cluster_size: u32,
}

impl Bpb {
    /// 读引导扇区并解析。校验 0x55AA 结尾签名。
    pub fn read(bdev: &dyn BlockDevice) -> Self {
        let mut sec = [0u8; 512];
        bdev.direct_read_block(0, &mut sec);
        let u16at = |o: usize| u16::from_le_bytes([sec[o], sec[o + 1]]) as u32;
        let u32at = |o: usize| u32::from_le_bytes([sec[o], sec[o + 1], sec[o + 2], sec[o + 3]]);

        if sec[0x1FE] != 0x55 || sec[0x1FF] != 0xAA {
            panic!(
                "[FAT32] bad boot sector signature: {:#x} {:#x}",
                sec[0x1FE], sec[0x1FF]
            );
        }

        let bytes_per_sector = u16at(0x0B);
        let sectors_per_cluster = sec[0x0D] as u32;
        let reserved_sector_count = u16at(0x0E);
        let num_fats = sec[0x10] as u32;
        let fat_size_32 = u32at(0x24);
        let root_cluster = u32at(0x2C);
        let fs_info_sector = u16at(0x30);
        let total_sectors_32 = u32at(0x20);

        assert!(
            bytes_per_sector >= 512,
            "[FAT32] unsupported bytes_per_sector {bytes_per_sector}"
        );
        assert!(sectors_per_cluster >= 1, "[FAT32] bad sectors_per_cluster");

        let fat_start_sector = reserved_sector_count;
        let data_start_sector = reserved_sector_count + num_fats * fat_size_32;
        let total_clusters =
            total_sectors_32.saturating_sub(data_start_sector) / sectors_per_cluster;
        let cluster_size = bytes_per_sector * sectors_per_cluster;

        Self {
            bytes_per_sector,
            sectors_per_cluster,
            reserved_sector_count,
            num_fats,
            fat_size_32,
            root_cluster,
            fs_info_sector,
            total_sectors_32,
            fat_start_sector,
            data_start_sector,
            total_clusters,
            cluster_size,
        }
    }

    /// 数据簇号 n(>=2) → 其第一个扇区号。
    #[inline]
    pub fn cluster_to_sector(&self, n: u32) -> u64 {
        self.data_start_sector as u64 + (n as u64 - 2) * self.sectors_per_cluster as u64
    }

    /// 簇号 cl 的 FAT#0 表项所在 (扇区号, 扇区内字节偏移)。FAT32 每项 4 字节。
    #[inline]
    pub fn fat_entry_sector_off(&self, cl: u32) -> (u64, usize) {
        let byte = cl as u64 * 4;
        (
            self.fat_start_sector as u64 + byte / self.bytes_per_sector as u64,
            (byte % self.bytes_per_sector as u64) as usize,
        )
    }

    /// 合法数据簇号范围（含）：[2, total_clusters+1]。
    #[inline]
    pub fn max_valid_cluster(&self) -> u32 {
        self.total_clusters + 1
    }
}
