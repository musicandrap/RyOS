//! 页缓存
//! 每个 inode 各自持有一份页缓存。
//! 待办：1. 用基数树（radix tree）来维护“偏移 -> 页”的映射；
//! 2. 实现预读（read ahead）。

use core::{
    cmp,
    future::Future,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

use crate::{
    fs::vfs::Inode,
    sync::mutex::{SpinSmpLock, SpinSmpRwLock},
};
use alloc::{collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
// use hashbrown::HashMap;
use log::info;

use super::page::{Page, PAGE_SIZE};

/// 顺序预读单步增量(页)：检测到顺序流后，预读窗口每次按此步长增大。
const READAHEAD_STEP_PAGES: usize = 4;
/// 顺序预读窗口上限(页)：32KiB，足够覆盖 iozone 类小文件顺序流，又不至于读放大。
const READAHEAD_MAX_PAGES: usize = 8;

const RA_POLICY_NORMAL: u8 = 0;
const RA_POLICY_RANDOM: u8 = 1;
const RA_POLICY_SEQUENTIAL: u8 = 2;

pub struct FilePageCache {
    /// 由文件偏移（须页对齐）映射到对应的缓存页。
    /// TODO：当前借助 BTreeMap 让回刷按偏移从低到高进行，
    /// 以规避 “Seek Beyond file size” 的问题；文件系统是否应当支持这种情形仍待确认。
    // Page-cache hits dominate compiler workloads and many workers map the
    // same toolchain files concurrently.  Read/write locking keeps lookup,
    // fault-around and writeback snapshots parallel; only membership changes
    // (fill publication, truncate and reclaim) take the write side.
    pages: SpinSmpRwLock<BTreeMap<usize, Arc<Page>>>,
    /// EOF 所在位置。
    /// 记录它是为了避免无休止地读取；
    /// 需要留意：缓存写入可能撑大文件，因此该值届时也要随之更新。
    end: AtomicUsize,
    /// [预读] 上一次触发读盘(miss)的页偏移：用于判定本次访问是否顺序衔接(off == prev+PAGE)。
    ra_prev: AtomicUsize,
    /// [预读] 当前顺序预读窗口(页)：顺序流时按步长增长至上限，随机访问归零(零预取、不伤随机)。
    ra_window: AtomicUsize,
    /// Active POSIX fadvise read pattern.  This is inode-cache state because
    /// the actual readahead decision lives here rather than in a pathname or
    /// descriptor wrapper.  Advice remains advisory, but is never a no-op.
    ra_policy: AtomicU8,
    /// While truncate is invalidating page tables and retiring extents, no
    /// new file fault may install a page at or beyond this byte ceiling.
    /// `usize::MAX` means no transition.  This closes the gap between the
    /// cross-mm TLB shootdown and publication of the inode's new size.
    mmap_truncate_limit: AtomicUsize,
    /// Serializes the full gate→reverse-map→filesystem→cache truncate
    /// transition.  It is deliberately independent from each filesystem's
    /// data lock because reverse-map invalidation must happen before taking a
    /// lock which an in-flight page fault may need.
    mmap_truncate_gate: SpinSmpLock<()>,
    /// Workingset-style eviction shadows keyed by file offset.  Keeping the
    /// key is what lets cachestat obey its requested byte range instead of
    /// returning one inode-wide lifetime counter.
    eviction_shadows: SpinSmpLock<BTreeMap<usize, u64>>,
}

/// 保证 async single-flight leader 被取消时也会收尾占位页。若没有这个
/// guard，一个在块 I/O 中退出的进程会把 ready=false 页永久留在 map 内，
/// 同文件同偏移的所有后续读取都将永久挂起。
struct AsyncFillGuard<'a> {
    cache: &'a FilePageCache,
    offset: usize,
    page: Arc<Page>,
    armed: bool,
}

impl AsyncFillGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AsyncFillGuard<'_> {
    fn drop(&mut self) {
        if !self.armed || self.page.is_ready() {
            return;
        }
        let removed = {
            let mut pages = self.cache.pages.wlock();
            if pages
                .get(&self.offset)
                .is_some_and(|resident| Arc::ptr_eq(resident, &self.page))
            {
                pages.remove(&self.offset)
            } else {
                None
            }
        };
        if removed.is_some() {
            crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(1);
        }
        drop(removed);
        // truncate 可能已先摘掉 map 强引用，但其它 follower 仍持有同一页；
        // 无论本 guard 是否亲自 remove，都必须发布失败来唤醒它们。
        self.page.set_fill_failed();
    }
}

impl Drop for FilePageCache {
    fn drop(&mut self) {
        // Pages that leave through truncate/reclaim are accounted there.  When
        // the cache itself dies, retire exactly the pages still owned by its map.
        // Move them out so Page/frame destruction happens without the pages lock.
        let remaining = {
            let mut pages = self.pages.wlock();
            core::mem::take(&mut *pages)
        };
        crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(remaining.len());
        drop(remaining);
    }
}

