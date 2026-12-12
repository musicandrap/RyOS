//! 内核全局堆分配器：buddy 主堆 + SMP 下的 per-CPU 弹夹缓存。

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;

use alloc::alloc::Allocator;
use buddy_system_allocator::{Heap, LockedHeap};
use hal::constant::{Constant, ConstantsHal};
use hal::println;

use crate::sync::mutex::{SpinNoIrqLock, SpinSmpLock};

/// 内核堆预留容量：704 MiB。
// ★[buildstorm OOM] 256MB→1GB:决赛评测 -m 8G,帧分配器仍握 ~7G;而 237-crate 全量编译
//   (1300+ 任务生灭、8 个并发 rustc 各数千 VMA、上万文件的 dentry/inode/ext4 元数据)在 25 分钟
//   吃满 256MB(user=267MB/268MB,free-list 仅 135KB,纯活对象非碎片)→ 内核堆 OOM panic。
//   内核动态对象配额与机器内存脱钩是尺寸错配,按 8G 机型提到 1GB。
// ★[fix17] 1GB→768MB:全程实测堆峰值 524MB(尾段链接期),768 仍留 ~240MB 水头;
//   省出的 256MB 还给帧池——尾段链接被 mmap 钉死的页缓存挤压匿名空间,物理帧才是稀缺方。
// ★[fix18] 768→704:峰值535MB留169MB水头,再挤64MB给帧池。
//   ★[2026-07-25 回退记录] 曾试改 896MB,被 LA 侧审查否掉——堆是编译期静态数组(见下 HEAP_SPACE),
//   .bss 变大会把 `ekernel` 顶高:704MB 时 ekernel PA=0xad0a9000(2.70G),896MB 时=0xb90ac000(3.016G),
//   而 LA 的 MEM_END_FALLBACK_PA=0xb000_0000(2.75G)。一旦 FDT 探测失败走回退线,帧池会拿到
//   [3.016G, 2.75G) 这个反向区间 → usize 下溢 → 位图 assert → boot panic。而调大堆的收益是 0
//   (峰值 535MB 从未撑到 704MB)。故维持 704MB。若将来确需扩堆,必须同步抬高 MEM_END_FALLBACK_PA。
const KERNEL_HEAP_SIZE: usize = 704 * 1024 * 1024;

/// 全局 buddy 堆实例。持锁期间仍关中断；SMP 竞争者使用
/// SpinSmp 的安全等待路径，在外层原本允许中断时周期性响应
/// timer/IPI，并无条件排空 TLB mailbox。BuildStorm 的多核页故障/
/// VFS 分配会频繁争用全局 buddy；等锁核若一直屏蔽 IPI，
/// 会把本来很短的 COW TLB 同步放大成百万级等待循环。
/// 单核构建中 SpinSmpLock 退化为 SpinNoIrqLock，行为不变。
static HEAP_INSTANCE: SpinSmpLock<Heap> = SpinSmpLock::new(Heap::empty());

