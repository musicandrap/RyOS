//! `/dev/rtc`：实时时钟字符设备；读出全零、写入丢弃，ioctl 回填一个零值的 RtcTime

use alloc::boxed::Box;
use alloc::sync::Arc;
use async_trait::async_trait;
use hal::instruction::{Instruction, InstructionHal};

use crate::{
    config::BLOCK_SIZE,
    fs::{
        vfs::{inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode, InodeInner},
        Kstat, OpenFlags, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    mm::UserMutPtr,
    sync::mutex::SpinNoIrqLock,
    syscall::{SysError, SysResult},
    task::current_task,
};

pub struct RtcFileObj {
    inner: FileShared,
}

impl RtcFileObj {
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
impl File for RtcFileObj {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        true
    }

    async fn read(&self, dst: &mut [u8]) -> Result<usize, SysError> {
        // 把目标缓冲整段清零，并报告全部读满
        let n = dst.len();
        for byte in dst.iter_mut() {
            *byte = 0;
        }
        Ok(n)
    }

    async fn write(&self, src: &[u8]) -> Result<usize, SysError> {
        // 写入无副作用，确认收下全部字节
        let received = src.len();
        Ok(received)
    }

    fn ioctl(&self, _cmd: usize, rtc_ptr: usize) -> SysResult {
        // 无论何种 RTC 命令，都向用户指针回填一份默认（全零）的 RtcTime
        let task = current_task().unwrap().clone();
        let vm_space = task.get_vm_space();
        let mut vm = vm_space.lock();
        let probe = UserMutPtr::new(rtc_ptr as *mut RtcTime).ensure_write(&mut vm);
        match probe {
            Some(dst) => {
                dst.write(RtcTime::default());
                Ok(0)
            }
            None => Err(SysError::EFAULT),
        }
        // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/fs/devfs/rtc.rs
    }
}

#[derive(Default)]
#[repr(C)]
pub struct RtcTime {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
}

pub struct RtcDentryNode {
    inner: DentryInner,
}

impl RtcDentryNode {
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/rtc.rs
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<Self> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }
}

unsafe impl Send for RtcDentryNode {}
unsafe impl Sync for RtcDentryNode {}

impl Dentry for RtcDentryNode {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }

    fn open(self: Arc<Self>, _flags: OpenFlags) -> Option<Arc<dyn File>> {
        Some(RtcFileObj::new(self.clone()))
    }
}

pub struct RtcInodeObj {
    inner: InodeInner,
}

impl RtcInodeObj {
    pub fn new(super_block: Arc<dyn SuperBlock>) -> Arc<Self> {
        // rtc 以普通文件类型登记，名义容量取一个块
        Arc::new(Self {
            inner: InodeInner::new(Some(super_block), InodeMode::FILE, BLOCK_SIZE),
        })
    }
}

impl Inode for RtcInodeObj {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let nd = self.inode_inner();
        let blocks = (nd.size() / 512) as i64;
        let [at, mt, ct] = [nd.atime(), nd.mtime(), nd.ctime()];
        Kstat {
            st_dev: 0,
            st_rdev: 0,
            st_ino: nd.ino as u64,
            st_mode: nd.mode().bits() as _,
            st_nlink: nd.nlink() as u32,
            st_size: nd.size() as _,
            st_blksize: 512,
            st_blocks: blocks as _,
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
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/rtc.rs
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
        let [at, mt, ct] = [nd.atime(), nd.mtime(), nd.ctime()];
        // 把已取出的 TimeSpec 折叠成 statx 时间戳，避免三处近同字面量重复
        let stamp = |ts: crate::timer::ffi::TimeSpec| StatxTimestamp {
            tv_sec: ts.tv_sec as _,
            tv_nsec: ts.tv_nsec as _,
            _reserved: 0,
        };
        Xstat {
            stx_mask: (want & SUPPORTED_MASK).bits,
            stx_nlink: nd.nlink() as u32,
            stx_mode: nd.mode().bits() as _,
            stx_ino: nd.ino as u64,
            stx_size: nd.size() as _,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_attributes_mask: 0,
            stx_uid: 0,
            stx_gid: 0,
            stx_blocks: 0,
            stx_atime: stamp(at),
            stx_mtime: stamp(mt),
            stx_ctime: stamp(ct),
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
                // ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/fs/devfs/rtc.rs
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
