//! TCP 模块 — 类型定义与再导出
//!
//! 职责：TcpConnection/TcpConnState/TcpFsmState/TcpListener/TcpSocket 定义
//! 再导出：ring_buffer, state_machine, congestion, retransmit 等
//! 禁止：协议处理逻辑（仅类型定义和构造函数）

pub mod congestion;
pub mod delayed_ack;
pub mod listener;
pub mod persist;
pub mod retransmit;
pub mod ring_buffer;
pub mod socket_api;
pub mod state_machine;

use crate::net::wire_util::{IpAddress, IpEndpoint};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU64 as AtomicU64_, Ordering};

use crate::net::tcp::ring_buffer::RingBuffer;
use crate::net::timer_wheel::TimerKind;
use crate::net::waker::WakerCell;
use crate::sync::mutex::SpinNoIrqLock;

// ── [core_net AsyncMutex] TCP 连接锁：单核保持 SpinNoIrqLock 不变；多核换 AsyncMutex（持锁中断开启）──
// 单核：`TcpConnLock<T>` 就是 `SpinNoIrqLock<T>` 本身（类型别名），`.lock()`/`.try_lock()` 即原 spinlock 的方法，
//   故 core/tx_buf/rx_buf 的字段类型、构造、以及 NetIrqTask 处理链里所有 `.lock()` 调用点【字节不变】。
// 多核：`TcpConnLock<T>` 包一层 AsyncMutex，`.lock()`→`lock_spin()`（NetIrqTask 处理链专用，中断开启自旋），
//   `.try_lock()`→`try_lock()`（用户上下文专用，失败 EAGAIN 由 net_retry 重试）。不可在用户上下文阻塞
//   等锁（同核 NetIrqTask 持锁会死锁），故用户路径调用点单独 smp-gate 成 try_lock（见 backend/tcp_ops.rs）。
#[cfg(not(feature = "smp"))]
pub type TcpConnLock<T> = SpinNoIrqLock<T>;
#[cfg(feature = "smp")]
pub use tcp_lock_smp::TcpConnLock;
#[cfg(feature = "smp")]
mod tcp_lock_smp {
    use crate::sync::async_mutex::{AsyncMutex, AsyncMutexGuard};
    /// 多核 TCP 连接锁 = AsyncMutex（持锁期间中断开启，timer/网络中断可驱动重传/persist，
    /// 打破"持锁者需中断驱动事件才能释放锁"的死锁）。
    pub struct TcpConnLock<T>(AsyncMutex<T>);
    impl<T> TcpConnLock<T> {
        #[inline(always)]
        pub const fn new(v: T) -> Self {
            Self(AsyncMutex::new(v))
        }
        /// NetIrqTask 处理链专用：阻塞自旋（中断开启）。等价于单核 SpinNoIrqLock::lock 的语义位置。
        #[inline(always)]
        pub fn lock(&self) -> AsyncMutexGuard<'_, T> {
            self.0.lock_spin()
        }
        /// 用户上下文专用：非阻塞，失败返回 None（调用方返回 EAGAIN，net_retry 重试）。
        #[inline(always)]
        pub fn try_lock(&self) -> Option<AsyncMutexGuard<'_, T>> {
            self.0.try_lock()
        }
    }
}

/// TCP 连接状态枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TcpFsmState {
    Closed,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    Closing,
    TimeWait,
    CloseWait,
    LastAck,
    Listen,
}

impl TcpFsmState {
    /// 是否为已连接状态（可以收发数据）
    pub fn is_connected(&self) -> bool {
        matches!(self, TcpFsmState::Established)
    }

    /// 是否为远程已关闭（收到了 FIN）
    /// 包含 TimeWait：已收到远端 FIN 且双方关闭完成，recv 应返回 EOF
    pub fn is_remote_closed(&self) -> bool {
        matches!(
            self,
            TcpFsmState::CloseWait | TcpFsmState::LastAck | TcpFsmState::TimeWait
        )
    }
}

