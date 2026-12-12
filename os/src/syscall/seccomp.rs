//! Seccomp classic-BPF verifier and execution engine.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use hal::trap::TrapContextHal;

use crate::fs::tmpfs::{
    dentry::TmpDentry,
    inode::{EmptyFile, TmpSysInode},
};
use crate::fs::vfs::{
    file::{File, FileShared, PollEvents},
    inode::InodeMode,
    Dentry,
};
use crate::fs::OpenFlags;
use crate::signal::{SigInfo, SIGSYS};
use crate::sync::mutex::{SpinNoIrqLock, SpinSmpLock};
use crate::syscall::uaccess::{fd_file, read_val, reader_slice, write_val};
use crate::syscall::{SysError, SysResult};
use crate::task::cap::CapSet;
use crate::task::fs::{FdFlags, FdInfo};
use crate::task::{current_task, task::TaskBlock};

pub const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
pub const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
pub const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
pub const SECCOMP_RET_TRACE: u32 = 0x7ff0_0000;
pub const SECCOMP_RET_LOG: u32 = 0x7ffc_0000;
pub const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
pub const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
const SECCOMP_RET_ACTION_FULL: u32 = 0xffff_0000;
const SECCOMP_RET_DATA: u32 = 0x0000_ffff;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFProg {
    len: u16,
    _pad: [u8; 6],
    filter: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SeccompData {
    nr: i32,
    arch: u32,
    instruction_pointer: u64,
    args: [u64; 6],
}

const _: () = {
    assert!(core::mem::size_of::<SockFilter>() == 8);
    assert!(core::mem::size_of::<SockFProg>() == 16);
    assert!(core::mem::size_of::<SeccompData>() == 64);
};

#[repr(C)]
#[derive(Clone, Copy)]
struct SeccompNotification {
    id: u64,
    pid: u32,
    flags: u32,
    data: SeccompData,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SeccompNotificationResponse {
    id: u64,
    value: i64,
    error: i32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SeccompNotificationAddFd {
    id: u64,
    flags: u32,
    srcfd: u32,
    newfd: u32,
    newfd_flags: u32,
}

const _: () = {
    assert!(core::mem::size_of::<SeccompNotification>() == 80);
    assert!(core::mem::size_of::<SeccompNotificationResponse>() == 24);
};

struct PendingNotification {
    notification: SeccompNotification,
    target: Weak<TaskBlock>,
    response: SpinNoIrqLock<Option<SeccompNotificationResponse>>,
    response_waker: crate::net::waker::WakerCell,
}

struct SeccompListenerState {
    next_id: AtomicU64,
    queue: SpinNoIrqLock<VecDeque<Arc<PendingNotification>>>,
    pending: SpinNoIrqLock<BTreeMap<u64, Arc<PendingNotification>>>,
    recv_waker: crate::net::waker::WakerCell,
    closed: AtomicBool,
}

pub struct SeccompListener {
    inner: FileShared,
    state: Arc<SeccompListenerState>,
}

impl SeccompListenerState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            queue: SpinNoIrqLock::new(VecDeque::new()),
            pending: SpinNoIrqLock::new(BTreeMap::new()),
            recv_waker: crate::net::waker::WakerCell::new(),
            closed: AtomicBool::new(false),
        })
    }

    async fn submit(&self, target: &Arc<TaskBlock>, data: SeccompData) -> SeccompDecision {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).max(1);
        let pending = Arc::new(PendingNotification {
            notification: SeccompNotification {
                id,
                pid: target.pid() as u32,
                flags: 0,
                data,
            },
            target: Arc::downgrade(target),
            response: SpinNoIrqLock::new(None),
            response_waker: crate::net::waker::WakerCell::new(),
        });
        // Closing the final listener fd and publishing a new notification are
        // serialized by the queue lock.  A filter may retain this shared
        // state after the file endpoint is gone, but it can never enqueue work
        // behind the close drain.
        {
            let mut queue = self.queue.lock();
            if self.closed.load(Ordering::Acquire) {
                return SeccompDecision::Value(-SysError::ENOSYS.code());
            }
            queue.push_back(pending.clone());
        }
        self.recv_waker.wake();

        loop {
            if let Some(response) = pending.response.lock().take() {
                if response.flags & 1 != 0 {
                    return SeccompDecision::Allow;
                }
                return if response.error != 0 {
                    SeccompDecision::Value(response.error as isize)
                } else {
                    SeccompDecision::Value(response.value as isize)
                };
            }
            if target.exit_requested() {
                self.pending.lock().remove(&id);
                return SeccompDecision::Value(-SysError::EINTR.code());
            }
            let waker = crate::utils::async_utils::get_waker().await;
            pending.response_waker.register(&waker);
            if pending.response.lock().is_some() {
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
        }
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Keep queue -> pending as the global lock order.  receive() uses the
        // same order while committing a successfully copied notification.
        let mut queued = self.queue.lock();
        let mut pending = self.pending.lock();
        for notification in queued.drain(..).chain(pending.values().cloned()) {
            *notification.response.lock() = Some(SeccompNotificationResponse {
                id: notification.notification.id,
                value: 0,
                error: -(SysError::ENOSYS.code() as i32),
                flags: 0,
            });
            notification.response_waker.wake();
        }
        pending.clear();
        self.recv_waker.wake();
    }
}

