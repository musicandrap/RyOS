use alloc::{alloc::Global, collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
use core::{fmt::Debug, ops::Range};

use bitflags::bitflags;
use hal::{
    addr::{PhysAddr, PhysPageNum, VirtAddr, VirtPageNum},
    instruction::{Instruction, InstructionHal},
    pagetable::{MapPerm, PageTableHal},
    util::smart_point::StrongArc,
};
use xmas_elf::{reader::Reader, ElfFile};

use crate::{
    fs::vfs::File,
    ipc::sysv,
    sync::mutex::{spin_mutex::SpinMutex, MutexSupport},
    syscall::{mm::MmapFlags, SysError, SysResult},
    task::utils::AuxHeader,
};

use super::{allocator::FrameAllocator, FrameTracker, PageTable};

/// 标识内核侧某段虚拟内存区域所属的类别
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernVmAreaType {
    /// 一般用途的数据区
    Data,
    /// 对物理内存的直接映射
    PhysMem,
    /// 用于 MMIO 的寄存器区
    MemMappedReg,
    /// 内核栈空间
    KernelStack,
    /// 信号处理结束后的返回跳板
    SigretTrampoline,
    /// 内核运行期动态申请的虚拟内存
    VirtMemory,
    /// 由文件映射而来的区域
    Mmap,
}

/// 标识用户侧某段虚拟内存区域所属的类别
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmRegionKind {
    /// 程序数据区
    Data,
    /// 堆区
    Heap,
    /// 栈区
    Stack,
    /// 文件映射区
    Mmap,
}

bitflags! {
    pub struct MapFlags: u8 {
        const SHARED = 1 << 0;
    }
}

bitflags! {
    /// Persistent Linux `madvise` attributes attached to a VMA.  Access-pattern
    /// hints that do not affect later VM operations are deliberately not kept.
    pub struct VmAdvice: u16 {
        const DONTFORK   = 1 << 0;
        const WIPEONFORK = 1 << 1;
        const DONTDUMP   = 1 << 2;
        const HUGEPAGE   = 1 << 3;
        const NOHUGEPAGE = 1 << 4;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmLockMode {
    Unlocked,
    Locked,
    OnFault,
}

impl From<MmapFlags> for MapFlags {
    fn from(value: MmapFlags) -> Self {
        // 与原实现保持一致：命中 MAP_SHARED 或 MAP_SHARED_VALIDATE 即置 SHARED 位
        let is_shared =
            value.contains(MmapFlags::MAP_SHARED) || value.contains(MmapFlags::MAP_SHARED_VALIDATE);
        if is_shared {
            MapFlags::SHARED
        } else {
            MapFlags::empty()
        }
    }
}

#[allow(missing_docs)]
#[derive(Clone)]
pub enum VmBacking {
    None,
    File(Arc<dyn File>),
    Shm(Arc<sysv::ShmSegment>),
}

impl PartialEq for VmBacking {
    fn eq(&self, other: &Self) -> bool {
        // 同类后备各自比较身份；否则退化为判别式相等
        if let (Self::File(this_file), Self::File(that_file)) = (self, other) {
            return this_file.as_ref() as *const _ == that_file.as_ref();
        }
        if let (Self::Shm(this_shm), Self::Shm(that_shm)) = (self, other) {
            // IPC_RMID 后 id 可以复用；匿名 MAP_SHARED 后备的 id 还恒为 0。
            // VMA 连续性必须比较对象身份，否则会把两个不相关的页缓存合并。
            return Arc::ptr_eq(this_shm, that_shm);
        }
        core::mem::discriminant(self) == core::mem::discriminant(other)
    }
}

impl Debug for VmBacking {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if let Self::File(file_ref) = self {
            return f
                .debug_tuple("File")
                .field(&(file_ref.dentry().unwrap().name()))
                .finish();
        }
        if let Self::Shm(shm_ref) = self {
            return f.debug_tuple("Shm").field(&shm_ref.get_id()).finish();
        }
        write!(f, "None")
    }
}

#[allow(missing_docs)]
impl VmBacking {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn is_some(&self) -> bool {
        !self.is_none()
    }

    pub fn is_file(&self) -> bool {
        matches!(self, Self::File(_))
    }

    pub fn is_shm(&self) -> bool {
        matches!(self, Self::Shm(_))
    }

    pub fn unwrap_file(self) -> Arc<dyn File> {
        let Self::File(handle) = self else {
            panic!("VmBacking is not File")
        };
        handle
    }

    pub fn unwrap_shm(self) -> Arc<sysv::ShmSegment> {
        let Self::Shm(handle) = self else {
            panic!("VmBacking is not Shm")
        };
        handle
    }
}

impl From<Option<Arc<dyn File>>> for VmBacking {
    fn from(value: Option<Arc<dyn File>>) -> Self {
        value.map_or(Self::None, Self::File)
    }
}

impl From<Option<Arc<sysv::ShmSegment>>> for VmBacking {
    fn from(value: Option<Arc<sysv::ShmSegment>>) -> Self {
        value.map_or(Self::None, Self::Shm)
    }
}

#[allow(missing_docs, unused)]
pub struct VmRegion {
    pub range_va: Range<VirtAddr>,
    pub vma_type: VmRegionKind,
    pub map_perm: MapPerm,
    frames: BTreeMap<VirtPageNum, StrongArc<FrameTracker>>,
    /// 仅在 mmap 相关情形下生效
    pub file: VmBacking,
    pub map_flags: MapFlags,
    /// 相对文件起始的偏移量
    pub offset: usize,
    /// 映射所涉文件的字节数
    pub len: usize,
    pub advice: VmAdvice,
    pub lock_mode: VmLockMode,
    /// Logical protection key.  The supported QEMU targets have no pkey
    /// hardware, but Linux allocation/lifetime semantics still live in VMA
    /// metadata and ordinary PTE permissions enforce access.
    pub pkey: u8,
    /// `mseal(2)` is irreversible for the lifetime of this VMA fragment.
    pub sealed: bool,
}

impl Debug for VmRegion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VmRegion")
            .field("range_va", &self.range_va)
            .field("vma_type", &self.vma_type)
            .field("map_perm", &self.map_perm)
            .field("file", &self.file)
            .field("map_flags", &self.map_flags)
            .field("offset", &self.offset)
            .field("len", &self.len)
            .field("advice", &self.advice)
            .field("lock_mode", &self.lock_mode)
            .field("pkey", &self.pkey)
            .field("sealed", &self.sealed)
            .finish()
    }
}

