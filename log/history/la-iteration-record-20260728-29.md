# 2026-07-28 LA 夜间自迭代记录

## 用户要求

1. 本地裸性能偏差过大，以 QEMU 插件的动态指令和异常信息作为性能判断标准。
2. 长跑前仔细审查测试脚本、日志、探针和插件，避免运行很久后才发现观测或流程错误。
3. 完成 LA Phase1 暖盘，期间取得完整插件基线；备份保存暖盘及全部可复现证据。
4. 依据 Phase1 插件数据，只落地真实、主要、预期收益显著的优化，不做微小优化。
5. 用同样方法测量并优化 Phase2。
6. 分层回归后按仓库历史中文风格提交并推送；明早交付完整落地结果。

## 追加方法论

- 禁止把性能方向称为“不确定”。有主要占比数据、具备高收益潜力并能由短边界 A/B
  证明的，称为“锁定问题”；没有高收益数据且独立审查也不支持落地的，直接归为微小收益
  或负收益并停止。
- 插件/探针必须在长跑前细分不同入口、状态、异常来源和生命周期，并验证分类闭合；
  复杂观测链使用独立对抗审查，不能长跑结束后才补分类。
- 同一轮数据锁定的高收益方向批量落地、统一构建和 A/B；不为每个单项分别跑完整测试。
  批次中的纰漏通过预先细分的插件/探针定位。

## 固定执行顺序

1. 锁定源码、内核、ELF、插件、官方压缩镜像和脚本哈希。
2. 静态检查脚本与插件；短跑验证镜像注入、插件地址、异常分类闭合、优雅停止和退出输出。
3. 从只读官方压缩原件制作 Phase1 运行盘；插件全量运行至 `tg-xtask` 构建完成并 `sync`。
4. 保存主暖盘，不直接复用主盘运行；克隆后验证零宿主重编译直入 Phase2。
5. 解析 Phase1：用户异常分类、内核异常/定时器/IPI、系统调用、指令类别、特权指令、
   TLB/屏障、内存原语、内核热点基本块和逐核负载。
6. 只实现插件占比足以支撑显著收益、且语义可证明的 Phase1 优化；使用同边界插件 A/B。
7. 从主暖盘克隆 Phase2 测试盘，完成相同口径的完整插件基线与主要瓶颈优化。
8. 清理候选缓存后执行构建、题一、Phase1/Phase2 阶段和 quiet 审计。
9. 备份每项已由 A/B 证明有真实收益的源码，整理日志索引，然后提交并推送。

## 已完成的长跑前审查

- 内核与 ELF：
  `测试日志/la-phase1-baseline/artifacts-current-20260728-224302/`
- 官方 LA 压缩镜像 SHA-256：
  `cc175200c62f1c6a8b5084c02bf1de6d2b40431ce5c0138fddfe4c71714b23fd`
- 内核/ELF SHA-256：
  `a441a963469cef43f848de7652b820b8b2ecca88f9a2a1fb2f9e96abdd2c2327`
- 插件能够从精确 ELF 自动解析陷入入口、恢复入口、ESTAT 读取后地址和内存原语地址。
- 插件短跑的用户异常入口数与 ESTAT 分类数严格相等；内核嵌套 ESTAT 已独立扣除。
- 旧插件每个翻译块固定进入 C 回调并更新全部类别，最小构建 12 分钟仍未完成，已停止。
- 旧插件停止前取得 1,184,201,802 条指令：内核 877,474,769（74.1%），
  用户异常 26,781，内核异常 527,659；该数据只覆盖启动和最小构建前段。
- 新插件改用 QEMU per-vCPU inline scoreboard，保持精确计数；45 秒校准的动态指令吞吐
  约为旧实现的 7 倍，异常分类仍严格闭合，退出输出完整。
- BusyBox 不接受组合形式 `set -eu`，暖盘脚本已改为兼容的 `set -e`。
- 主暖盘成功标记必须由 guest 在 `cargo build -p tg-xtask` 完成、检查可执行文件并 `sync`
  后打印；host 只在看到该标记后优雅停止。
- 主暖盘随后必须克隆烟雾启动，真实执行 `tg-xtask --help` 成功后验证
  `PHASE2_TOOL_EXEC_OK`，且没有 Phase1 host rebuild。

## 已停止的观测链校准

- 目录：
  `测试日志/la-phase1-baseline/la-phase1-plugin-inline-20260728-2307/`
- 拓扑：Docker QEMU，LA，`-m 16G -smp 8`，无第二盘；符合本地 LA 性能例外。
- 内核为 quiet 构建；宿主侧只加载本地插件。
- 该趟在正式 Phase1 前停止，仅用于暴露观测开销和分类缺口；14G 半成品已删除，
  不得作为 Phase1 基线或暖盘。

## 长跑前独立对抗审查

独立只读审查锁定了以下会使整夜数据失效的问题，均要求在正式长跑前修复：

1. 原烟雾测试在真正执行 `tg-xtask` 前打印成功标记，可能假阳性。
2. LA 的 TLB refill 经 TLBRENTRY 独立进入，旧插件完全漏计。
3. 启动、minibuild 与 Phase1 未分段，启动清零会污染 Phase1 热点。
4. `classes=0` 仍反汇编全部用户 TB，造成无意义观测开销。
5. 插件源码与现成 `.so` 没有逐轮强绑定。
6. 用户陷阱成本按 vCPU 单槽配对，异步挂起/迁核会错配。
7. `try_read_user/try_write_user` 的专用异常入口不经过普通 TU/TK/TR。
8. 高层异常分类合并了 PME/PIS、PNR/PIL、PNX/PIF 和 HWI0..7。
9. 只看 top 100 单 TB 会漏掉分散在大型函数/async 状态机中的热点。
10. TB 入口一次性加静态长度是 instruction budget，不是严格 retired 指令。
11. 插件退出只等 90 秒，完整长跑可能来不及汇总。
12. 暖盘 direct binary smoke 与官方 Phase2 的 `cargo xtask` 口径不同。
13. 失败后的 14G 半成品仍叫 WARM，可能被误用并占满磁盘。

