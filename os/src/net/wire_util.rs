//! 报文构建与校验和工具
//!
//! 职责：checksum_data / checksum_pseudo_header / build_tcp_frame / rx_window
//! 依赖：无（自包含类型定义）
//! 禁止：任何状态、任何协议逻辑

use alloc::vec::Vec;

// ── 基础地址类型 ──

/// MAC 地址（6 字节）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    pub const BROADCAST: MacAddr = MacAddr([0xff; 6]);

    pub fn octets(&self) -> &[u8; 6] {
        &self.0
    }
}

/// IPv4 地址（4 字节）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ipv4Address(pub [u8; 4]);

impl Ipv4Address {
    pub const UNSPECIFIED: Ipv4Address = Ipv4Address([0, 0, 0, 0]);

    pub fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Ipv4Address([a, b, c, d])
    }

    pub fn octets(&self) -> [u8; 4] {
        self.0
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&bytes[..4.min(bytes.len())]);
        Ipv4Address(arr)
    }

    pub fn is_unspecified(&self) -> bool {
        self.0 == [0, 0, 0, 0]
    }

    pub fn is_loopback(&self) -> bool {
        self.0[0] == 127
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// IPv6 地址（16 字节）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ipv6Address(pub [u8; 16]);

impl Ipv6Address {
    pub const UNSPECIFIED: Ipv6Address = Ipv6Address([0; 16]);
    pub const LOOPBACK: Ipv6Address = Ipv6Address([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);

    pub fn new(a: u16, b: u16, c: u16, d: u16, e: u16, f: u16, g: u16, h: u16) -> Self {
        let mut arr = [0u8; 16];
        arr[0..2].copy_from_slice(&a.to_be_bytes());
        arr[2..4].copy_from_slice(&b.to_be_bytes());
        arr[4..6].copy_from_slice(&c.to_be_bytes());
        arr[6..8].copy_from_slice(&d.to_be_bytes());
        arr[8..10].copy_from_slice(&e.to_be_bytes());
        arr[10..12].copy_from_slice(&f.to_be_bytes());
        arr[12..14].copy_from_slice(&g.to_be_bytes());
        arr[14..16].copy_from_slice(&h.to_be_bytes());
        Ipv6Address(arr)
    }

    pub fn is_loopback(&self) -> bool {
        self.0 == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub fn is_unspecified(&self) -> bool {
        self.0 == [0; 16]
    }

    pub fn is_ipv4_mapped(&self) -> bool {
        self.0[0..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff]
    }
}

impl core::fmt::Display for Ipv4Address {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}.{}.{}", self.0[0], self.0[1], self.0[2], self.0[3])
    }
}

impl core::str::FromStr for Ipv4Address {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split('.').collect();
        if parts.len() != 4 {
            return Err(());
        }
        let mut arr = [0u8; 4];
        for (i, p) in parts.iter().enumerate() {
            arr[i] = p.parse().map_err(|_| ())?;
        }
        Ok(Ipv4Address(arr))
    }
}

impl core::fmt::Display for Ipv6Address {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let b = &self.0;
        write!(f, "{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}",
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15])
    }
}

/// TCP 序号（wrapping i32）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpSeqNumber(pub i32);

impl TcpSeqNumber {
    pub fn wrapping_add(&self, other: i32) -> Self {
        TcpSeqNumber(self.0.wrapping_add(other))
    }
}

/// IP 地址（IPv4 或 IPv6）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IpAddress {
    Ipv4(Ipv4Address),
    Ipv6(Ipv6Address),
}

impl IpAddress {
    pub const fn v4(a: u8, b: u8, c: u8, d: u8) -> Self {
        IpAddress::Ipv4(Ipv4Address([a, b, c, d]))
    }

    pub fn is_unspecified(&self) -> bool {
        match self {
            IpAddress::Ipv4(v4) => v4.is_unspecified(),
            IpAddress::Ipv6(v6) => v6.is_unspecified(),
        }
    }

    /// ★[IPv6] 是否回环地址(v4 127.0.0.0/8 或 v6 ::1)。
    pub fn is_loopback(&self) -> bool {
        match self {
            IpAddress::Ipv4(v4) => v4.is_loopback(),
            IpAddress::Ipv6(v6) => v6.is_loopback(),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            IpAddress::Ipv4(v4) => &v4.0,
            IpAddress::Ipv6(v6) => &v6.0,
        }
    }
}

