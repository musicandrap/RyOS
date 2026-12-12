//! ext4 块缓存 — 独立于 lwext4 的块设备缓存
//!
//! ★ 重写文件系统 Phase F2: per-block 缓存，所有 native FS I/O 经此层。
//!
//! ── [4.2 缺陷A] 单锁 → N 路分桶 ──
//! 前因（之前实现）：`blocks: SpinSmpLock<BTreeMap>` + `lru: SpinSmpLock<Vec>` —— 每 FS 一把（两把）
//!   全局锁，所有块访问都汇合于此。native ext4 辛苦做的 per-inode/per-group 锁，在 block_cache 这层
//!   被重新串行化（缺陷A：细粒度锁之下的新串行点）；且 blocks 与 lru 分两把锁，LRU 更新与命中读
//!   之间存在窗口（缺陷C 的来源之一）。
//! 为什么优化：块号之间互相独立 → 天然可按 block_num 哈希分桶；blocks+lru 合并进一个 Shard、一把锁
//!   → 命中读 + LRU 更新原子，消除分离锁窗口。
//! 后果（现在实现）：BC_SHARDS 个分片，每片 `SpinSmpLock<Shard{blocks, clock}>`；不同块号落不同分片
//!   → 真并行。命中只更新 O(1) 时间戳，软压力下每次仅扫描一个持久游标开始的
//!   最多 32 项样本；只有硬上限才完整扫描作为回收兜底。每片独立容量与淘汰。
//!   ★ 边界：VirtIO 提交/完成仍需短暂串行化单队列元数据，但请求的设备等待已能真正
//!     8 路重叠；本层分桶同时消除了缓存命中与 LRU 更新的全局串行点。
//! 写语义：write_block 保持写穿（立即落盘+标 clean）；modify_block/store_block 已改写回（标脏，靠逐出回写落盘）。

extern crate alloc;

use crate::{
    devices::{DevResult, DeviceErr},
    sync::mutex::SpinSmpLock,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

/// 单个缓存块条目
struct CachedBlock {
    /// Identity of this cache residency.  Per-entry content generations restart
    /// when an evicted block number is inserted again, so fsync/completion must
    /// also compare this identity to reject allocation-reuse ABA.
    residency_id: u64,
    /// 块数据（长度 = block_size）
    ///
    /// The cache owns one immutable snapshot pointer.  Read-only metadata
    /// parsers clone this Arc instead of copying the whole 4 KiB block;
    /// writers use Arc::make_mut under the shard lock so readers that already
    /// escaped retain a stable, generation-consistent snapshot.
    data: Arc<Vec<u8>>,
    /// 是否脏（被写过但未落盘）
    dirty: bool,
    /// Executable class that produced the newest dirty generation.  This is
    /// diagnostic provenance only; persistence semantics never depend on it.
    #[cfg(feature = "perfdiag")]
    perf_origin_class: u8,
    /// Monotonic content generation.  Async writeback snapshots this value;
    /// any writer racing the device I/O advances it and must remain dirty.
    generation: u64,
    /// Newest generation whose device request has completed for this residency.
    /// A fixed fsync snapshot must not overwrite a newer foreground write that
    /// reached stable storage while fsync was waiting for an older request.
    persisted_generation: u64,
    /// ★[驻留写回] 本块正在锁外落盘(逐出回写/write_block 写穿)。
    ///   在途期间条目【不出 map】：同块读恒命中缓存最新值,绝不会从盘上读回旧数据;
    ///   同块的第二次落盘被此标记挡住(串行化),杜绝扇区级交织的撕裂写。
    writing_back: bool,
    /// The current async generation has actually entered the block-device
    /// FIFO.  Selection alone is not enough: a synchronous successor must not
    /// overtake an old snapshot that has only been marked but not polled yet.
    writeback_submitted: bool,
    /// Generation owned by the current device request.  This is deliberately
    /// separate from `generation`: a concurrent writer advances the resident
    /// contents while the older snapshot remains in flight.  Completion may
    /// clear `writing_back` only when this ticket still matches.
    writeback_generation: u64,
    /// Number of targeted cutoffs that own this residency.  Ordinary background
    /// selection and eviction must leave it alone until every overlapping fixed
    /// cutoff is persisted or proven covered by a newer write.  A reference
    /// count, rather than a bool, allows unrelated fsyncs to run concurrently
    /// while preserving correctness when their metadata blocks overlap.
    sync_reservations: usize,
    /// 分片内最后访问时间戳；命中只做 O(1) 赋值。
    last_used: u64,
}

/// [4.2] 一个分片：blocks + 逻辑时钟共用同一把锁。
struct Shard {
    blocks: BTreeMap<u64, CachedBlock>,
    clock: u64,
    /// Start key for the next bounded eviction sample.  Advancing it after
    /// every pressure event prevents a hot prefix from being reconsidered on
    /// every insertion while keeping the ordinary hit path unchanged.
    evict_cursor: Option<u64>,
    /// Advanced only on a vacant insertion, never on the hot dirtying path.
    /// Keeping the identity allocator per shard avoids a global cacheline RMW
    /// on eight-way compiler writes.
    next_residency_id: u64,
}

impl Shard {
    const fn new() -> Self {
        Self {
            blocks: BTreeMap::new(),
            clock: 0,
            evict_cursor: None,
            next_residency_id: 1,
        }
    }

    #[inline(always)]
    fn next_stamp(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    #[inline]
    fn next_residency_id(&mut self) -> u64 {
        loop {
            let id = self.next_residency_id;
            self.next_residency_id = self
                .next_residency_id
                .checked_add(1)
                .expect("block cache residency id wrapped");
            if id != 0 {
                return id;
            }
        }
    }

    /// 查找并 O(1) 更新已找到条目的时间戳。
    #[inline]
    fn get_mut_and_stamp(&mut self, block_num: u64) -> Option<&mut CachedBlock> {
        let entry = self.blocks.get_mut(&block_num)?;
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        Some(entry)
    }

    /// Select the oldest evictable block from a rotating bounded sample.  Soft
    /// pressure inspects at most 32 entries instead of pointer-chasing the
    /// entire BTreeMap under the shard lock.  The hard ceiling requests an
    /// exhaustive pass, preserving the original emergency-reclaim guarantee.
    // [2026-07-26 删·A7] sync_pins 形参已删:fsync cutoff 协议整套移除后 pin 集恒空。
    fn oldest_evictable(&mut self, exhaustive: bool) -> Option<u64> {
        let visit_limit = if exhaustive {
            self.blocks.len()
        } else {
            core::cmp::min(SOFT_EVICT_SCAN_LIMIT, self.blocks.len())
        };
        let start = self.evict_cursor.unwrap_or(0);
        let clock = self.clock;
        let mut oldest_clean = None;
        let mut oldest_clean_age = 0u64;
        let mut oldest_dirty = None;
        let mut oldest_dirty_age = 0u64;
        let mut last_visited = None;
        #[cfg(feature = "perfdiag")]
        let mut visited = 0usize;
        #[cfg(feature = "perfdiag")]
        let mut clean_seen = false;
        for (&block, entry) in self
            .blocks
            .range(start..)
            .chain(self.blocks.range(..start))
            .take(visit_limit)
        {
            last_visited = Some(block);
            #[cfg(feature = "perfdiag")]
            {
                visited += 1;
                clean_seen |= !entry.dirty && !entry.writing_back;
            }
            if entry.writing_back {
                continue;
            }
            let age = clock.wrapping_sub(entry.last_used);
            if entry.dirty {
                if oldest_dirty.is_none() || age > oldest_dirty_age {
                    oldest_dirty = Some(block);
                    oldest_dirty_age = age;
                }
            } else if oldest_clean.is_none() || age > oldest_clean_age {
                oldest_clean = Some(block);
                oldest_clean_age = age;
            }
        }
        if let Some(last) = last_visited {
            self.evict_cursor = Some(last.wrapping_add(1));
        }
        #[cfg(feature = "perfdiag")]
        {
            crate::diag::perf::inc(crate::diag::perf::Event::BcVictimScanCall);
            crate::diag::perf::add(crate::diag::perf::Event::BcVictimScanEntries, visited);
            if oldest_clean.is_none() && oldest_dirty.is_some() {
                crate::diag::perf::inc(crate::diag::perf::Event::BcVictimDirtyChosen);
                if clean_seen {
                    crate::diag::perf::inc(crate::diag::perf::Event::BcVictimDirtyWithClean);
                }
            }
        }
        // 免费 clean victim 永远优先；只有样本/全表完全没有 clean 时
        // 才把最老 dirty 交给后台或硬上限同步写回。
        oldest_clean.or(oldest_dirty)
    }
}

/// [4.2] 分桶数（2 的幂，& 掩码定位）
const BC_SHARDS: usize = 16;
/// Normal per-shard target (64 MiB total for 4 KiB blocks).  The official
/// build guest has 8 GiB; retaining more metadata/data blocks avoids repeated
/// QEMU I/O and makes soft-pressure sampling rare without approaching memory
/// pressure.  Crossing it wakes the sole async
/// flusher instead of charging one synchronous device completion to every
/// compiler write.
const PER_SHARD_SOFT_CAP: usize = 1024;
/// Async writeback removes clean completions down to this hysteresis point.
const PER_SHARD_LOW_CAP: usize = 768;
/// Temporary burst ceiling (128 MiB total).  Only this emergency boundary is
/// allowed to make the foreground writer synchronously reclaim a dirty block.
const PER_SHARD_HARD_CAP: usize = 2048;
/// A rotating sample bounds soft-pressure work and shard-lock hold time.  At
/// the hard cap oldest_evictable performs a complete scan as a correctness and
/// liveness fallback.
const SOFT_EVICT_SCAN_LIMIT: usize = 32;
/// Bound one batch's snapshot memory and completion work while still filling
/// the eight-entry multi-flight VirtIO window.
// Keep one software writeback batch equal to the VirtIO device's physical
// request window.  Enqueuing 32 children into an eight-slot device made the
// remaining 24 requests occupy the global FIFO, adding tens of milliseconds
// of avoidable queueing and delaying foreground reads without increasing
// device parallelism.
const ASYNC_FLUSH_BATCH_MAX: usize = 8;
/// Hard byte ceiling of one physical device request; it must stay equal to the
/// multiflight engine's `MAX_REQUEST_BYTES`.  A larger buffer is split by the
/// driver into *serial* chunks while this layer has already published the whole
/// run as submitted — a lost-update hazard.  The per-request block count is
/// therefore derived from the mounted block size at run time (see
/// [`BlockCache::max_blocks_per_request`]) instead of being hardcoded to 16.
const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// Compile-time ceiling for the fixed-size per-run ticket arrays.  The
/// effective per-request block count is `min(MAX_REQUEST_BYTES / block_size,
/// RUN_BLOCKS_CAP)`, so an unusually small block size merely merges less
/// aggressively; it can never overflow a ticket array.
const RUN_BLOCKS_CAP: usize = 16;
/// One writeback *window* is 16 consecutive blocks starting at a 16-aligned
/// base.
///
/// Geometry (proved, not measured): `shard_index(b) = (b^(b>>7)^(b>>15)^
/// (b>>23)) & 15`.  For `b = base + o` with `base & 15 == 0` and `o < 16` the
/// addition never carries out of bit 3, so `b>>7`, `b>>15` and `b>>23` are all
/// window-invariant and `shard_index(base + o) == o ^ K` where
/// `K = ((base>>7)^(base>>15)^(base>>23)) & 15`.  A window is therefore an
/// exact bijection onto the 16 shards: rebuilding one 64 KiB contiguous run
/// means taking exactly one specific block from each shard, and the block a
/// given shard must supply is `base + (shard_index ^ K)` — computable without
/// searching.  (Two *adjacent* blocks share a shard with probability ~0.09 %,
/// which is why the previous greedy cross-shard pool could never merge.)
const WB_WINDOW_SHIFT: u32 = 4;
const WB_WINDOW_BLOCKS: usize = 1 << WB_WINDOW_SHIFT;
const _: () = assert!(WB_WINDOW_BLOCKS == BC_SHARDS);
/// At most one window per physical request slot.
const WB_MAX_WINDOWS: usize = ASYNC_FLUSH_BATCH_MAX;
/// Selection scratch size: eight windows of sixteen blocks.
const MAX_WRITEBACK_CANDIDATES: usize = WB_MAX_WINDOWS * WB_WINDOW_BLOCKS;

/// Spin census slot for the `write_block` "wait for the older in-flight
/// generation to be published" site.  Site ids are allocated in exactly one
/// place — [`crate::diag::perf::spin_site`] — this is only an alias.
#[cfg(feature = "perfdiag")]
const SPIN_SITE_WB_WAIT_OLDER: usize = crate::diag::perf::spin_site::WB_WAIT_OLDER;
/// Bounded exponential backoff cap for that same site.  It is entered from a
/// spin-lock context, so it must never await.  No device barrier is issued
/// while waiting: the run being waited on is claimed but not yet enqueued, so
/// a Flush would only push it further back (see the site for the argument).
const WAIT_OLDER_BACKOFF_MAX: usize = 1 << 8;

/// The mixing constant `K` of the 16-aligned writeback window based at `base`.
#[inline]
fn window_mix(base: u64) -> usize {
    let base = base as usize;
    ((base >> 7) ^ (base >> 15) ^ (base >> 23)) & (BC_SHARDS - 1)
}

const WRITEBACK_IDLE: u8 = 0;
const WRITEBACK_PENDING: u8 = 1;
const WRITEBACK_RUNNING: u8 = 2;
static WRITEBACK_STATE: AtomicU8 = AtomicU8::new(WRITEBACK_IDLE);
static WRITEBACK_WAITER: SpinSmpLock<Option<Waker>> = SpinSmpLock::new(None);

pub fn request_background_writeback() {
    // PENDING and RUNNING both guarantee a future pressure scan.  Ordinary
    // writers therefore perform only a shared load in those states; only the
    // rare IDLE edge takes ownership of the cacheline with a CAS and Waker lock.
    // The consumer closes the otherwise-dangerous RUNNING->IDLE window by
    // publishing IDLE first and then rescanning pressure before it sleeps.
    if WRITEBACK_STATE.load(Ordering::Relaxed) != WRITEBACK_IDLE {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackCoalesced);
        return;
    }
    if WRITEBACK_STATE
        .compare_exchange(
            WRITEBACK_IDLE,
            WRITEBACK_PENDING,
            Ordering::Release,
            Ordering::Relaxed,
        )
        .is_err()
    {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackCoalesced);
        return;
    }
    #[cfg(feature = "perfdiag")]
    crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackWake);
    let waiter = WRITEBACK_WAITER.lock().take();
    if let Some(waiter) = waiter {
        // Waking may immediately re-enter the executor; never do it under the
        // event lock.
        waiter.wake();
    }
}

