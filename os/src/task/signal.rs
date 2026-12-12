//! 任务（TaskBlock）侧的信号相关实现：投递、屏蔽、用户处理函数分发等。

use core::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use crate::{
    mm::{vm::UserAddrSpaceOps, UserMutPtr},
    signal::{
        KSignalAct, LinuxSigInfo, SigHandler, SigInfo, SigSet, SignalAct, SignalActFlag, SIGCHLD,
        SIGCONT, SIGKILL, SIGSTOP, SS_AUTODISARM,
    },
    task::INITPROC_PID,
    trap::trap_return,
};
use alloc::sync::Arc;
use hal::{
    addr::{VirtAddr, VirtAddrHal},
    instruction::{Instruction, InstructionHal},
    pagetable::PageTableHal,
    println,
    signal::{sigreturn_trampoline_addr, UContext, UContextHal},
    trap::TrapContextHal,
};
use log::info;

use super::task::TaskBlock;

#[cfg(feature = "field_trace")]
use core::sync::atomic::{AtomicU64, Ordering};

// `SignalIntrFut` 位于阻塞 syscall 的公共热路。UnixBench 的 process/spawn
// 压力可在一个父进程上产生数十万次 SIGCHLD；逐 poll 打印既淹没真正异常，
// 又会把固定时长用例变成串口吞吐测试。保留分类累计量，并只输出前置样本和
// 固定里程碑，既能观察风暴规模/位图/掩码，也不会反过来主导工作负载。
#[cfg(feature = "field_trace")]
static SIGNAL_INTR_POLL_TOTAL: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static SIGNAL_INTR_POLL_SIGCHLD: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static SIGNAL_INTR_POLL_OTHER: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static SIGNAL_INTR_POLL_EXIT: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static SIGNAL_CHLD_ROUTE_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static SIGNAL_TERMINAL_DISPATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// Linux never restarts these wait-with-mask/timeout interfaces after a
/// handler, even when that handler was installed with SA_RESTART.
///
/// The kernel currently represents every interruption as EINTR rather than
/// Linux's internal ERESTART* family, so this is the narrow syscall-class
/// boundary needed before rewinding the saved program counter.  Operations
/// such as wait4, futex wait and ordinary slow-device I/O remain restartable.
#[inline]
fn syscall_allows_sa_restart(syscall_id: usize) -> bool {
    use crate::syscall::SyscallNum::*;

    !matches!(
        crate::syscall::SyscallNum::from_repr(syscall_id),
        Some(
            SYSCALL_IO_GETEVENTS
                | SYSCALL_EPOLL_PWAIT
                | SYSCALL_PSELECT6
                | SYSCALL_PPOLL
                | SYSCALL_NANOSLEEP
                | SYSCALL_CLOCK_NANOSLEEP
                | SYSCALL_RT_SIGSUSPEND
                | SYSCALL_RT_SIGTIMEDWAIT
                | SYSCALL_MSGRCV
                | SYSCALL_MSGSND
                | SYSCALL_SEMOP
                | SYSCALL_SEMTIMEDOP
                | SYSCALL_EPOLL_PWAIT2
        )
    )
}

