// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/pagetable/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
use crate::addr::{PhysAddr, PhysPageNum, VirtAddr, VirtPageNum};
use crate::allocator::FrameAllocatorHal;

use bitflags::bitflags;

bitflags! {
    pub struct MapPerm: u8 {
        /// Readable
        const R = 1 << 0;
        /// Writable
        const W = 1 << 1;
        /// Executable
        const X = 1 << 2;
        /// User-mode accessible
        const U = 1 << 3;
    }
}

pub trait PageTableEntryHal {
    fn new(ppn: PhysPageNum, map_flags: MapPerm) -> Self;

    fn flags(&self) -> MapPerm;

    fn set_flags(&mut self, map_flags: MapPerm);

    fn ppn(&self) -> PhysPageNum;

    fn set_ppn(&mut self, ppn: PhysPageNum);

    fn is_valid(&self) -> bool;

    fn set_valid(&mut self, val: bool);

    fn is_user(&self) -> bool {
        self.flags().contains(MapPerm::U)
    }

    fn set_user(&mut self, val: bool) {
        if val {
            self.set_flags(self.flags() | MapPerm::U);
        } else {
            self.set_flags(self.flags() & !MapPerm::U);
        }
    }

    fn is_readable(&self) -> bool {
        self.flags().contains(MapPerm::R)
    }

    fn set_readable(&mut self, val: bool) {
        if val {
            self.set_flags(self.flags() | MapPerm::R);
        } else {
            self.set_flags(self.flags() & !MapPerm::R);
        }
    }

    fn is_writable(&self) -> bool {
        self.flags().contains(MapPerm::W)
    }

    fn set_writable(&mut self, val: bool) {
        if val {
            self.set_flags(self.flags() | MapPerm::W);
        } else {
            self.set_flags(self.flags() & !MapPerm::W);
        }
    }

    fn is_executable(&self) -> bool {
        self.flags().contains(MapPerm::X)
    }

    fn set_executable(&mut self, val: bool) {
        if val {
            self.set_flags(self.flags() | MapPerm::X);
        } else {
            self.set_flags(self.flags() & !MapPerm::X);
        }
    }

    fn is_cow(&self) -> bool;

    fn set_cow(&mut self, val: bool);

    fn is_dirty(&self) -> bool;

    fn set_dirty(&mut self, val: bool);

    fn is_leaf(&self) -> bool;
}

pub trait PageTableHal<PTE: PageTableEntryHal, A: FrameAllocatorHal> {
    fn from_token(token: usize, alloc: A) -> Self;
    fn get_token(&self) -> usize;
    fn translate_va(&self, va: VirtAddr) -> Option<PhysAddr>;
    fn translate_vpn(&self, vpn: VirtPageNum) -> Option<PhysPageNum>;
    fn new_in(asid: usize, alloc: A) -> Self;
    fn find_pte(&self, vpn: VirtPageNum) -> Option<(&mut PTE, usize)>;
    /// 只读页表查询。与历史 `find_pte` 不同，返回 PTE 的值拷贝，
    /// 不从 `&self` 制造 `&mut PTE`。这是地址空间读锁快路允许
    /// 同 mm 多线程并行查询的必要别名边界。
    fn find_pte_copy(&self, vpn: VirtPageNum) -> Option<(PTE, usize)>
    where
        PTE: Copy;
    fn map(
        &mut self,
        vpn: VirtPageNum,
        ppn: PhysPageNum,
        perm: MapPerm,
        level: PageLevel,
    ) -> Result<&mut PTE, ()>;
    fn unmap(&mut self, vpn: VirtPageNum) -> Result<PTE, ()>;
    // [2026-07-26 顺手清理·死代码] clear(): 全库零调用者。它只保留根、把中间级页表帧
    //   【直接 drop 还帧】——绕过 take_frames 建立的 defer/击落协议;排查 UAF 时还被
    //   当成嫌疑路径烧掉一轮推理。连同两个架构的实现一并删除。
    /// 取走【全部】页表帧（根 + 所有中间级 PD/PT 结构帧），交给 OS 在同步 TLB shootdown
    /// 全部 ACK 后统一释放。根因：若中间级帧随 `PageTable` 直接析构，远端 page-walk cache
    /// 仍可能引用已被复用的帧，产生非确定性取指或读取损坏。取走后本 Vec 为空，析构不会越过
    /// “先击落、后复用”的硬件边界。
    fn take_frames(&mut self) -> alloc::vec::Vec<crate::common::FrameTracker<A>>;
    unsafe fn enable_high(&self);
    unsafe fn enable_low(&self);
    fn enabled(&self) -> bool;
}

#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused)]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;

#[cfg(target_arch = "loongarch64")]
#[allow(unused)]
pub use loongarch64::*;
