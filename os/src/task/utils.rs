//! 任务相关的附加结构体以及若干实用辅助函数

use core::{cmp::min, mem::size_of, slice::from_raw_parts};

use alloc::vec::Vec;
use hal::{
    addr::{PhysAddrHal, VirtAddr, VirtAddrHal},
    constant::{Constant, ConstantsHal},
};

use crate::{
    config::PAGE_SIZE,
    mm::vm::MemAccessKind,
    mm::{translate_uva_checked, UserAddrSpace},
    syscall::SysError,
};

// ─── ELF 辅助向量（auxv）类型常量 ────────────────────────────────────────
// 数值取自 Linux ABI（见 <elf.h>），属于不可改动的对外契约，
// 这里仅按用途分组并配以中文注释，便于阅读。

// 表项控制类：标识向量边界或要求忽略的占位项
/// auxv 列表的结束哨兵
pub const AT_NULL: usize = 0;
/// 占位项，遇到时应直接跳过
#[allow(unused)]
pub const AT_IGNORE: usize = 1;

// ELF 映像描述类：交给动态链接器用于定位 program header 与入口
/// 程序自身的文件描述符
#[allow(unused)]
pub const AT_EXECFD: usize = 2;
/// program header 表的地址
pub const AT_PHDR: usize = 3;
/// 单条 program header 的字节大小
pub const AT_PHENT: usize = 4;
/// program header 的条目数
pub const AT_PHNUM: usize = 5;
/// 系统页大小
pub const AT_PAGESZ: usize = 6;
/// 解释器（动态链接器）的加载基址
pub const AT_BASE: usize = 7;
/// 一组标志位
pub const AT_FLAGS: usize = 8;
/// 程序入口地址
pub const AT_ENTRY: usize = 9;
// 凭据与平台类：进程身份及 CPU 相关信息
/// 真实 uid
pub const AT_UID: usize = 11;
/// 有效 uid
pub const AT_EUID: usize = 12;
/// 真实 gid
pub const AT_GID: usize = 13;
/// 有效 gid
pub const AT_EGID: usize = 14;
/// 供优化用、标识 CPU 型号的字符串地址
pub const AT_PLATFORM: usize = 15;
/// 架构相关的 CPU 能力提示
pub const AT_HWCAP: usize = 16;
/// times() 滴答递增频率
pub const AT_CLKTCK: usize = 17;

// 注：18..=22 这几个取值被 ABI 保留，内核不予使用。

// 安全与扩展类
/// 安全模式（suid/sgid）布尔标志
pub const AT_SECURE: usize = 23;
/// 真实平台字符串，可能与 AT_PLATFORM 不同
#[allow(unused)]
pub const AT_BASE_PLATFORM: usize = 24;
/// 指向 16 字节随机数据的地址
// 注意：libc 可能拿这 16 字节做栈保护哨兵，故此地址必须有效可读。
pub const AT_RANDOM: usize = 25;
/// AT_HWCAP 的补充位
#[allow(unused)]
pub const AT_HWCAP2: usize = 26;
/// 可执行文件名字符串地址
pub const AT_EXECFN: usize = 31;

// vDSO 相关类
/// vDSO 中系统调用入口
#[allow(unused)]
pub const AT_SYSINFO: usize = 32;
/// 承载 vDSO 那一页的地址
#[allow(unused)]
pub const AT_SYSINFO_EHDR: usize = 33;

/// 辅助向量头
#[derive(Copy, Clone)]
#[repr(C)]
pub struct AuxHeader {
    /// 类型
    pub aux_type: usize,
    /// 取值
    pub value: usize,
}

impl AuxHeader {
    /// 构造一个 AuxHeader
    pub fn new(aux_type: usize, value: usize) -> Self {
        Self { aux_type, value }
    }
}

/// 生成一份初步的 auxv，后续仍会在别处补充其余条目
pub fn generate_early_auxv(
    ph_entry_size: usize,
    ph_count: usize,
    entry_point: usize,
) -> Vec<AuxHeader> {
    // 以 (类型, 取值) 的形式集中列出本阶段需要写入的所有辅助向量项，
    // 顺序与原实现保持一致，再统一转成 AuxHeader。
    let entries: [(usize, usize); 13] = [
        (AT_PHENT, ph_entry_size),
        (AT_PHNUM, ph_count),
        (AT_PAGESZ, PAGE_SIZE),
        (AT_FLAGS, 0),
        (AT_ENTRY, entry_point),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_PLATFORM, 0),
        (AT_HWCAP, Constant::ELF_HWCAP),
        (AT_CLKTCK, 100),
        (AT_SECURE, 0),
    ];
    let mut headers = Vec::with_capacity(32);
    headers.extend(entries.iter().map(|&(ty, val)| AuxHeader::new(ty, val)));
    headers
}

/// exec 成功提交后安装到陷入上下文的初始用户栈元数据。
pub struct UserStack {
    pub sp: usize,
    pub argc: usize,
    pub argv: usize,
    pub envp: usize,
}

/// 只操作候选地址空间的栈写入器。
///
/// `exec` 准备阶段仍运行在旧地址空间下；这里逐页翻译传入的 `vm_space`，再经
/// 内核物理直映写入，因而既不需要 SUM，也不会在候选页表尚未发布时触发内核缺页。
struct StackWriter<'a> {
    vm_space: &'a mut UserAddrSpace,
    sp: usize,
}

impl<'a> StackWriter<'a> {
    fn new(vm_space: &'a mut UserAddrSpace, sp: usize) -> Self {
        Self { vm_space, sp }
    }