/// 信号机制在 TaskBlock 上的实现
impl TaskBlock {
    /// 信号处置在线程组内是共享的：leader 改了 sigaction，
    /// 必须同步给同组每个线程，保持一致。
    pub fn set_sigaction(&self, signo: usize, sigaction: KSignalAct) {
        self.with_mut_thread_group(|tg| {
            tg.iter().for_each(|thread| {
                thread.sig_manager.lock().set_sigaction(signo, sigaction);
            });
        })
    }
    /// 设置本线程的“唤醒信号集”：这些信号到达时应把自身唤醒。
    /// SIGKILL/SIGSTOP 永远不可屏蔽唤醒，故强制并入。
    pub fn set_wake_up_sigs(&self, sigs: SigSet) {
        assert!(self.is_interruptable() || self.is_stopped());
        self.with_mut_sig_manager(|manager| {
            manager.wake_sigs = sigs | SigSet::SIGKILL | SigSet::SIGSTOP
        })
    }
    /// TCB 层的信号投递入口。
    /// 之所以放在这一层，是因为某些“唤醒信号”到来时需要立刻把任务唤醒。
    pub fn recv_sigs(self: &Arc<Self>, sig: SigInfo) {
        log::info!("[TCB]: tid {} recv signo {:?}", self.gettid(), sig);
        #[cfg(feature = "field_trace")]
        if sig.si_signo == crate::signal::SIGALRM {
            crate::println!(
                "[ITIMER_TRACE RECEIVE] tid={} pid={} cpu={} status={}",
                self.tid(),
                self.pid(),
                Instruction::get_tp(),
                self.get_status() as usize,
            );
        }
        #[cfg(feature = "cagentdiag")]
        crate::diag::cagent::tracked_signal(self.tid(), "recv", sig.si_signo);
        #[cfg(feature = "cagentdiag")]
        if sig.si_signo == crate::signal::SIGTERM {
            self.cagentdiag_term_seen
                .store(true, core::sync::atomic::Ordering::Release);
            println!(
                "[CAGENTDIAG term-recv] tid={} cpu={} state={}",
                self.tid(),
                Instruction::get_tp(),
                self.get_status() as u8,
            );
        }
        // Publish before contending on sig_manager, then publish the exact
        // post-enqueue state under that lock. This closes the producer/empty
        // consumer race without putting a lock on the no-signal hot path.
        self.mark_signal_maybe_pending();
        self.with_mut_sig_manager(|manager| {
            // A consumer may have cleared the pre-lock publication while this
            // producer waited for sig_manager. Republish after acquiring the
            // lock, before making the queue mutation visible.
            self.mark_signal_maybe_pending();
            // Linux coalesces duplicate standard signals.  Once the first
            // instance is pending, a later identical delivery carries no new
            // work and must not keep re-waking/re-enqueueing the task.  Real
            // time signals still return true for every queued instance.
            // SIGCONT has an immediate resume side effect even when its
            // standard-signal instance is already pending.  Keep that effect
            // repeatable; all other duplicate standard signals are pure
            // coalescing and need no second wake.
            let queued = manager.receive(sig);
            self.publish_signal_pending_state(manager);
            if !queued && sig.si_signo != crate::signal::SIGCONT {
                return;
            }
            // 命中唤醒集且任务正处于可中断睡眠时才唤醒它。
            // ★[netperf 卡死根因] SIGKILL 必须无条件唤醒(僵尸除外):socket 等待循环(accept/recv 的
            //   register+suspend_now)不经 set_wake_up_sigs,wake_sigs 可能为空、任务态也非 Interruptable,
            //   旧门控下 kill -9 无法唤醒 parked 在裸 accept 里的 netserver → 进程不死、监听端口
            //   12865 被占 → 下一轮 netserver bind EADDRINUSE 静默退出 → netperf 控制连接连上
            //   死尸监听器永等响应(实测卡死/no response)。无条件唤醒后,等待循环的
            //   "醒来后检查信号"路径立即以 EINTR 退出并处决 SIGKILL。
            //   对运行中任务的 spurious wake 无害(async 契约);僵尸不唤醒,避免复活已结束的 future。
            // ★[onsite·W16] SIGCONT 恢复 Stopped 任务:被 SIGTSTP/SIGSTOP 停止的任务收到 SIGCONT
            //   须置回运行态并唤醒,否则 kill -CONT / job-control fg 永远唤不醒(永久卡停)。
            //   持 sig_manager 临界区时对 task_status 做 Acquire/Release 原子快照/更新；
            //   状态字不再是锁，不会引入额外锁序。
            let ptrace_stopped = self.ptrace.lock().ptrace_stopped;
            let cont_resume =
                sig.si_signo == crate::signal::SIGCONT && self.is_stopped() && !ptrace_stopped;
            if cont_resume {
                self.set_running();
                // 恢复是 SIGCONT 投递时立即发生的副作用。若等到默认处理器，任务状态
                // 已经是 Running，处理器无法再判断这次信号是否真的完成了恢复。
                let leader = self.get_leader();
                leader.publish_wait_status(0xffff);
                leader.notify_parent_with_pid(leader.pid());
            }
            // SIGKILL 不能被“暂停态”永久挡住。仅 wake 一个仍标记 Stopped 的任务，
            // 调度包装层会再次把它挂起，永远到不了系统调用边界执行致命信号。
            let kill_resume = sig.si_signo == crate::signal::SIGKILL && self.is_stopped();
            if kill_resume {
                self.set_running();
            }
            // ★[A2·cagent 90s 静默根因] 把 SIGKILL 的"无条件唤醒"推广到【默认动作=终止进程】的一组信号。
            //   官方 cagent_testcode.sh 每项都用 `timeout Ns`,默认发 SIGTERM;而 socket 收发路径
            //   (sys_read/sys_write→Socket::read/write、sendto/sendmsg/connect)历史上既不 set_interruptable()
            //   也不 set_wake_up_sigs() → 上面两个旧条件全不成立 → SIGTERM 唤不醒 parked 任务,只能干等
            //   外层 SIGKILL,每项烧满超时(实测静默 85.57s)。A1 已给这些路径补了可中断语义;此处再补一道
            //   与之独立的兜底:即便某个等待点忘了登记唤醒集,终止类信号也一定能把任务叫醒,由等待循环的
            //   "醒来后查 pending 信号"路径转 EINTR、回到 syscall 边界执行 check_and_handle 终止进程。
            //   spurious wake 对运行中/别处等待的任务无害(async 契约,同 SIGKILL 分支的既有论证)。
            //
            //   ★ 三条约束缺一不可,否则会制造【用户可见的伪 EINTR】:
            //   ① 仅限默认动作为 Term/Core 的 5 个信号(SIGHUP/SIGINT/SIGQUIT/SIGTERM/SIGALRM),
            //      不是"任何未屏蔽 pending 信号都唤醒"。
            //   ② 排除处置为 SIG_IGN 的信号。SignalState::receive() 【不】丢弃被忽略的信号(它照样入
            //      pending 队列与 bitmap,要到下一次返回用户态 check_and_handle 才被 ign_sig_handler 消费),
            //      所以若在此唤醒,等待循环看到 `bitmap & !blocked` 非空就会返回 EINTR——而 Linux 对
            //      SIG_IGN 的信号根本不打断系统调用、也不 restart,用户会拿到凭空的 EINTR。
            //      判据与 SignalState::reset_on_exec 一致：显式 is_ignored 状态涵盖
            //      "默认就是 Ign"和"被显式设成 SIG_IGN"两种情形。
            //   ③ 排除已被 blocked_sigs 屏蔽的信号:Linux 语义下被阻塞的 SIGTERM 不打断阻塞 I/O,
            //      且等待循环的 pending 判据本就是 `bitmap & !blocked`,唤醒了也只会白跑一圈再挂回去。
            //      (SIGKILL 不可屏蔽,故它那条分支不受此限。)
            let term_default_wake = {
                const TERM_DEFAULT_SIGS: [usize; 5] = [
                    crate::signal::SIGHUP,
                    crate::signal::SIGINT,
                    crate::signal::SIGQUIT,
                    crate::signal::SIGALRM,
                    crate::signal::SIGTERM,
                ];
                TERM_DEFAULT_SIGS.contains(&sig.si_signo)
                    && !manager.blocked_sigs.contain_sig(sig.si_signo)
                    && !manager.sig_handler[sig.si_signo].is_ignored
                    && !self.is_zombie()
            };
            let should_wake = cont_resume
                || kill_resume
                || (manager.wake_sigs.contain_sig(sig.si_signo) && self.is_interruptable())
                || (sig.si_signo == crate::signal::SIGKILL && !self.is_zombie())
                || term_default_wake;
            #[cfg(feature = "field_trace")]
            if sig.si_signo == crate::signal::SIGALRM {
                crate::println!(
                    "[ITIMER_TRACE QUEUED] tid={} pid={} blocked={} actionable={} interruptable={} should_wake={}",
                    self.tid(),
                    self.pid(),
                    manager.blocked_sigs.contain_sig(sig.si_signo),
                    !manager.sig_handler[sig.si_signo].is_ignored,
                    self.is_interruptable(),
                    should_wake,
                );
            }
            #[cfg(feature = "lifecycle_diag")]
            crate::diag::lifecycle::recv(
                self.tid(),
                // recv_sigs has only &TaskBlock; pid() intentionally requires
                // an Arc because it resolves the group leader.  The targeted
                // hackbench workers are process leaders, so tid is also the
                // process id here and avoids recursive thread-group locking.
                self.tid(),
                sig.si_signo,
                self.get_status() as usize,
                should_wake,
            );
            #[cfg(feature = "smp")]
            log::info!(
                "[TCB]: tid {} signo {} in_wake_sigs={} is_interruptable={}",
                self.gettid(),
                sig.si_signo,
                manager.wake_sigs.contain_sig(sig.si_signo),
                self.is_interruptable()
            );
            if should_wake {
                self.wake();
                #[cfg(feature = "smp")]
                log::info!(
                    "[TCB]: tid {} wake() returned, recv_sigs done",
                    self.gettid()
                );
            }
            /* else if manager.wake_sigs.contain_sig(sig.si_signo) && self.is_zombie() {
                log::info!("[TCB]: wake up tid {} to finish its handle zombie", self.gettid());
                self.wake();
            } */
        });
    }
    /// 进程级信号投递。Unix 信号分进程级与线程级两类，进程级信号送达后
    /// 由线程组内任意一个未屏蔽它的线程接收即可。
    pub fn recv_sigs_process_level(&self, sig_info: SigInfo) {
        log::info!(
            "[TCB::recv_sigs_process_level]: tid {} recv signo {} at process level",
            self.tid(),
            sig_info.si_signo
        );
        self.with_mut_thread_group(|tg| {
            #[cfg(feature = "field_trace")]
            let chld_probe_seq = if sig_info.si_signo == SIGCHLD {
                Some(SIGNAL_CHLD_ROUTE_SEQ.fetch_add(1, Ordering::Relaxed) + 1)
            } else {
                None
            };
            #[cfg(feature = "cagentdiag")]
            if sig_info.si_signo == crate::signal::SIGABRT {
                println!(
                    "[ABRTDIAG process-signal] target={} cpu={} members={}",
                    self.tid(),
                    Instruction::get_tp(),
                    tg.len(),
                );
                for member in tg.iter() {
                    println!(
                        "[ABRTDIAG signal-member] tid={} state={} task={:#x} sig={:#x} sig_strong={}",
                        member.tid(),
                        member.get_status() as u8,
                        Arc::as_ptr(&member) as usize,
                        Arc::as_ptr(&member.sig_manager) as usize,
                        Arc::strong_count(&member.sig_manager),
                    );
                }
            }
            // 优先挑一个没有屏蔽该信号的线程来接收；全员屏蔽时退而求其次投给组内任一线程。
            // ★ Race-safe：高并发 fork/exec/exit 下 tg 可能已被并发退出清空，
            //   旧实现 `tg.iter().next().unwrap()` 会在此 panic 整盘（iperf 末段
            //   kill -9 风暴下可复现）。线程组全员退出时本就没有线程可投递，
            //   与 Linux 行为一致——静默丢弃即可。
            let chosen = tg
                .iter()
                .find(|thread| {
                    !thread.is_zombie()
                        && !thread.exit_has_started()
                        && !thread.sig_manager.lock().blocked_sigs.contain_sig(sig_info.si_signo)
                })
                .or_else(|| {
                    tg.iter()
                        .find(|thread| !thread.is_zombie() && !thread.exit_has_started())
                });
            let chosen_tid = chosen.as_ref().map(|t| t.tid());
            #[cfg(feature = "field_trace")]
            if let Some(seq) = chld_probe_seq {
                let suspicious = chosen
                    .as_ref()
                    .is_some_and(|thread| thread.exit_has_started());
                if seq <= 32 || seq.is_power_of_two() || suspicious {
                    crate::println!(
                        "[SIGNAL_CHLD_ROUTE] seq={} source_tid={} members={} chosen={:?} suspicious_exit_started={}",
                        seq,
                        self.tid(),
                        tg.len(),
                        chosen_tid,
                        suspicious,
                    );
                    for member in tg.iter() {
                        let vm = member.get_vm_space();
                        crate::println!(
                            "[SIGNAL_CHLD_MEMBER] seq={} tid={} status={} exit_started={} pending_exit={} zombie={} vm={:#x}",
                            seq,
                            member.tid(),
                            member.get_status() as usize,
                            member.exit_has_started(),
                            member.exit_requested(),
                            member.is_zombie(),
                            Arc::as_ptr(vm.as_arc()) as usize,
                        );
                    }
                }
            }
            if let Some(thread) = chosen {
                thread.recv_sigs(sig_info);
            } else {
                log::warn!(
                    "[recv_sigs_process_level] tg empty for signo={} — race with full-group exit, silently dropped",
                    sig_info.si_signo
                );
            }
            // ★[wait4 丢唤醒根治·SIGCHLD 错投] Linux 的 do_notify_parent 会唤醒父进程【所有】睡在
            //   wait_chldexit 上的线程;我们把 SIGCHLD 路由给"组内第一个未屏蔽线程"(通常是主线程,
            //   默认动作=忽略、随手丢弃),而真正 wait4 阻塞的可能是【另一个】工作线程——它的
            //   per-thread pending 队列里没有 SIGCHLD、也没人 wake() 它 → 满地僵尸无人收尸,
            //   cargo -j8 流水线停转(0/237 冻结,freeze dump 实测 49 僵尸+wait4 线程永眠)。
            //   补齐语义:再唤醒组内所有「wake_sigs 含此信号且可中断」的等待线程;
            //   它们醒来后由 wait_common 的"先查可回收子进程"路径完成收尸(无需依赖 pending 队列)。
            // 标准 SIGCHLD 的 pending 位可以合并，但 wait_chldexit 上的
            // “又有一个孩子可回收”不能随之合并。若 chosen 本来已有一个
            // pending SIGCHLD，recv_sigs 会按标准信号语义提前返回；旧代码
            // 又无条件排除 chosen，后续并发退出便无人唤醒它。SIGCHLD 因此
            // 必须覆盖 chosen；新投递已把它唤醒时 is_interruptable 已为假，
            // 不会形成重复入队。其他进程级信号仍保留原来的排除规则。
            let wake_all_waiters = sig_info.si_signo == SIGCHLD;
            for thread in tg.iter() {
                if thread.is_zombie()
                    || thread.exit_has_started()
                    || (!wake_all_waiters && Some(thread.tid()) == chosen_tid)
                {
                    continue;
                }
                let wants = thread.with_sig_manager(|m| m.wake_sigs.contain_sig(sig_info.si_signo));
                if wants && thread.is_interruptable() {
                    thread.wake();
                }
            }
        })
    }

