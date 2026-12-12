//! 文件系统总聚合层：对外提供一致的文件系统访问入口。
//! File trait 在此处定义；OSInode 对 File 的实现见 `inode.rs`。
//! 标准输入输出（Stdin / Stdout）的具体实现位于 `stdio.rs`。
#![allow(missing_docs)]
pub mod stdio;
// ★ 自研 ext4：纯 Rust 编写，借助 per-inode/per-group 粒度的锁实现并发，并将块 IO 做成异步。该实现已彻底接管 lwext4 的职责，单核与多核场景共享同一份代码。
pub mod ext4_native;
// ★ 自研 FAT32：与 ext4 同时编入现场赛内核，由根盘超级块在运行时选择。
// 不能要求使用者在拿到未知官方镜像后先猜 FS=；猜错会把 FAT 当 ext4 并在挂载深处 panic。
pub mod devfs;
pub mod fat32;
pub mod fs;
pub mod page;
pub mod pipefs;
pub mod utils;
pub mod vfs;
// pub mod simplefs;
pub mod procfs;
pub mod tmpfs;

use devfs::{fstype::DevFsType, init_devfs};
use ext4_native::Ext4FSType;
use fat32::FatFSType;
use log::*;
use procfs::{fstype::ProcFSType, init_procfs};
pub use stdio::{Stdin, Stdout};

use alloc::{
    collections::btree_map::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec,
};
use core::sync::atomic::{AtomicU8, Ordering};
use tmpfs::{fstype::TmpFSType, init_tmpfs};
use vfs::{
    fstype::{FSType, MountFlags},
    DCACHE,
};

use crate::{
    devices::{DevMajor, DEVICE_MANAGER},
    sync::mutex::{SpinNoIrq, SpinNoIrqLock},
    syscall::SysError,
};
pub use ext4_native::Ext4SuperBlock;
pub use vfs::{SuperBlock, SuperBlockInner};

/// 文件系统注册中心：集中收纳并掌管全部文件系统类型的存续，
/// 内部以「名称 -> FSType」的形式建立查找表。
pub static FS_MANAGER: SpinNoIrqLock<BTreeMap<String, Arc<dyn FSType>>> =
    SpinNoIrqLock::new(BTreeMap::new());

const EXT4_FS_NAME: &str = "ext4";
const FAT32_FS_NAME: &str = "fat32";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OnDiskFsKind {
    Ext4 = 1,
    Fat32 = 2,
}

impl OnDiskFsKind {
    fn name(self) -> &'static str {
        match self {
            Self::Ext4 => EXT4_FS_NAME,
            Self::Fat32 => FAT32_FS_NAME,
        }
    }
}

/// 根文件系统格式。0 表示尚未完成识别。
static ROOT_FS_KIND: AtomicU8 = AtomicU8::new(0);

/// ext4 独有的块缓存回写协程只应在根盘确实为 ext4 时启动。
pub fn root_is_ext4() -> bool {
    ROOT_FS_KIND.load(Ordering::Acquire) == OnDiskFsKind::Ext4 as u8
}

/// 把单个文件系统类型登记进全局注册中心：
/// 以其自报的名称作为键，每次单独获取一次 FS_MANAGER 锁后写入。
fn enroll_fs(kind: Arc<dyn FSType>) {
    let key = kind.name().to_string();
    FS_MANAGER.lock().insert(key, kind);
}

/// 将所有文件系统类型逐一录入全局注册中心。
/// 挂载阶段需要借取 static 引用，因此在此统一完成登记。
fn bootstrap_filesystems() {
    // ext4 与 FAT32 同时存在；运行时按每块磁盘自己的超级块选择。
    let kinds: [Arc<dyn FSType>; 5] = [
        Ext4FSType::new(EXT4_FS_NAME),
        FatFSType::new(FAT32_FS_NAME),
        DevFsType::new(),
        ProcFSType::new(),
        TmpFSType::new(),
    ];
    kinds.into_iter().for_each(enroll_fs);
}

/// 依据名称取得文件系统类型的所有权句柄。
pub fn clone_filesystem(name: &str) -> Arc<dyn FSType> {
    match FS_MANAGER.lock().get(name) {
        Some(found) => Arc::clone(found),
        None => panic!(),
    }
}

