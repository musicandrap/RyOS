//! Per-process namespace state that is actually consumed by pathname lookup.
//!
//! Mount namespaces are copy-on-write snapshots: ordinary fork/clone shares
//! the same object, while `CLONE_NEWNS`/`unshare(CLONE_NEWNS)` clone the table.
//! Detached mount fds are deliberately not stored here until `move_mount`
//! commits them, so closing an uncommitted fd has no namespace side effect.

use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use crate::fs::vfs::Dentry;

static NEXT_MOUNT_ID: AtomicU64 = AtomicU64::new(2);
static NEXT_NAMESPACE_ID: AtomicU64 = AtomicU64::new(2);

/// Registration, task-table publication and namespace-init death form one
/// global lifecycle transaction.  Fork and namespace-init exit are rare; a
/// single lock is preferable to acquiring an ancestor chain in inconsistent
/// orders and closes the otherwise fatal "registered after kill snapshot"
/// window for nested PID namespaces as well.
static PID_NAMESPACE_LIFECYCLE_LOCK: crate::sync::mutex::SpinSmpLock<()> =
    crate::sync::mutex::SpinSmpLock::new(());

/// Stable identity shared by every task which observes the same namespace.
///
/// Namespace equality must never be inferred from a task or PID: `setns()`
/// can make unrelated processes share an object and a namespace can outlive
/// the process which created it.  The identity is therefore allocated once
/// and carried by the namespace object itself.
#[derive(Debug)]
pub struct NamespaceIdentity {
    id: u64,
}

impl NamespaceIdentity {
    fn root() -> Self {
        Self { id: 1 }
    }

    fn child() -> Self {
        Self {
            id: NEXT_NAMESPACE_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }
}

macro_rules! simple_namespace {
    ($name:ident) => {
        #[derive(Debug)]
        pub struct $name {
            identity: NamespaceIdentity,
        }

        impl $name {
            pub fn root() -> Arc<Self> {
                Arc::new(Self {
                    identity: NamespaceIdentity::root(),
                })
            }

            pub fn child() -> Arc<Self> {
                Arc::new(Self {
                    identity: NamespaceIdentity::child(),
                })
            }

            pub fn id(&self) -> u64 {
                self.identity.id()
            }
        }
    };
}

simple_namespace!(IpcNamespace);
simple_namespace!(NetworkNamespace);

impl Drop for IpcNamespace {
    fn drop(&mut self) {
        // Named IPC registries must not retain an unreachable namespace until
        // reboot. Open descriptors/SHM attachments keep object storage alive,
        // while names and numeric IDs disappear with the namespace.
        crate::syscall::io::ipc_namespace_exit(self.id());
        crate::ipc::sysv::ipc_namespace_exit(self.id());
    }
}

/// User namespaces form an ownership hierarchy.  RyOS deliberately keeps
/// credentials as kernel uid/gid values until uid_map/gid_map proc files are
/// implemented; nevertheless capability ownership and setns ancestry are
/// represented by a real, reference-counted namespace object rather than a
/// successful no-op.
#[derive(Debug)]
pub struct UserNamespace {
    identity: NamespaceIdentity,
    parent: Option<Arc<UserNamespace>>,
    owner_uid: u32,
}

impl UserNamespace {
    pub fn root() -> Arc<Self> {
        Arc::new(Self {
            identity: NamespaceIdentity::root(),
            parent: None,
            owner_uid: 0,
        })
    }

    pub fn child(parent: Arc<Self>, owner_uid: u32) -> Arc<Self> {
        Arc::new(Self {
            identity: NamespaceIdentity::child(),
            parent: Some(parent),
            owner_uid,
        })
    }

    pub fn id(&self) -> u64 {
        self.identity.id()
    }

    pub fn owner_uid(&self) -> u32 {
        self.owner_uid
    }