/// 默认 MSS
pub const TCP_MSS: usize = 1460;

/// TCP 发送/接收缓冲区大小
/// ★ 256KB：原 64KB 在 LA 单核 QEMU TCG 下导致 TCP 测试卡死，根因：
///   64KB rx_buf 在 iperf 等大数据量场景下频繁填满 → RECEIVER_BACKPRESSURE
///   触发 → 发送端 yield → 重新调度后再次快速填满 → 接收端任务永远得不到
///   足够 CPU 时间消费数据。256KB 缓冲区下 iperf 128KB 数据一次全部放入，
///   不触发反压，发送端快速完成，调度器正常切换到接收端。
///   RV 不受影响是因为 SBI ecall 的 timer 中断注入机制在 TCG 中更精确。
pub const TCP_BUF_SIZE: usize = 256 * 1024;

/// TimeWait 超时（微秒）：2MSL ≈ 60s
pub const TIME_WAIT_US: u64 = 60_000_000;

/// 乱序队列最大容量
/// ★ egress batch 可一次性发送 35+ 帧（256KB/1460≈175），
/// 且多个 batch 并发时 oo_queue 可能累积大量条目。
/// 设为 1024 以容纳所有并发乱序帧，防止因队列满 pop 导致永久空洞。
pub const OO_QUEUE_MAX: usize = 1024;

/// 最大重传次数（RFC 6298 §5.5 建议 ≥5）
pub const MAX_RETRANSMIT: u32 = 5;

/// 最大 persist 探测次数
pub const MAX_PERSIST_COUNT: u32 = 15;

/// 半连接 SYN 超时（微秒）：30s
pub const SYN_TIMEOUT_US: u64 = 30_000_000;

/// 乱序段条目
#[derive(Debug, Clone)]
pub struct OooSegment {
    /// 段起始序号
    pub seq: u32,
    /// 段数据
    pub data: alloc::vec::Vec<u8>,
}

/// TCP 连接核心状态（SoftIRQ 中操作，受 TcpConnLock 保护：单核 SpinNoIrqLock，多核 AsyncMutex）
pub struct TcpConnState {
    // ── 发送端状态 ──
    /// 最小未确认序号
    pub snd_una: u32,
    /// 下一个发送序号
    pub snd_nxt: u32,
    /// 发送窗口（对端通告）
    pub snd_wnd: u16,
    /// 窗口更新序号
    pub snd_wl1: u32,
    /// 窗口更新 ACK
    pub snd_wl2: u32,
    /// 拥塞窗口
    pub cwnd: u32,
    /// 慢启动阈值
    pub ssthresh: u32,
    /// 重复 ACK 计数
    pub dup_ack_count: u32,
    /// 是否处于快恢复中
    pub in_fast_recovery: bool,

    // ── 接收端状态 ──
    /// 期望接收的下一个序号
    pub rcv_nxt: u32,
    /// 接收窗口（本地通告）
    pub rcv_wnd: u16,
    /// 乱序段队列（按 seq 排序）
    pub oo_queue: alloc::vec::Vec<OooSegment>,

    // ── RTT 估计 ──
    /// 平滑 RTT（毫秒）
    pub srtt: u32,
    /// RTT 方差（毫秒）
    pub rttvar: u32,
    /// 重传超时（毫秒）
    pub rto: u32,
    /// 最近一次发送数据的时间戳（微秒），用于 RTT 测量
    pub tx_timestamp_us: u64,
    /// 正在等待 ACK 的最早序号（用于 RTT 采样）
    pub rtt_seq: u32,
    /// 是否已收到对 rtt_seq 的 ACK 采样
    pub rtt_sampled: bool,

    // ── TCP 状态 ──
    pub state: TcpFsmState,

