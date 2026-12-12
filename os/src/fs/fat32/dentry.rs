//! 面向 VFS 的 native FAT 目录项(dentry)实现（镜像 ext4_native/dentry.rs）。

use crate::{
    fs::{
        fat32::FatFile,
        vfs::{Dentry, DentryInner, DentryState, File, DCACHE},
        OpenFlags,
    },
    syscall::SysError,
};

use alloc::{sync::Arc, vec::Vec};

pub struct FatDentry {
    inner: DentryInner,
}

unsafe impl Send for FatDentry {}
unsafe impl Sync for FatDentry {}

impl FatDentry {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }
}

impl Dentry for FatDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }
    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }
    fn open(self: Arc<Self>, flags: OpenFlags) -> Option<Arc<dyn File>> {
        if self.state() != DentryState::USED {
            log::warn!(
                "[FatDentry::open] open non-used dentry: {} state={:?}",
                self.path(),
                self.state()
            );
            return None;
        }
        let (readable, writable) = flags.read_write();
        Some(Arc::new(FatFile::new(readable, writable, self.clone())))
    }
    /// FAT/VFAT 路径名大小写不敏感。磁盘扫描会把 8.3 短名规范成小写，
    /// 但用户程序可以按镜像中显示的 `RYOS`、`BUSYBOX` 等大写形式访问。
    /// VFS 默认的 BTreeMap 精确匹配会把这些合法路径误判为 ENOENT。
    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        let children = self.dentry_inner().children.rlock();
        children.get(name).cloned().or_else(|| {
            children
                .iter()
                .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
                .map(|(_, child)| child.clone())
        })
    }
    fn remove_child(&self, name: &str) {
        let mut children = self.dentry_inner().children.wlock();
        let key = if children.contains_key(name) {
            Some(name.into())
        } else {
            children
                .keys()
                .find(|candidate| candidate.eq_ignore_ascii_case(name))
                .cloned()
        };
        if let Some(key) = key {
            children.remove(&key);
        }
    }
    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        let inode = self.inode().ok_or(SysError::ENOENT)?;
        // Keep the on-disk scan and publication atomic with respect to VFS
        // namespace writers, otherwise a stale scan may resurrect a name
        // after unlink/rename has completed.
        let _namespace_guard = inode.inode_inner().namespace.lock();
        let mut child_dentrys: Vec<Arc<dyn Dentry>> = Vec::new();

        for (_, child) in self.children().iter() {
            if child.state() == DentryState::NEGATIVE {
                continue;
            }
            child_dentrys.push(child.clone());
        }

        for name in inode.ls() {
            if name == "." || name == ".." {
                continue;
            }
            if self.get_child(&name).is_some() {
                continue;
            }
            let Some(child_inode) = inode.lookup(&name) else {
                log::warn!(
                    "[FatDentry::load_child_dentry] ls has '{}' but lookup failed under {}",
                    name,
                    self.path()
                );
                continue;
            };
            let child_dentry = self.new(&name, Some(self.clone()));
            child_dentry.set_inode(child_inode);
            child_dentry.set_state(DentryState::USED);
            self.add_child(child_dentry.clone());
            DCACHE
                .wlock()
                .insert(child_dentry.path(), child_dentry.clone());
            child_dentrys.push(child_dentry);
        }

        Ok(child_dentrys)
    }

    fn new_neg_dentry(self: Arc<Self>, name: &str) -> Result<Arc<dyn Dentry>, SysError> {
        let neg_dentry = Arc::new(Self {
            inner: DentryInner::new(name, Some(self.clone())),
        });
        neg_dentry.set_state(DentryState::NEGATIVE);
        Ok(neg_dentry)
    }
}
