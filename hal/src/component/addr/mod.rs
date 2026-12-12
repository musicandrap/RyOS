// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/addr/mod.rs —— 原样保留 / 仅微调,特此声明并致谢。
#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused)]
pub use riscv64::*;

#[cfg(target_arch = "loongarch64")]
mod loongarch64;

#[cfg(target_arch = "loongarch64")]
pub use loongarch64::*;

mod common;

pub use common::*;
