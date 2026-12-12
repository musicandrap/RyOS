//! Page and Page cache for the file system
pub mod cache;
pub mod page;
// ★ 全局 FilePageCache 回收器（高水位逐出干净页，给用户分配腾帧）。
//   ★[单核 OOM 治本] 原仅 SMP 编译;现单核也启用——单核持续 I/O(如 LTP)下页缓存无回收会耗尽
//   物理帧、致 DMA 弹跳缓冲/页表分配 unwrap panic。回收本身与核数无关(SpinSmpLock 单核可用、
//   add_page 在 pages 锁外触发 shrink,无重入),故解绑 cfg(smp)、单核共用同一套安全回收路径。
pub mod reclaim;

// ★ 脏 inode 回写注册表 + 周期回写协程（native ext4 用）。单核同样启用(见上)。
use crate::fs::vfs::Inode;
use crate::sync::mutex::SpinSmpLock;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

static DIRTY_INODES: SpinSmpLock<VecDeque<Weak<dyn Inode>>> = SpinSmpLock::new(VecDeque::new());

/// Snapshot each live userspace address space once.  Thread groups share the
/// same `Arc<UserVmSpace>`; de-duplicating here avoids rescanning every PTE once
/// per thread during fsync/sync while keeping the TASK_MANAGER lock out of all
/// vm and page-cache work.
fn unique_user_vm_spaces() -> Vec<crate::task::task::UserVmSpace> {
    let tasks = crate::task::manager::TASK_MANAGER.tasks_group();
    let mut spaces = Vec::new();
    let _ = spaces.try_reserve(tasks.len());
    for task in tasks {
        spaces.push(task.get_vm_space_arc());
    }
    // Thread-heavy compiler workloads may have many TCBs sharing one mm.
    // Sorting raw Arc identities turns the previous O(tasks²) linear de-dup
    // into O(tasks log tasks), entirely outside TASK_MANAGER's read guard.
    spaces.sort_unstable_by_key(|vm| Arc::as_ptr(vm) as usize);
    spaces.dedup_by(|left, right| Arc::ptr_eq(left, right));
    spaces
}

/// Publish all hardware PTE.D observations for one inode before fsync writes
/// its page cache.  The potentially slow inode writeback itself is deliberately
/// left to the caller and therefore never runs under a vm lock.
pub fn harvest_shared_mappings_for_inode(target: &Arc<dyn Inode>) {
    // Normal read/write/fsync files own their cached frames exclusively.
    // Only a page-table clone can raise FrameTracker owners above one; skip
    // the global task snapshot entirely for the overwhelmingly common case.
    if !target
        .cache()
        .is_some_and(|cache| cache.has_mapped_frames())
    {
        return;
    }
    for vm in unique_user_vm_spaces() {
        vm.rlock().harvest_shared_file_dirty_for_inode(target);
    }
}

/// Publish all hardware PTE.D observations before global sync/shutdown takes
/// its inode snapshot.  PTE.D remains set, so a later persistence boundary can
/// conservatively rediscover writes made after a background cleaner cleared
/// the software Page dirty bit without write-protecting mappings or issuing
/// cross-CPU TLB shootdowns.
pub fn harvest_all_shared_mappings() {
    for vm in unique_user_vm_spaces() {
        vm.rlock().harvest_all_shared_file_dirty();
    }
}

/// Truncate-side reverse-map walk.  The cache's mmap fault gate must already
/// be closed by the caller; this removes old translations from every process
/// and waits for the synchronous TLB ACK before cache pages/extents may be
/// retired.  TASK_MANAGER is snapshotted and released before taking any mm.
pub fn invalidate_file_mappings_after_truncate(
    target: &Arc<cache::FilePageCache>,
    new_size: usize,
) {
    for vm in unique_user_vm_spaces() {
        vm.wlock()
            .invalidate_file_mappings_after_truncate(target, new_size);
    }
}

