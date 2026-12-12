use crate::processor;
use crate::processor::processor::{current_processor, PROCESSORS};
use crate::signal::{SigInfo, SIGKILL, SIGTERM};
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::process;
use crate::task::manager::TASK_MANAGER;
use crate::task::INITPROC_PID;
use crate::task::{schedule::UserTaskFut, task::TaskBlock};
use crate::timer::timed_task::suspend_timeout;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
#[cfg(feature = "smp")]
use alloc::sync::Weak;
use alloc::task;
use async_task::{Runnable, ScheduleInfo, Task, WithInfo};
use core::future::Future;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(feature = "smp")]
use hal::board::MAX_PROCESSORS;
#[cfg(feature = "smp")]
use hal::instruction::{Instruction, InstructionHal};
use hal::println;
use lazy_static::*;
/// 单核运行队列 —— 按**唤醒来源**分流的双 lane 就绪队列。
///
/// 不采用「单条 VecDeque + 头插/尾插」的写法，而是把就绪任务拆到两条独立 lane：
///   · `woken`        —— 从挂起态被重新唤醒的任务（IO/事件完成，时延敏感），按
///                        FIFO 排队，防止持续的新唤醒把较早的退出/管道任务永久压住。
///   · `round_robin`  —— 运行中主动让出（`woken_while_running`）以及内核任务。排到尾部，
///                        先入先出，体现「公平轮转」。
///
/// 调度器最多连续服务 `WOKEN_BURST` 个唤醒任务；只要轮转 lane 中有任务，随后必须
/// 服务一个轮转任务。这样不会取消唤醒优先级，却消除了单核上两个无界饥饿条件：
/// 新唤醒者压住旧唤醒者，以及持续唤醒流压住主动让出者。
#[cfg(not(feature = "smp"))]
pub struct RunQueue {
    /// 唤醒优先 lane：FIFO，保证旧唤醒最终执行。
    woken: SpinNoIrqLock<VecDeque<Runnable>>,
    /// 轮转 lane：FIFO，公平调度
    round_robin: SpinNoIrqLock<VecDeque<Runnable>>,
    /// 已连续服务的唤醒任务数。单核仅由调度循环消费，但使用原子量避免
    /// 将可变计数塞进另一个锁、扩大入队临界区。
    woken_burst: AtomicUsize,
}
#[allow(dead_code)]
#[cfg(not(feature = "smp"))]
impl RunQueue {
    pub const fn new() -> Self {
        Self {
            woken: SpinNoIrqLock::new(VecDeque::new()),
            round_robin: SpinNoIrqLock::new(VecDeque::new()),
            woken_burst: AtomicUsize::new(0),
        }
    }

    pub fn init(&self) {
        *self.woken.lock() = VecDeque::new();
        *self.round_robin.lock() = VecDeque::new();
        self.woken_burst.store(0, Ordering::Relaxed);
    }

    /// 运行中让出 / 内核任务 —— 进轮转 lane 尾部（公平）。
    pub fn enqueue_round_robin(&self, runnable: Runnable) {
        self.round_robin.lock().push_back(runnable);
    }

    /// 从挂起态被唤醒 —— 进唤醒 lane 尾部，保持到达顺序。
    pub fn enqueue_woken(&self, runnable: Runnable) {
        self.woken.lock().push_back(runnable);
    }

    /// 唤醒任务仍优先，但不能无限压住轮转任务。
    pub fn dequeue(&self) -> Option<Runnable> {
        const WOKEN_BURST: usize = 8;
        let burst = self.woken_burst.load(Ordering::Relaxed);
        if burst >= WOKEN_BURST {
            if let Some(runnable) = self.round_robin.lock().pop_front() {
                self.woken_burst.store(0, Ordering::Relaxed);
                return Some(runnable);
            }
        }
        if let Some(runnable) = self.woken.lock().pop_front() {
            self.woken_burst
                .store(burst.saturating_add(1), Ordering::Relaxed);
            return Some(runnable);
        }
        self.woken_burst.store(0, Ordering::Relaxed);
        self.round_robin.lock().pop_front()
    }

    pub fn is_empty(&self) -> bool {
        self.woken.lock().is_empty() && self.round_robin.lock().is_empty()
    }

