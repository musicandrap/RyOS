# 内核性能优化证据总账

> 状态：持续维护  
> 首次建立：2026-07-28  
> 当前主线：先在 RISC-V Phase2 上定位并验证通用优化，再迁移已证实收益到 LoongArch。  
> 当前代码基点：`0ccb8a1`；工作区中的三项 Phase2 修改已作为 `common3`
> 批次完成同条件静默全量 A/B，Phase2 从 `2735.28s` 降至 `1924.05s`。

## 1. 本总账的用途与硬性保留规则

本文件是性能决策的索引，不替代日志原件。任何“值得落地”“没有收益”“出现回归”的结论都必须能回到原始运行目录复核。

### 1.1 永久保留

以下内容不得因为释放磁盘空间而删除：

- 所有测试日志原件：`qemu.log`、`qemu.snapshot.log`、`*.log`、时间戳日志、官方输出副本。
- 每轮测试的边界和环境记录：`run.meta`、`warm.meta`、`start.time`、`end.time`、`container-final.json`。
- 资源记录：`resources.tsv`、CPU/内存/进度采样。
- 诊断摘要：`plugin-summary.txt`、`perfdiag-events.log`、符号化结果、人工分析摘要。
- 完整性记录：`SHA256SUMS`、单独保存的 SHA-256、Git commit、测试脚本版本或路径。
- 结论类 Markdown，包括本总账。

### 1.2 当前绝对禁止触碰

- 当前仍在运行或尚未完成收尾的目录。
- 暖盘母版及其校验、修复和准备记录。
- 插件源码、插件产物和插件原始输出。
- 源码备份。
- 仍可能用于本轮 A/B 的 kernel、ELF 和磁盘克隆。

### 1.3 可以清理，但必须同时满足全部条件

可再生的大型 `*.img`、`kernel-*`、`*.elf`、宿主构建缓存和一次性构建产物，只有在以下条件全部满足后才可删除：

1. 已确认没有运行中的 QEMU、Docker 或测试脚本引用。
2. 已确认不再承担后续同条件 A/B、反汇编或符号化用途。
3. 对应运行的日志、`run.meta`、资源记录和结论已进入本总账。
4. 文件哈希已记录；对于带原始 PC 的日志，每个唯一内核哈希至少保留一份可符号化 ELF，或已永久保存完整符号化结果。
5. 暖盘母版、当前运行目录、插件文件、源码备份不在清理范围。

## 2. 当前 Phase2 标准测试边界

- 架构：RISC-V 64。
- QEMU：官方拓扑，`virt`、`-m 16G`、`-smp 8`、virtio-mmio 第一块盘、无第二块盘。
- 测试内容：跳过 CAgent 和宿主 446 工具重建，从同一个完整 Phase1 暖盘直接运行 ArceOS Phase2。
- 暖盘母版：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-warm-valid-20260728-0154/sdcard-rv-DIRECT-PHASE2-CURRENT.img`
- 暖盘 SHA-256：
  `c1970d615da7a0d265ef6349ba351627f5eae38c331145aaffa6f89f2d7197be`
- 暖盘准备记录：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-warm-valid-20260728-0154/warm.meta`
- 暖盘有效性：`prep_ready=1`、`smoke_tg_xtask_running=1`、`smoke_host_rebuild_lines=0`、`smoke_panic=0`。
- 性能 A/B 只承认“同暖盘、同官方 QEMU 参数、静默内核、无插件、无并行宿主负载污染”的完整成功运行。诊断和插件运行只用于归因，墙钟时间不得直接与静默基线比较。

## 3. 当前关键证据索引

### E-RV-P2-001：有效暖盘

