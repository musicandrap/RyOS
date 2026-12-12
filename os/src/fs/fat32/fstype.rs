//! 面向 VFS FSType 的 native FAT32 实现（镜像 ext4_native/fstype.rs）。
//! native FAT，per-inode SpinSmpLock + 一把全局 FatAllocator 锁（FAT 表唯一序列化点）。

use crate::devices::BlockDevice;
use crate::fs::vfs::{
    dentry::{Dentry, DentryState, DCACHE},
    fstype::{FSType, FSTypeInner, MountFlags},
    inode::Inode,
    SuperBlockInner,
};
use crate::fs::SuperBlock;

use alloc::string::ToString;
use alloc::sync::Arc;

use super::native::{FatFs, FatInode};
use super::{FatDentry, FatSuperBlock};

pub struct FatFSType {
    inner: FSTypeInner,
}

impl FatFSType {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            inner: FSTypeInner::new(name),
        })
    }
}

static DISK_MP: &str = "/";
static DISK_DNAME: &str = "fat_fs0";
static SDCARD_MP: &str = "sdcard/";
static SDCARD_DNAME: &str = "fat_fs1";

impl FSType for FatFSType {
    fn inner(&self) -> &FSTypeInner {
        &self.inner
    }
    fn kill_sb(&self) -> isize {
        0
    }
    fn mount(
        self: Arc<Self>,
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        _flags: MountFlags,
        dev: Option<Arc<dyn BlockDevice>>,
    ) -> Option<Arc<dyn Dentry>> {
        let fs_type: Arc<dyn FSType> = self.clone();

        let mount_point_path = if parent.is_none() { DISK_MP } else { SDCARD_MP };
        let dev_name = if parent.is_none() {
            DISK_DNAME
        } else {
            SDCARD_DNAME
        };

        let sb = FatSuperBlock::new(
            SuperBlockInner::new(dev.clone(), fs_type.clone()),
            mount_point_path,
            dev_name,
        );

        let block_device = dev.unwrap();
        let native_fs = FatFs::mount(block_device);

        let root_inode: Arc<dyn Inode> = FatInode::new_root(native_fs, mount_point_path);

        let root_dentry = FatDentry::new(name, parent.clone());
        root_dentry.set_inode(root_inode);
        root_dentry.set_state(DentryState::USED);
        sb.set_root_dentry(root_dentry.clone());
        DCACHE
            .wlock()
            .insert(mount_point_path.to_string(), root_dentry.clone());
        self.add_sb(&root_dentry.path(), sb);
        Some(root_dentry)
    }
}
