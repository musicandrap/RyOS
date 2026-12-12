use core::{
    sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
    task::Waker,
};

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use async_trait::async_trait;

use crate::{
    fs::{
        tmpfs::{
            dentry::TmpDentry,
            file::TmpFile,
            inode::{EmptyFile, TmpInode, TmpSysInode},
        },
        vfs::dentry::global_find_dentry,
        vfs::{
            file::{File, FileShared, PollEvents},
            inode::InodeMode,
            Dentry, Inode,
        },
        AtFlags, OpenFlags,
    },
    signal::{LinuxSigInfo, SigInfo, SigSet},
    sync::mutex::{SpinLock, SpinNoIrqLock},
    syscall::{SysError, SysResult},
    task::{
        current_task,
        fs::{FdFlags, FdInfo},
        manager::TASK_MANAGER,
        task::TaskBlock,
    },
};

use super::uaccess::{
    fd_downcast, fd_file, read_val, reader_slice, try_kernel_bytes, writer_slice,
};

static INOTIFY_INSTANCES: SpinNoIrqLock<Vec<Weak<InotifyFile>>> = SpinNoIrqLock::new(Vec::new());
static INOTIFY_INSTANCE_COUNT: AtomicUsize = AtomicUsize::new(0);
static FANOTIFY_INSTANCES: SpinNoIrqLock<Vec<Weak<FanotifyFile>>> = SpinNoIrqLock::new(Vec::new());
static FANOTIFY_INSTANCE_COUNT: AtomicUsize = AtomicUsize::new(0);
static PIDFD_INSTANCES: SpinNoIrqLock<Vec<Weak<PidFd>>> = SpinNoIrqLock::new(Vec::new());

const IN_ACCESS: u32 = 0x0000_0001;
pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_ATTRIB: u32 = 0x0000_0004;
const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
const IN_CLOSE_WRITE: u32 = 0x0000_0008;
const IN_OPEN: u32 = 0x0000_0020;
pub const IN_MOVED_FROM: u32 = 0x0000_0040;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
pub const IN_DELETE: u32 = 0x0000_0200;
pub const IN_DELETE_SELF: u32 = 0x0000_0400;
pub const IN_MOVE_SELF: u32 = 0x0000_0800;
const IN_UNMOUNT: u32 = 0x0000_2000;
const IN_Q_OVERFLOW: u32 = 0x0000_4000;
const IN_IGNORED: u32 = 0x0000_8000;
const IN_CLOSE: u32 = IN_CLOSE_WRITE | IN_CLOSE_NOWRITE;
const IN_MOVE: u32 = IN_MOVED_FROM | IN_MOVED_TO;
const IN_ALL_EVENTS: u32 = IN_ACCESS
    | IN_MODIFY
    | IN_ATTRIB
    | IN_CLOSE
    | IN_OPEN
    | IN_MOVE
    | IN_CREATE
    | IN_DELETE
    | IN_DELETE_SELF
    | IN_MOVE_SELF;
const IN_ONLYDIR: u32 = 0x0100_0000;
const IN_DONT_FOLLOW: u32 = 0x0200_0000;
const IN_EXCL_UNLINK: u32 = 0x0400_0000;
const IN_MASK_CREATE: u32 = 0x1000_0000;
const IN_MASK_ADD: u32 = 0x2000_0000;
const IN_ISDIR: u32 = 0x4000_0000;
const IN_ONESHOT: u32 = 0x8000_0000;
const IN_WATCH_FLAGS: u32 =
    IN_ONLYDIR | IN_DONT_FOLLOW | IN_EXCL_UNLINK | IN_MASK_CREATE | IN_MASK_ADD | IN_ONESHOT;
const INOTIFY_DEFAULT_QUEUE_LIMIT: usize = 16_384;

static INOTIFY_RENAME_COOKIE: AtomicUsize = AtomicUsize::new(1);

struct InotifyWatch {
    ino: usize,
    path: String,
    mask: u32,
    is_dir: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct InotifyEvent {
    wd: i32,
    mask: u32,
    cookie: u32,
    name: Vec<u8>,
}

impl InotifyEvent {
    fn encoded_len(&self) -> usize {
        16 + self.name.len()
    }

    fn encode_into(&self, output: &mut [u8]) {
        output[0..4].copy_from_slice(&self.wd.to_ne_bytes());
        output[4..8].copy_from_slice(&self.mask.to_ne_bytes());
        output[8..12].copy_from_slice(&self.cookie.to_ne_bytes());
        output[12..16].copy_from_slice(&(self.name.len() as u32).to_ne_bytes());
        output[16..16 + self.name.len()].copy_from_slice(&self.name);
    }

    fn new(wd: i32, mask: u32, cookie: u32, name: Option<&str>) -> Self {
        let name = name.map_or_else(Vec::new, |name| {
            let unpadded = name.len().saturating_add(1);
            let padded = (unpadded + 3) & !3;
            let mut bytes = vec![0; padded];
            bytes[..name.len()].copy_from_slice(name.as_bytes());
            bytes
        });
        Self {
            wd,
            mask,
            cookie,
            name,
        }
    }
}

/// Linux inotify open-file description.  Watches bind to inode identity rather
/// than a pathname string, so rename does not silently detach a watch.  The
/// byte ABI is materialised only while reading, which guarantees that a read
/// never splits `struct inotify_event` or its padded name field.
pub struct InotifyFile {
    inner: FileShared,
    next_wd: AtomicUsize,
    watches: SpinNoIrqLock<BTreeMap<i32, InotifyWatch>>,
    events: SpinNoIrqLock<VecDeque<InotifyEvent>>,
    event_epoch: AtomicUsize,
    event_waiters: SpinNoIrqLock<Vec<Waker>>,
}

impl InotifyFile {
    fn new(flags: OpenFlags) -> Arc<Self> {
        let file = Arc::new(Self {
            inner: FileShared {
                dentry: empty_tmp_dentry("inotify"),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(flags),
            },
            next_wd: AtomicUsize::new(1),
            watches: SpinNoIrqLock::new(BTreeMap::new()),
            events: SpinNoIrqLock::new(VecDeque::new()),
            event_epoch: AtomicUsize::new(0),
            event_waiters: SpinNoIrqLock::new(Vec::new()),
        });
        INOTIFY_INSTANCES.lock().push(Arc::downgrade(&file));
        INOTIFY_INSTANCE_COUNT.fetch_add(1, Ordering::Release);
        file
    }

    fn add_watch(
        &self,
        ino: usize,
        path: String,
        is_dir: bool,
        mask: u32,
    ) -> Result<i32, SysError> {
        if mask & IN_ALL_EVENTS == 0 || mask & !(IN_ALL_EVENTS | IN_WATCH_FLAGS) != 0 {
            return Err(SysError::EINVAL);
        }
        if mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0 {
            return Err(SysError::EINVAL);
        }
        let mut watches = self.watches.lock();
        if let Some((&wd, watch)) = watches.iter_mut().find(|(_, watch)| watch.ino == ino) {
            if mask & IN_MASK_CREATE != 0 {
                return Err(SysError::EEXIST);
            }
            let event_mask = mask & IN_ALL_EVENTS;
            let persistent_flags = mask & (IN_EXCL_UNLINK | IN_ONESHOT);
            if mask & IN_MASK_ADD != 0 {
                watch.mask |= event_mask | persistent_flags;
            } else {
                watch.mask = event_mask | persistent_flags;
            }
            watch.path = path;
            watch.is_dir = is_dir;
            return Ok(wd);
        }
        let wd = self.next_wd.fetch_add(1, Ordering::Relaxed) as i32;
        if wd <= 0 {
            return Err(SysError::ENOSPC);
        }
        watches.insert(
            wd,
            InotifyWatch {
                ino,
                path,
                mask: mask & (IN_ALL_EVENTS | IN_EXCL_UNLINK | IN_ONESHOT),
                is_dir,
            },
        );
        Ok(wd)
    }

    fn remove_watch(&self, wd: i32) -> Result<(), SysError> {
        if self.watches.lock().remove(&wd).is_none() {
            return Err(SysError::EINVAL);
        }
        self.push_event(InotifyEvent::new(wd, IN_IGNORED, 0, None));
        Ok(())
    }

    fn push_event(&self, event: InotifyEvent) {
        let mut events = self.events.lock();
        let was_empty = events.is_empty();
        // Linux coalesces consecutive identical unread events.  IGNORED is a
        // lifetime boundary and must remain visible even after a same-looking
        // event from an earlier watch descriptor generation.
        if event.mask != IN_IGNORED && events.back().is_some_and(|tail| tail == &event) {
            return;
        }
        if events.len() >= INOTIFY_DEFAULT_QUEUE_LIMIT {
            if !events.back().is_some_and(|tail| tail.mask == IN_Q_OVERFLOW) {
                events.push_back(InotifyEvent::new(-1, IN_Q_OVERFLOW, 0, None));
                if was_empty {
                    self.event_epoch.fetch_add(1, Ordering::Release);
                }
            }
            drop(events);
            self.wake_readers();
            return;
        }
        events.push_back(event);
        if was_empty {
            self.event_epoch.fetch_add(1, Ordering::Release);
        }
        drop(events);
        self.wake_readers();
    }

    fn register_reader(&self, waker: &Waker) {
        let mut waiters = self.event_waiters.lock();
        if !waiters.iter().any(|registered| registered.will_wake(waker)) {
            waiters.push(waker.clone());
        }
    }

    fn wake_readers(&self) {
        let waiters = core::mem::take(&mut *self.event_waiters.lock());
        for waiter in waiters {
            waiter.wake();
        }
    }

