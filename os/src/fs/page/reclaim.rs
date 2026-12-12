//! ★ 重构 R6: 全局 FilePageCache 回收管理器
//!
//! 不可替代性:
//!   原实现中 FilePageCache::evict_pages / flush_and_evict 已实现但从未被调用。
//!   每个 inode 的 FilePageCache 无限增长。高并发下（128 进程读写大量文件），
//!   FilePageCache 会耗尽物理内存 → OOM。
//!
//! 设计:
//!   全局 PageReclaim 跟踪所有活跃 FilePageCache 的弱引用。add_page 超 high 水位时:
//!   ① 置 kswapd_wake(后台 kswapd 协程据此"预刷脏页→shrink 干净页",见 page/mod.rs::writeback_loop)；
//!   ② 同步做一次【CAS 守卫式 shrink】(只逐干净页,自服务,保证分配核能就地腾帧、不依赖 kswapd 抢核)。
//!   shrink 遍历各 cache 调 evict_pages 逐【干净且未被任何页表借出的】页。
//!
//! ★ 死锁根治(reclaim.rs:71/88)双保险:
//!   ① CAS 单收缩者守卫——多核同时撞水位/direct-reclaim 时只让一个核真进 shrink,其余立即返回;
//!   ② caches 锁(L1)只在【短临界区】持有:shrink 先快照各 cache 强引用就释放锁,慢的逐出在锁外做。
//!   二者合力:既不让多核抢 shrink,也不让长逐出饿死 register()(lat_fs 疯狂建文件时的新 inode 注册)。

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
#[cfg(feature = "smp")]
use core::sync::atomic::AtomicIsize;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::fs::page::cache::FilePageCache;
use crate::mm::allocator::FrameAllocator;
use crate::sync::mutex::SpinSmpLock;
#[cfg(feature = "smp")]
use crate::sync::CacheAligned;
use hal::allocator::FrameAllocatorHal;
#[cfg(feature = "smp")]
use hal::{
    board::MAX_PROCESSORS,
    instruction::{Instruction, InstructionHal},
};

// ★[单核回收参数] 单核不用 total_pages 幽灵页数水位(全量累积会永久顶穿→热路径 O(N) shrink 风暴),
//   改用【真实剩余帧压力】节流触发。竞赛小负载下剩余帧远高于 floor → 永不触发、iozone 零回收税;
//   持续大 I/O 逼近 OOM 时才逐干净页兜底。仅单核编译,多核走原页数水位路径、逐字不变。
/// 每 SC_CHECK_STRIDE 次插页才查一次真实剩余帧(节流,须为 2 的幂,用位与判周期)。
#[cfg(not(feature = "smp"))]
const SC_CHECK_STRIDE: usize = 512;
// ★[buildstorm 帧耗尽] SC_FRAME_* / SC_EVICT_BATCH / shrink_to_recover 解除单核门控:
//   SMP 构建原本只有【页数水位】驱动的 shrink(),水位没越线时匿名页+缓存合流吃到
//   frames_free=0(218/237 链接峰值实测),分配层无路可退 → DMA unwrap 整机 panic。
//   现 frames_alloc 失败时以 shrink_to_recover 做【直接回收】(Linux direct-reclaim 语义),
//   其 CAS 单收缩者+短临界区设计本就多核安全。
/// 剩余帧 < 此值(8192 页 = 32 MiB)才触发回收——即物理帧真紧张、逼近 OOM。
#[allow(dead_code)]
const SC_FRAME_FLOOR: usize = 8192;
/// 回收目标:逐到剩余帧 ≥ 此值即止,恢复安全水头。
/// ★[fix15] 64MB→256MB:8 核链接风暴每秒吃数百 MB,64MB 水头撑不过 1 秒;
///   256MB 才够峰值一个喘息周期(仅真吃紧时才逐,自门控不误伤热缓存)。
const SC_FRAME_TARGET: usize = 98304; // ★[fix18] 256→384MB:峰值一次回收留足两个喘息周期
/// 单次压力事件最多逐 4096 页(16 MiB):防一次逐太多误伤热缓存,分多次渐进回收。
pub const SC_EVICT_BATCH: usize = 4096;

