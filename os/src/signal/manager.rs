//! 信号管理器
//! 每个进程与线程都各自拥有一个信号管理器，
//! 负责接收信号、检查信号并对其进行处理。

use core::arch::global_asm;

use crate::mm::vm::{KernVmSpaceHal, UserAddrSpaceOps};
use crate::processor::processor::{current_task, current_trap_cx};
use alloc::collections::{btree_map::BTreeMap, vec_deque::VecDeque};
use hal::{addr::VirtAddr, signal::*};
use log::*;

use super::{
    action::KSignalAct, get_default_handler, SigInfo, SigSet, SIGKILL, SIGRTMAX, SIGRTMIN, SIGSTOP,
};

pub struct SignalState {
    /// 等待处理的标准信号队列
    pub pending_sigs: VecDeque<SigInfo>,
    /// 等待处理的实时信号队列
    /// 信号号越小优先级越高；
    /// 同一实时信号可同时排入多个实例
    pub pending_rt_sigs: BTreeMap<usize, VecDeque<SigInfo>>,
    /// 用于防止标准信号重复入队的位图
    pub bitmap: SigSet,
    /// 当前被屏蔽的信号集
    pub blocked_sigs: SigSet,
    /// 每个信号对应的处理动作表
    pub sig_handler: [KSignalAct; SIGRTMAX + 1],
    /// 可触发唤醒的信号集
    pub wake_sigs: SigSet,
}

impl SignalState {
    /// Whether either pending queue contains at least one signal.
    ///
    /// Callers use this only while holding the signal-manager lock. Keeping
    /// the authoritative test beside the queues prevents an external hint
    /// from being cleared while a blocked or real-time signal is still queued.
    #[inline]
    pub fn has_pending(&self) -> bool {
        !self.pending_sigs.is_empty()
            || self.pending_rt_sigs.values().any(|queue| !queue.is_empty())
    }

    /// 构造一个全新的信号管理器
    pub fn new() -> Self {
        Self {
            pending_sigs: VecDeque::new(),
            pending_rt_sigs: BTreeMap::new(),
            bitmap: SigSet::empty(),
            blocked_sigs: SigSet::empty(),
            sig_handler: core::array::from_fn(|idx| KSignalAct::new(idx, false)),
            wake_sigs: SigSet::empty(),
        }
    }
    pub fn from_another(sig_manager: &SignalState) -> Self {
        // fork/clone 创建的新任务继承信号处置与调用线程的阻塞掩码，
        // 但不继承 pending 队列和阻塞等待期间临时登记的 wake_sigs。
        // Linux 的 fork(2) 明确要求子进程从空 pending 集开始，同时
        // 保留父线程的 signal mask；把 blocked_sigs 清零会让 fork 后
        // 本应继续屏蔽的信号提前交付。
        Self {
            pending_sigs: VecDeque::new(),
            pending_rt_sigs: BTreeMap::new(),
            bitmap: SigSet::empty(),
            blocked_sigs: sig_manager.blocked_sigs,
            sig_handler: sig_manager.sig_handler,
            wake_sigs: SigSet::empty(),
        }
    }
    /// 信号管理器接收一个新到来的信号。
    /// 依据 Linux 手册，对同一信号的多次到来，
    /// 进程只会保留第一个实例所携带的信息。
    pub fn receive(&mut self, signo_info: SigInfo) -> bool {
        let number = signo_info.si_signo;
        match number >= SIGRTMIN {
            false => match self.bitmap.contain_sig(number) {
                // Standard signals are coalesced.  Reporting that no new
                // instance was queued lets the caller avoid repeatedly
                // waking the same task during a signal fan-out storm.
                true => false,
                false => {
                    self.bitmap.add_sig(number);
                    self.pending_sigs.push_back(signo_info);
                    true
                }
            },
            true => {
                assert!(number >= SIGRTMIN);
                assert!(number <= SIGRTMAX);
                self.pending_rt_sigs
                    .entry(number)
                    .or_insert_with(VecDeque::new)
                    .push_back(signo_info);
                true
            }
        }
    }

