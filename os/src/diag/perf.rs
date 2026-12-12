//! 低扰动内核性能剖面（feature `perfdiag`，默认关闭）。
//!
//! 高频热路径只写本核独占缓存行中的 Relaxed 原子计数；定时器约每四秒
//! 汇总一次增量并通过固定栈缓冲直写 UART。它用于定位 BuildStorm 的
//! 调度、IPI/TLB、内存、锁和块 I/O 瓶颈，不进入官方评分构建。

use core::fmt::Write;
use core::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};

use hal::board::MAX_PROCESSORS;
use hal::constant::{Constant, ConstantsHal};
use hal::instruction::{Instruction, InstructionHal};
use hal::timer::{Timer, TimerHal};

use crate::sync::CacheAligned;

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum Event {
    Syscall,
    PageFault,
    CowCopy,
    UaccessFast,
    UaccessSlow,
    SchedPoll,
    KernPoll,
    UserTimeNs,
    KernelTimeNs,
    KernTaskSample,
    KernTaskTicks,
    IdleSample,
    IdleTicks,
    UserWake,
    KernWake,
    PinnedWake,
    RunEnqueue,
    RunDequeue,
    Idle,
    StealScan,
    StealHit,
    StealTask,
    StealRedistributed,
    IdleOverflow,
    PreemptRequest,
    PreemptYield,
    PreemptSolo,
    PreemptLockMiss,
    RtYield,
    IpiTlbSend,
    IpiReschedSend,
    IpiIoSend,
    IpiCoalesced,
    IpiTlbCoalesced,
    IpiRecv,
    TlbBatch,
    TlbTarget,
    TlbWaitSpin,
    TlbWaitCall,
    TlbWaitSample,
    TlbWaitTicks,
    TlbLazyScope,
    TlbLazyReentry,
    TlbLocalPage,
    TlbLocalFull,
    TlbRemotePage,
    TlbRemoteFull,
    TlbKindFull,
    TlbKindAsid,
    TlbKindPage,
    TlbCauseAddr,
    TlbCauseAll,
    TlbCauseMask,
    TlbCauseScope,
    TlbCauseScopeAddr,
    TlbCauseBatch,
    TlbCauseEpoch,
    TlbMailboxConflict,
    TlbMailboxEmptyFallback,
    FrameFast,
    FrameReclaim,
    FrameFail,
    PageCacheHit,
    PageCacheMiss,
    PageCacheWait,
    BlockReadSubmit,
    BlockReadDone,
    BlockWriteSubmit,
    BlockWriteDone,
    BlockWaitIrq,
    BlockWaitPoll,
    MutexContended,
    MutexSpinChunk,
    RwReadContended,
    RwWriteContended,
    ConsoleDrain,
    ConsoleBytes,
    ConsoleYield,
    ConsoleSleep,
    TimerFire,
    GuardedTimerWake,
    StaleTimerDrop,
    WakerSameWake,
    WakerSameDedup,
    WakerDisplacedWake,
    NetLoop,
    WritebackLoop,
    // Process, synchronization and IPC.
    TaskFork,
    TaskCloneSharedVm,
    TaskCowFork,
    TaskExec,
    TaskExit,
    TaskWaitSleep,
    ExecArgBytes,
    ExecRustcLife,
    ExecRustcTicks,
    ExecBuildLife,
    ExecBuildTicks,
    ExecCcLife,
    ExecCcTicks,
    ExecLinkLife,
    ExecLinkTicks,
    ExecCargoLife,
    ExecCargoTicks,
    ExecShellLife,
    ExecShellTicks,
    ExecOtherLife,
    ExecOtherTicks,
    FutexWait,
    FutexPark,
    FutexSpurious,
    FutexWake,
    FutexWoken,
    FutexRequeue,
    PipeRead,
    PipeWrite,
    PipeReadBytes,
    PipeWriteBytes,
    PipeReadPending,
    PipeWritePending,
    PipeWakeBatch,
    PipeWoken,
    PipeReadyRace,
    PollCall,
    PollPending,
    GetcpuCall,
    GetcpuActualNonzero,
    AffinityGet,
    AffinityGetErr,
    UnknownRseq,
    // Syscall/VFS/MM shape.
    SysOpen,
    SysClose,
    SysStat,
    SysGetdents,
    MmapAnon,
    MmapFile,
    MunmapPages,
    MprotectPages,
    Brk,
    PfRace,
    PfDirty,
    PfSharedWrite,
    PfCowReuse,
    PfLazyData,
    PfLazyStack,
    PfLazyHeap,
    PfLazyMmap,
    PfFileReady,
    PfFileCold,
    FaultAroundBatch,
    FaultAroundMapped,
    FaultAroundCall,
    FaultAroundSample,
    FaultAroundCandidate,
    FaultAroundReady,
    FaultAroundMapFail,
    FaultAroundPrepTicks,
    FaultAroundMapTicks,
    FaultAroundFenceTicks,
    VmLockCall,
    VmLockSample,
    VmLockWaitTicks,
    VmLockHoldTicks,
    PathWalk,
    PathComponent,
    PathMiss,
    PathSnapshot,
    PathSnapshotEntry,
    PathWalkSample,
    PathWalkTicks,
    // Native ext4 allocation and write amplification.
    Ext4Create,
    Ext4CreateDir,
    Ext4InodeAlloc,
    Ext4InodeGroupTry,
    Ext4InodeBusy,
    Ext4InodeScan,
    Ext4BlockAlloc,
    Ext4BlockGoalHit,
    Ext4BlockGoalMiss,
    Ext4BlockGroupTry,
    Ext4BlockBusy,
    Ext4BlockScan,
    Ext4WriteCall,
    Ext4WriteBytes,
    Ext4WriteSample,
    Ext4WriteTicks,
    Ext4BlockAllocSample,
    Ext4BlockAllocTicks,
    CacheWriteCall,
    CacheWriteSample,
    CacheWriteTicks,
    PageReadyWaitSample,
    PageReadyWaitTicks,
    DirLookupCall,
    DirLookupHit,
    DirLookupMiss,
    DirLookupBlocks,
    DirLookupEntries,
    DirReadCall,
    DirReadBlocks,
    DirReadEntries,
    BcHit,
    BcMiss,
    BcOwnedCopy,
    BcFileHit,
    BcFileMiss,
    BcSoftPressure,
    BcHardWriteback,
    BcDirtyDelegated,
    BcCleanEvict,
    BcNoEvictable,
    BcInsert,
    BcFillRace,
    BcWritebackWake,
    BcWritebackCoalesced,
    BcWritebackBatch,
    BcWritebackSelected,
    BcPressureBatch,
    BcPressureSelected,
    BcExplicitBatch,
    BcExplicitSelected,
    BcTargetBatch,
    BcTargetSelected,
    BcWritebackComplete,
    BcWritebackRedirty,
    BcVictimScanCall,
    BcVictimScanEntries,
    BcVictimDirtyChosen,
    BcVictimDirtyWithClean,
    FsReadCall,
    FsWriteCall,
    FsReadBytes,
    FsWriteBytes,
    IoFairYield,
    DirtyPageTransition,
    WritebackPage,
    // Allocator and reclaim slow paths only; cache hits stay uninstrumented.
    HeapBuddyAlloc,
    HeapBuddyFail,
    HeapBuddyFree,
    HeapDrain,
    InodePageFuture,
    InodeReadFuture,
    InodeWriteFuture,
    FrameRefill,
    FrameRefillPages,
    FrameGlobalAlloc,
    FrameGlobalFail,
    FrameGlobalFree,
    FrameRescueSpin,
    // VirtIO queue and kswapd behaviour.
    BlockEnqueue,
    BlockQueueFull,
    BlockCompleteBatch,
    BlockWake,
    BlockLatencySample,
    BlockQueueTicks,
    BlockDeviceTicks,
    BlockTotalTicks,
    BlockReadQueueTicks,
    BlockWriteQueueTicks,
    BlockReadDeviceTicks,
    BlockWriteDeviceTicks,
    BlockReadTotalTicks,
    BlockWriteTotalTicks,
    MutexWaitSample,
    MutexWaitTicks,
    RwReadWaitSample,
    RwWriteWaitSample,
    RwReadWaitTicks,
    RwWriteWaitTicks,
    RunqSample,
    RunqActive,
    RunqLocalDepth,
    RunqStealDepth,
    RunqRtDepth,
    RunqStrandedCandidate,
    KswapdWoke,
    KswapdFrameLow,
    KswapdFlushPage,
    KswapdShrink,
    KswapdRecover,
    Count,
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum Gauge {
    FramesFree,
    FrameCache,
    HeapUser,
    HeapActual,
    PageCachePages,
    DirtyInodes,
    BlockCacheEntries,
    Count,
}

const EVENT_COUNT: usize = Event::Count as usize;

struct PerCpuCounters {
    values: [AtomicU64; EVENT_COUNT],
}

impl PerCpuCounters {
    const fn new() -> Self {
        Self {
            values: [const { AtomicU64::new(0) }; EVENT_COUNT],
        }
    }
}

// 各核热写槽独占缓存行，避免诊断器自身制造伪共享。
static COUNTERS: [CacheAligned<PerCpuCounters>; MAX_PROCESSORS] =
    [const { CacheAligned::new(PerCpuCounters::new()) }; MAX_PROCESSORS];
static LAST_TOTALS: [AtomicU64; EVENT_COUNT] = [const { AtomicU64::new(0) }; EVENT_COUNT];
static REPORT_SEQ: AtomicUsize = AtomicUsize::new(0);
static LAST_REPORT_TICKS: AtomicUsize = AtomicUsize::new(0);

// `la_phase_marker.c` 用 getpid 的两个无副作用参数向 perfdiag 传递相边界。
// QEMU 插件在陷入入口识别同一组常量；内核侧还必须在 Phase BEGIN 真正开始
// 用户工作负载前丢弃启动期计数，否则第一个 16 秒报告会混入整个 boot。
pub const PHASE_MARKER_MAGIC: usize = 0x5259_4f53_5048_4131;
pub const PHASE_MARKER_BEGIN: usize = 0x4245_4749_4e00_0001;
pub const PHASE_MARKER_END: usize = 0x454e_4400_0000_0002;
const PHASE_MARKER_SYSCALL_GETPID: usize = 172;

const MARKER_IDLE: usize = 0;
const MARKER_BEGIN_REQUEST: usize = 1;
const MARKER_BEGIN_ACK: usize = 2;
const MARKER_END_REQUEST: usize = 3;
const MARKER_END_ACK: usize = 4;
static MARKER_STATE: AtomicUsize = AtomicUsize::new(MARKER_IDLE);
static GAUGES: [AtomicUsize; Gauge::Count as usize] =
    [const { AtomicUsize::new(0) }; Gauge::Count as usize];
static RUNQ_MAX: AtomicUsize = AtomicUsize::new(0);
static BLOCK_INFLIGHT_MAX: AtomicUsize = AtomicUsize::new(0);
static BLOCK_PENDING_MAX: AtomicUsize = AtomicUsize::new(0);
static TLB_WAIT_MAX: AtomicUsize = AtomicUsize::new(0);
static LAST_CPU_USER: [AtomicU64; MAX_PROCESSORS] = [const { AtomicU64::new(0) }; MAX_PROCESSORS];
static LAST_CPU_IDLE: [AtomicU64; MAX_PROCESSORS] = [const { AtomicU64::new(0) }; MAX_PROCESSORS];
// Latest lane depths are published by the queue owner with one relaxed store.
// The 10 Hz timer sampler consumes the snapshot, avoiding cross-core queue
// locks and avoiding three hot global atomics per enqueue/dequeue.
static RUNQ_PACKED: [AtomicU64; MAX_PROCESSORS] = [const { AtomicU64::new(0) }; MAX_PROCESSORS];
static TIMER_SAMPLE_SEQ: [AtomicUsize; MAX_PROCESSORS] =
    [const { AtomicUsize::new(0) }; MAX_PROCESSORS];

#[inline(always)]
pub fn inc(_event: Event) {
    // Legacy broad counters are deliberately disabled in the focused pass.
    // Their millions of AMOs under TCG changed the workload by more than 5x.
}

#[inline(always)]
pub fn add(_event: Event, _value: usize) {
    // See `inc`: targeted probes below update their own sparse counters.
}

/// Increment an existing per-hart event and select one in `mask + 1` calls.
/// `mask` must be `2^n - 1`; the returned sample reuses the same hot counter
/// update instead of adding a second sampling cacheline.
#[inline(always)]
pub fn inc_and_sample(_event: Event, _mask: u64) -> bool {
    false
}

/// Raw monotonic platform timer ticks. RV official QEMU uses 10 MHz; the
/// reporter prints raw ticks so the diagnostic never hides a runtime divide in
/// a hot path and never mislabels `time` as hardware cycle/instret.
#[inline(always)]
pub fn ticks() -> usize {
    crate::timer::get_current_time()
}

/// Function-scope sampler that also covers early returns. The call counter is
/// exact; only one in `mask + 1` calls reads the timer at entry/exit.
pub struct SampleScope {
    start: Option<usize>,
    sample_event: Event,
    ticks_event: Event,
}

impl SampleScope {
    #[inline(always)]
    pub fn begin(call_event: Event, sample_event: Event, ticks_event: Event, mask: u64) -> Self {
        let sampled = inc_and_sample(call_event, mask);
        Self {
            start: sampled.then(ticks),
            sample_event,
            ticks_event,
        }
    }
}

impl Drop for SampleScope {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(start) = self.start {
            inc(self.sample_event);
            add(self.ticks_event, ticks().wrapping_sub(start));
        }
    }
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum ExecClass {
    None = 0,
    Rustc,
    BuildScript,
    Cc,
    Link,
    Cargo,
    Shell,
    Other,
}

pub const EXEC_CLASS_COUNT: usize = 8;

#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    None = 0,
    Futex,
    WaitChild,
    FileRead,
    FileWrite,
    PipeRead,
    PipeWrite,
    Poll,
    Sleep,
    OtherIo,
    Count,
}

