use bitfield_struct::bitfield;
use bitflags::bitflags;

/// 不管返回的响应合法与否，DWC_mobile_storage 在响应到达后都会把 RINTSTS
/// 里的 command_done 拉高。短响应只落在 Response Register0 中；遇到长响应
/// 时，0x30/0x34/0x38/0x3C 这四个响应寄存器会被全部占满。长响应里最高有效
/// 位对应 Response3 的 bit31，最低有效位对应 Response0 的 bit0。
#[bitfield(u32)]
pub struct CMD {
    #[bits(6)]
    pub cmd_index: usize,
    pub response_expected: bool,
    pub response_length: bool, // 取 false 即 4B 短响应，取 true 即 16B 长响应
    check_response_crc: bool,
    pub data_expected: bool,
    pub read_write: bool,
    pub transfer_mode: bool,
    send_auto_stop: bool,
    wait_prvdata_complete: bool,
    stop_abort_cmd: bool,
    send_initialization: bool,
    #[bits(5)]
    card_number: usize,
    pub update_clock_register_only: bool,
    read_ceata_device: bool,
    ccs_expected: bool,
    enable_boot: bool,
    expect_boot_ack: bool,
    disable_boot: bool,
    boot_mode: bool,
    volt_switch: bool,
    use_hold_reg: bool,
    _reserved: bool,
    start_cmd: bool,
}

impl CMD {
    pub fn offset() -> usize {
        0x2c
    }

    pub fn no_data_cmd(slot_id: usize, opcode: usize) -> Self {
        // 不带数据阶段的命令：选定卡槽与操作码，并要求等待上一笔数据完成。
        CMD::new()
            .with_cmd_index(opcode)
            .with_card_number(slot_id)
            .with_response_expected(true)
            .with_check_response_crc(true) // 非必需
            .with_wait_prvdata_complete(true) // 非必需
            .with_use_hold_reg(true) // TODO: 各模式下的合适取值有待核实
            .with_start_cmd(true)
    }

    pub fn no_data_cmd_no_crc(slot_id: usize, opcode: usize) -> Self {
        CMD::no_data_cmd(slot_id, opcode).with_check_response_crc(false)
    }

    pub fn data_cmd(slot_id: usize, opcode: usize) -> Self {
        // 在 no_data_cmd 的基础上额外打开 data_expected，用于带数据传输的命令。
        CMD::new()
            .with_cmd_index(opcode)
            .with_card_number(slot_id)
            .with_data_expected(true)
            .with_response_expected(true)
            .with_check_response_crc(true) // 非必需
            .with_wait_prvdata_complete(true) // 非必需
            .with_use_hold_reg(true) // TODO: 各模式下的合适取值有待核实
            .with_start_cmd(true)
    }

    /// 提醒：更新时钟寄存器这一动作同样会置位 start_cmd，不过它结束时
    /// DWC_mobile_storage 不会给出 command_done 信号。
    pub fn clock_cmd() -> Self {
        CMD::new()
            .with_start_cmd(true)
            .with_wait_prvdata_complete(true)
            .with_update_clock_register_only(true)
    }

    pub fn reset_cmd0(slot_id: usize) -> Self {
        CMD::no_data_cmd(slot_id, 0).with_send_initialization(true)
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
    }
    pub fn can_send_cmd(&self) -> bool {
        !self.start_cmd()
    }
}

bitflags! {
    pub struct RINSTS_int_status: u16 {
        const Cd = 1 << 0;
        const RE = 1 << 1;
        const CD = 1 << 2; // 命令执行完毕
        // ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
        const DtO = 1 << 3;
        const TxDR = 1 << 4;
        const RxDR = 1 << 5;
        const RCRC = 1 << 6;
        const DCRC = 1 << 7;
        const RTO = 1 << 8;
        const DRTO = 1 << 9;
        const HTO = 1 << 10;
        const FRUN = 1 << 11;
        const HLE = 1 << 12;
        const SBE = 1 << 13;
        const ACD = 1 << 14;
        const EBE = 1 << 15;
    }
}