/// 全局 FilePageCache 回收管理器
pub struct PageReclaim {
    /// 所有活跃 FilePageCache 的弱引用列表
    caches: SpinSmpLock<Vec<Weak<FilePageCache>>>,
    /// Bounded registration-time weak cleanup cursor.  It is only consumed
    /// while `caches` is locked; atomic storage merely keeps `new()` const and
    /// tolerates shrink's take/append rebuilding the vector between calls.
    registration_sweep: AtomicUsize,
    /// Per-CPU signed page deltas.  Adds and removals may happen on different
    /// CPUs, so a shard is intentionally signed; summing all shards remains
    /// the exact global count without bouncing one cacheline on every file
    /// fault.  Cache-line alignment prevents false sharing between CPUs.
    #[cfg(feature = "smp")]
    total_pages: [CacheAligned<AtomicIsize>; MAX_PROCESSORS],
    /// UP keeps the compact scalar representation.
    #[cfg(not(feature = "smp"))]
    total_pages: AtomicUsize,
    /// 高水位（触发回收）。默认设为系统物理页总数的 75%。
    high_watermark: AtomicUsize,
    /// 低水位（回收目标）。默认设为系统物理页总数的 50%。
    low_watermark: AtomicUsize,
    /// ★ 单一收缩者令牌：保证任一时刻最多一个核在 shrink → caches 锁永不被多核争抢。
    shrinking: AtomicBool,
    /// ★ kswapd 唤醒标志：add_page 超水位只【置标志】,真正的"刷脏页+回收"由后台 kswapd 协程做。
    kswapd_wake: AtomicBool,
}

impl PageReclaim {
    pub const fn new() -> Self {
        Self {
            caches: SpinSmpLock::new(Vec::new()),
            registration_sweep: AtomicUsize::new(0),
            #[cfg(feature = "smp")]
            total_pages: [const { CacheAligned::new(AtomicIsize::new(0)) }; MAX_PROCESSORS],
            #[cfg(not(feature = "smp"))]
            total_pages: AtomicUsize::new(0),
            high_watermark: AtomicUsize::new(0),
            low_watermark: AtomicUsize::new(0),
            shrinking: AtomicBool::new(false),
            kswapd_wake: AtomicBool::new(false),
        }
    }

    /// 初始化水位线（需要在帧分配器初始化后调用）。仅 SMP 调用（单核不设页数水位，见 add_page）。
    #[cfg_attr(not(feature = "smp"), allow(dead_code))]
    pub fn init_watermarks(&self) {
        // ★ 重构 R6: 通过 remaining_frames() 获取剩余帧数
        let total_frames = crate::mm::allocator::remaining_frames();
        // ★[堆-帧失配封顶] 水位原本是【纯比例】(75%/50%),但页缓存有两部分住在不同地方:
        //   * 数据(4KiB 页内容)—— 从帧分配器来,跟着物理内存涨,充裕;
        //   * 元数据(Arc<Page> 96B→128B class + BTreeMap 项 ~25-40B + StrongArc<FrameTracker> ~32B
        //     ≈ 190-220 B/页)—— 住在【编译期定长 704MB 的内核堆】里,不随内存涨。
        //   于是内存越大,比例水位要求的元数据越多,而堆纹丝不动:
        //     8G→1.5M 页≈300MB(旧,安全)  16G→3.1M 页≈620MB  36G→6.8M 页≈1.3-1.5GB。
        //   更要命的是失配方向:回收的触发判据是【缓存页数 vs 帧水位】,而先耗尽的是【堆】——
        //   水位永远轮不到触发,堆先爆;且帧耗尽有 shrink_to_recover + OOM killer 兜底,
        //   **堆耗尽走 #[alloc_error_handler] 直接 panic,一条回退路径都没有**。
        //   故给页数加绝对上限:1.5M 页 ≈ 6GB 缓存、元数据 285-330MB,与 8G 时代实测安全的量级一致。
        //   对 8G 及以下完全无行为改变(比例值本就小于该上限)。
        const PAGECACHE_PAGE_BUDGET: usize = 1_500_000;
        let high = (total_frames * 3 / 4).min(PAGECACHE_PAGE_BUDGET);
        self.high_watermark.store(high, Ordering::Release);
        // 低水位保持"高水位的 2/3",与原先的 75%:50% 同比例,避免封顶后 low 反而高于 high。
        self.low_watermark.store(high * 2 / 3, Ordering::Release);
        log::info!(
            "[PageReclaim] watermarks initialized: high={} low={} total_frames={}",
            high,
            high * 2 / 3,
            total_frames
        );
    }

