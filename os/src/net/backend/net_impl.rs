//! NetBackend — 结构体定义与构造
//!
//! 阶段一：core_nets.len() == 1
//! 阶段二：core_nets.len() == NUM_CORES（运行时动态）
//!
//! P0: PortRegistry 分片锁 — 按端口哈希分到 16 个独立分片，消除全局单锁
//! P1: alloc_port 优化 — AtomicU16 游标 + 分片内查找，消除双重锁

use crate::net::wire_util::{IpAddress, IpEndpoint, Ipv4Address, MacAddr};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering as AtomicOrdering};

use crate::net::arp::cache::ArpCache;
use crate::net::core_net::CorePerCpuNet;
use crate::net::tcp::listener::TcpListener;
use crate::net::tcp::socket_api::TcpSocket;
use crate::net::tcp::TcpConnection;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::sys_error::SysError;

// ═══════════════════════════════════════════════════════════
// 统一端口注册表 — 解决三套端口管理冲突问题
// key = (port, protocol_type, ip_version)
// ═══════════════════════════════════════════════════════════

/// 协议类型（PortRegistry key 第二分量）
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PortProtocol {
    Tcp = 0,
    Udp = 1,
}

/// IP 版本（PortRegistry key 第三分量）
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PortIpVer {
    V4 = 0,
    V6 = 1,
}

pub type PortKey = (u16, u8, u8); // (port, protocol as u8, ip_version as u8)

pub fn make_port_key(port: u16, proto: PortProtocol, ipver: PortIpVer) -> PortKey {
    (port, proto as u8, ipver as u8)
}

fn port_key_for_any_proto(port: u16) -> impl Fn(&PortKey) -> bool {
    move |(p, _proto, _ipver): &PortKey| *p == port
}

/// 端口占用者类型
pub enum PortOwner {
    /// RyOS TCP 监听器
    TcpListen(Arc<TcpListener>),
    /// RyOS TCP 连接（已连接但非监听）
    TcpConnection(u64),
    /// RyOS UDP 连接
    Udp(u64),
    // ★[简化·P0] SmoltcpTcp/SmoltcpUdp 过渡期变体(零使用)已删。
}

impl core::fmt::Debug for PortOwner {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PortOwner::TcpListen(_) => write!(f, "TcpListen"),
            PortOwner::TcpConnection(id) => write!(f, "TcpConnection({})", id),
            PortOwner::Udp(id) => write!(f, "Udp({})", id),
        }
    }
}

// ── P0: 分片数 ──
/// 端口注册表分片数 — 2 的幂次，便于取模运算
/// 16 个分片可将 4 核并发竞争概率从 100% 降到 ~6%
const PORT_SHARDS: usize = 16;

/// P0: 单个端口分片 — 每个分片拥有独立的 SpinNoIrqLock
///
/// 分片策略：按 port % PORT_SHARDS 分配。
/// 同一端口的所有协议/版本条目都在同一分片内，
/// 因此 is_port_used() 只需锁一个分片，而非全局遍历。
struct PortShard {
    entries: SpinNoIrqLock<BTreeMap<PortKey, PortOwner>>,
}

impl PortShard {
    const fn new() -> Self {
        Self {
            entries: SpinNoIrqLock::new(BTreeMap::new()),
        }
    }
}

/// P0: 分片式端口注册表 — 替代原来的全局单锁 PortRegistry
///
/// 优化效果：
/// - register/release/replace 等操作只锁 port 对应的单个分片
/// - is_port_used() 只锁一个分片而非全局 BTreeMap
/// - 4 核并发时锁竞争从 100% 降到 ~6%（16 分片下）
/// - 消除了 alloc_port 的双重锁嵌套（P1 配合）
pub struct PortRegistry {
    shards: [PortShard; PORT_SHARDS],
}

impl PortRegistry {
    /// 创建分片式端口注册表（const fn，用于 static 初始化）
    pub const fn new() -> Self {
        Self {
            shards: [
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
                PortShard::new(),
            ],
        }
    }

    /// 根据 port 计算 shard 索引
    #[inline]
    fn shard_index(&self, port: u16) -> usize {
        (port as usize) & (PORT_SHARDS - 1) // 等价于 % PORT_SHARDS，但更快
    }

    /// 获取 port 对应的分片引用
    #[inline]
    fn shard_for(&self, port: u16) -> &PortShard {
        &self.shards[self.shard_index(port)]
    }

    /// 注册端口占用 — P0: 只锁目标分片
    pub fn register(&self, key: PortKey, owner: PortOwner) -> Result<(), SysError> {
        let shard = self.shard_for(key.0);
        let mut entries = shard.entries.lock();
        if entries.contains_key(&key) {
            let existing = entries.get(&key);
            log::debug!(
                "[PortRegistry] register rejected: {:?} occupied by {:?}, new={:?}",
                key,
                existing,
                owner
            );
            return Err(SysError::EADDRINUSE);
        }
        log::info!("[PortRegistry] register: {:?} → {:?}", key, owner);
        entries.insert(key, owner);
        Ok(())
    }

