use core::any::Any;

use crate::devices::net::MacAddr;
use crate::devices::{
    as_dev_err,
    net::{NetBufBox, NetBufHandle, NetBufPool, NetBuffer, NET_BUF_LEN},
    DevResult, DeviceErr, NetBufPtrOps, NetDevice,
};
use crate::drivers::dma::VirtioHal;
use crate::net::wire_util::{DeviceCapabilities, Medium};
use alloc::{boxed::Box, collections::vec_deque::VecDeque, sync::Arc, vec::Vec};
use log::info;
use log::warn;
use virtio_drivers::{
    device::net::VirtIONetRaw,
    transport::{mmio::MmioTransport, Transport},
};

pub const NET_QUEUE_SIZE: usize = 64;
// ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/drivers/net/virtio_net.rs
pub struct VirtIoNetDev<T: Transport> {
    rx_buffers: [Option<NetBufBox>; NET_QUEUE_SIZE],
    tx_buffers: [Option<NetBufBox>; NET_QUEUE_SIZE],
    free_tx_bufs: Vec<NetBufBox>,
    buf_pool: Arc<NetBufPool>,
    raw_device: VirtIONetRaw<VirtioHal, T, NET_QUEUE_SIZE>,
}

unsafe impl<T: Transport> Send for VirtIoNetDev<T> {}
unsafe impl<T: Transport> Sync for VirtIoNetDev<T> {}
impl<T: Transport> VirtIoNetDev<T> {
    /// 创建一个 VirtIoNetDev 实例
    pub fn new(transport: T) -> DevResult<Box<Self>> {
        const NONE_BUF: Option<NetBufBox> = None;
        // 共享缓冲池容量为收发两端队列长度之和
        let pool = NetBufPool::new(NET_QUEUE_SIZE * 2, NET_BUF_LEN)?;
        let mut dev = Self {
            rx_buffers: [NONE_BUF; NET_QUEUE_SIZE],
            tx_buffers: [NONE_BUF; NET_QUEUE_SIZE],
            free_tx_bufs: Vec::with_capacity(NET_QUEUE_SIZE),
            buf_pool: pool,
            raw_device: VirtIONetRaw::new(transport).map_err(as_dev_err)?,
        };

        // 接收侧：把每个槽位都挂上一块缓冲区，token 必须与槽位下标一一对应
        for slot_idx in 0..NET_QUEUE_SIZE {
            let mut rx_buf = dev.buf_pool.alloc_boxed().ok_or(DeviceErr::NoMemory)?;
            let token = unsafe {
                dev.raw_device
                    .receive_begin(rx_buf.as_mut_slice())
                    .map_err(as_dev_err)?
            };
            assert_eq!(token, slot_idx as u16);
            dev.rx_buffers[slot_idx] = Some(rx_buf);
        }

        // 发送侧：预填报文头后放入空闲列表，等待后续 alloc 取用
        for _ in 0..NET_QUEUE_SIZE {
            let mut tx_buf = dev.buf_pool.alloc_boxed().ok_or(DeviceErr::NoMemory)?;
            let header_len = dev
                .raw_device
                .fill_buffer_header(tx_buf.as_mut_slice())
                .or(Err(DeviceErr::InvalidParam))?;
            tx_buf.set_header_len(header_len);
            dev.free_tx_bufs.push(tx_buf);
        }

        Ok(Box::new(dev))
    }
}