#[allow(missing_docs, unused)]
#[derive(Debug, Clone)]
/// 用户态 VMA 的不可变快照
pub struct VmRegionView {
    pub range_va: Range<VirtAddr>,
    pub vma_type: VmRegionKind,
    pub map_perm: MapPerm,
    /// 仅在 mmap 相关情形下生效
    pub file: VmBacking,
    pub map_flags: MapFlags,
    /// 相对文件起始的偏移量
    pub offset: usize,
    /// 映射所涉文件的字节数
    pub len: usize,
    pub advice: VmAdvice,
    pub lock_mode: VmLockMode,
    pub pkey: u8,
    pub sealed: bool,
}

impl From<&VmRegion> for VmRegionView {
    fn from(value: &VmRegion) -> Self {
        // 先把需要克隆的字段单独取出，其余按值拷贝；字段顺序与定义无关
        let range_va = value.range_va.clone();
        let file = value.file.clone();
        Self {
            offset: value.offset,
            len: value.len,
            map_flags: value.map_flags,
            map_perm: value.map_perm,
            vma_type: value.vma_type,
            range_va,
            file,
            advice: value.advice,
            lock_mode: value.lock_mode,
            pkey: value.pkey,
            sealed: value.sealed,
        }
    }
}

impl VmRegionView {
    pub fn get_mmap_flags(&self) -> MmapFlags {
        // SHARED 与否决定 MAP_SHARED / MAP_PRIVATE
        let mut result = if self.map_flags.contains(MapFlags::SHARED) {
            MmapFlags::MAP_SHARED
        } else {
            MmapFlags::MAP_PRIVATE
        };
        // 无文件后备即为匿名映射
        if !self.file.is_file() {
            result.insert(MmapFlags::MAP_ANONYMOUS);
        }
        result
    }
}

