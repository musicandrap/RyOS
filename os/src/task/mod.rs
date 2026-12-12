//! 任务管理子系统
//!
//! 凡是涉及任务生命周期的逻辑（创建、上下文切换等）都集中在这个模块里。
//!
//! 全局单例 `TASK_MANAGER`（类型 [`TaskTable`]）掌管系统内的全部任务。
//!
//! 全局数组 `PROCESSORS`（元素类型 [`HartCpu`]）逐核记录各核心当前运行的任务。
//!
//! 全局原子位图按 `pid_max` 为任务分发并回收 tid/pid。
pub mod cap;
pub mod fs;
/// 任务管理器
pub mod manager;
pub mod namespace;
/// 重新设计的任务调度器
pub mod schedule;
pub mod signal;
pub mod task;
mod tid;
pub mod utils;
pub mod vfork;

use crate::fs::{utils::ExecFileReader, vfs::file::open_file, OpenFlags};
use crate::mm::vm::KernVmSpaceHal;
use crate::syscall::SysError;
use alloc::sync::Arc;
use alloc::vec;
#[allow(clippy::module_inception)]
#[allow(rustdoc::private_intra_doc_links)]
use core::sync::atomic::{AtomicI32, Ordering};
use hal::instruction::{Instruction, InstructionHal};
use hal::println;
use lazy_static::*;
use log::*;
use manager::{PROCESS_GROUP_MANAGER, TASK_MANAGER};
use task::{RunState, TaskBlock};

pub use crate::processor::processor::{current_task, current_user_token, HartCpu};
pub use tid::{pid_max, set_pid_max, tid_alloc, TidHandle};
/// 将当前 'Running' 任务挂起，切去执行任务列表里的后继任务。
pub fn suspend_current_and_run_next() {
    // 该功能现由 async_utils 的 yield_now 承担
}
/// initproc 进程的 pid（取值须大于 0）
pub const INITPROC_PID: usize = 1;

// 普通构建的架构 init 路径。AUTOTEST 使用独立的最小启动入口。
#[cfg(target_arch = "riscv64")]
const DEFAULT_INIT_PATH: &str = "/riscv/initproc";
#[cfg(target_arch = "loongarch64")]
const DEFAULT_INIT_PATH: &str = "/loongarch/initproc";

/// ★[决赛·单盘健壮] 实际选定的 init 可执行路径。`add_initproc` 先用非 panic 探测在候选里挑一个确已存在的
///   写入此处，`INITPROC` lazy_static 再据它 `open_file`——从而 lazy_static 只在“路径确已存在”时才首次
///   求值，杜绝官方盘缺我们 autotest 时 `open_file(...).unwrap()` 直接 panic 整机的老问题。
static INIT_EXE_PATH: crate::sync::mutex::SpinNoIrqLock<&'static str> =
    crate::sync::mutex::SpinNoIrqLock::new(DEFAULT_INIT_PATH);

lazy_static! {
    /// 负责拉起用户 shell 的全局首进程。仅在 `add_initproc` 探测确认 `INIT_EXE_PATH` 存在后才首次求值，
    /// 故此处 `open_file` 必成功、不会 panic（消费点 reparent/getppid 亦只在真有用户进程时才触发求值）。
    pub static ref INITPROC: Arc<TaskBlock> = {
        let path = *INIT_EXE_PATH.lock();
        let init_exe = open_file(path, OpenFlags::O_WRONLY).unwrap();
        let image_src = init_exe.clone();
        let elf_reader = ExecFileReader::new(image_src).unwrap();
        let parsed_elf = &xmas_elf::ElfFile::new(&elf_reader).unwrap();
        TaskBlock::new(parsed_elf, Some(init_exe)).unwrap()
    };
}

/// 非 panic 探测某绝对路径是否存在且非否定项。
/// `open_file` 遇缺失中间目录会在内部 `.expect("failed")` panic（file.rs），故探测必须走
/// `global_find_dentry`（Result：缺中间目录=Err、缺叶子=Ok(negative)、命中=Ok(used)）。
fn init_path_exists(path: &str) -> bool {
    matches!(
        crate::fs::vfs::dentry::global_find_dentry(path),
        Ok(d) if d.state() != crate::fs::vfs::DentryState::NEGATIVE
    )
}