impl SeccompListener {
    fn new() -> Arc<Self> {
        let dentry = TmpDentry::new("seccomp-notify", None);
        dentry.set_inode(TmpSysInode::new(InodeMode::FILE, Arc::new(EmptyFile {})));
        Arc::new(Self {
            inner: FileShared {
                dentry,
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(OpenFlags::O_RDWR),
            },
            state: SeccompListenerState::new(),
        })
    }

    async fn receive(&self, address: usize) -> SysResult {
        loop {
            let snapshot = {
                let mut queue = self.state.queue.lock();
                while let Some(notification) = queue.front() {
                    if notification
                        .target
                        .upgrade()
                        .is_none_or(|task| task.exit_requested())
                    {
                        queue.pop_front();
                        continue;
                    }
                    break;
                }
                queue.front().map(|entry| entry.notification)
            };
            if let Some(snapshot) = snapshot {
                // Never hold an IRQ-disabling queue lock while touching user
                // memory.  Concurrent receivers may copy the same head, but
                // only the receiver that still observes that ID at commit may
                // consume it; losers retry and overwrite their output with a
                // different notification before returning success.
                write_val(address, snapshot)?;
                let mut queue = self.state.queue.lock();
                if queue
                    .front()
                    .is_none_or(|entry| entry.notification.id != snapshot.id)
                {
                    continue;
                }
                let mut pending = self.state.pending.lock();
                let Some(notification) = queue.pop_front() else {
                    continue;
                };
                pending.insert(snapshot.id, notification);
                return Ok(0);
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            let waker = crate::utils::async_utils::get_waker().await;
            self.state.recv_waker.register(&waker);
            if !self.state.queue.lock().is_empty() {
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
        }
    }

    fn respond(&self, address: usize) -> SysResult {
        const CONTINUE: u32 = 1;
        let response = read_val::<SeccompNotificationResponse>(address)?;
        if response.flags & !CONTINUE != 0
            || response.flags & CONTINUE != 0 && (response.error != 0 || response.value != 0)
            || response.error > 0
            || response.error < -(4095i32)
        {
            return Err(SysError::EINVAL);
        }
        let notification = self
            .state
            .pending
            .lock()
            .remove(&response.id)
            .ok_or(SysError::ENOENT)?;
        *notification.response.lock() = Some(response);
        notification.response_waker.wake();
        Ok(0)
    }

    fn id_valid(&self, address: usize) -> SysResult {
        let id = read_val::<u64>(address)?;
        // Do not hold pending while acquiring queue; close/receive use the
        // opposite queue -> pending order.
        let queued = self
            .state
            .queue
            .lock()
            .iter()
            .any(|entry| entry.notification.id == id);
        if queued || self.state.pending.lock().contains_key(&id) {
            Ok(0)
        } else {
            Err(SysError::ENOENT)
        }
    }

    fn add_fd(&self, address: usize) -> SysResult {
        const SETFD: u32 = 1;
        const SEND: u32 = 1 << 1;
        let request = read_val::<SeccompNotificationAddFd>(address)?;
        if request.flags & !(SETFD | SEND) != 0
            || request.newfd_flags & !(OpenFlags::O_CLOEXEC.bits() as u32) != 0
        {
            return Err(SysError::EINVAL);
        }

        let supervisor = current_task().ok_or(SysError::ESRCH)?.clone();
        let source = supervisor.with_fd_table(|table| table.get_fd_info(request.srcfd as usize))?;
        let entry = source.with_flags(
            if request.newfd_flags & OpenFlags::O_CLOEXEC.bits() as u32 != 0 {
                FdFlags::CLOEXEC
            } else {
                FdFlags::empty()
            },
        );
        let notification = self
            .state
            .pending
            .lock()
            .get(&request.id)
            .cloned()
            .ok_or(SysError::ENOENT)?;
        let target = notification.target.upgrade().ok_or(SysError::ENOENT)?;
        if target.exit_requested() {
            return Err(SysError::ENOENT);
        }
        if request.flags & SETFD != 0 {
            target.with_mut_fd_table(|table| table.reserve_specific_fd(request.newfd as usize))?;
        } else {
            target.with_mut_fd_table(|table| table.reserve_additional_fds(1))?;
        }
        // The pending-map lock is the notification transaction lock.  It
        // serializes ADDFD with SEND/close from lookup through fd-table commit;
        // consequently no path can remove the notification after the target
        // table changed and turn a successful injection into ENOENT.
        let (installed, retired, completed) = {
            let mut notifications = self.state.pending.lock();
            let current = notifications
                .get(&request.id)
                .cloned()
                .ok_or(SysError::ENOENT)?;
            if !Arc::ptr_eq(&current, &notification) {
                return Err(SysError::ENOENT);
            }
            if target.exit_requested() {
                return Err(SysError::ENOENT);
            }
            let (installed, retired) = if request.flags & SETFD != 0 {
                let requested = request.newfd as usize;
                let retired =
                    target.with_mut_fd_table(|table| table.install_replacing(requested, entry))?;
                (requested, retired)
            } else {
                let mut entry = Some(entry);
                let installed =
                    target.with_mut_fd_table(|table| table.alloc_and_install(&mut entry))?;
                drop(entry);
                (installed, None)
            };
            let completed = if request.flags & SEND != 0 {
                notifications.remove(&request.id)
            } else {
                None
            };
            (installed, retired, completed)
        };
        // A replaced file can run filesystem/socket finalizers; never drop it
        // while either the target fd-table or notification lock is held.
        drop(retired);

        if let Some(owned) = completed {
            *owned.response.lock() = Some(SeccompNotificationResponse {
                id: request.id,
                value: installed as i64,
                error: 0,
                flags: 0,
            });
            owned.response_waker.wake();
        }
        Ok(installed as isize)
    }
}

impl Drop for SeccompListener {
    fn drop(&mut self) {
        self.state.close();
    }
}

#[async_trait]
impl File for SeccompListener {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }
    fn readable(&self) -> bool {
        !self.state.queue.lock().is_empty()
    }
    fn writable(&self) -> bool {
        true
    }
    async fn read(&self, _buffer: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    async fn write(&self, _buffer: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if events.contains(PollEvents::IN) && self.readable() {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }
    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        if events.contains(PollEvents::IN) {
            self.state.recv_waker.register(waker);
        }
        self.base_poll(events).await
    }
}

pub struct SeccompFilter {
    program: Vec<SockFilter>,
    // Filters outlive the listener file description.  They retain only the
    // shared state, never the file endpoint whose Drop closes that state.
    listener: Option<Arc<SeccompListenerState>>,
}

impl SeccompFilter {
    fn verify(
        program: Vec<SockFilter>,
        listener: Option<Arc<SeccompListenerState>>,
    ) -> Result<Self, SysError> {
        if program.is_empty() || program.len() > 4096 {
            return Err(SysError::EINVAL);
        }
        for (pc, instruction) in program.iter().enumerate() {
            let remaining = program.len() - pc - 1;
            match instruction.code {
                // LD/LDX immediate, packet length and scratch memory.
                0x00 | 0x01 | 0x60 | 0x61 | 0x80 | 0x81 | 0x02 | 0x03 => {
                    if matches!(instruction.code, 0x60 | 0x61 | 0x02 | 0x03) && instruction.k >= 16
                    {
                        return Err(SysError::EINVAL);
                    }
                }
                // Absolute W/H/B loads from struct seccomp_data.
                0x20 | 0x28 | 0x30 => {
                    let width = match instruction.code {
                        0x20 => 4,
                        0x28 => 2,
                        _ => 1,
                    };
                    if instruction.k as usize + width > core::mem::size_of::<SeccompData>()
                        || (width == 4 && instruction.k & 3 != 0)
                        || (width == 2 && instruction.k & 1 != 0)
                    {
                        return Err(SysError::EINVAL);
                    }
                }
                // ALU K/X; division/modulo by an immediate zero is invalid.
                code if code & 0x07 == 0x04 => {
                    let op = code & 0xf0;
                    if !matches!(
                        op,
                        0x00 | 0x10 | 0x20 | 0x30 | 0x40 | 0x50 | 0x60 | 0x70 | 0x80 | 0x90 | 0xa0
                    ) {
                        return Err(SysError::EINVAL);
                    }
                    if matches!(op, 0x30 | 0x90) && code & 0x08 == 0 && instruction.k == 0 {
                        return Err(SysError::EINVAL);
                    }
                }
                // JA has one forward offset; conditional jumps have jt/jf.
                code if code & 0x07 == 0x05 => {
                    let op = code & 0xf0;
                    if op == 0x00 {
                        if instruction.k as usize >= remaining {
                            return Err(SysError::EINVAL);
                        }
                    } else if matches!(op, 0x10 | 0x20 | 0x30 | 0x40) {
                        if instruction.jt as usize >= remaining
                            || instruction.jf as usize >= remaining
                        {
                            return Err(SysError::EINVAL);
                        }
                    } else {
                        return Err(SysError::EINVAL);
                    }
                }
                // RET K / RET A, TAX / TXA.
                0x06 | 0x16 | 0x07 | 0x87 => {}
                _ => return Err(SysError::EINVAL),
            }
        }
        if !program
            .last()
            .is_some_and(|instruction| matches!(instruction.code, 0x06 | 0x16))
        {
            return Err(SysError::EINVAL);
        }
        Ok(Self { program, listener })
    }

    fn execute(&self, data: &SeccompData) -> u32 {
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (data as *const SeccompData).cast::<u8>(),
                core::mem::size_of::<SeccompData>(),
            )
        };
        let mut accumulator = 0u32;
        let mut index = 0u32;
        let mut memory = [0u32; 16];
        let mut pc = 0usize;
        while let Some(instruction) = self.program.get(pc) {
            let source = if instruction.code & 0x08 != 0 {
                index
            } else {
                instruction.k
            };
            match instruction.code {
                0x00 => accumulator = instruction.k,
                0x01 => index = instruction.k,
                0x60 => accumulator = memory[instruction.k as usize],
                0x61 => index = memory[instruction.k as usize],
                0x80 => accumulator = bytes.len() as u32,
                0x81 => index = bytes.len() as u32,
                0x02 => memory[instruction.k as usize] = accumulator,
                0x03 => memory[instruction.k as usize] = index,
                0x20 => {
                    accumulator = u32::from_ne_bytes(
                        bytes[instruction.k as usize..instruction.k as usize + 4]
                            .try_into()
                            .unwrap(),
                    )
                }
                0x28 => {
                    accumulator = u16::from_ne_bytes(
                        bytes[instruction.k as usize..instruction.k as usize + 2]
                            .try_into()
                            .unwrap(),
                    ) as u32
                }
                0x30 => accumulator = bytes[instruction.k as usize] as u32,
                code if code & 0x07 == 0x04 => {
                    accumulator = match code & 0xf0 {
                        0x00 => accumulator.wrapping_add(source),
                        0x10 => accumulator.wrapping_sub(source),
                        0x20 => accumulator.wrapping_mul(source),
                        0x30 => accumulator.checked_div(source).unwrap_or(0),
                        0x40 => accumulator | source,
                        0x50 => accumulator & source,
                        0x60 => accumulator.wrapping_shl(source & 31),
                        0x70 => accumulator.wrapping_shr(source & 31),
                        0x80 => 0u32.wrapping_sub(accumulator),
                        0x90 => accumulator.checked_rem(source).unwrap_or(0),
                        0xa0 => accumulator ^ source,
                        _ => return SECCOMP_RET_KILL_PROCESS,
                    };
                }
                code if code & 0x07 == 0x05 => {
                    let offset = match code & 0xf0 {
                        0x00 => instruction.k as usize,
                        0x10 => {
                            (if accumulator == source {
                                instruction.jt
                            } else {
                                instruction.jf
                            }) as usize
                        }
                        0x20 => {
                            (if accumulator > source {
                                instruction.jt
                            } else {
                                instruction.jf
                            }) as usize
                        }
                        0x30 => {
                            (if accumulator >= source {
                                instruction.jt
                            } else {
                                instruction.jf
                            }) as usize
                        }
                        0x40 => {
                            (if accumulator & source != 0 {
                                instruction.jt
                            } else {
                                instruction.jf
                            }) as usize
                        }
                        _ => return SECCOMP_RET_KILL_PROCESS,
                    };
                    pc += offset;
                }
                0x06 => return instruction.k,
                0x16 => return accumulator,
                0x07 => index = accumulator,
                0x87 => accumulator = index,
                _ => return SECCOMP_RET_KILL_PROCESS,
            }
            pc += 1;
        }
        SECCOMP_RET_KILL_PROCESS
    }
}

