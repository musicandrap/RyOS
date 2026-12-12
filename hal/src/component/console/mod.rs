// ★[借鉴·Chronix] 下 28 行沿用自 Chronix:hal/src/component/console/mod.rs
mod uart;

use crate::util::sie_guard::SieGuard;
use core::cell::SyncUnsafeCell;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[macro_export]
/// print string macro
macro_rules! print {
    ($fmt: literal $(, $($arg: tt)+)?) => {
        $crate::console::_print(format_args!($fmt $(, $($arg)+)?));
    }
}

#[macro_export]
/// println string macro
macro_rules! println {
    () => {
        $crate::console::_print("\n");
    };
    ($fmt: literal $(, $($arg: tt)+)?) => {
        $crate::console::_print(format_args!(concat!($fmt, "\n") $(, $($arg)+)?));
    }
}

/// every arch needs to impl core::fmt::Write for Stdout
struct Stdout;

/// 同一物理 UART 的全局发送锁。
///
/// 内核同步输出、异步 ring 刷新、诊断直写与用户态 `/dev/tty` 最终都必须经过它。
/// 各层各自加锁并不能保护同一个 MMIO 发送寄存器，反而会让两类输出按字节穿插。
static STDOUT_MUTEX: AtomicBool = AtomicBool::new(false);

/// 内核日志的独立历史缓冲区。
///
/// UART 异步 ring 只负责把待输出字节送到设备，字节一旦被 drain 就会消失，不能
/// 承担 `syslog(2)` 的读取语义。这里保留最近 128 KiB 的 `log` 记录，并分别维护
/// “最旧仍保留位置”和“已被 SYSLOG_ACTION_READ 消费位置”。
mod kernel_log {
    use super::*;

    const CAP: usize = 1 << 17;
    static BUF: SyncUnsafeCell<[u8; CAP]> = SyncUnsafeCell::new([0; CAP]);
    static HEAD: AtomicUsize = AtomicUsize::new(0);
    static START: AtomicUsize = AtomicUsize::new(0);
    static READ: AtomicUsize = AtomicUsize::new(0);
    static LOCK: AtomicBool = AtomicBool::new(false);

    fn acquire() {
        while LOCK
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    fn release() {
        LOCK.store(false, Ordering::Release);
    }

    fn push(byte: u8) {
        let head = HEAD.load(Ordering::Relaxed);
        unsafe { (*BUF.get())[head & (CAP - 1)] = byte };
        let new_head = head.wrapping_add(1);
        HEAD.store(new_head, Ordering::Relaxed);
        let start = START.load(Ordering::Relaxed);
        if new_head.wrapping_sub(start) > CAP {
            let new_start = new_head.wrapping_sub(CAP);
            START.store(new_start, Ordering::Relaxed);
            if READ.load(Ordering::Relaxed).wrapping_sub(new_start) > CAP {
                READ.store(new_start, Ordering::Relaxed);
            }
        }
    }

    struct RingWriter;

    impl Write for RingWriter {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            for &byte in text.as_bytes() {
                push(byte);
            }
            Ok(())
        }
    }

    pub fn append(record: &log::Record<'_>) {
        acquire();
        let _ = write!(
            RingWriter,
            "<{}>[{}] {}\n",
            record.level() as usize,
            record.level(),
            record.args()
        );
        release();
    }

    pub fn capacity() -> usize {
        CAP
    }

    pub fn unread_len() -> usize {
        acquire();
        let len = HEAD
            .load(Ordering::Relaxed)
            .wrapping_sub(READ.load(Ordering::Relaxed));
        release();
        len.min(CAP)
    }

    pub fn clear() {
        acquire();
        let head = HEAD.load(Ordering::Relaxed);
        START.store(head, Ordering::Relaxed);
        READ.store(head, Ordering::Relaxed);
        release();
    }

    /// 读取日志。`consume` 对应 ACTION_READ，`clear_after` 对应 ACTION_READ_CLEAR。
    pub fn read(dst: &mut [u8], consume: bool, clear_after: bool) -> usize {
        acquire();
        let head = HEAD.load(Ordering::Relaxed);
        let start = if consume {
            READ.load(Ordering::Relaxed)
        } else {
            START.load(Ordering::Relaxed)
        };
        let available = head.wrapping_sub(start).min(CAP);
        let count = dst.len().min(available);
        // READ_ALL/READ_CLEAR 与 Linux dmesg 相同，缓冲区不足时返回最新的尾部。
        let first = if consume || count == available {
            start
        } else {
            head.wrapping_sub(count)
        };
        for (offset, byte) in dst.iter_mut().take(count).enumerate() {
            *byte = unsafe { (*BUF.get())[first.wrapping_add(offset) & (CAP - 1)] };
        }
        if consume {
            READ.store(first.wrapping_add(count), Ordering::Relaxed);
        }
        if clear_after {
            START.store(head, Ordering::Relaxed);
            READ.store(head, Ordering::Relaxed);
        }
        release();
        count
    }
}

pub fn kernel_log_capacity() -> usize {
    kernel_log::capacity()
}

