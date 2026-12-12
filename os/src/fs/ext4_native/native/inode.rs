//! Ext4NativeInode — 实现 VFS Inode trait 的纯 Rust ext4 inode（彻底重写）
//!
//! ★ 重写文件系统 Phase F3+F4: 全 trait 方法正确语义 + per-inode 锁 + Drop 回写。
//!
//! 不可替代性（前因）:
//!   旧实现 link 语义搞反（把源文件本身当目录 find_entry，busybox 全失败）；
//!   unlink/rename 空操作；无 Drop（cache_write_at 脏页永不回写→数据丢失）；
//!   每次 lookup 新建 inode（同 inode 多实例，per-inode 锁失效）。
//!   本重写:
//!   - 所有元数据方法语义正确（link 在新父目录加项；unlink 删目录项+释放；
//!     rename 真移动；create 初始化目录 `./..`）。
//!   - per-inode SpinSmpLock 保护磁盘 inode 读写；lookup 经 inode_cache 复用实例。
//!   - Drop: flush FilePageCache 脏页到磁盘（数据不丢）。
//!   - 所有 I/O 经 BlockCache。
//!   - 元数据操作持 GroupBitmapLock[group] + per-inode 锁（无独立 DirLock），保证 SMP 正确。

extern crate alloc;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};

use crate::fs::page::{
    cache::FilePageCache,
    page::{Page, PAGE_SIZE},
};
use crate::fs::vfs::inode::InodeMode;
use crate::fs::vfs::{Inode, InodeInner, RenameOutcome};
use crate::fs::{Kstat, StatxTimestamp, Xstat, XstatMask};
use crate::sync::mutex::SpinSmpLock;
use crate::syscall::{SysError, SysResult};

use super::group_desc::Ext4GroupDescriptor;
use super::inode_table::Ext4InodeDisk;
use super::superblock::Ext4SuperBlock;

/// ext4 的传统 inode 秒字段使用 Unix epoch，而不是启动单调时间。
///
/// Cargo 的 build-script `output` 可能合法地保持零字节；这类文件创建后没有
/// write 来二次更新 mtime，因此创建入口本身必须写入正确墙钟。
#[inline]
fn ext4_wall_time_sec() -> u32 {
    u32::try_from(crate::timer::get_current_realtime().tv_sec)
        .expect("ext4 wall-clock seconds exceed the supported u32 epoch")
}
use super::{bitmap, directory, extent};
// [2026-07-26 删·A5] struct NamespaceTxn 已删(双端一起删,不留半死结构)。

const EXTENT_STATE_UNKNOWN: u8 = 0;
const EXTENT_STATE_CANONICAL: u8 = 1;
const EXTENT_STATE_LEGACY: u8 = 2;

/// ★ per-inode 锁的 inode 实例。
/// 同一 inode 号通过 Ext4FileSystem::get_inode 复用同一实例（同锁同 FilePageCache）。
pub struct Ext4NativeInode {
    inner: InodeInner,
    inode_number: u32,
    /// per-inode 锁: 保护磁盘 inode 元数据的读-改-写
    disk_inode: SpinSmpLock<Ext4InodeDisk>,
    /// Serializes the on-disk EA block transaction with the published VFS
    /// xattr table.  It is distinct from data_resize_lock: xattrs never touch
    /// the file extent tree.
    xattr_busy: core::sync::atomic::AtomicBool,
    xattr_fault: core::sync::atomic::AtomicBool,
    xattr_unsupported: core::sync::atomic::AtomicBool,
    /// Serializes page-cache writes/flushes with truncate's extent + page-cache
    /// transition.  Async writers prefill without this lock, then reacquire the
    /// current cache pages under it before publishing any data.
    data_resize_lock: SpinSmpLock<()>,
    /// Seqlock-style generation for lockless extent/data reads.  Truncate makes
    /// it odd before pruning/freeing and even after the new inode view is
    /// published; a reader retries rather than following a freed child block.
    data_version: core::sync::atomic::AtomicU64,
    /// One-time runtime classification of the complete extent graph.
    /// CANONICAL authorizes predecessor-only/binary lookup; LEGACY authorizes
    /// only the compatibility full-tree walk until the first writer rebuilds
    /// the tree under the resize/version/mutation locks.
    extent_state: core::sync::atomic::AtomicU8,
    /// Sticky structural read fault.  FilePageCache fill callbacks cannot return
    /// errors, so they zero the buffer via `read_data` and publish this flag;
    /// cache readers then return EIO instead of treating a partial fill as data.
    read_fault: core::sync::atomic::AtomicBool,
    cache: Arc<FilePageCache>,
    /// Enroll in process-wide registries only once this cache is useful.
    reclaim_registered: core::sync::atomic::AtomicBool,
    writeback_registered: core::sync::atomic::AtomicBool,
    fs: Arc<super::Ext4FileSystem>,
    /// 完整路径（用于调试）
    path: SpinSmpLock<String>,
    /// ★ POSIX unlink-while-open：unlink 使 nlink=0 时置位。表示"目录项已删、但 inode/数据块的真正
    ///   回收推迟到本 inode 最后一个引用(最后一个 open fd)Drop 时"。绝不在 unlink 当场释放,否则正在
    ///   读写该文件的 fd 会失效(iozone -t 删 DUMMY 时 worker 仍 open → read 失败 → worker 退出 → 屏障挂)。
    orphan: core::sync::atomic::AtomicBool,
    // [2026-07-26 删·A5] namespace_txns 字段已随 NamespaceTxn 整套删除。
}

struct ExtentMutationVersion<'a> {
    version: &'a core::sync::atomic::AtomicU64,
    odd: u64,
}

struct XattrTransaction<'a>(&'a core::sync::atomic::AtomicBool);

impl Drop for XattrTransaction<'_> {
    fn drop(&mut self) {
        self.0.store(false, core::sync::atomic::Ordering::Release);
    }
}

impl<'a> ExtentMutationVersion<'a> {
    fn begin(version: &'a core::sync::atomic::AtomicU64) -> Self {
        use core::sync::atomic::Ordering;
        let previous = version.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            previous & 1,
            0,
            "extent mutation escaped data_resize_lock serialization"
        );
        Self {
            version,
            odd: previous.wrapping_add(1),
        }
    }

    fn stable(&self) -> bool {
        self.version.load(core::sync::atomic::Ordering::Acquire) == self.odd
    }
}

impl Drop for ExtentMutationVersion<'_> {
    fn drop(&mut self) {
        self.version
            .fetch_add(1, core::sync::atomic::Ordering::Release);
    }
}

impl Ext4NativeInode {
    /// 创建一个 inode 实例（从磁盘读入）。由 Ext4FileSystem::get_inode 调用以保证唯一性。
    pub fn new(fs: Arc<super::Ext4FileSystem>, inode_num: u32, path: &str) -> Arc<Self> {
        let gd = fs.snapshot_group_of_inode(inode_num);
        let disk_inode = Ext4InodeDisk::read(
            &*fs.block_device,
            &fs.superblock,
            core::slice::from_ref(&gd),
            inode_num,
            &fs.block_cache,
        );

        let raw_mode = disk_inode.i_mode;
        let mode = InodeMode::from_bits_truncate(raw_mode as u32);
        let inner = InodeInner::new(None, mode, disk_inode.size() as usize);
        if mode.intersects(InodeMode::CHAR | InodeMode::BLOCK) {
            // ext4 stores the legacy 8:8 encoding in i_block[0] when it fits,
            // otherwise Linux's 12:20 encoding in i_block[1].  Publish the
            // canonical userspace dev_t through the common VFS metadata.
            let encoded = if disk_inode.i_block[0] != 0 {
                disk_inode.i_block[0]
            } else {
                disk_inode.i_block[1]
            };
            let major = (encoded >> 8) & 0x0fff;
            let minor = (encoded & 0x00ff) | ((encoded >> 12) & 0x000f_ff00);
            inner.set_rdev(crate::fs::vfs::inode::linux_makedev(major, minor));
        }
        inner.set_nlink(disk_inode.nlink() as usize);
        // ★[onsite·元数据·中央修复A] 从磁盘 inode 播种 uid/gid/时间到 inner,使 inner 成为元数据
        //   权威源(getattr/getxattr 读 inner)。原仅播种 mode/size/nlink → chown 后 stat 读回 0、
        //   ls -l 时间恒错。mode 已由上方 InodeInner::new 播种;nlink 由 link/unlink 维护磁盘侧。
        inner.set_uid(disk_inode.uid());
        inner.set_gid(disk_inode.gid());
        inner.set_atime(crate::timer::ffi::TimeSpec {
            tv_sec: disk_inode.i_atime as usize,
            tv_nsec: 0,
        });
        inner.set_mtime(crate::timer::ffi::TimeSpec {
            tv_sec: disk_inode.i_mtime as usize,
            tv_nsec: 0,
        });
        inner.set_ctime(crate::timer::ffi::TimeSpec {
            tv_sec: disk_inode.i_ctime as usize,
            tv_nsec: 0,
        });

        let xattrs = super::xattr::load(&fs, inode_num, &disk_inode);
        let xattr_fault = xattrs.is_err();
        let xattr_unsupported = matches!(&xattrs, Err(SysError::EOPNOTSUPP));
        if let Ok(xattrs) = xattrs {
            inner.xattrs.lock().extend(xattrs);
        }
        let cache = Arc::new(FilePageCache::new());
        Arc::new(Self {
            inner,
            inode_number: inode_num,
            disk_inode: SpinSmpLock::new(disk_inode),
            xattr_busy: core::sync::atomic::AtomicBool::new(false),
            xattr_fault: core::sync::atomic::AtomicBool::new(xattr_fault),
            xattr_unsupported: core::sync::atomic::AtomicBool::new(xattr_unsupported),
            data_resize_lock: SpinSmpLock::new(()),
            data_version: core::sync::atomic::AtomicU64::new(0),
            extent_state: core::sync::atomic::AtomicU8::new(EXTENT_STATE_UNKNOWN),
            read_fault: core::sync::atomic::AtomicBool::new(false),
            cache,
            reclaim_registered: core::sync::atomic::AtomicBool::new(false),
            writeback_registered: core::sync::atomic::AtomicBool::new(false),
            fs,
            path: SpinSmpLock::new(String::from(path)),
            orphan: core::sync::atomic::AtomicBool::new(false),
        })
    }

