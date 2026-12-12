use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
};

use crate::{
    fs::tmpfs::inode::InodeContent,
    syscall::misc::task_comm_string,
    task::{current_task, manager::TASK_MANAGER},
};

/// /proc/self/comm and /proc/[pid]/comm content provider.
pub struct Comm {
    pub target_pid: Option<usize>,
}

impl Comm {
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
            None => current_task().map(|task| task.clone()),
        }
    }
}

impl Default for Comm {
    fn default() -> Self {
        Self::new()
    }
}

impl InodeContent for Comm {
    fn serialize(&self) -> String {
        self.resolve_task()
            .map(|task| format!("{}\n", task_comm_string(&task)))
            .unwrap_or_else(|| "unknown\n".to_string())
    }
}
