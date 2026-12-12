//! Tmp file system

use alloc::sync::Arc;

use super::{fs::CNXFS, vfs::Dentry};

pub mod dentry;
pub mod file;
pub mod fstype;
pub mod inode;
pub mod superblock;

/// init the /tmp
pub fn init_tmpfs(root_dentry: Arc<dyn Dentry>) {
    if let Some(inode) = root_dentry.inode() {
        inode
            .inode_inner()
            .set_mode(CNXFS::sticky_public_dir_mode());
    }
}