/// 这些位采用写 1 清零的方式：往某位写 1 即清掉对应状态，写 0 则该位维持不变。
/// 不论中断是否被屏蔽，相应状态都会照常记录下来。
// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct RINSTS {
    int_status: u16,
    sdiojinterrupt: u16,
}

impl RINSTS {
    pub fn offset() -> usize {
        0x44
    }

    /// 把低 16 位中断状态解码成位标志集合，供下面各查询方法共用。
    pub fn status(&self) -> RINSTS_int_status {
        RINSTS_int_status::from_bits_truncate(self.int_status())
    }

    /// 判断某个状态位是否被置起。
    fn has(&self, flag: RINSTS_int_status) -> bool {
        self.status().contains(flag)
    }

    pub fn command_done(&self) -> bool {
        self.has(RINSTS_int_status::CD)
    }
    pub fn data_transfer_over(&self) -> bool {
        self.has(RINSTS_int_status::DtO)
    }
    pub fn receive_data_request(&self) -> bool {
        self.has(RINSTS_int_status::RxDR)
    }
    pub fn transmit_data_request(&self) -> bool {
        self.has(RINSTS_int_status::TxDR)
    }
    pub fn command_conflict(&self) -> bool {
        self.has(RINSTS_int_status::HLE)
    }
    pub fn no_error(&self) -> bool {
        // 只要响应超时、响应 CRC 出错、响应错误这几类标志中有一个置位即视为出错
        let err_flags = RINSTS_int_status::RTO
            | RINSTS_int_status::DCRC
            | RINSTS_int_status::RE
            | RINSTS_int_status::DRTO
            | RINSTS_int_status::SBE
            | RINSTS_int_status::EBE;
        !self.status().intersects(err_flags)
        // ★[借鉴·Chronix] 下 29 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
    }
}

#[bitfield(u32)]
pub struct CMDARG {
    bits: u32,
}

impl CMDARG {
    pub fn empty() -> Self {
        CMDARG::new()
    }
    pub fn offset() -> usize {
        0x28
    }
}

#[bitfield(u128)]
pub struct RESP {
    resp0: u32,
    resp1: u32,
    resp2: u32,
    resp3: u32,
}

impl RESP {
    pub fn offset() -> usize {
        0x30
    }
    pub fn resp(&self, slot: usize) -> u32 {
        // 借助 resps() 数组按下标取值，越界即视为不可达。
        *self.resps().get(slot).unwrap_or_else(|| unreachable!())
    }
    pub fn resps(&self) -> [u32; 4] {
        [self.resp0(), self.resp1(), self.resp2(), self.resp3()]
    }
    pub fn resps_u128(&self) -> u128 {
        // 从最高位的 resp3 起依次左移 32 位拼入，最终 resp0 落在最低 32 位。
        let words = self.resps();
        let mut combined: u128 = 0;
        for &w in words.iter().rev() {
            combined = (combined << 32) | u128::from(w);
        }
        combined
    }

    /// 取出 OCR 寄存器当前的内容
    pub fn ocr(&self) -> u32 {
        self.resp0()
    }
}

/// 控制器主控制寄存器
// ★[借鉴·Chronix] 下 32 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct CTRL {
    controller_reset: bool,
    pub fifo_reset: bool,
    pub dma_reset: bool,
    _reserved0: bool,
    int_enable: bool,
    pub dma_enable: bool,
    read_wait: bool,
    send_irq_response: bool,
    abort_read_data: bool,
    send_ccsd: bool,
    send_auto_stop_ccsd: bool,
    ceata_device_interrupt_statue: bool,
    #[bits(4)]
    _reserved1: u8,
    #[bits(4)]
    card_voltage_a: usize,
    #[bits(4)]
    card_voltage_b: usize,
    enable_od_pullup: bool,
    pub use_internal_dmac: bool,
    #[bits(6)]
    _reserved2: u8,
}