/// ★[决赛·单盘健壮] 枚举所有块设备句柄，按 minor（=sda 序号）升序返回：blocks[0]=sda0、blocks[1]=sda1…
///   官方评测机只挂一块盘（x0=fs，含测试点）；本地 make test-* 挂两块（x0 根 + x1=disk.img）。
///   必须用 `find_dev_by_major`（找不到返回空 Vec、不 panic）而非 `find_dev_by_name`
///   （找不到即 `panic!("device not found")`），后者正是单盘环境崩在 manager.rs:232 的根因。
///   DeviceId 派生 Ord=(major, minor)，同为 Block 主号 → BTreeMap 按 minor 升序，序号即 sda 编号。
fn all_block_devices() -> alloc::vec::Vec<Arc<dyn crate::devices::BlockDevice>> {
    DEVICE_MANAGER
        .lock()
        .find_dev_by_major(DevMajor::Block)
        .into_iter()
        .filter_map(|d| d.as_blk())
        .collect()
}

/// 从块设备读取一个位于绝对字节偏移处的小端 u16。
fn read_disk_u16(dev: &dyn crate::devices::BlockDevice, byte_offset: usize) -> u16 {
    let block_size = dev.block_size();
    assert!(
        block_size >= 512,
        "[FS] unsupported block size: {block_size}"
    );
    let mut block = vec![0u8; block_size];
    dev.direct_read_block(byte_offset / block_size, &mut block);
    let within = byte_offset % block_size;
    assert!(
        within + 2 <= block_size,
        "[FS] split u16 probe is unsupported"
    );
    u16::from_le_bytes([block[within], block[within + 1]])
}

/// 识别 ext4/FAT32 根盘。识别发生在调用任何具体文件系统解析器之前，因此格式
/// 不匹配不会先进入 ext4/FAT 内部断言，也不会以宽泛回退掩盖坏盘。
fn detect_on_disk_fs(dev: &dyn crate::devices::BlockDevice) -> OnDiskFsKind {
    const EXT4_MAGIC_OFFSET: usize = 1024 + 56;
    const EXT4_MAGIC: u16 = 0xEF53;

    let ext4_magic = read_disk_u16(dev, EXT4_MAGIC_OFFSET);
    if ext4_magic == EXT4_MAGIC {
        return OnDiskFsKind::Ext4;
    }

    let block_size = dev.block_size();
    let mut boot = vec![0u8; block_size];
    dev.direct_read_block(0, &mut boot);
    let u16_at = |offset: usize| u16::from_le_bytes([boot[offset], boot[offset + 1]]);
    let u32_at = |offset: usize| {
        u32::from_le_bytes([
            boot[offset],
            boot[offset + 1],
            boot[offset + 2],
            boot[offset + 3],
        ])
    };
    let bytes_per_sector = u16_at(0x0B) as usize;
    let sectors_per_cluster = boot[0x0D] as usize;
    let reserved_sectors = u16_at(0x0E) as usize;
    let fat_count = boot[0x10] as usize;
    let root_entries = u16_at(0x11) as usize;
    let total_sectors = u32_at(0x20) as usize;
    let fat_size = u32_at(0x24) as usize;
    let root_cluster = u32_at(0x2C) as usize;
    let fat32_geometry = boot[0x1FE] == 0x55
        && boot[0x1FF] == 0xAA
        && (512..=4096).contains(&bytes_per_sector)
        && bytes_per_sector.is_power_of_two()
        && sectors_per_cluster != 0
        && sectors_per_cluster.is_power_of_two()
        && reserved_sectors != 0
        && (1..=2).contains(&fat_count)
        && root_entries == 0
        && fat_size != 0
        && root_cluster >= 2
        && total_sectors > reserved_sectors + fat_count * fat_size;
    if fat32_geometry {
        return OnDiskFsKind::Fat32;
    }

    panic!(
        "[FS] unsupported/corrupt root filesystem: ext4_magic={:#x} fat_sig={:#x}{:02x} bps={} spc={} reserved={} fats={} fat_size={} root_cluster={} total_sectors={}",
        ext4_magic,
        boot[0x1FF],
        boot[0x1FE],
        bytes_per_sector,
        sectors_per_cluster,
        reserved_sectors,
        fat_count,
        fat_size,
        root_cluster,
        total_sectors,
    );
}

/// 把一个已挂好的子文件系统根挂接到 `root` 之下：
/// 先登记为子目录项，记录其路径，最后写入 DCACHE（一次写锁）。
fn graft_onto_root(root: &Arc<dyn vfs::Dentry>, child: Arc<dyn vfs::Dentry>) {
    root.add_child(child.clone());
    log::info!("[FS] insert path: {}", child.path());
    DCACHE.wlock().insert(child.path(), child);
}

