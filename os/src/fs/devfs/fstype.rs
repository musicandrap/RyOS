use alloc::sync::Arc;

use crate::{
    devices::BlockDevice,
    fs::{
        fs::CNXFS,
        tmpfs::{dentry::TmpDentry, inode::TmpInode},
        vfs::{
            fstype::{FSType, FSTypeInner, MountFlags},
            Dentry, DentryState, DCACHE,
        },
        SuperBlock, SuperBlockInner,
    },
};
// ★[借鉴·Chronix] 下 21 行沿用自 Chronix:os/src/fs/devfs/fstype.rs

use super::superblock::DevSuperBlock;

pub struct DevFsType {
    inner: FSTypeInner,
}

impl DevFsType {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: FSTypeInner::new("devfs"),
        })
    }
}

impl FSType for DevFsType {
    fn inner(&self) -> &FSTypeInner {
        &self.inner
    }

    fn mount(
        self: Arc<Self>,
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        _flags: MountFlags,
        dev: Option<Arc<dyn BlockDevice>>,
    ) -> Option<Arc<dyn Dentry>> {
        let fs_type: Arc<dyn FSType> = self.clone();

        // 用设备与 fs_type 组出超级块，再为它建一个目录型的根 inode 与根 dentry。
        let super_block = DevSuperBlock::new(SuperBlockInner::new(dev, fs_type.clone()));
        let root_inode = TmpInode::new(super_block.clone(), CNXFS::sys_dir_mode());
        let root_dentry = TmpDentry::new(name, parent.clone());

        // 把 inode 绑到根 dentry，并把根 dentry 登记进超级块。
        root_dentry.set_inode(root_inode);
        super_block.set_root_dentry(root_dentry.clone());

        // 录入 dentry 缓存与超级块表，使该挂载点对后续路径解析可见。
        let root_path = root_dentry.path();
        DCACHE
            .wlock()
            .insert(root_path.clone(), root_dentry.clone());
        self.add_sb(&root_path, super_block);
        Some(root_dentry)
    }

    fn kill_sb(&self) -> isize {
        0
    }
}