- 类型：测试基础设施，不是性能结果。
- 原始目录：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-warm-valid-20260728-0154`
- 关键原件：`warm.meta`、`prep.log`、`prep-resources.tsv`、`directexec-images.sha256`、各注入/校验日志。
- 结论：后续 Phase2 可以直接启动，无需重复构建 446 个工具；每轮仍使用独立克隆，母版保持只读证据角色。

### E-RV-P2-002：当前静默完整基线

- 运行 ID：`rv-phase2-quiet-validwarm2-20260728-0422`
- 属性：静默；诊断关闭；插件关闭；完整 Phase2；结果有效。
- 原始目录：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-quiet-validwarm2-20260728-0422`
- 结果：`BUILDSTORM_COMPILE ok=true elapsed_s=2735.28`；整轮墙钟 `2809s`；8 核；产物 `1,681,000` 字节；无宿主重建；正常退出。
- 基线用途：判断后续通用优化是否产生真实收益的首要参照。
- 核心证据 SHA-256：
  - `run.meta`：`bc13983019585127056d655c9974fdfef8d47e7c5df921607d69bfd5d5460c17`
  - `resources.tsv`：`ead47983e656460b81daa322612b50d78bc57a73e0930a80f7ee5fda8c93f4a4`
  - `qemu.log`：`8caf4ef3b44341fb4d725257dfc280e49f663f969c2456dd82a42f905bcac8b1`
  - kernel：`ae870ba5684e865f49c2afa0513fd69475830f0fa094a894a8b8e02475c674a2`
  - ELF：`d48c124ab91eedb6238794167213f1ce7ed8db7f50469ba7976893a1e5550b8a`

### E-RV-P2-003：perfdiag 完整诊断运行

- 运行 ID：`rv-phase2-perfdiag-validwarm-20260728-0509`
- 属性：内核 perfdiag 打开；插件关闭；完整 Phase2；功能结果成功；墙钟不能作为静默 A/B。
- 原始目录：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-perfdiag-validwarm-20260728-0509`
- 结果：`BUILDSTORM_COMPILE ok=true elapsed_s=3426.23`；整轮墙钟 `4181s`。
- 重要边界：当时存在诊断输出开销，且有宿主侧并行工作干扰，因此 `3426.23s` 只能证明正确性和提供热点数据，不能据此断言比 `2735.28s` 回归。
- 已汇总的动态事实：
  - idle-core tick 比例约 `12.597%`。
  - 用户态样本 `1,538,502`，内核态样本 `258,850`，内核样本占比约 `14.402%`。
  - 块层 `qfull=0`、`direct_flush=0`；前台读等待累计约 `17.925` core-seconds，块队列不是首要瓶颈。
  - TLB 等待累计约 `8.955` core-seconds；安装约 `2,998,256`，`sfence=0`，惰性 TLB 已经有效。
  - 分配器弹夹命中 `6,250,314`、未命中 `6,963`，命中率约 `99.89%`；buddy fallback `348`，继续扩大弹夹不是主要方向。
  - 旧 clone 路径约 `29.12s`、clone3 约 `1.36s`；COW/缺页的采样耗时只有数秒量级，均不足以单独解释 Phase2 墙钟。
  - KPC 样本中 WFI `243,838`；去掉 WFI 后，`EPollFuture::poll` 的 `fired.is_empty()` 对应 `70,846` 个样本，占非 WFI 内核 PC 样本约 `49.51%`，占全部 CPU 样本约 `3.9%`。它是值得继续验证的通用热点，但不是“一整核被吃满”。
- 核心证据 SHA-256：
  - `run.meta`：`ab2d79bd9791fb599d0d6fa10764cfd6fab34c995b98cde6497a442019bae089`
  - `resources.tsv`：`c4879723e193b44893c4979addc1d19ab6bae1415363b27a0f0b77090b02b8d0`
  - `qemu.log`：`274d66bfaae15b326a9b3f1273ba279b24ce2c426f7cf88bc3ff4d7a78c0804a`
  - `perfdiag-events.log`：`a755870649b60ad887f9826272857d900b8c06ddf6f0054d01e0e1c72bccdfb1`
  - kernel：`2bb079dd9d5de529f284a3b270cb778e2f79e3e53f6676ca18cfafa59cd4410f`
  - ELF：`a252316eab40b9ec4a279c41122e38c0330e3d5222a67ffc62eccf7ac518538f`

### E-RV-P2-004：QEMU 指令插件完整运行

- 运行 ID：`rv-phase2-plugin-0ccb8a1-20260728-0649`
- 属性：静默内核；`struct2+struct4` QEMU 插件打开；完整 Phase2；功能结果成功；墙钟不能作为静默 A/B。
- 原始目录：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-plugin-0ccb8a1-20260728-0649`
- 结果：`BUILDSTORM_COMPILE ok=true elapsed_s=5749.33`；整轮墙钟 `7465s`。
- 重要边界：插件对翻译块和指令计数有很重的回调成本，`5749.33s` 只说明带插件仍能完整构建，绝不能与静默 `2735.28s` 直接比较。
- 全局指令事实：
  - 总指令 `1,220,006,900,454`。
  - 内核指令 `269,336,296,463`，占 `22.1%`。
  - 用户态陷入 `9,709,824` 次，内核态陷入 `1,399,333` 次。
  - syscall `3,020,106` 次，占用户态陷入 `31.1%`。
  - 缺页 `4,126,580` 次，占 `42.5%`；其中 store page fault `3,412,277` 次。
  - 时钟中断 `2,489,922` 次，占 `25.6%`；外部中断仅 `20,496` 次。
  - syscall 合计内核指令 `188,872,385,050`；缺页合计 `49,860,648,144`；中断合计 `28,906,640,026`。
  - 每次陷入平均内核指令 `27,739`。
  - 内存原语：`memcpy 16.47GB`、`memset 17.58GB`、`memmove 1.08GB`；`CBO.ZERO exec=0`。这些数字是后续归因入口，不等价于应直接替换语义。
