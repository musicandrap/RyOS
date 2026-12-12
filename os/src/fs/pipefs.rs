//! 管道文件系统实现
//! 整体设计借鉴自 phoenix

use core::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use alloc::boxed::Box;
use alloc::{collections::vec_deque::VecDeque, string::ToString, sync::Arc, vec::Vec};
use async_trait::async_trait;

use crate::{
    fs::StatxTimestamp,
    sync::mutex::SpinNoIrqLock,
    syscall::{io::EPollEvents, SysError, SysResult},
    utils::{get_waker, RingBuffer},
};

use super::{
    vfs::{
        file::PollEvents, inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode,
        InodeInner,
    },
    Kstat, OpenFlags, Xstat, XstatMask,
};
// ★[借鉴·Chronix] 下 18 行沿用自 Chronix:os/src/fs/pipefs.rs

pub struct PipeInode {
    inner: InodeInner,
    pipe_meta: SpinNoIrqLock<PipeMeta>,
}

pub struct PipeMeta {
    is_write_closed: bool,
    is_read_closed: bool,
    ring_buffer: RingBuffer,
    /// Length of each record in Linux O_DIRECT packet mode.  The byte ring
    /// remains the payload store; this queue preserves write boundaries.
    packets: VecDeque<usize>,
    packet_mode: bool,
    read_waker: VecDeque<Waker>,
    write_waker: VecDeque<Waker>,
}

#[inline]
fn wake_all(waiters: VecDeque<Waker>) {
    // Waker::wake can enqueue a runnable and send a reschedule IPI.  It must
    // never run under PipeMeta: otherwise a pipe-local critical section nests
    // runqueue locks/IPIs and grows linearly with the waiter herd.
    for waiter in waiters {
        waiter.wake();
    }
}

impl PipeInode {
    pub fn new(len: usize) -> Arc<Self> {
        let base = InodeInner::new(None, InodeMode::FIFO, len);
        let locked_meta = SpinNoIrqLock::new(PipeMeta {
            is_write_closed: false,
            is_read_closed: false,
            ring_buffer: RingBuffer::new(len),
            packets: VecDeque::new(),
            packet_mode: false,
            read_waker: VecDeque::new(),
            write_waker: VecDeque::new(),
        });
        Arc::new(Self {
            inner: base,
            pipe_meta: locked_meta,
        })
    }
}

impl Inode for PipeInode {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn statfs(&self) -> crate::fs::StatFs {
        crate::fs::virtual_statfs("pipefs")
    }

    fn getattr(&self) -> Kstat {
        let meta_ref = self.inode_inner();
        // 先把三组时间戳各取一次绑定到本地,避免在结构体字面量里散落多次访问器调用。
        let (at, mt, ct) = (meta_ref.atime(), meta_ref.mtime(), meta_ref.ctime());
        Kstat {
            st_dev: 0,
            st_ino: meta_ref.ino as u64,
            st_mode: meta_ref.mode().bits() as _,
            st_nlink: meta_ref.nlink() as u32,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            _pad0: 0,
            st_size: meta_ref.size() as _,
            _pad1: 0,
            st_blksize: 0,
            st_blocks: 0,
            st_atime_sec: at.tv_sec as _,
            st_atime_nsec: at.tv_nsec as _,
            st_mtime_sec: mt.tv_sec as _,
            st_mtime_nsec: mt.tv_nsec as _,
            st_ctime_sec: ct.tv_sec as _,
            st_ctime_nsec: ct.tv_nsec as _,
            // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/fs/pipefs.rs
        }
    }

