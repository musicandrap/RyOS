use alloc::string::String;
use alloc::{format, string::ToString, sync::Arc, vec::Vec};

use crate::fs::tmpfs::file::TmpFile;
use crate::fs::vfs::Inode;
use crate::fs::{Kstat, StatxTimestamp, Xstat, XstatMask};
use crate::{
    fs::{
        tmpfs::{
            dentry::TmpDentry,
            inode::{InodeContent, TmpSysInode},
        },
        vfs::{inode::InodeMode, Dentry, DentryInner, DentryState, InodeInner},
    },
    syscall::SysError,
    task::current_task,
};
// ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/fs/procfs/selfdir/fd.rs

pub struct FdDentry {
    inner: DentryInner,
    target_pid: Option<usize>,
}

unsafe impl Send for FdDentry {}
unsafe impl Sync for FdDentry {}

impl FdDentry {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        let node = Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: None,
        });
        node
        // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/fs/procfs/selfdir/fd.rs
    }
    pub fn new_with_pid(
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        target_pid: usize,
    ) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: Some(target_pid),
        })
    }

    fn target_task(&self) -> Option<Arc<crate::task::task::TaskBlock>> {
        match self.target_pid {
            Some(pid) => crate::task::manager::TASK_MANAGER.get_task(pid),
            None => current_task().cloned(),
        }
    }
}

impl Dentry for FdDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }
    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        let node = Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: self.target_pid,
        });
        node
    }

    fn open(
        self: Arc<Self>,
        _flags: crate::fs::OpenFlags,
    ) -> Option<Arc<dyn crate::fs::vfs::File>> {
        Some(TmpFile::new_arc(self.clone()))
    }

    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        let mut entries: Vec<Arc<dyn Dentry>> = Vec::new();
        let cur = self.target_task().ok_or(SysError::ENOENT)?;
        cur.with_fd_table(|table| {
            let slots = &table.fd_table;
            let present = slots
                .iter()
                .enumerate()
                .filter_map(|(idx, slot)| slot.as_ref().map(|entry| (idx, entry)));
            present.for_each(|(idx, entry)| {
                let label = idx.to_string();
                let dent = TmpDentry::new(&label, None);
                let target = entry.file.file_inner().dentry.clone();
                let link_inode = FdChildInode::new(target);
                dent.set_inode(link_inode);
                entries.push(dent);
            });
        });
        Ok(entries)
    }

    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        let cur = self.target_task()?;
        cur.with_fd_table(|table| {
            let slots = &table.fd_table;
            slots.iter().enumerate().find_map(|(idx, slot)| {
                let entry = slot.as_ref()?;
                let label = idx.to_string();
                match label == name {
                    false => None,
                    true => {
                        let dent = TmpDentry::new(&name, None);
                        let target = entry.file.file_inner().dentry.clone();
                        let link_inode = FdChildInode::new(target);
                        dent.set_inode(link_inode);
                        Some(dent)
                    }
                }
            })
        })
    }
}

pub struct FdInfoDentry {
    inner: DentryInner,
    target_pid: Option<usize>,
}

unsafe impl Send for FdInfoDentry {}
unsafe impl Sync for FdInfoDentry {}

impl FdInfoDentry {
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: None,
        })
    }

    pub fn new_with_pid(
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        target_pid: usize,
    ) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: Some(target_pid),
        })
    }

    fn target_task(&self) -> Option<Arc<crate::task::task::TaskBlock>> {
        match self.target_pid {
            Some(pid) => crate::task::manager::TASK_MANAGER.get_task(pid),
            None => current_task().cloned(),
        }
    }
}

impl Dentry for FdInfoDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            target_pid: self.target_pid,
        })
    }

    fn open(
        self: Arc<Self>,
        _flags: crate::fs::OpenFlags,
    ) -> Option<Arc<dyn crate::fs::vfs::File>> {
        Some(TmpFile::new_arc(self.clone()))
    }

    fn load_child_dentry(self: Arc<Self>) -> Result<Vec<Arc<dyn Dentry>>, SysError> {
        let mut entries: Vec<Arc<dyn Dentry>> = Vec::new();
        let cur = self.target_task().ok_or(SysError::ENOENT)?;
        cur.with_fd_table(|table| {
            let occupied = (0..table.fd_table.len()).filter(|&idx| table.fd_table[idx].is_some());
            for idx in occupied {
                let label = idx.to_string();
                let dent = TmpDentry::new(&label, None);
                let body = Arc::new(FdInfoContent { fd: idx });
                let info_inode = TmpSysInode::new(InodeMode::FILE, body);
                dent.set_inode(info_inode);
                entries.push(dent);
            }
        });
        Ok(entries)
    }

    fn get_child(&self, name: &str) -> Option<Arc<dyn Dentry>> {
        let cur = self.target_task()?;
        cur.with_fd_table(|table| {
            let hit = (0..table.fd_table.len())
                .find(|&idx| table.fd_table[idx].is_some() && idx.to_string() == name);
            hit.map(|idx| {
                let dent = TmpDentry::new(name, None);
                let body = Arc::new(FdInfoContent { fd: idx });
                let info_inode = TmpSysInode::new(InodeMode::FILE, body);
                dent.set_inode(info_inode);
                dent
            })
        })
    }
}

