use crate::sync::cache_aligned::CacheAligned;
#[cfg(feature = "perfdiag")]
use crate::sync::mutex::{spin_mutex::MutexGuard, SpinNoIrq};
#[cfg(feature = "perfdiag")]
use core::ops::Deref;
use core::{
    hash::{BuildHasher, Hash, Hasher},
    ops::DerefMut,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
    task::Waker,
    time::Duration,
};

use alloc::{
    collections::{btree_map::BTreeMap, btree_set::BTreeSet, vec_deque::VecDeque},
    sync::Arc,
    vec::Vec,
};
use hal::{
    addr::{PhysAddr, VirtAddr},
    constant::{Constant, ConstantsHal},
    println,
};
use hashbrown::HashMap;

use crate::{
    mm::{
        translate_uva_checked,
        vm::{MemAccessKind, UserAddrSpaceOps},
        UserMutPtr,
    },
    signal::{SigSet, SIGKILL, SIGSTOP},
    sync::mutex::SpinNoIrqLock,
    task::{
        self, current_task,
        manager::TASK_MANAGER,
        task::{RestartBlock, TaskBlock},
    },
    timer::{self, ffi::TimeSpec, get_current_time_duration, timed_task::suspend_timeout},
    utils::{suspend_now, ForceSend},
};
// ★[借鉴·Chronix] 下 17 行沿用自 Chronix:os/src/syscall/futex.rs

use super::{SysError, SysResult};

const FUTEX_OP_SET: u32 = 0;
const FUTEX_OP_ADD: u32 = 1;
const FUTEX_OP_OR: u32 = 2;
const FUTEX_OP_ANDN: u32 = 3;
const FUTEX_OP_XOR: u32 = 4;
const FUTEX_OP_ARG_SHIFT: u32 = 8;

const FUTEX_OP_CMP_EQ: u32 = 0;
const FUTEX_OP_CMP_NE: u32 = 1;
const FUTEX_OP_CMP_LT: u32 = 2;
const FUTEX_OP_CMP_LE: u32 = 3;
const FUTEX_OP_CMP_GT: u32 = 4;
const FUTEX_OP_CMP_GE: u32 = 5;

/// 一次 futex 等待的线性化状态。传统 WAIT 只有下标 0；
/// `futex_waitv` 的多个 waiter 共享此状态，首个真正 WAKE 的队列把
/// 自己的数组下标写入 winner。超时/信号/exec 取消与 WAKE 通过
/// CAS 竞争唯一完成权，因而不会把“另一个地址已经唤醒”误报成超时。
#[derive(Debug)]
struct FutexRegistration {
    state: AtomicUsize,
}

impl FutexRegistration {
    const ACTIVE: usize = usize::MAX;
    const CANCELED: usize = usize::MAX - 1;
    const CLAIMED: usize = usize::MAX - 2;

    #[inline]
    fn new() -> Self {
        Self {
            state: AtomicUsize::new(Self::ACTIVE),
        }
    }

    #[inline]
    fn is_active(&self) -> bool {
        // 该位只仲裁“wake还是cancel拥有唯一完成权”，不承载任何用户数据发布；
        // 原子修改顺序本身足够，调度可见性由Waker/runqueue锁保证。
        matches!(
            self.state.load(Ordering::Relaxed),
            Self::ACTIVE | Self::CLAIMED
        )
    }

