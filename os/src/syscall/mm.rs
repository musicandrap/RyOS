// ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/syscall/mm.rs
//! memory related syscall
#![allow(missing_docs)]

use core::ops::ControlFlow;
use core::time::Duration;

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use hal::{
    addr::{PhysAddrHal, PhysPageNumHal, VirtAddr, VirtAddrHal, VirtPageNumHal},
    constant::{Constant, ConstantsHal},
    pagetable::{MapPerm, PageTableEntryHal, PageTableHal},
    println,
};
use log::info;

use crate::{
    config::PAGE_SIZE,
    fs::vfs::Inode,
    mm::{
        vm::{
            self, MapFlags, MemAccessKind, UserAddrSpaceOps, VmAdvice, VmBacking, VmLockMode,
            VmRegion, VmRegionKind,
        },
        UserAddrSpace,
    },
    sync::mutex::{
        spin_mutex::{self, MutexGuard},
        SpinNoIrq, SpinNoIrqLock,
    },
    syscall::IoVec,
    task::{
        current_task,
        manager::TASK_MANAGER,
        task::{TaskBlock, UserVmSpace},
    },
    timer::get_current_time_duration,
    utils::timer::TimerGuard,
};

use super::uaccess::{fd_file, read_val, reader_slice, write_val, writer_slice};
use super::{SysError, SysResult};

/// RISC-V and LoongArch do not expose hardware memory protection keys in the
/// QEMU platforms used by RyOS.  We still maintain the Linux allocation
/// namespace so libraries can use pkey_mprotect as an ordinary mprotect with
/// validated key lifetime.
static PKEYS: SpinNoIrqLock<BTreeMap<usize, u16>> = SpinNoIrqLock::new(BTreeMap::new());

pub(crate) fn pkey_process_exit(pid: usize) {
    PKEYS.lock().remove(&pid);
}

pub(crate) fn pkey_process_fork(parent_pid: usize, child_pid: usize) {
    let mut table = PKEYS.lock();
    if let Some(mask) = table.get(&parent_pid).copied() {
        table.insert(child_pid, mask);
    }
}

pub fn sys_pkey_alloc(flags: usize, access_rights: usize) -> SysResult {
    if flags != 0 || access_rights & !0x3 != 0 {
        return Err(SysError::EINVAL);
    }
    let pid = current_task().ok_or(SysError::ESRCH)?.pid();
    let mut table = PKEYS.lock();
    let used = table.entry(pid).or_insert(1); // key zero is permanently reserved
    let key = (1..16)
        .find(|key| *used & (1u16 << key) == 0)
        .ok_or(SysError::ENOSPC)?;
    *used |= 1u16 << key;
    Ok(key as isize)
}

pub fn sys_pkey_free(key: usize) -> SysResult {
    if key == 0 || key >= 16 {
        return Err(SysError::EINVAL);
    }
    let pid = current_task().ok_or(SysError::ESRCH)?.pid();
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    if task.with_vm_space(|space| space.uses_pkey(key as u8)) {
        return Err(SysError::EBUSY);
    }
    let mut table = PKEYS.lock();
    let used = table.get_mut(&pid).ok_or(SysError::EINVAL)?;
    if *used & (1u16 << key) == 0 {
        return Err(SysError::EINVAL);
    }
    *used &= !(1u16 << key);
    Ok(0)
}

pub fn sys_pkey_mprotect(addr: VirtAddr, len: usize, prot: i32, key: usize) -> SysResult {
    if key >= 16 {
        return Err(SysError::EINVAL);
    }
    if key != 0 {
        let pid = current_task().ok_or(SysError::ESRCH)?.pid();
        if PKEYS
            .lock()
            .get(&pid)
            .is_none_or(|used| *used & (1u16 << key) == 0)
        {
            return Err(SysError::EINVAL);
        }
    }
    sys_mprotect_impl(addr, len, prot, Some(key as u8))
}

bitflags! {
    // 这些数值直接对应 glibc <bits/mman-linux.h> 里定义的 mmap 标志
    #[derive(Default)]
    pub struct MmapFlags: i32 {
        // 下面三种共享语义彼此排斥，三选一
        /// 写入对其他映射可见，即共享映射
        const MAP_SHARED = 0x01;
        /// 写入只在当前进程内生效，即私有映射
        const MAP_PRIVATE = 0x02;
        /// 在共享映射基础上额外做参数合法性检查
        const MAP_SHARED_VALIDATE = 0x03;
        const MAP_TYPE_MASK = 0x0f;

        // 以下为可以与上面组合叠加的附加标志
        /// 严格使用调用方给出的 addr 作为映射地址
        const MAP_FIXED = 0x10;
        /// 不绑定文件的匿名映射
        const MAP_ANONYMOUS = 0x20;
        const MAP_GROWSDOWN = 0x00100;
        const MAP_DENYWRITE = 0x00800;
        const MAP_EXECUTABLE = 0x01000;
        /// Lock the new mapping as if mlock had been applied to it.
        const MAP_LOCKED = 0x02000;
        /// 不为映射保留交换空间
        const MAP_NORESERVE = 0x04000;
        const MAP_POPULATE = 0x08000;
        const MAP_NONBLOCK = 0x10000;
        const MAP_STACK = 0x20000;
        const MAP_HUGETLB = 0x40000;
        const MAP_SYNC = 0x80000;
        const MAP_FIXED_NOREPLACE = 0x100000;
        const MAP_UNINITIALIZED = 0x4000000;
    }
}

const MAP_HUGE_MASK: i32 = 0xfc00_0000u32 as i32;
const MMAP_KNOWN_BITS: i32 = MmapFlags::MAP_TYPE_MASK.bits
    | MmapFlags::MAP_FIXED.bits
    | MmapFlags::MAP_ANONYMOUS.bits
    | MmapFlags::MAP_GROWSDOWN.bits
    | MmapFlags::MAP_DENYWRITE.bits
    | MmapFlags::MAP_EXECUTABLE.bits
    | MmapFlags::MAP_LOCKED.bits
    | MmapFlags::MAP_NORESERVE.bits
    | MmapFlags::MAP_POPULATE.bits
    | MmapFlags::MAP_NONBLOCK.bits
    | MmapFlags::MAP_STACK.bits
    | MmapFlags::MAP_HUGETLB.bits
    | MmapFlags::MAP_SYNC.bits
    | MmapFlags::MAP_FIXED_NOREPLACE.bits
    | MmapFlags::MAP_UNINITIALIZED.bits
    | MAP_HUGE_MASK;

bitflags! {
    // 数值同样取自 <bits/mman-linux.h>
    // 注意：bitflags 官方文档专门提醒避免定义零值标志，这里不引入零值
    pub struct MmapProt: i32 {
        /// 该页可读
        const PROT_READ = 0x1;
        /// 该页可写
        const PROT_WRITE = 0x2;
        /// 该页可执行
        const PROT_EXEC = 0x4;
    }
}

bitflags! {
    /// mremap 使用的标志集合，允许传 0，也允许把下列各位组合起来
    pub struct MremapFlags: i32 {
        /// 默认行为下，如果原地址周边空间不足以扩张就会失败。一旦置位本标志，
        /// 内核在需要时可以把整个映射迁到另一段虚拟地址；发生迁移后，原先指向旧
        /// 位置的绝对指针就不再有效，因此应当改用相对映射起点的偏移量来寻址。
        const MAYMOVE    = 1 << 0;
        /// 语义类比于 mmap 的 MAP_FIXED。置位后 mremap 会读取第五个参数
        /// new_address（要求页对齐），并强制把映射迁到那里；落在目标区间
        /// [new_address, new_size) 内的任何既有映射都将被先行解除。
        ///
        /// 注意 MREMAP_FIXED 必须与 MREMAP_MAYMOVE 一起出现。
        const FIXED      = 1 << 1;
        /// 同样要搭配 MREMAP_MAYMOVE 使用：将映射重映射到新地址，同时保留
        /// old_address 处原来的映射，不予解除。
        ///
        /// 此标志仅适用于私有匿名映射（参见 mmap 处对 MAP_PRIVATE 与 MAP_ANONYMOUS 的描述）。
        ///
        /// 操作结束后，再次访问 old_address/old_size 这段区间会产生缺页。若该范围之前已用
        /// userfaultfd 注册，则交给相应 handler 接管；否则内核会补上一张清零页作为兜底。
        ///
        /// 凭借此标志可以在不丢失源映射的前提下原子地复制一份映射，典型用途见 NOTES。
        const DONTUNMAP  = 1 << 2;
    }
}

bitflags! {
    pub struct MSyncFlags: i32 {
        const MS_ASYNC = 0x1;
        const MS_INVALIDATE = 0x2;
        const MS_SYNC = 0x4;
    }
}