/// AUTOTEST 启动入口。测试流程来自编译期内嵌的 `scripts/autotest.sh`，
/// 官方根盘保持只读；盘内只需提供任意一个受支持的 shell/BusyBox。
#[cfg(feature = "autotest")]
fn launch_autotest() -> Result<(), SysError> {
    const SHELL_CANDIDATES: &[&str] = &[
        "/bin/bash",
        "/bin/sh",
        "/busybox",
        "/sdcard/busybox",
        "/bin/busybox",
        "/usr/bin/busybox",
        "/glibc/busybox",
        "/musl/busybox",
        "/riscv/musl/busybox",
        "/loongarch/musl/busybox",
    ];
    const BOOTSTRAP: &str = include_str!("../../../scripts/autotest.sh");

    let shell = SHELL_CANDIDATES
        .iter()
        .copied()
        .find(|path| init_path_exists(path))
        .ok_or(SysError::ENOENT)?;
    let shell_is_busybox = shell.ends_with("busybox");
    let busybox = SHELL_CANDIDATES
        .iter()
        .copied()
        .find(|path| path.ends_with("busybox") && init_path_exists(path))
        .unwrap_or("");

    *INIT_EXE_PATH.lock() = shell;
    let file = open_file(shell, OpenFlags::O_WRONLY).ok_or(SysError::ENOENT)?;
    let reader = ExecFileReader::new(file.clone()).map_err(|_| SysError::EINVAL)?;
    let elf = xmas_elf::ElfFile::new(&reader).map_err(|_| SysError::EINVAL)?;
    let mut argv: alloc::vec::Vec<alloc::vec::Vec<u8>> = if shell_is_busybox {
        vec![
            b"busybox".to_vec(),
            b"sh".to_vec(),
            b"-c".to_vec(),
            BOOTSTRAP.as_bytes().to_vec(),
        ]
    } else {
        vec![
            shell.as_bytes().to_vec(),
            b"-c".to_vec(),
            BOOTSTRAP.as_bytes().to_vec(),
        ]
    };
    // `sh -c SCRIPT NAME ARG...`：脚本中 $1/$2/$3 分别接收 shell、
    // BusyBox 标识和可用 BusyBox 路径。
    argv.push(b"autotest".to_vec());
    argv.push(shell.as_bytes().to_vec());
    argv.push(if shell_is_busybox {
        b"1".to_vec()
    } else {
        b"0".to_vec()
    });
    argv.push(busybox.as_bytes().to_vec());
    let envp: alloc::vec::Vec<alloc::vec::Vec<u8>> = vec![
        b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/glibc:/musl:/sdcard"
            .to_vec(),
        b"HOME=/root".to_vec(),
    ];

    let exec_result = crate::utils::async_utils::block_on(INITPROC.exec(
        &elf,
        Some(file),
        shell.as_bytes(),
        None,
        None,
        None,
        argv,
        envp,
    ));
    {
        let kvm = crate::mm::KVMSPACE.lock();
        #[cfg(all(target_arch = "riscv64", feature = "smp"))]
        crate::smp::tlb::set_current_asid(0);
        kvm.enable();
        #[cfg(feature = "smp")]
        crate::smp::tlb::clear_park();
    }
    exec_result?;

    TASK_MANAGER.add_task(&INITPROC);
    PROCESS_GROUP_MANAGER.add_group(&INITPROC);
    schedule::spawn_user_task(INITPROC.clone());
    Ok(())
}

/// 启动标准 Linux 根盘中的交互 BusyBox shell。
///
/// 该入口只在显式 `INTERACTIVE=1` 构建中存在。它复用与官方 busybox 启动相同的
/// `TaskBlock::exec` 和 KVM 恢复协议，但不运行任何测试脚本，也不修改磁盘布局。
/// 候选路径按标准发行版优先、竞赛盘兼容路径兜底；全部缺失时返回 ENOENT，随后由
/// `add_initproc` 的侦察分支打印真实根目录。
#[cfg(feature = "interactive")]
fn launch_interactive() -> Result<(), SysError> {
    #[cfg(target_arch = "riscv64")]
    const SHELL_CANDIDATES: &[&str] = &[
        "/busybox",
        "/sdcard/busybox",
        "/bin/busybox",
        "/usr/bin/busybox",
        "/glibc/busybox",
        "/musl/busybox",
        "/riscv/musl/busybox",
    ];
    #[cfg(target_arch = "loongarch64")]
    const SHELL_CANDIDATES: &[&str] = &[
        "/busybox",
        "/sdcard/busybox",
        "/bin/busybox",
        "/usr/bin/busybox",
        "/glibc/busybox",
        "/musl/busybox",
        "/loongarch/musl/busybox",
    ];

    let shell = SHELL_CANDIDATES
        .iter()
        .copied()
        .find(|path| init_path_exists(path))
        .ok_or(SysError::ENOENT)?;

    *INIT_EXE_PATH.lock() = shell;
    let file = open_file(shell, OpenFlags::O_WRONLY).ok_or(SysError::ENOENT)?;
    let reader = ExecFileReader::new(file.clone()).map_err(|_| SysError::EINVAL)?;
    let elf = xmas_elf::ElfFile::new(&reader).map_err(|_| SysError::EINVAL)?;
    let argv: alloc::vec::Vec<alloc::vec::Vec<u8>> =
        vec![b"busybox".to_vec(), b"sh".to_vec(), b"-i".to_vec()];
    let envp: alloc::vec::Vec<alloc::vec::Vec<u8>> = vec![
        b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/glibc:/musl:/sdcard"
            .to_vec(),
        b"HOME=/root".to_vec(),
        b"USER=root".to_vec(),
        b"LOGNAME=root".to_vec(),
        b"TERM=vt100".to_vec(),
        // 交互 shell 的行编辑器只有在 UTF-8 locale 下才会按字符而非按字节
        // 维护光标和退格；否则删除中文会留下半个 UTF-8 序列交给 exec。
        b"LANG=C.UTF-8".to_vec(),
        b"LC_ALL=C.UTF-8".to_vec(),
        b"SHELL=/bin/sh".to_vec(),
        b"GIT_SSL_NO_VERIFY=true".to_vec(),
    ];

    let exec_result = crate::utils::async_utils::block_on(INITPROC.exec(
        &elf,
        Some(file),
        shell.as_bytes(),
        None,
        None,
        None,
        argv,
        envp,
    ));
    {
        let kvm = crate::mm::KVMSPACE.lock();
        #[cfg(all(target_arch = "riscv64", feature = "smp"))]
        crate::smp::tlb::set_current_asid(0);
        kvm.enable();
        #[cfg(feature = "smp")]
        crate::smp::tlb::clear_park();
    }
    exec_result?;

    if init_path_exists("/root") {
        if let Ok(root) = crate::fs::vfs::dentry::global_find_dentry("/root") {
            INITPROC.set_cwd(root);
        }
    }
    println!("[INIT] interactive mode: {} sh -i", shell);
    TASK_MANAGER.add_task(&INITPROC);
    PROCESS_GROUP_MANAGER.add_group(&INITPROC);
    schedule::spawn_user_task(INITPROC.clone());
    Ok(())
}

