// ★[借鉴·Chronix] 下 21 行沿用自 Chronix:os/src/timer/timer.rs
use core::{
    cmp::Reverse,
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
    time::Duration,
};
extern crate alloc;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BinaryHeap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use async_trait::async_trait;
use downcast_rs::DowncastSync;

use super::{ffi::TimeVal, get_current_time_duration};
use crate::sync::cache_aligned::CacheAligned;
use crate::{
    fs::{
        vfs::{file::PollEvents, File, FileShared},
        OpenFlags,
    },
    processor::processor::current_processor,
    signal::{
        msg_queue::{Sigevent, SIGEV_NONE, SIGEV_SIGNAL, SIGEV_THREAD_ID},
        SigInfo, SIGALRM, SIGPROF, SIGVTALRM,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::{SysError, SysResult},
    task::{manager::TASK_MANAGER, task::TaskBlock},
    timer::{
        ffi::TimeSpec,
        timed_task::{PendingFut, TimedTaskFut},
    },
};
use hal::board::MAX_PROCESSORS;
use spin::Mutex;
/// 抽象出定时器触发时所要执行动作的 trait。
/// 实现方需各自给出 callback，定时器一旦到点便会调用它。
pub trait TimerEvent: Send + Sync {
    /// 定时器触发瞬间运行的回调。
    /// 调用会取走事件本身的数据，并可能给出一个后继定时器。
    ///
    /// # 返回值
    /// 若返回 Some(Timer)，则用其安排下一轮触发。
    fn callback(self: Box<Self>) -> Option<Timer>;
}

/// 把到期时刻和到期所需事件数据捆在一起的定时器结构。
/// 既记录何时触发，也保存触发时处理事件要用的数据。
pub struct Timer {
    /// 计划触发的那一时刻，也就是定时器的到期时间。
    pub expire: Duration,

    /// 经装箱的 TimerEvent trait 对象，
    /// 借此让各种事件类型都能搭载在定时器之上。
    pub data: Box<dyn TimerEvent>,
}

impl Timer {
    /// 创建一个 Timer
    pub fn new(expire: Duration, data: Box<dyn TimerEvent>) -> Self {
        Self { expire, data }
    }

    /// 创建一个触发时去唤醒指定 Waker 的 Timer
    pub fn new_waker_timer(expire: Duration, wake_handle: Waker) -> Self {
        // 一个仅持有 Waker 的最小事件：到点即唤醒，无后继定时器。
        struct WakerData {
            wake: Waker,
            #[cfg(feature = "cagentdiag")]
            tid: usize,
        }
        impl TimerEvent for WakerData {
            fn callback(self: Box<Self>) -> Option<Timer> {
                #[cfg(feature = "cagentdiag")]
                let tid = self.tid;
                #[cfg(feature = "cagentdiag")]
                crate::diag::cagent::timer_chain_waker_begin(tid);
                self.wake.wake();
                #[cfg(feature = "cagentdiag")]
                crate::diag::cagent::timer_chain_waker_end(tid);
                None
            }
        }
        Self::new(
            expire,
            Box::new(WakerData {
                wake: wake_handle,
                #[cfg(feature = "cagentdiag")]
                tid: crate::diag::cagent::current_tid(),
            }),
        )
    }

    /// 创建带代数校验的唤醒定时器。
    ///
    /// 事件源可能在 deadline 前先把任务唤醒；任务重挂下一次 timer 时会推进
    /// `generation`。旧 timer 到期后只被堆弹出，不再唤醒任务，避免“旧 timer
    /// 唤醒 -> 重挂 timer”形成永久反馈链。
    pub fn new_guarded_waker_timer(
        expire: Duration,
        wake_handle: Waker,
        generation: Arc<AtomicU64>,
        expected: u64,
    ) -> Self {
        struct GuardedWakerData {
            wake_handle: Waker,
            generation: Arc<AtomicU64>,
            expected: u64,
        }

        impl TimerEvent for GuardedWakerData {
            fn callback(self: Box<Self>) -> Option<Timer> {
                if self.generation.load(Ordering::Acquire) == self.expected {
                    self.wake_handle.wake();
                }
                None
            }
        }

        Self::new(
            expire,
            Box::new(GuardedWakerData {
                wake_handle,
                generation,
                expected,
            }),
        )
    }

    fn callback(self) -> Option<Timer> {
        self.data.callback()
    }
}

// 定时器之间的比较一律以到期时刻 `expire` 为准。
impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        self.expire == other.expire
    }
}