bitflags! {
    pub struct MLockAllFlags: i32 {
        const MCL_CURRENT = 0x1;
        const MCL_FUTURE = 0x2;
        const MCL_ONFAULT = 0x4;
    }
}

bitflags! {
    pub struct MLock2Flags: i32 {
        const MLOCK_ONFAULT = 0x1;
    }
}

impl From<MmapProt> for MapPerm {
    fn from(prot: MmapProt) -> Self {
        // 用户位始终开启；其余三位按 prot 的对应位逐对翻译
        let pairs = [
            (MmapProt::PROT_READ, Self::R),
            (MmapProt::PROT_WRITE, Self::W),
            (MmapProt::PROT_EXEC, Self::X),
        ];
        let mut result = pairs
            .into_iter()
            .filter(|(bit, _)| prot.contains(*bit))
            .fold(Self::U, |acc, (_, perm)| acc | perm);
        // RISC-V 页表把 W=1,R=0 定义为保留编码；Linux 在该架构上
        // 也把可写映射规范化为可读写，避免硬件反复缺页。
        #[cfg(target_arch = "riscv64")]
        if result.contains(Self::W) {
            result.insert(Self::R);
        }
        result
        // ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/syscall/mm.rs
    }
}

/// syscall mmap
pub fn sys_mmap(
    addr: VirtAddr,
    length: usize,
    prot: i32,
    flags: i32,
    fd: usize,
    offset: usize,
) -> SysResult {
    let map_type = flags & MmapFlags::MAP_TYPE_MASK.bits;
    let shared_validate = map_type == MmapFlags::MAP_SHARED_VALIDATE.bits;
    let unknown = flags & !MMAP_KNOWN_BITS;
    if unknown != 0 {
        return Err(if shared_validate {
            SysError::EOPNOTSUPP
        } else {
            SysError::EINVAL
        });
    }
    let mflags = MmapFlags::from_bits(flags).ok_or(SysError::EINVAL)?;
    let mprot = MmapProt::from_bits(prot).ok_or(SysError::EINVAL)?;
    let wants_write = mprot.contains(MmapProt::PROT_WRITE);
    let wants_exec = mprot.contains(MmapProt::PROT_EXEC);
    let perm = MapPerm::from(mprot);
    let task = current_task().ok_or(SysError::ESRCH)?.clone();

    let anon = mflags.contains(MmapFlags::MAP_ANONYMOUS);
    let fixed = mflags.contains(MmapFlags::MAP_FIXED);
    let no_replace = mflags.contains(MmapFlags::MAP_FIXED_NOREPLACE);
    let explicit_lock = mflags.contains(MmapFlags::MAP_LOCKED);
    let shared = match map_type {
        value if value == MmapFlags::MAP_SHARED.bits => true,
        value if value == MmapFlags::MAP_SHARED_VALIDATE.bits => true,
        value if value == MmapFlags::MAP_PRIVATE.bits => false,
        _ => return Err(SysError::EINVAL),
    };

    // RyOS has no grow-down VMA or huge-page ABI.  Accepting either as an
    // ordinary 4 KiB mapping would silently violate later fault semantics.
    if mflags.contains(MmapFlags::MAP_GROWSDOWN)
        || mflags.contains(MmapFlags::MAP_HUGETLB)
        || flags & MAP_HUGE_MASK != 0
        || mflags.contains(MmapFlags::MAP_UNINITIALIZED)
    {
        return Err(SysError::EOPNOTSUPP);
    }
    // MAP_SYNC requires a DAX-like persistent mapping and is meaningful only
    // with MAP_SHARED_VALIDATE.  No current backing implements that contract.
    if mflags.contains(MmapFlags::MAP_SYNC) {
        return Err(SysError::EOPNOTSUPP);
    }
    if fixed && no_replace {
        return Err(SysError::EINVAL);
    }
    if mflags.contains(MmapFlags::MAP_STACK) && (!anon || shared) {
        return Err(SysError::EINVAL);
    }

    let exact = fixed || no_replace;
    if length == 0 || offset % PAGE_SIZE != 0 || (exact && (addr.0 == 0 || addr.page_offset() != 0))
    {
        return Err(SysError::EINVAL);
    }
    let aligned_len = length
        .checked_add(PAGE_SIZE - 1)
        .map(|value| value & !(PAGE_SIZE - 1))
        .filter(|&value| value != 0)
        .ok_or(SysError::ENOMEM)?;
    let fixed_end = if exact {
        let end = addr.0.checked_add(aligned_len).ok_or(SysError::ENOMEM)?;
        if end > Constant::USER_ADDR_SPACE.end {
            return Err(SysError::ENOMEM);
        }
        if no_replace && task.with_vm_space(|space| space.check_free(addr, aligned_len).is_err()) {
            return Err(SysError::EEXIST);
        }
        Some(end)
    } else {
        None
    };
    let as_limit =
        crate::syscall::misc::task_rlimit(&task, crate::syscall::misc::Resource::AS).rlim_cur;
    let virtual_after = task.with_vm_space(|space| {
        let replaced = fixed
            .then(|| space.mapped_bytes_overlapping(addr, aligned_len))
            .unwrap_or(0);
        space
            .mapped_bytes()
            .saturating_sub(replaced)
            .saturating_add(aligned_len)
    });
    if as_limit != crate::syscall::misc::RLIM_INFINITY && virtual_after > as_limit {
        return Err(SysError::ENOMEM);
    }
    let memlock_limit =
        crate::syscall::misc::task_rlimit(&task, crate::syscall::misc::Resource::MEMLOCK).rlim_cur;
    let privileged_lock =
        task.euid() == 0 || task.has_capability(crate::task::cap::CapSet::IpcLock);
    if !privileged_lock {
        let locked_after = task.with_vm_space(|space| {
            if !explicit_lock && space.future_lock_mode() == VmLockMode::Unlocked {
                0
            } else {
                let replaced = fixed
                    .then(|| space.locked_bytes_overlapping(addr, aligned_len))
                    .unwrap_or(0);
                space
                    .locked_bytes()
                    .saturating_sub(replaced)
                    .saturating_add(aligned_len)
            }
        });
        if locked_after > memlock_limit {
            return Err(SysError::EAGAIN);
        }
    }
    if !anon && offset.checked_add(aligned_len).is_none() {
        return Err(SysError::EOVERFLOW);
    }
    // 在任何 MAP_FIXED 破坏动作前完成 fd/权限/共享后备的全部可失败准备。
    let file_obj = if anon {
        None
    } else {
        let file_obj = fd_file(fd)?;
        if !file_obj.readable() || (shared && wants_write && !file_obj.writable()) {
            return Err(SysError::EACCES);
        }
        if let Some(ring) = file_obj.downcast_ref::<crate::syscall::io_uring::IoUringFile>() {
            ring.validate_mmap(offset, aligned_len, shared)?;
        }
        if let Some(event) = file_obj.downcast_ref::<crate::syscall::perf_event::PerfEventFile>() {
            event.validate_mmap(offset, aligned_len, shared)?;
        }
        if let Some(map) = file_obj.downcast_ref::<crate::syscall::bpf::BpfMap>() {
            map.validate_mmap(offset, aligned_len, shared, wants_write)?;
        }
        Some(file_obj)
    };
    let file_inode = file_obj.as_ref().map(|file| file.inode()).transpose()?;
    let _memfd_seal_guard = file_inode
        .as_ref()
        .filter(|inode| inode.inode_inner().is_memfd())
        .map(|inode| inode.inode_inner().memfd_seal_gate.lock());
    if let Some(inode) = file_inode.as_ref() {
        inode
            .inode_inner()
            .check_memfd_mapping_locked(shared, wants_write, wants_exec)?;
    }
    let secret_mapping = file_inode
        .as_ref()
        .is_some_and(|inode| inode.inode_inner().is_secretmem());
    if shared && wants_write {
        if let Some(inode) = file_inode.as_ref() {
            inode.clone().prepare_writeback();
        }
    }

    let backing = if anon && shared {
        Some(crate::ipc::sysv::ShmSegment::new_ephemeral(
            aligned_len,
            task.pid(),
        ))
    } else {
        None
    };

    let populate = explicit_lock
        || task.with_vm_space(|space| space.future_lock_mode() == VmLockMode::Locked)
        || (mflags.contains(MmapFlags::MAP_POPULATE) && !mflags.contains(MmapFlags::MAP_NONBLOCK));
    let base_va = task.with_mut_vm_space(|space| {
        if fixed {
            if space.range_has_seal(addr, aligned_len) {
                return Err(SysError::EPERM);
            }
        }
        let lock_mode = if explicit_lock {
            VmLockMode::Locked
        } else {
            space.future_lock_mode()
        };
        let advice = if secret_mapping {
            VmAdvice::DONTFORK | VmAdvice::DONTDUMP
        } else {
            VmAdvice::empty()
        };
        let vm_backing = match file_obj {
            Some(file) => VmBacking::File(file),
            None => backing.map_or(VmBacking::None, VmBacking::Shm),
        };
        space.map_mmap_transactional(
            addr,
            aligned_len,
            perm,
            mflags,
            vm_backing,
            offset,
            fixed,
            populate,
            lock_mode,
            advice,
        )
    })?;
    if fixed {
        crate::syscall::userfaultfd::userfaultfd_unmap(
            task.pid(),
            addr.0,
            fixed_end.ok_or(SysError::EINVAL)?,
        );
    }
    Ok(base_va.0 as _)
}