/// 文件系统子系统的初始化总入口
pub fn init() {
    bootstrap_filesystems();

    // ★[决赛·单盘健壮] 官方评测机只挂一块盘（x0=fs），本地 make test-* 挂两块（x0 根 + x1=disk.img）。
    //   原实现按架构硬写 sda0/sda1 两块盘，单盘环境第二块找不到即 panic（manager.rs:232 device not found）。
    //   改：先枚举实际块设备（升序 sda0、sda1…），据数量分流——
    //     · 单盘：唯一盘（两架构均为 sda0=blocks[0]）作根，不挂 sdcard；
    //     · 双盘：官方 fs 恒为 x0——RV 枚举顺序 x0→sda0=blocks[0]；LA(PCI) 枚举逆序 x0→sda1=blocks[1]。
    //   mount 仅凭 parent.is_none() 认根、不看名字参数，故直接把根盘设备句柄喂进去即可。
    let blocks = all_block_devices();
    assert!(!blocks.is_empty(), "[FS] no block device found");
    let two_disks = blocks.len() >= 2;

    let root_blk = if two_disks {
        #[cfg(target_arch = "riscv64")]
        {
            blocks[0].clone()
        }
        #[cfg(target_arch = "loongarch64")]
        {
            blocks[1].clone()
        }
    } else {
        blocks[0].clone()
    };

    // 依据真实超级块挂根盘；不是依据编译参数猜格式。
    let root_kind = detect_on_disk_fs(&*root_blk);
    ROOT_FS_KIND.store(root_kind as u8, Ordering::Release);
    let root_dentry = clone_filesystem(root_kind.name())
        .mount("/", None, MountFlags::empty(), Some(root_blk))
        .expect("[FS] root mount failed");

    // sdcard：仅当存在第二块盘时才挂（单盘官方环境跳过，不再因缺盘 panic）；挂载失败亦容忍。
    if two_disks {
        let sdcard_blk = {
            #[cfg(target_arch = "riscv64")]
            {
                blocks[1].clone()
            }
            #[cfg(target_arch = "loongarch64")]
            {
                blocks[0].clone()
            }
        };
        let sdcard_kind = detect_on_disk_fs(&*sdcard_blk);
        if let Some(sdcard_dentry) = clone_filesystem(sdcard_kind.name()).mount(
            "sdcard",
            Some(root_dentry.clone()),
            MountFlags::empty(),
            Some(sdcard_blk),
        ) {
            graft_onto_root(&root_dentry, sdcard_dentry);
        }
    }

    // devfs / procfs / tmpfs：三个伪文件系统都挂到磁盘根下方，唯一差别在于
    // 挂载点名与各自的初始化回调，故以「挂载点 + 回调」的表驱动方式逐个落地。
    let pseudo_mounts: [(&str, &str, fn(Arc<dyn vfs::Dentry>)); 3] = [
        ("devfs", "dev", init_devfs),
        ("procfs", "proc", init_procfs),
        ("tmpfs", "tmp", init_tmpfs),
    ];
    for (fs_name, mount_at, init_hook) in pseudo_mounts {
        let pseudo_dentry = clone_filesystem(fs_name)
            .mount(
                mount_at,
                Some(root_dentry.clone()),
                MountFlags::empty(),
                None,
            )
            .unwrap();
        init_hook(pseudo_dentry.clone());
        graft_onto_root(&root_dentry, pseudo_dentry);
    }

    // ★ [测试] VERIFYPERF=1（verifyperf feature）→ 生成 /tmp/perf_mode 标记（对应 make verify 的综合性能套件）。
    #[cfg(feature = "verifyperf")]
    {
        let _ = crate::fs::vfs::file::open_file(
            "/tmp/perf_mode",
            OpenFlags::O_CREAT | OpenFlags::O_WRONLY,
        );
        info!("[FS] VERIFYPERF=1: created /tmp/perf_mode (make verify perf suite)");
    }
    // ★ [测试] VERIFYPERF 与 SMP 同时开 → 再补一个 /tmp/smp_mode 标记；perf 脚本凭它切换到多核高压档。
    #[cfg(all(feature = "verifyperf", feature = "smp"))]
    {
        let _ = crate::fs::vfs::file::open_file(
            "/tmp/smp_mode",
            OpenFlags::O_CREAT | OpenFlags::O_WRONLY,
        );
        info!("[FS] VERIFYPERF+SMP: created /tmp/smp_mode (HIGH profile)");
    }

    info!("[FS] fs finish init");
}

