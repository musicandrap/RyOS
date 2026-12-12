//! 页缓存所使用的物理页封装

use core::{
    cmp,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Poll, Waker},
};

use alloc::{
    alloc::Global,
    sync::{Arc, Weak},
    vec::Vec,
};
use hal::{
    addr::{PhysPageNum, RangePPNHal},
    allocator::{FrameAllocatorHal, FrameAllocatorTrackerExt},
    constant::{Constant, ConstantsHal},
    util::smart_point::StrongArc,
};

use crate::{
    fs::vfs::Inode,
    mm::{
        allocator::{frames_alloc, FrameAllocator},
        FrameTracker,
    },
    sync::mutex::SpinNoIrqLock,
};

pub struct Page {
    /// 标记该页帧的脏属性等状态
    pub is_dirty: AtomicBool,
    /// 每次变脏都递增的世代。回写只能清除自己快照的那一代，
    /// 防止并发新写在 I/O 完成时被误标为 clean。
    dirty_generation: AtomicUsize,
    /// ★ 半填充屏障：占位页(get_or_fill 的 leader 正在填充)期间为 false，填好后置 true。
    /// follower 在 wait_ready 上自旋等待，避免读到全零/半填充的占位页(并发一致性修复)。
    /// 用 Release/Acquire 配对：leader 填数据的写 happens-before set_ready，等到 ready 的核
    /// 必然看到完整页数据。
    pub ready: AtomicBool,
    /// 异步 leader 在块 I/O 期间可能随任务退出而被取消。此时不能把
    /// 未填充的零页当成成功页，也不能让 follower 永久挂起。`fill_failed`
    /// 与 ready 的 Release/Acquire 发布配对：follower 醒来后重试 single-flight。
    fill_failed: AtomicBool,
    /// 异步 follower 的等待者。旧路径在 ready=false 时反复 yield 并立即
    /// 重新入队，一次块 I/O 会放大成大量 executor 锁与跨核唤醒。现在由
    /// leader 的 set_ready 一次性唤醒，未就绪期间 follower 不占用运行队列。
    ready_waiters: SpinNoIrqLock<Vec<Waker>>,
    /// 当该页归属某个文件时，表示其在文件中的偏移
    pub index: usize,
    /// ★[题2/fs-readwrite 竞态根治] 页帧数据的 seqlock 版本号。write_at/read_at 对裸帧的 memcpy 本身
    ///   锁外无屏障:写端(printf)与读端(awk)经 get_inode 唯一实例共用同一帧,而 `ready` 屏障只覆盖初始
    ///   fill、覆盖不到 set_ready【之后】的数据写 → LA 弱内存序下读端可能读到旧零帧(sum≠15)。此计数
    ///   给数据写建立 Release/Acquire 边(写前后各 +1:奇=写进行中、偶=完成;读端 Acquire 消费并校验读
    ///   期间无写)。单核无并发、不引入(非 smp 字节不变)。
    #[cfg(feature = "smp")]
    pub data_seq: AtomicUsize,
    /// 本页持有的物理页帧
    pub frame: StrongArc<FrameTracker>,
    /// ★ P1 页缓存记账：本页缓存帧记到哪个 cgroup（= 首次缺页/建页者所属 cgroup）。
    /// 仅在 try_charge_mem 成功时为 Some（保证与 Drop 的 uncharge 严格配对、不下溢）；
    /// 用 Weak 不延长 cgroup 寿命(cgroup 先亡则 upgrade 失败、跳过 uncharge)。仅 SMP 编译(cgroup 模块本身 cfg(smp))。
    #[cfg(feature = "smp")]
    owner: Option<Weak<crate::cgroup::Cgroup>>,
}

unsafe impl Send for Page {}
unsafe impl Sync for Page {}

pub const PAGE_SIZE: usize = Constant::PAGE_SIZE;
impl Page {
    /// 序列写者入口。旧实现的两个写者都用 fetch_add，第二个写者
    /// 会把“写入中”的奇数变回偶数，使读者误接受撕裂数据。只有
    /// CAS 成功把 even 改为 odd 的写者才能触碰页数据。
    #[cfg(feature = "smp")]
    fn begin_data_write(&self) -> usize {
        loop {
            let seq = self.data_seq.load(Ordering::Acquire);
            if seq & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            if self
                .data_seq
                .compare_exchange_weak(
                    seq,
                    seq.wrapping_add(1),
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return seq;
            }
            core::hint::spin_loop();
        }
    }

