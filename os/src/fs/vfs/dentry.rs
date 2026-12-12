//! 虚拟文件系统的目录项（dentry）实现

use core::{
    default,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicU8, Ordering},
};

use crate::{
    fs::{
        vfs::{dentry, inode::InodeMode},
        AtFlags, OpenFlags,
    },
    sync::mutex::{SpinNoIrqLock, SpinSmpRwLock},
    syscall::{at_helper1, SysError},
    task::task::TaskBlock,
};

use super::{superblock, File, Inode, SuperBlock};

use alloc::{
    boxed::Box,
    collections::btree_map::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use log::{info, warn};

/// Rename commits touch two parent maps plus DCACHE.  Writers are already
/// serialized by the syscall-level rename lock; this sequence lets lock-free
/// path readers retry if they overlap the short multi-object publication.
static RENAME_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub struct RenameCommitGuard;

impl Drop for RenameCommitGuard {
    fn drop(&mut self) {
        let previous = RENAME_SEQUENCE.fetch_add(1, Ordering::Release);
        debug_assert_eq!(previous & 1, 1);
    }
}

pub fn begin_rename_commit() -> RenameCommitGuard {
    let previous = RENAME_SEQUENCE.fetch_add(1, Ordering::AcqRel);
    debug_assert_eq!(previous & 1, 0);
    RenameCommitGuard
}

#[inline]
pub fn rename_read_begin() -> u64 {
    loop {
        let sequence = RENAME_SEQUENCE.load(Ordering::Acquire);
        if sequence & 1 == 0 {
            return sequence;
        }
        core::hint::spin_loop();
    }
}

#[inline]
pub fn rename_read_valid(sequence: u64) -> bool {
    RENAME_SEQUENCE.load(Ordering::Acquire) == sequence
}

/// Confirm that `target` is the object currently connected through every
/// parent child slot to the globally visible root.  Retained cwd/dirfd objects
/// can legitimately keep an unlinked or mount-covered tree alive, and those
/// hidden dentries may have the same textual `path()` as visible objects; they
/// must never satisfy a global path-cache lookup.
pub fn is_reachable_from_root(target: &Arc<dyn Dentry>) -> bool {
    let mut cursor = target.clone();
    for _ in 0..4096 {
        let Some(parent) = cursor.parent() else {
            return cached_root_dentry().is_some_and(|root| Arc::ptr_eq(&root, &cursor));
        };
        let name = cursor.name();
        if !parent
            .get_child(&name)
            .is_some_and(|child| Arc::ptr_eq(&child, &cursor))
        {
            return false;
        }
        cursor = parent;
    }
    false
}

/// 目录项的核心数据结构
pub struct DentryLocation {
    pub name: String,
    pub parent: Option<Weak<dyn Dentry>>,
}

pub struct DentryInner {
    /// Name and parent form one namespace location and must change atomically
    /// during d_move/rename.  Keeping them under one lock also lets existing
    /// cwd and directory-fd references follow the moved dentry itself.
    pub location: SpinNoIrqLock<DentryLocation>,
    /// 当前目录项关联到的 inode
    pub inode: SpinNoIrqLock<Option<Arc<dyn Inode>>>,
    /// 子目录项集合
    /// 当一个文件系统被挂载到另一个文件系统之下时，
    /// 仅凭 inode 无法定位到子项，
    /// 因此必须单独维护 children 字段
    /// Per-directory namespace index.  Path walks vastly outnumber namespace
    /// mutations during a parallel build; a read/write lock lets unrelated
    /// readers of the same hot directory proceed together while create,
    /// unlink, and rename still publish atomically under the write side.
    pub children: SpinSmpRwLock<BTreeMap<String, Arc<dyn Dentry>>>,
    /// 当前状态
    /// Lookup state is read for every path component but changes only while a
    /// namespace writer publishes or disconnects an entry.  Keeping it in an
    /// atomic byte avoids an interrupt-masking spin lock on every pathname
    /// step; Release/Acquire also publishes the inode/children initialized
    /// before USED becomes visible.
    pub state: AtomicU8,
    /// Whether this object still has a name in its parent's namespace.
    /// Keep this separate from NEGATIVE: an unlinked cwd/open directory fd
    /// must retain its inode and support relative operations, while getcwd
    /// must report that no pathname currently reaches it.
    pub disconnected: AtomicBool,
    /// 某些磁盘文件系统（当前为 native ext4）已把该目录的权威
    /// dirent 快照完整发布到 children。命中后，后续不存在名字的查找
    /// 可直接判负，不再反复重扫整个磁盘目录。
    pub children_snapshot_loaded: AtomicBool,
}

impl DentryInner {
    /// 构造一个尚未使用的目录项：其中不含任何子项
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Self {
        Self {
            location: SpinNoIrqLock::new(DentryLocation {
                name: name.to_string(),
                parent: parent.as_ref().map(Arc::downgrade),
            }),
            inode: SpinNoIrqLock::new(None),
            children: SpinSmpRwLock::new(BTreeMap::new()),
            state: AtomicU8::new(DentryState::UNUSED as u8),
            disconnected: AtomicBool::new(false),
            children_snapshot_loaded: AtomicBool::new(false),
        }
    }
}

/// 所有文件系统都需要实现的目录项接口
pub trait Dentry: Send + Sync {
    /// 取得内部的目录项数据
    fn dentry_inner(&self) -> &DentryInner;
    /// 创建一个本类型的新目录项
    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry>;
    /// 把所指向的 inode 当作 File 打开
    fn open(self: Arc<Self>, _flags: OpenFlags) -> Option<Arc<dyn File>> {
        None
    }
    /// 获取所指向的 inode
    fn inode(&self) -> Option<Arc<dyn Inode>> {
        self.dentry_inner().inode.lock().as_ref().map(Arc::clone)
    }
    /// 设置所指向的 inode
    fn set_inode(&self, inode: Arc<dyn Inode>) {
        log::debug!("dentry: {} set inode", self.path());
        let inner = self.dentry_inner();
        if inner.inode.lock().is_some() {
            warn!("[Dentry] trying to replace inode with {:?}", self.name());
        }
        inner.inode.lock().replace(inode);
        inner
            .state
            .store(DentryState::USED as u8, Ordering::Release);
    }
    /// 清空 inode，此后该目录项不再关联任何 inode
    fn clear_inode(&self) {
        log::debug!("dentry: {} clear inode", self.path());
        self.dentry_inner().inode.lock().take();
        self.set_state(DentryState::NEGATIVE);
    }
    /// 便捷地拿到父目录项
    fn parent(&self) -> Option<Arc<dyn Dentry>> {
        self.dentry_inner()
            .location
            .lock()
            .parent
            .as_ref()?
            .upgrade()
    }
    /// 取得全部子目录项
    fn children(&self) -> BTreeMap<String, Arc<dyn Dentry>> {
        self.dentry_inner().children.rlock().clone()
    }
    /// 按名字取得单个子目录项
    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        self.dentry_inner().children.rlock().get(name).cloned()
    }
    /// Whether this dentry has published a complete, authoritative directory
    /// snapshot into `children`.  Memory-only/dynamic filesystems keep the
    /// conservative default: a miss may still require their backend lookup.
    fn children_snapshot_complete(&self) -> bool {
        false
    }
    /// Return a bounded, name-ordered window from a complete `children`
    /// snapshot.  This is intentionally windowed: getdents64 must not clone an
    /// ever-growing directory (or all entries before f_pos) on every call.
    fn ordered_children_window(&self, skip: usize, limit: usize) -> Vec<(String, Arc<dyn Dentry>)> {
        self.dentry_inner()
            .children
            .rlock()
            .iter()
            .filter(|(name, _)| !matches!(name.as_str(), "." | ".."))
            .skip(skip)
            .take(limit)
            .map(|(name, child)| (name.clone(), child.clone()))
            .collect()
    }
    /// 添加一个子目录项
    fn add_child(&self, child: Arc<dyn Dentry>) {
        self.dentry_inner()
            .children
            .wlock()
            .insert(child.name(), child);
    }
    /// 移除一个子目录项
    fn remove_child(&self, name: &str) {
        self.dentry_inner().children.wlock().remove(name);
    }
    /// 便捷地拿到名字
    fn name(&self) -> String {
        self.dentry_inner().location.lock().name.clone()
    }
    /// Atomically change this dentry's namespace location.  Its inode and
    /// children stay on the same object, so directory contents/open handles are
    /// preserved across rename.
    fn move_to(&self, name: &str, parent: Arc<dyn Dentry>) {
        let mut location = self.dentry_inner().location.lock();
        location.name.clear();
        location.name.push_str(name);
        location.parent = Some(Arc::downgrade(&parent));
        self.dentry_inner()
            .disconnected
            .store(false, Ordering::Release);
    }
    /// Mark that this dentry no longer has a live namespace alias without
    /// invalidating the inode held by open descriptions/cwd/dirfds.
    fn disconnect(&self) {
        self.dentry_inner()
            .disconnected
            .store(true, Ordering::Release);
    }
    fn is_disconnected(&self) -> bool {
        self.dentry_inner().disconnected.load(Ordering::Acquire)
    }
    /// 读取当前状态
    fn state(&self) -> DentryState {
        match self.dentry_inner().state.load(Ordering::Acquire) {
            value if value == DentryState::USED as u8 => DentryState::USED,
            value if value == DentryState::UNUSED as u8 => DentryState::UNUSED,
            value if value == DentryState::NEGATIVE as u8 => DentryState::NEGATIVE,
            _ => unreachable!("invalid dentry state"),
        }
    }
    /// 写入当前状态
    fn set_state(&self, state: DentryState) {
        self.dentry_inner()
            .state
            .store(state as u8, Ordering::Release);
    }
    /// 判断是否为否定（negative）目录项
    fn is_negative(&self) -> bool {
        self.dentry_inner().state.load(Ordering::Acquire) == DentryState::NEGATIVE as u8
    }
    /// 计算并返回该目录项的绝对路径
    fn path(&self) -> String {
        // Snapshot the location once so a concurrent d_move cannot combine an
        // old parent with a new name (or vice versa).
        let (name, parent) = {
            let location = self.dentry_inner().location.lock();
            (location.name.clone(), location.parent.clone())
        };
        // 无父项即为根
        let Some(par) = parent.and_then(|weak| weak.upgrade()) else {
            return String::from("/");
        };
        let base = par.path();
        // 根之下不再叠加分隔符，其余层级以 '/' 衔接
        match base.as_str() {
            "/" => base + &name,
            _ => base + "/" + &name,
        }
    }
    /// 加载全部子目录项，
    /// 也可用于刷新已有信息；
    /// 因为磁盘上的文件系统目录项在未经 inode 查询前并不知道有哪些子项，
    /// 这里约定只有目录类型的目录项才会调用该方法，
    /// 调用过程中会顺带写入 DCACHE
    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        Err(SysError::ENOTDIR)
    }
    /// 创建一个与自身类型相同的否定子目录项；
    /// 若自身是目录，则返回错误
    /// ★[onsite·防崩机] 默认返 ENOENT 而非 todo!() —— procfs/devfs 等未覆写此方法的伪 fs,
    ///   路径walk到其下不存在的段时会调到这里;原 todo!() 直接 panic 整机(W7 让 /proc 可遍历后,
    ///   任何 stat("/proc/xxx-不存在") 都会踩)。返 ENOENT = 语义正确的"路径不存在",不崩内核。
    fn new_neg_dentry(self: Arc<Self>, _name: &str) -> Result<Arc<dyn Dentry>, SysError> {
        Err(SysError::ENOENT)
    }
}

