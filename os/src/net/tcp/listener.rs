//! TCP 监听器
//!
//! 职责：TcpListener、syn_queue、accept_queue、三次握手协调
//! 依赖：tcp/mod.rs 类型, wire_util, state_machine

use crate::net::wire_util::{IpAddress, IpEndpoint, IpListenEndpoint};
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::task::Waker;

use crate::net::conn_shard::ConnBucket;
use crate::net::tcp::{TcpConnection, TcpFsmState, SYN_TIMEOUT_US, TCP_MSS};
use crate::net::timer_wheel::TimingWheel;
use crate::net::waker::WakerCell;
use crate::net::wire_util;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::sys_error::SysError;

/// SYN 队列最大长度
const SYN_QUEUE_SIZE: usize = 512;

/// TCP 监听器
pub struct TcpListener {
    /// 监听的端点
    pub listen_endpoint: IpListenEndpoint,
    /// 半连接队列（SYN 已到达，等待 ACK）
    syn_queue: SpinNoIrqLock<VecDeque<Arc<TcpConnection>>>,
    /// 已完成连接队列
    accept_queue: SpinNoIrqLock<VecDeque<Arc<TcpConnection>>>,
    /// accept 等待的 waker（单 WakerCell，用 pending 标志防止 lost wakeup）
    accept_waker: WakerCell,
}

impl TcpListener {
    /// 创建新的监听器
    pub fn new(local: IpListenEndpoint) -> Self {
        Self {
            listen_endpoint: local,
            syn_queue: SpinNoIrqLock::new(VecDeque::with_capacity(SYN_QUEUE_SIZE)),
            accept_queue: SpinNoIrqLock::new(VecDeque::new()),
            accept_waker: WakerCell::new(),
        }
    }

    /// 收到 SYN 包时调用，创建半连接
    /// ★ Bug #53: core_id 参数标识连接注册的 CorePerCpuNet，确保事件路由正确
    pub fn on_syn(
        &self,
        src: IpEndpoint,
        dst: IpEndpoint,
        peer_isn: u32,
        core_id: usize,
    ) -> Option<Arc<TcpConnection>> {
        let mut syn_queue = self.syn_queue.lock();
        if syn_queue.len() >= SYN_QUEUE_SIZE {
            log::warn!("[TcpListener::on_syn] syn_queue overflow!");
            return None;
        }

        log::info!(
            "[TcpListener::on_syn] new SYN from {} -> port {}, peer_isn={}",
            src,
            self.listen_endpoint.port,
            peer_isn
        );

        let local_ep = IpEndpoint::new(
            match self.listen_endpoint.addr {
                Some(a) => a,
                None => dst.addr,
            },
            self.listen_endpoint.port,
        );
        let conn = TcpConnection::new(local_ep, src, core_id);

        let isn = crate::timer::get_current_time_us() as u32;
        {
            let mut core = conn.core.lock();
            core.init_syn_received(isn, peer_isn);
            // ★ 记录创建时间，用于 SYN 超时清理
            core.syn_created_us = crate::timer::get_current_time_us() as u64;
        }

        syn_queue.push_back(conn.clone());

        log::info!(
            "[TcpListener::on_syn] new connection from {} → {}",
            src,
            local_ep
        );

        Some(conn)
    }

    /// 收到完成三次握手的 ACK 时，将连接从 syn_queue 移到 accept_queue
    pub fn on_established(&self, conn: &Arc<TcpConnection>) {
        log::info!(
            "[TcpListener::on_established] conn {} established, moving to accept_queue",
            conn.conn_id
        );
        {
            let mut syn_queue = self.syn_queue.lock();
            syn_queue.retain(|c| c.conn_id != conn.conn_id);
        }
        {
            let mut accept_queue = self.accept_queue.lock();
            accept_queue.push_back(conn.clone());
        }

        // ★ 唤醒等待 accept 的任务
        // WakerCell::wake() 内部有 pending 标志保护 lost wakeup
        self.accept_waker.wake();

        log::info!(
            "[TcpListener] connection {} established, added to accept_queue",
            conn.conn_id
        );
    }

    /// 从 accept_queue 取出一个已建立的连接
    pub fn accept(&self) -> Option<Arc<TcpConnection>> {
        self.accept_queue.lock().pop_front()
    }

    /// 检查是否有可接受的连接
    pub fn can_accept(&self) -> bool {
        !self.accept_queue.lock().is_empty()
    }

    /// 注册 accept waker
    ///
    /// 同一任务重复注册只刷新槽位、不制造自唤醒；换成别的任务时仍唤醒旧等待者。
    pub fn register_accept_waker(&self, waker: &Waker) {
        self.accept_waker.register_latest(waker);
    }