    /// Wake every sibling currently sleeping in a wait-family syscall without
    /// enqueueing another signal.  Reap claim hand-off and completion use this
    /// to make competing waiters re-check the shared children table.
    pub(crate) fn wake_process_waiters(&self, signo: usize) {
        self.with_thread_group(|tg| {
            for thread in tg.iter() {
                if thread.is_zombie() || !thread.is_interruptable() {
                    continue;
                }
                let wants = thread.with_sig_manager(|m| m.wake_sigs.contain_sig(signo));
                if wants {
                    thread.wake();
                }
            }
        });
    }

    /// 子进程状态变化时向父进程投递 Linux ABI 完整的 SIGCHLD 信息。
    pub fn notify_parent(self: &Arc<Self>) {
        self.notify_parent_with_pid(self.pid());
    }

    /// Variant used by the last exiting thread.  Its caller snapshots `pid`
    /// before publishing the reapable state, because a concurrently waiting
    /// parent may then complete process teardown.
    pub(crate) fn notify_parent_with_pid(&self, process_pid: usize) {
        // 只有当存在父引用（Weak）时才尝试投递；无父引用直接返回，Weak 已失效则记录错误。
        let Some(parent_weak) = self.parent() else {
            return;
        };
        match parent_weak.upgrade() {
            Some(parent) => {
                let signo = self.exit_signal();
                let visible_pid = parent.pid_namespace().visible_id(process_pid).unwrap_or(0);
                let wait_status = self.raw_wait_status();
                let final_status = self.exit_code();
                let (si_code, si_status) = if wait_status == 0xffff {
                    (SigInfo::CLD_CONTINUED, SIGCONT as i32)
                } else if wait_status & 0xff == 0x7f {
                    (SigInfo::CLD_STOPPED, ((wait_status >> 8) & 0xff) as i32)
                } else if final_status & 0x7f != 0 {
                    let code = if final_status & 0x80 != 0 {
                        SigInfo::CLD_DUMPED
                    } else {
                        SigInfo::CLD_KILLED
                    };
                    (code, (final_status & 0x7f) as i32)
                } else {
                    (SigInfo::CLD_EXITED, ((final_status >> 8) & 0xff) as i32)
                };
                // wait4/waitid waiters are awakened by child state change even
                // when clone requested exit_signal=0 or a non-SIGCHLD signal.
                parent.wake_process_waiters(SIGCHLD);
                if signo != 0 {
                    parent.recv_sigs_process_level(SigInfo {
                        si_signo: signo,
                        si_code,
                        si_pid: Some(visible_pid),
                        si_uid: self.ruid() as u32,
                        si_status,
                        ..SigInfo::default()
                    });
                }
            }
            None => log::error!("no parent !"),
            // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/task/signal.rs
        }
    }

