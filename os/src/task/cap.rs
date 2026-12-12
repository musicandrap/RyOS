/// Linux 能力（capability）标志枚举（与 linux/capability.h 对应）
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CapSet {
    /// 无视文件属主权限的约束（POSIX）
    ///
    /// 当系统开启 `_POSIX_CHOWN_RESTRICTED` 时，仍可更改文件的属主与属组
    Chown = 0,

    /// 无视全部 DAC 访问约束（POSIX）
    ///
    /// 含 ACL 执行权限（若开启 `_POSIX_ACL`），但受 `LINUX_IMMUTABLE` 保护的文件除外
    DacOverride = 1,

    /// 无视文件/目录的读取与搜索约束（POSIX）
    ///
    /// 含 ACL 约束（若开启 `_POSIX_ACL`），但受 `LINUX_IMMUTABLE` 保护的文件除外
    DacReadSearch = 2,

    /// 跳过文件操作中的 UID 匹配约束（POSIX）
    ///
    /// 无视"文件属主 UID 必须等于用户 UID"这一约束（`CAP_FSETID` 适用的场景除外）
    Fowner = 3,

    /// 跳过 setuid/setgid 位的设置约束（POSIX）
    ///
    /// 无视下列约束：
    /// - 设置 setuid 位时，要求有效用户 ID 与文件属主一致
    /// - 设置 setgid 位时，要求有效组 ID 与文件属主一致
    Fsetid = 4,

    /// 跳过信号发送时的权限检查（POSIX）
    ///
    /// 无视"发送信号时真实/有效用户 ID 须与目标进程匹配"这一约束
    Kill = 5,

    /// 准许变更组身份（POSIX）
    ///
    /// 允许调用 setgid(2)、setgroups(2)
    /// 允许在套接字凭证传递时伪造 GID
    Setgid = 6,

    /// 准许变更用户身份（POSIX）
    ///
    /// 允许调用 setuid(2) 一族函数（含 fsuid）
    /// 允许在套接字凭证传递时伪造 PID
    Setuid = 7,

    /// 操作能力边界集（Linux 扩展）
    ///
    /// 允许：
    /// - 把能力加入当前进程的可继承集
    /// - 把能力从能力边界集中删除
    /// - 调整进程的安全位（securebits）
    Setpcap = 8,

    /// 更改不可变/只追加这两类文件属性（Linux 扩展）
    ///
    /// 允许修改 S_IMMUTABLE 与 S_APPEND 文件属性
    LinuxImmutable = 9,

    /// 在低端口上提供网络服务（Linux 扩展）
    ///
    /// 允许把 TCP/UDP 套接字绑定到 1024 以下端口
    /// 允许把 ATM VCI 绑定到 32 以下
    NetBindService = 10,

    /// 网络广播与组播（Linux 扩展）
    ///
    /// 允许进行广播以及监听组播
    NetBroadcast = 11,

    /// 网络管理类权限（Linux 扩展）
    ///
    /// 允许：
    /// - 配置网络接口
    /// - 管理 IP 防火墙/伪装/统计
    /// - 设置套接字的调试选项
    /// - 更改路由表
    /// - 把套接字的属主设为任意进程/进程组
    /// - 透明代理时绑定任意地址
    /// - 设置服务类型（TOS）
    /// - 开启混杂模式
    /// - 清空驱动的统计数据
    /// - 组播
    NetAdmin = 12,

    /// 使用原始套接字（Linux 扩展）
    ///
    /// 允许使用 RAW 与 PACKET 套接字
    /// 允许透明代理时绑定任意地址
    NetRaw = 13,

    /// 锁定内存页（Linux 扩展）
    ///
    /// 允许锁定共享内存段
    /// 允许使用 mlock 与 mlockall
    IpcLock = 14,

    /// 跳过 IPC 所有权检查（Linux 扩展）
    ///
    /// 无视 IPC 的所有权检查
    IpcOwner = 15,

    /// 操作内核模块（Linux 扩展）
    ///
    /// 允许加载/卸载内核模块（可不受限地改动内核）
    SysModule = 16,

    /// 直接访问硬件（Linux 扩展）
    ///
    /// 允许使用 ioperm/iopl 访问
    /// 允许经由 /dev/bus/usb 向任意设备发送 USB 消息
    SysRawio = 17,

    /// 调用 chroot(2)（Linux 扩展）
    ///
    /// 允许使用 chroot()
    SysChroot = 18,

    /// 跟踪任意进程（Linux 扩展）
    ///
    /// 允许对任意进程执行 ptrace()
    SysPtrace = 19,

    /// 配置进程记账（Linux 扩展）
    ///
    /// 允许配置进程记账（process accounting）
    SysPacct = 20,

    /// 系统管理类权限（Linux 扩展）
    ///
    /// 允许：
    /// - 配置安全注意键（SAK）
    /// - 管理随机数设备
    /// - 设置磁盘配额
    /// - 设置域名
    /// - 设置主机名
    /// - 执行 mount()/umount()，建立新的 SMB 连接
    /// - 部分 autofs 根操作
    /// - nfsservctl
    /// - 虚拟机中断请求（VM86_REQUEST_IRQ）
    /// - Alpha 架构上的 PCI 配置读写
    /// - MIPS 架构上的 irix_prctl（setstacksize）
    /// - m68k 上的缓存刷新（sys_cacheflush）
    /// - 删除信号量
    /// - 变更 IPC 对象所有权（替代 `CAP_CHOWN`）
    /// - 对共享内存段加锁/解锁
    /// - 开启/关闭交换空间
    SysAdmin = 21,

    /// 重启系统的权限（Linux 扩展）
    ///
    /// 允许调用 reboot()
    SysBoot = 22,

    /// 抬升优先级（Linux 扩展）
    ///
    /// 允许：
    /// - 抬升优先级
    /// - 设置不同 UID 进程的优先级
    /// - 为自身进程设置 FIFO/RR 调度策略
    /// - 设置其他进程的调度策略
    /// - 设置其他进程的 CPU 亲和性
    /// - 设置实时 I/O 优先级类
    SysNice = 23,

    /// 无视资源限制（Linux 扩展）
    ///
    /// 允许：
    /// - 无视资源限制
    /// - 设置资源限制
    /// - 无视配额限制
    /// - 无视 ext2 的保留空间
    /// - 调整 ext3 的日志模式
    /// - 无视 IPC 消息队列的大小限制
    /// - 允许实时时钟中断频率超过 64Hz
    /// - 无视控制台分配的数量上限
    /// - 无视键盘映射的数量上限
    /// - 控制内存回收行为
    SysResource = 24,

    /// 操作系统时钟（Linux 扩展）
    ///
    /// 允许：
    /// - 调整系统时钟
    /// - MIPS 架构上的 irix_stime
    /// - 设置实时时钟
    SysTime = 25,

    /// 配置终端设备（Linux 扩展）
    ///
    /// 允许配置 TTY 设备
    /// 允许对 TTY 调用 vhangup()
    SysTtyConfig = 26,

    /// 建立设备节点（Linux 扩展）
    ///
    /// 允许执行 mknod() 的特权操作
    Mknod = 27,

    /// 文件租约（Linux 扩展）
    ///
    /// 允许对文件获取租约（lease）
    Lease = 28,

    /// 写入审计日志（Linux 扩展）
    ///
    /// 允许通过单播 netlink 套接字写入审计日志
    AuditWrite = 29,

    /// 配置审计系统（Linux 扩展）
    ///
    /// 允许通过单播 netlink 套接字配置审计
    AuditControl = 30,

    /// 操作文件能力（Linux 扩展）
    ///
    /// 允许在文件上设置/移除能力
    /// 允许把 uid=0 映射进子用户命名空间
    Setfcap = 31,

    /// 无视 MAC 访问控制（Linux 扩展）
    ///
    /// 基础内核并不强制 MAC 策略。
    /// LSM 模块可借助此能力实现策略的覆盖
    MacOverride = 32,

    /// 管理 MAC 策略（Linux 扩展）
    ///
    /// 基础内核并不要求 MAC 配置。
    /// LSM 模块可借助此能力实现策略修改时的检查
    MacAdmin = 33,

    /// 配置内核日志（Linux 扩展）
    ///
    /// 允许配置内核 syslog（即 printk 行为）
    Syslog = 34,

    /// 触发系统唤醒（Linux 扩展）
    ///
    /// 允许触发系统唤醒操作
    WakeAlarm = 35,

    /// 阻止系统挂起（Linux 扩展）
    ///
    /// 允许阻止系统进入挂起
    BlockSuspend = 36,

    /// 读取审计日志（Linux 扩展）
    ///
    /// 允许通过组播 netlink 套接字读取审计日志
    AuditRead = 37,

    /// 系统性能监控（Linux 扩展）
    ///
    /// 允许借助 perf_events 等子系统执行性能监控的特权操作
    Perfmon = 38,

    /// BPF 高级能力（Linux 扩展）
    ///
    /// 允许：
    /// - 创建任意类型的 BPF map
    /// - 使用验证器的高级特性（间接访问/循环等）
    /// - 加载 BPF 类型格式（BTF）
    /// - 获取 BPF 程序的 JIT 代码
    /// - 使用 bpf_spin_lock() 辅助函数
    Bpf = 39,

    /// 检查点/恢复操作（Linux 扩展）
    ///
    /// 允许：
    /// - 与检查点/恢复有关的操作
    /// - 在 clone3() 时指定 PID
    /// - 写入 ns_last_pid
    CheckpointRestore = 40,
}

