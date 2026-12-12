mod frame_allocator;
mod heap_allocator;

// ═══════════════════════════════════════════════════════════════════
// [perfdiag] 分配器探针的公共设施（feature `perfdiag`，正式版整段不存在）
// ═══════════════════════════════════════════════════════════════════
// 纪律（血泪教训）：分配路径是全内核最热的代码，探针**只**允许对本核独占
// 缓存行做「读—改—写」，绝不用 AMO、绝不碰任何跨核共享原子（历史上全局
// 原子计数把工作负载改变了 5 倍）。除此之外还要低频采样：绝大多数调用只
// 付一次每核 xorshift 的代价，真正写计数器/读时钟的只有命中的那 1/64。
#[cfg(feature = "perfdiag")]
pub(crate) mod probe {
    use core::sync::atomic::{AtomicU64, Ordering};

    use hal::board::MAX_PROCESSORS;
    use hal::instruction::{Instruction, InstructionHal};

    use crate::sync::CacheAligned;

    /// 采样站点下标：每站点一路独立的每核 xorshift 状态，互不串扰。
    pub const SITE_HEAP_ALLOC: usize = 0;
    pub const SITE_HEAP_FREE: usize = 1;
    pub const SITE_FRAME_POOL: usize = 2;
    pub const SITE_FRAME_ZERO: usize = 3;
    const SAMPLE_SITES: usize = 4;

    /// 采样周期掩码：命中率 1/64。凡走本采样器的计数/tick，
    /// **绝对值需乘 64** 才是真实量级，比例关系则原样成立。
    pub const SAMPLE_MASK: u64 = 63;

    /// 自旋/忙等站点 id。**号码不在这里分配**——唯一的分配表是
    /// `crate::diag::perf::spin_site`（一处定义 + 编译期唯一性校验），此处只做别名。
    pub const SPIN_FRAME_RESCUE: usize = crate::diag::perf::spin_site::FRAME_RESCUE;
    pub const SPIN_HEAP_LOCK: usize = crate::diag::perf::spin_site::HEAP_LOCK;
    pub const SPIN_FRAME_POOL_LOCK: usize = crate::diag::perf::spin_site::FRAME_POOL_LOCK;
    pub const SPIN_FRAME_ZERO: usize = crate::diag::perf::spin_site::FRAME_ZERO;

    static SAMPLE_STATE: [CacheAligned<[AtomicU64; SAMPLE_SITES]>; MAX_PROCESSORS] =
        [const { CacheAligned::new([const { AtomicU64::new(0) }; SAMPLE_SITES]) }; MAX_PROCESSORS];

    /// 每核 xorshift 采样：`mask + 1` 次调用里选中一次。
    ///
    /// 用伪随机而非「每 N 次」的计数器，是为了避免与分配序列本身的周期性
    /// 产生混叠（每 64 次固定采样会系统性偏向某一类 size class）。
    /// 早期 bring-up `tp` 越界时静默返回 false，不采样也不写任何状态。
    #[inline(always)]
    pub fn sample(site: usize, mask: u64) -> bool {
        let cpu = Instruction::get_tp();
        if cpu >= MAX_PROCESSORS {
            return false;
        }
        // 本核独占缓存行上的读—改—写，不是 AMO：写者永远只有本核。
        let slot = &(*SAMPLE_STATE[cpu])[site];
        let mut state = slot.load(Ordering::Relaxed);
        if state == 0 {
            state = 0x9e37_79b9_7f4a_7c15
                ^ ((cpu as u64) << 32)
                ^ (site as u64).wrapping_mul(0x6a09_e667_f3bc_c909);
        }
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        slot.store(state, Ordering::Relaxed);
        state & mask == 0
    }

    /// 平台单调 tick（与 perf 汇报器同源；热路径绝不做除法换算）。
    #[inline(always)]
    pub fn ticks() -> usize {
        crate::diag::perf::ticks()
    }
}

pub use frame_allocator::{
    emergency_frame_acquire, emergency_frame_release, init_emergency_dma, is_emergency_frame,
};
#[allow(unused)]
pub use frame_allocator::{
    frames_alloc, frames_alloc_clean, frames_dealloc, init_frame_allocator, FrameAllocator,
};
// ★[单核 OOM 治本] remaining_frames 单核也导出(reclaim 水位线用)。
// ★[sysinfo/meminfo] percpu_cache_total 两种编译均导出(非 SMP 为恒 0 stub);total_frames 只读总量。
pub use frame_allocator::remaining_frames;
pub use frame_allocator::{percpu_cache_total, total_frames};
// ★[perfdiag·内存去向] 匿名页(含僵尸持有分量)快照,供周期性 record_mem_snapshot 使用。
#[cfg(feature = "perfdiag")]
pub use frame_allocator::anon_frames_snapshot;
#[allow(unused)]
pub use heap_allocator::{handle_alloc_error, heap_buffer_phys_addr, init_heap, HeapAllocator};
// ★[PROBE] 堆持仓探针导出
pub use heap_allocator::heap_stats;

/// 向上取整到不小于 x 的最小 2 的幂（32 位指针目标）。
#[cfg(target_pointer_width = "32")]
pub const fn next_power_of_two(x: usize) -> usize {
    if x == 0 {
        return 1;
    }
    let mut v = x - 1;
    let mut shift = 1;
    // 依次把最高有效位向低位铺满：1,2,4,8,16 位
    while shift < usize::BITS as usize {
        v |= v >> shift;
        shift <<= 1;
    }
    v + 1
}

/// 向上取整到不小于 x 的最小 2 的幂（64 位指针目标）。
#[cfg(target_pointer_width = "64")]
pub const fn next_power_of_two(x: usize) -> usize {
    if x == 0 {
        return 1;
    }
    let mut v = x - 1;
    let mut shift = 1;
    // 依次把最高有效位向低位铺满：1,2,4,8,16,32 位
    while shift < usize::BITS as usize {
        v |= v >> shift;
        shift <<= 1;
    }
    v + 1
}

/// 整数 log2：返回 x 最高有效位的位序（x 须为非零）。
pub fn log2(x: usize) -> usize {
    let total_bits = size_of::<usize>() * 8;
    total_bits - 1 - x.leading_zeros() as usize
}