    /// signal manager should check the signal queue
    /// before a task return form kernel to user
    /// and make correspond handle action
    /// if return true, need to restart the system call if it returns SIGINTR
    pub fn check_and_handle(self: &Arc<Self>, mut is_intr: bool, old_a0: usize) {
        if !self.signal_maybe_pending() {
            #[cfg(feature = "lifecycle_diag")]
            crate::diag::lifecycle::fast_signal(true);
            return;
        }
        #[cfg(feature = "lifecycle_diag")]
        let mut handled_any = false;
        loop {
            let mut sig_manager = self.sig_manager.lock();

            // 队列空了就结束本轮处理。
            let next = sig_manager.dequeue_one();
            self.publish_signal_pending_state(&sig_manager);
            let Some(sig) = next else {
                #[cfg(feature = "lifecycle_diag")]
                crate::diag::lifecycle::fast_signal(!handled_any);
                break;
            };
            #[cfg(feature = "lifecycle_diag")]
            {
                handled_any = true;
            }

            // A traced task reports every ordinary signal at a stable saved
            // user-context boundary before applying its handler/default
            // action.  PTRACE_CONT(data=0) can suppress it; a non-zero data
            // value is re-queued once with an explicit bypass marker.
            if crate::syscall::process::ptrace_intercept_signal(self, sig) {
                drop(sig_manager);
                return;
            }

            #[cfg(feature = "smp")]
            log::info!(
                "[check_and_handle] tid={} signo={} is_user={}",
                self.tid(),
                sig.si_signo,
                sig_manager.sig_handler[sig.si_signo].is_user
            );

            // assert!(sig.si_signo != 0);
            let sig_action = sig_manager.sig_handler[sig.si_signo];
            #[cfg(feature = "field_trace")]
            if sig.si_signo == crate::signal::SIGALRM {
                crate::println!(
                    "[ITIMER_TRACE DISPATCH] tid={} pid={} user={} ignored={} flags={:#x} intr={}",
                    self.tid(),
                    self.pid(),
                    sig_action.is_user,
                    sig_action.is_ignored,
                    sig_action.sa.sa_flags,
                    is_intr,
                );
            }
            #[cfg(feature = "lifecycle_diag")]
            crate::diag::lifecycle::dispatch(
                self.tid(),
                self.pid(),
                sig.si_signo,
                sig_action.is_user,
                self.get_status() as usize,
            );
            let sa_flags = SignalActFlag::from_bits_truncate(sig_action.sa.sa_flags);

            #[cfg(feature = "field_trace")]
            let terminal_probe_seq = if matches!(
                sig.si_signo,
                crate::signal::SIGKILL | crate::signal::SIGTERM | SIGCHLD
            ) {
                Some(SIGNAL_TERMINAL_DISPATCH_SEQ.fetch_add(1, Ordering::Relaxed) + 1)
            } else {
                None
            };
            #[cfg(feature = "field_trace")]
            if let Some(seq) = terminal_probe_seq {
                if seq <= 64 || seq.is_power_of_two() {
                    let vm = self.get_vm_space();
                    crate::println!(
                        "[SIGNAL_DISPATCH_PROBE] seq={} phase=before tid={} pid={} signo={} user={} ignored={} status={} exit_started={} pending_exit={} vm={:#x}",
                        seq,
                        self.tid(),
                        self.pid(),
                        sig.si_signo,
                        sig_action.is_user,
                        sig_action.is_ignored,
                        self.get_status() as usize,
                        self.exit_has_started(),
                        self.exit_requested(),
                        Arc::as_ptr(vm.as_arc()) as usize,
                    );
                }
            }

            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::tracked_signal(self.tid(), "dispatch", sig.si_signo);
            let trap_cx = self.trap_context.exclusive_access();

            // Job-control stops are resumed through restart_syscall so the
            // timeout saved by the interrupted operation keeps its original
            // absolute deadline across SIGSTOP/SIGCONT.  No userspace signal
            // frame is involved in this default-action path.
            let job_control_restart = is_intr
                && self.has_restart_block()
                && !sig_action.is_user
                && matches!(
                    sig.si_signo,
                    crate::signal::SIGSTOP
                        | crate::signal::SIGTSTP
                        | crate::signal::SIGTTIN
                        | crate::signal::SIGTTOU
                        | crate::signal::SIGCONT
                );
            if job_control_restart {
                *trap_cx.sepc() -= 4;
                trap_cx
                    .set_syscall_id(crate::syscall::SyscallNum::SYSCALL_RESTART_SYSCALL as usize);
                is_intr = false;
            }

            // SA_RESTART only applies to restartable syscall classes.
            // sigsuspend/poll/select/timed waits must expose EINTR even when
            // their handler carries SA_RESTART.
            let interrupted_syscall = trap_cx.syscall_id();
            if is_intr
                && sa_flags.contains(SignalActFlag::SA_RESTART)
                && syscall_allows_sa_restart(interrupted_syscall)
            {
                *trap_cx.sepc() -= 4;
                if self.has_restart_block() {
                    trap_cx.set_syscall_id(
                        crate::syscall::SyscallNum::SYSCALL_RESTART_SYSCALL as usize,
                    );
                } else {
                    trap_cx.set_ret_nth(0, old_a0);
                }
                is_intr = false
            }

            // A userspace handler without a restart decision exposes EINTR.
            // Do not leave a timeout-bearing restart block behind for a later,
            // unrelated restart_syscall or job-control transition.
            if is_intr && sig_action.is_user && self.has_restart_block() {
                self.clear_restart_block();
            }

            // 处置不是用户处理函数时（默认动作/忽略），直接在内核里跑掉，继续下一轮。
            if !sig_action.is_user {
                drop(sig_manager);
                let handler = unsafe {
                    core::mem::transmute::<*const (), SigHandler>(
                        sig_action.sa.sa_handler as *const (),
                    )
                };
                handler(sig.si_signo as i32);
                #[cfg(feature = "field_trace")]
                if let Some(seq) = terminal_probe_seq {
                    if seq <= 64 || seq.is_power_of_two() || self.exit_has_started() {
                        let vm = self.get_vm_space();
                        crate::println!(
                            "[SIGNAL_DISPATCH_PROBE] seq={} phase=after-default tid={} pid={} signo={} status={} exit_started={} pending_exit={} zombie={} vm={:#x}",
                            seq,
                            self.tid(),
                            self.pid(),
                            sig.si_signo,
                            self.get_status() as usize,
                            self.exit_has_started(),
                            self.exit_requested(),
                            self.is_zombie(),
                            Arc::as_ptr(vm.as_arc()) as usize,
                        );
                    }
                }
                // A fatal default disposition commits exit synchronously and
                // may already have exchanged this task's address space for the
                // shared zombie VM. Never dequeue a following userspace signal
                // and attempt to build its frame in that dead address space.
                if self.exit_has_started() || self.is_zombie() {
                    return;
                }
                continue;
            }

            // —— 以下为投递到用户态自定义处理函数的路径 ——
            self.rseq_mark_abort();
            crate::syscall::process::rseq_prepare_user(self);
            let old_blocked_sigs = self
                .take_wait_sigmask_restore()
                .unwrap_or(sig_manager.blocked_sigs); // 处理结束后用于恢复
                                                      // 处理期间默认屏蔽当前信号，除非置了 SA_NODEFER。
            if !sa_flags.contains(SignalActFlag::SA_NODEFER) {
                sig_manager.blocked_sigs.add_sig(sig.si_signo);
            }
            // 叠加 action 自带的额外屏蔽集。
            sig_manager.blocked_sigs |= sig_action.sa.sa_mask[0];
            // 后续构造用户信号帧可能触发缺页和物理帧回收。帧分配器在 OOM 自救时会检查
            // 当前任务的待决信号；若仍持有这把锁，同一 hart 会递归获取 sig_manager 并 panic。
            // 此后只使用上面复制出的 action/mask，先释放锁不改变信号屏蔽语义。
            drop(sig_manager);
            // 保存浮点/扩展寄存器现场。
            trap_cx.fx_encounter_signal();

            // 修改点 第七次-20：SA_ONSTACK 信号投递改用 sigaltstack 备用栈。
            // 原代码片段：
            //   注释明确“now we dont support this flag”。
            // 修改后的代码：
            //   当 action 带 `SA_ONSTACK` 且当前任务配置了未禁用的 sigaltstack 时，
            //   从 `ss_sp + ss_size` 作为栈顶压入 ucontext/siginfo；否则继续使用原用户栈。
            // 修改原因说明：
            //   报告 P1-1 指出 SA_ONSTACK 服务 sigaltstack/pselect/fanotify 等具体用例。
            //   该改造不重写完整信号框架，只把已保存的备用栈接入现有投递路径，
            //   保持 SA_SIGINFO/SA_RESTART/SA_NODEFER 既有行为不回退。
            let alt = self.sigaltstack();
            let current_sp = *trap_cx.sp();
            let was_on_alt_stack = alt.contains_sp(current_sp);
            let switch_to_alt_stack = sa_flags.contains(SignalActFlag::SA_ONSTACK)
                && !alt.is_disabled()
                && !was_on_alt_stack;
            let alt_bounds = if was_on_alt_stack || switch_to_alt_stack {
                Some((
                    alt.ss_sp,
                    alt.end()
                        .expect("enabled sigaltstack must have a non-overflowing end address"),
                ))
            } else {
                None
            };
            let stack_top = if switch_to_alt_stack {
                alt_bounds
                    .expect("switching to altstack requires validated bounds")
                    .1
            } else {
                current_sp
            };
            let reported_alt = alt.reported_at(current_sp);

            // 在选定栈顶下方按架构 ABI 对齐并压入 UContext。uc_link 串起嵌套
            // 信号帧；rt_sigreturn 成功后逐层弹回，fork 也能继承当前链。
            let previous_context = self.sig_ucontext_ptr();
            let Some(ucontext_sp) = UContext::frame_start(stack_top) else {
                self.set_sig_ucontext_ptr(previous_context);
                self.recv_sigs_process_level(SigInfo {
                    si_signo: SIGKILL,
                    si_code: SigInfo::CLD_EXITED,
                    si_pid: None,
                    ..SigInfo::default()
                });
                return;
            };
            let Some(siginfo_sp) = ucontext_sp.checked_sub(size_of::<LinuxSigInfo>()) else {
                self.set_sig_ucontext_ptr(previous_context);
                self.recv_sigs_process_level(SigInfo {
                    si_signo: SIGKILL,
                    si_code: SigInfo::CLD_EXITED,
                    si_pid: None,
                    ..SigInfo::default()
                });
                return;
            };
            let Some(frame_end) = ucontext_sp.checked_add(size_of::<UContext>()) else {
                self.set_sig_ucontext_ptr(previous_context);
                self.recv_sigs_process_level(SigInfo {
                    si_signo: SIGKILL,
                    si_code: SigInfo::CLD_EXITED,
                    si_pid: None,
                    ..SigInfo::default()
                });
                return;
            };
            if let Some((alt_start, alt_end)) = alt_bounds {
                // Validate the complete frame before writing its first byte.
                // Merely probing each object against the process VM is not
                // enough: an undersized/nested altstack may have another
                // writable mapping immediately below it, which must not be
                // silently overwritten.
                if siginfo_sp < alt_start || frame_end > alt_end {
                    self.set_sig_ucontext_ptr(previous_context);
                    self.recv_sigs_process_level(SigInfo {
                        si_signo: SIGKILL,
                        si_code: SigInfo::CLD_EXITED,
                        si_pid: None,
                        ..SigInfo::default()
                    });
                    return;
                }
            }
            let ucontext = UContext::save_current_context(
                old_blocked_sigs.bits(),
                previous_context,
                reported_alt.ss_sp,
                reported_alt.ss_flags,
                reported_alt.ss_size,
                trap_cx,
            );
            #[cfg(feature = "field_trace")]
            if sig.si_signo == SIGCHLD {
                let vm = self.get_vm_space();
                crate::println!(
                    "[SIGNAL_CHLD_FRAME] tid={} pid={} status={} exit_started={} pending_exit={} vm={:#x} handler={:#x} flags={:#x} interrupted_sp={:#x} frame={:#x}..{:#x} siginfo={:#x}",
                    self.tid(),
                    self.pid(),
                    self.get_status() as usize,
                    self.exit_has_started(),
                    self.exit_requested(),
                    Arc::as_ptr(vm.as_arc()) as usize,
                    sig_action.sa.sa_handler,
                    sig_action.sa.sa_flags,
                    current_sp,
                    ucontext_sp,
                    frame_end,
                    siginfo_sp,
                );
            }
            if !self.push_to_user_stack(ucontext_sp, ucontext) {
                self.set_sig_ucontext_ptr(previous_context);
                // 压不进 = 用户栈不可写(帧耗尽 or 栈溢出 guard 页)。杀该进程,内核继续活。
                log::error!(
                    "[signal] tid={} pid={} signo={} 信号帧压栈失败 frame_sp={:#x} interrupted_sp={:#x} siginfo_sp={:#x} frame_end={:#x} handler={:#x} flags={:#x} previous={:#x} on_alt={} alt={:#x}..{:#x} frames_free={} — force-kill 进程",
                    self.tid(),
                    self.pid(),
                    sig.si_signo,
                    ucontext_sp,
                    current_sp,
                    siginfo_sp,
                    frame_end,
                    sig_action.sa.sa_handler,
                    sig_action.sa.sa_flags,
                    previous_context,
                    switch_to_alt_stack,
                    alt.ss_sp,
                    alt.end().unwrap_or(0),
                    crate::mm::allocator::remaining_frames(),
                );
                self.recv_sigs_process_level(SigInfo {
                    si_signo: SIGKILL,
                    si_code: SigInfo::CLD_EXITED,
                    si_pid: None,
                    ..SigInfo::default()
                });
                return;
            }
            self.set_sig_ucontext_ptr(ucontext_sp);

            // 所有信号处理函数的首个参数都是信号号。
            trap_cx.set_arg_nth(0, sig.si_signo);

            // Linux 两个目标架构都固定构造 rt_sigframe，并总把 a1/a2
            // 指向 siginfo/ucontext；未声明 SA_SIGINFO 的一参处理函数会按
            // ABI 自然忽略额外参数。固定布局也让 handler 的栈指针始终
            // 指向帧首，嵌套和 unwind 不再依赖 action 分支。
            trap_cx.set_arg_nth(2, ucontext_sp);
            let siginfo_v = LinuxSigInfo::from(sig);
            if !self.push_to_user_stack(siginfo_sp, siginfo_v) {
                self.set_sig_ucontext_ptr(previous_context);
                log::error!(
                    "[signal] tid={} signo={} siginfo 压栈失败 sp={:#x} frames_free={} — force-kill 进程",
                    self.tid(),
                    sig.si_signo,
                    siginfo_sp,
                    crate::mm::allocator::remaining_frames(),
                );
                self.recv_sigs_process_level(SigInfo {
                    si_signo: SIGKILL,
                    si_code: SigInfo::CLD_EXITED,
                    si_pid: None,
                    ..SigInfo::default()
                });
                return;
            }
            trap_cx.set_arg_nth(1, siginfo_sp);

            // SS_AUTODISARM makes the alternate stack unavailable while this
            // handler runs.  The pre-entry configuration is already captured
            // in uc_stack and rt_sigreturn restores it atomically with the
            // interrupted context.
            if switch_to_alt_stack && alt.ss_flags == SS_AUTODISARM {
                self.set_sigaltstack(crate::signal::SigAltStack::disabled());
            }

            // 让陷入上下文从用户处理函数入口继续执行。
            *trap_cx.sepc() = sig_action.sa.sa_handler as *const usize as usize;
            *trap_cx.sp() = siginfo_sp;
            // ra 指向 sigreturn 跳板：处理函数返回后由它发起 sys_sigreturn。
            *trap_cx.ra() = sigreturn_trampoline_addr();
            *trap_cx.tp() = ucontext.uc_mcontext.get_tp();

            // 一次只投递一个用户处理函数，余下信号待 sigreturn 后再处理。
            break;
        }
        // A default disposition can consume the signal without constructing
        // a userspace frame.  In that case no rt_sigreturn will occur, so the
        // kernel must restore a deferred temporary mask itself.
        if let Some(mask) = self.take_wait_sigmask_restore() {
            self.sig_manager.lock().set_sigmask(mask);
        }
    }