    fn getxattr(&self, mask: XstatMask) -> Xstat {
        const SUPPORTED_MASK: XstatMask = XstatMask::from_bits_truncate({
            XstatMask::STATX_BLOCKS.bits
                | XstatMask::STATX_ATIME.bits
                | XstatMask::STATX_CTIME.bits
                | XstatMask::STATX_MTIME.bits
                | XstatMask::STATX_NLINK.bits
                | XstatMask::STATX_MODE.bits
                | XstatMask::STATX_SIZE.bits
                | XstatMask::STATX_INO.bits
        });
        let meta_ref = self.inode_inner();
        let effective_mask = (mask & SUPPORTED_MASK).bits;
        // 同 getattr:三组时间戳各取一次绑定到本地,字面量里只读绑定不再重复调用访问器。
        let at = meta_ref.atime();
        let ct = meta_ref.ctime();
        let mt = meta_ref.mtime();
        Xstat {
            stx_mask: effective_mask,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_nlink: meta_ref.nlink() as u32,
            stx_uid: 0,
            stx_gid: 0,
            stx_mode: meta_ref.mode().bits() as _,
            stx_ino: meta_ref.ino as u64,
            stx_size: meta_ref.size() as _,
            stx_blocks: 0,
            stx_attributes_mask: 0,
            stx_atime: StatxTimestamp {
                tv_sec: at.tv_sec as _,
                tv_nsec: at.tv_nsec as _,
                _reserved: 0,
            },
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
            },
            stx_ctime: StatxTimestamp {
                tv_sec: ct.tv_sec as _,
                tv_nsec: ct.tv_nsec as _,
                _reserved: 0,
            },
            stx_mtime: StatxTimestamp {
                tv_sec: mt.tv_sec as _,
                tv_nsec: mt.tv_nsec as _,
                _reserved: 0,
                // ★[借鉴·Chronix] 下 17 行沿用自 Chronix:os/src/fs/pipefs.rs
            },
            stx_rdev_major: 0,
            stx_rdev_minor: 0,
            stx_dev_major: 0,
            stx_dev_minor: 0,
            stx_mnt_id: 0,
            stx_dio_mem_align: 0,
            std_dio_offset_align: 0,
            stx_subvol: 0,
            stx_atomic_write_unit_min: 0,
            stx_atomic_write_unit_max: 0,
            stx_atomic_write_segments_max: 0,
            stx_dio_read_offset_align: 0,
            stx_spare3: [0; 9],
        }
    }
}

pub struct PipeSendFut {
    events: PollEvents,
    pipe: Arc<PipeInode>,
    registered: Option<Waker>,
    min_space: usize,
}

impl PipeSendFut {
    pub fn new(pipe: Arc<PipeInode>, events: PollEvents) -> Self {
        Self::with_min_space(pipe, events, 1)
    }

    fn with_min_space(pipe: Arc<PipeInode>, events: PollEvents, min_space: usize) -> Self {
        Self {
            pipe,
            events,
            registered: None,
            min_space,
        }
    }
}