/// syscall munmap
pub fn sys_munmap(addr: VirtAddr, mut length: usize) -> SysResult {
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    if length == 0 || addr.page_offset() != 0 {
        return Err(SysError::EINVAL);
    }
    // length 向上取整到页边界
    length = length
        .checked_add(Constant::PAGE_SIZE - 1)
        .map(|value| value & !(Constant::PAGE_SIZE - 1))
        .filter(|&value| value != 0)
        .ok_or(SysError::EINVAL)?;
    let end = addr.0.checked_add(length).ok_or(SysError::EINVAL)?;
    if end > Constant::USER_ADDR_SPACE.end {
        return Err(SysError::EINVAL);
    }
    task.with_mut_vm_space(|space| {
        if space.range_has_seal(addr, length) {
            return Err(SysError::EPERM);
        }
        // Linux 允许范围中包含空洞；所有实际命中的 VMA 合并成一次
        // TLB 屏障，ACK 后再释放退役帧。
        space.unmap_range(addr, length)?;
        crate::syscall::userfaultfd::userfaultfd_unmap(task.pid(), addr.0, end);
        Ok(())
    })?;
    Ok(0)
}

/// syscall mprotect
pub fn sys_mprotect(addr: VirtAddr, length: usize, prot: i32) -> SysResult {
    sys_mprotect_impl(addr, length, prot, None)
}

fn sys_mprotect_impl(
    addr: VirtAddr,
    mut length: usize,
    prot: i32,
    logical_pkey: Option<u8>,
) -> SysResult {
    if addr.page_offset() != 0 || length == 0 {
        return Err(SysError::EINVAL);
    }
    let mprot = MmapProt::from_bits(prot).ok_or(SysError::EINVAL)?;
    length = length
        .checked_add(Constant::PAGE_SIZE - 1)
        .map(|value| value & !(Constant::PAGE_SIZE - 1))
        .filter(|&value| value != 0)
        .ok_or(SysError::ENOMEM)?;
    let end = checked_user_end(addr, length)?;
    let req_perm = MapPerm::from(mprot);
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let checks_memfd = req_perm.intersects(MapPerm::W | MapPerm::X);

    loop {
        // Discover candidate memfd inodes without retaining the address-space
        // lock, then lock their seal gates in a stable order before taking the
        // write lock.  The second walk below detects a concurrent MAP_FIXED
        // replacement and retries, avoiding both ABBA deadlock and a partial
        // mprotect result.
        let mut memfds = if checks_memfd && crate::fs::vfs::inode::has_live_restricted_memory() {
            task.with_vm_space(|space| collect_memfd_inodes(space, addr, end))?
        } else {
            Vec::new()
        };
        memfds.sort_by_key(|inode| Arc::as_ptr(inode) as *const () as usize);
        memfds.dedup_by(|left, right| Arc::ptr_eq(left, right));
        let seal_guards: Vec<_> = memfds
            .iter()
            .map(|inode| inode.inode_inner().memfd_seal_gate.lock())
            .collect();

        let applied = task.with_mut_vm_space(|space| -> Result<bool, SysError> {
            // 任一页未映射则整体失败；同一 vm 锁内先验证再修改，避免
            // 部分成功和 TOCTOU。所有命中 VMA 共享一次 TLB 屏障。
            mapped_range_in(space, addr, end)?;
            if space.range_has_seal(addr, length) {
                return Err(SysError::EPERM);
            }
            let mut retry = false;
            if checks_memfd {
                space.for_each_area_in(addr, end, |region| {
                    let VmBacking::File(file) = &region.file else {
                        return ControlFlow::Continue(());
                    };
                    let Ok(inode) = file.inode() else {
                        return ControlFlow::Break(SysError::EINVAL);
                    };
                    if !inode.inode_inner().is_memfd() && !inode.inode_inner().is_secretmem() {
                        return ControlFlow::Continue(());
                    }
                    if !memfds.iter().any(|held| Arc::ptr_eq(held, &inode)) {
                        retry = true;
                        return ControlFlow::Continue(());
                    }
                    if let Err(error) = inode.inode_inner().check_memfd_mapping_locked(
                        region.map_flags.contains(MapFlags::SHARED),
                        req_perm.contains(MapPerm::W),
                        req_perm.contains(MapPerm::X),
                    ) {
                        return ControlFlow::Break(error);
                    }
                    ControlFlow::Continue(())
                })?;
                if retry {
                    return Ok(false);
                }
            }
            if req_perm.contains(MapPerm::W) {
                // MAP_SHARED 且文件后备时:文件须可写(否则 EACCES),并预置回写。
                space.for_each_area_in(addr, end, |region| {
                    if region.map_flags.contains(MapFlags::SHARED) {
                        if let VmBacking::File(file) = &region.file {
                            if !file.writable() {
                                return ControlFlow::Break(SysError::EACCES);
                            }
                            match file.inode() {
                                Ok(inode) => inode.prepare_writeback(),
                                Err(err) => return ControlFlow::Break(err),
                            }
                        }
                    }
                    ControlFlow::Continue(())
                })?;
            }
            space.protect_range(addr, length, req_perm)?;
            if let Some(key) = logical_pkey {
                // The same locked preflight just proved the complete range.
                // Failure here would be an internal VMA-tree invariant bug;
                // returning it after changing PTE permissions would expose a
                // partial pkey_mprotect transaction.
                space
                    .set_pkey_range(addr, length, key)
                    .expect("pkey metadata update failed after locked range preflight");
            }
            Ok(true)
        });
        drop(seal_guards);
        match applied? {
            true => return Ok(0),
            false => core::hint::spin_loop(),
        }
    }
}

fn collect_memfd_inodes(
    space: &UserAddrSpace,
    addr: VirtAddr,
    end: VirtAddr,
) -> Result<Vec<Arc<dyn Inode>>, SysError> {
    mapped_range_in(space, addr, end)?;
    let mut inodes = Vec::new();
    space.for_each_area_in(addr, end, |region| {
        if let VmBacking::File(file) = &region.file {
            match file.inode() {
                Ok(inode)
                    if inode.inode_inner().is_memfd() || inode.inode_inner().is_secretmem() =>
                {
                    inodes.push(inode)
                }
                Ok(_) => {}
                Err(error) => return ControlFlow::Break(error),
            }
        }
        ControlFlow::Continue(())
    })?;
    Ok(inodes)
}

fn checked_user_end(addr: VirtAddr, length: usize) -> Result<VirtAddr, SysError> {
    let user_top = Constant::USER_ADDR_SPACE.end;
    let limit = addr.0.checked_add(length).ok_or(SysError::ENOMEM)?;
    // 起点已越界、或终点超出用户地址空间上限，均视作 ENOMEM
    match addr.0 < user_top && limit <= user_top {
        true => Ok(VirtAddr::from(limit)),
        false => Err(SysError::ENOMEM),
    }
}

fn ensure_mapped_range(addr: VirtAddr, length: usize) -> SysResult {
    if length == 0 {
        return Ok(0);
    }
    let limit = checked_user_end(addr, length)?;
    let tcb = current_task().ok_or(SysError::ESRCH)?.clone();
    tcb.with_mut_vm_space(|space| mapped_range_in(space, addr, limit))
}

/// 在调用方已持有同一地址空间锁时校验区间无洞。
/// 这个锁内版本供 MADV_DONTNEED 先校验后改 PTE，避免两次
/// `with_mut_vm_space` 之间被同进程其他线程 munmap 的 TOCTOU。
fn mapped_range_in(space: &UserAddrSpace, addr: VirtAddr, limit: VirtAddr) -> SysResult {
    // 借用式无洞校验:逐 VMA 只借用不克隆(替代原 get_area_view 逐 VMA 克隆)。
    // 空洞→ENOMEM;尾页按整页归属——语义细节见 for_each_area_in 说明。
    space.for_each_area_in(addr, limit, |_| ControlFlow::Continue(()))
}