    /// DRY helper：在投递信号时把 UContext / siginfo_t 压入用户栈。
    /// 把两处“校验可写 → 写入”的同形样板塌成一份；锁仅在校验期间短暂持有，
    /// 与原内联写法一致（guard 临时量在 `ensure_write` 语句结束即释放，随后 `write` 不持锁）。
    /// ★[buildstorm 218/237 崩修复] 返回是否成功,【绝不 unwrap】:用户栈页调不进(帧耗尽/栈溢出
    ///   guard 页)是用户进程侧故障,旧 unwrap 让整机替一个进程陪葬(全内核 panic 关机)。
    ///   Linux 语义=信号帧压不进则 force_sigsegv 杀该进程;调用方据 false 走 kill 路径。
    #[must_use]
    fn push_to_user_stack<T>(&self, new_sp: usize, val: T) -> bool {
        // 锁守卫为本 let 语句的临时量，语句结束（`;`）即释放，确保后续 write 不再持锁，
        // 与原内联“先 ensure_write 取得 slot、再单独 write”的持锁时长逐字一致。
        let vm_space = self.get_vm_space();
        let mut vm = vm_space.lock();
        let Some(slot) = UserMutPtr::new(new_sp as *mut T).ensure_write(&mut vm) else {
            // This path is rare and terminal for the userspace task.  Capture
            // both VMA and PTE state here so a timeout-induced signal failure
            // cannot be misdiagnosed as generic OOM from the outer log alone.
            let end = new_sp.checked_add(size_of::<T>()).unwrap_or(usize::MAX);
            let first = VirtAddr(new_sp).floor();
            let last = VirtAddr(end).ceil();
            let start_vma = vm.get_area_view(VirtAddr(new_sp));
            let end_vma = end
                .checked_sub(1)
                .and_then(|addr| vm.get_area_view(VirtAddr(addr)));
            log::error!(
                "[SIGNAL_FRAME_PROBE] tid={} addr={:#x} end={:#x} size={} align={} addr_align={} first_vpn={:#x} last_vpn={:#x} start_vma={:?} end_vma={:?}",
                self.tid(),
                new_sp,
                end,
                size_of::<T>(),
                align_of::<T>(),
                new_sp % align_of::<T>(),
                first.0,
                last.0,
                start_vma,
                end_vma,
            );
            for vpn in first..last {
                let pte = vm.get_page_table().find_pte_copy(vpn);
                log::error!(
                    "[SIGNAL_FRAME_PTE] tid={} vpn={:#x} pte={:#x} level={}",
                    self.tid(),
                    vpn.0,
                    pte.map_or(0, |(entry, _)| entry.bits),
                    pte.map_or(usize::MAX, |(_, level)| level),
                );
            }
            return false;
        };
        drop(vm);
        slot.write(val);
        true
    }
}

