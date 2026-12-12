//! 虚拟文件系统的 Inode 抽象层

use core::{
    ops::Range,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use downcast_rs::{impl_downcast, Downcast, DowncastSync};

use super::{Dentry, SuperBlock};
use crate::fs::{Kstat, StatFs, StatxTimestamp};
use crate::{
    fs::{
        page::{cache::FilePageCache, page::Page},
        Xstat, XstatMask,
    },
    generate_atomic_accessors, generate_lock_accessors, generate_with_methods,
    sync::mutex::{SpinNoIrqLock, SpinSmpLock},
    syscall::{SysError, SysResult},
    timer::ffi::TimeSpec,
};

pub const F_SEAL_SEAL: u32 = 0x0001;
pub const F_SEAL_SHRINK: u32 = 0x0002;
pub const F_SEAL_GROW: u32 = 0x0004;
pub const F_SEAL_WRITE: u32 = 0x0008;
pub const F_SEAL_FUTURE_WRITE: u32 = 0x0010;
pub const F_SEAL_EXEC: u32 = 0x0020;
pub const F_SEAL_KNOWN: u32 =
    F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE | F_SEAL_EXEC;

/// Decode the 64-bit Linux userspace `dev_t` layout used by glibc/musl.
#[inline]
pub fn linux_dev_major(dev: u64) -> u32 {
    (((dev >> 8) & 0x0fff) | ((dev >> 32) & 0xffff_f000)) as u32
}

/// Decode the 64-bit Linux userspace `dev_t` layout used by glibc/musl.
#[inline]
pub fn linux_dev_minor(dev: u64) -> u32 {
    ((dev & 0x00ff) | ((dev >> 12) & 0xffff_ff00)) as u32
}

#[inline]
pub fn linux_makedev(major: u32, minor: u32) -> u64 {
    ((minor as u64) & 0x00ff)
        | (((major as u64) & 0x0fff) << 8)
        | (((minor as u64) & 0xffff_ff00) << 12)
        | (((major as u64) & 0xffff_f000) << 32)
}

static MEMFD_INODE_COUNT: AtomicUsize = AtomicUsize::new(0);
static SECRETMEM_INODE_COUNT: AtomicUsize = AtomicUsize::new(0);

pub fn has_live_memfd() -> bool {
    MEMFD_INODE_COUNT.load(Ordering::Acquire) != 0
}

pub fn has_live_restricted_memory() -> bool {
    has_live_memfd() || SECRETMEM_INODE_COUNT.load(Ordering::Acquire) != 0
}

/// 所有文件系统共用的 Inode 公共基类
pub struct InodeInner {
    /// inode 编号
    pub ino: usize,
    /// 强持有本 inode 的超级块。即使挂载已被懒卸载，活动的
    /// inode/dentry/file 仍会保持其文件系统实例存活。SuperBlock 只弱持有
    /// root dentry，因此这个所有权方向不会形成环。
    pub super_block: Option<Arc<dyn SuperBlock>>,
    /// 文件字节数
    pub size: AtomicUsize,
    /// 硬链接数量
    pub nlink: AtomicUsize,
    /// 属主用户
    pub uid: AtomicU32,
    /// 属主用户组
    pub gid: AtomicU32,
    /// inode 的权限/类型位
    pub mode: SpinNoIrqLock<InodeMode>,
    /// Linux userspace `dev_t` carried by character/block special files.
    /// Keeping it in the common inode metadata gives tmpfs and other
    /// in-memory filesystems the same stat/statx view; disk filesystems may
    /// additionally persist it through their native inode format.
    rdev: AtomicU64,
    /// 最近一次访问的时间
    pub atime: SpinNoIrqLock<TimeSpec>,
    /// Relatime-style fast path.  Compiler workloads issue many small reads
    /// against the same toolchain inode; updating atime (clock read + shared
    /// lock) for every chunk needlessly serializes those workers.  A metadata
    /// change clears this bit and the first later access refreshes atime.
    atime_current: AtomicBool,
    /// 最近一次修改的时间
    pub mtime: SpinNoIrqLock<TimeSpec>,
    #[allow(unused)]
    /// 最近一次状态变更的时间（状态变更尚待支持）
    pub ctime: SpinNoIrqLock<TimeSpec>,
    /// Serialize namespace changes made through this directory inode.  Keeping
    /// this lock on the inode (rather than on one dentry alias) makes hard-link
    /// and cache aliases share the same exclusion domain.  Syscall paths hold
    /// it through both the filesystem mutation and the matching dentry commit.
    pub namespace: SpinSmpLock<()>,
    // ★ 第六次改动-2：把扩展属性的状态放进 inode 元数据中保存。
    // 原始写法：
    //   pub ctime: SpinNoIrqLock<TimeSpec>,
    // 调整为：
    //   pub ctime: SpinNoIrqLock<TimeSpec>,
    //   pub xattrs: SpinNoIrqLock<BTreeMap<String, Vec<u8>>>,
    // 为何这样做：
    //   rustfly 的高分做法并非让 `setxattr/getxattr` 走无状态的 `sys_temp()`，而是把
    //   name/value 这对状态记在 inode 上。LTP 的 `setxattr01`、`fgetxattr01` 会针对同一文件
    //   先 set 再 get/replace/remove，缺了持久化状态后续断言就只能靠运气过。把状态挂在 VFS
    //   inode 层面，可以不去侵入各个具体文件系统。
    pub xattrs: SpinNoIrqLock<BTreeMap<String, Vec<u8>>>,
    /// An unlinked `O_TMPFILE` inode may be published once with
    /// `linkat(AT_EMPTY_PATH)`, unless it was opened with `O_EXCL`.
    tmpfile_linkable: AtomicBool,
    memfd: AtomicBool,
    memfd_seals: AtomicU32,
    secretmem: AtomicBool,
    pub memfd_seal_gate: SpinSmpLock<()>,
}

impl InodeInner {
    /// 借助超级块创建一个 inner 实例
    pub fn new(super_block: Option<Arc<dyn SuperBlock>>, mode: InodeMode, size: usize) -> Self {
        let stamp = wall_clock_now();
        Self {
            ino: inode_alloc(),
            super_block,
            size: AtomicUsize::new(size),
            nlink: AtomicUsize::new(1),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            mode: SpinNoIrqLock::new(mode),
            rdev: AtomicU64::new(0),
            atime: SpinNoIrqLock::new(stamp),
            atime_current: AtomicBool::new(false),
            mtime: SpinNoIrqLock::new(stamp),
            ctime: SpinNoIrqLock::new(stamp),
            namespace: SpinSmpLock::new(()),
            // ★ 第六次改动-3：把 inode 的扩展属性表初始化好。
            // 原始写法：
            //   ctime: SpinNoIrqLock::new(ts),
            // 调整为：
            //   ctime: SpinNoIrqLock::new(ts),
            //   xattrs: SpinNoIrqLock::new(BTreeMap::new()),
            // 为何这样做：
            //   第六次改动-2 给每个 inode 加了 xattr 状态表；tmpfs/ext4/fat32/procfs/devfs 这些
            //   inode 全都经由 `InodeInner::new()` 构造，因此在这里集中初始化，确保没有哪个
            //   具体文件系统被漏掉。
            xattrs: SpinNoIrqLock::new(BTreeMap::new()),
            tmpfile_linkable: AtomicBool::new(false),
            memfd: AtomicBool::new(false),
            memfd_seals: AtomicU32::new(0),
            secretmem: AtomicBool::new(false),
            memfd_seal_gate: SpinSmpLock::new(()),
        }
    }
    /// 刷新访问时间
    pub fn update_atime(&self) {
        // The common path must stay a shared cacheline read.  A failed CAS on
        // every read would still issue an exclusive LL/SC/RMW and make all
        // workers reading one toolchain inode bounce ownership between CPUs.
        if self.atime_current.load(Ordering::Relaxed) {
            return;
        }
        if self
            .atime_current
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            *self.atime.lock() = wall_clock_now();
        }
    }
    /// 刷新修改时间
    pub fn update_mtime(&self) {
        self.set_mtime(wall_clock_now());
        // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/fs/vfs/inode.rs
    }
    /// Publish one data modification timestamp.  A write changes mtime and
    /// ctime, but never atime; use one clock sample for both fields.
    pub fn update_modified_time(&self) -> TimeSpec {
        let now = wall_clock_now();
        *self.mtime.lock() = now;
        *self.ctime.lock() = now;
        self.atime_current.store(false, Ordering::Release);
        now
    }
    generate_atomic_accessors!(
        uid: u32,
        gid: u32,
        nlink: usize
    );

    #[inline]
    pub fn rdev(&self) -> u64 {
        self.rdev.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_rdev(&self, value: u64) {
        self.rdev.store(value, Ordering::Release);
    }
    /// ★[fs 竞态根治·题2/fs-readwrite] size 特化为 Release/Acquire(通用宏是 Relaxed)。读端(awk)以
    ///   size() 为读循环上界,写端(printf)set_size 后 Relaxed 下跨核可能读到旧 size=0 → 短读 → sum=0。
    ///   与页帧 seqlock 一并为"写后跨进程读"建立可见性边。仅 SMP 特化;非 smp 无并发、保持 Relaxed 字节不变。
    #[allow(unused)]
    pub fn set_size(&self, val: usize) {
        #[cfg(feature = "smp")]
        self.size.store(val, Ordering::Release);
        #[cfg(not(feature = "smp"))]
        self.size.store(val, Ordering::Relaxed);
    }
    #[allow(unused)]
    pub fn size(&self) -> usize {
        #[cfg(feature = "smp")]
        {
            self.size.load(Ordering::Acquire)
        }
        #[cfg(not(feature = "smp"))]
        {
            self.size.load(Ordering::Relaxed)
        }
    }
    pub fn try_increment_nlink(&self) -> Option<usize> {
        self.nlink
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1).filter(|_| value != 0)
            })
            .ok()
            .and_then(|previous| previous.checked_add(1))
    }
    pub fn decrement_nlink(&self) -> usize {
        let previous = self
            .nlink
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(value.saturating_sub(1))
            })
            .unwrap_or_else(|value| value);
        previous.saturating_sub(1)
    }
    pub fn clear_nlink(&self) {
        self.nlink.store(0, Ordering::Release);
    }

    pub fn mark_tmpfile(&self, linkable: bool) {
        self.tmpfile_linkable.store(linkable, Ordering::Release);
    }

    pub fn tmpfile_linkable(&self) -> bool {
        self.tmpfile_linkable.load(Ordering::Acquire)
    }

    /// Atomically publish an anonymous tmpfile as its first hard link.
    ///
    /// Only one concurrent `linkat(AT_EMPTY_PATH)` may consume the one-shot
    /// linkable state.  The winning caller also establishes the first link
    /// count; later hard links use the ordinary nlink increment path.
    pub fn try_link_tmpfile(&self) -> bool {
        if self
            .tmpfile_linkable
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.nlink.store(1, Ordering::Release);
        true
    }

    pub fn finish_tmpfile_link(&self) {
        self.tmpfile_linkable.store(false, Ordering::Release);
    }

    pub fn initialize_memfd(&self, seals: u32) {
        if !self.memfd.swap(true, Ordering::AcqRel) {
            MEMFD_INODE_COUNT.fetch_add(1, Ordering::AcqRel);
        }
        self.memfd_seals
            .store(seals & F_SEAL_KNOWN, Ordering::Release);
    }

    pub fn initialize_secretmem(&self) {
        if !self.secretmem.swap(true, Ordering::AcqRel) {
            SECRETMEM_INODE_COUNT.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn is_memfd(&self) -> bool {
        self.memfd.load(Ordering::Acquire)
    }

    pub fn is_secretmem(&self) -> bool {
        self.secretmem.load(Ordering::Acquire)
    }

    pub fn memfd_seals(&self) -> Option<u32> {
        self.is_memfd()
            .then(|| self.memfd_seals.load(Ordering::Acquire))
    }

    pub fn add_memfd_seals_locked(&self, requested: u32) -> SysResult {
        if !self.is_memfd() {
            return Err(SysError::EINVAL);
        }
        let old = self.memfd_seals.load(Ordering::Acquire);
        if old & F_SEAL_SEAL != 0 {
            return Err(SysError::EPERM);
        }
        self.memfd_seals.store(old | requested, Ordering::Release);
        Ok(0)
    }

    pub fn check_memfd_resize_locked(&self, new_size: usize) -> SysResult {
        if !self.is_memfd() {
            return Ok(0);
        }
        let seals = self.memfd_seals.load(Ordering::Acquire);
        if new_size < self.size() && seals & F_SEAL_SHRINK != 0
            || new_size > self.size() && seals & F_SEAL_GROW != 0
        {
            Err(SysError::EPERM)
        } else {
            Ok(0)
        }
    }

    pub fn check_memfd_write_locked(&self, offset: usize, len: usize) -> SysResult {
        if !self.is_memfd() {
            return Ok(0);
        }
        let seals = self.memfd_seals.load(Ordering::Acquire);
        if seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
            return Err(SysError::EPERM);
        }
        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        self.check_memfd_resize_locked(self.size().max(end))
    }

    pub fn check_memfd_data_change_locked(&self) -> SysResult {
        if self.is_memfd()
            && self.memfd_seals.load(Ordering::Acquire) & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0
        {
            Err(SysError::EPERM)
        } else {
            Ok(0)
        }
    }

    pub fn check_memfd_mapping_locked(
        &self,
        shared: bool,
        writable: bool,
        executable: bool,
    ) -> SysResult {
        if self.is_secretmem() {
            if !shared || executable {
                return Err(SysError::EACCES);
            }
            return Ok(0);
        }
        if !self.is_memfd() {
            return Ok(0);
        }
        let seals = self.memfd_seals.load(Ordering::Acquire);
        if shared && writable && seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0
            || executable && seals & F_SEAL_EXEC != 0
        {
            Err(SysError::EPERM)
        } else {
            Ok(0)
        }
    }

    pub fn check_memfd_mode_change_locked(&self, new_mode: InodeMode) -> SysResult {
        if self.is_memfd()
            && self.memfd_seals.load(Ordering::Acquire) & F_SEAL_EXEC != 0
            && (self.mode().bits() ^ new_mode.bits()) & 0o111 != 0
        {
            Err(SysError::EPERM)
        } else {
            Ok(0)
        }
    }
    generate_lock_accessors!(mode: InodeMode);

    #[allow(unused)]
    pub fn set_atime(&self, val: TimeSpec) {
        let mut atime = self.atime.lock();
        *atime = val;
        self.atime_current.store(true, Ordering::Release);
    }
    #[allow(unused)]
    pub fn atime(&self) -> TimeSpec {
        *self.atime.lock()
    }
    #[allow(unused)]
    pub fn set_mtime(&self, val: TimeSpec) {
        *self.mtime.lock() = val;
        let atime = *self.atime.lock();
        if (atime.tv_sec, atime.tv_nsec) <= (val.tv_sec, val.tv_nsec) {
            self.atime_current.store(false, Ordering::Release);
        }
    }
    #[allow(unused)]
    pub fn mtime(&self) -> TimeSpec {
        *self.mtime.lock()
    }
    #[allow(unused)]
    pub fn set_ctime(&self, val: TimeSpec) {
        *self.ctime.lock() = val;
        let atime = *self.atime.lock();
        if (atime.tv_sec, atime.tv_nsec) <= (val.tv_sec, val.tv_nsec) {
            self.atime_current.store(false, Ordering::Release);
        }
    }
    #[allow(unused)]
    pub fn ctime(&self) -> TimeSpec {
        *self.ctime.lock()
    }
}

