use crate::{SignalAction, TimeVal};
use core::arch::asm;

// ─── 新增 syscall 号（riscv64 / loongarch64 统一） ───
const SYSCALL_MOUNT: usize = 40;
const SYSCALL_UMOUNT2: usize = 39;
const SYSCALL_MKDIRAT: usize = 34;
const SYSCALL_UNLINKAT: usize = 35;
const SYSCALL_UTIMENSAT: usize = 88;
const SYSCALL_FUTIMENS: usize = 79; // 不用，备用
const SYSCALL_GETCWD: usize = 17;
const SYSCALL_NANOSLEEP: usize = 101;
const SYSCALL_WRITEV: usize = 66;

#[cfg(target_arch = "riscv64")]
fn syscall(id: usize, args: [usize; 6]) -> isize {
    let mut ret: isize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") args[0] => ret,
            in("a1") args[1],
            in("a2") args[2],
            in("a3") args[3],
            in("a4") args[4],
            in("a5") args[5],
            in("a7") id
        );
    }
    ret
}

#[cfg(target_arch = "loongarch64")]
fn syscall(id: usize, args: [usize; 6]) -> isize {
    let mut ret: isize;
    unsafe {
        asm!(
            "syscall 0",
            inlateout("$a0") args[0] => ret,
            in("$a1") args[1],
            in("$a2") args[2],
            in("$a3") args[3],
            in("$a4") args[4],
            in("$a5") args[5],
            in("$a7") id
        );
    }
    ret
}

// ─── 原有 syscall ───
// ★[借鉴·Chronix] 下 31 行沿用自 Chronix:user/src/syscall.rs
const SYSCALL_DUP: usize = 24;
const SYSCALL_CHDIR: usize = 49;
const SYSCALL_OPENAT: usize = 56;
const SYSCALL_CLOSE: usize = 57;
const SYSCALL_PIPE: usize = 59;
const SYSCALL_READ: usize = 63;
const SYSCALL_WRITE: usize = 64;
const SYSCALL_EXIT: usize = 93;
const SYSCALL_YIELD: usize = 124;
const SYSCALL_KILL: usize = 129;
const SYSCALL_SIGACTION: usize = 134;
const SYSCALL_SIGPROCMASK: usize = 135;
const SYSCALL_SIGRETURN: usize = 139;
const SYSCALL_REBOOT: usize = 142;
const SYSCALL_GETTIMEOFDAY: usize = 169;
const SYSCALL_GETPID: usize = 172;
const SYSCALL_SOCKET: usize = 198;
const SYSCALL_BIND: usize = 200;
const SYSCALL_LISTEN: usize = 201;
const SYSCALL_ACCEPT: usize = 202;
const SYSCALL_CONNECT: usize = 203;
const SYSCALL_SENDTO: usize = 206;
const SYSCALL_RECVFROM: usize = 207;
const SYSCALL_BRK: usize = 214;
const SYSCALL_CLONE: usize = 220;
const SYSCALL_EXECVE: usize = 221;
const SYSCALL_WAITPID: usize = 260;
const SYSCALL_MUNMAP: usize = 215;
const SYSCALL_MREMAP: usize = 216;
const SYSCALL_MMAP: usize = 222;

/// 私有零参定位器：把 N(<=6) 个有效寄存器槽右侧补 0 拼成完整的 6 元 args。
/// 各 wrapper 不再逐字重复 `[.., 0, 0, 0]` 字面量，统一经此 helper 装配。
#[inline(always)]
fn dispatch(id: usize, used: &[usize]) -> isize {
    let mut regs = [0usize; 6];
    let mut slot = 0;
    while slot < used.len() {
        regs[slot] = used[slot];
        slot += 1;
    }
    syscall(id, regs)
}

pub fn sys_dup(fd: usize) -> isize {
    dispatch(SYSCALL_DUP, &[fd])
}

pub fn sys_chdir(path: *const u8) -> isize {
    let arg0 = path as usize;
    dispatch(SYSCALL_CHDIR, &[arg0])
}

pub fn sys_openat(dirfd: isize, path: &str, flags: u32) -> isize {
    dispatch(
        SYSCALL_OPENAT,
        &[dirfd as usize, path.as_ptr() as usize, flags as usize],
    )
}

