//! tmpfs：完全寄存于内存的 inode 实现（数据走页缓存，无后备块设备）

use core::{
    cmp,
    sync::atomic::{AtomicUsize, Ordering},
};

use alloc::{
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};

use crate::{
    config::{BLOCK_SIZE, PAGE_SIZE},
    fs::{
        page::{cache::FilePageCache, page::Page},
        vfs::{inode::InodeMode, Inode, InodeInner},
        Kstat, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    sync::mutex::{SpinNoIrqLock, SpinSmpLock},
    syscall::{SysError, SysResult},
};

/// 把一个 InodeInner 的时间戳三元组(atime/mtime/ctime)摊平成六个 statx 用的纳秒/秒字段载体，
/// 供下面两套 Kstat/Xstat 组装器共享，免得各处重复抄一遍 `as _` 转换。
#[derive(Clone, Copy)]
struct TimeTriple {
    a_sec: i64,
    a_nsec: i64,
    m_sec: i64,
    m_nsec: i64,
    c_sec: i64,
    c_nsec: i64,
}

impl TimeTriple {
    fn snapshot(m: &InodeInner) -> Self {
        let (a, mt, c) = (m.atime(), m.mtime(), m.ctime());
        Self {
            a_sec: a.tv_sec as _,
            a_nsec: a.tv_nsec as _,
            m_sec: mt.tv_sec as _,
            m_nsec: mt.tv_nsec as _,
            c_sec: c.tv_sec as _,
            c_nsec: c.tv_nsec as _,
        }
    }
}

/// statx 里 RyOS 真正会回报的那几位，两套 getxattr 共用同一张白名单。
const STATX_REPORTED: XstatMask = XstatMask::from_bits_truncate(
    XstatMask::STATX_BLOCKS.bits
        | XstatMask::STATX_ATIME.bits
        | XstatMask::STATX_CTIME.bits
        | XstatMask::STATX_MTIME.bits
        | XstatMask::STATX_NLINK.bits
        | XstatMask::STATX_MODE.bits
        | XstatMask::STATX_SIZE.bits
        | XstatMask::STATX_INO.bits,
);

/// 组装一个 Kstat：把随设备/块大小变化的少数字段当参数传入，其余“全零 + 时间戳”
/// 由本 helper 统一填好。tmpfs 普通文件与系统文件仅在 uid/gid/blksize/blocks 上有别。
fn build_kstat(m: &InodeInner, uid: u32, gid: u32, blksize: u64, blocks: u64) -> Kstat {
    let t = TimeTriple::snapshot(m);
    Kstat {
        st_dev: 0,
        st_ino: m.ino as u64,
        st_mode: m.mode().bits() as _,
        st_nlink: m.nlink() as u32,
        st_uid: uid,
        st_gid: gid,
        st_rdev: m.rdev(),
        _pad0: 0,
        st_size: m.size() as _,
        _pad1: 0,
        st_blksize: blksize as _,
        st_blocks: blocks as _,
        st_atime_sec: t.a_sec as _,
        st_atime_nsec: t.a_nsec as _,
        st_mtime_sec: t.m_sec as _,
        st_mtime_nsec: t.m_nsec as _,
        st_ctime_sec: t.c_sec as _,
        st_ctime_nsec: t.c_nsec as _,
    }
}

/// 组装一个 Xstat：约定同 build_kstat。reported 已是与白名单求交后的结果。
fn build_xstat(
    m: &InodeInner,
    reported: u32,
    uid: u32,
    gid: u32,
    blksize: u32,
    blocks: u64,
) -> Xstat {
    let t = TimeTriple::snapshot(m);
    let ts = |sec: i64, nsec: i64| StatxTimestamp {
        tv_sec: sec as _,
        tv_nsec: nsec as _,
        _reserved: 0,
    };
    Xstat {
        stx_mask: reported,
        stx_blksize: blksize as _,
        stx_attributes: 0,
        stx_nlink: m.nlink() as u32,
        stx_uid: uid,
        stx_gid: gid,
        stx_mode: m.mode().bits() as _,
        stx_ino: m.ino as u64,
        stx_size: m.size() as _,
        stx_blocks: blocks as _,
        stx_attributes_mask: 0,
        stx_atime: ts(t.a_sec, t.a_nsec),
        stx_btime: ts(0, 0),
        stx_ctime: ts(t.c_sec, t.c_nsec),
        stx_mtime: ts(t.m_sec, t.m_nsec),
        stx_rdev_major: crate::fs::vfs::inode::linux_dev_major(m.rdev()),
        stx_rdev_minor: crate::fs::vfs::inode::linux_dev_minor(m.rdev()),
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

pub struct TmpInode {
    inner: InodeInner,
    cache: Arc<FilePageCache>,
    /// Serialize writes with truncate so cache.end, inode size and partial-page
    /// zeroing form one atomic file-size transition.
    data_resize: SpinSmpLock<()>,
    symlink_path: SpinNoIrqLock<String>,
    quota: Arc<super::superblock::TmpFsQuota>,
    accounted_size: AtomicUsize,
}

unsafe impl Send for TmpInode {}
unsafe impl Sync for TmpInode {}

impl TmpInode {
    /// 新建一个 tmpfs 的 inode
    pub fn new(super_block: Arc<dyn SuperBlock>, mode: InodeMode) -> Arc<Self> {
        Self::new_with_quota(
            super_block,
            mode,
            super::superblock::TmpFsQuota::unlimited(),
        )
    }

    pub fn new_with_quota(
        super_block: Arc<dyn SuperBlock>,
        mode: InodeMode,
        quota: Arc<super::superblock::TmpFsQuota>,
    ) -> Arc<Self> {
        let inner = InodeInner::new(Some(super_block), mode, 0);
        // A directory starts with '.' and its parent's entry, hence two links.
        // Non-directories retain the regular initial count of one.
        if mode.get_type() == InodeMode::DIR {
            inner.set_nlink(2);
        }
        Arc::new(Self {
            inner,
            cache: Arc::new(FilePageCache::new()),
            data_resize: SpinSmpLock::new(()),
            symlink_path: SpinNoIrqLock::new(String::new()),
            quota,
            accounted_size: AtomicUsize::new(0),
        })
    }

    pub fn quota(&self) -> Arc<super::superblock::TmpFsQuota> {
        self.quota.clone()
    }

    fn set_accounted_size(&self, new_size: usize) -> Result<(), SysError> {
        let old_size = self.accounted_size.load(Ordering::Acquire);
        if new_size > old_size {
            if !self.quota.reserve(new_size - old_size) {
                return Err(SysError::ENOSPC);
            }
        } else {
            self.quota.release(old_size - new_size);
        }
        self.accounted_size.store(new_size, Ordering::Release);
        Ok(())
    }

    fn read_bytes(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        let total = buf.len();
        let (mut produced, mut cursor) = (0usize, offset);
        while produced < total {
            let limit = self.cache.end();
            let Some(remain) = limit
                .checked_sub(cursor)
                .filter(|remaining| *remaining != 0)
            else {
                break;
            };
            let aligned = cursor - cursor % PAGE_SIZE;
            let inner_off = cursor - aligned;
            let page = match self.cache.get_or_fill(aligned, |_| {}) {
                Some(page) => page,
                None if produced != 0 => break,
                None => return Err(SysError::ENOMEM as i32),
            };
            let chunk = remain.min(total - produced).min(PAGE_SIZE - inner_off);
            let got = page.read_at(inner_off, &mut buf[produced..produced + chunk]);
            if got == 0 {
                break;
            }
            produced += got;
            cursor += got;
        }
        Ok(produced)
    }

    /// Write with `data_resize` already held.  Range-shifting fallocate modes
    /// use this to keep the entire copy transaction atomic against ordinary
    /// writes and truncate.
    fn write_bytes_locked(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        let requested_end = offset
            .checked_add(buf.len())
            .ok_or(SysError::EFBIG as i32)?;
        let old_size = self.inner.size();
        let reserved_size = old_size.max(requested_end);
        self.set_accounted_size(reserved_size)
            .map_err(|error| error as i32)?;
        let total = buf.len();
        let (mut consumed, mut cursor) = (0usize, offset);
        while consumed < total {
            let inner_off = cursor % PAGE_SIZE;
            let aligned = cursor - inner_off;
            let page = match self.cache.get_or_fill(aligned, |_| {}) {
                Some(page) => page,
                None if consumed != 0 => break,
                None => {
                    self.set_accounted_size(old_size)
                        .expect("shrinking tmpfs quota cannot fail");
                    return Err(SysError::ENOMEM as i32);
                }
            };
            let chunk = (total - consumed).min(PAGE_SIZE - inner_off);
            let put = page.write_at(inner_off, &buf[consumed..consumed + chunk]);
            if put == 0 {
                break;
            }
            page.set_dirty();
            self.cache.update_end(cursor + put);
            self.inner.set_size(self.cache.end());
            cursor += put;
            consumed += put;
        }
        let actual_size = self.inner.size();
        if actual_size < reserved_size {
            self.set_accounted_size(actual_size)
                .expect("shrinking tmpfs quota cannot fail");
        }
        Ok(consumed)
    }

    fn write_bytes(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        let _seal_guard = self
            .inner
            .is_memfd()
            .then(|| self.inner.memfd_seal_gate.lock());
        self.inner
            .check_memfd_write_locked(offset, buf.len())
            .map_err(|error| error as i32)?;
        let _data_guard = self.data_resize.lock();
        self.write_bytes_locked(offset, buf)
    }
}

impl Drop for TmpInode {
    fn drop(&mut self) {
        let accounted = self.accounted_size.swap(0, Ordering::AcqRel);
        self.quota.release(accounted);
    }
}

impl Inode for TmpInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn cache(&self) -> Option<Arc<FilePageCache>> {
        Some(self.cache.clone())
    }

    fn read_page_at(self: Arc<Self>, offset: usize) -> Option<Arc<Page>> {
        // 越过当前文件末尾即视为 EOF，没有可返回的页。
        let bound = self.inner.size();
        match offset < bound {
            false => {
                log::debug!(
                    "[Tmp Inode]: read_page_at: reach EOF, offset: {} size: {}",
                    offset,
                    bound
                );
                None
            }
            true => {
                // tmpfs 的数据全部寄存在页缓存中，无后备块设备。
                // 取不到页通常意味着写入留下了空洞；此时直接给出零页即可。
                // ★ single-flight：缺页即零页(Page::new 自带清零)，故 fill 为 no-op，
                //   避免多核就同一 offset 各自建零页再覆盖式 insert 而互相丢写。
                let store = self.cache().unwrap();
                // ★[优雅 OOM] 帧枯竭返回 None(缺页而非 panic)。
                let page = store.get_or_fill(offset, |_| {})?;
                Some(page)
            }
        }
    }

    fn cache_read_at(self: Arc<Self>, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        self.read_bytes(offset, buf)
    }

    fn cache_write_at(self: Arc<Self>, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        self.write_bytes(offset, buf)
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        self.read_bytes(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        self.write_bytes(offset, buf)
    }

    fn create(&self, _name: &str, mode: InodeMode) -> Result<Arc<dyn Inode>, SysError> {
        // 复用本 inode 的超级块，挂出一个同 fs 的全新 tmpfs inode。
        let sb = self.inode_inner().super_block.clone().unwrap();
        let child = TmpInode::new_with_quota(sb, mode, self.quota());
        if mode.get_type() == InodeMode::DIR {
            self.inner.try_increment_nlink().ok_or(SysError::ENOENT)?;
        }
        Ok(child)
    }

    fn supports_tmpfile(&self) -> bool {
        true
    }

    fn remove(&self, _name: &str, _mode: InodeMode, target: Arc<dyn Inode>) -> Result<usize, i32> {
        let Some(target) = target.downcast_ref::<TmpInode>() else {
            #[cfg(feature = "field_trace")]
            crate::println!("[TMPFS_REMOVE] target is not TmpInode");
            return Err(SysError::EXDEV as i32);
        };
        let parent_sb = self
            .inner
            .super_block
            .as_ref()
            .ok_or(SysError::EXDEV as i32)?;
        let target_sb = target
            .inner
            .super_block
            .as_ref()
            .ok_or(SysError::EXDEV as i32)?;
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[TMPFS_REMOVE] parent_ino={} target_ino={} parent_nlink={} target_nlink={} same_sb={}",
            self.inner.ino,
            target.inner.ino,
            self.inner.nlink(),
            target.inner.nlink(),
            alloc::sync::Arc::ptr_eq(parent_sb, target_sb),
        );
        if !alloc::sync::Arc::ptr_eq(parent_sb, target_sb) {
            return Err(SysError::EXDEV as i32);
        }
        if target.inode_type() == InodeMode::DIR {
            target.inner.clear_nlink();
            self.inner.decrement_nlink();
        } else {
            target.inner.decrement_nlink();
        }
        Ok(0)
    }

    // ★[onsite] tmpfs 是纯内存,无后端存储——rename 的实际目录项迁移由 sys_renameat2 在 dentry 层
    //   通用完成(new_dentry.set_inode(old)+add_child),inode 层只需返回 Ok。默认实现返回 EINVAL,导致
    //   /tmp 上任何 rename 失败(git 写 config.lock→config、锁文件提交都走 rename)。原仅 net_outbound
    //   覆盖;现场赛四题需 tmpfs rename 恒成立,故去门控无条件放行(纯内存迁移无副作用)。
    fn rename(
        &self,
        old_parent: alloc::sync::Arc<dyn crate::fs::vfs::Inode>,
        _old_name: &str,
        new_parent: alloc::sync::Arc<dyn crate::fs::vfs::Inode>,
        _new_name: &str,
        new_inode: Option<alloc::sync::Arc<dyn crate::fs::vfs::Inode>>,
        _noreplace: bool,
    ) -> Result<crate::fs::vfs::RenameOutcome, SysError> {
        let source_sb = self.inner.super_block.as_ref().ok_or(SysError::EXDEV)?;
        for parent in [&old_parent, &new_parent] {
            let parent_sb = parent
                .inode_inner()
                .super_block
                .as_ref()
                .ok_or(SysError::EXDEV)?;
            if !alloc::sync::Arc::ptr_eq(source_sb, parent_sb) {
                return Err(SysError::EXDEV);
            }
        }
        let old_parent_node = old_parent
            .downcast_ref::<TmpInode>()
            .ok_or(SysError::EXDEV)?;
        let new_parent_node = new_parent
            .downcast_ref::<TmpInode>()
            .ok_or(SysError::EXDEV)?;
        if old_parent_node.inner.nlink() == 0 || new_parent_node.inner.nlink() == 0 {
            return Err(SysError::ENOENT);
        }

        let victim_node = if let Some(victim) = new_inode.as_ref() {
            let victim_sb = victim
                .inode_inner()
                .super_block
                .as_ref()
                .ok_or(SysError::EXDEV)?;
            if !alloc::sync::Arc::ptr_eq(source_sb, victim_sb) {
                return Err(SysError::EXDEV);
            }
            Some(victim.downcast_ref::<TmpInode>().ok_or(SysError::EXDEV)?)
        } else {
            None
        };
        if victim_node.is_some_and(|victim| core::ptr::eq(self, victim)) {
            return Ok(crate::fs::vfs::RenameOutcome::Noop);
        }

        let moves_directory = self.inode_type() == InodeMode::DIR;
        let crosses_parent = !alloc::sync::Arc::ptr_eq(&old_parent, &new_parent);
        if moves_directory && crosses_parent {
            // Increment first so the operation has no partial count mutation
            // if the destination parent was concurrently disconnected.
            new_parent_node
                .inner
                .try_increment_nlink()
                .ok_or(SysError::ENOENT)?;
            old_parent_node.inner.decrement_nlink();
        }
        if let Some(victim) = victim_node {
            if victim.inode_type() == InodeMode::DIR {
                victim.inner.clear_nlink();
                new_parent_node.inner.decrement_nlink();
            } else {
                victim.inner.decrement_nlink();
            }
        }
        Ok(crate::fs::vfs::RenameOutcome::Moved)
    }

    fn truncate(&self, size: usize) -> Result<usize, SysError> {
        let _seal_guard = self
            .inner
            .is_memfd()
            .then(|| self.inner.memfd_seal_gate.lock());
        self.inner.check_memfd_resize_locked(size)?;
        let _mmap_truncate_guard = self.cache.lock_mmap_truncate();
        let mut data_guard = self.data_resize.lock();
        let shrinking = size < self.inner.size();
        if shrinking {
            drop(data_guard);
            self.cache.begin_mmap_truncate(size);
            crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, size);
            data_guard = self.data_resize.lock();
        }
        let _data_guard = data_guard;
        let prev_size = self.inner.size();
        self.set_accounted_size(size)?;
        match size.cmp(&prev_size) {
            // 相等：无事可做，直接回报新长度。
            core::cmp::Ordering::Equal => {}
            // Shrink retires pages beyond EOF and zeroes the surviving
            // partial-page suffix, so a later extension cannot expose stale
            // contents.  FilePageCache also updates its authoritative end.
            core::cmp::Ordering::Less => {
                self.cache.truncate(size);
                self.inner.set_size(size);
            }
            // Growing creates a logical zero hole.  Pages are allocated lazily
            // by read/write single-flight; never replace the page containing
            // the old EOF because its valid prefix must survive.
            core::cmp::Ordering::Greater => {
                self.cache.update_end(size);
                self.inner.set_size(size);
            }
        }
        if shrinking {
            self.cache.finish_mmap_truncate();
        }
        Ok(size)
    }

    fn preallocate(&self, offset: usize, len: usize, keep_size: bool) -> crate::syscall::SysResult {
        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        let _seal_guard = self
            .inner
            .is_memfd()
            .then(|| self.inner.memfd_seal_gate.lock());
        if !keep_size && end > self.inner.size() {
            self.inner.check_memfd_resize_locked(end)?;
        }
        let _data_guard = self.data_resize.lock();
        if !keep_size && end > self.inner.size() {
            self.set_accounted_size(end)?;
        }

        // tmpfs has no block allocator beneath the page cache: reserving the
        // range therefore means materializing every page now.  The pages are
        // zero-filled by construction and remain clean until userspace writes
        // them.  On OOM, already reserved pages remain valid just as a
        // partially completed filesystem allocation may remain allocated.
        let first_page = offset / PAGE_SIZE * PAGE_SIZE;
        let last_page =
            end.checked_add(PAGE_SIZE - 1).ok_or(SysError::EFBIG)? / PAGE_SIZE * PAGE_SIZE;
        let mut page_offset = first_page;
        while page_offset < last_page {
            self.cache
                .get_or_fill(page_offset, |_| {})
                .ok_or(SysError::ENOMEM)?;
            page_offset = page_offset.checked_add(PAGE_SIZE).ok_or(SysError::EFBIG)?;
        }
        if !keep_size && end > self.inner.size() {
            self.cache.update_end(end);
            self.inner.set_size(end);
        }
        Ok(0)
    }

    fn punch_hole(&self, offset: usize, len: usize) -> crate::syscall::SysResult {
        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        let _seal_guard = self
            .inner
            .is_memfd()
            .then(|| self.inner.memfd_seal_gate.lock());
        self.inner.check_memfd_data_change_locked()?;
        let _data_guard = self.data_resize.lock();
        self.cache
            .zero_range(offset, end.min(self.inner.size()), true);
        Ok(0)
    }

    fn zero_range(&self, offset: usize, len: usize, keep_size: bool) -> crate::syscall::SysResult {
        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        let old_size = self.inner.size();
        let _seal_guard = self
            .inner
            .is_memfd()
            .then(|| self.inner.memfd_seal_gate.lock());
        self.inner.check_memfd_data_change_locked()?;
        if !keep_size && end > old_size {
            self.inner.check_memfd_resize_locked(end)?;
        }
        let _data_guard = self.data_resize.lock();
        if !keep_size && end > old_size {
            self.set_accounted_size(end)?;
        }
        let visible_end = if keep_size { end.min(old_size) } else { end };
        if visible_end > offset {
            // ZERO_RANGE allocates the covered range; materialize every page
            // before clearing it, preserving the operation's reservation
            // postcondition even when it lies inside an existing sparse hole.
            let first = offset / PAGE_SIZE * PAGE_SIZE;
            let last = visible_end
                .checked_add(PAGE_SIZE - 1)
                .ok_or(SysError::EFBIG)?
                / PAGE_SIZE
                * PAGE_SIZE;
            let mut page_offset = first;
            while page_offset < last {
                self.cache
                    .get_or_fill(page_offset, |_| {})
                    .ok_or(SysError::ENOMEM)?;
                page_offset = page_offset.checked_add(PAGE_SIZE).ok_or(SysError::EFBIG)?;
            }
            self.cache.zero_range(offset, visible_end, false);
        }
        if !keep_size && end > old_size {
            self.cache.update_end(end);
            self.inner.set_size(end);
        }
        Ok(0)
    }

    fn collapse_range(&self, offset: usize, len: usize) -> crate::syscall::SysResult {
        let size = self.inner.size();
        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        if offset % PAGE_SIZE != 0 || len % PAGE_SIZE != 0 || end >= size {
            return Err(SysError::EINVAL);
        }
        let _seal_guard = self
            .inner
            .is_memfd()
            .then(|| self.inner.memfd_seal_gate.lock());
        self.inner.check_memfd_resize_locked(size - len)?;
        self.inner
            .check_memfd_write_locked(offset, size - end)
            .map_err(|error| error)?;
        let _mmap_guard = self.cache.lock_mmap_truncate();
        let new_size = size - len;
        self.cache.begin_mmap_truncate(offset);
        crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, offset);
        let result = (|| {
            let _data_guard = self.data_resize.lock();
            self.cache.collapse_aligned_range(offset, len, new_size);
            self.inner.set_size(new_size);
            self.set_accounted_size(new_size)
                .expect("shrinking tmpfs quota cannot fail");
            Ok(0)
        })();
        self.cache.finish_mmap_truncate();
        result
    }

    fn insert_range(&self, offset: usize, len: usize) -> crate::syscall::SysResult {
        let size = self.inner.size();
        if offset % PAGE_SIZE != 0 || len % PAGE_SIZE != 0 || offset >= size {
            return Err(SysError::EINVAL);
        }
        let new_size = size.checked_add(len).ok_or(SysError::EFBIG)?;
        let _seal_guard = self
            .inner
            .is_memfd()
            .then(|| self.inner.memfd_seal_gate.lock());
        self.inner.check_memfd_resize_locked(new_size)?;
        self.inner
            .check_memfd_write_locked(offset, new_size - offset)
            .map_err(|error| error)?;
        let _mmap_guard = self.cache.lock_mmap_truncate();
        self.cache.begin_mmap_truncate(offset);
        crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, offset);
        let result = {
            let _data_guard = self.data_resize.lock();
            self.set_accounted_size(new_size)?;
            self.cache.insert_aligned_range(offset, len, new_size);
            self.inner.set_size(new_size);
            Ok(0)
        };
        self.cache.finish_mmap_truncate();
        result
    }

    fn getattr(&self) -> Kstat {
        let m = self.inode_inner();
        let blocks = (m.size() / BLOCK_SIZE) as u64;
        // 普通 tmpfs 文件如实回报 uid/gid 与块大小。
        build_kstat(m, m.uid(), m.gid(), BLOCK_SIZE as u64, blocks)
    }

    fn getxattr(&self, mask: crate::fs::XstatMask) -> crate::fs::Xstat {
        // 只回报本 fs 真正支持的那几位。
        let reported = (mask & STATX_REPORTED).bits;
        let m = self.inode_inner();
        let blocks = (m.size() / BLOCK_SIZE) as u64;
        build_xstat(m, reported, m.uid(), m.gid(), BLOCK_SIZE as u32, blocks)
    }

    fn set_xattr(&self, name: &str, value: &[u8], flags: i32) -> SysResult {
        const XATTR_CREATE: i32 = 1;
        const XATTR_REPLACE: i32 = 2;
        if !matches!(name.len(), 1..=255) {
            return Err(SysError::ERANGE);
        }
        if value.len() > 65536 {
            return Err(SysError::E2BIG);
        }
        if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 || flags == (XATTR_CREATE | XATTR_REPLACE) {
            return Err(SysError::EINVAL);
        }
        let mut table = self.inner.xattrs.lock();
        let exists = table.contains_key(name);
        if flags & XATTR_CREATE != 0 && exists {
            return Err(SysError::EEXIST);
        }
        if flags & XATTR_REPLACE != 0 && !exists {
            return Err(SysError::ENODATA);
        }
        table.insert(name.to_string(), value.to_vec());
        self.inner.set_ctime(crate::timer::get_current_realtime());
        Ok(0)
    }

    fn get_xattr(&self, name: &str) -> Result<Vec<u8>, SysError> {
        if !matches!(name.len(), 1..=255) {
            return Err(SysError::ERANGE);
        }
        self.inner
            .xattrs
            .lock()
            .get(name)
            .cloned()
            .ok_or(SysError::ENODATA)
    }

    fn list_xattr(&self) -> Result<Vec<u8>, SysError> {
        let table = self.inner.xattrs.lock();
        let mut out = Vec::new();
        for key in table.keys() {
            out.extend_from_slice(key.as_bytes());
            out.push(0);
        }
        Ok(out)
    }

    fn remove_xattr(&self, name: &str) -> SysResult {
        if !matches!(name.len(), 1..=255) {
            return Err(SysError::ERANGE);
        }
        if self.inner.xattrs.lock().remove(name).is_none() {
            return Err(SysError::ENODATA);
        }
        self.inner.set_ctime(crate::timer::get_current_realtime());
        Ok(0)
    }

    // 由 link_path 对应 inode 的父目录调用
    fn symlink(&self, target_path: &str, _link_path: &str) -> Result<Arc<dyn Inode>, SysError> {
        // 在同一超级块下造一个 LINK 类型的 inode，把目标路径塞进它的 symlink_path。
        let sb = self.inode_inner().super_block.clone().unwrap();
        let node = TmpInode::new_with_quota(sb, InodeMode::LINK, self.quota());
        node.symlink_path.lock().push_str(target_path);
        Ok(node)
    }

    fn readlink(&self) -> Result<String, SysError> {
        assert_eq!(self.inode_type(), InodeMode::LINK);
        Ok(self.symlink_path.lock().to_string())
    }

    fn link(
        &self,
        new_parent: alloc::sync::Arc<dyn crate::fs::vfs::Inode>,
        _new_name: &str,
    ) -> Result<usize, SysError> {
        let source_sb = self.inner.super_block.as_ref().ok_or(SysError::EXDEV)?;
        let parent_sb = new_parent
            .inode_inner()
            .super_block
            .as_ref()
            .ok_or(SysError::EXDEV)?;
        if !alloc::sync::Arc::ptr_eq(source_sb, parent_sb) {
            return Err(SysError::EXDEV);
        }
        // 真正的 link 处理发生在 dentry 层；这里只把 nlink 自增一。
        let m = self.inode_inner();
        if m.nlink() == 0 {
            if !m.try_link_tmpfile() {
                return Err(SysError::ENOENT);
            }
        } else {
            m.try_increment_nlink().ok_or(SysError::ENOENT)?;
        }
        Ok(0)
    }
}

