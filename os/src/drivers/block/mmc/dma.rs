// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/drivers/block/mmc/dma.rs
use bitfield_struct::bitfield;

#[bitfield(u32)]
pub struct DES0 {
    _reserved0: bool,
    disable_interrupt_on_completion: bool,
    last_decriptor: bool,
    first_descriptor: bool,
    second_address_chained: bool,
    end_of_ring: bool,
    #[bits(24)]
    _reserved1: usize,
    card_error_summary: bool,

    // 该描述符当前归卡（DMAC）所有
    own: bool,
}
#[bitfield(u32)]
pub struct DES1 {
    #[bits(13)]
    buffer_1_size: usize,
    #[bits(13)]
    buffer_2_size: usize,
    #[bits(6)]
    _reserved0: usize,
}
#[bitfield(u32)]
pub struct DES2 {
    #[bits(32)]
    pub buffer_addr1: usize,
}
#[bitfield(u32)]
pub struct DES3 {
    #[bits(32)]
    pub buffer_addr2: usize,
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct Descriptor {
    pub des0: DES0,
    pub des1: DES1,
    pub des2: DES2,
    pub des3: DES3,
}
