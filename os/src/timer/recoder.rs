use core::time::Duration;

use hal::println;

use super::get_current_time_duration;

/// 用于统计任务及内核执行过程中各类时间开销的记录器。
/// 待办：CPU 占用、IO/网络耗时、睡眠等待等不同语义的时间应分开计量。
pub struct TimeRecorder {
    /// 在用户态累计消耗的时间
    user_time: Duration,
    /// 在内核态累计消耗的时间
    kernel_time: Duration,
    /// 本轮进入内核态的起始时刻
    kernel_start: Duration,
    /// 本轮进入用户态的起始时刻
    user_start: Duration,
    /// 本轮被 executor 切入的起始时刻。它与 kernel_start 分离：后者会在每次
    /// 用户陷入时更新，不能用来代表整个调度驻留段（其中还包含用户态执行）。
    switch_start: Duration,
    /// 父任务需要把子任务消耗的时间一并归集进来
    /// 子任务在用户态的累计时间
    child_user_time: Duration,
    /// 子任务在内核态的累计时间
    child_kernel_time: Duration,
}

impl TimeRecorder {
    /// 以全零时间构造一个常量 TimeRecorder
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/timer/recoder.rs
    pub const fn new() -> Self {
        Self {
            user_time: Duration::ZERO,
            kernel_time: Duration::ZERO,
            kernel_start: Duration::ZERO,
            user_start: Duration::ZERO,
            switch_start: Duration::ZERO,
            child_user_time: Duration::ZERO,
            child_kernel_time: Duration::ZERO,
        }
    }
    /// 以元组形式返回（用户态时间，内核态时间）
    pub fn time_pair(&self) -> (Duration, Duration) {
        (self.user_time, self.kernel_time)
    }
    /// 以元组形式返回（子任务用户态时间，子任务内核态时间）
    pub fn child_time_pair(&self) -> (Duration, Duration) {
        (self.child_user_time, self.child_kernel_time)
    }

    #[inline]
    /// 读取用户态累计时间
    pub fn user_time(&self) -> Duration {
        self.user_time
    }
    #[inline]
    /// 读取内核态累计时间
    pub fn kernel_time(&self) -> Duration {
        self.kernel_time
    }
    /// Kernel CPU time including the currently executing, not-yet-settled
    /// kernel segment.  This is valid only while the owning task is running in
    /// kernel context and is used by sparse perf diagnostics.
    #[cfg(feature = "perfdiag")]
    pub fn live_kernel_time(&self) -> Duration {
        self.kernel_time + get_current_time_duration().saturating_sub(self.kernel_start)
    }
    /// 统计 CPU 占用所需的时间：内核态与用户态之和
    pub fn processor_time(&self) -> Duration {
        self.kernel_time + self.user_time
    }
    /// 刷新用户态计时的起点
    pub fn update_user_start(&mut self, user_start: Duration) {
        self.user_start = user_start;
    }
    /// 父任务据此累加子任务消耗的时间
    pub fn update_child_time(
        &mut self,
        (child_user_time, child_kernel_time): (Duration, Duration),
    ) {
        self.child_user_time += child_user_time;
        self.child_kernel_time += child_kernel_time;
    }
    /// 任务被切入时调用，记下内核态计时起点
    #[inline]
    pub fn record_switch_in(&mut self) {
        let switch_in_at = get_current_time_duration();
        self.kernel_start = switch_in_at;
        self.switch_start = switch_in_at;
    }
    /// 任务被切出时调用，累加最后一段内核态耗时，并返回从 executor 切入至今的
    /// 完整 CPU 驻留时长（用户态 + 内核态）供 cgroup/vruntime 计费复用。
    ///
    /// 旧实现返回 `switch_out_at - kernel_start`；kernel_start 在用户陷入时会被覆盖，
    /// 因而一次 4ms 用户时间片最终只记了末尾 trap handler 的几微秒，CPU 密集任务几乎
    /// 不增长 vruntime，也使 CPU quota 严重少计。独立 switch_start 后语义才与调度驻留一致。
    #[inline]
    pub fn record_switch_out(&mut self) -> Duration {
        let switch_out_at = get_current_time_duration();
        let elapsed_in_kernel = switch_out_at.saturating_sub(self.kernel_start);
        self.kernel_time += elapsed_in_kernel;
        switch_out_at.saturating_sub(self.switch_start)
    }
    /// 陷入内核（用户态切换到内核态）时调用
    #[inline]
    pub fn record_trap(&mut self) {
        let trap_at = get_current_time_duration();
        self.kernel_start = trap_at;
        let elapsed_in_user = trap_at.saturating_sub(self.user_start);
        self.user_time += elapsed_in_user;
    }
    /// 陷出返回（内核态切换回用户态）时调用
    #[inline]
    pub fn record_trap_return(&mut self) {
        let trap_return_at = get_current_time_duration();
        // ★ 修复:本段内核态耗时应自【陷入时刻 kernel_start】起算;原写 user_start 会把上一段用户态
        //   时间重复并入 kernel_time,污染 times()/rusage 的用户/内核态拆分。
        let elapsed_in_kernel = trap_return_at.saturating_sub(self.kernel_start);
        self.kernel_time += elapsed_in_kernel;
        self.user_start = trap_return_at;
    }
}
