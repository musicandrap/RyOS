"""RyOS 技术文档 v2 的正文真源。

本文件只保存结构化内容。版式、编号和证据状态由 build.py 统一处理。
"""

TITLE = "RyOS：证据驱动的 Rust 异步多核内核设计与优化"
SUBTITLE = "面向 RISC-V64 与 LoongArch64 的设计、验证和性能演进"
AUTHOR = "这行代码有问题 · 烟台南山学院 · T202612332999758"
DATE = "2026 年 7 月 30 日 · 官方满分版"

ABSTRACT = (
    "RyOS 是采用 Rust 实现、面向 RISC-V64 与 LoongArch64 的异步多核操作系统内核。"
    "项目面对的核心工程问题并非单一功能点，而是如何在长时间、高并发、进程与地址空间频繁变化的"
    "真实构建负载中，同时守住 Linux 用户态语义、跨核内存一致性和可验证的性能收益。本文首先给出"
    "官方测评边界与最终满分结果，随后建立“静默运行裁决结果、内核探针闭合状态、QEMU 插件归因动态"
    "工作量”的三层证据体系，并据此解释 RyOS 在异步执行器、虚拟内存、进程生命周期、文件系统、"
    "网络和双架构硬件抽象层中的关键设计。一次同暖盘、静默、完整的 RISC-V64 Phase2 成对实验中，"
    "common3 批次将 191 个构建单元的耗时由 2735.28 s 降至 1924.05 s；该结果只用于证明批次整体"
    "收益，不被拆分为未经测量的单项贡献。2026 年 7 月 30 日官方复测中，RyOS 在 RISC-V64 与"
    " LoongArch64 上均完整通过 CAgent 和 BuildStorm，取得 758.2/758.2 分。最新日志记录 RV Phase1"
    " 49 min 44 s、Phase2 1494.10 s，LA Phase1 45 min 34 s、Phase2 1438.44 s。按组委会最新口径，"
    "只有 Phase2 正式构建计入评分；两架构分别较 Linux 最新 baseline 缩短 7.55% 与 27.54%。若把"
    "不计分的 446 工具预构建也纳入完整链路，RV、LA 分别缩短 12.59% 与 28.92%，双架构合计缩短"
    "2342.76 s（21.31%）。这组满分结果同时闭合了功能正确性、正式计分性能与完整构建链证据。"
)

CONTRIBUTIONS = [
    "实现面向 RISC-V64 与 LoongArch64 的异步多核内核，并支撑官方 CAgent 与 BuildStorm 所需的 glibc 用户态工作负载。",
    "建立静默运行、内核探针与 QEMU 插件组成的三层证据体系，明确每类观测的证明能力与失真边界。",
    "以生命周期事务、同步 TLB 击落和页缓存 single-flight 等协议修复并发状态失真，而不是以宽泛回退掩盖内部错误。",
    "形成从动态热点、短边界 A/B、批量落地到完整回归的优化方法，并将 RISC-V64 已验证机制按架构语义迁移至 LoongArch64。",
]


