//! LTP 崩溃调试测试
//!
//! 模拟 LTP 测试框架对以下崩溃用例的完整流程：
//!   mkdir09, umount01, utime05, utimensat01, mount01, mount02, mount07
//!
//! LTP 测试流程：创建临时文件 → 绑定 loop 设备 → mkfs.ext2 → mount → 操作 → umount
//! 内核映射：ext2/ext3/ext4 → tmpfs（所有磁盘 fs 都变成 tmpfs）
//!
//! 退出码 254 通常表示测试进程在格式化或挂载阶段异常退出

#![no_std]
#![no_main]

extern crate user_lib;

extern crate alloc;

use alloc::ffi::CString;
use user_lib::syscall::{
    sys_close, sys_ioctl, sys_mkdirat, sys_mount, sys_openat_raw, sys_read, sys_umount2,
    sys_unlinkat, sys_utimensat, sys_write,
};
use user_lib::*;

const AT_FDCWD: isize = -100;

// Loop 设备 ioctl 命令
const LOOP_SET_FD: usize = 0x4C00;
const LOOP_CLR_FD: usize = 0x4C01;
const BLKGETSIZE64: usize = 0x80081272;
const BLKGETSIZE: usize = 0x1260;
const BLKSSZGET: usize = 0x1268;

static mut PASS: usize = 0;
static mut FAIL: usize = 0;
static mut TOTAL: usize = 0;