// ═══════════════════════════════════════════════════════════════════
// ★ SMP：每核 malloc 弹夹（magazine）—— 按 size class 分桶的 per-CPU 空闲块 LIFO 栈，
//   用来削减对全局 HEAP_INSTANCE 锁的争用。小对象分配先问本核弹夹（命中即零锁返回），
//   未命中才退回全局 buddy。每个 size class 一只定长栈（深度 MAGAZINE_DEPTH），栈满时
//   把多余块原样还给 buddy（自限，不扩堆）。
//   取/放都走栈顶，O(1)——取代旧实现里对整桶 32 槽做线性扫描的 O(深度) 开销。
//   ★[单核也启用] 原仅 SMP 编译——但单核下所有小对象 alloc/dealloc 直捣 buddy,而 vendored
//   buddy 的 dealloc 合并要【线性扫描同 class 整条 free list 找 buddy】(找不到也扫完):
//   实测长链状态下单次 dealloc 均值 36µs、最大 8.85ms,是 lmbench 校准不收敛/VFS 系统调用
//   普遍加税的主噪声源。单核用一只全局弹夹(无 per-CPU 索引),热路径 O(1) 吸收几乎全部
//   小对象流量,buddy 只见弹夹溢出与大对象。
// ═══════════════════════════════════════════════════════════════════
// ext4 BlockCache 的主要载荷是 4 KiB 块，并发 clone/组装还会产生
// 8 KiB 短寿命对象。把这两级纳入同一 per-CPU 弹夹，避免每个
// 文件系统块都争用 HEAP_INSTANCE；32 深×8 核的新增保留上界约 3 MiB。
const HEAP_SIZE_CLASSES: [usize; 10] = [16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192];
// `class_for_size` below deliberately spells out these thresholds for the
// hottest alloc/free path.  Fail the build if the table is later changed
// without updating the classifier; silent table/classifier drift would mix
// differently sized buddy blocks in one magazine.
const _: () = {
    assert!(HEAP_SIZE_CLASSES[0] == 16);
    assert!(HEAP_SIZE_CLASSES[1] == 32);
    assert!(HEAP_SIZE_CLASSES[2] == 64);
    assert!(HEAP_SIZE_CLASSES[3] == 128);
    assert!(HEAP_SIZE_CLASSES[4] == 256);
    assert!(HEAP_SIZE_CLASSES[5] == 512);
    assert!(HEAP_SIZE_CLASSES[6] == 1024);
    assert!(HEAP_SIZE_CLASSES[7] == 2048);
    assert!(HEAP_SIZE_CLASSES[8] == 4096);
    assert!(HEAP_SIZE_CLASSES[9] == 8192);
};
const MAGAZINE_DEPTH: usize = 32;
const MAGAZINE_REFILL_BATCH: usize = MAGAZINE_DEPTH / 2;
const MAGAZINE_DRAIN_BATCH: usize = MAGAZINE_DEPTH / 2;
/// ★ 弹夹的核数维度与真实硬件核数(`hal::board::MAX_PROCESSORS`)统一，
///   消除"堆缓存按 16 核、帧缓存按 4 核"这种两处常量失配的隐患。
#[cfg(feature = "smp")]
const MAGAZINE_CPUS: usize = hal::board::MAX_PROCESSORS;

/// 单核弹夹：每个 size class 一只定长 LIFO 栈，`height[c]` 记录该栈当前块数。
struct CpuHeapMagazine {
    stacks: [[Option<core::ptr::NonNull<u8>>; MAGAZINE_DEPTH]; HEAP_SIZE_CLASSES.len()],
    height: [usize; HEAP_SIZE_CLASSES.len()],
}
unsafe impl Send for CpuHeapMagazine {}
unsafe impl Sync for CpuHeapMagazine {}
impl CpuHeapMagazine {
    const fn new() -> Self {
        Self {
            stacks: [[None; MAGAZINE_DEPTH]; HEAP_SIZE_CLASSES.len()],
            height: [0; HEAP_SIZE_CLASSES.len()],
        }
    }
    /// 弹出栈顶空闲块（栈空返回 None）—— O(1)。
    #[inline(always)]
    fn take(&mut self, class_idx: usize) -> Option<core::ptr::NonNull<u8>> {
        let h = &mut self.height[class_idx];
        if *h == 0 {
            return None;
        }
        *h -= 1;
        self.stacks[class_idx][*h].take()
    }
    /// 压入栈顶（栈满返回 false）—— O(1)。
    #[inline(always)]
    fn put(&mut self, class_idx: usize, block: core::ptr::NonNull<u8>) -> bool {
        let h = &mut self.height[class_idx];
        if *h >= MAGAZINE_DEPTH {
            return false;
        }
        self.stacks[class_idx][*h] = Some(block);
        *h += 1;
        true
    }
}
#[cfg(feature = "smp")]
static CPU_HEAP_MAGAZINES: [crate::sync::mutex::SpinSmpLock<CpuHeapMagazine>; MAGAZINE_CPUS] =
    [const { crate::sync::mutex::SpinSmpLock::new(CpuHeapMagazine::new()) }; MAGAZINE_CPUS];

/// [perfdiag] 记一次全局 buddy 堆锁的获取等待。
///
/// 同一次测量喂两处：`HeapLockWaitTicks` 给出总等待 tick，自旋点普查
/// `s11` 额外给出**获取次数**，两者相除才是「平均每次等多久」。所有调用
/// 点都在 1/64 采样命中时才进来，故绝对值需乘 64。
#[cfg(feature = "perfdiag")]
#[inline]
fn record_heap_lock_wait(waited: usize) {
    crate::diag::perf::add_counter(crate::diag::perf::Counter::HeapLockWaitTicks, waited);
    crate::diag::perf::record_spin_site(super::probe::SPIN_HEAP_LOCK, waited);
}