impl CTRL {
    pub fn offset() -> usize {
        0x00
    }
}

/// 供电开关寄存器
// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct PWREN {
    #[bits(30)]
    pub power_enable: usize,
    #[bits(2)]
    _reserved: usize,
}

impl PWREN {
    pub fn offset() -> usize {
        0x04
    }
}

/// 时钟分频配置寄存器
///
/// 实际分频倍数等于 2*n：写 0 对应 2*0=0（即旁路、时钟直通），写 1 对应
/// 2*1=2，写 0xff 对应 2*255=510，其余值以此类推。
// ★[借鉴·Chronix] 下 23 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct CLKDIV {
    pub clk_divider0: u8,
    clk_divider1: u8,
    clk_divider2: u8,
    clk_divider3: u8,
}

impl CLKDIV {
    pub fn offset() -> usize {
        0x08
    }

    pub fn clks(&self) -> [u8; 4] {
        [
            self.clk_divider0(),
            self.clk_divider1(),
            self.clk_divider2(),
            self.clk_divider3(),
        ]
    }
}

/// SD 时钟来源选择寄存器
///
/// 至多可为 16 张 SD 卡各自挑选分频源，每卡占用 2 个比特。比如 bits[1:0]
/// 归 card-0 使用，依据该字段把 clock divider[3:0] 的输出在内部接到
/// cclk_out[15:0] 上：值 00 走分频器 0，值 01 走分频器 1。
// ★[借鉴·Chronix] 下 40 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct CLKSRC {
    clk_src: u32,
}

impl CLKSRC {
    pub fn offset() -> usize {
        0x0C
    }
}

#[bitfield(u32)]
pub struct CLKENA {
    pub cclk_enable: u16,
    cclk_low_power: u16,
}

impl CLKENA {
    pub fn offset() -> usize {
        0x10
    }
}

#[bitfield(u32)]
pub struct CTYPE {
    card_width4: u16,
    card_width8: u16,
}

#[derive(Debug)]
pub enum CtypeCardWidth {
    Width8,
    Width4,
    Width1,
}

impl CTYPE {
    pub fn offset() -> usize {
        0x18
    }
    pub fn set_card_width(slot: usize, bus_width: CtypeCardWidth) -> CTYPE {
        debug_assert!(slot < 16); // 编号达到 16 及以上不被支持
        let reg = CTYPE::new();
        let mask = 1 << slot;
        match bus_width {
            CtypeCardWidth::Width8 => reg.with_card_width8(mask),
            CtypeCardWidth::Width4 => reg.with_card_width4(mask),
            CtypeCardWidth::Width1 => reg,
        }
    }
    pub fn card_width(&self, slot: usize) -> CtypeCardWidth {
        // width8 优先级高于 width4；两者都未置位则按 1-bit 总线处理。
        let mask = 1 << slot;
        if self.card_width8() & mask != 0 {
            CtypeCardWidth::Width8
        } else if self.card_width4() & mask != 0 {
            CtypeCardWidth::Width4
        } else {
            CtypeCardWidth::Width1
        }
    }
}

/// 数据块尺寸寄存器
// ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct BLKSIZ {
    #[bits(16)]
    pub block_size: usize,
    _reserved: u16,
}

impl BLKSIZ {
    pub fn offset() -> usize {
        0x1C
    }
}

/// 传输字节数寄存器
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct BYTCNT {
    #[bits(32)]
    pub byte_count: usize,
}

impl BYTCNT {
    pub fn offset() -> usize {
        0x20
    }
}

/// 控制器运行状态寄存器
// ★[借鉴·Chronix] 下 25 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct STATUS {
    pub fifo_rx_watermark: bool,
    fifo_tx_watermark: bool,
    fifo_empty: bool,
    pub fifo_full: bool,
    #[bits(4)]
    command_fsm_state: usize,
    data_3_status: bool,
    pub data_busy: bool,
    data_state_mc_busy: bool,
    #[bits(6)]
    pub response_index: usize,
    #[bits(13)]
    pub fifo_count: usize,
    dma_ack: bool,
    dma_req: bool,
}

