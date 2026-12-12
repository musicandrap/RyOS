//! Single-core task-lifecycle causal tracing.
//!
//! This module is deliberately event-oriented rather than periodic: every
//! termination request can be joined across kill, signal delivery, default
//! disposition and final exit by pid/tid.  It exists only in the explicit
//! `lifecycle_diag` build and therefore has zero production cost.

use core::sync::atomic::{AtomicUsize, Ordering};

use hal::println;

static KILL_HIT: AtomicUsize = AtomicUsize::new(0);
static KILL_MISS: AtomicUsize = AtomicUsize::new(0);
static TERM_RECV: AtomicUsize = AtomicUsize::new(0);
static TERM_DISPATCH: AtomicUsize = AtomicUsize::new(0);
static TERM_DEFAULT: AtomicUsize = AtomicUsize::new(0);
static EXIT_ENTER: AtomicUsize = AtomicUsize::new(0);
static EXIT_ZOMBIE: AtomicUsize = AtomicUsize::new(0);
static PTRACE_STOP: AtomicUsize = AtomicUsize::new(0);
static PTRACE_REQUEST: AtomicUsize = AtomicUsize::new(0);
static PTRACE_WAIT: AtomicUsize = AtomicUsize::new(0);
static PROCESS_VM: AtomicUsize = AtomicUsize::new(0);
static PROCESS_VM_DETAIL: AtomicUsize = AtomicUsize::new(0);
static PROCESS_VM_DETAIL_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static PROCESS_VM_DETAIL_TID: AtomicUsize = AtomicUsize::new(usize::MAX);
static FAST_GETPPID: AtomicUsize = AtomicUsize::new(0);
static FAST_PTRACE_ENTER: AtomicUsize = AtomicUsize::new(0);
static FAST_PTRACE_EMPTY: AtomicUsize = AtomicUsize::new(0);
static FAST_PTRACE_FINISH: AtomicUsize = AtomicUsize::new(0);
static FAST_PTRACE_FINISH_EMPTY: AtomicUsize = AtomicUsize::new(0);
static FAST_LIFECYCLE_ENTER: AtomicUsize = AtomicUsize::new(0);
static FAST_LIFECYCLE_RETURN: AtomicUsize = AtomicUsize::new(0);
static FAST_PREEMPT_ENTER: AtomicUsize = AtomicUsize::new(0);
static FAST_PREEMPT_IDLE: AtomicUsize = AtomicUsize::new(0);
static FAST_SIGNAL_ENTER: AtomicUsize = AtomicUsize::new(0);
static FAST_SIGNAL_EMPTY: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn fast_ptrace_stop(empty: bool) {
    FAST_PTRACE_ENTER.fetch_add(1, Ordering::Relaxed);
    if empty {
        FAST_PTRACE_EMPTY.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn fast_ptrace_finish(empty: bool) {
    FAST_PTRACE_FINISH.fetch_add(1, Ordering::Relaxed);
    if empty {
        FAST_PTRACE_FINISH_EMPTY.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn fast_lifecycle(fast_return: bool) {
    FAST_LIFECYCLE_ENTER.fetch_add(1, Ordering::Relaxed);
    if fast_return {
        FAST_LIFECYCLE_RETURN.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn fast_preempt(idle: bool) {
    FAST_PREEMPT_ENTER.fetch_add(1, Ordering::Relaxed);
    if idle {
        FAST_PREEMPT_IDLE.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn fast_signal(empty: bool) {
    FAST_SIGNAL_ENTER.fetch_add(1, Ordering::Relaxed);
    if empty {
        FAST_SIGNAL_EMPTY.fetch_add(1, Ordering::Relaxed);
    }
}

/// Emit one bounded aggregate after the microbenchmark has supplied enough
/// calls.  Per-call printing would dominate the path being measured; relaxed
/// counters preserve the branch census without introducing another lock.
#[inline]
pub fn fast_getppid() {
    let n = FAST_GETPPID.fetch_add(1, Ordering::Relaxed) + 1;
    if n != 1_000_000 {
        return;
    }
    println!(
        "[LCD fastpath] getppid={} ptrace={}/{} finish={}/{} lifecycle={}/{} preempt={}/{} signal={}/{}",
        n,
        FAST_PTRACE_EMPTY.load(Ordering::Relaxed),
        FAST_PTRACE_ENTER.load(Ordering::Relaxed),
        FAST_PTRACE_FINISH_EMPTY.load(Ordering::Relaxed),
        FAST_PTRACE_FINISH.load(Ordering::Relaxed),
        FAST_LIFECYCLE_RETURN.load(Ordering::Relaxed),
        FAST_LIFECYCLE_ENTER.load(Ordering::Relaxed),
        FAST_PREEMPT_IDLE.load(Ordering::Relaxed),
        FAST_PREEMPT_ENTER.load(Ordering::Relaxed),
        FAST_SIGNAL_EMPTY.load(Ordering::Relaxed),
        FAST_SIGNAL_ENTER.load(Ordering::Relaxed),
    );
}

/// Limits the expensive cross-mm detail probes to the process_vm syscall
/// itself.  Boot and unrelated user faults must not consume the bounded log
/// budget before the transfer reaches its iovec import path.
pub struct ProcessVmDetailScope;

impl ProcessVmDetailScope {
    #[inline]
    pub fn enter(tid: usize) -> Self {
        if PROCESS_VM_DETAIL_ACTIVE.fetch_add(1, Ordering::AcqRel) == 0 {
            PROCESS_VM_DETAIL.store(0, Ordering::Release);
            PROCESS_VM_DETAIL_TID.store(tid, Ordering::Release);
        }
        Self
    }
}

impl Drop for ProcessVmDetailScope {
    fn drop(&mut self) {
        if PROCESS_VM_DETAIL_ACTIVE.fetch_sub(1, Ordering::AcqRel) == 1 {
            PROCESS_VM_DETAIL_TID.store(usize::MAX, Ordering::Release);
        }
    }
}

#[inline]
pub fn kill(sender: usize, target: isize, signo: i32, outcome: &'static str, state: usize) {
    if !matches!(signo, 2 | 9 | 15) {
        return;
    }
    let count = if outcome == "hit" {
        KILL_HIT.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        KILL_MISS.fetch_add(1, Ordering::Relaxed) + 1
    };
    println!(
        "[LCD kill] n={} sender={} target={} signo={} outcome={} state={}",
        count, sender, target, signo, outcome, state,
    );
}

#[inline]
pub fn recv(tid: usize, pid: usize, signo: usize, state: usize, will_wake: bool) {
    if !matches!(signo, 2 | 9 | 15) {
        return;
    }
    let n = TERM_RECV.fetch_add(1, Ordering::Relaxed) + 1;
    println!(
        "[LCD recv] n={} tid={} pid={} signo={} state={} wake={}",
        n, tid, pid, signo, state, will_wake,
    );
}

#[inline]
pub fn dispatch(tid: usize, pid: usize, signo: usize, is_user: bool, state: usize) {
    if !matches!(signo, 2 | 9 | 15) {
        return;
    }
    let n = TERM_DISPATCH.fetch_add(1, Ordering::Relaxed) + 1;
    println!(
        "[LCD dispatch] n={} tid={} pid={} signo={} user={} state={}",
        n, tid, pid, signo, is_user, state,
    );
}

#[inline]
pub fn default_term(tid: usize, pid: usize, signo: usize, members: usize, alive: usize) {
    let n = TERM_DEFAULT.fetch_add(1, Ordering::Relaxed) + 1;
    println!(
        "[LCD term] n={} tid={} pid={} signo={} members={} alive={}",
        n, tid, pid, signo, members, alive,
    );
}

#[inline]
pub fn exit_enter(tid: usize, pid: usize, code: usize, state: usize) {
    if code == 0 {
        return;
    }
    let n = EXIT_ENTER.fetch_add(1, Ordering::Relaxed) + 1;
    println!(
        "[LCD exit-enter] n={} tid={} pid={} code={} state={}",
        n, tid, pid, code, state,
    );
}

#[inline]
pub fn exit_zombie(tid: usize, pid: usize, code: usize, ready: bool, members: usize, alive: usize) {
    if code == 0 {
        return;
    }
    let n = EXIT_ZOMBIE.fetch_add(1, Ordering::Relaxed) + 1;
    println!(
        "[LCD exit-zombie] n={} tid={} pid={} code={} ready={} members={} alive={}",
        n, tid, pid, code, ready, members, alive,
    );
}

/// Bounded ptrace phase trace used to distinguish syscall entry/exit stops
/// from asynchronous EXEC/EXIT events without flooding long workloads.
#[inline]
pub fn ptrace_stop(
    tid: usize,
    boundary: bool,
    event: usize,
    signal: usize,
    syscall_stops: bool,
    phase_before: bool,
    phase_after: bool,
    last_stop: u8,
    status: usize,
    action: &'static str,
) {
    let n = PTRACE_STOP.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 256 {
        return;
    }
    println!(
        "[LCD ptrace] n={} tid={} action={} boundary={} event={} signal={} stops={} phase_before={} phase_after={} last={} status={}",
        n,
        tid,
        action,
        boundary,
        event,
        signal,
        syscall_stops,
        phase_before,
        phase_after,
        last_stop,
        status,
    );
}

/// Record bounded ptrace requests.  Together with `ptrace_stop` this
/// distinguishes a tracer stalled inside a kernel request from one that
/// consumed a stop but deliberately issued no resume command.
#[inline]
pub fn ptrace_request(
    tracer: usize,
    tracee: usize,
    request: usize,
    signal: usize,
    last_stop: u8,
    phase: bool,
) {
    let n = PTRACE_REQUEST.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 256 {
        return;
    }
    println!(
        "[LCD ptrace-request] n={} tracer={} tracee={} request={} signal={} last={} phase={}",
        n, tracer, tracee, request, signal, last_stop, phase,
    );
}

/// Record wait-side observation of a tracee status.  `returned=0` means the
/// raw slot existed but this wait did not consume it; a non-zero value is the
/// exact status returned to the tracer.
#[inline]
pub fn ptrace_wait(
    waiter: usize,
    tracee: usize,
    raw: usize,
    stopped: bool,
    traced: bool,
    returned: usize,
    path: &'static str,
) {
    if raw == 0 && returned == 0 {
        return;
    }
    let n = PTRACE_WAIT.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 256 {
        return;
    }
    println!(
        "[LCD ptrace-wait] n={} waiter={} tracee={} raw={:#x} stopped={} traced={} returned={:#x} path={}",
        n, waiter, tracee, raw, stopped, traced, returned, path,
    );
}

/// Bounded stages for a cross-mm process_vm_* transfer.  The stage names are
/// deliberately placed around lock acquisition and page preparation so one
/// failed run identifies the exact blocking boundary.
#[inline]
pub fn process_vm(caller: usize, target: usize, stage: &'static str, same_mm: bool) {
    let n = PROCESS_VM.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 64 {
        return;
    }
    println!(
        "[LCD process-vm] n={} caller={} target={} stage={} same_mm={}",
        n, caller, target, stage, same_mm,
    );
}

/// Numeric companion to `process_vm`.  A single failed run must expose the
/// address/span, VMA cursor progress, PTE state and fault branch instead of
/// forcing one-probe-at-a-time reruns.  The cap keeps the diagnostic build
/// useful even when a malformed range loops.
#[inline]
pub fn process_vm_detail(stage: &'static str, a: usize, b: usize, c: usize, d: usize) {
    if PROCESS_VM_DETAIL_ACTIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let tid = crate::task::current_task().map_or(0, |task| task.tid());
    if tid != PROCESS_VM_DETAIL_TID.load(Ordering::Acquire) {
        return;
    }
    let n = PROCESS_VM_DETAIL.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 256 {
        return;
    }
    println!(
        "[LCD process-vm-detail] n={} tid={} stage={} a={:#x} b={:#x} c={:#x} d={:#x}",
        n, tid, stage, a, b, c, d,
    );
}