/// openat with raw pointer (for CString compatibility)
pub fn sys_openat_raw(dirfd: isize, path: *const u8, flags: u32) -> isize {
    dispatch(
        SYSCALL_OPENAT,
        &[dirfd as usize, path as usize, flags as usize],
    )
}

pub fn sys_close(fd: usize) -> isize {
    dispatch(SYSCALL_CLOSE, &[fd])
}

pub fn sys_pipe(pipe: &mut [usize]) -> isize {
    dispatch(SYSCALL_PIPE, &[pipe.as_mut_ptr() as usize])
}

pub fn sys_read(fd: usize, buffer: &mut [u8]) -> isize {
    let span = [fd, buffer.as_mut_ptr() as usize, buffer.len()];
    dispatch(SYSCALL_READ, &span)
}

pub fn sys_write(fd: usize, buffer: &[u8], len: usize) -> isize {
    dispatch(SYSCALL_WRITE, &[fd, buffer.as_ptr() as usize, len])
}

pub fn sys_exit(exit_code: i32) -> ! {
    dispatch(SYSCALL_EXIT, &[exit_code as usize]);
    panic!("sys_exit never returns!");
}

pub fn sys_yield() -> isize {
    dispatch(SYSCALL_YIELD, &[])
}

pub fn sys_kill(pid: usize, signal: i32) -> isize {
    dispatch(SYSCALL_KILL, &[pid, signal as usize])
}

pub fn sys_get_time_of_day(tv: &mut TimeVal) -> isize {
    let probe = tv as *mut _ as usize;
    dispatch(SYSCALL_GETTIMEOFDAY, &[probe])
}

pub fn sys_getpid() -> isize {
    dispatch(SYSCALL_GETPID, &[])
}

pub fn sys_fork() -> isize {
    dispatch(SYSCALL_CLONE, &[])
}
pub fn sys_clone(flags: usize, stack: usize, tls: usize) -> isize {
    let triple = [flags, stack, tls];
    dispatch(SYSCALL_CLONE, &triple)
}

pub fn sys_exec(path: &str, args: &[*const u8]) -> isize {
    dispatch(
        SYSCALL_EXECVE,
        &[path.as_ptr() as usize, args.as_ptr() as usize],
    )
}

pub fn sys_execve(path: *const u8, argv: usize, envp: usize) -> isize {
    dispatch(SYSCALL_EXECVE, &[path as usize, argv, envp])
}

pub fn sys_waitpid(pid: isize, exit_code: *mut i32) -> isize {
    dispatch(SYSCALL_WAITPID, &[pid as usize, exit_code as usize])
}

pub fn sys_sigaction(
    signum: i32,
    action: *const SignalAction,
    old_action: *mut SignalAction,
) -> isize {
    let bundle = [signum as usize, action as usize, old_action as usize];
    dispatch(SYSCALL_SIGACTION, &bundle)
}

pub fn sys_sigprocmask(mask: u32) -> isize {
    dispatch(SYSCALL_SIGPROCMASK, &[mask as usize])
}

pub fn sys_sigreturn() -> isize {
    dispatch(SYSCALL_SIGRETURN, &[])
}

pub fn sys_brk(new_brk: usize) -> isize {
    dispatch(SYSCALL_BRK, &[new_brk])
}

pub fn sys_socket(domain: usize, sock_type: usize, protocal: usize) -> isize {
    dispatch(SYSCALL_SOCKET, &[domain, sock_type, protocal])
}

pub fn sys_bind(fd: usize, addr: *const u8, addr_len: u32) -> isize {
    dispatch(SYSCALL_BIND, &[fd, addr as usize, addr_len as usize])
}

pub fn sys_listen(fd: usize, backlog: i32) -> isize {
    dispatch(SYSCALL_LISTEN, &[fd, backlog as usize])
}

pub fn sys_connect(fd: usize, addr: *const u8, addr_len: u32) -> isize {
    dispatch(SYSCALL_CONNECT, &[fd, addr as usize, addr_len as usize])
}

