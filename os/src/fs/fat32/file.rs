//! FAT File — 实现 VFS File trait（native，复用 tmpfs/ext4 的 UPSafeCell<FileShared> 模式）。
//! 读写经 FatInode 的 cache_read_at/cache_write_at（per-inode 锁保护）。

use core::sync::atomic::AtomicUsize;

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use async_trait::async_trait;

use crate::fs::page::page::PAGE_SIZE;
use crate::fs::vfs::file::{FilePositionLock, SeekFrom};
use crate::fs::vfs::{Dentry, File, FileShared, Inode};
use crate::fs::OpenFlags;
use crate::sync::mutex::SpinNoIrqLock;
use crate::sync::UPSafeCell;
use crate::syscall::SysError;

#[inline]
fn inode_io_error(raw: i32) -> SysError {
    SysError::from_repr(raw).unwrap_or(SysError::EIO)
}

/// FAT 文件描述符：共享内核内核态文件状态（offset / dentry / flags）由 UPSafeCell 持有。
pub struct FatFile {
    inner: UPSafeCell<FileShared>,
    inode: Arc<dyn Inode>,
    position_lock: FilePositionLock,
}

unsafe impl Send for FatFile {}
unsafe impl Sync for FatFile {}

impl FatFile {
    /// 由 dentry 构造一个 FAT 文件；可读/可写位由 flags 决定，故此处忽略入参。
    pub fn new(_readable: bool, _writable: bool, dentry: Arc<dyn Dentry>) -> Self {
        let inode = dentry
            .inode()
            .expect("FatFile must be opened from a positive dentry");
        let shared = FileShared {
            offset: AtomicUsize::new(0),
            dentry,
            flags: SpinNoIrqLock::new(OpenFlags::empty()),
        };
        Self {
            inner: UPSafeCell::new(shared),
            inode,
            position_lock: FilePositionLock::new(),
        }
    }

    /// 顺次读尽整个文件内容到一个 Vec：每轮读满一页缓冲，read 返回 0 即 EOF。
    pub fn read_all(&self) -> Result<Vec<u8>, SysError> {
        let inode = self.inode()?;
        let mut page_buf = [0u8; PAGE_SIZE];
        let mut out: Vec<u8> = Vec::new();
        let mut offset = 0usize;
        loop {
            let n = inode
                .clone()
                .cache_read_at(offset, &mut page_buf)
                .map_err(inode_io_error)?;
            if n == 0 {
                break;
            }
            offset = offset.checked_add(n).ok_or(SysError::EOVERFLOW)?;
            out.extend_from_slice(&page_buf[..n]);
        }
        Ok(out)
    }
}

#[async_trait]
impl File for FatFile {
    fn file_inner(&self) -> &FileShared {
        self.inner.exclusive_access()
    }
    fn inode(&self) -> Result<Arc<dyn Inode>, SysError> {
        Ok(self.inode.clone())
    }
    fn position_lock(&self) -> Option<&FilePositionLock> {
        Some(&self.position_lock)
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

    async fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SysError> {
        // 有 page cache 走缓存读，否则直透底层 inode 读；不改动游标。
        let inode = self.inode()?;
        if !self.flags().contains(OpenFlags::O_NOATIME) {
            inode.access()?;
        }
        let n = if inode.cache().is_some() {
            inode
                .clone()
                .cache_read_at(offset, buf)
                .map_err(inode_io_error)?
        } else {
            inode.read_at(offset, buf).map_err(inode_io_error)?
        };
        Ok(n)
    }

    async fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        // 有 page cache 走缓存写，否则直透底层 inode 写；不改动游标。
        let inode = self.inode()?;
        inode.modified()?;
        let n = if inode.cache().is_some() {
            inode
                .clone()
                .cache_write_at(offset, buf)
                .map_err(inode_io_error)?
        } else {
            inode.write_at(offset, buf).map_err(inode_io_error)?
        };
        Ok(n)
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        // 从当前游标读，读完按实际字节数前移游标。
        let inode = self.inode()?;
        if !self.flags().contains(OpenFlags::O_NOATIME) {
            inode.access()?;
        }
        let n = if inode.cache().is_some() {
            inode
                .clone()
                .cache_read_at(self.pos(), buf)
                .map_err(inode_io_error)?
        } else {
            inode.read_at(self.pos(), buf).map_err(inode_io_error)?
        };
        self.seek(SeekFrom::Current(n as i64))?;
        Ok(n)
    }

    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        // O_APPEND 语义：写前先把游标定位到文件末尾。
        if self.flags().contains(OpenFlags::O_APPEND) {
            self.set_pos(self.size());
        }
        let pos = self.pos();
        let inode = self.inode()?;
        inode.modified()?;
        let n = if inode.cache().is_some() {
            inode
                .clone()
                .cache_write_at(pos, buf)
                .map_err(inode_io_error)?
        } else {
            inode.write_at(pos, buf).map_err(inode_io_error)?
        };
        self.set_pos(pos.checked_add(n).ok_or(SysError::EFBIG)?);
        Ok(n)
    }
}
