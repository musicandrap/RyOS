use core::time::Duration;

use crate::net::wire_util::{IpAddress, Ipv4Address, MacAddr};
use alloc::{boxed::Box, sync::Arc, vec};
use log::info;
use spin::Once;
use strum::FromRepr;

use crate::{
    drivers::net::loopback::LoopbackDevice, sync::mutex::SpinNoIrqLock,
    syscall::sys_error::SysError,
};

// ── RyOS 自研网络栈模块 ──
/// ARP 模块
pub mod arp;
/// NetBackend 后端抽象
pub mod backend;
/// ConnBucket per-core 连接分片
pub mod conn_shard;
/// CorePerCpuNet per-core 网络处理单元
pub mod core_net;
/// RyOS Netlink Socket（路由查询与 socket diagnostics）
pub mod netlink_socket;
/// SoftIRQ 软中断
pub mod softirq;
/// TCP 模块（RyOS 自研，新架构）
pub mod tcp;
/// RyOS TCP Socket（替代 tcp_smol）
pub mod tcp_socket;
/// 定时器轮（排序 VecDeque：到期检测 O(1)，插入 O(n)；分层时间轮为规划项）
pub mod timer_wheel;
/// UDP 模块（RyOS 自研，新架构）
pub mod udp;
/// RyOS UDP Socket（替代 udp_smol）
pub mod udp_socket;
/// WakerCell 安全唤醒器
pub mod waker;
/// 报文构建与校验和工具
pub mod wire_util;

// ── 保留模块 ──
/// Network Address Module
pub mod addr;
/// alg Module
pub mod crypto;
/// Network Socket Module
pub mod socket;
/// socketpair concerning
pub mod socketpair;
/// Named AF_UNIX stream sockets.
pub mod unix_socket;

// ★[借鉴·Chronix] 下 60 行沿用自 Chronix:os/src/net/mod.rs
#[repr(u16)]
#[derive(Debug, Clone, Copy, FromRepr, PartialEq, Eq, PartialOrd, Ord)]
/// socket address family, used for syscalls
/// 参考：https://code.dragonos.org.cn/xref/linux-5.19.10/include/linux/socket.h#180
pub enum SaFamily {
    /// unspec
    Unspec = 0,
    /// unix
    AfUnix = 1,
    /// ipv4
    AfInet = 2,
    /// AF_AX25 表示AMPR AX.25的socket
    AX25 = 3,
    /// AF_IPX 表示IPX的socket
    IPX = 4,
    /// AF_APPLETALK 表示Appletalk的socket
    Appletalk = 5,
    /// AF_NETROM 表示AMPR NET/ROM的socket
    Netrom = 6,
    /// AF_BRIDGE 表示多协议桥接的socket
    Bridge = 7,
    /// AF_ATMPVC 表示ATM PVCs的socket
    Atmpvc = 8,
    /// AF_X25 表示X.25的socket
    X25 = 9,
    // /// ipv6
    AfInet6 = 10,
    /// AF_ROSE 表示AMPR ROSE的socket
    Rose = 11,
    /// AF_DECnet Reserved for DECnet project
    Decnet = 12,
    /// AF_NETBEUI Reserved for 802.2LLC project
    Netbeui = 13,
    /// AF_SECURITY 表示Security callback的伪AF
    Security = 14,
    /// AF_KEY 表示Key management API
    Key = 15,
    /// AF_NETLINK 表示Netlink的socket
    Netlink = 16,
    /// AF_PACKET 表示Low level packet interface
    Packet = 17,
    /// AF_ASH 表示Ash
    Ash = 18,
    /// AF_ECONET 表示Acorn Econet
    Econet = 19,
    /// AF_ATMSVC 表示ATM SVCs
    Atmsvc = 20,
    /// AF_RDS 表示Reliable Datagram Sockets
    Rds = 21,
    /// AF_SNA 表示Linux SNA Project
    Sna = 22,
    /// AF_IRDA 表示IRDA sockets
    Irda = 23,
    /// AF_PPPOX 表示PPPoX sockets
    Pppox = 24,
    /// AF_WANPIPE 表示WANPIPE API sockets
    WanPipe = 25,
    /// AF_LLC 表示Linux LLC
    Llc = 26,
    /// AF_IB 表示Native InfiniBand address
    Ib = 27,
    /// AF_MPLS 表示MPLS
    Mpls = 28,
    /// AF_CAN 表示Controller Area Network
    Can = 29,
    /// AF_TIPC 表示TIPC sockets
    Tipc = 30,
    /// AF_BLUETOOTH 表示Bluetooth sockets
    Bluetooth = 31,
    /// AF_IUCV 表示IUCV sockets
    Iucv = 32,
    /// AF_RXRPC 表示RxRPC sockets
    Rxrpc = 33,
    /// AF_ISDN 表示mISDN sockets
    Isdn = 34,
    /// AF_PHONET 表示Phonet sockets
    Phonet = 35,
    /// AF_IEEE802154 表示IEEE 802.15.4 sockets
    Ieee802154 = 36,
    /// AF_CAIF 表示CAIF sockets
    Caif = 37,
    /// AF_ALG 表示Algorithm sockets
    Alg = 38,
    /// AF_NFC 表示NFC sockets
    Nfc = 39,
    /// AF_VSOCK 表示vSockets
    Vsock = 40,
    /// AF_KCM 表示Kernel Connection Multiplexor
    Kcm = 41,
    /// AF_QIPCRTR 表示Qualcomm IPC Router
    Qipcrtr = 42,
    /// AF_SMC 表示SMC-R sockets.
    Smc = 43,
    /// AF_XDP 表示XDP sockets
    Xdp = 44,
    /// AF_MCTP 表示Management Component Transport Protocol
    Mctp = 45,
    /// AF_MAX 表示最大的地址族
    Max = 46,
}