    // ── 延迟 ACK 计数 ──
    /// 自上次 ACK 以来收到的全尺寸段数
    pub delayed_ack_count: u32,
    /// 是否有待发送的延迟 ACK
    pub delayed_ack_pending: bool,

    // ── TimeWait 定时器 ──
    /// TimeWait 定时器是否已调度（防止重复调度）
    pub timewait_timer_scheduled: bool,

    // ── Persist Timer ──
    /// Persist timer 是否已启动（防止重复调度）
    /// ★ Phase 0: 零窗口探测定时器，snd_wnd=0 时启动
    pub persist_active: bool,

    // ── 重传计数 ──
    /// 累计重传次数（RFC 6298 §5.5: 超过上限后放弃连接）
    pub retransmit_count: u32,
    /// 累计 persist 探测次数
    pub persist_count: u32,
    /// ★[修复零窗口死锁] RTO 重传已置位:egress 据此在【接收窗口为 0】时仍放行一个段,
    /// 重发已发送的未确认数据(填补对端空洞)——重传不受接收窗口限制(RFC 793/1122)。发完即清。
    pub rexmit_unacked: bool,
    /// 半连接创建时间（微秒），用于 SYN 超时清理
    pub syn_created_us: u64,
}

impl TcpConnState {
    /// 创建新的 TCP 连接核心状态（Closed 状态）
    pub fn new() -> Self {
        Self {
            snd_una: 0,
            snd_nxt: 0,
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: 0,
            // ★ 初始拥塞窗口取 RFC 6928 的 IW10(= 10 MSS ≈ 14.6KB),而非 RFC 5681 的 2 MSS。
            //   Linux 自 3.0 起即用 IW10,这是当前事实标准。
            //
            //   为什么必须改:官方 cagent 的 mock LLM 服务器 `simple_llm_server` 只做【一次】
            //   read(fd, buf, 65535) 就要拿到整个 HTTP 请求(反汇编 handle_client 实证:
            //   整个函数里 <read> 仅出现一次、只判返回值 <=0、不按 Content-Length 补读)。
            //   而 agent 第二轮请求带完整对话历史约 3-4KB > 2920,IW=2 时第一轮 egress
            //   只发得出 2920 字节就因 available_send_window()==0 而 break,剩余要等 ACK
            //   撑大 cwnd 才发；接收方一有数据就被唤醒,服务器那唯一一次 read 只拿到前半截
            //   → 回 {"error":"No body"} → agent 报 "No choices in response" → exit 255。
            //   这正是题一 CAgent「每 6 轮偶发一次、随机命中某条用例」的根因。
            //
            //   IW10 让 3-4KB 的请求在【同一轮 egress】里发完:这些段会被批量 push 进
            //   loopback_queue(见 core_net.rs 的"一次性 push 避免乱序"),再被
            //   process_loopback 一次 drain 光,全部落进 rx_buf 之后接收方才醒 → 一次 read 拿全。
            //
            //   ⚠️刻意【不】放大 MSS:实测把环回 MSS 提到 16K/64K 会踩到栈里大量
            //   "一个段 ≤1460" 的隐含假设,导致偶发无限重传挂死(retry 涨到 384、整机空转)。
            //   分段大小一字不动、只放开一轮能发几个段,是达成同样效果的最小改动。
            cwnd: TCP_MSS as u32 * 10,
            ssthresh: u32::MAX,
            dup_ack_count: 0,
            in_fast_recovery: false,
            rcv_nxt: 0,
            // ★ 修复：u16 最大值 65535，TCP_BUF_SIZE(256KB)=262144 直接 as u16 会溢出归零
            //   窗口为 0 会导致对端认为本端拒绝接收数据，触发 persist probe 异常
            rcv_wnd: TCP_BUF_SIZE.min(u16::MAX as usize) as u16,
            oo_queue: alloc::vec::Vec::new(),
            srtt: 1000,  // 默认 1s
            rttvar: 500, // 默认 500ms
            rto: 1000,   // 默认 1s
            tx_timestamp_us: 0,
            rtt_seq: 0,
            rtt_sampled: false,
            state: TcpFsmState::Closed,
            delayed_ack_count: 0,
            delayed_ack_pending: false,
            timewait_timer_scheduled: false,
            persist_active: false,
            retransmit_count: 0,
            persist_count: 0,
            rexmit_unacked: false,
            syn_created_us: 0,
        }
    }

