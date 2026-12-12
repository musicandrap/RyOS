// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):user/src/bin/float_test.rs —— 原样保留 / 仅微调,特此声明并致谢。
#![no_std]
#![no_main]

#[macro_use]
extern crate user_lib;
use user_lib::{fork, wait};

#[no_mangle]
pub fn main() -> i32 {
    let mut res = 1.5 + 3.4;
    if fork() == 0 {
        res += 7.6;
        println!("res in child = {}", res);
    } else {
        let mut exit_code: i32 = 0;
        let _pid = wait(&mut exit_code);
        println!("res in parent = {}", res);
    }
    0
}