- 核心证据 SHA-256：
  - `run.meta`：`1b55a3835631c86fc1816efeb101f69f37adaa34691e034e6105897561f2841a`
  - `resources.tsv`：`8bf62065cb9df28dd4fefe041822995a4016f0228678b3a88c3e309bd0014c77`
  - `qemu.log`：`95fab4415745c3c10900b480a77d3cf4c5d9ec4eea27a810bd4d2f830fd42dd1`
  - `plugin-summary.txt`：`039af6213f997ac7b219f8bef9c61835c40786b98186153210470f30fa28e437`
  - kernel：`623a9405a5de29ffb4e7517ccb66936e63939e64f6c983c2366d318b3a400eb5`
  - ELF：`a07ad376387a18b279e880c2e58652613e4b824fead8676469312c5cc32698ba`

### E-RV-P2-005：三项通用候选的预检与 A/B

- 当前状态：**`common3` 批次已通过预检和同条件静默完整 A/B，属于真实优化。**
- 当前预检目录：
  `/Users/chen/Desktop/工作空间/测试日志/submit-preflight-20260728-0621/rv-phase2-common-preflight-20260728-0903`
- 预检结果：RV CAgent 10/10、无 panic；公开镜像仍含组委会已公告修正的旧
  bare `wait`，所以测试在 10 项均完成后精确停止，不把缺失结束标记误判为内核问题。
- 静默 A/B 目录：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-quiet-common3-20260728-0853`
- 候选结果：`BUILDSTORM_COMPILE ok=true elapsed_s=1924.05`；整轮 `1991s`；
  191 个编译事件完成；产物 `1,681,000` 字节；无 panic；退出码 0；无宿主重建。
- 相对 E-RV-P2-002：正式阶段缩短 `811.23s / 29.66%`；整轮缩短约 `818s / 29.12%`。
  收益远大于历史墙钟噪声，不能由轻微宿主波动解释。
- 候选证据 SHA-256：
  - `run.meta`：`b20f4879da3a03a1a05e87b9eb4993bc644a468163bbeb49bd899645a4b8350c`
  - `resources.tsv`：`3ddc079eb3849c5864f9bb638b1f91285ad6bc37e2232875e2c8b507e6e1ea8c`
  - `qemu.log`：`cf3b637dd48b6393685a739df13f4e4253228cb07bc064b9b1c2c1e815a93eec`
  - kernel：`e0b45fd4f91d9c3a5ee51f991547fef859093612e47805710e9b7c7fee49a75e`
  - ELF：`6bf63b2b5f0dabee94510cb7efc4b8ffb675f88362bd2c76c353b608526fb6d3`
- 源码快照：
  `/Users/chen/Desktop/工作空间/源码备份/20260728-0927-rv-phase2-common3-29.66pct`
- 尚欠：再做一次同条件静默复核以量化宿主波动；三项作为一个相关批次已证明总收益，
  但没有宣称每一项各自贡献多少墙钟。
- 第一次复核
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-quiet-common3-repeat-20260728-0931`
  在 `1980s / 93` 时按用户指示停止。用户确认运行期间宿主曾意外睡眠，随后 CPU
  并行度明显下降；该目录的 `run.meta` 已标记 `valid_for_ab=0` 和
  `invalid_reason=host_sleep_interrupted_cpu_capacity`，只保留为环境干扰证据，
  不参与性能 A/B。
