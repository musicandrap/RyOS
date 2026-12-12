//! `/dev/zero`：读取永远得到 0、写入永远被吞掉的字符设备

use core::cmp;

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

pub struct ZeroInodeObj {
    inner: InodeInner,
}

impl ZeroInodeObj {
    pub fn new(super_block: Arc<dyn SuperBlock>) -> Arc<Self> {
        // 字符设备，名义容量按一个块大小登记
        let inner = InodeInner::new(Some(super_block), InodeMode::CHAR, BLOCK_SIZE);
        Arc::new(Self { inner })
    }
}

impl Inode for ZeroInodeObj {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn read_at(&self, _offset: usize, dst: &mut [u8]) -> Result<usize, i32> {
        // /dev/zero 的读语义：把整段目标缓冲清成 0，并报告写满了它
        let span = dst.len();
        dst.fill(0);
        Ok(span)
    }

    fn write_at(&self, _offset: usize, src: &[u8]) -> Result<usize, i32> {
        // 写入直接丢弃，但仍声称全部被接收
        Ok(src.len())
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let meta = self.inode_inner();
        // 先把三组时间戳取到本地，避免在结构体里反复调用
        let (a, m, c) = (meta.atime(), meta.mtime(), meta.ctime());
        Kstat {
            st_ino: meta.ino as u64,
            st_mode: meta.mode().bits() as _,
            st_nlink: meta.nlink() as u32,
            st_size: meta.size() as _,
            st_dev: 0,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            _pad0: 0,
            _pad1: 0,
            st_blksize: 0,
            st_blocks: 0,
            st_atime_sec: a.tv_sec as _,
            st_atime_nsec: a.tv_nsec as _,
            st_mtime_sec: m.tv_sec as _,
            st_mtime_nsec: m.tv_nsec as _,
            st_ctime_sec: c.tv_sec as _,
            st_ctime_nsec: c.tv_nsec as _,
        }
    }

    fn getxattr(&self, want: crate::fs::XstatMask) -> crate::fs::Xstat {
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/zero.rs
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
        // 仅保留我们实际填充的那几位
        let reported = want & SUPPORTED_MASK;
        let meta = self.inode_inner();
        let (a, m, c) = (meta.atime(), meta.mtime(), meta.ctime());
        Xstat {
            stx_mask: reported.bits,
            stx_nlink: meta.nlink() as u32,
            stx_mode: meta.mode().bits() as _,
            stx_ino: meta.ino as u64,
            stx_size: meta.size() as _,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_uid: 0,
            stx_gid: 0,
            stx_blocks: 0,
            stx_attributes_mask: 0,
            stx_atime: StatxTimestamp {
                tv_sec: a.tv_sec as _,
                tv_nsec: a.tv_nsec as _,
                _reserved: 0,
            },
            stx_ctime: StatxTimestamp {
                tv_sec: c.tv_sec as _,
                tv_nsec: c.tv_nsec as _,
                _reserved: 0,
            },
            stx_mtime: StatxTimestamp {
                tv_sec: m.tv_sec as _,
                tv_nsec: m.tv_nsec as _,
                _reserved: 0,
            },
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
                // ★[借鉴·Chronix] 下 20 行沿用自 Chronix:os/src/fs/devfs/zero.rs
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

    fn support_splice(&self) -> Result<(), SysError> {
        Err(SysError::EINVAL)
    }
}
