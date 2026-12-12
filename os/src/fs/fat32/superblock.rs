//! native FAT VFS super block（仅持 SuperBlockInner，镜像 ext4_native/superblock.rs）。

use crate::fs::vfs::{Inode, SuperBlock, SuperBlockInner};
use alloc::sync::Arc;

pub struct FatSuperBlock {
    inner: SuperBlockInner,
}

impl FatSuperBlock {
    pub fn new(
        inner: SuperBlockInner,
        mount_point: &'static str,
        device_name: &'static str,
    ) -> Arc<dyn SuperBlock> {
        log::info!(
            "[FatNative] mount at {}, device {} (native fat32)",
            mount_point,
            device_name
        );
        Arc::new(Self { inner })
    }
}

impl SuperBlock for FatSuperBlock {
    fn inner(&self) -> &SuperBlockInner {
        &self.inner
    }
    fn get_root_inode(&self, _name: &str) -> Arc<dyn Inode> {
        self.root().inode().unwrap()
    }
}