/// 把请求字节数映射到最小够用的 size class 下标。
#[inline(always)]
fn class_for_size(size: usize) -> Option<usize> {
    // Phase2 指令画像中，`checked_next_power_of_two` / `trailing_zeros`
    // 所在基本块合计约占全部内核指令 7%。这里并不是通用整数取整：
    // 弹夹只有下列 10 个固定档位，直接做有序阈值分类既完全等价，也让
    // 最常见的小对象在一两次比较后返回，避免每次 alloc/dealloc 都执行
    // 通用 bit-twiddling 管线。
    Some(match size {
        0..=16 => 0,
        17..=32 => 1,
        33..=64 => 2,
        65..=128 => 3,
        129..=256 => 4,
        257..=512 => 5,
        513..=1024 => 6,
        1025..=2048 => 7,
        2049..=4096 => 8,
        4097..=8192 => 9,
        _ => return None,
    })
}

/// 判定 layout 是否可走弹夹，返回 (class 下标, 规整到 class 字节的 layout)。
/// 仅当 align<=class 且 size 可归类时入弹夹；申请/归还两端都使用规整后的 layout 与 buddy
/// 交互，保证同桶块统一为 class 字节、且天然按 class 对齐（≥请求 align），既不偏小也不欠对齐。
#[inline]
fn classify(layout: Layout) -> Option<(usize, Layout)> {
    let idx = class_for_size(layout.size())?;
    let class = HEAP_SIZE_CLASSES[idx];
    if layout.align() > class {
        return None; // 对齐要求过严：不入弹夹，原样交给 buddy
    }
    let rounded = unsafe { Layout::from_size_align_unchecked(class, layout.align()) };
    Some((idx, rounded))
}

/// 从本核弹夹取一块（命中 Some，未命中 None）。
#[cfg(feature = "smp")]
fn magazine_take(class_idx: usize) -> Option<core::ptr::NonNull<u8>> {
    use hal::instruction::{Instruction, InstructionHal};
    let cpu = Instruction::get_tp() as usize;
    if cpu >= MAGAZINE_CPUS {
        return None;
    }
    CPU_HEAP_MAGAZINES[cpu].lock().take(class_idx)
}

/// 把一块还回本核弹夹；若已满，在同一个弹夹临界区取出半仓并
/// 放入当前块。返回的批次由调用方只取一次 buddy 锁统一归还。
#[cfg(feature = "smp")]
fn magazine_return(
    class_idx: usize,
    block: core::ptr::NonNull<u8>,
) -> (
    [Option<core::ptr::NonNull<u8>>; MAGAZINE_DRAIN_BATCH],
    usize,
) {
    use hal::instruction::{Instruction, InstructionHal};
    let mut drained = [None; MAGAZINE_DRAIN_BATCH];
    let cpu = Instruction::get_tp() as usize;
    if cpu >= MAGAZINE_CPUS {
        drained[0] = Some(block);
        return (drained, 1);
    }
    let mut magazine = CPU_HEAP_MAGAZINES[cpu].lock();
    if magazine.put(class_idx, block) {
        return (drained, 0);
    }
    for slot in drained.iter_mut() {
        *slot = magazine.take(class_idx);
    }
    assert!(magazine.put(class_idx, block));
    (drained, MAGAZINE_DRAIN_BATCH)
}

/// Push a refill batch while taking the per-CPU magazine lock only once.
/// Slots that do not fit stay populated for a single batched buddy return.
#[cfg(feature = "smp")]
fn magazine_refill(class_idx: usize, blocks: &mut [Option<core::ptr::NonNull<u8>>]) {
    use hal::instruction::{Instruction, InstructionHal};
    let cpu = Instruction::get_tp() as usize;
    if cpu >= MAGAZINE_CPUS {
        return;
    }
    let mut magazine = CPU_HEAP_MAGAZINES[cpu].lock();
    for slot in blocks {
        let Some(block) = *slot else {
            continue;
        };
        if !magazine.put(class_idx, block) {
            break;
        }
        *slot = None;
    }
}

/// ★[单核弹夹] 全局单只弹夹(单核无跨核争用;NoIrq 锁与 HEAP_INSTANCE 同级,中断上下文亦安全)。
#[cfg(not(feature = "smp"))]
static UP_HEAP_MAGAZINE: SpinNoIrqLock<CpuHeapMagazine> =
    SpinNoIrqLock::new(CpuHeapMagazine::new());

