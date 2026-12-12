//! 陷入（trap）处理逻辑。
//!
//! 汇编入口仅做最低限度的现场恢复，确保 Rust 代码能安全运行，随后把控制权移交给
//! Rust 侧的陷入处理函数。RISC-V 在用户/内核入口间切换 `stvec`；LoongArch 的
//! `EENTRY` 固定指向统一入口，由汇编读取 `PRMD.PPLV` 分派到用户或内核保存路径。
//!
//! 进入 Rust 之后，按照实际触发的异常 / 中断类型分派到不同处理路径：
//! 例如时钟中断驱动任务抢占，系统调用转交 [`syscall()`]，缺页则交由地址
//! 空间的缺页处理器修复。

use crate::executor;
use crate::fs::procfs::interrupt::bump_timer_irq;
use crate::mm::vm::{KernVmSpaceHal, MemAccessKind, PageFaultStep, UserAddrSpaceOps};
use crate::mm::KVMSPACE;
use crate::processor::context::SumGuard;
use crate::processor::processor::{current_processor, current_trap_cx};
use crate::signal::{SigInfo, SIGILL, SIGKILL, SIGSEGV, SIGTRAP};
use crate::syscall::SyscallNum::{
    SYSCALL_EXEC, SYSCALL_EXIT, SYSCALL_EXIT_GROUP, SYSCALL_GETPRIORITY, SYSCALL_RESTART_SYSCALL,
};
use crate::syscall::{syscall, SysError};
use crate::task::task::TaskBlock;
use crate::task::{current_task, current_user_token};
use crate::timer::recoder::TimeRecorder;
use crate::utils::async_utils::yield_now;
use crate::utils::timer::TimerGuard;
use alloc::sync::Arc;
use alloc::{format, task};
use core::arch::{asm, global_asm};
#[cfg(feature = "field_trace")]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering;
use downcast_rs::Downcast;
use hal::addr::VirtAddr;
use hal::constant::{Constant, ConstantsHal};
use hal::instruction::{self, Instruction, InstructionHal};
use hal::pagetable::PageTableHal;
use hal::println;
#[cfg(target_arch = "riscv64")]
use hal::trap::{set_kernel_trap_entry, set_user_trap_entry};
use hal::trap::{TrapContext, TrapContextHal, TrapType, TrapTypeHal};
use hal::util::backtrace;

#[cfg(feature = "field_trace")]
static EINVAL_SYSCALL_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static CAT_IO_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "field_trace")]
static SOCAT_IO_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
use log::{info, warn};

hal::define_user_trap_handler!(user_trap_handler);

/// 把缺页类陷入翻译为对应的访问语义（写 / 读 / 取指）。
///
/// 仅接受三种缺页陷入；传入其它类型属于调用方逻辑错误，直接 `unreachable!`。
/// 行为与原先内联的 `match` 完全一致，抽出来仅为消除两个处理器里的重复。
#[inline]
fn page_fault_access(trap_type: TrapType) -> MemAccessKind {
    match trap_type {
        TrapType::StorePageFault(_) => MemAccessKind::WRITE,
        TrapType::LoadPageFault(_) => MemAccessKind::READ,
        TrapType::InstructionPageFault(_) => MemAccessKind::EXECUTE,
        _ => unreachable!(),
    }
}

