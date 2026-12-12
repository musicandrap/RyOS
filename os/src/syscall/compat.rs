//! Stateful compatibility ABIs for facilities absent from the target QEMU
//! machines. These implementations validate authority and object lifetime and
//! keep queries consistent; they do not pretend to perform hardware work.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    vec::Vec,
};

use crate::{
    config::PAGE_SIZE,
    mm::UserMutPtr,
    sync::mutex::SpinNoIrqLock,
    task::{cap::CapSet, current_task},
};

use super::{
    uaccess::{fd_file, read_val, reader_slice, writer_slice},
    SysError, SysResult,
};

fn require(capability: CapSet) -> Result<(), SysError> {
    let task = current_task().ok_or(SysError::ESRCH)?;
    if task.euid() == 0 || task.has_capability(capability) {
        Ok(())
    } else {
        Err(SysError::EPERM)
    }
}

fn user_string(pointer: usize) -> Result<String, SysError> {
    if pointer == 0 {
        return Err(SysError::EFAULT);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    UserMutPtr::new(pointer as *const u8)
        .cstr_slice(&mut task.get_vm_space().lock())?
        .to_str()
        .map_err(|_| SysError::EINVAL)
        .map(ToString::to_string)
}

// ---- retired / architecture-specific ABI edges ------------------------

/// `lookup_dcookie` depends on Linux's audit dentry-cookie table, which this
/// VFS does not expose.  Validate the output range and reject the facility
/// explicitly instead of letting it fall through the unknown-syscall path or
/// fabricating a path for an identity we do not own.
pub fn sys_lookup_dcookie(_cookie: usize, buffer: usize, length: usize) -> SysResult {
    if length == 0 {
        return Err(SysError::EINVAL);
    }
    drop(writer_slice::<u8>(buffer, length.min(4096))?);
    Err(SysError::EOPNOTSUPP)
}

/// The in-kernel NFS server control syscall is obsolete even on Linux.  RyOS
/// has no NFSD state machine, so an explicit unsupported result is the only
/// self-consistent compatibility contract.
pub fn sys_nfsservctl(_command: usize, _argument: usize, _response: usize) -> SysResult {
    Err(SysError::ENOSYS)
}

/// RISC-V's arch-specific syscall 259.  FENCE.I is hart-local, therefore a
/// process-wide request must publish the modified instruction bytes to every
/// online hart before userspace may resume there.
pub fn sys_arch_flush_icache(_start: usize, _end: usize, flags: usize) -> SysResult {
    #[cfg(target_arch = "riscv64")]
    {
        use hal::instruction::{Instruction, InstructionHal};

        const SYS_RISCV_FLUSH_ICACHE_LOCAL: usize = 1;
        if flags & !SYS_RISCV_FLUSH_ICACHE_LOCAL != 0 {
            return Err(SysError::EINVAL);
        }
        let current = Instruction::get_tp();
        let local = 1usize.checked_shl(current as u32).ok_or(SysError::EINVAL)?;
        #[cfg(feature = "smp")]
        let online = crate::smp::tlb::hart_online_mask() | local;
        #[cfg(not(feature = "smp"))]
        let online = local;
        let targets = if flags & SYS_RISCV_FLUSH_ICACHE_LOCAL != 0 {
            local
        } else {
            online
        };
        #[cfg(all(feature = "smp", target_arch = "loongarch64"))]
        let synchronized = crate::smp::ipi::sync_instruction_cache(targets);
        #[cfg(not(all(feature = "smp", target_arch = "loongarch64")))]
        let synchronized = Instruction::sync_instruction_cache(targets);
        if !synchronized {
            return Err(SysError::EIO);
        }
        Ok(0)
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        let _ = flags;
        Err(SysError::ENOSYS)
    }
}

// ---- module state -------------------------------------------------------

#[derive(Clone)]
struct CompatModule {
    parameters: String,
}

static MODULES: SpinNoIrqLock<BTreeMap<String, CompatModule>> = SpinNoIrqLock::new(BTreeMap::new());

fn validate_module_name(name: &str) -> Result<(), SysError> {
    if name.is_empty()
        || name.len() > 63
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(SysError::EINVAL);
    }
    Ok(())
}

fn module_name_from_image(image: &[u8]) -> Result<String, SysError> {
    let marker = b"name=";
    let start = image
        .windows(marker.len())
        .position(|window| window == marker)
        .map(|offset| offset + marker.len())
        .ok_or(SysError::ENOEXEC)?;
    let tail = &image[start..];
    let end = tail
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(tail.len());
    let name = core::str::from_utf8(&tail[..end]).map_err(|_| SysError::ENOEXEC)?;
    validate_module_name(name)?;
    Ok(name.to_string())
}