pub async fn wait_for_writeback() {
    core::future::poll_fn(|cx| {
        if WRITEBACK_STATE
            .compare_exchange(
                WRITEBACK_PENDING,
                WRITEBACK_RUNNING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            return Poll::Ready(());
        }
        let mut waiter = WRITEBACK_WAITER.lock();
        // Recheck while holding the waiter lock.  A producer publishes PENDING
        // before taking this lock, so either we consume it here or it blocks
        // until the Waker is installed and then wakes us.  Retry PENDING if it
        // raced immediately after the first failed CAS.
        loop {
            match WRITEBACK_STATE.load(Ordering::Acquire) {
                WRITEBACK_PENDING => {
                    if WRITEBACK_STATE
                        .compare_exchange(
                            WRITEBACK_PENDING,
                            WRITEBACK_RUNNING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return Poll::Ready(());
                    }
                }
                WRITEBACK_IDLE => break,
                WRITEBACK_RUNNING => return Poll::Pending,
                _ => unreachable!("invalid block writeback state"),
            }
        }
        if waiter
            .as_ref()
            .map_or(true, |old| !old.will_wake(cx.waker()))
        {
            *waiter = Some(cx.waker().clone());
        }
        Poll::Pending
    })
    .await
}

/// End one drain episode before the caller rescans all mounted caches.  The
/// Release makes the transition visible to a writer that races after that
/// rescan; such a writer must publish a fresh PENDING token.
pub fn finish_background_writeback() {
    // There is exactly one background consumer, and producers never modify
    // RUNNING, so a store is sufficient and avoids another exclusive RMW.
    WRITEBACK_STATE.store(WRITEBACK_IDLE, Ordering::Release);
}

/// Claim another drain episode after an IDLE-state pressure rescan.  A writer
/// may have won IDLE->PENDING between the store and this call; consuming that
/// token directly avoids an unnecessary park/wake cycle.
pub fn resume_background_writeback() -> bool {
    if WRITEBACK_STATE
        .compare_exchange(
            WRITEBACK_IDLE,
            WRITEBACK_RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        return true;
    }
    WRITEBACK_STATE
        .compare_exchange(
            WRITEBACK_PENDING,
            WRITEBACK_RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

fn request_writeback() {
    request_background_writeback();
}

/// per-FS 块缓存（N 路分桶 + per-shard LRU + 写穿）
pub struct BlockCache {
    /// [4.2] N 个分片，按 block_num 哈希定位
    shards: [SpinSmpLock<Shard>; BC_SHARDS],
    /// 块大小（bytes）
    block_size: usize,
    /// Ownership quarantine for blocks whose old cached generation still has
    /// device I/O in flight.  The ext4 bitmap remains allocated until the
    /// background reaper completes the hand-off.
    pending_free_blocks: SpinSmpLock<BTreeSet<u64>>,
    pending_free_count: AtomicUsize,
    // [2026-07-26 删·A7] sync_pinned_blocks/sync_pin_count 已删。
}

// [2026-07-26 删·A7] SyncTargetSet 的 doc(fsync cutoff 语义描述)已随协议删除。
// (下面这些残句原属其 doc,一并中和:)
// One block generation that existed at an fsync cutoff.  The target is
// satisfied by the first completed writeback whose snapshot generation is at
// least `required_generation`; later concurrent dirties are intentionally not
// [2026-07-26 删·A7] struct SyncTarget 已删(仅被已删的 SyncTargetSet 使用)。

struct SelectedWriteback {
    shard_index: usize,
    block: u64,
    residency_id: u64,
    generation: u64,
    snapshot: Arc<Vec<u8>>,
    #[cfg(feature = "perfdiag")]
    origin_class: u8,
}

#[cfg(feature = "perfdiag")]
#[inline(always)]
fn current_exec_class() -> u8 {
    crate::processor::processor::current_task()
        .map(|task| task.perf_exec_class().min(u8::MAX as usize) as u8)
        .unwrap_or(0)
}

// [2026-07-26 删·A7] SyncTargetSet 及其 Drop 已删。

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockFreeClaim {
    /// No old DMA owns the cache entry; the bitmap may be cleared now.
    Ready,
    /// This caller installed the quarantine entry and owns the logical free.
    Deferred,
    /// Another caller already owns this logical free.
    AlreadyDeferred,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AsyncFlushScope {
    /// Background pressure episode: only shards still above the low-water mark
    /// participate.  Clean completions shrink those shards to LOW and no
    /// unrelated dirty shard is pulled into the batch.
    ActivePressure,
    /// Explicit persistence (sync/fsync/shutdown): every dirty shard is
    /// eligible regardless of cache occupancy.
    AllDirty,
}

/// Completion identity of one block inside a run.  The three-way check
/// (residency_id / writing_back / writeback_generation) is reconstructed from
/// this plus the run's base block number.
#[derive(Clone, Copy)]
struct BlockTicket {
    residency_id: u64,
    generation: u64,
}

impl BlockTicket {
    const EMPTY: Self = Self {
        residency_id: 0,
        generation: 0,
    };
}

/// Ticket set of one physical request.  A run is contiguous by construction, so
/// the i-th block is `first_block + i` and no per-block block number or shard
/// index has to be stored; the shard is recomputed from the block number.
/// Being `Copy` and inline, this replaces the two heap `Vec`s the previous
/// implementation allocated per run.
#[derive(Clone, Copy)]
struct RunTickets {
    first_block: u64,
    len: usize,
    blocks: [BlockTicket; RUN_BLOCKS_CAP],
}

/// Tracks every selected generation until its real device completion.  Task
/// cancellation transfers this guard together with the unfinished futures;
/// it must never make an older in-flight snapshot selectable again.
struct AsyncBatchGuard {
    cache: Arc<BlockCache>,
    /// One slot per physical request (run).  A run is one atomic device
    /// completion; every block inside it is finalized under its own shard lock.
    entries: [Option<RunTickets>; ASYNC_FLUSH_BATCH_MAX],
}

impl AsyncBatchGuard {
    /// Publish one device completion immediately.  Waiting for every request
    /// in a 32-entry batch kept an already-complete block quarantined behind
    /// the slowest request and made unlink wait far longer than its own I/O.
    ///
    /// One `index` names one multi-block run.  Contiguous block numbers hash
    /// into different shards, so every block is finalized under its *own* shard
    /// lock, taken and released one block at a time — no two shard locks are
    /// ever held simultaneously, preserving the existing lock order.
    fn complete_index(&mut self, index: usize, succeeded: bool) -> bool {
        let Some(tickets) = self.entries[index].take() else {
            return false;
        };
        for offset in 0..tickets.len {
            let block = tickets.first_block.wrapping_add(offset as u64);
            let residency_id = tickets.blocks[offset].residency_id;
            let generation = tickets.blocks[offset].generation;
            let mut shard = self.cache.shard_of(block).lock();
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackComplete);
            let mut remove = false;
            let over_low = shard.blocks.len() > PER_SHARD_LOW_CAP;
            if let Some(entry) = shard.blocks.get_mut(&block) {
                if entry.residency_id == residency_id
                    && entry.writing_back
                    && entry.writeback_generation == generation
                {
                    entry.writing_back = false;
                    entry.writeback_submitted = false;
                    entry.writeback_generation = 0;
                    if succeeded {
                        entry.persisted_generation = entry.persisted_generation.max(generation);
                        if entry.generation == generation {
                            // [A7] sync_pinned 判据已删(恒 false);sync_reservations 是另一回事,保留。
                            remove = !entry.dirty && over_low && entry.sync_reservations == 0;
                        } else {
                            #[cfg(feature = "perfdiag")]
                            crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackRedirty);
                            entry.dirty = true;
                        }
                    } else {
                        // A failed device request never advances durability.
                        // Make the exact generation selectable again after the
                        // current sync reservation is released, rather than
                        // publishing a false persisted_generation to fsync.
                        #[cfg(feature = "perfdiag")]
                        crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackRedirty);
                        entry.dirty = true;
                    }
                }
            }
            if remove {
                shard.blocks.remove(&block);
            }
        }
        true
    }
}

