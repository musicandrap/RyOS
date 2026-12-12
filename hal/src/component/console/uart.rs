// ★[借鉴·Chronix] 下 48 行沿用自 Chronix:hal/src/component/console/uart.rs
use core::cell::SyncUnsafeCell;

#[cfg(target_arch = "loongarch64")]
const UART_ADDR: usize = 0x8000_0000_1fe0_01e0;

// ugly: os kernel need to map this address
#[cfg(target_arch = "riscv64")]
const UART_ADDR: usize = 0xffff_ffc0_1000_0000;

static COM1: SyncUnsafeCell<Uart> = SyncUnsafeCell::new(Uart::new(UART_ADDR));

pub struct Uart {
    base_address: usize,
}

impl Uart {
    pub const fn new(base_address: usize) -> Self {
        Uart { base_address }
    }

    pub fn putchar(&mut self, c: u8) {
        let ptr = self.base_address as *mut u8;
        loop {
            unsafe {
                if ptr.add(5).read_volatile() & (1 << 5) != 0 {
                    break;
                }
            }
        }
        unsafe {
            ptr.add(0).write_volatile(c);
        }
    }

    pub fn getchar(&mut self) -> Option<u8> {
        let ptr = self.base_address as *mut u8;
        unsafe {
            if ptr.add(5).read_volatile() & 1 == 0 {
                // The DR bit is 0, meaning no data
                None
            } else {
                // The DR bit is 1, meaning data!
                Some(ptr.add(0).read_volatile())
            }
        }
    }
}

/// 非阻塞写一字节：THRE（发送保持寄存器空）就绪则写入并返回 true，否则返回 false。
/// 供 SMP 异步控制台 ring drain 与 timer-IRQ 心跳直写使用（不忙等）。仅 SMP 编译，单核零新增。
#[cfg(feature = "smp")]
pub fn try_putchar_raw(c: u8) -> bool {
    let uart = unsafe { &mut *COM1.get() };
    let ptr = uart.base_address as *mut u8;
    unsafe {
        // LSR(offset 5) bit5 = THRE（发送保持寄存器空，可收下一字节）
        if ptr.add(5).read_volatile() & (1 << 5) != 0 {
            ptr.add(0).write_volatile(c);
            true
        } else {
            false
        }
    }
}

/// 阻塞写一个原始字节，不执行换行转换。调用方负责串行化发送者。
#[inline]
pub fn putchar_raw(c: u8) {
    unsafe { &mut *COM1.get() }.putchar(c);
}

// ★[借鉴·Chronix] 下 17 行沿用自 Chronix:hal/src/component/console/uart.rs
pub fn console_putchar(c: usize) {
    let c = c as u8;
    let locked = unsafe { &mut *COM1.get() };
    if c == b'\n' {
        locked.putchar(b'\r');
    }
    locked.putchar(c)
}

pub fn console_getchar() -> usize {
    let locked = unsafe { &mut *COM1.get() };
    loop {
        if let Some(c) = locked.getchar() {
            break c as usize;
        }
    }
}