    #[inline]
    fn complete(&self, waiter_index: usize) -> bool {
        debug_assert!(waiter_index < Self::CANCELED);
        self.state
            .compare_exchange(
                Self::ACTIVE,
                waiter_index,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    #[inline]
    fn cancel(&self) -> bool {
        self.state
            .compare_exchange(
                Self::ACTIVE,
                Self::CANCELED,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// PI handoff is a two-stage completion: reserve the waiter first, then
    /// publish success only after the owner word has been transferred.
    #[inline]
    fn claim(&self) -> bool {
        self.state
            .compare_exchange(
                Self::ACTIVE,
                Self::CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    #[inline]
    fn abort_claim(&self) {
        let result = self.state.compare_exchange(
            Self::CLAIMED,
            Self::ACTIVE,
            Ordering::Release,
            Ordering::Relaxed,
        );
        assert!(result.is_ok(), "invalid PI futex claim rollback");
    }

    #[inline]
    fn publish_claim(&self, waiter_index: usize) {
        let result = self.state.compare_exchange(
            Self::CLAIMED,
            waiter_index,
            Ordering::Release,
            Ordering::Relaxed,
        );
        assert!(result.is_ok(), "invalid PI futex handoff publication");
    }

    #[inline]
    fn winner(&self) -> Option<usize> {
        match self.state.load(Ordering::Relaxed) {
            Self::ACTIVE | Self::CANCELED | Self::CLAIMED => None,
            index => Some(index),
        }
    }
}

/// 从 futex shard 临界区摘出的调度通知。常见 wake(1) 只占用内联槽，
/// 多唤醒才扩展 Vec；真正 Waker::wake 一律在释放 shard 锁后执行，避免
/// futex 哈希锁内同步进入 runqueue/kick/IPI。
#[derive(Default)]
struct FutexWakeBatch {
    first: Option<Waker>,
    rest: Vec<Waker>,
}

impl FutexWakeBatch {
    #[inline]
    fn push(&mut self, waker: Waker) {
        if self.first.is_none() {
            self.first = Some(waker);
        } else {
            self.rest.push(waker);
        }
    }

    fn wake_all(self) {
        if let Some(first) = self.first {
            first.wake();
        }
        for waker in self.rest {
            waker.wake();
        }
    }
}

fn add_awaiter(
    manager: &mut FutexShard,
    task: &Arc<TaskBlock>,
    key: FutexHashKey,
    mask: u32,
    waiter_index: usize,
    pi_target: Option<FutexHashKey>,
    registration: Arc<FutexRegistration>,
) {
    task.set_interruptable();
    // 阻塞期间允许被「未被屏蔽」的信号唤醒。
    task.set_wake_up_sigs(task.with_sig_manager(|sig| !sig.blocked_sigs));
    let waiter = FutexWaiter {
        tid: task.tid(),
        waker: task.waker().clone().unwrap(),
        mask,
        index: waiter_index,
        pi_target,
        registration,
    };
    #[cfg(feature = "heartbeat")]
    ftrace::rec(ftrace::ENQ, task.tid() as u32, key_hash(&key), 0, 0);
    manager.add_waiter(&key, waiter)
}

/// [诊断] 计算 futex key 的 64 位标识（复用 XorHasher，与分片路由同源），供事件环 trace 关联同一 futex。
#[cfg(any(feature = "heartbeat", feature = "perfdiag"))]
pub fn key_hash(key: &FutexHashKey) -> u64 {
    let mut h = XorHasher { res: 114514 };
    key.hash(&mut h);
    h.finish()
}

/// [诊断·丢唤醒] futex 事件环:记录每次 WAIT 入队 / WAKE 调用(含请求数与实际唤醒数),
/// 死锁瞬间 dump 最后 N 条,按 key_hash 对齐即可肉眼判定"某 key 有 ENQ 却无 drain 它的 WAKE"
/// 或"WAKE 时 woken=0(waiter 尚未入队,经典丢唤醒竞态)"。仅 heartbeat 下编译。
#[cfg(feature = "heartbeat")]
pub mod ftrace {
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    pub const ENQ: u32 = 0;
    pub const WAKE: u32 = 1;
    /// 线程退出 mm_release 的 CHILD_CLEARTID wake(n=1shared/0private 标记在 n 位)
    pub const EXITW: u32 = 2;
    /// mm_release 的 shared wake 因 translate_uva_checked 失败被【静默丢弃】
    pub const EXITF: u32 = 3;
    const N: usize = 2048;
    static IDX: AtomicU32 = AtomicU32::new(0);
    // meta = kind<<62 | (tid&0xFFFFF)<<40 | (n&0xFFFFF)<<20 | (woken&0xFFFFF)
    static META: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
    static KEYH: [AtomicU64; N] = [const { AtomicU64::new(u64::MAX) }; N];
    static SEQ: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
    // 折叠"连续相同(kind,tid,key)"事件:tid131 的自旋再等会刷屏、挤掉真正的 WAKE 历史。
    static LAST_META: AtomicU64 = AtomicU64::new(u64::MAX);
    static LAST_KEY: AtomicU64 = AtomicU64::new(u64::MAX);

    #[inline]
    pub fn rec(kind: u32, tid: u32, keyh: u64, n: u32, woken: u32) {
        // 折叠连续重复(仅按 kind+tid+key,忽略 n/woken)——WAKE 一律记录不折叠。
        if kind == ENQ {
            let sig = ((kind as u64) << 62) | (((tid as u64) & 0xFFFFF) << 40);
            if LAST_META.load(Ordering::Relaxed) == sig && LAST_KEY.load(Ordering::Relaxed) == keyh
            {
                return;
            }
            LAST_META.store(sig, Ordering::Relaxed);
            LAST_KEY.store(keyh, Ordering::Relaxed);
        } else {
            LAST_META.store(u64::MAX, Ordering::Relaxed); // WAKE 打断折叠
        }
        let seq = IDX.fetch_add(1, Ordering::Relaxed);
        let slot = (seq as usize) & (N - 1);
        let meta = ((kind as u64) << 62)
            | (((tid as u64) & 0xFFFFF) << 40)
            | (((n as u64) & 0xFFFFF) << 20)
            | ((woken as u64) & 0xFFFFF);
        META[slot].store(meta, Ordering::Relaxed);
        KEYH[slot].store(keyh, Ordering::Relaxed);
        SEQ[slot].store(seq as u64, Ordering::Relaxed);
    }

    /// dump 最后 `want` 条事件(按 seq 升序)。若 `only_keys` 非空,只打印命中这些 key_hash 的事件。
    pub fn dump(want: usize, only_keys: &[u64]) {
        use core::fmt::Write;
        struct B {
            buf: [u8; 640],
            pos: usize,
        }
        impl Write for B {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                for &b in s.as_bytes() {
                    if self.pos < self.buf.len() {
                        self.buf[self.pos] = b;
                        self.pos += 1;
                    }
                }
                Ok(())
            }
        }
        let end = IDX.load(Ordering::Relaxed);
        let want = want.min(N);
        let start = end.saturating_sub(want as u32);
        hal::console::console_emit_direct(b"[FTRACE] begin (seq kind tid n woken keyhash)\r\n");
        for s in start..end {
            let slot = (s as usize) & (N - 1);
            let keyh = KEYH[slot].load(Ordering::Relaxed);
            if !only_keys.is_empty() && !only_keys.contains(&keyh) {
                continue;
            }
            let meta = META[slot].load(Ordering::Relaxed);
            let seq = SEQ[slot].load(Ordering::Relaxed);
            let kind = (meta >> 62) & 0x3;
            let tid = (meta >> 40) & 0xFFFFF;
            let n = (meta >> 20) & 0xFFFFF;
            let woken = meta & 0xFFFFF;
            let kname = match kind as u32 {
                ENQ => "ENQ ",
                WAKE => "WAKE",
                EXITW => "EXITW",
                _ => "EXITF",
            };
            let mut b = B {
                buf: [0u8; 640],
                pos: 0,
            };
            let _ = write!(
                b,
                "  {} {} tid{} n{} w{} k{:#x}\r\n",
                seq, kname, tid, n, woken, keyh
            );
            hal::console::console_emit_direct(&b.buf[..b.pos]);
        }
        hal::console::console_emit_direct(b"[FTRACE] end\r\n");
    }
}

/// 把一个用户态地址解析成对应的 [`FutexHashKey`]：私有 futex 直接用
/// (mm, vaddr) 标识；共享 futex 则先把虚拟地址翻译成物理地址再以 paddr 标识。
fn validate_futex_address(addr: usize) -> Result<(), SysError> {
    if addr & (core::mem::align_of::<AtomicU32>() - 1) != 0 {
        return Err(SysError::EINVAL);
    }
    let end = addr
        .checked_add(core::mem::size_of::<AtomicU32>())
        .ok_or(SysError::EFAULT)?;
    if addr >= Constant::USER_ADDR_SPACE.end || end > Constant::USER_ADDR_SPACE.end {
        return Err(SysError::EFAULT);
    }
    Ok(())
}

fn resolve_key(
    task: &Arc<TaskBlock>,
    addr: usize,
    is_private: bool,
) -> Result<FutexHashKey, SysError> {
    let vaddr = VirtAddr::from(addr);
    if is_private {
        return Ok(FutexHashKey::Private {
            mm: task.get_raw_vm_ptr(),
            vaddr,
        });
    }
    let paddr = task.with_mut_vm_space(|space| {
        translate_uva_checked(space, vaddr, MemAccessKind::WRITE).ok_or(SysError::EINVAL)
    })?;
    Ok(FutexHashKey::Shared { paddr })
}

/// WAIT 路径锁内步骤：在已持有的分片 guard 内做「二次查值 + 入队」。
/// 二次校验失败（futex 字已变化）即 EAGAIN，否则把当前任务挂入等待队列。
/// ★ 仅操作传入的 guard，不自取/不释放锁 → 调用方持锁范围与原结构逐字一致。
#[inline]
fn recheck_enqueue(
    manager: &mut FutexShard,
    uaddr: &AtomicU32,
    val: u32,
    task: &Arc<TaskBlock>,
    key: FutexHashKey,
    mask: u32,
    waiter_index: usize,
    pi_target: Option<FutexHashKey>,
    registration: Arc<FutexRegistration>,
) -> Result<(), SysError> {
    if uaddr.load(Ordering::Acquire) != val {
        return Err(SysError::EAGAIN);
    }
    // ★[exec兄弟终止·阻塞前哨] 入队【前】查 pending_exit:兄弟在 exec 置标志【之后】才走到 futex wait
    //   (log20 实测 tid323/386 Intr sys98 pending_exit=true 卡死),park 前拦截返回 EINTR → syscall 边界
    //   do_exit(0)。配合"唤醒后查"(下方等待循环 step0)覆盖两种时序,兄弟不再睡满 5s 被强杀。
    if task.exit_requested() {
        return Err(SysError::EINTR);
    }
    add_awaiter(
        manager,
        task,
        key,
        mask,
        waiter_index,
        pi_target,
        registration,
    );
    Ok(())
}

fn with_readable_futex_word<R>(
    task: &Arc<TaskBlock>,
    addr: usize,
    operation: impl FnOnce(&AtomicU32) -> Result<R, SysError>,
) -> Result<R, SysError> {
    let vm_space = task.get_vm_space();
    let mut space = vm_space.lock();
    let word = UserMutPtr::new(addr as *const AtomicU32)
        .ensure_read(&mut space)
        .ok_or(SysError::EFAULT)?;
    operation(word.to_ref())
}

fn with_writable_futex_word<R>(
    task: &Arc<TaskBlock>,
    addr: usize,
    operation: impl FnOnce(&AtomicU32) -> Result<R, SysError>,
) -> Result<R, SysError> {
    let vm_space = task.get_vm_space();
    let mut space = vm_space.lock();
    let word = UserMutPtr::new(addr as *mut AtomicU32)
        .ensure_write(&mut space)
        .ok_or(SysError::EFAULT)?;
    operation(word.to_mut())
}

fn remove_waiter_everywhere(tid: Tid) -> bool {
    #[cfg(feature = "perfdiag")]
    let migration = profiled_migration_lock(crate::diag::perf::FutexMigrationOp::Remove);
    #[cfg(not(feature = "perfdiag"))]
    let migration = FUTEX_MIGRATION_LOCK.lock();
    let mut removed = false;
    let mut pi_removed = false;
    for index in 0..FUTEX_SHARDS {
        #[cfg(feature = "perfdiag")]
        {
            let mut shard =
                profiled_futex_maintenance(index, crate::diag::perf::FutexLockOp::RemoveScan);
            removed |= shard.remove_tid(tid);
            pi_removed |= shard.remove_pi_tid(tid);
        }
        #[cfg(not(feature = "perfdiag"))]
        {
            let mut shard = FUTEX_TABLE[index].lock();
            removed |= shard.remove_tid(tid);
            pi_removed |= shard.remove_pi_tid(tid);
        }
    }
    let changed = if pi_removed {
        PI_WAITING.lock().remove(&tid);
        refresh_pi_donations_locked()
    } else {
        Vec::new()
    };
    drop(migration);
    wake_priority_changes(changed);
    #[cfg(feature = "perfdiag")]
    crate::diag::perf::futex_remove_result(removed);
    removed || pi_removed
}

fn unwind_waiter_registered(
    task: &Arc<TaskBlock>,
    registration: &FutexRegistration,
    _msg: &str,
    err: SysError,
) -> SysResult {
    task.set_running();
    // 真 WAKE 已经赢得完成权时必须按成功返回；随后 syscall 边界仍会处理 pending_exit。
    if !registration.cancel() {
        return Ok(0);
    }
    remove_waiter_everywhere(task.tid());
    Err(err)
}

/// WAIT 入队后的取消守卫。系统调用 future 可能被同组 exec 在任意 Pending 点丢弃；
/// Drop 必须把尚未被真正 wake 摘除的 waiter 清走，否则它会吞掉下一次 wake(n=1)。
struct FutexWaitRegistration {
    tid: Tid,
    registration: Arc<FutexRegistration>,
    /// waitv 中一个任务同时挂在多个 key 上；其中一个被唤醒后，
    /// 其余失效兄弟仍需从各分片摘除。传统 WAIT 已由 WAKE 摘除唯一节点，
    /// 不必为热路径增加全分片扫描。
    cleanup_all: bool,
}

impl Drop for FutexWaitRegistration {
    fn drop(&mut self) {
        // FUTEX_REQUEUE 可在本任务睡眠期间把 waiter 搬到另一 key/分片；逐片清理
        // 必须与迁移本身串行，否则扫描过目标片后仍可能被搬入该片。
        let canceled_here = self.registration.cancel();
        if canceled_here || (self.cleanup_all && self.registration.winner().is_some()) {
            remove_waiter_everywhere(self.tid);
        }
    }
}

/// futex 系统调用入口。
#[allow(unused_variables)]
pub async fn sys_futex(
    uaddr: usize,
    mut futex_op: i32,
    val: u32,
    timeout: ForceSend<*const TimeSpec>, // 也可能承载 val2: u32
    uaddr2: usize,
    val3: u32,
) -> SysResult {
    sys_futex_impl(uaddr, futex_op, val, timeout, uaddr2, val3, None).await
}

async fn sys_futex_impl(
    uaddr: usize,
    mut futex_op: i32,
    val: u32,
    timeout: ForceSend<*const TimeSpec>,
    uaddr2: usize,
    val3: u32,
    restart_deadline: Option<(Option<Duration>, bool)>,
) -> SysResult {
    let original_op = futex_op;
    let is_private = futex_op & FUTEX_PRIVATE_FLAG_BITMASK != 0;
    let is_realtime = futex_op & FUTEX_CLOCK_REALTIME_BITMASK != 0;
    futex_op &= !(FUTEX_PRIVATE_FLAG_BITMASK | FUTEX_CLOCK_REALTIME_BITMASK);

    let futex_op = FutexOp::from(futex_op);
    let task = current_task().unwrap().clone();

    if is_realtime
        && !matches!(
            futex_op,
            FutexOp::WaitBitset | FutexOp::WaitRequeuePi | FutexOp::LockPi2
        )
    {
        return Err(SysError::ENOSYS);
    }

    let uaddr_va = uaddr;
    validate_futex_address(uaddr_va)?;
    let key = resolve_key(&task, uaddr_va, is_private)?;
    match futex_op {
        FutexOp::Wait | FutexOp::WaitBitset => {
            // WaitBitset 携带显式掩码（不得为 0）；普通 Wait 用「全匹配」掩码。
            let bitmask = if matches!(futex_op, FutexOp::WaitBitset) {
                if val3 == 0 {
                    return Err(SysError::EINVAL);
                }
                val3
            } else {
                FutexWaiter::FUTEX_BITSET_MATCH_ANY
            };

            // 先把超时结构按值拷入内核；绝不让 timeout 用户指针跨越睡眠。
            // Linux 对两种等待采用不同的超时 ABI：
            // - FUTEX_WAIT 的 timespec 是相对时长；
            // - FUTEX_WAIT_BITSET 的 timespec 是所选时钟上的绝对时刻。
            // CLOCK_REALTIME 只改变计时基准，不能把 Unix 纪元时间直接拿去和
            // 自启动单调时间比较。此前把所有非 realtime 超时都当相对值，同时
            // 又把 realtime 绝对值当单调值，导致 glibc 的 condvar/sem 等待被
            // 延长到数十年后，表现为 pthread_condattr_setclock/sem_init 卡死。
            let deadline = if let Some((deadline, realtime_clock)) = restart_deadline {
                deadline.map(|deadline| (deadline, realtime_clock))
            } else {
                let timeout_value = if timeout.0.is_null() {
                    None
                } else {
                    let raw = super::uaccess::read_val::<TimeSpec>(timeout.0 as usize)?;
                    if !raw.is_valid() {
                        return Err(SysError::EINVAL);
                    }
                    Some(raw)
                };
                let monotonic_now = get_current_time_duration();
                let selected_now = if is_realtime {
                    timer::get_current_realtime().into()
                } else {
                    monotonic_now
                };
                match timeout_value {
                    None => None,
                    Some(raw) => {
                        let duration: Duration = raw.into();
                        let absolute = if matches!(futex_op, FutexOp::WaitBitset) {
                            if duration <= selected_now {
                                return Err(SysError::ETIMEOUT);
                            }
                            duration
                        } else {
                            selected_now.checked_add(duration).ok_or(SysError::EINVAL)?
                        };
                        Some((absolute, is_realtime))
                    }
                }
            };

            // 原先在这里先独立 load 一次，随后入队临界区又 load 第二次；真正防丢唤醒的
            // 线性化点只有“持分片锁时比较并入队”，前一次读取不参与正确性。实际进入
            // FUTEX_WAIT 的cargo/rustc线程多数确实要睡，删掉成功路径上重复的整把vm_space锁。
            // vm_space锁先于futex分片锁，和CMP_REQUEUE保持同一全序；引用只活到闭包返回。
            let registration = Arc::new(FutexRegistration::new());
            with_readable_futex_word(&task, uaddr_va, |word| {
                #[cfg(feature = "perfdiag")]
                let mut manager = profiled_futex_shard(&key, crate::diag::perf::FutexLockOp::Wait);
                #[cfg(not(feature = "perfdiag"))]
                let mut manager = FUTEX_TABLE[futex_shard_idx(&key)].lock();
                recheck_enqueue(
                    &mut manager,
                    word,
                    val,
                    &task,
                    key,
                    bitmask,
                    0,
                    None,
                    registration.clone(),
                )
            })?;
            // 从第一次可能返回 Pending 起一直保活；正常 wake/timeout/signal 路径先行摘除后，
            // Drop 的 remove 是幂等 no-op。
            let _wait_registration = FutexWaitRegistration {
                tid: task.tid(),
                registration: registration.clone(),
                cleanup_all: false,
            };
            let timeout_ptr = timeout.0 as usize;
            let install_restart = || {
                task.install_restart_block(RestartBlock::FutexWait {
                    uaddr,
                    futex_op: original_op,
                    val,
                    timeout_ptr,
                    uaddr2,
                    val3,
                    deadline: deadline.map(|(deadline, _)| deadline),
                    realtime_clock: deadline.map_or(is_realtime, |(_, clock)| clock),
                });
            };

            // ── 唤醒判定循环 ★[丢唤醒根治] ──
            //   suspend_now(ParkOnce)/suspend_timeout 忽略 cx,【任何】一次 wake(含 preempt 的
            //   cx.waker().wake_by_ref() 抢占检查点)都会让它 Ready → 虚假唤醒。此前"唤醒即返回"会让
            //   futex WAIT 在抢占下频繁假醒空转,并与自摘除叠加出【空窗丢唤醒】:自己摘掉→真 WAKE 落空→
            //   再入队→永不唤醒(cargo/rustc 全核卡 sys98 0/237)。
            //   正解:由 registration 的原子状态区分真假。REQUEUE 会改变 key，却不会改变 registration，
            //   因此抢占造成的虚假 wake 不会把已迁移 waiter 误判成真正唤醒。
            loop {
                // 入睡前先检查一次，覆盖“入队后、第一次 await 前”发生的真 WAKE/信号/exec。
                if !registration.is_active() {
                    task.set_running();
                    return Ok(0);
                }
                if task.exit_requested() {
                    return unwind_waiter_registered(
                        &task,
                        &registration,
                        "[sys_futex] Woken by pending_exit",
                        SysError::EINTR,
                    );
                }
                if task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs)) {
                    install_restart();
                    return unwind_waiter_registered(
                        &task,
                        &registration,
                        "[sys_futex] Woken by signal",
                        SysError::EINTR,
                    );
                }
                let timed_out = match deadline {
                    None => {
                        suspend_now().await;
                        false
                    }
                    Some((dl, realtime_clock)) => {
                        let now = if realtime_clock {
                            timer::get_current_realtime().into()
                        } else {
                            get_current_time_duration()
                        };
                        if now >= dl {
                            true
                        } else {
                            suspend_timeout(&task, dl - now).await.is_zero()
                        }
                    }
                };
                // 0) ★[exec兄弟终止根治] pending_exit 置位(另一核 exec 正在终止本线程)→ 与信号同等优先:
                //    摘除自己返回 → syscall 边界(trap/mod.rs)的 pending_exit 检查执行 do_exit(0) 静默退出。
                //    否则 parked 在 futex 的兄弟走不到 trap 返回点、睡满 5s 被强杀 → IPI 风暴活锁(RV 挂死)。
                if task.exit_requested() {
                    return unwind_waiter_registered(
                        &task,
                        &registration,
                        "[sys_futex] Woken by pending_exit",
                        SysError::EINTR,
                    );
                }
                // 1) 信号优先:摘除自己并 EINTR。
                if task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs)) {
                    install_restart();
                    return unwind_waiter_registered(
                        &task,
                        &registration,
                        "[sys_futex] Woken by signal",
                        SysError::EINTR,
                    );
                }
                // 2) 真 WAKE 已通过 registration 取得完成权（无论 waiter 是否被 REQUEUE）。
                if !registration.is_active() {
                    task.set_running();
                    return Ok(0);
                }
                // 3) 仍在队列且超时到期 → 超时(摘除自己)。
                if timed_out {
                    return unwind_waiter_registered(
                        &task,
                        &registration,
                        "[sys_futex] Woken by timeout",
                        SysError::ETIMEOUT,
                    );
                }
                // 4) 仍在队列且未超时 = 虚假唤醒 → 保持入队,drop 锁后继续 re-park。
            }
        }
        FutexOp::Wake => {
            let woken = futex_wake_key(&key, val)?;
            Ok(woken)
        }
        FutexOp::Fd => Err(SysError::EINVAL),
        FutexOp::Requeue => {
            validate_futex_address(uaddr2)?;
            let target_key = resolve_key(&task, uaddr2, is_private)?;
            if target_key == key {
                return Err(SysError::EINVAL);
            }
            let requeue_limit = timeout.0 as usize;
            futex_wake_requeue(key, target_key, val, requeue_limit, None)
        }
        FutexOp::CmpRequeue => {
            validate_futex_address(uaddr2)?;
            let target_key = resolve_key(&task, uaddr2, is_private)?;
            if target_key == key {
                return Err(SysError::EINVAL);
            }
            let requeue_limit = timeout.0 as usize;
            // 比较、唤醒与搬运必须在同一个源分片临界区内完成，否则并发 WAIT/WAKE
            // 可插进窗口，产生“已唤醒却返回失败”或把新 waiter 错搬走。
            with_readable_futex_word(&task, uaddr_va, |word| {
                futex_wake_requeue(key, target_key, val, requeue_limit, Some((word, val3)))
            })
        }
        FutexOp::WakeOp => {
            let secondary_count = timeout.0 as u32;
            // val3 打包布局：[op:4][cmp:4][oparg:12][cmparg:12]，低 12 位是 cmparg。
            let [op_code, cmp_code, op_operand] =
                [(28u32, 0xF), (24, 0xF), (12, 0xFFF)].map(|(shift, mask)| (val3 >> shift) & mask);
            let cmp_operand = val3 & 0xFFF;

            // Validate the complete encoded operation before changing the
            // secondary futex word.  Returning EINVAL after a successful CAS
            // would violate Linux's failure atomicity and is observable by a
            // racing waiter.
            if !matches!(op_code & 0x7, FUTEX_OP_SET..=FUTEX_OP_XOR)
                || op_code & !(FUTEX_OP_ARG_SHIFT | 0x7) != 0
                || !matches!(
                    cmp_code,
                    FUTEX_OP_CMP_EQ
                        | FUTEX_OP_CMP_NE
                        | FUTEX_OP_CMP_LT
                        | FUTEX_OP_CMP_LE
                        | FUTEX_OP_CMP_GT
                        | FUTEX_OP_CMP_GE
                )
            {
                return Err(SysError::EINVAL);
            }

            // ARG_SHIFT 置位时操作数解释为 1<<operand，否则取字面值。
            let resolved_operand = if op_code & FUTEX_OP_ARG_SHIFT != 0 {
                1u32.checked_shl(op_operand).ok_or(SysError::EINVAL)?
            } else {
                op_operand
            };

            // 在 uaddr2 上以 CAS 应用一次原子算术；记录修改前的旧值供后续比较。
            validate_futex_address(uaddr2)?;
            let second_key = resolve_key(&task, uaddr2, is_private)?;
            let prev = with_writable_futex_word(&task, uaddr2, |word| {
                wakeop_apply(word, op_code, resolved_operand)
            })?;

            // guard 仅覆盖源键唤醒即释放：二次唤醒的 second_key 可能落在其它分片
            // （同片重入会死锁，跨片长持有则与 requeue 的双锁路径耦合锁序）。
            let woken_primary = futex_wake_key(&key, val)?;

            // 以 (prev ? cmp_operand) 的三态序关系 + 相等性派生各比较器结果。
            let ordering = prev.cmp(&cmp_operand);
            let cmp_passed = match cmp_code {
                FUTEX_OP_CMP_LT => ordering.is_lt(),
                FUTEX_OP_CMP_LE => ordering.is_le(),
                FUTEX_OP_CMP_GT => ordering.is_gt(),
                FUTEX_OP_CMP_GE => ordering.is_ge(),
                FUTEX_OP_CMP_NE => ordering.is_ne(),
                FUTEX_OP_CMP_EQ => ordering.is_eq(),
                _ => unreachable!("FUTEX_WAKE_OP comparator was prevalidated"),
            };

            let woken_secondary = if cmp_passed {
                // uaddr2 上尚无等待者属正常情形，按 Linux 语义计 0，不上抛 EINVAL。
                futex_wake_key(&second_key, secondary_count)?
            } else {
                0
            };

            Ok(woken_primary + woken_secondary)
        }
        FutexOp::WakeBitset => {
            if val3 == 0 {
                return Err(SysError::EINVAL);
            }
            futex_wake_bitset_key(&key, val, val3)
        }
        FutexOp::LockPi | FutexOp::LockPi2 => {
            let realtime = if matches!(futex_op, FutexOp::LockPi) {
                true
            } else {
                is_realtime
            };
            let deadline = parse_pi_deadline(timeout, realtime)?;
            lock_pi(task, key, uaddr_va, false, deadline).await
        }
        FutexOp::TryLockPi => lock_pi(task, key, uaddr_va, true, None).await,
        FutexOp::UnlockPi => {
            with_writable_futex_word(&task, uaddr_va, |word| unlock_pi(&task, key, word))
        }
        FutexOp::WaitRequeuePi => {
            validate_futex_address(uaddr2)?;
            let target = resolve_key(&task, uaddr2, is_private)?;
            if target == key {
                return Err(SysError::EINVAL);
            }
            let deadline = parse_pi_deadline(timeout, is_realtime)?;
            wait_requeue_pi(task, key, target, uaddr_va, val, deadline).await
        }
        FutexOp::CmpRequeuePi => {
            if is_realtime || val != 1 {
                return Err(SysError::EINVAL);
            }
            validate_futex_address(uaddr2)?;
            let target = resolve_key(&task, uaddr2, is_private)?;
            if target == key {
                return Err(SysError::EINVAL);
            }
            let max_requeue = (timeout.0 as usize)
                .checked_add(1)
                .ok_or(SysError::EINVAL)?;
            let vm_space = task.get_vm_space();
            let mut space = vm_space.lock();
            let source_word = UserMutPtr::new(uaddr_va as *const AtomicU32)
                .ensure_read(&mut space)
                .ok_or(SysError::EFAULT)?;
            let target_word = UserMutPtr::new(uaddr2 as *mut AtomicU32)
                .ensure_write(&mut space)
                .ok_or(SysError::EFAULT)?;
            cmp_requeue_pi(
                &task,
                key,
                target,
                source_word.to_ref(),
                target_word.to_ref(),
                val3,
                max_requeue,
            )
        }
        _ => {
            log::warn!("unimplemented futexop {:?}", futex_op);
            Err(SysError::EINVAL)
        }
    }
}

pub(crate) async fn restart_futex_wait(
    uaddr: usize,
    futex_op: i32,
    val: u32,
    timeout_ptr: usize,
    uaddr2: usize,
    val3: u32,
    deadline: Option<Duration>,
    realtime_clock: bool,
) -> SysResult {
    sys_futex_impl(
        uaddr,
        futex_op,
        val,
        ForceSend(timeout_ptr as *const TimeSpec),
        uaddr2,
        val3,
        Some((deadline, realtime_clock)),
    )
    .await
}

// -----------------------------------------------------------------------------
// futex2 ABI (Linux generic syscall numbers 449/454/455/456)
// -----------------------------------------------------------------------------

const FUTEX2_SIZE_MASK: u32 = 0x03;
const FUTEX2_SIZE_U32: u32 = 0x02;
const FUTEX2_NUMA: u32 = 0x04;
const FUTEX2_MPOL: u32 = 0x08;
const FUTEX2_PRIVATE: u32 = 0x80;
const FUTEX2_VALID_MASK: u32 = FUTEX2_SIZE_MASK | FUTEX2_NUMA | FUTEX2_MPOL | FUTEX2_PRIVATE;
const FUTEX_WAITV_MAX: usize = 128;

/// Linux UAPI `struct futex_waitv`。`futex_requeue` 也以长度 2 的该数组
/// 表达源 futex 与目标 futex。
#[derive(Clone, Copy)]
#[repr(C)]
pub struct FutexWaitV {
    val: u64,
    uaddr: u64,
    flags: u32,
    reserved: u32,
}

struct PreparedFutexWait {
    addr: usize,
    key: FutexHashKey,
    expected: u32,
    index: usize,
}

/// 当前后端与 Linux 一样只实现 32-bit futex word。NUMA/MPOL 会改变
/// futex 存储布局和 key 生成规则，在没有对应内存策略实现时不得
/// 伪造成功。未知位、非 U32 尺寸以及 NUMA/MPOL 都明确 EINVAL。
fn parse_futex2_flags(flags: u32) -> Result<bool, SysError> {
    if flags & !FUTEX2_VALID_MASK != 0
        || flags & FUTEX2_SIZE_MASK != FUTEX2_SIZE_U32
        || flags & (FUTEX2_NUMA | FUTEX2_MPOL) != 0
    {
        return Err(SysError::EINVAL);
    }
    Ok(flags & FUTEX2_PRIVATE != 0)
}

fn prepare_futex2_wait(
    task: &Arc<TaskBlock>,
    waiter: FutexWaitV,
    index: usize,
) -> Result<PreparedFutexWait, SysError> {
    if waiter.reserved != 0 || waiter.val > u32::MAX as u64 {
        return Err(SysError::EINVAL);
    }
    let private = parse_futex2_flags(waiter.flags)?;
    let addr = usize::try_from(waiter.uaddr).map_err(|_| SysError::EFAULT)?;
    validate_futex_address(addr)?;
    Ok(PreparedFutexWait {
        addr,
        key: resolve_key(task, addr, private)?,
        expected: waiter.val as u32,
        index,
    })
}

/// futex2 超时一律是指定时钟上的绝对时刻。用户 timespec 在任务
/// 可能休眠前按值拷入，内核不持有跨 await 的用户指针。
fn parse_futex2_deadline(
    timeout: usize,
    clockid: usize,
) -> Result<Option<(Duration, bool)>, SysError> {
    if timeout == 0 {
        return Ok(None);
    }
    let realtime = match clockid {
        crate::timer::clock::CLOCK_MONOTONIC => false,
        crate::timer::clock::CLOCK_REALTIME => true,
        _ => return Err(SysError::EINVAL),
    };
    let raw = super::uaccess::read_val::<TimeSpec>(timeout)?;
    if !raw.is_valid() {
        return Err(SysError::EINVAL);
    }
    let deadline: Duration = raw.into();
    let now = if realtime {
        timer::get_current_realtime().into()
    } else {
        get_current_time_duration()
    };
    if deadline <= now {
        return Err(SysError::ETIMEOUT);
    }
    Ok(Some((deadline, realtime)))
}

fn futex2_finish_or_error(
    task: &Arc<TaskBlock>,
    registration: &FutexRegistration,
    err: SysError,
) -> SysResult {
    task.set_running();
    if registration.cancel() {
        remove_waiter_everywhere(task.tid());
        Err(err)
    } else if let Some(index) = registration.winner() {
        Ok(index as isize)
    } else {
        Err(err)
    }
}

async fn futex2_wait_prepared(
    task: Arc<TaskBlock>,
    waits: Vec<PreparedFutexWait>,
    deadline: Option<(Duration, bool)>,
) -> SysResult {
    let registration = Arc::new(FutexRegistration::new());
    // 从第一个队列可见起就必须具备异常展开能力：后续地址校验
    // 或二次查值失败时，Drop 会清理已经入队的前缀。
    let _wait_registration = FutexWaitRegistration {
        tid: task.tid(),
        registration: registration.clone(),
        cleanup_all: true,
    };

    for wait in &waits {
        let enqueue_result = with_readable_futex_word(&task, wait.addr, |word| {
            #[cfg(feature = "perfdiag")]
            let mut manager = profiled_futex_shard(&wait.key, crate::diag::perf::FutexLockOp::Wait);
            #[cfg(not(feature = "perfdiag"))]
            let mut manager = FUTEX_TABLE[futex_shard_idx(&wait.key)].lock();
            recheck_enqueue(
                &mut manager,
                word,
                wait.expected,
                &task,
                wait.key,
                FutexWaiter::FUTEX_BITSET_MATCH_ANY,
                wait.index,
                None,
                registration.clone(),
            )
        });
        if let Err(err) = enqueue_result {
            return futex2_finish_or_error(&task, &registration, err);
        }
        // 前一个 key 可能在我们登记后立即被唤醒；不再继续挂入
        // 无效兄弟。Drop 会扫除已登记的其余节点。
        if !registration.is_active() {
            task.set_running();
            return Ok(registration.winner().unwrap() as isize);
        }
    }

    loop {
        if let Some(index) = registration.winner() {
            task.set_running();
            return Ok(index as isize);
        }
        if task.exit_requested() {
            return futex2_finish_or_error(&task, &registration, SysError::EINTR);
        }
        if task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs)) {
            return futex2_finish_or_error(&task, &registration, SysError::EINTR);
        }