impl Drop for AsyncBatchGuard {
    fn drop(&mut self) {
        // Never make an in-flight block selectable merely because its waiter
        // was cancelled: VirtIO still owns the old DMA request and it may
        // complete after a newer write.  BatchContinuation transfers unfinished
        // futures to a detached kernel task, which is the only path that may
        // clear writing_back after observing actual completion.
        // If task creation itself becomes impossible during final shutdown,
        // leaving the entry resident/in-flight is still safe; the shutdown
        // quiesce path must drive it to completion before synchronous flush.
    }
}

type OwnedWriteFuture = Pin<Box<dyn Future<Output = DevResult<()>> + Send + 'static>>;

/// Cancellation-safe owner of one selected writeback batch.  Moving a request
/// future out of its syscall/background parent must not cancel device I/O or
/// release the cache generation.  The cold Drop path detaches this exact state
/// into another kernel task; the normal path pays no spawn or extra allocation.
struct BatchContinuation {
    writes: Option<[Option<OwnedWriteFuture>; ASYNC_FLUSH_BATCH_MAX]>,
    guard: Option<AsyncBatchGuard>,
    first_error: Option<DeviceErr>,
    complete: bool,
}

impl Unpin for BatchContinuation {}

impl BatchContinuation {
    fn new(
        writes: [Option<OwnedWriteFuture>; ASYNC_FLUSH_BATCH_MAX],
        guard: AsyncBatchGuard,
    ) -> Self {
        Self {
            writes: Some(writes),
            guard: Some(guard),
            first_error: None,
            complete: false,
        }
    }
}

impl Future for BatchContinuation {
    type Output = DevResult<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut pending = false;
        let mut completed_any = false;
        for (index, slot) in this.writes.as_mut().unwrap().iter_mut().enumerate() {
            let Some(future) = slot.as_mut() else {
                continue;
            };
            match future.as_mut().poll(cx) {
                Poll::Ready(result) => {
                    let succeeded = result.is_ok();
                    if let Err(error) = result {
                        if this.first_error.is_none() {
                            this.first_error = Some(error);
                        }
                    }
                    *slot = None;
                    completed_any |= this
                        .guard
                        .as_mut()
                        .unwrap()
                        .complete_index(index, succeeded);
                }
                Poll::Pending => pending = true,
            }
        }
        if completed_any {
            // Deferred block frees may be waiting for precisely this entry.
            // Ring once per poll burst after publishing all completed slots.
            request_background_writeback();
        }
        if pending {
            return Poll::Pending;
        }

        this.complete = true;
        this.writes.take();
        this.guard.take();
        Poll::Ready(match this.first_error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        })
    }
}

impl Drop for BatchContinuation {
    fn drop(&mut self) {
        if self.complete {
            return;
        }
        let Some(writes) = self.writes.take() else {
            return;
        };
        let Some(guard) = self.guard.take() else {
            return;
        };
        let first_error = self.first_error.take();
        // Re-wrap the state so cancellation of the detached task repeats this
        // transfer instead of ever exposing a block before its old DMA ends.
        crate::task::schedule::spawn_kernel_task(async move {
            let _ = BatchContinuation {
                writes: Some(writes),
                guard: Some(guard),
                first_error,
                complete: false,
            }
            .await;
        });
    }
}

impl BlockCache {
    /// 构造一个指定块大小的块缓存
    pub fn new(block_size: usize) -> Self {
        Self {
            shards: [const { SpinSmpLock::new(Shard::new()) }; BC_SHARDS],
            block_size,
            pending_free_blocks: SpinSmpLock::new(BTreeSet::new()),
            pending_free_count: AtomicUsize::new(0),
        }
    }

    /// [4.2] 按 block_num 定位分片
    #[inline]
    fn shard_index(&self, block_num: u64) -> usize {
        // Do not hash only the low four bits.  ext4 block groups are normally
        // power-of-two aligned (e.g. 32768 blocks), so every group's block and
        // inode bitmap has the same low bits; the old mask collapsed all
        // supposedly independent per-group allocation traffic onto one cache
        // lock.  Fold group-number bits down while preserving cheap indexing.
        let block = block_num as usize;
        // 15 folds the common 2^15-block group number directly into the shard
        // bits; the neighboring folds avoid depending on one exact mkfs layout.
        let mixed = block ^ (block >> 7) ^ (block >> 15) ^ (block >> 23);
        mixed & (BC_SHARDS - 1)
    }

    #[inline]
    fn shard_of(&self, block_num: u64) -> &SpinSmpLock<Shard> {
        &self.shards[self.shard_index(block_num)]
    }

    /// Blocks that may be merged into one physical device request, derived from
    /// the mounted block size rather than hardcoded.  4 KiB -> 16, 8 KiB -> 8.
    /// The bound is what keeps one run inside one request: a larger buffer is
    /// chopped into serial chunks by the driver while this layer publishes the
    /// whole run as submitted on the first poll, which would let a synchronous
    /// successor overtake the still-unwritten tail of the run.
    #[inline]
    fn max_blocks_per_request(&self) -> usize {
        (MAX_REQUEST_BYTES / self.block_size)
            .max(1)
            .min(RUN_BLOCKS_CAP)
    }

    // [2026-07-26 删·A7] block_is_sync_pinned(_locked) 已删,pin 集恒空。

