//! [6.4] pstore — 崩溃记录持久化
//!
//! 不可替代性（前因）:
//!   飞行记录仪（6.2）在 RAM 里——整机断电/重启就丢了。
//!   真机演示时（VF2 拔电源 → 重启），RAM 清零，上次死因全丢。
//!   pstore 设计：在物理内存末尾划一段"重启不清零"区域，panic 时写 CrashRecord（persist 目前尚未接入 panic handler），
//!   启动时检查 magic+crc，有就打印"上次崩溃信息 + 飞行记录仪尾巴"。
//!
//! 设计:
//!   - CrashRecord 放在一个固定物理地址（PSTORE_PA），大小 4KB（一页）。
//!   - 结构: magic(4) | seq(4) | msg_len(4) | msg[256] | crc32(4) | ...
//!   - 启动时 take_last() 检查 magic，有则打印 + 清零 magic（只报告一次）。
//!   - 如果 bootloader 不保留这段内存（如 QEMU 重置），pstore 无效（但不影响正常启动）。
//!
//! 真机（VF2）: bl31/sbi 可保留末尾物理页，重启不清零。
//! QEMU: 重启清零，pstore 静默无效。

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use hal::constant::{Constant, ConstantsHal};

const PSTORE_MAGIC: u32 = 0x50535452; // "PSTR"
const MSG_MAX: usize = 256;
/// CrashRecord 固定布局（C ABI）
#[repr(C)]
struct CrashRecord {
    magic: u32,
    seq: u32, // 崩溃序号（每次 panic +1）
    msg_len: u32,
    msg: [u8; MSG_MAX], // panic 消息
    crc32: u32,         // 对 msg[0..msg_len] 的 CRC32
}

/// pstore 区域的【内核虚拟地址】（直接映射）。0=未初始化。
//  ★ 6.4-fix：前因（之前实现）——存的是【物理地址】且用 `AtomicU32`：
//    (1) 内核开了分页、物理内存映射在 KERNEL_ADDR_SPACE.start 高位偏移处，把裸物理低地址当指针
//        直接 read/write_volatile → 未映射 → page fault；panic 时即【双重故障/挂机】，恰好毁掉
//        pstore 本该记录的崩溃。
//    (2) LoongArch 的 MEMORY_END 高位会被 `as u32` 截断 → 写野地址。
//  后果（现在实现）——改存内核 VA（pa | KERNEL_ADDR_SPACE.start，直接映射区必已映射）、用 AtomicUsize。
static PSTORE_ADDR: AtomicUsize = AtomicUsize::new(0);

/// 初始化 pstore（启动时调用一次，传入物理内存末尾【物理】地址）
pub fn init(mem_end_pa: usize) {
    // 末尾倒数第 2 页作为 pstore（注意：frame allocator 初始化并未从可分配范围扣除该页，存在被普通页帧分配覆盖的风险）
    let pa = mem_end_pa.saturating_sub(2 * 4096);
    // 转成内核直接映射 VA 再存/解引用（见 PSTORE_ADDR 注释）
    let va = pa | Constant::KERNEL_ADDR_SPACE.start;
    PSTORE_ADDR.store(va, Ordering::SeqCst);

    // 启动时检查上次崩溃记录
    unsafe {
        take_last_crash(va);
    }
}

/// 写入崩溃记录（预期由 panic handler 调用；当前 panic 路径尚未接线，无调用点）
pub fn persist(msg: &str) {
    let addr = PSTORE_ADDR.load(Ordering::SeqCst);
    if addr == 0 {
        return;
    }
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);

    let bytes = msg.as_bytes();
    let len = core::cmp::min(bytes.len(), MSG_MAX);
    let crc = crc32(&bytes[..len]);

    // ★ 6.4-fix（撕裂写）：分字段 volatile 写、**magic 最后写** + fence，保证"读到 magic ⇒ body 完整"。
    //   前因：整体 write_volatile 不保证字段写序，崩溃中途可能留下"合法 magic + 残缺 body"。
    let dst = addr as *mut CrashRecord;
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).seq), seq);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).msg_len), len as u32);
        core::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            core::ptr::addr_of_mut!((*dst).msg) as *mut u8,
            len,
        );
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).crc32), crc);
        core::sync::atomic::fence(Ordering::SeqCst);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).magic), PSTORE_MAGIC);
    }
}

/// 启动时检查上次崩溃记录。有则打印、清零 magic。
/// ★ 安全性：pa 必须是有效的物理地址（已映射或可 early-map）。
///   在启动早期此地址可能未映射——由调用方保证已映射（init 在 mm 初始化后调用）。
unsafe fn take_last_crash(addr: usize) {
    if addr == 0 {
        return;
    }
    let record = core::ptr::read_volatile(addr as *const CrashRecord);
    if record.magic != PSTORE_MAGIC {
        return;
    }
    // 校验 CRC
    let msg_len = record.msg_len as usize;
    if msg_len > MSG_MAX {
        // 清零 magic 防止下次重复报告
        core::ptr::write_volatile(addr as *mut u32, 0);
        return;
    }
    let expected_crc = crc32(&record.msg[..msg_len]);
    if record.crc32 != expected_crc {
        log::warn!("[pstore] last crash record CRC mismatch, ignoring");
        core::ptr::write_volatile(addr as *mut u32, 0);
        return;
    }
    // 打印上次崩溃信息
    let msg = core::str::from_utf8(&record.msg[..msg_len]).unwrap_or("<invalid utf8>");
    log::error!("==================================================");
    log::error!("[pstore] *** LAST CRASH (seq={}) ***", record.seq);
    log::error!("[pstore] message: {}", msg);
    log::error!("[pstore] --- flight recorder tail will follow (if available) ---");
    log::error!("==================================================");
    // 清零 magic，防止下次启动重复报告
    core::ptr::write_volatile(addr as *mut u32, 0);
}

/// 简单 CRC32（不需要查表，自造多项式）
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFFFFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB88320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}
