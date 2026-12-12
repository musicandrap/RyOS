//! procfs 的超级块实现
//!
//! procfs 本身没有后备块设备，超级块只是一个轻量壳：持有一份
//! `SuperBlockInner`，并在被询问根 inode 时把根 dentry 上挂着的 inode 取出来。

use alloc::sync::Arc;

use crate::{
    devices::BlockDevice,
    fs::{vfs::Inode, SuperBlock, SuperBlockInner},
};

/// procfs 的超级块。除了通用的 `SuperBlockInner` 之外不携带额外状态。
pub struct ProcSuperBlock {
    inner: SuperBlockInner,
}

impl ProcSuperBlock {
    /// 用已经构造好的 `inner` 包出一个超级块 trait 对象。
    pub fn new(inner: SuperBlockInner) -> Arc<dyn SuperBlock> {
        let sb = Self { inner };
        Arc::new(sb)
    }
}

impl SuperBlock for ProcSuperBlock {
    fn inner(&self) -> &SuperBlockInner {
        &self.inner
    }

    fn get_root_inode(&self, _name: &str) -> Arc<dyn Inode> {
        // 根 dentry 必然已在挂载阶段填好，因而这里的 unwrap 不会触发。
        self.root().inode().unwrap()
    }
}
