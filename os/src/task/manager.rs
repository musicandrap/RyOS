use alloc::{
    collections::btree_map::BTreeMap,
    sync::{Arc, Weak},
    task,
    vec::Vec,
};
use async_task::Task;
use spin::Lazy;

use crate::{
    processor::processor::current_processor,
    sync::mutex::{SpinNoIrqLock, SpinSmpRwLock},
    syscall::process,
};

use super::{
    task::TaskBlock,
    tid::{PGid, Pid, Tid},
    INITPROC, INITPROC_PID,
};
/// 全系统任务的统一登记表，负责所有任务的集中管理。
/// ★ 多核优化：内层由互斥锁换成读写自旋锁（SpinSmpRwLock）——查询类（get_task / 计数 /
///   遍历快照）走读锁可多核并行，只有 add/remove 走写锁独占。单核下 SpinSmpRwLock 退化为
///   SpinNoIrqRwLock，与原互斥语义等价、零回归；多核下放宽读并发，缓解高频任务表查询的串行。
pub struct TaskTable(SpinSmpRwLock<BTreeMap<Tid, Arc<TaskBlock>>>);
impl TaskTable {
    /// 构造一个空的 `TaskTable`
    pub fn new() -> Self {
        TaskTable(SpinSmpRwLock::new(BTreeMap::new()))
    }
    /// 把一个任务登记进管理器（写锁）
    pub fn add_task(&self, task: &Arc<TaskBlock>) {
        let replaced = self.0.wlock().insert(task.tid(), task.clone());
        assert!(
            replaced.is_none(),
            "[TaskTable::add_task] duplicate tid {}",
            task.tid(),
        );
    }
    /// 判断除 initproc 外是否还存在其他任务（读锁）
    pub fn has_task_except_initproc(&self) -> bool {
        let registry = self.0.rlock();
        return registry.len() > 1;
    }
    /// ★[sysinfo] 当前登记的任务总数（读锁,供 sys_sysinfo 的 procs 字段等只读统计用）
    pub fn task_count(&self) -> usize {
        self.0.rlock().len()
    }
    /// 从管理器中注销某个任务（写锁）
    pub fn remove_task(&self, tid: Tid) {
        assert!(tid != INITPROC_PID);
        // ★ [退出争用修复] 把摘下的 Arc 移出锁作用域后再析构。
        //   原写法 `self.0.wlock().remove(&tid);` 中,remove 返回的 Arc 是语句临时量,会在 `;` 处
        //   【先于写锁 guard】析构;若它是最后一个引用,`TaskBlock::drop` → `vm_space` 整体释放
        //   (大量用户帧 + 页表,很重) 就发生在【持有 TASK_MANAGER 全局写锁】期间。并发退出
        //   (iozone -t 收尾多进程同时被 reap)会全序列化在这把锁上 → 实测 10000 自旋争用崩溃、
        //   退出阶段假性"卡死"。改为:内层块取出 Arc 即释放写锁,再于锁外让 Arc 归零析构。
        let removed = {
            self.0
                .wlock()
                .remove(&tid)
                .unwrap_or_else(|| panic!("[TaskTable::remove_task] missing tid {}", tid))
        };
        drop(removed);
    }
    /// 依据 tid 查询对应任务（读锁）
    pub fn get_task(&self, tid: Tid) -> Option<Arc<TaskBlock>> {
        if let Some(found) = self.0.rlock().get(&tid) {
            Some(found.clone())
        } else {
            None
        }
    }
    /// 取出 init 任务
    pub fn get_init_proc(&self) -> Arc<TaskBlock> {
        self.get_task(INITPROC_PID).unwrap()
    }
    /// 将 BTreeMap 中的全部任务收集为向量（读锁快照）
    pub fn tasks_group(&self) -> Vec<Arc<TaskBlock>> {
        let registry = self.0.rlock();
        let mut snapshot = Vec::new();
        for entry in registry.values() {
            snapshot.push(entry.clone())
        }
        snapshot
    }
    /// 对每个任务依次执行给定的操作
    pub fn for_each_task<F: FnMut(&Arc<TaskBlock>)>(&self, mut callback: F) {
        self.tasks_group().iter().for_each(|item| callback(item));
    }

    /// [诊断] 读锁下直接遍历(不 snapshot 进 Vec、零堆分配)——供定时器中断里的死锁 dump 使用,
    /// 避免中断上下文碰堆分配器锁。回调内不得再取任务表锁。
    pub fn for_each_task_noalloc<F: FnMut(&Arc<TaskBlock>)>(&self, mut callback: F) {
        let registry = self.0.rlock();
        for (_, t) in registry.iter() {
            callback(t);
        }
    }
}
/// 将拥有相同进程组 id 的任务聚合在一起协同工作。
pub struct PgrpTable(SpinNoIrqLock<BTreeMap<PGid, Vec<Weak<TaskBlock>>>>);

