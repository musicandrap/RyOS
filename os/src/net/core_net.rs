//! CorePerCpuNet — per-core 网络处理单元
//!
//! 职责：CorePerCpuNet 定义、process_rx_queue / process_loopback / process_timers
//! 依赖：conn_shard, softirq, timer_wheel, wire_util
//! 说明：ingress 委托 tcp/state_machine::ingress_tcp；egress（SYN-ACK/数据段/FIN/persist 探测/SYN 重传构帧）在本文件内联实现
//! 多核预留：core_id 字段、inter_core_rx 字段（注释）

use crate::net::wire_util::{IpAddress, IpProtocol, Ipv4Address, MacAddr};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::net::conn_shard::ConnBucket;
use crate::net::timer_wheel::{TimerKind, TimingWheel};
use crate::net::waker::WakerCell;
use crate::sync::mutex::SpinNoIrqLock;

/// ★ 接收端反压标志：当 rx_buf 满导致数据必须进入 oo_queue 时设置
///
/// 单核 loopback 场景下，生产者（发送端）独占 CPU 填满 rx_buf 后，
/// 消费者（接收端）因协作式调度无法运行，形成饥饿死锁。
/// 此标志让 net_softirq() 和 tcp_send() 提前退出循环，使消费者获得 CPU 消费 rx_buf。
///
/// ★[#1 根治·多核回环丢连接] 原为进程级全局单例 `AtomicBool`，却被【每个核】的 net_softirq
///   读写——SMP 下 N 个核在不同 core_net 上并发跑 net_softirq(softirq_active 只保护同一 core_net，
///   跨 core_net 不互斥)，于是：① A 核连接一切正常，却因 B 核某连接 rx_buf 满置位而在 early-break
///   处误读到 true → 跳过本轮 egress(SYN-ACK/ACK/响应/FIN 不发)；② A 核入 softirq 无条件复位，把
///   B 刚置的位清掉 → B 丢掉反压退避。二者都令握手/回执反复推迟、乱序，泵循环非确定 → 回环连接被
///   拖过客户端死线而丢。改为【按 core_id 索引的 per-core 数组】：每核只读写自己的槽，彻底消除跨核
///   污染，且逐核语义与单核完全一致(单核恒用 [0])。conn 被其 home 核处理(回环收发同核)，故置位点
///   用 conn.core_id、读/复位点用 core_net.core_id，二者一致。
pub static RECEIVER_BACKPRESSURE: [AtomicBool; hal::board::MAX_PROCESSORS] =
    [const { AtomicBool::new(false) }; hal::board::MAX_PROCESSORS];

/// 置本核反压(接收端 rx_buf 满时)。core_id 越界按模回绕(core_id < MAX_PROCESSORS 恒成立，模仅防御)。
#[inline]
pub fn set_recv_backpressure(core_id: usize) {
    RECEIVER_BACKPRESSURE[core_id % hal::board::MAX_PROCESSORS].store(true, Ordering::Release);
}
/// 读本核反压。
#[inline]
pub fn get_recv_backpressure(core_id: usize) -> bool {
    RECEIVER_BACKPRESSURE[core_id % hal::board::MAX_PROCESSORS].load(Ordering::Acquire)
}
/// 复位本核反压。
#[inline]
pub fn clear_recv_backpressure(core_id: usize) {
    RECEIVER_BACKPRESSURE[core_id % hal::board::MAX_PROCESSORS].store(false, Ordering::Release);
}
use crate::net::arp::cache::ArpCache;
use crate::net::arp::protocol as arp_protocol;
use crate::net::tcp::listener::TcpListener;
use crate::net::tcp::state_machine::{ingress_tcp, TcpPacket};
use crate::net::tcp::{ConnTuple, TcpConnection, TcpFsmState, TCP_MSS, TIME_WAIT_US};
use crate::net::udp::protocol;
use crate::net::udp::socket::UdpConnection;
use crate::net::wire_util;

// ═══════════════════════════════════════════════════════════
// NetEvt — 网络事件类型（Phase 1.1）
// ═══════════════════════════════════════════════════════════

/// 网络事件 — 精确驱动 SoftIRQ：处理时将对应连接的 egress_pending 置位（替代的是对该标志的盲目轮询，标志本身仍是 egress 权威）
#[derive(Debug, Clone, Copy)]
pub enum NetEvt {
    /// 连接有数据待发送（tx_buf 非空或需要 FIN/ACK）
    Egress { conn_id: u64 },
    /// 零窗口探测需要发送
    PersistProbe { conn_id: u64 },
    /// 延迟 ACK 需要发送
    DelayedAck { conn_id: u64 },
}

/// per-core 网络处理单元 — 多核骨架的核心抽象
/// 阶段一：只有 CorePerCpuNet[0]，core_id 恒为 0
/// 阶段二：CorePerCpuNet[0..NUM_CORES]，每个 core 独立运行
pub struct CorePerCpuNet {
    /// 连接分片：只包含属于本 core 的连接
    pub conn_shard: ConnBucket,
    /// ★[孤儿收养·iperf 竞速修复] listener 关闭时 accept_queue 里的【已建立】连接暂存于此
    ///   (port → [(conn, 入表时刻us)]):iperf3 server 每 test 关旧开新 listener,下一 test 的控制
    ///   连接若已完成握手会躺在旧队列——立即 RST 会误杀(实测"control socket closed unexpectedly")。
    ///   同端口新 listener 注册时全部收养;超时(ORPHAN_TIMEOUT_US)无人认领才 RST+清(保留 P1 防挂死)。
    pub orphan_accepted: SpinNoIrqLock<
        alloc::collections::BTreeMap<u16, alloc::vec::Vec<(Arc<TcpConnection>, u64)>>,
    >,
    /// UDP 连接分片：local_port → Vec<UdpConnection>（同端口可有多个 conn，支持 SO_REUSEADDR）
    pub udp_conn_shard:
        SpinNoIrqLock<alloc::collections::BTreeMap<u16, alloc::vec::Vec<Arc<UdpConnection>>>>,
    /// 入站帧队列：中断上半部写入，软中断下半部消费
    pub rx_queue: SpinNoIrqLock<Vec<Vec<u8>>>,
    /// 出站帧队列：本 core 的待发送帧
    pub tx_queue: SpinNoIrqLock<Vec<Vec<u8>>>,
    /// loopback 帧：本 core 的回环帧
    pub loopback_queue: SpinNoIrqLock<Vec<Vec<u8>>>,
    /// 定时器轮：本 core 连接的重传/TimeWait 等
    pub timer_wheel: TimingWheel,
    /// 所属 core ID（阶段一恒为 0，但字段必须存在）
    pub core_id: usize,
    /// ★ Phase 1.1: 网络事件队列 — 替代 egress_pending 轮询
    pub event_queue: SpinNoIrqLock<alloc::collections::VecDeque<NetEvt>>,
    /// ★ NetIrqTask 唤醒器 — push_event / loopback 写入时唤醒本核 NetIrqTask
    pub net_task_waker: WakerCell,
    /// ★ [热锁修复] 上次 syn_timeout_check 的时间戳（us）。SYN 超时为 30s，无需每轮
    ///   net_softirq 都 lock 全局 port_table 扫描；限频到 ~1s 一次，消除热循环里
    ///   对全局关中断锁的 per-iteration 争用。
    pub last_syn_check_us: AtomicU64,
    /// ★ [方案B·跨核并发死锁根治] net_softirq per-core_net 互斥标志。
    ///   inline(tcp_connect / poll)与绑核 NetIrqTask 可并发【调用】net_softirq(&本 core_net),
    ///   但只有先 swap(true) 成功者真正处理,后到者立即返回(由先到者在 MAX_ROUNDS 内 drain 全部
    ///   loopback/event)。消除"同一 core_net 被两上下文并发处理"致 loopback 批序错乱(OOO 暴涨)、
    ///   egress 与 ingress/retransmit 交错踩 snd_nxt/sent_queue(ack>snd_nxt、sent_queue_len=0)的
    ///   竞态,同时保留 inline 的活性驱动。仅 SMP 使用(单核无独立 NetIrqTask、无并发,恒不争用)。
    pub softirq_active: AtomicBool,
    /// net_outbound: 共享 ARP 缓存（与 backend 同一个 Arc），供 process_frame 学习入站 ARP
    /// 并重发 pending 帧。off 构建无此字段 → CorePerCpuNet 布局不变。
    #[cfg(feature = "net_outbound")]
    pub arp_cache: Arc<ArpCache>,
}

/// egress 处理所需的连接信息快照（在持有 conn.core 锁时一次性提取，之后释放锁）
struct EgressMeta {
    state: TcpFsmState,
    // ★[IPv6] IP 用 IpAddress(v4/v6 通吃),供 build_tcp_frame 按族分发。
    remote_ip: IpAddress,
    conn_local_ip: IpAddress,
    is_loopback: bool,
    seq: u32,
    ack: u32,
    window: u16,
    delayed_ack_pending: bool,
    remote_port: u16,
    local_port: u16,
}

impl CorePerCpuNet {
    /// 创建新的 CorePerCpuNet
    #[cfg(not(feature = "net_outbound"))]
    pub fn new(core_id: usize) -> Self {
        Self {
            conn_shard: ConnBucket::new(),
            orphan_accepted: SpinNoIrqLock::new(alloc::collections::BTreeMap::new()),
            udp_conn_shard: SpinNoIrqLock::new(alloc::collections::BTreeMap::new()),
            rx_queue: SpinNoIrqLock::new(Vec::new()),
            tx_queue: SpinNoIrqLock::new(Vec::new()),
            loopback_queue: SpinNoIrqLock::new(Vec::new()),
            timer_wheel: TimingWheel::new(),
            core_id,
            event_queue: SpinNoIrqLock::new(alloc::collections::VecDeque::new()),
            net_task_waker: WakerCell::new(),
            last_syn_check_us: AtomicU64::new(0),
            softirq_active: AtomicBool::new(false),
        }
    }