impl core::fmt::Display for IpAddress {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            IpAddress::Ipv4(v4) => write!(f, "{}", v4),
            IpAddress::Ipv6(v6) => write!(f, "{}", v6),
        }
    }
}

impl core::str::FromStr for IpAddress {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.contains(':') {
            // IPv6 - simplified parse
            Err(())
        } else {
            // IPv4
            Ok(IpAddress::Ipv4(s.parse::<Ipv4Address>().map_err(|_| ())?))
        }
    }
}

impl core::fmt::Display for MacAddr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

/// IP 端点（地址 + 端口）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpEndpoint {
    pub addr: IpAddress,
    pub port: u16,
}

impl IpEndpoint {
    pub const fn new(addr: IpAddress, port: u16) -> Self {
        IpEndpoint { addr, port }
    }
}

impl core::fmt::Display for IpEndpoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}:{}", self.addr, self.port)
    }
}

/// IP 监听端点（可选地址 + 端口）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpListenEndpoint {
    pub addr: Option<IpAddress>,
    pub port: u16,
}

impl IpListenEndpoint {
    pub const fn new(addr: Option<IpAddress>, port: u16) -> Self {
        IpListenEndpoint { addr, port }
    }
}

// ── 协议枚举类型 ──

/// 以太网协议类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EthernetProtocol {
    Ipv4,
    Arp,
    Ipv6,
    Unknown(u16),
}

impl EthernetProtocol {
    pub fn to_be_u16(self) -> u16 {
        match self {
            EthernetProtocol::Ipv4 => 0x0800,
            EthernetProtocol::Arp => 0x0806,
            EthernetProtocol::Ipv6 => 0x86DD,
            EthernetProtocol::Unknown(v) => v,
        }
    }

    pub fn from_be_u16(v: u16) -> Self {
        match v {
            0x0800 => EthernetProtocol::Ipv4,
            0x0806 => EthernetProtocol::Arp,
            0x86DD => EthernetProtocol::Ipv6,
            _ => EthernetProtocol::Unknown(v),
        }
    }
}

/// ARP 操作类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpOperation {
    Request,
    Reply,
    Unknown(u16),
}

impl ArpOperation {
    pub fn to_be_u16(self) -> u16 {
        match self {
            ArpOperation::Request => 1,
            ArpOperation::Reply => 2,
            ArpOperation::Unknown(v) => v,
        }
    }

    pub fn from_be_u16(v: u16) -> Self {
        match v {
            1 => ArpOperation::Request,
            2 => ArpOperation::Reply,
            _ => ArpOperation::Unknown(v),
        }
    }
}

/// ARP 硬件类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpHardware {
    Ethernet,
    Unknown(u16),
}

impl ArpHardware {
    pub fn to_be_u16(self) -> u16 {
        match self {
            ArpHardware::Ethernet => 1,
            ArpHardware::Unknown(v) => v,
        }
    }

    pub fn from_be_u16(v: u16) -> Self {
        match v {
            1 => ArpHardware::Ethernet,
            _ => ArpHardware::Unknown(v),
        }
    }
}

/// IP 协议号
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IpProtocol {
    Icmp = 1,
    Tcp = 6,
    Udp = 17,
}

impl TryFrom<u8> for IpProtocol {
    type Error = crate::syscall::sys_error::SysError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(IpProtocol::Icmp),
            6 => Ok(IpProtocol::Tcp),
            17 => Ok(IpProtocol::Udp),
            _ => Err(crate::syscall::sys_error::SysError::EINVAL),
        }
    }
}

// ── 包解析/构建辅助类型 ──

/// 以太网帧头（只读解析）
pub struct EthernetFrame<'a> {
    buf: &'a [u8],
}

impl<'a> EthernetFrame<'a> {
    pub fn new_checked(buf: &'a [u8]) -> Result<Self, ()> {
        if buf.len() < 14 {
            return Err(());
        }
        Ok(EthernetFrame { buf })
    }

    pub fn dst_addr(&self) -> MacAddr {
        let mut arr = [0u8; 6];
        arr.copy_from_slice(&self.buf[0..6]);
        MacAddr(arr)
    }

    pub fn src_addr(&self) -> MacAddr {
        let mut arr = [0u8; 6];
        arr.copy_from_slice(&self.buf[6..12]);
        MacAddr(arr)
    }