fn page_covered_len(addr: VirtAddr, length: usize) -> Result<usize, SysError> {
    if length == 0 {
        return Ok(0);
    }
    // 把首页内偏移并入长度后再向上取整到整页，全程用 checked 防溢出
    let page_mask = Constant::PAGE_SIZE - 1;
    addr.page_offset()
        .checked_add(length)
        .and_then(|span| span.checked_add(page_mask))
        .map(|rounded| rounded & !page_mask)
        .ok_or(SysError::ENOMEM)
}

// ★[LTP mincore02 mincore03] mincore(addr,length,vec): 逐页回报驻留位(bit0=1 表示该页已在物理内存)。
//   - addr 必须页对齐, 否则 EINVAL;
//   - [addr,addr+length) 必须无空洞映射, 否则 ENOMEM(复用 ensure_mapped_range);
//   - vec 必须可写 ceil(length/PAGE) 字节, 否则 EFAULT(复用 writer_slice);
//   驻留判定用 page_table 翻译: 已缺页装入的页 translate_vpn 为 Some, 惰性未触碰的页为 None。
pub fn sys_mincore(addr: VirtAddr, length: usize, vec: usize) -> SysResult {
    if addr.page_offset() != 0 {
        return Err(SysError::EINVAL);
    }
    if length == 0 {
        return Ok(0);
    }
    // 区间必须完整映射(与 msync/mlock 同一 ENOMEM 语义)。
    ensure_mapped_range(addr, length)?;
    let nr_pages = page_covered_len(addr, length)? / Constant::PAGE_SIZE;
    // vec 需可写 nr_pages 字节, 不可写即 EFAULT。
    let out = writer_slice::<u8>(vec, nr_pages)?;
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let dst = out.to_mut();
    task.with_mut_vm_space(|space| {
        for i in 0..nr_pages {
            let vpn = (addr + i * Constant::PAGE_SIZE).floor();
            // 页表可翻译 => 该页已驻留物理内存; bit0 置 1, 其余位保持 0。
            dst[i] = space.page_resident(vpn) as u8;
        }
    });
    Ok(0)
}

pub async fn sys_msync(addr: VirtAddr, length: usize, flags: i32) -> SysResult {
    match addr.page_offset() != 0 {
        true => return Err(SysError::EINVAL),
        false => {}
    }
    let sync_flags = MSyncFlags::from_bits(flags).ok_or(SysError::EINVAL)?;
    // MS_SYNC 与 MS_ASYNC 语义互斥，不可同时置位
    let both_modes = MSyncFlags::MS_SYNC | MSyncFlags::MS_ASYNC;
    if let true = sync_flags.contains(both_modes) {
        return Err(SysError::EINVAL);
    }
    if length == 0 {
        return Ok(0);
    }

    // Keep every user mapping stable while harvesting hardware PTE.D, but
    // never perform filesystem writeback under the vm lock.  A small reserve
    // covers the overwhelmingly common one-inode mapping without allocating
    // in the critical section; additional distinct files remain correct.
    let limit = checked_user_end(addr, length)?;
    let mut inodes: Vec<Arc<dyn crate::fs::vfs::Inode>> = Vec::new();
    inodes.try_reserve(8).map_err(|_| SysError::ENOMEM)?;
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let vm = task.get_vm_space();
    loop {
        inodes.clear();
        let complete = {
            // PTE/VMA metadata is only observed, never modified.  A read
            // guard keeps munmap/exec out while allowing concurrent uaccess
            // and unrelated metadata readers in the same process.
            let space = vm.rlock();
            mapped_range_in(&space, addr, limit)?;
            space.harvest_shared_file_range(addr, length, &mut inodes)
        };
        if complete {
            break;
        }
        let old_capacity = inodes.capacity();
        let wanted = old_capacity.checked_mul(2).ok_or(SysError::ENOMEM)?;
        inodes
            .try_reserve_exact(wanted)
            .map_err(|_| SysError::ENOMEM)?;
    }
    // MS_ASYNC/flags=0 are allowed to return earlier, but a complete
    // synchronous clean is a stronger durability guarantee and reuses the
    // existing generation-safe page-cache writeback protocol.
    for inode in inodes {
        inode.sync(false).await?;
    }
    Ok(0)
}

const MADV_NORMAL: i32 = 0;
const MADV_RANDOM: i32 = 1;
const MADV_SEQUENTIAL: i32 = 2;
const MADV_WILLNEED: i32 = 3;
const MADV_DONTNEED: i32 = 4;
const MADV_FREE: i32 = 8;
const MADV_REMOVE: i32 = 9;
const MADV_DONTFORK: i32 = 10;
const MADV_DOFORK: i32 = 11;
const MADV_MERGEABLE: i32 = 12;
const MADV_UNMERGEABLE: i32 = 13;
const MADV_HUGEPAGE: i32 = 14;
const MADV_NOHUGEPAGE: i32 = 15;
const MADV_DONTDUMP: i32 = 16;
const MADV_DODUMP: i32 = 17;
const MADV_WIPEONFORK: i32 = 18;
const MADV_KEEPONFORK: i32 = 19;
const MADV_COLD: i32 = 20;
const MADV_PAGEOUT: i32 = 21;
const MADV_POPULATE_READ: i32 = 22;
const MADV_POPULATE_WRITE: i32 = 23;
const MADV_COLLAPSE: i32 = 25;

fn normalized_vm_range(addr: VirtAddr, length: usize) -> Result<(VirtAddr, usize), SysError> {
    if length == 0 {
        return Ok((addr.floor().start_addr(), 0));
    }
    let base = addr.floor().start_addr();
    let span = page_covered_len(addr, length)?;
    checked_user_end(base, span)?;
    Ok((base, span))
}

fn madvise_space(
    space: &mut UserAddrSpace,
    addr: VirtAddr,
    length: usize,
    advice: i32,
) -> SysResult {
    if addr.page_offset() != 0 {
        return Err(SysError::EINVAL);
    }
    if length == 0 {
        return Ok(0);
    }
    let span = page_covered_len(addr, length)?;
    let limit = checked_user_end(addr, span)?;
    mapped_range_in(space, addr, limit)?;

    let mut any_locked = false;
    let mut all_private_anon = true;
    let mut all_file_backed = true;
    let mut any_secret = false;
    space.for_each_area_in(addr, limit, |region| {
        any_locked |= region.lock_mode != VmLockMode::Unlocked;
        all_private_anon &=
            matches!(&region.file, VmBacking::None) && !region.map_flags.contains(MapFlags::SHARED);
        all_file_backed &= matches!(&region.file, VmBacking::File(_));
        any_secret |= matches!(&region.file, VmBacking::File(file)
            if file.inode().is_ok_and(|inode| inode.inode_inner().is_secretmem()));
        ControlFlow::Continue(())
    })?;

    let changes_mapping = matches!(
        advice,
        MADV_DONTNEED
            | MADV_FREE
            | MADV_REMOVE
            | MADV_DONTFORK
            | MADV_DOFORK
            | MADV_MERGEABLE
            | MADV_UNMERGEABLE
            | MADV_HUGEPAGE
            | MADV_NOHUGEPAGE
            | MADV_DONTDUMP
            | MADV_DODUMP
            | MADV_WIPEONFORK
            | MADV_KEEPONFORK
            | MADV_PAGEOUT
            | MADV_COLLAPSE
    );
    if changes_mapping && space.range_has_seal(addr, span) {
        return Err(SysError::EPERM);
    }
    if any_secret
        && matches!(
            advice,
            MADV_DOFORK | MADV_DODUMP | MADV_WIPEONFORK | MADV_KEEPONFORK
        )
    {
        return Err(SysError::EPERM);
    }

    match advice {
        MADV_NORMAL | MADV_RANDOM | MADV_SEQUENTIAL => Ok(0),
        MADV_WILLNEED | MADV_POPULATE_READ => space
            .ensure_access(addr, span, MemAccessKind::READ)
            .map(|_| 0)
            .map_err(|_| SysError::EFAULT),
        MADV_POPULATE_WRITE => space
            .ensure_access(addr, span, MemAccessKind::WRITE)
            .map(|_| 0)
            .map_err(|_| SysError::EFAULT),
        MADV_DONTNEED => {
            if any_locked {
                return Err(SysError::EINVAL);
            }
            space.discard_resident_pages(addr, span);
            Ok(0)
        }
        MADV_FREE => {
            if any_locked || !all_private_anon {
                return Err(SysError::EINVAL);
            }
            // RyOS has no anonymous swap/LRU.  Immediate reclaim is a valid
            // outcome of MADV_FREE: a later read observes zero just as if
            // pressure reclaimed the page immediately after the syscall.
            space.discard_resident_pages(addr, span);
            Ok(0)
        }
        MADV_PAGEOUT => {
            if any_locked {
                return Err(SysError::EINVAL);
            }
            if !all_file_backed {
                return Err(SysError::EOPNOTSUPP);
            }
            // True PAGEOUT must write dirty cache pages and reclaim the exact
            // file ranges after dropping the mm lock.  Merely removing this
            // process's PTEs is MADV_DONTNEED, not PAGEOUT, so expose the
            // missing range-writeback transaction honestly.
            Err(SysError::EOPNOTSUPP)
        }
        MADV_DONTFORK => space.set_advice_range(addr, span, VmAdvice::DONTFORK, VmAdvice::empty()),
        MADV_DOFORK => space.set_advice_range(addr, span, VmAdvice::empty(), VmAdvice::DONTFORK),
        MADV_WIPEONFORK => {
            if !all_private_anon {
                return Err(SysError::EINVAL);
            }
            space.set_advice_range(addr, span, VmAdvice::WIPEONFORK, VmAdvice::empty())
        }
        MADV_KEEPONFORK => {
            space.set_advice_range(addr, span, VmAdvice::empty(), VmAdvice::WIPEONFORK)
        }
        MADV_DONTDUMP => space.set_advice_range(addr, span, VmAdvice::DONTDUMP, VmAdvice::empty()),
        MADV_DODUMP => space.set_advice_range(addr, span, VmAdvice::empty(), VmAdvice::DONTDUMP),
        MADV_HUGEPAGE => {
            space.set_advice_range(addr, span, VmAdvice::HUGEPAGE, VmAdvice::NOHUGEPAGE)
        }
        MADV_NOHUGEPAGE => {
            space.set_advice_range(addr, span, VmAdvice::NOHUGEPAGE, VmAdvice::HUGEPAGE)
        }
        // Hole punching, KSM, anonymous swapping/LRU ageing and synchronous
        // THP collapse require subsystems RyOS does not have.  Report the
        // boundary instead of pretending that the requested transition ran.
        MADV_REMOVE | MADV_MERGEABLE | MADV_UNMERGEABLE | MADV_COLD | MADV_COLLAPSE => {
            Err(SysError::EOPNOTSUPP)
        }
        _ => Err(SysError::EINVAL),
    }
}

