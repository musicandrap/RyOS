"""RyOS 技术论文的工程证据专题。

这些章节不重复接口手册，而是把性能演进、协议设计、跨架构迁移和实验失效
组织成可复核的案例。所有数值均来自仓库内已归档的日志、总账或官方输出。
"""


EVIDENCE_CHAPTERS = [
    {
        "title": "从 484 分钟到满分：性能演进的决策链",
        "intro": (
            "本章按时间顺序复盘 RyOS 的主要性能拐点。重点不是列举修改数量，而是说明每一次"
            "决策依据什么现象、由什么数据否定旧解释，以及为什么一些局部指标改善仍会被整体结果否决。"
        ),
        "sections": [
            {
                "title": "原始长线：先确认问题是数量级差距",
                "blocks": [
                    ("p", "2026 年 7 月 21 日的完整长线首先建立了问题的真实尺度：CAgent 10/10，minibuild 与工具链检查通过，tg-xtask 的 446/446 预构建约耗时 484 分 42 秒；随后正式 cargo xtask 又运行约 90 分 08 秒，并已经进入真实 ArceOS 构建。该样本跨过了 349/446，没有保存到所谓“349/446 ext4 panic”的证据。"),
                    ("p", "这次运行的价值不在成绩，而在排除两种错误策略。第一，正确性主体能够推进，因而不能把所有慢都解释为死锁；第二，数量级差距不可能由一个 QEMU 参数或若干微小函数改写弥合。优化对象必须转向被数百万次重复的固定成本，以及并发路径中让 CPU 做无效工作的协议。"),
                    ("table", {
                        "caption": "原始长线建立的性能与正确性边界",
                        "headers": ["阶段", "结果", "耗时/进度", "能够证明", "不能证明"],
                        "rows": [
                            ["CAgent", "10/10", "完整", "基础用户语义可运行", "长期并发无竞态"],
                            ["Phase1", "446/446", "484 min 42 s", "工具准备最终可完成", "速度可接受"],
                            ["Phase2", "进入 ArceOS 构建", "约 90 min 08 s", "动态工具链可启动", "最终完成时间"],
                            ["ext4 传闻点", "跨过 349", "无对应 panic 原件", "该轮未在此失败", "历史所有轮次都无故障"],
                        ],
                        "note": "历史结论只绑定相应日志；没有原件的故障描述不进入根因账本。"
                    }),
                    ("p", "从这一刻开始，项目不再以“等它跑完”作为主要策略，而是把长构建拆成可测量阶段：用户态进度、内核陷入、调度唤醒、TLB 同步、页缓存和块设备分别建立观测口径。后续每一轮都要求能够回答“CPU 时间消耗在哪里”，而不只记录最后完成了多少个 crate。"),
                ],
            },
            {
                "title": "第一处数量级根因：永久自唤醒链",
                "blocks": [
                    ("p", "早期广域 perfdiag 显示，每约两秒运行队列发生 80 万至 384 万次 enqueue/dequeue，而真正的任务 poll 只有数千次。两者相差三个数量级，说明执行器大部分时间在重复搬运任务，而不是推进编译。进一步分类后，网络每核任务和过期 timer/waker 构成永久自唤醒链：条件没有变化，任务却不断把自己重新放回队列。"),
                    ("p", "修复不能简单地删除 wake。第一次去重后，网络和运行队列事件从约 150 万降至约 545/4367 每两秒，但 CAgent 网络请求只完成 7 个，说明通知补偿被一并删掉。最终协议把“相同任务重复登记”“不同等待者替换”“事件先于登记到达”分开处理：同任务不自唤醒，不同 waiter 保留替换通知，pending wake 在下一次 register 时补偿。"),
                    ("table", {
                        "caption": "自唤醒风暴的观测与修复收敛",
                        "headers": ["阶段", "两秒窗口事件", "有效 poll", "功能结果", "裁决"],
                        "rows": [
                            ["perfdiag v1", "enqueue/dequeue 0.8M–3.84M", "数千", "可推进但极慢", "存在数量级风暴"],
                            ["perfdiag v2", "pinned/net 0.31M–1.60M", "远少于唤醒", "仍有永久链", "锁定 timer/waker"],
                            ["首次去重", "network≈545，runqueue≈4367", "显著接近", "网络仅 7 请求", "性能方向对、活性语义错"],
                            ["补偿协议", "维持低事件规模", "条件变化后推进", "CAgent 恢复", "保留"],
                        ],
                    }),
                    ("p", "这一案例形成了后续通用准则：降低事件数量不是充分条件。任何 wake、IPI、完成通知或 waiter 替换优化，都必须同时证明“重复事件下降”和“首次有效事件不丢失”。只证明前者会把忙等变成静默卡死。"),
                ],
            },
            {
                "title": "无效样本：宿主磁盘不足不是内核回归",
                "blocks": [
                    ("p", "v4a/v4b 曾出现 VirtIO IoError、挂载异常和日志错误。若只看客体输出，它们很像块层并发修改引入的回归；宿主检查却发现可用空间只剩约 2.9 GiB，而复制出的 15 GB 镜像已经实际占用约 7.1 GB。故障来自宿主无法继续承载镜像写入，不属于内核 I/O 语义。"),
                    ("p", "处理方式不是在内核中加入重试或吞掉错误，而是废弃样本、换用 APFS CoW 新鲜副本，并把磁盘可用量、镜像来源和克隆方式写入运行元数据。新的 v4c 在相同内核方向下完成 CAgent 10/10，到预构建阶段约 212 秒，证明此前错误与该候选逻辑没有因果关系。"),
                    ("table", {
                        "caption": "v4 系列样本的有效性裁决",
                        "headers": ["样本", "客体现象", "宿主事实", "是否进入性能比较"],
                        "rows": [
                            ["v4a", "VirtIO/挂载异常", "空间接近耗尽", "否"],
                            ["v4b", "日志与文件系统错误", "15 GB 克隆无法稳定写入", "否"],
                            ["v4c", "CAgent 10/10", "CoW 新鲜克隆、空间充足", "是"],
                        ],
                        "note": "外部资源不足可以传播为真实 I/O 错误，但不能据此认定内核性能实现回归。"
                    }),
                    ("p", "这个反例也解释了为什么每轮构建和运行前必须清理旧产物并记录镜像哈希。镜像不是透明容器：缓存状态、完整性、宿主稀疏文件语义和剩余空间都会改变结果。没有把这些事实锁定，任何秒数和 panic 都可能指向错误对象。"),
                ],
            },
            {
                "title": "时钟参数：从 1000 Hz 到 100 Hz 的条件",
                "blocks": [
                    ("p", "在自唤醒风暴消除后，定时器抢占成为最清晰的固定税。v5 将 tick 从 1000 Hz 调至 250 Hz，并把 quantum 从约 2 ms 增至 4 ms；同一检查点由 212 秒降至 76 秒，约缩短 64%，preempt 事件从每两秒约 1.5 万降至约 4000。该幅度证明高频 tick 不是无害背景噪声，而是构建负载中的主要成本。"),
                    ("p", "继续降频只有在事件驱动唤醒已经可靠时才成立。设备完成、跨核 runnable 和远端队列都要通过 IRQ、Resched IPI 或 idle kick 唤醒目标核；否则更低 tick 会把丢通知从毫秒级延迟扩大为长期停滞。完成这些门槛后，生产配置进一步改为 100 Hz/10 ms，使八核每秒定时器陷阱由约 2000 次降至约 800 次。"),
                    ("table", {
                        "caption": "时钟与时间片演进",
                        "headers": ["配置", "tick", "quantum", "观测结果", "成立前提"],
                        "rows": [
                            ["早期", "1000 Hz", "≈2 ms", "抢占维护密集", "无"],
                            ["v5", "250 Hz", "≈4 ms", "212 s→76 s", "Waker 风暴已修"],
                            ["生产", "100 Hz", "10 ms", "全机约 800 timer trap/s", "IRQ/IPI/idle kick 闭合"],
                        ],
                    }),
                    ("p", "因此，频率不是孤立的调参项，而是唤醒协议的函数。交互型负载、网络延迟和构建吞吐对 quantum 的目标不同；RyOS 选择 100 Hz 并非宣称所有场景最优，而是在官方八核构建负载中，用事件驱动路径承担及时性，用较低周期抢占避免重复固定税。"),
                ],
            },
            {
                "title": "TLB 击落：从少发 IPI 到少找错误目标",
                "blocks": [
                    ("p", "v6 首先合并连续 TLB doorbell，减少了重复 IPI，但 ACK 数量仍高。原因在于它只改变了“敲门次数”，没有改变“谁必须开门”：每次修改仍广播到与该地址空间无关的 CPU。v7 引入 active-ASID CPU 集合，只同步当前可能缓存该地址空间翻译的核；其他核在下次进入时检查 generation 并执行本地懒失效。"),
                    ("p", "同一检查点由 76 秒降至 57.3 秒，约再缩短 24.6%；相对 v4c 累计约缩短 73%。每窗口 TLB target 从 868–973 降至 63–86，等待量从 109–388 万降至约 0.5–1.5 万。v9 又把异步 TLB/epoch doorbell 改成空→非空才触发，一次窗口可合并 1232 个通知。"),
                    ("table", {
                        "caption": "TLB 优化从事件合并到目标收缩",
                        "headers": ["阶段", "主要变化", "target/等待", "墙钟检查点", "结论"],
                        "rows": [
                            ["v6", "doorbell 合并", "ACK 仍高", "改善有限", "合并不是根因"],
                            ["v7", "active-ASID + generation", "target 63–86；等待 0.5–1.5 万", "57.3 s", "目标集合才是主因"],
                            ["v9", "空→非空触发", "单窗合并 1232 通知", "保持活性", "进一步削减敲门"],
                        ],
                    }),
                    ("p", "这套协议的语义边界是：目标收缩不能遗漏仍可能使用旧翻译的 CPU；ACK 不能在本地失效前发布；旧帧不能在全部目标确认前回收。性能来自更精确的事实集合，而不是弱化同步。"),
                ],
            },
            {
                "title": "局部指标改善但整体变慢：v13 反例",
                "blocks": [
                    ("p", "页表、fault-around 和 I/O 批次优化后，一组候选出现反直觉结果：full-ASID 从 36,225 降至 1,676，page fault 从 736,114 降至 386,381，block 事件从 35,074 降至 11,525；但 0→100 却由 v20 的 456 秒增加至 v13 的 609.309 秒，回归约 33.6%。"),
                    ("p", "调度计数揭示了被单项指标遮蔽的新成本。v13 的 request/yield/solo 为 68,440/5,648/65,480，而 v20 为 40,850/21,502/29,914。候选虽然减少缺页和块事件，却让大量空队列或单任务状态仍请求抢占；CPU 少做了某类“可见工作”，却多做了调度维护。"),
                    ("table", {
                        "caption": "v13 的反直觉回归",
                        "headers": ["指标", "v20", "v13", "表面判断", "整体裁决"],
                        "rows": [
                            ["0→100", "456 s", "609.309 s", "—", "回归 33.6%"],
                            ["full-ASID", "36,225", "1,676", "显著改善", "不足以抵消调度税"],
                            ["page fault", "736,114", "386,381", "显著改善", "不是唯一预算"],
                            ["request/solo", "40,850/29,914", "68,440/65,480", "明显恶化", "解释整体方向"],
                        ],
                    }),
                    ("p", "该反例把“优化”重新定义为净成本下降。插件、探针和墙钟必须同时核对：事件减少可能来自工作迁移、统计口径变化或活性下降；只有完整工作量仍成功、总动态预算下降且静默 A/B 改善，才能把局部变化写成真实收益。"),
                ],
            },
            {
                "title": "官方闭环：两个阶段和两种架构同时领先",
                "blocks": [
                    ("p", "2026 年 7 月 30 日官方复测最终闭合全部目标：RISC-V64 与 LoongArch64 的 BuildStorm 各得 180.0 分，CAgent 各得 199.1 分，总分 758.2/758.2。RV Phase1 为 49 分 44 秒、Phase2 为 1494.10 秒；LA Phase1 为 45 分 34 秒、Phase2 为 1438.44 秒。"),
                    ("p", "相对组委会最新 Linux 参考，计分的 Phase2 分别缩短 7.55% 和 27.54%；把不计分但受平台总超时约束的 446 工具预构建也纳入，完整链路分别缩短 12.59% 和 28.92%，双架构合计缩短 2342.76 秒，即 21.31%。因此最终结论不是“某个热函数更快”，而是两个阶段、两种架构和功能测试同时闭合。"),
                    ("table", {
                        "caption": "从原始长线到官方满分的尺度变化",
                        "headers": ["节点", "RV/通用结果", "LA 结果", "结论性质"],
                        "rows": [
                            ["原始长线", "Phase1 484m42s", "尚未形成可比基线", "确认数量级问题"],
                            ["早期生产", "0→100 由 25m11s 降至 6m42s", "发现 PCI/TLB 专项", "定位主要固定税"],
                            ["官方最终", "完整链 4478.10s", "完整链 4172.44s", "双架构满分且领先 Linux"],
                        ],
                    }),
                    ("p", "满分不是优化过程的替代证据。历史日志解释为什么这些结果可信：每个主要转折都有无效样本裁决、短边界归因、完整工作量回归和架构专属审查。没有这些中间证据，最终秒数只能说明这一次跑得快，不能说明内核为何快、是否能够复现。"),
                ],
            },
        ],
    },
    {
        "title": "多核调度与地址翻译的协议成本",
        "intro": (
            "构建负载会把调度、信号和 TLB 路径执行数百万次。这里把这些路径视为协议而非函数："
            "每一次唤醒、入队、地址空间切换和失效确认都必须有唯一所有者与可量化成本。"
        ),
        "sections": [
            {
                "title": "可运行任务的唯一入队状态",
                "blocks": [
                    ("p", "异步任务可以被设备中断、timer、信号、futex、网络和其他 CPU 同时唤醒。若每个来源都直接 push 队列，同一 TaskBlock 可能重复入队；若只扫描队列判断任务是否已存在，检查与插入之间仍有竞态。RyOS 用原子状态表达任务是否已在队列或正在执行，只有成功完成状态转换的一方拥有入队权。"),
                    ("p", "执行器区分本地队列、可窃取队列和固定 CPU 的 pinned 路径。普通任务优先保留本地缓存局部性，空闲核再从其他在线核窃取；与设备或 per-CPU 状态绑定的任务不进入可窃取集合。迁移目标始终与 online mask 相交，编译期最大核数不能替代真实上线事实。"),
                    ("listing", {
                        "path": "os/src/executor/mod.rs · 入队协议摘要",
                        "lang": "Protocol",
                        "lines": [
                            "wake(task): atomically IDLE/RUNNING -> QUEUED",
                            "if transition fails: another owner already carries the wake",
                            "choose target only from ONLINE CPUs",
                            "publish queue node before Resched IPI / idle kick",
                            "consumer pops once and changes QUEUED -> RUNNING",
                            "Pending without a new wake changes RUNNING -> IDLE",
                        ],
                        "caption": "唯一入队所有权与通知顺序"
                    }),
                    ("p", "这一状态机同时约束去重和活性。重复 wake 可以被合并，但从无任务到有任务的边沿必须产生通知；任务返回 Pending 前必须先完成 waiter 登记，否则事件落在登记之前会永久丢失。"),
                ],
            },
            {
                "title": "WakerCell：取消堆分配而不丢唤醒",
                "blocks": [
                    ("p", "旧 WakerCell 通过 AtomicPtr<Box<Waker>> 保存等待者，每次 register 都可能分配和释放 Box，并无条件唤醒被替换的旧 Waker。插件与 perfdiag 将 epoll/eventfd/UDP 的登记链锁定为高频路径；同任务反复登记会制造分配、析构和自唤醒三重固定税。"),
                    ("p", "common3 改为 IRQ-safe 短锁内保存 Option<Waker>。新旧 Waker 属于同一任务时只替换引用，不触发自唤醒；不同等待者替换时，旧 Waker 在释放锁后被唤醒；若 wake 先于 register 到达，则 pending 位使新登记立即获得补偿。锁内不调用 wake，避免递归进入执行器。"),
                    ("table", {
                        "caption": "WakerCell 的并发情况",
                        "headers": ["交错", "旧成本/风险", "新处理", "保持的不变量"],
                        "rows": [
                            ["同任务重复 register", "Box 分配+自唤醒", "原位替换", "等待者身份不变"],
                            ["不同任务替换", "无条件 wake", "锁外唤醒旧 waiter", "替换不丢通知"],
                            ["wake 先发生", "可能早于登记", "设置 pending", "下一登记立即消费"],
                            ["cancel 与 wake 竞争", "悬空 Box 风险", "短锁内唯一摘除", "对象生存期闭合"],
                        ],
                    }),
                    ("p", "该修改与信号空位图快路、固定 heap size class 一起作为 common3 批次完成同暖盘静默全量 A/B。批次由 2735.28 秒降至 1924.05 秒，但论文不把 29.66% 拆分为 WakerCell 的单项收益；这正是避免从相关批次伪造精确归因的边界。"),
                ],
            },
            {
                "title": "SignalIntrFut：最高频无信号路径必须是常数时间",
                "blocks": [
                    ("p", "旧插件基线中，SignalIntrFut::poll 的两个基本块分别消耗约 9.10B 条内核动态指令，合计约 18.2B，占内核指令约 6.76%。多数 poll 发生在“没有可交付信号”的正常等待状态，旧实现仍固定扫描 1..=64，导致无事件路径比真实信号处理更昂贵。"),
                    ("p", "新实现先计算 pending 与 mask 的可交付位图；为空时 O(1) 返回，非空时只遍历置位 bit，并继续过滤 SIG_IGN。后续实时信号、SIGKILL/SIGSTOP mask 规则和备用信号栈修复保留了这一快路：普通位图没有命中后才检查实时队列，没有恢复固定 64 次扫描。"),
                    ("table", {
                        "caption": "信号轮询热路的语义分层",
                        "headers": ["层", "条件", "工作", "为何不能省略"],
                        "rows": [
                            ["退出门", "exit_requested", "立即打断阻塞", "组退出必须可达"],
                            ["普通信号快路", "deliverable bitmap==0", "O(1) 返回", "最常见路径"],
                            ["普通信号慢路", "存在置位 bit", "遍历置位并过滤", "保持 ignore/mask"],
                            ["实时信号", "普通位图未命中", "检查有序队列", "保持排队与顺序"],
                        ],
                    }),
                    ("p", "common3 与最新版的短插件对比中，该函数均未再进入 top 60 基本块；最新版总客体指令、内核指令和 trap 还分别下降 5.53%、2.52% 和 4.89%。这组不同编译尾单元的样本只能否定“出现明显指令级回归”，不能冒充严格同边界 A/B。"),
                ],
            },
            {
                "title": "抢占、让出与 solo 状态",
                "blocks": [
                    ("p", "执行器中的 yield、preempt 和 wake 表面上都能让其他任务运行，但成本和语义不同。timer preempt 是周期性保险；显式 yield 表示当前任务愿意让出；wake 表示外部条件发生变化。若单任务状态仍持续请求抢占，CPU 会在没有可替代任务时保存和恢复同一上下文。"),
                    ("p", "RyOS 通过本地 runnable 数、远端通知和 idle mask 区分这些状态。只有存在竞争者或时间片真正过期时才请求调度；任务变为 runnable 后再决定是否向目标核发送 Resched IPI。空队列/单任务提示不能被统计成“调度成功”，否则 v13 那种局部指标变好而整体变慢的回归会被掩盖。"),
                    ("table", {
                        "caption": "调度动作的触发边界",
                        "headers": ["动作", "触发事实", "无效触发的代价", "检查"],
                        "rows": [
                            ["timer preempt", "时间片耗尽且存在竞争", "保存/恢复同一任务", "runnable/solo"],
                            ["yield", "任务主动让出", "过度轮转", "队列非空"],
                            ["remote wake", "目标核由空转变为可运行", "冗余 IPI", "空→非空边沿"],
                            ["work steal", "本核空闲、远端可窃取", "破坏局部性", "在线核与任务属性"],
                        ],
                    }),
                    ("p", "100 Hz 生产 tick 的正确性基础正是这些事件边界已经闭合。若以后改变核数、工作负载或网络时延目标，需要重新测量，而不是把 100 Hz 当成跨场景常量。"),
                ],
            },
            {
                "title": "地址空间驻留集合与 generation",
                "blocks": [
                    ("p", "TLB shootdown 的目标不是所有在线 CPU，而是可能持有该地址空间旧翻译的 CPU。处理器切入 UserAddrSpace 时登记当前 ASID/generation，切出时更新驻留事实；页表修改读取该集合形成目标 mask。本核先完成 PTE 发布和失效，远端消费 mailbox 后再 ACK。"),
                    ("p", "没有被选为同步目标的 CPU 不能永久忽略变化。地址空间 generation 每次语义修改递增；CPU 下次进入时比较自己缓存的 generation，落后则执行本地失效后再恢复用户态。这样把立即广播缩小到真实活动集合，把不活动核的工作延迟到它真正再次使用地址空间的边界。"),
                    ("listing", {
                        "path": "os/src/smp/tlb.rs · generation 协议",
                        "lang": "Protocol",
                        "lines": [
                            "modify PTEs; publish writes",
                            "new_generation = mm.generation + 1",
                            "targets = mm.active_cpu_mask & ONLINE_MASK",
                            "invalidate local; enqueue remote requests",
                            "wait for ACK from targets before reclaim",
                            "on later mm entry: local_gen < new_generation => local flush",
                        ],
                        "caption": "活动地址空间与懒失效协同"
                    }),
                    ("p", "active mask 是性能优化，也是正确性数据结构。清得过早会漏 shootdown，永不清理会退化为广播；因此进入、切出、任务迁移、fork/exec 和退出都要在同一协议中更新。"),
                ],
            },
            {
                "title": "mailbox、doorbell 与 ACK 的分工",
                "blocks": [
                    ("p", "mailbox 保存权威请求，doorbell 只负责让目标核尽快消费。把两者混成一个计数会产生两类错误：连续请求重复发送 IPI；或为减少 IPI 而跳过仍未消费的请求。RyOS 只在 mailbox 从空变为非空时发送 doorbell，目标核排空后再清除边沿状态。"),
                    ("p", "LA Phase2 基线中 drain_tlb_mailbox 被调用约 224.16M 次，其中空邮箱路径约 223.33M 次，空率 99.6285%。这并不表示可以删除 drain：它主要位于同步 ACK 等待中的双向互助循环，等待方同时帮助消费自己收到的请求，避免两个 CPU 互相等待。历史稀疏 drain A/B 反而使内核指令增加 58.56%。"),
                    ("table", {
                        "caption": "TLB 通知协议中各对象的职责",
                        "headers": ["对象", "权威内容", "允许合并", "不可越过的边界"],
                        "rows": [
                            ["mailbox", "地址空间/范围/generation", "相容请求可批量", "请求不可静默丢失"],
                            ["doorbell/IPI", "“有新工作”边沿", "空→非空一次", "不能代替请求本身"],
                            ["drain", "消费并执行本地失效", "可批量排空", "ACK 前必须完成"],
                            ["ACK", "目标已观察并失效", "按 batch 聚合", "回收旧帧前全部到达"],
                        ],
                    }),
                    ("p", "插件候选把 mailbox drain 动态指令由 7.192B 降至 2.609B，TLB sync 由 3.088B 降至 0.997B，IPI 由 766,903 降至 203,412；这些下降来自上游请求数量和目标范围收缩，而不是删除 ACK 语义。"),
                ],
            },
            {
                "title": "VMA 前驱查询与缺页提交点",
                "blocks": [
                    ("p", "缺页路径先要确定地址所在 VMA。旧 RangeMap 在多个调用点重复进行 BTree 范围下降，候选改为单边 upper-bound 前驱查询，并让调用者复用一次结果。LA 完整插件中，全内核旧 range descent 从 4.520B 降至 0.816B；新增 upper-bound 为 2.396B，新旧前驱查询合计下降 28.92%。"),
                    ("p", "查询优化不能改变半开区间语义。地址等于区间起点、终点、相邻区间边界和空树都由单元测试覆盖；返回前驱后仍检查 addr < end。缺页随后按匿名读、匿名写、COW 和文件页分类，先准备页面，再在页表锁内提交 PTE，最后按旧翻译是否存在选择本地快路或同步 shootdown。"),
                    ("table", {
                        "caption": "缺页路径中的准备与提交",
                        "headers": ["阶段", "允许失败", "可见状态", "失败处理"],
                        "rows": [
                            ["VMA 查询", "非法地址/权限", "无修改", "SIGSEGV/错误"],
                            ["页面准备", "OOM/I/O", "新页尚未发布", "释放临时资源"],
                            ["PTE 提交", "应由锁内不变量保证", "新翻译开始可见", "内部破坏则 panic"],
                            ["TLB 同步", "远端异常", "旧翻译可能仍存在", "有界等待后暴露"],
                            ["旧页回收", "不再失败", "依赖全部 ACK", "最后执行"],
                        ],
                    }),
                    ("p", "LA batch1 使 vm-space tagged 写路径下降 53.30%，scope shootdown 下降 86.71%，全内核 INVTLB 下降 38.92%。这些数据把“更少树下降”“更少 PTE 写入”“更少同步”连成一条完整因果链。"),
                ],
            },
        ],
    },
    {
        "title": "文件系统、页缓存与构建长尾",
        "intro": (
            "Cargo 构建把目录遍历、小文件读取、文件映射、链接输出和 fsync 叠加在同一窗口。"
            "本章说明 RyOS 如何在异步 I/O 中保持唯一完成语义，并区分已经排除的块队列瓶颈与仍需关注的局部性成本。"
        ),
        "sections": [
            {
                "title": "块请求的所有权：等待完成而不是等待入队",
                "blocks": [
                    ("p", "IoRequest 从描述符准备、virtqueue 发布、设备执行、used ring 回收直到 waiter 唤醒，跨越多个所有者。Future 被取消只能取消等待，不能提前释放设备仍可能 DMA 的缓冲；IRQ 路径只能完成一次，重复 token、未知 token 或重复回收都属于内核不变量破坏。"),
                    ("p", "同步写的语义也不能停在 QUEUED。若同一 sector 的旧写只保证入队，新写和设备完成可能重排；旧 generation 的完成 guard 还可能清掉新 generation 的 dirty 状态。正确设计需要 ticket 明确 RESERVED→QUEUED→OK/ERR/CANCELLED，并把完成状态绑定 sector 与 generation。"),
                    ("listing", {
                        "path": "BlockCache / IoRequest · 建议的完成协议",
                        "lang": "Protocol",
                        "lines": [
                            "reserve ticket(sector, generation)",
                            "publish descriptors and move RESERVED -> QUEUED",
                            "device completion owns QUEUED -> OK/ERR",
                            "synchronous caller waits terminal state, not enqueue",
                            "completion clears dirty only for its generation",
                            "new writer observes and chains older ticket",
                        ],
                        "caption": "块写入代际与完成状态"
                    }),
                    ("p", "早期性能数据表明 qfull=0、direct_flush=0，前台读等待累计约 17.925 core-seconds，因此扩大队列或强制直接 flush 不是 Phase2 第一大头。协议仍必须正确，因为构建末尾的链接和 fsync 会把任何完成顺序错误放大为文件损坏或随机重建。"),
                ],
            },
            {
                "title": "FilePageCache：一个 miss 只有一个填充者",
                "blocks": [
                    ("p", "同一 inode/page 的并发 miss 若各自发起读盘，会重复 I/O 并使后完成者覆盖先完成者。RyOS 先在缓存中安装未就绪 Page，占位成功者成为 leader，其余任务成为 follower；leader 完成 I/O 后发布 ready 或 failed 并唤醒全部等待者。"),
                    ("p", "异步取消是 single-flight 最危险的路径。leader 可能被信号打断、任务退出或 Future 丢弃；如果占位仍留在缓存，follower 会永久等待。取消守卫在未提交时发布失败、删除仍由自己拥有的占位并唤醒 follower。删除前复核 Arc 身份，防止迟到 leader 删除后来的成功页面。"),
                    ("table", {
                        "caption": "页缓存填充状态机",
                        "headers": ["状态", "所有者", "允许的下一步", "等待者观察"],
                        "rows": [
                            ["Absent", "缓存", "安装 Filling", "重新查找"],
                            ["Filling", "唯一 leader", "Ready/Failed", "登记 Waker"],
                            ["Ready", "缓存 Page", "读/写/mmap 共享", "立即使用"],
                            ["Failed", "失败发布者", "删除后重试", "传播错误或竞选 leader"],
                        ],
                    }),
                    ("p", "read/write 与 mmap 共用同一权威 Page，避免文件接口和映射各维护一份数据。MAP_SHARED 修改进入 inode dirty 状态；MAP_PRIVATE 首写走 COW，不能把私有修改回写到共享缓存。"),
                ],
            },
            {
                "title": "ext4 元数据事务与锁序",
                "blocks": [
                    ("p", "ext4 的 inode、extent、目录项、位图和块缓存有不同锁域。单一全局锁虽然容易保证顺序，却会把 8–12 核并行构建压成串行；完全拆锁又会让 rename、unlink、文件增长和链接数更新观察到部分状态。RyOS 以短元数据事务固定对象锁序，真正块 I/O 在持有稳定对象引用后移到锁外等待。"),
                    ("p", "同一磁盘 inode 号必须对应唯一内存 Inode 实例，否则两个打开路径会拥有不同页缓存、dirty 状态和元数据锁。Dentry cache 只缓存名字关系，不能成为 inode 内容的第二权威。目录更新完成后，缓存失效与链接数变化在同一事务边界发布。"),
                    ("table", {
                        "caption": "ext4 主要对象与并发责任",
                        "headers": ["对象", "保护内容", "可在锁内执行", "必须移到锁外"],
                        "rows": [
                            ["Inode", "大小、链接数、extent 根", "短元数据更新", "块读取/写回"],
                            ["Dentry/目录", "名字到 inode 的关系", "查找与发布", "目录块 I/O"],
                            ["FilePageCache", "内容页和 dirty", "状态转换", "填充/回写 Future"],
                            ["BlockCache", "块代际与完成", "ticket 发布", "设备等待"],
                        ],
                    }),
                    ("p", "历史“349/446 ext4 panic”没有对应保存日志，不能作为已经锁定的 ext4 根因。论文只保留能够由原始 panic、对象身份和调用栈闭合的故障；这避免因为一句历史描述在错误子系统长期投入。"),
                ],
            },
            {
                "title": "写回局部性：队列不满不等于 I/O 已最优",
                "blocks": [
                    ("p", "focused 数据曾记录约 1376 个实际页面却形成 1373 个 run；在聚合累计超过 2.3 万页时，约 99.4% 仍是单页 run。候选集合常有 204–308 页，却只形成 99–115 个碎片 run。块队列没有 QueueFull，只能证明设备入口未饱和，不能证明请求已经充分合并。"),
                    ("p", "碎片来自先按 hash shard 选择 dirty 页，连续的 file offset 或 sector 被打散；上层 batch 又一度只有约 8 页，而底层 64 KiB 请求可容纳 16 个 4 KiB 页面。更合理的流程是跨 shard 收集有限候选，按 inode/offset 或 sector 排序，形成最多 16 页的 run，再保持最多 8 个请求并行。"),
                    ("table", {
                        "caption": "写回吞吐的两层并行",
                        "headers": ["层次", "目标", "上限示例", "错误做法"],
                        "rows": [
                            ["请求内部", "相邻页合并", "16×4 KiB=64 KiB", "单页请求"],
                            ["请求之间", "设备并行", "最多 8 个 inflight", "大锁内串行等待"],
                            ["选择策略", "保持 offset 局部性", "跨 shard 有界收集", "按 hash 顺序直接提交"],
                            ["完成语义", "generation 唯一清理", "ticket 链", "旧完成清新 dirty"],
                        ],
                    }),
                    ("p", "该方向必须与写入 ticket 一起设计。单独扩大 batch 可能放大错误重排；单独加锁又会失去多路并发。性能和语义在这里不是二选一，而是共同要求更清晰的所有权。"),
                ],
            },
            {
                "title": "pipe、futex 与事件等待的长尾",
                "blocks": [
                    ("p", "构建系统频繁创建 pipe、线程和子进程。早期 focused 探针把 pipe2、clone 和 clone3 合并为 spawn，因此 250–670 ms 长尾是真实现象，却不能直接归因。若在未拆分前重写 fork 或 pipe，会把统计分类缺陷误当成内核根因。"),
                    ("p", "一个可检验假设是 RingBuffer::new 立即分配并清零 64 KiB，较大分配落到全局堆锁；高并发 rustc 创建管道时形成锁与 zero-fill 长尾。验证应先把三个 syscall 分开，按大小类别低采样记录分配等待和清零字节，再决定使用懒分配、分页 ring 或专用池。"),
                    ("table", {
                        "caption": "spawn 长尾的取证顺序",
                        "headers": ["步骤", "记录", "通过条件", "之后才允许的修改"],
                        "rows": [
                            ["syscall 拆分", "pipe2/clone/clone3 各自分布", "长尾归属稳定", "选择子系统"],
                            ["分配拆分", "size class/锁等待/zero bytes", "与长尾同对象闭合", "懒分配或池化"],
                            ["语义回归", "EINTR/close/fork 交错", "无丢唤醒与泄漏", "批量落地"],
                            ["静默 A/B", "同工作量完整成功", "净收益显著", "保留"],
                        ],
                    }),
                    ("p", "futex、epoll 和 pipe 的 waiter 都遵循相同边界：先登记，再复查条件；signal/timeout/cancel 竞争时只允许一个路径摘除节点；唤醒后重新检查条件，不能把一次 wake 当成操作已经完成。"),
                ],
            },
            {
                "title": "为何不继续扩大块队列和堆弹夹",
                "blocks": [
                    ("p", "优化审计必须记录停止理由。perfdiag 中块层 qfull=0、direct_flush=0，说明队列容量不是当前限制；分配器弹夹命中 6,250,314 次、未命中 6,963 次，命中率约 99.89%，buddy fallback 仅 348 次。继续扩大两者只会增加驻留内存和并发状态复杂度。"),
                    ("p", "插件又显示 memcpy 16.47 GB、memset 17.58 GB，但字节量本身不等于冗余。页复制、用户拷贝和私有页清零具有语义；只有结合返回地址、调用点和 A/B 才能判断是否可以改变。LA batch1 中 memcpy 字节量下降 26.01%，memset 上升 51.01%，总指令仍下降，说明成本被有意识地从跨核复制转成了本地首次清零。"),
                    ("table", {
                        "caption": "已经降级的 I/O 与分配方向",
                        "headers": ["方向", "动态事实", "理论收益上界", "裁决"],
                        "rows": [
                            ["块队列扩容", "qfull=0", "接近零", "停止"],
                            ["强制 direct flush", "direct_flush=0", "无证据", "停止"],
                            ["扩大 heap magazine", "命中率 99.89%", "极低", "停止"],
                            ["盲目替换 memcpy/memset", "字节量高但语义混合", "无法由总量推出", "只做调用点归因"],
                        ],
                    }),
                    ("p", "“还有热点”不是继续修改的理由。任何剩余成本都要同时满足动态占比高、可剥离部分明确、正确性风险可控和短 A/B 可证伪四个门槛。"),
                ],
            },
            {
                "title": "关机与持久化完成链",
                "blocks": [
                    ("p", "测试程序完成并不意味着磁盘状态已经稳定。页缓存 dirty、ext4 元数据、BlockCache 请求和 virtqueue used ring 可能仍在推进；若 QEMU 立即退出，下一轮镜像会带着半完成状态，表现为随机重建、文件缺失或 freshness 失效。"),
                    ("p", "RyOS 的关机路径依次阻止新工作进入，等待文件页回写，提交 ext4 元数据，等待块请求终态，再停止设备和 CPU。每一层只等待自己拥有的完成事件，不能用固定 sleep 猜测 I/O 已完成。错误向上返回；关键完成计数下溢或重复完成则决定性终止。"),
                    ("listing", {
                        "path": "关机与暖盘持久化协议",
                        "lang": "Protocol",
                        "lines": [
                            "freeze new user submissions",
                            "flush dirty file pages and wait completion",
                            "commit filesystem metadata and inode state",
                            "drain BlockCache generations / virtqueue tickets",
                            "verify no in-flight DMA owned by device",
                            "sync image; emit completion marker; stop QEMU",
                        ],
                        "caption": "可复用镜像的持久化完成链"
                    }),
                    ("p", "暖盘 smoke test 曾发现 signal-hook、rustls 和 network-interface 仍重新编译，说明 444/446 的半成品盘即使存在 tg-xtask 文件也不完整。最终 freshness 必须以重启后的真实执行和零重建行为证明，而不是检查单个二进制是否存在。"),
                ],
            },
        ],
    },
    {
        "title": "LoongArch64 迁移：共享机制与架构事实",
        "intro": (
            "RISC-V64 的成功经验能够缩短 LoongArch64 的探索，但不能把 CSR、TLB、异常和设备语义"
            "机械复制。本章说明哪些机制直接共享、哪些必须重新证明，以及 LA Phase2 如何用插件形成决定性 A/B。"
        ),
        "sections": [
            {
                "title": "迁移分类：共享、重证与不迁移",
                "blocks": [
                    ("p", "执行器唯一入队、ThreadSet 生命周期、页缓存 single-flight、WakerCell、VMA 查询和块请求所有权属于上层机制，可以在双架构共享。页表项位定义、异常号、TLB refill、INVTLB 粒度、IPI payload、timer clear、PCI 中断和 FP/SIMD 上下文属于架构事实，必须由 LA 反汇编和运行证据重新证明。"),
                    ("p", "第三类方向明确不迁移：依赖 RISC-V 指令或 SBI 扩展、只针对 RV 页表层级、或缺少高收益数据的微优化。迁移的目标不是让两个目录看起来对称，而是让上层协议相同、底层实现各自忠实。"),
                    ("table", {
                        "caption": "RV→LA 优化迁移矩阵",
                        "headers": ["类别", "代表机制", "处理", "验证"],
                        "rows": [
                            ["直接共享", "Waker、ThreadSet、PageCache", "同一源码协议", "双架构构建+工作负载"],
                            ["LA 重证", "PTE、INVTLB、refill、IPI", "架构专属实现", "反汇编+插件分类"],
                            ["能力相关", "FP/LSX/LASX、HWCAP", "按任务懒状态", "首用/迁核/fork/signal"],
                            ["不迁移", "RV 指令/SBI 专项", "保持隔离", "编译条件审计"],
                        ],
                    }),
                    ("p", "这一分类避免两种常见错误：因为共享代码能编译就假定运行语义一致；或因为架构不同而重复实现整个上层协议。"),
                ],
            },
            {
                "title": "异常入口、TLB refill 与页对语义",
                "blocks": [
                    ("p", "RISC-V 从 scause 解码异常，LoongArch 从 ESTAT/ECODE 解码，并拥有独立软件 TLB refill 入口。LA 的页表遍历使用 LDDIR/LDPTE/TLBFILL 等架构机制，INVTLB 操作数和 page pair 粒度也不同。插件若沿用 RV 异常表，会把 syscall、缺页和中断统计到错误类别。"),
                    ("p", "因此 LA 插件长跑前先用短确定性负载校准：分别触发 syscall、fetch/load/store fault、timer、IPI、refill 和恢复路径，核对每类事件与内核探针一一闭合。页表修改则区分 invalid→valid 新叶、既有叶权限变化、PPN 替换和 pair 范围失效，不能一律全 ASID。"),
                    ("table", {
                        "caption": "双架构地址翻译的共同协议与不同操作",
                        "headers": ["层次", "RISC-V64", "LoongArch64", "共享不变量"],
                        "rows": [
                            ["异常来源", "scause", "ESTAT/ECODE", "先准确分类"],
                            ["页表/翻译", "Sv39 + satp", "多级页表 + refill CSR", "PTE 先发布"],
                            ["本地失效", "sfence.vma", "INVTLB", "ACK 前完成"],
                            ["远端通知", "SBI/软件 IPI", "IOCSR IPI", "mailbox 权威"],
                        ],
                    }),
                    ("p", "官方满分说明最终协议在真实长构建中成立；插件和反汇编则解释它不是偶然通过。"),
                ],
            },
            {
                "title": "PCI/PCH-PIC：设备能枚举不等于中断能推进",
                "blocks": [
                    ("p", "LA 早期性能明显落后的一项根因是 PCI interrupt-map 与官方 QEMU 设备树不匹配。设备可以被枚举、virtqueue 也能发布描述符，但块完成中断没有进入正确 PCH-PIC 路径，I/O 退化为轮询；内核仍在运行，因此表面上更像“LA TCG 很慢”而不是中断错误。"),
                    ("p", "修复兼容 PCH-PIC 单 cell 映射，并分别验证设备 IRQ 号、路由、确认和 used ring 回收。上层 virtio 块完成协议与 RV 共享，只有总线发现和中断控制器专属。诊断时必须记录 IRQ 进入、descriptor token 和 waiter 唤醒三点，单看 PCI 枚举成功不足以闭合。"),
                    ("table", {
                        "caption": "LA virtio PCI 中断链的验证点",
                        "headers": ["环节", "证据", "缺失时现象", "责任层"],
                        "rows": [
                            ["设备树解析", "interrupt-map/cell", "路由错误", "HAL/PCI"],
                            ["PCH-PIC/EIOINTC", "pending/ack", "IRQ 不达或风暴", "HAL IRQ"],
                            ["virtqueue", "used index/token", "请求永不完成", "驱动"],
                            ["执行器", "Waker/任务恢复", "IRQ 有但用户等待", "异步机制"],
                        ],
                    }),
                    ("p", "这也是统一抽象层的边界：抽象能让块驱动请求相同的“注册中断”，却不能替设备树解析和控制器语义做双向保证。架构端必须以官方启动参数下的真实设备拓扑验证。"),
                ],
            },
            {
                "title": "FP、LSX/LASX 与信号帧生命周期",
                "blocks": [
                    ("p", "LA 的扩展寄存器体量大，若每次上下文切换都无条件保存 LASX，会给从未执行向量指令的编译任务施加固定税。RyOS 启动时关闭扩展使能，任务首次执行相应指令时通过 disabled 异常建立状态并重试；只有已使用任务在切出、迁核、fork 和 signal frame 前保存。"),
                    ("p", "正确性审查同时发现 mcontext 偏移需 16 字节对齐、嵌套 SA_ONSTACK 不能重复从栈顶覆盖外层现场、完整 LASX 帧必须在写入前验证备用栈区间、sigreturn 必须恢复 FP/SIMD 状态。CPU 不支持 LASX 时在能力探测阶段断言，而不是等内核执行向量保存指令后随机失败。"),
                    ("table", {
                        "caption": "LA 扩展状态的生命周期事件",
                        "headers": ["事件", "从未使用任务", "已使用任务", "关键检查"],
                        "rows": [
                            ["首次执行", "disabled trap 建立状态", "—", "CPUCFG 能力"],
                            ["上下文切换", "不保存大状态", "保存/恢复", "任务所有权"],
                            ["fork", "保持未使用", "复制可见状态", "父子语义"],
                            ["signal", "无伪造扩展", "写入对齐 frame", "栈边界/嵌套"],
                            ["exec", "清除旧状态", "清除旧状态", "新映像隔离"],
                        ],
                    }),
                    ("p", "HWCAP 只公布已经由内核保存语义和用户 ABI 共同验证的能力。内核能执行某条指令不等于动态加载器可以安全选择相应实现。"),
                ],
            },
            {
                "title": "ThreadSet 竞态在 LA Phase1 中暴露",
                "blocks": [
                    ("p", "LA Phase1 formal-v1 的 panic 位于 ThreadSet::remove_already_not_alive：missing tid 850。冻结 ELF 反汇编证明 exit_started CAS 已存在，排除了同一 TaskBlock 重复进入 do_exit；事件序列则显示 alive==0 被过早解释为“全部退出清理完成”。"),
                    ("p", "真实交错是：线程 A 开始退出并进入耗时 VM 清理；线程 B 使 alive 变为 0，父进程 wait/reap 清空 ThreadSet；A 最后删除自己时 tid 已不存在。修复增加 exit_cleanup_inflight 与 process_cleanup_done，只有 alive==0、inflight==0、done==true 同时成立才唯一发布 Ready/SIGCHLD。"),
                    ("table", {
                        "caption": "formal-v2 对 ThreadSet 根修的闭合证据",
                        "headers": ["指标", "结果", "说明"],
                        "rows": [
                            ["Phase1 窗口", "221 s", "唯一 begin/end"],
                            ["Panic/插件错误", "0/0", "无内部失败"],
                            ["map/touch/unmap", "各 320", "生命周期对称"],
                            ["rustc begin/end", "32/32", "并发任务闭合"],
                            ["页事件与 pte-post", "43,072/43,072", "逐条匹配"],
                            ["总/内核指令", "32.248B/27.179B", "同一冻结输入"],
                        ],
                    }),
                    ("p", "该错误先在 LA 被稳定触发，不表示抽象层只在 LA 错。不同 TCG、页表和调度时序扩大了同一上层竞态；根修位于共享 ThreadSet 协议，因此也提高 RV 的正确性。"),
                ],
            },
            {
                "title": "LA Phase2 batch1 的决定性 A/B",
                "blocks": [
                    ("p", "LA Phase2 使用同一暖盘、16 GiB/8 vCPU，以及唯一 BUILDSTORM_BEGIN 到唯一 BUILDSTORM_COMPILE 边界比较基线与 batch1。候选批量落地单次 VMA 查询、RangeMap 前驱 cursor、写缺页不预装 sibling ZERO_PAGE、删除 fault-around 推测性 op5，以及仅 LA 启用的 child-first 一次调度机会。"),
                    ("p", "客体正式构建由 2209.15 秒降至 1484.11 秒，缩短 32.82%；内核动态指令下降 18.34%，Guest 总指令下降 2.21%。TLB sync、mailbox drain 和 IPI 分别下降 67.72%、63.72% 和 73.48%；fault-around op5/dbar0 归零，全内核 INVTLB 下降 38.92%。"),
                    ("table", {
                        "caption": "LA batch1 的关键动态变化",
                        "headers": ["指标", "基线", "候选", "变化"],
                        "rows": [
                            ["正式构建", "2209.15 s", "1484.11 s", "−32.82%"],
                            ["Guest 指令", "765.120B", "748.177B", "−2.21%"],
                            ["内核指令", "92.191B", "75.287B", "−18.34%"],
                            ["TLB sync", "3.088B", "0.997B", "−67.72%"],
                            ["mailbox drain", "7.192B", "2.609B", "−63.72%"],
                            ["IPI", "766,903", "203,412", "−73.48%"],
                            ["INVTLB", "9,390,359", "5,735,447", "−38.92%"],
                        ],
                    }),
                    ("p", "memset 指令和字节量上升 46.55%/51.01%，memcpy 下降 18.86%/26.01%。负项没有被隐藏：候选把部分“复制共享页并跨核失效”转换为“首次写入时本地清零私有页”，在计入新增清零后仍取得净下降。"),
                ],
            },
            {
                "title": "何时停止 LA Phase2 继续优化",
                "blocks": [
                    ("p", "batch1 后剩余热点按 Guest 总指令计算：memcpy 1.692%，memset 0.558%，最大 BTree insert 单态集合 0.399%，mailbox drain 0.349%，UserTaskFut::poll 0.348%，新 upper-bound 0.320%。这些数值还是把整个函数预算错误地视为可消除成本的绝对上界。"),
                    ("p", "memcpy 对应 23.111 GiB 必需字节量，安全标量余量不足 1% Guest；全局 LSX/LASX 加速会与惰性向量状态冲突。memset 对应首次私有页清零，不能跳过。mailbox drain 是 ACK 正确性路径，历史稀疏化产生负 A/B。新 upper-bound 已经替代更昂贵 range descent。"),
                    ("table", {
                        "caption": "LA Phase2 剩余热点的停止裁决",
                        "headers": ["热点", "Guest 占比上界", "不可消除部分", "裁决"],
                        "rows": [
                            ["memcpy", "1.692%", "真实复制语义", "不以向量状态换微利"],
                            ["memset", "0.558%", "私有页必须清零", "停止"],
                            ["BTree insert", "0.399%", "泛型调用混合", "无精确调用点收益"],
                            ["mailbox drain", "0.349%", "双向 ACK", "负 A/B 已否决"],
                            ["UserTask poll", "0.348%", "调度主体", "无可剥离冗余证据"],
                        ],
                    }),
                    ("p", "停止并不是“没有代码可改”，而是剩余理论上界不足以覆盖语义风险。2026 年 7 月 30 日官方轮次中，LA Phase2 为 1438.44 秒并完整通过，为这一停止决策提供外部结果闭环。"),
                ],
            },
        ],
    },
    {
        "title": "实验失效、负结果与证据保全",
        "intro": (
            "内核性能实验最容易把环境波动、观测开销或脚本错误写成代码结论。本章把这些失败"
            "本身作为工程结果，给出暖盘、插件、长跑监控、批量 A/B 与证据归档的约束。"
        ),
        "sections": [
            {
                "title": "Phase1 暖盘不是一个文件，而是一组已闭合事实",
                "blocks": [
                    ("p", "为了直接研究 Phase2，需要保存已经完整构建 tg-xtask 的 Phase1 暖盘。判定标准不是“某个二进制存在”，而是：Phase1 唯一结束；关机完成链闭合；母盘 SHA-256 固定；重启 smoke test 直接执行工具且宿主构建行数为零；每轮从只读母盘派生独立克隆。"),
                    ("p", "444/446 半成品盘在烟雾验证中继续编译 signal-hook、rustls 和 network-interface，证明 Cargo freshness 仍不完整。试图在该盘上局部修补会把依赖图、mtime 和输出状态混在一起，既浪费长跑时间，也无法形成同条件 A/B；最终策略是废弃半成品，静默从干净镜像重建完整暖盘。"),
                    ("table", {
                        "caption": "暖盘完整性的必要条件",
                        "headers": ["条件", "检查", "失败后果"],
                        "rows": [
                            ["Phase1 完成", "446/446 与唯一 end marker", "缺依赖"],
                            ["持久化闭合", "页缓存/ext4/块请求清空", "文件或 mtime 半完成"],
                            ["freshness", "重启后零 Compiling", "Phase2 边界被重建污染"],
                            ["身份固定", "母盘哈希和来源", "A/B 不可比较"],
                            ["克隆隔离", "每轮独立 clone", "上一轮输出污染下一轮"],
                        ],
                    }),
                    ("p", "暖盘属于实验输入，保存策略与源码同等严格。可删除的是已完成运行的临时克隆，不是唯一母盘、准备日志或哈希。"),
                ],
            },
            {
                "title": "观测者效应：日志与插件必须分别解释",
                "blocks": [
                    ("p", "旧版广域 Event::inc/add 在热点上使用全局原子计数，曾造成超过五倍观察者效应；高频串口格式化还会改变锁竞争和输出语序。focused-v3 改为每核低频采样、约 16 秒汇总和直接 UART 缓冲，降低扰动，但也承认 runqueue、allocator 和 VM 锁仍有盲区。"),
                    ("p", "QEMU 插件不修改来宾内核语义，却为每个翻译块或事件增加宿主回调。RV 完整 Phase2 静默基线为 2735.28 秒，插件运行记录 5749.33 秒且整轮 7465 秒；后者只能用于 1.220T 总指令、269.336B 内核指令等归因，绝不能与静默墙钟直接比较。"),
                    ("table", {
                        "caption": "观测方式与可接受结论",
                        "headers": ["方式", "扰动来源", "可以证明", "禁止结论"],
                        "rows": [
                            ["正式静默", "宿主/TCG 噪声", "完成与最终墙钟", "热点归因"],
                            ["focused 探针", "采样/汇总/串口", "状态与事件规模", "零扰动性能"],
                            ["QEMU 插件", "TB 回调与分类", "动态工作量变化", "真实硬件 retired 指令"],
                            ["反汇编", "静态路径", "基本块语义", "动态占比"],
                        ],
                    }),
                    ("p", "论文中的每一个百分比都要标注口径：官方秒数、本地静默秒数、插件动态指令或采样比例不能互相替代。"),
                ],
            },
            {
                "title": "插件先校准边界，再开始长跑",
                "blocks": [
                    ("p", "完整 Phase1/Phase2 运行可能持续数小时。若 marker、地址范围或退出落盘到结束时才发现错误，成本不是一条坏日志，而是一整夜不可用的实验。RyOS 在长跑前使用确定性短负载逐项校准：begin/end 唯一性、用户/内核地址范围、异常编号、函数符号、正常退出和 panic 退出的摘要持久化。"),
                    ("p", "插件统计按阶段冻结。BOOT 时计数关闭，精确观察到来宾 write marker 后重置并开启；END 时冻结，EXIT 原子落盘。边界使用完整行前缀而不是模糊字符匹配，避免 Cargo 并发输出中的相似文本误触发。分析器和插件二进制均记录 SHA-256。"),
                    ("listing", {
                        "path": "长跑前插件门禁",
                        "lang": "Checklist",
                        "lines": [
                            "exact begin marker observed once",
                            "exact end marker observed once on success",
                            "user/kernel PC ranges match frozen ELF",
                            "trap classes match deterministic probes",
                            "normal exit persists checksum and counts",
                            "panic/timeout path still persists partial evidence",
                            "analyzer accepts the generated schema",
                        ],
                        "caption": "插件与分析器的闭环预检"
                    }),
                    ("p", "LA formal-v2 还揭示宿主监控脚本的平方级文本处理：每五秒把最近 10,000 行装入 Bash 变量并全局替换 CR，在 1.24 MiB 窗口上单核占满数分钟。改为 tr 流式处理和 grep 直接读文件后，无需重跑已完成的 QEMU，就能完成同一原始输出的闭包分析。"),
                ],
            },
            {
                "title": "有效、无效和方向性样本必须分账",
                "blocks": [
                    ("p", "有效 A/B 要求同提交边界、同暖盘、同 QEMU 拓扑、静默内核、无插件、无并行宿主污染并完整成功。宿主睡眠、磁盘不足、人工停止、完成单元集合不同和半成品暖盘都使样本失去墙钟比较资格，但其错误现场仍应保留。"),
                    ("p", "common3 的首次完整静默结果 1924.05 秒相对 2735.28 秒下降 29.66%，幅度远超历史噪声，可证明批次有真实收益；两次复核分别被宿主睡眠和主动停止污染，明确标记 valid_for_ab=0。后续 common3/最新版插件短样本完成尾单元不同，只能作为方向性证据否定明显回归。"),
                    ("table", {
                        "caption": "样本等级与论文表述",
                        "headers": ["等级", "条件", "允许表述", "示例"],
                        "rows": [
                            ["决定性", "同边界完整静默 A/B", "真实批次收益", "common3 首轮、LA batch1"],
                            ["归因性", "同边界插件/探针", "动态预算与机制", "TLB/RangeMap 下降"],
                            ["方向性", "边界近似但不完全相同", "无明显回归/候选线索", "common3 vs latest 短样本"],
                            ["无效", "睡眠、磁盘、半盘、脚本污染", "只描述失败原因", "v4a/v4b、睡眠复核"],
                        ],
                    }),
                    ("p", "把无效样本删除会丢失方法论证据；把它混入平均值则会污染结论。正确做法是保留原件、标注无效原因并从性能统计中排除。"),
                ],
            },
            {
                "title": "批量落地与 A/B：提高效率而不伪造单项贡献",
                "blocks": [
                    ("p", "当插件已经锁定多个同一热链上的高收益方向，逐项跑完整长线成本过高。RyOS 采用“先对抗审查、批量落地、统一插件和静默 A/B”的策略：每项都要有动态依据和语义边界，批次整体通过后保留；若出现回归，再用细分事件和源码差异定位批次内问题。"),
                    ("p", "这一策略不允许把批次收益拆成各项百分比。common3 的 29.66% 同时包含信号空快路、heap size-class 和零 Box Waker；LA batch1 的 32.82% 同时包含 VMA、fault-around、COW/零页和调度修改。除非另有同边界单项实验，否则只能声明批次净收益和各项动态依据。"),
                    ("table", {
                        "caption": "批量优化的准入与退出",
                        "headers": ["阶段", "要求", "失败处理"],
                        "rows": [
                            ["候选准入", "高动态占比+明确冗余+语义可审计", "不进入批次"],
                            ["对抗审查", "边界/竞态/架构条件/回退点", "修正后再构建"],
                            ["短插件", "目标事件按预期下降、边界闭合", "定位批次内纰漏"],
                            ["完整静默", "工作量完成、净墙钟显著", "批次回退或拆分"],
                            ["归档", "源码快照、哈希、原始日志", "未归档不清理"],
                        ],
                    }),
                    ("p", "批量策略的效率来自测量能力，而不是降低证据门槛。插件必须足够细，才能在批次中区分不同路径；脚本必须先预检，才能避免在长跑后补统计字段。"),
                ],
            },
            {
                "title": "负结果应进入设计文档",
                "blocks": [
                    ("p", "性能工程中，否决方向与保留优化同样重要。块队列扩容被 qfull=0 否决，heap magazine 扩大被 99.89% 命中率否决，稀疏 TLB drain 被 +58.56% 内核指令的负 A/B 否决，匿名写 fault-around 因约 97.4% 匿名缺页本就是写入而会提前分配清零被否决。"),
                    ("p", "CBO.ZERO、全局 LSX/LASX memcpy、进一步降低 tick、fork 的一把额外锁和实时信号空检查都没有形成主要动态预算。把这些方向从路线图删除，不是缺少想象力，而是避免为了“还有优化可做”引入新的状态和回归。"),
                    ("table", {
                        "caption": "代表性负结果与停止原因",
                        "headers": ["方向", "证据", "结果", "停止原因"],
                        "rows": [
                            ["稀疏 mailbox drain", "同边界插件", "内核指令 +58.56%", "破坏双向互助"],
                            ["扩大 block queue", "qfull=0", "无容量压力", "收益上界近零"],
                            ["扩大 heap magazine", "99.89% 命中", "fallback 极少", "只增内存"],
                            ["匿名写 fault-around", "写 fault≈97.4%", "预清零/内存放大", "重演负收益"],
                            ["全局向量 memcpy", "剩余 Guest 上界低", "状态保存风险高", "收益不足覆盖语义"],
                        ],
                    }),
                    ("p", "负结果还能防止后来者重复同一实验。每条停止裁决都要绑定原始日志、提交和工作量边界；新数据若改变占比，可以重新打开，而不是凭静态直觉复活。"),
                ],
            },
            {
                "title": "证据保全、哈希与可清理边界",
                "blocks": [
                    ("p", "原始 qemu.log、plugin-summary、resources、run.meta、起止时间、分析报告和哈希长期保留；每个含原始 PC 的唯一内核哈希至少保留一份匹配 ELF，或保存完整符号化结果。经 A/B 证明有真实收益的源码状态单独备份。"),
                    ("p", "大体积临时 IMG、重复 kernel/ELF 和 target 可以在五个条件同时满足后清理：没有运行进程引用；不再承担 A/B；日志与结论已入账；哈希—保留路径—关联日志映射完成；对象不是暖盘母版、插件或源码备份。一次完整 Phase2 临时克隆约 15 GB，自动收尾删除它而保留所有小型证据，是标准范例。"),
                    ("table", {
                        "caption": "证据与产物的保存策略",
                        "headers": ["对象", "默认策略", "允许清理条件", "替代物"],
                        "rows": [
                            ["原始日志/meta", "永久保留", "不直接删除", "可无损归档"],
                            ["插件源码/摘要", "永久保留", "不直接删除", "哈希索引"],
                            ["匹配 ELF", "每哈希至少一份", "已完整符号化", "符号化表"],
                            ["暖盘母版", "保留", "正式退役且替代链闭合", "新母盘+证明"],
                            ["临时克隆/target", "条件清理", "运行完成且可再生", "母盘/源码"],
                        ],
                    }),
                    ("p", "证据保全不是附属行政工作。没有匹配 ELF，插件 PC 失去语义；没有母盘哈希，A/B 失去共同输入；没有无效原因，环境故障会在之后被误写成内核回归。"),
                ],
            },
        ],
    },
    {
        "title": "系统调用、ELF 与 Linux ABI 的提交语义",
        "intro": (
            "兼容 Linux 用户态并不是让同名系统调用返回成功，而是让 glibc、动态加载器和 pthread"
            "在成功、失败、信号、取消和并发交错下观察到一致状态。本章以提交点为主线说明关键 ABI。"
        ),
        "sections": [
            {
                "title": "系统调用入口：标量先解码，指针延迟访问",
                "blocks": [
                    ("p", "架构异常入口只负责保存 TrapContext、识别用户/内核来源并把系统调用号和寄存器参数交给统一分发层。标量参数可以立即解码；用户指针不能在入口处直接转成 Rust 引用，因为地址可能未映射、跨页、在等待期间被其他线程修改，或需要触发合法缺页。"),
                    ("p", "RyOS 通过 UserPtr/UserMutPtr 与 copyin/copyout 表达访问方向和长度。每次实际访问都在当前地址空间下检查范围、权限和溢出，RISC-V 的 SUM 由可嵌套 RAII 守卫管理，LoongArch 使用对应特权访问机制。EFAULT 属于接口内错误；校验通过后内部页表事务失去闭合，则属于内核不变量问题。"),
                    ("table", {
                        "caption": "系统调用参数的访问边界",
                        "headers": ["参数类型", "入口处理", "真正访问", "失败语义"],
                        "rows": [
                            ["整数/flags", "立即复制并校验位", "不再访问用户态", "EINVAL/ENOSYS"],
                            ["只读指针", "保存地址和长度", "copyin 时逐段校验", "EFAULT"],
                            ["可写指针", "保存输出意图", "提交结果时 copyout", "EFAULT 且不伪造成功"],
                            ["字符串/数组", "先设上限", "遇终止符或完成长度", "ENAMETOOLONG/E2BIG"],
                        ],
                    }),
                    ("p", "异步系统调用在 Pending 前登记能够改变条件的 Waker；Future 恢复后重新获取用户内存和对象状态，不能跨 await 保存裸引用或锁保护下的借用。"),
                ],
            },
            {
                "title": "ELF 装载：新地址空间先准备，最后一次切换",
                "blocks": [
                    ("p", "exec 先校验 ELF 头、machine、program header 数量与 LOAD 段范围，再在独立的新 UserAddrSpace 中建立文件映射、匿名 BSS、解释器和用户栈。PT_INTERP 指向的动态加载器必须与架构匹配并可访问；缺失时返回 ENOENT，格式或 machine 不匹配返回 ENOEXEC。"),
                    ("p", "初始栈按 ABI 对齐，依次写入 argc、argv、envp、auxv 和字符串区。AT_PHDR、AT_PHNUM、AT_ENTRY、AT_PAGESZ、AT_RANDOM、AT_EXECFN 与 AT_HWCAP 都来自实际映像和已经验证的硬件能力。错误 HWCAP 会让加载器选择内核无法保存的扩展指令路径，属于比缺少单个 syscall 更深的 ABI 违约。"),
                    ("listing", {
                        "path": "exec · 地址空间事务",
                        "lang": "Protocol",
                        "lines": [
                            "validate main ELF and optional PT_INTERP",
                            "build a private new address space",
                            "map LOAD segments and zero BSS tails",
                            "construct aligned argv/envp/auxv stack",
                            "prepare entry PC and architecture context",
                            "commit: swap mm/context; discard old image",
                            "before commit failure: keep old process image intact",
                        ],
                        "caption": "exec 的准备—提交—回滚边界"
                    }),
                    ("p", "提交点之前任何 OOM、I/O 或用户参数错误都只销毁新地址空间，旧映像仍可继续；提交后则清理旧信号栈、线程局部执行状态和 close-on-exec 文件。把旧映像先拆掉再构建新映像，会把可恢复 exec 错误变成进程不可继续的半状态。"),
                ],
            },
            {
                "title": "fork、clone 与 vfork 的资源共享矩阵",
                "blocks": [
                    ("p", "fork 复制进程视图并以 COW 共享物理页；clone 由 CLONE_VM、CLONE_FILES、CLONE_FS、CLONE_SIGHAND、CLONE_THREAD 等 flags 决定共享边界；vfork 让父进程等待子进程 exec 或 exit，并要求子进程在这之前不能破坏父地址空间。三个入口最终都创建 TaskBlock，但资源所有权和发布顺序不同。"),
                    ("p", "创建过程先准备 PID/TID、任务对象、内核栈、用户上下文和所需资源引用，复制页表时保留足够 frame 引用并完成父侧权限修改的 TLB 同步；只有所有步骤成功，子任务才加入 ThreadSet、全局任务表和运行队列。失败时按逆序释放，不能留下可被 wait 观察却从未运行的半任务。"),
                    ("table", {
                        "caption": "创建接口的主要共享语义",
                        "headers": ["资源", "fork", "线程 clone", "vfork"],
                        "rows": [
                            ["地址空间", "COW 新 mm", "共享 mm", "临时共享父 mm"],
                            ["文件表", "复制引用", "按 flag 共享", "继承引用"],
                            ["信号处理", "复制 dispositions", "线程组共享", "继承后 exec 清理"],
                            ["父进程等待", "可并行", "不因创建阻塞", "等 exec/exit"],
                            ["发布", "完成准备后 runnable", "ThreadSet 事务", "子先运行、父挂起"],
                        ],
                    }),
                    ("p", "LA 的 child-first 只提供 fork 后一次调度机会，并以架构条件隔离，不改变 RV 已收口行为。它不能绕过发布事务，也不能让子进程在父侧 COW 与 TLB 同步完成前运行。"),
                ],
            },
            {
                "title": "信号帧、备用栈与系统调用重启",
                "blocks": [
                    ("p", "信号投递在统一返回用户态边界完成。内核从未屏蔽的普通位图和实时队列选择事件，保存当前寄存器、signal mask、FP/SIMD 状态和必要 siginfo/ucontext，再把用户 PC 切到 handler。SIGKILL/SIGSTOP 不允许被 mask，SIG_IGN 和默认动作在构造 frame 前解析。"),
                    ("p", "SA_ONSTACK 只有在线程配置备用栈且当前不在其上时才切换；嵌套信号从当前 SP 继续向下压，不能每次从栈顶覆盖外层 frame。SS_AUTODISARM、frame 对齐和完整区间在写入首字节前验证。rt_sigreturn 恢复的不是普通函数返回值，而是整个可见用户上下文。"),
                    ("table", {
                        "caption": "信号处理中的提交对象",
                        "headers": ["对象", "投递时保存", "sigreturn 恢复", "错误边界"],
                        "rows": [
                            ["GPR/PC/SP", "完整 ucontext", "全部恢复", "非法 frame 终止进程"],
                            ["signal mask", "旧 mask", "按 ABI 恢复", "不可屏蔽信号强制清除"],
                            ["FP/SIMD", "按任务已使用状态", "架构专属恢复", "HWCAP 与 frame 格式一致"],
                            ["备用栈", "状态与嵌套位置", "恢复先前栈", "完整区间检查"],
                        ],
                    }),
                    ("p", "被信号中断的阻塞系统调用根据 SA_RESTART 和调用类型决定重启或返回 EINTR。重启必须回到参数仍有效的系统调用边界，不能重复已经提交的写入、文件偏移或资源创建。"),
                ],
            },
            {
                "title": "futex、robust list 与 pthread 退出",
                "blocks": [
                    ("p", "futex WAIT 先读取用户值；只有等于期望值才可能入队。为关闭“值改变—进入睡眠”窗口，waiter 在取得分片队列锁后再次检查条件，再原子发布等待状态。WAKE/REQUEUE 按固定锁序摘除或移动 waiter，真正 runqueue 入队和 IPI 在锁外执行。"),
                    ("p", "FutexKey 根据私有/共享映射构造：私有键可包含进程地址空间身份，共享键必须映射到可跨进程一致的 backing。只按虚拟地址哈希会让不同进程的同地址错误互相唤醒，或让共享映射的真实等待者落到不同队列。"),
                    ("table", {
                        "caption": "pthread 依赖的退出闭环",
                        "headers": ["接口/对象", "作用", "退出时处理", "可观察结果"],
                        "rows": [
                            ["set_tid_address", "登记 clear_child_tid", "清零并 futex wake", "join 可完成"],
                            ["robust list", "记录用户锁所有权", "标 owner-dead 并唤醒", "pthread 恢复一致性"],
                            ["ThreadSet", "线程组成员与退出事务", "等待 inflight/done", "wait 不提前回收"],
                            ["exit_group", "请求全组退出", "锁内快照、锁外唤醒", "唯一 SIGCHLD"],
                        ],
                    }),
                    ("p", "这些接口单独通过简单样例并不足够。BuildStorm 数百万次同步、短进程和退出交错，才会稳定放大 clear_child_tid、robust list、组退出和父进程 wait 之间的生命周期缺口。"),
                ],
            },
            {
                "title": "文件描述符、epoll 与取消竞争",
                "blocks": [
                    ("p", "FileTable 保存 fd 到 FileLike 的引用和 close-on-exec 标志；dup 复制引用，fork/clone 按 flags 复制或共享表，close 只删除一个 fd 槽。底层 socket、pipe 或文件对象在最后引用消失后释放；不能把“关闭一个编号”误写为立即销毁共享对象。"),
                    ("p", "poll/epoll 把多个对象的 readiness 汇总为等待集合。登记 waiter 后必须重新扫描一次，关闭事件在扫描与睡眠之间到达的窗口；被 signal、timeout、close 或任务取消唤醒后，只有一个路径拥有摘除权。EPOLLET 还要求只在状态边沿发布，重复 wake 不能代替状态复查。"),
                    ("table", {
                        "caption": "事件等待的四种竞争",
                        "headers": ["竞争", "唯一所有者", "结果"],
                        "rows": [
                            ["事件 vs 入睡", "登记后复查者", "条件已真则不睡"],
                            ["事件 vs timeout", "成功 CAS 的完成路径", "ready 或 ETIMEDOUT"],
                            ["signal vs I/O", "等待状态机", "EINTR/重启或完成"],
                            ["close vs waiter", "对象生命周期引用", "唤醒并返回定义错误"],
                        ],
                    }),
                    ("p", "WakerCell 去堆分配只优化登记载体，不改变上述完成状态机。性能改动若跨越语义层，必须以同样的竞争矩阵重新审查。"),
                ],
            },
        ],
    },
    {
        "title": "Rust 内核中的所有权、锁与失败边界",
        "intro": (
            "Rust 可以消除一部分悬空引用和数据竞争，却不会自动证明异步取消、设备所有权、"
            "跨核发布和 Linux 生命周期正确。本章说明 RyOS 如何把语言所有权扩展为内核协议。"
        ),
        "sections": [
            {
                "title": "Arc 解决生存期，不解决状态提交",
                "blocks": [
                    ("p", "TaskBlock、Inode、Page、Socket 和 IoRequest 等跨 Future、CPU 与中断生存的对象使用 Arc。它能保证仍有引用时对象内存不被释放，却不能决定哪个参与者可以修改状态、谁发布完成或旧结果是否仍属于当前 generation。"),
                    ("p", "因此每个共享对象还需要显式状态机：Page 的 Filling/Ready/Failed、IoRequest 的 QUEUED/terminal、Task 的 IDLE/QUEUED/RUNNING、ThreadSet 的 alive/inflight/done。Arc 身份复核常用于取消路径，只撤销自己安装的占位，避免迟到操作破坏后来者状态。"),
                    ("table", {
                        "caption": "语言所有权与协议所有权的区别",
                        "headers": ["问题", "Arc/借用能保证", "仍需协议保证"],
                        "rows": [
                            ["对象是否仍存在", "有强引用则存在", "—"],
                            ["谁可发布 Ready", "不能决定", "leader/token/CAS"],
                            ["旧完成能否清新状态", "不能决定", "generation/身份复核"],
                            ["跨核何时可见", "不能决定", "Release/Acquire/屏障"],
                            ["取消后谁收尾", "Drop 会运行", "取消守卫状态机"],
                        ],
                    }),
                    ("p", "把 Arc 数量当成完整生命周期，会重演 alive==0 的错误：引用或计数只描述一个维度，不代表异步清理、远端 ACK 和外部可见状态已经全部完成。"),
                ],
            },
            {
                "title": "锁只保护临界区，await 之前必须交还",
                "blocks": [
                    ("p", "RyOS 同时使用禁中断短锁、普通自旋锁、异步等待和原子状态。禁中断锁只适合 per-CPU 队列、Waker 槽和 IRQ 共享索引等短事务；目录块 I/O、页填充、网络连接和 TLB 远端确认都可能等待，不能在持锁状态进入 await。"),
                    ("p", "典型模式是：锁内检查并取得稳定 Arc/意图，发布一个可被其他参与者观察的中间状态，释放锁后执行异步工作，再重新加锁提交。若取消发生在中间，RAII 守卫把状态推进到 Failed/Cancelled 并唤醒 waiter。"),
                    ("listing", {
                        "path": "异步锁边界通用模式",
                        "lang": "Rust-like",
                        "lines": [
                            "let (object, guard) = {",
                            "    let mut state = lock();",
                            "    inspect_and_publish_inflight(&mut state)?",
                            "}; // release short lock",
                            "let result = async_work(object.clone()).await;",
                            "let mut state = lock();",
                            "commit_if_still_owner(&mut state, result, guard.token);",
                        ],
                        "caption": "锁内发布意图、锁外等待、锁内提交"
                    }),
                    ("p", "固定锁序只覆盖确实需要同时持有的短事务。为了“保险”而扩大锁域，会把多核内核重新串行化；为了性能无序取锁，则会把低概率死锁留给长构建。"),
                ],
            },
            {
                "title": "取消安全：Drop 是协议的一部分",
                "blocks": [
                    ("p", "异步 Future 可以因为信号、超时、进程退出或上层丢弃而在任意 await 点停止 poll。若 Future 已经把自己登记为 waiter、安装缓存占位、占有 I/O 缓冲或增加 inflight 计数，普通内存释放不足以恢复共享状态。"),
                    ("p", "取消守卫保存最小回滚身份：等待节点 token、Page 的 Arc、IoRequest generation 或 ThreadSet inflight 票据。正常提交显式 disarm；否则 Drop 只撤销仍属于自己的状态，并在需要时发布失败和唤醒。Drop 内不做可能长期等待的 I/O，而是把后续收尾交给权威完成路径。"),
                    ("table", {
                        "caption": "主要取消点及其收尾",
                        "headers": ["对象", "取消时已有副作用", "Drop/完成路径责任"],
                        "rows": [
                            ["页缓存 leader", "Filling 占位", "标失败、身份复核、唤醒"],
                            ["futex/epoll waiter", "队列节点", "唯一摘除或让完成者取得"],
                            ["块 I/O waiter", "DMA 已发布", "只取消等待；IRQ 回收请求"],
                            ["退出清理", "inflight 已增加", "最终减少并检查发布门"],
                        ],
                    }),
                    ("p", "取消安全不是额外健壮性装饰。长构建中的 signal、进程退出和错误传播会真实触发这些路径；缺失时表现通常不是立即 panic，而是几百个任务后永久 Pending。"),
                ],
            },
            {
                "title": "原子顺序与跨核发布",
                "blocks": [
                    ("p", "Relaxed 适合只关心数值、与其他内存无发布关系的统计；任务入队、online mask、BOOT_READY、PTE/generation 和 mailbox 则需要明确的 Release/Acquire 或架构屏障。先发 IPI 再写队列，会让目标核醒来却看不到任务；先 ACK 再执行 INVTLB，会允许旧帧过早回收。"),
                    ("p", "RyOS 把“数据写入”和“可观察标志”分开：生产者先完成对象或请求内容，再以 Release 发布状态/队列边沿；消费者 Acquire 观察后访问内容。设备描述符还需 DMA/virtio 所要求的屏障，页表写入需配合架构 PTE 发布与 TLB 操作。"),
                    ("table", {
                        "caption": "关键发布边沿",
                        "headers": ["发布对象", "生产者顺序", "消费者顺序", "失败后果"],
                        "rows": [
                            ["BOOT_READY", "全部共享结构→Release", "Acquire→本核初始化", "副核访问半对象"],
                            ["runqueue", "节点内容→队列状态→kick", "观察状态→pop", "丢任务/空唤醒"],
                            ["TLB mailbox", "请求→doorbell", "drain→失效→ACK", "旧翻译继续存在"],
                            ["virtqueue", "descriptor→avail", "设备完成→used/IRQ", "DMA/完成错序"],
                        ],
                    }),
                    ("p", "语言层 Send/Sync 只说明类型允许跨线程，不说明上述事件顺序正确。反汇编和插件计数用于确认架构实现没有把高层顺序编译成错误或过度昂贵的屏障链。"),
                ],
            },
            {
                "title": "errno、断言与决定性 Panic",
                "blocks": [
                    ("p", "用户可控的非法地址、fd、flags、资源耗尽和外部 I/O 错误按接口返回 EFAULT、EBADF、EINVAL、ENOMEM/EAGAIN 或 EIO。调用者能够根据 ABI 处理这些结果，内核状态仍可信。"),
                    ("p", "计数下溢、同一请求重复完成、ThreadSet 提前 clear、页缓存占位没有 owner、TLB ACK 永久缺失和未知设备 token 表示内部协议已经破坏。继续运行只会扩散损坏或制造随机超时；此时使用 assert/expect/panic 并保存对象、CPU、状态和最近事件。"),
                    ("table", {
                        "caption": "失败处理的判定矩阵",
                        "headers": ["事实", "状态可信", "接口可恢复", "处理"],
                        "rows": [
                            ["用户参数非法", "是", "是", "errno"],
                            ["外部设备返回错误", "是", "通常是", "传播 EIO"],
                            ["资源暂时不足", "是", "是", "ENOMEM/EAGAIN"],
                            ["内部状态不可能组合", "否", "否", "assert/panic"],
                            ["继续可能回收仍在用帧", "否", "否", "有界等待后 panic"],
                        ],
                    }),
                    ("p", "“不过度设计健壮性”在此有精确定义：不为内部 Bug 构造宽泛回退，不静默吞错，不伪造成功；同时也不把正常用户错误升级为内核崩溃。"),
                ],
            },
            {
                "title": "feature、静默构建与可审计二进制",
                "blocks": [
                    ("p", "正式八核评测必须启用 smp、work_steal、lazytlb、net 和 autotest；诊断 feature、180 秒 watchdog 和探针标记不进入提交二进制。单核试验若关闭 SMP，必须在编译期同时关闭相关 feature，不能只用 -smp 1 运行八核设计。"),
                    ("p", "每次候选从清理后的 target 构建，分别冻结 kernel 与带符号 ELF，记录 feature、Git 提交和 SHA-256。正式产物审计检查 DIAG、CAGENTDIAG、heartbeat 和 watchdog 标记；反汇编复核入口、扩展能力和关键架构操作。"),
                    ("table", {
                        "caption": "正式与诊断产物的边界",
                        "headers": ["属性", "正式候选", "诊断候选"],
                        "rows": [
                            ["输出", "AUTOTEST 静默，仅测试所需", "低频汇总/决定性错误"],
                            ["插件", "关闭", "宿主侧按实验启用"],
                            ["探针 feature", "关闭", "按问题最小集合"],
                            ["QEMU 参数", "官方等价", "拓扑仍保持，允许短边界"],
                            ["用途", "成绩与静默墙钟", "归因和状态闭合"],
                        ],
                    }),
                    ("p", "同一源码的正式与诊断二进制哈希不同，不能用诊断 ELF 符号化正式内核 PC，也不能拿插件版本墙钟冒充静默性能。可审计性来自产物身份，而不是文件名。"),
                ],
            },
        ],
    },
    {
        "title": "关键路径的源码级走读",
        "intro": (
            "本章把前述协议落到四条能够沿源码复核的端到端路径。路径中的每个箭头都对应"
            "一个发布、等待或所有权转换点，便于将插件 PC、panic 栈和模块设计连接起来。"
        ),
        "sections": [
            {
                "title": "从启动入口到第一个用户进程",
                "blocks": [
                    ("p", "RISC-V64 从 OpenSBI 进入 hal 的 S 态入口，LoongArch64 从架构入口建立 DMW、页表根和异常向量。两边完成最小栈与地址转换后进入共享内核初始化：堆与帧分配器、页表、trap、设备、文件系统、网络、任务表和 per-CPU 执行器依次建立。"),
                    ("p", "BSP 以 Release 发布 BOOT_READY；AP Acquire 后初始化本核 trap、timer、IPI 与执行器，再加入 online mask。根文件系统可用后创建 init TaskBlock，装载 ELF/解释器、构造用户栈，最后由运行队列把它交给某个在线 CPU。"),
                    ("table", {
                        "caption": "启动路径的主要源码入口",
                        "headers": ["阶段", "源码区域", "发布对象", "下一阶段依赖"],
                        "rows": [
                            ["架构入口", "hal/src/component/entry", "最小地址空间/栈", "Rust 内核入口"],
                            ["BSP 初始化", "os/src/main.rs", "全局服务", "BOOT_READY"],
                            ["AP 上线", "hal trap/timer/ipi + executor", "ONLINE bit", "可被调度"],
                            ["init 装载", "task/loader/mm", "TaskBlock+UserAddrSpace", "runqueue"],
                        ],
                    }),
                    ("p", "若某个服务在发布前依赖后续对象，会形成启动环。RyOS 用窄接口和明确顺序打断这些环：中断控制器先可确认，设备后注册；所有 per-CPU 队列先分配，副核后启动；根文件系统先挂载，用户 ELF 后解析。"),
                ],
            },
            {
                "title": "从 rustc 创建到第一次用户指令",
                "blocks": [
                    ("p", "Cargo 通过 fork/clone 创建子任务。task 模块准备 PID/TID、TaskBlock、内核栈和资源共享关系；mm 模块复制 VMA 并把可写私有页转换为 COW，完成父侧 PTE 修改和必要 TLB 同步；创建事务成功后才把子任务发布到 ThreadSet 与执行器。"),
                    ("p", "子进程执行 exec 时，loader 在新地址空间解析 rustc ELF 与 PT_INTERP，VFS/PageCache 提供文件页，用户栈写入 argv/envp/auxv。提交后 trap return 恢复架构上下文，动态加载器从解释器入口开始执行，后续缺页再按文件页、匿名页或 COW 分类。"),
                    ("listing", {
                        "path": "Cargo -> rustc · 关键调用链",
                        "lang": "Call path",
                        "lines": [
                            "sys_clone/fork",
                            "  -> TaskBlock::fork + ThreadSet transaction",
                            "  -> UserAddrSpace clone + COW PTE publication",
                            "  -> enqueue child",
                            "sys_execve",
                            "  -> VFS lookup + ELF/PT_INTERP loader",
                            "  -> new mm + argv/envp/auxv",
                            "  -> commit context -> trap return",
                        ],
                        "caption": "编译子进程的创建与映像替换"
                    }),
                    ("p", "插件中 fork、页表、缺页和信号热点能够沿这条链回到具体提交点；若只按 syscall 名汇总，会把准备成本、等待成本和返回门成本混在一起。"),
                ],
            },
            {
                "title": "从文件缺页到 virtio 完成",
                "blocks": [
                    ("p", "用户访问尚未驻留的 mmap 文件页，trap 解码为访问异常，mm 查询 VMA 并确定文件 backing。FilePageCache 查找 inode/page：Ready 直接复用，Absent 安装 Filling 并选出 leader，其他任务登记 Waker 后 Pending。"),
                    ("p", "leader 经 ext4 extent 把文件 offset 转成块范围，BlockCache/virtio 构造 IoRequest 与 descriptor，设备完成后 IRQ 消费 used ring、发布请求终态并唤醒任务。leader 验证结果后发布 Page Ready，缺页路径安装 PTE；若替换旧翻译，再执行本地与远端失效协议。"),
                    ("table", {
                        "caption": "文件缺页链的所有权交接",
                        "headers": ["对象", "当前所有者", "交接事件", "失败传播"],
                        "rows": [
                            ["Fault", "当前用户任务", "成为 cache leader/follower", "SIGBUS/EFAULT"],
                            ["Page Filling", "leader", "Ready/Failed", "唤醒全部 follower"],
                            ["IoRequest", "virtqueue/设备", "used token", "EIO"],
                            ["PTE", "地址空间事务", "发布+TLB 失效", "提交前回滚"],
                        ],
                    }),
                    ("p", "这条链解释了为什么设备中断、页缓存取消和 TLB ACK 任一缺口都能表现为“rustc 长时间没有输出”。串口最后一行只能看到用户进度，不能指出哪一个所有权交接未完成。"),
                ],
            },
            {
                "title": "从 exit_group 到父进程 wait 返回",
                "blocks": [
                    ("p", "exit_group 在 ThreadSet 锁内快照目标线程并关闭新 CLONE_THREAD 准入，随后在锁外设置 pending_exit、发送信号和 wake，避免组锁递归进入调度器。每个线程开始退出时登记 inflight，完成 robust list、文件与 VM 清理后再减少。"),
                    ("p", "唯一进程清理 owner 处理共享资源并发布 process_cleanup_done；只有 alive==0、inflight==0 且 done 为真，进程才进入可回收 Zombie，向父进程发布一次 SIGCHLD 并唤醒 wait。父进程按 pid/组选项匹配后取得退出状态，再执行最终对象回收。"),
                    ("table", {
                        "caption": "退出与回收路径的观察点",
                        "headers": ["观察点", "必须成立", "违反时处理"],
                        "rows": [
                            ["线程开始退出", "alive/inflight 原子事务", "计数断言"],
                            ["线程清理结束", "成员仍可定位", "missing tid panic"],
                            ["进程 Ready", "三条件同时成立", "禁止提前 clear"],
                            ["SIGCHLD/wait", "只发布一次", "重复发布断言"],
                            ["最终回收", "无清理与远端引用", "保留直到闭合"],
                        ],
                    }),
                    ("p", "formal-v2 的 32 组 rustc begin/end、320 组 map/touch/unmap 和 43,072 条页事件闭包，正是对这条长链的运行级复核，而不只是一次不再 panic 的烟雾测试。"),
                ],
            },
        ],
    },
]
