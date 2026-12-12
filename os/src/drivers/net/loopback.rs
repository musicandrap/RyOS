use core::usize;

use crate::net::wire_util::{DeviceCapabilities, Medium};
use alloc::{boxed::Box, collections::vec_deque::VecDeque, sync::Arc, vec, vec::Vec};
use log::{info, warn};
use spin::Lazy;

use crate::devices::{
    net::{MacAddr, NetBufPool, NetBuffer},
    DevResult, DeviceErr, NetBufPtrOps, NetDevice,
};

/// 回环设备：把发出的报文原样投递回自身
pub struct LoopbackDevice {
    queue: VecDeque<Vec<u8>>,
}

impl LoopbackDevice {
    pub fn new() -> Box<Self> {
        let dev = Box::new(Self {
            queue: VecDeque::with_capacity(64 * 1024),
        });
        log::info!("queue length: {} ", dev.queue.len());
        dev
    }
}

unsafe impl Send for LoopbackDevice {}
unsafe impl Sync for LoopbackDevice {}

struct LoopbackBuf(Vec<u8>);

impl NetBufPtrOps for LoopbackBuf {
    // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/drivers/net/loopback.rs
    fn packet(&self) -> &[u8] {
        self.0.as_slice()
    }
    fn packet_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
    fn packet_len(&self) -> usize {
        self.0.len()
    }
}
impl NetDevice for LoopbackDevice {
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::new();
        caps.max_transmission_unit = 65535;
        caps.max_burst_size = None;
        caps.medium = Medium::Ip;
        caps
    }

    fn receive(&mut self) -> DevResult<Box<dyn NetBufPtrOps>> {
        // 队首有报文则取出封装返回，否则提示稍后重试
        if let Some(frame) = self.queue.pop_front() {
            Ok(Box::new(LoopbackBuf(frame)))
        } else {
            Err(DeviceErr::Again)
        }
    }

    fn transmit(&mut self, tx_buf: Box<dyn NetBufPtrOps>) -> DevResult {
        let payload = tx_buf.packet().to_vec();
        self.queue.push_back(payload);
        Ok(())
    }

    fn alloc_tx_buffer(&mut self, size: usize) -> DevResult<Box<dyn NetBufPtrOps>> {
        let mut storage = vec![0; size];
        storage.resize(size, 0);
        Ok(Box::new(LoopbackBuf(storage)))
    }

    fn recycle_rx_buffer(&mut self, _rx_buf: Box<dyn NetBufPtrOps>) -> DevResult {
        Ok(())
    }

    fn recycle_tx_buffer(&mut self) -> DevResult {
        Ok(())
    }

    fn mac_address(&self) -> crate::devices::net::MacAddr {
        MacAddr([0; 6])
        // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/drivers/net/loopback.rs
    }

    fn can_transmit(&self) -> bool {
        true
    }
    fn can_receive(&self) -> bool {
        true
    }
    fn rx_queue_size(&self) -> usize {
        usize::MAX
    }
    fn tx_queue_size(&self) -> usize {
        usize::MAX
    }
}
