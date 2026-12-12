//! FatInode — 实现 VFS Inode trait 的 native FAT inode。
//!
//! 镜像 Ext4NativeInode:per-inode 锁(SpinSmpLock<FatMeta>)保护目录项快照 + FilePageCache +
//! 回 FatFs 的引用。读/缓存机制(read_page_at/cache_read_at/cache_write_at/flush)与 ext4
//! 同构(格式无关);read_data/write_at/lookup/ls/create/truncate/unlink 为 FAT 专属。
//!
//! 身份(ino):稳定地取自目录项的磁盘绝对槽号(entry_offset/32)——空文件→写入后获得首簇,
//! 槽号不变故 ino 不变,inode 缓存与 lookup 始终一致。根目录用固定 ROOT_INO。

extern crate alloc;

use alloc::{format, string::String, sync::Arc, vec::Vec};

use crate::fs::page::{
    cache::FilePageCache,
    page::{Page, PAGE_SIZE},
};
use crate::fs::vfs::inode::InodeMode;
use crate::fs::vfs::{Inode, InodeInner};
use crate::fs::{Kstat, Xstat, XstatMask};
use crate::sync::mutex::SpinSmpLock;
use crate::syscall::{SysError, SysResult};

use super::bpb::Bpb;
use super::{dir, fat, FatFs};

/// 根目录的固定 ino（普通项 ino = entry_offset/32，目录项都在数据区，槽号必远大于 1，不会冲突）。
pub const ROOT_INO: u32 = 1;

/// per-inode 元数据快照（对应磁盘上那条 32 字节目录项）。
#[derive(Clone)]
pub struct FatMeta {
    /// 首簇（0 = 空文件，无数据）。
    pub first_cluster: u32,
    /// 文件大小（目录恒为 0）。
    pub size: u32,
    /// 属性字节（dir::ATTR_DIRECTORY 等）。
    pub attr: u8,
    /// 本项所在父目录的首簇（原地改/删用）。
    pub parent_dir_cluster: u32,
    /// 本 SFN 32 字节记录的磁盘绝对偏移。
    pub entry_offset: u64,
    /// 是否根目录。
    pub is_root: bool,
}

impl FatMeta {
    #[inline]
    pub fn is_dir(&self) -> bool {
        self.attr & dir::ATTR_DIRECTORY != 0
    }
    #[inline]
    fn mode_bits(&self) -> u32 {
        if self.is_dir() {
            0o040755
        } else {
            // FAT 目录项没有 POSIX 执行位。Linux vfat 在未指定 fmask 时把普通
            // 文件呈现为 0777&~022，即 0755；若固定成 0644，盘上现成的 ELF
            // （2023 官方 FAT 镜像及现场注入测试）会被 execve 的 X_OK 检查全部
            // 拒绝。读写权限仍由 VFS/open flags 约束。
            0o100755
        }
    }
}

pub struct FatInode {
    inner: InodeInner,
    ino: u32,
    /// per-inode 锁:目录项快照的读-改-写。
    meta: SpinSmpLock<FatMeta>,
    /// Serialize data growth/cache publication with truncate's mmap gate and
    /// cluster-chain transition.
    data_resize: SpinSmpLock<()>,
    cache: Arc<FilePageCache>,
    fs: Arc<FatFs>,
    path: SpinSmpLock<String>,
}

impl FatInode {
    /// 由 FatFs::get_inode 调用（保证唯一实例）。
    pub fn new(fs: Arc<FatFs>, ino: u32, meta: FatMeta, path: &str) -> Arc<Self> {
        let mode = InodeMode::from_bits_truncate(meta.mode_bits());
        let inner = InodeInner::new(None, mode, meta.size as usize);
        inner.set_nlink(1);
        let cache = Arc::new(FilePageCache::new());
        Arc::new(Self {
            inner,
            ino,
            meta: SpinSmpLock::new(meta),
            data_resize: SpinSmpLock::new(()),
            cache,
            fs,
            path: SpinSmpLock::new(String::from(path)),
        })
    }

