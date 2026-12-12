//! Linux userfaultfd missing-page and write-protect handling.

use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Waker,
};

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use async_trait::async_trait;
use hal::{
    addr::{VirtAddr, VirtAddrHal, VirtPageNumHal},
    constant::{Constant, ConstantsHal},
};

use crate::{
    config::PAGE_SIZE,
    fs::{
        tmpfs::{
            dentry::TmpDentry,
            inode::{EmptyFile, TmpInode, TmpSysInode},
        },
        vfs::{file::PollEvents, inode::InodeMode, Dentry, File, FileShared},
        OpenFlags,
    },
    mm::{
        vm::{MapFlags, MemAccessKind, UserAddrSpaceOps, VmBacking},
        UserAddrSpace,
    },
    sync::mutex::{SpinNoIrqLock, SpinSmpRwLock},
    task::{current_task, fs::FdFlags, task::TaskBlock},
};

use super::{
    fd::put_file,
    uaccess::{read_val, reader_slice, try_kernel_bytes, write_val},
    SysError, SysResult,
};

const UFFD_API: u64 = 0xaa;

const UFFDIO_REGISTER: usize = 0xc020_aa00;
const UFFDIO_UNREGISTER: usize = 0x8010_aa01;
const UFFDIO_WAKE: usize = 0x8010_aa02;
const UFFDIO_COPY: usize = 0xc028_aa03;
const UFFDIO_ZEROPAGE: usize = 0xc020_aa04;
const UFFDIO_WRITEPROTECT: usize = 0xc018_aa06;
const UFFDIO_API: usize = 0xc018_aa3f;

const UFFDIO_REGISTER_MODE_MISSING: u64 = 1 << 0;
const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;
const UFFDIO_COPY_MODE_DONTWAKE: u64 = 1 << 0;
const UFFDIO_COPY_MODE_WP: u64 = 1 << 1;
const UFFDIO_ZEROPAGE_MODE_DONTWAKE: u64 = 1 << 0;
const UFFDIO_WRITEPROTECT_MODE_WP: u64 = 1 << 0;
const UFFDIO_WRITEPROTECT_MODE_DONTWAKE: u64 = 1 << 1;

const UFFD_EVENT_PAGEFAULT: u8 = 0x12;
const UFFD_PAGEFAULT_FLAG_WRITE: u64 = 1 << 0;
const UFFD_PAGEFAULT_FLAG_WP: u64 = 1 << 1;

const UFFD_USER_MODE_ONLY: usize = 1;
const O_NONBLOCK_RAW: usize = 0o4000;
const O_CLOEXEC_RAW: usize = 0o2000000;

const UFFD_FEATURE_PAGEFAULT_FLAG_WP: u64 = 1 << 0;
const UFFD_FEATURE_MISSING_SHMEM: u64 = 1 << 5;
const UFFD_FEATURE_WP_HUGETLBFS_SHMEM: u64 = 1 << 12;
// EVENT_FORK is deliberately absent.  Producing it requires fork to create a
// distinct child userfault context and fd before publishing the cloned mm;
// inheriting this file description alone cannot represent that lifecycle.
// With the bit absent, owner_pid/target_vm checks below strictly reject a
// child's cloned mm instead of fabricating a parent-backed event stream.
const SUPPORTED_FEATURES: u64 =
    UFFD_FEATURE_PAGEFAULT_FLAG_WP | UFFD_FEATURE_MISSING_SHMEM | UFFD_FEATURE_WP_HUGETLBFS_SHMEM;
const API_IOCTLS: u64 = (1u64 << 0) | (1u64 << 1) | (1u64 << 63);
const RANGE_MISSING_IOCTLS: u64 = (1u64 << 2) | (1u64 << 3) | (1u64 << 4);
const RANGE_WP_IOCTLS: u64 = (1u64 << 2) | (1u64 << 6);

