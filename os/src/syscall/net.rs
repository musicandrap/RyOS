use core::{
    any::Any,
    clone,
    f32::consts::E,
    mem,
    net::Ipv4Addr,
    option, panic,
    ptr::{self, copy_nonoverlapping},
};

use crate::net::wire_util::{IpAddress, IpEndpoint, IpProtocol, Ipv4Address};
use alloc::{
    ffi::CString,
    format,
    string::{String, ToString},
    sync::Arc,
    task, vec,
    vec::Vec,
};
use core::time::Duration;
use hal::{
    addr,
    instruction::{Instruction, InstructionHal},
    println,
};
use log::{info, warn};

use crate::{
    config::PAGE_SIZE,
    fs::{
        fs::CNXFS,
        pipefs,
        vfs::{dentry::global_find_dentry, file::open_file, inode::InodeMode, File},
        OpenFlags,
    },
    mm::{UserMutPtr, UserMutSlice, UserScalarPtr},
    net::{
        addr::{SockAddr, SockAddrUnixRaw, SockAddrV4Raw, SockAddrV6Raw},
        crypto::{submit as alg_submit, AlgInstance, AlgType, SockAddrAlg},
        socket::{self, Sock, SockResult},
        socketpair::{make_socketpair, SocketAncillary, SocketCredentials},
        tcp_socket::TcpSock,
        unix_socket::UnixAddress,
        SaFamily,
    },
    signal::SigSet,
    syscall::process,
    task::{
        current_task,
        fs::{FdFlags, FdInfo},
        task::TaskBlock,
    },
    timer::{
        ffi::{TimeSpec, TimeVal},
        get_current_time_duration,
        timed_task::{TimedTaskFut, TimedTaskRes},
    },
    utils::yield_now,
};

use super::uaccess::{read_val, reader_slice, try_kernel_bytes, write_val, writer_slice};
use super::{IoVec, SysError, SysResult, IOV_MAX};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
/// 各种套接字种类的标识
pub enum SocketType {
    /// 基于连接的字节流（对应 TCP）
    STREAM = 1,
    /// 不建连接的数据报（对应 UDP）
    DGRAM = 2,
    /// 裸 IP 报文
    RAW = 3,
    /// 保证可靠交付的报文
    RDM = 4,
    /// 顺序保持的报文
    SEQPACKET = 5,
    /// DCCP
    DCCP = 6,
    /// 二层链路层报文
    PACKET = 10,
}

impl TryFrom<i32> for SocketType {
    type Error = SysError;

    fn try_from(raw: i32) -> Result<Self, Self::Error> {
        // 表驱动：把“裸数值 → 套接字种类”的对应关系集中成一张表，逐项线性查。
        const TABLE: &[(i32, SocketType)] = &[
            (1, SocketType::STREAM),
            (2, SocketType::DGRAM),
            (3, SocketType::RAW),
            (4, SocketType::RDM),
            (5, SocketType::SEQPACKET),
            (6, SocketType::DCCP),
            (10, SocketType::PACKET),
        ];
        TABLE
            .iter()
            .find_map(|&(code, kind)| (code == raw).then_some(kind))
            .ok_or(Self::Error::EINVAL)
    }
}

/// 新建 fd 时附带 O_NONBLOCK（非阻塞）位
pub const SOCK_NONBLOCK: i32 = 0x800;
/// 新建 fd 时附带 FD_CLOEXEC（执行 exec 自动关闭）位
pub const SOCK_CLOEXEC: i32 = 0x80000;

/// 套接字所使用的协议族取值
#[derive(Clone, PartialEq, Eq, Debug)]
#[repr(usize)]
#[allow(non_camel_case_types)]
pub enum Protocol {
    IP = 0,
    /// IPv4 下的控制报文协议
    ICMP = 1,
    /// 组播组成员管理协议
    IGMP = 2,
    ETH_P_ALL = 3,
    /// STREAM 套接字默认的传输层协议
    TCP = 6,
    /// 外部网关协议
    EGP = 8,
    /// PUP
    PUP = 12,
    /// DGRAM 套接字默认的传输层协议
    UDP = 17,
    /// IDP
    IDP = 22,
    /// IPv6 封装协议（IPPROTO_IPV6，协议号 41）
    IPv6 = 41,
    /// IPv6 下的控制报文协议
    ICMPv6 = 58,
    IPPROTO_UDPLITE = 136,
    IPPROTO_SCTP = 132,
    ALG_OP_AEAD = 768,
}

impl TryFrom<usize> for Protocol {
    type Error = SysError;

    fn try_from(raw: usize) -> Result<Self, Self::Error> {
        // 表驱动：协议号 → 协议枚举的映射收成一张表，命中即克隆出对应枚举。
        let table: [(usize, Self); 14] = [
            (0, Self::IP),
            (1, Self::ICMP),
            (2, Self::IGMP),
            (3, Self::ETH_P_ALL),
            (6, Self::TCP),
            (8, Self::EGP),
            (12, Self::PUP),
            (17, Self::UDP),
            (22, Self::IDP),
            (41, Self::IPv6),
            (58, Self::ICMPv6),
            (136, Self::IPPROTO_UDPLITE),
            (132, Self::IPPROTO_SCTP),
            (768, Self::ALG_OP_AEAD),
        ];
        table
            .into_iter()
            .find(|(code, _)| *code == raw)
            .map(|(_, proto)| proto)
            .ok_or(Self::Error::EINVAL)
    }
}

impl Protocol {
    pub fn check_socket_type(self, socket_type: SocketType) -> bool {
        // 每种 socket type 给出一组可接受的协议白名单，命中其一即合法。
        let allowed: &[Protocol] = match socket_type {
            // 流式、顺序报文、裸 IP 这几类只接受 TCP、默认 IP 或抓取所有以太帧
            SocketType::STREAM | SocketType::SEQPACKET | SocketType::RAW => {
                &[Protocol::TCP, Protocol::IP, Protocol::ETH_P_ALL]
            }
            // 数据报类只接受 UDP、默认 IP 或 UDP-Lite
            SocketType::DGRAM => &[Protocol::UDP, Protocol::IP, Protocol::IPPROTO_UDPLITE],
            _ => &[],
        };
        allowed.iter().any(|candidate| *candidate == self)
    }
}
/// 本文件内部复用：按 fd 取出文件项并向下转型成 `Socket`，失败统一回 `ENOTSOCK`。
fn lookup_socket(task: &Arc<TaskBlock>, fd: usize) -> Result<Arc<socket::Socket>, SysError> {
    task.with_fd_table(|tbl| tbl.get_file(fd))?
        .downcast_arc::<socket::Socket>()
        .map_err(|_| SysError::ENOTSOCK)
}

/// Parse a userspace destination for an Internet socket.  Bind keeps
/// `EADDRNOTAVAIL` for an unsupported native IPv6 local address; routed
/// operations instead report `ENETUNREACH`, which is the Linux-facing meaning
/// of an address that the IPv4-backed compatibility data plane cannot reach.
fn read_inet_destination(
    socket: &socket::Socket,
    addr: usize,
    addr_len: usize,
    task: &Arc<TaskBlock>,
) -> Result<IpEndpoint, SysError> {
    let raw = sockaddr_reader(addr, addr_len, task).map_err(|error| {
        if socket.domain == SaFamily::AfInet6 && error == SysError::EADDRNOTAVAIL {
            SysError::ENETUNREACH
        } else {
            error
        }
    })?;
    let family = SaFamily::try_from(unsafe { raw.family })?;
    if family != socket.domain {
        return Err(SysError::EAFNOSUPPORT);
    }
    raw.into_endpoint().map_err(|error| {
        if socket.domain == SaFamily::AfInet6 && error == SysError::EADDRNOTAVAIL {
            SysError::ENETUNREACH
        } else {
            error
        }
    })
}

/// Enforce the SOL_SOCKET route selectors which the IPv4 data plane can
/// represent faithfully.  No device selection is pushed into the backend:
/// `lo` and `eth0` are mutually exclusive route classes at this layer.
fn validate_inet_destination(
    socket: &socket::Socket,
    endpoint: IpEndpoint,
) -> Result<(), SysError> {
    if socket.sk_type == SocketType::DGRAM
        && matches!(endpoint.addr, IpAddress::Ipv4(ip) if ip.octets() == [255; 4])
        && !socket.get_broadcast()
    {
        return Err(SysError::EACCES);
    }
    match socket.get_bind_device().as_deref() {
        Some("lo") if !endpoint.addr.is_loopback() && !endpoint.addr.is_unspecified() => {
            Err(SysError::ENETUNREACH)
        }
        Some("eth0") if endpoint.addr.is_loopback() => Err(SysError::ENETUNREACH),
        _ => Ok(()),
    }
}

#[inline]
fn current_socket_credentials(task: &Arc<TaskBlock>) -> SocketCredentials {
    SocketCredentials {
        pid: task.namespace_pid() as i32,
        uid: task.euid() as u32,
        gid: task.egid() as u32,
    }
}

/// Convert a length-delimited sockaddr_un into the kernel namespace key.
/// Abstract names retain embedded NUL bytes; pathname names use the same
/// current-working-directory resolution as other relative path syscalls.
fn unix_address_from_sockaddr(
    raw: SockAddrUnixRaw,
    addr_len: usize,
    task: &Arc<TaskBlock>,
) -> Result<UnixAddress, SysError> {
    const HEAD: usize = core::mem::size_of::<u16>();
    if raw.family != SaFamily::AfUnix as u16 {
        return Err(SysError::EAFNOSUPPORT);
    }
    if addr_len <= HEAD || addr_len > core::mem::size_of::<SockAddrUnixRaw>() {
        return Err(SysError::EINVAL);
    }
    let supplied = (addr_len - HEAD).min(raw.path.len());
    if raw.path[0] == 0 {
        let name = raw.path[1..supplied].to_vec();
        if name.is_empty() {
            return Err(SysError::EINVAL);
        }
        return Ok(UnixAddress::Abstract(name));
    }

    let end = raw.path[..supplied]
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(supplied);
    if end == 0 {
        return Err(SysError::EINVAL);
    }
    let name = core::str::from_utf8(&raw.path[..end]).map_err(|_| SysError::EINVAL)?;
    let absolute = if name.starts_with('/') {
        name.to_string()
    } else {
        let cwd = task.cwd().path();
        if cwd == "/" {
            format!("/{name}")
        } else {
            format!("{cwd}/{name}")
        }
    };
    // Resolve `.`/`..` and verify all parent components now.  The returned
    // negative dentry carries the canonical path used by both VFS and registry.
    let dentry = global_find_dentry(&absolute)?;
    Ok(UnixAddress::Path(dentry.path()))
}

/// 创建一个通信端点，把对应的文件描述符返回给调用者。
/// 从 Linux 2.6.27 开始，type 这个参数除了表示套接字类型，
/// 还能或上几个附加位来微调 socket() 的语义：
///   - SOCK_NONBLOCK：直接在新 fd 的打开文件项上打开 O_NONBLOCK，
///     免去再额外做一次 fcntl 的步骤。
///   - SOCK_CLOEXEC：给新 fd 打上 close-on-exec（FD_CLOEXEC），
///     效果与 open(2) 的 O_CLOEXEC 一致。
pub fn sys_socket(domain: usize, types: i32, protocol: usize) -> SysResult {
    if !(1..=255).contains(&domain) {
        return Err(SysError::EAFNOSUPPORT);
    }
    log::info!(
        "[sys_socket] domain: {:?}, types: {:?}, protocol: {:?}",
        domain,
        types,
        protocol
    );
    let family = SaFamily::try_from(domain as u16)?;
    let net_namespace = current_task().ok_or(SysError::ESRCH)?.network_namespace();
    // A newly created network namespace owns an isolated AF_UNIX registry but
    // no physical/virtio interface.  Until an interface-move control plane is
    // implemented, exposing the initial namespace's IP, packet or netlink
    // backend would be a cross-namespace leak; fail explicitly instead.
    if net_namespace.id() != 1
        && matches!(
            family,
            SaFamily::AfInet | SaFamily::AfInet6 | SaFamily::Netlink | SaFamily::Packet
        )
    {
        return Err(SysError::ENETUNREACH);
    }
    // ★ P0 重构：解析纯净的 socket type 之前，得先把附带的 SOCK_* 位剥离。
    // 之前的实现直接把带着 SOCK_CLOEXEC/SOCK_NONBLOCK 的值丢给 SocketType::try_from，
    // 结果合法的 socket(domain, type | flags, protocol) 被误当成 EINVAL。
    let want_nonblock = types & SOCK_NONBLOCK != 0;
    let want_cloexec = types & SOCK_CLOEXEC != 0;
    // 把“是否置位 → 对应 OpenFlags”收成一张小表，按位或折叠出最终的打开标志。
    let open_flags = [
        (want_nonblock, OpenFlags::O_NONBLOCK),
        (want_cloexec, OpenFlags::O_CLOEXEC),
    ]
    .into_iter()
    .filter(|&(enabled, _)| enabled)
    .fold(OpenFlags::empty(), |acc, (_, bit)| acc | bit);
    let bare_type = types & !(SOCK_NONBLOCK | SOCK_CLOEXEC);

    let kind = SocketType::try_from(bare_type)?;
    match family {
        SaFamily::AfInet | SaFamily::AfInet6 => {
            // IP RAW data path is not implemented; never disguise it as TCP.
            if kind == SocketType::RAW {
                return Err(SysError::EPROTONOSUPPORT);
            }
            Protocol::try_from(protocol)?;
            protocol_check(protocol as u8, kind)?;
        }
        SaFamily::AfUnix => {
            if protocol != 0
                || !matches!(
                    kind,
                    SocketType::STREAM | SocketType::DGRAM | SocketType::SEQPACKET
                )
            {
                return Err(SysError::EPROTONOSUPPORT);
            }
        }
        SaFamily::Netlink => {
            if !matches!(kind, SocketType::RAW | SocketType::DGRAM) {
                return Err(SysError::EPROTONOSUPPORT);
            }
            if !matches!(protocol, 0 | 4) {
                return Err(SysError::EPROTONOSUPPORT);
            }
        }
        SaFamily::Alg => {
            if protocol != 0 || kind != SocketType::SEQPACKET {
                return Err(SysError::EPROTONOSUPPORT);
            }
        }
        SaFamily::Packet => {
            // Expose the SOL_PACKET control plane without pretending a packet
            // data/ring backend exists. Linux passes the Ethernet protocol in
            // network byte order, so every u16 value (including zero) is a
            // valid creation-time selector.
            if !matches!(kind, SocketType::RAW | SocketType::DGRAM) || protocol > u16::MAX as usize
            {
                return Err(SysError::EPROTONOSUPPORT);
            }
        }
        _ => {
            Protocol::try_from(protocol)?;
            protocol_check(protocol as u8, kind)?;
        }
    }

    let entry = FdInfo::new(
        Arc::new(socket::Socket::new(
            family,
            kind,
            want_nonblock,
            protocol as u8,
        )),
        open_flags.into(),
    );
    let cur = current_task().unwrap().clone();
    let mut pending = Some(entry);
    let fd_result = cur.with_mut_fd_table(|tbl| tbl.alloc_and_install(&mut pending));
    drop(pending);
    let new_fd = fd_result?;
    log::info!("[sys_socket]socket types:{:?}, fd: {}", kind, new_fd);
    let outcome = Ok(new_fd as isize);
    log::info!("[sys_socket] EXIT -> {:?}", outcome);
    outcome
}
/// 把一个本地名字（地址）绑定到套接字上
pub fn sys_bind(fd: usize, addr: usize, addr_len: usize) -> SysResult {
    log::info!(
        "[sys_bind] fd: {}, addr: {:#?}, addr_len: {}",
        fd,
        addr,
        addr_len
    );
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    if addr_len <= 3 {
        return Err(SysError::EINVAL);
    }
    let cur = current_task().unwrap().clone();
    let local_endpoint = sockaddr_reader(addr, addr_len, &cur)?;
    log::info!("[sys_bind] local_addr's port is: {}", unsafe {
        local_endpoint.ipv4
    });
    let sock_obj = lookup_socket(&cur, fd)?;
    if sock_obj.domain == SaFamily::Packet {
        return Err(SysError::EOPNOTSUPP);
    }

    log::info!(
        "[sys_bind] socket_file_type {:#?}, fd_type {:#?}",
        sock_obj.sk_type,
        fd
    );
    let req_family = SaFamily::try_from(unsafe { local_endpoint.family })?;
    let family_ok = sock_obj.domain == req_family || sock_obj.domain == SaFamily::Rds;
    if !family_ok {
        return Err(SysError::EAFNOSUPPORT);
    }
    if matches!(sock_obj.domain, SaFamily::AfInet | SaFamily::AfInet6) {
        let endpoint = local_endpoint.into_endpoint()?;
        if endpoint.port != 0
            && endpoint.port < 1024
            && cur.euid() != 0
            && !cur.has_capability(crate::task::cap::CapSet::NetBindService)
        {
            return Err(SysError::EACCES);
        }
        match sock_obj.get_bind_device().as_deref() {
            Some("lo") if !endpoint.addr.is_loopback() && !endpoint.addr.is_unspecified() => {
                return Err(SysError::EADDRNOTAVAIL);
            }
            Some("eth0") if endpoint.addr.is_loopback() => return Err(SysError::EADDRNOTAVAIL),
            _ => {}
        }
    }

    if sock_obj.domain == SaFamily::AfUnix {
        let address = unix_address_from_sockaddr(unsafe { local_endpoint.unix }, addr_len, &cur)?;
        let Sock::Unix(unix) = &sock_obj.sk else {
            return Err(SysError::EINVAL);
        };
        let credentials = current_socket_credentials(&cur);
        match &address {
            UnixAddress::Path(path) => {
                let existing = global_find_dentry(path)?;
                if !existing.is_negative() {
                    return Err(SysError::EADDRINUSE);
                }
                let parent = existing.parent().ok_or(SysError::ENOENT)?;
                crate::syscall::landlock::check_parent(
                    &cur,
                    &parent,
                    crate::syscall::landlock::ACCESS_FS_MAKE_SOCK,
                )?;
                // An unlinked, still-open old listener may retain its private
                // address object; pathname reuse is legal once the VFS name is gone.
                unix.bind(address.clone(), credentials, true)?;
                // The first negative lookup happened before taking the AF_UNIX
                // name reservation.  Revalidate afterwards: another binder may
                // have published and committed in that interval.  rollback_bind
                // restores that displaced owner instead of orphaning it.
                let reserved_path = match global_find_dentry(path) {
                    Ok(reserved_path) => reserved_path,
                    Err(error) => {
                        unix.rollback_bind();
                        return Err(error);
                    }
                };
                if !reserved_path.is_negative() {
                    unix.rollback_bind();
                    return Err(SysError::EADDRINUSE);
                }
                let published = CNXFS::open_or_create_file(path, InodeMode::SOCKET);
                if let Err(error) = published {
                    unix.rollback_bind();
                    return Err(error);
                }
                let bound = match global_find_dentry(path) {
                    Ok(bound) => bound,
                    Err(error) => {
                        unix.rollback_bind();
                        return Err(error);
                    }
                };
                if bound
                    .inode()
                    .is_none_or(|inode| inode.inode_type() != InodeMode::SOCKET)
                {
                    unix.rollback_bind();
                    return Err(SysError::EADDRINUSE);
                }
                unix.commit_path_bind();
            }
            UnixAddress::Abstract(_) => unix.bind(address, credentials, false)?,
        }
    } else if sock_obj.domain != SaFamily::Alg {
        sock_obj.sk.bind(fd, local_endpoint)?;
    } else {
        if sock_obj.get_is_af_alg() {
            return Err(SysError::EINVAL);
        }
        let alg_addr = unsafe { local_endpoint.alg };
        alg_addr.check_alg()?;
        if alg_addr.salg_feat != 0 || alg_addr.salg_mask != 0 {
            return Err(SysError::EOPNOTSUPP);
        }
        *sock_obj.socket_af_alg.lock() = Some(alg_addr);
        let cipher_kind = AlgType::from_bytes(&alg_addr.salg_type)?;
        let cipher_name = alg_addr.get_name()?.to_string();
        *sock_obj.alg_instance.lock() =
            Some(AlgInstance::new_without_key(cipher_kind, cipher_name));
        sock_obj.set_is_af_alg(true);
    }
    let outcome = Ok(0);
    log::info!("[sys_bind] EXIT -> {:?}", outcome);
    outcome
}

