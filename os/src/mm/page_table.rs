use core::{cmp::min, ptr::slice_from_raw_parts_mut};

use alloc::{string::String, vec::Vec};
use hal::{
    addr::{PhysAddr, PhysAddrHal, PhysPageNumHal, VirtAddr, VirtAddrHal, VirtPageNumHal},
    constant::{Constant, ConstantsHal},
    pagetable::{PageTableEntryHal, PageTableHal},
};

use crate::mm::vm::{MemAccessKind, UserAddrSpaceOps};

use super::{allocator::FrameAllocator, vm::UserAddrSpace, PageTable};

#[deprecated = "unsafe"]
/// 借助页表把一个指针解析成若干段可变 u8 切片组成的 Vec
pub unsafe fn translated_byte_buffer(
    token: usize,
    ptr: *const u8,
    len: usize,
) -> Vec<&'static mut [u8]> {
    let pt = PageTable::from_token(token, FrameAllocator);
    let tail = ptr as usize + len;
    let mut segments = Vec::new();
    let mut cursor = ptr as usize;
    // 逐页推进：每轮处理 cursor 所在物理页中尚未覆盖的那一段
    while cursor < tail {
        let va_lo = VirtAddr::from(cursor);
        let vpn = va_lo.floor();
        // 当前页的下一页起始地址即为本段的（候选）上界
        let next_page_va: VirtAddr = (vpn + 1).start_addr();
        let va_hi = next_page_va.min(VirtAddr::from(tail));
        let frame_pa = pt.translate_vpn(vpn).unwrap().start_addr();
        let lo = va_lo.page_offset();
        // page_offset 为 0 说明本段恰好抵达页末尾，需取到页尾
        match va_hi.page_offset() {
            0 => segments.push(&mut frame_pa.get_mut::<[u8; 4096]>()[lo..]),
            hi => segments.push(&mut frame_pa.get_mut::<[u8; 4096]>()[lo..hi]),
        }
        cursor = va_hi.0;
    }
    segments
}

#[deprecated = "unsafe"]
/// 经页表把指向以 `\0` 结尾字节序列的指针转换为 `String`
pub unsafe fn translated_str(token: usize, ptr: *const u8) -> String {
    let pt = PageTable::from_token(token, FrameAllocator);
    let mut text = String::new();
    let mut cursor = ptr as usize;
    // 逐字节翻译，遇到 NUL 即收尾；翻译失败沿用原行为直接 panic
    loop {
        let pa = pt.translate_va(VirtAddr::from(cursor)).unwrap();
        let byte: u8 = *pa.get_mut();
        if byte == 0 {
            break;
        }
        text.push(byte as char);
        cursor += 1;
    }
    text
}

#[allow(unused)]
#[deprecated = "unsafe"]
/// 经页表解析任意类型指针并返回其不可变引用
pub unsafe fn translated_ref<T>(token: usize, ptr: *const T) -> &'static T {
    let pt = PageTable::from_token(token, FrameAllocator);
    let va = VirtAddr::from(ptr as usize);
    pt.translate_va(va).unwrap().get_ref()
}

#[deprecated = "unsafe"]
/// 经页表解析任意类型指针并返回其可变引用
pub unsafe fn translated_refmut<T>(token: usize, ptr: *mut T) -> &'static mut T {
    let pt = PageTable::from_token(token, FrameAllocator);
    let va = VirtAddr::from(ptr as usize);
    pt.translate_va(va).unwrap().get_mut()
}

/// 在给定 user_vm_space 内将用户虚地址翻译为物理地址（含权限校验）
pub fn translate_uva_checked(
    user_vm_space: &mut UserAddrSpace,
    va: VirtAddr,
    access_type: MemAccessKind,
) -> Option<PhysAddr> {
    // 快路径：页表项已存在且权限满足，直接拼出物理地址返回
    if let Some((entry, _)) = user_vm_space.get_page_table().find_pte(va.floor()) {
        if access_type.can_access(entry.flags()) {
            return Some(entry.ppn().start_addr() + va.page_offset());
        }
    }
    // 慢路径：缺页或权限不足，先尝试处理缺页再翻译
    user_vm_space.handle_page_fault(va, access_type).ok()?;
    Some(user_vm_space.translate_va(va).unwrap())
}

#[allow(unused)]
#[deprecated = "UserArrPtr is better"]
/// 将内核数据写出到用户空间
pub fn copy_out<T: Copy>(user_vm_space: &mut UserAddrSpace, mut dst: VirtAddr, mut src: &[T]) {
    assert!(dst.0 < Constant::USER_ADDR_SPACE.end);
    let elem_size = size_of::<T>();
    // elem_size 必须是 2 的幂、不大于一页，且 dst 已按 elem_size 对齐
    assert!(elem_size & (elem_size - 1) == 0);
    assert!(elem_size <= Constant::PAGE_SIZE);
    assert!(dst.0 & (elem_size - 1) == 0);
    let mut remaining = src.len() * elem_size;
    while remaining > 0 {
        // 本轮最多写到当前页末尾
        let chunk = min(remaining, Constant::PAGE_SIZE - dst.page_offset());
        let count = chunk / elem_size;
        let pa = translate_uva_checked(user_vm_space, dst, MemAccessKind::WRITE).unwrap();
        let target = unsafe { &mut *slice_from_raw_parts_mut(pa.get_ptr(), count) };
        let (head, tail) = src.split_at(count);
        target.copy_from_slice(head);
        src = tail;
        dst += chunk;
        remaining -= chunk;
    }
}

