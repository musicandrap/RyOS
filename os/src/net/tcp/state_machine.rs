//! TCP 状态机
//!
//! 职责：状态转换逻辑、SYN/SYN-ACK/ACK/FIN 处理、RST 响应
//! 依赖：tcp/mod.rs 类型, wire_util
//! 禁止：拥塞控制（委托 congestion.rs）、重传（委托 retransmit.rs）

use crate::net::wire_util::{IpAddress, IpEndpoint, Ipv4Address, TcpSeqNumber};
use alloc::sync::Arc;

use crate::net::tcp::listener::TcpListener;
use crate::net::tcp::{
    wrapping_lte, ConnTuple, OooSegment, TcpConnState, TcpConnection, TcpFsmState, TCP_MSS,
    TIME_WAIT_US,
};
use crate::net::timer_wheel::TimerKind;
use crate::net::waker::WakerCell;
use crate::net::wire_util;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::sys_error::SysError;

/// 入站 TCP 包摘要（从原始帧解析后传入）
#[derive(Debug, Clone)]
pub struct TcpPacket {
    pub src_ip: IpAddress,
    pub dst_ip: IpAddress,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub payload: alloc::vec::Vec<u8>,
}

impl TcpPacket {
    /// 从原始以太网帧解析
    pub fn from_frame(frame: &[u8]) -> Option<Self> {
        use crate::net::wire_util::{
            EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Packet, TcpPacket,
        };

        let eth = EthernetFrame::new_checked(frame).ok()?;
        // ★[IPv6] 按 ethertype 分派解析 IP 头,提取 (源IP, 目的IP, L4 载荷);现仅 IPv4,v6 已剥离(见下)。
        let (src_ip, dst_ip, l4): (IpAddress, IpAddress, &[u8]) = match eth.ethertype() {
            EthernetProtocol::Ipv4 => {
                let ipv4 = Ipv4Packet::new_checked(eth.payload()).ok()?;
                if frame.len() < 34 {
                    return None;
                }
                if frame[23] != 6 {
                    return None;
                } // 6 = TCP protocol number
                (
                    IpAddress::Ipv4(ipv4.src_addr()),
                    IpAddress::Ipv4(ipv4.dst_addr()),
                    ipv4.payload(),
                )
            }
            // ★[简化·IPv6 剥离] v6 帧落 None(顺带修掉旧 v6 臂把未知 next_header 误判成 TCP 的隐患)。
            _ => return None,
        };
        if l4.len() < 20 {
            return None;
        }

        let tcp = TcpPacket::new_checked(l4).ok()?;

        Some(Self {
            src_ip,
            dst_ip,
            src_port: tcp.src_port(),
            dst_port: tcp.dst_port(),
            seq: tcp.seq_number().0 as u32,
            ack: tcp.ack_number().0 as u32,
            flags: {
                let mut f = 0u8;
                if tcp.fin() {
                    f |= wire_util::TcpFlags::FIN;
                }
                if tcp.syn() {
                    f |= wire_util::TcpFlags::SYN;
                }
                if tcp.rst() {
                    f |= wire_util::TcpFlags::RST;
                }
                if tcp.psh() {
                    f |= wire_util::TcpFlags::PSH;
                }
                if tcp.ack() {
                    f |= wire_util::TcpFlags::ACK;
                }
                f
            },
            window: tcp.window_len(),
            payload: tcp.payload().to_vec(),
        })
    }

    /// 获取源端点
    pub fn src_endpoint(&self) -> IpEndpoint {
        IpEndpoint::new(self.src_ip, self.src_port)
    }

    /// 获取目标端点
    pub fn dst_endpoint(&self) -> IpEndpoint {
        IpEndpoint::new(self.dst_ip, self.dst_port)
    }

    /// 是否为 SYN 包
    pub fn is_syn(&self) -> bool {
        (self.flags & wire_util::TcpFlags::SYN) != 0 && (self.flags & wire_util::TcpFlags::ACK) == 0
    }

    /// 是否为 SYN-ACK 包
    pub fn is_syn_ack(&self) -> bool {
        (self.flags & wire_util::TcpFlags::SYN) != 0 && (self.flags & wire_util::TcpFlags::ACK) != 0
    }

    /// 是否为纯 ACK
    pub fn is_pure_ack(&self) -> bool {
        (self.flags & wire_util::TcpFlags::ACK) != 0
            && self.payload.is_empty()
            && (self.flags
                & (wire_util::TcpFlags::SYN | wire_util::TcpFlags::FIN | wire_util::TcpFlags::RST))
                == 0
    }

    /// 是否为 FIN 包
    pub fn is_fin(&self) -> bool {
        (self.flags & wire_util::TcpFlags::FIN) != 0
    }

    /// 是否为 RST 包
    pub fn is_rst(&self) -> bool {
        (self.flags & wire_util::TcpFlags::RST) != 0
    }
}