impl Future for PipeSendFut {
    type Output = PollEvents;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let pipe = this.pipe.clone();
        let mut guard = pipe.pipe_meta.lock();
        if let Some(old) = this.registered.take() {
            guard.write_waker.retain(|queued| !queued.will_wake(&old));
        }
        // 读端已关:直接以 ERR 就绪返回,不进入排队分支。
        if guard.is_read_closed {
            return Poll::Ready(PollEvents::ERR);
        }
        let free = guard.ring_buffer.capacity() - guard.ring_buffer.len();
        let writable = this.events.contains(PollEvents::OUT) && free >= this.min_space;
        if writable {
            return Poll::Ready(PollEvents::OUT);
        }
        if !guard.write_waker.iter().any(|w| w.will_wake(cx.waker())) {
            guard.write_waker.push_back(cx.waker().clone());
        }
        this.registered = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for PipeSendFut {
    fn drop(&mut self) {
        if let Some(registered) = self.registered.take() {
            self.pipe
                .pipe_meta
                .lock()
                .write_waker
                .retain(|queued| !queued.will_wake(&registered));
        }
    }
}

pub struct PipeRecvFut {
    events: PollEvents,
    pipe: Arc<PipeInode>,
    registered: Option<Waker>,
}

impl PipeRecvFut {
    fn new(pipe: Arc<PipeInode>, events: PollEvents) -> Self {
        Self {
            pipe,
            events,
            registered: None,
        }
    }
}

impl Future for PipeRecvFut {
    type Output = PollEvents;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let pipe = this.pipe.clone();
        let mut guard = pipe.pipe_meta.lock();
        if let Some(old) = this.registered.take() {
            guard.read_waker.retain(|queued| !queued.will_wake(&old));
        }
        // 有数据可读优先以 IN 就绪;否则按"写端是否已关"决定 HUP 就绪或挂起排队。
        let readable = this.events.contains(PollEvents::IN) && !guard.ring_buffer.is_empty();
        match (readable, guard.is_write_closed) {
            (true, _) => return Poll::Ready(PollEvents::IN),
            (false, true) => return Poll::Ready(PollEvents::HUP),
            (false, false) => {}
        }
        if !guard.read_waker.iter().any(|w| w.will_wake(cx.waker())) {
            guard.read_waker.push_back(cx.waker().clone());
        }
        this.registered = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for PipeRecvFut {
    fn drop(&mut self) {
        if let Some(registered) = self.registered.take() {
            self.pipe
                .pipe_meta
                .lock()
                .read_waker
                .retain(|queued| !queued.will_wake(&registered));
        }
    }
}

pub struct PipeFileObj {
    pipe: Arc<PipeInode>,
    operate: bool,
    inner: FileShared,
}

impl PipeFileObj {
    fn new(dentry: Arc<dyn Dentry>, is_reader: bool, pipe: Arc<PipeInode>) -> Arc<Self> {
        let file_state = FileShared {
            offset: 0.into(),
            dentry: dentry,
            // 管道端点的访问模式是 pipe(2) ABI 本身的一部分，与网络功能无关。
            // O_RDONLY 的值为零，因此读端保持 empty，写端必须显式带 O_WRONLY。
            flags: SpinNoIrqLock::new(if is_reader {
                OpenFlags::empty()
            } else {
                OpenFlags::O_WRONLY
            }),
        };
        Arc::new(Self {
            pipe,
            operate: is_reader,
            inner: file_state,
        })
    }

    // ★[LTP pipe12] 供 fcntl(F_GETPIPE_SZ) 读取管道容量。
    pub fn pipe_capacity(&self) -> usize {
        self.pipe.pipe_meta.lock().ring_buffer.capacity()
    }

    pub fn set_packet_mode(&self, enabled: bool) {
        let mut meta = self.pipe.pipe_meta.lock();
        if meta.packet_mode == enabled {
            return;
        }
        if enabled && !meta.ring_buffer.is_empty() {
            let buffered = meta.ring_buffer.len();
            meta.packets.push_back(buffered);
        } else if !enabled {
            meta.packets.clear();
        }
        meta.packet_mode = enabled;
    }

    pub fn packet_mode(&self) -> bool {
        self.pipe.pipe_meta.lock().packet_mode
    }

