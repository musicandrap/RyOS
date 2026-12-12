//! State-consistent implementation of the legacy Linux native AIO ABI.
//!
//! RyOS executes ordinary pread/pwrite requests synchronously, then publishes
//! the real result through the context's completion queue. This deliberately
//! does not claim background device submission, but every userspace-visible
//! object and transition follows the AIO contract.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    vec::Vec,
};

use crate::{
    net::waker::WakerCell,
    signal::SigSet,
    sync::mutex::SpinNoIrqLock,
    task::current_task,
    timer::{
        ffi::TimeSpec,
        timed_task::{TimedTaskFut, TimedTaskRes},
    },
    utils::async_utils::{get_waker, suspend_now},
};

use super::{
    fd::EventFd,
    uaccess::{fd_file, read_val, reader_slice, try_kernel_bytes, writer_slice},
    SysError, SysResult,
};

const IOCB_CMD_PREAD: u16 = 0;
const IOCB_CMD_PWRITE: u16 = 1;
const IOCB_CMD_FSYNC: u16 = 2;
const IOCB_CMD_FDSYNC: u16 = 3;
const IOCB_FLAG_RESFD: u32 = 1;
const MAX_AIO_EVENTS: usize = 1 << 16;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoCb {
    aio_data: u64,
    aio_key: u32,
    aio_rw_flags: u32,
    aio_lio_opcode: u16,
    aio_reqprio: i16,
    aio_fildes: u32,
    aio_buf: u64,
    aio_nbytes: u64,
    aio_offset: i64,
    aio_reserved2: u64,
    aio_flags: u32,
    aio_resfd: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IoEvent {
    data: u64,
    obj: u64,
    res: i64,
    res2: i64,
}

const _: () = {
    assert!(core::mem::size_of::<IoCb>() == 64);
    assert!(core::mem::size_of::<IoEvent>() == 32);
};

struct AioContext {
    capacity: usize,
    destroyed: AtomicBool,
    completions: SpinNoIrqLock<VecDeque<IoEvent>>,
    completion_waker: WakerCell,
}

static NEXT_CONTEXT: AtomicUsize = AtomicUsize::new(1);
static CONTEXTS: SpinNoIrqLock<BTreeMap<(usize, usize), Arc<AioContext>>> =
    SpinNoIrqLock::new(BTreeMap::new());

fn owner_pid() -> Result<usize, SysError> {
    Ok(current_task().ok_or(SysError::ESRCH)?.pid())
}

fn context(id: usize) -> Result<Arc<AioContext>, SysError> {
    CONTEXTS
        .lock()
        .get(&(owner_pid()?, id))
        .cloned()
        .ok_or(SysError::EINVAL)
}

pub(crate) fn aio_process_exit(pid: usize) {
    let removed = {
        let mut contexts = CONTEXTS.lock();
        let ids: Vec<_> = contexts
            .keys()
            .filter_map(|key @ (owner, _)| (*owner == pid).then_some(*key))
            .collect();
        ids.into_iter()
            .filter_map(|key| contexts.remove(&key))
            .collect::<Vec<_>>()
    };
    for context in removed {
        let queue = context.completions.lock();
        context.destroyed.store(true, Ordering::Release);
        drop(queue);
        context.completion_waker.wake();
    }
}

pub fn sys_io_setup(events: usize, user_context: usize) -> SysResult {
    if events == 0 || events > MAX_AIO_EVENTS {
        return Err(SysError::EINVAL);
    }
    // Linux requires an initially-zero aio_context_t.
    if read_val::<usize>(user_context)? != 0 {
        return Err(SysError::EINVAL);
    }
    let pid = owner_pid()?;
    let id = NEXT_CONTEXT.fetch_add(1, Ordering::Relaxed).max(1);
    let context = Arc::new(AioContext {
        capacity: events,
        destroyed: AtomicBool::new(false),
        completions: SpinNoIrqLock::new(VecDeque::new()),
        completion_waker: WakerCell::new(),
    });
    CONTEXTS.lock().insert((pid, id), context);
    if let Err(error) = super::uaccess::write_val(user_context, id) {
        CONTEXTS.lock().remove(&(pid, id));
        return Err(error);
    }
    Ok(0)
}

pub fn sys_io_destroy(id: usize) -> SysResult {
    let context = CONTEXTS
        .lock()
        .remove(&(owner_pid()?, id))
        .ok_or(SysError::EINVAL)?;
    let queue = context.completions.lock();
    context.destroyed.store(true, Ordering::Release);
    drop(queue);
    context.completion_waker.wake();
    Ok(0)
}

fn completion_result(result: Result<usize, SysError>) -> i64 {
    result
        .map(|value| value as i64)
        .unwrap_or_else(|error| -(error.code() as i64))
}

fn signal_resfd(fd: u32) -> Result<(), SysError> {
    let file = fd_file(fd as usize)?;
    file.downcast_ref::<EventFd>()
        .ok_or(SysError::EINVAL)?
        .signal(1)
}

pub async fn sys_io_submit(id: usize, count: isize, list: usize) -> SysResult {
    if count < 0 {
        return Err(SysError::EINVAL);
    }
    let count = count as usize;
    if count == 0 {
        return Ok(0);
    }
    let context = context(id)?;
    if context.destroyed.load(Ordering::Acquire) {
        return Err(SysError::EINVAL);
    }
    let pointers = reader_slice::<usize>(list, count)?;
    let mut requests = Vec::new();
    requests
        .try_reserve_exact(count)
        .map_err(|_| SysError::ENOMEM)?;
    for pointer in pointers.to_ref() {
        if *pointer == 0 {
            return Err(SysError::EFAULT);
        }
        requests.push((*pointer, read_val::<IoCb>(*pointer)?));
    }
    drop(pointers);

    let mut submitted = 0usize;
    for (object, request) in requests {
        if context.destroyed.load(Ordering::Acquire) {
            return if submitted == 0 {
                Err(SysError::EINVAL)
            } else {
                Ok(submitted as isize)
            };
        }
        if context.completions.lock().len() >= context.capacity {
            if submitted == 0 {
                return Err(SysError::EAGAIN);
            }
            break;
        }
        if request.aio_reqprio != 0
            || request.aio_offset < 0
            || request.aio_nbytes > super::uaccess::MAX_KERNEL_XFER_CHUNK as u64
            || request.aio_flags & !IOCB_FLAG_RESFD != 0
        {
            if submitted == 0 {
                return Err(SysError::EINVAL);
            }
            break;
        }

        let operation = async {
            let file = fd_file(request.aio_fildes as usize)?;
            match request.aio_lio_opcode {
                IOCB_CMD_PREAD => {
                    let size = request.aio_nbytes as usize;
                    // Probe before performing I/O so a bad destination cannot
                    // consume an operation and then lose its completion data.
                    drop(writer_slice::<u8>(request.aio_buf as usize, size)?);
                    let mut buffer = try_kernel_bytes(size)?;
                    let got = file
                        .read_at(request.aio_offset as usize, &mut buffer)
                        .await?;
                    writer_slice::<u8>(request.aio_buf as usize, got)?
                        .to_mut()
                        .copy_from_slice(&buffer[..got]);
                    if got != 0 {
                        crate::syscall::fd::notify_fanotify_file(
                            &file,
                            crate::syscall::fd::FAN_ACCESS,
                        );
                    }
                    Ok(got)
                }
                IOCB_CMD_PWRITE => {
                    let source =
                        reader_slice::<u8>(request.aio_buf as usize, request.aio_nbytes as usize)?;
                    let mut buffer = try_kernel_bytes(source.to_ref().len())?;
                    buffer.copy_from_slice(source.to_ref());
                    drop(source);
                    let written = file.write_at(request.aio_offset as usize, &buffer).await?;
                    if written != 0 {
                        crate::syscall::fd::notify_fanotify_file(
                            &file,
                            crate::syscall::fd::FAN_MODIFY,
                        );
                    }
                    Ok(written)
                }
                IOCB_CMD_FSYNC | IOCB_CMD_FDSYNC => {
                    let inode = file.inode()?;
                    inode
                        .sync(request.aio_lio_opcode == IOCB_CMD_FDSYNC)
                        .await?;
                    Ok(0)
                }
                _ => Err(SysError::EINVAL),
            }
        }
        .await;

        let event = IoEvent {
            data: request.aio_data,
            obj: object as u64,
            res: completion_result(operation),
            res2: 0,
        };
        // io_destroy removes the public identity and publishes destroyed
        // before waking waiters.  A submitter that retained the Arc must not
        // resurrect the dead context by publishing a late completion.
        {
            let mut queue = context.completions.lock();
            if context.destroyed.load(Ordering::Acquire) {
                return if submitted == 0 {
                    Err(SysError::EINVAL)
                } else {
                    Ok(submitted as isize)
                };
            }
            queue.push_back(event);
        }
        context.completion_waker.wake();
        if request.aio_flags & IOCB_FLAG_RESFD != 0 {
            // The file-I/O result in the CQE is independent of eventfd
            // saturation; notification failure must not rewrite a completion
            // that a concurrent consumer may already have dequeued.
            let _ = signal_resfd(request.aio_resfd);
        }
        submitted += 1;
    }
    Ok(submitted as isize)
}

async fn wait_for_minimum(context: Arc<AioContext>, minimum: usize) -> bool {
    loop {
        if context.completions.lock().len() >= minimum {
            return false;
        }
        if context.destroyed.load(Ordering::Acquire) {
            return true;
        }
        let waker = get_waker().await;
        context.completion_waker.register(&waker);
        if context.completions.lock().len() >= minimum {
            return false;
        }
        if context.destroyed.load(Ordering::Acquire) {
            return true;
        }
        suspend_now().await;
    }
}

pub async fn sys_io_getevents(
    id: usize,
    minimum: isize,
    maximum: isize,
    events: usize,
    timeout: usize,
) -> SysResult {
    if minimum < 0 || maximum < 0 || minimum > maximum {
        return Err(SysError::EINVAL);
    }
    let minimum = minimum as usize;
    let maximum = maximum as usize;
    if maximum == 0 {
        return Ok(0);
    }
    drop(writer_slice::<IoEvent>(events, maximum)?);
    let context = context(id)?;
    let timeout_value = if timeout == 0 {
        None
    } else {
        let value = read_val::<TimeSpec>(timeout)?;
        if !value.is_valid() {
            return Err(SysError::EINVAL);
        }
        Some(value.into())
    };

    if minimum != 0 && context.completions.lock().len() < minimum {
        let wait =
            crate::task::signal::interruptible_await(wait_for_minimum(context.clone(), minimum));
        if let Some(duration) = timeout_value {
            match TimedTaskFut::new(duration, wait).await {
                TimedTaskRes::OK(Ok(_)) | TimedTaskRes::TimedOut => {}
                TimedTaskRes::OK(Err(())) => return Err(SysError::EINTR),
            }
        } else {
            match wait.await {
                Err(()) => return Err(SysError::EINTR),
                Ok(true) if context.completions.lock().is_empty() => {
                    return Err(SysError::EINVAL);
                }
                Ok(_) => {}
            }
        }
    }
    if context.destroyed.load(Ordering::Acquire) && context.completions.lock().is_empty() {
        return Err(SysError::EINVAL);
    }

    // The first probe precedes a potentially long wait.  Pin the destination
    // again before dequeuing completions so a concurrent unmap can produce
    // EFAULT only while every completion is still queued.
    let output = writer_slice::<IoEvent>(events, maximum)?;
    let mut ready = Vec::new();
    ready
        .try_reserve_exact(maximum)
        .map_err(|_| SysError::ENOMEM)?;
    {
        let mut queue = context.completions.lock();
        while ready.len() < maximum {
            let Some(event) = queue.pop_front() else {
                break;
            };
            ready.push(event);
        }
    }
    output.to_mut()[..ready.len()].copy_from_slice(&ready);
    Ok(ready.len() as isize)
}

pub fn sys_io_cancel(id: usize, _iocb: usize, _result: usize) -> SysResult {
    // Requests are complete by the time io_submit returns, so there is no
    // pending operation that can be cancelled.
    let _ = context(id)?;
    Err(SysError::EINVAL)
}

pub async fn sys_io_pgetevents(
    id: usize,
    minimum: isize,
    maximum: isize,
    events: usize,
    timeout: usize,
    signal_mask: usize,
) -> SysResult {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AioSigSet {
        mask: usize,
        size: usize,
    }
    struct MaskRestore {
        task: Arc<crate::task::task::TaskBlock>,
        old: SigSet,
    }
    impl Drop for MaskRestore {
        fn drop(&mut self) {
            self.task.sig_manager.lock().blocked_sigs = self.old;
        }
    }

    let _restore = if signal_mask == 0 {
        None
    } else {
        let descriptor = read_val::<AioSigSet>(signal_mask)?;
        if descriptor.mask == 0 || descriptor.size != core::mem::size_of::<SigSet>() {
            return Err(SysError::EINVAL);
        }
        let mut replacement = read_val::<SigSet>(descriptor.mask)?;
        replacement.remove(SigSet::SIGKILL | SigSet::SIGSTOP);
        let task = current_task().ok_or(SysError::ESRCH)?.clone();
        let old = task.sig_manager.lock().blocked_sigs;
        task.sig_manager.lock().blocked_sigs = replacement;
        Some(MaskRestore { task, old })
    };
    sys_io_getevents(id, minimum, maximum, events, timeout).await
}