/// 处理入站 TCP 包
pub fn ingress_tcp(
    conn: &Arc<TcpConnection>,
    packet: &TcpPacket,
    port_table: &SpinNoIrqLock<alloc::collections::BTreeMap<u16, Arc<TcpListener>>>,
) {
    let mut core = conn.core.lock();

    // RST 处理
    if packet.is_rst() {
        log::info!(
            "[TCP] conn {} RST received (state={:?}), closing",
            conn.conn_id,
            core.state
        );
        core.state = TcpFsmState::Closed;
        drop(core);
        conn.request_read_wake();
        conn.write_waker.wake();
        return;
    }

    // ★ Bug #XX 修复: Established + DATA 路径使用 ABBA-safe 锁序
    // 先处理 ACK，提取信息后 drop core，再锁 rx_buf，最后重新锁 core 更新状态
    // 避免与 tcp_recv 的 rx_buf→core 形成 ABBA 死锁
    if core.state == TcpFsmState::Established {
        // 1. 先处理 ACK（仅需 core，安全）
        if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
            process_ack(conn, &mut core, packet);
        }

        // 2. 处理 DATA（需要 drop core 后再锁 rx_buf）
        if !packet.payload.is_empty() {
            let rcv_nxt = core.rcv_nxt;
            let seq = packet.seq;
            let payload = packet.payload.clone();
            let has_fin = packet.is_fin();
            let shutdown_writing = conn
                .shutdown_writing
                .load(core::sync::atomic::Ordering::Acquire);

            // ★ 并发保护：检查是否有上下文正在 ABBA-safe 路径中处理该 conn 的数据
            // 如果有，将当前帧插入 oo_queue，等 inflight 上下文完成后通过 drain_oo_queue 处理
            // 这防止多个上下文用过期 rcv_nxt snapshot 并发判断顺序导致误判 OUT-OF-ORDER
            let is_inflight = conn
                .data_inflight
                .load(core::sync::atomic::Ordering::Acquire);

            if !is_inflight && seq == rcv_nxt {
                // 按序到达且无并发处理：进入 ABBA-safe 路径
                conn.data_inflight
                    .store(true, core::sync::atomic::Ordering::Release);
                drop(core); // ★ 释放 core 锁 — 关键修复

                // 安全锁定 rx_buf（此时不持有 core 锁）
                process_data_impl(conn, rcv_nxt, seq, &payload, has_fin, shutdown_writing);
                // ★ process_data_impl 会在完成后清除 data_inflight 标志
                return;
            } else {
                // 乱序到达 或 有并发处理：插入 oo_queue（仍持有 core 锁）
                let gap = seq.wrapping_sub(rcv_nxt);
                if is_inflight {
                    log::warn!(
                        "[DATA_PATH] conn {} seq={} queued (data_inflight=true) rcv_nxt={} gap={}bytes payload_len={}",
                        conn.conn_id,
                        seq,
                        rcv_nxt,
                        gap,
                        payload.len()
                    );
                } else {
                    log::warn!(
                        "[DATA_PATH] conn {} OUT-OF-ORDER: seq={} > rcv_nxt={} gap={}bytes payload_len={}",
                        conn.conn_id,
                        seq,
                        rcv_nxt,
                        gap,
                        payload.len()
                    );
                }
                core.insert_oo_segment(OooSegment {
                    seq,
                    data: payload.to_vec(),
                });
                core.delayed_ack_pending = true;
                conn.egress_pending
                    .store(true, core::sync::atomic::Ordering::Release);
                return;
            }
        }

        // 3b. 无 DATA 仅有 FIN（无需 drop core，不涉及 rx_buf）
        if packet.is_fin() {
            log::info!("[ingress] conn {} got FIN -> CloseWait", conn.conn_id);
            core.rcv_nxt = core.rcv_nxt.wrapping_add(1);
            core.state = TcpFsmState::CloseWait;
            core.delayed_ack_pending = true;
            #[cfg(feature = "field_trace")]
            {
                let local = *conn.local_endpoint.lock();
                let remote = *conn.remote_endpoint.lock();
                if matches!(local.port, 8080 | 24020) || matches!(remote.port, 8080 | 24020) {
                    let tx_len = conn
                        .tx_buf
                        .try_lock()
                        .map(|buffer| buffer.len())
                        .unwrap_or(usize::MAX);
                    crate::println!(
                        "[WGET_TCP_PROBE] phase=fin-no-data conn={} {} <- {} state=CloseWait shutdown_wr={} tx_len={} action_if_shutdown=discard rcv_nxt={} snd_una={} snd_nxt={}",
                        conn.conn_id,
                        local,
                        remote,
                        conn.shutdown_writing.load(core::sync::atomic::Ordering::Acquire),
                        tx_len,
                        core.rcv_nxt,
                        core.snd_una,
                        core.snd_nxt,
                    );
                }
            }
            if conn
                .shutdown_writing
                .load(core::sync::atomic::Ordering::Acquire)
            {
                let buf_len = conn.tx_buf.lock().len();
                if buf_len > 0 {
                    conn.tx_buf.lock().advance(buf_len);
                }
            }
            drop(core);
            conn.egress_pending
                .store(true, core::sync::atomic::Ordering::Release);
            conn.request_read_wake();
            return;
        }

        // 3c. 无 DATA 无 FIN 仅有 ACK — 已在 process_ack 处理
        return;
    }

    // ★ SMP ABBA 修复: FinWait1/FinWait2 + DATA 路径与 tcp_recv 的 rx_buf→core 形成跨核 ABBA。
    //   原 ingress_fin_wait1/2 经 process_data 在持有 core 时锁 rx_buf(core→rx_buf)，而 tcp_recv
    //   在 rx_buf 空分支持有 rx_buf 时锁 core(rx_buf→core)；两核同时操作同一 conn（用户态 recv vs
    //   inline tcp_send 触发的 ingress）即 SpinNoIrqLock 关中断硬自旋死锁。镜像上面 Established 的
    //   ABBA-safe 处理：仅在按序且无并发 inflight 时 drop core 透传写入 rx_buf，由 recv_data_abba_safe
    //   重新锁 core 推进 rcv_nxt / drain oo_queue，之后在持有 core 时完成 FIN/状态迁移。
    //   非 Established（含单核全部状态）仍由下方原始 match 处理，行为不变。
    #[cfg(feature = "smp")]
    if core.state == TcpFsmState::FinWait1 || core.state == TcpFsmState::FinWait2 {
        let entry_state = core.state;

        // 1. ACK 处理（仅需 core）
        if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
            process_ack(conn, &mut core, packet);
        }

        // 2. DATA 处理：仅“按序且无并发 inflight”时走 ABBA-safe 去嵌套路径；
        //    其余（乱序 / inflight）存 oo_queue（仍持有 core），与 Established else 分支一致。
        if !packet.payload.is_empty() {
            let rcv_nxt = core.rcv_nxt;
            let seq = packet.seq;
            let is_inflight = conn
                .data_inflight
                .load(core::sync::atomic::Ordering::Acquire);
            if !is_inflight && seq == rcv_nxt {
                conn.data_inflight
                    .store(true, core::sync::atomic::Ordering::Release);
                let payload = packet.payload.clone();
                drop(core); // ★ 释放 core 后再锁 rx_buf — 关键修复
                recv_data_abba_safe(conn, seq, &payload);
                // recv_data_abba_safe 已清除 data_inflight 并释放 core；重新锁 core 处理 FIN
                core = conn.core.lock();
            } else {
                core.insert_oo_segment(OooSegment {
                    seq,
                    data: packet.payload.to_vec(),
                });
                core.delayed_ack_pending = true;
                conn.egress_pending
                    .store(true, core::sync::atomic::Ordering::Release);
            }
        }

        // 3. FIN / 状态迁移（仅需 core；镜像 ingress_fin_wait1/2 尾部，对 rx_buf 无依赖）
        if packet.is_fin() {
            core.rcv_nxt = core.rcv_nxt.wrapping_add(1);
            if entry_state == TcpFsmState::FinWait1 {
                // ★ ACK 确认了 FIN：用 wrapping_lte 比较，允许 ack >= snd_nxt
                if (packet.flags & wire_util::TcpFlags::ACK) != 0
                    && (packet.ack == core.snd_nxt || wrapping_lte(core.snd_nxt, packet.ack))
                {
                    core.state = TcpFsmState::TimeWait;
                } else {
                    core.state = TcpFsmState::Closing;
                }
            } else {
                core.state = TcpFsmState::TimeWait;
            }
            core.delayed_ack_pending = true;
            drop(core);
            conn.egress_pending
                .store(true, core::sync::atomic::Ordering::Release);
            conn.request_read_wake();
        } else if entry_state == TcpFsmState::FinWait1
            && (packet.flags & wire_util::TcpFlags::ACK) != 0
            && (packet.ack == core.snd_nxt || wrapping_lte(core.snd_nxt, packet.ack))
        {
            core.state = TcpFsmState::FinWait2;
        }
        return;
    }

    // 原始状态机用于非 Established 状态
    // Established 已在上面提前处理，这里仅为 exhaustive match 填充
    match core.state {
        TcpFsmState::SynSent => ingress_syn_sent(&conn, &mut core, packet),
        TcpFsmState::SynReceived => {
            // ★ ABBA-fix（内联 ex-ingress_syn_received）：必须先 drop 真正的 MutexGuard 再锁
            //   port_table；反序会与 net_softirq 的 port_table → syn_queue → conn.core 死锁。
            //   原 ingress_syn_received 里的 drop(core) 是对 &mut TcpConnState 的空操作，真正
            //   的锁在 ingress_tcp 栈上，必须在此处释放才能安全调用 port_table.lock()。
            if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
                core.state = TcpFsmState::Established;
                core.snd_wnd = packet.window;
                core.snd_wl1 = packet.seq;
                core.snd_wl2 = packet.ack;
                let now_us = crate::timer::get_current_time_us() as u64;
                if let Some(rtt_us) = core.sample_rtt(packet.ack, now_us) {
                    super::retransmit::update_rtt(&mut core, rtt_us);
                }
                drop(core);
                // ★ ABBA-hygiene：先 clone listener 并 drop port_table，再 on_established，
                //   避免持 port_table 锁期间进 listener 内部锁链。
                let local_port = conn.local_endpoint.lock().port;
                let listener_opt = {
                    let pt = port_table.lock();
                    pt.get(&local_port).cloned()
                };
                if let Some(listener) = listener_opt {
                    listener.on_established(&conn);
                }
                conn.write_waker.wake();
                conn.request_read_wake();
                // ★[#4 修复·多核异步握手丢数据] 完成三次握手的 ACK 可【捎带 payload】(TCP 允许)。原实现
                //   转 Established 后直接 return，把这段数据静默丢弃 → 只能靠客户端 RTO(≥200ms)重传恢复，
                //   回环下常被拖过客户端死线致连接失败。单核握手 inline 同步完成、server 必已 Established
                //   才收数据，永不触发；多核异步握手(数据段与握手 ACK 同到/重排)才暴露。此处转 Established
                //   后走与 Established 分支同款 ABBA-safe 数据路径处理 payload，而非丢弃。
                if !packet.payload.is_empty() {
                    let mut core2 = conn.core.lock();
                    let rcv_nxt = core2.rcv_nxt;
                    let seq = packet.seq;
                    let has_fin = packet.is_fin();
                    let shutdown_writing = conn
                        .shutdown_writing
                        .load(core::sync::atomic::Ordering::Acquire);
                    let is_inflight = conn
                        .data_inflight
                        .load(core::sync::atomic::Ordering::Acquire);
                    if !is_inflight && seq == rcv_nxt {
                        // 按序且无并发：drop core 后走 ABBA-safe 写入(process_data_impl 自会清 inflight)
                        conn.data_inflight
                            .store(true, core::sync::atomic::Ordering::Release);
                        drop(core2);
                        process_data_impl(
                            conn,
                            rcv_nxt,
                            seq,
                            &packet.payload,
                            has_fin,
                            shutdown_writing,
                        );
                    } else {
                        // 乱序/有并发：存 oo_queue(仍持 core)，与 Established else 分支一致
                        core2.insert_oo_segment(OooSegment {
                            seq,
                            data: packet.payload.to_vec(),
                        });
                        core2.delayed_ack_pending = true;
                        conn.egress_pending
                            .store(true, core::sync::atomic::Ordering::Release);
                    }
                }
                return;
            }
        }
        TcpFsmState::Established => { /* 已在上面的 if 块中处理，不会到达此处 */ }
        TcpFsmState::FinWait1 => ingress_fin_wait1(&conn, &mut core, packet),
        TcpFsmState::FinWait2 => ingress_fin_wait2(&conn, &mut core, packet),
        TcpFsmState::Closing => ingress_closing(&conn, &mut core, packet),
        TcpFsmState::CloseWait => ingress_close_wait(&conn, &mut core, packet),
        TcpFsmState::LastAck => ingress_last_ack(&conn, &mut core, packet),
        TcpFsmState::TimeWait => ingress_time_wait(&conn, &mut core, packet),
        TcpFsmState::Listen => {
            log::warn!(
                "[TCP] conn {} unexpected packet in Listen state",
                conn.conn_id
            );
        }
        TcpFsmState::Closed => {}
    }
}