/// 从全局弹夹取一块（命中 Some，未命中 None）。单核版。
#[cfg(not(feature = "smp"))]
fn magazine_take(class_idx: usize) -> Option<core::ptr::NonNull<u8>> {
    UP_HEAP_MAGAZINE.lock().take(class_idx)
}

/// 把一块还回全局弹夹（满则返回 false → 调用方用规整 layout 走 buddy dealloc）。单核版。
#[cfg(not(feature = "smp"))]
fn magazine_return(
    class_idx: usize,
    block: core::ptr::NonNull<u8>,
) -> (
    [Option<core::ptr::NonNull<u8>>; MAGAZINE_DRAIN_BATCH],
    usize,
) {
    let mut drained = [None; MAGAZINE_DRAIN_BATCH];
    let mut magazine = UP_HEAP_MAGAZINE.lock();
    if magazine.put(class_idx, block) {
        return (drained, 0);
    }
    for slot in drained.iter_mut() {
        *slot = magazine.take(class_idx);
    }
    assert!(magazine.put(class_idx, block));
    (drained, MAGAZINE_DRAIN_BATCH)
}

#[cfg(not(feature = "smp"))]
fn magazine_refill(class_idx: usize, blocks: &mut [Option<core::ptr::NonNull<u8>>]) {
    let mut magazine = UP_HEAP_MAGAZINE.lock();
    for slot in blocks {
        let Some(block) = *slot else {
            continue;
        };
        if !magazine.put(class_idx, block) {
            break;
        }
        *slot = None;
    }
}

/// 把所有核弹夹里囤积的块全部归还 buddy（OOM 救援/诊断时调用)。
/// ★[审查修补·接线] 原为 dead_code:弹夹囤积(满载 ~127KB/核)在 buddy/位图视角是"已分配",
///   还钉住各自伙伴链的逐级上合;边界型 OOM(差一个可合并块)本可自救。现由 alloc 失败路径调用。
///   锁序安全:弹夹锁→堆锁单向,与 alloc/dealloc(先放弹夹锁再取堆锁)不成环。
#[cfg(feature = "smp")]
fn drain_all_magazines() {
    for cpu in 0..MAGAZINE_CPUS {
        let mut mag = CPU_HEAP_MAGAZINES[cpu].lock();
        for idx in 0..HEAP_SIZE_CLASSES.len() {
            let rounded = unsafe { Layout::from_size_align_unchecked(HEAP_SIZE_CLASSES[idx], 1) };
            while let Some(block) = mag.take(idx) {
                unsafe {
                    HEAP_INSTANCE.lock().dealloc(block, rounded);
                }
            }
        }
    }
}

/// 单核版:清空全局弹夹归还 buddy(OOM 救援)。
#[cfg(not(feature = "smp"))]
fn drain_all_magazines() {
    let mut mag = UP_HEAP_MAGAZINE.lock();
    for idx in 0..HEAP_SIZE_CLASSES.len() {
        let rounded = unsafe { Layout::from_size_align_unchecked(HEAP_SIZE_CLASSES[idx], 1) };
        while let Some(block) = mag.take(idx) {
            unsafe {
                HEAP_INSTANCE.lock().dealloc(block, rounded);
            }
        }
    }
}

/// 内核堆分配器句柄（零尺寸类型）。
#[derive(Clone)]
pub struct HeapAllocator;

#[allow(unused)]
#[global_allocator]
static HEAP_ALLOCATOR: HeapAllocator = HeapAllocator;

/// ★[PROBE-HEAP] 堆持仓快照:(用户请求字节, 实际占用字节, 堆总量)。周期探针用。
pub fn heap_stats() -> (usize, usize, usize) {
    let h = HEAP_INSTANCE.lock();
    (
        h.stats_alloc_user(),
        h.stats_alloc_actual(),
        h.stats_total_bytes(),
    )
}

