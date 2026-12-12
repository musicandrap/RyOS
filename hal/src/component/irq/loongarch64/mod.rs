// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/irq/loongarch64/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
mod platic;

use fdt::Fdt;
pub use platic::*;

mod eiointc;

pub use eiointc::*;

use crate::mapper::MmioMapperHal;

use super::IrqCtrlHal;

pub struct IrqCtrl {
    platic: Platic,
}

impl IrqCtrlHal for IrqCtrl {
    fn from_dt(root: &Fdt, mmio: impl MmioMapperHal) -> Option<Self> {
        let platic = root.find_compatible(&["loongson,pch-pic-1.0"])?;
        Eiointc::init();
        let platic_region = platic.reg()?.next()?;
        let start = platic_region.starting_address as usize;
        let size = platic_region.size?;
        let vregion = mmio.map_mmio_area(start..start + size);
        let platic = Platic::new(vregion.start);
        platic.write_w(Platic::INT_POLARITY, 0x0);
        platic.write_w(Platic::INT_POLARITY + 4, 0x0);
        platic.write_w(Platic::INTEDGE, 0x0);
        platic.write_w(Platic::INTEDGE + 4, 0x0);
        Some(Self { platic })
    }

    fn enable_irq(&self, no: usize, _ctx_id: usize) {
        if no >= 256 {
            log::warn!("[IrqCtrl] invalid EIO irq_no: {no}");
            return;
        }
        Eiointc::enable_irq(no);
        if no >= 64 {
            return;
        }
        let bank = (no >> 5) * core::mem::size_of::<u32>();
        let bit = no & 31;
        // Drop a stale latched cause before unmasking this PCH source.
        self.platic.write_w(Platic::INTCLR + bank, 1u32 << bit);
        let mut mask = self.platic.read_w(Platic::INT_MASK + bank);
        mask &= !(1u32 << bit);
        self.platic.write_w(Platic::INT_MASK + bank, mask);
        self.platic.write_b(Platic::HTMSI_VECTOR0 + no, no as u8);
    }

    fn disable_irq(&self, no: usize, _ctx_id: usize) {
        if no >= 256 {
            log::warn!("[IrqCtrl] invalid EIO irq_no: {no}");
            return;
        }
        Eiointc::disable_irq(no);
        if no >= 64 {
            return;
        }
        let bank = (no >> 5) * core::mem::size_of::<u32>();
        let bit = no & 31;
        let mut mask = self.platic.read_w(Platic::INT_MASK + bank);
        mask |= 1u32 << bit;
        self.platic.write_w(Platic::INT_MASK + bank, mask);
    }

    fn claim_irq(&self, _ctx_id: usize) -> Option<usize> {
        Eiointc::claim_irq()
    }

    fn complete_irq(&self, no: usize, _ctx_id: usize) {
        if no < 64 {
            let bank = (no >> 5) * core::mem::size_of::<u32>();
            let bit = no & 31;
            // PCH edge causes are W1C.  Level sources are deasserted by the
            // device handler and must not be cleared as if they were edges.
            let edge = self.platic.read_w(Platic::INTEDGE + bank);
            if edge & (1u32 << bit) != 0 {
                self.platic.write_w(Platic::INTCLR + bank, 1u32 << bit);
            }
        }
        Eiointc::complete_irq(no);
    }
}
