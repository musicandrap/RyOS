//! [DIAG·临时取证] 宽域探针集合 —— 取证结束后整个文件与其调用点一并删除。
//!
//! 背景（2026-07-26 官方评测暴露的两类问题）：
//!   ① RV 上 bash 确定性 SIGSEGV：badaddr=0x464c457f4、pc=0x54a90 跨两轮完全相同，
//!      寄存器显示 a2=0x464c457f（正是 ELF 魔数）、a3=a2<<4、写 a3+4。即 bash 内存里
//!      本该是下标/计数的位置装着 ELF 文件头字节。
//!   ② 双架构都会在某处静默楔死：所有核心跳掉到 ~0、内存不涨、无任何输出。
//!      LA 上是 10 个 agent 起来后一个 POST 都没发出去、server 卡在 accept；
//!      RV 上是题一跑完、bash 段错误之后卡在收尾。
//!
//! 因此这里布两层网：
//!   【广】每隔若干秒做一次全系统任务普查——谁存在、什么状态、最近进了哪个系统调用、
//!         各核就绪队列多长。系统一卡死，一眼看出"谁在等什么"。
//!   【深】SIGSEGV 现场取证——在栈上搜 ELF 魔数确切地址、dump 栈内容与出错指令字节。
//!
//! 全部开销都只在取证构建里付；正式提交必须删除。

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// ═══════════════════════════════════════════════════════════════
// ① 每 tid 最近系统调用表（无锁、定长、不碰 TaskBlock 结构）
// ═══════════════════════════════════════════════════════════════

const SLOTS: usize = 1024;
/// 高 32 位放 tid，低 32 位放 syscall id；0 表示空槽。
static LAST_SYSCALL: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// 每 tid 的系统调用累计次数，用来分辨"卡住不动"与"在疯狂重试"。
static SYSCALL_CNT: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// 阶段标记：与 syscall 号一起编码进 LAST_SYSCALL 的低 32 位最高位。
/// 上一版只记入口不记出口，导致 `munmap#61` 这样的读数**无法区分**两种情形：
///   (a) 真的卡在 munmap 内部；
///   (b) munmap 早已返回，卡在返回之后的缺页/其它 await 里。
/// 这个盲点让整轮调查误判成"munmap 死锁"。配对之后 `IN`/`OUT` 一眼分清。
const PHASE_IN: u32 = 0x8000_0000;

/// 系统调用**入口**：记录本 tid 正在执行哪个调用（阶段=IN）。
#[inline]
pub fn record_syscall(tid: usize, id: usize) {
    let slot = tid % SLOTS;
    let v = ((tid as u64) << 32) | ((id as u32 | PHASE_IN) as u64);
    LAST_SYSCALL[slot].store(v, Ordering::Relaxed);
    SYSCALL_CNT[slot].fetch_add(1, Ordering::Relaxed);
}

/// 系统调用**出口**：同一个 tid 的记录改成阶段=OUT。
/// 只清阶段位、保留调用号，于是普查能打出"最后一次调用是 munmap 且【已返回】"。
#[inline]
pub fn record_syscall_ret(tid: usize, id: usize) {
    let slot = tid % SLOTS;
    let cur = LAST_SYSCALL[slot].load(Ordering::Relaxed);
    // 槽可能已被别的 tid 覆盖（tid % SLOTS 冲突），只有确属本 tid 才回写。
    if (cur >> 32) as usize == tid {
        LAST_SYSCALL[slot].store(
            ((tid as u64) << 32) | (id as u64 & 0x7fff_ffff),
            Ordering::Relaxed,
        );
    }
}

/// 查某 tid 最近的系统调用与累计次数；tid 对不上（槽被别人占了）时返回 None。
fn last_syscall_of(tid: usize) -> Option<(usize, bool, u64)> {
    let slot = tid % SLOTS;
    let v = LAST_SYSCALL[slot].load(Ordering::Relaxed);
    if (v >> 32) as usize == tid {
        let raw = v as u32;
        let inside = raw & PHASE_IN != 0;
        Some((
            (raw & 0x7fff_ffff) as usize,
            inside,
            SYSCALL_CNT[slot].load(Ordering::Relaxed),
        ))
    } else {
        None
    }
}