/// 让 `sockfd` 所指的流式套接字进入被动（监听）模式，
/// 此后它可以接收其他主动套接字向它发起的连接请求。
pub fn sys_listen(fd: usize, backlog: usize) -> SysResult {
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    let cur = current_task().unwrap().clone();
    let socket = lookup_socket(&cur, fd)?;
    if socket.domain == SaFamily::Packet {
        return Err(SysError::EOPNOTSUPP);
    }
    socket.sk.listen(backlog)?;
    let outcome = Ok(0);
    log::info!("[sys_listen] EXIT -> {:?}", outcome);
    outcome
}

/// 把文件描述符 `sockfd` 所引用的主动套接字连接到 `addr` 给出的地址。
/// `addr` 是一个指向 `sockaddr` 结构的指针，里面装着对端套接字的地址；
/// `addrlen` 则给出该结构的大小。
pub async fn sys_connect(fd: usize, addr: usize, addr_len: usize) -> SysResult {
    log::info!("[sys_connect] ENTER fd={} addr_len={}", fd, addr_len);
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    let cur = current_task().unwrap().clone();
    let sock_obj = lookup_socket(&cur, fd)?;
    if sock_obj.domain == SaFamily::Packet {
        return Err(SysError::EOPNOTSUPP);
    }
    // AF_UNSPEC disconnects a connected datagram socket. Read only the family
    // first: sockaddr_reader rejects AF_UNSPEC because it is not a concrete
    // destination address.
    if addr_len >= core::mem::size_of::<u16>() {
        let family = read_val::<u16>(addr)?;
        if family == SaFamily::Unspec as u16 {
            return match &sock_obj.sk {
                Sock::UDP(udp) => {
                    udp.disconnect();
                    Ok(0)
                }
                Sock::Unix(unix) if unix.is_datagram() => unix.disconnect().map(|_| 0),
                _ => Err(SysError::EAFNOSUPPORT),
            };
        }
    }
    let peer_endpoint = sockaddr_reader(addr, addr_len, &cur).map_err(|error| {
        if sock_obj.domain == SaFamily::AfInet6 && error == SysError::EADDRNOTAVAIL {
            SysError::ENETUNREACH
        } else {
            error
        }
    })?;
    let requested_family = SaFamily::try_from(unsafe { peer_endpoint.family })?;
    if requested_family != sock_obj.domain {
        return Err(SysError::EAFNOSUPPORT);
    }
    log::info!("[sys_connect] remote_addr is: {}", unsafe {
        peer_endpoint.ipv4
    });
    log::info!("[sys_connect] socket_file_type {:#?}", sock_obj.sk_type);

    if sock_obj.domain == SaFamily::AfUnix {
        let address = unix_address_from_sockaddr(unsafe { peer_endpoint.unix }, addr_len, &cur)?;
        if let UnixAddress::Path(path) = &address {
            let dentry = global_find_dentry(path)?;
            if dentry.is_negative() {
                return Err(SysError::ENOENT);
            }
            if dentry
                .inode()
                .is_none_or(|inode| inode.inode_type() != InodeMode::SOCKET)
            {
                return Err(SysError::ECONNREFUSED);
            }
        }
        let Sock::Unix(unix) = &sock_obj.sk else {
            return Err(SysError::EINVAL);
        };
        let nonblocking = sock_obj.flags().contains(OpenFlags::O_NONBLOCK);
        let result = unix
            .connect(address, current_socket_credentials(&cur), nonblocking)
            .await;
        if result.is_ok() && sock_obj.get_passcred() {
            unix.set_passcred(true);
        }
        return match result {
            Err(SysError::EAGAIN) if nonblocking => Err(SysError::EINPROGRESS),
            result => result.map(|_| 0),
        };
    }

    // ★[A1] 阻塞 connect 必须可被未屏蔽信号打断。原先是裸 await:既不 set_interruptable() 也不
    //   set_wake_up_sigs(),task/signal.rs 的 should_wake 两个条件全不成立 → `timeout N` 发来的
    //   SIGTERM 唤不醒 parked 在三次握手等待里的任务,只能等外层 SIGKILL 烧满整个超时。
    //   写法照抄同文件 sys_recvfrom(:483)/sys_recvmsg 的 interruptible_await。
    //   Linux 语义:被信号打断的 connect 返回 EINTR(连接仍在后台继续建立,由 SA_RESTART/重试处理)。
    let peer_endpoint = peer_endpoint.into_endpoint().map_err(|error| {
        if sock_obj.domain == SaFamily::AfInet6 && error == SysError::EADDRNOTAVAIL {
            SysError::ENETUNREACH
        } else {
            error
        }
    })?;
    validate_inet_destination(&sock_obj, peer_endpoint)?;
    sock_obj.reset_connect_error();
    match crate::task::signal::interruptible_await(sock_obj.sk.connect(peer_endpoint)).await {
        Ok(Ok(())) => {}
        // Linux 对非阻塞 TCP connect 的“握手已经启动、尚未完成”使用
        // EINPROGRESS。底层 net_retry 以 EAGAIN 表示本轮尚未就绪；这个内部
        // 状态不能直接泄漏到 ABI，否则 Dropbear 等客户端会把正在进行的
        // 连接当作立即失败并 close，在线路上表现为 SYN/SYN-ACK/ACK 后立刻 FIN。
        Ok(Err(SysError::EAGAIN)) => return Err(SysError::EINPROGRESS),
        Ok(Err(err)) => return Err(err),
        Err(()) => return Err(SysError::EINTR),
    }
    let outcome = Ok(0);
    log::info!("[sys_connect] EXIT -> {:?}", outcome);
    outcome
}

/// 从套接字 `sockfd` 上取走一个已就绪、可被受理的连接。
/// 参数 `addr` 是指向 `sockaddr` 结构的指针，用于回填对端套接字的地址；
/// `addrlen` 则指向一个整数，用于回填该结构的尺寸。
///
/// 这里的 `sockfd` 应当是一个以 `SOCK_STREAM` 类型建立的套接字，
/// 它已经通过 `bind` 绑定到了本地地址，并在 `listen` 系统调用之后处于监听状态。
///
/// `accept` 作用在正监听入站连接的套接字上：它从待处理连接队列里
/// 取出排在最前面的那条连接请求，为该连接新建一个套接字，并返回指向
/// 这个新套接字的文件描述符。这个新建的套接字通常处于 `ESTABLISHED` 态。

pub async fn sys_accept(fd: usize, addr: usize, addr_len: usize) -> SysResult {
    sys_accept4(fd, addr, addr_len, 0).await
}

pub async fn sys_accept4(fd: usize, addr: usize, addr_len: usize, flags: usize) -> SysResult {
    log::info!("[sys_accept4] ENTER fd={} flags={}", fd, flags);
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    if flags & !((SOCK_NONBLOCK | SOCK_CLOEXEC) as usize) != 0 {
        return Err(SysError::EINVAL);
    }
    let inherit_nonblock = flags & SOCK_NONBLOCK as usize != 0;
    let inherit_cloexec = flags & SOCK_CLOEXEC as usize != 0;

    // ★ SMP 修复：这里必须拿到 owned Arc。否则跨过下面的 .await 之后，per-cpu 的 current
    //   槽位可能已经被切换走，对 task 的借用会落到另一个任务上（出现野地址 panic 即源于此）。
    let cur = current_task().unwrap().clone();
    let listen_file = cur.with_fd_table(|table| table.get_file(fd))?;
    if listen_file.flags().contains(OpenFlags::O_PATH) {
        return Err(SysError::EBADF);
    }

    let listen_sock = listen_file
        .downcast_arc::<socket::Socket>()
        .map_err(|_| SysError::ENOTSOCK)?;
    if listen_sock.domain == SaFamily::Alg {
        let spawned = listen_sock.accept_alg()?;
        let flags = if inherit_cloexec {
            FdFlags::CLOEXEC
        } else {
            listen_sock.file_inner.flags.lock().clone().into()
        };
        let mut pending = Some(FdInfo::new(Arc::new(spawned), flags));
        let fd_result = cur.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
        drop(pending);
        let fresh_fd = fd_result?;
        log::warn!("[accept_alg] new_fd: {}", fresh_fd);
        return Ok(fresh_fd as isize);
    }
    // accept 期间设为可中断，允许 sig_kill 与 sig_stop 打断
    cur.set_interruptable();
    let saved_mask = cur.sig_manager.lock().blocked_sigs;
    cur.set_wake_up_sigs(!saved_mask);
    let listener_nonblocking = listen_sock.flags().contains(OpenFlags::O_NONBLOCK);
    let accept_outcome = listen_sock.sk.accept(listener_nonblocking).await;
    cur.set_running();
    let conn_sk = accept_outcome?;
    log::info!("get accept correct");
    let peer_addr = conn_sk.peer_addr()?;
    // 写回到用户指针
    let peer_addr = unsafe {
        if listen_sock.domain == SaFamily::AfInet6 && peer_addr.family == SaFamily::AfInet as u16 {
            SockAddr::from_endpoint_for_family(peer_addr.ipv4.into(), listen_sock.domain)
        } else {
            peer_addr
        }
    };
    sockaddr_writer(&cur, addr, addr_len, peer_addr)?;

    if inherit_nonblock {
        conn_sk.set_nonblocking();
    }
    let conn_socket = Arc::new(socket::Socket::from_another(&listen_sock, conn_sk));
    if listen_sock.get_passcred() {
        conn_socket.set_passcred(true);
    }
    if inherit_nonblock {
        conn_socket
            .file_inner
            .flags
            .lock()
            .insert(OpenFlags::O_NONBLOCK);
    }
    let entry = FdInfo::new(
        conn_socket,
        if inherit_cloexec {
            FdFlags::CLOEXEC
        } else {
            FdFlags::empty()
        },
    );
    let mut pending = Some(entry);
    let fd_result = cur.with_mut_fd_table(|t| t.alloc_and_install(&mut pending));
    drop(pending);
    let fresh_fd = fd_result?;
    let outcome = Ok(fresh_fd as isize);
    log::info!("[sys_accept4] EXIT -> {:?}", outcome);
    outcome
}

/// send()、sendto() 与 sendmsg() 这几个系统调用都用于
/// 把一条消息发往另一个套接字。
pub async fn sys_sendto(
    fd: usize,
    buf: usize,
    len: usize,
    flags: usize,
    addr: usize,
    addr_len: usize,
) -> SysResult {
    log::info!("[sys_sendto] ENTER fd={} len={} addr={}", fd, len, addr);
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    if buf == 0 && len != 0 {
        return Err(SysError::EFAULT);
    }
    if len > 1024 * 1024 {
        return Err(SysError::EMSGSIZE);
    }
    log::info!("addr is {}, addr_len is {}", addr, addr_len);
    let cur = current_task().unwrap().clone();
    let user_buf = reader_slice::<u8>(buf, len)?;
    let mut payload = try_kernel_bytes(len)?;
    payload.copy_from_slice(user_buf.to_ref());
    drop(user_buf);
    let sock_obj = lookup_socket(&cur, fd)?;
    if sock_obj.domain == SaFamily::Packet {
        return Err(SysError::EOPNOTSUPP);
    }

    if sock_obj.domain == SaFamily::Alg {
        if addr != 0 {
            return Err(SysError::EISCONN);
        }
        let msg_flags = MsgFlags::from_bits(flags as u32).ok_or(SysError::EINVAL)?;
        return alg_submit(
            &sock_obj,
            &payload,
            &[],
            msg_flags.contains(MsgFlags::MSG_MORE),
        );
    }

    if sock_obj.domain == SaFamily::AfUnix {
        let Sock::Unix(unix) = &sock_obj.sk else {
            return Err(SysError::EINVAL);
        };
        if !unix.is_datagram() {
            if addr != 0 {
                return Err(SysError::EISCONN);
            }
            let sent =
                crate::task::signal::interruptible_await(unix.send_with_ancillary(&payload, None))
                    .await
                    .map_err(|_| SysError::EINTR)??;
            return Ok(sent as isize);
        }
        let msg_flags = MsgFlags::from_bits(flags as u32).ok_or(SysError::EINVAL)?;
        let destination = if addr == 0 {
            None
        } else {
            let raw = sockaddr_reader(addr, addr_len, &cur)?;
            let address = unix_address_from_sockaddr(unsafe { raw.unix }, addr_len, &cur)?;
            if let UnixAddress::Path(path) = &address {
                let dentry = global_find_dentry(path)?;
                if dentry.is_negative() {
                    return Err(SysError::ENOENT);
                }
                if dentry
                    .inode()
                    .is_none_or(|inode| inode.inode_type() != InodeMode::SOCKET)
                {
                    return Err(SysError::ECONNREFUSED);
                }
            }
            Some(address)
        };
        let sent = crate::task::signal::interruptible_await(unix.send_datagram(
            &payload,
            None,
            destination,
            current_socket_credentials(&cur),
            msg_flags.contains(MsgFlags::MSG_DONTWAIT)
                || sock_obj.flags().contains(OpenFlags::O_NONBLOCK),
        ))
        .await
        .map_err(|_| SysError::EINTR)??;
        return Ok(sent as isize);
    }

    // STREAM 已建连，附带目标地址即 EISCONN；DGRAM/RAW 则把地址解析成可选目的端点。
    let dest_ep = match sock_obj.domain {
        SaFamily::Netlink => {
            if addr != 0 {
                let destination = sockaddr_reader(addr, addr_len, &cur)?;
                if unsafe { destination.netlink.port_id } != 0 {
                    return Err(SysError::ECONNREFUSED);
                }
            }
            None
        }
        _ => match sock_obj.sk_type {
            SocketType::STREAM if addr != 0 => return Err(SysError::EISCONN),
            SocketType::STREAM => None,
            SocketType::DGRAM | SocketType::RAW if addr != 0 => {
                Some(read_inet_destination(&sock_obj, addr, addr_len, &cur)?)
            }
            SocketType::DGRAM | SocketType::RAW => None,
            // RDM/SEQPACKET/DCCP/PACKET do not share the TCP/UDP send path.
            // A userspace-selected socket type must never panic the kernel.
            _ => return Err(SysError::EOPNOTSUPP),
        },
    };
    if let Some(endpoint) = dest_ep {
        validate_inet_destination(&sock_obj, endpoint)?;
    }

    // ★[A1] 原实现只有 `cur.set_interruptable()`、【缺 set_wake_up_sigs()】——wake_sigs 为空集时
    //   should_wake 的第一个条件恒假,SIGTERM 照样唤不醒 parked 在 tx_buf 满等待里的发送方。
    //   改用 interruptible_await(它内部 set_interruptable + set_wake_up_sigs(!blocked) + 收尾
    //   set_running,与 accept4:383/385/387 手写的那三行等价且不会漏),与 sys_recvfrom 完全同款。
    //   注:signal 胜出时整个 send future 被丢弃,已入 tx_buf 的字节数无从回传,故一律 EINTR;
    //   这与本内核 socket send "要么整段成功要么错误"的既有约定一致(TcpSock::send 的部分写在
    //   net_retry 内部就地续传,不会把部分计数漏到这一层)。
    let send_result =
        match crate::task::signal::interruptible_await(sock_obj.sk.send(&payload, dest_ep)).await {
            Ok(res) => res,
            Err(()) => Err(SysError::EINTR),
        };
    let sent_bytes = send_result?;
    let outcome = Ok(sent_bytes as isize);
    log::info!("[sys_sendto] EXIT -> {:?}", outcome);
    outcome
}

