//! /proc/net/tcp 与 /proc/net/udp — Linux 格式连接表。
//! busybox netstat / CAgent 统计 TCP 连接数读取。
//! 动态内容:每次 read 调 serialize() 时从 net 后端重新枚举(同 meminfo 模式)。
//!
//! 行格式对齐 Linux net/ipv4/tcp_ipv4.c get_tcp4_sock / net/ipv4/udp.c udp4_format_sock:
//!   sl: local_address rem_address st tx_queue:rx_queue tr:tm->when retrnsmt uid timeout inode ...
//! 地址列是把网络序 be32 按本机字节序(LE)读成 u32 后 %08X 打印,
//! 即 127.0.0.1 → 0100007F;端口是主机序 %04X。busybox netstat 的 sscanf
//! ("%d: %64[0-9A-Fa-f]:%X %64[...]:%X %X %lX:%lX %*X:%*X %*X %d %*d %ld")
//! 至少要求到 inode 列存在,故 uid/timeout/inode 之后各列全部补齐(填 0/占位)。

use alloc::format;
use alloc::string::String;

use crate::fs::tmpfs::inode::InodeContent;
use crate::net::backend::ProcNetEntry;
use crate::net::wire_util::IpAddress;

/// IPv4 → /proc/net 的地址编码:be32 按 LE 读数(RV/LA 均小端,与 Linux 行为一致)。
/// v6 地址不属于 v4 表,返回 None 跳过该条目。
fn hex_ip(addr: &IpAddress) -> Option<u32> {
    match addr {
        IpAddress::Ipv4(v4) => Some(u32::from_le_bytes(v4.0)),
        IpAddress::Ipv6(_) => None,
    }
}

/// /proc/net/tcp
pub struct ProcNetTcp;

impl InodeContent for ProcNetTcp {
    fn serialize(&self) -> String {
        // 头行照抄 Linux tcp_ipv4.c(busybox 首行直接跳过,但保持逐字一致)
        let mut out = String::from(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n",
        );
        if let Some(backend) = crate::net::try_get_backend() {
            let mut sl = 0usize;
            for e in backend.proc_tcp_entries() {
                let (Some(lip), Some(rip)) = (hex_ip(&e.local.addr), hex_ip(&e.remote.addr)) else {
                    continue;
                };
                // 列:sl local rem st txq:rxq tr:when retrnsmt uid timeout inode ref ptr rto ato qack cwnd ssthresh
                out += &format!(
                    "{:4}: {:08X}:{:04X} {:08X}:{:04X} {:02X} 00000000:00000000 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0\n",
                    sl,
                    lip,
                    e.local.port,
                    rip,
                    e.remote.port,
                    e.state,
                    1000 + sl, // 伪 inode:非零且唯一即可(netstat -p 才会去 fd 反查)
                );
                sl += 1;
            }
        }
        out
    }
}

/// /proc/net/tcp6 — 空表(仅表头,头行照抄 Linux tcp_ipv6.c)。
/// 内核未启用 IPv6,但 busybox netstat 固定尝试读 v6 表,缺文件会打报错噪声。
pub struct ProcNetTcp6;

impl InodeContent for ProcNetTcp6 {
    fn serialize(&self) -> String {
        String::from(
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n",
        )
    }
}

/// /proc/net/udp6 — 空表(仅表头,头行照抄 Linux udp6 格式,较 tcp6 多 ref pointer drops 三列)。
pub struct ProcNetUdp6;

impl InodeContent for ProcNetUdp6 {
    fn serialize(&self) -> String {
        String::from(
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n",
        )
    }
}

/// /proc/net/udp
pub struct ProcNetUdp;

impl InodeContent for ProcNetUdp {
    fn serialize(&self) -> String {
        // 头行照抄 Linux udp.c(udp 表比 tcp 多 ref pointer drops 三列)
        let mut out = String::from(
            "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n",
        );
        if let Some(backend) = crate::net::try_get_backend() {
            let mut sl = 0usize;
            for e in backend.proc_udp_entries() {
                let (Some(lip), Some(rip)) = (hex_ip(&e.local.addr), hex_ip(&e.remote.addr)) else {
                    continue;
                };
                out += &format!(
                    "{:5}: {:08X}:{:04X} {:08X}:{:04X} {:02X} 00000000:00000000 00:00000000 00000000     0        0 {} 2 0000000000000000 0\n",
                    sl,
                    lip,
                    e.local.port,
                    rip,
                    e.remote.port,
                    e.state,
                    2000 + sl,
                );
                sl += 1;
            }
        }
        out
    }
}
