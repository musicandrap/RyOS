use core::{
    future::poll_fn,
    sync::atomic::{self, AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering},
    task::{Poll, Waker},
};

use super::{
    addr::{SockAddr, SockAddrV4Raw, ZERO_IPV4_ADDR},
    get_backend, SaFamily, UnixSocket,
};
use crate::net::wire_util::IpEndpoint;
use crate::syscall::net::SocketType;
use crate::{
    fs::{
        tmpfs::{
            dentry::TmpDentry,
            inode::{EmptyFile, TmpSysInode},
        },
        vfs::{
            file::PollEvents, inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode,
            InodeInner,
        },
        OpenFlags,
    },
    net::{
        addr::ZERO_IPV4_ENDPOINT,
        crypto::{encode_raw, AlgInstance, AlgRequestState, AlgType, SockAddrAlg},
        netlink_socket::NetlinkSock,
        socketpair::{
            SocketAncillary, SocketCredentials, SocketPairConnection, SocketPairInternal,
        },
        tcp_socket::TcpSock,
        udp_socket::UdpSock,
        LOCAL_IPS,
    },
    sync::mutex::{SpinNoIrq, SpinNoIrqLock},
    syscall::sys_error::SysError,
    task::current_task,
    timer::ffi::{TimeSpec, TimeVal},
};
use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec::Vec};
use async_trait::async_trait;
use log::info;
pub type SockResult<T> = Result<T, SysError>;

/// IPv4 ICMP datagram ("ping socket") with a real loopback echo path.
///
/// The current network backend has no raw-IP endpoint.  A datagram ICMP
/// socket is nevertheless sufficient for the Linux ping-socket ABI and can
/// be implemented exactly for local addresses: an echo request is checksummed
/// into an echo reply, queued on the same open description, and delivered by
/// recvfrom/recvmsg with the loopback source address.
pub struct IcmpEchoSock {
    queue: SpinNoIrqLock<VecDeque<(Vec<u8>, IpEndpoint)>>,
    waiters: SpinNoIrqLock<Vec<Waker>>,
    local: SpinNoIrqLock<Option<IpEndpoint>>,
    peer: SpinNoIrqLock<Option<IpEndpoint>>,
    nonblocking: AtomicBool,
    shutdown: AtomicU8,
}

impl IcmpEchoSock {
    fn new() -> Self {
        Self {
            queue: SpinNoIrqLock::new(VecDeque::new()),
            waiters: SpinNoIrqLock::new(Vec::new()),
            local: SpinNoIrqLock::new(None),
            peer: SpinNoIrqLock::new(None),
            nonblocking: AtomicBool::new(false),
            shutdown: AtomicU8::new(0),
        }
    }

    fn set_nonblocking(&self, enabled: bool) {
        self.nonblocking.store(enabled, Ordering::Release);
    }

    fn bind(&self, endpoint: IpEndpoint) -> SockResult<()> {
        if !endpoint.addr.is_loopback() && !endpoint.addr.is_unspecified() {
            return Err(SysError::EADDRNOTAVAIL);
        }
        *self.local.lock() = Some(endpoint);
        Ok(())
    }

    fn connect(&self, endpoint: IpEndpoint) -> SockResult<()> {
        if !endpoint.addr.is_loopback() {
            return Err(SysError::ENETUNREACH);
        }
        *self.peer.lock() = Some(endpoint);
        Ok(())
    }

