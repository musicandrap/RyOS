//! 物理页帧分配子系统：[`FrameAllocator`] 统一掌管系统内所有可分配的物理帧。
use crate::sync::mutex::spin_mutex::SpinMutex;
use crate::sync::mutex::{Spin, SpinNoIrqLock, SpinSmpLock};
use crate::sync::UPSafeCell;
use alloc::alloc::Allocator;
use alloc::vec::Vec;
use bitmap_allocator::{BitAlloc, BitAlloc16M, BitAlloc4K};
use buddy_system_allocator::Heap;
use core::alloc::Layout;
use core::fmt::{self, Debug, Formatter};
use core::ops::Range;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use hal::addr::{PhysAddr, PhysAddrHal, PhysPageNum, PhysPageNumHal, RangePPNHal};
use hal::allocator::FrameAllocatorHal;
#[cfg(feature = "smp")]
use hal::board::MAX_PROCESSORS;
use hal::constant::{Constant, ConstantsHal};
#[cfg(feature = "smp")]
use hal::instruction::{Instruction, InstructionHal};
use hal::println;
use lazy_static::*;
use log::info;

/// [perfdiag] 帧池枯竭自救环的 Drop 守卫：无论从环里 break 还是 `return None`
/// 早退，都会在离开自救区间时把整段忙等记进自旋普查 s10。
#[cfg(feature = "perfdiag")]
struct RescueSpinProbe(usize);

#[cfg(feature = "perfdiag")]
impl Drop for RescueSpinProbe {
    fn drop(&mut self) {
        crate::diag::perf::record_spin_site(
            super::probe::SPIN_FRAME_RESCUE,
            crate::diag::perf::ticks().wrapping_sub(self.0),
        );
    }
}

/// [perfdiag] 开始一次全局帧池锁等待计时；未被采样中则返回 `None`，
/// 此后 [`frame_pool_wait_end`] 什么都不做（连时钟都不读）。
#[cfg(feature = "perfdiag")]
#[inline(always)]
fn frame_pool_wait_begin() -> Option<usize> {
    super::probe::sample(super::probe::SITE_FRAME_POOL, super::probe::SAMPLE_MASK)
        .then(super::probe::ticks)
}

/// [perfdiag] 结束一次全局帧池锁等待计时，记入自旋普查 s12（次数 + 总 tick）。
/// 只覆盖**获取锁**的等待，不含锁内位图操作，故它就是纯争用代价。
#[cfg(feature = "perfdiag")]
#[inline(always)]
fn frame_pool_wait_end(start: Option<usize>) {
    if let Some(start) = start {
        crate::diag::perf::record_spin_site(
            super::probe::SPIN_FRAME_POOL_LOCK,
            super::probe::ticks().wrapping_sub(start),
        );
    }
}

trait ContiguousFrameProvider {
    const DEFAULT: Self;
    fn init(&mut self, range_pa: Range<PhysAddr>);
    fn alloc_contiguous(&mut self, size: usize, align_log2: usize) -> Option<Range<PhysPageNum>>;
    fn dealloc_contiguous(&mut self, range_ppn: Range<PhysPageNum>);
}

/// 位图池基址对齐(log2，单位=帧)：2^8 帧 = 1 MiB。
const POOL_ALIGN_LOG2: usize = 8;

/// 基于位图的页帧分配器，可寻址的物理内存上限为 64GiB。
struct BitmapFramePool {
    range: Range<PhysPageNum>,
    align_log2: usize,
    inner: bitmap_allocator::BitAlloc16M,
    last: usize,
    /// ★[sysinfo/meminfo] 可分配帧总数,init 时按 FDT 实测内存定格,此后只读。
    total: usize,
}

impl ContiguousFrameProvider for BitmapFramePool {
    const DEFAULT: Self = BitmapFramePool {
        range: PhysPageNum(0)..PhysPageNum(0),
        align_log2: POOL_ALIGN_LOG2,
        inner: bitmap_allocator::BitAlloc16M::DEFAULT,
        last: 0,
        total: 0,
    };