pub trait InodeContent {
    fn serialize(&self) -> String;

    /// Dynamic proc/sys-style files override this to accept a complete textual
    /// value. Ordinary generated files stay read-only.
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    fn writable(&self) -> bool {
        false
    }
}

/// 特殊的系统文件：仅可读
// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/tmpfs/inode.rs
pub struct TmpSysInode {
    inner: InodeInner,
    content: Arc<dyn InodeContent>,
}

unsafe impl Send for TmpSysInode {}
unsafe impl Sync for TmpSysInode {}

impl TmpSysInode {
    pub fn new(mode: InodeMode, content: Arc<dyn InodeContent>) -> Arc<Self> {
        // 初始大小取序列化后内容的字节数；系统文件无超级块。
        let initial_len = content.serialize().len();
        let permissions = InodeMode::OWNER_READ
            | InodeMode::GROUP_READ
            | InodeMode::OTHER_READ
            | if content.writable() {
                InodeMode::OWNER_WRITE
            } else {
                InodeMode::empty()
            };
        Arc::new(Self {
            inner: InodeInner::new(None, mode | permissions, initial_len),
            content,
        })
    }
}

impl Inode for TmpSysInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        // 每次读都按当下内容刷新长度（内容可能动态变化）。
        let snapshot = self.content.serialize();
        let len = snapshot.len();
        self.inner.set_size(len);
        // 起点越过末尾(len.checked_sub 为 None)则什么也读不到。
        let Some(avail) = len.checked_sub(offset) else {
            return Ok(0);
        };
        let n = cmp::min(buf.len(), avail);
        buf[..n].copy_from_slice(&snapshot.as_bytes()[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        let written = self
            .content
            .write_at(offset, buf)
            .map_err(|error| error as i32)?;
        self.inner.set_size(self.content.serialize().len());
        Ok(written)
    }

    fn truncate(&self, size: usize) -> Result<usize, SysError> {
        // Opening a writable sysctl with O_TRUNC must not erase its live
        // value; the following write atomically replaces that value.
        if size == 0 && self.content.writable() {
            Ok(0)
        } else {
            Err(SysError::EINVAL)
        }
    }

    fn getattr(&self) -> Kstat {
        // 取属性前先按内容刷新长度。
        self.inode_inner().set_size(self.content.serialize().len());
        // 系统文件不归属任何用户、也不占块，故 uid/gid/blksize/blocks 全为 0。
        build_kstat(self.inode_inner(), 0, 0, 0, 0)
    }

    fn getxattr(&self, mask: crate::fs::XstatMask) -> crate::fs::Xstat {
        self.inode_inner().set_size(self.content.serialize().len());
        let reported = (mask & STATX_REPORTED).bits;
        build_xstat(self.inode_inner(), reported, 0, 0, 0, 0)
        // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/fs/tmpfs/inode.rs
    }

    fn is_unlinkable(&self) -> Result<(), SysError> {
        Err(SysError::EPERM)
    }

    fn support_splice(&self) -> Result<(), SysError> {
        Err(SysError::EINVAL)
    }
}

// 一个示例性的 inode 内容实现
pub struct EmptyFile;

impl InodeContent for EmptyFile {
    fn serialize(&self) -> String {
        "".to_string()
    }
}
