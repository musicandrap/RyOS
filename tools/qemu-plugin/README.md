# RyOS 优化迭代工具和方法论——QEMU TCG 插件性能分析工具

本目录保存 RyOS 在 RISC-V64 与 LoongArch64 上使用的 QEMU TCG 插件、统一启动器、内核探针协同约定、阶段边界校准、离线分析和 A/B 比较工具。它既是测量工具，也是项目的优化迭代方法：先用低开销插件确定动态预算，再用专项插件与内核探针解释生命周期，批量落地有数据支撑的候选，最后用同边界 A/B 和静默完整运行裁决。

当前方法坚持三个分离：

- **工作量与墙钟分离**：插件裁决动态指令和事件规模，静默运行裁决现实时间；
- **观测层与内核层分离**：QEMU 插件始终位于宿主侧，`quiet`/`perfdiag` 表示客户机内核是否带专项探针；
- **发现与接受分离**：热点只产生候选，只有正确性闭合且 A/B 为正的候选才能进入主线。

如果只想确认工具没有语法和目录错误，先执行：

```bash
./tools/qemu-plugin/ryos-qemu-profile.sh check --arch all
```

如果准备启动长时间实验，先在完整命令末尾加入 `--dry-run`。统一入口会解析架构、阶段、
观测档位、镜像和产物目录，但不会启动 Docker 或 QEMU：

```bash
./tools/qemu-plugin/ryos-qemu-profile.sh run \
  --arch rv64 \
  --stage phase2 \
  --profile summary \
  --image /path/to/sdcard-rv-PHASE1-WARM.img \
  --artifacts /path/to/rv-artifacts \
  --dry-run
```

---

## 1　为什么需要 QEMU 插件

### 1.1 墙钟只能告诉我们“慢”，不能告诉我们“慢在哪里”

墙钟时间是从某个起点到终点经过的现实时间。例如，题目二正式计分时间是客户机输出
`BUILDSTORM_BEGIN` 后，到输出 `BUILDSTORM_COMPILE` 为止的时间。墙钟包含：

- 客户机真正执行的指令；
- QEMU 翻译和执行这些指令的时间；
- 宿主操作系统调度 QEMU 线程的时间；
- 宿主机温度、降频、休眠和其他进程造成的等待；
- 磁盘缓存、Docker 文件系统和日志输出造成的波动。

因此，墙钟适合回答“最终版本现实中是否更快”，却不能仅凭一次运行判断某个内核函数
是不是主瓶颈。本项目在同一版本、同一暖盘的本地短跑中观察过明显墙钟波动；若用这种
波动裁决几个百分点的修改，很容易把噪声误认为优化或回归。

### 1.2 内核日志只能记录事先想到的事情

内核探针适合回答状态和因果问题，例如：

- 一个任务为什么睡眠、由谁唤醒；
- 一次页表更新是否发布后才发送 TLB shootdown；
- 块请求是否提交、完成或长期占据队列；
- 进程退出后线程组、地址空间和文件描述符是否完成回收。

但探针存在三个边界：

1. 没有设计计数器的事件不会自动出现；
2. 高频串口输出本身会改变调度和运行时间；
3. 看到某个事件很多，不等于它消耗的动态指令很多。

例如，一百万次极短检查可能不是主成本；十万次每次遍历一棵大树的操作反而可能占据
主要预算。仅有次数而没有单次成本，结论仍不完整。

### 1.3 插件回答的是“客户机究竟执行了多少工作”

QEMU TCG 插件在宿主侧观察客户机指令执行。它不需要在正式内核中加入打印，也不依赖
客户机有 `perf`。RyOS 插件记录：

- 每个 vCPU 的客户机动态指令预算；
- 内核态与用户态指令预算；
- 用户态陷入、内核态异常、系统调用和缺页分类；
- TLB、CSR、barrier、IPI、时钟和外部中断等体系结构事件；
- 热点基本块及其执行次数；
- `memcpy`、`memset`、`memmove` 的累计字节量和主要调用位置；
- 陷入到恢复之间的近似指令跨度；
- 精确 Phase2 阶段窗口内的上述指标。

这使“代码看起来复杂”变成可以检验的命题：若某条路径调用次数高、单次跨度大，并且在
完整阶段中占据显著指令比例，它才进入优化候选；否则归为微小收益或负收益。

---

## 2　名词与执行模型

### 2.1 宿主机、客户机和 QEMU

**宿主机（host）**是实际运行 Docker 与 QEMU 的计算机。**客户机（guest）**是 QEMU
模拟出的计算机，RyOS 和比赛程序都在客户机中运行。

QEMU 在本项目中承担两层工作：

1. 模拟 RISC-V64 或 LoongArch64 的 CPU、内存和 VirtIO 设备；
2. 把客户机机器指令翻译成宿主机能够执行的代码。

插件运行在 QEMU 进程内部，属于宿主侧观测工具。它不是 RyOS 内核模块，也不会随
`kernel-rv` 或 `kernel-la` 提交给官方环境。

### 2.2 TCG 与翻译块

**TCG（Tiny Code Generator，小型代码生成器）**是 QEMU 的动态二进制翻译器。QEMU
不会每次只翻译一条客户机指令，而是把连续的一段指令组织为
**TB（Translation Block，翻译块）**。

一个 TB 通常在控制流跳转、异常边界或需要重新翻译的位置结束。插件在 TB 第一次被翻译时
收到 `qemu_plugin_register_vcpu_tb_trans_cb` 回调，可以读取：

