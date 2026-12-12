//! 进程层面对文件系统的支撑设施

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use log::info;
use log::warn;

use crate::{
    fs::{
        devfs::tty::TTY,
        vfs::{Dentry, File},
        OpenFlags, Stdin,
    },
    syscall::{misc::RLimit, SysError},
    task::current_task,
};

use super::task::TaskBlock;

#[derive(Clone)]
/// 描述符表
pub struct FdTable {
    /// 底层条目数组
    pub fd_table: Vec<Option<FdInfo>>,
    /// fd 数量的资源约束
    pub rlimit: RLimit,
}

/// 单进程可持有的描述符最大个数
pub const MAX_FDS: usize = 1024;

impl FdTable {
    /// 构造一张初始化好的描述符表
    pub fn new() -> Self {
        // 标准输入/输出/错误三者都先指向控制台
        let console = TTY.get().unwrap().clone();
        let make_std = || Some(FdInfo::new(console.clone(), FdFlags::empty()));
        // 0 -> stdin，1 -> stdout，2 -> stderr
        let slots: Vec<Option<FdInfo>> = alloc::vec![make_std(), make_std(), make_std()];

        Self {
            fd_table: slots,
            rlimit: RLimit {
                rlim_cur: MAX_FDS,
                rlim_max: MAX_FDS,
            },
        }
    }

    /// Fork copies ordinary open-file descriptions but secret-memory handles
    /// are process-confined.  Keep descriptor numbers stable and leave those
    /// slots closed in the child.
    pub fn clone_for_fork(&self) -> Self {
        Self {
            fd_table: self
                .fd_table
                .iter()
                .map(|slot| {
                    slot.as_ref().and_then(|entry| {
                        (!crate::syscall::fd::file_is_secretmem(&entry.file)).then(|| entry.clone())
                    })
                })
                .collect(),
            rlimit: self.rlimit,
        }
    }

    pub fn contains_secretmem(&self) -> bool {
        self.fd_table
            .iter()
            .flatten()
            .any(|entry| crate::syscall::fd::file_is_secretmem(&entry.file))
    }
    /// 给进程申请一个可用的 fd
    /// 该过程不会增大描述符表容量
    pub fn alloc_fd(&mut self) -> Result<usize, SysError> {
        // 复用统一的扫描逻辑，下界取 0
        self.alloc_fd_from(0)
    }
    /// 申请一个不低于指定起点的 fd
    /// 若现有 fd 都被占用则按需扩容
    pub fn alloc_fd_from(&mut self, floor: usize) -> Result<usize, SysError> {
        // ★[onsite·W27] EMFILE 门限用【软限 rlim_cur】而非硬限 rlim_max —— POSIX 语义:进程可
        //   用 setrlimit 降低软限,fd 分配须据软限判 EMFILE(ulimit -n 降额后立即生效)。
        let ceiling = self.rlimit.rlim_cur;
        if floor >= ceiling {
            return Err(SysError::EMFILE);
        }
        // 起点已越过当前表尾，先把表撑到能容纳 floor 的长度
        if self.fd_table.len() <= floor {
            self.fd_table.resize(floor + 1, None);
        }
        // 先在 [floor, len) 内找空槽
        match (floor..self.fd_table.len()).find(|i| self.fd_table[*i].is_none()) {
            Some(idx) => Ok(idx),
            None if self.fd_table.len() < ceiling => {
                // 区间已满但未触顶，于表尾追加一格
                self.fd_table.push(None);
                Ok(self.fd_table.len() - 1)
            }
            None => Err(SysError::EMFILE),
        }
    }
    /// 按 fd 查询其 fd_info
    pub fn get_fd_info(&self, fd: usize) -> Result<FdInfo, SysError> {
        match self.fd_table.get(fd) {
            Some(Some(entry)) => Ok(entry.clone()),
            Some(None) => {
                log::warn!("[get_fd_info_2] fd {} is not valid", fd);
                Err(SysError::EBADF)
            }
            None => {
                log::warn!("[get_fd_info_1] fd {} is not valid", fd);
                Err(SysError::EBADF)
            }
        }
    }
    /// 按 fd 拿到其 fd_info 的可变借用
    pub fn get_mut_fd_info(&mut self, fd: usize) -> Result<&mut FdInfo, SysError> {
        match self.fd_table.get_mut(fd) {
            // 越界
            None => {
                log::warn!("[get_mut_fd_info_1] fd {} is not valid", fd);
                Err(SysError::EBADF)
            }
            // 槽位存在则尝试取出占用的条目
            Some(slot) => slot.as_mut().ok_or_else(|| {
                log::warn!("[get_mut_fd_info_2] fd {} is not valid", fd);
                SysError::EBADF
            }),
        }
    }
    /// 按 fd 取回它关联的文件对象
    /// 不存在时返回错误
    pub fn get_file(&self, fd: usize) -> Result<Arc<dyn File>, SysError> {
        match self.fd_table.get(fd) {
            // 槽位存在且被占用，直接取出其文件
            Some(Some(entry)) => Ok(entry.file.clone()),
            // 槽位存在但为空
            Some(None) => {
                log::warn!(
                    "[get_file_2] fd {} is not valid, table len {}, is true: {}",
                    fd,
                    self.fd_table.len(),
                    !self.fd_table[fd].is_none()
                );
                Err(SysError::EBADF)
            }
            // 越界
            None => {
                log::warn!("[get_file] fd {} is not valid", fd);
                Err(SysError::EBADF)
            }
        }
    }
    /// 将文件登记到指定 fd 的位置上
    pub fn put_file(&mut self, fd: usize, fd_info: FdInfo) -> Result<(), SysError> {
        match self.fd_table.get_mut(fd) {
            Some(slot) if slot.is_none() => {
                *slot = Some(fd_info);
                Ok(())
            }
            Some(_) => Err(SysError::EBUSY),
            None => {
                log::warn!("[put_file] fd {} is not valid", fd);
                Err(SysError::EBADF)
            }
        }
    }