- 第二次同条件复核：
  `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-quiet-common3-repeat2-20260728-1004`
  已从同一只读暖盘重新开始；`335s=55`、`641s=68` 时保持约 8 核满载且无 panic，
  随后因用户需要让宿主进入睡眠而在 `2380s / 74` 主动停止。该运行同样标记
  `valid_for_ab=0`，不参与最终墙钟结论。两轮无效复核均完整保留原始日志、资源采样、
  起止时间、哈希和停止原因；在宿主可持续唤醒前不再启动长时 A/B。

## 4. 本轮三项候选：依据、预期与尚欠证据

### C-RV-P2-001：空 pending signal 的 O(1) 快路

- 代码位置：
  `/Users/chen/Desktop/工作空间/claude工作区域/dev-rv-20260723/os/src/task/signal.rs`
- 旧路径：`SignalIntrFut::poll` 即使 `(pending & !mask)` 为空，仍固定扫描 1..=64。
- 动态依据：插件内核 PC 直方图前两项各 `9,101,889,600` 条、各占内核指令 `3.38%`；结合匹配 ELF 的符号化和代码基本块审查，归因到该固定扫描链，合计约 `18.2B` 条、约占内核指令 `6.76%`。
- 候选做法：位图为空直接 O(1) 返回；非空时只遍历置位 bit，并继续过滤 `SIG_IGN`。
- 语义边界：不能只判断“有 pending bit”，仍必须排除被忽略信号，并保持 `exit_requested()` 能打断阻塞。
- 预期：减少高频阻塞 I/O poll 的纯扫描指令；由于内核仅占总指令 `22.1%`，不得把 `6.76% 内核指令`直接换算成 `6.76% 墙钟`。
- 状态：已实现；作为 `common3` 批次通过静默完整 A/B，单项收益未拆分。

### C-RV-P2-002：固定 size-class 阈值分类

- 代码位置：
  `/Users/chen/Desktop/工作空间/claude工作区域/dev-rv-20260723/os/src/mm/allocator/heap_allocator.rs`
- 旧路径：每次弹夹 alloc/dealloc 使用 `checked_next_power_of_two()` 和 `trailing_zeros()` 做通用整数分类。
- 动态依据：插件热点基本块和匹配 ELF 的静态审查把约 `7%` 的内核指令指向这条分类/相关分配热链；perfdiag 同时证明弹夹命中率约 `99.89%`，因此分类本身是高频固定成本，而不是 buddy fallback 问题。
- 候选做法：对固定十档 `[16, 32, ..., 8192]` 使用有序阈值匹配，超出 8192 仍返回 `None`。
- 语义边界：必须与原来的最小够用 2 次幂分类完全等价，包括 `size=0`、边界值和 `>8192`。
- 风险：编译器可能已经把通用位运算优化得很好；“热点”也可能主要来自周边 alloc/free，而非分类本身，只有静默 A/B 能证明收益。
- 状态：已实现；作为 `common3` 批次通过静默完整 A/B，单项收益未拆分。

### C-RV-P2-003：WakerCell 零堆分配与去同任务自唤醒

- 代码位置：
  `/Users/chen/Desktop/工作空间/claude工作区域/dev-rv-20260723/os/src/net/waker.rs`
