//! 字符设备相关

use alloc::{boxed::Box, sync::Arc};
use fdt::{
    node::{self, FdtNode},
    Fdt,
};
use hal::constant::{Constant, ConstantsHal};

use crate::drivers::serial::{uart::Uart, Serial};

/// 遍历设备树，构造并返回一个 Serial 实例
pub fn scan_char_device(device_tree: &Fdt) -> Arc<Serial> {
    let mut console_node;
    let chosen_node = device_tree.find_node("/chosen").expect("No chosen node!");
    let path_str = chosen_node
        .properties()
        .find(|prop| prop.name == "stdout-path")
        .and_then(|prop| {
            // stdout-path 形如 "uart@xxxx:115200n8"，需截掉冒号及其后的参数
            let raw = unsafe {
                core::slice::from_raw_parts_mut((prop.value.as_ptr()) as *mut u8, prop.value.len())
            };
            let mut cut = 0;
            for ch in raw.iter() {
                if *ch == b':' {
                    return core::str::from_utf8(&prop.value[..cut]).ok();
                }
                cut += 1;
            }
            // 未出现冒号时去掉末尾的 NUL 字节
            core::str::from_utf8(&prop.value[..prop.value.len() - 1]).ok()
        })
        .unwrap();
    log::info!("[device tree]: searching stdout: {}", path_str);
    console_node = device_tree.find_node(path_str);
    if console_node.is_none() {
        log::info!("Unable to parse /chosen, choosing first serial device");
        console_node = device_tree.find_compatible(&[
            "ns16550a",
            "snps,dw-apb-uart", // C910、VF2 等平台
        ])
    }
    let console_node = console_node.expect("failed to get stdout device");
    Arc::new(get_serial(&console_node))
}

/// 把传入的设备树节点当作串口，据此构建一个 Serial 实例
pub fn get_serial(stdout: &FdtNode) -> Serial {
    let reg_entry = stdout.reg().unwrap().next().unwrap();
    let base_paddr = reg_entry.starting_address as usize;
    let region_len = reg_entry.size.unwrap();
    let base_vaddr = base_paddr | Constant::KERNEL_ADDR_SPACE.start;

    #[cfg(target_arch = "riscv64")]
    let irq_number = stdout.property("interrupts").unwrap().as_usize().unwrap();

    #[cfg(target_arch = "loongarch64")]
    let irq_number = {
        let irq_text = stdout.property("interrupts").unwrap().as_str().unwrap();
        log::info!("irq no: {}", irq_text);
        2
    };

    log::info!("[device tree]: Serial IRQ number: {}", irq_number);
    let compat_name = stdout.compatible().unwrap().first();
    match compat_name {
        "ns16550a" | "snps,dw-apb-uart" => {
            // 读取时钟频率属性
            let clock_freq = stdout
                .property("clock-frequency")
                .expect("No clock-frequency property of stdout serial device")
                .as_usize()
                .expect("Parse clock-frequency to usize failed");
            let mut io_width = 1;
            if let Some(io_width_prop) = stdout.property("reg-io-width") {
                io_width = io_width_prop
                    .as_usize()
                    .expect("Parse reg-io-width to usize failed");
            }
            let mut shift = 0;
            if let Some(shift_prop) = stdout.property("reg-shift") {
                shift = shift_prop
                    .as_usize()
                    .expect("Parse reg-shift to usize failed");
            }
            log::info!("uart: base_paddr:{base_paddr:#x}, size:{region_len:#x}, reg_io_width:{io_width}, reg_shift:{shift}");

            let uart = unsafe {
                Uart::new(
                    base_vaddr,
                    clock_freq,
                    115200,
                    io_width,
                    shift,
                    compat_name == "snps,dw-apb-uart",
                )
            };
            Serial::new(base_paddr, region_len, irq_number, Box::new(uart))
        }
        _ => panic!("Unsupported serial console"),
    }
}