    fn init(&mut self, range_pa: Range<PhysAddr>) {
        // ★[防下溢崩机] 反向/空区间守卫。区间上界来自 `mem_end_pa()`,而它在 FDT 探测失败时会退回
        //   `MEM_END_FALLBACK_PA`;若内核 .bss 增大到 ekernel 越过该回退线,这里就会拿到 end<start,
        //   下面的 `end - start` 在 usize 下【下溢成天文数字】,直接撞位图容量 assert → boot panic。
        //   与其崩,不如把帧池置空并大声报错:后续第一次分配失败会走 OOM 路径,至少能打出可诊断的日志。
        if range_pa.end.0 <= range_pa.start.0 {
            log::error!(
                "[FrameAllocator] 非法区间 [{:#x}, {:#x}) —— 内核镜像已越过内存上界(多半是 .bss 增大\
                 后越过 MEM_END_FALLBACK_PA,或 FDT 探测失败)。帧池置空。",
                range_pa.start.0, range_pa.end.0
            );
            return;
        }
        // 内存布局为：对齐起点 --- 真实起点 --- 真实终点；
        // 其中 [对齐起点, 真实起点) 这一段不参与分配。
        let real_floor = range_pa.start.floor();
        let aligned_base = real_floor.0 & !((1 << self.align_log2) - 1);
        let span_ppn = PhysPageNum::from(aligned_base)..range_pa.end.floor();
        self.range = span_ppn.clone();
        let lo = real_floor.0 - span_ppn.start.0;
        // ★[防越容崩机] 位图是 `BitAlloc16M`,编译期固定 CAP = 16,777,216 帧 = 64GiB。从人手写的
        //   `MEMORY_END` 常量 → `probe_boot_fdt` 的 clamp 上界 → 这里的 `insert(lo..hi)`,
        //   全链原本没有任何一处对"不得超过位图容量"做钳制,一旦有人再抬一档 MEMORY_END 或官方给到
        //   64G+,就会撞 vendor 里一句没有上下文的 assert。这里钳住并告警:超出部分只是不被使用
        //   (少用一点内存),而不是整机起不来。
        let cap = <BitAlloc16M as BitAlloc>::CAP;
        let hi_raw = span_ppn.end.0 - span_ppn.start.0;
        let hi = hi_raw.min(cap);
        if hi_raw > cap {
            log::error!(
                "[FrameAllocator] 物理内存 {} 帧超出位图容量 {} 帧(64GiB),超出部分不予使用。\
                 若要支持更大内存,需把 BitAlloc16M 换成更大的位图类型。",
                hi_raw,
                cap
            );
        }
        self.last = hi - lo;
        self.total = hi - lo;
        info!("[FrameAllocator] pages: {}", self.last);
        self.inner.insert(lo..hi);
    }

    fn alloc_contiguous(&mut self, size: usize, align_log2: usize) -> Option<Range<PhysPageNum>> {
        if align_log2 > self.align_log2 {
            log::warn!(
                "BitMapFrameAllocator cannot support align to {:#x}",
                1 << align_log2
            );
        }
        // 单页无对齐请求是缺页、页表中间层和页缓存的绝对热路。
        // `alloc_contiguous(None, 1, 0)` 虽然语义正确，但 bitmap-allocator
        // 会走通用 find_contiguous -> next 搜索；SMP 每次 per-CPU 回填还会
        // 在全局锁内重复 64 次。BitAlloc::alloc 直接沿级联位图的
        // trailing_zeros 路径取一位，与 size=1/align=1 完全等价，
        // 却避免通用连续区间搜索，显著缩短全局锁临界区。
        let allocated = if size == 1 && align_log2 == 0 {
            self.inner.alloc()
        } else {
            self.inner.alloc_contiguous(None, size, align_log2)
        };
        let mut base = match allocated {
            Some(idx) => idx,
            None => {
                log::warn!(
                    "cannot alloc size: {size}, align_log2: {align_log2}, last: {}",
                    self.last
                );
                return None;
            }
        };
        self.last -= size;
        base += self.range.start.0;
        let result = PhysPageNum(base)..PhysPageNum(base + size);
        Some(result)
    }

    fn dealloc_contiguous(&mut self, range_ppn: Range<PhysPageNum>) {
        let count = range_ppn.clone().count();
        if count == 0 {
            return;
        }
        let offset = range_ppn.start.0 - self.range.start.0;
        // 与分配快路对称：单页释放只更新一条级联位图路径，
        // 无需经过通用区间分解。返回 false 仍代表双重释放。
        let released = if count == 1 {
            self.inner.dealloc(offset)
        } else {
            self.inner.dealloc_contiguous(offset, count)
        };
        assert!(released);
        self.last += count;
    }
}

