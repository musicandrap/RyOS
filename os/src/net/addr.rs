use core::{fmt::Display, panic};

use crate::net::wire_util::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address, Ipv6Address};
use alloc::{fmt, format};

use crate::{net::crypto::SockAddrAlg, net::netlink_socket::SockAddrNl, syscall::SysError};

use super::SaFamily;

// ── 字节序换算的本地辅助 ──
//
// 用户态填写 sockaddr 的端口字段时按网络字节序（大端）存放，而 OPENRE 自研 TCP 栈在
// 内核内部统一使用主机序。下面两个 helper 把这条转换规则集中到一处，所有 IPv4/IPv6
// 入站/出站路径共用，避免在每个 impl 里散落重复的 `from_be`/`to_be` 调用。

/// 把用户态写入的端口（网络字节序）换算成内核内部使用的主机序。
#[inline]
fn port_from_user(net_port: u16) -> u16 {
    u16::from_be(net_port)
}

/// 把内核内部端口（主机序）换算成回填用户态的网络字节序。
#[inline]
fn port_to_user(host_port: u16) -> u16 {
    host_port.to_be()
}

/// 依据原始 IPv4 地址判定监听端点的绑定地址：全零视为未指定（None）。
#[inline]
fn listen_addr_v4(raw: Ipv4Address) -> Option<IpAddress> {
    (raw != Ipv4Address::UNSPECIFIED).then_some(IpAddress::Ipv4(raw))
}

#[derive(Clone, Copy)]
#[repr(C)]
/// 描述 IPv4 套接字地址的布局。
pub struct SockAddrV4Raw {
    /// 地址族标识（取值为 AF_INET）
    pub sin_family: u16,
    /// 通信端口
    pub sin_port: u16,
    /// 四字节 IPv4 地址
    pub sin_addr: Ipv4Address,
    /// 占位字节，使结构体大小对齐到 sockaddr_in
    pub sin_zero: [u8; 8],
}

/// Linux 64 位 `sockaddr_in6` ABI（28 字节）。
///
/// RyOS 当前的数据平面仍是 IPv4；该结构负责把常用的 IPv6 兼容地址
/// (`::`, `::1`, `::ffff:a.b.c.d`) 映射到现有 IPv4 通路，同时确保
/// 用户态看到的地址族、端口字节序和结构长度始终符合 AF_INET6 ABI。
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SockAddrV6Raw {
    pub sin6_family: u16,
    pub sin6_port: u16,
    pub sin6_flowinfo: u32,
    pub sin6_addr: Ipv6Address,
    pub sin6_scope_id: u32,
}

impl SockAddrV6Raw {
    fn mapped_ipv4(self) -> Result<Ipv4Address, SysError> {
        let bytes = self.sin6_addr.0;
        if self.sin6_addr.is_unspecified() {
            return Ok(Ipv4Address::UNSPECIFIED);
        }
        if self.sin6_addr.is_loopback() {
            return Ok(Ipv4Address::new(127, 0, 0, 1));
        }
        if self.sin6_addr.is_ipv4_mapped() {
            return Ok(Ipv4Address::new(bytes[12], bytes[13], bytes[14], bytes[15]));
        }
        // 本兼容层不伪造原生 IPv6 路由；无法落入 IPv4 数据平面的地址
        // 必须明确拒绝，避免把任意 IPv6 静默发送到错误主机。
        Err(SysError::EADDRNOTAVAIL)
    }
}

impl Into<IpEndpoint> for SockAddrV6Raw {
    fn into(self) -> IpEndpoint {
        // 调用点在转换前均通过 `mapped_ipv4_checked` 做过校验。
        let v4 = self
            .mapped_ipv4()
            .expect("validated AF_INET6 address must remain mappable");
        IpEndpoint::new(IpAddress::Ipv4(v4), port_from_user(self.sin6_port))
    }
}

impl SockAddrV6Raw {
    pub fn mapped_endpoint(self) -> Result<IpEndpoint, SysError> {
        Ok(IpEndpoint::new(
            IpAddress::Ipv4(self.mapped_ipv4()?),
            port_from_user(self.sin6_port),
        ))
    }

    pub fn mapped_listen_endpoint(self) -> Result<IpListenEndpoint, SysError> {
        let v4 = self.mapped_ipv4()?;
        Ok(IpListenEndpoint {
            addr: (v4 != Ipv4Address::UNSPECIFIED).then_some(IpAddress::Ipv4(v4)),
            port: port_from_user(self.sin6_port),
        })
    }