    /// Execute one read with `SPLICE_F_NONBLOCK` semantics without mutating
    /// the shared open-file-description flags.
    pub async fn read_with_nonblock(
        &self,
        buf: &mut [u8],
        force_nonblock: bool,
    ) -> Result<usize, SysError> {
        if !force_nonblock || self.flags().contains(OpenFlags::O_NONBLOCK) {
            return <Self as File>::read(self, buf).await;
        }
        if !self.readable() {
            return Err(SysError::EBADF);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let mut guard = self.pipe.pipe_meta.lock();
        if guard.ring_buffer.is_empty() {
            return if guard.is_write_closed {
                Ok(0)
            } else {
                Err(SysError::EAGAIN)
            };
        }
        let copied = Self::read_locked(&mut guard, buf);
        let waiters = core::mem::take(&mut guard.write_waker);
        drop(guard);
        wake_all(waiters);
        Ok(copied)
    }

    /// Execute one write with `SPLICE_F_NONBLOCK` semantics without changing
    /// `O_NONBLOCK` for other threads sharing this file description.
    pub async fn write_with_nonblock(
        &self,
        buf: &[u8],
        force_nonblock: bool,
    ) -> Result<usize, SysError> {
        if !force_nonblock || self.flags().contains(OpenFlags::O_NONBLOCK) {
            return <Self as File>::write(self, buf).await;
        }
        if !self.writable() {
            return Err(SysError::EBADF);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let mut guard = self.pipe.pipe_meta.lock();
        if guard.is_read_closed {
            return Err(SysError::EPIPE);
        }
        let requested = if guard.packet_mode {
            buf.len().min(crate::syscall::fs::PIPE_BUF_LEN.min(4096))
        } else {
            buf.len()
        };
        let required = if requested <= 4096 { requested } else { 1 };
        let free = guard.ring_buffer.capacity() - guard.ring_buffer.len();
        if free < required {
            return Err(SysError::EAGAIN);
        }
        let pushed = Self::write_locked(&mut guard, &buf[..requested.min(free)]);
        if pushed == 0 {
            return Err(SysError::EAGAIN);
        }
        let waiters = core::mem::take(&mut guard.read_waker);
        drop(guard);
        wake_all(waiters);
        Ok(pushed)
    }

    fn read_locked(meta: &mut PipeMeta, buf: &mut [u8]) -> usize {
        if !meta.packet_mode {
            return meta.ring_buffer.read(buf);
        }
        let Some(packet_len) = meta.packets.pop_front() else {
            // Bytes without a record boundary would make subsequent reads
            // ambiguous and indicates an internal producer bug.
            assert!(meta.ring_buffer.is_empty(), "packet pipe lost a boundary");
            return 0;
        };
        let output_len = buf.len().min(packet_len);
        let copied = meta.ring_buffer.read(&mut buf[..output_len]);
        let mut discard = packet_len.saturating_sub(copied);
        let mut scratch = [0u8; 128];
        while discard != 0 {
            let amount = discard.min(scratch.len());
            let removed = meta.ring_buffer.read(&mut scratch[..amount]);
            assert!(removed != 0, "packet pipe payload shorter than boundary");
            discard -= removed;
        }
        copied
    }

    fn write_locked(meta: &mut PipeMeta, buf: &[u8]) -> usize {
        let written = meta.ring_buffer.write(buf);
        if meta.packet_mode && written != 0 {
            meta.packets.push_back(written);
        }
        written
    }

    /// Duplicate bytes from this pipe into another pipe without consuming the
    /// source, as required by `tee(2)`.
    pub async fn tee_to(
        &self,
        target: &PipeFileObj,
        len: usize,
        nonblock: bool,
    ) -> Result<usize, SysError> {
        if !self.readable() || !target.writable() {
            return Err(SysError::EBADF);
        }
        if Arc::ptr_eq(&self.pipe, &target.pipe) {
            return Err(SysError::EINVAL);
        }
        if len == 0 {
            return Ok(0);
        }

        let cap = len.min(self.pipe_capacity()).min(target.pipe_capacity());
        let mut staging = Vec::new();
        staging
            .try_reserve_exact(cap)
            .map_err(|_| SysError::ENOMEM)?;

        loop {
            let (source_len, source_closed) = {
                let source = self.pipe.pipe_meta.lock();
                (source.ring_buffer.len(), source.is_write_closed)
            };
            if source_len == 0 {
                if source_closed {
                    return Ok(0);
                }
                if nonblock {
                    return Err(SysError::EAGAIN);
                }
                crate::task::signal::interruptible_await(PipeRecvFut::new(
                    self.pipe.clone(),
                    PollEvents::IN,
                ))
                .await
                .map_err(|_| SysError::EINTR)?;
                continue;
            }

            let (target_free, target_closed) = {
                let target_meta = target.pipe.pipe_meta.lock();
                (
                    target_meta.ring_buffer.capacity() - target_meta.ring_buffer.len(),
                    target_meta.is_read_closed,
                )
            };
            if target_closed {
                return Err(SysError::EPIPE);
            }
            if target_free == 0 {
                if nonblock {
                    return Err(SysError::EAGAIN);
                }
                let ready = crate::task::signal::interruptible_await(PipeSendFut::new(
                    target.pipe.clone(),
                    PollEvents::OUT,
                ))
                .await
                .map_err(|_| SysError::EINTR)?;
                if ready.contains(PollEvents::ERR) {
                    return Err(SysError::EPIPE);
                }
                continue;
            }

            let wanted = len.min(source_len).min(target_free);
            staging.resize(wanted, 0);
            let copied = {
                let source = self.pipe.pipe_meta.lock();
                let packet_limit = if source.packet_mode {
                    *source
                        .packets
                        .front()
                        .expect("packet pipe payload has no boundary")
                } else {
                    source.ring_buffer.len()
                };
                let preview_len = staging.len().min(packet_limit);
                source.ring_buffer.peek(&mut staging[..preview_len])
            };
            if copied == 0 {
                continue;
            }

            let mut target_meta = target.pipe.pipe_meta.lock();
            if target_meta.is_read_closed {
                return Err(SysError::EPIPE);
            }
            let written = Self::write_locked(&mut target_meta, &staging[..copied]);
            if written == 0 {
                if nonblock {
                    return Err(SysError::EAGAIN);
                }
                drop(target_meta);
                continue;
            }
            let waiters = core::mem::take(&mut target_meta.read_waker);
            drop(target_meta);
            wake_all(waiters);
            return Ok(written);
        }
    }
}

#[async_trait]
impl File for PipeFileObj {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        self.operate
    }

    fn writable(&self) -> bool {
        !self.operate
    }

    /// net_outbound: 管道不可寻址,lseek 必须返回 ESPIPE。默认 seek 做位置算术会让 git
    ///   误判 pack 输入管道(子进程 stdin)为可寻址 → 试图 rewind 流 → 读位置错乱 →
    ///   "remote did not send all necessary objects"。默认路径保持默认 seek,字节不变。
    #[cfg(feature = "net_outbound")]
    fn seek(&self, _offset: super::vfs::file::SeekFrom) -> Result<usize, SysError> {
        Err(SysError::ESPIPE)
    }

    /// 暴露底层 inode，部分测试用例依赖于拿到管道自身的 inode
    fn inode(&self) -> Result<Arc<dyn Inode>, SysError> {
        Ok(self.pipe.clone())
    }

    // ★[LTP pipe12] 管道需支持 FIONREAD: 回报当前可读字节数(缓冲区内已有数据量)。
    //   pipe12 写满/写部分后用 ioctl(fd, FIONREAD, &nbytes) 校验字节数是否等于写入量。
    fn ioctl(&self, cmd: usize, arg: usize) -> SysResult {
        const FIONREAD: usize = 0x541B;
        match cmd {
            FIONREAD => {
                let n = self.pipe.pipe_meta.lock().ring_buffer.len() as i32;
                crate::syscall::uaccess::write_val::<i32>(arg, n)?;
                Ok(0)
            }
            _ => Err(SysError::ENOTTY),
        }
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        // 读端校验:非读句柄一律 EBADF;零长读直接成功返回 0。
        if !self.readable() {
            return Err(SysError::EBADF);
        }
        if buf.is_empty() {
            return Ok(0);
        }

        let endpoint = self.pipe.clone();
        let no_wait = self.flags().contains(OpenFlags::O_NONBLOCK);

        if no_wait {
            let mut guard = endpoint.pipe_meta.lock();
            // 缓冲为空时:写端已关回 EOF(0),否则非阻塞回 EAGAIN。
            if guard.ring_buffer.is_empty() {
                return match guard.is_write_closed {
                    true => Ok(0),
                    false => Err(SysError::EAGAIN),
                };
            }
            let copied = Self::read_locked(&mut guard, buf);
            // ★[修复] 读走数据腾空间 → 唤醒【全部】等待写空间的写者(poll 电平触发)
            let waiters = core::mem::take(&mut guard.write_waker);
            drop(guard);
            wake_all(waiters);
            return Ok(copied);
        }

        loop {
            // ★[信号可打断] 阻塞等对端写入时用 SignalIntrFut 竞争:未屏蔽信号(SIGINT/SIGTERM/SIGKILL…)
            //   先到则回 EINTR,让 syscall 边界 check_and_handle 得以运行 → 卡管道读的进程可被杀/回收
            //   (hackbench 拆解卡死根因)。无信号时行为同原 PipeRecvFut await。
            let signaled = crate::task::signal::interruptible_await(PipeRecvFut::new(
                endpoint.clone(),
                PollEvents::IN,
            ))
            .await
            .map_err(|_| SysError::EINTR)?;
            if signaled.contains(PollEvents::HUP) {
                return Ok(0);
            }

            let mut guard = endpoint.pipe_meta.lock();
            let copied = Self::read_locked(&mut guard, buf);
            if copied > 0 {
                // ★[修复] 同上:唤醒【全部】等待写空间的写者
                let waiters = core::mem::take(&mut guard.write_waker);
                drop(guard);
                wake_all(waiters);
                return Ok(copied);
            }
            if guard.is_write_closed {
                return Ok(0);
            }
            // 走到此处说明被并发抢先取空了缓冲区，重新进入循环等待下一个可读通知。
        }
    }

    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        // 写端校验:非写句柄一律 EBADF;零长写直接成功返回 0。
        if !self.writable() {
            return Err(SysError::EBADF);
        }
        if buf.is_empty() {
            return Ok(0);
        }

        let endpoint = self.pipe.clone();
        let no_wait = self.flags().contains(OpenFlags::O_NONBLOCK);
        let requested = {
            let packet_mode = endpoint.pipe_meta.lock().packet_mode;
            if packet_mode {
                buf.len().min(crate::syscall::fs::PIPE_BUF_LEN.min(4096))
            } else {
                buf.len()
            }
        };
        let atomic = requested <= 4096;
        let required = if atomic { requested } else { 1 };

        if no_wait {
            let mut guard = endpoint.pipe_meta.lock();
            // 读端已关→EPIPE;缓冲已满→EAGAIN(满时 write 也只会回 0,等价 EAGAIN)。
            if guard.is_read_closed {
                return Err(SysError::EPIPE);
            }
            let free = guard.ring_buffer.capacity() - guard.ring_buffer.len();
            let pushed = if free < required {
                0
            } else {
                Self::write_locked(&mut guard, &buf[..requested.min(free)])
            };
            if pushed == 0 {
                return Err(SysError::EAGAIN);
            }
            // ★[修复·根因] 写入数据 → 唤醒【全部】在该管道 poll/阻塞读的读者(poll 电平触发)
            let waiters = core::mem::take(&mut guard.read_waker);
            drop(guard);
            wake_all(waiters);
            return Ok(pushed);
        }

        loop {
            // ★[信号可打断] 同 read:阻塞等对端腾出空间时,未屏蔽信号先到则回 EINTR(卡管道写亦可被杀)。
            let signaled = crate::task::signal::interruptible_await(PipeSendFut::with_min_space(
                endpoint.clone(),
                PollEvents::OUT,
                required,
            ))
            .await
            .map_err(|_| SysError::EINTR)?;
            if signaled.contains(PollEvents::ERR) {
                return Err(SysError::EPIPE);
            }

            let mut guard = endpoint.pipe_meta.lock();
            if guard.is_read_closed {
                return Err(SysError::EPIPE);
            }
            let free = guard.ring_buffer.capacity() - guard.ring_buffer.len();
            let pushed = if free < required {
                0
            } else {
                Self::write_locked(&mut guard, &buf[..requested.min(free)])
            };
            if pushed > 0 {
                // ★[修复·根因] 写入数据 → 唤醒【全部】读者。poll 电平触发:多任务 poll 同一管道
                //   (如 hackbench 18 子进程等同一 go 管道)时只唤醒一个会让其余永久睡死 → 死锁。
                let waiters = core::mem::take(&mut guard.read_waker);
                drop(guard);
                wake_all(waiters);
                return Ok(pushed);
            }
            // 走到此处说明被并发抢先填满了缓冲区，重新进入循环等待下一个可写通知。
        }
        // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:os/src/fs/pipefs.rs
    }

