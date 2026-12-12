//! 多媒体卡（MMC/SD）驱动

mod dma;
mod register;

use core::mem;

use alloc::sync::Arc;
use alloc::vec;
use alloc::{string::ToString, vec::Vec};
use hal::addr::PhysPageNumHal;
use hal::allocator::FrameAllocatorTrackerExt;
use hal::constant::{Constant, ConstantsHal};

use crate::config::BLOCK_SIZE;
use crate::devices::buffer_cache::BufferCache;
use crate::devices::{BlockDevice, Device, DeviceType};
use crate::drivers::block::mmc::dma::Descriptor;
use crate::drivers::block::mmc::register::{
    CtypeCardWidth, BLKSIZ, BMOD, BYTCNT, CDETECT, CID, CLKDIV, CLKENA, CMD, CMDARG, CTRL, CTYPE,
    DBADDRL, DBADDRU, IDSTS, PWREN, RESP, RINSTS, STATUS,
};
use crate::mm::allocator::FrameAllocator;
use crate::sync::mutex::SpinNoIrqLock;
use crate::{
    devices::{mmio::MmioDeviceDescripter, DevMajor, DeviceId, DeviceInfo},
    mm::FrameTracker,
};

/// 基于 Synopsys DesignWare MSHC（dw_mshc）控制器的 MMC/SD 块设备
pub struct MMCBlock {
    /// 设备元信息（含 MMIO 区间）
    meta: DeviceInfo,
    /// 当前 PIO 模式下数据 FIFO 的字节偏移游标
    fifo_offset: SpinNoIrqLock<usize>,
    /// 持有为 DMA 描述符表/缓冲分配的物理页，防止被回收
    frames: SpinNoIrqLock<Vec<FrameTracker>>,
}

unsafe impl Send for MMCBlock {}
unsafe impl Sync for MMCBlock {}

impl Device for MMCBlock {
    fn meta(&self) -> &DeviceInfo {
        &self.meta
    }

    fn init(&self) {
        self.card_init();
    }

    fn handle_irq(&self) {
        // 暂未实现
        // ★[借鉴·Chronix] 下 23 行沿用自 Chronix:os/src/drivers/block/mmc/mod.rs
    }

    fn as_blk(self: Arc<Self>) -> Option<Arc<dyn BlockDevice>> {
        Some(self)
    }
}

impl BlockDevice for MMCBlock {
    fn size(&self) -> u64 {
        16 * 1000 * 1000 * 1000
    }

    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn buffer_cache(&self) -> Option<Arc<BufferCache>> {
        None
    }

    fn direct_read_block(&self, block_id: usize, buf: &mut [u8]) {
        assert!(buf.len() == BLOCK_SIZE);

        // 把字节缓冲区按机器字宽重新切片，便于按字读写 FIFO
        let word_view: &mut [usize] = unsafe {
            let n_words = buf.len() / mem::size_of::<usize>();
            core::slice::from_raw_parts_mut(buf.as_ptr() as *mut usize, n_words)
        };
        log::debug!("reading block {}", block_id);
        // 单块读取：CMD17
        self.set_size(512, 512);
        let argument = CMDARG::from(block_id as u32);
        let command = CMD::data_cmd(0, 17); // TODO: 卡号暂时硬编码为 0
        self.send_cmd(command, argument, Some(word_view), true)
            .expect("Error sending command");
    }

    fn direct_write_block(&self, block_id: usize, buf: &[u8]) {
        assert!(buf.len() == BLOCK_SIZE);

        // 单块写入需要可变切片；缓冲区由上层保证独占，故 transmute 去常量化
        #[allow(mutable_transmutes)]
        let word_view = unsafe { core::mem::transmute(buf) };
        log::debug!("writing block {}", block_id);
        self.set_size(512, 512);
        // 单块写取：CMD24
        let command = CMD::data_cmd(0, 24).with_read_write(true); // TODO: 卡号暂时硬编码为 0
        let argument = CMDARG::from(block_id as u32);
        self.send_cmd(command, argument, Some(word_view), false)
            .expect("Error sending command");
    }
}