impl dyn Dentry {
    /// 依据给定路径查找目录项：
    /// 先在 dcache 中查询，
    /// 未命中则从当前目录项出发进行搜索；
    /// 命中非 NEGATIVE 目录项返回 Some，NEGATIVE 返回 None；非法路径返回 Err(SysError)
    pub fn find(self: &Arc<Self>, path: &str) -> Result<Option<Arc<dyn Dentry>>, SysError> {
        loop {
            let sequence = rename_read_begin();
            let result = self.find_once(path);
            if rename_read_valid(sequence) {
                return result;
            }
        }
    }

    fn find_once(self: &Arc<Self>, path: &str) -> Result<Option<Arc<dyn Dentry>>, SysError> {
        // `children` is the authoritative namespace index and mount/rename
        // publication updates that tree atomically.  Walking it directly is
        // both the shortest and the safest lookup path.  The former global
        // DCACHE fast path first allocated a component Vec, joined/formatted
        // two Strings, took the globally shared reader counter, and then
        // `is_reachable_from_root` walked every parent/child edge again before
        // accepting a hit.  Thus a "cache hit" still paid a full path walk,
        // plus heap and global-cacheline contention on every open/stat/exec.
        // It also normalized `..` separately from the authoritative walk,
        // which could give the speculative key different component semantics.
        // Stream the components once; `walk_with_depth` already handles
        // empty/`.`/`..`, symlinks, complete-directory misses, and mounts.
        let relative = path.trim_start_matches("/");
        if relative.is_empty() {
            return Ok(Some(self.clone()));
        }

        let mut symlink_depth = 0usize;
        let resolved = self.clone().walk_with_depth(relative, &mut symlink_depth)?;
        if resolved.state() == DentryState::NEGATIVE || resolved.is_disconnected() {
            info!("[DENTRY] invalid path! {}", resolved.path());
            Ok(None)
        } else {
            Ok(Some(resolved.clone()))
        }
    }