    /// 初始化为 SYN_SENT 状态（主动连接）
    pub fn init_syn_sent(&mut self, isn: u32) {
        self.snd_una = isn;
        self.snd_nxt = isn.wrapping_add(1); // SYN 占用一个序号
        self.snd_wnd = 0;
        self.rcv_nxt = 0;
        self.rcv_wnd = TCP_BUF_SIZE.min(u16::MAX as usize) as u16;
        self.state = TcpFsmState::SynSent;
        self.cwnd = TCP_MSS as u32 * 2;
        self.ssthresh = u32::MAX;
        self.dup_ack_count = 0;
        self.in_fast_recovery = false;
        self.rtt_seq = isn.wrapping_add(1);
        self.rtt_sampled = false;
    }

    /// 初始化为 SYN_RECEIVED 状态（被动连接）
    pub fn init_syn_received(&mut self, isn: u32, peer_isn: u32) {
        self.snd_una = isn;
        self.snd_nxt = isn.wrapping_add(1); // SYN-ACK 占用一个序号
        self.snd_wnd = 0;
        self.rcv_nxt = peer_isn.wrapping_add(1); // SYN 占用一个序号
        self.rcv_wnd = TCP_BUF_SIZE.min(u16::MAX as usize) as u16;
        self.state = TcpFsmState::SynReceived;
        self.cwnd = TCP_MSS as u32 * 2;
        self.ssthresh = u32::MAX;
        self.dup_ack_count = 0;
        self.in_fast_recovery = false;
        self.rtt_seq = isn.wrapping_add(1);
        self.rtt_sampled = false;
    }

    /// 计算当前可用发送窗口
    pub fn available_send_window(&self) -> u32 {
        let window = self.snd_wnd as u32;
        let in_flight = self.snd_nxt.wrapping_sub(self.snd_una);
        let congestion = self.cwnd;
        let win = window.min(congestion);
        win.saturating_sub(in_flight)
    }

    /// 尝试从乱序队列中提取按序数据
    /// 返回应写入接收缓冲区的连续数据
    pub fn drain_oo_queue(&mut self) -> alloc::vec::Vec<u8> {
        let mut result = alloc::vec::Vec::new();
        loop {
            let mut found = false;
            if let Some(pos) = self.oo_queue.iter().position(|seg| seg.seq == self.rcv_nxt) {
                let seg = self.oo_queue.remove(pos);
                let seg_end = seg.seq.wrapping_add(seg.data.len() as u32);
                result.extend_from_slice(&seg.data);
                self.rcv_nxt = seg_end;
                found = true;
            }
            if !found {
                break;
            }
        }
        result
    }

    /// ★ [方案P] 受 rx_buf 剩余空间约束地 drain oo_queue：只取从 rcv_nxt 起【连续、且整段放得下】的段，
    ///   每取一段即推进 rcv_nxt。
    ///   不可替代性：原 drain_oo_queue 一次性推进 rcv_nxt 并返回全部数据，若 rx_buf 写不下，调用方
    ///   write_slice 部分写入 → rcv_nxt 已超前但数据未入 rx_buf → 永久空洞(实测 -P16 接收端反复 rx 满，
    ///   此路径高频触发)。bounded 版保证"推进多少 rcv_nxt 就有多少数据进 rx_buf"，序列与缓冲严格一致。
    ///   仅供 net_softirq 单上下文调用(接收序列单写者)。
    pub fn drain_oo_queue_bounded(&mut self, max: usize) -> alloc::vec::Vec<u8> {
        let mut result = alloc::vec::Vec::new();
        loop {
            let pos = match self.oo_queue.iter().position(|seg| seg.seq == self.rcv_nxt) {
                Some(p) => p,
                None => break, // 头部不连续(真空洞)或队列空
            };
            let seg_len = self.oo_queue[pos].data.len();
            if result.len() + seg_len > max {
                break; // 整段放不下，留到 reader 进一步腾空后再取(段 ≤ MSS，rx_buf 很快有空间)
            }
            let seg = self.oo_queue.remove(pos);
            let seg_end = seg.seq.wrapping_add(seg.data.len() as u32);
            result.extend_from_slice(&seg.data);
            self.rcv_nxt = seg_end;
        }
        result
    }