        let timed_out = match deadline {
            None => {
                suspend_now().await;
                false
            }
            Some((absolute, realtime)) => {
                let now = if realtime {
                    timer::get_current_realtime().into()
                } else {
                    get_current_time_duration()
                };
                if now >= absolute {
                    true
                } else {
                    suspend_timeout(&task, absolute - now).await.is_zero()
                }
            }
        };

        if task.exit_requested()
            || task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs))
        {
            return futex2_finish_or_error(&task, &registration, SysError::EINTR);
        }
        if let Some(index) = registration.winner() {
            task.set_running();
            return Ok(index as isize);
        }
        if timed_out {
            return futex2_finish_or_error(&task, &registration, SysError::ETIMEOUT);
        }
        // 执行器抢占或无关 waker 造成的虚假唤醒：registration 仍 ACTIVE，
        // waiter 也仍在各自队列中，直接重新 park。
    }
}

/// `futex_waitv(2)`：原子等待最多 128 个 32-bit futex，返回真正
/// 唤醒的用户数组下标。
pub async fn sys_futex_waitv(
    waiters: usize,
    nr_futexes: usize,
    flags: u32,
    timeout: usize,
    clockid: usize,
) -> SysResult {
    if flags != 0 || waiters == 0 || nr_futexes == 0 || nr_futexes > FUTEX_WAITV_MAX {
        return Err(SysError::EINVAL);
    }
    let deadline = parse_futex2_deadline(timeout, clockid)?;
    let user = super::uaccess::reader_slice::<FutexWaitV>(waiters, nr_futexes)?;
    let task = current_task().unwrap().clone();
    let mut prepared = Vec::new();
    prepared
        .try_reserve_exact(nr_futexes)
        .map_err(|_| SysError::ENOMEM)?;
    for (index, waiter) in user.to_ref().iter().copied().enumerate() {
        prepared.push(prepare_futex2_wait(&task, waiter, index)?);
    }
    drop(user);
    futex2_wait_prepared(task, prepared, deadline).await
}