- 旧路径：`AtomicPtr<Box<Waker>>` 每次注册都分配一个 Box，替换后释放旧 Box；普通 `register` 还会无条件唤醒旧 Waker，即便新旧 Waker 属于同一任务。
- 动态依据：
  - perfdiag 中 `EPollFuture::poll` 的 `fired.is_empty()` 占非 WFI 内核 PC 样本约 `49.51%`、全部 CPU 样本约 `3.9%`。
  - 插件热点和静态调用链显示 Waker 注册、析构及 alloc/free 位于该 epoll/eventfd/UDP 高频路径。
  - 既有 `register_latest` 已采用 `will_wake` 区分同任务与不同任务，提供了语义参照。
- 候选做法：用 IRQ-safe 短锁直接保存 `Option<Waker>`，移除 Box；同任务旧 Waker 直接释放，不自唤醒；不同任务替换仍唤醒旧等待者；提前到达的 `pending wake` 仍补偿。
- 语义边界：绝不在槽锁内调用 `wake()`；必须保持 wake-before-register 不丢唤醒、cancel/wake/register 并发正确、不同 waiter 替换语义不变。
- 风险：这是三项中并发语义风险最高的一项；预检通过不等于证明所有竞态，需完整 Phase2、CAgent 回归和必要的竞态专项验证。
- 状态：已实现；作为 `common3` 批次通过 CAgent 10/10 和静默完整 A/B；
  仍需用第二轮完整 Phase2 观察低概率并发竞态。

## 5. 已排除或降级的方向

下列结论均来自 E-RV-P2-003/E-RV-P2-004，除非新数据推翻，否则不应继续凭直觉投入大工程：

- 块设备队列扩容/直接 flush：`qfull=0`、`direct_flush=0`，不是当前大头。
- 继续扩大堆弹夹：命中率约 `99.89%`，buddy fallback 极低。
- 再做全局 TLB 激进规避：等待只约 `8.955` core-seconds，`sfence=0`，已有 lazy TLB 成效。
- 把 clone/COW 当首要瓶颈：现有测量量级不足以解释 2735 秒。
- 直接用诊断或插件墙钟判断性能：perfdiag 和插件都显著改变运行成本，墙钟无 A/B 意义。

## 6. 存储盘点与清理候选

本节只是只读盘点，**没有执行任何删除或移动**。

### 6.1 必须保留的大文件

- 当前有效暖盘：
  `.../rv-phase2-warm-valid-20260728-0154/sdcard-rv-DIRECT-PHASE2-CURRENT.img`，`15,032,385,536` 字节。
- 同一暖盘目录中的 `sdcard-rv-DIRECT-PHASE2-UNSYNCED-EVIDENCE.img`：属于暖盘证据链，暂不动。
- 当前三候选 A/B 的目录和产物：预检、完整运行完成并登记前暂不动。
- 插件运行及插件对应 ELF：必须保留用于复核原始 PC。
- 所有日志、meta、summary、resources、hash：永久保留。

### 6.2 按可释放体积排序的条件性候选

1. **已自动清理的单次 A/B 磁盘克隆**  
   `/Users/chen/Desktop/工作空间/测试日志/rv-phase2-current/rv-phase2-quiet-common3-20260728-0853/sdcard-rv-phase2.img`  
   完整运行收尾后测试脚本已删除该 15,032,385,536 字节临时克隆；日志、meta、
   resources、内核和匹配 ELF 均保留。这是“先完成证据链，再删可再生大产物”的标准范例。

2. **已完成：重复公开压缩镜像去重**  
   两份旧副本的 SHA-256 均为
   `33941fbfd53e11a1c9e9f72dfafcc27641c9db445c9b48020a9e56e1539d4a8f`，
   且没有脚本引用副本绝对路径。现保留：
   `/Users/chen/Desktop/工作空间/测试日志/cagentdiag-a30e1ed-20260727/rv-fixedwait/sdcard-rv-pub.img.gz`；
   已删除 `rv-child` 下的同内容副本，释放 `1,360,145,887` 字节。对应日志目录未删除。

