use core::ops::Range;

use crate::mm::KVMSPACE;
use alloc::sync::Arc;
use alloc::vec::Vec;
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
    println,
};
use range_map::RangeMap;
use spin::Once;

use crate::{
    fs::vfs::File,
    mm::{allocator::FrameAllocator, vm::KernVmAreaType, PageTable},
};

use super::super::{KernVmArea, KernVmSpaceHal, MemAccessKind, UserAddrSpace, UserAddrSpaceOps};

/// 内核地址空间
pub struct KernVmSpace {
    page_table: PageTable,
    areas: RangeMap<VirtPageNum, KernVmArea>,
}

impl KernVmSpace {
    /// 预先为内核虚拟映射区分配二级页表，从而省去后续的同步开销
    fn map_vm_area_huge_pages(&mut self) {
        let root_entries = self
            .page_table
            .root_ppn
            .start_addr()
            .get_mut::<[PageTableEntry; Constant::PTES_PER_PAGE]>();

        const HUGE_PAGES: usize = Constant::KERNEL_VM_SIZE / (Constant::PAGE_SIZE * 512 * 512);
        const VM_START: usize = (Constant::KERNEL_VM_BOTTOM & ((1 << Constant::VA_WIDTH) - 1))
            / (Constant::PAGE_SIZE * 512 * 512);
        let frames = FrameAllocator.alloc(HUGE_PAGES).unwrap();
        frames.get_slice_mut::<u8>().fill(0);
        let base_ppn = frames.start;
        for (step, slot) in (VM_START..VM_START + HUGE_PAGES).enumerate() {
            root_entries[slot] = PageTableEntry::new(base_ppn + step, MapPerm::empty());
            root_entries[slot].set_valid(true);
            // ★[借鉴·Chronix] 下 30 行沿用自 Chronix:os/src/mm/vm/kvm/riscv64.rs
        }
    }
}

impl KernVmSpaceHal for KernVmSpace {
    fn enable(&self) {
        unsafe {
            #[cfg(feature = "smp")]
            crate::smp::tlb::set_current_asid(0);
            self.page_table.enable_high();
        }
    }

    fn get_page_table(&self) -> &PageTable {
        &self.page_table
    }

    fn new() -> Self {
        unsafe extern "C" {
            fn stext();
            fn etext();
            fn srodata();
            fn erodata();
            fn sdata();
            fn edata();
            fn sbss_with_stack();
            fn ebss();
            fn ekernel();
        }

        let mut space = Self {
            page_table: PageTable::new_in(0, FrameAllocator),
            areas: RangeMap::new(),
        };

        space.map_vm_area_huge_pages();

        // 一个登记内核区段的小助手：固定 data=None，集中表达 push 流程。
        let mut register = |lo: usize, hi: usize, kind: KernVmAreaType, perm: MapPerm| {
            space.push_area(KernVmArea::new(lo.into()..hi.into(), kind, perm), None);
        };

        // 内核镜像各节：text 可执行、rodata 只读、data/bss 可写(data 段保留原有的重复登记)。
        let rw = MapPerm::R | MapPerm::W;
        register(
            stext as usize,
            etext as usize,
            KernVmAreaType::Data,
            MapPerm::R | MapPerm::X,
        );
        register(
            srodata as usize,
            erodata as usize,
            KernVmAreaType::Data,
            MapPerm::R,
        );
        register(sdata as usize, edata as usize, KernVmAreaType::Data, rw);
        register(sdata as usize, edata as usize, KernVmAreaType::Data, rw);
        register(
            sbss_with_stack as usize,
            ebss as usize,
            KernVmAreaType::Data,
            rw,
        );

        // 内核栈与信号返回蹦床。
        register(
            Constant::KERNEL_STACK_BOTTOM,
            Constant::KERNEL_STACK_TOP,
            KernVmAreaType::KernelStack,
            rw,
        );
        register(
            Constant::SIGRET_TRAMPOLINE_BOTTOM,
            Constant::SIGRET_TRAMPOLINE_TOP,
            KernVmAreaType::SigretTrampoline,
            MapPerm::R | MapPerm::X | MapPerm::U,
        );

        // 直映射的物理内存窗口。★[决赛 -m 8G] 上界按 boot FDT 实测(常量 MEMORY_END 仅作上限)。
        register(
            ekernel as usize,
            crate::mm::mem_end_pa() + Constant::KERNEL_ADDR_SPACE.start,
            KernVmAreaType::PhysMem,
            rw,
        );

        // 逐条登记板级 MMIO 寄存器区间。
        for entry in hal::board::MMIO {
            let base = (*entry).0 + Constant::KERNEL_ADDR_SPACE.start;
            register(base, base + (*entry).1, KernVmAreaType::MemMappedReg, rw);
        }
        space
    }

    fn push_area(&mut self, mut area: KernVmArea, data: Option<&[u8]>) {
        area.map(&mut self.page_table);
        if let Some(payload) = data {
            area.copy_data(&mut self.page_table, payload);
            // ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/mm/vm/kvm/riscv64.rs
        }
        let _ = self.areas.try_insert(area.range_vpn(), area);
    }

