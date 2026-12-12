//! ext4 file system implement for the VFS super block（脱离 lwext4）
//!
//! ★ 重写: 移除 lwext4 Ext4BlockWrapper，native Ext4FileSystem 自己读磁盘 superblock。
//! VFS SuperBlock 仅持有 SuperBlockInner（device/root_dentry），不再持有 C 库对象。
use crate::fs::vfs::{Inode, SuperBlock, SuperBlockInner};
use alloc::sync::Arc;

/// EXT4 FS VFS super block（纯 native，无 lwext4 对象）
pub struct Ext4SuperBlock {
    inner: SuperBlockInner,
}

impl Ext4SuperBlock {
    /// 创建 ext4 VFS super block（native 模式下不再注册 lwext4 设备）
    pub fn new(
        inner: SuperBlockInner,
        mount_point: &str,
        device_name: &str,
    ) -> Arc<dyn SuperBlock> {
        log::info!(
            "[Ext4Native] mount at {}, device {} (native, no lwext4)",
            mount_point,
            device_name
        );
        Arc::new(Self { inner })
    }
}

impl SuperBlock for Ext4SuperBlock {
    fn inner(&self) -> &SuperBlockInner {
        &self.inner
    }
    fn get_root_inode(&self, _name: &str) -> Arc<dyn Inode> {
        self.root().inode().unwrap()
    }
}
