//! 控制台两端：键盘标准输入 (Stdin) 与终端标准输出 (Stdout)。
use alloc::boxed::Box;
use async_trait::async_trait;
use hal::console::console_getchar;

use crate::fs::vfs::File;
use crate::syscall::SysError;
use crate::task::suspend_current_and_run_next;

/// fd 0：从控制台读取按键。
pub struct Stdin;
/// fd 1：向控制台输出文本。
pub struct Stdout;

#[async_trait]
impl File for Stdin {
    fn file_inner(&self) -> &super::vfs::FileShared {
        panic!("[Stdin]: dont support get inner")
    }

    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        false
    }

    async fn read(&self, out_buf: &mut [u8]) -> Result<usize, SysError> {
        // 反复探测控制台；尚无按键 (返回 0) 时让出 CPU，待重新调度再试。
        let scancode = loop {
            let probed = console_getchar();
            if probed != 0 {
                break probed;
            }
            suspend_current_and_run_next();
        };
        // 取低 8 位作为一个字节写回用户缓冲；volatile 防止编译器把这次写优化掉。
        unsafe {
            out_buf.as_mut_ptr().write_volatile(scancode as u8);
        }
        Ok(1)
    }

    async fn write(&self, _user_buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EBADF)
    }
}

#[async_trait]
impl File for Stdout {
    fn file_inner(&self) -> &super::vfs::FileShared {
        panic!("[Stdout]: dont support get inner")
    }

    fn readable(&self) -> bool {
        false
    }

    fn writable(&self) -> bool {
        true
    }

    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EBADF)
    }

    async fn write(&self, src_buf: &[u8]) -> Result<usize, SysError> {
        hal::console::console_write_bytes(src_buf);
        Ok(src_buf.len())
    }
}