    /// 构造根目录 inode（first_cluster = root_cluster）。
    pub fn new_root(fs: Arc<FatFs>, path: &str) -> Arc<Self> {
        let meta = FatMeta {
            first_cluster: fs.bpb.root_cluster,
            size: 0,
            attr: dir::ATTR_DIRECTORY,
            parent_dir_cluster: fs.bpb.root_cluster,
            entry_offset: 0,
            is_root: true,
        };
        Self::new(fs, ROOT_INO, meta, path)
    }

    #[inline]
    fn bpb(&self) -> &Bpb {
        &self.fs.bpb
    }

    /// 读文件数据（跟簇链 + 块缓存，命中不碰设备锁）。
    fn read_data(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        let (first_cluster, size) = {
            let m = self.meta.lock();
            (m.first_cluster, m.size as usize)
        };
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let bpb = self.bpb();
        let bdev = &*self.fs.block_device;
        let cache = &self.fs.block_cache;
        let cluster_size = bpb.cluster_size as usize;
        let bps = bpb.bytes_per_sector as usize;
        let max_read = core::cmp::min(buf.len(), size - offset);
        let mut total = 0;
        while total < max_read {
            let cur = offset + total;
            let logical_cluster = cur / cluster_size;
            let in_cluster = cur % cluster_size;
            let sector_in_cluster = in_cluster / bps;
            let off_in_sector = in_cluster % bps;
            let chunk = core::cmp::min(bps - off_in_sector, max_read - total);
            if let Some(cl) = fat::nth_cluster(bdev, cache, bpb, first_cluster, logical_cluster) {
                let sec = bpb.cluster_to_sector(cl) + sector_in_cluster as u64;
                let data = cache.read_block(bdev, sec);
                buf[total..total + chunk]
                    .copy_from_slice(&data[off_in_sector..off_in_sector + chunk]);
            } else {
                for b in &mut buf[total..total + chunk] {
                    *b = 0;
                }
            }
            total += chunk;
        }
        Ok(total)
    }

    /// flush 本 inode 的 FilePageCache 脏页（Drop / clean_cached）。仅回写到文件大小内的有效字节。
    fn flush_dirty_pages(&self) -> usize {
        let file_size = self.inner.size();
        let dirty = self.cache.snapshot_all_dirty();
        let dirty_count = dirty.len();
        for (offset, page, generation) in dirty {
            let valid = if offset >= file_size {
                0
            } else {
                core::cmp::min(PAGE_SIZE, file_size - offset)
            };
            if valid > 0 {
                let slice = page.get_slice::<u8>();
                if Inode::write_at(self, offset, &slice[..valid]).is_ok() {
                    page.set_clean_if_generation(generation);
                }
            } else {
                page.set_clean_if_generation(generation);
            }
        }
        dirty_count
    }

    fn flush_dirty_pages_budget(&self, budget: usize) -> usize {
        let limit = budget.min(32);
        if limit == 0 {
            return 0;
        }
        let file_size = self.inner.size();
        let mut dirty: Vec<(usize, Arc<Page>, usize)> = Vec::with_capacity(limit);
        {
            let pages_map = self.cache.get_pages();
            let pages = pages_map.rlock();
            dirty.extend(
                pages
                    .iter()
                    .filter(|(_, page)| page.is_dirty())
                    .take(limit)
                    .map(|(&offset, page)| (offset, page.clone(), page.dirty_generation())),
            );
        }
        let attempted = dirty.len();
        for (offset, page, generation) in dirty {
            let valid = file_size.saturating_sub(offset).min(PAGE_SIZE);
            if valid > 0 {
                let slice = page.get_slice::<u8>();
                if Inode::write_at(self, offset, &slice[..valid]).is_ok() {
                    page.set_clean_if_generation(generation);
                }
            } else {
                page.set_clean_if_generation(generation);
            }
        }
        attempted
    }
}

