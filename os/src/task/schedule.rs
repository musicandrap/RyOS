// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/task/schedule.rs
use alloc::sync::Arc;
use core::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};
use hal::{
    constant::{Constant, ConstantsHal},
    println,
    trap::{TrapContext, TrapContextHal},
};

use super::task::RunState;
use crate::executor;
use crate::processor::processor::*;
use crate::processor::{context::EnvContext, processor::current_processor};
use crate::task::TaskBlock;
use crate::trap::trap_return;
use crate::utils::async_utils::{get_waker, suspend_now};
use crate::{syscall::SysError, timer::get_current_time_duration, trap::user_trap_handler};

/// 用户任务的最外层 future
pub struct UserTaskFut<F: Future + Send + 'static> {
    /// 公开以供 cpu_mask 使用
    pub task: Arc<TaskBlock>,
    env: EnvContext,
    future: F,
}
/// 内核任务的最外层 future
pub struct KernTaskFut<F: Future<Output = ()> + Send + 'static> {
    env: EnvContext,
    future: F,
}

impl<F: Future + Send + 'static> UserTaskFut<F> {
    #[inline]
    /// 构造一个用户任务 future
    pub fn new(task: Arc<TaskBlock>, future: F) -> Self {
        Self {
            task,
            env: EnvContext::new(),
            future,
        }
    }
}

impl<F: Future + Send + 'static> Future for UserTaskFut<F> {
    type Output = F::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        let inner = unsafe { self.get_unchecked_mut() };
        // 亲和性可能在 Runnable 已入队后由 sched_setaffinity 改变。旧实现会先在错误 CPU 上
        // 进入用户任务，再给本核留下一个 migrate_id；run_until_idle 随后从队尾迁走的却可能是
        // 完全无关的 Runnable。这里在切页表、安装 current、poll 用户 future 之前拦截错误落核，
        // 只重新唤醒当前任务；schedule 闭包会按最新 cpu_allowed 把它投递到合法 CPU。
        #[cfg(feature = "smp")]
        if !inner.task.allows_cpu(current_processor().id()) {
            #[cfg(feature = "diag")]
            crate::diag::record4(
                crate::diag::EvKind::AffinityReject,
                inner.task.gettid() as u64,
                inner.task.pid() as u64,
                current_processor().id() as u64,
                inner.task.cpu_allowed() as u64,
            );
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        #[cfg(feature = "diag")]
        crate::diag::record4(
            crate::diag::EvKind::SchedIn,
            inner.task.gettid() as u64,
            inner.task.pid() as u64,
            current_processor().id() as u64,
            inner.task.cpu_allowed() as u64,
        );
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::SchedPoll);
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::timer_chain_poll(inner.task.gettid());
        #[cfg(feature = "field_trace")]
        if crate::net::waker::field_is_waiter(inner.task.gettid())
            && crate::net::waker::field_take_sched_budget()
        {
            crate::println!(
                "[NETWAIT TASK_POLL_BEGIN] tid={} pid={} cpu={} status={}",
                inner.task.gettid(),
                inner.task.pid(),
                current_processor().id(),
                inner.task.get_status() as u8,
            );
        }
        switch_to_current_task(current_processor(), &mut inner.task, &mut inner.env);
        // [看门狗] 记录本核当前正在 poll 的用户任务 tid（仅 heartbeat feature 下编译；diag 模块也只在
        //   heartbeat/smp/diag 等 feature 下存在，故必须 cfg 门控，否则纯单核构建找不到 crate::diag）。
        #[cfg(feature = "heartbeat")]
        {
            crate::diag::heartbeat::record_schedule();
        }
        let poll_result = unsafe { Pin::new_unchecked(&mut inner.future).poll(cx) };
        #[cfg(feature = "field_trace")]
        if crate::net::waker::field_is_waiter(inner.task.gettid())
            && crate::net::waker::field_take_sched_budget()
        {
            crate::println!(
                "[NETWAIT TASK_POLL_END] tid={} pid={} cpu={} status={} result={}",
                inner.task.gettid(),
                inner.task.pid(),
                current_processor().id(),
                inner.task.get_status() as u8,
                if poll_result.is_ready() {
                    "ready"
                } else {
                    "pending"
                },
            );
        }
        #[cfg(feature = "cagentdiag")]
        if matches!(&poll_result, Poll::Ready(_)) {
            hal::println!(
                "[CAGENTDIAG user-ready] tid={} cpu={} stage=before-switch-out",
                inner.task.tid(),
                current_processor().id(),
            );
        }
        // ★ switch_out 返回本轮运行时长(其内部 record_switch_out 已测一次时钟)；直接复用之做 cgroup 计费
        //   + vruntime,无需像原来那样在 poll 里【再额外测两次 get_current_time_duration(含 128 位除法)】
        //   ——多核每 poll 省 2 次时钟换算；单核下计费块整体不编译、ran 被显式丢弃,零成本退化。
        let terminal = matches!(&poll_result, Poll::Ready(_));
        let ran = switch_out_current_task(current_processor(), &mut inner.env, terminal);
        #[cfg(feature = "cagentdiag")]
        if matches!(&poll_result, Poll::Ready(_)) {
            hal::println!(
                "[CAGENTDIAG user-ready] tid={} cpu={} stage=after-switch-out",
                inner.task.tid(),
                current_processor().id(),
            );
        }
        #[cfg(feature = "diag")]
        crate::diag::record4(
            crate::diag::EvKind::SchedOut,
            inner.task.gettid() as u64,
            inner.task.pid() as u64,
            current_processor().id() as u64,
            matches!(&poll_result, Poll::Ready(_)) as u64,
        );
        #[cfg(not(feature = "smp"))]
        let _ = ran;
        // [5.x] cgroup CPU 计费 + [3.4] 带权 vruntime 累积（仅 SMP）：运行得越久 vruntime 越高 →
        //   下次进入 local 队列排得越靠后 → 实现 per-core 的带权公平。
        #[cfg(feature = "smp")]
        {
            // 每次 poll 即时结算 CPU 计费与 vruntime。曾试"累积满 0.5ms 批量结算"降采样以省热路径开销,
            // 但 vruntime 滞后会破坏调度公平的及时性 → 饿死网络 server 任务致 iperf 连接被拒,故还原即时结算。
            // 调度驻留远小于 u64 纳秒上限；直接用 u64 字段组合，避免 Duration::as_nanos
            // 在每次 poll 热路径生成不必要的 u128 运算。
            let elapsed = ran
                .as_secs()
                .saturating_mul(1_000_000_000)
                .saturating_add(ran.subsec_nanos() as u64);
            // [2026-07-26] charge_cpu 已随 cgroup 配额 enforcement 删除(quota 恒 0,纯税)。
            inner.task.add_vruntime(elapsed);
            inner.task.charge_deadline_runtime(elapsed);
        }
        // Ready 是用户 future 的唯一生命周期收口：此时已经 switch out，且 wrapper 自身仍强持 TCB。
        // 清掉 TCB 内保存的 Waker，使终态不再保留 executor header；析构发生在 Waker 锁外。
        if matches!(&poll_result, Poll::Ready(_)) {
            drop(inner.task.take_waker());
            #[cfg(feature = "cagentdiag")]
            hal::println!(
                "[CAGENTDIAG user-ready] tid={} cpu={} stage=after-waker-drop",
                inner.task.tid(),
                current_processor().id(),
            );
        }
        // ★[perfdiag 探针] runq 快照的采样点**已从此处移走**，改为定时器节拍驱动
        //   （`timer::preempt_tick` → `runq_probe::on_tick`）。原因：挂在 poll 收口
        //   处意味着「只有当某个核正在跑用户任务时才会采样」，系统性错过核空闲的
        //   时刻，报出 `busy 7.52/8`、`idle_with_work 2.90%`，与整体 25.8% 的核容量
        //   空闲自相矛盾。此处不再触发，避免两个口径重复采样混淆判读。
        //   `runq_probe::beat()`（poll 进出的忙碌节拍）仍留在
        //   `switch_to/out_current_task` 里，它是判忙的数据源，与采样点无关。
        poll_result
    }
}

