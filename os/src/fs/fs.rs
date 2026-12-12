//! RyOS 通用文件系统接口
//! 对外提供一组基础的文件操作能力

use alloc::sync::Arc;

use crate::{
    fs::{
        tmpfs::{
            dentry::TmpDentry,
            inode::{InodeContent, TmpInode, TmpSysInode},
        },
        vfs::{
            dentry::{global_find_dentry, global_update_dentry, global_update_path},
            inode::InodeMode,
            Dentry, File, DCACHE,
        },
        OpenFlags, SuperBlock,
    },
    net::socket::{Socket, SocketDentry, SocketInode},
    syscall::{SysError, SysResult},
    utils::{abs_path_to_name, abs_path_to_parent},
};

pub struct CNXFS;

/// 一组简洁的对外接口
impl CNXFS {
    fn build_dir_mode(
        owner_writable: bool,
        group_writable: bool,
        other_writable: bool,
        with_sticky: bool,
    ) -> InodeMode {
        let mut perm = InodeMode::DIR
            | InodeMode::OWNER_READ
            | InodeMode::OWNER_EXEC
            | InodeMode::GROUP_READ
            | InodeMode::GROUP_EXEC
            | InodeMode::OTHER_READ
            | InodeMode::OTHER_EXEC;
        if owner_writable {
            perm |= InodeMode::OWNER_WRITE;
        }
        if group_writable {
            perm |= InodeMode::GROUP_WRITE;
        }
        if other_writable {
            perm |= InodeMode::OTHER_WRITE;
        }
        if with_sticky {
            perm |= InodeMode::STICKY;
        }
        perm
    }

    pub fn sys_dir_mode() -> InodeMode {
        Self::build_dir_mode(true, false, false, false)
    }

    pub fn public_dir_mode() -> InodeMode {
        Self::build_dir_mode(true, true, true, false)
    }

    pub fn sticky_public_dir_mode() -> InodeMode {
        Self::build_dir_mode(true, true, true, true)
    }

    /// 打开一个已存在的文件
    pub fn open_file(absolute_path: &str) -> Result<Arc<dyn File>, SysError> {
        let entry = global_find_dentry(absolute_path)?;
        let opened = entry.open(OpenFlags::empty()).ok_or(SysError::EINVAL)?;
        Ok(opened)
    }

    /// 尝试打开文件，若不存在则创建
    /// 1. 要求父目录必须已经存在
    /// 2. 只接受绝对路径
    pub fn open_or_create_file(
        target_path: &str,
        mode: InodeMode,
    ) -> Result<Arc<dyn File>, SysError> {
        let entry = global_find_dentry(target_path)?;
        if entry.is_negative() {
            if abs_path_to_name(&target_path).unwrap() != abs_path_to_name(&entry.path()).unwrap() {
                return Err(SysError::ENOENT);
            }
            let opened = match mode.get_type() {
                InodeMode::FILE => {
                    let parent_dentry = entry.parent().unwrap();
                    let created_inode = parent_dentry
                        .inode()
                        .ok_or(SysError::EINVAL)?
                        .create(&entry.name(), mode)?;
                    entry.set_inode(created_inode);
                    parent_dentry.add_child(entry.clone());
                    entry.open(OpenFlags::empty()).expect("should not failed")
                }
                InodeMode::SOCKET => {
                    let parent_dentry = entry.parent().unwrap();
                    let sock_inode = Arc::new(SocketInode::new());
                    let sock_dentry = Arc::new(SocketDentry::new(
                        &entry.name(),
                        Some(parent_dentry.clone()),
                    ));
                    sock_dentry.set_inode(sock_inode);
                    parent_dentry.add_child(sock_dentry.clone());
                    DCACHE
                        .wlock()
                        .insert(sock_dentry.path(), sock_dentry.clone());
                    sock_dentry
                        .open(OpenFlags::empty())
                        .expect("should not failed")
                }
                _ => return Err(SysError::EOPNOTSUPP),
            };
            Ok(opened)
        } else {
            let opened = entry.open(OpenFlags::empty()).ok_or(SysError::EINVAL)?;
            return Ok(opened);
        }
    }

    /// 辅助函数：创建一个系统目录
    pub fn create_sys_dir(
        name: &str,
        sb: Arc<dyn SuperBlock>,
        parent: Arc<dyn Dentry>,
    ) -> Arc<dyn Dentry> {
        let dir_dentry = TmpDentry::new(name, Some(parent.clone()));
        let dir_inode = TmpInode::new(sb.clone(), Self::sys_dir_mode());
        dir_dentry.set_inode(dir_inode);
        parent.add_child(dir_dentry.clone());
        dir_dentry
    }

    /// 辅助函数：创建一个系统文件
    pub fn create_sys_file(
        contents: Arc<dyn InodeContent>,
        name: &str,
        parent: Arc<dyn Dentry>,
    ) -> Arc<dyn Dentry> {
        let file_dentry = TmpDentry::new(name, Some(parent.clone()));
        let file_inode = TmpSysInode::new(InodeMode::FILE, contents);
        file_dentry.set_inode(file_inode);
        parent.add_child(file_dentry.clone());
        file_dentry
    }
}
