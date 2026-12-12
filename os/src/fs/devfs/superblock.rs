//! devfs 的超级块实现：只包一层 `SuperBlockInner`，根 inode 直接取自根 dentry。

use alloc::sync::Arc;

use crate::{
    devices::BlockDevice,
    fs::{vfs::Inode, SuperBlock, SuperBlockInner},
};

/// devfs 的超级块；除持有通用 inner 外没有额外状态。
pub struct DevSuperBlock {
    inner: SuperBlockInner,
}

impl DevSuperBlock {
    /// 以给定的 inner 装配出一个 trait 对象形式的超级块。
    pub fn new(inner: SuperBlockInner) -> Arc<dyn SuperBlock> {
        Arc::new(Self { inner })
    }
}

impl SuperBlock for DevSuperBlock {
    fn inner(&self) -> &SuperBlockInner {
        &self.inner
    }

    fn get_root_inode(&self, _name: &str) -> Arc<dyn Inode> {
        // 根 inode = 根 dentry 持有的 inode
        self.root().inode().unwrap()
    }
}