/// 一个 Future：监测目标任务是否收到了未被屏蔽的（可中断）信号。
/// 一旦有这类信号挂起就 Ready，用于让阻塞型系统调用被信号打断。
pub struct SignalIntrFut {
    /// 被监测的任务
    pub task: Arc<TaskBlock>,
    /// 当前的信号屏蔽掩码（掩码外的信号才算“可中断”）
    pub mask: SigSet,
}

impl Future for SignalIntrFut {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        // 挂起位图中落在屏蔽集之外、**且处置不是忽略**的部分若非空，说明有可中断信号到达。
        //
        // ★[伪 EINTR 根治] 这里必须排除 SIG_IGN，理由与 `recv_sigs` 的 term_default_wake 第 ②
        //   条完全相同、但后果严重得多：`interruptible_await` 进场时做的是
        //   `set_wake_up_sigs(!mask)`——把**所有**未屏蔽信号纳入唤醒集。而 `SignalState::receive()`
        //   并不像 Linux 那样在生成期丢弃被忽略的信号，它照样入 bitmap。于是只要进程有一个
        //   pending 的 SIGCHLD（默认处置即 ign_sig_handler），本 future 就会在 DualSelect 的
        //   **第一次 poll** 直接 Ready → 阻塞的 read(sockfd) 凭空返回 EINTR。
        //   而 `check_and_handle` 的 SA_RESTART 回滚只对「被 dequeue 的那个信号且其 sa_flags 含
        //   SA_RESTART」生效，默认处置 sa_flags=0 → EINTR 直接漏给用户态。
        //   cagent 父进程 fork/wait 子进程是常态，SIGCHLD 必然 pending，这不是窄窗口而是必然触发。
        //   Linux 语义下被忽略的信号根本不打断系统调用，故此处按处置过滤才是正确行为。
        // Keep one action-aware pending predicate for every blocking syscall,
        // so ignored SIGCHLD cannot become EINTR in only one wait path.
        let (has_actionable_signal, pending_bits, blocked_bits, sigchld_ignored) = {
            let manager = self.task.sig_manager.lock();
            (
                manager.has_actionable_pending(self.mask),
                manager.bitmap.bits(),
                self.mask.bits(),
                manager.sig_handler[SIGCHLD].is_ignored,
            )
        };
        // ★[exec兄弟终止根治] pending_exit 置位(另一核 exec 正在终止本线程)也须打断等待:否则 parked 在
        //   futex/阻塞IO 的兄弟永远走不到 trap 返回点检查 pending_exit → exec 空等满 5s 超时强杀 → 忙自旋+
        //   Resched IPI 洪水 = IPI 风暴活锁(RV 挂死看门狗自杀)。打断后回 syscall 边界即 do_exit(0) 静默退出。
        if !has_actionable_signal && !self.task.exit_requested() {
            return Poll::Pending;
        }
        #[cfg(feature = "field_trace")]
        {
            let exit_requested = self.task.exit_requested();
            let total = SIGNAL_INTR_POLL_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
            let sigchld_mask = 1usize << (SIGCHLD - 1);
            let sigchld = if pending_bits & sigchld_mask != 0 {
                SIGNAL_INTR_POLL_SIGCHLD.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                SIGNAL_INTR_POLL_SIGCHLD.load(Ordering::Relaxed)
            };
            let other = if pending_bits & !sigchld_mask != 0 {
                SIGNAL_INTR_POLL_OTHER.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                SIGNAL_INTR_POLL_OTHER.load(Ordering::Relaxed)
            };
            let exit = if exit_requested {
                SIGNAL_INTR_POLL_EXIT.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                SIGNAL_INTR_POLL_EXIT.load(Ordering::Relaxed)
            };
            // A process-heavy benchmark can legitimately poll the same
            // pending SIGCHLD millions of times.  Preserve the first samples
            // and monotonic category totals without turning the serial probe
            // itself into the workload.
            if total <= 32 || total % 262_144 == 0 || exit_requested {
                crate::println!(
                    "[SIGNAL_INTR_TRACE] seq={} sigchld={} other={} exit={} tid={} pid={} actionable={} exit_requested={} pending={:#x} blocked={:#x} sigchld_ignored={}",
                    total,
                    sigchld,
                    other,
                    exit,
                    self.task.tid(),
                    self.task.pid(),
                    has_actionable_signal,
                    exit_requested,
                    pending_bits,
                    blocked_bits,
                    sigchld_ignored,
                );
            }
        }
        Poll::Ready(())
    }
}

