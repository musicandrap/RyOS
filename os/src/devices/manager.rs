//! 设备管理器

use alloc::{
    boxed::Box, collections::btree_map::BTreeMap, string::ToString, sync::Arc, vec, vec::Vec,
};
use fdt::Fdt;
use hal::{
    addr::PhysAddr,
    board::MAX_PROCESSORS,
    constant::{Constant, ConstantsHal},
    instruction::{Instruction, InstructionHal},
    irq::{IrqCtrl, IrqCtrlHal},
    pagetable::MapPerm,
    println,
};
use virtio_drivers::transport::{
    mmio::{MmioTransport, VirtIOHeader},
    Transport,
};
// ★[onsite·LA网络] PCI transport:LA 上 virtio 设备只有 PCI 形态,虚拟网卡需经此建 transport。
#[cfg(feature = "net_outbound")]
use virtio_drivers::transport::pci::PciTransport;

use crate::{
    devices::DeviceInfo,
    drivers::{
        block::{VirtIOMMIOBlock, VirtIOPCIBlock},
        net::{loopback::LoopbackDevice, virtio_net::VirtIoNetDevImpl},
        serial::UART0,
    },
    fs::procfs::interrupt::IRQ_COUNTER,
    mm::{
        vm::{KernVmArea, KernVmAreaType, KernVmSpaceHal},
        MmioMapper, KVMSPACE,
    },
    net::init_network,
    processor::processor::PROCESSORS,
};
// ★[onsite·LA网络] 泛型 virtio-net 驱动 + NetDevice trait,用于 VirtIoNetDev<PciTransport>。
#[cfg(feature = "net_outbound")]
use crate::{devices::NetDevice, drivers::net::virtio_net::VirtIoNetDev};

use super::{
    mmio::MmioManager,
    pci::{PciDeviceClass, PciManager},
    plic::{scan_plic_device, PLIC},
    serial::scan_char_device,
    DevMajor, Device, DeviceId,
};

type IrqNo = usize;

/// RyOS 的设备管理器，职责包括：
/// 依据设备树创建设备实例、
/// 维护这些实例的生命周期、
/// 建立中断号到设备的映射
pub struct DeviceRegistry {
    /// 中断控制器，可能不存在
    pub irq_ctrl: Option<IrqCtrl>,
    /// PCI 管理器，可能不存在
    pub pci: Option<PciManager>,
    /// MMIO 管理器，可能不存在
    pub mmio: Option<MmioManager>,
    /// 设备 id 到设备实例的映射
    pub devices: BTreeMap<DeviceId, Arc<dyn Device>>,
    /// 中断号到设备实例的映射
    pub irq_map: BTreeMap<IrqNo, Vec<Arc<dyn Device>>>,
    /// 网络设备的元信息
    pub net_meta: Option<DeviceInfo>,
    /// ★[onsite·LA网络] PCI 形态的 virtio-net 设备(LA 专用;RV 走 MMIO net_meta 路径)。
    ///   在 map_devices 扫描期建好并暂存,init_net 阶段取出交给 init_network(与 per-core
    ///   spawn 时序对齐,见 main.rs 启动期竞态修复注释)。net_outbound 关时字段不存在,零侵入。
    #[cfg(feature = "net_outbound")]
    pub net_pci_dev: Option<Box<dyn NetDevice>>,
}

impl DeviceRegistry {
    /// 构造一个新的设备管理器
    // ★[借鉴·Chronix] 下 24 行沿用自 Chronix:os/src/devices/manager.rs
    pub fn new() -> Self {
        Self {
            irq_ctrl: None,
            pci: None,
            mmio: None,
            devices: BTreeMap::new(),
            irq_map: BTreeMap::new(),
            net_meta: None,
            #[cfg(feature = "net_outbound")]
            net_pci_dev: None,
        }
    }

    fn irq_ctrl(&self) -> &IrqCtrl {
        self.irq_ctrl.as_ref().unwrap()
    }

    fn pci(&self) -> &PciManager {
        self.pci.as_ref().unwrap()
    }

    fn mmio(&self) -> &MmioManager {
        self.mmio.as_ref().unwrap()
    }

    /// Register one device on an IRQ line.  PCI legacy INTx is shareable, so
    /// every owner must inspect/ack its own ISR before the controller completes
    /// the external interrupt.
    fn register_irq_device(&mut self, irq: IrqNo, device: Arc<dyn Device>) {
        self.irq_map.entry(irq).or_default().push(device);
    }