impl FilePageCache {
    /// Number of resident cache pages.  SysV `SHM_INFO` uses this read-only
    /// snapshot for `shm_rss`; no page or cache lock escapes the call.
    pub fn resident_pages(&self) -> usize {
        self.pages.rlock().len()
    }
    /// 构造一份新的页缓存
    pub fn new() -> Self {
        Self {
            pages: SpinSmpRwLock::new(BTreeMap::new()),
            end: AtomicUsize::new(0usize),
            ra_prev: AtomicUsize::new(usize::MAX), // MAX 表示尚无历史，首次访问必判为非顺序
            ra_window: AtomicUsize::new(0usize),
            ra_policy: AtomicU8::new(RA_POLICY_NORMAL),
            mmap_truncate_limit: AtomicUsize::new(usize::MAX),
            mmap_truncate_gate: SpinSmpLock::new(()),
            eviction_shadows: SpinSmpLock::new(BTreeMap::new()),
        }
    }

    pub fn lock_mmap_truncate(&self) -> impl core::ops::DerefMut<Target = ()> + '_ {
        self.mmap_truncate_gate.lock()
    }

    /// Close the mmap fault gate before walking every process page table.
    pub fn begin_mmap_truncate(&self, size: usize) {
        // The partial EOF page is detached too, so zero_from cannot race a
        // stale writable PTE.  Temporarily reject that page until truncate
        // publishes its zeroed tail and calls finish_mmap_truncate.
        let page_floor = size & !(PAGE_SIZE - 1);
        self.mmap_truncate_limit
            .store(page_floor, Ordering::Release);
    }

    /// Reopen mmap faults after inode size/extents and cache residency have
    /// reached the same post-truncate state.
    pub fn finish_mmap_truncate(&self) {
        self.mmap_truncate_limit
            .store(usize::MAX, Ordering::Release);
    }

    /// Revalidated by the authoritative page-fault mapper immediately before
    /// it calls `read_page_at`; async misses rerun that mapper after await.
    pub fn mmap_fault_allowed(&self, offset: usize) -> bool {
        offset < self.mmap_truncate_limit.load(Ordering::Acquire)
    }
    /// 取得缓存内部的页映射结构
    pub fn get_pages(&self) -> &SpinSmpRwLock<BTreeMap<usize, Arc<Page>>> {
        &self.pages
    }
    /// 按文件偏移取出对应的缓存页
    pub fn get_page(&self, offset: usize) -> Option<Arc<Page>> {
        assert!(offset % PAGE_SIZE == 0);
        self.pages.rlock().get(&offset).cloned()
    }

    /// Apply the three access patterns which the current page-cache can
    /// represent faithfully.  RANDOM disables speculative fills;
    /// SEQUENTIAL starts at the full bounded window; NORMAL restores the
    /// adaptive detector.  Range-specific NOREUSE requires page generations
    /// and is therefore deliberately not represented here.
    pub fn set_readahead_advice(&self, advice: i32) -> Result<(), ()> {
        let policy = match advice {
            0 => RA_POLICY_NORMAL,
            1 => RA_POLICY_RANDOM,
            2 => RA_POLICY_SEQUENTIAL,
            _ => return Err(()),
        };
        self.ra_policy.store(policy, Ordering::Release);
        self.ra_prev.store(usize::MAX, Ordering::Release);
        self.ra_window.store(
            if policy == RA_POLICY_SEQUENTIAL {
                READAHEAD_MAX_PAGES
            } else {
                0
            },
            Ordering::Release,
        );
        Ok(())
    }

    /// Discard only complete, clean, ready and unmapped pages wholly covered
    /// by [start, end). Dirty or externally-owned pages are intentionally
    /// retained, matching POSIX_FADV_DONTNEED's advisory contract without
    /// risking lost mmap/writeback data.
    pub fn evict_clean_range(&self, start: usize, end: usize) -> usize {
        const BATCH: usize = 64;
        let first = start.saturating_add(PAGE_SIZE - 1) / PAGE_SIZE * PAGE_SIZE;
        let last = end / PAGE_SIZE * PAGE_SIZE;
        if first >= last {
            return 0;
        }
        let mut total = 0usize;
        loop {
            let mut offsets = Vec::with_capacity(BATCH);
            let mut removed = Vec::with_capacity(BATCH);
            {
                let pages = self.pages.rlock();
                offsets.extend(
                    pages
                        .range(first..last)
                        .filter(|(_, page)| page.is_ready())
                        .filter(|(_, page)| !page.is_dirty())
                        .filter(|(_, page)| page.frame.get_owners() == 1)
                        .filter(|(_, page)| Arc::strong_count(page) == 1)
                        .take(BATCH)
                        .map(|(&offset, _)| offset),
                );
            }
            {
                let mut pages = self.pages.wlock();
                for offset in offsets {
                    let removable = pages.get(&offset).is_some_and(|page| {
                        page.is_ready()
                            && !page.is_dirty()
                            && page.frame.get_owners() == 1
                            && Arc::strong_count(page) == 1
                    });
                    if removable {
                        if let Some(page) = pages.remove(&offset) {
                            removed.push(page);
                        }
                    }
                }
            }
            let count = removed.len();
            crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(count);
            drop(removed);
            total += count;
            if count < BATCH {
                break;
            }
        }
        total
    }

    /// Cheap fsync gate: a cached page whose frame has more than the cache's
    /// own tracker reference is currently installed in at least one page
    /// table (temporary Page Arc clones do not alter frame ownership).  Most
    /// compiler output files are never mmap(MAP_SHARED), so this avoids a
    /// system-wide task/VMA scan on their frequent fsync calls.
    pub fn has_mapped_frames(&self) -> bool {
        self.pages
            .rlock()
            .values()
            .any(|page| page.frame.get_owners() > 1)
    }

    /// Snapshot an explicit, bounded set of already-ready pages under one map
    /// lock.  Fault-around uses this after a primary file-page fault: it must
    /// neither install placeholders nor allocate frames or issue I/O, and it
    /// should not reacquire the same cache lock once for every neighboring
    /// page.  Missing/filling/failed pages are simply omitted.
    /// ★[2026-07-27 N次下潜→1次range] 调用方(fault-around)的候选偏移升序且近乎连续,
    ///   原实现每个偏移各做一次 BTreeMap 全深度 get(struct2 实测本函数占内核指令 5.6%)。
    ///   改为一次 range 下潜 + 有序游标配对:树内顺序迭代每步只走兄弟/父子指针,
    ///   31 个候选从 31 次下潜降到 1 次。偏移有洞(已装叶被跳过的候选)由双指针自然跨过。
    pub fn get_ready_pages_into(&self, offsets: &[usize], ready: &mut [Option<Arc<Page>>]) {
        assert_eq!(offsets.len(), ready.len());
        let (Some(&lo), Some(&hi)) = (offsets.first(), offsets.last()) else {
            return;
        };
        debug_assert!(
            offsets.windows(2).all(|w| w[0] < w[1]),
            "候选偏移必须严格升序"
        );
        debug_assert!(offsets.iter().all(|off| off % PAGE_SIZE == 0));
        let pages = self.pages.rlock();
        let mut i = 0usize;
        for (&offset, page) in pages.range(lo..=hi) {
            // 缓存里存在、但不在候选清单上的中间页:游标不动,继续树内顺序迭代跨过。
            while i < offsets.len() && offsets[i] < offset {
                i += 1;
            }
            if i == offsets.len() {
                break;
            }
            if offsets[i] == offset && page.is_ready() {
                ready[i] = Some(page.clone());
                i += 1;
            }
        }
    }

    /// Snapshot every page dirty at the start of this operation without ever
    /// growing a Vec under the page-map lock.  Heap growth can enter direct
    /// reclaim, which may call `evict_pages` on this same cache; allocating
    /// while holding either side of `pages` would therefore recurse forever.
    pub fn snapshot_all_dirty(&self) -> Vec<(usize, Arc<Page>, usize)> {
        let count = self
            .pages
            .rlock()
            .values()
            .filter(|page| page.is_dirty())
            .count();
        let mut dirty = Vec::with_capacity(count);
        if count == 0 {
            return dirty;
        }
        let pages = self.pages.rlock();
        for (&offset, page) in pages.iter().filter(|(_, page)| page.is_dirty()).take(count) {
            dirty.push((offset, page.clone(), page.dirty_generation()));
        }
        dirty
    }

    /// 获取已有页，或为 miss 安装一张未就绪占位页。
    ///
    /// 物理页分配必须发生在 pages 锁外：低帧时分配器会进入 direct reclaim，而 reclaim 会调用
    /// 本 cache 的 evict_pages 再取同一把锁。旧实现把 Page::new 放在锁内，正是 BuildStorm
    /// 帧枯竭时同 hart 递归锁 panic 的完整路径。
    ///
    /// ★[优雅 OOM] 帧枯竭(`Page::try_new` 返回 None，含 death-row 自缴)时【不再 panic 整机】，
    /// 而是返回 `None`，由 get_or_fill[_ra][_async] 逐层上抛，最终在读写文件路径降级成
    /// `SysError::ENOMEM`，让系统干净收尾而不是零分崩溃。
    fn get_or_insert_placeholder(&self, offset: usize) -> Option<(Arc<Page>, bool)> {
        if let Some(hit) = self.get_page(offset) {
            #[cfg(feature = "diag")]
            if hit.is_ready() {
                crate::diag::wide::PC_HIT_READY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            } else {
                crate::diag::wide::PC_HIT_INFLIGHT
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            return Some((hit, false));
        }

        let fresh = match Page::try_new(offset) {
            Some(page) => page,
            None => {
                // 分配期间另一核可能已安装 leader；先复查，避免把可用的 single-flight 误报成 OOM。
                if let Some(hit) = self.get_page(offset) {
                    return Some((hit, false));
                }
                // 真·帧枯竭：向上返回 None(而非 panic)，调用者降级 ENOMEM。
                return None;
            }
        };

        let mut guard = self.pages.wlock();
        if let Some(hit) = guard.get(&offset) {
            let hit = hit.clone();
            #[cfg(feature = "diag")]
            let ready = hit.is_ready();
            drop(guard);
            drop(fresh); // loser 的帧也必须在 pages 锁外归还
            #[cfg(feature = "diag")]
            if ready {
                crate::diag::wide::PC_HIT_READY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            } else {
                crate::diag::wide::PC_HIT_INFLIGHT
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            return Some((hit, false));
        }

        #[cfg(feature = "diag")]
        crate::diag::wide::PC_MISS_COLD.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        guard.insert(offset, fresh.clone());
        self.eviction_shadows.lock().remove(&offset);
        // 与 map 插入处于同一临界区，只做纯原子记账；真正 reclaim 在解锁后触发。
        crate::fs::page::reclaim::PAGE_RECLAIM.account_page_added();
        drop(guard);
        Some((fresh, true))
    }

    /// 按文件偏移把一张【已就绪的完整页】插入缓存（覆盖式）。调用者须保证 page 数据已填好；
    /// 这里统一 set_ready 兜底，确保缓存中不残留 ready=false 的页(否则并发 wait_ready 会死自旋)。
    pub fn insert_page(&self, offset: usize, page: Arc<Page>) {
        assert!(offset % PAGE_SIZE == 0);
        page.set_ready();
        let mut guard = self.pages.wlock();
        let replaced = guard.insert(offset, page);
        self.eviction_shadows.lock().remove(&offset);
        let inserted = replaced.is_none();
        if inserted {
            crate::fs::page::reclaim::PAGE_RECLAIM.account_page_added();
        }
        drop(guard);
        drop(replaced); // 被覆盖页的 frame 在 pages 锁外释放
        if inserted {
            crate::fs::page::reclaim::PAGE_RECLAIM.reclaim_if_needed();
        }
    }

    /// ★ FilePageCache miss 填充双检锁 / single-flight：
    ///   命中 → 直接返回缓存页；miss → 在 pages 锁内原子地插入一张【占位页】(ready=false)并成为
    ///   leader，锁外调 `fill` 闭包填充裸页(读盘/清零)后 set_ready；其余并发 miss 的核成为 follower，
    ///   拿到同一张占位页并 wait_ready 自旋等 leader 填好。彻底消除原"两核同 offset 各读一次盘 +
    ///   覆盖式 insert 互相丢写(尤其 RMW 写路径)"的并发一致性 bug，同时去读放大。
    ///   填充在锁外进行(不持 pages 锁跨盘 IO/关中断)，不引入新锁序。
    pub fn get_or_fill(&self, offset: usize, fill: impl FnOnce(&mut [u8])) -> Option<Arc<Page>> {
        Some(self.get_or_fill_with_status(offset, fill)?.0)
    }

    /// `get_or_fill` plus whether this caller won and completed the initial
    /// fill.  Cached writers use the status to avoid overwriting a page a
    /// second time when their fill already copied the newly committed block.
    ///
    /// ★[优雅 OOM] 帧枯竭返回 `None`；调用者据此降级 ENOMEM，不 panic。
    pub fn get_or_fill_with_status(
        &self,
        offset: usize,
        fill: impl FnOnce(&mut [u8]),
    ) -> Option<(Arc<Page>, bool)> {
        assert!(offset % PAGE_SIZE == 0);
        let mut fill = Some(fill);
        loop {
            let (page, is_leader) = self.get_or_insert_placeholder(offset)?;
            if is_leader {
                crate::fs::page::reclaim::PAGE_RECLAIM.reclaim_if_needed();
                fill.take().unwrap()(page.fill_slice_mut::<u8>());
                page.set_ready();
                return Some((page, true));
            }
            if page.wait_ready() {
                return Some((page, false));
            }
            // 上一个 async leader 被取消；失败页已移出 map，本调用重新
            // 竞争 leader。只有真正获胜者才消费 FnOnce fill。
        }
    }

    /// Roll back a page that this caller freshly inserted but could not map.
    /// Removal is allowed only while the cache and caller are its sole Arc
    /// owners and no page-table mapping owns the frame.  A concurrent mapper
    /// therefore wins safely; the caller may then reuse that resident backing
    /// instead of deleting a page already visible elsewhere.
    pub(crate) fn rollback_fresh_page(&self, offset: usize, expected: &Arc<Page>) -> bool {
        let removed = {
            let mut pages = self.pages.wlock();
            let removable = pages.get(&offset).is_some_and(|page| {
                Arc::ptr_eq(page, expected)
                    && page.is_ready()
                    && page.frame.get_owners() == 1
                    && Arc::strong_count(page) == 2
            });
            removable.then(|| pages.remove(&offset)).flatten()
        };
        if removed.is_some() {
            crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(1);
            true
        } else {
            false
        }
    }

    /// ★[async 块IO 根治硬冻] get_or_fill 的 async 版本：leader 用【async 填充闭包】(内部走 async 块
    ///   IO `read_block_async`，等设备时 `yield_now().await` 让出 CPU，而非同步死自旋占核关中断)；
    ///   follower 不死自旋等 ready，而是 `yield_now().await` 让出 → 核去跑 leader / 别的任务 / 定时器 →
    ///   leader `set_ready` 后 follower 醒。这根治"多核并发写文件 → 同步块 IO 在关中断锁里死等设备 →
    ///   全核关中断 → (TCG)设备永不完成 → 整机硬冻"的 livelock(顺应 async 内核:阻塞即让出,绝不死自旋)。
    ///   `fill: FnOnce(Arc<Page>) -> Future`：`ready=false` 期间只有 single-flight leader
    ///   能触碰页帧，follower 必须先等 ready；因此 leader 可以把这张稳定物理页
    ///   的填充切片持有至 await 完成。取消时内层 I/O future/借用先析构，
    ///   `AsyncFillGuard` 再摘除 placeholder 并以 fill_failed 唤醒 follower。
    pub async fn get_or_fill_async<F, Fut>(&self, offset: usize, fill: F) -> Option<Arc<Page>>
    where
        F: FnOnce(Arc<Page>) -> Fut,
        Fut: core::future::Future<Output = ()>,
    {
        assert!(offset % PAGE_SIZE == 0);
        let mut fill = Some(fill);
        loop {
            let (page, is_leader) = self.get_or_insert_placeholder(offset)?;
            if is_leader {
                crate::fs::page::reclaim::PAGE_RECLAIM.reclaim_if_needed();
                let mut guard = AsyncFillGuard {
                    cache: self,
                    offset,
                    page: page.clone(),
                    armed: true,
                };
                fill.take().unwrap()(page.clone()).await;
                page.set_ready();
                guard.disarm();
                return Some(page);
            }
            // follower 挂入页级 waiter，只在 leader 发布 ready/失败时重新入队。
            // 失败表示 leader 在块 I/O 期间被取消；当前 future 保留自己的
            // FnOnce 填充闭包并重新竞争，不读取未填充页。
            if page.wait_ready_async().await {
                return Some(page);
            }
        }
    }

    /// ★ 顺序预读(read-ahead)：在取目标页的同时，按【动态窗口】把后续若干页提前读入缓存。
    ///   - 仅当访问呈【顺序流】（下一个 miss 落在“上次 miss + 已预取窗 + 1”内）
    ///     时放大窗口并预取；随机访问窗口归零、
    ///     【零预取】——对 iozone -i 2 随机读等不产生读放大。
    ///   - 仅在目标页【真未命中(本次读盘)】时评估预读，命中页不重复触发。
    ///   - 预取经 `get_or_fill` 单飞：与并发读/已缓存页天然去重，不越过 `end`(文件大小)。
    ///   `fill(off, buf)` 读取单页(off 处一页)。单核/多核同路径，对单核顺序 I/O 同样提速。
    pub fn get_or_fill_ra(
        &self,
        offset: usize,
        end: usize,
        fill: impl Fn(usize, &mut [u8]),
    ) -> Option<Arc<Page>> {
        assert!(offset % PAGE_SIZE == 0);
        let was_cached = self.pages.rlock().contains_key(&offset);
        // ★[优雅 OOM] 目标页帧枯竭直接上抛 None；预读页(下方 let _ =)best-effort，OOM 静默跳过。
        let page = self.get_or_fill(offset, |buf| fill(offset, buf))?;
        if !was_cached {
            // 命中上一窗的页不会更新 ra_prev，所以顺序流的
            // 下一个真 miss 应是 prev + old_window + 1，而非恒为
            // prev + 1。旧判定会在每个预取窗后误判随机、永远无法
            // 从 4 页增长到 8 页。
            let policy = self.ra_policy.load(Ordering::Acquire);
            let old_window = self.ra_window.load(Ordering::Relaxed);
            let prev = self.ra_prev.swap(offset, Ordering::AcqRel);
            let max_forward = old_window.saturating_add(1).saturating_mul(PAGE_SIZE);
            let seq = prev != usize::MAX && offset > prev && offset - prev <= max_forward;
            let window = match policy {
                RA_POLICY_RANDOM => 0,
                RA_POLICY_SEQUENTIAL => READAHEAD_MAX_PAGES,
                _ if seq => (old_window + READAHEAD_STEP_PAGES).min(READAHEAD_MAX_PAGES),
                _ => 0, // 随机/首次：先不预取，待确认顺序流后再逐步放大(Linux 式渐进预读)
            };
            self.ra_window.store(window, Ordering::Relaxed);
            for i in 1..=window {
                let off = offset + i * PAGE_SIZE;
                if off >= end {
                    break;
                }
                // 已在缓存(或别核正在填)则跳过，避免无谓读盘；否则作为 leader 预取一页。
                if !self.pages.rlock().contains_key(&off) {
                    let _ = self.get_or_fill(off, |buf| fill(off, buf));
                }
            }
        }
        Some(page)
    }

    /// ★[iozone Min=0 根治] `get_or_fill_ra` 的 async 版：主页与预读页都走 `get_or_fill_async`——
    ///   follower 改 `yield_now().await` 让出而非 `wait_ready` 死自旋。根因：多核并发读同文件时，
    ///   leader 读盘期间 follower 在 `wait_ready` 占核死自旋 → 调度器无法抢占切换 → 那些核上的
    ///   进程吞吐归零(iozone -t4 "Min throughput per process = 0.00")。改让出后，follower 不占核，
    ///   其余核可轮转跑别的进程 → Min>0。`fill(off, page)` 为 async 填充闭包(把 off 处一页读入 page)，
    ///   约定其在 `.await` 前同步把数据写入 page、不跨 await 持 page 的 &mut。
    pub async fn get_or_fill_ra_async<F, Fut>(
        &self,
        offset: usize,
        end: usize,
        fill: F,
    ) -> Option<Arc<Page>>
    where
        F: Fn(usize, Arc<Page>) -> Fut + Clone,
        Fut: core::future::Future<Output = ()>,
    {
        assert!(offset % PAGE_SIZE == 0);
        let was_cached = self.pages.rlock().contains_key(&offset);
        // ★[优雅 OOM] 目标页帧枯竭上抛 None；预读页 best-effort，其 future Output 现为 Option 但只 poll 到完成、丢弃返回值。
        let page = self.get_or_fill_async(offset, |p| fill(offset, p)).await?;
        if !was_cached {
            // 与同步路径一样，容许跳过上一个预取窗里
            // 的已命中页；否则窗口会在 fault-around 映射邻页后
            // 每次被误清零，永远达不到 8 页。
            let policy = self.ra_policy.load(Ordering::Acquire);
            let old_window = self.ra_window.load(Ordering::Relaxed);
            let prev = self.ra_prev.swap(offset, Ordering::AcqRel);
            let max_forward = old_window.saturating_add(1).saturating_mul(PAGE_SIZE);
            let seq = prev != usize::MAX && offset > prev && offset - prev <= max_forward;
            let window = match policy {
                RA_POLICY_RANDOM => 0,
                RA_POLICY_SEQUENTIAL => READAHEAD_MAX_PAGES,
                _ if seq => (old_window + READAHEAD_STEP_PAGES).min(READAHEAD_MAX_PAGES),
                _ => 0,
            };
            self.ra_window.store(window, Ordering::Relaxed);
            // Build all cold prefetch futures before awaiting any of them, then
            // poll the whole set on every wake.  Each first poll submits its
            // owned VirtIO request, so a sequential stream occupies the real
            // multi-flight queue instead of waiting for page N before even
            // submitting N+1.  Completion latency is therefore the slowest
            // request in the window rather than the sum of all requests.
            // 上限固定为 8，把 future 直接内联在父 future 状态机里；旧
            // Vec<Pin<Box<_>>> 为每个预读页各做一次堆分配，rustc 顺序读
            // 工具链时会把纯调度对象分配放大到数十万次。
            let mut fills: [Option<_>; READAHEAD_MAX_PAGES] = core::array::from_fn(|index| {
                let i = index + 1;
                if i > window {
                    return None;
                }
                let off = offset + i * PAGE_SIZE;
                if off >= end {
                    return None;
                }
                if !self.pages.rlock().contains_key(&off) {
                    let fill_one = fill.clone();
                    Some(self.get_or_fill_async(off, move |p| fill_one(off, p)))
                } else {
                    None
                }
            });
            core::future::poll_fn(|cx| {
                let mut any_pending = false;
                for slot in fills.iter_mut() {
                    let Some(future) = slot.as_mut() else {
                        continue;
                    };
                    // `fills` is borrowed by this PollFn for its entire await and
                    // the enclosing async future is pinned before polling; no
                    // element moves between its first and terminal poll.
                    let ready = unsafe { core::pin::Pin::new_unchecked(future) }
                        .poll(cx)
                        .is_ready();
                    if ready {
                        *slot = None;
                    } else {
                        any_pending = true;
                    }
                }
                if any_pending {
                    core::task::Poll::Pending
                } else {
                    core::task::Poll::Ready(())
                }
            })
            .await;
        }
        Some(page)
    }

    /// ★ SMP [reclaim]：最多逐出 target 个【既干净又只被缓存自身持有】的页（这类页可从磁盘重新读回，逐出不会丢数据）。返回实际逐出的页数。
    pub fn evict_pages(&self, target: usize) -> usize {
        if target == 0 {
            return 0;
        }
        // ★ 逐出资格(P0-1)：① is_ready 不逐占位页；② !is_dirty 不逐脏页(脏页由 kswapd 先回写转干净)；
        //   ③【关键】frame.get_owners()==1 —— 帧未被任何页表/buffer_cache clone。被 mmap 借出的共享
        //   帧 owners>1,绝不能逐:否则 cache 与该帧脱钩、后续同 offset 又新建一张帧 → MAP_SHARED 丢写/
        //   读陈旧(比 strong_count(Page) 更准:页表持的是 frame 的 StrongArc、不是 Page 的 Arc)；
        //   ④ strong_count(Page)==1 辅助(无 follower 临时持有)。
        // Both allocations must precede the cache lock.  A failed/growing heap
        // allocation may itself invoke direct reclaim and revisit this cache.
        // ★[16G 地雷拆除·第二道] 即便调用方给了很大的 target,这里也不按它预留:16G 下 target 可达
        //   105 万 ⇒ 两个 Vec 各 8.4MB,而本函数【每个 inode 都会走一遍】。按批封顶后单次预留 ≤32KB;
        //   逐不满就下一轮再来(shrink 本就是循环调用),语义不变。
        let cap = target.min(crate::fs::page::reclaim::SC_EVICT_BATCH);
        let mut candidates: alloc::vec::Vec<usize> = Vec::with_capacity(cap);
        let mut removed: alloc::vec::Vec<Arc<Page>> = Vec::with_capacity(cap);
        let mut evicted_offsets: alloc::vec::Vec<usize> = Vec::with_capacity(cap);
        {
            let mut guard = self.pages.wlock();
            candidates.extend(
                guard
                    .iter()
                    .filter(|(_, pg)| pg.is_ready())
                    .filter(|(_, pg)| !pg.is_dirty())
                    .filter(|(_, pg)| pg.frame.get_owners() == 1)
                    .filter(|(_, pg)| Arc::strong_count(pg) == 1)
                    .take(target)
                    .map(|(&off, _)| off),
            );
            for off in candidates {
                if let Some(pg) = guard.remove(&off) {
                    removed.push(pg);
                    evicted_offsets.push(off);
                }
            }
            let mut shadows = self.eviction_shadows.lock();
            for offset in evicted_offsets.iter().copied() {
                *shadows.entry(offset).or_insert(0) += 1;
            }
        } // ★ pages 锁(L2)在此释放
        let count = removed.len();
        // Page/frame 的 Drop(可能取 L3 帧池锁)在 L2 释放后发生 → 合序 L2>L3,不在锁内触发 frame 释放。
        drop(removed);
        count
    }

    /// Snapshot the Linux `cachestat(2)` counters for a byte range.  The page
    /// map is the authoritative cache residency set; dirty state comes from
    /// each Page.  RyOS writeback is synchronous, so `nr_writeback` is zero.
    pub fn cachestat(&self, offset: usize, length: usize) -> (u64, u64, u64, u64, u64) {
        let end = offset.saturating_add(length);
        let first = offset & !(PAGE_SIZE - 1);
        let pages = self.pages.rlock();
        let mut cached = 0u64;
        let mut dirty = 0u64;
        for (_, page) in pages.range(first..end) {
            if !page.is_ready() {
                continue;
            }
            cached += 1;
            dirty += page.is_dirty() as u64;
        }
        let evicted = self
            .eviction_shadows
            .lock()
            .range(first..end)
            .fold(0u64, |total, (_, count)| total.saturating_add(*count));
        // `nr_recently_evicted` is a generation/window statistic in Linux.
        // RyOS does not maintain an eviction generation, so reporting the
        // lifetime counter here would fabricate recency.  Keep the lifetime
        // `nr_evicted` exact and expose the unsupported window as zero.
        (cached, dirty, 0, evicted, 0)
    }
    pub fn update_end(&self, offset: usize) {
        // 并发写入只能推高 EOF；旧的 load+store 会让较慢的写者用旧值
        // 覆盖较新的大值，导致缓存视图中的文件长度倒退。
        self.end.fetch_max(offset, Ordering::AcqRel);
    }
    pub fn end(&self) -> usize {
        self.end.load(Ordering::Acquire)
    }
    pub fn set_end(&self, end: usize) {
        self.end.store(end, Ordering::Release);
    }
    /// Zero a byte range and optionally discard wholly covered, unmapped
    /// pages.  Partial pages and mmap-shared frames are modified in place so
    /// all existing mappings retain coherent contents.
    pub fn zero_range(&self, start: usize, end: usize, discard_full_pages: bool) {
        self.zero_range_with_state(start, end, discard_full_pages, true);
    }

    /// Backing storage already contains logical zeros.  This is used after an
    /// ext4 extent transaction while the mmap fault gate and inode data lock
    /// exclude every writer in the affected range.
    pub fn zero_range_clean(&self, start: usize, end: usize, discard_full_pages: bool) {
        self.zero_range_with_state(start, end, discard_full_pages, false);
    }

    fn zero_range_with_state(
        &self,
        start: usize,
        end: usize,
        discard_full_pages: bool,
        dirty: bool,
    ) {
        if start >= end {
            return;
        }
        let first = start / PAGE_SIZE * PAGE_SIZE;
        let last = end.saturating_add(PAGE_SIZE - 1) / PAGE_SIZE * PAGE_SIZE;
        let mut zero = Vec::new();
        let mut removed = Vec::new();
        {
            let mut pages = self.pages.wlock();
            let mut offset = first;
            while offset < last {
                if let Some(page) = pages.get(&offset) {
                    let local_start = start.saturating_sub(offset).min(PAGE_SIZE);
                    let local_end = end.saturating_sub(offset).min(PAGE_SIZE);
                    let full = local_start == 0 && local_end == PAGE_SIZE;
                    if discard_full_pages
                        && full
                        && page.is_ready()
                        && page.frame.get_owners() == 1
                        && Arc::strong_count(page) == 1
                    {
                        if let Some(page) = pages.remove(&offset) {
                            removed.push(page);
                        }
                    } else {
                        zero.push((page.clone(), local_start, local_end));
                    }
                }
                offset = match offset.checked_add(PAGE_SIZE) {
                    Some(next) => next,
                    None => break,
                };
            }
        }
        crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(removed.len());
        drop(removed);
        for (page, local_start, local_end) in zero {
            if page.wait_ready() {
                if dirty {
                    page.zero_range(local_start, local_end);
                } else {
                    page.zero_range_clean(local_start, local_end);
                }
            }
        }
    }

    /// Drop every cached page whose file offset is at or beyond `from`
    /// without changing the inode/cache EOF.  Range-shifting fallocate modes
    /// use this after detaching all corresponding mmap PTEs; subsequent reads
    /// refill pages from the newly published logical extent positions.
    pub fn invalidate_from(&self, from: usize) {
        const BATCH: usize = 64;
        let from = from / PAGE_SIZE * PAGE_SIZE;
        loop {
            let mut offsets = Vec::with_capacity(BATCH);
            let mut removed = Vec::with_capacity(BATCH);
            {
                let mut pages = self.pages.wlock();
                offsets.extend(pages.range(from..).take(BATCH).map(|(&offset, _)| offset));
                for offset in offsets.iter().copied() {
                    if let Some(page) = pages.remove(&offset) {
                        removed.push(page);
                    }
                }
            }
            let count = removed.len();
            crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(count);
            drop(removed);
            if count < BATCH {
                break;
            }
        }
        self.eviction_shadows
            .lock()
            .retain(|offset, _| *offset < from);
    }

    /// Remove an aligned logical interval and shift every later resident page
    /// left.  The caller has already detached mmap PTEs from `offset` onward
    /// and excludes all buffered writers.  Moving map entries rather than
    /// copying bytes preserves sparse tmpfs holes and cannot expose a partial
    /// byte-copy state.
    pub fn collapse_aligned_range(&self, offset: usize, len: usize, new_end: usize) {
        assert!(offset % PAGE_SIZE == 0 && len % PAGE_SIZE == 0 && len != 0);
        let range_end = offset
            .checked_add(len)
            .expect("validated tmpfs collapse range overflowed");
        let removed = {
            let mut pages = self.pages.wlock();
            let mut removed = pages.split_off(&offset);
            let tail = removed.split_off(&range_end);
            for (old_offset, page) in tail {
                let replaced = pages.insert(old_offset - len, page);
                assert!(
                    replaced.is_none(),
                    "tmpfs collapse produced duplicate page key"
                );
            }
            removed
        };
        {
            let mut shadows = self.eviction_shadows.lock();
            let mut removed_shadows = shadows.split_off(&offset);
            let tail = removed_shadows.split_off(&range_end);
            for (old_offset, count) in tail {
                shadows.insert(old_offset - len, count);
            }
        }
        crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(removed.len());
        drop(removed);
        self.end.store(new_end, Ordering::Release);
    }

    /// Insert an aligned logical hole and shift every resident page at or
    /// after `offset` right.  No zero pages are materialized: absence in the
    /// tmpfs page map is the authoritative sparse-hole representation.
    pub fn insert_aligned_range(&self, offset: usize, len: usize, new_end: usize) {
        assert!(offset % PAGE_SIZE == 0 && len % PAGE_SIZE == 0 && len != 0);
        let mut pages = self.pages.wlock();
        let tail = pages.split_off(&offset);
        for (old_offset, page) in tail {
            let new_offset = old_offset
                .checked_add(len)
                .expect("validated tmpfs insert range overflowed");
            let replaced = pages.insert(new_offset, page);
            assert!(
                replaced.is_none(),
                "tmpfs insert produced duplicate page key"
            );
        }
        {
            let mut shadows = self.eviction_shadows.lock();
            let tail = shadows.split_off(&offset);
            for (old_offset, count) in tail {
                shadows.insert(
                    old_offset
                        .checked_add(len)
                        .expect("validated cache shadow shift overflow"),
                    count,
                );
            }
        }
        drop(pages);
        self.end.store(new_end, Ordering::Release);
    }
    /// 把所有脏页回刷出去
    pub fn flush(&self, inode: Arc<dyn Inode>) {
        info!("start to flush all pages");
        let dirty = self.snapshot_all_dirty();
        // 绝不持 pages SpinNoIrqLock 跨 inode/block I/O；同 inode 的命中、缺页
        // 与截断均可在回写期间继续推进。
        for (off, pg, generation) in dirty {
            // ★[panic 降级] 回刷失败(如 EIO)不 panic 整机:保留 dirty 位,留待下轮重试。
            if inode.write_at(off, pg.get_slice::<u8>()).is_err() {
                log::error!(
                    "[FilePageCache] flush write_at failed at off={}, keep dirty for retry",
                    off
                );
            } else {
                pg.set_clean_if_generation(generation);
            }
        }
    }

    /// 截断缓存：当给定大小更小时，相应地缩减缓存容量
    pub fn truncate(&self, tsize: usize) {
        if self.end() > tsize {
            const TRUNCATE_BATCH: usize = 64;
            let partial_tail = match tsize % PAGE_SIZE {
                0 => None,
                in_page => self.pages.rlock().get(&(tsize - in_page)).cloned(),
            };
            loop {
                // Fixed-capacity scratch is allocated before entering the map.
                // The lock-held phase only pushes at most TRUNCATE_BATCH items.
                let mut offsets = Vec::with_capacity(TRUNCATE_BATCH);
                let mut removed = Vec::with_capacity(TRUNCATE_BATCH);
                {
                    let mut guard = self.pages.wlock();
                    offsets.extend(
                        guard
                            .range(tsize..)
                            .take(TRUNCATE_BATCH)
                            .map(|(&offset, _)| offset),
                    );
                    for offset in offsets.iter().copied() {
                        if let Some(page) = guard.remove(&offset) {
                            removed.push(page);
                        }
                    }
                }
                let count = removed.len();
                crate::fs::page::reclaim::PAGE_RECLAIM.remove_pages(count);
                drop(removed); // Page/frame destruction is outside the map lock.
                if count < TRUNCATE_BATCH {
                    break;
                }
            }
            // The surviving partial page must lose its old suffix as part of
            // truncate semantics.  Wait outside the cache lock if a fill is
            // in progress, then zero/publish the tail.
            if let Some(page) = partial_tail {
                if page.wait_ready() {
                    page.zero_from(tsize % PAGE_SIZE);
                }
            }
            let first_invalid = tsize.saturating_add(PAGE_SIZE - 1) / PAGE_SIZE * PAGE_SIZE;
            self.eviction_shadows
                .lock()
                .retain(|offset, _| *offset < first_invalid);
            // ★ P0-3：截断删页要同步反记账(与 add_page 配对),否则 total_pages 虚高 → 回收过早误触发。
            self.end.store(tsize, Ordering::Release);
        }
    }
}
