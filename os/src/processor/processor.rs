//!Implementation of [`HartCpu`] and Intersection of control flow
use crate::mm::vm::KernVmSpaceHal;
use crate::mm::{self, KVMSPACE};
use crate::processor::context::EnvContext;
use crate::sync::cache_aligned::CacheAligned;
use crate::sync::mutex::SpinNoIrqLock;
use crate::sync::UPSafeCell;
use crate::task::task::{new_shared, RunState, Shared, TaskBlock};
use crate::timer::recoder::TimeRecorder;
use alloc::collections::vec_deque::VecDeque;
use alloc::sync::{Arc, Weak};
use async_task::Runnable;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use hal::board::MAX_PROCESSORS;
use hal::instruction::{Instruction, InstructionHal};
use hal::pagetable::PageTableHal;
use hal::println;
use hal::trap::{TrapContext, TrapContextHal};
use lazy_static::*;
use log::*;
/// 每个 hart 高频独写 current/need_resched/timeslice 等状态。数组元素若只按自然
/// 对齐紧排，两个 HartCpu 的边界字段可能落入同一 cache line，timer tick 与 IPI
/// 会造成跨核伪共享。整槽按 64B 对齐，保持所有访问 API 不变（CacheAligned 透传 Deref）。
pub static mut PROCESSORS: [CacheAligned<HartCpu>; MAX_PROCESSORS] =
    [const { CacheAligned::new(HartCpu::new()) }; MAX_PROCESSORS];
#[cfg(feature = "smp")]
/// ★ 重构 R7: 三级优先级队列（rt / local / stealable）—— 替换 osr 原 PELT 调度队列。
/// RT 任务进入 rt 队列，pop_front 优先返回 rt，确保实时性；work-stealing 只偷显式进入
/// stealable 分区的任务。RT 与 local 都不可被其他核偷取，local 按 vruntime 有序
/// （per-core 加权公平）。
pub struct SmpRunQueue {
    /// SCHED_DEADLINE tasks.  Entries carry the CBS absolute deadline and
    /// the earliest replenishment instant.  Eligible entries outrank RT;
    /// depleted entries remain parked here until a timer tick revisits the
    /// queue, so no helper task or userspace-visible timer is required.
    deadline: VecDeque<(u64, Weak<TaskBlock>, Runnable)>,
    deadline_seq: u64,
    /// SCHED_FIFO/SCHED_RR runnable tasks, sorted by descending Linux RT
    /// priority and FIFO order within one priority.
    rt: VecDeque<((u8, u64), Weak<TaskBlock>, Runnable)>,
    rt_seq: u64,
    /// 可被其他核偷取的队列
    stealable: VecDeque<(Option<Weak<TaskBlock>>, Runnable)>,
    /// 本地普通任务队列（vruntime 有序）：pop 取最小 vruntime，seq 单调破平局；insert 时 clamp
    /// 到 >= local_min（防"vruntime 过低的任务独占/饿死别人"），pop_first 总有返回 → hang-safe。
    // local 队列按 (vruntime, seq) 升序。此前用 BTreeMap：队列在 0/1 项间
    // 高频摆动时会反复分配/释放树根节点，并在全局堆锁上制造调度串行点。
    // local 设计上在 8 项左右就溢流到 stealable，短有序 VecDeque 的 O(n)
    // 插入成本有界，且清空后保留容量，热路径不再触碰分配器。
    local: VecDeque<((u64, u64), Option<Weak<TaskBlock>>, Runnable)>,
    /// 单调序号：破 vruntime 相同的平局，保证不丢任务
    local_seq: u64,
    /// pop_front 调用计数：用于周期性优先服务 stealable 分区，防其在 local 被自重入忙等任务占住时饿死。
    pop_seq: u64,
}

/// 全机“非空 stealable 队列”的数量提示。空闲核只在非零时扫描
/// 其他核队列，避免七个空闲核被 timer tick 唤醒后每次都做
/// O(NCPU) try-lock。这是提示而非正确性条件，入队后的 idle kick 仍负责门铃。
///
/// 这里只记录队列 0↔1 的转换，而不是每个 Runnable 都做一次全局 RMW。
/// cargo/rustc 的唤醒与 fork 会让多个 CPU 高频同时进出 stealable；逐任务计数会把
/// 一条全局 cache line 变成调度器串行点，而消费者实际上只关心“是否至少有活”。
#[cfg(feature = "smp")]
pub static STEALABLE_RUNNABLES: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "smp")]
impl SmpRunQueue {
    pub fn new() -> Self {
        Self {
            deadline: VecDeque::new(),
            deadline_seq: 0,
            rt: VecDeque::new(),
            rt_seq: 0,
            stealable: VecDeque::new(),
            local: VecDeque::new(),
            local_seq: 0,
            pop_seq: 0,
        }
    }

