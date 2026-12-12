//! UdpConnection 与 UdpSocket

use crate::net::socket::PollState;
use crate::net::waker::WakerCell;
use crate::net::wire_util::{IpAddress, IpEndpoint, IpListenEndpoint};
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::sys_error::SysError;
use alloc::collections::VecDeque;
use alloc::sync::Arc;

/// 每条 UDP 连接接收缓冲的字节上限（SO_RCVBUF 语义）。
/// UDP 无流控：当用户态 recvfrom 跟不上入站速率时，接收队列若无界增长会吃光内核堆。
/// 超过此上限的入站报文直接丢弃——这正是真实内核的行为，netperf/iperf 的 UDP
/// 测试本就把丢包计入统计。2 MiB 足以吸收调度抖动带来的突发，又把单 socket 内存
/// 钉死在常数级（远小于 256 MiB 内核堆）。
pub const UDP_RX_CAP_BYTES: usize = 2 * 1024 * 1024;

/// UDP 数据报
pub struct UdpPacket {
    pub remote: IpEndpoint,
    pub data: alloc::vec::Vec<u8>,
}

/// UDP 连接（Arc 包装）
pub struct UdpConnection {
    /// 本地端点
    pub local_endpoint: SpinNoIrqLock<Option<IpListenEndpoint>>,
    /// 远端端点
    pub peer_endpoint: SpinNoIrqLock<Option<IpEndpoint>>,
    /// 接收队列
    pub rx_queue: SpinNoIrqLock<VecDeque<UdpPacket>>,
    /// 接收队列当前占用字节数（始终在持有 rx_queue 锁时更新，故 Relaxed 即可）。
    pub rx_bytes: core::sync::atomic::AtomicUsize,
    /// IPv4 multicast hop limit used when constructing outbound datagrams.
    pub multicast_ttl: core::sync::atomic::AtomicU8,
    /// 读 waker
    pub read_waker: WakerCell,
    /// 写 waker
    pub write_waker: WakerCell,
}

impl UdpConnection {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            local_endpoint: SpinNoIrqLock::new(None),
            peer_endpoint: SpinNoIrqLock::new(None),
            rx_queue: SpinNoIrqLock::new(VecDeque::new()),
            rx_bytes: core::sync::atomic::AtomicUsize::new(0),
            multicast_ttl: core::sync::atomic::AtomicU8::new(1),
            read_waker: WakerCell::new(),
            write_waker: WakerCell::new(),
        })
    }
}