impl WaitReason {
    #[inline(always)]
    pub fn from_raw(raw: usize) -> Self {
        match raw {
            1 => Self::Futex,
            2 => Self::WaitChild,
            3 => Self::FileRead,
            4 => Self::FileWrite,
            5 => Self::PipeRead,
            6 => Self::PipeWrite,
            7 => Self::Poll,
            8 => Self::Sleep,
            9 => Self::OtherIo,
            _ => Self::None,
        }
    }
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum VmOp {
    Mmap = 0,
    Munmap,
    Mprotect,
    Brk,
    ForkCow,
    UserFault,
    KernelFault,
    FutexKey,
    Other,
    Count,
}

impl VmOp {
    #[inline(always)]
    pub fn from_raw(raw: usize) -> Self {
        match raw {
            0 => Self::Mmap,
            1 => Self::Munmap,
            2 => Self::Mprotect,
            3 => Self::Brk,
            4 => Self::ForkCow,
            5 => Self::UserFault,
            6 => Self::KernelFault,
            7 => Self::FutexKey,
            _ => Self::Other,
        }
    }
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum BlockProfile {
    SyncRead = 0,
    SyncWrite,
    UserAsyncRead,
    UserAsyncWrite,
    KernelAsyncRead,
    KernelAsyncWrite,
    Flush,
    Count,
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum SyscallFamily {
    Read = 0,
    Write,
    FsMeta,
    Vm,
    Futex,
    Wait,
    Spawn,
    Exec,
    Sync,
    Poll,
    Other,
    Count,
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum FaultKind {
    ValidRace = 0,
    DirtyBit,
    StaleWritable,
    SharedWrite,
    CowCopy,
    CowReuse,
    LazyData,
    LazyStack,
    LazyHeap,
    LazyMmap,
    FileReady,
    FileCold,
    Error,
    Count,
}

#[derive(Clone, Copy)]
pub struct SyscallSample {
    family: SyscallFamily,
    class: usize,
    kernel_ns: usize,
    wall_ticks: usize,
}

impl BlockProfile {
    #[inline(always)]
    pub fn from_raw(raw: usize) -> Self {
        match raw {
            0 => Self::SyncRead,
            1 => Self::SyncWrite,
            2 => Self::UserAsyncRead,
            3 => Self::UserAsyncWrite,
            4 => Self::KernelAsyncRead,
            5 => Self::KernelAsyncWrite,
            _ => Self::Flush,
        }
    }
}

const WAIT_REASON_COUNT: usize = WaitReason::Count as usize;
const VM_OP_COUNT: usize = VmOp::Count as usize;
const BLOCK_PROFILE_COUNT: usize = BlockProfile::Count as usize;
const SYSCALL_FAMILY_COUNT: usize = SyscallFamily::Count as usize;
const FAULT_KIND_COUNT: usize = FaultKind::Count as usize;
const EXEC_WAIT_SLOTS: usize = EXEC_CLASS_COUNT * WAIT_REASON_COUNT;
const BLOCK_CLASS_SLOTS: usize = BLOCK_PROFILE_COUNT * EXEC_CLASS_COUNT;
const SYSCALL_CLASS_SLOTS: usize = SYSCALL_FAMILY_COUNT * EXEC_CLASS_COUNT;
const FAULT_CLASS_SLOTS: usize = FAULT_KIND_COUNT * EXEC_CLASS_COUNT;
const QUEUE_DEPTH_BUCKETS: usize = 7;

struct PerCpuActive {
    user: [AtomicU64; EXEC_CLASS_COUNT],
    kernel: [AtomicU64; EXEC_CLASS_COUNT],
}

impl PerCpuActive {
    const fn new() -> Self {
        Self {
            user: [const { AtomicU64::new(0) }; EXEC_CLASS_COUNT],
            kernel: [const { AtomicU64::new(0) }; EXEC_CLASS_COUNT],
        }
    }
}

struct KernelPcTable {
    pcs: [AtomicUsize; 64],
    counts: [AtomicU64; 64],
}

struct PerCpuTlbBatch {
    hist: [AtomicU64; 6],
}

impl PerCpuTlbBatch {
    const fn new() -> Self {
        Self {
            hist: [const { AtomicU64::new(0) }; 6],
        }
    }
}

impl KernelPcTable {
    const fn new() -> Self {
        Self {
            pcs: [const { AtomicUsize::new(0) }; 64],
            counts: [const { AtomicU64::new(0) }; 64],
        }
    }
}

static SAMPLE_STATE: [CacheAligned<AtomicU64>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicU64::new(0)) }; MAX_PROCESSORS];
static ACTIVE_SAMPLES: [CacheAligned<PerCpuActive>; MAX_PROCESSORS] =
    [const { CacheAligned::new(PerCpuActive::new()) }; MAX_PROCESSORS];
static KERNEL_PC: [CacheAligned<KernelPcTable>; MAX_PROCESSORS] =
    [const { CacheAligned::new(KernelPcTable::new()) }; MAX_PROCESSORS];
static TLB_BATCH_SIZE: [CacheAligned<PerCpuTlbBatch>; MAX_PROCESSORS] =
    [const { CacheAligned::new(PerCpuTlbBatch::new()) }; MAX_PROCESSORS];

// ═══ 探针① 用户 PC 采样（本轮头号盲区：92% user_ns 归账）═════════════════════
//
// on_timer_tick 现在在 !in_kernel 时把被打断的**用户 sepc**（trap/mod.rs 已把
// user 路径的 trap_era=sepc 透传进来）按三条轴归类：
//   (a) VMA 文件 backing —— 用**固定用户地址空间布局**做无锁区间判定（下）。
//   (b) 分相 phase —— phase-1(xtask warmup) vs phase-2(buildstorm)，见 [`Phase`]。
//   (c) 任务类 —— rustc/cargo/sh/ld…，复用 `task.perf_exec_class()`。
// 另在每核 Misra-Gries 表里记最热的用户 PC（深维度热点），report 打印 top-N。

/// 分相轴：phase-1 = xtask 446 预热编译，phase-2 = BUILDSTORM 正赛。
/// 无 in-kernel 触发信号 ⇒ 默认 phase-1；由 [`set_phase`] 显式翻。
pub const PHASE_COUNT: usize = 2;
static CURRENT_PHASE: AtomicUsize = AtomicUsize::new(0);

/// 翻到指定相（0=phase-1, 1=phase-2）。低频调用（相边界只发生一次）。
#[inline(always)]
pub fn set_phase(phase: usize) {
    CURRENT_PHASE.store(phase.min(PHASE_COUNT - 1), Ordering::Relaxed);
}

#[inline(always)]
fn current_phase() -> usize {
    CURRENT_PHASE.load(Ordering::Relaxed)
}

/// 用户 PC 的 **VMA 文件 backing 近似**分类。
///
/// 中断安全的关键：这里**只做纯算术区间比较**，不 walk VMA 树、不取任何锁，
/// 用的全是编译期已知的固定用户地址空间布局常量（`hal::constant`）。精确的
/// 「PTE→VMA→file」映射需要在采样时快照每任务边界或在 report 上下文取 mm 锁，
/// 二者都会把锁引进中断上下文，故本轮用布局启发式：它足以回答「用户时间落在
/// 主 exe / 动态链接器 / mmap 的 libc / 栈」这一层的归账问题，且零锁零风险。
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum UserRegion {
    /// 低地址：主 exe .text/.data + brk 匿名堆（二者相邻，固定布局无法再细分，
    /// 精确切分需缓存每任务 brk 边界——留作后续 TCB 快照）。
    ExeLow = 0,
    /// 动态链接器 ld.so（装在 `DL_INTERP_OFFSET`）。
    DynLinker,
    /// 共享映射区（`USER_SHARE`）。
    Share,
    /// 文件 mmap 区（`USER_FILE`）：glibc/musl libc.so 等按需映射落此。
    FileMmap,
    /// 用户栈（`USER_STACK`）。
    Stack,
    /// 其余匿名 mmap/空洞。
    Other,
    Count,
}
const USER_REGION_COUNT: usize = UserRegion::Count as usize;
const USER_REGION_NAMES: [&str; USER_REGION_COUNT] =
    ["exe/heap", "ld.so", "share", "file-mmap", "stack", "other"];

#[inline(always)]
fn classify_user_region(pc: usize) -> usize {
    let end = Constant::USER_ADDR_SPACE.end;
    if pc >= Constant::USER_STACK_BOTTOM && pc < end {
        return UserRegion::Stack as usize;
    }
    if pc >= Constant::USER_FILE_BEG && pc <= Constant::USER_FILE_END {
        return UserRegion::FileMmap as usize;
    }
    if pc >= Constant::USER_SHARE_BEG && pc <= Constant::USER_SHARE_END {
        return UserRegion::Share as usize;
    }
    // 动态链接器装在 DL_INTERP_OFFSET；给它一个 256 MiB 的窗口足够覆盖其 .text。
    let interp = Constant::DL_INTERP_OFFSET;
    if pc >= interp && pc < interp + 0x1000_0000 {
        return UserRegion::DynLinker as usize;
    }
    if pc < interp {
        // 主 exe（低地址装载）与其后的 brk 堆。
        return UserRegion::ExeLow as usize;
    }
    UserRegion::Other as usize
}

struct PerCpuUserSamp {
    /// region × exec-class 直方图（广维度 a×c）。
    region_class: [AtomicU64; USER_REGION_COUNT * EXEC_CLASS_COUNT],
    /// region × phase 直方图（广维度 a×b）。
    region_phase: [AtomicU64; USER_REGION_COUNT * PHASE_COUNT],
}

impl PerCpuUserSamp {
    const fn new() -> Self {
        Self {
            region_class: [const { AtomicU64::new(0) }; USER_REGION_COUNT * EXEC_CLASS_COUNT],
            region_phase: [const { AtomicU64::new(0) }; USER_REGION_COUNT * PHASE_COUNT],
        }
    }
}

static USER_SAMP: [CacheAligned<PerCpuUserSamp>; MAX_PROCESSORS] =
    [const { CacheAligned::new(PerCpuUserSamp::new()) }; MAX_PROCESSORS];
/// 每核用户 PC 热点表（Misra-Gries，与 KERNEL_PC 同构，深维度 top-N）。
static USER_PC: [CacheAligned<KernelPcTable>; MAX_PROCESSORS] =
    [const { CacheAligned::new(KernelPcTable::new()) }; MAX_PROCESSORS];

// ═══ 探针③ 装叶是否发 sfence（服务 sfence-lazy A/B、phase-1 头号刷源）═══════════
static FAULT_INSTALL_TOTAL: AtomicU64 = AtomicU64::new(0);
static FAULT_INSTALL_SFENCE: AtomicU64 = AtomicU64::new(0);

/// 缺页装叶记账：`did_sfence` = 本次把叶 PTE 从 invalid→valid 后是否发了
/// `sfence.vma`。回答「sfence-lazy 是否已在 baseline」：若 total≫sfence≈0，
/// 说明装叶不刷已生效。调用点应加在 mm 缺页装叶处（perfdiag 门控、语义惰性）。
#[inline(always)]
pub fn record_fault_install(did_sfence: bool) {
    FAULT_INSTALL_TOTAL.fetch_add(1, Ordering::Relaxed);
    if did_sfence {
        FAULT_INSTALL_SFENCE.fetch_add(1, Ordering::Relaxed);
    }
}

// ═══ 探针④ 缺页空间聚簇度（fault-around 机会）═══════════════════════════════════
//
// 问题：fault-around（一次缺页顺带装 K 张相邻已就绪页）到底能省多少陷入？答案取决
// 于缺页在地址空间里是否**空间聚簇**——若相邻页尚未驻留、且访问呈顺序推进，装 K 页
// 就省 K 次「用户↔内核 trap + vmspace 锁 + 页表遍历」。
//
// 廉价、缺页上下文安全的度量：每次**惰性装叶**缺页时（此刻已持 vmspace 锁），对紧邻的
// 前/后一页各做一次 `find_pte`（纯页表只读遍历，不建表、不分配、不取额外锁，未映射区
// 优雅返回 None），记该页当前是否已驻留（valid PTE）：
//   - `next_resident`：faulting VPN + 1 已驻留。
//   - `prev_resident`：faulting VPN − 1 已驻留。
// 判读（把「聚簇」拆成方向）：
//   * prev 高、next 低  ⇒ **前向顺序扫描**（编译器/ld.so 连续读同一 ELF/库的典型形态）：
//     此时向后预装 vpn+1..+K 直接省掉后续那 K 次陷入 —— fault-around 收益最大的信号。
//   * next 也高          ⇒ 相邻页多已装好（fault-around 或前序缺页已覆盖），可省余量小。
//   * 两者皆低          ⇒ 孤立/随机缺页，fault-around 预装多半白费。
// 全局 AMO 只在惰性装叶这条相对稀疏的路径上触发（valid-PTE 改写/伪缺页兜底不计），
// 扰动可忽略；perfdiag 门控，生产零开销。
static FAULT_CLUSTER_TOTAL: AtomicU64 = AtomicU64::new(0);
static FAULT_CLUSTER_NEXT_RESIDENT: AtomicU64 = AtomicU64::new(0);
static FAULT_CLUSTER_PREV_RESIDENT: AtomicU64 = AtomicU64::new(0);

/// 缺页空间聚簇记账。`next_resident`/`prev_resident` = 惰性装叶缺页发生时，紧邻的
/// 后/前一页是否已有 valid PTE。调用点在 mm 惰性装叶路径（perfdiag 门控、只读遍历）。
#[inline(always)]
pub fn record_fault_cluster(next_resident: bool, prev_resident: bool) {
    FAULT_CLUSTER_TOTAL.fetch_add(1, Ordering::Relaxed);
    if next_resident {
        FAULT_CLUSTER_NEXT_RESIDENT.fetch_add(1, Ordering::Relaxed);
    }
    if prev_resident {
        FAULT_CLUSTER_PREV_RESIDENT.fetch_add(1, Ordering::Relaxed);
    }
}

static EXEC_DONE: [AtomicU64; EXEC_CLASS_COUNT] = [const { AtomicU64::new(0) }; EXEC_CLASS_COUNT];
static EXEC_WALL_TICKS: [AtomicU64; EXEC_CLASS_COUNT] =
    [const { AtomicU64::new(0) }; EXEC_CLASS_COUNT];
static EXEC_USER_NS: [AtomicU64; EXEC_CLASS_COUNT] =
    [const { AtomicU64::new(0) }; EXEC_CLASS_COUNT];
static EXEC_KERNEL_NS: [AtomicU64; EXEC_CLASS_COUNT] =
    [const { AtomicU64::new(0) }; EXEC_CLASS_COUNT];
static EXEC_WAIT_COUNT: [AtomicU64; EXEC_WAIT_SLOTS] =
    [const { AtomicU64::new(0) }; EXEC_WAIT_SLOTS];
static EXEC_BLOCKED_TICKS: [AtomicU64; EXEC_WAIT_SLOTS] =
    [const { AtomicU64::new(0) }; EXEC_WAIT_SLOTS];
static EXEC_READY_TICKS: [AtomicU64; EXEC_WAIT_SLOTS] =
    [const { AtomicU64::new(0) }; EXEC_WAIT_SLOTS];

static VM_SAMPLE_COUNT: [AtomicU64; VM_OP_COUNT] = [const { AtomicU64::new(0) }; VM_OP_COUNT];
static VM_WAIT_TICKS: [AtomicU64; VM_OP_COUNT] = [const { AtomicU64::new(0) }; VM_OP_COUNT];
static VM_HOLD_TICKS: [AtomicU64; VM_OP_COUNT] = [const { AtomicU64::new(0) }; VM_OP_COUNT];

static BLOCK_SAMPLE_COUNT: [AtomicU64; BLOCK_PROFILE_COUNT] =
    [const { AtomicU64::new(0) }; BLOCK_PROFILE_COUNT];
static BLOCK_QUEUE_TICKS: [AtomicU64; BLOCK_PROFILE_COUNT] =
    [const { AtomicU64::new(0) }; BLOCK_PROFILE_COUNT];
static BLOCK_DEVICE_TICKS: [AtomicU64; BLOCK_PROFILE_COUNT] =
    [const { AtomicU64::new(0) }; BLOCK_PROFILE_COUNT];
static BLOCK_TOTAL_TICKS: [AtomicU64; BLOCK_PROFILE_COUNT] =
    [const { AtomicU64::new(0) }; BLOCK_PROFILE_COUNT];
static BLOCK_CLASS_COUNT: [AtomicU64; BLOCK_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; BLOCK_CLASS_SLOTS];
static BLOCK_CLASS_TICKS: [AtomicU64; BLOCK_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; BLOCK_CLASS_SLOTS];

static PAGE_SYNC_WAIT_COUNT: AtomicU64 = AtomicU64::new(0);
static PAGE_SYNC_WAIT_TICKS: AtomicU64 = AtomicU64::new(0);
static PAGE_ASYNC_WAIT_COUNT: AtomicU64 = AtomicU64::new(0);
static PAGE_ASYNC_WAIT_TICKS: AtomicU64 = AtomicU64::new(0);

static SYSCALL_SAMPLE_COUNT: [AtomicU64; SYSCALL_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; SYSCALL_CLASS_SLOTS];
static SYSCALL_KERNEL_NS: [AtomicU64; SYSCALL_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; SYSCALL_CLASS_SLOTS];
static SYSCALL_WALL_TICKS: [AtomicU64; SYSCALL_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; SYSCALL_CLASS_SLOTS];
static SYSCALL_KERNEL_MAX_NS: [AtomicU64; SYSCALL_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; SYSCALL_CLASS_SLOTS];

static FAULT_SAMPLE_COUNT: [AtomicU64; FAULT_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; FAULT_CLASS_SLOTS];
static FAULT_TICKS: [AtomicU64; FAULT_CLASS_SLOTS] =
    [const { AtomicU64::new(0) }; FAULT_CLASS_SLOTS];

static BLOCK_ENQUEUE_DEPTH: [AtomicU64; BLOCK_PROFILE_COUNT * QUEUE_DEPTH_BUCKETS] =
    [const { AtomicU64::new(0) }; BLOCK_PROFILE_COUNT * QUEUE_DEPTH_BUCKETS];
static BLOCK_BG_AHEAD: [AtomicU64; BLOCK_PROFILE_COUNT * QUEUE_DEPTH_BUCKETS] =
    [const { AtomicU64::new(0) }; BLOCK_PROFILE_COUNT * QUEUE_DEPTH_BUCKETS];
static BLOCK_PENDING_MAX_FOCUSED: AtomicUsize = AtomicUsize::new(0);
static BLOCK_INFLIGHT_HIST: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

static MPROTECT_SAMPLE_COUNT: AtomicU64 = AtomicU64::new(0);
static MPROTECT_WALK_TICKS: AtomicU64 = AtomicU64::new(0);
static MPROTECT_FLUSH_TICKS: AtomicU64 = AtomicU64::new(0);
static MPROTECT_DIRTY_TICKS: AtomicU64 = AtomicU64::new(0);
static MPROTECT_COALESCE_TICKS: AtomicU64 = AtomicU64::new(0);
static MPROTECT_REGIONS: AtomicU64 = AtomicU64::new(0);
static MPROTECT_RESIDENT: AtomicU64 = AtomicU64::new(0);

// [删] 旧写回连续性统计（WB_* / WB_CANDIDATE_*）整组移除：全局 AMO 计数、
// 且早已没有任何调用点，`[PX] wb-runs` / `[PX] wb-candidates` 两行随之消失。

// ---------------------------------------------------------------------------
// focused-v6 探针组：写回局部性、块层、TLB 成因、VM 锁站点、spawn 三分、
// 分配器尺寸、自旋点普查、syscall 耗时排行。
//
// 纪律（血泪教训）：热路径**只**对本核独占缓存行做「读—加—写」，不用 AMO，
// 更不碰任何跨核共享原子；16 秒一次的汇报器用 `swap(0)` 收割并跨核求和。
// 收割与热路径的读改写可能极偶然丢一次计数，这是诊断可接受的代价，换来的是
// 观察者效应接近零（历史上全局原子计数曾把工作负载改变 5 倍）。
// 整个模块受 `#[cfg(feature = "perfdiag")]` 门控，正式版零开销。
// ---------------------------------------------------------------------------

/// 本轮新增的**生效**计数器。
///
/// 与旧的 [`Event`] 区分开：`Event` 的 `inc`/`add` 在 focused pass 中已整体
/// 关闭（只保留符号兼容），而 [`Counter`] 走 per-hart 本地累积并进周期汇总。
/// 新代码一律用 [`inc_counter`] / [`add_counter`]。
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum Counter {
    // 写回局部性。已答完（9.26 块/请求、leftover=0），**只保留精简版**：
    // 平均 run 长度 = WbBlocksSubmitted / WbRunsFormed，外加 WbLeftover。
    /// **已退役**。调用点在 `fs/ext4_native/native/block_cache.rs`，保留槽位。
    WbAnchorWindows,
    /// **已退役**。同上。
    WbCandidates,
    /// 形成的物理连续 run 数（精简版分母）。
    WbRunsFormed,
    /// 实际提交给块层的块数（精简版分子）。
    WbBlocksSubmitted,
    /// 未能成 run 而回滚（放回脏表）的块数。非零即说明选块逻辑在空转。
    WbLeftover,
    /// **已退役**。同上。
    WbRollbackLocks,
    /// **已退役**。同上。
    WbCollectLocks,
    // 块层。
    /// 提交时发现队列已满的次数。
    BlkQueueFull,
    /// 直接（同步）刷盘次数。
    BlkDirectFlush,
    /// 直接刷盘累计 tick。
    BlkDirectFlushTicks,
    /// 前台同步读的等待累计 tick。
    BlkFgReadWaitTicks,
    /// **已退役**（答案：jumped=0，读优先插队是 no-op）。调用点仍在
    /// `drivers/block/multiflight.rs`，故保留槽位；不再出现在任何汇总行里。
    BlkReadJumpedQueue,
    /// **已退役**（答案：blocked_by_write=0）。同上。
    BlkReadBlockedByWrite,
    // TLB。
    /// 等待远端 TLB shootdown 确认的累计 tick。
    TlbWaitTicks,
    // spawn 三分。
    SysPipe2,
    SysPipe2Ticks,
    SysClone,
    SysCloneTicks,
    SysClone3,
    SysClone3Ticks,
    /// 为新任务分配 ring/共享缓冲的字节数。
    RingAllocBytes,
    /// 清零 ring/共享缓冲的累计 tick。
    RingZeroTicks,
    /// 堆分配器锁等待累计 tick。
    HeapLockWaitTicks,
    // 分配器。
    AllocMagazineHit,
    AllocMagazineMiss,
    AllocBuddyFallback,
    // 发散项。
    /// 收到重调度 IPI 却找不到活干。
    ReschedIpiNoWork,
    /// exec 载入的段数。
    ExecSegments,
    /// exec 建立的映射数。
    ExecMmaps,
    FutexSpurious,
    FutexRequeue,
    ReadAheadHit,
    ReadAheadMiss,
    /// 真正发生了 `UserVmSpace` 外层 Arc 克隆的次数（`get_vm_space_arc()` /
    /// `VmSpaceRef::into_arc()`）。`get_vm_space()` 的 hart-local 快路径不计数，
    /// 所以这个值就是「还剩多少次跨核引用计数 RMW」。
    VmSpaceArcClone,
    // ---- (b1) 核空转：**已定案不修**，只留最精简的占比做回归监测 ----
    //
    // 定案依据（本轮实测）：进 WFI 时 runnable>0 占 27.59% 的采样，但换算成墙钟
    // 只有 0.2–0.4%（约 1–2 秒 / 594.7 秒窗口）。调度器扣着活是真的，值不值得修
    // 是另一回事——不值得。因此 runq 联合分布、entry_runnable 直方图、idle 时长
    // 直方图整组删除，只保留下面两个标量：它们回答「核到底闲了多少」，一旦某次
    // 改动把空闲率推上去能立刻发现，代价是每 ~160ms 每核两次本核 load/store。
    /// Σ 空闲核数 × 该采样代表的时长（原始时钟 tick）＝ 空闲核·时间。
    IdleCoreTicks,
    /// Σ 在线核数 × 该采样代表的时长 ＝ 采样覆盖的总核·时间（上式的分母）。
    TotalCoreTicks,

    // ---- 已答完但**调用点在别人的文件里**：保留槽位以免破坏编译，不再输出 ----
    //
    // 主审合并时可顺手摘掉调用点，摘完即可从本枚举删除。清单见 perf.rs 报告。
    // 名字保持不变，因为调用点在别的 crate 文件里；这里只是把它们挪到
    // 「退役」段并从汇总输出中摘掉。

    // ---- (b2) 阻塞归因：本轮主攻方向 ----
    //
    // 任务 92% 的时间在阻塞，而 cargo -j8 钉死并发度：一个 rustc 阻塞就没有第 9 个
    // 任务顶替。下面这组回答「阻塞在哪、阻塞多久、唤醒够不够快」。
    /// [`record_futex_wake_latency`] 的样本数（futex 唤醒 → 真正被 poll）。
    FutexWakeSamples,
    /// 上述延迟的累计 tick。除以样本数得平均唤醒延迟。
    FutexWakeTicks,
    /// [`record_susp_reason`] 的总挂起次数（各原因占比的分母）。
    SuspSamples,
    Count,
}

/// TLB 刷新成因分类。
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum TlbCause {
    Brk = 0,
    Munmap,
    Mprotect,
    Cow,
    FaultAround,
    Exec,
    Exit,
    Other,
    Count,
}

impl TlbCause {
    #[inline(always)]
    pub fn from_raw(raw: usize) -> Self {
        match raw {
            0 => Self::Brk,
            1 => Self::Munmap,
            2 => Self::Mprotect,
            3 => Self::Cow,
            4 => Self::FaultAround,
            5 => Self::Exec,
            6 => Self::Exit,
            _ => Self::Other,
        }
    }
}

/// VM 地址空间锁的取用方式。读写分开统计，因为「热点是否从 Arc 计数迁移到写锁」
/// 只有分开看才答得出：读锁彼此不互斥，写锁才是 8 个 rustc 线程的串行点。
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum VmLockKind {
    Read = 0,
    Write,
    Count,
}

impl VmLockKind {
    #[inline(always)]
    pub fn from_raw(raw: usize) -> Self {
        if raw == 0 {
            Self::Read
        } else {
            Self::Write
        }
    }
}

/// TLB 刷新的**粒度**分类，纯粹作为 [`record_tlb_flush`] 的入参保留。
///
/// RV 本轮已答完：`asid_full` 只占 `page_local` 的 0.19%，整条 RV TLB 通道约 1%。
/// 这个结论不外推到 LA 的软件 refill/`invtlb`。当前 [`record_tlb_flush`] 退化成空壳；
/// 本枚举只为让既有调用点继续编译。
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum TlbFlushKind {
    /// 单页作废（`sfence.vma addr, asid`）：QEMU 只丢一条 TLB 条目。
    PageLocal = 0,
    /// 整 ASID 作废（`sfence.vma zero, asid`）：QEMU 丢掉该 mmu_idx 整张软件 TLB。
    AsidFull,
    /// 全局全刷（`sfence.vma`，无 asid）：QEMU 丢掉所有 mmu_idx 的软件 TLB。
    GlobalFull,
    Count,
}

impl TlbFlushKind {
    #[inline(always)]
    pub fn from_raw(raw: usize) -> Self {
        match raw {
            0 => Self::PageLocal,
            1 => Self::AsidFull,
            _ => Self::GlobalFull,
        }
    }
}

/// **任务挂起原因**——本轮主攻方向 (b2) 的分类轴。
///
/// 背景：任务普查实测 `susp = 38.01`（同时挂起的任务数均值），但按 syscall 阻塞
/// 时长换算，任何时刻只有约 **3.65** 个任务能归因到 futex/ppoll/read/wait4/recvfrom
/// —— **约 34 个挂起任务去向不明**。这个枚举就是用来把那 34 个找出来的：只要
/// 每一处 `suspend_now().await` 都报一个原因，`Other` 的占比就直接指出缺口在哪。
///
/// 分类原则：**按“在等谁”分，不按“哪个 syscall”分**。同一个 syscall 可能落在不同
/// 桶里（例如 `read` 落管道就是 [`Self::Pipe`]、落文件就是 [`Self::BlockIo`]），
/// 因为我们要修的是等待源，不是 ABI 入口。
#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SuspReason {
    /// 等 futex 被唤醒（`futex_wait`、以及内核内部借 futex 实现的等待）。
    /// 实测 8,364 次 × 191.77 ms，是头号嫌疑。
    Futex = 0,
    /// 等块设备 I/O 完成（页缓存 miss、直接读写、fsync 等待回写）。
    BlockIo,
    /// 等管道/FIFO 的另一端（读空管道、写满管道）。cargo↔rustc 的 jobserver 与
    /// stdout 都走这里。
    Pipe,
    /// 等 socket/网络可读可写（含 `recvfrom`、`accept`、`connect`）。
    Socket,
    /// 等一个定时器到期（`nanosleep`、`ppoll`/`epoll` 的超时分支、`clock_nanosleep`）。
    Timer,
    /// 等子进程状态变化（`wait4`/`waitid`）。
    WaitChild,
    /// 内核自身的常驻协程在等活干（回写 pump、块层 pump、shell、init 等）。
    /// **这一桶必须单列**：它不属于“用户任务被阻塞”，混进去会把 susp 撑大而误导。
    KernelTask,
    /// 上面都不是。**这一桶就是缺口计数器**：它一大，说明还有没埋点的挂起路径，
    /// 应当继续细分而不是就此收工。
    Other,
    Count,
}

impl SuspReason {
    #[inline(always)]
    pub fn from_raw(raw: usize) -> Self {
        match raw {
            0 => Self::Futex,
            1 => Self::BlockIo,
            2 => Self::Pipe,
            3 => Self::Socket,
            4 => Self::Timer,
            5 => Self::WaitChild,
            6 => Self::KernelTask,
            _ => Self::Other,
        }
    }
}

const COUNTER_COUNT: usize = Counter::Count as usize;
const TLB_CAUSE_COUNT: usize = TlbCause::Count as usize;
/// 每个成因记四个量：批次、页数、目标核数、含远端的批次数。
const TLB_CAUSE_FIELDS: usize = 4;
/// 块层在途字节桶：<=4K,<=16K,<=64K,<=128K,<=256K,<=512K,>512K。
const BLK_BYTES_BUCKETS: usize = 7;
/// 自旋点普查槽位数；站点 id 见 [`spin_site`]，越界会被夹到 [`spin_site::CLAMP`]。
pub const SPIN_SITES: usize = 16;
/// 自旋点每站点记两个量：进入次数、累计 tick。
const SPIN_FIELDS: usize = 2;
/// 时长直方图统一桶型：≤1K, ≤4K, ≤16K, ≤64K, ≤256K, ≤1M, >1M ticks。
const TICK_BUCKETS: usize = 7;
/// 昂贵的跨核聚合（空闲率快照）的采样闸门：1/16。
const RUNQ_SAMPLE_MASK: u64 = 15;
/// 挂起原因数（不含 `Count` 哨兵）。
const SUSP_REASON_COUNT: usize = SuspReason::Count as usize;
/// 每种阻塞原因记三个标量：结束次数、累计 tick、单次最长 tick。
const BLOCKED_FIELDS: usize = 3;
/// futex 唤醒延迟的 n 与 sum 走 [`Counter`]（跨核收割更省事），本核数组里
/// 只放需要 `local_max` 的峰值一格，后接 [`TICK_BUCKETS`] 直方图。
const FUTEX_WAKE_FIELDS: usize = 1;
/// syscall 号直接映射槽位（RV64 通用 ABI 号均 < 512）。
const SYSCALL_NR_SLOTS: usize = 512;
/// 汇总时按总 tick 降序打印的 syscall 条数。
const SYSCALL_TOP: usize = 12;

// ---------------------------------------------------------------------------
// LA Phase-1 闭合探针。所有热写均落在本核固定数组；类别互斥，汇总端可直接
// 用类别求和校验是否漏记。这里不保存字符串、不分配内存、不做跨核 RMW。
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UserFaultKind {
    ValidRace = 0,
    DirtyBit,
    StaleWritable,
    SharedWrite,
    CowCopy,
    CowReuse,
    LazyAnonRead,
    LazyAnonWrite,
    LazyFile,
    LazyShm,
    PermissionErr,
    NoVmaErr,
    OtherErr,
    FileReadyOk,
    FileReadyErr,
    FileCold,
    Count,
}
const USER_FAULT_KIND_COUNT: usize = UserFaultKind::Count as usize;
const USER_FAULT_KIND_NAMES: [&str; USER_FAULT_KIND_COUNT] = [
    "valid-race",
    "dirty",
    "stale-w",
    "shared-w",
    "cow-copy",
    "cow-reuse",
    "lazy-anon-r",
    "lazy-anon-w",
    "lazy-file",
    "lazy-shm",
    "perm-err",
    "no-vma-err",
    "other-err",
    "file-ready-ok",
    "file-ready-err",
    "file-cold",
];
const USER_FAULT_UNSET: u8 = u8::MAX;
const USER_FAULT_SAMPLE_MASK: u64 = 15;
// attempts, samples, wait-sum, wait-max, wait-hist[7], hold-sum, hold-max,
// hold-hist[7].
const USER_FAULT_FIELDS: usize = 20;
const UF_ATTEMPTS: usize = 0;
const UF_SAMPLES: usize = 1;
const UF_WAIT_SUM: usize = 2;
const UF_WAIT_MAX: usize = 3;
const UF_WAIT_HIST: usize = 4;
const UF_HOLD_SUM: usize = 11;
const UF_HOLD_MAX: usize = 12;
const UF_HOLD_HIST: usize = 13;
const USER_FAULT_TERMINAL_COUNT: usize = 3;

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum UaccessPath {
    Ensure = 0,
    Range,
    Count,
}
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum UaccessAccess {
    Read = 0,
    Write,
    Count,
}
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum UaccessOutcome {
    ReadyOk = 0,
    MetadataErr,
    UpgradeOkEnsureOk,
    UpgradeOkEnsureErr,
    UpgradeMissEnsureOk,
    UpgradeMissEnsureErr,
    Count,
}
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum UaccessSegment {
    ReadLockWait = 0,
    MetadataHold,
    ReadOperationHold,
    UpgradeHold,
    WriteLockWait,
    WriteHold,
    Count,
}
const UACCESS_PATH_COUNT: usize = UaccessPath::Count as usize;
const UACCESS_ACCESS_COUNT: usize = UaccessAccess::Count as usize;
const UACCESS_OUTCOME_COUNT: usize = UaccessOutcome::Count as usize;
const UACCESS_SEGMENT_COUNT: usize = UaccessSegment::Count as usize;
const UACCESS_OUTCOME_SLOTS: usize =
    UACCESS_PATH_COUNT * UACCESS_ACCESS_COUNT * UACCESS_OUTCOME_COUNT;
/// 直接持有 `&mut UserAddrSpace` 后调用 `ensure_access` 的读/写入口分母。
/// 它与下面两个带锁入口互斥：带锁入口调用私有 inner，不重复记到这里。
const UACCESS_DIRECT_SLOTS: usize = UACCESS_ACCESS_COUNT;
// samples, sum, max, hist[7].
const UACCESS_TIME_FIELDS: usize = 3 + TICK_BUCKETS;
const UACCESS_TIME_SLOTS: usize =
    UACCESS_PATH_COUNT * UACCESS_ACCESS_COUNT * UACCESS_SEGMENT_COUNT * UACCESS_TIME_FIELDS;
const UACCESS_SAMPLE_MASK: u64 = 255;

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum FutexLockOp {
    Wait = 0,
    Wake,
    WakeBitset,
    RequeueSame,
    RequeueSrc,
    RequeueDst,
    RemoveScan,
    Count,
}
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum FutexHolderRelation {
    /// 采样调用的首次权威 try_lock 直接成功。
    None = 0,
    SameKey,
    CrossKey,
    Maintenance,
    /// 首次 CAS 已证明锁被占用，但 holder 正处于 active 发布/撤销窗口。
    Transition,
    Count,
}
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum FutexMigrationOp {
    Remove = 0,
    Requeue,
    Count,
}
const FUTEX_PROBE_SHARDS: usize = 8;
const FUTEX_LOCK_OP_COUNT: usize = FutexLockOp::Count as usize;
const FUTEX_REL_COUNT: usize = FutexHolderRelation::Count as usize;
const FUTEX_LOCK_SLOTS: usize = FUTEX_LOCK_OP_COUNT * FUTEX_PROBE_SHARDS;
const FUTEX_REL_SLOTS: usize = FUTEX_LOCK_SLOTS * FUTEX_REL_COUNT;
// calls, samples, wait-sum, wait-max, wait-hist[7], hold-sum, hold-max,
// hold-hist[7].
const FUTEX_TIME_FIELDS: usize = 20;
const FUTEX_TIME_SLOTS: usize = FUTEX_LOCK_SLOTS * FUTEX_TIME_FIELDS;
const FUTEX_SAMPLE_MASK: u64 = 63;
const FUTEX_ACTIVE_NONE: u8 = 0;
const FUTEX_ACTIVE_KEY: u8 = 1;
const FUTEX_ACTIVE_MAINT: u8 = 2;

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum TlbDrainOrigin {
    Ipi = 0,
    SpinLock,
    TlbAck,
    PageWait,
    Count,
}
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum TlbMailboxState {
    Empty = 0,
    GenerationOnly,
    PayloadOnly,
    GenerationAndPayload,
    Count,
}
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum TlbMailboxAction {
    Noop = 0,
    Full,
    Asid,
    Page,
    Count,
}
const TLB_DRAIN_ORIGIN_COUNT: usize = TlbDrainOrigin::Count as usize;
const TLB_MAILBOX_STATE_COUNT: usize = TlbMailboxState::Count as usize;
const TLB_MAILBOX_ACTION_COUNT: usize = TlbMailboxAction::Count as usize;
const TLB_MAILBOX_ACK_COUNT: usize = 2;
const TLB_DRAIN_JOINT_SLOTS: usize = TLB_DRAIN_ORIGIN_COUNT
    * TLB_MAILBOX_STATE_COUNT
    * TLB_MAILBOX_ACTION_COUNT
    * TLB_MAILBOX_ACK_COUNT;

const _: () = {
    assert!(USER_FAULT_KIND_NAMES.len() == USER_FAULT_KIND_COUNT);
    assert!(UF_HOLD_HIST + TICK_BUCKETS == USER_FAULT_FIELDS);
    assert!(UF_WAIT_MAX < USER_FAULT_FIELDS);
    assert!(UF_HOLD_MAX < USER_FAULT_FIELDS);
    assert!(UACCESS_TIME_FIELDS == 10);
    assert!(UACCESS_DIRECT_SLOTS == 2);
    assert!(2 < UACCESS_TIME_FIELDS);
    assert!(FUTEX_TIME_FIELDS == 20);
    assert!(3 < FUTEX_TIME_FIELDS);
    assert!(12 < FUTEX_TIME_FIELDS);
    assert!(2 < BLOCKED_FIELDS + TICK_BUCKETS);
    assert!(FUTEX_WAKE_FIELDS + TICK_BUCKETS > 0);
    assert!(FUTEX_PROBE_SHARDS == 8);
    assert!(TLB_DRAIN_JOINT_SLOTS == 128);
    assert!(UACCESS_TIME_FIELDS <= usize::BITS as usize);
    assert!(FUTEX_TIME_FIELDS <= usize::BITS as usize);
};

// ---------------------------------------------------------------------------
// 自旋点站点号：**全内核唯一的分配表**
// ---------------------------------------------------------------------------

/// 全内核 [`record_spin_site`] 站点号的**唯一权威分配表**。
///
/// ## 为什么必须集中
///
/// 历史上这张表被四次写坏，前三次是各子系统在自己的文件里各写一份注释、注释还
/// 互相矛盾（`syscall/fs.rs` 声称“syscall 层取 8..10”，实际用 0/1；
/// `drivers/block/multiflight.rs` 声称“块层占 12..14”，实际用 5/6/14），
/// 第四次是 `processor::runq_probe` 直接**借位**站点 3/7 存放核·时间，
/// 于是 `[PX] spin` 里 `s7` 的“进入次数”恰好等于 runq 快照数 25753、
/// `s3` 恰好等于 `idle_with_work` 841 —— 整张自旋普查表因此作废。
///
/// ## 规矩（新增站点前必读）
///
/// 1. **只有真正的自旋/忙等**才配站点号：语义是「进入次数 + 烧掉的 tick」。
///    挂起等待（`.await`）、周期采样、核·时间这类量**一律不许**塞进来 ——
///    它们和自旋在同一张表里就无法区分「烧 CPU」和「睡着」，那正是本轮踩的坑。
/// 2. 号码**只在本模块分配**。子系统里写 `const X: usize = perf::spin_site::Y;`
///    做别名可以，**另起一个字面量数字不行**。
/// 3. 新增时：在下面的表尾追加常量 + 在 [`SPIN_SITE_NAMES`] 同下标处写名字。
///    `SPIN_SITE_NAMES` 与常量的一致性由本模块的编译期断言把关，写漏即编译失败。
/// 4. 汇总行 `[PX] spin` 现在打印 `s<号>/<名字>=次数/tick`，**名字对不上语义
///    的行一眼可见** —— 这是第四次撞车能被立刻发现的机制保证。
pub mod spin_site {
    /// `syscall/fs.rs`：路径解析 seqlock 读侧重试（rename 打断，整段重做）。
    pub const FS_PATH_SEQ_RETRY: usize = 0;
    /// `syscall/fs.rs`：mount 快照 seqlock 读侧重试。
    pub const FS_MOUNT_SEQ_RETRY: usize = 1;
    /// `syscall/process.rs`：`wait4` 空转唤醒计数（tick 恒 0，是挂起不是自旋，
    /// 只借这张表的“次数”列做无效唤醒风暴的分母）。
    pub const PROC_WAIT4_SPURIOUS: usize = 2;
    /// **空闲**。曾被 `processor::runq_probe` 借位存 stranded 核·时间（bug，已收回）。
    /// 留空不复用，好让旧日志里的 `s3` 一眼可辨认是坏数据。
    pub const FREE_3: usize = 3;
    /// `fs/ext4_native/native/block_cache.rs`：等更早的在途写回代次发布。
    pub const WB_WAIT_OLDER: usize = 4;
    /// `drivers/block/multiflight.rs`：同步等待（RV，中断路径）。
    pub const BLK_WAIT_SYNC_IRQ: usize = 5;
    /// `drivers/block/multiflight.rs`：同步等待（LA，轮询路径）。
    pub const BLK_WAIT_SYNC_POLL: usize = 6;
    /// **空闲**。曾被 `processor::runq_probe` 借位存窗口分母核·时间（bug，已收回）。
    pub const FREE_7: usize = 7;
    /// `smp/tlb.rs`：等待远端 shootdown ACK。
    pub const TLB_ACK: usize = 8;
    /// `smp/tlb.rs`：TLB 提交锁。
    pub const TLB_SUBMIT_LOCK: usize = 9;
    /// `mm/allocator/frame_allocator.rs`：帧池枯竭自救环。
    pub const FRAME_RESCUE: usize = 10;
    /// `mm/allocator/heap_allocator.rs`：全局堆锁。
    pub const HEAP_LOCK: usize = 11;
    /// `mm/allocator/frame_allocator.rs`：全局帧池锁。
    pub const FRAME_POOL_LOCK: usize = 12;
    /// `mm/allocator/frame_allocator.rs`：帧 zero-fill（不是等待，是纯耗时，
    /// 但它确实在烧 CPU，符合本表语义）。
    pub const FRAME_ZERO: usize = 13;
    /// `drivers/block/multiflight.rs`：完成泵轮询。
    pub const BLK_PUMP_POLL: usize = 14;
    /// **越界夹取槽**。[`super::record_spin_site`] 把任何 ≥ [`super::SPIN_SITES`]
    /// 的站点号夹到这里；它非零就说明有人传了未分配的号码。
    pub const CLAMP: usize = 15;
}

/// 站点名字表，下标即站点号。与 [`spin_site`] 的常量一一对应（编译期校验）。
const SPIN_SITE_NAMES: [&str; SPIN_SITES] = [
    "fs_path_seq",
    "fs_mount_seq",
    "wait4_spurious",
    "free3",
    "wb_wait_older",
    "blk_sync_irq",
    "blk_sync_poll",
    "free7",
    "tlb_ack",
    "tlb_submit_lock",
    "frame_rescue",
    "heap_lock",
    "frame_pool_lock",
    "frame_zero",
    "blk_pump_poll",
    "CLAMP_OVERFLOW",
];

/// 编译期校验：分配表里的每个号码都在 `0..SPIN_SITES` 内，且**两两不同**。
/// 任何人重复用同一个号码、或忘了扩 [`SPIN_SITES`]，都会在这里编译失败——
/// 这就是“杜绝第四次撞车”的机制，而不是靠注释自觉。
const SPIN_SITE_ALLOCATED: [usize; SPIN_SITES] = [
    spin_site::FS_PATH_SEQ_RETRY,
    spin_site::FS_MOUNT_SEQ_RETRY,
    spin_site::PROC_WAIT4_SPURIOUS,
    spin_site::FREE_3,
    spin_site::WB_WAIT_OLDER,
    spin_site::BLK_WAIT_SYNC_IRQ,
    spin_site::BLK_WAIT_SYNC_POLL,
    spin_site::FREE_7,
    spin_site::TLB_ACK,
    spin_site::TLB_SUBMIT_LOCK,
    spin_site::FRAME_RESCUE,
    spin_site::HEAP_LOCK,
    spin_site::FRAME_POOL_LOCK,
    spin_site::FRAME_ZERO,
    spin_site::BLK_PUMP_POLL,
    spin_site::CLAMP,
];

const _: () = {
    let mut i = 0;
    while i < SPIN_SITES {
        assert!(
            SPIN_SITE_ALLOCATED[i] < SPIN_SITES,
            "spin_site 号码越界：请扩大 SPIN_SITES"
        );
        // 表是按号码顺序排的，所以下标必须等于号码本身；这一条同时保证了
        // “两两不同”和“名字表下标对得上”。
        assert!(
            SPIN_SITE_ALLOCATED[i] == i,
            "spin_site 号码重复或表未按号码排序：见 perf.rs 的 spin_site 分配表"
        );
        i += 1;
    }
};

struct PerCpuFocused {
    counters: [AtomicU64; COUNTER_COUNT],
    blk_inflight_hist: [AtomicU64; BLK_BYTES_BUCKETS],
    tlb_cause: [AtomicU64; TLB_CAUSE_COUNT * TLB_CAUSE_FIELDS],
    /// 自旋点普查。站点号见 [`spin_site`]，**只放真正烧 CPU 的等待**。
    spin: [AtomicU64; SPIN_SITES * SPIN_FIELDS],
    /// (b2)-1：futex 唤醒 → 被唤醒任务真正被 poll 的延迟。
    /// 布局 `[max]` ++ [`TICK_BUCKETS`] 直方图（n 与 sum 在 [`Counter`] 里）。
    futex_wake: [AtomicU64; FUTEX_WAKE_FIELDS + TICK_BUCKETS],
    /// (b2)-2：按原因分类的挂起**进入**次数，下标即 [`SuspReason`]。
    susp_reason: [AtomicU64; SUSP_REASON_COUNT],
    /// (b2)-3：按原因分类的阻塞时长。每原因 `[n, sum, max]` ++ [`TICK_BUCKETS`] 直方图。
    blocked: [AtomicU64; SUSP_REASON_COUNT * (BLOCKED_FIELDS + TICK_BUCKETS)],
    /// UserFault 互斥终态 × 锁等待/持有采样。
    user_fault: [AtomicU64; USER_FAULT_KIND_COUNT * USER_FAULT_FIELDS],
    /// trap 终态：handled-ok / handled-err / exit-after-cold。
    user_fault_terminal: [AtomicU64; USER_FAULT_TERMINAL_COUNT],
    /// uaccess 的互斥路径终态。
    uaccess_outcome: [AtomicU64; UACCESS_OUTCOME_SLOTS],
    /// 已由调用方持有独占 VM guard 的 direct ensure 入口分母：read/write。
    uaccess_direct: [AtomicU64; UACCESS_DIRECT_SLOTS],
    /// uaccess 分段采样时长。
    uaccess_time: [AtomicU64; UACCESS_TIME_SLOTS],
    /// futex op×shard×持锁者关系；每次采样只进入一个关系桶。
    futex_relation: [AtomicU64; FUTEX_REL_SLOTS],
    /// futex op×shard 的等待/持有时长。
    futex_time: [AtomicU64; FUTEX_TIME_SLOTS],
    /// futex remove：calls/hit/miss；requeue：same/cross；migration 分 op 时长。
    futex_meta: [AtomicU64; 5 + FutexMigrationOp::Count as usize * FUTEX_TIME_FIELDS],
    /// TLB drain 联合事件：origin×state×action×ack。
    ///
    /// 一个 drain 只对一个联合桶做一次 RMW；报告端再投影，避免嵌套 IPI
    /// 把同核 `load+store` 增量覆盖，也避免 state/action 落入相邻周期。
    tlb_drain: [AtomicU64; TLB_DRAIN_JOINT_SLOTS],
}

impl PerCpuFocused {
    const fn new() -> Self {
        Self {
            counters: [const { AtomicU64::new(0) }; COUNTER_COUNT],
            blk_inflight_hist: [const { AtomicU64::new(0) }; BLK_BYTES_BUCKETS],
            tlb_cause: [const { AtomicU64::new(0) }; TLB_CAUSE_COUNT * TLB_CAUSE_FIELDS],
            spin: [const { AtomicU64::new(0) }; SPIN_SITES * SPIN_FIELDS],
            futex_wake: [const { AtomicU64::new(0) }; FUTEX_WAKE_FIELDS + TICK_BUCKETS],
            susp_reason: [const { AtomicU64::new(0) }; SUSP_REASON_COUNT],
            blocked: [const { AtomicU64::new(0) };
                SUSP_REASON_COUNT * (BLOCKED_FIELDS + TICK_BUCKETS)],
            user_fault: [const { AtomicU64::new(0) }; USER_FAULT_KIND_COUNT * USER_FAULT_FIELDS],
            user_fault_terminal: [const { AtomicU64::new(0) }; USER_FAULT_TERMINAL_COUNT],
            uaccess_outcome: [const { AtomicU64::new(0) }; UACCESS_OUTCOME_SLOTS],
            uaccess_direct: [const { AtomicU64::new(0) }; UACCESS_DIRECT_SLOTS],
            uaccess_time: [const { AtomicU64::new(0) }; UACCESS_TIME_SLOTS],
            futex_relation: [const { AtomicU64::new(0) }; FUTEX_REL_SLOTS],
            futex_time: [const { AtomicU64::new(0) }; FUTEX_TIME_SLOTS],
            futex_meta: [const { AtomicU64::new(0) };
                5 + FutexMigrationOp::Count as usize * FUTEX_TIME_FIELDS],
            tlb_drain: [const { AtomicU64::new(0) }; TLB_DRAIN_JOINT_SLOTS],
        }
    }
}

struct PerCpuSyscallTicks {
    calls: [AtomicU64; SYSCALL_NR_SLOTS],
    ticks: [AtomicU64; SYSCALL_NR_SLOTS],
}

impl PerCpuSyscallTicks {
    const fn new() -> Self {
        Self {
            calls: [const { AtomicU64::new(0) }; SYSCALL_NR_SLOTS],
            ticks: [const { AtomicU64::new(0) }; SYSCALL_NR_SLOTS],
        }
    }
}

static FOCUSED: [CacheAligned<PerCpuFocused>; MAX_PROCESSORS] =
    [const { CacheAligned::new(PerCpuFocused::new()) }; MAX_PROCESSORS];
static SYSCALL_TICKS: [CacheAligned<PerCpuSyscallTicks>; MAX_PROCESSORS] =
    [const { CacheAligned::new(PerCpuSyscallTicks::new()) }; MAX_PROCESSORS];
static USER_FAULT_CURRENT_KIND: [CacheAligned<AtomicU8>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicU8::new(USER_FAULT_UNSET)) }; MAX_PROCESSORS];

