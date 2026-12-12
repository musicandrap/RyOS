use crate::{
    fs::{
        page::{cache::FilePageCache, page::Page},
        vfs::{File, FileShared, Inode},
    },
    mm::allocator::FrameAllocator,
    sync::mutex::SpinNoIrqLock,
    syscall::SysError,
    timer::get_current_time_sec,
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};
use async_trait::async_trait;
use core::sync::atomic::{AtomicBool, Ordering};
use hal::{
    addr::RangePPNHal,
    constant::{Constant, ConstantsHal},
    println,
};

use super::{IpcPerm, IPC_PRIVATE};

/// 共享内存管理器的全局单例。
pub static SHM_MANAGER: ShmRegistry = ShmRegistry::new();
const SHMMNI: usize = 4096;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ShmIdInfo {
    // 段的归属与访问权限
    pub perm: IpcPerm,
    // 段大小（字节），本系统要求按页对齐
    pub segsz: usize,
    // 最近一次挂载的时间
    pub atime: usize,
    // 最近一次卸载的时间
    pub dtime: usize,
    // 创建时间，或经 shmctl() 最后一次修改的时间
    pub ctime: usize,
    // 创建者进程的 PID
    pub cpid: usize,
    // 最近调用 shmat/shmdt 的进程 PID
    pub lpid: usize,
    // 当前挂载计数
    pub nattch: usize,
}

impl ShmIdInfo {
    pub fn new(sz: usize, cpid: usize, key: i32, uid: u32, gid: u32, mode: u16) -> Self {
        // 新段：挂载/卸载时间留 0，仅创建时间取当前秒，挂载计数从零开始。
        let now = get_current_time_sec();
        Self {
            perm: IpcPerm {
                key,
                uid,
                gid,
                cuid: uid,
                cgid: gid,
                mode: mode & 0o777,
                seq: 0,
            },
            segsz: sz,
            atime: 0,
            dtime: 0,
            ctime: now,
            cpid,
            lpid: 0,
            nattch: 0,
        }
    }

    pub fn access_allowed(
        &self,
        uid: u32,
        gid: u32,
        supplementary_member: bool,
        requested: u16,
        privileged: bool,
    ) -> bool {
        if privileged {
            return true;
        }
        let shift = if uid == self.perm.uid {
            6
        } else if gid == self.perm.gid || supplementary_member {
            3
        } else {
            0
        };
        ((self.perm.mode >> shift) & requested) == requested
    }

    pub fn group_id(&self) -> u32 {
        self.perm.gid
    }

    pub fn owner_or_creator(&self, uid: u32) -> bool {
        uid == self.perm.uid || uid == self.perm.cuid
    }

    pub fn update_permissions(
        &mut self,
        requested_uid: u32,
        requested_gid: u32,
        requested_mode: u32,
        caller_uid: u32,
        caller_gid: u32,
        requested_gid_is_supplementary: bool,
        privileged: bool,
    ) -> Result<(), SysError> {
        if !privileged
            && (requested_uid != caller_uid
                || (requested_gid != self.perm.gid
                    && requested_gid != caller_gid
                    && !requested_gid_is_supplementary))
        {
            return Err(SysError::EPERM);
        }
        self.perm.uid = requested_uid;
        self.perm.gid = requested_gid;
        self.perm.mode = (self.perm.mode & !0o777) | (requested_mode as u16 & 0o777);
        self.ctime = get_current_time_sec();
        Ok(())
    }

    pub fn permission_fields(&self) -> (i32, u32, u32, u32, u32, u32, u16) {
        (
            self.perm.key,
            self.perm.uid,
            self.perm.gid,
            self.perm.cuid,
            self.perm.cgid,
            self.perm.mode as u32,
            self.perm.seq,
        )
    }

    // ★[LTP shmctl07] SHM_LOCKED 位(shm_perm.mode 内),用于 SHM_LOCK/SHM_UNLOCK 切换。
    pub const SHM_LOCKED: u16 = 0o2000;
    pub const SHM_DEST: u16 = 0o1000;

    /// 置/清 shm_perm.mode 的 SHM_LOCKED 位;shm 无真正内存锁定,仅维护该状态位供 IPC_STAT 读回。
    pub fn set_locked(&mut self, locked: bool) {
        if locked {
            self.perm.mode |= Self::SHM_LOCKED;
        } else {
            self.perm.mode &= !Self::SHM_LOCKED;
        }
    }