pub fn sys_madvise(addr: VirtAddr, length: usize, advice: i32) -> SysResult {
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    task.with_mut_vm_space(|space| madvise_space(space, addr, length, advice))
}

fn can_lock_unlimited(task: &Arc<TaskBlock>) -> bool {
    task.euid() == 0 || task.has_capability(crate::task::cap::CapSet::IpcLock)
}

fn lock_range(addr: VirtAddr, length: usize, mode: VmLockMode) -> SysResult {
    let (base, span) = normalized_vm_range(addr, length)?;
    if span == 0 {
        return Ok(0);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let limit =
        crate::syscall::misc::task_rlimit(&task, crate::syscall::misc::Resource::MEMLOCK).rlim_cur;
    task.with_mut_vm_space(|space| -> SysResult {
        let added = space.unlocked_bytes_in_range(base, span)?;
        if !can_lock_unlimited(&task) && space.locked_bytes().saturating_add(added) > limit {
            return Err(SysError::ENOMEM);
        }
        if mode == VmLockMode::Locked {
            space
                .populate_lock_range(base, span)
                .map_err(|_| SysError::ENOMEM)?;
        }
        space.set_lock_range(base, span, mode)?;
        Ok(0)
    })
}

pub fn sys_mlock(addr: VirtAddr, length: usize) -> SysResult {
    lock_range(addr, length, VmLockMode::Locked)
}

pub fn sys_mlock2(addr: VirtAddr, length: usize, flags: i32) -> SysResult {
    let flags = MLock2Flags::from_bits(flags).ok_or(SysError::EINVAL)?;
    let mode = if flags.contains(MLock2Flags::MLOCK_ONFAULT) {
        VmLockMode::OnFault
    } else {
        VmLockMode::Locked
    };
    lock_range(addr, length, mode)
}

pub fn sys_munlock(addr: VirtAddr, length: usize) -> SysResult {
    let (base, span) = normalized_vm_range(addr, length)?;
    if span == 0 {
        return Ok(0);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    task.with_mut_vm_space(|space| space.set_lock_range(base, span, VmLockMode::Unlocked))
}

pub fn sys_mlockall(flags: i32) -> SysResult {
    let flags = MLockAllFlags::from_bits(flags).ok_or(SysError::EINVAL)?;
    if flags.is_empty()
        || (flags.contains(MLockAllFlags::MCL_ONFAULT)
            && !flags.intersects(MLockAllFlags::MCL_CURRENT | MLockAllFlags::MCL_FUTURE))
    {
        return Err(SysError::EINVAL);
    }
    let mode = if flags.contains(MLockAllFlags::MCL_ONFAULT) {
        VmLockMode::OnFault
    } else {
        VmLockMode::Locked
    };
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let limit =
        crate::syscall::misc::task_rlimit(&task, crate::syscall::misc::Resource::MEMLOCK).rlim_cur;
    task.with_mut_vm_space(|space| -> SysResult {
        if flags.contains(MLockAllFlags::MCL_CURRENT)
            && !can_lock_unlimited(&task)
            && space.mapped_bytes() > limit
        {
            return Err(SysError::ENOMEM);
        }
        if flags.contains(MLockAllFlags::MCL_CURRENT) {
            if mode == VmLockMode::Locked {
                for range in space.vma_ranges() {
                    space
                        .populate_lock_range(range.start, range.end.0 - range.start.0)
                        .map_err(|_| SysError::ENOMEM)?;
                }
            }
            space.lock_all_current(mode);
        }
        if flags.contains(MLockAllFlags::MCL_FUTURE) {
            space.set_future_lock_mode(mode);
        }
        Ok(0)
    })
}

pub fn sys_munlockall() -> SysResult {
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    task.with_mut_vm_space(|space| {
        space.unlock_all();
        Ok(0)
    })
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/mm.rs
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CacheStatRange {
    off: u64,
    len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CacheStat {
    nr_cache: u64,
    nr_dirty: u64,
    nr_writeback: u64,
    nr_evicted: u64,
    nr_recently_evicted: u64,
}

pub fn sys_cachestat(fd: usize, range_ptr: usize, stat_ptr: usize, flags: usize) -> SysResult {
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let range = read_val::<CacheStatRange>(range_ptr)?;
    let offset = usize::try_from(range.off).map_err(|_| SysError::EOVERFLOW)?;
    let file = fd_file(fd)?;
    let inode = file.inode()?;
    if inode.inode_type() != crate::fs::vfs::inode::InodeMode::FILE {
        return Err(SysError::EINVAL);
    }
    let size = inode.inode_inner().size();
    let length = if range.len == 0 {
        size.saturating_sub(offset)
    } else {
        usize::try_from(range.len).map_err(|_| SysError::EOVERFLOW)?
    };
    offset.checked_add(length).ok_or(SysError::EOVERFLOW)?;
    let (nr_cache, nr_dirty, nr_writeback, nr_evicted, nr_recently_evicted) = inode
        .cache()
        .ok_or(SysError::EOPNOTSUPP)?
        .cachestat(offset, length);
    write_val(
        stat_ptr,
        CacheStat {
            nr_cache,
            nr_dirty,
            nr_writeback,
            nr_evicted,
            nr_recently_evicted,
        },
    )?;
    Ok(0)
}

pub fn sys_process_madvise(
    pidfd: usize,
    iov_ptr: usize,
    iov_len: usize,
    advice: i32,
    flags: usize,
) -> SysResult {
    if flags != 0 || iov_len > crate::syscall::IOV_MAX {
        return Err(SysError::EINVAL);
    }
    if !matches!(
        advice,
        MADV_COLD | MADV_PAGEOUT | MADV_WILLNEED | MADV_COLLAPSE
    ) {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().ok_or(SysError::ESRCH)?.clone();
    let target = crate::syscall::fd::pidfd_target(pidfd)?;
    check_process_madvise_permission(&caller, &target)?;
    let vectors = reader_slice::<IoVec>(iov_ptr, iov_len)?.to_ref().to_vec();
    validate_iovecs(&vectors)?;
    let mut completed = 0usize;
    target.with_mut_vm_space(|space| -> SysResult {
        for vector in vectors {
            if vector.len == 0 {
                continue;
            }
            if !Arc::ptr_eq(&caller, &target)
                && space.range_has_secretmem(VirtAddr(vector.base), vector.len)
            {
                return if completed == 0 {
                    Err(SysError::EPERM)
                } else {
                    Ok(completed as isize)
                };
            }
            if let Err(error) = madvise_space(space, VirtAddr(vector.base), vector.len, advice) {
                return if completed == 0 {
                    Err(error)
                } else {
                    Ok(completed as isize)
                };
            }
            completed = completed
                .checked_add(vector.len)
                .ok_or(SysError::EOVERFLOW)?;
        }
        Ok(completed as isize)
    })
}

pub fn sys_process_mrelease(pidfd: usize, flags: usize) -> SysResult {
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().ok_or(SysError::ESRCH)?.clone();
    let target = crate::syscall::fd::pidfd_target(pidfd)?;
    check_process_vm_permission(&caller, &target)?;
    // The pidfd pins identity against PID reuse.  Releasing an address space
    // which can still execute would be corruption, so require the complete
    // thread group to have crossed its exit boundary.
    if !target.is_zombie() || target.thread_group.lock().get_alive() != 0 {
        return Err(SysError::EINVAL);
    }
    let target_vm = target.get_vm_space();
    let mut shared_with_live_task = false;
    TASK_MANAGER.for_each_task(|other| {
        if !shared_with_live_task && !Arc::ptr_eq(other, &target) && !other.is_zombie() {
            let other_vm = other.get_vm_space();
            shared_with_live_task = Arc::ptr_eq(target_vm.as_arc(), other_vm.as_arc());
        }
    });
    if shared_with_live_task {
        return Err(SysError::EBUSY);
    }
    target.with_mut_vm_space(|space| space.release_all_resident_pages());
    Ok(0)
}

pub fn sys_mseal(addr: VirtAddr, length: usize, flags: usize) -> SysResult {
    if flags != 0 || addr.page_offset() != 0 || length == 0 {
        return Err(SysError::EINVAL);
    }
    let span = page_covered_len(addr, length)?;
    checked_user_end(addr, span)?;
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    task.with_mut_vm_space(|space| space.seal_range(addr, span))
}

/// These architecture-independent numbers exist on RV/LA, but the required
/// nonlinear file PTE and hardware shadow-stack mechanisms do not.
pub fn sys_remap_file_pages(
    _addr: VirtAddr,
    _size: usize,
    _prot: usize,
    _pgoff: usize,
    _flags: usize,
) -> SysResult {
    Err(SysError::EOPNOTSUPP)
}

pub fn sys_map_shadow_stack(_addr: VirtAddr, _size: usize, _flags: usize) -> SysResult {
    Err(SysError::EOPNOTSUPP)
}

/// syscall
pub fn sys_mremap(
    old_addr: VirtAddr,
    old_size: usize,
    new_size: usize,
    flags: i32,
    new_address: usize,
) -> SysResult {
    if old_addr.page_offset() != 0 || old_size == 0 || new_size == 0 {
        return Err(SysError::EINVAL);
    }
    let align_size = |size: usize| {
        size.checked_add(Constant::PAGE_SIZE - 1)
            .map(|value| value & !(Constant::PAGE_SIZE - 1))
            .filter(|&value| value != 0)
            .ok_or(SysError::ENOMEM)
    };
    let old_size = align_size(old_size)?;
    let new_size = align_size(new_size)?;
    let old_end = old_addr.0.checked_add(old_size).ok_or(SysError::EINVAL)?;
    if old_end > Constant::USER_ADDR_SPACE.end {
        return Err(SysError::EINVAL);
    }
    let mr_flags = MremapFlags::from_bits(flags).ok_or(SysError::EINVAL)?;
    // FIXED 与 DONTUNMAP 都必须搭配 MAYMOVE；DONTUNMAP 不允许借尺寸
    // 变化隐式复制/截断原映射。
    let needs_maymove = mr_flags.intersects(MremapFlags::FIXED | MremapFlags::DONTUNMAP);
    if needs_maymove && !mr_flags.contains(MremapFlags::MAYMOVE) {
        return Err(SysError::EINVAL);
    }
    if mr_flags.contains(MremapFlags::DONTUNMAP) && old_size != new_size {
        return Err(SysError::EINVAL);
    }
    let fixed_target = if mr_flags.contains(MremapFlags::FIXED) {
        let fixed_va = VirtAddr::from(new_address);
        let fixed_end = new_address.checked_add(new_size).ok_or(SysError::EINVAL)?;
        if new_address == 0
            || fixed_va.page_offset() != 0
            || fixed_end > Constant::USER_ADDR_SPACE.end
            || (new_address < old_end && old_addr.0 < fixed_end)
        {
            return Err(SysError::EINVAL);
        }
        Some(fixed_va)
    } else {
        None
    };

    let tcb = current_task().ok_or(SysError::ESRCH)?.clone();
    let space_arc = tcb.get_vm_space();
    let mut space = space_arc.lock();

    // 旧区间必须落在一个 Mmap 型 vma 内，且该 vma 自 old_addr 起的长度足够覆盖 old_size
    let src_area = space.get_area_view(old_addr).ok_or(SysError::EINVAL)?;
    let src_covers = src_area.range_va.end.0 - old_addr.0 >= old_size;
    if matches!((src_covers, src_area.vma_type), (false, _))
        || src_area.vma_type != VmRegionKind::Mmap
    {
        return Err(SysError::EINVAL);
    }
    if src_area.sealed || space.range_has_seal(old_addr, old_size) {
        return Err(SysError::EPERM);
    }
    if mr_flags.contains(MremapFlags::DONTUNMAP) && src_area.lock_mode != VmLockMode::Unlocked {
        return Err(SysError::EOPNOTSUPP);
    }
    let locked_growth = if src_area.lock_mode == VmLockMode::Unlocked {
        0
    } else if mr_flags.contains(MremapFlags::DONTUNMAP) {
        // DONTUNMAP retains a locked placeholder and creates a second locked
        // mapping, so it consumes one additional full range.
        new_size
    } else {
        new_size.saturating_sub(old_size)
    };
    if locked_growth != 0 && !can_lock_unlimited(&tcb) {
        let limit =
            crate::syscall::misc::task_rlimit(&tcb, crate::syscall::misc::Resource::MEMLOCK)
                .rlim_cur;
        let replaced_locked = mr_flags
            .contains(MremapFlags::FIXED)
            .then(|| space.locked_bytes_overlapping(VirtAddr::from(new_address), new_size))
            .unwrap_or(0);
        if space
            .locked_bytes()
            .saturating_sub(replaced_locked)
            .saturating_add(locked_growth)
            > limit
        {
            return Err(SysError::EAGAIN);
        }
    }
    let backing_offset = src_area
        .offset
        .checked_add(old_addr.0 - src_area.range_va.start.0)
        .ok_or(SysError::EOVERFLOW)?;
    if backing_offset.checked_add(new_size).is_none() {
        return Err(SysError::EOVERFLOW);
    }

    // DONTUNMAP 仅适用于无文件、非共享的匿名映射。VmBacking::Shm
    // 包含匿名 MAP_SHARED 后备，不能仅凭 MAP_ANONYMOUS 派生位放行。
    let dontunmap_bad = mr_flags.contains(MremapFlags::DONTUNMAP)
        && (!matches!(&src_area.file, VmBacking::None)
            || src_area.map_flags.contains(MapFlags::SHARED));
    if dontunmap_bad {
        return Err(SysError::EINVAL);
    }
    // SysV nattch 绑定于 shmat 返回的逻辑附件；Linux 风格的任意子区间
    // mremap 会改变附件基址/碎片关系。本实现尚不承诺该扩展，明确拒绝，
    // 不能静默搬走后让 shmdt 永久失去计数归属。
    if matches!(&src_area.file, VmBacking::Shm(segment) if segment.get_id() != 0) {
        return Err(SysError::EINVAL);
    }

    let as_limit =
        crate::syscall::misc::task_rlimit(&tcb, crate::syscall::misc::Resource::AS).rlim_cur;
    if as_limit != crate::syscall::misc::RLIM_INFINITY {
        let mut mapped_after = space.mapped_bytes();
        if !mr_flags.contains(MremapFlags::DONTUNMAP) {
            mapped_after = mapped_after.saturating_sub(old_size);
        }
        if mr_flags.contains(MremapFlags::FIXED) {
            mapped_after = mapped_after
                .saturating_sub(space.mapped_bytes_overlapping(VirtAddr(new_address), new_size));
        }
        if mapped_after.saturating_add(new_size) > as_limit {
            return Err(SysError::ENOMEM);
        }
    }

    // 未指定 FIXED/DONTUNMAP 时先尝试原地。缩小必然成功；放大仅在
    // 紧邻空洞足够时成功，而且不再撤销/重装全部 resident 页。
    if !mr_flags.intersects(MremapFlags::FIXED | MremapFlags::DONTUNMAP) {
        let can_inplace = new_size <= old_size
            || space
                .check_free(old_addr + old_size, new_size - old_size)
                .is_ok();
        if can_inplace {
            space.resize_mmap_in_place(old_addr, old_size, new_size)?;
            if new_size > old_size && src_area.lock_mode == VmLockMode::Locked {
                if space
                    .populate_lock_range(old_addr + old_size, new_size - old_size)
                    .is_err()
                {
                    space
                        .resize_mmap_in_place(old_addr, new_size, old_size)
                        .expect("locked in-place mremap rollback failed");
                    return Err(SysError::ENOMEM);
                }
            }
            if new_size < old_size {
                drop(space);
                crate::syscall::userfaultfd::userfaultfd_unmap(
                    tcb.pid(),
                    old_addr.0 + new_size,
                    old_addr.0 + old_size,
                );
            }
            return Ok(old_addr.0 as isize);
        }
        if !mr_flags.contains(MremapFlags::MAYMOVE) {
            return Err(SysError::ENOMEM);
        }
    }

    let dst_addr = if let Some(fixed_va) = fixed_target {
        if space.range_has_seal(fixed_va, new_size) {
            return Err(SysError::EPERM);
        }
        fixed_va
    } else {
        space.find_mremap_target(new_size, matches!(&src_area.file, VmBacking::File(_)))?
    };

    space.move_mmap_area(
        old_addr,
        old_size,
        dst_addr,
        new_size,
        mr_flags.contains(MremapFlags::FIXED),
        mr_flags.contains(MremapFlags::DONTUNMAP),
    )?;

    drop(space);
    if !mr_flags.contains(MremapFlags::DONTUNMAP) {
        crate::syscall::userfaultfd::userfaultfd_unmap(
            tcb.pid(),
            old_addr.0,
            old_addr.0 + old_size,
        );
    }
    if mr_flags.contains(MremapFlags::FIXED) {
        crate::syscall::userfaultfd::userfaultfd_unmap(
            tcb.pid(),
            dst_addr.0,
            dst_addr.0 + new_size,
        );
    }

    Ok(dst_addr.0 as isize)
}

pub fn sys_process_vm_readv(
    pid: i32,
    lvec: usize,
    liovcnt: usize,
    rvec: usize,
    riovcnt: usize,
    flags: usize,
) -> SysResult {
    process_vm_transfer(pid, lvec, liovcnt, rvec, riovcnt, flags, false)
}

pub fn sys_process_vm_writev(
    pid: i32,
    lvec: usize,
    liovcnt: usize,
    rvec: usize,
    riovcnt: usize,
    flags: usize,
) -> SysResult {
    process_vm_transfer(pid, lvec, liovcnt, rvec, riovcnt, flags, true)
}

fn process_vm_transfer(
    pid: i32,
    lvec: usize,
    liovcnt: usize,
    rvec: usize,
    riovcnt: usize,
    flags: usize,
    write_to_remote: bool,
) -> SysResult {
    if liovcnt > crate::syscall::IOV_MAX || riovcnt > crate::syscall::IOV_MAX || flags != 0 {
        return Err(SysError::EINVAL);
    }
    if pid <= 0 {
        return Err(SysError::ESRCH);
    }

    let local_task = current_task().ok_or(SysError::ESRCH)?.clone();
    #[cfg(feature = "lifecycle_diag")]
    let _detail_scope = crate::diag::lifecycle::ProcessVmDetailScope::enter(local_task.tid());
    let remote_task = TASK_MANAGER
        .get_task(
            local_task
                .resolve_namespace_pid(pid as usize)
                .ok_or(SysError::ESRCH)?,
        )
        .ok_or(SysError::ESRCH)?;
    check_process_vm_permission(&local_task, &remote_task)?;

    // Both iovec arrays are arguments in the caller's address space.  Only
    // the addresses stored inside remote_iov refer to the target mm.
    let local_vm = local_task.get_vm_space();
    let remote_vm = remote_task.get_vm_space();
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm(
        local_task.tid(),
        remote_task.tid(),
        "resolved",
        Arc::ptr_eq(local_vm.as_arc(), remote_vm.as_arc()),
    );
    let local_iovs = import_iovecs(local_vm.as_arc(), &local_task, lvec, liovcnt)?;
    let remote_iovs = import_iovecs(local_vm.as_arc(), &local_task, rvec, riovcnt)?;
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm(
        local_task.tid(),
        remote_task.tid(),
        "iovecs-imported",
        Arc::ptr_eq(local_vm.as_arc(), remote_vm.as_arc()),
    );
    validate_iovecs(&local_iovs)?;
    validate_iovecs(&remote_iovs)?;

    // 所有双地址空间操作都按 Arc 地址取得锁，反向 A→B / B→A 不再形成 ABBA。
    // 同一 mm（同进程或共享 VM 的线程）只加一次锁。
    if Arc::ptr_eq(local_vm.as_arc(), remote_vm.as_arc()) {
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "same-lock-wait",
            true,
        );
        let mut space = local_vm.lock();
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "same-lock-held",
            true,
        );
        return if write_to_remote {
            transfer_same_space(&mut space, &local_task, &local_iovs, &remote_iovs)
        } else {
            transfer_same_space(&mut space, &remote_task, &remote_iovs, &local_iovs)
        };
    }

    let local_first =
        (Arc::as_ptr(local_vm.as_arc()) as usize) < Arc::as_ptr(remote_vm.as_arc()) as usize;
    if local_first {
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "local-lock-wait",
            false,
        );
        let mut local_space = local_vm.lock();
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "remote-lock-wait",
            false,
        );
        let mut remote_space = remote_vm.lock();
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "both-locks-held",
            false,
        );
        if iovecs_intersect_secretmem(&remote_space, &remote_iovs) {
            return Err(SysError::EPERM);
        }
        if write_to_remote {
            transfer_two_spaces(
                &mut local_space,
                &local_task,
                &local_iovs,
                &mut remote_space,
                &remote_task,
                &remote_iovs,
            )
        } else {
            transfer_two_spaces(
                &mut remote_space,
                &remote_task,
                &remote_iovs,
                &mut local_space,
                &local_task,
                &local_iovs,
            )
        }
    } else {
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "remote-lock-wait",
            false,
        );
        let mut remote_space = remote_vm.lock();
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "local-lock-wait",
            false,
        );
        let mut local_space = local_vm.lock();
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            local_task.tid(),
            remote_task.tid(),
            "both-locks-held",
            false,
        );
        if iovecs_intersect_secretmem(&remote_space, &remote_iovs) {
            return Err(SysError::EPERM);
        }
        if write_to_remote {
            transfer_two_spaces(
                &mut local_space,
                &local_task,
                &local_iovs,
                &mut remote_space,
                &remote_task,
                &remote_iovs,
            )
        } else {
            transfer_two_spaces(
                &mut remote_space,
                &remote_task,
                &remote_iovs,
                &mut local_space,
                &local_task,
                &local_iovs,
            )
        }
    }
}

