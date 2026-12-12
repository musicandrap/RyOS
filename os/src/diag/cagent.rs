//! CAgent-only causal recorder.
//!
//! This module is compiled only with `cagentdiag`.  The normal scoring build
//! has neither the storage nor the calls below.  COW/file-I/O hot events stay
//! in a fixed-size atomic ring and are expanded only on a bad user fault.  The
//! timer-to-runqueue chain uses atomic totals plus first-eight/power-of-two
//! samples and one fixed-buffer summary every five seconds, avoiding allocation
//! and unbounded serial traffic in interrupt context.

use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use hal::{
    board::MAX_PROCESSORS,
    instruction::{Instruction, InstructionHal},
};

const EVENT_CAP: usize = 64;
const DUMP_COUNT: usize = 24;

const KIND_COW_COPY: usize = 1;
const KIND_COW_REUSE: usize = 2;
const KIND_FILE_READ: usize = 3;
const KIND_FILE_WRITE: usize = 4;

struct EventSlot {
    sequence: AtomicUsize,
    kind: AtomicUsize,
    tid: AtomicUsize,
    a: AtomicUsize,
    b: AtomicUsize,
    c: AtomicUsize,
}

impl EventSlot {
    const fn new() -> Self {
        Self {
            sequence: AtomicUsize::new(0),
            kind: AtomicUsize::new(0),
            tid: AtomicUsize::new(0),
            a: AtomicUsize::new(0),
            b: AtomicUsize::new(0),
            c: AtomicUsize::new(0),
        }
    }
}

static NEXT_SEQUENCE: AtomicUsize = AtomicUsize::new(1);
static EVENTS: [EventSlot; EVENT_CAP] = [const { EventSlot::new() }; EVENT_CAP];
static FAILURE_DUMPS: AtomicUsize = AtomicUsize::new(0);
static NAMED_IO_LINES: AtomicUsize = AtomicUsize::new(0);

// nanosleep → timer wheel → waker → async-task schedule → runqueue → poll
// 的逐层计数。它们只存在于 cagentdiag 构建；正式内核没有这些静态量。
static SLEEP_ENTER: AtomicUsize = AtomicUsize::new(0);
static SLEEP_TIMER_EXIT: AtomicUsize = AtomicUsize::new(0);
static SLEEP_SIGNAL_EXIT: AtomicUsize = AtomicUsize::new(0);
static TIMED_ARM: AtomicUsize = AtomicUsize::new(0);
static TIMED_READY: AtomicUsize = AtomicUsize::new(0);
static TIMER_ADD: AtomicUsize = AtomicUsize::new(0);
static TIMER_CHECK: AtomicUsize = AtomicUsize::new(0);
static TIMER_DUE: AtomicUsize = AtomicUsize::new(0);
static WAKER_BEGIN: AtomicUsize = AtomicUsize::new(0);
static WAKER_END: AtomicUsize = AtomicUsize::new(0);
static SCHEDULE_BEGIN: AtomicUsize = AtomicUsize::new(0);
static SCHEDULE_END: AtomicUsize = AtomicUsize::new(0);
static SCHEDULE_DROP: AtomicUsize = AtomicUsize::new(0);
static RUN_DEQUEUE: AtomicUsize = AtomicUsize::new(0);
static USER_POLL: AtomicUsize = AtomicUsize::new(0);
static LAST_SLEEP_TID: AtomicUsize = AtomicUsize::new(0);
static LAST_WAKE_TID: AtomicUsize = AtomicUsize::new(0);
static LAST_SCHEDULE_TID: AtomicUsize = AtomicUsize::new(0);
static LAST_POLL_TID: AtomicUsize = AtomicUsize::new(0);
static LAST_EXIT_TID: AtomicUsize = AtomicUsize::new(0);
static LAST_REPORT_US: AtomicUsize = AtomicUsize::new(0);
static LAST_SUMMARY_POLL: AtomicUsize = AtomicUsize::new(0);
static STALL_DUMPED: AtomicUsize = AtomicUsize::new(0);
static TIMER_CHECK_PER_CPU: [AtomicUsize; MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; MAX_PROCESSORS];
static AGENT_EXEC: AtomicUsize = AtomicUsize::new(0);
static PORT_8080_CONNECT: AtomicUsize = AtomicUsize::new(0);
static PORT_8080_ACCEPT: AtomicUsize = AtomicUsize::new(0);
static PORT_8080_RX_BYTES: AtomicUsize = AtomicUsize::new(0);
static PORT_8080_TX_BYTES: AtomicUsize = AtomicUsize::new(0);
static BLOCK_ENQUEUE: AtomicUsize = AtomicUsize::new(0);
static BLOCK_SUBMIT: AtomicUsize = AtomicUsize::new(0);
static BLOCK_USED: AtomicUsize = AtomicUsize::new(0);
static BLOCK_FINISH: AtomicUsize = AtomicUsize::new(0);
static BLOCK_IRQ: AtomicUsize = AtomicUsize::new(0);
static BLOCK_PUMP: AtomicUsize = AtomicUsize::new(0);
static BLOCK_INFLIGHT: AtomicUsize = AtomicUsize::new(0);
static BLOCK_PENDING: AtomicUsize = AtomicUsize::new(0);
const TRACKED_TASK_SLOTS: usize = 1024;
static TRACKED_TID: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
static TRACKED_PARENT: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
static TRACKED_TAG: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
/// `agent_lite` 进程树的根 tid；0 表示不属于任何 agent 子树。
///
/// CAgent 十个用例并发执行，单凭相邻串口行无法判断某个 shell/工具属于哪一个
/// agent。本字段在 exec 时沿父进程继承，让 exec、syscall errno、signal、exit 与
/// wait status 都能用同一个 root 重新拼回完整因果链。
static TRACKED_AGENT_ROOT: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
static TRACKED_SYSCALL: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(usize::MAX) }; TRACKED_TASK_SLOTS];
static TRACKED_ARG0: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
static TRACKED_ARG1: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
static TRACKED_LAST_POLL: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
static TRACKED_LAST_RESULT: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];
/// 0=最近一次系统调用已返回，1=仍在系统调用内，2=已进入 do_exit。
static TRACKED_PHASE: [AtomicUsize; TRACKED_TASK_SLOTS] =
    [const { AtomicUsize::new(0) }; TRACKED_TASK_SLOTS];