struct FutexActiveState {
    kind: AtomicU8,
    hash: AtomicU64,
}

impl FutexActiveState {
    const fn new() -> Self {
        Self {
            kind: AtomicU8::new(FUTEX_ACTIVE_NONE),
            hash: AtomicU64::new(0),
        }
    }
}

/// 每个 futex shard 独占一个缓存行。诊断状态不得把业务上相互独立的
/// 八个分片重新耦合到同一条 cache line。
static FUTEX_ACTIVE: [CacheAligned<FutexActiveState>; FUTEX_PROBE_SHARDS] =
    [const { CacheAligned::new(FutexActiveState::new()) }; FUTEX_PROBE_SHARDS];

/// 本核独占缓存行上的「读—加—写」。不是 AMO：写者永远只有本核。
#[inline(always)]
fn local_add(slot: &AtomicU64, value: u64) {
    slot.store(
        slot.load(Ordering::Relaxed).wrapping_add(value),
        Ordering::Relaxed,
    );
}

/// 同上，取本核槽位与 `value` 的较大者。仍然只是本核缓存行上的读—比—写。
#[inline(always)]
fn local_max(slot: &AtomicU64, value: u64) {
    if slot.load(Ordering::Relaxed) < value {
        slot.store(value, Ordering::Relaxed);
    }
}