    fn mark_destroyed(&mut self) {
        self.perm.key = IPC_PRIVATE;
        self.perm.mode |= Self::SHM_DEST;
        self.ctime = get_current_time_sec();
    }

    fn reserve_attachment(&mut self) -> Result<(), SysError> {
        self.nattch = self.nattch.checked_add(1).ok_or(SysError::EOVERFLOW)?;
        Ok(())
    }

    fn commit_reserved_attachment(&mut self, lpid: usize) {
        // Only a successfully published mapping updates shmat metadata.
        self.lpid = lpid;
        self.atime = get_current_time_sec();
    }

    fn rollback_reserved_attachment(&mut self) -> bool {
        assert!(
            self.nattch != 0,
            "SysV shm attachment reservation underflow"
        );
        self.nattch -= 1;
        self.nattch == 0
    }

    /// fork 继承同一附件只增加引用计数；它不是一次显式 shmat，不能
    /// 篡改最近 shmat 的 pid/时间。
    pub fn inherit_attachment(&mut self) {
        self.nattch = self
            .nattch
            .checked_add(1)
            .expect("SysV shm nattch overflow");
    }

    /// 返回值表示管理器是否应当回收 self 所属的这段共享内存。
    pub fn detach(&mut self, lpid: usize) -> bool {
        // 一次卸载：记录调用方 PID、刷新卸载时间戳、计数自减。
        self.lpid = lpid;
        self.dtime = get_current_time_sec();
        // 内核内部的匿名 MAP_SHARED 后备并不是一次 SysV shmat，且失败
        // 回滚/重复 shmdt 也绝不能把 usize 计数下溢成一个永久存活的大数。
        // 调用方仍应保证 attach/detach 成对；这里把破坏性错误收敛为 0。
        self.nattch = self.nattch.saturating_sub(1);
        // 计数归零意味着再无进程引用，交由上层销毁。
        self.nattch == 0
    }
}

/// 一段共享内存对象。
pub struct ShmSegment {
    id: usize,
    namespace_id: u64,
    key: i32,
    removed: AtomicBool,
    pub shmid_ds: SpinNoIrqLock<ShmIdInfo>,
    cache: FilePageCache,
}

unsafe impl Send for ShmSegment {}
unsafe impl Sync for ShmSegment {}

impl ShmSegment {
    /// 构造一个新的共享内存对象。
    fn new(
        id: usize,
        namespace_id: u64,
        size: usize,
        pid: usize,
        key: i32,
        uid: u32,
        gid: u32,
        mode: u16,
    ) -> Self {
        Self {
            id,
            namespace_id,
            key,
            removed: AtomicBool::new(false),
            shmid_ds: SpinNoIrqLock::new(ShmIdInfo::new(size, pid, key, uid, gid, mode)),
            cache: FilePageCache::new(),
        }
    }

    /// 创建不登记进 SysV id 空间的共享匿名 mmap 后备。
    ///
    /// MAP_SHARED|MAP_ANONYMOUS 只需要一个可被 fork 共享的页缓存对象；旧
    /// 实现却从 SHM_MANAGER 分配永久 id，既污染 shmget 命名空间又让每次
    /// 匿名映射都由全局 registry 强引用，munmap/进程退出后也无法回收。
    pub fn new_ephemeral(size: usize, pid: usize) -> Arc<Self> {
        Arc::new(Self::new(0, 0, size, pid, IPC_PRIVATE, 0, 0, 0o600))
    }

    /// 取得本对象的 id。
    pub fn get_id(&self) -> usize {
        self.id
    }

    pub fn is_removed(&self) -> bool {
        self.removed.load(Ordering::Acquire)
    }

    fn mark_removed(&self) -> bool {
        !self.removed.swap(true, Ordering::AcqRel)
    }

    pub fn detach(&self, lpid: usize) {
        let should_reap = {
            let mut info = self.shmid_ds.lock();
            info.detach(lpid) && self.is_removed()
        };
        if should_reap && self.id != 0 {
            SHM_MANAGER.reap_removed(self.id);
        }
    }

    pub fn commit_reserved_attachment(&self, lpid: usize) {
        self.shmid_ds.lock().commit_reserved_attachment(lpid);
    }

    pub fn rollback_reserved_attachment(&self) {
        let should_reap = {
            let mut info = self.shmid_ds.lock();
            info.rollback_reserved_attachment() && self.is_removed()
        };
        if should_reap && self.id != 0 {
            SHM_MANAGER.reap_removed(self.id);
        }
    }