fn action_priority(action: u32) -> u8 {
    match action & SECCOMP_RET_ACTION_FULL {
        SECCOMP_RET_KILL_PROCESS => 0,
        SECCOMP_RET_KILL_THREAD => 1,
        SECCOMP_RET_TRAP => 2,
        SECCOMP_RET_ERRNO => 3,
        SECCOMP_RET_USER_NOTIF => 4,
        SECCOMP_RET_TRACE => 5,
        SECCOMP_RET_LOG => 6,
        SECCOMP_RET_ALLOW => 7,
        _ => 0,
    }
}

#[cfg(target_arch = "riscv64")]
const AUDIT_ARCH: u32 = 0xc000_00f3;
#[cfg(target_arch = "loongarch64")]
const AUDIT_ARCH: u32 = 0xc000_0102;

pub enum SeccompDecision {
    Allow,
    Errno(isize),
    Value(isize),
    Trace(usize),
    Trap(usize),
    KillThread,
    KillProcess,
}

/// Serializes filter-tree comparison and publication for both ordinary and
/// TSYNC installs.  Without one common transaction lock, two callers can each
/// pass the group precheck and publish A/B in opposite orders on different
/// threads, permanently splitting the seccomp policy of one thread group.
static SECCOMP_INSTALL_LOCK: SpinSmpLock<()> = SpinSmpLock::new(());

