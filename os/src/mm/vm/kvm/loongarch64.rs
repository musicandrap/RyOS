use core::ops::Range;

use alloc::{format, sync::Arc};
use hal::{
    addr::{
        PhysAddr, PhysAddrHal, PhysPageNum, PhysPageNumHal, RangePPNHal, VirtAddr, VirtAddrHal,
        VirtPageNum, VirtPageNumHal,
    },
    allocator::FrameAllocatorHal,
    constant::{Constant, ConstantsHal},
    instruction::{Instruction, InstructionHal},
    pagetable::{
        MapPerm, PageLevel, PageTableEntry, PageTableEntryHal, PageTableHal, VpnPageRangeIter,
    },
};
use range_map::RangeMap;

use crate::{
    fs::vfs::File,
    mm::{allocator::FrameAllocator, vm::KernVmAreaType, PageTable},
};

use super::super::{KernVmArea, KernVmSpaceHal, MemAccessKind, UserAddrSpace, UserAddrSpaceOps};

/// LoongArch64 上的内核地址空间：一张高半区页表加上若干被管理的内核区段
pub struct KernVmSpace {
    page_table: PageTable,
    areas: RangeMap<VirtPageNum, KernVmArea>,
}

impl KernVmSpaceHal for KernVmSpace {
    fn enable(&self) {
        // 内核上下文同时替换高、低两张根。只写 PGDH 会让 PGDL 继续指向已经退役的
        // 用户页表；任务随后析构时，该 hart 仍可能通过旧低根访问已回收页表帧。
        unsafe {
            self.page_table.enable_high();
            self.page_table.enable_low();
            Instruction::tlb_flush_all();
        }
        #[cfg(feature = "smp")]
        {
            crate::smp::tlb::set_current_asid(0);
            // enable_low 已把硬件 PGDL 切回 KVM；同步清掉 lazy-root
            // 软件镜像，防止后续把一个已不存在的 parked 用户根误判为可复用。
            crate::smp::tlb::clear_park();
        }
    }

    fn get_page_table(&self) -> &PageTable {
        &self.page_table
    }

    fn new() -> Self {
        // 空页表起步，随后挂入 sigreturn 跳板这一固定区段
        let mut space = Self {
            page_table: PageTable::new_in(0, FrameAllocator),
            areas: RangeMap::new(),
        };

        let trampoline = KernVmArea::new(
            Constant::SIGRET_TRAMPOLINE_BOTTOM.into()..Constant::SIGRET_TRAMPOLINE_TOP.into(),
            KernVmAreaType::SigretTrampoline,
            MapPerm::U | MapPerm::R | MapPerm::X,
        );
        space.push_area(trampoline, None);

        space
    }

    fn push_area(&mut self, area: KernVmArea, _data: Option<&[u8]>) {
        if area.map(&mut self.page_table).is_ok() {
            let _ = self.areas.try_insert(area.range_vpn(), area);
        }
    }

    fn translate_vpn(&self, vpn: VirtPageNum) -> Option<PhysPageNum> {
        // 高半区直映：抹掉内核空间在页号上的高位即得物理页号
        let mask = Constant::KERNEL_ADDR_SPACE.start >> Constant::PAGE_SIZE_BITS;
        Some(PhysPageNum(vpn.0 & !mask))
    }

    fn translate_va(&self, va: VirtAddr) -> Option<PhysAddr> {
        // 同理，抹掉地址上的内核空间高位偏置
        Some(PhysAddr(va.0 & !(Constant::KERNEL_ADDR_SPACE.start)))
    }

    fn mmap(&mut self, file: Arc<dyn File>) -> Result<VirtAddr, ()> {
        // 取文件长度，零长度直接拒绝
        let raw_size = file.inode().map_err(|_| ())?.getattr().st_size as usize;
        if raw_size == 0 {
            return Err(());
        }
        // 向上对齐到整页，换算需要的页数
        let aligned_size = (raw_size - 1 + Constant::PAGE_SIZE) & !(Constant::PAGE_SIZE - 1);
        let page_cnt = aligned_size / Constant::PAGE_SIZE;
        // 在内核 mmap 窗口里找一段足够大的空洞
        // Keep the file-mapping window structurally below the fixed signal
        // trampoline.  KERNEL_VM_TOP is the canonical-address ceiling on LA,
        // so including it makes the allocator depend on noticing the occupied
        // trampoline at the wrapping VPN boundary.
        let search = VirtAddr::from(Constant::KERNEL_VM_BOTTOM).floor()
            ..VirtAddr::from(Constant::SIGRET_TRAMPOLINE_BOTTOM).floor();
        let vpn_range = self.areas.find_free_range(search, page_cnt).ok_or(())?;
        let va_range = vpn_range.start.start_addr()..vpn_range.end.start_addr();
        // 建立只读、按需填充的 Mmap 区段，文件内容惰性加载于缺页时
        let mut area = KernVmArea::new(va_range.clone(), KernVmAreaType::Mmap, MapPerm::R);
        area.file = Some(file.clone());
        // Mmap areas are lazy and therefore map() cannot leave partial PTEs;
        // publish the VMA only if both preparation and interval insertion
        // succeed.  The generic push_area API intentionally has no result and
        // must not be used where mmap() promises failure reporting.
        area.map(&mut self.page_table)?;
        self.areas
            .try_insert(area.range_vpn(), area)
            .map_err(|_| ())?;

        Ok(va_range.start)
    }

