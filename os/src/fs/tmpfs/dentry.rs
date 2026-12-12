use alloc::{sync::Arc, vec::Vec};

use crate::{
    fs::{
        tmpfs::{file::TmpFile, inode::TmpInode},
        vfs::{inode::InodeMode, Dentry, DentryInner, DentryState, File},
        OpenFlags, SuperBlock,
    },
    syscall::SysError,
};

/// 内存临时文件系统的目录项类型
pub struct TmpDentry {
    inner: DentryInner,
}

unsafe impl Send for TmpDentry {}
unsafe impl Sync for TmpDentry {}

impl TmpDentry {
    /// 构造一个 tmpfs 目录项并直接以 trait 对象返回。
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        }) as Arc<dyn Dentry>
        // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/fs/tmpfs/dentry.rs
    }
}

impl Dentry for TmpDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }
    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        // 实例方法版本的构造，复用与关联函数相同的初始化路径。
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }

    /// tmpfs 需要兼容 O_TMPFILE 打开标志：
    /// 在传入的目录里建立一个没有名字的普通文件，对应的 inode 也是匿名的。
    /// 只要还没给它命名，一旦最后一个文件描述符关闭，写入的内容就会全部丢失。
    fn open(self: Arc<Self>, flags: OpenFlags) -> Option<Arc<dyn File>> {
        assert!(self.state() == DentryState::USED);

        // 普通情形：直接以当前目录项为后端打开文件。
        if !flags.contains(OpenFlags::O_TMPFILE) {
            return Some(Arc::new(TmpFile::new(self.clone())));
        }

        // O_TMPFILE：在本目录所属的文件系统里造一个匿名 inode，
        // 此刻只有 fd 表会引用到它。
        let directory_inode = self.inode().unwrap();
        let super_block = directory_inode.inode_inner().super_block.clone().unwrap();
        let quota = directory_inode
            .downcast_ref::<TmpInode>()
            .expect("TmpDentry must contain TmpInode")
            .quota();
        let anon_inode = TmpInode::new_with_quota(super_block, InodeMode::FILE, quota);
        let anon_dentry = TmpDentry::new("tmpfile", None);
        anon_dentry.set_inode(anon_inode);
        // 置为负目录项，使其无法经由目录被检索到。
        anon_dentry.set_state(DentryState::NEGATIVE);
        Some(Arc::new(TmpFile::new(anon_dentry)))
    }

    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        // 仅目录可枚举子项；若已挂 inode 且不是目录则报错。
        let inode = self.inode().ok_or(SysError::ENOENT)?;
        if !inode.inode_type().contains(InodeMode::DIR) {
            return Err(SysError::ENOTDIR);
        }
        // A tmpfs directory's children map is its authoritative namespace.
        // Snapshot it under the same lock used by create/unlink/rename so
        // getdents and miss resolution cannot observe a d_move midpoint.
        let _namespace_guard = inode.inode_inner().namespace.lock();
        // 跳过负目录项（已 unlink 但仍被持有的那些），其余原样返回。
        let children = self.children();
        let collected: Vec<Arc<dyn Dentry>> = children
            .values()
            .filter(|child| child.state() != DentryState::NEGATIVE)
            .cloned()
            .collect();
        Ok(collected)
    }
    fn new_neg_dentry(self: Arc<Self>, name: &str) -> Result<Arc<dyn Dentry>, SysError> {
        // 只能在目录下挂占位项。
        if !self.inode().unwrap().inode_type().contains(InodeMode::DIR) {
            return Err(SysError::ENOTDIR);
        }
        let empty_entry = Arc::new(Self {
            inner: DentryInner::new(name, Some(self.clone())),
        });
        empty_entry.set_state(DentryState::NEGATIVE);
        Ok(empty_entry)
    }
    fn clear_inode(&self) {
        // 类似 tmpfile() 的语义：即便文件已被 unlink，只要还有人（例如 fd 表）持有它，
        // 读写操作仍然合法。tmpfs 里唯一持有 inode 的就是 dentry，
        // 因此这里不能把 inode 释放掉，只需把状态置为负即可。
        self.set_state(DentryState::NEGATIVE);
    }
}