    /// ★ 清理 listener 关联的所有连接（listener 关闭时调用）
    /// 遍历 syn_queue + accept_queue，将每个连接从 conn_shard 移除，
    /// 取消定时器，并设置状态为 Closed
    /// ★ 方案E：先 drain 队列收集连接，释放队列锁，再逐一 deallocate
    /// 避免在 SpinNoIrqLock 内触发堆分配器锁造成 ABBA 死锁
    pub fn cleanup(
        &self,
        core_net: &crate::net::core_net::CorePerCpuNet,
        local_mac: crate::net::wire_util::MacAddr,
    ) {
        let conn_shard: &ConnBucket = &core_net.conn_shard;
        let timer_wheel: &TimingWheel = &core_net.timer_wheel;
        let mut cleaned = 0u32;
        let mut to_deallocate: alloc::vec::Vec<Arc<TcpConnection>> = alloc::vec::Vec::new();

        // 清理 syn_queue：drain 出连接，释放队列锁后再 deallocate。
        // 半开连接保持【静默】删除(不回 RST)——iperf3 重开 listener 的空窗语义依赖客户端 SYN 重传,
        // 与 process_tcp_packet 的"loopback 无 listener 丢 SYN"决策一致。
        {
            let mut syn_queue = self.syn_queue.lock();
            for conn in syn_queue.drain(..) {
                conn.core.lock().state = TcpFsmState::Closed;
                timer_wheel.cancel_all(conn.conn_id);
                conn_shard.remove_by_id(conn.conn_id);
                to_deallocate.push(conn);
                cleaned += 1;
            }
        }

        // 清理 accept_queue
        // ★[P1c·孤儿收养] accept_queue 里的连接【三次握手已完成】,对端可能已 park 等数据。
        //   P1 版曾对其立即发 RST——但实测(FIN-T 时序取证)误杀合法新连接:iperf3 server【每个
        //   test 结束都关旧开新 listener】,下一 test 的控制连接若在旧 listener 关闭前完成握手,
        //   就躺在旧 accept_queue 里→立即 RST=击杀下一 test("control socket closed unexpectedly")。
        //   现改【移交孤儿表】:连接保持 Established 留在 conn_shard(状态机继续收包/ACK),挂到
        //   core_net.orphan_accepted[port];同端口新 listener 注册时全部收养(见 tcp_listen);
        //   超时无人认领才 RST+删(net_softirq 定期扫,保留 P1 的防对端永等语义)。
        {
            let now_us = crate::timer::get_current_time_us() as u64;
            let mut accept_queue = self.accept_queue.lock();
            if !accept_queue.is_empty() {
                let mut orphans = core_net.orphan_accepted.lock();
                let slot = orphans.entry(self.listen_endpoint.port).or_default();
                for conn in accept_queue.drain(..) {
                    log::info!(
                        "[TcpListener] port {} orphaning established conn {} (awaiting adoption)",
                        self.listen_endpoint.port,
                        conn.conn_id
                    );
                    slot.push((conn, now_us));
                    cleaned += 1;
                }
            }
        }
        let _ = local_mac; // RST 路径移至超时回收(core_net::reap_orphans)

        // ★ 所有队列锁已释放，安全 deallocate（可能触发堆锁）
        for conn in to_deallocate {
            conn.tx_buf.lock().deallocate();
            conn.rx_buf.lock().deallocate();
        }

        // ★ listener 关闭时刻与残留队列量:仅诊断用(iperf/netperf 每轮结束正常拆除即触发,
        //   "drained N"为被清理的待处理连接数,N=0 即干净关闭,非错误)。降为 debug 级免误报为错误。
        log::debug!(
            "[TcpListener] port {} closed, drained {} queued conns",
            self.listen_endpoint.port,
            cleaned
        );
    }

    /// ★ SYN 超时清理：检查 syn_queue 中超过 SYN_TIMEOUT_US 仍未完成握手的半连接
    /// 由 net_softirq 定期调用，防止半连接永久驻留
    /// ★ 方案E：先 drain 超时连接，释放队列锁后再 deallocate
    pub fn syn_timeout_check(&self, conn_shard: &ConnBucket, timer_wheel: &TimingWheel) {
        let now = crate::timer::get_current_time_us() as u64;
        let mut to_remove: alloc::vec::Vec<Arc<TcpConnection>> = alloc::vec::Vec::new();
        {
            let mut syn_queue = self.syn_queue.lock();
            let before = syn_queue.len();
            syn_queue.retain(|conn| {
                let core = conn.core.lock();
                if core.state == TcpFsmState::SynReceived {
                    let elapsed = now.saturating_sub(core.syn_created_us);
                    if elapsed > SYN_TIMEOUT_US {
                        drop(core);
                        log::info!(
                            "[TcpListener::syn_timeout_check] conn {} SYN timeout ({}ms), removing",
                            conn.conn_id,
                            elapsed / 1000
                        );
                        timer_wheel.cancel_all(conn.conn_id);
                        conn_shard.remove_by_id(conn.conn_id);
                        to_remove.push(conn.clone());
                        return false; // 移除
                    }
                }
                true // 保留
            });
            let removed = before - syn_queue.len();
            if removed > 0 {
                log::info!(
                    "[TcpListener::syn_timeout_check] port {} removed {} timed-out half-open connections",
                    self.listen_endpoint.port,
                    removed
                );
            }
        }
        // ★ 队列锁已释放，安全 deallocate
        for conn in to_remove {
            conn.tx_buf.lock().deallocate();
            conn.rx_buf.lock().deallocate();
        }
    }
}
