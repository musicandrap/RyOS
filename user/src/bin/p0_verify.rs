//! 用户态 P0 死锁验证测试
//!
//! 直接通过 syscall 测试:
//!   mount/umount (mount01/02/07, umount01)
//!   mkdir (mkdir09)
//!   utimensat (utime05, utimensat01)

#![no_std]
#![no_main]

#[macro_use]
extern crate user_lib;

extern crate alloc;

use alloc::ffi::CString;
use user_lib::syscall::{
    sys_close, sys_mkdirat, sys_mount, sys_openat_raw, sys_umount2, sys_unlinkat, sys_utimensat,
};
use user_lib::*;

const AT_FDCWD: isize = -100;

static mut PASS: usize = 0;
static mut FAIL: usize = 0;
static mut TOTAL: usize = 0;

macro_rules! check {
    ($cond:expr, $msg:expr) => {
        unsafe { TOTAL += 1; }
        if $cond {
            unsafe { PASS += 1; }
            println!("[P0-VERIFY] PASS: {}", $msg);
        } else {
            unsafe { FAIL += 1; }
            println!("[P0-VERIFY] FAIL: {}", $msg);
        }
    };
    ($cond:expr, $fmt:expr, $($arg:tt)*) => {
        unsafe { TOTAL += 1; }
        if $cond {
            unsafe { PASS += 1; }
            println!("[P0-VERIFY] PASS: {}", alloc::format!($fmt, $($arg)*));
        } else {
            unsafe { FAIL += 1; }
            println!("[P0-VERIFY] FAIL: {}", alloc::format!($fmt, $($arg)*));
        }
    };
}

/// 将 &str 转为 CString（带 \0 终止符）
fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// 创建测试目录，返回是否成功
fn test_mkdir(path: &CString) -> bool {
    let ret = unsafe { sys_mkdirat(AT_FDCWD, path.as_ptr() as *const u8, 0o755) };
    ret == 0 || ret == -17 // 0=success, -17=EEXIST
}

/// 删除测试目录
fn test_rmdir(path: &CString) {
    unsafe { sys_unlinkat(AT_FDCWD, path.as_ptr() as *const u8, 0x200) }; // AT_REMOVEDIR
}

/// 创建测试文件（使用 CString 确保 \0 终止符）
fn test_create(path: &str) -> bool {
    let cpath = cstr(path);
    let fd = sys_openat_raw(
        AT_FDCWD,
        cpath.as_ptr() as *const u8,
        (OpenFlags::WRONLY | OpenFlags::CREATE).bits(),
    );
    if fd >= 0 {
        sys_close(fd as usize);
        true
    } else {
        false
    }
}

/// 删除测试文件
fn test_unlink(path: &CString) {
    unsafe { sys_unlinkat(AT_FDCWD, path.as_ptr() as *const u8, 0) };
}

// ─────────── T1: mount tmpfs + umount ───────────

fn test_mount_umount() {
    println!("=== T1: mount tmpfs + umount (via syscall) ===");

    let mnt = cstr("/tmp/p0_mnt");
    test_mkdir(&mnt);

    // mount tmpfs
    let fstype = cstr("tmpfs");
    let ret = unsafe {
        sys_mount(
            0 as *const u8,
            mnt.as_ptr() as *const u8,
            fstype.as_ptr() as *const u8,
            0,
            0,
        )
    };
    check!(ret == 0, "T1: mount tmpfs /tmp/p0_mnt => {}", ret);

    if ret == 0 {
        // 创建文件（open 使用 &str，内部会处理 \0）
        let ok = test_create("/tmp/p0_mnt/hello.txt");
        check!(ok, "T1: create file in mounted tmpfs");

        // umount
        let uret = unsafe { sys_umount2(mnt.as_ptr() as *const u8, 0) };
        check!(uret == 0, "T1: umount /tmp/p0_mnt => {}", uret);
    }

    test_rmdir(&mnt);
}

// ─────────── T2: mount ext2→tmpfs + umount ───────────

fn test_mount_ext2_umount() {
    println!("=== T2: mount ext2 (mapped to tmpfs) + umount ===");

    let mnt = cstr("/tmp/p0_ext2");
    test_mkdir(&mnt);

    let fstype = cstr("ext2");
    let ret = unsafe {
        sys_mount(
            0 as *const u8,
            mnt.as_ptr() as *const u8,
            fstype.as_ptr() as *const u8,
            0,
            0,
        )
    };
    check!(ret == 0, "T2: mount ext2 /tmp/p0_ext2 => {}", ret);

    if ret == 0 {
        let uret = unsafe { sys_umount2(mnt.as_ptr() as *const u8, 0) };
        check!(uret == 0, "T2: umount /tmp/p0_ext2 => {}", uret);
    }

    test_rmdir(&mnt);
}

