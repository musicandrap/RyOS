//! [活性看门狗] 核间互相监督的心跳——抓「某核在关中断自旋里楔死」这一类静默停摆。
//!
//! 动机（2026-07-26 实测事故）：0 号核在第 9 分钟楔死在一段关中断路径里，
//! 它钉着的任务全部饿死，内存回收也随之停滞，41 分钟后才以
//! 「堆里拿不出 64MB」的远端症状炸出来——第一现场早已丢失。
//! 全程没有任何机制注意到"一个核 40 分钟没了动静"。
//!
//! 机制：每核在自己的 timer 中断里打一次心跳戳（一次原子写，10ms 一次，零负担）；
//! 每 128 拍（约 1.28s）顺手扫一眼其它在线核的戳。谁的戳停了超过 10 秒——
//! 它必然收不到 timer 中断了（关中断楔死/定时器死亡，两者都是致命病）——
//! 观察核立刻 panic 点名。按「报错优先于兜底」：楔死的跑注定作废，
//! 10 秒内带着凶手编号炸出来，远好于静默挂死整轮评测。
//!
//! 误报分析：WFI 空闲核照收 timer 中断（10ms 一拍），心跳不断；
//! 只有「中断进不来」的核才会停拍——那正是要抓的病，无误报面。

#![cfg(feature = "smp")]

use crate::sync::CacheAligned;
use core::sync::atomic::{AtomicUsize, Ordering};
use hal::board::MAX_PROCESSORS;

/// 各核最近一次 timer 心跳的时刻（微秒）。0 = 该核还没打过第一拍（未上线/刚启动）。
static LAST_BEAT_US: [CacheAligned<AtomicUsize>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicUsize::new(0)) }; MAX_PROCESSORS];

/// 各核最近一次陷入(任意 trap)的 PC。楔死核的这个值≈它进入死循环前最后出现的位置——
/// 没有它,看门狗只能说"cpu3 死了",有了它能直接给出嫌疑代码地址(nm/addr2line 可解)。
/// trap 入口一次 Relaxed store,相对陷入本身的开销可忽略。
static LAST_TRAP_PC: [CacheAligned<AtomicUsize>; MAX_PROCESSORS] =
    [const { CacheAligned::new(AtomicUsize::new(0)) }; MAX_PROCESSORS];

/// trap 入口调用：记录本核本次陷入的 PC。
#[inline]
pub fn note_trap(hart: usize, pc: usize) {
    if hart < MAX_PROCESSORS {
        LAST_TRAP_PC[hart].store(pc, Ordering::Relaxed);
    }
}

/// 心跳停滞判死线：60 秒。
/// 为什么不是 10 秒:tlb_sync 的 ACK 自旋自带 2e9 次自旋上限 panic(约 40-200s),
/// 报文里带着"等哪个核、哪一代"——比本看门狗精确得多。判死线若短于它,
/// 会抢在精确诊断之前把机器打死(2026-07-26 猎捕实测撞上)。60s 让位给
/// 各就地探针先报;它们都没报的楔死(无自诊断的静默死循环)才由这里兜底点名。
const STALL_PANIC_US: usize = 60_000_000;

/// 本核 timer 中断到达：打拍；每 128 拍扫一次别的核。
/// `nth` 是本核 timer 中断序号（调用方 bump_timer_irq 顺手传入，免重复计数）。
#[inline]
pub fn beat_and_check(hart: usize, nth: usize) {
    if hart >= MAX_PROCESSORS {
        return;
    }
    let now = crate::timer::get_current_time_us();
    LAST_BEAT_US[hart].store(now, Ordering::Relaxed);
    if nth % 128 != 0 {
        return;
    }
    // 低频巡查（每核约 1.28s 一次）：只读原子，无锁。
    let online = crate::smp::tlb::hart_online_mask();
    for i in 0..MAX_PROCESSORS {
        if i == hart || online & (1usize << i) == 0 {
            continue;
        }
        let last = LAST_BEAT_US[i].load(Ordering::Relaxed);
        if last == 0 {
            continue; // 尚未打过第一拍（启动窗口），不判
        }
        // ★饱和减:巡查期间对方可能刚打完一拍(其戳比本核的 now 还新),
        //   wrapping_sub 会下溢成天文数字造成误判死。对方比我新 = 它活着,记 0。
        //   (首次 boot 测试 150s 即撞上此竞态,cpu1 被误判 —— 探针也要经受同样的对抗检验。)
        let stall = now.saturating_sub(last);
        if stall > STALL_PANIC_US {
            // ★[取证窗口] 不立刻 panic:先把判死信息打出去,再原地停留 6 秒。
            //   宿主侧脚本 tail 到 "[liveness]" 后有整整 6 秒通过 QEMU monitor
            //   `info registers -a` 抓取楔死核的【实时 PC】——那才是死循环本身的
            //   位置(最后陷入 PC 只是它进入关中断区之前的上界)。楔死核在这 6 秒里
            //   仍在原地自旋,寄存器随时可取。窗口结束照常 panic,行为语义不变。
            crate::println!(
                "[liveness] cpu{} 心跳停滞 {}ms(最后拍@{}us 现在{}us) 最后陷入PC={:#x} online={:#x} 判死者=cpu{} —— 6秒取证窗口开启",
                i, stall / 1000, last, now,
                LAST_TRAP_PC[i].load(Ordering::Relaxed), online, hart,
            );
            // 20 秒:必须大于宿主侧采样周期(2s)+连接抓取耗时,否则窗口错配抓空
            //   (首猎 6s 窗口 vs 20s 轮询,正好错过——教训)。
            let t0 = crate::timer::get_current_time_us();
            while crate::timer::get_current_time_us().wrapping_sub(t0) < 20_000_000 {
                core::hint::spin_loop();
            }
            panic!(
                "[liveness] cpu{} 心跳停滞已确认(取证窗口结束),其最后陷入 PC={:#x}",
                i,
                LAST_TRAP_PC[i].load(Ordering::Relaxed),
            );
        }
    }
}