    fn notify(
        &self,
        ino: usize,
        parent_ino: Option<usize>,
        name: Option<&str>,
        is_dir: bool,
        event_mask: u32,
        cookie: u32,
        unlinked: bool,
    ) {
        let matched: Vec<(i32, u32, bool, Option<String>)> = self
            .watches
            .lock()
            .iter()
            .filter_map(|(&wd, watch)| {
                let direct = watch.ino == ino;
                let child = parent_ino == Some(watch.ino)
                    && watch.is_dir
                    && !(unlinked && watch.mask & IN_EXCL_UNLINK != 0);
                if !direct && !child || watch.mask & event_mask == 0 {
                    return None;
                }
                Some((
                    wd,
                    event_mask | if is_dir { IN_ISDIR } else { 0 },
                    watch.mask & IN_ONESHOT != 0,
                    child.then(|| name.unwrap_or("").to_string()),
                ))
            })
            .collect();
        for (wd, mask, oneshot, event_name) in matched {
            self.push_event(InotifyEvent::new(wd, mask, cookie, event_name.as_deref()));
            if oneshot && self.watches.lock().remove(&wd).is_some() {
                self.push_event(InotifyEvent::new(wd, IN_IGNORED, 0, None));
            }
        }
    }

    fn notify_child(
        &self,
        parent_ino: usize,
        name: &str,
        is_dir: bool,
        event_mask: u32,
        cookie: u32,
    ) {
        let matched: Vec<(i32, bool)> = self
            .watches
            .lock()
            .iter()
            .filter(|(_, watch)| {
                watch.ino == parent_ino && watch.is_dir && watch.mask & event_mask != 0
            })
            .map(|(&wd, watch)| (wd, watch.mask & IN_ONESHOT != 0))
            .collect();
        for (wd, oneshot) in matched {
            self.push_event(InotifyEvent::new(
                wd,
                event_mask | if is_dir { IN_ISDIR } else { 0 },
                cookie,
                Some(name),
            ));
            if oneshot && self.watches.lock().remove(&wd).is_some() {
                self.push_event(InotifyEvent::new(wd, IN_IGNORED, 0, None));
            }
        }
    }

    fn notify_self_lifetime(
        &self,
        ino: usize,
        is_dir: bool,
        event_mask: u32,
        replacement_path: Option<&str>,
        remove: bool,
    ) {
        let matched: Vec<(i32, bool, bool)> = {
            let mut watches = self.watches.lock();
            let matched = watches
                .iter()
                .filter(|(_, watch)| watch.ino == ino)
                .map(|(&wd, watch)| {
                    let subscribed = watch.mask & event_mask != 0;
                    (
                        wd,
                        subscribed,
                        remove || subscribed && watch.mask & IN_ONESHOT != 0,
                    )
                })
                .collect::<Vec<_>>();
            if let Some(path) = replacement_path {
                for watch in watches.values_mut().filter(|watch| watch.ino == ino) {
                    watch.path = path.to_string();
                }
            }
            for (wd, _, retire) in &matched {
                if *retire {
                    watches.remove(wd);
                }
            }
            matched
        };
        for (wd, subscribed, retired) in matched {
            if subscribed {
                self.push_event(InotifyEvent::new(
                    wd,
                    event_mask | if is_dir { IN_ISDIR } else { 0 },
                    0,
                    None,
                ));
            }
            if retired {
                self.push_event(InotifyEvent::new(wd, IN_IGNORED, 0, None));
            }
        }
    }

    fn notify_unmount(&self, mount_path: &str) {
        let prefix = if mount_path == "/" {
            "/".to_string()
        } else {
            mount_path.to_string() + "/"
        };
        let retired: Vec<(i32, bool)> = {
            let mut watches = self.watches.lock();
            let retired = watches
                .iter()
                .filter(|(_, watch)| watch.path == mount_path || watch.path.starts_with(&prefix))
                .map(|(&wd, watch)| (wd, watch.is_dir))
                .collect::<Vec<_>>();
            for (wd, _) in &retired {
                watches.remove(wd);
            }
            retired
        };
        for (wd, is_dir) in retired {
            self.push_event(InotifyEvent::new(
                wd,
                IN_UNMOUNT | if is_dir { IN_ISDIR } else { 0 },
                0,
                None,
            ));
            self.push_event(InotifyEvent::new(wd, IN_IGNORED, 0, None));
        }
    }

