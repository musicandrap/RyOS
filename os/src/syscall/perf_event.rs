//! Software-counting and sampling `perf_event_open(2)` support.
//!
//! RyOS' QEMU targets do not expose a guest PMU, so hardware counting and
//! hardware-triggered sampling are rejected instead of returning fabricated counts.
//! Software task clocks use real scheduler accounting and publish standard
//! counting reads plus mmap sample/lost records.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use async_trait::async_trait;

use crate::{
    fs::{
        tmpfs::{dentry::TmpDentry, inode::TmpInode},
        vfs::{
            dentry::global_find_dentry, file::PollEvents, inode::InodeMode, Dentry, DentryState,
            File, FileShared, Inode,
        },
        OpenFlags,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::uaccess::read_val,
    task::{
        current_task,
        fs::{FdFlags, FdInfo},
        manager::TASK_MANAGER,
        task::TaskBlock,
    },
    timer::get_current_time_ns,
};

use super::{
    uaccess::{fd_downcast, reader_slice, write_val},
    SysError, SysResult,
};

const PERF_TYPE_SOFTWARE: u32 = 1;
const PERF_COUNT_SW_CPU_CLOCK: u64 = 0;
const PERF_COUNT_SW_TASK_CLOCK: u64 = 1;
const PERF_COUNT_SW_PAGE_FAULTS: u64 = 2;
const PERF_COUNT_SW_CONTEXT_SWITCHES: u64 = 3;
const PERF_COUNT_SW_CPU_MIGRATIONS: u64 = 4;
const PERF_COUNT_SW_PAGE_FAULTS_MIN: u64 = 5;
const PERF_COUNT_SW_PAGE_FAULTS_MAJ: u64 = 6;
const PERF_COUNT_SW_BPF_OUTPUT: u64 = 10;

const PERF_SAMPLE_TID: u64 = 1 << 1;
const PERF_SAMPLE_TIME: u64 = 1 << 2;
const PERF_SAMPLE_ID: u64 = 1 << 6;
const PERF_SAMPLE_CPU: u64 = 1 << 7;
const PERF_SAMPLE_PERIOD: u64 = 1 << 8;
const PERF_SAMPLE_STREAM_ID: u64 = 1 << 9;
const PERF_SAMPLE_RAW: u64 = 1 << 10;
const PERF_SAMPLE_IDENTIFIER: u64 = 1 << 16;
const PERF_RECORD_LOST: u32 = 2;
const PERF_RECORD_SAMPLE: u32 = 9;
const PERF_MMAP_DATA_HEAD: usize = 1024;
const PERF_MMAP_DATA_TAIL: usize = 1032;
const PERF_MMAP_DATA_OFFSET: usize = 1040;
const PERF_MMAP_DATA_SIZE: usize = 1048;

const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1;
const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
const PERF_FORMAT_ID: u64 = 1 << 2;
const PERF_FORMAT_GROUP: u64 = 1 << 3;
const PERF_FORMAT_LOST: u64 = 1 << 4;

const PERF_FLAG_FD_NO_GROUP: usize = 1;
const PERF_FLAG_FD_OUTPUT: usize = 1 << 1;
const PERF_FLAG_PID_CGROUP: usize = 1 << 2;
const PERF_FLAG_FD_CLOEXEC: usize = 1 << 3;

const PERF_EVENT_IOC_ENABLE: usize = 0x2400;
const PERF_EVENT_IOC_DISABLE: usize = 0x2401;
const PERF_EVENT_IOC_REFRESH: usize = 0x2402;
const PERF_EVENT_IOC_RESET: usize = 0x2403;
const PERF_EVENT_IOC_PERIOD: usize = 0x4008_2404;
const PERF_EVENT_IOC_SET_OUTPUT: usize = 0x2405;
const PERF_EVENT_IOC_ID: usize = 0x8008_2407;
const PERF_EVENT_IOC_PAUSE_OUTPUT: usize = 0x4004_2409;

static NEXT_EVENT_ID: AtomicU64 = AtomicU64::new(1);
static PERF_EXEC_EVENTS: SpinNoIrqLock<Vec<Weak<PerfEventFile>>> = SpinNoIrqLock::new(Vec::new());

#[derive(Clone, Copy)]
enum SoftwareCounter {
    CpuClock,
    TaskClock,
    PageFaults,
    ContextSwitches,
    CpuMigrations,
    MinorFaults,
    MajorFaults,
    BpfOutput,
}

#[derive(Clone, Copy)]
struct CounterState {
    enabled: bool,
    enabled_at: u64,
    running_at: u64,
    value_at: u64,
    accumulated: u64,
    time_enabled: u64,
    time_running: u64,
}

pub struct PerfEventFile {
    inner: FileShared,
    inode: Arc<TmpInode>,
    kind: SoftwareCounter,
    target: Arc<TaskBlock>,
    system_wide: bool,
    cpu: Option<usize>,
    exclude_user: bool,
    exclude_kernel: bool,
    read_format: u64,
    id: u64,
    state: SpinNoIrqLock<CounterState>,
    members: SpinNoIrqLock<alloc::vec::Vec<Weak<PerfEventFile>>>,
    leader: SpinNoIrqLock<Option<Weak<PerfEventFile>>>,
    inherit: bool,
    sample_type: u64,
    sample_period: AtomicU64,
    sample_last: AtomicU64,
    sample_refresh: AtomicU64,
    sample_paused: AtomicBool,
    mmap_len: AtomicUsize,
    lost_samples: AtomicU64,
    sample_waiter: crate::net::waker::WakerCell,
    sample_epoch: AtomicUsize,
}

impl PerfEventFile {
    /// Stable identifier stored by `BPF_MAP_TYPE_PERF_EVENT_ARRAY`.
    pub(crate) fn bpf_id(&self) -> u32 {
        self.id.min(u32::MAX as u64) as u32
    }

    pub(crate) fn bpf_output_cpu(&self) -> Option<usize> {
        matches!(self.kind, SoftwareCounter::BpfOutput)
            .then_some(self.cpu)
            .flatten()
    }

    /// Publish one `bpf_perf_event_output()` payload into the existing perf
    /// mmap ring.  The event must have requested `PERF_SAMPLE_RAW`; otherwise
    /// returning EOPNOTSUPP is preferable to fabricating a differently shaped
    /// record that userspace would misparse.
    pub(crate) fn emit_bpf_sample(&self, payload: &[u8]) -> Result<(), SysError> {
        if !matches!(self.kind, SoftwareCounter::BpfOutput)
            || self.sample_type & PERF_SAMPLE_RAW == 0
        {
            return Err(SysError::EOPNOTSUPP);
        }
        if !self.state.lock().enabled || self.sample_paused.load(Ordering::Acquire) {
            return Err(SysError::EBUSY);
        }
        let body = 4usize
            .checked_add(payload.len())
            .ok_or(SysError::EOVERFLOW)?;
        let padded_body = body
            .checked_add(7)
            .map(|size| size & !7)
            .ok_or(SysError::EOVERFLOW)?;
        let total = 8usize.checked_add(padded_body).ok_or(SysError::EOVERFLOW)?;
        if total > u16::MAX as usize {
            return Err(SysError::E2BIG);
        }
        let mut record = Vec::new();
        record
            .try_reserve_exact(total)
            .map_err(|_| SysError::ENOMEM)?;
        record.extend_from_slice(&PERF_RECORD_SAMPLE.to_ne_bytes());
        record.extend_from_slice(&0u16.to_ne_bytes());
        record.extend_from_slice(&(total as u16).to_ne_bytes());
        record.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
        record.extend_from_slice(payload);
        record.resize(total, 0);
        self.ring_write(&record)
    }

    fn inode_read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), SysError> {
        let got = self
            .inode
            .clone()
            .cache_read_at(offset, bytes)
            .map_err(|_| SysError::EIO)?;
        (got == bytes.len()).then_some(()).ok_or(SysError::EIO)
    }

    fn inode_write(&self, offset: usize, bytes: &[u8]) -> Result<(), SysError> {
        let put = self
            .inode
            .clone()
            .cache_write_at(offset, bytes)
            .map_err(|_| SysError::EIO)?;
        (put == bytes.len()).then_some(()).ok_or(SysError::ENOMEM)
    }

    fn read_meta_u64(&self, offset: usize) -> Result<u64, SysError> {
        let mut bytes = [0u8; 8];
        self.inode_read(offset, &mut bytes)?;
        Ok(u64::from_ne_bytes(bytes))
    }

    fn write_meta_u64(&self, offset: usize, value: u64) -> Result<(), SysError> {
        self.inode_write(offset, &value.to_ne_bytes())
    }

    fn descendant_time(task: &Arc<TaskBlock>) -> (Duration, Duration) {
        let children: Vec<_> = task.children().values().cloned().collect();
        children
            .into_iter()
            .fold((Duration::ZERO, Duration::ZERO), |acc, child| {
                let own = child.process_time_pair();
                let reaped = child.with_time_recorder(|recorder| recorder.child_time_pair());
                let nested = Self::descendant_time(&child);
                (
                    acc.0 + own.0 + reaped.0 + nested.0,
                    acc.1 + own.1 + reaped.1 + nested.1,
                )
            })
    }

    fn select_task_counter(kind: SoftwareCounter, counters: (u64, u64, u64, u64)) -> u64 {
        match kind {
            SoftwareCounter::ContextSwitches => counters.0,
            SoftwareCounter::CpuMigrations => counters.1,
            SoftwareCounter::PageFaults => counters.2,
            SoftwareCounter::MinorFaults => counters.2.saturating_sub(counters.3),
            SoftwareCounter::MajorFaults => counters.3,
            _ => 0,
        }
    }

    fn descendant_counter(task: &Arc<TaskBlock>, kind: SoftwareCounter) -> u64 {
        let children: Vec<_> = task.children().values().cloned().collect();
        children.into_iter().fold(0u64, |total, child| {
            total
                .saturating_add(Self::select_task_counter(
                    kind,
                    child.process_perf_counters(),
                ))
                .saturating_add(Self::descendant_counter(&child, kind))
        })
    }

    fn raw_value(&self) -> u64 {
        match (self.kind, self.system_wide) {
            (SoftwareCounter::BpfOutput, _) => 0,
            (SoftwareCounter::CpuClock, true) | (SoftwareCounter::TaskClock, true) => {
                get_current_time_ns() as u64
            }
            (SoftwareCounter::CpuClock, false) | (SoftwareCounter::TaskClock, false) => {
                let (mut user, mut kernel) = self.target.process_time_pair();
                if self.inherit {
                    let reaped = self
                        .target
                        .with_time_recorder(|recorder| recorder.child_time_pair());
                    let descendants = Self::descendant_time(&self.target);
                    user += reaped.0 + descendants.0;
                    kernel += reaped.1 + descendants.1;
                }
                let selected = match (self.exclude_user, self.exclude_kernel) {
                    (false, false) => user.saturating_add(kernel),
                    (true, false) => kernel,
                    (false, true) => user,
                    (true, true) => Duration::ZERO,
                };
                duration_ns(selected)
            }
            (kind, false) => {
                let own = Self::select_task_counter(kind, self.target.process_perf_counters());
                if self.inherit {
                    own.saturating_add(Self::descendant_counter(&self.target, kind))
                } else {
                    own
                }
            }
            (_, true) => 0,
        }
    }

    fn snapshot(&self) -> (u64, u64, u64) {
        let now = get_current_time_ns() as u64;
        let raw = self.raw_value();
        let state = self.state.lock();
        if state.enabled {
            (
                state
                    .accumulated
                    .saturating_add(raw.saturating_sub(state.value_at)),
                state
                    .time_enabled
                    .saturating_add(now.saturating_sub(state.enabled_at)),
                state
                    .time_running
                    .saturating_add(now.saturating_sub(state.running_at)),
            )
        } else {
            (state.accumulated, state.time_enabled, state.time_running)
        }
    }

    fn enable(&self) {
        let now = get_current_time_ns() as u64;
        let raw = self.raw_value();
        let mut state = self.state.lock();
        if !state.enabled {
            state.enabled = true;
            state.enabled_at = now;
            state.running_at = now;
            state.value_at = raw;
            self.sample_last.store(state.accumulated, Ordering::Release);
        }
    }

    fn disable(&self) {
        let now = get_current_time_ns() as u64;
        let raw = self.raw_value();
        let mut state = self.state.lock();
        if state.enabled {
            state.accumulated = state
                .accumulated
                .saturating_add(raw.saturating_sub(state.value_at));
            state.time_enabled = state
                .time_enabled
                .saturating_add(now.saturating_sub(state.enabled_at));
            state.time_running = state
                .time_running
                .saturating_add(now.saturating_sub(state.running_at));
            state.enabled = false;
        }
    }

    fn reset(&self) {
        let now = get_current_time_ns() as u64;
        let raw = self.raw_value();
        let mut state = self.state.lock();
        state.accumulated = 0;
        state.time_enabled = 0;
        state.time_running = 0;
        state.enabled_at = now;
        state.running_at = now;
        state.value_at = raw;
        self.sample_last.store(0, Ordering::Release);
    }

    fn encode_read(&self, output: &mut [u8]) -> Result<usize, SysError> {
        let (value, enabled, running) = self.snapshot();
        let mut words = alloc::vec::Vec::new();
        if self.read_format & PERF_FORMAT_GROUP != 0 {
            if self
                .leader
                .lock()
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some()
            {
                return Err(SysError::EINVAL);
            }
            let members: alloc::vec::Vec<_> = self
                .members
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .collect();
            words.push(1 + members.len() as u64);
            if self.read_format & PERF_FORMAT_TOTAL_TIME_ENABLED != 0 {
                words.push(enabled);
            }
            if self.read_format & PERF_FORMAT_TOTAL_TIME_RUNNING != 0 {
                words.push(running);
            }
            let mut append = |event: &PerfEventFile| {
                words.push(event.snapshot().0);
                if self.read_format & PERF_FORMAT_ID != 0 {
                    words.push(event.id);
                }
                if self.read_format & PERF_FORMAT_LOST != 0 {
                    words.push(event.lost_samples.load(Ordering::Acquire));
                }
            };
            append(self);
            for member in members {
                append(&member);
            }
        } else {
            words.push(value);
            if self.read_format & PERF_FORMAT_TOTAL_TIME_ENABLED != 0 {
                words.push(enabled);
            }
            if self.read_format & PERF_FORMAT_TOTAL_TIME_RUNNING != 0 {
                words.push(running);
            }
            if self.read_format & PERF_FORMAT_ID != 0 {
                words.push(self.id);
            }
            if self.read_format & PERF_FORMAT_LOST != 0 {
                words.push(self.lost_samples.load(Ordering::Acquire));
            }
        }
        let bytes = words.len() * core::mem::size_of::<u64>();
        if output.len() < bytes {
            return Err(SysError::EINVAL);
        }
        for (index, word) in words.iter().enumerate() {
            output[index * 8..index * 8 + 8].copy_from_slice(&word.to_ne_bytes());
        }
        Ok(bytes)
    }

    fn sample_record(&self, value: u64) -> Vec<u8> {
        let mut words = Vec::new();
        // PERF_SAMPLE_IDENTIFIER is deliberately the first sample field in
        // the Linux ABI, independent of the ordering of the older fields.
        if self.sample_type & PERF_SAMPLE_IDENTIFIER != 0 {
            words.push(self.id);
        }
        if self.sample_type & PERF_SAMPLE_TID != 0 {
            words.push(((self.target.tid() as u64) << 32) | self.target.pid() as u64);
        }
        if self.sample_type & PERF_SAMPLE_TIME != 0 {
            words.push(get_current_time_ns() as u64);
        }
        if self.sample_type & PERF_SAMPLE_ID != 0 {
            words.push(self.id);
        }
        if self.sample_type & PERF_SAMPLE_STREAM_ID != 0 {
            words.push(self.id);
        }
        if self.sample_type & PERF_SAMPLE_CPU != 0 {
            words.push(self.target.processor_id() as u64);
        }
        if self.sample_type & PERF_SAMPLE_PERIOD != 0 {
            words.push(self.sample_period.load(Ordering::Acquire));
        }
        let size = 8 + words.len() * 8;
        let mut record = Vec::with_capacity(size);
        record.extend_from_slice(&PERF_RECORD_SAMPLE.to_ne_bytes());
        record.extend_from_slice(&0u16.to_ne_bytes());
        record.extend_from_slice(&(size as u16).to_ne_bytes());
        for word in words {
            record.extend_from_slice(&word.to_ne_bytes());
        }
        let _ = value;
        record
    }

    fn lost_record(&self, lost: u64) -> [u8; 24] {
        let mut record = [0u8; 24];
        record[0..4].copy_from_slice(&PERF_RECORD_LOST.to_ne_bytes());
        record[6..8].copy_from_slice(&24u16.to_ne_bytes());
        record[8..16].copy_from_slice(&self.id.to_ne_bytes());
        record[16..24].copy_from_slice(&lost.to_ne_bytes());
        record
    }

    fn ring_write(&self, record: &[u8]) -> Result<(), SysError> {
        let len = self.mmap_len.load(Ordering::Acquire);
        if len < crate::config::PAGE_SIZE * 2 {
            return Err(SysError::ENXIO);
        }
        let data_offset = self.read_meta_u64(PERF_MMAP_DATA_OFFSET)? as usize;
        let data_size = self.read_meta_u64(PERF_MMAP_DATA_SIZE)? as usize;
        let head = self.read_meta_u64(PERF_MMAP_DATA_HEAD)?;
        let tail = self.read_meta_u64(PERF_MMAP_DATA_TAIL)?;
        if data_offset != crate::config::PAGE_SIZE
            || data_size != len - crate::config::PAGE_SIZE
            || !data_size.is_power_of_two()
        {
            return Err(SysError::EINVAL);
        }
        if head.wrapping_sub(tail) > data_size as u64
            || record.len() > data_size.saturating_sub(head.wrapping_sub(tail) as usize)
        {
            self.lost_samples.fetch_add(1, Ordering::Relaxed);
            return Err(SysError::ENOSPC);
        }
        let position = head as usize & (data_size - 1);
        let first = core::cmp::min(record.len(), data_size - position);
        self.inode_write(data_offset + position, &record[..first])?;
        if first != record.len() {
            self.inode_write(data_offset, &record[first..])?;
        }
        core::sync::atomic::fence(Ordering::Release);
        self.write_meta_u64(PERF_MMAP_DATA_HEAD, head.wrapping_add(record.len() as u64))?;
        self.sample_epoch.fetch_add(1, Ordering::Release);
        self.sample_waiter.wake();
        Ok(())
    }

    fn emit_sample(&self) {
        let lost = self.lost_samples.swap(0, Ordering::AcqRel);
        if lost != 0 && self.ring_write(&self.lost_record(lost)).is_err() {
            self.lost_samples.fetch_add(lost, Ordering::Relaxed);
            return;
        }
        let value = self.snapshot().0;
        let _ = self.ring_write(&self.sample_record(value));
    }

    pub fn validate_mmap(&self, offset: usize, len: usize, shared: bool) -> Result<(), SysError> {
        if !shared
            || offset != 0
            || len < crate::config::PAGE_SIZE * 2
            || !(len - crate::config::PAGE_SIZE).is_power_of_two()
        {
            return Err(SysError::EINVAL);
        }
        let existing = self.mmap_len.load(Ordering::Acquire);
        if existing != 0 && existing != len {
            return Err(SysError::EBUSY);
        }
        let last = len.checked_sub(1).ok_or(SysError::EOVERFLOW)?;
        self.inode_write(last, &[0])?;
        self.write_meta_u64(PERF_MMAP_DATA_OFFSET, crate::config::PAGE_SIZE as u64)?;
        self.write_meta_u64(PERF_MMAP_DATA_SIZE, (len - crate::config::PAGE_SIZE) as u64)?;
        self.mmap_len.store(len, Ordering::Release);
        Ok(())
    }
}