/// `futex_wait(2)`：Futex2 单地址绝对超时等待。
pub async fn sys_futex_wait(
    uaddr: usize,
    val: u64,
    mask: u64,
    flags: u32,
    timeout: usize,
    clockid: usize,
) -> SysResult {
    if val > u32::MAX as u64 || mask == 0 || mask > u32::MAX as u64 {
        return Err(SysError::EINVAL);
    }
    let private = parse_futex2_flags(flags)?;
    validate_futex_address(uaddr)?;
    let deadline = parse_futex2_deadline(timeout, clockid)?;
    let task = current_task().unwrap().clone();
    let wait = PreparedFutexWait {
        addr: uaddr,
        key: resolve_key(&task, uaddr, private)?,
        expected: val as u32,
        index: 0,
    };
    // 单地址 Futex2 也使用统一多等待完成器；其返回下标固定为 0。
    // mask 需要参与 WAKE 匹配，因此单独入队而不走 MATCH_ANY 快捷路径。
    let registration = Arc::new(FutexRegistration::new());
    let _wait_registration = FutexWaitRegistration {
        tid: task.tid(),
        registration: registration.clone(),
        cleanup_all: false,
    };
    with_readable_futex_word(&task, wait.addr, |word| {
        #[cfg(feature = "perfdiag")]
        let mut manager = profiled_futex_shard(&wait.key, crate::diag::perf::FutexLockOp::Wait);
        #[cfg(not(feature = "perfdiag"))]
        let mut manager = FUTEX_TABLE[futex_shard_idx(&wait.key)].lock();
        recheck_enqueue(
            &mut manager,
            word,
            wait.expected,
            &task,
            wait.key,
            mask as u32,
            0,
            None,
            registration.clone(),
        )
    })?;
    loop {
        if registration.winner().is_some() {
            task.set_running();
            return Ok(0);
        }
        if task.exit_requested()
            || task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs))
        {
            return futex2_finish_or_error(&task, &registration, SysError::EINTR).map(|_| 0);
        }
        let timed_out = match deadline {
            None => {
                suspend_now().await;
                false
            }
            Some((absolute, realtime)) => {
                let now = if realtime {
                    timer::get_current_realtime().into()
                } else {
                    get_current_time_duration()
                };
                if now >= absolute {
                    true
                } else {
                    suspend_timeout(&task, absolute - now).await.is_zero()
                }
            }
        };
        if task.exit_requested()
            || task.with_sig_manager(|sig| sig.has_actionable_pending(sig.blocked_sigs))
        {
            return futex2_finish_or_error(&task, &registration, SysError::EINTR).map(|_| 0);
        }
        if registration.winner().is_some() {
            task.set_running();
            return Ok(0);
        }
        if timed_out {
            return futex2_finish_or_error(&task, &registration, SysError::ETIMEOUT).map(|_| 0);
        }
    }
}

/// `futex_wake(2)`：与传统 `FUTEX_WAKE_BITSET` 语义一致。
pub fn sys_futex_wake(uaddr: usize, mask: u64, nr: i32, flags: u32) -> SysResult {
    if nr < 0 || mask == 0 || mask > u32::MAX as u64 {
        return Err(SysError::EINVAL);
    }
    let private = parse_futex2_flags(flags)?;
    validate_futex_address(uaddr)?;
    let task = current_task().unwrap().clone();
    let key = resolve_key(&task, uaddr, private)?;
    futex_wake_bitset_key(&key, nr as u32, mask as u32)
}

/// `futex_requeue(2)`：源结构的 `val` 是比较值；源/目标 flags 必须
/// 完全相同，比较、唤醒与迁移在已有的分片锁事务内线性化。
pub fn sys_futex_requeue(waiters: usize, flags: u32, nr_wake: i32, nr_requeue: i32) -> SysResult {
    if waiters == 0 || flags != 0 || nr_wake < 0 || nr_requeue < 0 {
        return Err(SysError::EINVAL);
    }
    let pair = super::uaccess::reader_slice::<FutexWaitV>(waiters, 2)?;
    let source = pair.to_ref()[0];
    let target = pair.to_ref()[1];
    drop(pair);
    if source.reserved != 0
        || target.reserved != 0
        || source.flags != target.flags
        || source.val > u32::MAX as u64
        || target.val > u32::MAX as u64
    {
        return Err(SysError::EINVAL);
    }
    let private = parse_futex2_flags(source.flags)?;
    let source_addr = usize::try_from(source.uaddr).map_err(|_| SysError::EFAULT)?;
    let target_addr = usize::try_from(target.uaddr).map_err(|_| SysError::EFAULT)?;
    validate_futex_address(source_addr)?;
    validate_futex_address(target_addr)?;
    let task = current_task().unwrap().clone();
    let source_key = resolve_key(&task, source_addr, private)?;
    let target_key = resolve_key(&task, target_addr, private)?;
    if source_key == target_key {
        return Err(SysError::EINVAL);
    }
    with_readable_futex_word(&task, source_addr, |word| {
        futex_wake_requeue(
            source_key,
            target_key,
            nr_wake as u32,
            nr_requeue as usize,
            Some((word, source.val as u32)),
        )
    })
}

/// FUTEX_WAKE_OP 的第一步：在 `cell` 上自旋 CAS 应用一次原子算术运算，
/// 返回被覆写之前的旧值（供调用方做比较器判定）。自旋过久则以 EBUSY 失败。
fn wakeop_apply(cell: &AtomicU32, op_code: u32, operand: u32) -> Result<u32, SysError> {
    let mut prev = cell.load(Ordering::Acquire);
    let mut spins = 0u32;
    loop {
        let next = match op_code & 0x7 {
            FUTEX_OP_SET => operand,
            FUTEX_OP_ADD => prev.wrapping_add(operand),
            FUTEX_OP_OR => prev | operand,
            FUTEX_OP_ANDN => prev & !operand,
            FUTEX_OP_XOR => prev ^ operand,
            _ => return Err(SysError::EINVAL),
        };
        match cell.compare_exchange(prev, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return Ok(prev),
            Err(observed) => prev = observed,
        }
        if spins > 100000 {
            log::warn!("[sys_futex] cas busy");
            return Err(SysError::EBUSY);
        }
        spins += 1;
    }
}

/// futex 操作类型。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FutexOp {
    /// 调用方被唤醒时返回 0。需要注意：无关代码若曾经复用过同一 futex 字所在的
    /// 内存地址（例如某些基于 futex 实现的 Pthreads 互斥锁），也可能在特定情况下
    /// 触发唤醒。因此调用方应始终保守地把返回 0 当作可能的虚假唤醒，并依据 futex
    /// 字的取值（即用户态自己的同步约定）来判断是否需要继续阻塞。
    Wait = 0,
    /// 返回被唤醒的等待者数量。
    Wake = 1,
    /// 返回与该 futex 关联的新文件描述符。
    Fd = 2,
    /// 返回被唤醒的等待者数量。
    Requeue = 3,
    /// 先检查 uaddr 处是否仍为 `val3`；若不是则以 EAGAIN 失败。否则最多唤醒
    /// `val` 个在 uaddr 上等待的等待者；若等待者超过 `val`，多出的部分会从源
    /// futex（uaddr）的等待队列移到目标 futex（uaddr2）的等待队列，`val2`
    /// 给出迁移到 uaddr2 的等待者数量上限。
    CmpRequeue = 4,
    ///
    WakeOp = 5,
    ///
    LockPi = 6,
    ///
    UnlockPi = 7,
    ///
    TryLockPi = 8,
    ///
    WaitBitset = 9,
    ///
    WakeBitset = 10,
    ///
    WaitRequeuePi = 11,
    ///
    CmpRequeuePi = 12,
    /// Linux 5.14+: PI lock with an absolute timeout and selectable clock.
    LockPi2 = 13,
    ///
    Undefined = 14,
}

const FUTEX_PRIVATE_FLAG_BITMASK: i32 = 0x80;
const FUTEX_CLOCK_REALTIME_BITMASK: i32 = 0x100;

impl From<i32> for FutexOp {
    fn from(raw: i32) -> Self {
        const TABLE: [FutexOp; 14] = [
            FutexOp::Wait,
            FutexOp::Wake,
            FutexOp::Fd,
            FutexOp::Requeue,
            FutexOp::CmpRequeue,
            FutexOp::WakeOp,
            FutexOp::LockPi,
            FutexOp::UnlockPi,
            FutexOp::TryLockPi,
            FutexOp::WaitBitset,
            FutexOp::WakeBitset,
            FutexOp::WaitRequeuePi,
            FutexOp::CmpRequeuePi,
            FutexOp::LockPi2,
        ];
        usize::try_from(raw)
            .ok()
            .and_then(|idx| TABLE.get(idx).copied())
            .unwrap_or(FutexOp::Undefined)
    }
}

/// 用于在哈希表中区分各 futex 的键。
#[allow(missing_docs, unused)]
#[derive(Debug, Hash, PartialEq, PartialOrd, Eq, Copy, Clone)]
pub enum FutexHashKey {
    Shared { paddr: PhysAddr },
    Private { mm: usize, vaddr: VirtAddr },
}

