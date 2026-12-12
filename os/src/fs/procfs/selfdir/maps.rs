use alloc::string::String;

use crate::{fs::tmpfs::inode::InodeContent, task::current_task};

pub struct Maps;

impl InodeContent for Maps {
    fn serialize(&self) -> String {
        // ★[onsite·T2] 输出当前进程地址空间的【真实 VMA 区间】(替代原 4 行硬编码假桩),
        //   由 UserAddrSpace::maps_string() 遍历生成,格式对齐 Linux /proc/[pid]/maps。
        //   pmap / top 完整字段 / backtrace / gdb 内存自省均依赖此。
        match current_task() {
            Some(t) => t.get_vm_space().lock().maps_string(),
            None => String::new(),
        }
    }
}