/// 系统级页帧分配器实例。
/// ★ 多核优化：这把锁从 SpinNoIrqLock 换成了 SpinSmpLock。所有核的缺页处理、帧的申请
///   与归还，最终都会汇聚到这把全局锁，构成多核场景下争用最剧烈的串行瓶颈。SpinSmp
///   在持锁期间依旧关闭中断（行为语义不变），区别只在于：处于"自旋等锁"窗口的核能够
///   继续响应 timer 与 IPI，从而在高争用时不会触发活锁检测导致的饥饿。借助 spin_yield
///   里 was_enabled 这道闸门，该替换在中断上下文及嵌套加锁的情形下都是严格安全的。
static GLOBAL_FRAME_POOL: SpinSmpLock<BitmapFramePool> = SpinSmpLock::new(BitmapFramePool::DEFAULT);

/// 返回全局分配器此刻仍可分配的帧数（不计入各核本地缓存中暂存的帧），
/// 返回全局帧池剩余帧数。★[单核 OOM 治本] 原仅 SMP;现单核也需(页缓存回收 init_watermarks 用它算水位)。
#[allow(dead_code)]
pub fn remaining_frames() -> usize {
    GLOBAL_FRAME_POOL.lock().last
}

/// ★[sysinfo/meminfo] 可分配帧总数(init_frame_allocator 时按 FDT 实测内存定格,只读统计入口)。
pub fn total_frames() -> usize {
    GLOBAL_FRAME_POOL.lock().total
}

// ═══════════════════════════════════════════════════════════════════
// ★ SMP: per-CPU 单页帧缓存 —— 单页 alloc/dealloc 命中本核 LIFO 缓存，免触全局锁。
// 多页或有对齐要求的分配绕过缓存走全局分配器（与单核行为一致）。仅 SMP 编译。
// ═══════════════════════════════════════════════════════════════════
#[cfg(feature = "smp")]
const PER_CPU_CACHE_SIZE: usize = 128;
#[cfg(feature = "smp")]
const PER_CPU_BATCH: usize = 64;

#[cfg(feature = "smp")]
struct PerCpuFrameCache {
    stack: [PhysPageNum; PER_CPU_CACHE_SIZE],
    len: usize,
}

#[cfg(feature = "smp")]
impl PerCpuFrameCache {
    const fn new() -> Self {
        Self {
            stack: [PhysPageNum(0); PER_CPU_CACHE_SIZE],
            len: 0,
        }
    }
    #[inline(always)]
    fn push(&mut self, ppn: PhysPageNum) -> bool {
        if self.len < PER_CPU_CACHE_SIZE {
            self.stack[self.len] = ppn;
            self.len += 1;
            true
        } else {
            false
        }
    }
    #[inline(always)]
    fn pop(&mut self) -> Option<PhysPageNum> {
        if self.len > 0 {
            self.len -= 1;
            Some(self.stack[self.len])
        } else {
            None
        }
    }
}

/// 每核(Per-CPU)页帧缓存。以 CPU ID(tp 寄存器)为索引。
#[cfg(feature = "smp")]
static mut PER_CPU_FRAME_CACHE: [SpinNoIrqLock<PerCpuFrameCache>; MAX_PROCESSORS] =
    [const { SpinNoIrqLock::new(PerCpuFrameCache::new()) }; MAX_PROCESSORS];

/// [framediag] 各核帧缓存当前持有的帧数之和（remaining_frames 不含这些）。
#[cfg(feature = "smp")]
#[allow(dead_code)]
pub fn percpu_cache_total() -> usize {
    let mut t = 0;
    for i in 0..MAX_PROCESSORS {
        t += unsafe { PER_CPU_FRAME_CACHE[i].lock().len };
    }
    t
}

/// 非 SMP 编译无 per-CPU 帧缓存,统计恒为 0(供 sysinfo/meminfo 统一调用)。
#[cfg(not(feature = "smp"))]
#[allow(dead_code)]
pub fn percpu_cache_total() -> usize {
    0
}

