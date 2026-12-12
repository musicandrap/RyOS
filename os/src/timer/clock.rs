//! 各类时钟定义
//! 时钟既可能是系统级、对所有进程可见的，
//! 也可能是仅在单个进程内部计时的进程级时钟。
//! 更多细节可参阅 Linux 手册。

use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::sync::mutex::SpinNoIrqLock;

/// 需要单独记录的全局时钟数量（与具体任务无关）
pub const SUPPORT_CLOCK_NUM: usize = 2;

/// 可设置的系统级时钟，反映真实（墙上）时间；
/// 修改它需要相应权限。
pub const CLOCK_REALTIME: usize = 0;

/// 不可设置的系统级单调时钟，
/// 按 POSIX 说法是从「过去某个未指定时刻」起持续递增。
pub const CLOCK_MONOTONIC: usize = 1;

/// 计量本进程（即进程内全部线程）所消耗 CPU 时间的时钟。
/// 在 Linux 上该时钟不可设置。
pub const CLOCK_PROCESS_CPUTIME_ID: usize = 2;

/// 计量当前线程所消耗 CPU 时间的时钟。
/// 在 Linux 上该时钟不可设置。
pub const CLOCK_THREAD_CPUTIME_ID: usize = 3;

/// 与 CLOCK_MONOTONIC 类似，但给出的是原始硬件时间，
/// 既不受 NTP 调整影响，也不受 adjtime(3) 渐进式修正影响。
pub const CLOCK_MONOTONIC_RAW: usize = 4;

/// CLOCK_REALTIME 的低精度高速版本，
/// 适用于需要极快但不要求高分辨率的时间戳场景。
pub const CLOCK_REALTIME_COARSE: usize = 5;

/// CLOCK_MONOTONIC 的低精度高速版本，
/// 适用于需要极快但不要求高分辨率的时间戳场景。
pub const CLOCK_MONOTONIC_COARSE: usize = 6;

/// 不可设置的系统级时钟，与 CLOCK_MONOTONIC 基本相同，
/// 区别在于它还把系统挂起期间的时间计入在内。
pub const CLOCK_BOOTTIME: usize = 7;

/// 各全局时钟的偏移量。`Duration` 不是单字原子值，所以
/// SMP 下不能用 `static mut` 让读写与 clock_settime 竞争。
static CLOCK_DEVIATION: SpinNoIrqLock<[Duration; SUPPORT_CLOCK_NUM]> =
    SpinNoIrqLock::new([Duration::ZERO; SUPPORT_CLOCK_NUM]);

/// CLOCK_REALTIME 每次跳变都推进代际，timerfd 用它实现
/// TFD_TIMER_CANCEL_ON_SET，而不必把一个裸指针挂在时钟状态上。
static REALTIME_EPOCH: AtomicU64 = AtomicU64::new(1);

#[inline]
pub fn clock_deviation(clock_id: usize) -> Duration {
    CLOCK_DEVIATION.lock()[clock_id]
}

/// 原子发布新偏移并返回新的实时钟代际。
pub fn set_clock_deviation(clock_id: usize, value: Duration) -> u64 {
    let mut deviations = CLOCK_DEVIATION.lock();
    deviations[clock_id] = value;
    if clock_id == CLOCK_REALTIME {
        REALTIME_EPOCH
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    } else {
        REALTIME_EPOCH.load(Ordering::Acquire)
    }
}

/// Read the realtime offset and its generation as one coherent snapshot.
pub fn realtime_snapshot() -> (Duration, u64) {
    let deviations = CLOCK_DEVIATION.lock();
    (
        deviations[CLOCK_REALTIME],
        REALTIME_EPOCH.load(Ordering::Acquire),
    )
}

#[inline]
pub fn realtime_epoch() -> u64 {
    REALTIME_EPOCH.load(Ordering::Acquire)
}

const SECONDS_PER_DAY: u64 = 86_400;