bitflags::bitflags! {
    /// 对应 <uapi/linux/fcntl.h>
    pub struct AtFlags: i32 {
        /// dirfd 的特殊取值，表示 openat 应以当前工作目录为基准。
        const AT_FDCWD		        = -100;
        // 适用于 *at(2) 系列系统调用的通用标志。
        /// 遇到符号链接不再跟随。
        const AT_SYMLINK_NOFOLLOW   = 0x100;
        /// 遇到符号链接予以跟随。
        const AT_SYMLINK_FOLLOW     = 0x400;
        /// 抑制终端自动挂载。
        const AT_NO_AUTOMOUNT		= 0x800;
        /// 允许传空的相对路径，从而直接作用于 dirfd 本身。
        const AT_EMPTY_PATH			= 0x1000;

        // 下列标志目前仅服务于 statx(2)，
        // 将来或许会推广为通用标志，
        // 故不应挪作其它单系统调用专用标志使用。

        /// statx() 所需的同步方式
        const AT_STATX_SYNC_TYPE	= 0x6000;
        /// 沿用 stat() 的行为
        const AT_STATX_SYNC_AS_STAT	= 0x0000;
        /// 强制把属性与服务器同步
        const AT_STATX_FORCE_SYNC   = 0x2000;
        /// 不向服务器同步属性
        const AT_STATX_DONT_SYNC	= 0x4000;
        /// 作用范围覆盖整棵子树
        const AT_RECURSIVE			= 0x8000;

        // *at(2) 系列各自的单系统调用标志。
        // RyOS：这些标志宜在各自相关的系统调用函数内部定义。
    }
}

bitflags::bitflags! {
    /// 对应 <uapi/linux/fs.h>
    pub struct RwfFlags: i32 {
        /* 高优先级请求，可行时走轮询 */
        const RWF_HIPRI	            = 0x00000001;
        /* 单次 IO 级别的 O_DSYNC */
        const RWF_DSYNC	            = 0x00000002;
        /* 单次 IO 级别的 O_SYNC */
        const RWF_SYNC	            = 0x00000004;
        /* 单次 IO：若操作会阻塞则返回 -EAGAIN */
        const RWF_NOWAIT	        = 0x00000008;
        /* 单次 IO 级别的 O_APPEND */
        const RWF_APPEND	        = 0x00000010;
        /* 单次 IO：对 O_APPEND 的取反 */
        const RWF_NOAPPEND	        = 0x00000020;
        /* 原子写 */
        const RWF_ATOMIC	        = 0x00000040;
        /* 带缓冲的 IO，读写完成后即丢弃缓存 */
        const RWF_DONTCACHE	        = 0x00000080;
    }
}

bitflags::bitflags! {
    /// 对应 <linux/include/linux/splice.h>
    pub struct SpliceFlags: u32 {
        /* 移动页面而非复制 */
        const SPLICE_F_MOVE	        = 0x01;
        /* 管道 splice 时不要阻塞 */
        const SPLICE_F_NONBLOCK     = 0x02;
        /* 预期后续还有更多数据 */
        const SPLICE_F_MORE	        = 0x04;
        /* 传入的页面属于赠予（gift） */
        const SPLICE_F_GIFT	        = 0x08;

    }
}

bitflags::bitflags! {
    // 来源 <bits/fcntl-linux.h>。
    // 访问模式（O_RDONLY、O_WRONLY、O_RDWR）。
    // 文件创建类标志包括 O_CLOEXEC、O_CREAT、O_DIRECTORY、O_EXCL、
    // O_NOCTTY、O_NOFOLLOW、O_TMPFILE 和 O_TRUNC。
    pub struct OpenFlags: i32 {
        // 低 3 位留给访问模式
        // 注意：bitflags 不鼓励定义零值标志，因此不要直接判定 `O_RDONLY`
        // const O_RDONLY      = 0;
        const O_WRONLY      = 1;
        const O_RDWR        = 2;
        const O_ACCMODE     = 3;
        /// 若路径尚不存在，则按普通文件创建之。
        // ★[借鉴·Chronix] 下 23 行沿用自 Chronix:os/src/fs/mod.rs
        const O_CREAT       = 0o100;
        const O_EXCL        = 0o200;
        const O_NOCTTY      = 0o400;
        const O_TRUNC       = 0o1000;
        const O_APPEND      = 0o2000;
        const O_NONBLOCK    = 0o4000;
        const O_DSYNC       = 0o10000;
        const O_SYNC        = 0o4010000;
        const O_RSYNC       = 0o4010000;
        const O_DIRECTORY   = 0o200000;
        const O_NOFOLLOW    = 0o400000;
        const O_CLOEXEC     = 0o2000000;

        const O_ASYNC       = 0o20000;
        const O_DIRECT      = 0o40000;
        const O_LARGEFILE   = 0o100000;
        const O_NOATIME     = 0o1000000;
        const O_PATH        = 0o10000000;
        const O_TMPFILE     = 0o20200000;
    }
}