/// 注册一个（含 FilePageCache 的）inode 到回写表。重复/无缓存均无害。
/// ★[Weak滞留泄漏根治] 前因——本表的 retain 只在 kswapd 循环里跑;单核 create/unlink 风暴
///   (lat_fs 校准)下 kswapd 被饿死数十秒,期间每个死 inode 的 Weak 钉住其 ArcInner
///   (~400B/个,字段已析构仅存本体)累计数十万 → 堆枯竭(LA lat_fs OOM 的 c9 大头)。
///   后果——注册时摊还自清(同 PageReclaim::register),表卫生不再依赖 kswapd 调度公平性。
pub fn register_writeback_inode(inode: Arc<dyn Inode>) {
    let mut reg = DIRTY_INODES.lock();
    // 每次注册只清理队首少量项，把存活项轮转到尾部。这使
    // Weak 析构空间的回收不依赖后台调度，又避免旧的幂次阈值
    // retain 在前台创建路径突然 O(N) 扫全表。
    for _ in 0..4 {
        let Some(entry) = reg.pop_front() else {
            break;
        };
        if entry.strong_count() > 0 {
            reg.push_back(entry);
        }
    }
    reg.push_back(Arc::downgrade(&inode));
}

/// ★[sync/关机 全量回刷] 把注册表中所有存活 inode 的脏页刷进块缓存,返回回写页数。
/// 供 sys_sync 与关机路径调用(块缓存本身的落盘由 BlockCache::flush_all 负责)。
pub fn flush_all_dirty_pages() -> usize {
    harvest_all_shared_mappings();
    let inodes: Vec<Arc<dyn Inode>> = {
        let mut reg = DIRTY_INODES.lock();
        reg.retain(|w| w.strong_count() > 0);
        reg.iter().filter_map(|w| w.upgrade()).collect()
    };
    let mut pages = 0usize;
    for inode in inodes {
        pages += inode.clean_cached();
    }
    pages
}

/// ★[perfdiag·内存去向] 周期性内存账目快照。挂在 kswapd(`writeback_loop`)的
/// `probe_tick % 8` 节拍上——kswapd 平时 1s 一拍(⇒ ~8s 一次快照)、有压力时 200ms 一拍
/// (⇒ ~1.6s 一次),**恰好在内存吃紧时自动加密采样**,而正常负载下比 16s 的 perf 汇总还稀疏。
/// 全程只在任务上下文做几次锁内原子读,分配热路径上一个原子都不加。
///
/// 各字段口径(**"已确证"与"拿不到"必须分清**):
/// - `total/free`：确证。来自帧分配器 `total_frames()` / `remaining_frames()+percpu_cache_total()`,
///   与 `/proc/meminfo` 同源。
/// - `pagecache`：确证。`PAGE_RECLAIM.total_pages()`,即全部 `FilePageCache` 驻留页——
///   这就是"可回收"的那部分(shrink 只逐其中干净且无人 mmap 的页)。
/// - `blockcache`：确证但**换算成页等价**。块缓存块体是 `Arc<Vec<u8>>`,住在**内核堆**里,
///   不占帧;它是 `kernel_frames` 的**子集**,不要与 free/pagecache 相加。
/// - `anon`：近似上界。见 `mm::allocator::anon_frames_snapshot`(munmap 不退账)。
/// - `kernel_frames`：这里传的是**内核堆实际占用**(`heap_stats().1`)换算成页。
///   **页表中间帧全内核无人统计**(`hal` 的 `PageTable.frames` 私有、`mm/diag.rs` 里
///   `pt_avg` 注释明写"恒为 0"),所以它**不在**这个数里,只能作为
///   `total - free - pagecache - anon` 的残差被间接看到。
#[cfg(feature = "perfdiag")]
fn mem_snapshot() {
    use hal::constant::{Constant, ConstantsHal};
    let (_anon, _zombie_anon, _tasks, _zombies) = crate::mm::allocator::anon_frames_snapshot();
    let (_heap_user, heap_actual, _heap_total) = crate::mm::allocator::heap_stats();
    let blockcache_frames =
        crate::fs::ext4_native::native::cache_bytes_all_mounted() / Constant::PAGE_SIZE;
    crate::diag::perf::record_mem_snapshot(
        crate::mm::allocator::total_frames(),
        crate::mm::allocator::remaining_frames() + crate::mm::allocator::percpu_cache_total(),
        crate::fs::page::reclaim::PAGE_RECLAIM.total_pages(),
        blockcache_frames,
        _anon,
        heap_actual / Constant::PAGE_SIZE,
    );
    // 契约的 6 个字段装不下 zombie_anon，先走 [probe-mem] 行（LOG=INFO 可见）。
    // 旧 epoch/limbo 回收器已删除，继续输出恒为 0 的 limbo 会把同步击落后的帧
    // 泄漏误导成“只是仍在宽限期”，因此不再保留这个伪字段。
    log::info!(
        "[probe-mem] anon={} zombie_anon={} tasks={} zombies={} heap_actual={} bc_pages={}",
        _anon,
        _zombie_anon,
        _tasks,
        _zombies,
        heap_actual,
        blockcache_frames
    );
}

