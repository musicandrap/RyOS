use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicIsize, AtomicUsize, Ordering},
    usize,
};

use hal::{
    constant::{Constant, ConstantsHal},
    instruction::{Instruction, InstructionHal},
    println,
};

use super::MutexSupport;
use crate::utils::async_utils::ForceSend;

// ═══════════════════════════════════════════════════════════════════
// SpinMutex definition
// ═══════════════════════════════════════════════════════════════════

/// A spin-lock based mutex.
pub struct MutexGuard<'a, T: ?Sized, S: MutexSupport> {
    mutex: &'a SpinMutex<T, S>,
    support_guard: S::GuardData,
}

/// `SpinMutex` can include different `MutexSupport` type.
///
/// **Field ordering note**: `data: UnsafeCell<T>` (potentially `?Sized`) must be
/// the last field so that `SpinMutex<dyn Trait>` remains valid.
pub struct SpinMutex<T: ?Sized, S: MutexSupport> {
    owner: AtomicUsize,
    _marker: PhantomData<S>,
    /// Must be last field — `T: ?Sized` means this may be a DST.
    data: UnsafeCell<T>,
}

// Forbid Mutex step over `await` and lead to dead lock
impl<'a, T: ?Sized, S: MutexSupport> !Sync for MutexGuard<'a, T, S> {}
impl<'a, T: ?Sized, S: MutexSupport> !Send for MutexGuard<'a, T, S> {}

unsafe impl<T: ?Sized + Send, S: MutexSupport> Sync for SpinMutex<T, S> {}
unsafe impl<T: ?Sized + Send, S: MutexSupport> Send for SpinMutex<T, S> {}

impl<T, S: MutexSupport> SpinMutex<T, S> {
    /// Construct a SpinMutex (no smp)
    #[cfg(not(feature = "smp"))]
    pub const fn new(user_data: T) -> Self {
        SpinMutex {
            owner: AtomicUsize::new(usize::MAX),
            _marker: PhantomData,
            data: UnsafeCell::new(user_data),
        }
    }

    /// Construct a SpinMutex (smp)
    #[cfg(feature = "smp")]
    pub const fn new(user_data: T) -> Self {
        SpinMutex {
            owner: AtomicUsize::new(usize::MAX),
            _marker: PhantomData,
            data: UnsafeCell::new(user_data),
        }
    }

    /// Wait until the lock looks unlocked before retrying (pure spin)
    // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/sync/mutex/spin_mutex.rs
    #[inline(always)]
    fn wait_unlock(&self) {
        let mut try_count = 0usize;
        let mut cur_owner = self.owner.load(Ordering::Acquire);
        while cur_owner != usize::MAX {
            if cur_owner >= Constant::MAX_PROCESSORS {
                panic!(
                    "owner {:#x} {} > MAX_PROCESSORS",
                    &self.owner as *const _ as usize, cur_owner
                );
            }
            core::hint::spin_loop();
            try_count += 1;
            if try_count == 0x1000000 {
                panic!(
                    "Mutex: deadlock detected! {} try_count > {:#x}, {} is holding lock\n",
                    Instruction::get_tp(),
                    try_count,
                    cur_owner,
                );
            }
            cur_owner = self.owner.load(Ordering::Acquire);
        }
    }

    /// ★ Adaptive wait — spin briefly up to SPIN_LIMIT before giving up.
    #[cfg(feature = "smp")]
    fn wait_unlock_or_block(&self) -> bool {
        let mut spin_count = 0usize;
        let spin_limit = crate::config::SPIN_LIMIT;
        loop {
            let owner = self.owner.load(Ordering::Acquire);
            if owner == usize::MAX {
                return true; // Lock is free
            }
            core::hint::spin_loop();
            spin_count += 1;
            if spin_count >= spin_limit {
                return false; // Spun too long
            }
        }
    }

