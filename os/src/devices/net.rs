use core::{panic, ptr::NonNull};

use alloc::{
    boxed::Box,
    fmt,
    sync::Arc,
    vec::{self, Vec},
};
use log::info;

use crate::devices::DevResult;
use crate::sync::mutex::SpinLock;

use super::{DeviceErr, NetBufPtrOps, NetDevice};
/// NET_BUF_LEN
pub const NET_BUF_LEN: usize = 1526;
const MIN_BUFFER_LEN: usize = 1526;
const MAX_BUFFER_LEN: usize = 65535;
/// The ethernet address of the NIC (MAC address).
pub struct MacAddr(pub [u8; 6]);
/// for each buffer set a NetBufHandle

/// A raw buffer struct for network device.
pub struct NetBufHandle {
    // The raw pointer of the original object.
    pub raw_ptr: NonNull<u8>,
    // The pointer to the net buffer.
    buf_ptr: NonNull<u8>,
    len: usize,
}

impl NetBufHandle {
    /// Create a new NetBufHandle.
    pub fn new(raw_ptr: NonNull<u8>, buf_ptr: NonNull<u8>, len: usize) -> Self {
        Self {
            raw_ptr,
            buf_ptr,
            len,
        }
    }

    /// Number of valid payload bytes addressed by this handle.
    #[inline]
    fn span(&self) -> usize {
        self.len
    }

    /// Reconstruct the payload window as a raw slice. Caller must respect the
    /// pointer's provenance and the lifetime borrowed from `self`.
    #[inline]
    unsafe fn view(&self) -> *mut u8 {
        self.buf_ptr.as_ptr()
    }
}

impl NetBufPtrOps for NetBufHandle {
    fn packet_len(&self) -> usize {
        self.span()
    }

    fn packet(&self) -> &[u8] {
        let (base, count) = (unsafe { self.view() }.cast_const(), self.span());
        unsafe { core::slice::from_raw_parts(base, count) }
    }

    fn packet_mut(&mut self) -> &mut [u8] {
        let (base, count) = (unsafe { self.view() }, self.span());
        unsafe { core::slice::from_raw_parts_mut(base, count) }
    }
}

#[repr(C)]
pub struct NetBuffer {
    // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/devices/net.rs
    /// the header part bytes length
    pub header_len: usize,
    /// the packet length
    packet_len: usize,
    /// the whole buffer size
    capacity: usize,
    /// the buffer pointer
    buf_ptr: NonNull<u8>,
    /// the offset to the buffer pool
    pool_offset: usize,
    /// the buffer pool pointer
    pool: Arc<NetBufPool>,
}

impl fmt::Debug for NetBuffer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "NetBuffer {{ header_len: {}, packet_len: {}, capacity: {}, buf_ptr: {:p}, pool_offset: {}}}",
            self.header_len,
            self.packet_len,
            self.capacity,
            self.buf_ptr.as_ptr(),
            self.pool_offset,
        )
    }
}
/// whole buffer pool
pub struct NetBufPool {
    /// nums of buf
    capacity: usize,
    /// sizeof buf
    buf_len: usize,
    /// the buffer pool
    pool: Vec<u8>,
    /// list of free buffer bytes index
    free_list: SpinLock<Vec<usize>>,
}

impl NetBufPool {
    /// creates a new NetBufPool given the capacity and buffer size
    pub fn new(capacity: usize, buf_len: usize) -> DevResult<Arc<Self>> {
        // Reject empty pools and any slot size outside the supported window.
        let slot_ok = (MIN_BUFFER_LEN..=MAX_BUFFER_LEN).contains(&buf_len);
        if capacity == 0 || !slot_ok {
            return Err(DeviceErr::InvalidParam);
        }
        log::info!("[NetBufPool]: Ok to create a new NetBufPool with capacity: {capacity}, buf_len: {buf_len}");
        // buf_len should between MIN_BUFFER_LEN and MAX_BUFFER_LEN
        let pool = alloc::vec![0; capacity * buf_len];
        // Pre-seed the free list with the byte offset of every slot.
        let free_list = (0..capacity)
            .map(|slot| slot * buf_len)
            .collect::<Vec<usize>>();
        Ok(Arc::new(Self {
            capacity,
            buf_len,
            pool,
            free_list: SpinLock::new(free_list),
        }))
    }
    /// allocates a new buffer from the pool
    pub fn alloc(self: &Arc<Self>) -> Option<NetBuffer> {
        // Claim a free slot offset while holding the list lock; bail if drained.
        let Some(idx) = self.free_list.lock().pop() else {
            info!("NetBufPool is full");
            return None;
        };
        let buf_ptr = {
            let raw = unsafe { self.pool.as_ptr().add(idx) } as *mut u8;
            NonNull::new(raw).unwrap()
        };
        Some(NetBuffer {
            header_len: 0,
            packet_len: 0,
            capacity: self.buf_len,
            buf_ptr,
            pool_offset: idx,
            pool: Arc::clone(self),
        })
    }
    /// allocates a new boxed buffer from the pool
    pub fn alloc_boxed(self: &Arc<Self>) -> Option<NetBufBox> {
        self.alloc().map(Box::new)
    }
    /// deallocates a buffer from the pool, which means mark the idx is free and feel free to write data into it
    pub fn dealloc(&self, idx: usize) {
        self.free_list.lock().push(idx);
    }
}

