//! 优化的 `memcpy` / `memset` —— 覆盖 `compiler_builtins` 的通用实现。
//!
//! # 为什么要覆盖
//!
//! QEMU 结构探针(内核 PC 直方图,77 crate 采样)实测:**`compiler_builtins` 的 `memcpy`
//! 是全内核第一热点**。
//!
//! | 位置 | 占内核指令 | 实现 |
//! |---|---|---|
//! | `memcpy+0xae` | **17.08%** | 源非对齐路径:`ld/srl/sll/or/sd` 移位拼接,**9 条指令搬 8 字节** |
//! | `memcpy+0x50` | 8.40% | 双对齐路径:`ld/sd/addi/addi/bltu`,**5 条指令搬 8 字节** |
//! | `memset+0x54` | 7.69% | 同样未展开 |
//!
//! 整体实测 **0.9 指令/字节**;循环体没有任何展开,每 8 字节都要付一次
//! 指针自增与回边分支。展开后可摊薄到 ~2.5 指令/8 字节(对齐)与 ~6 指令/8 字节(非对齐)。
//!
//! 搬运总量 8.77GB,其中 48% 来自 `UserTaskFut::poll`(async 状态机每次陷入搬 1570B 的
//! syscall future),另一大头是页缓存/用户缓冲区拷贝——都无法靠改调用点消除,只能让
//! 搬运本身更快。
//!
//! # 为什么整段用内联汇编
//!
//! 用 Rust 写字节/字拷贝循环时,LLVM 的 loop-idiom-recognize 会把循环**识别回
//! `memcpy`/`memset` 调用**;而本函数正是 `memcpy` 本身 → **无限递归,开机即挂**。
//! 全部用 `asm!` 写死循环体,LLVM 无从识别,彻底杜绝这条路。同时也保证了指令序列
//! 与上面的分析一一对应,不受优化等级影响。
//!
//! # 语义
//!
//! 与 C 标准一致:`memcpy` 要求源目的不重叠(重叠请走 `memmove`,仍由
//! `compiler_builtins` 提供);两者均返回 `dest`。非对齐处理沿用 Linux
//! `arch/riscv/lib/memcpy.S` 的思路——按对齐字读入、移位拼接后按对齐字写出,
//! 全程不产生非对齐访存,故不依赖硬件对非对齐访问的支持。

#[cfg(target_arch = "riscv64")]
use core::arch::asm;

/// 优化的 `memcpy`:目的地址先对齐到 8,再按"源是否同余"分双对齐 / 移位拼接两条路,
/// 分别做 8 路 / 4 路展开。
///
/// # Safety
/// 调用方须保证 `dest`/`src` 各自至少 `n` 字节可读写,且两区间不重叠。
#[no_mangle]
pub unsafe extern "C" fn memcpy(dest: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if n == 0 {
        return dest;
    }
    // 小块直接字节搬:对齐/展开的固定开销超过收益。
    if n < 16 {
        copy_bytes(dest, src, n);
        return dest;
    }

    // ① 把【目的】地址对齐到 8 字节。
    let head = (8 - (dest as usize & 7)) & 7;
    if head != 0 {
        copy_bytes(dest, src, head);
    }
    let d = dest.add(head);
    let s = src.add(head);
    let mut rem = n - head;

    let done = if s as usize & 7 == 0 {
        copy_aligned(d, s as *const u64, rem)
    } else {
        copy_shifted(d, s, rem)
    };
    rem -= done;

    // ③ 尾巴不足一个字的部分。
    if rem != 0 {
        copy_bytes(d.add(done), s.add(done), rem);
    }
    dest
}

/// 优化的 `memset`:目的对齐后按 8 路展开写字。
///
/// # Safety
/// 调用方须保证 `dest` 至少 `n` 字节可写。
#[no_mangle]
pub unsafe extern "C" fn memset(dest: *mut u8, c: i32, n: usize) -> *mut u8 {
    if n == 0 {
        return dest;
    }
    let b = c as u8;
    if n < 16 {
        set_bytes(dest, b, n);
        return dest;
    }
    let head = (8 - (dest as usize & 7)) & 7;
    if head != 0 {
        set_bytes(dest, b, head);
    }
    let d = dest.add(head);
    let mut rem = n - head;

    // 把字节铺满一个 u64:0x0101..01 * b
    let w = (b as u64).wrapping_mul(0x0101_0101_0101_0101);
    let done = set_words(d as *mut u64, w, rem);
    rem -= done;
    if rem != 0 {
        set_bytes(d.add(done), b, rem);
    }
    dest
}