- TB 的客户机起始虚拟地址；
- TB 包含的客户机指令数；
- 每条指令的地址和机器码。

随后，插件可以给 TB 或某条指令安装执行回调。RyOS 的低开销总账主要在 TB 执行时把
“该 TB 的指令数”累加到对应 vCPU；只有需要读取寄存器或精确识别特殊指令的位置才安装
逐指令回调。

### 2.3 动态指令、静态指令和 TB budget

**静态指令**是 ELF 或内存中存在的一条机器指令。一个循环体可能只有十条静态指令，运行
一百万次后却产生一千万条**动态指令**。

默认插件输出的 `budget` 是 TB 执行次数乘以 TB 内静态指令数得到的动态工作量预算。它有
很低的相对开销，适合同工作量 A/B。若异常在 TB 中间打断执行，TB budget 可能包含少量
尚未退休的尾部指令，因此它不是硬件性能计数器意义上的精确 retired instruction。

LoongArch 插件的 `instructions` 和 `full` 档位可以打开逐指令退休计数，并输出：

```text
PHASE1_RETIRED_EXACT total=... kernel=... tb_budget_ratio=...
```

这里的 `tb_budget_ratio` 用来校准低开销预算。正式长跑优先使用低开销模式；只有边界短、
需要验证预算偏差时才打开逐指令模式。

### 2.4 vCPU

**vCPU（virtual CPU，虚拟处理器）**是 QEMU 暴露给客户机的一个处理器执行单元。
`-smp 8` 创建八个 vCPU。插件为每个 vCPU 保存独立计数器，原因包括：

- 避免所有核心每执行一个 TB 都争用同一个全局锁；
- 观察负载是否集中在一个核心；
- 检查用户/内核指令、WFI、异常和 TLB 操作是否严重失衡。

最终总量是各 vCPU 之和。若总量正确但一个 vCPU 承担绝大多数内核指令，问题更可能是
负载分配、在线 CPU 识别或串行临界区，而不是“总工作太多”。

### 2.5 PC、ELF 和符号化

**PC（Program Counter，程序计数器）**是正在执行指令的地址。插件直接看到 PC，却不会
天然知道它属于哪个 Rust 函数。

**ELF（Executable and Linkable Format，可执行与可链接格式）**保存机器码与符号表。
**符号化（symbolization）**把插件记录的 PC 与配对 ELF 的符号范围对照，得到函数名和
基本块归属。

配对关系必须严格：

```text
被 QEMU 启动的 kernel == 用来符号化的 ELF 对应的同一次构建
```

若拿旧 ELF 解释新内核，地址仍可能落入某个合法函数，但函数名是错误的，这比直接失败
更危险。工具因此保存 kernel、ELF、插件源码、插件二进制和镜像的 SHA-256。

### 2.6 trap、exception、interrupt 与 syscall

**trap（陷入）**是处理器从当前控制流转入内核异常入口的统称。

- **exception（异常）**由当前执行的指令同步触发，例如系统调用、非法指令和缺页；
- **interrupt（中断）**由外部或定时事件异步触发，例如时钟、IPI 和 VirtIO 中断；
- **syscall（系统调用）**是用户程序主动执行特定指令，请求内核服务；
- **page fault（缺页异常）**表示当前地址翻译或访问权限不能直接满足访问。

RISC-V 通过 `scause` 区分来源；LoongArch 通过 ESTAT 中的 ECODE/IS 等字段区分。插件不能
把所有 trap 混成一个数字，否则系统调用、普通页错误、TLB refill 和中断成本无法归因。

### 2.7 TLB、ASID 与 shootdown

**TLB（Translation Lookaside Buffer，地址转换后备缓冲）**缓存虚拟地址到物理地址的
页表翻译。**ASID（Address Space Identifier，地址空间标识符）**让不同地址空间的 TLB
项可以同时存在。

当内核修改已经可能被其他核心缓存的页表项时，需要使相关 TLB 项失效；跨核心失效通常
需要 IPI，这一过程称为 **TLB shootdown**。插件统计 `sfence.vma`、`invtlb`、页表相关
CSR 写和 IPI，目标不是鼓励删除同步，而是区分：

- 新建从未可见的映射；
- 权限降低；
- unmap；
- ASID 退休；
- 本地失效与远端失效。

正确优化必须先证明哪一类操作占据主要动态成本，再在该类语义允许的范围内减少工作。

---

## 3　目录结构

```text
tools/qemu-plugin/
├── README.md
├── ryos-qemu-profile.sh
├── plugins/
│   ├── rv64_overview.c
│   ├── rv64_syscall_cost.c
│   └── loongarch64_profiler.c
└── internal/
    ├── build-rv64-plugins.sh
    ├── run-rv64-phase2.sh
    ├── build-loongarch64-plugin.sh
    ├── run-loongarch64-phase2.sh
    ├── prepare-loongarch64-warm.sh
    ├── analyze-loongarch64.py
    ├── compare-loongarch64.py
    ├── guest-phase1-warm.sh
    ├── guest-skip-cagent.sh
    ├── guest-phase2-boundary-calibration.sh
    ├── patch-phase2-command.sh
    └── patch-incremental-cache.sh
```

只有 `ryos-qemu-profile.sh` 是公共入口。`internal/` 中的脚本是实现组件，其参数和文件名
可以随工具内部重构；自动化和人工复现实验应调用统一入口。