    fn translate_vpn(&self, vpn: VirtPageNum) -> Option<PhysPageNum> {
        self.page_table.translate_vpn(vpn)
    }

    fn translate_va(&self, va: VirtAddr) -> Option<PhysAddr> {
        self.page_table.translate_va(va)
    }

    fn mmap(&mut self, file: Arc<dyn File>) -> Result<VirtAddr, ()> {
        // 空文件无从映射。
        let raw_size = file.inode().map_err(|_| ())?.getattr().st_size as usize;
        if raw_size == 0 {
            return Err(());
        }
        // 向上取整到整页，换算成所需页数。
        let aligned_size = (raw_size - 1 + Constant::PAGE_SIZE) & !(Constant::PAGE_SIZE - 1);
        let page_cnt = aligned_size / Constant::PAGE_SIZE;
        // 在内核 VM 窗口中找一段连续空闲虚页。
        let search = VirtAddr::from(Constant::KERNEL_VM_BOTTOM).floor()
            ..VirtAddr::from(Constant::KERNEL_VM_TOP).floor();
        let vpn_range = self.areas.find_free_range(search, page_cnt).ok_or(())?;
        let va_range = vpn_range.start.start_addr()..vpn_range.end.start_addr();
        // 建一个 Mmap 类型的只读区，绑定到该文件；具体页等缺页时按需调入。
        let mut area = KernVmArea::new(va_range.clone(), KernVmAreaType::Mmap, MapPerm::R);
        area.file = Some(file.clone());
        // Mmap areas are lazy and therefore map() cannot leave partial PTEs;
        // unlike push_area(), preserve mmap()'s Result contract if the VMA
        // interval cannot be published.
        area.map(&mut self.page_table);
        self.areas
            .try_insert(area.range_vpn(), area)
            .map_err(|_| ())?;

        Ok(va_range.start)
    }

    fn unmap(&mut self, va: VirtAddr) -> Result<(), ()> {
        let (key, area) = self.areas.get_key_value_mut(va.floor()).ok_or(())?;
        area.unmap(&mut self.page_table);
        self.areas.force_remove_one(key);
        Ok(())
    }

    fn handle_page_fault(&mut self, va: VirtAddr, access_type: MemAccessKind) -> Result<(), ()> {
        let area = self.areas.get_mut(va.floor()).ok_or(())?;
        // 内核地址空间里只有 Mmap 区支持按需调页，其余类型一律视为非法。
        if !matches!(area.vma_type, KernVmAreaType::Mmap) {
            return Err(());
        }
        // 文件页只读：写/执行错误不应在此被满足。
        if access_type.intersects(MemAccessKind::WRITE | MemAccessKind::EXECUTE) {
            return Err(());
        }
        // 由缺页虚地址定位到文件内偏移，取（缓存的）页帧并建立只读小页映射。
        let backing = area.file.clone().ok_or(())?;
        let node = backing.inode().map_err(|_| ())?;
        let page_no = va.floor();
        let file_off = (page_no.0 - area.range_vpn().start.0) * Constant::PAGE_SIZE;
        let cached = node.read_page_at(file_off).ok_or(())?;
        let _ = self
            .page_table
            .map(page_no, cached.ppn(), MapPerm::R, PageLevel::Small);
        area.frames.insert(page_no, cached.frame());
        // 临时内核 mmap 是在当前用户 satp/非零 ASID 下访问的。HAL 的
        // RV 单地址接口把数值 0 放进普通 rs2，只会刷新 ASID0；统一走
        // OS 层入口，按 CURRENT_ASID 清除旧项/负缓存并完成 PTE 可见性。
        crate::smp::tlb::local_flush_current_tlb_addr(page_no.start_addr().0);
        Ok(())
    }
}

/// ★ fork/exec 去 KVMSPACE 全局锁：boot 后内核高半 root PTE[256..512] 恒定——
/// `map_vm_area_huge_pages`(本文件 :22) 在 KernVmSpace::new() 期为整个 KERNEL_VM 区
/// 预分配 root 条目(指向二级页表帧)，PhysMem/MMIO 也在 new() 建好；运行期
/// 的内核映射只填二/三级 PTE(handle_page_fault 走 page_table.map)，永不改 root。
/// 故首次 fork/exec 时把高半 root 快照一次，之后 fork/exec 直接从快照复制，彻底消除每次
/// `KVMSPACE.lock().to_user()` 对全局 SpinNoIrqLock 的争用与关中断时长。
/// 语义与 to_user 严格等价(复制的就是同一批高半 root PTE)。
static KERNEL_ROOT_HIGH: Once<Vec<PageTableEntry>> = Once::new();

