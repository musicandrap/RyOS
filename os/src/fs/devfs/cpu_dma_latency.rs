//! `/dev/cpu_dma_latency`：用于 PM QoS 延迟约束的字符设备
//! 这里只给出最小桩实现——读出全零、写入照单全收。

use alloc::boxed::Box;
use alloc::sync::Arc;
use async_trait::async_trait;

use crate::{
    config::BLOCK_SIZE,
    fs::{
        vfs::{inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode, InodeInner},
        Kstat, OpenFlags, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::SysError,
};

pub struct CpuDmaLatencyInode {
    inner: InodeInner,
}

impl CpuDmaLatencyInode {
    pub fn new(super_block: Arc<dyn SuperBlock>) -> Arc<Self> {
        Arc::new(Self {
            inner: InodeInner::new(Some(super_block), InodeMode::CHAR, BLOCK_SIZE),
        })
    }
}

impl Inode for CpuDmaLatencyInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn read_at(&self, _offset: usize, dst: &mut [u8]) -> Result<usize, i32> {
        let n = dst.len();
        dst.fill(0);
        Ok(n)
    }

    fn write_at(&self, _offset: usize, src: &[u8]) -> Result<usize, i32> {
        Ok(src.len())
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let nd = self.inode_inner();
        let atime = nd.atime();
        let mtime = nd.mtime();
        let ctime = nd.ctime();
        Kstat {
            st_dev: 0,
            st_rdev: 0,
            st_ino: nd.ino as u64,
            st_mode: nd.mode().bits() as _,
            st_nlink: nd.nlink() as u32,
            st_size: nd.size() as _,
            st_uid: 0,
            st_gid: 0,
            _pad0: 0,
            _pad1: 0,
            st_blksize: 0,
            st_blocks: 0,
            st_atime_sec: atime.tv_sec as _,
            st_atime_nsec: atime.tv_nsec as _,
            st_mtime_sec: mtime.tv_sec as _,
            st_mtime_nsec: mtime.tv_nsec as _,
            st_ctime_sec: ctime.tv_sec as _,
            st_ctime_nsec: ctime.tv_nsec as _,
        }
    }

    fn getxattr(&self, want: crate::fs::XstatMask) -> crate::fs::Xstat {
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/cpu_dma_latency.rs
        const SUPPORTED_MASK: XstatMask = XstatMask::from_bits_truncate({
            XstatMask::STATX_BLOCKS.bits
                | XstatMask::STATX_ATIME.bits
                | XstatMask::STATX_CTIME.bits
                | XstatMask::STATX_MTIME.bits
                | XstatMask::STATX_NLINK.bits
                | XstatMask::STATX_MODE.bits
                | XstatMask::STATX_SIZE.bits
                | XstatMask::STATX_INO.bits
        });
        let nd = self.inode_inner();
        let atime = nd.atime();
        let mtime = nd.mtime();
        let ctime = nd.ctime();
        Xstat {
            stx_mask: (want & SUPPORTED_MASK).bits,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_attributes_mask: 0,
            stx_nlink: nd.nlink() as u32,
            stx_uid: 0,
            stx_gid: 0,
            stx_mode: nd.mode().bits() as _,
            stx_ino: nd.ino as u64,
            stx_size: nd.size() as _,
            stx_blocks: 0,
            stx_atime: StatxTimestamp {
                tv_sec: atime.tv_sec as _,
                tv_nsec: atime.tv_nsec as _,
                _reserved: 0,
            },
            stx_mtime: StatxTimestamp {
                tv_sec: mtime.tv_sec as _,
                tv_nsec: mtime.tv_nsec as _,
                _reserved: 0,
            },
            stx_ctime: StatxTimestamp {
                tv_sec: ctime.tv_sec as _,
                tv_nsec: ctime.tv_nsec as _,
                _reserved: 0,
            },
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
                // ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/fs/devfs/cpu_dma_latency.rs
            },
            stx_rdev_major: 0,
            stx_rdev_minor: 0,
            stx_dev_major: 0,
            stx_dev_minor: 0,
            stx_mnt_id: 0,
            stx_dio_mem_align: 0,
            std_dio_offset_align: 0,
            stx_subvol: 0,
            stx_atomic_write_unit_min: 0,
            stx_atomic_write_unit_max: 0,
            stx_atomic_write_segments_max: 0,
            stx_dio_read_offset_align: 0,
            stx_spare3: [0; 9],
        }
    }
}