    #[inline]
    fn ensure_reclaim_registered(&self) {
        use core::sync::atomic::Ordering;
        if self
            .reclaim_registered
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            crate::fs::page::reclaim::PAGE_RECLAIM.register(Arc::downgrade(&self.cache));
        }
    }

    /// Xattr persistence may perform synchronous block I/O.  A plain atomic
    /// transaction gate keeps interrupts enabled across that I/O, unlike the
    /// filesystem's metadata spin locks, while still serializing writers and
    /// readers of this inode's EA block.
    fn begin_xattr_transaction(&self) -> XattrTransaction<'_> {
        while self
            .xattr_busy
            .compare_exchange_weak(
                false,
                true,
                core::sync::atomic::Ordering::Acquire,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
        {
            core::hint::spin_loop();
        }
        XattrTransaction(&self.xattr_busy)
    }

    fn check_xattr_ready(&self) -> Result<(), SysError> {
        if !self.xattr_fault.load(core::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        if self
            .xattr_unsupported
            .load(core::sync::atomic::Ordering::Acquire)
        {
            Err(SysError::EOPNOTSUPP)
        } else {
            Err(SysError::EIO)
        }
    }

    #[inline]
    fn ensure_writeback_registered(self: &Arc<Self>) {
        use core::sync::atomic::Ordering;
        self.ensure_reclaim_registered();
        if self
            .writeback_registered
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let inode: Arc<dyn Inode> = self.clone();
            crate::fs::page::register_writeback_inode(inode);
        }
    }

    fn add_group_sync_metadata(
        &self,
        group: usize,
        exact: &mut BTreeSet<u64>,
    ) -> Result<(), SysError> {
        let gd = self.fs.snapshot_group(group).ok_or(SysError::EIO)?;
        exact.insert(gd.block_bitmap_block());
        exact.insert(gd.inode_bitmap_block());
        exact.insert(super::group_desc::group_desc_block(
            &self.fs.superblock,
            group,
        ));
        Ok(())
    }

    fn append_inode_sync_layout(
        &self,
        inode: &Ext4NativeInode,
        exact: &mut BTreeSet<u64>,
        ranges: &mut Vec<(u64, u64)>,
    ) -> Result<(), SysError> {
        use core::sync::atomic::Ordering;
        if !Arc::ptr_eq(&self.fs, &inode.fs) {
            return Err(SysError::EXDEV);
        }
        let version = inode.data_version.load(Ordering::Acquire);
        if version & 1 != 0 {
            return Err(SysError::EIO);
        }
        let disk = Ext4InodeDisk::clone(&*inode.disk_inode.lock());
        let stable = || inode.data_version.load(Ordering::Acquire) == version;
        let layout = extent::collect_sync_layout(
            &*self.fs.block_device,
            &disk,
            &self.fs.superblock,
            &self.fs.block_cache,
            &stable,
        )
        .map_err(|_| SysError::EIO)?;
        exact.extend(layout.exact_blocks);
        ranges.extend(layout.data_ranges);
        let gd = self.fs.snapshot_group_of_inode(inode.inode_number);
        exact.insert(inode_table::inode_table_block(
            &self.fs.superblock,
            &gd,
            inode.inode_number,
        ));
        if !stable() {
            return Err(SysError::EIO);
        }
        Ok(())
    }
    // [2026-07-26 删·A5] record_namespace_transaction(生产者)已删。

    // [2026-07-26 删·A5] capture_sync_cutoff_locked 已删(fsync cutoff 消费链)。

    // [2026-07-26 删·A5] capture_sync_cutoff 已删。

    // [2026-07-26 删·A5] sync_inode 已删:sys_fsync/fdatasync 已是 no-op 桩,本函数零调用。

    /// Return one coherent disk-inode snapshot and its explicit lookup mode.
    /// Holding `disk_inode` across UNKNOWN validation serializes all first
    /// classifiers, so each runtime inode performs the complete graph walk at
    /// most once without introducing a fourth "validating" state.
    fn extent_snapshot(
        &self,
        version: u64,
    ) -> Result<(Ext4InodeDisk, extent::ExtentLookupMode), i32> {
        use core::sync::atomic::Ordering;

        let stable = || self.data_version.load(Ordering::Acquire) == version;
        if version & 1 != 0 || !stable() {
            return Err(SysError::EIO as i32);
        }
        let disk = self.disk_inode.lock();
        if !stable() {
            return Err(SysError::EIO as i32);
        }
        let mode = match self.extent_state.load(Ordering::Acquire) {
            EXTENT_STATE_CANONICAL => extent::ExtentLookupMode::Fast,
            EXTENT_STATE_LEGACY => extent::ExtentLookupMode::Legacy,
            EXTENT_STATE_UNKNOWN => {
                let canonical = extent::extent_tree_is_canonical(
                    &*self.fs.block_device,
                    &disk,
                    &self.fs.superblock,
                    &self.fs.block_cache,
                    &stable,
                )
                .map_err(|_| SysError::EIO as i32)?;
                if !stable() {
                    return Err(SysError::EIO as i32);
                }
                let (state, mode) = if canonical {
                    (EXTENT_STATE_CANONICAL, extent::ExtentLookupMode::Fast)
                } else {
                    (EXTENT_STATE_LEGACY, extent::ExtentLookupMode::Legacy)
                };
                match self.extent_state.compare_exchange(
                    EXTENT_STATE_UNKNOWN,
                    state,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => mode,
                    Err(EXTENT_STATE_CANONICAL) => extent::ExtentLookupMode::Fast,
                    Err(EXTENT_STATE_LEGACY) => extent::ExtentLookupMode::Legacy,
                    Err(other) => panic!("invalid runtime extent state {other}"),
                }
            }
            other => panic!("invalid runtime extent state {other}"),
        };
        Ok((Ext4InodeDisk::clone(&*disk), mode))
    }

    /// The ordered extent writer is legal only for canonical trees.  A legacy
    /// inode is repacked once before its first mutation while readers are
    /// excluded by the odd generation.  Failed preparation restores every new
    /// allocation and deliberately leaves the state LEGACY.
    ///
    /// The caller holds `data_resize_lock`.
    fn ensure_canonical_extent_writer(&self) -> Result<(), i32> {
        use core::sync::atomic::Ordering;

        let version = self.data_version.load(Ordering::Acquire);
        assert_eq!(
            version & 1,
            0,
            "extent writer entered with odd data generation"
        );
        let (snapshot, mode) = self.extent_snapshot(version)?;
        if mode == extent::ExtentLookupMode::Fast && snapshot.has_extents() {
            return Ok(());
        }

        let group = self.fs.superblock.inode_group(self.inode_number);
        let _group_guard = self.fs.lock_group(group).ok_or(SysError::EIO as i32)?;
        let mut disk = self.disk_inode.lock();
        let initialize_empty = !disk.has_extents();
        match self.extent_state.load(Ordering::Acquire) {
            EXTENT_STATE_CANONICAL if !initialize_empty => return Ok(()),
            EXTENT_STATE_CANONICAL => {}
            EXTENT_STATE_LEGACY => {
                assert!(
                    !initialize_empty,
                    "blockless inode cannot have a legacy extent state"
                );
            }
            EXTENT_STATE_UNKNOWN => {
                panic!("extent state regressed to unknown under writer locks")
            }
            other => panic!("invalid runtime extent state {other}"),
        }

        let previous = self.data_version.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            previous & 1,
            0,
            "concurrent extent mutation escaped data_resize_lock"
        );
        let odd_version = previous.wrapping_add(1);
        let stable = || self.data_version.load(Ordering::Acquire) == odd_version;
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        let rebuilt = if initialize_empty {
            let before = Ext4InodeDisk::clone(&*disk);
            let result = extent::initialize_empty_extent_tree(&mut disk).and_then(|()| {
                if stable() {
                    Ok(())
                } else {
                    Err(extent::ExtentError::Corrupt)
                }
            });
            if result.is_ok() {
                inode_table::write_inode(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    core::slice::from_ref(&gd),
                    self.inode_number,
                    &disk,
                    &self.fs.block_cache,
                );
            } else {
                *disk = before;
            }
            result
        } else {
            match extent::prepare_canonical_extent_tree(
                &*self.fs.block_device,
                &disk,
                &self.fs.superblock,
                &*self.fs,
                &self.fs.block_cache,
                &stable,
            ) {
                Ok(mut transaction) if stable() => {
                    transaction.publish(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        &mut disk,
                        &self.fs.block_cache,
                    );
                    inode_table::write_inode(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        core::slice::from_ref(&gd),
                        self.inode_number,
                        &disk,
                        &self.fs.block_cache,
                    );
                    transaction.commit_cleanup(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        &*self.fs,
                        &self.fs.block_cache,
                    );
                    Ok(())
                }
                Ok(transaction) => {
                    transaction.abort(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        &*self.fs,
                        &self.fs.block_cache,
                    );
                    Err(extent::ExtentError::Corrupt)
                }
                Err(error) => Err(error),
            }
        };
        if rebuilt.is_ok() {
            self.extent_state
                .store(EXTENT_STATE_CANONICAL, Ordering::Release);
        }
        drop(disk);
        self.data_version.fetch_add(1, Ordering::Release);
        rebuilt.map_err(|error| match error {
            extent::ExtentError::NoSpace => SysError::ENOSPC as i32,
            extent::ExtentError::Corrupt => SysError::EIO as i32,
        })
    }

    /// Add one entry while the caller holds this directory's
    /// `data_resize_lock` followed by its group lock.  Existing-block updates
    /// touch only a data block.  Growth additionally holds `disk_inode`, makes
    /// `data_version` odd, publishes the initialized data block and canonical
    /// extent update, persists size/root, then restores an even generation.
    fn add_directory_entry_locked(
        &self,
        name: &str,
        target_inode: u32,
        file_type: u8,
    ) -> Result<(), SysError> {
        use core::sync::atomic::Ordering;

        assert_eq!(
            self.extent_state.load(Ordering::Acquire),
            EXTENT_STATE_CANONICAL,
            "directory writer entered without canonical extent state"
        );
        let version = self.data_version.load(Ordering::Acquire);
        assert_eq!(
            version & 1,
            0,
            "directory writer entered with odd data generation"
        );
        let stable = || self.data_version.load(Ordering::Acquire) == version;
        let mut disk = self.disk_inode.lock();
        let inserted = directory::try_add_entry_existing(
            &*self.fs.block_device,
            &self.fs.superblock,
            self.inode_number,
            &disk,
            name,
            target_inode,
            file_type,
            &self.fs.block_cache,
            &stable,
            extent::ExtentLookupMode::Fast,
        )
        .map_err(|_| SysError::EIO)?;
        if inserted {
            return Ok(());
        }

        let block_size = self.fs.superblock.block_size();
        if block_size == 0 {
            return Err(SysError::EIO);
        }
        let dir_size = disk.size() as usize;
        let blocks = if dir_size == 0 {
            0
        } else {
            dir_size.checked_add(block_size - 1).ok_or(SysError::EIO)? / block_size
        };
        let new_logical = u32::try_from(blocks).map_err(|_| SysError::EFBIG)?;
        let new_size = (new_logical as usize + 1)
            .checked_mul(block_size)
            .ok_or(SysError::EIO)?;
        let entry_block = directory::make_entry_block(
            &self.fs.superblock,
            self.inode_number,
            disk.i_generation,
            name,
            target_inode,
            file_type,
        )
        .map_err(|_| SysError::EIO)?;
        let initial_block = entry_block.clone();

        let previous = self.data_version.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            previous & 1,
            0,
            "directory extent growth escaped data_resize_lock"
        );
        let odd_version = previous.wrapping_add(1);
        let odd_stable = || self.data_version.load(Ordering::Acquire) == odd_version;
        let ensured = extent::ensure_block_mapped(
            &*self.fs.block_device,
            &mut disk,
            &self.fs.superblock,
            &*self.fs,
            new_logical,
            &self.fs.block_cache,
            None,
            Some(initial_block),
            false,
            &odd_stable,
            extent::ExtentLookupMode::Fast,
        );
        let physical = match ensured {
            Ok(physical) => physical,
            Err(error) => {
                drop(disk);
                self.data_version.fetch_add(1, Ordering::Release);
                return Err(match error {
                    extent::ExtentError::NoSpace => SysError::ENOSPC,
                    extent::ExtentError::Corrupt => SysError::EIO,
                });
            }
        };
        // `ensure_block_mapped` returns an already mapped beyond-EOF block
        // without consuming initial_contents.  Overwrite it explicitly so both
        // allocation and reuse publish the exact same initialized directory
        // block before i_size exposes it.
        self.fs
            .block_cache
            .store_block(&*self.fs.block_device, physical, entry_block);
        disk.i_size_lo = new_size as u32;
        disk.i_size_hi = (new_size >> 32) as u32;
        let now = ext4_wall_time_sec();
        disk.i_mtime = now;
        disk.i_ctime = now;
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        self.inner.set_size(new_size);
        self.extent_state
            .store(EXTENT_STATE_CANONICAL, Ordering::Release);
        drop(disk);
        self.data_version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn adjust_directory_nlink(&self, delta: isize) {
        if delta == 0 {
            return;
        }
        let mut disk = self.disk_inode.lock();
        disk.i_links_count = if delta > 0 {
            disk.i_links_count.saturating_add(delta as u16)
        } else {
            disk.i_links_count.saturating_sub((-delta) as u16)
        };
        let now = ext4_wall_time_sec();
        disk.i_ctime = now;
        disk.i_mtime = now;
        self.inner.set_nlink(disk.i_links_count as usize);
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
    }

    /// Roll back an inode that was allocated but never published in a parent
    /// directory.  Such an inode is not in inode_cache, so ordinary orphan Drop
    /// cannot reclaim it for us.
    fn release_unpublished_inode(&self, inode_num: u32, disk: &mut Ext4InodeDisk) {
        extent::free_all_extents(
            &*self.fs.block_device,
            disk,
            &self.fs.superblock,
            &*self.fs,
            &self.fs.block_cache,
        );
        bitmap::free_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            &*self.fs,
            &self.fs.block_cache,
            inode_num,
        );
    }

    fn namespace_live(&self) -> bool {
        !self.orphan.load(core::sync::atomic::Ordering::Acquire)
            && self.disk_inode.lock().i_links_count != 0
    }

    /// One authoritative directory scan for dentry population.  The caller
    /// holds `inode_inner().namespace`, so create/unlink/rename cannot change
    /// the dirents between this snapshot and child publication.
    pub(crate) fn read_dir_snapshot(&self) -> Vec<(String, u32, u8)> {
        self.fs.read_dir(self.inode_number)
    }

    /// Resolve a dirent's already-snapshotted inode number without rescanning
    /// the parent directory.  `get_inode` preserves the one-Arc-per-inode lock
    /// and page-cache invariant, including hard-linked names.
    pub(crate) fn inode_from_dirent(
        &self,
        inode_number: u32,
        diagnostic_path: &str,
    ) -> Arc<dyn Inode> {
        self.fs.clone().get_inode(inode_number, diagnostic_path) as Arc<dyn Inode>
    }

    /// One physical read attempt against a single extent-tree generation.
    fn read_data_once(&self, offset: usize, buf: &mut [u8], version: u64) -> Result<usize, i32> {
        use core::sync::atomic::Ordering;

        let stable = || self.data_version.load(Ordering::Acquire) == version;
        let block_size = self.fs.superblock.block_size();
        // One coherent inode snapshot supplies both EOF and the extent root.
        // UNKNOWN additionally performs the inode's sole complete tree
        // validation while this same snapshot is protected.
        let (disk_snap, lookup_mode) = self.extent_snapshot(version)?;
        let file_size = disk_snap.size() as usize;

        if offset >= file_size {
            return Ok(0);
        }
        let max_read = core::cmp::min(buf.len(), file_size - offset);
        let mut read_total = 0;
        let mut current_offset = offset;

        // ★[读提速] 复用一个块缓冲（仅头/尾非整块对齐时用）；整块对齐直读进目标 buf，免每块从块缓存 clone 4KB。
        let mut scratch: alloc::vec::Vec<u8> = alloc::vec::Vec::new();

        while read_total < max_read {
            let logical_index = current_offset / block_size;
            if logical_index > u32::MAX as usize {
                return Err(SysError::EIO as i32);
            }
            let logical_block = logical_index as u32;
            let in_block_offset = current_offset % block_size;
            let chunk_size = core::cmp::min(block_size - in_block_offset, max_read - read_total);

            let mapping = match extent::map_block_stable(
                &*self.fs.block_device,
                &disk_snap,
                &self.fs.superblock,
                logical_block,
                &self.fs.block_cache,
                &stable,
                lookup_mode,
            ) {
                Ok(mapping) => mapping,
                Err(error) => {
                    log::error!(
                        "[ext4-read] extent map failed ino={} off={} lb={} size={} ver={} error={:?}",
                        self.inode_number,
                        current_offset,
                        logical_block,
                        file_size,
                        version,
                        error,
                    );
                    return Err(SysError::EIO as i32);
                }
            };
            if let Some(extent::ExtentMapping::Initialized(phys_block)) = mapping {
                if !stable()
                    || phys_block < self.fs.superblock.first_data_block as u64
                    || phys_block >= self.fs.superblock.blocks_count
                {
                    log::error!(
                        "[ext4-read] invalid mapping ino={} off={} lb={} phys={} blocks={} stable={}",
                        self.inode_number,
                        current_offset,
                        logical_block,
                        phys_block,
                        self.fs.superblock.blocks_count,
                        stable(),
                    );
                    return Err(SysError::EIO as i32);
                }
                if in_block_offset == 0 && chunk_size == block_size {
                    // 整块对齐 → 直接读进目标 buf，零中间缓冲、零 clone（iozone 页填充热路径）。
                    self.fs.block_cache.read_file_block_into(
                        &*self.fs.block_device,
                        phys_block,
                        &mut buf[read_total..read_total + block_size],
                    );
                    if !stable() {
                        return Err(SysError::EIO as i32);
                    }
                    read_total += block_size;
                } else {
                    // 头/尾非整块 → 读进复用 scratch，再拷所需子区间。
                    if scratch.len() != block_size {
                        scratch.resize(block_size, 0);
                    }
                    self.fs.block_cache.read_file_block_into(
                        &*self.fs.block_device,
                        phys_block,
                        &mut scratch,
                    );
                    if !stable() {
                        return Err(SysError::EIO as i32);
                    }
                    let copy_end = core::cmp::min(in_block_offset + chunk_size, block_size);
                    let n = copy_end - in_block_offset;
                    buf[read_total..read_total + n]
                        .copy_from_slice(&scratch[in_block_offset..copy_end]);
                    read_total += n;
                }
            } else {
                // Holes and unwritten extents are both logical zeros.  In the
                // unwritten case never issue data I/O to the owned physical
                // range: its preallocation contents are not file data yet.
                for i in 0..chunk_size {
                    if read_total + i < buf.len() {
                        buf[read_total + i] = 0;
                    }
                }
                read_total += chunk_size;
            }
            current_offset += chunk_size;
        }
        Ok(read_total)
    }

    /// `read_data_once` 的任务级异步版。extent 树寻址仍使用同一个
    /// `data_version` 快照，唯一差异是数据块 miss 会 await 请求拥有型 VirtIO
    /// future，让出运行核去执行其他 rustc/cargo 任务。不持 inode、extent
    /// 或块缓存锁跨 await。
    async fn read_data_once_async(
        &self,
        offset: usize,
        buf: &mut [u8],
        version: u64,
    ) -> Result<usize, i32> {
        use core::sync::atomic::Ordering;

        let stable = || self.data_version.load(Ordering::Acquire) == version;
        let block_size = self.fs.superblock.block_size();
        let (disk_snap, lookup_mode) = self.extent_snapshot(version)?;
        let file_size = disk_snap.size() as usize;
        if offset >= file_size {
            return Ok(0);
        }
        let max_read = core::cmp::min(buf.len(), file_size - offset);
        let mut read_total = 0;
        let mut current_offset = offset;
        let mut scratch = alloc::vec::Vec::new();

        while read_total < max_read {
            let logical_index = current_offset / block_size;
            if logical_index > u32::MAX as usize {
                return Err(SysError::EIO as i32);
            }
            let logical_block = logical_index as u32;
            let in_block_offset = current_offset % block_size;
            let chunk_size = core::cmp::min(block_size - in_block_offset, max_read - read_total);

            // extent 外部节点通常已在专用元数据 BlockCache 中；寻址不
            // 持有返回引用，因此完成后才进入可让出的数据 I/O。
            let mapping = match extent::map_block_stable(
                &*self.fs.block_device,
                &disk_snap,
                &self.fs.superblock,
                logical_block,
                &self.fs.block_cache,
                &stable,
                lookup_mode,
            ) {
                Ok(mapping) => mapping,
                Err(error) => {
                    log::error!(
                        "[ext4-read-async] extent map failed ino={} off={} lb={} size={} ver={} error={:?}",
                        self.inode_number,
                        current_offset,
                        logical_block,
                        file_size,
                        version,
                        error,
                    );
                    return Err(SysError::EIO as i32);
                }
            };

            if let Some(extent::ExtentMapping::Initialized(phys_block)) = mapping {
                if !stable()
                    || phys_block < self.fs.superblock.first_data_block as u64
                    || phys_block >= self.fs.superblock.blocks_count
                {
                    return Err(SysError::EIO as i32);
                }
                if in_block_offset == 0 && chunk_size == block_size {
                    self.fs
                        .block_cache
                        .read_file_block_into_async(
                            &*self.fs.block_device,
                            phys_block,
                            &mut buf[read_total..read_total + block_size],
                        )
                        .await;
                    if !stable() {
                        return Err(SysError::EIO as i32);
                    }
                    read_total += block_size;
                } else {
                    if scratch.len() != block_size {
                        scratch.resize(block_size, 0);
                    }
                    self.fs
                        .block_cache
                        .read_file_block_into_async(
                            &*self.fs.block_device,
                            phys_block,
                            &mut scratch,
                        )
                        .await;
                    if !stable() {
                        return Err(SysError::EIO as i32);
                    }
                    let copy_end = core::cmp::min(in_block_offset + chunk_size, block_size);
                    let n = copy_end - in_block_offset;
                    buf[read_total..read_total + n]
                        .copy_from_slice(&scratch[in_block_offset..copy_end]);
                    read_total += n;
                }
            } else {
                buf[read_total..read_total + chunk_size].fill(0);
                read_total += chunk_size;
            }
            current_offset += chunk_size;
        }
        Ok(read_total)
    }

    /// 读取文件数据到 buf（经 BlockCache + extent map，命中不碰设备锁）。
    ///
    /// External extent nodes cannot be pinned by cloning `disk_inode`.  A
    /// concurrent shrink may otherwise free/reallocate a leaf or data block
    /// while this reader follows the old pointer.  Accept the copied bytes only
    /// if truncate's generation stayed at the same even value throughout.
    fn read_data(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        use core::sync::atomic::Ordering;

        if self.read_fault.load(Ordering::Acquire) {
            buf.fill(0);
            return Err(SysError::EIO as i32);
        }
        loop {
            let version = self.data_version.load(Ordering::Acquire);
            if version & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let result = self.read_data_once(offset, buf, version);
            core::sync::atomic::fence(Ordering::Acquire);
            if self.data_version.load(Ordering::Acquire) == version {
                if result.is_err() {
                    buf.fill(0);
                    self.read_fault.store(true, Ordering::Release);
                }
                return result;
            }
            // A retry after shrink may have a shorter EOF; clear bytes that the
            // next attempt will no longer overwrite before a page is published.
            buf.fill(0);
        }
    }

    /// 对称于 `read_data`的 async 代际校验：若 truncate/写扩展在 await
    /// 期间改变了 extent，丢弃本次快照并从全零缓冲重试，不发布混合
    /// 两个世代的页。
    async fn read_data_async(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        use core::sync::atomic::Ordering;

        if self.read_fault.load(Ordering::Acquire) {
            buf.fill(0);
            return Err(SysError::EIO as i32);
        }
        loop {
            let version = self.data_version.load(Ordering::Acquire);
            if version & 1 != 0 {
                crate::utils::async_utils::yield_now().await;
                continue;
            }
            let result = self.read_data_once_async(offset, buf, version).await;
            core::sync::atomic::fence(Ordering::Acquire);
            if self.data_version.load(Ordering::Acquire) == version {
                if result.is_err() {
                    buf.fill(0);
                    self.read_fault.store(true, Ordering::Release);
                }
                return result;
            }
            buf.fill(0);
        }
    }

    /// ★ flush 本 inode 的 FilePageCache 脏页到磁盘（Drop / clean_cached 调用）。
    /// FilePageCache::flush 内部对每个 dirty page 调 inode.write_at 回写。
    fn flush_dirty_pages(&self) -> usize {
        let _data_guard = self.data_resize_lock.lock();
        // 用一个 self 的 Arc 给 FilePageCache::flush（它需要 Arc<dyn Inode>）
        // 这里通过 clone weak 引用提升为 Arc。由于 Ext4NativeInode 总在 Arc 中，
        // 我们利用 FilePageCache::flush(self_arc) 的标准接口。
        // 注意: 避免在 Drop 中循环，flush 内部调 write_at 走 read-modify-write 落盘。
        // 简化: 直接遍历 pages 手动回写 dirty 页。
        let dirty_offsets = self.cache.snapshot_all_dirty();
        let flushed = dirty_offsets.len();
        // ★[onsite·git] 末页只回写到真实 EOF：原实现整页(4096)回写,write_at 只增 i_size →
        //   把 26B 的 git loose object 撑成 4096B(尾部 NUL)→ git 解压后 "garbage at end of loose
        //   object" → commit 失败。按 inner.size() 截断,整页仍写满、末页只写有效字节。
        let file_size = self.inner.size();
        for (offset, page, generation) in dirty_offsets {
            // 回写到块缓存（经 extent map + BlockCache 写回，标脏后由逐出回写落盘）；末页按 EOF 截断
            let valid = file_size.saturating_sub(offset).min(PAGE_SIZE);
            if valid == 0 {
                page.set_clean_if_generation(generation);
                continue;
            }
            let page_slice = page.get_slice::<u8>();
            if matches!(
                self.write_data_locked(offset, &page_slice[..valid]),
                Ok(written) if written == valid
            ) {
                page.set_clean_if_generation(generation);
            }
        }
        flushed // ★ 返回实际回写页数(kswapd 按页预算用)
    }

    /// Complete page-cache harvesting for an fsync/fdatasync cutoff.  The
    /// result describes this exact captured generation: a page left dirty may
    /// merely have been modified after the cutoff, so callers must never infer
    /// failure by rescanning dirty bits after the write.
    fn flush_dirty_pages_durable(&self) -> Result<usize, SysError> {
        let _data_guard = self.data_resize_lock.lock();
        let dirty_offsets = self.cache.snapshot_all_dirty();
        let attempted = dirty_offsets.len();
        let file_size = self.inner.size();
        for (offset, page, generation) in dirty_offsets {
            let valid = file_size.saturating_sub(offset).min(PAGE_SIZE);
            if valid == 0 {
                page.set_clean_if_generation(generation);
                continue;
            }
            let page_slice = page.get_slice::<u8>();
            match self.write_data_locked(offset, &page_slice[..valid]) {
                Ok(written) if written == valid => {
                    // Failure to clean here means a later writer advanced the
                    // page generation.  The captured bytes did reach
                    // BlockCache, so that newer dirtiness is not an fsync error.
                    page.set_clean_if_generation(generation);
                }
                Ok(_) | Err(_) => return Err(SysError::EIO),
            }
        }
        Ok(attempted)
    }

    /// Bounded background writeback.  Snapshot allocation happens before the
    /// page-map lock and at most 32 pages are retained, so neither allocator
    /// contention nor one huge rustc artifact can turn the writeback task into
    /// an unbounded synchronous critical section.  Count attempted pages even
    /// when an individual write fails; otherwise one bad page can consume the
    /// whole scheduling slice through immediate retries.
    fn flush_dirty_pages_budget(&self, budget: usize) -> usize {
        let limit = budget.min(32);
        if limit == 0 {
            return 0;
        }
        let mut dirty_offsets: Vec<(usize, Arc<Page>, usize)> = Vec::with_capacity(limit);
        {
            let pages_map = self.cache.get_pages();
            let pages = pages_map.rlock();
            dirty_offsets.extend(
                pages
                    .iter()
                    .filter(|(_, page)| page.is_dirty())
                    .take(limit)
                    .map(|(&offset, page)| (offset, page.clone(), page.dirty_generation())),
            );
        }
        let attempted = dirty_offsets.len();
        if attempted == 0 {
            return 0;
        }

        // Serialize truncate/extent mutation only around this bounded batch.
        // Writers racing after the snapshot are protected by the per-page
        // generation check and remain dirty for a later pass.
        let _data_guard = self.data_resize_lock.lock();
        let file_size = self.inner.size();
        for (offset, page, generation) in dirty_offsets {
            let valid = file_size.saturating_sub(offset).min(PAGE_SIZE);
            if valid == 0 {
                page.set_clean_if_generation(generation);
                continue;
            }
            let page_slice = page.get_slice::<u8>();
            if matches!(
                self.write_data_locked(offset, &page_slice[..valid]),
                Ok(written) if written == valid
            ) {
                page.set_clean_if_generation(generation);
            }
        }
        attempted
    }

    /// Cached write body.  The caller holds `data_resize_lock`, so the page
    /// updates, write-through extent update, in-memory size, and truncate are a
    /// single per-inode order.  `get_or_fill` is deliberately repeated after an
    /// async prefill: truncate may have removed or tail-zeroed the prefetched
    /// page before this writer won the lock.
    fn cache_write_locked(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
            return Err(SysError::EIO as i32);
        }
        // Allocate/map/write first.  `write_at` returns a committed prefix when
        // a later block fails; only that prefix may become visible in the page
        // cache or contribute to cache.end/inner.size.
        let committed = self.write_data_locked(offset, buf)?;
        let cache = self.cache.clone();
        let mut total_write = 0;
        let mut current_offset = offset;

        while total_write < committed {
            let page_offset = current_offset / PAGE_SIZE * PAGE_SIZE;
            let in_page_offset = current_offset % PAGE_SIZE;
            let write_size = core::cmp::min(PAGE_SIZE - in_page_offset, committed - total_write);
            let source = &buf[total_write..total_write + write_size];
            let full_page = in_page_offset == 0 && write_size == PAGE_SIZE;
            let filled = cache.get_or_fill_with_status(page_offset, |page_buf| {
                if full_page {
                    // `write_data_locked` already committed this exact full
                    // page.  Fill from the caller once instead of mapping and
                    // copying the same BlockCache block back into a fresh page.
                    page_buf.copy_from_slice(source);
                } else {
                    // The BlockCache image already includes this partial
                    // update, so the resulting page needs no second overlay.
                    let _ = self.read_data(page_offset, page_buf);
                }
            });
            // ★[优雅 OOM] 帧枯竭时数据已经 write-through 落盘，放弃填充页缓存即可(后续读会从
            // BlockCache 重新读回)，不必让整次写失败；停止而非 panic，返回已提交字节数。
            let (page, filled_here) = match filled {
                Some(v) => v,
                None => break,
            };
            if !filled_here {
                page.write_at(in_page_offset, source);
            }
            page.set_dirty();
            cache.update_end(page_offset + in_page_offset + write_size);
            // Data is already write-through in BlockCache.  Retain dirty only
            // while a shared mapping can modify this page behind that path.
            // The double owner check closes the PTE-install race without a
            // per-write Vec allocation or Arc clone/drop.
            if page.frame.get_owners() == 1 {
                page.set_clean();
                if page.frame.get_owners() > 1 {
                    page.set_dirty();
                }
            }
            total_write += write_size;
            current_offset += write_size;
        }
        Ok(committed)
    }

    /// Create a child inode.  `known_absent` is valid only for the VFS path
    /// which holds this directory's namespace lock and has rechecked its
    /// authoritative ext4 dentry snapshot.  Direct/backend callers retain the
    /// on-disk duplicate-name scan.
    fn create_impl(
        &self,
        name: &str,
        mode: InodeMode,
        known_absent: bool,
    ) -> Result<Arc<dyn Inode>, SysError> {
        if name.is_empty() {
            return Err(SysError::ENOENT);
        }
        if name.len() > 255 {
            return Err(SysError::ENAMETOOLONG);
        }
        let is_dir = mode.contains(InodeMode::DIR);
        // Allocate the still-invisible inode first.  Bitmap allocation has its
        // own group-descriptor/block-cache serialization; delaying the parent
        // group lock avoids the old global group-0 create bottleneck.
        let new_inode_num = bitmap::alloc_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            &*self.fs,
            &self.fs.block_cache,
        )
        .ok_or(SysError::ENOSPC)?;

        let now = ext4_wall_time_sec();
        let mut new_disk = Ext4InodeDisk::empty(self.fs.superblock.inode_size());
        new_disk.inode_number = new_inode_num;
        new_disk.i_mode = mode.bits() as u16;
        new_disk.i_atime = now;
        new_disk.i_ctime = now;
        new_disk.i_mtime = now;
        new_disk.i_links_count = if is_dir { 2 } else { 1 };
        new_disk.i_flags = 0x80000;
        {
            let raw = unsafe {
                core::slice::from_raw_parts_mut(new_disk.i_block.as_mut_ptr() as *mut u8, 60)
            };
            let header = extent::Ext4ExtentHeader {
                eh_magic: extent::EXT4_EXT_MAGIC,
                eh_entries: 0,
                eh_max: 4,
                eh_depth: 0,
                eh_generation: 0,
            };
            header.write_bytes(&mut raw[..12]);
        }

        if is_dir {
            let dir_phys = match extent::ensure_block_mapped(
                &*self.fs.block_device,
                &mut new_disk,
                &self.fs.superblock,
                &*self.fs,
                0,
                &self.fs.block_cache,
                None,
                None,
                false,
                &|| true,
                extent::ExtentLookupMode::Fast,
            ) {
                Ok(phys) => phys,
                Err(error) => {
                    self.release_unpublished_inode(new_inode_num, &mut new_disk);
                    return Err(match error {
                        extent::ExtentError::NoSpace => SysError::ENOSPC,
                        extent::ExtentError::Corrupt => SysError::EIO,
                    });
                }
            };
            new_disk.i_size_lo = self.fs.superblock.block_size() as u32;
            directory::init_dir_block(
                &*self.fs.block_device,
                &self.fs.superblock,
                &self.fs.block_cache,
                dir_phys,
                new_inode_num,
                new_disk.i_generation,
                self.inode_number,
            );
        }

        let new_gd = self.fs.snapshot_group_of_inode(new_inode_num);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&new_gd),
            new_inode_num,
            &new_disk,
            &self.fs.block_cache,
        );

        let _parent_data_guard = self.data_resize_lock.lock();
        if let Err(error) = self.ensure_canonical_extent_writer() {
            self.release_unpublished_inode(new_inode_num, &mut new_disk);
            return Err(if error == SysError::ENOSPC as i32 {
                SysError::ENOSPC
            } else {
                SysError::EIO
            });
        }
        // Publish is the only phase that needs the parent group lock.  The
        // independent inode-table/extent initialization above may proceed in
        // parallel for different names in the same compiler output directory.
        let parent_group = self.fs.superblock.inode_group(self.inode_number);
        let _parent_group_guard = match self.fs.lock_group(parent_group) {
            Some(guard) => guard,
            None => {
                self.release_unpublished_inode(new_inode_num, &mut new_disk);
                return Err(SysError::EIO);
            }
        };
        if !self.namespace_live() {
            self.release_unpublished_inode(new_inode_num, &mut new_disk);
            return Err(SysError::ENOENT);
        }
        if !known_absent && self.fs.find_entry(self.inode_number, name).is_some() {
            self.release_unpublished_inode(new_inode_num, &mut new_disk);
            return Err(SysError::EEXIST);
        }

        if let Err(error) = self.add_directory_entry_locked(
            name,
            new_inode_num,
            directory::mode_to_dirent_type(mode.bits() as u16),
        ) {
            self.release_unpublished_inode(new_inode_num, &mut new_disk);
            return Err(error);
        }

        if is_dir {
            self.adjust_directory_nlink(1);
            let new_group = self.fs.superblock.inode_group(new_inode_num);
            if let Some(mut gd) = self.fs.lock_group_desc_mut(new_group) {
                gd.inc_used_dirs();
                group_desc::write_group_desc(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    new_group,
                    &gd,
                    &self.fs.block_cache,
                );
            }
        }

        let parent_path = self.path.lock().clone();
        let full_path = match parent_path.as_str() {
            "/" => format!("/{name}"),
            _ => format!("{parent_path}/{name}"),
        };
        let new_inode = self.fs.clone().get_inode(new_inode_num, &full_path);
        // [2026-07-26 删·A5] record_namespace_transaction 已删:纯 write-only 记账,
        //   唯一消费者挂在零调用的 Inode::sync 上(fsync 已裁),存 6~35MB 换不来任何行为。
        Ok(new_inode as Arc<dyn Inode>)
    }

    /// Core write path.  The caller holds `data_resize_lock`, which excludes
    /// truncate and other extent writers while checked mappings are followed.
    fn write_data_locked(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        use core::sync::atomic::Ordering;

        let block_size = self.fs.superblock.block_size();
        if buf.is_empty() {
            return Ok(0);
        }
        if offset.checked_add(buf.len()).is_none() {
            return Err(SysError::EFBIG as i32);
        }
        self.ensure_canonical_extent_writer()?;
        let mut written = 0;
        let mut current_offset = offset;

        while written < buf.len() {
            let logical_index = current_offset / block_size;
            if logical_index > u32::MAX as usize {
                if written != 0 {
                    break;
                }
                return Err(SysError::EFBIG as i32);
            }
            let logical_block = logical_index as u32;
            let in_block_offset = current_offset % block_size;
            let chunk_size = core::cmp::min(block_size - in_block_offset, buf.len() - written);
            let even_version = self.data_version.load(Ordering::Acquire);
            if even_version & 1 != 0 {
                return Err(SysError::EIO as i32);
            }
            let even_stable = || self.data_version.load(Ordering::Acquire) == even_version;
            let mapping = {
                let disk = self.disk_inode.lock();
                extent::map_block_stable(
                    &*self.fs.block_device,
                    &disk,
                    &self.fs.superblock,
                    logical_block,
                    &self.fs.block_cache,
                    &even_stable,
                    extent::ExtentLookupMode::Fast,
                )
            };
            let mapping = match mapping {
                Ok(mapping) => mapping,
                Err(_) if written != 0 => break,
                Err(_) => return Err(SysError::EIO as i32),
            };

            if let Some(extent::ExtentMapping::Unwritten(_)) = mapping {
                // A partial write into preallocated space is a zero-based RMW:
                // bytes not supplied by the caller are logical zeros, never
                // stale sectors from the unwritten physical block.
                let mut initialized = vec![0u8; block_size];
                initialized[in_block_offset..in_block_offset + chunk_size]
                    .copy_from_slice(&buf[written..written + chunk_size]);
                let group = self.fs.superblock.inode_group(self.inode_number);
                let _group_guard = match self.fs.lock_group(group) {
                    Some(guard) => guard,
                    None if written != 0 => break,
                    None => return Err(SysError::EIO as i32),
                };
                let mut disk = self.disk_inode.lock();
                let previous = self.data_version.fetch_add(1, Ordering::AcqRel);
                if previous & 1 != 0 {
                    self.data_version.fetch_add(1, Ordering::Release);
                    return Err(SysError::EIO as i32);
                }
                let odd_version = previous.wrapping_add(1);
                let odd_stable = || self.data_version.load(Ordering::Acquire) == odd_version;
                let converted = extent::initialize_unwritten_block(
                    &*self.fs.block_device,
                    &mut disk,
                    &self.fs.superblock,
                    &*self.fs,
                    logical_block,
                    &self.fs.block_cache,
                    initialized,
                    &odd_stable,
                );
                match converted {
                    Ok(_) => {
                        drop(disk);
                        self.data_version.fetch_add(1, Ordering::Release);
                        written += chunk_size;
                        current_offset += chunk_size;
                        continue;
                    }
                    Err(error) => {
                        drop(disk);
                        self.data_version.fetch_add(1, Ordering::Release);
                        if written != 0 {
                            break;
                        }
                        return Err(match error {
                            extent::ExtentError::NoSpace => SysError::ENOSPC as i32,
                            extent::ExtentError::Corrupt => SysError::EIO as i32,
                        });
                    }
                }
            }

            let phys_block = match mapping {
                Some(extent::ExtentMapping::Initialized(physical)) => physical,
                Some(extent::ExtentMapping::Unwritten(_)) => unreachable!(),
                None => {
                    let group = self.fs.superblock.inode_group(self.inode_number);
                    let _group_guard = match self.fs.lock_group(group) {
                        Some(guard) => guard,
                        None if written != 0 => break,
                        None => return Err(SysError::EIO as i32),
                    };
                    let mut disk = self.disk_inode.lock();
                    let previous = self.data_version.fetch_add(1, Ordering::AcqRel);
                    if previous & 1 != 0 {
                        self.data_version.fetch_add(1, Ordering::Release);
                        return Err(SysError::EIO as i32);
                    }
                    let odd_version = previous.wrapping_add(1);
                    let odd_stable = || self.data_version.load(Ordering::Acquire) == odd_version;
                    let goal = if logical_block > 0 {
                        match extent::map_block_stable(
                            &*self.fs.block_device,
                            &disk,
                            &self.fs.superblock,
                            logical_block - 1,
                            &self.fs.block_cache,
                            &odd_stable,
                            extent::ExtentLookupMode::Fast,
                        ) {
                            Ok(Some(previous_mapping)) => {
                                previous_mapping.physical().checked_add(1)
                            }
                            Ok(None) => None,
                            Err(_) => {
                                drop(disk);
                                self.data_version.fetch_add(1, Ordering::Release);
                                if written != 0 {
                                    break;
                                }
                                return Err(SysError::EIO as i32);
                            }
                        }
                    } else {
                        None
                    };
                    let mut initial_block = vec![0u8; block_size];
                    initial_block[in_block_offset..in_block_offset + chunk_size]
                        .copy_from_slice(&buf[written..written + chunk_size]);
                    let ensured = extent::ensure_block_mapped(
                        &*self.fs.block_device,
                        &mut disk,
                        &self.fs.superblock,
                        &*self.fs,
                        logical_block,
                        &self.fs.block_cache,
                        goal,
                        Some(initial_block),
                        false,
                        &odd_stable,
                        extent::ExtentLookupMode::Fast,
                    );
                    match ensured {
                        Ok(_) => {
                            drop(disk);
                            self.data_version.fetch_add(1, Ordering::Release);
                            written += chunk_size;
                            current_offset += chunk_size;
                            continue;
                        }
                        Err(error) => {
                            drop(disk);
                            self.data_version.fetch_add(1, Ordering::Release);
                            if written != 0 {
                                break;
                            }
                            return Err(match error {
                                extent::ExtentError::NoSpace => SysError::ENOSPC as i32,
                                extent::ExtentError::Corrupt => SysError::EIO as i32,
                            });
                        }
                    }
                }
            };

            let io_version = self.data_version.load(Ordering::Acquire);
            if io_version & 1 != 0
                || phys_block < self.fs.superblock.first_data_block as u64
                || phys_block >= self.fs.superblock.blocks_count
            {
                if written != 0 {
                    break;
                }
                return Err(SysError::EIO as i32);
            }
            if in_block_offset == 0 && chunk_size == block_size {
                let mut block = vec![0u8; block_size];
                block.copy_from_slice(&buf[written..written + block_size]);
                self.fs
                    .block_cache
                    .store_block(&*self.fs.block_device, phys_block, block);
            } else {
                self.fs.block_cache.modify_block(
                    &*self.fs.block_device,
                    phys_block,
                    |data: &mut [u8]| {
                        data[in_block_offset..in_block_offset + chunk_size]
                            .copy_from_slice(&buf[written..written + chunk_size]);
                    },
                );
            }
            if self.data_version.load(Ordering::Acquire) != io_version {
                if written != 0 {
                    break;
                }
                return Err(SysError::EIO as i32);
            }
            written += chunk_size;
            current_offset += chunk_size;
        }

        let new_end = offset.saturating_add(written);
        let mut disk = self.disk_inode.lock();
        let current_size = disk.size() as usize;
        if new_end > current_size {
            disk.i_size_lo = new_end as u32;
            disk.i_size_hi = (new_end >> 32) as u32;
            self.inner.set_size(new_end);
        }
        let now = self.inner.update_modified_time();
        disk.i_mtime = now.tv_sec as u32;
        disk.i_ctime = now.tv_sec as u32;
        // Persist the final extent root/i_blocks/size once per write request.
        // New-block and unwritten-conversion branches already publish their
        // in-memory disk_inode under data_version after installing complete
        // block-cache images; writing this same inode-table slot after every
        // 4KiB block only re-serialized concurrent compiler writers on the
        // shared inode-table cache block.  Every partial-success break reaches
        // this common commit point.
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        Ok(written)
    }

    /// Complete a cached read without constructing an inode future.  This is a
    /// strict nowait operation: prove every page is resident and ready before
    /// writing the first destination byte, otherwise return `None` so the
    /// caller can safely fall back to the true asynchronous single-flight path.
    pub(crate) fn cache_read_at_if_ready(
        &self,
        offset: usize,
        buf: &mut [u8],
    ) -> Option<Result<usize, i32>> {
        use core::sync::atomic::Ordering;

        if self.read_fault.load(Ordering::Acquire) {
            return Some(Err(SysError::EIO as i32));
        }
        let file_size = self.inner.size();
        if buf.is_empty() || offset >= file_size {
            return Some(Ok(0));
        }
        let read_len = core::cmp::min(buf.len(), file_size - offset);
        let pages = self.cache.get_pages().rlock();

        let mut checked = 0usize;
        while checked < read_len {
            let current = offset + checked;
            let page_offset = current / PAGE_SIZE * PAGE_SIZE;
            let page = pages.get(&page_offset)?;
            if !page.is_ready() {
                return None;
            }
            checked += core::cmp::min(PAGE_SIZE - current % PAGE_SIZE, read_len - checked);
        }

        let mut copied = 0usize;
        while copied < read_len {
            let current = offset + copied;
            let page_offset = current / PAGE_SIZE * PAGE_SIZE;
            let in_page = current % PAGE_SIZE;
            let amount = core::cmp::min(PAGE_SIZE - in_page, read_len - copied);
            let page = pages
                .get(&page_offset)
                .expect("ready page disappeared under read lock");
            copied += page.read_at(in_page, &mut buf[copied..copied + amount]);
        }
        Some(Ok(copied))
    }

    fn zero_mapped_bytes_locked(
        &self,
        disk: &Ext4InodeDisk,
        start: usize,
        end: usize,
        skip_full_blocks: Option<(u64, u64)>,
        stable: &dyn Fn() -> bool,
    ) -> Result<(), extent::ExtentError> {
        if start >= end {
            return Ok(());
        }
        let block_size = self.fs.superblock.block_size();
        let first = start / block_size;
        let last = end
            .checked_add(block_size - 1)
            .ok_or(extent::ExtentError::Corrupt)?
            / block_size;
        for logical in first..last {
            let logical_u64 = logical as u64;
            if skip_full_blocks.is_some_and(|(skip_start, skip_end)| {
                logical_u64 >= skip_start && logical_u64 < skip_end
            }) {
                continue;
            }
            if logical > u32::MAX as usize {
                return Err(extent::ExtentError::Corrupt);
            }
            let block_start = logical
                .checked_mul(block_size)
                .ok_or(extent::ExtentError::Corrupt)?;
            let local_start = start.saturating_sub(block_start).min(block_size);
            let local_end = end.saturating_sub(block_start).min(block_size);
            if local_start >= local_end {
                continue;
            }
            if let Some(extent::ExtentMapping::Initialized(physical)) = extent::map_block_stable(
                &*self.fs.block_device,
                disk,
                &self.fs.superblock,
                logical as u32,
                &self.fs.block_cache,
                stable,
                extent::ExtentLookupMode::Fast,
            )? {
                self.fs
                    .block_cache
                    .modify_block(&*self.fs.block_device, physical, |data| {
                        data[local_start..local_end].fill(0)
                    });
            }
        }
        Ok(())
    }
}