fn same_filter_chain(left: &[Arc<SeccompFilter>], right: &[Arc<SeccompFilter>]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| Arc::ptr_eq(left, right))
}

/// Inherit a filter chain and make a new task visible to its thread group in
/// the same transaction used by TSYNC.  Either the new thread joins before the
/// TSYNC snapshot and is updated there, or it joins afterwards and clones the
/// already-updated parent chain.
pub(crate) fn inherit_filters_and_publish(
    parent: &Arc<TaskBlock>,
    child: &Arc<TaskBlock>,
    publish: impl FnOnce() -> Result<(), SysError>,
) -> Result<(), SysError> {
    let _install_guard = SECCOMP_INSTALL_LOCK.lock();
    *child.seccomp_filters.lock() = parent.seccomp_filters.lock().clone();
    let mode = parent.seccomp_mode();
    child.set_seccomp_mode(mode);
    publish()?;
    crate::syscall::misc::publish_seccomp_mode(child, mode as usize);
    Ok(())
}

pub async fn evaluate(task: &Arc<TaskBlock>, syscall: usize, args: &[usize; 6]) -> SeccompDecision {
    let data = SeccompData {
        nr: syscall as i32,
        arch: AUDIT_ARCH,
        instruction_pointer: *task.get_trap_cx().sepc() as u64,
        args: (*args).map(|value| value as u64),
    };
    // Copy the Arc chain before evaluation so a USER_NOTIF wait never carries
    // the non-Send spin guard across an await point.
    let filters = task.seccomp_filters.lock().clone();
    let mut selected = SECCOMP_RET_ALLOW;
    let mut selected_listener = None;
    for filter in filters.iter().rev() {
        let candidate = filter.execute(&data);
        if action_priority(candidate) < action_priority(selected) {
            selected = candidate;
            selected_listener = filter.listener.clone();
        }
    }
    let decision = match selected & SECCOMP_RET_ACTION_FULL {
        SECCOMP_RET_ALLOW | SECCOMP_RET_LOG => SeccompDecision::Allow,
        SECCOMP_RET_ERRNO => {
            SeccompDecision::Errno((selected & SECCOMP_RET_DATA).min(4095) as isize)
        }
        SECCOMP_RET_TRACE => SeccompDecision::Trace((selected & SECCOMP_RET_DATA) as usize),
        SECCOMP_RET_TRAP => SeccompDecision::Trap((selected & SECCOMP_RET_DATA) as usize),
        SECCOMP_RET_USER_NOTIF => {
            return match selected_listener {
                Some(listener) => listener.submit(task, data).await,
                None => SeccompDecision::Value(-SysError::ENOSYS.code()),
            };
        }
        SECCOMP_RET_KILL_THREAD => SeccompDecision::KillThread,
        _ => SeccompDecision::KillProcess,
    };
    decision
}