// ─────────── T3: mount + umount 循环 5 次 ───────────

fn test_mount_umount_cycle() {
    println!("=== T3: mount/umount cycle x5 ===");

    let mnt = cstr("/tmp/p0_cycle");
    test_mkdir(&mnt);

    let fstype = cstr("tmpfs");
    for i in 0..5 {
        let mret = unsafe {
            sys_mount(
                0 as *const u8,
                mnt.as_ptr() as *const u8,
                fstype.as_ptr() as *const u8,
                0,
                0,
            )
        };
        if mret != 0 {
            check!(false, "T3: round {} mount => {}", i, mret);
            break;
        }
        // 在挂载点创建文件
        let fpath = alloc::format!("/tmp/p0_cycle/r{}.txt", i);
        test_create(&fpath);

        let uret = unsafe { sys_umount2(mnt.as_ptr() as *const u8, 0) };
        check!(uret == 0, "T3: round {} umount => {}", i, uret);
    }

    test_rmdir(&mnt);
}

// ─────────── T4: 嵌套 mount ───────────

fn test_nested_mount() {
    println!("=== T4: nested mount ===");

    let outer = cstr("/tmp/p0_outer");
    test_mkdir(&outer);

    let fstype = cstr("tmpfs");
    let mret = unsafe {
        sys_mount(
            0 as *const u8,
            outer.as_ptr() as *const u8,
            fstype.as_ptr() as *const u8,
            0,
            0,
        )
    };
    check!(mret == 0, "T4: outer mount => {}", mret);

    if mret == 0 {
        // 在外层 tmpfs 中创建内层目录
        let inner = cstr("/tmp/p0_outer/inner");
        test_mkdir(&inner);

        // 挂载内层 tmpfs
        let mret2 = unsafe {
            sys_mount(
                0 as *const u8,
                inner.as_ptr() as *const u8,
                fstype.as_ptr() as *const u8,
                0,
                0,
            )
        };
        check!(mret2 == 0, "T4: inner mount => {}", mret2);

        if mret2 == 0 {
            // 创建文件
            test_create("/tmp/p0_outer/inner/nested.txt");

            // 卸载内层
            let uret2 = unsafe { sys_umount2(inner.as_ptr() as *const u8, 0) };
            check!(uret2 == 0, "T4: inner umount => {}", uret2);
        }

        // 卸载外层
        let uret = unsafe { sys_umount2(outer.as_ptr() as *const u8, 0) };
        check!(uret == 0, "T4: outer umount => {}", uret);
    }

    test_rmdir(&outer);
}

// ─────────── T5: utimensat on file ───────────

fn test_utimensat_basic() {
    println!("=== T5: utimensat on file ===");

    let path_str = "/tmp/p0_utime.txt";
    test_create(path_str);

    let path = cstr(path_str);
    // 准备 times: 两个 TimeSpec { sec: usize, nsec: usize }
    // 设置 atime 和 mtime 到 sec=1000000, nsec=0
    let times: [usize; 4] = [1000000, 0, 1000000, 0];
    let ret = unsafe {
        sys_utimensat(
            AT_FDCWD,
            path.as_ptr() as *const u8,
            times.as_ptr() as *const u8,
            0,
        )
    };
    check!(ret == 0, "T5: utimensat set time => {}", ret);

    test_unlink(&path);
}

// ─────────── T6: utimensat UTIME_NOW ───────────

fn test_utimensat_now() {
    println!("=== T6: utimensat UTIME_NOW ===");

    let path_str = "/tmp/p0_unow.txt";
    test_create(path_str);

    let path = cstr(path_str);
    // times=NULL 表示 UTIME_NOW
    let ret = unsafe { sys_utimensat(AT_FDCWD, path.as_ptr() as *const u8, 0 as *const u8, 0) };
    check!(ret == 0, "T6: utimensat(NULL) UTIME_NOW => {}", ret);

    test_unlink(&path);
}

// ─────────── T7: mkdir 多级目录 ───────────

