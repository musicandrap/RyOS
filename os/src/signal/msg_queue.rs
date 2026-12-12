use alloc::boxed::Box;
use alloc::collections::{BinaryHeap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use async_trait::async_trait;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::AtomicUsize;
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use spin::{Lazy, Mutex};

use crate::fs::{
    tmpfs::{
        dentry::TmpDentry,
        inode::{EmptyFile, TmpSysInode},
    },
    vfs::{file::PollEvents, inode::InodeMode, Dentry, File, FileShared},
    OpenFlags,
};
use crate::signal::SigInfo;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::SysError;
use crate::task::current_task;
use crate::task::task::TaskBlock;
// 沿用工程内既有的锁实现
use crate::timer::timed_task::{TimedTaskFut, TimedTaskRes}; // 沿用工程内既有的异步定时器

/// 队列中的一条消息。
/// 为它派生 Ord、PartialOrd 等以便能放进 BinaryHeap。
/// 注意：BinaryHeap 是大顶堆，恰好契合 POSIX 优先级语义（数值越大优先级越高）。
#[derive(Debug, Eq, PartialEq)]
#[repr(C)]
pub struct Message {
    priority: u32,
    sequence: u64,
    data: Vec<u8>,
}

// 手动实现 Ord，使比较完全依据 priority 字段
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/signal/msg_queue.rs
impl Ord for Message {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.priority
            .cmp(&other.priority)
            // BinaryHeap is a max heap.  For equal priorities the older
            // (smaller) sequence must compare greater to preserve FIFO.
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

impl PartialOrd for Message {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// POSIX 消息队列的属性集。
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct MsgQAttr {
    pub mq_flags: i64,     // 标志位（O_NONBLOCK 等）
    pub mq_maxmsg: usize,  // 队列中可容纳消息的最大条数
    pub mq_msgsize: usize, // 单条消息的最大字节数
    pub mq_curmsgs: usize, // 队列中当前已有的消息条数
    // Linux reserves four longs at the tail of the userspace ABI.  Keeping
    // them in the kernel representation makes mq_getattr/mq_setattr validate
    // and copy the complete 64-byte structure rather than a 32-byte prefix.
    pub __reserved: [i64; 4],
}

const _: () = {
    assert!(core::mem::size_of::<MsgQAttr>() == 64);
    assert!(core::mem::align_of::<MsgQAttr>() == 8);
};

impl MsgQAttr {
    pub fn is_valid(&self) -> bool {
        let predicates: [bool; 5] = [
            self.mq_flags == 0 || self.mq_flags == MQ_FLAG_NONBLOCK,
            self.mq_maxmsg > 0,
            self.mq_msgsize > 0,
            self.mq_maxmsg <= 65536,
            self.mq_msgsize <= 16384,
        ];
        predicates.into_iter().all(|ok| ok)
    }
}

/// 消息队列各类操作可能返回的错误。
#[derive(Debug, PartialEq, Eq)]
pub enum MsgQError {
    TimedOut,
    MsgTooBig,
    PermissionDenied, // 预留，供后续扩展
    InvalidHandle,    // 预留
    WouldBlock,       // 非阻塞操作无数据/无空间时返回；io.rs 映射 EAGAIN 并参与重试
    Interrupted,
}

const MAX_WAKERS: usize = 64;

/// 消息队列受锁保护的内部状态。
pub struct MsgQueueInner {
    pub attr: MsgQAttr,
    pub messages: BinaryHeap<Message>,
    reserved_receives: usize,
    next_sequence: u64,
    sender_wakers: VecDeque<Waker>,
    receiver_wakers: VecDeque<Waker>,
    read_poll_wakers: VecDeque<Waker>,
    write_poll_wakers: VecDeque<Waker>,
    pub notify: Option<MqNotifyReg>,
}

impl MsgQueueInner {
    pub fn push_sender_waker(&mut self, waker: &Waker) -> bool {
        // 不要把已存在的相同 waker 再次加入
        if !self
            .sender_wakers
            .iter()
            .any(|existing| existing.will_wake(waker))
        {
            if self.sender_wakers.len() < MAX_WAKERS {
                self.sender_wakers.push_back(waker.clone());
                return true;
            }
        }
        self.sender_wakers
            .iter()
            .any(|existing| existing.will_wake(waker))
    }

    pub fn push_receiver_waker(&mut self, waker: &Waker) -> bool {
        if !self
            .receiver_wakers
            .iter()
            .any(|existing| existing.will_wake(waker))
        {
            if self.receiver_wakers.len() < MAX_WAKERS {
                self.receiver_wakers.push_back(waker.clone());
                return true;
            }
        }
        self.receiver_wakers
            .iter()
            .any(|existing| existing.will_wake(waker))
    }

    pub fn wake_all_senders(&mut self) {
        while let Some(target) = self.sender_wakers.pop_front() {
            target.wake();
        }
    }

    pub fn wake_all_receivers(&mut self) {
        while let Some(target) = self.receiver_wakers.pop_front() {
            target.wake();
        }
    }

    fn push_poll_waker(queue: &mut VecDeque<Waker>, waker: &Waker) -> bool {
        if queue.iter().any(|existing| existing.will_wake(waker)) {
            return true;
        }
        if queue.len() == MAX_WAKERS {
            return false;
        }
        queue.push_back(waker.clone());
        true
    }

    fn wake_pollers(queue: &mut VecDeque<Waker>) {
        while let Some(target) = queue.pop_front() {
            target.wake();
        }
    }

    #[inline]
    fn occupied(&self) -> usize {
        self.messages.len() + self.reserved_receives
    }
}

pub struct MqNotifyReg {
    pub task: Weak<TaskBlock>,
    pub owner_pid: usize,
    pub event: Sigevent,
}

static MQ_USAGE: Lazy<Mutex<alloc::collections::BTreeMap<i32, usize>>> =
    Lazy::new(|| Mutex::new(alloc::collections::BTreeMap::new()));

/// Named queue state.  The namespace owns one Arc until mq_unlink; every
/// mq_open descriptor owns another Arc.  Thus unlink removes only the name,
/// while existing descriptors remain usable until their final close.
pub struct MsgQueueObject {
    pub inner: SpinNoIrqLock<MsgQueueInner>,
    pub owner_uid: i32,
    pub owner_gid: i32,
    pub mode: u32,
    charged_bytes: usize,
}

impl MsgQueueObject {
    pub fn try_new(
        mut attr: MsgQAttr,
        owner_uid: i32,
        owner_gid: i32,
        mode: u32,
        limit: usize,
    ) -> Result<Arc<Self>, SysError> {
        attr.mq_flags = 0;
        attr.mq_curmsgs = 0;
        let charged_bytes = attr
            .mq_maxmsg
            .checked_mul(attr.mq_msgsize.checked_add(64).ok_or(SysError::EINVAL)?)
            .ok_or(SysError::EINVAL)?;
        {
            let mut usage = MQ_USAGE.lock();
            let current = usage.get(&owner_uid).copied().unwrap_or(0);
            if current
                .checked_add(charged_bytes)
                .is_none_or(|total| total > limit)
            {
                return Err(SysError::EMFILE);
            }
            usage.insert(owner_uid, current + charged_bytes);
        }
        let mut messages = BinaryHeap::new();
        if messages.try_reserve_exact(attr.mq_maxmsg).is_err() {
            let mut usage = MQ_USAGE.lock();
            if let Some(current) = usage.get_mut(&owner_uid) {
                *current = current.saturating_sub(charged_bytes);
                if *current == 0 {
                    usage.remove(&owner_uid);
                }
            }
            return Err(SysError::ENOMEM);
        }
        Ok(Arc::new(Self {
            inner: SpinNoIrqLock::new(MsgQueueInner {
                attr,
                messages,
                reserved_receives: 0,
                next_sequence: 0,
                sender_wakers: VecDeque::with_capacity(MAX_WAKERS),
                receiver_wakers: VecDeque::with_capacity(MAX_WAKERS),
                read_poll_wakers: VecDeque::with_capacity(MAX_WAKERS),
                write_poll_wakers: VecDeque::with_capacity(MAX_WAKERS),
                notify: None,
            }),
            owner_uid,
            owner_gid,
            mode: mode & 0o777,
            charged_bytes,
        }))
    }

    pub fn attr(&self, flags: OpenFlags) -> MsgQAttr {
        let state = self.inner.lock();
        MsgQAttr {
            mq_flags: if flags.contains(OpenFlags::O_NONBLOCK) {
                MQ_FLAG_NONBLOCK
            } else {
                0
            },
            mq_maxmsg: state.attr.mq_maxmsg,
            mq_msgsize: state.attr.mq_msgsize,
            mq_curmsgs: state.messages.len() + state.reserved_receives,
            __reserved: [0; 4],
        }
    }
}

impl Drop for MsgQueueObject {
    fn drop(&mut self) {
        let mut usage = MQ_USAGE.lock();
        if let Some(current) = usage.get_mut(&self.owner_uid) {
            *current = current.saturating_sub(self.charged_bytes);
            if *current == 0 {
                usage.remove(&self.owner_uid);
            }
        }
    }
}

/// 指向某个 POSIX 风格消息队列的句柄。
/// 内部用 Arc 包裹，使同一队列可被多个句柄共享。
#[derive(Clone)]
pub struct MsgQueue {
    pub object: Arc<MsgQueueObject>,
    file_inner: Arc<FileShared>,
}

impl MsgQueue {
    /// Create one open-file description for an existing named queue object.
    pub fn open(object: Arc<MsgQueueObject>, flags: OpenFlags) -> Self {
        let dentry = TmpDentry::new("", None);
        dentry.set_inode(TmpSysInode::new(InodeMode::FILE, Arc::new(EmptyFile {})));
        Self {
            object,
            file_inner: Arc::new(FileShared {
                dentry,
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(flags),
            }),
        }
    }

    #[inline]
    pub fn attr(&self) -> MsgQAttr {
        self.object.attr(self.flags())
    }

    /// 异步向队列投递一条消息；若队列已满，则最多等待 `timeout` 时长。
    pub async fn mq_timedsend(
        &self,
        data: Vec<u8>,
        priority: u32,
        timeout: Option<Duration>,
    ) -> Result<isize, MsgQError> {
        // 用 TimedTaskFut 把核心逻辑（MsgSendFut）包起来，
        // 借此优雅地实现超时控制。
        let send_job = MsgSendFut {
            queue: self.clone(),
            message_data: Some(data),
            message_priority: priority,
            registered: None,
        };
        match timeout {
            None => send_job.await.map(|()| 0),
            Some(limit) => match TimedTaskFut::new(limit, send_job).await {
                TimedTaskRes::OK(outcome) => outcome.map(|()| 0),
                TimedTaskRes::TimedOut => Err(MsgQError::TimedOut),
            },
        }
    }

    /// 异步从队列取出一条消息；若队列为空，则最多等待 `timeout` 时长。
    pub async fn mq_timedreceive(
        &self,
        timeout: Option<Duration>,
    ) -> Result<PendingReceive, MsgQError> {
        // 对称地，把 MsgRecvFut 同样用 TimedTaskFut 包裹起来。
        let recv_job = MsgRecvFut {
            queue: self.clone(),
            registered: None,
        };

        let Some(limit) = timeout else {
            // 无超时：直接驱动 MsgRecvFut，永久等待直到有消息
            return recv_job.await;
        };
        match TimedTaskFut::new(limit, recv_job).await {
            TimedTaskRes::OK(outcome) => outcome,
            TimedTaskRes::TimedOut => Err(MsgQError::TimedOut),
        }
    }
}

#[async_trait]
impl File for MsgQueue {
    #[doc = " 获取底层的基础 File 对象"]
    fn file_inner(&self) -> &FileShared {
        &self.file_inner
    }

    #[doc = " 是否可读"]
    fn readable(&self) -> bool {
        self.flags().readable()
    }

    #[doc = " 是否可写"]
    fn writable(&self) -> bool {
        self.flags().writable()
    }

    #[doc = " 读取文件，并相应调整文件偏移"]
    #[must_use]
    #[allow(
        elided_named_lifetimes,
        clippy::type_complexity,
        clippy::type_repetition_in_bounds
    )]
    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    #[doc = " 写入文件，并相应调整文件偏移"]
    #[must_use]
    #[allow(
        elided_named_lifetimes,
        clippy::type_complexity,
        clippy::type_repetition_in_bounds
    )]
    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        let state = self.object.inner.lock();
        let mut ready = PollEvents::empty();
        if !state.messages.is_empty() {
            ready |= PollEvents::IN;
        }
        if state.occupied() < state.attr.mq_maxmsg {
            ready |= PollEvents::OUT;
        }
        ready & events
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &Waker) -> PollEvents {
        let mut state = self.object.inner.lock();
        let mut ready = PollEvents::empty();
        if events.contains(PollEvents::IN) {
            if state.messages.is_empty() {
                if !MsgQueueInner::push_poll_waker(&mut state.read_poll_wakers, waker) {
                    waker.wake_by_ref();
                }
            } else {
                ready |= PollEvents::IN;
            }
        }
        if events.contains(PollEvents::OUT) {
            if state.occupied() >= state.attr.mq_maxmsg {
                if !MsgQueueInner::push_poll_waker(&mut state.write_poll_wakers, waker) {
                    waker.wake_by_ref();
                }
            } else {
                ready |= PollEvents::OUT;
            }
        }
        ready
    }
}

