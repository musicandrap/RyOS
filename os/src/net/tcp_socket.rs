//! RyOS TCP Socket — 替代 tcp_smol::TcpSocket
//!
//! ★ Phase 1.5: 提取 net_retry() 统一 poll→try→register→suspend 循环

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use core::time::Duration;

use crate::net::wire_util::{IpAddress, IpEndpoint, IpListenEndpoint};
use alloc::sync::Arc;

use crate::net::addr::ZERO_IPV4_ENDPOINT;
use crate::net::socket::PollState;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::sys_error::SysError;
use crate::task::current_task;
use crate::timer::ffi::TimeSpec;
use crate::utils::{get_waker, suspend_now, yield_now};

/// ★ 方案A：发送端周期性 yield 计数器
/// 防止单核协作式调度下发送端饥饿接收端导致死锁
static SEND_YIELD_COUNTER: AtomicU32 = AtomicU32::new(0);

/// TCP Socket 状态
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SocketState {
    Closed = 0,
    Busy = 1,
    Connecting = 2,
    Connected = 3,
    Listening = 4,
}

impl From<u8> for SocketState {
    fn from(value: u8) -> Self {
        match value {
            0 => SocketState::Closed,
            1 => SocketState::Busy,
            2 => SocketState::Connecting,
            3 => SocketState::Connected,
            4 => SocketState::Listening,
            _ => SocketState::Closed,
        }
    }
}

/// ★ Phase 1.5: Waker 类型，用于 net_retry()
#[derive(Debug, Clone, Copy, PartialEq)]
enum WakerType {
    Read,
    Write,
    Accept,
}

impl core::fmt::Display for WakerType {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            WakerType::Read => write!(f, "Read"),
            WakerType::Write => write!(f, "Write"),
            WakerType::Accept => write!(f, "Accept"),
        }
    }
}