    /// 创建新的 CorePerCpuNet（net_outbound：注入共享 ARP 缓存 Arc）
    #[cfg(feature = "net_outbound")]
    pub fn new(core_id: usize, arp_cache: Arc<ArpCache>) -> Self {
        Self {
            conn_shard: ConnBucket::new(),
            orphan_accepted: SpinNoIrqLock::new(alloc::collections::BTreeMap::new()),
            udp_conn_shard: SpinNoIrqLock::new(alloc::collections::BTreeMap::new()),
            rx_queue: SpinNoIrqLock::new(Vec::new()),
            tx_queue: SpinNoIrqLock::new(Vec::new()),
            loopback_queue: SpinNoIrqLock::new(Vec::new()),
            timer_wheel: TimingWheel::new(),
            core_id,
            event_queue: SpinNoIrqLock::new(alloc::collections::VecDeque::new()),
            net_task_waker: WakerCell::new(),
            last_syn_check_us: AtomicU64::new(0),
            softirq_active: AtomicBool::new(false),
            arp_cache,
        }
    }

    /// 处理入站帧队列
    pub fn process_rx_queue(
        &self,
        local_ip: Ipv4Address,
        local_mac: MacAddr,
        gateway_mac: MacAddr,
        port_table: &SpinNoIrqLock<alloc::collections::BTreeMap<u16, Arc<TcpListener>>>,
    ) {
        let frames: Vec<Vec<u8>> = self.rx_queue.lock().drain(..).collect();

        for frame in frames {
            self.process_frame(&frame, local_ip, local_mac, gateway_mac, port_table, None);
        }
    }

    /// net_outbound: 把本 core 的 tx_queue 排空到真实网卡。
    ///
    /// 锁序：device 是 LEAF。本函数先把 tx_queue drain 到本地 `frames` 并【释放】tx_queue 锁，
    /// 之后才接触 `dev`（device 锁由调用者持有）。背压时仅在 push-back 一瞬重新获取 tx_queue，
    /// 且绝不在持有 device 时再去拿 core/rx_buf。
    #[cfg(feature = "net_outbound")]
    pub fn drain_tx_to_device(&self, dev: &mut dyn crate::devices::NetDevice) {
        // 1) 排空 tx_queue 到本地并立刻释放锁（不在持锁状态下碰设备）
        let frames: alloc::vec::Vec<alloc::vec::Vec<u8>> = self.tx_queue.lock().drain(..).collect();
        // 先回收已完成的 TX 描述符，腾出发送槽位
        let _ = dev.recycle_tx_buffer();
        for frame in frames {
            if !dev.can_transmit() {
                // 有界背压：把当前帧放回 tx_queue 头部，保持原有顺序，下一轮再发
                self.tx_queue.lock().insert(0, frame);
                break;
            }
            // alloc_tx_buffer(size) 会 set_packet_len(size)，因此 packet_mut() 恰好是 size 字节，
            // 位于 virtio header 之后；拷贝 L2 整帧不会覆盖 header。
            if let Ok(mut buf) = dev.alloc_tx_buffer(frame.len()) {
                buf.packet_mut().copy_from_slice(&frame); // packet_mut().len() == frame.len()
                let _ = dev.transmit(buf);
            }
        }
    }

    /// net_outbound: 从真实网卡收帧并塞进本 core 的 rx_queue（由 process_rx_queue 走既有 ingress 路径）。
    ///
    /// 有界预算 MAX_RX；先把帧 copy 出来再 recycle（recycle 按值消费 buf）；遇到 Err 立即 break，
    /// 既避免空环热循环（Err(Again)=空），也避免 recycle 失败时静默泄漏整条 RX 环。
    #[cfg(feature = "net_outbound")]
    pub fn poll_device_rx(&self, dev: &mut dyn crate::devices::NetDevice) {
        const MAX_RX: usize = 64;
        for _ in 0..MAX_RX {
            match dev.receive() {
                Ok(buf) => {
                    // 先把帧 copy 出来（recycle 会按值消费 buf）
                    self.rx_queue.lock().push(buf.packet().to_vec());
                    // recycle_rx_buffer 按值消费 buf，可能返回 Err(BadState)。Err 时 buf 已被
                    // 消费+drop（不回 RX 环）→ 环会收缩；帧本轮已存，无本轮丢数据，但持续失败会
                    // 排空整条环，故记账 + break 以避免热循环静默泄漏每个描述符。
                    if dev.recycle_rx_buffer(buf).is_err() {
                        log::warn!("[poll_device_rx] recycle_rx_buffer failed; RX ring slot lost");
                        break;
                    }
                }
                Err(_) => break, // Err(DevError::Again) == 空环
            }
        }
    }

    /// 处理 loopback 帧队列
    /// ★ Budget-based: 预算制防霸占，可以安全提高限制
    pub fn process_loopback(
        &self,
        local_ip: Ipv4Address,
        local_mac: MacAddr,
        gateway_mac: MacAddr,
        port_table: &SpinNoIrqLock<alloc::collections::BTreeMap<u16, Arc<TcpListener>>>,
    ) {
        const MAX_LOOPBACK_FRAMES: usize = 128;
        let frames: Vec<Vec<u8>> = {
            let mut lb = self.loopback_queue.lock();
            let drain_count = MAX_LOOPBACK_FRAMES.min(lb.len());
            let drained: Vec<Vec<u8>> = lb.drain(..drain_count).collect();
            drained
        };
        // 同一个 egress/send 已经生成的多帧必须作为一个发布批次进入接收缓冲区。记录本批
        // 碰到的连接，暂缓 ingress 中的读唤醒，全部帧处理完后再逐连接统一发布一次。
        let mut deferred_read_wakes: Vec<Arc<TcpConnection>> = Vec::new();
        for frame in &frames {
            self.process_frame(
                frame,
                local_ip,
                local_mac,
                gateway_mac,
                port_table,
                Some(&mut deferred_read_wakes),
            );
        }
        for conn in deferred_read_wakes {
            conn.finish_read_wake_deferral();
        }
    }