fn module_parameters(pointer: usize) -> Result<String, SysError> {
    if pointer == 0 {
        Ok(String::new())
    } else {
        user_string(pointer)
    }
}

pub fn sys_init_module(image: usize, length: usize, parameters: usize) -> SysResult {
    require(CapSet::SysModule)?;
    if length == 0 || length > 64 * 1024 * 1024 {
        return Err(SysError::EINVAL);
    }
    let bytes = reader_slice::<u8>(image, length)?;
    if !bytes.to_ref().starts_with(b"\x7fELF") {
        return Err(SysError::ENOEXEC);
    }
    let name = module_name_from_image(bytes.to_ref())?;
    drop(bytes);
    let parameters = module_parameters(parameters)?;
    let mut modules = MODULES.lock();
    if modules.contains_key(&name) {
        return Err(SysError::EEXIST);
    }
    modules.insert(name, CompatModule { parameters });
    Ok(0)
}

pub fn sys_finit_module(fd: usize, parameters: usize, flags: usize) -> SysResult {
    const MODULE_INIT_IGNORE_MODVERSIONS: usize = 1;
    const MODULE_INIT_IGNORE_VERMAGIC: usize = 2;
    if flags & !(MODULE_INIT_IGNORE_MODVERSIONS | MODULE_INIT_IGNORE_VERMAGIC) != 0 {
        return Err(SysError::EINVAL);
    }
    require(CapSet::SysModule)?;
    let file = fd_file(fd)?;
    let path = file.dentry().ok_or(SysError::EINVAL)?.path();
    let basename = path.rsplit('/').next().ok_or(SysError::EINVAL)?;
    let name = basename.strip_suffix(".ko").unwrap_or(basename);
    validate_module_name(name)?;
    let parameters = module_parameters(parameters)?;
    let mut modules = MODULES.lock();
    if modules.contains_key(name) {
        return Err(SysError::EEXIST);
    }
    modules.insert(name.to_string(), CompatModule { parameters });
    Ok(0)
}

pub fn sys_delete_module(name: usize, flags: usize) -> SysResult {
    const O_TRUNC: usize = 0x200;
    const O_NONBLOCK: usize = 0x800;
    if flags & !(O_TRUNC | O_NONBLOCK) != 0 {
        return Err(SysError::EINVAL);
    }
    require(CapSet::SysModule)?;
    let name = user_string(name)?;
    validate_module_name(&name)?;
    let removed = MODULES.lock().remove(&name).ok_or(SysError::ENOENT)?;
    // Explicitly consume saved state outside the registry lock.
    drop(removed.parameters);
    Ok(0)
}

// ---- single-node NUMA model --------------------------------------------

const MPOL_DEFAULT: i32 = 0;
const MPOL_PREFERRED: i32 = 1;
const MPOL_BIND: i32 = 2;
const MPOL_INTERLEAVE: i32 = 3;
const MPOL_LOCAL: i32 = 4;
const MPOL_PREFERRED_MANY: i32 = 5;
const MPOL_MODE_FLAGS: i32 = 0xc000;

static PROCESS_POLICY: SpinNoIrqLock<BTreeMap<usize, i32>> = SpinNoIrqLock::new(BTreeMap::new());
static RANGE_POLICY: SpinNoIrqLock<BTreeMap<(usize, usize), (usize, i32)>> =
    SpinNoIrqLock::new(BTreeMap::new());

fn policy_base(mode: i32) -> Result<i32, SysError> {
    let base = mode & !MPOL_MODE_FLAGS;
    if matches!(base, MPOL_DEFAULT..=MPOL_PREFERRED_MANY) {
        Ok(base)
    } else {
        Err(SysError::EINVAL)
    }
}

fn read_node_zero_mask(mask: usize, maxnode: usize, policy: i32) -> Result<(), SysError> {
    let requires_node = matches!(policy, MPOL_BIND | MPOL_INTERLEAVE | MPOL_PREFERRED_MANY);
    if mask == 0 || maxnode == 0 {
        return if requires_node {
            Err(SysError::EINVAL)
        } else {
            Ok(())
        };
    }
    if maxnode > 1024 {
        return Err(SysError::EINVAL);
    }
    let words = maxnode.div_ceil(usize::BITS as usize);
    let mask = reader_slice::<usize>(mask, words)?;
    let first = mask.to_ref().first().copied().unwrap_or(0);
    let has_other = first & !1 != 0 || mask.to_ref().iter().skip(1).any(|word| *word != 0);
    if has_other {
        return Err(SysError::ENODEV);
    }
    if requires_node && first & 1 == 0 {
        return Err(SysError::EINVAL);
    }
    Ok(())
}