/// 执行编译期嵌入内核的现场诊断脚本。
///
/// 探针正文来自宿主机 `PROBE_FILE`，以 `sh -c` 参数进入用户栈；既不要求官方盘
/// 预装我方脚本，也不会把脚本写进根文件系统。探针若需要临时文件，应使用 tmpfs `/tmp`。
#[cfg(feature = "field_probe")]
fn launch_field_probe() -> Result<(), SysError> {
    const PROBE: &str = include_str!(env!("RYOS_PROBE_FILE"));
    const PROBE_NAME: &str = match option_env!("RYOS_PROBE_NAME") {
        Some(name) => name,
        None => "embedded-probe.sh",
    };
    const PROBE_ARG: &str = match option_env!("RYOS_PROBE_ARG") {
        Some(value) => value,
        None => "",
    };
    // Keep this aligned with Linux MAX_ARG_STRLEN (32 pages).  The probe is
    // one `sh -c` argument; 64 KiB was an artificial field-test ceiling and
    // rejected the architecture-neutral batch runner before exec reached the
    // normal 128 KiB per-string boundary.
    const MAX_PROBE_BYTES: usize = crate::config::PAGE_SIZE * 32;
    const SHELL_CANDIDATES: &[&str] = &[
        "/bin/bash",
        "/bin/sh",
        "/busybox",
        "/sdcard/busybox",
        "/bin/busybox",
        "/usr/bin/busybox",
        "/glibc/busybox",
        "/musl/busybox",
        "/riscv/musl/busybox",
        "/loongarch/musl/busybox",
    ];

    if PROBE.is_empty() || PROBE.len() > MAX_PROBE_BYTES || PROBE.as_bytes().contains(&0) {
        return Err(SysError::EINVAL);
    }
    let shell = SHELL_CANDIDATES
        .iter()
        .copied()
        .find(|path| init_path_exists(path))
        .ok_or(SysError::ENOENT)?;

    *INIT_EXE_PATH.lock() = shell;
    let file = open_file(shell, OpenFlags::O_WRONLY).ok_or(SysError::ENOENT)?;
    let reader = ExecFileReader::new(file.clone()).map_err(|_| SysError::EINVAL)?;
    let elf = xmas_elf::ElfFile::new(&reader).map_err(|_| SysError::EINVAL)?;
    let argv: alloc::vec::Vec<alloc::vec::Vec<u8>> = if shell.ends_with("busybox") {
        vec![
            b"busybox".to_vec(),
            b"sh".to_vec(),
            b"-c".to_vec(),
            PROBE.as_bytes().to_vec(),
        ]
    } else {
        vec![
            shell.as_bytes().to_vec(),
            b"-c".to_vec(),
            PROBE.as_bytes().to_vec(),
        ]
    };
    let mut envp: alloc::vec::Vec<alloc::vec::Vec<u8>> = vec![
        b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/glibc:/musl:/sdcard:/root/.cargo/bin".to_vec(),
        b"HOME=/root".to_vec(),
        b"USER=root".to_vec(),
        b"LOGNAME=root".to_vec(),
        b"TERM=vt100".to_vec(),
        b"SHELL=/bin/sh".to_vec(),
        b"RYOS_FIELD_PROBE=1".to_vec(),
    ];
    if !PROBE_ARG.is_empty() {
        let mut value = b"RYOS_PROBE_ARG=".to_vec();
        value.extend_from_slice(PROBE_ARG.as_bytes());
        envp.push(value);
    }

    let exec_result = crate::utils::async_utils::block_on(INITPROC.exec(
        &elf,
        Some(file),
        shell.as_bytes(),
        None,
        None,
        None,
        argv,
        envp,
    ));
    {
        let kvm = crate::mm::KVMSPACE.lock();
        #[cfg(all(target_arch = "riscv64", feature = "smp"))]
        crate::smp::tlb::set_current_asid(0);
        kvm.enable();
        #[cfg(feature = "smp")]
        crate::smp::tlb::clear_park();
    }
    exec_result?;

    if let Ok(tmp) = crate::fs::vfs::dentry::global_find_dentry("/tmp") {
        INITPROC.set_cwd(tmp);
    }
    println!(
        "[FIELD_PROBE] begin name={} bytes={} shell={}",
        PROBE_NAME,
        PROBE.len(),
        shell
    );
    TASK_MANAGER.add_task(&INITPROC);
    PROCESS_GROUP_MANAGER.add_group(&INITPROC);
    schedule::spawn_user_task(INITPROC.clone());
    Ok(())
}

/// 扫描构建只遍历根文件系统并关机，不进入任何用户态启动分流。
#[cfg(feature = "scan")]
pub fn add_initproc() {
    #[cfg(feature = "smp")]
    hal::console::console_set_async(false);
    crate::fs::vfs::file::field_scan_dump();
    unsafe { Instruction::shutdown(false) };
}

/// 内嵌探针构建只运行宿主机指定的脚本文本，失败时明确关机，不回退到其他入口。
#[cfg(all(not(feature = "scan"), feature = "field_probe"))]
pub fn add_initproc() {
    match launch_field_probe() {
        Ok(()) => {}
        Err(error) => {
            #[cfg(feature = "smp")]
            hal::console::console_set_async(false);
            println!("[FIELD_PROBE] launch failed: {:?}", error);
            unsafe { Instruction::shutdown(true) };
        }
    }
}

