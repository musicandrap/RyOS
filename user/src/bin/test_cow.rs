// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):user/src/bin/test_cow.rs —— 原样保留 / 仅微调,特此声明并致谢。
#![no_std]
#![no_main]

#[macro_use]
extern crate user_lib;

use user_lib::{brk, fork, wait};

#[no_mangle]
pub fn main() -> i32 {
    let p = brk(0);
    brk(p as usize + 1024);

    let x = unsafe { &mut *(p as *mut usize) };
    *x = 132;
    if fork() == 0 {
        println!("child: x = {}", x);
        *x = 169;
        println!("child: x = {}", x);
    } else {
        let mut exit_code: i32 = 0;
        let pid = wait(&mut exit_code);
        if pid == -1 {
            return -1;
        }
        println!("parent: x = {}", x);
    }
    0
}
