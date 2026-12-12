//! 拥塞控制算法
//!
//! 职责：慢启动 / 拥塞避免 / 快重传 / 快恢复 / cwnd 更新
//! 依赖：tcp/mod.rs 的 TcpConnState
//! 禁止：状态转换逻辑、帧构建

use crate::net::tcp::{TcpConnState, TCP_MSS};

/// 收到新的 ACK 时调用
pub fn on_ack_received(core: &mut TcpConnState, ack: u32, rtt_us: u64) {
    // 更新 RTT 估计（非零 rtt_us 由 state_machine 中直接调用 update_rtt）
    if rtt_us > 0 {
        super::retransmit::update_rtt(core, rtt_us);
    }

    if core.cwnd < core.ssthresh {
        // 慢启动：每个 ACK 增加 MSS
        core.cwnd += TCP_MSS as u32;
    } else {
        // 拥塞避免：每个 ACK 增加 MSS^2/cwnd
        core.cwnd += (TCP_MSS as u32 * TCP_MSS as u32) / core.cwnd;
    }

    // cwnd 上限
    core.cwnd = core.cwnd.min(u32::MAX / 2);
}

/// 收到重复 ACK 时调用
pub fn on_dup_ack(core: &mut TcpConnState) {
    core.dup_ack_count += 1;
    if core.dup_ack_count >= 3 && !core.in_fast_recovery {
        on_fast_retransmit(core);
    }
}

/// 超时重传时调用
pub fn on_timeout(core: &mut TcpConnState) {
    // 超时：回到慢启动
    core.ssthresh = core.cwnd / 2;
    if core.ssthresh < TCP_MSS as u32 * 2 {
        core.ssthresh = TCP_MSS as u32 * 2;
    }
    core.cwnd = TCP_MSS as u32; // 回到 1 MSS
    core.dup_ack_count = 0;
    core.in_fast_recovery = false;

    // 指数退避 RTO
    core.rto = (core.rto * 2).min(60_000); // 最大 60s
}

/// 快重传时调用
pub fn on_fast_retransmit(core: &mut TcpConnState) {
    // 快重传 + 快恢复
    core.ssthresh = core.cwnd / 2;
    if core.ssthresh < TCP_MSS as u32 * 2 {
        core.ssthresh = TCP_MSS as u32 * 2;
    }
    // 快恢复：cwnd = ssthresh + 3*MSS
    core.cwnd = core.ssthresh + 3 * TCP_MSS as u32;
    core.in_fast_recovery = true;
}