impl TryFrom<u16> for SaFamily {
    type Error = crate::syscall::sys_error::SysError;
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::from_repr(value).map_or(Err(SysError::EINVAL), Ok)
    }
}

/// shutdown flag used in shutdown() syscall
pub const SHUTRD: u8 = 0;
pub const SHUTWR: u8 = 1;
pub const SHUTRDWR: u8 = 2;

pub const RCV_SHUTDOWN: u8 = 1;
pub const SEND_SHUTDOWN: u8 = 2;
pub const SHUTDOWN_MASK: u8 = 3;

/// 临时端口范围
pub const PORT_START: u16 = 0xc000;
pub const PORT_END: u16 = 0xffff;

/// 分配临时端口 — 委托 NetBackend
pub fn get_ephemeral_port() -> socket::SockResult<u16> {
    get_backend().alloc_port()
}

/// Poll the network stack — 委托 NetBackend
pub fn poll_interfaces() {
    get_backend().poll();
}

/// ★[单核网络泵·全 parked 死锁根治] 低频"最后的泵"内核协程（仅单核 spawn，见 main.rs）。
///
/// 根因：单核网络是 inline flush——栈的推进完全依赖【任务上下文】调 poll()。当所有网络任务
/// 同时 park 等待（PARALLEL_TCP 实测 run=0 rdy=0 全 Interruptable）时，没有任何执行体再泵
/// net_softirq：滞留在 loopback/event 队列的帧、到期的 TCP 重传/persist/delayed-ack 定时器
/// 永远无人处理 → 等待者永不被唤醒 → 栈彻底冻结（非确定性挂死真凶之一）。SMP 有绑核
/// NetIrqTask 兜底，单核 inline 模型的前提"总有任务会再调 poll"在全 parked 时破灭。
///
/// 本泵以 ~10ms 节拍兜底：常态下任务们 inline poll 已推进、泵基本空转（一次 poll 空队列仅
/// 几个锁检查）；全 parked 死锁时，下一拍即处理滞留帧/到期重传并 wake 等待者，恢复延迟
/// ≤10ms 无感。用 ksleep 让出（遵 iperf NAPI 教训，绝不忙轮询）。单核协作式下与任务上下文的
/// inline poll 无并发（同一时刻只有一个执行流），不引入新锁序。
#[cfg(not(feature = "smp"))]
pub async fn net_pump_loop() {
    use core::time::Duration;
    // 等 backend 初始化完成（boot 早期 spawn，首拍前让 init 先行）。
    crate::timer::timed_task::ksleep(Duration::from_millis(200)).await;
    loop {
        get_backend().poll();
        crate::timer::timed_task::ksleep(Duration::from_millis(10)).await;
    }
}

