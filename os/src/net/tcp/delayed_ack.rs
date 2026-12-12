//! 延迟 ACK 逻辑
//!
//! 职责：ACK 合并策略、200ms 超时、批量 ACK（loopback 下每 4 包 1 ACK）
//! 依赖：timer_wheel
//!
//! ★ loopback 场景：延迟几乎为零，每 4 个数据包才回一个 ACK
//!   大幅减少 loopback 帧数，降低 NetIrqTask 负载

use crate::net::tcp::{TcpConnState, TcpFsmState};
use crate::net::timer_wheel::TimerKind;

/// 延迟 ACK 超时（微秒）：200ms
const DELAYED_ACK_TIMEOUT_US: u64 = 200_000;

/// ★ ACK 合批阈值：接收到这么多数据包后才发一个 ACK
/// loopback 场景下延迟为零，可以安全地批量 ACK
pub const DELAYED_ACK_BATCH_SIZE: u32 = 4;

/// 检查是否应该立即发送延迟 ACK
/// ★ 批量模式：只有达到 BATCH_SIZE 或 200ms 超时才发送
pub fn should_flush_delayed_ack(core: &TcpConnState) -> bool {
    core.delayed_ack_pending
        && (core.delayed_ack_count >= DELAYED_ACK_BATCH_SIZE || core.delayed_ack_count == 0)
    // count==0 表示非数据包触发（如 FIN）
}

/// 标记需要延迟 ACK
pub fn schedule_delayed_ack(core: &mut TcpConnState) {
    core.delayed_ack_count += 1;
    core.delayed_ack_pending = true;
}

/// 清除延迟 ACK 标记
pub fn clear_delayed_ack(core: &mut TcpConnState) {
    core.delayed_ack_pending = false;
    core.delayed_ack_count = 0;
}

/// 延迟 ACK 超时回调
pub fn on_delayed_ack_timeout(core: &mut TcpConnState) -> bool {
    if core.delayed_ack_pending && core.state != TcpFsmState::Closed {
        core.delayed_ack_pending = false;
        true // 需要发送 ACK
    } else {
        false
    }
}

/// 获取延迟 ACK 定时器超时值
pub fn delayed_ack_timeout_us() -> u64 {
    DELAYED_ACK_TIMEOUT_US
}