#[async_trait]
impl File for PerfEventFile {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }
    fn readable(&self) -> bool {
        true
    }
    fn writable(&self) -> bool {
        // The fd does not accept write(2), but its metadata page must be
        // MAP_SHARED|PROT_WRITE so userspace can advance data_tail.
        true
    }
    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        self.encode_read(buf)
    }
    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    async fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SysError> {
        self.inode
            .clone()
            .cache_read_at(offset, buf)
            .map_err(|_| SysError::EIO)
    }
    async fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, SysError> {
        self.inode
            .clone()
            .cache_write_at(offset, buf)
            .map_err(|_| SysError::EIO)
    }
    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        let mut ready = PollEvents::empty();
        if events.contains(PollEvents::IN) {
            if let (Ok(head), Ok(tail)) = (
                self.read_meta_u64(PERF_MMAP_DATA_HEAD),
                self.read_meta_u64(PERF_MMAP_DATA_TAIL),
            ) {
                if head != tail {
                    ready.insert(PollEvents::IN);
                }
            }
        }
        ready
    }
    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        self.sample_waiter.register(waker);
        self.base_poll(events).await
    }
    fn readiness_epoch(&self) -> usize {
        self.sample_epoch.load(Ordering::Acquire)
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> SysResult {
        let group = arg & 1 != 0;
        let apply_group = |operation: fn(&PerfEventFile)| {
            operation(self);
            if group {
                let members: alloc::vec::Vec<_> = self
                    .members
                    .lock()
                    .iter()
                    .filter_map(Weak::upgrade)
                    .collect();
                for member in members {
                    operation(&member);
                }
            }
        };
        match cmd {
            PERF_EVENT_IOC_ENABLE => {
                apply_group(PerfEventFile::enable);
                Ok(0)
            }
            PERF_EVENT_IOC_DISABLE => {
                apply_group(PerfEventFile::disable);
                Ok(0)
            }
            PERF_EVENT_IOC_RESET => {
                apply_group(PerfEventFile::reset);
                Ok(0)
            }
            PERF_EVENT_IOC_ID => {
                write_val(arg, self.id)?;
                Ok(0)
            }
            // Counting events do not have an output/sampling ring.  Setting no
            // output is valid; redirecting to a sampling event is unsupported.
            PERF_EVENT_IOC_SET_OUTPUT if arg as isize == -1 => Ok(0),
            PERF_EVENT_IOC_SET_OUTPUT => Err(SysError::EOPNOTSUPP),
            PERF_EVENT_IOC_PAUSE_OUTPUT if matches!(self.kind, SoftwareCounter::BpfOutput) => {
                self.sample_paused.store(arg != 0, Ordering::Release);
                Ok(0)
            }
            PERF_EVENT_IOC_PAUSE_OUTPUT if self.sample_period.load(Ordering::Acquire) != 0 => {
                self.sample_paused.store(arg != 0, Ordering::Release);
                Ok(0)
            }
            PERF_EVENT_IOC_REFRESH
                if self.sample_period.load(Ordering::Acquire) != 0 && arg != 0 =>
            {
                self.sample_refresh.store(arg as u64, Ordering::Release);
                self.enable();
                Ok(0)
            }
            PERF_EVENT_IOC_PERIOD if self.sample_period.load(Ordering::Acquire) != 0 => {
                let period = read_val::<u64>(arg)?;
                if period == 0 {
                    return Err(SysError::EINVAL);
                }
                self.sample_period.store(period, Ordering::Release);
                Ok(0)
            }
            PERF_EVENT_IOC_PAUSE_OUTPUT | PERF_EVENT_IOC_REFRESH | PERF_EVENT_IOC_PERIOD => {
                Err(SysError::EINVAL)
            }
            _ => Err(SysError::ENOTTY),
        }
    }
}