    pub fn len(&self) -> usize {
        self.woken.lock().len() + self.round_robin.lock().len()
    }
}
#[cfg(not(feature = "smp"))]
static TASK_QUEUE: RunQueue = RunQueue::new();
#[cfg(not(feature = "smp"))]
pub fn init() {
    TASK_QUEUE.init();
}
pub fn spawn<F>(future: UserTaskFut<F>) -> (Runnable, Task<F::Output>)
where
    // ★ 保留 osr 原签名（不引入 task 的 UserTaskFut exit-fence 非-smp 重写），单核签名字节不变。
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // ★ 重构 R7: 捕获 task 引用以读取 RT 优先级（亲和性落核改为闭包内实时解析，见下）
    // 不可替代性: 原调度闭包完全忽略任务优先级。
    // 调度闭包只捕获 Weak<TaskBlock>，在 schedule 时临时升级并读取 rt_priority，
    // 避免完成态形成 TaskBlock -> Waker/header -> schedule closure -> TaskBlock 强引用环。
    // RT 任务进入专用 rt 队列，由 pop_front 优先消费。
    #[cfg(feature = "smp")]
    let task_ref = Arc::downgrade(&future.task);
    let schedule = move |runnable: Runnable, info: ScheduleInfo| {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::UserWake);
        #[cfg(not(feature = "smp"))]
        if info.woken_while_running {
            // 运行中被唤醒：让出后排到轮转 lane 尾部，公平等待
            TASK_QUEUE.enqueue_round_robin(runnable);
        } else {
            // 从挂起态唤醒：进唤醒 lane，优先抢占执行
            TASK_QUEUE.enqueue_woken(runnable);
        }
        #[cfg(feature = "smp")]
        {
            // Pending/Running future 自身强持 TaskBlock，合法调度必能升级；失败只表示任务已经
            // 完成或取消，此时让 stale Runnable 随参数析构即可。
            let Some(task_ref) = task_ref.upgrade() else {
                #[cfg(feature = "cagentdiag")]
                crate::diag::cagent::timer_chain_schedule_drop();
                return;
            };
            #[cfg(feature = "field_trace")]
            if crate::net::waker::field_is_waiter(task_ref.gettid())
                && crate::net::waker::field_take_sched_budget()
            {
                crate::println!(
                    "[NETWAIT SCHEDULE] tid={} pid={} from_cpu={} status={} woken_while_running={}",
                    task_ref.gettid(),
                    task_ref.pid(),
                    current_processor().id(),
                    task_ref.get_status() as u8,
                    info.woken_while_running,
                );
            }
            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::timer_chain_schedule_begin(
                task_ref.gettid(),
                info.woken_while_running,
            );
            // ★ 实时解析亲和性落核（取代旧的 spawn 时一次性快照 cpu_mask_id）：
            //   使 sched_setaffinity 之后下一次重调度即生效；无亲和任务返回 MAX_PROCESSORS，
            //   仍走后面的"任意核"分支，故对不设亲和的任务（如 netperf/iperf 进程）行为不变。
            let boost = !info.woken_while_running;
            // ★[fork 饿死修复] 仅【首次入队】(刚 fork、无缓存亲和)的任务标记为可偷，让空闲核兜底
            //   捞起，杜绝硬钉在繁忙核 local 队列饿死；此后唤醒/让出回归 non-stealable 保亲和，
            //   故不改 net 等热路径行为。take 一次即清。
            let raw_fresh = task_ref.take_fresh_spawn();
            let cpu_mask_id = task_ref.resolve_target_core(raw_fresh || boost);
            if task_ref.sched_policy() == 6 {
                let now = crate::timer::get_current_time_duration();
                let now_ns = now
                    .as_secs()
                    .saturating_mul(1_000_000_000)
                    .saturating_add(now.subsec_nanos() as u64);
                task_ref.prepare_deadline_enqueue(now_ns, boost);
                let here = current_processor().id();
                // Deadline affinity is required to cover the complete
                // root domain.  Keep a running task cache-local; place a
                // newly woken job on the lightest queue and ring it.
                let target = if boost { next_rr_core(here) } else { here };
                unsafe {
                    PROCESSORS[target].unwrap_with_mut_task_queue(|queue| {
                        queue.push_deadline(runnable, Arc::downgrade(&task_ref))
                    });
                }
                if target != here {
                    crate::smp::ipi::send_ipi(target, crate::smp::ipi::IpiKind::Resched, 0, 0);
                }
                return;
            }
            let rt_priority = task_ref.effective_rt_priority();
            if rt_priority != 0 {
                // RT tasks are never stealable.  An unrestricted task
                // remains on the scheduling CPU; an affinity-constrained
                // task is routed to one permitted CPU and rung by IPI.
                let here = current_processor().id();
                let target = if cpu_mask_id == MAX_PROCESSORS {
                    here
                } else {
                    cpu_mask_id
                };
                unsafe {
                    PROCESSORS[target].unwrap_with_mut_task_queue(|queue| {
                        queue.push_rt(runnable, Arc::downgrade(&task_ref), rt_priority)
                    });
                }
                if target != here {
                    crate::smp::ipi::send_ipi(target, crate::smp::ipi::IpiKind::Resched, 0, 0);
                }
                return;
            }
            // ★[steal 默认关] 只有 work_steal 开启时,新生任务才入【可偷】队等空闲核捞;默认(关)
            //   一律入目标核【本地】队,由目标核直接跑(IPI 唤醒),不依赖偷取,零饿死。
            // ★[丢调度根治·boost任务可偷] 不只新生,【所有 boost(新生 fresh + 挂起唤醒 suspend-wakeup)】
            //   任务都入【可偷】队 + 踹空闲核。根因:woken 任务(如被 exec 终止后又阻塞进 futex 的兄弟)
            //   原来入目标核【本地】队(非可偷),该核若卡在别任务 poll 里不排空 → woken 任务 sc>pl 丢 poll →
            //   卡 futex 不退出 → 父 wait4 链层层死锁(本地官方盘复现坐实)。可偷+kick 让任意空闲核兜底 poll,
            //   liveness 优先于缓存亲和。work_steal 关时退化为原本地队行为。
            let boost_stealable = boost && cfg!(feature = "work_steal");
            unsafe {
                if cpu_mask_id == MAX_PROCESSORS {
                    const LOCAL_OVERFLOW_THRESHOLD: usize = 8;
                    let my_id = current_processor().id();
                    // ★ 负载感知放置(fork/唤醒落核)：仅当 boost(新 fork 或挂起唤醒) 且存在【明显更闲】
                    //   的别核(迟滞 ≥2)时，把任务直接放到该核(vr=0+Resched IPI)；否则 target==本核、
                    //   完全沿用原 overflow/boost/yield 逻辑(行为不变)。与被动 work-stealing 正交互补：
                    //   放置端先粗均衡、steal 端再细抹平。运行中让出(非 boost)永不跨核漂移，保缓存亲和。
                    // ★[降税] 新 fork 走 O(1) 轮转分发到各核吃满并行。
                    // ★[丢唤醒根治·投递层] 挂起唤醒(boost 非新生)走 O(N) 负载感知放置(pick_lightest_core):
                    //   多数时候返回 my_id(无明显更闲核)保亲和;有闲核时落过去并走下方 Resched IPI 门铃。
                    //   此前 `boost && raw_fresh` 把唤醒排除在跨核放置外 → 唤醒任务恒钉唤醒者核的不可偷
                    //   local 队列、无 IPI 无 kick,搁浅即 futex 丢唤醒总死锁。参照实现即对全部 boost 用
                    //   pick_lightest_core+IPI,此处回归其已验证行为,仅保留 fresh 的 O(1) 轮转优化。
                    let target = if boost && raw_fresh {
                        next_rr_core(my_id)
                    } else if boost {
                        // work-steal 构建中，唤醒任务留在本核 stealable 队列并踹醒真实
                        // idle 核；避免每次 wake 跨核扫描队列和迁移热缓存。
                        #[cfg(feature = "work_steal")]
                        {
                            my_id
                        }
                        #[cfg(not(feature = "work_steal"))]
                        {
                            pick_lightest_core(my_id)
                        }
                    } else {
                        my_id
                    };
                    // ★[结构性饥饿环 B] 本核若正跑在一段**同步自旋**里（页缓存占位页的
                    //   `wait_ready` 自救循环），它在自旋结束前不会回到调度器，本核队列里
                    //   的任何任务都不会被 poll。而这段自旋恰恰是自己在推块引擎、并因此
                    //   就地唤醒 single-flight leader —— 把 leader 投回本核队列就等于
                    //   "我等你、你排在我后面"，环再也解不开。这里把它改投到另一个在线核，
                    //   走下面既有的跨核 push + Resched IPI 门铃路径。
                    //   只动 `cpu_mask_id == MAX_PROCESSORS`（即**无亲和**）这一支：
                    //   有亲和的任务和 RT 任务各自另有分支，绝不因救援而离开指定核。
                    //   `next_rr_core` 在单核（nr_cpus()<=1）时返回 my_id，故单核下本判据
                    //   自动失效，不会把任务投到不存在的核上。
                    let target = if target == my_id
                        && crate::processor::processor::in_sync_spin_rescue_here()
                    {
                        next_rr_core(my_id)
                    } else {
                        target
                    };
                    if target != my_id {
                        // ★[fork 饿死修复] 跨核放置：新生(fresh)子任务入【可偷】队，使任意空闲核可兜底
                        //   捞起，杜绝目标核繁忙时被硬钉饿死；非新生(再唤醒)仍 non-stealable 保亲和。
                        //   Resched IPI 照发(快路径优先唤醒目标核)，可偷只是安全网。
                        // [2026-07-26 删探针·S9] mark_wake 已删(tid%1024 冲突丢样,数据不可信)。
                        // The stealable lane is a FIFO for locally
                        // consumed work.  Appending newly forked/woken
                        // tasks prevents a continuous stream of fresh
                        // work from burying an older termination backlog
                        // (cyclictest's 400-task hackbench teardown).
                        PROCESSORS[target].unwrap_with_mut_task_queue(|tq| {
                            tq.push_back(
                                runnable,
                                Some(Arc::downgrade(&task_ref)),
                                boost_stealable,
                                0,
                            )
                        });
                        crate::smp::ipi::send_ipi(target, crate::smp::ipi::IpiKind::Resched, 0, 0);
                    } else {
                        // [2026-07-26 删探针·S9] 本核 mark_wake 已删,同款槽位冲突缺陷。
                        let vr = task_ref.get_vruntime();
                        // 无亲和普通任务本次若只是 self-requeue，且已有一个本地
                        // runnable 与别核明确空闲，就把它重新暴露给 work stealing。
                        // IDLE_MASK 仅是放置提示：读旧值最多影响一次亲和选择，不参与
                        // 入队正确性；affinity/pinned/RT 都不经过此分支。
                        #[cfg(feature = "work_steal")]
                        let other_idle =
                            IDLE_MASK.load(Ordering::Relaxed) & !(1usize << my_id) != 0;
                        #[cfg(not(feature = "work_steal"))]
                        let other_idle = false;
                        // 旧路径先单独锁队列读取 local_len，解锁后再锁一次真正入队。
                        // 每次文件/定时器/futex 唤醒都会因此重复关中断与争同一 runqueue；
                        // 把判定和入队合并进一个临界区，同时消除两次锁之间的陈旧快照。
                        let needs_idle_kick =
                            current_processor().unwrap_with_mut_task_queue(|tq| {
                                let local_len = tq.local_len();
                                let idle_overflow = !boost && other_idle && local_len >= 1;
                                if local_len >= LOCAL_OVERFLOW_THRESHOLD || idle_overflow {
                                    // local 已满 → 入 stealable（vruntime 不参与，传 0）。
                                    tq.push_back(
                                        runnable,
                                        Some(Arc::downgrade(&task_ref)),
                                        true,
                                        0,
                                    );
                                    #[cfg(feature = "perfdiag")]
                                    if idle_overflow {
                                        crate::diag::perf::inc(
                                            crate::diag::perf::Event::IdleOverflow,
                                        );
                                    }
                                    true
                                } else if boost {
                                    // boost 在 work_steal 构建进入可偷队；否则仍按 vruntime 本地排队。
                                    tq.push_back(
                                        runnable,
                                        Some(Arc::downgrade(&task_ref)),
                                        boost_stealable,
                                        vr,
                                    );
                                    boost_stealable
                                } else {
                                    tq.push_back(
                                        runnable,
                                        Some(Arc::downgrade(&task_ref)),
                                        false,
                                        vr,
                                    );
                                    false
                                }
                            });
                        if needs_idle_kick {
                            kick_idle_core(my_id);
                        }
                    }
                } else {
                    // 有亲和性：永远放指定核的 local 队列（[3.4] 按 vruntime 入队）
                    // [2026-07-26 删探针·S9] 亲和支 mark_wake 已删,同款槽位冲突缺陷。
                    let vr = task_ref.get_vruntime();
                    if boost {
                        PROCESSORS[cpu_mask_id].unwrap_with_mut_task_queue(|tq| {
                            tq.push_front(runnable, Some(Arc::downgrade(&task_ref)), false, vr)
                        });
                    } else {
                        PROCESSORS[cpu_mask_id].unwrap_with_mut_task_queue(|tq| {
                            tq.push_back(runnable, Some(Arc::downgrade(&task_ref)), false, vr)
                        });
                    }
                }
            }
            // ── [3.5] wake 定向 IPI（拔掉 net inline flush 等"唤醒延迟 workaround"的根因）──
            // 前因（之前实现）：schedule 闭包把 runnable 入队即返回，【不通知】目标核重新调度。
            //   若任务亲和在【别核】，该核可能在 WFI 深睡或正跑别的任务 → 唤醒到执行延迟不可控，
            //   业务层只能用同步 inline 工作绕过（net tcp_send 的 inline flush 即由此而来）。
            // 为什么优化：跨核入队后，向目标核发 Resched IPI 把它从 WFI/长任务踹醒。
            //   ★ 原则3：IPI handler 什么都不做——need_resched 标志由 handle_ipi 置好，
            //   重调度在目标核返回后的安全点（check_preempt）发生，不在中断里立即重调度（避免嵌套死锁）。
            // 后果（现在实现）：跨核唤醒延迟从"等目标核自然轮到"降到"一个安全点"；仅对【有亲和且
            //   非本核】的唤醒发 IPI（不是每次 wake 都发 → 不会 IPI 风暴）。同时修掉"信号无定向 IPI"。
            if cpu_mask_id != MAX_PROCESSORS {
                let cur = current_processor().id();
                if cpu_mask_id != cur {
                    crate::smp::ipi::send_ipi(cpu_mask_id, crate::smp::ipi::IpiKind::Resched, 0, 0);
                }
            }
            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::timer_chain_schedule_end(task_ref.gettid());
        }
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/executor/mod.rs
    };
    async_task::spawn(future, WithInfo(schedule))
}

