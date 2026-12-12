use alloc::{string::String, sync::Arc};

use crate::{
    fs::tmpfs::inode::InodeContent,
    task::{current_task, manager::TASK_MANAGER},
};

/// `/proc/self/cmdline` and `/proc/<pid>/cmdline` content provider.
pub struct Cmdline {
    target_pid: Option<usize>,
}

impl Cmdline {
    pub fn new() -> Self {
        Self { target_pid: None }
    }

    pub fn new_with_pid(pid: usize) -> Self {
        Self {
            target_pid: Some(pid),
        }
    }

    fn resolve_task(&self) -> Option<Arc<crate::task::task::TaskBlock>> {
        match self.target_pid {
            Some(pid) => TASK_MANAGER.get_task(pid),
            None => current_task().cloned(),
        }
    }
}

impl InodeContent for Cmdline {
    fn serialize(&self) -> String {
        let bytes = self
            .resolve_task()
            .map(|task| task.cmdline_snapshot())
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}
