//! 字节型环形缓冲区实现
#![allow(missing_docs)]

use alloc::vec::Vec;
use core::cmp;

/// 环形缓冲区的占用状态。
///
/// 引入显式状态位是为了消除 head==tail 时「空」与「满」的二义性：
/// 仅凭两个游标无法区分这两种极端情形，故额外记录一个标志。
// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/utils/ring_buffer.rs
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum RingBufferState {
    #[default]
    EMPTY,
    FULL,
    NORMAL,
}

pub struct RingBuffer {
    arr: Vec<u8>,
    head: usize,
    tail: usize,
    // 不变式：唯有当 head 与 tail 重合时，state 才会取 FULL 或 EMPTY；
    // 其余情况下 head != tail，对应 NORMAL。
    state: RingBufferState,
}

impl RingBuffer {
    pub fn new(len: usize) -> Self {
        Self {
            arr: Self::alloc_zeroed(len),
            head: 0,
            tail: 0,
            state: RingBufferState::EMPTY,
        }
    }

    /// 正式版：一句 `vec![0; len]`，与改动前逐字节等价，零探针开销。
    #[cfg(not(feature = "perfdiag"))]
    #[inline(always)]
    fn alloc_zeroed(len: usize) -> Vec<u8> {
        alloc::vec![0; len]
    }

    /// 诊断版：把「分配」与「清零」拆成两段分别计时，用来证实/证伪
    /// 「pipe2 的 64KiB 立即分配清零走全局堆锁造成长尾」这一假设。
    ///
    /// 口径说明（读报表时务必按此解释）：
    /// - `RingAllocBytes` 是**每次 `RingBuffer::new` 的请求字节数**之和。本函数
    ///   被 pipefs / socketpair / TCP / UART 共用，BuildStorm 下绝大多数来自
    ///   pipe（`PIPE_BUF_LEN = 64KiB`），可用 `bytes / 65536` 反推 pipe 条数。
    /// - `HeapLockWaitTicks` 是**纯分配段**耗时。64KiB 超出堆弹夹的最大尺寸类
    ///   (8KiB)，`classify()` 直接返回 None，必然落到全局 `HEAP_INSTANCE.lock()`
    ///   的 buddy 路径——因此这段时间就是「堆锁等待 + buddy 分配」的上界，
    ///   正是假设中被指控的那把全局锁。
    /// - `RingZeroTicks` 是**纯 zero-fill** 段耗时（64KiB memset）。
    ///
    /// 行为等价性：`vec![0u8; n]` 走 `SpecFromElem for u8` → `alloc_zeroed`，而
    /// 本内核的 `HeapAllocator` 未覆写 `alloc_zeroed`，用的是 `GlobalAlloc` 的
    /// 默认实现 = `alloc` + `write_bytes(0)`。故 `with_capacity` + `resize(len, 0)`
    /// 与原式做的是同一组动作、同样的容量与内容，只是被拆成两半分别读时钟。
    /// **本轮只观测、不改分配策略。**
    #[cfg(feature = "perfdiag")]
    fn alloc_zeroed(len: usize) -> Vec<u8> {
        use crate::diag::perf::{add_counter, ticks, Counter};

        add_counter(Counter::RingAllocBytes, len);
        let before_alloc = ticks();
        let mut arr: Vec<u8> = Vec::with_capacity(len);
        let after_alloc = ticks();
        arr.resize(len, 0);
        let after_zero = ticks();
        add_counter(
            Counter::HeapLockWaitTicks,
            after_alloc.wrapping_sub(before_alloc),
        );
        add_counter(Counter::RingZeroTicks, after_zero.wrapping_sub(after_alloc));
        arr
    }

    pub fn is_empty(&self) -> bool {
        matches!(self.state, RingBufferState::EMPTY)
    }

    pub fn is_full(&self) -> bool {
        matches!(self.state, RingBufferState::FULL)
    }

    // ★[LTP pipe12] 环形缓冲总容量(字节)。
    pub fn capacity(&self) -> usize {
        self.arr.len()
    }

    // ★[LTP pipe12] 当前可读字节数: 满=容量, 空=0, 其余=(tail-head) 环差。
    pub fn len(&self) -> usize {
        match self.state {
            RingBufferState::FULL => self.arr.len(),
            RingBufferState::EMPTY => 0,
            RingBufferState::NORMAL => {
                let size = self.arr.len();
                (self.tail + size - self.head) % size
            }
        }
    }