impl OpenFlags {
    /// 出于简化考虑略去合法性检查，直接给出 (可读否, 可写否) 二元组
    pub fn read_write(&self) -> (bool, bool) {
        let acc = self.access_mode();
        match acc {
            _ if acc == Self::O_WRONLY => (false, true),
            _ if acc == Self::O_RDWR => (true, true),
            // 既非纯写也非读写（含 O_RDONLY 与其它取值）一律按只读处理。
            _ => (true, false),
            // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:os/src/fs/mod.rs
        }
    }
}

impl OpenFlags {
    pub const CREATION_FLAGS: Self = Self::O_CLOEXEC
        .union(Self::O_CREAT)
        .union(Self::O_DIRECTORY)
        .union(Self::O_EXCL)
        .union(Self::O_NOCTTY)
        .union(Self::O_NOFOLLOW)
        .union(Self::O_TMPFILE)
        .union(Self::O_TRUNC);

    pub fn readable(&self) -> bool {
        self.contains(Self::O_RDWR) || !self.contains(Self::O_WRONLY)
    }

    pub fn writable(&self) -> bool {
        self.contains(Self::O_RDWR) || self.contains(Self::O_WRONLY)
    }

    pub fn access_mode(&self) -> Self {
        *self & Self::O_ACCMODE
    }

    pub fn status(&self) -> Self {
        // 去掉访问模式位，再剔除全部创建类标志，剩下的即状态标志。
        let drop_mask = Self::O_ACCMODE | Self::CREATION_FLAGS;
        *self & !drop_mask
    }

    /// 仅改写落在 mask 内的那些标志位，mask 之外的位保持原样
    pub fn masked_set_flags(&self, new_flags: OpenFlags, mask: OpenFlags) -> Self {
        let kept = self.difference(mask);
        let updated = new_flags.intersection(mask);
        kept | updated
    }
}

bitflags! {
    pub struct RenameFlags: i32 {
        /// 禁止覆盖目标
        const RENAME_NOREPLACE = 1 << 0;
        /// 互换源与目标
        const RENAME_EXCHANGE = 1 << 1;
        /// 在源处留下 whiteout
        const RENAME_WHITEOUT = 1 << 2;
    }
}

// 来源 <bits/struct_stat.h>
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct Kstat {
    /// 设备
    pub st_dev: u64,
    /// inode 编号
    pub st_ino: u64,
    /// 文件类型
    pub st_mode: u32,
    /// 硬链接数量
    pub st_nlink: u32,
    /// 用户 id
    pub st_uid: u32,
    /// 用户组 id
    pub st_gid: u32,
    /// 设备号
    pub st_rdev: u64,
    _pad0: u64,
    /// 文件大小
    pub st_size: i64,
    /// 块大小
    pub st_blksize: i32,
    _pad1: i32,
    /// 块数
    pub st_blocks: i64,
    /// 最近访问时间（秒）
    pub st_atime_sec: isize,
    /// 最近访问时间（纳秒）
    pub st_atime_nsec: isize,
    /// 最近修改时间（秒）
    pub st_mtime_sec: isize,
    /// 最近修改时间（纳秒）
    pub st_mtime_nsec: isize,
    /// 最近状态变更时间（秒）
    pub st_ctime_sec: isize,
    /// 最近状态变更时间（纳秒）
    pub st_ctime_nsec: isize,
}

#[derive(Debug, Clone)]
#[repr(C)]
pub struct Xstat {
    /// 位掩码，标明
    /// 哪些字段已被填充
    pub stx_mask: u32,
    /// 文件系统 I/O 的块大小
    pub stx_blksize: u32,
    /// 文件的额外属性指示位
    pub stx_attributes: u64,
    /// 硬链接数量
    pub stx_nlink: u32,
    /// 属主的用户 ID
    pub stx_uid: u32,
    /// 属主的组 ID
    pub stx_gid: u32,
    /// 文件类型与权限模式
    pub stx_mode: u16,
    /// inode 编号
    pub stx_ino: u64,
    /// 总字节数
    pub stx_size: u64,
    /// 已分配的 512B 块数
    pub stx_blocks: u64,
    /// 用以标示 stx_attributes 中
    /// 哪些位受支持的掩码
    pub stx_attributes_mask: u64,