/// 将 init 进程注册进各管理器。分流顺序：
///   ① 显式 interactive 构建 → 从标准/竞赛 busybox 路径启动交互 shell；
///   ② AUTOTEST 构建 → 执行编译期内嵌的 `scripts/autotest.sh`；
///   ③ 普通构建 → 启动架构对应的 initproc；
///   ④ 启动失败时 → 打印简短错误后干净关机。
#[cfg(all(not(feature = "scan"), not(feature = "field_probe")))]
pub fn add_initproc() {
    // [perfdiag] 拉起任务状态普查任务（见 perf_task_census_loop 的 doc）。
    // 这里是全内核唯一既能拿到 executor 已就绪（本函数自身就跑在内核任务里）
    // 又属本 agent 独占文件的落点。生产构建整块不编译，字节不变。
    // 追加 `feature = "smp"`：普查依赖 `spawn_kernel_task_pinned` 与
    // `try_unwrap_with_mut_task_queue`，两者都是 smp 专属；原先只 gate perfdiag
    // 会让 PERFDIAG=1 的单核构建直接编译不过。
    #[cfg(all(feature = "perfdiag", feature = "smp"))]
    schedule::spawn_kernel_task_pinned(0, perf_task_census_loop());
    // 显式 diag 诊断构建每 30 秒报告一次堆、帧和页缓存水位；正式构建整块不编译。
    // 它用于区分“真实内存增长”和“任务/地址空间未及时释放”，不参与性能墙钟。
    #[cfg(all(feature = "smp", feature = "diag"))]
    schedule::spawn_kernel_task_pinned(0, mem_report_loop());
    // 取证硬看门狗(120s 强制关机)与观测解耦:只有 MEMDIAG=1 取证构建才拉起——
    //   正式跑题二数千秒,带上它必然中途断电归零(差点随上一版提交出去)。
    #[cfg(all(feature = "smp", feature = "memdiag"))]
    schedule::spawn_kernel_task_pinned(0, diag_watchdog_loop());
    // ① 现场赛/陌生根盘的显式交互入口。feature 关闭时整段不进入正式二进制。
    #[cfg(feature = "interactive")]
    match launch_interactive() {
        Ok(()) => return,
        Err(e) => println!(
            "[INIT] interactive launch failed ({:?}), falling through",
            e
        ),
    }
    // ② AUTOTEST 不扫描官方题目，只执行编译期内嵌的可配置测试流程。
    #[cfg(feature = "autotest")]
    match launch_autotest() {
        Ok(()) => return,
        Err(error) => println!("[INIT] autotest launch failed: {:?}", error),
    }

    // ③ 普通构建选择架构 initproc。AUTOTEST 不得回退到本地 initproc，
    // 否则官方脚本缺失会被伪装成一次普通启动。
    #[cfg(not(feature = "autotest"))]
    if init_path_exists(DEFAULT_INIT_PATH) {
        *INIT_EXE_PATH.lock() = DEFAULT_INIT_PATH;
        println!("[INIT] launching init from {}", DEFAULT_INIT_PATH);
        TASK_MANAGER.add_task(&INITPROC);
        PROCESS_GROUP_MANAGER.add_group(&INITPROC);
        schedule::spawn_user_task(INITPROC.clone());
        return;
    }
    // ④ 兜底：未知盘/不完整官方盘 → 简短报错后关机。
    // smp 下 add_initproc 运行在 console_set_async(true) 之后的内核任务里，
    // println 默认入异步 ring、shutdown 会在 flusher 排空前断电；故先切回同步控制台。
    //    非 smp 控制台恒同步、无此函数。
    #[cfg(feature = "smp")]
    hal::console::console_set_async(false);
    println!("[INIT] no valid entry; shutting down");
    unsafe { Instruction::shutdown(false) };
}

/// [内存实时报告] 每 10 秒打印一次**内核自己记账的**真实内存占用。
///
/// 动机:宿主侧 `docker stats` 看到的是 QEMU 进程 RSS,那是"guest 累计摸过多少不同物理页"
/// 的【高水位】—— guest 帧分配器回收复用后 RSS 也不会回落,因此**严重高估**真实占用,
/// 无法回答"还剩多少余量""会不会 OOM"。这里直接读内核自己的记账,给出准确值。
///
/// 字段:
/// * frames  已用/总物理帧(4KiB 一帧)—— 这是判断 OOM 风险的唯一准绳
/// * cache   页缓存占用的帧数(可回收,内存紧张时会被 direct reclaim 逐出)
/// * heap    内核堆已分配/总容量
///
/// 开销:每 10 秒一次几个原子读 + 一行 println,可忽略。
/// [DIAG·临时取证] 内核侧硬看门狗：到点无条件断电，**完全不依赖用户态**。
///
/// 前因：2026-07-26 官方 LA 上用户态 `timeout -s KILL 60` 准时打响（子进程都收到了信号），
/// 但随后外层 shell 自己卡在 wait 上不返回，于是没有任何东西能让 QEMU 退出，心跳一路刷了
/// 220 秒以上，白白占满评测窗口。用户态已经死了却还指望它自杀，是设计错误。
/// 取证结束、恢复正式流程时须整块删除（正式跑题二耗时数千秒，绝不能带上）。
#[cfg(all(feature = "smp", feature = "memdiag"))]
async fn diag_watchdog_loop() {
    use core::time::Duration;
    // 时限按官方机实测收紧：题一 5 秒内跑完、卡死也在 10 秒内成型，
    // 原来的 600s 纯属浪费评测窗口。120s 已是 20 倍余量。
    const DEADLINE_SECS: u64 = 120;
    const STEP_SECS: u64 = 5;
    let mut elapsed = 0u64;
    while elapsed < DEADLINE_SECS {
        crate::timer::timed_task::ksleep(Duration::from_secs(STEP_SECS)).await;
        elapsed += STEP_SECS;
        crate::println!("[DIAG watchdog] {}s / {}s", elapsed, DEADLINE_SECS);
        // 每 10 秒一次全系统普查：谁存在、什么状态、卡在哪个系统调用、各核队列多长。
        // 这是本轮取证最广的那张网——系统一旦楔死，这里必定指出"谁在等什么"。
        if elapsed % 10 == 0 {
            //            crate::diag::wide::census_dump("wd");
            //            crate::diag::wide::blk_counters_dump("wd");
            //            crate::diag::wide::placeholder_dump("wd");
            //            crate::diag::wide::wake_latency_dump("wd");
            //            crate::diag::wide::pie_dump("wd");
            //            crate::diag::wide::wfi_reason_dump("wd");
            //            crate::diag::wide::block_attrib_dump("wd");
            //            crate::diag::wide::page_cache_dump("wd");
            //            crate::diag::wide::timer_overshoot_dump("wd");
            //            crate::diag::wide::sync_io_dump("wd");
            //            crate::diag::wide::net_counters_dump("wd");
        }
    }
    crate::println!("[DIAG watchdog] 到达 {}s 硬上限，强制关机", DEADLINE_SECS);
    // 切回同步控制台，保证上面这行真的落到 UART 再断电。
    #[cfg(feature = "smp")]
    hal::console::console_set_async(false);
    unsafe { Instruction::shutdown(false) };
}