3. **完全相同的重复 ELF，只保留每个唯一哈希的一份**  
   只可处理旧的、已完成运行的重复副本；当前运行、插件和本轮 A/B 对应 ELF 不动。已发现的典型重复组：
   - `bde2d3...`：旧 `rv-full-phase2-a30e1ed...` 下同一 perfdiag ELF 共 3 份，每份约 `86.6 MB`。
   - `d48c12...`：当前静默基线同一 ELF 共 4 份，每份约 `83.9 MB`；必须保留至少一份并维护路径索引。
   - `03e576...`：旧 cold-box/pagefault/phase2 同一 ELF 共 4 份，每份约 `84.2 MB`。
   - 另有多组 2–3 份的 Phase1/旧 A/B 重复 ELF，单份约 `84 MB`。
   
   这一类预计可释放约 `1 GiB` 以上，但删除前必须生成“唯一哈希 → 保留路径 → 对应日志”映射；带未符号化 PC 的日志不能失去最后一份匹配 ELF。

4. **旧运行目录中的重复 kernel 二进制**  
   多个 LA 诊断/预检目录各自保存约 `58–61 MB` 的 `kernel-la`，旧 RV 目录也有约 `5–6 MB` 的 `kernel-rv`。它们是可再生构建产物，但只有在哈希去重、保留至少一个匹配二进制/ELF、且日志已入账后才可删重复副本。预估可释放数百 MB。

### 6.4 已完成的暖盘中间产物收口

完成 `common3` 全量 A/B、确认当前有效母版独立可用且没有运行中容器后，已删除旧
`rv-full-phase2-a30e1ed-20260727-180134/warm-master` 下两张被后续母版取代的注入中间盘：

- `sdcard-rv-DIRECT-PHASE2-a30e1ed.img`
- `sdcard-rv-DIRECT-PHASE2-V2-a30e1ed.img`

旧的通用 Phase1 暖盘 `sdcard-rv-WARM-a30e1ed.img` 仍保留，可配合原注入脚本重建上述
中间盘；当前有效 `CURRENT` 母版和 `UNSYNCED-EVIDENCE` 也完整保留。脚本、注入日志、
校验日志和 marker 均未删除。加上本轮脚本自动清理的 15GB 临时克隆，测试日志目录的
实际占用由约 `92GB` 降至约 `48GB`。

### 6.3 不应以“体积大”为由清理的内容

- 旧 `*.log` 即使很大，也属于原始证据，永久保留；需要省空间时可在保持文件名、哈希和可直接恢复的前提下另行设计无损归档，不能直接删除。
- `run.raw.log` 与 `run.timestamped.log` 记录角度不同，不应凭文件名判断为重复。
- 暖盘母版即使有多份，也必须由主测试明确宣布退役并完成替代链路，不能按大小自动删除。

## 7. 今后每次优化的登记模板

每次修改至少新增一条记录：

```text
证据 ID：
日期 / Git commit：
架构与阶段：
问题依据（动态数据优先）：
修改内容：
测试边界（IMG SHA、QEMU 参数、核数、日志/插件开关）：
原始日志目录：
run.meta / resources / summary / SHA-256：
基线结果：
候选结果：
绝对差 / 相对差：
重复次数与宿主污染情况：
正确性结果：
结论：真实优化 / 无显著收益 / 回归 / 证据不足
后续动作：
可删除产物与必须保留证据：
```

只有完整填写“原始日志、相同边界 A/B、正确性、结论”后，候选才能进入“真实优化”清单；真实提升版本按项目规则另做完整源码备份。

## 8. E-LA-MIG-001：RV→LA 第二批迁移与对抗审查候选

- 日期：2026-07-28。
- 基础提交：`0ccb8a197d06cf8b3432b41af882ff9e77f59593`。
- 属性：本地未提交候选；无 QEMU；无墙钟性能结论。
- 原始证据目录：
  `/Users/chen/Desktop/工作空间/测试日志/la-rv-migration-batch-20260728-112950`
- 完整迁移与审查记录：
  `/Users/chen/Desktop/工作空间/测试日志/LA迁移证据总账.md`
