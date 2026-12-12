// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):user/src/bin/echo.rs —— 原样保留 / 仅微调,特此声明并致谢。
#![no_std]
#![no_main]
#![feature(str_from_raw_parts)]

use core::str;

#[macro_use]
extern crate user_lib;

#[no_mangle]
pub fn main(args: &[&str]) -> i32 {
    for s in &args[1..] {
        print!("{} ", s);
    }
    print!("\n");
    0
}