    /// 注册一个 FilePageCache（inode 创建时调用）。
    /// ★[Weak滞留泄漏根治] 前因——本表 append-only,唯 shrink(只在【帧压力】下触发)清理:
    ///   无帧压力的 create/unlink 风暴(lmbench lat_fs 校准可达 40 万文件)里,每个死 cache 的
    ///   Weak 连同其钉住的 ArcInner(strong=0 后字段已析构,但 ArcInner 本体待 weak=0 才释放,
    ///   ~96B/个)永久滞留 → 堆先于帧枯竭(LA 单核 HP lat_fs OOM 的 c7 大头)。
    ///   后果——注册时每次只轮询 4 个 Weak,死项用 swap_remove 回收。无幂次阈值的
    ///   锁内 O(N) retain 停顿；每次创建成本有界，又能在稳定创建流量中逐步清空死弱引用。
    pub fn register(&self, cache: Weak<FilePageCache>) {
        let mut caches = self.caches.lock();
        let mut cursor = self.registration_sweep.load(Ordering::Relaxed);
        for _ in 0..4 {
            if caches.is_empty() {
                cursor = 0;
                break;
            }
            if cursor >= caches.len() {
                cursor = 0;
            }
            if caches[cursor].strong_count() == 0 {
                caches.swap_remove(cursor);
            } else {
                cursor += 1;
            }
        }
        caches.push(cache);
        self.registration_sweep.store(
            if cursor < caches.len() { cursor } else { 0 },
            Ordering::Relaxed,
        );
    }

    /// 在持有单个 FilePageCache 的 pages 锁时登记一张新页。
    ///
    /// 此函数只能做纯原子记账，绝不能触发 reclaim：reclaim 会遍历 cache 并再次获取 pages 锁，
    /// 若从插页临界区直接进入就会形成同 hart 递归锁。调用方应在释放 pages 锁后调用
    /// [`Self::reclaim_if_needed`]。
    pub fn account_page_added(&self) {
        #[cfg(feature = "smp")]
        self.local_page_delta().fetch_add(1, Ordering::Relaxed);
        #[cfg(not(feature = "smp"))]
        self.total_pages.fetch_add(1, Ordering::AcqRel);
    }

    /// 根据当前水位触发后台/同步回收。调用时不得持有任何 FilePageCache::pages 锁。
    pub fn reclaim_if_needed(&self) {
        // 多核:沿用 boot 定死的页数水位(init_watermarks 仅 SMP 调用)。此分支与原实现【逐字一致】。
        #[cfg(feature = "smp")]
        {
            // Aggregate only once per 64 net local additions.  This bounds
            // watermark delay to at most 63 pages per CPU (~2 MiB at 8 CPUs)
            // while the per-page hot path touches only its own cacheline.
            let local = self.local_page_delta().load(Ordering::Relaxed);
            if local & 63 != 0 {
                return;
            }
            let total = self.total_pages();
            let high = self.high_watermark.load(Ordering::Acquire);
            if high > 0 && total >= high {
                self.kswapd_wake.store(true, Ordering::Release);
                // [perfdiag] 页数高水位驱动的【同步】逐出：它发生在文件缺页/插页路径上，
                // 出现即说明页缓存已顶到 75% 水位。探针只在真正越线的冷分支里落，
                // 插页热路径(local & 63 != 0 早退)一个原子都不多写。
                #[cfg(feature = "perfdiag")]
                let t0 = crate::diag::perf::ticks();
                let _stat = self.shrink();
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::record_reclaim(
                    crate::diag::perf::ReclaimKind::PageCacheEvict,
                    _stat.0,
                    _stat.1,
                    crate::diag::perf::ticks().wrapping_sub(t0) as u64,
                );
            }
        }
        // 单核:high 恒为 0(init_watermarks 不调),故不走页数水位;改【真实剩余帧压力】节流触发。
        //   每 SC_CHECK_STRIDE 次插页查一次真实剩余帧;仅当帧真紧张(< SC_FRAME_FLOOR)才逐干净页。
        //   → 竞赛小负载 remaining_frames 远高于 floor、永不触发 → iozone 缺页热路径零回收开销;
        //   持续大 I/O 逼近 OOM 时才逐,保留兜底。彻底避开"幽灵计数永久顶穿水位致每次缺页 O(N) shrink"。
        #[cfg(not(feature = "smp"))]
        {
            let total = self.total_pages.load(Ordering::Acquire);
            if total & (SC_CHECK_STRIDE - 1) == 0
                && crate::mm::allocator::remaining_frames() < SC_FRAME_FLOOR
            {
                self.shrink_to_recover();
            }
        }
    }

    /// FilePageCache 在无外层 pages 锁的普通路径增加一页时调用。
    pub fn add_page(&self) {
        self.account_page_added();
        self.reclaim_if_needed();
    }

    /// FilePageCache 减少一页时调用
    pub fn remove_page(&self) {
        self.remove_pages(1);
    }