impl Inode for Ext4NativeInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn statfs(&self) -> crate::fs::StatFs {
        let groups = self.fs.groups_snapshot();
        let free_blocks = groups.iter().map(|group| group.free_blocks() as u64).sum();
        let free_inodes = groups.iter().map(|group| group.free_inodes() as u64).sum();
        let block_size = self.fs.superblock.block_size();
        crate::fs::StatFs {
            f_type: 0xef53,
            f_bsize: block_size as i64,
            f_blocks: self.fs.superblock.blocks_count,
            f_bfree: free_blocks,
            f_bavail: free_blocks,
            f_files: self.fs.superblock.inodes_count as u64,
            f_ffree: free_inodes,
            f_fsid: [0; 2],
            f_namelen: 255,
            f_frsize: block_size as isize,
            f_flags: 0,
            f_spare: [0; 4],
        }
    }

    fn lookup(&self, name: &str) -> Option<Arc<dyn Inode>> {
        if let Some(child_inode_num) = self.fs.find_entry(self.inode_number, name) {
            let full_path = format!("{}/{}", &*self.path.lock(), name);
            // ★ 经 inode_cache 复用实例（同 inode 同锁同 FilePageCache）
            let child = self.fs.clone().get_inode(child_inode_num, &full_path);
            Some(child as Arc<dyn Inode>)
        } else {
            None
        }
    }

    fn ls(&self) -> Vec<String> {
        let entries = self.fs.read_dir(self.inode_number);
        entries.into_iter().map(|(name, _, _)| name).collect()
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        self.read_data(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        let _data_guard = self.data_resize_lock.lock();
        self.write_data_locked(offset, buf)
    }

    fn cache(&self) -> Option<Arc<FilePageCache>> {
        self.ensure_reclaim_registered();
        Some(self.cache.clone())
    }

    fn read_page_at(self: Arc<Self>, offset: usize) -> Option<Arc<Page>> {
        self.ensure_reclaim_registered();
        if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let file_size = self.inner.size();
        if offset >= file_size {
            return None;
        }
        let page_cache = self.cache.clone();
        // ★ single-flight 填充：命中复用、miss 占位由 leader 读盘 / follower 等就绪，消除并发丢写/读放大。
        // ★[优雅 OOM] 帧枯竭返回 None(缺页而非 panic)，缺页处理会据此报错收尾。
        let page = page_cache.get_or_fill(offset, |buf| {
            let _ = self.read_data(offset, buf);
        })?;
        if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
            return None;
        }
        page_cache.update_end(offset + PAGE_SIZE);
        Some(page)
    }

    fn read_page_at_async(
        self: Arc<Self>,
        offset: usize,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = Option<Arc<Page>>> + Send>,
    > {
        self.ensure_reclaim_registered();
        alloc::boxed::Box::pin(async move {
            if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
                return None;
            }
            let file_size = self.inner.size();
            if offset >= file_size {
                return None;
            }

            let page_cache = self.cache.clone();
            let inode = self.clone();
            let page = page_cache
                .get_or_fill_ra_async(offset, file_size, move |page_offset, page| {
                    let inode = inode.clone();
                    async move {
                        // SAFETY invariant: this page is a ready=false
                        // placeholder owned by exactly one single-flight
                        // leader.  Every other cache path waits for ready before
                        // touching its frame, so the leader may hold this stable
                        // physical-page slice across await without aliases.
                        // VirtIO reads into an IoRequest-owned bounce buffer and
                        // copies here only after completion.  On cancellation
                        // the inner future and this borrow drop before
                        // AsyncFillGuard removes the placeholder and wakes
                        // followers with fill_failed.
                        let raw = page.fill_slice_mut::<u8>();
                        let _ = inode.read_data_async(page_offset, raw).await;
                    }
                })
                .await?; // ★[优雅 OOM] 帧枯竭 → None(缺页)，不 panic。
            if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
                return None;
            }
            page_cache.update_end(offset.saturating_add(PAGE_SIZE));
            Some(page)
        })
    }

    fn cache_read_at(self: Arc<Self>, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        self.ensure_reclaim_registered();
        if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
            return Err(SysError::EIO as i32);
        }
        let file_size = self.inner.size();
        let cache = self.cache.clone();

        let mut total_read = 0;
        let mut current_offset = offset;

        while total_read < buf.len() && current_offset < file_size {
            let page_offset = current_offset / PAGE_SIZE * PAGE_SIZE;
            let in_page_offset = current_offset % PAGE_SIZE;
            let max_end = core::cmp::max(cache.end(), file_size);
            if current_offset >= max_end {
                break;
            }

            // ★ single-flight 填充 + 顺序预读：未命中读盘时顺序流顺带预取后续页。
            // ★[优雅 OOM] 帧枯竭：已读到数据先返回已读字节(部分读),否则降级 ENOMEM，不 panic。
            let page = match cache.get_or_fill_ra(page_offset, max_end, |off, b| {
                let _ = self.read_data(off, b);
            }) {
                Some(p) => p,
                None if total_read > 0 => return Ok(total_read),
                None => return Err(SysError::ENOMEM as i32),
            };
            if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
                return Err(SysError::EIO as i32);
            }
            cache.update_end(page_offset + PAGE_SIZE);

            // ★[onsite·git] 拷给用户缓冲的字节必须以真实 file_size 为界，不能用 max_end
            //   (max_end=max(cache.end(),file_size) 仅供预读填页)。否则写过文件后 cache.end 被
            //   抬到页对齐(4096)，重读一个 22B 文件会返回 22 真数据+一堆尾部 NUL → git 读到
            //   "幽灵第 3 行"报 bad config line 3;fstat 用 inner.size() 正确故 wc -c 无恙,唯读路径漏闸。
            let buf_read = core::cmp::min(
                core::cmp::min(file_size - current_offset, buf.len() - total_read),
                PAGE_SIZE - in_page_offset,
            );
            let read = page.read_at(in_page_offset, &mut buf[total_read..total_read + buf_read]);
            total_read += read;
            current_offset += read;
        }
        Ok(total_read)
    }

    fn cache_write_at(self: Arc<Self>, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        self.ensure_writeback_registered();
        let _data_guard = self.data_resize_lock.lock();
        self.cache_write_locked(offset, buf)
    }

    fn prepare_writeback(self: Arc<Self>) {
        self.ensure_writeback_registered();
    }

    /// ★[iozone Min=0 根治] cache_read_at 的真 async 版：与同步版逐字等价，唯一区别是经
    ///   get_or_fill_ra_async —— leader 同步读盘(占 1 核)，follower 改 `await` 让出而非 wait_ready
    ///   死自旋(原 3 核占核自旋 → 调度器无法切换 → 进程吞吐归零)。数据路径不变、正确性等价。
    fn cache_read_at_async<'a>(
        self: Arc<Self>,
        offset: usize,
        buf: &'a mut [u8],
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = Result<usize, i32>> + Send + 'a>,
    > {
        self.ensure_reclaim_registered();
        alloc::boxed::Box::pin(async move {
            if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
                return Err(SysError::EIO as i32);
            }
            let file_size = self.inner.size();
            let cache = self.cache.clone();
            let mut total_read = 0;
            let mut current_offset = offset;
            while total_read < buf.len() && current_offset < file_size {
                let page_offset = current_offset / PAGE_SIZE * PAGE_SIZE;
                let in_page_offset = current_offset % PAGE_SIZE;
                let max_end = core::cmp::max(cache.end(), file_size);
                if current_offset >= max_end {
                    break;
                }
                let me = self.clone();
                let filled = cache
                    .get_or_fill_ra_async(page_offset, max_end, move |off, p| {
                        let me = me.clone();
                        async move {
                            let raw = p.fill_slice_mut::<u8>();
                            let _ = me.read_data_async(off, raw).await;
                        }
                    })
                    .await;
                // ★[优雅 OOM] 帧枯竭：已读到数据先返回部分读，否则降级 ENOMEM，不 panic。
                let page = match filled {
                    Some(p) => p,
                    None if total_read > 0 => return Ok(total_read),
                    None => return Err(SysError::ENOMEM as i32),
                };
                if self.read_fault.load(core::sync::atomic::Ordering::Acquire) {
                    return Err(SysError::EIO as i32);
                }
                cache.update_end(page_offset + PAGE_SIZE);
                // ★[onsite·git] 异步读同样以真实 file_size 为界(见同步版注释)——这才是 File::read 实际路径。
                let buf_read = core::cmp::min(
                    core::cmp::min(file_size - current_offset, buf.len() - total_read),
                    PAGE_SIZE - in_page_offset,
                );
                let read =
                    page.read_at(in_page_offset, &mut buf[total_read..total_read + buf_read]);
                total_read += read;
                current_offset += read;
            }
            Ok(total_read)
        })
    }

    fn create(&self, name: &str, mode: InodeMode) -> Result<Arc<dyn Inode>, SysError> {
        self.create_impl(name, mode, false)
    }

    fn supports_tmpfile(&self) -> bool {
        true
    }

    fn create_known_absent(&self, name: &str, mode: InodeMode) -> Result<Arc<dyn Inode>, SysError> {
        self.create_impl(name, mode, true)
    }

    fn truncate(&self, size: usize) -> Result<usize, SysError> {
        use core::sync::atomic::Ordering;

        // Prevent a fault from reinstalling an old beyond-EOF page between
        // the cross-mm TLB shootdown and the extent/i_size transition.  The
        // reverse-map walk runs before data_resize_lock so a page fault which
        // entered earlier can finish and release its vm lock (no lock cycle).
        let _mmap_truncate_guard = self.cache.lock_mmap_truncate();
        // One critical section covers both allocation ownership and the page
        // cache view.  Cached writers publish only while holding the same lock.
        let mut data_guard = self.data_resize_lock.lock();
        let shrinking = size < self.inner.size();
        if shrinking {
            // Never hold data_resize_lock while waiting on an mm: an older
            // file fault may own that mm and still be finishing a data read.
            drop(data_guard);
            self.cache.begin_mmap_truncate(size);
            crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, size);
            data_guard = self.data_resize_lock.lock();
        }
        let _data_guard = data_guard;
        if let Err(error) = self.ensure_canonical_extent_writer() {
            if shrinking {
                self.cache.finish_mmap_truncate();
            }
            return Err(if error == SysError::ENOSPC as i32 {
                SysError::ENOSPC
            } else {
                SysError::EIO
            });
        }
        let group = self.fs.superblock.inode_group(self.inode_number);
        let _glock = self.fs.lock_group(group);
        let mut disk = self.disk_inode.lock();
        let previous_version = self.data_version.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            previous_version & 1,
            0,
            "truncate escaped data_resize_lock serialization"
        );
        let odd_version = previous_version.wrapping_add(1);
        let stable = || self.data_version.load(Ordering::Acquire) == odd_version;
        if extent::truncate_to(
            &*self.fs.block_device,
            &mut disk,
            &self.fs.superblock,
            &*self.fs,
            &self.fs.block_cache,
            size,
            &stable,
            extent::ExtentLookupMode::Fast,
        )
        .is_err()
        {
            self.data_version.fetch_add(1, Ordering::Release);
            if shrinking {
                self.cache.finish_mmap_truncate();
            }
            return Err(SysError::EIO);
        }
        disk.i_size_lo = size as u32;
        disk.i_size_hi = (size >> 32) as u32;
        self.inner.set_size(size);
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        drop(disk);
        // Publish the stable new extent/i_size view before touching page-cache
        // residency.  Readers blocked on the odd generation can now finish,
        // so FilePageCache::truncate may safely wait for a Filling tail page.
        self.data_version.fetch_add(1, Ordering::Release);
        self.cache.truncate(size);
        if shrinking {
            self.cache.finish_mmap_truncate();
        }
        Ok(0)
    }

    fn preallocate(&self, offset: usize, len: usize, keep_size: bool) -> SysResult {
        use core::sync::atomic::Ordering;

        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        let block_size = self.fs.superblock.block_size();
        if block_size == 0 {
            return Err(SysError::EIO);
        }
        let first = offset / block_size;
        let last = end.checked_add(block_size - 1).ok_or(SysError::EFBIG)? / block_size;
        if last > u32::MAX as usize + 1 {
            return Err(SysError::EFBIG);
        }

        let _data_guard = self.data_resize_lock.lock();
        self.ensure_canonical_extent_writer().map_err(|error| {
            if error == SysError::ENOSPC as i32 {
                SysError::ENOSPC
            } else {
                SysError::EIO
            }
        })?;
        let inode_group = self.fs.superblock.inode_group(self.inode_number);
        let _group_guard = self.fs.lock_group(inode_group).ok_or(SysError::EIO)?;
        let mut disk = self.disk_inode.lock();
        let previous = self.data_version.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            previous & 1,
            0,
            "fallocate escaped data_resize_lock serialization"
        );
        let odd = previous.wrapping_add(1);
        let stable = || self.data_version.load(Ordering::Acquire) == odd;

        let mut result = Ok(());
        for logical in first..last {
            let logical = logical as u32;
            let goal = if logical == 0 {
                None
            } else {
                match extent::map_block_stable(
                    &*self.fs.block_device,
                    &disk,
                    &self.fs.superblock,
                    logical - 1,
                    &self.fs.block_cache,
                    &stable,
                    extent::ExtentLookupMode::Fast,
                ) {
                    Ok(Some(mapping)) => mapping.physical().checked_add(1),
                    Ok(None) => None,
                    Err(_) => {
                        result = Err(SysError::EIO);
                        break;
                    }
                }
            };
            if let Err(error) = extent::ensure_block_mapped(
                &*self.fs.block_device,
                &mut disk,
                &self.fs.superblock,
                &*self.fs,
                logical,
                &self.fs.block_cache,
                goal,
                None,
                true,
                &stable,
                extent::ExtentLookupMode::Fast,
            ) {
                result = Err(match error {
                    extent::ExtentError::NoSpace => SysError::ENOSPC,
                    extent::ExtentError::Corrupt => SysError::EIO,
                });
                break;
            }
        }

        if result.is_ok() {
            if !keep_size && end > disk.size() as usize {
                disk.i_size_lo = end as u32;
                disk.i_size_hi = (end >> 32) as u32;
                self.inner.set_size(end);
            }
            let now = ext4_wall_time_sec();
            disk.i_ctime = now;
            disk.i_mtime = now;
        }
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        drop(disk);
        self.extent_state
            .store(EXTENT_STATE_CANONICAL, Ordering::Release);
        self.data_version.fetch_add(1, Ordering::Release);
        result.map(|()| 0)
    }

    fn punch_hole(&self, offset: usize, len: usize) -> SysResult {
        let requested_end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        let file_size = self.inner.size();
        if offset >= file_size {
            return Ok(0);
        }
        let end = core::cmp::min(requested_end, file_size);
        let block_size = self.fs.superblock.block_size();
        if block_size == 0 {
            return Err(SysError::EIO);
        }
        let full_start = offset.checked_add(block_size - 1).ok_or(SysError::EFBIG)? / block_size;
        let full_end = end / block_size;

        let _mmap_gate = self.cache.lock_mmap_truncate();
        self.cache.begin_mmap_truncate(offset);
        crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, offset);
        let result = (|| -> SysResult {
            self.flush_dirty_pages_durable()?;
            let _data_guard = self.data_resize_lock.lock();
            self.ensure_canonical_extent_writer().map_err(|error| {
                if error == SysError::ENOSPC as i32 {
                    SysError::ENOSPC
                } else {
                    SysError::EIO
                }
            })?;
            let group = self.fs.superblock.inode_group(self.inode_number);
            let _group_guard = self.fs.lock_group(group).ok_or(SysError::EIO)?;
            let mut disk = self.disk_inode.lock();
            let version = ExtentMutationVersion::begin(&self.data_version);
            let stable = || version.stable();
            let mut transaction = if full_start < full_end {
                Some(
                    extent::prepare_extent_range_edit(
                        &*self.fs.block_device,
                        &disk,
                        &self.fs.superblock,
                        &*self.fs,
                        &self.fs.block_cache,
                        &stable,
                        extent::ExtentRangeEdit::Punch {
                            start: full_start as u64,
                            end: full_end as u64,
                        },
                    )
                    .map_err(|error| match error {
                        extent::ExtentError::NoSpace => SysError::ENOSPC,
                        extent::ExtentError::Corrupt => SysError::EIO,
                    })?,
                )
            } else {
                None
            };
            if self
                .zero_mapped_bytes_locked(
                    &disk,
                    offset,
                    end,
                    Some((full_start as u64, full_end as u64)),
                    &stable,
                )
                .is_err()
            {
                if let Some(transaction) = transaction.take() {
                    transaction.abort(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        &*self.fs,
                        &self.fs.block_cache,
                    );
                }
                return Err(SysError::EIO);
            }
            if let Some(transaction) = transaction.as_mut() {
                transaction.publish(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    &mut disk,
                    &self.fs.block_cache,
                );
            }
            let now = ext4_wall_time_sec();
            disk.i_ctime = now;
            disk.i_mtime = now;
            let gd = self.fs.snapshot_group_of_inode(self.inode_number);
            inode_table::write_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                self.inode_number,
                &disk,
                &self.fs.block_cache,
            );
            if let Some(transaction) = transaction {
                transaction.commit_cleanup(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    &*self.fs,
                    &self.fs.block_cache,
                );
            }
            self.cache.zero_range_clean(offset, end, true);
            self.extent_state.store(
                EXTENT_STATE_CANONICAL,
                core::sync::atomic::Ordering::Release,
            );
            Ok(0)
        })();
        self.cache.finish_mmap_truncate();
        result
    }

    fn zero_range(&self, offset: usize, len: usize, keep_size: bool) -> SysResult {
        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        // First reserve every hole.  Existing initialized blocks are converted
        // to unwritten below; newly allocated holes already have that state.
        self.preallocate(offset, len, keep_size)?;
        let block_size = self.fs.superblock.block_size();
        if block_size == 0 {
            return Err(SysError::EIO);
        }
        let full_start = offset.checked_add(block_size - 1).ok_or(SysError::EFBIG)? / block_size;
        let full_end = end / block_size;

        let _mmap_gate = self.cache.lock_mmap_truncate();
        self.cache.begin_mmap_truncate(offset);
        crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, offset);
        let result = (|| -> SysResult {
            self.flush_dirty_pages_durable()?;
            let _data_guard = self.data_resize_lock.lock();
            self.ensure_canonical_extent_writer()
                .map_err(|_| SysError::EIO)?;
            let group = self.fs.superblock.inode_group(self.inode_number);
            let _group_guard = self.fs.lock_group(group).ok_or(SysError::EIO)?;
            let mut disk = self.disk_inode.lock();
            let version = ExtentMutationVersion::begin(&self.data_version);
            let stable = || version.stable();
            let mut transaction = if full_start < full_end {
                Some(
                    extent::prepare_extent_range_edit(
                        &*self.fs.block_device,
                        &disk,
                        &self.fs.superblock,
                        &*self.fs,
                        &self.fs.block_cache,
                        &stable,
                        extent::ExtentRangeEdit::MarkUnwritten {
                            start: full_start as u64,
                            end: full_end as u64,
                        },
                    )
                    .map_err(|error| match error {
                        extent::ExtentError::NoSpace => SysError::ENOSPC,
                        extent::ExtentError::Corrupt => SysError::EIO,
                    })?,
                )
            } else {
                None
            };
            if self
                .zero_mapped_bytes_locked(
                    &disk,
                    offset,
                    end,
                    Some((full_start as u64, full_end as u64)),
                    &stable,
                )
                .is_err()
            {
                if let Some(transaction) = transaction.take() {
                    transaction.abort(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        &*self.fs,
                        &self.fs.block_cache,
                    );
                }
                return Err(SysError::EIO);
            }
            if let Some(transaction) = transaction.as_mut() {
                transaction.publish(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    &mut disk,
                    &self.fs.block_cache,
                );
            }
            let now = ext4_wall_time_sec();
            disk.i_ctime = now;
            disk.i_mtime = now;
            let gd = self.fs.snapshot_group_of_inode(self.inode_number);
            inode_table::write_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                self.inode_number,
                &disk,
                &self.fs.block_cache,
            );
            if let Some(transaction) = transaction {
                transaction.commit_cleanup(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    &*self.fs,
                    &self.fs.block_cache,
                );
            }
            self.cache.zero_range_clean(offset, end, true);
            self.extent_state.store(
                EXTENT_STATE_CANONICAL,
                core::sync::atomic::Ordering::Release,
            );
            Ok(0)
        })();
        self.cache.finish_mmap_truncate();
        result
    }

    fn collapse_range(&self, offset: usize, len: usize) -> SysResult {
        let end = offset.checked_add(len).ok_or(SysError::EFBIG)?;
        let file_size = self.inner.size();
        let block_size = self.fs.superblock.block_size();
        if block_size == 0 || offset % block_size != 0 || len % block_size != 0 || end >= file_size
        {
            return Err(SysError::EINVAL);
        }

        let _mmap_gate = self.cache.lock_mmap_truncate();
        self.cache.begin_mmap_truncate(offset);
        crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, offset);
        let result = (|| -> SysResult {
            self.flush_dirty_pages_durable()?;
            let _data_guard = self.data_resize_lock.lock();
            self.ensure_canonical_extent_writer()
                .map_err(|_| SysError::EIO)?;
            let group = self.fs.superblock.inode_group(self.inode_number);
            let _group_guard = self.fs.lock_group(group).ok_or(SysError::EIO)?;
            let mut disk = self.disk_inode.lock();
            let version = ExtentMutationVersion::begin(&self.data_version);
            let stable = || version.stable();
            let mut transaction = extent::prepare_extent_range_edit(
                &*self.fs.block_device,
                &disk,
                &self.fs.superblock,
                &*self.fs,
                &self.fs.block_cache,
                &stable,
                extent::ExtentRangeEdit::Collapse {
                    start: (offset / block_size) as u64,
                    end: (end / block_size) as u64,
                },
            )
            .map_err(|error| match error {
                extent::ExtentError::NoSpace => SysError::ENOSPC,
                extent::ExtentError::Corrupt => SysError::EIO,
            })?;
            transaction.publish(
                &*self.fs.block_device,
                &self.fs.superblock,
                &mut disk,
                &self.fs.block_cache,
            );
            let new_size = file_size - len;
            disk.i_size_lo = new_size as u32;
            disk.i_size_hi = (new_size >> 32) as u32;
            let now = ext4_wall_time_sec();
            disk.i_ctime = now;
            disk.i_mtime = now;
            let gd = self.fs.snapshot_group_of_inode(self.inode_number);
            inode_table::write_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                self.inode_number,
                &disk,
                &self.fs.block_cache,
            );
            transaction.commit_cleanup(
                &*self.fs.block_device,
                &self.fs.superblock,
                &*self.fs,
                &self.fs.block_cache,
            );
            self.inner.set_size(new_size);
            self.cache.invalidate_from(offset);
            self.cache.set_end(new_size);
            self.extent_state.store(
                EXTENT_STATE_CANONICAL,
                core::sync::atomic::Ordering::Release,
            );
            Ok(0)
        })();
        self.cache.finish_mmap_truncate();
        result
    }

    fn insert_range(&self, offset: usize, len: usize) -> SysResult {
        let file_size = self.inner.size();
        let new_size = file_size.checked_add(len).ok_or(SysError::EFBIG)?;
        let block_size = self.fs.superblock.block_size();
        if block_size == 0
            || offset % block_size != 0
            || len % block_size != 0
            || offset >= file_size
            || new_size
                .checked_add(block_size - 1)
                .ok_or(SysError::EFBIG)?
                / block_size
                > u32::MAX as usize + 1
        {
            return Err(SysError::EINVAL);
        }

        let _mmap_gate = self.cache.lock_mmap_truncate();
        self.cache.begin_mmap_truncate(offset);
        crate::fs::page::invalidate_file_mappings_after_truncate(&self.cache, offset);
        let result = (|| -> SysResult {
            self.flush_dirty_pages_durable()?;
            let _data_guard = self.data_resize_lock.lock();
            self.ensure_canonical_extent_writer()
                .map_err(|_| SysError::EIO)?;
            let group = self.fs.superblock.inode_group(self.inode_number);
            let _group_guard = self.fs.lock_group(group).ok_or(SysError::EIO)?;
            let mut disk = self.disk_inode.lock();
            let version = ExtentMutationVersion::begin(&self.data_version);
            let stable = || version.stable();
            let mut transaction = extent::prepare_extent_range_edit(
                &*self.fs.block_device,
                &disk,
                &self.fs.superblock,
                &*self.fs,
                &self.fs.block_cache,
                &stable,
                extent::ExtentRangeEdit::Insert {
                    at: (offset / block_size) as u64,
                    blocks: (len / block_size) as u64,
                },
            )
            .map_err(|error| match error {
                extent::ExtentError::NoSpace => SysError::ENOSPC,
                extent::ExtentError::Corrupt => SysError::EIO,
            })?;
            transaction.publish(
                &*self.fs.block_device,
                &self.fs.superblock,
                &mut disk,
                &self.fs.block_cache,
            );
            disk.i_size_lo = new_size as u32;
            disk.i_size_hi = (new_size >> 32) as u32;
            let now = ext4_wall_time_sec();
            disk.i_ctime = now;
            disk.i_mtime = now;
            let gd = self.fs.snapshot_group_of_inode(self.inode_number);
            inode_table::write_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                self.inode_number,
                &disk,
                &self.fs.block_cache,
            );
            transaction.commit_cleanup(
                &*self.fs.block_device,
                &self.fs.superblock,
                &*self.fs,
                &self.fs.block_cache,
            );
            self.inner.set_size(new_size);
            self.cache.invalidate_from(offset);
            self.cache.set_end(new_size);
            self.extent_state.store(
                EXTENT_STATE_CANONICAL,
                core::sync::atomic::Ordering::Release,
            );
            Ok(0)
        })();
        self.cache.finish_mmap_truncate();
        result
    }

    fn set_mode(&self, mode: InodeMode) -> Result<(), SysError> {
        // chmod/fchmod is metadata, but it must participate in ext4's
        // authoritative inode-table order.  Updating only InodeInner made the
        // change disappear when a renamed output was looked up through a new
        // inode instance, so freshly linked Cargo build scripts lost X_OK and
        // execve returned EACCES.
        // Directory growth uses an independent on-disk inode snapshot under
        // this same per-group lock.  Joining that lock domain prevents chmod
        // from replaying a cached pre-growth extent root over a concurrent
        // create/rename.  The established order is group -> disk_inode.
        let group = self.fs.superblock.inode_group(self.inode_number);
        let _group_guard = self.fs.lock_group(group).ok_or(SysError::EIO)?;
        let mut disk = self.disk_inode.lock();
        let normalized =
            InodeMode::from_bits_truncate((disk.i_mode as u32 & 0xf000) | (mode.bits() & 0o7777));
        let now = ext4_wall_time_sec();
        disk.i_mode = normalized.bits() as u16;
        disk.i_ctime = now;
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        // Publish the VFS view while disk_inode is still locked, giving
        // getattr/exec permission checks one linearized old-or-new result.
        self.inner.set_mode(normalized);
        self.inner.set_ctime(crate::timer::ffi::TimeSpec {
            tv_sec: now as usize,
            tv_nsec: 0,
        });
        Ok(())
    }

    fn set_rdev(&self, dev: u64) -> Result<(), SysError> {
        let major = crate::fs::vfs::inode::linux_dev_major(dev);
        let minor = crate::fs::vfs::inode::linux_dev_minor(dev);
        if major > 0x0fff || minor > 0x000f_ffff {
            return Err(SysError::EINVAL);
        }
        let group = self.fs.superblock.inode_group(self.inode_number);
        let _group_guard = self.fs.lock_group(group).ok_or(SysError::EIO)?;
        let mut disk = self.disk_inode.lock();
        disk.i_block.fill(0);
        if major < 256 && minor < 256 {
            disk.i_block[0] = (major << 8) | minor;
        } else {
            disk.i_block[1] = (minor & 0x00ff) | (major << 8) | ((minor & !0x00ff) << 12);
        }
        let now = ext4_wall_time_sec();
        disk.i_ctime = now;
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        self.inner.set_rdev(dev);
        self.inner.set_ctime(crate::timer::ffi::TimeSpec {
            tv_sec: now as usize,
            tv_nsec: 0,
        });
        Ok(())
    }

    fn getattr(&self) -> Kstat {
        let disk = self.disk_inode.lock();
        // ★[onsite·元数据·中央修复A] mode/uid/gid/时间以 inner 为权威(chmod/chown/utimensat 写 inner,
        //   经 new() 从磁盘播种);nlink 仍读 disk(link/unlink 只维护磁盘侧);size 取 max(size-lag fix)。
        let mode = self.inner.mode().bits();
        let atime = self.inner.atime();
        let mtime = self.inner.mtime();
        let ctime = self.inner.ctime();
        Kstat {
            st_dev: 0,
            st_ino: self.inode_number as u64,
            st_mode: mode as u32,
            st_nlink: disk.nlink() as u32,
            st_uid: self.inner.uid(),
            st_gid: self.inner.gid(),
            st_rdev: self.inner.rdev(),
            _pad0: 0,
            // ★ size-lag fix：cache_write_at 只更新 inner.size、不动 disk i_size（要等 flush）。
            //   getattr 必须返回实时 size，否则刚缓存写完做 SEEK_END 会按旧 size(0) 下溢 → lseek -1024。
            st_size: core::cmp::max(disk.size(), self.inner.size() as u64) as i64,
            st_blksize: self.fs.superblock.block_size() as i32,
            _pad1: 0,
            st_blocks: disk.i_blocks_lo as i64,
            st_atime_sec: atime.tv_sec as isize,
            st_atime_nsec: atime.tv_nsec as isize,
            st_mtime_sec: mtime.tv_sec as isize,
            st_mtime_nsec: mtime.tv_nsec as isize,
            st_ctime_sec: ctime.tv_sec as isize,
            st_ctime_nsec: ctime.tv_nsec as isize,
        }
    }

    fn getxattr(&self, _mask: XstatMask) -> Xstat {
        let mut xstat: Xstat = unsafe { core::mem::zeroed() };
        let disk = self.disk_inode.lock();
        // ★[onsite·元数据·中央修复A] 同 getattr:mode/uid/gid/时间读 inner,并置时间掩码
        //   (原整段 zeroed → GNU coreutils 走 statx 时 ls -l/stat 时间恒 0)。
        let atime = self.inner.atime();
        let mtime = self.inner.mtime();
        let ctime = self.inner.ctime();
        xstat.stx_mask = XstatMask::STATX_BASIC_STATS.bits;
        xstat.stx_blksize = self.fs.superblock.block_size() as u32;
        xstat.stx_nlink = disk.nlink() as u32;
        xstat.stx_uid = self.inner.uid();
        xstat.stx_gid = self.inner.gid();
        xstat.stx_mode = self.inner.mode().bits() as u16;
        xstat.stx_ino = self.inode_number as u64;
        xstat.stx_size = core::cmp::max(disk.size(), self.inner.size() as u64); // size-lag fix（同 getattr）
        xstat.stx_blocks = disk.i_blocks_lo as u64;
        xstat.stx_rdev_major = crate::fs::vfs::inode::linux_dev_major(self.inner.rdev());
        xstat.stx_rdev_minor = crate::fs::vfs::inode::linux_dev_minor(self.inner.rdev());
        xstat.stx_atime = StatxTimestamp {
            tv_sec: atime.tv_sec as i64,
            tv_nsec: atime.tv_nsec as u32,
            _reserved: 0,
        };
        xstat.stx_mtime = StatxTimestamp {
            tv_sec: mtime.tv_sec as i64,
            tv_nsec: mtime.tv_nsec as u32,
            _reserved: 0,
        };
        xstat.stx_ctime = StatxTimestamp {
            tv_sec: ctime.tv_sec as i64,
            tv_nsec: ctime.tv_nsec as u32,
            _reserved: 0,
        };
        xstat.stx_btime = StatxTimestamp {
            tv_sec: ctime.tv_sec as i64,
            tv_nsec: ctime.tv_nsec as u32,
            _reserved: 0,
        };
        xstat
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
        let _transaction = self.begin_xattr_transaction();
        self.check_xattr_ready()?;
        let candidate = {
            let table = self.inner.xattrs.lock();
            let exists = table.contains_key(name);
            if flags & XATTR_CREATE != 0 && exists {
                return Err(SysError::EEXIST);
            }
            if flags & XATTR_REPLACE != 0 && !exists {
                return Err(SysError::ENODATA);
            }
            let mut candidate = table.clone();
            candidate.insert(name.to_string(), value.to_vec());
            candidate
        };
        let old_block = self.disk_inode.lock().xattr_block();
        let prepared = super::xattr::prepare(&self.fs, old_block, &candidate)?;
        let now = crate::timer::get_current_realtime();
        let mut disk = self.disk_inode.lock();
        disk.i_ctime =
            u32::try_from(now.tv_sec).expect("ext4 xattr ctime exceeds the supported u32 epoch");
        let retired = super::xattr::commit(&self.fs, self.inode_number, &mut disk, prepared);
        drop(disk);
        if let Some(block) = retired {
            self.fs.retire_xattr_ref(block);
        }
        *self.inner.xattrs.lock() = candidate;
        self.inner.set_ctime(now);
        Ok(0)
    }

    fn get_xattr(&self, name: &str) -> Result<Vec<u8>, SysError> {
        if !matches!(name.len(), 1..=255) {
            return Err(SysError::ERANGE);
        }
        let _transaction = self.begin_xattr_transaction();
        self.check_xattr_ready()?;
        self.inner
            .xattrs
            .lock()
            .get(name)
            .cloned()
            .ok_or(SysError::ENODATA)
    }

    fn list_xattr(&self) -> Result<Vec<u8>, SysError> {
        let _transaction = self.begin_xattr_transaction();
        self.check_xattr_ready()?;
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
        let _transaction = self.begin_xattr_transaction();
        self.check_xattr_ready()?;
        let candidate = {
            let table = self.inner.xattrs.lock();
            if !table.contains_key(name) {
                return Err(SysError::ENODATA);
            }
            let mut candidate = table.clone();
            candidate.remove(name);
            candidate
        };
        let old_block = self.disk_inode.lock().xattr_block();
        let prepared = super::xattr::prepare(&self.fs, old_block, &candidate)?;
        let now = crate::timer::get_current_realtime();
        let mut disk = self.disk_inode.lock();
        disk.i_ctime =
            u32::try_from(now.tv_sec).expect("ext4 xattr ctime exceeds the supported u32 epoch");
        let retired = super::xattr::commit(&self.fs, self.inode_number, &mut disk, prepared);
        drop(disk);
        if let Some(block) = retired {
            self.fs.retire_xattr_ref(block);
        }
        *self.inner.xattrs.lock() = candidate;
        self.inner.set_ctime(now);
        Ok(0)
    }

    fn symlink(&self, target: &str, link: &str) -> Result<Arc<dyn Inode>, SysError> {
        // ★ self=父目录, target=符号链接指向的目标路径, link=新链接名
        let link_mode = InodeMode::from_bits_truncate(InodeMode::LINK.bits() | 0o777);
        let new_inode = self.create(link, link_mode)?;
        let link_inode = new_inode
            .downcast_ref::<Ext4NativeInode>()
            .ok_or(SysError::EIO)?;
        if target.len() <= 60 {
            let _data_guard = link_inode.data_resize_lock.lock();
            let group = link_inode
                .fs
                .superblock
                .inode_group(link_inode.inode_number);
            let _group_guard = link_inode.fs.lock_group(group).ok_or(SysError::EIO)?;
            let mut disk = link_inode.disk_inode.lock();
            disk.i_mode = link_mode.bits() as u16;
            disk.i_flags &= !0x0008_0000;
            disk.i_blocks_lo = 0;
            disk.i_size_lo = target.len() as u32;
            disk.i_size_hi = 0;
            disk.i_block.fill(0);
            let raw = unsafe {
                core::slice::from_raw_parts_mut(disk.i_block.as_mut_ptr() as *mut u8, 60)
            };
            raw[..target.len()].copy_from_slice(target.as_bytes());
            let now = ext4_wall_time_sec();
            disk.i_mtime = now;
            disk.i_ctime = now;
            let gd = link_inode
                .fs
                .snapshot_group_of_inode(link_inode.inode_number);
            inode_table::write_inode(
                &*link_inode.fs.block_device,
                &link_inode.fs.superblock,
                core::slice::from_ref(&gd),
                link_inode.inode_number,
                &disk,
                &link_inode.fs.block_cache,
            );
            link_inode.inner.set_mode(link_mode);
            link_inode.inner.set_size(target.len());
            link_inode.cache.set_end(target.len());
            return Ok(new_inode.clone());
        }
        // 把 target 路径写入新 inode 的数据块
        if new_inode.write_at(0, target.as_bytes()).is_err() {
            // create() already published the dirent; a failed payload write
            // must remove it again so callers never observe a half symlink.
            let _ = self.remove(link, InodeMode::LINK, new_inode.clone());
            return Err(SysError::EIO);
        }
        // [2026-07-26 删·A5] namespace txn 记账已删。
        Ok(new_inode)
    }

    fn link(&self, new_parent: Arc<dyn Inode>, new_name: &str) -> Result<usize, SysError> {
        // Operate on the exact parent resolved and namespace-locked by VFS.
        // Re-resolving an absolute path from this filesystem's inode 2 is
        // incorrect for mountpoints and can target an entirely different dir.
        let parent = new_parent
            .downcast_ref::<Ext4NativeInode>()
            .ok_or(SysError::EXDEV)?;
        if !Arc::ptr_eq(&self.fs, &parent.fs) {
            return Err(SysError::EXDEV);
        }
        let parent_inode_num = parent.inode_number;
        // 禁止硬链接目录（POSIX）
        {
            let disk = self.disk_inode.lock();
            if disk.file_type_bits() == 0x4000 {
                return Err(SysError::EPERM);
            }
        }
        let _parent_data_guard = parent.data_resize_lock.lock();
        parent.ensure_canonical_extent_writer().map_err(|error| {
            if error == SysError::ENOSPC as i32 {
                SysError::ENOSPC
            } else {
                SysError::EIO
            }
        })?;
        // Add the directory entry and bump nlink under the same ordered group
        // critical section.  Otherwise a concurrent unlink can observe the new
        // name before its link count exists and orphan a still-named inode.
        let parent_group = self.fs.superblock.inode_group(parent_inode_num);
        let self_group = self.fs.superblock.inode_group(self.inode_number);
        let (g_lo, g_hi) = if parent_group <= self_group {
            (parent_group, self_group)
        } else {
            (self_group, parent_group)
        };
        let _glock_lo = self.fs.lock_group(g_lo).ok_or(SysError::EIO)?;
        let _glock_hi = if g_hi != g_lo {
            Some(self.fs.lock_group(g_hi).ok_or(SysError::EIO)?)
        } else {
            None
        };
        if !parent.namespace_live() {
            return Err(SysError::ENOENT);
        }
        let mut disk = self.disk_inode.lock();
        let reattach_tmpfile = disk.i_links_count == 0 && self.inner.tmpfile_linkable();
        if (disk.i_links_count == 0 || self.orphan.load(core::sync::atomic::Ordering::Acquire))
            && !reattach_tmpfile
        {
            return Err(SysError::ENOENT);
        }
        if self.fs.find_entry(parent_inode_num, new_name).is_some() {
            return Err(SysError::EEXIST);
        }
        let file_type = directory::mode_to_dirent_type(disk.i_mode);
        parent.add_directory_entry_locked(new_name, self.inode_number, file_type)?;
        // 增加 self 的 nlink（持 self 锁）
        disk.i_links_count = if reattach_tmpfile {
            1
        } else {
            disk.i_links_count.saturating_add(1)
        };
        let now = ext4_wall_time_sec();
        disk.i_ctime = now;
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        self.inner.set_nlink(disk.i_links_count as usize);
        if reattach_tmpfile {
            self.orphan
                .store(false, core::sync::atomic::Ordering::Release);
            self.inner.finish_tmpfile_link();
        }
        drop(disk);
        // [2026-07-26 删·A5] namespace txn 记账已删。
        Ok(0)
    }

    fn publish_linked(self: Arc<Self>) {
        self.fs
            .cache_existing_inode(self.inode_number, self.clone());
    }

    fn readlink(&self) -> Result<String, SysError> {
        // ★ fast symlink（外部镜像 mke2fs/Linux 所建）：目标串内联在 i_block 60 字节区，
        //   无数据块（判定同 Linux ext4_inode_is_fast_symlink: i_size<60 且 i_blocks==0）。
        //   若走 read_data 的 extent 映射会读到空 → 官方镜像盘上 libz.so.1 等版本软链全部失效。
        {
            let disk = self.disk_inode.lock();
            let size = disk.size() as usize;
            if size <= 60 && disk.i_blocks_lo == 0 {
                let mut raw = [0u8; 60];
                for (i, w) in disk.i_block.iter().enumerate() {
                    raw[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
                }
                let s = String::from_utf8_lossy(&raw[..size]).to_string();
                return Ok(s);
            }
        }
        // RyOS 自建符号链接：目标经 write_at 存于数据块，按 extent 正常读取。
        let mut buf = vec![0u8; 4096];
        let len = self.read_data(0, &mut buf).map_err(|_| SysError::EIO)?;
        let s = String::from_utf8_lossy(&buf[..len]).to_string();
        Ok(s)
    }

    fn unlink(&self) -> Result<usize, i32> {
        // ★ self=目标 inode（被删文件）。需从父目录移除指向 self 的目录项。
        // 从 self.path 解析父目录 + 自身名字。
        let path_str = self.path.lock().clone();
        let (parent_path, my_name) = split_parent(&path_str);
        let parent_inode_num =
            resolve_path_to_inode(&self.fs, &parent_path, self.inode_number).ok_or(-1)?;

        // ★ 4.4-fix（AB-BA + 自死锁）：unlink 同时改"父目录 group"与"目标 inode group"。
        //   前因——原先在两点【无序】分别锁 parent_group / self group：与另一并发 unlink（两 group
        //   恰相反）→ AB-BA 死锁；且 parent_group==self_group（目标与父目录同组，很常见）→ 同一把
        //   非重入锁二次加锁 → 自死锁。
        //   后果——函数顶部按 group 号【升序 + 去重】一次性取两把锁，全程持有。
        let parent_group = self.fs.superblock.inode_group(parent_inode_num);
        let self_group = self.fs.superblock.inode_group(self.inode_number);
        let (g_lo, g_hi) = if parent_group <= self_group {
            (parent_group, self_group)
        } else {
            (self_group, parent_group)
        };
        let _glock_lo = self.fs.lock_group(g_lo);
        let _glock_hi = if g_hi != g_lo {
            Some(self.fs.lock_group(g_hi))
        } else {
            None
        };
        {
            let gd = self.fs.snapshot_group_of_inode(parent_inode_num);
            if !directory::remove_entry_if_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                parent_inode_num,
                &my_name,
                self.inode_number,
                &self.fs.block_cache,
            ) {
                return Err(SysError::ENOENT as i32);
            }
        }
        // 持 self 锁: 减 nlink，nlink=0 释放全部资源（self group 锁已在函数顶部一并获取）
        let mut disk = self.disk_inode.lock();
        if disk.i_links_count > 0 {
            disk.i_links_count -= 1;
        }
        self.inner.set_nlink(disk.i_links_count as usize);
        let became_orphan = disk.i_links_count == 0;
        if became_orphan {
            // ★ POSIX unlink-while-open：nlink=0 但文件可能仍被 open（有 fd）。【绝不在此释放 extent/inode】——
            //   只标记 orphan，真正回收推迟到本 inode 最后一个引用（最后一个 open fd）Drop 时（见 impl Drop）。
            //   否则正在读写该文件的 fd 的数据块被释放/复用 → read/write 失败（ENOENT/EIO）→ iozone -t 删
            //   DUMMY 时仍在读的 worker 中途退出 → 屏障少一个 worker → 整机间歇性永久挂（实测根因）。
            self.orphan
                .store(true, core::sync::atomic::Ordering::Release);
            disk.i_dtime = ext4_wall_time_sec();
        }
        let gd = self.fs.snapshot_group_of_inode(self.inode_number);
        inode_table::write_inode(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&gd),
            self.inode_number,
            &disk,
            &self.fs.block_cache,
        );
        drop(disk);
        // [2026-07-26 删·A5] namespace txn 记账已删——顺带消灭这里那个【只为记账而存在】的
        //   get_inode(parent):miss 时会跑一次真磁盘读并把 FilePageCache 永久插进无上限的
        //   inode_cache(审查点名的副作用)。
        // A remaining hard link still names this exact inode/cache instance.
        // Evict only when the last link disappears and open fds pin its Arc.
        if became_orphan {
            self.fs.evict_inode(self.inode_number);
        }
        Ok(0)
    }

    fn remove(&self, name: &str, _mode: InodeMode, target: Arc<dyn Inode>) -> Result<usize, i32> {
        // ★ self=父目录, name=子项 basename
        let target = target
            .downcast_ref::<Ext4NativeInode>()
            .ok_or(SysError::EXDEV as i32)?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(SysError::EXDEV as i32);
        }
        let target_inode_num = target.inode_number;
        // ★ 4.4-fix（AB-BA + 自死锁）：remove 同时改"父目录(self) group"与"目标 inode group"。
        //   前因/后果同 unlink——原先在两点无序分别取锁 → AB-BA；父子同组 → 自死锁。
        //   后果——顶部按 group 升序 + 去重一次性取两锁，全程持有。
        let parent_group = self.fs.superblock.inode_group(self.inode_number);
        let target_group = self.fs.superblock.inode_group(target_inode_num);
        let (g_lo, g_hi) = if parent_group <= target_group {
            (parent_group, target_group)
        } else {
            (target_group, parent_group)
        };
        // ★[unlink-while-open 对齐] 前因——旧实现旁路读 inode 表、nlink=0 时【立即】
        //   free_all_extents+free_inode:若目标仍被 open(fd 持 Arc)或 kswapd 正回刷其脏页,
        //   后续 write_at 会写进已释放甚至已转手的物理块,覆写新主的 extent 叶/数据(跨文件损坏)。
        //   后果——与 unlink() 同构:经 inode_cache 取【同一实例】(先于 group 锁,使其 Drop 发生在
        //   放锁之后),减 nlink 落表,nlink=0 只标 orphan;真正回收推迟到最后一个 Arc Drop——
        //   无人持有时本函数返回时即触发(行为不变),有人持有则自然延迟(POSIX 语义)。
        let _glock_lo = self.fs.lock_group(g_lo);
        let _glock_hi = if g_hi != g_lo {
            Some(self.fs.lock_group(g_hi))
        } else {
            None
        };
        if !self.namespace_live() || !target.namespace_live() {
            return Err(SysError::ENOENT as i32);
        }
        let target_is_dir = directory::mode_to_dirent_type(target.disk_inode.lock().i_mode)
            == directory::EXT4_FT_DIR;
        if target_is_dir {
            // rmdir must validate the name before inspecting/removing the
            // victim because a non-empty result cannot be rolled back.  The
            // compile-hot regular-file unlink path uses the single checked
            // mutation scan below and pays no duplicate directory walk.
            if self.fs.find_entry(self.inode_number, name) != Some(target_inode_num) {
                return Err(SysError::ENOENT as i32);
            }
            let gd = self.fs.snapshot_group_of_inode(target_inode_num);
            if !directory::is_empty_dir(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                target_inode_num,
                &self.fs.block_cache,
            ) {
                return Err(SysError::ENOTEMPTY as i32);
            }
        }
        {
            let gd = self.fs.snapshot_group_of_inode(self.inode_number);
            if !directory::remove_entry_if_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                self.inode_number,
                name,
                target_inode_num,
                &self.fs.block_cache,
            ) {
                return Err(SysError::ENOENT as i32);
            }
        }
        // 对目标 inode 做 unlink 的 inode 端逻辑（target group 锁已在函数顶部一并获取）
        let became_orphan = {
            let mut target_disk = target.disk_inode.lock();
            if target_is_dir {
                // An empty directory loses both `.` and its parent name.
                target_disk.i_links_count = 0;
            } else if target_disk.i_links_count > 0 {
                target_disk.i_links_count -= 1;
            }
            target.inner.set_nlink(target_disk.i_links_count as usize);
            let became_orphan = target_disk.i_links_count == 0;
            if became_orphan {
                target
                    .orphan
                    .store(true, core::sync::atomic::Ordering::Release);
                target_disk.i_dtime = ext4_wall_time_sec();
            }
            let gd = self.fs.snapshot_group_of_inode(target_inode_num);
            inode_table::write_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                target_inode_num,
                &target_disk,
                &self.fs.block_cache,
            );
            became_orphan
        };
        if target_is_dir {
            self.adjust_directory_nlink(-1);
            if let Some(mut gd) = self.fs.lock_group_desc_mut(target_group) {
                gd.dec_used_dirs();
                group_desc::write_group_desc(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    target_group,
                    &gd,
                    &self.fs.block_cache,
                );
            }
        }
        // [2026-07-26 删·A5] namespace txn 记账已删。
        if became_orphan {
            self.fs.evict_inode(target_inode_num);
        }
        Ok(0)
    }

    fn rename(
        &self,
        old_parent: Arc<dyn Inode>,
        old_name: &str,
        new_parent: Arc<dyn Inode>,
        new_name: &str,
        new_inode: Option<Arc<dyn Inode>>,
        noreplace: bool,
    ) -> Result<RenameOutcome, SysError> {
        let old_parent = old_parent
            .downcast_ref::<Ext4NativeInode>()
            .ok_or(SysError::EXDEV)?;
        let new_parent = new_parent
            .downcast_ref::<Ext4NativeInode>()
            .ok_or(SysError::EXDEV)?;
        if !Arc::ptr_eq(&self.fs, &old_parent.fs) || !Arc::ptr_eq(&self.fs, &new_parent.fs) {
            return Err(SysError::EXDEV);
        }
        let victim = match new_inode.as_ref() {
            Some(inode) => {
                let ext4 = inode
                    .downcast_ref::<Ext4NativeInode>()
                    .ok_or(SysError::EXDEV)?;
                if !Arc::ptr_eq(&self.fs, &ext4.fs) {
                    return Err(SysError::EXDEV);
                }
                Some(ext4)
            }
            None => None,
        };
        let old_parent_num = old_parent.inode_number;
        let new_parent_num = new_parent.inode_number;
        let victim_ino = victim.map(|inode| inode.inode_number);
        // Destination growth must enter through the unique runtime inode.  Its
        // resize lock precedes every group lock acquired below.
        let _destination_data_guard = if victim.is_none() {
            let guard = new_parent.data_resize_lock.lock();
            new_parent
                .ensure_canonical_extent_writer()
                .map_err(|error| {
                    if error == SysError::ENOSPC as i32 {
                        SysError::ENOSPC
                    } else {
                        SysError::EIO
                    }
                })?;
            Some(guard)
        } else {
            None
        };

        // Rename touches both parent directories and (when overwriting) the
        // victim inode.  Acquire every distinct group in ascending order.
        let mut groups = vec![
            self.fs.superblock.inode_group(old_parent_num),
            self.fs.superblock.inode_group(new_parent_num),
            self.fs.superblock.inode_group(self.inode_number),
        ];
        if let Some(v) = victim {
            groups.push(self.fs.superblock.inode_group(v.inode_number));
        }
        groups.sort_unstable();
        groups.dedup();
        let mut group_guards = Vec::with_capacity(groups.len());
        for group in groups {
            group_guards.push(self.fs.lock_group(group).ok_or(SysError::EIO)?);
        }

        if !self.namespace_live() || !old_parent.namespace_live() || !new_parent.namespace_live() {
            return Err(SysError::ENOENT);
        }

        // Revalidate both names after serialization.  Never move a different
        // hard link merely because the inode's cached diagnostic path is stale.
        if self.fs.find_entry(old_parent_num, old_name) != Some(self.inode_number) {
            return Err(SysError::ENOENT);
        }
        let victim_now = self.fs.find_entry(new_parent_num, new_name);
        if noreplace && victim_now.is_some() {
            return Err(SysError::EEXIST);
        }
        if victim_now != victim_ino {
            return Err(SysError::EAGAIN);
        }
        if victim_now == Some(self.inode_number) {
            return Ok(RenameOutcome::Noop);
        }

        let source_type = directory::mode_to_dirent_type(self.disk_inode.lock().i_mode);
        let source_is_dir = source_type == directory::EXT4_FT_DIR;
        let victim_type =
            victim.map(|v| directory::mode_to_dirent_type(v.disk_inode.lock().i_mode));
        if let Some(vtype) = victim_type {
            match (source_is_dir, vtype == directory::EXT4_FT_DIR) {
                (true, false) => return Err(SysError::ENOTDIR),
                (false, true) => return Err(SysError::EISDIR),
                _ => {}
            }
        }

        if source_is_dir {
            // Revalidate cycle safety from authoritative `..` links while the
            // VFS rename mutex excludes concurrent ancestry changes.
            let mut cursor = new_parent_num;
            let mut visited = Vec::new();
            loop {
                if cursor == self.inode_number {
                    return Err(SysError::EINVAL);
                }
                if cursor == 2 {
                    break;
                }
                if visited.contains(&cursor) {
                    return Err(SysError::ELOOP);
                }
                visited.push(cursor);
                cursor = self.fs.find_entry(cursor, "..").ok_or(SysError::EIO)?;
            }
        }
        if let Some(v) = victim {
            if victim_type == Some(directory::EXT4_FT_DIR) {
                let gd = self.fs.snapshot_group_of_inode(v.inode_number);
                if !directory::is_empty_dir(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    core::slice::from_ref(&gd),
                    v.inode_number,
                    &self.fs.block_cache,
                ) {
                    return Err(SysError::ENOTEMPTY);
                }
            }
        }

        let installed = match victim {
            Some(_) => {
                let gd = self.fs.snapshot_group_of_inode(new_parent_num);
                directory::replace_entry(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    core::slice::from_ref(&gd),
                    new_parent_num,
                    new_name,
                    self.inode_number,
                    source_type,
                    &self.fs.block_cache,
                )
            }
            None => match new_parent.add_directory_entry_locked(
                new_name,
                self.inode_number,
                source_type,
            ) {
                Ok(_) => true,
                Err(SysError::ENOSPC) => false,
                Err(error) => return Err(error),
            },
        };
        if !installed {
            return Err(match victim {
                Some(_) => SysError::EIO,
                None => SysError::ENOSPC,
            });
        }

        let moved_across_parents = source_is_dir && old_parent_num != new_parent_num;
        if moved_across_parents {
            let source_gd = self.fs.snapshot_group_of_inode(self.inode_number);
            if !directory::replace_dotdot(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&source_gd),
                self.inode_number,
                old_parent_num,
                new_parent_num,
                &self.fs.block_cache,
            ) {
                let new_gd = self.fs.snapshot_group_of_inode(new_parent_num);
                let restored = match victim {
                    Some(v) => directory::replace_entry(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        core::slice::from_ref(&new_gd),
                        new_parent_num,
                        new_name,
                        v.inode_number,
                        victim_type.unwrap_or(directory::EXT4_FT_UNKNOWN),
                        &self.fs.block_cache,
                    ),
                    None => directory::remove_entry(
                        &*self.fs.block_device,
                        &self.fs.superblock,
                        core::slice::from_ref(&new_gd),
                        new_parent_num,
                        new_name,
                        &self.fs.block_cache,
                    ),
                };
                if !restored {
                    log::error!("[ext4 rename] failed to roll back destination after `..` failure");
                }
                return Err(SysError::EIO);
            }
        }

        let old_gd = self.fs.snapshot_group_of_inode(old_parent_num);
        if !directory::remove_entry(
            &*self.fs.block_device,
            &self.fs.superblock,
            core::slice::from_ref(&old_gd),
            old_parent_num,
            old_name,
            &self.fs.block_cache,
        ) {
            // Runtime rollback: destination was installed first so the source
            // name is never lost on an insertion failure.
            let new_gd = self.fs.snapshot_group_of_inode(new_parent_num);
            let dotdot_restored = !moved_across_parents
                || directory::replace_dotdot(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    core::slice::from_ref(&self.fs.snapshot_group_of_inode(self.inode_number)),
                    self.inode_number,
                    new_parent_num,
                    old_parent_num,
                    &self.fs.block_cache,
                );
            let destination_restored = if let Some(v) = victim {
                directory::replace_entry(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    core::slice::from_ref(&new_gd),
                    new_parent_num,
                    new_name,
                    v.inode_number,
                    victim_type.unwrap_or(directory::EXT4_FT_UNKNOWN),
                    &self.fs.block_cache,
                )
            } else {
                directory::remove_entry(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    core::slice::from_ref(&new_gd),
                    new_parent_num,
                    new_name,
                    &self.fs.block_cache,
                )
            };
            if !dotdot_restored || !destination_restored {
                log::error!("[ext4 rename] runtime rollback did not fully restore namespace");
            }
            return Err(SysError::EIO);
        }

        // Directory parent link counts follow the structural transaction:
        // cross-parent source move old--/new++; overwriting a directory new--.
        let victim_is_dir = victim_type == Some(directory::EXT4_FT_DIR);
        let old_delta = if moved_across_parents { -1 } else { 0 };
        let new_delta =
            (if moved_across_parents { 1 } else { 0 }) - (if victim_is_dir { 1 } else { 0 });
        if old_parent_num == new_parent_num {
            old_parent.adjust_directory_nlink(old_delta + new_delta);
        } else {
            old_parent.adjust_directory_nlink(old_delta);
            new_parent.adjust_directory_nlink(new_delta);
        }

        let mut victim_orphaned = false;
        if let Some(v) = victim {
            let mut disk = v.disk_inode.lock();
            if victim_type == Some(directory::EXT4_FT_DIR) {
                disk.i_links_count = 0;
            } else if disk.i_links_count > 0 {
                disk.i_links_count -= 1;
            }
            v.inner.set_nlink(disk.i_links_count as usize);
            victim_orphaned = disk.i_links_count == 0;
            if victim_orphaned {
                v.orphan.store(true, core::sync::atomic::Ordering::Release);
                disk.i_dtime = ext4_wall_time_sec();
            }
            let gd = self.fs.snapshot_group_of_inode(v.inode_number);
            inode_table::write_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                core::slice::from_ref(&gd),
                v.inode_number,
                &disk,
                &self.fs.block_cache,
            );
        }

        if victim_is_dir {
            let victim_group = self.fs.superblock.inode_group(victim_ino.unwrap());
            if let Some(mut gd) = self.fs.lock_group_desc_mut(victim_group) {
                gd.dec_used_dirs();
                super::group_desc::write_group_desc(
                    &*self.fs.block_device,
                    &self.fs.superblock,
                    victim_group,
                    &gd,
                    &self.fs.block_cache,
                );
            }
        }

        drop(group_guards);
        // A rename only needs both parents' directory payload, plus the moved
        // directory's `..` block when crossing parents.  A regular source and
        // a replacement victim need inode-table durability, not a traversal of
        // their complete data extent trees.
        let mut layout_participants = vec![old_parent, new_parent];
        if source_is_dir {
            layout_participants.push(self);
        }
        // [2026-07-26 删·A5] namespace txn 记账(含 metadata_inodes/txn_groups 组装)已删。
        if victim_orphaned {
            if let Some(v) = victim {
                self.fs.evict_inode(v.inode_number);
            }
        }
        let parent_path = new_parent.path.lock().clone();
        *self.path.lock() = match parent_path.as_str() {
            "/" => format!("/{new_name}"),
            _ => format!("{parent_path}/{new_name}"),
        };
        Ok(RenameOutcome::Moved)
    }

    fn clean_cached(&self) -> usize {
        // ★ flush 脏页（关闭/unlink/fsync/kswapd 时 VFS 调用）,返回回写页数
        self.flush_dirty_pages()
    }

    fn clean_cached_budget(&self, budget: usize) -> usize {
        self.flush_dirty_pages_budget(budget)
    }

    fn sync(
        self: Arc<Self>,
        _data_only: bool,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = SysResult> + Send + 'static>,
    > {
        alloc::boxed::Box::pin(async move {
            // Capture and push this inode's page-cache generation first.  The
            // filesystem flush then drains every block-cache generation that
            // precedes the device barrier.  Concurrent later writes may stay
            // dirty without invalidating this completed durability cutoff.
            self.flush_dirty_pages_durable()?;
            if crate::fs::ext4_native::native::flush_all_mounted_async()
                .await
                .is_err()
            {
                return Err(SysError::EIO);
            }
            Ok(0)
        })
    }
}

