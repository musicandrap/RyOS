use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::mutex::MutexSupport;

// status 在同一个原子字中保存写者闸门与读者计数：
//   - 最高位：写锁已持有；
//   - 中间位：等待写者计数；
//   - 低半部：读者计数。
// 把“写者在等待”和读者 CAS 放在同一原子字上，可以保证写者排队
// 之后新读者不再插队；如果分成两个原子量，读者会在检查闸门和
// 增加读计数之间与写者穿透。
const WRITER_MASK: usize = 1 << (usize::BITS - 1);
const WRITER_WAIT_SHIFT: u32 = usize::BITS / 2;
const WRITER_WAIT_ONE: usize = 1 << WRITER_WAIT_SHIFT;
const WRITER_WAIT_MASK: usize = WRITER_MASK - WRITER_WAIT_ONE;
const READER_MASK: usize = WRITER_WAIT_ONE - 1;
const READER_BLOCK_MASK: usize = WRITER_MASK | WRITER_WAIT_MASK;

pub struct RwReadGuard<'a, T: ?Sized, S: MutexSupport> {
    mutex: &'a RwSpinLock<T, S>,
    support_guard: S::GuardData,
}

pub struct RwWriteGuard<'a, T: ?Sized, S: MutexSupport> {
    mutex: &'a RwSpinLock<T, S>,
    support_guard: S::GuardData,
    // 普通写者按 ticket 排队，释放时须推进 serving；读锁原地升级
    // 没有占用 ticket，因此不能推进写者队列。
    advances_ticket: bool,
}

/// `RwSpinLock` 可搭配不同的 `MutexSupport` 类型使用
pub struct RwSpinLock<T: ?Sized, S: MutexSupport> {
    status: AtomicUsize,
    writer_ticket_next: AtomicUsize,
    writer_ticket_serving: AtomicUsize,
    _marker: PhantomData<S>,
    data: UnsafeCell<T>,
}

impl<T, S: MutexSupport> RwSpinLock<T, S> {
    /// 构造读写自旋锁。`const fn` 使其可用于 `static` 常量初始化（如全局 DCACHE）。
    pub const fn new(initial: T) -> Self {
        Self {
            status: AtomicUsize::new(0),
            writer_ticket_next: AtomicUsize::new(0),
            writer_ticket_serving: AtomicUsize::new(0),
            _marker: PhantomData,
            data: UnsafeCell::new(initial),
        }
    }
}

impl<T: ?Sized, S: MutexSupport> RwSpinLock<T, S> {
    /// 与旧有互斥锁接口兼容的写锁入口。
    ///
    /// 地址空间由互斥锁迁移到读写锁时，数百个真正会修改
    /// VMA/PTE 的旧调用点仍通过 `lock()` 获得排他权；只有经过
    /// 审核的元数据查询/uaccess 快路显式使用 `rlock()`。
    #[inline(always)]
    pub fn lock(&self) -> RwWriteGuard<T, S> {
        self.wlock()
    }

    /// 自旋一步。SpinSmp 周期性临时恢复中断，使 timer/IPI 能推进当前
    /// 锁持有者；其他 support 保持原有的纯自旋语义。高争用不是死锁证据，
    /// 因此不再用固定轮数 panic。
    #[inline(always)]
    fn spin_step(support_guard: &mut S::GuardData, backoff: &mut usize) {
        if S::supports_spin_optimization() {
            *backoff += 1;
            if *backoff >= crate::config::SPIN_BACKOFF {
                *backoff = 0;
                S::spin_yield(support_guard);
            } else {
                core::hint::spin_loop();
            }
        } else {
            core::hint::spin_loop();
        }
    }

    /// 原子登记一个等待写者。登记的同一次 RMW 立即关闭读者闸门。
    #[inline(always)]
    fn register_waiting_writer(&self, support_guard: &mut S::GuardData, backoff: &mut usize) {
        let mut observed = self.status.load(Ordering::Acquire);
        loop {
            if observed & WRITER_WAIT_MASK == WRITER_WAIT_MASK {
                panic!("RwSpinLock: waiting writer counter overflow");
            }
            match self.status.compare_exchange_weak(
                observed,
                observed + WRITER_WAIT_ONE,
                // Closing the reader gate publishes no payload, but Acquire
                // keeps the subsequent relaxed ticket allocation after this
                // RMW (the preemption-safe "close gate, then take ticket"
                // ordering).  The eventual unlock remains the Release edge.
                Ordering::Acquire,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(current) => {
                    observed = current;
                    Self::spin_step(support_guard, backoff);
                }
            }
        }
    }