    pub fn push_deadline(&mut self, runnable: Runnable, task: Weak<TaskBlock>) {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::RunEnqueue);
        let seq = self.deadline_seq;
        self.deadline_seq = self.deadline_seq.wrapping_add(1);
        self.deadline.push_back((seq, task, runnable));
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::observe_runqueue(self.len());
    }

    fn earliest_eligible_deadline(&self, now_ns: u64) -> Option<(usize, u64)> {
        self.deadline
            .iter()
            .enumerate()
            .filter_map(|(index, (seq, task, _))| {
                let Some(task) = task.upgrade() else {
                    return Some((index, 0, *seq));
                };
                if task.sched_policy() != 6 {
                    // A queued deadline task changed policy while dormant.
                    // It must become runnable immediately rather than remain
                    // trapped behind its old CBS replenishment instant.
                    return Some((index, 0, *seq));
                }
                let (absolute, eligible) = task.prepare_deadline_enqueue(now_ns, false);
                (eligible <= now_ns).then_some((index, absolute, *seq))
            })
            .min_by_key(|(_, absolute, seq)| (*absolute, *seq))
            .map(|(index, absolute, _)| (index, absolute))
    }

    pub fn push_rt(&mut self, runnable: Runnable, task: Weak<TaskBlock>, priority: u8) {
        debug_assert!(priority != 0);
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::RunEnqueue);
        let key = (priority, self.rt_seq);
        self.rt_seq = self.rt_seq.wrapping_add(1);
        let pos = self
            .rt
            .iter()
            .position(|((existing_priority, _), _, _)| *existing_priority < priority)
            .unwrap_or(self.rt.len());
        self.rt.insert(pos, (key, task, runnable));
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::observe_runqueue(self.len());
    }

    /// [3.4] local 当前最小 vruntime（空则 0）
    fn local_min(&self) -> u64 {
        match self.local.front() {
            Some(&((v, _), _, _)) => v,
            None => 0,
        }
    }

    /// [3.4] 插入 local：clamp 到 >= local_min（防独占/饿死），seq 破平局
    fn insert_local(&mut self, runnable: Runnable, task: Option<Weak<TaskBlock>>, vruntime: u64) {
        let v = core::cmp::max(vruntime, self.local_min());
        let seq = self.local_seq;
        self.local_seq = self.local_seq.wrapping_add(1);
        let key = (v, seq);
        let pos = self
            .local
            .iter()
            .position(|(existing, _, _)| *existing > key)
            .unwrap_or(self.local.len());
        self.local.insert(pos, (key, task, runnable));
    }

    /// [3.4] vruntime 参数仅对 local 生效（stealable 不排序，迁移来的任务由接收核 clamp）
    pub fn push_front(
        &mut self,
        runnable: Runnable,
        task: Option<Weak<TaskBlock>>,
        is_stealable: bool,
        vruntime: u64,
    ) {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::RunEnqueue);
        match is_stealable {
            true => {
                let was_empty = self.stealable.is_empty();
                self.stealable.push_front((task, runnable));
                if was_empty {
                    STEALABLE_RUNNABLES.fetch_add(1, Ordering::Release);
                }
            }
            false => self.insert_local(runnable, task, vruntime),
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::observe_runqueue(self.len());
    }

    pub fn push_back(
        &mut self,
        runnable: Runnable,
        task: Option<Weak<TaskBlock>>,
        is_stealable: bool,
        vruntime: u64,
    ) {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::RunEnqueue);
        match is_stealable {
            true => {
                let was_empty = self.stealable.is_empty();
                self.stealable.push_back((task, runnable));
                if was_empty {
                    STEALABLE_RUNNABLES.fetch_add(1, Ordering::Release);
                }
            }
            false => self.insert_local(runnable, task, vruntime),
        }
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::observe_runqueue(self.len());
    }

    /// 本核取任务: RT 优先 > local(最小 vruntime) > stealable
    pub fn pop_front(&mut self) -> Option<Runnable> {
        if !self.deadline.is_empty() {
            let now = crate::timer::get_current_time_duration();
            let now_ns = now
                .as_secs()
                .saturating_mul(1_000_000_000)
                .saturating_add(now.subsec_nanos() as u64);
            if let Some((index, _)) = self.earliest_eligible_deadline(now_ns) {
                return self.deadline.remove(index).map(|(_, _, runnable)| runnable);
            }
        }
        // An owner may have entered the RT lane solely because of a PI boost
        // and then released its lock before being selected.  Demote such stale
        // entries back to CFS instead of granting an extra RT dispatch.
        let mut index = 0usize;
        while index < self.rt.len() {
            let ((base_priority, _), task, _) = &self.rt[index];
            let effective = task
                .upgrade()
                .map_or(*base_priority, |task| task.effective_rt_priority());
            if effective != 0 {
                index += 1;
                continue;
            }
            let (_, task, runnable) = self.rt.remove(index).unwrap();
            let vruntime = task.upgrade().map_or(0, |task| task.get_vruntime());
            self.insert_local(runnable, Some(task), vruntime);
        }
        let mut best: Option<(bool, usize, u8, i32)> = None;
        if TaskBlock::pi_boosts_active() {
            for (index, (_, task, _)) in self.local.iter().enumerate() {
                let Some(task) = task.as_ref().and_then(Weak::upgrade) else {
                    continue;
                };
                if !task.has_pi_boost() {
                    continue;
                }
                let rank = (task.effective_rt_priority(), task.effective_priority());
                if best.map_or(true, |(_, _, rt, nice)| {
                    rank.0 > rt || (rank.0 == rt && rank.1 < nice)
                }) {
                    best = Some((false, index, rank.0, rank.1));
                }
            }
            for (index, (task, _)) in self.stealable.iter().enumerate() {
                let Some(task) = task.as_ref().and_then(Weak::upgrade) else {
                    continue;
                };
                if !task.has_pi_boost() {
                    continue;
                }
                let rank = (task.effective_rt_priority(), task.effective_priority());
                if best.map_or(true, |(_, _, rt, nice)| {
                    rank.0 > rt || (rank.0 == rt && rank.1 < nice)
                }) {
                    best = Some((true, index, rank.0, rank.1));
                }
            }
        }
        let (rt_index, queued_rt) = self
            .rt
            .iter()
            .enumerate()
            .map(|(index, ((base, _), task, _))| {
                let effective = task
                    .upgrade()
                    .map_or(*base, |task| task.effective_rt_priority());
                (index, effective)
            })
            .max_by_key(|(_, priority)| *priority)
            .unwrap_or((0, 0));
        if let Some((stealable, index, boosted_rt, _)) = best {
            if queued_rt == 0 || boosted_rt > queued_rt {
                if stealable {
                    let (_, runnable) = self.stealable.remove(index).unwrap();
                    if self.stealable.is_empty() {
                        STEALABLE_RUNNABLES.fetch_sub(1, Ordering::Relaxed);
                    }
                    return Some(runnable);
                }
                return self.local.remove(index).map(|(_, _, runnable)| runnable);
            }
        }
        if let Some((_, _, runnable)) = self.rt.remove(rt_index) {
            return Some(runnable);
        }
        // ★ [stealable 防饥饿] 每 8 次 pop 优先服务一次 stealable。
        //   根因:本核 local 若被【自重入的忙等任务】占住(如 C1-yield 的 select(0) 屏障 spinner 不断
        //   wake_by_ref 重入 local),原"local 永远先于 stealable"会让 pop_front 死在 local、永不触及
        //   stealable → 新 fork 入 stealable 的 worker 在【全核皆忙、无空闲核可偷】时饿死,屏障循环等待
        //   → iozone -t 间歇性永久挂(Heisenbug,加观测即漂移消失的紧时序竞争)。本核兜底周期性消费
        //   stealable 即根除该饥饿。常态(stealable 空)零影响,不改变 local 优先的整体公平/亲和语义。
        self.pop_seq = self.pop_seq.wrapping_add(1);
        if !self.stealable.is_empty() && self.pop_seq % 8 == 0 {
            if let Some((_, runnable)) = self.stealable.pop_front() {
                if self.stealable.is_empty() {
                    STEALABLE_RUNNABLES.fetch_sub(1, Ordering::Relaxed);
                }
                return Some(runnable);
            }
        }
        match self.local.pop_front() {
            Some((_, _, r)) => Some(r),
            None => {
                let task = self.stealable.pop_front().map(|(_, runnable)| runnable);
                if task.is_some() && self.stealable.is_empty() {
                    STEALABLE_RUNNABLES.fetch_sub(1, Ordering::Relaxed);
                }
                task
            }
        }
    }

    /// 其他核窃取只能取得显式标为 stealable 的任务。
    ///
    /// local 同时承载缓存亲和、用户 CPU affinity 与 pinned 内核任务。附带的 Weak 仅用于
    /// PI 优先级选择，不能把 local 中的任务改判成可迁移；保持分区边界仍是窃取合法性的依据。
    pub fn pop_stealable_back(&mut self) -> Option<(Option<Weak<TaskBlock>>, Runnable)> {
        let task = self.stealable.pop_back();
        if task.is_some() && self.stealable.is_empty() {
            STEALABLE_RUNNABLES.fetch_sub(1, Ordering::Relaxed);
        }
        task
    }

    pub fn should_preempt(&self, policy: u8, priority: u8, current_deadline: u64) -> bool {
        let waiting_deadline = if self.deadline.is_empty() {
            None
        } else {
            let now = crate::timer::get_current_time_duration();
            let now_ns = now
                .as_secs()
                .saturating_mul(1_000_000_000)
                .saturating_add(now.subsec_nanos() as u64);
            self.earliest_eligible_deadline(now_ns)
                .map(|(_, absolute)| absolute)
        };
        if policy == 6 {
            return waiting_deadline.is_some_and(|absolute| absolute < current_deadline);
        }
        if waiting_deadline.is_some() {
            return true;
        }
        if priority == 0 {
            return !self.rt.is_empty() || !self.local.is_empty() || !self.stealable.is_empty();
        }
        let highest_waiting = self
            .rt
            .iter()
            .map(|((base, _), task, _)| {
                task.upgrade()
                    .map_or(*base, |task| task.effective_rt_priority())
            })
            .max()
            .unwrap_or(0);
        // PI can temporarily promote a SCHED_OTHER owner without changing its
        // userspace-visible policy.  While boosted it obeys FIFO-style
        // preemption: ordinary runnable work must not make the lock owner yield
        // before it releases the contended rt-mutex.
        if !matches!(policy, 1 | 2 | 6) {
            return highest_waiting > priority;
        }
        match policy {
            // FIFO keeps the CPU until it blocks/yields or a strictly higher
            // priority task becomes runnable.
            1 => highest_waiting > priority,
            // RR rotates among peers when its quantum expires.
            2 => highest_waiting >= priority,
            _ => !self.is_empty(),
        }
    }

    pub fn local_len(&self) -> usize {
        self.local.len()
    }
    pub fn len(&self) -> usize {
        self.deadline.len() + self.rt.len() + self.local.len() + self.stealable.len()
    }
    pub fn is_empty(&self) -> bool {
        self.deadline.is_empty()
            && self.rt.is_empty()
            && self.local.is_empty()
            && self.stealable.is_empty()
    }
}