// ═══════════════════════════════════════════════════════════════════
// ★ 多核优化：futex 单一全局锁 → 按 key 分片(N 片各一把锁)。
//   原 `FUTEX_MANAGER: SpinNoIrqLock<单 HashMap>`，所有核的 pthread mutex/cond/rwlock 争用全排队。
//   现按 FutexHashKey 哈希(复用 XorHasher)路由到 FUTEX_SHARDS 片，每片各自一把 SpinNoIrqLock。
//   ★ 关键：保持 futex 原子性——`futex_shard(&key)` 返回该 key 所属【片的锁 guard】，WAIT 路径在
//     同一 guard 内完成"二次查值 + add_awaiter"，同 key 的并发 WAKE 锁同一片 → 不丢唤醒。
//   CacheAligned 消除相邻片伪共享；const 数组初始化、无运行时 init。
// ═══════════════════════════════════════════════════════════════════
const FUTEX_SHARDS: usize = 8; // 2 的幂，便于 & 掩码

/// 按 key 哈希定位分片下标（复用现有 XorHasher）。
#[inline]
fn futex_shard_idx(key: &FutexHashKey) -> usize {
    futex_shard_route(key).0
}

#[inline]
fn futex_shard_route(key: &FutexHashKey) -> (usize, u64) {
    let mut h = XorHasher { res: 114514 };
    key.hash(&mut h);
    let hash = h.finish();
    ((hash as usize) & (FUTEX_SHARDS - 1), hash)
}

/// 全局 futex 分片表：每片一把锁 + 一张 HashMap。
static FUTEX_TABLE: [CacheAligned<SpinNoIrqLock<FutexShard>>; FUTEX_SHARDS] =
    [const { CacheAligned::new(SpinNoIrqLock::new(FutexShard::new())) }; FUTEX_SHARDS];

/// 只串行化跨分片 waiter 迁移与取消扫描；普通 WAIT/WAKE 热路径不获取此锁。
static FUTEX_MIGRATION_LOCK: SpinNoIrqLock<()> = SpinNoIrqLock::new(());

/// PI dependency graph.  Every mutation is additionally serialized by
/// `FUTEX_MIGRATION_LOCK`; the small lock only makes that invariant explicit
/// to the type system and keeps diagnostic readers honest.
static PI_WAITING: SpinNoIrqLock<BTreeMap<Tid, FutexHashKey>> = SpinNoIrqLock::new(BTreeMap::new());
static PI_BOOSTED: SpinNoIrqLock<BTreeSet<Tid>> = SpinNoIrqLock::new(BTreeSet::new());

#[cfg(feature = "perfdiag")]
struct ProfiledFutexGuard<'a> {
    guard: Option<MutexGuard<'a, FutexShard, SpinNoIrq>>,
    probe: crate::diag::perf::FutexLockProbe,
}

#[cfg(feature = "perfdiag")]
impl Deref for ProfiledFutexGuard<'_> {
    type Target = FutexShard;

    fn deref(&self) -> &Self::Target {
        self.guard.as_ref().unwrap()
    }
}

#[cfg(feature = "perfdiag")]
impl DerefMut for ProfiledFutexGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.as_mut().unwrap()
    }
}

#[cfg(feature = "perfdiag")]
impl Drop for ProfiledFutexGuard<'_> {
    fn drop(&mut self) {
        crate::diag::perf::futex_lock_releasing(&self.probe);
        drop(self.guard.take());
    }
}

#[cfg(feature = "perfdiag")]
fn profiled_futex_shard(
    key: &FutexHashKey,
    op: crate::diag::perf::FutexLockOp,
) -> ProfiledFutexGuard<'static> {
    let (shard, hash) = futex_shard_route(key);
    profiled_futex_shard_at(shard, Some(hash), op)
}

#[cfg(feature = "perfdiag")]
fn profiled_futex_shard_at(
    shard: usize,
    active_key: Option<u64>,
    op: crate::diag::perf::FutexLockOp,
) -> ProfiledFutexGuard<'static> {
    let mut probe = crate::diag::perf::futex_lock_begin(op, shard);
    // 采样调用先做一次与业务锁完全相同的权威 CAS。成功说明首次尝试
    // 无 holder；失败后立刻读取 active，关系才对应真正阻塞过本调用的
    // 那个线性化点。未采样调用不增加额外 CAS。
    let guard = if crate::diag::perf::futex_lock_is_sampled(&probe) {
        match FUTEX_TABLE[shard].try_lock() {
            Some(guard) => guard,
            None => {
                crate::diag::perf::futex_lock_observe_holder(&mut probe, active_key);
                FUTEX_TABLE[shard].lock()
            }
        }
    } else {
        FUTEX_TABLE[shard].lock()
    };
    crate::diag::perf::futex_lock_acquired(&mut probe, active_key);
    ProfiledFutexGuard {
        guard: Some(guard),
        probe,
    }
}

#[cfg(feature = "perfdiag")]
fn profiled_futex_maintenance(
    shard: usize,
    op: crate::diag::perf::FutexLockOp,
) -> ProfiledFutexGuard<'static> {
    profiled_futex_shard_at(shard, None, op)
}

#[cfg(feature = "perfdiag")]
struct ProfiledMigrationGuard {
    guard: Option<MutexGuard<'static, (), SpinNoIrq>>,
    probe: Option<crate::diag::perf::FutexMigrationProbe>,
}

#[cfg(feature = "perfdiag")]
impl Drop for ProfiledMigrationGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        crate::diag::perf::futex_migration_finish(self.probe.take().unwrap());
    }
}

#[cfg(feature = "perfdiag")]
fn profiled_migration_lock(op: crate::diag::perf::FutexMigrationOp) -> ProfiledMigrationGuard {
    let mut probe = crate::diag::perf::futex_migration_begin(op);
    let guard = FUTEX_MIGRATION_LOCK.lock();
    crate::diag::perf::futex_migration_acquired(&mut probe);
    ProfiledMigrationGuard {
        guard: Some(guard),
        probe: Some(probe),
    }
}

#[inline]
fn pi_waiter_precedes(left: Tid, right: Tid) -> bool {
    let left_task = TASK_MANAGER.get_task(left);
    let right_task = TASK_MANAGER.get_task(right);
    let left_rank = left_task
        .as_ref()
        .map(|task| (task.effective_rt_priority(), task.effective_priority()))
        .unwrap_or((0, i32::MAX));
    let right_rank = right_task
        .as_ref()
        .map(|task| (task.effective_rt_priority(), task.effective_priority()))
        .unwrap_or((0, i32::MAX));
    left_rank.0 > right_rank.0 || (left_rank.0 == right_rank.0 && left_rank.1 < right_rank.1)
}

fn pi_best_waiter(queue: &VecDeque<PiWaiter>) -> Option<usize> {
    let mut best = None;
    for (index, waiter) in queue.iter().enumerate() {
        if !waiter.registration.is_active() {
            continue;
        }
        if best.map_or(true, |old| pi_waiter_precedes(waiter.tid, queue[old].tid)) {
            best = Some(index);
        }
    }
    best
}

/// Recompute the complete PI donation graph after a graph mutation.  The
/// migration lock is held by every caller, so scanning one shard at a time is
/// a coherent snapshot without ever holding two ordinary futex shard locks.
/// Repeated relaxation propagates a high-priority waiter through an arbitrary
/// acyclic rt-mutex dependency chain.
fn refresh_pi_donations_locked() -> Vec<Arc<TaskBlock>> {
    let mut edges = Vec::new();
    let mut owners = BTreeSet::new();
    for shard in &FUTEX_TABLE {
        let guard = shard.lock();
        for state in guard.pi.values() {
            for waiter in &state.waiters {
                if waiter.registration.is_active() {
                    edges.push((state.owner_tid, waiter.tid));
                    owners.insert(state.owner_tid);
                }
            }
        }
    }

    let mut changed = Vec::new();
    let mut previously_boosted = PI_BOOSTED.lock();
    let mut reset = previously_boosted.clone();
    reset.extend(owners.iter().copied());
    for tid in reset {
        if let Some(task) = TASK_MANAGER.get_task(tid) {
            if task.set_pi_priority(0, i32::MAX) {
                changed.push(task);
            }
        }
    }

    for _ in 0..=edges.len() {
        let mut donations: BTreeMap<Tid, (u8, i32)> = BTreeMap::new();
        for &(owner, waiter) in &edges {
            let Some(waiter) = TASK_MANAGER.get_task(waiter) else {
                continue;
            };
            let rank = (waiter.effective_rt_priority(), waiter.effective_priority());
            donations
                .entry(owner)
                .and_modify(|best| {
                    best.0 = best.0.max(rank.0);
                    best.1 = best.1.min(rank.1);
                })
                .or_insert(rank);
        }
        let mut any = false;
        for (&owner, &(rt, nice)) in &donations {
            if let Some(task) = TASK_MANAGER.get_task(owner) {
                if task.set_pi_priority(rt, nice) {
                    any = true;
                    changed.push(task);
                }
            }
        }
        if !any {
            break;
        }
    }
    *previously_boosted = owners;
    changed
}

fn wake_priority_changes(tasks: Vec<Arc<TaskBlock>>) {
    for task in tasks {
        task.wake();
    }
}

/// Check waiter -> owner dependency before publishing it.  An owner can itself
/// be blocked on another PI futex; following that chain catches both direct
/// recursive locking and longer ABBA cycles.
fn pi_would_deadlock(waiter: Tid, mut owner: Tid) -> bool {
    for _ in 0..=TASK_MANAGER.task_count() {
        if owner == waiter {
            return true;
        }
        let next_key = { PI_WAITING.lock().get(&owner).copied() };
        let Some(next_key) = next_key else {
            return false;
        };
        let shard = FUTEX_TABLE[futex_shard_idx(&next_key)].lock();
        let Some(state) = shard.pi.get(&next_key) else {
            return false;
        };
        owner = state.owner_tid;
    }
    true
}

fn pi_graph_snapshot_locked() -> (
    BTreeMap<Tid, FutexHashKey>,
    HashMap<FutexHashKey, Tid, FutexHashKeyBuilder>,
) {
    let waiting = PI_WAITING.lock().clone();
    let mut owners = HashMap::with_hasher(FutexHashKeyBuilder);
    for shard in &FUTEX_TABLE {
        let guard = shard.lock();
        for (key, state) in &guard.pi {
            owners.insert(*key, state.owner_tid);
        }
    }
    (waiting, owners)
}

fn pi_would_deadlock_in_snapshot(
    waiter: Tid,
    mut owner: Tid,
    waiting: &BTreeMap<Tid, FutexHashKey>,
    owners: &HashMap<FutexHashKey, Tid, FutexHashKeyBuilder>,
) -> bool {
    for _ in 0..=waiting.len() {
        if owner == waiter {
            return true;
        }
        let Some(key) = waiting.get(&owner) else {
            return false;
        };
        let Some(next_owner) = owners.get(key) else {
            return false;
        };
        owner = *next_owner;
    }
    true
}

fn remove_pi_waiter(tid: Tid) {
    let migration = FUTEX_MIGRATION_LOCK.lock();
    PI_WAITING.lock().remove(&tid);
    for shard in &FUTEX_TABLE {
        let mut guard = shard.lock();
        for state in guard.pi.values_mut() {
            state.waiters.retain(|waiter| waiter.tid != tid);
        }
    }
    let changed = refresh_pi_donations_locked();
    drop(migration);
    wake_priority_changes(changed);
}

struct PiWaitRegistration {
    tid: Tid,
    registration: Arc<FutexRegistration>,
}

impl Drop for PiWaitRegistration {
    fn drop(&mut self) {
        if self.registration.cancel() {
            remove_pi_waiter(self.tid);
        }
    }
}