impl Drop for Ext4NativeInode {
    fn drop(&mut self) {
        // ★ POSIX unlink-while-open：若本 inode 已被 unlink 成 orphan（nlink=0），到这里说明【最后一个
        //   引用（最后一个 open fd / inode_cache 项）正在释放】= 已无人使用，此刻才真正回收 extent + inode。
        //   这保证了"删除一个仍被 open 的文件，其 fd 仍可正常读写直到关闭"的 POSIX 语义，根除 iozone -t
        //   删 DUMMY 时正在读的 worker 失败退出导致的间歇性屏障挂死。orphan 文件无脏页需回刷（已删），
        //   故跳过 flush_dirty_pages，直接回收；非 orphan 走正常脏页回刷。
        if self.orphan.load(core::sync::atomic::Ordering::Acquire) {
            let xattr_block = self.disk_inode.lock().xattr_block();
            // The inode-bitmap deletion must become durable before its last EA
            // block can be reused.  Queueing it in the filesystem-level
            // retirement list gives sync(2) exactly that ordering; immediate
            // release here could expose a still-durable inode pointer to a
            // newly allocated block after a crash.
            self.fs.retire_xattr_ref(xattr_block);
            let mut disk = self.disk_inode.lock();
            extent::free_all_extents(
                &*self.fs.block_device,
                &mut disk,
                &self.fs.superblock,
                &*self.fs,
                &self.fs.block_cache,
            );
            bitmap::free_inode(
                &*self.fs.block_device,
                &self.fs.superblock,
                &*self.fs,
                &self.fs.block_cache,
                self.inode_number,
            );
            return;
        }
        // ★ flush 本 inode 的 FilePageCache 脏页到磁盘，防止数据丢失。
        // 不可替代性: 旧实现无 Drop，cache_write_at 标脏后永不回写，
        // inode 释放时数据全部丢失。本 Drop 确保脏页落盘。
        self.flush_dirty_pages();
    }
}

