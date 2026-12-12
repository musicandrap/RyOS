use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use crate::{
    fs::tmpfs::inode::InodeContent,
    task::{current_task, manager::TASK_MANAGER, task::RunState},
};

fn task_state_text(status: RunState) -> &'static str {
    match status {
        RunState::Running | RunState::Ready => "R (running)",
        RunState::Interruptable => "S (sleeping)",
        RunState::UnInterruptable => "D (disk sleep)",
        RunState::Stopped => "T (stopped)",
        RunState::Zombie => "Z (zombie)",
    }
}

/// /proc/[pid]/status content provider.
///
/// When `target_pid` is None, behaves as /proc/self/status (uses current_task).
/// When Some(pid), serializes that specific process's state.
pub struct Status {
    pub target_pid: Option<usize>,
}

impl Status {
    /// Create for /proc/self/status
    pub fn new() -> Self {
        Self { target_pid: None }
    }

    /// Create for /proc/[pid]/status — targets a specific process
    pub fn new_with_pid(pid: usize) -> Self {
        Self {
            target_pid: Some(pid),
        }
    }

    fn resolve_task(&self) -> Option<alloc::sync::Arc<crate::task::task::TaskBlock>> {
        match self.target_pid {
            Some(pid) => TASK_MANAGER.get_task(pid),
            None => current_task().map(|t| t.clone()),
        }
    }
}

impl Default for Status {
    fn default() -> Self {
        Self::new()
    }
}

impl InodeContent for Status {
    fn serialize(&self) -> String {
        let task = match self.resolve_task() {
            Some(t) => t,
            None => {
                return "Name:\tunknown\nState:\tR (running)\nTgid:\t0\nPid:\t0\nPPid:\t0\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nGroups:\t0\nThreads:\t1\nVmPeak:\t0 kB\nVmSize:\t0 kB\nVmRSS:\t0 kB\n".to_string();
            }
        };

        let reader = current_task();
        let pid_ns = reader.as_ref().map(|task| task.pid_namespace());
        let pid = pid_ns
            .as_ref()
            .and_then(|namespace| namespace.visible_id(task.pid()))
            .unwrap_or(0);
        let tid = pid_ns
            .as_ref()
            .and_then(|namespace| namespace.visible_id(task.tid()))
            .unwrap_or(0);
        let ppid = task
            .parent()
            .and_then(|w| w.upgrade())
            .and_then(|parent| {
                pid_ns
                    .as_ref()
                    .and_then(|namespace| namespace.visible_id(parent.pid()))
            })
            .unwrap_or(0);
        let threads = task.with_thread_group(|tg| tg.len());
        let state = task_state_text(task.get_status());

        let name = task
            .elf
            .lock()
            .as_ref()
            .and_then(|f| f.dentry())
            .map(|d| d.name().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());

        let ruid = task.ruid();
        let euid = task.euid();
        let suid = task.suid();
        let rgid = task.rgid();
        let egid = task.egid();
        let sgid = task.sgid();
        let groups = task
            .supplementary_groups()
            .into_iter()
            .map(|gid| gid.to_string())
            .collect::<Vec<_>>()
            .join(" ");

        format!(
            "Name:\t{}\nState:\t{}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nGroups:\t{}\nThreads:\t{}\nVmPeak:\t0 kB\nVmSize:\t0 kB\nVmRSS:\t0 kB\n",
            name,
            state,
            pid,
            tid,
            ppid,
            ruid,
            task.fsuid(),
            suid,
            euid,
            rgid,
            task.fsgid(),
            sgid,
            egid,
            groups,
            threads,
        )
    }
}
