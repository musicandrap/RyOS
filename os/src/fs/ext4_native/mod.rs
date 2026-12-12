//! VFS ext4 driver — 纯 Rust native 实现（已彻底脱离 lwext4 C 库）
//!
//! ★ 重写文件系统 Phase F5: 移除 lwext4 依赖。
//!
//! 不可替代性（前因）:
//!   lwext4 是单核嵌入式 C 库，内部全局状态无任何线程安全，
//!   旧路径被迫用 EXT4_GLOBAL_LOCK(SpinRwLock) + EXT4_BITMAP_LOCK(SpinLock)
//!   双重全局自旋锁串行化所有元数据，持锁覆盖 journal commit + I/O（毫秒级），
//!   自旋锁 guard 不能跨 await，100ms 持锁触发 panic。
//!   本 native 用纯 Rust 重写，元数据操作分散到 per-block-group 锁
//!   （GroupBitmapLock）+ per-inode 锁，不同 group/inode 真正并行（无独立 per-directory 锁；目录更新由调用方所持 group 锁保护，create 恒锁 group 0）。
//!   且 lwext4 的 C 交叉编译依赖（riscv64-linux-musl-cc）也被彻底消除。

mod dentry;
mod file;
mod fstype;
mod superblock;

/// ★ native ext4 驱动模块（纯 Rust，per-inode/per-group 锁）
pub mod native;

pub use dentry::Ext4Dentry;
pub use file::Ext4File;
pub use fstype::Ext4FSType;
pub use superblock::Ext4SuperBlock;

use virtio_drivers::PAGE_SIZE;

use crate::fs::vfs::inode::InodeMode;

use super::vfs::DCACHE;

#[allow(unused)]
pub fn page_cache_test() {
    // 在根目录处创建一个新的 inode
    let root_dentry = DCACHE.rlock().get("/").unwrap().clone();
    let root = root_dentry.inode().unwrap();
    let inode = root
        .create("/page_cache_test.txt", InodeMode::FILE)
        .unwrap();

    // 以缓存模式向 inode 写入数据
    let write_buf = [0xAAu8; 4 * PAGE_SIZE];
    let write_size = inode
        .clone()
        .cache_write_at(0, &write_buf)
        .expect("cache write failed");

    // 读取数据
    let mut read_buf = [0u8; 4 * PAGE_SIZE];
    let read_size = inode
        .cache_read_at(0, &mut read_buf)
        .expect("cache read failed");
    assert!(read_size == write_size);
    assert_eq!(write_buf, read_buf, "data not match!");

    // 获取同一 inode 并再次读取，以确认数据已被写回
    let inode = root
        .create("/page_cache_test.txt", InodeMode::FILE)
        .unwrap();
    let mut read_buf_2 = [0u8; 4 * PAGE_SIZE];
    let read_size_2 = inode
        .clone()
        .cache_read_at(0, &mut read_buf_2)
        .expect("cache read failed at second time");
    assert!(read_size == read_size_2);
    assert_eq!(read_buf, read_buf_2, "data not match after flush");

    // 在文件系统中移除该 inode
    inode.unlink();

    log::info!("page cache test passed!");
}