/// 常见系统调用号 → 名字（只覆盖本负载会用到的，其余打号）。
fn sysname(id: usize) -> &'static str {
    match id {
        17 => "getcwd",
        23 => "dup",
        24 => "dup3",
        25 => "fcntl",
        29 => "ioctl",
        34 => "mkdirat",
        35 => "unlinkat",
        37 => "linkat",
        38 => "renameat",
        46 => "ftruncate",
        48 => "faccessat",
        49 => "chdir",
        56 => "openat",
        57 => "close",
        59 => "pipe2",
        61 => "getdents64",
        62 => "lseek",
        63 => "read",
        64 => "write",
        65 => "readv",
        66 => "writev",
        72 => "pselect6",
        73 => "ppoll",
        78 => "readlinkat",
        79 => "fstatat",
        80 => "fstat",
        82 => "fsync",
        88 => "utimensat",
        93 => "exit",
        94 => "exit_group",
        95 => "waitid",
        96 => "set_tid_address",
        98 => "futex",
        101 => "nanosleep",
        113 => "clock_gettime",
        124 => "sched_yield",
        129 => "kill",
        134 => "sigaction",
        135 => "sigprocmask",
        139 => "sigreturn",
        153 => "times",
        160 => "uname",
        172 => "getpid",
        173 => "getppid",
        198 => "socket",
        200 => "bind",
        201 => "listen",
        202 => "accept",
        203 => "connect",
        206 => "sendto",
        207 => "recvfrom",
        214 => "brk",
        215 => "munmap",
        220 => "clone",
        221 => "execve",
        222 => "mmap",
        226 => "mprotect",
        233 => "madvise",
        260 => "wait4",
        261 => "prlimit64",
        278 => "getrandom",
        _ => "?",
    }
}

// ═══════════════════════════════════════════════════════════════
// ② 全系统任务普查（广撒网的主力）
// ═══════════════════════════════════════════════════════════════