对应修复已经进入脚本/插件候选：

- smoke 先真实执行 `target/debug/tg-xtask --help` 且 rc=0，再输出
  `PHASE2_TOOL_EXEC_OK`。
- 插件独立统计 `_tlb_fill/_break`、`tlbfill/lddir/ldpte`。
- 注入静态 LA marker helper，通过无副作用 getpid syscall 的 magic 参数快照
  Phase1 begin/end；输出只以该窗口差分制定 Phase1 计划。
- 低开销模式对用户 TB 只做 inline budget add 后立即返回。
- runner 每轮在结果目录用固定 Docker/QEMU 10 headers 严格重建插件和 marker。
- 普通陷阱按 TrapContext 键配对；迁核/异步跨度单列，不伪造平均成本。
- user-rw 专用入口、提取 ECODE 点和独立 ertn 分别计数并闭合。
- 同时输出 raw ECODE[64]、IS bit[13] 和常见 IS mask。
- Phase1 窗口输出 top 5000 TB 与覆盖率，退出后按 ELF 函数范围聚合。
- 完整长跑明确使用 `tb_instruction_budget`；插件保留 `retired=1` 的短窗口精确
  retired 校准模式。
- 插件优雅退出等待提高到 900 秒。
- 工作盘先命名 BUILDING；只有 Phase1、插件 END、真实工具 smoke 全通过后才原子
  改名 WARM；失败自动记录哈希并删除半成品。
- 正式 Phase2 将恢复官方 `cargo xtask` 口径，direct binary 只用于暖盘 smoke。

## 2026-07-29 00:00 预检失败与锁定根因

- 结果目录：
  `测试日志/la-phase1-baseline/la-phase1-finalprobe-20260729-0000/`。
- 预检在 7 秒内抵达 Phase1 begin，内核无 panic，插件完整输出 END。
- 普通用户异常 `4108/4108`、普通内核异常 `6139/6139` 均严格闭合；
  marker 生命周期为 `1/1/1`。失败只来自 `tlb-refill total=0` 断言。
- 这不是合法的“没有 refill”：同一 Phase1 前缀已有 PIL/PIS/PIF/PME 缺页，
  建立页表后的用户页首次翻译必经 LA refill 路径。
- 锁定根因是地址别名：ELF 中 `_tlb_fill=0x90000000802bc000`，内核按
  `PA_WIDTH=48` 掩码后把 `0x802bc000` 写入 `TLBRENTRY`。QEMU 从低物理
  地址翻译该入口；旧探针只匹配高虚拟地址，而且低地址被 user fast-path 提前返回，
  因而同时漏掉 refill 次数、`tlbfill/lddir/ldpte` 和对应内核指令。
- 修复后插件显式记录 48 位 PA mask，同时匹配高虚拟/低物理别名；整个 refill
  向量页强制归入内核，绕过 user fast-path。runner 保存 VA、PA、PA_WIDTH 和
  PA mask，并在短预检中验证非零 refill 与精确地址别名。
- 所有预检、正式 Phase1 和暖盘 smoke 的裸 `test` 已改为带具体原因的
  `VALIDATION_FAILED`，后续失败不会再只留下无解释的退出码。
- 修复后的脚本通过 `bash -n`，guest 脚本通过 `sh -n`，插件在固定
  QEMU 10.0.2 headers 下以 `-O2 -Wall -Wextra -Werror` 重新编译通过。

## 决策门槛

- 优化必须同时有：明确代码机制、动态调用/指令或异常占比、相同工作边界。
- 微小占比不做；仅静态可疑不做；不能解释主要指令规模的改动不做。
- 内核不变量破坏使用明确 panic/assert 暴露；用户可控错误按接口返回。
- 性能候选不能牺牲进程、信号、内存一致性、文件系统或异常处理语义。

## 2026-07-29 00:07 正式启动旧探针失真现场

- 结果目录：
  `测试日志/la-phase1-baseline/la-phase1-physical-refill-20260729-0020/`。
- 同一内核、镜像和插件的 calibration 7 秒进入 Phase1 且所有分类闭合；紧接着的
  formal boot 停在 `[INIT]`，约 4 分钟不进入测试组，vCPU0 单核持续运行。
- 优雅停止后的插件证据：
  - 总 TB 指令预算 `39,482,593,204`，内核占近 100%；
  - vCPU0 独占 `39,400,098,857`；
  - 旧插件在 `__trap_from_kernel` 地址记录了 `1,154,547,047` 次回调事件，
    但到达 Rust ESTAT 分类点仅 `150,114` 次；这个地址事件计数不能解释为
    真实 trap 数；
  - 入口 TB `0x90000000802b71bc` 占 81.88%，其预算严格等于
    `1,154,547,047 × 28`，另两个 `__trap_common` 路由 TB 再占 17.55%。
- 结论：该轮只能证明旧地址探针被固定入口 TB 高频触发，不能单凭
  `1,154,547,047` 锁定真实异常规模或递归根因。旧 TB-budget 在序言中途
  fault 时会预加整个 28 指令 TB，因而只能给出序言嫌疑，不能指出哪条保存指令。