impl STATUS {
    pub fn offset() -> usize {
        0x48
    }
}

/// 插卡侦测寄存器
// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct CDETECT {
    #[bits(30)]
    pub card_detect_n: usize,
    #[bits(2)]
    _reserved: u8,
}

impl CDETECT {
    pub fn offset() -> usize {
        0x50
    }
}

/// 总线工作模式寄存器
// ★[借鉴·Chronix] 下 19 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct BMOD {
    pub software_reset: bool,
    fixed_burst: bool,
    #[bits(5)]
    descriptor_skip_length: usize,
    pub idmac_enable: bool,
    #[bits(3)]
    burst_length: usize,
    #[bits(21)]
    _reserved: u32,
}

impl BMOD {
    pub fn offset() -> usize {
        0x80
    }
}

/// 描述符链表基址的低 32 位寄存器（只在 64 位模式下生效）
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct DBADDRL {
    #[bits(32)]
    pub addr: usize,
}

impl DBADDRL {
    pub fn offset() -> usize {
        0x88
    }
}

/// 描述符链表基址的高 32 位寄存器（只在 64 位模式下生效）
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct DBADDRU {
    #[bits(32)]
    pub addr: usize,
}

impl DBADDRU {
    pub fn offset() -> usize {
        0x8C
    }
}

/// 片内 DMAC 状态寄存器（读写均可）
// ★[借鉴·Chronix] 下 26 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct IDSTS {
    pub transmit_interrupt: bool,
    pub receive_interrupt: bool,
    pub fatal_bus_error: bool,
    _reserved0: bool,
    descriptor_unavailable: bool,
    card_error_summary: bool,
    #[bits(2)]
    _reserved1: usize,
    normal_interrupt_summary: bool,
    abnormal_interrupt_summary: bool,
    #[bits(3)]
    fatal_bus_error_code: usize,
    #[bits(4)]
    dmac_fsm_state: usize,
    #[bits(15)]
    _reserved2: usize,
}

impl IDSTS {
    pub fn offset() -> usize {
        0x90
    }
}

/// 主机端当前描述符地址的低 32 位寄存器（仅可读）
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct DSCADDRL {
    #[bits(32)]
    pub addr: usize,
}

impl DSCADDRL {
    pub fn offset() -> usize {
        0x98
    }
}

/// 主机端当前描述符地址的高 32 位寄存器（仅可读）
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct DSCADDRU {
    #[bits(32)]
    pub addr: usize,
}

impl DSCADDRU {
    pub fn offset() -> usize {
        0x9C
    }
}

/// 当前缓冲区描述符地址低位部分寄存器（仅可读）
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct BUFADDRL {
    #[bits(32)]
    pub addr: usize,
}

impl BUFADDRL {
    pub fn offset() -> usize {
        0xA0
    }
}

/// 当前缓冲区描述符地址高位部分寄存器（仅可读）
// ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/drivers/block/mmc/register.rs
#[bitfield(u32)]
pub struct BUFADDRU {
    #[bits(32)]
    pub addr: usize,
}

impl BUFADDRU {
    pub fn offset() -> usize {
        0xA0
    }
}

/// SD 卡片上的 CID（卡识别）寄存器
#[bitfield(u128)]
pub struct CID {
    #[bits(1)]
    _reserved0: u32,
    #[bits(7)]
    crc7: u8,
    #[bits(12)]
    pub date: usize, // 制造日期
    #[bits(4)]
    _reserved1: u32,
    #[bits(32)]
    pub serial: usize, // 卡序列号
    #[bits(8)]
    pub hwrev: usize, // 硬件版本号
    #[bits(40)]
    pub name: usize, // 产品型号名
    #[bits(16)]
    pub oemid: usize, // OEM/应用标识
    #[bits(8)]
    pub manfid: usize, // 厂商 ID
}