fn spawn_sampler(event: &Arc<PerfEventFile>) {
    let weak = Arc::downgrade(event);
    crate::task::schedule::spawn_kernel_task(async move {
        loop {
            let Some(event) = weak.upgrade() else {
                break;
            };
            let period = event.sample_period.load(Ordering::Acquire);
            let enabled = event.state.lock().enabled;
            let mapped = event.mmap_len.load(Ordering::Acquire) != 0;
            let paused = event.sample_paused.load(Ordering::Acquire);
            drop(event);
            let nap = if period == 0 || !enabled || !mapped || paused {
                Duration::from_millis(10)
            } else {
                Duration::from_nanos(period.clamp(100_000, 10_000_000))
            };
            crate::timer::timed_task::ksleep(nap).await;

            let Some(event) = weak.upgrade() else {
                break;
            };
            if event.sample_period.load(Ordering::Acquire) == 0
                || !event.state.lock().enabled
                || event.sample_paused.load(Ordering::Acquire)
                || event.mmap_len.load(Ordering::Acquire) == 0
            {
                continue;
            }
            let current = event.snapshot().0;
            let previous = event.sample_last.load(Ordering::Acquire);
            let period = event.sample_period.load(Ordering::Acquire);
            if current.saturating_sub(previous) < period {
                continue;
            }
            event.sample_last.store(current, Ordering::Release);
            event.emit_sample();
            let refresh = event.sample_refresh.load(Ordering::Acquire);
            if refresh != u64::MAX
                && refresh != 0
                && event.sample_refresh.fetch_sub(1, Ordering::AcqRel) == 1
            {
                event.disable();
            }
        }
    });
}

