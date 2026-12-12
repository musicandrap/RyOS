// ★[借鉴·Chronix] 下 26 行沿用自 Chronix:os/src/devices/pci.rs
use core::ops::Range;

use alloc::vec::Vec;
use fdt::{node::FdtNode, Fdt};
use hal::{
    addr::VirtAddr,
    constant::{Constant, ConstantsHal},
    pagetable::MapPerm,
};
use virtio_drivers::transport::{
    pci::{
        bus::{
            BarInfo, BusDeviceIterator, Cam, Command, DeviceFunction, DeviceFunctionInfo,
            MemoryBarType, MmioCam, PciRoot,
        },
        PciTransport,
    },
    Transport,
};

use crate::{
    drivers::dma::VirtioHal,
    mm::{
        vm::{KernVmArea, KernVmAreaType, KernVmSpaceHal},
        KVMSPACE,
    },
};

use super::Device;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PciDeviceClass {
    UnclassifiedDevice = 0x0,
    MassStorageContorller = 0x1,
    NetWorkContorller = 0x2,
    DisplayContorller = 0x3,
    MultimediaController = 0x4,
    MemoryController = 0x5,
    Bridge = 0x6,
    CommunicationController = 0x7,
    GenericSystemPeripheral = 0x8,
    InputDeviceController = 0x9,
    DockingStation = 0xa,
    HartCpu = 0xb,
    SerialBusController = 0xc,
    WirelessController = 0xd,
    IntelligentController = 0xe,
    SatelliteCommunicationsController = 0xf,
    EncryptionController = 0x10,
    SignalProcessingController = 0x11,
    ProcessingAccelerators = 0x12,
    NonEssentialInstrumentation = 0x13,
    Coprocessor = 0x40,
    UnassignedClass = 0xff,
}

