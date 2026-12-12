// ★[借鉴·Chronix] 本文件整体沿用自 Chronix(GPLv3):hal/src/component/entry/riscv64.rs —— 原样保留 / 仅微调,特此声明并致谢。
use crate::{
    constant::{Constant, ConstantsHal},
    entry::BOOT_STACK,
    instruction::{Instruction, InstructionHal},
    println,
    timer::{Timer, TimerHal},
};
use core::{arch::global_asm, sync::atomic::Ordering};

use super::RUNNING_PROCESSOR;

#[repr(C, align(4096))]
pub struct BootPageTable([u64; Constant::PTES_PER_PAGE]);

pub static mut BOOT_PAGE_TABLE: BootPageTable = {
    let mut arr: [u64; Constant::PTES_PER_PAGE] = [0; Constant::PTES_PER_PAGE];
    arr[2] = (0x80000 << 10) | 0xcf;
    arr[256] = (0x00000 << 10) | 0xcf;
    // ★[大内存启动] 高半区直映 1G 巨页从仅 1 页(PA 2G..3G)扩到覆盖整个 MEMORY_END 上限:
    //   索引 256+k 映 PA k*1G,k=2..(MEMORY_END>>30)。boot 阶段(启 satp 后、KVMSPACE 就绪前)
    //   FDT 探测/帧分配器初始化即可触达 1G 以上物理内存;多映不存在的物理页无害(不访问即不生效)。
    let mut gb = 2;
    while gb < (Constant::MEMORY_END >> 30) {
        arr[256 + gb] = (((gb as u64) * 0x40000) << 10) | 0xcf;
        gb += 1;
    }
    BootPageTable(arr)
};

const VIRT_RAM_OFFSET: usize = Constant::KERNEL_ADDR_SPACE.start;

#[naked]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
unsafe extern "C" fn _start(id: usize) -> ! {
    core::arch::naked_asm!(
        // 1. set boot stack
        // a0 = processor_id
        // sp = boot_stack + (hartid + 1) * 64KB
        "
            .attribute arch, \"rv64gc\"
            mv      tp, a0
            addi    t0, a0, 1
            li      t1, {boot_stack_size}
            mul     t0, t0, t1                // t0 = (hart_id + 1) * boot_stack_size
            la      sp, {boot_stack}
            add     sp, sp, t0                // set boot stack
        ",
        // 2. enable sv39 page table
        // satp = (8 << 60) | PPN(page_table)
        "
            la      t0, {page_table}
            srli    t0, t0, 12
            li      t1, 8 << 60
            or      t0, t0, t1
            csrw    satp, t0
            sfence.vma
        ",
        // 3. enable float register
        "
            li   t0, (0b01 << 13)
            csrs sstatus, t0 
        ",
        // 4. jump to rust_main
        // add virtual address offset to sp and pc
        "
            li      t2, {virt_ram_offset}
            or      sp, sp, t2
            la      a2, {entry}
            or      a2, a2, t2
            jalr    a2                      // call rust_main
        ",
        boot_stack_size = const Constant::KERNEL_STACK_SIZE,
        boot_stack = sym BOOT_STACK,
        page_table = sym BOOT_PAGE_TABLE,
        entry = sym rust_main,
        virt_ram_offset = const VIRT_RAM_OFFSET,
    )
}

// ★[决赛 -m 16G] a1 = OpenSBI 递交的 DTB 物理地址(_start 汇编不碰 a1,jalr 时原样传入;
//   副核由 hart_start(hartid, opaque=0) 唤起,a1=0 不覆写)。BSP 存入 BOOT_DTB_PA(.data,
//   不受 clear_bss 影响)供 os 侧按 /memory /cpus 实测 -m 与 -smp。
pub(crate) fn rust_main(id: usize, dtb_pa: usize) {
    Instruction::set_tp(id);
    let is_first = RUNNING_PROCESSOR.fetch_add(1, Ordering::AcqRel) == 0;
    if is_first {
        super::clear_bss();
        super::BOOT_DTB_PA.store(dtb_pa, Ordering::Release);
        crate::console::init();
        print_info();
        let _ = unsafe { super::_main_for_arch(id, true) };
    } else {
        let _ = unsafe { super::_main_for_arch(id, false) };
    }

    RUNNING_PROCESSOR.fetch_sub(1, Ordering::AcqRel);
    // SMP shutdown deliberately leaves secondary harts parked in WFI after
    // they drain.  Waiting for the last hart to return therefore deadlocks.
    // The boot hart owns machine shutdown once its OS main loop returns.
    if is_first {
        unsafe { Instruction::shutdown(false) }
    }

    loop {}
}

fn print_info() {
    println!("\u{1B}[36m\n{}\u{1B}[0m", super::BANNER);
    println!("[CINPHAL] PA_LEN: {}", 56);
    println!("[CINPHAL] VA_LEN: {}", 39);
    println!("[CINPHAL] Frequency: {} Hz", Timer::get_timer_freq());
    println!("[CINPHAL] start address: {:#x}", _start as usize);
    println!("");
}