/// ★ Phase 1.5: 统一的网络重试辅助函数
/// 封装 try → poll → re-check → register_waker → suspend 循环
/// F 返回 Ok(T) 表示成功，Err(EAGAIN) 需要重试
async fn net_retry<F, T>(
    handle: u64,
    waker_type: WakerType,
    nonblock: bool,
    mut op: F,
) -> Result<T, SysError>
where
    F: FnMut() -> Result<T, SysError>,
{
    let mut retry_count = 0u32;
    /// ★[B3] park 上限：前 PARK_FAST_ROUNDS 轮 100ms（丢唤醒都在毫秒级窗口内发作，这段要密），
    ///   之后降到 1s（真正空闲的长连接不该被拖成 10Hz 忙唤醒；此时仍然【有上限】，不会退化成永久 park）。
    const PARK_BUDGET_FAST: Duration = Duration::from_millis(100);
    const PARK_BUDGET_SLOW: Duration = Duration::from_millis(1000);
    const PARK_FAST_ROUNDS: u32 = 8;
    /// 连续超时到这个次数才打一条现场 warn!（8×100ms 之内不吭声；正常路径零输出）
    const PARK_TIMEOUT_WARN_STREAK: u32 = 5;
    /// 同一等待点重试到这个次数才打一条现场 warn!
    const RETRY_WARN_THRESHOLD: u32 = 3;
    /// 连续「park 到点自醒」的次数；被 socket 事件正常唤醒即清零。
    let mut timeout_streak = 0u32;
    loop {
        log::info!(
            "[net_retry] handle={} {:?} calling op(), retry_count={}",
            handle,
            waker_type,
            retry_count
        );
        let op_result = op();
        match op_result {
            Ok(result) => {
                if retry_count > 0 {
                    log::info!(
                        "[net_retry] handle={} {:?} succeeded after {} retries",
                        handle,
                        waker_type,
                        retry_count
                    );
                }
                return Ok(result);
            }
            Err(SysError::EAGAIN) => {
                if nonblock {
                    return Err(SysError::EAGAIN);
                }
                retry_count += 1;
                if retry_count <= 3 || retry_count % 10 == 0 {
                    log::info!(
                        "[net_retry] handle={} {:?} EAGAIN, retry #{}",
                        handle,
                        waker_type,
                        retry_count
                    );
                }
                let backend = crate::net::get_backend();
                // ★ 单核：osr 原始逻辑——EAGAIN 后先 poll 驱动网络栈，再立即 re-check（字节不变）。
                #[cfg(not(feature = "smp"))]
                {
                    backend.poll();
                    match op() {
                        Ok(result) => {
                            log::info!(
                                "[net_retry] handle={} {:?} re-check OK after poll",
                                handle,
                                waker_type
                            );
                            return Ok(result);
                        }
                        Err(e) if e != SysError::EAGAIN => {
                            return Err(e);
                        }
                        _ => {} // still EAGAIN
                    }
                }
                // ★ SMP：唤醒 per-core NetIrqTask 异步处理网络栈（不嵌套锁）。
                #[cfg(feature = "smp")]
                {
                    backend.wake_conn_net_task(handle);
                    // ★[#3 修复] SMP 的 tcp_send/tcp_poll 用 try_lock，【瞬时锁争用】(对端 NetIrqTask 正持
                    //   conn.core/tx_buf)也返回 EAGAIN，与"缓冲区满"同码不同因。唤醒 NetIrqTask 后先 re-check：
                    //   若争用已消解则直接成功返回、不挂起(对齐单核 poll+recheck)。
                    match op() {
                        Ok(result) => return Ok(result),
                        Err(e) if e != SysError::EAGAIN => return Err(e),
                        _ => {}
                    }
                }
                // 仍 EAGAIN：register waker
                if current_task().map_or(false, |task| task.exit_requested()) {
                    return Err(SysError::EINTR);
                }
                let waker = get_waker().await;
                match waker_type {
                    WakerType::Read => backend.register_read_waker(handle, &waker),
                    WakerType::Write => backend.register_write_waker(handle, &waker),
                    WakerType::Accept => backend.register_accept_waker(handle, &waker),
                }
                // ★[#3 修复·关键] register-then-recheck：register 与 wake 之间存在丢唤醒窗口——若在 register
                //   之前 NetIrqTask 已满足条件并 wake(彼时 waker 尚未注册，唤醒丢失)，挂起后 write_waker 仅由
                //   snd_una 前进等事件触发，而"瞬时争用 + 空 tx_buf"永无这类事件 → 请求永久发不出、server
                //   少收。注册后再 check 一次：已就绪则不挂起，把瞬时争用从"依赖 waker"里解耦，杜绝永久挂死。
                #[cfg(feature = "smp")]
                match op() {
                    Ok(result) => return Ok(result),
                    Err(e) if e != SysError::EAGAIN => return Err(e),
                    _ => {}
                }
                // 重试现场只在显式 DIAG 构建采集；生产路径不做额外 poll。
                #[cfg(feature = "diag")]
                if retry_count == RETRY_WARN_THRESHOLD || retry_count % 64 == 0 {
                    let poll = crate::net::get_backend().tcp_poll(handle);
                    log::debug!(
"[net_retry·PROBE] handle={} {} retry={} last_op=EAGAIN poll(r={},w={},hup={}) \
                         ready_but_eagain(=try_lock争用)={} timeout_streak={}",
                        handle, waker_type, retry_count,
                        poll.readable, poll.writable, poll.hangup,
                        match waker_type {
                            WakerType::Read => poll.readable,
                            WakerType::Write | WakerType::Accept => poll.writable,
                        },
                        timeout_streak,
                    );
                }
                log::info!(
                    "[net_retry] handle={} {:?} suspending after retry #{}",
                    handle,
                    waker_type,
                    retry_count
                );
                // ★[B3·有上限 park] 原来是裸 `suspend_now()`：一旦唤醒事件在 register 之前就被消费掉
                //   (tcp_socket.rs:139-147 注释描述的窗口，补丁只覆盖了 try_lock 成功那一侧)，
                //   就再没有任何事件能唤醒它 = 永久 pending。这里给 park 加一个到期必醒的上限：
                //   到点后必定回到循环顶部重跑 op() 并检查 pending 信号，然后再挂回去。
                //   用 `new_guarded_waker_timer` 而非 `TimedTaskFut`：前者带代数校验，被 socket 正常唤醒后
                //   把 generation 推一格，遗留在定时器堆里的旧 timer 到期只会被弹出、【不会】再 wake 一次
                //   ——否则每挂起一次就留一个必响的杂散唤醒，繁忙连接下会累出唤醒风暴。
                let budget = if timeout_streak < PARK_FAST_ROUNDS {
                    PARK_BUDGET_FAST
                } else {
                    PARK_BUDGET_SLOW
                };
                let park_gen = Arc::new(AtomicU64::new(0));
                let deadline = crate::timer::get_current_time_duration() + budget;
                crate::timer::timer::TIMER_MANAGER.add_timer(
                    crate::timer::timer::Timer::new_guarded_waker_timer(
                        deadline,
                        waker.clone(),
                        Arc::clone(&park_gen),
                        0,
                    ),
                );
                suspend_now().await;
                // 推进代数：本轮 timer 无论是否已经触发，此后都失效（到期即被弹出丢弃）。
                park_gen.store(1, Ordering::Release);
                let timed_out = crate::timer::get_current_time_duration() >= deadline;
                timeout_streak = if timed_out { timeout_streak + 1 } else { 0 };
                // 连续超时现场只在显式 DIAG 构建采集。
                #[cfg(feature = "diag")]
                if timed_out && timeout_streak == PARK_TIMEOUT_WARN_STREAK {
                    let poll = crate::net::get_backend().tcp_poll(handle);
                    log::debug!(
                        "[net_retry·PROBE·TIMEOUT] handle={} {} 连续 {} 次 park 超时(budget={}ms) \
                         retry={} poll(r={},w={},hup={}) — 疑似唤醒事件在 register 前已被消费",
                        handle,
                        waker_type,
                        timeout_streak,
                        budget.as_millis(),
                        retry_count,
                        poll.readable,
                        poll.writable,
                        poll.hangup,
                    );
                }
                log::info!(
                    "[net_retry] handle={} {:?} resumed after retry #{}",
                    handle,
                    waker_type,
                    retry_count
                );
                // ★ 醒来后检查信号
                if let Some(task) = current_task() {
                    if task.exit_requested() {
                        return Err(SysError::EINTR);
                    }
                    let has_actionable_signal = {
                        let mgr = task.sig_manager.lock();
                        mgr.has_actionable_pending(mgr.blocked_sigs)
                    };
                    if has_actionable_signal {
                        log::info!(
                            "[net_retry] handle={} {:?} interrupted by signal, returning EINTR",
                            handle,
                            waker_type
                        );
                        return Err(SysError::EINTR);
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
}

// ★[简化·P0] cooperative_spin_send/recv(零调用死代码)已删。

/// RyOS TCP Socket — 委托 NetBackend
pub struct TcpSock {
    /// socket 状态
    state: AtomicU8,
    /// NetBackend handle
    handle: SpinNoIrqLock<Option<u64>>,
    /// 本地端点
    local_endpoint: SpinNoIrqLock<Option<IpEndpoint>>,
    /// 远端端点
    remote_endpoint: SpinNoIrqLock<Option<IpEndpoint>>,
    /// 非阻塞标志
    nonblock_flag: AtomicBool,
    /// shutdown 标志
    shutdown_flag: SpinNoIrqLock<u8>,
    /// 地址复用标志
    reuse_addr_flag: AtomicBool,
    /// 超时
    pub timeout: SpinNoIrqLock<Option<TimeSpec>>,
    /// ★ 是否为 loopback 连接（127.0.0.1 或 src==dst）
    is_loopback: AtomicBool,
    /// keepalive 选项
    keepalive: SpinNoIrqLock<Option<Duration>>,
    /// nagle 禁用标志（NODELAY）
    nodelay: AtomicBool,
}

impl TcpSock {
    /// 创建未连接的 TCP socket
    pub fn new_v4_without_handle() -> Self {
        log::info!("[ctcp::new_v4_without_handle] ENTER");
        Self {
            state: AtomicU8::new(SocketState::Closed as u8),
            handle: SpinNoIrqLock::new(None),
            local_endpoint: SpinNoIrqLock::new(Some(ZERO_IPV4_ENDPOINT)),
            remote_endpoint: SpinNoIrqLock::new(Some(ZERO_IPV4_ENDPOINT)),
            nonblock_flag: AtomicBool::new(false),
            shutdown_flag: SpinNoIrqLock::new(0),
            reuse_addr_flag: AtomicBool::new(false),
            timeout: SpinNoIrqLock::new(None),
            is_loopback: AtomicBool::new(false),
            keepalive: SpinNoIrqLock::new(None),
            nodelay: AtomicBool::new(false),
        }
    }

    /// 创建已连接的 TCP socket（accept 返回）
    pub fn new_v4_connected(handle: u64, local: IpEndpoint, remote: IpEndpoint) -> Self {
        log::info!("[ctcp::new_v4_connected] ENTER handle={}", handle);
        // ★[IPv6] v4/v6 通用回环判定:目的为回环地址,或源==目的(::1↔::1 亦成立)。
        let is_lb = remote.addr.is_loopback() || local.addr == remote.addr;
        Self {
            state: AtomicU8::new(SocketState::Connected as u8),
            handle: SpinNoIrqLock::new(Some(handle)),
            local_endpoint: SpinNoIrqLock::new(Some(local)),
            remote_endpoint: SpinNoIrqLock::new(Some(remote)),
            nonblock_flag: AtomicBool::new(false),
            shutdown_flag: SpinNoIrqLock::new(0),
            reuse_addr_flag: AtomicBool::new(false),
            timeout: SpinNoIrqLock::new(None),
            is_loopback: AtomicBool::new(is_lb),
            keepalive: SpinNoIrqLock::new(None),
            nodelay: AtomicBool::new(false),
        }
    }

    /// 设置 keepalive（存储在本地，backend 暂不支持）
    pub fn set_keepalive(&self, expire: Option<Duration>) {
        *self.keepalive.lock() = expire;
    }

    /// 获取 keepalive（返回本地存储的值）
    pub fn get_keepalive(&self) -> Option<Duration> {
        *self.keepalive.lock()
    }

    /// 设置 NODELAY（禁用 Nagle 算法）
    pub fn set_nodelay(&self, enabled: bool) {
        self.nodelay.store(enabled, Ordering::Release);
    }

    /// 获取 NODELAY 状态
    pub fn get_nodelay(&self) -> bool {
        self.nodelay.load(Ordering::Acquire)
    }

    /// 获取或分配 handle
    fn get_or_alloc_handle(&self) -> Result<u64, SysError> {
        let mut h = self.handle.lock();
        if let Some(handle) = *h {
            return Ok(handle);
        }
        let handle = crate::net::get_backend().tcp_socket()?;
        *h = Some(handle);
        Ok(handle)
    }

    /// 获取 socket 状态
    pub fn state(&self) -> SocketState {
        self.state.load(Ordering::SeqCst).into()
    }

    /// 设置 socket 状态
    pub fn set_state(&self, state: u8) {
        self.state.store(state, Ordering::SeqCst);
    }

    /// 获取 handle
    pub fn handle(&self) -> Option<u64> {
        *self.handle.lock()
    }

    /// ★ 是否为 loopback 连接
    pub fn is_loopback(&self) -> bool {
        self.is_loopback.load(Ordering::Acquire)
    }

    /// ★ 设置 loopback 标志（connect 成功后由 syscall 层调用）
    pub fn set_loopback(&self, flag: bool) {
        self.is_loopback.store(flag, Ordering::Release);
    }

    /// 设置 handle
    pub fn set_handle(&self, handle: u64) {
        *self.handle.lock() = Some(handle);
    }

    /// 获取本地端点
    pub fn local_endpoint(&self) -> Option<IpEndpoint> {
        *self.local_endpoint.lock()
    }

    /// 设置本地端点
    pub fn set_local_endpoint(&self, ep: IpEndpoint) {
        *self.local_endpoint.lock() = Some(ep);
    }

    /// 设置本地端点（仅修改端口）
    pub fn set_local_endpoint_with_port(&self, port: u16) {
        let inner = self
            .local_endpoint
            .lock()
            .clone()
            .unwrap_or(ZERO_IPV4_ENDPOINT);
        let addr = inner.addr;
        *self.local_endpoint.lock() = Some(IpEndpoint::new(addr, port));
    }

    /// 获取远端端点
    pub fn remote_endpoint(&self) -> Option<IpEndpoint> {
        *self.remote_endpoint.lock()
    }

    /// 设置远端端点
    pub fn set_remote_endpoint(&self, ep: IpEndpoint) {
        *self.remote_endpoint.lock() = Some(ep);
    }

    /// 设置非阻塞
    pub fn set_nonblock(&self, nonblock: bool) {
        self.nonblock_flag.store(nonblock, Ordering::SeqCst);
    }

    /// 设置非阻塞（Sock 枚举调用）
    pub fn set_nonblocking(&self) {
        self.nonblock_flag.store(true, Ordering::SeqCst);
    }

    /// 获取非阻塞标志
    pub fn nonblock(&self) -> bool {
        self.nonblock_flag.load(Ordering::SeqCst)
    }

    /// 获取 shutdown 标志
    pub fn get_shutdown(&self) -> u8 {
        *self.shutdown_flag.lock()
    }

    /// 设置 shutdown 标志
    pub fn set_shutdown(&self, flag: u8) {
        *self.shutdown_flag.lock() = flag;
    }

    /// 获取地址复用标志
    pub fn get_reuse_addr(&self) -> bool {
        self.reuse_addr_flag.load(Ordering::Acquire)
    }

    /// 设置地址复用标志
    pub fn set_reuse_addr(&self, reuse_flag: bool) {
        self.reuse_addr_flag.store(reuse_flag, Ordering::Release);
    }

    /// 获取超时
    pub fn get_timeout(&self) -> Option<TimeSpec> {
        *self.timeout.lock()
    }

    /// 设置超时
    pub fn set_timeout(&self, timeout: Option<TimeSpec>) {
        *self.timeout.lock() = timeout;
    }

    /// 获取本地地址
    pub fn local_addr(&self) -> Result<IpEndpoint, SysError> {
        self.local_endpoint.lock().ok_or(SysError::ENOTCONN)
    }

    /// 获取远端地址
    pub fn peer_addr(&self) -> Result<IpEndpoint, SysError> {
        self.remote_endpoint.lock().ok_or(SysError::ENOTCONN)
    }

    /// 绑定到本地地址
    pub fn bind(&self, ep: IpEndpoint) -> Result<(), SysError> {
        log::info!("[ctcp::bind] ENTER ep={}:{}", ep.addr, ep.port);
        let handle = self.get_or_alloc_handle()?;
        match crate::net::get_backend().tcp_bind(handle, ep) {
            Ok(()) => {
                // ★ 从 Backend 的 socket_api 读取 bind 后的实际端口（alloc_port 可能已修改）
                let actual_ep = crate::net::get_backend()
                    .tcp_local_addr(handle)
                    .unwrap_or(ep);
                *self.local_endpoint.lock() = Some(actual_ep);
                self.state.store(SocketState::Busy as u8, Ordering::Release);
                Ok(())
            }
            Err(SysError::EADDRINUSE) if self.reuse_addr_flag.load(Ordering::Acquire) => {
                // ★ SO_REUSEADDR: 允许重用端口
                crate::net::get_backend().tcp_bind_reuse(handle, ep)?;
                let actual_ep = crate::net::get_backend()
                    .tcp_local_addr(handle)
                    .unwrap_or(ep);
                *self.local_endpoint.lock() = Some(actual_ep);
                self.state.store(SocketState::Busy as u8, Ordering::Release);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 开始监听
    pub fn listen(&self) -> Result<(), SysError> {
        log::info!("[ctcp::listen] ENTER");
        let handle = self.handle.lock().ok_or(SysError::EBADF)?;
        crate::net::get_backend().tcp_listen(handle)?;
        self.state
            .store(SocketState::Listening as u8, Ordering::Release);
        Ok(())
    }

    /// 主动连接
    /// ★ Phase 1.5: 使用 net_retry 统一循环
    pub async fn connect(&self, addr: IpEndpoint) -> Result<(), SysError> {
        log::info!("[ctcp::connect] ENTER addr={}:{}", addr.addr, addr.port);
        crate::utils::yield_now().await;

        // A nonblocking connect owns the socket after the first SYN has been
        // published.  Re-entering connect(2) must inspect that same attempt;
        // creating another TcpConnection for the same handle/local port
        // replaces the live four-tuple in conn_shard and deterministically
        // loses concurrent short connections (ApacheBench exposed this).
        let previous_state = loop {
            let current = SocketState::from(self.state.load(Ordering::Acquire));
            match current {
                SocketState::Connected => return Err(SysError::EISCONN),
                SocketState::Connecting => {
                    let handle = self.handle.lock().ok_or(SysError::EALREADY)?;
                    let poll = crate::net::get_backend().tcp_poll(handle);
                    if poll.hangup {
                        self.state
                            .store(SocketState::Closed as u8, Ordering::Release);
                        return Err(SysError::ECONNREFUSED);
                    }
                    if poll.writable {
                        self.state
                            .store(SocketState::Connected as u8, Ordering::Release);
                        return Err(SysError::EISCONN);
                    }
                    return Err(SysError::EALREADY);
                }
                SocketState::Listening => return Err(SysError::EINVAL),
                SocketState::Closed | SocketState::Busy => {
                    if self
                        .state
                        .compare_exchange(
                            current as u8,
                            SocketState::Connecting as u8,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        break current;
                    }
                }
            }
        };
        let handle = self.get_or_alloc_handle().map_err(|e| {
            log::info!("[TcpSock::connect] get_or_alloc_handle FAILED: {:?}", e);
            self.state.store(previous_state as u8, Ordering::Release);
            e
        })?;
        log::info!("[TcpSock::connect] handle={}, calling tcp_connect", handle);

        let result = crate::net::get_backend().tcp_connect(handle, addr);
        if let Err(e) = &result {
            log::info!("[TcpSock::connect] tcp_connect FAILED: {:?}", e);
        }
        if let Err(error) = result {
            self.state.store(previous_state as u8, Ordering::Release);
            return Err(error);
        }

        // 同步 Backend 分配的实际本地端口
        if let Ok(actual_ep) = crate::net::get_backend().tcp_local_addr(handle) {
            *self.local_endpoint.lock() = Some(actual_ep);
        }
        log::info!("[TcpSock::connect] tcp_connect OK, waiting for established");
        *self.remote_endpoint.lock() = Some(addr);
        // 等待连接建立 — 使用 net_retry 统一循环
        let h = handle;
        let nb = self.nonblock_flag.load(Ordering::Acquire);
        let established = net_retry(h, WakerType::Write, nb, || {
            let poll = crate::net::get_backend().tcp_poll(h);
            if poll.writable {
                return Ok(());
            }
            if poll.hangup {
                return Err(SysError::ECONNREFUSED);
            }
            Err(SysError::EAGAIN)
        })
        .await;
        if let Err(error) = established {
            if error != SysError::EAGAIN {
                self.state
                    .store(SocketState::Closed as u8, Ordering::Release);
            }
            return Err(error);
        }

        // ★ 连接成功后设置 is_loopback 标志
        let local = self.local_endpoint.lock();
        let remote = self.remote_endpoint.lock();
        if let (Some(l), Some(r)) = (local.as_ref(), remote.as_ref()) {
            // ★[IPv6] v4/v6 通用回环判定。
            let is_lb = r.addr.is_loopback() || l.addr == r.addr;
            self.is_loopback.store(is_lb, Ordering::Release);
        }

        self.state
            .store(SocketState::Connected as u8, Ordering::Release);
        #[cfg(feature = "cagentdiag")]
        if addr.port == 8080 {
            crate::diag::cagent::port_8080_connected();
        }
        Ok(())
    }

    /// 接受连接
    /// ★ Phase 1.5: 使用 net_retry 统一循环
    pub async fn accecpt(&self) -> Result<TcpSock, SysError> {
        log::info!("[ctcp::accept] ENTER");
        let handle = self.handle.lock().ok_or(SysError::EBADF)?;
        let h = handle;
        let nb = self.nonblock_flag.load(Ordering::Acquire);
        log::info!("[TcpSock::accept] handle={} nonblock={}", h, nb);

        let new_handle = net_retry(h, WakerType::Accept, nb, || {
            crate::net::get_backend().tcp_accept(h)
        })
        .await?;

        let local = crate::net::get_backend().tcp_local_addr(new_handle)?;
        let remote = crate::net::get_backend().tcp_peer_addr(new_handle)?;
        log::info!(
            "[TcpSock::accept] new handle={} local={}:{} remote={}:{}",
            new_handle,
            local.addr,
            local.port,
            remote.addr,
            remote.port
        );
        #[cfg(feature = "cagentdiag")]
        if local.port == 8080 {
            crate::diag::cagent::port_8080_accepted();
        }
        Ok(TcpSock::new_v4_connected(new_handle, local, remote))
    }

    /// 发送数据
    /// ★ Phase 1.5: 使用 net_retry 统一循环
    pub async fn send(
        &self,
        data: &[u8],
        _remote_addr: Option<IpEndpoint>,
    ) -> Result<usize, SysError> {
        let handle = self.handle.lock().ok_or(SysError::ENOTCONN)?;
        let h = handle;
        let nb = self.nonblock_flag.load(Ordering::Acquire);
        log::info!(
            "[TcpSock::send] handle={} len={} nonblock={}",
            h,
            data.len(),
            nb
        );

        let result = net_retry(h, WakerType::Write, nb, || {
            crate::net::get_backend().tcp_send(h, data)
        })
        .await;

        match &result {
            Ok(n) => log::info!("[TcpSock::send] handle={} sent {} bytes", h, n),
            Err(e) => log::info!("[TcpSock::send] handle={} error: {:?}", h, e),
        }
        #[cfg(feature = "cagentdiag")]
        if let Ok(n) = result.as_ref() {
            let local_port = self.local_endpoint.lock().map(|endpoint| endpoint.port);
            let remote_port = self.remote_endpoint.lock().map(|endpoint| endpoint.port);
            if local_port == Some(8080) || remote_port == Some(8080) {
                crate::diag::cagent::port_8080_tx(*n);
            }
        }

        // ★ 方案A：周期性 yield，防止协作式调度下发送端饥饿接收端
        // 单核 loopback 场景下，发送端在 tcp_send inline flush 循环中独占 CPU，
        // 接收端 recv 任务永远得不到调度 → rx_buf 满 → 死锁。
        // 每 4 次成功 send 后主动 yield，确保接收端有机会消费 rx_buf。
        if result.is_ok() {
            let count = SEND_YIELD_COUNTER.fetch_add(1, Ordering::Relaxed);
            if count % 4 == 0 {
                crate::utils::yield_now().await;
            }
        }

        // ★ 反压 yield：send 完成后若接收端 rx_buf 满了，主动让出 CPU 给接收端
        // 在协作式调度下，iperf 发完 131KB 后立即下一次 send()，接收端永远得不到调度
        // 此 yield 确保接收端有机会消费 rx_buf，避免零窗口 → persist probe → oo_queue 满
        // ★[#1] per-core：读并清除【本连接所在核】的反压槽(回环收发同核)，避免读到别核状态
        if crate::net::get_backend().take_recv_backpressure(h) {
            log::info!(
                "[TcpSock::send] handle={} post-send backpressure, yielding for reader",
                h
            );
            crate::utils::yield_now().await;
        }

        result
    }

    /// 接收数据
    /// ★ Phase 1.5: 使用 net_retry 统一循环
    pub async fn recv(&self, data: &mut [u8]) -> Result<(usize, IpEndpoint), SysError> {
        self.recv_inner(data, false).await
    }

    /// `MSG_PEEK` 路径：等待规则与普通 recv 一致，但不消费底层接收缓冲。
    pub async fn recv_peek(&self, data: &mut [u8]) -> Result<(usize, IpEndpoint), SysError> {
        self.recv_inner(data, true).await
    }

    async fn recv_inner(
        &self,
        data: &mut [u8],
        peek: bool,
    ) -> Result<(usize, IpEndpoint), SysError> {
        let handle = match self.handle.lock().ok_or(SysError::ENOTCONN) {
            Ok(h) => h,
            Err(e) => {
                log::warn!("[TcpSock::recv] handle=None, returning {:?}", e);
                return Err(e);
            }
        };
        let remote = match self.remote_endpoint.lock().ok_or(SysError::ENOTCONN) {
            Ok(r) => r,
            Err(e) => {
                log::warn!(
                    "[TcpSock::recv] remote=None handle={}, returning {:?}",
                    handle,
                    e
                );
                return Err(e);
            }
        };
        let h = handle;
        let nb = self.nonblock_flag.load(Ordering::Acquire);
        log::info!(
            "[TcpSock::recv] ENTER handle={} len={} nb={} peek={}",
            h,
            data.len(),
            nb,
            peek,
        );

        // recv 特殊处理：Ok(0) 表示 EOF，不是继续重试的条件
        let result = net_retry(h, WakerType::Read, nb, || {
            if peek {
                crate::net::get_backend().tcp_peek(h, data)
            } else {
                crate::net::get_backend().tcp_recv(h, data)
            }
        })
        .await;

        match &result {
            Ok(0) => {
                log::info!("[TcpSock::recv] handle={} EOF received", h);
            }
            Ok(n) => log::info!("[TcpSock::recv] handle={} received {} bytes", h, n),
            Err(e) => log::info!("[TcpSock::recv] handle={} error: {:?}", h, e),
        }
        #[cfg(feature = "cagentdiag")]
        if !peek {
            if let Ok(n) = result.as_ref() {
                let local_port = self.local_endpoint.lock().map(|endpoint| endpoint.port);
                if local_port == Some(8080) || remote.port == 8080 {
                    crate::diag::cagent::port_8080_rx(*n);
                }
            }
        }

        match result {
            Ok(0) => Ok((0, remote)),
            Ok(n) => Ok((n, remote)),
            Err(e) => Err(e),
        }
    }

    /// 关闭连接
    pub fn shutdown(&self, how: u8) -> Result<(), SysError> {
        log::info!("[ctcp::shutdown] ENTER how={}", how);
        let handle = self.handle.lock().ok_or(SysError::ENOTCONN)?;
        crate::net::get_backend().tcp_shutdown(handle, how as i32)?;
        let mut flag = *self.shutdown_flag.lock();
        flag |= match how {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => return Err(SysError::EINVAL),
        };
        *self.shutdown_flag.lock() = flag;
        Ok(())
    }

    /// 查询可读可写状态
    pub async fn poll(&self) -> PollState {
        if let Some(handle) = self.handle.lock().as_ref() {
            // ★ NetIrqTask 架构：不再调用 poll()，直接查状态
            let result = crate::net::get_backend().tcp_poll(*handle);
            // ★ 只在状态变化或关键状态时打印，减少日志量
            if result.readable || result.hangup {
                log::info!(
                    "[TcpSock::poll] handle={}, readable={}, writable={}, hangup={}",
                    handle,
                    result.readable,
                    result.writable,
                    result.hangup
                );
            }
            result
        } else {
            PollState {
                readable: false,
                writable: false,
                hangup: false,
            }
        }
    }
}
