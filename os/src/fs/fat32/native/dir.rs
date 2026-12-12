//! FAT 目录项层：32 字节短目录项(8.3) + 长文件名(LFN)项的解析与生成。
//!
//! 目录本身是一条簇链。每 32 字节一个目录项:首字节 0x00=目录结束、0xE5=已删;attr=0x0F
//! 为 LFN 项(在短项之前、按序号逆序排列,每项携 13 个 UTF-16 字符)。读路径合并 LFN 还原
//! 长名;写路径按需生成 LFN+短项。簇间 IO 经块缓存。

use alloc::string::String;
use alloc::vec::Vec;

use super::bpb::Bpb;
use super::fat::{self, FatAllocator};
use crate::devices::BlockDevice;
use crate::fs::ext4_native::native::block_cache::BlockCache;

pub const ATTR_VOLUME_ID: u8 = 0x08;
pub const ATTR_DIRECTORY: u8 = 0x10;
pub const ATTR_ARCHIVE: u8 = 0x20;
pub const ATTR_LFN: u8 = 0x0F;

/// 解析出的一个目录项（指向短目录项 SFN）。
#[derive(Clone)]
pub struct DirEntry {
    /// 文件名（LFN 还原后的长名，或 8.3 短名）。
    pub name: String,
    /// 首簇（0=空文件）。
    pub first_cluster: u32,
    /// 文件大小（目录项恒 0）。
    pub size: u32,
    /// 属性字节（ATTR_DIRECTORY 等）。
    pub attr: u8,
    /// 本 SFN 32 字节记录在磁盘上的绝对字节偏移（用于原地改/删）。
    pub entry_offset: u64,
    /// 紧邻其前的 LFN 项个数（删除时一并清）。
    pub lfn_slots: u32,
}

impl DirEntry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        self.attr & ATTR_DIRECTORY != 0
    }
}

/// 一个目录所有 32 字节槽位的磁盘绝对偏移（按链顺序），用于反向清 LFN/原地改。
fn slot_offsets(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    dir_first_cluster: u32,
) -> Vec<u64> {
    let mut offs = Vec::new();
    let chain = fat::follow_chain(bdev, cache, bpb, dir_first_cluster);
    let bps = bpb.bytes_per_sector as u64;
    let spc = bpb.sectors_per_cluster as u64;
    let per_sec = (bps / 32) as u64;
    for &cl in &chain {
        let first_sec = bpb.cluster_to_sector(cl);
        for s in 0..spc {
            let sec = first_sec + s;
            for e in 0..per_sec {
                offs.push(sec * bps + e * 32);
            }
        }
    }
    offs
}

/// 解析 8.3 短名 → 显示用字符串（小写，带扩展名）。
fn parse_short_name(ent: &[u8]) -> String {
    let mut base = Vec::new();
    for i in 0..8 {
        let c = ent[i];
        if c == b' ' {
            break;
        }
        base.push(c);
    }
    if base.first() == Some(&0x05) {
        base[0] = 0xE5; // 日文首字节特例
    }
    let mut ext = Vec::new();
    for i in 8..11 {
        let c = ent[i];
        if c == b' ' {
            break;
        }
        ext.push(c);
    }
    let mut s = String::new();
    for &c in &base {
        s.push((c as char).to_ascii_lowercase());
    }
    if !ext.is_empty() {
        s.push('.');
        for &c in &ext {
            s.push((c as char).to_ascii_lowercase());
        }
    }
    s
}

/// 把按序号收集的 LFN 片段还原为字符串。parts: (seq_byte, 13 个 UTF-16)。
fn build_lfn_name(parts: &mut Vec<(u8, [u16; 13])>) -> String {
    // 按序号 (seq & 0x1F) 升序排列
    parts.sort_by_key(|(seq, _)| seq & 0x1F);
    let mut units: Vec<u16> = Vec::new();
    for (_, chars) in parts.iter() {
        for &u in chars.iter() {
            if u == 0x0000 || u == 0xFFFF {
                break;
            }
            units.push(u);
        }
    }
    String::from_utf16_lossy(&units)
}

/// 从 LFN 项(32 字节)抽取 13 个 UTF-16 字符。
fn lfn_chars(ent: &[u8]) -> [u16; 13] {
    let mut chars = [0u16; 13];
    for i in 0..5 {
        chars[i] = u16::from_le_bytes([ent[1 + i * 2], ent[2 + i * 2]]);
    }
    for i in 0..6 {
        chars[5 + i] = u16::from_le_bytes([ent[14 + i * 2], ent[15 + i * 2]]);
    }
    for i in 0..2 {
        chars[11 + i] = u16::from_le_bytes([ent[28 + i * 2], ent[29 + i * 2]]);
    }
    chars
}