impl Eq for Timer {}

impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timer {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.expire.cmp(&other.expire)
    }
}

/// `TimerWheelMgr` 是定时器的管理者（每核一个实例，管理注册到本核的定时器）。
/// 内部以线程安全的自旋锁包住一个优先队列（二叉堆）来保存定时器；
/// 借助 `Reverse` 把每个定时器的到期时间反向，使本是最大堆的结构变为最小堆，
/// 这样堆顶永远是离到期最近的那一个定时器。
pub struct TimerWheelMgr {
    /// 承载本核定时器的优先队列，外层加自旋锁保障并发安全；
    /// 每个元素套上 `Reverse` 以达成最小堆效果。
    heap: SpinNoIrqLock<BinaryHeap<Reverse<Timer>>>,
    /// 空堆快路径。其置/清均与 heap 锁临界区配对，避免新增 timer 被错误覆盖。
    has_pending: AtomicBool,
}

impl TimerWheelMgr {
    const fn new() -> Self {
        Self {
            heap: SpinNoIrqLock::new(BinaryHeap::new()),
            has_pending: AtomicBool::new(false),
        }
    }
    /// 把一个定时器注册进本核堆
    pub fn add_timer(&self, entry: Timer) {
        #[cfg(feature = "cagentdiag")]
        let expire = entry.expire;
        let mut heap = self.heap.lock();
        heap.push(Reverse(entry));
        self.has_pending.store(true, Ordering::Release);
        #[cfg(feature = "cagentdiag")]
        let depth = heap.len();
        #[cfg(feature = "cagentdiag")]
        {
            drop(heap);
            crate::diag::cagent::timer_chain_add(expire, depth);
        }
    }
    /// 遍历并激发全部已经到点的定时器。
    ///
    /// ★ 多核优化：仅一次加锁就把所有到期项整体倒入本地向量，随即解锁再依次执行回调，
    ///   摒弃旧做法那种"弹一项就重新抢一次堆锁"的频繁加解锁（把临界区压到最短，减轻每-tick
    ///   各核在这把全局堆锁上的排队等待）。回调可能产出要再次注册的定时器，集中收齐后一并压回。
    pub fn check(&self) {
        let has_pending = self.has_pending.load(Ordering::Acquire);
        #[cfg(feature = "cagentdiag")]
        let diag_now = get_current_time_duration();
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::timer_chain_check(diag_now, has_pending);
        if !has_pending {
            // `has_pending=false ⇒ heap empty` 是 timer wheel 的核心不变量。
            // 首次无锁读取和取得 heap 锁之间可能恰好有 add_timer 完成，因此必须
            // 在锁内二次 Acquire；只有此刻标志仍为 false 才能据此判定不变量。
            // 只在精准取证构建中核验，一旦破坏立即保留首现场。
            #[cfg(feature = "cagentdiag")]
            {
                let heap = self.heap.lock();
                if !self.has_pending.load(Ordering::Acquire) {
                    assert!(
                        heap.is_empty(),
                        "[CDIAG invariant] timer heap nonempty while has_pending=false"
                    );
                }
            }
            return;
        }
        #[cfg(feature = "cagentdiag")]
        let current = diag_now;
        #[cfg(not(feature = "cagentdiag"))]
        let current = get_current_time_duration();
        let mut fired = Vec::new();
        {
            // 第一段临界区：一次加锁，按堆序把所有"堆顶已到期"的项整体弹出收集；
            // 一旦堆顶尚未到期，后续必然都晚于它，立即收尾。
            let mut heap = self.heap.lock();
            loop {
                match heap.peek() {
                    Some(head) if current >= head.0.expire => {
                        fired.push(heap.pop().unwrap().0);
                    }
                    _ => break,
                }
            }
            if heap.is_empty() {
                // 必须在持 heap 锁时清零；并发 add_timer 随后拿锁并重新置位。
                self.has_pending.store(false, Ordering::Release);
            }
        }
        if fired.is_empty() {
            return;
        }
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::timer_chain_due(fired.len());
        // 定时器过冲只在显式 diag 取证构建累计。
        #[cfg(feature = "diag")]
        for t in fired.iter() {
            let over = current.saturating_sub(t.expire).as_micros() as usize;
            crate::diag::wide::record_timer_overshoot(over);
        }
        // 锁外按弹出次序(最早到期优先)逐个执行回调，收齐需续期的后继定时器。
        let pending_back: Vec<Reverse<Timer>> = fired
            .into_iter()
            .filter_map(|one| one.callback())
            .map(Reverse)
            .collect();
        if !pending_back.is_empty() {
            // 第二段临界区：再次加锁，把全部后继定时器一并压回本核堆。
            let mut heap = self.heap.lock();
            heap.extend(pending_back);
            self.has_pending.store(true, Ordering::Release);
        }
    }
}

