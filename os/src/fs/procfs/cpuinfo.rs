// ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/fs/procfs/cpuinfo.rs
use alloc::string::ToString;
use hal::timer::{Timer, TimerHal};

use crate::fs::tmpfs::inode::InodeContent;

pub struct CpuInfo;

impl CpuInfo {
    pub const fn new() -> Self {
        Self {}
    }
}

impl InodeContent for CpuInfo {
    fn serialize(&self) -> alloc::string::String {
        // ★[决赛 -smp 8] 按实测在线核数(boot FDT /cpus)输出每核一个块(原先固定只报 processor 0,
        //   nproc/lscpu 等在多核下会误判核数)。
        let freq_in_mhz = Timer::get_timer_freq() / 1_000_000;
        let mut text = "".to_string();
        for cpu in 0..crate::mm::nr_cpus() {
            text += &alloc::format!("processor\t: {}\n", cpu);
            text += &Self::one_cpu_block(freq_in_mhz);
            text += &"\n".to_string();
        }
        text
    }
}

impl CpuInfo {
    /// 单个 CPU 条目中 processor 行之后的公共字段。
    fn one_cpu_block(freq_in_mhz: usize) -> alloc::string::String {
        let mut text = "".to_string();
        text += &"vendor_id\t: Intel\n".to_string();
        text += &"cpu family\t: 5\n".to_string();
        text += &"model\t: 44\n".to_string();
        text += &"model name\t: Intel Sucks\n".to_string();
        text += &"stepping\t: 2\n".to_string();

        text += &"MHz\t: ".to_string();
        text += &freq_in_mhz.to_string();
        text += &"\n".to_string();

        text += &"cache size\t: 512 KB\n".to_string();
        text += &"physical id\t: 0\n".to_string();
        text += &"siblings\t: 1\n".to_string();
        text += &"runqueue\t: 0\n".to_string();
        text += &"fdiv_bug\t: no\n".to_string();
        text += &"hlt_bug\t: no\n".to_string();
        text += &"f00f_bug\t: no\n".to_string();
        text += &"coma_bug\t: no\n".to_string();
        text += &"fpu\t: yes\n".to_string();
        text += &"fpu_exception\t: yes\n".to_string();
        text += &"cpuid level\t: 2\n".to_string();
        text += &"wp\t: yes\n".to_string();
        text += &"flags\t: fpu vme de pse tsc msr pae mce\n".to_string();
        text
    }
}