fn install_filter(program_pointer: usize, flags: usize) -> SysResult {
    const TSYNC: usize = 1 << 0;
    const LOG: usize = 1 << 1;
    const SPEC_ALLOW: usize = 1 << 2;
    const NEW_LISTENER: usize = 1 << 3;
    const TSYNC_ESRCH: usize = 1 << 4;
    const WAIT_KILLABLE_RECV: usize = 1 << 5;
    const SUPPORTED: usize =
        TSYNC | LOG | SPEC_ALLOW | NEW_LISTENER | TSYNC_ESRCH | WAIT_KILLABLE_RECV;
    if flags & !SUPPORTED != 0 {
        return Err(SysError::EINVAL);
    }
    if flags & NEW_LISTENER != 0 && flags & TSYNC != 0
        || flags & WAIT_KILLABLE_RECV != 0 && flags & NEW_LISTENER == 0
    {
        return Err(SysError::EINVAL);
    }
    if program_pointer == 0 {
        return Err(SysError::EFAULT);
    }
    let current = current_task().ok_or(SysError::ESRCH)?.clone();
    if !crate::syscall::misc::no_new_privs(&current)
        && current.euid() != 0
        && !current.has_capability(CapSet::SysAdmin)
    {
        return Err(SysError::EACCES);
    }
    if current.seccomp_mode() == 1 {
        return Err(SysError::EINVAL);
    }
    let descriptor = read_val::<SockFProg>(program_pointer)?;
    let count = descriptor.len as usize;
    if count == 0 || descriptor.filter == 0 {
        return Err(SysError::EINVAL);
    }
    let listener = (flags & NEW_LISTENER != 0).then(SeccompListener::new);
    let listener_state = listener.as_ref().map(|listener| listener.state.clone());
    let view = reader_slice::<SockFilter>(descriptor.filter, count)?;
    let filter = Arc::new(SeccompFilter::verify(
        view.to_ref().to_vec(),
        listener_state,
    )?);
    drop(view);

    let targets = if flags & TSYNC != 0 {
        current.with_thread_group(|group| group.iter().collect::<Vec<_>>())
    } else {
        alloc::vec![current.clone()]
    };

    // From here through publication, every filter installation is serialized.
    // User memory and verifier work are deliberately complete before taking
    // the lock, and no await is reachable inside the transaction.
    let _install_guard = SECCOMP_INSTALL_LOCK.lock();
    let current_chain = current.seccomp_filters.lock().clone();
    if flags & NEW_LISTENER != 0 && current_chain.iter().any(|filter| filter.listener.is_some()) {
        return Err(SysError::EBUSY);
    }
    if flags & TSYNC != 0 {
        for target in &targets {
            let target_chain = target.seccomp_filters.lock();
            if !same_filter_chain(&current_chain, &target_chain) {
                // Linux returns the first thread ID whose filter tree cannot
                // be synchronized.  Report it in the caller's PID namespace.
                let visible = current
                    .pid_namespace()
                    .visible_id(target.tid())
                    .unwrap_or(target.tid());
                return Ok(visible as isize);
            }
        }
    }
    for target in &targets {
        let chain = target.seccomp_filters.lock();
        let total = chain.iter().map(|entry| entry.program.len()).sum::<usize>();
        if total.saturating_add(filter.program.len()) > 32768 {
            return Err(SysError::ENOMEM);
        }
    }
    let listener_fd = if let Some(listener) = listener {
        let mut pending = Some(FdInfo::new(listener, FdFlags::CLOEXEC));
        let result = current.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
        drop(pending);
        Some(result?)
    } else {
        None
    };
    for target in &targets {
        let mut chain = target.seccomp_filters.lock();
        chain.push(filter.clone());
        target.set_seccomp_mode(2);
        crate::syscall::misc::publish_seccomp_mode(target, 2);
    }
    Ok(listener_fd.map_or(0, |fd| fd as isize))
}