    /// Note that the locked data cannot step over `await`.
    #[track_caller]
    #[inline(always)]
    pub fn lock(&self) -> MutexGuard<T, S> {
        #[cfg(feature = "smp")]
        let _caller_loc = core::panic::Location::caller();
        // ★ SMP 下 spin_yield 需 &mut support_guard（临时开/关中断）；非 SMP 不需要 mut（行为不变）。
        #[cfg(feature = "smp")]
        let mut support_guard = S::before_lock();
        #[cfg(not(feature = "smp"))]
        let support_guard = S::before_lock();
        // ★ SMP: 自适应自旋退避计数 + 死锁检测计数（仅 SpinSmp 走退避；SpinNoIrq/Spin 纯自旋）。
        #[cfg(feature = "smp")]
        let mut spin_backoff_count = 0usize;
        #[cfg(feature = "smp")]
        let mut block_count = 0usize;
        // ★ [死锁误判修复] 只有【同一持锁者】持续不释放才算真死锁。持锁者做慢 IO(如退出期元数据写盘)
        //   时 owner 不变但【会推进并最终释放】；只要 owner 换过人就重置 stall 基准,避免把"慢但在推进
        //   的争用"误判成死锁 panic(实测 iozone -t 收尾因此 panic)。owner 真的永不变才 panic。
        #[cfg(feature = "smp")]
        let mut last_owner = usize::MAX;
        #[cfg(feature = "smp")]
        let mut stall_base = 0usize;
        let new_owner = Instruction::get_tp();

        // Uncontended acquisition is overwhelmingly dominant (per-CPU run
        // queues, page-cache shards, inode metadata, and completion slots).
        // The old loop first loaded owner, then wait_unlock_or_block loaded it
        // again, and only then attempted the CAS: three atomic operations for a
        // free lock.  Try the authoritative acquire CAS once up front.  A
        // failure changes no state and falls through to the existing adaptive
        // wait/deadlock path unchanged.
        if self
            .owner
            .compare_exchange(usize::MAX, new_owner, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            assert!(new_owner < Constant::MAX_PROCESSORS);
            return MutexGuard {
                mutex: self,
                support_guard,
            };
        }
        loop {
            let old_owner = self.owner.load(Ordering::Acquire);
            if old_owner == new_owner {
                panic!("[dead lock] hart {} is trying to get the lock, which is already hold by itself", new_owner);
            }
            // ★ adaptive wait
            #[cfg(feature = "smp")]
            {
                if !self.wait_unlock_or_block() {
                    // ★ SMP 死锁检测 + 自适应退避：wait_unlock_or_block 内部自旋 SPIN_LIMIT 次后返回 false。
                    //   block_count×SPIN_LIMIT = 实际自旋次数。仅 SpinSmp(supports_spin_optimization)
                    //   每 SPIN_BACKOFF 次临时开中断(spin_yield)让 timer/IPI 得以响应；SpinNoIrq/Spin 纯自旋。
                    {
                        block_count += 1;
                        let lock_addr = &self.owner as *const _ as usize;
                        // 持锁者换人 = 有进展 → 重置 stall 基准；stalled = 同一 owner 连续未释放的轮数。
                        if old_owner != last_owner {
                            last_owner = old_owner;
                            stall_base = block_count;
                        }
                        let stalled = block_count - stall_base;
                        if stalled == 10000 {
                            #[cfg(feature = "diag")]
                            crate::diag::record4(
                                crate::diag::EvKind::LockStall,
                                lock_addr as u64,
                                old_owner as u64,
                                new_owner as u64,
                                stalled as u64,
                            );
                            log::warn!("[SpinMutex] LOCK_STALL cpu={} lock={:#x} held_by={} stalled={} supports_spin={} caller={}",
                                new_owner, lock_addr, old_owner, stalled, S::supports_spin_optimization(), _caller_loc);
                        }
                        if stalled > 100000 {
                            panic!(
                                "[SpinMutex] DEADLOCK cpu={} lock={:#x} held_by={} stalled={}",
                                new_owner, lock_addr, old_owner, stalled
                            );
                        }
                        if S::supports_spin_optimization() {
                            spin_backoff_count += 1;
                            if spin_backoff_count >= crate::config::SPIN_BACKOFF {
                                spin_backoff_count = 0;
                                S::spin_yield(&mut support_guard);
                            } else {
                                core::hint::spin_loop();
                            }
                        }
                    }
                    continue;
                }
            }
            #[cfg(not(feature = "smp"))]
            self.wait_unlock();
            // ★[SMP 内存序修正] 前因——原 CAS 成功序为 Release(沿袭 osr,为字节一致):拿锁【缺 Acquire】,
            //   弱内存序(LA/RV)下临界区读可重排到 CAS 之前——spin 等待里的 Acquire load 只与"它看到的
            //   那次解锁"同步,若 load 与 CAS 之间锁被第三核转手一轮,同步边丢失,临界区读到上任持锁者
            //   写入前的旧值(随机丢任意锁保护的更新)。try_lock 一直是 Acquire,唯 lock() 错。
            //   后果——成功序用 Acquire 建立与前任 Release unlock 的同步边。
            //   获锁 CAS 只发布 owner 标记，没有临界区 payload 需要向后继发布；
            //   真正的数据发布仍由 guard drop 的 Release store 完成。这与
            //   try_lock 已有的 Acquire 成功序一致，去掉每次热路拿锁
            //   都不必要的 Release 半边；单核构建语义不变。
            if self
                .owner
                .compare_exchange(usize::MAX, new_owner, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                assert!(new_owner < Constant::MAX_PROCESSORS);
                return MutexGuard {
                    mutex: self,
                    support_guard,
                };
            }
        }
    }