- 观测链已扩展为：`__trap_common` 8 步、`__trap_from_kernel` 55 步、
  `kernel_trap_handler` 9 步、`get_debug` 8 步、`get_trap_type` 9 步的
  per-vCPU instruction-attempted 阶梯；并在入口次数
  `1/256/65536/1048576/16777216` 稀疏采样 `sp/BADV/ra/fp/PRMD/ERA`。
- 高频 kernel-entry C callback 已移动到完整越过汇编序言、即将调用 Rust handler
  的 step 27；序言逐指令探针只执行无锁 per-vCPU inline add，避免旧入口回调再次
  制造十亿次宿主 callback。
- runner 新增 300 秒 boot-stage 上限。下一次重现可由阶梯首个断崖和
  `BADV == SP + store offset` 直接锁定具体 fault 指令/保存地址。

## 2026-07-29 01:00 阶梯探针预检

- 第一趟短预检发现退出汇总按容量 16 而不是实际 8 vCPU 读取 scoreboard；
  QEMU 在退出期明确断言，内核运行期无 panic，半成品盘已删除。四组阶梯汇总均改为
  只读取 `vcpu_seen`。
- 第二趟短预检得到用户 `2708/2708`、内核
  `entry/handler/classified=7410/7410/7410`，阶梯与稀疏现场全部有效。
  初版断言错误地要求 `get_trap_type step8 == kernel classified`；实际该公共函数还
  服务用户异常和 marker，正确闭合为 `10119 = 7410 + 2708 + 1`。口径已修正。
- 第三趟短预检完全通过：用户 `4234/4234`、内核
  `6266/6266/6266`、`get_trap_type=4234+6266+1=10501`；
  TLB refill `15005`，`tlbfill=15005`、`ldpte=2×14929`、
  `15005 ≤ lddir=44961 ≤ 3×15005`。
- 随后的 formal boot 数秒内正常进入 `RYOS_PLUGIN_PHASE1_BEGIN`，正在制作
  LA Phase1 暖盘；这轮没有出现旧地址计数异常，阶梯继续记录真实路径闭合关系。

## 内核陷入栈专项审查结论

- `1,154,547,047` 是旧插件在 TK 地址上的回调事件，不是正式
  `__trap_from_kernel` 入口数；它与 `150,114` 次 ESTAT 分类的差额只能暴露
  旧测量口径失真；该记录不能作为 Rust handler 前同步递归、IPI、定时器或
  `SpinSmp` 的正反证据。
- 独立静态审查确认 LA 汇编在 `sp -= 192` 前先向 `[sp-184, sp-8]` 连续保存寄存器。一旦当前
  SP 对应窗口不可写，保存指令自身产生 PLV0 异常，固定 `__trap_common` 再次路由
  到同一序言、使用同一坏 SP，于是无法抵达 ESTAT 读取和 Rust handler。
- LA 当前每 CPU 只有连续的 64 KiB DMW 启动/运行栈，无 CPU 间 guard；DMW
  绕过普通页表，不能在 `0x9000...` 区间伪造有效 guard。ELF 中同时存在约
  8.5 KiB 的长期/瞬时大栈帧，因此该设计既可能下溢破坏邻接数据，也无法在第一现场
  明确终止。
- 正确性根修批次为：LA/RV 共同采用每 CPU emergency trap stack；任何保存前
  检查正常栈边界；合法路径 reserve-first；非法路径只输出最小现场并立即终止；
  LA 在页表可用后迁移到非 DMW 的逐 CPU 虚拟栈并留 unmapped guard；RV 同步修复
  同构的 save-before-reserve 序言。仅扩大栈不能替代上述根修。
- 该批次先以短故障注入 A/B 验证：坏 SP 必须只记录一次并关机，合法高水位
  timer/IPI 必须返回，且短正常跑 `trapK == handler == classified`。这属于
  正确性根修；是否进入本轮性能提交还要服从 Phase1/Phase2 主数据与统一回归。

## 当前正式 Phase1

- 运行目录：
  `测试日志/la-phase1-baseline/la-phase1-prologue-ladder-20260729-0100/`。
- 预检所有异常、TLB refill 和逐指令阶梯关系闭合。
- 494 秒已推进到 `78/446`，8 vCPU 约 `801%`，无 panic；详细探针的入口、
  handler 与分类关系保持闭合。

## Phase1 前缀中的已量化热点（等待完整窗口复核）

- 7 秒精确窗口内核预算 `156,323,720`。函数级聚合再拆到具体重试块后：
  `with_mut_vm_space_tag(UserFault)` 写锁等待、uaccess 读锁等待、futex shard
  自旋与 `drain_tlb_mailbox` 合计约 `60.25M`，占内核预算 `38.54%`。
- 四类观察性锁 load 和 mailbox 空排空至少产生 `8,047,732` 次 `dbar`，
  占全部 `dbar` 的 `66.80%`、占内核预算 `5.15%`。LA 将
  `Atomic*::load(Acquire)` 编为 `ld + dbar`；真正获锁 CAS 已保持 Acquire，
  因而等待观察 load 改 Relaxed 不会削弱成功获锁的同步边。
- `drain_tlb_mailbox` 调用 `381,097` 次、函数预算 `12,199,082`，同期普通
  IPI 仅 `1,986`。至少 `99.48%` 调用没有对应 IPI；完整数据若维持同一数量级，
  与观察性 Relaxed load 一起批量落地“inline Relaxed 空闸门 + noinline 慢排空”。
