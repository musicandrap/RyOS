//! ConnBucket — per-core 连接分片
//!
//! 职责：连接查找/插入/删除，四元组双向匹配逻辑
//! 依赖：tcp/mod.rs 的 TcpConnection 类型
//! 禁止：协议处理逻辑
//! 多核预留：cross_core_lookup 方法（注释）
//!
//! P2: 合并 entries + id_map 为单一锁 — 消除双锁加锁顺序不一致的死锁风险
//! 同时减少 has_egress_pending / for_each_egress_pending 的锁获取次数

use crate::net::wire_util::IpAddress;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;

use crate::net::tcp::ConnTuple;
use crate::net::tcp::TcpConnection;
use crate::sync::mutex::SpinNoIrqLock;

/// P2: ConnBucket 内部数据 — entries 和 id_map 共享一把锁
///
/// 合并原因：
/// 1. 原 insert() 先锁 id_map 再锁 entries，remove() 先锁 entries 再锁 id_map — ABBA 死锁风险
/// 2. remove_by_id() 也存在加锁顺序不一致
/// 3. has_egress_pending() / for_each_egress_pending() 只需 entries，但 id_map 操作会阻塞它们
/// 4. 当前为单核阶段（CorePerCpuNet[0]），一把锁的争用不会成为瓶颈
struct ConnBucketInner {
    /// 四元组 → 连接映射
    entries: BTreeMap<ConnTuple, Arc<TcpConnection>>,
    /// ID → 连接映射（用于定时器回调）
    id_map: BTreeMap<u64, Arc<TcpConnection>>,
}

/// per-core 连接分片
/// 阶段一：global_shard[0] 包含全部连接
/// 阶段二：按 core_id 分片，消除全局锁竞争
pub struct ConnBucket {
    /// P2: entries + id_map 共享一把锁，消除双锁死锁风险
    inner: SpinNoIrqLock<ConnBucketInner>,
}

impl ConnBucket {
    /// 创建空的连接分片
    pub fn new() -> Self {
        Self {
            inner: SpinNoIrqLock::new(ConnBucketInner {
                entries: BTreeMap::new(),
                id_map: BTreeMap::new(),
            }),
        }
    }

    /// 按四元组查找连接
    pub fn get(&self, quad: &ConnTuple) -> Option<Arc<TcpConnection>> {
        self.inner.lock().entries.get(quad).cloned()
    }

    /// 按连接 ID 查找
    pub fn get_by_id(&self, conn_id: u64) -> Option<Arc<TcpConnection>> {
        self.inner.lock().id_map.get(&conn_id).cloned()
    }

    /// P2: 插入连接 — 单把锁同时维护 entries 和 id_map
    /// 原代码先锁 id_map 再锁 entries（与 remove 顺序相反），存在 ABBA 风险
    pub fn insert(&self, quad: ConnTuple, conn: Arc<TcpConnection>) {
        let mut inner = self.inner.lock();
        inner.id_map.insert(conn.conn_id, conn.clone());
        inner.entries.insert(quad, conn);
    }

    /// P2: 移除连接 — 单把锁，与 insert 自然一致
    pub fn remove(&self, quad: &ConnTuple) -> Option<Arc<TcpConnection>> {
        let mut inner = self.inner.lock();
        if let Some(conn) = inner.entries.remove(quad) {
            inner.id_map.remove(&conn.conn_id);
            Some(conn)
        } else {
            None
        }
    }

    /// P2: 按连接 ID 移除 — 单把锁，无死锁风险
    /// 原代码先锁 id_map 再锁 entries（与 insert 顺序相反）
    pub fn remove_by_id(&self, conn_id: u64) -> Option<Arc<TcpConnection>> {
        let mut inner = self.inner.lock();
        if let Some(conn) = inner.id_map.remove(&conn_id) {
            let quad = inner
                .entries
                .iter()
                .find(|(_, c)| c.conn_id == conn_id)
                .map(|(q, _)| q.clone());
            if let Some(q) = quad {
                inner.entries.remove(&q);
            }
            Some(conn)
        } else {
            None
        }
    }

    /// 遍历所有有 egress_pending 的连接
    /// P2: 只需获取一把锁
    pub fn for_each_egress_pending<F>(&self, mut f: F)
    where
        F: FnMut(&Arc<TcpConnection>),
    {
        let inner = self.inner.lock();
        for conn in inner.entries.values() {
            if conn
                .egress_pending
                .load(core::sync::atomic::Ordering::Acquire)
            {
                f(conn);
            }
        }
    }

    /// 获取连接数量
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    /// ★ [诊断·广撒探针] 非阻塞遍历所有连接：try_lock 成功则逐个回调并返回 true；
    ///   inner 已被占(活跃传输中)则不阻塞、返回 false。用于死锁/周期 dump(单核泵解剖亦用,故不 cfg 门控)。
    pub fn try_for_each_conn<F: FnMut(&Arc<TcpConnection>)>(&self, mut f: F) -> bool {
        match self.inner.try_lock() {
            Some(inner) => {
                for conn in inner.entries.values() {
                    f(conn);
                }
                true
            }
            None => false,
        }
    }

    /// 阻塞遍历所有连接(任务上下文用,如 /proc/net/tcp 枚举)。
    /// 与 len() 同级的短临界区;回调内只做端点/状态快照,不做重活。
    pub fn for_each_conn<F: FnMut(&Arc<TcpConnection>)>(&self, mut f: F) {
        let inner = self.inner.lock();
        for conn in inner.entries.values() {
            f(conn);
        }
    }

    /// ★ NetIrqTask 用：检查是否有任何连接需要 egress 处理
    /// P2: 只需获取一把锁
    pub fn has_egress_pending(&self) -> bool {
        let inner = self.inner.lock();
        for conn in inner.entries.values() {
            if conn
                .egress_pending
                .load(core::sync::atomic::Ordering::Acquire)
            {
                return true;
            }
        }
        false
    }
}
