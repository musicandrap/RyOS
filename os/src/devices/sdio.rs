use alloc::{sync::Arc, vec::Vec};
use fdt::Fdt;

use crate::{devices::mmio::MmioDeviceDescripter, drivers::block::MMCBlock};

pub fn probe_sdio_blk(root: &Fdt) -> Vec<Arc<MMCBlock>> {
    let mut block_list = Vec::new();
    for sdio_node in root.find_all_nodes("/soc/sdio") {
        if sdio_node.reg().is_none() {
            continue;
        }
        let region_base = sdio_node.reg().unwrap().next().unwrap().starting_address as usize;
        let region_len = sdio_node.reg().unwrap().next().unwrap().size.unwrap();
        log::info!("SD card host controller found at {:#x}", region_base);
        let descriptor = MmioDeviceDescripter {
            mmio_region: region_base..region_base + region_len,
            irq_no: None,
        };
        let block = MMCBlock::new(descriptor);
        block_list.push(Arc::new(block));
    }
    block_list
}