    // 以下若干字段为文件的各类时间戳
    /// 最近访问
    pub stx_atime: StatxTimestamp,
    /// 创建
    pub stx_btime: StatxTimestamp,
    /// 最近状态变更
    pub stx_ctime: StatxTimestamp,
    /// 最近修改
    pub stx_mtime: StatxTimestamp,

    // 若此文件代表一个设备，则接下来的两个
    // 字段保存该设备的 ID
    /// 主设备号
    pub stx_rdev_major: u32,
    /// 次设备号
    pub stx_rdev_minor: u32,

    // 接下来的两个字段保存承载该文件所在
    // 文件系统的那个设备的 ID
    /// 主设备号
    pub stx_dev_major: u32,
    /// 次设备号
    pub stx_dev_minor: u32,

    /// 挂载 ID
    pub stx_mnt_id: u64,

    // 直接 I/O 的对齐约束
    pub stx_dio_mem_align: u32,
    pub std_dio_offset_align: u32,

    /// 子卷标识符
    pub stx_subvol: u64,

    // 直接 I/O 的原子写上限
    pub stx_atomic_write_unit_min: u32,
    pub stx_atomic_write_unit_max: u32,
    pub stx_atomic_write_segments_max: u32,

    /// 直接 I/O 读取时的文件偏移对齐
    pub stx_dio_read_offset_align: u32,

    /// Linux `struct statx` is a fixed 256-byte ABI.  Keep the reserved tail
    /// explicit so every successful call also clears it for newer userspace.
    pub stx_spare3: [u64; 9],
}

const _: () = assert!(core::mem::size_of::<Xstat>() == 256);

#[derive(Debug, Clone)]
#[repr(C)]
pub struct StatxTimestamp {
    /// 自纪元（UNIX 时间）起的秒数
    pub tv_sec: i64,
    /// 在 tv_sec 之上的纳秒数
    pub tv_nsec: u32,
    pub _reserved: i32,
}

const _: () = assert!(core::mem::size_of::<StatxTimestamp>() == 16);

bitflags! {
    /// Statx 掩码
    pub struct XstatMask: u32 {
        /// 需要 stx_mode & S_IFMT
        const STATX_TYPE = 1 << 0;
        /// 需要 stx_mode & !S_IFMT
        const STATX_MODE = 1 << 1;
        /// 需要 stx_nlink
        const STATX_NLINK = 1 << 2;
        /// 需要 stx_uid
        const STATX_UID = 1 << 3;
        /// 需要 stx_gid
        const STATX_GID = 1 << 4;
        /// 需要 stx_atime
        const STATX_ATIME = 1 << 5;
        /// 需要 stx_mtime
        const STATX_MTIME = 1 << 6;
        /// 需要 stx_ctime
        const STATX_CTIME = 1 << 7;
        /// 需要 stx_ino
        const STATX_INO = 1 << 8;
        /// 需要 stx_size
        const STATX_SIZE = 1 << 9;
        /// 需要 stx_blocks
        const STATX_BLOCKS = 1 << 10;
        /// [上述全部]
        const STATX_BASIC_STATS = Self::STATX_TYPE.bits
            | Self::STATX_MODE.bits
            | Self::STATX_NLINK.bits
            | Self::STATX_UID.bits
            | Self::STATX_GID.bits
            | Self::STATX_ATIME.bits
            | Self::STATX_MTIME.bits
            | Self::STATX_CTIME.bits
            | Self::STATX_INO.bits
            | Self::STATX_SIZE.bits
            | Self::STATX_BLOCKS.bits;
        /// 需要 stx_btime
        const STATX_BTIME = 1 << 11;
        /// 等同于 STATX_BASIC_STATS | STATX_BTIME。
        /// 已废弃，不应再使用。
        #[deprecated]
        const STATX_ALL = Self::STATX_BASIC_STATS.bits | Self::STATX_BTIME.bits;
        /// 需要 stx_mnt_id（自 Linux 5.8 起）
        const STATX_MNT_ID = 1 << 12;
        /// 需要 stx_dio_mem_align 与 stx_dio_offset_align。
        /// （自 Linux 6.1 起；各文件系统支持程度不一）
        const STATX_DIOALIGN = 1 << 13;
        /// 需要 stx_subvol
        /// （自 Linux 6.10 起；各文件系统支持程度不一）
        const STATX_SUBVOL = 1 << 14;
        /// 需要 stx_atomic_write_unit_min、
        /// stx_atomic_write_unit_max
        /// 以及 stx_atomic_write_segments_max。
        /// （自 Linux 6.11 起；各文件系统支持程度不一）
        const STATX_WRITE_ATOMIC = 1 << 15;
        /// 需要 stx_dio_read_offset_align。
        /// （自 Linux 6.14 起；各文件系统支持程度不一）
        const STATX_DIO_READ_ALIGN = 1 << 16;
    // ★[借鉴·Chronix] 下 21 行沿用自 Chronix:os/src/fs/mod.rs
    }
}