/// 新闭合探针允许任务上下文、同核嵌套中断和报告端并发访问，因此不能
/// 使用“本核唯一写者”的 load+store 快路。Relaxed RMW 只保证计数原子性，
/// 不参与任何业务同步。
#[inline(always)]
fn probe_add(slot: &AtomicU64, value: u64) {
    slot.fetch_add(value, Ordering::Relaxed);
}

#[inline(always)]
fn probe_max(slot: &AtomicU64, value: u64) {
    slot.fetch_max(value, Ordering::Relaxed);
}

/// 时长直方图统一分桶：≤1K, ≤4K, ≤16K, ≤64K, ≤256K, ≤1M, >1M ticks。
/// 纯移位比较，无除法、无查表。
#[inline(always)]
fn tick_bucket(ticks: u64) -> usize {
    if ticks <= 1 << 10 {
        0
    } else if ticks <= 1 << 12 {
        1
    } else if ticks <= 1 << 14 {
        2
    } else if ticks <= 1 << 16 {
        3
    } else if ticks <= 1 << 18 {
        4
    } else if ticks <= 1 << 20 {
        5
    } else {
        6
    }
}

/// 返回本核的 focused 槽位；tp 越界（早期 bring-up）时静默丢弃。
#[inline(always)]
fn focused_slot() -> Option<&'static PerCpuFocused> {
    let cpu = Instruction::get_tp();
    (cpu < MAX_PROCESSORS).then(|| &*FOCUSED[cpu])
}

/// 计数器 +1。热路径开销：一次 tp 读 + 一次本核 load/store。
#[inline(always)]
pub fn inc_counter(counter: Counter) {
    add_counter(counter, 1);
}

/// 计数器 +value（用于字节数、tick 数等累加量）。
#[inline(always)]
pub fn add_counter(counter: Counter, value: usize) {
    if let Some(slot) = focused_slot() {
        local_add(&slot.counters[counter as usize], value as u64);
    }
}

/// **已退役的空壳**：写回 run 长度直方图已删（问题已答完：9.26 块/请求、
/// leftover=0）。精简版只保留 `[PX] wb runs/submitted/leftover` 三个标量。
///
/// 函数体留空只是为了不动 `fs/ext4_native/native/block_cache.rs` 里的调用点
/// （那不是本 agent 的文件）；`#[inline(always)]` + 空体 ⇒ 编译后一条指令都不剩。
/// 主审合并时可顺手删掉调用点，之后本函数即可整个删除。
#[inline(always)]
pub fn record_wb_run_len(_len: usize) {}

// ═══ 内存去向探针 ═══════════════════════════════════════════════════════════
// 背景：准备把 cargo 并发从 -j8 提到 -j10（任务 92% 时间阻塞、核空闲 20%），
// 但 guest 只有 8 GiB、**无 swap**，超限即硬 OOM，而 OOM 会让题目二直接得 0 分。
// 而在此之前我们对内存去向一无所知（30 个 [PX] 分区里唯一沾内存的 alloc 只有
// 弹夹命中率）。本组探针就是为这个决策提供依据。
//
// 存储用全局原子而非每核槽：这两个 record_* 都是**低频**调用（快照每 16s 一次、
// 回收事件本身就稀疏），不在任何分配热路径上，故不会重蹈 IDLE_MASK 的覆辙。

/// 回收事件的来源分类。
/// **`DirectAlloc` 是红线信号**——它意味着分配路径已经吃紧到要同步回收，
/// 一旦非零就说明没有余量再提并发度。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReclaimKind {
    Kswapd = 0,
    DirectAlloc = 1,
    PageCacheEvict = 2,
    BlockCacheEvict = 3,
}
const RECLAIM_KINDS: usize = 4;
/// 每类 4 个字段：次数 / 扫描页 / 释放页 / ticks
const RECLAIM_FIELDS: usize = 4;
static RECLAIM: [AtomicU64; RECLAIM_KINDS * RECLAIM_FIELDS] =
    [const { AtomicU64::new(0) }; RECLAIM_KINDS * RECLAIM_FIELDS];

/// 内存快照：6 个绝对量的最新值，外加"窗口内最小空闲帧"。
/// `free_min` 比均值重要得多——**它是离 OOM 最近的那一刻**。
static MEM_SNAP: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static MEM_FREE_MIN: AtomicU64 = AtomicU64::new(u64::MAX);
static MEM_SNAP_N: AtomicU64 = AtomicU64::new(0);

/// 周期性内存快照（低频，建议每 16s 一次）。
/// 拿不到的量传 0（调用方应在报告里说明哪些拿不到）。
pub fn record_mem_snapshot(
    total_frames: usize,
    free_frames: usize,
    pagecache_frames: usize,
    blockcache_frames: usize,
    anon_frames: usize,
    kernel_frames: usize,
) {
    let vals = [
        total_frames,
        free_frames,
        pagecache_frames,
        blockcache_frames,
        anon_frames,
        kernel_frames,
    ];
    for (i, v) in vals.iter().enumerate() {
        MEM_SNAP[i].store(*v as u64, Ordering::Relaxed);
    }
    MEM_FREE_MIN.fetch_min(free_frames as u64, Ordering::Relaxed);
    MEM_SNAP_N.fetch_add(1, Ordering::Relaxed);
}

/// 回收事件。`scanned`/`freed` 单位是页。
pub fn record_reclaim(kind: ReclaimKind, scanned: usize, freed: usize, ticks: u64) {
    let base = kind as usize * RECLAIM_FIELDS;
    RECLAIM[base].fetch_add(1, Ordering::Relaxed);
    RECLAIM[base + 1].fetch_add(scanned as u64, Ordering::Relaxed);
    RECLAIM[base + 2].fetch_add(freed as u64, Ordering::Relaxed);
    RECLAIM[base + 3].fetch_add(ticks, Ordering::Relaxed);
}

/// 汇总输出。帧按 4 KiB 折算 MiB，便于直接与 8 GiB 上限对照。
fn report_mem(w: &mut BufW<'_>) {
    let n = MEM_SNAP_N.swap(0, Ordering::Relaxed);
    if n != 0 {
        let v: [u64; 6] = core::array::from_fn(|i| MEM_SNAP[i].load(Ordering::Relaxed));
        let fmin = MEM_FREE_MIN.swap(u64::MAX, Ordering::Relaxed);
        let mib = |f: u64| f * 4 / 1024;
        let _ = core::fmt::write(
            w,
            format_args!(
                "[PX] mem total={}({}M) free={}({}M) free_min={}({}M) \
                 pagecache={}({}M) blockcache={}({}M) anon={}({}M) kernel={}({}M) n={}\r\n",
                v[0],
                mib(v[0]),
                v[1],
                mib(v[1]),
                if fmin == u64::MAX { 0 } else { fmin },
                mib(if fmin == u64::MAX { 0 } else { fmin }),
                v[2],
                mib(v[2]),
                v[3],
                mib(v[3]),
                v[4],
                mib(v[4]),
                v[5],
                mib(v[5]),
                n
            ),
        );
    }
    let mut any = false;
    for k in 0..RECLAIM_KINDS {
        if RECLAIM[k * RECLAIM_FIELDS].load(Ordering::Relaxed) != 0 {
            any = true;
            break;
        }
    }
    if any {
        const NAMES: [&str; RECLAIM_KINDS] = ["kswapd", "DIRECT", "pc_evict", "bc_evict"];
        let _ = core::fmt::write(w, format_args!("[PX] reclaim"));
        for k in 0..RECLAIM_KINDS {
            let b = k * RECLAIM_FIELDS;
            let c = RECLAIM[b].swap(0, Ordering::Relaxed);
            let s = RECLAIM[b + 1].swap(0, Ordering::Relaxed);
            let f = RECLAIM[b + 2].swap(0, Ordering::Relaxed);
            let t = RECLAIM[b + 3].swap(0, Ordering::Relaxed);
            if c != 0 {
                let _ = core::fmt::write(w, format_args!(" {}={}/{}/{}/{}", NAMES[k], c, s, f, t));
            }
        }
        let _ = core::fmt::write(w, format_args!("\r\n"));
    }
}

/// 记录一次提交时块层在途字节数。
pub fn record_blk_inflight_bytes(bytes: usize) {
    let bucket = if bytes <= 4096 {
        0
    } else if bytes <= 16384 {
        1
    } else if bytes <= 65536 {
        2
    } else if bytes <= 131072 {
        3
    } else if bytes <= 262144 {
        4
    } else if bytes <= 524288 {
        5
    } else {
        6
    };
    if let Some(slot) = focused_slot() {
        local_add(&slot.blk_inflight_hist[bucket], 1);
    }
}

/// 按成因记录一次 TLB 刷新：`pages` 为涉及页数（全刷可传 0），`targets` 为
/// 目标核数，`remote` 表示本次是否真的惊动了远端核。
pub fn record_tlb_cause(cause: TlbCause, pages: usize, targets: usize, remote: bool) {
    let base = cause as usize * TLB_CAUSE_FIELDS;
    if let Some(slot) = focused_slot() {
        local_add(&slot.tlb_cause[base], 1);
        local_add(&slot.tlb_cause[base + 1], pages as u64);
        local_add(&slot.tlb_cause[base + 2], targets as u64);
        local_add(&slot.tlb_cause[base + 3], remote as u64);
    }
}

// ---------------------------------------------------------------------------
// A. VM 地址空间锁争用 —— **本轮已答完，整组删除**
//
// 结论：wait/hold 合计 2.6% 的窗口时间，锁根本不争用。继续采集只是噪声。
// 下面两个函数保留为空壳，只为不改 `task/task.rs`（不是本 agent 的文件）；
// `vmlock_should_sample` 恒返回 `false` 意味着调用点连 `ticks()` 都不会读，
// 观测代价真正归零，而不只是「记录被丢掉」。
// ---------------------------------------------------------------------------

/// **已退役的空壳**：恒 `false`。调用点因此跳过全部时钟读，零开销。
#[inline(always)]
pub fn vmlock_should_sample(_site: usize) -> bool {
    false
}

/// **已退役的空壳**：VM 锁站点表已删。`vmlock_should_sample` 恒假 ⇒ 本函数
/// 实际不可达；签名保留只为让 `task/task.rs` 的既有调用点继续编译。
#[inline(always)]
pub fn record_vmlock(_site: usize, _kind: VmLockKind, _wait_ticks: u64, _hold_ticks: u64) {}

// ---------------------------------------------------------------------------
// B. RV TLB 粒度 —— **本轮已答完，删除**
//
// RV 结论：整表作废只占单页刷的 0.19%，整条 TLB 通道约 1%。
// LA 的软件 refill/`invtlb` 必须由独立探针重新测量。
// ---------------------------------------------------------------------------

/// **已退役的空壳**。调用点遍布 `smp/tlb.rs` / `mm/vm/kvm/riscv64.rs`（非本
/// agent 文件），故保留签名；空体 + `inline(always)` ⇒ 编译后不留指令。
#[inline(always)]
pub fn record_tlb_flush(_kind: TlbFlushKind, _pages: usize) {}

// ---------------------------------------------------------------------------
// C. 块层读优先 —— **本轮已答完，删除**
//
// 结论：jumped=0、blocked_by_write=0，读优先插队是彻底的 no-op。
// 前台同步读的等待时长直方图一并删除：新的 (b2) 探针
// `record_blocking_duration(SuspReason::BlockIo, ..)` 覆盖同一个问题且口径更
// 一致（按“在等谁”分类而不是按调用点）。标量总量 `Counter::BlkFgReadWaitTicks`
// 仍在 `[PX] blk` 行里保留，因为它只要一次 add。
// ---------------------------------------------------------------------------

/// **已退役的空壳**。调用点在 `drivers/block/multiflight.rs`。
#[inline(always)]
pub fn record_blk_read_wait(_ticks: u64) {}

// ---------------------------------------------------------------------------
// D. 自旋点普查
// ---------------------------------------------------------------------------

/// 自旋点普查：**真正烧 CPU 的忙等**才挂站点号，号码只能取自 [`spin_site`]。
///
/// - `site`：[`spin_site`] 里的常量。≥ [`SPIN_SITES`] 会被夹到
///   [`spin_site::CLAMP`]（该槽非零 ⇒ 有人传了未分配的号码）。
/// - `ticks`：本次忙等烧掉的原始时钟 tick。**不知道时长就传 0**，
///   次数列仍然精确。
///
/// ⚠️ **禁止**把非自旋的量塞进来（核·时间、采样计数、挂起时长……）。
/// 本轮的 bug 正是 `processor::runq_probe` 借位站点 3/7 存核·时间，导致
/// `[PX] spin` 整行不可读。要记别的东西就加自己的探针，不要借这张表。
pub fn record_spin_site(site: usize, ticks: usize) {
    let base = site.min(SPIN_SITES - 1) * SPIN_FIELDS;
    if let Some(slot) = focused_slot() {
        local_add(&slot.spin[base], 1);
        local_add(&slot.spin[base + 1], ticks as u64);
    }
}

// ---------------------------------------------------------------------------
// E. (b1) 核空转 —— **已定案不修，只留最精简的空闲占比**
//
// 定案：进 WFI 时 runnable>0 占 27.59% 的采样，但换算墙钟仅 0.2–0.4%（1–2 秒 /
// 594.7 秒）。因此以下整组删除：
//   · `record_runq_snapshot`（runq×busy 联合分布，`[PX] runq` / `[PX] runq-joint`）
//   · `record_idle_entry`（entry_runnable 直方图）
//   · `record_idle_duration`（idle 时长直方图）
//   · `record_task_census`（无调用点，`task/mod.rs` 已自带 `[PX] census2`）
// 只留 [`record_core_occupancy`]：两个标量，回答「核到底闲了多少」。
// ---------------------------------------------------------------------------

/// 昂贵聚合的采样闸门：只用一次每核 xorshift（[`sample_local`]），1/16 命中。
///
/// 用法：**先问闸门，再去做跨核聚合**。[`record_core_occupancy`] 的入参要遍历
/// 所有核才算得出来，那个遍历才是开销大头；把它挡在闸门后面，probe 自身就永远
/// 不会成为热点。若调用方本来就在 10 Hz 定时器里（每核每秒 ≤10 次），
/// 可以不问闸门直接记，比例关系不受影响。
#[inline(always)]
pub fn runq_should_sample() -> bool {
    sample_local(RUNQ_SAMPLE_MASK, 0x524e_5153_0000_0000)
}

/// **(b1) 的唯一留存读数**：本次采样代表的「空闲核·时间 / 总核·时间」。
///
/// - `idle_core_ticks`：空闲核数 × 本次采样代表的时长（原始时钟 tick）。
/// - `total_core_ticks`：在线核数 × 同一时长。
///
/// 两者同单位，汇总时相除即窗口空闲率，可与 exec 归账（21.1%）和 PC 采样
/// （20.0%）三方互证。取代了原来的 `record_runq_snapshot` + `record_idle_entry`
/// + `record_idle_duration` 三件套。
///
/// 争用纪律：只写本核 `FOCUSED[tp]` 独占缓存行，非 AMO，不读时钟。
#[inline(always)]
pub fn record_core_occupancy(idle_core_ticks: u64, total_core_ticks: u64) {
    if let Some(slot) = focused_slot() {
        local_add(
            &slot.counters[Counter::IdleCoreTicks as usize],
            idle_core_ticks,
        );
        local_add(
            &slot.counters[Counter::TotalCoreTicks as usize],
            total_core_ticks,
        );
    }
}

// ---------------------------------------------------------------------------
// F. (b2) 阻塞归因 —— **本轮主攻方向**
//
// 三个探针，回答三个问题：
//   1. 唤醒够不够快？          → record_futex_wake_latency
//   2. 那 34 个挂起任务在等谁？ → record_susp_reason
//   3. 每种等待各占多少时间？   → record_blocking_duration
//
// 争用纪律（同上，不容商量）：三者**全部**只写本核 `FOCUSED[tp]` 独占缓存行，
// 非 AMO、不读时钟、不取锁。时间戳一律由调用方提供——调用方在挂起/唤醒路径上
// 本来就有时刻可用，多读一次时钟远比在这里放全局原子便宜。
// 血泪教训 `IDLE_MASK`（每次 idle 进出一次全局 RMW，独占 40.9% 内核 PC 采样）
// 绝不重演：本组没有任何一个跨核原子。
// ---------------------------------------------------------------------------

/// **本轮最关键的新量**：futex 唤醒 → 被唤醒任务真正开始被 poll 的延迟。
///
/// `ticks` = `(该任务被重新 poll 的时刻) − (futex_wake 把它标记为可运行的时刻)`，
/// 单位是原始时钟 tick（与 [`ticks`] 同源）。
///
/// 为什么它最关键：futex 阻塞 8,364 次 × 平均 191.77 ms。若唤醒路径本身带
/// 固定延迟，这个延迟会被**放大 8,364 倍**计入墙钟。反过来，若本探针显示平均
/// 延迟只有几十微秒，那 191.77 ms 就全部是对端真的还没释放，锅不在内核，
/// 该去缩短对端的工作而不是调度器——**这一条决定下一轮往哪儿投人力**。
///
/// 记 `n / sum / max` 三个标量 + [`tick_bucket`] 直方图：均值会被极少数长尾
/// 拉飞，必须看形状才能区分「普遍慢」与「偶发卡一下」。
///
/// 无闸门，可无条件直调：一次 tp 读 + 四次本核 load/store。
#[inline(always)]
pub fn record_futex_wake_latency(ticks: u64) {
    if let Some(slot) = focused_slot() {
        local_add(&slot.counters[Counter::FutexWakeSamples as usize], 1);
        local_add(&slot.counters[Counter::FutexWakeTicks as usize], ticks);
        local_max(&slot.futex_wake[0], ticks);
        local_add(&slot.futex_wake[FUTEX_WAKE_FIELDS + tick_bucket(ticks)], 1);
    }
}

/// 任务**进入**挂起时按原因分类计数——直接回答「34 个挂起任务去向不明」。
///
/// 语义：每调用一次 = 发生一次挂起（一个 `suspend_now().await` 真的睡下去了）。
/// 中途反悔没睡的**不要**记，否则分母被稀释。
///
/// 与 [`record_blocking_duration`] 的分工：本函数在**挂起开始**时记，所以窗口
/// 结束时仍在睡的那些任务也会被算进来；`record_blocking_duration` 只在**醒来**
/// 时记，长期不醒的任务一次都不贡献。两者一对比，差值就是「本窗口睡下去还没
/// 醒的」，那正是缺口的形状。
///
/// [`SuspReason::Other`] 是缺口计数器：它占比大就说明还有没埋点的挂起路径，
/// 应该继续细分，而不是就此宣布找到了答案。
///
/// 无闸门，可无条件直调：一次 tp 读 + 两次本核 load/store。
#[inline(always)]
pub fn record_susp_reason(reason: SuspReason) {
    if let Some(slot) = focused_slot() {
        local_add(&slot.counters[Counter::SuspSamples as usize], 1);
        local_add(&slot.susp_reason[reason as usize], 1);
    }
}

/// 一次阻塞**结束**时，按原因记录它睡了多久（原始时钟 tick）。
///
/// `reason` 必须与该次挂起 [`record_susp_reason`] 用的值一致，否则两张表对不上。
/// `ticks` = 唤醒被 poll 的时刻 − 挂起时刻，由调用方相减后传入（本函数不读时钟）。
///
/// 判读：`sum(reason) / 窗口时长` 就是**该原因平均占用了几个任务**（Little 定律），
/// 把八个原因加起来应当逼近实测的 `susp = 38.01`。逼近不了的部分 = 仍未归因，
/// 那时看 [`SuspReason::Other`] 与 `record_susp_reason` 的次数差即可定位。
///
/// 记 `n / sum / max` + [`tick_bucket`] 直方图：futex 平均 191.77 ms 这种数字，
/// 不看直方图无法区分「每次都 191ms」和「大多数 1ms、少数 10 秒」——而这两者
/// 要修的东西完全不同。
///
/// 无闸门，可无条件直调：一次 tp 读 + 四次本核 load/store。
#[inline(always)]
pub fn record_blocking_duration(reason: SuspReason, ticks: u64) {
    let base = reason as usize * (BLOCKED_FIELDS + TICK_BUCKETS);
    if let Some(slot) = focused_slot() {
        local_add(&slot.blocked[base], 1);
        local_add(&slot.blocked[base + 1], ticks);
        local_max(&slot.blocked[base + 2], ticks);
        local_add(&slot.blocked[base + BLOCKED_FIELDS + tick_bucket(ticks)], 1);
    }
}

