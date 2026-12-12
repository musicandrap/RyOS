//! VFS
//! RyOS 的虚拟文件系统层
//! 任何文件系统只要实现 VFS 提供的 trait，即可接入 RyOS

// 五个子模块共同构成 VFS 抽象：dentry/inode 描述目录项与索引节点，
// file 是打开文件对象，superblock/fstype 负责挂载与文件系统注册。
pub mod dentry;
pub mod file;
pub mod fstype;
pub mod inode;
pub mod superblock;

// 把各子模块里最常用的 trait 与内部结构统一上提到 vfs 命名空间。
pub use dentry::{Dentry, DentryInner, DentryState, DCACHE};
pub use file::{File, FileShared};
pub use inode::{Inode, InodeInner, RenameOutcome};
pub use superblock::{SuperBlock, SuperBlockInner};