---

## 4　两条观测轴：内核变体与插件档位

最新迭代不再把 `quiet`、`perfdiag` 与插件档位混为同一个概念。

### 4.1 内核变体

| 变体 | 客户机内核 | 用途 |
|---|---|---|
| `quiet` | 不编译性能诊断探针，不输出诊断日志 | 静默墙钟；也可加载 QEMU 插件，得到最接近正式内核的动态工作量 |
| `perfdiag` | 编译聚合式专项探针，串口只输出周期报告 | 把插件热点进一步拆成等待、执行、成功、失败、回退和在途生命周期 |

同一插件分别配合 quiet 与 perfdiag，形成“插件 + 无探针”和“插件 + 深探针”的互证。探针版本更慢是允许的；它的墙钟不与生产内核比较，只检查事件分类能否解释 quiet 插件看到的主要预算。

统一入口中的历史 `--profile quiet|perfdiag` 仍表示 RV 运行模式，保留用于旧记录复现。新脚本和新记录必须同时写明 `kernel_variant` 与 `plugin_profile`，避免歧义。

### 4.2 插件档位

| plugin profile | 用途 | RV | LA | 典型开销 |
|---|---|---:|---:|---|
| `summary` | vCPU、用户/内核指令、trap、syscall、特权指令总账 | 支持 | 支持 | 低 |
| `hotspot` | 基本块、函数与调用点热点 | 支持 | 支持 | 中 |
| `syscall-cost` | 陷入到恢复的逐 syscall 指令跨度 | 支持 | 生命周期统计内含 | 中 |
| `lifecycle` | trap 入口、分类、恢复和闭合关系 | 支持 | 支持完整分类 | 中 |
| `instructions` | 精确逐指令类别与退休计数 | 不提供 | 支持 | 高 |
| `full` | 当前架构全部可用指标 | 支持 | 支持 | 最高 |

选择原则：

1. 用 `summary` 扫描总预算、vCPU 失衡和异常规模；
2. 用 `hotspot` 将主要预算落到函数和基本块；
3. 针对已知成本链打开 `syscall-cost`、`lifecycle` 或专项字段，而不是无限扩大通用插件；
4. 只有校准 TB budget 或区分特殊指令时才使用 `instructions`；
5. `full` 用于阶段性总账和最终取证，不作为每次改动后的默认长跑。

A/B 两侧必须使用相同内核变体、插件档位和参数。不能把 `summary` 与 `full` 的墙钟或指令数直接比较，也不能把 perfdiag 增加的探针工作量归咎于候选实现。

---

## 5　插件如何工作

### 5.1 安装阶段

QEMU 加载 `.so` 后调用：

```c
qemu_plugin_install(...)
```

插件在这里解析 `-plugin file.so,key=value,...` 参数，注册：

- vCPU 初始化回调；
- TB 翻译回调；
- QEMU 退出回调。

若必要地址缺失、地址未按指令宽度对齐、函数范围顺序错误或寄存器不存在，LoongArch 插件
直接返回失败，不以零值继续运行。错误地址产生的“完整统计”没有任何意义。

### 5.2 vCPU 初始化与寄存器句柄

插件通过 QEMU API 查找体系结构寄存器。例如 RISC-V 插件读取：

- `a7`：系统调用号；
- `scause`：trap 原因；
- `ra`：返回地址，用于近似调用位置；
- `a2`：内存原语的长度参数。

LoongArch 的比赛 QEMU 没有把 ESTAT 直接暴露为插件寄存器。构建器因此反汇编
`get_trap_type`，要求其中只存在一条读取 ESTAT 的 `csrrd $rN, 5`，然后把下一条指令地址
和编译器实际选择的寄存器号传给插件。这样不会把某个 ABI 临时寄存器写死在源码中。

### 5.3 TB 翻译与执行

TB 翻译回调只在翻译发生时执行。插件为每个 TB 保存：

- 起始 PC；
- 指令数量；
- 是否属于内核地址范围；
- 该 TB 的累计执行预算。

TB 执行回调位于热路径，因此只做无锁或每 vCPU 的整数累加。热点表在退出时排序，不在每次
执行时排序。需要共享哈希表的少数数据使用短锁；高频总账避免全局互斥。

### 5.4 精确地址钩子

trap 入口、`__restore`、`memcpy` 和 TLB refill 等函数地址来自测量 ELF，而不是人工复制
历史地址。构建器还检查：

- 必需符号恰好存在；
- 入口和结束标记形成正长度范围；
- 范围包含的指令数不超过插件静态容量；
- `fault_around_cached_file` 的反汇编满足候选预期；
- `invtlb` 与 `dbar` 操作数没有超出已分类集合。

这些检查把“插件是否测到了目标代码”放在长跑之前，而不是运行数小时后再猜。

### 5.5 退出落盘

统计汇总由 QEMU 的退出回调输出。因此，强制 `SIGKILL` 可能丢失最终数据。运行器停止异常
长跑时按以下顺序处理：

1. 保存停止前日志快照；
2. 向精确容器发送 `SIGINT`；
3. 等待 QEMU 执行退出回调；
4. 再保存完整日志与容器元数据；
5. 只有超时未退出才升级为 `SIGTERM` 或强制终止。

插件没有结束总账时，该轮不能用于 A/B。

---

## 6　Phase2 精确阶段边界