- 该前缀约 `97.7%` 用户指令集中在 CPU0，其余 CPU 主要在内核等待；仅降低自旋税
  不能解除地址空间写锁串行。完整窗口确认后，先用一次短专项探针同时补齐：
  UserFault 的 anon/file/COW/valid-race 分类与 wait/hold 分布；uaccess 读锁命中/
  升级；futex 的 shard/key/owner/spin；mailbox 空/非空。随后批量落地锁定项。

## Phase2 长跑前门禁

- 新插件不使用 QEMU user-mode syscall callback，而是在 `__trap_from_user` 路径
  读取 LA syscall ABI。每条真实 `syscall` 指令先用 per-vCPU inline sequence
  计数；TU 只在 sequence 前进时解析 a7/a0-a2，避免缺页等异常携带残留
  `a7=write` 造成伪边界。
- 只接受 stdout、`write(64)`、不超过 512 字节的完整边界行；BEGIN、成功 END、
  失败 END 分列，记录 vCPU 与长度。长跑前专用用户程序会预置完整 write 参数但
  执行 `break` 而非 syscall，随后真实 echo；必须只命中真实边界一次。
- 活跃暖盘中的旧脚本执行 direct `tg-xtask`。主暖盘保持只读；正式 Phase2 只在
  clone 的现有文件数据块上把 21 字节工具名等长替换为
  `cargo xtask` 加填充空格，不修改 inode、位图或 journal，并用 after dump、
  字节计数及 `sh -n` 验证。
- 正式 Phase2 在结果行后继续等待 guest `sync` 和自然关机，容器退出码必须为 0；
  不允许在 GROUP END 处断电。
- 完整 Phase2 结束后克隆完成盘，将两处 target 清理和一处 axbuild 清理等长替换为
  shell no-op，再执行相同窗口作为增量控制。控制预算必须小于完整预算 `1%`；
  否则只保留证据，本轮不输出可用于优化的成功结论。

## 正式 Phase1 最新进度

- 运行 `1607` 秒推进到 `202/446`，8 vCPU 约 `782%`，内存 `5.02 GiB`，
  无 panic。

## 2026-07-29 01:09 基线源码封存

- 已在任何新一轮源码修改前封存当前完整 tracked 工作树：
  `/Users/chen/Desktop/工作空间/测试日志/源码备份/dev-rv-20260723-before-la-phase1-batch-20260729-0109.tar.gz`。
- SHA-256：
  `337757a103ceac13d9c23c698dc8c424b2cfb8c68508e9e0e83d47997e2f5c12`；
  压缩包约 `37 MiB`。
- 该归档对应当前静默 LA 内核/ELF
  `a441a963469cef43f848de7652b820b8b2ecca88f9a2a1fb2f9e96abdd2c2327`，
  是 Phase1 锁等待、屏障和 mailbox 批次短边界 A/B 的源码侧基准。

## 2026-07-29 01:12 方法论增补

- 性能方向只允许两类结论：
  1. 主要动态占比与高收益机制均有数据支撑，随后用足以证明机制的短边界 A/B
     锁定；
  2. 缺少数据、agent 对抗审查也不能证明高收益，则视为微小收益甚至负收益并停止。
  禁止以“不确定”作为后续方向。
- 插件与探针在长跑前必须按入口、状态、异常来源、等待/有效工作和生命周期一次性
  细分并验证闭合；设计仍有盲区时先进行 agent 对抗审查，禁止长跑后才补关键口径。
- 同一轮已由数据锁定的方向批量落地，再统一做一次同工作量插件/探针 A/B；
  不为每个单项重复长跑。批次中若有纰漏，由预先细分的指标在验证后定位。

## 正式 Phase1 继续推进

- `2474` 秒推进到 `264/446`，8 vCPU 约 `774%`，内存 `5.83 GiB`，
  无 panic、无停滞。

## 2026-07-29 01:18 锁与 TLB mailbox 对抗审查

- 锁等待中的纯观察 load 可以从 Acquire 改为 Relaxed：SpinMutex 仍由成功
  `compare_exchange(..., Acquire, Relaxed)` 权威取得所有权，RwSpinLock 仍由成功
  Acquire CAS 关闭读闸/取得读写所有权，Drop 仍为 Release。观察与 CAS 间发生换手
  会使 CAS 失败重试，不会读取未同步的锁内数据。
- “在 `drain_tlb_mailbox` 顶部对 generation/tlb 做两个 Relaxed load，全零就返回”
  不能全局落地。IPI handler 清硬件 pending 后若读到陈旧零值，producer 的新门铃可能
  已与旧 pending 合并，mailbox 将非空但不再有门铃，最终永久丢失 TLB ACK；把 hint
  改成 Acquire 也不能建立读取旧零时不存在的同步边。
- 已锁定的安全设计是：
  1. IPI handler 与一次性消费调用始终执行原来的双 `swap(0, Acquire)`；
  2. 只有 SpinSmp、TLB ACK wait、Page wait 的重复轮询路径允许零值 hint；
  3. 重复轮询每固定 N 次强制执行权威 drain，保证关中断场景的有界活性；
  4. 通过 `irq_force/poll_calls/fast_zero/slow_nonzero/periodic_force` 与最终
     generation coverage 闭合，短压测比较 N=8/32/128 后再选定。
- 因此原先“所有调用统一快闸门”的草案已被否决，不会写入内核；本轮对抗审查提前
  阻止了一次可能隐藏 TLB 同步请求的性能回归。

## 正式 Phase1 继续推进（二）

- `2970` 秒推进到 `315/446`，8 vCPU 约 `789%`，内存 `5.95 GiB`，
  无 panic、无停滞。

## 2026-07-29 01:31 一次性专项探针实现

