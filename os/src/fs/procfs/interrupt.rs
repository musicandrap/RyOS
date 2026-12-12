//! /proc/interrupts 的中断计数后端。
//!
//! ★ 多核优化：timer 中断计数从"全局锁内的一个 usize"改为 per-CPU 原子数组。
//!   旧实现每次 timer tick 都要 `IRQ_COUNTER.lock()`（关中断 + 抢全局自旋锁），
//!   N 个核每个 tick 都在同一把锁上排队，是定时器热路径上一处隐形的跨核串行点。
//!   现在每个核各自对自己的槽位 `fetch_add(Relaxed)`（无锁、不关中断、无跨核争用），
//!   只有 procfs 读取这类冷路径才把各核槽位求和。
//!   设备中断（add_irq）频率极低，仍保留 BTreeMap + 全局锁，不值得 per-cpu 化。

use alloc::{collections::btree_map::BTreeMap, string::String};
use core::sync::atomic::{AtomicUsize, Ordering};

use hal::board::MAX_PROCESSORS;
use hal::instruction::{Instruction, InstructionHal};

use crate::{fs::tmpfs::inode::InodeContent, sync::mutex::SpinNoIrqLock, sync::CacheAligned};
use lazy_static::*;

/// ★ per-CPU timer 中断计数：每个核独占一个原子槽位，热路径只 fetch_add 自己的格子。
///   cache-line 对齐——每核每 tick 都写自己的槽，不对齐则相邻 AtomicUsize 落同一缓存行，
///   一核自增就让别核的该行失效（伪共享）；撑到独占缓存行即消除这种跨核弹跳。
static TIMER_IRQ_PER_CPU: [CacheAligned<AtomicUsize>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicUsize::new(0)) }; MAX_PROCESSORS];

/// ★ 热路径入口：当前核的 timer 中断计数 +1。无锁、不关中断、仅触碰本核缓存行。
#[inline]
pub fn bump_timer_irq() {
    let hart = Instruction::get_tp();
    if hart < MAX_PROCESSORS {
        let nth = TIMER_IRQ_PER_CPU[hart].fetch_add(1, Ordering::Relaxed);
        // [活性看门狗] 顺手打一拍心跳；每 128 拍巡查一次别的核有没有停拍。
        //   某核关中断楔死(2026-07-26 事故:静默 41 分钟) → 10 秒内被别核 panic 点名。
        // 只有显式 diag 取证时才执行；正式构建不读钟、不巡查别核。
        #[cfg(all(feature = "smp", feature = "diag"))]
        crate::diag::liveness::beat_and_check(hart, nth);
        #[cfg(not(all(feature = "smp", feature = "diag")))]
        let _ = nth;
    }
}

/// 读本核当前的 timer 中断计数。给 WFI 归因用：进 WFI 前后各读一次，
/// 变化了说明这次是被【定时器节拍】叫醒的，没变说明是被 IPI/设备中断叫醒的。
/// 这个区分是决定性的——同一个"睡得久且醒来有活"的读数，
/// 被节拍叫醒 = 定时器粒度问题（可修），被 IPI 叫醒 = 唤醒链路正常。
#[inline]
pub fn timer_irq_here() -> usize {
    let hart = Instruction::get_tp();
    if hart < MAX_PROCESSORS {
        TIMER_IRQ_PER_CPU[hart].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// 汇总所有核的 timer 中断计数（冷路径，仅 procfs 读取时调用）。
fn total_timer_irq() -> usize {
    let mut sum = 0usize;
    for slot in TIMER_IRQ_PER_CPU.iter() {
        sum = sum.saturating_add(slot.load(Ordering::Relaxed));
    }
    sum
}

lazy_static! {
    /// 设备中断计数表（低频路径，保留全局锁）。timer 计数已迁出到 per-CPU 原子数组。
    pub static ref IRQ_COUNTER: SpinNoIrqLock<IrqCounter> = SpinNoIrqLock::new(IrqCounter::new());
}

/// timer 中断在 /proc/interrupts 中固定占用的行号。
const TIMER_IRQ_NO: usize = 5;

pub struct IrqCounter {
    counter: BTreeMap<usize, usize>,
}

impl IrqCounter {
    pub fn new() -> Self {
        Self {
            counter: BTreeMap::new(),
        }
    }

    pub fn add_irq(&mut self, irq_no: usize) {
        // 本函数只在一次外部中断已经成功 claim 后调用，因此首次出现就是第 1 次，
        // 不能插入 0；2023 /proc/interrupts 原题会跨时间读取并核对计数单调性。
        match self.counter.get_mut(&irq_no) {
            Some(count) => *count = count.saturating_add(1),
            None => {
                self.counter.insert(irq_no, 1);
            }
        }
        // ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/fs/procfs/interrupt.rs
    }
}

pub struct Interrupts;

impl Interrupts {
    pub fn new() -> Self {
        Self {}
    }
}

impl InodeContent for Interrupts {
    /// 把 timer（irq 5）按编号合并进设备中断有序流；同号时 timer 覆盖设备计数。
    /// 2023 原题要求所有行严格按 irq 递增，不能无条件把 5 打在首行后再输出 irq 1。
    fn serialize(&self) -> alloc::string::String {
        use core::fmt::Write;

        let mut out = String::new();
        let timer_count = total_timer_irq();
        let guard = IRQ_COUNTER.lock();
        let mut timer_written = false;
        for (&irq_no, &count) in guard.counter.iter() {
            if !timer_written && irq_no >= TIMER_IRQ_NO {
                let _ = write!(out, "{}: {}\n", TIMER_IRQ_NO, timer_count);
                timer_written = true;
            }
            if irq_no == TIMER_IRQ_NO {
                continue;
            }
            let _ = write!(out, "{}: {}\n", irq_no, count);
        }
        if !timer_written {
            let _ = write!(out, "{}: {}\n", TIMER_IRQ_NO, timer_count);
        }
        out
    }
}