    /// Install an open-file description at an explicitly requested descriptor.
    /// The displaced entry is returned so its final drop happens after the
    /// fd-table lock is released.  seccomp user notification uses this for
    /// `SECCOMP_ADDFD_FLAG_SETFD`, whose Linux ABI deliberately has dup2-like
    /// replacement semantics.
    pub fn install_replacing(
        &mut self,
        fd: usize,
        fd_info: FdInfo,
    ) -> Result<Option<FdInfo>, SysError> {
        self.ensure_slot(fd)?;
        Ok(self.fd_table[fd].replace(fd_info))
    }
    /// Allocate and fill one empty slot without relinquishing ownership on an
    /// allocation failure.  The caller keeps `pending` and drops it after the
    /// fd-table lock is released when this returns an error.
    pub fn alloc_and_install(&mut self, pending: &mut Option<FdInfo>) -> Result<usize, SysError> {
        if pending.is_none() {
            return Err(SysError::EINVAL);
        }
        let fd = self.alloc_fd()?;
        self.fd_table[fd] = pending.take();
        Ok(fd)
    }
    /// Ensure that `count` descriptor installations can complete without a
    /// later vector allocation.  Multi-fd syscalls use this before publishing
    /// their first descriptor so ENOMEM/EMFILE cannot leave a partial result.
    pub fn reserve_additional_fds(&mut self, count: usize) -> Result<(), SysError> {
        if count == 0 {
            return Ok(());
        }
        let ceiling = self.rlimit.rlim_cur;
        let reusable = self
            .fd_table
            .iter()
            .take(ceiling)
            .filter(|slot| slot.is_none())
            .count();
        if reusable >= count {
            return Ok(());
        }
        let growth = count - reusable;
        let available = ceiling.saturating_sub(self.fd_table.len());
        if growth > available {
            return Err(SysError::EMFILE);
        }
        self.fd_table
            .try_reserve_exact(growth)
            .map_err(|_| SysError::ENOMEM)?;
        let new_len = self.fd_table.len() + growth;
        self.fd_table.resize(new_len, None);
        Ok(())
    }

