//! /proc/sys/kernel 目录中各只读/可调项的内容生成。
//!
//! 包含两个节点：
//!   - pid_max：系统可分配的最大 PID；
//!   - tainted：内核污染标志，本实现恒为未污染。

use alloc::{format, string::ToString};

use crate::{
    fs::tmpfs::inode::InodeContent,
    syscall::SysError,
    task::{pid_max, set_pid_max},
};

/// 对应 /proc/sys/kernel/tainted。当前内核不追踪污染，恒输出 "0"。
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/fs/procfs/sys/kernel.rs
pub struct Tainted;

impl Tainted {
    pub const fn new() -> Self {
        Self {}
    }
}

impl InodeContent for Tainted {
    fn serialize(&self) -> alloc::string::String {
        "0".to_string()
    }
}

/// 对应 /proc/sys/kernel/pid_max；读写直接连接任务分配器的权威上限。
pub struct PidMax;

impl PidMax {
    pub fn new() -> Self {
        Self
    }
}

impl InodeContent for PidMax {
    fn serialize(&self) -> alloc::string::String {
        format!("{}\n", pid_max())
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        if offset != 0 {
            return Err(SysError::EINVAL);
        }
        let text = core::str::from_utf8(buf).map_err(|_| SysError::EINVAL)?;
        let value = text.trim().parse::<usize>().map_err(|_| SysError::EINVAL)?;
        set_pid_max(value)?;
        Ok(buf.len())
    }

    fn writable(&self) -> bool {
        true
    }
}
