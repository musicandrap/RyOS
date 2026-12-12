// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/pagetable/riscv64.rs —— 原样保留 / 仅微调,特此声明并致谢。
use core::{arch::asm, ops::Range};

use alloc::vec::Vec;
use bitflags::bitflags;
use riscv::register;

use crate::{
    addr::{
        PhysAddr, PhysAddrHal, PhysPageNum, PhysPageNumHal, RangePPNHal, VirtAddrHal, VirtPageNum,
        VirtPageNumHal,
    },
    allocator::{DynamicFrameAllocator, FrameAllocatorHal, FrameAllocatorTrackerExt},
    common::FrameTracker,
    constant::{Constant, ConstantsHal},
};

use super::{MapPerm, PageTableEntryHal, PageTableHal};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageLevel {
    Huge = 0,
    Big = 1,
    Small = 2,
}

impl PageLevel {
    pub const fn page_count(self) -> usize {
        match self {
            PageLevel::Huge => 512 * 512,
            PageLevel::Big => 512,
            PageLevel::Small => 1,
        }
    }

    pub const fn lower(self) -> Self {
        match self {
            PageLevel::Huge => PageLevel::Big,
            PageLevel::Big => PageLevel::Small,
            PageLevel::Small => PageLevel::Small,
        }
    }

    pub const fn higher(self) -> Self {
        match self {
            PageLevel::Huge => PageLevel::Huge,
            PageLevel::Big => PageLevel::Huge,
            PageLevel::Small => PageLevel::Big,
        }
    }

    pub const fn lowest(self) -> bool {
        match self {
            PageLevel::Small => true,
            _ => false,
        }
    }

    pub const fn highest(self) -> bool {
        match self {
            PageLevel::Huge => true,
            _ => false,
        }
    }

    pub const fn from_count(count: usize) -> Option<Self> {
        match count {
            0x1 => Some(Self::Small),
            0x200 => Some(Self::Big),
            0x40000 => Some(Self::Huge),
            _ => None,
        }
    }
}

impl From<usize> for PageLevel {
    fn from(value: usize) -> Self {
        match value {
            0 => Self::Huge,
            1 => Self::Big,
            2 => Self::Small,
            _ => panic!("unsupport Page Level"),
        }
    }
}

#[allow(missing_docs)]
pub struct VpnPageRangeIter {
    pub range_vpn: Range<VirtPageNum>,
}

#[allow(missing_docs)]
impl VpnPageRangeIter {
    pub fn new(range_vpn: Range<VirtPageNum>) -> Self {
        Self { range_vpn }
    }
}

impl Iterator for VpnPageRangeIter {
    type Item = (VirtPageNum, PageLevel);

    fn next(&mut self) -> Option<Self::Item> {
        if self.range_vpn.is_empty() {
            None
        } else {
            let ret = (self.range_vpn.start, PageLevel::Small);
            self.range_vpn.start += PageLevel::Small.page_count();
            Some(ret)
        }
    }
}

bitflags! {
    /// page table entry flags
    pub(crate) struct PTEFlags: u16 {
        /// Valid
        const V = 1 << 0;
        /// Readable
        const R = 1 << 1;
        /// Writable
        const W = 1 << 2;
        /// Executable
        const X = 1 << 3;
        /// User-mode accessible
        const U = 1 << 4;
        ///
        const G = 1 << 5;
        /// Accessed
        const A = 1 << 6;
        /// Dirty
        const D = 1 << 7;
        /// Copy On Write
        const C = 1 << 8;
    }
}

#[derive(Copy, Clone)]
#[repr(C)]
#[allow(missing_docs)]
/// page table entry structure
pub struct PageTableEntry {
    pub bits: usize,
}

#[allow(missing_docs)]
impl PageTableEntry {
    #[allow(unused)]
    const RESERVE_MASK: usize = 0xFFC0_0000_0000_0000;
    const PPN_MASK: usize = 0x003F_FFFF_FFFF_FC00;
    const PTE_FLAGS_MASK: usize = 0x0000_0000_0000_03FF;
    const FLAGS_MASK: usize =
        { PTEFlags::U.bits | PTEFlags::R.bits | PTEFlags::W.bits | PTEFlags::X.bits } as usize;

    pub(crate) fn pteflags(&self) -> PTEFlags {
        PTEFlags::from_bits((self.bits & Self::PTE_FLAGS_MASK) as u16).unwrap()
    }
}

