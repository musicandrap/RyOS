# LA 架构迁移与对抗审查证据总账

> 建立时间：2026-07-28  
> 基础提交：`0ccb8a197d06cf8b3432b41af882ff9e77f59593`  
> 当前状态：本地未提交候选；已完成静态审查、双架构空缓存构建、诊断特性构建与 LA 反汇编；尚未运行 QEMU，尚未取得 LA 性能 A/B。

## 1. 本轮边界

- 目标：批量复审并迁移 RV 已验证的优秀设计到 LA；同时由独立智能体实施、复审和对抗审查。
- 原则：已有通用实现不重复造轮子；架构语义不同的 RV 快路不盲目照搬；没有运行数据时允许结论为“暂不优化”。
- 测试限制：用户要求宿主睡眠前不跑长基线，因此本轮没有启动 QEMU、Docker 或 Phase1/Phase2 长跑。
- 正式流程：RV/LA 均改为 `CAGENTDIAG=0`、静默无探针、无 180 秒题一看门狗、完整运行题目一和题目二；平台总上限为 6250 秒。诊断模式只保留为调用方显式指定的专项入口。

## 2. 多智能体结论

### 2.1 已经共用或在 LA 上等价落地

- 共享调度器、工作窃取、空闲核 WFI 与唤醒门铃。
- 多 flight virtio 块层、页缓存、fault-around、堆弹夹、零分配 Waker 和信号等待快路。
- LA 固定 EENTRY、IOCSR 单 bit IPI、同步 TLB ACK、周期 timer clear-only 与频率缓存。
- LA PCI INTx 与轮询 fallback、CPU0 100Hz 尾完成兜底。
- LA 惰性 PGDL/ASID、每 CPU 版本化 ASID、回卷本地全刷、INVTLB op4/op5。

### 2.2 明确不能直接从 RV 迁移

- Sstc/stimecmp 是 RV 架构能力。
- RV 启动期唯一 16-bit ASID、退休表和 `sfence.vma` 精确语义不能套到 LA 的 per-CPU 10-bit ASID。
- RV 的 invalid→valid 不刷新结论不能套到 LA；LA 软件 refill 可能缓存无效翻译，新装叶仍需 INVTLB。
- RV THP 已由 A/B 证明负收益，且没有 LA 语义与性能依据。

### 2.3 仍需运行证据的 LA 专项

- PCI INTx 实际命中率与尾 kick 比例。
- 外部 IRQ 集中在 CPU0 是否形成真实瓶颈。
- fault-around 引发的 LA ASID/full flush 成本。
- lazy PGDL/ASID 的命中、复用、CSR 写与 unpark 次数。
- FP/LSX/LASX 首用、保存和恢复次数，以及静默 A/B 墙钟。

## 3. 本轮新落地

### 3.1 LA FP/LSX/LASX 按任务首次使用

- 启动 EUEN 的 FPE/SXE/ASXE 全关。
- 首次用户 FPD/SXD/ASXD 例外初始化完整 256-bit LASX 上下文，原指令原地重试。
- 从未使用扩展寄存器的任务不保存/恢复 32 个 LASX 寄存器。
- 已使用任务在切出、迁核、fork 和信号快照前保存，切入前恢复；完整覆盖 FCSR 与 FCC0..7。
- PLV0 的扩展禁用例外不伪装成用户首次使用，继续按内核错误暴露。
- 每核启动读取 `CPUCFG.2`，要求 FP、LSX、LASX 三项能力；不兼容 CPU 在初始化阶段明确 panic，而不是第一次 `xvld/xvst` 时随机非法指令。
- 当前候选选择“官方 LASX 目标优先”，尚不支持只有 FP 或 LSX 的合法 LA 硬件。

### 3.2 双架构信号 FP/SIMD 与备用栈生命周期

- RV64 信号帧保存/恢复 32 个 F 寄存器和 FCSR。
- LA64 使用 Linux 对齐和偏移，保存/恢复完整 LASX、FCC 与 FCSR；关键偏移与总尺寸均由编译期断言锁定。
- `uc_link` 串起嵌套信号帧；`rt_sigreturn` 先验证完整格式，再恢复寄存器、mask、altstack 与帧链。
- 嵌套 `SA_ONSTACK` 从当前备用栈 SP 继续向下生长；写入前验证整个 `siginfo + ucontext` 半开区间仍在备用栈内。
- altstack 从全局 tid 表迁入 TCB，消除任务退出和 tid 复用污染；fork/vfork 继承，线程式 `CLONE_VM` 禁用，exec 清空。
- 动态导出 `SS_ONSTACK`，支持 `SS_AUTODISARM`；正在普通 altstack 上重配返回 `EPERM`。
- 已知边界：LA 只接受本内核生成的完整 LASX 扩展记录；用户手工构造 Linux 合法的 FPU-only/LSX-only 记录会得到 `EINVAL`。RV 的 V 扩展仍不在现有内核支持范围。

### 3.3 common3 与正确性收口