impl CapSet {
    /// 当前支持的最大能力值（对应 `CAP_LAST_CAP`）
    pub const LAST: CapSet = CapSet::CheckpointRestore;

    /// 判断给定的能力数值是否合法（对应 `cap_valid`）
    pub fn is_valid(code: u32) -> bool {
        code <= Self::LAST as u32
    }

    /// 求出该能力在能力集中的下标（对应 `CAP_TO_INDEX`）
    ///
    /// 即该能力位于 u32 数组中的第几个元素
    pub fn to_index(self) -> usize {
        (self as u32 as usize) >> 5
    }

    /// 求出该能力在 u32 中对应的位掩码（对应 `CAP_TO_MASK`）
    ///
    /// 即该能力在所在 u32 数组元素内的比特掩码
    pub fn to_mask(self) -> u32 {
        1 << ((self as u32) & 31)
    }

    /// 由整数值构造能力枚举
    ///
    /// 数值非法时返回 None
    pub fn from_u32(code: u32) -> Option<Self> {
        if !Self::is_valid(code) {
            return None;
        }
        Some(unsafe { core::mem::transmute(code) })
    }
}

// 让该枚举支持迭代
impl IntoIterator for CapSet {
    type Item = Self;
    type IntoIter = core::iter::Copied<core::slice::Iter<'static, Self>>;

