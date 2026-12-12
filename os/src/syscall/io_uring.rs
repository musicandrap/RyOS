//! Linux io_uring core ABI.
//!
//! Ring pages are backed by a sparse tmpfs inode.  Userspace maps the three
//! standard offsets with MAP_SHARED and the kernel consumes the very same page
//! cache pages, so SQ/CQ ownership follows Linux's acquire/release protocol
//! without a shadow-ring copy.

use core::{
    future::poll_fn,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
    task::Poll,
    time::Duration,
};

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    vec::Vec,
};
use async_trait::async_trait;

use crate::{
    config::PAGE_SIZE,
    fs::{
        tmpfs::{dentry::TmpDentry, inode::TmpInode},
        vfs::{
            dentry::global_find_dentry, file::PollEvents, inode::InodeMode, Dentry, DentryState,
            File, FileShared, Inode,
        },
        OpenFlags,
    },
    mm::vm::PinnedUserPage,
    signal::SigSet,
    sync::mutex::{SpinLock, SpinNoIrqLock},
    task::{
        current_task,
        fs::{FdFlags, FdInfo},
        signal::SignalIntrFut,
    },
    timer::{
        ffi::TimeSpec,
        timed_task::{TimedTaskFut, TimedTaskRes},
    },
    utils::async_utils::{get_waker, DualSelect, SelectSide},
};

use super::{
    fd::EventFd,
    fs::{
        sys_close, sys_fadvise, sys_fallocate, sys_fdatasync, sys_fsync, sys_openat, sys_pread,
        sys_preadv, sys_pwrite, sys_pwritev, sys_read, sys_readv, sys_statx, sys_sync_file_range,
        sys_write, sys_writev,
    },
    mm::sys_madvise,
    net::{
        sys_accept4, sys_connect, sys_recvfrom, sys_recvmsg, sys_sendmsg, sys_sendto, sys_shutdown,
    },
    uaccess::{fd_downcast, fd_file, read_val, reader_slice, write_val, writer, writer_slice},
    SysError, SysResult,
};

pub const IORING_OFF_SQ_RING: usize = 0;
pub const IORING_OFF_CQ_RING: usize = 0x0800_0000;
pub const IORING_OFF_SQES: usize = 0x1000_0000;

const SQ_HEAD: usize = IORING_OFF_SQ_RING;
const SQ_TAIL: usize = IORING_OFF_SQ_RING + 4;
const SQ_MASK: usize = IORING_OFF_SQ_RING + 8;
const SQ_ENTRIES: usize = IORING_OFF_SQ_RING + 12;
const SQ_FLAGS: usize = IORING_OFF_SQ_RING + 16;
const SQ_DROPPED: usize = IORING_OFF_SQ_RING + 20;
const SQ_ARRAY: usize = IORING_OFF_SQ_RING + 24;

const CQ_HEAD: usize = IORING_OFF_CQ_RING;
const CQ_TAIL: usize = IORING_OFF_CQ_RING + 4;
const CQ_MASK: usize = IORING_OFF_CQ_RING + 8;
const CQ_ENTRIES: usize = IORING_OFF_CQ_RING + 12;
const CQ_OVERFLOW: usize = IORING_OFF_CQ_RING + 16;
const CQ_CQES: usize = IORING_OFF_CQ_RING + 32;
const CQ_FLAGS: usize = IORING_OFF_CQ_RING + 24;

const IORING_SQ_CQ_OVERFLOW: u32 = 1 << 1;
const IORING_CQE_F_MORE: u32 = 1 << 1;
const ECANCELED: i32 = 125;

const IORING_POLL_ADD_MULTI: u32 = 1;
const IORING_ASYNC_CANCEL_ALL: u32 = 1;

const IOSQE_FIXED_FILE: u8 = 1;
const IOSQE_IO_LINK: u8 = 1 << 2;
const IOSQE_ASYNC: u8 = 1 << 4;
const IOSQE_CQE_SKIP_SUCCESS: u8 = 1 << 6;
const IOSQE_SUPPORTED: u8 = IOSQE_FIXED_FILE | IOSQE_IO_LINK | IOSQE_ASYNC | IOSQE_CQE_SKIP_SUCCESS;

const IORING_ENTER_GETEVENTS: u32 = 1;
const IORING_ENTER_EXT_ARG: u32 = 1 << 3;

const IORING_SETUP_CQSIZE: u32 = 1 << 3;
const IORING_SETUP_CLAMP: u32 = 1 << 4;
const IORING_SETUP_ATTACH_WQ: u32 = 1 << 5;
const IORING_SETUP_R_DISABLED: u32 = 1 << 6;

const IORING_REGISTER_BUFFERS: u32 = 0;
const IORING_UNREGISTER_BUFFERS: u32 = 1;
const IORING_REGISTER_FILES: u32 = 2;
const IORING_UNREGISTER_FILES: u32 = 3;
const IORING_REGISTER_EVENTFD: u32 = 4;
const IORING_UNREGISTER_EVENTFD: u32 = 5;
const IORING_REGISTER_FILES_UPDATE: u32 = 6;
const IORING_REGISTER_PROBE: u32 = 8;
const IORING_REGISTER_PERSONALITY: u32 = 9;
const IORING_UNREGISTER_PERSONALITY: u32 = 10;
const IORING_REGISTER_ENABLE_RINGS: u32 = 12;
const IORING_REGISTER_EVENTFD_ASYNC: u32 = 7;

const IORING_OP_NOP: u8 = 0;
const IORING_OP_READV: u8 = 1;
const IORING_OP_WRITEV: u8 = 2;
const IORING_OP_FSYNC: u8 = 3;
const IORING_OP_READ_FIXED: u8 = 4;
const IORING_OP_WRITE_FIXED: u8 = 5;
const IORING_OP_POLL_ADD: u8 = 6;
const IORING_OP_POLL_REMOVE: u8 = 7;
const IORING_OP_SYNC_FILE_RANGE: u8 = 8;
const IORING_OP_SENDMSG: u8 = 9;
const IORING_OP_RECVMSG: u8 = 10;
const IORING_OP_TIMEOUT: u8 = 11;
const IORING_OP_TIMEOUT_REMOVE: u8 = 12;
const IORING_OP_ACCEPT: u8 = 13;
const IORING_OP_ASYNC_CANCEL: u8 = 14;
const IORING_OP_LINK_TIMEOUT: u8 = 15;
const IORING_OP_CONNECT: u8 = 16;
const IORING_OP_OPENAT: u8 = 18;
const IORING_OP_CLOSE: u8 = 19;
const IORING_OP_STATX: u8 = 21;
const IORING_OP_READ: u8 = 22;
const IORING_OP_WRITE: u8 = 23;
const IORING_OP_FADVISE: u8 = 24;
const IORING_OP_MADVISE: u8 = 25;
const IORING_OP_SEND: u8 = 26;
const IORING_OP_RECV: u8 = 27;
const IORING_OP_SHUTDOWN: u8 = 34;
const IORING_OP_FALLOCATE: u8 = 17;
const IORING_OP_FTRUNCATE: u8 = 55;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SqRingOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CqRingOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoUringParams {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: SqRingOffsets,
    cq_off: CqRingOffsets,
}

#[derive(Clone, Copy, Default)]
struct Sqe {
    opcode: u8,
    flags: u8,
    fd: i32,
    off: u64,
    addr: u64,
    len: u32,
    op_flags: u32,
    user_data: u64,
    buf_index: u16,
}

#[derive(Default)]
struct Registrations {
    buffers: Vec<RegisteredBuffer>,
    files: Vec<Option<Arc<dyn File>>>,
    eventfd: Option<Arc<EventFd>>,
}

#[derive(Clone)]
struct RegisteredBuffer {
    base: usize,
    len: usize,
    pages: Vec<PinnedUserPage>,
}