pub use unix_socket::UnixSocket;

/// ip white list
pub const LOCAL_IPS: &[IpAddress] = &[
    IpAddress::v4(127, 0, 0, 1),
    IpAddress::v4(0, 0, 0, 0),
    IpAddress::v4(10, 0, 2, 15),
];

// ── 全局后端入口 ──

/// 全局网络后端（NetBackend）
static BACKEND: Once<Arc<dyn backend::NetBackend>> = Once::new();

/// 初始化 NetBackend
pub fn init_backend(b: Arc<dyn backend::NetBackend>) {
    BACKEND.call_once(|| b);
    info!("[net] NetBackend initialized");
}

/// 获取全局网络后端引用
pub fn get_backend() -> &'static Arc<dyn backend::NetBackend> {
    BACKEND.wait()
}

/// 非阻塞获取网络后端:未初始化返回 None(procfs 等早期读取路径用,绝不 wait 挂死)
pub fn try_get_backend() -> Option<&'static Arc<dyn backend::NetBackend>> {
    BACKEND.get()
}

/// 获取运行时 CPU 核心数。
///
/// ★ 必须是【实测在线核数】而非编译期 `MAX_PROCESSORS`。二者一旦不等就会出两处硬故障:
///   1. `net_init` 按此数创建 CorePerCpuNet 并 `kernel_spawn_pinned` 绑核 NetIrqTask ——
///      绑到不存在的核上的 task 永远不被调度,落在那些 core_net 上的连接 egress 无人 pump、
///      waker 无人触发,表现为 send 成功但对端 recv 永久 EAGAIN。
///   2. `process_tcp_packet` 用 `src_port % runtime_num_cores()` 给新连接选核,
///      多出来的核号会把连接分配到上述死核上。
///
/// 历史:`MAX_PROCESSORS` 曾为 8、RV 恰好 `-smp 8`,巧合自洽;为 LA `-smp 12` 抬到 16 后
/// RV 上 16≠8,一半并发连接落进死核 —— 这是题一 CAgent 10 并发只 accept 到 4 个的根因。
pub fn runtime_num_cores() -> usize {
    #[cfg(feature = "smp")]
    {
        crate::mm::nr_cpus().clamp(1, hal::board::MAX_PROCESSORS)
    }
    #[cfg(not(feature = "smp"))]
    {
        1
    }
}

/// 解析本机 IP：真实网卡(dev_flag=true)优先读编译期 `IP` 环境变量，缺省退回 QEMU
/// user-net 的 10.0.2.15；环回设备(dev_flag=false)固定 127.0.0.1。
#[inline]
fn resolve_local_ip(dev_flag: bool) -> IpAddress {
    let text = if dev_flag {
        option_env!("IP").unwrap_or("10.0.2.15")
    } else {
        "127.0.0.1"
    };
    text.parse().unwrap()
}