impl MMCBlock {
    /// 由 MMIO 设备描述符构造一个未初始化的 MMC 块设备实例
    pub fn new(mmio_dev: MmioDeviceDescripter) -> Self {
        let meta = DeviceInfo {
            dev_id: DeviceId {
                major: DevMajor::Block,
                minor: 3,
            },
            name: "snps,dw_mshc".to_string(),
            need_mapping: true,
            mmio_ranges: vec![mmio_dev.mmio_region],
            irq_no: None,
            dtype: DeviceType::Block,
        };
        Self {
            meta,
            fifo_offset: SpinNoIrqLock::new(0x660),
            frames: SpinNoIrqLock::new(Vec::new()),
        }
    }

    /// 上电初始化：探测卡、走 SD 初始化流程并做一次试读
    // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/drivers/block/mmc/mod.rs
    pub fn card_init(&self) {
        log::info!("[MMC] start to init sdio");
        log::info!("[MMC] Card detect: {:b}", self.card_detect());
        log::info!(
            "[MMC] Power enable: {:b}",
            self.power_enable().power_enable()
        );
        log::info!(
            "[MMC] Clock enable: {:b}",
            self.clock_enable().cclk_enable()
        );
        log::info!("[MMC] Card0 width: {:?}", self.card_width(0));
        log::info!("Control register: {:?}", self.control_reg());
        log::info!("DMA enabled: {}", self.dma_enabled());
        log::info!(
            "Descriptor base address: {:x}",
            self.descriptor_base_address()
        );

        let card_idx = 0;
        // 0xAA 为校验图案，参见 https://elixir.bootlin.com/linux/v6.4-rc7/source/drivers/mmc/core/sd_ops.c#L162
        const TEST_PATTERN: u32 = 0xAA;

        // 打印当前时钟分频配置
        log::info!("Read clock divider");
        let clkdiv = unsafe {
            (self.virt_base_addr() as *mut CLKDIV)
                .byte_add(CLKDIV::offset())
                .read_volatile()
        };
        log::info!("Clock divider: {:?}", clkdiv.clks());

        // 控制器复位序列：时钟 -> FIFO -> 总线位宽 -> 关闭 DMA
        self.reset_clock();
        self.reset_fifo();
        self.set_controller_bus_width(card_idx, CtypeCardWidth::Width1);
        self.set_dma(false); // 关闭 DMA
        log::info!("Control register: {:?}", self.control_reg());

        // CMD0：软复位卡
        let command = CMD::reset_cmd0(0);
        self.send_cmd(command, CMDARG::empty(), None, false);

        // CMD8：电压区间协商兼 SDHC 2.0 探测
        log::info!("Voltage Check");
        let command = CMD::no_data_cmd(card_idx, 8);
        let argument = CMDARG::from((1 << 8) | TEST_PATTERN);
        let response = self
            .send_cmd(command, argument, None, false)
            .expect("Error sending command");
        // 回显图案不匹配说明该卡不可用
        if (response.resp(0) & TEST_PATTERN) == 0 {
            log::warn!("Card {} unusable", card_idx);
        }

        // 卡有响应则视为 SD 卡

        // 反复发送 ACMD41 直到卡完成上电
        loop {
            // ACMD 必须以一条 CMD55 引导
            let command = CMD::no_data_cmd(card_idx, 55);
            self.send_cmd(command, CMDARG::empty(), None, false);
            // ACMD41：设计上其 CRC 字段固定为全 1
            let command = CMD::no_data_cmd_no_crc(card_idx, 41);
            let argument = CMDARG::from((1 << 30) | (1 << 24) | 0xFF8000);
            if let Some(response) = self.send_cmd(command, argument, None, false) {
                // OCR bit31 置位表示掉电忙位已清，上电完成
                if response.ocr() & (1 << 31) != 0 {
                    log::info!("Card {} powered up", card_idx);
                    if response.ocr() & (1 << 30) != 0 {
                        log::info!("Card {} is high capacity", card_idx);
                    }
                    break;
                }
            }
            spin(100000); // 退避片刻再轮询
        }

        // CMD2：拉取 128 位 CID（R2 长响应，跳过 CRC 校验）
        let command = CMD::no_data_cmd_no_crc(card_idx, 2).with_response_length(true);
        if let Some(response) = self.send_cmd(command, CMDARG::empty(), None, false) {
            let cid = CID::from(response.resps_u128());
            log::info!("CID: {:x?}", cid);
            log::info!(
                "Card Name: {}",
                core::str::from_utf8(&cid.name().to_be_bytes()).unwrap()
            );
        }

        // CMD3：由卡返回相对地址 RCA，占据响应的高 16 位 [31:16]
        let command = CMD::no_data_cmd(card_idx, 3);
        let response = self
            .send_cmd(command, CMDARG::empty(), None, false)
            .expect("Error executing CMD3");
        let rca = response.resp(0) >> 16;
        log::info!("Card status: {:x?}", response.resp(0) & 0xFFFF);

        // 此后的命令参数统一把 RCA 放到高 16 位
        let rca_arg = CMDARG::from(rca << 16);

        // CMD9：读取 CSD（同样是 R2 长响应、免 CRC）
        let command = CMD::no_data_cmd_no_crc(card_idx, 9).with_response_length(true);
        self.send_cmd(command, rca_arg, None, false);

        // CMD7：依据 RCA 选中目标卡
        let command = CMD::no_data_cmd(card_idx, 7);
        let _resp = self
            .send_cmd(command, rca_arg, None, false)
            .expect("Error executing CMD7");

        log::info!("Current FIFO count: {}", self.fifo_filled_cnt());

        // ACMD51：查询卡支持的总线宽度；ACMD 前置 CMD55 且必须携带 RCA
        let command = CMD::no_data_cmd(card_idx, 55);
        self.send_cmd(command, rca_arg, None, false);
        self.set_size(8, 8); // 这条 ACMD 仅传 8 字节 SCR
        let command = CMD::data_cmd(card_idx, 51);
        let mut scratch: [usize; 64] = [0; 64]; // 512B 暂存区
        self.send_cmd(command, CMDARG::empty(), Some(&mut scratch), true);
        log::info!("Current FIFO count: {}", self.fifo_filled_cnt());
        let response = u64::from_be(self.read_fifo::<u64>());
        log::info!("Bus width supported: {:b}", (response >> 48) & 0xF);

        // CMD16（设置块长度）此处略去，默认 512 即可

        log::info!("Current FIFO count: {}", self.fifo_filled_cnt());

        // 读取单个块
        self.set_size(512, 512);
        let command = CMD::data_cmd(card_idx, 17);
        let argument = CMDARG::empty();
        let _resp = self
            .send_cmd(command, argument, Some(&mut scratch), true)
            .expect("Error sending command");

        log::info!("Current FIFO count: {}", self.fifo_filled_cnt());

        let argument = CMDARG::from(153);
        let _resp = self
            .send_cmd(command, argument, Some(&mut scratch), true)
            .expect("Error sending command");
        log::debug!("Magic: 0x{:x}", scratch[0]);
        log::info!("Current FIFO count: {}", self.fifo_filled_cnt());

        // 以下为 DMA 链路的探路准备

        const DESCRIPTOR_CNT: usize = 2;

        // 描述符表自身占一页：取其物理页号换算出内核直映虚址
        let desc_frame = FrameAllocator
            .alloc_tracker(1)
            .expect("[MMC] failed to get page");
        let descriptor_page_paddr = desc_frame.range_ppn.start.start_addr();
        let descriptor_page_vaddr = descriptor_page_paddr.0 | Constant::KERNEL_ADDR_SPACE.start;
        unsafe { &mut *self.frames.lock() }.push(desc_frame);

        // 为每个描述符各预留一页数据缓冲，记录其物理地址
        let mut buffer_page_paddr: [usize; DESCRIPTOR_CNT] = [0; DESCRIPTOR_CNT];
        for entry in buffer_page_paddr.iter_mut() {
            let buf_frame = FrameAllocator
                .alloc_tracker(1)
                .expect("[MMC] failed to get page");
            *entry = buf_frame.range_ppn.start.start_addr().0;
            unsafe { &mut *self.frames.lock() }.push(buf_frame);
        }
        let _descriptor_table = unsafe {
            core::slice::from_raw_parts_mut(
                descriptor_page_vaddr as *mut Descriptor,
                DESCRIPTOR_CNT,
            )
        };

        log::info!("Control register: {:?}", self.control_reg());
        // 读出原始中断状态，再以写回原值的方式（写 1 清零）把所有状态位清掉
        let reg_base = self.virt_base_addr() as *mut u32;
        let int_status: RINSTS =
            unsafe { reg_base.byte_add(RINSTS::offset()).read_volatile() }.into();
        unsafe {
            reg_base
                .byte_add(RINSTS::offset())
                .write_volatile(int_status.into());
        }

        log::info!("[MMC] INT Status register: {:?}", int_status);
    }

