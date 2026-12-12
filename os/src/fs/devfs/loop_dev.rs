//! 回环块设备 /dev/loop 的实现

use alloc::boxed::Box;
use alloc::sync::Arc;
use async_trait::async_trait;
use core::sync::atomic::{AtomicUsize, Ordering};
use strum::FromRepr;

use crate::{
    config::BLOCK_SIZE,
    devices::{buffer_cache::BufferCache, BlockDevice},
    drivers::block,
    fs::{
        vfs::{
            dentry::global_find_dentry,
            file::{FilePositionLock, SeekFrom},
            inode::InodeMode,
            Dentry, DentryInner, File, FileShared, Inode, InodeInner,
        },
        Kstat, OpenFlags, StatxTimestamp, Xstat, XstatMask, BLKFLSBUF, BLKGETSIZE, BLKGETSIZE64,
        BLKSSZGET,
    },
    mm::UserMutPtr,
    sync::mutex::SpinNoIrqLock,
    syscall::{SysError, SysResult},
    task::{current_task, task::TaskBlock},
    utils::block_on,
};

pub struct LoopDevInode {
    inner: InodeInner,
    file: SpinNoIrqLock<Option<Arc<dyn File>>>,
    loop_info: SpinNoIrqLock<Option<LoopInfo>>,
    loop_info64: SpinNoIrqLock<Option<LoopInfo64>>,
    binding_owner_pid: AtomicUsize,
}

impl LoopDevInode {
    pub fn new() -> Arc<Self> {
        let meta = InodeInner::new(None, InodeMode::BLOCK, 0);
        Arc::new(Self {
            inner: meta,
            file: SpinNoIrqLock::new(None),
            loop_info: SpinNoIrqLock::new(None),
            loop_info64: SpinNoIrqLock::new(None),
            binding_owner_pid: 0.into(),
        })
    }

    /*
     * ★ [LTP 适配-20260505-P0-loop-owner-exit]
     * 背景：`tst_attach_device()` 在发完 `LOOP_SET_FD` / `LOOP_SET_STATUS` 之后会马上把 `dev_fd` 关掉，
     * 所以不能简单地用“是否还存在没关闭的 `/dev/loop0` 控制 fd”来判断绑定该不该结束。
     * 解决办法：额外记下“建立绑定的进程是谁”，只有当那个进程意外退出、且绑定还没被释放时，才做善后清理。
     */
    pub fn add_file(&self, file: Arc<dyn File>, owner_pid: usize) -> Result<(), SysError> {
        match self.file.lock().is_some() {
            true => return Err(SysError::EBUSY),
            false => {}
        }
        *self.file.lock() = Some(file);
        *self.loop_info.lock() = LoopInfo::default().into();
        *self.loop_info64.lock() = LoopInfo64::default().into();
        self.binding_owner_pid.store(owner_pid, Ordering::Release);
        Ok(())
    }

    pub fn is_bound(&self) -> bool {
        self.file.lock().is_some()
    }

    pub fn clear(&self) -> Result<(), SysError> {
        if !self.is_bound() {
            return Err(SysError::ENXIO);
        }
        self.file.lock().take();
        self.loop_info.lock().take();
        self.loop_info64.lock().take();
        self.binding_owner_pid.store(0, Ordering::Release);
        Ok(())
    }

    pub fn binding_owner_pid(&self) -> usize {
        self.binding_owner_pid.load(Ordering::Acquire)
    }

    pub fn clear_on_owner_exit(&self, exiting_pid: usize) -> bool {
        if exiting_pid == 0 || self.binding_owner_pid() != exiting_pid || !self.is_bound() {
            return false;
        }
        match self.clear() {
            Ok(()) => {
                log::info!("[Loop] auto-cleared on owner exit, pid={}", exiting_pid);
                true
            }
            Err(why) => {
                log::warn!(
                    "[Loop] owner-exit auto-clear failed for pid {}: {:?}",
                    exiting_pid,
                    why
                );
                false
            }
        }
    }

    pub fn file_size(&self) -> usize {
        let backing = self.file.lock().clone();
        backing.map_or(0, |handle| {
            let bytes = handle.size();
            self.inner.set_size(bytes);
            bytes
        })
    }

    pub fn bound_file_size(&self) -> Result<usize, SysError> {
        match self.is_bound() {
            false => Err(SysError::ENXIO),
            true => Ok(self.file_size()),
            // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/fs/devfs/loop_dev.rs
        }
    }
}