    pub fn ethertype(&self) -> EthernetProtocol {
        let raw = u16::from_be_bytes([self.buf[12], self.buf[13]]);
        EthernetProtocol::from_be_u16(raw)
    }

    pub fn payload(&self) -> &'a [u8] {
        &self.buf[14..]
    }
}

/// 以太网帧（可写构建）
pub struct EthernetFrameMut<'a> {
    buf: &'a mut [u8],
}

impl<'a> EthernetFrameMut<'a> {
    pub fn new_unchecked(buf: &'a mut [u8]) -> Self {
        EthernetFrameMut { buf }
    }

    pub fn set_dst_addr(&mut self, addr: MacAddr) {
        self.buf[0..6].copy_from_slice(&addr.0);
    }

    pub fn set_src_addr(&mut self, addr: MacAddr) {
        self.buf[6..12].copy_from_slice(&addr.0);
    }

    pub fn set_ethertype(&mut self, proto: EthernetProtocol) {
        let v = proto.to_be_u16();
        self.buf[12..14].copy_from_slice(&v.to_be_bytes());
    }
}

/// IPv4 包（只读解析）
pub struct Ipv4Packet<'a> {
    buf: &'a [u8],
}

impl<'a> Ipv4Packet<'a> {
    pub fn new_checked(buf: &'a [u8]) -> Result<Self, ()> {
        if buf.len() < 20 {
            return Err(());
        }
        Ok(Ipv4Packet { buf })
    }

    pub fn version(&self) -> u8 {
        self.buf[0] >> 4
    }

    pub fn header_len(&self) -> usize {
        ((self.buf[0] & 0x0f) as usize) * 4
    }

    pub fn total_len(&self) -> u16 {
        u16::from_be_bytes([self.buf[2], self.buf[3]])
    }

    pub fn next_header(&self) -> IpProtocol {
        match self.buf[9] {
            6 => IpProtocol::Tcp,
            17 => IpProtocol::Udp,
            1 => IpProtocol::Icmp,
            _ => IpProtocol::Tcp,
        }
    }

    pub fn src_addr(&self) -> Ipv4Address {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&self.buf[12..16]);
        Ipv4Address(arr)
    }

    pub fn dst_addr(&self) -> Ipv4Address {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&self.buf[16..20]);
        Ipv4Address(arr)
    }

    pub fn payload(&self) -> &'a [u8] {
        // net_outbound: 按 IP total_length 切片,剔除以太网最小帧(60B)对短包(如纯 ACK 54B)补的填充零——
        //   否则填充零被下层当成 L4 payload(rcv_nxt 虚进、纯 ACK 风暴)。loopback 帧精确无填充,故此前潜伏。
        //   非 net_outbound:保留原 &buf[hdr_len..](loopback total==len,行为同;字节一致)。
        #[cfg(not(feature = "net_outbound"))]
        {
            let hdr_len = self.header_len();
            &self.buf[hdr_len..]
        }
        #[cfg(feature = "net_outbound")]
        {
            let hdr_len = self.header_len();
            let total = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
            let end = core::cmp::min(core::cmp::max(total, hdr_len), self.buf.len());
            &self.buf[hdr_len..end]
        }
    }
}

/// IPv4 包（可写构建）
pub struct Ipv4PacketMut<'a> {
    buf: &'a mut [u8],
}

impl<'a> Ipv4PacketMut<'a> {
    pub fn new_unchecked(buf: &'a mut [u8]) -> Self {
        Ipv4PacketMut { buf }
    }

    pub fn set_version(&mut self, v: u8) {
        self.buf[0] = (self.buf[0] & 0x0f) | (v << 4);
    }

    pub fn set_header_len(&mut self, len: u8) {
        self.buf[0] = (self.buf[0] & 0xf0) | (len / 4);
    }

    pub fn set_total_len(&mut self, len: u16) {
        self.buf[2..4].copy_from_slice(&len.to_be_bytes());
    }

    pub fn set_ident(&mut self, id: u16) {
        self.buf[4..6].copy_from_slice(&id.to_be_bytes());
    }

    pub fn set_frag_offset(&mut self, offset: u16) {
        self.buf[6..8].copy_from_slice(&offset.to_be_bytes());
    }

    pub fn set_hop_limit(&mut self, ttl: u8) {
        self.buf[8] = ttl;
    }

