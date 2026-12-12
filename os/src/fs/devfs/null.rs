//! `/dev/null`：写入全部丢弃、读取立即 EOF 的字符设备（主/次设备号 1:3）

use alloc::boxed::Box;
use alloc::sync::Arc;
use async_trait::async_trait;

use crate::{
    config::BLOCK_SIZE,
    devices::{DevMajor, DeviceId},
    fs::{
        vfs::{inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode, InodeInner},
        Kstat, OpenFlags, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::SysError,
};

pub struct NullFileObj {
    inner: FileShared,
}

impl NullFileObj {
    pub fn new(dentry: Arc<dyn Dentry>) -> Arc<Self> {
        Arc::new(Self {
            inner: FileShared {
                offset: 0.into(),
                dentry,
                flags: SpinNoIrqLock::new(OpenFlags::empty()),
            },
        })
    }
}

#[async_trait]
impl File for NullFileObj {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        true
    }

    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        // 读 /dev/null 永远没有数据，等价于立刻 EOF
        Ok(0)
    }

    async fn write(&self, src: &[u8]) -> Result<usize, SysError> {
        // 字节被吞掉，但要回报“全部写成功”
        Ok(src.len())
    }
}

pub struct NullDentryNode {
    inner: DentryInner,
}

impl NullDentryNode {
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/null.rs
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<Self> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }
}

unsafe impl Send for NullDentryNode {}
unsafe impl Sync for NullDentryNode {}

impl Dentry for NullDentryNode {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }

    fn open(self: Arc<Self>, _flags: OpenFlags) -> Option<Arc<dyn File>> {
        Some(NullFileObj::new(self.clone()))
    }

    fn set_inode(&self, inode: Arc<dyn Inode>) {
        // 仅在尚未绑定 inode 时设置，避免覆盖
        match self.inode() {
            Some(_) => {}
            None => *self.inner.inode.lock() = Some(inode),
        }
    }
}

pub struct NullInodeObj {
    inner: InodeInner,
}

impl NullInodeObj {
    pub fn new(super_block: Arc<dyn SuperBlock>) -> Arc<Self> {
        // 字符设备，属主可读写执行
        let mode = InodeMode::CHAR
            | InodeMode::OWNER_READ
            | InodeMode::OWNER_WRITE
            | InodeMode::OWNER_EXEC;
        Arc::new(Self {
            inner: InodeInner::new(Some(super_block), mode, BLOCK_SIZE),
        })
    }
}

/// 把主设备号、次设备号按内核 dev_t（高 12 位主、低 8 位次）压成一个数值。
const fn pack_dev(major: usize, minor: usize) -> usize {
    ((major & 0xfff) << 8) | (minor & 0xff)
}

/// 把内核内部的 `(秒, 纳秒)` 时间对收敛成 statx 的时间戳布局，统一一处转换收口。
fn statx_ts(tv_sec: usize, tv_nsec: usize) -> StatxTimestamp {
    StatxTimestamp {
        tv_sec: tv_sec as _,
        tv_nsec: tv_nsec as _,
        _reserved: 0,
    }
}

impl Inode for NullInodeObj {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let nd = self.inode_inner();
        let rdev = pack_dev(1, 3) as u64;
        let at = nd.atime();
        let mt = nd.mtime();
        let ct = nd.ctime();
        Kstat {
            st_dev: 1,
            st_rdev: rdev,
            st_ino: nd.ino as u64,
            st_mode: nd.mode().bits() as _,
            st_nlink: nd.nlink() as u32,
            st_size: nd.size() as _,
            st_blksize: BLOCK_SIZE as i32,
            st_blocks: 0,
            st_uid: 0,
            st_gid: 0,
            _pad0: 0,
            _pad1: 0,
            st_atime_sec: at.tv_sec as _,
            st_atime_nsec: at.tv_nsec as _,
            st_mtime_sec: mt.tv_sec as _,
            st_mtime_nsec: mt.tv_nsec as _,
            st_ctime_sec: ct.tv_sec as _,
            st_ctime_nsec: ct.tv_nsec as _,
        }
    }

    fn getxattr(&self, want: crate::fs::XstatMask) -> crate::fs::Xstat {
        // 表驱动：把本设备能回填的 statx 字段位逐项列出后按位或折叠，等价于一条 `|` 链
        let supported_bits: [u32; 8] = [
            XstatMask::STATX_BLOCKS.bits,
            XstatMask::STATX_ATIME.bits,
            XstatMask::STATX_CTIME.bits,
            XstatMask::STATX_MTIME.bits,
            XstatMask::STATX_NLINK.bits,
            XstatMask::STATX_MODE.bits,
            XstatMask::STATX_SIZE.bits,
            XstatMask::STATX_INO.bits,
        ];
        let supported_mask =
            XstatMask::from_bits_truncate(supported_bits.iter().fold(0, |acc, bit| acc | *bit));
        let nd = self.inode_inner();
        let at = nd.atime();
        let mt = nd.mtime();
        let ct = nd.ctime();
        Xstat {
            stx_mask: (want & supported_mask).bits,
            stx_nlink: nd.nlink() as u32,
            stx_mode: nd.mode().bits() as _,
            stx_ino: nd.ino as u64,
            stx_size: nd.size() as _,
            stx_rdev_major: 1,
            stx_rdev_minor: 3,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_attributes_mask: 0,
            stx_uid: 0,
            stx_gid: 0,
            stx_blocks: 0,
            stx_atime: statx_ts(at.tv_sec, at.tv_nsec),
            stx_mtime: statx_ts(mt.tv_sec, mt.tv_nsec),
            stx_ctime: statx_ts(ct.tv_sec, ct.tv_nsec),
            stx_btime: statx_ts(0, 0),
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