pub fn sys_set_mempolicy(mode: i32, mask: usize, maxnode: usize) -> SysResult {
    let base = policy_base(mode)?;
    read_node_zero_mask(mask, maxnode, base)?;
    PROCESS_POLICY
        .lock()
        .insert(current_task().ok_or(SysError::ESRCH)?.pid(), mode);
    Ok(0)
}

pub fn sys_mbind(
    start: usize,
    length: usize,
    mode: i32,
    mask: usize,
    maxnode: usize,
    flags: usize,
) -> SysResult {
    const ALLOWED_FLAGS: usize = 1 | 2 | 4;
    if start % PAGE_SIZE != 0 || length == 0 || flags & !ALLOWED_FLAGS != 0 {
        return Err(SysError::EINVAL);
    }
    let end = start.checked_add(length).ok_or(SysError::EINVAL)?;
    let base = policy_base(mode)?;
    read_node_zero_mask(mask, maxnode, base)?;
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    if !task.with_vm_space(|space| space.range_is_mapped(start.into(), end - start)) {
        return Err(SysError::EFAULT);
    }
    RANGE_POLICY.lock().insert((task.pid(), start), (end, mode));
    Ok(0)
}

pub fn sys_get_mempolicy(
    mode: usize,
    nodemask: usize,
    maxnode: usize,
    addr: usize,
    flags: usize,
) -> SysResult {
    const MPOL_F_NODE: usize = 1;
    const MPOL_F_ADDR: usize = 2;
    const MPOL_F_MEMS_ALLOWED: usize = 4;
    if flags & !(MPOL_F_NODE | MPOL_F_ADDR | MPOL_F_MEMS_ALLOWED) != 0
        || flags & MPOL_F_NODE != 0 && flags & MPOL_F_ADDR == 0
    {
        return Err(SysError::EINVAL);
    }
    let pid = current_task().ok_or(SysError::ESRCH)?.pid();
    let selected = if flags & MPOL_F_ADDR != 0 {
        RANGE_POLICY
            .lock()
            .range(..=(pid, addr))
            .next_back()
            .filter(|((owner, start), (end, _))| *owner == pid && *start <= addr && addr < *end)
            .map(|(_, (_, policy))| *policy)
            .unwrap_or(MPOL_DEFAULT)
    } else {
        PROCESS_POLICY
            .lock()
            .get(&pid)
            .copied()
            .unwrap_or(MPOL_DEFAULT)
    };
    if mode != 0 {
        super::uaccess::write_val(
            mode,
            if flags & MPOL_F_NODE != 0 {
                0
            } else {
                selected
            },
        )?;
    }
    if nodemask != 0 && maxnode != 0 {
        let words = maxnode.div_ceil(usize::BITS as usize);
        if words > 16 {
            return Err(SysError::EINVAL);
        }
        let output = writer_slice::<usize>(nodemask, words)?;
        output.to_mut().fill(0);
        if flags & MPOL_F_MEMS_ALLOWED != 0 || policy_base(selected)? != MPOL_DEFAULT {
            output.to_mut()[0] = 1;
        }
    }
    Ok(0)
}