// ═══════════════════════════════════════════════════════════════════
// ★ 多核优化：全局单一定时器堆 → per-CPU 堆。
//   原 `TIMER_MANAGER: Lazy<TimerWheelMgr>` 是一把全局堆锁，所有核每 tick(user/kernel 两个
//   Timer trap 分支)都抢它做 check，6 处 add_timer 也串行其上。现按核拆分：每核一个 TimerWheelMgr
//   堆，add_timer 入"注册核"的堆、check 只扫本核堆。正确性无关落核——到期回调走 waker.wake()，
//   executor 调度闭包按【任务亲和核】投递 runnable 并对非本核发 Resched IPI，故"在哪个核 check"
//   与"任务最终在哪核被唤醒/跑"已解耦(waker/RealITimer/PosixTimer/TimerFd 回调均不依赖特定核)。
//   各核只碰自己那把堆锁 → 无跨核争用、无新锁序、无需跨核迁移/定向投递、无需 boot init
//   (const 数组，timer 中断在 main.rs enable 后才 check，届时已就绪)。CacheAligned 消除伪共享。
// ═══════════════════════════════════════════════════════════════════
static TIMER_WHEELS: [CacheAligned<TimerWheelMgr>; MAX_PROCESSORS] =
    [const { CacheAligned::new(TimerWheelMgr::new()) }; MAX_PROCESSORS];

/// 全局定时器入口代理(零大小)：保留 `TIMER_MANAGER.add_timer()/.check()` 调用形态，
/// 内部按当前核路由到本核 TimerWheelMgr，调用点零改动。
pub struct GlobalTimerHook;

/// 进程内通用的定时器入口；内核各处以 `TIMER_MANAGER.xxx()` 取用(按当前核路由)。
pub static TIMER_MANAGER: GlobalTimerHook = GlobalTimerHook;

impl GlobalTimerHook {
    /// 取当前核的本地定时器堆。
    #[inline]
    fn local(&self) -> &'static TimerWheelMgr {
        &TIMER_WHEELS[current_processor().id()]
    }
    /// 把定时器注册到当前核的本地堆。
    #[inline]
    pub fn add_timer(&self, entry: Timer) {
        self.local().add_timer(entry);
    }
    /// 激发当前核已到点的定时器。
    #[inline]
    pub fn check(&self) {
        self.local().check();
    }
}

/// 下面是与 Linux 定时器对应的结构：ITimer 即 Linux 在 setitimer/getitimer
/// 系统调用里所用的间隔定时器，Linux 一共定义了三种这类定时器。
#[derive(Debug)]
pub struct ITimer {
    /// 重复触发的间隔，即相邻两次触发之间的时长
    pub interval: Duration,
    /// 紧接着的那次到期发生在何时
    pub next_expire: Duration,
    /// 该定时器的标识号
    pub id: usize,
}

impl ITimer {
    /// 各字段全为零的 itimer
    pub const ZERO: Self = Self {
        interval: Duration::ZERO,
        next_expire: Duration::ZERO,
        id: 0,
    };
}

static TIMER_ID_ALLOCATOR: AtomicUsize = AtomicUsize::new(1);

/// 给 itimer 分发一个全新且不重复的标识号
pub fn alloc_timer_id() -> usize {
    TIMER_ID_ALLOCATOR.fetch_add(1, Ordering::Relaxed)
}

/// 与 itimer 间隔定时器机制相对应、暴露给用户态使用的结构。
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct ITimerVal {
    /// 周期性触发的间隔
    pub it_interval: TimeVal,
    /// 离下次触发还剩多久
    pub it_value: TimeVal,
}