fn iovecs_intersect_secretmem(space: &UserAddrSpace, iovecs: &[IoVec]) -> bool {
    iovecs
        .iter()
        .any(|iov| iov.len != 0 && space.range_has_secretmem(VirtAddr::from(iov.base), iov.len))
}

fn check_process_vm_permission(
    caller: &Arc<TaskBlock>,
    target: &Arc<TaskBlock>,
) -> Result<(), SysError> {
    if Arc::ptr_eq(caller, target)
        || caller.pid() == target.pid()
        || caller.euid() == 0
        || caller.has_capability(crate::task::cap::CapSet::SysPtrace)
    {
        return Ok(());
    }
    if !crate::syscall::misc::task_dumpable(target) {
        return Err(SysError::EPERM);
    }
    let uid = caller.ruid();
    let gid = caller.rgid();
    let uid_match = uid == target.ruid() && uid == target.euid() && uid == target.suid();
    let gid_match = gid == target.rgid() && gid == target.egid() && gid == target.sgid();
    (uid_match && gid_match)
        .then_some(())
        .ok_or(SysError::EPERM)
}

fn check_process_madvise_permission(
    caller: &Arc<TaskBlock>,
    target: &Arc<TaskBlock>,
) -> Result<(), SysError> {
    if Arc::ptr_eq(caller, target)
        || caller.pid() == target.pid()
        || caller.euid() == 0
        || caller.has_capability(crate::task::cap::CapSet::SysPtrace)
    {
        return Ok(());
    }
    if !crate::syscall::misc::task_dumpable(target) {
        return Err(SysError::EPERM);
    }
    let uid = caller.fsuid();
    let gid = caller.fsgid();
    let uid_match = uid == target.ruid() && uid == target.euid() && uid == target.suid();
    let gid_match = gid == target.rgid() && gid == target.egid() && gid == target.sgid();
    (uid_match && gid_match)
        .then_some(())
        .ok_or(SysError::EPERM)
}

