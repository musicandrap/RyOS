use core::ptr::NonNull;

use alloc::{format, vec::Vec};
use hal::{
    addr::{PhysAddr, PhysAddrHal, PhysPageNum, PhysPageNumHal, RangePPNHal, VirtAddr},
    constant::{Constant, ConstantsHal},
    instruction::{Instruction, InstructionHal},
    pagetable::PageTableHal,
    println,
};
use log::info;
use virtio_drivers::BufferDirection;

use crate::{
    mm::{
        allocator::{frames_alloc, frames_alloc_clean, frames_dealloc},
        vm::{KernVmSpaceHal, MemAccessKind, UserAddrSpaceOps},
        FrameTracker, KVMSPACE,
    },
    sync::UPSafeCell,
    task::current_task,
};

use super::VirtioHal;

// VirtIO HAL backend for the RISC-V64 target.
//
// All DMA-visible memory is carved out of the kernel frame allocator. The
// identity-style mapping on this platform means a physical frame can be turned
// straight into a usable kernel pointer via `PhysAddr::get_mut`, so no extra
// window offset is applied here (contrast the LoongArch variant).
unsafe impl virtio_drivers::Hal for VirtioHal {
    fn dma_alloc(
        pages: usize,
        _direction: BufferDirection,
    ) -> (virtio_drivers::PhysAddr, NonNull<u8>) {
        info!("dma_alloc");
        // Hand out zeroed frames and relinquish the tracker: the device owns
        // this region until `dma_dealloc` reclaims it by physical address.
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
        // Recover the leading PPN and free the contiguous run that was leaked
        // during allocation.
        let base = PhysAddr::from(paddr).floor();
        frames_dealloc(base..base + pages);
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: virtio_drivers::PhysAddr, _size: usize) -> NonNull<u8> {
        // Direct physical->kernel pointer conversion; no MMIO window bit needed.
        let ptr = PhysAddr::from(paddr).get_mut::<u8>();
        NonNull::new(ptr).unwrap()
    }

    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection) -> virtio_drivers::PhysAddr {
        let payload = buffer.as_ref();
        let len = payload.len();
        // Async block requests (req/data/resp and the indirect descriptor
        // table) live in stable kernel-heap allocations retained by the token
        // table through completion.  The heap is part of the coherent linear
        // RAM mapping, so QEMU may access it directly without four bounce-page
        // allocations and copies per 4 KiB request.  Stack/foreign buffers
        // retain the conservative bounce path below.
        if let Some(pa) = crate::mm::allocator::heap_buffer_phys_addr(payload.as_ptr(), len) {
            return pa;
        }
        // Round the byte length up to whole pages before requesting frames.
        let needed = (len - 1 + Constant::PAGE_SIZE) >> Constant::PAGE_SIZE_BITS;
        // ★[buildstorm 帧耗尽] frames_alloc 已内置直接回收;这里再兜底重试——块 IO 的 DMA 弹跳缓冲
        //   是【写回脏页换取干净帧】的必经之路,它一死回收链就断、整机跟着死(218/237 实测 unwrap panic)。
        //   多试几轮给并发退出的进程/回收腾出的帧一个到账窗口;彻底无帧才 panic(带现场数据)。
        let mut bounce = None;
        for _ in 0..64 {
            if let Some(f) = frames_alloc(needed) {
                bounce = Some(f);
                break;
            }
            core::hint::spin_loop();
        }
        // ★[帧死锁根治] 通用帧池耗尽且只需 1 帧(块 DMA 弹跳常态)→ 动用应急预留池,保证写回脏页的块 IO
        //   永远能拿到弹跳缓冲,破"脏页填满→写回换帧无帧→panic"死锁。应急帧在 unshare 里按
        //   is_emergency_frame 归还预留池(不并入通用池、不 double-free)。
        if bounce.is_none() && needed == 1 {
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
        let bounce = bounce.unwrap_or_else(|| {
            panic!(
                "DMA bounce alloc failed after reclaim retries: need {} frames, remaining {}",
                needed,
                crate::mm::allocator::remaining_frames(),
            )
        });
        // Stage outbound bytes into the bounce buffer; pure inbound transfers
        // leave it untouched.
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
        // Only accept a direct mapping when both the original range and the
        // physical address returned by `share` agree.  This prevents a heap
        // pointer paired with an unrelated/corrupt address from bypassing
        // bounce copy-back and deallocation.
        if crate::mm::allocator::heap_buffer_phys_addr(payload.as_ptr(), len) == Some(paddr) {
            return;
        }
        // Span covers every page the shared region overlaps.
        let span = PhysAddr::from(paddr).floor()..PhysAddr::from(paddr + len).ceil();
        // Copy device-produced bytes back for inbound transfers, then release.
        if matches!(
            direction,
            BufferDirection::DeviceToDriver | BufferDirection::Both
        ) {
            payload.copy_from_slice(&span.get_slice()[..len]);
        }
        // ★[帧死锁根治] 应急预留帧归还预留池,不并入通用池。
        if span.start + 1 == span.end && crate::mm::allocator::is_emergency_frame(span.start) {
            crate::mm::allocator::emergency_frame_release(span.start);
        } else {
            frames_dealloc(span);
        }
    }
}
