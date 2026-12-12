use core::{
    fmt::Debug,
    marker::PhantomData,
    ops::{Add, Deref, DerefMut, Sub},
    ptr::NonNull,
    str,
};

use hal::{
    addr::{VirtAddr, VirtAddrHal},
    constant::{Constant, ConstantsHal},
};

use crate::{
    mm::vm::UserVmPagesLocker,
    processor::context::SumGuard,
    sync::mutex::{spin_rw_mutex::RwSpinLock, MutexSupport},
    syscall::SysError,
};

use super::{
    vm::{MemAccessKind, UserAddrSpaceOps},
    UserAddrSpace,
};

pub trait UserPtrAccess {}

pub trait UserWritePtr: UserPtrAccess {}

pub trait UserReadPtr: UserPtrAccess {}

#[derive(Debug, Clone, Copy)]
pub struct ReadProbe;

#[derive(Debug, Clone, Copy)]
pub struct WriteProbe;

impl UserPtrAccess for ReadProbe {}
impl UserPtrAccess for WriteProbe {}

impl UserReadPtr for ReadProbe {}
impl UserReadPtr for WriteProbe {}
impl UserWritePtr for WriteProbe {}

#[repr(C)]
pub struct UserMutPtr<T> {
    ptr: *mut T,
}

impl<T> Debug for UserMutPtr<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserMutPtr")
            .field("ptr", &self.ptr)
            .finish()
    }
}

impl<T> Clone for UserMutPtr<T> {
    fn clone(&self) -> Self {
        Self { ptr: self.ptr }
    }
}

impl<T> Copy for UserMutPtr<T> {}

impl<T> UserMutPtr<T> {
    /// 由原始指针包装出用户态指针对象
    pub fn new(ptr: *const T) -> Self {
        // Rust 引用即使指向零大小类型也要求非 NULL 且正确对齐。
        let ptr = if size_of::<T>() == 0 && ptr.is_null() {
            NonNull::<T>::dangling().as_ptr()
        } else {
            ptr as *mut T
        };
        Self { ptr }
    }

    pub fn cast<T2>(self) -> UserMutPtr<T2> {
        UserMutPtr {
            ptr: self.ptr as *mut T2,
        }
    }

    /// 私有 helper：把一次访问校验结果 (Ok/Err) 折叠为带 probe 标记的标量指针。
    /// 仅做边界判定与样板构造，不触碰任何锁/PTE；校验本体由调用方原样传入。
    fn fold_probe<P: UserPtrAccess>(self, probed: Result<(), ()>) -> Option<UserScalarPtr<T, P>> {
        match probed {
            Ok(()) => Some(UserScalarPtr {
                raw: self,
                _mark: PhantomData,
                _sum_guard: SumGuard::new(),
                locker: UserVmPagesLocker {},
            }),
            Err(()) => None,
        }
    }

    pub fn ensure_read(self, vm: &mut UserAddrSpace) -> Option<UserScalarPtr<T, ReadProbe>> {
        if self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed = vm.ensure_access(va, size_of::<T>(), MemAccessKind::READ);
        self.fold_probe(probed)
    }

    pub fn ensure_read_with_lock(
        self,
        vm: &RwSpinLock<UserAddrSpace, impl MutexSupport>,
    ) -> Option<UserScalarPtr<T, ReadProbe>> {
        if self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed =
            UserAddrSpace::ensure_access_in_lock(vm, va, size_of::<T>(), MemAccessKind::READ);
        self.fold_probe(probed)
    }

    pub fn ensure_write(self, vm: &mut UserAddrSpace) -> Option<UserScalarPtr<T, WriteProbe>> {
        if self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed = vm.ensure_access(va, size_of::<T>(), MemAccessKind::WRITE);
        self.fold_probe(probed)
    }

    pub fn ensure_write_with_lock(
        self,
        vm: &RwSpinLock<UserAddrSpace, impl MutexSupport>,
    ) -> Option<UserScalarPtr<T, WriteProbe>> {
        if self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed =
            UserAddrSpace::ensure_access_in_lock(vm, va, size_of::<T>(), MemAccessKind::WRITE);
        self.fold_probe(probed)
    }

    pub fn reset(&mut self, ptr: *mut T) {
        self.ptr = ptr;
    }