#[cfg(feature = "smp")]
/// SMP 模式下 RunQueue 的类型别名
pub type RunQueue = SmpRunQueue;
///HartCpu management structure
pub struct HartCpu {
    id: usize,
    ///The task currently executing on the current processor
    current: Option<Arc<TaskBlock>>,
    env: EnvContext,
    #[cfg(feature = "smp")]
    /// each processor has its own task queue.
    /// ★ 注意：task_queue 必须使用 SpinNoIrqLock（不是 Shared 别名中的 SpinSmpLock），
    /// 因为 timer 中断 migrate 路径会获取此锁。
    pub task_queue: Option<Arc<SpinNoIrqLock<RunQueue>>>,
    #[cfg(feature = "smp")]
    /// 本核新生任务的轮转放置游标。per-CPU 独写，避免并发 fork
    /// 在一条全局 RR cache line 上串行。
    pub placement_cursor: AtomicUsize,
    // [2026-07-26 删·A4] rt_hint 已随 RT lane 删除。
    /// the cpu timeline
    pub timeline: AtomicU64,
    /// ★ Phase 1: Preemption support — set by timer tick when timeslice expires
    /// SMP 下 task 多核设计需要抢占标志，故 any(preempt, smp)；smp 关时退化为 preempt 条件，单核字节不变。
    #[cfg(feature = "smp")]
    pub need_resched: AtomicBool,
    /// ★ Phase 1: Remaining timeslice in microseconds
    #[cfg(feature = "smp")]
    pub timeslice_us: AtomicU64,
    // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/processor/processor.rs
}
#[cfg(feature = "smp")]
#[macro_export]
/// unwrap first then call the method with the closure
macro_rules! generate_unwrap_with_methods {
    ($($name:ident : $ty:ty),+) => {
        paste::paste! {
            $(
                #[allow(unused)]
                /// with method for Shared<$ty>, takes a closure and returns a reference to the inner value
                pub fn [<unwrap_with_ $name>]<T>(&self, f: impl FnOnce(&$ty) -> T) -> T {
                    f(&self.$name.as_ref().unwrap().lock())
                }
                // ── [3.3 soundness] &mut self → &self ──
                // 字段是 Option<Arc<SpinNoIrqLock<$ty>>>，.lock() 走内部可变性，只需 &self 即可拿到
                // &mut $ty。改 &self + as_ref()，消除跨核 PROCESSORS[other] 的 &mut 混叠 UB，零行为变化。
                #[allow(unused)]
                /// with mut method (&self: 锁提供内部可变性，无需 &mut self)
                pub fn [<unwrap_with_mut_ $name>]<T>(&self, f: impl FnOnce(&mut $ty) -> T) -> T {
                    f(&mut self.$name.as_ref().unwrap().lock())
                }
            )+
        }
    };
}

