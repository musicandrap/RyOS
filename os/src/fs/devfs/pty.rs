//! Unix98 PTY 主从终端。
//!
//! `/dev/ptmx` 每次打开都会建立一对内核字节队列，并在 `/dev/pts/N`
//! 发布对应从端。主端模拟终端控制器，从端供 shell/调试器作为控制终端使用。

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
};
use async_trait::async_trait;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::{
    fs::{
        devfs::tty::TtyInodeObj,
        vfs::{file::PollEvents, Dentry, DentryInner, File, FileShared},
        OpenFlags,
    },
    net::waker::WakerCell,
    signal::{SigInfo, SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGWINCH},
    sync::mutex::SpinNoIrqLock,
    syscall::{
        uaccess::{read_val, write_val},
        SysError, SysResult,
    },
    task::{current_task, manager::PROCESS_GROUP_MANAGER},
};

static NEXT_PTY_NUMBER: AtomicUsize = AtomicUsize::new(0);
/// 会话 ID 到控制终端的弱引用。弱引用避免会话表反向延长 PTY 生命周期；
/// fork/exec 都保留 sid，因此无需在每个 TCB 复制文件对象。
static CONTROLLING_PTYS: SpinNoIrqLock<BTreeMap<usize, Weak<PtyPair>>> =
    SpinNoIrqLock::new(BTreeMap::new());

#[repr(C)]
#[derive(Clone, Copy)]
struct WinSize {
    row: u16,
    col: u16,
    xpixel: u16,
    ypixel: u16,
}