/// ★ [方案P·接收序列单写者] 安全地把 oo_queue 中从 rcv_nxt 起连续、且 rx_buf 放得下的段回填 rx_buf。
///   必须在 net_softirq 单上下文(B-flag 串行化)调用——绝不可与另一改 rcv_nxt/oo_queue 的上下文并发。
///   调用时【不持】core/rx_buf 锁；本函数分段加放，全程绝不同时持 core 与 rx_buf(无 ABBA)。
///   用 bounded drain：推进多少 rcv_nxt 就有多少字节进 rx_buf，杜绝"rcv_nxt 超前 rx_buf"的空洞。
///   触发场景：① reader(tcp_recv)腾空 rx_buf 后 push_event → egress 调用本函数；
///            ② 新按序数据写入后顺带回填后续 oo 段。
pub(crate) fn drain_oo_to_rx(conn: &Arc<TcpConnection>) {
    let mut drained_any = false;
    loop {
        let space = conn.rx_buf.lock().space();
        if space == 0 {
            break;
        }
        let oo_data = {
            let mut core = conn.core.lock();
            if core.oo_queue.is_empty() {
                break;
            }
            core.drain_oo_queue_bounded(space)
        };
        if oo_data.is_empty() {
            break;
        } // 头部不连续(真空洞)或下一段放不下
        let _ = conn.rx_buf.lock().write_slice(&oo_data); // ≤space → 必然全写入
        drained_any = true;
    }
    if drained_any {
        {
            let mut core = conn.core.lock();
            core.delayed_ack_pending = true; // 回填推进了 rcv_nxt → 需发窗口更新 ACK
        }
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        conn.request_read_wake();
    }
}