### 6.1 为什么不能从 QEMU 启动就开始计数

当前最新公开 IMG 的一次完整启动包含固件、内核初始化、CAgent、untimed 工具链/Minibuild/
`tg-xtask` 环境确认、Phase2、嵌套产物启动和关机；446 个边界前工具已经存在，不再现场
重建。题目二只把正式 ArceOS 构建的 `elapsed_s` 用于计分。若插件从 QEMU 启动一直计到
退出，前置检查与 Phase2 仍会混合，某个只优化 Phase2 的修改可能被前置工作淹没。旧日志
中的 Phase1/`N/446` 只用于复核早期镜像时代的开发过程。

### 6.2 边界协议

正式构建脚本向标准输出写出：

```text
BUILDSTORM_BEGIN mode=multi
BUILDSTORM_COMPILE mode=multi ok=true ...
```

LoongArch 插件在用户态进入 `write` 系统调用、内核尚未消费缓冲区时读取：

- 文件描述符；
- 用户缓冲区地址；
- 写入长度；
- 用户缓冲区内容。

只接受 `fd=1`、长度不超过 512 字节且包含完整合法行的写入。插件不会在 QEMU 串口文本中
搜索模糊子串，因为并行输出可能分片、混行或出现看似相同的普通日志。

### 6.3 为什么要做 false-positive 校准

`guest-phase2-boundary-calibration.sh` 会在正式长跑前执行秒级校准，主动输出：

- 合法 BEGIN；
- 包含相同单词但格式不合法的 lookalike；
- 合法成功 END；
- 与标记无关的普通输出。

运行器要求：

```text
begin=1 end=1 success=1 failure=0
lookalikes>0 read_failures=0
started=1 completed=1
```

只有校准闭合后才允许启动正式 Phase2。这样可以在几秒内发现错误的系统调用号、寄存器、
地址空间读取或字符串规则。

### 6.4 boundary skew

阶段开启和关闭发生在某个 vCPU 的一次系统调用入口。其他 vCPU 可能恰好正在执行 TB。
插件输出 `boundary_skew` 和多组分类闭合关系，用来量化边界切换附近无法完全原子化的少量
偏差。A/B 使用相同边界协议时，这种偏差应远小于候选带来的主要变化。

### 6.5 长跑前的自校验

一次完整 Phase2 可能持续数小时，因此脚本必须在启动前和退出后分别自证数据可用。

长跑前检查：

1. Shell/Python/插件源码能通过静态检查和实际编译；
2. kernel 与符号 ELF 来自同一次干净构建，哈希已经冻结；
3. 官方压缩 IMG、只读母盘和运行克隆身份可追溯；
4. 架构、内存、vCPU、VirtIO 拓扑和 QEMU 插件参数已经落入 `run.meta`；
5. 短校准只能识别一次合法 BEGIN 和一次合法 END，lookalike 不得开启窗口；
6. 专项地址来自当前 ELF，反汇编形态与插件假设一致；
7. 容器名、输出目录和控制器状态唯一，禁止重复启动。

退出后检查：

- `started=1`、`completed=1`、`success=1`、`failure=0`；
- QEMU 正常执行退出回调，插件总账存在；
- trap、syscall、TLB、缺页和专项生命周期的 `inflight=0` 或有可解释的边界偏差；
- BuildStorm 成功标记、产物大小、容器退出码和 Panic 扫描闭合；
- 原始日志、资源采样、插件参数、源码快照与离线分析同时落盘。

任何一项失败都把该轮标为“观测失败”，而不是拿不完整数字继续推断。

### 6.6 当前四象限探照流程

2026-08-01 的双架构分析把运行组织为四个象限：

```text
RV quiet + plugin
LA quiet + plugin
RV perfdiag + same plugin profile
LA perfdiag + same plugin profile
```

quiet 两轮提供真实主线内核的跨架构总账；perfdiag 两轮用聚合探针拆分插件发现的主要成本链。执行顺序由单一控制器串行推进，上一架构成功后才启动下一架构，避免两个重型 TCG 任务争用宿主 CPU。每轮都保存完整日志和开始/结束时间。

这一流程随后演化为“广度 + 深度”专项探照：广度层覆盖 write64 的 fd/尺寸/返回值与成本、缺页局部性、mmap/mprotect、futex、clone/exec/wait、调度、内存原语以及 LA TLB 指令；深度层为占据主要预算的链条补齐入口、分支、成功、失败、回退、唤醒、回执和退出。只有闭合的完整生命周期才可以支持代码修改。

---

## 7　准备环境

### 7.1 必需软件与当前公开盘

- Docker；
- `zhouzhouyi/os-contest:20260510` 镜像；
- 支持 QEMU plugin API 的镜像内 QEMU；
- Python 3；
- 足够保存一个官方母盘克隆和运行日志的磁盘空间。

所有 QEMU 运行都在 Docker 中完成。宿主机只负责脚本、文件克隆、容器控制和结果归档。

当前双架构公开压缩盘为：

```text
/Users/chen/Desktop/2026OSImage-Pub/2026OSImage-Pub/sdcard-rv-pub.img.gz
/Users/chen/Desktop/2026OSImage-Pub/2026OSImage-Pub/sdcard-la-pub.img.gz
```

它们已经包含 `tg-xtask` 等边界前工具。当前性能测量直接从官方盘的不可变解压母盘派生克隆，进入正式 ArceOS 构建；不得再在旧半成品暖盘上补建。以上是本机归档位置，复现者可换成自己的绝对路径，但必须记录文件 SHA-256。

