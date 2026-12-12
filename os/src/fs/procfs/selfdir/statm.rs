use alloc::{format, string::String};

use crate::{fs::tmpfs::inode::InodeContent, task::current_task};

pub struct Statm;

impl InodeContent for Statm {
    fn serialize(&self) -> String {
        let threads = current_task()
            .map(|t| t.with_thread_group(|tg| tg.len()))
            .unwrap_or(1);
        // 字段：size resident shared text lib data dt（单位：页）
        // 先给稳定可解析值，后续再细化到真实 VM 统计。
        format!(
            "{} {} {} {} {} {} {}\n",
            1024 + threads,
            256,
            0,
            64,
            0,
            128,
            0
        )
    }
}