/// 打印一次全系统快照：各核就绪队列 + 每个任务的状态与最近系统调用。
///
/// 只用 try_lock 与原子读，任何一处拿不到锁就跳过并计数，绝不阻塞——
/// 系统已经卡死时，这个函数本身必须还能跑出来。
pub fn census_dump(tag: &str) {
    use crate::processor::processor::PROCESSORS;
    use crate::task::manager::TASK_MANAGER;
    use crate::task::task::RunState;
    use hal::board::MAX_PROCESSORS;

    // 扫满 MAX_PROCESSORS 而不是只扫 nr_cpus：若某核压根没上线（mark_hart_online 没跑到），
    // 只扫 nr_cpus 会把它整个藏起来。多打几个 '-0' 的成本可以忽略。
    let ncpu = crate::mm::nr_cpus().min(MAX_PROCESSORS);
    let scan = MAX_PROCESSORS;

    // ── 各核：是否有当前任务 + 就绪队列长度
    let mut percore = alloc::string::String::new();
    let (mut cores_busy, mut queued_total, mut queue_unknown) = (0usize, 0usize, 0usize);
    for c in 0..scan {
        let has = unsafe { PROCESSORS[c].has_current() };
        if has {
            cores_busy += 1;
        }
        let q = unsafe { PROCESSORS[c].try_unwrap_with_mut_task_queue(|q| q.len()) };
        match q {
            Some(len) => {
                queued_total += len;
                let _ = core::fmt::write(
                    &mut percore,
                    format_args!(" c{}={}{}", c, if has { "R" } else { "-" }, len),
                );
            }
            None => {
                // try_lock 失败：这个核的队列长度未知。绝不能当成 0——
                // 拿不到锁本身可能正说明有核持锁卡死。
                queue_unknown += 1;
                let _ = core::fmt::write(
                    &mut percore,
                    format_args!(" c{}={}?", c, if has { "R" } else { "-" }),
                );
            }
        }
    }
    crate::println!(
        "[DIAG census {}] 各核(R=有当前任务,数字=就绪队列长):{}",
        tag,
        percore
    );

    // ── 逐任务：状态 + 最近系统调用 + 调用次数
    let (mut total, mut zombie, mut running) = (0usize, 0usize, 0usize);
    let mut line = alloc::string::String::new();
    let mut printed = 0usize;
    TASK_MANAGER.for_each_task_noalloc(|t| {
        total += 1;
        let st = t.get_status();
        if matches!(st, RunState::Zombie) {
            zombie += 1;
        }
        if matches!(st, RunState::Running) {
            running += 1;
        }
        // 僵尸没有诊断价值，且数量可能很大，只统计不逐条打印
        if matches!(st, RunState::Zombie) || printed >= 40 {
            return;
        }
        let tid = t.tid();
        let stname = match st {
            RunState::Ready => "Ready",
            RunState::Running => "Run",
            RunState::Zombie => "Zomb",
            RunState::Stopped => "Stop",
            RunState::Interruptable => "SleepI",
            RunState::UnInterruptable => "SleepU",
        };
        match last_syscall_of(tid) {
            Some((id, inside, cnt)) => {
                // 「!」= 仍在该 syscall 内部未返回；「^」= 该 syscall 已返回，
                //   卡点在它【之后】（返回路径、缺页、或回用户态后的其它 await）。
                let _ = core::fmt::write(
                    &mut line,
                    format_args!(
                        " {}:{}/{}{}#{}",
                        tid,
                        stname,
                        sysname(id),
                        if inside { "!" } else { "^" },
                        cnt
                    ),
                );
            }
            None => {
                let _ = core::fmt::write(&mut line, format_args!(" {}:{}", tid, stname));
            }
        }
        printed += 1;
        if line.len() > 240 {
            crate::println!("[DIAG census {}]{}", tag, line);
            line.clear();
        }
    });
    if !line.is_empty() {
        crate::println!("[DIAG census {}]{}", tag, line);
    }
    // ★系统停摆判据。**措辞必须严谨**：上一版这里写"它们已被调度器丢失"，是过度推断，
    //   直接把整条调查线带偏了一整轮。事实是：
    //     · `RunState::Running` **不等于**"正在跑"。初值是 `Ready` 且全内核无人写回，
    //       `set_running()` 只在各阻塞点**等完了**时才置位。所以 `Run` 的真实含义是
    //       "不在任何已插桩的睡眠点上"，**推不出**"被调度器丢弃"。
    //     · 这些任务更可能是 future 返回了 `Poll::Pending`，在等一个永远不来的 wake
    //       （例如冷文件缺页的 page-cache single-flight：leader 挂死则全体 follower 挂起）。
    //   所以这里只陈述**观测到的事实**，把因果判断留给读日志的人。
    //   另：`queued_total` 只统计 try_lock 成功的核；若有核拿不到队列锁，
    //   `queue_unknown` 会非零，此时绝不能声称"队列全空"。
    if running > 0 && cores_busy == 0 && queued_total == 0 && queue_unknown == 0 {
        crate::println!(
            "[DIAG census {}] ★★系统停摆: {} 个任务不在任何已插桩睡眠点(状态=Running),但 {} 个核全部无当前任务且就绪队列确认全空 —— 它们多半挂在某个 .await 上等不到唤醒,看上面每个 tid 的最近 syscall 定位",
            tag, running, ncpu
        );
    } else if running > 0 && cores_busy == 0 && queue_unknown > 0 {
        crate::println!(
            "[DIAG census {}] ⚠️疑似停摆但判据不足: {} 个核的就绪队列 try_lock 失败,无法确认队列为空(拿不到锁本身也可能说明有核持锁卡死)",
            tag, queue_unknown
        );
    }
    crate::println!(
        "[DIAG census {}] 任务总数={} 僵尸={} Running={} 各核忙={} 队列合计={} 队列未知={} 在线核={} (格式 tid:状态/最近syscall[!=未返回,^=已返回]#累计次数)",
        tag, total, zombie, running, cores_busy, queued_total, queue_unknown, ncpu
    );
}

// ═══════════════════════════════════════════════════════════════
// ③ ELF 魔数搜索（深挖 bash 内存被污染的确切位置）
// ═══════════════════════════════════════════════════════════════

/// ELF 魔数按小端读作 u32 的值：\x7f 'E' 'L' 'F'
pub const ELF_MAGIC_LE: u32 = 0x464c_457f;

/// 在**单个页内**按 4 字节对齐搜 ELF 魔数，命中即报地址。
///
/// ⚠️只扫 base 所在的那一页，绝不跨页——2026-07-26 官方那轮就是因为我从 sp 往上扫 8KB
/// 越过了栈顶未映射页，内核态缺页无法修复直接 panic，把整轮评测判成 failure:true。
/// 用户页的存在性只有"当前正在用的那一页"能保证，其余一律不碰。
///
/// # Safety
/// 调用者须保证 base 落在当前地址空间一个已映射且可读的页里。
pub unsafe fn scan_elf_magic_in_page(base: usize, tag: &str) -> usize {
    let page = base & !0xfff;
    let mut hits = 0usize;
    let mut off = 0usize;
    while off < 4096 {
        if core::ptr::read_volatile((page + off) as *const u32) == ELF_MAGIC_LE {
            crate::println!(
                "[DIAG elfscan {}] 命中 addr={:#x} (页={:#x} 偏移={:#x})",
                tag,
                page + off,
                page,
                off
            );
            hits += 1;
        }
        off += 4;
    }
    hits
}

