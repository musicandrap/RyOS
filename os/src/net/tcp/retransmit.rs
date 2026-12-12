//! 重传与 RTO 计算
//!
//! 职责：RTO 计算（SRTT/RTTVAR）、重传触发、指数退避
//! 依赖：tcp/mod.rs 的 TcpConnState, timer_wheel
//! 禁止：状态转换、帧构建
//!
//! ★ Phase 1.3: 重传从 sent_queue 读取，而非 tx_buf

use crate::net::tcp::{TcpConnState, TcpConnection, TcpFsmState, MAX_RETRANSMIT, TCP_MSS};
use crate::net::timer_wheel::TimerKind;
use alloc::sync::Arc;

/// RFC 6298 RTO 计算
/// α = 1/8, β = 1/4
const ALPHA: u32 = 8;
const BETA: u32 = 4;
const G: u32 = 1;

/// 初始 RTO（毫秒）
const INITIAL_RTO_MS: u32 = 1000;
/// 最小 RTO（毫秒）
const MIN_RTO_MS: u32 = 200;

/// 更新 RTT 估计和 RTO
pub fn update_rtt(core: &mut TcpConnState, rtt_us: u64) {
    let rtt_ms = (rtt_us / 1000) as u32;
    if rtt_ms == 0 {
        return;
    }

    if core.srtt == 0 {
        core.srtt = rtt_ms;
        core.rttvar = rtt_ms / 2;
    } else {
        let diff = if core.srtt > rtt_ms {
            core.srtt - rtt_ms
        } else {
            rtt_ms - core.srtt
        };
        core.rttvar = core.rttvar - core.rttvar / BETA + diff / BETA;
        core.srtt = core.srtt - core.srtt / ALPHA + rtt_ms / ALPHA;
    }

    let rto = core.srtt + core.rttvar * 4;
    core.rto = rto.max(MIN_RTO_MS).min(60_000);
}