    pub fn is_null(&self) -> bool {
        self.ptr.is_null()
    }

    /// 略过校验，直接返回内部裸指针
    pub unsafe fn to_raw_ptr_unchecked(&self) -> *mut T {
        self.ptr
    }

    /// 略过校验，借出一个只读引用
    pub unsafe fn to_ref_unchecked(&self) -> &T {
        &*self.ptr
    }

    /// 略过校验，借出一个可写引用
    pub unsafe fn to_mut_unchecked(&self) -> &mut T {
        &mut *self.ptr
    }
}

impl UserMutPtr<u8> {
    pub fn cstr_slice(self, vm: &mut UserAddrSpace) -> Result<UserArrPtr<u8, ReadProbe>, SysError> {
        // ★[LTP lstat02/stat03/readlink03] 路径上限须是 PATH_MAX(4096) 而非 256。
        //   旧的 256 上限把 ELOOP 用例里 ~474 字节的符号链接环路径提前误判成 ENAMETOOLONG,
        //   使 lstat/stat/readlink 在应返回 ELOOP 处返回 ENAMETOOLONG。改为按 Linux getname 语义:
        //   非 NUL 字节数 >= PATH_MAX(4096) 才 ENAMETOOLONG(MAX_LEN=4095, `> MAX_LEN` 即 >=4096)。
        //   4097/4098 字节的 ENAMETOOLONG 测试路径仍命中;单分量 >255 由 user_path_to_string 兜底。
        self.cstr_slice_bounded(vm, 4096, SysError::ENAMETOOLONG)
    }

    /// 扫描一个以 NUL 结尾的用户字节串，并允许调用方指定“含 NUL”的总上限及
    /// 超限 errno。路径名与 exec argv/envp 的 ABI 上限不同，不能共用 PATH_MAX。
    pub fn cstr_slice_bounded(
        self,
        vm: &mut UserAddrSpace,
        max_len_including_nul: usize,
        too_long: SysError,
    ) -> Result<UserArrPtr<u8, ReadProbe>, SysError> {
        if max_len_including_nul == 0 {
            return Err(too_long);
        }
        let sum = SumGuard::new();
        let head = self.ptr;
        let mut cursor = self.ptr;
        let mut length = 0;
        // 以页为单位逐页校验可读性，再在页内扫描直到遇到 NUL
        'pages: loop {
            vm.ensure_access((cursor as usize).into(), 1, MemAccessKind::READ)
                .map_err(|_| SysError::EFAULT)?;
            // 当前指针所在页的下一页起始，作为本页扫描的终点
            let page_end =
                ((cursor as usize + Constant::PAGE_SIZE) & !(Constant::PAGE_SIZE - 1)) as *mut u8;
            // 页内逐字节前进：到页尾即跳出去校验下一页
            loop {
                if cursor == page_end {
                    break;
                }
                // 单次解引用取出当前字节，再据其值分流（不改变读取顺序）
                let byte = unsafe { *cursor };
                if byte == 0u8 {
                    // 命中字符串结尾，按已统计长度构造只读切片
                    break 'pages Ok(UserArrPtr {
                        raw: UserMutSlice {
                            len: length,
                            ptr: head,
                        },
                        _mark: PhantomData,
                        _sum_guard: sum,
                        locker: UserVmPagesLocker {},
                    });
                }
                length += 1;
                if length >= max_len_including_nul {
                    break 'pages Err(too_long);
                }
                cursor = unsafe { cursor.add(1) };
            }
            cursor = page_end;
        }
    }
}

impl<T> From<*const T> for UserMutPtr<T> {
    fn from(value: *const T) -> Self {
        Self {
            ptr: value as *mut T,
        }
    }
}

impl<T> From<*mut T> for UserMutPtr<T> {
    fn from(value: *mut T) -> Self {
        Self { ptr: value }
    }
}

impl<T> PartialEq<*mut T> for UserMutPtr<T> {
    fn eq(&self, other: &*mut T) -> bool {
        self.ptr == *other
    }
}

impl<T> PartialEq<*const T> for UserMutPtr<T> {
    fn eq(&self, other: &*const T) -> bool {
        self.ptr as *const T == *other
    }
}

impl<T> PartialEq<&mut T> for UserMutPtr<T> {
    fn eq(&self, other: &&mut T) -> bool {
        self.ptr as *const _ == (*other) as *const _
    }
}