/// 逐字节拷贝 `n` 字节(`n` 通常 < 16)。整段汇编,避免被折叠回 `memcpy` 调用。
#[cfg(target_arch = "riscv64")]
#[inline(always)]
unsafe fn copy_bytes(d: *mut u8, s: *const u8, n: usize) {
    if n == 0 {
        return;
    }
    asm!(
        "1:",
        "lbu  {t}, 0({s})",
        "sb   {t}, 0({d})",
        "addi {s}, {s}, 1",
        "addi {d}, {d}, 1",
        "addi {n}, {n}, -1",
        "bnez {n}, 1b",
        s = inout(reg) s => _,
        d = inout(reg) d => _,
        n = inout(reg) n => _,
        t = out(reg) _,
        options(nostack)
    );
}

/// 逐字节填充 `n` 字节。
#[cfg(target_arch = "riscv64")]
#[inline(always)]
unsafe fn set_bytes(d: *mut u8, b: u8, n: usize) {
    if n == 0 {
        return;
    }
    asm!(
        "1:",
        "sb   {b}, 0({d})",
        "addi {d}, {d}, 1",
        "addi {n}, {n}, -1",
        "bnez {n}, 1b",
        d = inout(reg) d => _,
        n = inout(reg) n => _,
        b = in(reg) b,
        options(nostack)
    );
}

/// 源、目的都 8 字节对齐:64 字节(8 字)一轮展开,再收 8 字节尾。
/// 返回实际搬运的字节数(8 的倍数)。
#[cfg(target_arch = "riscv64")]
#[inline(always)]
unsafe fn copy_aligned(d: *mut u8, s: *const u64, rem: usize) -> usize {
    let done = rem & !7;
    if done == 0 {
        return 0;
    }
    let mut cnt = done;
    let mut dp = d;
    let mut sp = s;
    asm!(
        // 8 字(64 字节)一轮
        "2:",
        "li   {t0}, 64",
        "bltu {n}, {t0}, 3f",
        "ld   {a0},  0({s})",
        "ld   {a1},  8({s})",
        "ld   {a2}, 16({s})",
        "ld   {a3}, 24({s})",
        "ld   {a4}, 32({s})",
        "ld   {a5}, 40({s})",
        "ld   {a6}, 48({s})",
        "ld   {a7}, 56({s})",
        "sd   {a0},  0({d})",
        "sd   {a1},  8({d})",
        "sd   {a2}, 16({d})",
        "sd   {a3}, 24({d})",
        "sd   {a4}, 32({d})",
        "sd   {a5}, 40({d})",
        "sd   {a6}, 48({d})",
        "sd   {a7}, 56({d})",
        "addi {s}, {s}, 64",
        "addi {d}, {d}, 64",
        "addi {n}, {n}, -64",
        "j    2b",
        // 单字收尾
        "3:",
        "beqz {n}, 4f",
        "ld   {a0}, 0({s})",
        "sd   {a0}, 0({d})",
        "addi {s}, {s}, 8",
        "addi {d}, {d}, 8",
        "addi {n}, {n}, -8",
        "j    3b",
        "4:",
        s = inout(reg) sp => _,
        d = inout(reg) dp => _,
        n = inout(reg) cnt => _,
        t0 = out(reg) _,
        a0 = out(reg) _, a1 = out(reg) _, a2 = out(reg) _, a3 = out(reg) _,
        a4 = out(reg) _, a5 = out(reg) _, a6 = out(reg) _, a7 = out(reg) _,
        options(nostack)
    );
    done
}

