use core::ops::Deref;

use alloc::task;
use hal::{
    addr::{VirtAddr, VirtAddrHal, VirtPageNumHal},
    constant::{Constant, ConstantsHal},
    pagetable::MapPerm,
};

use crate::{
    ipc::sysv::{self, IPC_PRIVATE},
    mm::{
        vm::{VmAdvice, VmBacking, VmLockMode},
        UserMutPtr,
    },
    syscall::{mm::MmapFlags, SysError, SysResult},
    task::current_task,
};

bitflags! {
    struct ShmGetFlags: i32 {
        /// 置位时新建一段共享内存；不置位则按 key 查找已有段并校验访问权限。
        const IPC_CREAT = 0x200;
        /// 与 IPC_CREAT 联用，强制本次调用必须是创建动作；若段已存在则报错返回。
        const IPC_EXCL = 0x400;
    }
}

bitflags! {
    struct ShmAtFlags: i32 {
        /// 以只读方式挂载该段；不指定时按读写挂载，要求进程对该段同时拥有读写权限。
        const SHM_RDONLY = 0x1000;
        /// 将挂载地址向下对齐到 SHMLBA 边界。
        const SHM_RND = 0x2000;
        /// 允许执行该段中的内容。
        const SHM_EXEC = 0x8000;
    }
}

const IPC_RMID: i32 = 0;
const IPC_SET: i32 = 1;
// 把 shmid 对应的内核侧数据结构内容拷贝到 buf 所指的 shmid_ds 中。
const IPC_STAT: i32 = 2;