pub fn kernel_spawn<F>(future: F) -> (Runnable, Task<F::Output>)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let schedule = move |runnable: Runnable, info: ScheduleInfo| {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::KernWake);
        #[cfg(not(feature = "smp"))]
        TASK_QUEUE.enqueue_round_robin(runnable);
        #[cfg(feature = "smp")]
        {
            // 内核协程主动 yield 时仍在当前 CPU 热缓存中，放回 local 即可；旧实现把
            // 所有 kernel wake（包括 woken_while_running）都塞进 stealable 并 kick，
            // writeback 每4个inode的协作让出会因此制造迁移与Resched IPI风暴。
            // 初始调度和真正从挂起态被事件唤醒仍可偷并叫醒空闲核，保持并行与活性。
            let stealable = !info.woken_while_running;
            current_processor().unwrap_with_mut_task_queue(|task_queue| {
                task_queue.push_back(runnable, None, stealable, 0)
            });
            if stealable {
                kick_idle_core(current_processor().id());
            }
        }
    };
    async_task::spawn(future, WithInfo(schedule))
}

/// ★ SMP: 真·绑核内核任务 — 任务被 push 到指定 `core_id` 的 local 队列（不入 stealable，
/// 因而其他核绝不会偷走），
/// 调度调用方若不是目标核则发 Resched IPI 把目标核从 WFI 踹醒。
///
/// 之前的实现把 runnable 推到 `current_processor()`（调用方所在的核）的 local，导致：
/// 1) 任务并未真正绑核——会漂到任意核；
/// 2) 跨核唤醒不发 IPI，目标核在 WFI 永远叫不醒；
/// 3) 因为入 local 不可偷，其他核连"偷过去跑"这条退路都没有；
/// 结果是 NetIrqTask 的 wake() 可能毫无效果，FIN/egress 永远卡死（实测 TCP_STREAM 挂死）。
#[cfg(feature = "smp")]
pub fn kernel_spawn_pinned<F>(core_id: usize, future: F) -> (Runnable, Task<F::Output>)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let schedule = move |runnable: Runnable, _info: ScheduleInfo| {
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::PinnedWake);
        // BSP 在启动副核和创建 per-core 任务前已经通过 prebuild_all_task_queues 建好所有队列。
        // pinned 的语义比“尽量运行”更强：绝不能因目标核尚未完成自身 init 就投到当前核。
        // 若启动顺序回归，unwrap 会在此明确暴露不变量破坏，避免任务静默跑错 CPU。
        let cur = current_processor().id();
        unsafe {
            PROCESSORS[core_id]
                .unwrap_with_mut_task_queue(|tq| tq.push_back(runnable, None, false, 0));
        }
        if core_id != cur {
            crate::smp::ipi::send_ipi(core_id, crate::smp::ipi::IpiKind::Resched, 0, 0);
        }
        // ★[IPI 风暴根治] 删除原无条件 kick_idle_core(cur)：pinned 任务入【目标核 local】(非 stealable)，
        //   其他核按队列协议不能偷取，踹任意空闲核没有收益、只会产生无谓 Resched-IPI。事件驱动后 NetIrqTask 每次被
        //   唤醒重入都会走到这里——这正是飞行记录仪里 256 条全 ipi_send 的"泵"。跨核唤醒已由上面
        //   send_ipi(core_id) 覆盖；同核重入由本核 run_until_idle 自然取走，无需 kick。
        let _ = cur;
    };
    async_task::spawn(future, WithInfo(schedule))
}