/// 读整个目录（合并 LFN）。跳过 0xE5/卷标/LFN 自身/结束标记。
pub fn read_dir(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    dir_first_cluster: u32,
) -> Vec<DirEntry> {
    let mut out = Vec::new();
    let chain = fat::follow_chain(bdev, cache, bpb, dir_first_cluster);
    let bps = bpb.bytes_per_sector as u64;
    let spc = bpb.sectors_per_cluster as u64;
    let per_sec = bps as usize / 32;
    let mut lfn_parts: Vec<(u8, [u16; 13])> = Vec::new();
    for &cl in &chain {
        let first_sec = bpb.cluster_to_sector(cl);
        for s in 0..spc {
            let sec = first_sec + s;
            let data = cache.read_block(bdev, sec);
            for e in 0..per_sec {
                let base = e * 32;
                let ent = &data[base..base + 32];
                let first_byte = ent[0];
                if first_byte == 0x00 {
                    return out; // 目录结束
                }
                if first_byte == 0xE5 {
                    lfn_parts.clear();
                    continue;
                }
                let attr = ent[0x0B];
                if attr == ATTR_LFN {
                    lfn_parts.push((ent[0], lfn_chars(ent)));
                    continue;
                }
                if attr & ATTR_VOLUME_ID != 0 {
                    lfn_parts.clear();
                    continue;
                }
                let name = if !lfn_parts.is_empty() {
                    build_lfn_name(&mut lfn_parts)
                } else {
                    parse_short_name(ent)
                };
                let lfn_slots = lfn_parts.len() as u32;
                lfn_parts.clear();
                let first_cluster = ((u16::from_le_bytes([ent[0x14], ent[0x15]]) as u32) << 16)
                    | (u16::from_le_bytes([ent[0x1A], ent[0x1B]]) as u32);
                let size = u32::from_le_bytes([ent[0x1C], ent[0x1D], ent[0x1E], ent[0x1F]]);
                out.push(DirEntry {
                    name,
                    first_cluster,
                    size,
                    attr,
                    entry_offset: sec * bps + base as u64,
                    lfn_slots,
                });
            }
        }
    }
    out
}

/// 按名查目录项（大小写不敏感）。
pub fn find_entry(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    dir_first_cluster: u32,
    name: &str,
) -> Option<DirEntry> {
    let target = name.to_ascii_lowercase();
    read_dir(bdev, cache, bpb, dir_first_cluster)
        .into_iter()
        .find(|e| e.name.to_ascii_lowercase() == target)
}

/// 原地更新短目录项的首簇 + 大小（写后/截断后调用）。
pub fn update_entry(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    entry_offset: u64,
    first_cluster: u32,
    size: u32,
) {
    let bps = bpb.bytes_per_sector as u64;
    let sec = entry_offset / bps;
    let off = (entry_offset % bps) as usize;
    cache.modify_block(bdev, sec, |buf| {
        buf[off + 0x14..off + 0x16].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        buf[off + 0x1A..off + 0x1C]
            .copy_from_slice(&((first_cluster & 0xFFFF) as u16).to_le_bytes());
        buf[off + 0x1C..off + 0x20].copy_from_slice(&size.to_le_bytes());
    });
}

/// 读某槽位首字节 + 属性字节。
fn slot_first_and_attr(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    off: u64,
) -> (u8, u8) {
    let bps = bpb.bytes_per_sector as u64;
    let sec = off / bps;
    let o = (off % bps) as usize;
    let data = cache.read_block(bdev, sec);
    (data[o], data[o + 0x0B])
}

/// 删除目录项：把短项标 0xE5，并自动向前清掉紧邻的所有 LFN 项（attr==0x0F）。
pub fn remove_entry(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    dir_first_cluster: u32,
    sfn_entry_offset: u64,
) {
    let offs = slot_offsets(bdev, cache, bpb, dir_first_cluster);
    let idx = match offs.iter().position(|&o| o == sfn_entry_offset) {
        Some(i) => i,
        None => return,
    };
    let bps = bpb.bytes_per_sector as u64;
    let mark = |off: u64| {
        let sec = off / bps;
        let o = (off % bps) as usize;
        cache.modify_block(bdev, sec, |buf| {
            buf[o] = 0xE5;
        });
    };
    mark(offs[idx]);
    // 向前清连续的 LFN 项
    let mut k = idx;
    while k > 0 {
        let (first, attr) = slot_first_and_attr(bdev, cache, bpb, offs[k - 1]);
        if first == 0x00 || first == 0xE5 || attr != ATTR_LFN {
            break;
        }
        mark(offs[k - 1]);
        k -= 1;
    }
}