    pub fn parent(&self) -> Option<Arc<Self>> {
        self.parent.clone()
    }
}

/// PID namespace with a namespace-local task-id allocation table.
///
/// The root namespace preserves the existing global PID ABI.  Every nested
/// namespace allocates PID 1 to its first process and monotonically allocates
/// local IDs afterwards.  Registration recurses into parents so an ancestor
/// can see descendants while a descendant cannot resolve tasks outside its
/// own namespace.
pub struct PidNamespace {
    identity: NamespaceIdentity,
    parent: Option<Arc<PidNamespace>>,
    next_pid: AtomicU64,
    /// 0 before the first child, 1 while namespace init lives, 2 after it
    /// exits. Linux refuses new children in the final state.
    init_state: AtomicU8,
    global_to_local: crate::sync::mutex::SpinNoIrqLock<BTreeMap<usize, usize>>,
    local_to_global: crate::sync::mutex::SpinNoIrqLock<BTreeMap<usize, usize>>,
}

impl PidNamespace {
    pub fn root() -> Arc<Self> {
        Arc::new(Self {
            identity: NamespaceIdentity::root(),
            parent: None,
            next_pid: AtomicU64::new(1),
            init_state: AtomicU8::new(1),
            global_to_local: crate::sync::mutex::SpinNoIrqLock::new(BTreeMap::new()),
            local_to_global: crate::sync::mutex::SpinNoIrqLock::new(BTreeMap::new()),
        })
    }

    pub fn child(parent: Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            identity: NamespaceIdentity::child(),
            parent: Some(parent),
            next_pid: AtomicU64::new(1),
            init_state: AtomicU8::new(0),
            global_to_local: crate::sync::mutex::SpinNoIrqLock::new(BTreeMap::new()),
            local_to_global: crate::sync::mutex::SpinNoIrqLock::new(BTreeMap::new()),
        })
    }

    pub fn id(&self) -> u64 {
        self.identity.id()
    }

    pub fn parent(&self) -> Option<Arc<Self>> {
        self.parent.clone()
    }

    fn register_locked(&self, global_tid: usize) -> Result<usize, crate::syscall::SysError> {
        if self.parent.is_none() {
            return Ok(global_tid);
        }
        if let Some(existing) = self.global_to_local.lock().get(&global_tid).copied() {
            return Ok(existing);
        }
        if self.init_state.load(Ordering::Acquire) == 2 {
            // Linux reports ENOMEM when forking into a PID namespace whose
            // init has exited.
            return Err(crate::syscall::SysError::ENOMEM);
        }
        let local = self.next_pid.fetch_add(1, Ordering::Relaxed) as usize;
        assert!(local != 0, "PID namespace identifier space exhausted");
        if local == 1 {
            self.init_state
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| crate::syscall::SysError::ENOMEM)?;
        }
        let previous = self.global_to_local.lock().insert(global_tid, local);
        assert!(
            previous.is_none(),
            "PID namespace duplicate global registration"
        );
        let previous = self.local_to_global.lock().insert(local, global_tid);
        assert!(
            previous.is_none(),
            "PID namespace duplicate local registration"
        );
        if let Some(parent) = &self.parent {
            if let Err(error) = parent.register_locked(global_tid) {
                self.global_to_local.lock().remove(&global_tid);
                self.local_to_global.lock().remove(&local);
                if local == 1 {
                    self.init_state.store(0, Ordering::Release);
                }
                return Err(error);
            }
        }
        Ok(local)
    }

    /// Publish a newly constructed task while the same lifecycle lock that
    /// protects init death is held.  Once `publish` returns, an exiting init's
    /// TASK_MANAGER snapshot is guaranteed to include this task; if death won
    /// first, no namespace mapping or task-table entry is created.
    pub fn register_and_publish(
        &self,
        global_tid: usize,
        publish: impl FnOnce(),
    ) -> Result<usize, crate::syscall::SysError> {
        let _lifecycle = PID_NAMESPACE_LIFECYCLE_LOCK.lock();
        let local = self.register_locked(global_tid)?;
        publish();
        Ok(local)
    }

    pub fn unregister(&self, global_tid: usize) {
        let _lifecycle = PID_NAMESPACE_LIFECYCLE_LOCK.lock();
        self.unregister_locked(global_tid);
    }

    fn unregister_locked(&self, global_tid: usize) {
        if self.parent.is_none() {
            return;
        }
        if let Some(local) = self.global_to_local.lock().remove(&global_tid) {
            self.local_to_global.lock().remove(&local);
            if local == 1 {
                self.init_state.store(2, Ordering::Release);
            }
        }
        if let Some(parent) = &self.parent {
            parent.unregister_locked(global_tid);
        }
    }

    pub fn visible_id(&self, global_tid: usize) -> Option<usize> {
        if self.parent.is_none() {
            Some(global_tid)
        } else {
            self.global_to_local.lock().get(&global_tid).copied()
        }
    }

    pub fn resolve(&self, local_tid: usize) -> Option<usize> {
        if self.parent.is_none() {
            Some(local_tid)
        } else {
            self.local_to_global.lock().get(&local_tid).copied()
        }
    }

    pub fn accepts_children(&self) -> bool {
        self.parent.is_none() || self.init_state.load(Ordering::Acquire) != 2
    }

    pub fn mark_init_exiting(&self, global_pid: usize) {
        let _lifecycle = PID_NAMESPACE_LIFECYCLE_LOCK.lock();
        if self.parent.is_some() && self.visible_id(global_pid) == Some(1) {
            self.init_state.store(2, Ordering::Release);
        }
    }
}