/// 按 syscall 号累计次数与耗时；汇总时按**总 tick 降序**打印前 12 名。
/// 调用方若自行降采样，比例关系仍成立，但打印的绝对值是采样值。
pub fn record_syscall_ticks(nr: usize, ticks: usize) {
    let index = nr & (SYSCALL_NR_SLOTS - 1);
    let cpu = Instruction::get_tp();
    if cpu >= MAX_PROCESSORS {
        return;
    }
    let table = &*SYSCALL_TICKS[cpu];
    local_add(&table.calls[index], 1);
    local_add(&table.ticks[index], ticks as u64);
}

/// 跨核收割一个计数器并清零。只在 16 秒一次的汇报器里调用。
fn take_counter(counter: Counter) -> u64 {
    let index = counter as usize;
    let mut total = 0u64;
    for cpu in 0..MAX_PROCESSORS {
        total = total.wrapping_add(FOCUSED[cpu].counters[index].swap(0, Ordering::Relaxed));
    }
    total
}

/// 跨核收割一组纯计数/求和字段并清零。
fn take_slice(out: &mut [u64], select: fn(&PerCpuFocused) -> &[AtomicU64]) {
    for cpu in 0..MAX_PROCESSORS {
        for (index, cell) in select(&FOCUSED[cpu]).iter().enumerate() {
            out[index] = out[index].wrapping_add(cell.swap(0, Ordering::Relaxed));
        }
    }
}

/// 跨核收割重复定长记录；`max_mask` 指定记录内哪些 offset 是最大值，
/// 其余字段仍求和。旧 `take_slice` 曾把每核局部 max 相加，八核时可把
/// 尾延迟虚增八倍；focused-v6 起在收割点保留字段语义。
fn take_slice_fieldwise(
    out: &mut [u64],
    select: fn(&PerCpuFocused) -> &[AtomicU64],
    record_fields: usize,
    max_mask: usize,
) {
    assert!(record_fields != 0 && record_fields < usize::BITS as usize);
    assert_eq!(out.len() % record_fields, 0);
    assert_eq!(max_mask >> record_fields, 0);
    for cpu in 0..MAX_PROCESSORS {
        let source = select(&FOCUSED[cpu]);
        assert_eq!(source.len(), out.len());
        for (index, cell) in source.iter().enumerate() {
            let value = cell.swap(0, Ordering::Relaxed);
            if max_mask & (1usize << (index % record_fields)) != 0 {
                out[index] = out[index].max(value);
            } else {
                out[index] = out[index].wrapping_add(value);
            }
        }
    }
}

#[inline(always)]
fn exec_index(class: usize) -> usize {
    class.min(EXEC_CLASS_COUNT - 1)
}

/// Per-hart xorshift sampling.  The common diagnostic path performs one local
/// load/store, never a contended AMO; timer reads and global aggregation happen
/// only for selected operations.
#[inline(always)]
fn sample_local(mask: u64, salt: u64) -> bool {
    let cpu = Instruction::get_tp();
    if cpu >= MAX_PROCESSORS {
        return false;
    }
    let mut state = SAMPLE_STATE[cpu].load(Ordering::Relaxed);
    if state == 0 {
        state = 0x6a09_e667_f3bc_c909 ^ (cpu as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    SAMPLE_STATE[cpu].store(state, Ordering::Relaxed);
    let mut mixed = state ^ salt.wrapping_mul(0xd6e8_feb8_6659_fd93);
    mixed ^= mixed >> 32;
    mixed = mixed.wrapping_mul(0xbea2_25f9_eb34_556d);
    mixed ^= mixed >> 29;
    mixed & mask == 0
}

pub struct UserFaultLockProbe {
    cpu: usize,
    sampled: bool,
    wait_start: usize,
    acquired: usize,
}

#[inline(always)]
pub fn user_fault_lock_begin() -> UserFaultLockProbe {
    let cpu = Instruction::get_tp();
    if cpu < MAX_PROCESSORS {
        USER_FAULT_CURRENT_KIND[cpu].store(USER_FAULT_UNSET, Ordering::Relaxed);
    }
    let sampled = sample_local(USER_FAULT_SAMPLE_MASK, 0x5546_4c4f_434b);
    UserFaultLockProbe {
        cpu,
        sampled,
        wait_start: sampled.then(ticks).unwrap_or(0),
        acquired: 0,
    }
}

#[inline(always)]
pub fn user_fault_lock_acquired(probe: &mut UserFaultLockProbe) {
    if probe.sampled {
        probe.acquired = ticks();
    }
}

#[inline(always)]
pub fn user_fault_mark(kind: UserFaultKind) {
    let cpu = Instruction::get_tp();
    if cpu < MAX_PROCESSORS {
        USER_FAULT_CURRENT_KIND[cpu].store(kind as u8, Ordering::Relaxed);
    }
}

#[inline(always)]
pub fn user_fault_lock_finish(probe: UserFaultLockProbe) {
    if probe.cpu >= MAX_PROCESSORS {
        return;
    }
    let raw = USER_FAULT_CURRENT_KIND[probe.cpu].swap(USER_FAULT_UNSET, Ordering::Relaxed);
    assert!(
        (raw as usize) < USER_FAULT_KIND_COUNT,
        "perfdiag UserFault lock returned without a terminal kind"
    );
    let base = raw as usize * USER_FAULT_FIELDS;
    let slot = &*FOCUSED[probe.cpu];
    probe_add(&slot.user_fault[base + UF_ATTEMPTS], 1);
    if probe.sampled {
        let ended = ticks();
        let wait = probe.acquired.wrapping_sub(probe.wait_start) as u64;
        let hold = ended.wrapping_sub(probe.acquired) as u64;
        probe_add(&slot.user_fault[base + UF_SAMPLES], 1);
        probe_add(&slot.user_fault[base + UF_WAIT_SUM], wait);
        probe_max(&slot.user_fault[base + UF_WAIT_MAX], wait);
        probe_add(&slot.user_fault[base + UF_WAIT_HIST + tick_bucket(wait)], 1);
        probe_add(&slot.user_fault[base + UF_HOLD_SUM], hold);
        probe_max(&slot.user_fault[base + UF_HOLD_MAX], hold);
        probe_add(&slot.user_fault[base + UF_HOLD_HIST + tick_bucket(hold)], 1);
    }
}

#[inline(always)]
pub fn user_fault_trap_terminal(ok: bool) {
    if let Some(slot) = focused_slot() {
        probe_add(&slot.user_fault_terminal[if ok { 0 } else { 1 }], 1);
    }
}

#[inline(always)]
pub fn user_fault_trap_exit_after_cold() {
    if let Some(slot) = focused_slot() {
        probe_add(&slot.user_fault_terminal[2], 1);
    }
}

pub struct UaccessProbe {
    path: UaccessPath,
    access: UaccessAccess,
    sampled: bool,
    started: usize,
    elapsed: [u64; UACCESS_SEGMENT_COUNT],
    seen: [bool; UACCESS_SEGMENT_COUNT],
}

/// 已由调用方持有独占 VM guard 的 direct `ensure_access` 入口分母。
/// 带锁 fast path 必须调用 `ensure_access_inner`，不得重复进入本计数。
#[inline(always)]
pub fn uaccess_direct_ensure(write: bool) {
    if let Some(slot) = focused_slot() {
        probe_add(
            &slot.uaccess_direct[if write {
                UaccessAccess::Write as usize
            } else {
                UaccessAccess::Read as usize
            }],
            1,
        );
    }
}

#[inline(always)]
pub fn uaccess_begin(path: UaccessPath, write: bool) -> UaccessProbe {
    let access = if write {
        UaccessAccess::Write
    } else {
        UaccessAccess::Read
    };
    UaccessProbe {
        path,
        access,
        sampled: sample_local(
            UACCESS_SAMPLE_MASK,
            0x5541_4343_4553 ^ ((path as u64) << 8) ^ access as u64,
        ),
        started: 0,
        elapsed: [0; UACCESS_SEGMENT_COUNT],
        seen: [false; UACCESS_SEGMENT_COUNT],
    }
}

#[inline(always)]
pub fn uaccess_segment_begin(probe: &mut UaccessProbe) {
    if probe.sampled {
        probe.started = ticks();
    }
}

#[inline(always)]
pub fn uaccess_segment_end(probe: &mut UaccessProbe, segment: UaccessSegment) {
    if !probe.sampled {
        return;
    }
    let elapsed = ticks().wrapping_sub(probe.started) as u64;
    probe.elapsed[segment as usize] = probe.elapsed[segment as usize].wrapping_add(elapsed);
    probe.seen[segment as usize] = true;
}

#[inline(always)]
pub fn uaccess_finish(probe: UaccessProbe, outcome: UaccessOutcome) {
    let index = (probe.path as usize * UACCESS_ACCESS_COUNT + probe.access as usize)
        * UACCESS_OUTCOME_COUNT
        + outcome as usize;
    if let Some(slot) = focused_slot() {
        probe_add(&slot.uaccess_outcome[index], 1);
        if probe.sampled {
            for segment in 0..UACCESS_SEGMENT_COUNT {
                if !probe.seen[segment] {
                    continue;
                }
                let axis = (probe.path as usize * UACCESS_ACCESS_COUNT + probe.access as usize)
                    * UACCESS_SEGMENT_COUNT
                    + segment;
                let base = axis * UACCESS_TIME_FIELDS;
                let elapsed = probe.elapsed[segment];
                probe_add(&slot.uaccess_time[base], 1);
                probe_add(&slot.uaccess_time[base + 1], elapsed);
                probe_max(&slot.uaccess_time[base + 2], elapsed);
                probe_add(&slot.uaccess_time[base + 3 + tick_bucket(elapsed)], 1);
            }
        }
    }
}

pub struct FutexLockProbe {
    op: FutexLockOp,
    shard: usize,
    relation: FutexHolderRelation,
    sampled: bool,
    started: usize,
    acquired: usize,
}

#[inline(always)]
pub fn futex_lock_begin(op: FutexLockOp, shard: usize) -> FutexLockProbe {
    debug_assert!(shard < FUTEX_PROBE_SHARDS);
    let slot_index = op as usize * FUTEX_PROBE_SHARDS + shard;
    if let Some(slot) = focused_slot() {
        probe_add(&slot.futex_time[slot_index * FUTEX_TIME_FIELDS], 1);
    }
    let sampled = sample_local(
        FUTEX_SAMPLE_MASK,
        0x4655_5445_5800 ^ ((op as u64) << 8) ^ shard as u64,
    );
    FutexLockProbe {
        op,
        shard,
        relation: FutexHolderRelation::None,
        sampled,
        started: sampled.then(ticks).unwrap_or(0),
        acquired: 0,
    }
}

#[inline(always)]
pub fn futex_lock_is_sampled(probe: &FutexLockProbe) -> bool {
    probe.sampled
}

/// 只在采样调用的首次权威 `try_lock` 失败后读取。此时已经证明锁在该
/// CAS 线性化点被占用；紧随其后的 active 快照用于区分当时的 holder。
#[inline(always)]
pub fn futex_lock_observe_holder(probe: &mut FutexLockProbe, requested_hash: Option<u64>) {
    debug_assert!(probe.sampled);
    let active = &*FUTEX_ACTIVE[probe.shard];
    probe.relation = match active.kind.load(Ordering::Acquire) {
        FUTEX_ACTIVE_KEY => {
            if Some(active.hash.load(Ordering::Relaxed)) == requested_hash {
                FutexHolderRelation::SameKey
            } else {
                FutexHolderRelation::CrossKey
            }
        }
        FUTEX_ACTIVE_MAINT => FutexHolderRelation::Maintenance,
        _ => FutexHolderRelation::Transition,
    };
}

#[inline(always)]
pub fn futex_lock_acquired(probe: &mut FutexLockProbe, key_hash: Option<u64>) {
    probe.acquired = probe.sampled.then(ticks).unwrap_or(0);
    let active = &*FUTEX_ACTIVE[probe.shard];
    if let Some(hash) = key_hash {
        active.hash.store(hash, Ordering::Relaxed);
        active.kind.store(FUTEX_ACTIVE_KEY, Ordering::Release);
    } else {
        active.kind.store(FUTEX_ACTIVE_MAINT, Ordering::Release);
    }
    if probe.sampled {
        let axis = probe.op as usize * FUTEX_PROBE_SHARDS + probe.shard;
        let relation = axis * FUTEX_REL_COUNT + probe.relation as usize;
        let base = axis * FUTEX_TIME_FIELDS;
        let wait = probe.acquired.wrapping_sub(probe.started) as u64;
        if let Some(slot) = focused_slot() {
            probe_add(&slot.futex_relation[relation], 1);
            probe_add(&slot.futex_time[base + 1], 1);
            probe_add(&slot.futex_time[base + 2], wait);
            probe_max(&slot.futex_time[base + 3], wait);
            probe_add(&slot.futex_time[base + 4 + tick_bucket(wait)], 1);
        }
    }
}

#[inline(always)]
pub fn futex_lock_releasing(probe: &FutexLockProbe) {
    if probe.sampled {
        let hold = ticks().wrapping_sub(probe.acquired) as u64;
        let base = (probe.op as usize * FUTEX_PROBE_SHARDS + probe.shard) * FUTEX_TIME_FIELDS;
        if let Some(slot) = focused_slot() {
            probe_add(&slot.futex_time[base + 11], hold);
            probe_max(&slot.futex_time[base + 12], hold);
            probe_add(&slot.futex_time[base + 13 + tick_bucket(hold)], 1);
        }
    }
    // 保持 holder 标签覆盖诊断计数自身的持锁时间，只在真正 Drop guard
    // 的前一刻撤销，尽量缩短“CAS失败但active为NONE”的过渡窗口。
    FUTEX_ACTIVE[probe.shard]
        .kind
        .store(FUTEX_ACTIVE_NONE, Ordering::Release);
}

#[inline(always)]
pub fn futex_remove_result(removed: bool) {
    if let Some(slot) = focused_slot() {
        probe_add(&slot.futex_meta[0], 1);
        probe_add(&slot.futex_meta[if removed { 1 } else { 2 }], 1);
    }
}

#[inline(always)]
pub fn futex_requeue_shape(same_shard: bool) {
    if let Some(slot) = focused_slot() {
        probe_add(&slot.futex_meta[if same_shard { 3 } else { 4 }], 1);
    }
}

pub struct FutexMigrationProbe {
    op: FutexMigrationOp,
    sampled: bool,
    started: usize,
    acquired: usize,
}

#[inline(always)]
pub fn futex_migration_begin(op: FutexMigrationOp) -> FutexMigrationProbe {
    if let Some(slot) = focused_slot() {
        probe_add(&slot.futex_meta[5 + op as usize * FUTEX_TIME_FIELDS], 1);
    }
    let sampled = sample_local(FUTEX_SAMPLE_MASK, 0x4d49_4752 ^ op as u64);
    FutexMigrationProbe {
        op,
        sampled,
        started: sampled.then(ticks).unwrap_or(0),
        acquired: 0,
    }
}

#[inline(always)]
pub fn futex_migration_acquired(probe: &mut FutexMigrationProbe) {
    if probe.sampled {
        probe.acquired = ticks();
    }
}

#[inline(always)]
pub fn futex_migration_finish(probe: FutexMigrationProbe) {
    if !probe.sampled {
        return;
    }
    let wait = probe.acquired.wrapping_sub(probe.started) as u64;
    let hold = ticks().wrapping_sub(probe.acquired) as u64;
    let base = 5 + probe.op as usize * FUTEX_TIME_FIELDS;
    if let Some(slot) = focused_slot() {
        probe_add(&slot.futex_meta[base + 1], 1);
        probe_add(&slot.futex_meta[base + 2], wait);
        probe_max(&slot.futex_meta[base + 3], wait);
        probe_add(&slot.futex_meta[base + 4 + tick_bucket(wait)], 1);
        probe_add(&slot.futex_meta[base + 11], hold);
        probe_max(&slot.futex_meta[base + 12], hold);
        probe_add(&slot.futex_meta[base + 13 + tick_bucket(hold)], 1);
    }
}

#[inline(always)]
pub fn record_tlb_mailbox(
    origin: TlbDrainOrigin,
    state: TlbMailboxState,
    action: TlbMailboxAction,
    ack_advanced: bool,
) {
    if let Some(slot) = focused_slot() {
        let index = (((origin as usize * TLB_MAILBOX_STATE_COUNT + state as usize)
            * TLB_MAILBOX_ACTION_COUNT
            + action as usize)
            * TLB_MAILBOX_ACK_COUNT)
            + ack_advanced as usize;
        slot.tlb_drain[index].fetch_add(1, Ordering::Relaxed);
    }
}

#[inline(always)]
pub fn wait_should_sample(reason: WaitReason, tid: usize) -> bool {
    sample_local(63, ((reason as u64) << 48) ^ tid as u64)
}

fn syscall_family(id: usize) -> SyscallFamily {
    match id {
        63 | 65 | 67 | 69 | 71 | 78 | 213 => SyscallFamily::Read,
        64 | 66 | 68 | 70 | 75..=77 => SyscallFamily::Write,
        33..=57 | 61 | 62 | 79 | 80 | 88 => SyscallFamily::FsMeta,
        214..=216 | 222 | 226..=233 => SyscallFamily::Vm,
        98..=100 => SyscallFamily::Futex,
        95 | 260 => SyscallFamily::Wait,
        59 | 220 | 435 => SyscallFamily::Spawn,
        221 | 281 => SyscallFamily::Exec,
        81..=83 => SyscallFamily::Sync,
        72 | 73 | 133 | 137 | 22 | 441 => SyscallFamily::Poll,
        _ => SyscallFamily::Other,
    }
}

pub fn syscall_sample_begin(
    syscall_id: usize,
    class: usize,
    live_kernel_ns: usize,
) -> Option<SyscallSample> {
    let family = syscall_family(syscall_id);
    // Rare process/VM transitions are sampled densely; high-frequency I/O and
    // metadata calls use 1/256 to keep the diagnostic below the TCG noise floor.
    let mask = match family {
        SyscallFamily::Vm | SyscallFamily::Spawn | SyscallFamily::Exec => 7,
        _ => 255,
    };
    sample_local(mask, ((syscall_id as u64) << 32) ^ class as u64).then(|| SyscallSample {
        family,
        class: exec_index(class),
        kernel_ns: live_kernel_ns,
        wall_ticks: ticks(),
    })
}

pub fn syscall_sample_finish(sample: SyscallSample, live_kernel_ns: usize) {
    let slot = sample.family as usize * EXEC_CLASS_COUNT + sample.class;
    let kernel = live_kernel_ns.saturating_sub(sample.kernel_ns) as u64;
    SYSCALL_SAMPLE_COUNT[slot].fetch_add(1, Ordering::Relaxed);
    SYSCALL_KERNEL_NS[slot].fetch_add(kernel, Ordering::Relaxed);
    SYSCALL_WALL_TICKS[slot].fetch_add(
        ticks().wrapping_sub(sample.wall_ticks) as u64,
        Ordering::Relaxed,
    );
    SYSCALL_KERNEL_MAX_NS[slot].fetch_max(kernel, Ordering::Relaxed);
}

#[inline(always)]
pub fn fault_sample_begin(kind_hint: FaultKind) -> Option<usize> {
    let mask = match kind_hint {
        FaultKind::CowCopy | FaultKind::CowReuse | FaultKind::FileCold => 7,
        _ => 127,
    };
    sample_local(mask, 0xf17e_0000_0000_0000 ^ kind_hint as u64).then(ticks)
}

pub fn record_fault_sample(kind: FaultKind, class: usize, start: Option<usize>) {
    let Some(start) = start else { return };
    let slot = kind as usize * EXEC_CLASS_COUNT + exec_index(class);
    FAULT_SAMPLE_COUNT[slot].fetch_add(1, Ordering::Relaxed);
    FAULT_TICKS[slot].fetch_add(ticks().wrapping_sub(start) as u64, Ordering::Relaxed);
}

#[inline(always)]
fn depth_bucket(depth: usize) -> usize {
    match depth {
        0 => 0,
        1 => 1,
        2..=3 => 2,
        4..=7 => 3,
        8..=15 => 4,
        16..=31 => 5,
        _ => 6,
    }
}

pub fn record_block_enqueue_depth(
    profile: BlockProfile,
    pending_ahead: usize,
    inflight: usize,
    background_writes_ahead: usize,
) {
    let base = profile as usize * QUEUE_DEPTH_BUCKETS;
    BLOCK_ENQUEUE_DEPTH[base + depth_bucket(pending_ahead)].fetch_add(1, Ordering::Relaxed);
    BLOCK_BG_AHEAD[base + depth_bucket(background_writes_ahead)].fetch_add(1, Ordering::Relaxed);
    BLOCK_PENDING_MAX_FOCUSED.fetch_max(pending_ahead, Ordering::Relaxed);
    BLOCK_INFLIGHT_HIST[inflight.min(8)].fetch_add(1, Ordering::Relaxed);
}

pub fn mprotect_sample_begin() -> Option<usize> {
    sample_local(63, 0x6d70_726f_7465_6374).then(ticks)
}

pub fn record_mprotect_stages(
    start: Option<usize>,
    after_walk: usize,
    after_flush: usize,
    after_dirty: usize,
    after_coalesce: usize,
    regions: usize,
    resident: usize,
) {
    let Some(start) = start else { return };
    MPROTECT_SAMPLE_COUNT.fetch_add(1, Ordering::Relaxed);
    MPROTECT_WALK_TICKS.fetch_add(after_walk.wrapping_sub(start) as u64, Ordering::Relaxed);
    MPROTECT_FLUSH_TICKS.fetch_add(
        after_flush.wrapping_sub(after_walk) as u64,
        Ordering::Relaxed,
    );
    MPROTECT_DIRTY_TICKS.fetch_add(
        after_dirty.wrapping_sub(after_flush) as u64,
        Ordering::Relaxed,
    );
    MPROTECT_COALESCE_TICKS.fetch_add(
        after_coalesce.wrapping_sub(after_dirty) as u64,
        Ordering::Relaxed,
    );
    MPROTECT_REGIONS.fetch_add(regions as u64, Ordering::Relaxed);
    MPROTECT_RESIDENT.fetch_add(resident as u64, Ordering::Relaxed);
}

pub fn record_tlb_batch_size(size: usize) {
    let cpu = Instruction::get_tp();
    if cpu >= MAX_PROCESSORS {
        return;
    }
    let bucket = match size {
        0 => return,
        1 => 0,
        2 => 1,
        3..=4 => 2,
        5..=8 => 3,
        9..=16 => 4,
        _ => 5,
    };
    TLB_BATCH_SIZE[cpu].hist[bucket].fetch_add(1, Ordering::Relaxed);
}

pub fn record_exec_sample(class: usize, wall_ticks: usize, user_ns: usize, kernel_ns: usize) {
    let class = exec_index(class);
    EXEC_DONE[class].fetch_add(1, Ordering::Relaxed);
    EXEC_WALL_TICKS[class].fetch_add(wall_ticks as u64, Ordering::Relaxed);
    EXEC_USER_NS[class].fetch_add(user_ns as u64, Ordering::Relaxed);
    EXEC_KERNEL_NS[class].fetch_add(kernel_ns as u64, Ordering::Relaxed);
}

pub fn record_exec_wait(
    class: usize,
    reason: WaitReason,
    blocked_ticks: usize,
    ready_ticks: usize,
) {
    if reason == WaitReason::None {
        return;
    }
    let slot = exec_index(class) * WAIT_REASON_COUNT + reason as usize;
    EXEC_WAIT_COUNT[slot].fetch_add(1, Ordering::Relaxed);
    EXEC_BLOCKED_TICKS[slot].fetch_add(blocked_ticks as u64, Ordering::Relaxed);
    EXEC_READY_TICKS[slot].fetch_add(ready_ticks as u64, Ordering::Relaxed);
}

/// Select one short timer window out of 64 for each VM operation.  The hot
/// path performs only a per-hart atomic load; AMO updates and timer reads occur
/// exclusively inside selected windows.
#[inline(always)]
pub fn vm_sample_begin(op: VmOp) -> Option<usize> {
    sample_local(127, 0x564d_0000_0000_0000 ^ op as u64).then(ticks)
}

pub fn record_vm_sample(op: VmOp, wait_ticks: usize, hold_ticks: usize) {
    let index = op as usize;
    VM_SAMPLE_COUNT[index].fetch_add(1, Ordering::Relaxed);
    VM_WAIT_TICKS[index].fetch_add(wait_ticks as u64, Ordering::Relaxed);
    VM_HOLD_TICKS[index].fetch_add(hold_ticks as u64, Ordering::Relaxed);
}

#[inline(always)]
pub fn block_should_sample(profile: BlockProfile, sector: usize, class: usize) -> bool {
    sample_local(
        255,
        (sector as u64)
            ^ ((profile as u64) << 48)
            ^ (class as u64).wrapping_mul(0xd6e8_feb8_6659_fd93),
    )
}

pub fn record_block_queue(profile: BlockProfile, ticks: usize) {
    BLOCK_QUEUE_TICKS[profile as usize].fetch_add(ticks as u64, Ordering::Relaxed);
}

pub fn record_block_finish(
    profile: BlockProfile,
    class: usize,
    device_ticks: usize,
    total_ticks: usize,
) {
    let profile_index = profile as usize;
    let class = exec_index(class);
    BLOCK_SAMPLE_COUNT[profile_index].fetch_add(1, Ordering::Relaxed);
    BLOCK_DEVICE_TICKS[profile_index].fetch_add(device_ticks as u64, Ordering::Relaxed);
    BLOCK_TOTAL_TICKS[profile_index].fetch_add(total_ticks as u64, Ordering::Relaxed);
    let slot = profile_index * EXEC_CLASS_COUNT + class;
    BLOCK_CLASS_COUNT[slot].fetch_add(1, Ordering::Relaxed);
    BLOCK_CLASS_TICKS[slot].fetch_add(total_ticks as u64, Ordering::Relaxed);
}

pub fn record_page_wait(asynchronous: bool, elapsed_ticks: usize) {
    let (count, ticks) = if asynchronous {
        (&PAGE_ASYNC_WAIT_COUNT, &PAGE_ASYNC_WAIT_TICKS)
    } else {
        (&PAGE_SYNC_WAIT_COUNT, &PAGE_SYNC_WAIT_TICKS)
    };
    count.fetch_add(1, Ordering::Relaxed);
    ticks.fetch_add(elapsed_ticks as u64, Ordering::Relaxed);
}

pub fn classify_exec(path: &[u8]) -> ExecClass {
    let base = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let contains = |needle: &[u8]| base.windows(needle.len()).any(|window| window == needle);
    if contains(b"rustc") {
        ExecClass::Rustc
    } else if contains(b"build-script") {
        ExecClass::BuildScript
    } else if base == b"cc"
        || base == b"c++"
        || base == b"gcc"
        || base == b"g++"
        || base == b"clang"
        || base == b"clang++"
        || contains(b"cmake")
        || contains(b"ninja")
    {
        ExecClass::Cc
    } else if base == b"ld" || base == b"ar" || base == b"ranlib" || contains(b"linker") {
        ExecClass::Link
    } else if contains(b"cargo") {
        ExecClass::Cargo
    } else if base == b"sh" || base == b"bash" || base == b"dash" || base == b"busybox" {
        ExecClass::Shell
    } else {
        ExecClass::Other
    }
}

pub fn record_exec_lifetime(class: usize, elapsed_ticks: usize) {
    let (count, ticks_event) = match class {
        x if x == ExecClass::Rustc as usize => (Event::ExecRustcLife, Event::ExecRustcTicks),
        x if x == ExecClass::BuildScript as usize => (Event::ExecBuildLife, Event::ExecBuildTicks),
        x if x == ExecClass::Cc as usize => (Event::ExecCcLife, Event::ExecCcTicks),
        x if x == ExecClass::Link as usize => (Event::ExecLinkLife, Event::ExecLinkTicks),
        x if x == ExecClass::Cargo as usize => (Event::ExecCargoLife, Event::ExecCargoTicks),
        x if x == ExecClass::Shell as usize => (Event::ExecShellLife, Event::ExecShellTicks),
        x if x == ExecClass::Other as usize => (Event::ExecOtherLife, Event::ExecOtherTicks),
        _ => return,
    };
    inc(count);
    add(ticks_event, elapsed_ticks);
}

#[inline(always)]
pub fn set_gauge(_gauge: Gauge, _value: usize) {}

#[inline(always)]
pub fn observe_runqueue(_depth: usize) {}

#[inline(always)]
pub fn publish_runqueue_for(_cpu: usize, _local: usize, _stealable: usize, _rt: usize) {}

#[inline(always)]
pub fn observe_block_queue(_inflight: usize, _pending: usize) {}

#[inline(always)]
pub fn observe_tlb_wait(_spins: usize) {}

// [删] `delta` / `per_cpu_delta` 及其唯一消费者 `report_snapshot_legacy`（旧 [PD]
// 逐事件全量 dump，~420 行）已整组删除：`inc`/`add` 早在 focused pass 就 no-op 化，
// 这套读 COUNTERS 的旧聚合器读到的永远是 0，是彻头彻尾的死代码，正是本轮要清的
// 「per-event 刷屏」遗骸。COUNTERS/LAST_TOTALS/GAUGES 等旧静态量保留（其它符号仍引用）。

struct BufW<'a> {
    buf: &'a mut [u8],
    pos: usize,
    truncated: bool,
}

impl Write for BufW<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.buf.len().saturating_sub(self.pos);
        let copy = room.min(s.len());
        self.buf[self.pos..self.pos + copy].copy_from_slice(&s.as_bytes()[..copy]);
        self.pos += copy;
        self.truncated |= copy != s.len();
        Ok(())
    }
}

