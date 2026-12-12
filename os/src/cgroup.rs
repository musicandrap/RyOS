//! [5.x] cgroup 资源隔离基础 —— 统一抽象，三资源同构。【仅 SMP 编译；单核零侵入】
//!
//! 前因（之前实现）：内核无任何资源隔离——CPU 由 FIFO+steal 自由竞争、内存只有全局水位 OOM、
//!   I/O 单进程可独占设备锁。一个负载能抢光/撑爆/拖垮其它任务（缺陷#5 关联）。
//! 为什么做：隔离比"安全"更适合本赛道（机制非策略、可量化、可演示），且天然长在已有的
//!   异步调度器 / per-CPU 帧分配 / 块设备之上。本模块先立【统一 cgroup 抽象 + 每任务归属 +
//!   fork 继承 + CPU 时间记账】，把 CPU/内存/IO 三资源放进同一结构，后续逐个接 enforcement。
//! 后果（现在实现）：
//!   - 每个 TaskBlock 持 `Arc<Cgroup>`，fork 继承父 cgroup（隔离的归属语义）；
//!   - CpuController 记账 runtime_ns（仅启用配额时于 schedule 结算处累加），weight 接入加权 vruntime；
//!   - MemController/IoController 承载计数与上限（CPU 加权 vruntime + 带宽配额已 enforcement；
//!     mem 上限已接缺页路径 enforcement（[5.5] try_charge_mem，超额缺页失败→OOM）；帧级精确记账需 hal FrameOwner 绑定，osr hal 暂无该接口 → 按任务缺页页数近似记账、不绑定帧）。
//!   - ★ shared-nothing：记账全是 per-cgroup 原子计数，不引入任何全局临界区。

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// [2026-07-26 删除·cgroup CPU 配额与 IO 令牌桶] 唯一写入口 SYSCALL_CGROUP_SET 已删,
//   quota/rate 恒 0,整套 enforcement(check_cpu_quota/io_throttle/sleep_or_exit)是永不
//   触发的死代码,却在每次 syscall 入口、每次任务切出、每次 read/write 各收一次判断税。
//   保留:weight(vruntime 加权的活读者)、MemController(CHARGE_ARMED 快路,零税)、pids 计数。

/// CPU 控制器：只剩调度份额。
pub struct CpuController {
    /// 调度份额权重（接 vruntime 加权；越大越多占 CPU）。默认 1024（Linux nice 0）。
    pub weight: AtomicU64,
}

/// 内存控制器：已用页 + 上限。上限已接缺页路径 enforcement（try_charge_mem，超额缺页失败→OOM）；帧级精确记账需 FrameTracker 绑 cgroup（osr hal 暂无 FrameOwner），故按缺页页数近似记账、不绑定具体帧。
pub struct MemController {
    pub used_pages: AtomicUsize,
    /// 0 = 不限。
    pub max_pages: AtomicUsize,
}

/// 一个资源控制组：CPU 份额 + 内存上限 + PID 计数。
pub struct Cgroup {
    pub cpu: CpuController,
    pub mem: MemController,
    pub pids: AtomicUsize,
    /// 0 = 不限。
    pub pids_max: AtomicUsize,
}

impl Cgroup {
    /// 根 cgroup：全不限（默认归属，行为与"无隔离"完全一致 → 零回归）。
    pub fn new_root() -> Arc<Self> {
        Arc::new(Self {
            cpu: CpuController {
                weight: AtomicU64::new(1024),
            },
            mem: MemController {
                used_pages: AtomicUsize::new(0),
                max_pages: AtomicUsize::new(0),
            },
            pids: AtomicUsize::new(0),
            pids_max: AtomicUsize::new(0),
        })
    }

    /// 子 cgroup：继承父的权重/上限，计数清零。leader fork（新进程）默认建此子 cgroup；线程（CLONE_THREAD）共用父实例。
    #[allow(dead_code)]
    pub fn new_child(parent: &Arc<Cgroup>) -> Arc<Self> {
        Arc::new(Self {
            cpu: CpuController {
                weight: AtomicU64::new(parent.cpu.weight.load(Ordering::Relaxed)),
            },
            mem: MemController {
                used_pages: AtomicUsize::new(0),
                max_pages: AtomicUsize::new(parent.mem.max_pages.load(Ordering::Relaxed)),
            },
            pids: AtomicUsize::new(0),
            pids_max: AtomicUsize::new(parent.pids_max.load(Ordering::Relaxed)),
        })
    }

    // charge_cpu 已删:每次任务切出白付一次 Acquire load,quota 恒 0 永不累加。

    /// [5.4] PID 上限强制：尝试为本 cgroup 记一个新进程名额。
    /// 返回 true=允许（已 fetch_add）；false=超 pids_max（已回滚，调用方应返 EAGAIN）。
    /// pids_max=0 表示不限 → 永远允许且仍记账（便于观测 pids.current）。
    /// 乐观 fetch_add-then-check（非 CAS 循环）：多核并发 fork 同父时超额者各自回滚，
    /// 偶发瞬时越界可接受（限流器语义），无锁 shared-nothing。
    #[inline]
    pub fn try_charge_pid(&self) -> bool {
        let prev = self.pids.fetch_add(1, Ordering::AcqRel);
        let max = self.pids_max.load(Ordering::Relaxed);
        if max != 0 && prev >= max {
            self.pids.fetch_sub(1, Ordering::AcqRel); // 回滚
            return false;
        }
        true
    }

    /// 进程消亡时归还一个 PID 名额（与 try_charge_pid 配对，TCB Drop 调用）。
    #[inline]
    pub fn uncharge_pid(&self) {
        if self.pids.load(Ordering::Acquire) > 0 {
            self.pids.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// [5.5] 内存上限强制：尝试为本 cgroup 记 n 个物理页。
    /// 返回 true=允许（已计入 used_pages）；false=超 max_pages（未计入，调用方应让缺页失败→OOM）。
    /// max_pages=0 表示不限 → 永远允许（仅记账，零回归）。max!=0 时 CAS 循环精确不越界。
    #[inline]
    pub fn try_charge_mem(&self, n: usize) -> bool {
        let max = self.mem.max_pages.load(Ordering::Relaxed);
        if max == 0 {
            self.mem.used_pages.fetch_add(n, Ordering::Relaxed);
            return true;
        }
        let mut cur = self.mem.used_pages.load(Ordering::Relaxed);
        loop {
            if cur + n > max {
                return false; // 超限：拒绝（不计入）
            }
            match self.mem.used_pages.compare_exchange_weak(
                cur,
                cur + n,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// 归还 n 个物理页名额（与 try_charge_mem 配对：munmap/exec 重建/进程消亡时）。saturating 防下溢。
    #[inline]
    pub fn uncharge_mem(&self, n: usize) {
        if n == 0 {
            return;
        }
        let mut cur = self.mem.used_pages.load(Ordering::Relaxed);
        loop {
            let new = cur.saturating_sub(n);
            match self.mem.used_pages.compare_exchange_weak(
                cur,
                new,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    // [2026-07-26 删除] cpu_over_quota/has_cpu_quota/check_cpu_quota/io_charge/io_throttle
    // 及其专用等待原语 sleep_or_exit:enforcement 全链死代码,见文件头说明。
}

lazy_static::lazy_static! {
    /// 全局根 cgroup：未显式分组的任务都归属它（不限，零回归）。
    pub static ref ROOT_CGROUP: Arc<Cgroup> = Cgroup::new_root();
}
