//! Custom root dentry for /proc filesystem.
//!
//! Overrides get_child() so numeric-PID names dynamically resolve
//! into PidProcDir entries on first access.

use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;

#[cfg(feature = "field_trace")]
use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "field_trace")]
static PROC_ENUM_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static PROC_LOOKUP_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

use crate::{
    fs::procfs::selfdir::pid_dir::PidProcDir,
    fs::vfs::{Dentry, DentryInner},
    syscall::SysError,
};

/// Custom root dentry for `/proc`.
/// Has its own DentryInner so init_procfs() can add static children normally.
/// Overrides get_child() to inject PidProcDir for numeric-PID lookups.
pub struct ProcRootDentry {
    inner: DentryInner,
}

impl ProcRootDentry {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Self {
        Self {
            inner: DentryInner::new(name, parent),
        }
    }

    pub fn inner_mut(&mut self) -> &mut DentryInner {
        &mut self.inner
    }
}

impl Dentry for ProcRootDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        // Create plain TmpDentry for non-root children
        crate::fs::tmpfs::dentry::TmpDentry::new(name, parent)
    }

    fn open(
        self: Arc<Self>,
        _flags: crate::fs::OpenFlags,
    ) -> Option<Arc<dyn crate::fs::vfs::File>> {
        // /proc 根目录需可作为目录打开：busybox ps 等会 open 后 readdir。
        Some(crate::fs::tmpfs::file::TmpFile::new_arc(self.clone()))
    }

    /// ★[onsite·procfs·W7] readdir(/proc) 枚举:静态子项 + 每个进程 leader 的 /proc/<pid> 目录。
    ///   原用默认实现直接返回 ENOTDIR → ps/top/pgrep 枚举到 0 进程。PID 目录必须用 new_dir
    ///   (带 DIR inode),否则 getdents 因 inode=None 静默跳过(见 syscall/fs.rs getdents)。
    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        let mut children: Vec<Arc<dyn Dentry>> = Vec::new();
        let mut seen: alloc::collections::BTreeSet<alloc::string::String> =
            alloc::collections::BTreeSet::new();
        // 静态子项(self/meminfo/mounts/cpuinfo/stat/uptime/...):init_procfs 已注册进 inner.children。
        // Numeric entries are only a path-lookup cache.  Do not enumerate a
        // stale exited PID (or a non-leader TID) merely because it was looked
        // up before; the live leader snapshot below is authoritative for
        // getdents(/proc).
        for (name, child) in self.inner.children.rlock().iter() {
            if parse_pid(name).is_some() {
                continue;
            }
            seen.insert(name.clone());
            children.push(child.clone());
        }
        // 动态注入每个进程 leader 的 PID 目录(带 inode);dedup 避免与 get_child 已缓存项重复。
        let caller = crate::task::current_task();
        let pid_ns = caller.as_ref().map(|task| task.pid_namespace());
        for task in crate::task::manager::TASK_MANAGER.tasks_group() {
            if task.is_leader() {
                let Some(visible_pid) = pid_ns
                    .as_ref()
                    .and_then(|namespace| namespace.visible_id(task.pid()))
                else {
                    continue;
                };
                let name = visible_pid.to_string();
                #[cfg(feature = "field_trace")]
                {
                    let seq = PROC_ENUM_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
                    if seq < 512 {
                        hal::println!(
                            "[PROC_ENUM_PROBE] seq={} reader_tid={} reader_pid={} target_tid={} target_pid={} visible_pid={} leader={} state={} name={}",
                            seq,
                            caller.as_ref().map_or(0, |reader| reader.tid()),
                            caller.as_ref().map_or(0, |reader| reader.pid()),
                            task.tid(),
                            task.pid(),
                            visible_pid,
                            task.is_leader(),
                            task.get_status() as u8,
                            name,
                        );
                    }
                }
                if seen.insert(name.clone()) {
                    // Numeric dentries are deliberately rebuilt because the
                    // same spelling resolves differently in each PID ns.
                    if let Some(child) = self.get_child(&name) {
                        children.push(child);
                    }
                }
            }
        }
        Ok(children)
    }

    /// KEY OVERRIDE: numeric names → create PidProcDir on-the-fly
    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        // Static names are global; numeric names are resolved in the caller's
        // PID namespace and therefore must never use the global child cache.
        let parsed_pid = parse_pid(name);
        if parsed_pid.is_none() {
            return self.inner.children.rlock().get(name).cloned();
        }

        if let Some(pid) = parsed_pid {
            // A numeric spelling alone is not a proc entry. Resolve it and
            // validate leader lifetime before allocating the candidate.
            let caller = crate::task::current_task()?;
            let global_pid = caller.resolve_namespace_pid(pid)?;
            let target = crate::task::manager::TASK_MANAGER.get_task(global_pid)?;
            #[cfg(feature = "field_trace")]
            {
                let seq = PROC_LOOKUP_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
                if seq < 512 {
                    hal::println!(
                        "[PROC_LOOKUP_PROBE] seq={} reader_tid={} reader_pid={} name={} namespace_pid={} global_pid={} target_tid={} target_pid={} leader={} state={}",
                        seq,
                        caller.tid(),
                        caller.pid(),
                        name,
                        pid,
                        global_pid,
                        target.tid(),
                        target.pid(),
                        target.is_leader(),
                        target.get_status() as u8,
                    );
                }
            }
            if !target.is_leader() {
                return None;
            }
            // ★[onsite·procfs·W7] 用 new_dir(带 DIR inode),使 walk 到 /proc/<pid>/stat 通过 inode 检查
            //   (原 PidProcDir::new 无 inode → 路径解析在 inode 检查处 ENOENT)。
            // Numeric names are namespace-relative.  The proc root dentry is
            // shared by all tasks, so caching `/proc/1` here would let the
            // first PID namespace poison the spelling for every other one.
            // Return a connected-on-demand directory carrying the resolved
            // global identity instead; its contents translate back through
            // the reader's PID namespace.
            return Some(PidProcDir::new_dir(name, global_pid));
        }

        None
    }
}

fn parse_pid(name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    if name.len() > 1 && name.starts_with('0') {
        return None;
    }
    let mut result: usize = 0;
    for c in name.bytes() {
        if !c.is_ascii_digit() {
            return None;
        }
        result = result * 10 + (c - b'0') as usize;
    }
    Some(result)
}