    /// 按给定的相对路径（例如 a/b/c）逐级行走并查找目录项，
    /// 沿途构建目录项树；
    /// 从当前目录项开始递归地往下走，
    /// 一旦找到目标或抵达不存在的路径即返回；
    /// 命中时返回 USED 目录项，
    /// 未命中时返回 NEGATIVE 目录项
    pub fn walk(self: Arc<Self>, path: &str) -> Result<Arc<dyn Dentry>, SysError> {
        loop {
            let sequence = rename_read_begin();
            let mut depth = 0usize;
            let result = self.clone().walk_with_depth(path, &mut depth);
            if rename_read_valid(sequence) {
                return result;
            }
        }
    }

    fn walk_with_depth(
        self: Arc<Self>,
        path: &str,
        symlink_depth: &mut usize,
    ) -> Result<Arc<dyn Dentry>, SysError> {
        let mut cursor = self.clone();
        // 字符串 a/b/c -> 切片向量 [a, b, c]，途中略过空段与单点
        // Stream path components directly.  The previous Vec<&str> existed
        // only to detect the final component, imposing a heap allocation on
        // every open/stat/access/exec walk.  Peekable preserves that decision
        // without materializing the component list.
        let mut segments = path
            .split('/')
            .filter(|piece| !piece.is_empty() && *piece != ".")
            .peekable();

        // 逐段下行：每段先把 cursor 收敛到一个真正的目录，再据段名前进
        while let Some(seg) = segments.next() {
            let is_last = segments.peek().is_none();

            // 当前节点若是符号链接则反复解引用，直到落在目录上；
            // 否定项或缺失 inode 即 ENOENT，普通文件则 ENOTDIR
            loop {
                if cursor.is_negative() {
                    return Err(SysError::ENOENT);
                }
                let kind = cursor.inode().ok_or(SysError::ENOENT)?.inode_type();
                if kind.contains(InodeMode::LINK) {
                    cursor = Self::resolve_walk_symlink(cursor.clone(), symlink_depth)?;
                    continue;
                }
                if !kind.contains(InodeMode::DIR) {
                    return Err(SysError::ENOTDIR);
                }
                break;
            }

            if seg == ".." {
                // 回退到父项；已是根（无父）则原地不动
                cursor = cursor.parent().unwrap_or_else(|| cursor.clone());
            } else if let Some(child) = cursor.get_child(seg) {
                // children 中直接命中
                cursor = child;
            } else {
                // A complete disk snapshot makes `children` authoritative.
                // In particular, repeated O_CREAT misses in one large build
                // directory must not call load_child_dentry(), whose legacy
                // fast return clones the whole child map (O(n^2) overall).
                if !cursor.children_snapshot_complete() {
                    cursor.clone().load_child_dentry()?;
                }
                match cursor.get_child(seg) {
                    Some(child) => cursor = child,
                    // 确实不存在：尾段建否定项返回(交调用方短暂持有,O_CREAT 用它落 inode)。
                    // ★[DCACHE 泄漏根治·F2] 前因——否定项曾按 path 写回全局 DCACHE 且【无任何删除路径】:
                    //   每个被摸过一次的不存在路径永久滞留一套 dentry(name+path String+ArcInner+树节点
                    //   ≈546B)。lmbench lat_fs 校准轮文件名单调递增,FS 提速后几十秒触达 40 万唯一路径,
                    //   实测 DCACHE 402,778 项吃掉 218MB → 4096B 分配枯竭整机 OOM(LA 单核 HP 崩溃根因;
                    //   修复前 FS 慢 10 倍、校准规模小 10 倍,同一泄漏仅 ~20MB 而长期隐身)。
                    //   后果——否定项不再进 DCACHE:find() 的负命中快路径退化为 walk 重解析(children
                    //   为权威缓存,正确性不变);配合 unlink/rename 的 DCACHE 清除(F1),正项亦有界。
                    //   注意否定项类型须与父项一致
                    None if is_last => {
                        let neg = cursor.new_neg_dentry(seg)?;
                        return Ok(neg);
                    }
                    None => return Err(SysError::ENOENT),
                }
            }

            if cursor.is_negative() && !is_last {
                return Err(SysError::ENOENT);
            }
        }

        Ok(cursor.clone())
    }

