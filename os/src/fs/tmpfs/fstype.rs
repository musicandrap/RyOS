use alloc::{collections::btree_map::BTreeMap, string::String, sync::Arc, vec::Vec};

use crate::{
    devices::BlockDevice,
    fs::{
        fs::CNXFS,
        vfs::{
            fstype::{FSType, FSTypeInner, MountFlags},
            Dentry, DentryState, DCACHE,
        },
        SuperBlock, SuperBlockInner,
    },
};
// ★[借鉴·Chronix] 下 22 行沿用自 Chronix:os/src/fs/tmpfs/fstype.rs

use super::{
    dentry::TmpDentry,
    inode::TmpInode,
    superblock::{TmpFsQuota, TmpSuperBlock},
};

pub fn parse_tmpfs_size(value: &[u8]) -> Option<usize> {
    let text = core::str::from_utf8(value).ok()?.trim();
    let (digits, multiplier) = match text.as_bytes().last().copied()? {
        b'k' | b'K' => (&text[..text.len() - 1], 1024usize),
        b'm' | b'M' => (&text[..text.len() - 1], 1024usize.pow(2)),
        b'g' | b'G' => (&text[..text.len() - 1], 1024usize.pow(3)),
        b't' | b'T' => (&text[..text.len() - 1], 1024usize.pow(4)),
        b'0'..=b'9' => (text, 1usize),
        _ => return None,
    };
    let bytes = digits.parse::<usize>().ok()?.checked_mul(multiplier)?;
    (bytes != 0).then_some(bytes)
}

pub struct TmpFSType {
    inner: FSTypeInner,
}

impl TmpFSType {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: FSTypeInner::new("tmpfs"),
        })
    }
}

impl FSType for TmpFSType {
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
        self.mount_with_limit(name, parent, dev, usize::MAX)
    }

    fn mount_with_options(
        self: Arc<Self>,
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        _flags: MountFlags,
        dev: Option<Arc<dyn BlockDevice>>,
        options: &BTreeMap<String, Vec<u8>>,
    ) -> Option<Arc<dyn Dentry>> {
        let limit = match options.get("size") {
            Some(value) => parse_tmpfs_size(value)?,
            None => usize::MAX,
        };
        if options.keys().any(|key| key != "size") {
            return None;
        }
        self.mount_with_limit(name, parent, dev, limit)
    }

    fn kill_sb(&self) -> isize {
        0
    }
}

impl TmpFSType {
    fn mount_with_limit(
        self: Arc<Self>,
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        dev: Option<Arc<dyn BlockDevice>>,
        limit: usize,
    ) -> Option<Arc<dyn Dentry>> {
        let this_fs: Arc<dyn FSType> = self.clone();
        let quota = TmpFsQuota::new(limit);

        // 先搭好超级块，再让根 inode 强持有它，使卸载后的活动引用仍有效。
        let super_block = TmpSuperBlock::new(SuperBlockInner::new(dev, this_fs.clone()), quota);
        let root_inode = TmpInode::new_with_quota(
            super_block.clone(),
            CNXFS::public_dir_mode(),
            super_block.quota(),
        );

        // 建立根目录项并填好 inode、状态。
        let root = TmpDentry::new(name, parent.clone());
        root.set_state(DentryState::USED);
        root.set_inode(root_inode);

        // 把根目录项登记到超级块、全局 dcache 以及本文件系统的超级块表中。
        let root_path = root.path();
        super_block.set_root_dentry(root.clone());
        DCACHE.wlock().insert(root_path.clone(), root.clone());
        self.add_sb(&root_path, super_block);
        Some(root)
    }
}
