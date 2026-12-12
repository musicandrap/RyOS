// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/console/loongarch64.rs —— 原样保留 / 仅微调,特此声明并致谢。
pub use super::uart::{console_getchar, console_putchar};

impl core::fmt::Write for super::Stdout {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // 与 RV 一致地发送 UTF-8 原始字节，不能把 Unicode 标量截成 u8。
        for &byte in s.as_bytes() {
            console_putchar(byte as usize);
        }
        Ok(())
    }
}
