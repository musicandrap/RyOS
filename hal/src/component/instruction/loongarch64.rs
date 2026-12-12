// ★[借鉴·Chronix] 下 68 行沿用自 Chronix:hal/src/component/instruction/loongarch64.rs
use loongArch64::register::{self, ecfg::LineBasedInterrupt};

use crate::{
    constant::{Constant, ConstantsHal},
    println,
};

const POWEROFF_REG_MMIO: usize = 0x8000_0000_100e_001c;
const POWEROFF_VALUE: u8 = 0x34;

/// 向目标核发送内核唯一使用的 IPI action bit 0。
///
/// 上游 `send_ipi_single(cpu, 1)` 会为稀疏 action 通用地扫描全部 32 位；
/// 调度唤醒热路径始终只发 bit 0，直接写一次 IOCSR 可保持完全相同的硬件语义。
#[inline(always)]
fn send_kernel_ipi(hartid: usize) {
    use loongArch64::consts::{
        IOCSR_IPI_SEND_BLOCKING, IOCSR_IPI_SEND_CPU_SHIFT, LOONGARCH_IOCSR_IPI_SEND,
    };

    assert!(
        hartid < (1usize << 10),
        "LoongArch IPI target CPU out of range"
    );
    let value = IOCSR_IPI_SEND_BLOCKING | ((hartid as u32) << IOCSR_IPI_SEND_CPU_SHIFT) | 0;
    unsafe {
        core::arch::asm!(
            "iocsrwr.w {value}, {addr}",
            value = in(reg) value,
            addr = in(reg) LOONGARCH_IOCSR_IPI_SEND,
            options(nostack)
        );
    }
}

/// 切换 LoongArch 低半地址空间的页表根与 ASID。
///
/// OS 层只依赖 HAL 暴露的上下文切换语义，避免直接绑定具体寄存器 crate。
/// PGDL 必须先于 ASID 发布，使随后带新 ASID 的取指/访存只会观察到新根。
#[inline(always)]
pub fn set_page_table_root_and_asid(pgdl: usize, asid: usize) {
    register::pgdl::set_base(pgdl);
    register::asid::set_asid(asid);
}

/// 返回当前 LoongArch 低半地址空间页表根。
#[inline(always)]
pub fn page_table_root() -> usize {
    register::pgdl::read().base()
}

/// 返回实现提供的硬件 ASID 位宽。
#[inline(always)]
pub fn hardware_asid_width() -> usize {
    register::asid::read().asid_width()
}

/// Search the current ASID's 8 KiB TLB pair and replace a negative half with
/// the two authoritative leaf PTEs.
///
/// The caller serializes the current address space, keeps local interrupts
/// disabled for this ordinary-TLB-CSR sequence, and falls back to INVTLB when
/// this function returns `false`.
#[inline]
pub unsafe fn replace_negative_tlb_pair(vaddr: usize, even_pte: usize, odd_pte: usize) -> bool {
    use loongArch64::register::{tlbehi, tlbelo0, tlbelo1, tlbidx};

    let pair_addr = vaddr & !(Constant::PAGE_SIZE * 2 - 1);
    tlbehi::set_vppn(Constant::VA_WIDTH, pair_addr >> 13);
    core::arch::asm!("tlbsrch", options(nostack));
    if tlbidx::read().ne() {
        return false;
    }

    // TLBRD distinguishes an allocated TLB slot from an invalid slot and
    // exposes both page halves.  The slot itself may be present while the
    // faulting half has V=0; that is the negative translation repaired here.
    core::arch::asm!("tlbrd", options(nostack));
    if tlbidx::read().ne() {
        return false;
    }
    let old_even = tlbelo0::read().raw();
    let old_odd = tlbelo1::read().raw();
    let fault_half = if vaddr & Constant::PAGE_SIZE == 0 {
        old_even
    } else {
        old_odd
    };
    if fault_half & 1 != 0 {
        return false;
    }

    // TLBSRCH/TLBRD preserve the matching index.  Restore the 4 KiB page size
    // and make the slot present before writing both complete PTE halves.
    tlbidx::set_ps(Constant::PAGE_SIZE_BITS);
    tlbidx::set_ne(false);
    core::arch::asm!(
        "csrwr {even}, 0x12",
        "csrwr {odd}, 0x13",
        "dbar 0",
        "tlbwr",
        even = inout(reg) even_pte => _,
        odd = inout(reg) odd_pte => _,
        options(nostack)
    );
    true
}

use super::{Instruction, InstructionHal};

impl InstructionHal for Instruction {
    unsafe fn tlb_flush_addr(vaddr: usize) {
        core::arch::asm!(
            r"
            dbar 0
            invtlb 0x5, $zero, {0}
            ", 
            in(reg) vaddr,
            options(nostack)
        );
    }

    unsafe fn tlb_flush_all() {
        core::arch::asm!(
            r"
            dbar 0
            invtlb 0x0, $r0, $r0
            ",
            options(nostack)
        );
    }

    unsafe fn enable_interrupt() {
        register::crmd::set_ie(true);
    }

    unsafe fn disable_interrupt() {
        register::crmd::set_ie(false);
    }

    unsafe fn enable_timer_interrupt() {
        // ECFG.LIE 是整字段覆盖写，不是 set-bit。保留已开启的外部中断/IPI，
        // 否则后调用的任意一种 enable 都会把其余中断源静默关掉。
        let lie = register::ecfg::read().lie();
        register::ecfg::set_lie(lie | LineBasedInterrupt::TIMER);
    }

    unsafe fn is_interrupt_enabled() -> bool {
        register::crmd::read().ie()
    }

    unsafe fn clear_sum() {
        // do nothing
    }

    unsafe fn set_sum() {
        // do nothing
    }

