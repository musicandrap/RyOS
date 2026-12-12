//! native FAT32 文件系统核心。
//!
//! 镜像 ext4_native::native 的结构:FatFs 持块设备 + 复用 ext4_native 的块缓存 + BPB 几何
//! + 一把全局 FatAllocator 锁(FAT 表是唯一序列化点)+ inode 缓存(同 ino 复用同实例,
//! 使 per-inode 锁生效)。读类操作不持分配器锁;alloc/free 在分配器锁内。

use alloc::collections::BTreeMap;
use alloc::sync::Arc;

use crate::fs::ext4_native::native::block_cache::BlockCache;
use crate::sync::mutex::SpinSmpLock;

pub mod bpb;
pub mod dir;
pub mod fat;
pub mod inode;

pub use inode::{FatInode, FatMeta, ROOT_INO};

use bpb::Bpb;
use fat::FatAllocator;

/// native FAT32 文件系统实例。
pub struct FatFs {
    /// 卷几何（挂载后只读）。
    pub bpb: Bpb,
    pub block_device: Arc<dyn crate::devices::BlockDevice>,
    /// per-FS 扇区缓存（复用 ext4_native 的 16 路分桶 BlockCache，block_size=每扇区字节）。
    pub block_cache: Arc<BlockCache>,
    /// ★ FAT 表分配锁——FAT 的全局序列化点（FSInfo 提示量 + 挑空闲簇）。
    pub fat_allocator: SpinSmpLock<FatAllocator>,
    /// inode 缓存: 稳定 ino → Arc<FatInode>（同实例 = 同 per-inode 锁 + 同 FilePageCache）。
    pub inode_cache: SpinSmpLock<BTreeMap<u32, Arc<FatInode>>>,
}

impl FatFs {
    /// 挂载：读 BPB + FSInfo，构造块缓存与分配器。
    pub fn mount(block_device: Arc<dyn crate::devices::BlockDevice>) -> Arc<Self> {
        let bpb = Bpb::read(&*block_device);
        let cache = Arc::new(BlockCache::new(bpb.bytes_per_sector as usize));
        let (next_free, free_count) = fat::read_fsinfo(&*block_device, &cache, &bpb);
        log::info!(
            "[FatNative] mount: bytes/sec={} sec/clus={} total_clusters={} root_cluster={} free={}",
            bpb.bytes_per_sector,
            bpb.sectors_per_cluster,
            bpb.total_clusters,
            bpb.root_cluster,
            free_count
        );
        Arc::new(Self {
            bpb,
            block_device,
            block_cache: cache,
            fat_allocator: SpinSmpLock::new(FatAllocator::new(next_free, free_count)),
            inode_cache: SpinSmpLock::new(BTreeMap::new()),
        })
    }

    /// 经 inode 缓存获取/创建 inode 实例（双检 + 复用，保证同 ino 同实例）。
    pub fn get_inode(self: Arc<Self>, ino: u32, meta: FatMeta, path: &str) -> Arc<FatInode> {
        {
            let cache = self.inode_cache.lock();
            if let Some(existing) = cache.get(&ino) {
                return existing.clone();
            }
        }
        let new_inode = FatInode::new(self.clone(), ino, meta, path);
        let mut cache = self.inode_cache.lock();
        if let Some(existing) = cache.get(&ino) {
            return existing.clone();
        }
        cache.insert(ino, new_inode.clone());
        new_inode
    }

    /// 从 inode 缓存移除（unlink 时调用）。
    pub fn evict_inode(&self, ino: u32) {
        self.inode_cache.lock().remove(&ino);
    }

    /// Drain this volume's block-cache generations and place a real device
    /// persistence barrier after them.  This is used by FAT fsync/fdatasync;
    /// it is intentionally volume-scoped because FAT has no journal or
    /// per-inode ordered-data transaction boundary.
    pub async fn flush_all_async(&self) -> crate::devices::DevResult<()> {
        loop {
            let flushed = self
                .block_cache
                .flush_some_async(self.block_device.clone(), 32)
                .await?;
            if !self.block_cache.has_dirty_or_writeback() {
                break;
            }
            if flushed == 0 {
                crate::utils::async_utils::yield_now().await;
            }
        }
        self.block_device.flush_async().await
    }
}
