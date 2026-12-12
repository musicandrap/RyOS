//! tmpfs 文件系统的超级块实现
//!
//! tmpfs 完全驻留在内存中，没有真正的块设备可言，因此这个超级块仅仅
//! 封装一份通用 `SuperBlockInner`，把根 inode 的查询转交给根 dentry。

use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    devices::BlockDevice,
    fs::{vfs::Inode, SuperBlock, SuperBlockInner},
};

/// 内存文件系统 tmpfs 的超级块，状态全部存放于内嵌的 `SuperBlockInner`。
pub struct TmpSuperBlock {
    inner: SuperBlockInner,
    quota: Arc<TmpFsQuota>,
}

/// Mount-wide tmpfs capacity.  RyOS accounts logical file bytes rather than
/// sparse resident blocks because its VFS currently has no fallible block
/// reservation object.  The limit is nevertheless real and shared by every
/// inode in the mount: a successful growth reserves capacity atomically and a
/// truncate or final inode drop releases it.
pub struct TmpFsQuota {
    limit: usize,
    used: AtomicUsize,
}

impl TmpFsQuota {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
        })
    }

    pub fn unlimited() -> Arc<Self> {
        Self::new(usize::MAX)
    }

    pub fn reserve(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let mut used = self.used.load(Ordering::Acquire);
        loop {
            let Some(next) = used.checked_add(bytes) else {
                return false;
            };
            if next > self.limit {
                return false;
            }
            match self
                .used
                .compare_exchange_weak(used, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(observed) => used = observed,
            }
        }
    }

    pub fn release(&self, bytes: usize) {
        if bytes != 0 {
            let previous = self.used.fetch_sub(bytes, Ordering::AcqRel);
            assert!(previous >= bytes, "tmpfs quota accounting underflow");
        }
    }
}

impl TmpSuperBlock {
    /// 以给定的 `inner` 创建超级块，并直接返回 trait 对象句柄。
    pub fn new(inner: SuperBlockInner, quota: Arc<TmpFsQuota>) -> Arc<Self> {
        Arc::new(Self { inner, quota })
    }

    pub fn quota(&self) -> Arc<TmpFsQuota> {
        self.quota.clone()
    }
}

impl SuperBlock for TmpSuperBlock {
    fn inner(&self) -> &SuperBlockInner {
        &self.inner
    }

    fn get_root_inode(&self, _name: &str) -> Arc<dyn Inode> {
        // 根目录项在挂载流程结束时一定已经就位。
        self.root().inode().unwrap()
    }
}