    pub fn from_mapped_endpoint(endpoint: IpEndpoint) -> Self {
        let v4 = match endpoint.addr {
            IpAddress::Ipv4(v4) => v4,
            IpAddress::Ipv6(v6) => {
                return Self {
                    sin6_family: SaFamily::AfInet6 as u16,
                    sin6_port: port_to_user(endpoint.port),
                    sin6_flowinfo: 0,
                    sin6_addr: v6,
                    sin6_scope_id: 0,
                }
            }
        };
        let sin6_addr = if v4 == Ipv4Address::UNSPECIFIED {
            Ipv6Address::UNSPECIFIED
        } else if v4.is_loopback() {
            Ipv6Address::LOOPBACK
        } else {
            let [a, b, c, d] = v4.0;
            Ipv6Address([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d])
        };
        Self {
            sin6_family: SaFamily::AfInet6 as u16,
            sin6_port: port_to_user(endpoint.port),
            sin6_flowinfo: 0,
            sin6_addr,
            sin6_scope_id: 0,
        }
    }
}

impl Into<IpEndpoint> for SockAddrV4Raw {
    fn into(self) -> IpEndpoint {
        // ★ 进入内核时，IPv4 sockaddr 的端口要由网络字节序翻成内核内部沿用的主机序。
        // 用户态填入 sockaddr_in.sin_port 时采用网络字节序（accept4_01.c 先 getsockname
        // 取端口再去 connect）。如果原封不动沿用这个 u16，glibc 的 htons/ntohs 链路上端口
        // 会被反着解析，使 TCP listen/connect/accept4 的成功路径变得不稳定。
        let host_port = port_from_user(self.sin_port);
        IpEndpoint::new(IpAddress::Ipv4(self.sin_addr), host_port)
    }
}

impl From<IpEndpoint> for SockAddrV4Raw {
    fn from(endpoint: IpEndpoint) -> Self {
        // ★ 往用户态回填 IPv4 端口时必须维持网络字节序。
        // accept4_01.c 会用标准 ntohs() 去解析 getsockname() 返回的 sockaddr_in；
        // 倘若内核写回的是主机序，后续连接就建立在两处错误互相抵消之上。改按网络
        // 字节序写回后，getsockname -> connect -> accept4 才与 Linux ABI 对齐。
        match endpoint.addr {
            IpAddress::Ipv4(v4) => Self {
                sin_family: SaFamily::AfInet as u16,
                sin_port: port_to_user(endpoint.port),
                sin_addr: v4,
                sin_zero: [0; 8],
            },
            _ => panic!("Invalid IpEndpoint address type"),
        }
    }
}

impl Into<IpListenEndpoint> for SockAddrV4Raw {
    fn into(self) -> IpListenEndpoint {
        IpListenEndpoint {
            addr: listen_addr_v4(self.sin_addr),
            // ★ IPv4 bind/listen 的端口同样需要从网络字节序转回主机序。
            // 之前 iperf BASIC_UDP 打印出 "Connecting to host 127.0.0.1, port 5001" 后便卡住，
            // 各项指标全是 0。用户态的 sockaddr_in.sin_port 是经 htons() 写入的，bind/listen
            // 若直接拿原始 u16，会把 5001 误判成别的端口，导致服务端监听端口与客户端连接端口
            // 不一致，外在表现为连接失败或长时间阻塞等待。
            port: port_from_user(self.sin_port),
        }
    }
}

impl fmt::Display for SockAddrV4Raw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.sin_addr.octets();
        write!(f, "IPv4:{a}.{b}.{c}.{d}:{}", self.sin_port)
    }
}

impl fmt::Debug for SockAddrV4Raw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// IPv4 的全零地址常量。
pub const ZERO_IPV4_ADDR: IpAddress = IpAddress::v4(0, 0, 0, 0);
/// 端口与地址皆为零的 IPv4 端点常量。
pub const ZERO_IPV4_ENDPOINT: IpEndpoint = IpEndpoint::new(ZERO_IPV4_ADDR, 0);
/// 地址与端口都未指定的监听端点常量。
pub const UNSPECIFIED_LISTEN_ENDPOINT: IpListenEndpoint = IpListenEndpoint {
    addr: None,
    port: 0,
};
/// IPv4 本地回环地址。
pub const LOCAL_IPV4: IpAddress = IpAddress::v4(127, 0, 0, 1);
/// 由回环地址派生出的 IPv4 端点。
pub const LOCAL_ENDPOINT_IPV4: IpEndpoint = IpEndpoint::new(LOCAL_IPV4, 0);

// ★[简化·IPv6 剥离] SockAddrV6Raw 及 ZERO_IPV6_* 常量已随 v6 支持整体移除(入口 EAFNOSUPPORT)。

/// 可视为 `core::net::SocketAddr` 的扩展集合：在常见网络地址之外，还容纳 Unix 域
/// 进程间套接字所用的地址，且整体按照面向用户态、与 C 兼容的结构体内存布局组织。
#[derive(Clone, Copy)]
#[repr(C)]
pub union SockAddr {
    pub family: u16,
    pub ipv4: SockAddrV4Raw,
    pub ipv6: SockAddrV6Raw,
    pub unix: SockAddrUnixRaw,
    pub alg: SockAddrAlg,
    pub netlink: SockAddrNl,
}