pub fn kernel_log_unread_len() -> usize {
    kernel_log::unread_len()
}

pub fn kernel_log_clear() {
    kernel_log::clear()
}

pub fn kernel_log_read(dst: &mut [u8], consume: bool, clear_after: bool) -> usize {
    kernel_log::read(dst, consume, clear_after)
}

struct TxGuard {
    _sie: SieGuard,
}

impl Drop for TxGuard {
    fn drop(&mut self) {
        STDOUT_MUTEX.store(false, Ordering::Release);
    }
}

#[inline]
fn lock_tx() -> TxGuard {
    loop {
        let sie = SieGuard::new();
        if STDOUT_MUTEX
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return TxGuard { _sie: sie };
        }
        drop(sie);
        core::hint::spin_loop();
    }
}

/// 非 SMP：与 osr 原 `_print` 字节完全一致（单核不编译任何异步控制台代码）。
#[cfg(not(feature = "smp"))]
// ★[借鉴·Chronix] 下 11 行沿用自 Chronix:hal/src/component/console/mod.rs
pub fn _print(args: core::fmt::Arguments) {
    let _tx = lock_tx();
    core::fmt::Write::write_fmt(&mut Stdout, args).unwrap();
}

/// SMP 早启动同步写（flusher 未就绪时回退）。仅 SMP 编译。
#[cfg(feature = "smp")]
fn print_sync(args: core::fmt::Arguments) {
    let _tx = lock_tx();
    core::fmt::Write::write_fmt(&mut Stdout, args).unwrap();
}

// ───────────────────────────────────────────────────────────────────────────
// [异步控制台]（仅 SMP feature）：把"生产输出"与"慢速 UART 落盘"解耦。
// SMP 下 _print 把输出推入内存 ring（memcpy 即返回，不忙等 UART）；os 侧 flusher 内核任务周期
// console_drain() 非阻塞落 UART；panic/shutdown 时 console_flush() 同步全清，保证崩溃信息不丢。
// early-boot：flusher 起来前 READY=false，_print 回退同步写。单核完全不编译、行为字节不变。
// ───────────────────────────────────────────────────────────────────────────
#[cfg(feature = "smp")]
mod async_console {
    use super::lock_tx;
    use super::uart::try_putchar_raw;
    use crate::util::sie_guard::SieGuard;
    use core::cell::SyncUnsafeCell;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const CAP: usize = 1 << 17; // 128 KiB ring（2 的幂便于掩码）
    static BUF: SyncUnsafeCell<[u8; CAP]> = SyncUnsafeCell::new([0u8; CAP]);
    static HEAD: AtomicUsize = AtomicUsize::new(0);
    static TAIL: AtomicUsize = AtomicUsize::new(0);
    static LOCK: AtomicBool = AtomicBool::new(false);
    static READY: AtomicBool = AtomicBool::new(false);
    static DROPPED: AtomicUsize = AtomicUsize::new(0);

    pub fn set_ready(v: bool) {
        READY.store(v, Ordering::Release);
    }
    #[inline]
    pub fn is_ready() -> bool {
        READY.load(Ordering::Acquire)
    }

    #[inline]
    fn acquire() {
        while LOCK
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }
    #[inline]
    fn release() {
        LOCK.store(false, Ordering::Release);
    }

    #[inline]
    fn push_byte_locked(b: u8) {
        let head = HEAD.load(Ordering::Relaxed);
        let tail = TAIL.load(Ordering::Relaxed);
        if head.wrapping_sub(tail) >= CAP {
            // 满（生产快于 UART 物理速率）：丢最旧、计数，不阻塞生产者。
            TAIL.store(tail.wrapping_add(1), Ordering::Relaxed);
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
        unsafe {
            (*BUF.get())[head & (CAP - 1)] = b;
        }
        HEAD.store(head.wrapping_add(1), Ordering::Relaxed);
    }

    struct RingWriter;
    impl core::fmt::Write for RingWriter {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for &b in s.as_bytes() {
                if b == b'\n' {
                    push_byte_locked(b'\r');
                }
                push_byte_locked(b);
            }
            Ok(())
        }
    }

    /// 异步路径：把格式化输出推入 ring（快、不碰 UART），立即返回。
    pub fn push_fmt(args: core::fmt::Arguments) {
        let _sie = SieGuard::new();
        acquire();
        let _ = core::fmt::Write::write_fmt(&mut RingWriter, args);
        release();
    }