struct FdInfoContent {
    fd: usize,
}

impl InodeContent for FdInfoContent {
    fn serialize(&self) -> String {
        format!("pos:\t0\nflags:\t0100000\nmnt_id:\t1\nfd:\t{}\n", self.fd)
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/procfs/selfdir/fd.rs
    }
}

pub struct FdChildInode {
    inner: InodeInner,
    target: Arc<dyn Dentry>,
}

impl FdChildInode {
    pub fn new(target: Arc<dyn Dentry>) -> Arc<Self> {
        let base = InodeInner::new(None, InodeMode::LINK, 0);
        Arc::new(Self {
            inner: base,
            target,
        })
    }
}

impl Inode for FdChildInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn magic_link_target(&self) -> Option<Arc<dyn Dentry>> {
        Some(self.target.clone())
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let meta = self.inode_inner();
        Kstat {
            st_dev: 0,
            st_ino: meta.ino as u64,
            st_mode: meta.mode().bits() as _,
            st_nlink: meta.nlink() as u32,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            _pad0: 0,
            st_size: meta.size() as _,
            _pad1: 0,
            st_blksize: 0,
            st_blocks: 0,
            st_atime_sec: meta.atime().tv_sec as _,
            st_atime_nsec: meta.atime().tv_nsec as _,
            st_mtime_sec: meta.mtime().tv_sec as _,
            st_mtime_nsec: meta.mtime().tv_nsec as _,
            st_ctime_sec: meta.ctime().tv_sec as _,
            st_ctime_nsec: meta.ctime().tv_nsec as _,
        }
    }

    fn getxattr(&self, want: crate::fs::XstatMask) -> crate::fs::Xstat {
        const SUPPORTED_MASK: XstatMask = XstatMask::from_bits_truncate({
            XstatMask::STATX_BLOCKS.bits
                | XstatMask::STATX_ATIME.bits
                | XstatMask::STATX_CTIME.bits
                | XstatMask::STATX_MTIME.bits
                | XstatMask::STATX_NLINK.bits
                | XstatMask::STATX_MODE.bits
                | XstatMask::STATX_SIZE.bits
                | XstatMask::STATX_INO.bits
                | XstatMask::STATX_MNT_ID.bits
        });
        let answered = match want & SUPPORTED_MASK {
            narrowed => narrowed.bits | XstatMask::STATX_MNT_ID.bits,
        };
        let meta = self.inode_inner();
        Xstat {
            stx_mask: answered,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_nlink: meta.nlink() as u32,
            stx_uid: 0,
            stx_gid: 0,
            stx_mode: meta.mode().bits() as _,
            stx_ino: meta.ino as u64,
            stx_size: meta.size() as _,
            stx_blocks: 0,
            stx_attributes_mask: 0,
            stx_atime: StatxTimestamp {
                tv_sec: meta.atime().tv_sec as _,
                tv_nsec: meta.atime().tv_nsec as _,
                _reserved: 0,
            },
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
            },
            stx_ctime: StatxTimestamp {
                tv_sec: meta.ctime().tv_sec as _,
                tv_nsec: meta.ctime().tv_nsec as _,
                _reserved: 0,
            },
            stx_mtime: StatxTimestamp {
                tv_sec: meta.mtime().tv_sec as _,
                tv_nsec: meta.mtime().tv_nsec as _,
                _reserved: 0,
            },
            stx_rdev_major: 0,
            stx_rdev_minor: 0,
            stx_dev_major: 0,
            stx_dev_minor: 0,
            stx_mnt_id: 1,
            stx_dio_mem_align: 0,
            std_dio_offset_align: 0,
            stx_subvol: 0,
            stx_atomic_write_unit_min: 0,
            stx_atomic_write_unit_max: 0,
            stx_atomic_write_segments_max: 0,
            stx_dio_read_offset_align: 0,
            stx_spare3: [0; 9],
        }
    }

    fn readlink(&self) -> Result<String, SysError> {
        let mut path = self.target.path();
        if self.target.is_disconnected() {
            path.push_str(" (deleted)");
        }
        Ok(path)
    }
}