/// A cgroup namespace changes the visible resource-tree root; it does not
/// move a task between cgroups.  That distinction is important for accounting
/// and mirrors Linux's CLONE_NEWCGROUP semantics.
#[cfg(feature = "smp")]
pub struct CgroupNamespace {
    identity: NamespaceIdentity,
    root: Arc<crate::cgroup::Cgroup>,
}

#[cfg(feature = "smp")]
impl CgroupNamespace {
    pub fn root(root: Arc<crate::cgroup::Cgroup>) -> Arc<Self> {
        Arc::new(Self {
            identity: NamespaceIdentity::root(),
            root,
        })
    }

    pub fn child(root: Arc<crate::cgroup::Cgroup>) -> Arc<Self> {
        Arc::new(Self {
            identity: NamespaceIdentity::child(),
            root,
        })
    }

    pub fn id(&self) -> u64 {
        self.identity.id()
    }

    pub fn root_cgroup(&self) -> Arc<crate::cgroup::Cgroup> {
        self.root.clone()
    }
}

#[derive(Clone)]
pub struct NamespaceMount {
    pub id: u64,
    pub parent_id: u64,
    pub target: String,
    pub root: Arc<dyn Dentry>,
    pub fs_type: String,
    pub source: String,
    pub attr: u64,
    pub propagation: u64,
}

#[derive(Clone)]
pub struct MountNamespace {
    root: Arc<dyn Dentry>,
    root_id: u64,
    root_fs_type: String,
    root_source: String,
    root_attr: u64,
    root_propagation: u64,
    mounts: BTreeMap<String, NamespaceMount>,
}

impl MountNamespace {
    fn recompute_parent_ids(&mut self) {
        let snapshot: Vec<(String, u64)> = self
            .mounts
            .values()
            .map(|mount| (mount.target.clone(), mount.id))
            .collect();
        for mount in self.mounts.values_mut() {
            mount.parent_id = snapshot
                .iter()
                .filter(|(path, _)| mount.target.starts_with(&(path.clone() + "/")))
                .max_by_key(|(path, _)| path.len())
                .map_or(self.root_id, |(_, id)| *id);
        }
    }

    pub fn new(root: Arc<dyn Dentry>) -> Self {
        let root_fs_type = root
            .inode()
            .and_then(|inode| inode.inode_inner().super_block.clone())
            .and_then(|super_block| super_block.inner().fs_type.upgrade())
            .map_or_else(
                || "rootfs".to_string(),
                |fs_type| fs_type.name().to_string(),
            );
        Self {
            root,
            root_id: 1,
            root_fs_type,
            root_source: "rootfs".to_string(),
            root_attr: 0,
            root_propagation: 0,
            mounts: BTreeMap::new(),
        }
    }

    pub fn root(&self) -> Arc<dyn Dentry> {
        self.root.clone()
    }
    pub fn root_id(&self) -> u64 {
        self.root_id
    }

    pub fn set_root(&mut self, root: Arc<dyn Dentry>) {
        self.root = root;
    }

    pub fn exact(&self, path: &str) -> Option<&NamespaceMount> {
        self.mounts.get(path)
    }

    pub fn has_descendants(&self, path: &str) -> bool {
        let prefix = path.trim_end_matches('/').to_string() + "/";
        self.mounts
            .keys()
            .any(|candidate| candidate.starts_with(&prefix))
    }