pub fn sys_seccomp(operation: usize, flags: usize, args: usize) -> SysResult {
    const SET_MODE_STRICT: usize = 0;
    const SET_MODE_FILTER: usize = 1;
    const GET_ACTION_AVAIL: usize = 2;
    const GET_NOTIF_SIZES: usize = 3;
    match operation {
        SET_MODE_STRICT => {
            if flags != 0 || args != 0 {
                return Err(SysError::EINVAL);
            }
            crate::syscall::misc::sys_prctl(22, 1, 0, 0, 0)
        }
        SET_MODE_FILTER => install_filter(args, flags),
        GET_ACTION_AVAIL => {
            if flags != 0 {
                return Err(SysError::EINVAL);
            }
            let action = read_val::<u32>(args)? & SECCOMP_RET_ACTION_FULL;
            if matches!(
                action,
                SECCOMP_RET_KILL_THREAD
                    | SECCOMP_RET_KILL_PROCESS
                    | SECCOMP_RET_TRAP
                    | SECCOMP_RET_ERRNO
                    | SECCOMP_RET_TRACE
                    | SECCOMP_RET_USER_NOTIF
                    | SECCOMP_RET_LOG
                    | SECCOMP_RET_ALLOW
            ) {
                Ok(0)
            } else {
                Err(SysError::EOPNOTSUPP)
            }
        }
        GET_NOTIF_SIZES => {
            if flags != 0 {
                return Err(SysError::EINVAL);
            }
            #[repr(C)]
            struct Sizes {
                notification: u16,
                response: u16,
                data: u16,
            }
            write_val(
                args,
                Sizes {
                    notification: 80,
                    response: 24,
                    data: core::mem::size_of::<SeccompData>() as u16,
                },
            )?;
            Ok(0)
        }
        _ => Err(SysError::EINVAL),
    }
}