impl WinSize {
    const fn default_terminal() -> Self {
        Self {
            row: 24,
            col: 80,
            xpixel: 0,
            ypixel: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    line: u8,
    cc: [u8; 19],
}

impl Termios {
    const fn default_terminal() -> Self {
        Self {
            iflag: 0o66402,
            oflag: 0o5,
            cflag: 0o2277,
            lflag: 0o105073,
            line: 0,
            cc: [
                3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26, 255, 18, 15, 23, 22, 255, 0, 0,
            ],
        }
    }
}

struct PtyMetadata {
    unlocked: bool,
    controlling_sid: u32,
    foreground_pgid: u32,
    winsize: WinSize,
    termios: Termios,
}

struct PtyPair {
    number: usize,
    /// `vhangup()` increments this generation.  Open descriptions remember
    /// the generation in which they were created, so only descriptions that
    /// predate the hangup are revoked; a later open starts a fresh session.
    generation: AtomicUsize,
    /// Serialises short queue operations with generation changes.  It is never
    /// held across an await; its only job is to close the check-then-I/O race
    /// between a concurrent writer and `vhangup()`.
    lifecycle: SpinNoIrqLock<()>,
    /// 主端写入、从端读取（终端输入）。
    master_to_slave: SpinNoIrqLock<VecDeque<u8>>,
    /// ICANON 模式下尚未遇到行结束符的输入。
    canonical_pending: SpinNoIrqLock<VecDeque<u8>>,
    /// 从端写入、主端读取（终端输出）。
    slave_to_master: SpinNoIrqLock<VecDeque<u8>>,
    metadata: SpinNoIrqLock<PtyMetadata>,
    master_reader: WakerCell,
    slave_reader: WakerCell,
}

impl PtyPair {
    fn new(number: usize) -> Arc<Self> {
        Arc::new(Self {
            number,
            generation: AtomicUsize::new(0),
            lifecycle: SpinNoIrqLock::new(()),
            master_to_slave: SpinNoIrqLock::new(VecDeque::new()),
            canonical_pending: SpinNoIrqLock::new(VecDeque::new()),
            slave_to_master: SpinNoIrqLock::new(VecDeque::new()),
            metadata: SpinNoIrqLock::new(PtyMetadata {
                unlocked: false,
                controlling_sid: 0,
                foreground_pgid: 0,
                winsize: WinSize::default_terminal(),
                termios: Termios::default_terminal(),
            }),
            master_reader: WakerCell::new(),
            slave_reader: WakerCell::new(),
        })
    }

    fn signal_winch(&self) {
        self.signal_foreground_group(SIGWINCH);
    }

    fn signal_foreground_group(&self, signo: usize) {
        let pgid = self.metadata.lock().foreground_pgid as usize;
        if pgid == 0 {
            return;
        }
        if let Some(group) = PROCESS_GROUP_MANAGER.get_group(pgid) {
            for weak in group.iter() {
                if let Some(task) = weak.upgrade() {
                    task.recv_sigs_process_level(SigInfo {
                        si_signo: signo,
                        si_code: SigInfo::KERNEL,
                        si_pid: None,
                        ..SigInfo::default()
                    });
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PtySide {
    Master,
    Slave,
}

pub struct PtyFile {
    inner: FileShared,
    pair: Arc<PtyPair>,
    side: PtySide,
    generation: usize,
}

impl PtyFile {
    fn new(
        dentry: Arc<dyn Dentry>,
        pair: Arc<PtyPair>,
        side: PtySide,
        flags: OpenFlags,
    ) -> Arc<Self> {
        let generation = pair.generation.load(Ordering::Acquire);
        Arc::new(Self {
            inner: FileShared {
                dentry,
                offset: AtomicUsize::new(0),
                flags: SpinNoIrqLock::new(flags),
            },
            pair,
            side,
            generation,
        })
    }

    #[inline]
    fn is_hung_up(&self) -> bool {
        self.generation != self.pair.generation.load(Ordering::Acquire)
    }

    fn input_queue(&self) -> &SpinNoIrqLock<VecDeque<u8>> {
        match self.side {
            PtySide::Master => &self.pair.slave_to_master,
            PtySide::Slave => &self.pair.master_to_slave,
        }
    }

    fn input_waker(&self) -> &WakerCell {
        match self.side {
            PtySide::Master => &self.pair.master_reader,
            PtySide::Slave => &self.pair.slave_reader,
        }
    }

    fn queue_len(&self) -> usize {
        self.input_queue().lock().len()
    }

    fn write_master_input(&self, buf: &[u8]) {
        const IGNCR: u32 = 0o200;
        const ICRNL: u32 = 0o400;
        const INLCR: u32 = 0o100;
        const ISIG: u32 = 0o1;
        const ICANON: u32 = 0o2;
        const ECHO: u32 = 0o10;
        const ECHOE: u32 = 0o20;
        const VINTR: usize = 0;
        const VQUIT: usize = 1;
        const VERASE: usize = 2;
        const VKILL: usize = 3;
        const VEOF: usize = 4;
        const VSUSP: usize = 10;
        const VEOL: usize = 11;

        let termios = self.pair.metadata.lock().termios;
        let canonical = termios.lflag & ICANON != 0;
        let mut published = false;
        let mut echoed = false;
        for &raw in buf {
            let byte = match raw {
                b'\r' if termios.iflag & IGNCR != 0 => continue,
                b'\r' if termios.iflag & ICRNL != 0 => b'\n',
                b'\n' if termios.iflag & INLCR != 0 => b'\r',
                other => other,
            };

            if termios.lflag & ISIG != 0 {
                let signal = if byte == termios.cc[VINTR] {
                    Some(SIGINT)
                } else if byte == termios.cc[VQUIT] {
                    Some(SIGQUIT)
                } else if byte == termios.cc[VSUSP] {
                    Some(SIGTSTP)
                } else {
                    None
                };
                if let Some(signo) = signal {
                    self.pair.signal_foreground_group(signo);
                    continue;
                }
            }

            if canonical && byte == termios.cc[VERASE] {
                if self.pair.canonical_pending.lock().pop_back().is_some()
                    && termios.lflag & ECHOE != 0
                {
                    self.pair.slave_to_master.lock().extend([8, b' ', 8]);
                    echoed = true;
                }
                continue;
            }
            if canonical && byte == termios.cc[VKILL] {
                self.pair.canonical_pending.lock().clear();
                continue;
            }

            if termios.lflag & ECHO != 0 {
                let mut output = self.pair.slave_to_master.lock();
                if byte == b'\n' {
                    output.extend([b'\r', b'\n']);
                } else {
                    output.push_back(byte);
                }
                echoed = true;
            }

            if canonical {
                let eof = byte == termios.cc[VEOF];
                let line_end = byte == b'\n' || (termios.cc[VEOL] != 0 && byte == termios.cc[VEOL]);
                if !eof {
                    self.pair.canonical_pending.lock().push_back(byte);
                }
                if eof || line_end {
                    let pending = self
                        .pair
                        .canonical_pending
                        .lock()
                        .drain(..)
                        .collect::<VecDeque<_>>();
                    self.pair.master_to_slave.lock().extend(pending);
                    published = true;
                }
            } else {
                self.pair.master_to_slave.lock().push_back(byte);
                published = true;
            }
        }
        if echoed {
            self.pair.master_reader.wake();
        }
        if published {
            self.pair.slave_reader.wake();
        }
    }

    fn write_slave_output(&self, buf: &[u8]) {
        const OPOST: u32 = 0o1;
        const ONLCR: u32 = 0o4;
        let termios = self.pair.metadata.lock().termios;
        let translate_newline = termios.oflag & (OPOST | ONLCR) == (OPOST | ONLCR);
        let mut output = self.pair.slave_to_master.lock();
        for &byte in buf {
            if translate_newline && byte == b'\n' {
                output.push_back(b'\r');
            }
            output.push_back(byte);
        }
        drop(output);
        self.pair.master_reader.wake();
    }
}

/// `/dev/tty` 的动态打开入口：有控制 PTY 的会话返回该 PTY 从端；没有则让
/// 调用方回退到启动 UART，保持早期 init/官方脚本的既有行为。
pub fn open_controlling_tty(dentry: Arc<dyn Dentry>, flags: OpenFlags) -> Option<Arc<dyn File>> {
    let sid = current_task()?.sid();
    let pair = {
        let mut table = CONTROLLING_PTYS.lock();
        let pair = table.get(&sid).and_then(Weak::upgrade);
        if pair.is_none() {
            table.remove(&sid);
        }
        pair
    }?;
    Some(PtyFile::new(dentry, pair, PtySide::Slave, flags))
}

/// Revoke the caller's controlling terminal in the same observable manner as
/// Linux `vhangup(2)`: old descriptions see EOF/EIO/HUP, blocked readers are
/// awakened, and the foreground process group receives SIGHUP then SIGCONT.
/// The PTY object itself stays published so a privileged login process can
/// reopen it and obtain a description in the new generation.
pub fn vhangup_controlling_tty() {
    let Some(task) = current_task() else {
        return;
    };
    let sid = task.sid();
    let pair = {
        let mut table = CONTROLLING_PTYS.lock();
        let pair = table.get(&sid).and_then(Weak::upgrade);
        if pair.is_none() {
            table.remove(&sid);
        }
        pair
    };
    let Some(pair) = pair else {
        return;
    };

    // Publish revocation before clearing buffers or delivering signals.  A
    // concurrent read/write that starts after this point must observe the new
    // generation and cannot repopulate queues that vhangup is revoking.
    {
        let _lifecycle = pair.lifecycle.lock();
        pair.generation.fetch_add(1, Ordering::AcqRel);
        pair.master_to_slave.lock().clear();
        pair.canonical_pending.lock().clear();
        pair.slave_to_master.lock().clear();
        pair.metadata.lock().controlling_sid = 0;
    }
    CONTROLLING_PTYS.lock().remove(&sid);
    pair.signal_foreground_group(SIGHUP);
    pair.signal_foreground_group(SIGCONT);
    pair.master_reader.wake();
    pair.slave_reader.wake();
}

#[async_trait]
impl File for PtyFile {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        true
    }

    async fn read(&self, buf: &mut [u8]) -> Result<usize, SysError> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            {
                let _lifecycle = self.pair.lifecycle.lock();
                if self.is_hung_up() {
                    return Ok(0);
                }
                let mut queue = self.input_queue().lock();
                if !queue.is_empty() {
                    let amount = core::cmp::min(buf.len(), queue.len());
                    for slot in &mut buf[..amount] {
                        *slot = queue
                            .pop_front()
                            .expect("PTY queue length changed while locked");
                    }
                    #[cfg(feature = "field_trace")]
                    crate::println!(
                        "[PTY_TRACE] op=read side={} tid={} requested={} returned={}",
                        if self.side == PtySide::Master {
                            "master"
                        } else {
                            "slave"
                        },
                        current_task().map_or(0, |task| task.tid()),
                        buf.len(),
                        amount,
                    );
                    return Ok(amount);
                }
            }
            if self.flags().contains(OpenFlags::O_NONBLOCK) {
                return Err(SysError::EAGAIN);
            }
            let task = current_task().unwrap().clone();
            if task.exit_requested()
                || task.with_sig_manager(|manager| {
                    manager.has_actionable_pending(manager.blocked_sigs)
                })
            {
                return Err(SysError::EINTR);
            }
            task.set_interruptable();
            let blocked = task.with_sig_manager(|manager| manager.blocked_sigs);
            task.set_wake_up_sigs(!blocked);
            let waker = crate::utils::async_utils::get_waker().await;
            self.input_waker().register(&waker);
            if self.is_hung_up() {
                task.set_running();
                return Ok(0);
            }
            if !self.input_queue().lock().is_empty() {
                task.set_running();
                continue;
            }
            crate::utils::async_utils::suspend_now().await;
            task.set_running();
            if task.exit_requested()
                || task.with_sig_manager(|manager| {
                    manager.has_actionable_pending(manager.blocked_sigs)
                })
            {
                return Err(SysError::EINTR);
            }
        }
    }

    async fn write(&self, buf: &[u8]) -> Result<usize, SysError> {
        let _lifecycle = self.pair.lifecycle.lock();
        if self.is_hung_up() {
            return Err(SysError::EIO);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        match self.side {
            PtySide::Master => self.write_master_input(buf),
            PtySide::Slave => self.write_slave_output(buf),
        }
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[PTY_TRACE] op=write side={} tid={} bytes={}",
            if self.side == PtySide::Master {
                "master"
            } else {
                "slave"
            },
            current_task().map_or(0, |task| task.tid()),
            buf.len(),
        );
        Ok(buf.len())
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        let mut ready = PollEvents::empty();
        if self.is_hung_up() {
            return PollEvents::HUP;
        }
        if events.contains(PollEvents::IN) && self.queue_len() != 0 {
            ready |= PollEvents::IN;
        }
        if events.contains(PollEvents::OUT) {
            ready |= PollEvents::OUT;
        }
        ready
    }

    async fn poll_with_waker(&self, events: PollEvents, waker: &core::task::Waker) -> PollEvents {
        if events.contains(PollEvents::IN) {
            self.input_waker().register(waker);
        }
        self.base_poll(events).await
    }

    fn ioctl(&self, request: usize, value: usize) -> SysResult {
        if self.is_hung_up() {
            return Err(SysError::EIO);
        }
        const TCGETS: usize = 0x5401;
        const TCSETS: usize = 0x5402;
        const TCSETSW: usize = 0x5403;
        const TCSETSF: usize = 0x5404;
        const TCSBRK: usize = 0x5409;
        const TCFLSH: usize = 0x540b;
        const TIOCSCTTY: usize = 0x540e;
        const TIOCGPGRP: usize = 0x540f;
        const TIOCSPGRP: usize = 0x5410;
        const TIOCOUTQ: usize = 0x5411;
        const TIOCGWINSZ: usize = 0x5413;
        const TIOCSWINSZ: usize = 0x5414;
        const FIONREAD: usize = 0x541b;
        const TIOCNOTTY: usize = 0x5422;
        const TIOCGSID: usize = 0x5429;
        const TIOCGPTN: usize = 0x8004_5430;
        const TIOCSPTLCK: usize = 0x4004_5431;

        #[cfg(feature = "field_trace")]
        crate::println!(
            "[PTY_TRACE] op=ioctl side={} tid={} request={:#x}",
            if self.side == PtySide::Master {
                "master"
            } else {
                "slave"
            },
            current_task().map_or(0, |task| task.tid()),
            request,
        );
        match request {
            TCGETS => write_val(value, self.pair.metadata.lock().termios).map(|_| 0),
            TCSETS | TCSETSW | TCSETSF => {
                self.pair.metadata.lock().termios = read_val(value)?;
                Ok(0)
            }
            TIOCGPTN if self.side == PtySide::Master => {
                write_val(value, self.pair.number as u32)?;
                Ok(0)
            }
            TIOCSPTLCK if self.side == PtySide::Master => {
                let locked = read_val::<i32>(value)? != 0;
                self.pair.metadata.lock().unlocked = !locked;
                Ok(0)
            }
            TIOCSCTTY => {
                let task = current_task().unwrap().clone();
                let sid = task.sid();
                // 只有会话首进程能取得控制终端；已属于别的会话的 PTY 不可
                // 被普通请求窃取。arg=1 是 Linux 的特权强制形式，root 探针可用。
                if task.pid() != sid {
                    return Err(SysError::EPERM);
                }
                let mut metadata = self.pair.metadata.lock();
                if metadata.controlling_sid != 0
                    && metadata.controlling_sid as usize != sid
                    && value != 1
                {
                    return Err(SysError::EPERM);
                }
                metadata.controlling_sid = sid as u32;
                drop(metadata);
                CONTROLLING_PTYS
                    .lock()
                    .insert(sid, Arc::downgrade(&self.pair));
                Ok(0)
            }
            TIOCNOTTY => {
                let sid = current_task().unwrap().sid();
                CONTROLLING_PTYS.lock().remove(&sid);
                let mut metadata = self.pair.metadata.lock();
                if metadata.controlling_sid as usize == sid {
                    metadata.controlling_sid = 0;
                }
                Ok(0)
            }
            TIOCGSID => {
                let sid = self.pair.metadata.lock().controlling_sid;
                if sid == 0 {
                    return Err(SysError::ENOTTY);
                }
                write_val(value, sid as i32)?;
                Ok(0)
            }
            TCSBRK => Ok(0),
            TIOCGPGRP => {
                let foreground = self.pair.metadata.lock().foreground_pgid;
                #[cfg(feature = "field_trace")]
                crate::println!(
                    "[PTY_TRACE] op=tcgetpgrp tid={} foreground={} caller_pgid={}",
                    current_task().map_or(0, |task| task.tid()),
                    foreground,
                    current_task().map_or(0, |task| task.pgid()),
                );
                write_val(value, foreground)?;
                Ok(0)
            }
            TIOCSPGRP => {
                let foreground = read_val(value)?;
                self.pair.metadata.lock().foreground_pgid = foreground;
                #[cfg(feature = "field_trace")]
                crate::println!(
                    "[PTY_TRACE] op=tcsetpgrp tid={} foreground={} caller_pgid={}",
                    current_task().map_or(0, |task| task.tid()),
                    foreground,
                    current_task().map_or(0, |task| task.pgid()),
                );
                Ok(0)
            }
            TIOCGWINSZ => {
                write_val(value, self.pair.metadata.lock().winsize)?;
                Ok(0)
            }
            TIOCSWINSZ => {
                self.pair.metadata.lock().winsize = read_val(value)?;
                self.pair.signal_winch();
                Ok(0)
            }
            FIONREAD => {
                write_val(value, self.queue_len() as i32)?;
                Ok(0)
            }
            TIOCOUTQ => {
                write_val(value, 0i32)?;
                Ok(0)
            }
            TCFLSH => {
                match value {
                    0 => self.input_queue().lock().clear(),
                    1 => match self.side {
                        PtySide::Master => self.pair.master_to_slave.lock().clear(),
                        PtySide::Slave => self.pair.slave_to_master.lock().clear(),
                    },
                    2 => {
                        self.input_queue().lock().clear();
                        match self.side {
                            PtySide::Master => self.pair.master_to_slave.lock().clear(),
                            PtySide::Slave => self.pair.slave_to_master.lock().clear(),
                        }
                    }
                    _ => return Err(SysError::EINVAL),
                }
                Ok(0)
            }
            _ => Err(SysError::ENOTTY),
        }
    }
}

pub struct PtsDentry {
    inner: DentryInner,
    pair: Arc<PtyPair>,
}

impl PtsDentry {
    fn new(name: &str, parent: Arc<dyn Dentry>, pair: Arc<PtyPair>) -> Arc<Self> {
        Arc::new(Self {
            inner: DentryInner::new(name, Some(parent)),
            pair,
        })
    }
}

impl Dentry for PtsDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            pair: self.pair.clone(),
        })
    }