/// 重传一个段
/// ★ Phase 1.3: 从 sent_queue 获取已发送但未确认的数据，而非 tx_buf
/// 在 SoftIRQ 定时器到期时调用
/// 返回 true = 放弃连接（超过最大重传次数），false = 正常重传
pub fn retransmit_segment(conn: &Arc<super::TcpConnection>) -> bool {
    let mut core = conn.core.lock();

    // ★ RFC 6298 §5.5: 检查最大重传次数
    core.retransmit_count += 1;
    if core.retransmit_count > MAX_RETRANSMIT {
        log::warn!(
            "[TCP] conn {} retransmit_count={} > MAX_RETRANSMIT={}, giving up",
            conn.conn_id,
            core.retransmit_count,
            MAX_RETRANSMIT
        );
        core.state = TcpFsmState::Closed;
        drop(core);
        // 唤醒等待的读写端，让它们收到错误
        conn.request_read_wake();
        conn.write_waker.wake();
        return true; // 放弃连接
    }

    // ★ Bug #69: 如果已经 shutdown_wr 且不在需要 FIN 重传的状态，跳过数据重传
    // 正确语义：shutdown_wr 表示应用层已结束写操作，不再有新数据需要发送。
    // 对于 Established/CloseWait 状态：
    //   - 如果 snd_all_acked，egress 的 FIN check 会处理状态转换（FinWait1/LastAck）
    //   - 如果 !snd_all_acked，说明有未确认的数据在途，应等待 ACK 而非重传
    //     因为 shutdown 后没有新数据，重传只会浪费带宽并阻碍 FIN 发送
    //   - CloseWait 特殊：对端已 FIN，说明对端不会再 ACK 数据（可能已关闭读端），
    //     此时重传数据毫无意义，应直接进入 FIN 流程
    // 对于 FinWait1/LastAck：需要 FIN 重传能力，不能跳过
    let shutdown_wr = conn
        .shutdown_writing
        .load(core::sync::atomic::Ordering::Acquire);
    if shutdown_wr
        && core.state != super::TcpFsmState::FinWait1
        && core.state != super::TcpFsmState::LastAck
        && core.state != super::TcpFsmState::Closing
    {
        log::info!(
            "[TCP] conn {} retransmit skipped: shutdown_wr=true state={:?}, waiting for ACK or FIN",
            conn.conn_id,
            core.state
        );
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        return false;
    }

    // 拥塞控制：超时处理
    super::congestion::on_timeout(&mut core);

    // FIN 重传
    if core.state == super::TcpFsmState::FinWait1
        || core.state == super::TcpFsmState::LastAck
        || core.state == super::TcpFsmState::Closing
    {
        core.snd_nxt = core.snd_una;
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        log::warn!(
            "[TCP] conn {} FIN retransmit: state={:?} snd_una={}",
            conn.conn_id,
            core.state,
            core.snd_una
        );
        return false;
    }

    // ★ Phase 1.3: 回退 snd_nxt 到 snd_una
    // sent_queue 中的数据段仍然有效，下次 egress 时会重新发送
    // ★ Bug #56: 只在 sent_queue 非空时才回退 snd_nxt
    // sent_queue 为空说明数据还没完全进入 sent_queue（可能还在 egress 循环中）
    // 此时回退 snd_nxt 会导致对端 ACK 被拒绝（ack > snd_nxt 但实际已发送）
    {
        let sent_q_len = conn.sent_queue.lock().len();
        if sent_q_len > 0 {
            core.snd_nxt = core.snd_una;
            // ★[修复零窗口死锁] 标记有未确认数据待重传:egress 据此在接收窗口为 0 时也放行一个段,
            //   重发 [snd_una, ...) 填补对端空洞(重传不受接收窗口限制)。否则零窗口下空洞永不填→死锁。
            core.rexmit_unacked = true;
        }
        // 如果 sent_queue 为空但有 unacked 数据，说明数据在 egress 中
        // 不需要重置 snd_nxt，等待下一轮 poll 处理即可
    }

    // ★ Bug #57: 将 sent_queue 中的数据重新放回 tx_buf 以供 egress 重传
    // egress 循环从 tx_buf 读数据，重传时 tx_buf 已空（数据在 sent_queue 中）
    // 必须将 sent_queue 数据放回 tx_buf 前端，否则重传不会实际发出数据
    {
        let mut sent_q = conn.sent_queue.lock();
        if !sent_q.is_empty() {
            // 收集 sent_queue 中所有待重传的数据
            let mut retrans_data = alloc::vec::Vec::new();
            for seg in sent_q.drain(..) {
                retrans_data.extend_from_slice(&seg.data);
            }
            // 读取 tx_buf 中的新数据（尚未发送的）
            let new_data = {
                let mut tx_buf = conn.tx_buf.lock();
                let mut tmp = alloc::vec::Vec::new();
                if tx_buf.len() > 0 {
                    let mut buf = alloc::vec![0u8; tx_buf.len()];
                    let n = tx_buf.read_slice(&mut buf);
                    tmp.extend_from_slice(&buf[..n]);
                }
                tmp
            };
            // 重建 tx_buf：先写重传数据，再写新数据
            {
                let mut tx_buf = conn.tx_buf.lock();
                // tx_buf 现在应该是空的（刚 read 完），直接按序写入
                if !retrans_data.is_empty() {
                    tx_buf.write_slice(&retrans_data);
                }
                if !new_data.is_empty() {
                    tx_buf.write_slice(&new_data);
                }
            }
        }
        drop(sent_q);
    }

    // Karn 算法：重传时不采样 RTT
    core.rtt_sampled = true;

    conn.egress_pending
        .store(true, core::sync::atomic::Ordering::Release);

    log::warn!(
        "[TCP] conn {} retransmit: snd_una={}, cwnd={}, ssthresh={}, sent_queue_len={}, retransmit_count={}",
        conn.conn_id,
        core.snd_una,
        core.cwnd,
        core.ssthresh,
        conn.sent_queue.lock().len(),
        core.retransmit_count
    );
    false // 正常重传，未放弃
}

/// 清理 sent_queue 中已被 ACK 确认的段
/// ★ Phase 1.3: 在 process_ack 推进 snd_una 后调用
pub fn ack_sent_queue(conn: &Arc<TcpConnection>, new_una: u32) {
    let mut sent_q = conn.sent_queue.lock();
    while let Some(front) = sent_q.front() {
        let seg_end = front.seq.wrapping_add(front.data.len() as u32);
        // 如果此段完全被 new_una 覆盖，移除它
        if super::wrapping_lte(seg_end, new_una) {
            sent_q.pop_front();
        } else {
            break;
        }
    }
}