/// ★ ABBA-safe 数据处理：不持有 core 锁，仅锁 rx_buf
/// ★ 调用者已设置 data_inflight=true，本函数负责在所有出口清除该标志
fn process_data_impl(
    conn: &Arc<TcpConnection>,
    rcv_nxt: u32,
    seq: u32,
    payload: &[u8],
    has_fin: bool,
    shutdown_writing: bool,
) {
    let payload_len = payload.len();
    if payload_len == 0 {
        conn.data_inflight
            .store(false, core::sync::atomic::Ordering::Release);
        return;
    }

    if seq == rcv_nxt {
        // 按序到达
        let written = conn.rx_buf.lock().write_slice(payload);
        if written > 0 {
            #[cfg(feature = "field_trace")]
            {
                let local = *conn.local_endpoint.lock();
                let remote = *conn.remote_endpoint.lock();
                if local.port == 12865
                    || remote.port == 12865
                    || local.port == 8080
                    || remote.port == 8080
                {
                    crate::println!(
                        "[NETPERF_TRACE RX_WRITE] conn={} core={} {} <- {} seq={} expected={} payload={} written={}",
                        conn.conn_id,
                        conn.core_id,
                        local,
                        remote,
                        seq,
                        rcv_nxt,
                        payload_len,
                        written
                    );
                }
            }
            {
                let mut core = conn.core.lock();
                core.rcv_nxt = core.rcv_nxt.wrapping_add(written as u32);
                core.delayed_ack_count = core.delayed_ack_count.wrapping_add(1);
                core.delayed_ack_pending = true;
                conn.egress_pending
                    .store(true, core::sync::atomic::Ordering::Release);
            }
            // ★ [方案P] 接收序列单写者：net_softirq 已被 B-flag 串行化、tcp_recv 不再碰 rcv_nxt/oo_queue，
            //   故本上下文是该 conn 接收态的唯一写者。清 inflight 后调 drain_oo_to_rx 安全回填 oo
            //   (bounded：推进多少 rcv_nxt 就写入多少字节,杜绝原无界 drain 部分写入致的空洞)。
            conn.data_inflight
                .store(false, core::sync::atomic::Ordering::Release);
            #[cfg(feature = "field_trace")]
            {
                let local = *conn.local_endpoint.lock();
                let remote = *conn.remote_endpoint.lock();
                if local.port == 12865
                    || remote.port == 12865
                    || local.port == 8080
                    || remote.port == 8080
                {
                    let before = conn.read_waker.trace_snapshot();
                    let scheduled = conn.request_read_wake_observed();
                    let after = conn.read_waker.trace_snapshot();
                    crate::println!(
                        "[NETWAIT RX_WAKE] conn={} {} <- {} bytes={} before(slot={},pending={}) scheduled={} after(slot={},pending={})",
                        conn.conn_id,
                        local,
                        remote,
                        written,
                        before.0,
                        before.1,
                        scheduled,
                        after.0,
                        after.1,
                    );
                } else {
                    conn.request_read_wake();
                }
            }
            #[cfg(not(feature = "field_trace"))]
            conn.request_read_wake();
            drain_oo_to_rx(conn);

            // ★ FIN 处理（在数据之后）
            if has_fin {
                handle_fin_after_data(conn, shutdown_writing);
            }
        } else {
            // rx_buf FULL — 将数据存入 oo_queue 而非丢弃，等用户端 recv 释放空间后 drain 重试
            // ★ 反压信号：通知 net_softirq / tcp_send 退出循环，让消费者有机会调度
            //   ([#1] per-core：conn 由其 home 核处理，置本核槽)
            crate::net::core_net::set_recv_backpressure(conn.core_id);
            let mut core = conn.core.lock();
            core.insert_oo_segment(OooSegment {
                seq,
                data: payload.to_vec(),
            });
            core.delayed_ack_pending = true;
            conn.egress_pending
                .store(true, core::sync::atomic::Ordering::Release);
            log::warn!(
                "[process_data] conn {} rx_buf FULL: seq={} rcv_nxt={} len={} — saved to oo_queue, oo_queue_len={}",
                conn.conn_id,
                seq,
                rcv_nxt,
                payload_len,
                core.oo_queue.len()
            );
            // ★ 清除 inflight 标志
            conn.data_inflight
                .store(false, core::sync::atomic::Ordering::Release);
            // ★ 唤醒用户 recv 线程：rx_buf 中已有数据需要被消费以腾出空间，
            // 否则用户永远挂起，rx_buf 永远不释放，oo_queue 中的数据也永远无法 drain
            conn.request_read_wake();
        }
    } else if wrapping_lte(rcv_nxt, seq) {
        // 乱序到达 — 不应该到达这里（ingress_established 已处理），但保留防御性代码
        log::warn!(
            "[DATA_PATH] conn {} UNEXPECTED out-of-order in process_data_impl: seq={} rcv_nxt={}",
            conn.conn_id,
            seq,
            rcv_nxt
        );
        let mut core = conn.core.lock();
        core.insert_oo_segment(OooSegment {
            seq,
            data: payload.to_vec(),
        });
        core.delayed_ack_pending = true;
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        // ★ 清除 inflight 标志
        conn.data_inflight
            .store(false, core::sync::atomic::Ordering::Release);
    } else {
        // seq < rcv_nxt: 重复数据。诊断构建中额外区分“完全重复”与
        // “前缀重复但尾部尚新”，后者如果整段丢弃会直接造成字节流空洞。
        #[cfg(feature = "field_trace")]
        {
            let segment_end = seq.wrapping_add(payload_len as u32);
            let unseen_tail = if wrapping_lte(rcv_nxt, segment_end) {
                segment_end.wrapping_sub(rcv_nxt) as usize
            } else {
                0
            };
            let local = *conn.local_endpoint.lock();
            let remote = *conn.remote_endpoint.lock();
            if (local.port == 8080 || remote.port == 8080) && unseen_tail > 0 {
                crate::println!(
                    "[CAGENT_TCP OVERLAP_DROP] conn={} {} <- {} seq={} rcv_nxt={} payload={} unseen_tail={}",
                    conn.conn_id,
                    local,
                    remote,
                    seq,
                    rcv_nxt,
                    payload_len,
                    unseen_tail,
                );
            }
        }
        // seq < rcv_nxt: 重复数据，静默丢弃
        // ★ 清除 inflight 标志
        conn.data_inflight
            .store(false, core::sync::atomic::Ordering::Release);
    }
}