/// [perfdiag] 全系统**匿名(owned 私有)页**快照,返回
/// `(anon_total, anon_held_by_zombies, tasks, zombies)`,单位=4KiB 帧。
///
/// 口径与精度(判读必读):
/// - 数据源是每个 TCB 的 `mem_charged`——缺页装私有页时 +1、exec 重建地址空间时清零、
///   TCB `Drop` 时归还。**munmap 不逐页退账**(见 `mm/vm/uvm.rs:3532` 注释),
///   故本值是进程生命周期内匿名占用的**近似上界**,不是瞬时 RSS。
/// - 不含文件页缓存(那走 `PAGE_RECLAIM.total_pages()`)、不含页表中间帧、不含内核堆。
/// - **僵尸分量是本探针的重点**:`do_exit` 只调 `mm_release()`(清 clear_child_tid /
///   robust list),**并不释放地址空间**;`vm_space` 的 Arc 一直挂在 TCB 上,要到父进程
///   `wait4` 摘掉 TCB、`Arc` 归零才随 `TaskBlock::Drop` 整体还帧。因此僵尸持有的匿名页
///   是**实打实占着物理帧、且回收器一页也逐不掉**的(shrink 只逐干净文件页)。
/// - 采集用 `for_each_task_noalloc`:全程只持任务表读锁做原子读,不 clone Arc、不进堆,
///   调用方须保证在低频(秒级)的任务上下文调用。
#[cfg(all(feature = "perfdiag", feature = "smp"))]
pub fn anon_frames_snapshot() -> (usize, usize, usize, usize) {
    let mut anon = 0usize;
    let mut zombie_anon = 0usize;
    let mut tasks = 0usize;
    let mut zombies = 0usize;
    crate::task::manager::TASK_MANAGER.for_each_task_noalloc(|t| {
        let m = t.mem_charged.load(Ordering::Relaxed);
        anon += m;
        tasks += 1;
        if t.is_zombie() {
            zombie_anon += m;
            zombies += 1;
        }
    });
    (anon, zombie_anon, tasks, zombies)
}

/// 单核构建无 cgroup/`mem_charged` 字段,匿名页总量内核根本没人统计 → 如实返回全 0。
#[cfg(all(feature = "perfdiag", not(feature = "smp")))]
pub fn anon_frames_snapshot() -> (usize, usize, usize, usize) {
    (0, 0, 0, 0)
}
// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/mm/allocator/frame_allocator.rs

#[allow(missing_docs)]
#[derive(Debug, Clone)]
pub struct FrameAllocator;

pub type FrameTracker = hal::common::FrameTracker<FrameAllocator>;