/// handle an interrupt, exception, or system call from user space
/// return true if it is syscall and has been interrupted
pub async fn user_trap_handler() -> bool {
    // RISC-V needs stvec switched away from the user trampoline before Rust
    // reenables interrupts.  LoongArch keeps a fixed common EENTRY whose
    // PRMD.PPLV router sends nested traps directly to the kernel save path.
    #[cfg(target_arch = "riscv64")]
    set_kernel_trap_entry();
    let (trap_type, trap_era) = TrapType::get_debug();
    // [活性看门狗] 记录本核最后陷入 PC:楔死核被点名时,这个值就是它最后出现的位置。
    #[cfg(all(feature = "smp", feature = "diag"))]
    crate::diag::liveness::note_trap(hal::instruction::Instruction::get_tp(), trap_era as usize);
    // 异常现场必须在重新开中断前采集；否则 timer/IPI 会覆盖架构 CSR。
    #[cfg(all(feature = "diag", target_arch = "loongarch64"))]
    if !matches!(
        trap_type,
        TrapType::Syscall
            | TrapType::Timer
            | TrapType::ExternalInterrupt
            | TrapType::SoftwareInterrupt
    ) {
        let (estat, badv, badi, era) = hal::trap::diag_trap_snapshot();
        let task = current_task().unwrap();
        let cx = task.get_trap_cx();
        let a0 = cx.arg_nth(0);
        let sp = *cx.sp();
        let tp = *cx.tp();
        crate::diag::record4(
            crate::diag::EvKind::TrapRaw,
            task.gettid() as u64,
            estat as u64,
            badv as u64,
            badi as u64,
        );
        crate::diag::record4(
            crate::diag::EvKind::TrapInsn,
            era as u64,
            a0 as u64,
            sp as u64,
            tp as u64,
        );
    }
    // 电平触发的中断源必须在重新开 IE 之前先去挂起。旧顺序会让
    // 同一个 timer/IPI 在 outer user trap 尚未 ACK 时嵌套进 kernel trap，
    // 从而双重记账、双重扣时间片。External 必须保持 IE=0 直到
    // 设备端 claim/complete；其余异常与 syscall 则可立即重新开中断。
    match trap_type {
        TrapType::Timer => {
            if let Some(task) = current_task() {
                task.rseq_mark_abort();
            }
            crate::timer::acknowledge_timer_tick();
            unsafe { Instruction::enable_interrupt() };
        }
        #[cfg(feature = "smp")]
        TrapType::SoftwareInterrupt => {
            unsafe {
                Instruction::clear_software_interrupt();
            }
            unsafe { Instruction::enable_interrupt() };
        }
        TrapType::ExternalInterrupt => {}
        _ => unsafe { Instruction::enable_interrupt() },
    }
    match trap_type {
        TrapType::Breakpoint => {
            let task = current_task().unwrap().clone();
            if crate::syscall::process::ptrace_breakpoint_trap(&task).await {
                // SINGLESTEP stops are owned by ptrace and must never also be
                // queued as an ordinary process-directed SIGTRAP.
                return false;
            }
            log::warn!("[user_trap_handler] task {} break point", task.tid());
            // task.set_stopped();
            // 向用户任务投递 SIGTRAP（内核来源）。
            let sig = SigInfo {
                si_signo: SIGTRAP,
                si_code: SigInfo::KERNEL,
                si_pid: None,
                ..SigInfo::default()
            };
            task.recv_sigs(sig);
        }
        TrapType::Syscall => {
            // 持有 SumGuard 期间允许内核读写用户内存（取参 / 回写结果）。
            let _sum = SumGuard::new();
            // 只在 await 前短暂借用旧 TrapContext。exec 会在 await 内整体替换它，
            // 因而绝不能让 &mut 引用跨越系统调用 future。
            {
                let cx = current_task().unwrap().get_trap_cx();
                *cx.sepc() += 4;
            }
            let traced_task = current_task().unwrap().clone();
            if traced_task.ptrace_active() {
                traced_task.ptrace.lock().orig_a0 = traced_task.get_trap_cx().syscall_arg_nth(0);
                let entry_reported =
                    crate::syscall::process::ptrace_trap_stop(&traced_task, Some(false)).await;
                if !entry_reported && traced_task.ptrace_active() {
                    // A signal/event stop may have occupied this exact entry
                    // boundary before the tracer enabled PTRACE_SYSCALL.  The
                    // syscall has not executed yet, so give the newly enabled
                    // entry-stop one authoritative chance before reading its
                    // number and arguments.
                    let _ =
                        crate::syscall::process::ptrace_trap_stop(&traced_task, Some(false)).await;
                }
            }
            let (syscall_id, args) = {
                let cx = traced_task.get_trap_cx();
                let syscall_id = cx.syscall_id();
                let args = [
                    cx.syscall_arg_nth(0),
                    cx.syscall_arg_nth(1),
                    cx.syscall_arg_nth(2),
                    cx.syscall_arg_nth(3),
                    cx.syscall_arg_nth(4),
                    cx.syscall_arg_nth(5),
                ];
                (syscall_id, args)
            };
            if syscall_id != SYSCALL_RESTART_SYSCALL as usize {
                traced_task.clear_restart_block();
            }
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::phase_marker_syscall(syscall_id, args[0], args[1]).await;
            #[cfg(feature = "cagentdiag")]
            {
                let tid = current_task().unwrap().tid();
                crate::diag::cagent::tracked_syscall_enter(tid, syscall_id, args[0], args[1]);
            }
            let result = syscall(syscall_id, args).await;
            #[cfg(feature = "field_trace")]
            if matches!(
                syscall_id,
                23 | 24
                    | 25
                    | 29
                    | 63
                    | 64
                    | 65
                    | 66
                    | 71
                    | 72
                    | 73
                    | 75
                    | 76
                    | 80
                    | 93
                    | 94
                    | 220
                    | 221
                    | 223
                    | 260
                    | 285
            ) {
                let comm = crate::syscall::misc::task_comm_string(&traced_task);
                if comm == "cat" {
                    let seq = CAT_IO_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
                    if seq < 1024 {
                        crate::println!(
                            "[CAT_IO_PROBE] seq={} tid={} pid={} nr={} result={} args={:#x?}",
                            seq,
                            traced_task.gettid(),
                            traced_task.pid(),
                            syscall_id,
                            result,
                            args,
                        );
                    }
                }
            }
            #[cfg(feature = "field_trace")]
            {
                let comm = crate::syscall::misc::task_comm_string(&traced_task);
                if comm.starts_with("socat") {
                    let seq = SOCAT_IO_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
                    if seq < 4096 {
                        crate::println!(
                            "[SOCAT_IO_PROBE] seq={} tid={} pid={} comm={} nr={} result={} args={:#x?}",
                            seq,
                            traced_task.gettid(),
                            traced_task.pid(),
                            comm,
                            syscall_id,
                            result,
                            args,
                        );
                    }
                }
            }
            #[cfg(feature = "field_trace")]
            if result == -SysError::EINVAL.code() {
                let seq = EINVAL_SYSCALL_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
                if seq < 4096 {
                    let comm = crate::syscall::misc::task_comm_string(&traced_task);
                    crate::println!(
                        "[EINVAL_SYSCALL_PROBE] seq={} tid={} pid={} comm={} nr={} args={:#x?}",
                        seq,
                        traced_task.gettid(),
                        traced_task.pid(),
                        comm,
                        syscall_id,
                        args,
                    );
                }
            }
            #[cfg(feature = "cagentdiag")]
            if let Some(task) = current_task() {
                crate::diag::cagent::tracked_syscall_exit(task.tid(), syscall_id, result);
            }
            // 与入口配对的宽域轨迹只属于显式 DIAG 构建。
            #[cfg(feature = "diag")]
            if let Some(t) = current_task() {
                crate::diag::wide::record_syscall_ret(t.tid(), syscall_id);
            }
            // exit/exit_group have no userspace return path.  A traced exit
            // may currently be stopped at PTRACE_EVENT_EXIT; return to the
            // scheduler so lifecycle_gate can wait for PTRACE_CONT and finish
            // the pending teardown.  Emitting a normal syscall-exit stop here
            // would allow that old syscall future to overwrite Zombie with
            // Stopped and leave the process permanently unreapable.
            if matches!(
                syscall_id,
                id if id == SYSCALL_EXIT as usize || id == SYSCALL_EXIT_GROUP as usize
            ) {
                return false;
            }
            // 成功 exec 已安装全新的上下文，a0 是 argc；不能再用 syscall 返回值 0 覆盖它。
            let exec_committed = syscall_id == SYSCALL_EXEC as usize && result == 0;
            if !exec_committed {
                current_task()
                    .unwrap()
                    .get_trap_cx()
                    .set_ret_nth(0, result as usize);
            } else {
                // PTRACE_EVENT_EXEC is an in-syscall event stop.  Publish it
                // before the ordinary successful execve syscall-exit stop;
                // ptrace tracers use this exact ordering to keep entry/exit
                // state synchronized across the image replacement.
                let traced_task = current_task().unwrap().clone();
                if traced_task.ptrace_active() {
                    crate::syscall::process::ptrace_trap_stop(&traced_task, None).await;
                }
            }
            let traced_task = current_task().unwrap().clone();
            if traced_task.ptrace_active() {
                crate::syscall::process::ptrace_trap_stop(&traced_task, Some(true)).await;
            }
            // ★[exec兄弟终止根治] syscall 返回后立即查 pending_exit(被另一核 exec 终止本线程)→ do_exit(0)。
            //   必须在下方 EINTR 早返回(return true)【之前】:futex/阻塞IO 因 pending_exit 醒来回 EINTR,
            //   早返回会跳过 handler 末尾的 pending_exit 检查 → 兄弟退不出、被 exec 5s 超时强杀 → IPI 风暴活锁。
            #[cfg(feature = "smp")]
            {
                let t = current_task().unwrap();
                if t.pending_exit.load(core::sync::atomic::Ordering::Acquire) {
                    t.do_exit(0);
                    return false;
                }
            }
            // EINTR 表示该系统调用被信号打断（getpriority 例外，其合法返回值
            // 可能恰为负数，不视作中断）。
            let interrupted =
                result == -(SysError::EINTR as isize) && syscall_id != SYSCALL_GETPRIORITY as usize;
            if interrupted {
                log::warn!(
                    "[user_trap_handler] task {} syscall is interrupted",
                    syscall_id
                );
                return true;
            }
        }
        TrapType::StorePageFault(stval)
        | TrapType::InstructionPageFault(stval)
        | TrapType::LoadPageFault(stval) => {
            log::debug!("[user_trap_handler] encounter page fault, addr {stval:#x}");

            let access_type = page_fault_access(trap_type);
            let fault_va = VirtAddr::from(stval);
            // [统计] 与 Linux /proc/vmstat 的 pgfault 对齐。
            crate::diag::wide::PGFAULT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

            let task = current_task().unwrap().clone();
            // Linux PERF_COUNT_SW_PAGE_FAULTS counts each userspace page-fault
            // trap, regardless of whether it is ultimately minor, major, or
            // rejected.  Keep this task-local counter beside the authoritative
            // page-fault branch; breakpoints must never contribute to it.
            task.record_perf_page_fault();
            #[cfg(feature = "diag")]
            crate::diag::record4(
                crate::diag::EvKind::PageFault,
                task.gettid() as u64,
                stval as u64,
                access_type.bits() as u64,
                trap_era as u64,
            );
            // A cold ext4 fault used to hold the per-process mm write lock all
            // the way through block I/O.  With several compiler workers, one
            // cache miss therefore serialized every fault/uaccess/mmap in the
            // process.  The first phase completes ordinary/ready faults in its
            // single write-lock acquisition, but returns an owned inode+offset
            // before cold I/O.  Only that case drops the lock, awaits, and
            // reacquires it to rerun the authoritative VMA/PTE/permission/EOF
            // validation.  No address-space reference crosses the await.
            //
            // ★[有界循环化] 原实现是"一次 or_defer + 一次同步权威重跑"。同步重跑走的是
            //   `handle_page_fault`：若此刻目标页仍是 ready=false 的占位页(另一个
            //   single-flight leader 正在填)，同步路径会落进 `Page::wait_ready()` 自旋。
            //   QEMU MTTCG 下一个 vCPU 就是一条宿主线程，自旋既不回调度器、也不释放
            //   宿主 CPU：它会把宿主核从正在编译的 vCPU 手里抢走，还会让恰好排在该核
            //   上的绑核块 pump / 被唤醒的 leader 永远轮不到执行（结构性饥饿环）。
            //   所以这里改成有界循环：预填一轮后回到循环头重新走**非阻塞**的 or_defer，
            //   页若仍未就绪会再次判为 Cold，于是继续 `.await` 挂起，而不是自旋。
            //   预期收益（未经实测）：把"自旋"换成"挂起"，把这条 vCPU 宿主线程还给编译核。
            //   它不减少 guest 指令数 / TB 退出 / TLB 刷新 / 陷入次数，因此不承诺任何百分比，
            //   目标是消除冻结这一存活性风险。
            //   上限 64 轮是活性兜底：超限或预填失败(None) 一律回落到原先的同步权威路径
            //   产出定论，SIGSEGV 语义与改动前逐字一致。
            const MAX_PREFILL_ROUNDS: usize = 64;
            let mut prefill_rounds = 0usize;
            #[cfg(feature = "perfdiag")]
            let mut perf_exit_after_cold = false;
            let res = if let Some(result) =
                crate::syscall::userfaultfd::handle_userfault(&task, fault_va, access_type).await
            {
                result
            } else {
                loop {
                    let first = task.with_mut_vm_space_tag(
                        crate::task::task::VmProfile::UserFault,
                        |vm_space| vm_space.handle_page_fault_or_defer(fault_va, access_type),
                    );
                    let plan = match first {
                        PageFaultStep::Handled(result) => break result,
                        PageFaultStep::ReadFile(plan) => plan,
                    };
                    if prefill_rounds == 0 {
                        #[cfg(feature = "diag")]
                        crate::diag::wide::FAULT_FILE
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        // [统计] 需要真正读盘 ⇒ 对应 Linux 的 pgmajfault。只记首轮：
                        //   后续重探测轮属于同一次缺页事件，计进去会让口径高于 Linux。
                        crate::diag::wide::PGMAJFAULT
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        task.record_perf_major_fault();
                    }
                    let filled = {
                        #[cfg(feature = "perfdiag")]
                        let _perf_wait =
                            task.perf_wait_scope(crate::diag::perf::WaitReason::FileRead);
                        plan.inode.read_page_at_async(plan.offset).await.is_some()
                    };
                    // A sibling exec can replace the process image while this
                    // thread sleeps in page I/O, then request this old thread's
                    // exit.  Never replay the old image's stval against the new
                    // mm (or manufacture SIGSEGV there).  Ok merely suppresses
                    // signal delivery; the common trap-tail safe point observes
                    // pending_exit and performs do_exit immediately below.
                    if task.exit_requested() {
                        #[cfg(feature = "perfdiag")]
                        {
                            perf_exit_after_cold = true;
                        }
                        break Ok(());
                    }
                    prefill_rounds += 1;
                    if filled && prefill_rounds < MAX_PREFILL_ROUNDS {
                        // 预填成功：回到循环头重新探测。命中就绪页即当场装好；仍未就绪则
                        // 再次走异步等待（挂起让核），而不是在同步路径上自旋。
                        continue;
                    }
                    // Failure is deliberately followed by the authoritative
                    // retry: the mapping may have changed or another hart may
                    // already have installed a PTE while this task awaited I/O.
                    break task.with_mut_vm_space_tag(
                        crate::task::task::VmProfile::UserFault,
                        |vm_space| vm_space.handle_page_fault(fault_va, access_type),
                    );
                }
            };
            #[cfg(feature = "perfdiag")]
            if perf_exit_after_cold {
                crate::diag::perf::user_fault_trap_exit_after_cold();
            } else {
                crate::diag::perf::user_fault_trap_terminal(res.is_ok());
            }
            // [2026-07-26 删除·ELF 魔数全页扫描] 原取证探针在【每次写缺页】做 1024 次
            //   volatile 读扫整页——审查实测它给写缺页内核路径加约 +50% 指令(基线均值
            //   8685 条/次,扫描 ≈4-5k 条),且存在跨核竞态:mm 写锁已释放后裸读用户页,
            //   兄弟线程此窗口 munmap/exec 即内核缺页 → 整机 panic(failure:true)。
            //   注释自陈"正式跑必须整块删除",却无 cfg 门控地留在了所有构建里。整块删。
            // 修复失败则给用户进程投递 SIGSEGV；成功则静默返回。
            if let Err(()) = res {
                // 诊断信息只在显式 DIAG 构建启用；官方 AUTOTEST 构建保持静默，避免污染判分输出。
                #[cfg(feature = "diag")]
                {
                    use core::sync::atomic::{AtomicUsize, Ordering};
                    let ftp = *task.get_trap_cx().tp();
                    crate::diag::record4(
                        crate::diag::EvKind::UserFault,
                        task.gettid() as u64,
                        stval as u64,
                        ftp as u64,
                        trap_era as u64,
                    );
                    static FAULT_DUMPS: AtomicUsize = AtomicUsize::new(0);
                    // 超出用户虚拟地址上界的 BADV 不是普通按需缺页，而是指针/
                    // 寄存器已经损坏的强信号。首次命中立即冻结各核 ring，保留真正前因。
                    if stval >= Constant::USER_ADDR_SPACE.end {
                        crate::diag::freeze_and_dump();
                    } else if FAULT_DUMPS.fetch_add(1, Ordering::Relaxed) < 3 {
                        crate::diag::dump();
                    }
                }
                let mapped = task.with_vm_space(|vm_space| {
                    vm_space.get_area_ref(VirtAddr::from(stval)).is_some()
                });
                #[cfg(feature = "field_trace")]
                crate::println!(
                    "[USER_FAULT_TRACE] tid={} pc={:#x} addr={:#x} access={:?} mapped={}",
                    task.tid(),
                    trap_era,
                    stval,
                    access_type,
                    mapped,
                );
                let sig = SigInfo {
                    si_signo: SIGSEGV,
                    si_code: if mapped {
                        SigInfo::SEGV_ACCERR
                    } else {
                        SigInfo::SEGV_MAPERR
                    },
                    si_pid: None,
                    si_addr: stval,
                    ..SigInfo::default()
                };
                task.recv_sigs(sig);
            }
        }
        TrapType::IllegalInstruction(_) => {
            println!("[trap_handler] IllegalInstruction in application, kernel killed it.");
            // 非法指令：投递 SIGILL（内核来源）。
            let task = current_task().unwrap().clone();
            #[cfg(feature = "field_trace")]
            crate::println!("[USER_ILLEGAL_TRACE] tid={} pc={:#x}", task.tid(), trap_era,);
            let sig = SigInfo {
                si_signo: SIGILL,
                si_code: SigInfo::ILL_ILLOPC,
                si_pid: None,
                si_addr: trap_era,
                ..SigInfo::default()
            };
            task.recv_sigs(sig);
        }
        TrapType::Timer => {
            bump_timer_irq();
            crate::timer::timer::TIMER_MANAGER.check();
            // ★ Preempt: track timeslice consumption
            crate::timer::preempt_tick();
            #[cfg(feature = "smp")]
            {
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::on_timer_tick(false, trap_era);
                // [观测] 心跳：周期直写各核调度进度（feature `heartbeat` 关时为空）。
                crate::diag::heartbeat::on_timer_tick();
                // 统一经 check_preempt 消费 need_resched；它会先判断队列中
                // 是否真有竞争者，单 runnable 不再每时间片自我切换。
                if crate::processor::processor::preempt_requested() {
                    crate::processor::processor::check_preempt().await;
                }
            }
            #[cfg(not(feature = "smp"))]
            yield_now().await;
        }
        TrapType::ExternalInterrupt => {
            // 外设中断统一交给设备管理器分派到具体驱动。
            let devices = crate::devices::DEVICE_MANAGER.lock();
            devices.handle_irq();
            drop(devices);
            // claim/complete 已使硬件源去挂起，现在才允许嵌套其他中断。
            unsafe { Instruction::enable_interrupt() };
        }
        #[cfg(feature = "smp")]
        TrapType::SoftwareInterrupt => {
            // 硬件 pending 已在重新开 IE 之前清除，此处只排空 mailbox。
            crate::smp::ipi::handle_ipi();
        }
        TrapType::Processed => {}
        other => {
            crate::diag::freeze();
            panic!("[trap_handler] Unsupported trap! {:?}", other);
        }
    }
    // ★ Safety Point ①: Trap return — check if preemption is needed
    // This handles the case where a non-timer trap (syscall, page fault, etc.)
    // took long enough that a timer tick set need_resched in the background.
    // Note: the Timer case already yields above (check_preempt on SMP, yield_now otherwise),
    // but this catches the edge case where the timeslice expired between that yield and here.

    // ★ SMP:检查 pending_exit —— 另一核上的 exec 可能已请求终止本任务。
    // 在本地调用 do_exit，以避免跨核数据竞态。
    #[cfg(feature = "smp")]
    {
        // 到下方 check_preempt().await 前没有挂起点，直接借用当前
        // TCB。旧路径在每一次 syscall/timer/page-fault trap 尾部都
        // Arc::clone 后立即 drop，白做两次引用计数 RMW。
        let task = current_task().unwrap();
        if task.pending_exit.load(Ordering::Acquire) {
            task.do_exit(0);
        }
    }

    let traced_task = current_task().unwrap().clone();
    crate::syscall::process::ptrace_trap_stop(&traced_task, None).await;
    if crate::processor::processor::preempt_requested() {
        crate::processor::check_preempt().await;
    }
    false
}