/// dump 一段内存的十六进制（每行 8 个 u32）。**自动钳制在 base 所在页内**，绝不跨页。
///
/// # Safety
/// 同 [`scan_elf_magic_in_page`]。
pub unsafe fn hexdump_in_page(base: usize, words: usize, tag: &str) {
    let page = base & !0xfff;
    let start = base & !0x3;
    let max_words = (page + 4096 - start) / 4;
    let words = core::cmp::min(words, max_words);
    let mut i = 0usize;
    while i < words {
        let n = core::cmp::min(8, words - i);
        let mut s = alloc::string::String::new();
        for k in 0..n {
            let v = core::ptr::read_volatile((start + (i + k) * 4) as *const u32);
            let _ = core::fmt::write(&mut s, format_args!(" {:08x}", v));
        }
        crate::println!("[DIAG hex {}] {:#x}:{}", tag, start + i * 4, s);
        i += n;
    }
}

// ═══════════════════════════════════════════════════════════════
// ④ 环回网络计数（LA 上 accept/connect 双向丢唤醒）
// ═══════════════════════════════════════════════════════════════

// ── 块设备引擎（LA 静默停摆的头号嫌疑：pump 漏唤醒 ⇒ 请求永不完成）──
//
// 机制推断（与官方 LA 观测完全吻合）：pump 是 `event.wait().await` 挂起等信号，
// 只有 `WaitStrategy::Poll`（LA 无可靠块 IRQ）下的 enqueue 才 signal。任何一条
// 漏发 signal 的入队路径都会让 pump 永远睡着 ⇒ 请求永不完成 ⇒ page-cache
// single-flight 的 leader 永远 Pending ⇒ 全体 follower 挂起 ⇒ 所有核空闲。
// 观测证据：普查里 12 核全部 current=None、`[MEM] cache 2 MiB` 60 秒不涨。
//
// 这组计数器就是为把它证死：
//   · 若 `提交>完成` 且 `pump唤醒` 长期不涨 ⇒ **漏唤醒实锤**；
//   · 若 `pump唤醒` 在涨但 `完成` 不涨 ⇒ 设备侧真的没回应（另一条线）；
//   · 若 `提交==完成` 而 leader 仍在等 ⇒ 请求在记账上被弄丢了。
pub static BLK_SUBMIT: AtomicUsize = AtomicUsize::new(0);
pub static BLK_FINISH: AtomicUsize = AtomicUsize::new(0);
pub static BLK_SIGNAL: AtomicUsize = AtomicUsize::new(0);
pub static BLK_PUMP_WAKE: AtomicUsize = AtomicUsize::new(0);
pub static BLK_PUMP_POLL: AtomicUsize = AtomicUsize::new(0);
/// pump 最近一次观测到的 (inflight, pending)，用来判断它是"没活干"还是"有活干不动"。
pub static BLK_LAST_INFLIGHT: AtomicUsize = AtomicUsize::new(0);
pub static BLK_LAST_PENDING: AtomicUsize = AtomicUsize::new(0);

/// 把块设备侧的账打成一行——与任务普查同频。
pub fn blk_counters_dump(tag: &str) {
    let (sub, fin) = (
        BLK_SUBMIT.load(Ordering::Relaxed),
        BLK_FINISH.load(Ordering::Relaxed),
    );
    crate::println!(
        "[DIAG blk {}] 提交={} 完成={} 未完成={} | signal={} pump唤醒={} pump轮询={} | 最近 inflight={} pending={}",
        tag, sub, fin, sub.saturating_sub(fin),
        BLK_SIGNAL.load(Ordering::Relaxed),
        BLK_PUMP_WAKE.load(Ordering::Relaxed),
        BLK_PUMP_POLL.load(Ordering::Relaxed),
        BLK_LAST_INFLIGHT.load(Ordering::Relaxed),
        BLK_LAST_PENDING.load(Ordering::Relaxed),
    );
}

// ── page-cache 占位页（single-flight 的 leader 是否挂死）──
/// 当前 ready=false 的占位页数量（leader 正在填充中的页）。
pub static PLACEHOLDER_LIVE: AtomicUsize = AtomicUsize::new(0);
/// 累计有多少 follower 正挂在 wait_ready_async 上。
pub static PLACEHOLDER_WAITERS: AtomicUsize = AtomicUsize::new(0);

pub fn placeholder_dump(tag: &str) {
    crate::println!(
        "[DIAG page {}] 未就绪占位页={} 挂起follower={}",
        tag,
        PLACEHOLDER_LIVE.load(Ordering::Relaxed),
        PLACEHOLDER_WAITERS.load(Ordering::Relaxed),
    );
}

