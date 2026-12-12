//! Common eBPF facilities used by socket filters and userspace BPF tooling.
//!
//! Maps, verified socket-filter programs, BTF objects, pinned object names,
//! helpers, IDs/information, test-run, socket attachment and mmap-able array
//! maps share the same reference-counted lifetime model.  Program types whose
//! execution hooks do not exist in this kernel (notably cgroup and tracepoint)
//! are rejected instead of being reported as attached without an execution
//! path.

use core::{
    cmp::min,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use async_trait::async_trait;

use crate::{
    fs::{
        tmpfs::{
            dentry::TmpDentry,
            inode::{EmptyFile, TmpInode, TmpSysInode},
        },
        vfs::{
            dentry::global_find_dentry,
            file::{File, FileShared, PollEvents},
            inode::InodeMode,
            Dentry, DentryState, Inode,
        },
        OpenFlags,
    },
    processor::processor::current_processor,
    sync::mutex::SpinNoIrqLock,
    task::{
        current_task,
        fs::{FdFlags, FdInfo},
    },
    timer::get_current_time_ns,
};

use super::{
    perf_event::PerfEventFile,
    uaccess::{fd_file, read_val, reader_slice, try_kernel_bytes, write_val, writer_slice},
    SysError, SysResult,
};

const MAX_BPF_MAP_BYTES: usize = 64 * 1024 * 1024;
const MAX_BPF_KEY_SIZE: usize = 4 * 1024;
const MAX_BPF_VALUE_SIZE: usize = 64 * 1024;
const MAX_BPF_INSNS: usize = 65_536;

const BPF_F_NO_PREALLOC: u32 = 1;
const BPF_F_NO_COMMON_LRU: u32 = 1 << 1;
const BPF_F_NUMA_NODE: u32 = 1 << 2;
const BPF_F_RDONLY: u32 = 1 << 3;
const BPF_F_WRONLY: u32 = 1 << 4;
const BPF_F_ZERO_SEED: u32 = 1 << 6;
const BPF_F_RDONLY_PROG: u32 = 1 << 7;
const BPF_F_WRONLY_PROG: u32 = 1 << 8;
const BPF_F_MMAPABLE: u32 = 1 << 10;

const BPF_ANY: u64 = 0;
const BPF_NOEXIST: u64 = 1;
const BPF_EXIST: u64 = 2;
const BPF_F_LOCK: u64 = 4;

const BPF_MAP_TYPE_HASH: u32 = 1;
const BPF_MAP_TYPE_ARRAY: u32 = 2;
const BPF_MAP_TYPE_PROG_ARRAY: u32 = 3;
const BPF_MAP_TYPE_PERF_EVENT_ARRAY: u32 = 4;
const BPF_MAP_TYPE_PERCPU_HASH: u32 = 5;
const BPF_MAP_TYPE_PERCPU_ARRAY: u32 = 6;
const BPF_MAP_TYPE_LRU_HASH: u32 = 9;

const BPF_PROG_TYPE_SOCKET_FILTER: u32 = 1;

static NEXT_BPF_MAP_ID: AtomicUsize = AtomicUsize::new(1);
static NEXT_BPF_PROG_ID: AtomicUsize = AtomicUsize::new(1);
static NEXT_BPF_BTF_ID: AtomicUsize = AtomicUsize::new(1);
static BPF_MAPS: SpinNoIrqLock<BTreeMap<u32, Weak<BpfMap>>> = SpinNoIrqLock::new(BTreeMap::new());
static BPF_PROGRAMS: SpinNoIrqLock<BTreeMap<u32, Weak<BpfProgram>>> =
    SpinNoIrqLock::new(BTreeMap::new());
static BPF_BTFS: SpinNoIrqLock<BTreeMap<u32, Weak<BpfBtf>>> = SpinNoIrqLock::new(BTreeMap::new());
static BPF_PINS: SpinNoIrqLock<BTreeMap<String, PinnedBpfObject>> =
    SpinNoIrqLock::new(BTreeMap::new());
static BPF_GRAPH_LOCK: SpinNoIrqLock<()> = SpinNoIrqLock::new(());

#[derive(Clone)]
enum PinnedBpfObject {
    Map(Arc<BpfMap>),
    Program(Arc<BpfProgram>),
    Btf(Arc<BpfBtf>),
}

impl PinnedBpfObject {
    fn as_file(&self) -> Arc<dyn File> {
        match self {
            Self::Map(object) => object.clone(),
            Self::Program(object) => object.clone(),
            Self::Btf(object) => object.clone(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfMapCreateAttr {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
    inner_map_fd: u32,
    numa_node: u32,
    map_name: [u8; 16],
    map_ifindex: u32,
    btf_fd: u32,
    btf_key_type_id: u32,
    btf_value_type_id: u32,
    btf_vmlinux_value_type_id: u32,
    map_extra: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfMapElemAttr {
    map_fd: u32,
    _pad: u32,
    key: u64,
    value: u64,
    flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfProgLoadAttr {
    prog_type: u32,
    insn_count: u32,
    instructions: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buffer: u64,
    kernel_version: u32,
    prog_flags: u32,
    prog_name: [u8; 16],
    prog_ifindex: u32,
    expected_attach_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfIdAttr {
    id: u32,
    next_id: u32,
    open_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfInfoAttr {
    bpf_fd: u32,
    info_len: u32,
    info: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfObjectAttr {
    pathname: u64,
    bpf_fd: u32,
    file_flags: u32,
    path_fd: i32,
    _padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfBtfLoadAttr {
    btf: u64,
    log_buf: u64,
    btf_size: u32,
    log_size: u32,
    log_level: u32,
    btf_flags: u32,
    btf_token_fd: i32,
    _padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfTestRunAttr {
    prog_fd: u32,
    retval: u32,
    data_size_in: u32,
    data_size_out: u32,
    data_in: u64,
    data_out: u64,
    repeat: u32,
    duration: u32,
    ctx_size_in: u32,
    ctx_size_out: u32,
    ctx_in: u64,
    ctx_out: u64,
    flags: u32,
    cpu: u32,
    batch_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfBatchAttr {
    in_batch: u64,
    out_batch: u64,
    keys: u64,
    values: u64,
    count: u32,
    map_fd: u32,
    elem_flags: u64,
    flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BpfInsn {
    code: u8,
    registers: u8,
    offset: i16,
    immediate: i32,
}

impl BpfInsn {
    fn dst(self) -> usize {
        (self.registers & 0x0f) as usize
    }

    fn src(self) -> usize {
        (self.registers >> 4) as usize
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BpfMapKind {
    Hash,
    Array,
    ProgramArray,
    PerfEventArray,
    PerCpuHash,
    PerCpuArray,
    LruHash,
}

impl BpfMapKind {
    fn linux_type(self) -> u32 {
        match self {
            Self::Hash => BPF_MAP_TYPE_HASH,
            Self::Array => BPF_MAP_TYPE_ARRAY,
            Self::ProgramArray => BPF_MAP_TYPE_PROG_ARRAY,
            Self::PerfEventArray => BPF_MAP_TYPE_PERF_EVENT_ARRAY,
            Self::PerCpuHash => BPF_MAP_TYPE_PERCPU_HASH,
            Self::PerCpuArray => BPF_MAP_TYPE_PERCPU_ARRAY,
            Self::LruHash => BPF_MAP_TYPE_LRU_HASH,
        }
    }

    fn is_array(self) -> bool {
        matches!(
            self,
            Self::Array | Self::PerCpuArray | Self::ProgramArray | Self::PerfEventArray
        )
    }

    fn is_per_cpu(self) -> bool {
        matches!(self, Self::PerCpuHash | Self::PerCpuArray)
    }
}

enum BpfMapStorage {
    Hash(BTreeMap<Vec<u8>, Vec<u8>>),
    LruHash {
        values: BTreeMap<Vec<u8>, Vec<u8>>,
        oldest_first: VecDeque<Vec<u8>>,
    },
    Array,
    ProgramArray(Vec<Option<Arc<BpfProgram>>>),
    PerfEventArray(Vec<Option<Arc<PerfEventFile>>>),
}

pub struct BpfBtf {
    inner: FileShared,
    id: u32,
    bytes: Vec<u8>,
}

impl BpfBtf {
    fn load(attr: BpfBtfLoadAttr) -> Result<Arc<Self>, SysError> {
        if attr.btf == 0
            || attr.btf_size < 24
            || attr.btf_size as usize > MAX_BPF_MAP_BYTES
            || attr.btf_flags != 0
            || attr.btf_token_fd != 0
            || attr._padding != 0
            || attr.log_level > 7
            || attr.log_level != 0 && (attr.log_buf == 0 || attr.log_size == 0)
        {
            return Err(SysError::EINVAL);
        }
        let bytes = reader_slice::<u8>(attr.btf as usize, attr.btf_size as usize)?
            .to_ref()
            .to_vec();
        let u16_at = |offset: usize| {
            bytes
                .get(offset..offset + 2)
                .and_then(|value| value.try_into().ok())
                .map(u16::from_ne_bytes)
                .ok_or(SysError::EINVAL)
        };
        let u32_at = |offset: usize| {
            bytes
                .get(offset..offset + 4)
                .and_then(|value| value.try_into().ok())
                .map(u32::from_ne_bytes)
                .ok_or(SysError::EINVAL)
        };
        if u16_at(0)? != 0xeb9f || bytes[2] != 1 || bytes[3] != 0 {
            return Err(SysError::EINVAL);
        }
        let header_len = u32_at(4)? as usize;
        let type_offset = u32_at(8)? as usize;
        let type_len = u32_at(12)? as usize;
        let string_offset = u32_at(16)? as usize;
        let string_len = u32_at(20)? as usize;
        if header_len < 24 || header_len > bytes.len() {
            return Err(SysError::EINVAL);
        }
        let type_start = header_len
            .checked_add(type_offset)
            .ok_or(SysError::EINVAL)?;
        let type_end = type_start.checked_add(type_len).ok_or(SysError::EINVAL)?;
        let string_start = header_len
            .checked_add(string_offset)
            .ok_or(SysError::EINVAL)?;
        let string_end = string_start
            .checked_add(string_len)
            .ok_or(SysError::EINVAL)?;
        if type_end > bytes.len()
            || string_end > bytes.len()
            || type_end > string_start
            || string_len == 0
            || bytes[string_start] != 0
        {
            return Err(SysError::EINVAL);
        }
        let id = allocate_id(&NEXT_BPF_BTF_ID)?;
        let object = Arc::new(Self {
            inner: bpf_program_file_named("bpf-btf"),
            id,
            bytes,
        });
        BPF_BTFS.lock().insert(id, Arc::downgrade(&object));
        Ok(object)
    }
}

impl Drop for BpfBtf {
    fn drop(&mut self) {
        BPF_BTFS.lock().remove(&self.id);
    }
}

#[async_trait]
impl File for BpfBtf {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        false
    }

    fn writable(&self) -> bool {
        false
    }

    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    fn dentry(&self) -> Option<Arc<dyn Dentry>> {
        None
    }
}

pub struct BpfMap {
    inner: FileShared,
    inode: Arc<TmpInode>,
    id: u32,
    kind: BpfMapKind,
    key_size: usize,
    value_size: usize,
    value_stride: usize,
    nr_cpus: usize,
    max_entries: usize,
    flags: u32,
    btf: Option<Arc<BpfBtf>>,
    btf_key_type_id: u32,
    btf_value_type_id: u32,
    name: [u8; 16],
    frozen: AtomicBool,
    /// Conservative write-mapping lifetime guard.  The VM layer currently has
    /// no unmap callback into File, so once a writable BPF mmap was admitted we
    /// must refuse freeze rather than claim immutability while an old VMA can
    /// still mutate the backing directly.
    writable_mmap_seen: AtomicBool,
    storage: SpinNoIrqLock<BpfMapStorage>,
}

fn allocate_id(counter: &AtomicUsize) -> Result<u32, SysError> {
    let id = counter.fetch_add(1, Ordering::Relaxed);
    u32::try_from(id)
        .ok()
        .filter(|id| *id != 0)
        .ok_or(SysError::ENOSPC)
}

fn valid_object_name(name: &[u8; 16]) -> bool {
    if name[15] != 0 {
        return false;
    }
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    name[..end]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn validate_license(pointer: u64) -> Result<(), SysError> {
    if pointer == 0 {
        return Err(SysError::EFAULT);
    }
    let pointer = usize::try_from(pointer).map_err(|_| SysError::EFAULT)?;
    for offset in 0..128usize {
        let address = pointer.checked_add(offset).ok_or(SysError::EFAULT)?;
        if reader_slice::<u8>(address, 1)?.to_ref()[0] == 0 {
            return Ok(());
        }
    }
    Err(SysError::EINVAL)
}

fn bpf_tmp_file(name: &str) -> Result<(FileShared, Arc<TmpInode>), SysError> {
    let tmp = global_find_dentry("/tmp")?;
    let super_block = tmp
        .inode()
        .and_then(|inode| inode.inode_inner().super_block.clone())
        .ok_or(SysError::EOPNOTSUPP)?;
    let inode = TmpInode::new(super_block, InodeMode::FILE);
    let dentry = TmpDentry::new(name, None);
    dentry.set_inode(inode.clone());
    dentry.set_state(DentryState::NEGATIVE);
    Ok((
        FileShared {
            dentry,
            offset: AtomicUsize::new(0),
            flags: SpinNoIrqLock::new(OpenFlags::O_RDWR),
        },
        inode,
    ))
}

fn bpf_program_file_named(name: &str) -> FileShared {
    let dentry = TmpDentry::new(name, None);
    dentry.set_inode(TmpSysInode::new(InodeMode::FILE, Arc::new(EmptyFile {})));
    FileShared {
        dentry,
        offset: AtomicUsize::new(0),
        flags: SpinNoIrqLock::new(OpenFlags::O_RDWR),
    }
}

fn bpf_program_file() -> FileShared {
    bpf_program_file_named("bpf-prog")
}

fn checked_map_bytes(value_size: usize, entries: usize) -> Result<usize, SysError> {
    value_size
        .checked_mul(entries)
        .filter(|bytes| *bytes <= MAX_BPF_MAP_BYTES)
        .ok_or(SysError::ENOMEM)
}

impl BpfMap {
    fn new(attr: BpfMapCreateAttr) -> Result<Arc<Self>, SysError> {
        if attr.key_size == 0
            || attr.value_size == 0
            || attr.max_entries == 0
            || attr.key_size as usize > MAX_BPF_KEY_SIZE
            || attr.value_size as usize > MAX_BPF_VALUE_SIZE
            || !valid_object_name(&attr.map_name)
            || attr.inner_map_fd != 0
            || attr.numa_node != 0
            || attr.map_ifindex != 0
            || attr.btf_vmlinux_value_type_id != 0
            || attr.map_extra != 0
        {
            return Err(SysError::EINVAL);
        }
        if attr.map_flags & BPF_F_NUMA_NODE != 0 {
            return Err(SysError::EOPNOTSUPP);
        }
        let btf = if attr.btf_fd == 0 {
            if attr.btf_key_type_id != 0 || attr.btf_value_type_id != 0 {
                return Err(SysError::EINVAL);
            }
            None
        } else {
            if attr.btf_key_type_id == 0 || attr.btf_value_type_id == 0 {
                return Err(SysError::EINVAL);
            }
            Some(btf_from_fd(attr.btf_fd)?)
        };
        let kind = match attr.map_type {
            BPF_MAP_TYPE_HASH => BpfMapKind::Hash,
            BPF_MAP_TYPE_ARRAY => BpfMapKind::Array,
            BPF_MAP_TYPE_PROG_ARRAY => BpfMapKind::ProgramArray,
            BPF_MAP_TYPE_PERF_EVENT_ARRAY => BpfMapKind::PerfEventArray,
            BPF_MAP_TYPE_PERCPU_HASH => BpfMapKind::PerCpuHash,
            BPF_MAP_TYPE_PERCPU_ARRAY => BpfMapKind::PerCpuArray,
            BPF_MAP_TYPE_LRU_HASH => BpfMapKind::LruHash,
            _ => return Err(SysError::EOPNOTSUPP),
        };
        if attr.map_flags & BPF_F_NO_COMMON_LRU != 0 {
            // RyOS currently has one global LRU list, not per-CPU LRU shards.
            return if kind == BpfMapKind::LruHash {
                Err(SysError::EOPNOTSUPP)
            } else {
                Err(SysError::EINVAL)
            };
        }
        let allowed_flags = BPF_F_RDONLY
            | BPF_F_WRONLY
            | BPF_F_RDONLY_PROG
            | BPF_F_WRONLY_PROG
            | match kind {
                BpfMapKind::Hash | BpfMapKind::PerCpuHash | BpfMapKind::LruHash => {
                    BPF_F_NO_PREALLOC | BPF_F_ZERO_SEED
                }
                BpfMapKind::Array => BPF_F_MMAPABLE,
                _ => 0,
            };
        if attr.map_flags & !allowed_flags != 0
            || attr.map_flags & BPF_F_RDONLY != 0 && attr.map_flags & BPF_F_WRONLY != 0
            || attr.map_flags & BPF_F_RDONLY_PROG != 0 && attr.map_flags & BPF_F_WRONLY_PROG != 0
        {
            return Err(SysError::EINVAL);
        }
        let key_size = attr.key_size as usize;
        let value_size = attr.value_size as usize;
        let max_entries = attr.max_entries as usize;
        if kind.is_array() && key_size != 4 {
            return Err(SysError::EINVAL);
        }
        if matches!(kind, BpfMapKind::ProgramArray | BpfMapKind::PerfEventArray) && value_size != 4
        {
            return Err(SysError::EINVAL);
        }
        let nr_cpus = crate::mm::nr_cpus().max(1).min(hal::board::MAX_PROCESSORS);
        let value_stride = if kind.is_per_cpu() {
            value_size
                .checked_add(7)
                .map(|v| v & !7)
                .ok_or(SysError::ENOMEM)?
        } else {
            value_size
        };
        let user_value_bytes = value_stride
            .checked_mul(if kind.is_per_cpu() { nr_cpus } else { 1 })
            .ok_or(SysError::ENOMEM)?;
        let array_bytes = if matches!(kind, BpfMapKind::Array | BpfMapKind::PerCpuArray) {
            checked_map_bytes(user_value_bytes, max_entries)?
        } else {
            // Hash maps are capped by their maximum possible populated size;
            // descriptor arrays reserve only one Arc-sized slot per entry.
            checked_map_bytes(
                if matches!(kind, BpfMapKind::ProgramArray | BpfMapKind::PerfEventArray) {
                    core::mem::size_of::<usize>()
                } else {
                    key_size
                        .checked_add(user_value_bytes)
                        .ok_or(SysError::ENOMEM)?
                },
                max_entries,
            )?;
            0
        };
        let (inner, inode) = bpf_tmp_file("bpf-map")?;
        if array_bytes != 0 {
            inode
                .clone()
                .cache_write_at(array_bytes - 1, &[0])
                .map_err(|_| SysError::ENOMEM)?;
        }
        let storage = match kind {
            BpfMapKind::Hash | BpfMapKind::PerCpuHash => BpfMapStorage::Hash(BTreeMap::new()),
            BpfMapKind::LruHash => BpfMapStorage::LruHash {
                values: BTreeMap::new(),
                oldest_first: VecDeque::new(),
            },
            BpfMapKind::Array | BpfMapKind::PerCpuArray => BpfMapStorage::Array,
            BpfMapKind::ProgramArray => BpfMapStorage::ProgramArray(vec![None; max_entries]),
            BpfMapKind::PerfEventArray => BpfMapStorage::PerfEventArray(vec![None; max_entries]),
        };
        let id = allocate_id(&NEXT_BPF_MAP_ID)?;
        let map = Arc::new(Self {
            inner,
            inode,
            id,
            kind,
            key_size,
            value_size,
            value_stride,
            nr_cpus,
            max_entries,
            flags: attr.map_flags,
            btf,
            btf_key_type_id: attr.btf_key_type_id,
            btf_value_type_id: attr.btf_value_type_id,
            name: attr.map_name,
            frozen: AtomicBool::new(false),
            writable_mmap_seen: AtomicBool::new(false),
            storage: SpinNoIrqLock::new(storage),
        });
        BPF_MAPS.lock().insert(id, Arc::downgrade(&map));
        Ok(map)
    }

    fn user_value_len(&self) -> usize {
        self.value_stride
            * if self.kind.is_per_cpu() {
                self.nr_cpus
            } else {
                1
            }
    }

    fn array_index(&self, key: &[u8]) -> Result<usize, SysError> {
        let raw: [u8; 4] = key.try_into().map_err(|_| SysError::EINVAL)?;
        let index = u32::from_ne_bytes(raw) as usize;
        (index < self.max_entries)
            .then_some(index)
            .ok_or(SysError::ENOENT)
    }

    fn array_offset(&self, index: usize) -> Result<usize, SysError> {
        index
            .checked_mul(self.user_value_len())
            .ok_or(SysError::EOVERFLOW)
    }

    fn inode_read_exact(&self, offset: usize, output: &mut [u8]) -> Result<(), SysError> {
        let got = self
            .inode
            .clone()
            .cache_read_at(offset, output)
            .map_err(|_| SysError::EIO)?;
        (got == output.len()).then_some(()).ok_or(SysError::EIO)
    }

    fn inode_write_exact(&self, offset: usize, input: &[u8]) -> Result<(), SysError> {
        let put = self
            .inode
            .clone()
            .cache_write_at(offset, input)
            .map_err(|_| SysError::EIO)?;
        (put == input.len()).then_some(()).ok_or(SysError::EIO)
    }

    fn read_user_key(&self, pointer: u64) -> Result<Vec<u8>, SysError> {
        if pointer == 0 {
            return Err(SysError::EFAULT);
        }
        Ok(reader_slice::<u8>(pointer as usize, self.key_size)?
            .to_ref()
            .to_vec())
    }

    fn read_user_value(&self, pointer: u64) -> Result<Vec<u8>, SysError> {
        if pointer == 0 {
            return Err(SysError::EFAULT);
        }
        Ok(reader_slice::<u8>(pointer as usize, self.user_value_len())?
            .to_ref()
            .to_vec())
    }

    fn write_user_value(&self, pointer: u64, value: &[u8]) -> Result<(), SysError> {
        if pointer == 0 {
            return Err(SysError::EFAULT);
        }
        writer_slice::<u8>(pointer as usize, value.len())?
            .to_mut()
            .copy_from_slice(value);
        Ok(())
    }

    fn ensure_lookup_allowed(&self, from_program: bool) -> Result<(), SysError> {
        let forbidden = if from_program {
            BPF_F_WRONLY_PROG
        } else {
            BPF_F_WRONLY
        };
        (self.flags & forbidden == 0)
            .then_some(())
            .ok_or(SysError::EPERM)
    }

    fn ensure_update_allowed(&self, from_program: bool) -> Result<(), SysError> {
        let forbidden = if from_program {
            BPF_F_RDONLY_PROG
        } else {
            BPF_F_RDONLY
        };
        if self.frozen.load(Ordering::Acquire) || self.flags & forbidden != 0 {
            Err(SysError::EPERM)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn ensure_not_frozen_locked(&self) -> Result<(), SysError> {
        (!self.frozen.load(Ordering::Acquire))
            .then_some(())
            .ok_or(SysError::EPERM)
    }

    fn touch_lru(order: &mut VecDeque<Vec<u8>>, key: &[u8]) {
        if let Some(position) = order
            .iter()
            .position(|candidate| candidate.as_slice() == key)
        {
            order.remove(position);
        }
        order.push_back(key.to_vec());
    }

    fn lookup_bytes(
        &self,
        key: &[u8],
        from_program: bool,
        cpu: usize,
    ) -> Result<Vec<u8>, SysError> {
        self.ensure_lookup_allowed(from_program)?;
        match self.kind {
            BpfMapKind::Array | BpfMapKind::PerCpuArray => {
                let index = self.array_index(key)?;
                let mut value = try_kernel_bytes(self.user_value_len())?;
                let _storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                self.inode_read_exact(self.array_offset(index)?, &mut value)?;
                if from_program && self.kind.is_per_cpu() {
                    let cpu = cpu.min(self.nr_cpus - 1);
                    let start = cpu * self.value_stride;
                    value.truncate(start + self.value_size);
                    Ok(value[start..].to_vec())
                } else {
                    Ok(value)
                }
            }
            BpfMapKind::Hash | BpfMapKind::PerCpuHash => {
                let storage = self.storage.lock();
                let BpfMapStorage::Hash(values) = &*storage else {
                    unreachable!()
                };
                let value = values.get(key).ok_or(SysError::ENOENT)?;
                if from_program && self.kind.is_per_cpu() {
                    let cpu = cpu.min(self.nr_cpus - 1);
                    let start = cpu * self.value_stride;
                    Ok(value[start..start + self.value_size].to_vec())
                } else {
                    Ok(value.clone())
                }
            }
            BpfMapKind::LruHash => {
                let mut storage = self.storage.lock();
                let BpfMapStorage::LruHash {
                    values,
                    oldest_first,
                } = &mut *storage
                else {
                    unreachable!()
                };
                let value = values.get(key).cloned().ok_or(SysError::ENOENT)?;
                Self::touch_lru(oldest_first, key);
                Ok(value)
            }
            BpfMapKind::ProgramArray => {
                let index = self.array_index(key)?;
                let storage = self.storage.lock();
                let BpfMapStorage::ProgramArray(programs) = &*storage else {
                    unreachable!()
                };
                let id = programs[index].as_ref().map_or(0, |program| program.id);
                Ok(id.to_ne_bytes().to_vec())
            }
            BpfMapKind::PerfEventArray => {
                let index = self.array_index(key)?;
                let storage = self.storage.lock();
                let BpfMapStorage::PerfEventArray(events) = &*storage else {
                    unreachable!()
                };
                let id = events[index].as_ref().map_or(0, |event| event.bpf_id());
                Ok(id.to_ne_bytes().to_vec())
            }
        }
    }

    fn write_program_value_slice(
        &self,
        key: &[u8],
        cpu: usize,
        offset: usize,
        input: &[u8],
    ) -> Result<(), SysError> {
        self.ensure_update_allowed(true)?;
        let end = offset.checked_add(input.len()).ok_or(SysError::EOVERFLOW)?;
        if end > self.value_size {
            return Err(SysError::EFAULT);
        }
        match self.kind {
            BpfMapKind::Array | BpfMapKind::PerCpuArray => {
                let index = self.array_index(key)?;
                // The otherwise-empty storage lock serializes syscall updates,
                // interpreter stores and atomic RMW against the mmap backing.
                let _storage = self.storage.lock();
                let cpu_offset = if self.kind.is_per_cpu() {
                    cpu.min(self.nr_cpus - 1) * self.value_stride
                } else {
                    0
                };
                self.inode_write_exact(self.array_offset(index)? + cpu_offset + offset, input)
            }
            BpfMapKind::Hash | BpfMapKind::PerCpuHash => {
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::Hash(values) = &mut *storage else {
                    unreachable!()
                };
                let value = values.get_mut(key).ok_or(SysError::ENOENT)?;
                let cpu_offset = if self.kind.is_per_cpu() {
                    cpu.min(self.nr_cpus - 1) * self.value_stride
                } else {
                    0
                };
                value[cpu_offset + offset..cpu_offset + end].copy_from_slice(input);
                Ok(())
            }
            BpfMapKind::LruHash => {
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::LruHash { values, .. } = &mut *storage else {
                    unreachable!()
                };
                let value = values.get_mut(key).ok_or(SysError::ENOENT)?;
                value[offset..end].copy_from_slice(input);
                Ok(())
            }
            BpfMapKind::ProgramArray | BpfMapKind::PerfEventArray => Err(SysError::EOPNOTSUPP),
        }
    }

    fn atomic_program_value(
        &self,
        key: &[u8],
        cpu: usize,
        offset: usize,
        width: usize,
        source: u64,
        compare: u64,
        operation: i32,
    ) -> Result<(u64, u64), SysError> {
        self.ensure_update_allowed(true)?;
        let end = offset.checked_add(width).ok_or(SysError::EOVERFLOW)?;
        if !matches!(width, 4 | 8) || offset % width != 0 || end > self.value_size {
            return Err(SysError::EFAULT);
        }

        let apply = |bytes: &mut [u8]| -> Result<(u64, u64), SysError> {
            let mut raw = [0u8; 8];
            raw[..width].copy_from_slice(bytes);
            let old = u64::from_ne_bytes(raw);
            let mask = if width == 4 {
                u32::MAX as u64
            } else {
                u64::MAX
            };
            let source = source & mask;
            let new = match operation & 0xf0 {
                0x00 => old.wrapping_add(source),
                0x40 => old | source,
                0x50 => old & source,
                0xa0 => old ^ source,
                0xe0 => source,
                0xf0 if old == compare & mask => source,
                0xf0 => old,
                _ => return Err(SysError::EINVAL),
            } & mask;
            bytes.copy_from_slice(&new.to_ne_bytes()[..width]);
            Ok((old, new))
        };

        match self.kind {
            BpfMapKind::Array | BpfMapKind::PerCpuArray => {
                let index = self.array_index(key)?;
                let _storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let cpu_offset = if self.kind.is_per_cpu() {
                    cpu.min(self.nr_cpus - 1) * self.value_stride
                } else {
                    0
                };
                let absolute = self.array_offset(index)? + cpu_offset + offset;
                let mut bytes = [0u8; 8];
                self.inode_read_exact(absolute, &mut bytes[..width])?;
                let result = apply(&mut bytes[..width])?;
                self.inode_write_exact(absolute, &bytes[..width])?;
                Ok(result)
            }
            BpfMapKind::Hash | BpfMapKind::PerCpuHash => {
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::Hash(values) = &mut *storage else {
                    unreachable!()
                };
                let value = values.get_mut(key).ok_or(SysError::ENOENT)?;
                let cpu_offset = if self.kind.is_per_cpu() {
                    cpu.min(self.nr_cpus - 1) * self.value_stride
                } else {
                    0
                };
                apply(&mut value[cpu_offset + offset..cpu_offset + end])
            }
            BpfMapKind::LruHash => {
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::LruHash { values, .. } = &mut *storage else {
                    unreachable!()
                };
                let value = values.get_mut(key).ok_or(SysError::ENOENT)?;
                apply(&mut value[offset..end])
            }
            BpfMapKind::ProgramArray | BpfMapKind::PerfEventArray => Err(SysError::EOPNOTSUPP),
        }
    }

    fn update_bytes(
        &self,
        key: &[u8],
        value: &[u8],
        flags: u64,
        from_program: bool,
        cpu: usize,
    ) -> Result<(), SysError> {
        self.ensure_update_allowed(from_program)?;
        let mode = flags & !BPF_F_LOCK;
        if !matches!(mode, BPF_ANY | BPF_NOEXIST | BPF_EXIST) || flags & BPF_F_LOCK != 0 {
            // Values containing bpf_spin_lock are not supported; accepting
            // BPF_F_LOCK would promise an atomicity contract we cannot keep.
            return Err(SysError::EINVAL);
        }
        match self.kind {
            BpfMapKind::Array | BpfMapKind::PerCpuArray => {
                if mode == BPF_NOEXIST {
                    return Err(SysError::EEXIST);
                }
                let index = self.array_index(key)?;
                let offset = self.array_offset(index)?;
                let _storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                if from_program && self.kind.is_per_cpu() {
                    if value.len() != self.value_size {
                        return Err(SysError::EINVAL);
                    }
                    let cpu = cpu.min(self.nr_cpus - 1);
                    self.inode_write_exact(offset + cpu * self.value_stride, value)
                } else {
                    if value.len() != self.user_value_len() {
                        return Err(SysError::EINVAL);
                    }
                    self.inode_write_exact(offset, value)
                }
            }
            BpfMapKind::Hash | BpfMapKind::PerCpuHash => {
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::Hash(values) = &mut *storage else {
                    unreachable!()
                };
                let exists = values.contains_key(key);
                if mode == BPF_NOEXIST && exists {
                    return Err(SysError::EEXIST);
                }
                if mode == BPF_EXIST && !exists {
                    return Err(SysError::ENOENT);
                }
                if !exists && values.len() >= self.max_entries {
                    return Err(SysError::E2BIG);
                }
                if from_program && self.kind.is_per_cpu() {
                    if value.len() != self.value_size {
                        return Err(SysError::EINVAL);
                    }
                    let cpu = cpu.min(self.nr_cpus - 1);
                    if !exists {
                        values.insert(key.to_vec(), try_kernel_bytes(self.user_value_len())?);
                    }
                    let entry = values
                        .get_mut(key)
                        .expect("BPF per-CPU hash entry disappeared under map lock");
                    let start = cpu * self.value_stride;
                    entry[start..start + self.value_size].copy_from_slice(value);
                } else {
                    if value.len() != self.user_value_len() {
                        return Err(SysError::EINVAL);
                    }
                    values.insert(key.to_vec(), value.to_vec());
                }
                Ok(())
            }
            BpfMapKind::LruHash => {
                if value.len() != self.value_size {
                    return Err(SysError::EINVAL);
                }
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::LruHash {
                    values,
                    oldest_first,
                } = &mut *storage
                else {
                    unreachable!()
                };
                let exists = values.contains_key(key);
                if mode == BPF_NOEXIST && exists {
                    return Err(SysError::EEXIST);
                }
                if mode == BPF_EXIST && !exists {
                    return Err(SysError::ENOENT);
                }
                if !exists && values.len() == self.max_entries {
                    let victim = oldest_first
                        .pop_front()
                        .expect("full BPF LRU map missing eviction candidate");
                    values.remove(&victim);
                }
                values.insert(key.to_vec(), value.to_vec());
                Self::touch_lru(oldest_first, key);
                Ok(())
            }
            BpfMapKind::ProgramArray => {
                if from_program || value.len() != 4 {
                    return Err(SysError::EINVAL);
                }
                if mode == BPF_NOEXIST {
                    // Like ARRAY, every PROG_ARRAY key exists even while its
                    // value slot is empty.
                    return Err(SysError::EEXIST);
                }
                let index = self.array_index(key)?;
                let fd = u32::from_ne_bytes(value.try_into().expect("checked program fd width"));
                let program = fd_file(fd as usize)?
                    .downcast_arc::<BpfProgram>()
                    .map_err(|_| SysError::EBADF)?;
                let _graph = BPF_GRAPH_LOCK.lock();
                if program_references_map(&program, self) {
                    // Prevent a strong map -> program -> map reference cycle.
                    return Err(SysError::EINVAL);
                }
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::ProgramArray(programs) = &mut *storage else {
                    unreachable!()
                };
                programs[index] = Some(program);
                Ok(())
            }
            BpfMapKind::PerfEventArray => {
                if from_program || value.len() != 4 {
                    return Err(SysError::EINVAL);
                }
                if mode == BPF_NOEXIST {
                    return Err(SysError::EEXIST);
                }
                let index = self.array_index(key)?;
                let fd = u32::from_ne_bytes(value.try_into().expect("checked perf fd width"));
                let event = fd_file(fd as usize)?
                    .downcast_arc::<PerfEventFile>()
                    .map_err(|_| SysError::EBADF)?;
                if event.bpf_output_cpu().is_none() {
                    return Err(SysError::EINVAL);
                }
                let mut storage = self.storage.lock();
                self.ensure_not_frozen_locked()?;
                let BpfMapStorage::PerfEventArray(events) = &mut *storage else {
                    unreachable!()
                };
                events[index] = Some(event);
                Ok(())
            }
        }
    }

    fn delete_key(&self, key: &[u8], from_program: bool) -> Result<(), SysError> {
        self.ensure_update_allowed(from_program)?;
        let mut storage = self.storage.lock();
        self.ensure_not_frozen_locked()?;
        match &mut *storage {
            BpfMapStorage::Hash(values) => values.remove(key).map(|_| ()).ok_or(SysError::ENOENT),
            BpfMapStorage::LruHash {
                values,
                oldest_first,
            } => {
                values.remove(key).map(|_| ()).ok_or(SysError::ENOENT)?;
                if let Some(position) = oldest_first
                    .iter()
                    .position(|candidate| candidate.as_slice() == key)
                {
                    oldest_first.remove(position);
                }
                Ok(())
            }
            BpfMapStorage::ProgramArray(programs) => {
                let index = self.array_index(key)?;
                programs[index].take().map(|_| ()).ok_or(SysError::ENOENT)
            }
            BpfMapStorage::PerfEventArray(events) => {
                let index = self.array_index(key)?;
                events[index].take().map(|_| ()).ok_or(SysError::ENOENT)
            }
            BpfMapStorage::Array => Err(SysError::EINVAL),
        }
    }

    fn next_key_bytes(&self, key: Option<&[u8]>) -> Result<Vec<u8>, SysError> {
        self.ensure_lookup_allowed(false)?;
        let storage = self.storage.lock();
        let next = match &*storage {
            BpfMapStorage::Hash(values) => match key {
                None => values.keys().next().cloned(),
                Some(key) if !values.contains_key(key) => values.keys().next().cloned(),
                Some(key) => values
                    .keys()
                    .find(|candidate| candidate.as_slice() > key)
                    .cloned(),
            },
            BpfMapStorage::LruHash { values, .. } => match key {
                None => values.keys().next().cloned(),
                Some(key) if !values.contains_key(key) => values.keys().next().cloned(),
                Some(key) => values
                    .keys()
                    .find(|candidate| candidate.as_slice() > key)
                    .cloned(),
            },
            BpfMapStorage::Array
            | BpfMapStorage::ProgramArray(_)
            | BpfMapStorage::PerfEventArray(_) => {
                let index = match key {
                    None => 0,
                    Some(key) => {
                        let raw: [u8; 4] = key.try_into().map_err(|_| SysError::EINVAL)?;
                        let current = u32::from_ne_bytes(raw) as usize;
                        if current >= self.max_entries {
                            0
                        } else {
                            current + 1
                        }
                    }
                };
                (index < self.max_entries).then(|| (index as u32).to_ne_bytes().to_vec())
            }
        };
        next.ok_or(SysError::ENOENT)
    }

    fn lookup_user(&self, attr: BpfMapElemAttr) -> SysResult {
        let key = self.read_user_key(attr.key)?;
        let value = self.lookup_bytes(&key, false, 0)?;
        self.write_user_value(attr.value, &value)?;
        Ok(0)
    }

    fn update_user(&self, attr: BpfMapElemAttr) -> SysResult {
        let key = self.read_user_key(attr.key)?;
        let value = self.read_user_value(attr.value)?;
        self.update_bytes(&key, &value, attr.flags, false, 0)?;
        Ok(0)
    }

    fn delete_user(&self, attr: BpfMapElemAttr) -> SysResult {
        let key = self.read_user_key(attr.key)?;
        self.delete_key(&key, false)?;
        Ok(0)
    }

    fn next_key_user(&self, attr: BpfMapElemAttr) -> SysResult {
        let key = (attr.key != 0)
            .then(|| self.read_user_key(attr.key))
            .transpose()?;
        let next = self.next_key_bytes(key.as_deref())?;
        if attr.value == 0 {
            return Err(SysError::EFAULT);
        }
        writer_slice::<u8>(attr.value as usize, self.key_size)?
            .to_mut()
            .copy_from_slice(&next);
        Ok(0)
    }

    fn freeze(&self) -> SysResult {
        let _storage = self.storage.lock();
        if self.writable_mmap_seen.load(Ordering::Acquire) {
            return Err(SysError::EBUSY);
        }
        self.frozen
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| 0)
            .map_err(|_| SysError::EBUSY)
    }

    fn program_at(&self, index: usize) -> Option<Arc<BpfProgram>> {
        let storage = self.storage.lock();
        let BpfMapStorage::ProgramArray(programs) = &*storage else {
            return None;
        };
        programs.get(index).and_then(Clone::clone)
    }

    fn programs_snapshot(&self) -> Vec<Arc<BpfProgram>> {
        let storage = self.storage.lock();
        let BpfMapStorage::ProgramArray(programs) = &*storage else {
            return Vec::new();
        };
        programs.iter().filter_map(Clone::clone).collect()
    }

    fn perf_event_at(&self, index: usize) -> Option<Arc<PerfEventFile>> {
        let storage = self.storage.lock();
        let BpfMapStorage::PerfEventArray(events) = &*storage else {
            return None;
        };
        events.get(index).and_then(Clone::clone)
    }

    pub fn validate_mmap(
        &self,
        offset: usize,
        len: usize,
        shared: bool,
        writable: bool,
    ) -> Result<(), SysError> {
        if self.kind != BpfMapKind::Array || self.flags & BPF_F_MMAPABLE == 0 {
            return Err(SysError::ENODEV);
        }
        let bytes = checked_map_bytes(self.value_size, self.max_entries)?;
        let expected = bytes
            .checked_add(crate::config::PAGE_SIZE - 1)
            .map(|value| value & !(crate::config::PAGE_SIZE - 1))
            .ok_or(SysError::EOVERFLOW)?;
        if !shared || offset != 0 || len != expected {
            return Err(SysError::EINVAL);
        }
        if writable {
            let _storage = self.storage.lock();
            if self.frozen.load(Ordering::Acquire) || self.flags & BPF_F_RDONLY != 0 {
                return Err(SysError::EPERM);
            }
            self.writable_mmap_seen.store(true, Ordering::Release);
        }
        Ok(())
    }
}

impl Drop for BpfMap {
    fn drop(&mut self) {
        BPF_MAPS.lock().remove(&self.id);
    }
}

#[async_trait]
impl File for BpfMap {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        self.flags & BPF_F_WRONLY == 0
    }

    fn writable(&self) -> bool {
        self.flags & BPF_F_RDONLY == 0 && !self.frozen.load(Ordering::Acquire)
    }

    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn base_poll(&self, _events: PollEvents) -> PollEvents {
        // Queue/stack and ring-buffer map types are deliberately unsupported;
        // ordinary maps have no readiness stream of their own.
        PollEvents::empty()
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ClassicBpfInsn {
    code: u16,
    jump_true: u8,
    jump_false: u8,
    immediate: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ClassicBpfProgramDescriptor {
    length: u16,
    _padding: [u8; 6],
    instructions: usize,
}

pub(crate) enum SocketFilterProgram {
    Classic(Vec<ClassicBpfInsn>),
    Extended(Arc<BpfProgram>),
}

impl SocketFilterProgram {
    pub(crate) fn load_classic(descriptor_address: usize) -> Result<Arc<Self>, SysError> {
        let descriptor = read_val::<ClassicBpfProgramDescriptor>(descriptor_address)?;
        if descriptor.length == 0 || descriptor.length > 4096 || descriptor.instructions == 0 {
            return Err(SysError::EINVAL);
        }
        let program =
            reader_slice::<ClassicBpfInsn>(descriptor.instructions, descriptor.length as usize)?
                .to_ref()
                .to_vec();
        Self::verify_classic(&program)?;
        Ok(Arc::new(Self::Classic(program)))
    }

    pub(crate) fn from_program_fd(fd: usize) -> Result<Arc<Self>, SysError> {
        let program = fd_file(fd)?
            .downcast_arc::<BpfProgram>()
            .map_err(|_| SysError::EINVAL)?;
        Ok(Arc::new(Self::Extended(program)))
    }

    fn verify_classic(program: &[ClassicBpfInsn]) -> Result<(), SysError> {
        for (pc, insn) in program.iter().copied().enumerate() {
            let remaining = program.len() - pc - 1;
            match insn.code {
                0x00 | 0x01 | 0x80 | 0x81 => {}
                0x60 | 0x61 | 0x02 | 0x03 if insn.immediate < 16 => {}
                0x20 | 0x28 | 0x30 | 0x40 | 0x48 | 0x50 | 0xb1 => {}
                code if code & 0x07 == 0x04 => {
                    let op = code & 0xf0;
                    if !matches!(
                        op,
                        0x00 | 0x10 | 0x20 | 0x30 | 0x40 | 0x50 | 0x60 | 0x70 | 0x80 | 0x90 | 0xa0
                    ) || matches!(op, 0x30 | 0x90) && code & 0x08 == 0 && insn.immediate == 0
                    {
                        return Err(SysError::EINVAL);
                    }
                }
                code if code & 0x07 == 0x05 => {
                    let op = code & 0xf0;
                    if op == 0 {
                        if insn.immediate as usize >= remaining {
                            return Err(SysError::EINVAL);
                        }
                    } else if matches!(op, 0x10 | 0x20 | 0x30 | 0x40) {
                        if insn.jump_true as usize >= remaining
                            || insn.jump_false as usize >= remaining
                        {
                            return Err(SysError::EINVAL);
                        }
                    } else {
                        return Err(SysError::EINVAL);
                    }
                }
                0x06 | 0x16 | 0x07 | 0x87 => {}
                _ => return Err(SysError::EINVAL),
            }
        }
        if !program
            .last()
            .is_some_and(|insn| matches!(insn.code, 0x06 | 0x16))
        {
            return Err(SysError::EINVAL);
        }
        Ok(())
    }

    fn run_classic(program: &[ClassicBpfInsn], packet: &[u8]) -> usize {
        let mut accumulator = 0u32;
        let mut index = 0u32;
        let mut memory = [0u32; 16];
        let mut pc = 0usize;
        while let Some(insn) = program.get(pc).copied() {
            let source = if insn.code & 0x08 != 0 {
                index
            } else {
                insn.immediate
            };
            match insn.code {
                0x00 => accumulator = insn.immediate,
                0x01 => index = insn.immediate,
                0x60 => accumulator = memory[insn.immediate as usize],
                0x61 => index = memory[insn.immediate as usize],
                0x80 => accumulator = packet.len() as u32,
                0x81 => index = packet.len() as u32,
                0x02 => memory[insn.immediate as usize] = accumulator,
                0x03 => memory[insn.immediate as usize] = index,
                0xb1 => {
                    let Some(byte) = packet.get(insn.immediate as usize) else {
                        return 0;
                    };
                    index = ((*byte & 0x0f) as u32) << 2;
                }
                0x20 | 0x28 | 0x30 | 0x40 | 0x48 | 0x50 => {
                    let base = if insn.code & 0xe0 == 0x40 {
                        index as usize
                    } else {
                        0
                    };
                    let Some(offset) = (base as i64).checked_add(insn.immediate as i32 as i64)
                    else {
                        return 0;
                    };
                    accumulator = match socket_filter_load(packet, offset, insn.code as u8 & 0x18) {
                        Some(value) => value as u32,
                        None => return 0,
                    };
                }
                code if code & 0x07 == 0x04 => {
                    accumulator = match code & 0xf0 {
                        0x00 => accumulator.wrapping_add(source),
                        0x10 => accumulator.wrapping_sub(source),
                        0x20 => accumulator.wrapping_mul(source),
                        0x30 if source == 0 => return 0,
                        0x30 => accumulator / source,
                        0x40 => accumulator | source,
                        0x50 => accumulator & source,
                        0x60 => accumulator.wrapping_shl(source & 31),
                        0x70 => accumulator.wrapping_shr(source & 31),
                        0x80 => 0u32.wrapping_sub(accumulator),
                        0x90 if source == 0 => return 0,
                        0x90 => accumulator % source,
                        0xa0 => accumulator ^ source,
                        _ => return 0,
                    };
                }
                code if code & 0x07 == 0x05 => {
                    let offset = match code & 0xf0 {
                        0x00 => insn.immediate as usize,
                        0x10 => {
                            (if accumulator == source {
                                insn.jump_true
                            } else {
                                insn.jump_false
                            }) as usize
                        }
                        0x20 => {
                            (if accumulator > source {
                                insn.jump_true
                            } else {
                                insn.jump_false
                            }) as usize
                        }
                        0x30 => {
                            (if accumulator >= source {
                                insn.jump_true
                            } else {
                                insn.jump_false
                            }) as usize
                        }
                        0x40 => {
                            (if accumulator & source != 0 {
                                insn.jump_true
                            } else {
                                insn.jump_false
                            }) as usize
                        }
                        _ => return 0,
                    };
                    pc += offset;
                }
                0x06 => return (insn.immediate as usize).min(packet.len()),
                0x16 => return (accumulator as usize).min(packet.len()),
                0x07 => index = accumulator,
                0x87 => accumulator = index,
                _ => return 0,
            }
            pc += 1;
        }
        0
    }

    pub(crate) fn run(&self, packet: &[u8]) -> usize {
        match self {
            Self::Classic(program) => Self::run_classic(program, packet),
            Self::Extended(program) => program.run_socket_filter(packet),
        }
    }
}

struct MapBinding {
    instruction: usize,
    map: Arc<BpfMap>,
    value_offset: Option<usize>,
}

pub struct BpfProgram {
    inner: FileShared,
    id: u32,
    prog_type: u32,
    name: [u8; 16],
    instructions: Vec<BpfInsn>,
    map_bindings: Vec<MapBinding>,
    tag: [u8; 8],
    owner_uid: u32,
}

fn program_references_map(program: &BpfProgram, target: &BpfMap) -> bool {
    fn visit(program: &BpfProgram, target: &BpfMap, visited: &mut BTreeSet<u32>) -> bool {
        if !visited.insert(program.id) {
            return false;
        }
        for binding in &program.map_bindings {
            if core::ptr::eq(Arc::as_ptr(&binding.map), target) {
                return true;
            }
            for nested in binding.map.programs_snapshot() {
                if visit(&nested, target, visited) {
                    return true;
                }
            }
        }
        false
    }

    visit(program, target, &mut BTreeSet::new())
}

fn bpf_helper_supported(id: i32) -> bool {
    matches!(id, 1 | 2 | 3 | 5 | 7 | 8 | 12 | 14 | 15 | 16 | 25)
}

fn bpf_program_tag(instructions: &[BpfInsn]) -> [u8; 8] {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for instruction in instructions {
        let bytes = unsafe {
            core::slice::from_raw_parts(
                instruction as *const BpfInsn as *const u8,
                core::mem::size_of::<BpfInsn>(),
            )
        };
        for byte in bytes {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    hash.to_ne_bytes()
}

impl BpfProgram {
    fn load(attr: BpfProgLoadAttr) -> Result<Arc<Self>, SysError> {
        if attr.prog_type != BPF_PROG_TYPE_SOCKET_FILTER {
            return Err(SysError::EOPNOTSUPP);
        }
        if attr.insn_count == 0
            || attr.insn_count as usize > MAX_BPF_INSNS
            || attr.instructions == 0
            || attr.license == 0
            || attr.prog_ifindex != 0
            || attr.expected_attach_type != 0
            || attr.prog_flags & !3 != 0
            || attr.prog_flags == 3
            || attr.log_level > 7
            || attr.log_level != 0 && (attr.log_buffer == 0 || attr.log_size == 0)
            || !valid_object_name(&attr.prog_name)
        {
            return Err(SysError::EINVAL);
        }
        validate_license(attr.license)?;
        let instructions =
            reader_slice::<BpfInsn>(attr.instructions as usize, attr.insn_count as usize)?
                .to_ref()
                .to_vec();
        let mut map_bindings = Vec::new();
        let mut pc = 0usize;
        while pc < instructions.len() {
            let instruction = instructions[pc];
            if instruction.code == 0x18 && matches!(instruction.src(), 1 | 2) {
                if pc + 1 >= instructions.len() || instruction.immediate < 0 {
                    return Err(SysError::EINVAL);
                }
                if instruction.src() == 1 && instructions[pc + 1].immediate != 0 {
                    return Err(SysError::EINVAL);
                }
                let map = fd_file(instruction.immediate as usize)?
                    .downcast_arc::<BpfMap>()
                    .map_err(|_| SysError::EBADF)?;
                let value_offset = if instruction.src() == 2 {
                    if !matches!(map.kind, BpfMapKind::Array | BpfMapKind::PerCpuArray) {
                        return Err(SysError::EINVAL);
                    }
                    let offset = instructions[pc + 1].immediate;
                    if offset < 0 || offset as usize >= map.value_size {
                        return Err(SysError::EINVAL);
                    }
                    Some(offset as usize)
                } else {
                    None
                };
                map_bindings.push(MapBinding {
                    instruction: pc,
                    map,
                    value_offset,
                });
                pc += 2;
            } else {
                pc += 1;
            }
        }
        Self::verify(&instructions, &map_bindings)?;
        let id = allocate_id(&NEXT_BPF_PROG_ID)?;
        let owner_uid = current_task().map_or(0, |task| task.euid().max(0) as u32);
        let program = Arc::new(Self {
            inner: bpf_program_file(),
            id,
            prog_type: attr.prog_type,
            name: attr.prog_name,
            tag: bpf_program_tag(&instructions),
            instructions,
            map_bindings,
            owner_uid,
        });
        BPF_PROGRAMS.lock().insert(id, Arc::downgrade(&program));
        Ok(program)
    }

    fn verify(program: &[BpfInsn], bindings: &[MapBinding]) -> Result<(), SysError> {
        let mut second_half = vec![false; program.len()];
        let mut pc = 0usize;
        while pc < program.len() {
            let instruction = program[pc];
            if instruction.dst() > 10 || instruction.src() > 10 {
                return Err(SysError::EINVAL);
            }
            let class = instruction.code & 0x07;
            let mode = instruction.code & 0xe0;
            if instruction.code == 0x18 {
                if instruction.dst() == 10
                    || pc + 1 >= program.len()
                    || program[pc + 1].code != 0
                    || program[pc + 1].registers != 0
                    || program[pc + 1].offset != 0
                    || instruction.src() != 0
                        && !bindings.iter().any(|binding| binding.instruction == pc)
                {
                    return Err(SysError::EINVAL);
                }
                second_half[pc + 1] = true;
                pc += 2;
                continue;
            }
            match class {
                // Legacy packet loads are bounds checked by the interpreter.
                0x00 if matches!(mode, 0x20 | 0x40) && instruction.immediate >= -0x1000 => {}
                // Generic memory accesses use an opaque pointer model at run
                // time.  Fixed r10 accesses can additionally be proven here.
                0x01 | 0x02 | 0x03 if mode == 0x60 => {
                    if class == 0x01 && instruction.dst() == 10 {
                        return Err(SysError::EACCES);
                    }
                    let base = if class == 0x01 {
                        instruction.src()
                    } else {
                        instruction.dst()
                    };
                    if base == 10 {
                        let width = instruction_width(instruction.code)?;
                        let start = 512isize + instruction.offset as isize;
                        if start < 0 || start as usize + width > 512 {
                            return Err(SysError::EACCES);
                        }
                    }
                }
                // Atomic XADD/OR/AND/XOR/XCHG/CMPXCHG for W/DW memory.
                0x03 if mode == 0xc0 => {
                    if !matches!(instruction.code & 0x18, 0x00 | 0x18)
                        || instruction.immediate < 0
                        || instruction.immediate & !0xf1 != 0
                        || !matches!(
                            instruction.immediate & 0xf0,
                            0x00 | 0x40 | 0x50 | 0xa0 | 0xe0 | 0xf0
                        )
                        || matches!(instruction.immediate & 0xf0, 0xe0 | 0xf0)
                            && instruction.immediate & 1 == 0
                    {
                        return Err(SysError::EINVAL);
                    }
                }
                0x04 | 0x07 => {
                    if instruction.dst() == 10 {
                        return Err(SysError::EACCES);
                    }
                    let operation = instruction.code & 0xf0;
                    if !matches!(
                        operation,
                        0x00 | 0x10
                            | 0x20
                            | 0x30
                            | 0x40
                            | 0x50
                            | 0x60
                            | 0x70
                            | 0x80
                            | 0x90
                            | 0xa0
                            | 0xb0
                            | 0xc0
                            | 0xd0
                    ) || operation == 0xd0
                        && (class != 0x04 || !matches!(instruction.immediate, 16 | 32 | 64))
                        || operation == 0x80
                            && (instruction.code & 0x08 != 0 || instruction.immediate != 0)
                        || matches!(operation, 0x60 | 0x70 | 0xc0)
                            && instruction.code & 0x08 == 0
                            && (instruction.immediate < 0
                                || instruction.immediate >= if class == 0x04 { 32 } else { 64 })
                        || matches!(operation, 0x30 | 0x90)
                            && instruction.code & 0x08 == 0
                            && instruction.immediate == 0
                    {
                        return Err(SysError::EINVAL);
                    }
                }
                0x05 | 0x06 => {
                    let operation = instruction.code & 0xf0;
                    if class == 0x06 && matches!(operation, 0x80 | 0x90) {
                        return Err(SysError::EINVAL);
                    }
                    if operation == 0x80 {
                        if instruction.dst() != 0
                            || instruction.src() != 0
                            || instruction.offset != 0
                        {
                            return Err(SysError::EINVAL);
                        }
                        if !bpf_helper_supported(instruction.immediate) {
                            return Err(SysError::EOPNOTSUPP);
                        }
                    } else if operation == 0x90 {
                        if instruction.dst() != 0
                            || instruction.src() != 0
                            || instruction.offset != 0
                            || instruction.immediate != 0
                        {
                            return Err(SysError::EINVAL);
                        }
                    } else if !matches!(
                        operation,
                        0x00 | 0x10
                            | 0x20
                            | 0x30
                            | 0x40
                            | 0x50
                            | 0x60
                            | 0x70
                            | 0x90
                            | 0xa0
                            | 0xb0
                            | 0xc0
                            | 0xd0
                    ) {
                        return Err(SysError::EINVAL);
                    } else if operation != 0x90 {
                        if operation == 0x00 {
                            if instruction.dst() != 0
                                || instruction.src() != 0
                                || instruction.immediate != 0
                            {
                                return Err(SysError::EINVAL);
                            }
                        } else if instruction.code & 0x08 != 0 {
                            if instruction.immediate != 0 {
                                return Err(SysError::EINVAL);
                            }
                        } else if instruction.src() != 0 {
                            return Err(SysError::EINVAL);
                        }
                        let target = pc as isize + 1 + instruction.offset as isize;
                        if target < 0 || target as usize >= program.len() {
                            return Err(SysError::EINVAL);
                        }
                        if target as usize <= pc {
                            // Bounded-loop proof is intentionally not guessed.
                            return Err(SysError::EOPNOTSUPP);
                        }
                    }
                }
                _ => return Err(SysError::EINVAL),
            }
            pc += 1;
        }
        for (pc, instruction) in program.iter().copied().enumerate() {
            if second_half[pc] {
                continue;
            }
            let class = instruction.code & 0x07;
            if matches!(class, 0x05 | 0x06) && !matches!(instruction.code & 0xf0, 0x80 | 0x90) {
                let target = (pc as isize + 1 + instruction.offset as isize) as usize;
                if second_half[target] {
                    return Err(SysError::EINVAL);
                }
            }
        }
        if program.last().map(|instruction| instruction.code) != Some(0x95) {
            return Err(SysError::EINVAL);
        }
        Ok(())
    }

    fn binding_at(&self, pc: usize) -> Option<&MapBinding> {
        self.map_bindings
            .iter()
            .find(|binding| binding.instruction == pc)
    }

    pub fn run_socket_filter(self: &Arc<Self>, packet: &[u8]) -> usize {
        BpfExecution::new(self.clone(), packet).run()
    }
}

impl Drop for BpfProgram {
    fn drop(&mut self) {
        BPF_PROGRAMS.lock().remove(&self.id);
    }
}

#[async_trait]
impl File for BpfProgram {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        false
    }

    fn writable(&self) -> bool {
        false
    }

    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    fn dentry(&self) -> Option<Arc<dyn Dentry>> {
        None
    }
}

fn instruction_width(code: u8) -> Result<usize, SysError> {
    match code & 0x18 {
        0x00 => Ok(4),
        0x08 => Ok(2),
        0x10 => Ok(1),
        0x18 => Ok(8),
        _ => Err(SysError::EINVAL),
    }
}

fn packet_load(packet: &[u8], offset: usize, size: u8) -> Option<u64> {
    let width = instruction_width(size).ok()?;
    let bytes = packet.get(offset..offset.checked_add(width)?)?;
    Some(match width {
        1 => bytes[0] as u64,
        2 => u16::from_be_bytes(bytes.try_into().ok()?) as u64,
        4 => u32::from_be_bytes(bytes.try_into().ok()?) as u64,
        8 => u64::from_be_bytes(bytes.try_into().ok()?),
        _ => return None,
    })
}

fn socket_filter_load(packet: &[u8], offset: i64, size: u8) -> Option<u64> {
    if offset >= 0 {
        return packet_load(packet, offset as usize, size);
    }
    // Linux classic/eBPF socket filters expose selected skb metadata through
    // the SKF_AD_OFF (-0x1000) ancillary window.  Only word loads are valid.
    if size & 0x18 != 0 || offset < -0x1000 {
        return None;
    }
    let ancillary = offset + 0x1000;
    Some(match ancillary {
        // SKF_AD_PROTOCOL
        0 => packet
            .get(12..14)
            .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
            .map(|bytes| u16::from_be_bytes(bytes) as u64)
            .unwrap_or(0),
        // SKF_AD_PKTTYPE, SKF_AD_MARK, SKF_AD_QUEUE, VLAN metadata.
        4 | 20 | 24 | 44 | 48 | 60 => 0,
        // SKF_AD_IFINDEX / SKF_AD_HATYPE. RyOS exposes one Ethernet interface.
        8 => 1,
        28 => 1,
        // SKF_AD_RXHASH: deterministic packet hash is enough for filter keys.
        32 => packet.iter().fold(0x811c_9dc5u32, |hash, byte| {
            hash.wrapping_mul(16_777_619) ^ *byte as u32
        }) as u64,
        // SKF_AD_CPU
        36 => current_processor().id() as u64,
        // SKF_AD_PAY_OFFSET: Ethernet plus IPv4 header when recognizable.
        52 => {
            let network = 14usize;
            let ihl = packet
                .get(network)
                .filter(|byte| **byte >> 4 == 4)
                .map(|byte| (*byte as usize & 0x0f) * 4)
                .unwrap_or(0);
            network.saturating_add(ihl) as u64
        }
        // SKF_AD_RANDOM
        56 => {
            let mut bytes = [0u8; 4];
            crate::fs::devfs::urandom::RNG.lock().fill_buf(&mut bytes);
            u32::from_ne_bytes(bytes) as u64
        }
        _ => return None,
    })
}

const STACK_BASE: u64 = 0xffff_0000_0000_0000;
const CONTEXT_BASE: u64 = 0xfffe_0000_0000_0000;
// `struct __sk_buff::data/data_end` are 32-bit fields even on 64-bit Linux,
// therefore the synthetic packet window must itself fit in u32.
const PACKET_BASE: u64 = 0x3000_0000;
const MAP_BASE: u64 = 0xfffc_0000_0000_0000;
const VALUE_BASE: u64 = 0xfffb_0000_0000_0000;
const POINTER_REGION: u64 = 0xffff_0000_0000_0000;
const VALUE_SLOT_SIZE: u64 = 0x1_0000;

struct MapValueReference {
    map: Arc<BpfMap>,
    key: Vec<u8>,
    value: Vec<u8>,
    cpu: usize,
}

struct HelperOutcome {
    value: u64,
    tail_call: Option<Arc<BpfProgram>>,
}

struct BpfExecution<'a> {
    program: Arc<BpfProgram>,
    packet: &'a [u8],
    context: [u8; 160],
    registers: [u64; 11],
    stack: [u8; 512],
    map_handles: Vec<Arc<BpfMap>>,
    value_refs: Vec<MapValueReference>,
    pc: usize,
    tail_calls: usize,
    budget: usize,
}

impl<'a> BpfExecution<'a> {
    fn new(program: Arc<BpfProgram>, packet: &'a [u8]) -> Self {
        let mut context = [0u8; 160];
        context[0..4].copy_from_slice(&(packet.len() as u32).to_ne_bytes());
        let protocol = packet
            .get(12..14)
            .map(|bytes| u16::from_be_bytes(bytes.try_into().unwrap()))
            .unwrap_or(0);
        context[16..20].copy_from_slice(&(protocol as u32).to_ne_bytes());
        context[76..80].copy_from_slice(&(PACKET_BASE as u32).to_ne_bytes());
        context[80..84]
            .copy_from_slice(&((PACKET_BASE + packet.len() as u64) as u32).to_ne_bytes());
        let mut registers = [0u64; 11];
        registers[1] = CONTEXT_BASE;
        registers[10] = STACK_BASE + 512;
        let budget = program.instructions.len().saturating_mul(64).max(4096);
        Self {
            program,
            packet,
            context,
            registers,
            stack: [0; 512],
            map_handles: Vec::new(),
            value_refs: Vec::new(),
            pc: 0,
            tail_calls: 0,
            budget,
        }
    }

    fn current_cpu(&self) -> usize {
        current_processor().id().min(hal::board::MAX_PROCESSORS - 1)
    }

    fn map_pointer(&mut self, map: Arc<BpfMap>) -> u64 {
        if let Some(index) = self
            .map_handles
            .iter()
            .position(|candidate| Arc::ptr_eq(candidate, &map))
        {
            return MAP_BASE + index as u64;
        }
        let index = self.map_handles.len();
        self.map_handles.push(map);
        MAP_BASE + index as u64
    }

    fn map_from_pointer(&self, pointer: u64) -> Option<Arc<BpfMap>> {
        if pointer & POINTER_REGION != MAP_BASE {
            return None;
        }
        self.map_handles.get((pointer - MAP_BASE) as usize).cloned()
    }

    fn value_pointer(&mut self, reference: MapValueReference) -> u64 {
        let index = self.value_refs.len();
        self.value_refs.push(reference);
        VALUE_BASE + index as u64 * VALUE_SLOT_SIZE
    }

    fn pointer_range(pointer: u64, base: u64, limit: usize, width: usize) -> Option<usize> {
        let offset = pointer.checked_sub(base)?;
        let offset = usize::try_from(offset).ok()?;
        offset
            .checked_add(width)
            .filter(|end| *end <= limit)
            .map(|_| offset)
    }

    fn read_memory(&mut self, pointer: u64, width: usize) -> Option<u64> {
        let bytes = if let Some(offset) = Self::pointer_range(pointer, STACK_BASE, 512, width) {
            &self.stack[offset..offset + width]
        } else if let Some(offset) =
            Self::pointer_range(pointer, CONTEXT_BASE, self.context.len(), width)
        {
            &self.context[offset..offset + width]
        } else if let Some(offset) =
            Self::pointer_range(pointer, PACKET_BASE, self.packet.len(), width)
        {
            &self.packet[offset..offset + width]
        } else if pointer & POINTER_REGION == VALUE_BASE {
            let relative = pointer - VALUE_BASE;
            let index = (relative / VALUE_SLOT_SIZE) as usize;
            let offset = (relative % VALUE_SLOT_SIZE) as usize;
            let reference = self.value_refs.get(index)?;
            reference.value.get(offset..offset.checked_add(width)?)?
        } else {
            return None;
        };
        let mut raw = [0u8; 8];
        raw[..width].copy_from_slice(bytes);
        Some(u64::from_ne_bytes(raw))
    }

    fn write_memory(&mut self, pointer: u64, width: usize, value: u64) -> bool {
        let bytes = &value.to_ne_bytes()[..width];
        if let Some(offset) = Self::pointer_range(pointer, STACK_BASE, 512, width) {
            self.stack[offset..offset + width].copy_from_slice(bytes);
            return true;
        }
        if pointer & POINTER_REGION != VALUE_BASE {
            return false;
        }
        let relative = pointer - VALUE_BASE;
        let index = (relative / VALUE_SLOT_SIZE) as usize;
        let offset = (relative % VALUE_SLOT_SIZE) as usize;
        let Some(reference) = self.value_refs.get(index) else {
            return false;
        };
        let Some(end) = offset.checked_add(width) else {
            return false;
        };
        if end > reference.value.len() {
            return false;
        }
        let map = reference.map.clone();
        let key = reference.key.clone();
        let cpu = reference.cpu;
        if map
            .write_program_value_slice(&key, cpu, offset, bytes)
            .is_err()
        {
            return false;
        }
        self.value_refs[index].value[offset..end].copy_from_slice(bytes);
        true
    }

    fn read_buffer(&mut self, pointer: u64, len: usize) -> Option<Vec<u8>> {
        if len > MAX_BPF_VALUE_SIZE {
            return None;
        }
        let mut output = try_kernel_bytes(len).ok()?;
        for (offset, byte) in output.iter_mut().enumerate() {
            *byte = self.read_memory(pointer.checked_add(offset as u64)?, 1)? as u8;
        }
        Some(output)
    }

    fn write_buffer(&mut self, pointer: u64, input: &[u8]) -> bool {
        input.iter().enumerate().all(|(offset, byte)| {
            pointer
                .checked_add(offset as u64)
                .is_some_and(|address| self.write_memory(address, 1, *byte as u64))
        })
    }

    fn errno(error: SysError) -> u64 {
        (-(error.code() as i64)) as u64
    }

    fn helper(&mut self, id: i32) -> HelperOutcome {
        let args = [
            self.registers[1],
            self.registers[2],
            self.registers[3],
            self.registers[4],
            self.registers[5],
        ];
        let result = match id {
            1 => self.helper_map_lookup(args[0], args[1]),
            2 => self.helper_map_update(args[0], args[1], args[2], args[3]),
            3 => self.helper_map_delete(args[0], args[1]),
            5 => Ok(get_current_time_ns() as u64),
            7 => {
                let mut bytes = [0u8; 4];
                crate::fs::devfs::urandom::RNG.lock().fill_buf(&mut bytes);
                Ok(u32::from_ne_bytes(bytes) as u64)
            }
            8 => Ok(self.current_cpu() as u64),
            12 => {
                let tail_call = self
                    .map_from_pointer(args[1])
                    .filter(|map| map.kind == BpfMapKind::ProgramArray)
                    .and_then(|map| map.program_at(args[2] as usize));
                return HelperOutcome {
                    value: 0,
                    tail_call,
                };
            }
            14 => current_task()
                .map(|task| ((task.pid() as u64) << 32) | task.tid() as u64)
                .ok_or(SysError::ESRCH),
            15 => current_task()
                .map(|task| ((task.egid().max(0) as u64) << 32) | task.euid().max(0) as u64)
                .ok_or(SysError::ESRCH),
            16 => {
                let task = current_task().ok_or(SysError::ESRCH);
                task.and_then(|task| {
                    if args[1] == 0 {
                        return Err(SysError::EINVAL);
                    }
                    let name = crate::syscall::misc::task_comm_bytes(task);
                    let length = min(args[1] as usize, name.len());
                    self.write_buffer(args[0], &name[..length])
                        .then_some(0)
                        .ok_or(SysError::EFAULT)
                })
            }
            25 => self.helper_perf_event_output(args[1], args[2], args[3], args[4]),
            _ => Err(SysError::EOPNOTSUPP),
        };
        HelperOutcome {
            value: result.unwrap_or_else(Self::errno),
            tail_call: None,
        }
    }

    fn helper_map_lookup(&mut self, map_ptr: u64, key_ptr: u64) -> Result<u64, SysError> {
        let map = self.map_from_pointer(map_ptr).ok_or(SysError::EINVAL)?;
        if matches!(
            map.kind,
            BpfMapKind::ProgramArray | BpfMapKind::PerfEventArray
        ) {
            return Err(SysError::EOPNOTSUPP);
        }
        let key = self
            .read_buffer(key_ptr, map.key_size)
            .ok_or(SysError::EFAULT)?;
        let cpu = self.current_cpu();
        match map.lookup_bytes(&key, true, cpu) {
            Ok(value) => Ok(self.value_pointer(MapValueReference {
                map,
                key,
                value,
                cpu,
            })),
            Err(SysError::ENOENT) => Ok(0),
            Err(error) => Err(error),
        }
    }

    fn helper_map_update(
        &mut self,
        map_ptr: u64,
        key_ptr: u64,
        value_ptr: u64,
        flags: u64,
    ) -> Result<u64, SysError> {
        let map = self.map_from_pointer(map_ptr).ok_or(SysError::EINVAL)?;
        if matches!(
            map.kind,
            BpfMapKind::ProgramArray | BpfMapKind::PerfEventArray
        ) {
            return Err(SysError::EOPNOTSUPP);
        }
        let key = self
            .read_buffer(key_ptr, map.key_size)
            .ok_or(SysError::EFAULT)?;
        let value = self
            .read_buffer(value_ptr, map.value_size)
            .ok_or(SysError::EFAULT)?;
        map.update_bytes(&key, &value, flags, true, self.current_cpu())?;
        Ok(0)
    }

    fn helper_map_delete(&mut self, map_ptr: u64, key_ptr: u64) -> Result<u64, SysError> {
        let map = self.map_from_pointer(map_ptr).ok_or(SysError::EINVAL)?;
        let key = self
            .read_buffer(key_ptr, map.key_size)
            .ok_or(SysError::EFAULT)?;
        map.delete_key(&key, true)?;
        Ok(0)
    }

    fn helper_perf_event_output(
        &mut self,
        map_ptr: u64,
        flags: u64,
        data_ptr: u64,
        size: u64,
    ) -> Result<u64, SysError> {
        const BPF_F_CURRENT_CPU: u64 = u32::MAX as u64;
        let map = self.map_from_pointer(map_ptr).ok_or(SysError::EINVAL)?;
        if map.kind != BpfMapKind::PerfEventArray {
            return Err(SysError::EINVAL);
        }
        if flags >> 32 != 0 {
            return Err(SysError::EINVAL);
        }
        let index = if flags & u32::MAX as u64 == BPF_F_CURRENT_CPU {
            self.current_cpu()
        } else {
            flags as u32 as usize
        };
        let event = map.perf_event_at(index).ok_or(SysError::ENOENT)?;
        if event.bpf_output_cpu() != Some(self.current_cpu()) {
            return Err(SysError::EOPNOTSUPP);
        }
        if size as usize > MAX_BPF_VALUE_SIZE {
            return Err(SysError::E2BIG);
        }
        let data = self
            .read_buffer(data_ptr, size as usize)
            .ok_or(SysError::EFAULT)?;
        event.emit_bpf_sample(&data)?;
        Ok(0)
    }

    fn atomic_memory(&mut self, address: u64, width: usize, source: usize, immediate: i32) -> bool {
        let mask = if width == 4 {
            u32::MAX as u64
        } else {
            u64::MAX
        };
        let src = self.registers[source] & mask;
        let fetch = immediate & 1 != 0;
        let operation = immediate & 0xf0;

        if address & POINTER_REGION == VALUE_BASE {
            let relative = address - VALUE_BASE;
            let index = (relative / VALUE_SLOT_SIZE) as usize;
            let offset = (relative % VALUE_SLOT_SIZE) as usize;
            let Some(reference) = self.value_refs.get(index) else {
                return false;
            };
            let Some(end) = offset.checked_add(width) else {
                return false;
            };
            if end > reference.value.len() {
                return false;
            }
            let map = reference.map.clone();
            let key = reference.key.clone();
            let cpu = reference.cpu;
            let Ok((old, new)) = map.atomic_program_value(
                &key,
                cpu,
                offset,
                width,
                src,
                self.registers[0],
                immediate,
            ) else {
                return false;
            };
            self.value_refs[index].value[offset..end].copy_from_slice(&new.to_ne_bytes()[..width]);
            if operation == 0xf0 {
                self.registers[0] = old;
            } else if fetch {
                self.registers[source] = old;
            }
            return true;
        }

        let Some(old) = self.read_memory(address, width) else {
            return false;
        };
        let new = match operation {
            0x00 => old.wrapping_add(src),
            0x40 => old | src,
            0x50 => old & src,
            0xa0 => old ^ src,
            0xe0 => src,
            0xf0 => {
                if old == self.registers[0] & mask {
                    src
                } else {
                    old
                }
            }
            _ => return false,
        } & mask;
        if operation == 0xf0 {
            self.registers[0] = old;
        } else if fetch {
            self.registers[source] = old;
        }
        self.write_memory(address, width, new)
    }

    fn run(mut self) -> usize {
        while self.pc < self.program.instructions.len() && self.budget != 0 {
            self.budget -= 1;
            let instruction = self.program.instructions[self.pc];
            let dst = instruction.dst();
            let src = instruction.src();
            if instruction.code == 0x18 {
                let binding = self
                    .program
                    .binding_at(self.pc)
                    .map(|binding| (binding.map.clone(), binding.value_offset));
                if let Some((map, value_offset)) = binding {
                    if let Some(offset) = value_offset {
                        let key = 0u32.to_ne_bytes().to_vec();
                        let cpu = self.current_cpu();
                        let Ok(value) = map.lookup_bytes(&key, true, cpu) else {
                            return 0;
                        };
                        let pointer = self.value_pointer(MapValueReference {
                            map,
                            key,
                            value,
                            cpu,
                        });
                        self.registers[dst] = pointer + offset as u64;
                    } else {
                        self.registers[dst] = self.map_pointer(map);
                    }
                } else {
                    self.registers[dst] = instruction.immediate as u32 as u64
                        | ((self.program.instructions[self.pc + 1].immediate as u32 as u64) << 32);
                }
                self.pc += 2;
                continue;
            }
            let source = if instruction.code & 0x08 != 0 {
                self.registers[src]
            } else {
                instruction.immediate as i64 as u64
            };
            let class = instruction.code & 0x07;
            match class {
                0x00 => {
                    let base = if instruction.code & 0xe0 == 0x40 {
                        self.registers[src]
                    } else {
                        0
                    };
                    let Some(offset) = (base as i64).checked_add(instruction.immediate as i64)
                    else {
                        return 0;
                    };
                    let Some(value) =
                        socket_filter_load(self.packet, offset, instruction.code & 0x18)
                    else {
                        return 0;
                    };
                    self.registers[0] = value;
                }
                0x01 | 0x02 | 0x03 if instruction.code & 0xe0 == 0x60 => {
                    let width = instruction_width(instruction.code).unwrap();
                    let base = if class == 0x01 {
                        self.registers[src]
                    } else {
                        self.registers[dst]
                    };
                    let Some(address) = base.checked_add_signed(instruction.offset as i64) else {
                        return 0;
                    };
                    if class == 0x01 {
                        let Some(value) = self.read_memory(address, width) else {
                            return 0;
                        };
                        self.registers[dst] = value;
                    } else {
                        let value = if class == 0x02 {
                            instruction.immediate as i64 as u64
                        } else {
                            self.registers[src]
                        };
                        if !self.write_memory(address, width, value) {
                            return 0;
                        }
                    }
                }
                0x03 if instruction.code & 0xe0 == 0xc0 => {
                    let width = instruction_width(instruction.code).unwrap();
                    let Some(address) =
                        self.registers[dst].checked_add_signed(instruction.offset as i64)
                    else {
                        return 0;
                    };
                    if !self.atomic_memory(address, width, src, instruction.immediate) {
                        return 0;
                    }
                }
                0x04 | 0x07 => {
                    let shift_mask = if class == 0x04 { 31 } else { 63 };
                    let value = match instruction.code & 0xf0 {
                        0x00 => self.registers[dst].wrapping_add(source),
                        0x10 => self.registers[dst].wrapping_sub(source),
                        0x20 => self.registers[dst].wrapping_mul(source),
                        0x30 => self.registers[dst].checked_div(source).unwrap_or(0),
                        0x40 => self.registers[dst] | source,
                        0x50 => self.registers[dst] & source,
                        0x60 => self.registers[dst].wrapping_shl((source & shift_mask) as u32),
                        0x70 => self.registers[dst].wrapping_shr((source & shift_mask) as u32),
                        0x80 => 0u64.wrapping_sub(self.registers[dst]),
                        // eBPF leaves the destination unchanged for MOD X by
                        // zero (DIV X by zero yields zero).
                        0x90 => self.registers[dst]
                            .checked_rem(source)
                            .unwrap_or(self.registers[dst]),
                        0xa0 => self.registers[dst] ^ source,
                        0xb0 => source,
                        0xc0 => {
                            if class == 0x04 {
                                (self.registers[dst] as i32).wrapping_shr((source & 31) as u32)
                                    as u32 as u64
                            } else {
                                (self.registers[dst] as i64).wrapping_shr((source & 63) as u32)
                                    as u64
                            }
                        }
                        0xd0 => {
                            let width = instruction.immediate as u32;
                            let value = match width {
                                16 => self.registers[dst] as u16 as u64,
                                32 => self.registers[dst] as u32 as u64,
                                64 => self.registers[dst],
                                _ => return 0,
                            };
                            if instruction.code & 0x08 == 0 {
                                match width {
                                    16 => (value as u16).to_le() as u64,
                                    32 => (value as u32).to_le() as u64,
                                    64 => value.to_le(),
                                    _ => unreachable!(),
                                }
                            } else {
                                match width {
                                    16 => (value as u16).to_be() as u64,
                                    32 => (value as u32).to_be() as u64,
                                    64 => value.to_be(),
                                    _ => unreachable!(),
                                }
                            }
                        }
                        _ => return 0,
                    };
                    self.registers[dst] = if class == 0x04 {
                        value as u32 as u64
                    } else {
                        value
                    };
                }
                0x05 | 0x06 => {
                    let operation = instruction.code & 0xf0;
                    if operation == 0x80 {
                        let outcome = self.helper(instruction.immediate);
                        self.registers[0] = outcome.value;
                        if let Some(program) = outcome.tail_call {
                            if self.tail_calls >= 32 {
                                self.pc += 1;
                                continue;
                            }
                            self.tail_calls += 1;
                            self.program = program;
                            self.pc = 0;
                            self.budget = self
                                .budget
                                .saturating_add(self.program.instructions.len().saturating_mul(64));
                            continue;
                        }
                    } else {
                        let (left, right) = if class == 0x06 {
                            (self.registers[dst] as u32 as u64, source as u32 as u64)
                        } else {
                            (self.registers[dst], source)
                        };
                        let take = match operation {
                            0x00 => true,
                            0x10 => left == right,
                            0x20 => left > right,
                            0x30 => left >= right,
                            0x40 => left & right != 0,
                            0x50 => left != right,
                            0x60 => {
                                if class == 0x06 {
                                    (left as u32 as i32) > (right as u32 as i32)
                                } else {
                                    (left as i64) > (right as i64)
                                }
                            }
                            0x70 => {
                                if class == 0x06 {
                                    (left as u32 as i32) >= (right as u32 as i32)
                                } else {
                                    (left as i64) >= (right as i64)
                                }
                            }
                            0xa0 => left < right,
                            0xb0 => left <= right,
                            0xc0 => {
                                if class == 0x06 {
                                    (left as u32 as i32) < (right as u32 as i32)
                                } else {
                                    (left as i64) < (right as i64)
                                }
                            }
                            0xd0 => {
                                if class == 0x06 {
                                    (left as u32 as i32) <= (right as u32 as i32)
                                } else {
                                    (left as i64) <= (right as i64)
                                }
                            }
                            0x90 => return (self.registers[0] as usize).min(self.packet.len()),
                            _ => return 0,
                        };
                        if take {
                            let Some(next) =
                                self.pc.checked_add_signed(instruction.offset as isize + 1)
                            else {
                                return 0;
                            };
                            self.pc = next;
                            continue;
                        }
                    }
                }
                _ => return 0,
            }
            self.pc += 1;
        }
        0
    }
}

fn read_attr<T: Copy + Default>(
    pointer: usize,
    size: usize,
    minimum: usize,
) -> Result<T, SysError> {
    if pointer == 0 {
        return Err(SysError::EFAULT);
    }
    if size < minimum {
        return Err(SysError::EINVAL);
    }
    let mut value = T::default();
    let known = core::mem::size_of::<T>();
    let copied = min(size, known);
    let input = reader_slice::<u8>(pointer, copied)?;
    let output = unsafe { core::slice::from_raw_parts_mut(&mut value as *mut T as *mut u8, known) };
    output[..copied].copy_from_slice(input.to_ref());
    if size > known
        && reader_slice::<u8>(pointer + known, size - known)?
            .to_ref()
            .iter()
            .any(|byte| *byte != 0)
    {
        return Err(SysError::E2BIG);
    }
    Ok(value)
}

fn put_bpf_file(file: Arc<dyn File>) -> SysResult {
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let mut pending = Some(FdInfo::new(file, FdFlags::CLOEXEC));
    let result = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
    drop(pending);
    result.map(|fd| fd as isize)
}

fn map_from_fd(fd: u32) -> Result<Arc<BpfMap>, SysError> {
    fd_file(fd as usize)?
        .downcast_arc::<BpfMap>()
        .map_err(|_| SysError::EBADF)
}

fn program_from_fd(fd: u32) -> Result<Arc<BpfProgram>, SysError> {
    fd_file(fd as usize)?
        .downcast_arc::<BpfProgram>()
        .map_err(|_| SysError::EBADF)
}

fn btf_from_fd(fd: u32) -> Result<Arc<BpfBtf>, SysError> {
    fd_file(fd as usize)?
        .downcast_arc::<BpfBtf>()
        .map_err(|_| SysError::EBADF)
}

fn pinned_object_from_fd(fd: u32) -> Result<PinnedBpfObject, SysError> {
    let file = fd_file(fd as usize)?;
    if let Ok(object) = file.clone().downcast_arc::<BpfMap>() {
        return Ok(PinnedBpfObject::Map(object));
    }
    if let Ok(object) = file.clone().downcast_arc::<BpfProgram>() {
        return Ok(PinnedBpfObject::Program(object));
    }
    if let Ok(object) = file.downcast_arc::<BpfBtf>() {
        return Ok(PinnedBpfObject::Btf(object));
    }
    Err(SysError::EBADF)
}

fn bpf_pin_path(pointer: u64) -> Result<String, SysError> {
    if pointer == 0 {
        return Err(SysError::EFAULT);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let path = crate::utils::user_path_to_string(
        crate::mm::UserMutPtr::new(pointer as usize as *const u8),
        &mut task.get_vm_space().lock(),
    )?;
    if !path.starts_with('/')
        || path == "/"
        || path.ends_with('/')
        || path.len() > 4096
        || path[1..]
            .split('/')
            .any(|part| part.is_empty() || part.len() > 255 || part == "." || part == "..")
    {
        return Err(SysError::EINVAL);
    }
    Ok(path)
}

fn bpf_object_pin_get(attr: BpfObjectAttr, pin: bool) -> SysResult {
    if attr.file_flags != 0 || attr.path_fd != 0 || attr._padding != 0 {
        return Err(SysError::EINVAL);
    }
    let path = bpf_pin_path(attr.pathname)?;
    if pin {
        let privileged = current_task().is_some_and(|task| {
            task.euid() == 0
                || task.has_capability(crate::task::cap::CapSet::Bpf)
                || task.has_capability(crate::task::cap::CapSet::SysAdmin)
        });
        if !privileged {
            return Err(SysError::EPERM);
        }
        let object = pinned_object_from_fd(attr.bpf_fd)?;
        let mut pins = BPF_PINS.lock();
        if pins.contains_key(&path) {
            return Err(SysError::EEXIST);
        }
        pins.insert(path, object);
        Ok(0)
    } else {
        let object = BPF_PINS
            .lock()
            .get(&path)
            .cloned()
            .ok_or(SysError::ENOENT)?;
        put_bpf_file(object.as_file())
    }
}

fn write_verifier_log(attr: &BpfProgLoadAttr, message: &[u8]) -> Result<(), SysError> {
    if attr.log_level == 0 {
        return Ok(());
    }
    let capacity = attr.log_size as usize;
    let written = min(capacity, message.len().saturating_add(1));
    let output = writer_slice::<u8>(attr.log_buffer as usize, written)?;
    let destination = output.to_mut();
    destination.fill(0);
    let amount = min(message.len(), written.saturating_sub(1));
    destination[..amount].copy_from_slice(&message[..amount]);
    Ok(())
}

fn write_u32_at(bytes: &mut [u8], offset: usize, value: u32) {
    if let Some(slot) = bytes.get_mut(offset..offset + 4) {
        slot.copy_from_slice(&value.to_ne_bytes());
    }
}

fn write_u64_at(bytes: &mut [u8], offset: usize, value: u64) {
    if let Some(slot) = bytes.get_mut(offset..offset + 8) {
        slot.copy_from_slice(&value.to_ne_bytes());
    }
}

fn object_info(attr_pointer: usize, attr: BpfInfoAttr) -> SysResult {
    if attr.info == 0 {
        return Err(SysError::EFAULT);
    }
    let file = fd_file(attr.bpf_fd as usize)?;
    if let Some(map) = file.downcast_ref::<BpfMap>() {
        const MAP_INFO_SIZE: usize = 88;
        let output_len = min(attr.info_len as usize, MAP_INFO_SIZE);
        let mut output = try_kernel_bytes(output_len)?;
        write_u32_at(&mut output, 0, map.kind.linux_type());
        write_u32_at(&mut output, 4, map.id);
        write_u32_at(&mut output, 8, map.key_size as u32);
        write_u32_at(&mut output, 12, map.value_size as u32);
        write_u32_at(&mut output, 16, map.max_entries as u32);
        write_u32_at(&mut output, 20, map.flags);
        if let Some(name) = output.get_mut(24..40) {
            name.copy_from_slice(&map.name);
        }
        write_u32_at(&mut output, 64, map.btf.as_ref().map_or(0, |btf| btf.id));
        write_u32_at(&mut output, 68, map.btf_key_type_id);
        write_u32_at(&mut output, 72, map.btf_value_type_id);
        write_u64_at(&mut output, 80, 0);
        writer_slice::<u8>(attr.info as usize, output_len)?
            .to_mut()
            .copy_from_slice(&output);
        write_val(attr_pointer + 4, MAP_INFO_SIZE as u32)?;
        return Ok(0);
    }
    if let Some(program) = file.downcast_ref::<BpfProgram>() {
        const PROG_INFO_SIZE: usize = 232;
        let input_len = attr.info_len as usize;
        let input_prefix = min(input_len, 64);
        let input = if input_prefix != 0 {
            reader_slice::<u8>(attr.info as usize, input_prefix)?
                .to_ref()
                .to_vec()
        } else {
            Vec::new()
        };
        let requested_xlated_len = input
            .get(20..24)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_ne_bytes)
            .unwrap_or(0) as usize;
        let requested_xlated_ptr = input
            .get(32..40)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_ne_bytes)
            .unwrap_or(0);
        let requested_map_count = input
            .get(52..56)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_ne_bytes)
            .unwrap_or(0) as usize;
        let requested_map_ptr = input
            .get(56..64)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_ne_bytes)
            .unwrap_or(0);
        let xlated_bytes = program.instructions.len() * core::mem::size_of::<BpfInsn>();
        if requested_xlated_ptr != 0 && requested_xlated_len != 0 {
            let count = min(requested_xlated_len, xlated_bytes);
            let bytes = unsafe {
                core::slice::from_raw_parts(program.instructions.as_ptr() as *const u8, count)
            };
            writer_slice::<u8>(requested_xlated_ptr as usize, count)?
                .to_mut()
                .copy_from_slice(bytes);
        }
        let mut map_ids: Vec<u32> = program
            .map_bindings
            .iter()
            .map(|binding| binding.map.id)
            .collect();
        map_ids.sort_unstable();
        map_ids.dedup();
        if requested_map_ptr != 0 && requested_map_count != 0 {
            let count = min(requested_map_count, map_ids.len());
            writer_slice::<u32>(requested_map_ptr as usize, count)?
                .to_mut()
                .copy_from_slice(&map_ids[..count]);
        }
        let output_len = min(input_len, PROG_INFO_SIZE);
        let mut output = try_kernel_bytes(output_len)?;
        write_u32_at(&mut output, 0, program.prog_type);
        write_u32_at(&mut output, 4, program.id);
        if let Some(tag) = output.get_mut(8..16) {
            tag.copy_from_slice(&program.tag);
        }
        write_u32_at(&mut output, 16, 0);
        write_u32_at(&mut output, 20, xlated_bytes as u32);
        write_u64_at(&mut output, 32, requested_xlated_ptr);
        write_u32_at(&mut output, 48, program.owner_uid);
        write_u32_at(&mut output, 52, map_ids.len() as u32);
        write_u64_at(&mut output, 56, requested_map_ptr);
        if let Some(name) = output.get_mut(64..80) {
            name.copy_from_slice(&program.name);
        }
        writer_slice::<u8>(attr.info as usize, output_len)?
            .to_mut()
            .copy_from_slice(&output);
        write_val(attr_pointer + 4, PROG_INFO_SIZE as u32)?;
        return Ok(0);
    }
    if let Some(btf) = file.downcast_ref::<BpfBtf>() {
        const BTF_INFO_SIZE: usize = 32;
        let input_len = attr.info_len as usize;
        let input_prefix = min(input_len, BTF_INFO_SIZE);
        let input = if input_prefix != 0 {
            reader_slice::<u8>(attr.info as usize, input_prefix)?
                .to_ref()
                .to_vec()
        } else {
            Vec::new()
        };
        let requested_size = input
            .get(8..12)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_ne_bytes)
            .unwrap_or(0) as usize;
        let requested_pointer = input
            .get(0..8)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_ne_bytes)
            .unwrap_or(0);
        if requested_pointer != 0 && requested_size != 0 {
            let copied = min(requested_size, btf.bytes.len());
            writer_slice::<u8>(requested_pointer as usize, copied)?
                .to_mut()
                .copy_from_slice(&btf.bytes[..copied]);
        }
        let output_len = min(input_len, BTF_INFO_SIZE);
        let mut output = try_kernel_bytes(output_len)?;
        write_u64_at(&mut output, 0, requested_pointer);
        write_u32_at(&mut output, 8, btf.bytes.len() as u32);
        write_u32_at(&mut output, 12, btf.id);
        writer_slice::<u8>(attr.info as usize, output_len)?
            .to_mut()
            .copy_from_slice(&output);
        write_val(attr_pointer + 4, BTF_INFO_SIZE as u32)?;
        return Ok(0);
    }
    Err(SysError::EINVAL)
}

fn next_object_id(attr_pointer: usize, start: u32, maps: bool) -> Result<isize, SysError> {
    let next = if maps {
        let mut registry = BPF_MAPS.lock();
        registry.retain(|_, weak| weak.strong_count() != 0);
        registry
            .range(start.saturating_add(1)..)
            .find_map(|(id, weak)| weak.upgrade().map(|_| *id))
    } else {
        let mut registry = BPF_PROGRAMS.lock();
        registry.retain(|_, weak| weak.strong_count() != 0);
        registry
            .range(start.saturating_add(1)..)
            .find_map(|(id, weak)| weak.upgrade().map(|_| *id))
    };
    let next = next.ok_or(SysError::ENOENT)?;
    write_val(attr_pointer + 4, next)?;
    Ok(0)
}

fn fd_by_object_id(id: u32, maps: bool, open_flags: u32) -> SysResult {
    if open_flags != 0 {
        return Err(SysError::EINVAL);
    }
    let file: Arc<dyn File> = if maps {
        BPF_MAPS
            .lock()
            .get(&id)
            .and_then(Weak::upgrade)
            .ok_or(SysError::ENOENT)?
    } else {
        BPF_PROGRAMS
            .lock()
            .get(&id)
            .and_then(Weak::upgrade)
            .ok_or(SysError::ENOENT)?
    };
    put_bpf_file(file)
}

fn next_btf_id(attr_pointer: usize, start: u32) -> SysResult {
    let next = {
        let mut registry = BPF_BTFS.lock();
        registry.retain(|_, weak| weak.strong_count() != 0);
        registry
            .range(start.saturating_add(1)..)
            .find_map(|(id, weak)| weak.upgrade().map(|_| *id))
    }
    .ok_or(SysError::ENOENT)?;
    write_val(attr_pointer + 4, next)?;
    Ok(0)
}

fn btf_fd_by_id(id: u32, open_flags: u32) -> SysResult {
    if open_flags != 0 {
        return Err(SysError::EINVAL);
    }
    let object = BPF_BTFS
        .lock()
        .get(&id)
        .and_then(Weak::upgrade)
        .ok_or(SysError::ENOENT)?;
    put_bpf_file(object)
}

fn write_btf_log(attr: &BpfBtfLoadAttr, message: &[u8]) -> Result<(), SysError> {
    if attr.log_level == 0 {
        return Ok(());
    }
    let capacity = attr.log_size as usize;
    let written = min(capacity, message.len().saturating_add(1));
    let output = writer_slice::<u8>(attr.log_buf as usize, written)?;
    let destination = output.to_mut();
    destination.fill(0);
    let amount = min(message.len(), written.saturating_sub(1));
    destination[..amount].copy_from_slice(&message[..amount]);
    Ok(())
}

fn program_test_run(attr_pointer: usize, attr: BpfTestRunAttr) -> SysResult {
    if attr.flags != 0
        || attr.ctx_size_in != 0
        || attr.ctx_size_out != 0
        || attr.ctx_in != 0
        || attr.ctx_out != 0
        || attr.batch_size != 0
        || attr.cpu != 0
    {
        return Err(SysError::EOPNOTSUPP);
    }
    let program = program_from_fd(attr.prog_fd)?;
    let input = if attr.data_size_in == 0 {
        Vec::new()
    } else {
        if attr.data_in == 0 || attr.data_size_in as usize > MAX_BPF_MAP_BYTES {
            return Err(SysError::EFAULT);
        }
        reader_slice::<u8>(attr.data_in as usize, attr.data_size_in as usize)?
            .to_ref()
            .to_vec()
    };
    let repeat = attr.repeat.max(1).min(1_000_000);
    let begin = get_current_time_ns();
    let mut retval = 0usize;
    for _ in 0..repeat {
        retval = program.run_socket_filter(&input);
    }
    let elapsed = get_current_time_ns().saturating_sub(begin);
    let output_len = min(attr.data_size_out as usize, retval.min(input.len()));
    if output_len != 0 {
        if attr.data_out == 0 {
            return Err(SysError::EFAULT);
        }
        writer_slice::<u8>(attr.data_out as usize, output_len)?
            .to_mut()
            .copy_from_slice(&input[..output_len]);
    }
    write_val(attr_pointer + 4, retval as u32)?;
    write_val(attr_pointer + 12, output_len as u32)?;
    write_val(
        attr_pointer + 36,
        (elapsed / repeat as usize).min(u32::MAX as usize) as u32,
    )?;
    Ok(0)
}

fn batch_slot(base: u64, index: usize, stride: usize) -> Result<usize, SysError> {
    if base == 0 {
        return Err(SysError::EFAULT);
    }
    usize::try_from(base)
        .ok()
        .and_then(|base| {
            index
                .checked_mul(stride)
                .and_then(|offset| base.checked_add(offset))
        })
        .ok_or(SysError::EFAULT)
}

fn batch_error(
    attr_pointer: usize,
    attr: &mut BpfBatchAttr,
    completed: usize,
    error: SysError,
) -> SysResult {
    attr.count = completed.min(u32::MAX as usize) as u32;
    write_val(attr_pointer, *attr)?;
    Err(error)
}

fn map_batch(command: usize, attr_pointer: usize, mut attr: BpfBatchAttr) -> SysResult {
    const BPF_MAP_LOOKUP_BATCH: usize = 24;
    const BPF_MAP_LOOKUP_AND_DELETE_BATCH: usize = 25;
    const BPF_MAP_UPDATE_BATCH: usize = 26;
    const BPF_MAP_DELETE_BATCH: usize = 27;
    let mode = attr.elem_flags & !BPF_F_LOCK;
    if attr.flags != 0
        || command == BPF_MAP_UPDATE_BATCH
            && (!matches!(mode, BPF_ANY | BPF_NOEXIST | BPF_EXIST)
                || attr.elem_flags & BPF_F_LOCK != 0)
        || command != BPF_MAP_UPDATE_BATCH && attr.elem_flags != 0
    {
        return Err(SysError::EINVAL);
    }
    let map = map_from_fd(attr.map_fd)?;
    let requested = attr.count as usize;
    if requested
        .checked_mul(map.key_size)
        .filter(|bytes| *bytes <= MAX_BPF_MAP_BYTES)
        .is_none()
        || matches!(
            command,
            BPF_MAP_UPDATE_BATCH | BPF_MAP_LOOKUP_BATCH | BPF_MAP_LOOKUP_AND_DELETE_BATCH
        ) && requested
            .checked_mul(map.user_value_len())
            .filter(|bytes| *bytes <= MAX_BPF_MAP_BYTES)
            .is_none()
    {
        return Err(SysError::E2BIG);
    }
    let mut completed = 0usize;
    match command {
        BPF_MAP_UPDATE_BATCH => {
            for index in 0..requested {
                let result = (|| {
                    let key = reader_slice::<u8>(
                        batch_slot(attr.keys, index, map.key_size)?,
                        map.key_size,
                    )?
                    .to_ref()
                    .to_vec();
                    let value = reader_slice::<u8>(
                        batch_slot(attr.values, index, map.user_value_len())?,
                        map.user_value_len(),
                    )?
                    .to_ref()
                    .to_vec();
                    map.update_bytes(&key, &value, attr.elem_flags, false, 0)
                })();
                if let Err(error) = result {
                    return batch_error(attr_pointer, &mut attr, completed, error);
                }
                completed += 1;
            }
        }
        BPF_MAP_DELETE_BATCH => {
            for index in 0..requested {
                let result = (|| {
                    let key = reader_slice::<u8>(
                        batch_slot(attr.keys, index, map.key_size)?,
                        map.key_size,
                    )?
                    .to_ref()
                    .to_vec();
                    map.delete_key(&key, false)
                })();
                if let Err(error) = result {
                    return batch_error(attr_pointer, &mut attr, completed, error);
                }
                completed += 1;
            }
        }
        BPF_MAP_LOOKUP_BATCH | BPF_MAP_LOOKUP_AND_DELETE_BATCH => {
            let start_key = (attr.in_batch != 0)
                .then(|| {
                    reader_slice::<u8>(attr.in_batch as usize, map.key_size)
                        .map(|view| view.to_ref().to_vec())
                })
                .transpose()?;
            let mut current = start_key;
            while completed < requested {
                let key = match map.next_key_bytes(current.as_deref()) {
                    Ok(key) => key,
                    Err(SysError::ENOENT) => break,
                    Err(error) => return Err(error),
                };
                let result = (|| {
                    let value = map.lookup_bytes(&key, false, 0)?;
                    writer_slice::<u8>(
                        batch_slot(attr.keys, completed, map.key_size)?,
                        map.key_size,
                    )?
                    .to_mut()
                    .copy_from_slice(&key);
                    writer_slice::<u8>(
                        batch_slot(attr.values, completed, map.user_value_len())?,
                        map.user_value_len(),
                    )?
                    .to_mut()
                    .copy_from_slice(&value);
                    if command == BPF_MAP_LOOKUP_AND_DELETE_BATCH {
                        map.delete_key(&key, false)?;
                    }
                    Ok::<(), SysError>(())
                })();
                if let Err(error) = result {
                    return batch_error(attr_pointer, &mut attr, completed, error);
                }
                current = Some(key);
                completed += 1;
            }
            if completed != 0 && attr.out_batch != 0 {
                writer_slice::<u8>(attr.out_batch as usize, map.key_size)?
                    .to_mut()
                    .copy_from_slice(current.as_ref().unwrap());
            }
        }
        _ => unreachable!(),
    }
    attr.count = completed as u32;
    write_val(attr_pointer, attr)?;
    if completed == 0 && requested != 0 && matches!(command, 24 | 25) {
        Err(SysError::ENOENT)
    } else {
        Ok(0)
    }
}

/// Linux `bpf(2)` command dispatcher for the common, fully stateful subset.
pub fn sys_bpf(command: usize, attr_pointer: usize, size: usize) -> SysResult {
    const BPF_MAP_CREATE: usize = 0;
    const BPF_MAP_LOOKUP_ELEM: usize = 1;
    const BPF_MAP_UPDATE_ELEM: usize = 2;
    const BPF_MAP_DELETE_ELEM: usize = 3;
    const BPF_MAP_GET_NEXT_KEY: usize = 4;
    const BPF_PROG_LOAD: usize = 5;
    const BPF_OBJ_PIN: usize = 6;
    const BPF_OBJ_GET: usize = 7;
    const BPF_PROG_ATTACH: usize = 8;
    const BPF_PROG_DETACH: usize = 9;
    const BPF_PROG_TEST_RUN: usize = 10;
    const BPF_PROG_GET_NEXT_ID: usize = 11;
    const BPF_MAP_GET_NEXT_ID: usize = 12;
    const BPF_PROG_GET_FD_BY_ID: usize = 13;
    const BPF_MAP_GET_FD_BY_ID: usize = 14;
    const BPF_OBJ_GET_INFO_BY_FD: usize = 15;
    const BPF_BTF_LOAD: usize = 18;
    const BPF_BTF_GET_FD_BY_ID: usize = 19;
    const BPF_MAP_FREEZE: usize = 22;
    const BPF_BTF_GET_NEXT_ID: usize = 23;
    const BPF_MAP_LOOKUP_BATCH: usize = 24;
    const BPF_MAP_LOOKUP_AND_DELETE_BATCH: usize = 25;
    const BPF_MAP_UPDATE_BATCH: usize = 26;
    const BPF_MAP_DELETE_BATCH: usize = 27;

    match command {
        BPF_MAP_CREATE => {
            let attr = read_attr::<BpfMapCreateAttr>(attr_pointer, size, 20)?;
            put_bpf_file(BpfMap::new(attr)?)
        }
        operation @ (BPF_MAP_LOOKUP_ELEM | BPF_MAP_UPDATE_ELEM | BPF_MAP_DELETE_ELEM
        | BPF_MAP_GET_NEXT_KEY) => {
            let attr = read_attr::<BpfMapElemAttr>(attr_pointer, size, 32)?;
            let map = map_from_fd(attr.map_fd)?;
            match operation {
                BPF_MAP_LOOKUP_ELEM if attr.flags == 0 => map.lookup_user(attr),
                BPF_MAP_UPDATE_ELEM => map.update_user(attr),
                BPF_MAP_DELETE_ELEM if attr.flags == 0 => map.delete_user(attr),
                BPF_MAP_GET_NEXT_KEY if attr.flags == 0 => map.next_key_user(attr),
                _ => Err(SysError::EINVAL),
            }
        }
        BPF_PROG_LOAD => {
            let attr = read_attr::<BpfProgLoadAttr>(attr_pointer, size, 48)?;
            let privileged = current_task().is_some_and(|task| {
                task.euid() == 0
                    || task.has_capability(crate::task::cap::CapSet::Bpf)
                    || task.has_capability(crate::task::cap::CapSet::SysAdmin)
            });
            if !privileged {
                return Err(SysError::EPERM);
            }
            match BpfProgram::load(attr) {
                Ok(program) => {
                    write_verifier_log(&attr, b"RyOS eBPF verifier: program accepted\n")?;
                    put_bpf_file(program)
                }
                Err(error) => {
                    write_verifier_log(&attr, b"RyOS eBPF verifier: program rejected\n")?;
                    Err(error)
                }
            }
        }
        BPF_PROG_TEST_RUN => {
            let attr = read_attr::<BpfTestRunAttr>(attr_pointer, size, 40)?;
            program_test_run(attr_pointer, attr)
        }
        BPF_PROG_GET_NEXT_ID | BPF_MAP_GET_NEXT_ID => {
            let attr = read_attr::<BpfIdAttr>(attr_pointer, size, 12)?;
            if attr.open_flags != 0 {
                return Err(SysError::EINVAL);
            }
            next_object_id(attr_pointer, attr.id, command == BPF_MAP_GET_NEXT_ID)
        }
        BPF_PROG_GET_FD_BY_ID | BPF_MAP_GET_FD_BY_ID => {
            let attr = read_attr::<BpfIdAttr>(attr_pointer, size, 12)?;
            fd_by_object_id(attr.id, command == BPF_MAP_GET_FD_BY_ID, attr.open_flags)
        }
        BPF_OBJ_GET_INFO_BY_FD => {
            let attr = read_attr::<BpfInfoAttr>(attr_pointer, size, 16)?;
            object_info(attr_pointer, attr)
        }
        BPF_MAP_FREEZE => {
            let attr = read_attr::<BpfIdAttr>(attr_pointer, size, 4)?;
            if attr.next_id != 0 || attr.open_flags != 0 {
                return Err(SysError::EINVAL);
            }
            map_from_fd(attr.id)?.freeze()
        }
        operation @ (BPF_MAP_LOOKUP_BATCH
        | BPF_MAP_LOOKUP_AND_DELETE_BATCH
        | BPF_MAP_UPDATE_BATCH
        | BPF_MAP_DELETE_BATCH) => {
            let attr = read_attr::<BpfBatchAttr>(attr_pointer, size, 56)?;
            map_batch(operation, attr_pointer, attr)
        }
        BPF_OBJ_PIN | BPF_OBJ_GET => {
            let attr = read_attr::<BpfObjectAttr>(attr_pointer, size, 16)?;
            bpf_object_pin_get(attr, command == BPF_OBJ_PIN)
        }
        BPF_PROG_ATTACH | BPF_PROG_DETACH => {
            // Socket filters attach through SO_ATTACH_BPF.  cgroup and tracing
            // hook objects are not present, so these commands cannot close.
            Err(SysError::EOPNOTSUPP)
        }
        BPF_BTF_LOAD => {
            let attr = read_attr::<BpfBtfLoadAttr>(attr_pointer, size, 28)?;
            let privileged = current_task().is_some_and(|task| {
                task.euid() == 0
                    || task.has_capability(crate::task::cap::CapSet::Bpf)
                    || task.has_capability(crate::task::cap::CapSet::SysAdmin)
            });
            if !privileged {
                return Err(SysError::EPERM);
            }
            match BpfBtf::load(attr) {
                Ok(object) => {
                    write_btf_log(&attr, b"RyOS BTF verifier: object accepted\n")?;
                    put_bpf_file(object)
                }
                Err(error) => {
                    write_btf_log(&attr, b"RyOS BTF verifier: object rejected\n")?;
                    Err(error)
                }
            }
        }
        BPF_BTF_GET_FD_BY_ID => {
            let attr = read_attr::<BpfIdAttr>(attr_pointer, size, 12)?;
            btf_fd_by_id(attr.id, attr.open_flags)
        }
        BPF_BTF_GET_NEXT_ID => {
            let attr = read_attr::<BpfIdAttr>(attr_pointer, size, 12)?;
            if attr.open_flags != 0 {
                return Err(SysError::EINVAL);
            }
            next_btf_id(attr_pointer, attr.id)
        }
        _ => Err(SysError::EOPNOTSUPP),
    }
}
