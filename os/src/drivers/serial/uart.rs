//! 16550 兼容 UART 串口驱动（最初取自 Phoenix）。
#![allow(dead_code)]
use crate::{devices::CharDevice, utils::suspend_now};

use super::{Serial, UartDriver};

/// 在条件成立或退避计数耗尽前自旋等待。
///
/// 纯软件超时，避免在硬件异常时把 CPU 永久卡死。
macro_rules! wait_for {
    ($cond:expr) => {{
        let mut budget = 10000000;
        while !$cond && budget > 0 {
            core::hint::spin_loop();
            budget -= 1;
        }
    }};
}
pub(crate) use wait_for;

// ── 16550 寄存器映射 ──
// 部分偏移在读 / 写两个方向上承载不同的寄存器，故同一编号出现多次。
// 偏移表参考 http://byterunner.com/16550.html
//
//   0  读 -> RHR(接收保持)   写 -> THR(发送保持)
//   1     -> IER(中断使能)
//   2  读 -> ISR(中断状态)   写 -> FCR(FIFO 控制)
//   3     -> LCR(行控制)
//   4     -> MCR(调制解调控制)
//   5     -> LSR(行状态)
const RHR: usize = 0;
const THR: usize = 0;
const IER: usize = 1;
const FCR: usize = 2;
const ISR: usize = 2;
const LCR: usize = 3;
const MCR: usize = 4;
const LSR: usize = 5;

// LCR 命令字：进入波特率配置 / 退出并锁定 8N1。
const LCR_DLAB_ON: u8 = 0x80; // 置 DLAB，divisor latch 可写
const LCR_8BITS: u8 = 0x03; // 清 DLAB，数据位 = 8

bitflags! {
    /// 中断使能寄存器（IER）的位定义。
    struct IntEnFlags: u8 {
        const RECEIVED = 1;
        const SENT = 1 << 1;
        const ERRORED = 1 << 2;
        const STATUS_CHANGE = 1 << 3;
        // bit4..bit7 保留未用
    }
}

bitflags! {
    /// 行状态寄存器（LSR）中本驱动关心的位。
    struct LineStsFlags: u8 {
        const INPUT_FULL = 1;
        // bit1..bit4 含义此处不关心
        const OUTPUT_EMPTY = 1 << 5;
        // bit6、bit7 含义此处不关心
    }
}

/// 单个内存映射 16550 串口实例。
#[derive(Debug)]
pub struct Uart {
    /// UART 寄存器组的 MMIO 基虚址。
    mmio_base_vaddr: usize,
    clock_frequency: u32,
    baud_rate: u32,
    reg_io_width: usize,
    reg_shift: usize,
    is_snps: bool,
}

pub const UART_BUF_LEN: usize = 512;
pub const UART_BAUD_RATE: usize = 115200;

impl Uart {
    /// 在指定 MMIO 地址上建立一个 UART 句柄。
    ///
    /// 之所以 unsafe，是因为调用方需自行担保该基址确实落在串口设备上。
    // ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/drivers/serial/uart.rs
    pub unsafe fn new(
        mmio_base_vaddr: usize,
        clock_frequency: usize,
        baud_rate: usize,
        reg_io_width: usize,
        reg_shift: usize,
        is_snps: bool,
    ) -> Self {
        Self {
            mmio_base_vaddr,
            clock_frequency: clock_frequency as u32,
            baud_rate: baud_rate as u32,
            reg_io_width,
            reg_shift,
            is_snps,
        }
    }

    /// 按字节计算第 `index` 号寄存器相对基址的偏移（已含 reg_shift 缩放）。
    #[inline]
    fn reg_off(&self, index: usize) -> usize {
        index << self.reg_shift
    }

    /// 16 倍过采样下，由时钟与波特率推出 divisor latch 的值。
    #[inline]
    fn divisor(&self) -> u32 {
        self.clock_frequency / (16 * self.baud_rate)
    }

    /// 复位并配置串口，依寄存器访问宽度分派到对应实现。
    pub fn init(&mut self) {
        let width = self.reg_io_width;
        if width == 1 {
            self.init_u8();
        } else if width == 4 {
            self.init_u32();
        } else {
            panic!("Unsupported UART register width");
        }
    }

    /// 向串口推出一个字节，依寄存器访问宽度分派。
    pub fn send(&mut self, c: u8) {
        let width = self.reg_io_width;
        if width == 1 {
            self.send_u8(c);
        } else if width == 4 {
            self.send_u32(c);
        } else {
            panic!("Unsupported UART register width");
        }
    }

    fn init_u8(&mut self) {
        let regs = self.mmio_base_vaddr as *mut u8;
        let div = self.divisor();

        unsafe {
            // 关中断，避免配置过程中触发杂散中断
            regs.byte_add(self.reg_off(IER)).write_volatile(0x00);

            // 打开 DLAB，让 0/1 号偏移映射到 divisor latch
            regs.byte_add(self.reg_off(LCR)).write_volatile(LCR_DLAB_ON);

            // 分两字节写入 divisor（低字节在前）
            regs.byte_add(self.reg_off(0)).write_volatile(div as u8);
            regs.byte_add(self.reg_off(1))
                .write_volatile((div >> 8) as u8);

            // 关 DLAB，固定为 8 数据位，结束配置
            regs.byte_add(self.reg_off(LCR)).write_volatile(LCR_8BITS);

            // // 开启 FIFO
            // regs.byte_add(self.reg_off(FCR)).write_volatile(0x01);

            // 不启用 modem 流控
            regs.byte_add(self.reg_off(MCR)).write_volatile(0x00);

            // 配置完成，重新开中断
            regs.byte_add(self.reg_off(IER)).write_volatile(0x01);
        }
    }