impl FrameAllocatorHal for FrameAllocator {
    fn alloc_with_align(&self, cnt: usize, align_log2: usize) -> Option<Range<PhysPageNum>> {
        if cnt == 0 {
            return None;
        }
        // ★ SMP 快路径:单页且无对齐要求 → 命中本核缓存（empty 时从全局批量回填）。
        //   必须用 align_log2==0（而非 <=8）：① 回填用 alloc_contiguous(1,0)，高对齐会耗尽对齐位置；
        //   ② 缓存页无对齐保证，有对齐需求者必须绕过缓存走全局分配器（与单核行为一致）。
        #[cfg(feature = "smp")]
        {
            if cnt == 1 && align_log2 == 0 {
                let cpu_id = Instruction::get_tp();
                // 每个 CPU 仅访问自身缓存槽位（cpu_id 取自 tp）。
                let mut cache = unsafe { PER_CPU_FRAME_CACHE[cpu_id].lock() };
                if let Some(ppn) = cache.pop() {
                    // ★[广撒网·写后释放金丝雀] 校验释放时下的 poison 是否被改。被改=帧在缓存里(已释放)遭
                    //   别核 stale-TLB 写 → LA 内存损坏当场定罪。
                    #[cfg(feature = "diag")]
                    check_frame_poison(ppn);
                    return Some(ppn..ppn + 1);
                }
                drop(cache);
                // [sync_free 改造] 原"活性环根治"limbo 自救块整体删除:帧回收已改同步 ACK 后立即还,
                //   不存在"退休帧压在 limbo 等 epoch"这回事,自救环失去对象。
                // ★ 多核优化：缓存为空时分三段回填，每段只持一把锁，消除旧实现里
                //   "global 锁 + 本核 cache 锁双锁同持整段回填"对全局锁的长时间独占。
                // 阶段一：只持 global 锁，一次性把最多 PER_CPU_BATCH 个单页取到栈上本地数组。
                let mut batch = [PhysPageNum(0); PER_CPU_BATCH];
                let mut got = 0usize;
                {
                    // [perfdiag] 全局帧池锁的**获取**等待（不含锁内位图操作）。
                    #[cfg(feature = "perfdiag")]
                    let pool_wait_start = frame_pool_wait_begin();
                    let mut global = GLOBAL_FRAME_POOL.lock();
                    #[cfg(feature = "perfdiag")]
                    frame_pool_wait_end(pool_wait_start);
                    while got < PER_CPU_BATCH {
                        match global.alloc_contiguous(1, 0) {
                            Some(r) => {
                                batch[got] = r.start;
                                got += 1;
                            }
                            None => break,
                        }
                    }
                } // ← 立即释放 global 锁，其占用窗口仅覆盖纯位图操作
                if got == 0 {
                    // ★[2026-07-26 简化:自救环/OOM killer 整体删除,直接 panic]
                    //   本负载(16G, 无超额订阅)帧池物理上到不了空:实测全程占用峰值 7.6%,
                    //   页缓存上限 6GB + 匿名 ~2GB 远够不到 16G。原 100k 自旋自救 +
                    //   OOM killer 挑进程杀是超额订阅实验时代(1.25×/1.5× 真会跑穿)的遗产,
                    //   现在是永不触发的死代码,却让每个分配调用点都背着"可能返回 None"的
                    //   心智负担。按「报错优先于兜底」:真走到这就是出了没预料的事,
                    //   当场 panic 带全部统计——第一现场比一套永不触发的降级值钱。
                    //   (先做页缓存收缩再重试:排除"缓存合法吃满"这一种可解释情形。)
                    //   ★重试 8 轮而不是 1 轮:shrink_to_recover 是 CAS 单收缩者,并发调用者
                    //   拿到 (0,0) 空操作——8 核同时撞空时若只试一轮,7 个核会在帧其实
                    //   还能收回来的情况下假阳性 panic(对抗审查抓出)。8 轮给真收缩者
                    //   完成的时间;真空到 8 轮仍无帧才 panic,误报面消除。
                    let mut round = 0usize;
                    while got == 0 {
                        let _stat = crate::fs::page::reclaim::PAGE_RECLAIM.shrink_to_recover();
                        let mut global = GLOBAL_FRAME_POOL.lock();
                        while got < PER_CPU_BATCH {
                            match global.alloc_contiguous(1, 0) {
                                Some(r) => {
                                    batch[got] = r.start;
                                    got += 1;
                                }
                                None => break,
                            }
                        }
                        drop(global);
                        round += 1;
                        if got == 0 && round >= 8 {
                            panic!(
                                "[frame] 帧池耗尽({}轮收缩无果):total={} free={} cache_pages={} —— 本负载不该发生,查泄漏",
                                round,
                                total_frames(),
                                remaining_frames(),
                                crate::fs::page::reclaim::PAGE_RECLAIM.total_pages(),
                            );
                        }
                        core::hint::spin_loop();
                    }
                }
                let first = batch[0]; // 首页直接返回给本次调用
                                      // 阶段二：只持本核 cache 锁，把 batch[1..got] 灌进缓存；灌不下的记下区间。
                let mut overflow_from = got;
                {
                    let mut cache = unsafe { PER_CPU_FRAME_CACHE[cpu_id].lock() };
                    let mut i = 1;
                    while i < got {
                        // ★[广撒网·消假阳] 批量从全局池抓来塞缓存的帧【也下毒】,否则它们从没被下过毒、
                        //   pop 校验必假阳(全局池帧内容是0/未初始化)。下毒后缓存里每个帧都有毒,校验才可靠。
                        #[cfg(feature = "diag")]
                        poison_frame(batch[i]);
                        if cache.push(batch[i]) {
                            i += 1;
                        } else {
                            overflow_from = i;
                            break;
                        }
                    }
                }
                // 阶段三：cache 满时，多余的页只持 global 锁批量归还（避免泄漏）。
                if overflow_from < got {
                    let mut global = GLOBAL_FRAME_POOL.lock();
                    for i in overflow_from..got {
                        global.dealloc_contiguous(batch[i]..batch[i] + 1);
                    }
                }
                return Some(first..first + 1);
            }
        }
        {
            #[cfg(feature = "perfdiag")]
            let pool_wait_start = frame_pool_wait_begin();
            let mut alloc_guard = GLOBAL_FRAME_POOL.lock();
            #[cfg(feature = "perfdiag")]
            frame_pool_wait_end(pool_wait_start);
            if let Some(r) = alloc_guard.alloc_contiguous(cnt, align_log2) {
                return Some(r);
            }
        }
        // ★[2026-07-26 简化] 多页/带对齐路径:页缓存收缩重试后仍失败即 panic。
        //   本负载帧池到不了空(见单页路径同款注释);多页请求方(DMA/大对齐)也没有
        //   任何一个调用点真的能优雅处理 None——层层上传最后还是失败。直接在
        //   第一现场带统计炸出来。重试 8 轮理由同单页路径(CAS 单收缩者防假阳性)。
        for _ in 0..8 {
            let _stat = crate::fs::page::reclaim::PAGE_RECLAIM.shrink_to_recover();
            let mut alloc_guard = GLOBAL_FRAME_POOL.lock();
            if let Some(r) = alloc_guard.alloc_contiguous(cnt, align_log2) {
                return Some(r);
            }
            drop(alloc_guard);
            core::hint::spin_loop();
        }
        panic!(
            "[frame] 多页分配失败:cnt={} align_log2={} total={} free={} —— 本负载不该发生",
            cnt,
            align_log2,
            total_frames(),
            remaining_frames(),
        );
    }