    /// FilePageCache 批量减少页面时调用（截断或整个 cache 析构）。
    pub fn remove_pages(&self, count: usize) {
        if count != 0 {
            #[cfg(feature = "smp")]
            self.local_page_delta()
                .fetch_sub(count as isize, Ordering::Relaxed);
            #[cfg(not(feature = "smp"))]
            self.total_pages.fetch_sub(count, Ordering::AcqRel);
        }
    }

    /// 触发全局回收（逐干净页），把总页数降到 low_watermark 以下。
    /// ★ CAS 单收缩者：并发调用只一个核真执行，其余立即返回 → 杜绝多核抢 caches 锁 stall。
    /// ★ 死锁根治(reclaim.rs:71/88):caches 锁(L1)只在【短临界区】持有——快照各 cache 强引用即释放,
    ///   真正的逐出(evict_pages:扫页+丢页+释放帧,慢)在【锁外】对快照逐个做。绝不持 caches 锁跨整个
    ///   逐出循环;否则 lat_fs 疯狂建文件时,每个新 inode 的 register() 都来抢同一把 caches 锁,会被
    ///   长时间逐出饿死(stall 10万次→SpinSmpLock 死锁判定 panic)。快照期间 Arc 临时强引各 cache,
    ///   逐出后自然 drop,不延长寿命。
    ///
    /// 返回 `(scanned, freed)`：`scanned` = 本轮走访过的活 FilePageCache 个数
    /// （不是扫过的页数——evict_pages 内部按 BTreeMap 迭代器过滤，页级扫描数拿不到），
    /// `freed` = 实际逐出的干净页数。抢不到收缩令牌时返回 `(0, 0)`。
    /// 调用方据此决定把这次回收记成 Kswapd / PageCacheEvict / DirectAlloc。
    pub fn shrink(&self) -> (usize, usize) {
        // 抢"收缩中"令牌；抢不到说明已有核在收缩,本核无需重复(它会把水位降下来)。
        if self
            .shrinking
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return (0, 0);
        }
        let low = self.low_watermark.load(Ordering::Acquire);
        let current = self.total_pages();
        let mut scanned = 0usize;
        let mut freed = 0usize;
        if current > low {
            // ★[16G 地雷拆除] 水位是【比例】(high=75%/low=50% 见 init_watermarks),内存越大缺口越大:
            //   16G 下 high≈12.6GiB、low≈8.4GiB ⇒ `current - low` 最大可达【105 万页】。该值会一路
            //   传进 FilePageCache::evict_pages 作 `Vec::with_capacity(target)`(而且是两个),
            //   即【每访问一个 inode 就分配两块 8.4MB】,一次触发就是数秒单核停顿 + 数万次大块分配。
            //   这里按批封顶,与同文件已有的 `shrink_to_recover`(:285 起,本就是渐进形状)口径一致:
            //   一轮最多逐 SC_EVICT_BATCH*16 页(≈256MB),不够就下一轮再来,水位判定逻辑完全不变。
            let target_evict = (current - low).min(SC_EVICT_BATCH * 16);
            // ① O(1) 临界区:用 mem::take 把整张 cache 列表【整体搬出】锁就释放——绝不在锁内做
            //    O(n) 的 retain/upgrade。caches 列表是 append-only(只在此清理),整轮测试会累积
            //    数万个 inode 的 weak;若在锁内逐个 upgrade(每个一次原子 RMW),lat_fs 疯狂建文件时
            //    register() 抢同一把锁会被这 O(n) 原子串饿死(stall 10万→死锁判定)。take 后列表为空,
            //    register() 往空 Vec push 新 inode、互不阻塞。
            let taken: Vec<Weak<FilePageCache>> = core::mem::take(&mut *self.caches.lock());
            // ② 锁外:逐个 upgrade+逐出;存活者收进 survivors,失效 weak 自然丢弃(顺带清理列表)。
            let mut survivors: Vec<Weak<FilePageCache>> = Vec::with_capacity(taken.len());
            let mut evicted_total = 0usize;
            for w in taken {
                if let Some(cache) = w.upgrade() {
                    scanned += 1;
                    if evicted_total < target_evict {
                        let need = target_evict - evicted_total;
                        let evicted = cache.evict_pages(need);
                        evicted_total += evicted;
                        self.remove_pages(evicted);
                    }
                    survivors.push(w); // 仍活着 → 放回(达标后也保留,只是不再逐)
                }
                // upgrade 失败 = inode 已亡 → 丢弃该 weak(自清理,列表不无限膨胀)
            }
            // ③ O(survivors) 临界区:把存活者 append 回(纯指针 memcpy,微秒级);
            //    take→append 之间 register() push 的新项在前,survivors 接其后,无丢失。
            self.caches.lock().append(&mut survivors);
            if evicted_total > 0 {
                log::debug!(
                    "[PageReclaim] shrunk {} pages (target {})",
                    evicted_total,
                    target_evict
                );
            }
            freed = evicted_total;
        }
        self.shrinking.store(false, Ordering::Release);
        (scanned, freed)
    }

    /// ★[单核] 真实帧压力下逐干净页,恢复到 SC_FRAME_TARGET(或本轮逐满 SC_EVICT_BATCH)即止。
    /// 与 shrink() 同构(CAS 单收缩者 + mem::take 短临界区搬表 + 锁外逐出,遵守 L1>L2>L3 锁序、
    /// 绝不持 caches 锁跨逐出),差别仅在【目标由真实剩余帧而非页数水位驱动】:仅真紧张时逐、逐够即止,
    /// 不做全量空转扫描。★[buildstorm 帧耗尽] 已解除单核门控,SMP 下作 frames_alloc 的直接回收后备。
    ///
    /// 返回 `(scanned, freed)`,语义同 [`Self::shrink`]。**这是唯一的直接回收(direct reclaim)
    /// 实现**:`frames_alloc` / `alloc_with_align` 帧分配失败时同步调它。调用方在 perfdiag 下
    /// 以 `ReclaimKind::DirectAlloc` 记账——该事件出现即"内存已吃紧到要在分配路径上同步回收"。
    pub fn shrink_to_recover(&self) -> (usize, usize) {
        // 抢"收缩中"令牌:同一时刻仅一个执行流真进回收(与 add_page 的重入互斥,避免嵌套 evict 死锁)。
        if self
            .shrinking
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return (0, 0);
        }
        // O(1) 临界区:整表搬出即释放 caches 锁,逐出在锁外做(与 shrink 一致,防 register 被长逐出饿死)。
        let taken: Vec<Weak<FilePageCache>> = core::mem::take(&mut *self.caches.lock());
        let mut survivors: Vec<Weak<FilePageCache>> = Vec::with_capacity(taken.len());
        let mut evicted_total = 0usize;
        let mut scanned = 0usize;
        for w in taken {
            if let Some(cache) = w.upgrade() {
                scanned += 1;
                // 逐够 batch 或剩余帧已回到安全水头则停逐(但仍需把剩余存活项收回 survivors,不丢登记)。
                if evicted_total < SC_EVICT_BATCH
                    && crate::mm::allocator::remaining_frames() < SC_FRAME_TARGET
                {
                    let evicted = cache.evict_pages(SC_EVICT_BATCH - evicted_total);
                    evicted_total += evicted;
                    self.remove_pages(evicted);
                }
                survivors.push(w); // 存活 inode 放回(达标后也保留,只是不再逐)
            }
            // upgrade 失败 = inode 已亡 → 丢弃该 Weak(顺带清理列表,防无限膨胀)
        }
        self.caches.lock().append(&mut survivors);
        self.shrinking.store(false, Ordering::Release);
        (scanned, evicted_total)
    }

    /// 获取当前 FilePageCache 总页数
    pub fn total_pages(&self) -> usize {
        #[cfg(feature = "smp")]
        {
            return self
                .total_pages
                .iter()
                .map(|counter| counter.load(Ordering::Relaxed))
                .sum::<isize>()
                .max(0) as usize;
        }
        #[cfg(not(feature = "smp"))]
        self.total_pages.load(Ordering::Acquire)
    }

    /// ★ kswapd 用：是否到达低水位（值得主动刷脏+回收）。
    pub fn over_low(&self) -> bool {
        let low = self.low_watermark.load(Ordering::Acquire);
        low > 0 && self.total_pages() >= low
    }
    /// ★ kswapd 用：是否到达高水位（需立即回收）。
    pub fn over_high(&self) -> bool {
        let high = self.high_watermark.load(Ordering::Acquire);
        high > 0 && self.total_pages() >= high
    }
    /// ★ kswapd 用：取走并清除唤醒标志。
    pub fn take_wake(&self) -> bool {
        self.kswapd_wake.swap(false, Ordering::AcqRel)
    }

    #[cfg(feature = "smp")]
    #[inline(always)]
    fn local_page_delta(&self) -> &AtomicIsize {
        let cpu = Instruction::get_tp();
        // Early boot accounting normally runs on CPU0.  Fail closed to that
        // shard if a future platform exposes an uninitialized/out-of-range tp.
        &self.total_pages[if cpu < MAX_PROCESSORS { cpu } else { 0 }].0
    }
}

/// 全局实例
pub static PAGE_RECLAIM: PageReclaim = PageReclaim::new();
