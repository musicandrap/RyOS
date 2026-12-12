//! NetBackend TCP/UDP 操作

use crate::net::wire_util::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address, MacAddr};
use alloc::sync::Arc;
#[cfg(feature = "field_trace")]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::Ordering as AtomicOrdering;

use super::net_impl::{make_port_key, NetBackendImpl, PortIpVer, PortProtocol};
use super::NetBackend;
use crate::net::socket::PollState;
use crate::net::tcp::socket_api::SocketState;
use crate::net::tcp::{TcpFsmState, TCP_BUF_SIZE};
use crate::syscall::sys_error::SysError;

/// ★ UDP 回环积压帧数上限(Linux netdev_max_backlog≈1000 的对应物)。
///   超限丢帧防内核堆被无界 Vec 灌爆;1024 帧 × ~1.5KB ≈ 1.5MB 封顶。
const UDP_LOOPBACK_BACKLOG_CAP: usize = 1024;
/// ★ 发送端协作让路阈值:积压过此值说明消费端(NetIrqTask/接收进程)饥饿,
///   发送端 yield 一拍让其排空。取 CAP/4,留足批处理余量、避免频繁 yield。
const UDP_LOOPBACK_YIELD_THRESHOLD: usize = 256;

#[cfg(feature = "field_trace")]
static P1_LOOPBACK_TRACE_BUDGET: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "field_trace")]
static WGET_TCP_TRACE_BUDGET: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "field_trace")]
#[inline]
fn p1_loopback_trace(local: IpEndpoint, remote: IpEndpoint) -> bool {
    let selected = matches!(local.port, 16379 | 18080) || matches!(remote.port, 16379 | 18080);
    selected && P1_LOOPBACK_TRACE_BUDGET.fetch_add(1, AtomicOrdering::Relaxed) < 512
}

#[cfg(feature = "field_trace")]
#[inline]
fn wget_tcp_trace(local: IpEndpoint, remote: IpEndpoint) -> bool {
    (matches!(local.port, 8080 | 24020) || matches!(remote.port, 8080 | 24020))
        && WGET_TCP_TRACE_BUDGET.fetch_add(1, AtomicOrdering::Relaxed) < 1024
}

/// 从 IpEndpoint 推导 IP 版本（用于 PortRegistry key）
fn ipver_from_endpoint(ep: &IpEndpoint) -> PortIpVer {
    match ep.addr {
        IpAddress::Ipv4(_) => PortIpVer::V4,
        IpAddress::Ipv6(_) => PortIpVer::V6,
    }
}

/// 从可选端点推导 IP 版本
fn ipver_from_opt_endpoint(ep: &Option<IpEndpoint>) -> PortIpVer {
    ep.as_ref()
        .map(|e| ipver_from_endpoint(e))
        .unwrap_or(PortIpVer::V4)
}

impl NetBackend for NetBackendImpl {
    fn tcp_socket(&self) -> Result<u64, SysError> {
        log::info!("[bktcp::tcp_socket] ENTER");
        let handle = self.alloc_handle();
        let socket = Arc::new(crate::net::tcp::socket_api::TcpSocket::new());
        self.tcp_sockets.lock().insert(handle, socket);
        Ok(handle)
    }

