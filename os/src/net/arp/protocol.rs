//! ARP 请求/响应/超时

use crate::net::wire_util::{Ipv4Address, MacAddr};

/// 处理入站 ARP 包
/// 返回 ARP Reply 帧的字节（如果需要回复）
pub fn ingress_arp(
    frame: &[u8],
    local_mac: MacAddr,
    local_ip: Ipv4Address,
) -> Option<alloc::vec::Vec<u8>> {
    use crate::net::wire_util::{
        ArpHardware, ArpOperation, ArpPacket, EthernetFrame, EthernetProtocol,
    };

    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Arp {
        return None;
    }

    let arp = ArpPacket::new_checked(eth.payload()).ok()?;
    if arp.hardware_type() != ArpHardware::Ethernet || arp.protocol_type() != EthernetProtocol::Ipv4
    {
        return None;
    }

    // 只处理 ARP Request
    if arp.operation() == ArpOperation::Request {
        let target_ip_bytes = arp.target_protocol_addr();
        if target_ip_bytes.len() == 4 && target_ip_bytes == local_ip.octets() {
            // 从字节切片解析源 MAC 和 IP
            let src_hardware = arp.source_hardware_addr();
            let src_protocol = arp.source_protocol_addr();
            if src_hardware.len() != 6 || src_protocol.len() != 4 {
                return None;
            }
            let src_mac = MacAddr({
                let mut arr = [0u8; 6];
                arr.copy_from_slice(src_hardware);
                arr
            });
            let src_ip = Ipv4Address::from_bytes(src_protocol);
            // 构造 ARP Reply
            return Some(build_arp_reply(local_mac, local_ip, src_mac, src_ip));
        }
    }

    None
}

/// net_outbound: 构建 ARP Request 帧（主动解析网关 MAC / gratuitous 宣告）
///
/// 镜像 build_arp_reply 的布局（14 + 28 = 42 字节），区别仅在于：
///   - Ethernet dst = BROADCAST，ethertype = Arp
///   - ARP operation = Request，target_hardware = 全 0（未知）
#[cfg(feature = "net_outbound")]
pub fn build_arp_request(
    local_mac: MacAddr,
    local_ip: Ipv4Address,
    target_ip: Ipv4Address,
) -> alloc::vec::Vec<u8> {
    use crate::net::wire_util::{
        ArpHardware, ArpOperation, ArpPacketMut, EthernetFrameMut, EthernetProtocol,
    };

    let frame_len = 14 + 28; // Ethernet header + ARP packet
    let mut frame = alloc::vec![0u8; frame_len];

    // Ethernet header
    {
        let mut eth = EthernetFrameMut::new_unchecked(&mut frame[..14]);
        eth.set_dst_addr(MacAddr::BROADCAST);
        eth.set_src_addr(local_mac);
        eth.set_ethertype(EthernetProtocol::Arp);
    }

    // ARP packet
    {
        let mut arp = ArpPacketMut::new_unchecked(&mut frame[14..]);
        arp.set_hardware_type(ArpHardware::Ethernet);
        arp.set_protocol_type(EthernetProtocol::Ipv4);
        arp.set_hardware_len(6);
        arp.set_protocol_len(4);
        arp.set_operation(ArpOperation::Request);
        arp.set_source_hardware_addr(&local_mac.0);
        arp.set_source_protocol_addr(&local_ip.octets());
        arp.set_target_hardware_addr(&[0u8; 6]);
        arp.set_target_protocol_addr(&target_ip.octets());
    }

    frame
}

/// net_outbound: 从入站 ARP 帧学习 (sender_ip, sender_mac)。
///
/// 同时处理 Reply（主动解析的回包）与 Request（机会学习源字段），
/// 返回 (sender_ip, sender_mac) 供调用者插入缓存。
/// 不修改既有 ingress_arp 的 Request→reply 路径（off 构建字节不变）。
#[cfg(feature = "net_outbound")]
pub fn ingress_arp_learn(
    frame: &[u8],
    _local_mac: MacAddr,
    _local_ip: Ipv4Address,
) -> Option<(Ipv4Address, MacAddr)> {
    use crate::net::wire_util::{
        ArpHardware, ArpOperation, ArpPacket, EthernetFrame, EthernetProtocol,
    };

    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Arp {
        return None;
    }

    let arp = ArpPacket::new_checked(eth.payload()).ok()?;
    if arp.hardware_type() != ArpHardware::Ethernet || arp.protocol_type() != EthernetProtocol::Ipv4
    {
        return None;
    }

    // Reply 与 Request 均可机会学习其源字段
    match arp.operation() {
        ArpOperation::Reply | ArpOperation::Request => {
            let src_hardware = arp.source_hardware_addr();
            let src_protocol = arp.source_protocol_addr();
            if src_hardware.len() != 6 || src_protocol.len() != 4 {
                return None;
            }
            let src_mac = MacAddr({
                let mut arr = [0u8; 6];
                arr.copy_from_slice(src_hardware);
                arr
            });
            let src_ip = Ipv4Address::from_bytes(src_protocol);
            Some((src_ip, src_mac))
        }
        _ => None,
    }
}

/// 构建 ARP Reply 帧
fn build_arp_reply(
    src_mac: MacAddr,
    src_ip: Ipv4Address,
    dst_mac: MacAddr,
    dst_ip: Ipv4Address,
) -> alloc::vec::Vec<u8> {
    use crate::net::wire_util::{
        ArpHardware, ArpOperation, ArpPacketMut, EthernetFrameMut, EthernetProtocol,
    };

    let frame_len = 14 + 28; // Ethernet header + ARP packet
    let mut frame = alloc::vec![0u8; frame_len];

    // Ethernet header
    {
        let mut eth = EthernetFrameMut::new_unchecked(&mut frame[..14]);
        eth.set_dst_addr(dst_mac);
        eth.set_src_addr(src_mac);
        eth.set_ethertype(EthernetProtocol::Arp);
    }

    // ARP packet
    {
        let mut arp = ArpPacketMut::new_unchecked(&mut frame[14..]);
        arp.set_hardware_type(ArpHardware::Ethernet);
        arp.set_protocol_type(EthernetProtocol::Ipv4);
        arp.set_hardware_len(6);
        arp.set_protocol_len(4);
        arp.set_operation(ArpOperation::Reply);
        arp.set_source_hardware_addr(&src_mac.0);
        arp.set_source_protocol_addr(&src_ip.octets());
        arp.set_target_hardware_addr(&dst_mac.0);
        arp.set_target_protocol_addr(&dst_ip.octets());
    }

    frame
}