impl Inode for FatInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn statfs(&self) -> crate::fs::StatFs {
        let free_clusters = self.fs.fat_allocator.lock().free_count;
        let free_clusters = if free_clusters == u32::MAX {
            0
        } else {
            free_clusters as u64
        };
        let cluster_size = self.fs.bpb.cluster_size as i64;
        crate::fs::StatFs {
            f_type: 0x4d44,
            f_bsize: cluster_size,
            f_blocks: self.fs.bpb.total_clusters as u64,
            f_bfree: free_clusters,
            f_bavail: free_clusters,
            f_files: 0,
            f_ffree: 0,
            f_fsid: [0; 2],
            f_namelen: 255,
            f_frsize: cluster_size as isize,
            f_flags: 0,
            f_spare: [0; 4],
        }
    }

    fn lookup(&self, name: &str) -> Option<Arc<dyn Inode>> {
        let dir_cluster = self.meta.lock().first_cluster;
        let bpb = self.bpb();
        let bdev = &*self.fs.block_device;
        let cache = &self.fs.block_cache;
        let e = dir::find_entry(bdev, cache, bpb, dir_cluster, name)?;
        let ino = (e.entry_offset / 32) as u32;
        let meta = FatMeta {
            first_cluster: e.first_cluster,
            size: e.size,
            attr: e.attr,
            parent_dir_cluster: dir_cluster,
            entry_offset: e.entry_offset,
            is_root: false,
        };
        let full_path = format!("{}/{}", &*self.path.lock(), name);
        Some(self.fs.clone().get_inode(ino, meta, &full_path) as Arc<dyn Inode>)
    }

    fn ls(&self) -> Vec<String> {
        let dir_cluster = self.meta.lock().first_cluster;
        dir::read_dir(
            &*self.fs.block_device,
            &self.fs.block_cache,
            self.bpb(),
            dir_cluster,
        )
        .into_iter()
        .map(|e| e.name)
        .filter(|n| n != "." && n != "..")
        .collect()
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
        self.read_data(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        if buf.is_empty() {
            return Ok(0);
        }
        let _data_guard = self.data_resize.lock();
        let bpb = self.bpb();
        let bdev = &*self.fs.block_device;
        let cache = &self.fs.block_cache;
        let cluster_size = bpb.cluster_size as usize;
        let bps = bpb.bytes_per_sector as usize;

        let (mut first_cluster, old_size, entry_offset, is_root) = {
            let m = self.meta.lock();
            (m.first_cluster, m.size as usize, m.entry_offset, m.is_root)
        };

        let end = offset + buf.len();
        let clusters_needed = end.div_ceil(cluster_size) as u32;

        // ── 在分配器锁内增长簇链到 clusters_needed ──（meta 锁此时未持有，满足 fat→meta 序）
        // ★ 异步化注：此段持 fat_allocator 锁跨 follow_chain/alloc_cluster 的块 I/O。这些 I/O 恒同步——
        //   SpinSmpLock guard 是 !Send，跨 await 硬编译失败；强行放锁会引入 alloc_cluster 的 TOCTOU
        //   （两任务同读同一空闲簇→双重分配/簇链损坏）。分配/元数据故永远同步；唯一可异步化的是下方不持锁的数据写。
        {
            let mut alloc = self.fs.fat_allocator.lock();
            let mut chain = if first_cluster >= 2 {
                fat::follow_chain(bdev, cache, bpb, first_cluster)
            } else {
                Vec::new()
            };
            let mut grew = false;
            while (chain.len() as u32) < clusters_needed {
                let prev = chain.last().copied();
                let new_cl = match alloc.alloc_cluster(bdev, cache, bpb, prev) {
                    Some(c) => c,
                    None => break,
                };
                if chain.is_empty() {
                    first_cluster = new_cl;
                }
                chain.push(new_cl);
                grew = true;
            }
            if grew {
                fat::write_fsinfo(bdev, cache, bpb, alloc.next_free, alloc.free_count);
            }
        }

        // ── 按扇区写入数据 ──
        let mut written = 0;
        while written < buf.len() {
            let cur = offset + written;
            let logical_cluster = cur / cluster_size;
            let in_cluster = cur % cluster_size;
            let sector_in_cluster = in_cluster / bps;
            let off_in_sector = in_cluster % bps;
            let chunk = core::cmp::min(bps - off_in_sector, buf.len() - written);
            let cl = match fat::nth_cluster(bdev, cache, bpb, first_cluster, logical_cluster) {
                Some(c) => c,
                None => break,
            };
            let sec = bpb.cluster_to_sector(cl) + sector_in_cluster as u64;
            let src = written;
            // ★ 异步化注：此 modify_block 不持任何 FS 锁，是【将来上真机后唯一可安全 async 化的数据点】
            //   （改走 block_cache.write_block_async）。前提见 block_cache 顶注与 mmio_blk io_busy 注。
            cache.modify_block(bdev, sec, |d| {
                d[off_in_sector..off_in_sector + chunk].copy_from_slice(&buf[src..src + chunk]);
            });
            written += chunk;
        }

        // ── 更新大小 + 原地改目录项 ──
        let new_size = core::cmp::max(old_size, offset + written);
        {
            let mut m = self.meta.lock();
            m.first_cluster = first_cluster;
            m.size = new_size as u32;
        }
        self.inner.set_size(new_size);
        if !is_root {
            dir::update_entry(
                bdev,
                cache,
                bpb,
                entry_offset,
                first_cluster,
                new_size as u32,
            );
        }
        Ok(written)
    }

    fn cache(&self) -> Option<Arc<FilePageCache>> {
        Some(self.cache.clone())
    }

    fn read_page_at(self: Arc<Self>, offset: usize) -> Option<Arc<Page>> {
        let file_size = self.inner.size();
        if offset >= file_size {
            return None;
        }
        let page_cache = self.cache.clone();
        // ★ single-flight 填充：命中复用、miss 占位由 leader 读盘 / follower 等就绪，消除并发丢写/读放大。
        // ★[优雅 OOM] 帧枯竭返回 None(缺页而非 panic)。
        let page = page_cache.get_or_fill(offset, |buf| {
            let _ = self.read_data(offset, buf);
        })?;
        page_cache.update_end(offset + PAGE_SIZE);
        Some(page)
    }

    fn cache_read_at(self: Arc<Self>, offset: usize, buf: &mut [u8]) -> Result<usize, i32> {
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
            // ★ single-flight 填充(读路径)：消除并发同 offset 各读盘 + 覆盖式 insert。
            // ★[优雅 OOM] 帧枯竭：已读到数据先返回部分读，否则降级 ENOMEM，不 panic。
            let page = match cache.get_or_fill(page_offset, |b| {
                let _ = self.read_data(page_offset, b);
            }) {
                Some(p) => p,
                None if total_read > 0 => return Ok(total_read),
                None => return Err(SysError::ENOMEM as i32),
            };
            cache.update_end(page_offset + PAGE_SIZE);
            let buf_read = core::cmp::min(
                core::cmp::min(max_end - current_offset, buf.len() - total_read),
                PAGE_SIZE - in_page_offset,
            );
            let read = page.read_at(in_page_offset, &mut buf[total_read..total_read + buf_read]);
            total_read += read;
            current_offset += read;
        }
        Ok(total_read)
    }

    fn cache_write_at(self: Arc<Self>, offset: usize, buf: &[u8]) -> Result<usize, i32> {
        let _data_guard = self.data_resize.lock();
        let cache = self.cache.clone();
        let mut total_write = 0;
        let mut current_offset = offset;
        while total_write < buf.len() {
            let page_offset = current_offset / PAGE_SIZE * PAGE_SIZE;
            let in_page_offset = current_offset % PAGE_SIZE;
            // ★ single-flight 填充(RMW 写路径)：miss 由 leader 读盘补全整页，根治并发覆盖丢写。
            // ★[优雅 OOM] 帧枯竭：已写入的先返回部分写，否则降级 ENOMEM，不 panic。
            let page = match cache.get_or_fill(page_offset, |b| {
                let _ = self.read_data(page_offset, b);
            }) {
                Some(p) => p,
                None if total_write > 0 => break,
                None => return Err(SysError::ENOMEM as i32),
            };
            let write_size = core::cmp::min(PAGE_SIZE - in_page_offset, buf.len() - total_write);
            page.write_at(in_page_offset, &buf[total_write..total_write + write_size]);
            page.set_dirty();
            cache.update_end(page_offset + in_page_offset + write_size);
            total_write += write_size;
            current_offset += write_size;
        }
        let new_end = offset + total_write;
        if new_end > self.inner.size() {
            self.inner.set_size(new_end);
        }
        Ok(total_write)
    }

    fn create(&self, name: &str, mode: InodeMode) -> Result<Arc<dyn Inode>, SysError> {
        let bpb = self.bpb();
        let bdev = &*self.fs.block_device;
        let cache = &self.fs.block_cache;
        let is_dir = mode.contains(InodeMode::DIR);
        let parent_cluster = self.meta.lock().first_cluster;

        let (entry_off, child_first_cluster) = {
            let mut alloc = self.fs.fat_allocator.lock();
            let child_first_cluster = if is_dir {
                let cl = alloc
                    .alloc_cluster(bdev, cache, bpb, None)
                    .ok_or(SysError::ENOSPC)?;
                dir::zero_cluster(bdev, cache, bpb, cl);
                dir::init_dir_cluster(bdev, cache, bpb, cl, parent_cluster);
                cl
            } else {
                0
            };
            let attr = if is_dir {
                dir::ATTR_DIRECTORY
            } else {
                dir::ATTR_ARCHIVE
            };
            let off = dir::add_entry(
                bdev,
                cache,
                bpb,
                &mut alloc,
                parent_cluster,
                name,
                attr,
                child_first_cluster,
                0,
            )
            .ok_or(SysError::ENOSPC)?;
            fat::write_fsinfo(bdev, cache, bpb, alloc.next_free, alloc.free_count);
            (off, child_first_cluster)
        };

        let ino = (entry_off / 32) as u32;
        let meta = FatMeta {
            first_cluster: child_first_cluster,
            size: 0,
            attr: if is_dir {
                dir::ATTR_DIRECTORY
            } else {
                dir::ATTR_ARCHIVE
            },
            parent_dir_cluster: parent_cluster,
            entry_offset: entry_off,
            is_root: false,
        };
        let path = format!("{}/{}", &*self.path.lock(), name);
        Ok(self.fs.clone().get_inode(ino, meta, &path) as Arc<dyn Inode>)
    }

    fn truncate(&self, size: usize) -> Result<usize, SysError> {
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
        let previous_size = self.inner.size();
        let bpb = self.bpb();
        let bdev = &*self.fs.block_device;
        let cache = &self.fs.block_cache;
        let cluster_size = bpb.cluster_size as usize;
        let (first_cluster, entry_offset, is_root) = {
            let m = self.meta.lock();
            (m.first_cluster, m.entry_offset, m.is_root)
        };
        let keep_clusters = size.div_ceil(cluster_size) as u32;
        if first_cluster >= 2 {
            let mut alloc = self.fs.fat_allocator.lock();
            if keep_clusters == 0 {
                alloc.free_chain(bdev, cache, bpb, first_cluster);
            } else {
                alloc.truncate_chain(bdev, cache, bpb, first_cluster, keep_clusters);
            }
            fat::write_fsinfo(bdev, cache, bpb, alloc.next_free, alloc.free_count);
        }
        let new_first = if keep_clusters == 0 { 0 } else { first_cluster };
        {
            let mut m = self.meta.lock();
            m.first_cluster = new_first;
            m.size = size as u32;
        }
        self.inner.set_size(size);
        if size < previous_size {
            self.cache.truncate(size);
        } else {
            self.cache.update_end(size);
        }
        if !is_root {
            dir::update_entry(bdev, cache, bpb, entry_offset, new_first, size as u32);
        }
        if shrinking {
            self.cache.finish_mmap_truncate();
        }
        Ok(size)
    }

    fn getattr(&self) -> Kstat {
        let m = self.meta.lock();
        // ★ size-lag fix（同 ext4）：cache_write_at 只更新 inner.size、meta.size 要等 flush；
        //   getattr 须返回实时 size，否则刚缓存写完做 SEEK_END 会按旧 size 下溢 → lseek -1024。
        let size = core::cmp::max(m.size as u64, self.inner.size() as u64) as i64;
        Kstat {
            st_dev: 0,
            st_ino: self.ino as u64,
            st_mode: m.mode_bits(),
            st_nlink: 1,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            _pad0: 0,
            st_size: size,
            st_blksize: self.bpb().cluster_size as i32,
            _pad1: 0,
            st_blocks: (size + 511) / 512,
            st_atime_sec: 0,
            st_atime_nsec: 0,
            st_mtime_sec: 0,
            st_mtime_nsec: 0,
            st_ctime_sec: 0,
            st_ctime_nsec: 0,
        }
    }

    fn getxattr(&self, _mask: XstatMask) -> Xstat {
        let mut xstat: Xstat = unsafe { core::mem::zeroed() };
        let m = self.meta.lock();
        xstat.stx_mask = XstatMask::STATX_BASIC_STATS.bits;
        xstat.stx_blksize = self.bpb().cluster_size;
        xstat.stx_nlink = 1;
        xstat.stx_mode = m.mode_bits() as u16;
        xstat.stx_ino = self.ino as u64;
        let live = core::cmp::max(m.size as u64, self.inner.size() as u64); // size-lag fix（同 getattr）
        xstat.stx_size = live;
        xstat.stx_blocks = (live + 511) / 512;
        xstat
    }

    // FAT32 has no native extended-attribute storage.  Returning success via
    // InodeInner's transient table made attributes disappear after inode cache
    // eviction and falsely advertised on-disk support.
    fn set_xattr(&self, _name: &str, _value: &[u8], _flags: i32) -> SysResult {
        Err(SysError::EOPNOTSUPP)
    }

    fn get_xattr(&self, _name: &str) -> Result<Vec<u8>, SysError> {
        Err(SysError::EOPNOTSUPP)
    }

    fn list_xattr(&self) -> Result<Vec<u8>, SysError> {
        Ok(Vec::new())
    }

    fn remove_xattr(&self, _name: &str) -> SysResult {
        Err(SysError::EOPNOTSUPP)
    }

    fn unlink(&self) -> Result<usize, i32> {
        let (first_cluster, parent_dir_cluster, entry_offset, is_root) = {
            let m = self.meta.lock();
            (
                m.first_cluster,
                m.parent_dir_cluster,
                m.entry_offset,
                m.is_root,
            )
        };
        if is_root {
            return Err(-1);
        }
        let bpb = self.bpb();
        let bdev = &*self.fs.block_device;
        let cache = &self.fs.block_cache;
        dir::remove_entry(bdev, cache, bpb, parent_dir_cluster, entry_offset);
        if first_cluster >= 2 {
            let mut alloc = self.fs.fat_allocator.lock();
            alloc.free_chain(bdev, cache, bpb, first_cluster);
            fat::write_fsinfo(bdev, cache, bpb, alloc.next_free, alloc.free_count);
        }
        self.fs.evict_inode(self.ino);
        Ok(0)
    }

    fn remove(&self, name: &str, _mode: InodeMode, target: Arc<dyn Inode>) -> Result<usize, i32> {
        let target = target
            .downcast_ref::<FatInode>()
            .ok_or(SysError::EXDEV as i32)?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(SysError::EXDEV as i32);
        }
        let target_meta = target.meta.lock().clone();
        if target_meta.is_root {
            return Err(SysError::EBUSY as i32);
        }
        let dir_cluster = self.meta.lock().first_cluster;
        let bpb = self.bpb();
        let bdev = &*self.fs.block_device;
        let cache = &self.fs.block_cache;
        let e = match dir::find_entry(bdev, cache, bpb, dir_cluster, name) {
            Some(e) => e,
            None => return Err(SysError::ENOENT as i32),
        };
        // Bind the removal to the exact looked-up object.  A mount overlay or
        // unlink/link ABA must never make a stale VFS dentry delete a different
        // on-disk FAT entry that happens to reuse the same name.
        if target_meta.parent_dir_cluster != dir_cluster
            || target_meta.entry_offset != e.entry_offset
            || target_meta.first_cluster != e.first_cluster
        {
            return Err(SysError::ENOENT as i32);
        }
        dir::remove_entry(bdev, cache, bpb, dir_cluster, e.entry_offset);
        if e.first_cluster >= 2 {
            let mut alloc = self.fs.fat_allocator.lock();
            alloc.free_chain(bdev, cache, bpb, e.first_cluster);
            fat::write_fsinfo(bdev, cache, bpb, alloc.next_free, alloc.free_count);
        }
        self.fs.evict_inode((e.entry_offset / 32) as u32);
        Ok(0)
    }

    fn clean_cached(&self) -> usize {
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
            self.flush_dirty_pages();
            self.fs.flush_all_async().await.map_err(|_| SysError::EIO)?;
            Ok(0)
        })
    }
}

impl Drop for FatInode {
    fn drop(&mut self) {
        let _ = self.flush_dirty_pages();
    }
}
