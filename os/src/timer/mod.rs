//! 定时器相关功能（经 hal 抽象，RISC-V64 与 LoongArch64 共用）

/// 定时器相关的 FFI 类型
pub mod ffi;
/// 任务及内核函数的时间记录器
pub mod recoder;
use hal::timer::{Timer, TimerHal};
pub mod clock;
/// 带时限的任务包装
pub mod timed_task;
/// 定时器核心结构
pub mod timer;
use core::time::Duration;

#[cfg(feature = "cagentdiag")]
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(feature = "cagentdiag")]
use hal::instruction::InstructionHal;

#[cfg(feature = "cagentdiag")]
static CAGENT_DEADLINE_TICKS: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "cagentdiag")]
static CAGENT_WATCHDOG_FIRED: AtomicBool = AtomicBool::new(false);

/// 题一专项取证的中断级硬看门狗。
///
/// 它刻意不使用 `ksleep`、waker 或执行器：这些环节正是 LA 卡死的待查对象。
/// 任意核心只要仍能收到 timer IRQ，就能在 180 秒时关机。若所有核心同时关闭
/// 中断并硬锁，软件内核本身已无执行机会，只能依赖宿主侧 QEMU 超时。
#[cfg(feature = "cagentdiag")]
#[inline]
fn cagent_watchdog_tick() {
    const DEADLINE_SECS: usize = 180;
    let now = Timer::read();
    let deadline = CAGENT_DEADLINE_TICKS.load(Ordering::Relaxed);
    let deadline = if deadline == 0 {
        let candidate = now.saturating_add(Timer::get_timer_freq().saturating_mul(DEADLINE_SECS));
        match CAGENT_DEADLINE_TICKS.compare_exchange(
            0,
            candidate,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => candidate,
            Err(installed) => installed,
        }
    } else {
        deadline
    };
    if now >= deadline
        && CAGENT_WATCHDOG_FIRED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        crate::diag::cagent::dump_tracked_tasks();
        #[cfg(target_arch = "loongarch64")]
        crate::smp::tlb::cagentdiag_dump_state();
        #[cfg(feature = "smp")]
        hal::console::console_set_async(false);
        crate::println!("[CDIAG] hard-timeout elapsed=180s");
        unsafe { hal::instruction::Instruction::shutdown(false) };
    }
}

/// 定时器节拍频率（Hz）。抢占构建必须与 config 中的唯一真源保持一致。
#[cfg(not(feature = "smp"))]
const TICKS_PER_SEC: usize = 100;
#[cfg(feature = "smp")]
const TICKS_PER_SEC: usize = crate::config::PREEMPT_TICK_HZ;

const _: () = assert!(USEC_PER_SEC % TICKS_PER_SEC == 0);

const MSEC_PER_SEC: usize = 1_000;
const USEC_PER_SEC: usize = 1_000_000;
const NSEC_PER_SEC: usize = 1_000_000_000;

/// 读取当前裸时钟计数
pub fn get_current_time() -> usize {
    Timer::read()
}

/// 以秒为单位返回当前时间
pub fn get_current_time_sec() -> usize {
    let ticks = Timer::read();
    match Timer::get_timer_freq() {
        10_000_000 => ticks / 10_000_000,
        100_000_000 => ticks / 100_000_000,
        hz => ticks / hz,
    }
}

/// 返回当前 Unix 墙钟时间。
///
/// 文件系统时间戳不能使用 [`get_current_time_sec`]：后者是自启动以来的
/// 单调秒，写进 inode 会落在 1970 年附近，使 Cargo/make 把刚生成的空文件
/// 判为陈旧。这里与 `clock_gettime(CLOCK_REALTIME)` 共用同一偏移真源。
#[inline]
pub fn get_current_realtime() -> ffi::TimeSpec {
    let elapsed = get_current_time_duration();
    (clock::clock_deviation(clock::CLOCK_REALTIME) + elapsed).into()
}