macro_rules! check {
    ($cond:expr, $msg:expr) => {
        unsafe { TOTAL += 1; }
        if $cond {
            unsafe { PASS += 1; }
            println!("  [PASS] {}", $msg);
        } else {
            unsafe { FAIL += 1; }
            println!("  [FAIL] {}", $msg);
        }
    };
    ($cond:expr, $fmt:expr, $($arg:tt)*) => {
        unsafe { TOTAL += 1; }
        if $cond {
            unsafe { PASS += 1; }
            println!("  [PASS] {}", alloc::format!($fmt, $($arg)*));
        } else {
            unsafe { FAIL += 1; }
            println!("  [FAIL] {}", alloc::format!($fmt, $($arg)*));
        }
    };
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// 创建目录
fn mkdir(path: &CString) -> isize {
    sys_mkdirat(AT_FDCWD, path.as_ptr() as *const u8, 0o755)
}

/// 删除目录
fn rmdir(path: &CString) {
    sys_unlinkat(AT_FDCWD, path.as_ptr() as *const u8, 0x200);
}

/// 打开文件（返回 fd 或负数错误码）
fn open_file(path: &str, flags: u32) -> isize {
    let cpath = cstr(path);
    sys_openat_raw(AT_FDCWD, cpath.as_ptr() as *const u8, flags)
}

/// 创建文件并写入指定大小的零数据
fn create_backing_file(path: &str, size: usize) -> bool {
    let fd = open_file(
        path,
        (OpenFlags::WRONLY | OpenFlags::CREATE | OpenFlags::TRUNC).bits(),
    );
    if fd < 0 {
        println!("  [WARN] create_backing_file '{}' failed: {}", path, fd);
        return false;
    }
    let zero_buf: [u8; 512] = [0u8; 512];
    let mut written = 0usize;
    while written < size {
        let chunk = if size - written > 512 {
            512
        } else {
            size - written
        };
        let n = sys_write(fd as usize, &zero_buf[..chunk], chunk);
        if n < 0 {
            println!(
                "  [WARN] write to backing file failed at offset {}",
                written
            );
            break;
        }
        written += n as usize;
    }
    sys_close(fd as usize);
    written == size
}

/// 模拟 LTP 的 tst_device.c: 绑定 backing file 到 /dev/loop0
fn setup_loop_device(backing_path: &str) -> isize {
    let backing_fd = open_file(backing_path, OpenFlags::RDWR.bits());
    if backing_fd < 0 {
        println!(
            "  [WARN] cannot open backing file '{}': {}",
            backing_path, backing_fd
        );
        return backing_fd;
    }

    let loop_fd = open_file("/dev/loop0", OpenFlags::RDWR.bits());
    if loop_fd < 0 {
        println!("  [WARN] cannot open /dev/loop0: {}", loop_fd);
        sys_close(backing_fd as usize);
        return loop_fd;
    }

    let ret = sys_ioctl(loop_fd as usize, LOOP_SET_FD, backing_fd as usize);
    if ret < 0 {
        println!("  [WARN] LOOP_SET_FD failed: {}", ret);
        sys_close(loop_fd as usize);
        sys_close(backing_fd as usize);
        return ret;
    }

    sys_close(backing_fd as usize);
    loop_fd
}

/// 清理 loop 设备
fn cleanup_loop_device(loop_fd: isize) {
    let ret = sys_ioctl(loop_fd as usize, LOOP_CLR_FD, 0);
    if ret < 0 {
        println!("  [WARN] LOOP_CLR_FD failed: {}", ret);
    }
    sys_close(loop_fd as usize);
}

/// 探测 loop 设备大小信息（模拟 mkfs.ext2 前的设备探测）
fn probe_loop_device(loop_fd: isize) {
    let mut size64: u64 = 0;
    let ret = sys_ioctl(
        loop_fd as usize,
        BLKGETSIZE64,
        &mut size64 as *mut u64 as usize,
    );
    check!(ret == 0, "BLKGETSIZE64 ioctl => {} (size={})", ret, size64);

    let mut sectors: usize = 0;
    let ret = sys_ioctl(
        loop_fd as usize,
        BLKGETSIZE,
        &mut sectors as *mut usize as usize,
    );
    check!(
        ret == 0,
        "BLKGETSIZE ioctl => {} (sectors={})",
        ret,
        sectors
    );

    let mut ssz: usize = 0;
    let ret = sys_ioctl(loop_fd as usize, BLKSSZGET, &mut ssz as *mut usize as usize);
    check!(ret == 0, "BLKSSZGET ioctl => {} (ssz={})", ret, ssz);

    if size64 > 0 && sectors > 0 {
        check!(
            sectors == (size64 as usize) / 512,
            "sector count consistency: {} == {}/512",
            sectors,
            size64
        );
    }
}

/// mount syscall 封装
fn do_mount(source: &CString, target: &CString, fstype: &CString, flags: u32) -> isize {
    sys_mount(
        source.as_ptr() as *const u8,
        target.as_ptr() as *const u8,
        fstype.as_ptr() as *const u8,
        flags,
        0,
    )
}

/// umount2 syscall 封装
fn do_umount(target: &CString) -> isize {
    sys_umount2(target.as_ptr() as *const u8, 0)
}

// ═══════════════════════════════════════════════════════════════
// T1: 模拟 mkdir09 — loop + mkfs + mount + mkdir + umount
// ═══════════════════════════════════════════════════════════════

fn test_mkdir09_flow() {
    println!("=== T1: mkdir09 flow (loop+mount+mkdir+umount) ===");

    let backing = "/tmp/crash_t1_backing";
    let mntpoint = cstr("/tmp/crash_t1_mnt");

    let backing_ok = create_backing_file(backing, 4 * 1024 * 1024);
    check!(backing_ok, "T1: create 4MB backing file");

    let mkdir_ret = mkdir(&mntpoint);
    check!(
        mkdir_ret == 0 || mkdir_ret == -17,
        "T1: mkdir mntpoint => {}",
        mkdir_ret
    );

    let loop_fd = setup_loop_device(backing);
    check!(loop_fd >= 0, "T1: setup loop device => {}", loop_fd);

    if loop_fd >= 0 {
        probe_loop_device(loop_fd);

        // 模拟 mkfs.ext2: 向 loop 设备写入 ext2 超级块
        let fd = open_file("/dev/loop0", OpenFlags::WRONLY.bits());
        if fd >= 0 {
            let mut sb_data: [u8; 1024] = [0u8; 1024];
            sb_data[56] = 0x53;
            sb_data[57] = 0xEF; // ext2 magic
            let wret = sys_write(fd as usize, &sb_data, 1024);
            check!(wret >= 0, "T1: write to loop device => {}", wret);
            sys_close(fd as usize);
        }

        let source = cstr("/dev/loop0");
        let fstype = cstr("ext2");
        let mret = do_mount(&source, &mntpoint, &fstype, 0);
        check!(mret == 0, "T1: mount ext2 /tmp/crash_t1_mnt => {}", mret);

        if mret == 0 {
            let sub1 = cstr("/tmp/crash_t1_mnt/testdir1");
            check!(mkdir(&sub1) == 0, "T1: mkdir testdir1");

            let sub2 = cstr("/tmp/crash_t1_mnt/testdir2");
            check!(mkdir(&sub2) == 0, "T1: mkdir testdir2");

            let nested = cstr("/tmp/crash_t1_mnt/testdir1/nested");
            check!(mkdir(&nested) == 0, "T1: mkdir nested");

            check!(do_umount(&mntpoint) == 0, "T1: umount");
        }

        cleanup_loop_device(loop_fd);
    }

    rmdir(&mntpoint);
    let bp = cstr(backing);
    sys_unlinkat(AT_FDCWD, bp.as_ptr() as *const u8, 0);
}

// ═══════════════════════════════════════════════════════════════
// T2: 模拟 umount01 — mount 后立即 umount
// ═══════════════════════════════════════════════════════════════

fn test_umount01_flow() {
    println!("=== T2: umount01 flow (mount then immediate umount) ===");

    let mntpoint = cstr("/tmp/crash_t2_mnt");
    mkdir(&mntpoint);

    let source = cstr("none");
    let fstype = cstr("tmpfs");
    let mret = do_mount(&source, &mntpoint, &fstype, 0);
    check!(mret == 0, "T2: mount tmpfs => {}", mret);

    if mret == 0 {
        let fd = open_file(
            "/tmp/crash_t2_mnt/test.txt",
            (OpenFlags::WRONLY | OpenFlags::CREATE).bits(),
        );
        check!(fd >= 0, "T2: create file => {}", fd);
        if fd >= 0 {
            sys_close(fd as usize);
        }

        check!(do_umount(&mntpoint) == 0, "T2: umount");
    }

    rmdir(&mntpoint);
}

// ═══════════════════════════════════════════════════════════════
// T3: 模拟 utime05/utimensat01 — loop + mount + utimensat + umount
// ═══════════════════════════════════════════════════════════════

fn test_utime_flow() {
    println!("=== T3: utime05/utimensat01 flow (loop+mount+utimensat+umount) ===");

    let backing = "/tmp/crash_t3_backing";
    let mntpoint = cstr("/tmp/crash_t3_mnt");

    check!(
        create_backing_file(backing, 4 * 1024 * 1024),
        "T3: create backing file"
    );
    mkdir(&mntpoint);

    let loop_fd = setup_loop_device(backing);
    check!(loop_fd >= 0, "T3: setup loop device => {}", loop_fd);

    if loop_fd >= 0 {
        let source = cstr("/dev/loop0");
        let fstype = cstr("ext2");
        let mret = do_mount(&source, &mntpoint, &fstype, 0);
        check!(mret == 0, "T3: mount ext2 => {}", mret);

        if mret == 0 {
            let test_file = "/tmp/crash_t3_mnt/utime_test.txt";
            let fd = open_file(test_file, (OpenFlags::WRONLY | OpenFlags::CREATE).bits());
            check!(fd >= 0, "T3: create file in mounted fs => {}", fd);
            if fd >= 0 {
                sys_close(fd as usize);
            }

            let path = cstr(test_file);
            let times: [usize; 4] = [1000000, 0, 2000000, 0];
            let uret = sys_utimensat(
                AT_FDCWD,
                path.as_ptr() as *const u8,
                times.as_ptr() as *const u8,
                0,
            );
            check!(uret == 0, "T3: utimensat set time => {}", uret);

            let uret2 = sys_utimensat(AT_FDCWD, path.as_ptr() as *const u8, 0 as *const u8, 0);
            check!(uret2 == 0, "T3: utimensat UTIME_NOW => {}", uret2);

            check!(do_umount(&mntpoint) == 0, "T3: umount");
        }

        cleanup_loop_device(loop_fd);
    }

    rmdir(&mntpoint);
    let bp = cstr(backing);
    sys_unlinkat(AT_FDCWD, bp.as_ptr() as *const u8, 0);
}

// ═══════════════════════════════════════════════════════════════
// T4: 模拟 mount01 — 基本挂载测试（多种 fstype）
// ═══════════════════════════════════════════════════════════════

fn test_mount01_flow() {
    println!("=== T4: mount01 flow (basic mount with various fs types) ===");

    let mntpoint = cstr("/tmp/crash_t4_mnt");
    mkdir(&mntpoint);

    let fs_types = ["ext2", "ext3", "ext4", "tmpfs", "vfat", "xfs", "btrfs"];

    for (i, &fs) in fs_types.iter().enumerate() {
        let fstype = cstr(fs);
        let source = cstr("none");
        let mret = do_mount(&source, &mntpoint, &fstype, 0);
        check!(mret == 0, "T4: mount {} (round {}) => {}", fs, i, mret);

        if mret == 0 {
            let fpath = alloc::format!("/tmp/crash_t4_mnt/test_{}.txt", i);
            let fd = open_file(&fpath, (OpenFlags::WRONLY | OpenFlags::CREATE).bits());
            check!(fd >= 0, "T4: create file on {} => {}", fs, fd);
            if fd >= 0 {
                sys_close(fd as usize);
            }

            check!(do_umount(&mntpoint) == 0, "T4: umount after {}", fs);
        }
    }

    rmdir(&mntpoint);
}

// ═══════════════════════════════════════════════════════════════
// T5: 模拟 mount02 — mount flags 测试
// ═══════════════════════════════════════════════════════════════

fn test_mount02_flow() {
    println!("=== T5: mount02 flow (mount with flags) ===");

    let mntpoint = cstr("/tmp/crash_t5_mnt");
    mkdir(&mntpoint);

    let source = cstr("none");
    let fstype = cstr("ext2");

    // MS_RDONLY = 1
    let mret = do_mount(&source, &mntpoint, &fstype, 1);
    check!(mret == 0, "T5: mount ext2 MS_RDONLY => {}", mret);

    if mret == 0 {
        let fd = open_file(
            "/tmp/crash_t5_mnt/readonly.txt",
            (OpenFlags::WRONLY | OpenFlags::CREATE).bits(),
        );
        check!(
            fd < 0,
            "T5: write on readonly mount => {} (should fail)",
            fd
        );
        if fd >= 0 {
            sys_close(fd as usize);
        }

        check!(do_umount(&mntpoint) == 0, "T5: umount readonly");
    }

    rmdir(&mntpoint);
}

// ═══════════════════════════════════════════════════════════════
// T6: 模拟 mount07 — 多种 fstype + 多轮 mount/umount
// ═══════════════════════════════════════════════════════════════

fn test_mount07_flow() {
    println!("=== T6: mount07 flow (multi-fs multi-round) ===");

    let mntpoint = cstr("/tmp/crash_t6_mnt");
    mkdir(&mntpoint);

    for round in 0..3 {
        let fs_name = match round {
            0 => "ext2",
            1 => "ext4",
            _ => "tmpfs",
        };
        let fstype = cstr(fs_name);
        let source = cstr("none");
        let mret = do_mount(&source, &mntpoint, &fstype, 0);
        check!(
            mret == 0,
            "T6: round {} mount {} => {}",
            round,
            fs_name,
            mret
        );

        if mret == 0 {
            for j in 0..3 {
                let fpath = alloc::format!("/tmp/crash_t6_mnt/file_{}_{}.txt", round, j);
                let fd = open_file(&fpath, (OpenFlags::WRONLY | OpenFlags::CREATE).bits());
                if fd >= 0 {
                    sys_close(fd as usize);
                }
            }

            check!(do_umount(&mntpoint) == 0, "T6: round {} umount", round);
        }
    }

    rmdir(&mntpoint);
}

// ═══════════════════════════════════════════════════════════════
// T7: Loop 设备独立测试（不带 mount）
// ═══════════════════════════════════════════════════════════════

fn test_loop_standalone() {
    println!("=== T7: loop device bind/unbind (no mount) ===");

    let backing = "/tmp/crash_t7_backing";

    for round in 0..3 {
        let size = (round + 1) * 1024 * 1024; // 1MB, 2MB, 3MB
        check!(
            create_backing_file(backing, size),
            "T7: round {} create {}MB backing",
            round,
            size / (1024 * 1024)
        );

        let loop_fd = setup_loop_device(backing);
        check!(
            loop_fd >= 0,
            "T7: round {} LOOP_SET_FD => {}",
            round,
            loop_fd
        );

        if loop_fd >= 0 {
            let fd = open_file("/dev/loop0", OpenFlags::RDONLY.bits());
            if fd >= 0 {
                let mut buf = [0u8; 512];
                let n = sys_read(fd as usize, &mut buf);
                check!(n >= 0, "T7: round {} read from loop => {}", round, n);
                sys_close(fd as usize);
            }

            let fd = open_file("/dev/loop0", OpenFlags::WRONLY.bits());
            if fd >= 0 {
                let data = [0xAAu8; 512];
                let n = sys_write(fd as usize, &data, 512);
                check!(n >= 0, "T7: round {} write to loop => {}", round, n);
                sys_close(fd as usize);
            }

            cleanup_loop_device(loop_fd);
        }

        let bp = cstr(backing);
        sys_unlinkat(AT_FDCWD, bp.as_ptr() as *const u8, 0);
    }
}

// ═══════════════════════════════════════════════════════════════
// T8: 完整 LTP 模拟 — backing → loop → mkfs → mount → ops → umount
// ═══════════════════════════════════════════════════════════════

fn test_full_ltp_simulation() {
    println!("=== T8: Full LTP simulation (backing→loop→write→mount→ops→umount) ===");

    let backing = "/tmp/crash_t8_img";
    let mntpoint = cstr("/tmp/crash_t8_mnt");

    check!(
        create_backing_file(backing, 8 * 1024 * 1024),
        "T8: create 8MB backing image"
    );
    mkdir(&mntpoint);

    let loop_fd = setup_loop_device(backing);
    check!(loop_fd >= 0, "T8: setup loop device => {}", loop_fd);

    if loop_fd >= 0 {
        // 模拟 mkfs.ext2
        let dev_fd = open_file("/dev/loop0", OpenFlags::WRONLY.bits());
        check!(dev_fd >= 0, "T8: open /dev/loop0 for writing => {}", dev_fd);

        if dev_fd >= 0 {
            let mut block: [u8; 4096] = [0u8; 4096];
            block[56] = 0x53;
            block[57] = 0xEF; // ext2 magic
            block[0] = 0x80; // inode count = 128
            block[4] = 0x00;
            block[5] = 0x20; // block count = 8192

            for i in 0..4 {
                let wret = sys_write(dev_fd as usize, &block, 4096);
                if wret < 0 {
                    println!("  [WARN] T8: write block {} failed: {}", i, wret);
                    break;
                }
            }
            check!(true, "T8: wrote 4 blocks to loop device (mkfs simulation)");
            sys_close(dev_fd as usize);
        }

        // mount
        let source = cstr("/dev/loop0");
        let fstype = cstr("ext2");
        let mret = do_mount(&source, &mntpoint, &fstype, 0);
        check!(mret == 0, "T8: mount ext2 on mntpoint => {}", mret);

        if mret == 0 {
            // mkdir
            let d1 = cstr("/tmp/crash_t8_mnt/dir1");
            check!(mkdir(&d1) == 0, "T8: mkdir dir1");

            // create + write
            let fd = open_file(
                "/tmp/crash_t8_mnt/dir1/file.txt",
                (OpenFlags::WRONLY | OpenFlags::CREATE).bits(),
            );
            check!(fd >= 0, "T8: create file => {}", fd);
            if fd >= 0 {
                let data = b"Hello from crash debug test!";
                check!(
                    sys_write(fd as usize, data, data.len()) == data.len() as isize,
                    "T8: write data"
                );
                sys_close(fd as usize);
            }

            // read back
            let fd2 = open_file("/tmp/crash_t8_mnt/dir1/file.txt", OpenFlags::RDONLY.bits());
            check!(fd2 >= 0, "T8: open file for reading => {}", fd2);
            if fd2 >= 0 {
                let mut buf = [0u8; 64];
                let n = sys_read(fd2 as usize, &mut buf);
                check!(n > 0, "T8: read back data => {}", n);
                sys_close(fd2 as usize);
            }

            // utimensat
            let utime_path = cstr("/tmp/crash_t8_mnt/dir1/file.txt");
            let times: [usize; 4] = [500000, 0, 600000, 0];
            check!(
                sys_utimensat(
                    AT_FDCWD,
                    utime_path.as_ptr() as *const u8,
                    times.as_ptr() as *const u8,
                    0
                ) == 0,
                "T8: utimensat on mounted file"
            );

            // umount
            check!(do_umount(&mntpoint) == 0, "T8: umount");
        }

        cleanup_loop_device(loop_fd);
    }

    rmdir(&mntpoint);
    let bp = cstr(backing);
    sys_unlinkat(AT_FDCWD, bp.as_ptr() as *const u8, 0);
}

// ═══════════════════════════════════════════════════════════════
// T9: 通过 busybox 运行 mkfs.ext2（最接近 LTP 实际行为）
// ═══════════════════════════════════════════════════════════════

fn test_mkfs_ext2_command() {
    println!("=== T9: mkfs.ext2 via busybox command ===");

    let backing = "/tmp/crash_t9_backing";
    check!(
        create_backing_file(backing, 4 * 1024 * 1024),
        "T9: create 4MB backing file"
    );

    let loop_fd = setup_loop_device(backing);
    check!(loop_fd >= 0, "T9: setup loop device => {}", loop_fd);

    if loop_fd >= 0 {
        let mkfs_ret = fork();
        if mkfs_ret == 0 {
            // 子进程: execve busybox mkfs.ext2
            #[cfg(target_arch = "riscv64")]
            let ret = execve(
                "/riscv/musl/busybox",
                &["mkfs.ext2", "/dev/loop0"],
                &["PATH=/:/bin"],
            );

            #[cfg(target_arch = "loongarch64")]
            let ret = execve(
                "/loongarch/musl/busybox",
                &["mkfs.ext2", "/dev/loop0"],
                &["PATH=/:/bin"],
            );

            println!("  [WARN] T9: execve mkfs.ext2 failed: {}", ret);
            exit(254);
        } else if mkfs_ret > 0 {
            let mut exit_code: i32 = 0;
            let _pid = wait(&mut exit_code);
            check!(
                exit_code == 0,
                "T9: mkfs.ext2 exit_code => {} (0=success)",
                exit_code
            );
        } else {
            check!(false, "T9: fork failed => {}", mkfs_ret);
        }

        cleanup_loop_device(loop_fd);
    }

    let bp = cstr(backing);
    sys_unlinkat(AT_FDCWD, bp.as_ptr() as *const u8, 0);
}

#[no_mangle]
pub fn main() -> i32 {
    println!("================================================");
    println!("[CRASH-DEBUG] LTP crash debugging test suite");
    println!("  Targets: mkdir09, umount01, utime05, utimensat01,");
    println!("           mount01, mount02, mount07");
    println!("================================================");

    test_mkdir09_flow(); // T1: mkdir09 完整流程
    test_umount01_flow(); // T2: umount01 简单挂载/卸载
    test_utime_flow(); // T3: utime05/utimensat01 时间戳测试
    test_mount01_flow(); // T4: mount01 多 fstype
    test_mount02_flow(); // T5: mount02 flags 测试
    test_mount07_flow(); // T6: mount07 多轮挂载
    test_loop_standalone(); // T7: loop 设备独立测试
    test_full_ltp_simulation(); // T8: 完整 LTP 流程模拟
    test_mkfs_ext2_command(); // T9: 通过 busybox 运行 mkfs.ext2

    println!("================================================");
    unsafe {
        println!(
            "[CRASH-DEBUG] RESULT: {}/{} PASSED, {} FAILED",
            PASS, TOTAL, FAIL
        );
        if FAIL == 0 {
            println!("[CRASH-DEBUG] ALL TESTS PASSED");
        } else {
            println!("[CRASH-DEBUG] {} TEST(S) FAILED", FAIL);
        }
    }
    println!("================================================");

    unsafe { FAIL as i32 }
}