#[derive(Default, Debug, Clone, Copy)]
#[repr(C)]
#[allow(missing_docs)]
pub struct StatFs {
    pub f_type: i64,
    pub f_bsize: i64,
    pub f_blocks: u64,
    pub f_bfree: u64,
    pub f_bavail: u64,
    pub f_files: u64,
    pub f_ffree: u64,
    pub f_fsid: [i32; 2],
    pub f_namelen: isize,
    pub f_frsize: isize,
    pub f_flags: isize,
    pub f_spare: [isize; 4],
}

/// Live statfs data for non-disk filesystems.  These values describe the
/// actual backing resource instead of the historical fixed-size placeholder.
pub fn virtual_statfs(name: &str) -> StatFs {
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const PROC_SUPER_MAGIC: i64 = 0x0000_9fa0;
    const DEVFS_SUPER_MAGIC: i64 = 0x0000_1373;
    const PIPEFS_MAGIC: i64 = 0x5049_5045;
    const ANON_INODE_FS_MAGIC: i64 = 0x0904_1934;
    let (magic, memory_backed) = match name {
        "tmpfs" => (TMPFS_MAGIC, true),
        "proc" | "procfs" => (PROC_SUPER_MAGIC, false),
        "devfs" => (DEVFS_SUPER_MAGIC, false),
        "pipefs" => (PIPEFS_MAGIC, false),
        _ => (ANON_INODE_FS_MAGIC, false),
    };
    let (blocks, free) = if memory_backed {
        (
            crate::mm::allocator::total_frames() as u64,
            (crate::mm::allocator::remaining_frames() + crate::mm::allocator::percpu_cache_total())
                as u64,
        )
    } else {
        (0, 0)
    };
    StatFs {
        f_type: magic,
        f_bsize: virtio_drivers::PAGE_SIZE as i64,
        f_blocks: blocks,
        f_bfree: free,
        f_bavail: free,
        f_files: 0,
        f_ffree: 0,
        f_fsid: [0; 2],
        f_namelen: 255,
        f_frsize: virtio_drivers::PAGE_SIZE as isize,
        f_flags: 0,
        f_spare: [0; 4],
    }
}

pub const BLKGETSIZE: usize = 0x1260;
pub const BLKFLSBUF: usize = 0x1261;
pub const BLKSSZGET: usize = 0x1268;
pub const BLKGETSIZE64: usize = 0x80081272;

bitflags! {
    pub struct FanotifyFlags: u32 {
        // 通知类别
        const FAN_CLASS_PRE_CONTENT = 0x00000008;
        const FAN_CLASS_CONTENT = 0x00000004;
        const FAN_CLASS_NOTIF = 0x00000000; // 缺省值

        // 附加标志
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/mod.rs
        const FAN_CLOEXEC = 0x00000001;
        const FAN_NONBLOCK = 0x00000002;
        const FAN_UNLIMITED_QUEUE = 0x00000010;
        const FAN_UNLIMITED_MARKS = 0x00000020;
        const FAN_REPORT_TID = 0x00000100;
        const FAN_ENABLE_AUDIT = 0x00000040;
        const FAN_REPORT_FID = 0x00000200;
        const FAN_REPORT_DIR_FID = 0x00000400;
        const FAN_REPORT_NAME = 0x00000800;
        const FAN_REPORT_TARGET_FID = 0x00001000;
        // ★ 本项目 P0-3-4 修复：把 `FAN_REPORT_PIDFD` 的位值校正到与 Linux uapi 一致。
        //   缘由：官方 LTP 的 `fanotify.h` 按 uapi 采用 `0x80`，而旧代码却误填为 `0x00002000`。
        //   后果：在探测 PIDFD 相关的 fanotify flag 时，那个错误位会被 `from_bits_truncate()`
        //   视作未知位丢弃，使得 fanotify flag 的支持性探测出现偏差。
        //   修法：将该常量改正为 `0x80`，并辅以下文严格的 flags 校验，
        //   从而让 glibc 一侧的 fanotify 探测路径与 musl 一侧保持统一、不再各走各的。
        const FAN_REPORT_PIDFD = 0x00000080;
    }
}

