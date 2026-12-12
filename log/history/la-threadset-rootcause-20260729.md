# LA Phase1 ThreadSet 生命周期问题：根因与验证

## 结论

`formal-v1` 的失败不是插件、暖盘或 LA 页表探针造成的，而是进程组退出与父进程回收之间的真实竞态。原实现过早把 `alive == 0` 当作“全部线程已经完成退出清理”，父进程因此可能清空 `ThreadSet`；较早进入退出流程、但仍在执行 VM 清理的线程随后再删除自己，触发：

```text
[ERROR] [kernel] Panicked at os/src/task/task.rs:569
[ThreadSet::remove_already_not_alive] missing tid 850
```

精确符号栈为：

```text
ThreadSet::remove_already_not_alive
TaskBlock::do_group_exit / TaskBlock::do_exit
term_sig_handler
TaskBlock::check_and_handle
run_tasks
async executor
```

冻结 ELF 的反汇编确认 `exit_started` CAS 已经存在，因此不是同一个 `TaskBlock` 重复进入 `do_exit`。

## 竞态过程

1. 线程 A 开始退出，旧实现立即递减 `alive`，随后进入仍可能耗时的 VM/mm 清理。
2. 线程 B 使 `alive` 变为 0，并把进程发布为可回收状态。
3. 父进程执行 wait/reap，调用 `ThreadSet::clear()` 清空线程成员。
4. 线程 A 完成 VM 清理后尝试删除自身，但其 tid 已被父进程清空，内核按关键不变量主动 Panic。

因此，旧语义中的 `alive == 0` 只表示“所有线程都开始退出”，并不表示“所有线程都完成退出”。

## 修复

修复位于 `os/src/task/task.rs`，核心是把退出过程拆成两个明确条件：

- `exit_cleanup_inflight`：已经开始但尚未完成清理的线程数。
- `process_cleanup_done`：唯一的进程级清理所有者是否完成进程资源清理。

进程只有在以下条件同时满足时才能进入 `Ready` 并通知父进程：

```text
alive == 0
exit_cleanup_inflight == 0
process_cleanup_done == true
```

同时完成了相邻竞态闭合：

- 非 leader 线程的自删除移动到 VM 清理和 Zombie 发布之后的最终组锁事务。
- `ThreadSet::clear()` 明确断言所有退出清理均已完成。
- `exit_group` 关闭 `CLONE_THREAD` 准入，并在同一组锁语义下检查。
- 组退出先在锁内快照目标任务，再在锁外设置 `pending_exit`、发送信号和唤醒，避免递归锁。
- 已登记但尚未调度的 clone 子线程会在第一次生命周期门检查时退出，不进入用户态。
- 最终清理者与进程级清理所有者允许不是同一线程，但只允许一次发布 `Ready` 和一次 `SIGCHLD`。

## 构建证据

- 完整清理后构建，而非增量复用。
- 架构：LoongArch64。
- 特性：`smp work_steal lazytlb net autotest quiet rmetadiag`。
- 构建耗时：25.80 秒。
- 冻结内核 SHA-256：
  `fbefafdb6eb44b590b4c75cc3cf23afe67280cacf95a4c49e1ee1bcd0b3c4320`
- `git diff --check -- os/src/task/task.rs`：通过。

## 单轮正式验证

验证标识：`formal-v2`。

- 先完成 `static-v10` 静态预检：`preflight-pass`、`qemu_started=0`。
- 正式轮只启动一次 QEMU。
- `RYOS_PLUGIN_PHASE1_BEGIN` 至成功闭合：221 秒。
- `RYOS_PLUGIN_PHASE1_END`：1 次。
- 成功完成标记：1 次，`failures=0 sha_rc=0 marker_rc=0`。
- Panic：0。
- 插件错误：0。
- map / touch_begin / touch_end / unmap：各 320。
- worker_done：8。
- rustc_begin / rustc_end：32 / 32。
- rustc_active / active / touching：0 / 0 / 0。
- memory accesses / pages：43,072 / 43,072。
- no_hwaddr：0。
- overlap_pages：43,000。
- post_phase：0。
- syscall / ESTAT / restore 标记：1,354 / 1,354 / 1,354。
- 总指令：32,248,386,872。
- 内核指令：27,179,256,953（84.3%）。
- 离线闭包：43,072 条插件页记录与 43,072 条内核 `pte-post` 事件逐条匹配，结果 `pass`。

最终结果见 `mmap-formal-v2-result.meta`，原始日志见
`mmap-formal-v2-qemu.log`，闭包结果见 `mmap-formal-v2-closure.meta`。

## 本轮发现的脚本缺陷

旧监控循环每五秒把最近 10,000 行 Docker 日志装入 Bash 变量，再通过 Bash 3.2 全局替换移除 `CR`。插件在结尾输出完整 PTE 证据后，变量约 1.24 MiB，旧 Bash 的替换出现近似平方级开销；工作负载已经成功结束，收尾脚本却单核占满数分钟。

为避免等待无意义的 Shell 运算，本轮在完整输出已经落盘后终止了收尾 Bash，未重新启动 QEMU；随后流式保存同一容器日志、正常停止 QEMU，并用原分析器完成闭包核验。容器退出码为 0。

脚本现已改为：

- 保留最近 10,000 行作为实时状态窗口，避免高输出阶段漏掉稍早的故障或开始标记；
- 使用 `tr` 流式去除 `CR`；
- `grep` 直接读取监控文件，不再把批量插件输出存入 Shell 变量；
- 完整日志仍在结束时独立保存，不损失任何诊断证据。

修正后的脚本已通过 `bash -n` 语法检查。该脚本变更不反向改变本轮冻结输入；`formal-v2` 的内核、插件和原运行脚本 SHA 均记录在结果文件中。