    /// Grow the table for a later exact-number installation.  Reserving is
    /// separate from publishing so notification/SCM transactions never run
    /// the allocator while holding their state lock.
    pub fn reserve_specific_fd(&mut self, fd: usize) -> Result<(), SysError> {
        self.ensure_slot(fd)
    }
    /// 将指定 fd 的槽位重新置空
    pub fn remove(&mut self, fd: usize) -> Result<FdInfo, SysError> {
        // 越界视为非法
        let Some(slot) = self.fd_table.get_mut(fd) else {
            log::warn!("[fs::remove_1] fd {} is not valid", fd);
            return Err(SysError::EBADF);
        };
        // 槽位本就为空也视为非法
        slot.take().ok_or_else(|| {
            log::warn!("[fs::remove_2] fd {} is not valid", fd);
            SysError::EBADF
        })
    }

    // 第七批修改的组成部分：把按区间批量关闭、批量打 CLOEXEC 的能力下沉到描述符表。
    // 改动前的状况：
    //   FdTable 唯一的关闭通道是单个 `remove(fd)`，加之 `SYSCALL_CLOSE_RANGE` 没有注册，
    //   因此 LTP 的 `close_range*` 与 glibc 内部那条批量关闭路径要么得到 ENOSYS，要么压根没被分发。
    // 改动后的做法：
    //   补上 `close_range(first, last, cloexec)`，依据 Linux 语义把区间里实际存在的 fd
    //   逐个关闭，或者仅给它打上 `FD_CLOEXEC`；对于区间内并不存在的 fd 直接无声跳过。
    // 这样做的缘由：
    //   报告 P0-6 要求把这些现代 fd 系统调用补齐；`close_range` 的关键点落在
    //   errno 与 fd flags 是否准确，并不必重构整张 fd 表。于是把这层能力收进 `FdTable`，
    //   既免去 syscall 层直接操弄内部 Vec，又能让 exec/flags 的回归用例保持原有表现。
    pub fn close_range(
        &mut self,
        first: usize,
        last: usize,
        cloexec: bool,
    ) -> Result<Vec<FdInfo>, SysError> {
        if first > last {
            return Err(SysError::EINVAL);
        }
        if self.fd_table.is_empty() || first >= self.fd_table.len() {
            return Ok(Vec::new());
        }
        // 把上界夹到现有表的有效下标范围内，区间外的 fd 一律静默略过
        let ceiling = core::cmp::min(last, self.fd_table.len().saturating_sub(1));
        let mut retired = Vec::new();
        for pos in first..=ceiling {
            // 仅处理确实存在的 fd
            if self.fd_table[pos].is_none() {
                continue;
            }
            if cloexec {
                // 不真正关闭，只补上 close-on-exec 标志
                self.fd_table[pos]
                    .as_mut()
                    .unwrap()
                    .flags
                    .insert(FdFlags::CLOEXEC);
            } else {
                // 锁内只搬走所有权，真正 File Drop 由调用者在锁外完成。
                if let Some(info) = self.fd_table[pos].take() {
                    retired.push(info);
                }
            }
        }
        Ok(retired)
    }
    /// 在限定下界的情况下复制 fd，并返回复制出的新 fd
    /// 新 fd 使用传入的 flags
    pub fn dup_with_bound(
        &mut self,
        old_fd: usize,
        bound: usize,
        flags: FdFlags,
    ) -> Result<usize, SysError> {
        log::debug!("dup with bound: old fd {}, bound {}", old_fd, bound);
        // 携带 flags 把源文件包装成待登记的条目
        let entry = self.get_fd_info(old_fd)?.with_flags(flags);
        // 先在不低于 bound 处占下一个空槽，再把源文件填进去
        let new_slot = self.alloc_fd_from(bound)?;
        assert!(new_slot >= bound);
        self.put_file(new_slot, entry).map(|()| new_slot)
    }
    /// 复制一个 fd
    /// 新 fd 的 flags 置空
    /// 不限定下界
    pub fn dup_no_flag(&mut self, old_fd: usize) -> Result<usize, SysError> {
        // 等价于以 0 为下界、清空 flags 的复制
        self.dup_with_bound(old_fd, 0, FdFlags::empty())
    }
    /// 把新 fd 槽位扩容到至少能容纳 new_fd，必要时返回 EMFILE
    fn ensure_slot(&mut self, new_fd: usize) -> Result<(), SysError> {
        // dup2/dup3 use EBADF when the explicitly requested descriptor lies
        // outside RLIMIT_NOFILE.  Check before arithmetic/resize so a hostile
        // huge new_fd cannot force an unbounded allocation or kernel OOM.
        if new_fd >= self.rlimit.rlim_cur {
            return Err(SysError::EBADF);
        }
        if self.fd_table.len() <= new_fd {
            let want = new_fd.checked_add(1).ok_or(SysError::EBADF)?;
            self.fd_table.resize(want, None);
        }
        Ok(())
    }
    /// 供 dup3 使用
    /// 新 fd 取用指定的 flags
    pub fn dup3(
        &mut self,
        old_fd: usize,
        new_fd: usize,
        flags: FdFlags,
    ) -> Result<(usize, Option<FdInfo>), SysError> {
        let src_entry = self.get_fd_info(old_fd)?.with_flags(flags);
        self.ensure_slot(new_fd)?;
        let retired = self.fd_table[new_fd].replace(src_entry);
        Ok((new_fd, retired))
    }
    /// 供 dup3 使用
    /// 新 fd 继承旧 fd 的 flags
    pub fn dup3_with_flags(
        &mut self,
        old_fd: usize,
        new_fd: usize,
    ) -> Result<(usize, Option<FdInfo>), SysError> {
        let src_entry = self.get_fd_info(old_fd)?;
        self.ensure_slot(new_fd)?;
        let retired = self.fd_table[new_fd].replace(src_entry);
        Ok((new_fd, retired))
    }
    /// 取得当前 rlimit
    pub fn rlimit(&self) -> RLimit {
        self.rlimit
    }
    /// 写入新的 rlimit
    pub fn set_rlimit(&mut self, rlimit: RLimit) -> Vec<Option<FdInfo>> {
        self.rlimit = rlimit;
        let cap = rlimit.rlim_max;
        // 新上限不大于当前表长时需要回收尾部多余槽位
        match self.fd_table.len() >= cap {
            true => {
                warn!("[Fd table]: set limit smaller than table size, truncate");
                self.fd_table.split_off(cap)
            }
            false => Vec::new(),
        }
    }
    /// 执行 exec 时对带 close-on-exec 的 fd 做收尾
    pub fn do_close_on_exec(&mut self) -> Vec<FdInfo> {
        // 把所有打了 CLOEXEC 标志的槽位逐个清空
        let mut retired = Vec::new();
        for cell in self.fd_table.iter_mut() {
            if cell
                .as_ref()
                .is_some_and(|entry| entry.flags.contains(FdFlags::CLOEXEC))
            {
                if let Some(info) = cell.take() {
                    retired.push(info);
                }
            }
        }
        retired
    }
}

