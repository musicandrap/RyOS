use alloc::vec::Vec;
use core::ops::Range;
use fdt::Fdt;
use hal::{
    constant::{Constant, ConstantsHal},
    pagetable::MapPerm,
    println,
};
use virtio_drivers::transport::mmio::{MmioError, MmioTransport, VirtIOHeader};

use crate::mm::{
    vm::{KernVmArea, KernVmAreaType, KernVmSpaceHal},
    KVMSPACE,
};

/// 描述一个 virtio-mmio 设备所占的物理寄存器区间。
#[derive(Clone)]
pub struct MmioDeviceDescripter {
    pub mmio_region: Range<usize>,
    pub irq_no: Option<usize>,
}

impl MmioDeviceDescripter {
    /// 在该 MMIO 区间之上构造 virtio 的 [`MmioTransport`]。
    pub fn transport(&self) -> Result<MmioTransport, MmioError> {
        // 区间起始即设备头部的物理地址，叠加内核地址空间偏移得到虚地址
        let region = &self.mmio_region;
        let region_len = region.clone().count();
        let virt_base = region.start | Constant::KERNEL_ADDR_SPACE.start;
        let header_ptr = core::ptr::NonNull::new(virt_base as *mut VirtIOHeader).unwrap();
        unsafe { MmioTransport::new(header_ptr, region_len) }
    }
}

/// 汇总从设备树中扫描到的全部 virtio-mmio 设备描述符。
pub struct MmioManager {
    pub devices: Vec<MmioDeviceDescripter>,
}

impl MmioManager {
    pub fn scan_mmio_root(root: &Fdt) -> Self {
        let mut found = Vec::new();
        // 设备树里每个 /soc/virtio_mmio 节点可携带若干 reg 区间
        for mmio_node in root.find_all_nodes("/soc/virtio_mmio") {
            let Some(regs) = mmio_node.reg() else {
                continue;
            };
            let irq_no = mmio_node.interrupts().and_then(|mut irqs| irqs.next());
            for entry in regs {
                // 没有 size 的条目无法确定区间长度，跳过
                let Some(region_len) = entry.size else {
                    continue;
                };
                let phys_base = entry.starting_address as usize;
                let virt_base = phys_base | Constant::KERNEL_ADDR_SPACE.start;

                // 把该寄存器区间登记进内核地址空间（读写权限）
                KVMSPACE.lock().push_area(
                    KernVmArea::new(
                        virt_base.into()..(virt_base + region_len).into(),
                        KernVmAreaType::MemMappedReg,
                        MapPerm::R | MapPerm::W,
                    ),
                    None,
                );

                found.push(MmioDeviceDescripter {
                    mmio_region: phys_base..phys_base + region_len,
                    irq_no,
                });
            }
        }
        MmioManager { devices: found }
    }

    pub fn enumerate_devices(&self) -> core::slice::Iter<'_, MmioDeviceDescripter> {
        self.devices.iter()
    }
}