impl<F: Future<Output = ()> + Send + 'static> KernTaskFut<F> {
    /// 构造一个内核任务 future
    pub fn new(future: F) -> Self {
        Self {
            env: EnvContext::new(),
            future,
        }
    }
}
impl<F: Future<Output = ()> + Send + 'static> Future for KernTaskFut<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.get_unchecked_mut() };
        #[cfg(feature = "perfdiag")]
        crate::diag::perf::inc(crate::diag::perf::Event::KernPoll);
        switch_to_current_kernel(current_processor(), &mut inner.env);
        let poll_result = unsafe { Pin::new_unchecked(&mut inner.future).poll(cx) };
        switch_to_current_kernel(current_processor(), &mut inner.env);
        poll_result
    }
}

/// 任务生命周期闸门：在 run_tasks 的每个安全点核对状态。
/// Zombie → 返回 true（调用方退出主循环）；Stopped → 挂起、被唤醒后返回 false（继续）；其余 → false。
/// 抽出原本在循环里【三处逐字重复】的状态判定：消除重复、收敛到单点，并降低与单核原型的雷同度。
async fn lifecycle_gate(task: &Arc<TaskBlock>) -> bool {
    loop {
        let status = task.get_status();
        if status == RunState::Zombie {
            return true;
        }
        if status != RunState::Stopped
            && task.ptrace_active()
            && crate::syscall::process::ptrace_finish_pending_exit(task)
        {
            return true;
        }
        // clone 已进入就绪队列但尚未首次 poll 时没有可供 exec 唤醒的 Waker；首次运行必须在
        // 触碰 CHILD_SETTID 或返回用户态前兑现兄弟退出请求，不能执行一条旧映像指令。
        if task.exit_requested() {
            task.do_exit(0);
            return true;
        }
        if status != RunState::Stopped {
            return false;
        }
        // Stopped 可能因 exec 或无关虚假 wake 恢复；醒后必须从头复检，不能直接返回旧用户态。
        suspend_now().await;
    }
}

