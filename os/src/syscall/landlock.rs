//! Landlock filesystem access-control ABI.
//!
//! RyOS advertises Landlock ABI 3: pathname rules, cross-directory REFER,
//! and TRUNCATE are all enforced.  Newer network, scope, audit and device
//! ioctl features are deliberately not advertised until their hooks exist.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use async_trait::async_trait;
use core::mem::size_of;

use crate::{
    fs::{
        vfs::{file::PollEvents, inode::InodeMode, Dentry, File, FileShared, Inode, DCACHE},
        OpenFlags,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::{
        uaccess::{fd_file, read_val, reader_slice, write_val, writer_slice},
        SysError, SysResult,
    },
    task::{
        cap::CapSet,
        current_task,
        fs::{FdFlags, FdInfo},
        task::TaskBlock,
    },
};

pub const LANDLOCK_ABI_VERSION: isize = 3;

pub const ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub const ACCESS_FS_REFER: u64 = 1 << 13;
pub const ACCESS_FS_TRUNCATE: u64 = 1 << 14;

const SUPPORTED_FS_ACCESS: u64 = (1 << 15) - 1;
const FILE_ONLY_ACCESS: u64 =
    ACCESS_FS_EXECUTE | ACCESS_FS_WRITE_FILE | ACCESS_FS_READ_FILE | ACCESS_FS_TRUNCATE;
const RULE_PATH_BENEATH: u32 = 1;
const CREATE_RULESET_VERSION: u32 = 1;
const LSM_ID_LANDLOCK: u64 = 110;
const LSM_ATTR_CURRENT: u32 = 100;
const LSM_FLAG_SINGLE: u32 = 1;
const MAX_LAYERS: usize = 16;

#[derive(Clone)]
struct PathRule {
    anchor: Arc<dyn Inode>,
    directory: bool,
    allowed: u64,
}

/// Immutable policy layer attached to a task after restrict_self().
pub struct LandlockLayer {
    handled: u64,
    rules: Vec<PathRule>,
}

struct RulesetState {
    handled: u64,
    rules: Vec<PathRule>,
}

/// Anonymous ruleset builder fd.  Enforcing it snapshots its current rules;
/// later additions therefore cannot loosen or mutate an existing domain.
pub struct LandlockRulesetFile {
    inner: FileShared,
    state: SpinNoIrqLock<RulesetState>,
}

impl LandlockRulesetFile {
    fn new(handled: u64) -> Arc<Self> {
        let root = {
            let dcache = DCACHE.rlock();
            Arc::clone(dcache.get("/").expect("root dentry must exist"))
        };
        Arc::new(Self {
            inner: FileShared {
                dentry: root,
                offset: core::sync::atomic::AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(OpenFlags::O_RDWR),
            },
            state: SpinNoIrqLock::new(RulesetState {
                handled,
                rules: Vec::new(),
            }),
        })
    }

    fn snapshot(&self) -> Arc<LandlockLayer> {
        let state = self.state.lock();
        Arc::new(LandlockLayer {
            handled: state.handled,
            rules: state.rules.clone(),
        })
    }
}

#[async_trait]
impl File for LandlockRulesetFile {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }
    fn dentry(&self) -> Option<Arc<dyn Dentry>> {
        None
    }
    fn readable(&self) -> bool {
        true
    }
    fn writable(&self) -> bool {
        true
    }
    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }
    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        events & (PollEvents::IN | PollEvents::OUT)
    }
}

struct OpenedFileAccess {
    file: Weak<dyn File>,
    allowed: u64,
}

/// Landlock rights are attached to an open-file description at open time.
/// This preserves pre-sandbox fd usability and follows dup/fork/SCM_RIGHTS
/// because all of them retain the same `Arc<dyn File>`.
static OPENED_FILE_ACCESS: SpinNoIrqLock<Vec<OpenedFileAccess>> = SpinNoIrqLock::new(Vec::new());

fn rule_matches(mut object: Arc<dyn Dentry>, rule: &PathRule) -> bool {
    for _ in 0..4096 {
        if object
            .inode()
            .is_some_and(|inode| Arc::ptr_eq(&inode, &rule.anchor))
        {
            return true;
        }
        if !rule.directory {
            return false;
        }
        let Some(parent) = object.parent() else {
            return false;
        };
        object = parent;
    }
    false
}