impl Inode for LoopDevInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn support_splice(&self) -> Result<(), SysError> {
        Err(SysError::EINVAL)
    }

    fn getattr(&self) -> Kstat {
        let total_bytes = self.file_size();
        let meta = self.inode_inner();
        Kstat {
            st_dev: 10, // 给一个任意的设备号，绕开挂载检查
            st_ino: meta.ino as u64,
            st_mode: meta.mode().bits() as _,
            st_nlink: meta.nlink() as u32,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 10,
            _pad0: 0,
            st_size: total_bytes as _,
            _pad1: 0,
            st_blksize: BLOCK_SIZE as _,
            st_blocks: (total_bytes / BLOCK_SIZE) as _,
            st_atime_sec: meta.atime().tv_sec as _,
            st_atime_nsec: meta.atime().tv_nsec as _,
            st_mtime_sec: meta.mtime().tv_sec as _,
            st_mtime_nsec: meta.mtime().tv_nsec as _,
            st_ctime_sec: meta.ctime().tv_sec as _,
            st_ctime_nsec: meta.ctime().tv_nsec as _,
            // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/fs/devfs/loop_dev.rs
        }
    }

    fn getxattr(&self, mask: XstatMask) -> Xstat {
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
        let effective_mask = mask & SUPPORTED_MASK;
        let total_bytes = self.file_size();
        let meta = self.inode_inner();
        Xstat {
            stx_mask: effective_mask.bits,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_nlink: meta.nlink() as u32,
            stx_uid: 0,
            stx_gid: 0,
            stx_mode: meta.mode().bits() as _,
            stx_ino: meta.ino as u64,
            stx_size: total_bytes as _,
            stx_blocks: 0,
            stx_attributes_mask: 0,
            stx_atime: StatxTimestamp {
                tv_sec: meta.atime().tv_sec as _,
                tv_nsec: meta.atime().tv_nsec as _,
                _reserved: 0,
            },
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
            },
            stx_ctime: StatxTimestamp {
                tv_sec: meta.ctime().tv_sec as _,
                tv_nsec: meta.ctime().tv_nsec as _,
                _reserved: 0,
            },
            stx_mtime: StatxTimestamp {
                tv_sec: meta.mtime().tv_sec as _,
                tv_nsec: meta.mtime().tv_nsec as _,
                _reserved: 0,
                // ★[借鉴·Chronix] 下 35 行沿用自 Chronix:os/src/fs/devfs/loop_dev.rs
            },
            stx_rdev_major: 10,
            stx_rdev_minor: 10,
            stx_dev_major: 10,
            stx_dev_minor: 10,
            stx_mnt_id: 10,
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

    fn sync(
        self: Arc<Self>,
        data_only: bool,
    ) -> core::pin::Pin<
        Box<dyn core::future::Future<Output = SysResult> + Send + 'static>,
    > {
        let backing = self.file.lock().clone();
        Box::pin(async move {
            let backing = backing.ok_or(SysError::ENXIO)?;
            backing.inode()?.sync(data_only).await
        })
    }
}

/// Present the bound regular file as a real 512-byte block device.  The loop
/// control ioctls keep the backing open independently of the userspace control
/// fd; this adapter is the missing VFS-to-filesystem half of that contract.
impl BlockDevice for LoopDevInode {
    fn size(&self) -> u64 {
        self.file_size() as u64
    }

    fn buffer_cache(&self) -> Option<Arc<BufferCache>> {
        None
    }

    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn direct_read_block(&self, block_id: usize, buf: &mut [u8]) {
        let offset = block_id
            .checked_mul(BLOCK_SIZE)
            .expect("loop read offset overflow");
        let backing = self
            .file
            .lock()
            .clone()
            .expect("loop read without a backing file");
        let transferred = block_on(backing.read_at(offset, buf)).expect("loop backing read failed");
        assert_eq!(transferred, buf.len(), "short loop backing read");
    }

    fn direct_write_block(&self, block_id: usize, buf: &[u8]) {
        let offset = block_id
            .checked_mul(BLOCK_SIZE)
            .expect("loop write offset overflow");
        let backing = self
            .file
            .lock()
            .clone()
            .expect("loop write without a backing file");
        let transferred =
            block_on(backing.write_at(offset, buf)).expect("loop backing write failed");
        assert_eq!(transferred, buf.len(), "short loop backing write");
    }
}

pub struct LoopDevDentry {
    inner: DentryInner,
}

impl LoopDevDentry {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<Self> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }
}

unsafe impl Send for LoopDevDentry {}
unsafe impl Sync for LoopDevDentry {}

pub fn cleanup_loop_device_on_task_exit(exiting_pid: usize) {
    if exiting_pid == 0 {
        return;
    }
    let Ok(loop0_dentry) = global_find_dentry("/dev/loop0") else {
        return;
    };
    let Some(raw_inode) = loop0_dentry.inode() else {
        return;
    };
    let Ok(dev_inode) = raw_inode.downcast_arc::<LoopDevInode>() else {
        return;
    };
    let _ = dev_inode.clear_on_owner_exit(exiting_pid);
}