#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysState {
    Running = 0,
    ShutingDown = 1,
    #[allow(unused)]
    Rebooting = 2,
}

impl From<usize> for SysState {
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/executor/mod.rs
    fn from(value: usize) -> Self {
        match value {
            0 => Self::Running,
            1 => Self::ShutingDown,
            // 2 => Self::Rebooting,
            _ => panic!("system is in unexpected status"),
        }
    }
}

static SYSTEM_STATUS: AtomicUsize = AtomicUsize::new(SysState::Running as usize);

pub fn os_send_shutdown() {
    SYSTEM_STATUS.store(SysState::ShutingDown as usize, Ordering::Release);
    #[cfg(feature = "cagentdiag")]
    crate::println!(
        "[CAGENTDIAG shutdown-store] cpu={} state={}",
        <hal::instruction::Instruction as hal::instruction::InstructionHal>::get_tp(),
        SYSTEM_STATUS.load(Ordering::Acquire),
    );
}

pub fn os_is_shutting_down() -> bool {
    SysState::ShutingDown == SYSTEM_STATUS.load(Ordering::Acquire).into()
}

/// ★ 块 IO WFI 门控（仅 SMP）：调度器/定时器起来后置 true。
///   启动期 `fs::init()` mount 发生在本标志置位【之前】（且在 `processor_start` 之前，无并发核），
///   那时本核定时器尚未 arm —— 块读必须走 vendor 同步自旋（WFI 无节拍兜底会永挂）。
///   运行期（任一核进入 run_until_shutdown 后）块 IO 改用 WFI：WFI 强制 vCPU 退出 → TCG 主循环
///   得以推进 virtio 设备完成 BH。同步关中断自旋时 vCPU 永不退出 → 设备完成 BH 跑不到 →
///   used-ring 永不更新 = 多核 iozone-t/lmbench 硬冻的根因。
#[cfg(feature = "smp")]
pub static IO_WFI_READY: AtomicBool = AtomicBool::new(false);
// ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/executor/mod.rs

