//! [NETCHECK] bring-up 自检:内核内主动 TCP 连接公网 IP(经 QEMU SLIRP NAT 出真网),
//! 验证出站 TCP 全链路(SYN/SYN-ACK/ESTABLISHED + 数据收发)。feature `netcheck`(隐含 net_outbound)。
//!
//! 开机替代 add_initproc(不起 shell、不需 disk-net.img):连 1.1.1.1:80 发 HTTP/1.1 GET,
//! 打印 connect/send/recv 结果后关机。配合 qemu -smp4 + filter-dump pcap 看 SYN/SYN-ACK/数据帧。
//! 用 TcpSock 直驱(其 connect/send/recv 不含 current_task().unwrap(),内核任务可安全调用)。

#[cfg(feature = "netcheck")]
pub async fn netcheck_main() {
    use crate::net::tcp_socket::TcpSock;
    use crate::net::wire_util::{IpAddress, IpEndpoint};
    use crate::timer::timed_task::ksleep;
    use core::time::Duration;
    use hal::instruction::{Instruction, InstructionHal};
    use hal::println;

    // 让 boot ARP 先把网关 MAC 解析进缓存(resolve-or-queue 也能兜底,这里降抖动)。
    ksleep(Duration::from_millis(800)).await;
    println!("#### NETCHECK START ####");

    let sock = TcpSock::new_v4_without_handle();
    let remote = IpEndpoint::new(IpAddress::v4(1, 1, 1, 1), 80);
    println!("[NETCHECK] connecting 1.1.1.1:80 ...");
    match sock.connect(remote).await {
        Ok(()) => println!("[NETCHECK] TCP CONNECT OK (SYN/SYN-ACK/ESTABLISHED)"),
        Err(e) => {
            println!("[NETCHECK] TCP CONNECT FAIL: {:?}", e);
            println!("#### NETCHECK DONE ####");
            ksleep(Duration::from_millis(200)).await;
            unsafe { Instruction::shutdown(false) }
        }
    }

    let req = b"GET / HTTP/1.1\r\nHost: 1.1.1.1\r\nConnection: close\r\n\r\n";
    match sock.send(req, None).await {
        Ok(n) => println!("[NETCHECK] sent {} bytes", n),
        Err(e) => println!("[NETCHECK] send FAIL: {:?}", e),
    }

    let mut buf = [0u8; 1024];
    match sock.recv(&mut buf).await {
        Ok((n, _)) => {
            println!("[NETCHECK] RECV {} bytes <<<", n);
            let end = core::cmp::min(n, 80);
            if let Ok(s) = core::str::from_utf8(&buf[..end]) {
                println!("[NETCHECK] head: {:?}", s);
            }
        }
        Err(e) => println!("[NETCHECK] recv FAIL: {:?}", e),
    }

    println!("#### NETCHECK DONE ####");
    ksleep(Duration::from_millis(200)).await;
    unsafe { Instruction::shutdown(false) }
}