    pub fn set_next_header(&mut self, proto: IpProtocol) {
        self.buf[9] = match proto {
            IpProtocol::Tcp => 6,
            IpProtocol::Udp => 17,
            IpProtocol::Icmp => 1,
        };
    }

    pub fn set_src_addr(&mut self, addr: Ipv4Address) {
        self.buf[12..16].copy_from_slice(&addr.0);
    }

    pub fn set_dst_addr(&mut self, addr: Ipv4Address) {
        self.buf[16..20].copy_from_slice(&addr.0);
    }

    pub fn fill_checksum(&mut self) {
        self.buf[10..12].copy_from_slice(&[0, 0]);
        let mut sum: u32 = 0;
        let data = &self.buf[..self.buf.len()];
        let mut i = 0;
        while i + 1 < data.len() {
            sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
            i += 2;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        let cksum = !(sum as u16);
        self.buf[10..12].copy_from_slice(&cksum.to_be_bytes());
    }
}

/// TCP 段（只读解析）
pub struct TcpPacket<'a> {
    buf: &'a [u8],
}

impl<'a> TcpPacket<'a> {
    pub fn new_checked(buf: &'a [u8]) -> Result<Self, ()> {
        if buf.len() < 20 {
            return Err(());
        }
        Ok(TcpPacket { buf })
    }

    pub fn src_port(&self) -> u16 {
        u16::from_be_bytes([self.buf[0], self.buf[1]])
    }

    pub fn dst_port(&self) -> u16 {
        u16::from_be_bytes([self.buf[2], self.buf[3]])
    }

    pub fn seq_number(&self) -> TcpSeqNumber {
        TcpSeqNumber(
            u32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as i32,
        )
    }

    pub fn ack_number(&self) -> TcpSeqNumber {
        TcpSeqNumber(
            u32::from_be_bytes([self.buf[8], self.buf[9], self.buf[10], self.buf[11]]) as i32,
        )
    }

    pub fn header_len(&self) -> usize {
        ((self.buf[12] >> 4) as usize) * 4
    }

    pub fn fin(&self) -> bool {
        self.buf[13] & 0x01 != 0
    }
    pub fn syn(&self) -> bool {
        self.buf[13] & 0x02 != 0
    }
    pub fn rst(&self) -> bool {
        self.buf[13] & 0x04 != 0
    }
    pub fn psh(&self) -> bool {
        self.buf[13] & 0x08 != 0
    }
    pub fn ack(&self) -> bool {
        self.buf[13] & 0x10 != 0
    }
    pub fn urg(&self) -> bool {
        self.buf[13] & 0x20 != 0
    }

    pub fn window_len(&self) -> u16 {
        u16::from_be_bytes([self.buf[14], self.buf[15]])
    }

    pub fn payload(&self) -> &'a [u8] {
        let hdr_len = self.header_len();
        &self.buf[hdr_len..]
    }
}

/// TCP 段（可写构建）
pub struct TcpPacketMut<'a> {
    buf: &'a mut [u8],
}

impl<'a> TcpPacketMut<'a> {
    pub fn new_unchecked(buf: &'a mut [u8]) -> Self {
        TcpPacketMut { buf }
    }

    pub fn set_header_len(&mut self, len: u8) {
        self.buf[12] = (self.buf[12] & 0x0f) | ((len / 4) << 4);
    }

    pub fn set_src_port(&mut self, port: u16) {
        self.buf[0..2].copy_from_slice(&port.to_be_bytes());
    }

    pub fn set_dst_port(&mut self, port: u16) {
        self.buf[2..4].copy_from_slice(&port.to_be_bytes());
    }

    pub fn set_seq_number(&mut self, seq: TcpSeqNumber) {
        self.buf[4..8].copy_from_slice(&(seq.0 as u32).to_be_bytes());
    }

    pub fn set_ack_number(&mut self, ack: TcpSeqNumber) {
        self.buf[8..12].copy_from_slice(&(ack.0 as u32).to_be_bytes());
    }

