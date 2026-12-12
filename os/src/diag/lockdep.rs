//! [6.3] lockdep —— 运行期锁依赖图 + 死锁环检测（feature `lockdep`，默认关闭）。
//!
//! 前因（之前实现）：死锁检测只有 spin_mutex 的 `try_count > 0x1000000 → panic`——事后、且把
//!   "重竞争"误判成"内核崩溃"，没有因果信息（谁先持谁、环在哪）。
//! 为什么做：lockdep 把"持 A 时又取 B"记成有向边 A→B，加新边时若反向边 B→A 已存在 → 潜在
//!   AB-BA 死锁 → 在【真正死锁之前】报告环（带两把锁地址）。
//! 后果（现在实现）：per-core 固定容量"持锁栈"（无堆分配，避免与堆锁递归）+ 全局边集
//!   `SpinNoIrqLock<BTreeSet>`；提供 on_acquire/on_release 钩子（当前尚未接入 SpinMutex::lock()/guard.drop()，无调用点）。
//!   ★ feature-gated：release/竞赛构建不开此 feature → 整个模块编译为空、零开销、不可能破坏现状。
//!   ★ shared-nothing 精神：常态只读本核栈；全局边集仅在"出现一条新边"时取锁（warmup 后近零触发）。
//!   ★ 防递归：on_acquire/on_release 内部用的锁（边集锁、堆锁）不被 lockdep 再记录（IN_LOCKDEP 守卫）。

use crate::sync::mutex::SpinNoIrqLock;
use alloc::collections::BTreeSet;
use hal::board::MAX_PROCESSORS;
use hal::instruction::{Instruction, InstructionHal};

/// 每核最多跟踪的同时持锁数（够深；超了就不记，避免溢出）
const MAX_HELD: usize = 32;

/// per-core 持锁栈（固定数组，无堆分配 → 不触发堆锁、不递归）
struct HeldStack {
    locks: [usize; MAX_HELD],
    n: usize,
}

static mut HELD: [HeldStack; MAX_PROCESSORS] = [const {
    HeldStack {
        locks: [0; MAX_HELD],
        n: 0,
    }
}; MAX_PROCESSORS];

/// per-core 防递归守卫：lockdep 自身用的锁（边集锁/堆锁）获取时不再被 lockdep 记录
static mut IN_LOCKDEP: [bool; MAX_PROCESSORS] = [false; MAX_PROCESSORS];

/// 全局锁依赖边集："持 a 时取 b" → 边 (a, b)。
static EDGES: SpinNoIrqLock<BTreeSet<(usize, usize)>> = SpinNoIrqLock::new(BTreeSet::new());

#[inline]
fn cpu() -> usize {
    Instruction::get_tp()
}

/// 锁获取时调用（在 SpinMutex 拿到锁、返回 guard 前）。
pub fn on_acquire(lock: usize) {
    let c = cpu();
    if c >= MAX_PROCESSORS {
        return;
    }
    // 防递归：若正在 lockdep 内部（如取边集锁），不再记录
    if unsafe { IN_LOCKDEP[c] } {
        return;
    }
    unsafe {
        IN_LOCKDEP[c] = true;
    }

    let held = unsafe { &mut HELD[c] };
    // 对当前持有的每个锁 h：加边 h→lock；若反向边 lock→h 已存在 → 潜在 AB-BA 死锁
    for i in 0..held.n {
        let h = held.locks[i];
        if h == lock {
            continue;
        }
        let mut edges = EDGES.lock();
        if edges.contains(&(lock, h)) {
            drop(edges);
            log::error!(
                "[lockdep] LOCK-ORDER VIOLATION (potential AB-BA deadlock): {:#x} <-> {:#x} on cpu {}",
                h, lock, c
            );
        } else {
            edges.insert((h, lock));
        }
    }
    // 入栈（超容量则不记，避免溢出——只丢失检测精度，不出错）
    if held.n < MAX_HELD {
        held.locks[held.n] = lock;
        held.n += 1;
    }

    unsafe {
        IN_LOCKDEP[c] = false;
    }
}

/// 锁释放时调用（在 SpinMutex guard.drop() 释放前）。
pub fn on_release(lock: usize) {
    let c = cpu();
    if c >= MAX_PROCESSORS {
        return;
    }
    if unsafe { IN_LOCKDEP[c] } {
        return;
    }
    unsafe {
        IN_LOCKDEP[c] = true;
    }

    let held = unsafe { &mut HELD[c] };
    // 从栈中移除最近一个匹配项（栈语义；非严格 LIFO 也兜底处理）
    let mut idx = None;
    for i in (0..held.n).rev() {
        if held.locks[i] == lock {
            idx = Some(i);
            break;
        }
    }
    if let Some(i) = idx {
        // 移除 i：后面的前移
        for j in i..held.n - 1 {
            held.locks[j] = held.locks[j + 1];
        }
        held.n -= 1;
    }

    unsafe {
        IN_LOCKDEP[c] = false;
    }
}
