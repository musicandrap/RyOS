#![allow(dead_code)]

pub mod buffer_cache;
pub mod manager;
pub mod mmio;
pub mod net;
pub mod pci;
pub mod plic;
pub mod sdio;
pub mod serial;
use crate::net::wire_util::DeviceCapabilities;
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use async_trait::async_trait;
use core::{any::Any, arch::global_asm, ops::Range};
use downcast_rs::DowncastSync;
use hal::println;
use manager::DeviceRegistry;
use net::{MacAddr, NetBuffer};
use serial::scan_char_device;
use spin::Once;

use crate::{devices::buffer_cache::BufferCache, sync::mutex::SpinNoIrqLock};
use lazy_static::lazy_static;

/// 设备的通用分类
// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/devices/mod.rs
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DeviceType {
    Block,
    Char,
    Net,
    Display,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, PartialOrd, Ord)]
#[repr(usize)]
pub enum DevMajor {
    Serial = 4,
    Block = 8,
    Net = 9,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeviceId {
    /// 主设备号
    pub major: DevMajor,
    /// 次设备号，用于区分同一类型下的不同设备实例
    pub minor: usize,
}

impl DeviceId {
    /// 将主、次设备号编码成单个 usize
    pub fn makedev(&self) -> usize {
        let hi = ((self.major as usize) & 0xfff) << 8;
        let lo = self.minor & 0xff;
        hi | lo
    }
}

/// 任意设备共用的元数据
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// 设备 id
    pub dev_id: DeviceId,
    /// 设备名称
    pub name: String,
    /// 是否需要映射；为 false 时设备管理器不会对其建立映射
    pub need_mapping: bool,
    /// MMIO 起始地址范围
    pub mmio_ranges: Vec<Range<usize>>,
    /// 中断号
    pub irq_no: Option<usize>,
    /// 设备类型（TODO：或许与 DevMajor 有重复）
    pub dtype: DeviceType,
}

/// 设备操作失败时使用的错误类型
#[derive(Debug)]
pub enum DeviceErr {
    /// 目标实体已存在
    AlreadyExists,
    /// 非阻塞接口下提示稍后重试
    Again,
    /// 内部状态异常
    BadState,
    /// 参数非法
    InvalidParam,
    /// 输入输出错误
    Io,
    /// 空间不足，无法分配内存（DMA）
    NoMemory,
    /// 设备或资源正忙
    ResourceBusy,
    /// 该操作不被支持或尚未实现
    Unsupported,
}

/// 专用于设备操作的 `Result` 别名
pub type DevResult<T = ()> = Result<T, DeviceErr>;

pub trait Device: Sync + Send + DowncastSync {
    fn meta(&self) -> &DeviceInfo;

    fn init(&self) {
        // 默认实现什么都不做
    }

    fn handle_irq(&self);

    fn dev_id(&self) -> DeviceId {
        self.meta().dev_id
    }

    fn name(&self) -> &str {
        &self.meta().name
    }

    fn mmio_ranges(&self) -> &Vec<Range<usize>> {
        &self.meta().mmio_ranges
    }

    fn irq_no(&self) -> Option<usize> {
        self.meta().irq_no
    }

    fn dtype(&self) -> DeviceType {
        self.meta().dtype
    }

    fn as_blk(self: Arc<Self>) -> Option<Arc<dyn BlockDevice>> {
        None
    }

    fn as_char(self: Arc<Self>) -> Option<Arc<dyn CharDevice>> {
        None
    }

    fn as_net(self: Arc<Self>) -> Option<Arc<dyn NetDevice>> {
        None
    }
}

/// 块设备 trait：以块为单位进行读写
pub trait BlockDevice: Send + Sync + Any {
    fn size(&self) -> u64;

    fn buffer_cache(&self) -> Option<Arc<BufferCache>>;

    fn block_size(&self) -> usize;

    /// 把一个块的数据读入缓冲区
    fn direct_read_block(&self, block_id: usize, buf: &mut [u8]);

    /// 把缓冲区的数据写入一个块
    fn direct_write_block(&self, block_id: usize, buf: &[u8]);