    #[cfg(feature = "smp")]
    fn end_data_write(&self, seq: usize) {
        self.data_seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// 尝试分配一个物理页帧并据此构造 Page。
    pub fn try_new(index: usize) -> Option<Arc<Self>> {
        let tracker = FrameAllocator.alloc_tracker(1)?;
        // 把整页数据清零
        tracker.range_ppn.get_slice_mut::<u8>().fill(0);
        // ★ P1：页缓存帧记账到当前任务所属 cgroup（堵"狂写大文件绕过 memcg 配额"）。
        //   charge 成功才记 owner → Drop 时精确 uncharge、与 charge 一一配对。仅 SMP。
        #[cfg(feature = "smp")]
        let owner = Self::charge_owner();
        Some(Arc::new(Self {
            is_dirty: AtomicBool::new(false), // 后续可能补充更多标志位
            dirty_generation: AtomicUsize::new(0),
            ready: AtomicBool::new(false), // 占位即未就绪，填好后由 set_ready 置位
            fill_failed: AtomicBool::new(false),
            ready_waiters: SpinNoIrqLock::new(Vec::new()),
            index,
            #[cfg(feature = "smp")]
            data_seq: AtomicUsize::new(0),
            frame: StrongArc::new(tracker),
            #[cfg(feature = "smp")]
            owner,
        }))
    }

    /// 分配一个物理页帧并据此构造 Page。
    pub fn new(index: usize) -> Arc<Self> {
        Self::try_new(index).expect("[Page]: allocating page failed")
    }

    /// ★ P1：把一张页缓存帧记到当前任务所属 cgroup。返回 Some(weak)=已计入(供 Drop 反记账);
    /// None=无当前任务/超限未计入(此页不计 cgroup 账)。current_task 在 Page::new 同步段读取
    /// (get_or_fill[_async] leader 在第一个 .await 之前建页)→ 计费 cgroup 即真实属主。
    #[cfg(feature = "smp")]
    fn charge_owner() -> Option<Weak<crate::cgroup::Cgroup>> {
        if let Some(t) = crate::processor::processor::current_task() {
            if t.cgroup.try_charge_mem(1) {
                return Some(alloc::sync::Arc::downgrade(&t.cgroup));
            }
        }
        None
    }
    /// 以可变切片形式返回该页所指向的原始数据
    pub fn get_slice_mut<T>(&mut self) -> &mut [T] {
        self.frame.range_ppn.get_slice_mut::<T>()
    }
    /// ★ 以 `&self` 内部可变方式返回页内裸数据切片，供 get_or_fill 的 leader 在页已插入缓存
    /// (强引用>1、无法 Arc::get_mut)后仍能填充。与 write_at(&self) 同为内部可变写裸帧的模型；
    /// 由 ready 屏障保证 follower 不会在填充中途读到。
    pub fn fill_slice_mut<T>(&self) -> &mut [T] {
        self.frame.range_ppn.get_slice_mut::<T>()
    }
    fn publish_ready(&self) {
        // ready 的发布和 waiter 的摘链必须受同一把锁串行：
        // poll 里的“再检查 + 登记”因此不可能落在发布与摘链之间，
        // 不会出现 ready=false 但永久丢失唤醒的窗口。
        let waiters = {
            let mut waiters = self.ready_waiters.lock();
            self.ready.store(true, Ordering::Release);
            core::mem::take(&mut *waiters)
        };
        // Waker::wake 可能重新进入 executor，绝不在页的锁内调用。
        for waiter in waiters {
            waiter.wake();
        }
    }

    /// 标记本页已填充完毕(Release：先于此的填充写对等到 ready 的核可见)。
    pub fn set_ready(&self) {
        self.publish_ready();
    }

    /// 发布一次被取消/失败的初始填充并唤醒所有 follower。该页在发布前
    /// 已从 FilePageCache map 中摘除；等待者只能用它判定重试，不会读其数据。
    pub fn set_fill_failed(&self) {
        self.fill_failed.store(true, Ordering::Relaxed);
        // A cancelled leader deliberately publishes no valid contents.  Wake
        // followers without applying the successful-fill truth assertion.
        self.publish_ready();
    }
    /// 自旋等待本页被 leader 填充完毕(Acquire 与 set_ready 的 Release 配对)。
    ///
    /// ★[2026-07-26 活性修复] 原实现是**无界裸自旋**：既不让出、也不排空 TLB 邮箱、
    /// 更没有任何自证手段。两个后果：
    ///   ① 若调用它时中断是关的（例如在某个 `SpinNoIrqLock` 临界区里走同步填充路径），
    ///      本核既收不到 IPI 也不 drain，发起 TLB 击落的核会永远等不到本核的 ACK；
    ///   ② leader 一旦挂死，follower 就把整个核烧满，而日志里一个字都不留 ——
    ///      官方评测里"某个核 120 秒满载却毫无输出"正是这个形态。
    /// 现改为：每轮排空 TLB 邮箱（消掉 ① 这条活性洞），并在超过阈值后**打印一次**
    /// 自证信息（消掉 ② 的静默）。**语义不变**：仍然等到 ready 为止，不引入超时放弃，
    /// 因为放弃等待会让调用者读到未填充的页——那正是我们在追的"读到旧数据"类故障。
    ///
    /// ★[2026-07-26 自愈化] 在此之上再补两件事，针对的是两条**结构性饥饿环**，
    /// 不是尾延迟调优（healthy path 上它们一次都不会触发）：
    ///   环A：块引擎的 completion pump 是绑核内核任务（固定 hart0）。若正在这里自旋
    ///        的核恰好是 hart0，pump 就永远排不上队，轮询式块 I/O 整体停摆 —— 而
    ///        leader 正等着那次 I/O，于是全体 follower 陪着一起挂。对策：自旋方每
    ///        `SELF_DRIVE_EVERY` 轮亲自调一次 `drive_block_engines_once()`，
    ///        把虚拟队列自己推进一格，不再依赖 pump 被调度。
    ///   环B：自驱推进完成的那次 I/O 会就地唤醒 leader，而默认落核策略会把它投回
    ///        **本核**队列——本核正在自旋、不回调度器，leader 永远等不到 poll。对策：
    ///        自救期间置起 per-hart 救援标志，由调度器把这段时间产生的唤醒改投别核
    ///        （见 `processor::SyncSpinRescueGuard` 与 executor 的 spawn 调度闭包）。
    ///
    /// 锁序论证（为什么在自旋中调块引擎是安全的）：`drive_block_engines_once` 只取
    /// 「引擎注册表锁 → 引擎 state 锁」，且完成回调 `finish()`（页锁外的 waker.wake、
    /// IoWake IPI）全在 state 锁**之外**执行。本函数的调用方最多持有 inode 的
    /// `data_resize_lock`(SpinSmp) 或页缓存 map 锁**之外**的位置（两个调用点都刻意在
    /// 缓存锁外等待）；而块引擎完成路径从不回头去取 inode/页缓存的任何一把锁，也不会
    /// 重新进入页缓存，故不构成环。引擎 state 锁本身也不可能被本核自己重入——本核唯一
    /// 会持有它的地方（enqueue/progress/wait_sync）都不调用页缓存。
    ///
    /// 更强的一条：这里**没有引入任何新的锁序边**。同步块读写 `read_blocks`/`write_blocks`
    /// 走的 `Engine::wait_sync` 本来就在每一轮里调同一个 `progress()`，而它的调用点
    /// （`cache_write_locked` → `write_data_locked` → 块设备写）正是持着 `data_resize_lock`
    /// 的那条路径。也就是说「持 inode 锁 → 取引擎 state 锁 → （必要时）取堆锁」这条边
    /// 今天已经存在且天天在跑，本改动只是让 follower 也走一遍同样的边。
    pub fn wait_ready(&self) -> bool {
        /// 约十亿次自旋才报一次；正常填充远达不到，只在真卡死时触发。
        const WARN_AFTER: u64 = 1 << 30;
        /// 每这么多轮自驱一次块引擎。取 2 的幂，取模编译成一条与运算。
        /// 选 4096：短到一次真实块 I/O 的等待里必然跨过若干次（环A 一旦成立就能自解），
        /// 又长到正常"leader 只是慢了一点"的场景里几乎不会白跑一趟引擎推进。
        const SELF_DRIVE_EVERY: u64 = 4096;
        let mut spins: u64 = 0;
        let mut warned = false;
        // 救援态**惰性**进入：ready 立刻为真的常见情形一次原子写都不做。
        let mut rescue: Option<crate::processor::processor::SyncSpinRescueGuard> = None;
        while !self.ready.load(Ordering::Acquire) {
            // 关中断自旋时本核收不到 IPI，必须主动排空 TLB 邮箱，
            // 否则远端 shootdown 会永远等不到本核 ACK（真实活性洞）。
            #[cfg(feature = "smp")]
            crate::smp::ipi::poll_tlb_mailbox(
                crate::smp::ipi::tlb_drain_origin::PAGE_WAIT,
                spins as usize,
            );
            core::hint::spin_loop();
            spins = spins.wrapping_add(1);
            if spins % SELF_DRIVE_EVERY == 0 {
                // 必须**先**置救援标志再推引擎：推进过程中就会 `finish()` 掉已完成的
                // 请求并唤醒 leader，标志晚一步置，这次唤醒就又落回本核了。
                if rescue.is_none() {
                    rescue = Some(crate::processor::processor::SyncSpinRescueGuard::enter());
                }
                crate::drivers::block::drive_block_engines_once();
            }
            if !warned && spins >= WARN_AFTER {
                warned = true;
                log::error!(
                    "[page] wait_ready 自旋超过 {} 轮仍未就绪 —— leader 疑似挂死，本核正在空烧",
                    WARN_AFTER
                );
            }
            // [自我监测·2026-07-26] 警告之后不许无限烧下去:再翻两番(约 4×WARN,~80s)
            //   还没就绪 = leader 必然已死,本核在这儿烧到天荒地老也等不来。
            //   按「报错优先于兜底」当场炸出第一现场,别让它演变成又一个"静默 41 分钟"。
            if spins >= WARN_AFTER << 2 {
                panic!(
                    "[page] wait_ready 楔死:自旋 {} 轮(约80s) leader 仍未 set_ready。\
                     blk submit={} finish={} —— 填充者挂死,第一现场",
                    spins,
                    crate::diag::wide::BLK_SUBMIT.load(Ordering::Relaxed),
                    crate::diag::wide::BLK_FINISH.load(Ordering::Relaxed),
                );
            }
        }
        drop(rescue);
        !self.fill_failed.load(Ordering::Acquire)
    }
    /// 异步等待初次填充完成。两次 ready 检查夹住 waiter 登记，
    /// 与 set_ready 的同锁发布配对；重复 poll 用 will_wake 去重，防止
    /// 虚假唤醒把同一任务无界追加到列表。
    pub async fn wait_ready_async(&self) -> bool {
        core::future::poll_fn(|cx| {
            if self.ready.load(Ordering::Acquire) {
                return Poll::Ready(!self.fill_failed.load(Ordering::Acquire));
            }
            #[cfg(feature = "diag")]
            crate::diag::wide::PLACEHOLDER_WAITERS.store(1, Ordering::Relaxed);
            let mut waiters = self.ready_waiters.lock();
            if self.ready.load(Ordering::Acquire) {
                return Poll::Ready(!self.fill_failed.load(Ordering::Acquire));
            }
            if !waiters.iter().any(|waiter| waiter.will_wake(cx.waker())) {
                waiters.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }
    /// 查询本页是否已就绪。
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
    /// 以只读切片形式返回该页所指向的原始数据
    pub fn get_slice<T>(&self) -> &[T] {
        self.frame.range_ppn.get_slice::<T>()
    }
    /// 返回该页对应的物理页号
    pub fn ppn(&self) -> PhysPageNum {
        self.frame.range_ppn.start
    }
    /// 返回该页持有的物理页帧
    pub fn frame(&self) -> StrongArc<FrameTracker> {
        self.frame.clone()
    }
    /// ★[DRY] 将页内偏移与外部缓冲长度收敛成本次可搬运字节数：先校验 offset 落在页内，
    /// 再按「页尾剩余空间」与「缓冲长度」取下界。write_at / read_at 共享这段越界裁剪逻辑，
    /// 抽出后两处搬运点只需各自完成方向相反的 copy，杜绝裁剪表达式重复书写带来的漂移风险。
    fn clamp_span(offset: usize, buf_len: usize) -> usize {
        assert!(offset < PAGE_SIZE);
        cmp::min(PAGE_SIZE - offset, buf_len)
    }
    /// 在页内指定偏移处写入数据。
    /// 仅当用户尝试写已缓存页时才会触发本方法，
    /// 因此页会被置脏，等待 Inode 主动回刷——
    /// 因为页自身并不掌握所属 inode 的任何信息。
    pub fn write_at(&self, offset: usize, buf: &[u8]) -> usize {
        let n = Self::clamp_span(offset, buf.len());
        // SMP 写者先独占序列；读者仍用前后两次 Acquire 校验。
        #[cfg(feature = "smp")]
        let seq = self.begin_data_write();
        self.frame.range_ppn.get_slice_mut::<u8>()[offset..offset + n].copy_from_slice(&buf[..n]);
        #[cfg(feature = "smp")]
        self.end_data_write(seq);
        n
    }
    /// Zero the suffix of a cached page.  Truncate uses this so a later file
    /// extension cannot reveal bytes that used to lie beyond the shortened
    /// EOF.  Publish the write through the same data sequence as write_at.
    pub fn zero_from(&self, offset: usize) {
        assert!(offset <= PAGE_SIZE);
        if offset == PAGE_SIZE {
            return;
        }
        #[cfg(feature = "smp")]
        let seq = self.begin_data_write();
        self.frame.range_ppn.get_slice_mut::<u8>()[offset..].fill(0);
        #[cfg(feature = "smp")]
        self.end_data_write(seq);
        self.set_dirty();
    }
    /// Zero an arbitrary byte interval inside this page.  Hole punching and
    /// ZERO_RANGE use this instead of replacing the frame, so existing
    /// MAP_SHARED PTEs observe the modification immediately.
    pub fn zero_range(&self, start: usize, end: usize) {
        assert!(start <= end && end <= PAGE_SIZE);
        if start == end {
            return;
        }
        #[cfg(feature = "smp")]
        let seq = self.begin_data_write();
        self.frame.range_ppn.get_slice_mut::<u8>()[start..end].fill(0);
        #[cfg(feature = "smp")]
        self.end_data_write(seq);
        self.set_dirty();
    }

    /// Zero a range whose backing-store transaction has already made the same
    /// bytes durable.  The caller must exclude mapped and buffered writers;
    /// unlike `zero_range`, this publishes a clean cache image and therefore
    /// cannot later allocate a freshly punched hole during writeback.
    pub fn zero_range_clean(&self, start: usize, end: usize) {
        assert!(start <= end && end <= PAGE_SIZE);
        if start == end {
            return;
        }
        #[cfg(feature = "smp")]
        let seq = self.begin_data_write();
        self.frame.range_ppn.get_slice_mut::<u8>()[start..end].fill(0);
        #[cfg(feature = "smp")]
        self.end_data_write(seq);
        self.dirty_generation.fetch_add(1, Ordering::AcqRel);
        self.set_clean();
    }
    /// 从页内指定偏移处读出数据
    pub fn read_at(&self, offset: usize, buf: &mut [u8]) -> usize {
        let n = Self::clamp_span(offset, buf.len());
        // ★[fs 竞态根治] SMP:seqlock 读——等偶数序(无写进行)、读前后序号一致(读期间无写),Acquire 与
        //   写端 Release 配对,消除"读到旧零帧/半写帧"。非 smp 逐字保持原 memcpy(单核无并发)。
        #[cfg(feature = "smp")]
        {
            loop {
                let s1 = self.data_seq.load(Ordering::Acquire);
                if s1 & 1 != 0 {
                    core::hint::spin_loop();
                    continue;
                }
                buf[..n]
                    .copy_from_slice(&self.frame.range_ppn.get_slice::<u8>()[offset..offset + n]);
                // ★[seqlock 读屏障·LA弱序] 数据拷贝(prior load)必须先于第二次 data_seq 校验完成——否则
                //   弱内存序下拷贝可被重排到校验之后,校验通过却读到撕裂/旧数据。Acquire fence 排定顺序。
                core::sync::atomic::fence(Ordering::Acquire);
                if self.data_seq.load(Ordering::Acquire) == s1 {
                    break;
                }
                core::hint::spin_loop();
            }
            return n;
        }
        #[cfg(not(feature = "smp"))]
        {
            buf[..n].copy_from_slice(&self.frame.range_ppn.get_slice::<u8>()[offset..offset + n]);
            n
        }
    }

    /// 从给定 Inode 的指定偏移处读取数据填入本页。
    /// 偏移要求按页对齐，将 inode 数据载入到该页中。
    pub fn read_from(&mut self, inode: Arc<dyn Inode>, offset: usize) -> usize {
        assert!(offset % PAGE_SIZE == 0);
        inode
            .read_at(offset, self.frame.range_ppn.get_slice_mut::<u8>())
            .expect("inode read failed")
    }
    /// 把本页内容回写到给定 Inode 的指定偏移处。
    /// 偏移要求按页对齐，且只有脏页才应执行回写。
    pub fn write_back(&self, inode: Arc<dyn Inode>, offset: usize) -> usize {
        assert!(offset % PAGE_SIZE == 0);
        assert!(self.is_dirty() == true);
        // EOF 无需在此处理，write_at 会负责
        #[cfg(feature = "diag")]
        {
            crate::diag::record4(
                crate::diag::EvKind::FsWriteback,
                self as *const Self as usize as u64,
                self.frame.range_ppn.start.0 as u64,
                offset as u64,
                0,
            );
        }
        let written = inode
            .write_at(offset, self.frame.range_ppn.get_slice::<u8>())
            .expect("inode write failed");
        written
    }
    /// 把该页标记为脏
    pub fn set_dirty(&self) {
        self.dirty_generation.fetch_add(1, Ordering::AcqRel);
        #[cfg(any(feature = "diag", feature = "perfdiag"))]
        if !self.is_dirty.swap(true, Ordering::AcqRel) {
            #[cfg(feature = "diag")]
            crate::diag::record4(
                crate::diag::EvKind::FsPageDirty,
                self as *const Self as usize as u64,
                self.frame.range_ppn.start.0 as u64,
                0,
                0,
            );
        }
        #[cfg(not(any(feature = "diag", feature = "perfdiag")))]
        self.is_dirty.store(true, Ordering::Release);
    }
    /// 把该页标记为干净
    pub fn set_clean(&self) {
        self.is_dirty.store(false, Ordering::Release);
    }
    /// 仅当回写期间没有新写入时转为 clean。两次世代校验闭合
    /// “检查后并发 set_dirty，随后被 store(false) 覆盖”的窗口。
    pub fn set_clean_if_generation(&self, generation: usize) -> bool {
        if self.dirty_generation.load(Ordering::Acquire) != generation {
            return false;
        }
        self.is_dirty.store(false, Ordering::Release);
        if self.dirty_generation.load(Ordering::Acquire) != generation {
            self.is_dirty.store(true, Ordering::Release);
            return false;
        }
        true
    }
    pub fn dirty_generation(&self) -> usize {
        self.dirty_generation.load(Ordering::Acquire)
    }
    /// 查询该页是否为脏
    pub fn is_dirty(&self) -> bool {
        self.is_dirty.load(Ordering::Acquire)
    }
}

/// ★ P1：页缓存帧释放时把账还给所属 cgroup（与 Page::new 的 charge 配对）。
/// Drop body 只做纯原子 uncharge（cgroup.uncharge_mem 是无锁 CAS），绝不触发回收/取任何锁——
/// 因为 Page::Drop 可能发生在任意持锁点(reclaim 逐出后锁外、mmap 进程退出 unmap 等),
/// 若在此触发 shrink 取 caches 锁会与 L2 逆序 ABBA。owner=None(超限未计)时为 no-op。仅 SMP。
#[cfg(feature = "smp")]
impl Drop for Page {
    fn drop(&mut self) {
        if let Some(w) = &self.owner {
            if let Some(c) = w.upgrade() {
                c.uncharge_mem(1);
            }
        }
    }
}
