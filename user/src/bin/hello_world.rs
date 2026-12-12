// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):user/src/bin/hello_world.rs —— 原样保留 / 仅微调,特此声明并致谢。
#![no_std]
#![no_main]

#[macro_use]
extern crate user_lib;

#[no_mangle]
pub fn main() -> i32 {
    println!("Hello world from user mode program!");
    0
}
