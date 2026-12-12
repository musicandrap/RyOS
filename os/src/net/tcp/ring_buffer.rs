//! 环形缓冲区 — TCP 收发缓冲区
//!
//! 职责：RingBuffer 的 read_slice / write_slice / space / len
//! 依赖：无外部依赖
//! 多核预留：lock-free 变体接口（注释）
//!
//! 阶段三约束：当前内部存储硬编码为 Vec<u8>，阶段三零拷贝需
//!   泛型化存储后端（RingBuffer<Storage: BufStore>）。
//!   因此 read_slice/write_slice 的公开签名必须保持
//!   「输入 &[u8]、输出 usize」的形式，不得暴露内部
//!   存储细节，以便阶段三替换实现而调用方无需修改。

/// TCP 环形缓冲区
pub struct RingBuffer {
    /// 存储缓冲区
    buf: alloc::vec::Vec<u8>,
    /// 缓冲区总容量
    capacity: usize,
    /// 读指针
    head: usize,
    /// 写指针
    tail: usize,
    /// 当前有效数据长度
    len: usize,
}

impl RingBuffer {
    /// 创建指定容量的环形缓冲区
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: alloc::vec![0u8; capacity],
            capacity,
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    /// 缓冲区是否为空
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 缓冲区是否已满
    pub fn is_full(&self) -> bool {
        self.len == self.capacity
    }

    /// 当前有效数据长度
    pub fn len(&self) -> usize {
        self.len
    }

    /// 剩余可写空间
    pub fn space(&self) -> usize {
        self.capacity - self.len
    }

    /// 缓冲区总容量
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 是否已实际分配内存
    pub fn is_allocated(&self) -> bool {
        !self.buf.is_empty()
    }

    /// 从 data 写入数据到环形缓冲区，返回实际写入的字节数
    pub fn write_slice(&mut self, data: &[u8]) -> usize {
        let to_write = data.len().min(self.space());
        if to_write == 0 {
            return 0;
        }

        // 第一段：tail 到缓冲区末尾
        let first_len = to_write.min(self.capacity - self.tail);
        self.buf[self.tail..self.tail + first_len].copy_from_slice(&data[..first_len]);

        // 第二段：如果还有剩余，从缓冲区开头继续写
        if to_write > first_len {
            let second_len = to_write - first_len;
            self.buf[..second_len].copy_from_slice(&data[first_len..to_write]);
        }

        self.tail = (self.tail + to_write) % self.capacity;
        self.len += to_write;
        to_write
    }

    /// 从环形缓冲区读取数据到 buf，返回实际读取的字节数
    pub fn read_slice(&mut self, buf: &mut [u8]) -> usize {
        let to_read = buf.len().min(self.len);
        if to_read == 0 {
            return 0;
        }

        // 第一段：head 到缓冲区末尾
        let first_len = to_read.min(self.capacity - self.head);
        buf[..first_len].copy_from_slice(&self.buf[self.head..self.head + first_len]);

        // 第二段：如果还有剩余，从缓冲区开头继续读
        if to_read > first_len {
            let second_len = to_read - first_len;
            buf[first_len..to_read].copy_from_slice(&self.buf[..second_len]);
        }

        self.head = (self.head + to_read) % self.capacity;
        self.len -= to_read;
        to_read
    }

    /// 窥视数据（不移动读指针）。返回 (第一段, 第二段) 两个切片，
    /// 合计覆盖全部有效数据；未回绕时第二段为空。
    pub fn peek_slice(&self) -> (&[u8], &[u8]) {
        if self.len == 0 {
            return (&[], &[]);
        }
        let first_len = self.len.min(self.capacity - self.head);
        let first = &self.buf[self.head..self.head + first_len];
        let second_len = self.len - first_len;
        if second_len > 0 {
            (first, &self.buf[..second_len])
        } else {
            (first, &[])
        }
    }

    /// 跳过 n 字节（移动读指针但不复制数据）
    pub fn advance(&mut self, n: usize) {
        let n = n.min(self.len);
        self.head = (self.head + n) % self.capacity;
        self.len -= n;
    }

    /// ★ 释放已分配的内存（连接关闭后调用）
    /// 将缓冲区缩为 0 释放内存，保留 capacity 以便后续判断
    pub fn deallocate(&mut self) {
        self.buf = alloc::vec::Vec::new();
        self.head = 0;
        self.tail = 0;
        self.len = 0;
    }

    // ── 阶段三扩展方向（不在阶段一实现）──
    // pub trait BufStore {
    //
    // impl BufStore for Vec<u8> { ... }              // 阶段一默认
    // impl BufStore for MappedPages { ... }           // 阶段三零拷贝
    //
    // pub struct RingBuffer<S: BufStore = Vec<u8>> {  // 阶段一默认参数
}