/// 10 Hz per-hart scheduler sampler. It reads only a lock-free lane snapshot
/// and writes this hart's private cacheline. No queue lock, heap allocation,
/// formatting or UART access is allowed in IRQ context.
#[inline(always)]
pub fn on_timer_tick(in_kernel: bool, interrupted_pc: usize) {
    let cpu = Instruction::get_tp();
    if cpu >= MAX_PROCESSORS {
        return;
    }
    let next = TIMER_SAMPLE_SEQ[cpu]
        .load(Ordering::Relaxed)
        .wrapping_add(1);
    TIMER_SAMPLE_SEQ[cpu].store(next, Ordering::Relaxed);
    if let Some(task) = crate::processor::processor::current_task() {
        let class = exec_index(task.perf_exec_class());
        if in_kernel {
            ACTIVE_SAMPLES[cpu].kernel[class].fetch_add(1, Ordering::Relaxed);
        } else {
            ACTIVE_SAMPLES[cpu].user[class].fetch_add(1, Ordering::Relaxed);
            // 探针① 广维度：被打断的用户 sepc 按 region×class / region×phase 归类。
            // 纯算术区间判定，无锁、不 walk VMA（中断安全，见 classify_user_region）。
            let region = classify_user_region(interrupted_pc);
            let us = &*USER_SAMP[cpu];
            us.region_class[region * EXEC_CLASS_COUNT + class].fetch_add(1, Ordering::Relaxed);
            us.region_phase[region * PHASE_COUNT + current_phase()].fetch_add(1, Ordering::Relaxed);
        }
    }
    // Per-hart fixed Misra-Gries-style table: hot PCs survive collisions,
    // cold one-offs decay, and the interrupt path never allocates/locks.
    // 内核 PC 走 KERNEL_PC；用户 PC 走 USER_PC（探针① 深维度热点 top-N）。
    let table = if in_kernel {
        &*KERNEL_PC[cpu]
    } else {
        &*USER_PC[cpu]
    };
    let index = ((interrupted_pc >> 2).wrapping_mul(0x9e37_79b1)) & 63;
    let old_pc = table.pcs[index].load(Ordering::Relaxed);
    let count = table.counts[index].load(Ordering::Relaxed);
    if old_pc == interrupted_pc {
        table.counts[index].store(count.wrapping_add(1), Ordering::Relaxed);
    } else if count == 0 {
        table.pcs[index].store(interrupted_pc, Ordering::Relaxed);
        table.counts[index].store(1, Ordering::Relaxed);
    } else {
        table.counts[index].store(count - 1, Ordering::Relaxed);
    }
}

/// 处理 perfdiag 专用 getpid marker。真正的 snapshot 收割只能交给 reporter
/// 内核任务：`report_snapshot` 带 32 KiB 固定缓冲，绝不能压到 64 KiB 的陷入栈上。
///
/// 请求/ACK 都由 Acquire/Release 串起。marker 是测试镜像里的单一顺序调用者；
/// 若并发或 reporter 消失，说明诊断协议本身已坏，30 秒后明确 panic，而不是让
/// 用户态悄悄继续并产出一份边界错误的长测数据。
pub async fn phase_marker_syscall(syscall_id: usize, arg0: usize, arg1: usize) {
    use core::time::Duration;

    if syscall_id != PHASE_MARKER_SYSCALL_GETPID || arg0 != PHASE_MARKER_MAGIC {
        return;
    }
    let (request, ack) = match arg1 {
        PHASE_MARKER_BEGIN => (MARKER_BEGIN_REQUEST, MARKER_BEGIN_ACK),
        PHASE_MARKER_END => (MARKER_END_REQUEST, MARKER_END_ACK),
        _ => return,
    };
    MARKER_STATE
        .compare_exchange(MARKER_IDLE, request, Ordering::AcqRel, Ordering::Acquire)
        .expect("perfdiag phase marker requests must be serialized");

    let started = ticks();
    let timeout = Timer::get_timer_freq().saturating_mul(30);
    loop {
        let state = MARKER_STATE.load(Ordering::Acquire);
        if state == ack {
            break;
        }
        assert_eq!(
            state, request,
            "perfdiag reporter published an invalid marker state"
        );
        assert!(
            ticks().wrapping_sub(started) < timeout,
            "perfdiag reporter did not ACK phase marker within 30 seconds"
        );
        crate::timer::timed_task::ksleep(Duration::from_millis(1)).await;
    }
    MARKER_STATE
        .compare_exchange(ack, MARKER_IDLE, Ordering::AcqRel, Ordering::Acquire)
        .expect("perfdiag phase marker ACK ownership changed");
}

/// 低优先级诊断任务。正常报告仍保持 16 秒一次；仅 perfdiag 为 marker
/// 握手每 100 ms 检查一次控制字。BEGIN 先完整收割但不输出旧 snapshot，
/// 再把 seq/tick 边界重置后 ACK；END 强制输出最后一个完整报告后 ACK。
pub async fn reporter_loop() {
    use core::time::Duration;

    let report_period = Timer::get_timer_freq().saturating_mul(16);
    let mut last_periodic = ticks();
    loop {
        crate::timer::timed_task::ksleep(Duration::from_millis(100)).await;
        match MARKER_STATE.load(Ordering::Acquire) {
            MARKER_BEGIN_REQUEST => {
                report_snapshot(false);
                REPORT_SEQ.store(0, Ordering::Relaxed);
                let now = ticks();
                LAST_REPORT_TICKS.store(now, Ordering::Relaxed);
                CURRENT_PHASE.store(0, Ordering::Relaxed);
                last_periodic = now;
                MARKER_STATE.store(MARKER_BEGIN_ACK, Ordering::Release);
                continue;
            }
            MARKER_END_REQUEST => {
                report_snapshot(true);
                last_periodic = ticks();
                MARKER_STATE.store(MARKER_END_ACK, Ordering::Release);
                continue;
            }
            MARKER_IDLE | MARKER_BEGIN_ACK | MARKER_END_ACK => {}
            state => panic!("perfdiag reporter saw invalid marker state {state}"),
        }
        let now = ticks();
        if now.wrapping_sub(last_periodic) >= report_period {
            report_snapshot(true);
            last_periodic = ticks();
        }
    }
}

const EXEC_NAMES: [&str; EXEC_CLASS_COUNT] = [
    "none", "rustc", "build", "cc", "link", "cargo", "shell", "other",
];
const WAIT_NAMES: [&str; WAIT_REASON_COUNT] = [
    "none", "futex", "wait4", "file-r", "file-w", "pipe-r", "pipe-w", "poll", "sleep", "other-io",
];
const VM_NAMES: [&str; VM_OP_COUNT] = [
    "mmap",
    "munmap",
    "mprotect",
    "brk",
    "fork-cow",
    "user-pf",
    "kernel-pf",
    "futex-key",
    "other",
];
const BLOCK_NAMES: [&str; BLOCK_PROFILE_COUNT] = [
    "sync-r",
    "sync-w",
    "user-async-r",
    "user-async-w",
    "kernel-async-r",
    "kernel-async-w",
    "flush",
];
const SYSCALL_NAMES: [&str; SYSCALL_FAMILY_COUNT] = [
    "read", "write", "fsmeta", "vm", "futex", "wait", "spawn", "exec", "sync", "poll", "other",
];
const FAULT_NAMES: [&str; FAULT_KIND_COUNT] = [
    "valid-race",
    "dirty-bit",
    "stale-w",
    "shared-w",
    "cow-copy",
    "cow-reuse",
    "lazy-data",
    "lazy-stack",
    "lazy-heap",
    "lazy-mmap",
    "file-ready",
    "file-cold",
    "error",
];

const TLB_CAUSE_NAMES: [&str; TLB_CAUSE_COUNT] = [
    "brk",
    "munmap",
    "mprotect",
    "cow",
    "fault-around",
    "exec",
    "exit",
    "other",
];

/// 挂起原因名字表，下标即 [`SuspReason`]。汇总行用它做键名，
/// 脚本可直接 `grep 'reason=futex'`。
const SUSP_REASON_NAMES: [&str; SUSP_REASON_COUNT] = [
    "futex", "io", "pipe", "sock", "timer", "wait", "ktask", "other",
];

/// D. 每窗口归一化分母：把跨窗口相关性分析需要的所有分母压进**一行**。
///
/// 有了这一行就可以直接算「用户态单位工作成本」，并与同窗口的
/// `[PX] runq` / `[PX] idle` / `[PX] census` 做相关性——本轮要判的
/// 「核在空转是因为没铺开(b1) 还是因为都在阻塞(b2)」全靠这几行对齐。
///
/// 取数说明（**不重复统计**，全部是 `load` 而非 `swap`，真正的收割仍归各自分区）：
/// - `dt_ticks` / `tick_hz`：与首行 `[PX seq=..]` 同源，这里重复一份纯粹是为了
///   单行 grep 就能拿全分母；两者永远相等。
/// - `user_samp` / `kern_samp`：10 Hz 定时器 PC 采样的用户态/内核态驻留样本数，
///   跨全部 exec class 求和。**这才是本窗口真实的用户/内核时间比**，与
///   `[PX] active class=..` 逐类分解同源。
/// - `user_ns` / `kernel_ns` / `exec_done`：进程**退休时**归账的累计量，跨类求和，
///   与 `[PX] exec class=..` 同源。注意它是退休归账、不是本窗口发生量：一个跑了
///   80 秒的 rustc 会把全部 80 秒记进它退出的那个窗口，所以做逐窗口相关性时
///   优先用 `user_samp`，`user_ns` 只用来换算绝对单位。
fn report_norm(w: &mut BufW<'_>, dt: usize) {
    let mut user_samp = 0u64;
    let mut kern_samp = 0u64;
    let mut user_ns = 0u64;
    let mut kernel_ns = 0u64;
    let mut exec_done = 0u64;
    for class in 0..EXEC_CLASS_COUNT {
        for cpu in 0..MAX_PROCESSORS {
            user_samp =
                user_samp.wrapping_add(ACTIVE_SAMPLES[cpu].user[class].load(Ordering::Relaxed));
            kern_samp =
                kern_samp.wrapping_add(ACTIVE_SAMPLES[cpu].kernel[class].load(Ordering::Relaxed));
        }
        user_ns = user_ns.wrapping_add(EXEC_USER_NS[class].load(Ordering::Relaxed));
        kernel_ns = kernel_ns.wrapping_add(EXEC_KERNEL_NS[class].load(Ordering::Relaxed));
        exec_done = exec_done.wrapping_add(EXEC_DONE[class].load(Ordering::Relaxed));
    }
    let _ = write!(
        w,
        "[PX] norm dt_ticks={} tick_hz={} user_samp={} kern_samp={} user_ns={} kernel_ns={} exec_done={}\r\n",
        dt,
        Timer::get_timer_freq(),
        user_samp,
        kern_samp,
        user_ns,
        kernel_ns,
        exec_done
    );
}

/// 整数百分位均值：`sum/n` 放大 100 倍，避免在 `no_std` 汇报器里引入浮点。
/// 汇报器每 16 秒才跑一次，这里的除法与热路径无关。
#[inline]
fn avg_x100(sum: u64, n: u64) -> u64 {
    if n == 0 {
        0
    } else {
        sum.wrapping_mul(100) / n
    }
}

/// **(b1) 空闲率**：一行两个标量 + 百分比，取代原来的 `[PX] runq` /
/// `[PX] runq-joint` / `[PX] idle` / `[PX] census` 四行。
///
/// ```text
/// [PX] idle idle_core_ticks=N total_core_ticks=N pctx100=NNNN
/// ```
///
/// `pctx100` 是空闲百分比 ×100（整数，避免 `no_std` 浮点）：2005 即 20.05%。
/// 与 exec 归账（21.1%）和 PC 采样（20.0%）三方互证；本轮已定案 (b1) 不值得修，
/// 这一行只做回归监测——数值明显上蹿说明有人把调度器改坏了。
fn report_idle_share(w: &mut BufW<'_>) {
    let idle = take_counter(Counter::IdleCoreTicks);
    let total = take_counter(Counter::TotalCoreTicks);
    if total != 0 {
        let _ = write!(
            w,
            "[PX] idle idle_core_ticks={} total_core_ticks={} pctx100={}\r\n",
            idle,
            total,
            avg_x100(idle.wrapping_mul(100), total)
        );
    }
}