    fn tcp_bind(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError> {
        log::info!(
            "[bktcp::tcp_bind] ENTER handle={} ep={}:{}",
            handle,
            ep.addr,
            ep.port
        );
        let sockets = self.tcp_sockets.lock();
        let socket = sockets.get(&handle).ok_or(SysError::EBADF)?.clone();
        drop(sockets);

        let mut bind_ep = ep;
        // ★[#2] addr 校验前移(不依赖端口)：避免原子占位后校验失败泄漏注册
        // ★[IPv6·已剥离] 用 LOCAL_IPS 白名单判定本机地址(现仅 v4:127.0.0.1/0.0.0.0/10.0.2.15);v6 条目已随 IPv6 剥离移除,v6 sockaddr 在 addr.rs 入口即 EAFNOSUPPORT。
        if !bind_ep.addr.is_unspecified()
            && bind_ep.addr != IpAddress::Ipv4(self.local_ip)
            && !crate::net::LOCAL_IPS.contains(&bind_ep.addr)
        {
            return Err(SysError::EADDRNOTAVAIL);
        }
        // ★ 注册到 PORT_REGISTRY 防止端口被重复分配（协议=Tcp，版本=IPv4，后续可根据 domain 优化）
        let ipver = match ep.addr {
            IpAddress::Ipv6(_) => PortIpVer::V6,
            _ => PortIpVer::V4,
        };
        if bind_ep.port == 0 {
            // ★[#2 根治] 端口 0：原子分配+占位，消除并发 bind 撞临时端口
            bind_ep.port = self.alloc_port_register(PortProtocol::Tcp, ipver, || {
                super::net_impl::PortOwner::TcpConnection(handle)
            })?;
        } else {
            super::net_impl::PORT_REGISTRY.register(
                make_port_key(bind_ep.port, PortProtocol::Tcp, ipver),
                super::net_impl::PortOwner::TcpConnection(handle),
            )?;
        }
        log::info!(
            "[tcp_bind] handle {} port {} addr {}",
            handle,
            bind_ep.port,
            bind_ep.addr
        );
        socket.bind(bind_ep)
    }

    fn tcp_bind_reuse(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError> {
        let sockets = self.tcp_sockets.lock();
        let socket = sockets.get(&handle).ok_or(SysError::EBADF)?.clone();
        drop(sockets);

        let mut bind_ep = ep;
        // ★[#2] addr 校验前移(不依赖端口)：避免原子占位后校验失败泄漏注册
        // ★[IPv6·已剥离] 用 LOCAL_IPS 白名单判定本机地址(现仅 v4:127.0.0.1/0.0.0.0/10.0.2.15);v6 条目已随 IPv6 剥离移除,v6 sockaddr 在 addr.rs 入口即 EAFNOSUPPORT。
        if !bind_ep.addr.is_unspecified()
            && bind_ep.addr != IpAddress::Ipv4(self.local_ip)
            && !crate::net::LOCAL_IPS.contains(&bind_ep.addr)
        {
            return Err(SysError::EADDRNOTAVAIL);
        }
        // ★ SO_REUSEADDR: 释放旧端口占用后重新注册
        let ipver = match ep.addr {
            IpAddress::Ipv6(_) => PortIpVer::V6,
            _ => PortIpVer::V4,
        };
        if bind_ep.port == 0 {
            // ★[#2 根治] 临时端口即使在 SO_REUSEADDR 下也应唯一：用原子分配+占位(register 冲突检查)
            bind_ep.port = self.alloc_port_register(PortProtocol::Tcp, ipver, || {
                super::net_impl::PortOwner::TcpConnection(handle)
            })?;
        } else {
            super::net_impl::PORT_REGISTRY.register_reuse(
                make_port_key(bind_ep.port, PortProtocol::Tcp, ipver),
                super::net_impl::PortOwner::TcpConnection(handle),
            )?;
        }
        socket.bind(bind_ep)
    }

    fn tcp_listen(&self, handle: u64) -> Result<(), SysError> {
        log::info!("[bktcp::tcp_listen] ENTER handle={}", handle);
        let sockets = self.tcp_sockets.lock();
        let socket = sockets.get(&handle).ok_or(SysError::EBADF)?.clone();
        drop(sockets);

        socket.listen()?;

        let local_ep = socket
            .local_endpoint
            .lock()
            .clone()
            .ok_or(SysError::EADDRNOTAVAIL)?;
        log::info!(
            "[tcp_listen] handle {} port {} registered listener",
            handle,
            local_ep.port
        );
        let listen_ep = IpListenEndpoint {
            addr: if local_ep.addr.is_unspecified() {
                None
            } else {
                Some(local_ep.addr)
            },
            port: local_ep.port,
        };
        let listener = Arc::new(crate::net::tcp::listener::TcpListener::new(listen_ep));
        // ★ Bug #XX 修复：将 listener 引用存入 socket，供 tcp_accept 使用
        // 防止 port_table 被替换后旧 socket 偷走新 socket 的连接
        *socket.listener.lock() = Some(listener.clone());
        // ★ 注册到 port_table 和 PortRegistry（双重注册保持兼容）
        {
            let mut pt = self.port_table.lock();
            pt.insert(local_ep.port, listener.clone());
            log::info!(
                "[tcp_listen] handle {} port {}: port_table now has {} entries: {:?}",
                handle,
                local_ep.port,
                pt.len(),
                pt.keys().collect::<alloc::vec::Vec<_>>()
            );
        }
        // ★ tcp_bind 已将端口注册为 TcpConnection，listen 时需要升级为 TcpListen。
        // 不能用 register()（会因端口已存在返回 EADDRINUSE），必须用 replace() 升级。
        let ipver = ipver_from_opt_endpoint(&*socket.local_endpoint.lock());
        super::net_impl::PORT_REGISTRY.replace(
            make_port_key(local_ep.port, PortProtocol::Tcp, ipver),
            super::net_impl::PortOwner::TcpListen(listener.clone()),
        );
        // ★[P1c·孤儿收养] 旧 listener 关闭时暂存的已建立连接(见 listener::cleanup),
        //   同端口新 listener 注册即全部收养进新 accept_queue——闭合 iperf3"每 test 关旧开新
        //   listener"与下一 test 控制连接握手的竞速窗口。
        {
            let core_net = self.core_for_conn(local_ep.port);
            let orphans = core_net.orphan_accepted.lock().remove(&local_ep.port);
            if let Some(list) = orphans {
                for (conn, _ts) in list {
                    log::info!(
                        "[tcp_listen] port {} adopting orphan conn {}",
                        local_ep.port,
                        conn.conn_id
                    );
                    listener.on_established(&conn);
                }
            }
        }
        Ok(())
    }

    fn tcp_accept(&self, handle: u64) -> Result<u64, SysError> {
        log::info!("[bktcp::tcp_accept] ENTER handle={}", handle);
        let sockets = self.tcp_sockets.lock();
        let socket = sockets.get(&handle).ok_or(SysError::EBADF)?.clone();
        drop(sockets);

        let local_ep = socket
            .local_endpoint
            .lock()
            .clone()
            .ok_or(SysError::EADDRNOTAVAIL)?;
        // ★ Bug #XX 修复：使用 socket 自身的 listener，而非从 port_table 按端口查找。
        // 原代码 lookup port_table 会导致不同 listener 间串 accept：
        // 旧 socket 的 listener 被新 socket 覆盖后，旧 socket 的 accept 会偷走新 socket 的连接。
        let listener = socket.listener.lock().clone().ok_or_else(|| {
            log::warn!(
                "[tcp_accept] handle {} port {}: socket has no listener (stale socket?)",
                handle,
                local_ep.port
            );
            SysError::EINVAL
        })?;

        let conn = listener.accept().ok_or_else(|| {
            log::info!(
                "[tcp_accept] handle {} port {} accept_queue empty",
                handle,
                local_ep.port
            );
            SysError::EAGAIN
        })?;

        log::info!(
            "[tcp_accept] handle {} port {} got connection!",
            handle,
            local_ep.port
        );

        let new_handle = self.alloc_handle();
        let new_socket = Arc::new(crate::net::tcp::socket_api::TcpSocket::new());
        *new_socket.conn.lock() = Some(conn.clone());
        *new_socket.local_endpoint.lock() = Some(local_ep);
        *new_socket.remote_endpoint.lock() = Some(conn.remote_endpoint.lock().clone());
        new_socket
            .state
            .store(SocketState::Connected as u8, AtomicOrdering::Release);

        self.tcp_sockets.lock().insert(new_handle, new_socket);
        self.tcp_conns.lock().insert(new_handle, conn.clone());
        Ok(new_handle)
    }

    fn register_accept_waker(&self, handle: u64, waker: &core::task::Waker) {
        let sockets = self.tcp_sockets.lock();
        let socket = if let Some(s) = sockets.get(&handle) {
            s.clone()
        } else {
            return;
        };
        drop(sockets);
        let listener = socket.listener.lock().clone();
        if let Some(l) = listener {
            l.register_accept_waker(waker);
        }
    }

    // WakerCell 的所有单槽注册都按 `will_wake` 去掉同任务自唤醒；
    // `register_latest` 保留为表达“这里只关心最新 waiter”的调用点语义。
    fn register_read_waker(&self, handle: u64, waker: &core::task::Waker) {
        if let Some(conn) = self.tcp_conns.lock().get(&handle).cloned() {
            #[cfg(feature = "field_trace")]
            let trace = {
                let local = *conn.local_endpoint.lock();
                let remote = *conn.remote_endpoint.lock();
                (local.port == 12865
                    || remote.port == 12865
                    || local.port == 8080
                    || remote.port == 8080)
                    .then(|| {
                        let task = crate::task::current_task();
                        let tid = task.as_ref().map_or(0, |task| task.gettid());
                        (tid, local, remote, conn.read_waker.trace_snapshot())
                    })
            };
            conn.read_waker.register_latest(waker);
            #[cfg(feature = "field_trace")]
            if let Some((tid, local, remote, before)) = trace {
                let after = conn.read_waker.trace_snapshot();
                crate::println!(
                    "[NETWAIT REGISTER] tid={} handle={} conn={} {} <-> {} before(slot={},pending={}) after(slot={},pending={})",
                    tid,
                    handle,
                    conn.conn_id,
                    local,
                    remote,
                    before.0,
                    before.1,
                    after.0,
                    after.1,
                );
            }
        }
    }

    fn register_write_waker(&self, handle: u64, waker: &core::task::Waker) {
        if let Some(conn) = self.tcp_conns.lock().get(&handle).cloned() {
            conn.write_waker.register_latest(waker);
        }
    }

    /// ★ Bug #54: 注册 UDP read waker — recvfrom 数据到达时唤醒
    fn register_udp_read_waker(&self, handle: u64, waker: &core::task::Waker) {
        if let Some(conn) = self.udp_conns.lock().get(&handle).cloned() {
            conn.read_waker.register(waker);
        }
    }

    fn register_udp_write_waker(&self, handle: u64, waker: &core::task::Waker) {
        if let Some(conn) = self.udp_conns.lock().get(&handle).cloned() {
            conn.write_waker.register(waker);
        }
    }

    fn tcp_connect(&self, handle: u64, remote: IpEndpoint) -> Result<(), SysError> {
        log::info!(
            "[bktcp::tcp_connect] ENTER handle={} remote={}:{}",
            handle,
            remote.addr,
            remote.port
        );
        log::info!(
            "[Backend::tcp_connect] ENTER handle={} remote={}:{}",
            handle,
            remote.addr,
            remote.port
        );
        let sockets = self.tcp_sockets.lock();
        let socket = sockets
            .get(&handle)
            .ok_or_else(|| {
                log::info!(
                    "[Backend::tcp_connect] handle {} NOT found in tcp_sockets! (EBADF)",
                    handle
                );
                SysError::EBADF
            })?
            .clone();
        drop(sockets);

        let local_ep = {
            let mut ep_lock = socket.local_endpoint.lock();
            if ep_lock.is_none() || ep_lock.as_ref().unwrap().port == 0 {
                // ★[#2 根治] 原子分配+占位：查空闲与 register 在同一分片锁临界区完成，消除并发 connect
                //   撞同一临时端口(旧 alloc_port 查后不占 → 第二个 register EADDRINUSE → connect 无重试当场丢)
                let ipver = ipver_from_endpoint(&remote);
                let port = self.alloc_port_register(PortProtocol::Tcp, ipver, || {
                    super::net_impl::PortOwner::TcpConnection(handle)
                })?;
                // ★[简化·IPv6 剥离] 通配本地端点恒 v4(v6 入口已 EAFNOSUPPORT)。
                let wildcard_local = IpAddress::Ipv4(self.local_ip);
                *ep_lock = Some(IpEndpoint::new(wildcard_local, port));
            }
            ep_lock.clone().unwrap()
        };

        // ★ Bug #53: 先确定 CorePerCpuNet，再用 core_net.core_id 创建连接
        // 保证 conn.core_id 与 conn_shard 注册位置一致
        let core_net = self.core_for_conn(local_ep.port);
        let conn = crate::net::tcp::TcpConnection::new(local_ep, remote, core_net.core_id);
        conn.set_port_owner_handle(handle);

        let isn = crate::timer::get_current_time_us() as u32;
        conn.core.lock().init_syn_sent(isn);

        let quad = crate::net::tcp::ConnTuple::from_endpoints(&local_ep, &remote);
        core_net.conn_shard.insert(quad, conn.clone());

        // 发送 SYN 帧
        let dst_ip: IpAddress = remote.addr;
        // ★[回环源地址选择·根治真 daemon loopback 连不上] 目的是回环地址时,源 IP 必须【也】取回环
        //   127.0.0.1;否则未 bind 的客户端源退回 backend local_ip——net_outbound 下=10.0.2.15(非回环)。
        //   后果:连接四元组不对称——去程 SYN(dst=127.0.0.1)按回环入 loopback_queue 正常收,但服务端
        //   回程 SYN-ACK 的连接 remote=10.0.2.15、local=127.0.0.1,egress 的 is_loopback 判据
        //   (remote.is_loopback() || remote==conn_local,见 core_net EgressMeta)两条均 false → SYN-ACK
        //   误入 tx_queue 发真实网卡(src=127.0.0.1 为 martian,SLIRP 丢弃)→ 客户端永收不到 SYN-ACK、
        //   SYN 重传耗尽([SYNRTX])→ redis-cli/curl 连 127.0.0.1 全挂。而 iperf/netperf autotest 跑
        //   非 net_outbound(local_ip 本就=127.0.0.1)故对称、恒通。此分支在非 net_outbound 下与原逻辑
        //   【同值】(local_ip=127.0.0.1),autotest 字节不变、零回归。★[简化·IPv6 剥离] v6 臂已移除。
        let src_ip: IpAddress = if remote.addr.is_loopback() {
            IpAddress::v4(127, 0, 0, 1)
        } else {
            match local_ep.addr {
                IpAddress::Ipv4(ip) if !ip.is_unspecified() => IpAddress::Ipv4(ip),
                _ => IpAddress::Ipv4(self.local_ip),
            }
        };
        // ★ 修正连接的 local_endpoint：将通配替换为实际源 IP
        let actual_local_ep = IpEndpoint::new(src_ip, local_ep.port);
        // 更新 socket_api::TcpSocket 和 TcpConnection 的 local_endpoint
        {
            let sockets = self.tcp_sockets.lock();
            if let Some(sk) = sockets.get(&handle) {
                *sk.local_endpoint.lock() = Some(actual_local_ep);
            }
        }
        *conn.local_endpoint.lock() = actual_local_ep;
        // 用修正后的 quad 重新插入 conn_shard
        let actual_quad = crate::net::tcp::ConnTuple::from_endpoints(&actual_local_ep, &remote);
        core_net.conn_shard.remove(&quad);
        core_net.conn_shard.insert(actual_quad, conn.clone());
        // ★ loopback 判断：目标地址是回环地址，或 src/dst 相同
        let is_loopback = dst_ip.is_loopback() || src_ip == dst_ip;

        log::info!(
            "[tcp_connect] handle {} src_ip={} dst_ip={} local_ep={} is_loopback={}",
            handle,
            src_ip,
            dst_ip,
            local_ep,
            is_loopback
        );
        // 默认(loopback)路径:逐字节原逻辑,net_outbound 关时与移植前完全一致。
        #[cfg(not(feature = "net_outbound"))]
        {
            let gateway_mac = if is_loopback {
                self.local_mac
            } else {
                self.arp_cache
                    .lookup(self.gateway_ip)
                    .unwrap_or(MacAddr::BROADCAST)
            };
            let syn_frame = crate::net::wire_util::build_tcp_frame(
                self.local_mac,
                if is_loopback {
                    self.local_mac
                } else {
                    gateway_mac
                },
                src_ip,
                dst_ip,
                local_ep.port,
                remote.port,
                isn,
                0,
                crate::net::wire_util::TcpFlags::SYN,
                crate::net::wire_util::rx_window(TCP_BUF_SIZE),
                &[],
            );
            // ★ loopback 帧推入 loopback_queue，而非 tx_queue
            if is_loopback {
                log::info!(
                    "[tcp_connect] SYN frame pushed to CorePerCpuNet[{}] loopback_queue, len={}, first_20={:02x?}",
                    core_net.core_id,
                    syn_frame.len(),
                    &syn_frame[..syn_frame.len().min(20)]
                );
                core_net.loopback_queue.lock().push(syn_frame);
                // ★ 唤醒 NetIrqTask 处理 SYN 帧
                core_net.net_task_waker.wake();
                // ★ inline 同步驱动握手 SYN → SYN-ACK → ACK。单核必需(无独立 NetIrqTask)。
                //   SMP 下亦【保留】inline:net_softirq 内有 per-core_net 互斥 flag(方案B)保证与绑核
                //   NetIrqTask 不会并发处理同一 core_net——先到者驱动、后到者立即返回。既保留 inline 的
                //   活性驱动,又消除"连接线程所在核与 home 核 NetIrqTask 并发跑同一 core_net"的竞态。
                log::info!(
                    "[tcp_connect] handle={} calling net_softirq for inline handshake",
                    handle
                );
                crate::net::softirq::net_softirq(
                    core_net,
                    self.local_mac,
                    self.local_ip,
                    self.local_mac,
                    &self.port_table,
                );
                log::info!("[tcp_connect] handle={} net_softirq returned", handle);
            } else {
                log::info!(
                    "[tcp_connect] SYN frame pushed to CorePerCpuNet[{}] tx_queue",
                    core_net.core_id
                );
                core_net.tx_queue.lock().push(syn_frame);
            }
        }

        // net_outbound: loopback 分支与默认完全一致(共享 inline net_softirq 握手);
        // 非 loopback 走 resolve_or_queue(命中→真实网关MAC直发;未命中→发 ARP Request +
        // 把 SYN(BROADCAST占位) 排进 pending,RTO 兜底;ARP Reply 到达后由 process_frame 重盖 dst 重发)。
        // 锁序:arp_cache(LEAF)全部在 core/rx_buf 之前完成。
        #[cfg(feature = "net_outbound")]
        {
            if is_loopback {
                let syn_frame = crate::net::wire_util::build_tcp_frame(
                    self.local_mac,
                    self.local_mac,
                    src_ip,
                    dst_ip,
                    local_ep.port,
                    remote.port,
                    isn,
                    0,
                    crate::net::wire_util::TcpFlags::SYN,
                    crate::net::wire_util::rx_window(TCP_BUF_SIZE),
                    &[],
                );
                log::info!(
                    "[tcp_connect] SYN frame pushed to CorePerCpuNet[{}] loopback_queue, len={}, first_20={:02x?}",
                    core_net.core_id,
                    syn_frame.len(),
                    &syn_frame[..syn_frame.len().min(20)]
                );
                core_net.loopback_queue.lock().push(syn_frame);
                core_net.net_task_waker.wake();
                log::info!(
                    "[tcp_connect] handle={} calling net_softirq for inline handshake",
                    handle
                );
                crate::net::softirq::net_softirq(
                    core_net,
                    self.local_mac,
                    self.local_ip,
                    self.local_mac,
                    &self.port_table,
                );
                log::info!("[tcp_connect] handle={} net_softirq returned", handle);
            } else {
                use crate::net::arp::cache::ArpResolve;
                match self.arp_cache.resolve_or_queue(
                    self.gateway_ip,
                    // 先用 BROADCAST 占位 dst 构造 SYN;命中时下方重建为真实 MAC,未命中时此帧入队待重盖
                    crate::net::wire_util::build_tcp_frame(
                        self.local_mac,
                        MacAddr::BROADCAST,
                        src_ip,
                        dst_ip,
                        local_ep.port,
                        remote.port,
                        isn,
                        0,
                        crate::net::wire_util::TcpFlags::SYN,
                        crate::net::wire_util::rx_window(TCP_BUF_SIZE),
                        &[],
                    ),
                    self.local_mac,
                    self.local_ip,
                ) {
                    ArpResolve::Hit(gateway_mac) => {
                        // 命中:用真实网关 MAC 重建 SYN 并直发
                        let syn_frame = crate::net::wire_util::build_tcp_frame(
                            self.local_mac,
                            gateway_mac,
                            src_ip,
                            dst_ip,
                            local_ep.port,
                            remote.port,
                            isn,
                            0,
                            crate::net::wire_util::TcpFlags::SYN,
                            crate::net::wire_util::rx_window(TCP_BUF_SIZE),
                            &[],
                        );
                        log::info!(
                            "[tcp_connect] ARP hit, SYN pushed to CorePerCpuNet[{}] tx_queue (gateway_mac)",
                            core_net.core_id
                        );
                        core_net.tx_queue.lock().push(syn_frame);
                    }
                    ArpResolve::Miss(request) => {
                        // 未命中:SYN 已入 pending,发 ARP Request;RTO 已在下方调度作为兜底。
                        log::info!(
                            "[tcp_connect] ARP miss, SYN queued; emitting ARP request to CorePerCpuNet[{}] tx_queue",
                            core_net.core_id
                        );
                        core_net.tx_queue.lock().push(request);
                    }
                }
            }
        }

        // 非回环帧只是进入 home core 的 tx_queue；若该核 NetIrqTask 正在深睡，
        // 没有这次显式唤醒，SYN 会一直滞留到无关事件或重传定时器碰巧唤醒它。
        // libcurl 连续短连接最容易触发：第一条连接结束后网络任务休眠，第二条
        // `connect()` 停在 SYN 尚未出队。loopback 分支已在各自入口唤醒并内联推进。
        if !is_loopback {
            core_net.net_task_waker.wake();
        }

        socket.connect(remote)?;
        *socket.conn.lock() = Some(conn.clone());
        self.tcp_conns.lock().insert(handle, conn.clone());

        #[cfg(feature = "field_trace")]
        if p1_loopback_trace(actual_local_ep, remote) {
            let core_state = conn.core.lock().state;
            crate::println!(
                "[P1NET CONNECT_PUBLISH] handle={} conn={} core={} local={} remote={} api_state={} core_state={:?}",
                handle,
                conn.conn_id,
                conn.core_id,
                actual_local_ep,
                remote,
                socket.state.load(AtomicOrdering::Acquire),
                core_state,
            );
        }

        let core = conn.core.lock();
        core_net.schedule_timer(
            conn.conn_id,
            (core.rto as u64) * 1000,
            crate::net::timer_wheel::TimerKind::Retransmit,
        );
        Ok(())
    }

    fn tcp_send(&self, handle: u64, data: &[u8]) -> Result<usize, SysError> {
        log::info!(
            "[bktcp::tcp_send] ENTER handle={} len={}",
            handle,
            data.len()
        );
        let conn = self.tcp_conns.lock().get(&handle).cloned().ok_or_else(|| {
            // [PROBE·107] netperf TCP_RR remote error 107 解剖:谁在什么状态下吃到 ENOTCONN。
            log::error!("[E107] tcp_send h={} not in tcp_conns", handle);
            SysError::ENOTCONN
        })?;

        // [core_net AsyncMutex] 用户上下文：单核 .lock()（不变）；多核 try_lock + EAGAIN（不可阻塞等锁）
        #[cfg(not(feature = "smp"))]
        let core = conn.core.lock();
        #[cfg(feature = "smp")]
        let core = conn.core.try_lock().ok_or(SysError::EAGAIN)?;
        // ★[TCP 半关闭修复·netperf TCP_RR error 107 根因] 对端 FIN 只关闭【对端→本方】方向;
        //   CloseWait 下本方继续 send 完全合法(Linux/POSIX 语义,直到本方 close 发 FIN)。
        //   原判定只认 Established:netperf 测试到时 client 发 FIN,server 进 CloseWait 后还要发最后
        //   一笔响应 → 被拒 ENOTCONN → netserver 报 remote error 107(E107 探针实测 3 次全为此形态,
        //   非确定性=FIN 与最后一次 send 的时序竞速)。egress 层本就支持 CloseWait 发送,仅此入口拦错。
        let sendable = matches!(
            core.state,
            crate::net::tcp::TcpFsmState::Established | crate::net::tcp::TcpFsmState::CloseWait
        );
        if !sendable {
            #[cfg(feature = "field_trace")]
            {
                let local = *conn.local_endpoint.lock();
                let remote = *conn.remote_endpoint.lock();
                if p1_loopback_trace(local, remote) {
                    crate::println!(
                        "[P1NET SEND_REJECT] handle={} conn={} core={} local={} remote={} core_state={:?} bytes={}",
                        handle,
                        conn.conn_id,
                        conn.core_id,
                        local,
                        remote,
                        core.state,
                        data.len(),
                    );
                }
            }
            log::error!(
                "[E107] tcp_send h={} conn#{} state={:?} not sendable",
                handle,
                conn.conn_id,
                core.state
            );
            return Err(SysError::ENOTCONN);
        }
        drop(core);

        let core_net = &self.core_nets[conn.core_id % self.core_nets.len()];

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
                    "[NETPERF_TRACE SEND] handle={} conn={} core={} {} -> {} bytes={}",
                    handle,
                    conn.conn_id,
                    conn.core_id,
                    local,
                    remote,
                    data.len()
                );
            }
        }