#[allow(missing_docs, unused)]
impl VmRegion {
    fn new(range_va: Range<VirtAddr>, vma_type: VmRegionKind, map_perm: MapPerm) -> Self {
        // 非 mmap 区域：无文件后备、无标志、偏移与长度均为 0
        Self {
            frames: BTreeMap::new(),
            file: VmBacking::None,
            map_flags: MapFlags::empty(),
            offset: 0,
            len: 0,
            map_perm,
            vma_type,
            range_va,
            advice: VmAdvice::empty(),
            lock_mode: VmLockMode::Unlocked,
            pkey: 0,
            sealed: false,
        }
    }

    fn new_mmap(
        range_va: Range<VirtAddr>,
        map_perm: MapPerm,
        flags: MmapFlags,
        file: VmBacking,
        offset: usize,
        len: usize,
    ) -> Self {
        // mmap 区域：类型固定为 Mmap，并携带文件/偏移/长度等信息
        Self {
            frames: BTreeMap::new(),
            map_flags: flags.into(),
            vma_type: VmRegionKind::Mmap,
            offset,
            len,
            file,
            map_perm,
            range_va,
            advice: VmAdvice::empty(),
            lock_mode: VmLockMode::Unlocked,
            pkey: 0,
            sealed: false,
        }
    }

    fn to_view(&self) -> VmRegionView {
        // 直接复用 From<&VmRegion> 的转换逻辑，避免字段拷贝重复
        VmRegionView::from(self)
    }
}

#[allow(missing_docs, unused)]
pub struct KernVmArea {
    range_va: Range<VirtAddr>,
    pub vma_type: KernVmAreaType,
    pub map_perm: MapPerm,
    pub frames: BTreeMap<VirtPageNum, StrongArc<FrameTracker>>,
    /// 仅在 mmap 相关情形下生效
    pub file: Option<Arc<dyn File>>,
}

#[allow(missing_docs, unused)]
impl KernVmArea {
    pub fn new(range_va: Range<VirtAddr>, vma_type: KernVmAreaType, map_perm: MapPerm) -> Self {
        Self {
            frames: BTreeMap::new(),
            file: None,
            map_perm,
            vma_type,
            range_va,
        }
    }
}

bitflags! {
    /// 描述触发缺页时正在尝试的那种访问操作
    pub struct MemAccessKind: u8 {
        /// 读取操作
        const READ = 1 << 0;
        /// 写入操作
        const WRITE = 1 << 1;
        /// 取指执行操作
        const EXECUTE = 1 << 2;
        /// 同时具备读与写
        const READ_WRITE = Self::READ.bits | Self::WRITE.bits;
    }
}

#[allow(missing_docs, unused)]
impl MemAccessKind {
    pub fn can_access(self, perm: MapPerm) -> bool {
        // 三种请求逐位核对。执行-only 并不隐含可读；LA 的 W+NR 也是
        // 合法硬件权限。RV 的 W=>R 约束在 MmapProt→MapPerm 层规范化，
        // 不能泄漏成跨架构的软件访问规则。
        let read_ok = !self.contains(Self::READ) || perm.contains(MapPerm::R);
        let write_ok = !self.contains(Self::WRITE) || perm.contains(MapPerm::W);
        let exec_ok = !self.contains(Self::EXECUTE) || perm.contains(MapPerm::X);
        read_ok && write_ok && exec_ok
        // ★[借鉴·Chronix] 下 21 行沿用自 Chronix:os/src/mm/vm/mod.rs
    }
}

#[allow(missing_docs)]
pub type StackTop = usize;
#[allow(missing_docs)]
pub type EntryPoint = usize;
#[allow(missing_docs)]
pub type MaxEndVpn = VirtPageNum;
#[allow(missing_docs)]
pub type StartPoint = VirtAddr;

#[allow(missing_docs, unused)]
pub trait KernVmSpaceHal {
    fn enable(&self);

    fn get_page_table(&self) -> &PageTable;

    fn new() -> Self;