#[allow(unused)]
/// 将一个字符串（含末尾 NUL）写出到用户空间
pub fn copy_out_str(user_vm_space: &mut UserAddrSpace, mut dst: VirtAddr, str: &str) {
    assert!(dst.0 < Constant::USER_ADDR_SPACE.end);
    let mut rest = str.as_bytes();
    // remaining 含末尾要补写的那个 NUL 字节
    let mut remaining = rest.len() + 1;

    // 先把跨整页的部分逐页拷完；一旦本页能容下剩余全部（含 NUL）就跳出
    loop {
        let avail = Constant::PAGE_SIZE - dst.page_offset();
        let chunk = min(remaining, avail);
        if chunk == remaining {
            break;
        }
        let pa = translate_uva_checked(user_vm_space, dst, MemAccessKind::WRITE).unwrap();
        let target = unsafe { &mut *slice_from_raw_parts_mut(pa.get_ptr(), chunk) };
        target.copy_from_slice(&rest[..chunk]);
        rest = &rest[chunk..];
        dst += chunk;
        remaining -= chunk;
    }

    // 收尾页：写入剩余字节并补上结尾 NUL
    let pa = translate_uva_checked(user_vm_space, dst, MemAccessKind::WRITE).unwrap();
    let target = unsafe { &mut *slice_from_raw_parts_mut(pa.get_ptr(), remaining) };
    let body = remaining - 1;
    target[..body].copy_from_slice(&rest[..body]);
    target[body] = 0;
}

#[allow(unused)]
#[deprecated = "UserArrPtr is better"]
/// 从用户空间读入数据到内核缓冲
pub fn copy_in<T: Copy>(user_vm_space: &mut UserAddrSpace, mut dst: &mut [T], mut src: VirtAddr) {
    let elem_size = size_of::<T>();
    // elem_size 必须是 2 的幂、不大于一页，且 src 已按 elem_size 对齐
    assert!(elem_size & (elem_size - 1) == 0);
    assert!(elem_size <= Constant::PAGE_SIZE);
    assert!(src.0 & (elem_size - 1) == 0);
    let mut remaining = dst.len() * elem_size;
    while remaining > 0 {
        // 本轮最多读到当前页末尾
        let chunk = min(remaining, Constant::PAGE_SIZE - src.page_offset());
        let count = chunk / elem_size;
        let pa = translate_uva_checked(user_vm_space, src, MemAccessKind::READ).unwrap();
        let source = unsafe { &mut *slice_from_raw_parts_mut(pa.get_ptr(), count) };
        let (head, tail) = dst.split_at_mut(count);
        head.copy_from_slice(source);
        dst = tail;
        src += chunk;
        remaining -= chunk;
    }
}

#[allow(unused, deprecated)]
/// 从用户空间读入字符串内容
pub unsafe fn copy_in_str(user_vm_space: &mut UserAddrSpace, str: &mut str, src: VirtAddr) {
    copy_in(user_vm_space, str.as_bytes_mut(), src);
}

/// 用户与内核之间交换数据用的 u8 切片集合
#[deprecated]
pub struct UserBuffer {
    /// 由若干 u8 切片组成
    pub buffers: Vec<&'static mut [u8]>,
}

#[allow(deprecated)]
impl UserBuffer {
    /// 根据给定切片集合构造 `UserBuffer`
    pub fn new(buffers: Vec<&'static mut [u8]>) -> Self {
        Self { buffers }
    }
    /// 返回 `UserBuffer` 中所有切片的总字节数
    pub fn len(&self) -> usize {
        self.buffers.iter().map(|slice| slice.len()).sum()
        // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/mm/page_table.rs
    }
}

#[allow(deprecated)]
impl IntoIterator for UserBuffer {
    type Item = *mut u8;
    type IntoIter = UserBufferIterator;
    fn into_iter(self) -> Self::IntoIter {
        UserBufferIterator {
            buffers: self.buffers,
            current_buffer: 0,
            current_idx: 0,
        }
    }
}
/// `UserBuffer` 的迭代器
// ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/mm/page_table.rs
#[deprecated]
pub struct UserBufferIterator {
    buffers: Vec<&'static mut [u8]>,
    current_buffer: usize,
    current_idx: usize,
}

#[allow(deprecated)]
impl Iterator for UserBufferIterator {
    type Item = *mut u8;
    fn next(&mut self) -> Option<Self::Item> {
        // 当前缓冲索引越界即表示迭代结束
        if self.current_buffer >= self.buffers.len() {
            return None;
        }
        let buf = &mut self.buffers[self.current_buffer];
        let buf_len = buf.len();
        let cell = &mut buf[self.current_idx] as *mut _;
        // 推进到下一个字节；若已到本切片末尾则跨到下一段切片
        if self.current_idx + 1 < buf_len {
            self.current_idx += 1;
        } else {
            self.current_idx = 0;
            self.current_buffer += 1;
        }
        Some(cell)
    }
}
