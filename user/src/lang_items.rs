// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):user/src/lang_items.rs —— 原样保留 / 仅微调,特此声明并致谢。
use super::exit;

#[panic_handler]
fn panic_handler(panic_info: &core::panic::PanicInfo) -> ! {
    let err = panic_info.message();
    if let Some(location) = panic_info.location() {
        println!(
            "Panicked at {}:{}, {}",
            location.file(),
            location.line(),
            err
        );
    } else {
        println!("Panicked: {}", err);
    }
    exit(-1);
}
