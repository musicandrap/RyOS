//! /proc/mounts file

use core::cmp;

use alloc::boxed::Box;
use alloc::{
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
};
use async_trait::async_trait;

use crate::{
    config::BLOCK_SIZE,
    fs::{
        tmpfs::inode::InodeContent,
        vfs::{inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode, InodeInner},
        Kstat, OpenFlags, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::SysError,
};

pub struct MountInfo;

impl MountInfo {
    pub fn new() -> Self {
        Self {}
    }
}

pub struct SelfMountInfo;

impl SelfMountInfo {
    pub fn new() -> Self {
        Self {}
    }
}

impl InodeContent for MountInfo {
    fn serialize(&self) -> String {
        let mut res = String::new();
        let Some(task) = crate::task::current_task() else {
            return res;
        };
        let namespace = task.mount_namespace();
        let mounts = namespace.lock().mount_snapshot();
        for mount in mounts {
            let source = if mount.source.is_empty() {
                mount.fs_type.as_str()
            } else {
                mount.source.as_str()
            };
            let options = if mount.attr & 1 != 0 { "ro" } else { "rw" };
            res.push_str(&format!(
                "{} {} {} {} 0 0\n",
                source, mount.target, mount.fs_type, options
            ));
        }
        res
    }
}

impl InodeContent for SelfMountInfo {
    fn serialize(&self) -> String {
        let mut res = String::new();
        let Some(task) = crate::task::current_task() else {
            return res;
        };
        let namespace = task.mount_namespace();
        let mounts = namespace.lock().mount_snapshot();
        for mount in mounts {
            let source = if mount.source.is_empty() {
                mount.fs_type.as_str()
            } else {
                mount.source.as_str()
            };
            let options = if mount.attr & 1 != 0 { "ro" } else { "rw" };
            res.push_str(&format!(
                "{} {} 0:0 / {} {} - {} {} {}\n",
                mount.id, mount.parent_id, mount.target, options, mount.fs_type, source, options
            ));
        }
        if res.is_empty() {
            res.push_str("1 1 0:0 / / rw - proc proc rw\n");
        }
        res
    }
}

pub fn list_mounts() -> String {
    MountInfo::new().serialize()
}