/// 以毫秒为单位返回当前时间
pub fn get_current_time_ms() -> usize {
    let ticks = Timer::read();
    let hz = Timer::get_timer_freq();
    match hz {
        10_000_000 => ticks / 10_000,
        100_000_000 => ticks / 100_000,
        _ if hz % MSEC_PER_SEC == 0 => ticks / (hz / MSEC_PER_SEC),
        _ => ((ticks as u128 * MSEC_PER_SEC as u128) / hz as u128) as usize,
    }
}

/// 以微秒为单位返回当前时间
pub fn get_current_time_us() -> usize {
    let ticks = Timer::read();
    let hz = Timer::get_timer_freq();
    match hz {
        10_000_000 => ticks / 10,
        100_000_000 => ticks / 100,
        _ if hz % USEC_PER_SEC == 0 => ticks / (hz / USEC_PER_SEC),
        _ => ((ticks as u128 * USEC_PER_SEC as u128) / hz as u128) as usize,
    }
}
/// 以纳秒为单位返回当前时间
pub fn get_current_time_ns() -> usize {
    let ticks = Timer::read();
    let hz = Timer::get_timer_freq();
    match hz {
        10_000_000 => ticks.wrapping_mul(100),
        100_000_000 => ticks.wrapping_mul(10),
        _ if NSEC_PER_SEC % hz == 0 => ticks.wrapping_mul(NSEC_PER_SEC / hz),
        _ => ((ticks as u128 * NSEC_PER_SEC as u128) / hz as u128) as usize,
    }
}

/// 以 Duration 形式返回当前时间
pub fn get_current_time_duration() -> Duration {
    let ticks = Timer::read() as u64;
    let hz = Timer::get_timer_freq() as u64;
    // RV QEMU 的 10MHz 与 LA QEMU/常见机器的整数 MHz 频率都整除 1GHz。
    // 对这些主路径直接做 u64 乘法；旧式 u128 乘除会在无标准库内核中落到
    // 软除法 helper，而本函数又处在每次 trap/switch/timer 的热路径，TCG 下代价极高。
    // 非整除频率保留原精确公式，故不牺牲任意 LA 硬件频率的正确性。
    let (whole_secs, frac_nanos) = match hz {
        // 官方 RV/LA QEMU 的固定频率：显式常量除法让编译器用 reciprocal
        // 乘法替代运行时 div，LA 的 hz 虽由 CPUID 探测也能走此快路。
        10_000_000 => (ticks / 10_000_000, ((ticks % 10_000_000) * 100) as u32),
        100_000_000 => (ticks / 100_000_000, ((ticks % 100_000_000) * 10) as u32),
        _ => {
            let secs = ticks / hz;
            let rem = ticks % hz;
            let nanos = if NSEC_PER_SEC as u64 % hz == 0 {
                (rem * (NSEC_PER_SEC as u64 / hz)) as u32
            } else {
                ((rem as u128 * NSEC_PER_SEC as u128) / hz as u128) as u32
            };
            (secs, nanos)
        }
    };
    Duration::new(whole_secs, frac_nanos)
}

/// [perfdiag] 一个抢占节拍折算多少原始时钟 tick。探针用它把「N 个节拍」换算成
/// 与 `perf::ticks()` / `[PX] idle dur=` 同单位的时长，好让两份数据能交叉验算。
/// 只在低频聚合处调用（每核 ~6 次/秒），不在任何热路径上。
#[cfg(all(feature = "perfdiag", feature = "smp"))]
pub fn clock_ticks_per_preempt_tick() -> usize {
    Timer::get_timer_freq() / TICKS_PER_SEC
}

/// 安排下一次定时器中断
pub fn set_next_trigger() {
    Timer::set_timer(get_current_time() + Timer::get_timer_freq() / TICKS_PER_SEC);
}