    fn reserve(&mut self, len: usize) -> Result<usize, SysError> {
        let next = self.sp.checked_sub(len).ok_or(SysError::E2BIG)?;
        if next < Constant::USER_STACK_BOTTOM {
            return Err(SysError::E2BIG);
        }
        self.sp = next;
        Ok(next)
    }

    fn write_at(&mut self, mut va: usize, mut src: &[u8]) -> Result<(), SysError> {
        while !src.is_empty() {
            let dst = VirtAddr::from(va);
            let chunk = min(src.len(), PAGE_SIZE - dst.page_offset());
            let pa = translate_uva_checked(self.vm_space, dst, MemAccessKind::WRITE)
                .ok_or(SysError::ENOMEM)?;
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr(), pa.get_ptr::<u8>(), chunk);
            }
            va += chunk;
            src = &src[chunk..];
        }
        Ok(())
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> Result<usize, SysError> {
        let addr = self.reserve(bytes.len())?;
        self.write_at(addr, bytes)?;
        Ok(addr)
    }

    fn push_cstr_bytes(&mut self, value: &[u8]) -> Result<usize, SysError> {
        let addr = self.reserve(value.len().checked_add(1).ok_or(SysError::E2BIG)?)?;
        self.write_at(addr, value)?;
        self.write_at(addr + value.len(), &[0])?;
        Ok(addr)
    }

    fn push_value<T: Copy>(&mut self, value: &T) -> Result<usize, SysError> {
        let bytes = unsafe { from_raw_parts(value as *const T as *const u8, size_of::<T>()) };
        self.push_bytes(bytes)
    }

    fn align16_strict(&mut self) -> Result<(), SysError> {
        let next = self.sp.checked_sub(1).ok_or(SysError::E2BIG)? & !0xf;
        if next < Constant::USER_STACK_BOTTOM {
            return Err(SysError::E2BIG);
        }
        self.sp = next;
        Ok(())
    }
}

/// 在尚未启用、尚未发布的候选地址空间中构造初始用户栈。
/// 所有地址运算、映射与写入均可失败，调用方只在本函数成功后进入 exec 提交阶段。
pub fn user_stack_init(
    vm_space: &mut UserAddrSpace,
    sp: usize,
    exec_path: &[u8],
    argv: Vec<Vec<u8>>,
    envp: Vec<Vec<u8>>,
    auxv: Vec<AuxHeader>,
) -> Result<UserStack, SysError> {
    #[cfg(target_arch = "loongarch64")]
    const PLATFORM_NAME: &[u8] = b"loongarch";

    let mut writer = StackWriter::new(vm_space, sp);
    // 字符串区：先环境后参数，逆序压栈并记录各自首地址
    let mut env_addrs = Vec::new();
    env_addrs
        .try_reserve_exact(envp.len())
        .map_err(|_| SysError::ENOMEM)?;
    for value in envp.iter().rev() {
        env_addrs.push(writer.push_cstr_bytes(value)?);
    }
    let mut arg_addrs = Vec::new();
    arg_addrs
        .try_reserve_exact(argv.len())
        .map_err(|_| SysError::ENOMEM)?;
    for value in argv.iter().rev() {
        arg_addrs.push(writer.push_cstr_bytes(value)?);
    }
    let execfn_addr = writer.push_cstr_bytes(exec_path)?;
    #[cfg(target_arch = "loongarch64")]
    let platform_addr = writer.push_cstr_bytes(PLATFORM_NAME)?;
    let mut rand_bytes_buf = [0u8; 16];
    crate::fs::devfs::urandom::RNG
        .lock()
        .fill_buf(&mut rand_bytes_buf);
    let at_random_va = writer.push_bytes(&rand_bytes_buf)?;
    writer.align16_strict()?;

    // argc、argv、envp 的指针字数为奇数时，在 auxv 之上补一个字，保证最终 sp 仍为 16B 对齐。
    if (arg_addrs.len() + env_addrs.len() + 3) % 2 == 1 {
        writer.push_value(&0usize)?;
    }

    writer.push_value(&AuxHeader::new(AT_NULL, 0))?;
    writer.push_value(&AuxHeader::new(AT_EXECFN, execfn_addr))?;
    let mut auxv = auxv;
    // Linux RISC-V 没有 ELF_PLATFORM，因而不发布 AT_PLATFORM；LoongArch
    // 则使用 ABI 规定的 "loongarch" 字符串。
    #[cfg(target_arch = "riscv64")]
    auxv.retain(|aux| aux.aux_type != AT_PLATFORM);
    for aux in auxv.iter_mut() {
        if aux.aux_type == AT_RANDOM {
            aux.value = at_random_va;
        }
        #[cfg(target_arch = "loongarch64")]
        if aux.aux_type == AT_PLATFORM {
            aux.value = platform_addr;
        }
    }
    for entry in auxv.into_iter().rev() {
        writer.push_value(&entry)?;
    }

    writer.push_value(&0usize)?;
    for addr in &env_addrs {
        writer.push_value(addr)?;
    }
    let env_base = writer.sp;

    writer.push_value(&0usize)?;
    for addr in &arg_addrs {
        writer.push_value(addr)?;
    }
    let arg_base = writer.sp;

    let arg_count = argv.len();
    writer.push_value(&arg_count)?;
    debug_assert_eq!(writer.sp & 0xf, 0);

    Ok(UserStack {
        sp: writer.sp,
        argc: arg_count,
        argv: arg_base,
        envp: env_base,
    })
}