impl From<MapPerm> for PTEFlags {
    fn from(value: MapPerm) -> Self {
        let mut ret = Self::empty();
        if value.contains(MapPerm::U) {
            ret.insert(PTEFlags::U);
        }
        if value.contains(MapPerm::R) || value.contains(MapPerm::W) {
            ret.insert(PTEFlags::R);
        }
        if value.contains(MapPerm::W) {
            ret.insert(PTEFlags::W);
        }
        if value.contains(MapPerm::X) {
            ret.insert(PTEFlags::X);
        }
        ret
    }
}

impl PageTableEntryHal for PageTableEntry {
    fn new(ppn: PhysPageNum, map_flags: super::MapPerm) -> Self {
        let pte: PTEFlags = map_flags.into();
        Self {
            bits: (ppn.0 << 10) | pte.bits as usize,
        }
    }

    fn flags(&self) -> super::MapPerm {
        let pte = self.pteflags();
        let mut ret = MapPerm::empty();
        if pte.contains(PTEFlags::U) {
            ret.insert(MapPerm::U);
        }
        if pte.contains(PTEFlags::R) {
            ret.insert(MapPerm::R);
        }
        if pte.contains(PTEFlags::W) {
            ret.insert(MapPerm::W);
        }
        if pte.contains(PTEFlags::X) {
            ret.insert(MapPerm::X);
        }
        ret
    }

    fn set_flags(&mut self, map_flags: MapPerm) {
        let pte: PTEFlags = map_flags.into();
        self.bits &= !Self::FLAGS_MASK;
        self.bits |= pte.bits as usize & Self::FLAGS_MASK;
    }

    fn ppn(&self) -> PhysPageNum {
        PhysPageNum((self.bits >> 10) & ((1usize << Constant::PPN_WIDTH) - 1))
    }

    fn set_ppn(&mut self, ppn: PhysPageNum) {
        self.bits &= !Self::PPN_MASK;
        self.bits |= (ppn.0 << 10) & Self::PPN_MASK;
    }

    fn is_leaf(&self) -> bool {
        self.pteflags().contains(PTEFlags::V)
            && (self.pteflags().contains(PTEFlags::R)
                || self.pteflags().contains(PTEFlags::W)
                || self.pteflags().contains(PTEFlags::X))
    }

    fn is_dirty(&self) -> bool {
        self.pteflags().contains(PTEFlags::D)
    }

    fn set_dirty(&mut self, val: bool) {
        if val {
            self.bits |= PTEFlags::D.bits as usize;
        } else {
            self.bits &= !(PTEFlags::D.bits as usize);
        }
    }

    fn is_valid(&self) -> bool {
        self.pteflags().contains(PTEFlags::V)
    }

    fn set_valid(&mut self, val: bool) {
        if val {
            self.bits |= PTEFlags::V.bits as usize
        } else {
            self.bits &= !(PTEFlags::V.bits as usize)
        }
    }

    fn is_cow(&self) -> bool {
        self.pteflags().contains(PTEFlags::C)
    }

    fn set_cow(&mut self, val: bool) {
        if val {
            self.bits |= PTEFlags::C.bits as usize
        } else {
            self.bits &= !(PTEFlags::C.bits as usize)
        }
    }
}

/// page table structure
pub struct PageTable<A: FrameAllocatorHal + Clone = DynamicFrameAllocator> {
    /// root ppn
    pub root_ppn: PhysPageNum,
    frames: Vec<FrameTracker<A>>,
    alloc: A,
}

impl<A: FrameAllocatorHal + Clone> PageTable<A> {
    /// 可失败版的 [`PageTableHal::new_in`]:分配页表根帧失败(物理帧耗尽)时返回 `None`
    /// 而不是 panic。
    ///
    /// `new_in` 保留给内核地址空间初始化(那里拿不到帧本就是致命的、也发生在 boot 期);
    /// 一切【用户】地址空间的创建(fork / execve / 僵尸退出置空)必须走本函数,否则
    /// 一枚根页表帧分配不出就会让整机替一个用户进程 panic 关机 —— 官方测例已实证同类崩法。
    pub fn try_new_in(_asid: usize, alloc: A) -> Option<Self> {
        let frame = alloc.alloc_tracker(1)?;
        frame.range_ppn.get_slice_mut::<u8>().fill(0);
        Some(Self {
            root_ppn: frame.range_ppn.start,
            frames: alloc::vec![frame],
            alloc,
        })
    }