    /// ★ 非阻塞获取锁：成功返回 Some(guard)，已被占返回 None；【绝不自旋阻塞】。
    ///   用途:中断/诊断上下文(如死锁时 dump 每条 conn 状态)需读取受锁保护的数据,但又
    ///   不能在已死锁/已关中断处自旋等待。本构建未启用 preempt feature,故实现仅 before_lock
    ///   (关中断)+CAS owner;失败即 after_unlock 还原中断状态后返回 None。
    #[track_caller]
    #[inline(always)]
    pub fn try_lock(&self) -> Option<MutexGuard<T, S>> {
        let mut support_guard = S::before_lock();
        let new_owner = Instruction::get_tp();
        if self
            .owner
            .compare_exchange(usize::MAX, new_owner, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(MutexGuard {
                mutex: self,
                support_guard,
            })
        } else {
            // 未拿到锁：还原 before_lock 的中断状态后返回 None（不持锁）。
            S::after_unlock(&mut support_guard);
            None
        }
    }

    /// # Safety
    /// This is highly unsafe.
    /// You should ensure that context switch won't happen during
    /// the locked data's lifetime.
    #[inline(always)]
    pub unsafe fn sent_lock(&self) -> impl DerefMut<Target = T> + '_ {
        ForceSend::new(self.lock())
    }

    #[inline(always)]
    /// get the inner data
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

// ═══════════════════════════════════════════════════════════════════
// Deref / DerefMut / Drop
// ═══════════════════════════════════════════════════════════════════
// ★[借鉴·Chronix] 下 17 行沿用自 Chronix:os/src/sync/mutex/spin_mutex.rs

impl<'a, T: ?Sized, S: MutexSupport> Deref for MutexGuard<'a, T, S> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        unsafe { &*self.mutex.data.get() }
    }
}

impl<'a, T: ?Sized, S: MutexSupport> DerefMut for MutexGuard<'a, T, S> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<'a, T: ?Sized, S: MutexSupport> Drop for MutexGuard<'a, T, S> {
    #[inline(always)]
    fn drop(&mut self) {
        self.mutex.owner.store(usize::MAX, Ordering::Release);
        S::after_unlock(&mut self.support_guard);
    }
}