/// recvfrom() 用于从连接型或非连接型套接字上接收一条消息。
/// 它常配合非连接型套接字使用，因为它能让应用拿到所收数据的源地址。
pub async fn sys_recvfrom(
    sockfd: usize,
    buf: usize,
    len: usize,
    flags: usize,
    addr: usize,
    addrlen: usize,
) -> SysResult {
    log::info!("[sys_recvfrom] ENTER sockfd={} len={}", sockfd, len);
    if (sockfd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    log::info!(
        "sys_recvfrom sockfd: {}, buf: {:#x}, len: {}, flags: {:#x}, addr: {:#x}, addrlen: {}",
        sockfd,
        buf,
        len,
        flags,
        addr,
        addrlen
    );
    let cur = current_task().unwrap().clone();
    let sock_obj = lookup_socket(&cur, sockfd)?;
    let msg_flags = MsgFlags::from_bits(flags as u32).ok_or(SysError::EINVAL)?;
    let nonblocking = msg_flags.contains(MsgFlags::MSG_DONTWAIT)
        || sock_obj.flags().contains(OpenFlags::O_NONBLOCK);
    if sock_obj.domain == SaFamily::Packet {
        return Err(SysError::EOPNOTSUPP);
    }
    // ★[抗OOM] 收缓冲大小由用户 len 决定：改用 fallible 分配，分配不出时回 ENOMEM 而非触发
    //   全局 alloc_error_handler panic 崩内核（旧 `Vec::with_capacity(len)` 递个 128MiB 就崩）。
    //   保留 set_len 快路径不清零：recv 只写入、随后仅读回 got 字节，热路径零额外开销、语义不变。
    let mut staging: Vec<u8> = Vec::new();
    staging.try_reserve_exact(len).map_err(|_| {
        log::info!("[sys_recvfrom] alloc {len} bytes failed -> ENOMEM",);
        SysError::ENOMEM
    })?;
    unsafe {
        staging.set_len(len);
    }
    if sock_obj.domain == SaFamily::Alg {
        if addr != 0 || addrlen != 0 {
            return Err(SysError::EOPNOTSUPP);
        }
        let received = sock_obj
            .alg_request
            .lock()
            .read_output(&mut staging, msg_flags.contains(MsgFlags::MSG_PEEK))?;
        let landing = writer_slice::<u8>(buf, received)?;
        landing.to_mut()[..received].copy_from_slice(&staging[..received]);
        return Ok(received as isize);
    }
    if let Sock::Unix(unix) = &sock_obj.sk {
        if unix.is_datagram() {
            loop {
                let received = crate::task::signal::interruptible_await(unix.recv_datagram(
                    &mut staging,
                    msg_flags.contains(MsgFlags::MSG_PEEK),
                    nonblocking,
                ))
                .await
                .map_err(|_| SysError::EINTR)??;
                let admitted = sock_obj.filter_received(&staging[..received.copied]);
                if admitted == 0 && received.message_len != 0 {
                    // A rejected MSG_PEEK datagram remains at queue head, so
                    // retrying would spin forever. Nonblocking callers also
                    // observe that no admissible packet is currently ready.
                    if nonblocking || msg_flags.contains(MsgFlags::MSG_PEEK) {
                        return Err(SysError::EAGAIN);
                    }
                    continue;
                }
                unix_sockaddr_writer(&cur, addr, addrlen, received.source.as_ref())?;
                if admitted != 0 {
                    let landing = writer_slice::<u8>(buf, admitted)?;
                    landing.to_mut()[..admitted].copy_from_slice(&staging[..admitted]);
                }
                let returned = if msg_flags.contains(MsgFlags::MSG_TRUNC) {
                    received.message_len.min(admitted)
                } else {
                    admitted
                };
                return Ok(returned as isize);
            }
        }
    }
    // ★[丢唤醒根治·jobserver 停机链] 阻塞 recv 必须可被信号打断:jobserver-rs 的 HelperThread
    //   停机协议=先 pthread_kill(SIGUSR1) 打断阻塞读(EINTR)再 pthread_join。此前裸
    //   set_interruptable+await:唤醒集没设(SIGUSR1 不唤醒)、future 也不查信号(醒了也只会 re-park)
    //   → helper 永远卡在 recvfrom → rustc 主线程 join 永挂 → cargo 等不到子进程 → SMP 编译
    //   全局死锁(0/237)。interruptible_await 与 pipe/socketpair read 同款:信号胜出→EINTR。
    let (got, src_ep) = loop {
        let receive = match &sock_obj.sk {
            Sock::TCP(tcp) if msg_flags.contains(MsgFlags::MSG_PEEK) => {
                crate::task::signal::interruptible_await(tcp.recv_peek(&mut staging)).await
            }
            _ => crate::task::signal::interruptible_await(sock_obj.sk.recv(&mut staging)).await,
        };
        let (received, src_ep) = match receive {
            Ok(r) => r?,
            Err(()) => return Err(SysError::EINTR),
        };
        let admitted = sock_obj.filter_received(&staging[..received]);
        if admitted == 0 && received != 0 {
            if nonblocking || msg_flags.contains(MsgFlags::MSG_PEEK) {
                return Err(SysError::EAGAIN);
            }
            continue;
        }
        break (admitted, src_ep);
    };
    // 先回填源地址，再把收到的字节拷贝进用户缓冲。
    let source_addr = if matches!(sock_obj.domain, SaFamily::AfUnix | SaFamily::Netlink) {
        sock_obj
            .sk
            .peer_addr()
            .unwrap_or_else(|_| SockAddr::unnamed_unix())
    } else {
        SockAddr::from_endpoint_for_family(src_ep, sock_obj.domain)
    };
    sockaddr_writer(&cur, addr, addrlen, source_addr)?;
    let landing = writer_slice::<u8>(buf, got)?;
    landing.to_mut()[..got].copy_from_slice(&staging[..got]);
    #[cfg(feature = "field_trace")]
    if msg_flags.contains(MsgFlags::MSG_PEEK) {
        crate::println!(
            "[WGET_SYSCALL_PROBE] op=recvfrom tid={} fd={} flags={:#x} requested={} returned={} peek=true",
            cur.gettid(),
            sockfd,
            flags,
            len,
            got,
        );
    }
    let outcome = Ok(got as isize);
    log::info!("[sys_recvfrom] EXIT -> {:?}", outcome);
    outcome
}
/// 返回 `sockfd` 对应套接字的本地地址。
pub fn sys_getsockname(fd: usize, addr: usize, addr_len: usize) -> SysResult {
    log::info!("[sys_getsockname] ENTER fd={}", fd);
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    if addr == 0 {
        return Err(SysError::EFAULT);
    }
    log::info!(
        "sys_getsockname fd: {}, addr: {:#x}, addr_len: {}",
        fd,
        addr,
        addr_len
    );
    let cur = current_task().unwrap().clone();
    let socket = lookup_socket(&cur, fd)?;
    if let Sock::Unix(unix) = &socket.sk {
        let address = unix.local_address();
        unix_sockaddr_writer(&cur, addr, addr_len, address.as_ref())?;
        return Ok(0);
    }
    let self_addr = socket.sk.local_addr()?;
    let self_addr = unsafe {
        if socket.domain == SaFamily::AfInet6 && self_addr.family == SaFamily::AfInet as u16 {
            SockAddr::from_endpoint_for_family(self_addr.ipv4.into(), socket.domain)
        } else {
            self_addr
        }
    };
    // 写回到用户指针
    sockaddr_writer(&cur, addr, addr_len, self_addr)?;
    let outcome = Ok(0);
    log::info!("[sys_getsockname] EXIT -> {:?}", outcome);
    outcome
}

/// 返回文件描述符 `sockfd` 对应套接字的对端地址
pub fn sys_getpeername(fd: usize, addr: usize, addr_len: usize) -> SysResult {
    log::info!("[sys_getpeername] ENTER fd={}", fd);
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    let cur = current_task().unwrap().clone();
    let socket = lookup_socket(&cur, fd)?;
    if let Sock::Unix(unix) = &socket.sk {
        let address = unix.peer_address()?;
        unix_sockaddr_writer(&cur, addr, addr_len, address.as_ref())?;
        return Ok(0);
    }
    let remote_addr = socket.sk.peer_addr()?;
    let remote_addr = unsafe {
        if socket.domain == SaFamily::AfInet6 && remote_addr.family == SaFamily::AfInet as u16 {
            SockAddr::from_endpoint_for_family(remote_addr.ipv4.into(), socket.domain)
        } else {
            remote_addr
        }
    };
    log::info!("Get peer address of socket: {:?}", remote_addr);
    // 写回到用户指针
    sockaddr_writer(&cur, addr, addr_len, remote_addr)?;
    Ok(0)
}
#[allow(missing_docs)]
#[repr(usize)]
pub enum SocketLevel {
    /// 用于 TCP 的占位协议层
    IpprotoIp = 0,
    /// 套接字本身这一层
    SolSocket = 1,
    IpprotoTcp = 6,
    IpprotoIpv6 = 41,
    /// packet 套接字层
    SolPacket = 263,
    /// 设置加密算法密钥
    SolAlg = 279,
}

///给每一个 level 配一个对应的选项枚举
#[repr(usize)]
#[allow(non_camel_case_types)]
pub enum IpOption {
    //指定组播数据从哪个本地网络接口发出
    IP_MULTICAST_IF = 32,
    //设定组播数据包的 TTL，借此限定它能传播多远
    IP_MULTICAST_TTL = 33,
    ///决定组播数据是否在本机环回
    /// 置 1：本机上的接收套接字也能收到自己发出的组播数据。
    /// 置 0：发出的数据不环回，只有别的主机能收到。
    IP_MULTICAST_LOOP = 34,
    ///加入某个组播组，开始接收发往该组地址的数据
    IP_ADD_MEMBERSHIP = 35,
    IP_DROP_MEMBERSHIP = 36,
    IP_UNBLOCK_SOURCE = 37,
    IP_BLOCK_SOURCE = 38,
    IP_ADD_SOURCE_MEMBERSHIP = 39,
    IP_DROP_SOURCE_MEMBERSHIP = 40,
    IP_PKTINFO = 8,
    /// Linux extended IPv4 error reporting.  RyOS already returns synchronous
    /// transmit failures from the transport; this flag records the remaining
    /// per-socket ABI state used by netperf and similar tools.
    IP_RECVERR = 11,
    MCAST_JOIN_GROUP = 42,
    MCAST_BLOCK_SOURCE = 43,
    MCAST_UNBLOCK_SOURCE = 44,
    MCAST_LEAVE_GROUP = 45,
    MCAST_JOIN_SOURCE_GROUP = 46,
    MCAST_LEAVE_SOURCE_GROUP = 47,
}

impl TryFrom<usize> for IpOption {
    type Error = SysError;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        // 选项号 → 构造器 的表驱动；命中后调用对应构造器产出枚举值。
        let builders: [(usize, fn() -> Self); 17] = [
            (32, || IpOption::IP_MULTICAST_IF),
            (33, || IpOption::IP_MULTICAST_TTL),
            (34, || IpOption::IP_MULTICAST_LOOP),
            (35, || IpOption::IP_ADD_MEMBERSHIP),
            (36, || IpOption::IP_DROP_MEMBERSHIP),
            (37, || IpOption::IP_UNBLOCK_SOURCE),
            (38, || IpOption::IP_BLOCK_SOURCE),
            (39, || IpOption::IP_ADD_SOURCE_MEMBERSHIP),
            (40, || IpOption::IP_DROP_SOURCE_MEMBERSHIP),
            (8, || IpOption::IP_PKTINFO),
            (11, || IpOption::IP_RECVERR),
            (42, || IpOption::MCAST_JOIN_GROUP),
            (43, || IpOption::MCAST_BLOCK_SOURCE),
            (44, || IpOption::MCAST_UNBLOCK_SOURCE),
            (45, || IpOption::MCAST_LEAVE_GROUP),
            (46, || IpOption::MCAST_JOIN_SOURCE_GROUP),
            (47, || IpOption::MCAST_LEAVE_SOURCE_GROUP),
        ];
        for (code, make) in builders {
            if code == value {
                return Ok(make());
            }
        }
        Err(SysError::EINVAL)
    }
}

impl IpOption {
    pub fn set(&self, socket: &crate::net::socket::Socket, opt: &[u8]) -> SockResult<isize> {
        if socket.domain != SaFamily::AfInet {
            return Err(SysError::ENOPROTOOPT);
        }
        let read_int = || -> SockResult<i32> {
            let bytes = opt.get(..4).ok_or(SysError::EINVAL)?;
            Ok(i32::from_ne_bytes(bytes.try_into().unwrap()))
        };
        match self {
            IpOption::IP_MULTICAST_IF => {
                if !matches!(socket.sk, Sock::UDP(_)) {
                    return Err(SysError::ENOPROTOOPT);
                }
                if !matches!(opt.len(), 4 | 8 | 12) {
                    return Err(SysError::EINVAL);
                }
                let raw = u32::from_ne_bytes(opt[..4].try_into().unwrap());
                if raw != 0 {
                    let requested = Ipv4Address::new(opt[0], opt[1], opt[2], opt[3]);
                    let local = crate::net::get_backend()
                        .net_config_snapshot()
                        .ok_or(SysError::ENODEV)?
                        .local_ip;
                    if requested != local && !requested.is_loopback() {
                        return Err(SysError::EADDRNOTAVAIL);
                    }
                }
                socket.set_multicast_if(raw);
                Ok(0)
            }
            IpOption::IP_MULTICAST_TTL => {
                if !matches!(socket.sk, Sock::UDP(_)) {
                    return Err(SysError::ENOPROTOOPT);
                }
                let value = if opt.len() == 1 {
                    opt[0] as i32
                } else {
                    read_int()?
                };
                if !(0..=u8::MAX as i32).contains(&value) {
                    return Err(SysError::EINVAL);
                }
                socket.set_multicast_ttl(value as u8);
                if let Sock::UDP(udp) = &socket.sk {
                    udp.set_ttl(value as u8)?;
                }
                Ok(0)
            }
            IpOption::IP_MULTICAST_LOOP => {
                if !matches!(socket.sk, Sock::UDP(_)) {
                    return Err(SysError::ENOPROTOOPT);
                }
                let value = if opt.len() == 1 {
                    opt[0] as i32
                } else {
                    read_int()?
                };
                socket.set_multicast_loop(value != 0);
                Ok(0)
            }
            IpOption::IP_RECVERR => {
                socket.set_ip_recv_error(read_int()? != 0);
                Ok(0)
            }
            // There is no multicast-MAC subscription or receive demultiplexer.
            // Returning success would leave applications waiting for packets
            // that can never arrive, so membership requests fail explicitly.
            IpOption::IP_ADD_MEMBERSHIP
            | IpOption::IP_DROP_MEMBERSHIP
            | IpOption::IP_UNBLOCK_SOURCE
            | IpOption::IP_BLOCK_SOURCE
            | IpOption::IP_ADD_SOURCE_MEMBERSHIP
            | IpOption::IP_DROP_SOURCE_MEMBERSHIP
            | IpOption::MCAST_JOIN_GROUP
            | IpOption::MCAST_BLOCK_SOURCE
            | IpOption::MCAST_UNBLOCK_SOURCE
            | IpOption::MCAST_LEAVE_GROUP
            | IpOption::MCAST_JOIN_SOURCE_GROUP
            | IpOption::MCAST_LEAVE_SOURCE_GROUP
            | IpOption::IP_PKTINFO => Err(SysError::EOPNOTSUPP),
        }
    }