fn import_iovecs(
    vm_space: &UserVmSpace,
    owner: &Arc<TaskBlock>,
    addr: usize,
    count: usize,
) -> Result<Vec<IoVec>, SysError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let bytes = core::mem::size_of::<IoVec>()
        .checked_mul(count)
        .ok_or(SysError::EINVAL)?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(count)
        .map_err(|_| SysError::ENOMEM)?;
    result.resize(count, IoVec { base: 0, len: 0 });
    let output =
        unsafe { core::slice::from_raw_parts_mut(result.as_mut_ptr().cast::<u8>(), bytes) };
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm(owner.tid(), owner.tid(), "iov-lock-wait", true);
    let mut space = vm_space.lock();
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm(owner.tid(), owner.tid(), "iov-lock-held", true);
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm_detail(
        "iov-copy-enter",
        addr,
        bytes,
        count,
        output.as_mut_ptr() as usize,
    );
    copy_space_to_kernel(&mut space, owner, VirtAddr(addr), output)?;
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm(owner.tid(), owner.tid(), "iov-copy-done", true);
    Ok(result)
}

fn validate_iovecs(iovecs: &[IoVec]) -> Result<usize, SysError> {
    let mut total = 0usize;
    for entry in iovecs {
        if entry.len == 0 {
            continue;
        }
        let end = entry.base.checked_add(entry.len).ok_or(SysError::EFAULT)?;
        if entry.base >= Constant::USER_ADDR_SPACE.end || end > Constant::USER_ADDR_SPACE.end {
            return Err(SysError::EFAULT);
        }
        total = total.checked_add(entry.len).ok_or(SysError::EINVAL)?;
        if total > isize::MAX as usize {
            return Err(SysError::EINVAL);
        }
    }
    Ok(total)
}

