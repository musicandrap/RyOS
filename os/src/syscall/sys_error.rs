use strum::FromRepr;

/// 内核 errno 枚举：每个判别值与 Linux `asm-generic/errno.h` 中的数值一一对应，
/// 因而可以直接当作系统调用的返回错误码使用（ABI 约定，数值不可更改）。
// ★[借鉴·Chronix] 下 83 行沿用自 Chronix:os/src/syscall/sys_error.rs
#[derive(Clone, Copy, Debug, Eq, PartialEq, FromRepr)]
#[repr(i32)]
pub enum SysError {
    /// Operation not permitted
    EPERM = 1,
    /// No such file or directory
    ENOENT = 2,
    /// No such process
    ESRCH = 3,
    /// Interrupted system call
    EINTR = 4,
    /// I/O error
    EIO = 5,
    /// No such device or address
    ENXIO = 6,
    /// Argument list too long
    E2BIG = 7,
    /// Exec format error
    ENOEXEC = 8,
    /// Bad file number
    EBADF = 9,
    /// No child processes
    ECHILD = 10,
    /// Resource temporarily unavailable
    EAGAIN = 11,
    /// Out of memory
    ENOMEM = 12,
    /// Permission denied
    EACCES = 13,
    /// Bad address
    EFAULT = 14,
    /// Block device required
    ENOTBLK = 15,
    /// Device or resource busy
    EBUSY = 16,
    /// File exists
    EEXIST = 17,
    /// Cross-device link
    EXDEV = 18,
    /// No such device
    ENODEV = 19,
    /// Not a directory
    ENOTDIR = 20,
    /// Is a directory
    EISDIR = 21,
    /// Invalid argument
    EINVAL = 22,
    /// File table overflow
    ENFILE = 23,
    /// Too many open files
    EMFILE = 24,
    /// Not a typewriter
    ENOTTY = 25,
    /// Text file busy
    ETXTBSY = 26,
    /// File too large
    EFBIG = 27,
    /// No space left on device
    ENOSPC = 28,
    /// Illegal seek
    ESPIPE = 29,
    /// Read-only file system
    EROFS = 30,
    /// Too many links
    EMLINK = 31,
    /// Broken pipe
    EPIPE = 32,
    /// Math argument out of domain of func
    EDOM = 33,
    /// Math result not representable
    ERANGE = 34,
    /// Resource deadlock would occur
    EDEADLK = 35,
    /// File name too long
    ENAMETOOLONG = 36,
    /// No record locks available
    ENOLCK = 37,
    /// Invalid system call number
    ENOSYS = 38,
    /// Directory not empty
    ENOTEMPTY = 39,
    /// Too many symbolic links encountered
    ELOOP = 40,
    // SysV 消息队列所需的两个 IPC 错误码（ENOMSG=42、EIDRM=43）。
    // msgrcv 在 IPC_NOWAIT 且队列空时须报 ENOMSG，队列已被删除则报 EIDRM；
    // 若不单列这两个码，msgctl/msgrcv/msgsnd 的相关用例会被迫退化成笼统的 EINVAL。
    /// No message of desired type
    ENOMSG = 42,
    /// Identifier removed
    EIDRM = 43,
    /// Value too large for defined data type
    EOVERFLOW = 75,
    /// File descriptor is in a bad state (for example a disabled io_uring).
    EBADFD = 77,
    // 扩展属性 (xattr) 查询失败专用码 ENODATA=61。
    // 目标属性不存在时实现须返回 ENODATA，对应 LTP 用例会校验缺属性 / XATTR_REPLACE
    // 等场景；少了它就无法准确表达“属性不存在”这一语义。
    /// No data available
    ENODATA = 61,
    /// Timer expired
    ETIME = 62,
    /// Authentication or message integrity check failed.
    EBADMSG = 74,
    /// Socket operation on non-socket
    ENOTSOCK = 88,
    /// Destination address required
    EDESTADDRREQ = 89,
    /// sendmsg bigger than biggest message
    EMSGSIZE = 90,
    /// Protocol wrong type for socket
    EPROTOTYPE = 91,
    // sock opt not support
    ENOPROTOOPT = 92,
    /// Protocol not supported
    EPROTONOSUPPORT = 93,
    /// Unsupported
    EOPNOTSUPP = 95,
    /// unsupported protocol
    EAFNOSUPPORT = 97,
    /// Socket address is already in use
    EADDRINUSE = 98,
    /// Address not available
    EADDRNOTAVAIL = 99,
    /// Network is unreachable
    ENETUNREACH = 101,
    /// Connection reset
    ECONNRESET = 104,
    /// Transport endpoint is already connected
    EISCONN = 106,
    /// The socket is not connected
    ENOTCONN = 107,
    /// time out
    ETIMEOUT = 110,
    /// Connection refused
    ECONNREFUSED = 111,
    /// A nonblocking connection attempt is already in progress.
    EALREADY = 114,
    /// The socket is nonblocking and the connection cannot be completed
    /// immediately.(connect.2)
    EINPROGRESS = 115,
    /// Stale file handle
    ESTALE = 116,
    /// Operation canceled
    ECANCELED = 125,
    /// Required key not available
    ENOKEY = 126,
    EOWNERDIED = 130,
}

impl SysError {
    /// 返回该错误对应的数值，以 `isize` 形式给出（便于直接放进系统调用返回值）。
    pub const fn code(self) -> isize {
        self as isize
    }

    /// 反向操作：把一个 i32 数值还原成对应的 `SysError` 变体；未知取值视为编程错误。
    pub fn from_i32(raw_code: i32) -> Self {
        match Self::from_repr(raw_code) {
            Some(err) => err,
            None => panic!("unknown error"),
        }
    }
}