/// 网络初始化（RyOS 后端，已完全移除 smoltcp 协议栈）
pub fn init_network(dev: Box<dyn crate::devices::NetDevice>, dev_flag: bool) {
    info!("Initialize network (RyOS backend — smoltcp protocol stack removed)");

    // dev 在 net_outbound 下会被 set_device 接管，因此先把 MAC 读出来留作日志/构栈用。
    let ether_addr = MacAddr(dev.mac_address().0);

    let ip = resolve_local_ip(dev_flag);
    // 自研栈构造按 v4 地址工作；非 v4（理论上不会出现）退回 QEMU user-net 默认网段。
    let ipv4 = if let IpAddress::Ipv4(v4) = ip {
        v4
    } else {
        Ipv4Address::new(10, 0, 2, 15)
    };

    // NetBackend：单核硬编码 1 核，SMP 取运行时核数。
    #[cfg(not(feature = "smp"))]
    let core_count = 1usize;
    #[cfg(feature = "smp")]
    let core_count = runtime_num_cores();
    let backend = Arc::new(backend::net_impl::NetBackendImpl::new(
        core_count, ether_addr, ipv4,
    ));
    init_backend(backend.clone());

    // net_outbound: 把真实设备句柄交给后端保管（关闭该特性时 dev 在函数末尾自然 drop，
    // 此前 MAC 已读取，无影响）。
    #[cfg(feature = "net_outbound")]
    backend.set_device(dev);

    // net_outbound: 启动期主动 ARP(仅真实设备 dev_flag=true):
    //   1) gratuitous ARP(target=self)宣告本机 MAC;
    //   2) 网关 ARP Request(target=gateway)提前解析 10.0.2.2,连接前预热缓存。
    // 两帧推入 core_nets[0].tx_queue,由首次 poll()/per-core task tick 经 pump 发出。
    #[cfg(feature = "net_outbound")]
    if dev_flag {
        if let Some(home) = backend.core_nets.first() {
            let build =
                |target| crate::net::arp::protocol::build_arp_request(ether_addr, ipv4, target);
            let gratuitous = build(ipv4);
            let gateway_req = build(backend.gateway_ip);
            let mut txq = home.tx_queue.lock();
            txq.push(gratuitous);
            txq.push(gateway_req);
        }
    }

    // ★ SMP: 为每个 CorePerCpuNet spawn 一个绑核 NetIrqTask
    #[cfg(feature = "smp")]
    {
        use crate::executor::kernel_spawn_pinned;
        for core in 0..runtime_num_cores() {
            let backend_clone = Arc::clone(&backend);
            let (runnable, task) = kernel_spawn_pinned(core, async move {
                crate::net::softirq::net_softirq_task_per_core(core, backend_clone).await;
            });
            runnable.schedule();
            // ★ 关键修复：不 detach 会让 async-task 在 Task<()> 句柄 drop 时取消整个
            //   runnable —— run_until_idle pop 出来直接析构、不 poll future。
            //   这是 NetIrqTask 自架构起从未真正运行的根因。
            task.detach();
        }
    }

    // net_outbound + smp: 额外派生单一 RX-pump 任务,把真实网卡入站帧泵进各 home core 的 rx_queue。
    //   per-core NetIrqTask 仍为权威(上方绑核 spawn);TX-drain 在 net_softirq_task_per_core 尾部。
    #[cfg(all(feature = "smp", feature = "net_outbound"))]
    {
        let backend_rx = Arc::clone(&backend);
        let (runnable, task) = crate::executor::kernel_spawn_pinned(0, async move {
            crate::net::softirq::net_rx_pump_task(backend_rx).await;
        });
        runnable.schedule();
        task.detach();
    }

    // net_outbound 单核:spawn 一个后台泵任务周期 poll() 驱动网络栈。
    //   原设计假设客户端用阻塞 socket(经 net_retry 内联驱动 poll);但 tokio/reqwest 用非阻塞 socket+epoll,
    //   不走 net_retry → 排队的 SYN/帧无人发送、入站帧无人处理。后台泵每 2ms flush 一次 tx/rx,异步客户端
    //   才能推进;也顺带 boot 后即把 gratuitous/gateway ARP 发出(不必等首个 connect)。
    #[cfg(all(not(feature = "smp"), feature = "net_outbound"))]
    crate::task::schedule::spawn_kernel_task(async move {
        loop {
            crate::net::get_backend().poll();
            crate::timer::timed_task::ksleep(Duration::from_millis(2)).await;
        }
    });

    info!("  ether:    {}", ether_addr);
    info!("  ip:       {}", ip);
}