    pub fn virt_base_addr(&self) -> usize {
        self.meta.mmio_ranges[0].start | Constant::KERNEL_ADDR_SPACE.start
    }

    /// 从数据 FIFO 取出一个 T 宽度的字，并把偏移前移
    fn read_fifo<T>(&self) -> T {
        let port = self.virt_base_addr() as *mut T;
        let word = unsafe { port.byte_add(*self.fifo_offset.lock()).read_volatile() };
        unsafe { *self.fifo_offset.lock() += size_of::<T>() };
        word
    }
    /// 向数据 FIFO 压入一个 T 宽度的字，并把偏移前移
    fn write_fifo<T>(&self, value: T) {
        let port = self.virt_base_addr() as *mut T;
        unsafe {
            port.byte_add(*self.fifo_offset.lock())
                .write_volatile(value);
            *self.fifo_offset.lock() += size_of::<T>()
        };
    }
    /// 把 FIFO 访问偏移归位到起始处
    fn reset_fifo_offset(&self) {
        // 0x600 是 Synopsys 手册给定的硬编码起始偏移
        *self.fifo_offset.lock() = 0x600;
    }

    /// 触发一次 FIFO 复位
    fn reset_fifo(&self) {
        let port = self.virt_base_addr() as *mut CTRL;
        let ctrl = self.control_reg().with_fifo_reset(true);
        unsafe { port.byte_add(*self.fifo_offset.lock()).write_volatile(ctrl) }
    }