- 固定十档 heap 分类由编译期断言绑定到 size-class 表。
- `WakerCell` 用 IRQ-safe 单槽直接保存 `Waker`，去掉每次注册的 Box 分配和同任务自唤醒；所有 wake 回调在槽锁外执行。
- `SignalIntrFut` 普通空 pending 走 O(1) 快路，只遍历实际置位信号，并补齐独立实时信号队列。
- 修复 `framediag` 已删除 epoch/limbo 后的坏引用和恒零页表统计；地址空间计数只在根页表分配成功后递增。
- 删除零调用的全局 `BLOCK_DEVICE`、块设备测试入口、`is_page_ready` 及关联导入。
- 清理代码和技术文档中关于旧 epoch/limbo、单 flight、LA 无块中断、RV 8G 和最大 8 核等过期描述。

## 4. 对抗审查发现并修复的问题

1. LA `ucontext_t` 最初候选的 mcontext 偏移比 Linux ABI 少 8 字节；已改为 16 字节对齐，锁定 `sc_pc=176`、`regs=184`、`flags=440`、扩展链 `448`。
2. 嵌套 `SA_ONSTACK` 最初会重复从备用栈顶压帧，覆盖外层现场；已改为从当前 SP 下压。
3. 只检查对象可写不足以保护备用栈边界；完整 LASX 帧可能越过最小备用栈但写进相邻映射。现已在写第一个字节前验证完整帧区间。
4. 原信号帧 `fpstate` 全零且 sigreturn 只恢复 GPR；现已完成 RV FP 与 LA LASX 生命周期。
5. `framediag::uvm_new()` 原先在根页表分配成功前递增，OOM 会制造永久假泄漏；现已后移。
6. CPU 不支持 LASX 时原实现会延迟到内核向量指令才失败；现已用 CPUCFG 初始化断言提前暴露。

## 5. 构建与静态证据

原始证据目录：

`/Users/chen/Desktop/工作空间/测试日志/la-rv-migration-batch-20260728-112950`

### 5.1 RV 正式静默构建

- 清理后确认 `target/kernel-rv/kernel-la/disk.img/testcase` 均不存在。
- 命令：`make kernel-rv-test SMP=8 CAGENTDIAG=0`
- 特性：`smp work_steal lazytlb net autotest quiet`
- 结果：成功，`real 25.93s`
- kernel SHA-256：`4a57358acd932f130831c920b084278b1b39700157e645f7341fa1fbf86d3dcc`
- ELF SHA-256：`5c6ea3283e062e439635ad0d2cf62e7aa378524a94e997b02663e4b277f598fc`

### 5.2 LA 正式静默构建

- RV 构建后再次彻底清理并确认无旧产物。
- 命令：`make kernel-la-test SMP=12 CAGENTDIAG=0`
- 特性：`smp work_steal lazytlb net autotest quiet`
- 结果：成功，`real 24.98s`
- kernel/ELF SHA-256：`561f50e29f0aafbcad1f043e98334e21395f8d266fe356dcc8162ec8d6291145`

### 5.3 特性与反汇编

- 彻底清理后执行 `make -f Makefile.sub kernel-bin ARCH=riscv64 SMP=8 FRAMEDIAG=1`，成功，`real 24.77s`。
- 正式 RV/LA 二进制均未发现 `CDIAG/CAGENTDIAG/DIAG/PX/HEARTBEAT/180s watchdog` 标记。
- LA `_start` 反汇编确认 `csrwr ..., 2` 写入 0，启动时扩展关闭。
- LA trap 初始化确认 `cpucfg` 读取 word 2 并检查掩码 `0xc1`。
- `mark_fx_save` 只在 EUEN 关闭时解码 ECODE 15..17；首次使用冷路包含完整 `xvld xr0..31`，切出/信号快照包含完整 `xvst xr0..31` 以及 FCSR/FCC。
- 构建完成后再次清理，工作树中不保留 `target`、kernel、disk 或 testcase 构建产物。
- `git diff --check` 通过。全仓 `cargo fmt --all -- --check` 仍会输出大量基础仓库既有格式差异，
  因此没有用自动格式化制造大面积无关改写；三次实际 release 构建均只剩 5 条既有全角空格警告。

关键原件：

- `rv-build.log`、`la-build.log`、`framediag-rv-build.log`
- `rv-sha256.txt`、`la-sha256.txt`
- `la-start-disasm.txt`、`la-trap-vector-disasm.txt`
- `quiet-audit.txt`、`final-clean-verified.txt`
- `source.patch`，SHA-256：
  `1db1de6781a167e1ea943398aa8692b2cc6897b0e007b1d2c59ee89dfdc614db`

## 6. 当前结论与下一步

- 本轮证明的是“代码、架构状态机、ABI、构建和反汇编闭合”，不是 LA 性能提升。
- LA 已没有另一批可以仅凭静态相似性继续复制的 RV 大机制；继续无数据改代码会增加回归风险。
- 下一轮应使用全新官方镜像和正式 QEMU 参数，先验证纯整数、FP/LSX/LASX 首用、迁核、fork/exec、嵌套信号；再以静默 A/B 与低扰动计数测量 lazy vector 的真实收益。
- LA 性能探针在 TLB 口径上仍需校准；在校准前不得依据现有 LA flush 计数做优化结论。
- 当前候选未获得 commit/push 授权，不得提交仓库。