// [2026-07-26 删探针·S9] 唤醒延迟(mark_wake/settle_wake/WAKE_*)与阻塞归因整套已删:
//   tid%1024 槽位冲突在题二数千 tid 下错配/丢样成常态,产出的是自信的假数据。
//   LAT_BUCKETS 分桶定义保留(WFI 睡眠/定时器过冲直方图仍在用)。
const LAT_BUCKETS: usize = 8;

// ── 决策用盘子测量（先量盘子再动手，避免又做出零收益的设计）──
//
// 这几个计数器各自对应一个待定的优化方案，量的就是"这个方案的天花板有多高"：
//   · 匿名缺页 vs 文件缺页：决定"匿名页 fault-around"（Linux 因通用性不敢做，我们可以）
//   · clone vs execve：决定"fork 后立即 exec 的快路"（跳过建 COW 表）
//   · 时间片到期切换 vs 阻塞切换：决定"拉长时间片"能省多少次切换
// 盘子不够大就不做——这是前几轮反复浪费之后立的规矩。
/// 被跳过的 fsync/fdatasync 次数——用来事后判断这条裁剪到底值多少。
pub static N_FSYNC_SKIPPED: AtomicUsize = AtomicUsize::new(0);
pub static FAULT_ANON: AtomicUsize = AtomicUsize::new(0);
pub static FAULT_ANON_READ: AtomicUsize = AtomicUsize::new(0);
pub static FAULT_ANON_WRITE: AtomicUsize = AtomicUsize::new(0);
pub static FAULT_FILE: AtomicUsize = AtomicUsize::new(0);
pub static N_CLONE: AtomicUsize = AtomicUsize::new(0);
pub static N_EXECVE: AtomicUsize = AtomicUsize::new(0);
/// 切换成因：时间片耗尽（可被"拉长时间片"消除） vs 主动阻塞（消除不了）
// ── ★决定性判据：核进 WFI 那一刻，系统里到底有没有活可干 ──
//
// 实测背景：我们空转 12.1%，Linux 5.4%（同机同插件同负载）。差 6.7 个百分点。
// 但"空转"有两种截然不同的成因，修法完全相反：
//   (a) **真没活干**——cargo 的 crate 依赖图本来就有窄段（只有 1-2 个 rustc 能跑）。
//       这是负载固有的，调度器再好也变不出任务，不可修。
//   (b) **有活却睡了**——任务已经可运行，但本核没能拿到（放置到了别的忙核、
//       或窃取失败、或唤醒信号没送到）。这是调度器的锅，可修。
// 光看"空转百分比"永远分不清这两者，所以在【进 WFI 的那一瞬间】记一次：
// 此刻全局可偷任务数是否非零。零 = (a)，非零 = (b)。
//
// 注意 force_wfi 那一支（连续窃取失败 K 次后强制睡）本来就可能带着活睡下去，
// 单独计数，避免把"阈值策略的代价"混进"调度器丢活"里。
// [2026-07-26 删] 睡前 WFI 三计数(问题已有答案:99.98% 真没活;且 WITH 恒等 FORCED)。

// ★进 WFI 那一刻的判据只覆盖了一半：入口条件是
//     `queue_empty && (!remote_work || force_wfi)`
//   ——只要 remote_work 为真就必然 force_wfi 为真，所以 WITH_WORK 恒等于 FORCED，
//   两个计数器实际只表达一件事。更要命的是它答不了第三种情况：
//     (c) **睡下去时确实没活，但睡着期间活来了，却没被及时叫醒**。
//   这一种在"睡前快照"上完全隐形，而它恰恰是最像 12% 空转成因的那一种
//   （插件测得每次 WFI 平均睡 360~1740us，而定时器是 100Hz/10ms 一跳——
//     若真靠定时器兜底该是 ~10ms，说明确实有人叫醒；那就要看叫得及不及时）。
//
// 所以补两样：睡了多久（分桶，别被平均值抹平），以及醒来那一刻有没有活在等。
//   · 睡得短 + 醒来有活  → 唤醒链路是通的，正常
//   · 睡得长 + 醒来有活  → ★活在那儿摆着而核在睡，这就是可修的洞
//   · 睡得长 + 醒来没活  → 真的没事干，依赖图窄段，不可修
pub static WFI_SLEEP_LAT: [AtomicUsize; LAT_BUCKETS] = [const { AtomicUsize::new(0) }; LAT_BUCKETS];
pub static WFI_SLEEP_CNT: AtomicUsize = AtomicUsize::new(0);
pub static WFI_SLEEP_SUM_US: AtomicUsize = AtomicUsize::new(0);
pub static WFI_WOKE_WITH_WORK: AtomicUsize = AtomicUsize::new(0);
/// 「睡得久(≥1ms)且醒来有活」的次数——上面三种情形里唯一可修的那一种。
pub static WFI_LONG_AND_WORK: AtomicUsize = AtomicUsize::new(0);