impl<T> PartialEq<&T> for UserMutPtr<T> {
    fn eq(&self, other: &&T) -> bool {
        self.ptr as *const _ == (*other) as *const _
    }
}

impl<T> PartialEq for UserMutPtr<T> {
    fn eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }
}

impl<T> Add<usize> for UserMutPtr<T> {
    type Output = Self;

    fn add(self, rhs: usize) -> Self::Output {
        Self {
            ptr: unsafe { self.ptr.add(rhs) },
        }
    }
}

impl<T> Sub<usize> for UserMutPtr<T> {
    type Output = Self;

    fn sub(self, rhs: usize) -> Self::Output {
        Self {
            ptr: unsafe { self.ptr.sub(rhs) },
        }
    }
}

unsafe impl<T> Send for UserMutPtr<T> {}

#[derive(Clone)]
pub struct UserScalarPtr<T, P: UserPtrAccess> {
    pub raw: UserMutPtr<T>,
    _mark: PhantomData<P>,
    _sum_guard: SumGuard,
    locker: UserVmPagesLocker,
}

impl<T, P: UserPtrAccess> Deref for UserScalarPtr<T, P> {
    type Target = UserMutPtr<T>;

    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl<'a, T, P: UserPtrAccess> DerefMut for UserScalarPtr<T, P> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.raw
    }
}

impl<T, P: UserPtrAccess> UserScalarPtr<T, P> {
    pub fn cast<T2>(self) -> UserScalarPtr<T2, P> {
        UserScalarPtr {
            raw: self.raw.cast(),
            _mark: PhantomData,
            _sum_guard: self._sum_guard,
            locker: self.locker,
        }
    }

    pub unsafe fn cast_perm<P2: UserPtrAccess>(self) -> UserScalarPtr<T, P2> {
        UserScalarPtr {
            raw: self.raw,
            _mark: PhantomData,
            _sum_guard: self._sum_guard,
            locker: self.locker,
        }
    }
}

impl<T, P: UserPtrAccess> Debug for UserScalarPtr<T, P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserScalarPtr")
            .field("raw", &self.raw)
            .finish()
    }
}

impl<T, P: UserReadPtr> UserScalarPtr<T, P> {
    pub fn to_ref(&self) -> &T {
        unsafe { &*self.raw.ptr }
    }
}

impl<T, P: UserWritePtr> UserScalarPtr<T, P> {
    pub fn to_mut(&self) -> &mut T {
        unsafe { &mut *self.raw.ptr }
    }

    pub fn write(&self, val: T) {
        unsafe { self.raw.ptr.write(val) }
    }

    pub fn to_read(self) -> Option<UserScalarPtr<T, ReadProbe>> {
        Some(UserScalarPtr {
            raw: self.raw,
            _mark: PhantomData,
            _sum_guard: self._sum_guard,
            locker: self.locker,
        })
    }
}

unsafe impl<T, P: UserPtrAccess> Send for UserScalarPtr<T, P> {}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserMutSlice<T> {
    len: usize,
    ptr: *mut T,
}

impl<T> Debug for UserMutSlice<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserMutSlice")
            .field("len", &self.len)
            .field("ptr", &self.ptr)
            .finish()
    }
}

impl<T> UserMutSlice<T> {
    /// 依据起始指针和元素个数生成用户态切片描述
    pub fn new(ptr: *const T, len: usize) -> Self {
        // from_raw_parts 对空切片仍要求非 NULL、对齐指针；空操作不保留用户提供的占位地址。
        let ptr = if len == 0 {
            NonNull::<T>::dangling().as_ptr()
        } else {
            ptr as *mut T
        };
        Self { ptr, len }
    }

    /// 略过校验，返回底层裸切片指针
    pub unsafe fn to_raw_ptr_unchecked(&self) -> *mut [T] {
        core::slice::from_raw_parts_mut(self.ptr, self.len)
    }

    /// 略过校验，借出只读切片
    pub unsafe fn to_ref_unchecked(&self) -> &[T] {
        core::slice::from_raw_parts(self.ptr, self.len)
    }

    /// 略过校验，借出可写切片
    pub unsafe fn to_mut_unchecked(&self) -> &mut [T] {
        core::slice::from_raw_parts_mut(self.ptr, self.len)
    }