#[cfg(all(feature = "smp", feature = "diag"))]
async fn mem_report_loop() {
    use core::time::Duration;
    const MIB: usize = 1024 * 1024;
    loop {
        // 30s 一拍:比取证版(10s)降频 3×,压低与判分行的交错面,走势判断依然够用。
        crate::timer::timed_task::ksleep(Duration::from_secs(30)).await;
        let total = crate::mm::allocator::total_frames();
        let free = crate::mm::allocator::remaining_frames();
        let used = total.saturating_sub(free);
        let cache = crate::fs::page::reclaim::PAGE_RECLAIM.total_pages();
        // 复用既有的 heap_stats():(user 请求量, actual 实占, total 容量)。取 actual 才是真实占用。
        let (_hu, heap_used, heap_total) = crate::mm::allocator::heap_stats();
        // ★[2026-07-26 并行度探针] 每拍采一次"此刻有多少核在干活、还有多少活排着"。
        //   动机:phase-2 的 cargo 不输出进度条,日志里【无法反推并行度】,只能靠匿名页
        //   估算(0.88× 那个数就是这么来的,精度很差)。而"低并行时多核税照收"这一类
        //   问题——退出全核击落、8 核定时器 SBI、空闲核窃取自旋——全都需要先知道
        //   真实并行度才能定价。一次快照只读 has_current + try_lock 队列长,不阻塞。
        //   busy/nr 是瞬时采样(30s 一次),看趋势不看单点。
        let (mut busy, mut queued, mut unknown) = (0usize, 0usize, 0usize);
        let ncpu = crate::mm::nr_cpus().min(hal::board::MAX_PROCESSORS);
        for c in 0..ncpu {
            let p = unsafe { &crate::processor::processor::PROCESSORS[c] };
            if p.has_current() {
                busy += 1;
            }
            match p.try_unwrap_with_mut_task_queue(|q| q.len()) {
                Some(n) => queued += n,
                None => unknown += 1, // try_lock 失败:未知,绝不当 0(否则读成"队列空")
            }
        }
        let steal = crate::processor::processor::STEALABLE_RUNNABLES
            .load(core::sync::atomic::Ordering::Relaxed);
        // [取数] 缺页构成随 [MEM] 一起打：pie_dump 早先随其它周期性 dump 一并注释掉了，
        //   导致匿名读/写拆分计数器加了却永远不输出（本轮实测踩到，白跑一轮）。
        //   挂在这里最稳：只要 [MEM] 在打，它就在。
        crate::diag::wide::pie_dump("m");
        crate::println!(
            "[MEM] frames {}/{} MiB ({}%)  free {} MiB  cache {} MiB  heap {}/{} MiB  \
             busy {}/{} queued {}{} steal {}",
            used * 4096 / MIB,
            total * 4096 / MIB,
            if total == 0 { 0 } else { used * 100 / total },
            free * 4096 / MIB,
            cache * 4096 / MIB,
            heap_used / MIB,
            heap_total / MIB,
            busy,
            ncpu,
            queued,
            if unknown > 0 { "?" } else { "" },
            steal,
        );
    }
}