/// 数据处理后的 FIN 处理
fn handle_fin_after_data(conn: &Arc<TcpConnection>, shutdown_writing: bool) {
    let mut core = conn.core.lock();
    log::info!("[ingress] conn {} got FIN -> CloseWait", conn.conn_id);
    core.rcv_nxt = core.rcv_nxt.wrapping_add(1);
    core.state = TcpFsmState::CloseWait;
    core.delayed_ack_pending = true;
    #[cfg(feature = "field_trace")]
    {
        let local = *conn.local_endpoint.lock();
        let remote = *conn.remote_endpoint.lock();
        if matches!(local.port, 8080 | 24020) || matches!(remote.port, 8080 | 24020) {
            let rx_len = conn
                .rx_buf
                .try_lock()
                .map(|buffer| buffer.len())
                .unwrap_or(usize::MAX);
            let tx_len = conn
                .tx_buf
                .try_lock()
                .map(|buffer| buffer.len())
                .unwrap_or(usize::MAX);
            crate::println!(
                "[WGET_TCP_PROBE] phase=fin-after-data conn={} {} <- {} state=CloseWait shutdown_wr={} rx_len={} tx_len={} rcv_nxt={} snd_una={} snd_nxt={}",
                conn.conn_id,
                local,
                remote,
                shutdown_writing,
                rx_len,
                tx_len,
                core.rcv_nxt,
                core.snd_una,
                core.snd_nxt,
            );
        }
    }
    if shutdown_writing {
        // A peer FIN only closes our receive half.  Our write half may already
        // contain data accepted from userspace (for example a pipe-to-socket
        // echo immediately followed by close).  Keep that data queued: the
        // egress path sends it while in CloseWait and emits our FIN only after
        // tx_buf is empty.  Dropping it here violated TCP half-close ordering.
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[TCP_FIN_DRAIN] conn={} retained_tx={} state=CloseWait",
            conn.conn_id,
            conn.tx_buf.lock().len()
        );
    }
    drop(core);
    conn.egress_pending
        .store(true, core::sync::atomic::Ordering::Release);
    conn.request_read_wake();
}

/// ★ SMP ABBA-safe 非 Established 数据写入（不含 FIN 处理）
/// 镜像 process_data_impl 的按序分支：调用者已设置 data_inflight=true 且已释放 core。
/// 先写 rx_buf（不持 core），再锁 core 推进 rcv_nxt 并循环 drain oo_queue，最后清 inflight
/// 并唤醒 reader。获取 rx_buf 时不持有 core，锁序与 tcp_recv 的 rx_buf→core 一致，消除 ABBA。
#[cfg(feature = "smp")]
fn recv_data_abba_safe(conn: &Arc<TcpConnection>, seq: u32, payload: &[u8]) {
    let written = conn.rx_buf.lock().write_slice(payload);
    if written > 0 {
        {
            let mut core = conn.core.lock();
            core.rcv_nxt = core.rcv_nxt.wrapping_add(written as u32);
            core.delayed_ack_count = core.delayed_ack_count.wrapping_add(1);
            core.delayed_ack_pending = true;
            conn.egress_pending
                .store(true, core::sync::atomic::Ordering::Release);
        }
        // ★ [方案P] 接收单写者:清 inflight 后 bounded 回填 oo(与 process_data_impl 同源)。
        conn.data_inflight
            .store(false, core::sync::atomic::Ordering::Release);
        conn.request_read_wake();
        drain_oo_to_rx(conn);
    } else {
        // rx_buf 满：存 oo_queue 并发反压信号，唤醒 reader 腾出空间后再 drain
        //   ([#1] per-core：conn 由其 home 核处理，置本核槽)
        crate::net::core_net::set_recv_backpressure(conn.core_id);
        let mut core = conn.core.lock();
        core.insert_oo_segment(OooSegment {
            seq,
            data: payload.to_vec(),
        });
        core.delayed_ack_pending = true;
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        conn.data_inflight
            .store(false, core::sync::atomic::Ordering::Release);
        conn.request_read_wake();
    }
}