- 已在 `perfdiag` feature 内一次性接入四组闭合探针，正式非 perfdiag 构建用
  `cfg` 或零大小来源参数剔除，不改变业务语义：
  1. UserFault：16 个互斥终态，1/16 写锁 wait/hold 采样，另计 trap
     handled-ok、handled-err、exit-after-cold；
  2. uaccess：Ensure/Range × Read/Write × 6 个互斥终态，1/256 分段采样
     read-lock wait、metadata hold、upgrade hold、write-lock wait/hold；
  3. futex：7 类操作 × 8 shards，区分 same-key、cross-key、maintenance、none，
     1/64 wait/hold，并闭合 remove/requeue/migration；
  4. TLB mailbox：IPI、SpinSmp、TLB ACK wait、Page wait 四个唯一来源，
     分 Empty/Generation/Payload 状态与 Noop/Full/ASID/Page 动作及真实 ACK 推进。
- 热路径只写本 CPU 的定长计数器，不分配、不格式化、不逐事件 UART；16 秒 reporter
  才汇总。`git diff --check`、Rust 2021 解析和四个 mailbox 调用点的静态闭合已通过。
- 主任务复核发现 UserFault 每次锁闭包内无 await，per-CPU 当前分类槽不会跨调度串线；
  futex 活跃持锁者采用 kind+完整 64-bit hash 两槽，不使用可能冲突的哨兵编码；
  非 perfdiag 的 `TlbDrainOrigin=()` 会被编译消除。

## 正式 Phase1 继续推进（三）

- `3840` 秒推进到 `391/446`，8 vCPU 约 `777%`，内存 `6.44 GiB`，
  已越过旧 ext4 panic 区域，仍无 panic。

## 2026-07-29 02:00 短边界 A/B 对抗审查与执行收口

- 现有 `la-phase1-warm-plugin.sh` 只适合生成完整暖盘和完整插件基线，不能直接
  冒充“固定 `N/446` 的插件+focused-v5 同边界 A/B”：
  1. 当前正式长跑是 `diagnostics=off`，不验证 focused-v5；
  2. Cargo 进度会跨项跳变，宿主看到 `N/446` 时还有并行子进程和日志传输延迟；
  3. 插件只在 QEMU `atexit` 输出 END，TERM/KILL 会让结果丢失，而旧停止函数没有
     记录最后使用的退出级别；
  4. focused-v5 每 16 秒收割并输出，既与插件 marker 窗口不共边界，也会把 UART
     处理计入插件动态指令。
- 因此禁止把“宿主 grep 到 `N/446` 后杀 QEMU”的结果用作正式性能 A/B。若今后要做
  精确短边界 runner，必须由 guest PTY 监督 Cargo，在首次 `M>=N` 时冻结完整进程组，
  记录完成/在途单元清单，marker END 后再回收、sync、自然关机；A/B 两侧必须命中同一
  `M/446` 和相同清单哈希。
- 本轮采用更直接且证据完整的分层方案，避免为构造精确短 runner 反而消耗超过一次全量：
  1. 当前 quiet+plugin 全量形成 Phase1 权威基线和基线暖盘；
  2. 新 focused-v5 只做一次约 `100/446` 的语义分布诊断，不与其自身墙钟或插件指令
     做 A/B，所有周期聚合后用于判断 UserFault/uaccess/futex/mailbox 各分支占比；
  3. 把同一轮数据锁定的高收益项整批落地；
  4. 候选从同一官方压缩 IMG 做一次 quiet+plugin 全量，既形成候选暖盘，也以完整
     `446/446` 同工作量比较插件动态指令。该完整 A/B 同时承担暖盘重建，不是重复长跑。
- focused-v5 诊断仍须满足：所有报告头存在、每段 `report-end truncated=0`，
  `td-close calls=state-calls=action-calls`，futex remove/requeue 生命周期在全程聚合后
  闭合，UserFault trap 生命周期在全程聚合后闭合。它只解释机制，不作为静默性能数值。
- 正式 Phase1 已推进到 `443/446`，尾段正在单线程比例较高的 `axbuild` 依赖链，
  CPU 仍持续运行，无 panic。

## 2026-07-29 02:16 正式 Phase1 插件基线完成与暖盘事故

- 正式静默+插件运行完成 Phase1 构建并到达 `PHASE1_WARM_READY`，Cargo 报告
  `Finished ... in 104m 52s`，全程无 kernel panic。
- 精确 Phase1 marker 窗口的插件总预算为 `1,800,905,763,392`，内核预算为
  `254,112,263,182`（`14.10%`）；结果与分析保存在
  `la-phase1-prologue-ladder-20260729-0100/`。
- marker END 时 `entry=1,203,443`、`handler=1,203,436`、`classified=1,203,436`。
  7 次差额恰好来自其余最多 7 个 vCPU 已进入 kernel trap prologue、尚未到 handler
  的边界在途事件；停止后的总账完整闭合，不是内核错误。
- runner 错把 marker 边界要求为 `entry==classified`，在验证失败清理中删除了已经构建
  完成的工作镜像，未能保住基线暖盘。该暖盘不可恢复，候选完整 A/B 必须从官方新 IMG
  重建。
- `la-phase1-warm-plugin.sh` 已修复：
  1. 验证失败时把工作镜像改名保存，禁止删除唯一成品；
  2. 记录最终停止层级；
  3. marker 边界允许 `0..8` 个 trap 在途，但 handler 与 classified 仍须严格相等。
  脚本语法检查通过。

## 2026-07-29 02:31 Phase1 高收益批次锁定