/// ★ kswapd 化的回写+回收协程(P2-2/P2-3)：
///   - 节拍【水位驱动动态退避】：过高水位/被 add_page 唤醒 → 立即干活；过低水位 → 200ms;
///     空闲 → 1s 周期回写(durability)。最小 200ms,绝不忙轮询(遵 iperf NAPI 教训)。
///   - ① 预刷脏页(定额 PREFLUSH_BUDGET 个 inode/拍,防压垮写吞吐)：clean_cached 把脏页落盘→转干净
///     (内部 flush_dirty_pages: set_clean+快照+锁外 write_at,已安全)。这正是"写压力下脏页逐不掉"
///     的根治——脏页先回写成干净页,才能被 shrink 逐出。
///   - ② 有内存压力(over_low)时 shrink 逐干净页(含刚回写转干净的)。shrink 有 CAS 单收缩者守卫,
///     与 add_page 的同步 shrink 互斥、绝不多核抢 caches 锁。
pub async fn writeback_loop() {
    use core::time::Duration;
    // ★[kswapd 预算修正] 原实现每拍只看注册表【前 64 项】(无游标、干净 inode 也计入预算):
    //   boot 期注册的 init/busybox/库永久霸占前排,深处脏 inode 一次都轮不到(实测 HP 序
    //   DIRTY_INODES 涨到 3622 而后台零消化,脏债全靠 unlink 前台清算)。改【游标轮转+按页预算】:
    //   每拍从上次停点继续、按实际回写页数(而非 inode 个数)封顶,inode 间按批 yield,不冻结前台。
    /// 每拍最多回写的页数(512 页=2MiB/拍)。
    const PREFLUSH_PAGE_BUDGET: usize = 512;
    /// 每拍最多走访的 inode 数上限(防注册表巨大时全空转扫描)。
    const PREFLUSH_INODE_BUDGET: usize = 128;
    let r = &crate::fs::page::reclaim::PAGE_RECLAIM;
    // ★[PROBE-TICK] 周期持仓探针:堆 user/actual + 块缓存条目 + 脏 inode 注册表规模。
    //   看堆占用随时间的走势:线性攀升=泄漏;user 平稳而 alloc 失败=碎片化。
    //   log::info 门控:默认 LOG=ERROR 静默零开销(宏门控下参数不求值),诊断时 LOG=INFO 开启。
    let mut probe_tick = 0usize;
    loop {
        probe_tick += 1;
        if probe_tick % 8 == 0 {
            #[cfg(feature = "perfdiag")]
            {
                let (heap_user, heap_actual, _) = crate::mm::allocator::heap_stats();
                crate::diag::perf::set_gauge(crate::diag::perf::Gauge::HeapUser, heap_user);
                crate::diag::perf::set_gauge(crate::diag::perf::Gauge::HeapActual, heap_actual);
                crate::diag::perf::set_gauge(
                    crate::diag::perf::Gauge::FramesFree,
                    crate::mm::allocator::remaining_frames(),
                );
                crate::diag::perf::set_gauge(
                    crate::diag::perf::Gauge::FrameCache,
                    crate::mm::allocator::percpu_cache_total(),
                );
                crate::diag::perf::set_gauge(
                    crate::diag::perf::Gauge::BlockCacheEntries,
                    crate::fs::ext4_native::native::cache_entries_all_mounted(),
                );
                crate::diag::perf::set_gauge(
                    crate::diag::perf::Gauge::DirtyInodes,
                    DIRTY_INODES.lock().len(),
                );
                crate::diag::perf::set_gauge(
                    crate::diag::perf::Gauge::PageCachePages,
                    r.total_pages(),
                );
                mem_snapshot();
            }
            log::info!(
                "[probe] heap={:?} bc_entries={} dirty_inodes={} pages={}",
                crate::mm::allocator::heap_stats(),
                crate::fs::ext4_native::native::cache_entries_all_mounted(),
                DIRTY_INODES.lock().len(),
                r.total_pages()
            );
        }
        let woke = r.take_wake();
        // ★[fix15·真实帧后台水位] 页数水位对【匿名内存压力】完全失灵(rustc 吃帧不改 total_pages,
        //   218/237 链接峰值 frames_free=0 实测):kswapd 按 1s 空拍慢走,全部回收税砸在缺页热路径。
        //   补真实剩余帧水位:低于 128MB 即视同被唤醒——不睡、加速刷脏、主动逐干净页,
        //   在峰值到来前保持水头,让前台缺页基本不用同步回收。
        const KSWAPD_FRAME_LOW: usize = 65536; // ★[fix18] 256MB:尾段峰值消耗快,提前一倍开闸
        let frames_low = crate::mm::allocator::remaining_frames() < KSWAPD_FRAME_LOW;
        // 节拍:急(过高/被唤醒/真实帧吃紧)立即干;否则按压力退避睡一拍。
        if !(woke || r.over_high() || frames_low) {
            let dur = if r.over_low() {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(1)
            };
            crate::timer::timed_task::ksleep(dur).await;
        }
        // 每拍只在锁内轮转最多 128 个 Weak，而非先 retain + upgrade
        // 整个不断增长的注册表。BuildStorm 数万 inode 时因此仍为 O(预算)。
        let inodes: Vec<Arc<dyn Inode>> = {
            let mut reg = DIRTY_INODES.lock();
            let scan = reg.len().min(PREFLUSH_INODE_BUDGET);
            let mut out = Vec::with_capacity(scan);
            for _ in 0..scan {
                let Some(weak) = reg.pop_front() else {
                    break;
                };
                if let Some(inode) = weak.upgrade() {
                    reg.push_back(weak);
                    out.push(inode);
                }
            }
            out
        };
        // ① 预刷脏页→转干净（队列本身已完成轮转）。
        let mut flushed = 0usize;
        for (visited, inode) in inodes.into_iter().enumerate() {
            if flushed >= PREFLUSH_PAGE_BUDGET {
                break;
            }
            // One large compiler artifact must not synchronously monopolize
            // this kernel task or flood BlockCache to its emergency ceiling.
            // Four visited inodes therefore account for at most 128 pages
            // before the explicit fairness yield below.
            let remaining = PREFLUSH_PAGE_BUDGET - flushed;
            flushed += inode.clean_cached_budget(remaining.min(32));
            if (visited + 1) % 4 == 0 {
                crate::utils::async_utils::yield_now().await;
            }
        }
        // ② 有内存压力时回收干净页(CAS 守卫,不与 add_page 抢锁)。
        if r.over_low() {
            // [perfdiag] 后台(kswapd)回收:页数水位驱动。与前台 PageCacheEvict / 分配路径
            // DirectAlloc 分开记 —— Kswapd 多、DirectAlloc 零 = 回收跟得上;
            // DirectAlloc 一旦非零就是"前台在等回收",即超额订阅的红线。
            #[cfg(feature = "perfdiag")]
            let t0 = crate::diag::perf::ticks();
            let _stat = r.shrink();
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::record_reclaim(
                crate::diag::perf::ReclaimKind::Kswapd,
                _stat.0,
                _stat.1,
                crate::diag::perf::ticks().wrapping_sub(t0) as u64,
            );
        }
        // ★[fix15] 真实帧吃紧:按剩余帧驱动逐干净页(与页数水位互补,见 KSWAPD_FRAME_LOW)。
        if frames_low {
            #[cfg(feature = "perfdiag")]
            let t0 = crate::diag::perf::ticks();
            let _stat = r.shrink_to_recover();
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::record_reclaim(
                crate::diag::perf::ReclaimKind::Kswapd,
                _stat.0,
                _stat.1,
                crate::diag::perf::ticks().wrapping_sub(t0) as u64,
            );
        }
        if flushed > 0 {
            log::debug!(
                "[kswapd] flushed {} inodes, total_pages={}",
                flushed,
                r.total_pages()
            );
        }
    }
}