    fn unmap(&mut self, va: VirtAddr) -> Result<(), ()> {
        // 定位覆盖该地址的区段，撤销其映射后从区段表中摘除
        let (key, area) = self.areas.get_key_value_mut(va.floor()).ok_or(())?;
        area.unmap(&mut self.page_table);
        self.areas.force_remove_one(key);
        Ok(())
    }

    fn handle_page_fault(&mut self, va: VirtAddr, access_type: MemAccessKind) -> Result<(), ()> {
        let area = self.areas.get_mut(va.floor()).ok_or(())?;
        // 目前仅 Mmap 区段支持缺页按需调入
        if !matches!(area.vma_type, KernVmAreaType::Mmap) {
            return Err(());
        }
        // 该映射只读，写/执行访问视为非法
        if access_type.contains(MemAccessKind::WRITE)
            || access_type.contains(MemAccessKind::EXECUTE)
        {
            return Err(());
        }
        // 由缺页虚址反推文件内偏移，从页缓存取回对应物理页
        let backing = area.file.clone().ok_or(())?;
        let node = backing.inode().map_err(|_| ())?;
        let page_no = va.floor();
        let file_off = (page_no.0 - area.range_vpn().start.0) * Constant::PAGE_SIZE;
        let cached = node.read_page_at(file_off).ok_or(())?;
        // 建立只读映射、登记 frame 并刷新该地址的 TLB
        let _ = self
            .page_table
            .map(page_no, cached.ppn(), MapPerm::R, PageLevel::Small);
        area.frames.insert(page_no, cached.frame());
        crate::smp::tlb::local_flush_current_tlb_addr(page_no.start_addr().0);
        Ok(())
    }
}

/// 与 riscv64 同名入口(替代 `KVMSPACE.lock().to_user()`)。LoongArch 走硬件直接映射窗口(DMW)，
/// 内核高半无需拷贝/快照，等价于直接 new 一个用户地址空间。
pub fn user_space_from_kernel_snapshot() -> Option<UserAddrSpace> {
    UserAddrSpace::try_new()
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/mm/vm/kvm/loongarch64.rs
}

#[allow(missing_docs, unused)]
impl KernVmArea {
    fn range_vpn(&self) -> Range<VirtPageNum> {
        self.range_va.start.floor()..self.range_va.end.ceil()
    }

    /// 以页号 `p` 为界把本区段一分为二，返回 `[p, end)` 部分，自身保留 `[start, p)`
    fn split_off(&mut self, p: VirtPageNum) -> Self {
        let boundary = p.start_addr();
        let tail = Self {
            range_va: boundary..self.range_va.end,
            frames: self.frames.split_off(&p),
            map_perm: self.map_perm,
            vma_type: self.vma_type,
            file: self.file.clone(),
        };
        self.range_va = self.range_va.start..boundary;
        tail
    }

    /// 把一段连续 vpn 顺次映射到自 `start_ppn` 起的连续物理页（按迭代器给出的页级别走大/小页）
    fn map_range_to(
        &self,
        page_table: &mut PageTable,
        range_vpn: Range<VirtPageNum>,
        mut start_ppn: PhysPageNum,
    ) {
        for (page, level) in VpnPageRangeIter::new(range_vpn) {
            let frame = PhysPageNum(start_ppn.0);
            start_ppn += level.page_count();
            let _ = page_table.map(page, frame, self.map_perm, level);
        }
    }

    fn map(&self, page_table: &mut PageTable) -> Result<(), ()> {
        unsafe extern "C" {
            fn sigreturn_trampoline();
        }
        match self.vma_type {
            // 这些区段在 LoongArch 上经直映窗口访问，无需在此页表里建立映射
            KernVmAreaType::Data
            | KernVmAreaType::PhysMem
            | KernVmAreaType::MemMappedReg
            | KernVmAreaType::KernelStack => Err(()),
            // 跳板：物理页号取自链接符号地址，去掉内核高位再右移一页
            KernVmAreaType::SigretTrampoline => {
                let trampoline_ppn = PhysPageNum(
                    (sigreturn_trampoline as usize & !(Constant::KERNEL_ADDR_SPACE.start)) >> 12,
                );
                for (page, frame) in self.range_vpn().zip(trampoline_ppn..trampoline_ppn + 1) {
                    Self::map_one_dirty_valid(page_table, page, frame, self.map_perm);
                }
                Ok(())
            }
            // 由本区段持有的物理帧逐页建立映射
            KernVmAreaType::VirtMemory => {
                for (&page, tracker) in self.frames.iter() {
                    Self::map_one_dirty_valid(
                        page_table,
                        page,
                        tracker.range_ppn.start,
                        self.map_perm,
                    );
                }
                Ok(())
            }
            // Mmap 区段延迟到缺页时再建立映射，这里什么都不做
            KernVmAreaType::Mmap => Ok(()),
        }
    }

    /// 建立一个 4KiB 小页映射，并把 PTE 的 dirty/valid 两位置位
    fn map_one_dirty_valid(
        page_table: &mut PageTable,
        page: VirtPageNum,
        frame: PhysPageNum,
        perm: MapPerm,
    ) {
        let entry = page_table
            .map(page, frame, perm, PageLevel::Small)
            .expect(format!("vpn: {:#x} is mapped", page.0).as_str());
        entry.set_dirty(true);
        entry.set_valid(true);
    }

    fn unmap(&mut self, page_table: &mut PageTable) {
        // 逐页解除映射并击穿对应 TLB 项，最后清空帧记录
        for &page in self.frames.keys() {
            page_table.unmap(page);
            unsafe {
                Instruction::tlb_flush_addr(page.start_addr().0);
            }
        }
        self.frames.clear();
    }
}
