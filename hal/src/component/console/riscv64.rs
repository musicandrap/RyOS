// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/console/riscv64.rs —— 原样保留 / 仅微调,特此声明并致谢。
// impl core::fmt::Write for crate::component::console::Stdout {
//     fn write_str(&mut self, s: &str) -> core::fmt::Result {
//         for c in s.chars() {
//             #[allow(deprecated)]
//             sbi_rt::legacy::console_putchar(c as usize);
//         }
//         Ok(())
//     }
// }

// /// use sbi call to putchar in console (qemu uart handler)
// pub fn console_putchar(c: usize) {
//     #[allow(deprecated)]
//     sbi_rt::legacy::console_putchar(c);
// }

// /// use sbi call to getchar from console (qemu uart handler)
// pub fn console_getchar() -> usize {
//     #[allow(deprecated)]
//     sbi_rt::legacy::console_getchar()
// }

pub use super::uart::{console_getchar, console_putchar};

impl core::fmt::Write for super::Stdout {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // UART 发送的是字节流。逐 `char` 后再截成 u8 会破坏所有非 ASCII
        // 字符（例如“缺”U+7F3A 会只剩低字节 0x3A，即 ':'）。
        for &byte in s.as_bytes() {
            console_putchar(byte as usize);
        }
        Ok(())
    }
}