impl ITimerVal {
    /// 全为零值的 ITimerVal 常量
    pub const ZERO: Self = Self {
        it_interval: TimeVal::ZERO,
        it_value: TimeVal::ZERO,
    };
    /// 检查字段取值是否处于合法范围
    // ★[借鉴·Chronix] 下 19 行沿用自 Chronix:os/src/timer/timer.rs
    pub fn is_valid(&self) -> bool {
        (self.it_interval.sec as isize) >= 0
            && (self.it_interval.usec as isize) >= 0
            && self.it_interval.usec < 1_000_000
            && (self.it_value.sec as isize) >= 0
            && (self.it_value.usec as isize) >= 0
            && self.it_value.usec < 1_000_000
    }
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct ITimerSpec {
    pub it_interval: TimeSpec,
    pub it_value: TimeSpec,
}

impl ITimerSpec {
    pub fn is_valid(&self) -> bool {
        self.it_interval.is_valid() && self.it_value.is_valid()
    }
}

#[derive(Default, Debug)]
/// 以挂钟真实时间为基准的定时器：不管任务此刻是否在执行都照常累计，
/// 一旦到点就用 SIGALRM 信号去通知。
pub struct RealITimer {
    /// 指向所属任务控制块的弱引用
    pub task: Weak<TaskBlock>,
    /// 该定时器的标识号
    pub id: usize,
}

impl TimerEvent for RealITimer {
    fn callback(self: Box<Self>) -> Option<Timer> {
        // 任务可能已经退出；弱引用升级失败时直接放弃。
        let holder = self.task.upgrade()?;
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[ITIMER_TRACE CALLBACK] tid={} pid={} id={} now_us={}",
            holder.tid(),
            holder.pid(),
            self.id,
            get_current_time_duration().as_micros(),
        );
        holder.with_mut_itimers(|itimer_arr| {
            // RealITimer 固定占据 itimer 数组的第 0 槽。
            let real_slot = &mut itimer_arr[0];
            // itimer 已被重设/取消(本回调被旧定时器超期触发)——正常竞态, 非错误
            match real_slot.id == self.id {
                true => {}
                false => {
                    #[cfg(feature = "field_trace")]
                    crate::println!(
                        "[ITIMER_TRACE STALE] tid={} pid={} callback_id={} slot_id={}",
                        holder.tid(),
                        holder.pid(),
                        self.id,
                        real_slot.id,
                    );
                    log::debug!("[RealITimer] stale callback (slot id changed), skip");
                    return None;
                }
            }
            #[cfg(feature = "field_trace")]
            crate::println!(
                "[ITIMER_TRACE FIRE] tid={} pid={} id={} interval_us={}",
                holder.tid(),
                holder.pid(),
                self.id,
                real_slot.interval.as_micros(),
            );
            holder.recv_sigs_process_level(SigInfo {
                si_signo: SIGALRM,
                si_code: SigInfo::KERNEL,
                si_pid: None,
                ..SigInfo::default()
            });
            // interval 为零代表一次性定时器，触发后不再续期。
            let gap = real_slot.interval;
            match gap.is_zero() {
                true => None,
                false => {
                    let next_at = get_current_time_duration() + gap;
                    real_slot.next_expire = next_at;
                    Some(Timer::new(next_at, self))
                }
            }
        })
    }
}

/// Settle ITIMER_VIRTUAL and ITIMER_PROF after a task consumed a CPU slice.
/// The timers are process-wide, so the clock is the sum over the thread group
/// and the shared itimer array serializes concurrent switch-outs on SMP.
pub fn check_cpu_itimers(task: &Arc<TaskBlock>) {
    let user_now = task.process_user_time();
    let prof_now = task.process_cpu_time();
    let mut signals = [false; 2];
    task.with_mut_itimers(|slots| {
        for (index, now) in [(1usize, user_now), (2usize, prof_now)] {
            let slot = &mut slots[index];
            if slot.next_expire.is_zero() || now < slot.next_expire {
                continue;
            }
            signals[index - 1] = true;
            if slot.interval.is_zero() {
                slot.next_expire = Duration::ZERO;
                continue;
            }
            // Standard signals coalesce, but the next deadline must still
            // account for every elapsed period instead of drifting to now.
            // Compute the skipped periods in O(1): a microsecond interval may
            // otherwise turn one delayed task into millions of kernel loops.
            let deadline_ns = slot.next_expire.as_nanos();
            let interval_ns = slot.interval.as_nanos();
            let elapsed_ns = now.as_nanos().saturating_sub(deadline_ns);
            let periods = elapsed_ns / interval_ns + 1;
            let next_ns = deadline_ns
                .checked_add(periods.saturating_mul(interval_ns))
                .filter(|next| *next / 1_000_000_000 <= u64::MAX as u128);
            slot.next_expire = next_ns.map_or(Duration::ZERO, |next| {
                Duration::new((next / 1_000_000_000) as u64, (next % 1_000_000_000) as u32)
            });
        }
    });
    for (pending, signo) in [(signals[0], SIGVTALRM), (signals[1], SIGPROF)] {
        if pending {
            task.recv_sigs_process_level(SigInfo {
                si_signo: signo,
                si_code: SigInfo::KERNEL,
                si_pid: None,
                ..SigInfo::default()
            });
        }
    }
}