fn allowed_by_layer(layer: &LandlockLayer, object: &Arc<dyn Dentry>) -> u64 {
    layer
        .rules
        .iter()
        .filter(|rule| rule_matches(object.clone(), rule))
        .fold(0, |allowed, rule| allowed | rule.allowed)
}

fn denied_by_layer(layer: &LandlockLayer, object: &Arc<dyn Dentry>, access: u64) -> u64 {
    // REFER is intentionally denied by every layer for cross-directory moves,
    // even when omitted from handled_access_fs (Landlock ABI compatibility).
    let handled = layer.handled | (access & ACCESS_FS_REFER);
    let required = access & handled;
    required & !allowed_by_layer(layer, object)
}

/// Check an already resolved object.  A domain is a conjunction of layers;
/// rules inside one layer are a union of all matching ancestors.
pub fn check_path(task: &TaskBlock, object: &Arc<dyn Dentry>, access: u64) -> Result<(), SysError> {
    let domain = task.landlock_domain.lock();
    if domain
        .iter()
        .any(|layer| denied_by_layer(layer, object, access) != 0)
    {
        Err(SysError::EACCES)
    } else {
        Ok(())
    }
}

pub fn check_parent(
    task: &TaskBlock,
    parent: &Arc<dyn Dentry>,
    access: u64,
) -> Result<(), SysError> {
    check_path(task, parent, access)
}

/// Landlock filesystem domains may inspect the namespace they inherited but
/// cannot alter its mount topology.  This prevents bind/remount operations
/// from manufacturing a path that escapes the hierarchy used by the rules.
pub fn check_mount_topology(task: &TaskBlock) -> Result<(), SysError> {
    if task.landlock_domain.lock().is_empty() {
        Ok(())
    } else {
        Err(SysError::EPERM)
    }
}

pub fn is_restricted(task: &TaskBlock) -> bool {
    !task.landlock_domain.lock().is_empty()
}

pub fn make_access(mode: InodeMode) -> u64 {
    match mode.intersection(InodeMode::TYPE_MASK) {
        kind if kind == InodeMode::DIR => ACCESS_FS_MAKE_DIR,
        kind if kind == InodeMode::LINK => ACCESS_FS_MAKE_SYM,
        kind if kind == InodeMode::CHAR => ACCESS_FS_MAKE_CHAR,
        kind if kind == InodeMode::BLOCK => ACCESS_FS_MAKE_BLOCK,
        kind if kind == InodeMode::FIFO => ACCESS_FS_MAKE_FIFO,
        kind if kind == InodeMode::SOCKET => ACCESS_FS_MAKE_SOCK,
        _ => ACCESS_FS_MAKE_REG,
    }
}

pub fn remove_access(mode: InodeMode) -> u64 {
    if mode.intersection(InodeMode::TYPE_MASK) == InodeMode::DIR {
        ACCESS_FS_REMOVE_DIR
    } else {
        ACCESS_FS_REMOVE_FILE
    }
}

pub fn open_access(flags: OpenFlags, mode: InodeMode) -> u64 {
    if flags.contains(OpenFlags::O_PATH) {
        return 0;
    }
    if mode.intersection(InodeMode::TYPE_MASK) == InodeMode::DIR {
        return ACCESS_FS_READ_DIR;
    }
    let mut access = 0;
    if flags.readable() {
        access |= ACCESS_FS_READ_FILE;
    }
    if flags.writable() {
        access |= ACCESS_FS_WRITE_FILE;
    }
    if flags.contains(OpenFlags::O_TRUNC) {
        access |= ACCESS_FS_TRUNCATE;
    }
    access
}

pub fn record_open(task: &TaskBlock, object: &Arc<dyn Dentry>, file: &Arc<dyn File>) {
    let domain = task.landlock_domain.lock();
    if domain.is_empty() {
        return;
    }
    let allowed = domain.iter().fold(SUPPORTED_FS_ACCESS, |rights, layer| {
        rights & (allowed_by_layer(layer, object) | !layer.handled)
    });
    drop(domain);
    let mut records = OPENED_FILE_ACCESS.lock();
    records.retain(|entry| entry.file.strong_count() != 0);
    records.push(OpenedFileAccess {
        file: Arc::downgrade(file),
        allowed,
    });
}