/// 应答本次 timer IRQ，并按架构需要重装下一拍。
/// RV 是 one-shot，必须提交新 deadline；LA 是 periodic，只需清中断状态。
pub fn acknowledge_timer_tick() {
    #[cfg(target_arch = "riscv64")]
    Timer::acknowledge_timer(get_current_time() + Timer::get_timer_freq() / TICKS_PER_SEC);
    #[cfg(target_arch = "loongarch64")]
    {
        // LA TCFG 运行在 periodic 模式，HAL 只清 TICLR 且完全忽略 next_timer。
        // 旧公共调用仍会为了构造这个无用参数每拍额外 rdtime + 频率读取 + 除法。
        Timer::acknowledge_timer(0);
    }
}

/// SMP 抢占：把当前处理器的剩余时间片扣减「一个节拍折算的微秒数」。
/// 触发器与 `check_preempt/decr_timeslice/need_resched` 都由 `smp` feature 控制；
/// busy-loop 用户任务到期后会在安全点强制让出。
#[cfg(feature = "smp")]
pub fn preempt_tick() {
    #[cfg(feature = "cagentdiag")]
    cagent_watchdog_tick();
    // ═══ [perfdiag] runq 快照探针的**唯一**采样入口 ═════════════════════════
    // 为什么挂在这里、而且必须是**函数第一行**：
    //   ① `preempt_tick` 是 100Hz 的每核节拍，两个调用点覆盖了全部时刻——
    //      `trap/mod.rs` 的 user_trap_handler（用户上下文，全局中断已开启）与
    //      kernel_trap_handler（内核上下文）。
    //   ② **空闲核走的是 kernel_trap_handler 那一条**（已查证，结论见下），而
    //      本函数下面第一件事就是 `if !processor.has_current() { return; }`——
    //      空闲核恰恰没有 current task。探针若放在那句之后，就会把所有空闲核
    //      整体跳过，重蹈旧版「只在跑用户任务时才采样」的覆辙。故必须在其前。
    //
    // ── 空闲核走哪条 trap 路径：查证 ──────────────────────────────────
    //   · 空闲核在 `executor::run_until_shutdown` 的排水循环之后执行 `wait_for_interrupt()`，
    //     这是内核态代码。RV 的 stvec 路由到 `__trap_from_kernel`；LA 的固定统一
    //     EENTRY 通过 PRMD.PPLV=0 路由到同一内核陷入语义，故都走 kernel_trap_handler。
    //   · WFI 期间全局中断已开启（`run_until_shutdown` 进循环前 `enable_interrupt()`），所以时钟中断
    //     确实会被**取到**而不是仅仅把 WFI 唤醒。
    //   · 该路径 `kernel_trap_handler::TrapType::Timer` 分支里有
    //     `acknowledge_timer_tick()`，空闲核每拍都会重装 deadline ⇒ 空闲核的
    //     100Hz 节拍持续不断，不会因为没活干而停摆。
    //   · 反证（实测）：同一分支里的 `perf::on_timer_tick(true, epc)` 正是产出
    //     「25.8% 的核 PC 采样落在 idle/WFI」那份数据的地方——空闲核的时钟中断
    //     若不走这条路，那 25.8% 根本采不出来。
    //   ⇒ 两条路径共用本函数，探针放在这里对忙核与空闲核**一视同仁**。
    #[cfg(all(feature = "perfdiag", feature = "smp"))]
    crate::processor::processor::runq_probe::on_tick();
    let processor = crate::processor::processor::current_processor();
    #[cfg(target_arch = "loongarch64")]
    if processor.id() == 0 {
        crate::drivers::block::kick_block_engines_if_work();
    }
    // 内核 future 与 idle/WFI 没有可被用户时间片抢占的 current task。旧路径仍会在每个
    // tick 对已经为 0 的 timeslice 做原子 RMW 并重复置 need_resched，形成纯调度税。
    if !processor.has_current() {
        return;
    }
    let tick_us = (USEC_PER_SEC / TICKS_PER_SEC) as u64;
    let _ = processor.decr_timeslice(tick_us);
}

#[cfg(not(feature = "smp"))]
/// 非 SMP 构建下的空实现
#[inline(always)]
pub fn preempt_tick() {}