/// Linux's timer syscalls expose `kernel_timer_t`, which is a signed 32-bit
/// integer even when libc's public `timer_t` is pointer-sized.  Keep this ABI
/// type distinct from the kernel's native-width table key so user pointers are
/// validated and written with the exact width expected by glibc/musl.
pub type KernelTimerId = i32;
pub type TimerId = usize;
const _: () = assert!(core::mem::size_of::<KernelTimerId>() == 4);

/// Process-wide POSIX timer namespace.  Linux timer IDs belong to a thread
/// group: CLONE_THREAD members share this registry, while fork starts with an
/// empty namespace.  `epoch` lets exec reuse IDs from zero without allowing an
/// already queued callback from the old image to match a new timer.
pub struct PosixTimerRegistry {
    timers: BTreeMap<TimerId, PosixTimer>,
    next_id: TimerId,
    epoch: u64,
}

impl PosixTimerRegistry {
    pub fn new() -> Self {
        Self {
            timers: BTreeMap::new(),
            next_id: 0,
            epoch: 1,
        }
    }

    /// Allocate one Linux `kernel_timer_t` value.  IDs are not reused before
    /// exec, so timer_delete cannot make an old callback ABA-match a new timer.
    pub fn allocate_id(&mut self) -> Option<TimerId> {
        if self.next_id > KernelTimerId::MAX as TimerId {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        Some(id)
    }

    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    pub fn get(&self, id: &TimerId) -> Option<&PosixTimer> {
        self.timers.get(id)
    }

    #[inline]
    pub fn get_mut(&mut self, id: &TimerId) -> Option<&mut PosixTimer> {
        self.timers.get_mut(id)
    }

    #[inline]
    pub fn insert(&mut self, id: TimerId, timer: PosixTimer) -> Option<PosixTimer> {
        self.timers.insert(id, timer)
    }

    #[inline]
    pub fn remove(&mut self, id: &TimerId) -> Option<PosixTimer> {
        self.timers.remove(id)
    }

    /// POSIX timers do not survive exec or final process exit.  Advance the
    /// process epoch before IDs are reused so detached TimerManager callbacks
    /// are rejected even if both timer_id and interval_id happen to match.
    pub fn invalidate_all(&mut self) {
        self.timers.clear();
        self.next_id = 0;
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
        }
    }
}

pub struct PosixTimer {
    /// Process leader/owner rather than the creating thread.  Non-leader exit
    /// must not cancel a process timer; the leader is kept alive by every TCB
    /// in the thread group and owns the shared registry.
    pub task: Weak<TaskBlock>,
    /// Internal table key.  This must not be encoded in `sigev_value`: that
    /// union belongs to userspace and must be delivered unchanged.
    pub timer_id: TimerId,
    /// Registry generation captured when this timer was created.
    pub registry_epoch: u64,
    /// Clock selected by timer_create; deadlines are stored in the internal
    /// monotonic hardware time domain after timer_settime conversion.
    pub clock_id: usize,
    pub sigevent: Sigevent,
    pub interval: Duration,
    pub next_expire: Duration,
    /// 用来辨别该定时器有没有被重新设置过的版本标记
    pub interval_id: TimerId,
    /// 上一回派发信号时所统计的 overrun 数目
    pub last_overrun: usize,
}

