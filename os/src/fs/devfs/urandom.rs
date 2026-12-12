//! `/dev/urandom`：读出伪随机字节、写入被忽略的字符设备

use crate::{
    config::BLOCK_SIZE,
    fs::{
        vfs::{inode::InodeMode, Dentry, DentryInner, File, FileShared, Inode, InodeInner},
        Kstat, OpenFlags, StatxTimestamp, SuperBlock, Xstat, XstatMask,
    },
    sync::mutex::SpinNoIrqLock,
    syscall::SysError,
};
use alloc::boxed::Box;
use alloc::sync::Arc;
use async_trait::async_trait;

/// 由一个 `(秒, 纳秒)` 时间戳铸出 statx 用的 `StatxTimestamp`。
/// `getxattr` 里三处 atime/ctime/mtime 与一处全零 btime 共用同一构造形状，集中到此处后免去重复字面量。
/// 入参取 `usize`（与 `TimeSpec` 字段同型），内部按目标字段宽度收窄，等价于原先逐字段的 `as _`。
#[inline]
fn statx_ts(sec: usize, nsec: usize) -> StatxTimestamp {
    StatxTimestamp {
        tv_sec: sec as _,
        tv_nsec: nsec as _,
        _reserved: 0,
    }
}

/// Salsa20-keystream CSPRNG (DRBG)。所有构建统一使用，避免默认配置把固定 seed=42
/// 的可预测 LCG 暴露给 `/dev/urandom`、`getrandom` 与 ELF `AT_RANDOM`。
pub struct CsRng {
    key: [u8; 32],
    nonce: [u8; 8],
    ctr: u64,
    reseed_left: u32,
}

impl CsRng {
    /// reseed cadence: 每 N 次读折叠新熵回 key(~256 读 / ~1 MiB),廉价前向保密。
    const RESEED_PERIOD: u32 = 256;

    /// const 可构造占位符;真实熵在 boot 时经 seed_rng_at_boot 折入,以及每次 fill_buf(per-read rdtime mix)。
    pub const fn new() -> Self {
        Self {
            // 固定占位符;由 boot/per-read 熵折叠替换
            key: [
                0x53, 0x61, 0x6c, 0x73, 0x61, 0x32, 0x30, 0x43, 0x73, 0x52, 0x6e, 0x67, 0x44, 0x52,
                0x42, 0x47, 0x43, 0x68, 0x72, 0x6f, 0x6e, 0x69, 0x78, 0x45, 0x6e, 0x74, 0x72, 0x6f,
                0x70, 0x79, 0x21, 0x21,
            ],
            nonce: [0x6e, 0x65, 0x74, 0x5f, 0x6f, 0x75, 0x74, 0x21],
            ctr: 0,
            reseed_left: Self::RESEED_PERIOD,
        }
    }

    /// 把任意熵材料折入 key/nonce。混合(XOR + rotate)绝不丢弃现有状态,故重复调用只增熵。
    pub fn seed(&mut self, material: &[u8]) {
        for (i, &b) in material.iter().enumerate() {
            self.key[i % 32] ^= b;
            self.nonce[i % 8] = self.nonce[i % 8].rotate_left(1) ^ b;
        }
        let mut c = self.ctr;
        for chunk in material.chunks(8) {
            let mut w = [0u8; 8];
            w[..chunk.len()].copy_from_slice(chunk);
            c ^= u64::from_le_bytes(w);
        }
        self.ctr = c;
    }

    /// 发出 buf.len() 字节 keystream。与 LCG 的 fill_buf 同名,使两个 cfg 臂调用站点逐字节一致。
    pub fn fill_buf(&mut self, buf: &mut [u8]) {
        use hal::timer::{Timer, TimerHal};
        use salsa20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
        use salsa20::Salsa20;

        // (1) per-read rdtime mix 入 nonce + counter(每次读都有非确定性)
        let t = Timer::read() as u64;
        let tb = t.to_le_bytes();
        for i in 0..8 {
            self.nonce[i] ^= tb[i];
        }
        self.ctr = self.ctr.wrapping_add(t | 1);

        // (2) 把 Salsa20 当 keystream 生成器,seek 到运行计数器
        let mut cipher = Salsa20::new(&self.key.into(), &self.nonce.into());
        cipher.seek(self.ctr);
        for b in buf.iter_mut() {
            *b = 0;
        }
        cipher.apply_keystream(buf);

        // (3) 把计数器推过已发出的字节数
        self.ctr = self.ctr.wrapping_add(buf.len() as u64);

        // (4) 周期性 reseed:把新鲜 rdtime + counter 折回 key
        if self.reseed_left <= 1 {
            let r = (Timer::read() as u64).wrapping_add(self.ctr);
            let rb = r.to_le_bytes();
            for i in 0..8 {
                self.key[i] ^= rb[i];
                self.key[24 + i] = self.key[24 + i].rotate_left(3) ^ rb[i];
            }
            self.reseed_left = Self::RESEED_PERIOD;
        } else {
            self.reseed_left -= 1;
        }
    }
}

