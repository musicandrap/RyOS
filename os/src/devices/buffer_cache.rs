use alloc::{
    collections::btree_map::BTreeMap,
    sync::Arc,
    vec::{self, Vec},
};
use hal::{addr::RangePPNHal, allocator::FrameAllocatorTrackerExt, util::smart_point::StrongArc};
use log::info;

use crate::{
    config::{BLOCK_SIZE, PAGE_SIZE},
    devices::{buffer_cache, BlockDevice},
    mm::{allocator::FrameAllocator, FrameTracker},
    sync::mutex::SpinNoIrqLock,
};

// 块缓存空间直接向帧分配器申请
// 块号的位布局如下：
// |------------ Block id -----------|
// |- Page index -|- in page offset -|
// |--- 64 : 3 ---|----- 2 : 0 ------|

pub struct BufferCache {
    // 块号 -> 缓存该块所在页的指针
    buffer_cache: SpinNoIrqLock<BTreeMap<usize, Arc<BlockPage>>>,
}

impl BufferCache {
    pub fn new() -> Self {
        Self {
            buffer_cache: SpinNoIrqLock::new(BTreeMap::new()),
        }
    }
    /// 取得底层缓存表本身
    // ★[借鉴·Chronix] 下 12 行沿用自 Chronix:os/src/devices/buffer_cache.rs
    pub fn get_block_pages(&self) -> &SpinNoIrqLock<BTreeMap<usize, Arc<BlockPage>>> {
        &self.buffer_cache
    }
    pub fn get_block_page(&self, page_index: usize) -> Option<Arc<BlockPage>> {
        self.buffer_cache.lock().get(&page_index).cloned()
    }
    pub fn insert_block_page(&self, page_index: usize, page: Arc<BlockPage>) {
        self.buffer_cache.lock().insert(page_index, page);
    }
}

pub struct BlockPage {
    /// 一个物理页能容纳若干个块
    pub frame: StrongArc<FrameTracker>,
    pub page_index: usize,
    /// 预留位，将来可借此实现预读
    pub is_loaded: SpinNoIrqLock<[bool; 8]>,
}

impl BlockPage {
    pub fn new(page_index: usize) -> Arc<Self> {
        let tracker = FrameAllocator
            .alloc_tracker(1)
            .expect("[BlockPage]: allocating page failed");
        tracker.range_ppn.get_slice_mut::<u8>().fill(0);
        Arc::new(Self {
            page_index,
            frame: StrongArc::new(tracker),
            is_loaded: SpinNoIrqLock::new([false; 8]),
        })
    }

    pub fn frame(&self) -> StrongArc<FrameTracker> {
        self.frame.clone()
    }

    pub fn write_block_one(&self, in_page_offset: usize, buf: &[u8]) {
        assert_eq!(buf.len() % BLOCK_SIZE, 0);
        let bytes = self.frame.range_ppn.get_slice_mut::<u8>();
        let lo = BLOCK_SIZE * in_page_offset;
        let hi = BLOCK_SIZE * (in_page_offset + 1);
        bytes[lo..hi].copy_from_slice(&buf[..BLOCK_SIZE]);
    }

    pub fn read_block_one(&self, in_page_offset: usize, buf: &mut [u8]) {
        assert_eq!(buf.len() % BLOCK_SIZE, 0);
        let bytes = self.frame.range_ppn.get_slice_mut::<u8>();
        let lo = BLOCK_SIZE * in_page_offset;
        let hi = BLOCK_SIZE * (in_page_offset + 1);
        buf[..BLOCK_SIZE].copy_from_slice(&bytes[lo..hi]);
    }
}

impl dyn BlockDevice {
    /// 把 `block_id` 对应的 BLOCK_SIZE 区段从底层设备直读进 `page` 物理帧的 `[lo, hi)`
    /// 槽位，并把 `in_page_offset` 标记为已载入。仅在该块尚未载入时调用。
    #[inline]
    fn fill_block_slot(&self, page: &Arc<BlockPage>, block_id: usize, in_page_offset: usize) {
        let (lo, hi) = (
            BLOCK_SIZE * in_page_offset,
            BLOCK_SIZE * (in_page_offset + 1),
        );
        // 该块尚未载入：从底层设备读到物理帧
        let tracker = page.frame();
        let region = &mut tracker.range_ppn.get_slice_mut::<u8>()[lo..hi];
        self.direct_read_block(block_id, region);
        // 标记为已载入
        page.is_loaded.lock()[in_page_offset] = true;
    }

    pub fn read_block(&self, block_id: usize, buf: &mut [u8]) {
        let Some(cache) = self.buffer_cache() else {
            self.direct_read_block(block_id, buf);
            return;
        };
        let span = PAGE_SIZE / BLOCK_SIZE;
        let (page_idx, in_page_offset) = (block_id / span, block_id % span);
        match cache.get_block_page(page_idx) {
            Some(cached) => {
                // 页已在缓存中
                if !cached.is_loaded.lock()[in_page_offset] {
                    self.fill_block_slot(&cached, block_id, in_page_offset);
                }
                cached.read_block_one(in_page_offset, buf);
            }
            None => {
                // 页不在缓存中，等同于页命中但块未命中的处理流程
                let fresh = BlockPage::new(page_idx);
                self.fill_block_slot(&fresh, block_id, in_page_offset);
                fresh.read_block_one(in_page_offset, buf);
                cache.insert_block_page(page_idx, fresh);
            }
        }
    }

    pub fn write_block(&self, block_id: usize, buf: &[u8]) {
        let Some(cache) = self.buffer_cache() else {
            self.direct_write_block(block_id, buf);
            return;
        };
        let span = PAGE_SIZE / BLOCK_SIZE;
        let (page_idx, in_page_offset) = (block_id / span, block_id % span);
        match cache.get_block_page(page_idx) {
            Some(cached) => {
                // 页已在缓存中
                if !cached.is_loaded.lock()[in_page_offset] {
                    self.fill_block_slot(&cached, block_id, in_page_offset);
                }
                cached.write_block_one(in_page_offset, buf);
            }
            None => {
                // 页不在缓存中：当前实现把新分配页的全零槽位先 direct_write_block 写到设备，再仅把数据写入缓存（与读路径的回填流程不同）
                let fresh = BlockPage::new(page_idx);
                let (lo, hi) = (
                    BLOCK_SIZE * in_page_offset,
                    BLOCK_SIZE * (in_page_offset + 1),
                );
                let tracker = fresh.frame();
                let region = &mut tracker.range_ppn.get_slice_mut::<u8>()[lo..hi];
                self.direct_write_block(block_id, region);
                fresh.is_loaded.lock()[in_page_offset] = true;
                fresh.write_block_one(in_page_offset, buf);
                cache.insert_block_page(page_idx, fresh);
            }
        }
    }
}