    /// 释放端口 — P0: 只锁目标分片
    pub fn release(&self, key: PortKey) {
        let shard = self.shard_for(key.0);
        let removed = shard.entries.lock().remove(&key);
        if removed.is_some() {
            log::info!("[PortRegistry] release: {:?} freed", key);
        }
    }

    /// Release an ephemeral TCP lease only if it still belongs to the exact
    /// socket handle that created the connection.  Active close keeps the
    /// lease through FIN/TimeWait, so a later explicit SO_REUSE bind must not
    /// be deleted by the old connection's delayed destructor.
    pub fn release_tcp_connection(&self, key: PortKey, expected_handle: u64) {
        let shard = self.shard_for(key.0);
        let mut entries = shard.entries.lock();
        let owned = matches!(
            entries.get(&key),
            Some(PortOwner::TcpConnection(handle)) if *handle == expected_handle
        );
        if owned {
            entries.remove(&key);
            log::info!(
                "[PortRegistry] release deferred TCP lease: {:?} handle={}",
                key,
                expected_handle,
            );
        }
    }

    /// 查询端口是否被占用（任意协议、任意 IP 版本）
    /// P0: 只锁 port 对应的单个分片（而非全局遍历）
    /// 因为同一 port 的所有条目都在同一分片内
    /// ★[#2] 原 alloc_port 的查空闲依赖此函数；改为 alloc_port_register 原子占位后此处不再被调用，
    ///   保留为通用工具(诊断/未来用)，标注 allow 以免 dead_code 警告。
    #[allow(dead_code)]
    pub fn is_port_used(&self, port: u16) -> bool {
        let shard = self.shard_for(port);
        let entries = shard.entries.lock();
        entries.keys().any(|(p, _, _)| *p == port)
    }

    /// 替换端口占用者（用于 TCP 连接建立后替换监听器条目）
    /// P0: 只锁目标分片
    pub fn replace(&self, key: PortKey, owner: PortOwner) {
        let shard = self.shard_for(key.0);
        let mut entries = shard.entries.lock();
        let old = entries.get(&key);
        log::info!("[PortRegistry] replace: {:?} {:?} → {:?}", key, old, owner);
        entries.insert(key, owner);
    }

    /// SO_REUSEADDR 注册 — 释放旧占用后重新注册
    /// P0: 只锁目标分片
    pub fn register_reuse(&self, key: PortKey, owner: PortOwner) -> Result<(), SysError> {
        let shard = self.shard_for(key.0);
        let mut entries = shard.entries.lock();
        let old = entries.get(&key);
        log::info!(
            "[PortRegistry] register_reuse: {:?} {:?} → {:?}",
            key,
            old,
            owner
        );
        entries.insert(key, owner);
        Ok(())
    }
}

/// 全局统一端口注册表（P0: 分片式，16 个独立锁）
pub static PORT_REGISTRY: PortRegistry = PortRegistry::new();

// ═══════════════════════════════════════════════════════════
// NetBackend
// ═══════════════════════════════════════════════════════════

/// RyOS 多核网络后端
/// 阶段一：core_nets.len() == 1
/// 阶段二：core_nets.len() == NUM_CORES
pub struct NetBackendImpl {
    /// per-core 网络处理单元数组
    pub core_nets: alloc::vec::Vec<CorePerCpuNet>,
    /// 共享端口表（读多写少）— 仅存储 TCP Listener，端口冲突由 PortRegistry 统一管理
    pub port_table: SpinNoIrqLock<BTreeMap<u16, Arc<TcpListener>>>,
    /// ARP 缓存
    /// off：plain value（字节不变）；net_outbound：Arc 以便共享进每个 CorePerCpuNet。
    /// 两种类型对所有 `arp_cache.X()` 调用站点透明（Arc derefs，方法均 &self）。
    #[cfg(not(feature = "net_outbound"))]
    pub arp_cache: ArpCache,
    #[cfg(feature = "net_outbound")]
    pub arp_cache: Arc<ArpCache>,
    /// TCP socket 映射：handle → TcpSocket
    pub(crate) tcp_sockets: SpinNoIrqLock<BTreeMap<u64, Arc<TcpSocket>>>,
    /// TCP 连接映射：handle → TcpConnection（连接建立后设置）
    pub(crate) tcp_conns: SpinNoIrqLock<BTreeMap<u64, Arc<TcpConnection>>>,
    /// UDP 连接映射：handle → UdpConnection
    pub(crate) udp_conns: SpinNoIrqLock<BTreeMap<u64, Arc<crate::net::udp::socket::UdpConnection>>>,
    /// 本地 MAC
    pub local_mac: MacAddr,
    /// 本地 IP
    pub local_ip: Ipv4Address,
    /// 网关 IP
    pub gateway_ip: Ipv4Address,
    /// 下一个 handle ID
    next_handle: AtomicU64,
    /// 运行时核心数
    num_cores: usize,
    /// 真实网络设备句柄（net_outbound：保留 virtio-net 用于出网；LEAF 锁，禁止跨 core/rx_buf 持有）
    #[cfg(feature = "net_outbound")]
    pub device:
        crate::sync::mutex::SpinNoIrqLock<Option<alloc::boxed::Box<dyn crate::devices::NetDevice>>>,
}