    /// 处理定时器到期。返回是否有定时器到期被处理（供 net_softirq 判断 did_work）。
    /// ★[SYN 重传] 新增 local_mac 参数:SynSent 重发 SYN 帧需要构帧 MAC(唯一调用点 net_softirq 持有)。
    pub fn process_timers(&self, local_mac: MacAddr) -> bool {
        // ★ 快速路径：无到期定时器时跳过
        let expired = self.timer_wheel.check_expired();
        if expired.is_empty() {
            return false;
        }
        for entry in expired {
            if let Some(conn) = self.conn_shard.get_by_id(entry.conn_id) {
                match entry.timer_type {
                    TimerKind::Retransmit => {
                        // ★ 先检查是否需要重传，不需要则跳过且不重新调度
                        // 必须在 retransmit_segment() 之前检查，因为该函数会设置 snd_nxt=snd_una
                        {
                            let core = conn.core.lock();
                            let state = core.state;
                            // ★ Bug #39: TimeWait 绝对不能重传
                            // TimeWait 连接只负责 ACK，不能发数据或 FIN
                            if state == TcpFsmState::TimeWait || state == TcpFsmState::Closed {
                                continue;
                            }
                            // ★[SYN 重传·永卡 SynSent 根治] 握手 SYN 不入 sent_queue、egress 也只发
                            //   tx_buf 数据——原重传路径对 SynSent【什么都不重发】,首发 SYN/SYN-ACK 偶发
                            //   丢失(如 net_softirq 反压提前退出)后连接永卡 SynSent、connect 永等 writable
                            //   (iperf/netperf 非确定性挂死实测解剖:tcp#N SynSent wr_wait=true 数十秒不动)。
                            //   此处专门重发 SYN:超限则按 abandoned 语义放弃并唤醒等待者报错。
                            if state == TcpFsmState::SynSent {
                                let isn = core.snd_una;
                                drop(core);
                                let give_up = {
                                    let mut c = conn.core.lock();
                                    c.retransmit_count += 1;
                                    // 指数退避:1s→2s→4s… cap 8s(loopback 场景丢帧即刻可补,无需长等)。
                                    c.rto = (c.rto * 2).min(8_000);
                                    c.retransmit_count > crate::net::tcp::MAX_RETRANSMIT
                                };
                                if give_up {
                                    let conn_id = conn.conn_id;
                                    log::warn!(
                                        "[CorePerCpuNet{}] conn {} SYN retransmit exhausted, abandoning",
                                        self.core_id,
                                        conn_id
                                    );
                                    let removed = self.conn_shard.remove_by_id(conn_id);
                                    self.timer_wheel.cancel_all(conn_id);
                                    if let Some(rc) = removed {
                                        rc.core.lock().state = TcpFsmState::Closed;
                                        rc.request_read_wake();
                                        rc.write_waker.wake();
                                        rc.tx_buf.lock().deallocate();
                                        rc.rx_buf.lock().deallocate();
                                    }
                                    continue;
                                }
                                let lep = *conn.local_endpoint.lock();
                                let rep = *conn.remote_endpoint.lock();
                                // ★ src 通配回退:connect 未显式 bind 时 local_endpoint.addr 是 0.0.0.0/::,
                                //   直接构帧则对端 SYN-ACK 回不来(坏帧)——与 tcp_connect 首发同语义,
                                //   loopback 场景按对端族回退 127.0.0.1/::1。
                                let src_ip = if lep.addr.is_unspecified() {
                                    IpAddress::v4(127, 0, 0, 1)
                                } else {
                                    lep.addr
                                };
                                let syn = crate::net::wire_util::build_tcp_frame(
                                    local_mac,
                                    local_mac,
                                    src_ip,
                                    rep.addr,
                                    lep.port,
                                    rep.port,
                                    isn,
                                    0,
                                    crate::net::wire_util::TcpFlags::SYN,
                                    crate::net::wire_util::rx_window(crate::net::tcp::TCP_BUF_SIZE),
                                    &[],
                                );
                                #[cfg(feature = "diag")]
                                log::debug!(
                                    "[SYNRTX] conn {} retransmit SYN isn={} rto_next={}",
                                    conn.conn_id,
                                    isn,
                                    conn.core.lock().rto
                                );
                                let is_lb = rep.addr.is_loopback() || lep.addr == rep.addr;
                                if is_lb {
                                    self.push_loopback(syn);
                                } else {
                                    self.tx_queue.lock().push(syn);
                                }
                                let rto = conn.core.lock().rto;
                                self.timer_wheel.schedule(
                                    conn.conn_id,
                                    TimerKind::Retransmit,
                                    (rto as u64) * 1000,
                                );
                                continue;
                            }
                            let has_unacked_data = core.snd_una != core.snd_nxt;

                            // ★ need_fin 涵盖场景：
                            // 1. Established + shutdown_writing + tx_buf空: 主动关闭首次 FIN
                            // 2. CloseWait + shutdown_writing + tx_buf空: 被动关闭首次 FIN
                            // 3. FinWait1: 主动关闭 FIN 重传
                            // 4. LastAck: 被动关闭 FIN 重传
                            // ★ Bug #41: 必须检查 tx_buf 空！否则 CloseWait + shutdown + tx_buf非空
                            // 时 need_fin=true 但 FIN 发不出（tx_buf_empty 检查阻止），
                            // retransmit_segment 重置 snd_nxt 后又被 need_fin=true 触发 → 无限循环
                            let tx_buf_empty = conn.tx_buf.lock().is_empty();
                            let need_fin = (conn
                                .shutdown_writing
                                .load(core::sync::atomic::Ordering::Acquire)
                                && (state == TcpFsmState::Established
                                    || state == TcpFsmState::CloseWait)
                                && tx_buf_empty)
                                || state == TcpFsmState::FinWait1
                                || state == TcpFsmState::LastAck
                                || state == TcpFsmState::Closing;

                            // ★ has_pending_data 只在连接活跃且有未确认数据时才有意义
                            // ★ Bug #42: 如果 has_unacked_data=false（所有数据已 ACK），
                            // tx_buf 中的数据只是等待发送（不是重传），此时触发重传是无效的
                            // （零窗口场景：available=0，数据发不出去，重传只是空转循环）
                            // 零窗口场景应由 persist timer 处理
                            let has_pending_data = has_unacked_data
                                && (state == TcpFsmState::Established
                                    || state == TcpFsmState::CloseWait)
                                && !conn.tx_buf.lock().is_empty();

                            if !has_unacked_data && !has_pending_data && !need_fin {
                                // 没有未确认数据、无待发送数据、不需要发/重传 FIN → 跳过重传，不重新调度
                                continue;
                            }
                        }
                        let abandoned = super::tcp::retransmit::retransmit_segment(&conn);
                        // ★ 方案E：检查是否放弃连接（超过最大重传次数）
                        if abandoned {
                            let conn_id = conn.conn_id;
                            log::info!(
                                "[CorePerCpuNet{}] conn {} abandoned after max retransmits, removing from shard",
                                self.core_id,
                                conn_id
                            );
                            // ★ 先从 conn_shard 移除（释放 conn_shard 锁），再 deallocate（释放缓冲区锁 → 堆锁）
                            // 避免在 SpinNoIrqLock 内触发堆分配器锁造成 ABBA 死锁
                            let removed = self.conn_shard.remove_by_id(conn_id);
                            self.timer_wheel.cancel_all(conn_id);
                            if let Some(rc) = removed {
                                // ★ 放弃连接前必须唤醒 socket 等待者：置 Closed 并唤醒读写 waker，
                                //   否则用户态阻塞在 recv/select 的任务永远收不到 EOF/错误 → 永久卡死。
                                rc.core.lock().state = TcpFsmState::Closed;
                                rc.request_read_wake();
                                rc.write_waker.wake();
                                rc.tx_buf.lock().deallocate();
                                rc.rx_buf.lock().deallocate();
                            }
                            continue; // 不重新调度定时器
                        }
                        // ★ Phase 1.1: 推入 Egress 事件
                        self.enqueue_event(NetEvt::Egress {
                            conn_id: conn.conn_id,
                        });
                        // 重新调度 retransmit timer
                        let core = conn.core.lock();
                        self.timer_wheel.schedule(
                            conn.conn_id,
                            TimerKind::Retransmit,
                            (core.rto as u64) * 1000, // ms → us
                        );
                    }
                    TimerKind::TimeWait => {
                        let conn_id = conn.conn_id;
                        log::info!(
                            "[CorePerCpuNet] conn {} TimeWait expired, removing",
                            conn_id
                        );
                        // ★ 方案E：先移除再 deallocate，避免 SpinNoIrqLock 内触发堆锁
                        let removed = self.conn_shard.remove_by_id(conn_id);
                        self.timer_wheel.cancel_all(conn_id);
                        if let Some(rc) = removed {
                            rc.tx_buf.lock().deallocate();
                            rc.rx_buf.lock().deallocate();
                        }
                    }
                    TimerKind::Persist => {
                        let mut core = conn.core.lock();
                        if super::tcp::persist::on_persist_timeout(&mut core) {
                            conn.egress_pending
                                .store(true, core::sync::atomic::Ordering::Release);
                            // ★ Phase 1.1: 推入 PersistProbe 事件
                            self.enqueue_event(NetEvt::PersistProbe {
                                conn_id: conn.conn_id,
                            });
                            // 重新调度 persist 定时器
                            let interval = super::tcp::persist::persist_interval_us(&core);
                            drop(core);
                            self.timer_wheel
                                .schedule(conn.conn_id, TimerKind::Persist, interval);
                        }
                    }
                    TimerKind::DelayedAck => {
                        let mut core = conn.core.lock();
                        if super::tcp::delayed_ack::on_delayed_ack_timeout(&mut core) {
                            conn.egress_pending
                                .store(true, core::sync::atomic::Ordering::Release);
                            // ★ Phase 1.1: 推入 DelayedAck 事件
                            self.enqueue_event(NetEvt::DelayedAck {
                                conn_id: conn.conn_id,
                            });
                        }
                    }
                }
            }
            // 连接已关闭/不存在，静默跳过
        }
        true
    }