/// 计算 11 字节短名的 LFN 校验和。
fn lfn_checksum(short11: &[u8; 11]) -> u8 {
    let mut sum: u8 = 0;
    for &c in short11.iter() {
        sum = (sum >> 1).wrapping_add(sum << 7).wrapping_add(c);
    }
    sum
}

/// 由长名生成一个 8.3 短名（11 字节，空格填充），并保证在目录内唯一（~N 尾缀）。
fn gen_short_name(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    dir_first_cluster: u32,
    name: &str,
) -> [u8; 11] {
    // 拆 base / ext
    let upper = name.to_ascii_uppercase();
    let (base_part, ext_part) = match upper.rfind('.') {
        Some(i) if i > 0 => (&upper[..i], &upper[i + 1..]),
        _ => (upper.as_str(), ""),
    };
    let clean = |s: &str, n: usize| -> Vec<u8> {
        s.bytes()
            .filter(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'~')
            .take(n)
            .collect::<Vec<u8>>()
    };
    let base = clean(base_part, 8);
    let ext = clean(ext_part, 3);

    // 收集已存在短名以避重
    let existing: Vec<[u8; 11]> = read_dir(bdev, cache, bpb, dir_first_cluster)
        .iter()
        .map(|e| name_to_short11(&e.name))
        .collect();

    for n in 1..=99u32 {
        let tail = alloc::format!("~{}", n);
        let tail_b = tail.as_bytes();
        let keep = 8usize.saturating_sub(tail_b.len()).min(base.len());
        let mut short = [b' '; 11];
        for i in 0..keep {
            short[i] = base[i];
        }
        for (i, &c) in tail_b.iter().enumerate() {
            short[keep + i] = c;
        }
        for i in 0..ext.len() {
            short[8 + i] = ext[i];
        }
        if !existing.iter().any(|e| e == &short) {
            return short;
        }
    }
    // 兜底
    let mut short = [b' '; 11];
    short[..6].copy_from_slice(b"FATGEN");
    short[8..11].copy_from_slice(b"~99".get(..3).unwrap_or(b"GEN"));
    short
}

/// 把一个显示名近似映射为 11 字节短名（仅用于去重比较，非精确）。
fn name_to_short11(name: &str) -> [u8; 11] {
    let upper = name.to_ascii_uppercase();
    let (b, e) = match upper.rfind('.') {
        Some(i) if i > 0 => (&upper[..i], &upper[i + 1..]),
        _ => (upper.as_str(), ""),
    };
    let mut short = [b' '; 11];
    for (i, c) in b.bytes().filter(|c| *c != b' ').take(8).enumerate() {
        short[i] = c;
    }
    for (i, c) in e.bytes().filter(|c| *c != b' ').take(3).enumerate() {
        short[8 + i] = c;
    }
    short
}

/// 构建写入目录的一串 32 字节记录：[LFN 逆序...][SFN]。
fn build_records(
    name: &str,
    short11: &[u8; 11],
    attr: u8,
    first_cluster: u32,
    size: u32,
) -> Vec<[u8; 32]> {
    let mut records = Vec::new();
    // 若长名无法用纯短名表示（含小写/长度超），生成 LFN。
    let needs_lfn = name_to_short11(name) != *short11
        || name.len() > 11
        || name.contains(|c: char| c.is_ascii_lowercase());
    if needs_lfn {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let checksum = lfn_checksum(short11);
        let total = (utf16.len() + 12) / 13; // 每项 13 字符，向上取整（至少 1）
        let total = total.max(1);
        for seq in (1..=total).rev() {
            let mut ent = [0u8; 32];
            let order = seq as u8 | if seq == total { 0x40 } else { 0 };
            ent[0] = order;
            ent[0x0B] = ATTR_LFN;
            ent[0x0D] = checksum;
            // 该项覆盖字符区间 [(seq-1)*13, seq*13)
            let mut put = |slot: usize, idx: usize, ent: &mut [u8; 32], off: usize| {
                let ch = utf16.get(idx).copied();
                let val = match ch {
                    Some(c) => c,
                    None if idx == utf16.len() => 0x0000,
                    None => 0xFFFF,
                };
                ent[off..off + 2].copy_from_slice(&val.to_le_bytes());
                let _ = slot;
            };
            let base_idx = (seq - 1) * 13;
            for i in 0..5 {
                put(i, base_idx + i, &mut ent, 1 + i * 2);
            }
            for i in 0..6 {
                put(5 + i, base_idx + 5 + i, &mut ent, 14 + i * 2);
            }
            for i in 0..2 {
                put(11 + i, base_idx + 11 + i, &mut ent, 28 + i * 2);
            }
            records.push(ent);
        }
    }
    // SFN
    let mut sfn = [0u8; 32];
    sfn[..11].copy_from_slice(short11);
    sfn[0x0B] = attr;
    sfn[0x14..0x16].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
    sfn[0x1A..0x1C].copy_from_slice(&((first_cluster & 0xFFFF) as u16).to_le_bytes());
    sfn[0x1C..0x20].copy_from_slice(&size.to_le_bytes());
    records.push(sfn);
    records
}

