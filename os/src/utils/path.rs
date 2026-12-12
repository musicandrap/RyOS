//! 路径处理相关的辅助工具集

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use hal::{
    addr::VirtAddr,
    constant::{Constant, ConstantsHal},
};
use log::{info, warn};

use crate::mm::UserMutPtr;
use crate::processor::context::SumGuard;
use crate::sync::mutex::{spin_rw_mutex::RwSpinLock, MutexSupport};
use crate::syscall::SysError;
use crate::utils::string;

use super::c_str_to_string;

/// 把用户态传入的字符串转换为路径字符串
pub fn user_path_to_string(
    cpath: UserMutPtr<u8>,
    vm: &mut crate::mm::vm::UserAddrSpace,
) -> Result<String, SysError> {
    if cpath.is_null() {
        return Err(SysError::EINVAL);
    }
    let raw_bytes = cpath.cstr_slice(vm)?;
    let decoded = raw_bytes.to_str().map_err(|_| SysError::EINVAL)?;
    // ★[LTP lstat02/stat03/chdir04] 任一路径分量 >NAME_MAX(255) → ENAMETOOLONG(Linux 语义)。
    //   cstr_slice 上限抬到 PATH_MAX 后,256~4095 的单分量不再被总长上限拦下,此处统一按分量兜底,
    //   使所有走 user_path_to_string 的 fs syscall(at_helper/statfs/truncate/chdir/rename/readlink…)
    //   都对超长分量返回 ENAMETOOLONG,不误伤合法(分量<=255)路径。
    if decoded.split('/').any(|comp| comp.len() > 255) {
        return Err(SysError::ENAMETOOLONG);
    }
    Ok(decoded.to_string())
}

/// Scan a userspace pathname without retaining the address-space lock across
/// pages or allocating in the lock.  PATH_MAX includes the terminating NUL:
/// 4095 non-NUL bytes are accepted, while a 4096th byte is ENAMETOOLONG.
fn locked_path_len(
    vm: &RwSpinLock<crate::mm::vm::UserAddrSpace, impl MutexSupport>,
    start: usize,
) -> Result<usize, SysError> {
    const PATH_MAX: usize = 4096;
    let mut cursor = start;
    let mut length = 0usize;
    loop {
        let page_left = Constant::PAGE_SIZE - (cursor & (Constant::PAGE_SIZE - 1));
        let remaining = PATH_MAX
            .checked_sub(length)
            .filter(|&left| left != 0)
            .ok_or(SysError::ENAMETOOLONG)?;
        let scan_len = page_left.min(remaining);
        let nul = crate::mm::vm::UserAddrSpace::with_readable_user_range(
            vm,
            VirtAddr(cursor),
            scan_len,
            |kernel_src| unsafe {
                core::slice::from_raw_parts(kernel_src, scan_len)
                    .iter()
                    .position(|&byte| byte == 0)
            },
        )
        .map_err(|_| SysError::EFAULT)?;
        if let Some(in_page) = nul {
            return length.checked_add(in_page).ok_or(SysError::ENAMETOOLONG);
        }
        length = length.checked_add(scan_len).ok_or(SysError::ENAMETOOLONG)?;
        if length >= PATH_MAX {
            return Err(SysError::ENAMETOOLONG);
        }
        cursor = cursor.checked_add(scan_len).ok_or(SysError::EFAULT)?;
    }
}

