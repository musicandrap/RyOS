//! 设备文件系统（devfs）
//! 不同种类的设备各自有独立的 inode 实现，
//! 部分设备（tty/null/rtc/loop0）另有专属 dentry 以定制 open；其余节点（urandom/zero/cpu_dma_latency/shm）复用 tmpfs 的 TmpDentry（其中 /dev/shm 连 inode 也复用 TmpInode）。

use alloc::{collections::btree_map::BTreeMap, string::String, sync::Arc};
use log::info;
use null::{NullDentryNode, NullInodeObj};
use pty::PtmxDentry;
use rtc::{RtcDentryNode, RtcInodeObj};
use tty::{TtyDentryNode, TtyFileObj, TtyInodeObj, TTY};
use urandom::UrandomInodeObj;
use zero::ZeroInodeObj;

use crate::{
    fs::{
        devfs::{
            cpu_dma_latency::CpuDmaLatencyInode,
            loop_dev::{LoopDevDentry, LoopDevInode},
        },
        tmpfs::{dentry::TmpDentry, inode::TmpInode},
    },
    sync::mutex::SpinNoIrqLock,
};

use super::{
    vfs::{inode::InodeMode, Dentry, DentryInner, DentryState, Inode, InodeInner, DCACHE},
    OpenFlags, SuperBlock,
};

pub mod cpu_dma_latency;
pub mod fstype;
pub mod loop_dev;
pub mod null;
pub mod pty;
pub mod rtc;
pub mod superblock;
pub mod tty;
pub mod urandom;
pub mod zero;

/// 构建整个 /dev 目录树
pub fn init_devfs(root_dentry: Arc<dyn Dentry>) {
    let super_block = root_dentry
        .inode()
        .unwrap()
        .inode_inner()
        .super_block
        .clone();

    // 挂入 /dev/tty
    let tty_dir = TtyDentryNode::new("tty", Some(root_dentry.clone()));
    let tty_node = TtyInodeObj::new(super_block.clone().unwrap());
    tty_dir.set_inode(tty_node);
    root_dentry.add_child(tty_dir.clone());
    log::debug!("dcache insert: {}", tty_dir.path());
    DCACHE.wlock().insert(tty_dir.path(), tty_dir.clone());
    let tty_handle = TtyFileObj::new(tty_dir);
    TTY.call_once(|| tty_handle);

    // Unix98 PTY：/dev/ptmx 分配主端，动态从端发布在 /dev/pts/N。
    let pts_dir = TmpDentry::new("pts", Some(root_dentry.clone()));
    let pts_node = TmpInode::new(
        super_block.clone().unwrap(),
        crate::fs::fs::CNXFS::public_dir_mode(),
    );
    pts_dir.set_inode(pts_node);
    root_dentry.add_child(pts_dir.clone());
    DCACHE.wlock().insert(pts_dir.path(), pts_dir.clone());

    let ptmx_dir = PtmxDentry::new("ptmx", root_dentry.clone(), pts_dir);
    let ptmx_node = TtyInodeObj::new(super_block.clone().unwrap());
    ptmx_dir.set_inode(ptmx_node);
    root_dentry.add_child(ptmx_dir.clone());
    DCACHE.wlock().insert(ptmx_dir.path(), ptmx_dir);

    // 挂入 /dev/null
    let null_dir = NullDentryNode::new("null", Some(root_dentry.clone()));
    let null_node = NullInodeObj::new(super_block.clone().unwrap());
    null_dir.set_inode(null_node);
    root_dentry.add_child(null_dir.clone());
    log::debug!("dcache insert: {}", null_dir.path());
    DCACHE.wlock().insert(null_dir.path(), null_dir.clone());

    // 挂入 /dev/rtc
    let rtc_dir = RtcDentryNode::new("rtc", Some(root_dentry.clone()));
    let rtc_node = RtcInodeObj::new(super_block.clone().unwrap());
    rtc_dir.set_inode(rtc_node);
    root_dentry.add_child(rtc_dir.clone());
    log::debug!("dcache insert: {}", rtc_dir.path());
    DCACHE.wlock().insert(rtc_dir.path(), rtc_dir.clone());

    // 挂入 /dev/urandom
    let urandom_dir = TmpDentry::new("urandom", Some(root_dentry.clone()));
    let urandom_node = UrandomInodeObj::new(super_block.clone().unwrap());
    urandom_dir.set_inode(urandom_node);
    root_dentry.add_child(urandom_dir.clone());
    log::debug!("dcache insert: {}", urandom_dir.path());
    DCACHE
        .wlock()
        .insert(urandom_dir.path(), urandom_dir.clone());

    // 挂入 /dev/random:非阻塞 CSPRNG,现代 Linux 语义下 /dev/random == /dev/urandom。复用 UrandomInodeObj。
    // ★[onsite·W22] 去 net_outbound 门控:纯 additive(只多一个设备节点,不改既有行为),让 ssh/gpg/openssl
    //   等开 /dev/random 的程序在【任意构建】下都能拿到熵源,而非仅出站构建。
    {
        let random_dir = TmpDentry::new("random", Some(root_dentry.clone()));
        let random_node = UrandomInodeObj::new(super_block.clone().unwrap());
        random_dir.set_inode(random_node);
        root_dentry.add_child(random_dir.clone());
        log::debug!("dcache insert: {}", random_dir.path());
        DCACHE.wlock().insert(random_dir.path(), random_dir.clone());
    }

    // 挂入 /dev/zero
    let zero_dir = TmpDentry::new("zero", Some(root_dentry.clone()));
    let zero_node = ZeroInodeObj::new(super_block.clone().unwrap());
    zero_dir.set_inode(zero_node);
    root_dentry.add_child(zero_dir.clone());
    log::debug!("dcache insert: {}", zero_dir.path());
    DCACHE.wlock().insert(zero_dir.path(), zero_dir.clone());

    // 挂入 /dev/cpu_dma_latency
    let cdl_dir = TmpDentry::new("cpu_dma_latency", Some(root_dentry.clone()));
    let cdl_node = CpuDmaLatencyInode::new(super_block.clone().unwrap());
    cdl_dir.set_inode(cdl_node);
    root_dentry.add_child(cdl_dir.clone());
    log::debug!("dcache insert: {}", cdl_dir.path());
    DCACHE.wlock().insert(cdl_dir.path(), cdl_dir.clone());

    // 挂入 /dev/loop0
    let loop_dir = LoopDevDentry::new("loop0", Some(root_dentry.clone()));
    let loop_node = LoopDevInode::new();
    loop_dir.set_inode(loop_node);
    root_dentry.add_child(loop_dir.clone());
    log::debug!("dcache insert: {}", loop_dir.path());
    DCACHE.wlock().insert(loop_dir.path(), loop_dir.clone());

    // 挂入 /dev/shm
    // LTP 测试集会往 `/dev/shm` 写入大量临时文件，因此这里必须给出标准的可读写、可遍历共享目录权限。
    // 沿用 Linux 惯用的 `01777` 含义：rwxrwxrwx 再加 sticky 位。
    let shm_dir = TmpDentry::new("shm", Some(root_dentry.clone()));
    let shm_node = TmpInode::new(
        super_block.clone().unwrap(),
        crate::fs::fs::CNXFS::sticky_public_dir_mode(),
    );
    shm_dir.set_inode(shm_node);
    root_dentry.add_child(shm_dir.clone());
    log::debug!("dcache insert: {}", shm_dir.path());
    DCACHE.wlock().insert(shm_dir.path(), shm_dir.clone());
}