impl HartCpu {
    ///Create an empty HartCpu
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/processor/processor.rs
    pub const fn new() -> Self {
        Self {
            id: 0,
            current: None,
            env: EnvContext::new(),
            #[cfg(feature = "smp")]
            task_queue: None,
            #[cfg(feature = "smp")]
            placement_cursor: AtomicUsize::new(0),
            timeline: AtomicU64::new(0),
            #[cfg(feature = "smp")]
            need_resched: AtomicBool::new(false),
            #[cfg(feature = "smp")]
            timeslice_us: AtomicU64::new(crate::config::PREEMPT_TIMESLICE_US),
            // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/processor/processor.rs
        }
    }
    /// Get the id of the current processor
    pub fn id(&self) -> usize {
        self.id
    }
    /// set the id of the current processor
    pub fn set_id(&mut self, id: usize) {
        self.id = id;
    }
    ///Get current task in cloning semanteme
    pub fn current(&self) -> Option<&Arc<TaskBlock>> {
        self.current.as_ref()
    }
    /// Set current task
    pub fn set_current(&mut self, task: Arc<TaskBlock>) {
        self.current = Some(task);
    }
    /// judge whether cuurent is None
    pub fn has_current(&self) -> bool {
        self.current.is_some()
    }
    /// Get the mutable reference to the environment of the current task
    pub fn env_mut(&mut self) -> &mut EnvContext {
        &mut self.env
    }
    /// get the reference to the environment of the current task
    pub fn env(&self) -> &EnvContext {
        &self.env
    }
    /// ★ Preempt: Check if reschedule is needed and return true if so.
    /// Caller should yield the CPU when this returns true. any(preempt, smp)：smp 关时退化为 preempt。
    #[cfg(feature = "smp")]
    pub fn check_need_resched(&self) -> bool {
        // 该位只由本 hart 的 timer/IPI handler 写、由本 hart 安全点消费；跨核
        // 任务可见性由 runqueue 锁与 IPI mailbox 自身保证，它不承担数据发布。
        self.need_resched.load(Ordering::Relaxed)
    }
    /// ★ Preempt: Set the need_resched flag (called from timer tick when timeslice expires;
    /// SMP 下亦由 IPI Resched / 抢占触发)。any(preempt, smp)，smp 关时退化为 preempt，单核字节不变。
    #[cfg(feature = "smp")]
    pub fn set_need_resched(&self) {
        self.need_resched.store(true, Ordering::Relaxed);
    }
    /// 原子消费当前的调度请求。与 load 后 store(false) 不同，swap
    /// 不会覆盖交叉到来的远端 Resched IPI：swap 之后的新请求会继续
    /// 保持 true，留给本次或下一个安全点。
    #[cfg(feature = "smp")]
    pub fn take_need_resched(&self) -> bool {
        // syscall 入口与 trap 返回都会到这个安全点，而绝大多数
        // 时候标志为 false。旧代码仍每次 swap(false)，把一次纯读
        // 变成原子 RMW。先做本核 Relaxed load，只在真有请求时消费；
        // load 后新到的请求要么被本次 swap 与旧请求合并，要么在
        // swap 之后保持 true 给下一安全点，不会丢失。
        if !self.need_resched.load(Ordering::Relaxed) {
            return false;
        }
        self.need_resched.swap(false, Ordering::Relaxed)
    }
    /// ★ Preempt: Clear the need_resched flag and reset timeslice (called when task is scheduled in)
    #[cfg(feature = "smp")]
    pub fn clear_need_resched(&self) {
        self.need_resched.store(false, Ordering::Relaxed);
        self.reset_timeslice();
    }
    /// ★ Preempt: Decrement timeslice by delta microseconds. Returns true if timeslice exhausted.
    #[cfg(feature = "smp")]
    pub fn decr_timeslice(&self, delta_us: u64) -> bool {
        // need_resched 是电平触发：首次把时间片扣到 0 时已经发布请求；在安全点消费并
        // reset 之前，后续 tick 不应继续执行 0→0 RMW 和重复 Release store。
        if self.timeslice_us.load(Ordering::Relaxed) == 0 {
            return false;
        }
        // A delayed tick (or a coarser future tick frequency) may be larger
        // than the remaining slice.  Plain fetch_sub wraps to u64::MAX and
        // makes the stored accounting nonsensical until the next context
        // switch.  Publish zero instead: need_resched remains level-triggered
        // and clear_need_resched installs the next full slice.
        let update =
            self.timeslice_us
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                    (remaining != 0).then(|| remaining.saturating_sub(delta_us))
                });
        let prev = match update {
            Ok(previous) => previous,
            // 初始 load 与 RMW 之间若另一 tick 已把时间片扣到 0，同样无需重复发布。
            Err(_) => return false,
        };
        if prev <= delta_us {
            // [2026-07-26 删探针·S9] SW_TIMESLICE 已删:与 SW_BLOCK 的对照在结构上就是错的
            //   (check_preempt 先 swap 掉 need_resched 再让出,switch_out 读到的恒 false,
            //   真抢占全被记成阻塞)——它唯一想回答的问题它答不了,留着只产出自信的假数据。
            // Timeslice exhausted: signal preemption.
            // 注：task 多核设计下不再在此调用 FlexGuard notify_holder_preempted（安全点抢占只在
            // .await 点让出、此时不持锁，且在 timer 中断中通知持锁内核代码会导致死锁）。
            self.set_need_resched();
            true
        } else {
            false
        }
    }
    /// ★ Preempt: Reset timeslice to full value
    #[cfg(feature = "smp")]
    pub fn reset_timeslice(&self) {
        self.timeslice_us
            .store(crate::config::PREEMPT_TIMESLICE_US, Ordering::Relaxed);
    }
    #[cfg(not(feature = "smp"))]
    /// No-op check_preempt for non-preempt builds (compiled away)
    #[inline(always)]
    pub fn check_need_resched(&self) -> bool {
        false
    }
    fn change_env(&self, env: &EnvContext) {
        self.env().change_env(env);
    }
    #[cfg(feature = "smp")]
    /// set task_queue when first initiated.
    /// ★ task_queue 使用 SpinNoIrqLock（中断上下文安全），不使用 Shared 别名。
    /// ★ 幂等：仅在尚未建立时创建。BSP 会在启动副核前预建全部核的 task_queue（见
    ///   prebuild_all_task_queues），副核随后各自 init 时不得再 new 覆盖已就绪的队列——
    ///   否则会丢掉启动期已入队的任务并制造新的半初始化竞态。
    pub fn set_task_queue(&mut self) {
        if let None = self.task_queue {
            self.task_queue = Some(Arc::new(SpinNoIrqLock::new(SmpRunQueue::new())));
        }
    }
    #[cfg(feature = "smp")]
    generate_unwrap_with_methods!(
        task_queue: RunQueue
    );
    #[cfg(feature = "smp")]
    /// safe variant: returns None if task_queue is uninitialized (defense against work-stealing from unstarted harts)
    // [3.3 soundness] &self（锁提供内部可变性），消除跨核 PROCESSORS[other] 的 &mut 混叠 UB。
    pub fn try_unwrap_with_mut_task_queue<T>(
        &self,
        f: impl FnOnce(&mut RunQueue) -> T,
    ) -> Option<T> {
        let queue = self.task_queue.as_ref()?;
        let mut guard = queue.try_lock()?;
        Some(f(&mut guard))
    }
    /// get the num of processor task
    #[cfg(feature = "smp")]
    pub fn task_nums(&self) -> AtomicUsize {
        AtomicUsize::new(self.unwrap_with_task_queue(|q| q.len()))
        // ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/processor/processor.rs
    }
    /// get current cpu timeline
    pub fn get_current_timeline(&self) -> u64 {
        // ★[多核税优化] timeline 仅本核写、别核偷取时读 —— SeqCst(全序 fence rw,rw)过重,
        //   降为 Acquire 即可与本核的 Release store 配对、看到最新累积值。
        self.timeline.load(core::sync::atomic::Ordering::Acquire)
    }
    /// adjust current timeline
    pub fn add_current_timeline(&self, added_timeline: u64) {
        // 本核读自己刚写的值用 Relaxed 足够;store 用 Release 让偷取核以 Acquire 可见。
        let current_timeline = self.timeline.load(core::sync::atomic::Ordering::Relaxed);
        let new_timeline = current_timeline.wrapping_add(added_timeline);
        self.timeline
            .store(new_timeline, core::sync::atomic::Ordering::Release);
        // ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/processor/processor.rs
    }
    /**
     * used in following circumstances:
     * 1. when a task switch out
     * 2. when a task became zombie
     * 3. every time we call rq_task_clock()
     */
    pub fn update_current_timeline(&mut self) {
        let current = self.current().unwrap();
        let processor_time =
            current.with_time_recorder(|recorder| recorder.processor_time().as_micros() as u64);
        self.add_current_timeline(processor_time);
    }
    /// get runqueue task clock
    pub fn rq_task_clock(&mut self) -> u64 {
        self.update_current_timeline();
        self.get_current_timeline()
    }
}
/// current running task of the current processsor
pub fn current_task() -> Option<&'static Arc<TaskBlock>> {
    current_processor().current()
}
///Get token of the address space of current task
pub fn current_user_token(processor: &HartCpu) -> usize {
    let token = match processor.current() {
        Some(task) => task.get_user_token(),
        None => panic!("current_user_token: no current task"),
    };
    token
}
///Get the mutable reference to trap context of current task
pub fn current_trap_cx(processor: &HartCpu) -> &mut TrapContext {
    match processor.current() {
        Some(task) => task.get_trap_cx(),
        None => panic!("current_trap_cx: no current task"),
    }
}

// perfdiag：地址空间切换 / 驻留时长探针（ADDRSPACE_LAST、ADDRSPACE_SINCE、
// perf_note_addrspace_switch）已整组删除——问题已答完：切换约 20/s、驻留多落在
// 6.4ms–100ms 桶，地址空间没有被切碎，继续采集只是噪声与切换路径上的额外开销。

