//! /proc 进程文件系统的初始化逻辑

use alloc::sync::Arc;

use crate::fs::{
    fs::CNXFS,
    procfs::{
        cpuinfo::CpuInfo,
        interrupt::Interrupts,
        meminfo::MemInfo,
        mounts::{list_mounts, MountInfo, SelfMountInfo},
        selfdir::{
            cmdline::Cmdline,
            comm::Comm,
            exe::ExeInode,
            fd::{FdDentry, FdInfoDentry},
            maps::Maps,
            stat::Stat,
            statm::Statm,
            status::Status,
            task_dir::TaskDir,
        },
        sys::{
            fs::PipeMaxSize,
            kernel::{PidMax, Tainted},
        },
    },
    tmpfs::{
        dentry::TmpDentry,
        inode::{InodeContent, TmpInode, TmpSysInode},
    },
    vfs::{inode::InodeMode, Inode},
    SuperBlock,
};

use super::vfs::{Dentry, DCACHE};

pub mod cpuinfo;
pub mod fstype;
pub mod interrupt;
pub mod meminfo;
pub mod mounts;
pub mod netinfo;
pub mod selfdir;
pub mod superblock;
pub mod sys;
pub mod sysinfo;

/// 构建整个 /proc 目录树及其下的伪文件
pub fn init_procfs(root_dentry: Arc<dyn Dentry>) {
    let super_block = root_dentry
        .inode()
        .unwrap()
        .inode_inner()
        .super_block
        .clone();

    // 建立目录 /proc/self
    let self_dir = CNXFS::create_sys_dir("self", super_block.clone().unwrap(), root_dentry.clone());

    // 创建文件 /proc/self/exe（指向可执行文件的符号链接）
    let exe_entry = TmpDentry::new("exe", Some(self_dir.clone()));
    let exe_node = ExeInode::new(super_block.clone().unwrap());
    exe_entry.set_inode(exe_node);
    self_dir.add_child(exe_entry.clone());
    DCACHE.wlock().insert(exe_entry.path(), exe_entry.clone());

    // 创建目录 /proc/self/fd
    let fd_entry = FdDentry::new("fd", Some(self_dir.clone()));
    let fd_node = TmpInode::new(super_block.clone().unwrap(), CNXFS::sys_dir_mode());
    fd_entry.set_inode(fd_node);
    self_dir.add_child(fd_entry);

    // 创建目录 /proc/self/fdinfo
    let fdinfo_entry = FdInfoDentry::new("fdinfo", Some(self_dir.clone()));
    let fdinfo_node = TmpInode::new(super_block.clone().unwrap(), CNXFS::sys_dir_mode());
    fdinfo_entry.set_inode(fdinfo_node);
    self_dir.add_child(fdinfo_entry);

    // 创建目录 /proc/self/task
    let task_entry = TaskDir::new("task", Some(self_dir.clone()));
    let task_node = TmpInode::new(super_block.clone().unwrap(), CNXFS::sys_dir_mode());
    task_entry.set_inode(task_node);
    self_dir.add_child(task_entry);

    // /proc/self/mountinfo 文件
    CNXFS::create_sys_file(
        Arc::new(SelfMountInfo::new()),
        "mountinfo",
        self_dir.clone(),
    );
    // /proc/self/mounts 文件
    CNXFS::create_sys_file(Arc::new(MountInfo::new()), "mounts", self_dir.clone());

    // /proc/self/comm 文件
    CNXFS::create_sys_file(Arc::new(Comm::new()), "comm", self_dir.clone());
    // /proc/self/cmdline 文件
    CNXFS::create_sys_file(Arc::new(Cmdline::new()), "cmdline", self_dir.clone());
    // /proc/self/stat 文件
    CNXFS::create_sys_file(Arc::new(Stat::new()), "stat", self_dir.clone());
    // /proc/self/status 文件
    CNXFS::create_sys_file(Arc::new(Status::new()), "status", self_dir.clone());
    // /proc/self/statm 文件
    CNXFS::create_sys_file(Arc::new(Statm), "statm", self_dir.clone());

    // /proc/self/maps 文件
    CNXFS::create_sys_file(Arc::new(Maps {}), "maps", self_dir.clone());

    // /proc/cpuinfo 文件
    CNXFS::create_sys_file(Arc::new(CpuInfo::new()), "cpuinfo", root_dentry.clone());
    // /proc/meminfo 文件
    CNXFS::create_sys_file(Arc::new(MemInfo::new()), "meminfo", root_dentry.clone());
    // /proc/mounts 文件
    CNXFS::create_sys_file(Arc::new(MountInfo::new()), "mounts", root_dentry.clone());
    // /proc/interrupts 文件
    CNXFS::create_sys_file(
        Arc::new(Interrupts::new()),
        "interrupts",
        root_dentry.clone(),
    );
    // ★[onsite·T3] 补齐根级系统信息伪文件(uptime/loadavg/version/filesystems/stat/vmstat)
    //   —— 现场赛常见工具 uptime/top/free/uname -a/mount 读取,原缺失会报错或输出残缺。
    CNXFS::create_sys_file(Arc::new(sysinfo::Uptime), "uptime", root_dentry.clone());
    CNXFS::create_sys_file(Arc::new(sysinfo::LoadAvg), "loadavg", root_dentry.clone());
    CNXFS::create_sys_file(Arc::new(sysinfo::Version), "version", root_dentry.clone());
    CNXFS::create_sys_file(
        Arc::new(sysinfo::Filesystems),
        "filesystems",
        root_dentry.clone(),
    );
    CNXFS::create_sys_file(Arc::new(sysinfo::ProcStat), "stat", root_dentry.clone());
    CNXFS::create_sys_file(Arc::new(sysinfo::VmStat), "vmstat", root_dentry.clone());
    // ★[决赛·CAgent] /proc/net/{tcp,udp}:Linux 格式连接表,busybox netstat 统计 TCP 连接数读取
    let net_dir = CNXFS::create_sys_dir("net", super_block.clone().unwrap(), root_dentry.clone());
    CNXFS::create_sys_file(Arc::new(netinfo::ProcNetTcp), "tcp", net_dir.clone());
    CNXFS::create_sys_file(Arc::new(netinfo::ProcNetUdp), "udp", net_dir.clone());
    // v6 空表(仅表头):内核未启用 IPv6,busybox netstat 固定尝试读取,补齐消除报错噪声
    CNXFS::create_sys_file(Arc::new(netinfo::ProcNetTcp6), "tcp6", net_dir.clone());
    CNXFS::create_sys_file(Arc::new(netinfo::ProcNetUdp6), "udp6", net_dir);
    // /proc/sys/kernel/pid_max：先建好 sys 与 kernel 两级目录
    let sys_dir = CNXFS::create_sys_dir("sys", super_block.clone().unwrap(), root_dentry.clone());
    let kernel_dir = CNXFS::create_sys_dir("kernel", super_block.clone().unwrap(), sys_dir.clone());
    CNXFS::create_sys_file(Arc::new(PidMax::new()), "pid_max", kernel_dir.clone());
    // /proc/sys/kernel/tainted 文件
    CNXFS::create_sys_file(Arc::new(Tainted::new()), "tainted", kernel_dir);
    // /proc/sys/fs/pipe-max-size：建立 fs 目录后再放入文件
    let fs_dir = CNXFS::create_sys_dir("fs", super_block.clone().unwrap(), sys_dir);
    CNXFS::create_sys_file(Arc::new(PipeMaxSize::new()), "pipe-max-size", fs_dir);
}