impl FanotifyFlags {
    /// 提取标志中的通知类别部分
    /// 若同时指定了多个类别则应返回错误
    pub fn fan_class(&self) -> Result<FanotifyFlags, SysError> {
        let both = Self::FAN_CLASS_CONTENT | Self::FAN_CLASS_PRE_CONTENT;
        // 两个互斥类别同时出现即非法。
        match self.contains(both) {
            true => Err(SysError::EINVAL),
            false => Ok(self.intersection(both)),
        }
    }

    /// 校验标志组合是否合法
    pub fn validate(&self) -> Result<(), SysError> {
        // 通知类别必须恰为三种受支持取值之一，否则非法。
        let class = self.fan_class()?;
        let class_known = [
            Self::FAN_CLASS_PRE_CONTENT,
            Self::FAN_CLASS_CONTENT,
            Self::FAN_CLASS_NOTIF,
        ]
        .iter()
        .any(|known| *known == class);
        if !class_known {
            return Err(SysError::EINVAL);
        }

        // 余下各项约束均「命中即非法」，逐条以谓词描述后统一短路求值：
        //   1. FAN_REPORT_FID 不得与任一内容类别共存；
        //   2. FAN_REPORT_NAME 必须搭配 FAN_REPORT_DIR_FID；
        //   3. FAN_REPORT_TARGET_FID 需同时具备 FID、DIR_FID 与 NAME 三者；
        //   4. FAN_REPORT_PIDFD 与 FAN_REPORT_TID 互斥。
        let illegal_rules: [&dyn Fn(&Self) -> bool; 4] = [
            &|f| {
                f.intersects(
                    Self::FAN_REPORT_FID
                        | Self::FAN_REPORT_DIR_FID
                        | Self::FAN_REPORT_NAME
                        | Self::FAN_REPORT_TARGET_FID,
                ) && f.intersects(Self::FAN_CLASS_CONTENT | Self::FAN_CLASS_PRE_CONTENT)
            },
            &|f| f.contains(Self::FAN_REPORT_NAME) && !f.contains(Self::FAN_REPORT_DIR_FID),
            &|f| {
                f.contains(Self::FAN_REPORT_TARGET_FID)
                    && !f.contains(
                        Self::FAN_REPORT_FID | Self::FAN_REPORT_DIR_FID | Self::FAN_REPORT_NAME,
                    )
            },
            &|f| f.contains(Self::FAN_REPORT_PIDFD | Self::FAN_REPORT_TID),
        ];
        match illegal_rules.iter().any(|rule| rule(self)) {
            true => Err(SysError::EINVAL),
            false => Ok(()),
        }
    }
}

bitflags! {
    // fanotify mark 标志
    pub struct FanotifyMarkFlags: u32 {
        // 主操作标志（彼此互斥）
        const FAN_MARK_ADD = 0x00000001;
        const FAN_MARK_REMOVE = 0x00000002;
        const FAN_MARK_FLUSH = 0x00000080;

        // 附加标志
        const FAN_MARK_DONT_FOLLOW = 0x00000004;
        const FAN_MARK_ONLYDIR = 0x00000008;
        const FAN_MARK_MOUNT = 0x00000010;
        const FAN_MARK_FILESYSTEM = 0x00000100;
        const FAN_MARK_IGNORED_MASK = 0x00000020;
        const FAN_MARK_IGNORE = 0x00000400;
        const FAN_MARK_IGNORED_SURV_MODIFY = 0x00000040;
        const FAN_MARK_EVICTABLE = 0x00000200;
    }
}

impl FanotifyMarkFlags {
    pub fn is_valid(&self) -> Result<(), SysError> {
        // 主操作标志（ADD/REMOVE/FLUSH）须有且仅有一个被置位
        let primary_op =
            self.intersection(Self::FAN_MARK_ADD | Self::FAN_MARK_REMOVE | Self::FAN_MARK_FLUSH);
        match primary_op.bits().count_ones() {
            1 => Ok(()),
            _ => Err(SysError::EINVAL),
        }
    }
}