impl PgrpTable {
    /// 构造一个空的 `PgrpTable`
    pub const fn new() -> Self {
        Self(SpinNoIrqLock::new(BTreeMap::new()))
    }
    /// 以组长任务为基础建立一个新进程组
    pub fn add_group(&self, group_leader: &Arc<TaskBlock>) {
        let leader_pgid = group_leader.tid();
        let old_pgid = group_leader.pgid();
        let mut groups = self.0.lock();
        if let Some(old_members) = groups.get_mut(&old_pgid) {
            old_members.retain(|member| {
                member
                    .upgrade()
                    .is_some_and(|strong| !Arc::ptr_eq(group_leader, &strong))
            });
        }
        groups.retain(|_, members| !members.is_empty());
        let members = groups.entry(leader_pgid).or_default();
        if !members.iter().any(|member| {
            member
                .upgrade()
                .is_some_and(|strong| Arc::ptr_eq(group_leader, &strong))
        }) {
            members.push(Arc::downgrade(group_leader));
        }
        group_leader.set_pgid(leader_pgid);
    }
    /// 把任务加入指定进程组
    ///
    /// 目标组的存在性检查、从旧组移除和加入新组必须在同一把表锁下完成。
    /// 否则并发的组退出可令先前的 `get_group()` 结果失效，并把用户可控的
    /// `setpgid()` 竞态升级成 `unwrap()` 内核崩溃。
    pub fn add_task_to_group(&self, pgid: PGid, task: &Arc<TaskBlock>) -> bool {
        let old_pgid = task.pgid();
        let mut groups = self.0.lock();
        if !groups.contains_key(&pgid) {
            return false;
        }
        if let Some(old_members) = groups.get_mut(&old_pgid) {
            old_members.retain(|member| {
                member
                    .upgrade()
                    .is_some_and(|strong| !Arc::ptr_eq(task, &strong))
            });
        }
        let members = groups
            .get_mut(&pgid)
            .expect("process group existence was checked under the same lock");
        if !members.iter().any(|member| {
            member
                .upgrade()
                .is_some_and(|strong| Arc::ptr_eq(task, &strong))
        }) {
            members.push(Arc::downgrade(task));
        }
        groups.retain(|_, members| !members.is_empty());
        task.set_pgid(pgid);
        true
    }

    /// Atomically snapshot a live parent's current process group and enroll a
    /// newly constructed child.  Fork must not cache pgid before allocating
    /// the child: a concurrent setpgid/exit can otherwise delete that group
    /// and turn an ordinary userspace race into a kernel assertion.
    pub fn inherit_task_group(&self, parent: &Arc<TaskBlock>, child: &Arc<TaskBlock>) -> bool {
        let mut groups = self.0.lock();
        let process = parent.get_leader();
        let pgid = process.pgid();
        let Some(members) = groups.get_mut(&pgid) else {
            return false;
        };
        if !members.iter().any(|member| {
            member
                .upgrade()
                .is_some_and(|strong| Arc::ptr_eq(&process, &strong))
        }) {
            return false;
        }
        members.push(Arc::downgrade(child));
        child.set_pgid(pgid);
        true
    }

    /// Move one process into a process group while checking the destination
    /// session under the same table lock that publishes the membership.
    pub fn move_task_to_group(&self, task: &Arc<TaskBlock>, pgid: PGid) -> bool {
        let old_pgid = task.pgid();
        let sid = task.sid();
        let mut groups = self.0.lock();
        if pgid != task.pid() {
            let Some(destination) = groups.get_mut(&pgid) else {
                return false;
            };
            destination.retain(|member| member.upgrade().is_some());
            if !destination
                .iter()
                .filter_map(Weak::upgrade)
                .any(|member| member.sid() == sid)
            {
                return false;
            }
        }
        if old_pgid == pgid {
            return true;
        }
        if let Some(old_members) = groups.get_mut(&old_pgid) {
            old_members.retain(|member| {
                member
                    .upgrade()
                    .is_some_and(|strong| !Arc::ptr_eq(task, &strong))
            });
        }
        groups.retain(|_, members| !members.is_empty());
        groups.entry(pgid).or_default().push(Arc::downgrade(task));
        task.set_pgid(pgid);
        true
    }

    /// Atomically detach a non-group-leader process and create its new
    /// session/process group.  This closes the get_group/remove/add race in
    /// setsid(2).
    pub fn create_session(&self, task: &Arc<TaskBlock>) -> bool {
        let pid = task.pid();
        let old_pgid = task.pgid();
        let mut groups = self.0.lock();
        if old_pgid == pid || groups.contains_key(&pid) {
            return false;
        }
        if let Some(old_members) = groups.get_mut(&old_pgid) {
            old_members.retain(|member| {
                member
                    .upgrade()
                    .is_some_and(|strong| !Arc::ptr_eq(task, &strong))
            });
        }
        groups.retain(|_, members| !members.is_empty());
        task.set_sid(pid);
        task.set_pgid(pid);
        groups.insert(pid, alloc::vec![Arc::downgrade(task)]);
        true
    }
    /// 依据 pgid 取出整个进程组
    pub fn get_group(&self, pgid: PGid) -> Option<Vec<Weak<TaskBlock>>> {
        self.0.lock().get(&pgid).cloned()
    }
    /// 把任务从其所在进程组里剔除
    /// ★[pgrp retain 反转] 谓词原写作 ptr_eq——保留的恰是被删任务、组内其余存活成员反被清空,
    ///   组信号 fan-out(kill 负 pid)与组调度随之丢目标;现保留"仍存活且非本任务"的成员,
    ///   顺带清掉已死弱引用。
    pub fn remove(&self, task: &Arc<TaskBlock>) {
        let pgid = task.pgid();
        let mut groups = self.0.lock();
        let empty = if let Some(members) = groups.get_mut(&pgid) {
            members.retain(|member| {
                member
                    .upgrade()
                    .map_or(false, |strong| !Arc::ptr_eq(task, &strong))
            });
            members.is_empty()
        } else {
            false
        };
        if empty {
            groups.remove(&pgid);
        }
    }
}
/// 进程组管理器的全局单例
pub static PROCESS_GROUP_MANAGER: PgrpTable = PgrpTable::new();
/// 任务管理器的全局单例
pub static TASK_MANAGER: Lazy<TaskTable> = Lazy::new(TaskTable::new);
