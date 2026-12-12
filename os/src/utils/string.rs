//! 字符串处理相关的辅助工具

use crate::processor::context::SumGuard;
use alloc::string::String;

/// 将 C 风格（以 '\0' 结尾）的字符串转换为 Rust 的 String
pub fn c_str_to_string(ptr: *const u8) -> String {
    // 注意：此处不做任何边界校验，仅为内核打开访问用户内存的权限
    let _sum_guard = SumGuard::new();
    let mut cursor = ptr as usize;
    let mut text = String::new();
    loop {
        let byte = unsafe { (cursor as *const u8).read() };
        if byte == 0 {
            break;
        }
        text.push(byte as char);
        cursor += 1;
    }
    text
}
