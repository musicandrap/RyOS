use fdt::Fdt;
use hal::constant::{Constant, ConstantsHal};

pub struct PLIC {
    /// PLIC 寄存器映射的起始物理地址
    pub mmio_base: usize,
    /// PLIC 寄存器映射占用的字节数
    pub mmio_size: usize,
}

impl PLIC {
    pub fn new(mmio_base: usize, mmio_size: usize) -> PLIC {
        PLIC {
            mmio_base,
            mmio_size,
        }
    }

    /// 由物理基址换算出可直接解引用的 PLIC 寄存器块指针。
    #[inline]
    fn regs(&self) -> *mut plic::Plic {
        (self.mmio_base + Constant::KERNEL_ADDR_SPACE.start) as *mut plic::Plic
    }

    pub fn enable_irq(&self, irq: usize, ctx_id: usize) {
        let plic_ptr = self.regs();

        // 包装中断源与上下文，随后依次配置阈值、使能位与优先级
        let source = PLICSrcWrapper::new(irq);
        let context = PLICCtxWrapper::new(ctx_id);

        // 注意：以下三步的先后次序与硬件语义相关，保持不变
        unsafe { (*plic_ptr).set_threshold(context, 0) };
        unsafe { (*plic_ptr).enable(source, context) };
        unsafe { (*plic_ptr).set_priority(source, 6) };
    }

    /// 取出当前优先级最高的待处理中断对应的 IRQ 编号
    pub fn claim_irq(&self, ctx_id: usize) -> Option<usize> {
        let plic_ptr = self.regs();
        let context = PLICCtxWrapper::new(ctx_id);

        let claimed = unsafe { (*plic_ptr).claim(context) };
        claimed.map(|value| value.get() as usize)
    }

    pub fn complete_irq(&self, irq: usize, ctx_id: usize) {
        let plic_ptr = self.regs();
        let source = PLICSrcWrapper::new(irq);
        let context = PLICCtxWrapper::new(ctx_id);
        unsafe { (*plic_ptr).complete(context, source) };
    }
}

/// 从设备树中探测 PLIC，正常情况下一定能找到
pub fn scan_plic_device(root: &Fdt) -> Option<PLIC> {
    let Some(node) = root.find_compatible(&["riscv,plic0", "sifive,plic-1.0.0"]) else {
        log::error!("[PLIC probe] faild to find plic");
        return None;
    };
    let reg_entry = node.reg().unwrap().next().unwrap();
    let mmio_base = reg_entry.starting_address as usize;
    let mmio_size = reg_entry.size.unwrap();
    log::info!("plic base_address:{mmio_base:#x}, size:{mmio_size:#x}");
    Some(PLIC::new(mmio_base, mmio_size))
}

/// 把裸 IRQ 号适配为 `plic` crate 所需的 [`plic::InterruptSource`]。
// ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/devices/plic.rs
#[derive(Debug, Clone, Copy)]
struct PLICSrcWrapper {
    irq: usize,
}

impl PLICSrcWrapper {
    fn new(irq: usize) -> Self {
        Self { irq }
    }
}

impl plic::InterruptSource for PLICSrcWrapper {
    fn id(self) -> core::num::NonZeroU32 {
        let raw = self.irq as u32;
        core::num::NonZeroU32::try_from(raw).unwrap()
    }
}

/// 把 hart 上下文编号适配为 `plic` crate 所需的 [`plic::HartContext`]。
// ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/devices/plic.rs
#[derive(Debug, Clone, Copy)]
struct PLICCtxWrapper {
    ctx: usize,
}

impl PLICCtxWrapper {
    fn new(ctx: usize) -> Self {
        Self { ctx }
    }
}

impl plic::HartContext for PLICCtxWrapper {
    fn index(self) -> usize {
        self.ctx
    }
}
