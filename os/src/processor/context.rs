//! [`TaskContext`] 的实现
use alloc::sync::Arc;
use hal::instruction::{Instruction, InstructionHal};

use super::processor::current_processor;

/// 以 RAII 方式守护 SUM 标志的卫士
///
/// 构造时让当前核的 SUM 计数自增（必要时置位硬件 SUM），析构时自减
/// （归零时清除硬件 SUM）。
#[repr(C)]
#[derive(Debug)]
pub struct SumGuard {}

impl SumGuard {
    #[allow(dead_code)]
    /// 新建一个 [`SumGuard`]
    #[inline(always)]
    pub fn new() -> Self {
        current_processor().env_mut().sum_inc();
        Self {}
        // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/processor/context.rs
    }
}

impl Drop for SumGuard {
    fn drop(&mut self) {
        current_processor().env_mut().sum_dec();
    }
}

impl Clone for SumGuard {
    fn clone(&self) -> Self {
        Self::new()
    }
}

/// 用于守护 SUM 标志的环境上下文
pub struct EnvContext {
    /// 允许内核态访问用户内存的计数标志
    sum_flag: usize,
}

impl EnvContext {
    /// 新建一个 [`EnvContext`]
    pub const fn new() -> Self {
        Self { sum_flag: 0 }
    }

    /// SUM 计数自增（内核常驻 SUM：不再写硬件 CSR）
    #[inline(always)]
    pub fn sum_inc(&mut self) {
        // ★[T2 内核常驻 SUM] SUM 由 trap 入口（__trap_from_user）在每次 U->S
        // 陷入时统一 csrs 置位，并由 auto_sum 在任务切入时重新置位；因此内核态
        // SUM 恒为 1，这里不再逐句柄写特权寄存器，仅保留计数簿记。
        self.sum_flag += 1;
    }

    /// SUM 计数自减（内核常驻 SUM：不再写硬件 CSR）
    #[inline(always)]
    pub fn sum_dec(&mut self) {
        // 仅回退计数；归零也不清除硬件 SUM（内核态 SUM 常驻）。
        self.sum_flag -= 1;
    }

    /// 任务切入时重新置位 SUM（内核常驻 SUM：无条件置位）
    #[inline(always)]
    pub unsafe fn auto_sum(&self) {
        // 另一任务的 __restore 会把用户 sstatus（SUM=0）写回，切入本任务后
        // 必须无条件重新置位 SUM，保证内核态可访问用户内存。
        Instruction::set_sum();
    }

    /// 切换到目标环境对应的 SUM 标志状态
    #[inline(always)]
    pub fn change_env(&self, target: &Self) {
        unsafe {
            target.auto_sum();
        }
    }
}