CHAPTERS = [
    {
        "title": "官方结果、问题边界与贡献",
        "intro": (
            "本章只陈述能够由官方日志、评分结果或固定实验元数据核验的事实。双架构分阶段耗时、"
            "完整链路、Linux 最新参考与官方满分结果均已闭合。"
        ),
        "sections": [
            {
                "title": "研究对象与真实工作负载",
                "blocks": [
                    ("p", "RyOS 的主要验证对象不是孤立的系统调用微基准，而是官方 CAgent 与 BuildStorm。前者覆盖 CPU、日期、阶乘、文件创建、目录、读写、搜索、空间统计、内核信息和网络十个功能点；后者在来宾系统中从零准备 Rust 构建工具，再由该工具构建 ArceOS。Cargo、rustc 与链接器形成高并发进程树，持续触发 fork/exec、mmap、COW、文件页缺页、futex、epoll、块 I/O、exit 与 wait。这种复合负载把“局部看似正确”的实现推入跨子系统交互，是本文选择它作为主线实验的原因。"),
                    ("p", "正式提交必须保持组委会设备拓扑和静默输出。RISC-V64 使用 virt 机器、virtio-mmio 块设备、16 GiB 内存和 8 个 vCPU；LoongArch64 使用 virtio PCI 设备、36 GiB 内存和 12 个 vCPU。平台外层总超时为 6250 s。第二块磁盘为可选项，性能基线不依赖非官方拓扑。"),
                    ("table", {
                        "caption": "决赛官方运行配置与最新计分 baseline",
                        "headers": ["架构", "内存", "vCPU", "平台总超时", "untimed 参考", "timed baseline"],
                        "rows": [
                            ["RISC-V64", "16 GiB", "8", "6250 s", "58 min 27 s", "1616.09 s"],
                            ["LoongArch64", "36 GiB", "12", "6250 s", "64 min 45 s", "1985.21 s"],
                        ],
                        "note": "tg-xtask 预构建为 untimed、不计分；正式 ArceOS 构建的 elapsed_s 才用于评分。"
                    }),
                ],
            },
            {
                "title": "官方满分结果",
                "blocks": [
                    ("p", "2026 年 7 月 30 日官方评测从 01:30:13.298837 运行至 02:48:42.164991。RyOS 在 RISC-V64 与 LoongArch64 上均完整通过：两架构 BuildStorm 各得 180.0 分、CAgent 各得 199.1 分，总分 758.2/758.2。BuildStorm 的 compile ok、compile time、env minibuild 与 env toolchain 四项全部得分；CAgent 的 CPU、日期、阶乘、文件创建、目录、读写、搜索、空间统计、内核信息和网络十项全部通过。该结果闭合了此前 LoongArch64 只完成编译主体、尚缺完整通过单据的证据空位。"),
                    ("table", {
                        "caption": "2026-07-30 官方满分成绩",
                        "headers": ["测试组", "RISC-V64", "LoongArch64", "合计", "通过状态"],
                        "rows": [
                            ["BuildStorm", "180.0 / 180.0", "180.0 / 180.0", "360.0 / 360.0", "双架构满分"],
                            ["CAgent", "199.1 / 199.1", "199.1 / 199.1", "398.2 / 398.2", "双架构 10/10"],
                            ["总分", "379.1 / 379.1", "379.1 / 379.1", "758.2 / 758.2", "满分"],
                        ],
                        "note": "证据：官方输出 Riscv输出 (17).txt、LoongArch输出 (18).txt，以及本次官方得分明细。"
                    }),
                    ("figure", "official_score_detail"),
                    ("figure", "official_rank"),
                    ("figure", "official_compare"),
                    ("table", {
                        "caption": "官方环境中的 BuildStorm 分阶段耗时与 timed 对比",
                        "headers": ["架构", "RyOS untimed", "参考 untimed", "RyOS timed", "新 baseline", "timed 差异"],
                        "rows": [
                            ["RISC-V64", "49 min 44 s", "58 min 27 s", "1494.10 s", "1616.09 s", "−121.99 s（−7.55%）"],
                            ["LoongArch64", "45 min 34 s", "64 min 45 s", "1438.44 s", "1985.21 s", "−546.77 s（−27.54%）"],
                        ],
                        "note": "性能排名只比较 timed 正式构建；untimed 预构建不计分，但决定能否在平台总超时内完成。RV 依据 Riscv输出 (17).txt 第 992、993–1223 行；LA 依据 LoongArch输出 (18).txt 第 940、941–1159 行。"
                    }),
                    ("figure", "full_chain_compare"),
                    ("table", {
                        "caption": "446 工具预构建与 ArceOS 正式构建的完整链路",
                        "headers": ["架构", "RyOS 完整链路", "Linux 完整链路", "RyOS − Linux", "结论"],
                        "rows": [
                            ["RISC-V64", "4478.10 s", "5123.09 s", "−644.99 s（−12.59%）", "两个阶段均领先"],
                            ["LoongArch64", "4172.44 s", "5870.21 s", "−1697.77 s（−28.92%）", "两个阶段均显著领先"],
                            ["双架构合计", "8650.54 s", "10993.30 s", "−2342.76 s（−21.31%）", "完整链路显著领先"],
                        ],
                        "note": "完整链路 = tg-xtask 预构建 + ArceOS 正式构建。RV：49 min 44 s + 1494.10 s；LA：45 min 34 s + 1438.44 s。Linux 最新参考分别为 58 min 27 s + 1616.09 s、64 min 45 s + 1985.21 s。"
                    }),
                    ("p", "446 工具阶段的最新结果改变了此前“RV 仅在计分段领先”的结论：RyOS 的 RV 预构建比 Linux 快 523 s（14.91%），LA 预构建快 1151 s（29.63%）；正式 ArceOS 构建又分别快 121.99 s（7.55%）与 546.77 s（27.54%）。因此，当前可复核结论已经升级为“两种架构、两个阶段均领先 Linux 最新参考”，且 LA 在完整链路上缩短 28.92%，表现最为显著。"),
                ],
            },
            {
                "title": "Phase1 与 Phase2 的工作量边界",
                "blocks": [
                    ("p", "BuildStorm 包含两个连续但性质不同的阶段。Phase1 从干净镜像准备 tg-xtask 及其约 446 个构建单元；Phase2 执行该工具，正式构建 ArceOS。评分输出中的 elapsed_s 从 BUILDSTORM_BEGIN 到 BUILDSTORM_COMPILE，主要覆盖 Phase2，而平台 6250 s 的外层限制从 QEMU 启动开始。因而 Phase1 即使不直接进入计分时间，也决定测试能否活着进入并完成 Phase2。"),
                    ("figure", "phase_flow"),
                    ("p", "为了研究 Phase2，本项目保存通过完整性认证的 Phase1 暖盘，并从同一只读母盘派生独立克隆。有效暖盘必须同时满足：Phase1 完整结束；重启后执行 Cargo 入口不触发重新编译；母盘哈希固定；每次实验使用独立克隆。曾出现 444/446 的半成品盘在烟雾验证中继续编译 signal-hook、rustls 和 network-interface；该盘被判定为不完整，不能作为性能基线。"),
                ],
            },
            {
                "title": "性能结论的统计边界",
                "blocks": [
                    ("p", "官方静默墙钟、本地静默 A/B、探针运行和插件运行分别回答不同问题。官方静默流程裁决最终完成度；同宿主、同暖盘的静默 A/B 只验证足够大的相对收益；内核探针用于证明状态机和生命周期闭合；QEMU 插件统计客体动态指令预算、陷入和热点基本块。本地 macOS、容器、跨架构 TCG 与宿主调度会显著改变墙钟，因此插件运行时间不能与静默运行时间直接比较。"),
                    ("callout", "结论纪律", "不同完成单元集合、不一致的 feature、被宿主睡眠打断的运行或被后续实验污染的磁盘，只能作为排查线索，不能进入正式性能比较。"),
                ],
            },
            {
                "title": "本文贡献与版本说明",
                "blocks": [
                    ("bullets", CONTRIBUTIONS),
                    ("p", "正文描述当前正式版本；历史实验分别绑定其内核、ELF、镜像和脚本。诊断产物与正式内核分开保存，性能数据只在运行实体和阶段边界一致时参与比较。"),
                ],
            },
        ],
    },
    {
        "title": "证据驱动的研究与优化方法",
        "intro": "本章给出 RyOS 最重要的方法论：先定义问题能够被什么证据回答，再决定是否修改代码。",
        "sections": [
            {
                "title": "为什么单次墙钟和普通日志不足以指导优化",
                "blocks": [
                    ("p", "“跑得慢”不是可行动的问题定义。串口进度能够说明任务仍在推进，却不能区分成本来自用户态编译器、系统调用、缺页、内存原语、调度、块设备还是 TLB 同步。宿主休眠、温控和并行任务又会改变 QEMU 获得的 CPU 时间；历史短跑中，同一内核的墙钟波动曾达到约 23%。因此单次墙钟只触发取证，不直接触发回退。"),
                    ("p", "普通日志也不是无损观测。高频格式化、串口输出和共享缓冲会改变调度、锁竞争与 TCG 工作量，甚至与用户态输出交错破坏测试语序。RyOS 的正式构建关闭诊断输出；诊断版只保留能够区分根因的有限事件，并把高频事实压缩为计数器、直方图或阶段末汇总。"),
                ],
            },
            {
                "title": "三层证据体系",
                "blocks": [
                    ("figure", "evidence_layers"),
                    ("table", {
                        "caption": "三类观测手段的证明能力与主要偏差",
                        "headers": ["手段", "最适合回答", "主要偏差", "本文用途"],
                        "rows": [
                            ["官方/本地静默运行", "是否完成、是否有大幅收益", "受宿主和 TCG 环境影响", "最终成绩与完整 A/B"],
                            ["内核探针、断言与 Panic", "状态为何失真、生命周期是否闭合", "输出与计数改变时序", "并发根因与不变量验证"],
                            ["QEMU 插件", "动态工作量在哪、是否真正下降", "TB 口径不等同硬件 retired 指令", "热点归因与短边界 A/B"],
                        ],
                        "note": "三层证据必须绑定同一提交、镜像与工作量边界；任一层都不能单独替代另外两层。"
                    }),
                    ("p", "插件位于宿主 QEMU 侧，不修改来宾内核代码，能够把用户态和内核地址范围、异常号、系统调用、缺页、TLB 事件、内存原语和热点 PC 分开统计。但插件回调会增加 TCG 开销，事件密度也会放大墙钟；因此本文称其为“低语义侵入的动态工作量观测”，不称为零开销或零扰动。"),
                ],
            },
            {
                "title": "插件的阶段划界与统计闭合",
                "blocks": [
                    ("p", "若从 QEMU 启动即累计指令，固件、题目一、工具准备和 ArceOS 构建会混在一个总数中。RyOS 的插件通过稳定 marker 精确开启和关闭 Phase1、Phase2 窗口，并在长跑前用短校准负载验证地址范围、异常号、退出落盘和异常结束路径。LoongArch64 的异常编号、软件 TLB refill 和嵌套 QEMU 行为不能直接照搬 RISC-V64 口径，必须分别反汇编和校准。"),
                    ("listing", {
                        "path": "测试脚本/qplugin/* · 阶段统计协议",
                        "lang": "Protocol",
                        "lines": [
                            "BOOT        -> counters disabled",
                            "PHASE_BEGIN -> reset counters; enable selected window",
                            "EVENT       -> classify by privilege, trap kind and PC range",
                            "PHASE_END   -> freeze counters; emit checksum and boundary",
                            "EXIT        -> atomically persist summary, even on failure",
                        ],
                        "caption": "插件阶段划界和退出落盘协议"
                    }),
                ],
            },
            {
                "title": "广域探针、因果探针与决定性 Panic",
                "blocks": [
                    ("p", "广域探针先回答“哪个子系统仍在推进”：trap、syscall、缺页、调度、I/O、内存和 TLB 各自只保留低频汇总。因果探针再进入重点路径，跟踪 exec/exit/wait 的事件序列、PTE 发布与插件页事件、页缓存 leader/follower、TLB 请求与 ACK。两类探针共同避免只在最后一条输出附近猜测根因。"),
                    ("p", "错误处理遵循明确边界：用户可控的无效输入、资源不足和可恢复外部错误按接口返回 errno；内核关键不变量已被破坏、状态不再可信或继续执行会掩盖根因时，使用 assert!、expect 或 panic! 尽早终止。决定性 Panic 不是鲁莽，而是防止把内部 Bug 伪装成随机超时。"),
                    ("table", {
                        "caption": "错误返回与决定性终止的边界",
                        "headers": ["场景", "处理", "理由"],
                        "rows": [
                            ["无效文件描述符", "EBADF", "接口定义内的可恢复输入错误"],
                            ["内存/PID 资源达到上限", "ENOMEM/EAGAIN", "资源压力不等于状态损坏"],
                            ["线程退出清理计数下溢", "assert/panic", "生命周期事务已被破坏"],
                            ["TLB ACK 永久缺失", "有界等待后 panic", "继续回收帧可能产生别名访问"],
                            ["页缓存占位无 owner", "panic 并保留上下文", "伪造成功会传播错误页"],
                        ],
                    }),
                ],
            },
            {
                "title": "可复现实验协议",
                "blocks": [
                    ("p", "每轮正式实验保存内核镜像与带符号 ELF、磁盘镜像、插件二进制与源码、测试脚本、串口与插件原始输出。元数据至少记录 Git 提交、feature、QEMU 参数、开始/结束时间、完成单元集合、Panic 数和 SHA-256。经 A/B 证明具有真实收益的源码状态另行备份；大体积可再生克隆可在证据链闭合后清理，原始日志、元数据和分析结论长期保留。"),
                    ("table", {
                        "caption": "性能结论的最小证据集合",
                        "headers": ["对象", "作用", "必须记录"],
                        "rows": [
                            ["kernel / ELF", "运行实体与符号归因", "SHA-256、提交、feature"],
                            ["IMG", "固定依赖与缓存状态", "母盘哈希、克隆关系、只读状态"],
                            ["插件", "动态指令与事件总账", "源码/二进制哈希、地址范围、marker"],
                            ["脚本", "定义工作量和终止条件", "脚本哈希、QEMU 参数、超时"],
                            ["原始输出", "复核闭合与异常", "起止时间、完成单元、Panic"],
                        ],
                    }),
                ],
            },
            {
                "title": "common3：从超级热路到批量落地",
                "blocks": [
                    ("p", "一轮完整 RISC-V64 Phase2 插件基线记录约 1.220 T 条客体动态指令，其中内核地址范围约 269.336 B 条，占 22.1%；系统调用 3.020 M 次，缺页 4.127 M 次，时钟中断 2.490 M 次。memcpy 和 memset 分别处理约 16.47 GB 与 17.58 GB。上述总账说明构建负载高度依赖内核，但单独的总量还不能决定修改。"),
                    ("table", {
                        "caption": "RISC-V64 Phase2 完整插件基线",
                        "headers": ["指标", "规模", "解释边界"],
                        "rows": [
                            ["客体动态指令", "1.220 T", "QEMU TB 指令预算"],
                            ["内核地址范围指令", "269.336 B（22.1%）", "用于同环境归因"],
                            ["系统调用", "3.020 M", "高频用户—内核转换"],
                            ["缺页", "4.127 M", "含多种 VMA 与访问类型"],
                            ["时钟中断", "2.490 M", "次数不等于浪费"],
                            ["memcpy / memset", "16.47 / 17.58 GB", "需按调用点继续归因"],
                        ],
                        "note": "证据：[E-RV-P2-PLUGIN-BASE]；不是硬件 PMU 的退休指令。"
                    }),
                    ("p", "热点基本块显示 SignalIntrFut::poll 的两个空状态块各执行约 9.10 B 条内核指令，合计约 18.2 B，占内核指令 6.76%。结合固定 size-class 分类和 WakerCell 分配/自唤醒链，本项目将三个具有动态规模依据的方向作为同一批次落地：普通信号位图为空时 O(1) 返回；固定十档阈值分类；WakerCell 去 Box，并抑制同任务无效唤醒。实时信号、有序队列、不同 waiter 替换和 wake-before-register 仍由慢路保持语义。"),
                    ("figure", "common3_bar"),
                    ("p", "在一次同暖盘、静默、完整的受控成对实验中，原始基线与 common3 均完成 191/191，产物一致且无 Panic；Phase2 从 2735.28 s 降至 1924.05 s，缩短 811.23 s，即 29.66%。两次后续复跑分别受宿主睡眠和人工停止影响，被标记为无效样本。因此该结果证明批次整体具有显著收益，但尚不构成多次重复的稳定分布，也不把收益拆给单项修改。"),
                ],
            },
            {
                "title": "反例：墙钟疑似回归与插件证伪",
                "blocks": [
                    ("p", "common3 之后，正确性修复扩大了 SignalIntrFut::poll 和 fork 路径的代码体，短墙钟又看似变慢。若只依赖源码大小与一次运行，最自然的动作是回退实时信号、备用信号栈和进程状态复制。然而，相近进度的短边界插件统计显示最新版客体总指令下降 5.53%、内核指令下降 2.52%、系统调用下降 3.89%、缺页下降 4.21%。双方虽均推进到约 28 条 Compiling 输出，但末尾完成单元并不完全相同，因此这些数据只用于否定“明显动态工作量回归”，不用于推算完整墙钟。"),
                    ("callout", "裁决", "保留正确性修复；撤销的是“把一次异常快运行视为唯一稳定基线”的判断。插件能够回答是否执行了更多客体工作，最终耗时仍由关闭插件和日志的完整流程裁决。"),
                    ("p", "同一方法也把 THP 默认开启、匿名写 fault-around、继续扩大块队列和继续扩大堆弹夹降为负收益或微小收益方向：历史 THP A/B 回归约 1.45–1.60 倍；匿名缺页约 97.4% 为写；块队列未出现满队列，magazine 命中率约 99.89%。这些结论只绑定相应历史阶段，不被外推为所有未来版本的恒定事实。"),
                ],
            },
        ],
    },
    {
        "title": "异步执行器与多核调度",
        "intro": "RyOS 把线程表示为可轮询任务，以每核执行器推进系统调用 Future，并用分层队列、定向唤醒和明确的迁移边界获得多核并行。",
        "sections": [
            {
                "title": "启动顺序与每核执行状态",
                "blocks": [
                    ("p", "启动由 BSP 建立页表、堆与物理帧分配器、设备管理器、文件系统、网络后端、全局任务表和所有每核队列，再释放副核。副核只完成本核 trap、timer、IPI、浮点扩展能力与执行器状态初始化，随后进入统一调度循环。队列先于副核和设备任务发布，避免任务在目标 CPU 的本地结构尚未构造时入队。"),
                    ("p", "真实在线核数来自启动时硬件描述；编译期 MAX_PROCESSORS 只是容量上限。网络连接分片、调度亲和性和 IPI 目标都只使用 online mask，避免把任务或连接投递到不存在的核心。这一约束曾直接解释题目一网络任务的失效。"),
                ],
            },
            {
                "title": "Future 状态机与每 CPU 内核栈",
                "blocks": [
                    ("p", "TaskBlock 保存用户执行上下文、所属进程资源、调度实体和系统调用 Future。用户态陷入后，CPU 切换到本核内核栈，在执行器中推进 Future；遇到 I/O、futex、timer 或 signal 等待时返回 Pending，由对应事件重新唤醒。任务迁移只移动软件状态与队列归属，不迁移每 CPU 内核栈、TLB 或中断控制器状态。"),
                    ("p", "该模型减少了为每个阻塞线程长期保留大内核栈的成本，也把阻塞路径收敛为统一的 poll/wake 协议；代价是不得跨 await 持有禁中断锁、用户内存裸引用或仅在当前 CPU 有效的临时状态。RyOS 通过类型化用户指针、短临界区和任务状态机断言守住这一边界。"),
                ],
            },
            {
                "title": "分层就绪队列、vruntime 与工作窃取",
                "blocks": [
                    ("p", "每核调度入口维护实时队列、本地队列和可偷队列。实时或严格绑核任务只进入目标核；普通任务优先在本地按 vruntime 选择，空闲核从其他核的可偷队列窃取，但保留被窃取核的最低生存任务。相比单一全局队列，这一设计把高频 enqueue/dequeue 留在本地；相比完全本地化，又能在 Cargo 进程树不均匀唤醒时恢复并行度。"),
                    ("p", "调度不变量是“一个可运行任务至多出现在一个队列中”。TaskBlock 的入队状态以原子位和队列所有权共同发布；boost、远端 wake 和 exec 终止唤醒都必须走可偷或带 kick 的路径，防止任务落入无人轮询的本地槽。重复入队、状态与队列不一致或不存在的目标 CPU 都使用断言暴露。"),
                ],
            },
            {
                "title": "Waker 注册、定向唤醒与 WFI",
                "blocks": [
                    ("p", "WakerCell 使用 IRQ-safe 短锁保存 Option<Waker>，不再为每次注册分配 Box。新旧 Waker 指向同一任务时直接替换而不自唤醒；不同 waiter 替换时先在锁内取出旧值，锁外调用 wake，避免回调重入形成锁环。wake-before-register 由 pending 标志补偿，cancel、register 和 wake 的并发交错均保持单槽语义。"),
                    ("p", "空闲核通过 IDLE_MASK 发布休眠意图，入队方仅在目标核确实空闲时发送 resched IPI。空闲循环在检查队列、发布 idle 和执行 WFI 之间使用双检，防止任务恰好在睡眠窗口到达而丢失唤醒。有限失败后 WFI 替代持续忙自旋，使核资源留给真正运行 rustc 的 vCPU。"),
                ],
            },
            {
                "title": "时间片、抢占与时间读取复用",
                "blocks": [
                    ("p", "RyOS 让阻塞系统调用主动让出，同时保留定时抢占以约束纯计算任务。一次 switch-out 的时间读取同时服务 vruntime、CPU 时间记账和统计，避免在同一热路径重复读取硬件时钟。定时器中断只推进最小必要状态，复杂回收或 I/O 处理留在任务上下文。"),
                    ("p", "RISC-V64 在探测到 Sstc 后由 S 态直接写 stimecmp，避免每次设定时器都经 SBI 往返；不支持时回退 SBI。能力探测发生在使能 timer IRQ 之前，非法指令路径不会污染正常运行。LoongArch64 使用其 CSR 定时器机制，统一的是上层 deadline 语义，而不是寄存器成本。"),
                ],
            },
            {
                "title": "资源治理的收缩",
                "blocks": [
                    ("p", "早期 cgroup 设计在 syscall、read/write 等路径叠加 CPU 配额、I/O 令牌桶和等待链，但正式工作负载没有相应写入口，默认根组却持续缴纳固定成本。当前实现收缩为具有真实读者的权重、PID 和内存记账；没有配置能力或测量依据的控制器不进入热路径。"),
                    ("p", "该取舍体现 RyOS 的设计原则：抽象存在本身不是价值。资源控制必须有明确配置入口、可观察效果和默认零回归；否则删除比保留“看起来完整”的机制更诚实。"),
                ],
            },
        ],
    },
    {
        "title": "虚拟内存与跨核地址一致性",
        "intro": "构建负载持续创建地址空间、触发写时复制和文件映射。RyOS 的内存设计因此围绕快路径、发布顺序和跨核失效协议展开。",
        "sections": [
            {
                "title": "地址空间对象与双架构映射",
                "blocks": [
                    ("p", "UserAddrSpace 持有用户页表、VMA 区间、堆边界、ASID 与 TLB generation；VmRegion 描述地址范围、权限、映射标志、后备文件和已驻留帧。内核地址空间 KVMSPACE 在 RISC-V64 中通过 Sv39 高半区映射，在 LoongArch64 中主要借 DMW 直接映射。HAL 统一 map、unmap、translate、activate 和 fault 接口，但不隐藏页表级数、ASID 宽度与无效化语义。"),
                    ("p", "fork/exec 派生地址空间时，RISC-V64 复用启动后稳定的内核高半根条目，避免每次争用 KVMSPACE；LoongArch64 的用户页表无需复制 DMW 映射。统一接口只保证上层可表达相同的地址空间事务，不宣称两种架构具有相同成本。"),
                ],
            },
            {
                "title": "物理帧与内核堆的多核快路径",
                "blocks": [
                    ("p", "全局位图帧池和 buddy 堆提供正确性基线；SMP 构建在其上叠加 per-CPU 帧缓存和按 size class 分桶的 heap magazine。单页、无额外对齐的帧申请优先命中本核缓存；批量回填拆成“全局取页—本地灌入—全局归还溢出”三个阶段，任何时刻不同时持有全局锁与本地缓存锁。有对齐或连续页要求时绕过快路。"),
                    ("p", "heap magazine 只接管可安全规整到固定档位的布局，超出范围或对齐条件不满足时回退 buddy。插件与探针显示既有 magazine 命中率在历史 RV 阶段约 99.89%，LA 阶段约 96.3%；因此继续扩容不是主要方向，真正值得优化的是命中后仍会执行的分类和同步固定税。"),
                ],
            },
            {
                "title": "匿名页、COW 与文件缺页",
                "blocks": [
                    ("p", "匿名只读缺页映射全局零页，首次写入再分配并清零私有帧。fork 将私有可写映射改为只读并共享帧引用；写缺页在引用数大于一时复制，否则原地提权。文件私有映射的写入不污染页缓存，共享映射则复用同一 Page 并在同步 TLB ACK 后发布 dirty。"),
                    ("p", "fault-around 只安装已经驻留于同一文件页缓存的邻近页，不预读磁盘，也不为匿名写缺页批量分配。RangeMap 与页缓存范围查询合并为一次下潜，减少曾经每个候选页重复查找的成本。THP 与匿名写 fault-around 因历史 A/B 和访问形状证据被降级，不作为默认策略。"),
                ],
            },
            {
                "title": "页表发布、失败回滚与映射闭包",
                "blocks": [
                    ("p", "安装叶 PTE 是一个发布事务：页表中间级必须已清零并对其他核可见，帧引用和 VMA 记账必须与 PTE 一致，错误路径必须撤销已经安装的部分。OOM、权限错误或文件填充失败逐层返回，不用空映射或伪造成功继续运行。"),
                    ("p", "LoongArch64 rmeta 专项把插件观察到的页面事件与内核 PTE 发布逐项闭合：map、touch、unmap 各 320 次，rustc 32/32；43,072 个插件页面事件对应 43,072 次 PTE 发布，1,354 组 syscall/ESTAT/restore 标记闭合，Panic 为 0。该结果证明该专项状态机闭合，不被扩写为所有内存路径的形式化证明。"),
                ],
            },
            {
                "title": "ASID、页表根复用与 lazy TLB",
                "blocks": [
                    ("p", "RISC-V64 使用带 generation 的全局唯一 ASID；同一地址空间在 generation 未变化时复用 satp 与 ASID，避免切换时全量刷新。LoongArch64 的 ASID 位宽和页表根寄存器模型不同，采用 per-CPU 版本与 root park/reuse。任务迁移时检查目标 CPU 对该 mm generation 的观察状态，必要时补刷后再运行。"),
                    ("p", "ASID 回卷、页表根销毁和核离线都必须先完成失效协议。RyOS 不再使用旧文档中的 epoch/limbo 延迟帧回收作为现状描述：当前多核释放在同步 TLB ACK 后直接完成，页表帧与用户帧都不能绕过这一屏障提前归还。"),
                ],
            },
            {
                "title": "shootdown mailbox、ACK 与空轮询",
                "blocks": [
                    ("p", "修改既有 PTE 后，发起核在本地失效并向可能运行该地址空间的远端核发送 mailbox 请求；远端 IPI handler 权威排空请求、执行 INVTLB 或 sfence，再以 Release 发布 ACK。发起核只有在 Acquire 观察到全部 ACK 后，才允许回收旧帧或发布文件页 dirty。批量 unmap 把多个地址合并为一个事务，抑制逐页 IPI。"),
                    ("p", "LA Phase1 插件显示 drain_tlb_mailbox 与 tlb_sync_mask 形成约 38.921 B 条指令的热点；mailbox 检查约 875 M 次，至少 97.5% 没有实际失效工作。候选快路先以 Relaxed 读取判断“可能为空”，只有非空才进入 Acquire swap；但 IPI handler 始终执行权威 drain，候选快检绝不能充当完成性证明。后续 LA batch1 通过上游请求与目标范围收缩，使 mailbox drain 动态指令下降 63.72%；本文不把该批次净收益拆成这一快路的单项贡献。"),
                    ("callout", "证据边界", "mailbox 的高动态规模与 batch1 总体下降均已闭合；没有独立同边界单项 A/B，因此不声明 Relaxed 快检的独立收益。"),
                ],
            },
            {
                "title": "类型化用户访问",
                "blocks": [
                    ("p", "原始用户地址先包装为不可安全解引用的 UserPtr/UserMutPtr，只有在持地址空间锁逐页验证权限并按需处理缺页后，才升级为带 ReadProbe/WriteProbe 标记的句柄。跨页字符串和数组复制在每段边界重新验证，离开内核临界区前不保留未经保护的裸引用。"),
                    ("p", "RISC-V64 的 SUM 权限由 RAII 计数守护，嵌套访问安全叠加；LoongArch64 走对应的特权访问机制。该抽象把 EFAULT 作为用户输入错误返回，同时把“校验通过后页表事务仍不闭合”视为内核不变量问题。"),
                ],
            },
        ],
    },
    {
        "title": "进程、线程与 Linux 用户态语义",
        "intro": "Cargo 构建把进程生命周期、Linux ABI、信号与 futex 串成一条连续热路。本章按资源所有权和事务边界说明 RyOS 的实现。",
        "sections": [
            {
                "title": "TaskBlock、线程组与资源所有权",
                "blocks": [
                    ("p", "TaskBlock 是可调度线程实体，leader 同时作为进程锚点。线程私有资源包括用户寄存器、信号 mask、robust-list 指针和备用信号栈；线程组共享父子关系、退出状态与信号动作；地址空间、文件表和 fs context 是否共享由 clone flags 决定。"),
                    ("p", "RyOS 不用一把“进程锁”包住所有资源，而是给每类共享对象独立所有权与发布顺序。任务加入全局表、线程组和调度队列必须形成可回滚事务；退出时按相反顺序摘除，并在引用仍被 wait、procfs 或 vfork 持有时保留最小壳对象。"),
                ],
            },
            {
                "title": "fork、clone 与 vfork",
                "blocks": [
                    ("p", "fork 使用 COW 快照派生地址空间，复制或共享文件表、信号动作与命名空间状态。clone 依据 CLONE_VM、CLONE_FILES、CLONE_SIGHAND、CLONE_THREAD 等标志决定资源关系；新线程继承线程组但拥有独立 tid、mask 和 altstack 规则。预登记但尚未首次调度的线程也必须响应 group-exit，不能成为 exec 等待的永久缺口。"),
                    ("p", "vfork 让子任务共享父地址空间并挂起调用线程，直到子 exec 或 exit 通过一次性完成量释放父任务。完成发布属于进程事务，必须与地址空间替换、失败回滚和信号通知有确定顺序；子任务不能在父恢复后继续使用共享栈。"),
                ],
            },
            {
                "title": "exec 的原位映像替换",
                "blocks": [
                    ("p", "exec 先在未发布的新 UserAddrSpace 中装载 ELF、动态解释器、栈、auxv 和 TLS，再以事务方式替换当前 mm。CLOEXEC 文件描述符、信号 handler、pending 状态、备用信号栈和线程组其他成员按 Linux 语义收口；失败发生在提交点之前时保留旧映像并返回错误。"),
                    ("p", "AT_HWCAP 只公布内核真正支持且用户态可以安全使用的能力。RISC-V64 公布已支持的标量 ISA 能力；LoongArch64 只公布 UAL，FP/LSX/LASX 在完整用户 ABI 审计前不对动态加载器宣称。该约束直接保护嵌套 ArceOS 启动时的特性探测。"),
                ],
            },
            {
                "title": "exit、wait 与两阶段线程组回收",
                "blocks": [
                    ("p", "旧实现把 alive==0 解释为全部线程已经清理完成，实际上它只表示所有线程开始退出。父进程可能先清空 ThreadSet，而仍在 VM、robust-list 或 clear_child_tid 清理中的线程随后再次删除自己，最终触发 missing tid 或让 wait 永久缺少完成事件。"),
                    ("p", "修复把退出重构为事务：exit_cleanup_inflight 记录正在执行清理的成员，process_cleanup_done 表示进程级资源完成，Ready/SIGCHLD 由唯一发布门发出。只有 alive==0、inflight==0 且 process_cleanup_done 同时成立，父进程才能观察到可回收状态。计数下溢、重复发布和成员缺失不被静默忽略，而由断言保存第一现场。"),
                    ("listing", {
                        "path": "os/src/task/task.rs · 退出完成门（结构化等价节选）",
                        "lang": "Rust",
                        "lines": [
                            "let prev = group.exit_cleanup_inflight.fetch_sub(1, AcqRel);",
                            "assert!(prev != 0, \"exit cleanup counter underflow\");",
                            "if prev == 1 {",
                            "    group.process_cleanup_done.store(true, Release);",
                            "    group.publish_ready_once();",
                            "}",
                        ],
                        "caption": "两阶段线程组回收中的决定性不变量"
                    }),
                    ("p", "formal-v2 专项完成 43,072 个页面事件与 1,354 组 trap 标记闭合，Panic 为 0。101/446 的性能对比中，总指令下降 0.594%、内核指令下降 0.395%，墙钟上升 3.669%；结合宿主噪声，结果支持“没有明显动态回归”，不把墙钟波动写成性能提升。"),
                ],
            },
            {
                "title": "陷入、系统调用与异步等待",
                "blocks": [
                    ("p", "HAL 把架构异常解码为页故障、系统调用、外部中断、时钟中断、IPI 和扩展首次使用等上层事件。系统调用入口保存用户上下文，构造可被执行器推进的 Future；返回前统一处理 pending signal、group-exit 和用户上下文恢复。阻塞等待被信号、超时或 exec 终止打断时返回 EINTR/ETIMEOUT，而不是让任务留在已经失效的等待队列。"),
                    ("p", "trap 入口与出口严格配对特权状态、页表根、浮点扩展和 SUM/用户访问权限。架构相关的 PRMD/sstatus、ERA/sepc 与 TLB refill 只在 HAL 内实现，上层不得依赖某一寄存器布局。"),
                ],
            },
            {
                "title": "信号、实时队列与用户上下文",
                "blocks": [
                    ("p", "普通信号使用位图合并，同编号只保留 pending 状态；实时信号使用有序队列保留多次到达。SignalIntrFut 先检查不可忽略的普通位图，空状态 O(1) 进入实时队列或注册 waiter；SIGKILL/SIGSTOP 不可屏蔽，exit_requested 能中断阻塞 I/O 与 futex。"),
                    ("p", "sigaltstack 位于 TCB，fork/vfork 继承，线程式 CLONE_VM 按规则禁用，exec 清空；支持 SS_AUTODISARM 和嵌套 SA_ONSTACK。信号帧保存通用寄存器、mask、altstack、ucontext 链和已使用的 FP/SIMD 状态；rt_sigreturn 在恢复前校验完整布局和用户范围。RISC-V64 当前覆盖 F/D，不宣称 RVV；LoongArch64 保存完整 LASX 上下文，但 auxv 暂不对用户态公布 LSX/LASX。"),
                ],
            },
            {
                "title": "futex 与 IPC",
                "blocks": [
                    ("p", "futex 表按 key 分片，同一 key 永远进入同一片；WAIT 在持有 VM 与分片锁的确定顺序下进行睡前双检，避免值已改变却仍入队。wake、bitset wake 与 requeue 在锁内只摘出通知，真正的 runqueue/kick/IPI 在锁外执行，避免哈希锁与调度锁形成嵌套。robust-list 在退出时标记 owner death 并唤醒等待者。"),
                    ("p", "管道、socketpair、SysV 共享内存与消息队列复用异步等待和类型化用户访问。超时与信号打断都必须从等待结构中完成唯一摘除；被唤醒不等于条件已经成立，调用方按 Linux 语义允许虚假唤醒并重新检查。"),
                ],
            },
            {
                "title": "Cargo 工作负载如何串联生命周期",
                "blocks": [
                    ("figure", "cargo_lifecycle"),
                    ("p", "这条链解释了为什么题目二不是“只把编译器跑起来”。任一处地址空间、页缓存、futex 或退出发布错误都会在数百个并发单元后放大为随机卡死；任一高频固定税也会被数百万次系统调用和缺页放大。RyOS 的优化与正确性验证必须跨越整条链，而不能只在单个子系统内自证。"),
                ],
            },
        ],
    },
    {
        "title": "文件系统、页缓存与块设备",
        "intro": "RyOS 的存储路径把同步元数据操作与真正异步的页填充、写回和 virtqueue 完成结合起来，重点是唯一所有者、失败发布和缓存权威关系。",
        "sections": [
            {
                "title": "VFS 契约与同步/异步边界",
                "blocks": [
                    ("p", "SuperBlock、Inode、Dentry 和 File 提供统一命名与对象生命周期；ext4、tmpfs、procfs 等实现共享 open/read/write/mmap/readdir 等语义。元数据锁只保护目录项、extent、大小和时间等短事务；可能等待块设备的操作以 Future 形式释放执行器，让其他任务继续运行。"),
                    ("p", "同一 inode 在缓存中必须具有唯一实例，从而共享同一把元数据锁和同一 FilePageCache。若多个对象分别缓存同一磁盘 inode，页内容、文件大小和 dirty 状态将失去唯一权威。"),
                ],
            },
            {
                "title": "FilePageCache single-flight 协议",
                "blocks": [
                    ("p", "并发 miss 首先在页缓存中安装 Filling 占位，唯一 leader 执行读盘或初始化，follower 等待同一 Page 的 ready/error 状态。leader 成功后先发布页内容和状态，再唤醒全部 follower；失败或 Future 被取消时，RAII 取消守卫摘除占位、发布错误并唤醒等待者。"),
                    ("p", "最新修复补齐了失败路径的唤醒与占位清理，避免 follower 永久睡眠。当前证据来自代码不变量审查、CAgent 与 BuildStorm 长线集成运行；没有把集成通过外推为每一种取消交错都已被专门故障注入覆盖。"),
                    ("callout", "验证边界", "本文确认设计修复与双架构长线结果，不声明页缓存 leader 的所有失败/取消交错均已完成专项故障注入。"),
                ],
            },
            {
                "title": "文件映射与页缓存共享",
                "blocks": [
                    ("p", "文件 mmap 缺页直接复用 FilePageCache 中的 Arc<Page>。MAP_SHARED 写入在 PTE 可写化与远端 TLB ACK 后发布 dirty；MAP_PRIVATE 首次写入复制私有帧。truncate、hole punch 和 unmap 必须与 Filling 页、已安装 PTE 和写回事务协调，不能只修改 inode size 后让旧映射继续写入被回收区间。"),
                    ("p", "页缓存负责文件内容页，BlockCache 负责文件系统元数据和磁盘块；二者不能在没有权威关系的情况下同时维护同一 4 KiB 数据。ext4 journal、extent 与写回遵循固定锁序，避免页锁、inode 锁和块缓存锁形成 ABBA。"),
                ],
            },
            {
                "title": "原生 ext4 的并发与时间语义",
                "blocks": [
                    ("p", "原生 ext4 重点处理 inode 唯一性、extent 查找、目录更新和并发文件增长。创建、链接、重命名和删除以元数据事务更新 inode、目录项和链接计数；错误路径恢复内存状态并传播块层错误，不把部分成功写成完整成功。"),
                    ("p", "一次 Cargo 增量判断错误来自时钟域：新建空 build-script 输出曾使用启动单调秒，文件时间落在 1970 年，Cargo 因而把它判为陈旧并反复重建。修复不是调整测试，而是把所有 inode 时间入口统一到 realtime，同时保留 monotonic 供超时和调度使用。该案例表明“数值单调”不足以替代 POSIX 时钟语义。"),
                ],
            },
            {
                "title": "virtio 块设备 multiflight",
                "blocks": [
                    ("p", "RV 的 virtio-mmio 与 LA 的 virtio PCI 前端汇入同一 multiflight 块层。每个请求独占描述符链、DMA 缓冲和完成对象，完成事件只发布一次。提交后由 IRQ 或受控尾完成推进 used ring，再唤醒等待 Future；错误码与短读写逐层返回，不能用零填充或伪成功掩盖设备失败。"),
                    ("p", "历史探针显示队列未出现 qfull，direct_flush 为 0；LA 的 PCI INTx 和周期尾完成兜底已落地。因此继续扩大队列深度不具备主要瓶颈数据。剩余工作应先测量实际 IRQ 命中率、轮询兜底比例与块层等待指令，再决定是否修改。"),
                ],
            },
        ],
    },
    {
        "title": "网络、设备与时间子系统",
        "intro": "本章集中说明官方拓扑下的设备发现、DMA 与中断所有权，以及网络和时间路径如何与异步调度协同。",
        "sections": [
            {
                "title": "官方拓扑下的设备发现",
                "blocks": [
                    ("p", "RISC-V64 从 virt 机器的设备树发现 virtio-mmio 块设备和网络设备；LoongArch64 枚举 PCI/virtio 设备并建立中断路由。DeviceManager 只登记真实存在的设备，第二块磁盘是可选项。测试和文档都不依赖曾经的非官方总线拓扑。"),
                    ("p", "设备初始化遵循唯一所有者：BSP 枚举并注册全局设备，副核只启用本核中断接收。驱动向上暴露统一异步接口，MMIO、PCI 配置空间、IRQ 控制器和 DMA 地址转换保留在架构/板级实现。"),
                ],
            },
            {
                "title": "DMA、中断与设备所有权",
                "blocks": [
                    ("p", "DMA 缓冲区的物理地址、设备可见地址和内核虚拟地址由 HAL 显式转换；缓冲区生命周期覆盖硬件所有权窗口，used ring 确认前不得释放或复用。中断处理只确认硬件状态、推进完成队列并唤醒异步任务，协议解析和大块复制留在任务上下文。"),
                    ("p", "PCI INTx、PLIC/EIOINTC 和软件 IPI 使用不同控制器语义。HAL 统一“注册—确认—分发”的上层契约，但不会把边沿/电平、单 bit IPI 或 CSR 清除方式抽象成同一成本模型。"),
                ],
            },
            {
                "title": "per-core 网络处理与连接分片",
                "blocks": [
                    ("p", "CorePerCpuNet 为每个在线核维护接收、loopback、timer 与事件状态，ConnShard 按连接键分片。接收路径由指定 core 单写推进，其他任务通过事件队列提交操作；连接只映射到真实 online CPU，避免编译期容量大于实际 vCPU 时落入无人处理的分片。"),
                    ("p", "softirq guard 防止同一 core 的网络状态机被并发重入；事件处理完成后统一清理连接和 timer，减少协议锁与调度锁嵌套。官方 CAgent 网络通过证明该轮基本功能闭合，但不替代 iperf/netperf 的赛后复测。"),
                ],
            },
            {
                "title": "TCP/UDP 与 Waker 热路径",
                "blocks": [
                    ("p", "TCP 状态机实现监听、连接、重传、delayed ACK、persist 与 TimeWait；UDP 保持无连接端点与队列语义。WakerCell 的零 Box 注册被网络、epoll 和 eventfd 等路径共同使用，因此一次减少的固定税会被大量阻塞/唤醒放大。"),
                    ("p", "历史环回优化曾使用过大的 MSS 并绕过正常拥塞窗口，导致无限重传；修复恢复有限 MSS 和协议状态机。该事件确立了网络优化边界：即使局部吞吐看似提高，也不能破坏序列号、窗口、重传和流控语义。"),
                ],
            },
            {
                "title": "时间源、定时队列与 POSIX 时钟",
                "blocks": [
                    ("p", "每核定时队列管理 sleep、poll timeout、TCP timer 和抢占 deadline。timer IRQ 只更新时间基准、取出到期项并触发唤醒；跨核定时任务通过目标核队列与必要 IPI 发布。定时器精度、tick 频率与唤醒成本必须一起测量，不能仅靠提高频率换取表面响应。"),
                    ("p", "monotonic 服务超时与调度，不受 realtime 调整影响；realtime 服务 date、文件时间和用户 ABI；线程/进程 CPU time 来自调度记账。ext4 时间戳回归证明这些时钟域必须在类型和接口上分离。"),
                ],
            },
        ],
    },
    {
        "title": "双架构 HAL 与 LoongArch64 专项演进",
        "intro": "HAL 的价值是统一上层语义，而不是假设两种架构自动具有相同正确性与性能。本章解释架构差异和迁移证据门。",
        "sections": [
            {
                "title": "HAL 边界：统一语义不等于统一成本",
                "blocks": [
                    ("p", "HAL 为入口、页表、trap、IRQ、timer、上下文和用户信号帧提供 trait 或模块边界，上层因此复用执行器、VFS、进程和网络代码。但 Sv39 与 LA 四级页表、SBI 与 CSR、PLIC 与 EIOINTC、RISC-V F/D 与 LoongArch LASX 的保存成本完全不同。"),
                    ("p", "RV 已验证的优化只有在语义前提也成立时才迁移：通用 Waker、信号空快路和 allocator 分类可以共享；Sstc、RISC-V ASID 宽度和 invalid→valid 无需刷新不能直接套到 LA。LA 专属路径必须重新使用插件与校准负载测量。"),
                ],
            },
            {
                "title": "启动、地址与页表差异",
                "blocks": [
                    ("p", "RISC-V64 由 OpenSBI 进入 S 态，使用 satp 与 Sv39；LoongArch64 配置 PGDL/PGDH、DMW、四级页表遍历和软件 TLB refill 入口。两者都区分 BSP 与 AP，但副核启动、异常入口地址和本地中断启用顺序分别实现。"),
                    ("p", "LA 的软件 refill 可能缓存与 RV 不同的翻译状态，新装叶仍需按其语义执行 INVTLB；page pair 和 op4/op5 的粒度也不能由 sfence.vma 类比推出。当前代码以架构专属页表实现保存这些差异，上层只提交“映射/失效事务”。"),
                ],
            },
            {
                "title": "trap、IRQ、IPI 与 TLB 差异",
                "blocks": [
                    ("p", "RV 通过 scause、PLIC 与软件中断分发；LA 通过 ESTAT/ECODE、EIOINTC、IOCSR IPI 和 refill 入口分发。LA 固定 EENTRY、单 bit IPI、周期 timer clear-only、PCI INTx 与尾完成兜底已经落地。异常号和特权现场都经过反汇编与短校准，不从日志字符串猜测。"),
                    ("p", "TLB mailbox 在两架构共享事务框架，但本地失效指令、ASID 编码和远端请求形态分别实现。同步 ACK 是共同的不变量：没有 ACK 就不能回收页表帧、用户帧或发布依赖“旧写者已经退出”的状态。"),
                ],
            },
            {
                "title": "FP、LSX/LASX、信号 ABI 与 HWCAP",
                "blocks": [
                    ("p", "LoongArch64 启动时关闭 FPE/SXE/ASXE，任务首次执行相应指令时建立完整 32×256-bit LASX 状态并重试；从未使用扩展的任务不保存/恢复这组寄存器。每个在线 CPU 读取 CPUCFG.2，缺少项目当前要求的 FP/LSX/LASX 时在初始化阶段明确 panic。"),
                    ("p", "切出、迁核、fork 和信号快照前保存已使用状态，切入前恢复；信号帧对齐和偏移由编译期断言锁定。尽管内核内部支持该上下文，当前 ELF_HWCAP 仍只公布 UAL，避免动态加载器选择尚未完成用户 ABI 审计的向量路径。RISC-V64 保存 F/D，RVV 明确列为未支持边界。"),
                ],
            },
            {
                "title": "从 RV 迁移到 LA 的证据门",
                "blocks": [
                    ("p", "迁移流程分三步：先确认 RV 机制已有运行或 A/B 证据；再审查 LA 的特权、页表和设备语义是否满足前提；最后用 LA 专属插件观察主要动态规模。缺少高收益数据且独立复核不能说明其可解释总量时，方向被归为微小收益或负收益，不长期保留为模糊候选。"),
                    ("table", {
                        "caption": "RISC-V64 设计向 LoongArch64 的迁移状态",
                        "headers": ["机制", "LA 状态", "证据边界"],
                        "rows": [
                            ["工作窃取、WFI、WakerCell", "已共享/落地", "通用调度语义"],
                            ["signal 空快路、heap 分类", "已共享/落地", "common3 批次"],
                            ["页缓存 single-flight、fault-around", "已落地", "需保持 LA INVTLB 语义"],
                            ["lazy PGDL/ASID、root park", "已落地", "LA 插件与反汇编"],
                            ["Sstc / stimecmp", "不迁移", "RV 专属能力"],
                            ["RV ASID 与 sfence 细节", "不直接迁移", "LA 位宽与 INVTLB 不同"],
                        ],
                    }),
                    ("p", "LA Phase1 的完整插件窗口记录总预算约 1.8098 T、内核约 263.341 B（14.6%）；相对可比旧记录，总预算下降 7.18%、内核下降 34.64%。这些是指令级阶段实验，不是官方时间提升。当前具有主要规模且进入验证门的剩余方向是 TLB mailbox 空轮询；memcpy、memset、BTree 和软件 refill 若没有新的主要占比数据，不进入大工程。"),
                    ("placeholder", "LA Phase2 的本地完整插件归因基线待与本次官方满分版本逐项绑定"),
                ],
            },
        ],
    },
    {
        "title": "可观测性、复现与局限",
        "intro": "可观测性不是提交版功能堆叠，而是一套可被关闭、可复核、能保护结论边界的工程设施。",
        "sections": [
            {
                "title": "诊断设施的生命周期",
                "blocks": [
                    ("p", "正式 AUTOTEST 构建剔除诊断 feature，关闭 INFO/WARN、周期报告、活性看门狗和性能探针，只保留必要错误与官方用户态输出。诊断功能通过 feature 或显式模式启用；完成根因定位后，无判别力或高频探针被删除或严格门控。异步日志与传统串口输出不同时作为正式通道，避免竞争和语序破坏。"),
                    ("p", "日志系统记录低频结构化事件，QEMU 插件记录高频动态规模，两者以 marker、计数和哈希对齐。插件只在本地 Docker 中由宿主 QEMU 加载，官方启动命令没有 -plugin，提交内核不能依赖插件存在。"),
                ],
            },
            {
                "title": "证据仓库与清理纪律",
                "blocks": [
                    ("p", "测试日志目录保存原始 qemu.log、plugin-summary、resources、meta、哈希和分析报告；源码备份目录保存每次经 A/B 证明真实提升的源码状态。大磁盘克隆、重复 ELF 与 kernel 可以在建立“哈希—保留路径—关联日志”映射后清理，但原始日志和结论记录不删除。"),
                    ("p", "每次正式构建和运行前清理旧 target、kernel、testcase 与会污染结果的镜像克隆；官方压缩原盘只读。所有内核运行在 Docker 中的 QEMU 完成，正式等价验证逐字使用官方拓扑。"),
                ],
            },
            {
                "title": "当前局限",
                "blocks": [
                    ("bullets", [
                        "官方满分结果已经闭合功能和最终墙钟结论，但本地 LA Phase2 插件热点还需与本次提交二进制逐项绑定，才能把官方收益归因到具体机制。",
                        "758.2/758.2 分、双架构 BuildStorm 180.0 分和 CAgent 199.1 分已绑定最新官方原始输出；网页排行榜截图不是正文数据成立的必要前提。",
                        "QEMU 插件统计是同环境动态工作量预算，不等同真实硬件退休指令，也不能直接换算为官方时间。",
                        "CAgent 10/10 不等于 LTP 全部通过；basic、BusyBox、iperf、netperf、iozone、cyclictest、UnixBench 和必要 LTP 子集仍需赛后复测。",
                        "RVV 未实现；LA FP/LSX/LASX 的用户 ABI 和 HWCAP 公布仍保持保守边界；sched_getparam 等 Linux 长尾接口仍有缺口。",
                    ]),
                    ("callout", "版本说明", "官方成绩、分阶段耗时与 Linux 对比已经由最新原始输出闭合；仍保留的占位只涉及尚未完成逐提交绑定的本地插件归因或长尾兼容性复测，不影响官方满分结论。"),
                ],
            },
        ],
    },
    {
        "title": "结论、开源声明与致谢",
        "intro": "本文以可核验结果、设计协议和证据边界总结 RyOS，而不以未来口号替代尚未完成的验证。",
        "sections": [
            {
                "title": "结论",
                "blocks": [
                    ("p", "RyOS 已形成一套能够承受高并发构建负载的 Rust 异步多核内核：执行器用分层队列、定向唤醒和 WFI 维持并行；虚拟内存用 COW、页缓存复用、ASID/root 复用和同步 TLB ACK 管理跨核一致性；进程生命周期以两阶段退出事务闭合；文件系统以 single-flight 和唯一 inode 权威协调异步块 I/O；HAL 在统一上层语义的同时保留两种架构的真实成本差异。2026 年 7 月 30 日官方评测中，RyOS 双架构 CAgent 与 BuildStorm 全部通过，以 758.2/758.2 分满分登顶。按最新 timed 口径，RV 正式构建为 1494.10 s、相对 Linux baseline 缩短 7.55%；LA 为 1438.44 s、缩短 27.54%。计入 446 工具预构建后，RV、LA 完整链路仍分别领先 12.59% 与 28.92%。"),
                    ("p", "更重要的成果是证据方法。静默运行决定完成度，探针和决定性 Panic 证明状态机，插件统计定位动态工作量；短边界 A/B 锁定机制，完整运行裁决整体结果。该方法既促成 common3 批次的一次 29.66% 受控成对实验，也阻止项目因噪声墙钟错误回退正确性修复。"),
                    ("callout", "最终结果", "官方总分 758.2/758.2；RISC-V64 与 LoongArch64 均取得 BuildStorm 180.0 分、CAgent 199.1 分，双架构全部测试点通过。"),
                ],
            },
            {
                "title": "开源与真实性声明",
                "blocks": [
                    ("p", "RyOS 按仓库许可证开源。正文中的数据结论以官方输出、原始日志、插件统计、脚本与哈希为依据；未闭合的数据明确留白，不以预测结果替代复测。研发过程中使用自动化工具辅助资料检索、静态审查、日志整理与排版；实验设计、代码修改、数据复核和论文结论由参赛者审核并负责。"),
                    ("p", "本项目践行“赛博志愿，你我同行”：在遵守比赛规则、第三方许可证和学术诚信的前提下，开放能够帮助后来者理解异步内核、并发验证与性能测量的方法和实现。"),
                ],
            },
            {
                "title": "致谢",
                "blocks": [
                    ("p", "感谢全国大学生计算机系统能力大赛操作系统设计赛组委会提供真实、严格且持续演进的评测环境；感谢全国开源操作系统训练营提供系统化学习平台、开源社区协作机会与长期技术支持；感谢所有开源项目维护者为 Rust、QEMU、ArceOS、文件系统与工具链生态作出的贡献。"),
                ],
            },
        ],
    },
]


