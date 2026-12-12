//! Dynamic `/proc/self/task` directory.
//!
//! Numeric TID lookups are resolved on demand into `PidProcDir` entries,
//! so paths like `/proc/self/task/<tid>/comm` work without pre-populating
//! every thread directory.

use alloc::{string::ToString, sync::Arc, vec::Vec};

use crate::{
    fs::procfs::selfdir::pid_dir::PidProcDir,
    fs::vfs::{Dentry, DentryInner},
    syscall::SysError,
    task::{current_task, manager::TASK_MANAGER},
};

pub struct TaskDir {
    inner: DentryInner,
}

impl TaskDir {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }
}

impl Dentry for TaskDir {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        crate::fs::tmpfs::dentry::TmpDentry::new(name, parent)
    }

    fn open(
        self: Arc<Self>,
        _flags: crate::fs::OpenFlags,
    ) -> Option<Arc<dyn crate::fs::vfs::File>> {
        Some(crate::fs::tmpfs::file::TmpFile::new_arc(self))
    }

    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        let Some(caller) = current_task() else {
            return Ok(Vec::new());
        };
        let namespace = caller.pid_namespace();
        let process = caller.pid();
        Ok(TASK_MANAGER
            .tasks_group()
            .into_iter()
            .filter(|task| task.pid() == process)
            .filter_map(|task| {
                namespace
                    .visible_id(task.tid())
                    .map(|tid| PidProcDir::new_dir(&tid.to_string(), task.tid()))
            })
            .collect())
    }

    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        let visible_tid = parse_tid(name)?;
        // Resolve namespace-local TID and keep foreign process threads out of
        // this process's dynamic `self/task` directory.
        let caller = current_task()?;
        let tid = caller.resolve_namespace_pid(visible_tid)?;
        let target = TASK_MANAGER.get_task(tid)?;
        if target.pid() != caller.pid() {
            return None;
        }
        // Dynamic task directories need a directory inode so path walking can
        // continue into `/proc/self/task/<tid>/comm`.
        // TID spellings are PID-namespace relative, while this dentry object
        // is shared.  Do not cache one namespace's numeric alias globally.
        Some(PidProcDir::new_dir(name, tid))
    }
}

fn parse_tid(name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    if name.len() > 1 && name.starts_with('0') {
        return None;
    }

    let mut result = 0usize;
    for byte in name.bytes() {
        if !byte.is_ascii_digit() {
            return None;
        }
        result = result
            .checked_mul(10)?
            .checked_add((byte - b'0') as usize)?;
    }
    Some(result)
}