pub fn is_listener_fd(fd: usize) -> bool {
    fd_file(fd)
        .ok()
        .and_then(|file| file.downcast_arc::<SeccompListener>().ok())
        .is_some()
}

pub async fn listener_ioctl(fd: usize, command: usize, argument: usize) -> SysResult {
    const NOTIF_RECV: usize = 0xc050_2100;
    const NOTIF_SEND: usize = 0xc018_2101;
    const NOTIF_ID_VALID: usize = 0x4008_2102;
    const NOTIF_ADDFD: usize = 0x4018_2103;
    let listener = fd_file(fd)?
        .downcast_arc::<SeccompListener>()
        .map_err(|_| SysError::ENOTTY)?;
    match command {
        NOTIF_RECV => listener.receive(argument).await,
        NOTIF_SEND => listener.respond(argument),
        NOTIF_ID_VALID => listener.id_valid(argument),
        NOTIF_ADDFD => listener.add_fd(argument),
        _ => Err(SysError::ENOTTY),
    }
}

pub fn deliver_trap(task: &Arc<TaskBlock>, syscall: usize, data: usize) {
    task.recv_sigs(SigInfo {
        si_signo: SIGSYS,
        si_code: 1,
        si_errno: data as i32,
        si_call_addr: *task.get_trap_cx().sepc(),
        si_syscall: syscall as i32,
        si_arch: AUDIT_ARCH,
        ..SigInfo::default()
    });
}