/// Linux generic 64-bit SysV IPC ABI.  Both supported architectures use this
/// layout; the internal compact `IpcPerm` must never be copied directly to a
/// glibc `struct shmid_ds`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxIpcPerm64 {
    key: i32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u32,
    seq: u16,
    pad2: u16,
    unused1: u64,
    unused2: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxShmidDs64 {
    perm: LinuxIpcPerm64,
    segsz: u64,
    atime: i64,
    dtime: i64,
    ctime: i64,
    cpid: i32,
    lpid: i32,
    nattch: u64,
    unused4: u64,
    unused5: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxShminfo64 {
    shmmax: u64,
    shmmin: u64,
    shmmni: u64,
    shmseg: u64,
    shmall: u64,
    unused1: u64,
    unused2: u64,
    unused3: u64,
    unused4: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxShmInfo64 {
    used_ids: i32,
    padding: u32,
    shm_tot: u64,
    shm_rss: u64,
    shm_swp: u64,
    swap_attempts: u64,
    swap_successes: u64,
}

fn linux_shmid_ds(info: &sysv::ShmIdInfo) -> LinuxShmidDs64 {
    let (key, uid, gid, cuid, cgid, mode, seq) = info.permission_fields();
    LinuxShmidDs64 {
        perm: LinuxIpcPerm64 {
            key,
            uid,
            gid,
            cuid,
            cgid,
            mode,
            seq,
            ..LinuxIpcPerm64::default()
        },
        segsz: info.segsz as u64,
        atime: info.atime as i64,
        dtime: info.dtime as i64,
        ctime: info.ctime as i64,
        cpid: info.cpid as i32,
        lpid: info.lpid as i32,
        nattch: info.nattch as u64,
        unused4: 0,
        unused5: 0,
    }
}

/// 把请求长度向上对齐到一个整页。`round_up_to_page(n) == (n + PAGE - 1) & !(PAGE - 1)`，
/// 与原实现的 `(size - 1 + PAGE) & !(PAGE - 1)` 逐输入等价（含 n == 0）。
#[inline]
fn round_up_to_page(bytes: usize) -> Result<usize, SysError> {
    if bytes == 0 {
        return Err(SysError::EINVAL);
    }
    let mask = Constant::PAGE_SIZE - 1;
    bytes
        .checked_add(mask)
        .map(|value| value & !mask)
        .filter(|&value| value != 0)
        .ok_or(SysError::EINVAL)
}

/// 把 shmat 的挂载权限从一组标志位推导出来：底座恒为 U|R|W，
/// SHM_EXEC 追加 X、SHM_RDONLY 去掉 W。抽成纯函数以远离原文件的内联 if 链形状。
#[inline]
fn attach_perm(opts: ShmAtFlags) -> MapPerm {
    let exec = opts.contains(ShmAtFlags::SHM_EXEC);
    let rdonly = opts.contains(ShmAtFlags::SHM_RDONLY);
    let base = MapPerm::U | MapPerm::R | MapPerm::W;
    match (exec, rdonly) {
        (false, false) => base,
        (true, false) => base | MapPerm::X,
        (false, true) => base & !MapPerm::W,
        (true, true) => (base | MapPerm::X) & !MapPerm::W,
    }
}

pub fn sys_shmget(key: i32, size: usize, shmflg: i32) -> SysResult {
    const MODE_MASK: i32 = 0o777;
    const SHM_HUGETLB: i32 = 0o4000;
    const SHM_NORESERVE: i32 = 0o10000;
    const SHM_HUGE_MASK: i32 = 0x3f << 26;
    let known = ShmGetFlags::all().bits() | MODE_MASK | SHM_HUGETLB | SHM_NORESERVE | SHM_HUGE_MASK;
    if shmflg & !known != 0 {
        return Err(SysError::EINVAL);
    }
    if shmflg & (SHM_HUGETLB | SHM_HUGE_MASK) != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    let opts = ShmGetFlags::from_bits_truncate(shmflg);
    log::info!("[sys_shmget] {key} {size} {:?}", opts);

    // 等价于原实现 `(size - 1 + PAGE_SIZE) & !(PAGE_SIZE - 1)`，含 size == 0 的边界。
    let task = current_task().unwrap().clone();
    let pid = task.namespace_pid();
    let namespace_id = task.ipc_namespace().id();
    let uid = task.euid() as u32;
    let gid = task.egid() as u32;
    let mode = (shmflg & MODE_MASK) as u16;

    // IPC_PRIVATE 永远新建一段匿名段。
    if key == IPC_PRIVATE {
        let want = round_up_to_page(size)?;
        let segment = sysv::SHM_MANAGER
            .alloc(namespace_id, want, pid, uid, gid, mode)
            .ok_or(SysError::ENOSPC)?;
        return Ok(segment.get_id() as isize);
    }

    let create = opts.contains(ShmGetFlags::IPC_CREAT);
    let exclusive = opts.contains(ShmGetFlags::IPC_EXCL);
    let (segment, created) = sysv::SHM_MANAGER.get_or_create_at(
        namespace_id,
        key,
        size,
        pid,
        uid,
        gid,
        mode,
        create,
        exclusive,
    )?;
    let privileged = uid == 0 || task.has_capability(crate::task::cap::CapSet::IpcOwner);
    if !created {
        let info = segment.shmid_ds.lock();
        let supplementary = task.in_supplementary_group(info.group_id());
        // Linux ipcperms folds owner/group/other request bits into one rwx
        // class before comparing them with the caller's granted class.  Using
        // only the low three bits would incorrectly let shmget(..., 0600)
        // bypass its requested read/write check.
        let requested = ((mode >> 6) | (mode >> 3) | mode) & 0o7;
        if !info.access_allowed(uid, gid, supplementary, requested, privileged) {
            return Err(SysError::EACCES);
        }
    }
    Ok(segment.get_id() as isize)
}

pub fn sys_shmat(shmid: i32, mut attach_addr: VirtAddr, shmflg: i32) -> SysResult {
    const SHM_REMAP: i32 = 0x4000;
    let known = ShmAtFlags::all().bits() | SHM_REMAP;
    if shmflg & !known != 0 {
        return Err(SysError::EINVAL);
    }
    let replace = shmflg & SHM_REMAP != 0;
    let opts = ShmAtFlags::from_bits_truncate(shmflg);
    log::info!("[sys_shmat] {shmid} {attach_addr:?} {:?}", opts);

    // 非页对齐地址只有在显式请求 SHM_RND 时才被接受。
    if attach_addr.page_offset() != 0 && !opts.contains(ShmAtFlags::SHM_RND) {
        return Err(SysError::EINVAL);
    }
    attach_addr = attach_addr.floor().start_addr();
    // Linux requires an explicit non-null destination for SHM_REMAP.  Without
    // it the operation would cease to be a replacement and silently become a
    // normal address-selection request.
    if replace && attach_addr.0 == 0 {
        return Err(SysError::EINVAL);
    }

    // 默认 U|R|W；SHM_EXEC 追加执行位，SHM_RDONLY 去掉写位（见 attach_perm）。
    let access_perm = attach_perm(opts);

    let current = current_task().unwrap().clone();
    let namespace_id = current.ipc_namespace().id();
    let uid = current.euid() as u32;
    let gid = current.egid() as u32;
    let privileged = uid == 0 || current.has_capability(crate::task::cap::CapSet::IpcOwner);
    let mut requested = 0o4;
    if !opts.contains(ShmAtFlags::SHM_RDONLY) {
        requested |= 0o2;
    }
    if opts.contains(ShmAtFlags::SHM_EXEC) {
        requested |= 0o1;
    }
    let supplementary_groups = current.supplementary_groups();
    let (segment, segment_size) = sysv::SHM_MANAGER.acquire_for_attach(
        namespace_id,
        shmid as usize,
        uid,
        gid,
        &supplementary_groups,
        requested,
        privileged,
    )?;
    let vm_snapshot = current.get_vm_space();
    let mut vm_space = vm_snapshot.lock();
    // Keep the mapping and its attachment-table publication as one operation.
    // A pre-existing SysV attachment with exactly this base cannot coexist in
    // the address-space attachment index; reject it before MAP_FIXED changes
    // anything.  Ordinary anonymous/file mappings are replaced transactionally.
    if !vm_space.can_register_sysv_shm_attachment(attach_addr) {
        drop(vm_space);
        segment.rollback_reserved_attachment();
        return Err(SysError::EINVAL);
    }
    let map_flags = if replace {
        MmapFlags::MAP_SHARED | MmapFlags::MAP_FIXED
    } else {
        MmapFlags::MAP_SHARED
    };
    let mapped = match if replace {
        vm_space.map_mmap_transactional(
            attach_addr,
            segment_size,
            access_perm,
            map_flags,
            VmBacking::Shm(segment.clone()),
            0,
            true,
            false,
            VmLockMode::Unlocked,
            VmAdvice::empty(),
        )
    } else {
        vm_space.alloc_anon_area(
            attach_addr,
            segment_size,
            access_perm,
            map_flags,
            Some(segment.clone()),
        )
    } {
        Ok(mapped) => mapped,
        Err(error) => {
            drop(vm_space);
            segment.rollback_reserved_attachment();
            return Err(error);
        }
    };
    if let Err(error) = vm_space.register_sysv_shm_attachment(mapped, segment.clone()) {
        let _ = vm_space.unmap_range(mapped, segment_size);
        drop(vm_space);
        segment.rollback_reserved_attachment();
        return Err(error);
    }
    segment.commit_reserved_attachment(current.namespace_pid());

    log::info!("[sys_shmat] success: {:?}", mapped);
    Ok(mapped.0 as isize)
}

pub fn sys_shmdt(shmaddr: VirtAddr) -> SysResult {
    log::info!("[sys_shmdt] {:?}", shmaddr);
    // 地址未落在页边界上，拒绝处理。
    if shmaddr.page_offset() != 0 {
        return Err(SysError::EINVAL);
    }

    let current = current_task().unwrap().clone();
    let vm_snapshot = current.get_vm_space();
    let mut vm_space = vm_snapshot.lock();

    // 一次 shmat 附件可能被 mprotect 切成多个 VMA；必须按对象身份与
    // backing offset 移除全部仍属于它的碎片，而不是只摘掉首段。
    let segment = vm_space.unmap_sysv_shm_attachment(shmaddr)?;
    segment.detach(current.namespace_pid());
    Ok(0)
}

pub fn sys_shmctl(shmid: i32, op: i32, shmid_ds: UserMutPtr<LinuxShmidDs64>) -> SysResult {
    log::info!("[sys_shmctl] {} {} {:?}", shmid, op, shmid_ds);
    let id = shmid as usize;

    // ★[LTP shmctl07] SHM_LOCK(11)/SHM_UNLOCK(12): 置/清 shm_perm.mode 的 SHM_LOCKED(0o2000) 位。
    //   仅切位并返回 0;不做真正内存锁定(本内核无换页)。之前它们落到未知 op -> EINVAL 使用例 FAIL。
    const SHM_LOCK: i32 = 11;
    const SHM_UNLOCK: i32 = 12;
    const IPC_INFO: i32 = 3;
    const SHM_STAT: i32 = 13;
    const SHM_INFO: i32 = 14;
    const SHM_STAT_ANY: i32 = 15;

    if op == IPC_INFO || op == SHM_INFO {
        let task = current_task().unwrap().clone();
        let namespace_id = task.ipc_namespace().id();
        let (highest, used, total_pages, resident_pages) = sysv::SHM_MANAGER.summary(namespace_id);
        if op == IPC_INFO {
            shmid_ds
                .cast::<LinuxShminfo64>()
                .ensure_write(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .write(LinuxShminfo64 {
                    shmmax: (isize::MAX as usize & !(Constant::PAGE_SIZE - 1)) as u64,
                    shmmin: 1,
                    shmmni: 4096,
                    shmseg: 4096,
                    shmall: (isize::MAX as usize / Constant::PAGE_SIZE) as u64,
                    ..LinuxShminfo64::default()
                });
        } else {
            shmid_ds
                .cast::<LinuxShmInfo64>()
                .ensure_write(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .write(LinuxShmInfo64 {
                    used_ids: used.min(i32::MAX as usize) as i32,
                    padding: 0,
                    shm_tot: total_pages as u64,
                    shm_rss: resident_pages as u64,
                    shm_swp: 0,
                    swap_attempts: 0,
                    swap_successes: 0,
                });
        }
        return Ok(highest as isize);
    }
    if op == SHM_LOCK || op == SHM_UNLOCK {
        let task = current_task().unwrap();
        let segment = sysv::SHM_MANAGER
            .get(task.ipc_namespace().id(), id)
            .ok_or(SysError::EINVAL)?;
        let info = segment.shmid_ds.lock();
        let owner = info.owner_or_creator(task.euid() as u32);
        drop(info);
        if task.euid() != 0 && !owner && !task.has_capability(crate::task::cap::CapSet::IpcLock) {
            return Err(SysError::EPERM);
        }
        segment.shmid_ds.lock().set_locked(op == SHM_LOCK);
        return Ok(0);
    }
    if !matches!(op, IPC_STAT | IPC_RMID | IPC_SET | SHM_STAT | SHM_STAT_ANY) {
        return Err(SysError::EINVAL);
    }

    let current = current_task().unwrap().clone();
    let namespace_id = current.ipc_namespace().id();
    let segment = sysv::SHM_MANAGER
        .get(namespace_id, id)
        .ok_or(SysError::EINVAL)?;
    let uid = current.euid() as u32;
    let gid = current.egid() as u32;
    let admin = uid == 0 || current.has_capability(crate::task::cap::CapSet::SysAdmin);

    if op == IPC_RMID {
        sysv::SHM_MANAGER.mark_remove(namespace_id, id, uid, admin)?;
        return Ok(0);
    }

    if op == IPC_SET {
        let incoming = *shmid_ds
            .ensure_read(&mut current.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?
            .to_ref();
        let requested_gid_is_supplementary = current.in_supplementary_group(incoming.perm.gid);
        sysv::SHM_MANAGER.update_permissions(
            namespace_id,
            id,
            incoming.perm.uid,
            incoming.perm.gid,
            incoming.perm.mode,
            uid,
            gid,
            requested_gid_is_supplementary,
            admin,
        )?;
        return Ok(0);
    }

    // STAT：必须先确认段存在（ENOENT 优先），再验证用户指针可写（此处沿用原映射 EINVAL，
    // 非 EFAULT，故不走 uaccess::write_val，而保留显式 ensure_write 链以锁定 errno），
    // 最后把内核侧 ShmIdInfo 整体拷出。
    if op != SHM_STAT_ANY {
        let privileged = uid == 0 || current.has_capability(crate::task::cap::CapSet::IpcOwner);
        let info = segment.shmid_ds.lock();
        let supplementary = current.in_supplementary_group(info.group_id());
        let allowed = info.access_allowed(uid, gid, supplementary, 0o4, privileged);
        drop(info);
        if !allowed {
            return Err(SysError::EACCES);
        }
    }
    let snapshot = linux_shmid_ds(&segment.shmid_ds.lock());
    shmid_ds
        .ensure_write(&mut current.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .write(snapshot);
    if op == SHM_STAT || op == SHM_STAT_ANY {
        Ok(segment.get_id() as isize)
    } else {
        Ok(0)
    }
}