impl NetBufPtrOps for NetBuffer {
    // ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/devices/net.rs
    fn packet_len(&self) -> usize {
        self.get_packet_len()
    }

    fn packet(&self) -> &[u8] {
        self.packet()
    }

    fn packet_mut(&mut self) -> &mut [u8] {
        self.packet_mut()
    }
}
impl NetBuffer {
    /// retruns a slice of memory give start and len
    const fn get_slice(&self, start: usize, len: usize) -> &[u8] {
        // Shared window into the pooled storage starting `start` bytes in.
        let head = unsafe { self.buf_ptr.as_ptr().add(start) };
        unsafe { core::slice::from_raw_parts(head, len) }
    }
    /// returns a mutable slice of memory given start and len
    const fn get_mut_slice(&self, start: usize, len: usize) -> &mut [u8] {
        // Exclusive window into the pooled storage starting `start` bytes in.
        let head = unsafe { self.buf_ptr.as_ptr().add(start) };
        unsafe { core::slice::from_raw_parts_mut(head, len) }
        // ★[借鉴·Chronix] 下 31 行沿用自 Chronix:os/src/devices/net.rs
    }
    /// set length of header
    pub fn set_header_len(&mut self, len: usize) {
        self.header_len = len;
    }
    /// set length of packet]
    pub fn set_packet_len(&mut self, len: usize) {
        self.packet_len = len;
    }
    /// returns the packet length
    pub fn get_packet_len(&self) -> usize {
        self.packet_len
    }
    /// returns header part of the buffer
    pub fn header(&self) -> &[u8] {
        self.get_slice(0, self.header_len)
    }
    /// returns mutable header part of the buffer
    pub fn header_mut(&self) -> &mut [u8] {
        self.get_mut_slice(0, self.header_len)
    }
    /// returns packet part of the buffer
    pub fn packet(&self) -> &[u8] {
        self.get_slice(self.header_len, self.packet_len)
    }
    /// returns mutable packet part of the buffer
    pub fn packet_mut(&mut self) -> &mut [u8] {
        self.get_mut_slice(self.header_len, self.packet_len)
    }
    /// Returns both the header and the packet parts, as a contiguous slice.
    pub const fn packet_with_header(&self) -> &[u8] {
        self.get_slice(0, self.header_len + self.packet_len)
    }
    /// Returns both the header and the packet parts, as a contiguous mut slice.
    pub const fn packet_with_header_mut(&self) -> &mut [u8] {
        self.get_mut_slice(0, self.header_len + self.packet_len)
        // ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/devices/net.rs
    }
    /// returns the whole buffer
    pub fn as_slice(&self) -> &[u8] {
        self.get_slice(0, self.capacity)
    }
    /// returns the whole mutable buffer
    pub const fn as_mut_slice(&mut self) -> &mut [u8] {
        self.get_mut_slice(0, self.capacity)
    }
    /// returns buffer's header length
    pub fn header_len(&self) -> usize {
        self.header_len
    }
    /// returns buffer's capacity
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub unsafe fn from_buf_ptr(ptr: Box<NetBufHandle>) -> Box<Self> {
        // The handle's `raw_ptr` is the erased original `NetBuffer` box; revive it.
        let original = ptr.raw_ptr.as_ptr().cast::<Self>();
        Box::from_raw(original)
    }

    pub fn into_buf_ptr(mut self: Box<Self>) -> Box<NetBufHandle> {
        // Capture the payload window before erasing the box into a raw pointer.
        let payload = NonNull::new(self.packet_mut().as_mut_ptr()).unwrap();
        let len = self.packet_len;
        let erased = NonNull::new(Box::into_raw(self).cast::<u8>()).unwrap();
        Box::new(NetBufHandle::new(erased, payload, len))
    }
}

impl Drop for NetBuffer {
    fn drop(&mut self) {
        self.pool.dealloc(self.pool_offset);
    }
}

pub type NetBufBox = Box<NetBuffer>;
