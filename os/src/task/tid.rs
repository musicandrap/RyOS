//! TID/PID allocation and lifetime tracking.
use crate::syscall::SysError;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::INITPROC_PID;

/// 任务的唯一标识 TaskId
pub type Tid = usize;
/// 进程的唯一标识 Pid
pub type Pid = Tid;
/// 线程组主线程对应的 tid
pub type PGid = Tid;
/// Linux 64-bit pid_max bounds.  PID 0 is reserved for kernel/scheduler use;
/// userspace IDs are therefore allocated from `[1, pid_max)`.
pub const PID_MAX_LIMIT: usize = 4 * 1024 * 1024;
pub const PID_MAX_MIN: usize = 301;

const PID_WORD_BITS: usize = usize::BITS as usize;
const PID_BITMAP_WORDS: usize = (PID_MAX_LIMIT + PID_WORD_BITS - 1) / PID_WORD_BITS;

static PID_MAX: AtomicUsize = AtomicUsize::new(PID_MAX_LIMIT);
static PID_CURSOR: AtomicUsize = AtomicUsize::new(INITPROC_PID);
static PID_IN_USE: [AtomicUsize; PID_BITMAP_WORDS] =
    [const { AtomicUsize::new(0) }; PID_BITMAP_WORDS];

#[inline]
pub fn pid_max() -> usize {
    PID_MAX.load(Ordering::Acquire)
}

/// Publish a new PID namespace limit. Existing tasks above a lowered limit
/// remain valid, while every allocation that linearizes afterwards is drawn
/// from the new range.
pub fn set_pid_max(value: usize) -> Result<(), SysError> {
    if !(PID_MAX_MIN..=PID_MAX_LIMIT).contains(&value) {
        return Err(SysError::EINVAL);
    }
    PID_MAX.store(value, Ordering::Release);
    Ok(())
}

/// Reserve one monotonically advancing candidate, wrapping at the current
/// pid_max. The occupancy bitmap below is the authority for reuse, so racing
/// allocators may wrap safely without ever publishing the same live ID.
fn next_candidate(limit: usize) -> usize {
    loop {
        let observed = PID_CURSOR.load(Ordering::Relaxed);
        let candidate = if observed < INITPROC_PID || observed >= limit {
            INITPROC_PID
        } else {
            observed
        };
        let next = if candidate + 1 >= limit {
            INITPROC_PID
        } else {
            candidate + 1
        };
        if PID_CURSOR
            .compare_exchange_weak(observed, next, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return candidate;
        }
    }
}

#[inline]
fn release_pid(pid: usize) {
    assert!(
        pid < PID_MAX_LIMIT,
        "released PID exceeds architectural limit"
    );
    let word = pid / PID_WORD_BITS;
    let mask = 1usize << (pid % PID_WORD_BITS);
    let previous = PID_IN_USE[word].fetch_and(!mask, Ordering::AcqRel);
    assert_ne!(previous & mask, 0, "released PID was not allocated");
}

/// 通过 `PidHandle` 把 pid 的生命周期绑定起来
pub struct TidHandle(pub usize);

impl Drop for TidHandle {
    fn drop(&mut self) {
        release_pid(self.0);
    }
}
/// Allocate one globally unique live TID/PID. A full PID space is a recoverable
/// resource condition and must reach clone/fork as EAGAIN rather than panic.
pub fn tid_alloc() -> Result<TidHandle, SysError> {
    let limit = pid_max();
    for _ in INITPROC_PID..limit {
        let tid = next_candidate(limit);
        let word = tid / PID_WORD_BITS;
        let mask = 1usize << (tid % PID_WORD_BITS);
        if PID_IN_USE[word].fetch_or(mask, Ordering::AcqRel) & mask == 0 {
            return Ok(TidHandle(tid));
        }
    }
    Err(SysError::EAGAIN)
}

/// 与 `set_tid_address` 系统调用相关的两个用户态 tid 地址槽。
pub struct TidAddress {
    /// 若非 None：新线程被创建时，内核会把它的 tid 写进这个用户地址。
    pub set_child_tid: Option<usize>,
    /// 若非 None：线程退出时，内核会把它的 tid 写进这个用户地址，
    /// 并对挂在该地址上的 futex 发起唤醒。
    pub clear_child_tid: Option<usize>,
}

impl TidAddress {
    /// 两个地址槽都置空地构造一个 `TidAddress`
    pub const fn new() -> Self {
        Self {
            set_child_tid: None,
            clear_child_tid: None,
        }
    }
}