    pub fn get(
        &self,
        socket: &crate::net::socket::Socket,
        opt_addr: usize,
        opt_len: UserMutPtr<u32>,
        task: &Arc<TaskBlock>,
    ) -> SockResult<isize> {
        if socket.domain != SaFamily::AfInet {
            return Err(SysError::ENOPROTOOPT);
        }
        let cap = *opt_len
            .ensure_read(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?
            .to_ref() as usize;
        let len_writer = opt_len
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        let emit = |payload: &[u8]| -> SockResult<()> {
            let copied = cap.min(payload.len());
            if copied != 0 {
                let dst = UserMutSlice::new(opt_addr as *mut u8, copied)
                    .ensure_write(&mut task.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                dst.to_mut().copy_from_slice(&payload[..copied]);
            }
            len_writer.write(copied as u32);
            Ok(())
        };
        match self {
            IpOption::IP_MULTICAST_IF => emit(&socket.get_multicast_if().to_ne_bytes())?,
            IpOption::IP_MULTICAST_TTL => emit(&(socket.get_multicast_ttl() as i32).to_ne_bytes())?,
            IpOption::IP_MULTICAST_LOOP => {
                emit(&(socket.get_multicast_loop() as i32).to_ne_bytes())?
            }
            IpOption::IP_RECVERR => emit(&(socket.get_ip_recv_error() as i32).to_ne_bytes())?,
            _ => return Err(SysError::EOPNOTSUPP),
        }
        Ok(0)
    }
}
impl TryFrom<usize> for SocketLevel {
    type Error = SysError;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        // 协议层级号 → 构造器 的查表；用迭代器组合子定位首个命中项。
        let levels: [(usize, fn() -> Self); 6] = [
            (0, || SocketLevel::IpprotoIp),
            (1, || SocketLevel::SolSocket),
            (6, || SocketLevel::IpprotoTcp),
            (41, || SocketLevel::IpprotoIpv6),
            (263, || SocketLevel::SolPacket),
            (279, || SocketLevel::SolAlg),
        ];
        levels
            .into_iter()
            .find_map(|(code, make)| (code == value).then(make))
            .ok_or(SysError::EINVAL)
        // ★[借鉴·Chronix] 下 42 行沿用自 Chronix:os/src/syscall/net.rs
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[allow(missing_docs)]
pub enum SocketOption {
    DEBUG = 1,
    REUSEADDR = 2,
    TYPE = 3,
    ERROR = 4,
    DONTROUTE = 5,
    BROADCAST = 6,
    SNDBUF = 7,
    RCVBUF = 8,
    KEEPALIVE = 9,
    OOBINLINE = 10,
    NoCheck = 11,
    PRIORITY = 12,
    LINGER = 13,
    BSDCOMPAT = 14,
    REUSEPORT = 15,
    PASSCRED = 16,
    PEERCRED = 17,
    RCVLOWAT = 18,
    SNDLOWAT = 19,
    RcvtimeoOld = 20,
    SndtimeoOld = 21,
    SecurityAuthentication = 22,
    SecurityEncryptionTransport = 23,
    SecurityEncryptionNetwork = 24,
    BINDTODEVICE = 25,
    AttachFilter = 26,
    DetachFilter = 27,
    SNDBUFFORCE = 32,
    RCVBUFFORCE = 33,
    LockFilter = 44,
    SO_ATTACH_BPF = 50,
}

impl TryFrom<usize> for SocketOption {
    type Error = SysError;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        // 选项号 → 选项枚举 的表驱动映射；末尾对未知项保留原有 warn 日志后回 EINVAL。
        const TABLE: &[(usize, SocketOption)] = &[
            (1, SocketOption::DEBUG),
            (2, SocketOption::REUSEADDR),
            (3, SocketOption::TYPE),
            (4, SocketOption::ERROR),
            (5, SocketOption::DONTROUTE),
            (6, SocketOption::BROADCAST),
            (7, SocketOption::SNDBUF),
            (8, SocketOption::RCVBUF),
            (9, SocketOption::KEEPALIVE),
            (10, SocketOption::OOBINLINE),
            (11, SocketOption::NoCheck),
            (12, SocketOption::PRIORITY),
            (13, SocketOption::LINGER),
            (14, SocketOption::BSDCOMPAT),
            (15, SocketOption::REUSEPORT),
            (16, SocketOption::PASSCRED),
            (17, SocketOption::PEERCRED),
            (18, SocketOption::RCVLOWAT),
            (19, SocketOption::SNDLOWAT),
            (20, SocketOption::RcvtimeoOld),
            (21, SocketOption::SndtimeoOld),
            (22, SocketOption::SecurityAuthentication),
            (23, SocketOption::SecurityEncryptionTransport),
            (24, SocketOption::SecurityEncryptionNetwork),
            (25, SocketOption::BINDTODEVICE),
            (26, SocketOption::AttachFilter),
            (27, SocketOption::DetachFilter),
            (32, SocketOption::SNDBUFFORCE),
            (33, SocketOption::RCVBUFFORCE),
            (44, SocketOption::LockFilter),
            (50, SocketOption::SO_ATTACH_BPF),
        ];
        if let Some(&(_, opt)) = TABLE.iter().find(|&&(code, _)| code == value) {
            return Ok(opt);
        }
        let opt = value;
        log::warn!("[SocketOpt] unsupported option: {opt}");
        Err(Self::Error::EINVAL)
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[allow(missing_docs)]
pub enum TcpSocketOption {
    NODELAY = 1, // 关闭 Nagle 算法并立即冲刷
    MAXSEG = 2,
    KEEPIDLE = 4,
    KEEPINTVL = 5,
    KEEPCNT = 6,
    INFO = 11,
    CONGESTION = 13,
    USER_TIMEOUT = 18,
}

impl SocketOption {
    pub fn set(
        &self,
        socket: &crate::net::socket::Socket,
        opt: &[u8],
        task: &Arc<TaskBlock>,
    ) -> SockResult<isize> {
        // 大多数标量选项都至少携带 4 字节；统一抽出“取前 4 字节”的小工具。
        let first_word = || -> SockResult<[u8; 4]> {
            opt.get(0..4)
                .and_then(|s| <[u8; 4]>::try_from(s).ok())
                .ok_or(SysError::EINVAL)
        };
        match self {
            SocketOption::REUSEADDR => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                let on = i32::from_ne_bytes(first_word()?) != 0;
                socket.set_reuse_addr_option(on);
                Ok(0)
            }

            SocketOption::REUSEPORT => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                let on = i32::from_ne_bytes(first_word()?) != 0;
                socket.set_reuse_port(on);
                Ok(0)
            }

            SocketOption::DONTROUTE => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                let on = i32::from_ne_bytes(first_word()?) != 0;
                socket.set_dont_route(on);
                Ok(0)
            }

            SocketOption::BROADCAST => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6)
                    || socket.sk_type != SocketType::DGRAM
                {
                    return Err(SysError::ENOPROTOOPT);
                }
                socket.set_broadcast(i32::from_ne_bytes(first_word()?) != 0);
                Ok(0)
            }

            SocketOption::PASSCRED => {
                if socket.domain != SaFamily::AfUnix {
                    return Err(SysError::ENOPROTOOPT);
                }
                socket.set_passcred(i32::from_ne_bytes(first_word()?) != 0);
                Ok(0)
            }

            SocketOption::SNDBUF => {
                let requested = i32::from_ne_bytes(first_word()?);
                if requested < 0 {
                    return Err(SysError::EINVAL);
                }
                let bytes = (requested as usize)
                    .saturating_mul(2)
                    .clamp(2048, 4 * 1024 * 1024);
                socket.set_send_buf_size(bytes);
                Ok(0)
            }

            SocketOption::RCVBUF => {
                let requested = i32::from_ne_bytes(first_word()?);
                if requested < 0 {
                    return Err(SysError::EINVAL);
                }
                let bytes = (requested as usize)
                    .saturating_mul(2)
                    .clamp(2048, 4 * 1024 * 1024);
                socket.set_recv_buf_size(bytes);
                Ok(0)
            }

            SocketOption::KEEPALIVE => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6)
                    || socket.sk_type != SocketType::STREAM
                {
                    return Err(SysError::ENOPROTOOPT);
                }
                let Sock::TCP(tcp) = &socket.sk else {
                    return Err(SysError::ENOPROTOOPT);
                };
                let enabled = i32::from_ne_bytes(first_word()?) != 0;
                tcp.set_keepalive(
                    enabled.then(|| Duration::from_secs(socket.get_tcp_keep_idle() as u64)),
                );
                Ok(0)
            }

            SocketOption::PRIORITY => {
                let value = i32::from_ne_bytes(first_word()?);
                if value < 0 {
                    return Err(SysError::EINVAL);
                }
                if value > 6
                    && !task.has_capability(crate::task::cap::CapSet::NetAdmin)
                    && task.euid() != 0
                {
                    return Err(SysError::EPERM);
                }
                socket.set_priority(value as u32);
                Ok(0)
            }

            SocketOption::LINGER => {
                if opt.len() < 8 {
                    return Err(SysError::EINVAL);
                }
                let enabled = i32::from_ne_bytes(opt[..4].try_into().unwrap()) != 0;
                let seconds = i32::from_ne_bytes(opt[4..8].try_into().unwrap());
                if seconds < 0 {
                    return Err(SysError::EINVAL);
                }
                socket.set_linger(crate::net::socket::SocketLinger {
                    enabled,
                    seconds: seconds as u32,
                });
                Ok(0)
            }

            SocketOption::RCVLOWAT => {
                let value = i32::from_ne_bytes(first_word()?);
                if value <= 0 {
                    return Err(SysError::EINVAL);
                }
                socket.set_recv_lowat(value as usize);
                Ok(0)
            }

            // Linux exposes SO_SNDLOWAT but does not permit changing it.
            SocketOption::SNDLOWAT => Err(SysError::ENOPROTOOPT),

            SocketOption::RcvtimeoOld | SocketOption::SndtimeoOld => {
                if opt.len() != size_of::<TimeVal>() {
                    return Err(SysError::EINVAL);
                }
                let raw = unsafe { ptr::read_unaligned(opt.as_ptr() as *const TimeVal) };
                if raw.sec > isize::MAX as usize || raw.usec >= 1_000_000 {
                    return Err(SysError::EDOM);
                }
                let timeout = (!raw.is_zero()).then_some(raw);
                match self {
                    SocketOption::RcvtimeoOld => socket.set_recv_timeout(timeout),
                    SocketOption::SndtimeoOld => socket.set_send_timeout(timeout),
                    _ => unreachable!(),
                }
                Ok(0)
            }

            SocketOption::BINDTODEVICE => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                if task.euid() != 0 && !task.has_capability(crate::task::cap::CapSet::NetRaw) {
                    return Err(SysError::EPERM);
                }
                let end = opt.iter().position(|byte| *byte == 0).unwrap_or(opt.len());
                if end >= 16 {
                    return Err(SysError::ENODEV);
                }
                if end == 0 {
                    socket.set_bind_device(None);
                    return Ok(0);
                }
                let name = core::str::from_utf8(&opt[..end]).map_err(|_| SysError::ENODEV)?;
                if !matches!(name, "eth0" | "lo") {
                    return Err(SysError::ENODEV);
                }
                socket.set_bind_device(Some(name.to_string()));
                Ok(0)
            }

            SocketOption::SNDBUFFORCE | SocketOption::RCVBUFFORCE => {
                if task.euid() != 0 && !task.has_capability(crate::task::cap::CapSet::NetAdmin) {
                    return Err(SysError::EPERM);
                }
                let requested = i32::from_ne_bytes(first_word()?);
                if requested < 0 {
                    return Err(SysError::EINVAL);
                }
                let bytes = (requested as usize).saturating_mul(2).max(2048);
                match self {
                    SocketOption::SNDBUFFORCE => socket.set_send_buf_size(bytes),
                    SocketOption::RCVBUFFORCE => socket.set_recv_buf_size(bytes),
                    _ => unreachable!(),
                }
                Ok(0)
            }

            // Read-only options and unsupported behaviours must not be
            // mistaken for a successful state transition.
            SocketOption::TYPE
            | SocketOption::ERROR
            | SocketOption::PEERCRED
            | SocketOption::DEBUG
            | SocketOption::OOBINLINE
            | SocketOption::NoCheck
            | SocketOption::BSDCOMPAT
            | SocketOption::SecurityAuthentication
            | SocketOption::SecurityEncryptionTransport
            | SocketOption::SecurityEncryptionNetwork
            | SocketOption::AttachFilter
            | SocketOption::DetachFilter
            | SocketOption::LockFilter
            | SocketOption::SO_ATTACH_BPF => Err(SysError::ENOPROTOOPT),
        }
    }

    /// 读取套接字选项的当前取值
    pub fn get(
        &self,
        socket: &crate::net::socket::Socket,
        opt: usize,
        opt_len: UserMutPtr<u32>,
        task: &Arc<TaskBlock>,
    ) -> SockResult<isize> {
        let len_reader = opt_len
            .ensure_read(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        let len_writer = opt_len
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        let cap = *len_reader.to_ref() as usize;
        // 把一个 i32 标量按 native 字节序写回 4 字节缓冲，并把回填长度记为 4。
        let emit_word = |value: i32| -> SockResult<()> {
            if cap < 4 {
                return Err(SysError::EINVAL);
            }
            let dst = UserMutSlice::new(opt as *mut u8, 4)
                .ensure_write(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?;
            dst.to_mut().copy_from_slice(&value.to_ne_bytes());
            len_writer.write(4);
            Ok(())
        };
        match self {
            SocketOption::TYPE => {
                emit_word(socket.sk_type as i32)?;
                Ok(0)
            }

            SocketOption::ERROR => {
                // SO_ERROR 必须总是写回一个 i32；仅返回成功但保留用户缓冲
                // 原值会让非阻塞 connect 的完成检查读取未初始化数据。
                // 后端以 HUP 表示异步连接失败；Socket 层把它转为
                // 一次性 ECONNREFUSED，使第二次 SO_ERROR 查询按 Linux 语义回到 0。
                emit_word(socket.take_connect_error())?;
                Ok(0)
            }

            SocketOption::REUSEADDR => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                emit_word(socket.get_reuse_addr_option() as i32)?;
                Ok(0)
            }

            SocketOption::REUSEPORT => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                emit_word(socket.get_reuse_port() as i32)?;
                Ok(0)
            }

            SocketOption::DONTROUTE => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                emit_word(socket.get_dont_route() as i32)?;
                Ok(0)
            }

            SocketOption::BROADCAST => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6)
                    || socket.sk_type != SocketType::DGRAM
                {
                    return Err(SysError::ENOPROTOOPT);
                }
                emit_word(socket.get_broadcast() as i32)?;
                Ok(0)
            }

            SocketOption::PRIORITY => {
                emit_word(socket.get_priority() as i32)?;
                Ok(0)
            }

            SocketOption::LINGER => {
                if cap < 8 {
                    return Err(SysError::EINVAL);
                }
                let linger = socket.get_linger();
                let mut payload = [0u8; 8];
                payload[..4].copy_from_slice(&(linger.enabled as i32).to_ne_bytes());
                payload[4..].copy_from_slice(&(linger.seconds as i32).to_ne_bytes());
                let dst = UserMutSlice::new(opt as *mut u8, payload.len())
                    .ensure_write(&mut task.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                dst.to_mut().copy_from_slice(&payload);
                len_writer.write(payload.len() as u32);
                Ok(0)
            }

            SocketOption::PASSCRED => {
                if socket.domain != SaFamily::AfUnix {
                    return Err(SysError::ENOPROTOOPT);
                }
                emit_word(socket.get_passcred() as i32)?;
                Ok(0)
            }

            SocketOption::PEERCRED => {
                if socket.domain != SaFamily::AfUnix {
                    return Err(SysError::ENOPROTOOPT);
                }
                if cap < mem::size_of::<SocketCredentials>() {
                    return Err(SysError::EINVAL);
                }
                let credentials = match &socket.sk {
                    Sock::SocketPair(pair) => pair.peer_credentials(),
                    Sock::Unix(unix) => unix.peer_credentials()?,
                    _ => return Err(SysError::ENOTCONN),
                };
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        (&credentials as *const SocketCredentials).cast::<u8>(),
                        mem::size_of::<SocketCredentials>(),
                    )
                };
                let destination = UserMutSlice::new(opt as *mut u8, bytes.len())
                    .ensure_write(&mut task.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                destination.to_mut().copy_from_slice(bytes);
                len_writer.write(bytes.len() as u32);
                Ok(0)
            }

            SocketOption::SNDBUF => {
                emit_word(socket.get_send_buf_size() as i32)?;
                Ok(0)
            }

            SocketOption::RCVBUF => {
                emit_word(socket.get_recv_buf_size() as i32)?;
                Ok(0)
            }

            SocketOption::KEEPALIVE => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6)
                    || socket.sk_type != SocketType::STREAM
                {
                    return Err(SysError::ENOPROTOOPT);
                }
                let Sock::TCP(tcp) = &socket.sk else {
                    return Err(SysError::ENOPROTOOPT);
                };
                emit_word(tcp.get_keepalive().is_some() as i32)?;
                Ok(0)
            }

            SocketOption::RCVLOWAT => {
                emit_word(socket.get_recv_lowat().min(i32::MAX as usize) as i32)?;
                Ok(0)
            }

            SocketOption::SNDLOWAT => {
                emit_word(1)?;
                Ok(0)
            }

            SocketOption::RcvtimeoOld | SocketOption::SndtimeoOld => {
                if cap < size_of::<TimeVal>() {
                    return Err(SysError::EINVAL);
                }
                let current = match self {
                    SocketOption::RcvtimeoOld => socket.get_recv_timeout(),
                    SocketOption::SndtimeoOld => socket.get_send_timeout(),
                    _ => unreachable!(),
                };
                let value = current.unwrap_or(TimeVal::ZERO);
                let dst = UserMutSlice::new(opt as *mut u8, size_of::<TimeVal>())
                    .ensure_write(&mut task.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                dst.to_mut().copy_from_slice(TimeVal::_as_bytes(&value));
                len_writer.write(size_of::<TimeVal>() as u32);
                Ok(0)
            }

            SocketOption::BINDTODEVICE => {
                if !matches!(socket.domain, SaFamily::AfInet | SaFamily::AfInet6) {
                    return Err(SysError::ENOPROTOOPT);
                }
                let name = socket.get_bind_device().unwrap_or_default();
                let required = if name.is_empty() { 0 } else { name.len() + 1 };
                let copied = cap.min(required);
                if copied != 0 {
                    let dst = UserMutSlice::new(opt as *mut u8, copied)
                        .ensure_write(&mut task.get_vm_space().lock())
                        .ok_or(SysError::EFAULT)?;
                    let output = dst.to_mut();
                    let names = copied.min(name.len());
                    output[..names].copy_from_slice(&name.as_bytes()[..names]);
                    if copied > names {
                        output[names] = 0;
                    }
                }
                len_writer.write(copied as u32);
                Ok(0)
            }

            SocketOption::LockFilter => {
                emit_word(socket.is_filter_locked() as i32)?;
                Ok(0)
            }

            _ => Err(SysError::ENOPROTOOPT),
        }
    }
}
impl TryFrom<usize> for TcpSocketOption {
    type Error = SysError;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        // 选项号 → TCP 选项枚举 的表驱动；未知项沿用原 warn 文案再回 EINVAL。
        const TABLE: &[(usize, TcpSocketOption)] = &[
            (1, TcpSocketOption::NODELAY),
            (2, TcpSocketOption::MAXSEG),
            (4, TcpSocketOption::KEEPIDLE),
            (5, TcpSocketOption::KEEPINTVL),
            (6, TcpSocketOption::KEEPCNT),
            (11, TcpSocketOption::INFO),
            (13, TcpSocketOption::CONGESTION),
            (18, TcpSocketOption::USER_TIMEOUT),
        ];
        match TABLE.iter().find(|&&(code, _)| code == value) {
            Some(&(_, opt)) => Ok(opt),
            None => {
                let opt = value;
                log::warn!("[TcpSocketOpt] unsupported option: {opt}");
                Err(Self::Error::EINVAL)
            }
        }
    }
}

