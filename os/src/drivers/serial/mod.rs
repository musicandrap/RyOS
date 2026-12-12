//! 串口字符设备实现（早期实现脉络源自 Phoenix）。
//!
//! 对外暴露 `UART0` 句柄与 `Serial` 设备，封装一个底层 `UartDriver`。
#![allow(dead_code)]
pub mod uart;

use core::task::Waker;

use alloc::vec;
use alloc::{boxed::Box, collections::vec_deque::VecDeque, string::ToString, sync::Arc, vec::Vec};
use async_trait::async_trait;
use hal::constant::{Constant, ConstantsHal};
use lazy_static::lazy_static;
use uart::{Uart, UART_BAUD_RATE, UART_BUF_LEN};

use crate::{
    devices::{CharDevice, DevMajor, Device, DeviceId, DeviceInfo, DeviceType, DEVICE_MANAGER},
    sync::{mutex::SpinNoIrqLock, UPSafeCell},
    utils::{get_waker, suspend_now, RingBuffer},
    with_methods,
};

lazy_static! {
    /// 全局首个串口的字符设备句柄。
    ///
    /// 前置条件：DEVICE_MANAGER 必须已完成初始化，否则查询不到设备会 panic。
    pub static ref UART0: Arc<dyn CharDevice> = {
        // 在已注册设备中按主设备号定位串口，取第一个并转成字符设备视图。
        let device = DEVICE_MANAGER
            .lock()
            .find_dev_by_major(DevMajor::Serial)
            .into_iter()
            .next()
            .unwrap();
        let serial = device.as_char().unwrap();
        serial.clone()
    };
}

/// 串口后端抽象。任意具体 UART 芯片驱动都需实现这套接口：
/// 复位初始化、逐字节发送/接收、以及输入/输出就绪状态查询。
pub trait UartDriver: Send + Sync {
    fn init(&mut self);
    fn putc(&mut self, byte: u8);
    fn getc(&mut self) -> u8;
    fn poll_in(&self) -> bool;
    fn poll_out(&self) -> bool;
}

pub struct Serial {
    meta: DeviceInfo,
    // ★ SMP-safe: SpinNoIrqLock 串行化 UART 硬件寄存器访问（多核并发写会丢字符/错乱）。
    //   用 SpinNoIrqLock 而非 SpinSmpLock，因为 handle_irq（中断上下文）也访问 uart。
    #[cfg(feature = "smp")]
    uart: SpinNoIrqLock<Box<dyn UartDriver>>,
    #[cfg(not(feature = "smp"))]
    uart: UPSafeCell<Box<dyn UartDriver>>,
    inner: SpinNoIrqLock<SerialInner>,
}

pub struct SerialInner {
    /// 接收侧环形缓冲，存放中断中收下、尚未被读走的字节。
    read_buf: RingBuffer,
    /// 等待可读事件的任务唤醒器队列。
    pollin_queue: VecDeque<Waker>,
}

unsafe impl Send for Serial {}
unsafe impl Sync for Serial {}

impl Serial {
    pub fn new(
        mmio_base: usize,
        mmio_size: usize,
        irq_no: usize,
        driver: Box<dyn UartDriver>,
    ) -> Self {
        // 寄存器所在的物理区间，登记给设备元信息后由内核负责建立映射。
        let mmio_window = mmio_base..mmio_base + mmio_size;
        let meta = DeviceInfo {
            dev_id: DeviceId {
                major: DevMajor::Serial,
                minor: 0,
            },
            dtype: DeviceType::Char,
            name: "serial".to_string(),
            mmio_ranges: vec![mmio_window],
            irq_no: Some(irq_no),
            need_mapping: true,
        };

        Self {
            meta,
            #[cfg(feature = "smp")]
            uart: SpinNoIrqLock::new(driver),
            #[cfg(not(feature = "smp"))]
            uart: UPSafeCell::new(driver),
            inner: SpinNoIrqLock::new(SerialInner {
                read_buf: RingBuffer::new(UART_BUF_LEN),
                pollin_queue: VecDeque::new(),
            }),
        }
    }

    /// 单核：osr 原始访问器（exclusive_access），方法体与 osr 字节一致。
    #[cfg(not(feature = "smp"))]
    fn uart(&self) -> &mut Box<dyn UartDriver> {
        &mut *self.uart.exclusive_access()
    }

    /// SMP：持锁执行闭包（避免锁守卫的生命周期问题）。
    #[cfg(feature = "smp")]
    fn uart_with<R>(&self, f: impl FnOnce(&mut Box<dyn UartDriver>) -> R) -> R {
        f(&mut *self.uart.lock())
    }

    /// 把硬件 FIFO 里就绪的字节排空进 `buf`（从 `len` 处起），返回新的写入长度。
    /// 仅操作调用方已取得独占的 UART 句柄，不引入任何额外锁/顺序变化。
    fn drain_ready(uart: &mut Box<dyn UartDriver>, buf: &mut [u8], mut len: usize) -> usize {
        loop {
            match uart.poll_in() && len < buf.len() {
                true => {
                    buf[len] = uart.getc();
                    len += 1;
                }
                false => break len,
            }
        }
    }

    /// 将 `buf` 中的字节逐个压入硬件发送寄存器。
    fn feed_all(uart: &mut Box<dyn UartDriver>, buf: &[u8]) {
        buf.iter().for_each(|&c| uart.putc(c));
        // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/drivers/serial/mod.rs
    }