impl SockAddr {
    /// 把 SockAddr 联合体解析为 `IpEndpoint`。
    pub fn into_endpoint(&self) -> Result<IpEndpoint, SysError> {
        // ★ 从 union SockAddr 取端口时也要换算为主机序（IPv4/IPv6 同理）。
        // iperf 的 UDP 握手里，服务端 recvfrom() 会把客户端地址以网络字节序写进
        // sockaddr_in，再原样喂给 connect() 并通过 write() 回包。这里若漏掉字节序
        // 转换，回复就会发往字节序反转后的错误端口，客户端收不到 UDP_CONNECT_REPLY，
        // 表现出来就是卡死。（IPv6 已剥离：非 AfInet 一律返回 EAFNOSUPPORT。）
        unsafe {
            let ep = match SaFamily::try_from(self.family).map_err(|_| SysError::EAFNOSUPPORT)? {
                SaFamily::AfInet => IpEndpoint::new(
                    IpAddress::Ipv4(self.ipv4.sin_addr),
                    port_from_user(self.ipv4.sin_port),
                ),
                SaFamily::AfInet6 => return self.ipv6.mapped_endpoint(),
                _ => return Err(SysError::EAFNOSUPPORT),
            };
            Ok(ep)
        }
    }
    /// 把 SockAddr 解析为 IpListenEndpoint。
    pub fn into_listen_endpoint(&self) -> Result<IpListenEndpoint, SysError> {
        unsafe {
            let listen =
                match SaFamily::try_from(self.family).map_err(|_| SysError::EAFNOSUPPORT)? {
                    SaFamily::AfInet => self.ipv4.into(),
                    SaFamily::AfInet6 => return self.ipv6.mapped_listen_endpoint(),
                    _ => return Err(SysError::EAFNOSUPPORT),
                };
            Ok(listen)
        }
    }
    /// 依据 IpEndpoint 构造出 SockAddr。
    pub fn from_endpoint(endpoint: IpEndpoint) -> Self {
        unsafe {
            match endpoint.addr {
                IpAddress::Ipv4(_v4) => Self {
                    ipv4: endpoint.into(),
                },
                // ★[简化·IPv6 剥离] 入口已封死,v6 端点不可能被构造;留 unreachable 暴露漏网。
                IpAddress::Ipv6(_) => unreachable!("ipv6 stripped"),
            }
        }
    }

    /// 按创建 socket 时的地址族回填用户 ABI。AF_INET6 socket 的内部
    /// 端点虽然走 IPv4 数据平面，对用户态仍必须返回 `sockaddr_in6`。
    pub fn from_endpoint_for_family(endpoint: IpEndpoint, family: SaFamily) -> Self {
        match family {
            SaFamily::AfInet6 => Self {
                ipv6: SockAddrV6Raw::from_mapped_endpoint(endpoint),
            },
            _ => Self::from_endpoint(endpoint),
        }
    }

    // ★[LTP getpeername01] 构造一个匿名(无路径名)的 AF_UNIX 地址, 用于 socketpair 两端的
    //   getpeername/getsockname。Linux 对未 bind 名字的 unix 端返回 sun_family=AF_UNIX 且无 path,
    //   这里 family=1、path 全零即可满足;errno 校验交由 sockaddr_writer。
    pub fn unnamed_unix() -> Self {
        SockAddr {
            unix: SockAddrUnixRaw {
                family: SaFamily::AfUnix as u16,
                path: [0u8; 108],
            },
        }
    }
}

impl fmt::Debug for SockAddr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        unsafe {
            match self.family {
                2 => fmt::Display::fmt(&self.ipv4, f),
                10 => write!(f, "IPv6-compatible"),
                16 => write!(
                    f,
                    "Netlink(port_id={}, groups={})",
                    self.netlink.port_id, self.netlink.groups
                ),
                other => write!(f, "Unknown SockAddr family: {other}"),
            }
        }
    }
}

pub fn to_endpoint(listen_endpoint: IpListenEndpoint) -> IpEndpoint {
    let endpoint_ip = listen_endpoint.addr.unwrap_or(ZERO_IPV4_ADDR);
    IpEndpoint::new(endpoint_ip, listen_endpoint.port)
}

pub fn is_unspecified(ip: IpAddress) -> bool {
    matches!(ip.as_bytes(), [0, 0, 0, 0] | [0, 0, 0, 0, 0, 0])
}

#[derive(Clone, Copy)]
#[repr(C)]
/// Unix 域套接字地址结构。
pub struct SockAddrUnixRaw {
    /// 地址族标识
    pub family: u16,
    /// 套接字路径名缓冲区
    pub path: [u8; 108],
}
