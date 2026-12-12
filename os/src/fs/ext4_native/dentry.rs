use crate::{
    fs::{
        ext4_native::{native::Ext4NativeInode, Ext4File},
        vfs::{Dentry, DentryInner, DentryState, File, Inode},
        OpenFlags,
    },
    syscall::SysError,
};

use alloc::{
    collections::{btree_map::Entry, BTreeMap},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::Ordering;
use log::warn;

#[derive(Clone, Copy, Eq, PartialEq)]
struct LazyDirent {
    inode_number: u32,
    file_type: u8,
}

/// 面向 VFS 的 ext4 文件系统目录项(dentry)实现
pub struct Ext4Dentry {
    inner: DentryInner,
    /// Authoritative on-disk name index.  A first miss scans the directory only
    /// once, but it no longer eagerly allocates one dentry and one strongly
    /// cached inode for every sibling.  `get_child` materializes exactly the
    /// requested name; getdents materializes only its bounded output window.
    dir_snapshot: crate::sync::mutex::SpinSmpRwLock<BTreeMap<String, Option<LazyDirent>>>,
    /// Inode number for a dentry materialized from `dir_snapshot`.  The actual
    /// Ext4NativeInode is installed on first use, preserving the filesystem's
    /// one-Arc-per-live-inode invariant through `get_inode`.
    lazy_inode: crate::sync::mutex::SpinNoIrqLock<Option<u32>>,
    /// `Dentry::get_child` receives `&self`, while a new child must retain an
    /// Arc/Weak parent.  A cyclic weak self-reference avoids unsafe Arc recovery.
    self_weak: Weak<Ext4Dentry>,
}

unsafe impl Send for Ext4Dentry {}
unsafe impl Sync for Ext4Dentry {}

impl Ext4Dentry {
    fn allocate(name: &str, parent: Option<Arc<dyn Dentry>>, lazy_inode: Option<u32>) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            inner: DentryInner::new(name, parent),
            dir_snapshot: crate::sync::mutex::SpinSmpRwLock::new(BTreeMap::new()),
            lazy_inode: crate::sync::mutex::SpinNoIrqLock::new(lazy_inode),
            self_weak: this.clone(),
        })
    }

    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Self::allocate(name, parent, None)
    }

    fn materialize_child(&self, name: &str, dirent: LazyDirent) -> Option<Arc<dyn Dentry>> {
        let parent: Arc<dyn Dentry> = self.self_weak.upgrade()?;
        let candidate: Arc<dyn Dentry> =
            Self::allocate(name, Some(parent), Some(dirent.inode_number));
        candidate.set_state(DentryState::USED);

        // Revalidate the snapshot while publishing.  remove_child deletes the
        // snapshot key before the materialized child, and uses the same
        // snapshot→children lock order, so an unlink/rename can never be
        // followed by resurrection of the retired disk name.
        let snapshot = self.dir_snapshot.rlock();
        if snapshot.get(name).copied().flatten() != Some(dirent) {
            return None;
        }
        let mut children = self.inner.children.wlock();
        Some(match children.entry(name.into()) {
            Entry::Occupied(existing) => existing.get().clone(),
            Entry::Vacant(slot) => {
                slot.insert(candidate.clone());
                candidate
            }
        })
    }
}