    fn resolve_walk_symlink(
        link_dentry: Arc<dyn Dentry>,
        symlink_depth: &mut usize,
    ) -> Result<Arc<dyn Dentry>, SysError> {
        const MAX_SYMLINK_DEPTH: usize = 40;
        // 每解一层链接计一次数，越过上限即判为环
        *symlink_depth += 1;
        if *symlink_depth > MAX_SYMLINK_DEPTH {
            return Err(SysError::ELOOP);
        }

        // 取根目录项：命中发布一次的根缓存，避开 DCACHE 读者计数 RMW
        let root = || -> Result<Arc<dyn Dentry>, SysError> {
            cached_root_dentry().ok_or(SysError::ENOENT)
        };

        let link_inode = link_dentry.inode().ok_or(SysError::ENOENT)?;
        if let Some(target) = link_inode.magic_link_target() {
            return Ok(target);
        }

        // 读出链接目标；绝对路径从根起步，相对路径从链接所在目录起步（无父则退回根）
        let target = link_inode.readlink()?;
        let base = if target.starts_with('/') {
            root()?
        } else {
            link_dentry.parent().map_or_else(root, Ok)?
        };
        base.walk_with_depth(&target, symlink_depth)
    }

    /// 沿着符号链接不断跳转，直到抵达第一个非链接的 Inode 或达到最大深度；
    /// 需要在运行时进行转换
    pub fn follow(
        self: Arc<Self>,
        _task: Arc<TaskBlock>,
        _dirfd: isize,
        flags: AtFlags,
    ) -> Result<Arc<dyn Dentry>, SysError> {
        loop {
            let sequence = rename_read_begin();
            let result = self.clone().follow_once(flags);
            if rename_read_valid(sequence) {
                return result;
            }
        }
    }

