//! VirtIO Block using MMIO transport

use core::sync::atomic::Ordering;

use crate::config::BLOCK_SIZE;
use crate::devices::buffer_cache::BufferCache;
use crate::devices::mmio::MmioDeviceDescripter;
use crate::devices::{as_dev_err, BlockDevice, DevMajor, DevResult, Device, DeviceId};
use crate::drivers::dma::VirtioHal;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::{format, vec};
use hal::constant::{Constant, ConstantsHal};
use hal::pagetable::MapPerm;
use virtio_drivers::device::blk::VirtIOBlk;
use virtio_drivers::transport::mmio::{MmioTransport, VirtIOHeader};
use virtio_drivers::transport::{self, Transport};

use crate::mm::vm::{KernVmArea, KernVmAreaType, KernVmSpaceHal};
use crate::mm::KVMSPACE;
use crate::{devices::DeviceInfo, sync::UPSafeCell};

#[cfg(feature = "smp")]
use super::multiflight::SmpVirtIOBlock;

use super::BLK_ID;

pub struct VirtIOMMIOBlock {
    #[cfg(feature = "smp")]
    blk: SmpVirtIOBlock<MmioTransport>,
    #[cfg(not(feature = "smp"))]
    blk: UPSafeCell<VirtIOBlk<VirtioHal, MmioTransport>>,
    meta: DeviceInfo,
}

impl BlockDevice for VirtIOMMIOBlock {
    fn size(&self) -> u64 {
        #[cfg(feature = "smp")]
        {
            self.blk.capacity() * (BLOCK_SIZE as u64)
        }
        #[cfg(not(feature = "smp"))]
        {
            self.blk.exclusive_access().capacity() * (BLOCK_SIZE as u64)
        }
        // ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmio_blk.rs
    }

    fn buffer_cache(&self) -> Option<Arc<BufferCache>> {
        None
    }

    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn direct_read_block(&self, block_id: usize, buf: &mut [u8]) {
        #[cfg(feature = "smp")]
        {
            self.blk.read_blocks(block_id, buf);
        }
        #[cfg(not(feature = "smp"))]
        {
            self.blk
                .exclusive_access()
                .read_blocks(block_id, buf)
                .expect("Error when reading VirtIOBlk");
        }
    }
    fn direct_write_block(&self, block_id: usize, buf: &[u8]) {
        #[cfg(feature = "smp")]
        {
            self.blk.write_blocks(block_id, buf);
        }
        #[cfg(not(feature = "smp"))]
        {
            self.blk
                .exclusive_access()
                .write_blocks(block_id, buf)
                .expect("Error when writing VirtIOBlk");
        }
    }

    #[cfg(feature = "smp")]
    fn read_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a mut [u8],
    ) -> core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = ()> + Send + 'a>> {
        self.blk.read_blocks_async(block_id, buf)
    }

    #[cfg(feature = "smp")]
    fn write_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a [u8],
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        self.blk.write_blocks_async(block_id, buf)
    }

    #[cfg(feature = "smp")]
    fn write_block_owned_async<'a>(
        &'a self,
        block_id: usize,
        data: alloc::boxed::Box<[u8]>,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        self.blk.write_blocks_owned_async(block_id, data)
    }

    #[cfg(all(feature = "smp", feature = "perfdiag"))]
    fn write_block_owned_async_profile<'a>(
        &'a self,
        block_id: usize,
        data: alloc::boxed::Box<[u8]>,
        origin_class: u8,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        self.blk
            .write_blocks_owned_async_profile(block_id, data, origin_class)
    }

    #[cfg(feature = "smp")]
    fn drain_async_io(&self) {
        self.blk.drain_async_io();
    }

    /// 非 smp 构建走 `UPSafeCell<VirtIOBlk>` 的同步阻塞路径，写返回即已落盘，
    /// 沿用 trait 的 no-op 默认实现。
    #[cfg(feature = "smp")]
    fn direct_flush(&self) {
        self.blk.direct_flush();
    }

    fn flush_async<'a>(
        &'a self,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        #[cfg(feature = "smp")]
        {
            self.blk.flush_async()
        }
        #[cfg(not(feature = "smp"))]
        {
            alloc::boxed::Box::pin(async move {
                self.blk.exclusive_access().flush().map_err(as_dev_err)
            })
        }
    }
}

impl Device for VirtIOMMIOBlock {
    fn meta(&self) -> &DeviceInfo {
        &self.meta
    }

    fn init(&self) {
        #[cfg(feature = "smp")]
        self.blk.enable_interrupts();
        #[cfg(not(feature = "smp"))]
        self.blk.exclusive_access().enable_interrupts();
    }

    fn handle_irq(&self) {
        #[cfg(feature = "smp")]
        self.blk.handle_irq();
        #[cfg(not(feature = "smp"))]
        {
            self.blk.exclusive_access().ack_interrupt();
        }
    }

    fn as_blk(self: Arc<Self>) -> Option<Arc<dyn BlockDevice>> {
        Some(self)
    }
}

impl VirtIOMMIOBlock {
    // use a VirtIO MMIO paddr
    pub fn new(mmio_dev: MmioDeviceDescripter, mmio_transport: MmioTransport) -> Self {
        #[cfg(feature = "smp")]
        let blk = SmpVirtIOBlock::new_interrupt(
            VirtIOBlk::<VirtioHal, MmioTransport>::new(mmio_transport)
                .expect("failed to create blk driver"),
        );
        #[cfg(not(feature = "smp"))]
        let blk = UPSafeCell::new(
            VirtIOBlk::<VirtioHal, MmioTransport>::new(mmio_transport)
                .expect("failed to create blk driver"),
        );
        let id = BLK_ID.fetch_add(1, Ordering::AcqRel);
        let meta = DeviceInfo {
            dev_id: DeviceId {
                major: DevMajor::Block,
                minor: id,
            },
            name: format!("sda{}", id),
            need_mapping: false,
            mmio_ranges: vec![mmio_dev.mmio_region],
            irq_no: mmio_dev.irq_no,
            dtype: crate::devices::DeviceType::Block,
        };
        Self { blk, meta }
    }
}
