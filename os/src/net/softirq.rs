//! 软中断入口与 bottom-half 处理
//!
//! ★ Phase 1.1 重构：事件驱动替代纯轮询
//! 职责：net_softirq() 入口、设备收包、loopback 队列管理
//! 依赖：core_net, backend
//! 禁止：协议状态机逻辑

use crate::net::wire_util::{Ipv4Address, MacAddr};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ── [3.5] net inline flush 开关 ──
// 前因（之前实现）：tcp_connect/tcp_send 等在用户上下文【同步】调 net_softirq 跑完
//   egress→loopback→ingress（inline flush），因为协作式调度下 wake() 不保证 NetIrqTask 及时调度。
// 为什么改：3.5 给 wake 加了定向 Resched IPI（让被唤醒的 NetIrqTask 及时上 CPU），inline flush
//   的根因被消除 → SMP 下可由专属 NetIrqTask 异步处理，恢复"用户上下文薄"的分层。
// 后果（现在实现）：inline 与否由编译期 cfg 决定——单核恒 inline flush（无独立 NetIrqTask，必需）；
//   SMP 下 tcp_send 恒跳过 inline（纯异步，靠 push_event wake + 3.5 定向 IPI 驱动 per-core NetIrqTask），
//   tcp_connect/poll() 仍无条件 inline（net_softirq 内 softirq_active 互斥防并发）。
//   NET_INLINE_FLUSH/should_inline_flush 目前无任何调用点，仅保留备用，不构成运行期回退路径。
// 仅 SMP 编译（运行期开关 + 查询函数）。单核恒 inline flush，不需开关，故不引入 → 单核零新增。
#[cfg(feature = "smp")]
pub static NET_INLINE_FLUSH: AtomicBool = AtomicBool::new(false);

/// [3.5] 是否应在调用栈内同步 flush：SMP 看开关（默认 false=跳过，靠 per-core NetIrqTask）。
#[cfg(feature = "smp")]
#[inline]
pub fn should_inline_flush() -> bool {
    NET_INLINE_FLUSH.load(Ordering::Relaxed)
}

use crate::net::core_net::{CorePerCpuNet, NetEvt};
use crate::net::tcp::listener::TcpListener;
use crate::sync::mutex::SpinNoIrqLock;
use alloc::sync::Arc;

/// ★ [方案B] net_softirq per-core_net 互斥守卫(RAII)。仅 SMP 使用。
///   try_acquire: swap(true) 抢占式获取——成功(原值 false)返回 Some,失败(已被占)返回 None。
///   Drop 时 store(false) 释放。RAII 保证 net_softirq 任何出口都会释放,即使将来加入 early return。
///   语义:同一 core_net 同时只有一个上下文在 net_softirq 临界区内,杜绝跨上下文并发处理。
#[cfg(feature = "smp")]
struct SoftirqGuard<'a>(&'a CorePerCpuNet);
#[cfg(feature = "smp")]
impl<'a> SoftirqGuard<'a> {
    #[inline]
    fn try_acquire(core_net: &'a CorePerCpuNet) -> Option<Self> {
        if core_net.softirq_active.swap(true, Ordering::AcqRel) {
            None // 已有上下文在处理本 core_net
        } else {
            Some(SoftirqGuard(core_net))
        }
    }
}
#[cfg(feature = "smp")]
impl Drop for SoftirqGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.softirq_active.store(false, Ordering::Release);
    }
}

