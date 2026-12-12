//! ext4 File — 实现 VFS File trait（脱离 lwext4，纯 Rust）
//!
//! ★ 重写文件系统: 移除 lwext4 依赖，File 操作通过 Ext4NativeInode 的 inode 方法。
//!
//! 不可替代性（前因）:
//!   旧 Ext4File 通过 super::inode::Ext4Inode（lwext4 包装）间接依赖 C 库。
//!   本重写: 复用 tmpfs 已验证的 UPSafeCell<FileShared> 模式
//!   （offset: AtomicUsize 原子 / dentry 构造后不变 / flags: SpinNoIrqLock 加锁），
//!   所有读写经 Ext4NativeInode 的 cache_read_at/cache_write_at（per-inode 锁保护）。
//!   readable/writable 跟随 OpenFlags（与 tmpfs 一致）。

use core::sync::atomic::AtomicUsize;

use alloc::boxed::Box;
use alloc::sync::Arc;
use async_trait::async_trait;

use crate::fs::ext4_native::native::Ext4NativeInode;
use crate::fs::page::page::PAGE_SIZE;
use crate::fs::vfs::file::{FilePositionLock, SeekFrom};
use crate::fs::vfs::{Dentry, File, FileShared, Inode};
use crate::fs::OpenFlags;
// osr 的 vfs::FileShared.flags 是 SpinNoIrqLock；这里直接构造 FileShared 故用 SpinNoIrqLock（单核多核同型）。
use crate::sync::mutex::SpinNoIrqLock;
use crate::sync::UPSafeCell;
use crate::syscall::SysError;

use alloc::vec::Vec;

/// Inode traits use a compact raw errno.  Preserve known errors such as
/// ENOSPC, but never let an unexpected backend value turn an I/O failure into a
/// kernel panic.
fn inode_io_error(raw: i32) -> SysError {
    SysError::from_repr(raw).unwrap_or(SysError::EIO)
}

/// ext4 文件描述符（脱离 lwext4）
pub struct Ext4File {
    // ★ SMP-safety: 与 tmpfs TmpFile 相同模式。
    // offset: AtomicUsize（原子），dentry: 构造后不可变，flags: SpinNoIrqLock（加锁）。
    // 数据操作经 Ext4NativeInode 方法（per-inode 锁保护），不涉及 lwext4 C 库。
    inner: UPSafeCell<FileShared>,
    /// An open file description owns the inode independently of its pathname.
    /// unlink/rename may detach the dentry, but existing descriptors must remain usable.
    inode: Arc<dyn Inode>,
    position_lock: FilePositionLock,
}

unsafe impl Send for Ext4File {}
unsafe impl Sync for Ext4File {}

impl Ext4File {
    pub fn new(
        _readable: bool,
        _writable: bool,
        dentry: Arc<dyn Dentry>,
        inode: Arc<dyn Inode>,
    ) -> Self {
        Self {
            inner: UPSafeCell::new(FileShared {
                offset: AtomicUsize::new(0),
                dentry,
                flags: SpinNoIrqLock::new(OpenFlags::empty()),
            }),
            inode,
            position_lock: FilePositionLock::new(),
        }
    }

    /// 读取整个文件到 Vec（走同步 cache_read_at；async 版为 cache_read_at_async。本辅助暂无调用者）
    pub fn read_all(&self) -> Result<Vec<u8>, SysError> {
        let inode = self.inode.clone();
        let mut buffer = [0u8; PAGE_SIZE];
        let mut v: Vec<u8> = Vec::new();
        let mut offset = 0usize;
        loop {
            let len = inode
                .clone()
                .cache_read_at(offset, &mut buffer)
                .map_err(inode_io_error)?;
            if len == 0 {
                break;
            }
            offset = offset.checked_add(len).ok_or(SysError::EOVERFLOW)?;
            v.extend_from_slice(&buffer[..len]);
        }
        Ok(v)
    }

    #[inline]
    fn cache_read_if_ready(
        &self,
        offset: usize,
        buf: &mut [u8],
    ) -> Option<Result<usize, SysError>> {
        self.inode
            .downcast_ref::<Ext4NativeInode>()?
            .cache_read_at_if_ready(offset, buf)
            .map(|result| result.map_err(inode_io_error))
    }
}

#[async_trait]
impl File for Ext4File {
    fn file_inner(&self) -> &FileShared {
        self.inner.exclusive_access()
    }
    fn position_lock(&self) -> Option<&FilePositionLock> {
        Some(&self.position_lock)
    }
    fn inode(&self) -> Result<Arc<dyn Inode>, SysError> {
        Ok(self.inode.clone())
    }
    fn readable(&self) -> bool {
        self.flags().readable()
    }
    fn writable(&self) -> bool {
        self.flags().writable()
    }
    fn size(&self) -> usize {
        self.inode.getattr().st_size as usize
    }

    // ★[panic 降级] 前因——四个方法对底层 Result<_, i32> 一律 unwrap():任何 FS 层错误
    //   (盘满/extent 容量上限/元数据损坏检出)直接 panic 整机(LA×SMP iozone 崩溃的最后一环)。
    //   后果——错误如实上抛为 EIO,进程收 -EIO,内核继续运行。
    async fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SysError> {
        let inode = self.inode.clone();
        if !self.flags().contains(OpenFlags::O_NOATIME) {
            inode.access()?;
        }
        let size = if inode.cache().is_some() {
            match self.cache_read_if_ready(offset, buf) {
                Some(result) => result?,
                None => inode
                    .clone()
                    .cache_read_at_async(offset, buf)
                    .await
                    .map_err(inode_io_error)?,
            }
        } else {
            inode.read_at(offset, buf).map_err(inode_io_error)?
        };
        Ok(size)
    }

    async fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        let inode = self.inode.clone();
        let size = if inode.cache().is_some() {
            inode
                .clone()
                .cache_write_at(offset, buf)
                .map_err(inode_io_error)?
        } else {
            inode.write_at(offset, buf).map_err(inode_io_error)?
        };
        Ok(size)
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        let inode = self.inode.clone();
        if !self.flags().contains(OpenFlags::O_NOATIME) {
            inode.access()?;
        }
        let pos = self.pos();
        let size = if inode.cache().is_some() {
            match self.cache_read_if_ready(pos, buf) {
                Some(result) => result?,
                None => inode
                    .clone()
                    .cache_read_at_async(pos, buf)
                    .await
                    .map_err(inode_io_error)?,
            }
        } else {
            inode.read_at(pos, buf).map_err(inode_io_error)?
        };
        self.seek(SeekFrom::Current(size as i64))?;
        Ok(size)
    }

    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        if self.flags().contains(OpenFlags::O_APPEND) {
            self.set_pos(self.size());
        }
        let pos = self.pos();
        let inode = self.inode.clone();
        let size = if inode.cache().is_some() {
            inode
                .clone()
                .cache_write_at(pos, buf)
                .map_err(inode_io_error)?
        } else {
            inode.write_at(pos, buf).map_err(inode_io_error)?
        };
        self.set_pos(pos.checked_add(size).ok_or(SysError::EFBIG)?);
        Ok(size)
    }
}