    fn checksum(packet: &[u8]) -> u16 {
        let mut sum = 0u32;
        for pair in packet.chunks(2) {
            let word = if pair.len() == 2 {
                u16::from_be_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], 0])
            };
            sum = sum.wrapping_add(word as u32);
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    fn send(&self, packet: &[u8], destination: Option<IpEndpoint>) -> SockResult<usize> {
        if self.shutdown.load(Ordering::Acquire) & 2 != 0 {
            return Err(SysError::EPIPE);
        }
        let destination = destination
            .or_else(|| *self.peer.lock())
            .ok_or(SysError::EDESTADDRREQ)?;
        if !destination.addr.is_loopback() {
            return Err(SysError::ENETUNREACH);
        }
        if packet.len() < 8 || packet[0] != 8 || packet[1] != 0 {
            return Err(SysError::EOPNOTSUPP);
        }
        let mut reply = packet.to_vec();
        reply[0] = 0;
        reply[2] = 0;
        reply[3] = 0;
        let checksum = Self::checksum(&reply).to_be_bytes();
        reply[2..4].copy_from_slice(&checksum);
        self.queue.lock().push_back((reply, destination));
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for waiter in waiters {
            waiter.wake();
        }
        Ok(packet.len())
    }

    async fn recv(&self, output: &mut [u8]) -> SockResult<(usize, IpEndpoint)> {
        poll_fn(|cx| {
            if self.shutdown.load(Ordering::Acquire) & 1 != 0 {
                return Poll::Ready(Ok((0, ZERO_IPV4_ENDPOINT)));
            }
            if let Some((packet, source)) = self.queue.lock().pop_front() {
                let count = output.len().min(packet.len());
                output[..count].copy_from_slice(&packet[..count]);
                return Poll::Ready(Ok((count, source)));
            }
            if self.nonblocking.load(Ordering::Acquire) {
                return Poll::Ready(Err(SysError::EAGAIN));
            }
            let mut waiters = self.waiters.lock();
            if !waiters.iter().any(|waiter| waiter.will_wake(cx.waker())) {
                waiters.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }

    fn shutdown(&self, how: u8) -> SockResult<()> {
        if how > 2 {
            return Err(SysError::EINVAL);
        }
        let bits = match how {
            0 => 1,
            1 => 2,
            _ => 3,
        };
        self.shutdown.fetch_or(bits, Ordering::AcqRel);
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for waiter in waiters {
            waiter.wake();
        }
        Ok(())
    }

    fn poll(&self) -> PollState {
        let shutdown = self.shutdown.load(Ordering::Acquire);
        PollState {
            readable: shutdown & 1 != 0 || !self.queue.lock().is_empty(),
            writable: shutdown & 2 == 0,
            hangup: shutdown == 3,
        }
    }

    fn register_waker(&self, waker: &Waker) {
        let mut waiters = self.waiters.lock();
        if !waiters.iter().any(|waiter| waiter.will_wake(waker)) {
            waiters.push(waker.clone());
        }
    }
}

fn anonymous_socket_dentry() -> Arc<dyn Dentry> {
    let dentry = TmpDentry::new("socket", None);
    dentry.set_inode(TmpSysInode::new(InodeMode::SOCKET, Arc::new(EmptyFile {})));
    dentry
}
/// 各类 socket 共用的就绪状态快照（poll 结果）。
#[derive(Debug, Default, Clone, Copy)]
pub struct PollState {
    /// 当前是否有数据可读。
    pub readable: bool,
    /// 当前是否可写入。
    pub writable: bool,
    /// 轮询期间对端是否已挂断。
    pub hangup: bool,
}

/// Linux `struct linger` stored in host representation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SocketLinger {
    pub enabled: bool,
    pub seconds: u32,
}

/// Protocol-independent socket-option state.
///
/// This state belongs to the open socket description, so `dup()` naturally
/// shares it while `accept()` takes a value snapshot.  Keeping it together
/// also prevents options which the transport does not know about from being
/// silently redirected into unrelated fields (the old SO_KEEPALIVE bug did
/// exactly that to `recv_buf_size`).
pub struct SocketOptions {
    reuse_addr: AtomicBool,
    reuse_port: AtomicBool,
    broadcast: AtomicBool,
    priority: AtomicU32,
    recv_lowat: AtomicUsize,
    linger: SpinNoIrqLock<SocketLinger>,
    bind_device: SpinNoIrqLock<Option<String>>,
    recv_timeout: SpinNoIrqLock<Option<TimeVal>>,
    send_timeout: SpinNoIrqLock<Option<TimeVal>>,
    multicast_if: AtomicU32,
    multicast_ttl: AtomicU8,
    multicast_loop: AtomicBool,
    ip_recv_error: AtomicBool,
    tcp_keep_idle: AtomicU32,
    tcp_keep_interval: AtomicU32,
    tcp_keep_count: AtomicU32,
    tcp_user_timeout_ms: AtomicU32,
    connect_error_observed: AtomicBool,
}

impl SocketOptions {
    fn new() -> Self {
        Self {
            reuse_addr: AtomicBool::new(false),
            reuse_port: AtomicBool::new(false),
            broadcast: AtomicBool::new(false),
            priority: AtomicU32::new(0),
            recv_lowat: AtomicUsize::new(1),
            linger: SpinNoIrqLock::new(SocketLinger::default()),
            bind_device: SpinNoIrqLock::new(None),
            recv_timeout: SpinNoIrqLock::new(None),
            send_timeout: SpinNoIrqLock::new(None),
            multicast_if: AtomicU32::new(0),
            multicast_ttl: AtomicU8::new(1),
            multicast_loop: AtomicBool::new(true),
            ip_recv_error: AtomicBool::new(false),
            tcp_keep_idle: AtomicU32::new(7200),
            tcp_keep_interval: AtomicU32::new(75),
            tcp_keep_count: AtomicU32::new(9),
            tcp_user_timeout_ms: AtomicU32::new(0),
            connect_error_observed: AtomicBool::new(false),
        }
    }

    fn inherit(parent: &Self) -> Self {
        Self {
            reuse_addr: AtomicBool::new(parent.reuse_addr.load(Ordering::Acquire)),
            reuse_port: AtomicBool::new(parent.reuse_port.load(Ordering::Acquire)),
            broadcast: AtomicBool::new(parent.broadcast.load(Ordering::Acquire)),
            priority: AtomicU32::new(parent.priority.load(Ordering::Acquire)),
            recv_lowat: AtomicUsize::new(parent.recv_lowat.load(Ordering::Acquire)),
            linger: SpinNoIrqLock::new(*parent.linger.lock()),
            bind_device: SpinNoIrqLock::new(parent.bind_device.lock().clone()),
            recv_timeout: SpinNoIrqLock::new(*parent.recv_timeout.lock()),
            send_timeout: SpinNoIrqLock::new(*parent.send_timeout.lock()),
            multicast_if: AtomicU32::new(parent.multicast_if.load(Ordering::Acquire)),
            multicast_ttl: AtomicU8::new(parent.multicast_ttl.load(Ordering::Acquire)),
            multicast_loop: AtomicBool::new(parent.multicast_loop.load(Ordering::Acquire)),
            ip_recv_error: AtomicBool::new(parent.ip_recv_error.load(Ordering::Acquire)),
            tcp_keep_idle: AtomicU32::new(parent.tcp_keep_idle.load(Ordering::Acquire)),
            tcp_keep_interval: AtomicU32::new(parent.tcp_keep_interval.load(Ordering::Acquire)),
            tcp_keep_count: AtomicU32::new(parent.tcp_keep_count.load(Ordering::Acquire)),
            tcp_user_timeout_ms: AtomicU32::new(parent.tcp_user_timeout_ms.load(Ordering::Acquire)),
            // An accepted socket starts a new connection-error lifecycle.
            connect_error_observed: AtomicBool::new(false),
        }
    }
}
pub enum Sock {
    TCP(TcpSock),
    UDP(UdpSock),
    ICMP(IcmpEchoSock),
    Unix(UnixSocket),
    SocketPair(SocketPairConnection),
    Netlink(NetlinkSock),
}
impl Sock {
    /// 客户端侧：主动向远端 socket 发起连接。
    pub async fn connect(&self, addr: IpEndpoint) -> SockResult<()> {
        match self {
            Sock::TCP(tcp) => tcp.connect(addr).await,
            Sock::UDP(udp) => udp.connect(addr),
            Sock::ICMP(icmp) => icmp.connect(addr),
            _ => Err(SysError::EAFNOSUPPORT),
        }
    }
    /// 服务端侧：告知内核本地要绑定到哪个地址。
    pub fn bind(&self, sock_fd: usize, local_addr: SockAddr) -> SockResult<()> {
        log::info!("[sock::bind] ENTER sock_fd={}", sock_fd);
        match self {
            Sock::TCP(tcp) => {
                let ep = local_addr.into_listen_endpoint()?;
                // 未指定地址时退回到通配 IPv4 地址。
                let ip = ep.addr.unwrap_or(ZERO_IPV4_ADDR);
                if !LOCAL_IPS.contains(&ip) {
                    return Err(SysError::EADDRNOTAVAIL);
                }
                tcp.bind(IpEndpoint::new(ip, ep.port))
            }
            Sock::UDP(udp) => {
                let ep = local_addr.into_listen_endpoint()?;
                log::info!("[udp::bind] local_endpoint:{:?}", ep);
                // 已有 fd 绑定到同一端点时，复用之（dup3）；否则真正执行绑定。
                match udp.bind_check(sock_fd, ep) {
                    Some(existing_fd) => {
                        let (_, retired) = current_task().unwrap().with_mut_fd_table(|table| {
                            table.dup3_with_flags(existing_fd, sock_fd)
                        })?;
                        drop(retired);
                        Ok(())
                    }
                    None => udp.bind(ep),
                }
            }
            Sock::ICMP(icmp) => icmp.bind(local_addr.into_endpoint()?),
            // todo: 覆盖绝大多数场景即可
            Sock::Unix(_) => Err(SysError::ENOTDIR),
            Sock::Netlink(netlink) => unsafe { netlink.bind(local_addr.netlink) },
            _ => Err(SysError::EAFNOSUPPORT),
        }
    }
    /// 服务端侧：开始监听到来的连接请求。
    pub fn listen(&self, backlog: usize) -> SockResult<()> {
        match self {
            Sock::TCP(tcp) => tcp.listen(),
            Sock::UDP(udp) => Err(SysError::EOPNOTSUPP),
            Sock::Unix(unix) => unix.listen(backlog),
            _ => Err(SysError::EAFNOSUPPORT),
        }
    }
    /// 把文件状态中的 `O_NONBLOCK` 双向传递到具体传输层。
    pub fn set_nonblocking_state(&self, enabled: bool) {
        if let Sock::TCP(tcp) = self {
            tcp.set_nonblock(enabled)
        } else if let Sock::UDP(udp) = self {
            udp.set_nonblock(enabled)
        } else if let Sock::Unix(unix) = self {
            unix.set_nonblocking(enabled)
        } else if let Sock::ICMP(icmp) = self {
            icmp.set_nonblocking(enabled)
        }
    }

    /// 创建阶段的便利入口。
    pub fn set_nonblocking(&self) {
        self.set_nonblocking_state(true)
    }
    /// 取得对端地址。
    pub fn peer_addr(&self) -> SockResult<SockAddr> {
        // ★[LTP getpeername01] AF_UNIX socketpair(PF_UNIX,SOCK_STREAM) 建成 Sock::SocketPair,
        //   Linux 对已连接的 socketpair getpeername() 返回成功(一个 sun_family=AF_UNIX 的匿名
        //   地址),再由调用方对 addrlen/addr 指针做校验。旧实现让 SocketPair/Unix 落到
        //   `_ => EAFNOSUPPORT`, 使得 tc3(EINVAL,负 addrlen)/tc4~6(EFAULT,坏指针)在
        //   peer_addr() 阶段就提前返回 EAFNOSUPPORT, 拿不到期望 errno。此处返回匿名 unix 地址,
        //   把 errno 判定权交回 sockaddr_writer(它按 addrlen<0→EINVAL、坏指针→EFAULT 精确回判)。
        let ep = match self {
            Sock::TCP(tcp) => tcp.peer_addr()?,
            Sock::UDP(udp_socket) => udp_socket.peer_addr()?,
            Sock::ICMP(icmp) => icmp.peer.lock().ok_or(SysError::ENOTCONN)?,
            Sock::SocketPair(_) => return Ok(SockAddr::unnamed_unix()),
            Sock::Unix(unix) => return unix.peer_addr(),
            Sock::Netlink(_) => {
                return Ok(SockAddr {
                    netlink: crate::net::netlink_socket::SockAddrNl {
                        family: SaFamily::Netlink as u16,
                        pad: 0,
                        port_id: 0,
                        groups: 0,
                    },
                })
            }
            _ => return Err(SysError::EAFNOSUPPORT),
        };
        Ok(SockAddr::from_endpoint(ep))
    }
    /// 取得本端地址。
    pub fn local_addr(&self) -> SockResult<SockAddr> {
        let ep = match self {
            Sock::TCP(tcp) => tcp.local_addr()?,
            Sock::UDP(udp_socket) => udp_socket.local_addr()?,
            Sock::ICMP(icmp) => icmp.local.lock().unwrap_or(ZERO_IPV4_ENDPOINT),
            Sock::SocketPair(_) => return Ok(SockAddr::unnamed_unix()),
            Sock::Unix(unix) => return Ok(unix.local_addr()),
            Sock::Netlink(netlink) => {
                return netlink
                    .get_local_addr()
                    .map(|addr| SockAddr { netlink: addr })
            }
            _ => return Err(SysError::EAFNOSUPPORT),
        };
        Ok(SockAddr::from_endpoint(ep))
    }
    /// 向 socket 写出数据。
    pub async fn send(&self, data: &[u8], remote_addr: Option<IpEndpoint>) -> SockResult<usize> {
        log::info!("[sock::send] ENTER data.len={}", data.len());
        match self {
            Sock::TCP(tcp) => tcp.send(data, remote_addr).await,
            // UDP：有目的地址走 send_to，否则走已连接路径的 send。
            Sock::UDP(udp_socket) => match remote_addr {
                Some(dst) => udp_socket.send_to(data, dst).await,
                None => udp_socket.send(data).await,
            },
            Sock::ICMP(icmp) => icmp.send(data, remote_addr),
            // Netlink 不经异步泵：直接处理查询并以原长度作为已写字节数。
            Sock::Netlink(nl) => nl.handle_query(data).map(|_| data.len()),
            Sock::SocketPair(socket_pair) => {
                let ancillary = socket_pair.peer_wants_credentials().then(|| {
                    let task = current_task()
                        .expect("socket send requires a current task")
                        .clone();
                    SocketAncillary {
                        rights: Vec::new(),
                        credentials: Some(SocketCredentials {
                            pid: task.namespace_pid() as i32,
                            uid: task.euid() as u32,
                            gid: task.egid() as u32,
                        }),
                    }
                });
                socket_pair.send_with_ancillary(data, ancillary).await
            }
            Sock::Unix(unix) => {
                let ancillary = unix.peer_wants_credentials().then(|| {
                    let task = current_task()
                        .expect("unix send requires a current task")
                        .clone();
                    SocketAncillary {
                        rights: Vec::new(),
                        credentials: Some(SocketCredentials {
                            pid: task.namespace_pid() as i32,
                            uid: task.euid() as u32,
                            gid: task.egid() as u32,
                        }),
                    }
                });
                unix.send_with_ancillary(data, ancillary).await
            }
        }
    }
    /// 从 socket 读取数据。
    pub async fn recv(&self, data: &mut [u8]) -> SockResult<(usize, IpEndpoint)> {
        log::info!("[sock::recv] ENTER data.len={}", data.len());
        match self {
            Sock::TCP(tcp) => tcp.recv(data).await,
            Sock::UDP(udp_socket) => udp_socket.recv(data).await,
            Sock::ICMP(icmp) => icmp.recv(data).await,
            // 这两类没有来源端点的概念，统一补上 ZERO 端点。
            Sock::SocketPair(pair) => pair.recv(data).await.map(|got| (got, ZERO_IPV4_ENDPOINT)),
            Sock::Netlink(nl) => nl.read_response(data).map(|got| (got, ZERO_IPV4_ENDPOINT)),
            Sock::Unix(unix) => unix
                .recv_with_ancillary(data)
                .await
                .map(|(got, _)| (got, ZERO_IPV4_ENDPOINT)),
        }
    }
    /// 关闭一条连接。
    pub fn shutdown(&self, how: u8) -> SockResult<()> {
        log::info!("[sock::shutdown] ENTER how={}", how);
        match self {
            Sock::TCP(tcp) => tcp.shutdown(how),
            Sock::UDP(udp_socket) => udp_socket.shutdown(how),
            Sock::ICMP(icmp) => icmp.shutdown(how),
            Sock::SocketPair(pair) => pair.shutdown(how),
            // Netlink 无连接式读写方向，不能把 shutdown 伪造成功。
            Sock::Netlink(_) => Err(SysError::ENOTCONN),
            Sock::Unix(unix) => unix.shutdown(how),
        }
    }
    /// 探测 socket 上的事件就绪情况。
    pub async fn poll(&self) -> PollState {
        match self {
            Sock::TCP(tcp) => tcp.poll().await,
            Sock::UDP(udp_socket) => udp_socket.poll().await,
            Sock::ICMP(icmp) => icmp.poll(),
            Sock::Netlink(nl) => nl.poll().await,
            // 其余类型默认全不就绪。
            _ => PollState::default(),
        }
    }
    /// ★ 按关注方向把轮询者的 waker 挂到底层 socket 的事件源上，
    /// 让 select/poll/epoll 走事件驱动路径，而不是 busy-poll 反复自我重排。
    /// 对 IN 方向：监听态 socket 走 accept_waker、已连接 socket 走 read_waker；
    /// 由于不匹配的一侧注册是 no-op，所以同时挂两者即可自动适配，互不干扰。
    pub fn register_poll_waker(&self, events: PollEvents, waker: &Waker) {
        let driver = get_backend();
        let want_in = events.contains(PollEvents::IN);
        match self {
            Sock::TCP(tcp) => {
                // 只有拿到底层 handle 才挂；否则什么也不做。
                let Some(tcp_h) = tcp.handle() else { return };
                if want_in {
                    // 监听态用 accept_waker、连接态用 read_waker；两者并挂，互为 no-op。
                    driver.register_read_waker(tcp_h, waker);
                    driver.register_accept_waker(tcp_h, waker);
                }
                if events.contains(PollEvents::OUT) {
                    driver.register_write_waker(tcp_h, waker);
                }
            }
            Sock::UDP(udp) => {
                let Some(udp_h) = udp.handle() else { return };
                if want_in {
                    driver.register_udp_read_waker(udp_h, waker);
                }
                // UDP 始终可写，因此写方向无需挂唤醒。
            }
            Sock::ICMP(icmp) if want_in => icmp.register_waker(waker),
            _ => {}
        }
    }
    /// 监听态 TCP socket 接收一条到来的连接。
    pub async fn accept(&self, nonblocking: bool) -> SockResult<Sock> {
        log::info!("[sock::accept] ENTER");
        match self {
            Sock::TCP(tcp) => tcp.accecpt().await.map(Sock::TCP),
            Sock::Unix(unix) => unix.accept(nonblocking).await.map(Sock::Unix),
            // UDP/Netlink 不支持 accept 操作。
            Sock::UDP(_) | Sock::ICMP(_) | Sock::Netlink(_) => Err(SysError::EOPNOTSUPP),
            _ => Err(SysError::EAFNOSUPPORT),
        }
    }
    /// 设置地址复用标志。
    pub fn set_reuse_addr(&self, reuse_flag: bool) {
        if let Sock::TCP(tcp) = self {
            tcp.set_reuse_addr(reuse_flag)
        } else if let Sock::UDP(udp) = self {
            udp.set_reuse_addr(reuse_flag)
        }
    }

    /// 读取地址复用标志。
    pub fn get_reuse_addr_flag(&self) -> bool {
        if let Sock::TCP(tcp) = self {
            tcp.get_reuse_addr()
        } else if let Sock::UDP(udp) = self {
            udp.get_reuse_addr()
        } else {
            false
        }
    }
}
/// 面向用户态的 socket：承载网络协议与通信方式相关的状态。
pub struct Socket {
    /// 内部具体 socket 实现
    pub sk: Sock,
    /// socket 类型
    pub sk_type: SocketType,
    /// 协议族（domain）
    pub domain: SaFamily,
    /// 文件描述符层共用内部状态
    pub file_inner: FileShared,
    /// State for SOL_SOCKET/IPPROTO_IP/IPPROTO_TCP options.
    pub options: SocketOptions,
    /// 以下为各类 socket 选项
    /// 发送缓冲区大小
    pub send_buf_size: AtomicUsize,
    /// 接收缓冲区大小
    pub recv_buf_size: AtomicUsize,
    /// TCP_MAXSEG requested by userspace.  The transport uses this as the
    /// advertised per-socket ceiling while retaining the protocol default.
    pub tcp_maxseg: AtomicUsize,
    /// 每次用户态实际消费接收数据后递增。EPOLLET 用它识别“上一次事件已被
    /// 消费，随后又有数据到达”的新周期，避免仅比较当前就绪位而漏边沿。
    pub readiness_epoch: AtomicUsize,
    /// 拥塞控制算法名
    pub congestion: SpinNoIrqLock<String>,
    /// SO_DONTROUTE 选项标志
    pub dont_route: AtomicBool,
    /// 报文版本选项
    pub packet_version: AtomicU32,
    /// AF_UNIX `SO_PASSCRED`: request credentials on incoming messages.
    pub passcred: AtomicBool,
    /// Classic/eBPF receive filter installed through SO_ATTACH_FILTER or
    /// SO_ATTACH_BPF.  Replacing the Arc is atomic under the socket option
    /// lock and keeps an already running receive independent of fd lifetime.
    packet_filter: SpinNoIrqLock<Option<Arc<crate::syscall::fd::SocketFilterProgram>>>,
    filter_locked: AtomicBool,
    // !以下成员服务于 af_alg
    /// 是否为 af_alg socket
    pub is_af_alg: AtomicBool,
    /// true 表示 accept() 产生的操作 socket；绑定用的控制 socket 不可收发数据。
    pub is_alg_request: AtomicBool,
    /// af_alg 的地址信息
    pub socket_af_alg: SpinNoIrqLock<Option<SockAddrAlg>>,
    /// 密钥上下文
    pub alg_instance: SpinNoIrqLock<Option<AlgInstance>>,
    /// accept 派生的操作 socket 独立持有分段输入、IV/操作和待读结果。
    pub alg_request: SpinNoIrqLock<AlgRequestState>,
}

impl Socket {
    pub fn new(domain: SaFamily, sk_type: SocketType, non_block: bool, protocol: u8) -> Self {
        // 缺省内部 sock 是不带 handle 的 v4 TCP；下面只在确有需要时偏离它。
        let default_tcp = || Sock::TCP(TcpSock::new_v4_without_handle());
        let inner_sock = match domain {
            SaFamily::AfInet | SaFamily::AfInet6 => match sk_type {
                SocketType::DGRAM if protocol == 1 => Sock::ICMP(IcmpEchoSock::new()),
                SocketType::DGRAM => Sock::UDP(UdpSock::new()),
                // STREAM 与 RAW 都落到 TCP：RAW 已停止支持、本应返回 EPROTONOSUPPORT，
                // 但 new() 无法返回 Err，该校验交由上层 sys_socket 完成。
                _ => default_tcp(),
            },
            SaFamily::AfUnix => Sock::Unix(UnixSocket::new(
                sk_type,
                non_block,
                current_task()
                    .expect("socket creation requires a current task")
                    .network_namespace(),
            )),
            SaFamily::Netlink => Sock::Netlink(NetlinkSock::new(protocol)),
            // Alg 及其它族暂以裸 TCP 占位。
            _ => default_tcp(),
        };
        // 非阻塞模式下先把底层 sock 设为非阻塞，再带上 O_NONBLOCK 标志。
        let open_flags = if non_block {
            inner_sock.set_nonblocking();
            OpenFlags::O_RDWR | OpenFlags::O_NONBLOCK
        } else {
            OpenFlags::O_RDWR
        };

        Self {
            sk_type: sk_type,
            domain: domain,
            sk: inner_sock,
            file_inner: FileShared {
                dentry: anonymous_socket_dentry(),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(open_flags),
                // ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/net/socket.rs
            },
            options: SocketOptions::new(),
            send_buf_size: AtomicUsize::new(16 * 4096),
            recv_buf_size: AtomicUsize::new(16 * 4096),
            tcp_maxseg: AtomicUsize::new(crate::net::tcp::TCP_MSS),
            readiness_epoch: AtomicUsize::new(1),
            congestion: SpinNoIrqLock::new((String::from("reno"))),
            dont_route: AtomicBool::new(false),
            is_af_alg: AtomicBool::new(false),
            is_alg_request: AtomicBool::new(false),
            socket_af_alg: SpinNoIrqLock::new(None),
            alg_instance: SpinNoIrqLock::new(None),
            alg_request: SpinNoIrqLock::new(AlgRequestState::new()),
            packet_version: AtomicU32::new(0),
            passcred: AtomicBool::new(false),
            packet_filter: SpinNoIrqLock::new(None),
            filter_locked: AtomicBool::new(false),
        }
    }
    /// 以一个现有 socket 为模板、配上指定的内部 sock 新建一个 socket。
    pub fn from_another(another: &Self, sk: Sock) -> Self {
        if let (Sock::TCP(parent), Sock::TCP(child)) = (&another.sk, &sk) {
            child.set_nodelay(parent.get_nodelay());
            child.set_keepalive(parent.get_keepalive());
        }
        Self {
            sk: sk,
            sk_type: another.sk_type,
            domain: another.domain,
            file_inner: FileShared {
                dentry: anonymous_socket_dentry(),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(OpenFlags::O_RDWR),
            },
            options: SocketOptions::inherit(&another.options),
            send_buf_size: AtomicUsize::new(another.get_send_buf_size()),
            recv_buf_size: AtomicUsize::new(another.get_recv_buf_size()),
            tcp_maxseg: AtomicUsize::new(another.get_tcp_maxseg()),
            readiness_epoch: AtomicUsize::new(1),
            congestion: SpinNoIrqLock::new(another.get_congestion()),
            dont_route: AtomicBool::new(another.get_dont_route()),
            is_af_alg: AtomicBool::new(false),
            is_alg_request: AtomicBool::new(false),
            socket_af_alg: SpinNoIrqLock::new(None),
            alg_instance: SpinNoIrqLock::new(None),
            alg_request: SpinNoIrqLock::new(AlgRequestState::new()),
            packet_version: AtomicU32::new(0),
            passcred: AtomicBool::new(false),
            packet_filter: SpinNoIrqLock::new(another.packet_filter.lock().clone()),
            filter_locked: AtomicBool::new(another.filter_locked.load(Ordering::Acquire)),
        }
    }
    /// 读取发送缓冲区大小
    pub fn get_send_buf_size(&self) -> usize {
        self.send_buf_size.load(atomic::Ordering::Acquire)
    }
    /// 设置发送缓冲区大小
    pub fn set_send_buf_size(&self, size: usize) {
        self.send_buf_size.store(size, atomic::Ordering::Release)
    }
    // 读取接收缓冲区大小
    pub fn get_recv_buf_size(&self) -> usize {
        self.recv_buf_size.load(atomic::Ordering::Acquire)
    }
    /// 设置接收缓冲区大小
    pub fn set_recv_buf_size(&self, size: usize) {
        self.recv_buf_size.store(size, atomic::Ordering::Release)
    }
    pub fn get_tcp_maxseg(&self) -> usize {
        self.tcp_maxseg.load(atomic::Ordering::Acquire)
    }
    pub fn set_tcp_maxseg(&self, size: usize) {
        self.tcp_maxseg.store(size, atomic::Ordering::Release)
    }
    /// 读取拥塞控制算法
    pub fn get_congestion(&self) -> String {
        self.congestion.lock().clone()
    }
    /// 设置拥塞控制算法
    pub fn set_congestion(&self, congestion: String) {
        *self.congestion.lock() = congestion;
    }
    /// 标记是否为 af_alg socket
    pub fn set_is_af_alg(&self, is_af_alg: bool) {
        self.is_af_alg.store(is_af_alg, atomic::Ordering::Release);
    }
    /// 查询是否为 af_alg socket
    pub fn get_is_af_alg(&self) -> bool {
        self.is_af_alg.load(atomic::Ordering::Acquire)
    }

    pub fn is_alg_request(&self) -> bool {
        self.is_alg_request.load(atomic::Ordering::Acquire)
    }
    pub fn set_raw_key(&self, raw_key: &[u8]) -> SockResult<()> {
        match self.alg_instance.lock().as_mut() {
            Some(instance) => instance.set_key(raw_key),
            None => Err(SysError::ENOPROTOOPT),
            // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/net/socket.rs
        }
    }

    pub fn get_alg_instance(&self) -> Option<AlgInstance> {
        self.alg_instance.lock().clone()
    }

    pub fn set_packet_version(&self, version: u32) {
        self.packet_version
            .store(version, atomic::Ordering::Release)
    }

    pub fn get_packet_version(&self) -> u32 {
        self.packet_version.load(atomic::Ordering::Acquire)
    }

    pub fn set_passcred(&self, enabled: bool) {
        self.passcred.store(enabled, atomic::Ordering::Release);
        match &self.sk {
            Sock::SocketPair(pair) => pair.set_passcred(enabled),
            Sock::Unix(unix) => unix.set_passcred(enabled),
            _ => {}
        }
    }

    pub fn get_passcred(&self) -> bool {
        self.passcred.load(atomic::Ordering::Acquire)
    }

    pub(crate) fn attach_filter(
        &self,
        filter: Arc<crate::syscall::fd::SocketFilterProgram>,
    ) -> SockResult<()> {
        if self.filter_locked.load(Ordering::Acquire) {
            return Err(SysError::EPERM);
        }
        *self.packet_filter.lock() = Some(filter);
        Ok(())
    }

    pub(crate) fn detach_filter(&self) -> SockResult<()> {
        if self.filter_locked.load(Ordering::Acquire) {
            return Err(SysError::EPERM);
        }
        self.packet_filter
            .lock()
            .take()
            .map(|_| ())
            .ok_or(SysError::ENOENT)
    }

    pub(crate) fn lock_filter(&self) {
        self.filter_locked.store(true, Ordering::Release);
    }

    pub(crate) fn is_filter_locked(&self) -> bool {
        self.filter_locked.load(Ordering::Acquire)
    }

    /// Return the number of bytes admitted by the current receive filter.
    /// Taking an Arc snapshot avoids executing the interpreter while holding
    /// the socket-option spin lock.
    pub(crate) fn filter_received(&self, packet: &[u8]) -> usize {
        let filter = self.packet_filter.lock().clone();
        filter.map_or(packet.len(), |program| program.run(packet))
    }

    pub fn set_dont_route(&self, enabled: bool) {
        self.dont_route.store(enabled, atomic::Ordering::Release);
    }

    pub fn get_dont_route(&self) -> bool {
        self.dont_route.load(atomic::Ordering::Acquire)
    }

    pub fn set_reuse_port(&self, enabled: bool) {
        self.options.reuse_port.store(enabled, Ordering::Release);
        self.sk
            .set_reuse_addr(enabled || self.get_reuse_addr_option());
    }

    pub fn get_reuse_port(&self) -> bool {
        self.options.reuse_port.load(Ordering::Acquire)
    }

    pub fn set_reuse_addr_option(&self, enabled: bool) {
        self.options.reuse_addr.store(enabled, Ordering::Release);
        self.sk.set_reuse_addr(enabled || self.get_reuse_port());
    }

    pub fn get_reuse_addr_option(&self) -> bool {
        self.options.reuse_addr.load(Ordering::Acquire)
    }

    pub fn set_broadcast(&self, enabled: bool) {
        self.options.broadcast.store(enabled, Ordering::Release);
    }

    pub fn get_broadcast(&self) -> bool {
        self.options.broadcast.load(Ordering::Acquire)
    }

    pub fn set_priority(&self, priority: u32) {
        self.options.priority.store(priority, Ordering::Release);
    }

    pub fn get_priority(&self) -> u32 {
        self.options.priority.load(Ordering::Acquire)
    }

    pub fn set_recv_lowat(&self, bytes: usize) {
        self.options
            .recv_lowat
            .store(bytes.max(1), Ordering::Release);
    }

    pub fn get_recv_lowat(&self) -> usize {
        self.options.recv_lowat.load(Ordering::Acquire)
    }

    pub fn set_linger(&self, linger: SocketLinger) {
        *self.options.linger.lock() = linger;
    }

    pub fn get_linger(&self) -> SocketLinger {
        *self.options.linger.lock()
    }

    pub fn set_bind_device(&self, name: Option<String>) {
        *self.options.bind_device.lock() = name;
    }

    pub fn get_bind_device(&self) -> Option<String> {
        self.options.bind_device.lock().clone()
    }

    pub fn set_recv_timeout(&self, timeout: Option<TimeVal>) {
        *self.options.recv_timeout.lock() = timeout;
    }

    pub fn get_recv_timeout(&self) -> Option<TimeVal> {
        *self.options.recv_timeout.lock()
    }

    pub fn set_send_timeout(&self, timeout: Option<TimeVal>) {
        *self.options.send_timeout.lock() = timeout;
    }

    pub fn get_send_timeout(&self) -> Option<TimeVal> {
        *self.options.send_timeout.lock()
    }

    pub fn set_multicast_if(&self, addr: u32) {
        self.options.multicast_if.store(addr, Ordering::Release);
    }

    pub fn get_multicast_if(&self) -> u32 {
        self.options.multicast_if.load(Ordering::Acquire)
    }

    pub fn set_multicast_ttl(&self, ttl: u8) {
        self.options.multicast_ttl.store(ttl, Ordering::Release);
    }

    pub fn get_multicast_ttl(&self) -> u8 {
        self.options.multicast_ttl.load(Ordering::Acquire)
    }

    pub fn set_multicast_loop(&self, enabled: bool) {
        self.options
            .multicast_loop
            .store(enabled, Ordering::Release);
    }

    pub fn get_multicast_loop(&self) -> bool {
        self.options.multicast_loop.load(Ordering::Acquire)
    }

    pub fn set_ip_recv_error(&self, enabled: bool) {
        self.options.ip_recv_error.store(enabled, Ordering::Release);
    }

    pub fn get_ip_recv_error(&self) -> bool {
        self.options.ip_recv_error.load(Ordering::Acquire)
    }

    pub fn set_tcp_keep_idle(&self, seconds: u32) {
        self.options.tcp_keep_idle.store(seconds, Ordering::Release);
    }

    pub fn get_tcp_keep_idle(&self) -> u32 {
        self.options.tcp_keep_idle.load(Ordering::Acquire)
    }

    pub fn set_tcp_keep_interval(&self, seconds: u32) {
        self.options
            .tcp_keep_interval
            .store(seconds, Ordering::Release);
    }

    pub fn get_tcp_keep_interval(&self) -> u32 {
        self.options.tcp_keep_interval.load(Ordering::Acquire)
    }

    pub fn set_tcp_keep_count(&self, count: u32) {
        self.options.tcp_keep_count.store(count, Ordering::Release);
    }

    pub fn get_tcp_keep_count(&self) -> u32 {
        self.options.tcp_keep_count.load(Ordering::Acquire)
    }

    pub fn set_tcp_user_timeout(&self, milliseconds: u32) {
        self.options
            .tcp_user_timeout_ms
            .store(milliseconds, Ordering::Release);
    }

    pub fn get_tcp_user_timeout(&self) -> u32 {
        self.options.tcp_user_timeout_ms.load(Ordering::Acquire)
    }

    /// Start a fresh asynchronous-connect error lifecycle.
    pub fn reset_connect_error(&self) {
        self.options
            .connect_error_observed
            .store(false, Ordering::Release);
    }

    /// Consume the transport's terminal connect error once, as required by
    /// `SO_ERROR`.  A persistent HUP must not make every later query report
    /// the same stale error again.
    pub fn take_connect_error(&self) -> i32 {
        let Sock::TCP(tcp) = &self.sk else {
            return 0;
        };
        let Some(handle) = tcp.handle() else {
            return 0;
        };
        if !get_backend().tcp_poll(handle).hangup {
            return 0;
        }
        if self
            .options
            .connect_error_observed
            .swap(true, Ordering::AcqRel)
        {
            0
        } else {
            SysError::ECONNREFUSED.code() as i32
        }
    }
}

/// 把底层 socket 的就绪快照折算为调用方所关注的 poll 事件位。
/// IN/OUT 仅在被关注且对应方向就绪时点亮；HUP 一旦挂断即点亮（与是否被关注无关）。
fn poll_state_to_events(events: PollEvents, state: PollState) -> PollEvents {
    // 表驱动折算：每行 (是否点亮该位, 待点亮的位)。IN/OUT 需方向就绪且被关注，
    // HUP 仅看挂断、与关注无关；逐行 fold 把命中的位 OR 进结果，等价于三个独立 if。
    let table = [
        (
            state.readable && events.contains(PollEvents::IN),
            PollEvents::IN,
        ),
        (
            state.writable && events.contains(PollEvents::OUT),
            PollEvents::OUT,
        ),
        (state.hangup, PollEvents::HUP),
    ];
    table
        .into_iter()
        .filter(|(lit, _)| *lit)
        .fold(PollEvents::empty(), |ready, (_, bit)| ready | bit)
}

#[async_trait]
impl File for Socket {
    #[doc = "get basic File object"]
    fn file_inner(&self) -> &FileShared {
        &self.file_inner
    }

    #[doc = " If readable"]
    fn readable(&self) -> bool {
        true
    }

    #[doc = " If writable"]
    fn writable(&self) -> bool {
        true
    }

    fn set_flags(&self, flags: OpenFlags) {
        // `fcntl(F_SETFL)` 修改的是 open-file-description 状态。先同步
        // 传输层，再公布文件标志，避免用户已观察到 O_NONBLOCK
        // 而 recv/connect 仍走阻塞分支的短窗口。
        self.sk
            .set_nonblocking_state(flags.contains(OpenFlags::O_NONBLOCK));
        *self.file_inner.flags.lock() = flags;
    }

    #[doc = "Read file to `UserBuffer`"]
    #[must_use]
    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        log::info!("[Socket::read] buf len:{}", buf.len());
        if self.domain == SaFamily::Packet {
            return Err(SysError::EOPNOTSUPP);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        // AF_ALG 读路径：直接把已算好的密文拷给用户缓冲区，不走网络收包。
        if self.domain == SaFamily::Alg && self.get_is_af_alg() {
            if !self.is_alg_request() {
                return Err(SysError::ENOTCONN);
            }
            return self.alg_request.lock().read_output(buf, false);
        }
        loop {
            let received = self.sk.recv(buf).await.map(|(n, _ep)| n)?;
            let admitted = self.filter_received(&buf[..received]);
            if admitted == 0 && received != 0 {
                continue;
            }
            if admitted != 0 {
                self.readiness_epoch.fetch_add(1, Ordering::Release);
            }
            return Ok(admitted);
        }
    }

    #[doc = " Write `UserBuffer` to file"]
    #[must_use]
    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        if self.domain == SaFamily::Packet {
            return Err(SysError::EOPNOTSUPP);
        }
        // AF_ALG 写路径：把明文交给 encode_raw 就地加密，记一次写入计数，返回原长度。
        if self.domain == SaFamily::Alg && self.get_is_af_alg() {
            if !self.is_alg_request() {
                return Err(SysError::ENOTCONN);
            }
            encode_raw(self, buf)?;
            return Ok(buf.len());
        }
        if buf.is_empty() {
            return Ok(0);
        }
        log::info!("buf len: {}", buf.len());
        self.sk.send(buf, None).await
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if self.domain == SaFamily::Alg && self.is_alg_request() {
            let request = self.alg_request.lock();
            let state = PollState {
                readable: request.output_offset < request.output.len(),
                writable: true,
                hangup: false,
            };
            return poll_state_to_events(events, state);
        }
        // SocketPair 自带等待队列，直接交回它自己的 poll。
        match &self.sk {
            Sock::SocketPair(socket_pair) => return socket_pair.poll(events).await,
            Sock::Unix(unix) => return unix.poll(events).await,
            _ => {}
        }
        // 先泵一次后端，再快照底层就绪态，最后折算成所关注的事件位。
        get_backend().poll();
        let state = self.sk.poll().await;
        poll_state_to_events(events, state)
    }

    /// ★ 带 waker 的就绪探测：先查一次状态；若所关注的事件都还没就绪，就把
    ///   `waker` 挂到底层 socket 的事件源上，等数据到来/变为可写/有新连接/收到 FIN
    ///   时由它主动唤醒轮询任务，从而摆脱 select/poll/epoll 里 wake_by_ref 式空转。
    ///   SocketPair 不走这条路径，继续沿用它自己的等待队列。
    async fn poll_with_waker(&self, events: PollEvents, waker: &Waker) -> PollEvents {
        if self.domain == SaFamily::Alg && self.is_alg_request() {
            let request = self.alg_request.lock();
            return poll_state_to_events(
                events,
                PollState {
                    readable: request.output_offset < request.output.len(),
                    writable: true,
                    hangup: false,
                },
            );
        }
        if let Sock::SocketPair(socket_pair) = &self.sk {
            return socket_pair.poll(events).await;
        }
        #[cfg(feature = "field_trace")]
        let control_trace = match &self.sk {
            Sock::TCP(tcp) => {
                let handle = tcp.handle();
                let local = tcp.local_addr().ok();
                let remote = tcp.peer_addr().ok();
                match (handle, local, remote) {
                    (Some(handle), Some(local), Some(remote))
                        if local.port == 12865
                            || remote.port == 12865
                            || local.port == 8080
                            || remote.port == 8080 =>
                    {
                        let task = crate::task::current_task();
                        let tid = task.as_ref().map_or(0, |task| task.gettid());
                        crate::net::waker::field_mark_waiter(tid);
                        crate::println!(
                            "[NETWAIT POLL_BEGIN] tid={} handle={} {} <-> {} events={:#x}",
                            tid,
                            handle,
                            local,
                            remote,
                            events.bits(),
                        );
                        Some((tid, handle, local, remote))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        // ★ lost-wakeup 修复：register-then-check（先注册 waker 再查就绪），而非反之。
        //   原 check-then-register 在"检查未就绪"与"注册 waker"之间存在窗口：若数据恰在此间
        //   到达并 wake()，仅靠 WakerCell 的 pending 标志补偿；在 SMP 跨核高频收发下该补偿不足以
        //   覆盖所有交错（iperf3 控制连数百次往返后偶发丢一次唤醒→select 永久挂起）。先注册后检查
        //   则：注册后数据到达必作用于已在的 waker；若到达在注册前，pending 补偿；二者皆不丢。
        //   就绪时多留一个已注册 waker 仅造成一次无害的多余唤醒。
        self.sk.register_poll_waker(events, waker);
        // 注册之后再泵后端、快照就绪态：此序保证注册后到达的事件必落在已挂的 waker 上。
        get_backend().poll();
        let state = self.sk.poll().await;
        let ready = poll_state_to_events(events, state);
        #[cfg(feature = "field_trace")]
        if let Some((tid, handle, local, remote)) = control_trace {
            crate::println!(
                "[NETWAIT POLL_END] tid={} handle={} {} <-> {} state(r={},w={},h={}) ready={:#x}",
                tid,
                handle,
                local,
                remote,
                state.readable,
                state.writable,
                state.hangup,
                ready.bits(),
            );
        }
        ready
    }

    fn dentry(&self) -> Option<Arc<dyn Dentry>> {
        Some(self.file_inner.dentry.clone())
    }

    fn readiness_epoch(&self) -> usize {
        self.readiness_epoch.load(Ordering::Acquire)
    }
}

// 临时方案：暂以空壳 inode 与 dentry 来兼容文件系统接口。
// TODO: 后续把 Socket 改造为 inode，
// 并借助 SocketFile 为 Socket 暴露文件接口。
// ★[借鉴·Chronix] 下 47 行沿用自 Chronix:os/src/net/socket.rs

pub struct SocketInode {
    inode_inner: InodeInner,
}

impl SocketInode {
    pub fn new() -> Self {
        Self {
            inode_inner: InodeInner::new(None, InodeMode::SOCKET, 0),
        }
    }
}

impl Inode for SocketInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inode_inner
    }
}

pub struct SocketDentry {
    dentry_inner: DentryInner,
}

impl SocketDentry {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Self {
        Self {
            dentry_inner: DentryInner::new(name, parent),
        }
    }
}

unsafe impl Sync for SocketDentry {}
unsafe impl Send for SocketDentry {}

impl Dentry for SocketDentry {
    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(SocketDentry::new(name, parent))
    }

    fn dentry_inner(&self) -> &DentryInner {
        &self.dentry_inner
    }

    // 打开一个 socket 文件
    // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/net/socket.rs
    fn open(self: Arc<Self>, _flags: OpenFlags) -> Option<Arc<dyn File>> {
        Some(Arc::new(Socket::new(
            SaFamily::AfUnix,
            SocketType::RAW,
            false,
            1,
        )))
    }
}

/// af_alg socket 专用
impl Socket {
    // 对 AF_ALG socket 而言，accept() 的语义与普通网络 socket 不同：
    // 它并不接收一条网络连接，而是派生出一个子 socket（也叫 "request
    // socket"），真正的加解密数据收发都发生在这个子 socket 上。
    // 通常每做一次加密或解密操作，就调用一次 accept() 取得一个新的子 socket。
    pub fn accept_alg(&self) -> SockResult<Self> {
        // 仅当本 socket 确为 AF_ALG 控制 socket 时才允许派生子 socket。
        let is_alg = self.domain == SaFamily::Alg && self.get_is_af_alg();
        if !is_alg {
            return Err(SysError::EOPNOTSUPP);
        }
        if self.is_alg_request() {
            return Err(SysError::EINVAL);
        }
        Ok(Socket {
            sk: Sock::TCP(TcpSock::new_v4_without_handle()),
            sk_type: self.sk_type,
            domain: self.domain.clone(),
            file_inner: FileShared {
                dentry: anonymous_socket_dentry(),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(OpenFlags::O_RDWR),
            },
            options: SocketOptions::new(),
            send_buf_size: AtomicUsize::new(16 * 4096),
            recv_buf_size: AtomicUsize::new(16 * 4096),
            tcp_maxseg: AtomicUsize::new(self.get_tcp_maxseg()),
            readiness_epoch: AtomicUsize::new(1),
            congestion: SpinNoIrqLock::new((String::from("reno"))),
            dont_route: AtomicBool::new(false),
            is_af_alg: AtomicBool::new(true),
            is_alg_request: AtomicBool::new(true),
            socket_af_alg: SpinNoIrqLock::new(self.socket_af_alg.lock().clone()),
            alg_instance: SpinNoIrqLock::new(self.alg_instance.lock().clone()),
            alg_request: SpinNoIrqLock::new(AlgRequestState::new()),
            packet_version: AtomicU32::new(0),
            passcred: AtomicBool::new(false),
            packet_filter: SpinNoIrqLock::new(self.packet_filter.lock().clone()),
            filter_locked: AtomicBool::new(self.filter_locked.load(Ordering::Acquire)),
        })
    }
}

// ── Socket 的 Drop：把清理逻辑统一收口于此（取代以往 TcpSocket/UdpSocket 各写一份 Drop）──
impl Drop for Socket {
    fn drop(&mut self) {
        match &self.sk {
            // TCP/UDP：拿得到底层 handle 才让后端真正关闭对应连接。
            Sock::TCP(tcp) => {
                if let Some(tcp_h) = tcp.handle() {
                    log::info!("[Socket::drop] TCP handle={}, calling tcp_close", tcp_h);
                    get_backend().tcp_close(tcp_h);
                }
            }
            Sock::UDP(udp) => {
                if let Some(udp_h) = udp.handle() {
                    log::info!("[Socket::drop] UDP handle={}, calling udp_close", udp_h);
                    get_backend().udp_close(udp_h);
                }
            }
            Sock::SocketPair(pair) => {
                pair.close();
            }
            Sock::Netlink(_) => log::info!("[Socket::drop] Netlink socket dropped"),
            Sock::Unix(_) | Sock::ICMP(_) => {}
        }
    }
}

// ── 若干便捷方法 ──
impl Sock {
    /// 判断该 TCP socket 是否落在 loopback 上
    pub fn is_tcp_loopback(&self) -> bool {
        matches!(self, Sock::TCP(tcp) if tcp.is_loopback())
    }

    /// 取出 TCP socket 的 handle
    pub fn tcp_handle(&self) -> Option<u64> {
        match self {
            Sock::TCP(tcp) => tcp.handle(),
            _ => None,
        }
    }
}