    /// Snapshot every child mount below `path`.  Targets are rewritten to be
    /// relative to the selected tree root, which makes the result suitable
    /// for a detached recursive open_tree description.
    pub fn detached_descendants(&self, path: &str) -> Vec<NamespaceMount> {
        let prefix = if path == "/" {
            "/".to_string()
        } else {
            path.trim_end_matches('/').to_string() + "/"
        };
        let mut descendants: Vec<_> = self
            .mounts
            .values()
            .filter(|mount| mount.target.starts_with(&prefix))
            .cloned()
            .map(|mut mount| {
                mount.target = format!("/{}", mount.target[prefix.len()..].trim_start_matches('/'));
                mount
            })
            .collect();
        descendants.sort_by_key(|mount| mount.target.len());
        descendants
    }

    /// Atomically move one attached mount and its complete child topology.
    pub fn move_subtree(&mut self, source: &str, destination: &str) -> Result<(), ()> {
        if source == "/"
            || destination == "/"
            || destination == source
            || destination.starts_with(&(source.trim_end_matches('/').to_string() + "/"))
        {
            return Err(());
        }
        let source_prefix = source.trim_end_matches('/').to_string() + "/";
        let moving: Vec<String> = self
            .mounts
            .keys()
            .filter(|path| path.as_str() == source || path.starts_with(&source_prefix))
            .cloned()
            .collect();
        if moving.is_empty() {
            return Err(());
        }
        let moving_set: alloc::collections::BTreeSet<String> = moving.iter().cloned().collect();
        let destinations: Vec<String> = moving
            .iter()
            .map(|path| {
                if path == source {
                    destination.to_string()
                } else {
                    format!(
                        "{}/{}",
                        destination.trim_end_matches('/'),
                        path[source_prefix.len()..].trim_start_matches('/')
                    )
                }
            })
            .collect();
        if destinations
            .iter()
            .any(|path| self.mounts.contains_key(path) && !moving_set.contains(path))
        {
            return Err(());
        }
        let mut records = Vec::with_capacity(moving.len());
        for old in moving {
            records.push(
                self.mounts
                    .remove(&old)
                    .expect("mount subtree changed under lock"),
            );
        }
        for (mut mount, target) in records.into_iter().zip(destinations) {
            mount.target = target.clone();
            self.mounts.insert(target, mount);
        }
        self.recompute_parent_ids();
        Ok(())
    }

    /// Attach a detached mount tree as one namespace transaction.  Child IDs
    /// are regenerated because a cloned tree is a new set of mount objects.
    pub fn attach_subtree(
        &mut self,
        destination: String,
        root: Arc<dyn Dentry>,
        fs_type: String,
        source: String,
        attr: u64,
        propagation: u64,
        descendants: &[NamespaceMount],
    ) -> Result<(), ()> {
        if destination == "/" || self.mounts.contains_key(&destination) {
            return Err(());
        }
        let targets: Vec<String> = descendants
            .iter()
            .map(|mount| {
                format!(
                    "{}/{}",
                    destination.trim_end_matches('/'),
                    mount.target.trim_start_matches('/')
                )
            })
            .collect();
        if targets
            .iter()
            .any(|target| self.mounts.contains_key(target))
        {
            return Err(());
        }
        let top_id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
        self.mounts.insert(
            destination.clone(),
            NamespaceMount {
                id: top_id,
                parent_id: self.root_id,
                target: destination,
                root,
                fs_type,
                source,
                attr,
                propagation,
            },
        );
        for (template, target) in descendants.iter().zip(targets) {
            let mut mount = template.clone();
            mount.id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
            mount.target = target.clone();
            self.mounts.insert(target, mount);
        }
        self.recompute_parent_ids();
        Ok(())
    }

    pub fn set_propagation(
        &mut self,
        target: &str,
        propagation: u64,
        recursive: bool,
    ) -> Result<(), ()> {
        let prefix = target.trim_end_matches('/').to_string() + "/";
        let mut changed = false;
        if target == "/" {
            self.root_propagation = propagation;
            changed = true;
        }
        for mount in self.mounts.values_mut() {
            if mount.target == target || recursive && mount.target.starts_with(&prefix) {
                mount.propagation = propagation;
                changed = true;
            }
        }
        changed.then_some(()).ok_or(())
    }