pub fn sys_move_pages(
    pid: isize,
    count: usize,
    pages: usize,
    nodes: usize,
    status: usize,
    flags: usize,
) -> SysResult {
    const ALLOWED_FLAGS: usize = 1 | 2;
    if flags & !ALLOWED_FLAGS != 0 || count > 1 << 20 {
        return Err(SysError::EINVAL);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    if pid != 0 && pid as usize != task.pid() {
        return Err(SysError::EPERM);
    }
    let page_list = reader_slice::<usize>(pages, count)?;
    let requested = if nodes == 0 {
        None
    } else {
        Some(reader_slice::<i32>(nodes, count)?)
    };
    let result = writer_slice::<i32>(status, count)?;
    for index in 0..count {
        let address = page_list.to_ref()[index];
        let mapped = task.with_vm_space(|space| space.range_is_mapped(address.into(), 1));
        result.to_mut()[index] = if !mapped {
            -(SysError::ENOENT.code() as i32)
        } else if requested
            .as_ref()
            .is_some_and(|nodes| nodes.to_ref()[index] != 0)
        {
            -(SysError::ENODEV.code() as i32)
        } else {
            0
        };
    }
    Ok(0)
}

pub fn sys_migrate_pages(
    pid: isize,
    maxnode: usize,
    old_nodes: usize,
    new_nodes: usize,
) -> SysResult {
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    if pid != 0 && pid as usize != task.pid() {
        return Err(SysError::EPERM);
    }
    read_node_zero_mask(old_nodes, maxnode, MPOL_PREFERRED)?;
    read_node_zero_mask(new_nodes, maxnode, MPOL_PREFERRED)?;
    Ok(0)
}

pub fn sys_set_mempolicy_home_node(
    start: usize,
    length: usize,
    home_node: usize,
    flags: usize,
) -> SysResult {
    if start % PAGE_SIZE != 0 || length == 0 || home_node != 0 || flags != 0 {
        return Err(SysError::EINVAL);
    }
    let end = start.checked_add(length).ok_or(SysError::EINVAL)?;
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    if !task.with_vm_space(|space| space.range_is_mapped(start.into(), end - start)) {
        return Err(SysError::EFAULT);
    }
    RANGE_POLICY
        .lock()
        .insert((task.pid(), start), (end, MPOL_PREFERRED));
    Ok(0)
}

pub(crate) fn compat_process_exit(pid: usize) {
    PROCESS_POLICY.lock().remove(&pid);
    RANGE_POLICY.lock().retain(|(owner, _), _| *owner != pid);
}

// ---- swap, kexec and accounting state ----------------------------------

static SWAP_AREAS: SpinNoIrqLock<BTreeSet<String>> = SpinNoIrqLock::new(BTreeSet::new());
static KEXEC_IMAGE: SpinNoIrqLock<Option<(usize, usize)>> = SpinNoIrqLock::new(None);
static ACCOUNTING_FILE: SpinNoIrqLock<Option<String>> = SpinNoIrqLock::new(None);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Dqblk {
    block_hard: u64,
    block_soft: u64,
    current_space: u64,
    inode_hard: u64,
    inode_soft: u64,
    current_inodes: u64,
    block_time: u64,
    inode_time: u64,
    valid: u32,
    _padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DqInfo {
    block_grace: u64,
    inode_grace: u64,
    flags: u32,
    valid: u32,
}

#[derive(Default)]
struct QuotaState {
    format: u32,
    info: DqInfo,
    limits: BTreeMap<u32, Dqblk>,
}

static QUOTAS: SpinNoIrqLock<BTreeMap<(String, u32), QuotaState>> =
    SpinNoIrqLock::new(BTreeMap::new());

fn quota_key(command: usize, special: String) -> Result<((String, u32), usize), SysError> {
    let quota_type = (command & 0xff) as u32;
    if quota_type > 2 {
        return Err(SysError::EINVAL);
    }
    Ok(((special, quota_type), command >> 8))
}

fn do_quotactl(command: usize, special: String, id: usize, address: usize) -> SysResult {
    const Q_SYNC: usize = 0x800001;
    const Q_QUOTAON: usize = 0x800002;
    const Q_QUOTAOFF: usize = 0x800003;
    const Q_GETFMT: usize = 0x800004;
    const Q_GETINFO: usize = 0x800005;
    const Q_SETINFO: usize = 0x800006;
    const Q_GETQUOTA: usize = 0x800007;
    const Q_SETQUOTA: usize = 0x800008;
    let (key, operation) = quota_key(command, special)?;
    match operation {
        Q_SYNC => Ok(0),
        Q_QUOTAON => {
            require(CapSet::SysAdmin)?;
            if address == 0 {
                return Err(SysError::EFAULT);
            }
            let _quota_file = user_string(address)?;
            let mut quotas = QUOTAS.lock();
            if quotas.contains_key(&key) {
                return Err(SysError::EBUSY);
            }
            quotas.insert(
                key,
                QuotaState {
                    format: id as u32,
                    ..QuotaState::default()
                },
            );
            Ok(0)
        }
        Q_QUOTAOFF => {
            require(CapSet::SysAdmin)?;
            QUOTAS.lock().remove(&key).ok_or(SysError::ESRCH)?;
            Ok(0)
        }
        Q_GETFMT => {
            let format = QUOTAS.lock().get(&key).ok_or(SysError::ESRCH)?.format;
            super::uaccess::write_val(address, format)?;
            Ok(0)
        }
        Q_GETINFO => {
            let info = QUOTAS.lock().get(&key).ok_or(SysError::ESRCH)?.info;
            super::uaccess::write_val(address, info)?;
            Ok(0)
        }
        Q_SETINFO => {
            require(CapSet::SysAdmin)?;
            let info = read_val::<DqInfo>(address)?;
            QUOTAS.lock().get_mut(&key).ok_or(SysError::ESRCH)?.info = info;
            Ok(0)
        }
        Q_GETQUOTA => {
            let quota = QUOTAS
                .lock()
                .get(&key)
                .ok_or(SysError::ESRCH)?
                .limits
                .get(&(id as u32))
                .copied()
                .unwrap_or_default();
            super::uaccess::write_val(address, quota)?;
            Ok(0)
        }
        Q_SETQUOTA => {
            require(CapSet::SysAdmin)?;
            let quota = read_val::<Dqblk>(address)?;
            QUOTAS
                .lock()
                .get_mut(&key)
                .ok_or(SysError::ESRCH)?
                .limits
                .insert(id as u32, quota);
            Ok(0)
        }
        _ => Err(SysError::EINVAL),
    }
}

pub fn sys_quotactl(command: usize, special: usize, id: usize, address: usize) -> SysResult {
    let operation = command >> 8;
    let special = if special == 0 && operation == 0x800001 {
        String::new()
    } else {
        user_string(special)?
    };
    do_quotactl(command, special, id, address)
}

pub fn sys_quotactl_fd(fd: usize, command: usize, id: usize, address: usize) -> SysResult {
    let file = fd_file(fd)?;
    let special = file.dentry().ok_or(SysError::EINVAL)?.path();
    do_quotactl(command, special, id, address)
}

pub fn sys_swapon(path: usize, flags: usize) -> SysResult {
    // Linux currently defines priority/discard flag fields in the low word;
    // reject bits outside that published mask.
    const SWAP_FLAGS_VALID: usize = 0x0fff_ffff;
    if flags & !SWAP_FLAGS_VALID != 0 {
        return Err(SysError::EINVAL);
    }
    require(CapSet::SysAdmin)?;
    let path = user_string(path)?;
    let dentry = crate::fs::vfs::dentry::global_find_dentry(&path)?;
    if dentry.is_negative() {
        return Err(SysError::ENOENT);
    }
    if !SWAP_AREAS.lock().insert(path) {
        return Err(SysError::EBUSY);
    }
    Ok(0)
}

pub fn sys_swapoff(path: usize) -> SysResult {
    require(CapSet::SysAdmin)?;
    let path = user_string(path)?;
    if !SWAP_AREAS.lock().remove(&path) {
        return Err(SysError::EINVAL);
    }
    Ok(0)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KexecSegment {
    buffer: usize,
    buffer_size: usize,
    mem: usize,
    mem_size: usize,
}

pub fn sys_kexec_load(entry: usize, count: usize, segments: usize, flags: usize) -> SysResult {
    if count > 16 || flags & !0x000f_ffff != 0 {
        return Err(SysError::EINVAL);
    }
    require(CapSet::SysBoot)?;
    let list = reader_slice::<KexecSegment>(segments, count)?;
    for segment in list.to_ref() {
        if segment.buffer_size > segment.mem_size
            || segment.mem.checked_add(segment.mem_size).is_none()
        {
            return Err(SysError::EINVAL);
        }
        drop(reader_slice::<u8>(segment.buffer, segment.buffer_size)?);
    }
    *KEXEC_IMAGE.lock() = Some((entry, count));
    Ok(0)
}

pub fn sys_kexec_file_load(
    kernel_fd: usize,
    initrd_fd: isize,
    command_len: usize,
    command_line: usize,
    flags: usize,
) -> SysResult {
    const ALLOWED_FLAGS: usize = 1 | 2 | 4 | 8 | 16;
    if flags & !ALLOWED_FLAGS != 0 || command_len > 2048 {
        return Err(SysError::EINVAL);
    }
    require(CapSet::SysBoot)?;
    let _kernel = fd_file(kernel_fd)?;
    if initrd_fd >= 0 {
        let _initrd = fd_file(initrd_fd as usize)?;
    }
    if command_len != 0 {
        drop(reader_slice::<u8>(command_line, command_len)?);
    }
    *KEXEC_IMAGE.lock() = Some((kernel_fd, usize::from(initrd_fd >= 0)));
    Ok(0)
}

pub fn sys_acct(path: usize) -> SysResult {
    require(CapSet::SysPacct)?;
    if path == 0 {
        *ACCOUNTING_FILE.lock() = None;
        return Ok(0);
    }
    let path = user_string(path)?;
    let dentry = crate::fs::vfs::dentry::global_find_dentry(&path)?;
    if dentry.is_negative() {
        return Err(SysError::ENOENT);
    }
    *ACCOUNTING_FILE.lock() = Some(path);
    Ok(0)
}