// ── 各状态的入站处理 ──

fn ingress_syn_sent(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    if packet.is_syn_ack() {
        log::info!(
            "[ingress_syn_sent] conn {} got SYN-ACK -> Established (window={})",
            conn.conn_id,
            packet.window
        );
        core.rcv_nxt = packet.seq.wrapping_add(1);
        core.snd_wnd = packet.window;
        core.snd_wl1 = packet.seq;
        core.snd_wl2 = packet.ack;
        // ★ [出站 connect 卡死修复·net_outbound 门控] SYN-ACK 确认了我们的 SYN(占 1 序号):必须把
        //   snd_una 推进到 ack,否则 SYN 永远"未确认"(snd_una=ISN, snd_nxt=ISN+1)→ 真网 RTT 下 SYN 的
        //   重传定时器在 connect 完成前到期 → retransmit 风暴持续抢 conn.core → tcp_poll 的 try_lock 反复
        //   失败 → connect().await 永等不到 writable。推进后 snd_una==snd_nxt,retransmit 在 process_timers
        //   里因"无未确认数据"被跳过,core 不再被抢,connect 正常返回。loopback 因 connect 抢在 RTO 前完成
        //   而躲过此问题,故仅门控出站(默认/iperf 行为字节不变)。RFC 793:SYN-ACK 确认 SYN。
        #[cfg(feature = "net_outbound")]
        if super::wrapping_lte(core.snd_una, packet.ack)
            && super::wrapping_lte(packet.ack, core.snd_nxt)
        {
            core.snd_una = packet.ack;
        }
        core.state = TcpFsmState::Established;
        // ★ Bug #3 修复：收到 SYN-ACK 后必须发送 ACK 完成三次握手
        core.delayed_ack_pending = true;

        // RTT 测量：SYN-ACK 回来时采样 RTT
        let now_us = crate::timer::get_current_time_us() as u64;
        if let Some(rtt_us) = core.sample_rtt(packet.ack, now_us) {
            log::info!(
                "[ingress_syn_sent] conn {} initial RTT: {}us",
                conn.conn_id,
                rtt_us
            );
            super::retransmit::update_rtt(core, rtt_us);
        }

        super::congestion::on_ack_received(core, packet.ack, 0);
        drop(core);
        // ★ 触发 ACK 发送
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        conn.write_waker.wake();
        conn.request_read_wake();
        log::info!(
            "[ingress_syn_sent] conn {} handshake complete, egress triggered",
            conn.conn_id
        );
    } else {
        log::info!(
            "[ingress_syn_sent] conn {} got NON-SYN-ACK packet (flags=0x{:02x}), IGNORED",
            conn.conn_id,
            packet.flags
        );
    }
}

// ★ 已内联进 ingress_tcp 的 SynReceived match 臂（ABBA-fix：drop(core) 后再锁 port_table）。

fn ingress_fin_wait1(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
        process_ack(conn, core, packet);
    }
    if !packet.payload.is_empty() {
        process_data(conn, core, packet);
    }
    if packet.is_fin() {
        core.rcv_nxt = core.rcv_nxt.wrapping_add(1);
        // ★ ACK 确认了 FIN：用 wrapping_lte 比较，允许 ack >= snd_nxt
        if (packet.flags & wire_util::TcpFlags::ACK) != 0
            && (packet.ack == core.snd_nxt || wrapping_lte(core.snd_nxt, packet.ack))
        {
            core.state = TcpFsmState::TimeWait;
        } else {
            core.state = TcpFsmState::Closing;
        }
        core.delayed_ack_pending = true;
        drop(core);
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        conn.request_read_wake();
    } else if (packet.flags & wire_util::TcpFlags::ACK) != 0
        && (packet.ack == core.snd_nxt || wrapping_lte(core.snd_nxt, packet.ack))
    {
        core.state = TcpFsmState::FinWait2;
    }
}

fn ingress_fin_wait2(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
        process_ack(conn, core, packet);
    }
    if !packet.payload.is_empty() {
        process_data(conn, core, packet);
    }
    if packet.is_fin() {
        core.rcv_nxt = core.rcv_nxt.wrapping_add(1);
        core.state = TcpFsmState::TimeWait;
        core.delayed_ack_pending = true;
        drop(core);
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        conn.request_read_wake();
    }
}

fn ingress_closing(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    // ★[修复 -P5 同时挥手拆链卡死] 先 process_ack 推进 snd_una 并重置 retransmit_count。
    //   原实现漏调(唯独 Closing 漏,close_wait/last_ack 都有)→ Closing 态收到对端 ACK 既不推进 snd_una、
    //   也不清 retransmit_count;叠加 FIN 重传把 snd_nxt 重置回陈旧 snd_una,使转移判据失效、重传计数
    //   单调爆到 MAX_RETRANSMIT 而放弃 → -P5 多连接同时进 Closing 互锁、FIN 重传风暴致 iperf 干等。
    if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
        process_ack(conn, core, packet);
    }
    // ★ 收到 FIN 或 FIN+ACK 时，必须回复 ACK（RFC 793）
    // 否则对端在 LastAck 会不断重传 FIN
    if (packet.flags & wire_util::TcpFlags::ACK) != 0
        && (packet.ack == core.snd_nxt || wrapping_lte(core.snd_nxt, packet.ack))
    {
        core.state = TcpFsmState::TimeWait;
    }
    // ★ 总是 ACK 对端发来的 FIN（无论是否同步进入 TimeWait）
    // 防止对端在 LastAck 状态无限重传 FIN
    if packet.is_fin() || (packet.flags & wire_util::TcpFlags::ACK) != 0 {
        core.delayed_ack_pending = true;
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
    }
}

