use alloc::{string::String, sync::Arc};

use crate::{
    fs::{
        vfs::{inode::InodeMode, Inode, InodeInner},
        Kstat, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    syscall::SysError,
    task::current_task,
};

/// statx 中本实现能够如实填充的字段集合，其余位一律不在掩码内置位。
const EXE_STATX_SUPPORTED: XstatMask = XstatMask::from_bits_truncate(
    XstatMask::STATX_BLOCKS.bits
        | XstatMask::STATX_ATIME.bits
        | XstatMask::STATX_CTIME.bits
        | XstatMask::STATX_MTIME.bits
        | XstatMask::STATX_NLINK.bits
        | XstatMask::STATX_MODE.bits
        | XstatMask::STATX_SIZE.bits
        | XstatMask::STATX_INO.bits,
);

/// /proc/self/exe 暴露的符号链接 inode，指向调用方的可执行文件。
pub struct ExeInode {
    inner: InodeInner,
}

impl ExeInode {
    pub fn new(super_block: Arc<dyn SuperBlock>) -> Arc<Self> {
        // 链接型 inode，载荷由 readlink 动态产出，故初始 size 记为 0。
        // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/fs/procfs/selfdir/exe.rs
        let inner = InodeInner::new(Some(super_block), InodeMode::LINK, 0);
        Arc::new(Self { inner })
    }
}

impl Inode for ExeInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let meta = self.inode_inner();
        let atime = meta.atime();
        let mtime = meta.mtime();
        let ctime = meta.ctime();
        Kstat {
            st_dev: 0,
            st_ino: meta.ino as u64,
            st_mode: meta.mode().bits() as _,
            st_nlink: meta.nlink() as u32,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            _pad0: 0,
            st_size: meta.size() as _,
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

    fn getxattr(&self, requested: crate::fs::XstatMask) -> crate::fs::Xstat {
        // 把调用方请求的掩码裁剪到本实现支持的子集
        let effective = requested & EXE_STATX_SUPPORTED;
        let meta = self.inode_inner();
        let atime = meta.atime();
        let mtime = meta.mtime();
        let ctime = meta.ctime();
        Xstat {
            stx_mask: effective.bits,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_nlink: meta.nlink() as u32,
            stx_uid: 0,
            stx_gid: 0,
            stx_mode: meta.mode().bits() as _,
            stx_ino: meta.ino as u64,
            stx_size: meta.size() as _,
            stx_blocks: 0,
            stx_attributes_mask: 0,
            stx_atime: StatxTimestamp {
                tv_sec: atime.tv_sec as _,
                tv_nsec: atime.tv_nsec as _,
                _reserved: 0,
            },
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
            },
            stx_ctime: StatxTimestamp {
                tv_sec: ctime.tv_sec as _,
                tv_nsec: ctime.tv_nsec as _,
                _reserved: 0,
            },
            stx_mtime: StatxTimestamp {
                tv_sec: mtime.tv_sec as _,
                tv_nsec: mtime.tv_nsec as _,
                _reserved: 0,
                // ★[借鉴·Chronix] 下 17 行沿用自 Chronix:os/src/fs/procfs/selfdir/exe.rs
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

    fn readlink(&self) -> Result<String, SysError> {
        // 解析过程：取当前任务 -> 其 ELF 镜像（无则 ENFILE）
        //          -> 对应 dentry（无则 ENOENT）-> 路径字符串。
        let task = current_task().unwrap();
        let elf = task.elf.lock().clone().ok_or(SysError::ENFILE)?;
        let dentry = elf.dentry().ok_or(SysError::ENOENT)?;
        Ok(dentry.path())
    }
}