    /// 游标推进后统一刷新状态位：head 与 tail 重合时取 `coincide`
    /// （读侧传 EMPTY、写侧传 FULL），否则一律落到 NORMAL。
    /// 抽出此 helper 以消除四处重复的状态结算尾段。
    fn refresh_state(&mut self, coincide: RingBufferState) {
        self.state = match self.head == self.tail {
            true => coincide,
            false => RingBufferState::NORMAL,
        };
    }

    /// 取出单个字节；缓冲区为空时返回 None。
    pub fn dequeue(&mut self) -> Option<u8> {
        if !self.is_empty() {
            let size = self.arr.len();
            let val = self.arr[self.head];
            self.head = (self.head + 1) % size;
            self.refresh_state(RingBufferState::EMPTY);
            Some(val)
        } else {
            None
        }
    }

    /// 压入单个字节；缓冲区已满时返回 None。
    pub fn enqueue(&mut self, byte: u8) -> Option<()> {
        if !self.is_full() {
            let size = self.arr.len();
            self.arr[self.tail] = byte;
            self.tail = (self.tail + 1) % size;
            self.refresh_state(RingBufferState::FULL);
            Some(())
        } else {
            None
        }
    }

    /// 尽可能多地从缓冲区取出数据填满 `buf`。
    pub fn read(&mut self, buf: &mut [u8]) -> usize {
        if matches!(self.state, RingBufferState::EMPTY) || buf.is_empty() {
            return 0;
        }

        let size = self.arr.len();
        let take = match self.head < self.tail {
            true => {
                let take = cmp::min(self.tail - self.head, buf.len());
                buf[..take].copy_from_slice(&self.arr[self.head..self.head + take]);
                take
            }
            false => {
                // head >= tail：数据绕回了数组末端，缓冲区已满也走这一支
                let take = cmp::min(size - self.head + self.tail, buf.len());
                match take <= (size - self.head) {
                    true => buf[..take].copy_from_slice(&self.arr[self.head..self.head + take]),
                    false => {
                        // 跨界拷贝：先搬 head 到数组末尾的那一段，再从数组起点续上
                        let first_chunk = size - self.head;
                        buf[..first_chunk].copy_from_slice(&self.arr[self.head..]);
                        buf[first_chunk..take].copy_from_slice(&self.arr[..(take - first_chunk)]);
                    }
                }
                take
            }
        };
        self.head = (self.head + take) % size;
        self.refresh_state(RingBufferState::EMPTY);
        take
    }

    /// Copy readable bytes without consuming them.
    pub fn peek(&self, buf: &mut [u8]) -> usize {
        if matches!(self.state, RingBufferState::EMPTY) || buf.is_empty() {
            return 0;
        }

        let size = self.arr.len();
        let take = cmp::min(self.len(), buf.len());
        let first = cmp::min(take, size - self.head);
        buf[..first].copy_from_slice(&self.arr[self.head..self.head + first]);
        if first < take {
            buf[first..take].copy_from_slice(&self.arr[..take - first]);
        }
        take
    }

    /// 尽可能多地把 `buf` 中的数据写入环形缓冲区。
    pub fn write(&mut self, buf: &[u8]) -> usize {
        if matches!(self.state, RingBufferState::FULL) || buf.is_empty() {
            return 0;
        }

        let size = self.arr.len();
        let put = match self.head <= self.tail {
            true => {
                // head <= tail：空闲区横跨数组末端，缓冲区为空也走这一支
                let put = cmp::min(size - (self.tail - self.head), buf.len());
                match put <= (size - self.tail) {
                    true => self.arr[self.tail..self.tail + put].copy_from_slice(&buf[..put]),
                    false => {
                        // 跨界写入：先填到数组末尾，余下的从数组起点接着写
                        self.arr[self.tail..].copy_from_slice(&buf[..size - self.tail]);
                        self.arr[..(put - (size - self.tail))]
                            .copy_from_slice(&buf[size - self.tail..put]);
                    }
                }
                put
            }
            false => {
                let put = cmp::min(self.head - self.tail, buf.len());
                self.arr[self.tail..self.tail + put].copy_from_slice(&buf[..put]);
                put
            }
        };
        self.tail = (self.tail + put) % size;
        self.refresh_state(RingBufferState::FULL);
        put
    }
}
