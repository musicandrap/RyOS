//! [6.2] per-core 飞行记录仪 —— 超越 backtrace 的跨核因果时间线
//!
//! 前因（之前实现）：内核出错只有 panic 的 backtrace（`hal::util::backtrace`）。对 SMP 内核，
//!   真正的 bug 是【并发交错】（如同步击落/帧复用竞争、block cache TOCTOU、stale-TLB-after-free），
//!   单核 backtrace 只给"一个核的一根栈"——看不到"出事前别的核在干什么"，对并发 bug 几乎无用。
//! 为什么优化：给每核一个无锁 ring buffer，常驻记录最近事件（IPI/调度/缺页/锁/TLB…），任何
//!   故障时连同 backtrace 一起 dump → 提供【跨核时间线（因果）】，严格比单核栈更真。
//! 后果（现在实现）：per-core 原子提交 ring + 原子 head；故障 dump 可与其余核记录并发，
//! 不会形成 Rust data race，也不会把覆盖中的半条记录误当成有效事件。
//!
//! ★ 本轮两处修复：
//!   1. **弱内存发布顺序（RVWMO/U74 板上才咬人）**：原先"先 fetch_add head 再写槽"且全 Relaxed，
//!      跨核 dump 可读到"已发布但未写"的撕裂事件。现：payload 先写 → Release fence → 最后写 `seq`
//!      作为"有效"标记（类比 pstore magic-last）；dump 端先 Acquire fence 再读，`seq!=0` ⇒ payload 完整。
//!   2. **收进 `diag` feature（默认关）**：record/dump 在 feature 关时编译为空 no-op，
//!      → 性能/竞赛/上板构建【零开销】，且消除每次调度/syscall 都 RMW 的【全局竞争 SEQ】（最大单点损耗）。
//!      调试时 `make ... DIAG=1` 开启即得跨核时间线。EvKind 始终可用，故各埋点调用处无需 cfg。

/// 事件类型（埋点种类）。始终定义（各埋点调用处引用其变体，与 diag feature 无关）。
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EvKind {
    Other,
    SyscallEnter,
    SyscallExit,
    SchedIn,
    SchedOut,
    IpiSend,
    IpiRecv,
    PageFault,
    TlbFlush,
    FrameDefer,
    // ★[彻底广撒网·线程生命周期] LA 崩溃指向线程/TLS,记录线程创建(a=新tid,b=tls/tp)、
    //   退出(a=tid,b=code)、exec(a=tid)、致命信号(a=目标tid,b=signo)、未修复缺页(a=addr,b=tp)。
    ThreadNew,
    ThreadExit,
    Exec,
    FatalSig,
    UserFault,
    CloneRet,
    PtDefer,
    AffinityReject,
    VmActivate,
    CowSnapshotBegin,
    CowProtect,
    CowSnapshotEnd,
    CowFaultBegin,
    CowCopy,
    CowFaultEnd,
    PteDirty,
    PteChange,
    TlbSyncBegin,
    TlbSyncSubmit,
    TlbSyncDrain,
    TlbSyncAck,
    TlbSyncEnd,
    VmMap,
    VmUnmap,
    FrameAlloc,
    FrameReclaim,
    LockStall,
    SignalDeliver,
    FsPageDirty,
    FsWriteback,
    TrapRaw,
    TrapInsn,
    UaccessBegin,
    UaccessEnd,
    InvariantFail,
}

#[cfg(feature = "diag")]
mod imp {
    use super::EvKind;
    use core::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
    use hal::board::MAX_PROCESSORS;
    use hal::instruction::{Instruction, InstructionHal};

