use core::sync::atomic::AtomicUsize;

use alloc::boxed::Box;
use alloc::sync::Arc;
use async_trait::async_trait;

use crate::{
    fs::{
        vfs::{
            file::{FilePositionLock, SeekFrom},
            Dentry, File, FileShared, Inode,
        },
        OpenFlags,
    },
    sync::{mutex::SpinNoIrqLock, UPSafeCell},
    syscall::SysError,
};

pub struct TmpFile {
    inner: UPSafeCell<FileShared>,
    inode: Arc<dyn Inode>,
    position_lock: FilePositionLock,
}

/// 缓存优先的偏移读分发：持有页缓存时走 `cache_read_at`，否则退化为直接 IO 的 `read_at`。
/// 由 read_at / read 两处共用，避免重复的 cache 命中分支（DRY 塌缩）。
/// 调用顺序保持不变：先 `cache()` 探测，再消费 `node` 执行对应路径。
#[inline]
fn dispatch_read(node: Arc<dyn Inode>, offset: usize, buf: &mut [u8]) -> Result<usize, SysError> {
    match node.cache() {
        Some(_) => node
            .cache_read_at(offset, buf)
            .map_err(|raw| SysError::from_repr(raw).unwrap_or(SysError::EIO)),
        None => node
            .read_at(offset, buf)
            .map_err(|raw| SysError::from_repr(raw).unwrap_or(SysError::EIO)),
    }
}

/// 缓存优先的偏移写分发：持有页缓存时走 `cache_write_at`，否则退化为直接 IO 的 `write_at`。
/// 由 write_at / write 两处共用（DRY 塌缩），调用顺序与单写者临界区不变。
#[inline]
fn dispatch_write(node: Arc<dyn Inode>, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
    match node.cache() {
        Some(_) => node
            .cache_write_at(offset, buf)
            .map_err(|raw| SysError::from_repr(raw).unwrap_or(SysError::EIO)),
        None => node
            .write_at(offset, buf)
            .map_err(|raw| SysError::from_repr(raw).unwrap_or(SysError::EIO)),
    }
}

unsafe impl Send for TmpFile {}
unsafe impl Sync for TmpFile {}

impl TmpFile {
    /// 依据给定的 dentry 构造一个 TmpFile
    pub fn new(dentry: Arc<dyn Dentry>) -> Self {
        let inode = dentry
            .inode()
            .expect("TmpFile must be opened from a positive dentry");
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

    pub fn new_arc(dentry: Arc<dyn Dentry>) -> Arc<Self> {
        let inode = dentry
            .inode()
            .expect("TmpFile must be opened from a positive dentry");
        Arc::new(Self {
            inner: UPSafeCell::new(FileShared {
                offset: AtomicUsize::new(0),
                dentry,
                flags: SpinNoIrqLock::new(OpenFlags::empty()),
            }),
            inode,
            position_lock: FilePositionLock::new(),
        })
    }
}

#[async_trait]
impl File for TmpFile {
    fn file_inner(&self) -> &FileShared {
        self.inner.exclusive_access()
    }
    fn inode(&self) -> Result<Arc<dyn Inode>, SysError> {
        Ok(self.inode.clone())
    }
    fn position_lock(&self) -> Option<&FilePositionLock> {
        Some(&self.position_lock)
    }
    // 变更记录 P0-1-3：让 TmpFile 的读/写能力判断遵循文件状态标志，而非恒为真。
    //   改动前：readable / writable 一律直接返回 true。
    //   改动后：readable 返回 self.flags().readable()，writable 返回 self.flags().writable()。
    // 背景：splice07 测试会混用普通文件、目录、管道以及特殊 fd。
    //   过去无条件返回 true，会把只读文件当成可写、把只写文件当成可读，
    //   于是 sys_splice() 里负责返回 EBADF 的分支无法被稳定命中，
    //   流程可能继续落入真正的 read/write 逻辑，进而阻塞或导致错误码不一致。
    //   此处仅纠正能力判断本身，不引入完整的 open 权限语义，
    //   恰好满足 P0 文档对“稳定产出 EBADF/EINVAL”所要求的最小修改范围。
    fn readable(&self) -> bool {
        self.flags().readable()
    }
    fn writable(&self) -> bool {
        self.flags().writable()
    }
    async fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SysError> {
        let node = self.inode()?;
        if node.inode_inner().is_secretmem() {
            return Err(SysError::EINVAL);
        }
        if !self.flags().contains(OpenFlags::O_NOATIME) {
            node.access()?;
        }
        dispatch_read(node, offset, buf)
    }
    async fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        let node = self.inode()?;
        if node.inode_inner().is_secretmem() {
            return Err(SysError::EINVAL);
        }
        node.modified()?;
        dispatch_write(node, offset, buf)
    }
    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        let node = self.inode()?;
        if node.inode_inner().is_secretmem() {
            return Err(SysError::EINVAL);
        }
        if !self.flags().contains(OpenFlags::O_NOATIME) {
            node.access()?;
        }
        let cursor = self.pos();
        log::info!("[Tmp file] read start from pos {}", cursor);
        let n_read = dispatch_read(node, cursor, buf)?;
        self.seek(SeekFrom::Current(n_read as i64))?;
        log::info!("finish, return {n_read}");
        Ok(n_read)
    }
    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        let _position_guard = self.position_lock.lock().await;
        if self.flags().contains(OpenFlags::O_APPEND) {
            self.set_pos(self.size());
        }
        let cursor = self.pos();
        log::debug!(
            "[Tmp file] writing {}, state: {:?}",
            self.dentry().unwrap().path(),
            self.dentry().unwrap().state()
        );
        let node = self.inode()?;
        if node.inode_inner().is_secretmem() {
            return Err(SysError::EINVAL);
        }
        node.modified()?;
        let n_written = dispatch_write(node, cursor, buf)?;
        let next = cursor.checked_add(n_written).ok_or(SysError::EFBIG)?;
        log::debug!("[Tmp file] set pos at {}", next);
        self.set_pos(next);
        Ok(n_written)
    }
}
