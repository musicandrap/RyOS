//! VFS 超级块
//!
use alloc::{
    string::ToString,
    sync::{Arc, Weak},
};
use spin::Once;

use crate::devices::BlockDevice;
use crate::fs::vfs::Inode;
use crate::fs::StatFs;

use super::fstype::FSType;
use super::Dentry;

/// 所有文件系统超级块共用的基础数据
pub struct SuperBlockInner {
    /// 该文件系统所依附的块设备
    pub device: Option<Arc<dyn BlockDevice>>,
    /// 所属的文件系统类型
    pub fs_type: Weak<dyn FSType>,
    /// 弱指向挂载点的根 dentry。inode 强持有本超级块，因此这里
    /// 必须保持弱引用以避免 `superblock -> root -> inode -> superblock` 环。
    pub root: Once<Weak<dyn Dentry>>,
}

impl SuperBlockInner {
    /// 基于给定块设备构造超级块基础数据
    pub fn new(device: Option<Arc<dyn BlockDevice>>, fs_type: Arc<dyn FSType>) -> Self {
        // root 暂留空，待挂载完成后由 set_root_dentry 一次性写入。
        let fs_type = Arc::downgrade(&fs_type);
        Self {
            device,
            fs_type,
            root: Once::new(),
        }
    }
}

/// 留给各文件系统实现的超级块 trait
pub trait SuperBlock: Send + Sync {
    /// 取出超级块的内部数据
    fn inner(&self) -> &SuperBlockInner;
    /// 获取根目录 inode（仅在构造阶段使用）
    fn get_root_inode(&self, name: &str) -> Arc<dyn Inode>;
    /// Return live filesystem geometry for statfs(2).  Memory-backed
    /// filesystems use the frame allocator as their capacity source; native
    /// disk filesystems override this through their inode implementation,
    /// which owns the mounted native filesystem instance.
    fn statfs(&self) -> StatFs {
        let fs_name = self
            .inner()
            .fs_type
            .upgrade()
            .map(|fs| fs.name().to_string())
            .unwrap_or_default();
        crate::fs::virtual_statfs(&fs_name)
    }
    /// 设置根 dentry（Once 保证只生效一次）
    fn set_root_dentry(&self, root: Arc<dyn Dentry>) {
        self.inner().root.call_once(move || Arc::downgrade(&root));
    }
    /// 根 dentry 可能在懒卸载后先于被活动 inode 持有的超级块销毁。
    /// 需要处理该正常生命周期状态的调用者应使用此无 panic 接口。
    fn try_root(&self) -> Option<Arc<dyn Dentry>> {
        self.inner().root.get().and_then(Weak::upgrade)
    }
    /// 取得根 dentry
    fn root(&self) -> Arc<dyn Dentry> {
        self.try_root()
            .expect("superblock root dentry is no longer live")
        // ★[借鉴·Chronix] 下 16 行沿用自 Chronix:os/src/fs/vfs/superblock.rs
    }
}