#[inline(always)]
fn bump(counter: &AtomicUsize) -> usize {
    counter.fetch_add(1, Ordering::Relaxed) + 1
}

#[inline(always)]
fn sampled(sequence: usize) -> bool {
    sequence <= 8 || sequence.is_power_of_two()
}

#[inline(always)]
fn duration_us(value: Duration) -> usize {
    (value.as_secs() as usize)
        .saturating_mul(1_000_000)
        .saturating_add(value.subsec_micros() as usize)
}

/// 仅供定时器事件在创建时保存归属；0 表示内核任务或当前无用户任务。
#[inline]
pub fn current_tid() -> usize {
    crate::task::current_task()
        .map(|task| task.gettid())
        .unwrap_or(0)
}

struct LineBuf {
    bytes: [u8; 768],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self {
            bytes: [0; 768],
            len: 0,
        }
    }

    fn emit(&self) {
        hal::console::console_emit_direct(&self.bytes[..self.len]);
    }
}

impl Write for LineBuf {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let take = self.bytes.len().saturating_sub(self.len).min(value.len());
        self.bytes[self.len..self.len + take].copy_from_slice(&value.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

fn emit_chain_event(name: &str, sequence: usize, tid: usize, a: usize, b: usize) {
    let mut line = LineBuf::new();
    let _ = writeln!(
        line,
        "[CDIAG chain] {} n={} cpu={} tid={} a={} b={}\r",
        name,
        sequence,
        Instruction::get_tp(),
        tid,
        a,
        b,
    );
    line.emit();
}

pub fn timer_chain_sleep_enter(tid: usize, kind: usize, requested: Duration) {
    LAST_SLEEP_TID.store(tid, Ordering::Relaxed);
    let sequence = bump(&SLEEP_ENTER);
    if sampled(sequence) {
        emit_chain_event("sleep-enter", sequence, tid, kind, duration_us(requested));
    }
}

pub fn timer_chain_sleep_exit(tid: usize, interrupted: bool) {
    LAST_EXIT_TID.store(tid, Ordering::Relaxed);
    let sequence = if interrupted {
        bump(&SLEEP_SIGNAL_EXIT)
    } else {
        bump(&SLEEP_TIMER_EXIT)
    };
    if sampled(sequence) {
        emit_chain_event("sleep-exit", sequence, tid, interrupted as usize, 0);
    }
}

pub fn timer_chain_arm(tid: usize, expire: Duration) {
    let sequence = bump(&TIMED_ARM);
    if sampled(sequence) {
        emit_chain_event("arm", sequence, tid, duration_us(expire), 0);
    }
}

pub fn timer_chain_ready(tid: usize, was_armed: bool) {
    let sequence = bump(&TIMED_READY);
    if sampled(sequence) {
        emit_chain_event("ready", sequence, tid, was_armed as usize, 0);
    }
}

pub fn timer_chain_add(expire: Duration, depth: usize) {
    let sequence = bump(&TIMER_ADD);
    if sampled(sequence) {
        emit_chain_event("add", sequence, current_tid(), duration_us(expire), depth);
    }
}

/// 每个 timer IRQ 都会调用，即使本核 timer wheel 为空。
pub fn timer_chain_check(now: Duration, has_pending: bool) {
    bump(&TIMER_CHECK);
    let cpu = Instruction::get_tp();
    if cpu < MAX_PROCESSORS {
        TIMER_CHECK_PER_CPU[cpu].fetch_add(1, Ordering::Relaxed);
    }

    let now_us = duration_us(now);
    let last = LAST_REPORT_US.load(Ordering::Relaxed);
    if now_us.saturating_sub(last) < 5_000_000
        || LAST_REPORT_US
            .compare_exchange(last, now_us, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    emit_chain_summary(cpu, has_pending);
}

pub fn timer_chain_due(count: usize) {
    if count == 0 {
        return;
    }
    let total = TIMER_DUE.fetch_add(count, Ordering::Relaxed) + count;
    if sampled(total) {
        emit_chain_event("due", total, current_tid(), count, 0);
    }
}

pub fn timer_chain_waker_begin(tid: usize) {
    LAST_WAKE_TID.store(tid, Ordering::Relaxed);
    let sequence = bump(&WAKER_BEGIN);
    if sampled(sequence) {
        emit_chain_event("wake-begin", sequence, tid, 0, 0);
    }
}

pub fn timer_chain_waker_end(tid: usize) {
    let sequence = bump(&WAKER_END);
    if sampled(sequence) {
        emit_chain_event("wake-end", sequence, tid, 0, 0);
    }
}

pub fn timer_chain_schedule_begin(tid: usize, while_running: bool) {
    LAST_SCHEDULE_TID.store(tid, Ordering::Relaxed);
    let sequence = bump(&SCHEDULE_BEGIN);
    if sampled(sequence) {
        emit_chain_event("schedule-begin", sequence, tid, while_running as usize, 0);
    }
}

pub fn timer_chain_schedule_end(tid: usize) {
    let sequence = bump(&SCHEDULE_END);
    if sampled(sequence) {
        emit_chain_event("schedule-end", sequence, tid, 0, 0);
    }
}

#[inline]
pub fn timer_chain_schedule_drop() {
    bump(&SCHEDULE_DROP);
}

#[inline]
pub fn timer_chain_dequeue() {
    bump(&RUN_DEQUEUE);
}

#[inline]
pub fn timer_chain_poll(tid: usize) {
    LAST_POLL_TID.store(tid, Ordering::Relaxed);
    let sequence = bump(&USER_POLL);
    let slot = tid % TRACKED_TASK_SLOTS;
    if TRACKED_TID[slot].load(Ordering::Acquire) == tid {
        TRACKED_LAST_POLL[slot].store(sequence, Ordering::Relaxed);
    }
}

fn emit_chain_summary(cpu: usize, has_pending: bool) {
    let current_poll = USER_POLL.load(Ordering::Relaxed);
    let mut line = LineBuf::new();
    let _ = write!(
        line,
        "[CDIAG chain] sum cpu={} pend={} sleep={}/{}/{} arm={} ready={} add={} check={} due={} wake={}/{} sched={}/{}/{} dq={} poll={} last={}/{}/{}/{}/{} net={}/{}/{}/{}/{} blk={}/{}/{}/{}/{}/{}/{}/{} irq=",
        cpu,
        has_pending as usize,
        SLEEP_ENTER.load(Ordering::Relaxed),
        SLEEP_TIMER_EXIT.load(Ordering::Relaxed),
        SLEEP_SIGNAL_EXIT.load(Ordering::Relaxed),
        TIMED_ARM.load(Ordering::Relaxed),
        TIMED_READY.load(Ordering::Relaxed),
        TIMER_ADD.load(Ordering::Relaxed),
        TIMER_CHECK.load(Ordering::Relaxed),
        TIMER_DUE.load(Ordering::Relaxed),
        WAKER_BEGIN.load(Ordering::Relaxed),
        WAKER_END.load(Ordering::Relaxed),
        SCHEDULE_BEGIN.load(Ordering::Relaxed),
        SCHEDULE_END.load(Ordering::Relaxed),
        SCHEDULE_DROP.load(Ordering::Relaxed),
        RUN_DEQUEUE.load(Ordering::Relaxed),
        current_poll,
        LAST_SLEEP_TID.load(Ordering::Relaxed),
        LAST_WAKE_TID.load(Ordering::Relaxed),
        LAST_SCHEDULE_TID.load(Ordering::Relaxed),
        LAST_POLL_TID.load(Ordering::Relaxed),
        LAST_EXIT_TID.load(Ordering::Relaxed),
        AGENT_EXEC.load(Ordering::Relaxed),
        PORT_8080_CONNECT.load(Ordering::Relaxed),
        PORT_8080_ACCEPT.load(Ordering::Relaxed),
        PORT_8080_RX_BYTES.load(Ordering::Relaxed),
        PORT_8080_TX_BYTES.load(Ordering::Relaxed),
        BLOCK_ENQUEUE.load(Ordering::Relaxed),
        BLOCK_SUBMIT.load(Ordering::Relaxed),
        BLOCK_USED.load(Ordering::Relaxed),
        BLOCK_FINISH.load(Ordering::Relaxed),
        BLOCK_IRQ.load(Ordering::Relaxed),
        BLOCK_PUMP.load(Ordering::Relaxed),
        BLOCK_INFLIGHT.load(Ordering::Relaxed),
        BLOCK_PENDING.load(Ordering::Relaxed),
    );
    let online = crate::mm::nr_cpus().min(MAX_PROCESSORS);
    for index in 0..online {
        let _ = write!(
            line,
            "{}{}",
            if index == 0 { "" } else { "," },
            TIMER_CHECK_PER_CPU[index].load(Ordering::Relaxed),
        );
    }
    let _ = writeln!(line, "\r");
    line.emit();

    let previous_poll = LAST_SUMMARY_POLL.swap(current_poll, Ordering::Relaxed);
    if current_poll != 0
        && current_poll == previous_poll
        && STALL_DUMPED
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        hal::println!(
            "[CAGENTDIAG stall] user_poll={} unchanged_for=5s",
            current_poll,
        );
        dump_tracked_tasks();
        #[cfg(target_arch = "loongarch64")]
        crate::smp::tlb::cagentdiag_dump_state();
    }
}

#[inline]
pub fn agent_exec_started() {
    AGENT_EXEC.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn port_8080_connected() {
    PORT_8080_CONNECT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn port_8080_accepted() {
    PORT_8080_ACCEPT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn port_8080_rx(bytes: usize) {
    PORT_8080_RX_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[inline]
pub fn port_8080_tx(bytes: usize) {
    PORT_8080_TX_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[inline]
pub fn block_enqueue() {
    BLOCK_ENQUEUE.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn block_submit() {
    BLOCK_SUBMIT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn block_used() {
    BLOCK_USED.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn block_finish() {
    BLOCK_FINISH.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn block_irq() {
    BLOCK_IRQ.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn block_pump() {
    BLOCK_PUMP.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn block_state(inflight: usize, pending: usize) {
    BLOCK_INFLIGHT.store(inflight, Ordering::Relaxed);
    BLOCK_PENDING.store(pending, Ordering::Relaxed);
}

#[inline]
fn tracked_tag(name: &str) -> usize {
    match name {
        "agent_lite" => 1,
        "timeout" => 2,
        "ss" => 3,
        "wc" => 4,
        "grep" => 5,
        "bash" => 6,
        "simple_llm_server" => 7,
        "sleep" => 8,
        "sh" => 9,
        "busybox" => 10,
        "sync" => 11,
        "poweroff" => 12,
        "systemctl" => 13,
        _ => 0,
    }
}

#[inline]
fn tracked_tag_name(tag: usize) -> &'static str {
    match tag {
        1 => "agent_lite",
        2 => "timeout",
        3 => "ss",
        4 => "wc",
        5 => "grep",
        6 => "bash",
        7 => "simple_llm_server",
        8 => "sleep",
        9 => "sh",
        10 => "busybox",
        11 => "sync",
        12 => "poweroff",
        13 => "systemctl",
        _ => "unknown",
    }
}

#[inline]
pub fn tracked_agent_root(tid: usize) -> usize {
    let slot = tid % TRACKED_TASK_SLOTS;
    (TRACKED_TID[slot].load(Ordering::Acquire) == tid)
        .then(|| TRACKED_AGENT_ROOT[slot].load(Ordering::Relaxed))
        .unwrap_or(0)
}

#[inline]
fn tracked_task_tag(tid: usize) -> usize {
    let slot = tid % TRACKED_TASK_SLOTS;
    (TRACKED_TID[slot].load(Ordering::Acquire) == tid)
        .then(|| TRACKED_TAG[slot].load(Ordering::Relaxed))
        .unwrap_or(0)
}

#[inline]
pub fn tracked_shutdown_chain(tid: usize) -> bool {
    matches!(tracked_task_tag(tid), 11 | 12 | 13)
}

/// 只跟踪题一网络/验证链上的少量程序；普通构建中整个模块不会编译。
pub fn tracked_exec(tid: usize, parent: usize, path: &str) {
    let name = path.rsplit('/').next().unwrap_or("");
    let tag = tracked_tag(name);
    let slot = tid % TRACKED_TASK_SLOTS;
    let existing_root = (TRACKED_TID[slot].load(Ordering::Acquire) == tid)
        .then(|| TRACKED_AGENT_ROOT[slot].load(Ordering::Relaxed))
        .unwrap_or(0);
    let parent_root = tracked_agent_root(parent);
    let agent_root = if name == "agent_lite" {
        tid
    } else if existing_root != 0 {
        existing_root
    } else {
        parent_root
    };
    TRACKED_PARENT[slot].store(parent, Ordering::Relaxed);
    TRACKED_TAG[slot].store(tag, Ordering::Relaxed);
    TRACKED_AGENT_ROOT[slot].store(agent_root, Ordering::Relaxed);
    TRACKED_SYSCALL[slot].store(221, Ordering::Relaxed);
    TRACKED_ARG0[slot].store(0, Ordering::Relaxed);
    TRACKED_ARG1[slot].store(0, Ordering::Relaxed);
    TRACKED_LAST_RESULT[slot].store(0, Ordering::Relaxed);
    TRACKED_LAST_POLL[slot].store(USER_POLL.load(Ordering::Relaxed), Ordering::Relaxed);
    TRACKED_PHASE[slot].store(0, Ordering::Relaxed);
    TRACKED_TID[slot].store(tid, Ordering::Release);
    // 保留所有既有重点程序，并额外展开 agent_lite 的整个子孙 exec 链。
    if tag != 0 || agent_root != 0 {
        hal::println!(
            "[CAGENTDIAG exec] tid={} parent={} root={} image={} path={}",
            tid,
            parent,
            agent_root,
            tracked_tag_name(tag),
            path,
        );
    }
}

/// exec 参数只在 agent 子树打印；前三个参数足以还原 agent 调用的 shell 命令，
/// 又不会把完整环境和无关长参数淹没串口。
pub fn tracked_exec_args(tid: usize, path: &str, argc: usize, arg0: &str, arg1: &str, arg2: &str) {
    let root = tracked_agent_root(tid);
    if root == 0 {
        return;
    }
    hal::println!(
        "[CAGENTDIAG exec-args] tid={} root={} path={} argc={} a0={:?} a1={:?} a2={:?}",
        tid,
        root,
        path,
        argc,
        arg0,
        arg1,
        arg2,
    );
}

/// fork/clone 后子任务在第一次 exec 之前也必须继承 agent root；否则“fork 后直接
/// 运行 shell builtin 并 exit”的子进程会完全逃出谱系。
pub fn tracked_fork(parent: usize, child: usize, flags: usize) {
    let root = tracked_agent_root(parent);
    if root == 0 {
        return;
    }
    let parent_tag = tracked_task_tag(parent);
    let slot = child % TRACKED_TASK_SLOTS;
    TRACKED_PARENT[slot].store(parent, Ordering::Relaxed);
    TRACKED_TAG[slot].store(parent_tag, Ordering::Relaxed);
    TRACKED_AGENT_ROOT[slot].store(root, Ordering::Relaxed);
    TRACKED_SYSCALL[slot].store(usize::MAX, Ordering::Relaxed);
    TRACKED_ARG0[slot].store(0, Ordering::Relaxed);
    TRACKED_ARG1[slot].store(0, Ordering::Relaxed);
    TRACKED_LAST_RESULT[slot].store(0, Ordering::Relaxed);
    TRACKED_LAST_POLL[slot].store(USER_POLL.load(Ordering::Relaxed), Ordering::Relaxed);
    TRACKED_PHASE[slot].store(0, Ordering::Relaxed);
    TRACKED_TID[slot].store(child, Ordering::Release);
    hal::println!(
        "[CAGENTDIAG fork] parent={} child={} root={} image={} flags={:#x}",
        parent,
        child,
        root,
        tracked_tag_name(parent_tag),
        flags,
    );
}

#[inline]
pub fn tracked_syscall_enter(tid: usize, syscall: usize, arg0: usize, arg1: usize) {
    let slot = tid % TRACKED_TASK_SLOTS;
    if TRACKED_TID[slot].load(Ordering::Acquire) != tid {
        TRACKED_PARENT[slot].store(0, Ordering::Relaxed);
        TRACKED_TAG[slot].store(0, Ordering::Relaxed);
        TRACKED_AGENT_ROOT[slot].store(0, Ordering::Relaxed);
        TRACKED_LAST_RESULT[slot].store(0, Ordering::Relaxed);
        TRACKED_LAST_POLL[slot].store(USER_POLL.load(Ordering::Relaxed), Ordering::Relaxed);
        TRACKED_TID[slot].store(tid, Ordering::Release);
    }
    TRACKED_SYSCALL[slot].store(syscall, Ordering::Relaxed);
    TRACKED_ARG0[slot].store(arg0, Ordering::Relaxed);
    TRACKED_ARG1[slot].store(arg1, Ordering::Relaxed);
    TRACKED_PHASE[slot].store(1, Ordering::Release);
}

#[inline]
pub fn tracked_syscall_exit(tid: usize, syscall: usize, result: isize) {
    let slot = tid % TRACKED_TASK_SLOTS;
    if TRACKED_TID[slot].load(Ordering::Acquire) == tid {
        TRACKED_LAST_RESULT[slot].store(result as usize, Ordering::Relaxed);
        let root = TRACKED_AGENT_ROOT[slot].load(Ordering::Relaxed);
        if root != 0 && (result < 0 || matches!(syscall, 220 | 221 | 260 | 435)) {
            hal::println!(
                "[CAGENTDIAG syscall-result] tid={} root={} image={} nr={} ret={}",
                tid,
                root,
                tracked_tag_name(TRACKED_TAG[slot].load(Ordering::Relaxed)),
                syscall,
                result,
            );
        }
        // exit/exit_group may call do_exit before the syscall future returns.
        // Never overwrite the terminal phase published there.
        let _ = TRACKED_PHASE[slot].compare_exchange(1, 0, Ordering::Release, Ordering::Relaxed);
    }
}

/// 退出源头。agent 子树的成功与失败都打印；树外只打印非零状态。
pub fn tracked_exit_source(tid: usize, source: &str, code: usize) {
    let root = tracked_agent_root(tid);
    if root != 0 || code != 0 {
        hal::println!(
            "[CAGENTDIAG exit-source] tid={} root={} image={} source={} raw_status={:#x}",
            tid,
            root,
            tracked_tag_name(tracked_task_tag(tid)),
            source,
            code,
        );
    }
}

/// wait4/waitpid 最终交给用户态的原始状态。打印 parent/child 两侧 root 与
/// image，既能证明内核写回是否被破坏，也能区分 shell 真失败与 agent 误判。
pub fn tracked_wait_status(parent: usize, child: usize, status_ptr: usize, raw_status: usize) {
    let parent_root = tracked_agent_root(parent);
    let child_root = tracked_agent_root(child);
    if parent_root != 0 || child_root != 0 || raw_status != 0 {
        hal::println!(
            "[CAGENTDIAG wait-status] parent={} parent_root={} parent_image={} child={} child_root={} child_image={} status_ptr={:#x} raw_status={:#x}",
            parent,
            parent_root,
            tracked_tag_name(tracked_task_tag(parent)),
            child,
            child_root,
            tracked_tag_name(tracked_task_tag(child)),
            status_ptr,
            raw_status,
        );
    }
}

pub fn tracked_wait_copy(parent: usize, child: usize, status_ptr: usize, raw_status: usize) {
    let parent_root = tracked_agent_root(parent);
    let child_root = tracked_agent_root(child);
    if parent_root != 0 || child_root != 0 || raw_status != 0 {
        hal::println!(
            "[CAGENTDIAG wait-copy-ok] parent={} child={} parent_root={} child_root={} status_ptr={:#x} raw_status={:#x}",
            parent,
            child,
            parent_root,
            child_root,
            status_ptr,
            raw_status,
        );
    }
}

/// 信号的投递、分派和默认终止三个阶段共用这一格式。agent 子树打印全部信号，
/// 树外仍保留致命信号，以便识别 timeout 的 SIGTERM/SIGKILL 链。
pub fn tracked_signal(tid: usize, stage: &str, signo: usize) {
    let root = tracked_agent_root(tid);
    if root != 0
        || matches!(
            signo,
            crate::signal::SIGKILL
                | crate::signal::SIGTERM
                | crate::signal::SIGSEGV
                | crate::signal::SIGBUS
                | crate::signal::SIGILL
        )
    {
        hal::println!(
            "[CAGENTDIAG signal] tid={} root={} image={} stage={} signo={}",
            tid,
            root,
            tracked_tag_name(tracked_task_tag(tid)),
            stage,
            signo,
        );
    }
}

/// 与 fs-readwrite 判定直接相关的命名文件生命周期。只打印目标输入、判题输出，
/// 或 agent 子树主动触碰的文件；普通 CAgent/正式构建不受影响。
pub fn tracked_fs(
    tid: usize,
    op: &str,
    fd: isize,
    flags: usize,
    offset: usize,
    size: usize,
    path: &str,
) {
    let root = tracked_agent_root(tid);
    let relevant = path.contains("test_input.txt") || path.contains("cagent_fs-readwrite");
    if root == 0 && !relevant {
        return;
    }
    hal::println!(
        "[CAGENTDIAG fs] tid={} root={} image={} op={} fd={} flags={:#x} off={} size={} path={}",
        tid,
        root,
        tracked_tag_name(tracked_task_tag(tid)),
        op,
        fd,
        flags,
        offset,
        size,
        path,
    );
}

#[inline]
pub fn tracked_task_exit(tid: usize) {
    let slot = tid % TRACKED_TASK_SLOTS;
    if TRACKED_TID[slot].load(Ordering::Acquire) == tid {
        TRACKED_PHASE[slot].store(2, Ordering::Release);
    }
}

/// 看门狗的进程/系统调用首现场。只扫描固定原子表，不分配、不取任务表锁。
pub fn dump_tracked_tasks() {
    for slot in 0..TRACKED_TASK_SLOTS {
        let tid = TRACKED_TID[slot].load(Ordering::Acquire);
        if tid == 0 {
            continue;
        }
        let tag = TRACKED_TAG[slot].load(Ordering::Relaxed);
        let root = TRACKED_AGENT_ROOT[slot].load(Ordering::Relaxed);
        let phase = TRACKED_PHASE[slot].load(Ordering::Acquire);
        if (phase == 2 && root == 0 && !matches!(tag, 11 | 12 | 13))
            || (phase == 0 && tag == 0 && root == 0)
        {
            continue;
        }
        hal::println!(
            "[CAGENTDIAG task-state] tid={} parent={} root={} image={} phase={} syscall={} result={} arg0={:#x} arg1={:#x} last_poll={}",
            tid,
            TRACKED_PARENT[slot].load(Ordering::Relaxed),
            root,
            tracked_tag_name(tag),
            phase,
            TRACKED_SYSCALL[slot].load(Ordering::Relaxed),
            TRACKED_LAST_RESULT[slot].load(Ordering::Relaxed) as isize,
            TRACKED_ARG0[slot].load(Ordering::Relaxed),
            TRACKED_ARG1[slot].load(Ordering::Relaxed),
            TRACKED_LAST_POLL[slot].load(Ordering::Relaxed),
        );
    }
}

#[inline]
fn record(kind: usize, tid: usize, a: usize, b: usize, c: usize) {
    let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let slot = &EVENTS[sequence % EVENT_CAP];
    // Publish sequence last.  A concurrent dump either observes the complete
    // new event or rejects the slot as overwritten/torn.
    slot.kind.store(kind, Ordering::Relaxed);
    slot.tid.store(tid, Ordering::Relaxed);
    slot.a.store(a, Ordering::Relaxed);
    slot.b.store(b, Ordering::Relaxed);
    slot.c.store(c, Ordering::Relaxed);
    slot.sequence.store(sequence, Ordering::Release);
}

/// Record a completed COW transition.
///
/// `vpn`, `old_ppn`, and `new_ppn` are sufficient to distinguish a real copy
/// from the owners==1 permission-reuse path without retaining frame pointers.
#[inline]
pub fn record_cow(tid: usize, copied: bool, vpn: usize, old_ppn: usize, new_ppn: usize) {
    record(
        if copied {
            KIND_COW_COPY
        } else {
            KIND_COW_REUSE
        },
        tid,
        vpn,
        old_ppn,
        new_ppn,
    );
}

/// Record small regular-file traffic relevant to the fs-readwrite testcase.
#[inline]
pub fn record_file_io(tid: usize, write: bool, fd: usize, user_addr: usize, result: usize) {
    record(
        if write {
            KIND_FILE_WRITE
        } else {
            KIND_FILE_READ
        },
        tid,
        fd,
        user_addr,
        result,
    );
}

/// Print a named fs-readwrite operation.  The call site filters paths first;
/// the global cap prevents a broken loop from flooding the serial stream.
pub fn print_named_io(
    tid: usize,
    write: bool,
    fd: usize,
    user_addr: usize,
    requested: usize,
    result: usize,
    answer_marker: bool,
    path: &str,
) {
    if NAMED_IO_LINES.fetch_add(1, Ordering::Relaxed) >= 48 {
        return;
    }
    crate::println!(
        "[CDIAG io] tid={} op={} fd={} buf={:#x} req={} ret={} marker={} path={}",
        tid,
        if write { "write" } else { "read" },
        fd,
        user_addr,
        requested,
        result,
        answer_marker as usize,
        path,
    );
}

/// Dump the recent COW/file-I/O causal window for an invalid or denied fault.
/// At most four failures are expanded; subsequent faults still follow normal
/// SIGSEGV handling without diagnostic amplification.
pub fn dump_fault(
    reason: &str,
    tid: usize,
    va: usize,
    access: usize,
    pte_bits: usize,
    vma_start: usize,
    vma_end: usize,
    vma_count: usize,
) {
    if FAILURE_DUMPS.fetch_add(1, Ordering::Relaxed) >= 4 {
        return;
    }
    crate::println!(
        "[CDIAG fault] reason={} tid={} va={:#x} access={:#x} pte={:#x} vma={:#x}..{:#x} count={}",
        reason,
        tid,
        va,
        access,
        pte_bits,
        vma_start,
        vma_end,
        vma_count,
    );

    let end = NEXT_SEQUENCE.load(Ordering::Acquire);
    let start = end.saturating_sub(DUMP_COUNT);
    for sequence in start..end {
        if sequence == 0 {
            continue;
        }
        let slot = &EVENTS[sequence % EVENT_CAP];
        if slot.sequence.load(Ordering::Acquire) != sequence {
            continue;
        }
        let kind = slot.kind.load(Ordering::Relaxed);
        let event_tid = slot.tid.load(Ordering::Relaxed);
        let a = slot.a.load(Ordering::Relaxed);
        let b = slot.b.load(Ordering::Relaxed);
        let c = slot.c.load(Ordering::Relaxed);
        crate::println!(
            "[CDIAG recent] seq={} kind={} tid={} a={:#x} b={:#x} c={:#x}",
            sequence,
            kind,
            event_tid,
            a,
            b,
            c,
        );
    }
}