/// 堆分配失败时触发 panic。
#[alloc_error_handler]
pub fn handle_alloc_error(layout: core::alloc::Layout) -> ! {
    // ★[PROBE-OOM] 崩前倾倒堆持仓与各 class 空闲链长:
    //   user≈total → 真泄漏(某处持有 250MB+ 活对象);
    //   user≪total 且小 class 链海量 → 合并失败碎片化(MERGE_SCAN_CAP 嫌疑)。
    //   alloc 已失败返回,HEAP 锁此刻未持有,重新加锁安全;println 直写串口不经堆。
    {
        // ★[锁生命期] 采集全部在锁内、打印全部在锁外:println 若触发任何分配(或探针走链过久),
        //   持锁打印即自持死锁/SMP 等锁核 DEADLOCK panic,倾倒会被吞(实测教训)。
        let (user, actual, total, counts) = {
            let h = HEAP_INSTANCE.lock();
            let mut c = [0usize; 32];
            h.stats_class_counts(&mut c);
            (
                h.stats_alloc_user(),
                h.stats_alloc_actual(),
                h.stats_total_bytes(),
                c,
            )
        };
        println!("[heap-oom] user={} actual={} total={}", user, actual, total);
        let mut frag_bytes = 0usize;
        for (i, &n) in counts.iter().enumerate() {
            if n > 0 {
                println!(
                    "[heap-oom] class 2^{:02} ({:>7}B): {:>9} free = {} bytes",
                    i,
                    1usize << i,
                    n,
                    n << i
                );
                frag_bytes += n << i;
            }
        }
        println!("[heap-oom] free-in-lists total = {} bytes", frag_bytes);
    }
    panic!("Heap allocation error, layout = {:?}", layout);
}

unsafe impl Allocator for HeapAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, alloc::alloc::AllocError> {
        let ptr = unsafe { <Self as GlobalAlloc>::alloc(self, layout) };
        NonNull::new(ptr)
            .map(|ptr| NonNull::slice_from_raw_parts(ptr, layout.size()))
            .ok_or(alloc::alloc::AllocError)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        <Self as GlobalAlloc>::dealloc(self, ptr.as_ptr(), layout)
    }
}