    pub fn attr_at(&self, path: &str) -> u64 {
        self.mounts
            .values()
            .filter(|mount| path == mount.target || path.starts_with(&(mount.target.clone() + "/")))
            .max_by_key(|mount| mount.target.len())
            .map_or(self.root_attr, |mount| mount.attr)
    }

    /// Return the namespace-local ID of the mount containing `path`.
    ///
    /// Mount IDs describe namespace topology rather than filesystem inode
    /// metadata, so callers such as statx(2) must obtain them here instead of
    /// relying on an individual filesystem's Xstat implementation.
    pub fn mount_id_at(&self, path: &str) -> u64 {
        self.mounts
            .values()
            .filter(|mount| path == mount.target || path.starts_with(&(mount.target.clone() + "/")))
            .max_by_key(|mount| mount.target.len())
            .map_or(self.root_id, |mount| mount.id)
    }

    pub fn mount_by_id(&self, id: u64) -> Option<NamespaceMount> {
        if id == self.root_id {
            return Some(NamespaceMount {
                id,
                parent_id: id,
                target: "/".to_string(),
                root: self.root.clone(),
                fs_type: self.root_fs_type.clone(),
                source: self.root_source.clone(),
                attr: self.root_attr,
                propagation: self.root_propagation,
            });
        }
        self.mounts.values().find(|mount| mount.id == id).cloned()
    }

    pub fn mount_at_path(&self, path: &str) -> Option<NamespaceMount> {
        if path == "/" {
            self.mount_by_id(self.root_id)
        } else {
            self.exact(path).cloned()
        }
    }

    /// Return a stable, namespace-local mount table for procfs reporting.
    /// Filesystem-global superblock registries cannot represent bind mounts,
    /// per-task namespaces, or mounts that have been detached elsewhere.
    pub fn mount_snapshot(&self) -> Vec<NamespaceMount> {
        let mut snapshot = Vec::with_capacity(self.mounts.len() + 1);
        if let Some(root) = self.mount_by_id(self.root_id) {
            snapshot.push(root);
        }
        snapshot.extend(self.mounts.values().cloned());
        snapshot.sort_by_key(|mount| mount.id);
        snapshot
    }

    /// Resolve an absolute namespace path to the nearest mounted root and the
    /// suffix that must be walked below it.
    pub fn lookup_base(&self, absolute: &str) -> (Arc<dyn Dentry>, String) {
        let normalized = if absolute.is_empty() { "/" } else { absolute };
        let mut best: Option<(&NamespaceMount, usize)> = None;
        for (target, mount) in &self.mounts {
            let hit = normalized == target
                || normalized
                    .strip_prefix(target.as_str())
                    .is_some_and(|tail| tail.starts_with('/'));
            if hit && best.as_ref().is_none_or(|(_, len)| target.len() > *len) {
                best = Some((mount, target.len()));
            }
        }
        match best {
            Some((mount, len)) => (
                mount.root.clone(),
                normalized[len..].trim_start_matches('/').to_string(),
            ),
            None => (
                self.root.clone(),
                normalized.trim_start_matches('/').to_string(),
            ),
        }
    }

    pub fn visible_path(&self, target: &Arc<dyn Dentry>) -> Option<String> {
        fn below(root: &Arc<dyn Dentry>, target: &Arc<dyn Dentry>) -> Option<String> {
            let mut cursor = target.clone();
            let mut names = Vec::new();
            for _ in 0..4096 {
                if Arc::ptr_eq(&cursor, root) {
                    names.reverse();
                    return Some(names.join("/"));
                }
                names.push(cursor.name().to_string());
                cursor = cursor.parent()?;
            }
            None
        }
        let mut best: Option<(usize, String)> = None;
        for mount in self.mounts.values() {
            if let Some(relative) = below(&mount.root, target) {
                let path = if relative.is_empty() {
                    mount.target.clone()
                } else {
                    format!("{}/{}", mount.target.trim_end_matches('/'), relative)
                };
                if best
                    .as_ref()
                    .is_none_or(|(length, _)| mount.target.len() > *length)
                {
                    best = Some((mount.target.len(), path));
                }
            }
        }
        best.map(|(_, path)| path)
            .or_else(|| below(&self.root, target).map(|relative| format!("/{}", relative)))
    }