// --- 用于发送的私有 Future ---
struct MsgSendFut {
    queue: MsgQueue,
    message_data: Option<Vec<u8>>,
    message_priority: u32,
    registered: Option<Waker>,
}

pub const MQ_FLAG_NONBLOCK: i64 = 0x800;
impl Future for MsgSendFut {
    type Output = Result<(), MsgQError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if current_task().map_or(false, |task| task.exit_requested()) {
            return Poll::Ready(Err(MsgQError::Interrupted));
        }
        let mut state = this.queue.object.inner.lock();
        if let Some(old) = this.registered.take() {
            state.sender_wakers.retain(|queued| !queued.will_wake(&old));
        }

        // // 一、先判断消息是否超长
        if this.message_data.as_ref().map_or(0, Vec::len) > state.attr.mq_msgsize {
            return Poll::Ready(Err(MsgQError::MsgTooBig));
        }

        // 二、判断队列是否已满
        if state.occupied() >= state.attr.mq_maxmsg {
            // 队列满了，需要等待。
            // 先把 waker 存起来，以便稍后被唤醒。
            if this.queue.flags().contains(OpenFlags::O_NONBLOCK) {
                return Poll::Ready(Err(MsgQError::WouldBlock));
            }
            if !state.push_sender_waker(cx.waker()) {
                cx.waker().wake_by_ref();
            }
            this.registered = Some(cx.waker().clone());
            Poll::Pending
        } else {
            let queue_was_empty = state.messages.is_empty();
            let receiver_was_waiting = !state.receiver_wakers.is_empty();
            // 队列尚有余位，可以继续发送。
            let item = Message {
                priority: this.message_priority,
                sequence: state.next_sequence,
                data: this
                    .message_data
                    .take()
                    .expect("message payload consumed exactly once"),
            };
            state.next_sequence = state.next_sequence.wrapping_add(1);
            state.messages.push(item);
            state.attr.mq_curmsgs = state.messages.len() + state.reserved_receives;

            // future 可被 exec/信号取消，而 Waker 本身无法判断等待者是否仍存活。
            // 全量 drain 可跳过陈旧项并保证至少一个仍存活接收者观察到新消息。
            state.wake_all_receivers();
            MsgQueueInner::wake_pollers(&mut state.read_poll_wakers);

            // 已有 mq_receive 阻塞者时，Linux 把消息直接交给接收路径，
            // 不另行消费 one-shot notify 登记。通知投递移到队列锁外，
            // 避免持 mq 锁进入信号/调度器锁链。
            let notification = (queue_was_empty && !receiver_was_waiting)
                .then(|| state.notify.take())
                .flatten();
            drop(state);
            if let Some(reg) = notification {
                let sender_id = current_task().map_or(0, |task| task.clone().pid());
                dispatch_notification(&reg, sender_id);
            }
            Poll::Ready(Ok(()))
        }
    }
}
impl Drop for MsgSendFut {
    fn drop(&mut self) {
        if let Some(registered) = self.registered.take() {
            self.queue
                .object
                .inner
                .lock()
                .sender_wakers
                .retain(|queued| !queued.will_wake(&registered));
        }
    }
}