/// [perfdiag] 任务状态普查（纯观测，零调度/业务行为改动）。
///
/// # 为什么推翻上一版：`RunState` 不是任务状态机
///
/// 上一版按 `TaskBlock::task_status`(RunState 六态) 分桶，实测输出
/// `running=7.00 runnable=0 futex=0 io=0 sleep=0 other=34.72`——分类整体失效。根因不是
/// 桶分错了，而是**这个字段本身不是调度状态**：
/// * 新任务初值 `Ready`(task.rs)，此后全内核**没有任何一处**把它写回 `Ready`
///   （`set_ready()` 只有 fs/page 的同名页状态在用），所以 `Ready` ≈「出生后从未在
///   插桩阻塞点阻塞过」，`runnable=0` 只说明任务都至少阻塞过一次；
/// * `set_running()` 只在各阻塞点「等完了」时置位，与「此刻正被某核 poll」无关；
/// * `set_uninterruptable()` 全内核零调用点；
/// * `Interruptable` 只在显式 `set_interruptable()` 的阻塞点置位，而
///   eventfd/MQ/UART/socket 等待路径压根没标（task.rs 自己的注释即承认这点）。
///
/// # 阻塞原因：内核确实拿不到（故走方案 B）
///
/// 本内核是 async 内核，任务挂起 = 外层 future 返回 `Poll::Pending`，**没有任何字段
/// 记录"挂在什么上"**。唯一带原因的字段是 `TaskBlock::perf_wait_reason`，但全内核只有
/// 三个埋点（`trap/mod.rs` 的 FileRead、`syscall/fs.rs` 的 read/write），futex / ppoll /
/// wait4 一个都没有，且它还叠了 `wait_should_sample` 的抽样闸门。拿它给全体任务贴标签
/// 只会产出"看着精确、实则 98% 缺失且含陈旧值"的假分类。因此本探针**不再输出
/// futex/io 两桶**，宁给四个确切量，不给六个臆测量。
///
/// # 六个输出量的确切含义（`[PX] census2` 行）
///
/// | 键 | 含义 | 精度 |
/// |---|---|---|
/// | `total`  | `TASK_MANAGER` 登记的任务数（含未被 wait4 回收的僵尸） | 确切 |
/// | `oncpu`  | 此刻 `HartCpu::current` 为 `Some` 的核数 = 正被 poll 的**用户**任务数 | 确切±1 |
/// | `queued` | 各核就绪队列(rt+local+stealable)里排队的 `Runnable` 数 | 下界 |
/// | `susp`   | `total-zomb-stop-oncpu-queued`：挂在某个 future 上、既不在跑也不在队列 | 下界 |
/// | `zomb`   | `RunState::Zombie`：`do_exit` 尾部置位，是权威终态 | 确切 |
/// | `stop`   | `RunState::Stopped`：**被 SIGSTOP 挂停**，不是 nanosleep 睡眠 | 确切 |
///
/// 精度脚注：
/// * `oncpu` 读的是别核 `HartCpu::current` 槽位的 `is_some()`——单个 8 字节 `Option<Arc>`
///   槽的空/非空判定，**绝不解引用**，故不可能悬垂；最坏是与该核 switch_in/out 擦肩
///   而过导致 ±1。内核任务（`KernTaskFut`）的 poll 不设 `current`，故不计入 `oncpu`
///   ——正确，因为它们也不在任务表里。
/// * `queued` 用 `try_lock`，抢不到的核按 0 计并计入 `qmiss`，所以只会**偏小**。
///   它数的是 `Runnable`，其中包含少量内核任务（writeback / net pump / 本普查自身等），
///   这些不在任务表里，于是 `susp` 的减法会多减一点 → `susp` 是下界。
/// * 三个"确切"量都取自各自的权威写点，与 executor 无关，不受上述 RunState 缺陷影响。
///
/// # 不拖慢调度的四重保证
/// 1. **固定核**：`spawn_kernel_task_pinned(0, ..)` 钉在 0 号核，不进 stealable 队列、
///    不踢空闲核、不制造 Resched IPI 风暴；
/// 2. **低频**：1 Hz 采样、16 拍（=16 s，与 `perf::reporter_loop` 同频）打一行。
///    单拍成本 ≈ 8 次 `try_lock` + N_task 次 `AtomicU8` 读（实测 N≈40）≈ 亚微秒，
///    占空比 ~1e-6。之所以不像 reporter 那样 16 s 才采一次：n=1 的窗口里
///    avg/max 全是同一个瞬时值，噪声大到没法判读；
/// 3. **全 try_lock**：逐核队列扫描走 `try_unwrap_with_mut_task_queue`（内部即
///    `try_lock()?`），拿不到立刻放弃本核、不自旋不等待，因此不可能改变"谁先跑"；
/// 4. **最短临界区 + 零共享**：任务表走 `for_each_task_noalloc`（读锁下直接迭代，不 clone
///    Arc、不堆分配），回调内只做一次原子读且绝不再取任何锁；窗口累计全在本 future 的
///    栈上（普通 `u64`），**没有引入任何全局原子**——不重蹈 `IDLE_MASK` 的覆辙。
///    注：`SpinSmpRwLock` 没有 `try_rlock`（`sync/mutex` 非本 agent 文件），故用
///    `rlock` + 极短临界区替代「拿不到就跳过」；1 Hz 下挡住 fork/exit 写者的时间可忽略。
#[cfg(all(feature = "perfdiag", feature = "smp"))]
async fn perf_task_census_loop() {
    use crate::processor::processor::PROCESSORS;
    use core::time::Duration;
    use hal::board::MAX_PROCESSORS;

    /// 每窗口的采样拍数（1 Hz × 16 = 16 s，与 perf 汇报器同频）。
    const PER_REPORT: u64 = 16;
    /// 整数百分位均值：sum/n 放大 100 倍，避免在 no_std 里引入浮点（同 perf.rs 口径）。
    fn avg_x100(sum: u64, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            sum.wrapping_mul(100) / n
        }
    }

    // 窗口累计：全部是本 future 私有的栈变量，无任何跨核共享。
    let (mut n, mut qmiss) = (0u64, 0u64);
    let (mut s_total, mut s_oncpu, mut s_queued) = (0u64, 0u64, 0u64);
    let (mut s_susp, mut s_zomb, mut s_stop) = (0u64, 0u64, 0u64);
    let (mut m_total, mut m_oncpu, mut m_queued) = (0u64, 0u64, 0u64);
    let (mut m_susp, mut m_zomb, mut m_stop) = (0u64, 0u64, 0u64);
    loop {
        crate::timer::timed_task::ksleep(Duration::from_secs(1)).await;

        // ── ① 逐核扫描（不持任务表锁，全程 try_lock）────────────────────────
        // ncpu 每拍重取：副核可能尚未全部上线；打印用的是本拍这一次的值。
        let ncpu = crate::mm::nr_cpus().min(MAX_PROCESSORS);
        let (mut oncpu, mut queued) = (0usize, 0usize);
        for c in 0..ncpu {
            // 只做 is_some 判定，不解引用 Arc；与 runq_probe::sample 同款跨核只读访问。
            if unsafe { PROCESSORS[c].has_current() } {
                oncpu += 1;
            }
            match unsafe { PROCESSORS[c].try_unwrap_with_mut_task_queue(|q| q.len()) } {
                Some(len) => queued += len,
                None => qmiss += 1,
            }
        }

        // ── ② 任务表遍历（读锁 + 每任务一次原子读，回调内不取其它锁）────────
        let (mut total, mut zomb, mut stop) = (0usize, 0usize, 0usize);
        // ★[僵尸定性] 实测僵尸单调爬升（3→120，约 1 个/crate），而活任务数恒定 ——
        //   是无界泄漏而非"父进程还没来得及 wait"。全仓 `remove_task` 只有 3 个调用点，
        //   `do_exit` 自己不摘表，唯一正常出口是父进程 reap。两个候选根因：
        //     ① 孤儿被 INITPROC 领养而 init 不 wait4(-1) → 永久滞留（能解释线性增长）
        //     ② 非组长线程退出不摘表 → 已确证存在但**有界**（随整进程 reap 一起摘）
        //   `is_leader` + `parent tid` 两个字段即可判定：leader 且父为 INITPROC ⇒ ①；
        //   非 leader 占多数 ⇒ ②。只打前 ZOMB_SAMPLE 条，避免刷爆串口。
        let mut zomb_leader = 0usize;
        let mut zomb_orphan = 0usize; // 父已消失（Weak 升级失败）或父即 initproc
        const ZOMB_SAMPLE: usize = 6;
        let mut zomb_shown = 0usize;
        TASK_MANAGER.for_each_task_noalloc(|t| {
            total += 1;
            match t.get_status() {
                // 这两态取自各自的权威写点（do_exit / SIGSTOP），可直接采信。
                RunState::Zombie => {
                    zomb += 1;
                    let is_leader = t.is_leader();
                    if is_leader {
                        zomb_leader += 1;
                    }
                    // parent 是 Weak：升级失败即父已被回收 ⇒ 该僵尸已是孤儿，
                    // 若 init 不收尸就会永久滞留，正是候选 ① 的指纹。
                    let ptid = t.parent().and_then(|w| w.upgrade()).map(|p| p.gettid());
                    let orphan = ptid.is_none_or(|p| p == crate::task::INITPROC_PID);
                    if orphan {
                        zomb_orphan += 1;
                    }
                    if zomb_shown < ZOMB_SAMPLE {
                        zomb_shown += 1;
                        log::error!(
                            "[PX] zomb-detail tid={} pid={} leader={} parent={:?}",
                            t.gettid(),
                            t.pid(),
                            is_leader,
                            ptid
                        );
                    }
                }
                RunState::Stopped => stop += 1,
                // 其余四态由 RunState 表达，但语义已被证伪（见 doc），一律不分类。
                _ => {}
            }
        });
        log::error!(
            "[PX] zomb-cls total={} leader={} orphan={}",
            zomb,
            zomb_leader,
            zomb_orphan
        );

        // ── ③ 收敛：susp 由减法得出，故是下界 ──────────────────────────────
        let susp = total
            .saturating_sub(zomb)
            .saturating_sub(stop)
            .saturating_sub(oncpu)
            .saturating_sub(queued);

        // ★[尾部塌陷·按秒取证] 核占用掉到不足半数时按秒直报——16s 聚合会把
        //   分钟级塌陷的细节糊掉。这是回答"后期为何变慢"的判据（不猜、看数据）：
        //     queued>0 而 oncpu<ncpu ⇒ 有可运行任务却没铺到空闲核 = 饿死/串行化（我们的设计问题）；
        //     queued==0 且 susp 小    ⇒ 可运行任务本就只剩这几个 = 依赖图收敛的固有串行（非内核锅）；
        //     queued==0 且 susp 大    ⇒ 活都挂在 future 上等唤醒（阻塞源问题）。
        //   正常编译期 idle≈0（oncpu≈ncpu），故本行平时不触发、只在真塌陷时出声。
        if oncpu * 2 < ncpu {
            log::error!(
                "[PX] lowocc oncpu={}/{} queued={} susp={} zomb={} total={}",
                oncpu,
                ncpu,
                queued,
                susp,
                zomb,
                total
            );
        }

        let (total, oncpu, queued) = (total as u64, oncpu as u64, queued as u64);
        let (susp, zomb, stop) = (susp as u64, zomb as u64, stop as u64);
        s_total += total;
        m_total = m_total.max(total);
        s_oncpu += oncpu;
        m_oncpu = m_oncpu.max(oncpu);
        s_queued += queued;
        m_queued = m_queued.max(queued);
        s_susp += susp;
        m_susp = m_susp.max(susp);
        s_zomb += zomb;
        m_zomb = m_zomb.max(zomb);
        s_stop += stop;
        m_stop = m_stop.max(stop);
        n += 1;
        if n < PER_REPORT {
            continue;
        }

        // 自带图例，避免读者按 perf.rs 里那套旧桶名去解读本行。
        println!(
            "[PX] census2 n={} cores={} qmiss={} fmt=avgx100/max \
total={}/{} oncpu={}/{} queued={}/{} susp={}/{} zomb={}/{} stop={}/{}",
            n,
            ncpu,
            qmiss,
            avg_x100(s_total, n),
            m_total,
            avg_x100(s_oncpu, n),
            m_oncpu,
            avg_x100(s_queued, n),
            m_queued,
            avg_x100(s_susp, n),
            m_susp,
            avg_x100(s_zomb, n),
            m_zomb,
            avg_x100(s_stop, n),
            m_stop,
        );
        n = 0;
        qmiss = 0;
        s_total = 0;
        s_oncpu = 0;
        s_queued = 0;
        s_susp = 0;
        s_zomb = 0;
        s_stop = 0;
        m_total = 0;
        m_oncpu = 0;
        m_queued = 0;
        m_susp = 0;
        m_zomb = 0;
        m_stop = 0;
    }
}