pub fn sys_accept(fd: usize, addr: *mut u8, addr_len: *mut u32) -> isize {
    dispatch(SYSCALL_ACCEPT, &[fd, addr as usize, addr_len as usize])
}
pub fn sys_sendto(
    sockfd: i32,
    buf: *const u8,
    len: usize,
    flags: i32,
    dest_addr: *const u8,
    addrlen: u32,
) -> isize {
    println!("addrlen is {}", addrlen);
    let full = [
        sockfd as usize,
        buf as usize,
        len,
        flags as usize,
        dest_addr as usize,
        addrlen as usize,
    ];
    dispatch(SYSCALL_SENDTO, &full)
}

pub fn sys_recvfrom(
    sockfd: i32,
    buf: *mut u8,
    len: usize,
    flags: i32,
    src_addr: *mut u8,
    addrlen: *mut u32,
) -> isize {
    let full = [
        sockfd as usize,
        buf as usize,
        len,
        flags as usize,
        src_addr as usize,
        addrlen as usize,
    ];
    dispatch(SYSCALL_RECVFROM, &full)
}

pub fn sys_mmap(addr: usize, len: usize, prot: i32, flags: i32, fd: usize, offset: usize) -> isize {
    dispatch(
        SYSCALL_MMAP,
        &[addr, len, prot as _, flags as _, fd, offset],
    )
}

pub fn sys_mremap(
    old_addr: usize,
    old_size: usize,
    new_size: usize,
    flags: i32,
    new_addr: usize,
) -> isize {
    dispatch(
        SYSCALL_MREMAP,
        &[old_addr, old_size, new_size, flags as _, new_addr],
    )
}

pub fn sys_shutdown(magic1: i32, magic2: i32, cmd: u32, args: usize) -> isize {
    dispatch(SYSCALL_REBOOT, &[magic1 as _, magic2 as _, cmd as _, args])
}

// ─── 新增 syscall 封装 ───

/// mount(source, target, fstype, flags, data)
pub fn sys_mount(
    source: *const u8,
    target: *const u8,
    fstype: *const u8,
    flags: u32,
    data: usize,
) -> isize {
    let packed = [
        source as usize,
        target as usize,
        fstype as usize,
        flags as usize,
        data,
    ];
    dispatch(SYSCALL_MOUNT, &packed)
}

/// umount2(target, flags)
pub fn sys_umount2(target: *const u8, flags: u32) -> isize {
    dispatch(SYSCALL_UMOUNT2, &[target as usize, flags as usize])
}

/// mkdirat(dirfd, path, mode)
pub fn sys_mkdirat(dirfd: isize, path: *const u8, mode: u32) -> isize {
    dispatch(
        SYSCALL_MKDIRAT,
        &[dirfd as usize, path as usize, mode as usize],
    )
}

/// unlinkat(dirfd, path, flags)
pub fn sys_unlinkat(dirfd: isize, path: *const u8, flags: u32) -> isize {
    dispatch(
        SYSCALL_UNLINKAT,
        &[dirfd as usize, path as usize, flags as usize],
    )
}

/// utimensat(dirfd, path, times, flags)
/// times 指向两个 TimeSpec (sec, nsec)，各 16 字节
pub fn sys_utimensat(dirfd: isize, path: *const u8, times: *const u8, flags: i32) -> isize {
    let packed = [
        dirfd as usize,
        path as usize,
        times as usize,
        flags as usize,
    ];
    dispatch(SYSCALL_UTIMENSAT, &packed)
}

/// getcwd(buf, size)
pub fn sys_getcwd(buf: *mut u8, size: usize) -> isize {
    dispatch(SYSCALL_GETCWD, &[buf as usize, size])
}

/// nanosleep(req, rem)
pub fn sys_nanosleep(req: *const u8, rem: *mut u8) -> isize {
    dispatch(SYSCALL_NANOSLEEP, &[req as usize, rem as usize])
}

/// writev(fd, iov, iovcnt)
pub fn sys_writev(fd: usize, iov: usize, iovcnt: usize) -> isize {
    dispatch(SYSCALL_WRITEV, &[fd, iov, iovcnt])
}

const SYSCALL_IOCTL: usize = 29;

/// ioctl(fd, cmd, arg)
pub fn sys_ioctl(fd: usize, cmd: usize, arg: usize) -> isize {
    dispatch(SYSCALL_IOCTL, &[fd, cmd, arg])
}