    /// 读取偏移处的页；缺页时分配并清零后填入缓存。
    pub fn read_page_at(self: Arc<Self>, offset: usize) -> Option<Arc<Page>> {
        // 偏移必须页对齐且落在段范围内，否则视为非法访问。
        let aligned = offset % Constant::PAGE_SIZE == 0;
        if !aligned || offset >= self.shmid_ds.lock().segsz {
            return None;
        }
        // ★ single-flight：shm 缺页即零页(Page::new 已清零)，fill no-op，消除并发覆盖丢写。
        // ★[优雅 OOM] 帧枯竭直接返回 None(缺页而非 panic)，映射层据此报错收尾。
        self.cache.get_or_fill(offset, |_| {})
    }

    pub fn page_resident(&self, offset: usize) -> bool {
        offset % Constant::PAGE_SIZE == 0
            && self
                .cache
                .get_page(offset)
                .is_some_and(|page| page.is_ready())
    }

    /// Install one page supplied by userfaultfd.  The page-cache single-flight
    /// status is part of the ABI decision: only the winner may claim COPY or
    /// ZEROPAGE success; a concurrent producer receives EEXIST instead of
    /// overwriting bytes that have already become visible through another
    /// shared mapping.
    pub(crate) fn userfault_populate_page(
        &self,
        offset: usize,
        contents: Option<&[u8]>,
    ) -> Result<(Arc<Page>, bool), SysError> {
        if offset % Constant::PAGE_SIZE != 0
            || offset >= self.shmid_ds.lock().segsz
            || contents.is_some_and(|bytes| bytes.len() != Constant::PAGE_SIZE)
        {
            return Err(SysError::EINVAL);
        }
        let (page, inserted) = self
            .cache
            .get_or_fill_with_status(offset, |destination| {
                if let Some(contents) = contents {
                    destination.copy_from_slice(contents);
                } else {
                    destination.fill(0);
                }
            })
            .ok_or(SysError::ENOMEM)?;
        Ok((page, inserted))
    }

    pub(crate) fn rollback_userfault_page(&self, offset: usize, page: &Arc<Page>) -> bool {
        self.cache.rollback_fresh_page(offset, page)
    }
}

/// 共享内存管理器。
pub struct ShmRegistry {
    state: SpinNoIrqLock<ShmRegistryState>,
}

struct ShmRegistryState {
    files: BTreeMap<usize, Arc<ShmSegment>>,
    key_to_id: BTreeMap<(u64, i32), usize>,
    id_alloc: ShmIdGen,
}

