//! ARP 缓存

use crate::net::wire_util::{Ipv4Address, MacAddr};
use crate::sync::mutex::SpinNoIrqLock;
use alloc::collections::BTreeMap;

/// ARP 缓存条目
struct ArpEntry {
    mac: MacAddr,
    /// 到期时间（微秒）
    expires_at: u64,
}

/// net_outbound: 待解析条目（未命中缓存时，把待发帧暂存到这里，等 ARP Reply 学到 MAC 再重发）
#[cfg(feature = "net_outbound")]
struct PendingArp {
    /// 等待该 IP 解析的待发帧（dst MAC 为 BROADCAST 占位，解析后重盖 frame[0..6]）
    queued_frames: alloc::vec::Vec<alloc::vec::Vec<u8>>,
    /// 最近一次发出 ARP Request 的时间（微秒）
    last_req_us: u64,
    /// 已尝试次数
    attempts: u8,
}

/// net_outbound: resolve_or_queue 的返回结果
#[cfg(feature = "net_outbound")]
pub enum ArpResolve {
    /// 缓存命中，调用者可直接用该 MAC 发送
    Hit(MacAddr),
    /// 未命中：帧已入队（pending），调用者应发出该 ARP Request 帧
    Miss(alloc::vec::Vec<u8>),
}

/// ARP 缓存
pub struct ArpCache {
    entries: SpinNoIrqLock<BTreeMap<[u8; 4], ArpEntry>>,
    /// net_outbound: 待解析队列（独立 LEAF 锁，绝不嵌套在 entries / core / rx_buf 内）
    #[cfg(feature = "net_outbound")]
    pending: SpinNoIrqLock<BTreeMap<[u8; 4], PendingArp>>,
}

/// ARP 缓存条目 TTL（微秒）：30s
const ARP_CACHE_TTL_US: u64 = 30_000_000;

/// net_outbound: ARP Request 重试间隔（微秒）：~1s
#[cfg(feature = "net_outbound")]
const ARP_RETRY_INTERVAL_US: u64 = 1_000_000;

/// net_outbound: ARP Request 最大尝试次数（之后降级 BROADCAST）
#[cfg(feature = "net_outbound")]
const ARP_MAX_ATTEMPTS: u8 = 3;

impl ArpCache {
    pub fn new() -> Self {
        Self {
            entries: SpinNoIrqLock::new(BTreeMap::new()),
            #[cfg(feature = "net_outbound")]
            pending: SpinNoIrqLock::new(BTreeMap::new()),
        }
    }

    /// 查询 IP 对应的 MAC
    pub fn lookup(&self, ip: Ipv4Address) -> Option<MacAddr> {
        let mut entries = self.entries.lock();
        let now = crate::timer::get_current_time_us() as u64;
        if let Some(entry) = entries.get(&ip.octets()) {
            if now < entry.expires_at {
                return Some(entry.mac);
            }
            // 过期，移除
            entries.remove(&ip.octets());
        }
        None
    }

    /// 插入 ARP 条目
    pub fn insert(&self, ip: Ipv4Address, mac: MacAddr) {
        let now = crate::timer::get_current_time_us() as u64;
        self.entries.lock().insert(
            ip.octets(),
            ArpEntry {
                mac,
                expires_at: now + ARP_CACHE_TTL_US,
            },
        );
    }

    /// 移除条目
    pub fn remove(&self, ip: &Ipv4Address) {
        self.entries.lock().remove(&ip.octets());
    }

    /// net_outbound: 解析或入队。
    ///
    /// 命中 → 返回 `Hit(mac)`，调用者立即用真实 MAC 发送。
    /// 未命中 → 把 `frame`（dst MAC 为 BROADCAST 占位）压入 pending 队列，并返回 `Miss(request)`，
    ///          调用者把该 ARP Request 帧推入 tx_queue。学到 MAC 后由 take_resolved 取回重发。
    ///
    /// 锁序：先短拿短放 entries（命中即返回），未命中再拿 pending；二者绝不嵌套同时持有。
    #[cfg(feature = "net_outbound")]
    pub fn resolve_or_queue(
        &self,
        ip: Ipv4Address,
        frame: alloc::vec::Vec<u8>,
        local_mac: MacAddr,
        local_ip: Ipv4Address,
    ) -> ArpResolve {
        // 命中检查（lookup 内部短拿短放 entries 锁）
        if let Some(mac) = self.lookup(ip) {
            return ArpResolve::Hit(mac);
        }
        let now = crate::timer::get_current_time_us() as u64;
        let request = crate::net::arp::protocol::build_arp_request(local_mac, local_ip, ip);
        // 未命中：入队待发帧（pending 独立 LEAF 锁）
        {
            let mut pending = self.pending.lock();
            let entry = pending.entry(ip.octets()).or_insert_with(|| PendingArp {
                queued_frames: alloc::vec::Vec::new(),
                last_req_us: now,
                attempts: 0,
            });
            entry.queued_frames.push(frame);
            entry.last_req_us = now;
            entry.attempts = entry.attempts.saturating_add(1);
        }
        ArpResolve::Miss(request)
    }

    /// net_outbound: 学到新 MAC 后，取回该 IP 的全部待发帧（清空 pending 项），供调用者重盖 dst MAC 后重发。
    ///
    /// 锁序：只拿 pending（LEAF）。
    #[cfg(feature = "net_outbound")]
    pub fn take_resolved(&self, ip: Ipv4Address) -> alloc::vec::Vec<alloc::vec::Vec<u8>> {
        let mut pending = self.pending.lock();
        match pending.remove(&ip.octets()) {
            Some(p) => p.queued_frames,
            None => alloc::vec::Vec::new(),
        }
    }

    /// net_outbound: 定时重试驱动。
    ///
    /// 对每个 pending 项：若距上次请求超过 ARP_RETRY_INTERVAL_US 且尝试次数 < ARP_MAX_ATTEMPTS，
    /// 返回一个新的 ARP Request 帧（调用者推入 tx_queue）；超过最大尝试次数则丢弃该 pending 项
    /// 的待发帧并放弃（其上层逻辑用 BROADCAST 兜底，绝不死锁）。
    ///
    /// 锁序：只拿 pending（LEAF）。
    #[cfg(feature = "net_outbound")]
    pub fn needs_retry(
        &self,
        now: u64,
        local_mac: MacAddr,
        local_ip: Ipv4Address,
    ) -> alloc::vec::Vec<(Ipv4Address, alloc::vec::Vec<u8>)> {
        let mut out = alloc::vec::Vec::new();
        let mut pending = self.pending.lock();
        let mut to_remove: alloc::vec::Vec<[u8; 4]> = alloc::vec::Vec::new();
        for (ip_bytes, entry) in pending.iter_mut() {
            if entry.attempts >= ARP_MAX_ATTEMPTS {
                // 超过最大尝试次数：放弃 pending（上层 BROADCAST 兜底）
                to_remove.push(*ip_bytes);
                continue;
            }
            if now.saturating_sub(entry.last_req_us) >= ARP_RETRY_INTERVAL_US {
                let ip = Ipv4Address::from_bytes(ip_bytes);
                let request = crate::net::arp::protocol::build_arp_request(local_mac, local_ip, ip);
                entry.last_req_us = now;
                entry.attempts = entry.attempts.saturating_add(1);
                out.push((ip, request));
            }
        }
        for ip_bytes in to_remove {
            pending.remove(&ip_bytes);
        }
        out
    }
}