    /// 返回当前所有处于等待状态的信号
    pub fn pending_sigs(&self) -> SigSet {
        let mut collected = SigSet::empty();
        self.pending_sigs
            .iter()
            .for_each(|info| collected.add_sig(info.si_signo));
        self.pending_rt_sigs
            .iter()
            .filter(|(_, queue)| !queue.is_empty())
            .for_each(|(&number, _)| collected.add_sig(number));
        collected
    }

    /// 查看 pending 信号中是否存在落在 expected 集合内的 SigInfo，
    /// 若有则返回首个命中项（只是窥视，不出队）
    pub fn check_pending(&mut self, expected: SigSet) -> Option<SigInfo> {
        let hits = self.bitmap & expected;
        if !hits.is_empty() {
            return match self
                .pending_sigs
                .iter()
                .find(|info| hits.contain_sig(info.si_signo))
            {
                Some(&info) => Some(info),
                None => {
                    log::warn!("[SignalState] check_pending failed, should not happen");
                    None
                }
            };
        }
        // 标准信号里没有满足期望的，
        // 转去检查实时信号
        self.pending_rt_sigs
            .iter()
            .find(|(&number, queue)| expected.contain_sig(number) && !queue.is_empty())
            .and_then(|(_, queue)| queue.front().cloned())
    }

    /// 仅返回布尔结果：是否存在落在 expected 内的待处理信号，
    /// 存在则返回 true
    pub fn check_pending_flag(&self, expected: SigSet) -> bool {
        let hits = self.bitmap & expected;
        match hits.is_empty() {
            true => self
                .pending_rt_sigs
                .iter()
                .any(|(&number, queue)| expected.contain_sig(number) && !queue.is_empty()),
            false => true,
        }
    }

    /// Return whether a pending signal may actually interrupt a blocking
    /// operation under the supplied mask.
    ///
    /// This is deliberately separate from the raw pending query used by
    /// sigpending, sigtimedwait and wait-family code: an ignored signal must
    /// never manufacture EINTR.
    #[inline]
    pub fn has_actionable_pending(&self, blocked: SigSet) -> bool {
        // SIGKILL and SIGSTOP cannot be blocked even if a transient syscall
        // mask still contains their bits.
        let effective_blocked = blocked & !(SigSet::SIGKILL | SigSet::SIGSTOP);

        // The no-pending path is a single bitmap test.  When signals do exist,
        // visit only set bits rather than scanning all 64 signal numbers.
        let mut pending_bits = (self.bitmap & !effective_blocked).bits();
        while pending_bits != 0 {
            let signo = pending_bits.trailing_zeros() as usize + 1;
            if !self.sig_handler[signo].is_ignored {
                return true;
            }
            pending_bits &= pending_bits - 1;
        }

        // Real-time signals are queued outside the standard-signal bitmap.
        self.pending_rt_sigs.iter().any(|(&signo, queue)| {
            !queue.is_empty()
                && !effective_blocked.contain_sig(signo)
                && !self.sig_handler[signo].is_ignored
        })
    }

    /// 返回那些处理动作已由用户自定义的信号集合
    pub fn user_define_sets(&self) -> SigSet {
        let mut collected = SigSet::empty();
        self.sig_handler
            .iter()
            .enumerate()
            .filter(|(_, action)| action.is_user)
            .for_each(|(idx, _)| collected.add_sig(idx));
        collected
    }

    /// 信号管理器为某个信号设置处理动作
    pub fn set_sigaction(&mut self, signo: usize, sigaction: KSignalAct) {
        if matches!(signo, SIGSTOP | SIGKILL) {
            warn!("SIGKILL or SIGSTOP cannot be caught or ignored");
            return;
        }
        match signo <= SIGRTMAX {
            true => self.sig_handler[signo] = sigaction,
            false => {}
        }
    }