/// 把一个「会阻塞等对端」的 future 包成【可被未屏蔽信号打断】：
///   有未屏蔽挂起信号先到 → 返回 `Err(())`（调用方据此回 EINTR）；否则 `Ok(future 结果)`。
///
/// ★ 修复（hackbench 400 进程拆解卡死根因）：原本 blocking read/write/recv/send 卡在
///   pipe/socketpair 收发时，任务态是 `Running`、`wake_sigs` 不含终止信号 → 连 SIGKILL 都因
///   `check_and_handle` 永远到不了而杀不掉（Agent 定位）。进入前置 `Interruptable` + 唤醒集=未屏蔽信号，
///   用 `DualSelect` 让 IO future 与 `SignalIntrFut` 竞争：信号胜出即返回 → 上层回 EINTR → syscall 边界
///   `check_and_handle` 得以运行、投递/终止 → 进程可被回收。
///
/// 仅供 pipe / socketpair / tty 等真会阻塞等对端的路径使用；普通磁盘文件不经此路径、零影响。
/// `SignalIntrFut` 仅在确有未屏蔽 pending 信号时 Ready，无信号的正常收发热路径不受影响（不碰 TCP 吞吐）。
pub async fn interruptible_await<F: core::future::Future>(fut: F) -> Result<F::Output, ()> {
    use crate::utils::async_utils::{DualSelect, SelectSide};
    let Some(task) = crate::processor::processor::current_task() else {
        // 无当前任务上下文（不应发生于 syscall）：退回不可打断 await，行为同原实现。
        return Ok(fut.await);
    };
    let task = task.clone();
    let mask = task.sig_manager.lock().blocked_sigs;
    task.set_interruptable();
    task.set_wake_up_sigs(!mask);
    let winner = DualSelect::new(
        fut,
        SignalIntrFut {
            task: task.clone(),
            mask,
        },
    )
    .await;
    task.set_running();
    match winner {
        SelectSide::Output1(out) => Ok(out),
        SelectSide::Output2(_) => Err(()),
    }
}
