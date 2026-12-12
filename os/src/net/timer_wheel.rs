//! O(1) 定时器轮
//!
//! 职责：定时器调度/到期检测
//! 依赖：无外部依赖
//! 禁止：任何连接/协议逻辑
//!
//! ★ Phase 3.2 规划：分层时间轮（Hierarchical Timing Wheel）
//! ─────────────────────────────────────────────────────────────
//! 当前实现：排序 VecDeque，插入 O(n)，到期检测 O(1)
//! 目标实现：4 层分层时间轮（类似 Linux 内核），插入 O(1)
//!   - Level 0: 256 slots × 1ms = 256ms
//!   - Level 1: 64 slots × 256ms = 16.384s
//!   - Level 2: 64 slots × 16.384s = 17.47min
//!   - Level 3: 64 slots × 17.47min = 18.6h
//! 优势：定时器数量多时（>100），插入性能从 O(n) 提升到 O(1)
//! 风险：当前 TCP 连接数通常 <50，排序 VecDeque 足够高效
//! 决策：暂不实现，待连接数显著增长后评估

use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicU64, Ordering};

/// 定时器类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerKind {
    /// 重传定时器
    Retransmit,
    /// TimeWait 超时
    TimeWait,
    /// 零窗口探测（Persist）
    Persist,
    /// 延迟 ACK
    DelayedAck,
}

/// 定时器条目
#[derive(Debug, Clone, Copy)]
pub struct TimerSlot {
    /// 关联的连接 ID
    pub conn_id: u64,
    /// 定时器类型
    pub timer_type: TimerKind,
    /// 到期时间（微秒）
    pub expires_at: u64,
}

/// 简单的定时器轮实现
/// 当前实现：按到期时间排序的 VecDeque（插入 O(n)、到期检测 O(1)，见模块头注释；分层时间轮为 Phase 3.2 规划）
pub struct TimingWheel {
    /// 已调度的定时器（按到期时间排序的 VecDeque，插入排序维持有序）
    timers: spin::Mutex<VecDeque<TimerSlot>>,
    /// 下一个到期时间（用于快速判断是否有到期定时器）
    next_expiry: AtomicU64,
}

const TIMER_WHEEL_NONE: u64 = u64::MAX;

impl TimingWheel {
    /// 创建空的定时器轮
    pub fn new() -> Self {
        Self {
            timers: spin::Mutex::new(VecDeque::new()),
            next_expiry: AtomicU64::new(TIMER_WHEEL_NONE),
        }
    }

    /// 调度一个定时器
    /// ★ 先取消同 (conn_id, timer_type) 的旧定时器，再插入新条目
    /// 防止 retransmit/timer 不断追加导致累积过期风暴
    pub fn schedule(&self, conn_id: u64, timer_type: TimerKind, after_us: u64) {
        let now = crate::timer::get_current_time_us() as u64;
        let expires_at = now + after_us;
        let entry = TimerSlot {
            conn_id,
            timer_type,
            expires_at,
        };

        let mut timers = self.timers.lock();
        // ★ 先移除该 conn 的旧定时器（cancel），再插入新条目
        timers.retain(|t| !(t.conn_id == conn_id && t.timer_type == timer_type));
        // 插入排序：保持按到期时间有序
        let pos = timers
            .iter()
            .position(|t| t.expires_at > expires_at)
            .unwrap_or(timers.len());
        timers.insert(pos, entry);

        // 更新最小到期时间
        if expires_at < self.next_expiry.load(Ordering::Acquire) {
            self.next_expiry.store(expires_at, Ordering::Release);
        }
    }

    /// 取消某个连接的特定类型定时器
    pub fn cancel(&self, conn_id: u64, timer_type: TimerKind) {
        let mut timers = self.timers.lock();
        timers.retain(|t| !(t.conn_id == conn_id && t.timer_type == timer_type));
        // 重新计算 next_expiry
        let min = timers
            .iter()
            .map(|t| t.expires_at)
            .min()
            .unwrap_or(TIMER_WHEEL_NONE);
        self.next_expiry.store(min, Ordering::Release);
    }

    /// 取消某个连接的所有定时器
    pub fn cancel_all(&self, conn_id: u64) {
        let mut timers = self.timers.lock();
        timers.retain(|t| t.conn_id != conn_id);
        let min = timers
            .iter()
            .map(|t| t.expires_at)
            .min()
            .unwrap_or(TIMER_WHEEL_NONE);
        self.next_expiry.store(min, Ordering::Release);
    }

    /// 检查并返回所有已到期的定时器
    pub fn check_expired(&self) -> alloc::vec::Vec<TimerSlot> {
        let now = crate::timer::get_current_time_us() as u64;
        // 快速路径：没有到期定时器
        if now < self.next_expiry.load(Ordering::Acquire) {
            return alloc::vec::Vec::new();
        }

        let mut timers = self.timers.lock();
        let mut expired = alloc::vec::Vec::new();

        while let Some(front) = timers.front() {
            if front.expires_at <= now {
                expired.push(timers.pop_front().unwrap());
            } else {
                break;
            }
        }

        // 更新 next_expiry
        let min = timers
            .iter()
            .map(|t| t.expires_at)
            .min()
            .unwrap_or(TIMER_WHEEL_NONE);
        self.next_expiry.store(min, Ordering::Release);

        expired
    }

    /// 检查是否有某个连接的特定类型定时器
    pub fn has_timer(&self, conn_id: u64, timer_type: TimerKind) -> bool {
        let timers = self.timers.lock();
        timers
            .iter()
            .any(|t| t.conn_id == conn_id && t.timer_type == timer_type)
    }

    /// ★ 距最近到期定时器还有多少微秒（None=无定时器；已过期返回 Some(0)）。
    /// 供事件驱动的 NetIrqTask 决定"挂起到下一个网络定时器 deadline"——取代旧的靠忙轮询发现定时器。
    pub fn next_expiry_after_us(&self) -> Option<u64> {
        let ne = self.next_expiry.load(Ordering::Acquire);
        if ne == TIMER_WHEEL_NONE {
            return None;
        }
        let now = crate::timer::get_current_time_us() as u64;
        Some(ne.saturating_sub(now))
    }
}