    /// 将乱序段插入队列（保持有序，去重）
    pub fn insert_oo_segment(&mut self, seg: OooSegment) {
        // 去重：如果已有相同 seq 的段，跳过
        if self.oo_queue.iter().any(|s| s.seq == seg.seq) {
            return;
        }
        // 按序号插入
        let pos = self
            .oo_queue
            .iter()
            .position(|s| s.seq > seg.seq)
            .unwrap_or(self.oo_queue.len());
        self.oo_queue.insert(pos, seg);
        // ★ 队列限制：只在真正超过上限时丢弃最末（最大seq）条目
        // 并记录警告以便调试
        if self.oo_queue.len() > OO_QUEUE_MAX {
            if let Some(dropped) = self.oo_queue.pop() {
                log::warn!(
                    "[OO_QUEUE] queue full ({}), dropped seq={} len={}",
                    OO_QUEUE_MAX,
                    dropped.seq,
                    dropped.data.len()
                );
            }
        }
    }

    /// 记录发送时间戳用于 RTT 测量
    pub fn record_tx_timestamp(&mut self, now_us: u64) {
        // 仅在尚未采样时记录（Karn 算法：不对重传包采样）
        if !self.rtt_sampled {
            self.tx_timestamp_us = now_us;
            self.rtt_seq = self.snd_nxt;
        }
    }

    /// 计算并返回 RTT 样本（微秒），如果 ACK 覆盖了 rtt_seq
    pub fn sample_rtt(&mut self, ack: u32, now_us: u64) -> Option<u64> {
        if self.rtt_sampled {
            return None;
        }
        // ack 是否覆盖了 rtt_seq（即确认了我们记录时间戳时发送的数据）
        if wrapping_lte(self.rtt_seq, ack) && self.tx_timestamp_us > 0 {
            self.rtt_sampled = true;
            let rtt = now_us.saturating_sub(self.tx_timestamp_us);
            Some(rtt)
        } else {
            None
        }
    }
}

/// 无符号 32 位回绕比较：a <= b（考虑回绕）。
/// ★ 修复：原实现 `a.wrapping_sub(b) > 0x8000_0000` 对 a==b 返回 false（0 > 0x8000_0000=false），
///   实为严格 `a < b`，与命名/语义不符——导致 ack==snd_nxt 的正常 ack 误判为"loopback race"刷屏、
///   `ack_sent_queue` 漏删 seg_end==new_una 的已确认段等 off-by-one。正解：a<=b ⟺ (b-a) 回绕后落在
///   [0, 2^31)（含 0），即 `b.wrapping_sub(a) < 0x8000_0000`。
pub fn wrapping_lte(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < 0x8000_0000
}

/// 已发送但未确认的数据段（用于重传）
/// ★ Phase 1.3: 替代从 tx_buf 读取的错误重传方式
#[derive(Debug, Clone)]
pub struct TxSegment {
    /// 段起始序号
    pub seq: u32,
    /// 段数据
    pub data: alloc::vec::Vec<u8>,
}

