use alloc::sync::Arc;

use crate::{
    devices::BlockDevice,
    fs::{
        fs::CNXFS,
        procfs::selfdir::proc_root::ProcRootDentry,
        tmpfs::{dentry::TmpDentry, inode::TmpInode},
        vfs::{
            fstype::{FSType, FSTypeInner, MountFlags},
            Dentry, DentryState, DCACHE,
        },
        SuperBlock, SuperBlockInner,
    },
};
// ★[借鉴·Chronix] 下 22 行沿用自 Chronix:os/src/fs/procfs/fstype.rs

use super::superblock::ProcSuperBlock;

pub struct ProcFSType {
    inner: FSTypeInner,
}

impl ProcFSType {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: FSTypeInner::new("procfs"),
        })
    }
}

impl FSType for ProcFSType {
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
        let fs_owner: Arc<dyn FSType> = self.clone();

        // 超级块 + 系统目录模式的根 inode。
        let sb = ProcSuperBlock::new(SuperBlockInner::new(dev, fs_owner.clone()));
        let root_inode = TmpInode::new(sb.clone(), CNXFS::sys_dir_mode());

        // procfs 的根用 ProcRootDentry，专门支持按数字 PID 进行查找，
        // 普通 TmpDentry 无法胜任。
        let mut root_arc = Arc::new(ProcRootDentry::new(name, parent.clone()));
        {
            // Arc 此刻独占，可安全拿到可变内部引用，写入根 inode 并切换到 USED 状态。
            let inner = Arc::<ProcRootDentry>::get_mut(&mut root_arc)
                .unwrap()
                .inner_mut();
            inner.inode.lock().replace(root_inode);
            inner.state.store(
                DentryState::USED as u8,
                core::sync::atomic::Ordering::Release,
            );
        }

        // 统一向上转型成 trait 对象后登记。
        let root_dyn = root_arc as Arc<dyn Dentry>;
        let root_path = root_dyn.path();
        sb.set_root_dentry(root_dyn.clone());
        DCACHE.wlock().insert(root_path.clone(), root_dyn.clone());
        self.add_sb(&root_path, sb);
        Some(root_dyn)
    }

    fn kill_sb(&self) -> isize {
        0
    }
}