    fn follow_once(self: Arc<Self>, flags: AtFlags) -> Result<Arc<dyn Dentry>, SysError> {
        log::debug!("before follow, path {}", self.path());
        let mut cursor = self.clone();

        // NOFOLLOW 直接交还原目录项，不展开任何链接
        if flags.contains(AtFlags::AT_SYMLINK_NOFOLLOW) {
            return Ok(cursor);
        }

        let mut link_count = 0usize;
        // 持续解链直到落在非链接节点；否定项立即原样返回
        loop {
            if cursor.state() == DentryState::NEGATIVE {
                log::debug!("reach a neg path {}, return", cursor.path());
                return Ok(cursor);
            }

            let kind = cursor.inode().ok_or(SysError::ENOENT)?.inode_type();
            if !kind.contains(InodeMode::LINK) {
                return Ok(cursor);
            }
            cursor = Self::resolve_walk_symlink(cursor.clone(), &mut link_count)?;
        }
    }
}

#[repr(u8)]
#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
/// 目录项状态
pub enum DentryState {
    #[default]
    /// USED：路径有效
    USED,
    /// UNUSED：通常是初始状态
    UNUSED,
    /// NEGATIVE：路径无效
    NEGATIVE,
}

#[allow(unused)]
/// dcache：用于加速目录项查找的目录项缓存；
/// 打开文件时需把对应目录项加入缓存，
/// 关闭文件时需把它从缓存中删除；
/// 所有 USED 或 NEGATIVE 状态的目录项都应在缓存中；
/// 键为目录项的绝对路径，
/// 值为目录项本身
// ★ 多核优化：全局目录项缓存换读写自旋锁。路径解析（open/stat/access/walk）的命中查找极频繁
//   且只读，走读锁可多核并行；只有 insert（建/挂载/加载子项）走写锁独占。这是 VFS 头号串行点
//   的直接缓解。单核下 SpinSmpRwLock 退化为 SpinNoIrqRwLock，与原互斥语义等价、零回归。
pub static DCACHE: SpinSmpRwLock<BTreeMap<String, Arc<dyn Dentry>>> =
    SpinSmpRwLock::new(BTreeMap::new());