/// 不持 KVMSPACE 锁地新建一个继承内核高半映射的用户地址空间，替代 `KVMSPACE.lock().to_user()`。
pub fn user_space_from_kernel_snapshot() -> Option<UserAddrSpace> {
    let snap = KERNEL_ROOT_HIGH.call_once(|| {
        // 首次调用(initproc 创建时, BSP 单线程、boot 已完成)读一次全局内核页表高半 root。
        KVMSPACE
            .lock()
            .get_page_table()
            .root_ppn
            .start_addr()
            .get_mut::<[PageTableEntry; 512]>()[256..]
            .to_vec()
    });
    let user_space = UserAddrSpace::try_new()?;
    user_space
        .get_page_table()
        .root_ppn
        .start_addr()
        .get_mut::<[PageTableEntry; 512]>()[256..]
        .copy_from_slice(snap);
    Some(user_space)
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/mm/vm/kvm/riscv64.rs
}

#[allow(missing_docs, unused)]
impl KernVmArea {
    fn range_vpn(&self) -> Range<VirtPageNum> {
        self.range_va.start.floor()..self.range_va.end.ceil()
    }

    fn copy_data(&mut self, page_table: &PageTable, data: &[u8]) {
        let total = data.len();
        let mut copied: usize = 0;
        for page in self.range_vpn() {
            // 取本页对应的源数据切片（末页可能不足整页）。
            let end = total.min(copied + Constant::PAGE_SIZE);
            let chunk = &data[copied..end];
            // 目标帧必须已建立映射，否则属于内部错误。
            let frame = page_table
                .translate_vpn(page)
                .unwrap_or_else(|| panic!("copy data to unmap frame"));
            let dest =
                &mut frame.start_addr().get_mut::<[u8; Constant::PAGE_SIZE]>()[..chunk.len()];
            dest.copy_from_slice(chunk);
            copied += Constant::PAGE_SIZE;
            if copied >= total {
                break;
            }
        }
    }

    fn split_off(&mut self, p: VirtPageNum) -> Self {
        let tail = Self {
            range_va: p.start_addr()..self.range_va.end,
            frames: self.frames.split_off(&p),
            map_perm: self.map_perm,
            vma_type: self.vma_type,
            file: self.file.clone(),
        };
        self.range_va = self.range_va.start..p.start_addr();
        tail
    }

    fn map_range_to(
        &self,
        page_table: &mut PageTable,
        range_vpn: Range<VirtPageNum>,
        mut start_ppn: PhysPageNum,
    ) {
        VpnPageRangeIter::new(range_vpn).for_each(|(page, level)| {
            let frame = PhysPageNum(start_ppn.0);
            start_ppn += level.page_count();
            let _ = page_table.map(page, frame, self.map_perm, level);
        });
    }

    fn map(&self, page_table: &mut PageTable) {
        unsafe extern "C" {
            fn kernel_stack_bottom();
            fn sigreturn_trampoline();
        }
        let vpn_range = self.range_va.start.floor()..self.range_va.end.ceil();

        // 内核高半的物理直映射：抹掉高半基址即得物理地址，故由虚页号反推物理页号。
        let direct_ppn = PhysPageNum(
            vpn_range.start.0 & !(Constant::KERNEL_ADDR_SPACE.start >> Constant::PAGE_SIZE_BITS),
        );
        // 由链接符号取物理页号（同样先剥离高半基址再右移得到页号）。
        let symbol_ppn = |sym: usize| PhysPageNum((sym & !Constant::KERNEL_ADDR_SPACE.start) >> 12);

        // 前三类是连续区间的恒等/符号映射，归一到一次 map_range_to；
        // VirtMemory 按帧逐页映射；Mmap 留待缺页时按需建立。
        let contiguous_base = match self.vma_type {
            KernVmAreaType::Data | KernVmAreaType::PhysMem | KernVmAreaType::MemMappedReg => {
                Some(direct_ppn)
            }
            KernVmAreaType::SigretTrampoline => Some(symbol_ppn(sigreturn_trampoline as usize)),
            KernVmAreaType::KernelStack => Some(symbol_ppn(kernel_stack_bottom as usize)),
            KernVmAreaType::VirtMemory => {
                for (&page, tracker) in self.frames.iter() {
                    let _ = page_table.map(
                        page,
                        tracker.range_ppn.start,
                        self.map_perm,
                        PageLevel::Small,
                    );
                }
                None
            }
            KernVmAreaType::Mmap => None,
        };
        if let Some(start_ppn) = contiguous_base {
            self.map_range_to(page_table, vpn_range, start_ppn);
        }
    }

    fn unmap(&mut self, page_table: &mut PageTable) {
        // 逐页解除映射，并就地刷新对应 TLB 项。
        self.frames.keys().copied().for_each(|page| {
            let _ = page_table.unmap(page);
            // 内核区解除映射：单页作废，成因确定为 munmap。
            #[cfg(feature = "perfdiag")]
            crate::diag::perf::record_tlb_flush(crate::diag::perf::TlbFlushKind::PageLocal, 1);
            unsafe {
                Instruction::tlb_flush_addr(page.start_addr().0);
            }
        });
    }
}