    pub fn set_fin(&mut self, v: bool) {
        if v {
            self.buf[13] |= 0x01;
        } else {
            self.buf[13] &= !0x01;
        }
    }
    pub fn set_syn(&mut self, v: bool) {
        if v {
            self.buf[13] |= 0x02;
        } else {
            self.buf[13] &= !0x02;
        }
    }
    pub fn set_rst(&mut self, v: bool) {
        if v {
            self.buf[13] |= 0x04;
        } else {
            self.buf[13] &= !0x04;
        }
    }
    pub fn set_psh(&mut self, v: bool) {
        if v {
            self.buf[13] |= 0x08;
        } else {
            self.buf[13] &= !0x08;
        }
    }
    pub fn set_ack(&mut self, v: bool) {
        if v {
            self.buf[13] |= 0x10;
        } else {
            self.buf[13] &= !0x10;
        }
    }
    pub fn set_urg(&mut self, v: bool) {
        if v {
            self.buf[13] |= 0x20;
        } else {
            self.buf[13] &= !0x20;
        }
    }

    pub fn set_window_len(&mut self, wnd: u16) {
        self.buf[14..16].copy_from_slice(&wnd.to_be_bytes());
    }

    pub fn set_urgent_at(&mut self, _ptr: u16) {
        // RFC 793: Urgent pointer at bytes 18-19
    }

    pub fn set_checksum(&mut self, cksum: u16) {
        self.buf[16..18].copy_from_slice(&cksum.to_be_bytes());
    }

    pub fn payload_mut(&mut self) -> &mut [u8] {
        let hdr_len = (self.buf[12] >> 4) as usize * 4;
        &mut self.buf[hdr_len..]
    }
}

/// UDP 数据报（只读解析）
pub struct UdpPacket<'a> {
    buf: &'a [u8],
}

impl<'a> UdpPacket<'a> {
    pub fn new_checked(buf: &'a [u8]) -> Result<Self, ()> {
        if buf.len() < 8 {
            return Err(());
        }
        Ok(UdpPacket { buf })
    }

    pub fn src_port(&self) -> u16 {
        u16::from_be_bytes([self.buf[0], self.buf[1]])
    }

    pub fn dst_port(&self) -> u16 {
        u16::from_be_bytes([self.buf[2], self.buf[3]])
    }

    pub fn len(&self) -> u16 {
        u16::from_be_bytes([self.buf[4], self.buf[5]])
    }

    pub fn payload(&self) -> &'a [u8] {
        &self.buf[8..]
    }
}

/// UDP 数据报（可写构建）
pub struct UdpPacketMut<'a> {
    buf: &'a mut [u8],
}

impl<'a> UdpPacketMut<'a> {
    pub fn new_unchecked(buf: &'a mut [u8]) -> Self {
        UdpPacketMut { buf }
    }

    pub fn set_src_port(&mut self, port: u16) {
        self.buf[0..2].copy_from_slice(&port.to_be_bytes());
    }

    pub fn set_dst_port(&mut self, port: u16) {
        self.buf[2..4].copy_from_slice(&port.to_be_bytes());
    }

    pub fn set_len(&mut self, len: u16) {
        self.buf[4..6].copy_from_slice(&len.to_be_bytes());
    }

    pub fn set_checksum(&mut self, cksum: u16) {
        self.buf[6..8].copy_from_slice(&cksum.to_be_bytes());
    }

    pub fn payload_mut(&mut self) -> &mut [u8] {
        &mut self.buf[8..]
    }
}

/// ARP 包（只读解析）
pub struct ArpPacket<'a> {
    buf: &'a [u8],
}

impl<'a> ArpPacket<'a> {
    pub fn new_checked(buf: &'a [u8]) -> Result<Self, ()> {
        if buf.len() < 28 {
            return Err(());
        }
        Ok(ArpPacket { buf })
    }

    pub fn hardware_type(&self) -> ArpHardware {
        ArpHardware::from_be_u16(u16::from_be_bytes([self.buf[0], self.buf[1]]))
    }

    pub fn protocol_type(&self) -> EthernetProtocol {
        EthernetProtocol::from_be_u16(u16::from_be_bytes([self.buf[2], self.buf[3]]))
    }

    pub fn operation(&self) -> ArpOperation {
        ArpOperation::from_be_u16(u16::from_be_bytes([self.buf[6], self.buf[7]]))
    }

    pub fn source_hardware_addr(&self) -> &[u8] {
        &self.buf[8..14]
    }

    pub fn source_protocol_addr(&self) -> &[u8] {
        &self.buf[14..18]
    }

    pub fn target_hardware_addr(&self) -> &[u8] {
        &self.buf[18..24]
    }