/// 软中断入口
pub fn net_softirq(
    core_net: &CorePerCpuNet,
    local_mac: MacAddr,
    local_ip: Ipv4Address,
    gateway_mac: MacAddr,
    port_table: &SpinNoIrqLock<alloc::collections::BTreeMap<u16, Arc<TcpListener>>>,
) -> bool {
    // ★ [方案B·跨核并发死锁根治] per-core_net 互斥:inline(connect/poll)与绑核 NetIrqTask 可并发
    //   【调用】本函数,但只有先到者真正处理,后到者立即返回(先到者会在 MAX_ROUNDS 内 drain 全部
    //   loopback/event,不丢活)。这把"同一 core_net 同时只有一个处理者"做成硬不变式,既消除竞态,
    //   又保留 inline 的活性驱动。单核无此并发,不引入(零开销)。
    #[cfg(feature = "smp")]
    let _softirq_guard = match SoftirqGuard::try_acquire(core_net) {
        Some(g) => g,
        None => {
            return false;
        }
    };

    // ★ 反压检测：每次调用 net_softirq 时复位【本核槽】，本轮处理中若有 rx_buf 满则置位
    //   ([#1] per-core：只复位自己的槽，不再清掉别核刚置的位)
    crate::net::core_net::clear_recv_backpressure(core_net.core_id);

    // ★ [busy-poll 修复] did_work：本轮是否真处理了任何网络工作。NetTask 据此决定
    //   yield（有活，全速排空）还是 ksleep（无活，让出 CPU 给 user-task）。
    let mut did_work = false;

    // 1. 处理入站帧（设备帧）—— 先采样队列长度判断是否有活
    if !core_net.rx_queue.lock().is_empty() {
        did_work = true;
    }
    core_net.process_rx_queue(local_ip, local_mac, gateway_mac, port_table);

    // 2. 处理定时器 —— process_timers 返回是否有定时器到期(传 local_mac 供 SynSent 重发 SYN 构帧)
    if core_net.process_timers(local_mac) {
        did_work = true;
    }

    // 2b. ★ SYN 超时清理：限频到 ~1s 一次（SYN 超时为 30s，无需每轮扫）。
    //   原实现每次 net_softirq 都 lock 全局 port_table 快照 listener，4 核忙轮询下
    //   把这把关中断自旋锁打成 per-iteration 热点。限频后基本消除该全局锁争用。
    {
        let now_us = crate::timer::get_current_time_us() as u64;
        let last = core_net.last_syn_check_us.load(Ordering::Acquire);
        if now_us.wrapping_sub(last) > 1_000_000 {
            core_net.last_syn_check_us.store(now_us, Ordering::Release);
            let listeners: alloc::vec::Vec<Arc<TcpListener>> = {
                let guard = port_table.lock();
                guard.values().cloned().collect()
            };
            for listener in &listeners {
                listener.syn_timeout_check(&core_net.conn_shard, &core_net.timer_wheel);
            }
            // ★[P1c] 超时未被收养的孤儿连接按 P1 语义 RST 回收(限频 ~1s,与 SYN 超时同拍)。
            core_net.reap_orphans(local_mac);
        }
    }

    // 3. 事件驱动 + loopback/egress 循环
    // ★ 连续发送模式：需要足够轮数处理 backlog
    const MAX_ROUNDS: usize = 64;
    for round in 0..MAX_ROUNDS {
        // 3a. 处理网络事件队列（有事件即算有活）
        if !core_net.event_queue.lock().is_empty() {
            did_work = true;
        }
        process_net_events(core_net);

        // 3b. 处理 loopback 帧（入站处理可能生成 egress → loopback）
        if !core_net.loopback_queue.lock().is_empty() {
            did_work = true;
        }
        core_net.process_loopback(local_ip, local_mac, gateway_mac, port_table);

        // ★ 反压检测：loopback 处理后若【本核】接收端 rx_buf 满，提前退出，
        //   让消费者（接收端任务）有机会被调度消费数据
        //   ([#1] per-core：只读自己的槽，不再被别核的反压误早退跳过本轮 egress)
        if crate::net::core_net::get_recv_backpressure(core_net.core_id) {
            log::info!("[SoftIRQ] round {}: receiver backpressure detected, exiting early to yield for reader", round);
            did_work = true;
            break;
        }

        // 3c. 处理待发送数据（egress 可能生成新的 loopback 帧）
        core_net.process_pending_egress(local_mac, local_ip, gateway_mac);

        // 3d. 如果 loopback 和事件队列都为空，退出
        let has_loopback = !core_net.loopback_queue.lock().is_empty();
        let has_events = !core_net.event_queue.lock().is_empty();
        if !has_loopback && !has_events {
            break;
        }
        if round > 0 && round % 8 == 0 {
            log::info!(
                "[SoftIRQ] core {} round {}: still processing (lb={}, evts={})",
                core_net.core_id,
                round,
                core_net.loopback_queue.lock().len(),
                core_net.event_queue.lock().len()
            );
        }
    }

    did_work
}

