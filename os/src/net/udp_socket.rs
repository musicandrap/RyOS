//! RyOS UDP Socket — 替代 udp_smol::UdpSocket
//!
//! 与 udp_smol::UdpSocket 相同的公开 API，内部委托 NetBackend

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::net::addr::ZERO_IPV4_ENDPOINT;
use crate::net::wire_util::{IpAddress, IpEndpoint, IpListenEndpoint};

use crate::net::socket::PollState;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::sys_error::SysError;
use crate::task::current_task;
use crate::timer::ffi::TimeSpec;
use crate::utils::{get_waker, suspend_now};

/// RyOS UDP Socket — 委托 NetBackend
pub struct UdpSock {
    /// NetBackend handle
    handle: SpinNoIrqLock<Option<u64>>,
    /// 本地端点
    local_endpoint: SpinNoIrqLock<Option<IpListenEndpoint>>,
    /// 远端端点
    peer_endpoint: SpinNoIrqLock<Option<IpEndpoint>>,
    /// 非阻塞标志
    nonblock_flag: AtomicBool,
    /// 地址复用标志
    reuse_addr_flag: AtomicBool,
    /// IPv4 multicast TTL, retained before the lazy backend handle exists.
    multicast_ttl: AtomicU8,
    /// Bit 0 is SHUT_RD and bit 1 is SHUT_WR.  Shutdown is directional and
    /// must not destroy the socket's backend handle; close owns that lifetime.
    shutdown_flag: AtomicU8,
    /// 超时
    pub timeout: SpinNoIrqLock<Option<TimeSpec>>,
}

impl UdpSock {
    /// 创建新的 UDP socket。★[简化·IPv6 剥离] is_ipv6 字段随 v6 支持一并移除(入口已 EAFNOSUPPORT)。
    pub fn new() -> Self {
        Self {
            handle: SpinNoIrqLock::new(None),
            local_endpoint: SpinNoIrqLock::new(None),
            peer_endpoint: SpinNoIrqLock::new(None),
            nonblock_flag: AtomicBool::new(false),
            reuse_addr_flag: AtomicBool::new(false),
            multicast_ttl: AtomicU8::new(1),
            shutdown_flag: AtomicU8::new(0),
            timeout: SpinNoIrqLock::new(None),
        }
    }

    /// 通配地址兜底(★[简化·IPv6 剥离] 恒为 v4 0.0.0.0;v4 socket 行为逐字不变)。
    fn unspec_addr(&self) -> IpAddress {
        IpAddress::Ipv4(crate::net::wire_util::Ipv4Address::UNSPECIFIED)
    }

    /// 获取或分配 handle
    fn get_or_alloc_handle(&self) -> Result<u64, SysError> {
        let mut h = self.handle.lock();
        if let Some(handle) = *h {
            return Ok(handle);
        }
        let handle = crate::net::get_backend().udp_socket()?;
        crate::net::get_backend()
            .udp_set_multicast_ttl(handle, self.multicast_ttl.load(Ordering::Acquire))?;
        *h = Some(handle);
        Ok(handle)
    }

    /// 获取 handle（用于 on_close 时调用 udp_close）
    pub fn handle(&self) -> Option<u64> {
        *self.handle.lock()
    }

    /// 是否非阻塞
    pub fn is_nonblocking(&self) -> bool {
        self.nonblock_flag.load(Ordering::Acquire)
    }

    /// 获取地址复用标志
    pub fn get_reuse_addr(&self) -> bool {
        self.reuse_addr_flag.load(Ordering::Acquire)
    }

    /// 设置地址复用标志
    pub fn set_reuse_addr(&self, reuse_flag: bool) {
        self.reuse_addr_flag.store(reuse_flag, Ordering::Release);
    }

    /// 设置或清除非阻塞状态。`F_SETFL` 可以双向修改
    /// `O_NONBLOCK`，因此传输层不能只提供“一次性开启”。
    pub fn set_nonblock(&self, enabled: bool) {
        self.nonblock_flag.store(enabled, Ordering::Release);
    }

    /// 创建阶段的便利入口。
    pub fn set_nonblocking(&self) {
        self.set_nonblock(true);
    }

    /// 设置 TTL
    pub fn set_ttl(&self, ttl: u8) -> Result<(), SysError> {
        self.multicast_ttl.store(ttl, Ordering::Release);
        if let Some(handle) = self.handle() {
            crate::net::get_backend().udp_set_multicast_ttl(handle, ttl)?;
        }
        Ok(())
    }

    /// 获取超时
    pub fn get_timeout(&self) -> Option<TimeSpec> {
        *self.timeout.lock()
    }

    /// 设置超时
    pub fn set_timeout(&self, timeout: Option<TimeSpec>) {
        *self.timeout.lock() = timeout;
    }