    /// 将 ring 中的完整行落到 UART，返回落盘字节数。
    ///
    /// 一旦开始发送一行，就持有全局 TX 锁直至该行的 `\n`，保证它不会被用户态
    /// `/dev/tty` 或直写探针从中间切开。若生产者尚未写完一行则暂不发送，下一轮再试；
    /// panic/shutdown 的 `flush_blocking` 仍会输出末尾不带换行的残片。
    pub fn drain_nonblocking() -> usize {
        let _sie = SieGuard::new();
        let mut n = 0usize;
        acquire();
        loop {
            let tail = TAIL.load(Ordering::Relaxed);
            let head = HEAD.load(Ordering::Relaxed);
            if tail == head {
                break;
            }
            let mut end = tail;
            let complete = loop {
                if end == head {
                    break false;
                }
                let b = unsafe { (*BUF.get())[end & (CAP - 1)] };
                end = end.wrapping_add(1);
                if b == b'\n' {
                    break true;
                }
            };
            if !complete {
                break;
            }
            let _tx = lock_tx();
            let mut pos = tail;
            while pos != end {
                let b = unsafe { (*BUF.get())[pos & (CAP - 1)] };
                while !try_putchar_raw(b) {
                    core::hint::spin_loop();
                }
                pos = pos.wrapping_add(1);
            }
            TAIL.store(end, Ordering::Relaxed);
            n = n.wrapping_add(end.wrapping_sub(tail));
        }
        release();
        n
    }

    /// 阻塞全清：忙等把 ring 全部落 UART（panic/shutdown 用）。
    pub fn flush_blocking() {
        let _sie = SieGuard::new();
        acquire();
        let _tx = lock_tx();
        loop {
            let tail = TAIL.load(Ordering::Relaxed);
            if tail == HEAD.load(Ordering::Relaxed) {
                break;
            }
            let b = unsafe { (*BUF.get())[tail & (CAP - 1)] };
            while !try_putchar_raw(b) {
                core::hint::spin_loop();
            }
            TAIL.store(tail.wrapping_add(1), Ordering::Relaxed);
        }
        release();
    }
}

/// 控制台输出入口（print!/println! 与 log 都经此）。
#[cfg(feature = "smp")]
pub fn _print(args: core::fmt::Arguments) {
    if async_console::is_ready() {
        async_console::push_fmt(args); // 异步：入 ring 即返回
    } else {
        print_sync(args); // early-boot：flusher 未就绪，同步写
    }
}

// ── 异步控制台对外接口（os 侧 flusher 任务 / panic 调用）。全部仅 SMP 编译；
//    非 SMP 下无任何调用方（main flusher / panic flush / heartbeat 均 smp-gated），故不定义 → 单核零新增。──

/// 非阻塞 drain ring → UART，返回落盘字节数。SMP flusher 任务周期调用。
#[cfg(feature = "smp")]
pub fn console_drain() -> usize {
    async_console::drain_nonblocking()
}

/// 同步全清 ring（panic/shutdown 前调用）。
#[cfg(feature = "smp")]
pub fn console_flush() {
    async_console::flush_blocking()
}

/// 开启/关闭异步路径。os spawn flusher 后置 true；panic 入口置 false（走同步最可靠）。
#[cfg(feature = "smp")]
pub fn console_set_async(ready: bool) {
    async_console::set_ready(ready)
}

/// 直接写一段原始字节，不做 `\n` → `\r\n` 转换。
///
/// 这是用户态 `/dev/tty` 的统一发送入口；整个切片持有全局 TX 锁，避免与内核
/// 同步/异步输出发生字节级交织。内核格式化输出的 CRLF 转换仍由 `Stdout`/ring 完成。
pub fn console_write_bytes(bytes: &[u8]) {
    let _tx = lock_tx();
    for &b in bytes {
        uart::putchar_raw(b);
    }
}

/// [心跳] 直写 UART：绕过异步 ring，但仍与其它 UART 发送者共享全局 TX 锁。
/// 供 timer-IRQ 心跳在 flusher 饿死时仍能输出每核进度。
#[cfg(feature = "smp")]
pub fn console_emit_direct(bytes: &[u8]) {
    let _tx = lock_tx();
    for &b in bytes {
        while !uart::try_putchar_raw(b) {
            core::hint::spin_loop();
        }
    }
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
        // ★[借鉴·Chronix] 下 50 行沿用自 Chronix:hal/src/component/console/mod.rs
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        kernel_log::append(record);
        let color = match record.level() {
            log::Level::Error => 31, // Red
            log::Level::Warn => 93,  // BrightYellow
            log::Level::Info => 34,  // Blue
            log::Level::Debug => 32, // Green
            log::Level::Trace => 90, // BrightBlack
        };
        println!(
            "\u{1B}[{}m[{:>5}] {}\u{1B}[0m",
            color,
            record.level(),
            record.args(),
        );
    }
    fn flush(&self) {}
}

pub fn init() {
    static LOGGER: Logger = Logger;
    log::set_logger(&LOGGER).unwrap();
    log::set_max_level(match option_env!("LOG") {
        Some("OFF") => log::LevelFilter::Off,
        Some("ERROR") => log::LevelFilter::Error,
        Some("WARN") => log::LevelFilter::Warn,
        Some("INFO") => log::LevelFilter::Info,
        Some("DEBUG") => log::LevelFilter::Debug,
        Some("TRACE") => log::LevelFilter::Trace,
        _ => log::LevelFilter::Info,
    });
}

#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused)]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;

#[cfg(target_arch = "loongarch64")]
#[allow(unused)]
pub use loongarch64::*;