    fn dealloc(&self, range_ppn: Range<PhysPageNum>) {
        #[cfg(feature = "diag")]
        crate::diag::record4(
            crate::diag::EvKind::FrameReclaim,
            range_ppn.start.0 as u64,
            range_ppn.clone().count() as u64,
            remaining_frames() as u64,
            0,
        );
        // ★ SMP 快路径:单页释放归入本核缓存（满则落全局）。
        #[cfg(feature = "smp")]
        {
            let count = range_ppn.clone().count();
            if count == 1 {
                let cpu_id = Instruction::get_tp();
                // ★[广撒网·写后释放金丝雀] 释放入缓存【前】向帧首8字节写 ppn 编码的 poison。若下次分配该帧
                //   (check_frame_poison)发现 poison 被改 → 有别核在帧【已释放】期间写了它 = stale-TLB 跨核
                //   写/双分配 = LA 指针损坏根因当场定罪(unmap 绕过 epoch 早复用)。仅 diag 构建。
                #[cfg(feature = "diag")]
                poison_frame(range_ppn.start);
                let mut cache = unsafe { PER_CPU_FRAME_CACHE[cpu_id].lock() };
                if cache.push(range_ppn.start) {
                    return;
                }
            }
        }
        #[cfg(feature = "perfdiag")]
        let pool_wait_start = frame_pool_wait_begin();
        let mut alloc_guard = GLOBAL_FRAME_POOL.lock();
        #[cfg(feature = "perfdiag")]
        frame_pool_wait_end(pool_wait_start);
        alloc_guard.dealloc_contiguous(range_ppn)
    }
}

unsafe impl Allocator for FrameAllocator {
    fn allocate(
        &self,
        layout: core::alloc::Layout,
    ) -> Result<core::ptr::NonNull<[u8]>, alloc::alloc::AllocError> {
        let pg_cnt = (layout.size() - 1 + Constant::PAGE_SIZE) / Constant::PAGE_SIZE;
        let pg_align = (layout.align() - 1 + Constant::PAGE_SIZE) / Constant::PAGE_SIZE;
        let frame = FrameAllocatorHal::alloc_with_align(self, pg_cnt, super::log2(pg_align))
            .ok_or(alloc::alloc::AllocError)?;
        NonNull::new(&mut frame.get_slice_mut::<u8>()[..layout.size()])
            .ok_or(alloc::alloc::AllocError)
    }

    unsafe fn deallocate(&self, ptr: core::ptr::NonNull<u8>, layout: core::alloc::Layout) {
        let pg_cnt = (layout.size() - 1 + Constant::PAGE_SIZE) / Constant::PAGE_SIZE;
        let start_ppn =
            PhysAddr(ptr.as_ptr() as usize & !Constant::KERNEL_ADDR_SPACE.start).floor();
        FrameAllocatorHal::dealloc(self, start_ppn..start_ppn + pg_cnt);
    }
}

