mod shm;

use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};
use core::{
    sync::atomic::{AtomicU64, Ordering},
    task::Waker,
};
use lazy_static::lazy_static;

pub use shm::{ShmIdInfo, ShmSegment, SHM_MANAGER};

use crate::{
    mm::UserMutSlice,
    sync::mutex::SpinNoIrqLock,
    syscall::{
        uaccess::{read_val, reader_slice, try_kernel_bytes, write_val, writer_slice},
        SysError, SysResult,
    },
    task::current_task,
    timer::{ffi::TimeSpec, get_current_time_duration, get_current_time_sec},
    utils::yield_now,
};
// ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/ipc/sysv/mod.rs

/// ipc private
pub const IPC_PRIVATE: i32 = 0;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct IpcPerm {
    key: i32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u16,
    seq: u16,
}

#[derive(Clone)]
struct SysvMessage {
    mtype: i64,
    data: Vec<u8>,
    sequence: u64,
    reserved_by: Option<usize>,
}

static NEXT_SYSV_MSG_SEQUENCE: AtomicU64 = AtomicU64::new(1);

struct SysvMsgQueue {
    namespace_id: u64,
    key: i32,
    perm: IpcPerm,
    messages: VecDeque<SysvMessage>,
    ctime: u64,
    stime: u64,
    rtime: u64,
    lspid: u32,
    lrpid: u32,
    qbytes: u64,
    send_waiters: Vec<(usize, Waker)>,
    recv_waiters: Vec<(usize, Waker)>,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct LinuxIpcPerm64 {
    key: i32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    // ★[LTP msgctl01/msgrcv07] glibc(loongarch64) 的 __mode_t 是 4 字节(unsigned int),
    //   其后 __seq(u16)+__pad2(u16),再按 8 字节对齐接两个保留 ulong,整个 ipc_perm=48 字节。
    //   旧实现 mode 写成 u16 使 ipc_perm 只有 40 字节,msqid_ds 主体整体前移 8 字节,
    //   导致 msg_rtime/msg_ctime/msg_qnum/msg_qbytes 错位(qnum 读到 qbytes=16384、qbytes 读到 lspid=0)。
    mode: u32,
    seq: u16,
    pad2: u16,
    unused1: u64,
    unused2: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct LinuxMsqidDs64 {
    msg_perm: LinuxIpcPerm64,
    msg_stime: u64,
    msg_rtime: u64,
    msg_ctime: u64,
    msg_cbytes: u64,
    msg_qnum: u64,
    msg_qbytes: u64,
    msg_lspid: u32,
    msg_lrpid: u32,
    unused4: u64,
    unused5: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct LinuxMsgInfo {
    msgpool: i32,
    msgmap: i32,
    msgmax: i32,
    msgmnb: i32,
    msgmni: i32,
    msgssz: i32,
    msgtql: i32,
    msgseg: i32,
}

struct SysvMsgManager {
    next_id: i32,
    queues: BTreeMap<i32, SysvMsgQueue>,
    key_to_id: BTreeMap<(u64, i32), i32>,
}

impl SysvMsgManager {
    fn new() -> Self {
        Self {
            next_id: 1,
            queues: BTreeMap::new(),
            key_to_id: BTreeMap::new(),
        }
    }

    fn alloc_id(&mut self) -> Option<i32> {
        const MSGMNI: usize = 32_000;
        if self.queues.len() >= MSGMNI {
            return None;
        }
        for _ in 0..=MSGMNI {
            let id = self.next_id.max(1);
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if !self.queues.contains_key(&id) {
                return Some(id);
            }
        }
        None
    }

    fn max_queue_id(&self, namespace_id: u64) -> i32 {
        self.queues
            .iter()
            .filter(|(_, queue)| queue.namespace_id == namespace_id)
            .map(|(id, _)| *id)
            .next_back()
            .unwrap_or(0)
    }

    fn msginfo(&self, namespace_id: u64) -> LinuxMsgInfo {
        let total_messages = self
            .queues
            .values()
            .filter(|queue| queue.namespace_id == namespace_id)
            .map(|queue| queue.messages.len())
            .sum::<usize>() as i32;
        let queue_count = self
            .queues
            .values()
            .filter(|queue| queue.namespace_id == namespace_id)
            .count() as i32;
        LinuxMsgInfo {
            msgpool: queue_count,
            msgmap: queue_count,
            msgmax: 8192,
            msgmnb: 16384,
            msgmni: 32768,
            msgssz: 16,
            msgtql: total_messages,
            msgseg: total_messages,
        }
    }
}

impl SysvMsgQueue {
    fn current_bytes(&self) -> u64 {
        self.messages.iter().map(|msg| msg.data.len() as u64).sum()
    }

    fn register_waiter(&mut self, tid: usize, sender: bool, waker: Waker) {
        let waiters = if sender {
            &mut self.send_waiters
        } else {
            &mut self.recv_waiters
        };
        if let Some(slot) = waiters
            .iter_mut()
            .find(|(queued_tid, _)| *queued_tid == tid)
        {
            slot.1 = waker;
        } else {
            waiters.push((tid, waker));
        }
    }

    fn remove_waiter(&mut self, tid: usize, sender: bool) {
        let waiters = if sender {
            &mut self.send_waiters
        } else {
            &mut self.recv_waiters
        };
        waiters.retain(|(queued_tid, _)| *queued_tid != tid);
    }

    fn waiter_wakers(&self, senders: bool) -> Vec<Waker> {
        let waiters = if senders {
            &self.send_waiters
        } else {
            &self.recv_waiters
        };
        waiters.iter().map(|(_, waker)| waker.clone()).collect()
    }

    fn to_msqid_ds(&self) -> LinuxMsqidDs64 {
        LinuxMsqidDs64 {
            msg_perm: LinuxIpcPerm64 {
                key: self.perm.key,
                uid: self.perm.uid,
                gid: self.perm.gid,
                cuid: self.perm.cuid,
                cgid: self.perm.cgid,
                // ★[LTP msgctl01/msgrcv07] mode 升为 u32(glibc __mode_t=4字节),从内核侧 u16 提升。
                mode: self.perm.mode as u32,
                seq: self.perm.seq,
                pad2: 0,
                unused1: 0,
                unused2: 0,
            },
            msg_stime: self.stime,
            msg_rtime: self.rtime,
            msg_ctime: self.ctime,
            msg_cbytes: self.current_bytes(),
            msg_qnum: self.messages.len() as u64,
            msg_qbytes: self.qbytes,
            msg_lspid: self.lspid,
            msg_lrpid: self.lrpid,
            unused4: 0,
            unused5: 0,
        }
    }
}

struct SysvMsgWaitRegistration {
    namespace_id: u64,
    msqid: i32,
    tid: usize,
    sender: bool,
}

impl Drop for SysvMsgWaitRegistration {
    fn drop(&mut self) {
        if let Some(queue) = SYSV_MSG_MANAGER
            .lock()
            .queues
            .get_mut(&self.msqid)
            .filter(|queue| queue.namespace_id == self.namespace_id)
        {
            queue.remove_waiter(self.tid, self.sender);
        }
    }
}

fn msg_access_allowed(queue: &SysvMsgQueue, write: bool) -> bool {
    let task = current_task().unwrap();
    if task.euid() == 0 || task.has_capability(crate::task::cap::CapSet::IpcOwner) {
        return true;
    }
    let shift = if task.euid() as u32 == queue.perm.uid {
        6
    } else if task.egid() as u32 == queue.perm.gid || task.in_supplementary_group(queue.perm.gid) {
        3
    } else {
        0
    };
    let required = if write { 0o2 } else { 0o4 };
    ((queue.perm.mode >> shift) & required) != 0
}

fn msg_owner_or_admin(queue: &SysvMsgQueue) -> bool {
    let task = current_task().unwrap();
    task.euid() == 0
        || task.euid() as u32 == queue.perm.uid
        || task.euid() as u32 == queue.perm.cuid
        || task.has_capability(crate::task::cap::CapSet::SysAdmin)
}

fn wake_sysv_waiters(waiters: Vec<Waker>) {
    for waker in waiters {
        waker.wake();
    }
}

lazy_static! {
    static ref SYSV_MSG_MANAGER: SpinNoIrqLock<SysvMsgManager> =
        SpinNoIrqLock::new(SysvMsgManager::new());
}

pub fn sys_msgget(key: i32, msgflg: i32) -> SysResult {
    // 修改点 第七次-26：实现 SysV `msgget` 队列创建/查找。
    // 原代码片段：
    //   SYSCALL_MSGGET => sys_temp(syscall_id)
    // 修改后的代码：
    //   维护 key->msqid 映射，支持 `IPC_PRIVATE`、`IPC_CREAT`、`IPC_EXCL`，返回稳定 msqid。
    // 修改原因说明：
    //   报告 P0-6 要求补齐 msgctl/msgrcv/msgsnd。LTP SysV message 用例首先依赖
    //   msgget 创建可复用队列；继续 sys_temp 会导致后续 msgsnd/msgrcv 无法关联状态。
    const IPC_CREAT: i32 = 0o1000;
    const IPC_EXCL: i32 = 0o2000;
    const MODE_MASK: i32 = 0o777;
    if msgflg & !(IPC_CREAT | IPC_EXCL | MODE_MASK) != 0 {
        return Err(SysError::EINVAL);
    }
    let namespace_id = current_task().unwrap().ipc_namespace().id();
    let mut manager = SYSV_MSG_MANAGER.lock();
    if key != IPC_PRIVATE {
        if let Some(id) = manager.key_to_id.get(&(namespace_id, key)).cloned() {
            if msgflg & IPC_CREAT != 0 && msgflg & IPC_EXCL != 0 {
                return Err(SysError::EEXIST);
            }
            let queue = manager
                .queues
                .get(&id)
                .expect("SysV message key map is inconsistent");
            let requested = msgflg as u16 & 0o666;
            if requested & 0o444 != 0 && !msg_access_allowed(queue, false) {
                return Err(SysError::EACCES);
            }
            if requested & 0o222 != 0 && !msg_access_allowed(queue, true) {
                return Err(SysError::EACCES);
            }
            return Ok(id as isize);
        }
        if msgflg & IPC_CREAT == 0 {
            return Err(SysError::ENOENT);
        }
    }
    let task = current_task().unwrap().clone();
    let id = manager.alloc_id().ok_or(SysError::ENOSPC)?;
    let perm = IpcPerm {
        key,
        uid: task.euid() as u32,
        gid: task.egid() as u32,
        cuid: task.euid() as u32,
        cgid: task.egid() as u32,
        mode: (msgflg as u16) & 0o777,
        seq: 0,
    };
    manager.queues.insert(
        id,
        SysvMsgQueue {
            namespace_id,
            key,
            perm,
            messages: VecDeque::new(),
            ctime: get_current_time_sec() as u64,
            stime: 0,
            rtime: 0,
            lspid: 0,
            lrpid: 0,
            qbytes: 16384,
            send_waiters: Vec::new(),
            recv_waiters: Vec::new(),
        },
    );
    if key != IPC_PRIVATE {
        manager.key_to_id.insert((namespace_id, key), id);
    }
    Ok(id as isize)
}

pub async fn sys_msgsnd(msqid: i32, msgp: usize, msgsz: usize, msgflg: i32) -> SysResult {
    // 修改点 第七次-27：实现 SysV `msgsnd` 的最小消息入队。
    // 原代码片段：
    //   SYSCALL_MSGSND => sys_temp(syscall_id)
    // 修改后的代码：
    //   从用户 `msgbuf` 读取 long mtype 与正文，保存到 msqid 对应队列。
    // 修改原因说明：
    //   SysV msg LTP 会执行“msgget -> msgsnd -> msgrcv”状态链；无状态返回成功会让
    //   接收端读不到消息。这里保存正文即可覆盖基础正向链路，权限/阻塞语义后续再扩展。
    if msgsz > 8192 {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap().clone();
    let namespace_id = task.ipc_namespace().id();
    let header = UserMutSlice::new(msgp as *const u8, core::mem::size_of::<i64>() + msgsz)
        .ensure_read(&mut task.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    let bytes = header.to_ref();
    let mut mtype_bytes = [0u8; 8];
    mtype_bytes.copy_from_slice(&bytes[..8]);
    let mtype = i64::from_ne_bytes(mtype_bytes);
    if mtype <= 0 {
        return Err(SysError::EINVAL);
    }
    let mut data = try_kernel_bytes(msgsz)?;
    data.copy_from_slice(&bytes[8..]);
    let message = SysvMessage {
        mtype,
        data,
        sequence: NEXT_SYSV_MSG_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        reserved_by: None,
    };
    drop(header);

    const IPC_NOWAIT_MSG: i32 = 0o4000;
    if msgflg & !IPC_NOWAIT_MSG != 0 {
        return Err(SysError::EINVAL);
    }
    let mut wait_registration: Option<SysvMsgWaitRegistration> = None;
    let mut slept = false;
    loop {
        let mut receivers = Vec::new();
        let mut should_wait = false;
        {
            let mut manager = SYSV_MSG_MANAGER.lock();
            let queue = manager
                .queues
                .get_mut(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(if slept {
                    SysError::EIDRM
                } else {
                    SysError::EINVAL
                })?;
            if !msg_access_allowed(queue, true) {
                return Err(SysError::EACCES);
            }
            let fits = queue
                .current_bytes()
                .checked_add(message.data.len() as u64)
                .is_some_and(|bytes| bytes <= queue.qbytes);
            if fits {
                queue.remove_waiter(task.tid(), true);
                queue.messages.push_back(message.clone());
                queue.stime = get_current_time_sec() as u64;
                queue.lspid = task.namespace_pid() as u32;
                receivers = queue.waiter_wakers(false);
            } else if msgflg & IPC_NOWAIT_MSG != 0 {
                return Err(SysError::EAGAIN);
            } else {
                if wait_registration.is_none() {
                    task.set_interruptable();
                    let blocked = task.with_sig_manager(|sig| sig.blocked_sigs);
                    task.set_wake_up_sigs(!blocked);
                    let Some(waker) = task.waker().clone() else {
                        // Exit tears down the scheduler waker before every
                        // blocked IPC operation has necessarily observed the
                        // exit flag.  That is an externally reachable race,
                        // not an invariant violation worth panicking over.
                        task.set_running();
                        return Err(SysError::EINTR);
                    };
                    queue.register_waiter(task.tid(), true, waker);
                    wait_registration = Some(SysvMsgWaitRegistration {
                        namespace_id,
                        msqid,
                        tid: task.tid(),
                        sender: true,
                    });
                }
                should_wait = true;
            }
        }
        if !receivers.is_empty() {
            task.set_running();
            drop(wait_registration.take());
            wake_sysv_waiters(receivers);
            return Ok(0);
        }
        debug_assert!(should_wait);
        if task.exit_requested()
            || task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs))
        {
            task.set_running();
            return Err(SysError::EINTR);
        }
        slept = true;
        crate::utils::suspend_now().await;
        // 真正的接收者、IPC_SET 容量扩大、信号与执行器虚假唤醒
        // 都回到同一个权威队列状态检查，不依赖唤醒原因猜测。
    }
}

pub async fn sys_msgrcv(
    msqid: i32,
    msgp: usize,
    msgsz: usize,
    msgtyp: isize,
    msgflg: i32,
) -> SysResult {
    // 修改点 第七次-28：实现 SysV `msgrcv` 的基础出队与 MSG_NOERROR 处理。
    // 原代码片段：
    //   SYSCALL_MSGRCV => sys_temp(syscall_id)
    // 修改后的代码：
    //   按 msgtyp 查找消息，复制 mtype+正文到用户缓冲；队列空返回 ENOMSG。
    // 修改原因说明：
    //   LTP 会校验 IPC_NOWAIT 空队列 ENOMSG、消息过大 E2BIG/MSG_NOERROR 截断等核心语义。
    //   该实现优先恢复 errno 与状态链，不引入阻塞等待，符合报告“errno 精准性优先”的方案。
    // 修改点 第八次-3：补齐 `msgrcv07` 涉及的 `MSG_EXCEPT/MSG_COPY/负 msgtyp` 选择语义。
    // 原代码片段：
    //   `position()` 只支持 msgtyp=0、精确类型和简单 `<= abs(msgtyp)`，并且先 remove 再判断 E2BIG。
    // 修改后的代码：
    //   支持 `MSG_EXCEPT` 排除指定类型、`MSG_COPY` 按队列序号复制但不出队、负 msgtyp 选择
    //   “小于等于 abs(msgtyp) 的最低类型消息”；同时在 E2BIG 时不破坏原队列顺序。
    // 修改原因说明：
    //   官方 `msgrcv07.c` 会连续验证 MSG_EXCEPT、MSG_NOERROR、MSG_COPY、0/正/负 msgtyp。
    //   旧实现会在 MSG_COPY 和负类型选择上丢分，并可能因 E2BIG 把消息放回队首破坏顺序。
    const MSG_NOERROR: i32 = 0o10000;
    const MSG_EXCEPT: i32 = 0o20000;
    const MSG_COPY: i32 = 0o40000;
    const IPC_NOWAIT_MSG: i32 = 0o4000;
    if msgflg & !(MSG_NOERROR | MSG_EXCEPT | MSG_COPY | IPC_NOWAIT_MSG) != 0
        || (msgflg & MSG_COPY != 0 && (msgflg & IPC_NOWAIT_MSG == 0 || msgflg & MSG_EXCEPT != 0))
    {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap().clone();
    let namespace_id = task.ipc_namespace().id();
    let mut wait_registration: Option<SysvMsgWaitRegistration> = None;
    let mut slept = false;
    loop {
        let mut selected = None;
        {
            let mut manager = SYSV_MSG_MANAGER.lock();
            let queue = manager
                .queues
                .get_mut(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(if slept {
                    SysError::EIDRM
                } else {
                    SysError::EINVAL
                })?;
            if !msg_access_allowed(queue, false) {
                return Err(SysError::EACCES);
            }
            let pos = if msgflg & MSG_COPY != 0 {
                (msgtyp >= 0)
                    .then_some(msgtyp as usize)
                    .filter(|&pos| pos < queue.messages.len())
            } else if msgtyp == 0 {
                queue
                    .messages
                    .iter()
                    .position(|message| message.reserved_by.is_none())
            } else if msgflg & MSG_EXCEPT != 0 {
                queue
                    .messages
                    .iter()
                    .position(|msg| msg.reserved_by.is_none() && msg.mtype != msgtyp as i64)
            } else if msgtyp > 0 {
                queue
                    .messages
                    .iter()
                    .position(|msg| msg.reserved_by.is_none() && msg.mtype == msgtyp as i64)
            } else {
                let limit = -(msgtyp as i64);
                queue
                    .messages
                    .iter()
                    .enumerate()
                    .filter(|(_, msg)| msg.reserved_by.is_none() && msg.mtype <= limit)
                    .min_by_key(|(_, msg)| msg.mtype)
                    .map(|(idx, _)| idx)
            };

            if let Some(pos) = pos {
                let msg = queue.messages[pos].clone();
                if msg.data.len() > msgsz && msgflg & MSG_NOERROR == 0 {
                    return Err(SysError::E2BIG);
                }
                let copy_len = core::cmp::min(msgsz, msg.data.len());
                let destructive = msgflg & MSG_COPY == 0;
                if destructive {
                    queue.messages[pos].reserved_by = Some(task.tid());
                }
                queue.remove_waiter(task.tid(), false);
                selected = Some((msg, copy_len, destructive));
            } else if msgflg & IPC_NOWAIT_MSG != 0 {
                return Err(SysError::ENOMSG);
            } else {
                if wait_registration.is_none() {
                    task.set_interruptable();
                    let blocked = task.with_sig_manager(|sig| sig.blocked_sigs);
                    task.set_wake_up_sigs(!blocked);
                    let Some(waker) = task.waker().clone() else {
                        task.set_running();
                        return Err(SysError::EINTR);
                    };
                    queue.register_waiter(task.tid(), false, waker);
                    wait_registration = Some(SysvMsgWaitRegistration {
                        namespace_id,
                        msqid,
                        tid: task.tid(),
                        sender: false,
                    });
                }
            }
        }
        if let Some((msg, copy_len, destructive)) = selected {
            // No SysV spin lock is held while the user mapping is faulted or
            // copied.  A destructive receive reserves its exact queue node so
            // another receiver cannot consume it during this window.
            let copied = (|| {
                let dst =
                    UserMutSlice::new(msgp as *mut u8, core::mem::size_of::<i64>() + copy_len)
                        .ensure_write(&mut task.get_vm_space().lock())
                        .ok_or(SysError::EFAULT)?;
                let out = dst.to_mut();
                out[..8].copy_from_slice(&msg.mtype.to_ne_bytes());
                out[8..8 + copy_len].copy_from_slice(&msg.data[..copy_len]);
                Ok::<(), SysError>(())
            })();
            if let Err(error) = copied {
                if destructive {
                    let receivers = {
                        let mut manager = SYSV_MSG_MANAGER.lock();
                        manager
                            .queues
                            .get_mut(&msqid)
                            .filter(|queue| queue.namespace_id == namespace_id)
                            .map(|queue| {
                                if let Some(queued) = queue.messages.iter_mut().find(|queued| {
                                    queued.sequence == msg.sequence
                                        && queued.reserved_by == Some(task.tid())
                                }) {
                                    queued.reserved_by = None;
                                }
                                queue.waiter_wakers(false)
                            })
                            .unwrap_or_default()
                    };
                    wake_sysv_waiters(receivers);
                }
                task.set_running();
                return Err(error);
            }

            let senders = if destructive {
                let committed = (|| {
                    let mut manager = SYSV_MSG_MANAGER.lock();
                    let queue = manager
                        .queues
                        .get_mut(&msqid)
                        .filter(|queue| queue.namespace_id == namespace_id)
                        .ok_or(SysError::EIDRM)?;
                    let pos = queue
                        .messages
                        .iter()
                        .position(|queued| {
                            queued.sequence == msg.sequence
                                && queued.reserved_by == Some(task.tid())
                        })
                        .ok_or(SysError::EIDRM)?;
                    queue.messages.remove(pos);
                    queue.rtime = get_current_time_sec() as u64;
                    queue.lrpid = task.namespace_pid() as u32;
                    Ok::<Vec<Waker>, SysError>(queue.waiter_wakers(true))
                })();
                match committed {
                    Ok(senders) => senders,
                    Err(error) => {
                        task.set_running();
                        drop(wait_registration.take());
                        return Err(error);
                    }
                }
            } else {
                Vec::new()
            };
            task.set_running();
            drop(wait_registration.take());
            wake_sysv_waiters(senders);
            return Ok(copy_len as isize);
        }
        if task.exit_requested()
            || task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs))
        {
            task.set_running();
            return Err(SysError::EINTR);
        }
        slept = true;
        crate::utils::suspend_now().await;
    }
}

pub fn sys_msgctl(msqid: i32, cmd: i32, buf: usize) -> SysResult {
    // 修改点 第七次-29：实现 SysV `msgctl` 的 IPC_RMID/IPC_STAT 最小语义。
    // 原代码片段：
    //   SYSCALL_MSGCTL => sys_temp(syscall_id)
    // 修改后的代码：
    //   `IPC_RMID` 删除队列；`IPC_STAT/IPC_SET` 校验队列存在并在 STAT 时写回 IpcPerm。
    // 修改原因说明：
    //   msgctl 是 SysV message 用例清理资源和查询权限的必要接口；最小实现能避免
    //   队列泄漏和坏 msqid 假成功，同时为后续完整 msqid_ds 布局扩展留出空间。
    // 修改点 第八次-4：补齐 `msgctl12` 的 `IPC_INFO/MSG_INFO/MSG_STAT` 与完整 `msqid_ds` 写回。
    // 原代码片段：
    //   `IPC_STAT` 只向用户缓冲写入 `IpcPerm`，`IPC_INFO/MSG_INFO/MSG_STAT` 一律返回 EINVAL。
    // 修改后的代码：
    //   `IPC_STAT/MSG_STAT` 写回 Linux 64 位兼容 `msqid_ds`；`IPC_INFO/MSG_INFO` 写回
    //   `msginfo` 并返回当前最大队列 id，供 LTP 后续 `MSG_STAT` 使用。
    // 修改原因说明：
    //   官方 `msgctl12.c` 明确执行 `IPC_INFO -> MSG_INFO -> MSG_STAT` 链路。只支持
    //   `IPC_RMID/IPC_STAT` 会让该用例从第七次的回退项继续归零；补齐这些命令可以稳定
    //   P0-6 的 SysV message queue 分数，并避免无状态成功污染资源清理。
    const IPC_RMID: i32 = 0;
    const IPC_SET: i32 = 1;
    const IPC_STAT: i32 = 2;
    const IPC_INFO: i32 = 3;
    const MSG_STAT: i32 = 11;
    const MSG_INFO: i32 = 12;
    const MSG_STAT_ANY: i32 = 13;
    let namespace_id = current_task().unwrap().ipc_namespace().id();
    let mut manager = SYSV_MSG_MANAGER.lock();
    match cmd {
        IPC_RMID => {
            let existing = manager
                .queues
                .get(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(SysError::EINVAL)?;
            if !msg_owner_or_admin(existing) {
                return Err(SysError::EPERM);
            }
            let mut queue = manager.queues.remove(&msqid).ok_or(SysError::EINVAL)?;
            if queue.key != IPC_PRIVATE {
                manager.key_to_id.remove(&(namespace_id, queue.key));
            }
            let mut waiters = queue.waiter_wakers(true);
            waiters.extend(queue.waiter_wakers(false));
            drop(manager);
            // 被删除队列上的阻塞者必须被唤醒，下一轮权威查表
            // 发现 id 已消失后返回 EIDRM，不能永久挂起。
            wake_sysv_waiters(waiters);
            Ok(0)
        }
        IPC_STAT => {
            let queue = manager
                .queues
                .get(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(SysError::EINVAL)?;
            if !msg_access_allowed(queue, false) {
                return Err(SysError::EACCES);
            }
            log::info!(
                "[msgctl::IPC_STAT] msqid={} sizeof(LinuxMsqidDs64)={}",
                msqid,
                core::mem::size_of::<LinuxMsqidDs64>()
            );
            let ds = queue.to_msqid_ds();
            drop(manager);
            let task = current_task().unwrap().clone();
            UserMutSlice::new(buf as *mut u8, core::mem::size_of::<LinuxMsqidDs64>())
                .ensure_write(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_mut()
                .copy_from_slice(unsafe {
                    core::slice::from_raw_parts(
                        (&ds as *const LinuxMsqidDs64) as *const u8,
                        core::mem::size_of::<LinuxMsqidDs64>(),
                    )
                });
            Ok(0)
        }
        IPC_INFO | MSG_INFO => {
            let info = manager.msginfo(namespace_id);
            let highest = manager.max_queue_id(namespace_id);
            drop(manager);
            let task = current_task().unwrap().clone();
            UserMutSlice::new(buf as *mut u8, core::mem::size_of::<LinuxMsgInfo>())
                .ensure_write(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_mut()
                .copy_from_slice(unsafe {
                    core::slice::from_raw_parts(
                        (&info as *const LinuxMsgInfo) as *const u8,
                        core::mem::size_of::<LinuxMsgInfo>(),
                    )
                });
            Ok(highest as isize)
        }
        MSG_STAT | MSG_STAT_ANY => {
            let queue = manager
                .queues
                .get(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(SysError::EINVAL)?;
            if cmd != MSG_STAT_ANY && !msg_access_allowed(queue, false) {
                return Err(SysError::EACCES);
            }
            let ds = queue.to_msqid_ds();
            drop(manager);
            let task = current_task().unwrap().clone();
            UserMutSlice::new(buf as *mut u8, core::mem::size_of::<LinuxMsqidDs64>())
                .ensure_write(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_mut()
                .copy_from_slice(unsafe {
                    core::slice::from_raw_parts(
                        (&ds as *const LinuxMsqidDs64) as *const u8,
                        core::mem::size_of::<LinuxMsqidDs64>(),
                    )
                });
            Ok(msqid as isize)
        }
        IPC_SET => {
            // ★[LTP msgctl02] IPC_SET 之前是空动作(只校验队列存在),导致
            //   msgctl(IPC_SET, buf.msg_qbytes-1) 假成功但 qbytes 未变,
            //   后续 IPC_STAT 读回仍是旧值 -> 用例判 FAIL。
            //   现从用户缓冲读入完整 msqid_ds,采纳 Linux IPC_SET 会更新的字段:
            //   msg_qbytes 以及 msg_perm 的 uid/gid/低 9 位 mode。
            let existing = manager
                .queues
                .get(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(SysError::EINVAL)?;
            if !msg_owner_or_admin(existing) {
                return Err(SysError::EPERM);
            }
            if buf == 0 {
                return Err(SysError::EFAULT);
            }
            drop(manager);
            let task = current_task().unwrap().clone();
            let src = UserMutSlice::new(buf as *const u8, core::mem::size_of::<LinuxMsqidDs64>())
                .ensure_read(&mut task.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?;
            let mut incoming = LinuxMsqidDs64::default();
            unsafe {
                core::slice::from_raw_parts_mut(
                    (&mut incoming as *mut LinuxMsqidDs64) as *mut u8,
                    core::mem::size_of::<LinuxMsqidDs64>(),
                )
            }
            .copy_from_slice(src.to_ref());
            const MSGMNB: u64 = 16_384;
            if incoming.msg_qbytes > MSGMNB
                && !task.has_capability(crate::task::cap::CapSet::SysResource)
            {
                return Err(SysError::EPERM);
            }
            let caller_uid = task.euid() as u32;
            let caller_gid = task.egid() as u32;
            let privileged =
                task.euid() == 0 || task.has_capability(crate::task::cap::CapSet::SysAdmin);
            if !privileged
                && (incoming.msg_perm.uid != caller_uid
                    || (incoming.msg_perm.gid != caller_gid
                        && !task.in_supplementary_group(incoming.msg_perm.gid)))
            {
                return Err(SysError::EPERM);
            }
            let mut manager = SYSV_MSG_MANAGER.lock();
            let existing = manager
                .queues
                .get(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(SysError::EIDRM)?;
            if !msg_owner_or_admin(existing) {
                return Err(SysError::EPERM);
            }
            let queue = manager
                .queues
                .get_mut(&msqid)
                .filter(|queue| queue.namespace_id == namespace_id)
                .ok_or(SysError::EINVAL)?;
            let old_qbytes = queue.qbytes;
            queue.qbytes = incoming.msg_qbytes;
            queue.perm.uid = incoming.msg_perm.uid;
            queue.perm.gid = incoming.msg_perm.gid;
            queue.perm.mode = (incoming.msg_perm.mode as u16) & 0o777;
            queue.ctime = get_current_time_sec() as u64;
            let waiters = if queue.qbytes > old_qbytes {
                queue.waiter_wakers(true)
            } else {
                Vec::new()
            };
            drop(manager);
            wake_sysv_waiters(waiters);
            Ok(0)
        }
        _ => Err(SysError::EINVAL),
    }
}

#[derive(Clone)]
struct SysvSemSet {
    namespace_id: u64,
    key: i32,
    perm: IpcPerm,
    values: Vec<i32>,
    last_pid: Vec<i32>,
    wait_nonzero: Vec<u32>,
    wait_zero: Vec<u32>,
    otime: u64,
    ctime: u64,
}

struct SysvSemManager {
    next_id: i32,
    sets: BTreeMap<i32, SysvSemSet>,
    key_to_id: BTreeMap<(u64, i32), i32>,
    /// Per-process SEM_UNDO adjustments, keyed by (semid, semnum).
    undo: BTreeMap<i32, BTreeMap<(i32, usize), i32>>,
}

impl SysvSemManager {
    fn new() -> Self {
        Self {
            next_id: 1,
            sets: BTreeMap::new(),
            key_to_id: BTreeMap::new(),
            undo: BTreeMap::new(),
        }
    }
    fn alloc_id(&mut self) -> Option<i32> {
        const SEMMNI: usize = 32_000;
        if self.sets.len() >= SEMMNI {
            return None;
        }
        for _ in 0..=SEMMNI {
            let id = self.next_id.max(1);
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if !self.sets.contains_key(&id) {
                return Some(id);
            }
        }
        None
    }

    fn max_set_id(&self, namespace_id: u64) -> i32 {
        self.sets
            .iter()
            .filter(|(_, set)| set.namespace_id == namespace_id)
            .map(|(id, _)| *id)
            .next_back()
            .unwrap_or(0)
    }

    fn seminfo(&self, namespace_id: u64, dynamic: bool) -> LinuxSemInfo {
        let total_sems = self
            .sets
            .values()
            .filter(|set| set.namespace_id == namespace_id)
            .map(|set| set.values.len())
            .sum::<usize>();
        let set_count = self
            .sets
            .values()
            .filter(|set| set.namespace_id == namespace_id)
            .count();
        LinuxSemInfo {
            semmap: 32_000,
            semmni: 32_000,
            semmns: 1_024_000_000,
            semmnu: 1_024_000_000,
            semmsl: 32_000,
            semopm: 500,
            semume: 500,
            semusz: if dynamic {
                set_count.min(i32::MAX as usize) as i32
            } else {
                core::mem::size_of::<BTreeMap<(i32, usize), i32>>() as i32
            },
            semvmx: SEMVMX,
            semaem: if dynamic {
                total_sems.min(i32::MAX as usize) as i32
            } else {
                SEMVMX
            },
        }
    }
}

lazy_static! {
    static ref SYSV_SEM_MANAGER: SpinNoIrqLock<SysvSemManager> =
        SpinNoIrqLock::new(SysvSemManager::new());
}

#[derive(Clone, Copy)]
#[repr(C)]
struct SemBuf {
    sem_num: u16,
    sem_op: i16,
    sem_flg: i16,
}

const IPC_NOWAIT: i16 = 0o4000;
const SEM_UNDO: i16 = 0x1000;
const SEMVMX: i32 = 32767;

fn sem_access_allowed(set: &SysvSemSet, alter: bool) -> bool {
    let task = current_task().unwrap();
    if task.euid() == 0 || task.has_capability(crate::task::cap::CapSet::IpcOwner) {
        return true;
    }
    let shift = if task.euid() as u32 == set.perm.uid {
        6
    } else if task.egid() as u32 == set.perm.gid || task.in_supplementary_group(set.perm.gid) {
        3
    } else {
        0
    };
    let required = if alter { 0o2 } else { 0o4 };
    ((set.perm.mode >> shift) & required) != 0
}

fn sem_owner_or_admin(set: &SysvSemSet) -> bool {
    let task = current_task().unwrap();
    task.euid() == 0
        || task.euid() as u32 == set.perm.uid
        || task.euid() as u32 == set.perm.cuid
        || task.has_capability(crate::task::cap::CapSet::SysAdmin)
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct LinuxSemidDs64 {
    sem_perm: LinuxIpcPerm64,
    sem_otime: u64,
    sem_ctime: u64,
    sem_nsems: u64,
    unused3: u64,
    unused4: u64,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct LinuxSemInfo {
    semmap: i32,
    semmni: i32,
    semmns: i32,
    semmnu: i32,
    semmsl: i32,
    semopm: i32,
    semume: i32,
    semusz: i32,
    semvmx: i32,
    semaem: i32,
}

pub fn sys_semget(key: i32, nsems: usize, semflg: i32) -> SysResult {
    const IPC_CREAT: i32 = 0o1000;
    const IPC_EXCL: i32 = 0o2000;
    const SEMMSL: usize = 32_000;
    const MODE_MASK: i32 = 0o777;
    if semflg & !(IPC_CREAT | IPC_EXCL | MODE_MASK) != 0 {
        return Err(SysError::EINVAL);
    }
    let namespace_id = current_task().unwrap().ipc_namespace().id();
    let mut manager = SYSV_SEM_MANAGER.lock();
    if key != IPC_PRIVATE {
        if let Some(id) = manager.key_to_id.get(&(namespace_id, key)).copied() {
            let set = manager
                .sets
                .get(&id)
                .expect("SysV semaphore key map is inconsistent");
            if nsems > set.values.len() {
                return Err(SysError::EINVAL);
            }
            if semflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(SysError::EEXIST);
            }
            let requested = semflg as u16 & 0o666;
            if requested & 0o444 != 0 && !sem_access_allowed(set, false) {
                return Err(SysError::EACCES);
            }
            if requested & 0o222 != 0 && !sem_access_allowed(set, true) {
                return Err(SysError::EACCES);
            }
            return Ok(id as isize);
        }
        if semflg & IPC_CREAT == 0 {
            return Err(SysError::ENOENT);
        }
    }
    if nsems == 0 || nsems > SEMMSL {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap();
    let id = manager.alloc_id().ok_or(SysError::ENOSPC)?;
    let set = SysvSemSet {
        namespace_id,
        key,
        perm: IpcPerm {
            key,
            uid: task.euid() as u32,
            gid: task.egid() as u32,
            cuid: task.euid() as u32,
            cgid: task.egid() as u32,
            mode: semflg as u16 & 0o777,
            seq: 0,
        },
        values: alloc::vec![0; nsems],
        last_pid: alloc::vec![0; nsems],
        wait_nonzero: alloc::vec![0; nsems],
        wait_zero: alloc::vec![0; nsems],
        otime: 0,
        ctime: get_current_time_sec() as u64,
    };
    manager.sets.insert(id, set);
    if key != IPC_PRIVATE {
        manager.key_to_id.insert((namespace_id, key), id);
    }
    Ok(id as isize)
}

pub fn sys_semctl(semid: i32, semnum: usize, cmd: i32, arg: usize) -> SysResult {
    const IPC_RMID: i32 = 0;
    const IPC_SET: i32 = 1;
    const IPC_STAT: i32 = 2;
    const IPC_INFO: i32 = 3;
    const GETPID: i32 = 11;
    const GETVAL: i32 = 12;
    const GETALL: i32 = 13;
    const GETNCNT: i32 = 14;
    const GETZCNT: i32 = 15;
    const SETVAL: i32 = 16;
    const SETALL: i32 = 17;
    const SEM_STAT: i32 = 18;
    const SEM_INFO: i32 = 19;
    const SEM_STAT_ANY: i32 = 20;
    let namespace_id = current_task().unwrap().ipc_namespace().id();
    let mut manager = SYSV_SEM_MANAGER.lock();
    if cmd == IPC_INFO || cmd == SEM_INFO {
        let info = manager.seminfo(namespace_id, cmd == SEM_INFO);
        let highest = manager.max_set_id(namespace_id);
        drop(manager);
        write_val(arg, info)?;
        return Ok(highest as isize);
    }
    if cmd == IPC_RMID {
        let set = manager
            .sets
            .get(&semid)
            .filter(|set| set.namespace_id == namespace_id)
            .ok_or(SysError::EINVAL)?;
        if !sem_owner_or_admin(set) {
            return Err(SysError::EPERM);
        }
        let removed = manager.sets.remove(&semid).ok_or(SysError::EINVAL)?;
        if removed.key != IPC_PRIVATE {
            manager.key_to_id.remove(&(namespace_id, removed.key));
        }
        for table in manager.undo.values_mut() {
            table.retain(|(id, _), _| *id != semid);
        }
        return Ok(0);
    }
    let set = manager
        .sets
        .get_mut(&semid)
        .filter(|set| set.namespace_id == namespace_id)
        .ok_or(SysError::EINVAL)?;
    match cmd {
        GETVAL | GETPID | GETNCNT | GETZCNT | SETVAL if semnum >= set.values.len() => {
            Err(SysError::EINVAL)
        }
        GETVAL | GETPID | GETNCNT | GETZCNT if !sem_access_allowed(set, false) => {
            Err(SysError::EACCES)
        }
        GETVAL => Ok(set.values[semnum] as isize),
        GETPID => Ok(set.last_pid[semnum] as isize),
        GETNCNT => Ok(set.wait_nonzero[semnum] as isize),
        GETZCNT => Ok(set.wait_zero[semnum] as isize),
        SETVAL => {
            if !sem_access_allowed(set, true) {
                return Err(SysError::EACCES);
            }
            let value = arg as i32;
            if !(0..=SEMVMX).contains(&value) {
                return Err(SysError::ERANGE);
            }
            set.values[semnum] = value;
            set.last_pid[semnum] = current_task().unwrap().namespace_pid() as i32;
            set.ctime = get_current_time_sec() as u64;
            for table in manager.undo.values_mut() {
                table.remove(&(semid, semnum));
            }
            Ok(0)
        }
        GETALL => {
            if !sem_access_allowed(set, false) {
                return Err(SysError::EACCES);
            }
            let values = set
                .values
                .iter()
                .map(|&value| value as u16)
                .collect::<Vec<_>>();
            drop(manager);
            let output = writer_slice::<u16>(arg, values.len())?;
            for (slot, value) in output.to_mut().iter_mut().zip(values) {
                *slot = value;
            }
            Ok(0)
        }
        SETALL => {
            if !sem_access_allowed(set, true) {
                return Err(SysError::EACCES);
            }
            let count = set.values.len();
            drop(manager);
            let values = reader_slice::<u16>(arg, count)?.to_ref().to_vec();
            if values.iter().any(|&value| value as i32 > SEMVMX) {
                return Err(SysError::ERANGE);
            }
            let mut manager = SYSV_SEM_MANAGER.lock();
            let set = manager
                .sets
                .get_mut(&semid)
                .filter(|set| set.namespace_id == namespace_id)
                .ok_or(SysError::EIDRM)?;
            if set.values.len() != count {
                return Err(SysError::EIDRM);
            }
            if !sem_access_allowed(set, true) {
                return Err(SysError::EACCES);
            }
            for (slot, value) in set.values.iter_mut().zip(values.iter()) {
                *slot = *value as i32;
            }
            set.last_pid
                .fill(current_task().unwrap().namespace_pid() as i32);
            set.ctime = get_current_time_sec() as u64;
            for table in manager.undo.values_mut() {
                table.retain(|(id, _), _| *id != semid);
            }
            Ok(0)
        }
        IPC_STAT | SEM_STAT | SEM_STAT_ANY => {
            if cmd != SEM_STAT_ANY && !sem_access_allowed(set, false) {
                return Err(SysError::EACCES);
            }
            let ds = LinuxSemidDs64 {
                sem_perm: LinuxIpcPerm64 {
                    key: set.perm.key,
                    uid: set.perm.uid,
                    gid: set.perm.gid,
                    cuid: set.perm.cuid,
                    cgid: set.perm.cgid,
                    mode: set.perm.mode as u32,
                    seq: set.perm.seq,
                    ..LinuxIpcPerm64::default()
                },
                sem_otime: set.otime,
                sem_ctime: set.ctime,
                sem_nsems: set.values.len() as u64,
                ..LinuxSemidDs64::default()
            };
            drop(manager);
            write_val(arg, ds)?;
            if cmd == SEM_STAT || cmd == SEM_STAT_ANY {
                Ok(semid as isize)
            } else {
                Ok(0)
            }
        }
        IPC_SET => {
            if !sem_owner_or_admin(set) {
                return Err(SysError::EPERM);
            }
            drop(manager);
            let incoming = read_val::<LinuxSemidDs64>(arg)?;
            let task = current_task().unwrap();
            let caller_uid = task.euid() as u32;
            let caller_gid = task.egid() as u32;
            let privileged =
                task.euid() == 0 || task.has_capability(crate::task::cap::CapSet::SysAdmin);
            if !privileged
                && (incoming.sem_perm.uid != caller_uid
                    || (incoming.sem_perm.gid != caller_gid
                        && !task.in_supplementary_group(incoming.sem_perm.gid)))
            {
                return Err(SysError::EPERM);
            }
            let mut manager = SYSV_SEM_MANAGER.lock();
            let set = manager
                .sets
                .get_mut(&semid)
                .filter(|set| set.namespace_id == namespace_id)
                .ok_or(SysError::EIDRM)?;
            if !sem_owner_or_admin(set) {
                return Err(SysError::EPERM);
            }
            set.perm.uid = incoming.sem_perm.uid;
            set.perm.gid = incoming.sem_perm.gid;
            set.perm.mode = incoming.sem_perm.mode as u16 & 0o777;
            set.ctime = get_current_time_sec() as u64;
            Ok(0)
        }
        _ => Err(SysError::EINVAL),
    }
}

enum SemAttempt {
    Applied(Vec<(usize, i32)>),
    Blocked { index: usize, wait_zero: bool },
}

fn try_sem_operations(
    set: &mut SysvSemSet,
    operations: &[SemBuf],
    visible_pid: i32,
    semid: i32,
    current_undo: &BTreeMap<(i32, usize), i32>,
) -> Result<SemAttempt, SysError> {
    let mut candidate = set.values.clone();
    let mut undo_updates = BTreeMap::<usize, i32>::new();
    for operation in operations {
        let index = operation.sem_num as usize;
        let value = candidate.get_mut(index).ok_or(SysError::EFBIG)?;
        if operation.sem_op < 0 {
            let amount = -(operation.sem_op as i32);
            if *value < amount {
                return Ok(SemAttempt::Blocked {
                    index,
                    wait_zero: false,
                });
            }
            *value -= amount;
        } else if operation.sem_op == 0 {
            if *value != 0 {
                return Ok(SemAttempt::Blocked {
                    index,
                    wait_zero: true,
                });
            }
        } else {
            *value = value
                .checked_add(operation.sem_op as i32)
                .ok_or(SysError::ERANGE)?;
            if *value > SEMVMX {
                return Err(SysError::ERANGE);
            }
        }
        if operation.sem_flg & SEM_UNDO != 0 && operation.sem_op != 0 {
            let previous = undo_updates
                .get(&index)
                .copied()
                .or_else(|| current_undo.get(&(semid, index)).copied())
                .unwrap_or(0);
            let adjusted = previous
                .checked_sub(operation.sem_op as i32)
                .ok_or(SysError::ERANGE)?;
            if adjusted.unsigned_abs() > SEMVMX as u32 {
                return Err(SysError::ERANGE);
            }
            undo_updates.insert(index, adjusted);
        }
    }
    set.values = candidate;
    for operation in operations {
        set.last_pid[operation.sem_num as usize] = visible_pid;
    }
    set.otime = get_current_time_sec() as u64;
    Ok(SemAttempt::Applied(undo_updates.into_iter().collect()))
}

fn clear_wait_counter(
    manager: &mut SysvSemManager,
    namespace_id: u64,
    semid: i32,
    wait: (usize, bool),
) {
    let Some(set) = manager
        .sets
        .get_mut(&semid)
        .filter(|set| set.namespace_id == namespace_id)
    else {
        return;
    };
    let counters = if wait.1 {
        &mut set.wait_zero
    } else {
        &mut set.wait_nonzero
    };
    if let Some(counter) = counters.get_mut(wait.0) {
        *counter = counter.saturating_sub(1);
    }
}

pub async fn sys_semtimedop(
    semid: i32,
    sops: usize,
    nsops: usize,
    timeout_ptr: usize,
) -> SysResult {
    if nsops == 0 || nsops > 500 {
        return Err(SysError::EINVAL);
    }
    let operations = reader_slice::<SemBuf>(sops, nsops)?.to_ref().to_vec();
    if operations
        .iter()
        .any(|op| op.sem_flg & !(IPC_NOWAIT | SEM_UNDO) != 0)
    {
        return Err(SysError::EINVAL);
    }
    let deadline = if timeout_ptr == 0 {
        None
    } else {
        let timeout = read_val::<TimeSpec>(timeout_ptr)?;
        if !timeout.is_valid() {
            return Err(SysError::EINVAL);
        }
        let duration: core::time::Duration = timeout.into();
        Some(get_current_time_duration() + duration)
    };
    let pid = current_task().unwrap().pid() as i32;
    let visible_pid = current_task().unwrap().namespace_pid() as i32;
    let namespace_id = current_task().unwrap().ipc_namespace().id();
    let needs_alter = operations.iter().any(|operation| operation.sem_op != 0);
    let needs_read = operations.iter().any(|operation| operation.sem_op == 0);
    let no_wait = operations
        .iter()
        .any(|operation| operation.sem_flg & IPC_NOWAIT != 0);
    let mut registered_wait: Option<(usize, bool)> = None;
    let mut slept = false;
    loop {
        {
            let mut manager = SYSV_SEM_MANAGER.lock();
            if let Some(wait) = registered_wait.take() {
                clear_wait_counter(&mut manager, namespace_id, semid, wait);
            }
            let undo_snapshot = manager.undo.get(&pid).cloned().unwrap_or_default();
            let attempt = {
                let set = manager
                    .sets
                    .get_mut(&semid)
                    .filter(|set| set.namespace_id == namespace_id)
                    .ok_or(if slept {
                        SysError::EIDRM
                    } else {
                        SysError::EINVAL
                    })?;
                if (needs_read && !sem_access_allowed(set, false))
                    || (needs_alter && !sem_access_allowed(set, true))
                {
                    return Err(SysError::EACCES);
                }
                try_sem_operations(set, &operations, visible_pid, semid, &undo_snapshot)?
            };
            match attempt {
                SemAttempt::Applied(updates) => {
                    if !updates.is_empty() {
                        let table = manager.undo.entry(pid).or_default();
                        for (index, adjustment) in updates {
                            if adjustment == 0 {
                                table.remove(&(semid, index));
                            } else {
                                table.insert((semid, index), adjustment);
                            }
                        }
                        if table.is_empty() {
                            manager.undo.remove(&pid);
                        }
                    }
                    return Ok(0);
                }
                SemAttempt::Blocked { index, wait_zero } => {
                    if no_wait || deadline.map_or(false, |end| get_current_time_duration() >= end) {
                        return Err(SysError::EAGAIN);
                    }
                    let set = manager
                        .sets
                        .get_mut(&semid)
                        .filter(|set| set.namespace_id == namespace_id)
                        .expect("SysV semaphore vanished while manager lock held");
                    let counter = if wait_zero {
                        &mut set.wait_zero[index]
                    } else {
                        &mut set.wait_nonzero[index]
                    };
                    *counter = counter.checked_add(1).ok_or(SysError::EOVERFLOW)?;
                    registered_wait = Some((index, wait_zero));
                }
            }
        }
        slept = true;
        if crate::task::signal::interruptible_await(yield_now())
            .await
            .is_err()
        {
            let mut manager = SYSV_SEM_MANAGER.lock();
            if let Some(wait) = registered_wait.take() {
                clear_wait_counter(&mut manager, namespace_id, semid, wait);
            }
            return Err(SysError::EINTR);
        }
    }
}

/// Apply and discard one process's SEM_UNDO table exactly once, when its last
/// thread exits. Missing/removed sets are ignored as required by IPC_RMID.
pub fn sem_process_exit(pid: i32, visible_pid: i32, namespace_id: u64) {
    let mut manager = SYSV_SEM_MANAGER.lock();
    let Some(adjustments) = manager.undo.remove(&pid) else {
        return;
    };
    for ((semid, index), adjustment) in adjustments {
        let Some(set) = manager
            .sets
            .get_mut(&semid)
            .filter(|set| set.namespace_id == namespace_id)
        else {
            continue;
        };
        let Some(value) = set.values.get_mut(index) else {
            continue;
        };
        *value = value.saturating_add(adjustment).clamp(0, SEMVMX);
        set.last_pid[index] = visible_pid;
        set.otime = get_current_time_sec() as u64;
    }
}

/// Destroy the SysV name/id tables when the final reference to an IPC
/// namespace disappears.
pub fn ipc_namespace_exit(namespace_id: u64) {
    let msg_wakers = {
        let mut manager = SYSV_MSG_MANAGER.lock();
        let ids: Vec<i32> = manager
            .queues
            .iter()
            .filter(|(_, queue)| queue.namespace_id == namespace_id)
            .map(|(id, _)| *id)
            .collect();
        let mut wakers = Vec::new();
        for id in ids {
            if let Some(queue) = manager.queues.remove(&id) {
                wakers.extend(queue.waiter_wakers(true));
                wakers.extend(queue.waiter_wakers(false));
            }
        }
        manager
            .key_to_id
            .retain(|(owner, _), _| *owner != namespace_id);
        wakers
    };
    wake_sysv_waiters(msg_wakers);

    {
        let mut manager = SYSV_SEM_MANAGER.lock();
        let removed_ids: alloc::collections::BTreeSet<i32> = manager
            .sets
            .iter()
            .filter(|(_, set)| set.namespace_id == namespace_id)
            .map(|(id, _)| *id)
            .collect();
        manager.sets.retain(|id, _| !removed_ids.contains(id));
        manager
            .key_to_id
            .retain(|(owner, _), _| *owner != namespace_id);
        for undo in manager.undo.values_mut() {
            undo.retain(|(semid, _), _| !removed_ids.contains(semid));
        }
        manager.undo.retain(|_, undo| !undo.is_empty());
    }
    SHM_MANAGER.destroy_namespace(namespace_id);
}