    /// 取出一个待处理信号交付处理，
    /// 由 `check_and_handle` 调用
    pub fn dequeue_one(&mut self) -> Option<SigInfo> {
        // 当标准信号与实时信号同时处于等待状态时，
        // 本系统与多数实现一样，优先交付标准信号。
        // 第一阶段：检查标准信号
        let total = self.pending_sigs.len();
        let mut visited = 0usize;
        for _ in 0..total {
            let entry = self.pending_sigs.pop_front().unwrap();
            visited += 1;
            let deliverable = entry.si_signo == SIGKILL
                || entry.si_signo == SIGSTOP
                || !self.blocked_sigs.contain_sig(entry.si_signo);
            if deliverable {
                self.bitmap.remove_sig(entry.si_signo);
                log::info!("[SignalState] dequeue standard signal {:?}", entry);
                return Some(entry);
            }
            // 当前无法处理，重新塞回队尾等待解除屏蔽
            self.pending_sigs.push_back(entry);
        }
        assert!(visited == total);
        // 第二阶段：检查实时信号
        for (&number, queue) in self.pending_rt_sigs.iter_mut() {
            assert!(number >= SIGRTMIN);
            assert!(number <= SIGRTMAX);
            if self.blocked_sigs.contain_sig(number) {
                continue;
            }
            match queue.pop_front() {
                Some(entry) => {
                    log::info!(
                        "[SignalState] dequeue real-time signal {:?}, current queue len {}",
                        entry,
                        queue.len()
                    );
                    return Some(entry);
                }
                None => {}
            }
        }
        log::debug!("[SignalState] no signals to be handled");
        None
    }

    /// 从 expected 集合中取出一个待处理信号
    pub fn dequeue_expected_one(&mut self, expected: SigSet) -> Option<SigInfo> {
        let hits = self.bitmap & expected;
        if !hits.is_empty() {
            let target = self
                .pending_sigs
                .iter()
                .position(|entry| hits.contain_sig(entry.si_signo));
            return match target {
                Some(idx) => {
                    self.bitmap.remove_sig(self.pending_sigs[idx].si_signo);
                    self.pending_sigs.remove(idx)
                }
                None => {
                    log::warn!("[SignalState] dequeue_expected failed, should not happen");
                    None
                }
            };
        }
        for (&number, queue) in self.pending_rt_sigs.iter_mut() {
            if expected.contain_sig(number) && !queue.is_empty() {
                return queue.pop_front();
            }
        }
        log::warn!(
            "[SignalState] no expected signals, expected: {:?}",
            expected
        );
        None
    }

    /// 重置信号管理器（用于 exec 时）
    /// 参考 https://man7.org/linux/man-pages/man7/signal.7.html
    pub fn reset_on_exec(&mut self) {
        // 一、信号处置策略
        // execve(2) 期间，已被安装处理函数的信号其处置恢复为默认，
        // 而被忽略的信号其处置保持不变。
        for number in 1..SIGRTMAX {
            let current_action = self.sig_handler[number];
            // 处理方式为忽略，分两种情形：
            // 1. 默认动作本就是 IGN；
            // 2. 默认动作并非 IGN，但被显式设为了 SIG_IGN。
            // 这两种情形都维持原状不动
            let ignored = current_action.is_ignored;
            match ignored {
                true => {}
                false => {
                    let reset_action = KSignalAct::new(number, false);
                    self.sig_handler[number] = reset_action;
                }
            }
        }
        // 二、信号屏蔽集与待处理信号
        // 信号屏蔽集会在 execve(2) 前后得以保留，
        // 待处理信号集同样在 execve(2) 前后保持不变。
    }

    pub fn get_sigmask(&self) -> SigSet {
        self.blocked_sigs
    }

    pub fn set_sigmask(&mut self, mask: SigSet) {
        // STOP 与 KILL 不可被屏蔽
        let mut effective = mask;
        effective.remove(SigSet::SIGSTOP | SigSet::SIGKILL);
        self.blocked_sigs = effective;
    }
}