fn enqueue_pi_lock(
    task: &Arc<TaskBlock>,
    key: FutexHashKey,
    word: &AtomicU32,
    try_only: bool,
) -> Result<Option<Arc<FutexRegistration>>, SysError> {
    let tid = task.tid();
    let visible_tid = task.namespace_tid();
    if visible_tid > FUTEX_TID_MASK as usize {
        return Err(SysError::EOVERFLOW);
    }
    let migration = FUTEX_MIGRATION_LOCK.lock();
    loop {
        let observed = word.load(Ordering::Acquire);
        let visible_owner = (observed & FUTEX_TID_MASK) as Tid;
        if visible_owner == 0 {
            let acquired = (visible_tid as u32) | (observed & FUTEX_OWNER_DIED);
            if word
                .compare_exchange(observed, acquired, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            PI_WAITING.lock().remove(&tid);
            let mut shard = FUTEX_TABLE[futex_shard_idx(&key)].lock();
            if let Some(state) = shard.pi.get_mut(&key) {
                state.owner_tid = tid;
                if state.waiters.is_empty() {
                    shard.pi.remove(&key);
                }
            }
            drop(shard);
            let changed = refresh_pi_donations_locked();
            drop(migration);
            wake_priority_changes(changed);
            return Ok(None);
        }
        let owner = task
            .resolve_namespace_pid(visible_owner)
            .ok_or(SysError::ESRCH)?;
        if owner == tid {
            return Err(SysError::EDEADLK);
        }
        if try_only {
            return Err(SysError::EAGAIN);
        }
        if TASK_MANAGER.get_task(owner).is_none() && observed & FUTEX_OWNER_DIED == 0 {
            return Err(SysError::ESRCH);
        }
        if pi_would_deadlock(tid, owner) {
            return Err(SysError::EDEADLK);
        }
        if observed & FUTEX_WAITERS == 0
            && word
                .compare_exchange(
                    observed,
                    observed | FUTEX_WAITERS,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
        {
            continue;
        }

        let registration = Arc::new(FutexRegistration::new());
        task.set_interruptable();
        task.set_wake_up_sigs(task.with_sig_manager(|signals| !signals.blocked_sigs));
        let waiter = PiWaiter {
            tid,
            waker: task
                .waker()
                .expect("running task entering FUTEX_LOCK_PI has no waker"),
            registration: registration.clone(),
        };
        PI_WAITING.lock().insert(tid, key);
        let mut shard = FUTEX_TABLE[futex_shard_idx(&key)].lock();
        let state = shard.pi.entry(key).or_insert_with(|| PiState {
            owner_tid: owner,
            waiters: VecDeque::new(),
        });
        if state.owner_tid != owner {
            assert!(
                state.waiters.is_empty(),
                "PI futex owner changed while waiters remained queued"
            );
            state.owner_tid = owner;
        }
        if state.waiters.iter().any(|waiter| waiter.tid == tid) {
            return Err(SysError::EDEADLK);
        }
        state.waiters.push_back(waiter);
        drop(shard);
        let changed = refresh_pi_donations_locked();
        drop(migration);
        wake_priority_changes(changed);
        return Ok(Some(registration));
    }
}

fn unlock_pi(task: &Arc<TaskBlock>, key: FutexHashKey, word: &AtomicU32) -> SysResult {
    let tid = task.tid();
    let visible_tid = task.namespace_tid();
    let migration = FUTEX_MIGRATION_LOCK.lock();
    let observed = word.load(Ordering::Acquire);
    if (observed & FUTEX_TID_MASK) as usize != visible_tid {
        return Err(SysError::EPERM);
    }

    let mut shard = FUTEX_TABLE[futex_shard_idx(&key)].lock();
    let mut selected = None;
    let mut selected_tid = None;
    let mut remove_state = false;
    if let Some(state) = shard.pi.get_mut(&key) {
        state
            .waiters
            .retain(|waiter| waiter.registration.is_active());
        let waiter = loop {
            let Some(index) = pi_best_waiter(&state.waiters) else {
                break None;
            };
            let waiter = state.waiters.remove(index).unwrap();
            if waiter.registration.claim() {
                break Some(waiter);
            }
        };
        if let Some(waiter) = waiter {
            let remaining = state
                .waiters
                .iter()
                .any(|waiter| waiter.registration.is_active());
            let next_visible = TASK_MANAGER
                .get_task(waiter.tid)
                .map(|next| next.namespace_tid())
                .ok_or(SysError::ESRCH)?;
            let next_word = (next_visible as u32)
                | (observed & FUTEX_OWNER_DIED)
                | if remaining { FUTEX_WAITERS } else { 0 };
            if word
                .compare_exchange(observed, next_word, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                waiter.registration.abort_claim();
                state.waiters.push_front(waiter);
                return Err(SysError::EAGAIN);
            }
            state.owner_tid = waiter.tid;
            selected_tid = Some(waiter.tid);
            waiter.registration.publish_claim(0);
            selected = Some(waiter.waker);
        } else {
            remove_state = true;
            word.compare_exchange(observed, 0, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| SysError::EAGAIN)?;
        }
    } else {
        word.compare_exchange(observed, 0, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| SysError::EAGAIN)?;
    }
    if remove_state {
        shard.pi.remove(&key);
    }
    drop(shard);
    if let Some(tid) = selected_tid {
        PI_WAITING.lock().remove(&tid);
    }
    let changed = refresh_pi_donations_locked();
    drop(migration);
    wake_priority_changes(changed);
    if let Some(waker) = selected {
        waker.wake();
    }
    Ok(0)
}

/// Robust-list handoff for a dying PI owner.  The user word transition and PI
/// queue ownership transfer are serialized with every LOCK/UNLOCK_PI path.
pub(crate) fn futex_pi_owner_died(
    private_key: FutexHashKey,
    shared_key: Option<FutexHashKey>,
    word: &AtomicU32,
    dead_tid: Tid,
    dead_visible_tid: Tid,
) -> Result<(), SysError> {
    let migration = FUTEX_MIGRATION_LOCK.lock();
    let mut observed = word.load(Ordering::Acquire);
    loop {
        if (observed & FUTEX_TID_MASK) as usize != dead_visible_tid {
            return Ok(());
        }
        let owner_dead = (observed & FUTEX_WAITERS) | FUTEX_OWNER_DIED;
        match word.compare_exchange(observed, owner_dead, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(current) => observed = current,
        }
    }

    let keys = [Some(private_key), shared_key];
    let mut selected = None;
    let mut selected_tid = None;
    for key in keys.into_iter().flatten() {
        let mut shard = FUTEX_TABLE[futex_shard_idx(&key)].lock();
        let Some(state) = shard.pi.get_mut(&key) else {
            continue;
        };
        if state.owner_tid != dead_tid {
            continue;
        }
        state
            .waiters
            .retain(|waiter| waiter.registration.is_active());
        let waiter = loop {
            let Some(index) = pi_best_waiter(&state.waiters) else {
                break None;
            };
            let waiter = state.waiters.remove(index).unwrap();
            if waiter.registration.claim() {
                break Some(waiter);
            }
        };
        if let Some(waiter) = waiter {
            let remaining = state
                .waiters
                .iter()
                .any(|waiter| waiter.registration.is_active());
            let next_visible = TASK_MANAGER
                .get_task(waiter.tid)
                .map(|next| next.namespace_tid())
                .ok_or(SysError::ESRCH)?;
            word.store(
                (next_visible as u32)
                    | FUTEX_OWNER_DIED
                    | if remaining { FUTEX_WAITERS } else { 0 },
                Ordering::Release,
            );
            state.owner_tid = waiter.tid;
            selected_tid = Some(waiter.tid);
            waiter.registration.publish_claim(0);
            selected = Some(waiter.waker);
        } else {
            shard.pi.remove(&key);
        }
        break;
    }
    if let Some(tid) = selected_tid {
        PI_WAITING.lock().remove(&tid);
    }
    let changed = refresh_pi_donations_locked();
    drop(migration);
    wake_priority_changes(changed);
    if let Some(waker) = selected {
        waker.wake();
    }
    Ok(())
}

fn parse_pi_deadline(
    timeout: ForceSend<*const TimeSpec>,
    realtime: bool,
) -> Result<Option<(Duration, bool)>, SysError> {
    if timeout.0.is_null() {
        return Ok(None);
    }
    let raw = super::uaccess::read_val::<TimeSpec>(timeout.0 as usize)?;
    if !raw.is_valid() {
        return Err(SysError::EINVAL);
    }
    let deadline: Duration = raw.into();
    let now = if realtime {
        timer::get_current_realtime().into()
    } else {
        get_current_time_duration()
    };
    if deadline <= now {
        return Err(SysError::ETIMEOUT);
    }
    Ok(Some((deadline, realtime)))
}

async fn lock_pi(
    task: Arc<TaskBlock>,
    key: FutexHashKey,
    addr: usize,
    try_only: bool,
    deadline: Option<(Duration, bool)>,
) -> SysResult {
    let registration = with_writable_futex_word(&task, addr, |word| {
        enqueue_pi_lock(&task, key, word, try_only)
    })?;
    let Some(registration) = registration else {
        task.set_running();
        return Ok(0);
    };
    let _wait = PiWaitRegistration {
        tid: task.tid(),
        registration: registration.clone(),
    };
    loop {
        if !registration.is_active() {
            task.set_running();
            return Ok(0);
        }
        if task.exit_requested()
            || task.with_sig_manager(|signals| signals.has_actionable_pending(signals.blocked_sigs))
        {
            if registration.cancel() {
                remove_pi_waiter(task.tid());
                task.set_running();
                return Err(SysError::EINTR);
            }
            continue;
        }
        let timed_out = match deadline {
            None => {
                suspend_now().await;
                false
            }
            Some((absolute, realtime)) => {
                let now = if realtime {
                    timer::get_current_realtime().into()
                } else {
                    get_current_time_duration()
                };
                if now >= absolute {
                    true
                } else {
                    suspend_timeout(&task, absolute - now).await.is_zero()
                }
            }
        };
        if !registration.is_active() {
            task.set_running();
            return Ok(0);
        }
        if timed_out {
            if registration.cancel() {
                remove_pi_waiter(task.tid());
                task.set_running();
                return Err(SysError::ETIMEOUT);
            }
        }
    }
}

async fn wait_requeue_pi(
    task: Arc<TaskBlock>,
    source: FutexHashKey,
    target: FutexHashKey,
    addr: usize,
    expected: u32,
    deadline: Option<(Duration, bool)>,
) -> SysResult {
    let registration = Arc::new(FutexRegistration::new());
    with_readable_futex_word(&task, addr, |word| {
        let mut shard = FUTEX_TABLE[futex_shard_idx(&source)].lock();
        recheck_enqueue(
            &mut shard,
            word,
            expected,
            &task,
            source,
            FutexWaiter::FUTEX_BITSET_MATCH_ANY,
            0,
            Some(target),
            registration.clone(),
        )
    })?;
    let _wait = FutexWaitRegistration {
        tid: task.tid(),
        registration: registration.clone(),
        cleanup_all: true,
    };
    loop {
        if !registration.is_active() {
            task.set_running();
            return Ok(0);
        }
        if task.exit_requested()
            || task.with_sig_manager(|signals| signals.has_actionable_pending(signals.blocked_sigs))
        {
            if registration.cancel() {
                remove_waiter_everywhere(task.tid());
                task.set_running();
                return Err(SysError::EINTR);
            }
            continue;
        }
        let timed_out = match deadline {
            None => {
                suspend_now().await;
                false
            }
            Some((absolute, realtime)) => {
                let now = if realtime {
                    timer::get_current_realtime().into()
                } else {
                    get_current_time_duration()
                };
                if now >= absolute {
                    true
                } else {
                    suspend_timeout(&task, absolute - now).await.is_zero()
                }
            }
        };
        if !registration.is_active() {
            task.set_running();
            return Ok(0);
        }
        if timed_out {
            if registration.cancel() {
                remove_waiter_everywhere(task.tid());
                task.set_running();
                return Err(SysError::ETIMEOUT);
            }
        }
    }
}

fn restore_requeue_waiters(
    shard: &mut FutexShard,
    source: FutexHashKey,
    mut waiters: VecDeque<FutexWaiter>,
) {
    let queue = shard.futexs.entry(source).or_insert_with(VecDeque::new);
    while let Some(waiter) = waiters.pop_back() {
        queue.push_front(waiter);
    }
}

fn cmp_requeue_pi(
    task: &Arc<TaskBlock>,
    source: FutexHashKey,
    target: FutexHashKey,
    source_word: &AtomicU32,
    target_word: &AtomicU32,
    expected: u32,
    max_requeue: usize,
) -> SysResult {
    if source == target || max_requeue == 0 {
        return Err(SysError::EINVAL);
    }
    let migration = FUTEX_MIGRATION_LOCK.lock();
    let (pi_waiting_snapshot, pi_owner_snapshot) = pi_graph_snapshot_locked();
    let source_index = futex_shard_idx(&source);
    let target_index = futex_shard_idx(&target);
    let mut source_shard = FUTEX_TABLE[source_index].lock();
    if source_word.load(Ordering::Acquire) != expected {
        return Err(SysError::EAGAIN);
    }

    let mut extracted = VecDeque::new();
    if let Some(queue) = source_shard.futexs.get_mut(&source) {
        while extracted.len() < max_requeue {
            while queue.front().map_or(false, |waiter| !waiter.is_active()) {
                queue.pop_front();
            }
            let Some(front) = queue.front() else {
                break;
            };
            if front.pi_target != Some(target) {
                while let Some(waiter) = extracted.pop_back() {
                    queue.push_front(waiter);
                }
                return Err(SysError::EINVAL);
            }
            extracted.push_back(queue.pop_front().unwrap());
        }
        if queue.is_empty() {
            source_shard.futexs.remove(&source);
        }
    }
    if extracted.is_empty() {
        return Ok(0);
    }
    extracted.retain(|waiter| waiter.registration.is_active());
    if extracted.is_empty() {
        return Ok(0);
    }

    let observed = target_word.load(Ordering::Acquire);
    let old_visible_owner = (observed & FUTEX_TID_MASK) as Tid;
    let old_owner = if old_visible_owner == 0 {
        0
    } else {
        task.resolve_namespace_pid(old_visible_owner)
            .ok_or(SysError::ESRCH)?
    };
    if old_owner != 0
        && TASK_MANAGER.get_task(old_owner).is_none()
        && observed & FUTEX_OWNER_DIED == 0
    {
        restore_requeue_waiters(&mut source_shard, source, extracted);
        return Err(SysError::ESRCH);
    }
    let mut acquired_index = None;
    if old_owner == 0 {
        loop {
            let Some(mut best) = extracted
                .iter()
                .position(|waiter| waiter.registration.is_active())
            else {
                return Ok(0);
            };
            for index in best + 1..extracted.len() {
                if extracted[index].registration.is_active()
                    && pi_waiter_precedes(extracted[index].tid, extracted[best].tid)
                {
                    best = index;
                }
            }
            if extracted[best].registration.claim() {
                acquired_index = Some(best);
                break;
            }
            extracted.remove(best);
        }
    }
    let future_owner = acquired_index
        .map(|index| extracted[index].tid)
        .unwrap_or(old_owner);
    for (index, waiter) in extracted.iter().enumerate() {
        if Some(index) != acquired_index
            && pi_would_deadlock_in_snapshot(
                waiter.tid,
                future_owner,
                &pi_waiting_snapshot,
                &pi_owner_snapshot,
            )
        {
            if let Some(index) = acquired_index {
                extracted[index].registration.abort_claim();
            }
            restore_requeue_waiters(&mut source_shard, source, extracted);
            return Err(SysError::EDEADLK);
        }
    }

    let queued_count = extracted.len() - usize::from(acquired_index.is_some());
    let next_word = if let Some(index) = acquired_index {
        (TASK_MANAGER
            .get_task(extracted[index].tid)
            .map(|owner| owner.namespace_tid())
            .ok_or(SysError::ESRCH)? as u32)
            | (observed & FUTEX_OWNER_DIED)
            | if queued_count != 0 { FUTEX_WAITERS } else { 0 }
    } else {
        observed | FUTEX_WAITERS
    };
    if target_word
        .compare_exchange(observed, next_word, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        if let Some(index) = acquired_index {
            extracted[index].registration.abort_claim();
        }
        restore_requeue_waiters(&mut source_shard, source, extracted);
        return Err(SysError::EAGAIN);
    }

    let mut target_shard_guard = if target_index == source_index {
        None
    } else {
        Some(FUTEX_TABLE[target_index].lock())
    };
    let target_shard: &mut FutexShard = match target_shard_guard.as_mut() {
        Some(guard) => &mut *guard,
        None => &mut source_shard,
    };
    let state = target_shard.pi.entry(target).or_insert_with(|| PiState {
        owner_tid: future_owner,
        waiters: VecDeque::new(),
    });
    if state.owner_tid != old_owner && old_owner != 0 {
        panic!("CMP_REQUEUE_PI observed inconsistent PI owner state");
    }
    if old_owner == 0 && !state.waiters.is_empty() {
        panic!("CMP_REQUEUE_PI found waiters on an ownerless PI futex");
    }
    state.owner_tid = future_owner;

    let mut wake = None;
    let mut waiting_updates = Vec::new();
    for (index, waiter) in extracted.into_iter().enumerate() {
        if Some(index) == acquired_index {
            waiting_updates.push((waiter.tid, None));
            waiter.registration.publish_claim(waiter.index);
            wake = Some(waiter.waker);
        } else {
            waiting_updates.push((waiter.tid, Some(target)));
            state.waiters.push_back(PiWaiter {
                tid: waiter.tid,
                waker: waiter.waker,
                registration: waiter.registration,
            });
        }
    }
    drop(target_shard_guard);
    drop(source_shard);
    {
        let mut waiting = PI_WAITING.lock();
        for (tid, target) in waiting_updates {
            if let Some(target) = target {
                waiting.insert(tid, target);
            } else {
                waiting.remove(&tid);
            }
        }
    }
    let changed = refresh_pi_donations_locked();
    drop(migration);
    wake_priority_changes(changed);
    if let Some(waker) = wake {
        waker.wake();
    }
    Ok((queued_count + usize::from(acquired_index.is_some())) as isize)
}

/// 只在 shard 锁内取得 completion 所有权并摘下 Waker；调度动作放到锁外。
pub fn futex_wake_key(key: &FutexHashKey, n: u32) -> SysResult {
    let (woken, batch) = {
        #[cfg(feature = "perfdiag")]
        let mut shard = profiled_futex_shard(key, crate::diag::perf::FutexLockOp::Wake);
        #[cfg(not(feature = "perfdiag"))]
        let mut shard = FUTEX_TABLE[futex_shard_idx(key)].lock();
        if shard.has_pi_requeue_waiter(key) {
            return Err(SysError::EINVAL);
        }
        shard.collect_wake(key, n)
    };
    batch.wake_all();
    Ok(woken)
}

fn futex_wake_bitset_key(key: &FutexHashKey, n: u32, mask: u32) -> SysResult {
    let (woken, batch) = {
        #[cfg(feature = "perfdiag")]
        let mut shard = profiled_futex_shard(key, crate::diag::perf::FutexLockOp::WakeBitset);
        #[cfg(not(feature = "perfdiag"))]
        let mut shard = FUTEX_TABLE[futex_shard_idx(key)].lock();
        if shard.has_pi_requeue_waiter(key) {
            return Err(SysError::EINVAL);
        }
        shard.collect_wake_bitset(key, n, mask)
    };
    batch.wake_all();
    Ok(woken)
}

/// 原子完成 FUTEX_REQUEUE/CMP_REQUEUE 的 compare + wake + move。
/// old/new 跨分片时按升序取锁；MIGRATION_LOCK 同时与取消路径串行，保证 waiter 不会在
/// 取消扫描刚越过目标片后又被搬入。返回值为真正唤醒数与真正搬运数之和。
fn futex_wake_requeue(
    old: FutexHashKey,
    new: FutexHashKey,
    n_wake: u32,
    n_requeue: usize,
    compare: Option<(&AtomicU32, u32)>,
) -> SysResult {
    if old == new {
        return Err(SysError::EINVAL);
    }
    #[cfg(feature = "perfdiag")]
    let migration = profiled_migration_lock(crate::diag::perf::FutexMigrationOp::Requeue);
    #[cfg(not(feature = "perfdiag"))]
    let migration = FUTEX_MIGRATION_LOCK.lock();
    #[cfg(feature = "perfdiag")]
    let (so, _) = futex_shard_route(&old);
    #[cfg(feature = "perfdiag")]
    let (sn, _) = futex_shard_route(&new);
    #[cfg(not(feature = "perfdiag"))]
    let so = futex_shard_idx(&old);
    #[cfg(not(feature = "perfdiag"))]
    let sn = futex_shard_idx(&new);
    #[cfg(feature = "perfdiag")]
    crate::diag::perf::futex_requeue_shape(so == sn);
    let verify = || -> Result<(), SysError> {
        if let Some((word, expected)) = compare {
            if word.load(Ordering::Acquire) != expected {
                return Err(SysError::EAGAIN);
            }
        }
        Ok(())
    };

    // 同片：一把锁覆盖 compare、wake、move，且 old != new，不会发生同 key 覆写。
    if so == sn {
        #[cfg(feature = "perfdiag")]
        let mut shard =
            profiled_futex_shard_at(so, None, crate::diag::perf::FutexLockOp::RequeueSame);
        #[cfg(not(feature = "perfdiag"))]
        let mut shard = FUTEX_TABLE[so].lock();
        verify()?;
        if shard.has_pi_requeue_waiter(&old) {
            return Err(SysError::EINVAL);
        }
        let (woken, moved, batch) = shard.wake_and_extract(old, n_wake, n_requeue);
        let moved_count = moved.len();
        shard.append_waiters(new, moved);
        let result = (woken as usize + moved_count) as isize;
        drop(shard);
        drop(migration);
        batch.wake_all();
        return Ok(result);
    }

    // 不同片：固定升序锁序（小下标先锁）消除 ABBA；两把锁均持有时才核对比较字。
    #[cfg(not(feature = "perfdiag"))]
    let (a, b) = (so.min(sn), so.max(sn));
    #[cfg(not(feature = "perfdiag"))]
    let mut g_a = FUTEX_TABLE[a].lock();
    #[cfg(not(feature = "perfdiag"))]
    let mut g_b = FUTEX_TABLE[b].lock();
    #[cfg(feature = "perfdiag")]
    let mut g_a = if so < sn {
        profiled_futex_shard_at(so, None, crate::diag::perf::FutexLockOp::RequeueSrc)
    } else {
        profiled_futex_shard_at(sn, None, crate::diag::perf::FutexLockOp::RequeueDst)
    };
    #[cfg(feature = "perfdiag")]
    let mut g_b = if so < sn {
        profiled_futex_shard_at(sn, None, crate::diag::perf::FutexLockOp::RequeueDst)
    } else {
        profiled_futex_shard_at(so, None, crate::diag::perf::FutexLockOp::RequeueSrc)
    };
    // 判定哪把 guard 持 old(源)/new(目的)
    let (src, dst): (&mut FutexShard, &mut FutexShard) = if so < sn {
        (&mut *g_a, &mut *g_b)
    } else {
        (&mut *g_b, &mut *g_a)
    };
    verify()?;
    if src.has_pi_requeue_waiter(&old) {
        return Err(SysError::EINVAL);
    }
    let (woken, moved, batch) = src.wake_and_extract(old, n_wake, n_requeue);
    let moved_count = moved.len();
    dst.append_waiters(new, moved);
    let result = (woken as usize + moved_count) as isize;
    drop(g_b);
    drop(g_a);
    drop(migration);
    batch.wake_all();
    Ok(result)
}

type Tid = usize;

#[derive(Debug)]
#[allow(missing_docs, unused)]
pub struct FutexWaiter {
    pub tid: Tid,
    pub waker: Waker,
    pub mask: u32,
    /// `futex_waitv` 中的用户数组下标；传统 WAIT 固定为 0。
    pub index: usize,
    /// Set only by FUTEX_WAIT_REQUEUE_PI.  Ordinary WAKE/REQUEUE must not
    /// consume such a waiter; CMP_REQUEUE_PI is its sole completion path.
    pi_target: Option<FutexHashKey>,
    registration: Arc<FutexRegistration>,
}

struct PiWaiter {
    tid: Tid,
    waker: Waker,
    registration: Arc<FutexRegistration>,
}

struct PiState {
    owner_tid: Tid,
    waiters: VecDeque<PiWaiter>,
}

#[allow(missing_docs, unused)]
impl FutexWaiter {
    const FUTEX_BITSET_MATCH_ANY: u32 = 0xFFFF_FFFF;

    #[inline]
    fn is_active(&self) -> bool {
        self.registration.is_active()
    }
}

/// 基于异或运算的简易哈希器。
// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/futex.rs
pub struct XorHasher {
    res: u64,
}

impl Hasher for XorHasher {
    fn finish(&self) -> u64 {
        self.res
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let acc = chunk
                .iter()
                .fold(0u64, |acc, &byte| (acc << 8usize) | (byte as u64));
            self.res = self.res ^ 31 + acc;
        }
    }
}

/// 为 futex 哈希键构造哈希器的工厂。
// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/futex.rs
pub struct FutexHashKeyBuilder;

impl BuildHasher for FutexHashKeyBuilder {
    type Hasher = XorHasher;

    fn build_hasher(&self) -> Self::Hasher {
        XorHasher { res: 114514 }
    }
}

/// 单个 futex 分片：一张 key→等待队列 的 HashMap（被 FUTEX_TABLE 的一把锁保护）。
#[allow(missing_docs, unused)]
pub struct FutexShard {
    futexs: HashMap<FutexHashKey, VecDeque<FutexWaiter>, FutexHashKeyBuilder>,
    pi: HashMap<FutexHashKey, PiState, FutexHashKeyBuilder>,
}

#[allow(missing_docs, unused)]
impl FutexShard {
    pub const fn new() -> Self {
        Self {
            futexs: HashMap::with_hasher(FutexHashKeyBuilder),
            pi: HashMap::with_hasher(FutexHashKeyBuilder),
        }
    }

    pub fn add_waiter(&mut self, key: &FutexHashKey, waiter: FutexWaiter) {
        self.futexs
            .entry(*key)
            .or_insert_with(|| VecDeque::with_capacity(1))
            .push_back(waiter);
    }

    fn has_pi_requeue_waiter(&self, key: &FutexHashKey) -> bool {
        self.futexs.get(key).map_or(false, |queue| {
            queue
                .iter()
                .any(|waiter| waiter.is_active() && waiter.pi_target.is_some())
        })
    }

    /// 从等待队列中摘除某个任务，触发原因可能是超时，也可能是被信号打断。
    pub fn remove_waiter(&mut self, key: &FutexHashKey, tid: Tid) -> Option<FutexWaiter> {
        let (removed, empty) = {
            let queue = self.futexs.get_mut(key)?;
            let pos = queue.iter().position(|w| w.tid == tid)?;
            let removed = queue.remove(pos);
            (removed, queue.is_empty())
        };
        if empty {
            self.futexs.remove(key);
        }
        removed
    }

    fn remove_tid(&mut self, tid: Tid) -> bool {
        let mut removed = false;
        self.futexs.retain(|_, queue| {
            queue.retain(|waiter| {
                let keep = waiter.tid != tid;
                removed |= !keep;
                keep
            });
            !queue.is_empty()
        });
        removed
    }

    fn remove_pi_tid(&mut self, tid: Tid) -> bool {
        let mut removed = false;
        for state in self.pi.values_mut() {
            state.waiters.retain(|waiter| {
                let keep = waiter.tid != tid;
                removed |= !keep;
                keep
            });
        }
        removed
    }

    /// 队列中是否仍存在该 tid 的等待者（不摘除）。当前无调用者：
    /// WAIT 唤醒后的虚假/真唤醒判定已改用 registration.is_active()（见 :408/:461）。
    pub fn contains_waiter(&self, key: &FutexHashKey, tid: Tid) -> bool {
        self.futexs
            .get(key)
            .map_or(false, |q| q.iter().any(|w| w.tid == tid))
    }

    fn collect_wake(&mut self, key: &FutexHashKey, n: u32) -> (isize, FutexWakeBatch) {
        let Some(queue) = self.futexs.get_mut(key) else {
            // ★[诊断] wake 命中一个【没有队列】的 key：要么真无人等，要么 waiter 尚未入队(丢唤醒竞态)。
            #[cfg(feature = "heartbeat")]
            ftrace::rec(ftrace::WAKE, 0, key_hash(key), n, 0);
            return (0, FutexWakeBatch::default());
        };
        let mut woken = 0u32;
        let mut batch = FutexWakeBatch::default();
        while woken < n {
            let Some(waiter) = queue.pop_front() else {
                break;
            };
            if !waiter.registration.complete(waiter.index) {
                continue;
            }
            batch.push(waiter.waker);
            woken += 1;
        }
        let empty = queue.is_empty();
        if empty {
            self.futexs.remove(key);
        }
        #[cfg(feature = "heartbeat")]
        ftrace::rec(ftrace::WAKE, 0, key_hash(key), n, woken);
        (woken as isize, batch)
    }

    fn collect_wake_bitset(
        &mut self,
        key: &FutexHashKey,
        n: u32,
        mask: u32,
    ) -> (isize, FutexWakeBatch) {
        let Some(queue) = self.futexs.get_mut(key) else {
            return (0, FutexWakeBatch::default());
        };
        let limit = n as usize;
        let mut woken = 0usize;
        let mut idx = 0usize;
        let mut batch = FutexWakeBatch::default();
        // 自队首（最早入队者）起按 FIFO 顺序测试掩码；测试与移除必须是同一元素，
        // 且以 queue.len() 为活跃上界——移除后队列缩短，固定快照上界会越界。
        while idx < queue.len() && woken < limit {
            if (queue[idx].mask & mask) != 0 {
                let waiter = queue.remove(idx).unwrap();
                if waiter.registration.complete(waiter.index) {
                    batch.push(waiter.waker);
                    woken += 1;
                }
            } else {
                idx += 1;
            }
        }
        let empty = queue.is_empty();
        if empty {
            self.futexs.remove(key);
        }
        #[cfg(feature = "heartbeat")]
        ftrace::rec(ftrace::WAKE, 0, key_hash(key), n, woken as u32);
        (woken as isize, batch)
    }

    /// 从源队列 FIFO 地真唤醒至多 n_wake 个活 waiter，再取出至多 n_requeue 个活 waiter。
    /// 已被取消但尚未由取消扫描摘除的 entry 会被丢弃，且不消耗成功名额。
    fn wake_and_extract(
        &mut self,
        old: FutexHashKey,
        n_wake: u32,
        n_requeue: usize,
    ) -> (u32, VecDeque<FutexWaiter>, FutexWakeBatch) {
        let Some(mut source) = self.futexs.remove(&old) else {
            #[cfg(feature = "heartbeat")]
            ftrace::rec(ftrace::WAKE, 0, key_hash(&old), n_wake, 0);
            return (0, VecDeque::new(), FutexWakeBatch::default());
        };

        let mut woken = 0u32;
        let mut batch = FutexWakeBatch::default();
        while woken < n_wake {
            let Some(waiter) = source.pop_front() else {
                break;
            };
            if !waiter.registration.complete(waiter.index) {
                continue;
            }
            batch.push(waiter.waker);
            woken += 1;
        }

        let mut moved = VecDeque::new();
        while moved.len() < n_requeue {
            let Some(waiter) = source.pop_front() else {
                break;
            };
            if waiter.is_active() {
                moved.push_back(waiter);
            }
        }
        if !source.is_empty() {
            self.futexs.insert(old, source);
        }
        #[cfg(feature = "heartbeat")]
        ftrace::rec(ftrace::WAKE, 0, key_hash(&old), n_wake, woken);
        (woken, moved, batch)
    }

    #[inline]
    fn append_waiters(&mut self, key: FutexHashKey, waiters: VecDeque<FutexWaiter>) {
        if waiters.is_empty() {
            return;
        }
        self.futexs
            .entry(key)
            .or_insert_with(VecDeque::new)
            .extend(waiters);
    }
}

/// [诊断·死锁] 全核 idle 时 dump 每个 futex 分片队列：key → 等待 tid 列表。
/// 定时器中断上下文调用：每片一律 try_lock（绝不阻塞——若某核持锁卡住也只标 BUSY 跳过），
/// 直写 UART 绕过异步 console。用来判定"全核卡 sys98"到底是【真有 waiter 在队列里等不到唤醒
/// (丢唤醒)】还是【队列已空、waiter 已被摘除却没被重新 poll (执行器/唤醒器问题)】。
#[cfg(feature = "heartbeat")]
pub fn dump_all_futex_queues() {
    use core::fmt::Write;
    struct B {
        buf: [u8; 512],
        pos: usize,
    }
    impl Write for B {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for &b in s.as_bytes() {
                if self.pos < self.buf.len() {
                    self.buf[self.pos] = b;
                    self.pos += 1;
                }
            }
            Ok(())
        }
    }
    hal::console::console_emit_direct(b"[FUTEX-DUMP] begin\r\n");
    let mut total_waiters = 0usize;
    let mut hot_keys = [0u64; 32]; // 收集"还有 waiter"的 key_hash,供 ftrace 过滤
    let mut hot_n = 0usize;
    for (idx, shard) in FUTEX_TABLE.iter().enumerate() {
        let Some(g) = shard.try_lock() else {
            let mut b = B {
                buf: [0u8; 512],
                pos: 0,
            };
            let _ = write!(b, "  shard{} LOCKED(busy)\r\n", idx);
            hal::console::console_emit_direct(&b.buf[..b.pos]);
            continue;
        };
        for (key, q) in g.futexs.iter() {
            if q.is_empty() {
                continue;
            }
            total_waiters += q.len();
            let kh = key_hash(key);
            if hot_n < hot_keys.len() {
                hot_keys[hot_n] = kh;
                hot_n += 1;
            }
            let mut b = B {
                buf: [0u8; 512],
                pos: 0,
            };
            let _ = write!(
                b,
                "  shard{} kh={:#x} key={:?} n={} tids=[",
                idx,
                kh,
                key,
                q.len()
            );
            for w in q.iter() {
                let _ = write!(b, "{},", w.tid);
            }
            let _ = write!(b, "]\r\n");
            hal::console::console_emit_direct(&b.buf[..b.pos]);
        }
    }
    let mut b = B {
        buf: [0u8; 512],
        pos: 0,
    };
    let _ = write!(b, "[FUTEX-DUMP] end total_waiters={}\r\n", total_waiters);
    hal::console::console_emit_direct(&b.buf[..b.pos]);
    // ★ 只打印落在"仍卡着的 key"上的 futex 事件序列——直接看每个死锁 key 的 ENQ/WAKE 交织。
    ftrace::dump(2048, &hot_keys[..hot_n]);
    // ★ 再来一份【不过滤】的最近 400 条:看 WAKE 到底打到哪些 key(若打的 key 与卡住的 key 不一致=key 不匹配丢唤醒)。
    hal::console::console_emit_direct(b"[FTRACE-ALL] (unfiltered tail)\r\n");
    ftrace::dump(400, &[]);
}