    fn open(self: Arc<Self>, flags: OpenFlags) -> Option<Arc<dyn File>> {
        if !self.pair.metadata.lock().unlocked {
            return None;
        }
        let pair = self.pair.clone();
        Some(PtyFile::new(self, pair, PtySide::Slave, flags))
    }
}

pub struct PtmxDentry {
    inner: DentryInner,
    pts_root: Arc<dyn Dentry>,
}

impl PtmxDentry {
    pub fn new(name: &str, parent: Arc<dyn Dentry>, pts_root: Arc<dyn Dentry>) -> Arc<Self> {
        Arc::new(Self {
            inner: DentryInner::new(name, Some(parent)),
            pts_root,
        })
    }
}

impl Dentry for PtmxDentry {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
            pts_root: self.pts_root.clone(),
        })
    }

    fn open(self: Arc<Self>, flags: OpenFlags) -> Option<Arc<dyn File>> {
        let number = NEXT_PTY_NUMBER.fetch_add(1, Ordering::Relaxed);
        let pair = PtyPair::new(number);
        let name = alloc::format!("{number}");
        let slave = PtsDentry::new(&name, self.pts_root.clone(), pair.clone());
        let super_block = self.pts_root.inode()?.inode_inner().super_block.clone()?;
        slave.set_inode(TtyInodeObj::new(super_block));
        self.pts_root.add_child(slave.clone());
        crate::fs::vfs::DCACHE.wlock().insert(slave.path(), slave);
        Some(PtyFile::new(self, pair, PtySide::Master, flags))
    }
}
