//! Per-PID directory entry under /proc/[pid]

use alloc::{boxed::Box, sync::Arc, vec::Vec};

use crate::{
    fs::{
        tmpfs::{
            dentry::TmpDentry,
            inode::{InodeContent, TmpSysInode},
        },
        vfs::{inode::InodeMode, Dentry, DentryInner, DentryState, File, FileShared},
        OpenFlags,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::SysError,
    task::{manager::TASK_MANAGER, task::TaskBlock},
};
use core::sync::atomic::AtomicUsize;

/// Open description returned by `/proc/<pid>/ns/<type>`.  Retaining the task
/// pins every namespace object it references, so the namespace remains
/// joinable after the original task exits, matching nsfs fd lifetime.
pub struct NamespaceFile {
    inner: FileShared,
    target: Arc<TaskBlock>,
    kind: u64,
}

impl NamespaceFile {
    fn new(
        dentry: Arc<dyn Dentry>,
        target: Arc<TaskBlock>,
        kind: u64,
        flags: OpenFlags,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: FileShared {
                dentry,
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(flags),
            },
            target,
            kind,
        })
    }

    pub fn target(&self) -> Arc<TaskBlock> {
        self.target.clone()
    }

    pub fn kind(&self) -> u64 {
        self.kind
    }
}

#[async_trait::async_trait]
impl File for NamespaceFile {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        false
    }

    async fn read(&self, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::EINVAL)
    }

    async fn write(&self, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::EBADF)
    }
}

struct PidNamespaceDir {
    inner: DentryInner,
    target_pid: usize,
}

impl PidNamespaceDir {
    fn new(target_pid: usize) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::statm::Statm;
        let dentry: Arc<dyn Dentry> = Arc::new(Self {
            inner: DentryInner::new("ns", None),
            target_pid,
        });
        dentry.set_inode(TmpSysInode::new(InodeMode::DIR, Arc::new(Statm)));
        dentry.set_state(DentryState::USED);
        dentry
    }

    fn entry(&self, name: &str, kind: u64) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::statm::Statm;
        let dentry: Arc<dyn Dentry> = Arc::new(PidNamespaceEntry {
            inner: DentryInner::new(name, None),
            target_pid: self.target_pid,
            kind,
        });
        dentry.set_inode(TmpSysInode::new(InodeMode::FILE, Arc::new(Statm)));
        dentry.set_state(DentryState::USED);
        dentry
    }
}

impl Dentry for PidNamespaceDir {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: self.target_pid,
        })
    }

    fn open(self: Arc<Self>, _flags: OpenFlags) -> Option<Arc<dyn File>> {
        None
    }

    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        use crate::syscall::process::CloneFlags;
        let kind = match name {
            "mnt" => CloneFlags::NEWNS.bits(),
            "uts" => CloneFlags::NEWUTS.bits(),
            "ipc" => CloneFlags::NEWIPC.bits(),
            "user" => CloneFlags::NEWUSER.bits(),
            "pid" => CloneFlags::NEWPID.bits(),
            "net" => CloneFlags::NEWNET.bits(),
            #[cfg(feature = "smp")]
            "cgroup" => CloneFlags::NEWCGROUP.bits(),
            _ => return None,
        };
        Some(self.entry(name, kind))
    }

    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        let mut entries = Vec::new();
        for name in ["mnt", "uts", "ipc", "user", "pid", "net"] {
            if let Some(entry) = self.get_child(name) {
                entries.push(entry);
            }
        }
        #[cfg(feature = "smp")]
        if let Some(entry) = self.get_child("cgroup") {
            entries.push(entry);
        }
        Ok(entries)
    }
}

struct PidNamespaceEntry {
    inner: DentryInner,
    target_pid: usize,
    kind: u64,
}

impl Dentry for PidNamespaceEntry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: self.target_pid,
            kind: self.kind,
        })
    }

    fn open(self: Arc<Self>, flags: OpenFlags) -> Option<Arc<dyn File>> {
        if flags.writable() {
            return None;
        }
        let target = TASK_MANAGER.get_task(self.target_pid)?;
        let kind = self.kind;
        let dentry: Arc<dyn Dentry> = self;
        Some(NamespaceFile::new(dentry, target, kind, flags))
    }
}

/// A directory dentry representing `/proc/[pid]`.
pub struct PidProcDir {
    inner: DentryInner,
    pub target_pid: usize,
}

impl PidProcDir {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>, target_pid: usize) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid,
        })
    }
}