    impl EvKind {
        fn name(self) -> &'static str {
            match self {
                EvKind::Other => "other",
                EvKind::SyscallEnter => "sys_in ",
                EvKind::SyscallExit => "sys_out",
                EvKind::SchedIn => "sched_in ",
                EvKind::SchedOut => "sched_out",
                EvKind::IpiSend => "ipi_send",
                EvKind::IpiRecv => "ipi_recv",
                EvKind::PageFault => "pgfault",
                EvKind::TlbFlush => "tlbflush",
                EvKind::FrameDefer => "frm_defer",
                EvKind::ThreadNew => "thr_new",
                EvKind::ThreadExit => "thr_exit",
                EvKind::Exec => "exec",
                EvKind::FatalSig => "fatalsig",
                EvKind::UserFault => "userfault",
                EvKind::CloneRet => "clone_ret",
                EvKind::PtDefer => "pt_defer",
                EvKind::AffinityReject => "aff_rej",
                EvKind::VmActivate => "vm_active",
                EvKind::CowSnapshotBegin => "cow_begin",
                EvKind::CowProtect => "cow_ro",
                EvKind::CowSnapshotEnd => "cow_end",
                EvKind::CowFaultBegin => "cow_fault",
                EvKind::CowCopy => "cow_copy",
                EvKind::CowFaultEnd => "cow_done",
                EvKind::PteDirty => "pte_dirty",
                EvKind::PteChange => "pte_change",
                EvKind::TlbSyncBegin => "tlb_begin",
                EvKind::TlbSyncSubmit => "tlb_send",
                EvKind::TlbSyncDrain => "tlb_drain",
                EvKind::TlbSyncAck => "tlb_ack",
                EvKind::TlbSyncEnd => "tlb_end",
                EvKind::VmMap => "vm_map",
                EvKind::VmUnmap => "vm_unmap",
                EvKind::FrameAlloc => "frm_alloc",
                EvKind::FrameReclaim => "frm_recl",
                EvKind::LockStall => "lock_stall",
                EvKind::SignalDeliver => "sig_deliv",
                EvKind::FsPageDirty => "fs_dirty",
                EvKind::FsWriteback => "fs_write",
                EvKind::TrapRaw => "trap_raw",
                EvKind::TrapInsn => "trap_insn",
                EvKind::UaccessBegin => "uacc_begin",
                EvKind::UaccessEnd => "uacc_end",
                EvKind::InvariantFail => "invar_fail",
            }
        }
    }

    /// 每个槽使用 seq=0 → payload → seq=编号 的原子提交协议。
    /// dump 前后各读一次 seq，只有相同且非零才接受该快照。
    pub struct Event {
        pub seq: AtomicU64,
        pub kind: AtomicU8,
        pub a: AtomicU64,
        pub b: AtomicU64,
        pub c: AtomicU64,
        pub d: AtomicU64,
    }

    impl Event {
        const fn empty() -> Self {
            Self {
                seq: AtomicU64::new(0),
                kind: AtomicU8::new(EvKind::Other as u8),
                a: AtomicU64::new(0),
                b: AtomicU64::new(0),
                c: AtomicU64::new(0),
                d: AtomicU64::new(0),
            }
        }
    }

    /// 诊断构建每核保留较长历史，覆盖一次完整 fork/COW/击落链。
    /// 1024×48B×8核约384KiB，只存在于 diag 构建。
    const RING: usize = 1024;

    struct PerCpuRing {
        buf: [Event; RING],
        /// 下一写入位置（仅本核 fetch_add 预留槽，原子保证对同核中断重入也不丢索引）
        head: AtomicUsize,
    }

    impl PerCpuRing {
        const fn new() -> Self {
            Self {
                buf: [const { Event::empty() }; RING],
                head: AtomicUsize::new(0),
            }
        }
    }

    static RINGS: [PerCpuRing; MAX_PROCESSORS] = [const { PerCpuRing::new() }; MAX_PROCESSORS];
    /// fatal 路径先冻结，阻止其余核继续覆盖故障发生前的历史。
    static FROZEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    /// 记录一条事件。任意上下文（含中断）可调。
    #[inline]
    pub fn record(kind: EvKind, a: u64, b: u64) {
        record4(kind, a, b, 0, 0);
    }

    /// 记录带四个机器字载荷的事件，用于把 task/mm/vpn/PTE 或 generation/target/ack
    /// 放在同一条记录中，避免跨事件关联时被热点覆盖。
    #[inline]
    pub fn record4(kind: EvKind, a: u64, b: u64, c: u64, d: u64) {
        if FROZEN.load(Ordering::Acquire) {
            return;
        }
        let cpu = Instruction::get_tp();
        if cpu >= MAX_PROCESSORS {
            return;
        }
        let ring = &RINGS[cpu];
        // fetch_add 原子预留本核槽（对同核中断重入也不丢索引）
        let ticket = ring.head.fetch_add(1, Ordering::Relaxed);
        let seq = ticket.wrapping_add(1) as u64;
        let i = ticket & (RING - 1);
        let slot = &ring.buf[i];
        // 先撤销旧提交，避免环绕覆盖时 reader 把旧 seq 与新 payload 拼成伪事件。
        // AcqRel swap 的 Acquire 半边阻止后续 payload store 越过“失效旧 seq”；
        // 否则弱序架构上 reader 可能两次看到旧 seq，却夹到新 payload。
        slot.seq.swap(0, Ordering::AcqRel);
        slot.kind.store(kind as u8, Ordering::Relaxed);
        slot.a.store(a, Ordering::Relaxed);
        slot.b.store(b, Ordering::Relaxed);
        slot.c.store(c, Ordering::Relaxed);
        slot.d.store(d, Ordering::Relaxed);
        slot.seq.store(seq, Ordering::Release);
    }

    #[inline]
    pub fn freeze() {
        FROZEN.store(true, Ordering::Release);
    }

    pub fn freeze_and_dump() {
        freeze();
        dump();
    }

    /// dump 所有核最近事件（当前仅由 heartbeat 的疑似死锁路径调用；panic 路径未接入）。
    pub fn dump() {
        hal::println!(
            "==== flight recorder (per-core recent events; correlate by generation/op id) ===="
        );
        for cpu in 0..MAX_PROCESSORS {
            let ring = &RINGS[cpu];
            let head = ring.head.load(Ordering::Acquire);
            if head == 0 {
                continue;
            }
            let count = core::cmp::min(head, RING);
            let start = head - count;
            hal::println!("-- cpu {} (last {} events) --", cpu, count);
            for k in 0..count {
                let idx = (start + k) & (RING - 1);
                let e = &ring.buf[idx];
                let seq1 = e.seq.load(Ordering::Acquire);
                let expected = start.wrapping_add(k).wrapping_add(1) as u64;
                if seq1 == 0 || seq1 != expected {
                    continue;
                }
                let kind = e.kind.load(Ordering::Relaxed);
                let a = e.a.load(Ordering::Relaxed);
                let b = e.b.load(Ordering::Relaxed);
                let c = e.c.load(Ordering::Relaxed);
                let d = e.d.load(Ordering::Relaxed);
                let seq2 = e.seq.load(Ordering::Acquire);
                if seq1 != seq2 || seq2 == 0 || kind > EvKind::InvariantFail as u8 {
                    continue;
                }
                // kind 只由 record 从有效 EvKind 写入，并在上面完成范围检查。
                let kind: EvKind = unsafe { core::mem::transmute(kind) };
                hal::println!(
                    "  seq={} cpu={} {} a={:#x} b={:#x} c={:#x} d={:#x}",
                    seq2,
                    cpu,
                    kind.name(),
                    a,
                    b,
                    c,
                    d
                );
            }
        }
        hal::println!("==== end flight recorder ====");
    }
}