static USERFAULT_INSTANCES: SpinNoIrqLock<Vec<Weak<UserfaultFd>>> = SpinNoIrqLock::new(Vec::new());

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UffdioRange {
    start: u64,
    len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UffdioRegister {
    range: UffdioRange,
    mode: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UffdioCopy {
    dst: u64,
    src: u64,
    len: u64,
    mode: u64,
    copy: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UffdioZeropage {
    range: UffdioRange,
    mode: u64,
    zeropage: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UffdioWriteprotect {
    range: UffdioRange,
    mode: u64,
}

#[derive(Clone, Copy)]
struct Registration {
    start: usize,
    end: usize,
    mode: u64,
    /// REGISTER reserves the interval before copying the negotiated ioctl
    /// mask back to userspace, but faults must not observe it until that copy
    /// succeeds.  Inactive reservations still participate in overlap checks.
    active: bool,
}

impl Registration {
    fn contains(&self, addr: usize) -> bool {
        self.start <= addr && addr < self.end
    }
}

struct WaitQueue(SpinNoIrqLock<Vec<Waker>>);

impl WaitQueue {
    const fn new() -> Self {
        Self(SpinNoIrqLock::new(Vec::new()))
    }

    fn register(&self, waker: &Waker) {
        let mut waiters = self.0.lock();
        if !waiters.iter().any(|old| old.will_wake(waker)) {
            waiters.push(waker.clone());
        }
    }

    fn wake_all(&self) {
        let waiters = core::mem::take(&mut *self.0.lock());
        for waker in waiters {
            waker.wake();
        }
    }
}

struct PendingFault {
    state: AtomicUsize,
    waiters: WaitQueue,
}

impl PendingFault {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicUsize::new(0),
            waiters: WaitQueue::new(),
        })
    }

    fn finish(&self, aborted: bool) {
        self.state
            .store(if aborted { 2 } else { 1 }, Ordering::Release);
        self.waiters.wake_all();
    }
}

/// A userfaultfd is a real anonymous file object tied to the creating
/// process's address space.  Registrations, queued ABI messages, and blocked
/// faults are shared by dup/forked file-table references to this object.
pub struct UserfaultFd {
    inner: FileShared,
    owner_pid: usize,
    target_vm: SpinNoIrqLock<Weak<SpinSmpRwLock<UserAddrSpace>>>,
    api_ready: AtomicBool,
    closed: AtomicBool,
    registrations: SpinNoIrqLock<Vec<Registration>>,
    writeprotected: SpinNoIrqLock<Vec<(usize, usize)>>,
    events: SpinNoIrqLock<VecDeque<[u8; 32]>>,
    pending: SpinNoIrqLock<BTreeMap<usize, Arc<PendingFault>>>,
    event_waiters: WaitQueue,
}

impl UserfaultFd {
    fn new(owner: &Arc<TaskBlock>, flags: OpenFlags) -> Arc<Self> {
        let dentry = TmpDentry::new("userfaultfd", None);
        dentry.set_inode(TmpSysInode::new(InodeMode::FILE, Arc::new(EmptyFile {})));
        let instance = Arc::new(Self {
            inner: FileShared {
                dentry,
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(flags),
            },
            owner_pid: owner.pid(),
            target_vm: SpinNoIrqLock::new(Arc::downgrade(&owner.get_vm_space_arc())),
            api_ready: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            registrations: SpinNoIrqLock::new(Vec::new()),
            writeprotected: SpinNoIrqLock::new(Vec::new()),
            events: SpinNoIrqLock::new(VecDeque::new()),
            pending: SpinNoIrqLock::new(BTreeMap::new()),
            event_waiters: WaitQueue::new(),
        });
        USERFAULT_INSTANCES.lock().push(Arc::downgrade(&instance));
        instance
    }

    fn validate_range(range: UffdioRange) -> Result<(usize, usize), SysError> {
        let start = usize::try_from(range.start).map_err(|_| SysError::EINVAL)?;
        let len = usize::try_from(range.len).map_err(|_| SysError::EINVAL)?;
        if start == 0 || start % PAGE_SIZE != 0 || len == 0 || len % PAGE_SIZE != 0 {
            return Err(SysError::EINVAL);
        }
        let end = start.checked_add(len).ok_or(SysError::EINVAL)?;
        if end > Constant::USER_ADDR_SPACE.end {
            return Err(SysError::EINVAL);
        }
        Ok((start, end))
    }

    fn target_vm(&self) -> Result<Arc<SpinSmpRwLock<UserAddrSpace>>, SysError> {
        self.target_vm.lock().upgrade().ok_or(SysError::ESRCH)
    }

    fn require_registration_target(&self) -> Result<Arc<SpinSmpRwLock<UserAddrSpace>>, SysError> {
        let caller = current_task().ok_or(SysError::ESRCH)?.clone();
        if caller.pid() != self.owner_pid {
            return Err(SysError::EPERM);
        }
        let caller_vm = caller.get_vm_space_arc();
        let mut target = self.target_vm.lock();
        match target.upgrade() {
            Some(existing) if Arc::ptr_eq(&existing, &caller_vm) => {}
            // exec clears every old registration before replacing the mm.  A
            // retained non-CLOEXEC context can then be rebound to the new mm.
            _ if self.registrations.lock().is_empty() => {
                *target = Arc::downgrade(&caller_vm);
            }
            _ => return Err(SysError::EINVAL),
        }
        Ok(caller_vm)
    }

    fn targets(&self, task: &Arc<TaskBlock>) -> bool {
        let task_vm = task.get_vm_space_arc();
        self.target_vm
            .lock()
            .upgrade()
            .is_some_and(|target| Arc::ptr_eq(&target, &task_vm))
    }

    fn require_api(&self) -> Result<(), SysError> {
        if self.api_ready.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(SysError::EINVAL)
        }
    }

    fn range_registered_with(&self, start: usize, end: usize, mode: u64) -> bool {
        Self::registrations_cover(&self.registrations.lock(), start, end, mode)
    }

    fn registrations_cover(
        registrations: &[Registration],
        start: usize,
        end: usize,
        mode: u64,
    ) -> bool {
        let mut cursor = start;
        while cursor < end {
            let Some(next_end) = registrations
                .iter()
                .filter(|registration| {
                    registration.active
                        && registration.start <= cursor
                        && cursor < registration.end
                        && (mode == 0 || registration.mode & mode != 0)
                })
                .map(|registration| registration.end)
                .max()
            else {
                return false;
            };
            cursor = next_end;
        }
        true
    }

    fn add_interval(intervals: &mut Vec<(usize, usize)>, mut start: usize, mut end: usize) {
        let mut i = 0;
        while i < intervals.len() {
            let (old_start, old_end) = intervals[i];
            if old_end < start || end < old_start {
                i += 1;
                continue;
            }
            start = start.min(old_start);
            end = end.max(old_end);
            intervals.remove(i);
        }
        intervals.push((start, end));
    }

    fn remove_interval(intervals: &mut Vec<(usize, usize)>, start: usize, end: usize) {
        let old = core::mem::take(intervals);
        for (old_start, old_end) in old {
            if old_end <= start || end <= old_start {
                intervals.push((old_start, old_end));
            } else {
                if old_start < start {
                    intervals.push((old_start, start));
                }
                if end < old_end {
                    intervals.push((end, old_end));
                }
            }
        }
    }

    fn queue_fault(&self, address: usize, flags: u64) -> Arc<PendingFault> {
        let page = address & !(PAGE_SIZE - 1);
        let mut pending = self.pending.lock();
        if let Some(existing) = pending.get(&page) {
            return existing.clone();
        }
        let fault = PendingFault::new();
        pending.insert(page, fault.clone());
        drop(pending);

        let mut message = [0u8; 32];
        message[0] = UFFD_EVENT_PAGEFAULT;
        message[8..16].copy_from_slice(&flags.to_ne_bytes());
        message[16..24].copy_from_slice(&(address as u64).to_ne_bytes());
        self.events.lock().push_back(message);
        self.event_waiters.wake_all();
        fault
    }

    /// Match and publish a fault while the registration lock is still held.
    /// This closes the unregister/exec race where a fault observed a range,
    /// unregister completed, and only then the fault inserted an orphaned
    /// pending object which nobody could ever wake.
    fn try_queue_fault(
        &self,
        address: usize,
        access: MemAccessKind,
        present: bool,
        backing_missing: bool,
    ) -> Option<Arc<PendingFault>> {
        let page = address & !(PAGE_SIZE - 1);
        let registrations = self.registrations.lock();
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let registration = registrations
            .iter()
            .copied()
            .find(|registration| registration.active && registration.contains(page))?;
        let writeprotected = (present || !backing_missing)
            && access.contains(MemAccessKind::WRITE)
            && registration.mode & UFFDIO_REGISTER_MODE_WP != 0
            && self
                .writeprotected
                .lock()
                .iter()
                .any(|&(start, end)| start <= page && page < end);
        let missing = backing_missing && registration.mode & UFFDIO_REGISTER_MODE_MISSING != 0;
        if !missing && !writeprotected {
            return None;
        }
        let mut flags = 0;
        if access.contains(MemAccessKind::WRITE) {
            flags |= UFFD_PAGEFAULT_FLAG_WRITE;
        }
        if writeprotected {
            flags |= UFFD_PAGEFAULT_FLAG_WP;
        }
        // queue_fault takes pending -> events while registration remains held;
        // unregister/reset take registration first and therefore cannot miss it.
        Some(self.queue_fault(address, flags))
    }

    fn finish_range(&self, start: usize, end: usize, aborted: bool) {
        let completed: Vec<Arc<PendingFault>> = {
            let mut pending = self.pending.lock();
            let keys: Vec<usize> = pending
                .range(start..end)
                .map(|(&address, _)| address)
                .collect();
            keys.into_iter()
                .filter_map(|key| pending.remove(&key))
                .collect()
        };
        for fault in completed {
            fault.finish(aborted);
        }
    }

    fn discard_events_range(&self, start: usize, end: usize) {
        self.events.lock().retain(|message| {
            let address = u64::from_ne_bytes(
                message[16..24]
                    .try_into()
                    .expect("userfault message address has fixed width"),
            ) as usize;
            !(start <= address && address < end)
        });
    }

    fn abort_all(&self) {
        // Pair with try_queue_fault's registration lock so process exit cannot
        // drain pending and then race with a late insertion.
        let _registrations = self.registrations.lock();
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = core::mem::take(&mut *self.pending.lock());
        for (_, fault) in pending {
            fault.finish(true);
        }
        self.event_waiters.wake_all();
    }

    fn reset_address_space(&self) {
        self.registrations.lock().clear();
        self.writeprotected.lock().clear();
        self.events.lock().clear();
        let pending = core::mem::take(&mut *self.pending.lock());
        for (_, fault) in pending {
            fault.finish(true);
        }
        self.event_waiters.wake_all();
    }

    fn register(&self, arg: usize) -> SysResult {
        self.require_api()?;
        let target_vm = self.require_registration_target()?;
        let mut request = read_val::<UffdioRegister>(arg)?;
        let valid_modes = UFFDIO_REGISTER_MODE_MISSING | UFFDIO_REGISTER_MODE_WP;
        if request.mode == 0 || request.mode & !valid_modes != 0 {
            return Err(SysError::EINVAL);
        }
        let (start, end) = Self::validate_range(request.range)?;
        {
            let space = target_vm.rlock();
            if !space.range_is_mapped(VirtAddr(start), end - start) {
                return Err(SysError::EINVAL);
            }
            // Anonymous memory and RyOS's two real shmem backings are handled.
            // Ordinary filesystem mappings remain excluded: intercepting them
            // would detach faults from page-cache, EOF and writeback semantics.
            space.for_each_area_in(VirtAddr(start), VirtAddr(end), |region| {
                let supported = match &region.file {
                    VmBacking::None | VmBacking::Shm(_) => true,
                    VmBacking::File(file) => {
                        region.map_flags.contains(MapFlags::SHARED)
                            && file
                                .inode()
                                .ok()
                                .is_some_and(|inode| inode.downcast_ref::<TmpInode>().is_some())
                    }
                };
                if supported {
                    core::ops::ControlFlow::Continue(())
                } else {
                    core::ops::ControlFlow::Break(SysError::EOPNOTSUPP)
                }
            })?;

            // Hold the mm read lock through cross-instance overlap checking
            // and publication.  munmap/MAP_FIXED cannot retire the VMA in the
            // former check-to-insert window.
            let mut instances = USERFAULT_INSTANCES.lock();
            instances.retain(|entry| entry.strong_count() != 0);
            for other in instances.iter().filter_map(Weak::upgrade) {
                if other.owner_pid != self.owner_pid {
                    continue;
                }
                if other
                    .registrations
                    .lock()
                    .iter()
                    .any(|registration| registration.start < end && start < registration.end)
                {
                    return Err(SysError::EBUSY);
                }
            }
            self.registrations.lock().push(Registration {
                start,
                end,
                mode: request.mode,
                active: false,
            });
            Ok(())
        }?;
        request.ioctls = (if request.mode & UFFDIO_REGISTER_MODE_MISSING != 0 {
            RANGE_MISSING_IOCTLS
        } else {
            0
        }) | (if request.mode & UFFDIO_REGISTER_MODE_WP != 0 {
            RANGE_WP_IOCTLS
        } else {
            0
        });
        if let Err(error) = write_val(arg, request) {
            self.registrations.lock().retain(|registration| {
                registration.active
                    || registration.start != start
                    || registration.end != end
                    || registration.mode != request.mode
            });
            return Err(error);
        }
        let mut registrations = self.registrations.lock();
        let reservation = registrations.iter_mut().find(|registration| {
            !registration.active
                && registration.start == start
                && registration.end == end
                && registration.mode == request.mode
        });
        let Some(reservation) = reservation else {
            // A concurrent unmap invalidated the reserved interval after the
            // ABI result was copied out but before publication.
            return Err(SysError::EINVAL);
        };
        reservation.active = true;
        Ok(0)
    }

    fn unregister(&self, arg: usize) -> SysResult {
        self.require_api()?;
        self.target_vm()?;
        let range = read_val::<UffdioRange>(arg)?;
        let (start, end) = Self::validate_range(range)?;
        if !self.range_registered_with(start, end, 0) {
            return Err(SysError::EINVAL);
        }
        let mut registrations = self.registrations.lock();
        let old = core::mem::take(&mut *registrations);
        for registration in old {
            if registration.end <= start || end <= registration.start {
                registrations.push(registration);
                continue;
            }
            if registration.start < start {
                registrations.push(Registration {
                    end: start,
                    ..registration
                });
            }
            if end < registration.end {
                registrations.push(Registration {
                    start: end,
                    ..registration
                });
            }
        }
        drop(registrations);
        Self::remove_interval(&mut self.writeprotected.lock(), start, end);
        self.discard_events_range(start, end);
        // Unregister hands unresolved holes back to the ordinary VM fault
        // path, so waiters retry rather than receiving SIGSEGV.
        self.finish_range(start, end, false);
        Ok(0)
    }

    fn wake_range(&self, arg: usize) -> SysResult {
        self.require_api()?;
        self.target_vm()?;
        let (start, end) = Self::validate_range(read_val::<UffdioRange>(arg)?)?;
        if !self.range_registered_with(start, end, 0) {
            return Err(SysError::EINVAL);
        }
        self.finish_range(start, end, false);
        Ok(0)
    }

    fn copy(&self, arg: usize) -> SysResult {
        self.require_api()?;
        let target_vm = self.target_vm()?;
        let mut request = read_val::<UffdioCopy>(arg)?;
        if request.mode & !(UFFDIO_COPY_MODE_DONTWAKE | UFFDIO_COPY_MODE_WP) != 0 {
            return Err(SysError::EINVAL);
        }
        let (start, end) = Self::validate_range(UffdioRange {
            start: request.dst,
            len: request.len,
        })?;
        if request.src as usize % PAGE_SIZE != 0
            || !self.range_registered_with(start, end, UFFDIO_REGISTER_MODE_MISSING)
            || request.mode & UFFDIO_COPY_MODE_WP != 0
                && !self.range_registered_with(start, end, UFFDIO_REGISTER_MODE_WP)
        {
            return Err(SysError::EINVAL);
        }
        let mut copied = 0usize;
        let mut page_buf = try_kernel_bytes(PAGE_SIZE)?;
        while start + copied < end {
            let src = match usize::try_from(request.src)
                .ok()
                .and_then(|base| base.checked_add(copied))
            {
                Some(src) => src,
                None => {
                    request.copy = if copied == 0 {
                        -(SysError::EFAULT as i64)
                    } else {
                        copied as i64
                    };
                    if copied != 0 && request.mode & UFFDIO_COPY_MODE_DONTWAKE == 0 {
                        self.finish_range(start, start + copied, false);
                    }
                    write_val(arg, request)?;
                    return if copied == 0 {
                        Err(SysError::EFAULT)
                    } else {
                        Ok(0)
                    };
                }
            };
            let source = match reader_slice::<u8>(src, PAGE_SIZE) {
                Ok(source) => source,
                Err(error) => {
                    request.copy = if copied == 0 {
                        -(error as i64)
                    } else {
                        copied as i64
                    };
                    if copied != 0 && request.mode & UFFDIO_COPY_MODE_DONTWAKE == 0 {
                        self.finish_range(start, start + copied, false);
                    }
                    write_val(arg, request)?;
                    return if copied == 0 { Err(error) } else { Ok(0) };
                }
            };
            page_buf.copy_from_slice(source.to_ref());
            let result = {
                let mut space = target_vm.lock();
                let page_start = start + copied;
                let page_end = page_start + PAGE_SIZE;
                let registrations = self.registrations.lock();
                if !Self::registrations_cover(
                    &registrations,
                    page_start,
                    page_end,
                    UFFDIO_REGISTER_MODE_MISSING,
                ) || request.mode & UFFDIO_COPY_MODE_WP != 0
                    && !Self::registrations_cover(
                        &registrations,
                        page_start,
                        page_end,
                        UFFDIO_REGISTER_MODE_WP,
                    )
                {
                    Err(SysError::EINVAL)
                } else {
                    let mut writeprotected = self.writeprotected.lock();
                    let already_wp = writeprotected.iter().any(|&(old_start, old_end)| {
                        old_start <= page_start && page_end <= old_end
                    });
                    let force_wp = request.mode & UFFDIO_COPY_MODE_WP != 0;
                    if force_wp && !already_wp {
                        Self::add_interval(&mut writeprotected, page_start, page_end);
                    }
                    let populated = space
                        .userfault_populate_page(VirtAddr(page_start), Some(page_buf.as_slice()));
                    match populated {
                        Ok(()) if already_wp || force_wp => {
                            space.userfault_writeprotect(VirtAddr(page_start), PAGE_SIZE, true)
                        }
                        Ok(()) => Ok(()),
                        Err(error) => {
                            if force_wp && !already_wp {
                                Self::remove_interval(&mut writeprotected, page_start, page_end);
                            }
                            Err(error)
                        }
                    }
                }
            };
            if let Err(error) = result {
                request.copy = if copied == 0 {
                    -(error as i64)
                } else {
                    copied as i64
                };
                if copied != 0 && request.mode & UFFDIO_COPY_MODE_DONTWAKE == 0 {
                    self.finish_range(start, start + copied, false);
                }
                write_val(arg, request)?;
                return if copied == 0 { Err(error) } else { Ok(0) };
            }
            copied += PAGE_SIZE;
        }
        request.copy = copied as i64;
        if request.mode & UFFDIO_COPY_MODE_DONTWAKE == 0 {
            self.finish_range(start, end, false);
        }
        // Page publication is already committed.  A bad result pointer may
        // make the ioctl return EFAULT, but must never strand the resolved
        // faults asleep after their pages became visible.
        write_val(arg, request)?;
        Ok(0)
    }

    fn zeropage(&self, arg: usize) -> SysResult {
        self.require_api()?;
        let target_vm = self.target_vm()?;
        let mut request = read_val::<UffdioZeropage>(arg)?;
        if request.mode & !UFFDIO_ZEROPAGE_MODE_DONTWAKE != 0 {
            return Err(SysError::EINVAL);
        }
        let (start, end) = Self::validate_range(request.range)?;
        if !self.range_registered_with(start, end, UFFDIO_REGISTER_MODE_MISSING) {
            return Err(SysError::EINVAL);
        }
        let mut populated = 0usize;
        while start + populated < end {
            let page_start = start + populated;
            let page_end = page_start + PAGE_SIZE;
            let result = {
                let mut space = target_vm.lock();
                let registrations = self.registrations.lock();
                if !Self::registrations_cover(
                    &registrations,
                    page_start,
                    page_end,
                    UFFDIO_REGISTER_MODE_MISSING,
                ) {
                    Err(SysError::EINVAL)
                } else {
                    let writeprotected = self.writeprotected.lock();
                    let keep_wp = writeprotected.iter().any(|&(old_start, old_end)| {
                        old_start <= page_start && page_end <= old_end
                    });
                    let populated = space.userfault_populate_page(VirtAddr(page_start), None);
                    match populated {
                        Ok(()) if keep_wp => {
                            space.userfault_writeprotect(VirtAddr(page_start), PAGE_SIZE, true)
                        }
                        result => result,
                    }
                }
            };
            if let Err(error) = result {
                request.zeropage = if populated == 0 {
                    -(error as i64)
                } else {
                    populated as i64
                };
                if populated != 0 && request.mode & UFFDIO_ZEROPAGE_MODE_DONTWAKE == 0 {
                    self.finish_range(start, start + populated, false);
                }
                write_val(arg, request)?;
                return if populated == 0 { Err(error) } else { Ok(0) };
            }
            populated += PAGE_SIZE;
        }
        request.zeropage = populated as i64;
        if request.mode & UFFDIO_ZEROPAGE_MODE_DONTWAKE == 0 {
            self.finish_range(start, end, false);
        }
        write_val(arg, request)?;
        Ok(0)
    }

    fn writeprotect(&self, arg: usize) -> SysResult {
        self.require_api()?;
        let target_vm = self.target_vm()?;
        let request = read_val::<UffdioWriteprotect>(arg)?;
        if request.mode & !(UFFDIO_WRITEPROTECT_MODE_WP | UFFDIO_WRITEPROTECT_MODE_DONTWAKE) != 0 {
            return Err(SysError::EINVAL);
        }
        let (start, end) = Self::validate_range(request.range)?;
        let enable = request.mode & UFFDIO_WRITEPROTECT_MODE_WP != 0;
        // Serialize the PTE mutation and the software interval with fault
        // matching.  A fault can therefore observe only the state before or
        // after this transaction, never a mixed PTE/metadata state.
        let mut space = target_vm.lock();
        let registrations = self.registrations.lock();
        if !Self::registrations_cover(&registrations, start, end, UFFDIO_REGISTER_MODE_WP) {
            return Err(SysError::EINVAL);
        }
        let mut writeprotected = self.writeprotected.lock();
        if enable {
            Self::add_interval(&mut writeprotected, start, end);
            if let Err(error) = space.userfault_writeprotect(VirtAddr(start), end - start, true) {
                Self::remove_interval(&mut writeprotected, start, end);
                return Err(error);
            }
        } else {
            space.userfault_writeprotect(VirtAddr(start), end - start, false)?;
            Self::remove_interval(&mut writeprotected, start, end);
        }
        drop(writeprotected);
        drop(registrations);
        drop(space);
        if !enable && request.mode & UFFDIO_WRITEPROTECT_MODE_DONTWAKE == 0 {
            self.finish_range(start, end, false);
        }
        Ok(0)
    }
}