    pub fn target_protocol_addr(&self) -> &[u8] {
        &self.buf[24..28]
    }
}

/// ARP 包（可写构建）
pub struct ArpPacketMut<'a> {
    buf: &'a mut [u8],
}

impl<'a> ArpPacketMut<'a> {
    pub fn new_unchecked(buf: &'a mut [u8]) -> Self {
        ArpPacketMut { buf }
    }

    pub fn set_hardware_type(&mut self, hw: ArpHardware) {
        self.buf[0..2].copy_from_slice(&hw.to_be_u16().to_be_bytes());
    }

    pub fn set_protocol_type(&mut self, proto: EthernetProtocol) {
        self.buf[2..4].copy_from_slice(&proto.to_be_u16().to_be_bytes());
    }

    pub fn set_hardware_len(&mut self, len: u8) {
        self.buf[4] = len;
    }

    pub fn set_protocol_len(&mut self, len: u8) {
        self.buf[5] = len;
    }

    pub fn set_operation(&mut self, op: ArpOperation) {
        self.buf[6..8].copy_from_slice(&op.to_be_u16().to_be_bytes());
    }

    pub fn set_source_hardware_addr(&mut self, addr: &[u8]) {
        self.buf[8..14].copy_from_slice(addr);
    }

    pub fn set_source_protocol_addr(&mut self, addr: &[u8]) {
        self.buf[14..18].copy_from_slice(addr);
    }

    pub fn set_target_hardware_addr(&mut self, addr: &[u8]) {
        self.buf[18..24].copy_from_slice(addr);
    }

    pub fn set_target_protocol_addr(&mut self, addr: &[u8]) {
        self.buf[24..28].copy_from_slice(addr);
    }
}

// ── 介质与设备类型 ──

/// 介质类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Medium {
    Ethernet,
    Ip,
}

/// 设备能力
#[derive(Debug, Clone)]
pub struct DeviceCapabilities {
    pub max_transmission_unit: usize,
    pub max_burst_size: Option<usize>,
    pub medium: Medium,
}

impl DeviceCapabilities {
    pub fn new() -> Self {
        DeviceCapabilities {
            max_transmission_unit: 1500,
            max_burst_size: None,
            medium: Medium::Ethernet,
        }
    }
}

impl Default for DeviceCapabilities {
    fn default() -> Self {
        Self::new()
    }
}

// ── TCP 标志位 ──

/// TCP 标志位常量
pub struct TcpFlags;

impl TcpFlags {
    pub const FIN: u8 = 0x01;
    pub const SYN: u8 = 0x02;
    pub const RST: u8 = 0x04;
    pub const PSH: u8 = 0x08;
    pub const ACK: u8 = 0x10;
    pub const URG: u8 = 0x20;
}

// ── 校验和函数 ──

pub fn checksum_data(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        let word = ((data[i] as u32) << 8) | (data[i + 1] as u32);
        sum += word;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

pub fn checksum_pseudo_header_v4(
    src: Ipv4Address,
    dst: Ipv4Address,
    proto: IpProtocol,
    len: usize,
) -> u16 {
    let proto_byte = match proto {
        IpProtocol::Tcp => 6u8,
        IpProtocol::Udp => 17u8,
        _ => 0,
    };
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src.0);
    pseudo[4..8].copy_from_slice(&dst.0);
    pseudo[8] = 0;
    pseudo[9] = proto_byte;
    pseudo[10..12].copy_from_slice(&(len as u16).to_be_bytes());
    checksum_data(&pseudo)
}

pub fn checksum_pseudo_header(
    src: Ipv4Address,
    dst: Ipv4Address,
    proto: IpProtocol,
    len: usize,
) -> u16 {
    checksum_pseudo_header_v4(src, dst, proto, len)
}

pub fn checksum_combine(a: u16, b: u16) -> u16 {
    // 入参 a/b 是【已 finalize(取反)】的部分校验和(checksum_pseudo_header_v4 / checksum_data 各自取反)。
    // 正确的 one's-complement 合并:先各取反还原 raw sum,相加折叠,再取反【一次】。原实现对两个已取反值
    // 直接相加再取反 → 多了一层取反,真实网卡/SLIRP 校验失败丢包(loopback 不校验故此前潜伏)。
    // net_outbound:修正;非 net_outbound:保留原行为(字节一致,loopback 路径不受影响)。
    #[cfg(feature = "net_outbound")]
    {
        let mut sum = ((!a) as u32) + ((!b) as u32);
        while (sum >> 16) != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        return !(sum as u16);
    }
    #[cfg(not(feature = "net_outbound"))]
    {
        let mut sum = (a as u32) + (b as u32);
        while (sum >> 16) != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        !(sum as u16)
    }
}