// ═══ [perfdiag · b1/b2 判据] runq 快照探针（**时间驱动**版） ═════════════════
// 纯观测：不取任何阻塞锁、不改变任何调度决策。热路径上只有 poll 边界的一次
// 【本核独占缓存行】非 AMO 加一；聚合走定时器节拍，平均 160ms 一次。
//
// ── 为什么从 poll 驱动改成 tick 驱动（旧版两处缺陷，实测互相矛盾的根源）──
// 旧版 `sample()` 挂在 `UserTaskFut::poll` 收口处，报出 `busy 7.52/8`、
// `idle_with_work 2.90%`，与「整体 25.8% 核容量空闲」直接打架。两个独立缺陷：
//   (甲) **采样点偏置**：只有某核正在跑用户任务时才会触发采样，于是采样器所在
//        核恒为忙（代码里还硬写了 `c == cpu ⇒ busy`），系统性错过「核空闲」的
//        时刻；核越闲，越不采样。
//   (乙) **判忙窗口过宽**：`beat != prev`（自上次聚合以来跑过任务）的窗口长达
//        ~1024 次 poll。实测 idle 段 53% ≤1.6ms，而每核每 160ms 必然 poll 无数
//        次 → 该式对每个核恒为真 → busy_cores 恒等于 8。**这才是 7.52/8 的
//        直接来源**，光换采样点治不好，必须一起改掉。
// 新版：① 定时器节拍驱动（空闲核被时钟中断唤醒时也会采）；② 判忙改为**瞬时**
// 谓词，不再用窗口 delta。
//
// ── 「空闲」的精确定义（三条全不成立才算 idle）──
// 为什么不直接读 IDLE_MASK：它是 executor 模块的私有 static（无 pub），本轮不许
// 改那个文件，读不到。等价手段：
//   1. `BUSY_BEAT[c]` 为奇 ⇒ 该核此刻在某次 poll 内部（switch_in +1 / switch_out
//      +1，用户与内核任务都配对）= 正在跑任务，**必忙**。这与 `has_current()`
//      逐位等价，且是正规原子读，不构成跨核数据竞争。
//   2. 该核 runqueue 的 try_lock 失败 ⇒ 它正在自己操作队列 = 在调度，**判忙**。
//   3. 该核 runqueue 非空 ⇒ 它手里还攥着活。executor 只在「本地队列为空」时才
//      可能进 WFI（mark_idle 前后各查一次 `q.len()==0`），故非空 ⇒ **必不在 WFI**。
// 于是 idle ≡「此刻没有 current task、本地队列空、队列锁没人占」。
//
// ── 偏差方向 ──
//   · `idle_cores` **单向偏小**：离线核（-smp<8）不参与循环，故不会凭空变空闲；
//     第 2、3 条把「在调度」与「有活在手」都算忙。⇒ 打出来的空闲率是**下界**。
//   唯一反向的污染渠道：某核恰好落在「两次 poll 之间、本地队列空、锁又没占」的
//   窃取扫描窗口里会被判 idle。该窗口是 µs 量级，而 idle 段是 ms 量级，占比 <1%，
//   不足以翻转结论。
//
// ── 本轮裁剪 ──
// (b1) 已定案不修，故 runnable_total 的跨核累加、runq×busy 联合分布、stranded
// 核·时间全部删除，只剩「空闲核·时间 / 总核·时间」一个标量对，经
// `perf::record_core_occupancy` 上报，打成 `[PX] idle pctx100=`。
// 同时修掉了一个 bug：本探针曾借用自旋点普查表的站点 3/7 存核·时间，
// 把 `[PX] spin` 整行污染成不可读（详见下方模块内注释与 `perf::spin_site`）。
#[cfg(all(feature = "perfdiag", feature = "smp"))]
pub mod runq_probe {
    use super::{MAX_PROCESSORS, PROCESSORS};
    use crate::sync::cache_aligned::CacheAligned;
    use core::sync::atomic::{AtomicU64, Ordering};
    use hal::instruction::{Instruction, InstructionHal};

    /// 节拍分频：每核每 `TICK_MASK+1` 拍才去问一次抖动闸门。
    /// 取 1（即每拍都问）＋ perf 的 1/16 闸门 ⇒ **平均 16 拍 = 160ms 一次聚合**，
    /// 恰好是目标周期，且相位随机、不会与任何周期性负载共振（定周期采样最怕这个）。
    /// 每核 6.25 次/秒 × 8 核 = 50 次/秒聚合，每次 ≤8 个远端 try_lock ⇒ ~400 次
    /// 远端 AMO/秒，相对 `IDLE_MASK` 那种每次 idle 进出一次全局 RMW 是可忽略量级。
    const TICK_MASK: u64 = 0;

    // ── [已修 bug] 本探针曾**借位**自旋点普查表的站点 3 与 7 存放核·时间 ──
    // 后果：`[PX] spin` 里 s7 的“进入次数”恰等于本探针的采样数、s3 恰等于
    // `idle_with_work`，整张自旋普查表因此不可读（本轮数据作废）。
    // 现改为调用 `perf::record_core_occupancy`（perf.rs 里的专用 Counter）。
    // 站点号的唯一分配表现在在 `crate::diag::perf::spin_site`，禁止再借位；
    // 3 与 7 已在那里标记为 FREE_3 / FREE_7，留空不复用。

    /// 每核忙碌节拍。**唯一写者是本核**（非 AMO 的 load+store），别核只在采样时
    /// relaxed 读一次。独占缓存行，避免把调度热路径的写弹到别核。
    static BUSY_BEAT: [CacheAligned<AtomicU64>; MAX_PROCESSORS] =
        [const { CacheAligned::new(AtomicU64::new(0)) }; MAX_PROCESSORS];

    /// 采样器私有状态：只有本核读写，别核从不触碰。
    struct ProbeLocal {
        /// 节拍分频计数。
        tick: AtomicU64,
        /// 自本核上次**实际完成聚合**以来经过的定时器节拍数。用它把「快照占比」
        /// 换算成核·时间——不必读时钟，节拍本身就是 10ms 刻度尺。
        gap: AtomicU64,
    }

    impl ProbeLocal {
        const fn new() -> Self {
            Self {
                tick: AtomicU64::new(0),
                gap: AtomicU64::new(0),
            }
        }
    }

    static LOCAL: [CacheAligned<ProbeLocal>; MAX_PROCESSORS] =
        [const { CacheAligned::new(ProbeLocal::new()) }; MAX_PROCESSORS];

    /// poll 进出各调一次。开销：一次 tp 读 + 本核一条缓存行上的 load/store。
    #[inline(always)]
    pub fn beat() {
        let cpu = Instruction::get_tp();
        if cpu >= MAX_PROCESSORS {
            return;
        }
        let slot = &*BUSY_BEAT[cpu];
        slot.store(
            slot.load(Ordering::Relaxed).wrapping_add(1),
            Ordering::Relaxed,
        );
    }