/// 每把锁对应的链表节点——嵌在用户态锁结构里、紧挨 futex 字段附近。
/// （用户态用双向链表以实现 O(1) 的增删，但内核只需要前向链接即可。）
///
/// ★ 该结构属于系统调用 ABI 的一部分，布局绝不可更改。
#[derive(Clone)]
#[repr(C)]
pub struct RobustList {
    ///
    pub next: UserMutPtr<RobustList>,
}

/// robust 链表的头部节点。
#[derive(Clone)]
#[repr(C)]
pub struct RobustListHead {
    /// 链表头节点；链表为空时它指向自身。
    pub list: RobustList,
    /// 由用户态设置的相对偏移，告诉内核 futex 字段相对此处的位置。这样用户态可以
    /// 自由组织自己的数据结构，无需把任何固定偏移硬编码进内核。
    pub futex_offset: usize,
    /// 线程消亡可能与用户态建立锁链接的操作发生竞争。为应对该竞争，用户态会先把
    /// 本字段设为即将获取的那把锁的地址，再去抢锁，随后把自己挂入链表，最后清空
    /// 本字段。借此内核总能掌握该线程“可能”持有的全部锁；无论如何内核都会核对
    /// owner TID，因此只有真正持有的锁才会被处理。
    pub list_op_pending: UserMutPtr<RobustList>,
}