/// Publish-once cache of the VFS root ("/") dentry.
///
/// Every open/stat/exec/symlink resolution starts from the root, and the code
/// previously fetched it with `DCACHE.rlock().get("/")` on each of those.
/// `rlock()` is NOT a pure read: it does a `compare_exchange` to take the
/// shared reader count and a `fetch_sub` to release it (two RMWs on one global
/// word), so the busiest cacheline in the kernel ping-ponged across all cores
/// on every path lookup.  The root dentry is installed exactly once during boot
/// fs init (`fs::init` -> root `mount("/", None, ..)`, the only writer of the
/// "/" key before any user task runs) and is not replaced under the target
/// workloads, so we publish it once behind a single atomic pointer.  Hot
/// readers then pay one Acquire load plus the (unavoidable) Arc strong-count
/// bump and never touch the DCACHE reader counter again.
///
/// Correctness relies on `DCACHE["/"]` being immutable after boot: the
/// mount/umount syscalls reject overmounting an existing superblock and the
/// benched workloads never remount the tree root.  If root replacement is ever
/// supported this slot must be invalidated (store null under the same
/// namespace-commit window that rewrites the "/" key).
static ROOT_DENTRY_CACHE: AtomicPtr<Arc<dyn Dentry>> = AtomicPtr::new(core::ptr::null_mut());

/// Return the cached root dentry, filling the slot from DCACHE on first use.
/// Yields `None` only before the root filesystem has been mounted.
#[inline]
fn cached_root_dentry() -> Option<Arc<dyn Dentry>> {
    let cached = ROOT_DENTRY_CACHE.load(Ordering::Acquire);
    if !cached.is_null() {
        // SAFETY: a non-null slot always points at the leaked, never-freed,
        // never-mutated `Box<Arc<dyn Dentry>>` published below, so the
        // reference stays valid for the remaining lifetime of the kernel.
        return Some(unsafe { (*cached).clone() });
    }
    // Cold path (until the first fill): DCACHE remains the sole source of truth.
    // Try to become the publisher; a loser frees its box and adopts the winner.
    let root = DCACHE.rlock().get("/").map(Arc::clone)?;
    let candidate = Box::into_raw(Box::new(root.clone()));
    match ROOT_DENTRY_CACHE.compare_exchange(
        core::ptr::null_mut(),
        candidate,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => Some(root),
        Err(winner) => {
            // SAFETY: `candidate` never became visible to any other core, so
            // reclaiming it is sound; `winner` is a live, published box.
            drop(unsafe { Box::from_raw(candidate) });
            Some(unsafe { (*winner).clone() })
        }
    }
}

/// 辅助函数：以绝对路径从根开始搜索，
/// 返回目标目录项（可能是否定的）；
/// 先在 dcache 中查询，
/// 未找到则从根目录搜索
pub fn global_find_dentry(path: &str) -> Result<Arc<dyn Dentry>, SysError> {
    log::debug!("global find dentry: {}", path);
    // 命中发布一次的根缓存，避开 DCACHE 读者计数 RMW，随即行走
    let root = cached_root_dentry().expect("VFS root not mounted");
    root.walk(path)
}

/// 辅助函数：在创建新 inode 时尝试更新 DCACHE
pub fn global_update_dentry(path: &str, inode: Arc<dyn Inode>) -> Result<(), SysError> {
    if let Some(entry) = DCACHE.rlock().get(path) {
        entry.set_inode(inode);
    }
    Ok(())
}

pub fn global_update_path(path: &str, dentry: Arc<dyn Dentry>) {
    DCACHE.wlock().insert(path.to_string(), dentry);
    // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/fs/vfs/dentry.rs
}