fn ingress_close_wait(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
        process_ack(conn, core, packet);
    }
}

fn ingress_last_ack(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    // ★ 先处理 ACK 推进 snd_una
    if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
        process_ack(conn, core, packet);
    }
    // ACK 确认了 FIN：ack >= snd_nxt（考虑 wrap-around）
    if (packet.flags & wire_util::TcpFlags::ACK) != 0
        && (packet.ack == core.snd_nxt || wrapping_lte(core.snd_nxt, packet.ack))
    {
        log::info!(
            "[ingress_last_ack] conn {} ACK={} confirmed FIN (snd_nxt={}), closing",
            conn.conn_id,
            packet.ack,
            core.snd_nxt
        );
        core.state = TcpFsmState::Closed;
        drop(core);
        conn.request_read_wake();
        conn.write_waker.wake();
    }
}

fn ingress_time_wait(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    // ★ TimeWait 收到任何包都需回复 ACK（RFC 793）
    // 特别是 FIN 重传：必须 ACK 让对端退出 LastAck
    if (packet.flags & wire_util::TcpFlags::ACK) != 0 {
        let old_snd_una = core.snd_una;
        process_ack(conn, core, packet);
        // ★ Bug #XX 修复: 仅当 ACK 实际推进了 snd_una 时才回复（确认了新数据）
        // 防止 ACK_MISMATCH 导致的 ACK 无限循环（对端发 ACK→本端回复→循环）
        if core.snd_una != old_snd_una {
            core.delayed_ack_pending = true;
            conn.egress_pending
                .store(true, core::sync::atomic::Ordering::Release);
        }
    }
    if packet.is_fin() {
        core.delayed_ack_pending = true;
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
    }
}

// ── 辅助函数 ──

fn process_ack(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    let ack = packet.ack;
    if ack == core.snd_una {
        if packet.is_pure_ack() {
            core.dup_ack_count += 1;
            if core.dup_ack_count >= 3 && !core.in_fast_recovery {
                super::congestion::on_fast_retransmit(core);
                core.dup_ack_count = 0;
                // 快重传后进入快恢复，记录 rtt_seq 供 RTT 采样
                // Karn 算法：重传时不采样 RTT
                core.rtt_sampled = true; // 标记为已采样，防止对重传包采样
            }
        }
        // ★ Bug #49: 零窗口恢复 — 重复 ACK 也可能携带窗口更新
        // persist probe 场景：客户端发 1 字节探测 → 服务端 rx_buf 满，丢弃数据
        // 服务端 recv 后释放 rx_buf 空间，回复 ACK（ack 不变但 window > 0）
        // 如果不在重复 ACK 分支中检查窗口更新，零窗口永远无法恢复
        if packet.seq >= core.snd_wl1 || (packet.seq == core.snd_wl1 && packet.ack >= core.snd_wl2)
        {
            let was_zero = core.snd_wnd == 0 && packet.window > 0;
            if was_zero {
                let old_wnd = core.snd_wnd;
                core.snd_wnd = packet.window;
                core.snd_wl1 = packet.seq;
                core.snd_wl2 = packet.ack;
                core.persist_active = false;
                log::info!(
                    "[process_ack] conn {} DUP-ACK window recovery: snd_wnd {} -> {} (pkt.window={})",
                    conn.conn_id,
                    old_wnd,
                    core.snd_wnd,
                    packet.window
                );
                drop(core);
                conn.egress_pending
                    .store(true, core::sync::atomic::Ordering::Release);
                conn.write_waker.wake();
                return;
            }
        }
    } else if wrapping_lte(core.snd_una, ack) {
        // ★ Bug #56: 在 loopback 模式下，ACK 可能比 snd_nxt 更新快到达
        // 因为 egress 数据帧直接进入 loopback_queue，对端立即处理并回复 ACK
        // 而 snd_nxt 还没来得及更新（egress 还没处理新数据）
        // 所以可能出现 ack > snd_nxt 的情况
        // 修复：只要 ack > snd_una 就是有效的新 ACK，将 snd_una 推进到 ack
        // ack 推进了 snd_una（有效的新 ACK）
        let now_us = crate::timer::get_current_time_us() as u64;

        // RTT 测量
        if let Some(rtt_us) = core.sample_rtt(ack, now_us) {
            super::retransmit::update_rtt(core, rtt_us);
        }

        // 快恢复退出：如果之前在快恢复中，收到确认新数据的 ACK
        if core.in_fast_recovery {
            core.in_fast_recovery = false;
            // 退出快恢复：cwnd = ssthresh
            core.cwnd = core.ssthresh;
            super::congestion::on_ack_received(core, ack, 0);
        } else {
            super::congestion::on_ack_received(core, ack, 0);
        }

        core.snd_una = ack;
        // ★ 根因修复（iperf BASIC_TCP write→ENOTCONN）：ACK 确认了新数据(snd_una 前进) →
        //   重置连续重传计数。retransmit_count 应计"对同一段【连续】重传失败次数"，每次有
        //   前进即归零(RFC 6298 §5.3)。原代码只增不减(mod.rs 初始化、retransmit.rs +=1，
        //   全代码无重置点)，长连接(iperf 持续 blast ~2s, rto≈200ms 触发>5 次)即便数据正常
        //   流动也会累计超过 MAX_RETRANSMIT，被误判 abandon → state=Closed → 后续 tcp_send
        //   返回 ENOTCONN。netperf 每事务短、活不到 5 个重传周期故躲过。
        core.retransmit_count = 0;
        // ★ Bug #56: loopback 竞态下 ack 可能超过 snd_nxt
        // 必须同步更新 snd_nxt，否则 egress 会重发已确认的数据
        if !super::wrapping_lte(ack, core.snd_nxt) {
            log::warn!(
                "[process_ack] conn {} ack {} > snd_nxt {}, updating snd_nxt (loopback race)",
                conn.conn_id,
                ack,
                core.snd_nxt
            );
            core.snd_nxt = ack;
        }
        core.dup_ack_count = 0;
        // ★ Phase 1.3: 清理 sent_queue 中已确认的段
        // 注意：core 是 &mut TcpConnState 借用，不能在此调用需要 conn.core.lock() 的函数
        // 改为在 ingress_tcp 返回后由 CorePerCpuNet 统一清理
        // 这里只记录需要清理的 ack 值，通过设置 egress_pending 触发后续处理
        if packet.seq >= core.snd_wl1 || (packet.seq == core.snd_wl1 && packet.ack >= core.snd_wl2)
        {
            // ★ Bug #42: 窗口更新检测
            let was_zero = core.snd_wnd == 0 && packet.window > 0;
            let old_wnd = core.snd_wnd;
            core.snd_wnd = packet.window;
            core.snd_wl1 = packet.seq;
            core.snd_wl2 = packet.ack;
            if was_zero {
                // ★ Phase 0 + 1.1: 窗口恢复，清除 persist + 推入 WindowRecovered 事件
                core.persist_active = false;
                drop(core);
                // ★ Phase 1.1: 推入 NetEvt 而非仅设标志
                // egress_pending 仍设置（兼容 process_pending_egress），同时推事件加速处理
                conn.egress_pending
                    .store(true, core::sync::atomic::Ordering::Release);
                conn.write_waker.wake();
                return;
            }
        }
        // ★ Bug #43 修复：snd_una 推进后必须设置 egress_pending
        // 原因：tx_buf 中可能有等待发送的数据，或者 shutdown 后 FIN 待发送
        // 不设置 egress_pending 的话，process_pending_egress 不会再处理此连接，
        // 导致：(1) tx_buf 残留数据发不出 (2) FIN 永远不发 → 连接永久卡死
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
        drop(core);
        conn.write_waker.wake();
    } else {
        // ★ SMP调试: ACK既不等于snd_una也不在snd_una之后 → 被静默丢弃
        // 这意味着两端TCP状态不一致，可能导致无限FIN重传
        let diff = core.snd_una.wrapping_sub(ack) as i64;
        log::warn!(
            "[ACK_MISMATCH] conn {} ACK ack={} BEFORE snd_una={} diff={} wrapping_lte={}",
            conn.conn_id,
            ack,
            core.snd_una,
            diff,
            super::wrapping_lte(core.snd_una, ack)
        );
    }
}