    /// 设备初始化阶段一：扫描整棵设备树并创建实例，
    /// 同时建立 DeviceId→设备、IrqNo→设备 两套映射
    pub fn map_devices(&mut self, device_tree: &Fdt) {
        // 注册字符设备
        let console = scan_char_device(device_tree);
        self.devices.insert(console.dev_id(), console.clone());
        self.register_irq_device(console.irq_no().unwrap(), console.clone());

        if let Some(ctrl) = IrqCtrl::from_dt(device_tree, MmioMapper) {
            self.irq_ctrl = Some(ctrl);
        }

        if let Some(mut pci_mgr) = PciManager::scan_pcie_root(device_tree) {
            for mut desc in pci_mgr.enumerate_devices() {
                // PCI 总线的好处：无需先映射或分配内存即可识别设备类型
                let class: PciDeviceClass = desc.func_info.class.into();

                // ★[onsite·LA网络] class 0x02 = 网络控制器。LA 上 QEMU 的 virtio-net 只以 PCI 形态出现,
                //   原实现在下方 `_ => continue` 把它直接丢弃 → LA 无网卡、一切网络题恒 0。此处认出它,
                //   分配 BAR 并探测出 PciTransport(init_device),再用泛型驱动 VirtIoNetDev<PciTransport>
                //   建实例暂存,待 init_net 交给 init_network。net_outbound 关时整块不编译,行为字节不变。
                #[cfg(feature = "net_outbound")]
                if class == PciDeviceClass::NetWorkContorller {
                    match pci_mgr.init_device(&mut desc) {
                        Ok(()) => match desc.transport.take() {
                            Some(transport) => match VirtIoNetDev::<PciTransport>::new(transport) {
                                Ok(dev) => {
                                    log::warn!("find a virtio-net-pci device, use it");
                                    self.net_pci_dev = Some(dev);
                                }
                                Err(e) => {
                                    log::warn!("[net] virtio-net-pci driver init failed: {:?}", e)
                                }
                            },
                            None => log::warn!("[net] virtio-net-pci: transport not probed"),
                        },
                        Err(()) => {
                            log::warn!("[net] virtio-net-pci: init_device (BAR alloc) failed")
                        }
                    }
                    continue;
                }

                let dev = match class {
                    PciDeviceClass::MassStorageContorller => {
                        pci_mgr.init_device(&mut desc).unwrap();
                        Arc::new(VirtIOPCIBlock::new(desc))
                    }
                    _ => continue,
                };

                if let Some(irq) = dev.irq_no() {
                    self.register_irq_device(irq, dev.clone());
                }
                self.devices.insert(dev.dev_id(), dev);
            }
            self.pci = Some(pci_mgr);
        }

        let mmio_mgr = MmioManager::scan_mmio_root(device_tree);
        for desc in mmio_mgr.enumerate_devices() {
            if let Ok(transport) = desc.transport() {
                let dev = match transport.device_type() {
                    virtio_drivers::transport::DeviceType::Block => {
                        Arc::new(VirtIOMMIOBlock::new(desc.clone(), transport))
                    }
                    _ => continue,
                };

                if let Some(irq) = dev.irq_no() {
                    self.register_irq_device(irq, dev.clone());
                }
                self.devices.insert(dev.dev_id(), dev);
            }
        }
        for desc in mmio_mgr.enumerate_devices() {
            let region = &desc.mmio_region;
            if let Ok(transport) = desc.transport() {
                match transport.device_type() {
                    virtio_drivers::transport::DeviceType::Network => {
                        log::info!("find a virtio-net device, use it");
                        self.net_meta = Some(DeviceInfo {
                            dev_id: DeviceId {
                                major: DevMajor::Net,
                                minor: 0,
                            },
                            name: "virtio-blk".to_string(),
                            need_mapping: false,
                            mmio_ranges: vec![region.clone()],
                            irq_no: None,
                            dtype: crate::devices::DeviceType::Net,
                            // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/devices/manager.rs
                        })
                    }
                    _ => continue,
                }
                if self.net_meta.is_some() {
                    break;
                }
            }
        }
        self.mmio = Some(mmio_mgr);

        // PLIC 相关处理待补充（TODO）
    }

    /// 设备初始化阶段二：映射 MMIO 区域。
    /// 注意：调用此方法前必须满足两个前提：
    /// 1. 内核页表已完成初始化
    /// 2. 已解析设备树并取得全部设备
    pub fn map_mmio_area(&self) {
        for (_, dev) in &self.devices {
            for range in dev.mmio_ranges() {
                let phys_base = range.start;
                let len = range.end - range.start;
                let virt_base = phys_base | Constant::KERNEL_ADDR_SPACE.start;
                if dev.meta().need_mapping == false {
                    continue;
                }
                log::info!("[Device Manager]: mapping {}, from phys addr {:#x} to virt addr {:#x}, size {:#x}", dev.name(), phys_base, virt_base, len);
                KVMSPACE.lock().push_area(
                    KernVmArea::new(
                        virt_base.into()..(virt_base + len).into(),
                        KernVmAreaType::MemMappedReg,
                        MapPerm::R | MapPerm::W,
                    ),
                    None,
                );
            }
        }
    }

    /// 设备初始化阶段三：依次初始化所有设备
    pub fn init_devices(&self) {
        for (_, dev) in &self.devices {
            log::info!("[Device Manager]: init device: {}", dev.name());
            dev.init();
        }
    }

    /// 按主设备号查找设备，返回该主设备号下的全部设备
    pub fn find_dev_by_major(&self, major: DevMajor) -> Vec<Arc<dyn Device>> {
        let mut matched: Vec<Arc<dyn Device>> = Vec::new();
        for (id, dev) in self.devices.iter() {
            if id.major != major {
                continue;
            }
            matched.push(dev.clone());
        }
        matched
    }