#[allow(unused)]
pub fn do_shutdown() -> Result<(), ()> {
    if TASK_MANAGER.has_task_except_initproc() {
        TASK_MANAGER.for_each_task(|task| {
            if task.tid() == INITPROC_PID || !task.is_leader() {
                return;
            }
            task.recv_sigs(SigInfo {
                si_signo: SIGKILL,
                si_code: SigInfo::KERNEL,
                si_pid: None,
                ..SigInfo::default()
            });
        });
        Err(())
    } else {
        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// 【历史经验 · 已移除的 steal_one_task —— "自旋等锁窗口顺手偷一个"】
// ───────────────────────────────────────────────────────────────────────────────
// Phase A 曾有一个 `steal_one_task()`:在 SpinSmp 自旋等锁的窗口里,顺手从别核偷【1 个】
// 任务来跑,想法是"等锁的空档别浪费、做点有用功"。它由 `SpinSmp::spin_yield()` 在自旋退避
// 时调用。原始实现存档如下(已删除,仅注释留证):
//
//     #[cfg(feature = "smp")]
//     pub fn steal_one_task() -> bool {
//         let my_id = current_processor().id();
//         let ncpu = hal::board::MAX_PROCESSORS;
//         // 错峰:从 my_id+1 环形扫描,避免空闲核齐刷锤 core0 队列锁
//         for off in 1..ncpu {
//             let other_id = (my_id + off) % ncpu;
//             unsafe {
//                 if let Some(Some(runnable)) = crate::processor::processor::PROCESSORS[other_id]
//                     .try_unwrap_with_mut_task_queue(|q| q.pop_back())   // ← 队尾只偷 1 个
//                 {
//                     current_processor()
//                         .unwrap_with_mut_task_queue(|q| q.push_back(runnable, false, 0));
//                     return true;
//                 }
//             }
//         }
//         false
//     }
//     #[cfg(not(feature = "smp"))]
//     pub fn steal_one_task() -> bool { false }   // 单核 no-op
//
// ★ 为什么彻底移除(R2 解耦的教训,务必记牢):
//   "自旋等锁"与"窃取任务"耦合在一起会出事——偷来的任务一旦在执行中又去抢同一类锁,就又落入
//   自旋窗口 → 又触发偷取 → 递归扩散,把一次普通锁争用放大成全核 livelock(实测会卡死)。
//   R2 起把二者【彻底解耦】:
//     · 自旋窗口 `spin_yield` 只做"临时开中断 + cpu_relax",绝不偷任务(见 sync/mutex/mod.rs);
//     · 窃取只保留在【idle 路径】(下方 run_until_shutdown,本核彻底空闲才偷),且改为【批量】。
//   解耦后本函数再无任何调用者,遂删除,仅以此注释存档经验,避免日后有人再把"偷取"塞回自旋窗口。
//
// ★ 当前唯一活跃的窃取口径(README「找活与窃取」「三级队列」两图据此绘制,改动须同步,勿回退):
//   批量偷 ≤STEAL_BATCH_SIZE(8) 个、环形扫描命中【首个有活的核】——不是"偷 1 个",也不是"挑最忙核"。
// ═══════════════════════════════════════════════════════════════════════════════

pub fn run_until_idle() -> usize {
    let mut len = 0;
    #[cfg(not(feature = "smp"))]
    while let Some(runnable) = TASK_QUEUE.dequeue() {
        runnable.run();
        len += 1;
        if os_is_shutting_down() {
            #[cfg(feature = "cagentdiag")]
            crate::println!(
                "[CAGENTDIAG shutdown-observed] cpu={} queued_local=unknown",
                <hal::instruction::Instruction as hal::instruction::InstructionHal>::get_tp(),
            );
            break;
        }
    }
    #[cfg(all(feature = "smp", feature = "diag"))]
    {
        use core::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        static IDLE_CHECK_COUNT: AtomicUsize = AtomicUsize::new(0);
        let n = IDLE_CHECK_COUNT.fetch_add(1, AtomicOrdering::Relaxed);
        if n % 5000 == 0 {
            let my_id = current_processor().id();
            let my_local = current_processor().unwrap_with_mut_task_queue(|q| q.local_len());
            let mut stealable_total = 0usize;
            for i in 0..hal::board::MAX_PROCESSORS {
                let (ll, rl, sl) = unsafe {
                    PROCESSORS[i]
                        .try_unwrap_with_mut_task_queue(|q| {
                            (q.local_len(), 0usize, q.len() - q.local_len())
                        })
                        .unwrap_or((0, 0, 0))
                };
                stealable_total += sl + rl;
                if sl > 0 || rl > 0 {
                    log::debug!(
                        "[run_until_idle] cpu={} target_cpu={} local={} rt={} stealable={}",
                        my_id,
                        i,
                        ll,
                        rl,
                        sl
                    );
                }
            }
            if stealable_total > 0 {
                log::debug!(
                    "[run_until_idle] cpu={} my_local={} total_stealable={}",
                    my_id,
                    my_local,
                    stealable_total
                );
            }
        }
    }
    #[cfg(feature = "smp")]
    while let Some(runnable) =
        current_processor().unwrap_with_mut_task_queue(|task_queue| task_queue.pop_front())
    {
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::timer_chain_dequeue();
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::RunDequeue);
        runnable.run();
        len += 1;
        if os_is_shutting_down() {
            #[cfg(feature = "cagentdiag")]
            crate::println!(
                "[CAGENTDIAG shutdown-observed] cpu={} queued_local={}",
                current_processor().id(),
                current_processor().unwrap_with_task_queue(|queue| queue.len()),
            );
            break;
        }
    }
    len
}
// ═══ [#1 唤醒推送] 空闲核位图 + 定向 IPI 唤醒 ═══════════════════════════════
// 根因:无亲和任务入 stealable 后【不通知任何核】,空闲核只能等定时器节拍才发现 → 唤醒慢
//   (尤其低核数,第二个核大半时间在 WFI 睡觉),且大家抢同一队列锁 → 偷取分布乱。
// 解法:维护空闲核位图;有可偷的活(任务/拷贝块)入队时,认领一个空闲核(轮转)发 Resched IPI 叫它来偷。
// 安全性:定时器中断恒开 → WFI 必被节拍兜底唤醒;本机制只会更快,绝不会比现状更糟(不引入新的 hang)。
#[cfg(feature = "smp")]
static IDLE_MASK: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "smp")]
static WAKE_CURSOR: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "smp")]
#[inline]
fn mark_idle(core: usize) {
    IDLE_MASK.fetch_or(1usize << core, Ordering::Release);
}
#[cfg(feature = "smp")]
#[inline]
fn clear_idle(core: usize) {
    // A kicker may already have claimed (and thus cleared) our bit in
    // `kick_idle_core`, and under load we often never published it at all.  A
    // relaxed shared read is far cheaper than an unconditional RMW, which takes
    // this one globally shared line exclusive on every single scheduler turn.
    let bit = 1usize << core;
    if IDLE_MASK.load(Ordering::Relaxed) & bit != 0 {
        IDLE_MASK.fetch_and(!bit, Ordering::Release);
    }
}