### 7.2 固定 Docker 镜像

```bash
docker pull --platform linux/amd64 zhouzhouyi/os-contest:20260510
docker image inspect zhouzhouyi/os-contest:20260510 --format '{{.Id}}'
```

历史正式插件链记录的镜像 ID 为：

```text
sha256:85dec949df7cef41fd03d30c6ad69f952204540e18d2c62bced9d2e262fef12d
```

若镜像 ID 不同，应把新 ID 写入运行元数据，不能仍声称与历史 A/B 完全同源。

### 7.3 产物目录约定

RV quiet 产物目录包含：

```text
kernel-rv-quiet
os-rv-quiet.elf
```

RV perfdiag 产物目录包含：

```text
kernel-rv-perfdiag
os-rv-perfdiag.elf
```

LA 产物目录包含：

```text
kernel-la
os-la.elf
```

LA 构建器要求 `kernel-la` 与 `os-la.elf` 是同一份未剥离构建产物；当前工程复制后二者应
字节一致。若工程以后把启动二进制和符号 ELF 分离，应改为保存共同 build ID，而不是删除
身份检查。

---

## 8　统一入口

### 8.1 静态检查

```bash
./tools/qemu-plugin/ryos-qemu-profile.sh check --arch all
```

检查内容：

- 所有 Shell 脚本通过 `bash -n`；
- Python 分析器能被 AST 解析；
- 三份插件 C 源码存在；
- 统一入口的参数解析未依赖某个本地绝对路径。

静态检查不会启动 QEMU，也不证明插件能与当前 Docker 头文件编译。插件构建属于下一层
预检。

### 8.2 只构建 RV 插件

```bash
./tools/qemu-plugin/ryos-qemu-profile.sh build \
  --arch rv64 \
  --output /path/to/plugin-build-rv
```

输出：

```text
rv64_overview.c
rv64_overview.so
rv64_syscall_cost.c
rv64_syscall_cost.so
plugin-build.log
SHA256SUMS.plugin
```

### 8.3 构建 LA 插件并解析当前内核

```bash
./tools/qemu-plugin/ryos-qemu-profile.sh build \
  --arch loongarch64 \
  --profile summary \
  --artifacts /path/to/la-artifacts \
  --fault-around op5 \
  --output /path/to/plugin-build-la
```

LA 构建不仅生成 `.so`，还反汇编当前 ELF、解析 trap/TLB/memops 地址、验证地址范围和
`fault-around` 静态语义，最终生成 `plugin.args`。`--fault-around` 是对候选机器码的预期：

- `op5`：成功路径包含按 ASID+VA 的失效；
- `none`：候选成功路径不做远端失效；
- `single`：真正单核构建编译掉远端 shootdown；
- `op4`：保留的历史候选口径。

预期与反汇编不一致时构建器失败，防止拿错误二进制做长跑。

### 8.4 历史 LA Phase1 暖盘生产器

```bash
RUN_ID=la-warm-review \
RYOS_LOG_ROOT=/path/to/runs \
./tools/qemu-plugin/ryos-qemu-profile.sh prepare-warm \
  --arch loongarch64 \
  --image /path/to/sdcard-la-pub.img.gz \
  --artifacts /path/to/la-artifacts
```

该入口用于复核旧盘时代的历史实验。当前仓库保留的是经过完整 smoke 验证的 LA clean-room 暖盘生产器。它从公开压缩原件重新
解压，不在半成品暖盘上“补编译”。完成后：

1. 停止生产暖盘的 QEMU；
2. 从候选盘创建独立 smoke 克隆；
3. 验证 `PHASE1_WARM_REUSE compiling=0`；
4. 验证 `cargo xtask` 可以执行；
5. 验证进入真实 `axbuild`；
6. 删除 smoke 克隆；
7. 把母盘设为只读并记录 SHA-256。

RV 的历史暖盘生产过程仍保存在所有迭代日志中，但尚未提升为这一 clean-room 生产器的双架构
实现。统一入口因此不会伪装支持 `prepare-warm --arch rv64`；RV `run` 接收已经认证的只读
暖盘。功能矩阵明确拒绝未实现组合，比静默走另一套旧脚本更安全。

### 8.5 RV Phase2 测量（统一入口兼容流程）

```bash
RUN_ID=rv-phase2-summary \
RYOS_LOG_ROOT=/path/to/runs \
./tools/qemu-plugin/ryos-qemu-profile.sh run \
  --arch rv64 \
  --stage phase2 \
  --profile summary \
  --image /path/to/sdcard-rv-PHASE1-WARM.img \
  --artifacts /path/to/rv-artifacts \
  --memory 16G \
  --smp 8
```

可把 `summary` 换为 `hotspot`、`syscall-cost`、`lifecycle` 或 `full`。运行器每次都在输出
目录中重新编译并冻结插件源码与 `.so`，解析当前 ELF 地址，再克隆已认证的历史暖盘。

历史 RV 插件是第一代全运行总账：它验证暖盘没有重建 host tool，但计数窗口仍包含少量
启动和关闭工作。它非常适合发现数量级热点；若裁决很小的 Phase2 差异，应采用 LA 插件
已经实现的精确 write-boundary 思路扩展 RV，而不能隐瞒边界差异。