fn duration_ns(value: Duration) -> u64 {
    value
        .as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(value.subsec_nanos() as u64)
}

fn read_u32(raw: &[u8], offset: usize) -> Result<u32, SysError> {
    raw.get(offset..offset + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_ne_bytes)
        .ok_or(SysError::E2BIG)
}

fn read_u64(raw: &[u8], offset: usize) -> Result<u64, SysError> {
    raw.get(offset..offset + 8)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_ne_bytes)
        .ok_or(SysError::E2BIG)
}

fn install(file: Arc<dyn File>, flags: FdFlags) -> SysResult {
    let task = current_task().unwrap().clone();
    let mut pending = Some(FdInfo::new(file, flags));
    let result = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
    drop(pending);
    result.map(|fd| fd as isize)
}

/// Enable all disabled `enable_on_exec` events attached to this exact task.
/// The registry stores Weak references and removes an entry after its one-shot
/// transition, so descriptor closure and PID reuse cannot resurrect an event.
pub(crate) fn notify_exec(task: &Arc<TaskBlock>) {
    let mut ready = Vec::new();
    {
        let mut registry = PERF_EXEC_EVENTS.lock();
        registry.retain(|weak| match weak.upgrade() {
            Some(event) if Arc::ptr_eq(&event.target, task) => {
                ready.push(event);
                false
            }
            Some(_) => true,
            None => false,
        });
    }
    for event in ready {
        event.enable();
    }
}