/// initiate the frame allocator using `ekernel` and the probed memory end
/// ★[决赛 -m 8G] 上界从常量 MEMORY_END 改为 boot FDT 实测值(crate::mm::mem_end_pa,常量仅作钳制上限),
///   -m 1G/-m 8G 同一二进制均只把真实存在的物理页交给分配器。
pub fn init_frame_allocator() {
    extern "C" {
        fn ekernel();
    }

    GLOBAL_FRAME_POOL.lock().init(
        PhysAddr::from(ekernel as usize & !Constant::KERNEL_ADDR_SPACE.start)
            ..PhysAddr::from(crate::mm::mem_end_pa()),
    );
}

/// allocate frames
// [2026-07-26 简化] OOM killer(oom_kill_largest)已整体删除:帧耗尽现在直接 panic
//   带统计报第一现场(见 alloc_with_align)。挑进程杀是"无人值守跑三年"的通用内核语义,
//   竞赛负载帧池物理上到不了空,真到了就是 bug,要的是报错不是遮掩。

/// ★[广撒网·写后释放金丝雀] 帧释放入 per-cpu 缓存【前】向首8字节写 ppn 编码的 poison。若下次分配该帧时
///   poison 被改(check_frame_poison)→ 帧在【已释放】期间被别核 stale-TLB 写 = LA 内存损坏(unmap 绕过
///   epoch 早复用:mmap MAP_FIXED / brk 收缩 / mremap 同步还帧)当场定罪。仅 diag 构建,零常态开销。
#[cfg(feature = "diag")]
const FRAME_POISON: u64 = 0xDEAD_C0DE_FEED_0000;
#[cfg(feature = "diag")]
fn poison_frame(ppn: PhysPageNum) {
    let range = ppn..ppn + 1;
    let s = range.get_slice_mut::<u64>();
    s[0] = FRAME_POISON ^ (ppn.0 as u64);
}
#[cfg(feature = "diag")]
fn check_frame_poison(ppn: PhysPageNum) {
    let range = ppn..ppn + 1;
    let s = range.get_slice_mut::<u64>();
    let expect = FRAME_POISON ^ (ppn.0 as u64);
    if s[0] != expect {
        log::error!(
            "[FRAME-CORRUPT] ppn {:#x} released-frame clobbered: found {:#x} expect {:#x} — stale-TLB write-after-free(unmap 绕过 epoch 早复用)!",
            ppn.0, s[0], expect
        );
    }
}

pub fn frames_alloc(size: usize) -> Option<FrameTracker> {
    if let Some(ppn) = FrameAllocator.alloc(size) {
        #[cfg(feature = "diag")]
        crate::diag::record4(
            crate::diag::EvKind::FrameAlloc,
            ppn.start.0 as u64,
            size as u64,
            remaining_frames() as u64,
            0,
        );
        return Some(FrameTracker::new_in(ppn, FrameAllocator));
    }
    // ★[buildstorm 帧耗尽·直接回收] 分配失败先逐页缓存干净页再重试(Linux direct-reclaim 语义)。
    //   218/237 链接峰值实测 frames_free=0:匿名页+页缓存合流吃光 8G,而 SMP 回收只挂在页数
    //   水位上、从不看真实剩余帧 → 分配层裸失败 → 缺页给 rustc 发 SIGSEGV、DMA unwrap 整机 panic。
    //   shrink_to_recover 为 CAS 单收缩者、只逐干净页,重入安全;最多三轮,每轮无进展即停。
    for _ in 0..3 {
        let before = remaining_frames();
        // [perfdiag] frames_alloc 的直接回收支(页缓存 Page::new / DMA 弹跳等走这里)。
        #[cfg(feature = "perfdiag")]
        let t0 = crate::diag::perf::ticks();
        let _stat = crate::fs::page::reclaim::PAGE_RECLAIM.shrink_to_recover();
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::record_reclaim(
            crate::diag::perf::ReclaimKind::DirectAlloc,
            _stat.0,
            _stat.1,
            crate::diag::perf::ticks().wrapping_sub(t0) as u64,
        );
        if let Some(ppn) = FrameAllocator.alloc(size) {
            #[cfg(feature = "diag")]
            crate::diag::record4(
                crate::diag::EvKind::FrameAlloc,
                ppn.start.0 as u64,
                size as u64,
                remaining_frames() as u64,
                1,
            );
            return Some(FrameTracker::new_in(ppn, FrameAllocator));
        }
        if remaining_frames() <= before {
            break; // 回收无进展(全是脏页/缓存已空),不再空转
        }
    }
    None
}

