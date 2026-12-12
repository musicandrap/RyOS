//! NetBackend trait 定义

pub mod net_impl;
pub mod tcp_ops;

use crate::net::socket::PollState;
use crate::net::wire_util::{IpEndpoint, Ipv4Address, MacAddr};
use crate::syscall::sys_error::SysError;
use alloc::sync::Arc;
use core::task::Waker;

/// 网络后端 trait — RyOS 自研后端
pub trait NetBackend: Send + Sync {
    // ── TCP 生命周期 ──

    /// 创建 TCP socket，返回 handle
    fn tcp_socket(&self) -> Result<u64, SysError>;

    /// 绑定 TCP socket 到本地地址
    fn tcp_bind(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError>;

    /// SO_REUSEADDR 绑定 — 允许重用端口
    fn tcp_bind_reuse(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError> {
        Err(SysError::EADDRINUSE)
    }

    /// 开始监听
    fn tcp_listen(&self, handle: u64) -> Result<(), SysError>;

    /// 接受连接，返回新 socket 的 handle
    fn tcp_accept(&self, handle: u64) -> Result<u64, SysError>;

    /// 注册 TCP accept waker — 当新连接到达时唤醒等待 accept 的任务
    fn register_accept_waker(&self, handle: u64, waker: &Waker) {
        let _ = (handle, waker);
    }

    /// 注册 TCP read waker — 当数据到达或 FIN 到来时唤醒阻塞的 recv
    fn register_read_waker(&self, handle: u64, waker: &Waker) {
        let _ = (handle, waker);
    }

    /// 注册 TCP write waker — 当发送缓冲区有空间或连接建立时唤醒阻塞的 send/connect
    fn register_write_waker(&self, handle: u64, waker: &Waker) {
        let _ = (handle, waker);
    }

    /// 注册 UDP read waker — 当 UDP 数据到达时唤醒阻塞的 recvfrom
    fn register_udp_read_waker(&self, handle: u64, waker: &Waker) {
        let _ = (handle, waker);
    }
    /// 注册 UDP write waker — 发送资源恢复时唤醒阻塞的 sendto
    fn register_udp_write_waker(&self, handle: u64, waker: &Waker) {
        let _ = (handle, waker);
    }

    /// 主动连接
    fn tcp_connect(&self, handle: u64, remote: IpEndpoint) -> Result<(), SysError>;

    /// 发送数据
    fn tcp_send(&self, handle: u64, data: &[u8]) -> Result<usize, SysError>;

    /// 接收数据
    fn tcp_recv(&self, handle: u64, buf: &mut [u8]) -> Result<usize, SysError>;

    /// 空窥接收数据，不移动 TCP 接收缓冲区读指针。
    fn tcp_peek(&self, handle: u64, buf: &mut [u8]) -> Result<usize, SysError>;

    /// 关闭连接
    fn tcp_shutdown(&self, handle: u64, how: i32) -> Result<(), SysError>;

    /// 关闭 socket
    fn tcp_close(&self, handle: u64);

    /// 查询 socket 状态
    fn tcp_poll(&self, handle: u64) -> PollState;

    /// 获取本地地址
    fn tcp_local_addr(&self, handle: u64) -> Result<IpEndpoint, SysError>;

    /// 获取远端地址
    fn tcp_peer_addr(&self, handle: u64) -> Result<IpEndpoint, SysError>;

    // ── UDP 生命周期 ──

    /// 创建 UDP socket
    fn udp_socket(&self) -> Result<u64, SysError>;

    /// 绑定 UDP socket
    fn udp_bind(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError>;

    /// SO_REUSEADDR 绑定 UDP — 允许重用端口
    fn udp_bind_reuse(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError> {
        Err(SysError::EADDRINUSE)
    }

    /// UDP 发送
    fn udp_send(&self, handle: u64, data: &[u8], remote: IpEndpoint) -> Result<(), SysError>;

    /// Configure the IPv4 multicast TTL used by this UDP open description.
    fn udp_set_multicast_ttl(&self, handle: u64, ttl: u8) -> Result<(), SysError>;

    /// UDP 接收
    fn udp_recv(&self, handle: u64, buf: &mut [u8]) -> Result<(usize, IpEndpoint), SysError>;

    /// 获取 UDP socket 本地地址（bind 后含实际分配端口）
    fn udp_local_addr(&self, handle: u64) -> Result<IpEndpoint, SysError> {
        Err(SysError::ENOTCONN)
    }

    /// ★ UDP 回环背压探测：目标核回环积压超过阈值时为 true，供发送端协作让路。
    ///   单核下 sendto 紧循环独占 CPU，NetIrqTask/接收端拿不到时间片，帧只会在积压里
    ///   堆到上限后丢弃；发送端据此 yield 一拍即可把"发了即丢"转成有效吞吐。
    ///   SMP 下积压被独立 NetIrqTask 即时排空，该探测几乎恒 false，不改变多核行为。默认 false。
    fn udp_tx_backpressure(&self, remote_port: u16) -> bool {
        let _ = remote_port;
        false
    }

    /// UDP connect — 设置 UdpConnection 的 peer_endpoint（用于入站包按 peer 分发）
    fn udp_connect(&self, handle: u64, peer: IpEndpoint);

    /// `connect(AF_UNSPEC)` 取消 UDP peer 筛选。
    fn udp_disconnect(&self, handle: u64);

    /// 关闭 UDP socket
    fn udp_close(&self, handle: u64);

    /// 查询 UDP socket 状态
    fn udp_poll(&self, handle: u64) -> PollState;

    // ── 驱动 ──

    /// 轮询网络栈
    fn poll(&self);

    /// ★ AsyncMutex: 唤醒所有 NetIrqTask（SMP 异步驱动）。仅 SMP 编译，单核不引入该 trait 方法。
    /// 替代 poll() 的同步调用 — 用户上下文只需唤醒 NetIrqTask，由 NetIrqTask 异步处理 egress/ingress。
    #[cfg(feature = "smp")]
    fn wake_all_net_tasks(&self) {
        // 默认实现：回退到 poll()
        self.poll();
    }

    /// ★[RV smp8 慢·SBI IPI 风暴根治] 只唤醒 handle 连接【所属核】的 NetIrqTask(回环收发同核),而非全 8 核。
    ///   net_retry 每次 EAGAIN 都唤醒全部 → RISC-V 每次发 8 个 SBI IPI(ecall,慢)→ 风暴致 ~10× 慢。
    ///   连接未建(listener/connect 前)兜底唤醒全部。默认回退 wake_all_net_tasks;NetBackendImpl 覆写。
    #[cfg(feature = "smp")]
    fn wake_conn_net_task(&self, _handle: u64) {
        self.wake_all_net_tasks();
    }

    /// 分配临时端口
    fn alloc_port(&self) -> Result<u16, crate::syscall::sys_error::SysError> {
        Err(crate::syscall::sys_error::SysError::EADDRINUSE)
    }

    /// ★[#1] 读并清除 handle 对应连接【所在核】的接收端反压标志(回环收发同核，用 conn.core_id 定位
    ///   本核反压槽)。供 TcpSocket::send 完成后判断是否让出 CPU 给 reader。默认 no-op;NetBackendImpl 覆写。
    fn take_recv_backpressure(&self, _handle: u64) -> bool {
        false
    }

    // ── procfs 枚举(/proc/net/tcp、/proc/net/udp) ──

    /// 枚举全部 TCP socket(监听 socket + conn_shard 里的连接),/proc/net/tcp 用。
    /// 默认空表;NetBackendImpl 覆写。
    fn proc_tcp_entries(&self) -> alloc::vec::Vec<ProcNetEntry> {
        alloc::vec::Vec::new()
    }

    /// 枚举全部 UDP socket(udp_conn_shard),/proc/net/udp 用。默认空表。
    fn proc_udp_entries(&self) -> alloc::vec::Vec<ProcNetEntry> {
        alloc::vec::Vec::new()
    }

    /// Read-only interface configuration snapshot for rtnetlink.  Returning
    /// None is preferable to publishing a fabricated route or address.
    fn net_config_snapshot(&self) -> Option<NetConfigSnapshot> {
        None
    }
}

/// /proc/net/{tcp,udp} 一条记录的最小快照:本地/远端端点 + Linux 状态码。
/// state 取 Linux include/net/tcp_states.h 数值(ESTABLISHED=1..CLOSING=0x0B),
/// procfs 里以 %02X 打印;UDP 未连接 socket 按 Linux 惯例给 TCP_CLOSE(7)。
pub struct ProcNetEntry {
    pub local: IpEndpoint,
    pub remote: IpEndpoint,
    pub state: u8,
}

#[derive(Clone, Copy)]
pub struct NetConfigSnapshot {
    pub local_ip: Ipv4Address,
    pub gateway_ip: Ipv4Address,
    pub local_mac: MacAddr,
    pub mtu: u32,
}