    async fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, SysError> {
        Err(SysError::ESPIPE)
    }

    async fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, SysError> {
        Err(SysError::ESPIPE)
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        match self.operate {
            // 当前句柄是写端
            false => {
                let current = get_waker().await;
                let endpoint = self.pipe.clone();
                let mut guard = endpoint.pipe_meta.lock();
                // 读端已关贡献 ERR 位作为初值。
                let mut ready = if guard.is_read_closed {
                    PollEvents::ERR
                } else {
                    PollEvents::empty()
                };
                match events.contains(PollEvents::OUT) && !guard.ring_buffer.is_full() {
                    true => ready |= PollEvents::OUT,
                    false => {
                        if !guard.write_waker.iter().any(|w| w.will_wake(&current)) {
                            guard.write_waker.push_back(current);
                        }
                    }
                }
                ready
            }
            // 当前句柄是读端
            true => {
                let endpoint = self.pipe.clone();
                let current = get_waker().await;
                let mut guard = endpoint.pipe_meta.lock();
                // 写端已关贡献 HUP 位作为初值。
                let mut ready = if guard.is_write_closed {
                    PollEvents::HUP
                } else {
                    PollEvents::empty()
                };
                match events.contains(PollEvents::IN) && !guard.ring_buffer.is_empty() {
                    true => ready |= PollEvents::IN,
                    false => {
                        if !guard.read_waker.iter().any(|w| w.will_wake(&current)) {
                            guard.read_waker.push_back(current);
                        }
                    }
                }
                ready
            }
        }
    }