    /// **唯一采样入口**：由 `timer::preempt_tick()` 在每个定时器节拍上调用
    /// （100Hz，每核都到——**含空闲核被时钟中断唤醒时**，见 timer/mod.rs 注释里
    /// 对两条 trap 路径的查证）。必须挂在 `preempt_tick` 里 `has_current()` 提前
    /// 返回**之前**，否则空闲核（无 current task）又会被整体跳过。
    ///
    /// 中断上下文安全性：全程只做本核缓存行 load/store 与远端 **try_lock**；
    /// runqueue 是 `SpinNoIrqLock`（其 `SieGuard` 保存并**恢复**原中断状态，不会
    /// 在 SIE=0 的内核 trap 里擅自开中断），try_lock 失败即返回，绝不自旋、绝不
    /// 等待，因此不可能改变"谁先跑"。
    pub fn on_tick() {
        let cpu = Instruction::get_tp();
        if cpu >= MAX_PROCESSORS {
            return;
        }
        let local = &*LOCAL[cpu];
        // gap 每拍无条件 +1；只有真正完成一次聚合才清零，故它恰是「本次快照所
        // 代表的时长」。闸门没过的那些拍照样累加，不会漏账。
        let gap = local.gap.load(Ordering::Relaxed).wrapping_add(1);
        local.gap.store(gap, Ordering::Relaxed);
        let tick = local.tick.load(Ordering::Relaxed).wrapping_add(1);
        local.tick.store(tick, Ordering::Relaxed);
        if tick & TICK_MASK != 0 {
            return;
        }
        if !crate::diag::perf::runq_should_sample() {
            return;
        }
        local.gap.store(0, Ordering::Relaxed);

        let ncpu = crate::mm::nr_cpus().min(MAX_PROCESSORS);
        let mut idle_cores = 0usize;
        for c in 0..ncpu {
            // 队列长度：非阻塞 try_lock（try_unwrap_with_mut_task_queue 内部即
            // try_lock()?）。失败即 None，按「在调度 ⇒ 忙」处理。
            let len = unsafe { PROCESSORS[c].try_unwrap_with_mut_task_queue(|q| q.len()) };
            // 瞬时判忙（任一成立即算忙），**不再用窗口 delta**——见模块头 (乙)。
            //   · beat 为奇：此刻在 poll 内部（= 有 current task）
            //   · len.is_none()：队列锁被占，该核正在调度
            //   · len > 0：本地队列非空 ⇒ 不可能睡在 WFI（executor 的 WFI 前置
            //              条件就是队列空），手里有活即算忙
            let beat = BUSY_BEAT[c].load(Ordering::Relaxed);
            let busy = (beat & 1) == 1 || !matches!(len, Some(0));
            if !busy {
                idle_cores += 1;
            }
        }

        // ── 空闲核·时间 ──────────────────────────────────────────────
        // 采样是时间驱动且各核同速率 ⇒ 每次快照无偏地代表它前面的 gap 拍时长。
        // 空闲核数 × 这段时长即空闲核·时间，分母同样是 ncpu × 时长；两者相除
        // 就是窗口空闲率，可与 exec 归账（21.1%）和 PC 采样（20.0%）互证。
        //
        // 本轮 (b1) 已定案不修（进 WFI 时 runnable>0 占 27.59%，但换算墙钟仅
        // 0.2–0.4%），故 runnable_total 的跨核累加、runq×busy 联合分布、
        // stranded 核·时间三者一并删除；这里只剩空闲率一个标量对。
        let span = (gap as usize * crate::timer::clock_ticks_per_preempt_tick()) as u64;
        crate::diag::perf::record_core_occupancy(idle_cores as u64 * span, ncpu as u64 * span);
    }
}

/// Switch to the given task ,change page_table temporarily
pub fn switch_to_current_task(
    processor: &mut HartCpu,
    task: &mut Arc<TaskBlock>,
    env: &mut EnvContext,
) {
    // [统计] 与 Linux /proc/stat 的 ctxt 对齐：用户任务被切上核一次记一次。(保留:有真实读者)
    crate::diag::wide::CTXT_SWITCHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    task.record_perf_switch(processor.id());
    // [2026-07-26 删探针·S9] settle_wake 已删:tid%1024 槽位冲突下大批错配/丢样,数据不可信。
    // [perfdiag] 忙碌节拍转奇：本核自此刻起处于一次 poll 内部。纯本核缓存行写。
    #[cfg(all(feature = "perfdiag", feature = "smp"))]
    runq_probe::beat();
    unsafe {
        Instruction::disable_interrupt();
    }
    unsafe {
        env.auto_sum();
    }
    processor.set_current(Arc::clone(task));
    #[cfg(feature = "smp")]
    task.set_processor_id(processor.id());
    // ★ Preempt: Reset timeslice and clear need_resched on task switch-in。
    // any(preempt, smp)：task 多核设计下抢占常驻；smp 关时退化为 preempt，单核字节不变。
    // 注：task 多核设计移除了 FlexGuard notify_holder_resumed（安全点抢占下无"持锁者被抢占后恢复"场景）。
    #[cfg(feature = "smp")]
    processor.clear_need_resched();
    task.with_mut_time_recorder(TimeRecorder::record_switch_in);
    if processor.current().is_none() {
        info!(
            "fail to set current! processor id: {}, task id: {}",
            processor.id(),
            task.tid.0
        );
    }
    core::mem::swap(&mut processor.env, env);
    unsafe {
        task.switch_page_table();
    }
    unsafe {
        Instruction::enable_interrupt();
    }
}

