//! 与时间相关的系统调用实现

use core::{
    fmt::Error,
    ops::DerefMut,
    sync::atomic::{AtomicU64, AtomicUsize},
    time::Duration,
};

use alloc::{boxed::Box, fmt, sync::Arc, task};
use hal::instruction::{Instruction, InstructionHal};
use hal::timer::TimerHal;
use log::info;
use rand::rand_core::le;
use spin::Mutex;
use xmas_elf::program::Flags;

use super::{uaccess::write_val, SysError, SysResult};
use crate::{
    fs::{
        procfs::interrupt,
        tmpfs::{
            dentry::TmpDentry,
            inode::{EmptyFile, TmpSysInode},
        },
        vfs::{inode::InodeMode, File, FileShared},
        OpenFlags,
    },
    mm::{UserMutPtr, UserMutSlice},
    processor::context::SumGuard,
    signal::{
        msg_queue::{Sigevent, Sigval, SIGEV_NONE, SIGEV_SIGNAL, SIGEV_THREAD_ID},
        SIGALRM, SIGRTMAX,
    },
    sync::mutex::SpinNoIrqLock,
    task::{
        current_task,
        fs::{FdFlags, FdInfo},
        signal::SignalIntrFut,
        task::{new_shared, RestartBlock, Shared, TaskBlock},
    },
    timer::{
        clock::{
            clock_deviation, realtime_epoch, realtime_snapshot, set_clock_deviation,
            CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW,
            CLOCK_PROCESS_CPUTIME_ID, CLOCK_REALTIME, CLOCK_REALTIME_COARSE,
            CLOCK_THREAD_CPUTIME_ID,
        },
        ffi::{TimeSpec, TimeVal},
        get_current_time_duration, get_current_time_ms, get_current_time_us,
        recoder::TimeRecorder,
        timed_task::{ksleep, suspend_timeout, PendingFut, TimedTaskFut, TimedTaskRes},
        timer::{
            alloc_timer_id, register_realtime_timerfd, timerfd_realtime_changed, ITimerSpec,
            ITimerVal, KernelTimerId, PosixTimer, RealITimer, Timer, TimerFd, TimerFdEvent,
            TimerFdFile, TimerId, TIMER_MANAGER,
        },
    },
    utils::{DualSelect, SelectSide},
};

