use crate::{
    mm::{
        allocator::{frames_alloc, frames_alloc_clean, frames_dealloc},
        vm::KernVmSpaceHal,
        FrameTracker, KVMSPACE,
    },
    sync::UPSafeCell,
};
use alloc::vec::Vec;
use core::ptr::NonNull;
use hal::{
    addr::{PhysAddr, PhysAddrHal, PhysPageNum, PhysPageNumHal, RangePPNHal, VirtAddr},
    constant::{Constant, ConstantsHal},
};
use lazy_static::*;
use log::info;
use virtio_drivers::BufferDirection;

use super::VirtioHal;

// VirtIO HAL backend for the LoongArch64 target.
//
// The DMA allocation/freeing path mirrors the RISC-V backend, but MMIO access
// differs: LoongArch reaches device registers through its uncached direct-map
// window, so a physical address is OR-ed with the window base before being used
// as a kernel pointer. That window constant is fixed by the hardware mapping.
unsafe impl virtio_drivers::Hal for VirtioHal {
    fn dma_alloc(
        pages: usize,
        _direction: BufferDirection,
    ) -> (virtio_drivers::PhysAddr, NonNull<u8>) {
        info!("dma_alloc");
        // Grab zeroed frames and leak the tracker so the region survives until
        // the device-side `dma_dealloc`.
        let zeroed = frames_alloc_clean(pages).unwrap();
        let base_pa: PhysAddr = zeroed.range_ppn.start.start_addr();
        core::mem::forget(zeroed);
        let raw = base_pa.0;
        (raw, NonNull::new(base_pa.get_mut::<u8>()).unwrap())
    }

    unsafe fn dma_dealloc(
        paddr: virtio_drivers::PhysAddr,
        _vaddr: NonNull<u8>,
        pages: usize,
    ) -> i32 {
        info!("dma_dealloc");
        // Floor to the starting PPN, then return the whole page run.
        let base = PhysAddr::from(paddr).floor();
        frames_dealloc(base..base + pages);
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: virtio_drivers::PhysAddr, _size: usize) -> NonNull<u8> {
        // Map into the uncached direct window; the window base bit is hardware-fixed.
        const DMW_BASE: usize = 0x8000_0000_0000_0000;
        NonNull::new((paddr | DMW_BASE) as *mut u8).unwrap()
    }

    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection) -> virtio_drivers::PhysAddr {
        let payload = buffer.as_ref();
        let len = payload.len();
        // The kernel heap is BSS-backed contiguous RAM in the cached DMW1
        // linear window.  QEMU's virtio devices are DMA-coherent with that
        // memory, and request ownership keeps the allocation alive until the
        // used descriptor is completed.  Non-heap buffers still use the
        // existing bounce path.
        if let Some(pa) = crate::mm::allocator::heap_buffer_phys_addr(payload.as_ptr(), len) {
            return pa;
        }
        // Ceil-divide the byte count into pages.
        let needed = (len - 1 + Constant::PAGE_SIZE) >> Constant::PAGE_SIZE_BITS;
        // ★[fix15·与 RV 对齐] 块 IO 的 DMA 弹跳是"写回脏页换干净帧"的必经之路,裸 unwrap 会在
        //   帧枯竭瞬间断掉整条回收链(RV 侧 218/237 实测)。frames_alloc 已内置直接回收+OOM killer,
        //   此处再兜底重试,彻底无帧才带现场 panic。
        let mut bounce_opt = None;
        for _ in 0..64 {
            if let Some(f) = frames_alloc(needed) {
                bounce_opt = Some(f);
                break;
            }
            core::hint::spin_loop();
        }
        // 与 RV 共用同一套架构无关应急 DMA 池。BuildStorm 链接峰值下，
        // 块回写正是回收脏页并释放通用帧的必经路径；LA 若在这里先因
        // 无帧 panic，回收链就永远无法前进。只有单页 bounce 才可借应急帧，
        // 并由 unshare 精确归还，不混回通用帧池。
        if bounce_opt.is_none() && needed == 1 {
            if let Some(ppn) = crate::mm::allocator::emergency_frame_acquire() {
                let span = ppn..(ppn + 1);
                let slice = span.get_slice_mut::<u8>();
                slice[..Constant::PAGE_SIZE].fill(0);
                if matches!(
                    direction,
                    BufferDirection::DriverToDevice | BufferDirection::Both
                ) {
                    slice[..len].copy_from_slice(payload);
                }
                return ppn.start_addr().0;
            }
        }
        let bounce = bounce_opt.unwrap_or_else(|| {
            panic!(
                "LA DMA bounce alloc failed after reclaim retries: need {} frames, remaining {}",
                needed,
                crate::mm::allocator::remaining_frames(),
            )
        });
        // For outbound (and bidirectional) transfers, prime the bounce buffer.
        if matches!(
            direction,
            BufferDirection::DriverToDevice | BufferDirection::Both
        ) {
            bounce.range_ppn.get_slice_mut()[..len].copy_from_slice(payload);
        }
        let pa = bounce.range_ppn.start.start_addr().0;
        core::mem::forget(bounce);
        pa
    }

    unsafe fn unshare(
        paddr: virtio_drivers::PhysAddr,
        mut buffer: NonNull<[u8]>,
        direction: BufferDirection,
    ) {
        let payload = buffer.as_mut();
        let len = payload.len();
        if crate::mm::allocator::heap_buffer_phys_addr(payload.as_ptr(), len) == Some(paddr) {
            return;
        }
        // Page-aligned span enclosing the shared bytes.
        let span = PhysAddr::from(paddr).floor()..PhysAddr::from(paddr + len).ceil();
        // Pull device output back for inbound transfers before freeing.
        if matches!(
            direction,
            BufferDirection::DeviceToDriver | BufferDirection::Both
        ) {
            payload.copy_from_slice(&span.get_slice()[..len]);
        }
        if span.start + 1 == span.end && crate::mm::allocator::is_emergency_frame(span.start) {
            crate::mm::allocator::emergency_frame_release(span.start);
        } else {
            frames_dealloc(span);
        }
    }
}