fn test_mkdir_multi() {
    println!("=== T7: mkdir multi-level ===");

    let path = cstr("/tmp/p0_dir09");
    let ret = test_mkdir(&path);
    check!(ret, "T7: mkdir /tmp/p0_dir09");

    let sub = cstr("/tmp/p0_dir09/sub1");
    let ret2 = test_mkdir(&sub);
    check!(ret2, "T7: mkdir /tmp/p0_dir09/sub1");

    test_rmdir(&sub);
    test_rmdir(&path);
}

// ─────────── T8: mount/umount + 文件操作压力测试 ───────────

fn test_mount_stress() {
    println!("=== T8: mount/umount stress (3 dirs x create/umount) ===");

    let fstype = cstr("tmpfs");
    for i in 0..3 {
        let mnt = cstr(&alloc::format!("/tmp/p0_s{}", i));
        test_mkdir(&mnt);
        let mret = unsafe {
            sys_mount(
                0 as *const u8,
                mnt.as_ptr() as *const u8,
                fstype.as_ptr() as *const u8,
                0,
                0,
            )
        };
        if mret != 0 {
            check!(false, "T8: mount /tmp/p0_s{} => {}", i, mret);
            test_rmdir(&mnt);
            continue;
        }
        // 创建多个文件
        for j in 0..3 {
            let fp = alloc::format!("/tmp/p0_s{}/f{}.txt", i, j);
            test_create(&fp);
        }
        let uret = unsafe { sys_umount2(mnt.as_ptr() as *const u8, 0) };
        check!(uret == 0, "T8: umount round {} => {}", i, uret);
        test_rmdir(&mnt);
    }
}

// ─────────── T9: mount 重复挂载同一目录 (EBUSY) ───────────

fn test_mount_ebusy() {
    println!("=== T9: mount same dir twice => EBUSY ===");

    let mnt = cstr("/tmp/p0_ebusy");
    test_mkdir(&mnt);

    let fstype = cstr("tmpfs");
    let m1 = unsafe {
        sys_mount(
            0 as *const u8,
            mnt.as_ptr() as *const u8,
            fstype.as_ptr() as *const u8,
            0,
            0,
        )
    };
    if m1 == 0 {
        // 第二次挂载同一目录应返回 EBUSY (-16)
        let m2 = unsafe {
            sys_mount(
                0 as *const u8,
                mnt.as_ptr() as *const u8,
                fstype.as_ptr() as *const u8,
                0,
                0,
            )
        };
        check!(m2 == -16, "T9: second mount => {} (expect -16 EBUSY)", m2);

        unsafe { sys_umount2(mnt.as_ptr() as *const u8, 0) };
    }

    test_rmdir(&mnt);
}

// ─────────── T10: umount 未挂载目录 => EINVAL ───────────

fn test_umount_einval() {
    println!("=== T10: umount non-mounted dir => EINVAL ===");

    let mnt = cstr("/tmp/p0_einval");
    test_mkdir(&mnt);

    let ret = unsafe { sys_umount2(mnt.as_ptr() as *const u8, 0) };
    check!(
        ret == -22,
        "T10: umount non-mounted => {} (expect -22 EINVAL)",
        ret
    );

    test_rmdir(&mnt);
}

#[no_mangle]
pub fn main() -> i32 {
    println!("========================================");
    println!("[P0-VERIFY] User-space syscall deadlock test");
    println!("========================================");

    test_mount_umount(); // T1: 基本挂载/卸载
    test_mount_ext2_umount(); // T2: ext2映射到tmpfs
    test_mount_umount_cycle(); // T3: 5轮循环
    test_nested_mount(); // T4: 嵌套挂载
    test_utimensat_basic(); // T5: utimensat设置时间
    test_utimensat_now(); // T6: utimensat UTIME_NOW
    test_mkdir_multi(); // T7: mkdir多级目录
    test_mount_stress(); // T8: 压力测试
    test_mount_ebusy(); // T9: 重复挂载
    test_umount_einval(); // T10: 卸载未挂载目录

    println!("========================================");
    unsafe {
        println!(
            "[P0-VERIFY] RESULT: {}/{} PASSED, {} FAILED",
            PASS, TOTAL, FAIL
        );
        if FAIL == 0 {
            println!("[P0-VERIFY] ALL TESTS PASSED - NO DEADLOCK");
        } else {
            println!("[P0-VERIFY] {} TEST(S) FAILED", FAIL);
        }
    }
    println!("========================================");

    0
}
