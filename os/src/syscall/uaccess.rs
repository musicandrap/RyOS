//! 系统调用层的用户态内存 / 文件描述符收敛工具。
//!
//! 绝大多数 handler 都在重复同一套样板：先 `current_task()` 取当前任务、
//! 锁住其地址空间，再用 `UserMutPtr/UserMutSlice` 探测某段用户内存可读/可写，
//! 失败时映射为 `EFAULT`；访问 fd 时则是 `with_fd_table → get_file → downcast`。
//!
//! 这里把这几步收敛成一组短小的自由函数，让各 handler 主体只关心业务，
//! 既消除样板、又把“探测 + errno 映射”的策略集中到唯一一处。
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::fs::vfs::File;
use crate::mm::{ReadProbe, UserArrPtr, UserMutPtr, UserMutSlice, UserScalarPtr, WriteProbe};
use crate::task::current_task;

use super::SysError;

/// 「用户可控大小的内核中转缓冲」统一的单块上限：1 MiB。
///
/// 凡是 syscall 需要在内核侧开一段缓冲、而其大小由用户请求（read/write 的 count、
/// sendfile/splice/copy_file_range 的传输量等）决定的，都不得按用户请求一次性分配——
/// 否则用户递一个 128 MiB 就能让内核堆 `alloc` 失败并触发 `alloc_error_handler` panic
/// 崩内核。改为「固定小缓冲 + 分块循环」，单块封顶在此常量，内存占用与用户请求脱钩。
pub const MAX_KERNEL_XFER_CHUNK: usize = 1 << 20;

/// 可失败地分配一段【清零】的内核字节缓冲：分配不出时返回 `ENOMEM` 而非 panic。
///
/// 用 `Vec::try_reserve_exact` 走 fallible 路径拿容量，成功后再 `resize` 填零（此时容量已够，
/// `resize` 不会再触发可能 panic 的隐式扩容）。这样任何「大小源自用户」的内核缓冲分配失败都
/// 沿正常 errno 通道回到用户态，绝不再经由全局 `handle_alloc_error` 崩机。
pub fn try_kernel_bytes(len: usize) -> Result<Vec<u8>, SysError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| SysError::ENOMEM)?;
    buf.resize(len, 0);
    Ok(buf)
}

/// 取得当前任务地址空间的写探测句柄；`uaddr` 不可写时给出 `EFAULT`。
///
/// 句柄本身不持有地址空间锁，可在锁释放后继续使用（与逐处手写的
/// `ensure_write(&mut vm).ok_or(EFAULT)?` 行为一致），故可先探测、后落值，
/// 用于需要保持“先校验可写、再计算”错误优先级的场景。
#[inline]
pub fn writer<T>(uaddr: usize) -> Result<UserScalarPtr<T, WriteProbe>, SysError> {
    let task = current_task().unwrap();
    let vm_space = task.get_vm_space();
    UserMutPtr::<T>::new(uaddr as *mut T)
        .ensure_write_with_lock(&vm_space)
        .ok_or(SysError::EFAULT)
}

/// 取得当前任务地址空间的读探测句柄；`uaddr` 不可读时给出 `EFAULT`。
#[inline]
pub fn reader<T>(uaddr: usize) -> Result<UserScalarPtr<T, ReadProbe>, SysError> {
    let task = current_task().unwrap();
    let vm_space = task.get_vm_space();
    UserMutPtr::<T>::new(uaddr as *const T)
        .ensure_read_with_lock(&vm_space)
        .ok_or(SysError::EFAULT)
}

/// 从用户地址按值读出一个 `T` 的副本（等价于“探测可读 + 拷出”）。
#[inline]
pub fn read_val<T: Copy>(uaddr: usize) -> Result<T, SysError> {
    Ok(*reader::<T>(uaddr)?.to_ref())
}

/// 把 `val` 落到用户地址（等价于“探测可写 + 写入”）。
#[inline]
pub fn write_val<T>(uaddr: usize, val: T) -> Result<(), SysError> {
    writer::<T>(uaddr)?.write(val);
    Ok(())
}

/// 仅校验 `uaddr` 处的一个 `T` 可读，不取值（用于纯 `EFAULT` 探测）。
#[inline]
pub fn probe_read<T>(uaddr: usize) -> Result<(), SysError> {
    reader::<T>(uaddr).map(|_| ())
}

/// 取得当前任务地址空间下、长度为 `len` 的可写数组句柄。
#[inline]
pub fn writer_slice<T>(uaddr: usize, len: usize) -> Result<UserArrPtr<T, WriteProbe>, SysError> {
    let task = current_task().unwrap();
    let vm_space = task.get_vm_space();
    UserMutSlice::<T>::new(uaddr as *mut T, len)
        .ensure_write_with_lock(&vm_space)
        .ok_or(SysError::EFAULT)
}

/// 取得当前任务地址空间下、长度为 `len` 的可读数组句柄。
#[inline]
pub fn reader_slice<T>(uaddr: usize, len: usize) -> Result<UserArrPtr<T, ReadProbe>, SysError> {
    let task = current_task().unwrap();
    let vm_space = task.get_vm_space();
    UserMutSlice::<T>::new(uaddr as *const T, len)
        .ensure_read_with_lock(&vm_space)
        .ok_or(SysError::EFAULT)
}

/// 按 fd 取出文件对象（沿用 fd 表自身的错误码）。
#[inline]
pub fn fd_file(fd: usize) -> Result<Arc<dyn File>, SysError> {
    current_task()
        .unwrap()
        .with_fd_table(|table| table.get_file(fd))
}

/// 按 fd 取出文件并向下转型为具体类型；对象类型不符等同无效 fd。
#[inline]
pub fn fd_downcast<T: File>(fd: usize) -> Result<Arc<T>, SysError> {
    fd_file(fd)?
        .downcast_arc::<T>()
        .map_err(|_| SysError::EBADF)
}