/// allocate frames and clean
pub fn frames_alloc_clean(size: usize) -> Option<FrameTracker> {
    frames_alloc(size).map(|f| {
        // [perfdiag] zero-fill 是纯 CPU 忙活：按页数计费的隐性税，
        // 用自旋普查 s13 记（次数 + 总 tick），1/64 采样，绝对值需乘 64。
        #[cfg(feature = "perfdiag")]
        let zero_start =
            super::probe::sample(super::probe::SITE_FRAME_ZERO, super::probe::SAMPLE_MASK)
                .then(super::probe::ticks);
        f.range_ppn.get_slice_mut::<u8>().fill(0);
        #[cfg(feature = "perfdiag")]
        if let Some(start) = zero_start {
            crate::diag::perf::record_spin_site(
                super::probe::SPIN_FRAME_ZERO,
                super::probe::ticks().wrapping_sub(start),
            );
        }
        f
    })
}

// ═══════════════════════════════════════════════════════════
// ★[buildstorm 帧死锁根治] 应急 DMA 帧预留池
// ═══════════════════════════════════════════════════════════
// 病理:编译狂写 .o/.rlib → 脏页填满内存 → 通用帧耗尽。而回收脏页(写回落盘)本身要经块设备 DMA 弹跳缓冲、
//   需要一帧 → 拿不到 → RV(OOM killer 是 cfg(smp)、非-smp 没有)直接 panic(drivers/dma/riscv64.rs:88)。
//   经典"回收需一点内存、而内存已耗尽"死锁。修法:boot 时从通用池切出一小块【连续】帧专供块 DMA 弹跳在
//   耗尽时借用,借/还成对、永不并入通用池 → 保证写回路径永远有帧 → 脏页刷下去转干净可逐 → 内存回流、
//   编译得以继续。单核串行写回下 32 帧足够。
const EMERGENCY_FRAMES: usize = 32;
static EMERGENCY_RANGE: SpinNoIrqLock<Range<PhysPageNum>> =
    SpinNoIrqLock::new(PhysPageNum(0)..PhysPageNum(0));
static EMERGENCY_FREE: SpinNoIrqLock<Vec<PhysPageNum>> = SpinNoIrqLock::new(Vec::new());

/// boot 时预留应急帧(须在 init_frame_allocator 之后、内存尚未被大量占用时调一次)。
pub fn init_emergency_dma() {
    if let Some(ft) = frames_alloc(EMERGENCY_FRAMES) {
        let range = ft.range_ppn.start..ft.range_ppn.end;
        core::mem::forget(ft); // 永久预留,不归还通用池
        {
            let mut free = EMERGENCY_FREE.lock();
            for idx in range.start.0..range.end.0 {
                free.push(PhysPageNum(idx));
            }
        }
        *EMERGENCY_RANGE.lock() = range;
        info!(
            "[emergency-dma] reserved {} frames for block-DMA writeback path",
            EMERGENCY_FRAMES
        );
    }
}

/// 应急借一帧(仅当通用 frames_alloc 已失败时调)。返回 Some(ppn)=借到,须与 emergency_frame_release 成对。
pub fn emergency_frame_acquire() -> Option<PhysPageNum> {
    EMERGENCY_FREE.lock().pop()
}
/// 判断某物理帧是否属于应急预留池(DMA dealloc 据此归还预留池、而非并入通用池)。
pub fn is_emergency_frame(ppn: PhysPageNum) -> bool {
    let r = EMERGENCY_RANGE.lock();
    ppn.0 >= r.start.0 && ppn.0 < r.end.0
}
/// 归还应急帧到预留池。
pub fn emergency_frame_release(ppn: PhysPageNum) {
    EMERGENCY_FREE.lock().push(ppn);
}

/// deallocate frames
pub fn frames_dealloc(range_ppn: Range<PhysPageNum>) {
    if range_ppn.clone().count() > 0 {
        FrameAllocator.dealloc(range_ppn);
    }
}

#[allow(unused)]
/// a simple test for frame allocator
pub fn frame_allocator_test() {
    let mut v: Vec<FrameTracker> = Vec::new();
    for i in 0..5 {
        let frame = frames_alloc(1).unwrap();
        v.push(frame);
    }
    v.clear();
    for i in 0..5 {
        let frame = frames_alloc(1).unwrap();
        v.push(frame);
    }
    drop(v);
    println!("frame_allocator_test passed!");
}
