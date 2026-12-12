//! RyOS 内核全局常量(块大小、页大小、抢占调度节拍、内存布局等)
pub const BLOCK_SIZE: usize = 512;

pub const PAGE_SIZE: usize = 4096;

// ── Preemptive scheduling constants ──
/// Preempt timer tick frequency (Hz).
/// 8 核 QEMU 下 1kHz 会产生每秒 8000 次 timer trap；即使大部分 vCPU 空闲，
/// TCG 也会被周期性拉出 WFI。生产构建使用 Linux 常见的 100Hz 粒度：
/// 全机仅 800 timer trap/s，比旧 250Hz 再降 60%。跨核任务/设备唤醒已由
/// Resched IPI 和 idle kick 提供事件门铃，不依赖短 tick；软件超时只会
/// 延后不超过 10ms，不会提前触发。
// any(preempt, smp)：task 多核设计下抢占常驻；smp 关时退化为 preempt 条件，单核字节不变。
#[cfg(feature = "smp")]
pub const PREEMPT_TICK_HZ: usize = if cfg!(feature = "smp") { 100 } else { 1_000 };

/// Default timeslice in microseconds.
/// ★[iozone Min=0 验证] 原值 单核100ms/多核10ms 过大:缓存命中快 IO(读1MB<1ms)远小于时间片→
///   抢占永不触发→worker 一口气霸占 CPU 做完自己全部 IO、并发测量窗口内其他 worker 一次没轮到→
///   Min xfer=0。SMP 时间片与 100Hz tick 对齐为 10ms：饱和 rustc 负载
/// 每拍最多轮转一次，从而减少 60% 的页表/SUM/调度切换税；I/O 唤醒
/// 仍经 IPI/work-steal 快速响应，不需等满时间片。
#[cfg(feature = "smp")]
// ★[减地址空间切换] SMP 时间片 10ms → 30ms(3 个 100Hz tick)。每次跨 mm 切换都要写 satp,
//   在 QEMU 下等于清空整张软 TLB + TB 跳转缓存,代价由之后用户态访存走慢路重填来付。实测
//   satp 写 39 万次 ≈ 每核每 tick 一次,正是"每个时间片换一个进程"的形状;时间片拉长 3 倍
//   直接把这类切换按比例砍掉。BuildStorm 是批处理负载,拉长时间片不损失交互性;阻塞型任务
//   (I/O、futex)照常在阻塞点主动让出,不受时间片影响。
pub const PREEMPT_TIMESLICE_US: u64 = if cfg!(feature = "smp") { 30_000 } else { 1_000 };

/// Maximum spins before yielding in wait_unlock (used by FlexGuard in Phase 2)
pub const SPIN_LIMIT: usize = 1000;

/// 自旋退避阈值。只有支持自旋优化的锁类型会读取它；单核普通锁在
/// `supports_spin_optimization() == false` 时保持纯 spin_loop。
pub const SPIN_BACKOFF: usize = 40;