    // ★ 设计要点：异步块 I/O 服务于 native ext4 的块缓存——按"提交→让出→完成"的方式推进，
    //   从而不阻塞所在的核；缺省实现退化为同步调用。
    //   native ext4 无论单核还是 SMP 都统一经由此 trait。SMP VirtIO
    //   使用请求拥有型堆缓冲实现真多在途 I/O；其他驱动保留同步 fallback。
    /// [4.0] 异步读块；默认退化为同步
    fn read_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a mut [u8],
    ) -> core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = ()> + Send + 'a>> {
        self.direct_read_block(block_id, buf);
        alloc::boxed::Box::pin(async {})
    }
    /// [4.0] 异步写块；默认退化为同步
    fn write_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a [u8],
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        self.direct_write_block(block_id, buf);
        alloc::boxed::Box::pin(async { Ok(()) })
    }
    /// Transfer ownership of a stable buffer to an asynchronous write.  The
    /// default implementation keeps it alive inside the future and falls back
    /// to the synchronous driver.  Multi-flight VirtIO overrides this to make
    /// the owned allocation itself the DMA buffer, avoiding a second block
    /// snapshot copy in background writeback.
    fn write_block_owned_async<'a>(
        &'a self,
        block_id: usize,
        data: Box<[u8]>,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        alloc::boxed::Box::pin(async move {
            self.direct_write_block(block_id, &data);
            Ok(())
        })
    }
    /// Diagnostic counterpart that preserves the executable class which made
    /// the cached block dirty across background writeback.
    #[cfg(feature = "perfdiag")]
    fn write_block_owned_async_profile<'a>(
        &'a self,
        block_id: usize,
        data: Box<[u8]>,
        _origin_class: u8,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        self.write_block_owned_async(block_id, data)
    }
    /// Finish every request already owned by an asynchronous device engine.
    /// Normal synchronous/fallback devices have no detached work.  Shutdown
    /// uses this before converting cache `writing_back` markers back to dirty
    /// state for its final synchronous persistence pass.
    fn drain_async_io(&self) {}
    /// 同步逼使"已提交给设备的写"物理完成后再返回。同步/回退设备本就顺序落盘，默认 no-op。
    /// multiflight 覆盖为有界 FIFO 屏障，由调用方内联自驱（不依赖异步完成 pump / 后台回写任务），
    /// 因而在持锁同步上下文中也死锁安全。
    fn direct_flush(&self) {}
    /// [4.0] 异步 flush，充当屏障：journal 提交要求"数据先落盘持久化，再写 commit"。
    /// 默认设备没有可单独刷新的挥发写缓存，因此成功即可。
    fn flush_async<'a>(
        &'a self,
    ) -> core::pin::Pin<
        alloc::boxed::Box<dyn core::future::Future<Output = DevResult<()>> + Send + 'a>,
    > {
        alloc::boxed::Box::pin(async { Ok(()) })
    }
}

pub trait NetDevice: Send + Sync + Any {
    /// 返回对设备能力的描述
    fn capabilities(&self) -> DeviceCapabilities;
    /// 构造一组令牌，包含一个接收令牌和一个发送令牌
    fn receive(&mut self) -> DevResult<Box<dyn NetBufPtrOps>>;
    /// 将缓冲区中的一个数据包发往网络，非阻塞
    fn transmit(&mut self, tx_buf: Box<dyn NetBufPtrOps>) -> DevResult;
    // ! 以下是实现网络设备时涉及缓冲区管理的方法
    /// 分配一个发送缓冲区
    fn alloc_tx_buffer(&mut self, size: usize) -> DevResult<Box<dyn NetBufPtrOps>>;
    /// 接收完成后回收缓冲区
    fn recycle_rx_buffer(&mut self, rx_buf: Box<dyn NetBufPtrOps>) -> DevResult;
    /// 回收已用完的发送缓冲区
    fn recycle_tx_buffer(&mut self) -> DevResult;
    /// 网卡的以太网地址
    fn mac_address(&self) -> MacAddr;
    /// 当前是否可以发送数据包
    fn can_transmit(&self) -> bool;
    /// 当前是否可以接收数据包
    fn can_receive(&self) -> bool;
    /// 接收队列的容量
    fn rx_queue_size(&self) -> usize;
    /// 发送队列的容量
    fn tx_queue_size(&self) -> usize;
}

pub trait NetBufPtrOps: Any {
    fn packet(&self) -> &[u8];
    fn packet_mut(&mut self) -> &mut [u8];
    fn packet_len(&self) -> usize;
}

#[async_trait]
pub trait CharDevice: Send + Sync + Any {
    /// 将数据读取到指定缓冲区
    async fn read(&self, buf: &mut [u8]) -> usize;
    /// 用给定缓冲区中的数据进行写入
    async fn write(&self, buf: &[u8]) -> usize;
    /// 是否有待读取的数据
    async fn poll_in(&self) -> bool;
    #[allow(unused)]
    /// 设备当前是否可写
    async fn poll_out(&self) -> bool;
}

pub(crate) const fn as_dev_err(err: virtio_drivers::Error) -> DeviceErr {
    use virtio_drivers::Error::*;
    match err {
        NotReady => DeviceErr::Again,
        AlreadyUsed => DeviceErr::AlreadyExists,
        InvalidParam => DeviceErr::InvalidParam,
        DmaError => DeviceErr::NoMemory,
        IoError => DeviceErr::Io,
        Unsupported => DeviceErr::Unsupported,
        QueueFull | WrongToken | ConfigSpaceTooSmall | ConfigSpaceMissing => DeviceErr::BadState,
        _ => DeviceErr::BadState,
    }
}

pub fn get_device_tree_addr() -> usize {
    hal::board::get_device_tree_addr()
}

lazy_static! {
    pub static ref DEVICE_MANAGER: SpinNoIrqLock<DeviceRegistry> =
        SpinNoIrqLock::new(DeviceRegistry::new());
}

pub fn init() {
    let dtb_addr = get_device_tree_addr();
    log::info!("get device tree addr: {:#x}", dtb_addr);

    let dtb = unsafe { fdt::Fdt::from_ptr(dtb_addr as _).expect("parse DTB failed!") };

    match dtb.chosen().bootargs() {
        Some(args) => println!("Bootargs: {:?}", args),
        None => {}
    }

    // 扫描并登记全部设备
    DEVICE_MANAGER.lock().map_devices(&dtb);

    // 建立 MMIO 区域映射
    DEVICE_MANAGER.lock().map_mmio_area();

    // 初始化各设备
    DEVICE_MANAGER.lock().init_devices();

    DEVICE_MANAGER.lock().enable_irq();
    log::info!("External interrupts enabled");

    DEVICE_MANAGER.lock().init_net();
}