        // ★ Batch write + inline flush loop:
        //   By repeatedly writing → flushing → processing loopback/ACKs,
        //   we can send much more than 1 byte per tcp_send() call.
        //   On a single core, the loopback egress + ingress + ACK all
        //   happen in the inline flush, freeing tx_buf space for more writes.
        let mut total_written = 0usize;
        let mut remaining = data;
        // Safety bound: max 3 retries per call to avoid infinite loop
        let mut stalled_count = 0usize;
        const MAX_STALLED: usize = 3;

        loop {
            let written;
            {
                // [core_net AsyncMutex] 用户上下文：单核 .lock()（不变）；多核 try_lock，争用时若已写入则
                //   break 返回已写字节（不丢数据），否则 EAGAIN。绝不在用户上下文阻塞等锁（防同核死锁）。
                #[cfg(not(feature = "smp"))]
                let mut tx_buf = conn.tx_buf.lock();
                #[cfg(feature = "smp")]
                let mut tx_buf = match conn.tx_buf.try_lock() {
                    Some(g) => g,
                    None => {
                        if total_written > 0 {
                            break;
                        }
                        return Err(SysError::EAGAIN);
                    }
                };
                let space = tx_buf.space();
                if space == 0 {
                    if total_written > 0 {
                        // We've already written something — return what we have
                        break;
                    }
                    return Err(SysError::EAGAIN);
                }
                let to_write = remaining.len().min(space);
                written = tx_buf.write_slice(&remaining[..to_write]);
            }
            // ★ tx_buf lock 已释放，后续 inline flush 可以安全获取该锁
            total_written += written;
            remaining = &remaining[written..];

            conn.egress_pending.store(true, AtomicOrdering::Release);
            core_net.push_event(crate::net::core_net::NetEvt::Egress {
                conn_id: conn.conn_id,
            });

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
                        "[NETPERF_TRACE QUEUE] conn={} core={} wrote={} total={} remaining={} events={}",
                        conn.conn_id,
                        conn.core_id,
                        written,
                        total_written,
                        remaining.len(),
                        core_net.event_queue.lock().len()
                    );
                }
            }

            // ★[架构修复·iperf loopback-TCP 死结核心] 多核【去 inline flush】。
            //   病理：原先无论单核/多核，tcp_send 都在【用户上下文】同步跑完整 net_softirq
            //   (process_pending_egress→loopback→ingress→ACK)。多核下这与绑核 NetIrqTask 对【同一连接】
            //   双路径并发处理、互抢 conn.core/tx_buf/rx_buf 锁；且 loopback 自喂养时用户任务长时间困在
            //   net_softirq 里不返回用户态、不让出 CPU → 同核 iperf reader 饿死 → rx_buf 满 → 反压 →
            //   发送端又困在 inline flush → 自维持死锁(实测 connected 后整机卡死)。
            //   改法：多核改纯异步——写完 tx_buf 即靠上面的 push_event(已 wake 本核 NetIrqTask)交给异步
            //   处理；本调用立刻返回。tx_buf 满则返回 EAGAIN/部分写，由 net_retry 挂起等 write_waker
            //   (NetIrqTask 处理 ACK 推进 snd_una、腾出 tx_buf 后唤醒)。单一路径、无双跑、不占核。
            //   单核【无独立 NetIrqTask】必须保留 inline flush；多核【去掉】——纯异步单路径：避免
            //   与 per-core NetIrqTask 对同一连接并发跑 net_softirq(双路径)在抢占+高速下竞争丢帧。
            //   抢占地基已修复"net 任务被 user busy-loop 饿死",故去 inline 后 net 任务能被及时调度。
            #[cfg(not(feature = "smp"))]
            {
                #[cfg(not(feature = "net_outbound"))]
                let gateway_mac = self
                    .arp_cache
                    .lookup(self.gateway_ip)
                    .unwrap_or(crate::net::wire_util::MacAddr::BROADCAST);
                // net_outbound: 未解析时发一个 ARP Request(不阻塞、不排队数据帧),本帧仍用 BROADCAST 兜底。
                #[cfg(feature = "net_outbound")]
                let gateway_mac = match self.arp_cache.lookup(self.gateway_ip) {
                    Some(mac) => mac,
                    None => {
                        let request = crate::net::arp::protocol::build_arp_request(
                            self.local_mac,
                            self.local_ip,
                            self.gateway_ip,
                        );
                        core_net.tx_queue.lock().push(request);
                        crate::net::wire_util::MacAddr::BROADCAST
                    }
                };
                core_net.process_pending_egress(self.local_mac, self.local_ip, gateway_mac);
                log::info!(
                    "[tcp_send] batch: wrote {} (total={}), flushed egress for conn {}",
                    written,
                    total_written,
                    conn.conn_id
                );
                crate::net::softirq::process_net_events(core_net);
                crate::net::softirq::net_softirq(
                    core_net,
                    self.local_mac,
                    self.local_ip,
                    gateway_mac,
                    &self.port_table,
                );
                if crate::net::core_net::get_recv_backpressure(conn.core_id) {
                    log::info!(
                        "[tcp_send] receiver backpressure after softirq, stopping batch (written={}, remaining={})",
                        total_written,
                        remaining.len()
                    );
                    break;
                }
            }

            if remaining.is_empty() {
                // All data has been written
                break;
            }

            // Check if we made progress: compare total_written before and after flush
            // If we can't write any more after repeated flushes, stop to avoid infinite loop
            // [core_net AsyncMutex] 多核争用时视作无空间（→ stalled → 退出循环，返回已写字节）
            #[cfg(not(feature = "smp"))]
            let space_now = conn.tx_buf.lock().space();
            #[cfg(feature = "smp")]
            let space_now = conn.tx_buf.try_lock().map(|b| b.space()).unwrap_or(0);
            if space_now == 0 {
                stalled_count += 1;
                if stalled_count >= MAX_STALLED {
                    log::info!(
                        "[tcp_send] batch: stalled after {} bytes written ({} remaining), stopping flush loop",
                        total_written,
                        remaining.len()
                    );
                    break;
                }
            } else {
                stalled_count = 0; // reset: we made progress
            }
        }

        log::info!(
            "[tcp_send] batch complete: total_written={}/{} for conn {}",
            total_written,
            data.len(),
            conn.conn_id
        );
        Ok(total_written)
    }

    fn tcp_recv(&self, handle: u64, buf: &mut [u8]) -> Result<usize, SysError> {
        let conn = self.tcp_conns.lock().get(&handle).cloned();
        let conn = match conn {
            Some(c) => c,
            None => {
                log::error!("[E107] tcp_recv h={} not in tcp_conns", handle);
                return Err(SysError::ENOTCONN);
            }
        };

        // [core_net AsyncMutex] 用户上下文：单核 .lock()（不变）；多核 try_lock + EAGAIN（不可阻塞等锁）
        #[cfg(not(feature = "smp"))]
        let mut rx_buf = conn.rx_buf.lock();
        #[cfg(feature = "smp")]
        let mut rx_buf = conn.rx_buf.try_lock().ok_or(SysError::EAGAIN)?;
        // loopback 的一次 send 可能拆成多个 MSS 分段。仅延迟 wake 不足以
        // 阻止 SMP 上本来就在运行的 reader 抢在尾段入队前读走首段。
        // 在持有 rx_buf 锁时将批次视为尚未可见；批次结束会清位并唤醒。
        if conn.read_delivery_deferred() {
            drop(rx_buf);
            return Err(SysError::EAGAIN);
        }
        if rx_buf.is_empty() {
            // 锁序不变式 rx_buf→core：持 rx_buf 再取 core 是正确序；多核 try_lock 争用即 EAGAIN
            #[cfg(not(feature = "smp"))]
            let core = conn.core.lock();
            #[cfg(feature = "smp")]
            let core = conn.core.try_lock().ok_or(SysError::EAGAIN)?;
            let state = core.state;
            #[cfg(feature = "field_trace")]
            {
                let local = *conn.local_endpoint.lock();
                let remote = *conn.remote_endpoint.lock();
                if wget_tcp_trace(local, remote) {
                    let wake = conn.read_waker.trace_snapshot();
                    crate::println!(
                        "[WGET_TCP_PROBE] phase=recv-empty handle={} conn={} {} <- {} state={:?} remote_closed={} closed={} shutdown_wr={} egress_pending={} wake_slot={} wake_pending={}",
                        handle,
                        conn.conn_id,
                        local,
                        remote,
                        state,
                        state.is_remote_closed(),
                        state == TcpFsmState::Closed,
                        conn.shutdown_writing.load(AtomicOrdering::Acquire),
                        conn.egress_pending.load(AtomicOrdering::Acquire),
                        wake.0,
                        wake.1,
                    );
                }
            }
            log::info!(
                "[tcp_recv] handle={} conn_id={} rx_buf EMPTY, tcp_state={:?}",
                handle,
                conn.conn_id,
                state
            );
            if state.is_remote_closed() || state == TcpFsmState::Closed {
                log::info!("[tcp_recv] handle={} returning EOF (remote_closed)", handle);
                return Ok(0);
            }
            log::info!("[tcp_recv] handle={} returning EAGAIN", handle);
            // ★ 调试：记录 ooo 队列状态（诊断 missed wakeup）
            // 注意：core 锁已在上方 rx_buf 空分支（本函数内）获取，直接使用即可
            log::debug!(
                "[tcp_recv] EAGAIN debug: conn_id={} rcv_nxt={} oo_queue_len={} egress_pending={}",
                conn.conn_id,
                core.rcv_nxt,
                core.oo_queue.len(),
                conn.egress_pending
                    .load(core::sync::atomic::Ordering::Acquire)
            );
            return Err(SysError::EAGAIN);
        }

        // ★ [方案P] 读前 rx_buf 是否满：满时这次读才真正腾出空间，需通知发送端开窗 + 让 NetIrqTask 回填 oo。
        let space_before = rx_buf.space();
        let was_full = space_before == 0;

        let n = rx_buf.read_slice(buf);
        #[cfg(feature = "field_trace")]
        let remaining_after_read = rx_buf.len();
        // space_after 仅 net_outbound 窗口更新判定用；默认构建不引入未使用变量(零告警)。
        #[cfg(feature = "net_outbound")]
        let space_after = rx_buf.space();
        drop(rx_buf);

        #[cfg(feature = "field_trace")]
        {
            let local = *conn.local_endpoint.lock();
            let remote = *conn.remote_endpoint.lock();
            if wget_tcp_trace(local, remote) {
                crate::println!(
                    "[WGET_TCP_PROBE] phase=recv-data handle={} conn={} {} <- {} requested={} returned={} remaining={}",
                    handle,
                    conn.conn_id,
                    local,
                    remote,
                    buf.len(),
                    n,
                    remaining_after_read,
                );
            }
        }

        #[cfg(feature = "field_trace")]
        {
            let local = *conn.local_endpoint.lock();
            let remote = *conn.remote_endpoint.lock();
            if local.port == 8080 {
                crate::println!(
                    "[CAGENT_TCP SERVER_READ] handle={} conn={} core={} requested={} returned={} remaining={}",
                    handle,
                    conn.conn_id,
                    conn.core_id,
                    buf.len(),
                    n,
                    remaining_after_read,
                );
            }
            if remote.port == 8080 && n != 0 {
                let shown = n.min(512);
                crate::println!(
                    "[CAGENT_TCP CLIENT_READ] handle={} conn={} core={} {} <- {} requested={} returned={} remaining={} shown={} hex={:02x?} text={:?}",
                    handle,
                    conn.conn_id,
                    conn.core_id,
                    local,
                    remote,
                    buf.len(),
                    n,
                    remaining_after_read,
                    shown,
                    &buf[..shown],
                    core::str::from_utf8(&buf[..shown]).ok(),
                );
            }
        }

        // ★ [方案P·接收序列单写者] tcp_recv 只读 rx_buf，【绝不触碰 rcv_nxt / oo_queue】——接收序列状态
        //   由本 conn 的 NetIrqTask 在 net_softirq(已被 B-flag 串行化)里【独家】推进。原实现 tcp_recv 用
        //   try_lock 摸 core 去 drain_oo_queue + 推进 rcv_nxt，与 net_softirq ingress 并发改同一接收态 →
        //   rcv_nxt 倒退 / 永久空洞(实测 -P16 死锁根因)。改：读完若读前 rx_buf 满，则 push_event 唤醒
        //   NetIrqTask —— 它在单上下文 drain_oo_to_rx 回填 oo→rx 并发窗口更新 ACK，发送端据此开窗续传。
        //   附带红利：tcp_recv 不再锁 core → rx_buf↔core 的跨核 ABBA 彻底消失。
        //
        // ★ [net_outbound 窗口更新 / SWS 避免 — 正确性改进] 原触发仅 was_full(rx_buf 物理满 space==0),
        //   但对端(github)在通告窗口 < 1 MSS 时即【停发】(发送侧 silly-window 避免),停在 space≈197/1170
        //   而非 0 → was_full 漏判 → reader 读空后不主动发窗口更新 ACK → 对端要等其 ~5s 零窗口探测才续传。
        //   改:读前通告窗口 < 2 MSS(对端已/将停发)且本次读腾出 ≥ 1 MSS → 立刻 push 窗口更新,泵 ~10ms
        //   内发 ACK 通告新窗口。默认/竞赛(loopback iperf)路径保持原 was_full 语义、字节不变、不回归 P5。
        //   注:实测 git clone【全量】慢传/尾部 early-EOF 的真正瓶颈是 git 自身 index-pack 在 QEMU/TCG 上
        //   ~53KB·s 的解压+解 delta 计算(curl→管道→index-pack,管道满则 curl 停读 socket,每批约 4.8s),
        //   非本窗口信号问题——本修复缩短不了该计算间隙;浅克隆(--depth 1,小包)不受影响、可靠完成。
        #[cfg(not(feature = "net_outbound"))]
        let need_win_update = n > 0 && was_full;
        #[cfg(feature = "net_outbound")]
        let need_win_update = n > 0
            && (was_full
                || (crate::net::wire_util::rx_window(space_before)
                    < 2 * crate::net::tcp::TCP_MSS as u16
                    && space_after.saturating_sub(space_before) >= crate::net::tcp::TCP_MSS));

        if need_win_update {
            // ★ [net_outbound 窗口更新] egress 仅在 delayed_ack_pending 或批量满时发 ACK；对端停发前最后
            //   一批 ACK 已清掉该标志,故此处须重新置位(count=0 → should_flush 立即放行,属"非数据触发"),
            //   否则推了 egress 事件也不会真正发出窗口更新 ACK。读已 drop rx_buf,此处仅锁 core 无 ABBA。
            #[cfg(feature = "net_outbound")]
            {
                let mut core = conn.core.lock();
                core.delayed_ack_pending = true;
                core.delayed_ack_count = 0;
            }
            conn.egress_pending.store(true, AtomicOrdering::Release);
            let core_net = &self.core_nets[conn.core_id % self.core_nets.len()];
            core_net.push_event(crate::net::core_net::NetEvt::Egress {
                conn_id: conn.conn_id,
            });
        }

        Ok(n)
    }

    fn tcp_peek(&self, handle: u64, buf: &mut [u8]) -> Result<usize, SysError> {
        let conn = self
            .tcp_conns
            .lock()
            .get(&handle)
            .cloned()
            .ok_or(SysError::ENOTCONN)?;

        #[cfg(not(feature = "smp"))]
        let rx_buf = conn.rx_buf.lock();
        #[cfg(feature = "smp")]
        let rx_buf = conn.rx_buf.try_lock().ok_or(SysError::EAGAIN)?;
        if conn.read_delivery_deferred() {
            drop(rx_buf);
            return Err(SysError::EAGAIN);
        }
        if rx_buf.is_empty() {
            #[cfg(not(feature = "smp"))]
            let core = conn.core.lock();
            #[cfg(feature = "smp")]
            let core = conn.core.try_lock().ok_or(SysError::EAGAIN)?;
            if core.state.is_remote_closed() || core.state == TcpFsmState::Closed {
                return Ok(0);
            }
            return Err(SysError::EAGAIN);
        }

        let (first, second) = rx_buf.peek_slice();
        let first_len = first.len().min(buf.len());
        buf[..first_len].copy_from_slice(&first[..first_len]);
        let second_len = second.len().min(buf.len() - first_len);
        buf[first_len..first_len + second_len].copy_from_slice(&second[..second_len]);
        let copied = first_len + second_len;
        #[cfg(feature = "field_trace")]
        {
            let local = *conn.local_endpoint.lock();
            let remote = *conn.remote_endpoint.lock();
            if wget_tcp_trace(local, remote) {
                crate::println!(
                    "[WGET_TCP_PROBE] phase=recv-peek handle={} conn={} {} <- {} requested={} returned={} retained={}",
                    handle,
                    conn.conn_id,
                    local,
                    remote,
                    buf.len(),
                    copied,
                    rx_buf.len(),
                );
            }
        }
        Ok(copied)
    }

    fn tcp_shutdown(&self, handle: u64, how: i32) -> Result<(), SysError> {
        log::info!("[bktcp::tcp_shutdown] ENTER handle={} how={}", handle, how);
        let sockets = self.tcp_sockets.lock();
        let socket = sockets.get(&handle).ok_or(SysError::EBADF)?.clone();
        drop(sockets);

        socket.shutdown(how)?;

        if how == 1 || how == 2 {
            if let Some(conn) = self.tcp_conns.lock().get(&handle) {
                // ★ 标记需要发送 FIN
                conn.shutdown_writing.store(true, AtomicOrdering::Release);
                conn.egress_pending.store(true, AtomicOrdering::Release);
                // ★ Bug #55: 推事件确保 poll() has_work 检测到
                let core_net = &self.core_nets[conn.core_id % self.core_nets.len()];
                core_net.push_event(crate::net::core_net::NetEvt::Egress {
                    conn_id: conn.conn_id,
                });
            }
        }
        Ok(())
    }

    fn tcp_close(&self, handle: u64) {
        log::info!("[bktcp::tcp_close] ENTER handle={}", handle);
        log::info!("[tcp_close] handle={}, ENTER", handle);
        // ★ 释放端口资源
        let port_to_release = self
            .tcp_sockets
            .lock()
            .get(&handle)
            .and_then(|s| s.local_endpoint.lock().clone())
            .map(|ep| ep.port);

        log::info!(
            "[tcp_close] handle={}, port_to_release={:?}",
            handle,
            port_to_release
        );

        let port_lease_follows_connection = if let Some(conn) =
            self.tcp_conns.lock().remove(&handle)
        {
            // The connection destructor releases the exact registry owner only
            // after the FSM leaves conn_shard (including TimeWait).  Releasing
            // here made the allocator reuse an identical loopback four-tuple
            // while the old connection was still matchable.
            let follows = true;
            let core = conn.core.lock();
            let state = core.state;
            let local_ep = conn.local_endpoint.lock().clone();
            let remote_ep = conn.remote_endpoint.lock().clone();
            let quad = crate::net::tcp::ConnTuple::from_endpoints(&local_ep, &remote_ep);
            log::info!(
                "[tcp_close] handle={} conn={} state={:?}",
                handle,
                conn.conn_id,
                state
            );
            #[cfg(feature = "field_trace")]
            if wget_tcp_trace(local_ep, remote_ep) {
                crate::println!(
                    "[WGET_TCP_PROBE] phase=close handle={} conn={} {} <-> {} state={:?} shutdown_wr={} egress_pending={}",
                    handle,
                    conn.conn_id,
                    local_ep,
                    remote_ep,
                    state,
                    conn.shutdown_writing.load(AtomicOrdering::Acquire),
                    conn.egress_pending.load(AtomicOrdering::Acquire),
                );
            }
            drop(core);

            // ★ 关键修复：close() 应触发 FIN 发送，而非直接删除连接
            // - Established: 需要发 FIN → FinWait1 (主动关闭)
            // - CloseWait: 需要发 FIN → LastAck (被动关闭后关闭)
            // - FinWait1/FinWait2/LastAck/Closing/TimeWait: 连接已在关闭流程中
            // - SynSent/SynReceived: 直接中止
            match state {
                TcpFsmState::Established | TcpFsmState::CloseWait => {
                    // ★ 触发 FIN 发送：设置 shutdown_writing + egress_pending
                    // process_pending_egress 会在下一轮 SoftIRQ 中检测到并发送 FIN
                    conn.shutdown_writing.store(true, AtomicOrdering::Release);
                    conn.egress_pending.store(true, AtomicOrdering::Release);
                    // ★ Bug #55: 必须推 NetEvt，否则 poll() has_work 检测不到
                    let core_net = &self.core_nets[conn.core_id % self.core_nets.len()];
                    core_net.push_event(crate::net::core_net::NetEvt::Egress {
                        conn_id: conn.conn_id,
                    });
                    log::info!(
                        "[tcp_close] handle={} state={:?}: FIN triggered, keeping in conn_shard",
                        handle,
                        state
                    );
                    // ★ 不从 conn_shard 移除！连接需要留在 conn_shard 中完成关闭握手
                    // 关闭完成后，TimeWait timer 到期会自动清理 conn_shard
                }
                TcpFsmState::FinWait1
                | TcpFsmState::FinWait2
                | TcpFsmState::LastAck
                | TcpFsmState::Closing
                | TcpFsmState::TimeWait => {
                    // 连接已在关闭流程中，不从 conn_shard 移除
                    log::info!(
                        "[tcp_close] handle={} state={:?}: already closing, keeping in conn_shard",
                        handle,
                        state
                    );
                }
                TcpFsmState::Closed => {
                    // 已关闭，从 conn_shard 移除，再释放缓冲区
                    // ★ 方案E：先移除再 deallocate，避免 SpinNoIrqLock 内触发堆锁
                    let mut removed_conn: Option<alloc::sync::Arc<crate::net::tcp::TcpConnection>> =
                        None;
                    for (i, core_net) in self.core_nets.iter().enumerate() {
                        if let Some(conn) = core_net.conn_shard.remove(&quad) {
                            core_net.timer_wheel.cancel_all(conn.conn_id);
                            log::info!(
                                "[tcp_close] handle={}, removed conn from CorePerCpuNet[{}]",
                                handle,
                                i
                            );
                            removed_conn = Some(conn);
                            break;
                        }
                    }
                    if let Some(conn) = removed_conn {
                        conn.tx_buf.lock().deallocate();
                        conn.rx_buf.lock().deallocate();
                    }
                }
                TcpFsmState::SynSent | TcpFsmState::SynReceived | TcpFsmState::Listen => {
                    // 连接未建立，从 conn_shard 移除，再释放缓冲区
                    // ★ 方案E：先移除再 deallocate
                    let mut removed_conn: Option<alloc::sync::Arc<crate::net::tcp::TcpConnection>> =
                        None;
                    for (i, core_net) in self.core_nets.iter().enumerate() {
                        if let Some(conn) = core_net.conn_shard.remove(&quad) {
                            core_net.timer_wheel.cancel_all(conn.conn_id);
                            log::info!(
                                "[tcp_close] handle={}, removed conn from CorePerCpuNet[{}]",
                                handle,
                                i
                            );
                            removed_conn = Some(conn);
                            break;
                        }
                    }
                    if let Some(conn) = removed_conn {
                        // ★[P1] 裸删前置 Closed + 唤醒等待者:另一线程可能正 park 在本 conn 的
                        //   connect(net_retry write_waker)上——不唤醒它将永等已消失的连接。
                        conn.core.lock().state = TcpFsmState::Closed;
                        conn.request_read_wake();
                        conn.write_waker.wake();
                        conn.tx_buf.lock().deallocate();
                        conn.rx_buf.lock().deallocate();
                    }
                }
            }
            follows
        } else {
            log::info!(
                "[tcp_close] handle={}, no TcpConnection found in tcp_conns",
                handle
            );
            false
        };

        // ★ Bug #60: 只有 listener 关闭时才从 port_table 移除
        // 普通数据连接（accept 出来的）local_port 与 listener 相同，
        // 但不应该关闭 listener 的 port_table 条目，否则后续连接无法建立
        // ★ Bug #60 修复：使用 backend 自己的 SocketState（Listening=2）来判断
        // 不能用 tcp_socket::SocketState（Listening=4），两套编码不同！
        let is_listener = self
            .tcp_sockets
            .lock()
            .get(&handle)
            .map(|s| {
                let st: SocketState = s.state.load(AtomicOrdering::Acquire).into();
                log::info!("[tcp_close] handle={} socket_state={:?}", handle, st);
                st
            })
            .map(|state| state == SocketState::Listening)
            .unwrap_or(false);
        log::info!("[tcp_close] handle={} is_listener={}", handle, is_listener);

        // ★[P1b·re-listen 误伤修复] 在移除 socket 前取出【自己的】listener 引用。
        //   实测真凶:netperf 脚本 `kill -9 旧netserver` 后立即起新 netserver(无 sleep)。新 listener
        //   bind+listen 12865 抢先完成后,旧进程才被 reap → 旧 fd 的 tcp_close 按端口查表拿到的是
        //   【新 listener】→ cleanup 误清新队列 + port_table.remove 误删新条目 + REGISTRY 误释放
        //   → 此后 SYN 全部无主、SYN 重传 5 次耗尽 abandon → netperf 整轮 "no netserver listening" fail。
        //   修法:cleanup 只清 own_listener;表删除/端口释放前 Arc::ptr_eq 校验归属,不是自己的绝不动。
        let own_listener = self
            .tcp_sockets
            .lock()
            .get(&handle)
            .and_then(|s| s.listener.lock().clone());

        self.tcp_sockets.lock().remove(&handle);

        if let Some(port) = port_to_release {
            // 端口注册释放:普通连接(无 own_listener)照旧;listener 场景仅当表里仍是自己时才释放,
            // 否则说明新 listener 已 replace 同 key,release 会误删新注册。
            let table_is_mine = match &own_listener {
                None => true,
                Some(own) => self
                    .port_table
                    .lock()
                    .get(&port)
                    .map_or(false, |cur| Arc::ptr_eq(own, cur)),
            };
            if table_is_mine && !port_lease_follows_connection {
                let ipvers = [PortIpVer::V4, PortIpVer::V6];
                for ipver in &ipvers {
                    super::net_impl::PORT_REGISTRY.release(make_port_key(
                        port,
                        PortProtocol::Tcp,
                        *ipver,
                    ));
                }
            }
            if is_listener {
                if let Some(own) = own_listener {
                    let core_net = &self.core_nets[0];
                    // ★[P1] cleanup 收 core_net+local_mac:accept_queue 已建连删除前向对端发 RST(防对端永等)。
                    own.cleanup(core_net, self.local_mac);
                    let mut pt = self.port_table.lock();
                    if pt.get(&port).map_or(false, |cur| Arc::ptr_eq(&own, cur)) {
                        pt.remove(&port);
                    } else {
                        log::info!(
                            "[tcp_close] port {} already owned by a newer listener — keep it",
                            port
                        );
                    }
                }
            }
        }
    }

    fn tcp_poll(&self, handle: u64) -> PollState {
        let sockets = self.tcp_sockets.lock();
        match sockets.get(&handle) {
            Some(socket) => {
                let state: SocketState = socket.state.load(AtomicOrdering::Acquire).into();
                match state {
                    SocketState::Connected => {
                        if let Some(conn) = socket.conn.lock().as_ref() {
                            // ★ ABBA-safe: 先提取 core 状态，释放 core 锁，再查 rx_buf/tx_buf，
                            // 避免与 process_data_impl 的 rx_buf→core 形成 ABBA 死锁。
                            //
                            // SMP 下这里不能把 try_lock 争用折成 not-ready。数据路径是
                            // `写 rx_buf → wake waiter → drain_oo_to_rx 再短暂锁 rx_buf`；被唤醒的
                            // pselect 若恰在 drain 持锁时复查，旧代码会读出 rx_len=0。唯一一次 wake
                            // 已被消费，锁释放又不会产生新事件，等待者因而永久睡眠。争用只说明
                            // “此刻无法取得权威快照”，poll 应保守报告可能就绪，让真正的 recv/send
                            // 再用其带重试的路径确认，而不能伪造稳定的未就绪边沿。
                            let (is_remote_closed, is_closed, is_sendable) = {
                                #[cfg(not(feature = "smp"))]
                                let core = conn.core.lock();
                                #[cfg(feature = "smp")]
                                let core = match conn.core.try_lock() {
                                    Some(c) => c,
                                    None => {
                                        #[cfg(feature = "field_trace")]
                                        crate::println!(
                                            "[NETWAIT POLL_CONTENDED] handle={} conn={} lock=core",
                                            handle,
                                            conn.conn_id,
                                        );
                                        return PollState {
                                            readable: true,
                                            writable: true,
                                            hangup: false,
                                        };
                                    }
                                };
                                (
                                    core.state.is_remote_closed(),
                                    core.state == TcpFsmState::Closed,
                                    matches!(
                                        core.state,
                                        TcpFsmState::Established | TcpFsmState::CloseWait
                                    ),
                                )
                            };
                            #[cfg(not(feature = "smp"))]
                            let readable = conn.rx_buf.lock().len() > 0;
                            #[cfg(feature = "smp")]
                            let readable = match conn.rx_buf.try_lock() {
                                Some(buf) => buf.len() > 0,
                                None => {
                                    #[cfg(feature = "field_trace")]
                                    crate::println!(
                                        "[NETWAIT POLL_CONTENDED] handle={} conn={} lock=rx_buf",
                                        handle,
                                        conn.conn_id,
                                    );
                                    true
                                }
                            };
                            #[cfg(not(feature = "smp"))]
                            let writable = conn.tx_buf.lock().space() > 0;
                            #[cfg(feature = "smp")]
                            let writable = match conn.tx_buf.try_lock() {
                                Some(buf) => buf.space() > 0,
                                None => {
                                    #[cfg(feature = "field_trace")]
                                    crate::println!(
                                        "[NETWAIT POLL_CONTENDED] handle={} conn={} lock=tx_buf",
                                        handle,
                                        conn.conn_id,
                                    );
                                    true
                                }
                            };
                            // A peer FIN makes the socket readable (EOF), but
                            // unread bytes must be delivered before POLLHUP.
                            // Reporting HUP together with queued data makes
                            // programs such as socat tear the stream down
                            // without draining the final response.  Once the
                            // receive queue is empty, HUP remains visible so
                            // git/curl-style poll loops still terminate.
                            #[cfg(not(feature = "net_outbound"))]
                            let hangup = is_closed;
                            #[cfg(feature = "net_outbound")]
                            let hangup = is_closed || (is_remote_closed && !readable);
                            let result = PollState {
                                readable: readable || is_remote_closed || is_closed,
                                // A received FIN closes only the receive half.
                                // CloseWait remains writable until our side
                                // closes, matching tcp_send's state gate and
                                // allowing request/response protocols to send
                                // their final reply after peer SHUT_WR.
                                writable: writable && is_sendable,
                                hangup,
                            };
                            #[cfg(feature = "field_trace")]
                            {
                                let local = *conn.local_endpoint.lock();
                                let remote = *conn.remote_endpoint.lock();
                                if wget_tcp_trace(local, remote) {
                                    crate::println!(
                                        "[WGET_TCP_PROBE] phase=poll handle={} conn={} {} <-> {} remote_closed={} closed={} rx_ready={} tx_ready={} result(r={},w={},hup={})",
                                        handle,
                                        conn.conn_id,
                                        local,
                                        remote,
                                        is_remote_closed,
                                        is_closed,
                                        readable,
                                        writable,
                                        result.readable,
                                        result.writable,
                                        result.hangup,
                                    );
                                }
                            }
                            result
                        } else {
                            PollState {
                                readable: false,
                                writable: false,
                                hangup: true,
                            }
                        }
                    }
                    // ★ Bug #11 修复：Connecting 状态需要检查底层 TcpConnection 是否已 Established
                    // loopback 场景下三次握手可在同一轮 poll() 中完成，
                    // 但 socket_api::TcpSocket.state 仍为 Connecting，
                    // 导致 tcp_poll 返回 writable=false → connect 循环挂起
                    SocketState::Connecting => {
                        if let Some(conn) = socket.conn.lock().as_ref() {
                            // [core_net AsyncMutex] poll 多核争用即返回 not-ready（connect 循环会重试）
                            #[cfg(not(feature = "smp"))]
                            let core = conn.core.lock();
                            #[cfg(feature = "smp")]
                            let core = match conn.core.try_lock() {
                                Some(c) => c,
                                None => {
                                    return PollState {
                                        readable: false,
                                        writable: false,
                                        hangup: false,
                                    };
                                }
                            };
                            #[cfg(feature = "field_trace")]
                            {
                                let local = *conn.local_endpoint.lock();
                                let remote = *conn.remote_endpoint.lock();
                                if p1_loopback_trace(local, remote) {
                                    crate::println!(
                                        "[P1NET POLL_CONNECTING] handle={} conn={} core={} local={} remote={} core_state={:?}",
                                        handle,
                                        conn.conn_id,
                                        conn.core_id,
                                        local,
                                        remote,
                                        core.state,
                                    );
                                }
                            }
                            if core.state.is_connected() {
                                // 底层已 Established，同步提升 socket 状态
                                socket
                                    .state
                                    .store(SocketState::Connected as u8, AtomicOrdering::Release);
                                PollState {
                                    readable: false,
                                    writable: true,
                                    hangup: false,
                                }
                            } else if core.state == TcpFsmState::Closed {
                                // ★ 收到 RST 或连接被拒绝，返回 hangup 让 connect 循环退出
                                // 否则 connect 会永远等待 writable=true
                                log::warn!(
                                    "[tcp_poll] Connecting conn closed (RST?), returning ECONNREFUSED"
                                );
                                drop(core);
                                socket
                                    .state
                                    .store(SocketState::Closed as u8, AtomicOrdering::Release);
                                PollState {
                                    readable: false,
                                    writable: false,
                                    hangup: true,
                                }
                            } else {
                                PollState {
                                    readable: false,
                                    writable: false,
                                    hangup: false,
                                }
                            }
                        } else {
                            PollState {
                                readable: false,
                                writable: false,
                                hangup: true,
                            }
                        }
                    }
                    SocketState::Listening => {
                        let readable = socket
                            .listener
                            .lock()
                            .as_ref()
                            .map_or(false, |l| l.can_accept());
                        PollState {
                            readable,
                            writable: false,
                            hangup: false,
                        }
                    }
                    SocketState::Closed => PollState {
                        readable: false,
                        writable: false,
                        hangup: true,
                    },
                    _ => PollState {
                        readable: false,
                        writable: false,
                        hangup: false,
                    },
                }
            }
            None => PollState {
                readable: false,
                writable: false,
                hangup: true,
            },
        }
    }

    fn tcp_local_addr(&self, handle: u64) -> Result<IpEndpoint, SysError> {
        self.tcp_sockets
            .lock()
            .get(&handle)
            .ok_or(SysError::EBADF)?
            .local_endpoint
            .lock()
            .clone()
            .ok_or(SysError::ENOTCONN)
    }

    fn tcp_peer_addr(&self, handle: u64) -> Result<IpEndpoint, SysError> {
        self.tcp_sockets
            .lock()
            .get(&handle)
            .ok_or(SysError::EBADF)?
            .remote_endpoint
            .lock()
            .clone()
            .ok_or(SysError::ENOTCONN)
    }

    // ── UDP ──

    fn udp_socket(&self) -> Result<u64, SysError> {
        log::info!("[bktcp::udp_socket] ENTER");
        let handle = self.alloc_handle();
        let conn = crate::net::udp::socket::UdpConnection::new();
        self.udp_conns.lock().insert(handle, conn);
        Ok(handle)
    }

    fn udp_local_addr(&self, handle: u64) -> Result<IpEndpoint, SysError> {
        self.udp_conns
            .lock()
            .get(&handle)
            .ok_or(SysError::EBADF)?
            .local_endpoint
            .lock()
            .clone()
            .map(|ep| {
                IpEndpoint::new(
                    ep.addr.unwrap_or(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED)),
                    ep.port,
                )
            })
            .ok_or(SysError::ENOTCONN)
    }

    /// ★[#1] 读并清除 handle 连接所在核的接收端反压标志(回环收发同核)。conn 不在表则视作无反压。
    fn take_recv_backpressure(&self, handle: u64) -> bool {
        let core_id = match self.tcp_conns.lock().get(&handle) {
            Some(conn) => conn.core_id,
            None => return false,
        };
        if crate::net::core_net::get_recv_backpressure(core_id) {
            crate::net::core_net::clear_recv_backpressure(core_id);
            true
        } else {
            false
        }
    }

    fn udp_bind(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError> {
        let conn = {
            let conns = self.udp_conns.lock();
            conns.get(&handle).ok_or(SysError::EBADF)?.clone()
        };
        let mut bind_ep = ep;
        // ★ 注册到 PortRegistry，防止端口冲突（协议=Udp，版本根据地址自动识别）
        let ipver = match bind_ep.addr {
            IpAddress::Ipv6(_) => PortIpVer::V6,
            _ => PortIpVer::V4,
        };
        if bind_ep.port == 0 {
            // ★[#2 根治] 原子分配+占位(Udp)
            bind_ep.port = self.alloc_port_register(PortProtocol::Udp, ipver, || {
                super::net_impl::PortOwner::Udp(handle)
            })?;
        } else {
            super::net_impl::PORT_REGISTRY.register(
                make_port_key(bind_ep.port, PortProtocol::Udp, ipver),
                super::net_impl::PortOwner::Udp(handle),
            )?;
        }
        log::info!(
            "[udp_bind] handle {} port {} core_for_conn => CorePerCpuNet[{}]",
            handle,
            bind_ep.port,
            self.core_for_conn(bind_ep.port).core_id
        );
        let listen_ep = IpListenEndpoint {
            addr: if bind_ep.addr.is_unspecified() {
                None
            } else {
                Some(bind_ep.addr)
            },
            port: bind_ep.port,
        };
        *conn.local_endpoint.lock() = Some(listen_ep);

        // ★ 注册到 CorePerCpuNet 的 udp_conn_shard，使入站 UDP 帧能找到此连接
        let core_net = self.core_for_conn(bind_ep.port);
        core_net.register_udp_conn(bind_ep.port, conn);

        Ok(())
    }

    fn udp_bind_reuse(&self, handle: u64, ep: IpEndpoint) -> Result<(), SysError> {
        let conn = {
            let conns = self.udp_conns.lock();
            conns.get(&handle).ok_or(SysError::EBADF)?.clone()
        };
        let mut bind_ep = ep;
        // ★ SO_REUSEADDR: 使用 register_reuse 允许重用端口
        let ipver = match bind_ep.addr {
            IpAddress::Ipv6(_) => PortIpVer::V6,
            _ => PortIpVer::V4,
        };
        if bind_ep.port == 0 {
            // ★[#2 根治] 临时端口即使在 SO_REUSEADDR 下也应唯一：原子分配+占位
            bind_ep.port = self.alloc_port_register(PortProtocol::Udp, ipver, || {
                super::net_impl::PortOwner::Udp(handle)
            })?;
        } else {
            super::net_impl::PORT_REGISTRY.register_reuse(
                make_port_key(bind_ep.port, PortProtocol::Udp, ipver),
                super::net_impl::PortOwner::Udp(handle),
            )?;
        }
        let listen_ep = IpListenEndpoint {
            addr: if bind_ep.addr.is_unspecified() {
                None
            } else {
                Some(bind_ep.addr)
            },
            port: bind_ep.port,
        };
        *conn.local_endpoint.lock() = Some(listen_ep);

        // ★ 注册到 CorePerCpuNet 的 udp_conn_shard
        let core_net = self.core_for_conn(bind_ep.port);
        core_net.register_udp_conn(bind_ep.port, conn);

        Ok(())
    }

    fn udp_send(&self, handle: u64, data: &[u8], remote: IpEndpoint) -> Result<(), SysError> {
        let src_port;
        let multicast_ttl;
        let local_ip = self.local_ip;
        {
            // ★ 检查是否已 bind，未 bind 则先隐式 bind
            let needs_bind = {
                let conns = self.udp_conns.lock();
                let conn = conns.get(&handle).ok_or(SysError::EBADF)?;
                let is_none = conn.local_endpoint.lock().is_none();
                drop(conn);
                drop(conns);
                is_none
            };
            if needs_bind {
                // 隐式 bind：未 bind 的 UDP socket 首次 sendto 时自动分配临时端口
                // Linux 行为：sendto 未 bind 的 UDP socket 会自动 bind 到 0.0.0.0:random_port
                let bind_ep = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED), 0);
                self.udp_bind(handle, bind_ep)?;
            }
            let conns = self.udp_conns.lock();
            let conn = conns.get(&handle).ok_or(SysError::EBADF)?;
            src_port = conn
                .local_endpoint
                .lock()
                .map(|ep| ep.port)
                .ok_or(SysError::ENOTCONN)?;
            multicast_ttl = conn
                .multicast_ttl
                .load(core::sync::atomic::Ordering::Acquire);
        }

        // ★ 诊断：记录 UDP 发送的完整目标信息
        log::info!(
            "[udp_send] handle={} src_port={} dst={}:{} data_len={}",
            handle,
            src_port,
            remote.addr,
            remote.port,
            data.len()
        );

        let is_loopback = match remote.addr {
            IpAddress::Ipv4(ip) => ip.is_loopback() || ip == local_ip,
            IpAddress::Ipv6(ip) => ip.is_loopback(),
        };

        #[cfg(not(feature = "net_outbound"))]
        let gateway_mac = if is_loopback {
            self.local_mac
        } else {
            self.arp_cache
                .lookup(self.gateway_ip)
                .unwrap_or(MacAddr::BROADCAST)
        };
        // net_outbound: 非 loopback 未解析时发 ARP Request(不阻塞),本帧仍用 BROADCAST 兜底。
        #[cfg(feature = "net_outbound")]
        let gateway_mac = if is_loopback {
            self.local_mac
        } else {
            match self.arp_cache.lookup(self.gateway_ip) {
                Some(mac) => mac,
                None => {
                    let request = crate::net::arp::protocol::build_arp_request(
                        self.local_mac,
                        self.local_ip,
                        self.gateway_ip,
                    );
                    self.core_nets[0].tx_queue.lock().push(request);
                    MacAddr::BROADCAST
                }
            }
        };

        let frame = match remote.addr {
            IpAddress::Ipv4(dst_ipv4) => {
                let src_ipv4 = if is_loopback {
                    match self.local_ip.as_bytes() {
                        // loopback 源地址固定 127.0.0.1（match 首臂守卫在本分支恒真，local_ip 臂为死代码）
                        _ if is_loopback => Ipv4Address::new(127, 0, 0, 1),
                        _ => local_ip,
                    }
                } else {
                    local_ip
                };
                crate::net::udp::protocol::build_udp_frame(
                    self.local_mac,
                    gateway_mac,
                    src_ipv4,
                    dst_ipv4,
                    src_port,
                    remote.port,
                    if (224..=239).contains(&dst_ipv4.octets()[0]) {
                        multicast_ttl
                    } else {
                        64
                    },
                    data,
                )
            }
            // ★[简化·IPv6 剥离] v6 目标直接拒绝(入口已封,此为纵深防御;match 完备性要求保留臂)。
            IpAddress::Ipv6(_) => return Err(SysError::EAFNOSUPPORT),
        };

        // ★ loopback 帧推入 loopback_queue，而非 tx_queue
        if is_loopback {
            let core_net = self.core_for_conn(remote.port);
            log::info!(
                "[udp_send] loopback to CorePerCpuNet[{}] port {}",
                core_net.core_id,
                remote.port
            );
            // ★ 回环积压上限(Linux netdev_max_backlog 语义):UDP 洪流下发送端独占 CPU,
            //   积压 Vec 无界增长会把内核堆灌爆(netperf UDP_STREAM 实测堆 OOM panic)。
            //   超限则丢本帧、sendto 仍返回成功——与 Linux enqueue_to_backlog 满时
            //   kfree_skb 且 sendto 返回写入字节数的行为一致。仅约束 UDP 直推点,不碰 TCP 路径。
            {
                let mut lb = core_net.loopback_queue.lock();
                if lb.len() < UDP_LOOPBACK_BACKLOG_CAP {
                    lb.push(frame);
                }
            }
            // ★ 唤醒 NetIrqTask 处理 UDP loopback 帧
            core_net.net_task_waker.wake();
        } else {
            self.core_nets[0].tx_queue.lock().push(frame);
            // 与 TCP 非回环连接相同：只入队不唤醒会让 DNS/sendto 帧长期留在
            // tx_queue，直到其他 TCP 活动偶然唤醒 core 0。UDP 没有连接重传
            // 定时器，必须在生产帧时主动通知真实设备的 TX 执行者。
            self.core_nets[0].net_task_waker.wake();
        }
        Ok(())
    }

    fn udp_set_multicast_ttl(&self, handle: u64, ttl: u8) -> Result<(), SysError> {
        let conns = self.udp_conns.lock();
        let conn = conns.get(&handle).ok_or(SysError::EBADF)?;
        conn.multicast_ttl
            .store(ttl, core::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// ★ UDP 回环背压探测:目标核回环积压超过让路阈值即 true(见 trait 注释)。
    fn udp_tx_backpressure(&self, remote_port: u16) -> bool {
        let core_net = self.core_for_conn(remote_port);
        // (1) loopback 积压过高 → 让路(原有机制,防 loopback_queue 撞 CAP)。
        if core_net.loopback_queue.lock().len() >= UDP_LOOPBACK_YIELD_THRESHOLD {
            return true;
        }
        // (2) ★[UDP丢包根治] 收端 rx_queue 将满 → 让路。探针实测:单核 loopback 洪泛下 loopback
        //   一个不丢(排空快),丢包 100% 发生在收端 rx_queue 撞 UDP_RX_CAP_BYTES(收端 recv 慢于发端)。
        //   UDP 无流控,但 loopback 收发同核,可协作流控:发端在收端缓冲达 3/4 上限时主动让出一拍,
        //   收端得以 recv 排空,把"发了即丢"节流成"发慢",rxcap 丢包趋零(吞吐反随有效交付上升)。
        const RX_BACKPRESSURE_BYTES: usize = crate::net::udp::socket::UDP_RX_CAP_BYTES / 4 * 3;
        let shard = core_net.udp_conn_shard.lock();
        if let Some(conns) = shard.get(&remote_port) {
            for c in conns.iter() {
                if c.rx_bytes.load(AtomicOrdering::Relaxed) >= RX_BACKPRESSURE_BYTES {
                    return true;
                }
            }
        }
        false
    }

    fn udp_recv(&self, handle: u64, buf: &mut [u8]) -> Result<(usize, IpEndpoint), SysError> {
        let conns = self.udp_conns.lock();
        let conn = conns.get(&handle).ok_or(SysError::EBADF)?;
        let mut queue = conn.rx_queue.lock();
        if let Some(dgram) = queue.pop_front() {
            // 与 ingress_udp 配对：出队即归还接收缓冲字节配额（持锁中更新，Relaxed 即可）。
            conn.rx_bytes
                .fetch_sub(dgram.data.len(), core::sync::atomic::Ordering::Relaxed);
            let n = buf.len().min(dgram.data.len());
            buf[..n].copy_from_slice(&dgram.data[..n]);
            Ok((n, dgram.remote))
        } else {
            Err(SysError::EAGAIN)
        }
    }

    fn udp_close(&self, handle: u64) {
        log::info!("[bktcp::udp_close] ENTER handle={}", handle);
        // ★ 从 udp_conns 中取出 conn（确保锁在 remove 后立即释放）
        let conn = {
            let mut conns = self.udp_conns.lock();
            conns.remove(&handle)
        };
        // ★ 从 udp_conn_shard 和 PortRegistry 中清理
        if let Some(conn) = conn {
            if let Some(ep) = conn.local_endpoint.lock().as_ref() {
                let port = ep.port;
                // ★ 条件移除：仅当 udp_conn_shard 中注册的仍是当前 conn 时才移除
                // 避免误删通过 udp_bind_reuse 注册的新 conn（iperf 场景）
                let core_net = self.core_for_conn(port);
                core_net.unregister_udp_conn_if_match(port, &conn);
                // ★ PortRegistry 释放：仅当无其他 conn 仍绑定同一端口时
                let still_in_use = self.udp_conns.lock().values().any(|c| {
                    c.local_endpoint
                        .lock()
                        .as_ref()
                        .map(|lep| lep.port == port)
                        .unwrap_or(false)
                });
                if !still_in_use {
                    let ipvers = [PortIpVer::V4, PortIpVer::V6];
                    for ipver in &ipvers {
                        super::net_impl::PORT_REGISTRY.release(make_port_key(
                            port,
                            PortProtocol::Udp,
                            *ipver,
                        ));
                    }
                }
            }
        }
    }

    /// UDP connect — 同步 peer_endpoint 到 UdpConnection（入站包分发依赖此字段）
    fn udp_connect(&self, handle: u64, peer: IpEndpoint) {
        let conns = self.udp_conns.lock();
        if let Some(conn) = conns.get(&handle) {
            *conn.peer_endpoint.lock() = Some(peer);
            log::info!(
                "[udp_connect] handle={} peer={}:{}",
                handle,
                peer.addr,
                peer.port
            );
        }
    }

    fn udp_disconnect(&self, handle: u64) {
        let conns = self.udp_conns.lock();
        if let Some(conn) = conns.get(&handle) {
            *conn.peer_endpoint.lock() = None;
        }
    }

    fn udp_poll(&self, handle: u64) -> PollState {
        let conns = self.udp_conns.lock();
        match conns.get(&handle) {
            Some(conn) => {
                let readable = !conn.rx_queue.lock().is_empty();
                // UDP 总是可写（无需拥塞控制/流控）
                let bound = conn.local_endpoint.lock().is_some();
                PollState {
                    readable,
                    writable: bound,
                    hangup: false,
                }
            }
            None => PollState {
                readable: false,
                writable: false,
                hangup: true,
            },
        }
    }

    #[cfg(not(feature = "net_outbound"))]
    fn poll(&self) {
        let gateway_mac = self
            .arp_cache
            .lookup(self.gateway_ip)
            .unwrap_or(MacAddr::BROADCAST);

        // ★ inline 驱动 core_nets[0]。SMP 下亦【保留】inline:net_softirq 内 per-core_net 互斥
        //   flag(方案B)保证与 core_nets[0] 的绑核 NetIrqTask 不会并发处理同一 core_net,先到者
        //   驱动、后到者立即返回。既消除 loopback 乱序/snd_nxt 竞态,又保留 pselect/ppoll 经此
        //   inline 同步推进数据流水线的活性(纯异步去 inline 会因唤醒链缺口塌成 livelock)。
        if !self.core_nets.is_empty() {
            crate::net::softirq::net_softirq(
                &self.core_nets[0],
                self.local_mac,
                self.local_ip,
                gateway_mac,
                &self.port_table,
            );
        }
    }

    /// net_outbound 单核:在 poll 内联驱动 device↔栈 泵。
    /// 顺序:先 lock device → poll_device_rx → drop device;再 net_softirq(会拿 core/rx_buf,
    /// 此时 device 已释放);最后 lock device → drain_tx_to_device → drop device。
    /// device 始终是 LEAF,绝不跨 net_softirq(core/rx_buf) 持有。
    #[cfg(all(feature = "net_outbound", not(feature = "smp")))]
    fn poll(&self) {
        // 未解析时发一个 ARP Request(不阻塞),本轮仍用 BROADCAST 兜底。
        let gateway_mac = match self.arp_cache.lookup(self.gateway_ip) {
            Some(mac) => mac,
            None => {
                let request = crate::net::arp::protocol::build_arp_request(
                    self.local_mac,
                    self.local_ip,
                    self.gateway_ip,
                );
                if !self.core_nets.is_empty() {
                    self.core_nets[0].tx_queue.lock().push(request);
                }
                MacAddr::BROADCAST
            }
        };

        if !self.core_nets.is_empty() {
            // RX:先把入站帧塞进 rx_queue(device 在 net_softirq 排空前释放)
            {
                let mut dg = self.device.lock();
                if let Some(dev) = dg.as_deref_mut() {
                    self.core_nets[0].poll_device_rx(dev);
                }
            } // dg 在此 drop → device 不跨 net_softirq 持有
            crate::net::softirq::net_softirq(
                &self.core_nets[0],
                self.local_mac,
                self.local_ip,
                gateway_mac,
                &self.port_table,
            );
            // 单核 ARP 重试驱动:在 drain 前把到期的 re-ARP 帧推入 tx_queue(与 drain 同核排空)。
            {
                let now = crate::timer::get_current_time_us() as u64;
                for (_ip, req) in self
                    .arp_cache
                    .needs_retry(now, self.local_mac, self.local_ip)
                {
                    self.core_nets[0].tx_queue.lock().push(req);
                }
            }
            // TX:egress 已填好 tx_queue 后,重新以 fresh leaf 获取 device 排空
            {
                let mut dg = self.device.lock();
                if let Some(dev) = dg.as_deref_mut() {
                    self.core_nets[0].drain_tx_to_device(dev);
                }
            }
        }
    }

    /// net_outbound 多核:保持与当前 SMP 行为一致(per-core NetIrqTask 为权威)。
    /// RX 由专属 pinned RX-pump 任务驱动(见 mod.rs),TX-drain 在 net_softirq_task_per_core 尾部。
    #[cfg(all(feature = "net_outbound", feature = "smp"))]
    fn poll(&self) {
        // 未解析时发一个 ARP Request(不阻塞),本轮仍用 BROADCAST 兜底。
        // ARP 重试驱动在 net_softirq_task_per_core(core_id==0) 中,避免多核重复请求风暴。
        // ★ pselect/ppoll 是 busy-poll(每轮 wake_by_ref 自唤醒后再调本 poll());网关 ARP 未解析
        //   (或 TTL 过期)时,原来每轮都 push 一个 ARP 进 tx_queue → 数千帧/秒无界增长 → 内核堆 OOM。
        //   改为:仅当在途帧很少时补一个 ARP(同时只有少量在途),队列即有界;ARP 重试另由 core-0
        //   NetIrqTask 的 needs_retry 限速驱动,不丢重试。
        let gateway_mac = match self.arp_cache.lookup(self.gateway_ip) {
            Some(mac) => mac,
            None => {
                if !self.core_nets.is_empty() {
                    let mut txq = self.core_nets[0].tx_queue.lock();
                    if txq.len() < 8 {
                        let request = crate::net::arp::protocol::build_arp_request(
                            self.local_mac,
                            self.local_ip,
                            self.gateway_ip,
                        );
                        txq.push(request);
                    }
                }
                MacAddr::BROADCAST
            }
        };

        // 多核:驱动【所有】core_net。一个出站连接按 local_port % N 分片到某个 core_net;用户
        // 上下文 pselect/ppoll 是 busy-poll,若只处理 core_nets[0],则 sharded 到非 0 核的连接
        // 永远得不到推进 → pselect 永久 spin → 注册 waker 进无界队列 → 内核堆 OOM。逐核
        // net_softirq 保证任意分片的连接都能在 poll 调用点前进、及时就绪、退出 spin。
        for core_net in &self.core_nets {
            crate::net::softirq::net_softirq(
                core_net,
                self.local_mac,
                self.local_ip,
                gateway_mac,
                &self.port_table,
            );
        }
    }

    /// ★ AsyncMutex: 唤醒所有 NetIrqTask（每个 CorePerCpuNet 异步驱动）。仅 SMP 编译，单核不引入。
    /// /proc/net/tcp 枚举:监听 socket(port_table,LISTEN=0x0A)+ 各 core conn_shard 里的连接。
    /// 先在 shard 锁内只克隆 Arc,出锁后再读端点/状态,避免嵌套锁。
    fn proc_tcp_entries(&self) -> alloc::vec::Vec<super::ProcNetEntry> {
        use super::ProcNetEntry;
        let unspec = IpEndpoint::new(IpAddress::v4(0, 0, 0, 0), 0);
        let mut out = alloc::vec::Vec::new();
        // 监听 socket:未指明地址按 0.0.0.0 打印
        for (port, listener) in self.port_table.lock().iter() {
            let addr = listener
                .listen_endpoint
                .addr
                .unwrap_or(IpAddress::v4(0, 0, 0, 0));
            out.push(ProcNetEntry {
                local: IpEndpoint::new(addr, *port),
                remote: unspec,
                state: 0x0A, // TCP_LISTEN
            });
        }
        // 连接(含握手/关闭中):shard 锁内仅收集 Arc,锁外读状态
        let mut conns: alloc::vec::Vec<Arc<crate::net::tcp::TcpConnection>> =
            alloc::vec::Vec::new();
        for cn in &self.core_nets {
            cn.conn_shard.for_each_conn(|c| conns.push(c.clone()));
        }
        for conn in conns {
            let local = *conn.local_endpoint.lock();
            let remote = *conn.remote_endpoint.lock();
            let state = linux_tcp_state(conn.core.lock().state);
            out.push(ProcNetEntry {
                local,
                remote,
                state,
            });
        }
        out
    }

    /// /proc/net/udp 枚举:各 core udp_conn_shard 里的 socket。
    /// 未 connect 的按 Linux 惯例报 TCP_CLOSE(7),connect 过的报 ESTABLISHED(1)。
    fn proc_udp_entries(&self) -> alloc::vec::Vec<super::ProcNetEntry> {
        use super::ProcNetEntry;
        let unspec = IpEndpoint::new(IpAddress::v4(0, 0, 0, 0), 0);
        let mut out = alloc::vec::Vec::new();
        let mut socks: alloc::vec::Vec<Arc<crate::net::udp::socket::UdpConnection>> =
            alloc::vec::Vec::new();
        for cn in &self.core_nets {
            for conns in cn.udp_conn_shard.lock().values() {
                for c in conns {
                    socks.push(c.clone());
                }
            }
        }
        for sock in socks {
            let local = match *sock.local_endpoint.lock() {
                Some(le) => IpEndpoint::new(le.addr.unwrap_or(IpAddress::v4(0, 0, 0, 0)), le.port),
                None => unspec,
            };
            let (remote, state) = match *sock.peer_endpoint.lock() {
                Some(p) => (p, 0x01),
                None => (unspec, 0x07),
            };
            out.push(ProcNetEntry {
                local,
                remote,
                state,
            });
        }
        out
    }

    fn net_config_snapshot(&self) -> Option<super::NetConfigSnapshot> {
        Some(super::NetConfigSnapshot {
            local_ip: self.local_ip,
            gateway_ip: self.gateway_ip,
            local_mac: self.local_mac,
            mtu: 1500,
        })
    }

    #[cfg(feature = "smp")]
    fn wake_all_net_tasks(&self) {
        for core_net in &self.core_nets {
            core_net.net_task_waker.wake();
        }
    }

    #[cfg(feature = "smp")]
    fn wake_conn_net_task(&self, handle: u64) {
        // ★[RV smp8 慢·SBI IPI 风暴根治] 只唤醒该连接所属核的 NetIrqTask(回环收发同核),避免每次 EAGAIN
        //   唤醒全 8 核 → RISC-V 8 个 SBI IPI 风暴。连接未建(listener/connect 前)则兜底唤醒全部。
        let core_id = match self.tcp_conns.lock().get(&handle) {
            Some(conn) => conn.core_id,
            None => {
                self.wake_all_net_tasks();
                return;
            }
        };
        if let Some(cn) = self.core_nets.get(core_id % self.core_nets.len()) {
            cn.net_task_waker.wake();
        }
    }
}

/// TcpFsmState → Linux include/net/tcp_states.h 状态码(/proc/net/tcp 的 st 列,%02X)。
fn linux_tcp_state(s: TcpFsmState) -> u8 {
    match s {
        TcpFsmState::Established => 0x01,
        TcpFsmState::SynSent => 0x02,
        TcpFsmState::SynReceived => 0x03,
        TcpFsmState::FinWait1 => 0x04,
        TcpFsmState::FinWait2 => 0x05,
        TcpFsmState::TimeWait => 0x06,
        TcpFsmState::Closed => 0x07,
        TcpFsmState::CloseWait => 0x08,
        TcpFsmState::LastAck => 0x09,
        TcpFsmState::Listen => 0x0A,
        TcpFsmState::Closing => 0x0B,
    }
}