// ── TCP/UDP 帧构建 ──

pub fn build_tcp_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: IpAddress,
    dst_ip: IpAddress,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    payload: &[u8],
) -> alloc::vec::Vec<u8> {
    // ★[简化·IPv6 剥离] 统一入口只走 v4;v6/混族(不应出现)兜底为未指定 v4,避免 panic。
    let (src_ip, dst_ip): (Ipv4Address, Ipv4Address) = match (src_ip, dst_ip) {
        (IpAddress::Ipv4(s), IpAddress::Ipv4(d)) => (s, d),
        _ => (Ipv4Address([0, 0, 0, 0]), Ipv4Address([0, 0, 0, 0])),
    };
    let tcp_header_len: usize = 20;
    let tcp_total_len = tcp_header_len + payload.len();
    let ip_header_len: usize = 20;
    let ip_total_len = ip_header_len + tcp_total_len;
    let eth_header_len: usize = 14;
    let frame_len = eth_header_len + ip_total_len;

    let mut frame = alloc::vec![0u8; frame_len];

    // 以太网头
    {
        let mut eth = EthernetFrameMut::new_unchecked(&mut frame[..eth_header_len]);
        eth.set_src_addr(src_mac);
        eth.set_dst_addr(dst_mac);
        eth.set_ethertype(EthernetProtocol::Ipv4);
    }

    // IP 头
    {
        let mut ip =
            Ipv4PacketMut::new_unchecked(&mut frame[eth_header_len..eth_header_len + ip_total_len]);
        ip.set_version(4);
        ip.set_header_len(ip_header_len as u8);
        ip.set_total_len(ip_total_len as u16);
        ip.set_ident(0);
        ip.set_frag_offset(0);
        ip.set_next_header(IpProtocol::Tcp);
        ip.set_src_addr(src_ip);
        ip.set_dst_addr(dst_ip);
        ip.set_hop_limit(64);
        ip.fill_checksum();
    }

    // TCP 头 + payload
    {
        let tcp_offset = eth_header_len + ip_header_len;
        {
            let mut tcp =
                TcpPacketMut::new_unchecked(&mut frame[tcp_offset..tcp_offset + tcp_total_len]);
            tcp.set_header_len(tcp_header_len as u8);
            tcp.set_src_port(src_port);
            tcp.set_dst_port(dst_port);
            tcp.set_seq_number(TcpSeqNumber(seq as i32));
            tcp.set_ack_number(TcpSeqNumber(ack as i32));
            if flags & TcpFlags::FIN != 0 {
                tcp.set_fin(true);
            }
            if flags & TcpFlags::SYN != 0 {
                tcp.set_syn(true);
            }
            if flags & TcpFlags::RST != 0 {
                tcp.set_rst(true);
            }
            if flags & TcpFlags::PSH != 0 {
                tcp.set_psh(true);
            }
            if flags & TcpFlags::ACK != 0 {
                tcp.set_ack(true);
            }
            if flags & TcpFlags::URG != 0 {
                tcp.set_urg(true);
            }
            tcp.set_window_len(window);
            tcp.set_urgent_at(0);
            tcp.set_checksum(0);
            if !payload.is_empty() {
                tcp.payload_mut().copy_from_slice(payload);
            }
        }
        let pseudo = checksum_pseudo_header_v4(src_ip, dst_ip, IpProtocol::Tcp, tcp_total_len);
        let tcp_data = &frame[tcp_offset..tcp_offset + tcp_total_len];
        let tcp_cksum = checksum_data(tcp_data);
        let mut tcp =
            TcpPacketMut::new_unchecked(&mut frame[tcp_offset..tcp_offset + tcp_total_len]);
        tcp.set_checksum(checksum_combine(pseudo, tcp_cksum));
    }

    frame
}

/// 接收窗口计算，防溢出
pub fn rx_window(space: usize) -> u16 {
    space.min(u16::MAX as usize) as u16
}