unsafe impl GlobalAlloc for HeapAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // [perfdiag] 弹夹命中率：整条 alloc 路径只抽一次采样签（一次每核
        // xorshift），命中的 1/64 才真正写探针。尺寸类直方图本轮已删——弹夹命中
        // 96.3%、buddy 回退仅 426 次，问题已答完，只留 hit/miss/fallback 三个计数。
        #[cfg(feature = "perfdiag")]
        let sampled =
            super::probe::sample(super::probe::SITE_HEAP_ALLOC, super::probe::SAMPLE_MASK);
        // ★ 可缓存（size 可归类 + align<=class）则先查弹夹(SMP=本核,单核=全局)，命中零 buddy 返回；
        //   miss 用规整 class layout 向 buddy 申请（与 dealloc 端一致，同桶块统一）。
        if let Some((idx, rounded)) = classify(layout) {
            if let Some(ptr) = magazine_take(idx) {
                #[cfg(feature = "perfdiag")]
                if sampled {
                    crate::diag::perf::inc_counter(crate::diag::perf::Counter::AllocMagazineHit);
                }
                return ptr.as_ptr();
            }
            #[cfg(feature = "perfdiag")]
            if sampled {
                crate::diag::perf::inc_counter(crate::diag::perf::Counter::AllocMagazineMiss);
            }
            let mut refill = [None; MAGAZINE_REFILL_BATCH];
            let mut filled = 0usize;
            {
                // [perfdiag] 全局堆锁的**获取**等待 tick（不含锁内 buddy 工作）：
                // 只在采样命中时读两次时钟，未命中一条指令都不多。
                #[cfg(feature = "perfdiag")]
                let lock_wait_start = sampled.then(super::probe::ticks);
                // 一次全局锁尽量取半仓，同 class 的后续短命对象全部走
                // per-CPU O(1) 路径；部分成功也直接使用，不把它误判 OOM。
                let mut heap = HEAP_INSTANCE.lock();
                #[cfg(feature = "perfdiag")]
                if let Some(start) = lock_wait_start {
                    record_heap_lock_wait(super::probe::ticks().wrapping_sub(start));
                }
                for slot in refill.iter_mut() {
                    match heap.alloc(rounded) {
                        Ok(allocation) => {
                            *slot = Some(allocation);
                            filled += 1;
                        }
                        Err(_) => break,
                    }
                }
            }
            if filled != 0 {
                let result = refill[0].take().unwrap();
                magazine_refill(idx, &mut refill[1..filled]);
                if refill[1..filled].iter().any(Option::is_some) {
                    let mut heap = HEAP_INSTANCE.lock();
                    for block in refill[1..filled].iter_mut().filter_map(Option::take) {
                        heap.dealloc(block, rounded);
                    }
                }
                return result.as_ptr();
            }
            // ★[OOM 救援] 弹夹囤块既占内存又钉住伙伴合并链:清空归还后重试一次,仍败才返回空。
            drain_all_magazines();
            let mut heap = HEAP_INSTANCE.lock();
            for slot in refill.iter_mut() {
                match heap.alloc(rounded) {
                    Ok(allocation) => {
                        *slot = Some(allocation);
                        filled += 1;
                    }
                    Err(_) => break,
                }
            }
            drop(heap);
            if filled == 0 {
                return core::ptr::null_mut();
            }
            let result = refill[0].take().unwrap();
            magazine_refill(idx, &mut refill[1..filled]);
            if refill[1..filled].iter().any(Option::is_some) {
                let mut heap = HEAP_INSTANCE.lock();
                for block in refill[1..filled].iter_mut().filter_map(Option::take) {
                    heap.dealloc(block, rounded);
                }
            }
            return result.as_ptr();
        }
        // 不可缓存路径：直接向全局 buddy 申请;失败先清弹夹重试,仍败返回空指针。
        // ★[锁生命期] 首次尝试必须先绑定到 let 结束语句:match 的 scrutinee 临时量(堆锁 guard)
        //   会活到整个 match 结束,若在 None 臂里 drain(内部再取堆锁)即自持死锁(实测已炸)。
        //   [perfdiag] 这里改写成块表达式只为在「取到锁」这一刻插一次探针：guard 仍在
        //   进入 match 之前、随块结束而释放，锁生命期与原来完全一致。
        #[cfg(feature = "perfdiag")]
        if sampled {
            crate::diag::perf::inc_counter(crate::diag::perf::Counter::AllocBuddyFallback);
        }
        let first_try = {
            #[cfg(feature = "perfdiag")]
            let lock_wait_start = sampled.then(super::probe::ticks);
            let mut heap = HEAP_INSTANCE.lock();
            #[cfg(feature = "perfdiag")]
            if let Some(start) = lock_wait_start {
                record_heap_lock_wait(super::probe::ticks().wrapping_sub(start));
            }
            heap.alloc(layout).ok()
        };
        match first_try {
            Some(allocation) => allocation.as_ptr(),
            None => {
                drain_all_magazines();
                HEAP_INSTANCE
                    .lock()
                    .alloc(layout)
                    .ok()
                    .map_or(core::ptr::null_mut(), |allocation| allocation.as_ptr())
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // ★ 可缓存则尝试放回弹夹；满则用规整 class layout 归还 buddy（须与 alloc 端一致）。
        //   弹夹吸收热路径小对象流量 → buddy dealloc 的 O(free-list) 合并扫描不再落在系统调用热路径上。
        if let Some((idx, rounded)) = classify(layout) {
            if let Some(nn) = NonNull::new(ptr) {
                let (drained, count) = magazine_return(idx, nn);
                if count == 0 {
                    return;
                }
                // [perfdiag] 采样签在弹夹**溢出之后**才抽：弹夹命中的热路径
                // （count == 0 已返回）连一次 xorshift 都不付。
                #[cfg(feature = "perfdiag")]
                let lock_wait_start =
                    super::probe::sample(super::probe::SITE_HEAP_FREE, super::probe::SAMPLE_MASK)
                        .then(super::probe::ticks);
                let mut heap = HEAP_INSTANCE.lock();
                #[cfg(feature = "perfdiag")]
                if let Some(start) = lock_wait_start {
                    record_heap_lock_wait(super::probe::ticks().wrapping_sub(start));
                }
                for block in drained.into_iter().take(count).flatten() {
                    heap.dealloc(block, rounded);
                }
                return;
            }
        }
        // 不可缓存路径：原样归还全局 buddy。
        #[cfg(feature = "perfdiag")]
        let lock_wait_start =
            super::probe::sample(super::probe::SITE_HEAP_FREE, super::probe::SAMPLE_MASK)
                .then(super::probe::ticks);
        let mut heap = HEAP_INSTANCE.lock();
        #[cfg(feature = "perfdiag")]
        if let Some(start) = lock_wait_start {
            record_heap_lock_wait(super::probe::ticks().wrapping_sub(start));
        }
        heap.dealloc(NonNull::new_unchecked(ptr), layout)
    }
}