    /// 配置本次事务的数据规格
    ///
    /// block_size：单块字节数
    /// byte_cnt：整笔传输的字节总量
    fn set_size(&self, block_size: usize, byte_cnt: usize) {
        let blksiz = BLKSIZ::new().with_block_size(block_size);
        let bytcnt = BYTCNT::new().with_byte_count(byte_cnt);
        unsafe {
            (self.virt_base_addr() as *mut BLKSIZ)
                .byte_add(BLKSIZ::offset())
                .write_volatile(blksiz);
            (self.virt_base_addr() as *mut BYTCNT)
                .byte_add(BYTCNT::offset())
                .write_volatile(bytcnt);
        }
    }

    fn set_controller_bus_width(&self, card_index: usize, width: CtypeCardWidth) {
        let ctype = CTYPE::set_card_width(card_index, width);
        let port = self.virt_base_addr() as *mut CTYPE;
        unsafe { port.byte_add(CTYPE::offset()).write_volatile(ctype) }
    }

    // ---- 只读寄存器探针 ----

    fn control_reg(&self) -> CTRL {
        let port = self.virt_base_addr() as *mut CTRL;
        unsafe { port.byte_add(CTRL::offset()).read_volatile() }
    }

    fn status(&self) -> STATUS {
        let port = self.virt_base_addr() as *mut STATUS;
        unsafe { port.byte_add(STATUS::offset()).read_volatile() }
    }

    fn fifo_filled_cnt(&self) -> usize {
        self.status().fifo_count()
    }

    fn power_enable(&self) -> PWREN {
        let port = self.virt_base_addr() as *mut PWREN;
        unsafe { port.byte_add(PWREN::offset()).read_volatile() }
    }

    fn clock_enable(&self) -> CLKENA {
        let port = self.virt_base_addr() as *mut CLKENA;
        unsafe { port.byte_add(CLKENA::offset()).read_volatile() }
    }