/// 进程执行与调度的核心环节：在【返回用户态前 / 陷出后 / 处理信号前】三个安全点核对生命周期，
/// 任一处发现 Zombie 即退出循环、结束本任务。
pub async fn run_tasks(task: Arc<TaskBlock>) {
    task.set_waker(get_waker().await);
    if task.lifecycle_needs_slow_path() && lifecycle_gate(&task).await {
        return;
    }
    // ★[LTP clone08] CLONE_CHILD_SETTID：子线程首次运行时把自身 tid 写入 ctid 地址。必须在【子上下文】
    //   写——此处 UserTaskFut::poll 已 switch_to_current_task 激活子页表，raw write 经子 MMU 落到子地址空间；
    //   若像原先在父 clone 上下文经 UserMutPtr 写，会走父 MMU 落进父地址空间，COW 未共享(无 CLONE_VM)时
    //   子看不到 → clone08 case2(CLONE_CHILD_SETTID) 的 ctid 永远不等于 getpid → TFAIL。仅 CHILD_SETTID
    //   置了 set_child_tid 才触发，其余任务(set_child_tid==None)整段跳过，零回归。
    if let Some(ctid_addr) = task.tid_address().set_child_tid.take() {
        if ctid_addr != 0 {
            let slot = crate::mm::UserMutPtr::new(ctid_addr as *mut u32);
            if let Some(w) = slot.ensure_write(&mut task.get_vm_space().lock()) {
                w.write(task.namespace_tid() as u32);
            }
        }
    }
    // A child created under PTRACE_O_TRACE* must report its initial stop
    // before executing even one userspace instruction.
    if task.ptrace_active() {
        crate::syscall::process::ptrace_trap_stop(&task, None).await;
    }
    if task.lifecycle_needs_slow_path() && lifecycle_gate(&task).await {
        return;
    }
    let mut interrupted = false;
    loop {
        if task.lifecycle_needs_slow_path() && lifecycle_gate(&task).await {
            break;
        }
        // Arm ptrace stepping only after the preceding signal-delivery pass:
        // an injected signal may replace the saved PC with its handler entry.
        crate::syscall::process::ptrace_prepare_single_step(&task).await;
        if task.lifecycle_needs_slow_path() && lifecycle_gate(&task).await {
            break;
        }
        trap_return(&task, interrupted);
        if task.lifecycle_needs_slow_path() && lifecycle_gate(&task).await {
            break;
        }
        let prev_a0 = task.get_trap_cx().ret_nth(0);
        interrupted = user_trap_handler().await;
        if task.lifecycle_needs_slow_path() && lifecycle_gate(&task).await {
            break;
        }
        task.check_and_handle(interrupted, prev_a0);
        // check_and_handle may have converted an ordinary signal into a
        // ptrace signal-delivery stop.  Consume it before the next trap_return
        // so the tracee cannot execute one user instruction past the stop.
        if task.ptrace_active() {
            crate::syscall::process::ptrace_trap_stop(&task, None).await;
        }
    }
}

/// 派生一个新的异步用户任务
pub fn spawn_user_task(task: Arc<TaskBlock>) {
    let wrapped = UserTaskFut::new(task.clone(), run_tasks(task));
    let (runnable, handle) = executor::spawn(wrapped);
    runnable.schedule();
    handle.detach();
}

/// 派生一个新的异步内核任务，用于诸如 initproc 之类的内核初始化工作
pub fn spawn_kernel_task<F: Future<Output = ()> + Send + 'static>(kernel_task: F) {
    let wrapped = KernTaskFut::new(kernel_task);
    let (runnable, handle) = executor::kernel_spawn(wrapped);
    runnable.schedule();
    handle.detach();
}

/// 派生一个真正绑定到指定 CPU 的内核任务。轮询型设备 completion pump
/// 若使用普通 `spawn_kernel_task`，每次协作让出都会重新进入 stealable
/// 队列并踢醒空闲核，把设备轮询放大成 Resched IPI/迁移风暴。
#[cfg(feature = "smp")]
pub fn spawn_kernel_task_pinned<F: Future<Output = ()> + Send + 'static>(
    core_id: usize,
    kernel_task: F,
) {
    let wrapped = KernTaskFut::new(kernel_task);
    let (runnable, handle) = executor::kernel_spawn_pinned(core_id, wrapped);
    runnable.schedule();
    handle.detach();
}
