//! 零窗口探测（Persist Timer）
//!
//! ★ Phase 0 重写：完整实现 persist timer
//! 职责：snd_wnd=0 时的 persist 定时器、发送 1 字节探测包
//! 依赖：timer_wheel, wire_util
//!
//! RFC 1122:
//!   当发送方的发送窗口为零时，必须定期发送窗口探测，
//!   以便检测接收方窗口何时重新打开。探测包可以是
//!   1 字节数据（超出窗口的数据），触发接收方回复 ACK（携带最新窗口）。

use crate::net::tcp::{TcpConnState, TcpFsmState, MAX_PERSIST_COUNT, TCP_MSS};

/// Persist 最大间隔（微秒）：60s
const PERSIST_MAX_US: u64 = 60_000_000;

/// 初始 persist 间隔基数（微秒）
const PERSIST_BASE_US: u64 = 200_000; // 200ms

/// 检查是否需要启动 persist timer
pub fn should_start_persist(core: &TcpConnState) -> bool {
    core.snd_wnd == 0 && core.state.is_connected() && !core.persist_active
}

/// 计算 persist 定时器间隔（max(RTO, 200ms)，封顶 60s）
/// ★ 简化版：取 max(RTO, 200ms)，上限 60s（无指数退避）
pub fn persist_interval_us(core: &TcpConnState) -> u64 {
    let base = ((core.rto as u64) * 1000).max(PERSIST_BASE_US);
    base.min(PERSIST_MAX_US)
}

/// Persist timer 超时回调
/// 返回 true 表示需要发送探测包（egress_pending 已设置）
/// 返回 false 表示窗口已恢复或连接已关闭（超过最大探测次数仅封顶计数，仍返回 true 持续探测）
pub fn on_persist_timeout(core: &mut TcpConnState) -> bool {
    if core.snd_wnd == 0 && core.state.is_connected() {
        core.persist_count += 1;
        if core.persist_count > MAX_PERSIST_COUNT {
            // ★[修复零窗口死锁] 连接仍存活时【绝不放弃】、持续探测:退避已封顶 60s,稳态每 60s 一个
            //   1 字节探测,代价极低。放弃会丢掉最后的 liveness 来源——高压并行下接收端 rx_buf 被乱序
            //   填满、通告窗口 0,若发送端停止探测,则窗口重开后无人知晓 → 全核永久阻塞(heartbeat 实测
            //   -P16 死锁)。封顶计数防溢出,但保持探测直到对端窗口重开或连接关闭。
            core.persist_count = MAX_PERSIST_COUNT;
        }
        log::info!(
            "[Persist] conn zero-window probe triggered, snd_una={}, count={}",
            core.snd_una,
            core.persist_count
        );
        true
    } else {
        // 窗口已恢复或连接已关闭，停止 persist
        core.persist_active = false;
        core.persist_count = 0;
        false
    }
}
