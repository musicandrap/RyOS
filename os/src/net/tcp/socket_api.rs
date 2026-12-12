//! TcpSocket 的用户态 API
//!
//! ★ Phase 1 简化：删除冗余的 SocketState（与 tcp_socket.rs 重复），
//!   保留 TcpSocket 结构体作为 NetBackend 的内部数据类型。
//!   实际的用户态 send/recv/connect 由 TcpSock 委托 NetBackend 完成。

use crate::net::wire_util::{IpAddress, IpEndpoint};
use alloc::sync::Arc;

use crate::net::tcp::listener::TcpListener;
use crate::net::tcp::TcpConnection;
use crate::net::waker::WakerCell;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::sys_error::SysError;

/// NetBackend 的 TcpSocket（内部数据类型）
///
/// 与 TcpSock 不同，这是 Backend 层面的 socket 抽象。
/// TcpSock 是用户层面的 socket（由 syscall 使用）。
pub struct TcpSocket {
    /// 底层连接（可能还未建立）
    pub conn: SpinNoIrqLock<Option<Arc<TcpConnection>>>,
    /// 本地端点
    pub local_endpoint: SpinNoIrqLock<Option<IpEndpoint>>,
    /// 远端端点
    pub remote_endpoint: SpinNoIrqLock<Option<IpEndpoint>>,
    /// socket 状态（简化：直接用 u8 存储，与 TcpSock::SocketState 共享编码）
    pub state: core::sync::atomic::AtomicU8,
    /// 非阻塞标志
    pub nonblock: core::sync::atomic::AtomicBool,
    /// shutdown 标志
    pub shutdown_flag: SpinNoIrqLock<u8>,
    /// ★ Bug #XX 修复：存储监听器引用，防止不同 listener 间串 accept
    /// tcp_accept 应使用自己的 listener，而非从 port_table 按端口查找。
    /// 否则旧 socket 的 listener 被替换后，accept 会"偷走"新 listener 的连接。
    pub listener: SpinNoIrqLock<Option<Arc<TcpListener>>>,
}

/// Socket 状态常量（backend 专用编码；与 tcp_socket.rs 的 SocketState 编码不同：那边 Connecting=2/Connected=3/Listening=4，见 tcp_ops.rs Bug #60「两套编码不同」）
pub const SOCKET_CLOSED: u8 = 0;
pub const SOCKET_BUSY: u8 = 1;
pub const SOCKET_LISTENING: u8 = 2;
pub const SOCKET_CONNECTING: u8 = 3;
pub const SOCKET_CONNECTED: u8 = 4;

/// 向后兼容的类型别名（被 tcp_ops.rs 引用）
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketState {
    Closed = 0,
    Bound = 1,
    Listening = 2,
    Connecting = 3,
    Connected = 4,
}

impl From<u8> for SocketState {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Closed,
            1 => Self::Bound,
            2 => Self::Listening,
            3 => Self::Connecting,
            4 => Self::Connected,
            _ => Self::Closed,
        }
    }
}

impl TcpSocket {
    /// 创建新的未连接 socket
    pub fn new() -> Self {
        Self {
            conn: SpinNoIrqLock::new(None),
            local_endpoint: SpinNoIrqLock::new(None),
            remote_endpoint: SpinNoIrqLock::new(None),
            state: core::sync::atomic::AtomicU8::new(SOCKET_CLOSED),
            nonblock: core::sync::atomic::AtomicBool::new(false),
            shutdown_flag: SpinNoIrqLock::new(0),
            listener: SpinNoIrqLock::new(None),
        }
    }

    /// 绑定本地地址
    pub fn bind(&self, ep: IpEndpoint) -> Result<(), SysError> {
        let current_state = self.state.load(core::sync::atomic::Ordering::Acquire);
        if current_state != SOCKET_CLOSED {
            return Err(SysError::EINVAL);
        }
        *self.local_endpoint.lock() = Some(ep);
        self.state
            .store(SOCKET_BUSY, core::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// 开始监听
    pub fn listen(&self) -> Result<(), SysError> {
        let current_state = self.state.load(core::sync::atomic::Ordering::Acquire);
        if current_state != SOCKET_BUSY && current_state != SOCKET_CLOSED {
            return Err(SysError::EINVAL);
        }
        self.state
            .store(SOCKET_LISTENING, core::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// 主动连接
    pub fn connect(&self, remote: IpEndpoint) -> Result<(), SysError> {
        self.state
            .store(SOCKET_CONNECTING, core::sync::atomic::Ordering::Release);
        *self.remote_endpoint.lock() = Some(remote);
        Ok(())
    }

    /// 关闭连接
    pub fn shutdown(&self, how: i32) -> Result<(), SysError> {
        let mut flag = *self.shutdown_flag.lock();
        flag |= match how {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => return Err(SysError::EINVAL),
        };
        *self.shutdown_flag.lock() = flag;
        Ok(())
    }

    /// 设置非阻塞
    pub fn set_nonblocking(&self) {
        self.nonblock
            .store(true, core::sync::atomic::Ordering::Release);
    }

    /// 获取本地地址
    pub fn local_addr(&self) -> Result<IpEndpoint, SysError> {
        self.local_endpoint.lock().ok_or(SysError::ENOTCONN)
    }

    /// 获取远端地址
    pub fn peer_addr(&self) -> Result<IpEndpoint, SysError> {
        self.remote_endpoint.lock().ok_or(SysError::ENOTCONN)
    }
}