// ===== 路径解析辅助 =====

/// 拆分 "/a/b/c" → ("/a/b", "c")
fn split_parent(path: &str) -> (String, String) {
    let trimmed = path.trim_end_matches('/');
    if let Some(idx) = trimmed.rfind('/') {
        let parent = if idx == 0 {
            String::from("/")
        } else {
            trimmed[..idx].to_string()
        };
        let name = trimmed[idx + 1..].to_string();
        (parent, name)
    } else {
        (String::from("/"), path.to_string())
    }
}

/// 沿路径从根逐层解析到 inode 号（用 fs.find_entry）。
/// fallback_inode: 目前未使用（解析失败直接返回 None）。
fn resolve_path_to_inode(
    fs: &Arc<super::Ext4FileSystem>,
    path: &str,
    fallback_inode: u32,
) -> Option<u32> {
    if path == "/" || path.is_empty() {
        return Some(2); // ext4 根目录 inode 号固定为 2
    }
    let parts: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut cur_inode: u32 = 2; // 从根开始
    for part in parts {
        // ★ 4.4 只锁 cur_inode 所在 group 的快照（find_entry 只读）
        let gd = fs.snapshot_group_of_inode(cur_inode);
        cur_inode = directory::find_entry(
            &*fs.block_device,
            &fs.superblock,
            core::slice::from_ref(&gd),
            cur_inode,
            part,
            &fs.block_cache,
        )?;
    }
    let _ = fallback_inode;
    Some(cur_inode)
}

// 引用 inode_table / group_desc 模块（避免 rename 冲突）
use super::group_desc;
use super::inode_table;