EVIDENCE = [
    ("E-STYLE-REF", "copy.pdf", "论文排版、标题层级、图表密度与连续流参考"),
    ("E-STYLE-CONTRACT", "claude工作区域/dev-rv-20260723/docs/techdoc-v2/copy-pdf-style-artifact.md", "academic_acm_adapted_v1 版式契约"),
    ("E-OFFICIAL-RV-FINAL", "官方输出/Riscv输出 (17).txt", "RISC-V64 CAgent 10/10、Phase1 49 min 44 s、BuildStorm 1494.10 s 与 run=OK"),
    ("E-OFFICIAL-LA-FINAL", "官方输出/LoongArch输出 (18).txt", "LoongArch64 CAgent 10/10、Phase1 45 min 34 s、BuildStorm 1438.44 s 与 run=OK"),
    ("E-LINUX-RV-LATEST", "官方输出/Linux-rv-最新基线.md", "Linux RISC-V64 预构建 58 min 27 s、正式构建 1616.09 s"),
    ("E-LINUX-LA-LATEST", "官方输出/Linux-la-最新基线.md", "Linux LoongArch64 预构建 64 min 45 s、正式构建 1985.21 s"),
    ("E-RV-P2-LEDGER", "测试日志/性能优化证据总账.md", "RV Phase2 基线、common3、负结果与哈希索引"),
    ("E-RV-P2-PLUGIN-BASE", "测试日志/rv-phase2-current/rv-phase2-plugin-0ccb8a1-20260728-0649/plugin-summary.txt", "完整 RV Phase2 插件总账"),
    ("E-RV-P2-SILENT-BASE", "测试日志/rv-phase2-current/rv-phase2-quiet-validwarm2-20260728-0422/", "2735.28 s 静默基线"),
    ("E-RV-P2-COMMON3", "测试日志/rv-phase2-current/rv-phase2-quiet-common3-20260728-0853/", "1924.05 s common3 完整成对实验"),
    ("E-RV-P2-DIRECTIONAL", "测试日志/rv-phase2-current/common3-vs-latest-plugin-analysis-20260728.md", "相近进度短边界方向性比较"),
    ("E-LA-P1-PLUGIN", "测试日志/la-phase1-baseline/la-phase1-op5-full-warm-20260729-1050/", "LA Phase1 完整插件窗口"),
    ("E-LA-RMETA", "测试日志/la-phase1-recovery/la-rmeta-validated-v2-20260729/", "ThreadSet 根因与页面事件闭合"),
    ("E-LA-WARM", "测试日志/la-phase1-warm/la-phase1-quiet-warm-20260729-2041/", "LA 有效 Phase1 暖盘"),
    ("E-DEBUG-NIGHT", "RyOS-debug全记录-20260726夜战.md", "实验尺失效、历史负结果与决策过程"),
    ("E-RULES", "OPENRE-syscall-iteration-20260806/docs/下一阶段行为准则.md", "当前行为准则入口"),
]