/// ★[降税] 新 fork 落核:O(1) 无锁轮转分发。旧 pick_lightest_core 每次 fork/wake 都 try-lock
///   遍历全部 MAX_PROCESSORS 个核的 task_queue 读 local_len(O(N) 锁流量),8 核放大成热路径瓶颈。
///   编译是任务饱和负载,各核恒有活,精确挑"最闲核"收益趋零;轮转到下一个核即可让 fork 出的 rustc
///   均匀铺满 8 核。只读一个全局原子游标,零锁零跨核访问。返回 my_id 的下一个核(单核时即 my_id)。
#[cfg(feature = "smp")]
#[inline]
fn next_rr_core(my_id: usize) -> usize {
    // ★[决赛·单核修复] 用【真实在线核数 nr_cpus()】而非编译常量 MAX_PROCESSORS(=8)轮转。官方 RV 评测机
    //   跑 `-smp 1`(FDT cpus=1),而内核编 SMP=8——若按 MAX_PROCESSORS 轮转,新 fork/首个 init 会被撒到
    //   核 1-7 的【不可偷本地队列】,可只有核 0 在跑 → 任务永久搁浅(实测 RV -smp1:init Ready 从不执行)。
    let ncpu = crate::mm::nr_cpus();
    if ncpu <= 1 {
        return my_id; // 单核:一律留本核(核 0),绝不外撒。
    }
    // 轮转到 my_id 之后的某个在线核(偏移 1..ncpu),让新 fork 离开本核、铺开到别核。
    // 游标属于当前 hart：全局 Atomic 在多核 cargo/rustc 并发 fork 下
    // 会成为每次新进程都要独占的 cache line。per-CPU 轮转仍从
    // my_id+1 起均匀覆盖所有在线核，放置语义不变。
    let step = 1
        + (current_processor()
            .placement_cursor
            .fetch_add(1, Ordering::Relaxed)
            % (ncpu - 1));
    (my_id + step) % ncpu
}

/// ★[唤醒投递] 挂起唤醒(boost 且非新生)的落核:O(N) try-lock 负载感知,挑明显更闲的核(迟滞≥2),
///   否则留本核保缓存亲和。轮转(next_rr_core)只用于新 fork 铺开;【唤醒】必须能落到闲核并配
///   Resched IPI 门铃——否则唤醒任务被钉在唤醒者核的不可偷 local 队列(无 IPI 无 kick),该核一旦
///   不回排水口(忙内核任务/WFI 竞态)任务即永久搁浅 → futex 全链丢唤醒总死锁(cargo 0/237)。
///   try_lock 失败的核直接跳过,绝不阻塞;唤醒频率远低于 fork 风暴,O(N) 税可接受。
#[cfg(all(feature = "smp", not(feature = "work_steal")))]
fn pick_lightest_core(my_id: usize) -> usize {
    // ★[决赛·单核修复] 只在【真实在线核】里挑,别把唤醒任务落到不存在的核(-smp1 时核 1-7 队列空但不在跑,
    //   否则 pick 到它们 → 唤醒任务永久搁浅)。同 next_rr_core。
    let ncpu = crate::mm::nr_cpus();
    let mut best = my_id;
    let mut best_load = unsafe {
        PROCESSORS[my_id]
            .try_unwrap_with_mut_task_queue(|q| q.local_len())
            .unwrap_or(usize::MAX)
    };
    for off in 1..ncpu {
        let c = (my_id + off) % ncpu;
        if let Some(l) = unsafe { PROCESSORS[c].try_unwrap_with_mut_task_queue(|q| q.local_len()) }
        {
            // ★[mm 亲和] 迟滞 ≥2 → ≥4:每次跨核迁移都让任务换到另一张页表已冷的核上,
            //   既要切换地址空间根，又丢掉该核为它预热的翻译。编译负载里通常每核已有一个 rustc，
            //   本就一核一个,轻微的队列长度差不值得为之迁移。真正的不均衡仍由 work-stealing
            //   兜底抹平(那是"有核彻底空了"才触发,不是"差一两个任务")。
            if l + 3 < best_load {
                best = c;
                best_load = l;
            }
        }
    }
    best
}

/// 有可偷的活入队时调用:认领一个空闲核(轮转)并 IPI 叫醒它来偷。不叫自己;
/// 认领即清其位 → 该核没再进 idle 不会被重复 IPI(天然限流,不会 IPI 风暴)。
#[cfg(feature = "smp")]
pub fn kick_idle_core(my_id: usize) {
    let others = IDLE_MASK.load(Ordering::Acquire) & !(1usize << my_id);
    if others == 0 {
        return;
    }
    let start = WAKE_CURSOR.fetch_add(1, Ordering::Relaxed);
    let ncpu = crate::mm::nr_cpus();
    for k in 0..ncpu {
        let c = (start + k) % ncpu;
        if others & (1usize << c) != 0 {
            let bit = 1usize << c;
            let old = IDLE_MASK.fetch_and(!bit, Ordering::AcqRel);
            if old & bit != 0 {
                crate::smp::ipi::send_ipi(c, crate::smp::ipi::IpiKind::Resched, 0, 0);
                return;
            }
        }
    }
}
#[cfg(not(feature = "smp"))]
#[inline(always)]
pub fn kick_idle_core(_my_id: usize) {}

