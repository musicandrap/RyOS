//! ext4 Journal / WAL — 最小写前日志（jbd2 思路的【同步】实现 + 重放）
//!
//! [4.3] 用 WAL 给 native ext4 的多块元数据修改（create/unlink/rename）提供"全做或全不做"。
//!
//! ★ 本轮修复（前因 → 后果），对照 review：
//!   1. 寻址：原先 `direct_write_block(block 号当扇区号, 4096 buf)` —— direct_write_block 是【512B 扇区】
//!      寻址 → 日志写到错误位置（写进活动 FS 数据区）且单次只写 512B。现改为走 `BlockCache::direct_write`
//!      （内部 block→扇区 ×(block_size/512) 正确转换、整块落盘）。
//!   2. 屏障/顺序：原先无任何 flush。现采用 jbd2 顺序：descriptor → data... → commit；checkpoint → 更新 JSB。
//!      同步 direct_write 在 QEMU/virtio（无回写缓存）下"完成即落盘"，顺序直写即构成屏障；真机带写缓存
//!      需额外 device flush（留待 async Phase B：write_block_async + flush_async）。
//!   3. 重放：原先【完全没有 recover】。现 `recover()` 在 mount 同步扫描日志，发现"有效 descriptor + 匹配
//!      commit 块 + seq > JSB.committed_seq"才重放（幂等：把每个数据块写回真实块号）。
//!   4. 分离完成标记：原先 commit 记录与"完成标记"写同一槽 → 完成标记把 commit 记录清零。现"完成标记"=更新
//!      独立的 JSB 块（slot0）的 committed_seq，commit 块（独立槽）始终保留。
//!   5. 整块日志：原先把 16B 头塞进同块 → 数据被截断 block_size-16。现 jbd2 式：描述符块单列块号、数据块存
//!      【完整】块内容，互不挤占。
//!   6. bounds / 防 panic：MAX_TXN_BLOCKS 上限校验；staged_writes 的 offset 做 clamp（原 offset>len 会下溢 panic）。
//!   7. 锁：`spin::Mutex` → `SpinNoIrqLock`（内核约定，关中断）。commit 同步、不跨 await。
//!
//! 布局（日志区 = 文件系统末尾 JOURNAL_RESERVED 块；journal_start = blocks_count - RESERVED）：
//!   slot0   : JSB（journal superblock）：magic | committed_seq
//!   slot1   : 描述符：magic | seq | count | block_nums[count]（每个 u64）
//!   slot2.. : count 个【整块】数据（顺序对应描述符的 block_nums）
//!   slot 2+count : commit 块：magic | seq | COMMIT_MARK
//!
//! ★ 现状：commit() 写路径已删除，mount 时只调用【只读安全】的 recover()（无有效日志 magic → 不写任何块），
//!   故可放心在 mount 调用。若将来重做 commit()：日志区那 RESERVED 块须【不被块分配器分配为数据】，否则
//!   commit 直写会覆盖真实文件数据，故 commit() 仅应在镜像已为日志区预留空间后接入 create/unlink。

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::block_cache::BlockCache;
use super::superblock::Ext4SuperBlock;
use crate::devices::BlockDevice;
use crate::sync::mutex::SpinNoIrqLock;

const JOURNAL_MAGIC: u32 = 0x4A424432; // "JBD2" — descriptor / commit 块魔数
const JSB_MAGIC: u32 = 0x4A534200; // "JSB\0" — journal superblock 魔数
const COMMIT_MARK: u32 = 0xC0FFEE01; // commit 块的标志字

/// 日志区块数（文件系统末尾保留）。
const JOURNAL_RESERVED: u64 = 256;
/// 单事务最多日志的数据块数：slot0(JSB)+slot1(desc)+N(data)+1(commit) ≤ RESERVED，故 N ≤ RESERVED-3。
const MAX_TXN_BLOCKS: usize = (JOURNAL_RESERVED as usize) - 3;

/// 持久 seq：mount 时由 recover 从 JSB 播种。commit 写路径已删除，当前只写不读（replay 判定用 JSB.committed_seq）。
static NEXT_SEQ: AtomicU32 = AtomicU32::new(1);