    /// 同时按名称和主设备号查找设备
    pub fn find_dev_by_name(&self, name: &str, major: DevMajor) -> Arc<dyn Device> {
        for (id, dev) in self.devices.iter() {
            let hit = id.major == major && dev.meta().name == name;
            if hit {
                return dev.clone();
            }
        }
        panic!("device not found")
    }

    /// 为各设备开启中断
    pub fn enable_irq(&mut self) {
        #[cfg(feature = "smp")]
        use hal::board::MAX_PROCESSORS;
        #[cfg(feature = "smp")]
        // 暂定实现，后续完善
        for ctx in 0..MAX_PROCESSORS * 2 {
            for &irq in self.irq_map.keys() {
                self.irq_ctrl().enable_irq(irq, ctx);
                log::info!("Enable external interrupt:{irq}, context:{ctx}");
            }
        }
        #[cfg(not(feature = "smp"))]
        for ctx in 0..2 {
            for &irq in self.irq_map.keys() {
                self.irq_ctrl().enable_irq(irq, ctx);
                log::info!("Enable external interrupt:{irq}, context:{ctx}");
            }
        }
        unsafe {
            Instruction::enable_external_interrupt();
        }
    }
    /// 处理一次中断
    pub fn handle_irq(&self) {
        fn irq_ctx() -> usize {
            #[cfg(not(feature = "smp"))]
            {
                1
            }
            // ★ SMP: QEMU virt PLIC 每 hart 两个 context —— 2h=M 模式、2h+1=S 模式。
            //   本核(取中断者)从自己的 S-mode context 认领，与 enable 循环(0..2*MAX_PROCESSORS 全 context
            //   使能)一致。非 SMP 的 1 即 hart0 的 S-mode context，二者同一约定。
            //   （此前为 todo!()：SMP 外部中断 dispatch 未补全；WFI 块 IO 开中断后会真正取到 UART RX
            //     等外部中断而触发 panic，故必须补全。console handle_irq 已 SMP-safe。）
            #[cfg(feature = "smp")]
            {
                2 * crate::processor::processor::current_processor().id() + 1
            }
        }
        unsafe { Instruction::disable_interrupt() };
        if let Some(pending) = self.irq_ctrl().claim_irq(irq_ctx()) {
            IRQ_COUNTER.lock().add_irq(pending);
            if let Some(devices) = self.irq_map.get(&pending) {
                // Shared legacy INTx: each transport checks its own ISR.  A
                // non-owner observes zero and returns without side effects.
                for dev in devices {
                    dev.handle_irq();
                }
            } else {
                // An unowned level source would otherwise remain claimed and
                // trap forever.  Mask it in every PLIC context (LA ignores the
                // context argument), then still complete this claim.
                log::warn!("unhandled external interrupt: {pending}");
                #[cfg(feature = "smp")]
                for ctx in 0..MAX_PROCESSORS * 2 {
                    self.irq_ctrl().disable_irq(pending, ctx);
                }
                #[cfg(not(feature = "smp"))]
                for ctx in 0..2 {
                    self.irq_ctrl().disable_irq(pending, ctx);
                }
            }
            self.irq_ctrl().complete_irq(pending, irq_ctx());
        }
    }

    pub fn init_net(&mut self) {
        // ★[onsite·LA网络] 优先启用 PCI virtio-net(LA):map_devices 已建好实例,此处取出直通
        //   init_network(dev_flag=true → local_ip 10.0.2.15),与 RV 的 MMIO 路径语义一致。
        //   取出后 net_meta 分支不会再命中(LA 无 MMIO 网卡,net_meta 恒 None),二者互斥不冲突。
        #[cfg(feature = "net_outbound")]
        if let Some(dev) = self.net_pci_dev.take() {
            log::warn!("use virtio-net-pci device");
            init_network(dev, true);
            return;
        }
        if let Some(meta) = self.net_meta.as_ref() {
            let region = &meta.mmio_ranges[0];
            let phys_base = region.start;
            let virt_base = phys_base | Constant::KERNEL_ADDR_SPACE.start;
            let region_len = region.clone().count();
            let header_ptr = core::ptr::NonNull::new(virt_base as *mut VirtIOHeader).unwrap();
            let transport = unsafe { MmioTransport::new(header_ptr, region_len) }.unwrap();
            #[cfg(feature = "net_outbound")]
            {
                let dev = VirtIoNetDevImpl::new(transport).unwrap();
                log::warn!("use virtio-net device");
                init_network(dev, true); // dev_flag=true => local_ip 10.0.2.15
            }
            // not() 臂逐字节复刻改动前:new()→info!→(注释)→init_network(loopback),保证默认字节一致。
            #[cfg(not(feature = "net_outbound"))]
            {
                let _dev = VirtIoNetDevImpl::new(transport).unwrap();
                log::info!("use virtio-net device");
                // 当前暂用回环设备，virtio-net 直通方式 init_network(_dev, true) 暂不启用
                init_network(LoopbackDevice::new(), false);
            }
        } else {
            log::warn!("use loopback device");
            init_network(LoopbackDevice::new(), false);
        }
    }
}