    /// 获取读锁。返回的守卫禁止跨越 `await`（不可在线程间转移）。
    #[inline(always)]
    pub fn rlock(&self) -> RwReadGuard<T, S> {
        let mut support_guard = S::before_lock();
        let mut backoff = 0usize;
        loop {
            let observed = self.status.load(Ordering::Acquire);
            // 写者已持锁或已排队时，新读者不得插队。
            if observed & READER_BLOCK_MASK != 0 {
                Self::spin_step(&mut support_guard, &mut backoff);
                continue;
            }
            // 读者计数已撑满（理论上不可达），等待其他读者退出。
            if observed & READER_MASK == READER_MASK {
                Self::spin_step(&mut support_guard, &mut backoff);
                continue;
            }
            match self.status.compare_exchange(
                observed,
                observed + 1,
                // Lock acquisition consumes the previous guard's Release;
                // this reader has no data to publish until its own unlock.
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return RwReadGuard {
                        mutex: self,
                        support_guard,
                    };
                }
                // 写者登记也修改同一 status，因此这个 CAS 不会穿过写者闸门。
                Err(_) => Self::spin_step(&mut support_guard, &mut backoff),
            }
        }
    }

    /// 获取写锁。返回的守卫禁止跨越 `await`（不可在线程间转移）。
    #[inline(always)]
    pub fn wlock(&self) -> RwWriteGuard<T, S> {
        let mut support_guard = S::before_lock();
        let mut backoff = 0usize;
        // 先关闭读者闸门，再领取 ticket。即使本写者此时被打断，
        // 其他写者仍可领取更早的 ticket 并推进，不会被预留 ticket 卡住。
        self.register_waiting_writer(&mut support_guard, &mut backoff);
        let ticket = self.writer_ticket_next.fetch_add(1, Ordering::Relaxed);
        loop {
            // 这里的两个 load 都只是失败轮次的候选观察，不授予锁所有权，
            // 因而不需要在 LA 上每轮生成 dbar。真正取得写锁的 CAS 保持
            // Acquire，仍与前一守卫的 Release 解锁形成同步边。
            if self.writer_ticket_serving.load(Ordering::Relaxed) != ticket {
                Self::spin_step(&mut support_guard, &mut backoff);
                continue;
            }
            let observed = self.status.load(Ordering::Relaxed);
            if observed & (WRITER_MASK | READER_MASK) != 0 {
                Self::spin_step(&mut support_guard, &mut backoff);
                continue;
            }
            // 当前 ticket 只消费自己的一份 waiting 计数，其他等待写者
            // 继续保持读者闸门关闭。
            let acquired = (observed - WRITER_WAIT_ONE) | WRITER_MASK;
            match self.status.compare_exchange(
                observed,
                acquired,
                // Ownership acquisition only needs the acquire half.  The
                // writer's protected mutations are published by Drop/Release.
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return RwWriteGuard {
                        mutex: self,
                        support_guard,
                        advances_ticket: true,
                    }
                }
                Err(_) => Self::spin_step(&mut support_guard, &mut backoff),
            }
        }
    }
}

// 守卫绑定在持锁的当前执行流上，既不可跨线程发送也不可共享。
impl<'a, T: ?Sized, S: MutexSupport> !Send for RwReadGuard<'a, T, S> {}
impl<'a, T: ?Sized, S: MutexSupport> !Sync for RwReadGuard<'a, T, S> {}
impl<'a, T: ?Sized, S: MutexSupport> !Send for RwWriteGuard<'a, T, S> {}
impl<'a, T: ?Sized, S: MutexSupport> !Sync for RwWriteGuard<'a, T, S> {}

// 锁本体的同步性由内部原子协议保证，可在多核间共享与转移。
unsafe impl<T: ?Sized + Send + Sync, S: MutexSupport> Sync for RwSpinLock<T, S> {}
unsafe impl<T: ?Sized + Send, S: MutexSupport> Send for RwSpinLock<T, S> {}

impl<'a, T: ?Sized, S: MutexSupport> RwReadGuard<'a, T, S> {
    /// 尝试把读锁原地升级为写锁。
    ///
    /// 仅当当前是"唯一读者且无持有/等待写者"时可升级：把
    /// status 从 1 直接改写为写位。与写者登记共用同一 status CAS，
    /// 因此升级不会越过已排队的写者。
    /// 升级成功时窃取本守卫的 support_guard（避免 Drop 误减读计数），失败返回 `None`。
    pub fn upgrade(self) -> Option<RwWriteGuard<'a, T, S>> {
        if self
            .mutex
            .status
            .compare_exchange(1, WRITER_MASK, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let owner = self.mutex;
        let migrated_guard = S::clone(&self.support_guard);
        // 抑制本读守卫的析构，所有权连同 support_guard 迁移给写守卫。
        core::mem::forget(self);
        Some(RwWriteGuard {
            mutex: owner,
            support_guard: migrated_guard,
            advances_ticket: false,
        })
    }
}

impl<'a, T: ?Sized, S: MutexSupport> Deref for RwReadGuard<'a, T, S> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.mutex.data.get() }
    }
}

impl<'a, T: ?Sized, S: MutexSupport> Drop for RwReadGuard<'a, T, S> {
    #[inline(always)]
    fn drop(&mut self) {
        // 读计数 -1 即释放一份读锁。
        self.mutex.status.fetch_sub(1, Ordering::Release);
        S::after_unlock(&mut self.support_guard);
    }
}

impl<'a, T: ?Sized, S: MutexSupport> Deref for RwWriteGuard<'a, T, S> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.mutex.data.get() }
    }
}

impl<'a, T: ?Sized, S: MutexSupport> DerefMut for RwWriteGuard<'a, T, S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<'a, T: ?Sized, S: MutexSupport> Drop for RwWriteGuard<'a, T, S> {
    #[inline(always)]
    fn drop(&mut self) {
        // 先以 Release 清掉写位，再推进 ticket。下一个写者只有在两个
        // 条件都满足时才能进入，不会与本写者重叠。
        self.mutex.status.fetch_and(!WRITER_MASK, Ordering::Release);
        if self.advances_ticket {
            self.mutex
                .writer_ticket_serving
                .fetch_add(1, Ordering::Release);
        }
        S::after_unlock(&mut self.support_guard);
    }
}
