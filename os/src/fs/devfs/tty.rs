//! tty 终端字符设备的具体实现
#![allow(unused)]

use alloc::{
    boxed::Box,
    sync::Arc,
    vec::{self, Vec},
};
use async_trait::async_trait;
use hal::console::console_getchar;
use lazy_static::lazy_static;
use spin::Once;
use strum::FromRepr;

use crate::{
    devices::CharDevice,
    drivers::serial::UART0,
    fs::{
        vfs::{
            file::PollEvents, inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode,
            InodeInner,
        },
        Kstat, OpenFlags, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::{SysError, SysResult},
    task::{current_task, suspend_current_and_run_next},
};
// ★[onsite·W6] tty ISIG 行规程:控制字符 → 前台进程组信号。
use crate::{
    signal::{SigInfo, SIGINT, SIGQUIT, SIGTSTP},
    task::manager::PROCESS_GROUP_MANAGER,
};

/// 这些常量编码均取自 <asm-generic/ioctls.h> 里的终端 ioctl 命令定义
#[derive(FromRepr, Debug)]
#[repr(usize)]
enum TtyIoctlCmd {
    // 下面这组命令作用于 struct termios
    /// 查询串口现有的配置参数
    TCGETS = 0x5401,
    /// 不等待，直接写入新的串口配置
    TCSETS = 0x5402,
    /// 待输入输出缓冲区清空后再生效新的串口配置
    TCSETSW = 0x5403,
    /// 先把输入输出缓冲区清空，然后生效新的串口配置
    TCSETSF = 0x5404,
    /// 下面这组命令作用于 struct termio
    /// 查询串口现有的配置参数
    TCGETA = 0x5405,
    /// 不等待，直接写入新的串口配置
    #[allow(unused)]
    TCSETA = 0x5406,
    /// 待输入输出缓冲区清空后再生效新的串口配置
    #[allow(unused)]
    TCSETAW = 0x5407,
    /// 先把输入输出缓冲区清空，然后生效新的串口配置
    #[allow(unused)]
    TCSETAF = 0x5408,
    /// 在异步串行模式且 arg 为 0 时，向线路发出约 0.25~0.5 秒的 break 信号（一串连续的零比特）
    TCSBRK = 0x5409,
    /// 取得该终端当前前台进程组的进程组 ID
    TIOCGPGRP = 0x540F,
    /// 指定该终端的前台进程组 ID
    TIOCSPGRP = 0x5410,
    /// 读取终端窗口大小
    TIOCGWINSZ = 0x5413,
    /// 设定终端窗口大小
    TIOCSWINSZ = 0x5414,
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct WinSize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16, // 横向像素数，此处不参与处理
    ws_ypixel: u16, // 纵向像素数，此处不参与处理
                    // ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/fs/devfs/tty.rs
}

impl WinSize {
    fn new() -> Self {
        Self {
            ws_row: 67,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

/// 内存布局与 <asm-generic/termbits.h> 里的 termios 一致
#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct Termios {
    /// 输入处理相关的模式标志
    pub iflag: u32,
    /// 输出处理相关的模式标志
    pub oflag: u32,
    /// 硬件控制相关的模式标志
    pub cflag: u32,
    /// 本地处理相关的模式标志
    pub lflag: u32,
    /// 所用行规程的编号
    pub line: u8,
    /// 特殊控制字符表
    pub cc: [u8; 19],
}

impl Termios {
    pub fn new() -> Self {
        Self {
            // 输入标志的组合：IMAXBEL | IUTF8 | IXON | IXANY | ICRNL | BRKINT
            iflag: 0o66402,
            // 输出标志的组合：OPOST | ONLCR
            oflag: 0o5,
            // 控制标志的组合：HUPCL | CREAD | CSIZE | EXTB
            cflag: 0o2277,
            // 本地标志的组合：IEXTEN | ECHOTCL | ECHOKE ECHO | ECHOE | ECHOK | ISIG | ICANON
            lflag: 0o105073,
            line: 0,
            cc: [
                3,   // VINTR Ctrl-C
                28,  // VQUIT
                127, // VERASE
                21,  // VKILL
                4,   // VEOF Ctrl-D
                0,   // VTIME
                1,   // VMIN
                0,   // VSWTC
                17,  // VSTART
                19,  // VSTOP
                26,  // VSUSP Ctrl-Z
                255, // VEOL
                18,  // VREPAINT
                15,  // VDISCARD
                23,  // VWERASE
                22,  // VLNEXT
                255, // VEOL2
                0, 0,
            ],
        }
    }

    pub fn is_icrnl(&self) -> bool {
        const ICRNL: u32 = 0o0000400;
        match self.iflag & ICRNL {
            0 => false,
            _ => true,
        }
    }

    pub fn is_echo(&self) -> bool {
        const ECHO: u32 = 0o0000010;
        !matches!(self.lflag & ECHO, 0)
    }
}

pub static TTY: Once<Arc<TtyFileObj>> = Once::new();

pub struct TtyFileObj {
    pub(crate) meta: SpinNoIrqLock<TtyMetadata>,
    inner: FileShared,
}

impl TtyFileObj {
    pub fn new(dentry: Arc<dyn Dentry>) -> Arc<Self> {
        let inner = FileShared {
            offset: 0.into(),
            dentry,
            flags: SpinNoIrqLock::new(OpenFlags::empty()),
        };
        let meta = SpinNoIrqLock::new(TtyMetadata {
            // 注意：shell 会读取这个前台进程组 ID，初值必须为 1
            fg_pgid: 1u32,
            win_size: WinSize::new(),
            termios: Termios::new(),
        });
        Arc::new(Self { meta, inner })
    }

    /// ★[onsite·W6] 向前台进程组 fg_pgid 的每个成员投递进程级信号(Ctrl-C 等)。
    fn send_signal_to_fg(&self, signo: usize) {
        let pgid = self.meta.lock().fg_pgid as usize;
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

pub struct TtyMetadata {
    fg_pgid: u32,
    win_size: WinSize,
    termios: Termios,
}

#[async_trait]
impl File for TtyFileObj {
    fn file_inner(&self) -> &FileShared {
        &self.inner
    }

    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        true
    }

    async fn read(&self, dst: &mut [u8]) -> Result<usize, SysError> {
        let serial = UART0.clone();
        let mut got = serial.read(dst).await;
        // 取一份当前 termios 的快照，决定后续的 CR->LF 规范化与回显行为
        let term_snapshot = self.meta.lock().termios;

        // ★[onsite·W6] ISIG 行规程:若开启 ISIG,扫描输入中的控制字符(VINTR/VQUIT/VSUSP),
        //   向【前台进程组】投递 SIGINT/SIGQUIT/SIGTSTP,并把该控制字符从数据流剔除(不传给程序)。
        //   使 Ctrl-C 打断前台程序(cat/sleep)、trap 脚本键盘触发成为可能。默认动作(Term/Stop)与
        //   进程组管理均已就绪,此处只补"tty→信号"触发环。
        const ISIG: u32 = 0o0000001;
        let mut signaled = false;
        if term_snapshot.lflag & ISIG != 0 && got > 0 {
            let cc = &term_snapshot.cc;
            let (vintr, vquit, vsusp) = (cc[0], cc[1], cc[10]); // VINTR / VQUIT / VSUSP
            let mut i = 0;
            while i < got {
                let b = dst[i];
                let sig = if b == vintr {
                    Some(SIGINT)
                } else if b == vquit {
                    Some(SIGQUIT)
                } else if b == vsusp {
                    Some(SIGTSTP)
                } else {
                    None
                };
                match sig {
                    Some(signo) => {
                        self.send_signal_to_fg(signo);
                        signaled = true;
                        // 从缓冲剔除控制字符:后续字节前移,got 减 1,i 不前进。
                        dst.copy_within(i + 1..got, i);
                        got -= 1;
                    }
                    None => i += 1,
                }
            }
        }
        // 只剩控制字符(全被剔除)→ 读被信号打断,返回 EINTR 而非 Ok(0)(后者会被当作 EOF 误关 stdin)。
        if signaled && got == 0 {
            return Err(SysError::EINTR);
        }

        // ICRNL：把刚读入字节里的回车原地替换成换行
        match term_snapshot.is_icrnl() {
            true => dst[..got]
                .iter_mut()
                .filter(|byte| **byte == b'\r')
                .for_each(|byte| *byte = b'\n'),
            false => {}
        }
        // ECHO：把读到的内容原样回写到串口(只回显有效字节 dst[..got],不含被剔除的控制字符/尾部残留)
        if let true = term_snapshot.is_echo() {
            self.write(&dst[..got]).await;
        }
        Ok(got)
    }

    async fn base_poll(&self, events: PollEvents) -> PollEvents {
        let serial = UART0.clone();
        let mut available = PollEvents::empty();
        // 仅对调用方关心的方向做底层探询
        match events.contains(PollEvents::IN) {
            true if serial.poll_in().await => available |= PollEvents::IN,
            _ => {}
        }
        match events.contains(PollEvents::OUT) {
            true if serial.poll_out().await => available |= PollEvents::OUT,
            _ => {}
        }
        available
    }

    async fn write(&self, src: &[u8]) -> Result<usize, SysError> {
        // 直接转交底层串口，返回实际写出的字节数
        Ok(UART0.clone().write(src).await)
    }

    fn ioctl(&self, request: usize, value: usize) -> SysResult {
        use TtyIoctlCmd::*;
        // 把原始命令码解码成枚举；不认识的命令一律返回 EINVAL
        let cmd = match TtyIoctlCmd::from_repr(request) {
            Some(decoded) => decoded,
            None => {
                log::error!("[TtyFileObj::ioctl] cmd {request} not included");
                return Err(SysError::EINVAL);
            }
        };
        log::debug!("[TtyFileObj::ioctl] cmd {:?}, value {:#x}", cmd, value);
        match cmd {
            // 读取 termios：把当前配置拷贝给用户
            TCGETS | TCGETA => {
                let snapshot = self.meta.lock().termios;
                unsafe {
                    *(value as *mut Termios) = snapshot;
                }
                Ok(0)
            }
            // 写入 termios：用用户提供的配置覆盖（此处三种变体一视同仁）
            TCSETS | TCSETSW | TCSETSF => {
                let incoming = unsafe { *(value as *const Termios) };
                self.meta.lock().termios = incoming;
                log::debug!("termios {:#x?}", self.meta.lock().termios);
                Ok(0)
            }
            // 取前台进程组 ID
            TIOCGPGRP => {
                let group = self.meta.lock().fg_pgid;
                log::debug!("[TtyFileObj::ioctl] get fg pgid {group}");
                unsafe {
                    *(value as *mut u32) = group;
                }
                Ok(0)
            }
            // 设前台进程组 ID
            TIOCSPGRP => {
                let group = unsafe { *(value as *const u32) };
                self.meta.lock().fg_pgid = group;
                log::debug!("[TtyFileObj::ioctl] set fg pgid {group}");
                Ok(0)
            }
            // 取窗口尺寸
            TIOCGWINSZ => {
                let dims = self.meta.lock().win_size;
                log::debug!("[TtyFileObj::ioctl] get window size {dims:?}",);
                unsafe {
                    *(value as *mut WinSize) = dims;
                }
                Ok(0)
            }
            // 设窗口尺寸
            TIOCSWINSZ => {
                let dims = unsafe { *(value as *const WinSize) };
                self.meta.lock().win_size = dims;
                Ok(0)
            }
            TCSBRK => Ok(0),
            // ★[onsite·防崩机+rustc兼容] 已识别但未特殊处理的 tty ioctl(如 TCSETA/TCSETAW/TCSETAF
            //   旧 termio 结构的 set 操作)返回 Ok(0)"接受并忽略",而【非】ENOTTY——rustc/std 派生链接器时
            //   会对该 ioctl 结果直接 unwrap,返 ENOTTY 会让 rustc 用户态 panic(实测 LA rustc 崩在此)。
            //   真正读数据的 ioctl(TCGETS/TIOCGWINSZ)已在上方显式处理;此处兜底"假装成功"最兼容,
            //   且绝不 todo!() 崩内核(真正非法的 request 在上方首个 match 已返 EINVAL)。
            other => {
                log::debug!("[TtyFileObj::ioctl] unhandled cmd {:?} → Ok(0)", other);
                Ok(0)
            }
        }
    }
}

pub struct TtyInodeObj {
    inner: InodeInner,
    char_dev: Arc<dyn CharDevice>,
}

impl TtyInodeObj {
    pub fn new(super_block: Arc<dyn SuperBlock>) -> Arc<Self> {
        // TODO：设备号目前直接绑定 UART0，将来应由设备管理器分配
        Arc::new(Self {
            inner: InodeInner::new(Some(super_block), InodeMode::CHAR, 0),
            char_dev: UART0.clone(),
        })
    }
}

impl Inode for TtyInodeObj {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let nd = self.inode_inner();
        // 先把三组时间各自的秒/纳秒拆成具名分量，下面填表时直接引用
        let (a_sec, a_nsec) = {
            let t = nd.atime();
            (t.tv_sec, t.tv_nsec)
        };
        let (m_sec, m_nsec) = {
            let t = nd.mtime();
            (t.tv_sec, t.tv_nsec)
        };
        let (c_sec, c_nsec) = {
            let t = nd.ctime();
            (t.tv_sec, t.tv_nsec)
        };
        Kstat {
            st_dev: 0,
            st_rdev: 0,
            st_ino: nd.ino as u64,
            st_mode: nd.mode().bits() as _,
            st_nlink: nd.nlink() as u32,
            st_size: nd.size() as _,
            st_uid: 0,
            st_gid: 0,
            _pad0: 0,
            _pad1: 0,
            st_blksize: 0,
            st_blocks: 0,
            st_atime_sec: a_sec as _,
            st_atime_nsec: a_nsec as _,
            st_mtime_sec: m_sec as _,
            st_mtime_nsec: m_nsec as _,
            st_ctime_sec: c_sec as _,
            st_ctime_nsec: c_nsec as _,
        }
    }

    fn getxattr(&self, want: crate::fs::XstatMask) -> crate::fs::Xstat {
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/tty.rs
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
        let nd = self.inode_inner();
        let at = nd.atime();
        let mt = nd.mtime();
        let ct = nd.ctime();
        // 把已取出的 TimeSpec 折叠成 statx 时间戳，避免三处近同字面量重复
        let stamp = |ts: crate::timer::ffi::TimeSpec| StatxTimestamp {
            tv_sec: ts.tv_sec as _,
            tv_nsec: ts.tv_nsec as _,
            _reserved: 0,
        };
        Xstat {
            stx_mask: (want & SUPPORTED_MASK).bits,
            stx_nlink: nd.nlink() as u32,
            stx_mode: nd.mode().bits() as _,
            stx_ino: nd.ino as u64,
            stx_size: nd.size() as _,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_attributes_mask: 0,
            stx_uid: 0,
            stx_gid: 0,
            stx_blocks: 0,
            stx_atime: stamp(at),
            stx_mtime: stamp(mt),
            stx_ctime: stamp(ct),
            stx_btime: StatxTimestamp {
                tv_sec: 0,
                tv_nsec: 0,
                _reserved: 0,
                // ★[借鉴·Chronix] 下 17 行沿用自 Chronix:os/src/fs/devfs/tty.rs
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

pub struct TtyDentryNode {
    inner: DentryInner,
}

impl TtyDentryNode {
    // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/tty.rs
    pub fn new(name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<Self> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }
}

unsafe impl Send for TtyDentryNode {}
unsafe impl Sync for TtyDentryNode {}

impl Dentry for TtyDentryNode {
    fn dentry_inner(&self) -> &DentryInner {
        &self.inner
    }

    fn new(&self, name: &str, parent: Option<Arc<dyn Dentry>>) -> Arc<dyn Dentry> {
        Arc::new(Self {
            inner: DentryInner::new(name, parent),
        })
    }

    fn open(self: Arc<Self>, flags: OpenFlags) -> Option<Arc<dyn File>> {
        if let Some(pty) = crate::fs::devfs::pty::open_controlling_tty(self.clone(), flags) {
            return Some(pty);
        }
        Some(TtyFileObj::new(self.clone()))
    }
}