/// commit 串行锁——commit 写路径已删除（见下），本锁现无使用点；重做 commit 时复用或直接删除。
static COMMIT_LOCK: SpinNoIrqLock<()> = SpinNoIrqLock::new(());

#[inline]
fn le_u32(b: &[u8], off: usize) -> u32 {
    if off + 4 > b.len() {
        return 0;
    }
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn le_u64(b: &[u8], off: usize) -> u64 {
    if off + 8 > b.len() {
        return 0;
    }
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

#[inline]
fn journal_start_block(sb: &Ext4SuperBlock) -> Option<u64> {
    // 文件系统太小（放不下日志区）→ 不启用日志。
    if sb.blocks_count < JOURNAL_RESERVED {
        return None;
    }
    Some(sb.blocks_count - JOURNAL_RESERVED)
}

/// 事务（WAL）：累积"块号 → 该块最终内容"的修改集。
// ★[简化·P0] Transaction/commit 写路径(~150行)为零调用死代码已删;仅保留 mount 时的 recover(幂等重放)。

/// [4.3] 崩溃恢复：mount 时【同步】调用（早于 async runtime）。
///
/// 只读地扫描日志区；仅当"有效 descriptor + 匹配 commit 块 + seq > JSB.committed_seq"才重放
/// （把每个数据块写回真实块号，幂等）。无日志（裸 ext4 镜像）时 magic 不匹配 → 不写任何块 → 不破坏镜像。
/// 顺带把 NEXT_SEQ 播种到已知最大 seq 之上，保证后续 commit 的 seq 单调。
pub fn recover(bdev: &dyn BlockDevice, sb: &Ext4SuperBlock, cache: &BlockCache) {
    let block_size = sb.block_size();
    let start = match journal_start_block(sb) {
        Some(s) => s,
        None => return,
    };

    // 读 JSB（committed_seq）。
    let jsb = cache.direct_read(bdev, start);
    let (jsb_valid, committed_seq) = if le_u32(&jsb, 0) == JSB_MAGIC {
        (true, le_u32(&jsb, 4))
    } else {
        (false, 0)
    };

    // 读描述符块。
    let desc = cache.direct_read(bdev, start + 1);
    if le_u32(&desc, 0) != JOURNAL_MAGIC {
        // 无在途事务（或裸镜像）→ 仅播种 NEXT_SEQ，不写盘。
        NEXT_SEQ.store(committed_seq + 1, Ordering::Relaxed);
        return;
    }
    let seq = le_u32(&desc, 4);
    let count = le_u32(&desc, 8) as usize;
    if count == 0 || count > MAX_TXN_BLOCKS {
        NEXT_SEQ.store(committed_seq.max(seq) + 1, Ordering::Relaxed);
        return;
    }

    // 读 commit 块（slot 2+count）。
    let commit = cache.direct_read(bdev, start + 2 + count as u64);
    let commit_ok = le_u32(&commit, 0) == JOURNAL_MAGIC
        && le_u32(&commit, 4) == seq
        && le_u32(&commit, 8) == COMMIT_MARK;

    if commit_ok && (!jsb_valid || seq > committed_seq) {
        // 重放：把每个数据块写回其真实块号（幂等）。
        for i in 0..count {
            let o = 12 + i * 8;
            let bn = le_u64(&desc, o);
            let data = cache.direct_read(bdev, start + 2 + i as u64);
            cache.write_block(bdev, bn, &data);
        }
        // 更新 JSB.committed_seq。
        let mut buf = vec![0u8; block_size];
        buf[0..4].copy_from_slice(&JSB_MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&seq.to_le_bytes());
        cache.direct_write(bdev, start, &buf);
        log::warn!(
            "[journal] replayed committed txn seq={} ({} blocks)",
            seq,
            count
        );
        NEXT_SEQ.store(seq + 1, Ordering::Relaxed);
    } else {
        // 无有效 commit（torn write）或已 checkpoint → 丢弃，不动真实块。
        NEXT_SEQ.store(committed_seq.max(seq) + 1, Ordering::Relaxed);
    }
}
