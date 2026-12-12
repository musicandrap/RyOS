// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/irq/loongarch64/platic.rs —— 原样保留 / 仅微调,特此声明并致谢。
/// Platform Interrupt Contorller
pub struct Platic {
    /// virtual address
    mmio_vbase: usize,
}

impl Platic {
    pub const INT_MASK: usize = 0x020;
    pub const INTEDGE: usize = 0x060;
    pub const INTCLR: usize = 0x080;
    pub const HTMSI_VECTOR0: usize = 0x200;
    pub const INT_POLARITY: usize = 0x3e0;

    pub fn new(mmio_vbase: usize) -> Self {
        Self { mmio_vbase }
    }

    pub fn write_b(&self, offset: usize, val: u8) {
        unsafe {
            ((self.mmio_vbase + offset) as *mut u8).write_volatile(val);
        }
    }

    pub fn write_w(&self, offset: usize, val: u32) {
        unsafe {
            ((self.mmio_vbase + offset) as *mut u32).write_volatile(val);
        }
    }

    pub fn read_w(&self, offset: usize) -> u32 {
        unsafe { ((self.mmio_vbase + offset) as *mut u32).read_volatile() }
    }
}