pub static RNG: SpinNoIrqLock<CsRng> = SpinNoIrqLock::new(CsRng::new());

/// boot 时用 Timer::read() jitter + per-boot nonce 给 CSPRNG 播种一次。
///
/// 仅首个 hart 调用(共享 RNG)。读为低频且容忍延迟,故单一共享 SpinNoIrqLock<CsRng> 在
/// -smp 1/2/4 下行为一致。
pub fn seed_rng_at_boot() {
    use hal::timer::{Timer, TimerHal};

    let mut material = [0u8; 32];

    let t0 = Timer::read() as u64;
    let t1 = Timer::read() as u64;
    let t2 = Timer::read() as u64;
    let boot_nonce = t0 ^ t1.rotate_left(17) ^ t2.rotate_left(31);

    let stack_marker: u64 = 0;
    let stack_va = (&stack_marker as *const u64) as u64;

    material[0..8].copy_from_slice(&t0.to_le_bytes());
    material[8..16].copy_from_slice(&t1.to_le_bytes());
    material[16..24].copy_from_slice(&boot_nonce.to_le_bytes());
    material[24..32].copy_from_slice(&(t2 ^ stack_va).to_le_bytes());

    RNG.lock().seed(&material);
}

pub struct UrandomInodeObj {
    inner: InodeInner,
}

impl UrandomInodeObj {
    pub fn new(super_block: Arc<dyn SuperBlock>) -> Arc<Self> {
        Arc::new(Self {
            inner: InodeInner::new(Some(super_block), InodeMode::CHAR, BLOCK_SIZE),
        })
    }
}

impl Inode for UrandomInodeObj {
    fn inode_inner(&self) -> &InodeInner {
        &self.inner
    }

    fn read_at(&self, _offset: usize, dst: &mut [u8]) -> Result<usize, i32> {
        // 用全局发生器把请求的整段缓冲填上伪随机字节
        let want = dst.len();
        RNG.lock().fill_buf(dst);
        Ok(want)
    }

    fn write_at(&self, _offset: usize, src: &[u8]) -> Result<usize, i32> {
        // 写 urandom 不影响熵池，直接确认收下全部字节
        Ok(src.len())
    }

    fn getattr(&self) -> crate::fs::Kstat {
        let nd = self.inode_inner();
        let blocks = (nd.size() / 512) as i64;
        // 三个时间戳一次性捕获成一个三元组：与逐字段散读相比，分支骨架更紧凑且不改读取次数/次序。
        let (at, mt, ct) = (nd.atime(), nd.mtime(), nd.ctime());
        let mut st = Kstat {
            st_dev: 0,
            st_ino: nd.ino as u64,
            st_mode: nd.mode().bits() as _,
            st_nlink: nd.nlink() as u32,
            st_size: nd.size() as _,
            st_blksize: 512,
            st_blocks: blocks as _,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            _pad0: 0,
            _pad1: 0,
            st_atime_sec: 0,
            st_atime_nsec: 0,
            st_mtime_sec: 0,
            st_mtime_nsec: 0,
            st_ctime_sec: 0,
            st_ctime_nsec: 0,
        };
        st.st_atime_sec = at.tv_sec as _;
        st.st_atime_nsec = at.tv_nsec as _;
        st.st_mtime_sec = mt.tv_sec as _;
        st.st_mtime_nsec = mt.tv_nsec as _;
        st.st_ctime_sec = ct.tv_sec as _;
        st.st_ctime_nsec = ct.tv_nsec as _;
        st
    }

    fn getxattr(&self, want: crate::fs::XstatMask) -> crate::fs::Xstat {
        // ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/fs/devfs/urandom.rs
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
        let (at, mt, ct) = (nd.atime(), nd.mtime(), nd.ctime());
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
            stx_atime: statx_ts(at.tv_sec, at.tv_nsec),
            stx_mtime: statx_ts(mt.tv_sec, mt.tv_nsec),
            stx_ctime: statx_ts(ct.tv_sec, ct.tv_nsec),
            stx_btime: statx_ts(0, 0),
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
