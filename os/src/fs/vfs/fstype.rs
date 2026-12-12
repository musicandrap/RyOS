//! VFS 文件系统类型

use alloc::{
    collections::btree_map::BTreeMap,
    string::{String, ToString},
    sync::Arc,
};

use crate::{devices::BlockDevice, sync::mutex::SpinNoIrqLock};

use super::{Dentry, SuperBlock};

pub struct FSTypeInner {
    /// 该文件系统类型的名称
    name: String,
    /// 已注册的各个超级块
    pub supers: SpinNoIrqLock<BTreeMap<String, Arc<dyn SuperBlock>>>,
}

impl FSTypeInner {
    pub fn new(name: &str) -> Self {
        // 起始时尚无任何挂载实例，supers 为空表。
        let supers = SpinNoIrqLock::new(BTreeMap::new());
        Self {
            name: name.to_string(),
            supers,
        }
    }
}

pub trait FSType: Send + Sync {
    /// 取出文件系统类型的基础数据
    fn inner(&self) -> &FSTypeInner;
    /// 挂载该文件系统的一个新实例
    fn mount(
        self: Arc<Self>,
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        flags: MountFlags,
        dev: Option<Arc<dyn BlockDevice>>,
    ) -> Option<Arc<dyn Dentry>>;
    /// Mount with filesystem-specific options already copied from userspace.
    /// Filesystems which do not expose an option backend reject non-empty
    /// maps instead of silently discarding requested semantics.
    fn mount_with_options(
        self: Arc<Self>,
        name: &str,
        parent: Option<Arc<dyn Dentry>>,
        flags: MountFlags,
        dev: Option<Arc<dyn BlockDevice>>,
        options: &BTreeMap<String, alloc::vec::Vec<u8>>,
    ) -> Option<Arc<dyn Dentry>> {
        if options.is_empty() {
            self.mount(name, parent, flags, dev)
        } else {
            None
        }
    }
    /// 卸载该文件系统的某个实例
    fn kill_sb(&self) -> isize;
    /// 返回文件系统名称
    fn name(&self) -> &str {
        &self.inner().name
    }
    /// 依据挂载路径查询对应的超级块
    fn get_sb(&self, abs_mount_path: &str) -> Option<Arc<dyn SuperBlock>> {
        let supers = self.inner().supers.lock();
        supers.get(abs_mount_path).cloned()
    }
    /// 注册一个新的超级块
    fn add_sb(&self, abs_mount_path: &str, super_block: Arc<dyn SuperBlock>) {
        let mut supers = self.inner().supers.lock();
        supers.insert(abs_mount_path.to_string(), super_block);
    }
    /// Atomically take ownership of a registered superblock.  Callers that
    /// publish mount-tree changes must perform this removal while holding the
    /// same mount/rename serialization lock, but may defer dropping the
    /// returned Arc until after namespace locks are released.
    fn take_sb(&self, abs_mount_path: &str) -> Option<Arc<dyn SuperBlock>> {
        self.inner().supers.lock().remove(abs_mount_path)
    }
    /// 按挂载路径移除已挂载的超级块
    fn remove_sb(&self, abs_mount_path: &str) {
        drop(self.take_sb(abs_mount_path));
    }
}

bitflags::bitflags! {
    pub struct FileSystemFlags:u32{
        /// 该文件系统必须依赖一个块设备
        const REQUIRES_DEV = 0x1;
        /// 挂载时所传入的选项为二进制格式
        const BINARY_MOUNTDATA = 0x2;
        /// 文件系统带有子类型，会从名称中解析出来并作为参数传入
        const HAS_SUBTYPE = 0x4;
        /// 允许 userns root 用户进行挂载
        const USERNS_MOUNT = 0x8;
        /// 禁用 fanotify 权限事件
        const DISALLOW_NOTIFY_PERM = 0x10;
        /// 该文件系统已支持 vfs 的 idmapping 机制
        const ALLOW_IDMAP = 0x20;
        /// 文件系统采用多粒度时间戳
        const MGTIME = 0x40;
        /// rename 过程中由文件系统自行处理 `d_move`
        const RENAME_DOES_D_MOVE = 0x8000;
    }
}

bitflags::bitflags! {
    pub struct MountFlags:u32 {
        /// 以只读方式挂载该文件系统
        const MS_RDONLY = 1;
        /// 对本文件系统上的可执行文件，exec(3) 会忽略 set-user-ID 与 set-group-ID 位
        const MS_NOSUID = 1 << 1;
        /// 禁止访问本文件系统上的设备特殊文件
        const MS_NODEV = 1 << 2;
        /// 禁止在本文件系统上运行程序
        const MS_NOEXEC = 1 << 3;
        /// 写入会立即同步到文件系统（参见 open(2) 中 O_SYNC 的说明）
        const MS_SYNCHRONOUS = 1 << 4;
        /// 修改一个已挂载文件系统的标志
        const MS_REMOUNT = 1 << 5;
        /// 允许在该文件系统上使用强制锁
        const MS_MANDLOCK = 1 << 6;
        /// 目录修改操作同步进行
        const MS_DIRSYNC = 1 << 7;
        /// 不跟随符号链接
        const MS_NOSYMFOLLOW = 1 << 8;
        /// 不更新访问时间
        const MS_NOATIME = 1 << 10;
        /// 不更新目录的访问时间
        const MS_NODEIRATIME = 1 << 11;
        const MS_BIND = 1 << 12;
        const MS_MOVE = 1 << 13;
        const MS_REC = 1 << 14;
        /// 抑制部分内核打印信息
        const MS_SILENT = 1 << 15;
        /// VFS 不再应用 umask
        const MS_POSIXACL = 1 << 16;
        /// 切换为不可绑定（unbindable）
        const MS_UNBINDABLE = 1 << 17;
        /// 切换为私有（private）
        const MS_PRIVATE = 1 << 18;
        /// 切换为从属（slave）
        const MS_SLAVE = 1 << 19;
        /// 切换为共享（shared）
        const MS_SHARED = 1 << 20;
        /// 相对 mtime/ctime 来更新 atime
        const MS_RELATIME = 1 << 21;
        /// 表明这是一次 kern_mount 调用
        const MS_KERNMOUNT = 1 << 22;
        /// 更新 inode 的 I_version 字段
        const MS_I_VERSION = 1 << 23;
        /// 始终执行 atime 更新
        const MS_STRICTATIME = 1 << 24;
        /// 惰性地更新磁盘上的 [acm]times
        const MS_LAZYTIME = 1 << 25;
        /// 这些 sb 标志仅供内核内部使用
        const MS_SUBMOUNT = 1 << 26;
        const MS_NOREMOTELOCK = 1 << 27;
        const MS_NOSEC = 1 << 28;
        const MS_BORN = 1 << 29;
        const MS_ACTIVE = 1 << 30;
        const MS_NOUSER = 1 << 31;
    }
}