static NEXT_OPEN_DESCRIPTION_ID: AtomicUsize = AtomicUsize::new(1);

/// Advisory locks belong to an open file description, not to a descriptor
/// number and not to every internal `Arc<File>` clone.  Only descriptor-like
/// references carry this token: fd-table slots, fork/dup copies and an
/// in-flight SCM_RIGHTS entry.  The final such reference releases OFD locks.
struct OpenDescriptionLockLifetime {
    id: usize,
    used: AtomicBool,
}

impl OpenDescriptionLockLifetime {
    fn new() -> Self {
        let id = NEXT_OPEN_DESCRIPTION_ID.fetch_add(1, Ordering::Relaxed);
        assert_ne!(id, 0, "open-file-description id space exhausted");
        Self {
            id,
            used: AtomicBool::new(false),
        }
    }
}

impl Drop for OpenDescriptionLockLifetime {
    fn drop(&mut self) {
        if self.used.load(Ordering::Acquire) {
            crate::syscall::fs::release_flock_for_owner(self.id);
        }
    }
}

#[derive(Clone)]
/// 单个描述符的附属信息
pub struct FdInfo {
    /// 指向的底层文件
    pub file: Arc<dyn File>,
    /// 描述符上挂的标志
    pub flags: FdFlags,
    /// Explicit open-file-description lifetime used only by OFD locks.
    ofd_locks: Arc<OpenDescriptionLockLifetime>,
}