impl RegisteredBuffer {
    fn range_offset(&self, address: usize, len: usize) -> Result<usize, SysError> {
        let offset = address.checked_sub(self.base).ok_or(SysError::EFAULT)?;
        if offset.checked_add(len).is_some_and(|end| end <= self.len) {
            Ok(offset)
        } else {
            Err(SysError::EFAULT)
        }
    }

    fn copy_to(&self, offset: usize, mut destination: &mut [u8]) {
        let mut absolute = self.base % PAGE_SIZE + offset;
        while !destination.is_empty() {
            let page_index = absolute / PAGE_SIZE;
            let in_page = absolute % PAGE_SIZE;
            let take = destination.len().min(PAGE_SIZE - in_page);
            self.pages[page_index].copy_to(in_page, &mut destination[..take]);
            destination = &mut destination[take..];
            absolute += take;
        }
    }

    fn copy_from(&self, offset: usize, mut source: &[u8]) {
        let mut absolute = self.base % PAGE_SIZE + offset;
        while !source.is_empty() {
            let page_index = absolute / PAGE_SIZE;
            let in_page = absolute % PAGE_SIZE;
            let take = source.len().min(PAGE_SIZE - in_page);
            self.pages[page_index].copy_from(in_page, &source[..take]);
            source = &source[take..];
            absolute += take;
        }
    }
}

#[derive(Clone, Copy)]
struct Completion {
    user_data: u64,
    result: i32,
    flags: u32,
}

/// State shared by a cancellable request and cancel/remove SQEs.
/// ACTIVE -> COMPLETING is the single ownership hand-off for publishing its CQE;
/// ACTIVE -> CANCELLED wakes the worker, which publishes -ECANCELED exactly once.
struct PendingRequest {
    state: AtomicU8,
    waiter: crate::net::waker::WakerCell,
}

impl PendingRequest {
    const ACTIVE: u8 = 0;
    const CANCELLED: u8 = 1;
    const COMPLETING: u8 = 2;

    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(Self::ACTIVE),
            waiter: crate::net::waker::WakerCell::new(),
        })
    }

    fn cancel(&self) -> bool {
        let cancelled = self
            .state
            .compare_exchange(
                Self::ACTIVE,
                Self::CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        if cancelled {
            self.waiter.wake();
        }
        cancelled
    }

    fn begin_complete(&self) -> bool {
        let completing = self
            .state
            .compare_exchange(
                Self::ACTIVE,
                Self::COMPLETING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        if completing {
            self.waiter.wake();
        }
        completing
    }

    fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::CANCELLED
    }

    fn is_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::ACTIVE
    }
}

/// An io_uring file description.  Dup shares the rings and all registrations.
pub struct IoUringFile {
    inner: FileShared,
    inode: Arc<TmpInode>,
    sq_entries: u32,
    cq_entries: u32,
    sq_ring_len: usize,
    cq_ring_len: usize,
    sqes_len: usize,
    disabled: AtomicBool,
    entering: AtomicBool,
    enter_waiter: crate::net::waker::WakerCell,
    cq_waiter: crate::net::waker::WakerCell,
    registrations: SpinNoIrqLock<Registrations>,
    /// Serializes every kernel CQ producer, including overflow draining.  The
    /// SQ enter gate cannot cover deferred poll/timeout workers, which may
    /// complete concurrently on different CPUs.
    cq_producer: SpinLock<()>,
    overflow: SpinNoIrqLock<VecDeque<Completion>>,
    pending: SpinNoIrqLock<BTreeMap<u64, Vec<Arc<PendingRequest>>>>,
    closing: AtomicBool,
}

struct EnterGuard<'a>(&'a IoUringFile);

impl Drop for EnterGuard<'_> {
    fn drop(&mut self) {
        self.0.entering.store(false, Ordering::Release);
        self.0.enter_waiter.wake();
    }
}

impl IoUringFile {
    fn new(entries: u32, params: &mut IoUringParams) -> Result<Arc<Self>, SysError> {
        let tmp = global_find_dentry("/tmp")?;
        let sb = tmp
            .inode()
            .and_then(|inode| inode.inode_inner().super_block.clone())
            .ok_or(SysError::EOPNOTSUPP)?;
        let inode = TmpInode::new(sb, InodeMode::FILE);
        let dentry = TmpDentry::new("io_uring", None);
        dentry.set_inode(inode.clone());
        dentry.set_state(DentryState::NEGATIVE);

        let cq_entries = if params.flags & IORING_SETUP_CQSIZE != 0 {
            let requested = params.cq_entries;
            if requested < entries || requested > entries.saturating_mul(2) {
                return Err(SysError::EINVAL);
            }
            requested.next_power_of_two()
        } else {
            entries.saturating_mul(2)
        };
        let sq_ring_len = align_page(SQ_ARRAY + entries as usize * 4)?;
        let cq_ring_len = align_page(CQ_CQES + cq_entries as usize * 16 - IORING_OFF_CQ_RING)?;
        let sqes_len = align_page(entries as usize * 64)?;
        let last = IORING_OFF_SQES
            .checked_add(sqes_len)
            .and_then(|end| end.checked_sub(1))
            .ok_or(SysError::EOVERFLOW)?;
        inode
            .clone()
            .cache_write_at(last, &[0])
            .map_err(|_| SysError::ENOMEM)?;

        let ring = Arc::new(Self {
            inner: FileShared {
                dentry,
                offset: core::sync::atomic::AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(OpenFlags::O_RDWR),
            },
            inode,
            sq_entries: entries,
            cq_entries,
            sq_ring_len,
            cq_ring_len,
            sqes_len,
            disabled: AtomicBool::new(params.flags & IORING_SETUP_R_DISABLED != 0),
            entering: AtomicBool::new(false),
            enter_waiter: crate::net::waker::WakerCell::new(),
            cq_waiter: crate::net::waker::WakerCell::new(),
            registrations: SpinNoIrqLock::new(Registrations::default()),
            cq_producer: SpinLock::new(()),
            overflow: SpinNoIrqLock::new(VecDeque::new()),
            pending: SpinNoIrqLock::new(BTreeMap::new()),
            closing: AtomicBool::new(false),
        });
        ring.write_u32(SQ_MASK, entries - 1)?;
        ring.write_u32(SQ_ENTRIES, entries)?;
        ring.write_u32(CQ_MASK, cq_entries - 1)?;
        ring.write_u32(CQ_ENTRIES, cq_entries)?;
        for index in 0..entries {
            ring.write_u32(SQ_ARRAY + index as usize * 4, index)?;
        }

        params.sq_entries = entries;
        params.cq_entries = cq_entries;
        // SUBMIT_STABLE: all SQE-owned inputs are consumed before enter
        // returns; RW_CUR_POS and CQE_SKIP are implemented below.
        params.features = (1 << 2) | (1 << 3) | (1 << 11);
        params.wq_fd = 0;
        params.sq_off = SqRingOffsets {
            head: 0,
            tail: 4,
            ring_mask: 8,
            ring_entries: 12,
            flags: 16,
            dropped: 20,
            array: 24,
            ..Default::default()
        };
        params.cq_off = CqRingOffsets {
            head: 0,
            tail: 4,
            ring_mask: 8,
            ring_entries: 12,
            overflow: 16,
            cqes: 32,
            flags: 24,
            ..Default::default()
        };
        Ok(ring)
    }

    fn read_bytes(&self, offset: usize, bytes: &mut [u8]) -> Result<(), SysError> {
        let got = self
            .inode
            .clone()
            .cache_read_at(offset, bytes)
            .map_err(|_| SysError::EIO)?;
        if got == bytes.len() {
            Ok(())
        } else {
            Err(SysError::EFAULT)
        }
    }

    fn write_bytes(&self, offset: usize, bytes: &[u8]) -> Result<(), SysError> {
        let put = self
            .inode
            .clone()
            .cache_write_at(offset, bytes)
            .map_err(|_| SysError::EIO)?;
        if put == bytes.len() {
            Ok(())
        } else {
            Err(SysError::ENOMEM)
        }
    }