    // [已删] to_user() —— 全内核零调用(已被 user_space_from_kernel_snapshot 取代,
    //   后者不持 KVMSPACE 锁)。留着只会多两个 OOM panic 点,随死代码清理一并移除。
    // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/mm/vm/mod.rs

    fn push_area(&mut self, area: KernVmArea, data: Option<&[u8]>);

    fn mmap(&mut self, file: Arc<dyn File>) -> Result<VirtAddr, ()>;

    fn unmap(&mut self, va: VirtAddr) -> Result<(), ()>;

    fn translate_vpn(&self, vpn: VirtPageNum) -> Option<PhysPageNum>;

    fn translate_va(&self, va: VirtAddr) -> Option<PhysAddr>;

    fn handle_page_fault(&mut self, va: VirtAddr, access_type: MemAccessKind) -> Result<(), ()>;
}

#[allow(missing_docs, unused)]
pub trait UserAddrSpaceOps: Sized {
    // ★[借鉴·Chronix] 下 20 行沿用自 Chronix:os/src/mm/vm/mod.rs

    fn new() -> Self;

    fn get_page_table(&self) -> &PageTable;

    fn enable(&self) {
        unsafe {
            self.get_page_table().enable_low();
            Instruction::tlb_flush_all();
        }
    }

    fn map_elf<T: Reader + ?Sized>(
        &mut self,
        elf: &ElfFile<'_, T>,
        elf_file: Option<Arc<dyn File>>,
        offset: VirtAddr,
    ) -> Result<(MaxEndVpn, StartPoint), ()>;

    fn from_elf<T: Reader + ?Sized>(
        elf: &ElfFile<'_, T>,
        elf_file: Option<Arc<dyn File>>,
    ) -> Result<(Self, StackTop, EntryPoint, Vec<AuxHeader>), SysError>;

    // [已删] from_existed —— 实现已随死代码清理移除(全内核零调用;现役 fork 走
    //   cow_snapshot + build_child_from_cow 两阶段)。本 trait 目前无任何实现者,
    //   仅作接口文档保留,故此处同步删除以免与真实代码脱节。

    /// 警告：调用方提供的 data 需要保证已对齐到页边界
    fn push_area(&mut self, area: VmRegion, data: Option<&[u8]>) -> Result<&mut VmRegion, ()>;

    fn reset_heap_break(&mut self, new_brk: VirtAddr) -> VirtAddr;

    fn handle_page_fault(&mut self, va: VirtAddr, access_type: MemAccessKind) -> Result<(), ()>;

    fn access_no_fault(&mut self, va: VirtAddr, len: usize, access_type: MemAccessKind) -> bool;

    fn ensure_access(
        &mut self,
        va: VirtAddr,
        len: usize,
        access_type: MemAccessKind,
    ) -> Result<(), ()>;

    fn check_free(&self, va: VirtAddr, len: usize) -> Result<(), ()>;

    fn get_area_view(&self, va: VirtAddr) -> Option<VmRegionView>;

    fn get_area_mut(&mut self, va: VirtAddr) -> Option<&mut VmRegion>;

    fn get_area_ref(&self, va: VirtAddr) -> Option<&VmRegion>;

    fn alloc_mmap_area(
        &mut self,
        va: VirtAddr,
        len: usize,
        perm: MapPerm,
        flags: MmapFlags,
        file: Arc<dyn File>,
        offset: usize,
    ) -> Result<VirtAddr, SysError>;

    fn alloc_anon_area(
        &mut self,
        va: VirtAddr,
        len: usize,
        perm: MapPerm,
        flags: MmapFlags,
        shm_id: usize,
        pid: usize,
    ) -> Result<VirtAddr, SysError>;

    fn unmap(&mut self, va: VirtAddr, len: usize) -> Result<VmRegion, SysError>;
    // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/mm/vm/mod.rs

    fn translate_vpn(&self, vpn: VirtPageNum) -> Option<PhysPageNum> {
        self.get_page_table().translate_vpn(vpn)
    }

    fn translate_va(&self, va: VirtAddr) -> Option<PhysAddr> {
        self.get_page_table().translate_va(va)
    }
}

pub mod uvm;
pub use uvm::*;

mod kvm;
pub use kvm::*;