- 已落地候选：LA FP/LSX/LASX 按任务首次使用、CPUCFG 能力断言、双架构信号 FP/SIMD 与 altstack 生命周期、common3 通用优化的正确性保护、framediag 与过期代码/文档收口。
- 正式构建：
  - RV `SMP=8 CAGENTDIAG=0`，空缓存成功，`25.93s`。
  - LA `SMP=12 CAGENTDIAG=0`，空缓存成功，`24.98s`。
  - RV `FRAMEDIAG=1` 特性构建成功，`24.77s`。
- 正式二进制静默审计：无诊断探针和 180 秒看门狗标记。
- 反汇编：LA 启动 EUEN=0；CPUCFG 检查 FP/LSX/LASX；首次使用冷路与保存/恢复路径包含完整 32 个 LASX 寄存器、FCSR、FCC。
- 对抗审查修复：LA ucontext ABI 偏移、嵌套 altstack 覆盖、完整信号帧越界、信号 FP/SIMD 丢失、framediag OOM 假泄漏、CPU 能力延迟失败。
- 结论：构建与静态语义成立；性能证据不足，不能登记为“真实 LA 优化”。下一步必须做 LA 专项运行正确性和静默 A/B。
- 当前未获授权 commit/push。

## 9. E-LA-RMETA-001：文件映射发布闭包与 ThreadSet 退出竞态

- 日期：2026-07-29。
- 架构与阶段：LA，Phase1 文件映射并发专项；诊断特性
  `smp work_steal lazytlb net autotest quiet rmetadiag`。
- 原始证据：
  `/Users/chen/Desktop/工作空间/测试日志/la-phase1-recovery/la-rmeta-validated-v2-20260729/`。
- `formal-v1` 精确失败：`ThreadSet::remove_already_not_alive missing tid 850`。
  符号栈锁定在 `do_group_exit/do_exit → remove_already_not_alive`；冻结 ELF 已含
  `exit_started` CAS，排除同一任务重复退出。
- 根因：旧 `alive == 0` 只代表全部线程开始退出，却被父进程当作全部线程完成清理；
  parent reap 可能先清空成员，仍在 VM 清理中的线程随后自删除并触发决定性 Panic。
- 修复：新增退出清理在途数、进程级清理完成位、唯一 Ready/SIGCHLD 发布门；
  同时闭合 `exit_group` 与 `CLONE_THREAD` 准入、预调度 clone 的 `pending_exit`、
  非 leader 自删除时序和组锁外唤醒。
- 构建：完整清理后的 LA 诊断构建成功，25.80 秒；冻结内核 SHA-256
  `fbefafdb6eb44b590b4c75cc3cf23afe67280cacf95a4c49e1ee1bcd0b3c4320`。
- 运行纪律：`static-v10` 先执行无 QEMU 静态预检并一次通过；随后只启动一轮
  `formal-v2`，没有重跑。
- `formal-v2` 正确性：Panic 0、协议错误 0；map/touch/unmap 各 320，
  rustc 32/32，8 worker；43,072 页插件记录与 43,072 条内核 PTE 发布事件逐条闭合；
  1,354 组 syscall/ESTAT/restore 标记完全一致。
- 工作负载耗时：221 秒；总指令 `32,248,386,872`，内核指令
  `27,179,256,953`（84.3%）。本轮用于正确性和机制闭包，不与 Phase1 全量数据
  混作性能 A/B。
- 脚本审查补充：旧 runner 把 10,000 行日志装入 Bash 变量并做全局 CR 替换，
  在 Bash 3.2 上产生近似平方级收尾开销。正式工作负载已完成后，停止的只是该收尾
  Bash；同一轮日志被流式救回，QEMU 退出码 0，原分析器闭包通过，没有重启 QEMU。
  runner 已改为流式 `tr + grep`，同一份 10,000 行窗口实测约 0.10 秒；最终完整证据
  通过时不再错误依赖轮询阶段必须先看到成功行。
- 完整根因与验证记录：
  `la-rmeta-validated-v2-20260729/mmap-formal-v1-threadset-rootcause.md`。
- 结论：正确性问题已锁定、根修并通过单轮深度插件验证；该轮不单独声明性能收益。
- 当前未获授权 commit/push。