### 8.6 LA Phase2 测量（统一入口兼容流程）

```bash
RUN_ID=la-phase2-summary \
RYOS_LOG_ROOT=/path/to/runs \
./tools/qemu-plugin/ryos-qemu-profile.sh run \
  --arch loongarch64 \
  --stage phase2 \
  --profile summary \
  --image /path/to/sdcard-la-PHASE1-WARM.img \
  --source-image /path/to/sdcard-la-pub.img.gz \
  --artifacts /path/to/la-artifacts \
  --fault-around op5 \
  --memory 16G \
  --smp 8
```

这条兼容示例复现历史 `16G/8 vCPU` 运行器。当前跨架构插件比较统一使用 `12G/8 vCPU`；官方或单核/4 核/8 核静默基线必须按该轮元数据显式指定，不能依赖脚本旧默认值。需要复核官方 LA12 拓扑时显式指定：

```bash
--memory 36G --smp 12
```

LA 运行器先做边界校准，再做完整 Phase2，随后从完整运行后的 checkpoint 构造增量控制。
增量控制估计 Cargo freshness、shell 尾部和非构建固定成本的上界。若增量控制达到完整窗口
的 2% 以上，脚本拒绝直接把完整总量全部归因于构建。

### 8.7 候选复用同一历史暖盘

基线必须使用生产暖盘时的 kernel/ELF。候选为了同源 A/B 可以复用同一个只读暖盘，但需
显式授权并命名候选：

```bash
./tools/qemu-plugin/ryos-qemu-profile.sh run \
  --arch loongarch64 \
  --stage phase2 \
  --profile summary \
  --image /path/to/sdcard-la-PHASE1-WARM.img \
  --source-image /path/to/sdcard-la-pub.img.gz \
  --artifacts /path/to/candidate-artifacts \
  --candidate-id fault-around-none \
  --allow-warm-kernel-mismatch
```

没有 `--candidate-id` 时，工具拒绝内核身份不匹配的运行。这个开关不是忽略错误，而是把
“候选有意更换内核、暖盘保持不变”写入可审计元数据。该历史 A/B 不能与当前公开 IMG
结果混算；当前公开 IMG 的静默伸缩使用 `tools/core-scaling/`，插件原始轮次则按其各自
`run.meta` 中记录的入口和母盘身份复核。

---

## 9　读懂输出

### 9.1 每 vCPU 指令

典型 RV 输出：

```text
vcpu 0: insn=... kern=... trapU=... trapK=... satpW=... sfence=... wfi=...
TOTAL : insn=... kern=... (...%) trapU=... trapK=...
```

- `insn`：该 vCPU 的动态指令预算；
- `kern`：其中处于内核地址范围的预算；
- `trapU`：从用户态进入内核的次数；
- `trapK`：内核态发生异常或中断的次数；
- `satpW`：RISC-V 地址空间控制寄存器写次数；
- `sfence`：RISC-V TLB fence 次数；
- `wfi`：执行 wait-for-interrupt 的次数。

`kern/insn` 高只说明客户机工作中内核占比高。它可能来自正常的系统调用/缺页，也可能来自
过多调度、页表遍历或空轮询，必须继续看 trap 分类和热点函数。

### 9.2 trap 与 syscall 直方图

插件输出 syscall 号和次数。系统调用号应按目标架构 Linux ABI 解释，而不是按宿主机 ABI。
例如 RISC-V64 的 `write` 是 64。直方图的用途是发现工作量形状：

- `futex` 很多：并发等待/唤醒密集；
- `mmap/munmap/mprotect` 很多：VM 与 TLB 路径重要；
- `read/write` 很多：文件、管道或网络路径重要；
- `clone/exec/wait4` 很多：进程生命周期成本重要。

次数不是优化结论。还需结合每次跨度与函数热点。

### 9.3 逐 syscall 成本

RV `syscall-cost` 在用户 trap 入口记录当前 vCPU 的内核指令计数，在 `__restore` 结算差值。
对 `getpid`、`lseek` 等不阻塞调用，差值接近同步成本；对可能 `await` 的异步系统调用，期间
同一 vCPU 可能运行其他任务，因此差值是“陷入到返回期间流逝的内核工作”，属于上界。

不能把异步阻塞调用的跨度写成该函数自身独占指令。正确做法是：

1. 用跨度找出值得怀疑的类别；
2. 用基本块/函数热点确认代码落点；
3. 用内核生命周期探针区分等待、被调度和实际执行；
4. 用同工作量 A/B 裁决修改。

### 9.4 热点基本块

基本块表给出 PC、块内指令数、执行次数和动态预算。离线分析器按 ELF 符号范围聚合为函数。
一个函数大可能只是静态代码多；一个很小的基本块执行十亿次才是真正动态热点。

热点表应至少同时看：

- 占内核指令比例；
- 调用/执行次数；
- 单次平均成本；
- 是否属于同一上层成本链；
- 候选能消除多少，而不是函数总量有多少。

### 9.5 memops

`MEMCPY/MEMSET/MEMMOVE` 记录累计字节量及主要返回地址。字节量大不等于实现一定慢，但它
告诉我们该原语值得反汇编和回退 A/B。RyOS 的手写内存原语就是通过：

- 插件字节量；
- 基本块热点；
- 反汇编；
- 回退到 compiler builtins 的 A/B；
- 对齐、尾部和重叠语义测试

共同确认，而不是只因“汇编通常更快”进入主线。