/// TCP 连接（Arc 包装，在 ConnBucket 和 socket_api 之间共享）
pub struct TcpConnection {
    /// 连接 ID（全局唯一）
    pub conn_id: u64,
    /// 核心状态（单核 SpinNoIrqLock；多核 AsyncMutex，见 TcpConnLock）
    pub core: TcpConnLock<TcpConnState>,
    /// 发送缓冲区
    pub tx_buf: TcpConnLock<RingBuffer>,
    /// 接收缓冲区
    pub rx_buf: TcpConnLock<RingBuffer>,
    /// 本地端点
    pub local_endpoint: SpinNoIrqLock<IpEndpoint>,
    /// 远端端点
    pub remote_endpoint: SpinNoIrqLock<IpEndpoint>,
    /// 读 waker
    pub read_waker: WakerCell,
    /// loopback 批处理期间暂缓发布读唤醒。
    ///
    /// 一个 send() 可能按 MSS 拆成多帧；这些帧已经在同一 softirq 批次中生成时，必须先把
    /// 整批字节发布到 rx_buf，再让读者运行。否则 SMP 下读者可能只读到第一帧并把一个完整
    /// 应用层消息误判为短消息。真实网卡收包与不同 send/batch 之间仍保持正常的流式短读语义。
    read_wake_deferred: AtomicBool,
    /// 暂缓期间至少发生过一次读状态变化；结束批处理时统一唤醒一次。
    read_wake_pending: AtomicBool,
    /// 写 waker
    pub write_waker: WakerCell,
    /// 是否有待发送数据
    pub egress_pending: AtomicBool,
    /// 是否已调用 shutdown(WR)，需要发送 FIN
    pub shutdown_writing: AtomicBool,
    /// 所属 core_id（阶段一恒为 0）
    pub core_id: usize,
    /// ★ Phase 1.3: 已发送但未确认的数据段队列（用于重传）
    /// 当 snd_una 推进时，从前端移除已确认的段
    /// 当重传时，从此队列读取而非 tx_buf
    pub sent_queue: SpinNoIrqLock<alloc::collections::VecDeque<TxSegment>>,
    /// ★ ABBA-safe 并发保护：标记是否有上下文正在 data path 中处理数据
    /// 防止多个执行上下文同时用过期 rcv_nxt snapshot 处理同一 conn 的帧
    pub data_inflight: AtomicBool,
    /// Non-zero only for an active-open socket that owns an ephemeral/bound
    /// client port in the global registry.  The lease follows the connection,
    /// not the file descriptor: close must retain it until the closing FSM is
    /// actually removed from the connection shard.
    port_owner_handle: AtomicU64,
}

/// 全局连接 ID 计数器
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