impl TcpSocketOption {
    pub fn set(&self, raw_socket: &crate::net::socket::Socket, opt: &[u8]) -> SockResult<isize> {
        if !matches!(raw_socket.domain, SaFamily::AfInet | SaFamily::AfInet6)
            || raw_socket.sk_type != SocketType::STREAM
        {
            return Err(SysError::ENOPROTOOPT);
        }
        let Sock::TCP(tcp_sk) = &raw_socket.sk else {
            return Err(SysError::ENOPROTOOPT);
        };
        let integer = || -> SockResult<i32> {
            let word = opt.get(..4).ok_or(SysError::EINVAL)?;
            Ok(i32::from_ne_bytes(word.try_into().unwrap()))
        };
        match self {
            TcpSocketOption::NODELAY => {
                tcp_sk.set_nodelay(integer()? != 0);
                Ok(0)
            }
            TcpSocketOption::MAXSEG => {
                let requested = integer()?;
                if requested < 64 || requested > u16::MAX as i32 {
                    return Err(SysError::EINVAL);
                }
                raw_socket.set_tcp_maxseg(requested as usize);
                Ok(0)
            }
            TcpSocketOption::KEEPIDLE => {
                let seconds = integer()?;
                if !(1..=32_767).contains(&seconds) {
                    return Err(SysError::EINVAL);
                }
                raw_socket.set_tcp_keep_idle(seconds as u32);
                if tcp_sk.get_keepalive().is_some() {
                    tcp_sk.set_keepalive(Some(Duration::from_secs(seconds as u64)));
                }
                Ok(0)
            }
            TcpSocketOption::KEEPINTVL => {
                let seconds = integer()?;
                if !(1..=32_767).contains(&seconds) {
                    return Err(SysError::EINVAL);
                }
                raw_socket.set_tcp_keep_interval(seconds as u32);
                Ok(0)
            }
            TcpSocketOption::KEEPCNT => {
                let count = integer()?;
                if !(1..=127).contains(&count) {
                    return Err(SysError::EINVAL);
                }
                raw_socket.set_tcp_keep_count(count as u32);
                Ok(0)
            }
            TcpSocketOption::USER_TIMEOUT => {
                let milliseconds = integer()?;
                if milliseconds < 0 {
                    return Err(SysError::EINVAL);
                }
                raw_socket.set_tcp_user_timeout(milliseconds as u32);
                Ok(0)
            }
            TcpSocketOption::INFO => Err(SysError::ENOPROTOOPT),
            TcpSocketOption::CONGESTION => {
                let end = opt.iter().position(|byte| *byte == 0).unwrap_or(opt.len());
                let name = core::str::from_utf8(&opt[..end]).map_err(|_| SysError::EINVAL)?;
                if name != "reno" {
                    return Err(SysError::ENOENT);
                }
                raw_socket.set_congestion(String::from(name));
                Ok(0)
            }
        }
    }