/// ★ Phase 1.1: 处理网络事件队列
/// 遍历所有待处理事件，按类型分发处理
pub fn process_net_events(core_net: &CorePerCpuNet) {
    let events = core_net.drain_events();
    for event in events {
        match event {
            NetEvt::Egress { conn_id } => {
                // 标记连接需要 egress 处理
                if let Some(conn) = core_net.conn_shard.get_by_id(conn_id) {
                    conn.egress_pending
                        .store(true, core::sync::atomic::Ordering::Release);
                }
            }
            NetEvt::PersistProbe { conn_id } => {
                // persist probe：标记 egress（1 字节探测包）
                if let Some(conn) = core_net.conn_shard.get_by_id(conn_id) {
                    conn.egress_pending
                        .store(true, core::sync::atomic::Ordering::Release);
                }
            }
            NetEvt::DelayedAck { conn_id } => {
                // 延迟 ACK：标记 egress
                if let Some(conn) = core_net.conn_shard.get_by_id(conn_id) {
                    conn.egress_pending
                        .store(true, core::sync::atomic::Ordering::Release);
                }
            }
        }
    }
}

/// 初始化 SoftIRQ
pub fn init_softirq() {
    log::info!("[SoftIRQ] Single-core mode: NetPollTimer compatible");
}