pub fn sys_perf_event_open(
    attr_ptr: usize,
    pid: isize,
    cpu: i32,
    group_fd: isize,
    flags: usize,
) -> SysResult {
    const ALLOWED_FLAGS: usize =
        PERF_FLAG_FD_NO_GROUP | PERF_FLAG_FD_OUTPUT | PERF_FLAG_PID_CGROUP | PERF_FLAG_FD_CLOEXEC;
    if attr_ptr == 0 || flags & !ALLOWED_FLAGS != 0 || flags & PERF_FLAG_PID_CGROUP != 0 {
        return Err(SysError::EINVAL);
    }
    if cpu < -1 || pid == -1 && cpu == -1 {
        return Err(SysError::EINVAL);
    }
    if cpu >= crate::mm::nr_cpus() as i32 {
        return Err(SysError::EINVAL);
    }
    if flags & PERF_FLAG_FD_OUTPUT != 0 && group_fd < 0 {
        return Err(SysError::EINVAL);
    }
    if flags & PERF_FLAG_FD_OUTPUT != 0 {
        // SET_OUTPUT needs a shared sampling-output lifetime; do not silently
        // redirect into a counting fd or fabricate records.
        return Err(SysError::EOPNOTSUPP);
    }
    let group_leader = if group_fd >= 0 && flags & PERF_FLAG_FD_NO_GROUP == 0 {
        Some(fd_downcast::<PerfEventFile>(group_fd as usize)?)
    } else {
        None
    };

    let header = reader_slice::<u8>(attr_ptr, 8)?;
    let declared_size = u32::from_ne_bytes(header.to_ref()[4..8].try_into().unwrap()) as usize;
    if declared_size < 64 || declared_size > 4096 {
        return Err(SysError::E2BIG);
    }
    let attr = reader_slice::<u8>(attr_ptr, declared_size)?;
    let raw = attr.to_ref();
    let event_type = read_u32(raw, 0)?;
    let config = read_u64(raw, 8)?;
    let sample_period = read_u64(raw, 16)?;
    let sample_type = read_u64(raw, 24)?;
    let read_format = read_u64(raw, 32)?;
    let attr_flags = read_u64(raw, 40)?;
    let wakeup_events = read_u32(raw, 48)?;
    #[cfg(feature = "field_trace")]
    crate::println!(
        "[PERF_OPEN TRACE] type={} config={} pid={} cpu={} group={} open_flags={:#x} attr_flags={:#x} sample_period={} sample_type={:#x} read_format={:#x}",
        event_type,
        config,
        pid,
        cpu,
        group_fd,
        flags,
        attr_flags,
        sample_period,
        sample_type,
        read_format,
    );
    if wakeup_events > 1 || raw[52..].iter().any(|byte| *byte != 0) {
        return Err(SysError::E2BIG);
    }
    if event_type != PERF_TYPE_SOFTWARE {
        return Err(SysError::EOPNOTSUPP);
    }
    const SUPPORTED_SAMPLE_TYPE: u64 = PERF_SAMPLE_TID
        | PERF_SAMPLE_TIME
        | PERF_SAMPLE_ID
        | PERF_SAMPLE_CPU
        | PERF_SAMPLE_PERIOD
        | PERF_SAMPLE_STREAM_ID
        | PERF_SAMPLE_RAW
        | PERF_SAMPLE_IDENTIFIER;
    if sample_type & !SUPPORTED_SAMPLE_TYPE != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    let kind = match config {
        PERF_COUNT_SW_CPU_CLOCK => SoftwareCounter::CpuClock,
        PERF_COUNT_SW_TASK_CLOCK => SoftwareCounter::TaskClock,
        PERF_COUNT_SW_PAGE_FAULTS => SoftwareCounter::PageFaults,
        PERF_COUNT_SW_CONTEXT_SWITCHES => SoftwareCounter::ContextSwitches,
        PERF_COUNT_SW_CPU_MIGRATIONS => SoftwareCounter::CpuMigrations,
        PERF_COUNT_SW_PAGE_FAULTS_MIN => SoftwareCounter::MinorFaults,
        PERF_COUNT_SW_PAGE_FAULTS_MAJ => SoftwareCounter::MajorFaults,
        PERF_COUNT_SW_BPF_OUTPUT => SoftwareCounter::BpfOutput,
        _ => return Err(SysError::EOPNOTSUPP),
    };
    match kind {
        SoftwareCounter::BpfOutput => {
            // libbpf/BCC create PERF_COUNT_SW_BPF_OUTPUT events with
            // sample_period=1. It is an ABI marker here, not a timer source;
            // records are driven exclusively by bpf_perf_event_output().
            if pid != -1 || cpu < 0 || sample_type != PERF_SAMPLE_RAW || sample_period != 1 {
                return Err(SysError::EINVAL);
            }
        }
        _ => {
            if pid == -1 || cpu != -1 {
                // Ordinary clocks use per-task accounting and cannot claim
                // system-wide or per-CPU counts.
                return Err(SysError::EOPNOTSUPP);
            }
            // `perf stat` asks for PERF_SAMPLE_IDENTIFIER even for pure
            // counting events so it can correlate group members.  No sample
            // records are emitted when sample_period is zero, therefore this
            // bit is metadata only and is safe to accept.
            let counting_sample_type = sample_type & !PERF_SAMPLE_IDENTIFIER;
            if sample_period == 0 && counting_sample_type != 0 || sample_type & PERF_SAMPLE_RAW != 0
            {
                return Err(SysError::EOPNOTSUPP);
            }
        }
    }
    const ALLOWED_READ_FORMAT: u64 = PERF_FORMAT_TOTAL_TIME_ENABLED
        | PERF_FORMAT_TOTAL_TIME_RUNNING
        | PERF_FORMAT_ID
        | PERF_FORMAT_GROUP
        | PERF_FORMAT_LOST;
    if read_format & !ALLOWED_READ_FORMAT != 0 {
        return Err(SysError::EINVAL);
    }
    // Counting-mode flags we can preserve exactly.  Pinned/exclusive hardware
    // scheduling still has no backend, while enable-on-exec is implemented by
    // the one-shot weak registry above.
    const DISABLED: u64 = 1;
    const INHERIT: u64 = 1 << 1;
    const EXCLUDE_USER: u64 = 1 << 4;
    const EXCLUDE_KERNEL: u64 = 1 << 5;
    const EXCLUDE_HV: u64 = 1 << 6;
    const ENABLE_ON_EXEC: u64 = 1 << 12;
    const EXCLUDE_GUEST: u64 = 1 << 20;
    const SUPPORTED_ATTR_FLAGS: u64 = DISABLED
        | INHERIT
        | EXCLUDE_USER
        | EXCLUDE_KERNEL
        | EXCLUDE_HV
        | ENABLE_ON_EXEC
        | EXCLUDE_GUEST;
    if attr_flags & !SUPPORTED_ATTR_FLAGS != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    let system_wide = pid == -1;
    if system_wide && attr_flags & (EXCLUDE_USER | EXCLUDE_KERNEL) != 0 {
        return Err(SysError::EOPNOTSUPP);
    }
    let caller = current_task().ok_or(SysError::ESRCH)?.clone();
    let target = match pid {
        0 | -1 => caller.clone(),
        pid if pid > 0 => TASK_MANAGER
            .get_task(
                caller
                    .resolve_namespace_pid(pid as usize)
                    .ok_or(SysError::ESRCH)?,
            )
            .ok_or(SysError::ESRCH)?,
        _ => return Err(SysError::EINVAL),
    };
    let privileged = caller.euid() == 0
        || caller.has_capability(crate::task::cap::CapSet::Perfmon)
        || caller.has_capability(crate::task::cap::CapSet::SysAdmin);
    if (system_wide && !privileged)
        || (!system_wide && target.euid() != caller.euid() && !privileged)
    {
        return Err(SysError::EACCES);
    }
    if let Some(leader) = group_leader.as_ref() {
        if leader.system_wide != system_wide
            || leader.target.tid() != target.tid()
            || leader.sample_period.load(Ordering::Acquire) != sample_period
                && leader.sample_period.load(Ordering::Acquire) != 0
                && sample_period != 0
        {
            return Err(SysError::EINVAL);
        }
    }
    let now = get_current_time_ns() as u64;
    let tmp = global_find_dentry("/tmp")?;
    let super_block = tmp
        .inode()
        .and_then(|inode| inode.inode_inner().super_block.clone())
        .ok_or(SysError::EOPNOTSUPP)?;
    let inode = TmpInode::new(super_block, InodeMode::FILE);
    let dentry = TmpDentry::new("perf_event", None);
    dentry.set_inode(inode.clone());
    dentry.set_state(DentryState::NEGATIVE);
    inode
        .clone()
        .cache_write_at(crate::config::PAGE_SIZE - 1, &[0])
        .map_err(|_| SysError::ENOMEM)?;
    let enable_on_exec = attr_flags & ENABLE_ON_EXEC != 0;
    let disabled = attr_flags & DISABLED != 0;
    let event = Arc::new(PerfEventFile {
        inner: FileShared {
            dentry,
            offset: core::sync::atomic::AtomicUsize::new(0),
            flags: SpinNoIrqLock::new(OpenFlags::empty()),
        },
        inode,
        kind,
        target,
        system_wide,
        cpu: system_wide.then_some(cpu as usize),
        exclude_user: attr_flags & EXCLUDE_USER != 0,
        exclude_kernel: attr_flags & EXCLUDE_KERNEL != 0,
        read_format,
        id: NEXT_EVENT_ID.fetch_add(1, Ordering::Relaxed),
        state: SpinNoIrqLock::new(CounterState {
            enabled: !disabled,
            enabled_at: now,
            running_at: now,
            value_at: 0,
            accumulated: 0,
            time_enabled: 0,
            time_running: 0,
        }),
        members: SpinNoIrqLock::new(alloc::vec::Vec::new()),
        leader: SpinNoIrqLock::new(None),
        inherit: attr_flags & INHERIT != 0,
        sample_type,
        sample_period: AtomicU64::new(if matches!(kind, SoftwareCounter::BpfOutput) {
            0
        } else {
            sample_period
        }),
        sample_last: AtomicU64::new(0),
        sample_refresh: AtomicU64::new(u64::MAX),
        sample_paused: AtomicBool::new(false),
        mmap_len: AtomicUsize::new(0),
        lost_samples: AtomicU64::new(0),
        sample_waiter: crate::net::waker::WakerCell::new(),
        sample_epoch: AtomicUsize::new(0),
    });
    // Establish the raw baseline after the object owns its target and policy.
    event.state.lock().value_at = event.raw_value();
    if enable_on_exec && disabled {
        PERF_EXEC_EVENTS.lock().push(Arc::downgrade(&event));
    }
    event.inode_write(0, &0u32.to_ne_bytes())?;
    event.inode_write(4, &0u32.to_ne_bytes())?;
    event.inode_write(72, &80u16.to_ne_bytes())?;
    if let Some(leader) = group_leader {
        *event.leader.lock() = Some(Arc::downgrade(&leader));
        leader.members.lock().push(Arc::downgrade(&event));
    }
    if sample_period != 0 {
        spawn_sampler(&event);
    }
    let fd_flags = if flags & PERF_FLAG_FD_CLOEXEC != 0 {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    install(event, fd_flags)
}