    /// 获取本地地址
    pub fn local_addr(&self) -> Result<IpEndpoint, SysError> {
        self.local_endpoint
            .lock()
            .map(|ep| IpEndpoint::new(ep.addr.unwrap_or(self.unspec_addr()), ep.port))
            .ok_or(SysError::ENOTCONN)
    }

    /// 获取远端地址
    pub fn peer_addr(&self) -> Result<IpEndpoint, SysError> {
        self.peer_endpoint.lock().ok_or(SysError::ENOTCONN)
    }

    /// Disconnect a datagram socket after `connect(AF_UNSPEC)`.
    pub fn disconnect(&self) {
        *self.peer_endpoint.lock() = None;
        if let Some(handle) = self.handle() {
            crate::net::get_backend().udp_disconnect(handle);
        }
    }

    /// 绑定前检查（兼容 udp_smol 的 bind_check 语义）
    pub fn bind_check(&self, _sock_fd: usize, local_endpoint: IpListenEndpoint) -> Option<usize> {
        // RyOS 模式下不做 fd 复用检查
        None
    }

    /// 绑定到本地地址
    pub fn bind(&self, local_endpoint: IpListenEndpoint) -> Result<(), SysError> {
        let handle = self.get_or_alloc_handle()?;
        let ep = IpEndpoint::new(
            local_endpoint.addr.unwrap_or(self.unspec_addr()),
            local_endpoint.port,
        );
        match crate::net::get_backend().udp_bind(handle, ep) {
            Ok(()) => {
                // ★ 从 Backend 的 UdpConnection 读取 bind 后的实际端口（alloc_port 可能已修改）
                let actual_ep = crate::net::get_backend()
                    .udp_local_addr(handle)
                    .unwrap_or(ep);
                let actual_listen = IpListenEndpoint {
                    addr: if actual_ep.addr.is_unspecified() {
                        None
                    } else {
                        Some(actual_ep.addr)
                    },
                    port: actual_ep.port,
                };
                *self.local_endpoint.lock() = Some(actual_listen);
                Ok(())
            }
            Err(SysError::EADDRINUSE) if self.reuse_addr_flag.load(Ordering::Acquire) => {
                // ★ SO_REUSEADDR: 允许重用处于 TIME_WAIT 或可重用状态的端口
                crate::net::get_backend().udp_bind_reuse(handle, ep)?;
                let actual_ep = crate::net::get_backend()
                    .udp_local_addr(handle)
                    .unwrap_or(ep);
                let actual_listen = IpListenEndpoint {
                    addr: if actual_ep.addr.is_unspecified() {
                        None
                    } else {
                        Some(actual_ep.addr)
                    },
                    port: actual_ep.port,
                };
                *self.local_endpoint.lock() = Some(actual_listen);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 连接到远端
    /// ★ 修复：与 Linux 行为一致，对未 bind 的 UDP socket 执行隐式 bind（分配临时端口）
    pub fn connect(&self, addr: IpEndpoint) -> Result<(), SysError> {
        *self.peer_endpoint.lock() = Some(addr);
        // ★ 同步 peer_endpoint 到底层 UdpConnection（入站包按 peer 分发依赖此字段）
        if let Ok(handle) = self.get_or_alloc_handle() {
            crate::net::get_backend().udp_connect(handle, addr);
        }
        // 如果尚未绑定本地端口，执行隐式 bind（分配临时端口）
        if self.local_endpoint.lock().is_none() {
            log::info!("[udp_connect] implicit bind: no local_endpoint, allocating ephemeral port");
            let handle = self.get_or_alloc_handle()?;
            let ep = IpEndpoint::new(
                self.unspec_addr(),
                0, // 端口 0 → 由 backend 分配临时端口
            );
            crate::net::get_backend().udp_bind(handle, ep)?;
            // 读取实际分配的端口
            let actual_ep = crate::net::get_backend()
                .udp_local_addr(handle)
                .unwrap_or(ep);
            let actual_listen = IpListenEndpoint {
                addr: if actual_ep.addr.is_unspecified() {
                    None
                } else {
                    Some(actual_ep.addr)
                },
                port: actual_ep.port,
            };
            *self.local_endpoint.lock() = Some(actual_listen);
            log::info!(
                "[udp_connect] implicit bind done: local_port={}",
                actual_listen.port
            );
        }
        Ok(())
    }

    /// 发送数据到指定地址
    pub async fn send_to(&self, data: &[u8], addr: IpEndpoint) -> Result<usize, SysError> {
        if self.shutdown_flag.load(Ordering::Acquire) & 2 != 0 {
            return Err(SysError::EPIPE);
        }
        let handle = self.get_or_alloc_handle()?;

        loop {
            // ★ NetIrqTask 架构：不再调用 poll()，网络由 NetIrqTask 驱动
            match crate::net::get_backend().udp_send(handle, data, addr) {
                Ok(()) => {
                    // ★ 回环背压让路:单核下 sendto 紧循环独占 CPU,NetIrqTask/接收端
                    //   拿不到时间片,帧只会堆到积压上限后被丢。积压过阈值时 yield 一拍,
                    //   把"发了即丢"转成有效吞吐;SMP 下积压被独立 NetIrqTask 即时排空,
                    //   此分支几乎不触发,多核行为不变。
                    if crate::net::get_backend().udp_tx_backpressure(addr.port) {
                        // ★[单核死锁修复] 单核【无独立 NetIrqTask】,让路前必须先 poll() 驱动一次
                        //   net_softirq,把 loopback 帧搬进收端 rx_queue 并 wake 收端;否则 5 路 flood
                        //   下收端永不被调度、rx 永不排空、背压永真 → 全体永久 yield 挂死(la3/la5 实况)。
                        //   SMP 有绑核 NetIrqTask 驱动,无需此步。
                        #[cfg(not(feature = "smp"))]
                        crate::net::get_backend().poll();
                        crate::utils::async_utils::yield_now().await;
                    }
                    return Ok(data.len());
                }
                Err(SysError::EAGAIN) => {
                    if self.nonblock_flag.load(Ordering::Acquire) {
                        return Err(SysError::EAGAIN);
                    }
                    if current_task().map_or(false, |task| task.exit_requested()) {
                        return Err(SysError::EINTR);
                    }
                    let waker = get_waker().await;
                    crate::net::get_backend().register_udp_write_waker(handle, &waker);
                    // 注册后复检，闭合资源恢复发生在登记之前的丢唤醒窗口。
                    match crate::net::get_backend().udp_send(handle, data, addr) {
                        Ok(()) => return Ok(data.len()),
                        Err(SysError::EAGAIN) => {}
                        Err(e) => return Err(e),
                    }
                    crate::utils::suspend_now().await;
                    if current_task().map_or(false, |task| task.exit_requested()) {
                        return Err(SysError::EINTR);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// 发送数据到默认远端
    pub async fn send(&self, data: &[u8]) -> Result<usize, SysError> {
        let remote = self.peer_endpoint.lock().ok_or(SysError::ECONNREFUSED)?;
        self.send_to(data, remote).await
    }

    /// 接收数据
    pub async fn recv(&self, data: &mut [u8]) -> Result<(usize, IpEndpoint), SysError> {
        if self.shutdown_flag.load(Ordering::Acquire) & 1 != 0 {
            return Ok((0, ZERO_IPV4_ENDPOINT));
        }
        let handle = self.handle.lock().ok_or(SysError::EBADF)?;

        loop {
            // ★ NetIrqTask 架构：不再调用 poll()
            match crate::net::get_backend().udp_recv(handle, data) {
                Ok((n, ep)) => return Ok((n, ep)),
                Err(SysError::EAGAIN) => {
                    if self.nonblock_flag.load(Ordering::Acquire) {
                        return Err(SysError::EAGAIN);
                    }
                    // ★ 单核关键修复：先 poll 驱动网络栈处理 loopback 帧，
                    //   再 re-check，避免 UDP loopback 帧永远停留在 loopback_queue
                    crate::net::get_backend().poll();
                    // re-check after poll
                    match crate::net::get_backend().udp_recv(handle, data) {
                        Ok((n, ep)) => return Ok((n, ep)),
                        Err(SysError::EAGAIN) => {}
                        Err(e) => return Err(e),
                    }
                    if current_task().map_or(false, |task| task.exit_requested()) {
                        return Err(SysError::EINTR);
                    }
                    // ★ Bug #54: 注册 read waker，确保数据到达时能被唤醒
                    let waker = get_waker().await;
                    crate::net::get_backend().register_udp_read_waker(handle, &waker);
                    crate::utils::suspend_now().await;
                    if current_task().map_or(false, |task| task.exit_requested()) {
                        return Err(SysError::EINTR);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// 关闭
    pub fn shutdown(&self, how: u8) -> Result<(), SysError> {
        if self.peer_endpoint.lock().is_none() {
            return Err(SysError::ENOTCONN);
        }
        let bits = match how {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => return Err(SysError::EINVAL),
        };
        self.shutdown_flag.fetch_or(bits, Ordering::AcqRel);
        Ok(())
    }

    /// 查询状态
    pub async fn poll(&self) -> PollState {
        let shutdown = self.shutdown_flag.load(Ordering::Acquire);
        if let Some(handle) = self.handle.lock().as_ref() {
            // ★ NetIrqTask 架构：不再调用 poll()，直接查状态
            let mut state = crate::net::get_backend().udp_poll(*handle);
            state.readable |= shutdown & 1 != 0;
            state.writable &= shutdown & 2 == 0;
            state.hangup |= shutdown == 3;
            state
        } else {
            PollState {
                readable: shutdown & 1 != 0,
                writable: false,
                hangup: shutdown == 3,
            }
        }
    }
}