impl Drop for UserfaultFd {
    fn drop(&mut self) {
        self.abort_all();
    }
}

#[async_trait]
impl File for UserfaultFd {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        !self.events.lock().is_empty()
    }

    fn writable(&self) -> bool {
        false
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        if buf.len() < 32 {
            return Err(SysError::EINVAL);
        }
        loop {
            let dequeued = {
                let mut events = self.events.lock();
                if events.is_empty() {
                    None
                } else {
                    let count = (buf.len() / 32).min(events.len());
                    for chunk in buf[..count * 32].chunks_exact_mut(32) {
                        chunk.copy_from_slice(
                            &events.pop_front().expect("userfault event vanished"),
                        );
                    }
                    Some(count * 32)
                }
            };
            if let Some(bytes) = dequeued {
                return Ok(bytes);
            }
            if self.closed.load(Ordering::Acquire) {
                return Ok(0);
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            if current_task().is_some_and(|task| task.exit_requested()) {
                return Err(SysError::EINTR);
            }
            let waker = crate::utils::async_utils::get_waker().await;
            self.event_waiters.register(&waker);
            if !self.events.lock().is_empty() || self.closed.load(Ordering::Acquire) {
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
        }
    }

    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> SysResult {
        match cmd {
            UFFDIO_API => {
                let mut request = read_val::<UffdioApi>(arg)?;
                if request.api != UFFD_API || request.features & !SUPPORTED_FEATURES != 0 {
                    return Err(SysError::EINVAL);
                }
                request.features = SUPPORTED_FEATURES;
                request.ioctls = API_IOCTLS;
                write_val(arg, request)?;
                self.api_ready.store(true, Ordering::Release);
                Ok(0)
            }
            UFFDIO_REGISTER => self.register(arg),
            UFFDIO_UNREGISTER => self.unregister(arg),
            UFFDIO_WAKE => self.wake_range(arg),
            UFFDIO_COPY => self.copy(arg),
            UFFDIO_ZEROPAGE => self.zeropage(arg),
            UFFDIO_WRITEPROTECT => self.writeprotect(arg),
            _ => Err(SysError::ENOTTY),
        }
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        let mut ready = PollEvents::empty();
        if events.contains(PollEvents::IN) && self.readable() {
            ready.insert(PollEvents::IN);
        }
        if self.closed.load(Ordering::Acquire) {
            ready.insert(PollEvents::HUP);
        }
        ready
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &Waker) -> PollEvents {
        if events.contains(PollEvents::IN) {
            self.event_waiters.register(waker);
        }
        self.base_poll(events).await
    }
}

pub fn sys_userfaultfd(flags: usize) -> SysResult {
    let allowed = O_CLOEXEC_RAW | O_NONBLOCK_RAW | UFFD_USER_MODE_ONLY;
    if flags & !allowed != 0 {
        return Err(SysError::EINVAL);
    }
    let owner = current_task().ok_or(SysError::ESRCH)?.clone();
    let mut open_flags = OpenFlags::O_RDWR;
    if flags & O_NONBLOCK_RAW != 0 {
        open_flags.insert(OpenFlags::O_NONBLOCK);
    }
    let fd_flags = if flags & O_CLOEXEC_RAW != 0 {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    put_file(UserfaultFd::new(&owner, open_flags), fd_flags)
}

/// Intercept a hardware user fault before the ordinary VMA filler runs.
/// `None` means no userfaultfd registration owns this fault.  `Some` means an
/// event was queued and this future waited until userspace resolved, woke, or
/// aborted it.
pub async fn handle_userfault(
    task: &Arc<TaskBlock>,
    address: VirtAddr,
    access: MemAccessKind,
) -> Option<Result<(), ()>> {
    let page = address.floor().start_addr().0;
    let (present, missing) = task.with_vm_space(|space| {
        (
            space.translate_vpn(address.floor()).is_some(),
            space.userfault_page_missing(address.floor()),
        )
    });
    let queued = {
        let mut instances = USERFAULT_INSTANCES.lock();
        instances.retain(|entry| entry.strong_count() != 0);
        instances
            .iter()
            .filter_map(Weak::upgrade)
            .find_map(|instance| {
                if instance.owner_pid != task.pid()
                    || !instance.targets(task)
                    || !instance.api_ready.load(Ordering::Acquire)
                {
                    return None;
                }
                instance
                    .try_queue_fault(address.0, access, present, missing)
                    .map(|pending| (instance, pending))
            })
    }?;
    let (instance, pending) = queued;
    // COPY/ZEROPAGE may have won between the first PTE snapshot and queue
    // publication.  Recheck a missing fault after publication; if a resolver
    // already populated it, consume this just-published pending event instead
    // of sleeping forever behind a resolution that already happened.
    if missing && task.with_vm_space(|space| !space.userfault_page_missing(address.floor())) {
        instance.finish_range(page, page + PAGE_SIZE, false);
    }
    // Do not let the sleeping fault itself keep the file description alive.
    // Once the last userspace fd is closed, Drop can now abort and wake this
    // pending object exactly as Linux closes the userfault context.
    drop(instance);
    loop {
        match pending.state.load(Ordering::Acquire) {
            1 => return Some(Ok(())),
            2 => return Some(Err(())),
            _ => {}
        }
        if task.exit_requested() {
            return Some(Err(()));
        }
        let waker = crate::utils::async_utils::get_waker().await;
        pending.waiters.register(&waker);
        if pending.state.load(Ordering::Acquire) != 0 {
            continue;
        }
        crate::utils::async_utils::suspend_now().await;
    }
}

pub(crate) fn userfaultfd_process_exit(pid: usize) {
    let instances: Vec<Arc<UserfaultFd>> = {
        let mut registry = USERFAULT_INSTANCES.lock();
        registry.retain(|entry| entry.strong_count() != 0);
        registry
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|instance| instance.owner_pid == pid)
            .collect()
    };
    for instance in instances {
        instance.abort_all();
    }
}

/// exec replaces the mm but may intentionally retain a non-CLOEXEC
/// userfaultfd.  Drop only registrations and events belonging to the old mm;
/// keep the negotiated file context reusable by the new image.
pub(crate) fn userfaultfd_exec(pid: usize) {
    let instances: Vec<Arc<UserfaultFd>> = {
        let mut registry = USERFAULT_INSTANCES.lock();
        registry.retain(|entry| entry.strong_count() != 0);
        registry
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|instance| instance.owner_pid == pid)
            .collect()
    };
    for instance in instances {
        instance.reset_address_space();
    }
}

/// Remove registrations invalidated by munmap/MAP_FIXED and release any
/// faulting threads that were waiting inside the retired interval.  They will
/// retry, observe the missing VMA, and receive the ordinary SIGSEGV outcome.
pub(crate) fn userfaultfd_unmap(pid: usize, start: usize, end: usize) {
    let instances: Vec<Arc<UserfaultFd>> = {
        let mut registry = USERFAULT_INSTANCES.lock();
        registry.retain(|entry| entry.strong_count() != 0);
        registry
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|instance| instance.owner_pid == pid)
            .collect()
    };
    for instance in instances {
        let mut registrations = instance.registrations.lock();
        let old = core::mem::take(&mut *registrations);
        for registration in old {
            if registration.end <= start || end <= registration.start {
                registrations.push(registration);
                continue;
            }
            if registration.start < start {
                registrations.push(Registration {
                    end: start,
                    ..registration
                });
            }
            if end < registration.end {
                registrations.push(Registration {
                    start: end,
                    ..registration
                });
            }
        }
        drop(registrations);
        UserfaultFd::remove_interval(&mut instance.writeprotected.lock(), start, end);
        instance.discard_events_range(start, end);
        instance.finish_range(start, end, false);
    }
}