impl<T: Transport + 'static> NetDevice for VirtIoNetDev<T> {
    /// 对以太网设备而言，此值是最大以太网帧长，包含 14 字节的以太网头，
    /// 但不含 4 字节的 FCS，因此以太网 MTU = IP MTU + 14。
    /// 需要留意：Linux 等系统中所说的 "MTU" 指的是 IP MTU 而非以太网 MTU，
    /// 即便对以太网设备也是如此。最常见的 IP MTU 为 1500，最小为 IPv4 的 576
    /// 或 IPv6 的 1280，最大为 9216 字节。
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_burst_size = None;
        // 以太网 MTU = IP MTU(1500) + 14 字节以太网头
        caps.max_transmission_unit = 1514;
        caps
    }
    fn receive(&mut self) -> DevResult<Box<dyn NetBufPtrOps>> {
        // 队列里没有就绪的报文，告知上层稍后再试
        let token = match self.raw_device.poll_receive() {
            Some(tok) => tok,
            None => return Err(DeviceErr::Again),
        };
        let slot = token as usize;
        log::trace!("[VirtioNetDev::receive] token {}", token);
        log::trace!(
            "[VirtioNetDev::receive] rx_buffers: {:?}",
            &self.rx_buffers[slot]
        );

        // 取出该 token 对应槽位的缓冲区；槽位为空说明状态错乱
        let Some(mut rx_buf) = self.rx_buffers[slot].take() else {
            return Err(DeviceErr::BadState);
        };
        log::trace!("[VirtioNetDev::receive] Ok to take rx buffer");

        let (header_len, payload_len) = unsafe {
            self.raw_device
                .receive_complete(token, rx_buf.as_mut_slice())
                .map_err(as_dev_err)?
        };
        log::trace!(
            "[VirtioNetDev::receive] now set packet len {}, head len {}",
            payload_len,
            header_len
        );
        rx_buf.set_header_len(header_len);
        rx_buf.set_packet_len(payload_len);
        Ok(rx_buf.into_buf_ptr())
    }
    fn transmit(&mut self, tx_buf: Box<dyn NetBufPtrOps>) -> DevResult {
        // 把 trait 对象还原成具体的 NetBuffer：先转成 Any 再 downcast
        let buf = unsafe {
            let any_box =
                core::mem::transmute::<Box<dyn NetBufPtrOps>, Box<dyn Any + Send>>(tx_buf);
            NetBuffer::from_buf_ptr(any_box.downcast::<NetBufHandle>().unwrap())
        };
        let token = unsafe {
            self.raw_device
                .transmit_begin(buf.packet_with_header())
                .map_err(as_dev_err)?
        };
        log::trace!(
            "[VirtioNetDev::transmit] head_len {}, packet len {}",
            buf.header_len(),
            buf.get_packet_len()
        );
        // 记录在途缓冲，待发送完成后由 recycle_tx_buffer 归还
        self.tx_buffers[token as usize] = Some(buf);
        Ok(())
    }
    /// 分配一个发送缓冲区
    fn alloc_tx_buffer(&mut self, size: usize) -> DevResult<Box<dyn NetBufPtrOps>> {
        // 从空闲列表取一块预填头的缓冲区
        let mut buf = self.free_tx_bufs.pop().ok_or(DeviceErr::NoMemory)?;
        let header_len = buf.header_len();
        let payload_len = size;
        // 头部加载荷不得超过缓冲区物理容量
        if header_len + payload_len > buf.capacity() {
            log::warn!("tx buffer too small");
            return Err(DeviceErr::InvalidParam);
        }
        buf.set_packet_len(payload_len);
        log::trace!("VirtioNetDev::alloc_tx_buffer: Ok to allocate tx buffer, head_len: {header_len}, packet_len: {payload_len}");
        Ok(buf.into_buf_ptr())
    }
    /// 接收完成后回收对应缓冲区
    fn recycle_rx_buffer(&mut self, rx_buf: Box<dyn NetBufPtrOps>) -> DevResult {
        // 把交还的 trait 对象还原为具体 NetBuffer
        let mut buf = unsafe {
            let any_box =
                core::mem::transmute::<Box<dyn NetBufPtrOps>, Box<dyn Any + Send>>(rx_buf);
            NetBuffer::from_buf_ptr(any_box.downcast::<NetBufHandle>().unwrap())
        };
        // 重新挂回接收队列，拿到设备分配的新 token
        let fresh_token =
            unsafe { self.raw_device.receive_begin(buf.as_mut_slice()) }.map_err(as_dev_err)?;
        log::trace!(
            "[VirtioNetDev::recycle_rx_buffer] new_token {}",
            fresh_token
        );
        // 对应槽位若已被占用，说明 token 冲突，状态非法
        if self.rx_buffers[fresh_token as usize].is_some() {
            log::warn!("rx buffer already in use");
            return Err(DeviceErr::BadState);
        }
        self.rx_buffers[fresh_token as usize] = Some(buf);
        log::trace!("[VirtioNetDev] Ok to recycle rx buffer");
        Ok(())
    }
    /// 回收已用完的发送缓冲区
    fn recycle_tx_buffer(&mut self) -> DevResult {
        // 排空所有已完成发送的 token，逐个归还到空闲列表
        while let Some(token) = self.raw_device.poll_transmit() {
            let slot = token as usize;
            let buf = self.tx_buffers[slot].take().ok_or(DeviceErr::BadState)?;
            unsafe {
                self.raw_device
                    .transmit_complete(token, buf.packet_with_header())
                    .map_err(as_dev_err)?;
            }
            self.free_tx_bufs.push(buf);
        }
        log::trace!("[VirtioNetDev] Ok to recycle tx buffer");
        Ok(())
    }
    fn mac_address(&self) -> MacAddr {
        MacAddr(self.raw_device.mac_address())
    }
    fn can_transmit(&self) -> bool {
        // 既要有空闲发送缓冲，底层队列也要能容纳新报文
        self.raw_device.can_send() && !self.free_tx_bufs.is_empty()
    }
    fn can_receive(&self) -> bool {
        matches!(self.raw_device.poll_receive(), Some(_))
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/drivers/net/virtio_net.rs
    }
    fn rx_queue_size(&self) -> usize {
        NET_QUEUE_SIZE
    }
    fn tx_queue_size(&self) -> usize {
        NET_QUEUE_SIZE
    }
}

pub type VirtIoNetDevImpl = VirtIoNetDev<MmioTransport>;