- 完整插件数据把两个方向锁定为本轮批量：
  1. ext4 extent 查找与 generation 闭包合计约 `24.86B` 内核指令；
     约 `5.31M` 次查找扫描 `400.07M` 个 extent，平均约 `75.37` 项；
  2. TLB mailbox/ACK 合计约 `23.30B`；`474,844,351` 次 drain 中
     `473,285,579` 次为空（`99.672%`），ACK 失败轮询约 `458.47M` 次。
- ext4 对抗审查确认不能只把读路改成二分：旧普通写路径按到达顺序 append，满叶时也
  未做真正的全局有序分裂。完整批次必须同时修复根叶/外部叶有序插入、真实叶分裂、
  父索引有序插入与中间节点分裂/根升级，并对旧 RyOS 暖盘保留精确线性回退。
- TLB 批次采用重复等待点的 `Relaxed` 双字段提示与每 32 次权威 drain；IPI handler
  始终权威 drain。ACK 失败轮询用 Relaxed，候选成功后再做 Acquire 复核，保留
  flush-before-reclaim 同步边。
- LASX、BTree 容器替换和 VM 锁本轮均没有同时满足“高收益数据 + 对抗审查一致支持”：
  按准则归为微小收益或负收益，停止，不夹入批次。
- `focused-v5` 的 600 秒语义分布运行已经启动；它只验证分类与生命周期闭合，不用带
  探针墙钟裁决性能。

## 2026-07-29 02:38 focused-v5 600 秒结果

- 从官方新 IMG 启动，Phase1 marker 后运行 600 秒，到达 `54/446`；38 份报文全部
  `truncated=0`，无 panic，INT 正常停止并删除瞬态镜像。
- 对抗聚合剔除混入启动期的 `seq1`，`seq2..38` 覆盖 `597.581s`，所有互斥终态、
  histogram 和 TLB 联合总账闭合。
- TLB 再次锁定：48,214,076 次 drain 中 48,205,421 次为空（`99.98205%`）；
  ACK 来源 45,947,385 次，`99.99985%` 为空。
- UserFault 写锁等待外推仅约 4.23 core-s（8 核容量 `0.088%`）；uaccess 已覆盖入口
  的锁等待/metadata 均不是大头；futex 样本几乎全部无竞争。三者均归为微小收益或
  负收益并停止，不新增业务优化。
- 探针发现三项观测硬问题：
  1. 内核未识别 Phase marker，第一周期混入启动计数；
  2. 部分 per-CPU 局部 max 被错误求和；
  3. uaccess 埋点只覆盖两个 locked 封装入口，不能外推全部 direct 调用。
  本轮没有用错误的 max 或不完整覆盖作决策；后续须整体修成 focused-v6 后才运行
  下一轮诊断。
- 完整分析：
  `la-phase1-focused-600s-20260729-0231/focused-v5-analysis.md`。

## 2026-07-29 02:40 第一版批次构建与 ext4 对抗阻断

- TLB `Relaxed hint + 每32次权威 drain + ACK成功Acquire复核` 已通过独立内存序、
  SpinSmp guard 生命周期和双向 shootdown 活性审查，无阻断项。
- ext4 第一版已把普通插入、叶/中间节点真实分裂、根升级、exact-min 传播和旧盘读回退
  落地；从彻底清空 target、旧内核和旧镜像开始的 LA 生产构建成功，特性为
  `smp work_steal lazytlb net autotest quiet`，内核 SHA-256：
  `6eae267e808e99668a8fc094a7d4339c046ea5157632c002134cb7a171311a10`。
  二进制不含 `[PX]`、`[DIAG]`、`focused-v5` 或 `CAGENTDIAG` 字符串。
- 但 ext4 对抗审查锁定两个阻断点，所以该二进制只算编译中间件，不进入长 A/B：
  1. 叶二分前仍逐次线性验证整叶，miss 后仍遍历所有子树，无法兑现热点预算；
  2. 旧 RyOS 索引可能 key 递增但不是 child exact-min，第一版 writer 会按错误 key
     继续写坏树。
- 正在补完整状态机：每 inode 只做一次全树 canonical/exact-min 验证并缓存；canonical
  热路每层只走 predecessor，legacy 读走兼容全扫；legacy 首次写先原子重建 canonical，
  不允许进入新 writer。完成后必须再次全清缓存构建，当前中间件不得复用。

## 2026-07-29 02:47 focused-v6 观测协议完成

- 上一轮已经锁定的三项观测缺陷已整体修复，不再带着已知缺口启动长跑：
  1. Phase BEGIN/END 由用户态 `getpid` 魔数与内核 reporter 握手，BEGIN 丢弃启动期旧账，
     END 等最后一份完整报告闭合后才返回；
  2. per-CPU `max` 字段按最大值合并，累计字段才求和；
  3. uaccess 区分 locked ensure/range 与 direct ensure 的读写入口和分母，避免重复计数。
- runner 已加入参数、启动上限、活动期上限和完整 END 报告门槛；不再使用 Cargo
  不提供的 `N/446` 文本作停止条件。脚本语法、无参数/非法时长拒绝和观测协议的独立
  审查均通过。
- focused 内核报告与 QEMU 插件不是同一个精确切面：前者只解释内核机制，后者才承担
  同工作量动态指令 A/B，二者不得混作一组数值比较。

## 2026-07-29 03:00 ext4 v2 对抗阻断与 v3 根修范围

- 第二版已实现 inode 级 `Unknown/Canonical/Legacy` 一次分类、canonical 每层单
  predecessor/叶二分，以及 legacy 兼容全树读取；这部分机制审查通过。