impl ShmRegistry {
    /// 构造空的共享内存管理器。
    const fn new() -> Self {
        Self {
            state: SpinNoIrqLock::new(ShmRegistryState {
                files: BTreeMap::new(),
                key_to_id: BTreeMap::new(),
                id_alloc: ShmIdGen::new(),
            }),
        }
    }
    /// 按 id 查找已存在的共享内存段。
    pub fn get(&self, namespace_id: u64, id: usize) -> Option<Arc<ShmSegment>> {
        // id 0 不对应任何段，直接判空。
        match id {
            0 => None,
            _ => self
                .state
                .lock()
                .files
                .get(&id)
                .filter(|segment| segment.namespace_id == namespace_id)
                .cloned(),
        }
    }
    /// Pin one attachment while the id is still present in the registry.
    ///
    /// Linux permits attaching a segment after `IPC_RMID` while an older
    /// attachment keeps it alive.  Holding the registry lock through the
    /// nattch increment makes that rule race-free with last-detach reaping:
    /// either this increment wins, or the id has already disappeared.
    pub fn acquire_for_attach(
        &self,
        namespace_id: u64,
        id: usize,
        uid: u32,
        gid: u32,
        supplementary_groups: &[u32],
        requested: u16,
        privileged: bool,
    ) -> Result<(Arc<ShmSegment>, usize), SysError> {
        if id == 0 {
            return Err(SysError::EINVAL);
        }
        let state = self.state.lock();
        let segment = state
            .files
            .get(&id)
            .filter(|segment| segment.namespace_id == namespace_id)
            .cloned()
            .ok_or(SysError::EINVAL)?;
        let size = {
            let mut info = segment.shmid_ds.lock();
            if !info.access_allowed(
                uid,
                gid,
                supplementary_groups.contains(&info.group_id()),
                requested,
                privileged,
            ) {
                return Err(SysError::EACCES);
            }
            info.reserve_attachment()?;
            info.segsz
        };
        Ok((segment, size))
    }
    pub fn alloc(
        &self,
        namespace_id: u64,
        size: usize,
        pid: usize,
        uid: u32,
        gid: u32,
        mode: u16,
    ) -> Option<Arc<ShmSegment>> {
        let mut state = self.state.lock();
        if state.files.len() >= SHMMNI {
            return None;
        }
        let id = state.id_alloc.alloc()?;
        let segment = Arc::new(ShmSegment::new(
            id,
            namespace_id,
            size,
            pid,
            IPC_PRIVATE,
            uid,
            gid,
            mode,
        ));
        state.files.insert(id, Arc::clone(&segment));
        Some(segment)
    }
    /// Atomic keyed shmget transaction.  Lookup, IPC_EXCL decision, size
    /// validation, id reservation and publication share the canonical
    /// id_alloc -> files critical section, so two CPUs cannot both win
    /// IPC_CREAT|IPC_EXCL or observe an RMID/id-reuse gap.
    pub fn get_or_create_at(
        &self,
        namespace_id: u64,
        key: i32,
        requested_size: usize,
        pid: usize,
        uid: u32,
        gid: u32,
        mode: u16,
        create: bool,
        exclusive: bool,
    ) -> Result<(Arc<ShmSegment>, bool), SysError> {
        if key == IPC_PRIVATE {
            return Err(SysError::EINVAL);
        }
        let mut state = self.state.lock();
        if let Some(existing) = state
            .key_to_id
            .get(&(namespace_id, key))
            .and_then(|id| state.files.get(id))
            .cloned()
        {
            if create && exclusive {
                return Err(SysError::EEXIST);
            }
            if existing.shmid_ds.lock().segsz < requested_size {
                return Err(SysError::EINVAL);
            }
            return Ok((existing, false));
        }
        if !create {
            return Err(SysError::ENOENT);
        }
        if state.files.len() >= SHMMNI {
            return Err(SysError::ENOSPC);
        }
        let mask = Constant::PAGE_SIZE - 1;
        let size = requested_size
            .checked_add(mask)
            .map(|value| value & !mask)
            .filter(|&value| value != 0)
            .ok_or(SysError::EINVAL)?;
        let id = state.id_alloc.alloc().ok_or(SysError::ENOSPC)?;
        let segment = Arc::new(ShmSegment::new(
            id,
            namespace_id,
            size,
            pid,
            key,
            uid,
            gid,
            mode,
        ));
        state.key_to_id.insert((namespace_id, key), id);
        state.files.insert(id, segment.clone());
        Ok((segment, true))
    }

    /// IPC_RMID 立即撤销 key 可见性，但已挂载的段保留到最后一次 detach。
    pub fn mark_remove(
        &self,
        namespace_id: u64,
        id: usize,
        caller_uid: u32,
        admin: bool,
    ) -> Result<(), SysError> {
        let mut state = self.state.lock();
        let segment = state
            .files
            .get(&id)
            .filter(|segment| segment.namespace_id == namespace_id)
            .cloned()
            .ok_or(SysError::EINVAL)?;
        if !admin && !segment.shmid_ds.lock().owner_or_creator(caller_uid) {
            return Err(SysError::EPERM);
        }
        if !segment.mark_removed() {
            return Err(SysError::EIDRM);
        }
        segment.shmid_ds.lock().mark_destroyed();
        if segment.key != IPC_PRIVATE {
            state.key_to_id.remove(&(namespace_id, segment.key));
        }
        if segment.shmid_ds.lock().nattch == 0 {
            state.files.remove(&id);
            let _ = state.id_alloc.dealloc(id);
        }
        Ok(())
    }