/// 源相对目的非对齐:按对齐字读入、移位拼接后按对齐字写出(Linux `memcpy.S` 同思路),
/// 4 字(32 字节)一轮展开。全程无非对齐访存。
/// 返回实际搬运的字节数(8 的倍数)。
#[cfg(target_arch = "riscv64")]
#[inline(always)]
unsafe fn copy_shifted(d: *mut u8, s: *const u8, rem: usize) -> usize {
    let done = rem & !7;
    if done == 0 {
        return 0;
    }
    // 源在其所属对齐字内的字节偏移 → 右移位数;`sh` 恒在 8..=56,故 `64-sh` 不会是 64。
    let sh = ((s as usize & 7) * 8) as u64;
    let ish = 64 - sh;
    let sa = ((s as usize) & !7) as *const u64;

    let mut cnt = done;
    let mut dp = d;
    let mut sp = sa;
    asm!(
        // prev = *sa++;  取当前逻辑位置所在的对齐字
        "ld   {prev}, 0({s})",
        "addi {s}, {s}, 8",
        // 4 字(32 字节)一轮
        "2:",
        "li   {t0}, 32",
        "bltu {n}, {t0}, 3f",
        "ld   {w0},  0({s})",
        "ld   {w1},  8({s})",
        "ld   {w2}, 16({s})",
        "ld   {w3}, 24({s})",
        "srl  {o0}, {prev}, {sh}",
        "sll  {t1}, {w0}, {ish}",
        "or   {o0}, {o0}, {t1}",
        "sd   {o0}, 0({d})",
        "srl  {o0}, {w0}, {sh}",
        "sll  {t1}, {w1}, {ish}",
        "or   {o0}, {o0}, {t1}",
        "sd   {o0}, 8({d})",
        "srl  {o0}, {w1}, {sh}",
        "sll  {t1}, {w2}, {ish}",
        "or   {o0}, {o0}, {t1}",
        "sd   {o0}, 16({d})",
        "srl  {o0}, {w2}, {sh}",
        "sll  {t1}, {w3}, {ish}",
        "or   {o0}, {o0}, {t1}",
        "sd   {o0}, 24({d})",
        "mv   {prev}, {w3}",
        "addi {s}, {s}, 32",
        "addi {d}, {d}, 32",
        "addi {n}, {n}, -32",
        "j    2b",
        // 单字收尾
        "3:",
        "beqz {n}, 4f",
        "ld   {w0}, 0({s})",
        "srl  {o0}, {prev}, {sh}",
        "sll  {t1}, {w0}, {ish}",
        "or   {o0}, {o0}, {t1}",
        "sd   {o0}, 0({d})",
        "mv   {prev}, {w0}",
        "addi {s}, {s}, 8",
        "addi {d}, {d}, 8",
        "addi {n}, {n}, -8",
        "j    3b",
        "4:",
        s = inout(reg) sp => _,
        d = inout(reg) dp => _,
        n = inout(reg) cnt => _,
        sh = in(reg) sh,
        ish = in(reg) ish,
        prev = out(reg) _,
        t0 = out(reg) _, t1 = out(reg) _,
        w0 = out(reg) _, w1 = out(reg) _, w2 = out(reg) _, w3 = out(reg) _,
        o0 = out(reg) _,
        options(nostack)
    );
    done
}

/// 按 8 路展开填充对齐的字。返回实际填充的字节数(8 的倍数)。
#[cfg(target_arch = "riscv64")]
#[inline(always)]
unsafe fn set_words(d: *mut u64, w: u64, rem: usize) -> usize {
    let done = rem & !7;
    if done == 0 {
        return 0;
    }
    let mut cnt = done;
    let mut dp = d;
    asm!(
        "2:",
        "li   {t0}, 64",
        "bltu {n}, {t0}, 3f",
        "sd   {w},  0({d})",
        "sd   {w},  8({d})",
        "sd   {w}, 16({d})",
        "sd   {w}, 24({d})",
        "sd   {w}, 32({d})",
        "sd   {w}, 40({d})",
        "sd   {w}, 48({d})",
        "sd   {w}, 56({d})",
        "addi {d}, {d}, 64",
        "addi {n}, {n}, -64",
        "j    2b",
        "3:",
        "beqz {n}, 4f",
        "sd   {w}, 0({d})",
        "addi {d}, {d}, 8",
        "addi {n}, {n}, -8",
        "j    3b",
        "4:",
        d = inout(reg) dp => _,
        n = inout(reg) cnt => _,
        w = in(reg) w,
        t0 = out(reg) _,
        options(nostack)
    );
    done
}

// ══════════════════════════════════════════════════════════════════════════════
// LoongArch64 实现
//
// 与 RV 版【结构完全相同】(对齐目的地址 → 双对齐则字拷贝、否则移位拼接 → 收尾),
// 但**不写一条汇编**,改用 `read_volatile`/`write_volatile`。
//
// 为什么:
// * 仍然堵死自递归 —— LLVM 的 loop-idiom-recognize 不会把 volatile 循环折叠回 `memcpy` 调用,
//   这正是 RV 版用汇编要解决的唯一问题;volatile 同样能解决,且不依赖任何指令助记符。
// * 当前 LA ELF 已在 Docker QEMU 中运行验证，且反汇编确认 LLVM 把这些 volatile 表达式保留为
//   64B/32B 展开的 `ld.d/st.d` 与移位拼接循环；没有重新退化成 compiler_builtins 调用。
//   在产物已经达到预期指令形态时，继续手写第二份架构汇编不会增加已证明的收益，只会扩大审计面。
//
// 同样不产生非对齐访存(移位拼接),故不依赖硬件对非对齐访问的支持。
// ══════════════════════════════════════════════════════════════════════════════

#[cfg(target_arch = "loongarch64")]
#[inline(always)]
unsafe fn copy_bytes(d: *mut u8, s: *const u8, n: usize) {
    let mut i = 0usize;
    while i < n {
        core::ptr::write_volatile(d.add(i), core::ptr::read_volatile(s.add(i)));
        i += 1;
    }
}

#[cfg(target_arch = "loongarch64")]
#[inline(always)]
unsafe fn set_bytes(d: *mut u8, b: u8, n: usize) {
    let mut i = 0usize;
    while i < n {
        core::ptr::write_volatile(d.add(i), b);
        i += 1;
    }
}