#[no_mangle]
/// 返回用户态：恢复浮点与通用寄存器现场，最终调用 HAL 的 `__restore`
/// （唯一参数 a0 = trap_cx_ptr；用户页表已在任务切入时切换完毕）。
pub fn trap_return(task: &Arc<TaskBlock>, _is_intr: bool) {
    crate::syscall::process::rseq_prepare_user(task);
    // RISC-V 要在关中断后把 stvec 切到用户入口。LoongArch 的固定统一
    // EENTRY 无需改写；仍然在恢复上下文前关中断，保持原有窗口语义。
    unsafe {
        Instruction::disable_interrupt();
    }
    #[cfg(target_arch = "riscv64")]
    set_user_trap_entry();

    task.with_mut_time_recorder(TimeRecorder::record_trap_return);

    let trap_cx = task.get_trap_cx();

    // 返回前本应处理信号，暂时保留：
    // task.check_and_handle(is_intr);

    // 恢复浮点寄存器并把浮点状态标记为 clean。
    trap_cx.fx_restore();
    Instruction::set_float_status_clean();

    // 恢复通用寄存器并跳回用户态。
    hal::trap::restore(trap_cx);

    trap_cx.mark_fx_save();

    // 记账：本次陷入的内核耗时统计收尾。
    task.with_mut_time_recorder(TimeRecorder::record_trap);
    // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/trap/mod.rs
}