impl Dentry for Ext4Dentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }
    fn children_snapshot_complete(&self) -> bool {
        self.inner.children_snapshot_loaded.load(Ordering::Acquire)
    }
    fn inode(&self) -> Option<Arc<dyn Inode>> {
        if let Some(inode) = self.inner.inode.lock().as_ref().map(Arc::clone) {
            return Some(inode);
        }

        let inode_number = *self.lazy_inode.lock();
        let inode_number = inode_number?;
        let parent = self.parent()?;
        let parent_inode = parent.inode()?;
        // A lazy dentry initially pins only an inode number.  Keep the parent
        // namespace stable until the corresponding inode Arc has been
        // published: otherwise unlink could retire and free the inode between
        // get_child() and this first inode(), leaving an inode-number reuse
        // race.  Revalidate identity after taking the lock so stale detached
        // dentries cannot materialize from a recycled on-disk inode.
        let _namespace_guard = parent_inode.inode_inner().namespace.lock();
        let this: Arc<dyn Dentry> = self.self_weak.upgrade()?;
        if !parent
            .dentry_inner()
            .children
            .rlock()
            .get(&self.name())
            .is_some_and(|child| Arc::ptr_eq(child, &this))
        {
            return None;
        }
        let parent_native = parent_inode.downcast_ref::<Ext4NativeInode>()?;
        let materialized = parent_native.inode_from_dirent(inode_number, &self.path());

        // clear_inode/set_inode take lazy_inode before inner.inode as well.
        // Revalidate after the potentially expensive inode-table read so an
        // unlink cannot clear this dentry and then have this reader republish it.
        let lazy = self.lazy_inode.lock();
        if *lazy != Some(inode_number) {
            return None;
        }
        let mut slot = self.inner.inode.lock();
        if let Some(existing) = slot.as_ref() {
            return Some(existing.clone());
        }
        slot.replace(materialized.clone());
        Some(materialized)
    }
    fn set_inode(&self, inode: Arc<dyn Inode>) {
        log::debug!("dentry: {} set inode", self.path());
        let mut lazy = self.lazy_inode.lock();
        let mut slot = self.inner.inode.lock();
        if slot.is_some() {
            warn!("[Dentry] trying to replace inode with {:?}", self.name());
        }
        *lazy = None;
        slot.replace(inode);
        self.inner
            .state
            .store(DentryState::USED as u8, Ordering::Release);
    }
    fn clear_inode(&self) {
        log::debug!("dentry: {} clear inode", self.path());
        let mut lazy = self.lazy_inode.lock();
        let mut slot = self.inner.inode.lock();
        *lazy = None;
        slot.take();
        self.inner
            .state
            .store(DentryState::NEGATIVE as u8, Ordering::Release);
    }
    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        if let Some(child) = self.inner.children.rlock().get(name).cloned() {
            return Some(child);
        }
        let dirent = self.dir_snapshot.rlock().get(name).copied().flatten()?;
        self.materialize_child(name, dirent)
    }
    fn ordered_children_window(&self, skip: usize, limit: usize) -> Vec<(String, Arc<dyn Dentry>)> {
        // Clone only the bounded name window, release the snapshot lock, then
        // materialize those names.  Calling get_child while holding the read
        // side would deadlock its snapshot revalidation against namespace writers.
        let names: Vec<String> = self
            .dir_snapshot
            .rlock()
            .keys()
            .filter(|name| !matches!(name.as_str(), "." | ".."))
            .skip(skip)
            .take(limit)
            .cloned()
            .collect();
        names
            .into_iter()
            .filter_map(|name| self.get_child(&name).map(|child| (name, child)))
            .collect()
    }
    fn add_child(&self, child: Arc<dyn Dentry>) {
        let name = child.name();
        // Publish the name marker first.  A concurrent get_child cannot turn a
        // marker without an inode number into a second dentry; the following
        // children insertion is the namespace publication point.
        self.dir_snapshot
            .wlock()
            .entry(name.clone())
            .or_insert(None);
        self.inner.children.wlock().insert(name, child);
    }
    fn remove_child(&self, name: &str) {
        // Retire the lazy source before removing the live child.  get_child
        // revalidates under the snapshot read lock before inserting, so it
        // cannot resurrect a name after this write lock has completed.
        self.dir_snapshot.wlock().remove(name);
        self.inner.children.wlock().remove(name);
    }
    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Self::allocate(name, parent, None)
    }
    fn open(self: Arc<Self>, flags: OpenFlags) -> Option<Arc<dyn File>> {
        if self.state() != DentryState::USED {
            log::warn!(
                "[Ext4Dentry::open] open non-used dentry: {} state={:?}",
                self.path(),
                self.state()
            );
            return None;
        }
        // Snapshot the inode into the open file description.  The pathname may be
        // unlinked or renamed immediately after this point without invalidating the fd.
        let inode = self.inode()?;
        let (readable, writable) = flags.read_write();
        Some(Arc::new(Ext4File::new(
            readable,
            writable,
            self.clone(),
            inode,
        )))
    }
    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        if self.inner.children_snapshot_loaded.load(Ordering::Acquire) {
            return Ok(self.children().into_values().collect());
        }
        let inode = self.inode().ok_or(SysError::ENOENT)?;
        // Serialize the disk snapshot and its lazy name index with namespace
        // writers.  Without this guard a lookup
        // that started just before unlink/rename could publish the removed
        // name again after the writer committed.
        let _namespace_guard = inode.inode_inner().namespace.lock();
        // 多个 miss 可能在 namespace 锁外同时看到 false；锁内二检
        // 保证只有第一个读者扫描磁盘目录。
        if self.inner.children_snapshot_loaded.load(Ordering::Acquire) {
            return Ok(self.children().into_values().collect());
        }
        let native_inode = inode
            .downcast_ref::<Ext4NativeInode>()
            .ok_or(SysError::EIO)?;

        // Read authoritative dirents once.  The old `ls()` + per-name
        // `lookup()` path rescanned all directory blocks for every child,
        // making first population O(entries * directory_blocks), effectively
        // O(n^2) for large directories.
        let snapshot = native_inode.read_dir_snapshot();
        let mut names = self.dir_snapshot.wlock();
        for (name, inode_number, file_type) in snapshot {
            if name == "." || name == ".." {
                continue;
            }
            names.insert(
                name,
                Some(LazyDirent {
                    inode_number,
                    file_type,
                }),
            );
        }
        drop(names);

        // The complete name index has been published; create/unlink/rename use
        // the same namespace lock and update both it and materialized children.
        self.inner
            .children_snapshot_loaded
            .store(true, Ordering::Release);

        // The complete snapshot is retained in dir_snapshot.  Return only
        // already materialized entries; path lookup and getdents use get_child
        // and ordered_children_window to instantiate names on demand.
        Ok(self.children().into_values().collect())
    }

    fn new_neg_dentry(self: Arc<Self>, name: &str) -> Result<Arc<dyn Dentry>, SysError> {
        let neg_dentry = Self::allocate(name, Some(self.clone()), None);
        neg_dentry.set_state(DentryState::NEGATIVE);
        Ok(neg_dentry)
    }
}
