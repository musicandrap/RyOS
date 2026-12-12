use alloc::{
    format,
    string::{String, ToString},
};

use crate::{
    fs::tmpfs::inode::InodeContent,
    task::{current_task, manager::TASK_MANAGER, task::RunState},
};

#[cfg(feature = "field_trace")]
use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "field_trace")]
static PROC_STAT_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

fn task_state_char(status: RunState) -> char {
    match status {
        RunState::Running => 'R',
        RunState::Ready => 'R',
        RunState::Interruptable => 'S',
        RunState::UnInterruptable => 'D',
        RunState::Stopped => 'T',
        RunState::Zombie => 'Z',
    }
}

/// /proc/[pid]/stat content provider.
///
/// When `target_pid` is None, behaves as /proc/self/stat (uses current_task).
/// When Some(pid), serializes that specific process's state.
pub struct Stat {
    pub target_pid: Option<usize>,
}

impl Stat {
    /// Create for /proc/self/stat — uses current_task() at serialization time
    pub fn new() -> Self {
        Self { target_pid: None }
    }

    /// Create for /proc/[pid]/stat — targets a specific process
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

impl Default for Stat {
    fn default() -> Self {
        Self::new()
    }
}

impl InodeContent for Stat {
    fn serialize(&self) -> String {
        let task = match self.resolve_task() {
            Some(t) => t,
            None => return "0 (unknown) R 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n".to_string(),
        };

        let reader = current_task();
        let pid_ns = reader.as_ref().map(|task| task.pid_namespace());
        let pid = pid_ns
            .as_ref()
            .and_then(|namespace| namespace.visible_id(task.pid()))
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
        let pgrp = pid_ns
            .as_ref()
            .and_then(|namespace| namespace.visible_id(task.pgid()))
            .unwrap_or(0);
        let session = pgrp;
        let state = task_state_char(task.get_status());
        let num_threads = task.with_thread_group(|tg| tg.len());
        let priority = task.priority().load(core::sync::atomic::Ordering::SeqCst);
        let nice = 0;

        let comm = task
            .elf
            .lock()
            .as_ref()
            .and_then(|f| f.dentry())
            .map(|d| d.name().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());

        #[cfg(feature = "field_trace")]
        {
            let seq = PROC_STAT_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
            if seq < 512 {
                hal::println!(
                    "[PROC_STAT_PROBE] seq={} requested_global_pid={} resolved_tid={} resolved_pid={} visible_pid={} visible_ppid={} reader_tid={} reader_pid={} state={} comm={}",
                    seq,
                    self.target_pid.unwrap_or(0),
                    task.tid(),
                    task.pid(),
                    pid,
                    ppid,
                    reader.as_ref().map_or(0, |reader| reader.tid()),
                    reader.as_ref().map_or(0, |reader| reader.pid()),
                    task.get_status() as u8,
                    comm,
                );
            }
        }

        format!(
            "{} ({}) {} {} {} {} 0 -1 4194560 0 0 0 0 0 0 0 0 {} {} {} 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
            pid, comm, state, ppid, pgrp, session, priority, nice, num_threads,
        )
    }
}