    unsafe fn shutdown(failure: bool) -> ! {
        Instruction::disable_interrupt();
        println!("[CINPHAL] system shutdown, failure: {}", failure);
        (POWEROFF_REG_MMIO as *mut u8).write_volatile(POWEROFF_VALUE);
        loop {}
    }

    fn hart_start(hartid: usize, _opaque: usize) {
        loongArch64::ipi::csr_mail_send(
            Constant::KERNEL_ENTRY_PA as u64 | 0x9000_0000_0000_0000,
            hartid,
            0,
        );
        send_kernel_ipi(hartid);
    }

    fn wait_for_interrupt() {
        // LoongArch `idle` 需要 level 操作数（否则汇编 "too few operands"）。idle 0 = 标准空闲。
        // 仅 SMP 路径(executor run_until_shutdown 的 idle WFI、mmio_blk 的 io_wait_yield)调用本函数；单核从不调用 → 该函数被 DCE，单核 la 不受影响。
        unsafe { core::arch::asm!("idle 0") };
    }

    // ★[借鉴·Chronix] 下 41 行沿用自 Chronix:hal/src/component/instruction/loongarch64.rs
    fn set_tp(hartid: usize) {
        unsafe {
            core::arch::asm!(
                "move $tp, {}",
                in(reg) hartid,
            );
        }
    }

    fn get_tp() -> usize {
        let mut tp: usize;
        unsafe {
            core::arch::asm!(
                "move {}, $tp",
                out(reg) tp,
            );
        }
        tp
    }

    fn set_float_status_clean() {
        // LoongArch 没有 RISC-V sstatus.FS 那样的硬件 Clean/Dirty 状态机。
        // FloatContext::restore 按当前任务是否实际使用过 FP/LSX/LASX
        // 一次性配置 EUEN；这里保留架构中立 HAL 入口，不再用 per-CPU
        // bool 在每次 trap return 后反复制造 FPD。
    }

    fn sync_instruction_cache(_hart_mask: usize) -> bool {
        unsafe {
            core::arch::asm!("dbar 0", "ibar 0", options(nostack));
        }
        true
    }

    unsafe fn enable_external_interrupt() {
        let lie = register::ecfg::read().lie();
        register::ecfg::set_lie(
            lie | LineBasedInterrupt::HWI0
                | LineBasedInterrupt::HWI1
                | LineBasedInterrupt::HWI2
                | LineBasedInterrupt::HWI3
                | LineBasedInterrupt::HWI4
                | LineBasedInterrupt::HWI5
                | LineBasedInterrupt::HWI6
                | LineBasedInterrupt::HWI7,
        );
    }

    /// ★ IPI kick: 同时开启 IOCSR action 位与 ECFG 本地 IPI 线。
    unsafe fn enable_software_interrupt() {
        use loongArch64::consts::{
            LOONGARCH_IOCSR_IPI_CLEAR, LOONGARCH_IOCSR_IPI_EN, LOONGARCH_IOCSR_IPI_STATUS,
        };
        use loongArch64::iocsr::{iocsr_read_w, iocsr_write_w};

        // send_ipi_single(..., 1) 发送 action bit 0。QEMU 的 LoongArch IPI 控制器
        // 只在 status & en != 0 时拉高 CPU IPI 线；Linux 也在每核初始化时
        // 写 IOCSR_IPI_EN。保留已有 action 位，只补本内核使用的 bit 0。
        const KERNEL_IPI_ACTION: u32 = 1;

        // 次级核由同一 action 唤醒启动，进内核后 IOCSR 可能留有启动
        // pending。在对外发布 HART_ONLINE 之前清掉该历史状态，避免刚开线
        // 就陷入一次无软件 mailbox 内容的伪 IPI。
        let stale = iocsr_read_w(LOONGARCH_IOCSR_IPI_STATUS);
        if stale != 0 {
            iocsr_write_w(LOONGARCH_IOCSR_IPI_CLEAR, stale);
        }
        let enabled = iocsr_read_w(LOONGARCH_IOCSR_IPI_EN);
        iocsr_write_w(LOONGARCH_IOCSR_IPI_EN, enabled | KERNEL_IPI_ACTION);
        // IOCSR 是设备寄存器窗口；在对外发布 HART_ONLINE 前确保
        // enable/clear 写已到达中断控制器（对应 Linux IPI clear 后的 wbflush）。
        core::arch::asm!("dbar 0", options(nostack));

        let lie = register::ecfg::read().lie();
        register::ecfg::set_lie(lie | LineBasedInterrupt::IPI);
    }

    /// ★ IPI:LoongArch64 通过 IOCSR 的 IPI_STATUS/IPI_CLEAR 寄存器应答核间中断。
    unsafe fn clear_software_interrupt() {
        // 读挂起向量再写回 IPI_CLEAR 清除；若不清，中断线保持有效，trap 返回后会立即
        // 重入 → 死循环。这是 SMP 下收到 IPI 后必须做的硬件应答（与 riscv 清 SSIP 对应）。
        use loongArch64::consts::{LOONGARCH_IOCSR_IPI_CLEAR, LOONGARCH_IOCSR_IPI_STATUS};
        use loongArch64::iocsr::{iocsr_read_w, iocsr_write_w};
        let status = iocsr_read_w(LOONGARCH_IOCSR_IPI_STATUS);
        if status != 0 {
            iocsr_write_w(LOONGARCH_IOCSR_IPI_CLEAR, status);
            // 在 trap 返回前保证 CLEAR 写已生效，否则电平型 IPI 线可立即重入。
            core::arch::asm!("dbar 0", options(nostack));
        }
    }

    /// ★ IPI kick: LoongArch64 uses its own IPI mechanism
    fn send_ipi(hartid: usize) {
        send_kernel_ipi(hartid);
    }
}