impl From<u8> for PciDeviceClass {
    fn from(code: u8) -> Self {
        use PciDeviceClass::*;
        // 表驱动：把每个已知类码与其枚举值成对登记，线性查表命中即返回。
        // 0xff 是 PCI 规范中的“未分配”类码；任何未登记的码同样落到 UnassignedClass。
        const TABLE: &[(u8, PciDeviceClass)] = &[
            (0x00, UnclassifiedDevice),
            (0x01, MassStorageContorller),
            (0x02, NetWorkContorller),
            (0x03, DisplayContorller),
            (0x04, MultimediaController),
            (0x05, MemoryController),
            (0x06, Bridge),
            (0x07, CommunicationController),
            (0x08, GenericSystemPeripheral),
            (0x09, InputDeviceController),
            (0x0a, DockingStation),
            (0x0b, HartCpu),
            (0x0c, SerialBusController),
            (0x0d, WirelessController),
            (0x0e, IntelligentController),
            (0x0f, SatelliteCommunicationsController),
            (0x10, EncryptionController),
            (0x11, SignalProcessingController),
            (0x12, ProcessingAccelerators),
            (0x13, NonEssentialInstrumentation),
            (0x40, Coprocessor),
            (0xff, UnassignedClass),
        ];
        let mut iter = TABLE.iter();
        loop {
            let Some(&(probe, variant)) = iter.next() else {
                break UnassignedClass;
            };
            if probe == code {
                break variant;
            }
            // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/devices/pci.rs
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PciRangeType {
    ConfigurationSpace,
    IoSpace,
    Memory32,
    Memory64,
}

impl From<u32> for PciRangeType {
    fn from(code: u32) -> Self {
        // 四种合法编码按序排成一张表，用编码当下标取值；越界即为非法编码。
        const KINDS: [PciRangeType; 4] = [
            PciRangeType::ConfigurationSpace,
            PciRangeType::IoSpace,
            PciRangeType::Memory32,
            PciRangeType::Memory64,
        ];
        let Some(kind) = KINDS.get(code as usize) else {
            panic!("Tried to convert invalid range type {}", code)
        };
        *kind
    }
}

/// 负责为 PCI 设备的 BAR 分配 32 位内存地址
pub struct PciMemory32Allocator {
    start: u32,
    end: u32,
}

impl PciMemory32Allocator {
    /// 依据给定 PCI 节点的 ranges 属性，新建一个分配器
    pub fn for_pci_ranges(pci_node: &FdtNode) -> Self {
        // 在所有 ranges 条目中持续记录目前为止最优的 32 位候选窗口
        let mut chosen_addr = 0u32;
        let mut chosen_size = 0u32;
        let entries = pci_node
            .ranges()
            .expect("[PciMemory32Allocator]: ranges not found");
        for entry in entries {
            let hi = entry.child_bus_address_hi;
            let is_prefetchable = hi & 0x4000_0000 != 0;
            let kind = PciRangeType::from((hi & 0x0300_0000) >> 24);
            let bus_addr = entry.child_bus_address as u64;
            let host_phys = entry.parent_bus_address as u64;
            let span = entry.size as u64;
            log::info!(
                "range: {:?} {}prefetchable bus address: {:#018x} host physical address: {:#018x} size: {:#018x}",
                kind,
                if is_prefetchable { "" } else { "non-" },
                bus_addr,
                host_phys,
                span,
            );

            // 即使某段被标记为 64 位范围，也挑选 32 位地址空间内最大的那一段用作 32 位内存；
            // 之所以这样做，是因为 crosvm 目前根本不提供任何 32 位的范围。
            let fits_32bit = bus_addr + span < u32::MAX.into();
            let is_memory = matches!(kind, PciRangeType::Memory32 | PciRangeType::Memory64);
            let larger_than_current = span > chosen_size.into();
            if !is_prefetchable && is_memory && larger_than_current && fits_32bit {
                assert_eq!(bus_addr, host_phys);
                chosen_addr = u32::try_from(host_phys).unwrap();
                chosen_size = u32::try_from(span).unwrap();
            }
        }
        if chosen_size == 0 {
            panic!("No 32-bit PCI memory region found.");
        }

        // 将选定的窗口以读写权限映射进内核地址空间
        let vaddr: VirtAddr = (chosen_addr as usize | Constant::KERNEL_ADDR_SPACE.start).into();
        KVMSPACE.lock().push_area(
            KernVmArea::new(
                vaddr..vaddr + chosen_size as usize,
                KernVmAreaType::MemMappedReg,
                MapPerm::R | MapPerm::W,
            ),
            None,
        );
        Self {
            start: chosen_addr,
            end: chosen_addr + chosen_size,
        }
    }

    /// 为某个 PCI BAR 分配一段 2 的幂大小的 32 位内存区域。
    ///
    /// 区域的对齐与其大小一致，因此 size 必须是 2 的幂。
    pub fn allocate_memory_32(&mut self, size: u32) -> u32 {
        // 对齐到 2 的幂，并按该粒度对齐起始地址，使区域自然对齐
        let rounded = next_power_of_two(size);
        let base = align_up(self.start, rounded);
        let next = base + rounded;
        assert!(next <= self.end);
        self.start = next;
        if self.start > self.end {
            log::warn!("[PciMemAllocator] out of memory, device may not work properly");
        }
        base as u32
    }
}

// Qemu 下 Loongarch 的中断模型说明
// 详见：https://docs.kernel.org/6.2/loongarch/irq-chip-model.html
// ★[借鉴·Chronix] 下 35 行沿用自 Chronix:os/src/devices/pci.rs

pub struct PciManager {
    base_addr: usize,
    pub mem_alloc: PciMemory32Allocator,
    pub root: PciRoot<MmioCam>,
    interrupt_map: Option<PciInterruptMap>,
}

pub struct PciDeviceDescriptor {
    pub func: DeviceFunction,
    pub func_info: DeviceFunctionInfo,
    pub transport: Option<PciTransport>,
    pub ranges: Vec<Range<u32>>,
    /// Legacy INTx route resolved from the host bridge's DT interrupt-map.
    /// None deliberately selects the polling fallback in the block driver.
    pub irq_no: Option<usize>,
}

#[derive(Debug)]
struct PciInterruptMapEntry {
    child_key: Vec<u32>,
    irq_no: usize,
}

/// Parsed PCI INTx routing table.  Device-tree cells remain in host endian;
/// lookup applies `interrupt-map-mask` exactly as required by the binding.
#[derive(Debug)]
struct PciInterruptMap {
    mask: Vec<u32>,
    entries: Vec<PciInterruptMapEntry>,
}

impl PciInterruptMap {
    fn parse(root: &Fdt, pci_node: FdtNode<'_, '_>) -> Option<Self> {
        let mask = read_be_cells(pci_node.property("interrupt-map-mask")?.value)?;
        let child_address_cells = pci_node.cell_sizes().address_cells;

        // PCI INTx has three address cells followed by one interrupt-pin cell.
        // Refuse non-INTx layouts rather than guessing how to form their key.
        if child_address_cells != 3 || mask.len() != child_address_cells + 1 {
            return None;
        }

        let cells = read_be_cells(pci_node.property("interrupt-map")?.value)?;
        let parse_entries = |qemu_pch_single_cell: bool| -> Option<Vec<PciInterruptMapEntry>> {
            let mut entries = Vec::new();
            let mut cursor = 0usize;
            while cursor < cells.len() {
                let child_end = cursor.checked_add(mask.len())?;
                let child_key = cells.get(cursor..child_end)?.to_vec();
                cursor = child_end;

                let parent_phandle = *cells.get(cursor)?;
                cursor += 1;
                let parent = root.find_phandle(parent_phandle)?;
                let is_pch_pic = parent
                    .compatible()
                    .map(|c| c.all().any(|s| s == "loongson,pch-pic-1.0"))
                    .unwrap_or(false);

                // QEMU LoongArch virt 10.0.x emits a legacy one-cell PCH
                // interrupt specifier in the PCI interrupt-map even though the
                // PCH-PIC node declares #interrupt-cells = <2>.  A strict walk
                // consequently consumes the next entry's first zero as flags,
                // loses alignment and silently disables block IRQs.  Retry the
                // known malformed layout only after validating every parent as
                // the PCH-PIC; arbitrary/non-PCH topologies still fail closed.
                let parent_cells = if qemu_pch_single_cell {
                    if !is_pch_pic {
                        return None;
                    }
                    1
                } else {
                    parent.interrupt_cells()?
                };
                if parent_cells == 0 {
                    return None;
                }
                let parent_end = cursor.checked_add(parent_cells)?;
                let parent_spec = cells.get(cursor..parent_end)?;
                cursor = parent_end;

                if is_pch_pic {
                    entries.push(PciInterruptMapEntry {
                        child_key,
                        irq_no: usize::try_from(parent_spec[0]).ok()?,
                    });
                }
            }
            (!entries.is_empty()).then_some(entries)
        };

        let entries = parse_entries(false).or_else(|| parse_entries(true))?;

        Some(Self { mask, entries })
    }

    fn resolve(&self, function: DeviceFunction, interrupt_pin: u8) -> Option<usize> {
        if !(1..=4).contains(&interrupt_pin) {
            return None;
        }

        // PCI phys.hi encodes bus/device/function at bits 23:8.  The remaining
        // address cells are zero for a type-0 function interrupt lookup.
        let key = [
            (u32::from(function.bus) << 16)
                | (u32::from(function.device) << 11)
                | (u32::from(function.function) << 8),
            0,
            0,
            u32::from(interrupt_pin),
        ];
        self.entries
            .iter()
            .find(|entry| {
                entry
                    .child_key
                    .iter()
                    .zip(key.iter())
                    .zip(self.mask.iter())
                    .all(|((&mapped, &actual), &mask)| (mapped & mask) == (actual & mask))
            })
            .map(|entry| entry.irq_no)
    }
}

pub struct PciDeviceDescIter {
    bus_iter: BusDeviceIterator<MmioCam>,
}

impl Iterator for PciDeviceDescIter {
    type Item = PciDeviceDescriptor;

    fn next(&mut self) -> Option<Self::Item> {
        let (func, func_info) = self.bus_iter.next()?;
        Some(PciDeviceDescriptor {
            func,
            func_info,
            transport: None,
            ranges: Vec::new(),
            irq_no: None,
        })
    }
}

impl PciManager {
    pub fn scan_pcie_root(root: &Fdt) -> Option<PciManager> {
        // 找不到 ECAM 兼容的 PCI 主桥节点时直接返回 None
        let node = root.find_compatible(&["pci-host-ecam-generic"])?;

        let reg_entry = node.reg().unwrap().next().unwrap();
        let base_paddr = reg_entry.starting_address as usize;
        let region_len = reg_entry.size.unwrap() as usize;
        let base_vaddr = base_paddr | Constant::KERNEL_ADDR_SPACE.start;
        log::info!(
            "[Device Tree]: found PCI range at [{:#x}, {:#x}]",
            base_paddr,
            base_paddr + region_len
        );
        log::info!(
            "[Device Tree]: mapping {:#x} to {:#x}",
            base_paddr,
            base_vaddr
        );

        // 把整个 ECAM 配置空间映射为可读写的内核 MMIO 区域
        KVMSPACE.lock().push_area(
            KernVmArea::new(
                base_vaddr.into()..(base_vaddr + region_len).into(),
                KernVmAreaType::MemMappedReg,
                MapPerm::R | MapPerm::W,
            ),
            None,
        );

        let allocator = PciMemory32Allocator::for_pci_ranges(&node);
        let interrupt_map = PciInterruptMap::parse(root, node);
        let cam = unsafe { MmioCam::new(base_vaddr as *mut u8, Cam::Ecam) };
        Some(Self {
            base_addr: base_vaddr,
            mem_alloc: allocator,
            root: PciRoot::new(cam),
            interrupt_map,
        })
    }

    pub fn enumerate_devices(&self) -> PciDeviceDescIter {
        PciDeviceDescIter {
            bus_iter: self.root.enumerate_bus(0),
        }
    }

    /// 为设备分配 BAR 内存并创建对应的 transport
    pub fn init_device(&mut self, device: &mut PciDeviceDescriptor) -> Result<(), ()> {
        let dev_func = device.func;

        // 逐个遍历 BAR，为内存型 BAR 在 32 位窗口内分配地址并回写
        for (bar_idx, bar) in self.root.bars(dev_func).unwrap().into_iter().enumerate() {
            let Some(bar) = bar else { continue };
            log::info!("BAR {}: {}", bar_idx, bar);
            let BarInfo::Memory {
                address_type, size, ..
            } = bar
            else {
                continue;
            };
            // 不支持的内存 BAR 宽度直接判为失败（与 size 是否为 0 无关）
            if !matches!(
                address_type,
                MemoryBarType::Width32 | MemoryBarType::Width64
            ) {
                log::warn!("Memory BAR address type {:?} not supported.", address_type);
                return Err(());
            }
            // size 为 0 表示该 BAR 未实际占用空间，跳过分配
            if size == 0 {
                continue;
            }
            // Width32 与 Width64 共享同一套 32 位分配逻辑，仅回写宽度不同
            let allocated = self.mem_alloc.allocate_memory_32(size);
            log::info!("Allocated address: {:#x}", allocated);
            if matches!(address_type, MemoryBarType::Width32) {
                self.root
                    .set_bar_32(dev_func, bar_idx as u8, allocated as u32);
            } else {
                self.root
                    .set_bar_64(dev_func, bar_idx as u8, allocated as u64);
            }
            device.ranges.push(allocated..allocated + size);
        }

        // 打开 IO / 内存 / 总线主控，让设备可被访问
        self.root.set_command(
            dev_func,
            Command::IO_SPACE | Command::MEMORY_SPACE | Command::BUS_MASTER,
        );
        let (stat, cmd) = self.root.get_status_command(dev_func);
        log::info!(
            "Allocated BARs and enabled device, status {:?} command {:?}",
            stat,
            cmd
        );

        let mut pci_transport =
            PciTransport::new::<VirtioHal, _>(&mut self.root, dev_func).map_err(|_| ())?;
        log::info!(
            "Detected virtio PCI device with device type {:?}, features {:#018x}",
            pci_transport.device_type(),
            pci_transport.read_device_features(),
        );
        // Phase one wires only virtio-blk.  Do not advertise an IRQ route to
        // another transport until its driver has a matching hard-IRQ handler.
        device.irq_no = match pci_transport.device_type() {
            virtio_drivers::transport::DeviceType::Block => self.resolve_legacy_irq(dev_func),
            _ => None,
        };
        device.transport = Some(pci_transport);
        Ok(())
    }

    fn resolve_legacy_irq(&self, function: DeviceFunction) -> Option<usize> {
        let interrupt_pin = self.read_interrupt_pin(function)?;
        let irq_no = self
            .interrupt_map
            .as_ref()?
            .resolve(function, interrupt_pin)?;
        log::info!(
            "PCI {} INT{} routed to external IRQ {}",
            function,
            interrupt_pin,
            irq_no
        );
        #[cfg(feature = "perfdiag")]
        hal::println!(
            "[perf:pci-intx] bdf={} pin={} irq={} mode=interrupt",
            function,
            interrupt_pin,
            irq_no
        );
        Some(irq_no)
    }

    /// Read the standard PCI Interrupt Pin byte at configuration offset 0x3d.
    /// ECAM is already mapped for the lifetime of PciManager.
    fn read_interrupt_pin(&self, function: DeviceFunction) -> Option<u8> {
        let offset = Cam::Ecam.cam_offset(function, 0x3c) as usize;
        let line_pin = unsafe { ((self.base_addr + offset) as *const u32).read_volatile() };
        let pin = ((line_pin >> 8) & 0xff) as u8;
        (1..=4).contains(&pin).then_some(pin)
    }
}

/// 把 `val` 向上取整到 `align` 的整数倍（`align` 必须是 2 的幂）。
const fn align_up(val: u32, align: u32) -> u32 {
    ((val - 1) | (align - 1)) + 1
}

/// 返回不小于 `n` 的最小 2 的幂；`n == 0` 时约定返回 1。
pub const fn next_power_of_two(mut n: u32) -> u32 {
    match n {
        0 => 1,
        _ => {
            // 经典的位填充：把最高有效位之下的所有位都置 1，再加 1 进位。
            // 用一张倍增的移位量表驱动同一条 `n |= n >> shift` 语句，逐位铺满。
            n -= 1;
            const SHIFTS: [u32; 5] = [1, 2, 4, 8, 16];
            let mut idx = 0;
            while idx < SHIFTS.len() {
                n |= n >> SHIFTS[idx];
                idx += 1;
            }
            n + 1
        }
    }
}

fn read_be_cells(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.len() % core::mem::size_of::<u32>() != 0 {
        return None;
    }
    let mut cells = Vec::with_capacity(bytes.len() / core::mem::size_of::<u32>());
    for bytes in bytes.chunks_exact(core::mem::size_of::<u32>()) {
        cells.push(u32::from_be_bytes(bytes.try_into().ok()?));
    }
    Some(cells)
}