    /// Apply IPC_SET only while the id still names this live registry entry.
    /// User memory is copied before entering this transaction; RMID and final
    /// detach therefore cannot turn a successful update into a write to an
    /// already-unpublished orphan segment.
    pub fn update_permissions(
        &self,
        namespace_id: u64,
        id: usize,
        requested_uid: u32,
        requested_gid: u32,
        requested_mode: u32,
        caller_uid: u32,
        caller_gid: u32,
        requested_gid_is_supplementary: bool,
        admin: bool,
    ) -> Result<(), SysError> {
        let state = self.state.lock();
        let segment = state
            .files
            .get(&id)
            .filter(|segment| segment.namespace_id == namespace_id)
            .cloned()
            .ok_or(SysError::EINVAL)?;
        if segment.is_removed() {
            return Err(SysError::EIDRM);
        }
        let mut info = segment.shmid_ds.lock();
        if !admin && !info.owner_or_creator(caller_uid) {
            return Err(SysError::EPERM);
        }
        info.update_permissions(
            requested_uid,
            requested_gid,
            requested_mode,
            caller_uid,
            caller_gid,
            requested_gid_is_supplementary,
            admin,
        )
    }

    pub fn reap_removed(&self, id: usize) {
        let mut state = self.state.lock();
        let reap = state
            .files
            .get(&id)
            .is_some_and(|segment| segment.is_removed() && segment.shmid_ds.lock().nattch == 0);
        if reap {
            state.files.remove(&id);
            let _ = state.id_alloc.dealloc(id);
        }
    }

    /// `(highest_id, used_ids, total_pages, resident_pages)` for the Linux
    /// `IPC_INFO`/`SHM_INFO` control operations.
    pub fn summary(&self, namespace_id: u64) -> (usize, usize, usize, usize) {
        let state = self.state.lock();
        let highest = state
            .files
            .iter()
            .filter(|(_, segment)| segment.namespace_id == namespace_id)
            .map(|(id, _)| *id)
            .next_back()
            .unwrap_or(0);
        let mut total_pages = 0usize;
        let mut resident_pages = 0usize;
        let mut used = 0usize;
        for segment in state
            .files
            .values()
            .filter(|segment| segment.namespace_id == namespace_id)
        {
            used += 1;
            total_pages = total_pages
                .saturating_add(segment.shmid_ds.lock().segsz.div_ceil(Constant::PAGE_SIZE));
            resident_pages = resident_pages.saturating_add(segment.cache.resident_pages());
        }
        (highest, used, total_pages, resident_pages)
    }

    /// Tear down a dying IPC namespace's key/id view. Attached segments are
    /// marked destroyed and remain pinned until their final shmdt.
    pub fn destroy_namespace(&self, namespace_id: u64) {
        let mut state = self.state.lock();
        state
            .key_to_id
            .retain(|(owner, _), _| *owner != namespace_id);
        let ids: Vec<usize> = state
            .files
            .iter()
            .filter(|(_, segment)| segment.namespace_id == namespace_id)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let Some(segment) = state.files.get(&id).cloned() else {
                continue;
            };
            if !segment.is_removed() {
                let _ = segment.mark_removed();
                segment.shmid_ds.lock().mark_destroyed();
            }
            if segment.shmid_ds.lock().nattch == 0 {
                state.files.remove(&id);
                let _ = state.id_alloc.dealloc(id);
            }
        }
    }
}

/// 共享内存 id 的分配器。
pub struct ShmIdGen {
    cur: usize,
    pool: BTreeSet<usize>,
}

impl ShmIdGen {
    /// 创建一个空的分配器。
    pub const fn new() -> Self {
        Self {
            cur: 0,
            pool: BTreeSet::new(),
        }
    }
    /// 分配一个新的 id。
    pub fn alloc(&mut self) -> Option<usize> {
        // 自游标处线性向后探测空位，最多尝试 1000 次后放弃。
        for _ in 0..1000 {
            // 计数器逼近上限则回绕到起点。
            if self.cur == usize::MAX {
                self.cur = 0;
            }
            self.cur += 1;
            if self.pool.insert(self.cur) {
                return Some(self.cur);
            }
        }
        None
    }
    /// 在指定 id 处分配；当 id 为 0 时行为等同于 alloc。
    pub fn alloc_at(&mut self, id: usize) -> Option<usize> {
        // id 为 0 走普通分配路径。
        if id == 0 {
            return self.alloc();
        }
        // 已被占用则无法在此处分配。
        if self.pool.contains(&id) {
            return None;
        }
        // 推进游标以免后续 alloc 与之撞号，并登记占用。
        self.cur = self.cur.max(id);
        self.pool.insert(id);
        Some(id)
    }
    /// 回收一个 id。
    pub fn dealloc(&mut self, id: usize) -> Result<(), ()> {
        // 池中存在才算回收成功。
        if self.pool.remove(&id) {
            Ok(())
        } else {
            Err(())
        }
    }
}