- 但对抗审查锁定三个正确性阻断，因此仍禁止构建长跑：
  1. canonical 重建复用了旧 metadata block，并可能在新 inode root 持久化前覆盖或
     释放旧树；必须改成真正 COW：所有新外部节点全新分配，先写新节点，再持久化 root，
     成功后才释放旧节点，失败只回收新分配；
  2. 原始目录增长没有进入唯一 runtime inode 的 `data_resize_lock → group →
     disk_inode` 锁序和 `data_version` 奇数窗口；必须统一走同一事务，避免叶分裂到
     refresh 之间的并发目录读取漏映射；
  3. 非零 `i_size`、`i_blocks=0` 的合法稀疏普通 extent 文件会被误判；应精确放行，
     同时拒绝 symlink、inline-data 和 legacy direct-map。
- 三项作为同一 ext4 v3 批次根修；完成后先对抗审查持久化/失败回滚/并发可见性，再与
  TLB 已锁定批次统一清理和验证，不做逐项长 A/B。

## 2026-07-29 03:05 LA 陷阱入口静态根修

- 静态审查锁定旧 `__trap_from_kernel` 在 `sp -= frame` 前先写 `[sp-184, sp-8]`：
  栈越界或损坏时会在保存窗口递归陷入，而且没有可独立工作的故障栈。
- 当前根修范围为：每 CPU 4 KiB 紧急栈、CPU-local KSave 0/1/2 状态机、普通 SP
  16 字节对齐和边界检查、reserve-first、from-user/restore 首次访存保护、双重故障
  直接关机，以及插件用 ELF 语义符号解析入口/就绪/end 区间并移除固定偏移和容量猜测。
- 历史日志中的 `entry=1,154,547,047` 是旧插件在 TK 地址上的回调/事件计数，不能解释为
  真实 trap 数；正式健康基线仍以 marker 窗口 `1,203,443` 次入口、`1,203,436` 次
  handler/classified 和 7 个在途事件为准。静态保存窗口漏洞成立，但禁止再引用错误口径
  夸大其动态规模。

## 2026-07-29 03:09 方法论收口

- 方向只允许两类结论：
  1. 有主要预算数据，并由足以证明机制的短程 A/B 锁定，进入高收益批次；
  2. 没有高收益数据且对抗审查不支持，归为微小收益或负收益并停止。
  后续记录不再使用“介于两者之间”的模糊分类。
- 长跑前必须一次把探针入口、状态、异常来源、成功/失败和生命周期拆清并对抗审查。
- 同轮已经锁定的 ext4 与 TLB 优化，以及为保证统一验证可信度所需的 LA 陷阱根修，
  先批量落地；之后只做一次统一干净构建与完整同工作量插件 A/B。
- 批次前源码备份：
  `源码备份/dev-rv-20260723-before-la-phase1-batch-20260729-0109.tar.gz`，
  SHA-256
  `337757a103ceac13d9c23c698dc8c424b2cfb8c68508e9e0e83d47997e2f5c12`。

## 2026-07-29 03:39 批次干净构建

- LA 第一次全清构建在 `publish_trap_stack_state()` 处由编译器拒绝：
  `InstructionHal::is_interrupt_enabled` 是 unsafe HAL 边界，调用缺少显式 unsafe 块。
  修正后没有复用产物，再次完整 `make clean`。
- 第二次全清构建越过 HAL，在 ext4 unwritten 冷路径发现一处重命名漏改：
  `ordered_index_predecessor` 已统一为 `index_predecessor`。修正后第三次完整全清。
- LA 静默生产构建最终成功，features 为
  `smp work_steal lazytlb net autotest quiet`，用时 `23.74s`；内核/ELF
  SHA-256 均为
  `a0b8c8705fde79827bf44d5bdcd27ee578ed62ea654819b081fb9e64bd83b19c`。
  成品保存在
  `kernel-la-batch-final-20260729-033941/`。
- 二进制字符串审计不含 `[DIAG]`、`[PX]`、`focused-v*`、`CAGENTDIAG`、
  `RYOS_PLUGIN` 或 `PHASE1_WARM`；只保留决定性的
  `[LA-TRAP-STACK-FATAL]` 内核不变量故障输出。
- 随后再次完整全清，RV 静默生产构建成功，用时 `25.01s`；共享 ext4/TLB
  批次没有破坏 RV 编译。`kernel-rv` SHA-256
  `7bafc33692521363fba4179728e9f6a9d37a43624a0903292ab1ac3decb93cc3`，
  ELF SHA-256
  `8642388dad1de7b96332747c702bea947f59a04594dcb1b1ea9589b90c414c35`。

## 2026-07-29 03:50 Phase1 插件预检闭环

- 第一趟 calibration 仅运行 `7s` 就进入 `RYOS_PLUGIN_PHASE1_BEGIN`，内核无 panic，
  用户 trap `4717/4717`、内核 trap `6725/6725/6725`、TLB refill/tlbfill
  `16476/16476` 均闭合；但插件 marker 为 `0/0/0`，预检阻止了正式长跑。
- 根因精确落在插件 `classes=0` 快路：用户 TB 在只加 TB 级指令数后直接 return，
  没有扫描其中的 `syscall` 指令，也就没有递增
  `syscall_opcode_sequence`；`user_trap_exec` 把合法 marker 误判为非 syscall。
  这不是内核故障。
- 修复只在翻译期识别用户 TB 的 syscall mnemonic；运行时普通用户 TB 仍只有一个
  TB 级 inline counter，只有稀有 syscall 指令增加一个 inline 序列计数，不引入
  每指令回调。
