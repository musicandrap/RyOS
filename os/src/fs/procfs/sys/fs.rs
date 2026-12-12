//! /proc/sys/fs 目录中与文件系统相关的可调节参数。
//!
//! 目前仅实现 pipe-max-size：内核为单个管道缓冲区允许的字节上限。

use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::string::ToString;

use crate::{
    config::PAGE_SIZE,
    fs::tmpfs::inode::InodeContent,
    syscall::{SysError, PIPE_BUF_LEN},
};

/// pipe-max-size 设值时允许的最小字节数：不得低于一个物理页。
const PIPE_MAX_SIZE_FLOOR: usize = PAGE_SIZE;

/// 暴露为 /proc/sys/fs/pipe-max-size 的节点，内部用原子量保存当前上限。
pub struct PipeMaxSize {
    pipe_max_size: AtomicUsize,
}

impl PipeMaxSize {
    /// 以编译期约定的默认管道容量初始化。
    pub fn new() -> Self {
        Self {
            pipe_max_size: AtomicUsize::new(PIPE_BUF_LEN),
        }
    }

    /// 读出当前生效的管道上限。
    pub fn get(&self) -> usize {
        self.pipe_max_size.load(Ordering::Relaxed)
    }

    /// 写入新的管道上限；过小的请求会被抬到页大小的下限。
    pub fn set(&self, size: usize) {
        let effective = if size < PIPE_MAX_SIZE_FLOOR {
            PIPE_MAX_SIZE_FLOOR
        } else {
            size
        };
        self.pipe_max_size.store(effective, Ordering::Relaxed);
    }
}

impl InodeContent for PipeMaxSize {
    fn serialize(&self) -> alloc::string::String {
        // 文件内容即十进制的上限数值
        alloc::format!("{}\n", self.get())
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        if offset != 0 {
            return Err(SysError::EINVAL);
        }
        let text = core::str::from_utf8(buf).map_err(|_| SysError::EINVAL)?;
        let value = text.trim().parse::<usize>().map_err(|_| SysError::EINVAL)?;
        if value < PIPE_MAX_SIZE_FLOOR {
            return Err(SysError::EINVAL);
        }
        self.set(value);
        Ok(buf.len())
    }

    fn writable(&self) -> bool {
        true
    }
}