/// 源、目的都 8 字节对齐:8 字(64 字节)一轮展开。返回搬运字节数(8 的倍数)。
#[cfg(target_arch = "loongarch64")]
#[inline(always)]
unsafe fn copy_aligned(d: *mut u8, s: *const u64, rem: usize) -> usize {
    let done = rem & !7;
    let mut dp = d as *mut u64;
    let mut sp = s;
    let mut left = done;
    while left >= 64 {
        let a0 = core::ptr::read_volatile(sp);
        let a1 = core::ptr::read_volatile(sp.add(1));
        let a2 = core::ptr::read_volatile(sp.add(2));
        let a3 = core::ptr::read_volatile(sp.add(3));
        let a4 = core::ptr::read_volatile(sp.add(4));
        let a5 = core::ptr::read_volatile(sp.add(5));
        let a6 = core::ptr::read_volatile(sp.add(6));
        let a7 = core::ptr::read_volatile(sp.add(7));
        core::ptr::write_volatile(dp, a0);
        core::ptr::write_volatile(dp.add(1), a1);
        core::ptr::write_volatile(dp.add(2), a2);
        core::ptr::write_volatile(dp.add(3), a3);
        core::ptr::write_volatile(dp.add(4), a4);
        core::ptr::write_volatile(dp.add(5), a5);
        core::ptr::write_volatile(dp.add(6), a6);
        core::ptr::write_volatile(dp.add(7), a7);
        sp = sp.add(8);
        dp = dp.add(8);
        left -= 64;
    }
    while left >= 8 {
        core::ptr::write_volatile(dp, core::ptr::read_volatile(sp));
        sp = sp.add(1);
        dp = dp.add(1);
        left -= 8;
    }
    done
}

/// 源相对目的非对齐:按对齐字读入、移位拼接后按对齐字写出,4 字(32 字节)一轮展开。
/// 返回搬运字节数(8 的倍数)。全程无非对齐访存。
#[cfg(target_arch = "loongarch64")]
#[inline(always)]
unsafe fn copy_shifted(d: *mut u8, s: *const u8, rem: usize) -> usize {
    let done = rem & !7;
    if done == 0 {
        return 0;
    }
    // `sh` 恒在 8..=56(本函数只在源非对齐时调用),故 `64 - sh` 不会是 64。
    let sh = ((s as usize & 7) * 8) as u32;
    let ish = 64 - sh;
    let mut sa = ((s as usize) & !7) as *const u64;
    let mut dp = d as *mut u64;
    let mut prev = core::ptr::read_volatile(sa);
    sa = sa.add(1);
    let mut left = done;
    while left >= 32 {
        let w0 = core::ptr::read_volatile(sa);
        let w1 = core::ptr::read_volatile(sa.add(1));
        let w2 = core::ptr::read_volatile(sa.add(2));
        let w3 = core::ptr::read_volatile(sa.add(3));
        core::ptr::write_volatile(dp, (prev >> sh) | (w0 << ish));
        core::ptr::write_volatile(dp.add(1), (w0 >> sh) | (w1 << ish));
        core::ptr::write_volatile(dp.add(2), (w1 >> sh) | (w2 << ish));
        core::ptr::write_volatile(dp.add(3), (w2 >> sh) | (w3 << ish));
        prev = w3;
        sa = sa.add(4);
        dp = dp.add(4);
        left -= 32;
    }
    while left >= 8 {
        let w = core::ptr::read_volatile(sa);
        core::ptr::write_volatile(dp, (prev >> sh) | (w << ish));
        prev = w;
        sa = sa.add(1);
        dp = dp.add(1);
        left -= 8;
    }
    done
}

/// 按 8 路展开填充对齐的字。返回填充字节数(8 的倍数)。
#[cfg(target_arch = "loongarch64")]
#[inline(always)]
unsafe fn set_words(d: *mut u64, w: u64, rem: usize) -> usize {
    let done = rem & !7;
    let mut dp = d;
    let mut left = done;
    while left >= 64 {
        core::ptr::write_volatile(dp, w);
        core::ptr::write_volatile(dp.add(1), w);
        core::ptr::write_volatile(dp.add(2), w);
        core::ptr::write_volatile(dp.add(3), w);
        core::ptr::write_volatile(dp.add(4), w);
        core::ptr::write_volatile(dp.add(5), w);
        core::ptr::write_volatile(dp.add(6), w);
        core::ptr::write_volatile(dp.add(7), w);
        dp = dp.add(8);
        left -= 64;
    }
    while left >= 8 {
        core::ptr::write_volatile(dp, w);
        dp = dp.add(1);
        left -= 8;
    }
    done
}