    /// 走到 `vpn` 所属【叶级】页表并返回该表首项裸指针,按需创建中间级页表;帧耗尽返回 `None`。
    ///
    /// # 为什么需要它
    ///
    /// 一张叶级页表覆盖 512 个连续 vpn。逐页调用 [`PageTableHal::map`] 会为**每一页**从页表根
    /// 重走三级。QEMU 探针实测(77 crate 采样):页表走查相关符号
    /// (`VirtPageNum::indexes` / `PageTableEntry::is_valid` / `is_leaf` / `PageTable::map` /
    /// `PageTableEntry::new`)合计占内核指令 **6.1%**;`clone` 高达 **790 万指令/次**
    /// (Linux 约 8 万)的主因,正是 fork 要为父进程每个常驻页在子页表里各走一遍。
    /// 缓存"当前叶表"后,连续 512 页里只有第一页需要走三级。
    ///
    /// # Safety
    ///
    /// 返回裸指针指向该叶表第 0 项,其后连续 512 项可写。调用方必须保证:
    /// * 只用于 `vpn.indexes()` 前缀相同(即同一张叶表)的 vpn;
    /// * 使用期间不通过其它路径改动本页表 —— 否则中间级可能被重建,指针悬空。
    pub fn leaf_table_ptr(&mut self, vpn: VirtPageNum) -> Option<*mut PageTableEntry> {
        // 与 find_pte_create 的 break 条件同源:它在 `PageLevel::from(i) == level` 处停,
        // 故小页叶项在 idxs[PageLevel::Small as usize]。
        let idx = vpn.indexes()[PageLevel::Small as usize];
        let pte = self.find_pte_create(vpn, PageLevel::Small)?;
        Some((pte as *mut PageTableEntry).wrapping_sub(idx))
    }

    fn find_pte_create(
        &mut self,
        vpn: VirtPageNum,
        level: PageLevel,
    ) -> Option<&mut PageTableEntry> {
        let idxs = vpn.indexes();
        let mut ppn = self.root_ppn;
        let mut result: Option<&mut PageTableEntry> = None;
        for (i, &idx) in idxs.iter().enumerate() {
            let pte = &mut ppn.start_addr().get_mut::<[PageTableEntry; 512]>()[idx];
            if PageLevel::from(i) == level {
                result = Some(pte);
                break;
            }
            // A valid leaf at an intermediate level is a huge mapping, not a
            // pointer to another page-table page.  Descending through its PPN
            // would interpret mapped data as page-table memory.
            if pte.is_valid() && pte.is_leaf() {
                return None;
            }
            if !pte.is_valid() {
                // ★[OOM 不陪葬] 帧耗尽时【绝不 unwrap】。旧代码在此 panic，官方测例实测:
                //   phase-1 编到 233/446 物理帧耗尽 → OOM 杀 rustc → 给它投递信号要写用户栈 →
                //   触发缺页 → map_zero_page → 本函数分配中间页表帧失败 → unwrap → 全内核 panic
                //   关机(failure=true),整盘陪一个用户进程葬。返回 None 让上层按缺页失败处理即可。
                //   本函数签名本就是 Option,调用方 `map()` 已有 None 分支。
                let Some(frame) = self.alloc.alloc(1) else {
                    return None;
                };
                frame.get_slice_mut::<u8>().fill(0);
                // ★[页表发布屏障·RV 现也 8核/RVWMO 弱序] 清零新中间页表帧【必须】先于目录项发布全局可见,
                //   否则别核硬件走表器可能先看到目录指针、后看到清零内容 → 走进未清零垃圾帧 → 纯读损坏/SIGSEGV。
                //   建完整有效条目→Release 屏障→一次写入(避免半成品条目被别核走表器观测)。与 LA 同源。
                let mut e = PageTableEntry::new(frame.start, MapPerm::empty());
                e.set_valid(true);
                core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
                *pte = e;
                self.frames
                    .push(FrameTracker::new_in(frame, self.alloc.clone()));
            }
            ppn = pte.ppn();
        }
        result
    }
}

impl<A: FrameAllocatorHal + Clone> PageTableHal<PageTableEntry, A> for PageTable<A> {
    fn from_token(token: usize, alloc: A) -> Self {
        Self {
            root_ppn: PhysPageNum(token & ((1 << Constant::PPN_WIDTH) - 1)),
            frames: Vec::new(),
            alloc,
        }
    }

    fn get_token(&self) -> usize {
        (8usize << 60) | self.root_ppn.0
    }

    /// 分配页表根帧;**帧耗尽时 panic**。
    ///
    /// 仅供【内核地址空间】初始化使用(boot 期、拿不到帧本就无法继续)。所有【用户】
    /// 地址空间的创建必须走 [`PageTable::try_new_in`] —— 否则一枚根页表帧分配不出,
    /// 就会让整机替一个用户进程 panic 关机。
    fn new_in(_: usize, alloc: A) -> Self {
        let frame = alloc.alloc_tracker(1).unwrap();
        frame.range_ppn.get_slice_mut::<u8>().fill(0);
        Self {
            root_ppn: frame.range_ppn.start,
            frames: alloc::vec![frame],
            alloc,
        }
    }