    /// 处理待发送帧
    pub fn process_pending_egress(
        &self,
        local_mac: MacAddr,
        _local_ip: Ipv4Address,
        gateway_mac: MacAddr,
    ) {
        // ★ Phase 1.1: 先处理事件队列中的所有事件（设置 egress_pending 标志）
        // 这确保事件驱动的连接也被处理
        let events = self.drain_events();
        for event in &events {
            match event {
                NetEvt::Egress { conn_id } => {
                    if let Some(conn) = self.conn_shard.get_by_id(*conn_id) {
                        conn.egress_pending
                            .store(true, core::sync::atomic::Ordering::Release);
                    }
                }
                NetEvt::PersistProbe { conn_id } => {
                    if let Some(conn) = self.conn_shard.get_by_id(*conn_id) {
                        conn.egress_pending
                            .store(true, core::sync::atomic::Ordering::Release);
                    }
                }
                NetEvt::DelayedAck { conn_id } => {
                    if let Some(conn) = self.conn_shard.get_by_id(*conn_id) {
                        conn.egress_pending
                            .store(true, core::sync::atomic::Ordering::Release);
                    }
                }
            }
        }

        self.conn_shard.for_each_egress_pending(|conn| {
            #[cfg(feature = "field_trace")]
            {
                let local = *conn.local_endpoint.lock();
                let remote = *conn.remote_endpoint.lock();
                if local.port == 12865
                    || remote.port == 12865
                    || local.port == 8080
                    || remote.port == 8080
                {
                    let state = conn.core.lock().state;
                    let tx_len = conn.tx_buf.lock().len();
                    crate::println!(
                        "[NETPERF_TRACE EGRESS_BEGIN] core={} conn={} state={:?} {} -> {} tx_len={}",
                        self.core_id,
                        conn.conn_id,
                        state,
                        local,
                        remote,
                        tx_len
                    );
                }
            }
            // ★ [方案P·接收序列单写者] reader(tcp_recv)腾空 rx_buf 后 push_event 置 egress_pending；
            //   在此 net_softirq 单上下文把 oo_queue 回填进 rx_buf 并推进 rcv_nxt(全局唯一写接收态处)。
            //   bounded 回填保证 rcv_nxt 与 rx_buf 严格一致；随后正常 egress 会捎带发出更新后的窗口。
            super::tcp::state_machine::drain_oo_to_rx(conn);
            // ★ Phase 1.3: 清理 sent_queue 中已确认的段
            let acked_new_data = {
                let core = conn.core.lock();
                let snd_una = core.snd_una;
                drop(core);
                let mut sent_q = conn.sent_queue.lock();
                let mut removed = false;
                while let Some(front) = sent_q.front() {
                    let seg_end = front.seq.wrapping_add(front.data.len() as u32);
                    if super::tcp::wrapping_lte(seg_end, snd_una) {
                        sent_q.pop_front();
                        removed = true;
                    } else {
                        break;
                    }
                }
                removed
            };
            // ★ [iperf loopback 卡死修复] RFC 6298 §5.3：ACK 确认了新数据 → 重置重传定时器。
            //   原先只在"发了新数据"后(本函数末 548 处)重排定时器；窗口停顿期(对端 rx_buf 满、发送方
            //   停发)虽有 ACK 在流，定时器却不被重排，按陈旧 RTO 误触发 spurious retransmit，叠加
            //   loopback-race(snd_nxt=ack) 与 retransmit 回填 tx_buf 致 seq 错位 → 对端 rcv_nxt 卡住、
            //   snd_una 卡死、sent_queue 空无法重传 → abandon。这里在确认新数据时重置：仍有在途则
            //   重排到 now+RTO，全部确认则取消（避免无谓 spurious 触发）。
            if acked_new_data {
                let core = conn.core.lock();
                let (una, nxt, rto) = (core.snd_una, core.snd_nxt, core.rto);
                drop(core);
                if una != nxt {
                    self.timer_wheel.schedule(conn.conn_id, TimerKind::Retransmit, (rto as u64) * 1000);
                } else {
                    self.timer_wheel.cancel(conn.conn_id, TimerKind::Retransmit);
                }
            }

            // ★ Bug #9 修复：重构 egress 处理，避免 conn.core 双重加锁
            // 原代码在 delayed_ack_pending=false 时，core 锁未释放就再次 conn.core.lock() → 死锁
            // 新方案：先从 core 提取所有需要的信息，再 drop core，最后用提取的信息构建帧
            // 注意：闭包中不能用 return（会退出整个 process_pending_egress），用 if/else if/else 替代

            // 阶段一：提取信息，立即释放 core 锁
            let info: Option<EgressMeta> = {
                // ★ SMP ABBA 修复 (rx_buf↔core)：tcp_recv 在 rx_buf 空分支持有 rx_buf 时锁 core
                //   (tcp_ops.rs tcp_recv)；本 egress 路径若持有 core 时锁 rx_buf 即构成相反锁序，
                //   两核同时操作同一 conn（用户态 tcp_recv vs inline tcp_send 的 egress flush）→
                //   SpinNoIrqLock 关中断硬自旋 ABBA 死锁。与 send_ack_frame 的 Bug #70 同源。
                //   smp 下先把 rx_buf 窗口读入局部并释放 rx_buf，再锁 core，消除 core 持有期间锁 rx_buf。
                #[cfg(feature = "smp")]
                let rx_window_val = wire_util::rx_window(conn.rx_buf.lock().space());
                let core = conn.core.lock();
                let should_skip = !core.state.is_connected()
                    && core.state != TcpFsmState::FinWait1
                    && core.state != TcpFsmState::CloseWait
                    && core.state != TcpFsmState::LastAck
                    && core.state != TcpFsmState::SynReceived
                    && core.state != TcpFsmState::TimeWait;

                if should_skip {
                    conn.egress_pending.store(false, core::sync::atomic::Ordering::Release);
                    None
                } else {
                    // ★[IPv6] 直接取 IpAddress(v4/v6 均可),不再把 v6 过滤成 None。
                    let remote_ip = conn.remote_endpoint.lock().addr;
                    let conn_local_ip = conn.local_endpoint.lock().addr;
                    Some(EgressMeta {
                        state: core.state,
                        remote_ip,
                        conn_local_ip,
                        is_loopback: remote_ip.is_loopback() || remote_ip == conn_local_ip,
                        seq: core.snd_nxt,
                        ack: core.rcv_nxt,
                        #[cfg(not(feature = "smp"))]
                        window: wire_util::rx_window(conn.rx_buf.lock().space()),
                        #[cfg(feature = "smp")]
                        window: rx_window_val,
                        delayed_ack_pending: core.delayed_ack_pending,
                        remote_port: conn.remote_endpoint.lock().port,
                        local_port: conn.local_endpoint.lock().port,
                    })
                }
                // core lock dropped here
            };

            // 阶段二：根据状态构建和发送帧（不持有 conn.core 锁）
            if let Some(info) = info {
                if info.state == TcpFsmState::SynReceived {
                    // ── SynReceived: 发送 SYN-ACK ──
                    log::info!("[CorePerCpuNet{}] egress: sending SYN-ACK for conn {} {} -> {}",
                        self.core_id, conn.conn_id, info.local_port, info.remote_port);
                    // SYN-ACK: seq = ISN (snd_nxt - 1, 因为 init_syn_received 已经 +1), ack = rcv_nxt
                    let syn_ack_seq = info.seq.wrapping_sub(1); // ISN
                    let frame = wire_util::build_tcp_frame(
                        local_mac,
                        if info.is_loopback { local_mac } else { gateway_mac },
                        info.conn_local_ip,
                        info.remote_ip,
                        info.local_port,
                        info.remote_port,
                        syn_ack_seq,
                        info.ack,
                        wire_util::TcpFlags::SYN | wire_util::TcpFlags::ACK,
                        info.window,
                        &[],
                    );
                    if info.is_loopback {
                        self.push_loopback(frame);
                    } else {
                        self.tx_queue.lock().push(frame);
                    }
                    conn.egress_pending.store(false, core::sync::atomic::Ordering::Release);
                } else if info.state == TcpFsmState::TimeWait {
                    // ── TimeWait: 只发延迟 ACK，绝不能发数据或 FIN ──
                    // ★ Bug #39 修复：TimeWait 连接只负责 ACK 重传的 FIN，
                    // 绝不能从 tx_buf 发数据，否则会创建 unACKed 数据触发
                    // 无限重传循环（snd_nxt 推进 → 重传定时器 → 重置 → 再发）
                    if info.delayed_ack_pending {
                        log::info!("[CorePerCpuNet{}] egress: TimeWait delayed ACK for conn {}", self.core_id, conn.conn_id);
                        send_ack_frame(conn, self, local_mac, info.conn_local_ip, gateway_mac);
                        let mut core = conn.core.lock();
                        core.delayed_ack_pending = false;
                        core.delayed_ack_count = 0;
                    }
                    // 调度 TimeWait 定时器（仅首次进入 TimeWait 时调度）
                    // ★ loopback 下跳过 60s TimeWait，避免阻塞测试间端口复用
                    {
                        let mut core = conn.core.lock();
                        if !core.timewait_timer_scheduled {
                            core.timewait_timer_scheduled = true;
                            let timeout = if info.is_loopback {
                                100_000 // loopback: 100ms（足够处理重传的FIN）
                            } else {
                                TIME_WAIT_US
                            };
                            drop(core);
                            self.timer_wheel.schedule(
                                conn.conn_id,
                                TimerKind::TimeWait,
                                timeout,
                            );
                            log::info!("[CorePerCpuNet{}] TimeWait timer scheduled for conn {} ({}ms, loopback={})",
                                self.core_id, conn.conn_id, timeout / 1000, info.is_loopback);
                        }
                    }
                    conn.egress_pending.store(false, core::sync::atomic::Ordering::Release);
                } else {
                    // ── Established/FinWait/CloseWait/LastAck: 延迟 ACK + 数据发送 ──
                    // ★ 批量 ACK：count >= BATCH_SIZE 或 tx_buf 空（无数据捎带）时发送
                    let should_ack = {
                        let core = conn.core.lock();
                        let batch_flush = super::tcp::delayed_ack::should_flush_delayed_ack(&core);
                        let tx_empty = conn.tx_buf.lock().len() == 0;
                        let flush = batch_flush || (core.delayed_ack_pending && tx_empty);
                        flush
                    };
                    if should_ack {
                        send_ack_frame(conn, self, local_mac, info.conn_local_ip, gateway_mac);
                        let mut core = conn.core.lock();
                        core.delayed_ack_pending = false;
                        core.delayed_ack_count = 0;
                    }

                    // 数据发送 — 连续发送直到 tx_buf 空、窗口满 或 字节预算耗尽
                    // ★ 外层 net_softirq 的 MAX_ROUNDS(=64) 轮次预算与下方 MAX_EGRESS_BYTES 字节预算已防霸占，此处无需额外分段限制
                    const MAX_EGRESS_BYTES: usize = 256 * 1024;
                    let mut bytes_sent = 0;
                    // ★ 修复：延迟批量 push — 先收集 loopback 帧到本地 Vec，
                    // 循环结束后一次性 push 到 loopback_queue，避免多核并发 drain 导致乱序
                    let mut pending_lb_frames: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
                    let is_loopback = info.is_loopback;
                    loop {
                        if bytes_sent >= MAX_EGRESS_BYTES { break; }
                        let available = {
                            let mut core = conn.core.lock();
                            let avail = core.available_send_window();
                            if avail > 0 {
                                avail
                            } else if core.rexmit_unacked {
                                // ★[修复零窗口死锁] 接收窗口为 0,但有未确认数据待重传:重传已发送数据
                                //   不受接收窗口限制(RFC),放行【一个 MSS】重发 [snd_una,...) 填补对端空洞。
                                //   发完即清标志(本轮只放行一次,新数据仍受窗口限);空洞填上后对端 rcv_nxt
                                //   推进、rx_buf 腾空、窗口重开→打破"零窗口+空洞"死锁。
                                core.rexmit_unacked = false;
                                TCP_MSS as u32
                            } else {
                                0
                            }
                        };
                        if available == 0 { break; }
                        // ★ SMP ABBA 修复：先从 tx_buf 读取数据并释放锁，再获取 core 锁。
                        //   不可替代性：SMP 下本 egress 回调以 tx_buf→core 顺序持锁，而
                        //   process_timers / retransmit_segment / FIN-check 以 core→tx_buf
                        //   顺序持锁；两核（如用户态 tcp_send 的 inline flush 与 home 核
                        //   NetIrqTask）同时操作同一 conn 时形成 ABBA 死锁，SpinNoIrqLock
                        //   关中断硬自旋无法抢占。读出数据后立即 drop tx_buf，使本路径不再
                        //   在持有 tx_buf 时获取 core，消除相反锁序。
                        #[cfg(feature = "smp")]
                        let (n, data) = {
                            let mut tx_buf = conn.tx_buf.lock();
                            let to_send = (available as usize).min(tx_buf.len()).min(TCP_MSS);
                            if to_send == 0 { break; }
                            let mut data = alloc::vec![0u8; to_send];
                            let n = tx_buf.read_slice(&mut data);
                            if n == 0 { break; }
                            data.truncate(n);
                            (n, data)
                        }; // tx_buf 锁已释放

                        #[cfg(not(feature = "smp"))]
                        let mut tx_buf = conn.tx_buf.lock();
                        #[cfg(not(feature = "smp"))]
                        let to_send = (available as usize).min(tx_buf.len()).min(TCP_MSS);
                        #[cfg(not(feature = "smp"))]
                        {
                            if to_send == 0 { break; }
                        }
                        #[cfg(not(feature = "smp"))]
                        let mut data = alloc::vec![0u8; to_send];
                        #[cfg(not(feature = "smp"))]
                        let n = tx_buf.read_slice(&mut data);
                        #[cfg(not(feature = "smp"))]
                        {
                            if n == 0 { break; }
                        }
                        #[cfg(not(feature = "smp"))]
                        data.truncate(n);
                        // ★ SMP ABBA 修复 (rx_buf↔core)：smp 下先读 rx_buf 窗口入局部再锁 core，
                        //   消除 core 持有期间锁 rx_buf（与 tcp_recv 的 rx_buf→core 相反序）。
                        #[cfg(feature = "smp")]
                        let rx_window_val = wire_util::rx_window(conn.rx_buf.lock().space());
                        let (flags, seq, ack, window) = {
                            let core = conn.core.lock();
                            let flags = if core.state == TcpFsmState::FinWait1
                                || core.state == TcpFsmState::LastAck
                            {
                                wire_util::TcpFlags::PSH | wire_util::TcpFlags::ACK | wire_util::TcpFlags::FIN
                            } else {
                                wire_util::TcpFlags::PSH | wire_util::TcpFlags::ACK
                            };
                            #[cfg(not(feature = "smp"))]
                            { (flags, core.snd_nxt, core.rcv_nxt, wire_util::rx_window(conn.rx_buf.lock().space())) }
                            #[cfg(feature = "smp")]
                            { (flags, core.snd_nxt, core.rcv_nxt, rx_window_val) }
                        };

                        let frame = wire_util::build_tcp_frame(
                            local_mac,
                            if is_loopback { local_mac } else { gateway_mac },
                            info.conn_local_ip,
                            info.remote_ip,
                            info.local_port,
                            info.remote_port,
                            seq,
                            ack,
                            flags,
                            window,
                            &data,
                        );

                        // ★ 修复：loopback 帧先收集到本地 Vec，不立即 push
                        if is_loopback {
                            pending_lb_frames.push(frame);
                        } else {
                            self.tx_queue.lock().push(frame);
                        }

                        // 更新 snd_nxt
                        let seq_for_sent = {
                            let mut core = conn.core.lock();
                            let seq_for_sent = core.snd_nxt;
                            core.snd_nxt = core.snd_nxt.wrapping_add(n as u32);
                            if flags & wire_util::TcpFlags::FIN != 0 {
                                core.snd_nxt = core.snd_nxt.wrapping_add(1);
                                if core.state == TcpFsmState::FinWait1 {
                                    core.state = TcpFsmState::FinWait2;
                                }
                            }
                            // 发送新数据后调度 retransmit timer
                            if core.snd_una != core.snd_nxt {
                                let rto_us = (core.rto as u64) * 1000;
                                drop(core);
                                self.timer_wheel.schedule(
                                    conn.conn_id,
                                    TimerKind::Retransmit,
                                    rto_us,
                                );
                            }
                            seq_for_sent
                        };
                        // ★ Phase 1.3: 将发送的数据段存入 sent_queue，用于重传
                        conn.sent_queue.lock().push_back(super::tcp::TxSegment {
                            seq: seq_for_sent,
                            data: data.clone(),
                        });
                        bytes_sent += n;
                    } // end of loop (drain-until-empty data sending)
                    // ★ 修复：一次性批量 push 所有 loopback 帧，保证顺序不被并发 drain 打乱
                    if !pending_lb_frames.is_empty() {
                        #[cfg(feature = "field_trace")]
                        if info.local_port == 12865
                            || info.remote_port == 12865
                            || info.local_port == 8080
                            || info.remote_port == 8080
                        {
                            crate::println!(
                                "[NETPERF_TRACE LOOPBACK_QUEUE] core={} conn={} frames={} bytes_sent={} q_before={}",
                                self.core_id,
                                conn.conn_id,
                                pending_lb_frames.len(),
                                bytes_sent,
                                self.loopback_queue.lock().len()
                            );
                        }
                        self.loopback_queue.lock().extend(pending_lb_frames);
                    }

                    // ★ Phase 0: Persist timer — 零窗口时启动持久探测
                    // 当 available=0 且 snd_wnd=0 时，需要定期发送 1 字节探测包
                    // 以触发对端回复 ACK（携带最新窗口）
                    {
                        let mut core = conn.core.lock();
                        if core.snd_wnd == 0 && core.state.is_connected()
                            && !core.persist_active
                            && !self.timer_wheel.has_timer(conn.conn_id, TimerKind::Persist)
                        {
                            core.persist_active = true;
                            let interval = super::tcp::persist::persist_interval_us(&core);
                            drop(core);
                            self.timer_wheel.schedule(
                                conn.conn_id,
                                TimerKind::Persist,
                                interval,
                            );
                        }
                    }

                    // ★ Phase 0: Persist probe — 发送 1 字节窗口探测
                    // 当 snd_wnd=0 且 tx_buf 非空时，发送 1 字节探测数据
                    // 这是 persist timer 的实际动作：即使窗口为 0 也必须尝试发送
                    {
                        // ★ SMP ABBA 修复：先检查 / 读取 tx_buf（lock+drop），再获取 core 锁。
                        //   不可替代性：原始 core→tx_buf（need_probe 判断）与 tx_buf→core
                        //   （探测发送）两处嵌套混用；SMP 下后者与 process_timers/egress 的
                        //   core→tx_buf 在两核间形成 ABBA。读出后立即 drop tx_buf，统一为
                        //   "先 tx_buf 后 core 且不同时持有"。
                        #[cfg(feature = "smp")]
                        {
                            let tx_buf_has_data = conn.tx_buf.lock().len() > 0;
                            let core = conn.core.lock();
                            let need_probe = core.snd_wnd == 0
                                && core.state.is_connected()
                                && tx_buf_has_data;
                            drop(core);

                            if need_probe {
                                // 先从 tx_buf 读取探测数据并释放锁，再获取 core 锁
                                let probe_data = {
                                    let mut tx_buf = conn.tx_buf.lock();
                                    if tx_buf.len() > 0 {
                                        let mut probe = [0u8; 1];
                                        let probe_len = tx_buf.read_slice(&mut probe);
                                        if probe_len > 0 {
                                            Some((probe, probe_len))
                                        } else { None }
                                    } else { None }
                                }; // tx_buf 锁已释放

                                if let Some((probe, probe_len)) = probe_data {
                                    // ★ SMP ABBA 修复 (rx_buf↔core)：本块为 smp-only，先读 rx_buf 窗口
                                    //   入局部再锁 core，消除 core 持有期间锁 rx_buf（与 tcp_recv 相反序）。
                                    let rx_window_val = wire_util::rx_window(conn.rx_buf.lock().space());
                                    let (seq, ack, window) = {
                                        let mut core = conn.core.lock();
                                        let seq = core.snd_nxt;
                                        core.snd_nxt = core.snd_nxt.wrapping_add(probe_len as u32);
                                        (seq, core.rcv_nxt, rx_window_val)
                                    };
                                    let frame = wire_util::build_tcp_frame(
                                        local_mac,
                                        if info.is_loopback { local_mac } else { gateway_mac },
                                        info.conn_local_ip,
                                        info.remote_ip,
                                        info.local_port,
                                        info.remote_port,
                                        seq, ack,
                                        wire_util::TcpFlags::PSH | wire_util::TcpFlags::ACK,
                                        window,
                                        &probe[..probe_len],
                                    );
                                    if info.is_loopback {
                                        log::info!("[CorePerCpuNet{}] persist probe loopback {} -> {} len=1", self.core_id, info.local_port, info.remote_port);
                                        self.push_loopback(frame);
                                    } else {
                                        log::info!("[CorePerCpuNet{}] persist probe TX {} -> {} len=1", self.core_id, info.local_port, info.remote_port);
                                        self.tx_queue.lock().push(frame);
                                    }
                                }
                            }
                        }

                        // ★ 非SMP：原始代码，core→tx_buf 嵌套在单线程下安全
                        #[cfg(not(feature = "smp"))]
                        {
                            let core = conn.core.lock();
                            let need_probe = core.snd_wnd == 0
                                && core.state.is_connected()
                                && conn.tx_buf.lock().len() > 0;
                            drop(core);

                            if need_probe {
                                let mut tx_buf = conn.tx_buf.lock();
                                if tx_buf.len() > 0 {
                                    let mut probe = [0u8; 1];
                                    let probe_len = tx_buf.read_slice(&mut probe);
                                    if probe_len > 0 {
                                        let (seq, ack, window) = {
                                            let mut core = conn.core.lock();
                                            let seq = core.snd_nxt;
                                            core.snd_nxt = core.snd_nxt.wrapping_add(probe_len as u32);
                                            (seq, core.rcv_nxt, wire_util::rx_window(conn.rx_buf.lock().space()))
                                        };
                                        let frame = wire_util::build_tcp_frame(
                                            local_mac,
                                            if info.is_loopback { local_mac } else { gateway_mac },
                                            info.conn_local_ip,
                                            info.remote_ip,
                                            info.local_port,
                                            info.remote_port,
                                            seq, ack,
                                            wire_util::TcpFlags::PSH | wire_util::TcpFlags::ACK,
                                            window,
                                            &probe[..probe_len],
                                        );
                                        if info.is_loopback {
                                            log::info!("[CorePerCpuNet{}] persist probe loopback {} -> {} len=1", self.core_id, info.local_port, info.remote_port);
                                            self.push_loopback(frame);
                                        } else {
                                            log::info!("[CorePerCpuNet{}] persist probe TX {} -> {} len=1", self.core_id, info.local_port, info.remote_port);
                                            self.tx_queue.lock().push(frame);
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // ★ 发送纯 FIN 包（tx_buf 为空但需要关闭写端）
                    // 场景1：shutdown(fd, SHUT_WR) 后，tx_buf 已发完，state=Established → 需要发 FIN 转 FinWait1
                    // 场景2：FinWait1/LastAck 状态下 FIN 重传（retransmit_segment 重置 snd_nxt=snd_una 后）
                    {
                        // ★ 提取判断条件后立即释放锁，避免后续重新加锁时死锁
                        let (state, snd_all_acked, shutdown_wr, tx_buf_empty) = {
                            let core = conn.core.lock();
                            let state = core.state;
                            let snd_all_acked = core.snd_una == core.snd_nxt;
                            let shutdown_wr = conn.shutdown_writing.load(core::sync::atomic::Ordering::Acquire);
                            let tx_buf_empty = conn.tx_buf.lock().is_empty();
                            (state, snd_all_acked, shutdown_wr, tx_buf_empty)
                        };
                        // ★ FIN 发送条件：
                        // 1. Established + 全部已发送数据ACK + tx_buf已空 + shutdown写端：
                        //    tx_buf 可能有未发送数据（对端窗口满），此时不应发 FIN
                        // 2. CloseWait + 全部已发送数据ACK + tx_buf已空 + shutdown写端：
                        //    被动关闭方收到 FIN 后调用 shutdown，同理
                        // 2b. CloseWait + shutdown_wr（无条件）：
                        //    对端已发送 FIN 表示不再接收数据，继续等待 ACK 毫无意义。
                        //    无论 sent_queue 中是否有未确认数据，都应直接发 FIN 进入 LastAck。
                        //    正确语义：RFC 793 规定 CloseWait 端在应用层 close 后应发送 FIN，
                        //    不要求所有在途数据被 ACK。
                        // 3. FinWait1/LastAck + 全部已发送数据ACK：
                        //    FIN 重传场景（retransmit_segment 重置 snd_nxt=snd_una 后）
                        //    不再要求 tx_buf_empty，因为 retransmit 回退后 tx_buf 数据不变
                        // The application may enqueue a final write and close on a
                        // different CPU while this egress pass is draining the
                        // connection.  Never put FIN ahead of bytes that are still
                        // in tx_buf: doing so makes the peer observe EOF before the
                        // queued tail (for example an HTTP response body).  It also
                        // causes the next pass to emit that tail with a sequence
                        // number after FIN, which a conforming peer must discard.
                        let need_fin = (state == TcpFsmState::Established
                            && shutdown_wr
                            && tx_buf_empty)
                            || (state == TcpFsmState::CloseWait
                                && shutdown_wr
                                && tx_buf_empty)
                            || (state == TcpFsmState::FinWait1 && snd_all_acked)
                            || (state == TcpFsmState::LastAck && snd_all_acked)
                            // ★ 修复 Closing livelock：与 FinWait1/LastAck 一致用 snd_all_acked。
                            //   retransmit_segment 重传时把 snd_nxt 重置回 snd_una（snd_all_acked=true），
                            //   原来的 `!snd_all_acked` 在此恒为 false → FIN 永不重发 → 对端收不到可确认
                            //   的报文 → 双方卡 Closing 空转计数到 abandon。simultaneous close(iperf 控制连)必现。
                            || (state == TcpFsmState::Closing && snd_all_acked);

                        if need_fin {
                            // ★ 状态转换：首次 FIN 时转变状态，重传时保持不变
                            let new_state = match state {
                                TcpFsmState::Established => Some(TcpFsmState::FinWait1),
                                TcpFsmState::CloseWait => Some(TcpFsmState::LastAck),
                                _ => None, // FinWait1/LastAck 重传，状态不变
                            };

                            // ★ SMP ABBA 修复 (rx_buf↔core)：smp 下先读 rx_buf 窗口入局部再锁 core，
                            //   消除 core 持有期间锁 rx_buf（与 tcp_recv 的 rx_buf→core 相反序）。
                            #[cfg(feature = "smp")]
                            let rx_window_val = wire_util::rx_window(conn.rx_buf.lock().space());
                            // 重新获取锁：更新状态并提取 seq/ack
                            //   FIN seq = snd_nxt：首发时 snd_nxt==snd_una；重传时 retransmit_segment 已把
                            //   snd_nxt 重置回 snd_una，故每轮 FIN 都落在同一序号 snd_una（正确）。
                            let (seq, ack, window) = {
                                let mut core = conn.core.lock();
                                if let Some(ns) = new_state {
                                    core.state = ns;
                                    log::info!("[CorePerCpuNet{}] FIN: conn {} state -> {:?}", self.core_id, conn.conn_id, ns);
                                } else {
                                    log::info!("[CorePerCpuNet{}] FIN retransmit: conn {} state={:?}", self.core_id, conn.conn_id, state);
                                }
                                let seq = core.snd_nxt;
                                let ack = core.rcv_nxt;
                                #[cfg(not(feature = "smp"))]
                                let window = wire_util::rx_window(conn.rx_buf.lock().space());
                                #[cfg(feature = "smp")]
                                let window = rx_window_val;
                                (seq, ack, window)
                            };

                            let frame = wire_util::build_tcp_frame(
                                local_mac,
                                if info.is_loopback { local_mac } else { gateway_mac },
                                info.conn_local_ip,
                                info.remote_ip,
                                info.local_port,
                                info.remote_port,
                                seq,
                                ack,
                                wire_util::TcpFlags::FIN | wire_util::TcpFlags::ACK,
                                window,
                                &[],
                            );

                            if info.is_loopback {
                                log::info!("[CorePerCpuNet{}] egress: FIN loopback {} -> {} seq={}", self.core_id, info.local_port, info.remote_port, seq);
                                self.push_loopback(frame);
                            } else {
                                log::info!("[CorePerCpuNet{}] egress: FIN TX {} -> {} seq={}", self.core_id, info.local_port, info.remote_port, seq);
                                self.tx_queue.lock().push(frame);
                            }

                            // 再次获取锁：更新 snd_nxt 并调度重传定时器
                            {
                                let mut core = conn.core.lock();
                                core.snd_nxt = core.snd_nxt.wrapping_add(1); // FIN 消耗一个序列号
                                let rto_us = (core.rto as u64) * 1000;
                                drop(core);
                                self.timer_wheel.schedule(
                                    conn.conn_id,
                                    TimerKind::Retransmit,
                                    rto_us,
                                );
                            }
                        }
                    }

                    conn.egress_pending.store(false, core::sync::atomic::Ordering::Release);
                }
            } else {
                conn.egress_pending.store(false, core::sync::atomic::Ordering::Release);
            }
        });
    }

    /// 调度定时器
    pub fn schedule_timer(&self, conn_id: u64, after_us: u64, timer_type: TimerKind) {
        self.timer_wheel.schedule(conn_id, timer_type, after_us);
    }

    /// ★ 入队网络事件【不唤醒 NetIrqTask】——仅供 net_softirq 调用栈【内部】使用
    ///   (process_timers / process_tcp_packet 等)。这些事件会在【同一轮】net_softirq 的
    ///   process_net_events / process_pending_egress 里被处理掉，故无需唤醒；若在此唤醒，会让
    ///   绑核 NetIrqTask【自唤醒】(woken-while-running)→ 处理完立刻被重排重跑 → 退化成忙轮询，
    ///   正是 iperf loopback-TCP 活锁的根源之一。事件驱动模型严格依赖"内部 enqueue 不 wake"。
    #[inline]
    pub fn enqueue_event(&self, event: NetEvt) {
        self.event_queue.lock().push_back(event);
    }

    /// ★ 推入网络事件【并唤醒本核 NetIrqTask】——仅供【外部/用户上下文】(tcp_send/tcp_recv 窗口恢复/
    ///   tcp_shutdown/tcp_close)调用。外部产生的新活必须唤醒异步 NetIrqTask 才能被及时处理。
    #[inline]
    pub fn push_event(&self, event: NetEvt) {
        self.event_queue.lock().push_back(event);
        self.net_task_waker.wake();
    }

    /// ★[P1c·孤儿收养] 回收超时孤儿:listener 关闭时暂存的已建立连接,超过宽限期仍无同端口
    ///   新 listener 收养 → 按 P1 语义 RST 对端 + 唤醒 + 移除(防对端永等)。由 net_softirq 限频调用。
    pub fn reap_orphans(&self, local_mac: MacAddr) {
        const ORPHAN_TIMEOUT_US: u64 = 3_000_000; // 3s 宽限
        let now = crate::timer::get_current_time_us() as u64;
        let expired: alloc::vec::Vec<Arc<TcpConnection>> = {
            let mut map = self.orphan_accepted.lock();
            let mut out = alloc::vec::Vec::new();
            map.retain(|_port, v| {
                v.retain(|(conn, ts)| {
                    if now.wrapping_sub(*ts) > ORPHAN_TIMEOUT_US {
                        out.push(conn.clone());
                        false
                    } else {
                        true
                    }
                });
                !v.is_empty()
            });
            out
        };
        for conn in expired {
            let (snd_nxt, rcv_nxt) = {
                let mut core = conn.core.lock();
                core.state = TcpFsmState::Closed;
                (core.snd_nxt, core.rcv_nxt)
            };
            let lep = *conn.local_endpoint.lock();
            let rep = *conn.remote_endpoint.lock();
            log::info!(
                "[reap_orphans] conn {} unadopted for 3s, RST {}:{}",
                conn.conn_id,
                rep.addr,
                rep.port
            );
            let rst = wire_util::build_tcp_frame(
                local_mac,
                local_mac,
                lep.addr,
                rep.addr,
                lep.port,
                rep.port,
                snd_nxt,
                rcv_nxt,
                wire_util::TcpFlags::RST | wire_util::TcpFlags::ACK,
                0,
                &[],
            );
            if rep.addr.is_loopback() || lep.addr == rep.addr {
                self.push_loopback(rst);
            } else {
                self.tx_queue.lock().push(rst);
            }
            self.timer_wheel.cancel_all(conn.conn_id);
            self.conn_shard.remove_by_id(conn.conn_id);
            conn.request_read_wake();
            conn.write_waker.wake();
            conn.tx_buf.lock().deallocate();
            conn.rx_buf.lock().deallocate();
        }
    }

    /// ★ 推入一帧 loopback 帧【不唤醒】。loopback 帧全部由 net_softirq 调用栈内部(egress/ACK/FIN/RST)
    ///   生成，并在【同一轮】net_softirq 的 MAX_ROUNDS 循环里 drain 处理，故不需要也【不能】唤醒——
    ///   唤醒会造成 NetIrqTask 自唤醒忙轮询(见 enqueue_event 注释)。单核无独立 NetIrqTask，靠
    ///   tcp_connect/tcp_send 的 inline net_softirq 同步 drain，同样不依赖此处唤醒。
    #[inline]
    pub fn push_loopback(&self, frame: alloc::vec::Vec<u8>) {
        self.loopback_queue.lock().push(frame);
    }

    /// ★ Phase 1.1: 排空并返回所有待处理事件
    pub fn drain_events(&self) -> alloc::collections::VecDeque<NetEvt> {
        core::mem::take(&mut *self.event_queue.lock())
    }

    /// 处理单个帧 — 分发到 TCP/UDP/ARP 协议处理
    fn process_frame(
        &self,
        frame: &[u8],
        local_ip: Ipv4Address,
        local_mac: MacAddr,
        gateway_mac: MacAddr,
        port_table: &SpinNoIrqLock<alloc::collections::BTreeMap<u16, Arc<TcpListener>>>,
        deferred_read_wakes: Option<&mut Vec<Arc<TcpConnection>>>,
    ) {
        // 尝试解析 TCP 包
        if let Some(tcp_packet) = TcpPacket::from_frame(frame) {
            self.process_tcp_packet(
                &tcp_packet,
                local_ip,
                local_mac,
                gateway_mac,
                port_table,
                deferred_read_wakes,
            );
            return;
        }

        // 尝试解析 UDP 包
        if let Some(udp_info) = protocol::parse_udp_frame(frame) {
            self.process_udp_packet(&udp_info);
            return;
        }

        // net_outbound: 先从入站 ARP（Reply/Request）学习 (ip,mac)，更新共享缓存并重发 pending 帧。
        // 锁序：arp_cache（entries/pending 均 LEAF）→ tx_queue（LEAF）；绝不在持 core/rx_buf 时进入此块。
        #[cfg(feature = "net_outbound")]
        {
            if let Some((ip, mac)) = arp_protocol::ingress_arp_learn(frame, local_mac, local_ip) {
                self.arp_cache.insert(ip, mac);
                for mut f in self.arp_cache.take_resolved(ip) {
                    if f.len() >= 6 {
                        f[0..6].copy_from_slice(&mac.0); // 重盖 Ethernet dst（原为 BROADCAST 占位）
                    }
                    self.tx_queue.lock().push(f);
                }
            }
        }

        // 尝试解析 ARP 包
        if let Some(reply) = arp_protocol::ingress_arp(frame, local_mac, local_ip) {
            self.tx_queue.lock().push(reply);
            return;
        }

        // ★ 所有解析均失败：记录帧信息用于诊断
        // 可能原因：IP 头损坏、未知协议、帧过短等
        if frame.len() >= 15 {
            let ethtype = u16::from_be_bytes([frame[12], frame[13]]);
            let ip_byte0 = frame[14]; // IPv4 version+IHL byte
            let ip_proto = if frame.len() > 23 { frame[23] } else { 0 };
            log::trace!(
                "[process_frame] frame DROPPED: len={} ethertype=0x{:04x} IP_byte0=0x{:02x}(ver={}) proto={} — not TCP/UDP/ARP",
                frame.len(),
                ethtype,
                ip_byte0,
                ip_byte0 >> 4,
                ip_proto
            );
        } else {
            log::trace!(
                "[process_frame] frame DROPPED: len={} — too short for IP",
                frame.len()
            );
        }
    }

    /// 处理 TCP 包
    fn process_tcp_packet(
        &self,
        packet: &TcpPacket,
        _local_ip: Ipv4Address,
        local_mac: MacAddr,
        gateway_mac: MacAddr,
        port_table: &SpinNoIrqLock<alloc::collections::BTreeMap<u16, Arc<TcpListener>>>,
        mut deferred_read_wakes: Option<&mut Vec<Arc<TcpConnection>>>,
    ) {
        // 构造四元组查找连接
        // ★ Phase 3.3: quad = packet.dst→src（本地→远端视角），rev_quad = 反向
        // 双向匹配是 loopback 场景必需的：SYN-ACK 从 server→client 发出，
        // 此时 quad 方向是 client→server，需要 rev_quad 才能匹配 server 的连接
        let quad = ConnTuple::from_endpoints(&packet.dst_endpoint(), &packet.src_endpoint());
        let rev_quad = quad.reversed();

        // 查找已有连接（双向匹配）
        let conn = self
            .conn_shard
            .get(&quad)
            .or_else(|| self.conn_shard.get(&rev_quad));

        if let Some(conn) = conn {
            if let Some(deferred) = deferred_read_wakes.as_deref_mut() {
                if conn.begin_read_wake_deferral() {
                    deferred.push(conn.clone());
                }
            }
            let matched_via_rev = self.conn_shard.get(&quad).is_none();
            #[cfg(feature = "field_trace")]
            if packet.src_port == 8080 && !packet.payload.is_empty() && packet.payload.len() <= 512
            {
                // Preserve both the 123-byte HTTP header and the normal
                // 284--410-byte JSON body.  The old <=200 probe captured only
                // headers, so a syntactically valid header followed by a
                // truncated/cross-connected body was invisible.
                crate::println!(
                    "[CAGENT_TCP RESPONSE_SEGMENT] core={} conn={} {}:{} -> {}:{} seq={} len={} flags={:#x} hex={:02x?} text={:?}",
                    self.core_id,
                    conn.conn_id,
                    packet.src_ip,
                    packet.src_port,
                    packet.dst_ip,
                    packet.dst_port,
                    packet.seq,
                    packet.payload.len(),
                    packet.flags,
                    packet.payload,
                    core::str::from_utf8(&packet.payload).ok(),
                );
            }
            #[cfg(feature = "field_trace")]
            if packet.src_port == 12865
                || packet.dst_port == 12865
                || packet.src_port == 8080
                || packet.dst_port == 8080
            {
                crate::println!(
                    "[NETPERF_TRACE INGRESS_MATCH] core={} conn={} {}:{} -> {}:{} payload={} flags={:#x} seq={} ack={} rev={}",
                    self.core_id,
                    conn.conn_id,
                    packet.src_ip,
                    packet.src_port,
                    packet.dst_ip,
                    packet.dst_port,
                    packet.payload.len(),
                    packet.flags,
                    packet.seq,
                    packet.ack,
                    matched_via_rev
                );
            }
            let core = conn.core.lock();
            // ★ Bug #1: loopback 场景下 SYN 包通过 rev_quad 匹配到 SynSent 连接
            // 此时 SYN 应交给 listener 处理，而非 ingress_syn_sent（后者会丢弃非 SYN-ACK 包）
            if matched_via_rev && core.state == TcpFsmState::SynSent && packet.is_syn() {
                log::info!(
                    "[CorePerCpuNet{}] SYN matched SynSent conn {} via rev_quad, falling through to listener",
                    self.core_id,
                    conn.conn_id
                );
                drop(core);
                // fall through to listener lookup below
            } else {
                drop(core);
                ingress_tcp(&conn, packet, port_table);
                // ★ 连接进入 Closed 后必须从 conn_shard 移除
                {
                    let core = conn.core.lock();
                    if core.state == TcpFsmState::Closed {
                        drop(core);
                        self.conn_shard.remove_by_id(conn.conn_id);
                    }
                }
                return;
            }
        }

        if packet.is_syn() {
            let dst_port = packet.dst_port;
            let port_table_guard = port_table.lock();
            if let Some(listener) = port_table_guard.get(&dst_port) {
                // ★ 按客户端端口分配 CorePerCpuNet，使 PARALLEL_TCP 多连接分布到不同核心
                let target_core = (packet.src_port as usize) % super::runtime_num_cores();
                if let Some(conn) = listener.on_syn(
                    packet.src_endpoint(),
                    packet.dst_endpoint(),
                    packet.seq,
                    target_core,
                ) {
                    let server_quad =
                        ConnTuple::from_endpoints(&packet.dst_endpoint(), &packet.src_endpoint());
                    self.conn_shard.insert(server_quad, conn.clone());
                    conn.egress_pending
                        .store(true, core::sync::atomic::Ordering::Release);
                    self.enqueue_event(NetEvt::Egress {
                        conn_id: conn.conn_id,
                    });
                    log::info!(
                        "[CorePerCpuNet{}] SYN: conn {} registered on core {}, server_quad={:?}",
                        self.core_id,
                        conn.conn_id,
                        conn.core_id,
                        server_quad
                    );
                    // ★ Phase 2.3: 记录连接亲和性信息（多核时任务应迁移到 conn.core_id）
                    log::info!(
                        "[CorePerCpuNet{}] affinity: conn {} → core {}",
                        self.core_id,
                        conn.conn_id,
                        conn.core_id
                    );
                }
            } else {
                // ★ Bug #15 修复：SYN 到达无 listener 端口，发送 RST
                // RFC 793: 如果端口未监听，必须发送 RST 让客户端立即收到 ECONNREFUSED
                // 否则客户端重传 SYN 等待超时，导致长时间挂起
                let is_loopback = packet.dst_ip.is_loopback() || packet.src_ip == packet.dst_ip;
                if is_loopback {
                    // ★ loopback：静默丢弃 SYN（不回 RST），让 client TCP 重传。
                    //   iperf3 等服务器两次测试间「关旧 listener→开新 listener」有数十毫秒空窗，
                    //   此刻回 RST 会让 client 立即 ECONNREFUSED 且不重试 → 随机误失败；丢弃后
                    //   client 在 ~200ms–1s 后重传 SYN，届时新 listener 已就绪 → 正常建连。
                    log::info!(
                        "[CorePerCpuNet{}] SYN on loopback port {} with no listener (re-listen window) — dropping, client will retransmit",
                        self.core_id,
                        dst_port
                    );
                } else {
                    // ★ 非 loopback：保留 RST（RFC793），真实关闭端口立即 ECONNREFUSED、不挂起（原 Bug #15 初衷）。
                    log::warn!(
                        "[CorePerCpuNet{}] SYN on port {} but NO listener found! port_table has {} entries, ports: {:?} — sending RST",
                        self.core_id,
                        dst_port,
                        port_table_guard.len(),
                        port_table_guard.keys().collect::<alloc::vec::Vec<_>>()
                    );
                    drop(port_table_guard);
                    // ★[IPv6] 仅 IPv4 发 RST(v6 非 loopback 不支持;v6 loopback 的 SYN-无-listener 已在上面丢弃分支处理)。
                    // ★[IPv6] 直接传 IpAddress,build_tcp_frame 按族分发(v6 RST 亦支持)。
                    let rst_frame = wire_util::build_tcp_frame(
                        local_mac,
                        gateway_mac,
                        packet.dst_ip,   // RST 源 IP = 原 SYN 的目的 IP
                        packet.src_ip,   // RST 目的 IP = 原 SYN 的源 IP
                        packet.dst_port, // RST 源端口 = 原 SYN 的目的端口
                        packet.src_port, // RST 目的端口 = 原 SYN 的源端口
                        0,               // RST seq = 0
                        0,               // RST 不需要 ack
                        wire_util::TcpFlags::RST | wire_util::TcpFlags::ACK,
                        0, // window = 0
                        &[],
                    );
                    self.tx_queue.lock().push(rst_frame);
                }
            }
        } else {
            // ★ 防止 RST 风暴：RST 包不响应 RST（RFC 793）
            if packet.is_rst() {
                log::info!(
                    "[CorePerCpuNet{}] packet no match (RST, no conn), silently dropped",
                    self.core_id
                );
                return;
            }
            // ★ 非 SYN 包无匹配连接：发送 RST（针对已关闭的连接）
            // RFC 793: 对于非 SYN 包到达不存在的连接，应发送 RST+ACK
            log::info!(
                "[CorePerCpuNet{}] packet no match (not SYN, no conn), sending RST",
                self.core_id
            );
            let is_loopback = packet.dst_ip.is_loopback() || packet.src_ip == packet.dst_ip;
            // RST 的 seq = 收到的 ack number；如果 ACK 位未置，则 seq=0 且设 ACK
            let (rst_seq, rst_flags) = if packet.flags & wire_util::TcpFlags::ACK != 0 {
                (packet.ack, wire_util::TcpFlags::RST)
            } else {
                (0, wire_util::TcpFlags::RST | wire_util::TcpFlags::ACK)
            };
            // ★[IPv6] 直接传 IpAddress,build_tcp_frame 按族分发(v4/v6 RST 均可)。
            let rst_frame = wire_util::build_tcp_frame(
                local_mac,
                if is_loopback { local_mac } else { gateway_mac },
                packet.dst_ip,
                packet.src_ip,
                packet.dst_port,
                packet.src_port,
                rst_seq,
                0,
                rst_flags,
                0,
                &[],
            );
            if is_loopback {
                self.push_loopback(rst_frame);
            } else {
                self.tx_queue.lock().push(rst_frame);
            }
        }
    }

    /// 处理 UDP 包
    fn process_udp_packet(&self, info: &protocol::UdpPacketInfo) {
        let dst_port = info.dst.port;
        let (conn, matched_by_peer) = {
            let udp_shard = self.udp_conn_shard.lock();
            let conns = match udp_shard.get(&dst_port) {
                Some(v) => v,
                None => {
                    log::debug!(
                        "[process_udp] DROPPED: no UdpConnection on port {} from {}:{} payload_len={}",
                        dst_port,
                        info.src.addr,
                        info.src.port,
                        info.payload.len()
                    );
                    return;
                }
            };
            // ★ 分发策略（与 Linux 一致）：
            // 1. 先找已 connect 且 peer 匹配的 conn
            // 2. 否则投递给未 connect 的 conn（listener）
            let mut best: Option<Arc<UdpConnection>> = None;
            let mut matched_by_peer = false;
            for c in conns.iter() {
                let peer = c.peer_endpoint.lock();
                if let Some(ref peer_ep) = *peer {
                    // 已 connect：检查 peer 是否匹配
                    if peer_ep.addr == info.src.addr && peer_ep.port == info.src.port {
                        best = Some(c.clone());
                        matched_by_peer = true;
                        break;
                    }
                } else if best.is_none() {
                    // 未 connect：作为候选（但不覆盖已找到的 connected match）
                    best = Some(c.clone());
                }
            }
            (best, matched_by_peer)
        };
        if let Some(conn) = conn {
            protocol::ingress_udp(&conn, info.src, info.dst, &info.payload);
        } else {
            log::debug!(
                "[process_udp] DROPPED: no matching UdpConnection on port {} from {}:{} conns_on_port={} payload_len={}",
                dst_port,
                info.src.addr,
                info.src.port,
                self.udp_conn_shard
                    .lock()
                    .get(&dst_port)
                    .map(|v| v.len())
                    .unwrap_or(0),
                info.payload.len()
            );
        }
    }

    /// 注册 UDP 连接到 udp_conn_shard（push 到 Vec）
    pub fn register_udp_conn(&self, port: u16, conn: Arc<UdpConnection>) {
        let mut shard = self.udp_conn_shard.lock();
        shard
            .entry(port)
            .or_insert_with(alloc::vec::Vec::new)
            .push(conn);
    }

    /// 从 udp_conn_shard 移除该端口所有 conn
    pub fn unregister_udp_conn(&self, port: u16) {
        self.udp_conn_shard.lock().remove(&port);
    }

    /// ★ 条件移除：仅当 Vec 中存在与 expected 同一 Arc 的 conn 时才移除
    pub fn unregister_udp_conn_if_match(
        &self,
        port: u16,
        expected: &alloc::sync::Arc<crate::net::udp::socket::UdpConnection>,
    ) {
        let mut shard = self.udp_conn_shard.lock();
        if let Some(vec) = shard.get_mut(&port) {
            vec.retain(|c| !alloc::sync::Arc::ptr_eq(c, expected));
            if vec.is_empty() {
                shard.remove(&port);
            }
        }
    }

    /// 查找 UDP 连接（返回该端口第一个 conn，用于诊断等场景）
    pub fn get_udp_conn(&self, port: u16) -> Option<Arc<UdpConnection>> {
        self.udp_conn_shard
            .lock()
            .get(&port)
            .and_then(|v| v.first().cloned())
    }
}

/// 发送纯 ACK 帧
/// ★ Bug #70: ABBA 死锁修复 — 先提取 core 信息并释放 core 锁，再锁 rx_buf
/// 原代码在持有 core 锁时锁 rx_buf，而 tcp_recv 在持有 rx_buf 时锁 core → 死锁
fn send_ack_frame(
    conn: &Arc<TcpConnection>,
    core_net: &CorePerCpuNet,
    local_mac: MacAddr,
    local_ip: IpAddress,
    gateway_mac: MacAddr,
) {
    // 阶段一：提取 core 信息后立即释放 core 锁
    let (remote_ip, remote_port, local_port, seq, ack) = {
        let core = conn.core.lock();
        // ★[IPv6] 保留 IpAddress(v4/v6),不再把 v6 提前 return 掉。
        let remote_ip = conn.remote_endpoint.lock().addr;
        let remote_port = conn.remote_endpoint.lock().port;
        let local_port = conn.local_endpoint.lock().port;
        let seq = core.snd_nxt;
        let ack = core.rcv_nxt;
        (remote_ip, remote_port, local_port, seq, ack)
        // core 锁在此释放
    };
    // 阶段二：core 锁已释放，安全锁 rx_buf
    let window = wire_util::rx_window(conn.rx_buf.lock().space());

    let is_loopback = remote_ip.is_loopback() || remote_ip == local_ip;
    let frame = wire_util::build_tcp_frame(
        local_mac,
        if is_loopback { local_mac } else { gateway_mac },
        local_ip,
        remote_ip,
        local_port,
        remote_port,
        seq,
        ack,
        wire_util::TcpFlags::ACK,
        window,
        &[],
    );

    if is_loopback {
        core_net.push_loopback(frame);
    } else {
        core_net.tx_queue.lock().push(frame);
    }
}

/// net_outbound + smp: 把一条【入站】帧映射到拥有该连接的 home core。
///
/// 对外发连接而言，回包的 dst_port 就是【我们】本地的临时端口，连接 owner = local_port % N
/// (== net_impl.rs core_for_conn)，故按 dst_port % N 分发（不是 src_port）。
/// ARP / 非 IPv4 / 解析失败 → core 0。全程复用 wire_util 解析器，绝不手撕偏移。
#[cfg(all(feature = "smp", feature = "net_outbound"))]
pub fn demux_home_core(frame: &[u8], num_cores: usize) -> usize {
    use crate::net::wire_util::{
        EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Packet, TcpPacket, UdpPacket,
    };
    let eth = match EthernetFrame::new_checked(frame) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return 0; // ARP / 广播 / 非 IPv4 → core 0
    }
    let ip = match Ipv4Packet::new_checked(eth.payload()) {
        Ok(p) => p,
        Err(_) => return 0,
    };
    let l4 = ip.payload();
    let dst_port = match ip.next_header() {
        IpProtocol::Tcp => TcpPacket::new_checked(l4).ok().map(|p| p.dst_port()),
        IpProtocol::Udp => UdpPacket::new_checked(l4).ok().map(|p| p.dst_port()),
        _ => None,
    };
    match dst_port {
        Some(p) if num_cores > 0 => (p as usize) % num_cores,
        _ => 0,
    }
}