impl FdInfo {
    /// Construct a descriptor for a newly created open file description.
    pub fn new(file: Arc<dyn File>, flags: FdFlags) -> Self {
        Self {
            file,
            flags,
            ofd_locks: Arc::new(OpenDescriptionLockLifetime::new()),
        }
    }

    /// Duplicate this open file description while choosing descriptor-local
    /// flags for the new fd.  flock/OFD-record-lock ownership remains shared.
    pub fn with_flags(&self, flags: FdFlags) -> Self {
        Self {
            file: self.file.clone(),
            flags,
            ofd_locks: self.ofd_locks.clone(),
        }
    }

    /// Stable owner identity for BSD flock and OFD byte-range locks.
    pub(crate) fn open_description_id(&self) -> usize {
        self.ofd_locks.id
    }

    /// Avoid global advisory-lock table scans for descriptions that never
    /// attempted to acquire a BSD flock or OFD byte-range lock.
    pub(crate) fn mark_advisory_lock_use(&self) {
        self.ofd_locks.used.store(true, Ordering::Release);
    }

    /// 取出标志位
    pub fn flags(&self) -> FdFlags {
        self.flags
    }
    /// 写入标志位
    pub fn set_flags(&mut self, flags: FdFlags) {
        self.flags = flags
    }
}

bitflags::bitflags! {
    /// 取值定义参见 <bits/fcntl-linux.h>。
    pub struct FdFlags: u8 {
        /// exec 时自动关闭的标志位
        const CLOEXEC = 1;
    }
}

impl From<OpenFlags> for FdFlags {
    fn from(value: OpenFlags) -> Self {
        match value.contains(OpenFlags::O_CLOEXEC) {
            true => FdFlags::CLOEXEC,
            false => FdFlags::empty(),
        }
    }
}

/// 与文件系统打交道的若干方法
impl TaskBlock {
    pub fn with_cwd<T>(&self, op: impl FnOnce(&Arc<dyn Dentry>) -> T) -> T {
        let cwd = self.cwd_snapshot();
        let guard = cwd.lock();
        op(&guard)
    }

    pub fn with_fs_root<T>(&self, op: impl FnOnce(&Arc<dyn Dentry>) -> T) -> T {
        let root = self.fs_root_snapshot();
        let guard = root.lock();
        op(&guard)
    }

    /// 获取进程当前所在目录
    pub fn cwd(&self) -> Arc<dyn Dentry> {
        let cwd = self.cwd_snapshot();
        let value = cwd.lock().clone();
        value
    }
    /// 把进程当前目录切换到新的 dentry
    pub fn set_cwd(&self, dentry: Arc<dyn Dentry>) {
        log::info!(
            "switching task {}'s cwd to {}",
            self.gettid(),
            dentry.path()
        );
        let cwd = self.cwd_snapshot();
        *cwd.lock() = dentry;
    }

    pub fn fs_root(&self) -> Arc<dyn Dentry> {
        let root = self.fs_root_snapshot();
        let value = root.lock().clone();
        value
    }

    pub fn set_fs_root(&self, dentry: Arc<dyn Dentry>) {
        let root = self.fs_root_snapshot();
        *root.lock() = dentry;
    }
}