    fn read_u32(&self, offset: usize) -> Result<u32, SysError> {
        let mut bytes = [0u8; 4];
        self.read_bytes(offset, &mut bytes)?;
        Ok(u32::from_ne_bytes(bytes))
    }

    fn write_u32(&self, offset: usize, value: u32) -> Result<(), SysError> {
        self.write_bytes(offset, &value.to_ne_bytes())
    }

    fn read_sqe(&self, index: u32) -> Result<Sqe, SysError> {
        if index >= self.sq_entries {
            return Err(SysError::EINVAL);
        }
        let mut raw = [0u8; 64];
        self.read_bytes(IORING_OFF_SQES + index as usize * 64, &mut raw)?;
        Ok(Sqe {
            opcode: raw[0],
            flags: raw[1],
            fd: i32::from_ne_bytes(raw[4..8].try_into().unwrap()),
            off: u64::from_ne_bytes(raw[8..16].try_into().unwrap()),
            addr: u64::from_ne_bytes(raw[16..24].try_into().unwrap()),
            len: u32::from_ne_bytes(raw[24..28].try_into().unwrap()),
            op_flags: u32::from_ne_bytes(raw[28..32].try_into().unwrap()),
            user_data: u64::from_ne_bytes(raw[32..40].try_into().unwrap()),
            buf_index: u16::from_ne_bytes(raw[40..42].try_into().unwrap()),
        })
    }

    fn write_cqe_at(&self, tail: u32, completion: Completion) -> Result<(), SysError> {
        let slot = tail & (self.cq_entries - 1);
        let offset = CQ_CQES + slot as usize * 16;
        self.write_bytes(offset, &completion.user_data.to_ne_bytes())?;
        self.write_bytes(offset + 8, &completion.result.to_ne_bytes())?;
        self.write_bytes(offset + 12, &completion.flags.to_ne_bytes())?;
        core::sync::atomic::fence(Ordering::Release);
        self.write_u32(CQ_TAIL, tail.wrapping_add(1))
    }

    /// Move deferred CQEs into slots userspace has released.  CQ_OVERFLOW is a
    /// cumulative Linux ABI counter; the overflow flag is cleared only after
    /// the kernel-side queue is empty.
    /// Caller must hold `cq_producer`.  Keeping this helper non-locking lets a
    /// direct producer drain old overflow entries and publish its own CQE in
    /// one indivisible producer transaction.
    fn flush_overflow_locked(&self) -> Result<(), SysError> {
        let head = self.read_u32(CQ_HEAD)?;
        let mut tail = self.read_u32(CQ_TAIL)?;
        let mut overflow = self.overflow.lock();
        while tail.wrapping_sub(head) < self.cq_entries {
            let Some(completion) = overflow.front().copied() else {
                break;
            };
            self.write_cqe_at(tail, completion)?;
            overflow.pop_front();
            tail = tail.wrapping_add(1);
        }
        if overflow.is_empty() {
            let flags = self.read_u32(CQ_FLAGS)? & !IORING_SQ_CQ_OVERFLOW;
            self.write_u32(CQ_FLAGS, flags)?;
        }
        Ok(())
    }

    fn push_cqe(&self, user_data: u64, result: i32, flags: u32) -> Result<bool, SysError> {
        let completion = Completion {
            user_data,
            result,
            flags,
        };
        let (published, eventfd) = {
            let _producer = self.cq_producer.lock();
            let positions = self
                .flush_overflow_locked()
                .and_then(|()| Ok((self.read_u32(CQ_HEAD)?, self.read_u32(CQ_TAIL)?)));
            let published = match positions {
                Ok((head, tail)) if tail.wrapping_sub(head) < self.cq_entries => {
                    if self.write_cqe_at(tail, completion).is_ok() {
                        true
                    } else {
                        // The request has already transitioned to COMPLETING;
                        // retain its only completion in kernel memory so a
                        // transient backing error cannot retire it invisibly.
                        self.overflow.lock().push_back(completion);
                        let _ = self.read_u32(CQ_FLAGS).and_then(|value| {
                            self.write_u32(CQ_FLAGS, value | IORING_SQ_CQ_OVERFLOW)
                        });
                        false
                    }
                }
                Ok((_head, _tail)) => {
                    // Queue first, then update the advisory ABI counters.  A
                    // failed metadata write must never lose the completion.
                    self.overflow.lock().push_back(completion);
                    false
                }
                Err(_) => {
                    self.overflow.lock().push_back(completion);
                    false
                }
            };
            if !published {
                let overflow = self.read_u32(CQ_OVERFLOW)?.wrapping_add(1);
                self.write_u32(CQ_OVERFLOW, overflow)?;
                let cq_flags = self.read_u32(CQ_FLAGS)? | IORING_SQ_CQ_OVERFLOW;
                self.write_u32(CQ_FLAGS, cq_flags)?;
            }
            (published, self.registrations.lock().eventfd.clone())
        };
        // Waking can synchronously enter the scheduler; eventfd signalling can
        // wake another task as well.  Neither operation belongs in the CQ
        // producer critical section.
        self.cq_waiter.wake();
        if let Some(eventfd) = eventfd {
            let _ = eventfd.signal(1);
        }
        Ok(published)
    }

    fn available_cqes(&self) -> Result<u32, SysError> {
        let _producer = self.cq_producer.lock();
        self.flush_overflow_locked()?;
        Ok(self
            .read_u32(CQ_TAIL)?
            .wrapping_sub(self.read_u32(CQ_HEAD)?))
    }

    fn register_pending(&self, user_data: u64, request: Arc<PendingRequest>) {
        self.pending
            .lock()
            .entry(user_data)
            .or_default()
            .push(request);
    }

    fn retire_pending(&self, user_data: u64, request: &Arc<PendingRequest>) {
        let mut pending = self.pending.lock();
        let Some(requests) = pending.get_mut(&user_data) else {
            return;
        };
        requests.retain(|candidate| !Arc::ptr_eq(candidate, request));
        if requests.is_empty() {
            pending.remove(&user_data);
        }
    }

    fn cancel_requests(&self, user_data: u64, all: bool) -> usize {
        let candidates: Vec<_> = self
            .pending
            .lock()
            .get(&user_data)
            .into_iter()
            .flat_map(|requests| requests.iter())
            .filter(|request| request.is_active())
            .take(if all { usize::MAX } else { 1 })
            .cloned()
            .collect();
        candidates
            .into_iter()
            .filter(|request| request.cancel())
            .count()
    }

    fn cancel_all(&self) {
        self.closing.store(true, Ordering::Release);
        let pending: Vec<_> = self
            .pending
            .lock()
            .values()
            .flat_map(|requests| requests.iter().cloned())
            .collect();
        for request in pending {
            request.cancel();
        }
        self.cq_waiter.wake();
        self.enter_waiter.wake();
    }

    fn finish_pending(&self, user_data: u64, request: &Arc<PendingRequest>, result: i32) {
        let publish = if request.begin_complete() {
            result
        } else if request.is_cancelled() {
            -ECANCELED
        } else {
            return;
        };
        let _ = self.push_cqe(user_data, publish, 0);
        self.retire_pending(user_data, request);
    }