pub fn check_opened_file(file: &Arc<dyn File>, access: u64) -> Result<(), SysError> {
    let needle = Arc::downgrade(file);
    let mut records = OPENED_FILE_ACCESS.lock();
    let mut allowed: Option<u64> = None;
    records.retain(|entry| {
        if entry.file.strong_count() == 0 {
            return false;
        }
        if Weak::ptr_eq(&entry.file, &needle) {
            allowed = Some(allowed.map_or(entry.allowed, |mask| mask & entry.allowed));
        }
        true
    });
    match allowed {
        Some(mask) if access & !mask != 0 => Err(SysError::EACCES),
        _ => Ok(()),
    }
}

/// Enforce rename/link rights for both parents and Landlock's no-rights-gain
/// invariant.  EACCES is deliberately returned before EXDEV.
pub fn check_refer(
    task: &TaskBlock,
    object: &Arc<dyn Dentry>,
    old_parent: &Arc<dyn Dentry>,
    new_parent: &Arc<dyn Dentry>,
    remove: bool,
) -> Result<(), SysError> {
    let mode = object.inode().ok_or(SysError::ENOENT)?.inode_type();
    if remove {
        check_parent(task, old_parent, remove_access(mode))?;
    }
    check_parent(task, new_parent, make_access(mode))?;
    if Arc::ptr_eq(old_parent, new_parent) {
        return Ok(());
    }

    let domain = task.landlock_domain.lock();
    for layer in domain.iter() {
        if denied_by_layer(layer, old_parent, ACCESS_FS_REFER) != 0
            || denied_by_layer(layer, new_parent, ACCESS_FS_REFER) != 0
        {
            return Err(SysError::EACCES);
        }
    }
    for layer in domain.iter() {
        let source = allowed_by_layer(layer, object) & layer.handled;
        // Rules attached to the moved inode travel with it; destination
        // ancestry is the only source of newly gained rights.
        let object_inode = object.inode().ok_or(SysError::ENOENT)?;
        let retained = layer
            .rules
            .iter()
            .filter(|rule| Arc::ptr_eq(&rule.anchor, &object_inode))
            .fold(0, |rights, rule| rights | rule.allowed);
        let destination = (allowed_by_layer(layer, new_parent) | retained) & layer.handled;
        if destination & !source != 0 {
            return Err(SysError::EXDEV);
        }
    }
    Ok(())
}

fn copy_u64_prefix(pointer: usize, size: usize) -> Result<u64, SysError> {
    if pointer == 0 {
        return Err(SysError::EFAULT);
    }
    if size < 8 {
        return Err(SysError::EINVAL);
    }
    if size > crate::config::PAGE_SIZE {
        return Err(SysError::E2BIG);
    }
    let bytes = reader_slice::<u8>(pointer, size)?;
    let bytes = bytes.to_ref();
    if bytes[8..].iter().any(|byte| *byte != 0) {
        return Err(SysError::E2BIG);
    }
    Ok(u64::from_ne_bytes(bytes[..8].try_into().unwrap()))
}

pub fn sys_landlock_create_ruleset(attr: usize, size: usize, flags: u32) -> SysResult {
    if flags != 0 {
        if attr != 0 || size != 0 || flags != CREATE_RULESET_VERSION {
            return Err(SysError::EINVAL);
        }
        return Ok(LANDLOCK_ABI_VERSION);
    }
    let handled = copy_u64_prefix(attr, size)?;
    if handled & !SUPPORTED_FS_ACCESS != 0 {
        return Err(SysError::EINVAL);
    }
    if handled == 0 {
        return Err(SysError::ENOMSG);
    }

    let task = current_task().ok_or(SysError::ESRCH)?;
    let mut pending = Some(FdInfo::new(
        LandlockRulesetFile::new(handled),
        FdFlags::CLOEXEC,
    ));
    let fd = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
    drop(pending);
    fd.map(|value| value as isize)
}

fn read_path_beneath(pointer: usize) -> Result<(u64, i32), SysError> {
    let bytes = reader_slice::<u8>(pointer, 12)?;
    let bytes = bytes.to_ref();
    let allowed = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
    let parent_fd = i32::from_ne_bytes(bytes[8..12].try_into().unwrap());
    Ok((allowed, parent_fd))
}