// --- 用于接收的私有 Future ---
struct MsgRecvFut {
    queue: MsgQueue,
    registered: Option<Waker>,
}

impl Future for MsgRecvFut {
    type Output = Result<PendingReceive, MsgQError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if current_task().map_or(false, |task| task.exit_requested()) {
            return Poll::Ready(Err(MsgQError::Interrupted));
        }
        let mut state = this.queue.object.inner.lock();
        if let Some(old) = this.registered.take() {
            state
                .receiver_wakers
                .retain(|queued| !queued.will_wake(&old));
        }

        // 一、先判断队列是否为空
        if let Some(item) = state.messages.pop() {
            // 队列中有消息，可以继续接收。
            // 取走之后队列便腾出了空位，
            // 看看是否有发送方正在等待空位。
            state.reserved_receives += 1;
            state.attr.mq_curmsgs = state.messages.len() + state.reserved_receives;
            Poll::Ready(Ok(PendingReceive {
                object: this.queue.object.clone(),
                message: Some(item),
            }))
        } else {
            if this.queue.flags().contains(OpenFlags::O_NONBLOCK) {
                return Poll::Ready(Err(MsgQError::WouldBlock));
            }
            // 队列为空，需要等待。
            // 先把 waker 存起来，待有消息到来时被唤醒。
            if !state.push_receiver_waker(cx.waker()) {
                cx.waker().wake_by_ref();
            }
            this.registered = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

impl Drop for MsgRecvFut {
    fn drop(&mut self) {
        if let Some(registered) = self.registered.take() {
            self.queue
                .object
                .inner
                .lock()
                .receiver_wakers
                .retain(|queued| !queued.will_wake(&registered));
        }
    }
}

/// A receive is committed only after every userspace copy succeeds.  Dropping
/// this guard (EFAULT, timeout cancellation, signal cancellation) restores the
/// original message with its priority/FIFO sequence intact.
pub struct PendingReceive {
    object: Arc<MsgQueueObject>,
    message: Option<Message>,
}

impl PendingReceive {
    pub fn data(&self) -> &[u8] {
        &self.message.as_ref().expect("pending mq message").data
    }

    pub fn priority(&self) -> u32 {
        self.message.as_ref().expect("pending mq message").priority
    }

    pub fn commit(mut self) {
        self.message.take();
        let mut state = self.object.inner.lock();
        state.reserved_receives -= 1;
        state.attr.mq_curmsgs = state.messages.len() + state.reserved_receives;
        state.wake_all_senders();
        MsgQueueInner::wake_pollers(&mut state.write_poll_wakers);
    }
}

impl Drop for PendingReceive {
    fn drop(&mut self) {
        let Some(message) = self.message.take() else {
            return;
        };
        let mut state = self.object.inner.lock();
        state.reserved_receives -= 1;
        state.messages.push(message);
        state.attr.mq_curmsgs = state.messages.len() + state.reserved_receives;
        state.wake_all_receivers();
        MsgQueueInner::wake_pollers(&mut state.read_poll_wakers);
    }
}

// --- POSIX 相关常量 ---
pub const SIGEV_SIGNAL: i32 = 0; // 发送一个信号
pub const SIGEV_NONE: i32 = 1; // 不进行任何通知
pub const SIGEV_THREAD: i32 = 2; // 创建内核线程执行回调函数，目前尚未实现
/// Linux 内核 ABI 扩展：把定时器信号精确投递给 `_sigev_un._tid`
/// 指定的线程。glibc 的 `SIGEV_THREAD` 实现也会在内部使用它。
pub const SIGEV_THREAD_ID: i32 = 4;
// ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/signal/msg_queue.rs

#[repr(C)]
#[derive(Copy, Clone)]
pub union Sigval {
    pub sival_int: i32,
    pub sival_ptr: usize,
}

// ★[ABI 修正·timer_create/timeout EINVAL 根治] 字段顺序必须与 glibc/musl 的 struct sigevent 一致:
//   sigev_value(off 0,8B) → sigev_signo(off 8) → sigev_notify(off 12) → _sigev_un(off 16)。
//   原实现把 sigev_notify 放在 off 0、sigev_signo 放 off 4,导致从用户态读 glibc sigevent 时:signo 读到
//   sigev_value 的高 4 字节(=0)→ `signo<=0` → timer_create 返 EINVAL(`timeout` 命令的定时器建不起来、
//   脚本超时保护失效);mq_notify 同样一直错位读 notify/signo。Rust 按字段名访问,构造处不受此重排影响。
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Sigevent {
    pub sigev_value: Sigval,
    pub sigev_signo: i32,
    pub sigev_notify: i32,
    // 因尚不支持 SIGEV_THREAD，下列字段一并被忽略
    pub sigev_notify_function: usize,
    pub sigev_notify_attributes: usize,
    /// Linux fixes `struct sigevent` at 64 bytes on 64-bit ABIs.  The union
    /// tail is reserved for SIGEV_THREAD implementation data; retaining and
    /// reading the complete tail gives timer_create/mq_notify the correct
    /// uaccess boundary even though RyOS only consumes the leading variants.
    pub _reserved: [u8; 32],
}

impl Sigevent {
    /// `_sigev_un._tid` 与 notify_function 共用 offset 16 的 union 起始位置。
    #[inline]
    pub fn thread_id(&self) -> i32 {
        self.sigev_notify_function as u32 as i32
    }
}

const _: () = {
    assert!(core::mem::size_of::<Sigevent>() == 64);
    assert!(core::mem::align_of::<Sigevent>() == 8);
    assert!(core::mem::offset_of!(Sigevent, sigev_value) == 0);
    assert!(core::mem::offset_of!(Sigevent, sigev_signo) == 8);
    assert!(core::mem::offset_of!(Sigevent, sigev_notify) == 12);
    assert!(core::mem::offset_of!(Sigevent, sigev_notify_function) == 16);
    assert!(core::mem::offset_of!(Sigevent, sigev_notify_attributes) == 24);
};

pub fn dispatch_notification(registration: &MqNotifyReg, sender_pid: usize) {
    let Some(task) = registration.task.upgrade() else {
        return;
    };
    if task.is_zombie() || task.exit_requested() {
        return;
    }
    let notify_kind = registration.event.sigev_notify;
    if notify_kind == SIGEV_SIGNAL {
        let info = SigInfo {
            si_signo: registration.event.sigev_signo as usize,
            si_code: SigInfo::MESGQ,
            si_pid: Some(sender_pid),
            si_value: unsafe { registration.event.sigev_value.sival_ptr },
            ..SigInfo::default()
        };
        task.recv_sigs_process_level(info);
    } else if notify_kind == SIGEV_NONE {
        // 无需任何动作
    } else {
        // 遇到不支持的类型（如 SIGEV_THREAD），此处仅在内核侧记录日志。
        // 真正的合法性校验应放在 sys_mq_notify 中完成。
        log::warn!(
            "dispatch_notification: Unsupported sigev_notify type {}",
            registration.event.sigev_notify
        );
    }
}