// ── diag feature ON：转发到真实实现 ──
#[cfg(feature = "diag")]
#[inline]
pub fn record(kind: EvKind, a: u64, b: u64) {
    imp::record(kind, a, b)
}
#[cfg(feature = "diag")]
#[inline]
pub fn record4(kind: EvKind, a: u64, b: u64, c: u64, d: u64) {
    imp::record4(kind, a, b, c, d)
}
#[cfg(feature = "diag")]
pub fn dump() {
    imp::dump()
}
#[cfg(feature = "diag")]
#[inline]
pub fn freeze() {
    imp::freeze()
}
#[cfg(feature = "diag")]
pub fn freeze_and_dump() {
    imp::freeze_and_dump()
}

// ── diag feature OFF（默认/上板/竞赛）：编译为空，零开销、零全局竞争 ──
#[cfg(not(feature = "diag"))]
#[inline(always)]
pub fn record(_kind: EvKind, _a: u64, _b: u64) {}
#[cfg(not(feature = "diag"))]
#[inline(always)]
pub fn record4(_kind: EvKind, _a: u64, _b: u64, _c: u64, _d: u64) {}
#[cfg(not(feature = "diag"))]
#[inline(always)]
pub fn dump() {}
#[cfg(not(feature = "diag"))]
#[inline(always)]
pub fn freeze() {}
#[cfg(not(feature = "diag"))]
#[inline(always)]
pub fn freeze_and_dump() {}