    fn init_u32(&mut self) {
        let regs = self.mmio_base_vaddr as *mut u32;
        let div = self.divisor();

        unsafe {
            // 关中断，避免配置过程中触发杂散中断
            regs.byte_add(self.reg_off(IER)).write_volatile(0x00);

            // 打开 DLAB，让 0/1 号偏移映射到 divisor latch
            regs.byte_add(self.reg_off(LCR))
                .write_volatile(LCR_DLAB_ON as u32);

            // 分两字节写入 divisor（低字节在前），高位以掩码截断
            regs.byte_add(self.reg_off(0)).write_volatile(div & 0xff);
            regs.byte_add(self.reg_off(1))
                .write_volatile((div >> 8) & 0xff);

            // 关 DLAB，固定为 8 数据位，结束配置
            regs.byte_add(self.reg_off(LCR))
                .write_volatile(LCR_8BITS as u32);

            // 开启 FIFO
            regs.byte_add(self.reg_off(FCR)).write_volatile(0x01);

            // 不启用 modem 流控
            regs.byte_add(self.reg_off(MCR)).write_volatile(0x00);

            // 配置完成，重新开中断
            regs.byte_add(self.reg_off(IER)).write_volatile(0x01);
        }
        log::info!("IER register: 0b{:b}", unsafe {
            regs.byte_add(self.reg_off(IER)).read_volatile()
        });
    }

    fn line_sts_u8(&self) -> LineStsFlags {
        let regs = self.mmio_base_vaddr as *mut u8;
        let raw = unsafe { regs.byte_add(self.reg_off(LSR)).read_volatile() };
        LineStsFlags::from_bits_truncate(raw)
    }

    fn line_sts_u32(&self) -> LineStsFlags {
        let regs = self.mmio_base_vaddr as *mut u32;
        let raw = unsafe { regs.byte_add(self.reg_off(LSR)).read_volatile() } as u8;
        LineStsFlags::from_bits_truncate(raw)
    }

    /// 依寄存器访问宽度选取行状态读取实现，再判定指定状态位是否置起。
    ///
    /// 把 poll_in / poll_out 里四处近同的「按宽度取 line_sts 再 contains」收敛到一处。
    fn line_sts_has(&self, flag: LineStsFlags) -> bool {
        let sts = match self.reg_io_width {
            1 => self.line_sts_u8(),
            4 => self.line_sts_u32(),
            _ => unimplemented!(),
        };
        sts.contains(flag)
    }

    /// 以 8 位访问宽度推送一个字节。
    pub fn send_u8(&mut self, c: u8) {
        let regs = self.mmio_base_vaddr as *mut u8;
        let thr = self.reg_off(THR);
        unsafe {
            if matches!(c, 8 | 0x7F) {
                // 退格 / 删除：用 “退格-空格-退格” 序列抹掉屏上字符
                for byte in [8u8, b' ', 8u8] {
                    wait_for!(self.line_sts_u8().contains(LineStsFlags::OUTPUT_EMPTY));
                    regs.byte_add(thr).write_volatile(byte);
                }
            } else {
                // 待发送 FIFO 腾空后再写入本字节
                wait_for!(self.line_sts_u8().contains(LineStsFlags::OUTPUT_EMPTY));
                regs.byte_add(thr).write_volatile(c);
            }
        }
    }

    /// 以 32 位访问宽度推送一个字节。
    pub fn send_u32(&mut self, c: u8) {
        let regs = self.mmio_base_vaddr as *mut u32;
        let thr = self.reg_off(THR);
        unsafe {
            if matches!(c, 8 | 0x7F) {
                // 退格 / 删除：用 “退格-空格-退格” 序列抹掉屏上字符
                for byte in [8u32, b' '.into(), 8u32] {
                    wait_for!(self.line_sts_u32().contains(LineStsFlags::OUTPUT_EMPTY));
                    regs.byte_add(thr).write_volatile(byte);
                }
            } else {
                // 待发送 FIFO 腾空后再写入本字节
                wait_for!(self.line_sts_u32().contains(LineStsFlags::OUTPUT_EMPTY));
                regs.byte_add(thr).write_volatile(c.into());
            }
        }
    }

    /// 从串口阻塞读出一个字节。
    pub fn receive(&mut self) -> u8 {
        let regs = self.mmio_base_vaddr as *mut u32;
        unsafe {
            wait_for!(self.line_sts_u8().contains(LineStsFlags::INPUT_FULL));
            if self.is_snps {
                // Synopsys 控制器：读其 UART 状态寄存器以清掉 busy-detect 中断，
                // 该寄存器偏移按硬件文档硬编码为 31。
                regs.byte_add(self.reg_off(31)).read_volatile();
            }
            regs.add(0).read_volatile() as u8
            // ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/drivers/serial/uart.rs
        }
    }
}

impl UartDriver for Uart {
    fn init(&mut self) {
        self.init()
    }

    fn putc(&mut self, byte: u8) {
        self.send(byte)
    }

    fn getc(&mut self) -> u8 {
        self.receive()
    }

    fn poll_in(&self) -> bool {
        self.line_sts_has(LineStsFlags::INPUT_FULL)
    }

    fn poll_out(&self) -> bool {
        self.line_sts_has(LineStsFlags::OUTPUT_EMPTY)
    }
}