// ── 读数指引 ────────────────────────────────────────────────────────────────
//
// 本探针**不再调用** `crate::diag::perf::record_task_census`，故旧的
// `[PX] census ... running/runnable/futex/io/other/sleep` 行会整行消失（汇报器在
// `TaskCensusSamples == 0` 时跳过该分区），取而代之的是 `[PX] census2`。这是刻意的：
// perf.rs 的 `CENSUS_NAMES` 是六个写死的桶名，而其中 futex/io 两桶本内核根本产不出真值；
// 与其把 susp/zomb 塞进叫 `futex`/`io` 的槽位再附一张换算表，不如让本探针自带图例。
// （`grep '\[PX\] census'` 仍能匹配 `census2`，脚本无需改。）
//
// 判读：
// * `oncpu + queued ≪ 8` 而 `susp` 很大 ⇒ 活确实都挂在 future 上（阻塞源问题）；
// * `queued` 常年 >0 而 `oncpu < 8` ⇒ 有活没铺到空闲核（与 `[PX] idle` 的
//   `entry_runnable[1]` 占 25.05% 互证，锅在 work-stealing 唤醒/捞取延迟）；
// * `qmiss` 应远小于 `n*cores`；若同量级，说明队列锁常年被占，`queued` 的下界很松，
//   此时应以 `[PX] idle` 的事件驱动读数为准。
//
// 想要真正的 futex/io 分类，需要**在阻塞点本身**埋点，那些文件不属本 agent：
// * `os/src/syscall/futex.rs`(futex_wait)、`os/src/syscall/io.rs`(ppoll/epoll)、
//   `os/src/syscall/process.rs`(wait4) 各加一行 `let _g = task.perf_wait_scope(reason);`
//   （RAII，drop 即结束，`PerfWaitGuard` 已存在于 task.rs），并把
//   `perf_wait_begin` 里的 reason 记录改成无闸门无条件写；
// * 或更省：在这三处各加一个**每核**（不是全局！）waiter 计数器，普查时只读不 RMW。
// 两者都只有几行，但都在别人的文件里，故此处只提建议不动手。

