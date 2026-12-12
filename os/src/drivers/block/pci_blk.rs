//! VirtIO block device driven over the PCI transport.
//!
use core::sync::atomic::Ordering;

use alloc::format;
use alloc::sync::Arc;

use virtio_drivers::device::blk::VirtIOBlk;
use virtio_drivers::transport::pci::PciTransport;

#[cfg(feature = "smp")]
use super::multiflight::SmpVirtIOBlock;
use crate::config::BLOCK_SIZE;
use crate::devices::buffer_cache::BufferCache;
use crate::devices::pci::PciDeviceDescriptor;
use crate::devices::{as_dev_err, BlockDevice, DevMajor, DevResult, Device, DeviceId, DeviceInfo};
use crate::drivers::dma::VirtioHal;
use crate::sync::UPSafeCell;

use super::BLK_ID;

pub struct VirtIOPCIBlock {
    #[cfg(feature = "smp")]
    blk: SmpVirtIOBlock<PciTransport>,
    #[cfg(not(feature = "smp"))]
    blk: UPSafeCell<VirtIOBlk<VirtioHal, PciTransport>>,
    meta: DeviceInfo,
}

impl BlockDevice for VirtIOPCIBlock {
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn size(&self) -> u64 {
        // 容量以 sector 计，乘块长得到字节总数。
        let sectors = {
            #[cfg(feature = "smp")]
            {
                self.blk.capacity()
            }
            #[cfg(not(feature = "smp"))]
            {
                self.blk.exclusive_access().capacity()
            }
        };
        sectors * (BLOCK_SIZE as u64)
    }

    fn buffer_cache(&self) -> Option<Arc<BufferCache>> {
        None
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

    /// PCI 传输在无路由中断时用 `WaitStrategy::Poll`，`wait_sync` 在 Poll 下同样
    /// 内联自驱，不改动任何 LA 专属路径。非 smp 构建沿用 trait 的 no-op 默认。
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

impl Device for VirtIOPCIBlock {
    fn meta(&self) -> &DeviceInfo {
        &self.meta
    }

    fn init(&self) {
        if self.meta.irq_no.is_some() {
            #[cfg(feature = "smp")]
            self.blk.enable_interrupts();
            #[cfg(not(feature = "smp"))]
            self.blk.exclusive_access().enable_interrupts();
        }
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

impl VirtIOPCIBlock {
    /// Build a VirtIO block device that talks over the given PCI transport.
    ///
    /// `pci_dev` carries the already-probed transport plus the BAR ranges that
    /// must stay mapped for the device to be reachable.
    pub fn new(pci_dev: PciDeviceDescriptor) -> Self {
        // Take ownership of the probed transport and bring up the VirtIO block driver.
        let interrupt_driven = pci_dev.irq_no.is_some();
        let driver = VirtIOBlk::<VirtioHal, PciTransport>::new(pci_dev.transport.unwrap())
            .expect("failed to create blk driver");
        #[cfg(feature = "smp")]
        let blk = if interrupt_driven {
            SmpVirtIOBlock::new_interrupt(driver)
        } else {
            SmpVirtIOBlock::new_polling(driver)
        };
        #[cfg(not(feature = "smp"))]
        let blk = UPSafeCell::new(driver);

        // Hand out a fresh minor number; the device is then named sda<minor>.
        let id = BLK_ID.fetch_add(1, Ordering::AcqRel);

        // Record each PCI BAR range as a usize MMIO window in the device metadata (already mapped during BAR allocation; need_mapping is false).
        let mmio_ranges = pci_dev
            .ranges
            .iter()
            .map(|r| r.start as usize..r.end as usize)
            .collect();

        let meta = DeviceInfo {
            dev_id: DeviceId {
                major: DevMajor::Block,
                minor: id,
            },
            name: format!("sda{}", id),
            need_mapping: false,
            mmio_ranges,
            irq_no: pci_dev.irq_no,
            dtype: crate::devices::DeviceType::Block,
        };

        Self { blk, meta }
    }
}