impl TcpConnection {
    /// 创建新的 TCP 连接（Closed 状态）
    pub fn new(local: IpEndpoint, remote: IpEndpoint, core_id: usize) -> Arc<Self> {
        let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            conn_id,
            core: TcpConnLock::new(TcpConnState::new()),
            tx_buf: TcpConnLock::new(RingBuffer::new(TCP_BUF_SIZE)),
            rx_buf: TcpConnLock::new(RingBuffer::new(TCP_BUF_SIZE)),
            local_endpoint: SpinNoIrqLock::new(local),
            remote_endpoint: SpinNoIrqLock::new(remote),
            read_waker: WakerCell::new(),
            read_wake_deferred: AtomicBool::new(false),
            read_wake_pending: AtomicBool::new(false),
            write_waker: WakerCell::new(),
            egress_pending: AtomicBool::new(false),
            shutdown_writing: AtomicBool::new(false),
            core_id,
            sent_queue: SpinNoIrqLock::new(alloc::collections::VecDeque::new()),
            data_inflight: AtomicBool::new(false),
            port_owner_handle: AtomicU64::new(0),
        })
    }

    #[inline]
    pub fn set_port_owner_handle(&self, handle: u64) {
        self.port_owner_handle.store(handle, Ordering::Release);
    }

    /// 尝试成为本连接当前 loopback 批次的唤醒延迟所有者。
    /// 返回 true 时，调用者必须在批次结束时调用 finish_read_wake_deferral()。
    #[inline]
    pub fn begin_read_wake_deferral(&self) -> bool {
        self.read_wake_deferred
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// loopback 批次还在向 rx_buf 发布后续分段。读路径必须在持有
    /// rx_buf 锁时检查此位，避免已经在运行的 reader 在两个 MSS 分段之间
    /// 消费半个应用层消息。
    #[inline]
    pub fn read_delivery_deferred(&self) -> bool {
        self.read_wake_deferred.load(Ordering::Acquire)
    }

    /// 发布一次“接收状态已变化”。非批处理路径立即唤醒；批处理路径只记账。
    #[inline]
    pub fn request_read_wake(&self) {
        let _ = self.request_read_wake_observed();
    }

    /// 与 request_read_wake 相同，但返回本次是否真正向执行器发布了唤醒。
    /// 诊断构建也必须经过这个批次门，不能为了打印观测值而绕过延迟唤醒。
    #[inline]
    pub fn request_read_wake_observed(&self) -> bool {
        self.read_wake_pending.store(true, Ordering::Release);
        // 与 finish 的 store(false)+swap 构成无丢唤醒交接：无论请求落在清位前还是清位后，
        // 至少一方会取走 pending=true 并执行 wake()。
        if !self.read_wake_deferred.load(Ordering::Acquire)
            && self.read_wake_pending.swap(false, Ordering::AcqRel)
        {
            #[cfg(feature = "field_trace")]
            {
                self.read_waker.wake_observed()
            }
            #[cfg(not(feature = "field_trace"))]
            {
                self.read_waker.wake();
                true
            }
        } else {
            false
        }
    }

    /// 结束本连接的 loopback 批次；整批最多发布一次读唤醒。
    #[inline]
    pub fn finish_read_wake_deferral(&self) {
        self.read_wake_deferred.store(false, Ordering::Release);
        if self.read_wake_pending.swap(false, Ordering::AcqRel) {
            self.read_waker.wake();
        }
    }
}

impl Drop for TcpConnection {
    fn drop(&mut self) {
        let handle = self.port_owner_handle.load(Ordering::Acquire);
        if handle == 0 {
            return;
        }
        let local = *self.local_endpoint.lock();
        let ipver = match local.addr {
            IpAddress::Ipv4(_) => crate::net::backend::net_impl::PortIpVer::V4,
            IpAddress::Ipv6(_) => crate::net::backend::net_impl::PortIpVer::V6,
        };
        crate::net::backend::net_impl::PORT_REGISTRY.release_tcp_connection(
            crate::net::backend::net_impl::make_port_key(
                local.port,
                crate::net::backend::net_impl::PortProtocol::Tcp,
                ipver,
            ),
            handle,
        );
    }
}

/// 四元组连接键（双向匹配）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnTuple {
    pub local_ip: IpAddress,
    pub local_port: u16,
    pub remote_ip: IpAddress,
    pub remote_port: u16,
}

impl ConnTuple {
    /// 从端点创建四元组
    pub fn from_endpoints(local: &IpEndpoint, remote: &IpEndpoint) -> Self {
        // ★[IPv6] 直接保留 IpAddress(v4/v6 均精确入键;此前把 v6 塌成 [0,0,0,0] 会让同端口多条 v6 连接键冲突)。
        Self {
            local_ip: local.addr,
            local_port: local.port,
            remote_ip: remote.addr,
            remote_port: remote.port,
        }
    }

    /// 反向四元组（用于双向匹配）
    pub fn reversed(&self) -> Self {
        Self {
            local_ip: self.remote_ip,
            local_port: self.remote_port,
            remote_ip: self.local_ip,
            remote_port: self.local_port,
        }
    }
}