impl Drop for InodeInner {
    fn drop(&mut self) {
        if self.memfd.load(Ordering::Relaxed) {
            MEMFD_INODE_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
        if self.secretmem.load(Ordering::Relaxed) {
            SECRETMEM_INODE_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// A backend rename may discover under its authoritative directory locks that
/// both names already refer to the same inode.  The VFS must distinguish that
/// successful no-op from a move so it does not rewrite its dentry tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenameOutcome {
    Moved,
    Noop,
}

/// 供各类文件系统实现的 Inode trait
pub trait Inode: DowncastSync {
    /// 取出 inner
    fn inode_inner(&self) -> &InodeInner;
    /// Filesystem capacity and identity visible through this inode.
    fn statfs(&self) -> StatFs {
        self.inode_inner().super_block.as_ref().map_or_else(
            || crate::fs::virtual_statfs("anon_inodefs"),
            |sb| sb.statfs(),
        )
    }
    /// 取出 Inode 的类型
    fn inode_type(&self) -> InodeMode {
        let raw = self.inode_inner().mode();
        raw.get_type()
    }
    /// Procfs-style magic links resolve to an already pinned namespace object
    /// instead of reparsing a textual pathname.  Ordinary symlinks return None.
    fn magic_link_target(&self) -> Option<Arc<dyn Dentry>> {
        None
    }
    /// 在当前 inode 下按名字查找
    fn lookup(&self, _name: &str) -> Option<Arc<dyn Inode>> {
        None
    }
    /// 列出当前 inode 下的全部文件/目录/符号链接
    fn ls(&self) -> Vec<String> {
        Vec::new()
    }
    /// 以直接 IO 在指定偏移处读取
    /// inode 自身需负责在到达 EOF 时停止读取
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, i32> {
        Ok(0)
    }
    /// 以直接 IO 在指定偏移处写入
    /// inode 自身需负责在到达 EOF 时停止写入
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, i32> {
        Ok(0)
    }
    /// 获取它所持有的页缓存
    fn cache(&self) -> Option<Arc<FilePageCache>> {
        None
    }
    /// 取出指定偏移处的页
    /// 若该页已在缓存中，则直接返回缓存
    /// 若不在缓存中，需把该页加载进缓存
    /// 若偏移越界，则返回 None
    fn read_page_at(self: Arc<Self>, _offset: usize) -> Option<Arc<Page>> {
        None
    }
    /// Asynchronously make one file page ready for a fault retry.
    ///
    /// The VM drops its address-space lock before awaiting this method, then
    /// reruns the ordinary synchronous fault handler to revalidate the VMA and
    /// install the PTE.  Lightweight/in-memory filesystems keep this deferred
    /// synchronous fallback; block-backed ext4 overrides it with true async
    /// I/O and page-cache single-flight waiting.
    fn read_page_at_async(
        self: Arc<Self>,
        offset: usize,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = Option<Arc<Page>>> + Send>,
    > {
        alloc::boxed::Box::pin(async move { self.read_page_at(offset) })
    }
    /// 在指定偏移处读取，允许使用页缓存
    fn cache_read_at(self: Arc<Self>, _offset: usize, _buf: &mut [u8]) -> Result<usize, i32> {
        self.read_at(_offset, _buf)
    }
    /// 在指定偏移处写入，允许使用页缓存
    fn cache_write_at(self: Arc<Self>, _offset: usize, _buf: &[u8]) -> Result<usize, i32> {
        self.write_at(_offset, _buf)
    }
    /// Lazily enroll an inode in global writeback only when it can actually
    /// acquire dirty cached data (cached write or writable shared mmap).
    fn prepare_writeback(self: Arc<Self>) {}
    /// ★[iozone Min=0 根治] 缓存读的 async 版：让 follower 在等占位页就绪时 `await` 让出，而非
    ///   `wait_ready` 死自旋占核(多核并发读同文件→3 核死自旋→调度器无法切换→进程吞吐归零)。
    ///   默认实现：同步执行原 `cache_read_at` 后返回就绪 future(tmpfs/fat32 等内存/轻量 FS 沿用，
    ///   不长自旋无需让出)；走块设备的 ext4 override 为真 async(主页/follower 让出)。
    fn cache_read_at_async<'a>(
        self: Arc<Self>,
        offset: usize,
        buf: &'a mut [u8],
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = Result<usize, i32>> + Send + 'a>,
    > {
        let outcome = self.cache_read_at(offset, buf);
        alloc::boxed::Box::pin(core::future::ready(outcome))
    }
    /// 缓存写的 async 版：默认实现直接把同步 cache_write_at 包成 ready future（不让出）；当前无 override、无调用者。
    fn cache_write_at_async<'a>(
        self: Arc<Self>,
        offset: usize,
        buf: &'a [u8],
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = Result<usize, i32>> + Send + 'a>,
    > {
        let outcome = self.cache_write_at(offset, buf);
        alloc::boxed::Box::pin(core::future::ready(outcome))
    }
    /// 在当前 inode 下创建新 inode
    fn create(&self, _name: &str, _mode: InodeMode) -> Result<Arc<dyn Inode>, SysError> {
        Err(SysError::EOPNOTSUPP)
    }
    /// Create after the VFS has proved `name` absent while holding this
    /// directory's namespace lock.  Filesystems without an authoritative VFS
    /// directory snapshot keep the conservative default and revalidate through
    /// `create`; native ext4 overrides this to avoid a second linear directory
    /// scan for every new compiler output.
    fn create_known_absent(&self, name: &str, mode: InodeMode) -> Result<Arc<dyn Inode>, SysError> {
        self.create(name, mode)
    }
    /// Whether this filesystem can create an unlinked `O_TMPFILE` inode.
    fn supports_tmpfile(&self) -> bool {
        false
    }
    /// Reserve storage for a file range, optionally without changing size.
    fn preallocate(&self, _offset: usize, _len: usize, _keep_size: bool) -> SysResult {
        Err(SysError::EOPNOTSUPP)
    }
    /// Deallocate storage in a range while preserving the file size.
    fn punch_hole(&self, _offset: usize, _len: usize) -> SysResult {
        Err(SysError::EOPNOTSUPP)
    }
    /// Materialize a zero-filled range, optionally without changing size.
    fn zero_range(&self, _offset: usize, _len: usize, _keep_size: bool) -> SysResult {
        Err(SysError::EOPNOTSUPP)
    }
    /// Remove a range and shift the following file contents towards the start.
    fn collapse_range(&self, _offset: usize, _len: usize) -> SysResult {
        Err(SysError::EOPNOTSUPP)
    }
    /// Insert a hole and shift following file contents towards the end.
    fn insert_range(&self, _offset: usize, _len: usize) -> SysResult {
        Err(SysError::EOPNOTSUPP)
    }
    /// Publish a newly linked inode in any backend-specific inode cache.
    fn publish_linked(self: Arc<Self>) {}
    /// 调整当前 inode 的大小
    fn truncate(&self, _size: usize) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    /// Atomically publish a permission/type change.  In-memory filesystems use
    /// the common inode metadata directly; disk-backed implementations override
    /// this hook so a later inode re-instantiation cannot resurrect stale mode
    /// bits (most critically, lose an executable's X bits after rename).
    fn set_mode(&self, mode: InodeMode) -> Result<(), SysError> {
        // chmod callers may only replace the low permission/special bits.  A
        // malformed userspace mode must never change the inode's object type.
        let normalized = self.inode_type() | InodeMode::from_bits_truncate(mode.bits() & 0o7777);
        self.inode_inner().set_mode(normalized);
        Ok(())
    }
    /// Publish a character/block device number.  In-memory filesystems need
    /// only the common metadata; disk-backed filesystems override this hook
    /// to make the value survive inode eviction and remount.
    fn set_rdev(&self, dev: u64) -> Result<(), SysError> {
        self.inode_inner().set_rdev(dev);
        Ok(())
    }
    /// 获取文件的属性
    fn getattr(&self) -> Kstat {
        let inner = self.inode_inner();
        let atime = inner.atime();
        let mtime = inner.mtime();
        let ctime = inner.ctime();
        Kstat {
            st_dev: 0,
            st_ino: inner.ino as u64,
            st_mode: inner.mode().bits() as u32,
            st_nlink: inner.nlink() as u32,
            st_uid: inner.uid(),
            st_gid: inner.gid(),
            st_rdev: inner.rdev(),
            _pad0: 0,
            st_size: inner.size() as i64,
            _pad1: 0,
            st_blksize: 4096,
            st_blocks: ((inner.size() + 511) / 512) as i64,
            st_atime_sec: atime.tv_sec as isize,
            st_atime_nsec: atime.tv_nsec as isize,
            st_mtime_sec: mtime.tv_sec as isize,
            st_mtime_nsec: mtime.tv_nsec as isize,
            st_ctime_sec: ctime.tv_sec as isize,
            st_ctime_nsec: ctime.tv_nsec as isize,
        }
    }
    /// 获取文件的额外属性
    fn getxattr(&self, mask: XstatMask) -> Xstat {
        let inner = self.inode_inner();
        let atime = inner.atime();
        let mtime = inner.mtime();
        let ctime = inner.ctime();
        let supported = XstatMask::STATX_TYPE
            | XstatMask::STATX_MODE
            | XstatMask::STATX_NLINK
            | XstatMask::STATX_UID
            | XstatMask::STATX_GID
            | XstatMask::STATX_ATIME
            | XstatMask::STATX_MTIME
            | XstatMask::STATX_CTIME
            | XstatMask::STATX_INO
            | XstatMask::STATX_SIZE
            | XstatMask::STATX_BLOCKS;
        let ts = |time: TimeSpec| StatxTimestamp {
            tv_sec: time.tv_sec as i64,
            tv_nsec: time.tv_nsec as u32,
            _reserved: 0,
        };
        Xstat {
            stx_mask: (mask & supported).bits(),
            stx_blksize: 4096,
            stx_attributes: 0,
            stx_nlink: inner.nlink() as u32,
            stx_uid: inner.uid(),
            stx_gid: inner.gid(),
            stx_mode: inner.mode().bits() as u16,
            stx_ino: inner.ino as u64,
            stx_size: inner.size() as u64,
            stx_blocks: ((inner.size() + 511) / 512) as u64,
            stx_attributes_mask: 0,
            stx_atime: ts(atime),
            stx_btime: ts(TimeSpec::default()),
            stx_ctime: ts(ctime),
            stx_mtime: ts(mtime),
            stx_rdev_major: linux_dev_major(inner.rdev()),
            stx_rdev_minor: linux_dev_minor(inner.rdev()),
            stx_dev_major: 0,
            stx_dev_minor: 0,
            stx_mnt_id: 0,
            stx_dio_mem_align: 0,
            std_dio_offset_align: 0,
            stx_subvol: 0,
            stx_atomic_write_unit_min: 0,
            stx_atomic_write_unit_max: 0,
            stx_atomic_write_segments_max: 0,
            stx_dio_read_offset_align: 0,
            stx_spare3: [0; 9],
        }
    }
    // Filesystems must opt into xattr storage.  The default is deliberately
    // honest: device/proc/pipe-style inodes cannot inherit a transient table
    // that disappears when their VFS object is reconstructed.
    fn set_xattr(&self, name: &str, value: &[u8], flags: i32) -> SysResult {
        const XATTR_CREATE: i32 = 1;
        const XATTR_REPLACE: i32 = 2;
        const FLAG_MASK: i32 = XATTR_CREATE | XATTR_REPLACE;

        // 名字必须落在 [1, 255]，否则 ERANGE。
        match name.len() {
            0 | 256.. => return Err(SysError::ERANGE),
            _ => {}
        }
        // flags 只能含已知位，且 CREATE 与 REPLACE 互斥。
        let unknown_bits = flags & !FLAG_MASK != 0;
        if unknown_bits || flags == FLAG_MASK {
            return Err(SysError::EINVAL);
        }
        // 值长度上限 64KiB。
        if value.len() > 65536 {
            return Err(SysError::E2BIG);
        }

        let _ = (name, value, flags);
        Err(SysError::EOPNOTSUPP)
    }

    fn get_xattr(&self, name: &str) -> Result<Vec<u8>, SysError> {
        if !matches!(name.len(), 1..=255) {
            return Err(SysError::ERANGE);
        }
        Err(SysError::EOPNOTSUPP)
    }

    fn list_xattr(&self) -> Result<Vec<u8>, SysError> {
        Ok(Vec::new())
    }

    fn remove_xattr(&self, name: &str) -> SysResult {
        if !matches!(name.len(), 1..=255) {
            return Err(SysError::ERANGE);
        }
        Err(SysError::EOPNOTSUPP)
    }
    /// 为本 inode 建立一个符号链接并返回该符号链接 inode
    /// 在链接路径上创建 inode [link_path]--->[target_path]
    fn symlink(&self, _target_path: &str, _link_path: &str) -> Result<Arc<dyn Inode>, SysError> {
        Err(SysError::EOPNOTSUPP)
    }
    /// 用本 inode 路径与目标路径建立一个硬链接
    fn link(&self, _new_parent: Arc<dyn Inode>, _new_name: &str) -> Result<usize, SysError> {
        Err(SysError::EOPNOTSUPP)
    }
    /// 从符号链接中读出其指向的路径
    fn readlink(&self) -> Result<String, SysError> {
        Err(SysError::EINVAL)
    }
    /// 由 unlink 系统调用触发
    fn unlink(&self) -> Result<usize, i32> {
        Err(SysError::EOPNOTSUPP as i32)
    }
    /// 拦截对目标 inode 的删除
    fn is_unlinkable(&self) -> Result<(), SysError> {
        Ok(())
    }
    fn support_splice(&self) -> Result<(), SysError> {
        // ★ P0-1-4 改动：把默认的 splice 支持范围收窄至普通文件/FIFO。
        // 原始写法：
        //   fn support_splice(&self) -> Result<(), SysError> { Ok(()) }
        // 调整为：
        //   读取 inode_type，只放行 `InodeMode::FILE` 与 `InodeMode::FIFO` 进入 splice 数据通路，
        //   目录、链接、设备、socket 等一律默认返回 `EINVAL`。
        // 为何这样做：
        //   官方 `splice07.c` 对于未被跳过的非法组合只接受 `EBADF/EINVAL`。旧的默认实现会让
        //   目录之类的非普通文件照样通过支持性检查；一旦另一端是空 pipe，可能陷入阻塞读，或在
        //   后续读写阶段返回意料之外的错误码。P0 文档明确要求特殊 fd/目录不得伪装成普通文件，
        //   故而在 VFS 默认层收紧语义，真正可 splice 的文件系统仍能借 FILE/FIFO 保留原有通路。
        match self.inode_type() {
            InodeMode::FILE | InodeMode::FIFO => Ok(()),
            _ => Err(SysError::EINVAL),
        }
    }
    /// 移除当前 inode
    fn remove(&self, _name: &str, _mode: InodeMode, _target: Arc<dyn Inode>) -> Result<usize, i32> {
        Err(SysError::EOPNOTSUPP as i32)
    }
    /// 把 inode 从当前路径改名到目标路径
    /// 返回新的 inode
    fn rename(
        &self,
        _old_parent: Arc<dyn Inode>,
        _old_name: &str,
        _new_parent: Arc<dyn Inode>,
        _new_name: &str,
        _new_inode: Option<Arc<dyn Inode>>,
        _noreplace: bool,
    ) -> Result<RenameOutcome, SysError> {
        Err(SysError::EINVAL)
    }
    /// 回刷本 inode 的全部脏缓存页(unlink/fsync/kswapd 调用),返回回写页数
    fn clean_cached(&self) -> usize {
        0 // 无页缓存的 inode 无需任何处理
    }
    /// Background-only bounded counterpart.  Implementations with a page
    /// cache must cap the synchronous work to `budget`; durability paths keep
    /// using `clean_cached` for a complete snapshot pass.
    fn clean_cached_budget(&self, budget: usize) -> usize {
        let _ = budget;
        0
    }
    /// Persist this inode's data and (unless `data_only`) metadata.  Backends
    /// without a block durability protocol retain the previous complete page
    /// cache writeback behavior; block-backed filesystems override this with a
    /// device-barrier future.
    fn sync(
        self: Arc<Self>,
        data_only: bool,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = SysResult> + Send + 'static>,
    > {
        alloc::boxed::Box::pin(async move {
            let _ = data_only;
            self.clean_cached();
            Ok(0)
        })
    }
}

impl dyn Inode {
    pub fn access(&self) -> Result<(), SysError> {
        // TODO：补充属主权限检查
        let inner = self.inode_inner();
        inner.update_atime();
        Ok(())
    }

    pub fn modified(&self) -> Result<(), SysError> {
        let inner = self.inode_inner();
        let _ = inner.update_modified_time();
        Ok(())
    }
}

impl_downcast!(sync Inode);

static INODE_NUMBER: AtomicUsize = AtomicUsize::new(0);

fn inode_alloc() -> usize {
    INODE_NUMBER.fetch_add(1, Ordering::Relaxed)
}

/// 取当前墙钟时间并折算成 `TimeSpec`（叠加 realtime 时钟偏移）。
/// 抽出来供 `InodeInner::new` 与各 `update_*time` 复用。
fn wall_clock_now() -> TimeSpec {
    crate::timer::get_current_realtime()
}

bitflags::bitflags! {
    /// Inode 模式位（用于 kstat）
    pub struct InodeMode: u32 {
        /// 类型位掩码。
        const TYPE_MASK = 0o170000;
        /// 命名管道（FIFO）。
        const FIFO  = 0o010000;
        /// 字符设备。
        const CHAR  = 0o020000;
        /// 目录。
        const DIR   = 0o040000;
        /// 块设备。
        const BLOCK = 0o060000;
        /// 普通文件。
        const FILE  = 0o100000;
        /// 符号链接。
        const LINK  = 0o120000;
        /// 套接字。
        const SOCKET = 0o140000;

        /// 执行时设置用户 ID。
        const SET_UID = 0o4000;
        /// 执行时设置组 ID。
        const SET_GID = 0o2000;
        /// 粘滞位。
        const STICKY = 0o1000;
        /// 属主的读/写/执行（搜索）权限。
        const OWNER_MASK = 0o700;
        /// 属主读权限。
        const OWNER_READ = 0o400;
        /// 属主写权限。
        const OWNER_WRITE = 0o200;
        /// 属主执行（搜索）权限。
        const OWNER_EXEC = 0o100;

        /// 同组的读/写/执行（搜索）权限。
        const GROUP_MASK = 0o70;
        /// 同组读权限。
        const GROUP_READ = 0o40;
        /// 同组写权限。
        const GROUP_WRITE = 0o20;
        /// 同组执行（搜索）权限。
        const GROUP_EXEC = 0o10;

        /// 其他用户的读/写/执行（搜索）权限。
        const OTHER_MASK = 0o7;
        /// 其他用户读权限。
        const OTHER_READ = 0o4;
        /// 其他用户写权限。
        const OTHER_WRITE = 0o2;
        /// 其他用户执行（搜索）权限。
        const OTHER_EXEC = 0o1;
    }
}

impl InodeMode {
    /// 提取文件类型位（原属 lwext4 的 ext4 模块，native 化之后收归 vfs）。
    pub fn get_type(self) -> Self {
        self & InodeMode::TYPE_MASK
    }

    pub fn is_dir(&self) -> bool {
        // File-type constants share bits inside S_IFMT.  In particular,
        // S_IFSOCK (0140000) contains the S_IFDIR bit (0040000), so a
        // bitflags `contains` test misclassifies every socket as a directory.
        self.get_type() == InodeMode::DIR
    }

    /// 是否为常规文件。用类型位精确比较(get_type==FILE)而非 contains——因 SOCKET(0o140000)
    /// 含 FILE(0o100000) 位，contains 会误判。[5.3] cgroup IO 限流据此只作用常规文件。
    pub fn is_file(&self) -> bool {
        self.get_type() == InodeMode::FILE
    }

    pub fn is_dir_err(&self) -> Result<(), SysError> {
        match self.is_dir() {
            true => Err(SysError::EISDIR),
            false => Ok(()),
        }
    }

    pub fn is_pipe(&self) -> bool {
        self.get_type() == InodeMode::FIFO
    }

    pub fn is_pipe_err(&self) -> Result<(), SysError> {
        match self.is_pipe() {
            true => Err(SysError::ESPIPE),
            false => Ok(()),
        }
    }

    pub fn is_link(&self) -> bool {
        self.get_type() == InodeMode::LINK
    }

    pub fn is_link_err(&self) -> Result<(), SysError> {
        match self.is_link() {
            true => Err(SysError::EINVAL),
            false => Ok(()),
        }
    }
}
