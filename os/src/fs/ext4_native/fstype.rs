//! 面向 VFS 文件系统类型的 ext4 文件系统实现
//!
//! ★ Phase F5: 替换 lwext4 实现，使用 Ext4NativeInode
//! 不可替代性: lwext4 C 库不可重入，所有操作被 EXT4_GLOBAL_LOCK 串行化。
//! Ext4NativeInode 使用 per-inode SpinSmpLock，不同文件操作完全并行。

use crate::devices::BlockDevice;
use crate::fs::vfs::{
    dentry::{Dentry, DentryState, DCACHE},
    fstype::MountFlags,
    fstype::{FSType, FSTypeInner},
    inode::{Inode, InodeInner},
    SuperBlockInner,
};
use crate::fs::SuperBlock;

use alloc::sync::Arc;
use alloc::{format, string::ToString};

use super::native::{inode::Ext4NativeInode, Ext4FileSystem};
use super::{Ext4Dentry, Ext4SuperBlock};

pub struct Ext4FSType {
    inner: FSTypeInner,
}

impl Ext4FSType {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            inner: FSTypeInner::new(name),
        })
    }
}

/// 磁盘文件系统的设备名
static DISK_DNAME: &str = "ext4_fs0";
/// SD 卡文件系统的设备名
static SDCARD_DNAME: &str = "ext4_fs1";

impl FSType for Ext4FSType {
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

        let mount_point_path = match parent.as_ref() {
            None => "/".to_string(),
            Some(parent) if parent.path() == "/" => format!("/{}", name),
            Some(parent) => format!("{}/{}", parent.path().trim_end_matches('/'), name),
        };

        let dev_name = if parent.is_none() {
            DISK_DNAME
        } else {
            SDCARD_DNAME
        };

        let sb = Ext4SuperBlock::new(
            SuperBlockInner::new(dev.clone(), fs_type.clone()),
            &mount_point_path,
            dev_name,
        );

        // ★ Phase F5: 使用 Ext4NativeInode 替代 lwext4 Ext4Inode
        // 不可替代性: Ext4NativeInode 使用 per-inode SpinSmpLock 实现多核并发，
        // 替代了 lwext4 的全局 EXT4_GLOBAL_LOCK 串行化。
        let block_device = dev.unwrap();
        let native_fs = Ext4FileSystem::mount(block_device);

        // ext4 根目录的 inode 号是 2
        let root_inode: Arc<dyn Inode> = Ext4NativeInode::new(native_fs, 2, &mount_point_path);

        let root_dentry = Ext4Dentry::new(name, parent.clone());
        root_dentry.set_inode(root_inode);
        root_dentry.set_state(DentryState::USED);
        sb.set_root_dentry(root_dentry.clone());
        DCACHE.wlock().insert(mount_point_path, root_dentry.clone());
        self.add_sb(&root_dentry.path(), sb);
        Some(root_dentry)
    }
}