/// Copy a previously measured pathname into kernel-owned storage.  Every raw
/// user dereference remains inside a short read-side vm critical section; a
/// concurrent munmap/exec cannot invalidate the source while it is copied.
fn locked_path_copy(
    vm: &RwSpinLock<crate::mm::vm::UserAddrSpace, impl MutexSupport>,
    start: usize,
    output: &mut [u8],
) -> Result<(), SysError> {
    let mut copied = 0usize;
    while copied < output.len() {
        let src = start.checked_add(copied).ok_or(SysError::EFAULT)?;
        let page_left = Constant::PAGE_SIZE - (src & (Constant::PAGE_SIZE - 1));
        let take = page_left.min(output.len() - copied);
        crate::mm::vm::UserAddrSpace::with_readable_user_range(
            vm,
            VirtAddr(src),
            take,
            |kernel_src| unsafe {
                core::ptr::copy_nonoverlapping(kernel_src, output.as_mut_ptr().add(copied), take);
            },
        )
        .map_err(|_| SysError::EFAULT)?;
        copied += take;
    }
    Ok(())
}

/// Read a pathname through the per-mm reader/writer lock.  Resident pathname
/// pages therefore let unrelated filesystem syscalls in the same process copy
/// concurrently; only a true missing page upgrades to the writer, faults it
/// in, and then revalidates under a fresh read guard.
pub fn user_path_to_string_with_lock(
    cpath: UserMutPtr<u8>,
    vm: &RwSpinLock<crate::mm::vm::UserAddrSpace, impl MutexSupport>,
) -> Result<String, SysError> {
    if cpath.is_null() {
        return Err(SysError::EINVAL);
    }
    let start = unsafe { cpath.to_raw_ptr_unchecked() } as usize;
    // One SUM transition covers all short lock sections.  No user pointer is
    // dereferenced during the intervening kernel allocations.
    let _sum_guard = SumGuard::new();
    let length = locked_path_len(vm, start)?;
    let mut raw_bytes = Vec::new();
    raw_bytes
        .try_reserve_exact(length)
        .map_err(|_| SysError::ENOMEM)?;
    raw_bytes.resize(length, 0);
    locked_path_copy(vm, start, &mut raw_bytes)?;
    let decoded = String::from_utf8(raw_bytes).map_err(|_| SysError::EINVAL)?;
    if decoded.split('/').any(|comp| comp.len() > 255) {
        return Err(SysError::ENAMETOOLONG);
    }
    Ok(decoded)
}

/// 从绝对路径中取出最末一级的文件（目录）名
/// 例如：a/b/c 得到 c；/a/b/c/ 同样得到 c
pub fn abs_path_to_name(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    } else {
        let trimmed = path.trim_end_matches('/');
        trimmed.rsplit('/').next().map(|last| last.to_string())
    }
}

/// 由绝对路径推导出它的上一级目录路径
/// 例如：/a/b/c 得到 /a/b
pub fn abs_path_to_parent(path: &str) -> Option<String> {
    info!("path: {}", path);
    let trimmed = path.trim_end_matches('/'); // 先把结尾多余的斜杠去掉
    if let Some(slash_idx) = trimmed.rfind('/') {
        if slash_idx == 0 {
            Some("/".to_string()) // 已经位于根目录
        } else {
            Some(trimmed[..slash_idx].to_string()) // 截取出父目录部分
        }
    } else {
        None // 传入的并非合法的绝对路径
    }
}

/// 把父目录路径与相对路径拼接成完整的绝对路径
/// 父路径形如：/a/b 或 /a/b/
/// 相对路径形如：c 或 ./c
pub fn rel_path_to_abs(parent_path: &str, rel_path: &str) -> Option<String> {
    if !parent_path.starts_with('/') {
        log::error!("parent path should be absolute path!");
    }
    // 先放入父目录部分
    let mut combined = String::new();
    if parent_path.len() == 1 {
        // 仅有一个字符即根目录 '/'
        combined.push_str(parent_path);
    } else if parent_path.ends_with('/') {
        combined.push_str(parent_path);
    } else {
        combined.push_str(parent_path);
        combined.push('/');
    }
    // 再处理相对路径部分
    let child = rel_path.trim_start_matches("./");
    if child.is_empty() || child == "." {
        return Some(combined.trim_end_matches('/').to_string());
    }
    combined.push_str(child);
    Some(combined)
}