/// ★ SMP: per-core NetIrqTask — 只处理指定的 CorePerCpuNet。
///
/// 调度策略（busy-poll 修复核心）：
///   - conn_shard 与 udp_shard 都空 → `suspend_now()` 深睡（零唤醒，靠 push_event 在
///     第一条连接到来时唤醒）。
///   - 有连接但本轮 net_softirq 真处理了活（did_work=true）→ `yield_now()`，高负载下
///     全速排空 backlog，吞吐不受影响。
///   - 有连接但本轮无活（did_work=false，典型：残留 TimeWait/CloseWait 连接在等定时器）
///     → `ksleep(1ms)` 让出 CPU 给 user-task，并在 1ms 后醒来轮询本核网络定时器。
///
/// 旧实现无论是否有活都 `yield_now()`，而 YieldOnce 会立即自唤醒 → 只要 conn_shard>0
/// 就 4 核 100% busy-yield，把 user-task（如 iperf3 server）饿死，导致 server busy/flaky。
#[cfg(feature = "smp")]
pub async fn net_softirq_task_per_core(
    core_id: usize,
    backend: alloc::sync::Arc<crate::net::backend::net_impl::NetBackendImpl>,
) {
    use crate::utils::async_utils::{get_waker, suspend_now};
    use core::time::Duration;

    let local_mac = backend.local_mac;
    let local_ip = backend.local_ip;
    let core_net = &backend.core_nets[core_id];
    // 每核网络任务只允许“最近一次”兜底 timer 唤醒自己。外部事件提前唤醒
    // 后，下一轮推进代数，使旧 timer 到期时静默丢弃而非复制出永久唤醒链。
    let timer_generation = Arc::new(AtomicU64::new(0));

    log::info!("[NetTask] per-core NetIrqTask started on core {}", core_id);

    loop {
        let timer_gen = timer_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        assert!(timer_gen != 0, "network timer generation wrapped");
        // 注册【外部事件唤醒器】。必须在处理【之前】注册：处理期间到来的外部 push_event.wake()
        //   才不会丢(落到 waker / pending 标志，register 的 pending 补偿下一轮兜底)。
        // 关键不变式：net_softirq 调用栈【内部】一律走 enqueue_event / push_loopback(均【不】wake)，
        //   故本任务【绝不自唤醒】——这是事件驱动模型不退化成忙轮询的根本前提。
        let waker = get_waker().await;
        core_net.net_task_waker.register_latest(&waker);

        let conn_n = core_net.conn_shard.len();
        let udp_n = core_net.udp_conn_shard.lock().len();

        // 完全没有连接 → 深睡，靠首条连接的 push_event(外部) 唤醒。
        // net_outbound: 出站 bring-up(boot/retry ARP 出队、入站 ARP 回复处理)发生在「尚无连接」时,
        //   故深度休眠还须额外检查 tx_queue/rx_queue 非空——否则首个 hart 排队的 boot ARP 永远不会
        //   被 TX-tail 排空(task 在到达 drain 前就 suspend+continue)。锁逐个取放,不同时持两把叶子锁。
        #[cfg(not(feature = "net_outbound"))]
        if conn_n == 0 && udp_n == 0 {
            suspend_now().await;
            continue;
        }
        #[cfg(feature = "net_outbound")]
        {
            let tx_empty = core_net.tx_queue.lock().is_empty();
            let rx_empty = core_net.rx_queue.lock().is_empty();
            if conn_n == 0 && udp_n == 0 && tx_empty && rx_empty {
                suspend_now().await;
                continue;
            }
        }

        let gateway_mac = backend
            .arp_cache
            .lookup(backend.gateway_ip)
            .unwrap_or(crate::net::wire_util::MacAddr::BROADCAST);

        let _did_work = net_softirq(
            core_net,
            local_mac,
            local_ip,
            gateway_mac,
            &backend.port_table,
        );

        // net_outbound + smp: ARP 重试驱动仅在 core 0 执行(ARP 缓存/pump 全局),
        // 避免 N 个 per-core task 各自重复 blast 网关请求(ARP-storm)。到期的 re-ARP 帧
        // 推入 core_nets[0].tx_queue,由本 task 的 TX-tail 排空。锁序:pending(LEAF)→ tx_queue(LEAF)。
        #[cfg(feature = "net_outbound")]
        if core_id == 0 {
            let now = crate::timer::get_current_time_us() as u64;
            for (_ip, req) in backend.arp_cache.needs_retry(now, local_mac, local_ip) {
                core_net.tx_queue.lock().push(req); // core_net == &backend.core_nets[0]
            }
        }

        // net_outbound: 在 task 尾部排空本 core 的 tx_queue 到真实网卡。
        // 只有 task 持有 backend(→ backend.device / backend.core_nets[core_id]),故 TX-drain
        // 放这里而非 net_softirq(后者无 device/backend 句柄)。device 是 LEAF:drain 内部先释放
        // tx_queue 再碰 device,core 间仅在 device 上短暂竞争,无嵌套。
        #[cfg(feature = "net_outbound")]
        {
            let mut dg = backend.device.lock();
            if let Some(dev) = dg.as_deref_mut() {
                core_net.drain_tx_to_device(dev); // core_net == &backend.core_nets[core_id]
            }
        }

        // ★[架构修复·根治 iperf loopback-TCP 死结] 真·事件/定时器驱动，彻底取消忙轮询(yield_now)
        //   与固定节拍(ksleep)。本轮处理(net_softirq 内部把 loopback/事件在 MAX_ROUNDS 内 drain)完后，
        //   【真挂起】(suspend_now)，仅由两类源唤醒：
        //     ① 外部事件——tcp_send/tcp_recv 窗口恢复/tcp_connect/tcp_shutdown 的 net_task_waker.wake()；
        //     ② 定时兜底——下面 arm 的一次性 waker-timer 到期(覆盖网络定时器到期、积压续传、反压退避)。
        //   二者先到先唤醒 → 既是低延迟事件驱动，又有定时下界保证，且【挂起期不在运行队列】→ 不再
        //   每节拍 kick_idle_core → IPI 风暴消失；本核 run_until_idle 转去跑 iperf → 反压解除、死结解体。
        //
        //   定时兜底时长 cap_us：
        //     · 有积压(MAX_ROUNDS budget 截断仍有 loopback/event) → 200us：让出一拍给同核用户任务后回来续传；
        //     · 反压(接收端 rx_buf 满) → 1ms：把核让给 reader 排空、重开窗口；
        //     · 否则 → 挂起到最近网络定时器 deadline(无则 50ms)，clamp [200us, 50ms]。
        let has_backlog =
            !core_net.loopback_queue.lock().is_empty() || !core_net.event_queue.lock().is_empty();
        let backpressure = crate::net::core_net::get_recv_backpressure(core_net.core_id);
        let cap_us: u64 = if has_backlog {
            200
        } else if backpressure {
            1_000
        } else {
            core_net
                .timer_wheel
                .next_expiry_after_us()
                .unwrap_or(50_000)
                .clamp(200, 50_000)
        };

        // arm 一次性定时唤醒后真挂起；外部事件与该 timer 二者先到先唤醒。
        let deadline = crate::timer::get_current_time_duration() + Duration::from_micros(cap_us);
        crate::timer::timer::TIMER_MANAGER.add_timer(
            crate::timer::timer::Timer::new_guarded_waker_timer(
                deadline,
                waker,
                Arc::clone(&timer_generation),
                timer_gen,
            ),
        );
        suspend_now().await;
    }
}