const fn is_leap_year(year: u32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

const fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Convert a validated UTC calendar timestamp into Unix seconds.
///
/// This runs once during boot.  The deliberately simple year/month walk is
/// easier to audit than a compact civil-date formula and costs only a few
/// dozen iterations for contemporary dates.
const fn unix_seconds_from_utc(
    year: u32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<u64> {
    if year < 1970
        || month == 0
        || month > 12
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut days = 0u64;
    let mut y = 1970;
    while y < year {
        days += if is_leap_year(y) { 366 } else { 365 };
        y += 1;
    }

    let mut m = 1;
    while m < month {
        days += days_in_month(year, m) as u64;
        m += 1;
    }
    days += (day - 1) as u64;

    Some(days * SECONDS_PER_DAY + hour as u64 * 3_600 + minute as u64 * 60 + second as u64)
}

const _: () = {
    match unix_seconds_from_utc(1970, 1, 1, 0, 0, 0) {
        Some(0) => {}
        _ => panic!("Unix epoch conversion is incorrect"),
    }
    match unix_seconds_from_utc(2000, 1, 1, 0, 0, 0) {
        Some(946_684_800) => {}
        _ => panic!("leap-year conversion is incorrect"),
    }
    match unix_seconds_from_utc(2026, 7, 30, 0, 0, 0) {
        Some(1_785_369_600) => {}
        _ => panic!("contemporary date conversion is incorrect"),
    }
};

#[cfg(target_arch = "riscv64")]
fn platform_rtc_unix_seconds() -> Option<u64> {
    use core::ptr::read_volatile;
    use hal::constant::{Constant, ConstantsHal};

    // QEMU virt exposes a google,goldfish-rtc at PA 0x101000.  Reading
    // TIME_LOW latches TIME_HIGH; the 64-bit value is nanoseconds since the
    // Unix epoch selected by `-rtc base=utc`.
    const GOLDFISH_RTC_PA: usize = 0x0010_1000;
    let base = Constant::KERNEL_ADDR_SPACE.start | GOLDFISH_RTC_PA;
    let low = unsafe { read_volatile(base as *const u32) } as u64;
    let high = unsafe { read_volatile((base + 4) as *const u32) } as u64;
    let nanoseconds = (high << 32) | low;
    Some(nanoseconds / 1_000_000_000)
}

#[cfg(target_arch = "loongarch64")]
fn platform_rtc_unix_seconds() -> Option<u64> {
    use core::ptr::{read_volatile, write_volatile};

    // QEMU loongarch64 virt exposes an LS7A RTC at PA 0x100d0100.  MMIO must
    // use the uncached DMW (0x8000...), not the cached kernel direct map.
    const LS7A_RTC_PA: usize = 0x100d_0100;
    const DMW_UNCACHED: usize = 0x8000_0000_0000_0000;
    const TOY_READ0: usize = 0x2c;
    const TOY_READ1: usize = 0x30;
    const RTC_CTRL: usize = 0x40;
    const RTC_CTRL_EO: u32 = 1 << 8;
    const RTC_CTRL_TOY_ENABLE: u32 = 1 << 11;

    let base = DMW_UNCACHED | LS7A_RTC_PA;
    let ctrl_ptr = (base + RTC_CTRL) as *mut u32;
    let ctrl = unsafe { read_volatile(ctrl_ptr) };
    unsafe {
        write_volatile(ctrl_ptr, ctrl | RTC_CTRL_EO | RTC_CTRL_TOY_ENABLE);
    }

    // SYS_TOYREAD1 returns struct tm::tm_year (years since 1900);
    // SYS_TOYREAD0 packs month/day/hour/minute/second.
    let year = unsafe { read_volatile((base + TOY_READ1) as *const u32) } + 1900;
    let toy = unsafe { read_volatile((base + TOY_READ0) as *const u32) };
    let month = (toy >> 26) & 0x3f;
    let day = (toy >> 21) & 0x1f;
    let hour = (toy >> 16) & 0x1f;
    let minute = (toy >> 10) & 0x3f;
    let second = (toy >> 4) & 0x3f;
    unix_seconds_from_utc(year, month, day, hour, minute, second)
}

/// Initialize CLOCK_REALTIME from the RTC supplied by the official QEMU
/// topology.  A malformed RTC value is a platform contract violation: using a
/// fabricated date would silently corrupt file timestamps and build-system
/// dependency decisions, so fail at boot instead.
pub fn init_realtime_from_rtc() {
    let epoch_seconds =
        platform_rtc_unix_seconds().expect("official QEMU RTC returned an invalid date");
    let elapsed = crate::timer::get_current_time_duration();
    let base = Duration::from_secs(epoch_seconds).saturating_sub(elapsed);
    set_clock_deviation(CLOCK_REALTIME, base);
}