/// 编译期静态预留的堆字节区（落在 .bss）。
static mut HEAP_SPACE: [u8; KERNEL_HEAP_SIZE] = [0; KERNEL_HEAP_SIZE];

/// Return the physical address of a live byte range wholly backed by the
/// statically reserved kernel heap.
///
/// Both supported targets map the kernel image/BSS through the linear
/// `KERNEL_ADDR_SPACE` window.  VirtIO may therefore DMA directly to heap-owned
/// request buffers instead of allocating and copying through page-sized bounce
/// buffers.  Callers must keep the allocation alive until the device has
/// returned the descriptor; this helper only proves addressability and does
/// not extend the allocation lifetime.
#[inline]
pub fn heap_buffer_phys_addr(ptr: *const u8, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }

    let start = ptr as usize;
    let end = start.checked_add(len)?;
    let heap_start = core::ptr::addr_of!(HEAP_SPACE) as *const u8 as usize;
    let heap_end = heap_start.checked_add(KERNEL_HEAP_SIZE)?;
    if start < heap_start || end > heap_end {
        return None;
    }

    // Both linker scripts define kernel VA as the linear-window base plus PA.
    // Subtraction states that invariant directly and fails closed if a future
    // layout puts the heap outside that window; masking would silently discard
    // any physical-address bit that overlaps a set bit in a changed prefix.
    start.checked_sub(Constant::KERNEL_ADDR_SPACE.start)
}

/// ★[O(1) buddy 合并] 配对位图(Knuth):每 (class, 伙伴对) 一位,dealloc 读一位即知伙伴
///   是否整块空闲 → 双向空闲链 O(1) 摘除合并,零扫描且合并绝不放弃。
///   容量推导:top_class=27 → map_base 对齐 2^28,跨度 ≤ 256MB+对齐富余 < 512MB;
///   Σ_{c=4}^{27} span/2^(c+1) bits < 2^25 bits = 4MiB(class 4=16B 项占一半,逐级减半)。
///   BSS 静态,启动即全零,与 256MB 堆区同生命周期。
// ★[buildstorm OOM·随堆扩容] 堆 256MB→1GB 后配对位图按比例放大:实测 1GB 需 67,597,618 位
//   ≈8.06MB,给 9MB 冗余。(4MB+64 只够 256MB 堆,boot 即 assert 崩。)
const MERGE_BITMAP_BYTES: usize = 9 * 1024 * 1024;
static mut MERGE_BITMAP: [u8; MERGE_BITMAP_BYTES] = [0; MERGE_BITMAP_BYTES];

/// 用静态堆区初始化全局 buddy 分配器，并打印堆地址范围。
pub fn init_heap() {
    unsafe {
        #[allow(static_mut_refs)]
        let heap_base = HEAP_SPACE.as_ptr() as usize;
        let mut heap = HEAP_INSTANCE.lock();
        // 必须先挂位图、后 add_to_heap(种子块入链需同步翻位,维持配对位不变量)。
        #[allow(static_mut_refs)]
        heap.set_merge_bitmap(
            MERGE_BITMAP.as_mut_ptr(),
            MERGE_BITMAP_BYTES,
            heap_base,
            heap_base + KERNEL_HEAP_SIZE,
            27,
        );
        heap.init(heap_base, KERNEL_HEAP_SIZE);
        drop(heap);
        log::info!(
            "[kernel] heap start {:#x}, end {:#x}",
            heap_base,
            heap_base + KERNEL_HEAP_SIZE
        );
    }
}

/// 自检：Box/Vec 分配出的对象应落在 .bss 内的堆区，且数值保持一致。
#[allow(unused)]
pub fn heap_test() {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    extern "C" {
        fn sbss();
        fn ebss();
    }
    let bss_range = sbss as usize..ebss as usize;

    // 单个 Box 分配验证
    let boxed = Box::new(5);
    assert_eq!(*boxed, 5);
    assert!(bss_range.contains(&(boxed.as_ref() as *const _ as usize)));
    drop(boxed);

    // 批量 Vec 分配验证
    let mut v: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < 500 {
        v.push(i);
        i += 1;
    }
    for (idx, val) in v.iter().take(500).enumerate() {
        assert_eq!(*val, idx);
    }
    assert!(bss_range.contains(&(v.as_ptr() as usize)));
    drop(v);

    println!("heap_test passed!");
}