    fn spawn_poll(
        self: &Arc<Self>,
        sqe: Sqe,
        file: Arc<dyn File>,
    ) -> Result<Arc<PendingRequest>, SysError> {
        if sqe.len & !IORING_POLL_ADD_MULTI != 0 {
            return Err(SysError::EINVAL);
        }
        let multishot = sqe.len & IORING_POLL_ADD_MULTI != 0;
        let interest = PollEvents::from_bits_truncate(sqe.op_flags as i16);
        if interest.is_empty() {
            return Err(SysError::EINVAL);
        }
        let request = PendingRequest::new();
        self.register_pending(sqe.user_data, request.clone());
        let ring = Arc::downgrade(self);
        let worker_request = request.clone();
        crate::task::schedule::spawn_kernel_task(async move {
            let result = 'request: loop {
                if worker_request.is_cancelled() || ring.strong_count() == 0 {
                    break 'request -ECANCELED;
                }
                // Register both cancellation and the underlying fd before
                // taking the readiness snapshot.  Once this task suspends,
                // either source can therefore schedule it without a lost
                // wakeup window.
                let waker = get_waker().await;
                worker_request.waiter.register(&waker);
                let ready = file.poll_with_waker(interest, &waker).await;
                if !ready.is_empty() {
                    if !multishot {
                        break 'request ready.bits() as i32;
                    }
                    let Some(owner) = ring.upgrade() else {
                        break 'request -ECANCELED;
                    };
                    if worker_request.is_cancelled() {
                        break 'request -ECANCELED;
                    }
                    let _ = owner.push_cqe(sqe.user_data, ready.bits() as i32, IORING_CQE_F_MORE);
                    drop(owner);

                    // A level-ready descriptor must not generate CQEs merely
                    // because the worker gets polled again.  Rearm both the fd
                    // and cancellation sources, then sleep until a real source
                    // wake occurs.  Pipes explicitly retain this waker even
                    // while ready, so a subsequent producer transition is not
                    // lost; sockets/eventfd already provide that contract.
                    let waker = get_waker().await;
                    worker_request.waiter.register(&waker);
                    let _ = file.poll_with_waker(interest, &waker).await;
                    if worker_request.is_cancelled() || ring.strong_count() == 0 {
                        break 'request -ECANCELED;
                    }
                    crate::utils::async_utils::suspend_now().await;
                    continue;
                }
                crate::utils::async_utils::suspend_now().await;
            };
            if let Some(ring) = ring.upgrade() {
                ring.finish_pending(sqe.user_data, &worker_request, result);
            }
        });
        Ok(request)
    }

    fn spawn_timeout(
        self: &Arc<Self>,
        sqe: Sqe,
        duration: Duration,
        completion_target: u32,
    ) -> Result<Arc<PendingRequest>, SysError> {
        let start_tail = self.read_u32(CQ_TAIL)?;
        let request = PendingRequest::new();
        self.register_pending(sqe.user_data, request.clone());
        let ring = Arc::downgrade(self);
        let worker_request = request.clone();
        crate::task::schedule::spawn_kernel_task(async move {
            // TimedTaskFut owns a 'static future.  Give the poll closure its
            // own handles so the originals remain available for completion
            // publication after the wait resolves.
            let wait_request = worker_request.clone();
            let wait_ring = ring.clone();
            let wait = poll_fn(move |cx| {
                wait_request.waiter.register(cx.waker());
                let Some(ring) = wait_ring.upgrade() else {
                    return Poll::Ready(());
                };
                ring.cq_waiter.register(cx.waker());
                if wait_request.is_cancelled() || ring.closing.load(Ordering::Acquire) {
                    return Poll::Ready(());
                }
                if completion_target != 0
                    && ring
                        .read_u32(CQ_TAIL)
                        .is_ok_and(|tail| tail.wrapping_sub(start_tail) >= completion_target)
                {
                    return Poll::Ready(());
                }
                Poll::Pending
            });
            let result = match TimedTaskFut::new(duration, wait).await {
                TimedTaskRes::TimedOut => -(SysError::ETIME as i32),
                TimedTaskRes::OK(()) if worker_request.is_cancelled() => -ECANCELED,
                TimedTaskRes::OK(()) => 0,
            };
            if let Some(ring) = ring.upgrade() {
                ring.finish_pending(sqe.user_data, &worker_request, result);
            }
        });
        Ok(request)
    }

    fn spawn_link_timeout(
        self: &Arc<Self>,
        sqe: Sqe,
        duration: Duration,
        linked: Arc<PendingRequest>,
    ) -> Arc<PendingRequest> {
        let request = PendingRequest::new();
        self.register_pending(sqe.user_data, request.clone());
        let ring = Arc::downgrade(self);
        let worker_request = request.clone();
        crate::task::schedule::spawn_kernel_task(async move {
            let wait_request = worker_request.clone();
            let wait_linked = linked.clone();
            let wait_ring = ring.clone();
            let linked_done = poll_fn(move |cx| {
                wait_request.waiter.register(cx.waker());
                wait_linked.waiter.register(cx.waker());
                if wait_request.is_cancelled()
                    || wait_ring.strong_count() == 0
                    || !wait_linked.is_active()
                {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            let result = match TimedTaskFut::new(duration, linked_done).await {
                TimedTaskRes::TimedOut => {
                    linked.cancel();
                    -(SysError::ETIME as i32)
                }
                TimedTaskRes::OK(()) => -ECANCELED,
            };
            if let Some(ring) = ring.upgrade() {
                ring.finish_pending(sqe.user_data, &worker_request, result);
            }
        });
        request
    }

    fn parse_timeout(sqe: Sqe) -> Result<Duration, SysError> {
        const IORING_TIMEOUT_ABS: u32 = 1;
        const IORING_TIMEOUT_REALTIME: u32 = 1 << 3;
        if sqe.addr == 0
            || sqe.op_flags & !(IORING_TIMEOUT_ABS | IORING_TIMEOUT_REALTIME) != 0
            || sqe.op_flags & IORING_TIMEOUT_REALTIME != 0
        {
            return Err(SysError::EINVAL);
        }
        let timeout = read_val::<TimeSpec>(sqe.addr as usize)?;
        if !timeout.is_valid() {
            return Err(SysError::EINVAL);
        }
        let value: Duration = timeout.into();
        if sqe.op_flags & IORING_TIMEOUT_ABS != 0 {
            Ok(value.saturating_sub(crate::timer::get_current_time_duration()))
        } else {
            Ok(value)
        }
    }

    async fn acquire_enter(&self) -> EnterGuard<'_> {
        poll_fn(|cx| {
            if self
                .entering
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                Poll::Ready(EnterGuard(self))
            } else {
                self.enter_waiter.register(cx.waker());
                Poll::Pending
            }
        })
        .await
    }

    fn resolve_fd(&self, sqe: Sqe) -> Result<usize, SysError> {
        if sqe.flags & IOSQE_FIXED_FILE == 0 {
            return usize::try_from(sqe.fd).map_err(|_| SysError::EBADF);
        }
        let registrations = self.registrations.lock();
        let file = registrations
            .files
            .get(usize::try_from(sqe.fd).map_err(|_| SysError::EBADF)?)
            .and_then(Clone::clone)
            .ok_or(SysError::EBADF)?;
        let task = current_task().unwrap().clone();
        let mut pending = Some(FdInfo::new(file, FdFlags::empty()));
        let result = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
        drop(pending);
        result
    }

    fn resolve_file(&self, sqe: Sqe) -> Result<Arc<dyn File>, SysError> {
        if sqe.flags & IOSQE_FIXED_FILE == 0 {
            return fd_file(usize::try_from(sqe.fd).map_err(|_| SysError::EBADF)?);
        }
        self.registrations
            .lock()
            .files
            .get(usize::try_from(sqe.fd).map_err(|_| SysError::EBADF)?)
            .and_then(Clone::clone)
            .ok_or(SysError::EBADF)
    }

    fn fixed_buffer(&self, sqe: Sqe) -> Result<(RegisteredBuffer, usize), SysError> {
        let buffer = self
            .registrations
            .lock()
            .buffers
            .get(sqe.buf_index as usize)
            .cloned()
            .ok_or(SysError::EFAULT)?;
        let offset = buffer.range_offset(sqe.addr as usize, sqe.len as usize)?;
        Ok((buffer, offset))
    }

    async fn execute_fixed(
        &self,
        sqe: Sqe,
        file: &Arc<dyn File>,
        buffer: &RegisteredBuffer,
        buffer_offset: usize,
    ) -> Result<isize, SysError> {
        if sqe.len == 0 {
            return Ok(0);
        }
        if sqe.opcode == IORING_OP_READ_FIXED {
            if file.flags().contains(OpenFlags::O_WRONLY) {
                return Err(SysError::EBADF);
            }
            if matches!(file.inode(), Ok(node) if node.inode_type().is_dir()) {
                return Err(SysError::EISDIR);
            }
            crate::syscall::fd::fanotify_access_permission(file).await?;
        } else if !file
            .flags()
            .intersects(OpenFlags::O_WRONLY | OpenFlags::O_RDWR)
        {
            return Err(SysError::EBADF);
        }
        const CHUNK: usize = 64 * 1024;
        let mut staging = super::uaccess::try_kernel_bytes((sqe.len as usize).min(CHUNK))?;
        let positional = sqe.off != u64::MAX;
        let _position_guard = if positional {
            None
        } else if let Some(lock) = file.position_lock() {
            Some(lock.lock().await)
        } else {
            None
        };
        if sqe.opcode == IORING_OP_WRITE_FIXED
            && matches!(file.inode(), Ok(node) if node.inode_type().is_file())
        {
            let write_start = if positional {
                usize::try_from(sqe.off).map_err(|_| SysError::EINVAL)?
            } else if file.flags().contains(OpenFlags::O_APPEND) {
                file.size()
            } else {
                file.pos()
            };
            let write_end = write_start
                .checked_add(sqe.len as usize)
                .ok_or(SysError::EFBIG)?;
            let task = current_task().ok_or(SysError::ESRCH)?.clone();
            let limit =
                crate::syscall::misc::task_rlimit(&task, crate::syscall::misc::Resource::FSIZE)
                    .rlim_cur;
            if limit != crate::syscall::misc::RLIM_INFINITY && write_end > limit {
                task.recv_sigs(crate::signal::SigInfo {
                    si_signo: crate::signal::SIGXFSZ,
                    si_code: crate::signal::SigInfo::KERNEL,
                    si_pid: Some(task.pid()),
                    ..crate::signal::SigInfo::default()
                });
                return Err(SysError::EFBIG);
            }
        }
        let mut done = 0usize;
        while done < sqe.len as usize {
            let want = (sqe.len as usize - done).min(staging.len());
            let transferred = if sqe.opcode == IORING_OP_READ_FIXED {
                let got = if positional {
                    let position = usize::try_from(sqe.off)
                        .ok()
                        .and_then(|base| base.checked_add(done))
                        .ok_or(SysError::EINVAL)?;
                    file.read_at(position, &mut staging[..want]).await
                } else if _position_guard.is_some() {
                    let position = file.pos();
                    match file.read_at(position, &mut staging[..want]).await {
                        Ok(got) => {
                            file.set_pos(position.checked_add(got).ok_or(SysError::EOVERFLOW)?);
                            Ok(got)
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    file.read(&mut staging[..want]).await
                };
                let got = match got {
                    Ok(got) => got,
                    Err(_) if done != 0 => break,
                    Err(error) => return Err(error),
                };
                buffer.copy_from(buffer_offset + done, &staging[..got]);
                got
            } else {
                buffer.copy_to(buffer_offset + done, &mut staging[..want]);
                let put = if positional {
                    let position = usize::try_from(sqe.off)
                        .ok()
                        .and_then(|base| base.checked_add(done))
                        .ok_or(SysError::EINVAL)?;
                    file.write_at(position, &staging[..want]).await
                } else if _position_guard.is_some() {
                    let position = if file.flags().contains(OpenFlags::O_APPEND) {
                        file.size()
                    } else {
                        file.pos()
                    };
                    match file.write_at(position, &staging[..want]).await {
                        Ok(put) => {
                            file.set_pos(position.checked_add(put).ok_or(SysError::EFBIG)?);
                            Ok(put)
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    file.write(&staging[..want]).await
                };
                match put {
                    Ok(put) => put,
                    Err(SysError::EPIPE) => {
                        let task = current_task().ok_or(SysError::ESRCH)?.clone();
                        task.recv_sigs(crate::signal::SigInfo {
                            si_signo: crate::signal::SIGPIPE,
                            si_code: crate::signal::SigInfo::KERNEL,
                            si_pid: Some(task.pid()),
                            ..crate::signal::SigInfo::default()
                        });
                        if done != 0 {
                            break;
                        }
                        return Err(SysError::EPIPE);
                    }
                    Err(_) if done != 0 => break,
                    Err(error) => return Err(error),
                }
            };
            if transferred == 0 {
                break;
            }
            done += transferred;
            if transferred < want {
                break;
            }
        }
        if done != 0 {
            if sqe.opcode == IORING_OP_READ_FIXED {
                crate::syscall::fd::notify_inotify_accessed(file);
                crate::syscall::fd::notify_fanotify_file(file, crate::syscall::fd::FAN_ACCESS);
            } else {
                crate::syscall::fd::notify_inotify_modified(file);
                crate::syscall::fd::notify_fanotify_file(file, crate::syscall::fd::FAN_MODIFY);
            }
        }
        Ok(done as isize)
    }

    async fn execute(&self, sqe: Sqe) -> i32 {
        let fd = match self.resolve_fd(sqe) {
            Ok(fd) => fd,
            Err(_error)
                if matches!(
                    sqe.opcode,
                    IORING_OP_NOP | IORING_OP_OPENAT | IORING_OP_MADVISE
                ) =>
            {
                0
            }
            Err(error) => return -(error as i32),
        };
        if sqe.flags & IOSQE_FIXED_FILE != 0 && sqe.opcode == IORING_OP_CLOSE {
            let _ = sys_close(fd);
            return -(SysError::EOPNOTSUPP as i32);
        }
        if matches!(sqe.opcode, IORING_OP_READ_FIXED | IORING_OP_WRITE_FIXED) {
            let result = match self
                .fixed_buffer(sqe)
                .and_then(|(buffer, offset)| Ok((buffer, offset, fd_file(fd)?)))
            {
                Ok((buffer, offset, file)) => self.execute_fixed(sqe, &file, &buffer, offset).await,
                Err(error) => Err(error),
            };
            if sqe.flags & IOSQE_FIXED_FILE != 0 {
                let _ = sys_close(fd);
            }
            return result.map_or_else(|error| -(error as i32), |value| value as i32);
        }
        let result = match sqe.opcode {
            IORING_OP_NOP => Ok(0),
            IORING_OP_READ => {
                if sqe.off == u64::MAX {
                    sys_read(fd, sqe.addr as usize, sqe.len as usize).await
                } else {
                    sys_pread(fd, sqe.addr as usize, sqe.len as usize, sqe.off as usize).await
                }
            }
            IORING_OP_WRITE => {
                if sqe.off == u64::MAX {
                    sys_write(fd, sqe.addr as usize, sqe.len as usize).await
                } else {
                    sys_pwrite(fd, sqe.addr as usize, sqe.len as usize, sqe.off as usize).await
                }
            }
            IORING_OP_READV => {
                if sqe.off == u64::MAX {
                    sys_readv(fd, sqe.addr as usize, sqe.len as usize).await
                } else {
                    sys_preadv(fd, sqe.addr as usize, sqe.len as usize, sqe.off as usize).await
                }
            }
            IORING_OP_WRITEV => {
                if sqe.off == u64::MAX {
                    sys_writev(fd, sqe.addr as usize, sqe.len as usize).await
                } else {
                    sys_pwritev(fd, sqe.addr as usize, sqe.len as usize, sqe.off as usize).await
                }
            }
            IORING_OP_FSYNC if sqe.op_flags & 1 != 0 => sys_fdatasync(fd).await,
            IORING_OP_FSYNC => sys_fsync(fd).await,
            IORING_OP_SYNC_FILE_RANGE => {
                sys_sync_file_range(fd, sqe.off as isize, sqe.len as isize, sqe.op_flags).await
            }
            IORING_OP_SENDMSG => sys_sendmsg(fd, sqe.addr as usize, sqe.op_flags as usize).await,
            IORING_OP_RECVMSG => sys_recvmsg(fd, sqe.addr as usize, sqe.op_flags as usize).await,
            IORING_OP_ACCEPT => {
                sys_accept4(
                    fd,
                    sqe.addr as usize,
                    sqe.off as usize,
                    sqe.op_flags as usize,
                )
                .await
            }
            IORING_OP_CONNECT => sys_connect(fd, sqe.addr as usize, sqe.off as usize).await,
            IORING_OP_FALLOCATE => {
                sys_fallocate(fd, sqe.op_flags as i32, sqe.off as usize, sqe.len as usize)
            }
            IORING_OP_FADVISE => {
                sys_fadvise(fd, sqe.off as usize, sqe.len as usize, sqe.op_flags as i32)
            }
            IORING_OP_MADVISE => sys_madvise(
                (sqe.addr as usize).into(),
                sqe.len as usize,
                sqe.op_flags as i32,
            ),
            IORING_OP_SEND => {
                sys_sendto(
                    fd,
                    sqe.addr as usize,
                    sqe.len as usize,
                    sqe.op_flags as usize,
                    0,
                    0,
                )
                .await
            }
            IORING_OP_RECV => {
                sys_recvfrom(
                    fd,
                    sqe.addr as usize,
                    sqe.len as usize,
                    sqe.op_flags as usize,
                    0,
                    0,
                )
                .await
            }
            IORING_OP_SHUTDOWN => sys_shutdown(fd, sqe.len as usize),
            IORING_OP_OPENAT => {
                sys_openat(fd as isize, sqe.addr as *const u8, sqe.op_flags, sqe.len)
            }
            IORING_OP_CLOSE => sys_close(fd),
            IORING_OP_STATX => sys_statx(
                fd as isize,
                sqe.addr as *const u8,
                sqe.op_flags as i32,
                sqe.len,
                (sqe.off as usize).into(),
            ),
            IORING_OP_FTRUNCATE => super::fs::sys_ftruncate(fd, sqe.off as usize),
            _ => Err(SysError::EOPNOTSUPP),
        };
        let encoded = match result {
            Ok(value) => value as i32,
            Err(error) => -(error as i32),
        };
        if sqe.flags & IOSQE_FIXED_FILE != 0 {
            // resolve_fd installed a temporary descriptor which shares the
            // registered open-file description.  Retire only that descriptor;
            // the registered Arc and its shared file position remain alive.
            let _ = sys_close(fd);
        }
        encoded
    }

    async fn submit(self: &Arc<Self>, requested: u32) -> Result<u32, SysError> {
        let _guard = self.acquire_enter().await;
        core::sync::atomic::fence(Ordering::Acquire);
        let head = self.read_u32(SQ_HEAD)?;
        let tail = self.read_u32(SQ_TAIL)?;
        let available = tail.wrapping_sub(head).min(self.sq_entries);
        let count = requested.min(available);
        let mut consumed = 0u32;
        let mut cancel_chain = false;
        let mut linked_pending: Option<Arc<PendingRequest>> = None;
        while consumed < count {
            let array_slot = head.wrapping_add(consumed) & (self.sq_entries - 1);
            let sqe_index = self.read_u32(SQ_ARRAY + array_slot as usize * 4)?;
            let sqe = match self.read_sqe(sqe_index) {
                Ok(sqe) => sqe,
                Err(_) => {
                    self.write_u32(SQ_DROPPED, self.read_u32(SQ_DROPPED)?.wrapping_add(1))?;
                    consumed += 1;
                    continue;
                }
            };
            let was_cancelled = cancel_chain;
            let mut deferred = false;
            let result = if sqe.flags & !IOSQE_SUPPORTED != 0 {
                -(SysError::EINVAL as i32)
            } else if was_cancelled {
                -ECANCELED
            } else if linked_pending.is_some() && sqe.opcode != IORING_OP_LINK_TIMEOUT {
                linked_pending.take().unwrap().cancel();
                -(SysError::EOPNOTSUPP as i32)
            } else {
                match sqe.opcode {
                    IORING_OP_POLL_ADD => {
                        if sqe.flags & IOSQE_CQE_SKIP_SUCCESS != 0 {
                            -(SysError::EOPNOTSUPP as i32)
                        } else {
                            match self
                                .resolve_file(sqe)
                                .and_then(|file| self.spawn_poll(sqe, file))
                            {
                                Ok(request) => {
                                    deferred = true;
                                    if sqe.flags & IOSQE_IO_LINK != 0 {
                                        linked_pending = Some(request);
                                    }
                                    0
                                }
                                Err(error) => -(error as i32),
                            }
                        }
                    }
                    IORING_OP_TIMEOUT => match Self::parse_timeout(sqe)
                        .and_then(|duration| self.spawn_timeout(sqe, duration, sqe.len))
                    {
                        Ok(_) => {
                            deferred = true;
                            0
                        }
                        Err(error) => -(error as i32),
                    },
                    IORING_OP_LINK_TIMEOUT => {
                        match (linked_pending.take(), Self::parse_timeout(sqe)) {
                            (Some(linked), Ok(duration)) => {
                                self.spawn_link_timeout(sqe, duration, linked);
                                deferred = true;
                                0
                            }
                            (None, _) => -(SysError::EINVAL as i32),
                            (_, Err(error)) => -(error as i32),
                        }
                    }
                    IORING_OP_POLL_REMOVE | IORING_OP_TIMEOUT_REMOVE => {
                        if sqe.op_flags != 0 {
                            -(SysError::EOPNOTSUPP as i32)
                        } else if self.cancel_requests(sqe.addr, false) != 0 {
                            0
                        } else {
                            -(SysError::ENOENT as i32)
                        }
                    }
                    IORING_OP_ASYNC_CANCEL => {
                        if sqe.op_flags & !IORING_ASYNC_CANCEL_ALL != 0 {
                            -(SysError::EOPNOTSUPP as i32)
                        } else {
                            let cancelled = self.cancel_requests(
                                sqe.addr,
                                sqe.op_flags & IORING_ASYNC_CANCEL_ALL != 0,
                            );
                            if cancelled == 0 {
                                -(SysError::ENOENT as i32)
                            } else if sqe.op_flags & IORING_ASYNC_CANCEL_ALL != 0 {
                                cancelled as i32
                            } else {
                                0
                            }
                        }
                    }
                    _ => self.execute(sqe).await,
                }
            };
            let failed = result < 0;
            if !deferred && (failed || sqe.flags & IOSQE_CQE_SKIP_SUCCESS == 0) {
                let _ = self.push_cqe(sqe.user_data, result, 0)?;
            }
            let links_next = sqe.flags & IOSQE_IO_LINK != 0;
            cancel_chain = if was_cancelled {
                links_next
            } else {
                failed && links_next
            };
            consumed += 1;
        }
        if let Some(unpaired) = linked_pending.take() {
            // An IO_LINK request may complete normally without a following
            // LINK_TIMEOUT.  Keeping it alive is correct; only the local
            // bookkeeping reference is discarded here.
            drop(unpaired);
        }
        core::sync::atomic::fence(Ordering::Release);
        self.write_u32(SQ_HEAD, head.wrapping_add(consumed))?;
        Ok(consumed)
    }

    pub fn validate_mmap(&self, offset: usize, len: usize, shared: bool) -> Result<(), SysError> {
        if !shared {
            return Err(SysError::EINVAL);
        }
        let expected = match offset {
            IORING_OFF_SQ_RING => self.sq_ring_len,
            IORING_OFF_CQ_RING => self.cq_ring_len,
            IORING_OFF_SQES => self.sqes_len,
            _ => return Err(SysError::EINVAL),
        };
        if len == 0 || len > expected {
            return Err(SysError::EINVAL);
        }
        Ok(())
    }
}

#[async_trait]
impl File for IoUringFile {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }
    fn readable(&self) -> bool {
        true
    }
    fn writable(&self) -> bool {
        true
    }
    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    async fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SysError> {
        self.inode
            .clone()
            .cache_read_at(offset, buf)
            .map_err(|_| SysError::EIO)
    }
    async fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        self.inode
            .clone()
            .cache_write_at(offset, buf)
            .map_err(|_| SysError::EIO)
    }
}

impl Drop for IoUringFile {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

fn align_page(value: usize) -> Result<usize, SysError> {
    value
        .checked_add(crate::config::PAGE_SIZE - 1)
        .map(|value| value & !(crate::config::PAGE_SIZE - 1))
        .filter(|value| *value != 0)
        .ok_or(SysError::EOVERFLOW)
}

fn install_file(file: Arc<dyn File>, fd_flags: FdFlags) -> SysResult {
    let task = current_task().unwrap().clone();
    let mut pending = Some(FdInfo::new(file, fd_flags));
    let result = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
    drop(pending);
    result.map(|fd| fd as isize)
}

pub fn sys_io_uring_setup(entries: u32, params_ptr: usize) -> SysResult {
    if entries == 0 || params_ptr == 0 {
        return Err(SysError::EINVAL);
    }
    drop(writer::<IoUringParams>(params_ptr)?);
    let mut params = read_val::<IoUringParams>(params_ptr)?;
    if params.resv != [0; 3]
        || params.sq_entries != 0
        || params.features != 0
        || params.sq_thread_cpu != 0
        || params.sq_thread_idle != 0
        || params.flags & IORING_SETUP_CQSIZE == 0 && params.cq_entries != 0
        || params.flags & IORING_SETUP_ATTACH_WQ == 0 && params.wq_fd != 0
    {
        return Err(SysError::EINVAL);
    }
    const SUPPORTED: u32 = IORING_SETUP_CQSIZE | IORING_SETUP_CLAMP | IORING_SETUP_R_DISABLED;
    if params.flags & !SUPPORTED != 0 {
        return Err(SysError::EINVAL);
    }
    let mut entries = entries;
    const MAX_ENTRIES: u32 = 32768;
    if entries > MAX_ENTRIES {
        if params.flags & IORING_SETUP_CLAMP == 0 {
            return Err(SysError::EINVAL);
        }
        entries = MAX_ENTRIES;
    }
    entries = entries.next_power_of_two();
    let ring = IoUringFile::new(entries, &mut params)?;
    // Linux creates an io_uring descriptor close-on-exec unconditionally.
    let fd = install_file(ring, FdFlags::CLOEXEC)?;
    if let Err(error) = write_val(params_ptr, params) {
        let _ = sys_close(fd as usize);
        return Err(error);
    }
    Ok(fd)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoUringGeteventsArg {
    sigmask: u64,
    sigmask_sz: u32,
    pad: u32,
    ts: u64,
}

async fn wait_cqes(
    ring: &Arc<IoUringFile>,
    minimum: u32,
    temporary_mask: Option<SigSet>,
    timeout: Option<Duration>,
) -> Result<(), SysError> {
    if minimum == 0 || ring.available_cqes()? >= minimum {
        return Ok(());
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let saved_mask = task.with_sig_manager(|manager| manager.blocked_sigs);
    let mut active_mask = temporary_mask.unwrap_or(saved_mask);
    active_mask.remove(SigSet::SIGKILL | SigSet::SIGSTOP);
    if temporary_mask.is_some() {
        task.with_mut_sig_manager(|manager| manager.blocked_sigs = active_mask);
    }
    task.set_interruptable();
    task.set_wake_up_sigs(!active_mask);

    let wait_ring = ring.clone();
    let completion = poll_fn(move |cx| {
        wait_ring.cq_waiter.register(cx.waker());
        match wait_ring.available_cqes() {
            Ok(ready) if ready >= minimum => Poll::Ready(Ok(())),
            Ok(_) if wait_ring.closing.load(Ordering::Acquire) => {
                Poll::Ready(Err(SysError::EBADFD))
            }
            Ok(_) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error)),
        }
    });
    let signal = SignalIntrFut {
        task: task.clone(),
        mask: active_mask,
    };
    let wait = DualSelect::new(completion, signal);
    let outcome = match timeout {
        Some(duration) => match TimedTaskFut::new(duration, wait).await {
            TimedTaskRes::TimedOut => Err(SysError::ETIME),
            TimedTaskRes::OK(SelectSide::Output1(result)) => result,
            TimedTaskRes::OK(SelectSide::Output2(_)) => Err(SysError::EINTR),
        },
        None => match wait.await {
            SelectSide::Output1(result) => result,
            SelectSide::Output2(_) => Err(SysError::EINTR),
        },
    };
    task.set_running();
    if temporary_mask.is_some() {
        task.with_mut_sig_manager(|manager| manager.blocked_sigs = saved_mask);
    }
    outcome
}

pub async fn sys_io_uring_enter(
    fd: usize,
    to_submit: u32,
    min_complete: u32,
    flags: u32,
    sig_or_arg: usize,
    sigsz: usize,
) -> SysResult {
    const ALLOWED: u32 =
        IORING_ENTER_GETEVENTS | (1 << 1) | (1 << 2) | IORING_ENTER_EXT_ARG | (1 << 4) | (1 << 5);
    if flags & !ALLOWED != 0 {
        return Err(SysError::EINVAL);
    }
    if flags & ((1 << 1) | (1 << 2) | (1 << 4) | (1 << 5)) != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    let (temporary_mask, timeout) = if flags & IORING_ENTER_EXT_ARG != 0 {
        if sigsz < core::mem::size_of::<IoUringGeteventsArg>() {
            return Err(SysError::EINVAL);
        }
        let argument = read_val::<IoUringGeteventsArg>(sig_or_arg)?;
        if argument.pad != 0 {
            return Err(SysError::EINVAL);
        }
        let mask = if argument.sigmask == 0 {
            if argument.sigmask_sz != 0 {
                return Err(SysError::EINVAL);
            }
            None
        } else {
            if argument.sigmask_sz as usize != core::mem::size_of::<SigSet>() {
                return Err(SysError::EINVAL);
            }
            Some(read_val::<SigSet>(argument.sigmask as usize)?)
        };
        let timeout = if argument.ts == 0 {
            None
        } else {
            let spec = read_val::<TimeSpec>(argument.ts as usize)?;
            if !spec.is_valid() {
                return Err(SysError::EINVAL);
            }
            Some(spec.into())
        };
        (mask, timeout)
    } else {
        let mask = if sig_or_arg == 0 {
            None
        } else {
            if sigsz != core::mem::size_of::<SigSet>() {
                return Err(SysError::EINVAL);
            }
            Some(read_val::<SigSet>(sig_or_arg)?)
        };
        (mask, None)
    };
    let ring = fd_downcast::<IoUringFile>(fd)?;
    if ring.disabled.load(Ordering::Acquire) {
        return Err(SysError::EBADFD);
    }
    if min_complete > ring.cq_entries {
        return Err(SysError::EINVAL);
    }
    let submitted = ring.submit(to_submit).await?;
    if flags & IORING_ENTER_GETEVENTS != 0 && min_complete != 0 {
        wait_cqes(&ring, min_complete, temporary_mask, timeout).await?;
    }
    Ok(submitted as isize)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FilesUpdate {
    offset: u32,
    resv: u32,
    fds: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoVec {
    base: u64,
    len: u64,
}

pub fn sys_io_uring_register(fd: usize, opcode: u32, arg: usize, nr_args: u32) -> SysResult {
    let ring = fd_downcast::<IoUringFile>(fd)?;
    match opcode {
        IORING_REGISTER_BUFFERS => {
            if nr_args == 0 || nr_args > 1024 || arg == 0 {
                return Err(SysError::EINVAL);
            }
            if !ring.registrations.lock().buffers.is_empty() {
                return Err(SysError::EBUSY);
            }
            let raw_view = reader_slice::<IoVec>(arg, nr_args as usize)?;
            let raw = raw_view.to_ref().to_vec();
            drop(raw_view);

            let mut charged = 0usize;
            for entry in &raw {
                let base = usize::try_from(entry.base).map_err(|_| SysError::EFAULT)?;
                let len = usize::try_from(entry.len).map_err(|_| SysError::EFAULT)?;
                if len == 0 {
                    continue;
                }
                let end = base.checked_add(len).ok_or(SysError::EFAULT)?;
                let first = base & !(PAGE_SIZE - 1);
                let last = end
                    .checked_add(PAGE_SIZE - 1)
                    .map(|value| value & !(PAGE_SIZE - 1))
                    .ok_or(SysError::EFAULT)?;
                charged = charged.checked_add(last - first).ok_or(SysError::ENOMEM)?;
            }
            let task = current_task().ok_or(SysError::ESRCH)?.clone();
            let limit =
                crate::syscall::misc::task_rlimit(&task, crate::syscall::misc::Resource::MEMLOCK)
                    .rlim_cur;
            if task.euid() != 0
                && !task.has_capability(crate::task::cap::CapSet::IpcLock)
                && charged > limit
            {
                return Err(SysError::ENOMEM);
            }

            let buffers = task.with_mut_vm_space(|space| {
                raw.into_iter()
                    .map(|entry| {
                        let base = usize::try_from(entry.base).map_err(|_| SysError::EFAULT)?;
                        let len = usize::try_from(entry.len).map_err(|_| SysError::EFAULT)?;
                        let pages = space.pin_user_pages(base.into(), len)?;
                        Ok(RegisteredBuffer { base, len, pages })
                    })
                    .collect::<Result<Vec<_>, SysError>>()
            })?;
            let mut registrations = ring.registrations.lock();
            if !registrations.buffers.is_empty() {
                return Err(SysError::EBUSY);
            }
            registrations.buffers = buffers;
            Ok(0)
        }
        IORING_UNREGISTER_BUFFERS => {
            if nr_args != 0 || arg != 0 {
                return Err(SysError::EINVAL);
            }
            let retired = {
                let mut registrations = ring.registrations.lock();
                if registrations.buffers.is_empty() {
                    return Err(SysError::ENXIO);
                }
                core::mem::take(&mut registrations.buffers)
            };
            drop(retired);
            Ok(0)
        }
        IORING_REGISTER_FILES => {
            if nr_args == 0 || nr_args > 1024 {
                return Err(SysError::EINVAL);
            }
            let raw_view = reader_slice::<i32>(arg, nr_args as usize)?;
            let raw = raw_view.to_ref();
            let mut files = Vec::with_capacity(raw.len());
            for &file_fd in raw {
                files.push(if file_fd == -1 {
                    None
                } else {
                    let file = fd_file(usize::try_from(file_fd).map_err(|_| SysError::EBADF)?)?;
                    if file
                        .downcast_ref::<IoUringFile>()
                        .is_some_and(|candidate| core::ptr::eq(candidate, ring.as_ref()))
                    {
                        return Err(SysError::EINVAL);
                    }
                    Some(file)
                });
            }
            let mut registrations = ring.registrations.lock();
            if !registrations.files.is_empty() {
                return Err(SysError::EBUSY);
            }
            registrations.files = files;
            Ok(0)
        }
        IORING_UNREGISTER_FILES => {
            let retired = {
                let mut registrations = ring.registrations.lock();
                if registrations.files.is_empty() {
                    return Err(SysError::ENXIO);
                }
                core::mem::take(&mut registrations.files)
            };
            // A final File Arc may flush dirty storage or run another slow
            // finalizer.  Never do that while registrations has interrupts
            // disabled.
            drop(retired);
            Ok(0)
        }
        IORING_REGISTER_EVENTFD | IORING_REGISTER_EVENTFD_ASYNC => {
            if nr_args != 1 {
                return Err(SysError::EINVAL);
            }
            let event_fd = read_val::<i32>(arg)?;
            let eventfd =
                fd_downcast::<EventFd>(usize::try_from(event_fd).map_err(|_| SysError::EBADF)?)?;
            let mut registrations = ring.registrations.lock();
            if registrations.eventfd.is_some() {
                return Err(SysError::EBUSY);
            }
            registrations.eventfd = Some(eventfd);
            Ok(0)
        }
        IORING_UNREGISTER_EVENTFD => {
            let mut registrations = ring.registrations.lock();
            if registrations.eventfd.take().is_none() {
                return Err(SysError::ENXIO);
            }
            Ok(0)
        }
        IORING_REGISTER_FILES_UPDATE => {
            let update = read_val::<FilesUpdate>(arg)?;
            if update.resv != 0 {
                return Err(SysError::EINVAL);
            }
            let raw_view = reader_slice::<i32>(update.fds as usize, nr_args as usize)?;
            let raw = raw_view.to_ref();
            let mut replacement = Vec::with_capacity(raw.len());
            for &file_fd in raw {
                replacement.push(if file_fd == -1 {
                    None
                } else {
                    let file = fd_file(file_fd as usize)?;
                    if file
                        .downcast_ref::<IoUringFile>()
                        .is_some_and(|candidate| core::ptr::eq(candidate, ring.as_ref()))
                    {
                        return Err(SysError::EINVAL);
                    }
                    Some(file)
                });
            }
            let start = update.offset as usize;
            let end = start
                .checked_add(replacement.len())
                .ok_or(SysError::EOVERFLOW)?;
            let mut retired = Vec::with_capacity(replacement.len());
            {
                let mut registrations = ring.registrations.lock();
                if end > registrations.files.len() {
                    return Err(SysError::EINVAL);
                }
                for (slot, file) in registrations.files[start..end].iter_mut().zip(replacement) {
                    retired.push(core::mem::replace(slot, file));
                }
            }
            // Match UNREGISTER_FILES: release old open descriptions only after
            // restoring interrupts and dropping the registrations guard.
            drop(retired);
            Ok(nr_args as isize)
        }
        IORING_REGISTER_PROBE => {
            if nr_args == 0 || arg == 0 {
                return Err(SysError::EINVAL);
            }
            // io_uring_probe header: last_op, ops_len, resv, resv2[3].
            let capacity = nr_args as usize;
            let mut bytes_view = writer_slice::<u8>(arg, 16 + capacity * 8)?;
            let bytes = bytes_view.to_mut();
            bytes.fill(0);
            bytes[0] = IORING_OP_FTRUNCATE;
            let supported = [
                IORING_OP_NOP,
                IORING_OP_READV,
                IORING_OP_WRITEV,
                IORING_OP_FSYNC,
                IORING_OP_READ_FIXED,
                IORING_OP_WRITE_FIXED,
                IORING_OP_POLL_ADD,
                IORING_OP_POLL_REMOVE,
                IORING_OP_SYNC_FILE_RANGE,
                IORING_OP_SENDMSG,
                IORING_OP_RECVMSG,
                IORING_OP_TIMEOUT,
                IORING_OP_TIMEOUT_REMOVE,
                IORING_OP_ACCEPT,
                IORING_OP_ASYNC_CANCEL,
                IORING_OP_LINK_TIMEOUT,
                IORING_OP_CONNECT,
                IORING_OP_FALLOCATE,
                IORING_OP_OPENAT,
                IORING_OP_CLOSE,
                IORING_OP_STATX,
                IORING_OP_READ,
                IORING_OP_WRITE,
                IORING_OP_FADVISE,
                IORING_OP_MADVISE,
                IORING_OP_SEND,
                IORING_OP_RECV,
                IORING_OP_SHUTDOWN,
                IORING_OP_FTRUNCATE,
            ];
            bytes[1] = supported.len().min(capacity) as u8;
            for (index, opcode) in supported.into_iter().take(capacity).enumerate() {
                let base = 16 + index * 8;
                bytes[base] = opcode;
                bytes[base + 2..base + 4].copy_from_slice(&1u16.to_ne_bytes());
            }
            Ok(0)
        }
        IORING_REGISTER_PERSONALITY | IORING_UNREGISTER_PERSONALITY => Err(SysError::EOPNOTSUPP),
        IORING_REGISTER_ENABLE_RINGS => {
            if nr_args != 0 || arg != 0 || !ring.disabled.swap(false, Ordering::AcqRel) {
                return Err(SysError::EBADFD);
            }
            ring.write_u32(SQ_FLAGS, 0)?;
            Ok(0)
        }
        _ => Err(SysError::EOPNOTSUPP),
    }
}
