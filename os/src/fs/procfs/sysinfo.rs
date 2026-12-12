//! /proc 根级系统信息伪文件。
//! ★[onsite·T3] 补齐现场赛常见工具(uptime/top/free/uname -a/mount)读取的根级 procfs:
//!   uptime / loadavg / version / filesystems / stat(全局) / vmstat。
//!   原根级只有 cpuinfo/meminfo/interrupts,这些工具读不到对应文件会报错或输出残缺。
//!   数值取合理静态/实时近似(工具主要解析格式而非精确值),格式对齐 Linux。

use alloc::format;
use alloc::string::{String, ToString};

use crate::fs::tmpfs::inode::InodeContent;
use crate::timer::ffi::TimeSpec;
use crate::timer::get_current_time_ms;

/// /proc/uptime:`<系统运行秒> <累计空闲秒>`(均带两位小数)。busybox uptime / top 读取。
/// ★[决赛·BuildStorm] 计时判分依据,必须真实:直接取硬件计时器折算的 Duration。
pub struct Uptime;
impl InodeContent for Uptime {
    fn serialize(&self) -> String {
        let d = crate::timer::get_current_time_duration();
        let sec = d.as_secs();
        let cs = d.subsec_millis() / 10; // 百分之一秒
                                         // idle 近似取运行时间(uptime/top 只用第一列显示运行时长)
        format!("{}.{:02} {}.{:02}\n", sec, cs, sec, cs)
    }
}

/// /proc/loadavg:`1min 5min 15min running/total lastpid`。单核轻载给静态 0.00。
pub struct LoadAvg;
impl InodeContent for LoadAvg {
    fn serialize(&self) -> String {
        "0.00 0.00 0.00 1/1 1\n".to_string()
    }
}

/// /proc/version:内核版本串。`uname -a`、诸多工具的兼容探测读取。
pub struct Version;
impl InodeContent for Version {
    fn serialize(&self) -> String {
        #[cfg(feature = "smp")]
        {
            "Linux version 6.6.0-ryos (ryos@onsite) (rustc) #1 SMP PREEMPT RyOS\n".to_string()
        }
        #[cfg(not(feature = "smp"))]
        {
            "Linux version 6.6.0-ryos (ryos@onsite) (rustc) #1 PREEMPT RyOS\n".to_string()
        }
    }
}

/// /proc/filesystems:内核支持的文件系统列表(nodev 前缀=无后端设备的虚拟 fs)。
pub struct Filesystems;
impl InodeContent for Filesystems {
    fn serialize(&self) -> String {
        let mut s = String::new();
        s += "nodev\tsysfs\n";
        s += "nodev\tproc\n";
        s += "nodev\ttmpfs\n";
        s += "nodev\tdevtmpfs\n";
        s += "nodev\tpipefs\n";
        s += "\text4\n";
        s += "\tvfat\n";
        s
    }
}

/// /proc/stat:全局 CPU 统计聚合行 + 上下文切换/启动时刻/进程数。top、vmstat 读取。
pub struct ProcStat;
impl InodeContent for ProcStat {
    fn serialize(&self) -> String {
        // btime = 当前 unix 秒 - 已运行秒
        let up_sec = get_current_time_ms() / 1000;
        let now_sec = TimeSpec::wall_time().tv_sec;
        let btime = now_sec.saturating_sub(up_sec);
        let mut s = String::new();
        // cpu 聚合行:user nice system idle iowait irq softirq steal guest guest_nice
        s += "cpu  0 0 0 0 0 0 0 0 0 0\n";
        // glibc get_nprocs()/sysconf(_SC_NPROCESSORS_ONLN) first probes sysfs
        // and falls back to counting the per-CPU lines in /proc/stat.  RyOS
        // does not mount a CPU sysfs yet, so exposing only cpu0 here made an
        // eight-hart guest report one online CPU even though /proc/cpuinfo and
        // the scheduler already used the boot-FDT count.  Emit one truthful
        // line per online hart from the same authoritative source.
        for cpu in 0..crate::mm::nr_cpus() {
            s += &format!("cpu{} 0 0 0 0 0 0 0 0 0 0\n", cpu);
        }
        // ★[与 Linux 对齐] ctxt 曾硬编码 0，导致无法与 Linux guest 的 /proc/stat 对比。
        //   现改为真实计数（用户任务被切上核的次数），语义与 Linux 的上下文切换一致。
        //   这样同一个负载跑完，两边 `cat /proc/stat` 即可逐项对照，不依赖任何插件。
        s += "intr 0\n";
        s += &format!(
            "ctxt {}\n",
            crate::diag::wide::CTXT_SWITCHES.load(core::sync::atomic::Ordering::Relaxed)
        );
        s += &format!("btime {}\n", btime);
        s += "processes 1\n";
        s += "procs_running 1\n";
        s += "procs_blocked 0\n";
        s
    }
}

/// /proc/vmstat:虚拟内存统计的最小子集(vmstat、部分监控工具读取)。
pub struct VmStat;
impl InodeContent for VmStat {
    fn serialize(&self) -> String {
        let mut s = String::new();
        // ★[决赛·CAgent] 去假数据:空闲页数改为实时统计(全局帧池剩余+各核帧缓存)
        let free =
            crate::mm::allocator::remaining_frames() + crate::mm::allocator::percpu_cache_total();
        s += &format!("nr_free_pages {}\n", free);
        s += "nr_inactive_anon 0\n";
        s += "nr_active_anon 0\n";
        s += "nr_inactive_file 0\n";
        s += "nr_active_file 0\n";
        s += "pgpgin 0\n";
        s += "pgpgout 0\n";
        s += &format!(
            "pgfault {}\n",
            crate::diag::wide::PGFAULT.load(core::sync::atomic::Ordering::Relaxed)
        );
        s += &format!(
            "pgmajfault {}\n",
            crate::diag::wide::PGMAJFAULT.load(core::sync::atomic::Ordering::Relaxed)
        );
        s
    }
}