/// **(b2) 阻塞归因分区**——本轮主攻方向的输出。三段：
///
/// ```text
/// [PX] futex-wake n=N ticks=N max=N avgx100=N hist=[..7..]
/// [PX] susp n=N futex=N io=N pipe=N sock=N timer=N wait=N ktask=N other=N
/// [PX] blocked reason=futex n=N ticks=N max=N hist=[..7..]
/// ```
///
/// 判读顺序（照抄即可，不要跳步）：
/// 1. `futex-wake` 的 `ticks/n`（或 `avgx100`）换算成毫秒。**若 ≪ 191.77 ms**，
///    唤醒路径是干净的，futex 阻塞是对端真的没释放 ⇒ 下一轮别动调度器；
///    **若同量级**，唤醒延迟被放大了 8,364 倍，那就是最大的一块肉。
///    `hist` 长尾（后两桶非零）比均值更值钱：偶发卡顿和普遍慢要修的东西不同。
/// 2. `susp` 各原因占比 ⇒ 那 34 个「去向不明」的挂起任务在等谁。
///    `other` 若仍占大头，说明还有没埋点的挂起路径，继续细分，别急着下结论。
/// 3. `blocked` 每行的 `ticks / 窗口 tick 数`（见 `[PX] norm dt_ticks`）
///    = **该原因平均占用了几个任务**（Little 定律）。八行相加应逼近实测
///    `susp = 38.01`；差多少就是还没归因的部分。
/// 4. `susp` 的 `n` 与 `blocked` 各行 `n` 之差 = 本窗口睡下去还没醒的次数，
///    正是长阻塞的直接证据。
fn report_blocking(w: &mut BufW<'_>) {
    let mut futex = [0u64; FUTEX_WAKE_FIELDS + TICK_BUCKETS];
    take_slice_fieldwise(
        &mut futex,
        |cpu| cpu.futex_wake.as_slice(),
        FUTEX_WAKE_FIELDS + TICK_BUCKETS,
        1 << 0,
    );
    let futex_n = take_counter(Counter::FutexWakeSamples);
    let futex_ticks = take_counter(Counter::FutexWakeTicks);
    if futex_n != 0 || futex_ticks != 0 {
        let _ = write!(
            w,
            "[PX] futex-wake n={} ticks={} max={} avgx100={} hist={:?}\r\n",
            futex_n,
            futex_ticks,
            futex[0],
            avg_x100(futex_ticks, futex_n),
            &futex[FUTEX_WAKE_FIELDS..]
        );
    }

    let mut susp = [0u64; SUSP_REASON_COUNT];
    take_slice(&mut susp, |cpu| cpu.susp_reason.as_slice());
    let susp_n = take_counter(Counter::SuspSamples);
    if susp_n != 0 {
        let _ = write!(w, "[PX] susp n={}", susp_n);
        for reason in 0..SUSP_REASON_COUNT {
            let _ = write!(w, " {}={}", SUSP_REASON_NAMES[reason], susp[reason]);
        }
        let _ = write!(w, "\r\n");
    }

    let mut blocked = [0u64; SUSP_REASON_COUNT * (BLOCKED_FIELDS + TICK_BUCKETS)];
    take_slice_fieldwise(
        &mut blocked,
        |cpu| cpu.blocked.as_slice(),
        BLOCKED_FIELDS + TICK_BUCKETS,
        1 << 2,
    );
    for reason in 0..SUSP_REASON_COUNT {
        let base = reason * (BLOCKED_FIELDS + TICK_BUCKETS);
        if blocked[base] == 0 && blocked[base + 1] == 0 {
            continue;
        }
        let _ = write!(
            w,
            "[PX] blocked reason={} n={} ticks={} max={} hist={:?}\r\n",
            SUSP_REASON_NAMES[reason],
            blocked[base],
            blocked[base + 1],
            blocked[base + 2],
            &blocked[base + BLOCKED_FIELDS..base + BLOCKED_FIELDS + TICK_BUCKETS]
        );
    }
}

/// 探针① 输出：用户 PC 归账（region×class / region×phase + 每核热点 top-N）。
///
/// ```text
/// [PX] upc-region region=file-mmap total=N none=.. rustc=.. build=.. cc=.. link=.. cargo=.. shell=.. other=..
/// [PX] upc-phase region=file-mmap p1=N p2=N
/// [PX] upc cpu=C pc=0x.. samples=N
/// ```
///
/// region 是**固定布局近似**（见 classify_user_region）：exe/heap=主 exe.text+brk 堆，
/// ld.so=动态链接器，file-mmap=按需映射的 libc.so，stack=用户栈。用户样本占比看
/// `[PX] norm user_samp/kern_samp`；本区回答「那 92% 用户时间落在哪个 backing / 哪一相」。
fn report_user_pc(w: &mut BufW<'_>) {
    let mut region_class = [0u64; USER_REGION_COUNT * EXEC_CLASS_COUNT];
    let mut region_phase = [0u64; USER_REGION_COUNT * PHASE_COUNT];
    for cpu in 0..MAX_PROCESSORS {
        for (i, cell) in USER_SAMP[cpu].region_class.iter().enumerate() {
            region_class[i] = region_class[i].wrapping_add(cell.swap(0, Ordering::Relaxed));
        }
        for (i, cell) in USER_SAMP[cpu].region_phase.iter().enumerate() {
            region_phase[i] = region_phase[i].wrapping_add(cell.swap(0, Ordering::Relaxed));
        }
    }
    for region in 0..USER_REGION_COUNT {
        let base = region * EXEC_CLASS_COUNT;
        let total: u64 = region_class[base..base + EXEC_CLASS_COUNT].iter().sum();
        if total == 0 {
            continue;
        }
        let _ = write!(
            w,
            "[PX] upc-region region={} total={}",
            USER_REGION_NAMES[region], total
        );
        for class in 0..EXEC_CLASS_COUNT {
            let _ = write!(w, " {}={}", EXEC_NAMES[class], region_class[base + class]);
        }
        let _ = write!(w, "\r\n");
        let pbase = region * PHASE_COUNT;
        let _ = write!(
            w,
            "[PX] upc-phase region={} p1={} p2={}\r\n",
            USER_REGION_NAMES[region],
            region_phase[pbase],
            region_phase[pbase + 1]
        );
    }
    // 每核用户 PC 热点 top-3（与 kpc 同法收割）。
    for cpu in 0..MAX_PROCESSORS {
        let mut top_pc = [0usize; 3];
        let mut top_count = [0u64; 3];
        for slot in 0..64 {
            let count = USER_PC[cpu].counts[slot].swap(0, Ordering::Relaxed);
            if count == 0 {
                continue;
            }
            let pc = USER_PC[cpu].pcs[slot].load(Ordering::Relaxed);
            let mut position = 3;
            for index in 0..3 {
                if count > top_count[index] {
                    position = index;
                    break;
                }
            }
            if position < 3 {
                for index in (position + 1..3).rev() {
                    top_count[index] = top_count[index - 1];
                    top_pc[index] = top_pc[index - 1];
                }
                top_count[position] = count;
                top_pc[position] = pc;
            }
        }
        for rank in 0..3 {
            if top_count[rank] != 0 {
                let _ = write!(
                    w,
                    "[PX] upc cpu={} pc={:#x} samples={}\r\n",
                    cpu, top_pc[rank], top_count[rank]
                );
            }
        }
    }
}

/// 收割闭合探针的周期增量。
///
/// 所有新计数器都用 Relaxed RMW，因而与并发 `swap(0)` 不会重复或丢失。
/// UserFault/Futex 等生命周期可跨越 16 秒报告边界，所以单个周期允许
/// begin 与 finish 落在相邻报文；把完整运行的所有周期相加后才做最终闭合。
fn report_closed_probes(w: &mut BufW<'_>) {
    let mut uf = [0u64; USER_FAULT_KIND_COUNT * USER_FAULT_FIELDS];
    let mut uf_term = [0u64; USER_FAULT_TERMINAL_COUNT];
    take_slice_fieldwise(
        &mut uf,
        |cpu| cpu.user_fault.as_slice(),
        USER_FAULT_FIELDS,
        (1 << UF_WAIT_MAX) | (1 << UF_HOLD_MAX),
    );
    take_slice(&mut uf_term, |cpu| cpu.user_fault_terminal.as_slice());
    let mut uf_attempts = 0u64;
    let mut uf_samples = 0u64;
    let mut uf_cold = 0u64;
    for kind in 0..USER_FAULT_KIND_COUNT {
        let base = kind * USER_FAULT_FIELDS;
        let attempts = uf[base + UF_ATTEMPTS];
        let samples = uf[base + UF_SAMPLES];
        if kind == UserFaultKind::FileCold as usize {
            uf_cold = attempts;
        }
        uf_attempts = uf_attempts.wrapping_add(attempts);
        uf_samples = uf_samples.wrapping_add(samples);
        if attempts != 0 {
            let _ = write!(
                w,
                "[PX] uf kind={} n={} sample={} wait={}/{} wh={:?} hold={}/{} hh={:?}\r\n",
                USER_FAULT_KIND_NAMES[kind],
                attempts,
                samples,
                uf[base + UF_WAIT_SUM],
                uf[base + UF_WAIT_MAX],
                &uf[base + UF_WAIT_HIST..base + UF_WAIT_HIST + TICK_BUCKETS],
                uf[base + UF_HOLD_SUM],
                uf[base + UF_HOLD_MAX],
                &uf[base + UF_HOLD_HIST..base + UF_HOLD_HIST + TICK_BUCKETS],
            );
        }
    }
    if uf_attempts != 0 || uf_term.iter().any(|v| *v != 0) {
        let terminal = uf_term[0].wrapping_add(uf_term[1]);
        let _ = write!(
            w,
            "[PX] uf-close attempts={} samples={} cold={} ok={} err={} exit-cold={} terminal={}\r\n",
            uf_attempts, uf_samples, uf_cold, uf_term[0], uf_term[1], uf_term[2], terminal
        );
    }

    const PATH: [&str; UACCESS_PATH_COUNT] = ["locked-ensure", "locked-range"];
    const ACCESS: [&str; UACCESS_ACCESS_COUNT] = ["r", "w"];
    const OUTCOME: [&str; UACCESS_OUTCOME_COUNT] =
        ["ready", "meta-err", "up-ok", "up-err", "wl-ok", "wl-err"];
    const SEGMENT: [&str; UACCESS_SEGMENT_COUNT] =
        ["rwait", "meta", "read-op", "uphold", "wwait", "whold"];
    let mut ua_out = [0u64; UACCESS_OUTCOME_SLOTS];
    let mut ua_direct = [0u64; UACCESS_DIRECT_SLOTS];
    let mut ua_time = [0u64; UACCESS_TIME_SLOTS];
    take_slice(&mut ua_out, |cpu| cpu.uaccess_outcome.as_slice());
    take_slice(&mut ua_direct, |cpu| cpu.uaccess_direct.as_slice());
    take_slice_fieldwise(
        &mut ua_time,
        |cpu| cpu.uaccess_time.as_slice(),
        UACCESS_TIME_FIELDS,
        1 << 2,
    );
    let mut locked_calls = [[0u64; UACCESS_ACCESS_COUNT]; UACCESS_PATH_COUNT];
    for path in 0..UACCESS_PATH_COUNT {
        for access in 0..UACCESS_ACCESS_COUNT {
            let out_base = (path * UACCESS_ACCESS_COUNT + access) * UACCESS_OUTCOME_COUNT;
            let calls: u64 = ua_out[out_base..out_base + UACCESS_OUTCOME_COUNT]
                .iter()
                .sum();
            locked_calls[path][access] = calls;
            if calls == 0 {
                continue;
            }
            let _ = write!(
                w,
                "[PX] ua path={} access={} calls={}",
                PATH[path], ACCESS[access], calls
            );
            for outcome in 0..UACCESS_OUTCOME_COUNT {
                let _ = write!(w, " {}={}", OUTCOME[outcome], ua_out[out_base + outcome]);
            }
            let _ = write!(w, "\r\n");
            for segment in 0..UACCESS_SEGMENT_COUNT {
                let base = ((path * UACCESS_ACCESS_COUNT + access) * UACCESS_SEGMENT_COUNT
                    + segment)
                    * UACCESS_TIME_FIELDS;
                if ua_time[base] != 0 {
                    let _ =
                        write!(
                        w,
                        "[PX] ua-time path={} access={} seg={} n={} sum={} max={} hist={:?}\r\n",
                        PATH[path], ACCESS[access], SEGMENT[segment], ua_time[base],
                        ua_time[base + 1], ua_time[base + 2],
                        &ua_time[base + 3..base + 3 + TICK_BUCKETS]
                    );
                }
            }
        }
    }
    if locked_calls.iter().flatten().any(|calls| *calls != 0)
        || ua_direct.iter().any(|calls| *calls != 0)
    {
        let _ = write!(
            w,
            "[PX] ua-coverage locked-ensure-r={} locked-ensure-w={} locked-range-r={} locked-range-w={} direct-ensure-r={} direct-ensure-w={}\r\n",
            locked_calls[UaccessPath::Ensure as usize][UaccessAccess::Read as usize],
            locked_calls[UaccessPath::Ensure as usize][UaccessAccess::Write as usize],
            locked_calls[UaccessPath::Range as usize][UaccessAccess::Read as usize],
            locked_calls[UaccessPath::Range as usize][UaccessAccess::Write as usize],
            ua_direct[UaccessAccess::Read as usize],
            ua_direct[UaccessAccess::Write as usize],
        );
    }

    const FOP: [&str; FUTEX_LOCK_OP_COUNT] = [
        "wait", "wake", "bitset", "req-same", "req-src", "req-dst", "remove",
    ];
    let mut frel = [0u64; FUTEX_REL_SLOTS];
    let mut ftime = [0u64; FUTEX_TIME_SLOTS];
    let mut fmeta = [0u64; 5 + FutexMigrationOp::Count as usize * FUTEX_TIME_FIELDS];
    take_slice(&mut frel, |cpu| cpu.futex_relation.as_slice());
    take_slice_fieldwise(
        &mut ftime,
        |cpu| cpu.futex_time.as_slice(),
        FUTEX_TIME_FIELDS,
        (1 << 3) | (1 << 12),
    );
    take_slice(&mut fmeta[..5], |cpu| &cpu.futex_meta[..5]);
    take_slice_fieldwise(
        &mut fmeta[5..],
        |cpu| &cpu.futex_meta[5..],
        FUTEX_TIME_FIELDS,
        (1 << 3) | (1 << 12),
    );
    for op in 0..FUTEX_LOCK_OP_COUNT {
        let mut calls_by_shard = [0u64; FUTEX_PROBE_SHARDS];
        let mut total_calls = 0u64;
        let mut samples = 0u64;
        let mut relation = [0u64; FUTEX_REL_COUNT];
        let mut wait_sum = 0u64;
        let mut wait_max = 0u64;
        let mut wait_hist = [0u64; TICK_BUCKETS];
        let mut hold_sum = 0u64;
        let mut hold_max = 0u64;
        let mut hold_hist = [0u64; TICK_BUCKETS];
        for shard in 0..FUTEX_PROBE_SHARDS {
            let axis = op * FUTEX_PROBE_SHARDS + shard;
            let base = axis * FUTEX_TIME_FIELDS;
            calls_by_shard[shard] = ftime[base];
            total_calls = total_calls.wrapping_add(ftime[base]);
            samples = samples.wrapping_add(ftime[base + 1]);
            wait_sum = wait_sum.wrapping_add(ftime[base + 2]);
            wait_max = wait_max.max(ftime[base + 3]);
            hold_sum = hold_sum.wrapping_add(ftime[base + 11]);
            hold_max = hold_max.max(ftime[base + 12]);
            for bucket in 0..TICK_BUCKETS {
                wait_hist[bucket] = wait_hist[bucket].wrapping_add(ftime[base + 4 + bucket]);
                hold_hist[bucket] = hold_hist[bucket].wrapping_add(ftime[base + 13 + bucket]);
            }
            let rb = axis * FUTEX_REL_COUNT;
            for kind in 0..FUTEX_REL_COUNT {
                relation[kind] = relation[kind].wrapping_add(frel[rb + kind]);
            }
        }
        if total_calls != 0 {
            let _ = write!(
                w,
                "[PX] fx op={} calls={:?} total={} sample={} rel[n/s/c/m/t]={:?} wait={}/{} wh={:?} hold={}/{} hh={:?}\r\n",
                FOP[op], calls_by_shard, total_calls, samples, relation,
                wait_sum, wait_max, wait_hist, hold_sum, hold_max, hold_hist
            );
        }
    }
    if fmeta.iter().any(|v| *v != 0) {
        let mut remove_locks = 0u64;
        let mut requeue_locks = 0u64;
        for shard in 0..FUTEX_PROBE_SHARDS {
            remove_locks = remove_locks.wrapping_add(
                ftime[(FutexLockOp::RemoveScan as usize * FUTEX_PROBE_SHARDS + shard)
                    * FUTEX_TIME_FIELDS],
            );
            requeue_locks = requeue_locks
                .wrapping_add(
                    ftime[(FutexLockOp::RequeueSame as usize * FUTEX_PROBE_SHARDS + shard)
                        * FUTEX_TIME_FIELDS],
                )
                .wrapping_add(
                    ftime[(FutexLockOp::RequeueSrc as usize * FUTEX_PROBE_SHARDS + shard)
                        * FUTEX_TIME_FIELDS],
                )
                .wrapping_add(
                    ftime[(FutexLockOp::RequeueDst as usize * FUTEX_PROBE_SHARDS + shard)
                        * FUTEX_TIME_FIELDS],
                );
        }
        let remove_migration = 5;
        let requeue_migration = 5 + FUTEX_TIME_FIELDS;
        let _ = write!(
            w,
            "[PX] fx-close remove={}/{}/{} scan={} requeue={}/{} locks={} migration={}/{}\r\n",
            fmeta[0],
            fmeta[1],
            fmeta[2],
            remove_locks,
            fmeta[3],
            fmeta[4],
            requeue_locks,
            fmeta[remove_migration],
            fmeta[requeue_migration]
        );
        for (name, base) in [("remove", remove_migration), ("requeue", requeue_migration)] {
            if fmeta[base] != 0 {
                let _ = write!(
                    w,
                    "[PX] fx-migration op={} calls={} sample={} wait={}/{} wh={:?} hold={}/{} hh={:?}\r\n",
                    name, fmeta[base], fmeta[base + 1], fmeta[base + 2],
                    fmeta[base + 3], &fmeta[base + 4..base + 4 + TICK_BUCKETS],
                    fmeta[base + 11], fmeta[base + 12],
                    &fmeta[base + 13..base + 13 + TICK_BUCKETS]
                );
            }
        }
    }

    const ORIGIN: [&str; TLB_DRAIN_ORIGIN_COUNT] = ["ipi", "spin", "ack", "page"];
    let mut joint = [0u64; TLB_DRAIN_JOINT_SLOTS];
    let mut state = [0u64; TLB_DRAIN_ORIGIN_COUNT * TLB_MAILBOX_STATE_COUNT];
    let mut action = [0u64; TLB_DRAIN_ORIGIN_COUNT * TLB_MAILBOX_ACTION_COUNT];
    let mut ack = [0u64; TLB_DRAIN_ORIGIN_COUNT];
    take_slice(&mut joint, |cpu| cpu.tlb_drain.as_slice());
    for origin in 0..TLB_DRAIN_ORIGIN_COUNT {
        for mailbox_state in 0..TLB_MAILBOX_STATE_COUNT {
            for mailbox_action in 0..TLB_MAILBOX_ACTION_COUNT {
                for ack_advanced in 0..TLB_MAILBOX_ACK_COUNT {
                    let index = (((origin * TLB_MAILBOX_STATE_COUNT + mailbox_state)
                        * TLB_MAILBOX_ACTION_COUNT
                        + mailbox_action)
                        * TLB_MAILBOX_ACK_COUNT)
                        + ack_advanced;
                    let count = joint[index];
                    state[origin * TLB_MAILBOX_STATE_COUNT + mailbox_state] =
                        state[origin * TLB_MAILBOX_STATE_COUNT + mailbox_state].wrapping_add(count);
                    action[origin * TLB_MAILBOX_ACTION_COUNT + mailbox_action] = action
                        [origin * TLB_MAILBOX_ACTION_COUNT + mailbox_action]
                        .wrapping_add(count);
                    if ack_advanced != 0 {
                        ack[origin] = ack[origin].wrapping_add(count);
                    }
                }
            }
        }
    }
    let calls: u64 = joint.iter().copied().sum();
    let state_calls: u64 = state.iter().copied().sum();
    let action_calls: u64 = action.iter().copied().sum();
    if calls != 0 {
        for origin in 0..TLB_DRAIN_ORIGIN_COUNT {
            let state_base = origin * TLB_MAILBOX_STATE_COUNT;
            let action_base = origin * TLB_MAILBOX_ACTION_COUNT;
            let _ = write!(
                w,
                "[PX] td origin={} state={:?} action={:?} ack={}\r\n",
                ORIGIN[origin],
                &state[state_base..state_base + TLB_MAILBOX_STATE_COUNT],
                &action[action_base..action_base + TLB_MAILBOX_ACTION_COUNT],
                ack[origin]
            );
        }
        let _ = write!(
            w,
            "[PX] td-close calls={} state-calls={} action-calls={}\r\n",
            calls, state_calls, action_calls
        );
    }
}