    fn into_iter(self) -> Self::IntoIter {
        ALL_CAPABILITIES.iter().copied()
    }
}

/// 列举全部能力值的静态数组
const ALL_CAPABILITIES: [CapSet; 41] = [
    CapSet::Chown,
    CapSet::DacOverride,
    CapSet::DacReadSearch,
    CapSet::Fowner,
    CapSet::Fsetid,
    CapSet::Kill,
    CapSet::Setgid,
    CapSet::Setuid,
    CapSet::Setpcap,
    CapSet::LinuxImmutable,
    CapSet::NetBindService,
    CapSet::NetBroadcast,
    CapSet::NetAdmin,
    CapSet::NetRaw,
    CapSet::IpcLock,
    CapSet::IpcOwner,
    CapSet::SysModule,
    CapSet::SysRawio,
    CapSet::SysChroot,
    CapSet::SysPtrace,
    CapSet::SysPacct,
    CapSet::SysAdmin,
    CapSet::SysBoot,
    CapSet::SysNice,
    CapSet::SysResource,
    CapSet::SysTime,
    CapSet::SysTtyConfig,
    CapSet::Mknod,
    CapSet::Lease,
    CapSet::AuditWrite,
    CapSet::AuditControl,
    CapSet::Setfcap,
    CapSet::MacOverride,
    CapSet::MacAdmin,
    CapSet::Syslog,
    CapSet::WakeAlarm,
    CapSet::BlockSuspend,
    CapSet::AuditRead,
    CapSet::Perfmon,
    CapSet::Bpf,
    CapSet::CheckpointRestore,
];