### 9.6 LA 阶段闭合

有效的正式窗口至少满足：

```text
started=1 completed=1
begin=1 end=1 success=1 failure=0
read_failures=0
phase-user-accounting entry ≈ classified
phase-kernel-accounting entry ≈ handler ≈ classified
phase-tlb-lifecycle inflight=0
```

`≈` 不是允许任意误差；具体差值由 `boundary_skew` 给出，并应只来自阶段切换附近。若
inflight 非零、分类明显不闭合或结束标记缺失，该轮首先是观测链失败，不能拿数值优化内核。

---

## 10　A/B 实验纪律

### 10.1 必须固定的变量

基线 A 与候选 B 必须具有：

- 相同架构；
- 相同 `--memory` 与 `--smp`；
- 同一只读官方母盘（或明确标注的历史暖盘）派生的独立克隆；
- 相同阶段边界；
- 相同 profile 和插件源码；
- 各自正确配对的 kernel/ELF；
- 相同 Docker 镜像；
- 相同停止条件；
- 都没有 panic、宿主睡眠或中途人工干预。

### 10.2 插件指令 A/B

设基线动态指令为 `I_A`，候选为 `I_B`：

```text
指令下降比例 = (I_A - I_B) / I_A × 100%
```

内核指令、trap、TLB 操作和热点成本链分别计算。总指令下降但内核指令上升，可能表示用户态
工作量不同；内核指令下降但完成事件数不同，也不是有效优化。

### 10.3 墙钟 A/B

插件回调显著降低 QEMU 速度，因此：

```text
插件运行墙钟 != 生产性能
```

插件负责证明机制和工作量；最终 quiet 模式或官方环境负责证明现实时间。不能把插件版本比
quiet 版本慢称为内核回归。

双架构 1/4/8 核 quiet 墙钟使用独立的
[`tools/core-scaling/`](../core-scaling/README.md) 入口。该工具不加载本插件，同时保存完整
串口、实验身份和 QEMU 容器当前实际内存时间序列，避免把 `-m` 配置值或历史峰值误作
运行期间的内存变化。

### 10.4 正 A/B、负 A/B 与微小收益

- **正 A/B**：同工作量下主要指令链和最终墙钟均按预期下降，保留修改；
- **负 A/B**：动态工作量显著增加或正确性失败，回退修改并保留反例；
- **微小收益**：变化不足以覆盖噪声、复杂度和回归风险，不进入正式代码。

RyOS 的 LA Phase1 曾出现本地墙钟看似可接受、插件却显示内核指令由约 254B 增至 403B 的
候选。该候选被作为负 A/B 回退。插件的价值不仅是寻找优化，也包括阻止错误优化留在主线。

### 10.5 批量落地与回归归因

对已经由同一轮数据锁定、彼此语义边界清楚的候选，RyOS 采用批量落地后统一 A/B，而不是每改一行就跑数小时：

1. 静态审查确认每项优化的 Linux 语义、锁序、内存序和架构边界；
2. 把同一批高收益候选一次落地，保存源码备份与逐项清单；
3. 运行带自校验的双架构插件/探针，确认总预算、主要成本链和正确性闭合；
4. 若总结果回归，按插件中已经细分的独立生命周期定位到具体候选；
5. 回退负收益项，保留正收益项，再做短边界复核；
6. 最后才运行静默完整题目一、题目二和官方环境。

这种批量方式的前提是观测字段足够细，能够把各候选的动态影响分开。若插件只给一个总指令数，批量修改后便无法归因，此时必须先完善探照脚本，不能用猜测回退代码。

---

## 11　失败判定与常见问题

### 11.1 插件没有最终输出

检查：

1. QEMU 是否被 `SIGKILL`；
2. 容器是否仍在运行；
3. 是否只有停止前 snapshot，没有停止后的完整日志；
4. `qemu_plugin_register_atexit_cb` 是否被注册；
5. 插件 `.so` 是否真的加载。

没有退出总账的长跑不能靠中间日志补成有效结果。

### 11.2 热点函数名明显错误

检查 kernel/ELF SHA-256、符号地址和架构工具链。不要手工移动一个旧 `os.elf` 到新运行
目录。LA 构建器会冻结 `plugin-symbols.all`、demangled 和 sizes 三份符号表。

### 11.3 Phase2 开始了但插件显示 `started=0`

检查：

- `autowrite=1` 是否进入 `plugin.args`；
- 用户态 `write` 系统调用号是否正确；
- BEGIN 是否由一次短 `write` 完整输出；
- fd 是否为 1；
- `qemu_plugin_read_memory_vaddr` 是否读取失败；
- 边界校准是否真正执行。

不得直接删除校准继续长跑。

### 11.4 计数不闭合

先区分：

- 真正生命周期未结束；
- 边界切换时已有事件在途；
- 插件漏掉独立异常入口；
- 架构把 TLB refill 走到非普通 trap 路径；
- 地址钩子落在函数错误位置。

LA 插件分别观察普通用户 trap、普通内核 trap、用户读写异常、TLB refill 和 refill break，
就是因为把它们混在一起会得到无法解释的总数。

### 11.5 插件运行“很慢”

这是预期现象，尤其是 `instructions/full`。减少测量成本的方法是：

- 先用 `summary`；
- 只对确认过的阶段开启窗口；
- 基本块计数代替逐指令回调；
- 分离 overview 与 syscall-cost；
- 用短边界校准逐指令/TB budget 比例。