- 失败 calibration 的 `15 GiB` 瞬态盘已在提取全部日志和 SHA 后删除；日志目录保留。
- 第二趟从官方压缩 IMG 重新解出的 calibration 在 `7s` 完整通过：
  marker `syscalls/estat/restore=1/1/1`，用户 trap `5690/5690`，内核 trap
  `8179/8179/8179`，TLB refill/tlbfill `20272/20272`，无 panic。
- 当前正式 Phase1 完整同工作量插件 A/B 已从全新官方 IMG 启动；本轮完成后得到的同一
  工作盘同时作为 Phase2 暖盘，禁止额外重复 Phase1。

## 2026-07-29 04:00 Phase2 长跑前脚本对抗审查

- Phase1 运行期间并行完成 Phase2 runner 的逐状态审查，长跑前锁定并修复三个脚本
  阻断，未启动 Phase2：
  1. 旧 host cap 与 guest `timeout 14400` 都是 14400 秒，但 host 从 QEMU 启动计时，
     guest 从 `BUILDSTORM_BEGIN` 才计时；触顶时 host 会先 INT，来不及打印 END。
     现改为 BEGIN 前独立 `1200s` 上限，BEGIN 锁存后独立 `15000s` 上限，给 guest
     timeout 后的结果、sync 和关机保留 600 秒。
  2. 旧 EXIT cleanup 在 panic/cap/校验失败/人工中断时也无条件删除 full/incremental
     现场盘。现只在整链成功时删除；失败保留现存克隆并记录路径、字节和 SHA-256。
  3. 旧状态机每 10 秒只扫描最后 3500 行，而插件退出摘要实测超过 5000 行；
     BUILDSTORM END 或 panic 可能被挤出，成功长跑会被判
     `exited-before-complete`。现将 BEGIN、panic 跨轮锁存；BEGIN 前累计扫描完整小日志；
     容器停止后从完整日志重新计算 panic/completed，panic 优先。
- 追加复核还发现 BEGIN 滚出 tail 后 stage 会退回 boot 并触发 300 秒 boot timeout；
  现只允许 `phase_start==0` 时触发 boot timeout，BEGIN 后 stage 永久保持 phase2，
  完成后才进入 sync-shutdown。
- `bash -n` 通过。暖盘 master 只读校验、APFS clone、16G/8、无第二盘、官方设备链、
  write(64) 精确边界 calibration、stale-a7 假阳性、full/incremental 来源和 `<1%`
  控制门均审查通过。

## 2026-07-29 05:40 第一版完整批次被插件否决

- 第一版批次虽完成 `446/446`，但同工作量插件数据从原始 LA Phase1 基线的
  `1,800,905,763,392 / 254,112,263,182`（总/内核指令）回归为
  `1,949,732,025,068 / 402,925,034,409`，分别增加 `8.27% / 58.56%`；
  墙钟 `6320s → 6152s` 的宿主波动不能推翻指令证据。
- 动态根因同时落在已改代码：`tlb_sync_mask` 从 `8.067B` 增至 `33.156B`；
  Ext4 路径新增的多轮 `BTreeMap` 插入/范围查询合计成为数十 B 指令热点，
  `syscall 64` 平均跨度从约 `55,187` 增至 `189,757`。
- 因而第一版不是“已有提升”，而是被正式否决的负收益批次。其完整日志保留在
  `la-phase1-batch-final-20260729-0350/`。暖盘只证明该轮运行完成，旧 smoke
  直接执行二进制而未经过 Cargo，不能作为 Phase2 主盘。

## 2026-07-29 06:10 Ext4/TLB 根修与短边界 A/B

- TLB 撤销每 32 次才权威 drain 的错误设计：每轮等待恢复排空本核 mailbox；
  ACK 失败轮询保留 Relaxed 候选检查，命中后以 Acquire 复核，继续满足
  页表发布→接收核 flush→Release ACK→等待核 Acquire→回收帧的同步链。
- Ext4 叶校验由逐 extent 的 `BTreeMap` 区间操作改为单次 `Vec` 收集、排序和相邻
  overlap 检查；索引、物理端点和 48-bit 编码边界仍严格验证。插入 preflight 生成
  一次完整 `InsertionPreflight`，commit 直接消费同一份已校验 entries，避免重复
  解析/排序且不引入弱于提交路径的独立计数器。
- 对抗反例已闭合：已有 extent 的物理重叠会被拒绝；数据或元数据分配块号
  `>= 2^48` 会在发布前释放并报错；depth 0/1/2 的目标叶、元数据分配数和
  `i_blocks` 均由提交期断言复核。
- 同一公开 IMG、同一插件、同一 `~101/446` 边界：
  - 第一版负收益批次：`169,889,597,083 / 38,556,119,923`（总/内核指令，
    `101/446`，465s）。
  - 根修批次：`155,555,613,835 / 25,256,307,636`（`102/446`，516s）。
  - 总指令下降 `8.44%`，内核指令下降 `34.50%`；`lock_group`
    `4.149B → 0.310B`，`tlb_sync_mask` `1.326B → 0.297B`。
- 墙钟因宿主调度反而增加 51 秒；按既定裁决规则只作波动报警，不推翻同工作量插件
  已锁定的高收益。完整证据：
  `la-phase1-prefix-ext4-tlb-plan-20260729-0610/`。
- `fallocate` 的非零模式不再伪造成功：当前 inode API 不支持 KEEP_SIZE/PUNCH_HOLE
  原子 extent 事务，统一明确返回 `EOPNOTSUPP`；mode 0 继续满足比赛镜像使用的扩容
  语义，并补齐可写、常规文件和非零长度检查。