/// Switch out current task,change page_table back to kernel_space
pub fn switch_out_current_task(
    processor: &mut HartCpu,
    env: &mut EnvContext,
    terminal: bool,
) -> core::time::Duration {
    // [2026-07-26 删探针·S9] SW_BLOCK/mark_block 阻塞归因已删,双重构造性缺陷:
    //   ① need_resched 在 check_preempt 就被 swap 清掉,此处恒 false → 抢占混进阻塞;
    //   ② tid%1024 槽位冲突错配时长。基于它们的历史结论(时间片天花板 2.5% 等)一并作废。
    #[cfg(feature = "cagentdiag")]
    let cagentdiag_ready = terminal.then(|| {
        processor
            .current()
            .expect("terminal switch-out without a current task")
            .tid()
    });
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_ready {
        hal::println!(
            "[CAGENTDIAG switch-out] tid={} cpu={} stage=enter",
            tid,
            processor.id(),
        );
    }
    unsafe { Instruction::disable_interrupt() };
    unsafe { env.auto_sum() };
    // ★[多核 sysbench 修复] 切出回内核页表:内核页表根固定,satp 走全局缓存无锁写(riscv64+smp),
    //   免去每次切出都抢 KVMSPACE 全局锁(sysbench 多线程 3-4 核扩展的次级串行点)。enable_high 本就只是
    //   csrw satp、无 sfence(内核映射全局),故语义等价。缓存未就绪(0)时回退加锁路径。
    #[cfg(all(target_arch = "riscv64", feature = "smp"))]
    {
        let ks = crate::mm::KERNEL_SATP.load(core::sync::atomic::Ordering::Acquire);
        if ks != 0 {
            crate::smp::tlb::set_current_asid(0);
            // ★[S1 lazy-TLB] 惰性驻留:不把 satp 写回内核根,保留当前用户 satp,只标记本核 parked。
            //   省掉每 poll 切出这一次 satp 写(QEMU TCG 下即一次整机 TLB flush)。内核高半在每个用户
            //   页表都已映射,故带用户 satp 跑内核 executor 取指安全；同步 full shootdown 与 WFI
            //   会先强制 unpark，页表帧只有在全在线核 ACK 后才允许回收。lazytlb 关时保持原 csrw。
            #[cfg(feature = "lazytlb")]
            if terminal {
                // `do_exit` may already have destroyed the old user address
                // space and switched the hardware to KVM.  Marking that kernel
                // root as "parked user" creates a false lazy-TLB state exactly
                // while the parent can start a full shootdown.  Terminal tasks
                // never return to userspace, so keep the kernel root explicit.
                unsafe {
                    core::arch::asm!("csrw satp, {}", in(reg) ks, options(nostack));
                }
                crate::smp::tlb::clear_park();
            } else {
                crate::smp::tlb::park_user_satp();
            }
            #[cfg(not(feature = "lazytlb"))]
            unsafe {
                core::arch::asm!("csrw satp, {}", in(reg) ks, options(nostack));
            }
        } else {
            KVMSPACE.lock().enable();
        }
    }
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_ready {
        hal::println!(
            "[CAGENTDIAG switch-out] tid={} cpu={} stage=root-done",
            tid,
            processor.id(),
        );
    }
    #[cfg(all(target_arch = "loongarch64", feature = "smp"))]
    {
        let pgdl = crate::mm::KERNEL_SATP.load(core::sync::atomic::Ordering::Acquire);
        if pgdl != 0 {
            crate::smp::tlb::set_current_asid(0);
            // 与 RV lazy-root 相同：每张用户页表都带完整内核高半映射，
            // executor 可继续运行而无需每个 poll 写回 PGDL/ASID0。普通
            // PTE 失效用代数让下次切入补刷；WFI 和同步 full shootdown
            // 会先 unpark，页表帧只有在全在线核 ACK 后才允许回收。
            #[cfg(feature = "lazytlb")]
            if terminal {
                hal::instruction::set_page_table_root_and_asid(pgdl, 0);
                crate::smp::tlb::clear_park();
            } else {
                crate::smp::tlb::park_user_satp();
            }
            #[cfg(not(feature = "lazytlb"))]
            hal::instruction::set_page_table_root_and_asid(pgdl, 0);
        } else {
            KVMSPACE.lock().enable();
        }
    }
    #[cfg(not(any(
        all(target_arch = "riscv64", feature = "smp"),
        all(target_arch = "loongarch64", feature = "smp")
    )))]
    KVMSPACE.lock().enable();
    core::mem::swap(processor.env_mut(), env);
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_ready {
        hal::println!(
            "[CAGENTDIAG switch-out] tid={} cpu={} stage=env-swapped",
            tid,
            processor.id(),
        );
    }
    // Keep a local owner across interrupt restoration, but detach the task from
    // the processor slot first.  A terminal task is already Zombie and may
    // have released its user address space; exposing it as `current` to a
    // pending timer/signal path lets that path treat dead user state as live.
    // The local Arc keeps the TCB alive without advertising that false state.
    let current = processor
        .current()
        .expect("switch_out_current_task without a current task");
    // record_switch_out 内部已测一次时钟算出本段运行时长；返回它供调度层 cgroup/vruntime 计费复用，免再测。
    // timeline/rq_task_clock 在当前调度器已无消费者。旧热路却会在每次 poll 取出
    // “任务自出生以来的累计 CPU 时间”并再次累加到 CPU timeline，不但产生一次
    // 无效的 Duration→u128 换算和原子写，还会把累计值反复相加导致 timeline 二次增长。
    // 只保留真正被 cgroup/vruntime 使用的本次 CPU 驻留时长。
    let ran = current.with_mut_time_recorder(TimeRecorder::record_switch_out);
    crate::timer::timer::check_cpu_itimers(&current);
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_ready {
        hal::println!(
            "[CAGENTDIAG switch-out] tid={} cpu={} stage=time-recorded",
            tid,
            processor.id(),
        );
    }
    // float_pointer saved, marked restore is needed
    current.get_trap_cx().fx_yield_task();
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_ready {
        hal::println!(
            "[CAGENTDIAG switch-out] tid={} cpu={} stage=fx-saved",
            tid,
            processor.id(),
        );
    }
    // A parent can reap the just-published zombie and begin a full shootdown
    // before this hart finishes its terminal switch-out.  Service any request
    // that is already visible while the task slot is empty and KVM is active;
    // this is outside the hot path because only a Ready user future is terminal.
    #[cfg(feature = "smp")]
    if terminal {
        #[cfg(feature = "cagentdiag")]
        if let Some(tid) = cagentdiag_ready {
            hal::println!(
                "[CAGENTDIAG switch-out] tid={} cpu={} stage=mailbox-poll-begin",
                tid,
                processor.id(),
            );
        }
        crate::smp::ipi::poll_tlb_mailbox(crate::smp::ipi::tlb_drain_origin::SPIN_LOCK, 0);
        #[cfg(feature = "cagentdiag")]
        if let Some(tid) = cagentdiag_ready {
            hal::println!(
                "[CAGENTDIAG switch-out] tid={} cpu={} stage=mailbox-poll-end",
                tid,
                processor.id(),
            );
        }
    }
    let current_owner = processor
        .current
        .take()
        .expect("current task disappeared during switch-out");
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_ready {
        hal::println!(
            "[CAGENTDIAG switch-out] tid={} cpu={} stage=slot-detached",
            tid,
            processor.id(),
        );
    }
    // Terminal switch-out is a single lifecycle transaction: once the kernel
    // root is active and `current` is detached, close the scheduler-exit ticket
    // before interrupts can observe the hart as idle and run unrelated work.
    //
    // Keeping this boundary in the scheduler wrapper left a small but real
    // interrupt window between `current.take()` and `finish_scheduler_exit()`.
    // A pending tick could return through the idle scheduler without the final
    // Ready publication, leaving every member Zombie while the parent waited
    // forever.  The retained Arc keeps the TCB alive while the parent is
    // notified; this path runs only once per exiting task.
    #[cfg(feature = "smp")]
    let publish_scheduler_exit = terminal && current_owner.finish_scheduler_exit();
    if terminal {
        // A terminal future has detached `processor.current` and will never
        // execute the user restore path again.  On RISC-V, however, `stvec`
        // may still name `__trap_from_user` from the last return-to-user
        // attempt.  Restoring SIE in that state lets a pending timer enter the
        // user trap prologue without a current TCB, corrupting the trap frame
        // and preventing this hart from acknowledging later TLB shootdowns.
        //
        // Commit the architectural transition to kernel context before SIE.
        // LoongArch uses one privilege-routing entry, so the same HAL call is
        // an idempotent terminal-path operation there.
        hal::trap::set_kernel_trap_entry();
    }
    unsafe { Instruction::enable_interrupt() };
    #[cfg(feature = "smp")]
    if publish_scheduler_exit {
        current_owner.publish_scheduler_exit();
    }
    // Any last-reference destructor must run with interrupts restored.  The
    // UserTaskFut still owns the task in normal operation; keeping this rule
    // explicit also protects future wrapper changes.
    drop(current_owner);
    // [perfdiag] 忙碌节拍转偶：本核离开这次 poll。与 switch_in 严格配对
    // （UserTaskFut::poll 在两者之间没有任何提前返回路径）。
    #[cfg(all(feature = "perfdiag", feature = "smp"))]
    runq_probe::beat();
    ran
}
/// Switch to the kernel task,change sum bit temporarily
pub fn switch_to_current_kernel(processor: &mut HartCpu, env: &mut EnvContext) {
    // [perfdiag] 内核任务的 poll 也要计入"忙"。KernTaskFut::poll 在 poll 前后
    // 各调本函数一次，故奇偶语义与用户任务一致（奇 = 正在 poll 内）。
    #[cfg(all(feature = "perfdiag", feature = "smp"))]
    runq_probe::beat();
    unsafe {
        Instruction::disable_interrupt();
    }
    processor.change_env(env);
    core::mem::swap(processor.env_mut(), env);
    unsafe { Instruction::enable_interrupt() };
}

// multi processor support methods
/// get processor by id
pub fn get_processor(id: usize) -> &'static mut HartCpu {
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/processor/processor.rs
    unsafe { &mut PROCESSORS[id] }
}

/// set processor by id and the move tp point to this processor
pub fn set_processor(id: usize) {
    let processor = get_processor(id);
    processor.set_id(id);
    #[cfg(feature = "smp")]
    processor.set_task_queue();
    processor as *const _ as usize;
}