impl Dentry for LoopDevDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }

    fn open(self: Arc<Self>, _flags: OpenFlags) -> Option<Arc<dyn File>> {
        Some(LoopDevFile::new(self.clone()))
    }

    fn set_inode(&self, inode: Arc<dyn Inode>) {
        if self.inode().is_none() {
            *self.inner.inode.lock() = Some(inode);
        }
    }
}

pub struct LoopDevFile {
    inner: FileShared,
    position_lock: FilePositionLock,
}

impl LoopDevFile {
    pub fn new(dentry: Arc<dyn Dentry>) -> Arc<Self> {
        Arc::new(Self {
            inner: FileShared {
                dentry,
                flags: SpinNoIrqLock::new(OpenFlags::empty()),
                offset: 0.into(),
            },
            position_lock: FilePositionLock::new(),
        })
    }

    pub fn inode_dev(&self) -> Arc<LoopDevInode> {
        self.inode()
            .unwrap()
            .downcast_arc::<LoopDevInode>()
            .unwrap_or_else(|_| panic!())
    }

    pub fn disk_file(&self) -> Result<Arc<dyn File>, SysError> {
        self.inode_dev().file.lock().clone().ok_or(SysError::ENXIO)
    }
}

/// 把一个标量回写到用户态指针：先在 vm_space 锁内完成可写性校验拿到句柄，
/// 校验锁随即释放，再在锁外执行写入——锁的持有时长与逐处内联展开完全一致。
fn copy_out<T>(task: &TaskBlock, arg: usize, val: T) -> Result<(), SysError> {
    let slot = UserMutPtr::new(arg as *mut T)
        .ensure_write(&mut task.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    slot.write(val);
    Ok(())
}

#[async_trait]
impl File for LoopDevFile {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn position_lock(&self) -> Option<&FilePositionLock> {
        Some(&self.position_lock)
    }

    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        true
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        let position = self.pos();
        let read = self.disk_file()?.read_at(position, buf).await?;
        self.seek(SeekFrom::Current(read as i64))?;
        Ok(read)
    }

    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        let position = self.pos();
        let written = self.disk_file()?.write_at(position, buf).await?;
        self.seek(SeekFrom::Current(written as i64))?;
        Ok(written)
    }

    async fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SysError> {
        let target = self.disk_file()?;
        target.read_at(offset, buf).await
    }

    async fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        match self.disk_file() {
            Ok(target) => target.write_at(offset, buf).await,
            Err(e) => Err(e),
        }
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> SysResult {
        let cur = current_task().unwrap().clone();
        let dev = self.inode_dev();

        // 先尝试匹配通用的块设备 ioctl，命中即直接返回
        if cmd == BLKGETSIZE64 {
            copy_out::<u64>(&cur, arg, dev.bound_file_size()? as u64)?;
            return Ok(0);
        } else if cmd == BLKGETSIZE {
            copy_out::<usize>(&cur, arg, dev.bound_file_size()? / 512)?;
            return Ok(0);
        } else if cmd == BLKSSZGET {
            copy_out::<u32>(&cur, arg, BLOCK_SIZE as u32)?;
            return Ok(0);
        } else if cmd == BLKFLSBUF {
            return Ok(0);
        }

        // 其余命令解析成 loop 专属枚举
        let op = LoopIoctlCmd::from_repr(cmd).ok_or(SysError::ENOTTY)?;
        log::info!("[Loop] cmd {:?}, arg {:#x}", op, arg);
        match op {
            LoopIoctlCmd::LOOP_GET_STATUS => {
                let out = UserMutPtr::new(arg as *mut LoopInfo)
                    .ensure_write(&mut cur.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                let snapshot = dev.loop_info.lock().clone().ok_or(SysError::ENXIO)?;
                out.write(snapshot);
            }
            LoopIoctlCmd::LOOP_SET_FD => {
                let target = cur.with_fd_table(|tbl| tbl.get_file(arg))?;
                dev.add_file(target, cur.pid())?;
            }
            LoopIoctlCmd::LOOP_CLR_FD => {
                dev.clear()?;
            }
            LoopIoctlCmd::LOOP_SET_STATUS => {
                dev.is_bound().then_some(()).ok_or(SysError::ENXIO)?;
                let src = UserMutPtr::new(arg as *const LoopInfo)
                    .ensure_read(&mut cur.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                *dev.loop_info.lock() = Some(*src.to_ref())
            }
            LoopIoctlCmd::LOOP_GET_STATUS64 => {
                let out = UserMutPtr::new(arg as *mut LoopInfo64)
                    .ensure_write(&mut cur.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                let snapshot = dev.loop_info64.lock().clone().ok_or(SysError::ENXIO)?;
                out.write(snapshot);
            }
            LoopIoctlCmd::LOOP_SET_STATUS64 => {
                dev.is_bound().then_some(()).ok_or(SysError::ENXIO)?;
                let src = UserMutPtr::new(arg as *const LoopInfo64)
                    .ensure_read(&mut cur.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                *dev.loop_info64.lock() = Some(*src.to_ref())
            }
            LoopIoctlCmd::LOOP_SET_CAPACITY => {
                dev.bound_file_size()?;
            }
            LoopIoctlCmd::LOOP_SET_DIRECT_IO => {
                if !dev.is_bound() {
                    return Err(SysError::ENXIO);
                }
                if let Some(slot) = dev.loop_info64.lock().as_mut() {
                    if arg != 0 {
                        slot.flags |= LoopFlags::LO_FLAGS_DIRECT_IO as u32;
                    } else {
                        slot.flags &= !(LoopFlags::LO_FLAGS_DIRECT_IO as u32);
                    }
                }
            }
            LoopIoctlCmd::LOOP_SET_BLOCK_SIZE => {
                if arg < 512 || arg > BLOCK_SIZE || !arg.is_power_of_two() {
                    return Err(SysError::EINVAL);
                }
            }
            LoopIoctlCmd::LOOP_CHANGE_FD | LoopIoctlCmd::LOOP_CONFIGURE => {
                return Err(SysError::ENOTTY);
            }
        }
        Ok(0)
    }
}

/// loop 设备的 ioctl 命令码集合，取值与 Linux 内核保持一致
// ★[借鉴·Chronix] 下 28 行沿用自 Chronix:os/src/fs/devfs/loop_dev.rs
#[derive(FromRepr, Debug)]
#[repr(usize)]
#[allow(non_camel_case_types)]
pub enum LoopIoctlCmd {
    LOOP_SET_FD = 0x4C00,
    LOOP_CLR_FD = 0x4C01,
    LOOP_SET_STATUS = 0x4C02,
    LOOP_GET_STATUS = 0x4C03,
    LOOP_SET_STATUS64 = 0x4C04,
    LOOP_GET_STATUS64 = 0x4C05,
    LOOP_CHANGE_FD = 0x4C06,
    LOOP_SET_CAPACITY = 0x4C07,
    LOOP_SET_DIRECT_IO = 0x4C08,
    LOOP_SET_BLOCK_SIZE = 0x4C09,
    LOOP_CONFIGURE = 0x4C0A,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct LoopInfo {
    number: i32,
    device: u32,
    inode: usize,
    rdevice: u32,
    roffset: i32,
    encrypt_type: i32,
    encrypt_key_size: i32,
    flags: i32,
    name: [u8; 64],        /* 名称缓冲，长度对应 LO_NAME_SIZE */
    encrypt_key: [u8; 32], /* 密钥缓冲，长度对应 LO_KEY_SIZE */
    init: [usize; 2],
    reserved: [u8; 4],
}

impl Default for LoopInfo {
    fn default() -> Self {
        Self {
            number: 0,
            device: 0,
            inode: 0,
            rdevice: 0,
            roffset: 0,
            encrypt_type: 0,
            encrypt_key_size: 0,
            flags: 0,
            name: [0; 64],
            encrypt_key: [0; 32],
            init: [0; 2],
            reserved: [0; 4],
        }
    }
    // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/fs/devfs/loop_dev.rs
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct LoopInfo64 {
    device: u64,
    inode: u64,
    rdev: u64,
    offset: u64,
    sizelimit: u64,
    number: u32,
    encrypt_type: u32,
    encrypt_key_size: u32,
    flags: u32,
    file_name: [u8; 64],  /* 文件名缓冲，长度对应 LO_NAME_SIZE */
    crypt_name: [u8; 64], /* 加密方式名缓冲 */
    crypt_key: [u8; 32],
    init: [u64; 2],
}

impl Default for LoopInfo64 {
    fn default() -> Self {
        Self {
            device: 0,
            inode: 0,
            rdev: 0,
            offset: 0,
            sizelimit: 0,
            number: 0,
            encrypt_type: 0,
            encrypt_key_size: 0,
            flags: 0,
            file_name: [0; 64],
            crypt_name: [0; 64],
            crypt_key: [0; 32],
            init: [0; 2],
        }
    }
    // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/fs/devfs/loop_dev.rs
}

#[derive(Debug)]
#[allow(non_camel_case_types)]
#[repr(i32)]
pub enum LoopFlags {
    LO_FLAGS_READ_ONLY = 1,
    LO_FLAGS_AUTOCLEAR = 4,
    LO_FLAGS_PARTSCAN = 8,
    LO_FLAGS_DIRECT_IO = 16,
}