    pub fn get(
        &self,
        rawsocket: &crate::net::socket::Socket,
        opt_addr: usize,
        opt_len: UserMutPtr<u32>,
        task: &Arc<TaskBlock>,
    ) -> SockResult<isize> {
        if !matches!(rawsocket.domain, SaFamily::AfInet | SaFamily::AfInet6)
            || rawsocket.sk_type != SocketType::STREAM
        {
            return Err(SysError::ENOPROTOOPT);
        }
        let len_reader = opt_len
            .ensure_read(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        let cap = *len_reader.to_ref();
        let len_writer = opt_len
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        let Sock::TCP(tcp_sk) = &rawsocket.sk else {
            return Err(SysError::ENOPROTOOPT);
        };
        // 把 payload 写入用户缓冲并把回填长度设为其字节数。
        let flush = |payload: &[u8]| -> SockResult<()> {
            let copied = (cap as usize).min(payload.len());
            if copied != 0 {
                let dst = UserMutSlice::new(opt_addr as *mut u8, copied)
                    .ensure_write(&mut task.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                dst.to_mut().copy_from_slice(&payload[..copied]);
            }
            len_writer.write(copied as u32);
            Ok(())
        };
        match self {
            TcpSocketOption::NODELAY => {
                if cap < 4 {
                    return Err(SysError::EINVAL);
                }
                flush(&(tcp_sk.get_nodelay() as i32).to_ne_bytes())?;
                Ok(0)
            }
            TcpSocketOption::MAXSEG => {
                flush(&(rawsocket.get_tcp_maxseg() as i32).to_ne_bytes())?;
                Ok(0)
            }
            TcpSocketOption::KEEPIDLE => {
                flush(&(rawsocket.get_tcp_keep_idle() as i32).to_ne_bytes())?;
                Ok(0)
            }
            TcpSocketOption::KEEPINTVL => {
                flush(&(rawsocket.get_tcp_keep_interval() as i32).to_ne_bytes())?;
                Ok(0)
            }
            TcpSocketOption::KEEPCNT => {
                flush(&(rawsocket.get_tcp_keep_count() as i32).to_ne_bytes())?;
                Ok(0)
            }
            TcpSocketOption::USER_TIMEOUT => {
                flush(&(rawsocket.get_tcp_user_timeout() as i32).to_ne_bytes())?;
                Ok(0)
            }
            TcpSocketOption::INFO => {
                let mut info = [0u8; 104];
                info[0] = match tcp_sk.state() {
                    crate::net::tcp_socket::SocketState::Connected => 1,
                    crate::net::tcp_socket::SocketState::Connecting => 2,
                    crate::net::tcp_socket::SocketState::Listening => 10,
                    _ => 7,
                };
                let put_u32 = |buf: &mut [u8; 104], offset: usize, value: u32| {
                    buf[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
                };
                put_u32(&mut info, 8, 1_000_000);
                put_u32(&mut info, 16, rawsocket.get_tcp_maxseg() as u32);
                put_u32(&mut info, 20, rawsocket.get_tcp_maxseg() as u32);
                put_u32(&mut info, 60, 1500);
                put_u32(&mut info, 80, 10);
                put_u32(&mut info, 84, rawsocket.get_tcp_maxseg() as u32);
                flush(&info)?;
                Ok(0)
            }
            TcpSocketOption::CONGESTION => {
                let name = rawsocket.get_congestion();
                let mut bytes = name.into_bytes();
                bytes.push(0);
                flush(&bytes)?;
                Ok(0)
            } // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/net.rs
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Ipv6Option {
    V6Only = 26,
}

impl TryFrom<usize> for Ipv6Option {
    type Error = SysError;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        match value {
            26 => Ok(Self::V6Only),
            _ => Err(SysError::ENOPROTOOPT),
        }
    }
}

impl Ipv6Option {
    fn set(&self, socket: &crate::net::socket::Socket, opt: &[u8]) -> SockResult<isize> {
        if socket.domain != SaFamily::AfInet6 {
            return Err(SysError::ENOPROTOOPT);
        }
        let bytes = opt.get(..4).ok_or(SysError::EINVAL)?;
        let enabled = i32::from_ne_bytes(bytes.try_into().unwrap()) != 0;
        match self {
            // RyOS' AF_INET6 contract is specifically the v4-mapped/loopback
            // compatibility data path. Native IPv6-only routing is absent, so
            // enabling V6ONLY cannot be represented honestly.
            Self::V6Only if enabled => Err(SysError::EOPNOTSUPP),
            Self::V6Only => Ok(0),
        }
    }

    fn get(
        &self,
        socket: &crate::net::socket::Socket,
        opt_addr: usize,
        opt_len: UserMutPtr<u32>,
        task: &Arc<TaskBlock>,
    ) -> SockResult<isize> {
        if socket.domain != SaFamily::AfInet6 {
            return Err(SysError::ENOPROTOOPT);
        }
        let cap = *opt_len
            .ensure_read(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?
            .to_ref() as usize;
        if cap < 4 {
            return Err(SysError::EINVAL);
        }
        let dst = UserMutSlice::new(opt_addr as *mut u8, 4)
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        dst.to_mut().copy_from_slice(&0i32.to_ne_bytes());
        opt_len
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?
            .write(4);
        Ok(0)
    }
}

pub enum AlgOption {
    AlgSetKey = 1,
    AlgSetAeadAuthsize = 5,
}

impl TryFrom<usize> for AlgOption {
    type Error = SysError;
    fn try_from(value: usize) -> Result<Self, Self::Error> {
        // 选项号 → ALG 选项构造器 的查表；未命中沿用原 warn 文案后回 EINVAL。
        let table: [(usize, fn() -> Self); 2] = [
            (1, || AlgOption::AlgSetKey),
            (5, || AlgOption::AlgSetAeadAuthsize),
        ];
        table
            .into_iter()
            .find_map(|(code, make)| (code == value).then(make))
            .ok_or_else(|| {
                log::warn!("[AlgOption] unsupported option: {value}");
                Self::Error::EINVAL
            })
    }
}

impl AlgOption {
    pub fn set(&self, socket: &crate::net::socket::Socket, opt: &[u8]) -> SockResult<isize> {
        if socket.domain != SaFamily::Alg || !socket.get_is_af_alg() {
            return Err(SysError::ENOPROTOOPT);
        }
        if socket.is_alg_request() {
            return Err(SysError::EINVAL);
        }
        match self {
            AlgOption::AlgSetKey => socket.set_raw_key(opt).map(|_| 0),
            AlgOption::AlgSetAeadAuthsize => {
                let size = opt.get(..4).ok_or(SysError::EINVAL)?;
                let size = u32::from_ne_bytes(size.try_into().unwrap()) as usize;
                socket
                    .alg_instance
                    .lock()
                    .as_mut()
                    .ok_or(SysError::ENOPROTOOPT)?
                    .set_auth_size(size)?;
                Ok(0)
            }
        }
    }
}

///SOL_PACKET 层可设置的选项
// ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/syscall/net.rs
pub enum SolPacketOption {
    AddMembership = 1,
    DropMembership = 2,
    RecvOutput = 3,
    RxRing = 5,
    AuxData = 8,
    OrigDev = 9,
    Version = 10,
    Reserve = 12,
    TxRing = 13,
    Loss = 14,
    VnetHdr = 15,
    Timestamp = 17,
    FanOut = 18,
    QdiscBypass = 20,
    FanOutData = 22,
}

impl TryFrom<usize> for SolPacketOption {
    type Error = SysError;
    fn try_from(value: usize) -> Result<Self, Self::Error> {
        // 选项号 → SOL_PACKET 选项构造器 的查表；落空保留原 warn 文案后回 EINVAL。
        let table: [(usize, fn() -> Self); 15] = [
            (1, || SolPacketOption::AddMembership),
            (2, || SolPacketOption::DropMembership),
            (3, || SolPacketOption::RecvOutput),
            (5, || SolPacketOption::RxRing),
            (8, || SolPacketOption::AuxData),
            (9, || SolPacketOption::OrigDev),
            (10, || SolPacketOption::Version),
            (12, || SolPacketOption::Reserve),
            (13, || SolPacketOption::TxRing),
            (14, || SolPacketOption::Loss),
            (15, || SolPacketOption::VnetHdr),
            (17, || SolPacketOption::Timestamp),
            (18, || SolPacketOption::FanOut),
            (20, || SolPacketOption::QdiscBypass),
            (22, || SolPacketOption::FanOutData),
        ];
        for (code, make) in table {
            if code == value {
                return Ok(make());
            }
        }
        log::warn!("[SolPacketOption] unsupported option: {value}");
        Err(Self::Error::EINVAL)
    }
}

/// tpacket 版本号
const TPACKET_V1: i32 = 0;
// ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/syscall/net.rs
const TPACKET_V3: i32 = 2;

impl SolPacketOption {
    pub fn set(&self, socket: &crate::net::socket::Socket, opt: &[u8]) -> SockResult<isize> {
        if socket.domain != SaFamily::Packet {
            return Err(SysError::ENOPROTOOPT);
        }
        match self {
            SolPacketOption::Version => {
                let bytes: [u8; 4] = opt.try_into().map_err(|_| SysError::EINVAL)?;
                let ver = i32::from_ne_bytes(bytes);
                if !(TPACKET_V1..=TPACKET_V3).contains(&ver) {
                    return Err(SysError::EINVAL);
                }
                socket.set_packet_version(ver as u32);
                Ok(0)
            }
            // There is no mmap packet ring, fanout group, virtio-net header
            // injection, or packet reserve backend. Reject rather than merely
            // validating a structure and pretending the side effect happened.
            _ => Err(SysError::EOPNOTSUPP),
        }
    }

    pub fn get(
        &self,
        socket: &crate::net::socket::Socket,
        opt_addr: usize,
        opt_len: UserMutPtr<u32>,
        task: &Arc<TaskBlock>,
    ) -> SockResult<isize> {
        if socket.domain != SaFamily::Packet {
            return Err(SysError::ENOPROTOOPT);
        }
        if !matches!(self, SolPacketOption::Version) {
            return Err(SysError::EOPNOTSUPP);
        }
        let cap = opt_len
            .ensure_read(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        if *cap.to_ref() < 4 {
            return Err(SysError::EINVAL);
        }
        let dst = UserMutSlice::new(opt_addr as *mut u8, 4)
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        dst.to_mut()
            .copy_from_slice(&(socket.get_packet_version() as i32).to_ne_bytes());
        opt_len
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?
            .write(4);
        Ok(0)
    }
}
// ==============================
/// 暴露给用户态的套接字配置入口
/// level：选项所在的协议层级
/// option name：选项名
pub fn sys_setsockopt(
    fd: usize,
    level: usize,
    option_name: usize,
    option_value: usize,
    option_len: usize,
) -> SysResult {
    log::info!(
        "[sys_setsockopt] ENTER fd={} level={} option_name={}",
        fd,
        level,
        option_name
    );
    let lvl = SocketLevel::try_from(level).map_err(|_| {
        // ★ 测试(netperf/libctest)会探测内核未实现的 socket level(如 17/500),返回 ENOPROTOOPT
        //   是正常协商路径,不应以 error 级污染 AUTOTEST(LOG=ERROR)输出。降为 debug。
        log::debug!("unsupported socket level {} ", level);
        SysError::ENOPROTOOPT
    })?;
    let cur = current_task().unwrap().clone();
    let sock_obj = lookup_socket(&cur, fd)?;

    // 先把用户给的 option_len 字节整段拷进内核缓冲，再按 level 分发。
    let snapshot = |bytes: usize| -> SockResult<Vec<u8>> {
        let view = reader_slice::<u8>(option_value, bytes)?;
        // ★[抗OOM] optlen 由用户给：fallible 分配，异常大小回 ENOMEM 而非 panic 崩内核。
        let mut kbuf = try_kernel_bytes(bytes)?;
        kbuf.copy_from_slice(view.to_ref());
        Ok(kbuf)
    };
    let opt_buf = if option_len == 0 {
        Vec::new()
    } else {
        snapshot(option_len)?
    };

    // 解析失败的 option_name 在大多数 level 上都映射成 ENOPROTOOPT。
    let unknown = |_| SysError::ENOPROTOOPT;

    match lvl {
        SocketLevel::IpprotoIp => IpOption::try_from(option_name)
            .map_err(unknown)?
            .set(&sock_obj, &opt_buf),
        SocketLevel::SolSocket => {
            // ★[LTP setsockopt01] SOL_SOCKET 的整数选项要求 optlen>=sizeof(int)，否则 EINVAL。
            //   官方 setsockopt01 的 "invalid optlen" 子例以 SO_OOBINLINE + optlen=0 期望 EINVAL；
            //   旧实现对 optlen 无校验，SO_OOBINLINE 落到 SocketOption::set 的 `_ => Ok(0)` 误判成功。
            let option = SocketOption::try_from(option_name).map_err(unknown)?;
            if option_len < core::mem::size_of::<i32>()
                && !matches!(option, SocketOption::BINDTODEVICE)
            {
                return Err(SysError::EINVAL);
            }
            match option {
                SocketOption::AttachFilter => {
                    if option_len != core::mem::size_of::<usize>() * 2 {
                        return Err(SysError::EINVAL);
                    }
                    sock_obj.attach_filter(
                        crate::syscall::fd::SocketFilterProgram::load_classic(option_value)?,
                    )?;
                    Ok(0)
                }
                SocketOption::SO_ATTACH_BPF => {
                    if option_len != core::mem::size_of::<u32>() {
                        return Err(SysError::EINVAL);
                    }
                    let fd = u32::from_ne_bytes(opt_buf[..4].try_into().unwrap()) as usize;
                    sock_obj.attach_filter(
                        crate::syscall::fd::SocketFilterProgram::from_program_fd(fd)?,
                    )?;
                    Ok(0)
                }
                SocketOption::DetachFilter => {
                    sock_obj.detach_filter()?;
                    Ok(0)
                }
                SocketOption::LockFilter => {
                    if i32::from_ne_bytes(opt_buf[..4].try_into().unwrap()) != 0 {
                        sock_obj.lock_filter();
                    }
                    Ok(0)
                }
                _ => option.set(&sock_obj, &opt_buf, &cur),
            }
        }
        SocketLevel::IpprotoTcp => TcpSocketOption::try_from(option_name)
            .map_err(unknown)?
            .set(&sock_obj, &opt_buf),
        SocketLevel::IpprotoIpv6 => Ipv6Option::try_from(option_name)?.set(&sock_obj, &opt_buf),
        SocketLevel::SolAlg => {
            let alg_opt = AlgOption::try_from(option_name).map_err(|_| {
                // ★ 同上:未实现的 alg option 返回 ENOPROTOOPT 属正常协商,降为 debug 免污染 AUTOTEST。
                log::debug!("unsupported alg option: {option_name}");
                SysError::ENOPROTOOPT
            })?;
            alg_opt.set(&sock_obj, &opt_buf)
        }
        SocketLevel::SolPacket => SolPacketOption::try_from(option_name)
            .map_err(unknown)?
            .set(&sock_obj, &opt_buf),
    }
}
/// 暴露给用户态的套接字配置读取入口
pub fn sys_getsockopt(
    fd: usize,
    level: usize,
    option_name: usize,
    option_value: usize,
    option_len: usize,
) -> SysResult {
    log::info!(
        "[sys_getsockopt] ENTER fd={} level={} option_name={}",
        fd,
        level,
        option_name
    );
    if option_len == 0 {
        return Err(SysError::EFAULT);
    }
    let cur = current_task().unwrap().clone();
    let cap = read_val::<u32>(option_len)?;
    if cap > 1000 {
        return Err(SysError::EINVAL);
    }
    if option_value == 0 {
        return Err(SysError::EFAULT);
    }
    let lvl = SocketLevel::try_from(level).map_err(|_| SysError::ENOPROTOOPT)?;
    let opened = cur.with_fd_table(|table| table.get_file(fd))?;
    let sock_obj = opened
        .downcast_ref::<socket::Socket>()
        .ok_or(SysError::ENOTSOCK)?;
    let len_ptr = UserMutPtr::new(option_len as *mut u32);
    match lvl {
        SocketLevel::IpprotoIp => IpOption::try_from(option_name)
            .map_err(|_| SysError::ENOPROTOOPT)?
            .get(sock_obj, option_value, len_ptr, &cur),
        SocketLevel::SolSocket => SocketOption::try_from(option_name)
            .map_err(|_| SysError::ENOPROTOOPT)?
            .get(sock_obj, option_value, len_ptr, &cur),
        SocketLevel::IpprotoTcp => TcpSocketOption::try_from(option_name)
            .map_err(|_| SysError::ENOPROTOOPT)?
            .get(sock_obj, option_value, len_ptr, &cur),
        SocketLevel::IpprotoIpv6 => {
            Ipv6Option::try_from(option_name)?.get(sock_obj, option_value, len_ptr, &cur)
        }
        SocketLevel::SolPacket => SolPacketOption::try_from(option_name)
            .map_err(|_| SysError::ENOPROTOOPT)?
            .get(sock_obj, option_value, len_ptr, &cur),
        SocketLevel::SolAlg => Err(SysError::ENOPROTOOPT),
    }
}

/// sys_shutdown() 让调用者对面向连接套接字的行为有更细的掌控。
pub fn sys_shutdown(fd: usize, how: usize) -> SysResult {
    log::info!("[sys_shutdown] ENTER fd={} how={}", fd, how);
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    let cur = current_task().unwrap().clone();
    lookup_socket(&cur, fd)?.sk.shutdown(how as u8)?;
    log::info!("[sys_shutdown] EXIT -> Ok(0) fd={} how={}", fd, how);
    Ok(0)
}
/// 创建一对相互连通的套接字
pub fn sys_socketpair(domain: usize, types: usize, protocol: usize, sv: usize) -> SysResult {
    log::info!(
        "[sys_socketpair] ENTER domain={} types={} protocol={}",
        domain,
        types,
        protocol
    );
    // 三个参数的解析顺序固定，各自映射到不同 errno，不能调换。
    let proto = Protocol::try_from(protocol).map_err(|_| SysError::EINVAL)?;
    let sa_family = SaFamily::try_from(domain as u16).map_err(|_| SysError::EAFNOSUPPORT)?;
    // ★[LTP socketpair02] 与 sys_socket 一致：解析纯净 socket type 前必须先剥离 SOCK_NONBLOCK/SOCK_CLOEXEC。
    //   否则 socketpair(PF_UNIX, SOCK_STREAM|SOCK_CLOEXEC/SOCK_NONBLOCK, 0, sv) 会因带 flag 的值
    //   落进 SocketType::try_from 的 EINVAL 分支导致 socketpair 失败(实测 socketpair02.c:44 TFAIL EINVAL)。
    let bare_type = (types as i32) & !(SOCK_NONBLOCK | SOCK_CLOEXEC);
    let kind = SocketType::try_from(bare_type)?;

    let cur = current_task().unwrap().clone();

    let sv_writer = UserMutPtr::new(sv as *mut [u32; 2])
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;

    // 当前只支持 AF_UNIX 的 socketpair；AF_INET 一律按协议组合给出对应错误，其它域 EAFNOSUPPORT。
    match sa_family {
        SaFamily::AfUnix => {}
        SaFamily::AfInet => {
            let err = match (kind, &proto) {
                (SocketType::DGRAM, Protocol::UDP) | (SocketType::STREAM, Protocol::TCP) => {
                    SysError::EOPNOTSUPP
                }
                _ => SysError::EPROTONOSUPPORT,
            };
            return Err(err);
        }
        _ => return Err(SysError::EAFNOSUPPORT),
    }

    let nonblock_flag = types & (SOCK_NONBLOCK as usize) != 0;
    // 把两个标志位的判定收成一张 (是否置位, 对应 OpenFlags) 小表，按位或折叠出最终结果。
    let file_flags = [
        (nonblock_flag, OpenFlags::O_NONBLOCK),
        (types & (SOCK_CLOEXEC as usize) != 0, OpenFlags::O_CLOEXEC),
    ]
    .into_iter()
    .fold(
        OpenFlags::empty(),
        |acc, (enabled, bit)| {
            if enabled {
                acc | bit
            } else {
                acc
            }
        },
    );
    let credentials = SocketCredentials {
        pid: cur.namespace_pid() as i32,
        uid: cur.euid() as u32,
        gid: cur.egid() as u32,
    };
    let (end_a, end_b) = make_socketpair(
        sa_family,
        kind,
        16 * 4096,
        nonblock_flag,
        protocol as u8,
        credentials,
    );
    for endpoint in [&end_a, &end_b] {
        *endpoint.file_inner().flags.lock() |= file_flags;
    }

    let mut pending_a = Some(FdInfo::new(end_a, FdFlags::from(file_flags)));
    let mut pending_b = Some(FdInfo::new(end_b, FdFlags::from(file_flags)));
    let mut rolled_back_a = None;
    let install_result = cur.with_mut_fd_table(|table| -> SockResult<(usize, usize)> {
        let first_fd = table.alloc_and_install(&mut pending_a)?;
        log::warn!("fd: {}", first_fd);
        match table.alloc_and_install(&mut pending_b) {
            Ok(second_fd) => {
                log::warn!("fd: {}", second_fd);
                Ok((first_fd, second_fd))
            }
            Err(err) => {
                // Keep socketpair creation transactional: undo the first slot,
                // but defer Socket::drop/peer wakeups until after this lock.
                rolled_back_a = Some(table.remove(first_fd)?);
                Err(err)
            }
        }
    });
    drop(rolled_back_a);
    drop(pending_a);
    drop(pending_b);
    let (first_fd, second_fd) = install_result?;
    sv_writer.write([first_fd as u32, second_fd as u32]);
    Ok(0)
}

/// recvmsg() 与 sendmsg() 系统调用所用的 msghdr 结构
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MsgHdr {
    /// 指向对端地址的指针
    pub msg_name: usize,
    /// 地址长度
    pub msg_namelen: u32,
    /// iovec 数组指针
    pub msg_iov: usize,
    /// iovec 数组元素个数
    pub msg_iovlen: usize,
    /// 辅助数据指针
    pub msg_control: usize,
    /// 辅助数据长度
    pub msg_controllen: usize,
    /// 标志位
    pub msg_flags: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// recvmsg() 与 sendmsg() 中描述辅助数据对象的信息结构
pub struct CmsgHdr {
    /// Header plus unpadded payload length (`socklen_t` is not used here).
    pub cmsg_len: usize,
    /// Protocol level.
    pub cmsg_level: i32,
    /// Level-specific message type.
    pub cmsg_type: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MmsgHdr {
    pub msg_hdr: MsgHdr,
    pub msg_len: u32,
}

// RV64 与 LA64 共用 Linux 64 位 socket ABI。若字段类型被误改回 32 位，
// sendmmsg 的数组步长和 recvmsg 的字段偏移都会静默错位，编译期必须直接失败。
const _: () = {
    assert!(core::mem::size_of::<MsgHdr>() == 56);
    assert!(core::mem::offset_of!(MsgHdr, msg_iovlen) == 24);
    assert!(core::mem::offset_of!(MsgHdr, msg_controllen) == 40);
    assert!(core::mem::offset_of!(MsgHdr, msg_flags) == 48);
    assert!(core::mem::size_of::<MmsgHdr>() == 64);
    assert!(core::mem::size_of::<CmsgHdr>() == 16);
    assert!(core::mem::offset_of!(CmsgHdr, cmsg_level) == 8);
};

const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
const SCM_MAX_FD: usize = 253;

#[inline]
fn cmsg_align(length: usize) -> Option<usize> {
    length
        .checked_add(mem::size_of::<usize>() - 1)
        .map(|value| value & !(mem::size_of::<usize>() - 1))
}

fn parse_unix_ancillary(control: &[u8], task: &Arc<TaskBlock>) -> SockResult<SocketAncillary> {
    let mut rights = Vec::new();
    let mut credentials = None;
    let mut offset = 0usize;

    while offset < control.len() {
        let remaining = &control[offset..];
        if remaining.len() < mem::size_of::<CmsgHdr>() {
            // A short all-zero tail is legal alignment padding.
            if remaining.iter().all(|byte| *byte == 0) {
                break;
            }
            return Err(SysError::EINVAL);
        }
        let header = unsafe { ptr::read_unaligned(remaining.as_ptr() as *const CmsgHdr) };
        if header.cmsg_len < mem::size_of::<CmsgHdr>() || header.cmsg_len > remaining.len() {
            return Err(SysError::EINVAL);
        }
        if header.cmsg_level != SOL_SOCKET {
            return Err(SysError::EINVAL);
        }
        let payload = &remaining[mem::size_of::<CmsgHdr>()..header.cmsg_len];
        match header.cmsg_type {
            SCM_RIGHTS => {
                if payload.is_empty() || payload.len() % mem::size_of::<i32>() != 0 {
                    return Err(SysError::EINVAL);
                }
                let count = payload.len() / mem::size_of::<i32>();
                if rights.len().checked_add(count).ok_or(SysError::EINVAL)? > SCM_MAX_FD {
                    return Err(SysError::EINVAL);
                }
                let mut raw_fds = Vec::new();
                raw_fds
                    .try_reserve_exact(count)
                    .map_err(|_| SysError::ENOMEM)?;
                for raw in payload.chunks_exact(mem::size_of::<i32>()) {
                    let fd = i32::from_ne_bytes(raw.try_into().unwrap());
                    if fd < 0 {
                        return Err(SysError::EBADF);
                    }
                    raw_fds.push(fd as usize);
                }
                let descriptions = task.with_fd_table(|table| {
                    raw_fds
                        .iter()
                        .map(|fd| {
                            table.get_fd_info(*fd).and_then(|entry| {
                                if crate::syscall::fd::file_is_secretmem(&entry.file) {
                                    return Err(SysError::EPERM);
                                }
                                // Descriptor flags belong to the receiving fd
                                // and never cross SCM_RIGHTS.  The explicit
                                // OFD lifetime does cross and remains alive
                                // while the rights message is queued.
                                Ok(entry.with_flags(FdFlags::empty()))
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()
                })?;
                rights.extend(descriptions);
            }
            SCM_CREDENTIALS => {
                if payload.len() != mem::size_of::<SocketCredentials>() || credentials.is_some() {
                    return Err(SysError::EINVAL);
                }
                let supplied =
                    unsafe { ptr::read_unaligned(payload.as_ptr() as *const SocketCredentials) };
                if supplied.pid < 0 {
                    return Err(SysError::EINVAL);
                }
                let pid_ok = supplied.pid as usize == task.pid()
                    || task.has_capability(crate::task::cap::CapSet::SysAdmin);
                let uid_ok = [task.ruid(), task.euid(), task.suid()]
                    .contains(&(supplied.uid as i32))
                    || task.has_capability(crate::task::cap::CapSet::Setuid);
                let gid_ok = [task.rgid(), task.egid(), task.sgid()]
                    .contains(&(supplied.gid as i32))
                    || task.has_capability(crate::task::cap::CapSet::Setgid);
                if !pid_ok || !uid_ok || !gid_ok {
                    return Err(SysError::EPERM);
                }
                credentials = Some(supplied);
            }
            _ => return Err(SysError::EINVAL),
        }
        offset = offset
            .checked_add(cmsg_align(header.cmsg_len).ok_or(SysError::EINVAL)?)
            .ok_or(SysError::EINVAL)?;
        if offset > control.len() {
            // The final cmsg need not include its trailing alignment bytes.
            if header.cmsg_len == remaining.len() {
                break;
            }
            return Err(SysError::EINVAL);
        }
    }
    Ok(SocketAncillary {
        rights,
        credentials,
    })
}

fn append_cmsg(
    output: &mut Vec<u8>,
    capacity: usize,
    cmsg_type: i32,
    payload: &[u8],
) -> SockResult<bool> {
    let length = mem::size_of::<CmsgHdr>()
        .checked_add(payload.len())
        .ok_or(SysError::EINVAL)?;
    let aligned = cmsg_align(length).ok_or(SysError::EINVAL)?;
    let remaining = capacity.checked_sub(output.len()).ok_or(SysError::EINVAL)?;
    // The final cmsghdr is allowed to end at CMSG_LEN without trailing
    // CMSG_SPACE padding. A following record still requires alignment.
    let space = if aligned <= remaining {
        aligned
    } else {
        length
    };
    if space > remaining {
        return Ok(false);
    }
    output
        .try_reserve_exact(space)
        .map_err(|_| SysError::ENOMEM)?;
    let header = CmsgHdr {
        cmsg_len: length,
        cmsg_level: SOL_SOCKET,
        cmsg_type,
    };
    let header_bytes = unsafe {
        core::slice::from_raw_parts(
            (&header as *const CmsgHdr).cast::<u8>(),
            mem::size_of::<CmsgHdr>(),
        )
    };
    output.extend_from_slice(header_bytes);
    output.extend_from_slice(payload);
    output.resize(output.len() + (space - length), 0);
    Ok(true)
}

fn install_received_rights(
    task: &Arc<TaskBlock>,
    rights: Vec<FdInfo>,
    limit: usize,
    cloexec: bool,
) -> SockResult<(Vec<i32>, bool)> {
    let wanted = rights.len().min(limit);
    let mut installed = Vec::new();
    installed
        .try_reserve_exact(wanted)
        .map_err(|_| SysError::ENOMEM)?;
    let mut truncated = rights.len() > limit;

    for (index, mut description) in rights.into_iter().enumerate() {
        if index >= limit {
            continue;
        }
        description.flags = if cloexec {
            FdFlags::CLOEXEC
        } else {
            FdFlags::empty()
        };
        let mut pending = Some(description);
        let result = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
        drop(pending);
        match result {
            Ok(fd) => installed.push(fd as i32),
            Err(SysError::EMFILE) => {
                truncated = true;
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok((installed, truncated))
}

fn remove_received_rights(task: &Arc<TaskBlock>, fds: &[i32]) {
    let mut retired = Vec::new();
    task.with_mut_fd_table(|table| {
        for fd in fds {
            if let Ok(entry) = table.remove(*fd as usize) {
                retired.push(entry);
            }
        }
    });
    drop(retired);
}

pub async fn sys_sendmmsg(sockfd: usize, msgvec: usize, vlen: usize, flags: usize) -> SysResult {
    if vlen == 0 {
        return Ok(0);
    }
    if vlen > IOV_MAX {
        return Err(SysError::EINVAL);
    }
    let cur = current_task().unwrap().clone();
    // 仅校验 fd 确为 socket；逐条复用 sys_sendmsg 真正发送。
    cur.with_fd_table(|table| table.get_file(sockfd))?
        .downcast_ref::<socket::Socket>()
        .ok_or(SysError::ENOTSOCK)?;

    let stride = mem::size_of::<MmsgHdr>();
    let mut done = 0usize;
    for idx in 0..vlen {
        let entry_addr = idx
            .checked_mul(stride)
            .and_then(|offset| msgvec.checked_add(offset))
            .ok_or(SysError::EFAULT)?;
        let mut entry = read_val::<MmsgHdr>(entry_addr)?;

        let written = match sys_sendmsg(sockfd, entry_addr, flags).await {
            Ok(n) => n,
            // 首条就失败要把错误透出；已成功若干条后再失败则返回已发条数。
            Err(_) if done > 0 => return Ok(done as isize),
            Err(err) => return Err(err),
        };
        entry.msg_len = written as u32;
        write_val(entry_addr, entry)?;
        done += 1;
    }
    Ok(done as isize)
}

/// Receive a vector of messages. Each element reuses recvmsg's validated
/// scatter/address path; a relative timeout bounds the entire vector.
pub async fn sys_recvmmsg(
    sockfd: usize,
    msgvec: usize,
    vlen: usize,
    flags: usize,
    timeout_ptr: usize,
) -> SysResult {
    if vlen == 0 || vlen > IOV_MAX {
        return Err(SysError::EINVAL);
    }
    let known = MsgFlags::from_bits(flags as u32).ok_or(SysError::EINVAL)?;
    let wait_for_one = known.contains(MsgFlags::MSG_WAITFORONE);
    let recv_flags = (known.bits() & !MsgFlags::MSG_WAITFORONE.bits()) as usize;
    let deadline = if timeout_ptr == 0 {
        None
    } else {
        let timeout = read_val::<TimeSpec>(timeout_ptr)?;
        if !timeout.is_valid() {
            return Err(SysError::EINVAL);
        }
        let duration: Duration = timeout.into();
        Some(get_current_time_duration() + duration)
    };

    let stride = mem::size_of::<MmsgHdr>();
    let mut done = 0usize;
    for index in 0..vlen {
        let entry_addr = index
            .checked_mul(stride)
            .and_then(|offset| msgvec.checked_add(offset))
            .ok_or(SysError::EFAULT)?;
        let received = if let Some(end) = deadline {
            let now = get_current_time_duration();
            if now >= end {
                break;
            }
            match TimedTaskFut::new(end - now, sys_recvmsg(sockfd, entry_addr, recv_flags)).await {
                TimedTaskRes::OK(result) => result,
                TimedTaskRes::TimedOut => break,
            }
        } else {
            sys_recvmsg(sockfd, entry_addr, recv_flags).await
        };
        match received {
            Ok(length) => {
                let mut entry = read_val::<MmsgHdr>(entry_addr)?;
                entry.msg_len = length as u32;
                write_val(entry_addr, entry)?;
                done += 1;
            }
            Err(_) if done != 0 => break,
            Err(error) => return Err(error),
        }
        if wait_for_one {
            break;
        }
    }
    if let (Some(end), true) = (deadline, timeout_ptr != 0) {
        let remaining = end.saturating_sub(get_current_time_duration());
        write_val(timeout_ptr, TimeSpec::from(remaining))?;
    }
    Ok(done as isize)
}

/// 经由面向连接或非面向连接的套接字发出一条消息。
pub async fn sys_sendmsg(fd: usize, msg: usize, flags: usize) -> SysResult {
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    // ★ SMP 修复：sk.send 这个 .await 跨越之后，再去 deref task 会落到已被换走的 current
    //   槽位上，所以这里必须握住 owned Arc。
    let cur = current_task().unwrap().clone();
    let msg_flags = MsgFlags::from_bits(flags as u32).ok_or(SysError::EINVAL)?;
    let sock_obj = lookup_socket(&cur, fd)?;
    if sock_obj.domain == SaFamily::Packet {
        return Err(SysError::EOPNOTSUPP);
    }
    let hdr = read_val::<MsgHdr>(msg)?;
    #[cfg(feature = "field_trace")]
    if sock_obj.domain == SaFamily::Netlink {
        crate::println!(
            "[NETLINK_SYSCALL_PROBE] op=sendmsg tid={} fd={} flags={:#x} name={:#x}/{} iov={:#x}/{} control={:#x}/{}",
            cur.gettid(),
            fd,
            flags,
            hdr.msg_name,
            hdr.msg_namelen,
            hdr.msg_iov,
            hdr.msg_iovlen,
            hdr.msg_control,
            hdr.msg_controllen,
        );
    }

    // 只有非 AF_ALG / 非 AF_UNIX 且带名字时才解析目的端点。
    if sock_obj.domain == SaFamily::Netlink && hdr.msg_namelen > 0 {
        let destination = sockaddr_reader(hdr.msg_name, hdr.msg_namelen as usize, &cur)?;
        if unsafe { destination.netlink.port_id } != 0 {
            return Err(SysError::ECONNREFUSED);
        }
    }
    let needs_name = !matches!(
        sock_obj.domain,
        SaFamily::Alg | SaFamily::AfUnix | SaFamily::Netlink
    );
    let dest_ep = if needs_name && hdr.msg_namelen > 0 {
        if sock_obj.sk_type == SocketType::STREAM {
            return Err(SysError::EISCONN);
        }
        Some(read_inet_destination(
            &sock_obj,
            hdr.msg_name,
            hdr.msg_namelen as usize,
            &cur,
        )?)
    } else {
        None
    };
    if let Some(endpoint) = dest_ep {
        validate_inet_destination(&sock_obj, endpoint)?;
    }

    let iov_count = hdr.msg_iovlen as usize;
    if iov_count > IOV_MAX {
        return Err(SysError::EMSGSIZE);
    }
    let iov_view = UserMutSlice::new(hdr.msg_iov as *const IoVec, iov_count)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    let mut iov_list = Vec::new();
    iov_list
        .try_reserve_exact(iov_count)
        .map_err(|_| SysError::ENOMEM)?;
    iov_list.extend_from_slice(iov_view.to_ref());
    drop(iov_view);

    // 待办：af_alg 场景下使用控制数据
    let control_len = hdr.msg_controllen as usize;
    let mut control = try_kernel_bytes(control_len)?;
    if control_len != 0 {
        let ctrl_view = UserMutSlice::new(hdr.msg_control as *const u8, control_len)
            .ensure_read(&mut cur.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        control.copy_from_slice(ctrl_view.to_ref());
        drop(ctrl_view);
    }

    let total_bytes = iov_list.iter().try_fold(0usize, |total, entry| {
        total.checked_add(entry.len).ok_or(SysError::EMSGSIZE)
    })?;
    if total_bytes > 1024 * 1024 {
        return Err(SysError::EMSGSIZE);
    }
    let mut gathered = try_kernel_bytes(total_bytes)?;
    if total_bytes > 0 {
        // 先把每个非空 iov 都校验一遍，确认全部可读后才动手聚合，避免半途搬运越权数据。
        for entry in iov_list.iter().filter(|e| e.len > 0) {
            UserMutSlice::new(entry.base as *const u8, entry.len)
                .ensure_read(&mut cur.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?;
        }
        let mut cursor = 0;
        for entry in iov_list.iter().filter(|entry| entry.len > 0) {
            let seg_len = entry.len;
            let chunk = UserMutSlice::new(entry.base as *const u8, entry.len)
                .ensure_read(&mut cur.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?;
            gathered[cursor..cursor + seg_len].copy_from_slice(chunk.to_ref());
            drop(chunk);
            cursor += seg_len;
        }
    }
    if sock_obj.domain == SaFamily::Alg {
        return alg_submit(
            &sock_obj,
            gathered.as_slice(),
            &control,
            msg_flags.contains(MsgFlags::MSG_MORE),
        );
    }

    if let Sock::SocketPair(pair) = &sock_obj.sk {
        let mut ancillary = parse_unix_ancillary(&control, &cur)?;
        if pair.peer_wants_credentials() && ancillary.credentials.is_none() {
            ancillary.credentials = Some(SocketCredentials {
                pid: cur.namespace_pid() as i32,
                uid: cur.euid() as u32,
                gid: cur.egid() as u32,
            });
        }
        let ancillary = (!ancillary.is_empty()).then_some(ancillary);
        return pair
            .send_with_ancillary(gathered.as_slice(), ancillary)
            .await
            .map(|written| written as isize);
    }
    if let Sock::Unix(unix) = &sock_obj.sk {
        let mut ancillary = parse_unix_ancillary(&control, &cur)?;
        if !unix.is_datagram() && unix.peer_wants_credentials() && ancillary.credentials.is_none() {
            ancillary.credentials = Some(current_socket_credentials(&cur));
        }
        let ancillary = (!ancillary.is_empty()).then_some(ancillary);
        if unix.is_datagram() {
            let destination = if hdr.msg_name == 0 {
                None
            } else {
                let raw = sockaddr_reader(hdr.msg_name, hdr.msg_namelen as usize, &cur)?;
                let address = unix_address_from_sockaddr(
                    unsafe { raw.unix },
                    hdr.msg_namelen as usize,
                    &cur,
                )?;
                if let UnixAddress::Path(path) = &address {
                    let dentry = global_find_dentry(path)?;
                    if dentry.is_negative() {
                        return Err(SysError::ENOENT);
                    }
                    if dentry
                        .inode()
                        .is_none_or(|inode| inode.inode_type() != InodeMode::SOCKET)
                    {
                        return Err(SysError::ECONNREFUSED);
                    }
                }
                Some(address)
            };
            return crate::task::signal::interruptible_await(unix.send_datagram(
                gathered.as_slice(),
                ancillary,
                destination,
                current_socket_credentials(&cur),
                msg_flags.contains(MsgFlags::MSG_DONTWAIT)
                    || sock_obj.flags().contains(OpenFlags::O_NONBLOCK),
            ))
            .await
            .map_err(|_| SysError::EINTR)?
            .map(|written| written as isize);
        }
        if hdr.msg_name != 0 {
            return Err(SysError::EISCONN);
        }
        return unix
            .send_with_ancillary(gathered.as_slice(), ancillary)
            .await
            .map(|written| written as isize);
    }
    if control_len != 0 {
        // Ancillary SOL_SOCKET records are meaningful only on AF_UNIX in the
        // currently implemented protocol families.
        return Err(SysError::EOPNOTSUPP);
    }

    // ★[A1] 与 sys_sendto 同一缺陷的孪生窗口:此前是【裸 await】,两样都没设,SIGTERM 完全唤不醒。
    //   同款 interruptible_await 包裹,信号胜出 → EINTR。
    let outcome = match crate::task::signal::interruptible_await(
        sock_obj.sk.send(gathered.as_slice(), dest_ep),
    )
    .await
    {
        Ok(res) => res.map(|written| written as isize),
        Err(()) => Err(SysError::EINTR),
    };
    #[cfg(feature = "field_trace")]
    if sock_obj.domain == SaFamily::Netlink {
        crate::println!(
            "[NETLINK_SYSCALL_PROBE] op=sendmsg-result tid={} fd={} bytes={} result={:?}",
            cur.gettid(),
            fd,
            gathered.len(),
            outcome,
        );
    }
    outcome
}

bitflags::bitflags! {
    /// `recv`/`send` 使用的标志位（取自 `<sys/socket.h>`）。
    pub struct MsgFlags: u32 {
        const MSG_OOB         = 0x01;        // 处理带外数据
        const MSG_PEEK        = 0x02;        // 窥视待收消息而不消费
        const MSG_DONTROUTE   = 0x04;        // 不走本地路由
        const MSG_CTRUNC      = 0x08;        // 控制数据在投递前丢失
        const MSG_PROXY       = 0x10;        // 提供或索取第二个地址
        const MSG_TRUNC       = 0x20;
        const MSG_DONTWAIT    = 0x40;        // 非阻塞 IO
        const MSG_EOR         = 0x80;        // 记录结束
        const MSG_WAITALL     = 0x100;       // 等待整个请求满足
        const MSG_FIN         = 0x200;
        const MSG_SYN         = 0x400;
        const MSG_CONFIRM     = 0x800;       // 确认路径有效
        const MSG_RST         = 0x1000;
        const MSG_ERRQUEUE    = 0x2000;      // 从错误队列取消息
        const MSG_NOSIGNAL    = 0x4000;      // 不产生 SIGPIPE
        const MSG_MORE        = 0x8000;      // 发送方后续还有数据
        const MSG_WAITFORONE  = 0x10000;     // 至少等到一个数据包
        const MSG_BATCH       = 0x40000;     // sendmmsg：还有更多消息要发
        const MSG_ZEROCOPY    = 0x4000000;   // 内核路径直接使用用户数据
        const MSG_FASTOPEN    = 0x20000000;  // 在 TCP SYN 中携带数据
        const MSG_CMSG_CLOEXEC= 0x40000000;  // 给 SCM_RIGHTS 传来的 fd 置 CLOEXEC
    }
}

/// 从面向连接或非面向连接的套接字上收取一条消息。
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/syscall/net.rs
pub async fn sys_recvmsg(fd: usize, msg: usize, flags: usize) -> SysResult {
    if (fd as isize) < 0 {
        return Err(SysError::EBADF);
    }
    let msg_flags = MsgFlags::from_bits(flags as u32).ok_or(SysError::EINVAL)?;
    if msg_flags.contains(MsgFlags::MSG_OOB) {
        return Err(SysError::EINVAL);
    }
    if msg_flags.contains(MsgFlags::MSG_ERRQUEUE) {
        return Err(SysError::EAGAIN);
    }

    // ★ SMP 修复：sys_recvmsg 收尾的 await 之后还要把当前任务交给 sockaddr_writer 再用一次，
    //   而 per-cpu 借用此刻可能已经指向被换走的任务，因此必须握住 owned Arc。
    let cur = current_task().unwrap().clone();
    let sock_obj = lookup_socket(&cur, fd)?;
    if sock_obj.domain == SaFamily::Packet {
        return Err(SysError::EOPNOTSUPP);
    }
    let hdr = read_val::<MsgHdr>(msg)?;

    const MAX_CONTROL: usize = 64 * 1024;
    if hdr.msg_controllen > MAX_CONTROL {
        return Err(SysError::EMSGSIZE);
    }
    if hdr.msg_controllen != 0 {
        let control = UserMutSlice::new(hdr.msg_control as *mut u8, hdr.msg_controllen)
            .ensure_write(&mut cur.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        drop(control);
    }
    if (hdr.msg_iovlen as isize) < 0 {
        return Err(SysError::EMSGSIZE);
    }
    let iov_count = hdr.msg_iovlen as usize;
    if iov_count > IOV_MAX {
        return Err(SysError::EMSGSIZE);
    }
    let iov_view = UserMutSlice::new(hdr.msg_iov as *const IoVec, iov_count)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    let mut iov_list = Vec::new();
    iov_list
        .try_reserve_exact(iov_count)
        .map_err(|_| SysError::ENOMEM)?;
    iov_list.extend_from_slice(iov_view.to_ref());
    drop(iov_view);
    let total_bytes = iov_list.iter().try_fold(0usize, |total, entry| {
        total.checked_add(entry.len).ok_or(SysError::EMSGSIZE)
    })?;
    let unix_datagram = matches!(&sock_obj.sk, Sock::Unix(unix) if unix.is_datagram());
    if total_bytes == 0 && !unix_datagram {
        // Linux netlink supports the standard datagram-sizing idiom:
        // recvmsg(MSG_PEEK|MSG_TRUNC) with an empty iovec returns the next
        // message length without consuming it. iproute2 treats a zero return
        // as EOF and aborts every dump, even though the response is queued.
        if sock_obj.domain == SaFamily::Netlink
            && msg_flags.contains(MsgFlags::MSG_PEEK)
            && msg_flags.contains(MsgFlags::MSG_TRUNC)
        {
            if let Sock::Netlink(netlink) = &sock_obj.sk {
                return netlink.peek_response_len().map(|length| length as isize);
            }
        }
        return Ok(0);
    }
    if total_bytes > 1024 * 1024 {
        return Err(SysError::EMSGSIZE);
    }
    // recv 之前先确认所有非空 iov 缓冲都可写；任一非法就立刻失败，避免白白消费套接字里的数据。
    for entry in iov_list.iter().filter(|e| e.len > 0) {
        let destination = UserMutSlice::new(entry.base as *mut u8, entry.len)
            .ensure_write(&mut cur.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        drop(destination);
    }
    // ★[抗OOM] 收缓冲大小由用户 iov 总长决定：fallible 分配，失败回 ENOMEM 而非 panic 崩内核。
    let mut staging = try_kernel_bytes(total_bytes)?;
    // ★[丢唤醒根治·补完] 与 sys_recvfrom 同一缺陷的孪生窗口:裸 await 不可被信号打断。
    //   同款 interruptible_await 包裹,信号胜出→EINTR。
    let nonblocking = msg_flags.contains(MsgFlags::MSG_DONTWAIT)
        || sock_obj.flags().contains(OpenFlags::O_NONBLOCK);
    let (mut got, mut full_message_len, src_ep, unix_source, ancillary_records) = loop {
        let received = if sock_obj.domain == SaFamily::Alg {
            let got = sock_obj
                .alg_request
                .lock()
                .read_output(&mut staging, msg_flags.contains(MsgFlags::MSG_PEEK))?;
            (
                got,
                got,
                crate::net::addr::ZERO_IPV4_ENDPOINT,
                None,
                Vec::new(),
            )
        } else {
            match &sock_obj.sk {
                Sock::SocketPair(pair) => {
                    let (got, ancillary) = pair.recv_with_ancillary(&mut staging).await?;
                    (
                        got,
                        got,
                        crate::net::addr::ZERO_IPV4_ENDPOINT,
                        None,
                        ancillary,
                    )
                }
                Sock::Unix(unix) => {
                    if unix.is_datagram() {
                        let received =
                            crate::task::signal::interruptible_await(unix.recv_datagram(
                                &mut staging,
                                msg_flags.contains(MsgFlags::MSG_PEEK),
                                nonblocking,
                            ))
                            .await
                            .map_err(|_| SysError::EINTR)??;
                        (
                            received.copied,
                            received.message_len,
                            crate::net::addr::ZERO_IPV4_ENDPOINT,
                            received.source,
                            received.ancillary,
                        )
                    } else {
                        let (got, ancillary) = unix.recv_with_ancillary(&mut staging).await?;
                        (
                            got,
                            got,
                            crate::net::addr::ZERO_IPV4_ENDPOINT,
                            None,
                            ancillary,
                        )
                    }
                }
                _ => {
                    let receive = match &sock_obj.sk {
                        Sock::TCP(tcp) if msg_flags.contains(MsgFlags::MSG_PEEK) => {
                            crate::task::signal::interruptible_await(tcp.recv_peek(&mut staging))
                                .await
                        }
                        _ => {
                            crate::task::signal::interruptible_await(sock_obj.sk.recv(&mut staging))
                                .await
                        }
                    };
                    let (got, source) = match receive {
                        Ok(r) => r?,
                        Err(()) => return Err(SysError::EINTR),
                    };
                    (got, got, source, None, Vec::new())
                }
            }
        };
        let admitted = sock_obj.filter_received(&staging[..received.0]);
        if admitted == 0 && received.1 != 0 {
            if nonblocking || msg_flags.contains(MsgFlags::MSG_PEEK) {
                return Err(SysError::EAGAIN);
            }
            // Dropped ancillary fd references are released with `received`.
            continue;
        }
        break (
            admitted,
            received.1.min(admitted),
            received.2,
            received.3,
            received.4,
        );
    };

    // 把收到的字节按 iov 顺序散布回各用户缓冲，写满 got 字节即止。
    let mut filled = 0usize;
    for entry in &iov_list {
        if filled >= got {
            break;
        }
        let seg = entry.len.min(got - filled);
        let destination = match writer_slice::<u8>(entry.base, seg) {
            Ok(destination) => destination,
            Err(_) if filled != 0 => return Ok(filled as isize),
            Err(error) => return Err(error),
        };
        destination
            .to_mut()
            .copy_from_slice(&staging[filled..filled + seg]);
        drop(destination);
        filled += seg;
    }

    let mut received_rights = Vec::new();
    let mut received_credentials = None;
    for mut record in ancillary_records {
        received_rights
            .try_reserve(record.rights.len())
            .map_err(|_| SysError::ENOMEM)?;
        received_rights.append(&mut record.rights);
        if received_credentials.is_none() {
            received_credentials = record.credentials;
        }
    }

    let control_capacity = hdr.msg_controllen;
    let mut max_rights = if control_capacity >= mem::size_of::<CmsgHdr>() + mem::size_of::<i32>() {
        (control_capacity - mem::size_of::<CmsgHdr>()) / mem::size_of::<i32>()
    } else {
        0
    };
    max_rights = max_rights.min(received_rights.len());
    // Reserve every control byte before installing descriptors. Afterwards
    // no allocation failure can expose an fd that userspace was never told.
    let mut control_output = Vec::new();
    control_output
        .try_reserve_exact(control_capacity)
        .map_err(|_| SysError::ENOMEM)?;
    let mut rights_payload = try_kernel_bytes(max_rights * mem::size_of::<i32>())?;
    let (installed_fds, mut control_truncated) = install_received_rights(
        &cur,
        received_rights,
        max_rights,
        msg_flags.contains(MsgFlags::MSG_CMSG_CLOEXEC),
    )?;
    rights_payload.truncate(installed_fds.len() * mem::size_of::<i32>());
    for (slot, installed) in rights_payload
        .chunks_exact_mut(mem::size_of::<i32>())
        .zip(installed_fds.iter())
    {
        slot.copy_from_slice(&installed.to_ne_bytes());
    }
    if !installed_fds.is_empty()
        && !append_cmsg(
            &mut control_output,
            control_capacity,
            SCM_RIGHTS,
            &rights_payload,
        )?
    {
        control_truncated = true;
        remove_received_rights(&cur, &installed_fds);
    }
    if let Some(credentials) = received_credentials {
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&credentials as *const SocketCredentials).cast::<u8>(),
                mem::size_of::<SocketCredentials>(),
            )
        };
        if !append_cmsg(
            &mut control_output,
            control_capacity,
            SCM_CREDENTIALS,
            bytes,
        )? {
            control_truncated = true;
        }
    }

    if !control_output.is_empty() {
        let destination = match writer_slice::<u8>(hdr.msg_control, control_output.len()) {
            Ok(destination) => destination,
            Err(error) => {
                remove_received_rights(&cur, &installed_fds);
                return Err(error);
            }
        };
        destination.to_mut().copy_from_slice(&control_output);
        drop(destination);
    }

    // recvmsg 的 msg_namelen 是“结构体中的容量值”，不是 recvfrom 那种
    // `socklen_t *`。旧代码把值 16 当成用户指针 0x10 交给 sockaddr_writer，
    // 因而任何带 msg_name 的 recvmsg 都稳定 EFAULT，musl getaddrinfo 随即
    // 折算成 EAI_AGAIN。这里按值容量写地址，再把实际长度回填到 msghdr。
    let mut result_hdr = hdr;
    if hdr.msg_name != 0 {
        if let Sock::Unix(unix) = &sock_obj.sk {
            let stream_peer = (!unix.is_datagram())
                .then(|| unix.peer_address())
                .transpose()?
                .flatten();
            let source = unix_source.as_ref().or(stream_peer.as_ref());
            result_hdr.msg_namelen =
                unix_sockaddr_write_value(&cur, hdr.msg_name, hdr.msg_namelen as usize, source)?
                    as u32;
        } else if sock_obj.domain == SaFamily::Netlink {
            let source_addr = sock_obj
                .sk
                .peer_addr()
                .unwrap_or_else(|_| SockAddr::unnamed_unix());
            result_hdr.msg_namelen =
                sockaddr_write_value(&cur, hdr.msg_name, hdr.msg_namelen as usize, source_addr)?
                    as u32;
        } else {
            let source_addr = SockAddr::from_endpoint_for_family(src_ep, sock_obj.domain);
            result_hdr.msg_namelen =
                sockaddr_write_value(&cur, hdr.msg_name, hdr.msg_namelen as usize, source_addr)?
                    as u32;
        }
    } else {
        result_hdr.msg_namelen = 0;
    }
    result_hdr.msg_controllen = control_output.len();
    let mut output_flags = MsgFlags::empty();
    if control_truncated {
        output_flags |= MsgFlags::MSG_CTRUNC;
    }
    if full_message_len > got {
        output_flags |= MsgFlags::MSG_TRUNC;
    }
    result_hdr.msg_flags = output_flags.bits() as i32;
    if let Err(error) = write_val(msg, result_hdr) {
        remove_received_rights(&cur, &installed_fds);
        return Err(error);
    }
    let returned = if msg_flags.contains(MsgFlags::MSG_TRUNC) {
        full_message_len as isize
    } else {
        filled as isize
    };
    #[cfg(feature = "field_trace")]
    if msg_flags.contains(MsgFlags::MSG_PEEK) {
        crate::println!(
            "[WGET_SYSCALL_PROBE] op=recvmsg tid={} fd={} flags={:#x} requested={} returned={} peek=true",
            cur.gettid(),
            fd,
            flags,
            total_bytes,
            returned,
        );
    }
    Ok(returned)
}

pub fn sockaddr_reader(
    addr: usize,
    addr_len: usize,
    task: &Arc<TaskBlock>,
) -> Result<SockAddr, SysError> {
    let family_raw = *UserMutPtr::new(addr as *const u16)
        .ensure_read(&mut task.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .to_ref();
    let fam = SaFamily::try_from(family_raw)?;
    log::info!(
        "[sockaddr_reader] family: {:?}, addr_len: {}",
        fam,
        addr_len
    );

    match fam {
        SaFamily::AfInet => {
            if addr_len < size_of::<SockAddrV4Raw>() {
                return Err(SysError::EINVAL);
            }
            let ipv4 = *UserMutPtr::new(addr as *const SockAddrV4Raw)
                .ensure_read(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_ref();
            Ok(SockAddr { ipv4 })
        }
        SaFamily::AfInet6 => {
            if addr_len < size_of::<SockAddrV6Raw>() {
                return Err(SysError::EINVAL);
            }
            let ipv6 = *UserMutPtr::new(addr as *const SockAddrV6Raw)
                .ensure_read(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_ref();
            // Validate the compatibility mapping at the ABI boundary. This
            // keeps an unsupported native-v6 address from reaching a v4-only
            // transport and later failing with a misleading error.
            ipv6.mapped_endpoint()?;
            Ok(SockAddr { ipv6 })
        }
        SaFamily::Alg => {
            if addr_len < size_of::<SockAddrAlg>() {
                return Err(SysError::EINVAL);
            }
            let alg = *UserMutPtr::new(addr as *const SockAddrAlg)
                .ensure_read(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_ref();
            Ok(SockAddr { alg })
        }
        SaFamily::AfUnix => {
            /*
             * ★ [LTP优化记录-20260505-P3-afunix-short-sockaddr]
             * 涉及的测试点：creat08/open10 musl（`LoongArch输出.txt` 行5132/9960；`Riscv输出.txt` 行5215/10160）
             * 缘由：
             *   musl 的 `nscd_query()` 在连接 `/var/run/nscd/socket` 时并不会传完整的
             *   `sizeof(struct sockaddr_un)`，而是用一个裁短的结构体，并把 `sizeof(addr)` 当作
             *   `addrlen` 传给 `connect()`。老实现一律要求 AF_UNIX 地址必须是完整的 110 字节，
             *   就会把这种 Linux 上合法的短 pathname-socket 地址误判成 `EINVAL`，进而把
             *   `getgrgid()` 的 nscd 回退链路带成硬错误。
             * 设计取舍：
             *   这里改成按 `addr_len` 只拷用户实际给出的那几个 `sun_path` 字节，剩下的补零；
             *   既能兼容短 AF_UNIX 地址，又不去放松对 IPv4/IPv6/AF_ALG 的长度要求。
             */
            const HEAD: usize = size_of::<u16>();
            if addr_len < HEAD {
                return Err(SysError::EINVAL);
            }
            let mut un = SockAddrUnixRaw {
                family: fam as u16,
                path: [0; 108],
            };
            let take = (addr_len - HEAD).min(un.path.len());
            if take > 0 {
                let path_src = UserMutSlice::new((addr + HEAD) as *const u8, take)
                    .ensure_read(&mut task.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                un.path[..take].copy_from_slice(path_src.to_ref());
            }
            Ok(SockAddr { unix: un })
        }
        SaFamily::Netlink => {
            if addr_len < size_of::<crate::net::netlink_socket::SockAddrNl>() {
                return Err(SysError::EINVAL);
            }
            let netlink = *UserMutPtr::new(addr as *const crate::net::netlink_socket::SockAddrNl)
                .ensure_read(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_ref();
            Ok(SockAddr { netlink })
        }
        _ => Err(SysError::EINVAL),
    }
}

/// 按调用者给出的容量值写一个 sockaddr，并返回该地址族的完整结构长度。
/// recvmsg 的 msg_namelen 采用这种“值”语义；recvfrom 的 socklen_t 指针
/// 由下方 sockaddr_writer 读取后也复用这里。
fn sockaddr_write_value(
    task: &Arc<TaskBlock>,
    addr: usize,
    user_cap: usize,
    sock_addr: SockAddr,
) -> SockResult<usize> {
    let (src_ptr, need_len) = unsafe {
        match SaFamily::try_from(sock_addr.family)? {
            SaFamily::AfInet => (
                ptr::addr_of!(sock_addr.ipv4) as *const u8,
                size_of::<SockAddrV4Raw>(),
            ),
            SaFamily::AfInet6 => (
                ptr::addr_of!(sock_addr.ipv6) as *const u8,
                size_of::<SockAddrV6Raw>(),
            ),
            SaFamily::AfUnix => (
                ptr::addr_of!(sock_addr.unix) as *const u8,
                size_of::<SockAddrUnixRaw>(),
            ),
            SaFamily::Netlink => (
                ptr::addr_of!(sock_addr.netlink) as *const u8,
                size_of::<crate::net::netlink_socket::SockAddrNl>(),
            ),
            _ => return Err(SysError::EINVAL),
        }
    };

    let to_write = user_cap.min(need_len);
    if to_write > 0 {
        if addr == 0 {
            return Err(SysError::EFAULT);
        }
        let dst = UserMutSlice::new(addr as *mut u8, to_write)
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        unsafe {
            copy_nonoverlapping(src_ptr, dst.to_mut().as_mut_ptr(), to_write);
        }
    }
    Ok(need_len)
}

fn unix_sockaddr_write_value(
    task: &Arc<TaskBlock>,
    addr: usize,
    user_cap: usize,
    address: Option<&UnixAddress>,
) -> SockResult<usize> {
    let sock_addr = address
        .map(UnixAddress::to_sockaddr)
        .unwrap_or_else(SockAddr::unnamed_unix);
    let need_len = address
        .map(UnixAddress::abi_len)
        .unwrap_or(core::mem::size_of::<u16>());
    let to_write = user_cap.min(need_len);
    if to_write != 0 {
        if addr == 0 {
            return Err(SysError::EFAULT);
        }
        let destination = UserMutSlice::new(addr as *mut u8, to_write)
            .ensure_write(&mut task.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        unsafe {
            copy_nonoverlapping(
                ptr::addr_of!(sock_addr.unix).cast::<u8>(),
                destination.to_mut().as_mut_ptr(),
                to_write,
            );
        }
    }
    Ok(need_len)
}

fn unix_sockaddr_writer(
    task: &Arc<TaskBlock>,
    addr: usize,
    addr_len: usize,
    address: Option<&UnixAddress>,
) -> SockResult<()> {
    if addr == 0 {
        return Ok(());
    }
    let length = UserMutPtr::new(addr_len as *mut u32)
        .ensure_write(&mut task.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    let user_cap = *length.to_ref() as usize;
    if (user_cap as u32 as i32) < 0 {
        return Err(SysError::EINVAL);
    }
    let need_len = unix_sockaddr_write_value(task, addr, user_cap, address)?;
    length.write(need_len as u32);
    Ok(())
}

pub fn sockaddr_writer(
    task: &Arc<TaskBlock>,
    addr: usize,
    addr_len: usize,
    sock_addr: SockAddr,
) -> SockResult<()> {
    // 用户传 NULL 表示不关心地址回填，直接成功返回。
    if addr == 0 {
        return Ok(());
    }

    let user_cap = *UserMutPtr::new(addr_len as *const u32)
        .ensure_read(&mut task.get_vm_space().lock())
        .ok_or(SysError::EFAULT)? // 长度指针不可读即 EFAULT
        .to_ref() as usize;

    // 用户提供的缓冲长度按 int 解释，为负值（如 socklen_t = -1）即非法输入 → EINVAL。
    // 正常调用者只会传非负长度，走原有回填路径，故不影响任何合法调用。
    if (user_cap as u32 as i32) < 0 {
        return Err(SysError::EINVAL);
    }

    // ★ P0 重构：依据真实的 sockaddr 类型写回，绝不把整个 SockAddr union 灌进用户缓冲。
    // 老逻辑在用户只给了 16 字节 sockaddr_in 时仍想把整个 union 写出去，
    // 结果触发 EFAULT 或 family=0，使 accept4_01 在 getsockname 阶段 TBROK。
    let need_len = sockaddr_write_value(task, addr, user_cap, sock_addr)?;

    // 不论实际写出多少，回填的长度始终是该地址族的完整结构体大小。
    UserMutPtr::new(addr_len as *mut u32)
        .ensure_write(&mut task.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .write(need_len as u32);
    Ok(())
}

///设定主机名
pub async fn sys_sethostname(hostname_ptr: usize, len: usize) -> SysResult {
    // 长度按有符号解释，超出 [0, 64] 即非法；空指针无处可读。
    if !(0..=64).contains(&(len as isize)) {
        return Err(SysError::EINVAL);
    }
    if hostname_ptr == 0 {
        return Err(SysError::EFAULT);
    }
    if current_task().ok_or(SysError::ESRCH)?.euid() != 0 {
        return Err(SysError::EPERM);
    }
    let name_src = reader_slice::<u8>(hostname_ptr, len)?;
    let new_name = String::from_utf8(name_src.to_ref().to_vec()).map_err(|_| SysError::EINVAL)?;
    log::info!("[sys_hostname] hostname will be set {}", new_name);
    current_task()
        .ok_or(SysError::ESRCH)?
        .uts_namespace()
        .lock()
        .set_nodename(&new_name);
    Ok(0)
}

pub async fn sys_gethostname(hostname_ptr: usize, len: usize) -> SysResult {
    if hostname_ptr == 0 {
        return Err(SysError::EFAULT);
    }
    let cur_name = current_task()
        .ok_or(SysError::ESRCH)?
        .uts_namespace()
        .lock()
        .get_utsname()
        .nodename;
    let amount = core::cmp::min(len, cur_name.len());
    let name_dst = writer_slice::<u8>(hostname_ptr, amount)?;
    name_dst.to_mut().copy_from_slice(&cur_name[..amount]);
    Ok(0)
}

pub fn protocol_check(protocol: u8, sk_type: SocketType) -> SysResult {
    // protocol==0 表示按 socket type 取默认协议，无需核对，直接放行。
    let Some(nonzero) = (protocol != 0).then_some(protocol) else {
        return Ok(0);
    };
    // 显式指定但内核不认识/未实现的 IP 协议(如 SCTP=132)应回 EPROTONOSUPPORT
    // 而非 EINVAL —— 与 Linux socket(2) 语义一致(sendto02/bind04 的 SCTP 子例据此
    // 走 TCONF 跳过而非 TBROK 失败)。已识别的 protocol=0/TCP/UDP/ICMP 走原路径。
    let ip_proto = IpProtocol::try_from(nonzero).map_err(|_| SysError::EPROTONOSUPPORT)?;
    // 显式指定的协议必须与所要求的 socket type 配套，否则 EPROTONOSUPPORT。
    // 不在三种受约束协议之列的，按默认放行。
    let expected_type = match ip_proto {
        // Linux ping sockets use SOCK_DGRAM/IPPROTO_ICMP and do not require
        // a raw-IP backend. Raw ICMP remains rejected at socket creation.
        IpProtocol::Icmp => SocketType::DGRAM,
        IpProtocol::Tcp => SocketType::STREAM,
        IpProtocol::Udp => SocketType::DGRAM,
        _ => return Ok(0),
    };
    if !matches!(sk_type, t if t == expected_type) {
        return Err(SysError::EPROTONOSUPPORT);
    }
    Ok(0)
}