/// ★ SMP + net_outbound: 单一 pinned RX-pump 任务(绑 core 0)。
///
/// 它独占真实网卡的 receive(): 有界预算内收帧,copy 出帧后立刻 recycle(遇 Err break,
/// 避免空环热循环 / recycle 失败泄漏),按 demux_home_core(frame, N) 把帧塞进 home core 的
/// rx_queue。device 是 LEAF:在【释放 device 之后】才唤醒 home core 的 NetIrqTask(waker +
/// 定向 Resched IPI)。绝不在持有 device 时拿 rx_queue/core/rx_buf。
#[cfg(all(feature = "smp", feature = "net_outbound"))]
pub async fn net_rx_pump_task(
    backend: alloc::sync::Arc<crate::net::backend::net_impl::NetBackendImpl>,
) {
    use crate::net::core_net::demux_home_core;
    use core::time::Duration;

    const MAX_RX: usize = 64;
    let num_cores = backend.core_nets.len();
    // This task lives for the lifetime of the network backend.  Allocate its
    // per-core wake bitmap once instead of allocating and freeing it on every
    // empty device poll.
    let mut woke = alloc::vec![false; num_cores];

    log::info!(
        "[NetTask] pinned RX-pump task started (core 0), num_cores={}",
        num_cores
    );

    loop {
        woke.fill(false);
        let mut received = 0usize;

        // 持有 device 仅做 receive/recycle/demux/push(rx_queue 是 LEAF,可在 device 内短拿短放)
        {
            let mut dg = backend.device.lock();
            if let Some(dev) = dg.as_deref_mut() {
                for _ in 0..MAX_RX {
                    match dev.receive() {
                        Ok(buf) => {
                            received += 1;
                            let frame = buf.packet().to_vec();
                            if dev.recycle_rx_buffer(buf).is_err() {
                                log::warn!(
                                    "[net_rx_pump] recycle_rx_buffer failed; RX ring slot lost"
                                );
                                // 帧已 copy 出,先分发再 break,避免丢这一帧
                                let home = demux_home_core(&frame, num_cores);
                                backend.core_nets[home].rx_queue.lock().push(frame);
                                if home < woke.len() {
                                    woke[home] = true;
                                }
                                break;
                            }
                            let home = demux_home_core(&frame, num_cores);
                            backend.core_nets[home].rx_queue.lock().push(frame);
                            if home < woke.len() {
                                woke[home] = true;
                            }
                        }
                        Err(_) => break, // Err(Again) == 空环
                    }
                }
            }
        } // device 在此释放(LEAF)→ 唤醒/IPI 不在持有 device 时进行

        // 唤醒每个收到帧的 home core 的 NetIrqTask + 定向 Resched IPI
        for home in 0..num_cores {
            if woke[home] {
                backend.core_nets[home].net_task_waker.wake();
                crate::smp::ipi::send_ipi(home, crate::smp::ipi::IpiKind::Resched, 0, 0);
            }
        }

        // `yield_now()` immediately self-wakes.  Using it after an empty
        // receive turns the RX pump into a permanent runnable task and burns
        // one hart even when the guest has no network traffic.  Only retain
        // the yield fast path when the entire bounded budget was consumed,
        // which is evidence that more packets may already be queued.  Once
        // the ring has been drained, use a real timer-backed sleep.  A 1 ms
        // idle interval still permits up to 64 packets per wake (well above
        // the contest network rate) without busy-polling.
        if received == MAX_RX {
            crate::utils::yield_now().await;
        } else {
            crate::timer::timed_task::ksleep(Duration::from_millis(1)).await;
        }
    }
}