    /// 私有 helper：与标量版同理，把切片访问校验结果折叠为带标记的数组指针。
    /// 字节跨度仍由调用方算出 (size_of::<T>()*self.len) 后随校验一并传入。
    fn fold_probe<P: UserPtrAccess>(self, probed: Result<(), ()>) -> Option<UserArrPtr<T, P>> {
        match probed {
            Ok(()) => Some(UserArrPtr {
                raw: self,
                _mark: PhantomData,
                _sum_guard: SumGuard::new(),
                locker: UserVmPagesLocker {},
            }),
            Err(()) => None,
        }
    }

    pub fn ensure_read(self, vm: &mut UserAddrSpace) -> Option<UserArrPtr<T, ReadProbe>> {
        let bytes = size_of::<T>().checked_mul(self.len)?;
        if bytes > isize::MAX as usize || self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed = vm.ensure_access(va, bytes, MemAccessKind::READ);
        self.fold_probe(probed)
    }

    pub fn ensure_read_with_lock(
        self,
        vm: &RwSpinLock<UserAddrSpace, impl MutexSupport>,
    ) -> Option<UserArrPtr<T, ReadProbe>> {
        let bytes = size_of::<T>().checked_mul(self.len)?;
        if bytes > isize::MAX as usize || self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed = UserAddrSpace::ensure_access_in_lock(vm, va, bytes, MemAccessKind::READ);
        self.fold_probe(probed)
    }

    pub fn ensure_write(self, vm: &mut UserAddrSpace) -> Option<UserArrPtr<T, WriteProbe>> {
        let bytes = size_of::<T>().checked_mul(self.len)?;
        if bytes > isize::MAX as usize || self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed = vm.ensure_access(va, bytes, MemAccessKind::WRITE);
        self.fold_probe(probed)
    }

    pub fn ensure_write_with_lock(
        self,
        vm: &RwSpinLock<UserAddrSpace, impl MutexSupport>,
    ) -> Option<UserArrPtr<T, WriteProbe>> {
        let bytes = size_of::<T>().checked_mul(self.len)?;
        if bytes > isize::MAX as usize || self.ptr as usize % align_of::<T>() != 0 {
            return None;
        }
        let va = VirtAddr(self.ptr as usize);
        let probed = UserAddrSpace::ensure_access_in_lock(vm, va, bytes, MemAccessKind::WRITE);
        self.fold_probe(probed)
    }
}

impl<T, P: UserPtrAccess> Deref for UserArrPtr<T, P> {
    type Target = UserMutSlice<T>;

    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl<'a, T, P: UserPtrAccess> DerefMut for UserArrPtr<T, P> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.raw
    }
}

unsafe impl<T> Send for UserMutSlice<T> {}

#[derive(Clone)]
pub struct UserArrPtr<T, P: UserPtrAccess> {
    pub raw: UserMutSlice<T>,
    _mark: PhantomData<P>,
    _sum_guard: SumGuard,
    locker: UserVmPagesLocker,
}

impl<T, P: UserPtrAccess> Debug for UserArrPtr<T, P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserArrPtr")
            .field("raw", &self.raw)
            .finish()
    }
}

impl<T, P: UserPtrAccess> UserArrPtr<T, P> {
    pub unsafe fn cast_perm<P2: UserPtrAccess>(self) -> UserArrPtr<T, P2> {
        UserArrPtr {
            raw: self.raw,
            _mark: PhantomData,
            _sum_guard: self._sum_guard,
            locker: self.locker,
        }
    }
}

impl<T, P: UserReadPtr> UserArrPtr<T, P> {
    pub fn to_ref<'a>(&'a self) -> &'a [T] {
        unsafe { self.raw.to_ref_unchecked() }
    }
}

impl<P: UserReadPtr> UserArrPtr<u8, P> {
    pub fn to_str<'a>(&'a self) -> Result<&'a str, str::Utf8Error> {
        unsafe { str::from_utf8(self.raw.to_ref_unchecked()) }
    }
}

impl<T, P: UserWritePtr> UserArrPtr<T, P> {
    pub fn to_mut<'a>(&'a self) -> &'a mut [T] {
        unsafe { self.raw.to_mut_unchecked() }
    }
}

unsafe impl<T, P: UserPtrAccess> Send for UserArrPtr<T, P> {}