#[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
static CAGENTDIAG_NANOSLEEP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 读取当前的墙上时钟时间
pub fn sys_gettimeofday(tv: usize, tz: usize) -> SysResult {
    let cur = current_task().unwrap().clone();
    let vm_space = cur.get_vm_space();
    let mut addr_space = vm_space.lock();
    // ★[LTP gettimeofday01] tz 虽已废弃,但当 tz 非空时坏 tz 指针(如 (void*)-1)须返回 EFAULT。
    //   case2(tv 合法,tz=-1)、case3(两者皆坏)依赖此校验。glibc/LTP 框架恒以 tz==NULL 调用,零回归。
    //   先校验 tz 再写 tv,避免坏 tz 时 tv 被无谓改写。
    if tz != 0 {
        UserMutPtr::new(tz as *mut TimeVal)
            .ensure_write(&mut addr_space)
            .ok_or(SysError::EFAULT)?;
    }
    if tv != 0 {
        let dst = UserMutPtr::new(tv as *mut TimeVal)
            .ensure_write(&mut addr_space)
            .ok_or(SysError::EFAULT)?;
        // CLOCK_REALTIME 语义:须叠加 settimeofday/clock_settime 设定的偏移,
        // 否则设完时间后 gettimeofday 仍返回硬件原始时间(settimeofday01)。
        // 与 sys_clock_gettime(CLOCK_REALTIME) 保持一致。
        let hw_now = get_current_time_duration();
        let real_now = clock_deviation(CLOCK_REALTIME) + hw_now;
        let snapshot = TimeVal {
            sec: real_now.as_secs() as usize,
            usec: real_now.subsec_micros() as usize,
        };
        dst.write(snapshot);
    }
    Ok(0)
}
use crate::timer::ffi::Tms;
/// times 系统调用：回填进程的 CPU 时间统计
pub fn sys_times(tms: usize) -> SysResult {
    let cur = current_task().unwrap().clone();
    if tms != 0 {
        let dst = UserMutPtr::new(tms as *mut Tms)
            .ensure_write(&mut cur.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?;
        let cur_again = current_task().unwrap().clone();
        let stats = cur_again.with_time_recorder(Tms::from_time_recorder);
        dst.write(stats);
    }
    Ok(0)
}
/// nanosleep 系统调用：让当前任务挂起一段时间
pub async fn sys_nanosleep(time_ptr: usize, time_out_ptr: usize) -> SysResult {
    let cur = current_task().unwrap().clone();
    if time_ptr == 0 {
        return Ok(0);
    }
    let req_handle = UserMutPtr::new(time_ptr as *const TimeSpec)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    let req_spec = *req_handle.to_ref();
    drop(req_handle);
    if !req_spec.is_valid() {
        return Err(SysError::EINVAL);
    }
    let nap: Duration = req_spec.into();
    #[cfg(feature = "cagentdiag")]
    crate::diag::cagent::timer_chain_sleep_enter(cur.gettid(), 0, nap);
    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    let cagentdiag_id = {
        let id = CAGENTDIAG_NANOSLEEP_SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        (id < 8).then_some(id)
    };
    #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
    if let Some(id) = cagentdiag_id {
        hal::println!(
            "[CAGENTDIAG sleep-enter] id={} tid={} cpu={} sec={} nsec={}",
            id,
            cur.tid(),
            Instruction::get_tp(),
            req_spec.tv_sec,
            req_spec.tv_nsec,
        );
    }
    // ★[onsite·W10] 可被信号打断:原 suspend_timeout 只挂超时 waker,非 KILL 信号无法打断
    //   → `timeout <cmd>`/Ctrl-C 打断 sleep 时会挂满全程。改用与 sys_clock_nanosleep 同构的
    //   set_interruptable + set_wake_up_sigs + DualSelect(定时 vs 信号),信号胜出回填剩余时间并 EINTR。
    let deadline = get_current_time_duration() + nap;
    let masked = cur.with_sig_manager(|mgr| mgr.blocked_sigs);
    cur.set_interruptable();
    cur.set_wake_up_sigs(!masked);
    let outcome = DualSelect::new(
        TimedTaskFut::new(nap, PendingFut {}),
        SignalIntrFut {
            task: cur.clone(),
            mask: masked,
        },
    )
    .await;
    cur.set_running();
    match outcome {
        SelectSide::Output1(_) => {
            cur.clear_restart_block();
            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::timer_chain_sleep_exit(cur.gettid(), false);
            #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
            if let Some(id) = cagentdiag_id {
                hal::println!(
                    "[CAGENTDIAG sleep-return] id={} tid={} cpu={} side=timer",
                    id,
                    cur.tid(),
                    Instruction::get_tp(),
                );
            }
            Ok(0)
        }
        SelectSide::Output2(()) => {
            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::timer_chain_sleep_exit(cur.gettid(), true);
            #[cfg(all(feature = "cagentdiag", target_arch = "loongarch64"))]
            if let Some(id) = cagentdiag_id {
                hal::println!(
                    "[CAGENTDIAG sleep-return] id={} tid={} cpu={} side=signal",
                    id,
                    cur.tid(),
                    Instruction::get_tp(),
                );
            }
            // 被信号打断：若用户提供了缓冲区，则把剩余时间写回
            if time_out_ptr != 0 {
                let leftover = deadline.saturating_sub(get_current_time_duration());
                let rem_dst = UserMutPtr::new(time_out_ptr as *const TimeSpec)
                    .ensure_write(&mut cur.get_vm_space().lock())
                    .ok_or(SysError::EFAULT)?;
                rem_dst.write(leftover.into());
            }
            cur.install_restart_block(RestartBlock::Sleep {
                deadline,
                rem_ptr: time_out_ptr,
                write_remaining: true,
            });
            Err(SysError::EINTR)
        }
    }
}

/// Resume an operation previously converted by the kernel to
/// `restart_syscall`.  The saved deadline is absolute in the monotonic clock,
/// so time spent in a job-control stop is included exactly as Linux requires.
pub async fn sys_restart_syscall() -> SysResult {
    let cur = current_task().ok_or(SysError::ESRCH)?.clone();
    let block = cur.take_restart_block().ok_or(SysError::EINTR)?;
    match block {
        RestartBlock::Sleep {
            deadline,
            rem_ptr,
            write_remaining,
        } => {
            let now = get_current_time_duration();
            if deadline <= now {
                return Ok(0);
            }
            let masked = cur.with_sig_manager(|manager| manager.blocked_sigs);
            cur.set_interruptable();
            cur.set_wake_up_sigs(!masked);
            let outcome = DualSelect::new(
                TimedTaskFut::new(deadline - now, PendingFut {}),
                SignalIntrFut {
                    task: cur.clone(),
                    mask: masked,
                },
            )
            .await;
            cur.set_running();
            match outcome {
                SelectSide::Output1(_) => Ok(0),
                SelectSide::Output2(()) => {
                    if write_remaining && rem_ptr != 0 {
                        write_val(
                            rem_ptr,
                            TimeSpec::from(deadline.saturating_sub(get_current_time_duration())),
                        )?;
                    }
                    cur.install_restart_block(block);
                    Err(SysError::EINTR)
                }
            }
        }
        RestartBlock::FutexWait {
            uaddr,
            futex_op,
            val,
            timeout_ptr,
            uaddr2,
            val3,
            deadline,
            realtime_clock,
        } => {
            crate::syscall::futex::restart_futex_wait(
                uaddr,
                futex_op,
                val,
                timeout_ptr,
                uaddr2,
                val3,
                deadline,
                realtime_clock,
            )
            .await
        }
    }
}

/// clock_gettime 系统调用：按时钟类型返回当前时间
pub fn sys_clock_gettime(clock_id: usize, ts: usize) -> SysResult {
    if !matches!(
        clock_id,
        CLOCK_REALTIME
            | CLOCK_MONOTONIC
            | CLOCK_PROCESS_CPUTIME_ID
            | CLOCK_THREAD_CPUTIME_ID
            | CLOCK_MONOTONIC_RAW
            | CLOCK_REALTIME_COARSE
            | CLOCK_MONOTONIC_COARSE
            | CLOCK_BOOTTIME
    ) {
        return Err(SysError::EINVAL);
    }
    let cur = current_task().unwrap().clone();
    if ts == 0 {
        return Err(SysError::EFAULT);
    }
    let dst = UserMutPtr::new(ts as *mut TimeSpec)
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    match clock_id {
        CLOCK_REALTIME | CLOCK_MONOTONIC => {
            let hw_now = get_current_time_duration();
            dst.write((clock_deviation(clock_id) + hw_now).into());
        }
        CLOCK_MONOTONIC_RAW => {
            let hw_now = get_current_time_duration();
            dst.write((clock_deviation(CLOCK_MONOTONIC) + hw_now).into());
        }
        CLOCK_PROCESS_CPUTIME_ID => {
            let proc_cpu = cur.process_cpu_time();
            dst.write(proc_cpu.into());
        }
        CLOCK_THREAD_CPUTIME_ID => {
            let (in_user, in_kernel) = cur.with_time_recorder(TimeRecorder::time_pair);
            let thread_cpu = in_user + in_kernel;
            dst.write(thread_cpu.into());
        }
        CLOCK_REALTIME_COARSE => {
            let hw_now = get_current_time_duration();
            dst.write((clock_deviation(CLOCK_REALTIME) + hw_now).into());
        }
        CLOCK_MONOTONIC_COARSE => {
            let hw_now = get_current_time_duration();
            dst.write((clock_deviation(CLOCK_MONOTONIC) + hw_now).into());
        }
        CLOCK_BOOTTIME => {
            let hw_now = get_current_time_duration();
            dst.write((clock_deviation(CLOCK_MONOTONIC) + hw_now).into());
            // ★[借鉴·Chronix] 下 17 行沿用自 Chronix:os/src/syscall/time.rs
        }
        _ => unreachable!("clock id was validated before user access"),
    }
    Ok(0)
}

pub fn sys_clock_settime(clock_id: usize, ts_ptr: usize) -> SysResult {
    if clock_id != CLOCK_REALTIME {
        return Err(SysError::EINVAL);
    }
    let cur = current_task().unwrap().clone();
    if cur.euid() != 0 && !cur.has_capability(crate::task::cap::CapSet::SysTime) {
        return Err(SysError::EPERM);
    }
    let user_spec = *UserMutPtr::new(ts_ptr as *const TimeSpec)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .to_ref();
    if !user_spec.is_valid() {
        return Err(SysError::EINVAL);
    }
    let target: Duration = user_spec.into();
    match clock_id {
        CLOCK_REALTIME => {
            /*
             * ★[LTP优化记录-20260509-P1-clock_settime]
             * 此处去掉了原先 tp.into_ms() < get_current_time_ms() 的校验。
             *
             * 在 Linux 中，clock_settime(CLOCK_REALTIME) 可以把时间设成任意值
             * （无论是过去还是未来），唯一前提是调用方拥有 CAP_SYS_TIME 权限。
             * 旧的那段校验在 LoongArch 平台上使 LTP 框架的 tst_wallclock.c 中
             * clock_settime 初始化报 EINVAL 失败，进而牵连 mq_timedsend01(-32分)、
             * clock_adjtime01(-9分)、clock_settime02(-12分) 等合计约 -63 分。
             *
             * 对应官方日志：LoongArch(23).txt 第6106/6266/14981 行
             *   "tst_wallclock.c:64: TBROK: tst_clock_settime() realtime failed: EINVAL"
             */
            let epoch =
                set_clock_deviation(clock_id, target.saturating_sub(get_current_time_duration()));
            timerfd_realtime_changed(epoch);
            // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/time.rs
        }
        _ => {
            log::warn!("[clock_settime] unsupport clock {clock_id}");
            return Err(SysError::EINVAL);
        }
    }
    Ok(0)
}

/// clock_getres 系统调用
/// 查询指定时钟 clockid 的分辨率（精度）。若 res 非空，则把分辨率写入
/// res 所指向的 timespec 结构。时钟的精度由实现决定，单个进程无法配置。
pub fn sys_clock_getres(clockid: usize, res_ptr: usize) -> SysResult {
    if !matches!(
        clockid,
        CLOCK_REALTIME
            | CLOCK_MONOTONIC
            | CLOCK_PROCESS_CPUTIME_ID
            | CLOCK_THREAD_CPUTIME_ID
            | CLOCK_MONOTONIC_RAW
            | CLOCK_REALTIME_COARSE
            | CLOCK_MONOTONIC_COARSE
            | CLOCK_BOOTTIME
    ) {
        return Err(SysError::EINVAL);
    }
    if res_ptr == 0 {
        return Ok(0);
    }
    let cur = current_task().unwrap().clone();
    let res_dst = UserMutPtr::new(res_ptr as *const TimeSpec)
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    let resolution = if matches!(clockid, CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE) {
        #[cfg(feature = "smp")]
        let coarse_hz = crate::config::PREEMPT_TICK_HZ;
        #[cfg(not(feature = "smp"))]
        let coarse_hz = 100usize;
        Duration::from_micros((1_000_000usize / coarse_hz.max(1)) as u64)
    } else {
        let hz = hal::timer::Timer::get_timer_freq().max(1);
        Duration::from_nanos(((1_000_000_000usize + hz - 1) / hz) as u64)
    };
    *res_dst.to_mut() = resolution.into();
    Ok(0)
}

fn itimer_clock(task: &Arc<TaskBlock>, which: usize) -> Duration {
    match which {
        0 => get_current_time_duration(),
        1 => task.process_user_time(),
        2 => task.process_cpu_time(),
        _ => Duration::ZERO,
    }
}

/// Configure a process interval timer.  REAL uses the timer heap; VIRTUAL and
/// PROF use the process CPU accounting clock and are checked at every switch
/// out, which is the point where the just-consumed CPU slice becomes stable.
pub fn sys_setitimer(which: usize, new_ptr: usize, old_ptr: usize) -> SysResult {
    if which > 2 {
        return Err(SysError::EINVAL);
    }

    let cur = current_task().unwrap().clone();
    let new_setting = *(UserMutPtr::new(new_ptr as *const ITimerVal)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .to_ref());
    if !new_setting.is_valid() {
        return Err(SysError::EINVAL);
    }
    let old_dst = if old_ptr == 0 {
        None
    } else {
        Some(
            UserMutPtr::new(old_ptr as *mut ITimerVal)
                .ensure_write(&mut cur.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?,
        )
    };
    let requested: Duration = new_setting.it_value.into();
    let clock_now = itimer_clock(&cur, which);
    let fire_at = if requested.is_zero() {
        Duration::ZERO
    } else {
        clock_now.checked_add(requested).ok_or(SysError::EINVAL)?
    };
    let new_id = alloc_timer_id();
    let saved_old = cur.with_mut_itimers(|slots| {
        let slot = &mut slots[which];
        let saved_old = ITimerVal {
            it_interval: slot.interval.into(),
            it_value: slot.next_expire.saturating_sub(clock_now).into(),
        };
        slot.interval = new_setting.it_interval.into();
        slot.id = new_id;
        if new_setting.it_value.is_zero() {
            slot.next_expire = Duration::ZERO;
        } else {
            slot.next_expire = fire_at;
        }
        saved_old
    });

    #[cfg(feature = "field_trace")]
    if which == 0 {
        crate::println!(
            "[ITIMER_TRACE SET] tid={} pid={} id={} now_us={} fire_us={} value_us={} interval_us={}",
            cur.tid(),
            cur.pid(),
            new_id,
            clock_now.as_micros(),
            fire_at.as_micros(),
            requested.as_micros(),
            Into::<Duration>::into(new_setting.it_interval).as_micros(),
        );
    }

    if which == 0 && !new_setting.it_value.is_zero() {
        let entry = Timer::new(
            fire_at,
            Box::new(RealITimer {
                task: Arc::downgrade(&cur),
                id: new_id,
            }),
        );
        TIMER_MANAGER.add_timer(entry);
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[ITIMER_TRACE ARMED] tid={} pid={} id={} fire_us={}",
            cur.tid(),
            cur.pid(),
            new_id,
            fire_at.as_micros(),
        );
    }
    // 如调用方需要旧值，则写回 old_ptr
    if let Some(old_dst) = old_dst {
        old_dst.write(saved_old);
    }

    Ok(0)
}
/// 把当前的 itimerval 写入 now_ptr
pub fn sys_getitimer(which: usize, now_ptr: usize) -> SysResult {
    if which > 2 {
        return Err(SysError::EINVAL);
    }
    if now_ptr == 0 {
        return Err(SysError::EFAULT);
    }
    let cur = current_task().unwrap().clone();
    let clock_now = itimer_clock(&cur, which);
    let snapshot = cur.with_itimers(|slots| {
        let slot = &slots[which];
        ITimerVal {
            it_interval: slot.interval.into(),
            it_value: slot.next_expire.saturating_sub(clock_now).into(),
        }
    });
    let dst = UserMutPtr::new(now_ptr as *mut ITimerVal)
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    dst.write(snapshot);
    Ok(0)
}

/// clock_nanosleep 是 nanosleep 的通用版本，
/// 支持更精细的定时控制（含绝对时间模式）。
pub async fn sys_clock_nanosleep(
    clock_id: usize,
    flags: usize,
    t_ptr: usize,
    rem_ptr: usize,
) -> SysResult {
    const TIMER_ABSTIME: usize = 1;

    let cur = current_task().unwrap().clone();
    if flags & !TIMER_ABSTIME != 0 {
        return Err(SysError::EINVAL);
    }
    match clock_id {
        CLOCK_REALTIME | CLOCK_MONOTONIC => {
            let user_spec = *(UserMutPtr::new(t_ptr as *const TimeSpec)
                .ensure_read(&mut cur.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?
                .to_ref());
            if !user_spec.is_valid() {
                return Err(SysError::EINVAL);
            }
            let requested: Duration = user_spec.into();
            let hw_now = get_current_time_duration();
            let (deadline, nap) = if flags == TIMER_ABSTIME {
                // ★[onsite·W9] 绝对时间语义:CLOCK_REALTIME 的 deadline 以真实纪元(含 CLOCK_DEVIATION)表达,
                //   须换算成硬件相对时间 base=requested-deviation 再算 nap;否则 W8 把墙钟设到 2026 后,
                //   abstime 睡眠会被算成 ~56 年(pthread_cond_timedwait/超时惯用法直接挂死)。
                //   CLOCK_MONOTONIC 的 deviation 恒 0,行为不变。
                let dev = if clock_id == CLOCK_REALTIME {
                    clock_deviation(CLOCK_REALTIME)
                } else {
                    Duration::ZERO
                };
                let base = requested.saturating_sub(dev);
                if base <= hw_now {
                    return Ok(0);
                }
                (base, base - hw_now)
            } else {
                (hw_now + requested, requested)
            };

            let masked = cur.with_sig_manager(|mgr| mgr.blocked_sigs);
            #[cfg(feature = "cagentdiag")]
            crate::diag::cagent::timer_chain_sleep_enter(cur.gettid(), 1, nap);
            cur.set_interruptable();
            cur.set_wake_up_sigs(!masked);
            let outcome = DualSelect::new(
                TimedTaskFut::new(nap, PendingFut {}),
                SignalIntrFut {
                    task: cur.clone(),
                    mask: masked,
                },
            )
            .await;
            cur.set_running();

            match outcome {
                SelectSide::Output1(TimedTaskRes::TimedOut)
                | SelectSide::Output1(TimedTaskRes::OK(())) => {
                    cur.clear_restart_block();
                    #[cfg(feature = "cagentdiag")]
                    crate::diag::cagent::timer_chain_sleep_exit(cur.gettid(), false);
                    Ok(0)
                }
                SelectSide::Output2(()) => {
                    if flags == 0 && rem_ptr != 0 {
                        let leftover = deadline.saturating_sub(get_current_time_duration());
                        let rem_dst = UserMutPtr::new(rem_ptr as *mut TimeSpec)
                            .ensure_write(&mut cur.get_vm_space().lock())
                            .ok_or(SysError::EFAULT)?;
                        rem_dst.write(leftover.into());
                    }
                    cur.install_restart_block(RestartBlock::Sleep {
                        deadline,
                        rem_ptr,
                        write_remaining: flags == 0,
                    });
                    #[cfg(feature = "cagentdiag")]
                    crate::diag::cagent::timer_chain_sleep_exit(cur.gettid(), true);
                    Err(SysError::EINTR)
                }
            }
        }
        _ => Err(SysError::EOPNOTSUPP),
    }
}

/// 对齐 Linux 的内核 timex 结构布局
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct KernTimex {
    // 对应 unsigned int
    pub kt_modes: u32,
    // 占位对齐
    _pad0: u32,
    // 以下为 long long 字段
    pub kt_offset: i64,
    pub kt_freq: i64,
    pub kt_maxerror: i64,
    pub kt_esterror: i64,
    // 对应 int
    pub kt_status: i32,
    // 占位对齐
    _pad1: u32,

    pub kt_constant: i64,
    pub kt_precision: i64,
    pub kt_tolerance: i64,

    pub kt_time: TimeVal,

    pub kt_tick: i64,
    pub kt_ppsfreq: i64,
    pub kt_jitter: i64,
    pub kt_shift: i32,
    _pad2: u32,

    pub kt_stabil: i64,
    pub kt_jitcnt: i64,
    pub kt_calcnt: i64,
    pub kt_errcnt: i64,
    pub kt_stbcnt: i64,

    pub kt_tai: i32,

    // 末尾占位，与 Linux 保持一致
    _pad_last: [u32; 11],
}

bitflags! {
    pub struct TimexModes: u32 {
        const ADJ_OFFSET           = 0x0001;
        const ADJ_FREQUENCY        = 0x0002;
        const ADJ_MAXERROR         = 0x0004;
        const ADJ_ESTERROR         = 0x0008;
        const ADJ_STATUS           = 0x0010;
        const ADJ_TIMECONST        = 0x0020;
        const ADJ_TAI              = 0x0080;
        const ADJ_SETOFFSET        = 0x0100;
        const ADJ_MICRO            = 0x1000;
        const ADJ_NANO             = 0x2000;
        const ADJ_TICK             = 0x4000;
        // 仅供用户态使用
        const ADJ_OFFSET_SINGLESHOT = 0x8001;
        const ADJ_OFFSET_SS_READ    = 0xa001;
    }
}

bitflags! {
    /// struct timex 的 status 字段所用的状态位
    // ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/syscall/time.rs
    pub struct TimexStatus: u32 {
        const STA_PLL        = 0x0001;
        const STA_PPSFREQ    = 0x0002;
        const STA_PPSTIME    = 0x0004;
        const STA_FLL        = 0x0008;
        const STA_INS        = 0x0010;
        const STA_DEL        = 0x0020;
        const STA_UNSYNC     = 0x0040;
        const STA_FREQHOLD   = 0x0080;
        const STA_PPSSIGNAL  = 0x0100;
        const STA_PPSJITTER  = 0x0200;
        const STA_PPSWANDER  = 0x0400;
        const STA_PPSERROR   = 0x0800;
        const STA_CLOCKERR   = 0x1000;
        const STA_NANO       = 0x2000;
        const STA_MODE       = 0x4000;
        const STA_CLK        = 0x8000;

        /// 只读位的掩码
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/time.rs
        const STA_RONLY = Self::STA_PPSSIGNAL.bits()
                         | Self::STA_PPSJITTER.bits()
                         | Self::STA_PPSWANDER.bits()
                         | Self::STA_PPSERROR.bits()
                         | Self::STA_CLOCKERR.bits()
                         | Self::STA_NANO.bits()
                         | Self::STA_MODE.bits()
                         | Self::STA_CLK.bits();
    }
}
// 全局变量：保存上一次以非 0 modes 设置过的 kerntimex
// ★[借鉴·Chronix] 下 28 行沿用自 Chronix:os/src/syscall/time.rs
pub static TIMEX: SpinNoIrqLock<KernTimex> = SpinNoIrqLock::new(KernTimex {
    kt_modes: 0,
    _pad0: 0,
    kt_offset: 0,
    kt_freq: 0,
    kt_maxerror: 0,
    kt_esterror: 0,
    kt_status: 0,
    _pad1: 0,
    kt_constant: 0,
    kt_precision: 0,
    kt_tolerance: 0,
    kt_time: TimeVal { sec: 0, usec: 0 },
    kt_tick: 10000,
    kt_ppsfreq: 0,
    kt_jitter: 0,
    kt_shift: 0,
    _pad2: 0,
    kt_stabil: 0,
    kt_jitcnt: 0,
    kt_calcnt: 0,
    kt_errcnt: 0,
    kt_stbcnt: 0,
    kt_tai: 0,
    _pad_last: [0; 11],
});

/// 内核时间调整接口
pub fn sys_adjtimex(timex: usize) -> SysResult {
    /// 对应 Linux 的 do_adjtimex
    fn do_adjtimex(timex: &mut KernTimex) -> SysResult {
        if timex.kt_modes == 0x80000 {
            return Err(SysError::EINVAL);
        }
        let allowed = TimexModes::all();
        let mode_flags = match TimexModes::from_bits(timex.kt_modes) {
            None => return Err(SysError::EINVAL),
            Some(parsed) => {
                if !(parsed & !allowed).is_empty() {
                    return Err(SysError::EINVAL);
                } else {
                    parsed
                }
            }
        };
        let mut outcome = 0;
        if mode_flags.contains(TimexModes::ADJ_SETOFFSET) {
            let mut offset = TimeSpec::ZERO;
            offset.tv_sec = timex.kt_time.sec;
            offset.tv_nsec = timex.kt_time.usec;
            if mode_flags.contains(TimexModes::ADJ_NANO) {
                offset.tv_nsec *= 1000;
            }
            outcome = add_offset(&offset)?;
        }
        if mode_flags.contains(TimexModes::ADJ_TICK) {
            let tick_val = timex.kt_tick;
            if tick_val < 9000 || tick_val > 11000 {
                return Err(SysError::EINVAL);
            }
        }
        Ok(outcome)
    }

    /// 校验并叠加偏移量的辅助函数
    fn add_offset(delta: &TimeSpec) -> SysResult {
        if !delta.is_valid() {
            return Err(SysError::EINVAL);
        }
        let base = TimeSpec::wall_time();
        let adjusted = TimeSpec {
            tv_sec: base.tv_sec + delta.tv_sec,
            tv_nsec: base.tv_nsec + delta.tv_nsec,
        };
        let delta_span: Duration = (*delta).into();
        let base_span: Duration = base.into();
        if delta_span > get_current_time_duration().saturating_sub(base_span)
            || !adjusted.is_valid()
        {
            return Err(SysError::EINVAL);
        }
        Ok(0)
    }
    let cur = current_task().unwrap().clone();
    let mut read_copy = *UserMutPtr::new(timex as *mut KernTimex)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .to_ref();
    let req_modes = read_copy.kt_modes;
    if req_modes == 0x8000 {
        return Err(SysError::EINVAL);
    }
    let write_handle = UserMutPtr::new(timex as *mut KernTimex)
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    if req_modes == 0 {
        let snapshot = *TIMEX.lock();
        write_handle.write(snapshot);
        return Ok(0);
    }

    // ★[LTP adjtimex02] 任何非 0 modes 都属于"设置"操作,需 CAP_SYS_TIME;
    // 非 root(euid!=0,如 SAFE_SETEUID(nobody))调用带 SET_MODE 的 adjtimex 必返 EPERM。
    // 纯查询(modes==0)已在上方提前返回,不受影响;adjtimex01/03 以 root(euid==0) 运行,零回归。
    if cur.euid() != 0 {
        return Err(SysError::EPERM);
    }

    let result = do_adjtimex(&mut read_copy)?;
    read_copy.kt_tick = 10000;
    *TIMEX.lock() = read_copy;
    write_handle.write(read_copy);
    Ok(result)
}

/// 相较 adjtimex，可指定要调整的时钟
pub fn sys_clock_adjtime(clock_id: usize, timex: usize) -> SysResult {
    let cur = current_task().unwrap().clone();
    let _probe = UserMutPtr::new(timex as *mut KernTimex)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .to_ref();
    match clock_id {
        CLOCK_REALTIME => sys_adjtimex(timex),
        // ★[LTP clock_adjtime02] 无效/不支持的 clockid(如 tst_get_max_clocks()=24、25)
        // 必须返回 EINVAL。Linux 的 clock_adjtime 仅对 CLOCK_REALTIME 走 do_adjtimex,
        // 其余静态 POSIX 时钟无 adjtime 入口。原先无条件 Ok(0) 会让 tc[0]/tc[1] 误判通过。
        // EFAULT 探测已在上方对 timex 指针完成,保证 tc[2](bad_addr)仍先返回 EFAULT。
        _ => Err(SysError::EINVAL),
    }
}

pub fn sys_timer_create(clockid: usize, sevp: usize, timerid_ptr: usize) -> SysResult {
    // The timer engine uses wall/monotonic elapsed time.  Do not silently
    // accept CPU clocks or unknown/negative clock IDs whose semantics it cannot
    // implement.  BOOTTIME currently shares the monotonic source because this
    // kernel has no suspend interval to add.
    match clockid {
        CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME => {}
        _ => return Err(SysError::EINVAL),
    }
    log::info!("[timer_create] clock_id is {}", clockid);
    let cur = current_task().unwrap().clone();
    let notify_spec = if sevp == 0 {
        Sigevent {
            sigev_notify: SIGEV_SIGNAL,
            sigev_signo: SIGALRM as i32,
            sigev_value: Sigval { sival_ptr: 0 },
            sigev_notify_function: 0,
            sigev_notify_attributes: 0,
            _reserved: [0; 32],
        }
    } else {
        *(UserMutPtr::new(sevp as *const Sigevent)
            .ensure_read(&mut cur.get_vm_space().lock())
            .ok_or(SysError::EFAULT)?
            .to_ref())
    };
    match notify_spec.sigev_notify {
        SIGEV_SIGNAL | SIGEV_NONE | SIGEV_THREAD_ID => {}
        _ => return Err(SysError::EINVAL),
    }
    if matches!(notify_spec.sigev_notify, SIGEV_SIGNAL | SIGEV_THREAD_ID) {
        let signo = notify_spec.sigev_signo as isize;
        if signo <= 0 || signo as usize > SIGRTMAX {
            return Err(SysError::EINVAL);
        }
    }
    if notify_spec.sigev_notify == SIGEV_THREAD_ID {
        let tid = notify_spec.thread_id();
        if tid <= 0 {
            return Err(SysError::EINVAL);
        }
        let target = crate::task::manager::TASK_MANAGER
            .get_task(
                cur.resolve_namespace_pid(tid as usize)
                    .ok_or(SysError::EINVAL)?,
            )
            .ok_or(SysError::EINVAL)?;
        // 内核的 SIGEV_THREAD_ID 是线程定向通知，不是任意 TID
        // 发信号接口；目标必须属于当前线程组。
        if target.pid() != cur.pid() {
            return Err(SysError::EINVAL);
        }
    }
    log::info!(
        "[timer_create] sevp is signo {}, notify is {} ",
        notify_spec.sigev_signo,
        notify_spec.sigev_notify
    );

    // Linux's syscall writes `kernel_timer_t` (signed 32-bit), not libc's
    // pointer-sized public `timer_t`.  Validate this output before allocating
    // or publishing an entry so every EFAULT path is side-effect free.
    let id_dst = UserMutPtr::new(timerid_ptr as *mut KernelTimerId)
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;

    // Allocate and publish under the process-wide registry lock.  Threads in
    // one group therefore cannot receive duplicate IDs, while forked children
    // own an independent empty namespace.
    let owner = cur.get_leader();
    let new_id = cur.with_mut_posix_timers(|registry| -> Result<TimerId, SysError> {
        let new_id = registry.allocate_id().ok_or(SysError::EAGAIN)?;
        let mut timer_notify = notify_spec;
        if sevp == 0 {
            // Linux's implicit SIGEV_SIGNAL notification returns the allocated
            // timer ID in sival_int.  An explicit sigevent remains byte-for-byte
            // owned by userspace and is never overwritten by the kernel.
            timer_notify.sigev_value = Sigval {
                sival_int: new_id as i32,
            };
        }
        let entry = PosixTimer {
            task: Arc::downgrade(&owner),
            timer_id: new_id,
            registry_epoch: registry.epoch(),
            clock_id: clockid,
            sigevent: timer_notify,
            interval: Duration::ZERO,
            next_expire: Duration::ZERO,
            interval_id: 0,
            last_overrun: 0,
        };
        let replaced = registry.insert(new_id, entry);
        debug_assert!(replaced.is_none());
        Ok(new_id)
    })?;
    // allocate_id caps the namespace at kernel_timer_t::MAX.
    let kernel_id = new_id as KernelTimerId;
    log::info!("[timer_create] timer_id write {}", new_id);

    // No fallible operation remains after publication.  The prevalidated
    // destination receives exactly four bytes, matching glibc's local
    // `kernel_timer_t` object and preserving adjacent stack storage.
    id_dst.write(kernel_id);
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/syscall/time.rs

    Ok(0)
}

pub fn sys_timer_settime(
    timerid: TimerId,
    flags: usize,
    new_value_ptr: usize,
    old_value_ptr: usize,
) -> SysResult {
    const TIMER_ABSTIME: usize = 1;
    if flags & !TIMER_ABSTIME != 0 {
        return Err(SysError::EINVAL);
    }
    let cur = current_task().unwrap().clone();
    if new_value_ptr == 0 {
        return Err(SysError::EINVAL);
    }
    let new_spec = *(UserMutPtr::new(new_value_ptr as *const ITimerSpec)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .to_ref());

    if !new_spec.is_valid() {
        return Err(SysError::EINVAL);
    }
    let old_dst = if old_value_ptr != 0 {
        Some(
            UserMutPtr::new(old_value_ptr as *mut ITimerSpec)
                .ensure_write(&mut cur.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?,
        )
    } else {
        None
    };
    cur.with_mut_posix_timers(|registry| -> Result<isize, SysError> {
        let entry = registry.get_mut(&timerid).ok_or(SysError::EINVAL)?;
        if let Some(old_dst) = old_dst {
            let saved_old = ITimerSpec {
                it_interval: entry.interval.into(),
                it_value: entry
                    .next_expire
                    .saturating_sub(get_current_time_duration())
                    .into(),
            };
            old_dst.write(saved_old);
        }
        entry.interval = new_spec.it_interval.into();

        let requested: Duration = new_spec.it_value.into();
        entry.interval_id = entry.interval_id.wrapping_add(1);
        entry.last_overrun = 0;

        if requested.is_zero() {
            entry.next_expire = Duration::ZERO;
        } else {
            let now = get_current_time_duration();
            let fire_at = if flags == TIMER_ABSTIME {
                match entry.clock_id {
                    CLOCK_REALTIME => requested.saturating_sub(clock_deviation(CLOCK_REALTIME)),
                    CLOCK_MONOTONIC | CLOCK_BOOTTIME => requested,
                    _ => return Err(SysError::EINVAL),
                }
            } else {
                now.checked_add(requested).ok_or(SysError::EINVAL)?
            };
            entry.next_expire = fire_at;
            let payload = Box::new(PosixTimer {
                task: entry.task.clone(),
                timer_id: entry.timer_id,
                registry_epoch: entry.registry_epoch,
                clock_id: entry.clock_id,
                sigevent: entry.sigevent,
                interval: entry.interval,
                next_expire: entry.next_expire,
                interval_id: entry.interval_id,
                last_overrun: 0,
            });
            let scheduled = Timer::new(fire_at, payload);
            TIMER_MANAGER.add_timer(scheduled);
        }
        Ok(0)
    })
}

pub fn sys_timer_gettime(timerid: TimerId, curr_value_ptr: usize) -> SysResult {
    let cur = current_task().unwrap().clone();
    let cur_dst = UserMutPtr::new(curr_value_ptr as *mut ITimerSpec)
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;
    cur.with_mut_posix_timers(|registry| -> SysResult {
        let entry = registry.get_mut(&timerid).ok_or(SysError::EINVAL)?;
        let snapshot = ITimerSpec {
            it_interval: entry.interval.into(),
            it_value: entry
                .next_expire
                .saturating_sub(get_current_time_duration())
                .into(),
        };
        cur_dst.write(snapshot);
        Ok(0)
    })
}

/// timer_delete：销毁指定的 POSIX 定时器
pub fn sys_timer_delete(timerid: TimerId) -> SysResult {
    let cur = current_task().unwrap().clone();
    cur.with_mut_posix_timers(|registry| {
        if let Some(mut removed) = registry.remove(&timerid) {
            removed.interval_id = removed.interval_id.wrapping_add(1);
            Ok(0)
        } else {
            return Err(SysError::EINVAL);
        }
    })
}

pub fn sys_timer_getoverrun(timerid: TimerId) -> SysResult {
    let cur = current_task().unwrap().clone();

    cur.with_mut_posix_timers(|registry| -> SysResult {
        let entry = registry.get(&timerid).ok_or(SysError::EINVAL)?;
        // 返回上一次**已成功投递**信号时记录的 overrun 计数；
        // 若尚未投递过或定时器已被撤销，则返回 0。
        Ok(entry.last_overrun as isize)
    })
}

pub fn sys_timerfd_create(clockid: usize, flags: usize) -> SysResult {
    log::info!("timerfd_create clock_id is {}, flags is {}", clockid, flags);
    if clockid != CLOCK_MONOTONIC && clockid != CLOCK_REALTIME && clockid != CLOCK_BOOTTIME {
        return Err(SysError::EINVAL);
    }
    const TFD_NONBLOCK: i32 = OpenFlags::O_NONBLOCK.bits();
    const TFD_CLOEXEC: i32 = OpenFlags::O_CLOEXEC.bits();
    let valid_mask = (TFD_NONBLOCK | TFD_CLOEXEC) as usize;
    if flags & !valid_mask != 0 {
        return Err(SysError::EINVAL);
    }
    let cur = current_task().unwrap().clone();
    let backing_timer = Arc::new(Mutex::new(TimerFd {
        clock_id: clockid,
        interval: Duration::ZERO,
        next_expire: Duration::ZERO,
        interval_id: alloc_timer_id(),
        expirations: 0,
        cancel_on_set: false,
        realtime_epoch: realtime_epoch(),
        realtime_deadline: None,
        canceled: false,
        wait_wakers: alloc::collections::VecDeque::new(),
    }));
    if clockid == CLOCK_REALTIME {
        register_realtime_timerfd(&backing_timer);
    }
    let want_nonblock = (flags as i32 & TFD_NONBLOCK) != 0;
    let want_cloexec = (flags as i32 & TFD_CLOEXEC) != 0;
    // ★P0 重构：timerfd 的文件状态标志与 fd 标志要分层存放。
    // O_NONBLOCK 属于 file status flag；O_CLOEXEC 必须归入 FdFlags，
    // 不能塞进 FileShared::flags 再靠 from_bits_truncate 把非法位悄悄丢掉。
    // 为 timerfd 构造一个新的文件对象
    let dentry = TmpDentry::new("", None);
    let inode = TmpSysInode::new(InodeMode::FILE, Arc::new(EmptyFile {}));
    dentry.set_inode(inode);
    let tfd_file = Arc::new(TimerFdFile {
        file_inner: FileShared {
            dentry: dentry,
            offset: AtomicUsize::new(0),
            flags: SpinNoIrqLock::new({
                let mut status_flags = OpenFlags::empty();
                if want_nonblock {
                    status_flags.insert(OpenFlags::O_NONBLOCK);
                }
                status_flags
            }),
        },
        timer: backing_timer,
    });

    let fd_flags = if want_cloexec {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    let mut pending = Some(FdInfo::new(tfd_file, fd_flags));
    let fd_result = cur.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
    drop(pending);
    Ok(fd_result? as isize)
}

pub fn sys_timerfd_settime(
    fd: usize,
    flags: usize,
    new_value_ptr: usize,
    old_value_ptr: usize,
) -> SysResult {
    // ★[LTP timerfd_settime01] flags 只允许 TFD_TIMER_ABSTIME(1) | TFD_TIMER_CANCEL_ON_SET(2);
    //   置任何其它位(如 -1)必须 EINVAL。合法调用(flags=0/1/2/3)照常走原逻辑,零回归。
    //   注:EBADF(坏 fd)/EINVAL(非 timerfd)由下方 fd 解析先行拦截,故本校验置于其后。
    const TFD_TIMER_ABSTIME: usize = 1;
    const TFD_TIMER_CANCEL_ON_SET: usize = 2;
    const TFD_SETTIME_FLAGS: usize = TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET;
    let cur = current_task().unwrap().clone();
    let tfd_file = cur
        .with_fd_table(|table| table.get_file(fd))?
        .downcast_arc::<TimerFdFile>()
        .map_err(|_| SysError::EINVAL)?;

    if flags & !TFD_SETTIME_FLAGS != 0 {
        return Err(SysError::EINVAL);
    }

    let new_spec = *(UserMutPtr::new(new_value_ptr as *const ITimerSpec)
        .ensure_read(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?
        .to_ref());

    if !new_spec.is_valid() {
        return Err(SysError::EINVAL);
    }

    let clock_id = tfd_file.timer.lock().clock_id;
    if flags & TFD_TIMER_CANCEL_ON_SET != 0 && clock_id != CLOCK_REALTIME {
        return Err(SysError::EINVAL);
    }

    let old_dst = if old_value_ptr != 0 {
        Some(
            UserMutPtr::new(old_value_ptr as *mut ITimerSpec)
                .ensure_write(&mut cur.get_vm_space().lock())
                .ok_or(SysError::EFAULT)?,
        )
    } else {
        None
    };

    let mut tfd = tfd_file.timer.lock();
    let (realtime_deviation, realtime_generation) = if clock_id == CLOCK_REALTIME {
        realtime_snapshot()
    } else {
        (Duration::ZERO, realtime_epoch())
    };

    if let Some(old_dst) = old_dst {
        old_dst.write(ITimerSpec {
            it_interval: tfd.interval.into(),
            it_value: tfd
                .next_expire
                .saturating_sub(get_current_time_duration())
                .into(),
        });
    }

    let hw_now = get_current_time_duration();
    let requested: Duration = new_spec.it_value.into();
    let absolute_realtime =
        !requested.is_zero() && flags & TFD_TIMER_ABSTIME != 0 && clock_id == CLOCK_REALTIME;
    let fire_at = if requested.is_zero() {
        Duration::ZERO
    } else if flags & TFD_TIMER_ABSTIME != 0 {
        let deadline = match clock_id {
            CLOCK_REALTIME => requested.saturating_sub(realtime_deviation),
            CLOCK_MONOTONIC | CLOCK_BOOTTIME => requested,
            _ => return Err(SysError::EINVAL),
        };
        core::cmp::max(deadline, hw_now)
    } else {
        hw_now.checked_add(requested).ok_or(SysError::EINVAL)?
    };

    tfd.interval = new_spec.it_interval.into();
    tfd.interval_id = tfd.interval_id.wrapping_add(1);
    let generation = tfd.interval_id;
    tfd.expirations = 0;
    tfd.canceled = false;
    tfd.cancel_on_set = !requested.is_zero()
        && clock_id == CLOCK_REALTIME
        && flags & (TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET)
            == (TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET);
    tfd.realtime_epoch = realtime_generation;
    tfd.realtime_deadline = absolute_realtime.then_some(requested);
    if !new_spec.it_value.is_zero() {
        tfd.next_expire = fire_at;
        TIMER_MANAGER.add_timer(Timer::new(
            fire_at,
            Box::new(TimerFdEvent {
                timer: Arc::clone(&tfd_file.timer),
                interval_id: generation,
            }),
        ))
    } else {
        tfd.next_expire = Duration::ZERO;
    }
    Ok(0)
}

pub fn sys_timerfd_gettime(fd: usize, curr_value_ptr: usize) -> SysResult {
    let cur = current_task().unwrap().clone();
    let tfd_file = cur
        .with_fd_table(|table| table.get_file(fd))?
        .downcast_arc::<TimerFdFile>()
        .map_err(|_| SysError::EINVAL)?;

    let tfd = tfd_file.timer.lock();
    let hw_now = get_current_time_duration();
    let cur_dst = UserMutPtr::new(curr_value_ptr as *mut ITimerSpec)
        .ensure_write(&mut cur.get_vm_space().lock())
        .ok_or(SysError::EFAULT)?;

    cur_dst.write(ITimerSpec {
        it_interval: tfd.interval.into(),
        it_value: tfd.next_expire.saturating_sub(hw_now).into(),
    });
    Ok(0)
}

/// settimeofday 系统调用 —— 设置系统的实时时钟
/// tv：指向用户态 TimeVal 的指针（为 NULL 时不做任何事）
/// tz：时区结构指针（被忽略，在 Linux 上已废弃）
pub fn sys_settimeofday(tv: usize, _tz: usize) -> SysResult {
    if tv == 0 {
        // 空指针：直接成功返回，不做任何修改（兼容 glibc）
        return Ok(0);
    }
    let cur = current_task().unwrap().clone();
    if cur.euid() != 0 && !cur.has_capability(crate::task::cap::CapSet::SysTime) {
        return Err(SysError::EPERM);
    }
    let vm_space = cur.get_vm_space();
    let mut addr_space = vm_space.lock();
    let src = UserMutPtr::new(tv as *const TimeVal)
        .ensure_read(&mut addr_space)
        .ok_or(SysError::EFAULT)?;
    let user_tv: TimeVal = *src.to_ref();

    // 校验微秒字段的取值范围
    if (user_tv.sec as isize) < 0 || (user_tv.usec as isize) < 0 || user_tv.usec >= 1_000_000 {
        return Err(SysError::EINVAL);
    }

    let target = Duration::new(user_tv.sec as u64, (user_tv.usec * 1000) as u32);
    let hw_now = get_current_time_duration();
    // ★MOD-TIME-002：更新 CLOCK_DEVIATION，使后续读取
    // CLOCK_REALTIME 时返回 target。
    let epoch = set_clock_deviation(CLOCK_REALTIME, target.saturating_sub(hw_now));
    timerfd_realtime_changed(epoch);
    Ok(0)
}