/// get current processor
#[inline(always)]
pub fn current_processor() -> &'static mut HartCpu {
    unsafe { &mut PROCESSORS[Instruction::get_tp()] }
}

pub fn init(id: usize) {
    info!("init processor {}", id);
    set_processor(id);
}

// ═══ 同步自旋救援态 ══════════════════════════════════════════════════
// 为什么需要这个标志：内核里少数几处**同步自旋**（典型是页缓存占位页的
// `Page::wait_ready`）在等待期间既不 await 也不返回调度器，本核的运行队列
// 在整段自旋里一个任务都不会被 poll。此时若有人在本核上唤醒某个任务，
// 调度器默认会把它投进本核队列——而那个任务恰恰可能就是自旋方正在等的
// single-flight leader，于是形成"我等你、你排在我后面"的自锁环。
//
// 标志由自旋方在进入自救循环时置位、离开时清除，调度器据此把这段时间里
// 产生的唤醒改投到别的核。它只描述"本核当前跑在一段不回调度器的代码里"，
// 不描述任何任务属性，因此**只有本核自己读写**，不存在跨核竞争。

/// 每核一格的救援态标志。只有本核读写，独占缓存行只为避免与邻核的
/// 调度热字段伪共享（与 PROCESSORS 同样的理由）。
#[cfg(feature = "smp")]
static SYNC_SPIN_RESCUE: [CacheAligned<AtomicBool>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicBool::new(false)) }; MAX_PROCESSORS];

/// 救援态的 RAII 守卫：`enter()` 置位、析构还原。
///
/// 之所以保存并还原**旧值**而不是无条件清零：同一个核上的两段自旋有可能嵌套
/// （例如填充闭包内部又落到另一张占位页上），内层守卫析构时若直接清零，
/// 外层还在自旋却已经失去救援，环又会接回去。
#[cfg(feature = "smp")]
pub struct SyncSpinRescueGuard {
    cpu: usize,
    previous: bool,
}

#[cfg(feature = "smp")]
impl SyncSpinRescueGuard {
    /// 进入救援态。记录的是**进入时**的 hart：同步自旋期间不会经过 await，
    /// 而本内核的抢占点全在 await 上，因此任务不可能中途换核，析构时清的
    /// 一定是同一格。
    pub fn enter() -> Self {
        let cpu = Instruction::get_tp();
        let previous = if cpu < MAX_PROCESSORS {
            SYNC_SPIN_RESCUE[cpu].swap(true, Ordering::Release)
        } else {
            false
        };
        Self { cpu, previous }
    }
}

#[cfg(feature = "smp")]
impl Drop for SyncSpinRescueGuard {
    fn drop(&mut self) {
        if self.cpu < MAX_PROCESSORS {
            SYNC_SPIN_RESCUE[self.cpu].store(self.previous, Ordering::Release);
        }
    }
}

/// 本核此刻是否处在同步自旋救援态。调度器唤醒路径上的判据，只读本核那一格。
#[cfg(feature = "smp")]
#[inline]
pub fn in_sync_spin_rescue_here() -> bool {
    let cpu = Instruction::get_tp();
    cpu < MAX_PROCESSORS && SYNC_SPIN_RESCUE[cpu].load(Ordering::Acquire)
}

/// 单核构建没有"投到别的核"这一说，守卫退化成零成本空壳。
#[cfg(not(feature = "smp"))]
pub struct SyncSpinRescueGuard;

#[cfg(not(feature = "smp"))]
impl SyncSpinRescueGuard {
    #[inline(always)]
    pub fn enter() -> Self {
        Self
    }
}

#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn in_sync_spin_rescue_here() -> bool {
    false
}

/// ★ 启动期竞态修复：BSP 在「启动副核 + spawn 任何 per-core 任务（如 NetIrqTask）」之前，
///   单线程一次性为所有核预建 task_queue（含 id）。这样无论后续哪个核的任务被
///   跨核唤醒投递，目标核的 task_queue 恒为非 None 的已就绪 Arc，从源头消除「副核尚未 init、
///   其 task_queue=None 或半初始化时被跨核入队」导致的调度器死锁窗口。副核随后各自 init 因
///   set_task_queue 幂等而不会覆盖。仅 SMP。
#[cfg(feature = "smp")]
pub fn prebuild_all_task_queues() {
    for id in 0..MAX_PROCESSORS {
        let p = get_processor(id);
        p.set_id(id);
        p.set_task_queue();
    }
}

/// ★ Preempt: Safety point check — if the current processor's need_resched flag is set,
/// yield the CPU to allow the scheduler to pick another task.
///
/// This is called at key safety points:
/// ① Trap return (user_trap_handler exit)
/// ② Will be added at: syscall entry, page fault return, MutexGuard::drop()
///
/// When neither preempt nor smp feature is enabled, this compiles to a no-op.
#[cfg(feature = "smp")]
#[inline(always)]
pub fn preempt_requested() -> bool {
    let requested = current_processor().check_need_resched();
    #[cfg(feature = "lifecycle_diag")]
    crate::diag::lifecycle::fast_preempt(!requested);
    requested
}

#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn preempt_requested() -> bool {
    false
}

#[cfg(feature = "smp")]
pub async fn check_preempt() {
    // 先原子消费旧请求，再查队列。入队发生在 swap 之前时能被
    // 队列快照看到；发生在 swap 之后时，其 IPI 会重新置位而不被清除。
    let need_resched = current_processor().take_need_resched();
    if need_resched {
        #[cfg(feature = "smp")]
        {
            let proc = current_processor();
            let (policy, priority, deadline) = proc
                .current()
                .map(|task| {
                    (
                        task.sched_policy(),
                        task.effective_rt_priority(),
                        task.deadline_absolute(),
                    )
                })
                .unwrap_or((0, 0, 0));
            match proc.try_unwrap_with_mut_task_queue(|queue| {
                queue.should_preempt(policy, priority, deadline)
            }) {
                Some(true) => {
                    #[cfg(feature = "perfdiag")]
                    crate::diag::perf::inc(crate::diag::perf::Event::PreemptYield);
                    crate::utils::async_utils::yield_now().await;
                    return;
                }
                Some(false) => {
                    #[cfg(feature = "perfdiag")]
                    crate::diag::perf::inc(crate::diag::perf::Event::PreemptSolo);
                    // 每核只有当前 runnable：更换新时间片，但不再做
                    // self-wake -> 入队 -> 页表切出/切入的无效循环。
                    // 注意只 reset slice，不再 store(false)，以保留并发 IPI。
                    proc.reset_timeslice();
                }
                None => {
                    #[cfg(feature = "perfdiag")]
                    crate::diag::perf::inc(crate::diag::perf::Event::PreemptLockMiss);
                    // 无法证明队列为空时保守让出，避免锁竞争导致饥饿。
                    crate::utils::async_utils::yield_now().await;
                    return;
                }
            }
        }
        #[cfg(not(feature = "smp"))]
        {
            crate::utils::async_utils::yield_now().await;
            return;
        }
    }
    // [2026-07-26 删·A4] RT 抢占决策已随 RT lane 删除(每次 syscall 返回省一次 Acquire load)。
}

#[cfg(not(feature = "smp"))]
/// No-op for non-preempt non-smp builds
#[inline(always)]
pub async fn check_preempt() {}