/// 辅助宏：针对 Shared<T> 字段一次性生成 with_xxx / with_mut_xxx 系列方法
#[macro_export]
macro_rules! generate_with_methods {
    ($($name:ident : $ty:ty),+) => {
        paste::paste! {
            $(
                #[allow(unused)]
                /// 锁住 Shared<$ty> 后，把内部值的只读引用交给闭包并回传其结果
                pub fn [<with_ $name>]<T>(&self, op: impl FnOnce(&$ty) -> T) -> T {
                    let guard = self.$name.lock();
                    op(&guard)
                }
                #[allow(unused)]
                /// 锁住 Shared<$ty> 后，把内部值的可变引用交给闭包并回传其结果
                pub fn [<with_mut_ $name>]<T>(&self, op: impl FnOnce(&mut $ty) -> T) -> T {
                    let mut guard = self.$name.lock();
                    op(&mut guard)
                // ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/task/mod.rs
                }
            )+
        }
    };
}

#[macro_export]
macro_rules! generate_option_with_methods {
    ($($name:ident : $ty:ty),+) => {
        paste::paste! {
            $(
                #[allow(unused)]
                /// 针对 Option<Shared<$ty>>：解包后锁住，把只读引用交给闭包并回传结果
                pub fn [<with_ $name>]<T>(&self, op: impl FnOnce(&$ty) -> T) -> T {
                    let inner = self.$name.as_ref().unwrap();
                    let guard = inner.lock();
                    op(&guard)
                }
                #[allow(unused)]
                /// 针对 Option<Shared<$ty>>：解包后锁住，把可变引用交给闭包并回传结果
                pub fn [<with_mut_ $name>]<T>(&self, op: impl FnOnce(&mut $ty) -> T) -> T {
                    let inner = self.$name.as_ref().unwrap();
                    let mut guard = inner.lock();
                    op(&mut guard)
                }
            )+
        }
    };
}

#[macro_export]
/// 辅助宏：为 SpinNoIrqLock<T> 字段批量产出取值器与 set_xxx 写入器
/// 前提：T 实现了 Copy 与 Clone
macro_rules! generate_lock_accessors {
    ($($field_name:ident : $field_type:ty),+) => {
        paste::paste! {
            $(
                /// 写入器：把该字段更新为传入的 val
                #[allow(unused)]
                pub fn [<set_ $field_name>](&self, val: $field_type) {
                    let mut guard = self.$field_name.lock();
                    *guard = val;
                }
                /// 取值器：读出该字段当前持有的值
                #[allow(unused)]
                pub fn $field_name(&self) -> $field_type {
                    *self.$field_name.lock()
                }
            )+
        }
    };
}

/// 辅助宏：批量产出读取 UPSafeCell 内部数据的方法
#[macro_export]
macro_rules! generate_upsafecell_accessors {
    ($($field_name:ident : $field_type:ty),+) => {
        paste::paste! {
            $(
                /// 以只读引用拿到内部数据
                #[allow(unused)]
                pub fn [<$field_name _ref>](&self) -> &$field_type {
                    self.$field_name.get_ref()
                }
                /// 以可变独占引用拿到内部数据
                #[allow(unused)]
                pub fn $field_name(&self) -> &mut $field_type {
                    self.$field_name.exclusive_access()
                }
            )+
        }
    };
}

/// 辅助宏：为 AtomicUsize 之类原子字段批量产出取值器与 set_xxx 写入器
#[macro_export]
macro_rules! generate_atomic_accessors {
    ($($field_name:ident : $field_type:ty),+) => {
        paste::paste! {
            $(
                /// 写入器：以 Relaxed 序把 val 存入该原子字段
                #[allow(unused)]
                pub fn [<set_ $field_name>](&self, val: $field_type) {
                    self.$field_name.store(val, Ordering::Relaxed);
                }
                /// 取值器：以 Relaxed 序读出该原子字段的当前值
                #[allow(unused)]
                pub fn $field_name(&self) -> $field_type {
                    self.$field_name.load(Ordering::Relaxed)
                }
            )+
        }
    };
}

/// 辅助宏：为每个状态批量产出 is_xxx 判定与 set_xxx 设置方法
#[macro_export]
macro_rules! generate_state_methods {
    ($($state:ident),+) => {
        $(
            paste::paste! {
                #[allow(unused)]
                pub fn [<is_ $state:lower>](&self) -> bool {
                    self.task_status.load(Ordering::Acquire) == RunState::$state as u8
                }
                #[allow(unused)]
                pub fn [<set_ $state:lower>](&self) {
                    self.task_status.store(RunState::$state as u8, Ordering::Release)
                }
            }
        )+
    };
}