#[inline]
fn ensure_for_task(
    space: &mut UserAddrSpace,
    owner: &Arc<TaskBlock>,
    va: VirtAddr,
    len: usize,
    access: MemAccessKind,
) -> Result<(), SysError> {
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm_detail(
        "charge-before",
        va.0,
        len,
        access.bits() as usize,
        owner.tid(),
    );
    let _charge = vm::FaultChargeOverride::new(owner);
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm_detail(
        "charge-after",
        va.0,
        len,
        access.bits() as usize,
        owner.tid(),
    );
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm_detail(
        "ensure-before",
        va.0,
        len,
        access.bits() as usize,
        owner.tid(),
    );
    let result = space.ensure_access(va, len, access);
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm_detail(
        if result.is_ok() {
            "ensure-ok"
        } else {
            "ensure-err"
        },
        va.0,
        len,
        access.bits() as usize,
        owner.tid(),
    );
    result.map_err(|_| SysError::EFAULT)
}

fn copy_space_to_kernel(
    space: &mut UserAddrSpace,
    owner: &Arc<TaskBlock>,
    start: VirtAddr,
    output: &mut [u8],
) -> Result<(), SysError> {
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm_detail(
        "copy-kernel-enter",
        start.0,
        output.len(),
        output.as_mut_ptr() as usize,
        owner.tid(),
    );
    ensure_for_task(space, owner, start, output.len(), MemAccessKind::READ)?;
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::process_vm_detail(
        "copy-kernel-ready",
        start.0,
        output.len(),
        0,
        owner.tid(),
    );
    let mut done = 0usize;
    while done < output.len() {
        let va = VirtAddr(start.0 + done);
        let offset = va.page_offset();
        let step = (PAGE_SIZE - offset).min(output.len() - done);
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm_detail("copy-pte-before", va.0, done, step, owner.tid());
        let (pte, level) = space
            .get_page_table()
            .find_pte(va.floor())
            .ok_or(SysError::EFAULT)?;
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm_detail(
            "copy-pte-after",
            va.0,
            pte.bits,
            level,
            owner.tid(),
        );
        if !pte.is_valid() || !pte.is_user() || !pte.is_readable() {
            return Err(SysError::EFAULT);
        }
        let from = unsafe { pte.ppn().start_addr().get_ptr::<u8>().add(offset) } as *const u8;
        unsafe { core::ptr::copy_nonoverlapping(from, output.as_mut_ptr().add(done), step) };
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm_detail(
            "copy-bytes-done",
            va.0,
            from as usize,
            step,
            owner.tid(),
        );
        done += step;
    }
    Ok(())
}

fn transfer_same_space(
    space: &mut UserAddrSpace,
    owner: &Arc<TaskBlock>,
    sources: &[IoVec],
    destinations: &[IoVec],
) -> SysResult {
    transfer_iovecs(sources, destinations, |src, dst, len| {
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(owner.tid(), owner.tid(), "same-source-ensure", true);
        ensure_for_task(space, owner, src, len, MemAccessKind::READ)?;
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            owner.tid(),
            owner.tid(),
            "same-destination-ensure",
            true,
        );
        ensure_for_task(space, owner, dst, len, MemAccessKind::WRITE)?;
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(owner.tid(), owner.tid(), "same-copy", true);
        copy_mapped(space, src, space, dst, len)
    })
}

fn transfer_two_spaces(
    source_space: &mut UserAddrSpace,
    source_owner: &Arc<TaskBlock>,
    sources: &[IoVec],
    destination_space: &mut UserAddrSpace,
    destination_owner: &Arc<TaskBlock>,
    destinations: &[IoVec],
) -> SysResult {
    transfer_iovecs(sources, destinations, |src, dst, len| {
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            destination_owner.tid(),
            source_owner.tid(),
            "source-ensure",
            false,
        );
        ensure_for_task(source_space, source_owner, src, len, MemAccessKind::READ)?;
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            destination_owner.tid(),
            source_owner.tid(),
            "destination-ensure",
            false,
        );
        ensure_for_task(
            destination_space,
            destination_owner,
            dst,
            len,
            MemAccessKind::WRITE,
        )?;
        #[cfg(feature = "lifecycle_diag")]
        crate::diag::lifecycle::process_vm(
            destination_owner.tid(),
            source_owner.tid(),
            "copy",
            false,
        );
        copy_mapped(source_space, src, destination_space, dst, len)
    })
}

fn transfer_iovecs(
    sources: &[IoVec],
    destinations: &[IoVec],
    mut copy: impl FnMut(VirtAddr, VirtAddr, usize) -> Result<(), SysError>,
) -> SysResult {
    let mut done = 0usize;
    let (mut source_index, mut destination_index) = (0usize, 0usize);
    let (mut source_offset, mut destination_offset) = (0usize, 0usize);
    while source_index < sources.len() && destination_index < destinations.len() {
        let source_left = sources[source_index].len - source_offset;
        let destination_left = destinations[destination_index].len - destination_offset;
        let len = source_left.min(destination_left);
        if len == 0 {
            if source_left == 0 {
                source_index += 1;
                source_offset = 0;
            }
            if destination_left == 0 {
                destination_index += 1;
                destination_offset = 0;
            }
            continue;
        }
        let source = VirtAddr(sources[source_index].base + source_offset);
        let destination = VirtAddr(destinations[destination_index].base + destination_offset);
        if let Err(error) = copy(source, destination, len) {
            return if done == 0 {
                Err(error)
            } else {
                Ok(done as isize)
            };
        }
        done += len;
        source_offset += len;
        destination_offset += len;
    }
    Ok(done as isize)
}

fn copy_mapped(
    source_space: &UserAddrSpace,
    source_start: VirtAddr,
    destination_space: &UserAddrSpace,
    destination_start: VirtAddr,
    len: usize,
) -> Result<(), SysError> {
    let mut done = 0usize;
    while done < len {
        let source = VirtAddr(source_start.0 + done);
        let destination = VirtAddr(destination_start.0 + done);
        let source_offset = source.page_offset();
        let destination_offset = destination.page_offset();
        let step = (PAGE_SIZE - source_offset)
            .min(PAGE_SIZE - destination_offset)
            .min(len - done);
        let (source_pte, _) = source_space
            .get_page_table()
            .find_pte(source.floor())
            .ok_or(SysError::EFAULT)?;
        let (destination_pte, _) = destination_space
            .get_page_table()
            .find_pte(destination.floor())
            .ok_or(SysError::EFAULT)?;
        if !source_pte.is_valid()
            || !source_pte.is_user()
            || !source_pte.is_readable()
            || !destination_pte.is_valid()
            || !destination_pte.is_user()
            || !destination_pte.is_writable()
            || !destination_pte.is_dirty()
        {
            return Err(SysError::EFAULT);
        }
        let from = unsafe {
            source_pte
                .ppn()
                .start_addr()
                .get_ptr::<u8>()
                .add(source_offset)
        } as *const u8;
        let to = unsafe {
            destination_pte
                .ppn()
                .start_addr()
                .get_ptr::<u8>()
                .add(destination_offset)
        };
        // 两个虚拟地址可能别名到同一物理页；`copy` 保留 memmove 语义。
        unsafe { core::ptr::copy(from, to, step) };
        done += step;
    }
    Ok(())
}