    /// 块大小
    #[inline(always)]
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// 读取一个块（兼容接口）。会返回该块的完整可变副本；只读解析器
    /// 应使用 `read_block_shared` 避免在命中时拷贝 4 KiB payload。
    pub fn read_block(&self, bdev: &dyn crate::devices::BlockDevice, block_num: u64) -> Vec<u8> {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::BcOwnedCopy);
        self.read_block_shared(bdev, block_num).as_ref().clone()
    }

    /// Read-only shared snapshot.  No shard lock escapes this function: the
    /// Arc is cloned while locked and parsers may recursively fetch another
    /// block after the lock has been released.  Concurrent writers COW the
    /// resident Arc, so this snapshot cannot be changed under a parser.
    pub fn read_block_shared(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
    ) -> Arc<Vec<u8>> {
        {
            let mut sh = self.shard_of(block_num).lock();
            if let Some(entry) = sh.get_mut_and_stamp(block_num) {
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::inc(crate::diag::perf::Event::BcHit);
                return entry.data.clone();
            }
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::BcMiss);
        // miss：从设备读（锁外 I/O）+ 入缓存
        let buf = self.direct_read(bdev, block_num);
        self.insert(bdev, block_num, buf, false);
        // The miss I/O raced outside the shard lock.  A writer may have
        // installed newer dirty contents before our clean insert (which
        // correctly refuses to overwrite it).  Re-read the resident entry so
        // this caller also converges to that newer value instead of leaking
        // its stale disk snapshot to inode/extent/dirent parsing.
        let resident = {
            let mut sh = self.shard_of(block_num).lock();
            sh.get_mut_and_stamp(block_num)
                .map(|entry| entry.data.clone())
        };
        // Capacity pressure can evict our newly inserted clean entry between
        // `insert` returning and this recheck.  In that case no dirty state was
        // lost; obtain a fresh disk image instead of assuming residency.
        resident.unwrap_or_else(|| Arc::new(self.direct_read(bdev, block_num)))
    }

    /// 读取一个块到调用方提供的缓冲区（避免克隆）。
    pub fn read_block_into(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        out: &mut [u8],
    ) {
        let copy_len = core::cmp::min(out.len(), self.block_size);
        {
            let mut sh = self.shard_of(block_num).lock();
            if let Some(entry) = sh.get_mut_and_stamp(block_num) {
                out[..copy_len].copy_from_slice(&entry.data[..copy_len]);
                return;
            }
        }
        // 未命中(miss)
        self.direct_read_into(bdev, block_num, &mut out[..copy_len]);
        let mut data = vec![0u8; self.block_size];
        let n = core::cmp::min(data.len(), copy_len);
        data[..n].copy_from_slice(&out[..n]);
        if copy_len < self.block_size {
            self.direct_read_into(bdev, block_num, &mut data);
        }
        self.insert(bdev, block_num, data, false);

        // 锁外 miss 读与同块写者竞争时，insert 会正确拒绝用旧盘快照
        // 覆盖已存在的新缓存项；调用方的 out 也必须同样收敛到该新值。
        // 否则缓存内部虽然正确，本次读仍会向上层泄漏旧数据。
        let mut sh = self.shard_of(block_num).lock();
        if let Some(entry) = sh.get_mut_and_stamp(block_num) {
            out[..copy_len].copy_from_slice(&entry.data[..copy_len]);
        }
    }

    /// 把一个块读入调用方缓冲，但不把本次 miss 的文件数据复制进块缓存。
    ///
    /// FilePageCache 会持有这些数据页；再将同一个 4KiB 块放入 BlockCache
    /// 只会双倍占用内存，并把仅 16MiB 的块缓存从 inode/bitmap/extent/dirent
    /// 等元数据中挤掉。命中时仍必须优先返回缓存内容：其中可能有尚未回写的
    /// 最新文件数据。盘读期间若有并发写者安装了缓存项，读完后再检一次，
    /// 避免把旧盘快照交给调用方。
    pub fn read_file_block_into(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        out: &mut [u8],
    ) {
        let copy_len = core::cmp::min(out.len(), self.block_size);
        {
            let mut sh = self.shard_of(block_num).lock();
            if let Some(entry) = sh.get_mut_and_stamp(block_num) {
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::inc(crate::diag::perf::Event::BcFileHit);
                out[..copy_len].copy_from_slice(&entry.data[..copy_len]);
                return;
            }
        }

        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::BcFileMiss);

        self.direct_read_into(bdev, block_num, &mut out[..copy_len]);

        // miss 的盘 I/O 在锁外完成。若此间同块被修改/回填，缓存内容
        // 不早于我们刚读到的盘快照；用它覆盖 out 才不会泄漏旧数据。
        let mut sh = self.shard_of(block_num).lock();
        if let Some(entry) = sh.get_mut_and_stamp(block_num) {
            out[..copy_len].copy_from_slice(&entry.data[..copy_len]);
        }
    }

    /// `read_file_block_into` 的任务级异步版。缓存命中仍是纯内存快路；
    /// miss 通过 BlockDevice 的请求拥有型 future 等待，不占住当前 vCPU。
    /// 同步版的“盘读后再检缓存”竞争收敛在此完整保留。
    pub async fn read_file_block_into_async(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        out: &mut [u8],
    ) {
        let copy_len = core::cmp::min(out.len(), self.block_size);
        {
            let mut sh = self.shard_of(block_num).lock();
            if let Some(entry) = sh.get_mut_and_stamp(block_num) {
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::inc(crate::diag::perf::Event::BcFileHit);
                out[..copy_len].copy_from_slice(&entry.data[..copy_len]);
                return;
            }
        }

        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::BcFileMiss);

        self.direct_read_into_async(bdev, block_num, &mut out[..copy_len])
            .await;

        let mut sh = self.shard_of(block_num).lock();
        if let Some(entry) = sh.get_mut_and_stamp(block_num) {
            out[..copy_len].copy_from_slice(&entry.data[..copy_len]);
        }
    }

    /// 写一个块（写穿语义保留:本调用返回前落盘）。
    /// ★[序统一] 前因——旧实现【先锁外 direct_write、后锁内改缓存】且 miss 不插缓存:
    ///   两核并发 write_block 时设备序与缓存序可反转(缓存旧值标 clean,永不自愈);
    ///   并发读 miss 可把落盘前的旧盘数据回填成 clean,长期遮蔽新值(dirent 丢更新)。
    ///   后果——改为【缓存先行】:锁内更新/插入条目(dirty),再持 writing_back 在途标记落盘;
    ///   在途标记与逐出写回互斥,杜绝同块两路 direct_write 扇区交织的撕裂写。
    pub fn write_block(&self, bdev: &dyn crate::devices::BlockDevice, block_num: u64, data: &[u8]) {
        let copy_len = core::cmp::min(data.len(), self.block_size);
        if copy_len < self.block_size {
            // 部分块写(现役调用方不出现):保持旧语义——直写落盘+仅更新已有条目。
            self.direct_write(bdev, block_num, data);
            let wake_background = {
                let mut sh = self.shard_of(block_num).lock();
                let over_soft = sh.blocks.len() > PER_SHARD_SOFT_CAP;
                sh.get_mut_and_stamp(block_num).map_or(false, |entry| {
                    let became_dirty = !entry.dirty && !entry.writing_back;
                    Arc::make_mut(&mut entry.data)[..copy_len].copy_from_slice(&data[..copy_len]);
                    entry.generation = entry
                        .generation
                        .checked_add(1)
                        .expect("block content generation wrapped");
                    #[cfg(feature = "perfdiag")]
                    {
                        entry.perf_origin_class = current_exec_class();
                    }
                    entry.dirty = true; // 交逐出写回落盘,不标 clean(缓存序与设备序可能已反转)
                    became_dirty && over_soft
                })
            };
            if wake_background {
                request_writeback();
            }
            return;
        }
        enum Step {
            Write(Arc<Vec<u8>>, u64, u64),
            WaitForOlder(Arc<Vec<u8>>, u64, u64),
            Insert,
        }
        loop {
            let step = {
                let mut sh = self.shard_of(block_num).lock();
                match sh.get_mut_and_stamp(block_num) {
                    Some(entry) => {
                        Arc::make_mut(&mut entry.data)[..copy_len]
                            .copy_from_slice(&data[..copy_len]);
                        entry.generation = entry
                            .generation
                            .checked_add(1)
                            .expect("block content generation wrapped");
                        #[cfg(feature = "perfdiag")]
                        {
                            entry.perf_origin_class = current_exec_class();
                        }
                        entry.dirty = true;
                        if entry.writing_back {
                            // Freeze selection after the older request clears.
                            // This synchronous generation must become the next
                            // FIFO write before initialized extent metadata is
                            // allowed to become visible.
                            entry.sync_reservations = entry
                                .sync_reservations
                                .checked_add(1)
                                .expect("block sync reservation overflow");
                            Step::WaitForOlder(
                                entry.data.clone(),
                                entry.residency_id,
                                entry.generation,
                            )
                        } else {
                            entry.dirty = false;
                            entry.writing_back = true;
                            entry.writeback_submitted = true;
                            entry.writeback_generation = entry.generation;
                            Step::Write(entry.data.clone(), entry.residency_id, entry.generation)
                        }
                    }
                    None => Step::Insert,
                }
            };
            match step {
                Step::Write(d, residency_id, generation) => {
                    self.direct_write(bdev, block_num, &d); // 锁外落盘(在途标记保护)
                    {
                        let mut sh = self.shard_of(block_num).lock();
                        if let Some(entry) = sh.blocks.get_mut(&block_num) {
                            if entry.residency_id != residency_id
                                || !entry.writing_back
                                || entry.writeback_generation != generation
                            {
                                return;
                            }
                            entry.writing_back = false;
                            entry.writeback_submitted = false;
                            entry.writeback_generation = 0;
                            entry.persisted_generation = entry.persisted_generation.max(generation);
                            if entry.generation != generation {
                                entry.dirty = true;
                            }
                            // 条目保留(dirent 块通常仍热);在途中若被再次弄脏,交后续写穿/逐出处理。
                        }
                    }
                    // A deferred free may be waiting for this exact transition.
                    request_background_writeback();
                    return;
                }
                Step::WaitForOlder(d, residency_id, generation) => {
                    // Selection marks writing_back before the async request's
                    // first poll.  Wait only for that very short publication
                    // window; once submitted, the synchronous request enters
                    // the same FIFO behind it and may safely block for its own
                    // completion without allowing an old snapshot to overtake.
                    //
                    // [C1] This runs in a spin-lock context (callers hold ext4
                    // group/inode guards), so it must never await.  A naked
                    // `spin_loop` burned a whole vCPU while the very core that
                    // has to publish the marker was waiting for CPU time.  Use
                    // bounded exponential backoff to cut that pressure.
                    //
                    // Deliberately NO barrier inside this loop.  Here the older
                    // run is claimed but *not yet enqueued*
                    // (`writing_back && !writeback_submitted`), so a Flush
                    // issued now would take the queue head and push the very
                    // run we are waiting for behind itself — a self-inflicted
                    // delay, not progress.  The FIFO barrier belongs after the
                    // wait and before the synchronous write; see [A1] below.
                    #[cfg(feature = "perfdiag")]
                    let spin_started = crate::diag::perf::ticks();
                    let mut backoff = 1usize;
                    loop {
                        let ready = {
                            let sh = self.shard_of(block_num).lock();
                            match sh.blocks.get(&block_num) {
                                Some(entry) if entry.residency_id == residency_id => {
                                    !entry.writing_back || entry.writeback_submitted
                                }
                                _ => {
                                    #[cfg(feature = "perfdiag")]
                                    crate::diag::perf::record_spin_site(
                                        SPIN_SITE_WB_WAIT_OLDER,
                                        crate::diag::perf::ticks().wrapping_sub(spin_started),
                                    );
                                    return;
                                }
                            }
                        };
                        if ready {
                            break;
                        }
                        for _ in 0..backoff {
                            core::hint::spin_loop();
                        }
                        if backoff < WAIT_OLDER_BACKOFF_MAX {
                            backoff <<= 1;
                        }
                    }
                    #[cfg(feature = "perfdiag")]
                    crate::diag::perf::record_spin_site(
                        SPIN_SITE_WB_WAIT_OLDER,
                        crate::diag::perf::ticks().wrapping_sub(spin_started),
                    );
                    // [A1] The older asynchronous generation (M) and this
                    // synchronous generation (N) target the same sectors and
                    // are concurrently in flight.  virtio-blk gives no ordering
                    // guarantee between two outstanding requests, so without a
                    // barrier the *older* image can be applied last: the cache
                    // would then believe generation N is durable while the
                    // platter still holds M — silent ext4 corruption.  Fence
                    // the FIFO before issuing the synchronous write.
                    bdev.direct_flush();
                    self.direct_write(bdev, block_num, &d);
                    {
                        let mut sh = self.shard_of(block_num).lock();
                        let Some(entry) = sh.blocks.get_mut(&block_num) else {
                            return;
                        };
                        if entry.residency_id != residency_id {
                            return;
                        }
                        entry.sync_reservations = entry
                            .sync_reservations
                            .checked_sub(1)
                            .expect("block sync reservation underflow");
                        entry.writing_back = false;
                        entry.writeback_submitted = false;
                        entry.writeback_generation = 0;
                        entry.persisted_generation = entry.persisted_generation.max(generation);
                        entry.dirty = entry.generation != generation;
                    }
                    request_background_writeback();
                    return;
                }
                Step::Insert => {
                    let mut buf = vec![0u8; self.block_size];
                    buf.copy_from_slice(&data[..self.block_size]);
                    self.insert(bdev, block_num, buf, true); // 经 insert 走容量/逐出协议
                }
            }
        }
    }

    /// ★[冷写提速] 整块覆盖写回（write-back，免"写前读"）：以 data 直接占用该块缓存条目并标脏，
    ///   【不 direct_read 旧内容】。仅用于【整块全覆盖】(数据块全块写)——内容完全由调用方提供，
    ///   读旧内容纯属浪费。实测 modify_block 对每个新数据块先 direct_read(8 扇区 WFI 无预取 ~107ms/块)
    ///   是 iozone 冷写 ~20kB/s 的根因；改用本方法后整块写零盘读。dirty=true 延迟落盘，与 modify_block
    ///   写回语义一致；脏块由软水位后台批量回写，sync/关机仍执行完整落盘。
    ///   data 长度须等于 block_size。
    pub fn store_block(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        data: alloc::vec::Vec<u8>,
    ) {
        // insert 已处理超容量逐出(锁内挑 victim、脏块落盘放锁外)，并以新内容覆盖既有条目。
        self.insert(bdev, block_num, data, true);
    }

    /// 修改缓存中一个块的局部（读-改-写语义），用于 bitmap/dirent 原子更新。
    pub fn modify_block<R, F>(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        f: F,
    ) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        // [4.2/缺陷C] 读-改-写在【同一分片锁内】原子完成；miss 的盘读放锁外、循环重试。
        // ★ [退出/元数据争用修复] 改【写回 write-back】：锁内只做 RMW + 标脏 + touch，【不在锁内落盘】。
        //   原写穿(direct_write)会在调用方持有的 per-group bitmap 锁(lock_group)内做慢块 IO(WFI),
        //   并发同 group 的 alloc/free(如 iozone -t 收尾多进程同时 unlink 同目录文件)全序列化在该锁上、
        //   每个持锁做多次写穿 IO → 10000 自旋争用崩溃(实测 LOCK_STALL @ mod.rs:171)。
        //   写回后:脏块由【逐出时回写(insert 内已回写 dirty victim)】落盘（flush_all 现无 sync/shutdown 调用方）;
        //   运行期所有读经本缓存命中→看到最新值,语义一致。eviction 回写已验证安全(见 insert)。
        let (result, wake_background) = loop {
            let mut sh = self.shard_of(block_num).lock();
            let over_soft = sh.blocks.len() > PER_SHARD_SOFT_CAP;
            if let Some(entry) = sh.get_mut_and_stamp(block_num) {
                let became_dirty = !entry.dirty && !entry.writing_back;
                // Spell out the owned buffer type here.  The closure accepts a
                // slice, which otherwise makes `Arc::make_mut` infer
                // `Arc<[u8]>` instead of the cache's `Arc<Vec<u8>>`.
                let data: &mut Vec<u8> = Arc::make_mut(&mut entry.data);
                let r = f(data.as_mut_slice());
                entry.generation = entry
                    .generation
                    .checked_add(1)
                    .expect("block content generation wrapped");
                #[cfg(feature = "perfdiag")]
                {
                    entry.perf_origin_class = current_exec_class();
                }
                entry.dirty = true;
                break (r, became_dirty && over_soft);
            }
            drop(sh);
            let buf = self.direct_read(bdev, block_num);
            self.insert(bdev, block_num, buf, false);
        };
        if wake_background {
            request_writeback();
        }
        result
    }

    /// Mutate two already-resident blocks atomically with respect to cache
    /// eviction, without ever performing device I/O.  Bitmap allocation/free
    /// uses this while holding a short group-descriptor guard, so a cache miss
    /// is reported to the caller instead of turning that spin critical section
    /// into a synchronous VirtIO wait.
    pub fn modify_two_resident<R, F>(&self, first: u64, second: u64, f: F) -> Option<R>
    where
        F: FnOnce(&mut [u8], &mut [u8]) -> R,
    {
        if first == second {
            return None;
        }
        let first_index = self.shard_index(first);
        let second_index = self.shard_index(second);

        let (result, wake_background) = if first_index == second_index {
            let mut shard = self.shards[first_index].lock();
            if !shard.blocks.contains_key(&first) || !shard.blocks.contains_key(&second) {
                return None;
            }
            let over_soft = shard.blocks.len() > PER_SHARD_SOFT_CAP;
            // Both entries are protected by this shard guard.  Temporarily
            // removing them gives Rust two disjoint mutable values without raw
            // pointers; they are reinserted before the guard is released.
            let mut first_entry = shard.blocks.remove(&first).unwrap();
            let mut second_entry = shard.blocks.remove(&second).unwrap();
            first_entry.last_used = shard.next_stamp();
            second_entry.last_used = shard.next_stamp();
            let first_became_dirty = !first_entry.dirty && !first_entry.writing_back;
            let second_became_dirty = !second_entry.dirty && !second_entry.writing_back;
            let first_data: &mut Vec<u8> = Arc::make_mut(&mut first_entry.data);
            let second_data: &mut Vec<u8> = Arc::make_mut(&mut second_entry.data);
            let result = f(first_data.as_mut_slice(), second_data.as_mut_slice());
            first_entry.generation = first_entry
                .generation
                .checked_add(1)
                .expect("block content generation wrapped");
            second_entry.generation = second_entry
                .generation
                .checked_add(1)
                .expect("block content generation wrapped");
            #[cfg(feature = "perfdiag")]
            {
                let origin = current_exec_class();
                first_entry.perf_origin_class = origin;
                second_entry.perf_origin_class = origin;
            }
            first_entry.dirty = true;
            second_entry.dirty = true;
            shard.blocks.insert(first, first_entry);
            shard.blocks.insert(second, second_entry);
            (
                result,
                over_soft && (first_became_dirty || second_became_dirty),
            )
        } else {
            let (low_index, high_index) = if first_index < second_index {
                (first_index, second_index)
            } else {
                (second_index, first_index)
            };
            let mut low = self.shards[low_index].lock();
            let mut high = self.shards[high_index].lock();
            let low_over = low.blocks.len() > PER_SHARD_SOFT_CAP;
            let high_over = high.blocks.len() > PER_SHARD_SOFT_CAP;
            let (first_entry, second_entry) = if first_index < second_index {
                (
                    low.get_mut_and_stamp(first)?,
                    high.get_mut_and_stamp(second)?,
                )
            } else {
                (
                    high.get_mut_and_stamp(first)?,
                    low.get_mut_and_stamp(second)?,
                )
            };
            let first_became_dirty = !first_entry.dirty && !first_entry.writing_back;
            let second_became_dirty = !second_entry.dirty && !second_entry.writing_back;
            let first_data: &mut Vec<u8> = Arc::make_mut(&mut first_entry.data);
            let second_data: &mut Vec<u8> = Arc::make_mut(&mut second_entry.data);
            let result = f(first_data.as_mut_slice(), second_data.as_mut_slice());
            first_entry.generation = first_entry
                .generation
                .checked_add(1)
                .expect("block content generation wrapped");
            second_entry.generation = second_entry
                .generation
                .checked_add(1)
                .expect("block content generation wrapped");
            #[cfg(feature = "perfdiag")]
            {
                let origin = current_exec_class();
                first_entry.perf_origin_class = origin;
                second_entry.perf_origin_class = origin;
            }
            first_entry.dirty = true;
            second_entry.dirty = true;
            (
                result,
                (first_became_dirty
                    && if first_index == low_index {
                        low_over
                    } else {
                        high_over
                    })
                    || (second_became_dirty
                        && if second_index == low_index {
                            low_over
                        } else {
                            high_over
                        }),
            )
        };
        if wake_background {
            request_writeback();
        }
        Some(result)
    }

    /// Remove a block only when no old DMA write owns it.  This operation never
    /// waits: callers keep the allocation bitmap bit set and quarantine a false
    /// result until the async completion publishes `writing_back = false`.
    pub fn try_discard_block(&self, block_num: u64) -> bool {
        let mut shard = self.shard_of(block_num).lock();
        match shard.blocks.get(&block_num) {
            Some(entry) if entry.writing_back || entry.sync_reservations != 0 => false,
            _ => {
                shard.blocks.remove(&block_num);
                true
            }
        }
    }

    /// Atomically claim a logical block free against both writeback completion
    /// and duplicate frees.  Lock order is cache shard -> quarantine; no path
    /// ever holds the quarantine while acquiring a cache shard.
    pub fn claim_block_free(&self, block_num: u64) -> BlockFreeClaim {
        let shard_lock = self.shard_of(block_num);
        let mut shard = shard_lock.lock();
        let writing_back = shard.blocks.get(&block_num).map_or(false, |entry| {
            entry.writing_back || entry.sync_reservations != 0
        });
        // Ordinary frees never touch the quarantine cacheline.  Only when the
        // atomic hint says some exceptional in-flight block exists do we pay
        // for the set lookup needed to reject a duplicate delayed free.
        if self.pending_free_count.load(Ordering::Acquire) != 0 {
            let pending = self.pending_free_blocks.lock();
            if pending.contains(&block_num) {
                return BlockFreeClaim::AlreadyDeferred;
            }
        }
        if writing_back {
            let mut pending = self.pending_free_blocks.lock();
            if !pending.insert(block_num) {
                return BlockFreeClaim::AlreadyDeferred;
            }
            self.pending_free_count.fetch_add(1, Ordering::Release);
            drop(pending);
            drop(shard);
            request_background_writeback();
            return BlockFreeClaim::Deferred;
        }
        shard.blocks.remove(&block_num);
        BlockFreeClaim::Ready
    }

    /// Allocation-only stale-cache invalidation.  A normal 0 -> 1 bitmap
    /// transition cannot already be quarantined, so its hot path needs only
    /// the target cache shard and never bounces the global pending-free lock.
    pub fn prepare_allocated_block(&self, block_num: u64) -> bool {
        let mut shard = self.shard_of(block_num).lock();
        if shard.blocks.get(&block_num).map_or(false, |entry| {
            entry.writing_back || entry.sync_reservations != 0
        }) {
            let mut pending = self.pending_free_blocks.lock();
            if pending.insert(block_num) {
                self.pending_free_count.fetch_add(1, Ordering::Release);
            }
            drop(pending);
            drop(shard);
            request_background_writeback();
            return false;
        }
        shard.blocks.remove(&block_num);
        true
    }

    /// Reaper-side invalidation.  The quarantine entry remains installed until
    /// the bitmap transaction commits under the descriptor guard.
    pub fn try_discard_pending_block(&self, block_num: u64) -> bool {
        self.try_discard_block(block_num)
    }

    pub fn pending_block_frees(&self, budget: usize) -> Vec<u64> {
        let mut snapshot = Vec::with_capacity(budget);
        let pending = self.pending_free_blocks.lock();
        snapshot.extend(pending.iter().take(budget).copied());
        snapshot
    }

    /// Rare fallback when prefetched bitmap/GDT entries were evicted between
    /// prefetch and descriptor acquisition.  The caller still holds the
    /// descriptor guard, so these already-invalidated blocks can be moved into
    /// quarantine without an ownership window.
    pub fn defer_claimed_block_frees(&self, blocks: &[u64]) {
        let mut pending = self.pending_free_blocks.lock();
        for block in blocks {
            if pending.insert(*block) {
                self.pending_free_count.fetch_add(1, Ordering::Release);
            }
        }
        drop(pending);
        if !blocks.is_empty() {
            request_background_writeback();
        }
    }

    /// Caller holds the corresponding ext4 descriptor guard: descriptor ->
    /// quarantine is the final ownership hand-off order.
    pub fn complete_block_frees(&self, blocks: &[u64]) {
        let mut pending = self.pending_free_blocks.lock();
        for block in blocks {
            if pending.remove(block) {
                self.pending_free_count.fetch_sub(1, Ordering::Release);
            }
        }
    }

    pub fn has_pending_block_frees(&self) -> bool {
        self.pending_free_count.load(Ordering::Acquire) != 0
    }

    /// Discard one block without writing dirty data back.
    ///
    /// A resident write-back keeps doing device I/O after dropping the shard
    /// lock.  Removing that entry immediately would allow the same block number
    /// to be inserted for a new allocation while the old I/O is still in
    /// flight; the late completion could then overwrite the new owner (and its
    /// completion path could mistake the replacement for its own entry).  Wait
    /// until the resident write-back finishes before removing the entry.
    ///
    /// The caller must serialize block ownership while this runs.  The bitmap
    /// allocator does that with the block group's descriptor lock, so a freed
    /// block cannot be reallocated between the wait and removal.
    pub fn discard_block(&self, block_num: u64) {
        // Allocation calls this only after the deferred-free protocol has
        // cleared the bitmap bit, which implies every old DMA has completed.
        // Never reintroduce the former unbounded synchronous spin here.
        debug_assert!(self.try_discard_block(block_num));
    }

    /// Backwards-compatible name for callers that only need cache invalidation.
    /// The same ownership-serialization requirement as `discard_block` applies.
    #[allow(dead_code)]
    pub fn invalidate(&self, block_num: u64) {
        self.discard_block(block_num);
    }
    // [2026-07-26 删·A7] capture_sync_targets 已删(唯一调用者 capture_sync_cutoff_locked 已随 A5 删除)。

    // [2026-07-26 删·A7] flush_sync_targets 已删(同上)。

    // [2026-07-26 删除] flush_all(同步全刷):唯一调用者是已删的关机全量落盘;运行中 sync 走 async 版。

    /// Write a bounded batch from every dirty shard.  This is the explicit
    /// persistence API used by sync/fsync-style callers and deliberately
    /// ignores background pressure thresholds.
    pub async fn flush_some_async(
        self: &Arc<Self>,
        bdev: Arc<dyn crate::devices::BlockDevice>,
        budget: usize,
    ) -> DevResult<usize> {
        self.flush_some_async_scoped(bdev, budget, AsyncFlushScope::AllDirty)
            .await
    }

    /// Write one background pressure batch.  Only shards above LOW may supply
    /// candidates; unused slots stay unused instead of flushing unrelated
    /// metadata merely to fill the device queue.
    pub(super) async fn flush_some_pressure_async(
        self: &Arc<Self>,
        bdev: Arc<dyn crate::devices::BlockDevice>,
        budget: usize,
    ) -> usize {
        self.flush_some_async_scoped(bdev, budget, AsyncFlushScope::ActivePressure)
            .await
            .unwrap_or(0)
    }

    /// Shared multi-flight writeback engine.  The first poll of every child
    /// future is performed before waiting for any one completion, so up to the
    /// device engine's eight-request limit is outstanding.
    ///
    /// ── Window-driven selection ──
    /// Adjacent ext4 blocks land in the *same* shard with probability ~0.09 %,
    /// so the previous greedy "collect a wide pool, sort, cut runs" strategy
    /// could not merge anything: one shard filled the pool with 128 mutually
    /// distant blocks, 120 of them were rolled back every batch and the merge
    /// ratio was pinned at 1.00.  A 16-aligned *window* instead maps bijectively
    /// onto the 16 shards (see [`WB_WINDOW_SHIFT`]), so rebuilding a 64 KiB run
    /// means asking each shard for one directly computed block.  The batch is
    /// therefore: anchor probe -> window choice -> eligibility probe -> run
    /// planning -> claim -> submit, with one lock held at a time and only
    /// blocks that will really be written ever flipped to `writing_back`.
    async fn flush_some_async_scoped(
        self: &Arc<Self>,
        bdev: Arc<dyn crate::devices::BlockDevice>,
        budget: usize,
        scope: AsyncFlushScope,
    ) -> DevResult<usize> {
        let candidate_cap = budget.min(MAX_WRITEBACK_CANDIDATES);
        if candidate_cap == 0 {
            return Ok(0);
        }
        let run_cap = self.max_blocks_per_request();

        // ── Phase 1 · anchor probe (one lock per shard) ─────────────────────
        // Take the lowest eligible dirty block of every shard.  "Lowest" is
        // what guarantees liveness: every dirty block eventually becomes the
        // lowest one of its own shard, so window-driven selection can never
        // starve a block that no window happened to cover.
        let mut anchors = [0u64; BC_SHARDS];
        let mut anchor_len = 0usize;
        for shard_lock in self.shards.iter() {
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::inc_counter(crate::diag::perf::Counter::WbCollectLocks);
            let anchor = {
                let shard = shard_lock.lock();
                // ActivePressure keeps its original meaning: a shard at or
                // below the low-water mark donates no anchor.  The former
                // O(shard) in-flight rescan is gone — one anchor per shard per
                // batch already throttles a shard sitting at LOW+1, and that
                // rescan walked up to PER_SHARD_HARD_CAP entries under the
                // lock on every single batch.
                if matches!(scope, AsyncFlushScope::ActivePressure)
                    && shard.blocks.len() <= PER_SHARD_LOW_CAP
                {
                    continue;
                }
                shard
                    .blocks
                    .iter()
                    .find(|(_, entry)| {
                        entry.dirty && !entry.writing_back && entry.sync_reservations == 0
                    })
                    .map(|(&block, _)| block)
            };
            if let Some(anchor) = anchor {
                anchors[anchor_len] = anchor;
                anchor_len += 1;
            }
        }
        if anchor_len == 0 {
            return Ok(0);
        }

        // ── Phase 2 · window choice ────────────────────────────────────────
        // Sorting makes duplicate windows adjacent (so dedup is a single
        // comparison) and hands the device an ascending LBA stream.
        anchors[..anchor_len].sort_unstable();
        let mut window_base = [0u64; WB_MAX_WINDOWS];
        let mut window_k = [0usize; WB_MAX_WINDOWS];
        let mut window_len = 0usize;
        for &anchor in &anchors[..anchor_len] {
            let base = anchor & !(WB_WINDOW_BLOCKS as u64 - 1);
            if window_len != 0 && window_base[window_len - 1] == base {
                continue;
            }
            if window_len == WB_MAX_WINDOWS {
                break;
            }
            window_base[window_len] = base;
            window_k[window_len] = window_mix(base);
            window_len += 1;
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::add_counter(crate::diag::perf::Counter::WbAnchorWindows, window_len);

        // ── Phase 3 · window probe (read-only, one lock per shard) ─────────
        // A window covers every shard exactly once, so a shard only looks up
        // `window_len` directly computed block numbers — no scanning.  Nothing
        // is mutated here on purpose: knowing the whole eligibility map before
        // claiming anything is what lets phase 5 flip *only* blocks that will
        // really be submitted.  That is what structurally removes the previous
        // design's leftover pool (up to 120 rollback lock round-trips and the
        // matching window of blocks parked in a "ghost" writing_back state).
        let mut eligible = [false; MAX_WRITEBACK_CANDIDATES];
        for (shard_index, shard_lock) in self.shards.iter().enumerate() {
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::inc_counter(crate::diag::perf::Counter::WbCollectLocks);
            let shard = shard_lock.lock();
            for slot in 0..window_len {
                let offset = shard_index ^ window_k[slot];
                let block = window_base[slot] + offset as u64;
                debug_assert_eq!(self.shard_index(block), shard_index);
                if shard.blocks.get(&block).map_or(false, |entry| {
                    entry.dirty && !entry.writing_back && entry.sync_reservations == 0
                }) {
                    eligible[slot * WB_WINDOW_BLOCKS + offset] = true;
                }
            }
        }

        // ── Phase 4 · run planning (lock-free) ─────────────────────────────
        // Cut each window into ascending contiguous segments, each at most
        // `run_cap` blocks, until either the request window or the caller's
        // block budget is exhausted.
        let mut planned = [(0usize, 0usize); WB_MAX_WINDOWS];
        let mut planned_len = 0usize;
        let mut planned_blocks = 0usize;
        let mut accept = [false; MAX_WRITEBACK_CANDIDATES];
        'plan: for slot in 0..window_len {
            let origin = slot * WB_WINDOW_BLOCKS;
            let mut offset = 0usize;
            while offset < WB_WINDOW_BLOCKS {
                if !eligible[origin + offset] {
                    offset += 1;
                    continue;
                }
                let limit = run_cap.min(candidate_cap - planned_blocks);
                // Defence in depth: a zero limit would leave `end == offset`,
                // append a zero-length run and never advance `offset` — an
                // unbreakable loop with the shard already claimed.  Today the
                // exact-equality break below and `run_cap >= 1` make this
                // unreachable, but the budget arithmetic must never be one
                // refactor away from hanging the writeback task.
                if limit == 0 {
                    break 'plan;
                }
                let mut end = offset;
                while end < WB_WINDOW_BLOCKS && eligible[origin + end] && end - offset < limit {
                    end += 1;
                }
                for index in (origin + offset)..(origin + end) {
                    accept[index] = true;
                }
                planned[planned_len] = (origin + offset, end - offset);
                planned_len += 1;
                planned_blocks += end - offset;
                offset = end;
                if planned_len == WB_MAX_WINDOWS || planned_blocks == candidate_cap {
                    break 'plan;
                }
            }
        }
        if planned_len == 0 {
            return Ok(0);
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::add_counter(crate::diag::perf::Counter::WbCandidates, planned_blocks);

        // ── Phase 5 · claim (one lock per shard, never two at once) ────────
        let mut selected: [Option<SelectedWriteback>; MAX_WRITEBACK_CANDIDATES] =
            core::array::from_fn(|_| None);
        for (shard_index, shard_lock) in self.shards.iter().enumerate() {
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::inc_counter(crate::diag::perf::Counter::WbCollectLocks);
            let mut shard = shard_lock.lock();
            for slot in 0..window_len {
                let offset = shard_index ^ window_k[slot];
                let index = slot * WB_WINDOW_BLOCKS + offset;
                if !accept[index] {
                    continue;
                }
                let block = window_base[slot] + offset as u64;
                let Some(entry) = shard.blocks.get_mut(&block) else {
                    continue;
                };
                // Re-check under the claiming lock; the probe ran without it.
                if !entry.dirty || entry.writing_back || entry.sync_reservations != 0 {
                    continue;
                }
                let generation = entry.generation;
                entry.dirty = false;
                entry.writing_back = true;
                entry.writeback_submitted = false;
                entry.writeback_generation = generation;
                selected[index] = Some(SelectedWriteback {
                    shard_index,
                    block,
                    residency_id: entry.residency_id,
                    generation,
                    snapshot: entry.data.clone(),
                    #[cfg(feature = "perfdiag")]
                    origin_class: entry.perf_origin_class,
                });
            }
        }

        // ── Phase 6 · final runs ───────────────────────────────────────────
        // A block that lost eligibility between probe and claim leaves a hole;
        // split the planned run there rather than ever writing a foreign image
        // at that address.  Only such a race can push the run count past the
        // device window, and only then is anything rolled back at all.
        let mut runs = [(0usize, 0usize); ASYNC_FLUSH_BATCH_MAX];
        let mut run_len = 0usize;
        let mut budget_spent = false;
        for &(start, len) in &planned[..planned_len] {
            let mut index = start;
            while index < start + len {
                if selected[index].is_none() {
                    index += 1;
                    continue;
                }
                if budget_spent {
                    if let Some(sel) = selected[index].take() {
                        self.rollback_selection(sel);
                    }
                    index += 1;
                    continue;
                }
                let mut end = index;
                while end < start + len && selected[end].is_some() && end - index < run_cap {
                    end += 1;
                }
                runs[run_len] = (index, end - index);
                run_len += 1;
                budget_spent = run_len == ASYNC_FLUSH_BATCH_MAX;
                index = end;
            }
        }

        #[cfg(feature = "perfdiag")]
        {
            let submitted: usize = runs[..run_len].iter().map(|&(_, len)| len).sum();
            if submitted != 0 {
                match scope {
                    AsyncFlushScope::ActivePressure => {
                        crate::diag::perf::inc(crate::diag::perf::Event::BcPressureBatch);
                        crate::diag::perf::add(
                            crate::diag::perf::Event::BcPressureSelected,
                            submitted,
                        );
                    }
                    AsyncFlushScope::AllDirty => {
                        crate::diag::perf::inc(crate::diag::perf::Event::BcExplicitBatch);
                        crate::diag::perf::add(
                            crate::diag::perf::Event::BcExplicitSelected,
                            submitted,
                        );
                    }
                }
            }
        }
        self.submit_runs_async(bdev, &mut selected, &runs[..run_len])
            .await
    }

    /// Thin adapter used by the targeted fsync-cutoff path.  Each selected block
    /// is submitted as its own single-block request (a run of length 1), exactly
    /// as before this change; only the shared guard/continuation plumbing is
    /// reused.  No coalescing is applied here, so the fsync path's device
    /// request pattern is unchanged.
    async fn submit_selected_async(
        self: &Arc<Self>,
        bdev: Arc<dyn crate::devices::BlockDevice>,
        selected: &mut [Option<SelectedWriteback>; ASYNC_FLUSH_BATCH_MAX],
        selected_len: usize,
    ) -> DevResult<usize> {
        if selected_len == 0 {
            return Ok(0);
        }
        let mut runs = [(0usize, 0usize); ASYNC_FLUSH_BATCH_MAX];
        for index in 0..selected_len {
            runs[index] = (index, 1);
        }
        self.submit_runs_async(bdev, &mut selected[..], &runs[..selected_len])
            .await
    }

    /// Submit one batch of contiguous runs.  `runs` carries `(start, len)`
    /// windows into `selected`; each becomes exactly one device request whose
    /// DMA buffer is the ordered concatenation of its blocks' snapshots and
    /// whose base sector is the first block's sector.  A run of length 1 is a
    /// single-block request; a run of length N is one N-block request of at
    /// most `MAX_REQUEST_BYTES`.  Callers guarantee
    /// `runs.len() <= ASYNC_FLUSH_BATCH_MAX`, so the device's eight-entry
    /// request window is never exceeded.  Every entry named by `runs` is taken
    /// out of `selected`: it is either submitted or rolled back, never dropped
    /// while still marked `writing_back`.  Returns the total block count.
    async fn submit_runs_async(
        self: &Arc<Self>,
        bdev: Arc<dyn crate::devices::BlockDevice>,
        selected: &mut [Option<SelectedWriteback>],
        runs: &[(usize, usize)],
    ) -> DevResult<usize> {
        if runs.is_empty() {
            return Ok(0);
        }
        debug_assert!(runs.len() <= ASYNC_FLUSH_BATCH_MAX);
        let block_size = self.block_size;
        let run_cap = self.max_blocks_per_request();

        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackBatch);

        // Fixed-size batch state.  The previous implementation allocated a
        // `Vec` per run plus two ticket `Vec`s per run (~38 heap operations per
        // batch); everything here lives inline instead.
        let mut entries: [Option<RunTickets>; ASYNC_FLUSH_BATCH_MAX] =
            [None; ASYNC_FLUSH_BATCH_MAX];
        let mut writes: [Option<OwnedWriteFuture>; ASYNC_FLUSH_BATCH_MAX] =
            core::array::from_fn(|_| None);
        let mut submitted_blocks = 0usize;
        let mut slot = 0usize;

        for &(start, len) in runs {
            debug_assert!(len > 0 && len <= run_cap);
            let mut tickets = RunTickets {
                first_block: 0,
                len: 0,
                blocks: [BlockTicket::EMPTY; RUN_BLOCKS_CAP],
            };
            let mut buf: Vec<u8> = Vec::with_capacity(len.min(run_cap) * block_size);
            #[cfg(feature = "perfdiag")]
            let mut origin_class = 0u8;
            let mut stop_at = start + len;
            for index in start..start + len {
                let Some(sel) = selected[index].take() else {
                    stop_at = index;
                    break;
                };
                // [A2] The DMA buffer is a plain byte concatenation addressed by
                // the *first* block's sector.  A snapshot of the wrong length
                // would shift every following block by that difference and
                // write real data to foreign disk addresses.  Refuse in release
                // too: cut the run here and hand this block and its successors
                // back to a later batch instead of ever mis-addressing a write.
                debug_assert_eq!(sel.snapshot.len(), block_size);
                if sel.snapshot.len() != block_size || tickets.len == run_cap {
                    self.rollback_selection(sel);
                    stop_at = index + 1;
                    break;
                }
                if tickets.len == 0 {
                    tickets.first_block = sel.block;
                    #[cfg(feature = "perfdiag")]
                    {
                        origin_class = sel.origin_class;
                    }
                }
                debug_assert_eq!(
                    sel.block,
                    tickets.first_block.wrapping_add(tickets.len as u64)
                );
                buf.extend_from_slice(sel.snapshot.as_ref());
                tickets.blocks[tickets.len] = BlockTicket {
                    residency_id: sel.residency_id,
                    generation: sel.generation,
                };
                tickets.len += 1;
            }
            for index in stop_at..start + len {
                if let Some(sel) = selected[index].take() {
                    self.rollback_selection(sel);
                }
            }
            if tickets.len == 0 {
                continue;
            }
            // [A2] Deriving the per-request block count from the block size
            // keeps every run inside one physical request.  An oversized buffer
            // would be split by the driver into *serial* chunks while the first
            // poll below already published the whole run as submitted, which is
            // exactly the lost-update hazard the hardcoded 16 could create.
            debug_assert!(buf.len() <= MAX_REQUEST_BYTES);
            debug_assert_eq!(buf.len(), tickets.len * block_size);
            #[cfg(feature = "perfdiag")]
            {
                crate::diag::perf::inc_counter(crate::diag::perf::Counter::WbRunsFormed);
                crate::diag::perf::add_counter(
                    crate::diag::perf::Counter::WbBlocksSubmitted,
                    tickets.len,
                );
                crate::diag::perf::record_wb_run_len(tickets.len);
                crate::diag::perf::add(crate::diag::perf::Event::BcWritebackSelected, tickets.len);
            }
            submitted_blocks += tickets.len;
            entries[slot] = Some(tickets);
            // `RunTickets` is Copy, so the submitted-marker future gets its own
            // inline copy instead of the former cloned heap `Vec`.
            let submit_tickets = tickets;
            let data = buf.into_boxed_slice();
            let device = bdev.clone();
            let cache = self.clone();
            writes[slot] = Some(alloc::boxed::Box::pin(async move {
                let sectors_per_block = block_size / 512;
                let base = submit_tickets.first_block as usize * sectors_per_block;
                if !data.is_empty() && data.len() % 512 == 0 {
                    #[cfg(feature = "perfdiag")]
                    let mut io = device.write_block_owned_async_profile(base, data, origin_class);
                    #[cfg(not(feature = "perfdiag"))]
                    let mut io = device.write_block_owned_async(base, data);
                    let mut published = false;
                    core::future::poll_fn(|cx| {
                        let result = io.as_mut().poll(cx);
                        if !published {
                            for offset in 0..submit_tickets.len {
                                cache.mark_writeback_submitted(
                                    submit_tickets.first_block.wrapping_add(offset as u64),
                                    submit_tickets.blocks[offset].residency_id,
                                    submit_tickets.blocks[offset].generation,
                                );
                            }
                            published = true;
                        }
                        result
                    })
                    .await?;
                    return Ok(());
                }
                // Defensive fallback for a block-size/buffer combination that is
                // not 512-aligned.  Unreachable for the ext4 block sizes in use
                // (all multiples of 512); it still writes every sector of the
                // whole run rather than only the first block's worth.
                for sector in 0..(data.len() / 512) {
                    let start = sector * 512;
                    let end = start + 512;
                    device
                        .write_block_async(base + sector, &data[start..end])
                        .await?;
                }
                Ok(())
            }));
            slot += 1;
        }

        if slot == 0 {
            return Ok(0);
        }
        let guard = AsyncBatchGuard {
            cache: self.clone(),
            entries,
        };
        BatchContinuation::new(writes, guard).await?;

        Ok(submitted_blocks)
    }

    /// Give one claimed-but-unsubmitted generation back to the dirty set.  The
    /// same three-way identity check the completion path uses guarantees an
    /// intervening writer, completion or block reallocation is left untouched.
    fn rollback_selection(&self, sel: SelectedWriteback) {
        #[cfg(feature = "perfdiag")]
        {
            crate::diag::perf::inc_counter(crate::diag::perf::Counter::WbLeftover);
            crate::diag::perf::inc_counter(crate::diag::perf::Counter::WbRollbackLocks);
        }
        let mut shard = self.shards[sel.shard_index].lock();
        if let Some(entry) = shard.blocks.get_mut(&sel.block) {
            if entry.residency_id == sel.residency_id
                && entry.writing_back
                && entry.writeback_generation == sel.generation
            {
                entry.writing_back = false;
                entry.writeback_submitted = false;
                entry.writeback_generation = 0;
                entry.dirty = true;
            }
        }
    }

    fn mark_writeback_submitted(&self, block: u64, residency_id: u64, generation: u64) {
        let mut shard = self.shard_of(block).lock();
        if let Some(entry) = shard.blocks.get_mut(&block) {
            if entry.residency_id == residency_id
                && entry.writing_back
                && entry.writeback_generation == generation
            {
                entry.writeback_submitted = true;
            }
        }
    }

    #[inline]
    fn needs_background_above(&self, mark: usize) -> bool {
        self.shards.iter().any(|shard| {
            let shard = shard.lock();
            shard.blocks.len() > mark
                && shard
                    .blocks
                    .values()
                    .any(|entry| entry.dirty || entry.writing_back)
        })
    }

    /// Start a new writeback episode only after dirty state has crossed the
    /// soft cap.  Ordinary completion/quarantine doorbells are intentionally
    /// harmless while the cache is at or below this threshold.
    pub fn needs_background_start(&self) -> bool {
        self.needs_background_above(PER_SHARD_SOFT_CAP)
    }

    /// Once an episode is active, keep draining to the low-water mark to retain
    /// hysteresis and avoid repeatedly waking the flusher around the soft cap.
    pub fn needs_background_continue(&self) -> bool {
        self.needs_background_above(PER_SHARD_LOW_CAP)
    }

    pub fn has_dirty_or_writeback(&self) -> bool {
        self.shards.iter().any(|shard| {
            shard
                .lock()
                .blocks
                .values()
                .any(|entry| entry.dirty || entry.writing_back)
        })
    }

    // [2026-07-26 删除] recover_drained_writebacks_for_shutdown:唯一调用者是已删的关机全量落盘。

    // ===== 内部辅助 =====

    /// 裸读一个完整块到 Vec（cache miss / [4.3] journal 直读用，按 512 扇区正确寻址）
    pub fn direct_read(&self, bdev: &dyn crate::devices::BlockDevice, block_num: u64) -> Vec<u8> {
        let mut buf = vec![0u8; self.block_size];
        self.direct_read_into(bdev, block_num, &mut buf);
        buf
    }

    /// 裸读一个块到指定缓冲区。
    /// ★[读提速] 底层 `direct_read_block`→virtio `read_blocks(sector, buf)` 本就按 `buf.len()/512`
    ///   一次读多扇区;原实现却把整块拆成 8 次 512B 单扇区提交,在 QEMU-TCG 下每次提交=一次 MMIO trap+
    ///   完成轮询 → 8× trap 放大(iozone 冷读慢的一大来源)。out 为 512 整数倍(块读恒整块/整扇区)时,
    ///   改为【一次多扇区读】,trap 8→1。非 512 整数倍(理论不出现)保守逐扇区兜底。
    fn direct_read_into(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        out: &mut [u8],
    ) {
        // [5.3] IO 记账+限流已上移到异步 syscall 边界（单点，避免双计）。本处不再记账。
        let sectors_per_block = self.block_size / 512;
        let base = block_num as usize * sectors_per_block;
        if !out.is_empty() && out.len() % 512 == 0 {
            // 一次读满 out.len()/512 个扇区,起始扇区 base（= block_num*sectors_per_block）。
            bdev.direct_read_block(base, out);
            return;
        }
        for s in 0..sectors_per_block {
            let end = core::cmp::min((s + 1) * 512, out.len());
            let start = s * 512;
            if start >= out.len() {
                break;
            }
            bdev.direct_read_block(base + s, &mut out[start..end]);
        }
    }

    /// 裸读的异步对称实现。整块读仍只提交一个多扇区请求；
    /// 非 512B 整数倍只作保守兼容，正常 ext4 路径不会进入。
    async fn direct_read_into_async(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        out: &mut [u8],
    ) {
        let sectors_per_block = self.block_size / 512;
        let base = block_num as usize * sectors_per_block;
        if !out.is_empty() && out.len() % 512 == 0 {
            bdev.read_block_async(base, out).await;
            return;
        }
        for s in 0..sectors_per_block {
            let start = s * 512;
            if start >= out.len() {
                break;
            }
            let end = core::cmp::min(start + 512, out.len());
            bdev.read_block_async(base + s, &mut out[start..end]).await;
        }
    }

    /// 裸写一个块（绕过缓存，立即落盘）。[4.3] journal 直写/逐出写回用，保证正确块→扇区寻址。
    /// ★[写提速] 与 direct_read_into 对称:底层 direct_write_block→virtio write_blocks 本就按
    ///   buf.len()/512 一次写多扇区;原实现把整块拆 8 次 512B 单扇区提交,每次=一次 MMIO trap+完成
    ///   轮询 → 8× trap 放大(实测脏块逐出 2.1ms/块、lmdd 塌陷 91% 时间花在这)。data 为 512 整数倍
    ///   (块写恒整块)时改【一次多扇区写】,trap 8→1;非整数倍保守逐扇区兜底。
    pub fn direct_write(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        data: &[u8],
    ) {
        let sectors_per_block = self.block_size / 512;
        let base = block_num as usize * sectors_per_block;
        if !data.is_empty() && data.len() % 512 == 0 {
            bdev.direct_write_block(base, data);
            return;
        }
        for s in 0..sectors_per_block {
            let start = s * 512;
            if start >= data.len() {
                break;
            }
            let end = core::cmp::min(start + 512, data.len());
            bdev.direct_write_block(base + s, &data[start..end]);
        }
    }

    /// 把一个块插入缓存；若本分片超容量，先淘汰最久未用的（dirty 走驻留写回）。
    /// ★[丢失更新根治] 前因——旧实现两条竞态(LA×SMP=4 iozone -t8 崩溃根因,探针实锤 1400+ 次):
    ///   ① 逐出把脏 victim【先移出 map、放锁落盘】,写回窗口(LA 慢 IO ~百ms)内同块 miss 从盘直读
    ///     旧数据并以 clean 回填 → 脏更新永久蒸发(位图丢已置位→双重分配→覆写他人 extent 叶→panic);
    ///   ② 尾部 insert【无条件覆盖】已有条目,miss 回填的旧 clean 数据可直接冲掉缓存内脏条目。
    ///   后果——本重写:
    ///   ① 驻留写回:dirty victim 标 clean+writing_back【留在 map】,快照锁外落盘,完成后仅当
    ///     "未被再次弄脏"才移除。条目存在期间读恒命中缓存,窗口不复存在;IO 仍在锁外,命中路径零新增开销。
    ///   ② clean 插入(miss 回填)遇已有条目一律放弃——缓存内条目(无论脏净)必然不旧于盘上快照。
    ///   ③ 逐出与插入合并进同一临界区,消除两段锁之间的第三方插入窗口。
    fn insert(
        &self,
        bdev: &dyn crate::devices::BlockDevice,
        block_num: u64,
        data: Vec<u8>,
        dirty: bool,
    ) {
        let shard = self.shard_of(block_num);
        let (wb, wake_background): (Option<(u64, u64, Arc<Vec<u8>>, u64)>, bool) = {
            let mut sh = shard.lock();
            let mut wb = None;
            let mut wake_background = false;
            if sh.blocks.len() >= PER_SHARD_SOFT_CAP && !sh.blocks.contains_key(&block_num) {
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::inc(crate::diag::perf::Event::BcSoftPressure);
                // Clean victims remain cheap to evict at the soft target.  A
                // dirty victim is delegated to the concurrent flusher and may
                // temporarily grow the shard; only the hard ceiling makes this
                // foreground path perform synchronous device I/O.
                let exhaustive = sh.blocks.len() >= PER_SHARD_HARD_CAP;
                if let Some(victim) = sh.oldest_evictable(exhaustive) {
                    let victim_dirty = sh.blocks.get(&victim).map(|cb| cb.dirty);
                    match victim_dirty {
                        Some(true) if sh.blocks.len() >= PER_SHARD_HARD_CAP => {
                            #[cfg(feature = "perfdiag")]
                            crate::diag::perf::inc(crate::diag::perf::Event::BcHardWriteback);
                            // [perfdiag] 块缓存撞到**硬上限**(本分片 2048 条 ⇒ 全局 16×2048
                            // ×4KiB = 128MiB):前台写者被迫同步把脏块写回设备。这是块缓存侧
                            // 唯一的"内存压力"红线,故只在这里记 BlockCacheEvict——soft-cap 的
                            // 干净逐出每秒可达数千次,绝不在那条热路上加全局原子(见 BcCleanEvict,
                            // 它走的是每核独占缓存行的 Event 计数器)。
                            // freed 记 0:驻留写回只把块**转干净**、条目仍留在 map,并没有腾出内存;
                            // scanned 记本分片当前条目数,便于看是哪一档水位在顶。
                            // ticks 记 0:真正的设备 I/O 发生在锁外,其耗时由块层探针单独计量。
                            #[cfg(feature = "perfdiag")]
                            crate::diag::perf::record_reclaim(
                                crate::diag::perf::ReclaimKind::BlockCacheEvict,
                                sh.blocks.len(),
                                0,
                                0,
                            );
                            // dirty victim:驻留写回——先标 clean(写回期间再弄脏会重新置位,
                            // 完成检查即可辨别),条目留在 map,数据快照锁外落盘。
                            let cb = sh.blocks.get_mut(&victim).unwrap();
                            let generation = cb.generation;
                            cb.dirty = false;
                            cb.writing_back = true;
                            cb.writeback_submitted = true;
                            cb.writeback_generation = generation;
                            wb = Some((victim, cb.residency_id, cb.data.clone(), generation));
                            // The shard remains over soft with an in-flight
                            // generation while this foreground fallback runs.
                            wake_background = true;
                        }
                        Some(true) => {
                            #[cfg(feature = "perfdiag")]
                            crate::diag::perf::inc(crate::diag::perf::Event::BcDirtyDelegated);
                            // Do not rely on hitting the exact soft edge: an
                            // idle flusher may observe any over-soft insertion.
                            wake_background = true;
                        }
                        Some(false) => {
                            #[cfg(feature = "perfdiag")]
                            crate::diag::perf::inc(crate::diag::perf::Event::BcCleanEvict);
                            sh.blocks.remove(&victim);
                        }
                        None => wake_background = true,
                    }
                } else {
                    #[cfg(feature = "perfdiag")]
                    crate::diag::perf::inc(crate::diag::perf::Event::BcNoEvictable);
                    wake_background = true;
                }
            }
            // 本块插入/更新(与逐出同临界区)
            let stamp = sh.next_stamp();
            let new_residency_id = if sh.blocks.contains_key(&block_num) {
                None
            } else {
                Some(sh.next_residency_id())
            };
            let over_soft = sh.blocks.len() > PER_SHARD_SOFT_CAP;
            // Vacant insertion grows the shard by one.  A dirty insertion at
            // len >= soft therefore publishes dirty state strictly above the
            // start threshold and must ring the doorbell even if no pressure
            // victim was dirty.
            let vacant_dirty_over_soft = dirty && sh.blocks.len() >= PER_SHARD_SOFT_CAP;
            match sh.blocks.entry(block_num) {
                alloc::collections::btree_map::Entry::Occupied(mut e) => {
                    #[cfg(feature = "perfdiag")]
                    if !dirty {
                        crate::diag::perf::inc(crate::diag::perf::Event::BcFillRace);
                    }
                    e.get_mut().last_used = stamp;
                    if dirty {
                        let cb = e.get_mut();
                        let became_dirty = !cb.dirty && !cb.writing_back;
                        cb.data = Arc::new(data);
                        cb.generation = cb
                            .generation
                            .checked_add(1)
                            .expect("block content generation wrapped");
                        #[cfg(feature = "perfdiag")]
                        {
                            cb.perf_origin_class = current_exec_class();
                        }
                        cb.dirty = true;
                        // A shard may have grown above the soft target while
                        // its entries were clean.  Its first clean->dirty
                        // transition must ring the doorbell.  The low mark is
                        // only the stop point for an already-active pressure
                        // episode; using it as a start threshold caused every
                        // ordinary metadata update in (low, soft] to launch a
                        // full writeback drain on slow LA PCI.
                        wake_background |= became_dirty && over_soft;
                    }
                    // clean(miss 回填)遇已有条目:放弃回填,只 touch——见顶注②。
                }
                alloc::collections::btree_map::Entry::Vacant(v) => {
                    #[cfg(feature = "perfdiag")]
                    crate::diag::perf::inc(crate::diag::perf::Event::BcInsert);
                    v.insert(CachedBlock {
                        residency_id: new_residency_id
                            .expect("vacant cache entry lost residency id"),
                        data: Arc::new(data),
                        dirty,
                        #[cfg(feature = "perfdiag")]
                        perf_origin_class: current_exec_class(),
                        generation: dirty as u64,
                        persisted_generation: 0,
                        writing_back: false,
                        writeback_submitted: false,
                        writeback_generation: 0,
                        sync_reservations: 0,
                        last_used: stamp,
                    });
                    wake_background |= vacant_dirty_over_soft;
                }
            }
            (wb, wake_background)
        };
        if wake_background {
            request_writeback();
        }
        if let Some((victim, residency_id, vdata, generation)) = wb {
            self.direct_write(bdev, victim, &vdata); // 锁外落盘(在途标记保护同块互斥)
            {
                let mut sh = shard.lock();
                let mut drop_it = false;
                if let Some(cb) = sh.blocks.get_mut(&victim) {
                    if cb.residency_id != residency_id
                        || !cb.writing_back
                        || cb.writeback_generation != generation
                    {
                        return;
                    }
                    cb.writing_back = false;
                    cb.writeback_submitted = false;
                    cb.writeback_generation = 0;
                    cb.persisted_generation = cb.persisted_generation.max(generation);
                    if cb.generation != generation {
                        #[cfg(feature = "perfdiag")]
                        crate::diag::perf::inc(crate::diag::perf::Event::BcWritebackRedirty);
                        cb.dirty = true;
                    }
                    // 写回期间未被再次弄脏:盘上已是最新,条目可安全移除;
                    // 若已再脏:保留在 map,等下轮逐出再写(更新不丢)。
                    drop_it = !cb.dirty;
                }
                if drop_it {
                    sh.blocks.remove(&victim);
                }
            }
            request_background_writeback();
        }
    }

    /// 缓存条目总数（所有分片之和）。
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.lock().blocks.len()).sum()
    }
}