    fn card_detect(&self) -> usize {
        let port = self.virt_base_addr() as *mut CDETECT;
        let cdetect = unsafe { port.byte_add(CDETECT::offset()).read_volatile() };
        // CDETECT 低有效，取反后保留低 16 位作为各卡在位标志
        !cdetect.card_detect_n() & 0xFFFF
    }

    fn card_width(&self, index: usize) -> CtypeCardWidth {
        let port = self.virt_base_addr() as *mut CTYPE;
        let ctype = unsafe { port.byte_add(CTYPE::offset()).read_volatile() };
        ctype.card_width(index)
    }

    fn dma_enabled(&self) -> bool {
        let port = self.virt_base_addr() as *mut BMOD;
        let bmod = unsafe { port.byte_add(BMOD::offset()).read_volatile() };
        bmod.idmac_enable()
    }

    fn descriptor_base_address(&self) -> usize {
        // 描述符基址拆成高低两个 32 位寄存器，拼回 64 位
        let lo = unsafe {
            (self.virt_base_addr() as *mut DBADDRL)
                .byte_add(DBADDRL::offset())
                .read_volatile()
        };
        let hi = unsafe {
            (self.virt_base_addr() as *mut DBADDRU)
                .byte_add(DBADDRU::offset())
                .read_volatile()
        };
        hi.addr() << 32 | lo.addr()
    }

    // ---- 配置写入 ----

    fn set_dma(&self, enable: bool) {
        // 先在 BMOD 中切换 IDMAC 使能并请求软复位
        let bmod_port = self.virt_base_addr() as *mut BMOD;
        let bmod = unsafe { bmod_port.byte_add(BMOD::offset()).read_volatile() }
            .with_idmac_enable(enable)
            .with_software_reset(true);
        unsafe { bmod_port.byte_add(BMOD::offset()).write_volatile(bmod) };

        // 再在 CTRL 中复位 DMA 并设置是否走内部 DMAC
        let ctrl_port = self.virt_base_addr() as *mut CTRL;
        let ctrl = unsafe { ctrl_port.byte_add(CTRL::offset()).read_volatile() }
            .with_dma_reset(true)
            .with_use_internal_dmac(enable);
        unsafe { ctrl_port.byte_add(CTRL::offset()).write_volatile(ctrl) };
    }

    fn reset_clock(&self) {
        // 改动 CCLK 使能位后，必须再发一条仅刷新时钟寄存器的命令才会生效
        let apply_cclk = |on: u16| {
            let clkena = CLKENA::new().with_cclk_enable(on);
            unsafe {
                (self.virt_base_addr() as *mut CLKENA)
                    .byte_add(CLKENA::offset())
                    .write_volatile(clkena)
            };
            self.send_cmd(CMD::clock_cmd(), CMDARG::empty(), None, false);
        };

        // 先停时钟
        log::info!("Disable clock");
        apply_cclk(0);

        // 写入分频系数
        log::info!("Set clock divider");
        let clkdiv = CLKDIV::new().with_clk_divider0(4); // 经验值，据称对应 400KHz
        unsafe {
            (self.virt_base_addr() as *mut CLKDIV)
                .byte_add(CLKDIV::offset())
                .write_volatile(clkdiv)
        };

        // 再开时钟
        log::info!("Renable clock");
        apply_cclk(1);
    }