降低观测成本不能以删掉分类闭合检查为代价。

### 11.6 暖盘被污染

所有运行必须克隆只读母盘。若直接启动母盘，Cargo、ext4 journal 和构建缓存会改变它，下一轮
不再是同输入。脚本优先使用 reflink/clone，失败时退回普通复制。母盘哈希在运行前验证。

---

## 12　如何扩展一个新指标

加入指标前依次回答：

1. 它对应哪个可执行事件，而不是哪个模糊现象？
2. 需要 TB 回调、指令回调、内存回调还是寄存器读取？
3. 是否能用每 vCPU 计数器避免共享锁？
4. 它的开始和结束是否都能观测？
5. 成功、失败、取消和异常退出是否分别分类？
6. 能否写出闭合关系？
7. 长跑前用什么秒级 workload 验证？
8. 回调开销会不会超过被测事件本身？

### 12.1 推荐的指标生命周期

以一次页表失效为例，不应只统计 `invtlb` 指令总数，而应区分：

```text
修改页表项
  → 发布内存序
  → 判断本地/远端目标
  → 发送请求
  → 远端执行失效
  → 回执
  → 原核心继续
```

插件适合统计机器指令、特殊操作和 trap；内核探针适合记录请求/回执状态。二者按同一个事件
ID 或阶段窗口对齐，才能判断“失效指令很多”究竟来自必要工作、重复请求还是等待协议。

### 12.2 新 profile 而不是新的一次性脚本

若新指标可以与现有插件共用地址解析和运行流程，应：

1. 给统一入口增加一个 profile 名称；
2. 把 profile 映射为插件参数；
3. 在同一运行器中增加对应的完成断言；
4. 更新本 README 的能力矩阵；
5. 保存一份短校准输出。

不要复制整份启动脚本再改两个 `grep`。这样会产生不同的镜像检查、退出路径和 QEMU 参数，
最终无法确认两轮差异来自内核还是脚本。

---

## 13　所有迭代日志与可复核结果

仓库日志索引位于 [`../../log/README.md`](../../log/README.md)。其中：

- `log/rv-phase2-baseline/` 保存 RV 完整插件总账、符号和运行元数据；
- `log/la-phase2-baseline/` 保存 LA Phase2 基线原始输出与符号化表；
- `log/la-phase2-candidate/` 保存候选同边界结果；
- `log/historical-ab/` 保存静默与插件正负 A/B；
- `log/timeline/raw/` 保存从近十小时运行到首轮数量级优化的关键原始日志；
- `log/official/` 保存已提交的官方双架构结果与官方 Linux 基线快照。

完整本地档案继续保存在 `/Users/chen/Desktop/工作空间/测试日志/`，最新官方权威输出保存在 `/Users/chen/Desktop/工作空间/官方输出/`。仓库受 50 MiB 提交限制，只提交能够复核结论的文本原件、运行身份、派生表和索引；大型 IMG、ELF、插件二进制和重复输出不进入 Git。

典型 RV 完整总账：

```text
guest instructions = 1,220,006,900,454
kernel instructions = 269,336,296,463
kernel share = 22.1%
user traps = 9,709,824
syscalls = 3,020,106
page faults = 4,126,578
timer interrupts = 2,489,922
```

这些数值用于确定预算位置，不直接等同于最终官方时间。最终静默结果由官方输出独立确认。

---

## 14　提交与复现清单

一次可以进入评审材料的插件实验至少保存：

- [ ] 源码 commit 与工作树差异；
- [ ] kernel 和 ELF SHA-256；
- [ ] 插件源码和 `.so` SHA-256；
- [ ] Docker 镜像 ID；
- [ ] 公开镜像、只读母盘、历史暖盘（若使用）和运行克隆关系；
- [ ] 完整 QEMU 命令；
- [ ] 架构、内存、vCPU 和第二磁盘状态；
- [ ] profile 与全部插件参数；
- [ ] BEGIN/END 闭合；
- [ ] 每 vCPU 与总和闭合；
- [ ] trap/TLB 生命周期闭合；
- [ ] Panic、退出码和构建产物检查；
- [ ] 原始日志、离线分析表和比较结论；
- [ ] 插件运行与 quiet/官方墙钟严格分开。

仓库每次提交文件总量必须小于 GitLab 的 50 MiB 限制。插件源码、脚本和文本证据通常远低于
这一上限；IMG、kernel、ELF、`.so`、容器导出和 Cargo 构建缓存不提交。提交前使用：

```bash
git diff --cached --numstat
git diff --cached --stat
```

并检查暂存对象实际大小。若证据确需分批，按“工具与文档”“RV 证据”“LA 证据”拆成可独立
理解的提交，不能拆断同一份文件或遗漏索引。

---

## 15　方法边界

QEMU 插件非常重要，但它不是唯一裁决者：

- 插件证明动态工作量和热点分布；
- 内核探针证明状态、并发与生命周期；
- 静默完整运行证明功能闭合和现实墙钟；
- 官方环境证明最终评分条件下的结果。

四者发生冲突时，先检查边界、输入、二进制身份与观测开销。不能为了维护某个预期结论而
挑选其中一个数字。RyOS 的优化流程最终形成的原则是：用插件找到主要预算，用探针解释机制，
用同工作量 A/B 接受或否决实现，再用静默官方等价运行确认现实收益。