const PORT_START: u16 = 0xc000;
const PORT_END: u16 = 0xffff;

impl NetBackendImpl {
    /// 创建 NetBackend
    /// num_cores: 运行时 CPU 核心数（1 = 单核退化，>1 = 多核模式）
    pub fn new(num_cores: usize, local_mac: MacAddr, local_ip: Ipv4Address) -> Self {
        // net_outbound：共享 ARP 缓存（Arc），克隆进每个 CorePerCpuNet 以便 process_frame 学习/重发。
        #[cfg(feature = "net_outbound")]
        let arp_cache = Arc::new(ArpCache::new());
        let mut core_nets = alloc::vec::Vec::with_capacity(num_cores);
        for i in 0..num_cores {
            #[cfg(not(feature = "net_outbound"))]
            core_nets.push(CorePerCpuNet::new(i));
            #[cfg(feature = "net_outbound")]
            core_nets.push(CorePerCpuNet::new(i, arp_cache.clone()));
        }
        Self {
            core_nets,
            port_table: SpinNoIrqLock::new(BTreeMap::new()),
            #[cfg(not(feature = "net_outbound"))]
            arp_cache: ArpCache::new(),
            #[cfg(feature = "net_outbound")]
            arp_cache,
            tcp_sockets: SpinNoIrqLock::new(BTreeMap::new()),
            tcp_conns: SpinNoIrqLock::new(BTreeMap::new()),
            udp_conns: SpinNoIrqLock::new(BTreeMap::new()),
            local_mac,
            local_ip,
            gateway_ip: Ipv4Address::new(10, 0, 2, 2),
            next_handle: AtomicU64::new(1),
            num_cores,
            #[cfg(feature = "net_outbound")]
            device: SpinNoIrqLock::new(None),
        }
    }

    /// 安装真实网络设备句柄（net_outbound）
    #[cfg(feature = "net_outbound")]
    pub fn set_device(&self, dev: alloc::boxed::Box<dyn crate::devices::NetDevice>) {
        *self.device.lock() = Some(dev);
    }

    /// 分配 handle ID
    pub(crate) fn alloc_handle(&self) -> u64 {
        self.next_handle.fetch_add(1, AtomicOrdering::Relaxed)
    }

    /// P1: 原子分配并占位临时端口 — 消除 TOCTOU（#2 根治·多核回环丢连接）
    ///
    /// 【根因】原 alloc_port 只 is_port_used() 查空闲、不占，返回后到调用方 register() 之间有窗口：
    ///   并发 connect 在不同核上读到同一 CURR、查到同一空闲端口、各自返回，第二个 register 撞
    ///   EADDRINUSE → connect 无重试当场失败(单核串行免疫,故 RV 单核 0 丢 / LA 8 核丢 ~6)。
    /// 【修法】把"查空闲"与"占住"并进 PortRegistry 分片锁的【同一临界区】：循环内直接 register 候选
    ///   端口(register 内部持分片锁做 contains_key 检查 + insert，原子)，成功即独占并返回——端口已注册，
    ///   调用方无需二次 register；被占则试下一个。make_owner 每次尝试现造 owner，免去 PortOwner 需 Clone。
    ///   CURR 游标仅作 relaxed 提示，正确性完全由 register 原子占位保证。端口按 (proto,ipver) 独立命名空间
    ///   (与真实 TCP/UDP 语义一致，比原 is_port_used 跨协议共享更贴切)。
    pub(crate) fn alloc_port_register(
        &self,
        protocol: PortProtocol,
        ipver: PortIpVer,
        mut make_owner: impl FnMut() -> PortOwner,
    ) -> Result<u16, SysError> {
        static CURR: AtomicU16 = AtomicU16::new(PORT_START);
        let start = CURR.load(AtomicOrdering::Relaxed);
        let mut port = start;
        loop {
            // 向前推进游标
            port = if port >= PORT_END {
                PORT_START
            } else {
                port + 1
            };
            // ★ 原子占位：register 在分片锁临界区内 contains_key 检查 + insert，成功即独占该端口
            if PORT_REGISTRY
                .register(make_port_key(port, protocol, ipver), make_owner())
                .is_ok()
            {
                CURR.store(port, AtomicOrdering::Relaxed);
                return Ok(port);
            }
            if port == start {
                break;
            }
        }
        Err(SysError::EADDRINUSE)
    }

    /// 连接归属的 CorePerCpuNet
    /// 单核：local_port % 1 == 0，始终返回 core_nets[0]
    /// 多核：按端口 hash 分片到不同 core
    #[inline]
    pub fn core_for_conn(&self, local_port: u16) -> &CorePerCpuNet {
        let idx = (local_port as usize) % self.num_cores;
        &self.core_nets[idx]
    }

    /// 是否为多核模式
    #[inline]
    pub fn is_smp(&self) -> bool {
        self.num_cores > 1
    }
}
