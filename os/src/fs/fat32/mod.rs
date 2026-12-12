//! native FAT32 驱动 —— 纯 Rust，替代外部 fatfs crate。
//!
//! 镜像 ext4_native 的设计:VFS 壳(fstype/superblock/dentry/file)+ native 核心
//! (bpb/fat/dir/inode)。复用 ext4_native 的 16 路分桶 BlockCache。并发模型:per-inode
//! SpinSmpLock(读可并行)+ 一把全局 FatAllocator 锁(FAT 表是 FAT 格式固有的写序列化点)。

mod dentry;
mod file;
mod fstype;
mod superblock;

/// native FAT32 核心模块（纯 Rust）。
pub mod native;

pub use dentry::FatDentry;
pub use file::FatFile;
pub use fstype::FatFSType;
pub use superblock::FatSuperBlock;

/// native FAT32 自检：在已挂载的根 FAT 上跑 ls/读旧文件/建写读回/mkdir/多簇大文件。
/// 保留的手动验证 hook（输出 [FAT-TEST] 行），默认不调用。
#[allow(dead_code)]
pub fn fat_selftest() {
    use crate::fs::vfs::inode::InodeMode;
    use crate::fs::vfs::DCACHE;
    use alloc::vec;

    // 用 hal::println!（直写 UART，与 [CINPHAL] 同路）—— logger 此时可能尚未就绪。
    hal::println!("[FAT-TEST] ===== native fat32 self-test start =====");
    let Some(root_dentry) = DCACHE.rlock().get("/").map(|d| d.clone()) else {
        hal::println!("[FAT-TEST] no root dentry");
        return;
    };
    let root = root_dentry.inode().unwrap();

    hal::println!("[FAT-TEST] root ls: {:?}", root.ls());

    // 读盘上预置的 HELLO.TXT（验证读 + LFN/短名解析）
    if let Some(f) = root
        .lookup("HELLO.TXT")
        .or_else(|| root.lookup("hello.txt"))
    {
        let mut buf = [0u8; 96];
        let n = f.read_at(0, &mut buf).unwrap_or(0);
        hal::println!(
            "[FAT-TEST] read HELLO.TXT {} bytes: {:?}",
            n,
            core::str::from_utf8(&buf[..n]).unwrap_or("<non-utf8>")
        );
    } else {
        hal::println!("[FAT-TEST] HELLO.TXT not present (fresh image)");
    }

    // 建文件 + 缓存写 + flush + 经 read_at（跟簇链/块缓存，绕过页缓存）读回
    match root.create("NTEST.TXT", InodeMode::FILE) {
        Ok(inode) => {
            let data = b"native-fat-write-OK-42";
            let w = inode.clone().cache_write_at(0, data).unwrap_or(0);
            inode.clean_cached(); // 脏页落盘
            let mut rb = [0u8; 64];
            let r = inode.read_at(0, &mut rb).unwrap_or(0);
            hal::println!(
                "[FAT-TEST] NTEST.TXT wrote={} read_back={} : {:?}",
                w,
                r,
                core::str::from_utf8(&rb[..r]).unwrap_or("?")
            );
        }
        Err(e) => hal::println!(
            "[FAT-TEST] create NTEST.TXT failed (may already exist): {:?}",
            e
        ),
    }

    // mkdir
    match root.create("NDIR", InodeMode::DIR) {
        Ok(_) => hal::println!("[FAT-TEST] mkdir NDIR ok"),
        Err(e) => hal::println!("[FAT-TEST] mkdir NDIR failed (may exist): {:?}", e),
    }

    // 多簇大文件（> 1 簇 4096）：写 9000 字节，read_at 跟链读回校验
    if let Ok(big) = root.create("BIG.BIN", InodeMode::FILE) {
        let bigdata = vec![0xABu8; 9000];
        let bw = big.clone().cache_write_at(0, &bigdata).unwrap_or(0);
        big.clean_cached();
        let mut bigrb = vec![0u8; 9000];
        let br = big.read_at(0, &mut bigrb).unwrap_or(0);
        let n = br.min(bigdata.len());
        let matched = bigrb[..n] == bigdata[..n];
        hal::println!(
            "[FAT-TEST] BIG.BIN wrote={} read_back={} multi-cluster-match={}",
            bw,
            br,
            matched
        );
    }

    hal::println!("[FAT-TEST] root ls after: {:?}", root.ls());
    hal::println!("[FAT-TEST] ===== native fat32 self-test done =====");
}