/// focused-v6 分区输出。每行都以 `[PX] <section>` 开头方便脚本 grep，
/// 全零的分区整行省略，站点/直方图压在同一行里，避免刷爆串口。
fn report_focused_probes(w: &mut BufW<'_>, dt: usize) {
    report_closed_probes(w);
    // 内存去向排在最前：它是超额订阅决策的红线依据，缓冲写满也不能被截掉。
    report_mem(w);
    // 归一化分母永远打印（哪怕全零），后续分析脚本可以无条件按行对齐。
    report_norm(w, dt);

    // 本轮主攻方向 (b2 阻塞) 排在最前：缓冲被后面的旧分区写满也不会截掉它。
    report_blocking(w);
    // 探针①（用户 PC 归账）：本轮头号盲区，紧随主攻方向。
    report_user_pc(w);
    // (b1) 只剩一行空闲率，紧随其后做回归监测。
    report_idle_share(w);

    // 写回局部性：**精简版**——平均 run 长度 + leftover，直方图与
    // anchor/cand/locks 四个计数已随问题答完（9.26 块/请求、leftover=0）删除。
    // `avg_runlen_x100` 是 submitted/runs ×100：926 即 9.26 块/请求。
    let wb_runs = take_counter(Counter::WbRunsFormed);
    let wb_submitted = take_counter(Counter::WbBlocksSubmitted);
    let wb_leftover = take_counter(Counter::WbLeftover);
    if wb_runs | wb_submitted | wb_leftover != 0 {
        let _ = write!(
            w,
            "[PX] wb runs={} submitted={} leftover={} avg_runlen_x100={}\r\n",
            wb_runs,
            wb_submitted,
            wb_leftover,
            avg_x100(wb_submitted, wb_runs)
        );
    }

    // 块层。
    let blk_qfull = take_counter(Counter::BlkQueueFull);
    let blk_flush = take_counter(Counter::BlkDirectFlush);
    let blk_flush_ticks = take_counter(Counter::BlkDirectFlushTicks);
    let blk_read_wait = take_counter(Counter::BlkFgReadWaitTicks);
    let mut blk_hist = [0u64; BLK_BYTES_BUCKETS];
    take_slice(&mut blk_hist, |cpu| cpu.blk_inflight_hist.as_slice());
    if blk_qfull | blk_flush | blk_flush_ticks | blk_read_wait != 0
        || blk_hist.iter().any(|value| *value != 0)
    {
        let _ = write!(
            w,
            "[PX] blk qfull={} direct_flush={} direct_flush_ticks={} fg_read_wait_ticks={} inflight_bytes={:?}\r\n",
            blk_qfull, blk_flush, blk_flush_ticks, blk_read_wait, blk_hist
        );
    }

    // TLB 成因。
    let mut tlb_cause = [0u64; TLB_CAUSE_COUNT * TLB_CAUSE_FIELDS];
    take_slice(&mut tlb_cause, |cpu| cpu.tlb_cause.as_slice());
    for cause in 0..TLB_CAUSE_COUNT {
        let base = cause * TLB_CAUSE_FIELDS;
        if tlb_cause[base] == 0 {
            continue;
        }
        let _ = write!(
            w,
            "[PX] tlb-cause cause={} batches={} pages={} targets={} remote={}\r\n",
            TLB_CAUSE_NAMES[cause],
            tlb_cause[base],
            tlb_cause[base + 1],
            tlb_cause[base + 2],
            tlb_cause[base + 3]
        );
    }
    let tlb_wait = take_counter(Counter::TlbWaitTicks);
    if tlb_wait != 0 {
        let _ = write!(w, "[PX] tlb-wait ticks={}\r\n", tlb_wait);
    }

    // 探针③：装叶是否发 sfence（invalid→valid 装叶不刷 = sfence-lazy 已在 baseline）。
    // 调用点需加在 mm 缺页装叶处；未接线前恒 0、整行省略。
    let install_total = FAULT_INSTALL_TOTAL.swap(0, Ordering::Relaxed);
    let install_sfence = FAULT_INSTALL_SFENCE.swap(0, Ordering::Relaxed);
    if install_total != 0 {
        let _ = write!(
            w,
            "[PX] tlb-install total={} sfence={}\r\n",
            install_total, install_sfence
        );
    }

    // 探针④：缺页空间聚簇度（fault-around 机会）。判读见 record_fault_cluster：
    // prev≫next ⇒ 前向顺序扫描、预装收益大；两者皆低 ⇒ 孤立缺页、预装白费。
    let cluster_total = FAULT_CLUSTER_TOTAL.swap(0, Ordering::Relaxed);
    let cluster_next = FAULT_CLUSTER_NEXT_RESIDENT.swap(0, Ordering::Relaxed);
    let cluster_prev = FAULT_CLUSTER_PREV_RESIDENT.swap(0, Ordering::Relaxed);
    if cluster_total != 0 {
        let _ = write!(
            w,
            "[PX] fault-cluster total={} next_resident={} prev_resident={}\r\n",
            cluster_total, cluster_next, cluster_prev
        );
    }

    // ★[恢复] 内核堆持仓（704MiB 静态、耗尽即 panic 无 killer）。set_gauge 已被掏空为空壳，
    //   改用 heap_allocator 现成的 `heap_stats()`（其注释自述"周期探针用"）直读活数据。
    //   这是超额订阅放行判据"heap actual<600MiB"的唯一可见来源；-j12 下必须盯 actual 峰值。
    {
        let (heap_user, heap_actual, heap_total) = crate::mm::allocator::heap_stats();
        let _ = write!(
            w,
            "[PX] heap user={}({}M) actual={}({}M) total={}M\r\n",
            heap_user,
            heap_user >> 20,
            heap_actual,
            heap_actual >> 20,
            heap_total >> 20
        );
    }

    // [删] A. VM 锁站点表：已答完（wait/hold = 2.6%，锁不争用）。
    // [删] B. TLB 粒度 page_local/asid_full：已答完（asid_full 占 0.19%）。
    // [删] C. 块层读优先 jumped/blocked_by_write/wait 直方图：已答完（全 0，no-op）；
    //         读阻塞改由 `[PX] blocked reason=io` 覆盖。

    // spawn 三分。
    let pipe2 = take_counter(Counter::SysPipe2);
    let pipe2_ticks = take_counter(Counter::SysPipe2Ticks);
    let clone = take_counter(Counter::SysClone);
    let clone_ticks = take_counter(Counter::SysCloneTicks);
    let clone3 = take_counter(Counter::SysClone3);
    let clone3_ticks = take_counter(Counter::SysClone3Ticks);
    let ring_bytes = take_counter(Counter::RingAllocBytes);
    let ring_zero_ticks = take_counter(Counter::RingZeroTicks);
    let heap_lock_wait = take_counter(Counter::HeapLockWaitTicks);
    if pipe2
        | pipe2_ticks
        | clone
        | clone_ticks
        | clone3
        | clone3_ticks
        | ring_bytes
        | ring_zero_ticks
        | heap_lock_wait
        != 0
    {
        let _ = write!(
            w,
            "[PX] spawn pipe2={}/{} clone={}/{} clone3={}/{} ring_bytes={} ring_zero_ticks={} heap_lock_wait_ticks={}\r\n",
            pipe2,
            pipe2_ticks,
            clone,
            clone_ticks,
            clone3,
            clone3_ticks,
            ring_bytes,
            ring_zero_ticks,
            heap_lock_wait
        );
    }

    // 分配器：只留三个便宜的回归监测计数（尺寸类直方图已删，弹夹命中 96.3%
    // 这个问题本轮已答完）。
    let mag_hit = take_counter(Counter::AllocMagazineHit);
    let mag_miss = take_counter(Counter::AllocMagazineMiss);
    let buddy_fallback = take_counter(Counter::AllocBuddyFallback);
    if mag_hit | mag_miss | buddy_fallback != 0 {
        let _ = write!(
            w,
            "[PX] alloc mag_hit={} mag_miss={} buddy_fallback={}\r\n",
            mag_hit, mag_miss, buddy_fallback
        );
    }

    // 自旋点普查：整张表压成一行 `s<号>/<名字>=进入次数/总tick`。
    //
    // **名字是本轮加的，且是刻意的**：光看 `s3=841/...` 没人能发现那 841 不是自旋
    // 而是 runq 采样借位；打成 `s3/free3=841/...` 则一眼就是错的。同理，
    // `s15/CLAMP_OVERFLOW` 非零 = 有人传了未分配的站点号。
    let mut spin = [0u64; SPIN_SITES * SPIN_FIELDS];
    take_slice(&mut spin, |cpu| cpu.spin.as_slice());
    if spin.iter().any(|value| *value != 0) {
        let _ = write!(w, "[PX] spin");
        for site in 0..SPIN_SITES {
            let base = site * SPIN_FIELDS;
            if spin[base] == 0 && spin[base + 1] == 0 {
                continue;
            }
            let _ = write!(
                w,
                " s{}/{}={}/{}",
                site,
                SPIN_SITE_NAMES[site],
                spin[base],
                spin[base + 1]
            );
        }
        let _ = write!(w, "\r\n");
    }

    report_syscall_ticks(w);

    // 发散·其它。
    let resched_idle = take_counter(Counter::ReschedIpiNoWork);
    let exec_segments = take_counter(Counter::ExecSegments);
    let exec_mmaps = take_counter(Counter::ExecMmaps);
    let futex_spurious = take_counter(Counter::FutexSpurious);
    let futex_requeue = take_counter(Counter::FutexRequeue);
    let ra_hit = take_counter(Counter::ReadAheadHit);
    let ra_miss = take_counter(Counter::ReadAheadMiss);
    let vm_arc_clone = take_counter(Counter::VmSpaceArcClone);
    if resched_idle
        | exec_segments
        | exec_mmaps
        | futex_spurious
        | futex_requeue
        | ra_hit
        | ra_miss
        | vm_arc_clone
        != 0
    {
        let _ = write!(
            w,
            "[PX] misc resched_ipi_nowork={} exec_segments={} exec_mmaps={} futex_spurious={} futex_requeue={} ra_hit={} ra_miss={} vm_arc_clone={}\r\n",
            resched_idle,
            exec_segments,
            exec_mmaps,
            futex_spurious,
            futex_requeue,
            ra_hit,
            ra_miss,
            vm_arc_clone
        );
    }
}

/// syscall 按**总 tick 降序**取前 [`SYSCALL_TOP`] 名，压成一行输出：
/// `nr<号>=<次数>/<总tick>`。收割固定 512 槽，与热路径无交互。
fn report_syscall_ticks(w: &mut BufW<'_>) {
    let mut top_nr = [0usize; SYSCALL_TOP];
    let mut top_calls = [0u64; SYSCALL_TOP];
    let mut top_ticks = [0u64; SYSCALL_TOP];
    let mut any = false;
    for nr in 0..SYSCALL_NR_SLOTS {
        let mut calls = 0u64;
        let mut elapsed = 0u64;
        for cpu in 0..MAX_PROCESSORS {
            calls = calls.wrapping_add(SYSCALL_TICKS[cpu].calls[nr].swap(0, Ordering::Relaxed));
            elapsed = elapsed.wrapping_add(SYSCALL_TICKS[cpu].ticks[nr].swap(0, Ordering::Relaxed));
        }
        if calls == 0 && elapsed == 0 {
            continue;
        }
        any = true;
        let mut position = SYSCALL_TOP;
        for index in 0..SYSCALL_TOP {
            if elapsed > top_ticks[index] {
                position = index;
                break;
            }
        }
        if position < SYSCALL_TOP {
            for index in (position + 1..SYSCALL_TOP).rev() {
                top_nr[index] = top_nr[index - 1];
                top_calls[index] = top_calls[index - 1];
                top_ticks[index] = top_ticks[index - 1];
            }
            top_nr[position] = nr;
            top_calls[position] = calls;
            top_ticks[position] = elapsed;
        }
    }
    if !any {
        return;
    }
    let _ = write!(w, "[PX] syscall-top");
    for index in 0..SYSCALL_TOP {
        if top_calls[index] == 0 && top_ticks[index] == 0 {
            continue;
        }
        let _ = write!(
            w,
            " nr{}={}/{}",
            top_nr[index], top_calls[index], top_ticks[index]
        );
    }
    let _ = write!(w, "\r\n");
}

fn report_snapshot(emit: bool) {
    let seq = REPORT_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let now = ticks();
    let previous = LAST_REPORT_TICKS.swap(now, Ordering::Relaxed);
    let dt = if previous == 0 {
        0
    } else {
        now.wrapping_sub(previous)
    };
    let mut buf = [0u8; 32768];
    let mut w = BufW {
        buf: &mut buf,
        pos: 0,
        truncated: false,
    };
    let _ = write!(
        w,
        "[PX seq={}] schema=focused-v6 dt_ticks={} tick_hz={}\r\n",
        seq,
        dt,
        Timer::get_timer_freq()
    );
    // 本轮新增探针排在最前，保证即使缓冲被后面的旧分区写满也不会被截掉。
    report_focused_probes(&mut w, dt);

    for class in 0..EXEC_CLASS_COUNT {
        let mut user = 0u64;
        let mut kernel = 0u64;
        for cpu in 0..MAX_PROCESSORS {
            user = user.wrapping_add(ACTIVE_SAMPLES[cpu].user[class].swap(0, Ordering::Relaxed));
            kernel =
                kernel.wrapping_add(ACTIVE_SAMPLES[cpu].kernel[class].swap(0, Ordering::Relaxed));
        }
        if user != 0 || kernel != 0 {
            let _ = write!(
                w,
                "[PX] active class={} user_samples={} kernel_samples={}\r\n",
                EXEC_NAMES[class], user, kernel
            );
        }
    }

    for cpu in 0..MAX_PROCESSORS {
        let mut top_pc = [0usize; 3];
        let mut top_count = [0u64; 3];
        for slot in 0..64 {
            let count = KERNEL_PC[cpu].counts[slot].swap(0, Ordering::Relaxed);
            if count == 0 {
                continue;
            }
            let pc = KERNEL_PC[cpu].pcs[slot].load(Ordering::Relaxed);
            let mut position = 3;
            for index in 0..3 {
                if count > top_count[index] {
                    position = index;
                    break;
                }
            }
            if position < 3 {
                for index in (position + 1..3).rev() {
                    top_count[index] = top_count[index - 1];
                    top_pc[index] = top_pc[index - 1];
                }
                top_count[position] = count;
                top_pc[position] = pc;
            }
        }
        for rank in 0..3 {
            if top_count[rank] != 0 {
                let _ = write!(
                    w,
                    "[PX] kpc cpu={} pc={:#x} samples={}\r\n",
                    cpu, top_pc[rank], top_count[rank]
                );
            }
        }
    }
    let mut tlb_hist = [0u64; 6];
    for cpu in 0..MAX_PROCESSORS {
        for bucket in 0..6 {
            tlb_hist[bucket] = tlb_hist[bucket]
                .wrapping_add(TLB_BATCH_SIZE[cpu].hist[bucket].swap(0, Ordering::Relaxed));
        }
    }
    if tlb_hist.iter().any(|value| *value != 0) {
        let _ = write!(w, "[PX] tlb-batch hist={:?}\r\n", tlb_hist);
    }

    for class in 0..EXEC_CLASS_COUNT {
        let done = EXEC_DONE[class].swap(0, Ordering::Relaxed);
        let wall = EXEC_WALL_TICKS[class].swap(0, Ordering::Relaxed);
        let user = EXEC_USER_NS[class].swap(0, Ordering::Relaxed);
        let kernel = EXEC_KERNEL_NS[class].swap(0, Ordering::Relaxed);
        if done != 0 || wall != 0 || user != 0 || kernel != 0 {
            let _ = write!(
                w,
                "[PX] exec class={} done={} wall_ticks={} user_ns={} kernel_ns={}\r\n",
                EXEC_NAMES[class], done, wall, user, kernel
            );
        }
        for reason in 1..WAIT_REASON_COUNT {
            let slot = class * WAIT_REASON_COUNT + reason;
            let count = EXEC_WAIT_COUNT[slot].swap(0, Ordering::Relaxed);
            let blocked = EXEC_BLOCKED_TICKS[slot].swap(0, Ordering::Relaxed);
            let ready = EXEC_READY_TICKS[slot].swap(0, Ordering::Relaxed);
            if count != 0 || blocked != 0 || ready != 0 {
                let _ = write!(
                    w,
                    "[PX] wait class={} reason={} count={} blocked_ticks={} ready_ticks={}\r\n",
                    EXEC_NAMES[class], WAIT_NAMES[reason], count, blocked, ready
                );
            }
        }
    }

    for op in 0..VM_OP_COUNT {
        let count = VM_SAMPLE_COUNT[op].swap(0, Ordering::Relaxed);
        let wait = VM_WAIT_TICKS[op].swap(0, Ordering::Relaxed);
        let hold = VM_HOLD_TICKS[op].swap(0, Ordering::Relaxed);
        if count != 0 || wait != 0 || hold != 0 {
            let _ = write!(
                w,
                "[PX] vm op={} sample={} wait_ticks={} hold_ticks={}\r\n",
                VM_NAMES[op], count, wait, hold
            );
        }
    }

    for profile in 0..BLOCK_PROFILE_COUNT {
        let count = BLOCK_SAMPLE_COUNT[profile].swap(0, Ordering::Relaxed);
        let queue = BLOCK_QUEUE_TICKS[profile].swap(0, Ordering::Relaxed);
        let device = BLOCK_DEVICE_TICKS[profile].swap(0, Ordering::Relaxed);
        let total = BLOCK_TOTAL_TICKS[profile].swap(0, Ordering::Relaxed);
        if count != 0 || queue != 0 || device != 0 || total != 0 {
            let _ = write!(
                w,
                "[PX] block profile={} sample={} queue_ticks={} device_ticks={} total_ticks={}\r\n",
                BLOCK_NAMES[profile], count, queue, device, total
            );
        }
        for class in 0..EXEC_CLASS_COUNT {
            let slot = profile * EXEC_CLASS_COUNT + class;
            let class_count = BLOCK_CLASS_COUNT[slot].swap(0, Ordering::Relaxed);
            let class_ticks = BLOCK_CLASS_TICKS[slot].swap(0, Ordering::Relaxed);
            if class_count != 0 || class_ticks != 0 {
                let _ = write!(
                    w,
                    "[PX] block-class profile={} class={} sample={} total_ticks={}\r\n",
                    BLOCK_NAMES[profile], EXEC_NAMES[class], class_count, class_ticks
                );
            }
        }
    }

    let sync_count = PAGE_SYNC_WAIT_COUNT.swap(0, Ordering::Relaxed);
    let sync_ticks = PAGE_SYNC_WAIT_TICKS.swap(0, Ordering::Relaxed);
    let async_count = PAGE_ASYNC_WAIT_COUNT.swap(0, Ordering::Relaxed);
    let async_ticks = PAGE_ASYNC_WAIT_TICKS.swap(0, Ordering::Relaxed);
    if sync_count != 0 || sync_ticks != 0 || async_count != 0 || async_ticks != 0 {
        let _ = write!(
            w,
            "[PX] page-wait sync_count={} sync_ticks={} async_count={} async_ticks={}\r\n",
            sync_count, sync_ticks, async_count, async_ticks
        );
    }

    for family in 0..SYSCALL_FAMILY_COUNT {
        for class in 0..EXEC_CLASS_COUNT {
            let slot = family * EXEC_CLASS_COUNT + class;
            let count = SYSCALL_SAMPLE_COUNT[slot].swap(0, Ordering::Relaxed);
            let kernel = SYSCALL_KERNEL_NS[slot].swap(0, Ordering::Relaxed);
            let wall = SYSCALL_WALL_TICKS[slot].swap(0, Ordering::Relaxed);
            let max = SYSCALL_KERNEL_MAX_NS[slot].swap(0, Ordering::Relaxed);
            if count != 0 {
                let _ = write!(
                    w,
                    "[PX] syscall family={} class={} sample={} kernel_ns={} wall_ticks={} max_kernel_ns={}\r\n",
                    SYSCALL_NAMES[family], EXEC_NAMES[class], count, kernel, wall, max
                );
            }
        }
    }

    for kind in 0..FAULT_KIND_COUNT {
        for class in 0..EXEC_CLASS_COUNT {
            let slot = kind * EXEC_CLASS_COUNT + class;
            let count = FAULT_SAMPLE_COUNT[slot].swap(0, Ordering::Relaxed);
            let elapsed = FAULT_TICKS[slot].swap(0, Ordering::Relaxed);
            if count != 0 {
                let _ = write!(
                    w,
                    "[PX] fault kind={} class={} sample={} ticks={}\r\n",
                    FAULT_NAMES[kind], EXEC_NAMES[class], count, elapsed
                );
            }
        }
    }

    for profile in 0..BLOCK_PROFILE_COUNT {
        let mut depth = [0u64; QUEUE_DEPTH_BUCKETS];
        let mut ahead = [0u64; QUEUE_DEPTH_BUCKETS];
        let base = profile * QUEUE_DEPTH_BUCKETS;
        for bucket in 0..QUEUE_DEPTH_BUCKETS {
            depth[bucket] = BLOCK_ENQUEUE_DEPTH[base + bucket].swap(0, Ordering::Relaxed);
            ahead[bucket] = BLOCK_BG_AHEAD[base + bucket].swap(0, Ordering::Relaxed);
        }
        if depth.iter().any(|value| *value != 0) || ahead.iter().any(|value| *value != 0) {
            let _ = write!(
                w,
                "[PX] block-depth profile={} pending={:?} bg-ahead={:?}\r\n",
                BLOCK_NAMES[profile], depth, ahead
            );
        }
    }
    let pending_max = BLOCK_PENDING_MAX_FOCUSED.swap(0, Ordering::Relaxed);
    let mut inflight = [0u64; 9];
    for index in 0..9 {
        inflight[index] = BLOCK_INFLIGHT_HIST[index].swap(0, Ordering::Relaxed);
    }
    if pending_max != 0 || inflight.iter().any(|value| *value != 0) {
        let _ = write!(
            w,
            "[PX] block-shape pending_max={} inflight={:?}\r\n",
            pending_max, inflight
        );
    }

    let mprotect_count = MPROTECT_SAMPLE_COUNT.swap(0, Ordering::Relaxed);
    if mprotect_count != 0 {
        let _ = write!(
            w,
            "[PX] mprotect sample={} walk={} flush={} dirty={} coalesce={} regions={} resident={}\r\n",
            mprotect_count,
            MPROTECT_WALK_TICKS.swap(0, Ordering::Relaxed),
            MPROTECT_FLUSH_TICKS.swap(0, Ordering::Relaxed),
            MPROTECT_DIRTY_TICKS.swap(0, Ordering::Relaxed),
            MPROTECT_COALESCE_TICKS.swap(0, Ordering::Relaxed),
            MPROTECT_REGIONS.swap(0, Ordering::Relaxed),
            MPROTECT_RESIDENT.swap(0, Ordering::Relaxed)
        );
    }

    if !emit {
        return;
    }
    let was_truncated = w.truncated;
    let len = w.pos;
    hal::console::console_emit_direct(&buf[..len]);
    // 主缓冲一旦写满，任何写入其中的截断标记都会一起消失。结束行必须
    // 绕过 BufW 独立直写；截断时先补换行，避免半截正文吞掉标记前缀。
    if was_truncated {
        hal::console::console_emit_direct(b"\r\n[PX] report-end truncated=1\r\n");
    } else {
        hal::console::console_emit_direct(b"[PX] report-end truncated=0\r\n");
    }
}
