use alloc::sync::Arc;
use core::{
    clone,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use log::info;

use crate::{task::task::TaskBlock, utils::suspend_now};

use super::timer::{Timer, TimerWheelMgr};
use super::{get_current_time_duration, timer::TIMER_MANAGER};

/// 给带超时限制的任务套上的 Future 包装器。
pub struct TimedTaskFut<F: Future + Send + 'static> {
    /// 任务到期的绝对时间点
    expire: Duration,
    /// 实际承载任务逻辑的内部 future
    future: F,
    /// 标记该任务是否已经登记进定时器管理器
    in_manager: bool,
    /// ★ [活锁修复] 立即/已过期超时时，是否已经协作让出过一次。
    ///   见 poll() 注释：select(0)/nanosleep(0) 这类"立即超时"必须先让出一次再返回，
    ///   否则用户态忙轮询会独占整核、饿死同核其他 runnable 任务。
    yielded_once: bool,
    /// CAgent timer 链取证：创建 future 时的用户 tid；0 表示内核任务。
    #[cfg(feature = "cagentdiag")]
    diag_tid: usize,
}

impl<F: Future + Send + 'static> TimedTaskFut<F> {
    /// 新建一个带超时的任务 future。
    pub fn new(deadline: Duration, future: F) -> Self {
        let expire = get_current_time_duration() + deadline;
        Self {
            expire,
            future,
            in_manager: false,
            yielded_once: false,
            #[cfg(feature = "cagentdiag")]
            diag_tid: crate::diag::cagent::current_tid(),
        }
    }
}

/// 带超时任务 future 的执行结果。
pub enum TimedTaskRes<T> {
    /// 任务已超时。
    TimedOut,
    /// 任务正常完成并携带结果。
    OK(T),
}
impl<F: Future + Send + 'static> Future for TimedTaskFut<F> {
    type Output = TimedTaskRes<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        // SAFETY: 既不移动也不替换 self，只是穿透 Pin 取得可变借用以推进内层 future。
        let me = unsafe { self.get_unchecked_mut() };
        let inner_poll = unsafe { Pin::new_unchecked(&mut me.future).poll(cx) };

        // 内层 future 一旦完成就直接透传其结果，不再受超时影响。
        if let Poll::Ready(value) = inner_poll {
            return Poll::Ready(TimedTaskRes::OK(value));
        }

        // 内层仍 Pending：判断是否已经越过截止时刻。
        if get_current_time_duration() < me.expire {
            // 尚未到点：把唤醒器登记进定时器堆（仅首次），到期由定时器叫醒本任务。
            if !me.in_manager {
                #[cfg(feature = "cagentdiag")]
                crate::diag::cagent::timer_chain_arm(me.diag_tid, me.expire);
                let waker_timer = Timer::new_waker_timer(me.expire, cx.waker().clone());
                TIMER_MANAGER.add_timer(waker_timer);
                me.in_manager = true;
            }
            return Poll::Pending;
        }

        // ★ [活锁修复] 首次 poll 就已过期的超时（select(0)/poll(0)/nanosleep(0) 等）：先协作让出
        //   一次（wake_by_ref + Pending），下一次再真正返回 TimedOut。
        //   根因：用户态 `while(!ready) select(0)` 中，select(0) 的 TimedTaskFut 第一次 poll
        //   就 now>=expire → 立即 Ready → run_tasks 循环【从不挂起让出执行器】→ 该任务在
        //   user+syscall 里紧自旋【独占整核】→ 同核其他 runnable 任务（如刚 fork 出、尚未上核的
        //   worker）被饿死 → 多进程屏障永远凑不齐（iozone -t / lmbench 活锁根因）。
        //   语义上 timeout<=now 本就应是一个调度让出点（对齐 Linux：select/nanosleep 是抢占点）。
        //   只影响“首次即过期”这一分支。真实定时等待已经以 Pending 让出过执行器；其 timer
        //   唤醒后 `in_manager=true`，必须直接 Ready，不能再 self-wake 一次制造双倍调度/IPI。
        if !me.in_manager && !me.yielded_once {
            me.yielded_once = true;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::timer_chain_ready(me.diag_tid, me.in_manager);
        Poll::Ready(TimedTaskRes::TimedOut)
    }
}

/// 永不就绪的 future：仅作占位，常与 `TimedTaskFut` 组合实现纯定时等待。
pub struct PendingFut;

impl Future for PendingFut {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<Self::Output> {
        Poll::Pending
    }
}

/// 内核内异步休眠指定时长
pub async fn ksleep(time: Duration) {
    // 用一个永不完成的 future 配上超时包装，到点后即返回。
    let _ = TimedTaskFut::new(time, PendingFut).await;
}

/// 挂起任务直到超时，返回剩余的未用时长
pub async fn suspend_timeout(task: &Arc<TaskBlock>, time_limit: Duration) -> Duration {
    let deadline = get_current_time_duration() + time_limit;
    let waker = task.waker().clone().unwrap();
    TIMER_MANAGER.add_timer(Timer::new_waker_timer(deadline, waker));

    suspend_now().await;

    // 被唤醒后计算尚未耗尽的时长；若已越过 deadline 则视为零。
    deadline
        .checked_sub(get_current_time_duration())
        .unwrap_or(Duration::ZERO)
}