/// 该位表示这个 robust futex 是否存在等待者。
#[allow(unused)]
pub const FUTEX_WAITERS: u32 = 0x8000_0000;

/// 内核通过该位告知：某个持有 futex 的线程退出时未解锁该 futex。内核置位后还会
/// 对此类 futex 执行 FUTEX_WAKE，以唤醒可能存在的等待者。
pub const FUTEX_OWNER_DIED: u32 = 0x4000_0000;

/// robust futex 字段剩余的位用于存放 TID。
pub const FUTEX_TID_MASK: u32 = 0x3fff_ffff;

/// 读取指定进程的 robust 链表。
#[allow(unused_variables)]
pub fn sys_get_robust_list(
    pid: i32,
    head_ptr: *mut *mut RobustListHead,
    len_ptr: *mut usize,
) -> SysResult {
    let caller = current_task().cloned().ok_or(SysError::ESRCH)?;
    let target = match pid {
        0 => caller.clone(),
        other => TASK_MANAGER
            .get_task(
                caller
                    .resolve_namespace_pid(other.try_into().map_err(|_| SysError::ESRCH)?)
                    .ok_or(SysError::ESRCH)?,
            )
            .ok_or(SysError::ESRCH)?,
    };
    if target.pid() != caller.pid()
        && caller.euid() != 0
        && caller.euid() != target.euid()
        && !caller.has_capability(crate::task::cap::CapSet::SysPtrace)
    {
        return Err(SysError::EPERM);
    }
    let robust = *target.robust.lock();
    // The wrapper stores the userspace address verbatim.  We only copy that
    // numeric pointer value to another validated userspace slot; it is never
    // dereferenced here.
    let robust_head = unsafe { robust.to_raw_ptr_unchecked() };
    super::uaccess::write_val(head_ptr as usize, robust_head)?;
    super::uaccess::write_val(len_ptr as usize, size_of::<RobustListHead>())?;
    Ok(0)
}

/// 设置当前进程的 robust 链表。
#[allow(unused_variables)]
pub fn sys_set_robust_list(head: *mut RobustListHead, len: usize) -> SysResult {
    if len != size_of::<RobustListHead>() {
        return Err(SysError::EINVAL);
    }
    let current = current_task().cloned().unwrap();
    // current.get_vm_space().lock().get_area_mut(VirtAddr::from(head as usize)).ok_or(SysError::EINVAL)?;
    log::info!(
        "[sys_set_robust_list] set task {} robust to {:#x}",
        current.tid(),
        head as usize
    );
    current.robust.lock().reset(head);
    Ok(0)
}