pub fn sys_landlock_add_rule(
    ruleset_fd: usize,
    rule_type: u32,
    rule_attr: usize,
    flags: u32,
) -> SysResult {
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let ruleset = fd_file(ruleset_fd)?
        .downcast_arc::<LandlockRulesetFile>()
        .map_err(|_| SysError::EBADFD)?;
    if rule_type != RULE_PATH_BENEATH {
        return Err(SysError::EINVAL);
    }
    let (allowed, parent_fd) = read_path_beneath(rule_attr)?;
    if allowed == 0 {
        return Err(SysError::ENOMSG);
    }
    let handled = ruleset.state.lock().handled;
    if allowed & !handled != 0 {
        return Err(SysError::EINVAL);
    }
    let parent_fd = usize::try_from(parent_fd).map_err(|_| SysError::EBADF)?;
    let parent_file = fd_file(parent_fd)?;
    if parent_file.downcast_ref::<LandlockRulesetFile>().is_some() {
        return Err(SysError::EBADFD);
    }
    let anchor_dentry = parent_file.dentry().ok_or(SysError::EBADFD)?;
    let anchor = anchor_dentry.inode().ok_or(SysError::EBADFD)?;
    let mode = anchor.inode_type();
    if mode.intersection(InodeMode::TYPE_MASK) != InodeMode::DIR && allowed & !FILE_ONLY_ACCESS != 0
    {
        return Err(SysError::EINVAL);
    }
    ruleset.state.lock().rules.push(PathRule {
        anchor,
        directory: mode.intersection(InodeMode::TYPE_MASK) == InodeMode::DIR,
        allowed,
    });
    Ok(0)
}

pub fn sys_landlock_restrict_self(ruleset_fd: usize, flags: u32) -> SysResult {
    let task = current_task().ok_or(SysError::ESRCH)?;
    if !task
        .no_new_privs
        .load(core::sync::atomic::Ordering::Acquire)
        && !task.has_capability(CapSet::SysAdmin)
    {
        return Err(SysError::EPERM);
    }
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let ruleset = fd_file(ruleset_fd)?
        .downcast_arc::<LandlockRulesetFile>()
        .map_err(|_| SysError::EBADFD)?;
    let layer = ruleset.snapshot();
    let mut domain = task.landlock_domain.lock();
    if domain.len() >= MAX_LAYERS {
        return Err(SysError::E2BIG);
    }
    domain.push(layer);
    Ok(0)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LsmContextHeader {
    id: u64,
    flags: u64,
    len: u64,
    ctx_len: u64,
}

pub fn sys_lsm_list_modules(ids: usize, size_ptr: usize, flags: u32) -> SysResult {
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let available = read_val::<u32>(size_ptr)? as usize;
    write_val(size_ptr, size_of::<u64>() as u32)?;
    if available < size_of::<u64>() {
        return Err(SysError::E2BIG);
    }
    write_val(ids, LSM_ID_LANDLOCK)?;
    Ok(1)
}

pub fn sys_lsm_get_self_attr(attr: u32, context: usize, size_ptr: usize, flags: u32) -> SysResult {
    if attr != LSM_ATTR_CURRENT || flags & !LSM_FLAG_SINGLE != 0 {
        return Err(SysError::EINVAL);
    }
    let task = current_task().ok_or(SysError::ESRCH)?;
    let layers = task.landlock_domain.lock().len();
    if layers == 0 {
        write_val(size_ptr, 0u32)?;
        return Ok(0);
    }
    let text = alloc::format!("landlock:abi={}:layers={}\0", LANDLOCK_ABI_VERSION, layers);
    let required = size_of::<LsmContextHeader>() + text.len();
    let available = read_val::<u32>(size_ptr)? as usize;
    if flags == LSM_FLAG_SINGLE && context != 0 {
        let requested = read_val::<u64>(context)?;
        if requested != LSM_ID_LANDLOCK {
            write_val(size_ptr, 0u32)?;
            return Ok(0);
        }
    }
    write_val(size_ptr, required as u32)?;
    if context == 0 || available < required {
        return Err(SysError::E2BIG);
    }
    let header = LsmContextHeader {
        id: LSM_ID_LANDLOCK,
        flags: 0,
        len: required as u64,
        ctx_len: text.len() as u64,
    };
    write_val(context, header)?;
    writer_slice::<u8>(context + size_of::<LsmContextHeader>(), text.len())?
        .to_mut()
        .copy_from_slice(text.as_bytes());
    Ok(1)
}

pub fn sys_lsm_set_self_attr(_attr: u32, _context: usize, _size: u32, flags: u32) -> SysResult {
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    // Landlock policies are intentionally append-only and are configured via
    // landlock_restrict_self(), not a mutable textual LSM context.
    Err(SysError::EOPNOTSUPP)
}
