//! 作用域计时辅助：构造时记录起点，析构时打印经过的时长。
use core::time::Duration;

use hal::println;

use crate::timer::get_current_time_duration;

/// RAII 计时哨兵：在离开作用域（Drop）时输出 `name` 与累计耗时。
pub struct TimerGuard<'guard> {
    /// 计时标签，用于区分不同的计时点。
    pub name: &'guard str,
    /// 计时起点，构造时由当前时间填充。
    pub start: Duration,
}

impl<'guard> TimerGuard<'guard> {
    /// 以当前时刻为起点新建一个计时哨兵。
    pub fn new(name: &'guard str) -> Self {
        let start = get_current_time_duration();
        Self { name, start }
    }
}

impl<'guard> Drop for TimerGuard<'guard> {
    fn drop(&mut self) {
        let elapsed = get_current_time_duration().saturating_sub(self.start);
        println!("{} {:?}", self.name, elapsed);
    }
}