hal::define_kernel_trap_handler!(kernel_trap_handler);

/// Kernel trap handler
fn kernel_trap_handler() {
    let (trap_type, epc) = TrapType::get_debug();
    #[cfg(feature = "cagentdiag")]
    let cagentdiag_zombie_trap = current_task()
        .filter(|task| task.is_zombie())
        .map(|task| task.tid());
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_zombie_trap {
        hal::println!(
            "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=enter type={:?} epc={:#x}",
            tid,
            Instruction::get_tp(),
            trap_type,
            epc,
        );
    }
    // [活性看门狗] 同 user_trap_handler:记录本核最后陷入 PC。
    #[cfg(all(feature = "smp", feature = "diag"))]
    crate::diag::liveness::note_trap(hal::instruction::Instruction::get_tp(), epc as usize);
    match trap_type {
        TrapType::StorePageFault(stval)
        | TrapType::LoadPageFault(stval)
        | TrapType::InstructionPageFault(stval) => {
            // 内核态缺页比用户态更危险：可能意味着内核 bug，先告警。
            log::warn!("[kernel_trap_handler] encounter page fault, addr {stval:#x} epc {epc:#x}",);
            // backtrace();

            let access_type = page_fault_access(trap_type);
            let fault_va = VirtAddr::from(stval);

            // 内核态缺页只有挂在当前任务地址空间上才有修复的可能；没有当前
            // 任务，或修复失败，都直接 panic（内核态无法向自身投递信号）。
            let task = current_task().unwrap_or_else(|| {
                panic!(
                    "[kernel_trap_handler] cannot handle page fault, addr {stval:#x}, access type: {access_type:?}, epc: {epc:#x}"
                )
            });
            let res = task
                .with_mut_vm_space_tag(crate::task::task::VmProfile::KernelFault, |vm_space| {
                    vm_space.handle_page_fault(fault_va, access_type)
                });
            if res.is_err() {
                panic!(
                    "[kernel_trap_handler] cannot handle page fault, task {}, addr {stval:#x}, access type: {access_type:?}, epc: {epc:#x}",
                    task.tid()
                );
            }
        }
        TrapType::Timer => {
            #[cfg(feature = "cagentdiag")]
            if let Some(tid) = cagentdiag_zombie_trap {
                hal::println!(
                    "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=timer-account",
                    tid,
                    Instruction::get_tp()
                );
            }
            bump_timer_irq();
            #[cfg(feature = "cagentdiag")]
            if let Some(tid) = cagentdiag_zombie_trap {
                hal::println!(
                    "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=timer-wheel-begin",
                    tid,
                    Instruction::get_tp()
                );
            }
            crate::timer::timer::TIMER_MANAGER.check();
            #[cfg(feature = "cagentdiag")]
            if let Some(tid) = cagentdiag_zombie_trap {
                hal::println!(
                    "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=preempt-begin",
                    tid,
                    Instruction::get_tp()
                );
            }
            // ★ Preempt: track timeslice consumption in kernel context too
            crate::timer::preempt_tick();
            #[cfg(feature = "cagentdiag")]
            if let Some(tid) = cagentdiag_zombie_trap {
                hal::println!(
                    "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=timer-ack-begin",
                    tid,
                    Instruction::get_tp()
                );
            }
            crate::timer::acknowledge_timer_tick();
            #[cfg(feature = "cagentdiag")]
            if let Some(tid) = cagentdiag_zombie_trap {
                hal::println!(
                    "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=timer-tail-begin",
                    tid,
                    Instruction::get_tp()
                );
            }
            #[cfg(feature = "smp")]
            {
                #[cfg(feature = "perfdiag")]
                crate::diag::perf::on_timer_tick(true, epc);
                // 内核上下文同样推进低扰动心跳观测。
                crate::diag::heartbeat::on_timer_tick();
            }
            #[cfg(feature = "cagentdiag")]
            if let Some(tid) = cagentdiag_zombie_trap {
                hal::println!(
                    "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=timer-end",
                    tid,
                    Instruction::get_tp()
                );
            }
        }
        TrapType::ExternalInterrupt => {
            // 外设中断统一交给设备管理器分派到具体驱动。
            let devices = crate::devices::DEVICE_MANAGER.lock();
            devices.handle_irq();
        }
        #[cfg(feature = "smp")]
        TrapType::SoftwareInterrupt => {
            // ★ IPI 可能在内核态送达：清挂起位并分派 handle_ipi（否则落入下方 catch-all panic）。
            unsafe {
                Instruction::clear_software_interrupt();
            }
            crate::smp::ipi::handle_ipi();
        }
        TrapType::Processed => {}
        other => {
            crate::diag::freeze();
            panic!("a unsupported trap {:?} from kernel!", other);
        }
    }
    #[cfg(feature = "cagentdiag")]
    if let Some(tid) = cagentdiag_zombie_trap {
        hal::println!(
            "[CAGENTDIAG zombie-ktrap] tid={} cpu={} stage=return",
            tid,
            Instruction::get_tp(),
        );
    }
}