    fn send_cmd(
        &self,
        command: CMD,
        argument: CMDARG,
        data: Option<&mut [usize]>,
        reading: bool,
    ) -> Option<RESP> {
        let base = self.virt_base_addr() as *mut u32;

        // 防呆：非 DMA 模式下携带数据的命令必须带上目的缓冲区
        if command.data_expected() && !self.dma_enabled() {
            debug_assert!(data.is_some())
        }

        let mut cursor = 0;

        // 阶段一：自旋等命令通道空闲
        wait_for!({
            let probe: CMD = unsafe { base.byte_add(CMD::offset()).read_volatile() }.into();
            probe.can_send_cmd()
        });
        // 带数据的命令还需确认卡已不在忙
        if command.data_expected() {
            wait_for!({
                let st: STATUS = unsafe { base.byte_add(STATUS::offset()).read_volatile() }.into();
                !st.data_busy()
            })
        }
        unsafe {
            // 参数寄存器在前，命令寄存器在后——写 CMD 即触发本次事务
            base.byte_add(CMDARG::offset())
                .write_volatile(argument.into());
            base.byte_add(CMD::offset()).write_volatile(command.into());
        }

        // 阶段二：等控制器把命令收走
        wait_for!({
            let probe: CMD = unsafe { base.byte_add(CMD::offset()).read_volatile() }.into();
            probe.can_send_cmd()
        });

        // 阶段三：需要响应则等 command_done 中断置位
        if command.response_expected() {
            wait_for!({
                let int_status: RINSTS =
                    unsafe { base.byte_add(RINSTS::offset()).read_volatile() }.into();
                int_status.command_done()
            });
        }

        // 阶段四：带数据的命令在此完成 PIO 搬运并等待传输结束
        if command.data_expected() {
            let payload = // TODO: 此处占位用悬垂指针，实现略显粗糙
                data.unwrap_or(unsafe { core::slice::from_raw_parts_mut(core::ptr::NonNull::dangling().as_ptr(), 64) });
            assert!(cursor == 0);
            if reading {
                wait_for!({
                    let int_status: RINSTS =
                        unsafe { base.byte_add(RINSTS::offset()).read_volatile() }.into();
                    if int_status.receive_data_request() && !self.dma_enabled() {
                        while self.fifo_filled_cnt() >= 2 {
                            if cursor >= 64 {
                                break;
                            }
                            payload[cursor] = self.read_fifo::<usize>();
                            cursor += 1;
                        }
                    }
                    int_status.data_transfer_over() || !int_status.no_error()
                });
            } else {
                wait_for!({
                    let int_status: RINSTS =
                        unsafe { base.byte_add(RINSTS::offset()).read_volatile() }.into();
                    if int_status.transmit_data_request() && !self.dma_enabled() {
                        // FIFO 深度为硬编码
                        while self.fifo_filled_cnt() < 120 {
                            if cursor >= 64 {
                                break;
                            }
                            self.write_fifo::<usize>(payload[cursor]);
                            cursor += 1;
                        }
                    }
                    int_status.data_transfer_over() || !int_status.no_error()
                });
            }
            log::debug!("transmit {:?} bytes", (cursor) * 8);
            log::debug!("Current oFIFO count: {}", self.fifo_filled_cnt());
            self.reset_fifo_offset();
        }

        // 收尾：快照中断状态，再写回原值（写 1 清零）清掉全部状态位
        let int_status: RINSTS = unsafe { base.byte_add(RINSTS::offset()).read_volatile() }.into();
        unsafe {
            base.byte_add(RINSTS::offset())
                .write_volatile(int_status.into());
        }

        // 读取响应寄存器并据状态位判定成功与否
        let resp_base = self.virt_base_addr() as *mut RESP;
        let response = unsafe { resp_base.byte_add(RESP::offset()).read_volatile() };
        if int_status.no_error() && !int_status.command_conflict() {
            // 纯时钟更新命令不产生响应
            if command.update_clock_register_only() {
                log::info!("Clock cmd done");
                return None;
            }
            log::debug!(
                "CMD{} done: {:?}, dma: {:?}",
                command.cmd_index(),
                int_status.status(),
                self.dma_enabled()
            );
            Some(response)
        } else {
            log::warn!(
                "CMD{} error: {:?}",
                command.cmd_index(),
                int_status.status()
            );
            log::warn!("Dumping response");
            log::warn!("Response: {:x?}", response);
            log::warn!("dma: {:?}", self.dma_enabled());
            None
        }
    }
}

macro_rules! wait_for {
    ($cond:expr) => {{
        let mut timeout = 10000000;
        while !$cond && timeout > 0 {
            core::hint::spin_loop();
            timeout -= 1;
        }
    }};
}
pub(crate) use wait_for;

#[inline(never)]
pub fn spin(cycle: usize) {
    for _ in 0..cycle {
        core::hint::spin_loop();
    }
}