fn process_data(conn: &Arc<TcpConnection>, core: &mut TcpConnState, packet: &TcpPacket) {
    let seq = packet.seq;
    let payload_len = packet.payload.len();
    if payload_len == 0 {
        return;
    }

    if seq == core.rcv_nxt {
        // ★ SMP死锁调试: 此处需要锁rx_buf,但已持有core锁
        // tcp_recv的锁序是rx_buf→core, 与ingress的core→rx_buf形成ABBA死锁
        let written = conn.rx_buf.lock().write_slice(&packet.payload);
        if written > 0 {
            core.rcv_nxt = core.rcv_nxt.wrapping_add(written as u32);
            core.delayed_ack_count += 1;
            core.delayed_ack_pending = true;
            conn.egress_pending
                .store(true, core::sync::atomic::Ordering::Release);

            // 尝试从乱序队列中提取后续按序数据
            // ★ Bug #XX: drain_oo_queue() 已在内部推进 rcv_nxt，此处不重复推进
            let oo_data = core.drain_oo_queue();
            if !oo_data.is_empty() {
                let oo_written = conn.rx_buf.lock().write_slice(&oo_data);
                if oo_written == 0 {
                    log::warn!(
                        "[process_data] conn {} oo drain: rx_buf FULL, {} bytes dropped (rcv_nxt already advanced!)",
                        conn.conn_id,
                        oo_data.len()
                    );
                }
            }

            conn.request_read_wake();
        } else {
            // ★ Bug #51: rx_buf 满时必须告知对端
            // 发送 ACK（window=0）让对端知道接收缓冲区满，触发零窗口探测
            // 不更新 rcv_nxt（数据未实际接收）
            core.delayed_ack_pending = true;
            conn.egress_pending
                .store(true, core::sync::atomic::Ordering::Release);
            log::warn!(
                "[process_data] conn {} rx_buf FULL: seq={} rcv_nxt={} len={} — sending zero-window ACK",
                conn.conn_id,
                seq,
                core.rcv_nxt,
                payload_len
            );
        }
    } else if wrapping_lte(core.rcv_nxt, seq) {
        // 乱序到达：存入乱序队列
        // 截断与已接收数据重叠的部分
        let overlap = core.rcv_nxt.wrapping_sub(seq) as usize;
        let payload = if overlap > 0 && overlap < payload_len {
            packet.payload[overlap..].to_vec()
        } else if overlap > 0 {
            alloc::vec![] // 完全重叠，丢弃
        } else {
            packet.payload.clone()
        };

        if !payload.is_empty() {
            let oo_seq = if overlap > 0 { core.rcv_nxt } else { seq };
            core.insert_oo_segment(OooSegment {
                seq: oo_seq,
                data: payload,
            });
        }
        core.delayed_ack_pending = true; // 立即发送重复 ACK
        conn.egress_pending
            .store(true, core::sync::atomic::Ordering::Release);
    }
    // seq < rcv_nxt 且有部分新数据：已被接收，忽略重复部分
}