    /// io_uring multishot poll must remain armed after reporting a level-ready
    /// pipe.  The ordinary `base_poll` only queues a waiter while not ready,
    /// which is sufficient for one-shot poll but loses the next producer wake
    /// if the pipe was still readable at rearm time.  Retain the supplied
    /// waiter unconditionally for the requested direction, then take the
    /// authoritative readiness snapshot under the same pipe lock.
    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        let mut guard = self.pipe.pipe_meta.lock();
        if self.operate {
            if events.contains(PollEvents::IN)
                && !guard.read_waker.iter().any(|old| old.will_wake(waker))
            {
                guard.read_waker.push_back(waker.clone());
            }
            let mut ready = if guard.is_write_closed {
                PollEvents::HUP
            } else {
                PollEvents::empty()
            };
            if events.contains(PollEvents::IN) && !guard.ring_buffer.is_empty() {
                ready |= PollEvents::IN;
            }
            ready
        } else {
            if events.contains(PollEvents::OUT)
                && !guard.write_waker.iter().any(|old| old.will_wake(waker))
            {
                guard.write_waker.push_back(waker.clone());
            }
            let mut ready = if guard.is_read_closed {
                PollEvents::ERR
            } else {
                PollEvents::empty()
            };
            if events.contains(PollEvents::OUT) && !guard.ring_buffer.is_full() {
                ready |= PollEvents::OUT;
            }
            ready
        }
    }
}

impl Drop for PipeFileObj {
    fn drop(&mut self) {
        let endpoint = self.pipe.clone();
        let mut guard = endpoint.pipe_meta.lock();
        // 读端析构关读侧并唤醒全部待写者;写端析构关写侧并唤醒全部待读者。
        let waiters = if self.operate {
            guard.is_read_closed = true;
            core::mem::take(&mut guard.write_waker)
        } else {
            guard.is_write_closed = true;
            core::mem::take(&mut guard.read_waker)
            // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/pipefs.rs
        };
        drop(guard);
        wake_all(waiters);
    }
}

pub struct PipeDentry {
    inner: DentryInner,
}

impl PipeDentry {
    pub fn new() -> Arc<Self> {
        let base = DentryInner::new("", None);
        Arc::new(Self { inner: base })
        // ★[借鉴·Chronix] 下 20 行沿用自 Chronix:os/src/fs/pipefs.rs
    }
}

unsafe impl Sync for PipeDentry {}
unsafe impl Send for PipeDentry {}

impl Dentry for PipeDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, _name: &str, _parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        panic!("cannot create a pipe in this way");
    }
}

/// 顶层入口：构造一条管道，分别返回它的读端文件与写端文件
pub fn make_pipe(capacity: usize) -> (Arc<dyn File>, Arc<dyn File>) {
    let shared_inode = PipeInode::new(capacity);
    // 两端各自挂一个绑定到同一 inode 的 dentry,helper 把"建 dentry + set_inode"收成一处。
    let bound_dentry = || {
        let d = PipeDentry::new();
        d.set_inode(shared_inode.clone());
        d
    };
    let reader_handle = PipeFileObj::new(bound_dentry(), true, shared_inode.clone());
    let writer_handle = PipeFileObj::new(bound_dentry(), false, shared_inode);
    (reader_handle, writer_handle)
}