pub fn run_until_shutdown() {
    // online 必须表示“能立即处理同步 TLB IPI”，而不只是本地软件中断线已经配置。
    // 启动期若在全局中断仍关闭时提前发布 online，另一核的同步 shootdown 会永久等 ACK；
    // 空闲核也可能带着全局中断关闭状态进入 WFI。先全局开中断，再发布 online，关闭该窗口。
    #[cfg(feature = "smp")]
    unsafe {
        // 启动早期对本地中断源的配置可能在进入调度器前被架构初始化覆盖。
        // online 是同步 TLB shootdown 的可达性承诺，因此必须在发布前就地重申
        // 软件中断使能。RV 置位严格幂等；LA 只在尚无合法同步 IPI 的 pre-online
        // 阶段安全重复（其实现还会清理启动期遗留 pending），运行期不可重复调用。
        Instruction::enable_software_interrupt();
        Instruction::enable_interrupt();
        crate::smp::tlb::mark_hart_online(current_processor().id());
    }
    // ★ 标记调度器/定时器已运行：此后块 IO 可安全用 WFI 等设备（定时器节拍兜底唤醒）。
    #[cfg(feature = "smp")]
    IO_WFI_READY.store(true, Ordering::Release);
    // [T1·空转修复] 连续"空闲且偷不到"计数:STEALABLE!=0 时(生产核 local-first 每8pop才服务一次,
    //   把可偷任务钉在队里)旧逻辑跳过 WFI 死自旋、抢宿主 CPU(MTTCG 下空转核吃满一颗宿主核,
    //   拖慢真正在编译的核)。累计 K 次失败后强制 WFI:mark_idle 后入队方可定向 IPI 叫醒 + 100Hz
    //   定时器兜底重扫(已验证无死锁、~10ms 尾延迟上界)。K 越小越省宿主 CPU、尾延迟略增。
    #[cfg(feature = "smp")]
    const STEAL_FAIL_WFI_THRESHOLD: usize = 64;
    #[cfg(feature = "smp")]
    let mut steal_fail_streak = 0usize;
    loop {
        #[cfg(feature = "smp")]
        let tasks = run_until_idle();
        #[cfg(not(feature = "smp"))]
        let _tasks = run_until_idle();
        #[cfg(feature = "smp")]
        if tasks != 0 {
            steal_fail_streak = 0;
        }
        #[cfg(feature = "smp")]
        if tasks == 0 {
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::inc(crate::diag::perf::Event::Idle);
            // ★ 阶段 1+4 融合:空闲时尝试寻找工作。
            // 优先级顺序:任务 > 拷贝分块(copy chunk) > WFI
            let my_id = current_processor().id();

            // 1. 工作窃取 —— ★ 全内核【唯一活跃】的窃取路径(本核 run_until_idle 返回 0、彻底空闲时触发)。
            //    ★[消融] 整段仅在 work_steal feature 开启时编译:WORK_STEAL=0 编译出【关闭窃取】的对照
            //      内核,空闲核不再从别核兜底捞活、直接落到下面的 WFI,用于 A/B 量化 work-stealing 的净贡献。
            //    口径(README ①「找活与窃取」②「三级队列」两图与此严格一致,改动务必同步两图):
            //      · 数量:一次【批量】偷最多 STEAL_BATCH_SIZE=8 个 —— 不是 1 个;偷单个的
            //              steal_one_task() 自 R2 解耦后已移除(见本文件上方「历史经验」注释块)。
            //      · 选核:从 my_id+1 起【环形扫描、命中第一个有可偷任务的核】即偷,并非挑"最忙核"
            //              (错峰起点避免空闲核齐刷锤同一核的队列锁;见下 for off in 1..ncpu)。
            //      · 取端:从受害核可偷队列【队尾 pop_back】(所有者从队头 pop_front,头尾分离减争用)。
            #[cfg(feature = "work_steal")]
            {
                const STEAL_BATCH_SIZE: usize = 8;
                let ncpu = crate::mm::nr_cpus();
                let mut stole_task = false;
                // 无任何可偷任务时直接进 WFI，不再由每个 timer tick
                // 对所有受害核的 runqueue 做空 try-lock。
                if crate::processor::processor::STEALABLE_RUNNABLES.load(Ordering::Relaxed) != 0 {
                    // ★ 错峰起点：从 my_id+1 环形扫描，避免多个空闲核齐刷锤 core0 的队列锁。
                    for off in 1..ncpu {
                        #[cfg(feature = "perfdiag")]
                        crate::diag::perf::inc(crate::diag::perf::Event::StealScan);
                        let other_id = (my_id + off) % ncpu;
                        unsafe {
                            // 使用 try_unwrap 以安全地跳过 task_queue 为 None 的处理器
                            if let Some(stolen) = crate::processor::processor::PROCESSORS[other_id]
                                .try_unwrap_with_mut_task_queue(|q| {
                                    // 固定上限批量不应在 idle 调度热路径访问全局堆分配器；
                                    // 用栈上 Option 数组暂存，既保持“先释放受害队列锁、再拿
                                    // 本地队列锁”的锁序，也消除每次成功/失败窃取的 alloc/free。
                                    let mut batch: [Option<(Option<Weak<TaskBlock>>, Runnable)>;
                                        STEAL_BATCH_SIZE] = core::array::from_fn(|_| None);
                                    let mut count = 0usize;
                                    while count < STEAL_BATCH_SIZE {
                                        match q.pop_stealable_back() {
                                            Some(r) => {
                                                batch[count] = Some(r);
                                                count += 1;
                                            }
                                            None => break,
                                        }
                                    }
                                    (batch, count)
                                })
                            {
                                let (mut batch, count) = stolen;
                                if count != 0 {
                                    #[cfg(feature = "perfdiag")]
                                    {
                                        crate::diag::perf::inc(crate::diag::perf::Event::StealHit);
                                        crate::diag::perf::add(
                                            crate::diag::perf::Event::StealTask,
                                            count,
                                        );
                                    }
                                    current_processor().unwrap_with_mut_task_queue(|q| {
                                        for (index, slot) in batch[..count].iter_mut().enumerate() {
                                            let (task, r) = slot.take().expect("stolen batch hole");
                                            // 当前核只私有一项以保证马上有活可跑；其余项保留
                                            // 已验证的 stealable 身份，让其他空闲核继续扇出。
                                            // 绝不从 local 反推可迁移性，故不触碰 affinity/pinned。
                                            q.push_back(r, task, index != 0, 0);
                                        }
                                    });
                                    if count > 1 {
                                        #[cfg(feature = "perfdiag")]
                                        crate::diag::perf::add(
                                            crate::diag::perf::Event::StealRedistributed,
                                            count - 1,
                                        );
                                        // 必须在释放本地 runqueue 锁后发门铃；被唤醒者可立即
                                        // 取得余下 stealable，且不会形成 runqueue 锁嵌套。
                                        kick_idle_core(my_id);
                                    }
                                    stole_task = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                if stole_task {
                    steal_fail_streak = 0;
                    continue;
                }
            }

            // [T1·空转修复] 到此=本轮既没跑本地任务、也没偷到 → 连续空闲失败 +1;累计到阈值强制 WFI。
            steal_fail_streak = steal_fail_streak.saturating_add(1);
            let force_wfi = steal_fail_streak >= STEAL_FAIL_WFI_THRESHOLD;

            // 2. 无事可做——进入 WFI(等待中断)
            if !os_is_shutting_down() {
                // ★[降税·缓存行] 先用【本地】检查判断是否真有可能进 WFI，只有那时才
                //   去碰全局 IDLE_MASK。旧代码无条件 mark_idle+clear_idle，而 BuildStorm
                //   是饱和负载、队列几乎恒非空 → 核从不真正入睡，却每轮调度都在同一条
                //   全局缓存行上做两次争用 RMW。perfdiag 实测 `clear_idle` 独占 40.9%
                //   的内核 PC 采样（8 核 ping-pong 一条线），纯属白烧。
                //   有活干时不发布 idle 位是安全的：我们不睡，本就不需要别人敲门。
                let idle_candidate = current_processor().unwrap_with_task_queue(|q| q.len() == 0);
                #[cfg(feature = "work_steal")]
                let stealable_pre =
                    crate::processor::processor::STEALABLE_RUNNABLES.load(Ordering::Acquire) != 0;
                #[cfg(not(feature = "work_steal"))]
                let stealable_pre = false;
                if idle_candidate && (!stealable_pre || force_wfi) {
                    // [#1] 进 WFI 前置空闲位,好让入队方能定向 IPI 叫醒我;醒来即清位。
                    //   (set-idle 与入队之间若有丢唤醒,定时器节拍兜底,不会永睡。)
                    mark_idle(my_id);
                    // [删·perfdiag] 原先这里有一段 (b1) 探针：过 1/16 闸门后遍历所有
                    //   别核的 runqueue（try_lock）统计"睡下那一刻全局还有多少 runnable"，
                    //   再配 record_idle_entry / record_idle_duration 打直方图。
                    //   **(b1) 本轮已定案不修**：进 WFI 时 runnable>0 确实占 27.59% 的
                    //   采样，但换算成墙钟只有 0.2–0.4%（1–2 秒 / 594.7 秒窗口），不值得
                    //   为它改调度器。继续采集只剩噪声与 idle 路径上的跨核 try_lock 开销，
                    //   故整段连同两个 record_* 一并删除。
                    //   仍需要空闲率时看 `[PX] idle pctx100=`（由 processor::runq_probe
                    //   的 record_core_occupancy 供数，两个标量，无跨核遍历）。
                    // 发布 idle 后再检查一次队列，闭合“首次排空后、idle 位发布前”
                    // 的无门铃窗口；若工作已到达则直接回调度循环。
                    let queue_empty = current_processor().unwrap_with_task_queue(|q| q.len() == 0);
                    // 还要复查远端可偷队列：生产者可能恰在本核完成第一次 steal 扫描后、
                    // mark_idle 前入队；那一刻看不到本核 idle 位，kick 不会敲门。只检查本地
                    // 队列会让本核错误 WFI 到下一拍。发布 idle 后重读全局非空提示即可闭合该窗。
                    #[cfg(feature = "work_steal")]
                    let remote_work = crate::processor::processor::STEALABLE_RUNNABLES
                        .load(Ordering::Acquire)
                        != 0;
                    #[cfg(not(feature = "work_steal"))]
                    let remote_work = false;
                    if queue_empty && (!remote_work || force_wfi) && !os_is_shutting_down() {
                        // lazy-TLB 可能让批内最后一个任务切出后仍驻留用户根。进 WFI 长睡前
                        // 主动回内核根并清 parked；地址空间同步销毁取得远端 ACK 后即可立即还帧，
                        // 因而睡眠核绝不能继续持有游离用户根。未启用 lazytlb 的构建在此为 no-op。
                        // [2026-07-26 删探针] 睡前 WFI_WITH/NO_WORK/FORCED 三计数已删:
                        //   问题已有答案(99.98% 睡前真没活),且入口条件决定 WITH 恒等 FORCED。
                        //   睡眠时长/唤醒来源直方图保留——按事件计,无 S9 缺陷,仍在观察名单上。
                        crate::smp::tlb::unpark_to_kernel_if_needed();
                        // 显式 diag 取证构建量"睡了多久 + 醒来时有没有活在等"；正式
                        // 路径只执行 WFI，不读时钟、不探测队列、不做原子记账。
                        #[cfg(feature = "diag")]
                        let wfi_t0 = crate::timer::get_current_time_us();
                        #[cfg(feature = "diag")]
                        let tick_t0 = crate::fs::procfs::interrupt::timer_irq_here();
                        Instruction::wait_for_interrupt();
                        #[cfg(feature = "diag")]
                        {
                            // ★本核 local/rt 队列也要看：亲和落核与非 boost 重入队进的是
                            //   local，只读 STEALABLE_RUNNABLES 会系统性低估"醒来有活"。
                            // try_ 版：拿不到锁就当"看不出来"记 false，绝不在这里等锁。
                            let local_work = current_processor()
                                .try_unwrap_with_mut_task_queue(|q| q.len() != 0)
                                .unwrap_or(false);
                            #[cfg(feature = "work_steal")]
                            let work_now = local_work
                                || crate::processor::processor::STEALABLE_RUNNABLES
                                    .load(Ordering::Acquire)
                                    != 0;
                            #[cfg(not(feature = "work_steal"))]
                            let work_now = local_work;
                            crate::diag::wide::record_wfi_sleep(
                                crate::timer::get_current_time_us().wrapping_sub(wfi_t0),
                                work_now,
                            );
                            crate::diag::wide::record_wfi_wake_source(
                                crate::fs::procfs::interrupt::timer_irq_here() != tick_t0,
                                work_now,
                            );
                        }
                        steal_fail_streak = 0;
                    }
                    clear_idle(my_id);
                }
            }
        }

        if os_is_shutting_down() {
            break;
        }
    }
}