impl TimerEvent for PosixTimer {
    fn callback(mut self: Box<Self>) -> Option<Timer> {
        // 宿主任务还在才有处理意义，否则放弃本次回调。
        let holder = self.task.upgrade()?;

        let mut registry = holder.posix_timers.lock();

        // exec clears the table and resets its ID allocator.  The epoch check
        // must precede lookup because the new image may already have reused the
        // same numerical timer_id and interval_id.
        if registry.epoch() != self.registry_epoch {
            return None;
        }

        // 此定时器有可能在更早时候就已经被删掉
        let record = registry.get_mut(&self.timer_id)?;

        // 版本标记不一致，意味着这是一个失效的陈旧回调，直接丢弃
        if record.interval_id != self.interval_id {
            return None;
        }

        let current = get_current_time_duration();

        // 正常情况下未到期不应被回调；尚未到点就保守地直接返回。
        if current < self.next_expire {
            return None;
        }

        // 是否周期型，由 interval 是否为正决定。
        let periodic = self.interval > Duration::ZERO;
        // 周期型：算出漏过的整周期数后整体前推到期点并得到 overrun；
        // 一次性：清零到期点，overrun 计 0。两路汇成同一对 (skipped, next)。
        let skipped = match periodic {
            true => {
                // Compute in u128 nanoseconds.  Duration multiplication only
                // accepts u32; truncating a long-overdue tiny interval to u32
                // could leave next_expire in the past and create a timer storm.
                let behind = current.saturating_sub(self.next_expire);
                let interval_ns = self.interval.as_nanos();
                let behind_ns = behind.as_nanos();
                let elapsed_cycles = behind_ns / interval_ns;
                let remainder_ns = behind_ns % interval_ns;
                let until_next_ns = interval_ns - remainder_ns;
                let until_next = Duration::new(
                    (until_next_ns / 1_000_000_000) as u64,
                    (until_next_ns % 1_000_000_000) as u32,
                );
                self.next_expire = current.saturating_add(until_next);
                core::cmp::min(elapsed_cycles, usize::MAX as u128) as usize
            }
            false => {
                // 一次性定时器：触发后清零，不会再续期
                self.next_expire = Duration::ZERO;
                0usize
            }
        };

        // Linux exposes overrun through signed-int ABI fields and saturates at
        // DELAYTIMER_MAX.  Keep the table and delivered siginfo consistent.
        let reported_overrun = core::cmp::min(skipped, i32::MAX as usize);
        record.last_overrun = reported_overrun;
        record.next_expire = self.next_expire;

        // Dispatch the requested notification.  POSIX timer signals carry
        // SI_TIMER; SIGEV_NONE expires/reschedules normally without a signal.
        match self.sigevent.sigev_notify {
            SIGEV_SIGNAL => holder.recv_sigs_process_level(SigInfo {
                si_signo: self.sigevent.sigev_signo as usize,
                si_code: SigInfo::TIMER,
                si_pid: None,
                si_value: unsafe { self.sigevent.sigev_value.sival_ptr },
                si_timerid: self.timer_id as i32,
                si_overrun: reported_overrun as i32,
                ..SigInfo::default()
            }),
            SIGEV_THREAD_ID => {
                let tid = self.sigevent.thread_id();
                // Linux 只允许把 SIGEV_THREAD_ID 定时器投递给创建进程
                // 的线程。目标在定时器到期前退出属于正常生命周期：
                // 丢弃本次通知，不能因 TID 复用误投到其他进程。
                if tid > 0 {
                    if let Some(target) = TASK_MANAGER.get_task(tid as usize) {
                        if target.pid() == holder.pid() {
                            target.recv_sigs(SigInfo {
                                si_signo: self.sigevent.sigev_signo as usize,
                                si_code: SigInfo::TIMER,
                                si_pid: None,
                                si_value: unsafe { self.sigevent.sigev_value.sival_ptr },
                                si_timerid: self.timer_id as i32,
                                si_overrun: reported_overrun as i32,
                                ..SigInfo::default()
                            });
                        }
                    }
                }
            }
            SIGEV_NONE => {}
            other => log::warn!("Unsupported sigev_notify value: {}", other),
        }

        // 周期型且仍有有效到期点时再次入队；否则就此打住。
        // 继续复用当前 interval_id，等到下一次 settime/disarm 时它才会自增。
        (periodic && self.next_expire > Duration::ZERO).then(|| Timer::new(self.next_expire, self))
    }
}

pub struct TimerFdFile {
    pub file_inner: FileShared,
    pub timer: Arc<Mutex<TimerFd>>,
}

unsafe impl Send for TimerFdFile {}
unsafe impl Sync for TimerFdFile {}

#[derive(Clone)]
pub struct TimerFd {
    pub clock_id: usize,
    pub interval: Duration,
    pub next_expire: Duration,
    pub interval_id: TimerId,
    pub expirations: u64,
    pub cancel_on_set: bool,
    pub realtime_epoch: u64,
    /// Wall-clock deadline for an absolute CLOCK_REALTIME timer.  Relative
    /// timers intentionally leave this empty: a wall-clock step must not move
    /// their hardware deadline.
    pub realtime_deadline: Option<Duration>,
    pub canceled: bool,
    // read() 等待时暂存的 future 副本；注意 poll 只把 waker 写进 await 的 clone，此副本的 waker 恒为 None，经它的 wake() 并不生效，真正唤醒依赖 poll 中登记到 TIMER_MANAGER 的 waker-timer。
    pub wait_wakers: VecDeque<Waker>,
}

