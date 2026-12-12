use crate::timer::get_current_time_ns;
use alloc::collections::btree_map::Values;

use super::{get_current_time_ms, NSEC_PER_SEC};
use core::time::Duration;

use super::{MSEC_PER_SEC, USEC_PER_SEC};

#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
/// 系统调用使用的低精度时间结构 TimeVal（秒 + 微秒）
pub struct TimeVal {
    /// 秒部分
    pub sec: usize,
    /// 微秒部分
    pub usec: usize,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
/// 高精度时间结构 TimeSpec（秒 + 纳秒）
pub struct TimeSpec {
    /// 秒部分
    pub tv_sec: usize,
    /// 纳秒部分
    pub tv_nsec: usize,
}

impl TimeVal {
    /// 全零的 TimeVal 常量
    pub const ZERO: Self = Self { sec: 0, usec: 0 };

    /// 由总微秒数构造 TimeVal
    pub fn from_usec(usec: usize) -> Self {
        let (whole_sec, rest_usec) = (usec / USEC_PER_SEC, usec % USEC_PER_SEC);
        Self {
            sec: whole_sec,
            usec: rest_usec,
        }
    }

    /// 把 TimeVal 折算为总微秒数
    pub fn into_usec(&self) -> usize {
        self.sec * USEC_PER_SEC + self.usec
    }

    /// 判断取值是否合法
    pub fn is_valid(&self) -> bool {
        (self.sec as isize) > 0 && (self.usec as isize) >= 0 && self.usec < 1000_000
    }

    /// 判断是否为零值
    pub fn is_zero(&self) -> bool {
        matches!(self, Self { sec: 0, usec: 0 })
    }

    /// 以字节切片视角读取底层内存
    pub fn _as_bytes(time: &Self) -> &[u8] {
        let len = core::mem::size_of::<Self>();
        unsafe { core::slice::from_raw_parts((time as *const Self).cast::<u8>(), len) }
    }
}

impl From<Duration> for TimeVal {
    fn from(dur: Duration) -> Self {
        Self {
            sec: dur.as_secs() as usize,
            usec: dur.subsec_micros() as usize,
        }
    }
}

impl Into<Duration> for TimeVal {
    fn into(self) -> Duration {
        // usec * MSEC_PER_SEC 把微秒换算为纳秒（1 usec = 1000 ns）
        Duration::new(self.sec as u64, (self.usec * MSEC_PER_SEC) as u32)
    }
}

impl TimeSpec {
    pub const ZERO: Self = Self {
        tv_sec: 0,
        tv_nsec: 0,
    };

    /// 每毫秒对应的纳秒数：用于 ms <-> ns 之间的换算
    const NSEC_PER_MSEC: usize = NSEC_PER_SEC / MSEC_PER_SEC;

    /// 将 TimeSpec 折算为毫秒数
    pub fn into_ms(&self) -> usize {
        self.tv_sec * MSEC_PER_SEC + self.tv_nsec / Self::NSEC_PER_MSEC
    }

    /// 由毫秒数构造 TimeSpec
    pub fn from_ms(ms: usize) -> Self {
        Self {
            tv_sec: ms / MSEC_PER_SEC,
            tv_nsec: (ms % MSEC_PER_SEC) * Self::NSEC_PER_MSEC,
        }
    }

    /// 判断取值是否合法
    pub fn is_valid(&self) -> bool {
        (self.tv_sec as isize) >= 0 && (self.tv_nsec as isize) >= 0 && self.tv_nsec < 1000_000_000
    }

    /// 判断是否为零值
    pub fn is_zero(&self) -> bool {
        matches!(
            self,
            Self {
                tv_sec: 0,
                tv_nsec: 0
            }
        )
    }

    // 墙上时钟时间（在固定纪元基准上叠加自启动以来的耗时）
    pub fn wall_time() -> Self {
        const EPOCH_SEC: usize = 1_757_088_000;
        let elapsed = get_current_time_ns();
        Self {
            tv_sec: EPOCH_SEC + (elapsed / NSEC_PER_SEC) as usize,
            tv_nsec: elapsed % NSEC_PER_SEC,
        }
    }

    /// 以字节切片视角读取底层内存
    pub fn _as_bytes(time: &Self) -> &[u8] {
        let len = core::mem::size_of::<Self>();
        unsafe { core::slice::from_raw_parts((time as *const Self).cast::<u8>(), len) }
    }
}

impl From<Duration> for TimeSpec {
    fn from(dur: Duration) -> Self {
        Self {
            tv_sec: dur.as_secs() as usize,
            tv_nsec: dur.subsec_nanos() as usize,
            // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/timer/ffi.rs
        }
    }
}

impl Into<Duration> for TimeSpec {
    fn into(self) -> Duration {
        Duration::new(self.tv_sec as u64, self.tv_nsec as u32)
    }
}

/// 供 times 系统调用使用的时间统计结构
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Tms {
    /// 本进程用户态时间
    pub utime: usize,
    /// 本进程内核态时间
    pub stime: usize,
    /// 所有子进程累计用户态时间
    pub cutime: usize,
    /// 所有子进程累计内核态时间
    pub cstime: usize,
}

impl Tms {
    /// 构造一个全零的 Tms
    pub fn new() -> Self {
        Self {
            utime: 0,
            stime: 0,
            cutime: 0,
            cstime: 0,
        }
    }
    /// 依据 TimeRecorder 的统计结果构造 Tms。
    /// ★[onsite·W26] times(2) 的字段单位是【时钟滴答】(CLK_TCK=100,即 1 tick=10ms),非微秒。
    ///   原返微秒 → 放大 1 万倍,`time` 命令/getrusage 换算全错。1 tick = 10_000 us。
    pub fn from_time_recorder(recorder: &super::recoder::TimeRecorder) -> Self {
        // 子进程的用户态/内核态累计时间打包在同一个二元组里返回
        let (child_user, child_kernel) = recorder.child_time_pair();
        let to_ticks = |d: Duration| (d.as_micros() / 10_000) as usize;
        Self {
            utime: to_ticks(recorder.user_time()),
            stime: to_ticks(recorder.kernel_time()),
            cutime: to_ticks(child_user),
            cstime: to_ticks(child_kernel),
        }
    }
}