    fn rename_path_prefix(&self, old_path: &str, new_path: &str) {
        let old_prefix = old_path.to_string() + "/";
        let mut watches = self.watches.lock();
        for watch in watches.values_mut() {
            if watch.path == old_path {
                watch.path = new_path.to_string();
            } else if let Some(suffix) = watch.path.strip_prefix(&old_prefix) {
                watch.path = new_path.to_string() + "/" + suffix;
            }
        }
    }
}

impl Drop for InotifyFile {
    fn drop(&mut self) {
        INOTIFY_INSTANCE_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

#[async_trait]
impl File for InotifyFile {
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
        if buf.len() < 16 {
            return Err(SysError::EINVAL);
        }
        loop {
            {
                let mut events = self.events.lock();
                if !events.is_empty() {
                    let first_len = events
                        .front()
                        .expect("non-empty inotify queue")
                        .encoded_len();
                    if first_len > buf.len() {
                        return Err(SysError::EINVAL);
                    }
                    let mut amount = 0;
                    while let Some(event) = events.front() {
                        let len = event.encoded_len();
                        if amount + len > buf.len() {
                            break;
                        }
                        event.encode_into(&mut buf[amount..amount + len]);
                        amount += len;
                        events.pop_front();
                    }
                    return Ok(amount);
                }
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            if current_task().is_some_and(|task| task.exit_requested()) {
                return Err(SysError::EINTR);
            }
            let waker = crate::utils::async_utils::get_waker().await;
            self.register_reader(&waker);
            if !self.events.lock().is_empty() {
                continue;
            }
            if crate::task::signal::interruptible_await(crate::utils::async_utils::suspend_now())
                .await
                .is_err()
            {
                return Err(SysError::EINTR);
            }
        }
    }

    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EBADF)
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> SysResult {
        const FIONREAD: usize = 0x541b;
        if cmd != FIONREAD {
            return Err(SysError::ENOTTY);
        }
        let bytes = self
            .events
            .lock()
            .iter()
            .fold(0usize, |total, event| {
                total.saturating_add(event.encoded_len())
            })
            .min(i32::MAX as usize) as i32;
        crate::syscall::uaccess::write_val::<i32>(arg, bytes)?;
        Ok(0)
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if events.contains(PollEvents::IN) && self.readable() {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        if events.contains(PollEvents::IN) {
            self.register_reader(waker);
        }
        self.base_poll(events).await
    }

    fn readiness_epoch(&self) -> usize {
        self.event_epoch.load(Ordering::Acquire)
    }
}

/// 文件写入/关闭路径调用的低成本发布点。未创建 inotify 实例时只有一次
/// Acquire load；现场编译基线不会为不存在的观察者承担全局锁开销。
fn inotify_instances() -> Vec<Arc<InotifyFile>> {
    if INOTIFY_INSTANCE_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    {
        let mut registry = INOTIFY_INSTANCES.lock();
        registry.retain(|weak| weak.strong_count() != 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    }
}

pub fn next_inotify_rename_cookie() -> u32 {
    loop {
        let value = INOTIFY_RENAME_COOKIE.fetch_add(1, Ordering::Relaxed) as u32;
        if value != 0 {
            return value;
        }
    }
}

pub fn notify_inotify_at(
    path: &str,
    ino: usize,
    parent_ino: Option<usize>,
    is_dir: bool,
    mask: u32,
    cookie: u32,
) {
    let name = path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("");
    for instance in inotify_instances() {
        instance.notify(ino, parent_ino, Some(name), is_dir, mask, cookie, false);
    }
}

pub fn notify_inotify_dentry(dentry: &Arc<dyn Dentry>, mask: u32) {
    let Some(inode) = dentry.inode() else {
        return;
    };
    let path = dentry.path();
    let name = path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("");
    let parent_ino = dentry
        .parent()
        .and_then(|parent| parent.inode())
        .map(|parent| parent.inode_inner().ino);
    for instance in inotify_instances() {
        instance.notify(
            inode.inode_inner().ino,
            parent_ino,
            Some(name),
            inode.inode_type().is_dir(),
            mask,
            0,
            dentry.is_disconnected(),
        );
    }
}

pub fn notify_inotify_child(parent_ino: usize, name: &str, is_dir: bool, mask: u32, cookie: u32) {
    for instance in inotify_instances() {
        instance.notify_child(parent_ino, name, is_dir, mask, cookie);
    }
}

pub fn notify_inotify_self_lifetime(
    ino: usize,
    is_dir: bool,
    mask: u32,
    replacement_path: Option<&str>,
    remove: bool,
) {
    for instance in inotify_instances() {
        instance.notify_self_lifetime(ino, is_dir, mask, replacement_path, remove);
    }
}

pub fn notify_inotify_unmount(path: &str) {
    for instance in inotify_instances() {
        instance.notify_unmount(path);
    }
}

pub fn notify_inotify_rename_tree(old_path: &str, new_path: &str) {
    for instance in inotify_instances() {
        instance.rename_path_prefix(old_path, new_path);
    }
}

fn notify_inotify_file(file: &Arc<dyn File>, mask: u32) {
    if INOTIFY_INSTANCE_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let Some(dentry) = file.dentry() else {
        return;
    };
    let Some(inode) = dentry.inode() else {
        return;
    };
    let path = dentry.path();
    let name = path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("");
    let parent_ino = dentry
        .parent()
        .and_then(|parent| parent.inode())
        .map(|parent| parent.inode_inner().ino);
    for instance in inotify_instances() {
        instance.notify(
            inode.inode_inner().ino,
            parent_ino,
            Some(name),
            inode.inode_type().is_dir(),
            mask,
            0,
            dentry.is_disconnected(),
        );
    }
}

pub fn notify_inotify_modified(file: &Arc<dyn File>) {
    notify_inotify_file(file, IN_MODIFY);
}

pub fn notify_inotify_accessed(file: &Arc<dyn File>) {
    notify_inotify_file(file, IN_ACCESS);
}

pub fn notify_inotify_opened(file: &Arc<dyn File>) {
    if file.flags().contains(OpenFlags::O_PATH) {
        return;
    }
    notify_inotify_file(file, IN_OPEN);
}

pub fn notify_inotify_file_created(file: &Arc<dyn File>) {
    let Some(dentry) = file.dentry() else {
        return;
    };
    let Some(inode) = dentry.inode() else {
        return;
    };
    let Some(parent_ino) = dentry
        .parent()
        .and_then(|parent| parent.inode())
        .map(|parent| parent.inode_inner().ino)
    else {
        return;
    };
    notify_inotify_child(
        parent_ino,
        &dentry.name(),
        inode.inode_type().is_dir(),
        IN_CREATE,
        0,
    );
}

pub fn notify_inotify_attrib(file: &Arc<dyn File>) {
    notify_inotify_file(file, IN_ATTRIB);
}

pub fn notify_inotify_close(file: &Arc<dyn File>) {
    if INOTIFY_INSTANCE_COUNT.load(Ordering::Relaxed) == 0
        || file.flags().contains(OpenFlags::O_PATH)
    {
        return;
    }
    // inotify close events belong to the open-file description, not an fd
    // number. A dup/fork peer still naming the same Arc keeps it open.
    if TASK_MANAGER.tasks_group().iter().any(|task| {
        task.with_fd_table(|table| {
            table
                .fd_table
                .iter()
                .flatten()
                .any(|entry| Arc::ptr_eq(&entry.file, file))
        })
    }) {
        return;
    }
    notify_inotify_file(
        file,
        if file.flags().writable() {
            IN_CLOSE_WRITE
        } else {
            IN_CLOSE_NOWRITE
        },
    );
}

pub const FAN_ACCESS: u64 = 0x0000_0001;
pub const FAN_MODIFY: u64 = 0x0000_0002;
pub const FAN_CLOSE_WRITE: u64 = 0x0000_0008;
pub const FAN_CLOSE_NOWRITE: u64 = 0x0000_0010;
pub const FAN_OPEN: u64 = 0x0000_0020;
pub const FAN_MOVED_FROM: u64 = 0x0000_0040;
pub const FAN_MOVED_TO: u64 = 0x0000_0080;
pub const FAN_CREATE: u64 = 0x0000_0100;
pub const FAN_DELETE: u64 = 0x0000_0200;
pub const FAN_DELETE_SELF: u64 = 0x0000_0400;
pub const FAN_MOVE_SELF: u64 = 0x0000_0800;
pub const FAN_OPEN_EXEC: u64 = 0x0000_1000;
pub const FAN_Q_OVERFLOW: u64 = 0x0000_4000;
pub const FAN_OPEN_PERM: u64 = 0x0001_0000;
pub const FAN_ACCESS_PERM: u64 = 0x0002_0000;
pub const FAN_OPEN_EXEC_PERM: u64 = 0x0004_0000;
pub const FAN_EVENT_ON_CHILD: u64 = 0x0800_0000;
pub const FAN_ONDIR: u64 = 0x4000_0000;

const FANOTIFY_METADATA_VERSION: u8 = 3;
const FANOTIFY_METADATA_LEN: usize = 24;
const FANOTIFY_DEFAULT_QUEUE_LIMIT: usize = 16_384;
const FAN_MARK_MOUNT: u32 = 0x0000_0010;
const FAN_MARK_IGNORED_MASK: u32 = 0x0000_0020;
const FAN_MARK_IGNORED_SURV_MODIFY: u32 = 0x0000_0040;
const FAN_MARK_FILESYSTEM: u32 = 0x0000_0100;
const FAN_MARK_IGNORE: u32 = 0x0000_0400;
const FAN_REPORT_FID: u32 = 0x0000_0200;
const FAN_REPORT_DIR_FID: u32 = 0x0000_0400;
const FAN_REPORT_NAME: u32 = 0x0000_0800;
const FAN_REPORT_PIDFD: u32 = 0x0000_0080;
const FAN_REPORT_TID: u32 = 0x0000_0100;
const FAN_DIRENT_EVENTS: u64 = FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO;

#[derive(Clone)]
struct FanotifyMark {
    ino: usize,
    path: String,
    mask: u64,
    ignored_mask: u64,
    flags: u32,
}

#[derive(Clone)]
struct FanotifyEvent {
    mask: u64,
    file: Option<Arc<dyn File>>,
    ino: usize,
    parent_ino: Option<usize>,
    path: String,
    pid: i32,
    permission: Option<Arc<FanotifyPermission>>,
}

struct FanotifyPermission {
    decision: AtomicI32,
    waker: crate::net::waker::WakerCell,
}

struct PreparedFanotifyEvent {
    event: FanotifyEvent,
    event_fd_slot: Option<usize>,
    pidfd_slot: Option<usize>,
}

/// One fanotify group/open-file-description.  Marks and queued events are
/// deliberately owned by this object, so dup/fork share the group while the
/// final close drops all marks and pending events atomically.
pub struct FanotifyFile {
    inner: FileShared,
    init_flags: u32,
    event_flags: u32,
    marks: SpinNoIrqLock<BTreeMap<usize, FanotifyMark>>,
    events: SpinNoIrqLock<VecDeque<FanotifyEvent>>,
    pending_permissions: SpinNoIrqLock<BTreeMap<i32, Arc<FanotifyPermission>>>,
    /// Serialize the synchronous dequeue transaction without carrying a spin
    /// guard across an async suspension point.  Producers only append to the
    /// queue and therefore remain independent from this gate.
    // Reads may allocate, reserve descriptors and encode a large batch.  This
    // gate deliberately keeps interrupts enabled; the shorter queue/pending
    // mutations retain their own IRQ-safe locks.
    read_gate: SpinLock<()>,
    event_waker: crate::net::waker::WakerCell,
}

impl FanotifyFile {
    pub fn new(init_flags: u32, event_flags: u32, file_flags: OpenFlags) -> Arc<Self> {
        let file = Arc::new(Self {
            inner: FileShared {
                dentry: empty_tmp_dentry("fanotify"),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(file_flags),
            },
            init_flags,
            event_flags,
            marks: SpinNoIrqLock::new(BTreeMap::new()),
            events: SpinNoIrqLock::new(VecDeque::new()),
            pending_permissions: SpinNoIrqLock::new(BTreeMap::new()),
            read_gate: SpinLock::new(()),
            event_waker: crate::net::waker::WakerCell::new(),
        });
        FANOTIFY_INSTANCES.lock().push(Arc::downgrade(&file));
        FANOTIFY_INSTANCE_COUNT.fetch_add(1, Ordering::Release);
        file
    }

    pub fn init_flags(&self) -> u32 {
        self.init_flags
    }

    pub fn add_mark(&self, ino: usize, path: String, mask: u64, flags: u32) {
        let mut marks = self.marks.lock();
        let entry = marks.entry(ino).or_insert(FanotifyMark {
            ino,
            path: path.clone(),
            mask: 0,
            ignored_mask: 0,
            flags,
        });
        entry.path = path;
        entry.flags = flags;
        if flags & (FAN_MARK_IGNORE | FAN_MARK_IGNORED_MASK) != 0 {
            entry.ignored_mask |= mask;
        } else {
            entry.mask |= mask;
        }
    }

    pub fn remove_mark(&self, ino: usize, mask: u64, flags: u32) -> Result<(), SysError> {
        let mut marks = self.marks.lock();
        let mark = marks.get_mut(&ino).ok_or(SysError::ENOENT)?;
        let target = if flags & (FAN_MARK_IGNORE | FAN_MARK_IGNORED_MASK) != 0 {
            &mut mark.ignored_mask
        } else {
            &mut mark.mask
        };
        if *target & mask != mask {
            return Err(SysError::ENOENT);
        }
        *target &= !mask;
        if mark.mask == 0 && mark.ignored_mask == 0 {
            marks.remove(&ino);
        }
        Ok(())
    }

    pub fn flush_marks(&self, flags: u32) {
        let mut marks = self.marks.lock();
        if flags & (FAN_MARK_MOUNT | FAN_MARK_FILESYSTEM) == 0 {
            marks.clear();
        } else {
            marks
                .retain(|_, mark| mark.flags & flags & (FAN_MARK_MOUNT | FAN_MARK_FILESYSTEM) == 0);
        }
    }

    fn matching_mask(&self, path: &str, ino: usize, parent_ino: Option<usize>, mask: u64) -> u64 {
        let mut marks = self.marks.lock();
        let mut selected = 0;
        for mark in marks.values_mut() {
            let direct = mark.ino == ino;
            let child = parent_ino == Some(mark.ino) && mark.mask & FAN_EVENT_ON_CHILD != 0;
            let tree = mark.flags & (FAN_MARK_MOUNT | FAN_MARK_FILESYSTEM) != 0
                && (mark.path == "/"
                    || path == mark.path
                    || path
                        .strip_prefix(&mark.path)
                        .is_some_and(|tail| tail.starts_with('/')));
            if !direct && !child && !tree {
                continue;
            }
            let interested = mark.mask & mask;
            selected |= interested & !mark.ignored_mask;
            if mask & FAN_MODIFY != 0 && mark.flags & FAN_MARK_IGNORED_SURV_MODIFY == 0 {
                mark.ignored_mask = 0;
            }
        }
        selected
    }

    fn push_event(&self, event: FanotifyEvent) {
        let mut queue = self.events.lock();
        if event.permission.is_none()
            && queue.iter().any(|queued| {
                queued.permission.is_none()
                    && queued.mask == event.mask
                    && queued.ino == event.ino
                    && queued.pid == event.pid
            })
        {
            return;
        }
        let unlimited = self.init_flags & 0x10 != 0;
        if event.permission.is_none() && !unlimited && queue.len() >= FANOTIFY_DEFAULT_QUEUE_LIMIT {
            if !queue.iter().any(|queued| queued.mask == FAN_Q_OVERFLOW) {
                queue.push_back(FanotifyEvent {
                    mask: FAN_Q_OVERFLOW,
                    file: None,
                    ino: 0,
                    parent_ino: None,
                    path: String::new(),
                    pid: 0,
                    permission: None,
                });
            }
        } else {
            queue.push_back(event);
        }
        drop(queue);
        self.event_waker.wake();
    }

    fn emit(
        &self,
        file: Option<Arc<dyn File>>,
        path: &str,
        ino: usize,
        parent_ino: Option<usize>,
        mask: u64,
        pid: i32,
    ) {
        let selected = self.matching_mask(path, ino, parent_ino, mask);
        if selected != 0 {
            let file = file.and_then(|source| source.dentry()).and_then(|dentry| {
                let flags =
                    OpenFlags::from_bits_truncate(self.event_flags as i32) & !OpenFlags::O_CLOEXEC;
                dentry.open(flags)
            });
            let pid = if self.init_flags & FAN_REPORT_TID != 0 {
                current_task().map(|task| task.tid() as i32).unwrap_or(pid)
            } else {
                pid
            };
            self.push_event(FanotifyEvent {
                mask: selected | (mask & FAN_ONDIR),
                file,
                ino,
                parent_ino,
                path: path.to_string(),
                pid,
                permission: None,
            });
        }
    }

    fn emit_permission(
        &self,
        file: Arc<dyn File>,
        path: &str,
        ino: usize,
        parent_ino: Option<usize>,
        mask: u64,
        pid: i32,
    ) -> Option<Arc<FanotifyPermission>> {
        let selected = self.matching_mask(path, ino, parent_ino, mask);
        if selected == 0 {
            return None;
        }
        let response = Arc::new(FanotifyPermission {
            decision: AtomicI32::new(0),
            waker: crate::net::waker::WakerCell::new(),
        });
        self.push_event(FanotifyEvent {
            mask: selected | (mask & FAN_ONDIR),
            file: file
                .dentry()
                .and_then(|dentry| {
                    let flags = OpenFlags::from_bits_truncate(self.event_flags as i32)
                        & !OpenFlags::O_CLOEXEC;
                    dentry.open(flags)
                })
                .or(Some(file)),
            ino,
            parent_ino,
            path: path.to_string(),
            pid,
            permission: Some(response.clone()),
        });
        Some(response)
    }

    fn fid_info_len(&self, event: &FanotifyEvent) -> usize {
        if self.init_flags & (FAN_REPORT_FID | FAN_REPORT_DIR_FID) == 0
            || event.mask == FAN_Q_OVERFLOW
        {
            return 0;
        }
        let include_name = self.init_flags & FAN_REPORT_NAME != 0
            && event.mask & FAN_DIRENT_EVENTS != 0
            && event.parent_ino.is_some();
        let raw = 28
            + if include_name {
                event.path.rsplit('/').next().unwrap_or("").len() + 1
            } else {
                0
            };
        (raw + 7) & !7
    }

    fn encoded_len(&self, event: &FanotifyEvent) -> usize {
        FANOTIFY_METADATA_LEN
            + self.fid_info_len(event)
            + if self.init_flags & FAN_REPORT_PIDFD != 0 && event.mask != FAN_Q_OVERFLOW {
                8
            } else {
                0
            }
    }

    /// Encode an event after every descriptor for the complete read batch has
    /// been installed.  This function is deliberately side-effect free: queue
    /// removal and permission publication are committed together by
    /// `try_read_events` only after all records have encoded successfully.
    fn encode_event(
        &self,
        event: &FanotifyEvent,
        fd: i32,
        pidfd: i32,
        output: &mut [u8],
    ) -> Result<usize, SysError> {
        let fid_len = self.fid_info_len(&event);
        let event_len = self.encoded_len(&event);
        if output.len() < event_len {
            return Err(SysError::EINVAL);
        }
        output[..event_len].fill(0);
        output[..4].copy_from_slice(&(event_len as u32).to_ne_bytes());
        output[4] = FANOTIFY_METADATA_VERSION;
        output[6..8].copy_from_slice(&(FANOTIFY_METADATA_LEN as u16).to_ne_bytes());
        output[8..16].copy_from_slice(&event.mask.to_ne_bytes());
        output[16..20].copy_from_slice(&fd.to_ne_bytes());
        output[20..24].copy_from_slice(&event.pid.to_ne_bytes());
        let mut cursor = FANOTIFY_METADATA_LEN;
        if fid_len != 0 {
            const FAN_EVENT_INFO_TYPE_FID: u8 = 1;
            const FAN_EVENT_INFO_TYPE_DFID_NAME: u8 = 2;
            const FAN_EVENT_INFO_TYPE_DFID: u8 = 3;
            let dirent = event.mask & FAN_DIRENT_EVENTS != 0 && event.parent_ino.is_some();
            let include_name = dirent && self.init_flags & FAN_REPORT_NAME != 0;
            let info_type = if include_name {
                FAN_EVENT_INFO_TYPE_DFID_NAME
            } else if dirent && self.init_flags & FAN_REPORT_DIR_FID != 0 {
                FAN_EVENT_INFO_TYPE_DFID
            } else {
                FAN_EVENT_INFO_TYPE_FID
            };
            let handle_ino = if matches!(
                info_type,
                FAN_EVENT_INFO_TYPE_DFID_NAME | FAN_EVENT_INFO_TYPE_DFID
            ) {
                event.parent_ino.unwrap_or(event.ino)
            } else {
                event.ino
            } as u64;
            output[cursor] = info_type;
            output[cursor + 2..cursor + 4].copy_from_slice(&(fid_len as u16).to_ne_bytes());
            // __kernel_fsid_t: st_dev is currently zero for the in-tree
            // filesystems, but the pair is stable and the inode handle below
            // provides object identity within that filesystem.
            output[cursor + 4..cursor + 12].fill(0);
            output[cursor + 12..cursor + 16].copy_from_slice(&8u32.to_ne_bytes());
            output[cursor + 16..cursor + 20].copy_from_slice(&1i32.to_ne_bytes());
            output[cursor + 20..cursor + 28].copy_from_slice(&handle_ino.to_ne_bytes());
            if include_name {
                let name = event.path.rsplit('/').next().unwrap_or("").as_bytes();
                output[cursor + 28..cursor + 28 + name.len()].copy_from_slice(name);
                output[cursor + 28 + name.len()] = 0;
            }
            cursor += fid_len;
        }
        if self.init_flags & FAN_REPORT_PIDFD != 0 && event.mask != FAN_Q_OVERFLOW {
            const FAN_EVENT_INFO_TYPE_PIDFD: u8 = 4;
            output[cursor] = FAN_EVENT_INFO_TYPE_PIDFD;
            output[cursor + 2..cursor + 4].copy_from_slice(&8u16.to_ne_bytes());
            output[cursor + 4..cursor + 8].copy_from_slice(&pidfd.to_ne_bytes());
            cursor += 8;
        }
        debug_assert_eq!(cursor, event_len);
        Ok(event_len)
    }

    /// Attempt one non-blocking read transaction.  `Ok(None)` means that no
    /// event is currently queued; all other outcomes leave the queue in its
    /// original order unless the complete batch was committed.
    fn try_read_events(&self, buf: &mut [u8]) -> Result<Option<usize>, SysError> {
        let _read_guard = self.read_gate.lock();
        let batch = {
            let queue = self.events.lock();
            if queue.is_empty() {
                return Ok(None);
            }
            let mut selected = Vec::new();
            let mut total = 0usize;
            for event in queue.iter() {
                let needed = self.encoded_len(event);
                if total.checked_add(needed).ok_or(SysError::EINVAL)? > buf.len() {
                    if selected.is_empty() {
                        return Err(SysError::EINVAL);
                    }
                    break;
                }
                total += needed;
                selected.push(event.clone());
            }
            selected
        };

        let report_fid = self.init_flags & (FAN_REPORT_FID | FAN_REPORT_DIR_FID) != 0;
        let event_fd_flags = if self.event_flags as i32 & OpenFlags::O_CLOEXEC.bits() != 0 {
            FdFlags::CLOEXEC
        } else {
            FdFlags::empty()
        };
        let mut pending_fds: Vec<Option<FdInfo>> = Vec::new();
        let mut prepared = Vec::with_capacity(batch.len());
        let task = current_task().ok_or(SysError::ESRCH)?.clone();
        for mut event in batch {
            let global_pid = event.pid as usize;
            let visible_pid = task.pid_namespace().visible_id(global_pid);
            let event_fd_slot = if event.mask != FAN_Q_OVERFLOW && !report_fid {
                event.file.as_ref().map(|file| {
                    let slot = pending_fds.len();
                    pending_fds.push(Some(FdInfo::new(file.clone(), event_fd_flags)));
                    slot
                })
            } else {
                None
            };
            let pidfd_slot =
                if self.init_flags & FAN_REPORT_PIDFD != 0 && event.mask != FAN_Q_OVERFLOW {
                    visible_pid
                        .and_then(|_| TASK_MANAGER.get_task(global_pid))
                        .map(|task| {
                            let slot = pending_fds.len();
                            let file: Arc<dyn File> = PidFd::new(&task, false);
                            pending_fds.push(Some(FdInfo::new(file, FdFlags::CLOEXEC)));
                            slot
                        })
                } else {
                    None
                };
            event.pid = visible_pid.unwrap_or(0) as i32;
            prepared.push(PreparedFanotifyEvent {
                event,
                event_fd_slot,
                pidfd_slot,
            });
        }

        let expected_files: Vec<Arc<dyn File>> = pending_fds
            .iter()
            .filter_map(|entry| entry.as_ref().map(|entry| entry.file.clone()))
            .collect();
        let encoded_len = prepared
            .iter()
            .map(|entry| self.encoded_len(&entry.event))
            .sum();
        let mut encoded = Vec::new();
        encoded
            .try_reserve_exact(encoded_len)
            .map_err(|_| SysError::ENOMEM)?;
        encoded.resize(encoded_len, 0);
        let mut permission_updates = Vec::with_capacity(prepared.len());
        let mut installed_fds = Vec::with_capacity(pending_fds.len());
        let mut rollback_retired = Vec::with_capacity(pending_fds.len());
        let install_result = task.with_mut_fd_table(|table| {
            table.reserve_additional_fds(pending_fds.len())?;
            for pending in pending_fds.iter_mut() {
                match table.alloc_and_install(pending) {
                    Ok(fd) => installed_fds.push(fd),
                    Err(error) => {
                        for fd in installed_fds.drain(..) {
                            if let Ok(entry) = table.remove(fd) {
                                rollback_retired.push(entry);
                            }
                        }
                        return Err(error);
                    }
                }
            }
            Ok(())
        });
        if let Err(error) = install_result {
            drop(rollback_retired);
            return Err(error);
        }
        let installed = installed_fds;

        let mut rollback = |installed: &[usize]| {
            task.with_mut_fd_table(|table| {
                for (&fd, expected) in installed.iter().zip(expected_files.iter()) {
                    let matches = table
                        .fd_table
                        .get(fd)
                        .and_then(Option::as_ref)
                        .is_some_and(|entry| Arc::ptr_eq(&entry.file, expected));
                    if matches {
                        if let Ok(entry) = table.remove(fd) {
                            rollback_retired.push(entry);
                        }
                    }
                }
            });
            // File destruction may take filesystem/fanotify locks, so it must
            // happen only after the descriptor-table lock has been released.
            rollback_retired.clear();
        };

        let mut cursor = 0usize;
        for entry in &prepared {
            let event_fd = entry
                .event_fd_slot
                .and_then(|slot| installed.get(slot).copied())
                .map(|fd| fd as i32)
                .unwrap_or(-1);
            let pidfd = entry
                .pidfd_slot
                .and_then(|slot| installed.get(slot).copied())
                .map(|fd| fd as i32)
                .unwrap_or(-1);
            let written =
                match self.encode_event(&entry.event, event_fd, pidfd, &mut encoded[cursor..]) {
                    Ok(written) => written,
                    Err(error) => {
                        rollback(&installed);
                        return Err(error);
                    }
                };
            cursor += written;
            if event_fd >= 0 {
                if let Some(permission) = entry.event.permission.as_ref() {
                    permission_updates.push((event_fd, permission.clone()));
                }
            }
        }

        let committed = {
            let mut queue = self.events.lock();
            let mut pending = self.pending_permissions.lock();
            if queue.len() < prepared.len()
                || permission_updates
                    .iter()
                    .any(|(fd, _)| pending.contains_key(fd))
            {
                false
            } else {
                buf[..cursor].copy_from_slice(&encoded[..cursor]);
                for (fd, permission) in permission_updates {
                    pending.insert(fd, permission);
                }
                for _ in 0..prepared.len() {
                    queue.pop_front();
                }
                true
            }
        };
        if !committed {
            rollback(&installed);
            return Err(SysError::EAGAIN);
        }
        Ok(Some(cursor))
    }
}

impl Drop for FanotifyFile {
    fn drop(&mut self) {
        // Destroying a notification group must not strand tasks waiting for a
        // permission response.  Linux releases outstanding permission events;
        // choose ALLOW because no userspace policy remains capable of denying.
        for event in self.events.lock().drain(..) {
            if let Some(permission) = event.permission {
                permission.decision.store(0x01, Ordering::Release);
                permission.waker.wake();
            }
        }
        for permission in self.pending_permissions.lock().values() {
            permission.decision.store(0x01, Ordering::Release);
            permission.waker.wake();
        }
        FANOTIFY_INSTANCE_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

#[async_trait]
impl File for FanotifyFile {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }
    fn readable(&self) -> bool {
        !self.events.lock().is_empty()
    }
    fn writable(&self) -> bool {
        true
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        if buf.len() < FANOTIFY_METADATA_LEN {
            return Err(SysError::EINVAL);
        }
        loop {
            if let Some(written) = self.try_read_events(buf)? {
                return Ok(written);
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            if current_task().is_some_and(|task| task.exit_requested()) {
                return Err(SysError::EINTR);
            }
            let waker = crate::utils::async_utils::get_waker().await;
            self.event_waker.register(&waker);
            if self.readable() {
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
        }
    }

    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        const FAN_ALLOW: u32 = 0x01;
        const FAN_DENY: u32 = 0x02;
        const FAN_AUDIT: u32 = 0x10;
        if buf.is_empty() || buf.len() % 8 != 0 {
            return Err(SysError::EINVAL);
        }
        let mut resolved = Vec::with_capacity(buf.len() / 8);
        {
            let mut pending = self.pending_permissions.lock();
            for (index, item) in buf.chunks_exact(8).enumerate() {
                let fd = i32::from_ne_bytes([item[0], item[1], item[2], item[3]]);
                let response = u32::from_ne_bytes([item[4], item[5], item[6], item[7]]);
                let decision = response & (FAN_ALLOW | FAN_DENY);
                let duplicate = buf[..index * 8].chunks_exact(8).any(|previous| {
                    i32::from_ne_bytes([previous[0], previous[1], previous[2], previous[3]]) == fd
                });
                if !matches!(decision, FAN_ALLOW | FAN_DENY)
                    || response & !(FAN_ALLOW | FAN_DENY | FAN_AUDIT) != 0
                    || duplicate
                {
                    return Err(SysError::EINVAL);
                }
                let Some(state) = pending.get(&fd).cloned() else {
                    return Err(SysError::EINVAL);
                };
                resolved.push((state, decision as i32));
            }
            // Validation and removal share one critical section.  A second
            // responder can therefore observe either the whole batch pending
            // or the whole batch consumed, never a prevalidated stale entry.
            for item in buf.chunks_exact(8) {
                let fd = i32::from_ne_bytes([item[0], item[1], item[2], item[3]]);
                pending.remove(&fd);
            }
        }
        // Decisions can wake blocked VFS operations; publish and wake only
        // after releasing the fanotify map lock to avoid lock-order cycles.
        for (state, decision) in resolved {
            state.decision.store(decision, Ordering::Release);
            state.waker.wake();
        }
        Ok(buf.len())
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if events.contains(PollEvents::IN) && self.readable() {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        if events.contains(PollEvents::IN) {
            self.event_waker.register(waker);
        }
        self.base_poll(events).await
    }
}

pub fn notify_fanotify(file: Option<Arc<dyn File>>, path: &str, mask: u64) {
    if FANOTIFY_INSTANCE_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let Some(dentry) = file.as_ref().and_then(|file| file.dentry()) else {
        return;
    };
    let Some(inode) = dentry.inode() else {
        return;
    };
    let ino = inode.inode_inner().ino;
    let parent_ino = dentry
        .parent()
        .and_then(|parent| parent.inode())
        .map(|parent| parent.inode_inner().ino);
    let mask = mask
        | if inode.inode_type().is_dir() {
            FAN_ONDIR
        } else {
            0
        };
    let pid = current_task().map(|task| task.pid() as i32).unwrap_or(0);
    let instances: Vec<Arc<FanotifyFile>> = {
        let mut registry = FANOTIFY_INSTANCES.lock();
        registry.retain(|entry| entry.strong_count() != 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    };
    for instance in instances {
        instance.emit(file.clone(), path, ino, parent_ino, mask, pid);
    }
}

pub fn notify_fanotify_at(
    file: Option<Arc<dyn File>>,
    path: &str,
    ino: usize,
    parent_ino: Option<usize>,
    is_dir: bool,
    mask: u64,
) {
    if FANOTIFY_INSTANCE_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mask = mask | if is_dir { FAN_ONDIR } else { 0 };
    let pid = current_task().map(|task| task.pid() as i32).unwrap_or(0);
    let instances: Vec<Arc<FanotifyFile>> = {
        let mut registry = FANOTIFY_INSTANCES.lock();
        registry.retain(|entry| entry.strong_count() != 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    };
    for instance in instances {
        instance.emit(file.clone(), path, ino, parent_ino, mask, pid);
    }
}

pub fn notify_fanotify_file(file: &Arc<dyn File>, mask: u64) {
    if FANOTIFY_INSTANCE_COUNT.load(Ordering::Relaxed) != 0 {
        if let Some(dentry) = file.dentry() {
            notify_fanotify(Some(file.clone()), &dentry.path(), mask);
        }
    }
}

pub fn notify_fanotify_close(file: &Arc<dyn File>) {
    let mask = if file.flags().writable() {
        FAN_CLOSE_WRITE
    } else {
        FAN_CLOSE_NOWRITE
    };
    notify_fanotify_file(file, mask);
}

/// Queue FAN_ACCESS_PERM for every matching content group and suspend until
/// each monitor explicitly allows or denies the operation.
pub async fn fanotify_access_permission(file: &Arc<dyn File>) -> Result<(), SysError> {
    if FANOTIFY_INSTANCE_COUNT.load(Ordering::Acquire) == 0 {
        return Ok(());
    }
    let Some(dentry) = file.dentry() else {
        return Ok(());
    };
    let Some(inode) = dentry.inode() else {
        return Ok(());
    };
    let path = dentry.path();
    let ino = inode.inode_inner().ino;
    let parent_ino = dentry
        .parent()
        .and_then(|parent| parent.inode())
        .map(|parent| parent.inode_inner().ino);
    let mask = FAN_ACCESS_PERM
        | if inode.inode_type().is_dir() {
            FAN_ONDIR
        } else {
            0
        };
    let pid = current_task().map(|task| task.pid() as i32).unwrap_or(0);
    let instances: Vec<Arc<FanotifyFile>> = {
        let mut registry = FANOTIFY_INSTANCES.lock();
        registry.retain(|entry| entry.strong_count() != 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    };
    let mut waits = Vec::new();
    for instance in &instances {
        if let Some(response) =
            instance.emit_permission(file.clone(), &path, ino, parent_ino, mask, pid)
        {
            waits.push(response);
        }
    }
    drop(instances);
    for response in waits {
        loop {
            match response.decision.load(Ordering::Acquire) as u32 {
                0x01 => break,
                0x02 => return Err(SysError::EACCES),
                _ if current_task().is_some_and(|task| task.exit_requested()) => {
                    return Err(SysError::EINTR);
                }
                _ => {
                    let waker = crate::utils::async_utils::get_waker().await;
                    response.waker.register(&waker);
                    if response.decision.load(Ordering::Acquire) == 0 {
                        crate::utils::async_utils::suspend_now().await;
                    }
                }
            }
        }
    }
    Ok(())
}

/// A pidfd names one particular task object, not a numeric PID that may later
/// be recycled.  Keeping a weak task reference gives stable identity without
/// extending a dead process's lifetime merely because userspace kept the fd.
pub struct PidFd {
    inner: FileShared,
    target: Weak<TaskBlock>,
    exited: AtomicBool,
    poll_waker: crate::net::waker::WakerCell,
}

const PIDFD_NONBLOCK: usize = OpenFlags::O_NONBLOCK.bits() as usize;

impl PidFd {
    fn new(target: &Arc<TaskBlock>, nonblock: bool) -> Arc<Self> {
        let mut status = OpenFlags::O_RDWR;
        if nonblock {
            status.insert(OpenFlags::O_NONBLOCK);
        }
        let file = Arc::new(Self {
            inner: FileShared {
                dentry: empty_tmp_dentry("pidfd"),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(status),
            },
            target: Arc::downgrade(target),
            exited: AtomicBool::new(target.is_zombie()),
            poll_waker: crate::net::waker::WakerCell::new(),
        });
        PIDFD_INSTANCES.lock().push(Arc::downgrade(&file));
        file
    }

    pub(crate) fn target(&self) -> Result<Arc<TaskBlock>, SysError> {
        self.target.upgrade().ok_or(SysError::ESRCH)
    }
}

pub(crate) fn pidfd_target(fd: usize) -> Result<Arc<TaskBlock>, SysError> {
    fd_file(fd)?
        .downcast_arc::<PidFd>()
        .map_err(|_| SysError::EBADF)?
        .target()
}

pub(crate) fn pidfd_wait_target(fd: usize) -> Result<(Arc<TaskBlock>, bool), SysError> {
    let pidfd = fd_file(fd)?
        .downcast_arc::<PidFd>()
        .map_err(|_| SysError::EBADF)?;
    let nonblock = pidfd.flags().contains(OpenFlags::O_NONBLOCK);
    Ok((pidfd.target()?, nonblock))
}

#[async_trait]
impl File for PidFd {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        self.exited.load(Ordering::Acquire)
            || self.target.upgrade().is_none_or(|task| task.is_zombie())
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

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if events.contains(PollEvents::IN) && self.readable() {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        if events.contains(PollEvents::IN) {
            self.poll_waker.register(waker);
        }
        self.base_poll(events).await
    }
}

pub(crate) fn notify_pidfd_exit(task: &Arc<TaskBlock>) {
    let target = Arc::downgrade(&task.get_leader());
    let instances: Vec<Arc<PidFd>> = {
        let mut registry = PIDFD_INSTANCES.lock();
        registry.retain(|entry| entry.strong_count() != 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    };
    for pidfd in instances {
        if Weak::ptr_eq(&pidfd.target, &target) {
            pidfd.exited.store(true, Ordering::Release);
            pidfd.poll_waker.wake();
        }
    }
}

/// 构造一个挂在 tmpfs 上的空 dentry，作为各类轻量特殊 fd 的载体。
fn empty_tmp_dentry(name: &str) -> Arc<dyn Dentry> {
    let dentry = TmpDentry::new(name, None);
    let inode = TmpSysInode::new(InodeMode::FILE, Arc::new(EmptyFile {}));
    dentry.set_inode(inode);
    dentry
}

/// 可消费被屏蔽信号的 signalfd。mask 属于打开的文件描述对象，dup 后共享；
/// pending 信号仍保存在调用线程的 SignalState 中，由 read 原子出队。
pub struct SignalFd {
    inner: FileShared,
    mask: SpinNoIrqLock<SigSet>,
}

impl SignalFd {
    fn new(mask: SigSet, flags: OpenFlags) -> Arc<Self> {
        Arc::new(Self {
            inner: FileShared {
                dentry: empty_tmp_dentry("signalfd"),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(flags),
            },
            mask: SpinNoIrqLock::new(mask),
        })
    }

    fn set_mask(&self, mask: SigSet) {
        *self.mask.lock() = mask;
    }

    fn encode(info: SigInfo, output: &mut [u8]) {
        const RECORD_SIZE: usize = 128;
        output[..RECORD_SIZE].fill(0);
        output[0..4].copy_from_slice(&(info.si_signo as u32).to_ne_bytes());
        output[8..12].copy_from_slice(&info.si_code.to_ne_bytes());
        output[12..16].copy_from_slice(&(info.si_pid.unwrap_or(0) as u32).to_ne_bytes());
        output[44..48].copy_from_slice(&(info.si_value as i32).to_ne_bytes());
        output[48..56].copy_from_slice(&(info.si_value as u64).to_ne_bytes());
    }
}

#[async_trait]
impl File for SignalFd {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        let mask = *self.mask.lock();
        current_task().is_some_and(|task| task.sig_manager.lock().check_pending_flag(mask))
    }

    fn writable(&self) -> bool {
        false
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        const RECORD_SIZE: usize = 128;
        if buf.len() < RECORD_SIZE {
            return Err(SysError::EINVAL);
        }
        let task = current_task().unwrap().clone();
        loop {
            let mask = *self.mask.lock();
            let mut count = 0usize;
            while count + RECORD_SIZE <= buf.len() {
                let next = task.dequeue_expected_signal(mask);
                let Some(info) = next else { break };
                Self::encode(info, &mut buf[count..count + RECORD_SIZE]);
                count += RECORD_SIZE;
            }
            if count != 0 {
                return Ok(count);
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            if task.exit_requested() {
                return Err(SysError::EINTR);
            }
            // recv_sigs 会在命中 wake_sigs 时唤醒当前任务；登记后复检 pending，
            // 闭合信号恰好到达在“检查为空→挂起”之间的窗口。
            task.set_wake_up_sigs(mask);
            if task.sig_manager.lock().check_pending_flag(mask) {
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
        }
    }

    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        if !events.contains(PollEvents::IN) {
            return PollEvents::empty();
        }
        let mask = *self.mask.lock();
        let Some(task) = current_task() else {
            return PollEvents::empty();
        };
        task.set_wake_up_sigs(mask);
        if task.sig_manager.lock().check_pending_flag(mask) {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }
}

pub struct EventFd {
    inner: FileShared,
    counter: SpinNoIrqLock<u64>,
    semaphore: bool,
    /// 计数器每次从 0 变为非 0 时递增，供 EPOLLET 区分真正的新边沿。
    readiness_epoch: AtomicUsize,
    /// ★[onsite·W14] 轮询唤醒器:write() 增计数时 wake(),使 epoll_wait/ppoll 阻塞在 eventfd 的
    ///   事件循环(libuv/node)能被唤醒;阻塞读也复用它挂起。
    poll_waker: crate::net::waker::WakerCell,
    /// 计数器接近上限时，阻塞写等待 read 释放容量。
    write_waker: crate::net::waker::WakerCell,
}

impl EventFd {
    fn new(initval: u64, flags: OpenFlags, semaphore: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: FileShared {
                dentry: empty_tmp_dentry("eventfd"),
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(flags),
            },
            counter: SpinNoIrqLock::new(initval),
            semaphore,
            readiness_epoch: AtomicUsize::new(usize::from(initval != 0)),
            poll_waker: crate::net::waker::WakerCell::new(),
            write_waker: crate::net::waker::WakerCell::new(),
        })
    }

    /// Kernel-originated eventfd signal used by AIO/perf style producers.
    pub fn signal(&self, value: u64) -> Result<(), SysError> {
        if value == u64::MAX {
            return Err(SysError::EINVAL);
        }
        let mut counter = self.counter.lock();
        if value > (u64::MAX - 1) - *counter {
            return Err(SysError::EAGAIN);
        }
        let was_empty = *counter == 0;
        *counter += value;
        if was_empty && value != 0 {
            self.readiness_epoch.fetch_add(1, Ordering::Release);
        }
        drop(counter);
        self.poll_waker.wake();
        Ok(())
    }
}

#[async_trait]
impl File for EventFd {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        *self.counter.lock() > 0
    }

    fn writable(&self) -> bool {
        *self.counter.lock() < u64::MAX - 1
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        if buf.len() < 8 {
            return Err(SysError::EINVAL);
        }
        // ★[onsite·W14] 阻塞读:计数为 0 时,非 O_NONBLOCK 应【挂起等待】write 到来(原恒返 EAGAIN
        //   即"永远非阻塞",违反 eventfd 语义、令阻塞式消费者空转/误判 EOF)。register-then-recheck
        //   防丢唤醒。
        let task = current_task().unwrap().clone();
        loop {
            {
                let mut counter = self.counter.lock();
                if *counter > 0 {
                    let val = if self.semaphore {
                        *counter -= 1;
                        1
                    } else {
                        core::mem::replace(&mut *counter, 0)
                    };
                    buf[..8].copy_from_slice(&val.to_ne_bytes());
                    drop(counter);
                    self.write_waker.wake();
                    return Ok(8);
                }
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            if task.exit_requested() {
                return Err(SysError::EINTR);
            }
            let waker = crate::utils::async_utils::get_waker().await;
            self.poll_waker.register(&waker);
            // 注册后再查一次:若此间已有写入,直接重试,避免挂起后丢唤醒。
            if *self.counter.lock() > 0 {
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
            if task.exit_requested() {
                return Err(SysError::EINTR);
            }
        }
    }

    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        if buf.len() < 8 {
            return Err(SysError::EINVAL);
        }
        let val = u64::from_ne_bytes(buf[..8].try_into().map_err(|_| SysError::EINVAL)?);
        if val == u64::MAX {
            return Err(SysError::EINVAL);
        }
        const MAX_COUNTER: u64 = u64::MAX - 1;
        let task = current_task().unwrap().clone();
        loop {
            {
                let mut counter = self.counter.lock();
                if val <= MAX_COUNTER - *counter {
                    let was_empty = *counter == 0;
                    *counter += val;
                    if was_empty && val != 0 {
                        self.readiness_epoch.fetch_add(1, Ordering::Release);
                    }
                    drop(counter);
                    // 唤醒阻塞 read 及 poll/epoll 等待者。
                    self.poll_waker.wake();
                    return Ok(8);
                }
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            if task.exit_requested() {
                return Err(SysError::EINTR);
            }
            let waker = crate::utils::async_utils::get_waker().await;
            self.write_waker.register(&waker);
            // 注册后复检，闭合 read 恰好发生在注册窗口内的丢唤醒竞态。
            if val <= MAX_COUNTER - *self.counter.lock() {
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
        }
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        let mut res = PollEvents::empty();
        if events.contains(PollEvents::IN) && self.readable() {
            res |= PollEvents::IN;
        }
        if events.contains(PollEvents::OUT) && self.writable() {
            res |= PollEvents::OUT;
        }
        res
    }

    /// ★[onsite·W14] 覆写 poll_with_waker:注册轮询 waker,使 epoll/ppoll 阻塞等待 eventfd 时,
    ///   write() 能唤醒它(默认实现忽略 waker → 无限 epoll_wait 挂死)。register-then-snapshot 防丢。
    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        self.poll_waker.register(waker);
        if events.contains(PollEvents::OUT) {
            self.write_waker.register(waker);
        }
        self.base_poll(events).await
    }

    fn readiness_epoch(&self) -> usize {
        self.readiness_epoch.load(Ordering::Acquire)
    }
}

// Preserve the historical public path used by the socket layer while the
// complete implementation lives in its own syscall module.
pub(crate) use super::bpf::SocketFilterProgram;

pub(crate) fn put_file(file: Arc<dyn File>, fd_flags: FdFlags) -> SysResult {
    let task = current_task().unwrap().clone();
    // ★[fd竞态根治] alloc+install 单闭包原子化,防两段式窗口被并发分配同下标后覆写(详见 sys_openat)。
    let mut pending = Some(FdInfo::new(file, fd_flags));
    let fd_result = task.with_mut_fd_table(|t| t.alloc_and_install(&mut pending));
    drop(pending);
    let fd = fd_result?;
    Ok(fd as isize)
}

pub fn sys_memfd_create(name_ptr: usize, flags: usize) -> SysResult {
    const MFD_CLOEXEC: usize = 0x0001;
    const MFD_ALLOW_SEALING: usize = 0x0002;
    const MFD_HUGETLB: usize = 0x0004;
    const MFD_NOEXEC_SEAL: usize = 0x0008;
    const MFD_EXEC: usize = 0x0010;
    const MFD_HUGE_MASK: usize = 0x3f << 26;

    if flags
        & !(MFD_CLOEXEC
            | MFD_ALLOW_SEALING
            | MFD_HUGETLB
            | MFD_NOEXEC_SEAL
            | MFD_EXEC
            | MFD_HUGE_MASK)
        != 0
        || flags & MFD_EXEC != 0 && flags & MFD_NOEXEC_SEAL != 0
        || flags & MFD_HUGETLB == 0 && flags & MFD_HUGE_MASK != 0
    {
        return Err(SysError::EINVAL);
    }
    if flags & MFD_HUGETLB != 0 || flags & MFD_HUGE_MASK != 0 {
        return Err(SysError::ENOSYS);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let name = crate::utils::user_path_to_string(
        crate::mm::UserMutPtr::new(name_ptr as *const u8),
        &mut task.get_vm_space().lock(),
    )?;
    if name.len() > 249 {
        return Err(SysError::EINVAL);
    }

    let tmp = global_find_dentry("/tmp")?;
    let super_block = tmp
        .inode()
        .and_then(|inode| inode.inode_inner().super_block.clone())
        .ok_or(SysError::EOPNOTSUPP)?;
    let executable = flags & MFD_NOEXEC_SEAL == 0;
    let mode =
        InodeMode::FILE | InodeMode::from_bits_truncate(if executable { 0o777 } else { 0o666 });
    let inode = TmpInode::new(super_block, mode);
    inode.inode_inner().clear_nlink();
    let dentry = TmpDentry::new(&alloc::format!("memfd:{name}"), None);
    dentry.set_inode(inode.clone());
    dentry.set_state(crate::fs::vfs::DentryState::NEGATIVE);
    let file: Arc<dyn File> = Arc::new(TmpFile::new(dentry));
    file.set_flags(OpenFlags::O_RDWR);
    let initial_seals = if flags & MFD_NOEXEC_SEAL != 0 {
        // MFD_NOEXEC_SEAL implies MFD_ALLOW_SEALING and permanently freezes
        // the non-executable mode.
        crate::fs::vfs::inode::F_SEAL_EXEC
    } else if flags & MFD_ALLOW_SEALING != 0 {
        0
    } else {
        crate::fs::vfs::inode::F_SEAL_SEAL
    };
    inode.inode_inner().initialize_memfd(initial_seals);
    let fd_flags = if flags & MFD_CLOEXEC != 0 {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    put_file(file, fd_flags)
}

pub fn sys_memfd_secret(flags: usize) -> SysResult {
    // Linux currently reserves all flag bits.  Secret memory is nevertheless
    // a real tmpfs-backed inode so ftruncate and mmap operate on persistent
    // pages rather than a special-fd placeholder.
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let tmp = global_find_dentry("/tmp")?;
    let super_block = tmp
        .inode()
        .and_then(|inode| inode.inode_inner().super_block.clone())
        .ok_or(SysError::EOPNOTSUPP)?;
    let inode = TmpInode::new(
        super_block,
        InodeMode::FILE | InodeMode::from_bits_truncate(0o600),
    );
    inode.inode_inner().clear_nlink();
    inode.inode_inner().initialize_secretmem();
    let dentry = TmpDentry::new("secretmem", None);
    dentry.set_inode(inode);
    dentry.set_state(crate::fs::vfs::DentryState::NEGATIVE);
    let file: Arc<dyn File> = Arc::new(TmpFile::new(dentry));
    file.set_flags(OpenFlags::O_RDWR);
    put_file(file, FdFlags::CLOEXEC)
}

pub(crate) fn file_is_secretmem(file: &Arc<dyn File>) -> bool {
    file.inode()
        .is_ok_and(|inode| inode.inode_inner().is_secretmem())
}

pub fn memfd_get_seals(file: &Arc<dyn File>) -> Option<u32> {
    file.inode().ok()?.inode_inner().memfd_seals()
}

pub fn memfd_add_seals(file: &Arc<dyn File>, requested: u32) -> SysResult {
    use crate::fs::vfs::inode::{
        F_SEAL_EXEC, F_SEAL_FUTURE_WRITE, F_SEAL_GROW, F_SEAL_KNOWN, F_SEAL_SHRINK, F_SEAL_WRITE,
    };

    if requested & !F_SEAL_KNOWN != 0 {
        return Err(SysError::EINVAL);
    }
    let inode = file.inode()?;
    let inner = inode.inode_inner();
    if !inner.is_memfd() {
        return Err(SysError::EINVAL);
    }
    if !file.writable() {
        return Err(SysError::EPERM);
    }
    let _seal_guard = inner.memfd_seal_gate.lock();

    // Upstream Linux makes an executable memfd immutable when F_SEAL_EXEC is
    // added, establishing W^X from that point onward.
    let requested = if requested & F_SEAL_EXEC != 0 && inner.mode().bits() & 0o111 != 0 {
        requested | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE
    } else {
        requested
    };

    // Linux rejects F_SEAL_WRITE while even one shared writable mapping is
    // alive.  The same inode gate is taken before mmap/mprotect publishes such
    // a mapping, closing the scan-versus-map race across all tasks.
    if requested & F_SEAL_WRITE != 0 {
        let mut busy = false;
        TASK_MANAGER.for_each_task(|task| {
            if !busy {
                busy = task.with_vm_space(|space| space.has_writable_shared_mapping(&inode));
            }
        });
        if busy {
            return Err(SysError::EBUSY);
        }
    }
    inner.add_memfd_seals_locked(requested)?;
    Ok(0)
}

pub fn install_fanotify(
    init_flags: u32,
    event_flags: u32,
    file_flags: OpenFlags,
    fd_flags: FdFlags,
) -> SysResult {
    put_file(
        FanotifyFile::new(init_flags, event_flags, file_flags),
        fd_flags,
    )
}

pub fn sys_inotify_init1(flags: usize) -> SysResult {
    // Descriptor flags and file-status flags belong to different lifetime
    // layers; the inotify instance itself is a real queue/watch object.
    let flags = flags as i32;
    let allowed = OpenFlags::O_CLOEXEC.bits() | OpenFlags::O_NONBLOCK.bits();
    if flags & !allowed != 0 {
        return Err(SysError::EINVAL);
    }
    let open_flags = OpenFlags::from_bits_truncate(flags);
    let fd_flags = match open_flags.contains(OpenFlags::O_CLOEXEC) {
        true => FdFlags::CLOEXEC,
        false => FdFlags::empty(),
    };
    let file_flags = open_flags & !OpenFlags::O_CLOEXEC;
    put_file(InotifyFile::new(file_flags), fd_flags)
}

pub fn sys_inotify_add_watch(fd: usize, pathname: usize, mask: u32) -> SysResult {
    let instance = fd_downcast::<InotifyFile>(fd)?;
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let at_flags = if mask & IN_DONT_FOLLOW != 0 {
        AtFlags::AT_SYMLINK_NOFOLLOW
    } else {
        AtFlags::empty()
    };
    let dentry = crate::syscall::fs::at_helper(task, -100, pathname as *const u8, at_flags)?;
    let inode = dentry.inode().ok_or(SysError::ENOENT)?;
    let is_dir = inode.inode_type().is_dir();
    if mask & IN_ONLYDIR != 0 && !is_dir {
        return Err(SysError::ENOTDIR);
    }
    Ok(instance.add_watch(inode.inode_inner().ino, dentry.path(), is_dir, mask)? as isize)
}

pub fn sys_inotify_rm_watch(fd: usize, wd: i32) -> SysResult {
    fd_downcast::<InotifyFile>(fd)?.remove_watch(wd)?;
    Ok(0)
}

pub fn sys_signalfd(fd: isize, mask_ptr: usize, sizemask: usize, flags: usize) -> SysResult {
    // Updating an existing signalfd changes the mask on the shared open-file
    // description; creating one installs a new signal-consuming queue view.
    let allowed = (OpenFlags::O_CLOEXEC | OpenFlags::O_NONBLOCK).bits() as usize;
    if flags & !allowed != 0 || sizemask < core::mem::size_of::<SigSet>() {
        return Err(SysError::EINVAL);
    }
    if mask_ptr == 0 {
        return Err(SysError::EFAULT);
    }
    let mut mask = read_val::<SigSet>(mask_ptr)?;
    mask.remove(SigSet::SIGKILL | SigSet::SIGSTOP);
    if fd >= 0 {
        let file = fd_file(fd as usize)?;
        let sig_fd = file.downcast_ref::<SignalFd>().ok_or(SysError::EINVAL)?;
        sig_fd.set_mask(mask);
        return Ok(fd as isize);
    }
    let open_flags = OpenFlags::from_bits_truncate(flags as i32);
    let fd_flags = if open_flags.contains(OpenFlags::O_CLOEXEC) {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    let file_flags = open_flags & !OpenFlags::O_CLOEXEC;
    put_file(SignalFd::new(mask, file_flags), fd_flags)
}

pub fn sys_pidfd_open(pid: usize, flags: usize) -> SysResult {
    // pidfd 以 Weak<TaskBlock> 固定目标身份，PID 后续复用也不会改变 fd 指向。
    if flags & !PIDFD_NONBLOCK != 0 {
        return Err(SysError::EINVAL);
    }
    let caller = current_task().ok_or(SysError::ESRCH)?.clone();
    let target = TASK_MANAGER
        .get_task(caller.resolve_namespace_pid(pid).ok_or(SysError::ESRCH)?)
        .ok_or(SysError::ESRCH)?;
    if !target.is_leader() {
        return Err(SysError::EINVAL);
    }
    install_pidfd_for_task(&target, flags).map(|fd| fd as isize)
}

/// Install a pidfd for an already constructed task.  clone3 uses this before
/// publishing the child to the executor, which lets every later failure roll
/// back both the descriptor and the still-unstarted task.
pub(crate) fn install_pidfd_for_task(
    target: &Arc<TaskBlock>,
    flags: usize,
) -> Result<usize, SysError> {
    if flags & !PIDFD_NONBLOCK != 0 {
        return Err(SysError::EINVAL);
    }
    let task = current_task().ok_or(SysError::ESRCH)?.clone();
    let mut pending = Some(FdInfo::new(
        PidFd::new(target, flags & PIDFD_NONBLOCK != 0),
        FdFlags::CLOEXEC,
    ));
    let result = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
    drop(pending);
    result
}

pub(crate) fn rollback_installed_pidfd(fd: usize) {
    if let Some(task) = current_task() {
        let removed = task.with_mut_fd_table(|table| table.remove(fd)).ok();
        drop(removed);
    }
}

/// 校验某个 fd 确为 pidfd 并取出其记录的目标 pid；非 pidfd 一律 EBADF。
///
/// 该 helper 只做一次 `fd_file` + downcast，与原内联写法一样不持有任何长生命周期锁，
/// 因此把 `pidfd_send_signal` / `pidfd_getfd` 共有的取 fd→判 kind→读 aux 链收敛到此处，
/// 既不改变错误码（坏 fd / 非 pidfd 都为 EBADF），也不改变锁时序。
fn pidfd_target_task(pidfd: usize) -> Result<Arc<TaskBlock>, SysError> {
    fd_file(pidfd)?
        .downcast_ref::<PidFd>()
        .ok_or(SysError::EBADF)?
        .target()
}

pub fn sys_pidfd_send_signal(pidfd: usize, sig: i32, info: usize, flags: usize) -> SysResult {
    // 修改点 第七次-9：补齐 pidfd_send_signal 的最小投递路径。
    // 原代码片段：
    //   enum SyscallNum 中未登记 `PIDFD_SEND_SIGNAL`，无法通过 pidfd 发送信号。
    // 修改后的代码：
    //   从 pidfd aux 取目标 pid，校验 signo/flags 后向目标任务投递 USER 信号。
    // 修改原因说明：
    //   P0-6 要求补齐 pidfd 系列。LTP 主要验证坏 fd、坏 flags、目标进程消失等 errno，
    //   以及 `sig == 0` 探测成功；该实现覆盖这些关键路径，并复用现有信号队列。
    if flags != 0 || sig < 0 || sig as usize > crate::signal::SIGRTMAX {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap().clone();
    let target = pidfd_target_task(pidfd)?;
    if target.is_zombie() {
        return Err(SysError::ESRCH);
    }
    if !crate::syscall::signal::may_signal(&task, &target, sig) {
        return Err(SysError::EPERM);
    }
    if sig != 0 {
        let supplied = if info == 0 {
            None
        } else {
            let supplied = read_val::<LinuxSigInfo>(info)?;
            if supplied.si_signo != sig {
                return Err(SysError::EINVAL);
            }
            if supplied.si_code >= 0 {
                return Err(SysError::EPERM);
            }
            Some(supplied)
        };
        target.recv_sigs_process_level(SigInfo {
            si_signo: sig as usize,
            si_code: supplied.map_or(SigInfo::USER, |entry| entry.si_code),
            si_pid: Some(task.pid()),
            si_value: supplied.map_or(0, |entry| entry.queued_value()),
            ..SigInfo::default()
        });
    }
    Ok(0)
}

pub fn sys_pidfd_getfd(pidfd: usize, target_fd: usize, flags: usize) -> SysResult {
    // 修改点 第七次-10：实现 pidfd_getfd 的最小 fd 复制语义。
    // 原代码片段：
    //   `pidfd_getfd` 未登记，pidfd 只能作为 splice07 的假 fd。
    // 修改后的代码：
    //   校验 flags/pidfd，读取目标进程 fd，并在当前进程分配新 fd 指向同一 file。
    // 修改原因说明：
    //   Rustflyer 的 pidfd 系列完整覆盖能提升 D1/D3；`get_fd_info` 同时共享
    //   底层 File 和显式 OFD 生命周期，因此新 fd 与目标 fd 共享 flock/OFD lock。
    if flags != 0 {
        return Err(SysError::EINVAL);
    }
    let task = current_task().unwrap().clone();
    let target = pidfd_target_task(pidfd)?;
    if task.euid() != 0
        && (task.euid() != target.euid() || !crate::syscall::misc::task_dumpable(&target))
        && !task.has_capability(crate::task::cap::CapSet::SysPtrace)
    {
        return Err(SysError::EPERM);
    }
    let target_info = target.with_fd_table(|table| table.get_fd_info(target_fd))?;
    if file_is_secretmem(&target_info.file) {
        return Err(SysError::EPERM);
    }
    // ★[fd竞态根治] alloc+install 单闭包原子化(详见 sys_openat)。
    let mut pending = Some(target_info);
    let fd_result = task.with_mut_fd_table(|table| table.alloc_and_install(&mut pending));
    drop(pending);
    let new_fd = fd_result?;
    Ok(new_fd as isize)
}

pub fn sys_eventfd(initval: usize, flags: usize) -> SysResult {
    // eventfd is a real saturating counter with blocking/nonblocking and
    // semaphore reads; CLOEXEC remains descriptor-local.
    const EFD_SEMAPHORE: i32 = 1;
    let flags = flags as i32;
    let allowed = EFD_SEMAPHORE | OpenFlags::O_CLOEXEC.bits() | OpenFlags::O_NONBLOCK.bits();
    if flags & !allowed != 0 {
        return Err(SysError::EINVAL);
    }
    // EFD_SEMAPHORE 与 O_WRONLY 都是数值 1，但前者是 eventfd 控制位，绝不能
    // 泄漏进文件访问模式；否则信号量 eventfd 会被 read(2) 判成 EBADF。
    let open_flags = OpenFlags::from_bits_truncate(flags & !EFD_SEMAPHORE);
    let fd_flags = match open_flags.contains(OpenFlags::O_CLOEXEC) {
        true => FdFlags::CLOEXEC,
        false => FdFlags::empty(),
    };
    let file_flags = open_flags & !OpenFlags::O_CLOEXEC;
    let file = EventFd::new(initval as u64, file_flags, flags & EFD_SEMAPHORE != 0);
    put_file(file, fd_flags)
}