/// 向目录添加一个项（生成 LFN+SFN，找连续空槽，必要时增长目录簇链）。
/// 调用方须持 FatAllocator 锁（增长目录会用到 alloc）。返回新 SFN 的 entry_offset。
pub fn add_entry(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    alloc: &mut FatAllocator,
    dir_first_cluster: u32,
    name: &str,
    attr: u8,
    first_cluster: u32,
    size: u32,
) -> Option<u64> {
    let short11 = gen_short_name(bdev, cache, bpb, dir_first_cluster, name);
    let records = build_records(name, &short11, attr, first_cluster, size);
    let needed = records.len();

    let mut offs = slot_offsets(bdev, cache, bpb, dir_first_cluster);
    let bps = bpb.bytes_per_sector as u64;

    // 找 needed 个连续"空闲"槽（0x00 或 0xE5）。
    let is_free = |off: u64| -> bool {
        let sec = off / bps;
        let o = (off % bps) as usize;
        let data = cache.read_block(bdev, sec);
        data[o] == 0x00 || data[o] == 0xE5
    };

    let mut run_start: Option<usize> = None;
    let mut place_at: Option<usize> = None;
    for i in 0..offs.len() {
        if is_free(offs[i]) {
            let s = *run_start.get_or_insert(i);
            if i - s + 1 >= needed {
                place_at = Some(s);
                break;
            }
        } else {
            run_start = None;
        }
    }

    // 不够 → 增长目录：在链尾分配一簇并清零，追加其槽位。
    if place_at.is_none() {
        let chain = fat::follow_chain(bdev, cache, bpb, dir_first_cluster);
        let last = *chain.last()?;
        let new_cl = alloc.alloc_cluster(bdev, cache, bpb, Some(last))?;
        zero_cluster(bdev, cache, bpb, new_cl);
        let first_sec = bpb.cluster_to_sector(new_cl);
        let spc = bpb.sectors_per_cluster as u64;
        let per_sec = (bps / 32) as u64;
        let base_len = offs.len();
        for s in 0..spc {
            for e in 0..per_sec {
                offs.push((first_sec + s) * bps + e * 32);
            }
        }
        // 新簇全空，从新簇首槽放
        place_at = Some(base_len);
        let _ = base_len;
    }

    let start = place_at?;
    for (k, rec) in records.iter().enumerate() {
        let off = offs[start + k];
        let sec = off / bps;
        let o = (off % bps) as usize;
        cache.modify_block(bdev, sec, |buf| {
            buf[o..o + 32].copy_from_slice(rec);
        });
    }
    // SFN 是最后一条记录
    Some(offs[start + needed - 1])
}

/// 把一个簇的数据区全部清零（新分配的目录簇/需要置零的数据簇）。
pub fn zero_cluster(bdev: &dyn BlockDevice, cache: &BlockCache, bpb: &Bpb, cl: u32) {
    let first_sec = bpb.cluster_to_sector(cl);
    let spc = bpb.sectors_per_cluster as u64;
    let zeros = alloc::vec![0u8; bpb.bytes_per_sector as usize];
    for s in 0..spc {
        cache.write_block(bdev, first_sec + s, &zeros);
    }
}

/// 为新目录写入 "." 与 ".." 两个短项（簇已清零）。
pub fn init_dir_cluster(
    bdev: &dyn BlockDevice,
    cache: &BlockCache,
    bpb: &Bpb,
    dir_cluster: u32,
    parent_cluster: u32,
) {
    let first_sec = bpb.cluster_to_sector(dir_cluster);
    cache.modify_block(bdev, first_sec, |buf| {
        // "."
        buf[0..11].copy_from_slice(b".          ");
        buf[0x0B] = ATTR_DIRECTORY;
        buf[0x14..0x16].copy_from_slice(&((dir_cluster >> 16) as u16).to_le_bytes());
        buf[0x1A..0x1C].copy_from_slice(&((dir_cluster & 0xFFFF) as u16).to_le_bytes());
        // ".."
        let pc = if parent_cluster == bpb.root_cluster {
            0
        } else {
            parent_cluster
        };
        buf[32..43].copy_from_slice(b"..         ");
        buf[32 + 0x0B] = ATTR_DIRECTORY;
        buf[32 + 0x14..32 + 0x16].copy_from_slice(&((pc >> 16) as u16).to_le_bytes());
        buf[32 + 0x1A..32 + 0x1C].copy_from_slice(&((pc & 0xFFFF) as u16).to_le_bytes());
    });
}