    with_methods!(inner: SerialInner);
}

#[async_trait]
impl CharDevice for Serial {
    async fn read(&self, buf: &mut [u8]) -> usize {
        while !self.poll_in().await {
            if crate::task::current_task().map_or(false, |task| task.exit_requested()) {
                return 0;
            }
            suspend_now().await;
            if crate::task::current_task().map_or(false, |task| task.exit_requested()) {
                return 0;
            }
        }
        let mut len = 0;
        self.with_mut_inner(|inner| {
            len = inner.read_buf.read(buf);
        });
        // 单核：osr 原始逻辑，字节不变。
        #[cfg(not(feature = "smp"))]
        {
            len = Self::drain_ready(self.uart(), buf, len);
        }
        // SMP：经锁访问 UART（避免多核并发写丢字符）。
        #[cfg(feature = "smp")]
        {
            len = self.uart_with(|uart| Self::drain_ready(uart, buf, len));
        }
        len
    }

    async fn write(&self, buf: &[u8]) -> usize {
        // [panic 现场保护] panic 进行中,用户输出静默丢弃，避免健康核上的
        // 编译器输出淹没 panic 第一现场。
        //   一次 Relaxed load,常态零感知。
        if crate::lang_items::PANIC_IN_PROGRESS.load(core::sync::atomic::Ordering::Relaxed) {
            return buf.len();
        }
        // UART 的 TX 寄存器同时被 HAL 内核控制台和本字符设备使用。必须在最低层
        // 共用同一把锁，不能让两个互不知情的驱动锁分别保护同一个硬件。
        hal::console::console_write_bytes(buf);
        buf.len()
    }

    async fn poll_in(&self) -> bool {
        // 单核：osr 原始逻辑（先取 uart，再 get_waker，再 with_mut_inner），字节不变。
        #[cfg(not(feature = "smp"))]
        {
            let uart = self.uart();
            let waker = get_waker().await;
            self.with_mut_inner(|inner| {
                let ready = uart.poll_in() || !inner.read_buf.is_empty();
                if !ready {
                    if !inner.pollin_queue.iter().any(|old| old.will_wake(&waker)) {
                        inner.pollin_queue.push_back(waker);
                    }
                }
                ready
            })
        }
        // SMP：先取 poll 结果（短持锁），再 with_mut_inner，避免锁嵌套。
        #[cfg(feature = "smp")]
        {
            let waker = get_waker().await;
            let poll_result = self.uart_with(|uart| uart.poll_in());
            self.with_mut_inner(|inner| {
                let ready = poll_result || !inner.read_buf.is_empty();
                if !ready {
                    if !inner.pollin_queue.iter().any(|old| old.will_wake(&waker)) {
                        inner.pollin_queue.push_back(waker);
                    }
                }
                ready
            })
        }
    }

    // TODO: 暂未做真正的发送就绪判断，恒定视为可写。
    async fn poll_out(&self) -> bool {
        true
    }
}

impl Device for Serial {
    fn meta(&self) -> &DeviceInfo {
        &self.meta
    }

    fn init(&self) {
        #[cfg(not(feature = "smp"))]
        unsafe { &mut *self.uart.get() }.as_mut().init();
        #[cfg(feature = "smp")]
        self.uart_with(|uart| uart.init());
    }

    // 单核：osr 原始 handle_irq（先取 uart，with_mut_inner 内用），字节不变。
    #[cfg(not(feature = "smp"))]
    // ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/drivers/serial/mod.rs
    fn handle_irq(&self) {
        let uart = self.uart();
        self.with_mut_inner(|inner| {
            while uart.poll_in() {
                let byte = uart.getc();
                log::trace!(
                    "Serial interrupt handler got byte: {}, ascii: {byte}",
                    core::str::from_utf8(&[byte]).unwrap()
                );
                if inner.read_buf.enqueue(byte).is_none() {
                    break;
                }
            }
            // 取消的 poll future 可能留下陈旧 Waker；一次性 drain，确保真实等待者
            // 不会被陈旧队首遮蔽。其余竞争者会在发现数据已被取走后重新登记。
            while let Some(waiting) = inner.pollin_queue.pop_front() {
                waiting.wake();
            }
        });
    }

    // SMP：UART 经锁访问（嵌在 inner 锁内，锁序 inner→uart 单一一致）。
    #[cfg(feature = "smp")]
    fn handle_irq(&self) {
        self.with_mut_inner(|inner| {
            self.uart_with(|uart| {
                while uart.poll_in() {
                    let byte = uart.getc();
                    log::trace!(
                        "Serial interrupt handler got byte: {}, ascii: {byte}",
                        core::str::from_utf8(&[byte]).unwrap()
                    );
                    if inner.read_buf.enqueue(byte).is_none() {
                        break;
                    }
                }
            });
            // 与单核路径一致，drain 可跨过已取消 future 留下的陈旧 Waker。
            // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/drivers/serial/mod.rs
            while let Some(waiting) = inner.pollin_queue.pop_front() {
                waiting.wake();
            }
        });
    }

    fn as_char(self: Arc<Self>) -> Option<Arc<dyn CharDevice>> {
        Some(self)
    }
}