static TIMERFD_REALTIME_INSTANCES: SpinNoIrqLock<Vec<Weak<Mutex<TimerFd>>>> =
    SpinNoIrqLock::new(Vec::new());

pub fn register_realtime_timerfd(timer: &Arc<Mutex<TimerFd>>) {
    TIMERFD_REALTIME_INSTANCES
        .lock()
        .push(Arc::downgrade(timer));
}

/// Publish a discontinuous CLOCK_REALTIME change to cancel-on-set timerfds.
/// Wakeups happen only after the registry and timer locks are released.
pub fn timerfd_realtime_changed(_announced_epoch: u64) {
    let (deviation, epoch) = super::clock::realtime_snapshot();
    let timers = {
        let mut registry = TIMERFD_REALTIME_INSTANCES.lock();
        let live: Vec<_> = registry.iter().filter_map(Weak::upgrade).collect();
        registry.retain(|timer| timer.strong_count() != 0);
        live
    };
    let mut wake = Vec::new();
    let mut rearm = Vec::new();
    for timer in timers {
        let mut state = timer.lock();
        if state.clock_id != super::clock::CLOCK_REALTIME || state.realtime_epoch == epoch {
            continue;
        }
        state.realtime_epoch = epoch;
        if state.cancel_on_set {
            state.canceled = true;
            state.expirations = 0;
            state.next_expire = Duration::ZERO;
            state.realtime_deadline = None;
            state.interval_id = state.interval_id.wrapping_add(1);
            wake.extend(core::mem::take(&mut state.wait_wakers));
        } else if let Some(wall_deadline) = state.realtime_deadline {
            let now = get_current_time_duration();
            let wall_now = deviation.saturating_add(now);
            let mut next_wall = wall_deadline;
            if wall_deadline <= wall_now {
                let due = if state.interval.is_zero() {
                    1
                } else {
                    core::cmp::min(
                        wall_now.saturating_sub(wall_deadline).as_nanos()
                            / state.interval.as_nanos()
                            + 1,
                        u64::MAX as u128,
                    ) as u64
                };
                state.expirations = state.expirations.saturating_add(due);
                wake.extend(core::mem::take(&mut state.wait_wakers));
                if state.interval.is_zero() {
                    state.next_expire = Duration::ZERO;
                    state.realtime_deadline = None;
                    state.interval_id = state.interval_id.wrapping_add(1);
                    continue;
                }
                let advance_ns = state.interval.as_nanos().saturating_mul(due as u128);
                next_wall = wall_deadline.saturating_add(Duration::new(
                    core::cmp::min(advance_ns / 1_000_000_000, u64::MAX as u128) as u64,
                    (advance_ns % 1_000_000_000) as u32,
                ));
                state.realtime_deadline = Some(next_wall);
            }
            let deadline = core::cmp::max(next_wall.saturating_sub(deviation), now);
            state.next_expire = deadline;
            state.interval_id = state.interval_id.wrapping_add(1);
            let interval_id = state.interval_id;
            rearm.push((deadline, Arc::clone(&timer), interval_id));
        }
    }
    for (deadline, timer, interval_id) in rearm {
        TIMER_MANAGER.add_timer(Timer::new(
            deadline,
            Box::new(TimerFdEvent { timer, interval_id }),
        ));
    }
    wake.into_iter().for_each(Waker::wake);
}

#[async_trait]
impl File for TimerFdFile {
    fn file_inner(&self) -> &FileShared {
        &self.file_inner
    }

    fn readable(&self) -> bool {
        let state = self.timer.lock();
        state.canceled || state.expirations > 0
    }

