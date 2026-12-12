//! UDP 协议处理（ingress/egress）
//! 仅支持 IPv4（IPv6 已剥离，v6 帧返回 None）

use crate::net::udp::socket::UdpConnection;
use crate::net::wire_util;
use crate::net::wire_util::{
    EthernetFrame, EthernetProtocol, IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol,
    Ipv4Address, Ipv4Packet, MacAddr, UdpPacket,
};
use alloc::sync::Arc;

/// 入站 UDP 包信息
pub struct UdpPacketInfo {
    pub src: IpEndpoint,
    pub dst: IpEndpoint,
    pub payload: alloc::vec::Vec<u8>,
}

/// 入站 UDP 包处理
pub fn ingress_udp(conn: &Arc<UdpConnection>, src: IpEndpoint, dst: IpEndpoint, data: &[u8]) {
    use core::sync::atomic::Ordering;
    let mut queue = conn.rx_queue.lock();
    // SO_RCVBUF 语义：接收缓冲超限则丢弃本报文（UDP 无流控，丢包是正确且预期的行为）。
    // 这把单 socket 接收内存钉死在 UDP_RX_CAP_BYTES，杜绝 netperf/iperf UDP 洪流下
    // 用户态来不及收时接收队列无界增长把内核堆灌爆的 OOM。
    let cur = conn.rx_bytes.load(Ordering::Relaxed);
    if cur + data.len() > super::socket::UDP_RX_CAP_BYTES {
        return;
    }
    conn.rx_bytes.fetch_add(data.len(), Ordering::Relaxed);
    queue.push_back(super::socket::UdpPacket {
        remote: src,
        data: data.to_vec(),
    });
    drop(queue);
    conn.read_waker.wake();
}

/// 解析入站 UDP 帧（仅 IPv4；其余 ethertype 返回 None）
pub fn parse_udp_frame(frame: &[u8]) -> Option<UdpPacketInfo> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    match eth.ethertype() {
        EthernetProtocol::Ipv4 => parse_udp_ipv4(eth),
        // ★[简化·IPv6 剥离] v6 帧落 None。
        _ => None,
    }
}

fn parse_udp_ipv4(eth: crate::net::wire_util::EthernetFrame) -> Option<UdpPacketInfo> {
    let ipv4 = crate::net::wire_util::Ipv4Packet::new_checked(eth.payload()).ok()?;
    if ipv4.payload().len() < 8 {
        return None;
    }
    let udp = crate::net::wire_util::UdpPacket::new_checked(ipv4.payload()).ok()?;

    Some(UdpPacketInfo {
        src: IpEndpoint::new(IpAddress::Ipv4(ipv4.src_addr()), udp.src_port()),
        dst: IpEndpoint::new(IpAddress::Ipv4(ipv4.dst_addr()), udp.dst_port()),
        payload: udp.payload().to_vec(),
    })
}

/// 构建 IPv4 UDP 帧（以太网 + IPv4 + UDP + payload）
pub fn build_udp_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Address,
    dst_ip: Ipv4Address,
    src_port: u16,
    dst_port: u16,
    hop_limit: u8,
    payload: &[u8],
) -> alloc::vec::Vec<u8> {
    use crate::net::wire_util::{EthernetFrameMut, Ipv4PacketMut, UdpPacketMut};

    let udp_header_len: usize = 8;
    let udp_total_len = udp_header_len + payload.len();
    let ip_header_len: usize = 20;
    let ip_total_len = ip_header_len + udp_total_len;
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
        ip.set_hop_limit(hop_limit);
        ip.set_next_header(IpProtocol::Udp);
        ip.set_src_addr(src_ip);
        ip.set_dst_addr(dst_ip);
        ip.fill_checksum();
    }

    // UDP 头 + payload
    {
        let udp_offset = eth_header_len + ip_header_len;
        {
            let mut udp =
                UdpPacketMut::new_unchecked(&mut frame[udp_offset..udp_offset + udp_total_len]);
            udp.set_src_port(src_port);
            udp.set_dst_port(dst_port);
            udp.set_len(udp_total_len as u16);
            udp.set_checksum(0);
            if !payload.is_empty() {
                udp.payload_mut().copy_from_slice(payload);
            }
        }
        let pseudo =
            wire_util::checksum_pseudo_header_v4(src_ip, dst_ip, IpProtocol::Udp, udp_total_len);
        let data_cksum = wire_util::checksum_data(&frame[udp_offset..udp_offset + udp_total_len]);
        let mut udp =
            UdpPacketMut::new_unchecked(&mut frame[udp_offset..udp_offset + udp_total_len]);
        udp.set_checksum(wire_util::checksum_combine(pseudo, data_cksum));
    }

    frame
}