    pub fn attach(
        &mut self,
        target: String,
        root: Arc<dyn Dentry>,
        fs_type: String,
        source: String,
        attr: u64,
    ) -> Result<u64, ()> {
        if target == "/" || self.mounts.contains_key(&target) {
            return Err(());
        }
        let parent_id = self
            .mounts
            .values()
            .filter(|mount| target.starts_with(&(mount.target.clone() + "/")))
            .max_by_key(|mount| mount.target.len())
            .map_or(self.root_id, |mount| mount.id);
        let id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
        self.mounts.insert(
            target.clone(),
            NamespaceMount {
                id,
                parent_id,
                target,
                root,
                fs_type,
                source,
                attr,
                propagation: 0,
            },
        );
        Ok(id)
    }

    pub fn detach(&mut self, target: &str, recursive: bool) -> Result<Vec<NamespaceMount>, ()> {
        if !self.mounts.contains_key(target) {
            return Err(());
        }
        let prefix = target.to_string() + "/";
        if !recursive && self.mounts.keys().any(|path| path.starts_with(&prefix)) {
            return Err(());
        }
        let keys: Vec<String> = self
            .mounts
            .keys()
            .filter(|path| path.as_str() == target || path.starts_with(&prefix))
            .cloned()
            .collect();
        Ok(keys
            .into_iter()
            .filter_map(|path| self.mounts.remove(&path))
            .collect())
    }

    pub fn set_attr(
        &mut self,
        target: &str,
        set: u64,
        clear: u64,
        recursive: bool,
    ) -> Result<(), ()> {
        let prefix = target.to_string() + "/";
        let mut changed = target == "/";
        if target == "/" {
            self.root_attr = (self.root_attr | set) & !clear;
        }
        for mount in self.mounts.values_mut() {
            if mount.target == target
                || recursive && (target == "/" || mount.target.starts_with(&prefix))
            {
                mount.attr = (mount.attr | set) & !clear;
                changed = true;
            }
        }
        if changed {
            Ok(())
        } else {
            Err(())
        }
    }

    pub fn ordered_ids_after(&self, after: u64, reverse: bool) -> Vec<u64> {
        let mut ids = alloc::vec![self.root_id];
        ids.extend(self.mounts.values().map(|mount| mount.id));
        ids.sort_unstable();
        if reverse {
            ids.reverse();
            ids.into_iter()
                .filter(|id| *id < after || after == 0)
                .collect()
        } else {
            ids.into_iter().filter(|id| *id > after).collect()
        }
    }

    pub fn pivot(&mut self, new_root_path: &str, put_old_path: &str) -> Result<(), ()> {
        let new_root = self.mounts.remove(new_root_path).ok_or(())?;
        if !put_old_path.starts_with(&(new_root_path.to_string() + "/")) {
            return Err(());
        }
        let old_root = core::mem::replace(&mut self.root, new_root.root);
        let old_root_id = self.root_id;
        let old_root_fs_type = core::mem::replace(&mut self.root_fs_type, new_root.fs_type);
        let old_root_source = core::mem::replace(&mut self.root_source, new_root.source);
        let old_root_attr = core::mem::replace(&mut self.root_attr, new_root.attr);
        let old_root_propagation =
            core::mem::replace(&mut self.root_propagation, new_root.propagation);
        self.root_id = new_root.id;
        let relative_old = format!(
            "/{}",
            put_old_path[new_root_path.len()..].trim_start_matches('/')
        );
        let old_mounts = core::mem::take(&mut self.mounts);
        for (_, mut mount) in old_mounts {
            if mount.target.starts_with(&(new_root_path.to_string() + "/")) {
                mount.target = format!(
                    "/{}",
                    mount.target[new_root_path.len()..].trim_start_matches('/')
                );
            } else {
                mount.target = format!("{}{}", relative_old.trim_end_matches('/'), mount.target);
            }
            self.mounts.insert(mount.target.clone(), mount);
        }
        self.mounts.insert(
            relative_old.clone(),
            NamespaceMount {
                id: old_root_id,
                parent_id: self.root_id,
                target: relative_old,
                root: old_root,
                fs_type: old_root_fs_type,
                source: old_root_source,
                attr: old_root_attr,
                propagation: old_root_propagation,
            },
        );
        self.recompute_parent_ids();
        Ok(())
    }
}