// ★[2026-07-26 补] 「睡得久且醒来有活」这个读数有三种截然不同的成因，修法完全相反：
//   (a) 门铃没响/丢唤醒            → 调度器的锅
//   (b) 定时器只在 100Hz 节拍上到期 → 内核缺陷,但表现为"睡前真没活"(任务 deadline 到了
//                                     却没人叫它,它确实不在就绪队列里),会被误判成"依赖图固有"
//   (c) IO 完成中断顺路叫醒         → 本来就准时,正常
// 光看"醒来有没有活"分不出这三者。加一个几乎白送的判据:进 WFI 前后各读一次本核
// 定时器中断计数,变化了就是被节拍叫醒的。于是得到 2×2 判决表:
//        被节拍叫醒 + 醒来有活 → ★唯一可修区(门铃或定时器粒度)
//        被节拍叫醒 + 醒来没活 → 真没活(依赖图窄段)
//        被中断叫醒 + 醒来有活 → 链路正常
pub static WFI_WOKE_BY_TICK: AtomicUsize = AtomicUsize::new(0);
pub static WFI_TICK_AND_WORK: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn record_wfi_wake_source(by_tick: bool, work_on_wake: bool) {
    if by_tick {
        WFI_WOKE_BY_TICK.fetch_add(1, Ordering::Relaxed);
        if work_on_wake {
            WFI_TICK_AND_WORK.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// ── ★定时器过冲：量"任务的 deadline 到了之后，隔了多久才被真正叫醒" ──
//
// 动机（代码已核实）：timer 模块的 set_next_trigger 与
// acknowledge_timer_tick 都恒定编程 `now + 10ms`，**从不参考定时器轮里最早的 deadline**；
// 而 TIMER_MANAGER.check() 只在用户/内核时钟中断分支里被调用。
// 所以任何带时限的等待（nanosleep / futex 超时 / ppoll / ksleep）都只能等到下一个节拍，
// 平均迟到 5ms、最坏 10ms。实测每次 WFI 平均睡 4.821ms ≈ 半个节拍，吻合得可疑。
//
// 但这条能不能成立取决于【这个负载到底用不用带超时的等待】。
// 若到期回调总数很小，它的上界就只有零点几个百分点，不值得动。所以先量再说。
pub static TIMER_FIRE_CNT: AtomicUsize = AtomicUsize::new(0);
pub static TIMER_OVERSHOOT_US: AtomicUsize = AtomicUsize::new(0);
pub static TIMER_OVERSHOOT_LAT: [AtomicUsize; LAT_BUCKETS] =
    [const { AtomicUsize::new(0) }; LAT_BUCKETS];

/// 定时器到期回调触发时调用。`overshoot_us` = 实际触发时刻 − 约定到期时刻。
#[inline]
pub fn record_timer_overshoot(overshoot_us: usize) {
    let b = match overshoot_us {
        0..=9 => 0,
        10..=49 => 1,
        50..=199 => 2,
        200..=999 => 3,
        1000..=4999 => 4,
        5000..=9999 => 5,
        10000..=49999 => 6,
        _ => 7,
    };
    TIMER_OVERSHOOT_LAT[b].fetch_add(1, Ordering::Relaxed);
    TIMER_FIRE_CNT.fetch_add(1, Ordering::Relaxed);
    TIMER_OVERSHOOT_US.fetch_add(overshoot_us, Ordering::Relaxed);
}

pub fn timer_overshoot_dump(tag: &str) {
    const NAMES: [&str; LAT_BUCKETS] = [
        "<10us", "<50us", "<200us", "<1ms", "<5ms", "<10ms", "<50ms", ">=50ms",
    ];
    let mut s = alloc::string::String::new();
    for i in 0..LAT_BUCKETS {
        let _ = core::fmt::write(
            &mut s,
            format_args!(
                " {}={}",
                NAMES[i],
                TIMER_OVERSHOOT_LAT[i].load(Ordering::Relaxed)
            ),
        );
    }
    let n = TIMER_FIRE_CNT.load(Ordering::Relaxed);
    crate::println!(
        "[DIAG timer {}] 到期回调={} 平均过冲={}us |{}\n
         　　★若到期次数少于一万,则「定时器只在100Hz节拍到期」这条上界不到0.1pp,不值得动;\n
         　　  若次数大且过冲集中在<10ms桶,则它就是被误记成「真没活」的那部分空转",
        tag,
        n,
        if n == 0 {
            0
        } else {
            TIMER_OVERSHOOT_US.load(Ordering::Relaxed) / n
        },
        s
    );
    let (t, tw) = (
        WFI_WOKE_BY_TICK.load(Ordering::Relaxed),
        WFI_TICK_AND_WORK.load(Ordering::Relaxed),
    );
    crate::println!(
        "[DIAG wfi源 {}] 被定时器节拍叫醒={} 其中醒来有活={} —— 「节拍叫醒且有活」才是可修区",
        tag,
        t,
        tw
    );
}

// ── ★同步块 IO：驱动侧 wait_sync 的裸 WFI 停整个 hart，不进任何调度账 ──
//
// 由插件与内核探针的口径差反推出来：插件测得全部 WFI 800,903 次 / 529.6s，
// 而只钩 executor 的探针只有 100,606 次 / 485.1s。
// 差额 700,297 次 / 44.5s 全部来自 multiflight.rs:1027 的 wait_sync
// （ext4 元数据读：extent / 位图 / inode 表 / 目录项）。
// 时间上只占 0.39%，但七十万次同步往返本身要单独计价：每次还要付提交、
// 轮询、完成的内核开销，那部分记在内核态账上，不在这 44.5s 里。
pub static SYNCIO_CNT: AtomicUsize = AtomicUsize::new(0);
pub static SYNCIO_US: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn record_sync_io(us: usize) {
    SYNCIO_CNT.fetch_add(1, Ordering::Relaxed);
    SYNCIO_US.fetch_add(us, Ordering::Relaxed);
}

pub fn sync_io_dump(tag: &str) {
    let (n, us) = (
        SYNCIO_CNT.load(Ordering::Relaxed),
        SYNCIO_US.load(Ordering::Relaxed),
    );
    crate::println!(
        "[DIAG syncio {}] 同步块IO等待={}次 总计={}ms 平均={}us —— 这条路上整个 hart 停住,不产生调度事件",
        tag, n, us / 1000,
        if n == 0 { 0 } else { us / n }
    );
}

#[inline]
pub fn record_wfi_sleep(us: usize, work_on_wake: bool) {
    let b = match us {
        0..=9 => 0,
        10..=49 => 1,
        50..=199 => 2,
        200..=999 => 3,
        1000..=4999 => 4,
        5000..=9999 => 5,
        10000..=49999 => 6,
        _ => 7,
    };
    WFI_SLEEP_LAT[b].fetch_add(1, Ordering::Relaxed);
    WFI_SLEEP_CNT.fetch_add(1, Ordering::Relaxed);
    WFI_SLEEP_SUM_US.fetch_add(us, Ordering::Relaxed);
    if work_on_wake {
        WFI_WOKE_WITH_WORK.fetch_add(1, Ordering::Relaxed);
        if us >= 1000 {
            WFI_LONG_AND_WORK.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub fn wfi_reason_dump(tag: &str) {
    const NAMES: [&str; LAT_BUCKETS] = [
        "<10us", "<50us", "<200us", "<1ms", "<5ms", "<10ms", "<50ms", ">=50ms",
    ];
    let mut s = alloc::string::String::new();
    for i in 0..LAT_BUCKETS {
        let _ = core::fmt::write(
            &mut s,
            format_args!(" {}={}", NAMES[i], WFI_SLEEP_LAT[i].load(Ordering::Relaxed)),
        );
    }
    let c = WFI_SLEEP_CNT.load(Ordering::Relaxed);
    crate::println!(
        "[DIAG wfi {} 睡眠] 次数={} 平均={}us 醒来有活={} ★睡≥1ms且醒来有活={} |{}\n
         　　★最后一项就是「活摆着核在睡」的可修额度; 若它接近 0,则 12% 空转是依赖图固有的",
        tag,
        c,
        if c == 0 {
            0
        } else {
            WFI_SLEEP_SUM_US.load(Ordering::Relaxed) / c
        },
        WFI_WOKE_WITH_WORK.load(Ordering::Relaxed),
        WFI_LONG_AND_WORK.load(Ordering::Relaxed),
        s
    );
}

// [2026-07-26 删·S9] SW_TIMESLICE/SW_BLOCK 已删(归因结构性错误,见 processor.rs 注)。

// [2026-07-26 删探针·S9] 阻塞归因整套(BLOCK_*/mark_block/settle_block/current_syscall_slot/
//   block_attrib_dump)已删:tid%1024 槽位冲突 + 抢占混计,数据不可信。

// ── ★页缓存命中率：任务到底有没有在等真磁盘 ──
//
// Linux 的 ground truth：460 万次缺页里只有 2,316 次 major fault ⇒ 99.95% 命中、
// 几乎不碰盘。也就是说【这个负载本来就不该是 IO-bound 的】。
// 我们这一侧从来没测过。如果我们的冷未命中显著更多，任务就会真的去等磁盘，
// "所有核同时没活干"就有了完整解释；如果命中率同样很高，那这条路排除，
// 空转/阻塞的成因得另找。这个数是二选一的判据，不是锦上添花。
pub static PC_HIT_READY: AtomicUsize = AtomicUsize::new(0);
pub static PC_HIT_INFLIGHT: AtomicUsize = AtomicUsize::new(0);
pub static PC_MISS_COLD: AtomicUsize = AtomicUsize::new(0);

pub fn page_cache_dump(tag: &str) {
    let (h, f, m) = (
        PC_HIT_READY.load(Ordering::Relaxed),
        PC_HIT_INFLIGHT.load(Ordering::Relaxed),
        PC_MISS_COLD.load(Ordering::Relaxed),
    );
    let t = h + f + m;
    crate::println!(
        "[DIAG pgcache {}] 查询={} 命中就绪={} ({}‰) 命中但在填={} ({}‰) ★冷未命中(真IO)={} ({}‰) \
         —— Linux 同负载 major fault 仅 0.5‰,冷未命中若远高于此则任务真在等盘",
        tag,
        t,
        h,
        if t == 0 { 0 } else { h * 1000 / t },
        f,
        if t == 0 { 0 } else { f * 1000 / t },
        m,
        if t == 0 { 0 } else { m * 1000 / t },
    );
}

pub fn pie_dump(tag: &str) {
    let (a, f) = (
        FAULT_ANON.load(Ordering::Relaxed),
        FAULT_FILE.load(Ordering::Relaxed),
    );
    let (c, e) = (
        N_CLONE.load(Ordering::Relaxed),
        N_EXECVE.load(Ordering::Relaxed),
    );
    crate::println!(
        "[DIAG pie {}] 缺页 匿名={}(读{} 写{}) 文件={} (匿名占{}%) | clone={} execve={} (exec/clone={}%) | fsync跳过={}",
        tag, a,
        FAULT_ANON_READ.load(Ordering::Relaxed),
        FAULT_ANON_WRITE.load(Ordering::Relaxed),
        f,
        if a + f == 0 { 0 } else { a * 100 / (a + f) },
        c, e,
        if c == 0 { 0 } else { e * 100 / c },
        N_FSYNC_SKIPPED.load(Ordering::Relaxed)
    );
}

pub static CTXT_SWITCHES: AtomicUsize = AtomicUsize::new(0);
/// 缺页总次数（对应 Linux vmstat 的 pgfault）。
pub static PGFAULT: AtomicUsize = AtomicUsize::new(0);
/// 需要真正读盘的缺页（对应 pgmajfault）。
pub static PGMAJFAULT: AtomicUsize = AtomicUsize::new(0);

pub static LOOPBACK_PUSH: AtomicUsize = AtomicUsize::new(0);
pub static LOOPBACK_DRAIN: AtomicUsize = AtomicUsize::new(0);
pub static ACCEPT_BLOCK: AtomicUsize = AtomicUsize::new(0);
pub static CONNECT_BLOCK: AtomicUsize = AtomicUsize::new(0);
pub static SOCK_WAKE: AtomicUsize = AtomicUsize::new(0);

/// 把网络侧计数打成一行——与任务普查同频，用来判断"环回帧到底有没有在流动"。
pub fn net_counters_dump(tag: &str) {
    crate::println!(
        "[DIAG net {}] loopback入队={} 出队={} accept阻塞={} connect阻塞={} socket唤醒={}",
        tag,
        LOOPBACK_PUSH.load(Ordering::Relaxed),
        LOOPBACK_DRAIN.load(Ordering::Relaxed),
        ACCEPT_BLOCK.load(Ordering::Relaxed),
        CONNECT_BLOCK.load(Ordering::Relaxed),
        SOCK_WAKE.load(Ordering::Relaxed),
    );
}