    fn find_pte(&self, vpn: crate::addr::VirtPageNum) -> Option<(&mut PageTableEntry, usize)> {
        let idxs = vpn.indexes();
        let mut ppn = self.root_ppn;
        for (i, idx) in idxs.iter().enumerate() {
            let pte = &mut ppn.start_addr().get_mut::<[PageTableEntry; 512]>()[*idx];
            if !pte.is_valid() {
                return None;
            }
            if pte.is_leaf() || i == 2 {
                return Some((pte, i));
            }
            ppn = pte.ppn();
        }
        None
    }

    fn find_pte_copy(&self, vpn: crate::addr::VirtPageNum) -> Option<(PageTableEntry, usize)> {
        let idxs = vpn.indexes();
        let mut ppn = self.root_ppn;
        for (i, idx) in idxs.iter().enumerate() {
            let pte = ppn.start_addr().get_ref::<[PageTableEntry; 512]>()[*idx];
            if !pte.is_valid() {
                return None;
            }
            if pte.is_leaf() || i == 2 {
                return Some((pte, i));
            }
            ppn = pte.ppn();
        }
        None
    }

    fn map(
        &mut self,
        vpn: VirtPageNum,
        ppn: PhysPageNum,
        perm: super::MapPerm,
        level: PageLevel,
    ) -> Result<&mut PageTableEntry, ()> {
        if let Some(pte) = self.find_pte_create(vpn, level) {
            // Mapping is install-if-vacant.  Silently overwriting a live leaf
            // loses the old frame/accounting and invalidates callers' race
            // handling; every caller already treats Err as "mapped".
            if pte.is_valid() {
                return Err(());
            }
            // ★[页表发布屏障] 先本地组装完整叶子 PTE(ppn+perm+valid),Release 屏障后一次写入,
            //   避免别核走表器看到半成品条目(valid 已置但 ppn 未全)→ 映射错页/纯读损坏。与 LA 同源。
            let mut e = PageTableEntry::new(ppn, perm);
            e.set_valid(true);
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            *pte = e;
            Ok(pte)
        } else {
            log::warn!("vpn {} has been mapped", vpn.0);
            Err(())
        }
    }

    fn unmap(&mut self, vpn: VirtPageNum) -> Result<PageTableEntry, ()> {
        match self.find_pte(vpn) {
            Some((pte, _)) => {
                let ret = *pte;
                pte.bits = 0;
                Ok(ret)
            }
            None => {
                log::warn!("vpn {} is not mapped", vpn.0);
                Err(())
            }
        }
    }

    unsafe fn enable_high(&self) {
        asm!("csrw satp, {}", in(reg)(self.get_token()), options(nostack));
    }

    unsafe fn enable_low(&self) {
        asm!("csrw satp, {}", in(reg)(self.get_token()), options(nostack));
    }

    fn translate_va(&self, va: crate::addr::VirtAddr) -> Option<crate::addr::PhysAddr> {
        let (pte, level) = self.find_pte(va.floor())?;
        if !pte.is_valid() {
            return None;
        }
        let ppn = pte.ppn();
        let level = PageLevel::from(level);
        let offset = va.0 % (level.page_count() * Constant::PAGE_SIZE);
        Some(PhysAddr(ppn.start_addr().0 + offset))
    }

    fn translate_vpn(&self, vpn: VirtPageNum) -> Option<crate::addr::PhysPageNum> {
        let (pte, level) = self.find_pte(vpn)?;
        if !pte.is_valid() {
            return None;
        }
        let ppn = pte.ppn();
        let level = PageLevel::from(level);
        let offset = vpn.0 % level.page_count();
        Some(PhysPageNum(ppn.0 + offset))
    }

    fn take_frames(&mut self) -> alloc::vec::Vec<crate::common::FrameTracker<A>> {
        // 交给 OS 在同步 TLB ACK 后释放；取走后析构不再越过击落协议直接还帧。
        core::mem::take(&mut self.frames)
    }

    fn enabled(&self) -> bool {
        // get_token 不含 ASID，而 SMP 用户 satp 会把 ASID 放在 [59:44]。
        // 比较活动根时屏蔽该字段，否则所有 ASID!=0 的页表都会被误判为未启用。
        const SATP_ASID_MASK: usize = 0xffffusize << 44;
        self.get_token() == (register::satp::read().bits() & !SATP_ASID_MASK)
    }
}