    fn writable(&self) -> bool {
        false
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        // 读出值固定占 8 字节，缓冲区不足则报错。
        let slot = buf.get_mut(..8).ok_or(SysError::EINVAL)?;
        loop {
            let mut guard = self.timer.lock();
            if core::mem::take(&mut guard.canceled) {
                return Err(SysError::ECANCELED);
            }
            if guard.expirations != 0 {
                let tick_total = core::mem::replace(&mut guard.expirations, 0);
                drop(guard);
                slot.copy_from_slice(&tick_total.to_ne_bytes());
                return Ok(8);
            }

            // TFD_NONBLOCK 的 timerfd 在尚未到期时必须返回 EAGAIN。旧实现无条件
            // await，令 epoll 误报后的 read 把整个事件循环永久挂住。
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            drop(guard);
            TimerFdReadFuture::new(Arc::clone(&self.timer)).await;
            if crate::task::current_task().is_some_and(|task| task.exit_requested()) {
                return Err(SysError::EINTR);
            }
        }
    }
    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if events.contains(PollEvents::IN) && self.readable() {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &Waker) -> PollEvents {
        if !events.contains(PollEvents::IN) {
            return PollEvents::empty();
        }

        // register-then-recheck：到期回调可能恰好发生在首次快照与登记之间。
        // 将 epoll 的 waker 放入 timerfd 自己的等待队列后复检 expirations，
        // 闭合该窗口；回调会 take 全部等待者并在锁外唤醒。
        let mut timer = self.timer.lock();
        if timer.canceled || timer.expirations != 0 {
            return PollEvents::IN;
        }
        if !timer.wait_wakers.iter().any(|old| old.will_wake(waker)) {
            timer.wait_wakers.push_back(waker.clone());
        }
        if timer.canceled || timer.expirations != 0 {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }
}

pub struct TimerFdReadFuture {
    timer: Arc<Mutex<TimerFd>>,
    registered: Option<Waker>,
}

impl TimerFdReadFuture {
    pub fn new(shared: Arc<Mutex<TimerFd>>) -> Self {
        Self {
            timer: shared,
            registered: None,
        }
    }
}

impl Future for TimerFdReadFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut snapshot = this.timer.lock();
        if let Some(old) = this.registered.take() {
            snapshot
                .wait_wakers
                .retain(|queued| !queued.will_wake(&old));
        }

        if crate::task::current_task().map_or(false, |task| task.exit_requested()) {
            return Poll::Ready(());
        }

        // 未设置/已解除的 timerfd 继续阻塞；只有到期计数或
        // CANCEL_ON_SET 事件才使 read/poll 就绪。
        let already_ready = snapshot.canceled || snapshot.expirations > 0;
        if already_ready {
            return Poll::Ready(());
        }

        // 走到这里说明定时器已设好但尚未到点，需要继续等待。先按需刷新 Waker。
        if !snapshot
            .wait_wakers
            .iter()
            .any(|prev| prev.will_wake(cx.waker()))
        {
            snapshot.wait_wakers.push_back(cx.waker().clone());
        }
        this.registered = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for TimerFdReadFuture {
    fn drop(&mut self) {
        if let Some(registered) = self.registered.take() {
            self.timer
                .lock()
                .wait_wakers
                .retain(|queued| !queued.will_wake(&registered));
        }
    }
}

pub struct TimerFdEvent {
    pub timer: Arc<Mutex<TimerFd>>,
    pub interval_id: TimerId,
}
impl TimerEvent for TimerFdEvent {
    fn callback(self: Box<Self>) -> Option<Timer> {
        let mut inner = self.timer.lock();
        if inner.interval_id != self.interval_id || inner.next_expire.is_zero() {
            return None;
        }
        let now = get_current_time_duration();
        let due = if inner.interval.is_zero() {
            1u64
        } else {
            let behind = now.saturating_sub(inner.next_expire).as_nanos();
            let interval_ns = inner.interval.as_nanos();
            core::cmp::min(behind / interval_ns + 1, u64::MAX as u128) as u64
        };
        inner.expirations = inner.expirations.saturating_add(due);
        let waiters = core::mem::take(&mut inner.wait_wakers);
        // 周期型则计算下一次到期点并把自身重新投回 TIMER_MANAGER；
        // 一次性定时器把 next_expire 清零后结束。
        let next_at = match inner.interval > Duration::ZERO {
            false => {
                inner.next_expire = Duration::ZERO;
                inner.realtime_deadline = None;
                None
            }
            true => {
                let advance_ns = inner.interval.as_nanos().saturating_mul(due as u128);
                let advance = Duration::new(
                    core::cmp::min(advance_ns / 1_000_000_000, u64::MAX as u128) as u64,
                    (advance_ns % 1_000_000_000) as u32,
                );
                let next_at = inner.next_expire.saturating_add(advance);
                inner.next_expire = next_at;
                if let Some(wall_deadline) = inner.realtime_deadline.as_mut() {
                    *wall_deadline = wall_deadline.saturating_add(advance);
                }
                Some(next_at)
            }
        };
        drop(inner);
        for waiter in waiters {
            waiter.wake();
        }
        next_at.map(|at| Timer::new(at, self))
    }
}