impl Dentry for PidProcDir {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, _name: &str, _parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        unreachable!("PidProcDir::new should not be used directly")
    }

    fn open(
        self: Arc<Self>,
        _flags: crate::fs::OpenFlags,
    ) -> Option<Arc<dyn crate::fs::vfs::File>> {
        None
    }

    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        let mut children: Vec<Arc<dyn Dentry>> = Vec::new();
        children.push(self.make_pid_comm());
        children.push(self.make_pid_cmdline());
        children.push(self.make_pid_stat());
        children.push(self.make_pid_status());
        children.push(self.make_pid_fd());
        children.push(self.make_pid_fdinfo());
        children.push(PidNamespaceDir::new(self.target_pid));
        Ok(children)
    }

    // ★[LTP prctl05] 按名字按需生成子文件(comm/stat/status),使 walk 到 `.../comm` 时命中。
    //   默认 get_child 只读 inner.children,而 load_child_dentry 只返回 Vec 不落表,故须覆写。
    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        match name {
            "comm" => Some(self.make_pid_comm()),
            "cmdline" => Some(self.make_pid_cmdline()),
            "stat" => Some(self.make_pid_stat()),
            "status" => Some(self.make_pid_status()),
            "fd" => Some(self.make_pid_fd()),
            "fdinfo" => Some(self.make_pid_fdinfo()),
            "ns" => Some(PidNamespaceDir::new(self.target_pid)),
            _ => None,
        }
    }
}

impl PidProcDir {
    // ★[LTP prctl05] 建一个带 DIR inode 的 PidProcDir(仅供 /proc/self/task/<tid> 使用),
    //   使 walk 能下探其子项(comm 等)。DIR inode 用 TmpSysInode(DIR)+空内容,walk 只读 inode_type()。
    pub fn new_dir(name: &str, target_pid: usize) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::statm::Statm;
        let dir: Arc<dyn Dentry> = Arc::new(Self {
            inner: DentryInner::new(name, None),
            target_pid,
        });
        let dir_inode = TmpSysInode::new(InodeMode::DIR, Arc::new(Statm));
        dir.set_inode(dir_inode);
        dir.set_state(DentryState::USED);
        dir
    }
    fn make_pid_comm(&self) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::comm::Comm;
        let content = Comm::new_with_pid(self.target_pid);
        let inode = TmpSysInode::new(InodeMode::FILE, Arc::new(content));
        let dentry = TmpDentry::new("comm", None);
        dentry.set_inode(inode);
        dentry.set_state(DentryState::USED);
        dentry
    }

    fn make_pid_cmdline(&self) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::cmdline::Cmdline;
        let content = Cmdline::new_with_pid(self.target_pid);
        let inode = TmpSysInode::new(InodeMode::FILE, Arc::new(content));
        let dentry = TmpDentry::new("cmdline", None);
        dentry.set_inode(inode);
        dentry.set_state(DentryState::USED);
        dentry
    }

    /// Create a stat file dentry that targets self.target_pid
    fn make_pid_stat(&self) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::stat::Stat;
        let content = Stat::new_with_pid(self.target_pid);
        let inode = TmpSysInode::new(InodeMode::FILE, Arc::new(content));
        let dentry = TmpDentry::new("stat", None);
        dentry.set_inode(inode);
        dentry.set_state(DentryState::USED);
        dentry
    }

    /// Create a status file dentry that targets self.target_pid
    fn make_pid_status(&self) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::status::Status;
        let content = Status::new_with_pid(self.target_pid);
        let inode = TmpSysInode::new(InodeMode::FILE, Arc::new(content));
        let dentry = TmpDentry::new("status", None);
        dentry.set_inode(inode);
        dentry.set_state(DentryState::USED);
        dentry
    }

    fn make_pid_fd(&self) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::fd::FdDentry;
        let dentry = FdDentry::new_with_pid("fd", None, self.target_pid);
        use crate::fs::procfs::selfdir::statm::Statm;
        dentry.set_inode(TmpSysInode::new(InodeMode::DIR, Arc::new(Statm)));
        dentry.set_state(DentryState::USED);
        dentry
    }

    fn make_pid_fdinfo(&self) -> Arc<dyn Dentry> {
        use crate::fs::procfs::selfdir::fd::FdInfoDentry;
        let dentry = FdInfoDentry::new_with_pid("fdinfo", None, self.target_pid);
        use crate::fs::procfs::selfdir::statm::Statm;
        dentry.set_inode(TmpSysInode::new(InodeMode::DIR, Arc::new(Statm)));
        dentry.set_state(DentryState::USED);
        dentry
    }

    pub fn target_task(&self) -> Option<Arc<crate::task::task::TaskBlock>> {
        TASK_MANAGER.get_task(self.target_pid)
    }
}
