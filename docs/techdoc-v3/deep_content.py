"""RyOS 技术文档的深度扩写内容。

本文件只包含能够由当前源码、准则或证据总账支撑的说明。每个模块同时回答
“基本机制如何工作”和“项目如何发现、验证并优化它”两个问题。
"""


SYSTEM_CHAPTER = {
    "title": "系统总体架构与启动路径",
    "intro": (
        "在进入各子系统之前，本章先建立一张完整的运行地图：源码如何分层，内核如何从固件入口"
        "启动到多核异步执行器，用户程序的一次系统调用又如何穿过 HAL、任务、内存、文件和设备层。"
        "这张地图是理解后续性能优化为何会跨越多个模块的基础。"
    ),
    "sections": [
        {
            "title": "系统定位与约束",
            "blocks": [
                ("h3", "基本定位：兼容 Linux 用户态的异步多核内核"),
                ("p", "RyOS 面向 RISC-V64 与 LoongArch64，采用 Rust 编写内核主体，以 glibc 用户程序和真实 Cargo 构建作为主要兼容性负载。它不是只运行少量静态程序的教学内核：动态加载器、线程库、文件映射、信号、futex、网络和 ext4 都会参与一次完整测评。因此，“能够进入用户态”只代表启动链成立，不能代表 Linux ABI、并发生命周期或长时间稳定性已经成立。"),
                ("p", "异步并不等于取消抢占，也不等于把所有操作改成 Future。RyOS 把可能等待 I/O、定时器、futex、网络或信号的系统调用表示为可挂起 Future；CPU 密集型用户任务仍由时钟中断和调度器约束。这样既避免同步阻塞占住内核执行流，也保留了多进程构建所需的公平性。"),
                ("h3", "工程约束：官方拓扑、静默输出与可裁剪能力"),
                ("p", "正式版本必须使用官方设备拓扑和真实在线核数。编译期 MAX_PROCESSORS 只限制数组容量，不能成为网络分片、IPI 目标或调度亲和性的在线核来源。AUTOTEST 构建关闭诊断日志和周期探针，避免串口格式化改变调度与评分输出；诊断能力通过 feature 进入专用二进制。"),
                ("table", {
                    "caption": "RyOS 的系统级约束",
                    "headers": ["约束", "基本要求", "错误实现的后果", "验证方式"],
                    "rows": [
                        ["架构", "RV64 与 LA64 一份上层语义", "把 RV 细节硬套到 LA", "双架构构建、反汇编与运行"],
                        ["多核", "在线核来自硬件描述", "任务投递到不存在 CPU", "online mask 与 CAgent 网络"],
                        ["ABI", "glibc 可观察语义一致", "动态加载、信号或线程随机失败", "CAgent、BuildStorm、专项用例"],
                        ["输出", "正式构建静默", "日志扰动墙钟并破坏语序", "AUTOTEST 诊断特性审计"],
                        ["错误", "外部错误返回，内部不变量终止", "吞错形成随机超时", "断言与失败路径测试"],
                    ],
                }),
            ],
        },
        {
            "title": "源码分层与依赖方向",
            "blocks": [
                ("figure", "architecture_layers"),
                ("h3", "HAL、内核机制与用户语义的边界"),
                ("p", "hal crate 负责启动入口、地址转换、页表项格式、异常解码、中断控制器、定时器、IPI 和上下文布局；os crate 在其上实现任务、内存、VFS、网络、IPC 与系统调用。上层只能请求“安装映射”“失效某地址空间”“设置下一截止时间”，不能直接假定使用 satp、sfence.vma 或 INVTLB。"),
                ("p", "反向依赖通过窄接口完成：HAL 不持有 TaskBlock、Inode 或 Socket 等上层对象，只把 trap 类型、物理地址和中断事件交还内核。这样可以让同一份进程、文件系统和网络代码运行在两种架构上，同时允许页表级数、异常入口和设备总线保持真实差异。"),
                ("h3", "模块之间不是简单的树，而是受约束的环"),
                ("p", "文件缺页需要 VFS 和块设备，块设备完成又需要中断与执行器唤醒；信号会打断文件或网络 Future；任务退出会释放地址空间并触发 TLB 击落。RyOS 不试图消除这些环，而是用所有权和发布协议约束它们：对象引用决定生存期，状态机决定谁能发布完成，锁序和 await 边界决定何时能够跨模块调用。"),
                ("table", {
                    "caption": "主要源码层及其责任",
                    "headers": ["层", "代表目录", "主要对象", "不得越过的边界"],
                    "rows": [
                        ["架构层", "hal/src/component", "TrapContext、PageTableEntry、IRQ", "不依赖 VFS/TaskBlock"],
                        ["执行与任务", "os/src/executor、task、processor", "TaskBlock、ThreadSet、Waker", "不跨 await 持 IRQ 锁"],
                        ["内存", "os/src/mm、smp/tlb.rs", "UserAddrSpace、VMA、ASID", "回收前必须完成失效"],
                        ["文件与设备", "os/src/fs、devices、drivers", "Inode、Page、IoRequest", "完成事件唯一发布"],
                        ["用户语义", "os/src/syscall、signal、ipc", "SysResult、SigSet、FutexKey", "用户错误不能破坏内核状态"],
                    ],
                }),
            ],
        },
        {
            "title": "从固件到多核执行器",
            "blocks": [
                ("figure", "boot_sequence"),
                ("h3", "BSP 初始化阶段"),
                ("p", "BSP 首先建立最小可用地址空间和 Rust 运行环境，再依次初始化堆、物理帧、内核页表、异常入口、设备管理器、文件系统、网络后端、全局任务表和每 CPU 队列。顺序的核心不是美观，而是避免发布尚未可用的服务：例如在队列建立前释放副核，设备中断就可能把任务投递到不存在的本地队列。"),
                ("p", "RISC-V64 由 OpenSBI 进入 S 态；LoongArch64 设置 DMW、页表根和异常入口。两条路径在完成架构私有的早期步骤后汇合到同一内核初始化流程。Sstc 能力探测必须在打开 timer IRQ 前完成；LA 的 FP/LSX/LASX 能力也在相应扩展可能进入用户态之前确认。"),
                ("h3", "AP 发布与启动屏障"),
                ("p", "BSP 在所有共享结构可用后，以 Release 发布启动阶段；AP 以 Acquire 观察，建立本核 trap、timer、IPI、执行器和浮点扩展状态，然后把自己加入 online mask。只有完成这一步的 CPU 才能成为亲和性、网络连接分片和远端唤醒目标。"),
                ("listing", {
                    "path": "os/src/main.rs 与 hal/src/component/entry/* · 启动协议摘要",
                    "lang": "Protocol",
                    "lines": [
                        "BSP: early address space -> heap -> frame allocator",
                        "BSP: traps -> devices -> filesystem -> network",
                        "BSP: allocate all per-CPU queues and shared registries",
                        "BSP: publish BOOT_READY with Release; start secondary CPUs",
                        "AP : observe BOOT_READY with Acquire",
                        "AP : init local trap/timer/IPI/executor; publish ONLINE",
                        "ALL: enter scheduler loop; only ONLINE CPUs receive work",
                    ],
                    "caption": "BSP/AP 的发布顺序与在线核边界"
                }),
            ],
        },
        {
            "title": "一次用户请求的端到端路径",
            "blocks": [
                ("h3", "系统调用入口与 Future"),
                ("p", "用户态执行 ecall 或 syscall 指令后，架构入口保存寄存器并解码为统一 TrapType。系统调用分发只读取经过校验的标量参数；指针参数由 UserPtr/UserMutPtr 或显式 copyin/copyout 访问。若操作立即完成，Future 在本次 poll 返回 Ready；若等待 I/O、网络、futex 或 timer，则登记 Waker 后返回 Pending。"),
                ("p", "设备完成中断不会在硬中断上下文执行复杂文件系统或网络逻辑。中断处理器确认硬件完成、更新最小状态并唤醒任务，后续协议推进回到执行器。这一拆分降低中断关断时间，也使同步块设备、异步页缓存和用户等待共享一套完成语义。"),
                ("h3", "返回用户态之前的统一收口"),
                ("p", "系统调用 Future 完成并不意味着可以立即恢复用户寄存器。返回路径还要检查未屏蔽信号、线程组退出、重启型系统调用、浮点/向量状态和地址空间是否仍有效。RyOS 将这些检查放在统一边界，避免每个系统调用自行拼装信号与上下文规则。"),
                ("figure", "syscall_path"),
            ],
        },
        {
            "title": "贯穿全系统的不变量",
            "blocks": [
                ("p", "复杂内核不能靠“尽量不出错”维持正确性，而要把关键事实写成能够检查的不变量。RyOS 的主要不变量可以归入四组：任务唯一入队、地址翻译发布、异步完成唯一性和生命周期闭合。它们分别对应调度、内存、I/O 和进程回收的最小可信边界。"),
                ("table", {
                    "caption": "跨子系统关键不变量",
                    "headers": ["领域", "不变量", "实现手段", "破坏后的处理"],
                    "rows": [
                        ["调度", "可运行任务至多位于一个队列", "原子入队状态+队列所有权", "assert/panic"],
                        ["内存", "旧翻译失效后才能回收帧", "mailbox、IPI、ACK", "有界等待后 panic"],
                        ["页缓存", "一个 miss 只有一个填充 leader", "占位页+取消守卫", "发布失败并唤醒 follower"],
                        ["块 I/O", "每个请求只完成一次", "请求状态机+token", "重复完成断言"],
                        ["进程", "全部清理完成后才发布僵尸可回收", "alive/inflight/done 三条件", "计数下溢或重复发布 panic"],
                    ],
                }),
                ("p", "这些断言不进入用户可控错误的正常路径。无效 fd、非法地址、资源耗尽和不支持参数返回 errno；只有状态已经不可信、继续运行会污染更多对象时才决定性终止。该边界既避免过度防御，也让题目一偶发卡死能够转化为可定位的根因。"),
            ],
        },
    ],
}


CORRECTNESS_CHAPTER = {
    "title": "关键正确性问题的根因修复",
    "intro": (
        "本章不按接口罗列 Bug，而按“不变量如何被破坏”复盘几个跨模块案例。每个案例都经历"
        "现象、广域定位、因果闭合、实现修复和回归验证五个阶段。"
    ),
    "sections": [
        {
            "title": "ThreadSet：退出开始不等于清理完成",
            "blocks": [
                ("figure", "exit_protocol"),
                ("p", "旧实现把 alive==0 视为线程组可以被父进程回收。这个条件只说明所有线程都开始退出，却不能说明最后一个线程已经完成 robust list、文件、地址空间和跨核 TLB 清理。父进程提前清空 ThreadSet 后，仍在 VM 清理的线程再次访问组状态，便出现 missing tid 或长期等待。"),
                ("p", "修复把退出改为两阶段事务。线程进入清理时增加 exit_cleanup_inflight，完成本线程资源清理后减少；唯一进程清理 owner 在共享资源收尾后设置 process_cleanup_done。只有 alive==0、inflight==0 且 done 为真时，才唯一发布 Ready/SIGCHLD。重复 owner、计数下溢或提前发布均以断言终止。"),
                ("listing", {
                    "path": "os/src/task/task.rs · ThreadSet 回收门",
                    "lang": "Rust-like",
                    "lines": [
                        "begin_exit(tid): alive -= 1; exit_cleanup_inflight += 1",
                        "owner_cleanup(): release shared process resources",
                        "owner_cleanup(): process_cleanup_done = true",
                        "finish_exit(tid): exit_cleanup_inflight -= 1",
                        "ready = alive == 0 && exit_cleanup_inflight == 0",
                        "        && process_cleanup_done",
                        "if ready { publish zombie and SIGCHLD exactly once }",
                    ],
                    "caption": "线程组两阶段退出的唯一发布条件"
                }),
                ("p", "formal-v2 通过插件和探针同时核对 trap、映射释放和 ThreadSet 事件，证明结束标记不是凭串口最后一行猜测。性能侧的同边界比较显示动态指令没有显著回归；一次墙钟上浮被宿主噪声否决，正确性修复因此保留。"),
            ],
        },
        {
            "title": "页缓存：leader 取消造成永久等待",
            "blocks": [
                ("figure", "singleflight_protocol"),
                ("p", "single-flight 用未就绪 Page 作为占位，只有 leader 负责读盘，follower 等待 ready。问题在于异步 leader 可能因信号、任务退出或 Future 被丢弃而取消；如果占位仍留在缓存，所有 follower 都会等待一个永远不会发布的页面，最终表现为所有核空闲而构建无进度。"),
                ("p", "修复引入取消守卫。守卫在 leader 正常完成时被显式提交；否则 Drop 路径把 Page 标记为失败、从缓存删除仍由自己拥有的占位，并唤醒全部 follower。follower 醒来后重新查找，可以成为新 leader 或传播真实 I/O 错误。删除动作只在缓存条目仍指向同一 Arc<Page> 时发生，避免旧 leader 删除后来成功替换的页面。"),
                ("table", {
                    "caption": "页缓存 single-flight 的并发交错",
                    "headers": ["交错", "旧行为", "修复后", "不变量"],
                    "rows": [
                        ["两核同时 miss", "可能重复读盘并覆盖", "一 leader、一 follower", "唯一填充者"],
                        ["leader I/O 失败", "占位可能永久保留", "发布失败并唤醒", "完成必可观察"],
                        ["leader 被取消", "follower 永久 Pending", "Drop 守卫收尾", "取消等价失败事务"],
                        ["旧 leader 晚到", "可能删除新页面", "Arc 身份复核", "只撤销自己的占位"],
                    ],
                }),
            ],
        },
        {
            "title": "COW、PTE 发布与同步 TLB 击落",
            "blocks": [
                ("p", "COW 写缺页不是“复制一页再改 PTE”这么简单。若其他核仍缓存旧的只读或旧物理帧翻译，发起核在回收旧帧后可能产生别名访问；若先公布 dirty 再完成失效，文件共享映射的写者顺序也会失真。"),
                ("p", "RyOS 把修改拆成准备、发布和回收：先分配并复制新页，持有足够引用；再写 PTE 并执行本地失效；向可能运行该地址空间的远端 CPU 发送 mailbox；等待所有 ACK；最后才降低旧帧引用或发布依赖该更新的状态。OOM 发生在提交点前时，撤销新页并保持旧映射。"),
                ("listing", {
                    "path": "os/src/smp/tlb.rs 与 os/src/mm/vm/uvm.rs",
                    "lang": "Protocol",
                    "lines": [
                        "prepare new frame and contents",
                        "lock page table; replace PTE; publish PTE writes",
                        "invalidate local translation",
                        "enqueue remote shootdown requests; send IPI",
                        "wait until every target publishes ACK",
                        "only now drop old frame / expose dependent state",
                    ],
                    "caption": "COW 与映射修改的提交顺序"
                }),
                ("p", "invalid→valid 的新叶在没有旧缓存翻译时走免刷新快路；修改既有有效 PTE、权限或物理页时仍走完整协议。LA 还必须遵守软件 refill、pair 粒度和 INVTLB 语义，不能直接复制 RV 的 sfence 代码。"),
            ],
        },
        {
            "title": "真实在线核数与网络静默失败",
            "blocks": [
                ("p", "一类难以复现的问题来自把编译期核数上限当成在线核数。连接分片或任务亲和性经过哈希后落到尚未启动的 CPU，任务并未崩溃，只是进入无人轮询的本地队列；在题目一中表现为网络测试没有输出，在长构建中则表现为局部连接永久等待。"),
                ("p", "修复把 online mask 设为唯一事实来源。副核完成本地执行器与中断初始化后才发布 online；网络 shard 数、调度目标、IPI 和负载迁移都对 mask 取交集。目标核离线或不存在时，任务退回当前核或已知在线核，而不是静默投递。"),
                ("p", "这一案例说明统一抽象层只能统一接口，不能替代启动时事实。相同 Rust 类型在 RV 与 LA 都能编译，并不能保证两边的核发布顺序、设备中断或拓扑一致；必须用运行时证据验证。"),
            ],
        },
        {
            "title": "从卡死现象到决定性根因",
            "blocks": [
                ("p", "并发卡死常发生在离最后一条串口输出很远的位置。RyOS 的广域探针先按 trap、syscall、fault、scheduler、I/O、TLB 和生命周期给出低频总账，判断系统仍在哪些子系统推进；深度探针随后只追踪候选对象的状态转移和发布配对。"),
                ("p", "若探针确认关键不变量被破坏，继续运行只会制造更多假象。例如 ThreadSet 计数下溢、页缓存占位无 owner、块请求重复完成和 TLB ACK 永久缺失均不能伪造成 errno。明确 panic 保留对象标识、CPU、状态和最近事件，使一次官方机会能够产生可行动证据。"),
                ("table", {
                    "caption": "卡死诊断的证据收敛",
                    "headers": ["层次", "记录内容", "回答的问题", "停止条件"],
                    "rows": [
                        ["广域", "各子系统计数与最近进度", "哪里仍在动", "锁定一至两个候选域"],
                        ["对象", "tid/mm/page/request 身份", "谁在等待谁", "生命周期能够闭合"],
                        ["因果", "发布、唤醒、ACK 顺序", "哪一边缺失", "可构造不变量断言"],
                        ["裁决", "短复现+回归", "修复是否覆盖同类入口", "探针可删除或门控"],
                    ],
                }),
            ],
        },
    ],
}


PERFORMANCE_CHAPTER = {
    "title": "性能演进、创新实践与负结果",
    "intro": (
        "本章把性能工作视为可证伪的工程实验，而不是优化清单。先说明构建负载的动态组成，再复盘"
        "已锁定的主要收益、跨架构迁移和被数据否决的方案。"
    ),
    "sections": [
        {
            "title": "为什么构建负载能检验整个内核",
            "blocks": [
                ("p", "Cargo 构建同时包含大量短进程、长生命周期编译器、并行文件扫描、动态链接、匿名内存、文件映射、管道和 futex。每个单元近似线性增加的同时，峰值并发和缓存工作集不断变化，因此它既放大固定热路，也放大生命周期中的低概率交错。"),
                ("figure", "workload_costs"),
                ("p", "插件基线显示 RV Phase2 约执行 1.220 T 条客体动态指令，其中内核地址范围约 269.336 B；3.020 M 次系统调用、4.127 M 次缺页和 2.490 M 次时钟中断共同构成内核预算。优化必须解释这些数量中的主要部分，不能只依据函数看起来复杂。"),
                ("table", {
                    "caption": "BuildStorm 对内核模块的压力",
                    "headers": ["用户行为", "主要内核路径", "常见固定税", "正确性风险"],
                    "rows": [
                        ["Cargo 启动 rustc", "fork/exec/ELF/auxv", "资源复制、信号检查", "生命周期提前发布"],
                        ["编译源文件", "mmap/fault/page cache", "PTE 查找、TLB 失效", "COW 与共享页混淆"],
                        ["并行依赖", "futex/pipe/epoll", "空轮询、Waker 分配", "丢唤醒"],
                        ["链接输出", "ext4/writeback/block I/O", "重复填充、串行完成", "时间戳与完成配对"],
                        ["任务结束", "exit/wait/reap", "组锁与跨核清理", "提前回收"],
                    ],
                }),
            ],
        },
        {
            "title": "从错误基线到可复现实验尺",
            "blocks": [
                ("p", "本地 TCG 墙钟同时受到宿主调度、温控、Docker、磁盘状态和日志影响。一次异常快运行曾被误当成稳定基线，后续正确性修复看似造成回归；相同边界插件却显示最新版动态指令下降。由此，项目把“运行一次”改造成“锁定工作量和产物的实验协议”。"),
                ("p", "Phase2 实验使用同一只读暖盘派生克隆；两侧在启动前锁定 kernel、ELF、IMG、插件和脚本哈希。结果同时记录完成单元集合、阶段 marker、Panic、宿主资源和起止时间。插件回答动态工作量是否减少，关闭插件的静默完整运行裁决最终墙钟。"),
                ("listing", {
                    "path": "测试日志与 run.meta · 最小实验元数据",
                    "lang": "Metadata",
                    "lines": [
                        "git_commit / feature_set / kernel_sha256 / elf_sha256",
                        "image_parent_sha256 / clone_id / qemu_command",
                        "plugin_sha256 / marker_window / completed_units",
                        "start_time / end_time / host_sleep_or_load",
                        "panic_count / exit_status / artifact_sha256",
                    ],
                    "caption": "能够复核一项性能结论的最小元数据"
                }),
            ],
        },
        {
            "title": "common3：三条超级热路的批量落地",
            "blocks": [
                ("p", "SignalIntrFut::poll 的无信号路径位于数百万次等待之前，两个热点块合计约 18.2 B 条内核指令。绝大多数 poll 没有未屏蔽信号，因此普通位图为空时直接返回 Pending，把实时信号 BTreeMap 检查留给慢路。快路的前置条件是普通和实时 pending 均可被可靠区分，不能用“通常没有实时信号”替代语义。"),
                ("p", "堆分配的 size-class 原本经过通用查找，实际只有固定十档；改为单调阈值分类。WakerCell 原本为注册槽分配 Box，并在同任务重复注册时制造自唤醒；改为槽内 Option<Waker>，同任务替换不唤醒，不同 waiter 在锁外唤醒旧值。三项都有巨大调用量，因而作为一个批次落地。"),
                ("p", "一次同暖盘、静默、完整 191/191 的受控实验从 2735.28 s 降至 1924.05 s，缩短 29.66%。论文只宣称批次整体收益，不把 811.23 s 人为分摊给三个修改。两次受宿主睡眠和人工停止影响的复跑被标为无效，不用于增加或否定结论。"),
                ("table", {
                    "caption": "common3 的证据链",
                    "headers": ["方向", "动态依据", "实现", "语义保护"],
                    "rows": [
                        ["信号空快路", "18.2 B 热点指令", "位图为空 O(1) 返回", "实时队列仍走慢路"],
                        ["固定 heap 分类", "分配路径高频且十档固定", "阈值分类", "对齐/大对象绕过"],
                        ["WakerCell", "注册与自唤醒高频", "去 Box、抑制同任务唤醒", "wake-before-register 补偿"],
                    ],
                }),
            ],
        },
        {
            "title": "从 RISC-V64 向 LoongArch64 迁移优化",
            "blocks": [
                ("p", "迁移的第一步不是复制代码，而是拆分机制与架构前提。Waker、固定分类、页缓存 single-flight 和任务生命周期属于通用语义，可以共享；Sstc、satp、sfence 粒度和 RV ASID 编码属于架构实现，LA 必须分别实现 CSR timer、PGDL/PGDH、INVTLB 和软件 refill 协议。"),
                ("p", "LA Phase1 插件窗口记录总预算约 1.8098 T、内核约 263.341 B；相对可比旧记录，总预算下降 7.18%、内核下降 34.64%。这些数据证明批量迁移确实降低客体工作量，但不能直接换算官方秒数。官方完整链路则显示 LA 的 446 工具阶段和 ArceOS 正式构建均明显领先最新 Linux 参考。"),
                ("p", "迁移过程中保留了架构专属证据门：异常号由校准负载确认，页表行为由反汇编和 PTE/INVTLB 计数确认，FP/LSX/LASX 的用户 ABI 与 HWCAP 分开审计。缺少主要动态占比的 memcpy、BTree 或 refill 猜测不进入优化批次。"),
            ],
        },
        {
            "title": "被数据否决的优化",
            "blocks": [
                ("p", "性能工程的重要产物不只有成功修改，还包括能够阻止重复试错的负结果。THP 默认开启在历史 A/B 中回归约 1.45–1.60 倍；匿名缺页约 97.4% 为写，扩大匿名 fault-around 会提前分配并清零大量无用页；1.25×/1.5× 超额订阅使亲和映射折叠并加剧失衡。"),
                ("p", "块队列没有满队列证据，heap magazine 命中率约 99.89%，继续扩大它们无法解释主要预算。QEMU 对单页、ASID 和整表 sfence 粒度不敏感，研究粒度不如减少刷新次数有效。上述方向只有在未来插件显示工作量结构发生明显变化时才重新打开。"),
                ("table", {
                    "caption": "主要负结果及停止理由",
                    "headers": ["方案", "原始直觉", "观测结果", "决策"],
                    "rows": [
                        ["THP 默认开启", "减少 TLB miss", "墙钟显著回归", "现场赛分支移除"],
                        ["匿名写 fault-around", "摊薄缺页", "写缺页占绝大多数，清零放大", "不实施"],
                        ["超额订阅", "隐藏等待", "亲和折叠与调度失衡", "默认关闭"],
                        ["扩大块队列", "提高 I/O 并行", "qfull=0", "停止"],
                        ["扩大 heap magazine", "减少 buddy", "命中率已约 99.89%", "停止"],
                        ["继续研究 sfence 粒度", "精确失效更快", "TCG 忽略粒度", "只优化次数"],
                    ],
                }),
            ],
        },
    ],
}


EXPANSIONS = {
    ("异步执行器与多核调度", "启动顺序与每核执行状态"): [
        ("h3", "每 CPU 数据与共享数据的分界"),
        ("p", "每 CPU 状态保存当前任务、内核栈、调度队列、时间记账和本地网络入口；共享状态只保留任务注册表、online mask 和必要的跨核邮箱。把高频 enqueue/dequeue 留在本地，可以避免每次 poll 都争夺中心锁。跨核操作必须显式经过可偷队列、IPI 或 mailbox，因此共享发生的位置能够被插件和探针观测。"),
        ("p", "初始化顺序同样遵循这一分界：共享注册表先构造，每 CPU 对象再绑定 CPU id，最后才允许远端投递。调度器遇到无效 CPU id 不做宽泛回退掩盖错误，而是对外部亲和性请求返回错误、对内部投递不变量使用断言。"),
    ],
    ("异步执行器与多核调度", "Future 状态机与每 CPU 内核栈"): [
        ("h3", "Poll、Pending 与唤醒的基本语义"),
        ("p", "Future 每次 poll 必须完成有限工作：要么返回 Ready，要么在返回 Pending 前把当前 Waker 注册到能够改变条件的对象中。先检查条件再注册会产生 wake-before-register 窗口；只注册不复查又可能错过注册前已经发生的事件。RyOS 的等待结构通常采用“检查—注册—复查”或 pending 位补偿。"),
        ("p", "每 CPU 内核栈只在当前 CPU 执行陷入和 poll 时使用，不能随 TaskBlock 迁移。跨 await 持有栈上用户指针、禁中断锁或仅本核有效引用会把本地对象带到另一时刻甚至另一 CPU，因此通过短临界区和显式拷贝避免。"),
        ("table", {"caption": "Future 等待协议的三类竞态", "headers": ["竞态", "错误结果", "RyOS 约束"], "rows": [["事件发生在注册前", "永久睡眠", "注册后复查或 pending 补偿"], ["Waker 替换时回调重入", "槽锁死锁", "锁内取出、锁外 wake"], ["Future 取消", "等待节点泄漏", "Drop/取消守卫唯一摘除"]]}),
    ],
    ("异步执行器与多核调度", "分层就绪队列、vruntime 与工作窃取"): [
        ("h3", "局部性、公平与负载均衡"),
        ("p", "本地队列保护缓存局部性，vruntime 约束长期公平；可偷队列只接收允许迁移的普通任务，实时或严格绑核任务不进入。空闲核选择 victim 时避开自己，并保留 victim 的最低生存任务，防止两个核同时把同一队列抽空又互相窃取。"),
        ("p", "远端 wake 必须区分“把任务放到哪里”和“是否需要打断目标核”。任务先以 Release 发布到队列，再根据 idle 状态决定是否发送 IPI；IPI 只是提示，队列状态才是事实。即使提示丢失，目标核的双检 WFI 协议也不会永久睡眠。"),
    ],
    ("异步执行器与多核调度", "Waker 注册、定向唤醒与 WFI"): [
        ("h3", "从热点证据到零分配唤醒"),
        ("p", "旧 WakerCell 的 Box 分配与同任务自唤醒落在网络、futex、timer 和文件 I/O 的共同热路。优化后槽只持有 Option<Waker>；will_wake 判定同一任务时替换而不唤醒，减少无意义的重新入队。不同任务替换仍唤醒旧 waiter，保持单槽不会永久遗忘。"),
        ("p", "WFI 前先观察本地与可偷队列，再发布 idle 位，随后二次检查；若第二次发现工作则清除 idle 并继续。入队方只有观察到 idle 才发送 resched IPI，从而把无条件广播变成定向提示。"),
    ],
    ("异步执行器与多核调度", "时间片、抢占与时间读取复用"): [
        ("h3", "抢占不是越频繁越公平"),
        ("p", "时钟中断既承担超时推进，也承担 CPU 密集任务的抢占。过高频率会把构建负载切碎并放大 trap 与调度记账；过低又会让单个 rustc 长时间独占 CPU。RyOS 在阻塞路径主动让出，在纯计算路径保留有限时间片，并让一次时钟读取同时更新 vruntime、线程 CPU 时间和调度统计。"),
        ("p", "RV 探测 Sstc 后直接写 stimecmp，避免每次 timer 设置经 SBI 进入更高特权级；不支持时保持兼容回退。能力探测在 timer IRQ 开启前完成，避免正常非法指令被用户异常路径误处理。"),
    ],
    ("异步执行器与多核调度", "资源治理的收缩"): [
        ("h3", "删除没有策略入口的固定税"),
        ("p", "早期资源治理在 syscall、read/write 等路径执行配额检查，但用户态没有完整策略写入口，默认根组永远放行。这种“看起来健壮”的机制只制造原子操作和分支。当前版本删除无读者的 CPU quota、I/O token bucket 和等待链，只保留确有消费者的 weight、PID 与内存记账。"),
        ("p", "收缩并不等于放弃资源语义：fork 与 clone 仍按进程/线程边界继承组关系，资源耗尽仍返回标准错误。原则是机制必须有可配置策略或真实读者，否则不应在百万次热路上征税。"),
    ],
    ("虚拟内存与跨核地址一致性", "地址空间对象与双架构映射"): [
        ("h3", "VMA、页表与 ASID 的职责"),
        ("p", "VMA 描述一段虚拟地址的合法范围、权限、映射类型和文件偏移；页表描述当前已经驻留的翻译；ASID 让不同地址空间的 TLB 项能够共存。缺页处理先用 VMA 判断访问是否合法，再决定匿名零页、COW、文件缓存或共享内存路径，不能把“没有 PTE”直接等同于分配匿名页。"),
        ("p", "内核高半区映射对所有任务保持稳定，用户页表根随任务切换。RV 使用 Sv39；LA 使用 DMW 与多级页表。上层 UserAddrSpace 统一所有权和 VMA 操作，页表项编码、根寄存器与失效指令留在架构层。"),
    ],
    ("虚拟内存与跨核地址一致性", "物理帧与内核堆的多核快路径"): [
        ("h3", "本地缓存只缓存可无条件复用的对象"),
        ("p", "per-CPU 帧缓存吸收单页分配释放，批量向全局分配器补充或回收；heap magazine 缓存固定 size-class。带特殊对齐、大尺寸或含额外元数据的请求绕过快路，避免把不满足下一次请求的对象塞入本地缓存。"),
        ("p", "插件与计数显示 magazine 命中率已经很高，buddy fallback 稀少，因此进一步扩大缓存只会增加内存滞留。优化重点从“缓存更多”转向“减少分类成本和避免全局原子”，形成固定十档分类。"),
    ],
    ("虚拟内存与跨核地址一致性", "匿名页、COW 与文件缺页"): [
        ("h3", "四类缺页必须先分类"),
        ("p", "匿名读可映射共享零页，首次写再分配；匿名私有写直接分配清零页；COW 写根据引用数复制或原地提权；文件缺页从 inode 的 FilePageCache 获得 Page。四类路径的权限、dirty 和回收语义不同，不能共享一个“缺页后给可写页”的宽泛实现。"),
        ("p", "文件 fault-around 只扫描同一 VMA、同一文件且已在页缓存 ready 的相邻页，并用一次范围下潜代替逐页 BTree 查找。它不预读匿名写页，也不为未驻留文件页主动 I/O，因此避免重演 THP 与匿名预分配的负结果。"),
        ("figure", "page_fault_flow"),
    ],
    ("虚拟内存与跨核地址一致性", "页表发布、失败回滚与映射闭包"): [
        ("h3", "映射是一个事务而非一次写内存"),
        ("p", "批量 mmap、ELF 装载和 fault-around 可能在中途 OOM。实现必须记录已经建立的 PTE、页引用和记账，失败时逆序撤销；若部分映射已经对其他核可见，还要完成对应失效。只返回 ENOMEM 而保留半张映射会让后续 fault 观察到不可解释状态。"),
        ("p", "LA rmeta 专项用插件记录页事件和 PTE 发布，43,072 个页面逐项闭合。该方法把“最终没有 panic”提升为“每个准备事件都有唯一提交或撤销”，能够发现少量残留页和重复发布。"),
    ],
    ("虚拟内存与跨核地址一致性", "ASID、页表根复用与 lazy TLB"): [
        ("h3", "减少换根与整表刷新"),
        ("p", "若下一个任务与当前任务共享地址空间，写页表根和刷新 TLB 都是纯成本。处理器缓存当前 root/ASID/generation，相同根直接复用；generation 未变化时不补刷。ASID 回收通过版本推进使旧翻译失效，不能在仍有 CPU 使用旧版本时立即复用。"),
        ("p", "LA 的 lazy PGDL 和 root park/reuse 与 RV 的 satp/ASID 机制共享上层目标，却不共享寄存器实现。论文因此分别给出成本和失效协议，而不把 trait 抽象写成“硬件差异已消失”。"),
    ],
    ("虚拟内存与跨核地址一致性", "shootdown mailbox、ACK 与空轮询"): [
        ("h3", "正确性修复也可能引入新热点"),
        ("p", "权威 drain 让每个切换点检查 TLB mailbox，降低遗漏 ACK 的风险，却在 LA Phase1 被调用约 875 M 次，绝大多数为空。候选优化先用 Relaxed 读取判断“可能为空”，非空才进入 Acquire swap；IPI handler 仍始终权威 drain。"),
        ("p", "Relaxed 检查只是性能提示，不承担完成性。即使读到旧的空值，后续 IPI 或下一权威点仍会消费；真正取出请求和发布 ACK 保持 Acquire/Release。该区分是高收益快路与语义正确之间的平衡。"),
    ],
    ("虚拟内存与跨核地址一致性", "类型化用户访问"): [
        ("h3", "用户地址不是 Rust 引用"),
        ("p", "用户指针可能未映射、跨页、权限错误或在 await 期间被另一个线程 unmap。RyOS 不把它直接转换成长期存在的 &T/&mut T，而是按页验证并复制标量、字节串或 iovec。可能阻塞的系统调用在等待前复制必要元数据，完成后重新校验输出地址。"),
        ("p", "这既保护内存安全，也避免大量散落的裸指针检查。EFAULT 属于用户可控错误，应返回接口；只有页表对象、VMA 和复制器内部状态不一致时才触发内核断言。"),
    ],
    ("进程、线程与 Linux 用户态语义", "TaskBlock、线程组与资源所有权"): [
        ("h3", "共享不是布尔值，而是对象所有权组合"),
        ("p", "TaskBlock 表示可调度线程；同一线程组通过 Arc 共享地址空间、文件表、信号处置和 ThreadSet，线程私有寄存器、signal mask、robust list 与调度实体独立。clone flags 决定哪些对象共享，fork 则创建新进程锚点。"),
        ("p", "这种组合避免维护两套进程/线程控制块，但要求退出时区分线程资源和进程资源。两阶段回收正是由这一所有权结构推导出来，而不是为某个测试补丁式增加计数。"),
    ],
    ("进程、线程与 Linux 用户态语义", "fork、clone 与 vfork"): [
        ("h3", "创建路径的语义差异"),
        ("p", "fork 复制进程语义并建立 COW；clone 可以共享 VM、文件、信号或线程组；vfork 在 child exec/exit 前暂停 parent，且不能让 child 破坏父地址空间。RyOS 在真正调度 child 前完成 PID、父子关系、线程组和资源对象的登记，使任何可见任务都有完整所有权。"),
        ("p", "失败路径按构造逆序撤销：尚未发布的 PID、任务表项、页表引用和文件表不能泄漏。预登记但未运行的线程也必须响应 group-exit，避免 exec 或退出等待一个永远不会被调度的成员。"),
    ],
    ("进程、线程与 Linux 用户态语义", "exec 的原位映像替换"): [
        ("h3", "先构造新世界，再提交替换"),
        ("p", "exec 在独立 UserAddrSpace 中装载主 ELF、PT_INTERP 动态加载器、用户栈、argv/envp、auxv 和 TLS。所有地址与文件读取成功后才替换当前 mm；提交前失败保留旧程序，使 exec 返回标准错误而不是留下半个新映像。"),
        ("p", "提交时清理 CLOEXEC fd、重置信号 handler 与 altstack、终止线程组其他成员并更新 HWCAP。RV 与 LA 的 ELF machine、解释器路径、栈对齐和浮点能力不同；最近的双架构 HWCAP 修复把 auxv 构造统一到真实能力，而不是盲目公布内核内部尚未完成用户 ABI 审计的扩展。"),
    ],
    ("进程、线程与 Linux 用户态语义", "exit、wait 与两阶段线程组回收"): [
        ("h3", "父进程观察到的是发布后的僵尸"),
        ("p", "wait 只回收已经满足三条件门的进程，并按 pid、进程组、WNOHANG 等选项筛选。子进程状态变化先写 exit code/rusage，再以 Release 发布 ready 并唤醒父进程；父进程 Acquire 后才能读取完整状态。"),
        ("p", "SIGCHLD 和 wait queue 使用同一唯一发布点，避免一边认为子进程可回收、另一边仍在清理。父进程忽略 SIGCHLD 或设置特定标志时，自动回收仍走相同闭合协议。"),
    ],
    ("进程、线程与 Linux 用户态语义", "陷入、系统调用与异步等待"): [
        ("h3", "统一入口与可中断等待"),
        ("p", "架构层只负责保存 TrapContext 和解码原因，系统调用号、参数校验和 errno 由共享 Rust 实现处理。阻塞调用通过 DualSelect 让业务 Future 与 SignalIntrFut 竞争；信号胜出时取消或摘除等待节点，再按 SA_RESTART 和接口语义决定 EINTR 或重启。"),
        ("p", "被唤醒只代表条件可能改变，不保证数据已可读、锁已可得或子进程已匹配。所有等待返回后重新检查条件，允许虚假唤醒，也避免多个 waiter 被同一事件唤醒后同时消费。"),
    ],
    ("进程、线程与 Linux 用户态语义", "信号、实时队列与用户上下文"): [
        ("h3", "普通位图、实时队列与交付安全点"),
        ("p", "普通信号用位图合并重复投递，实时信号保留顺序和 siginfo。每线程 mask 决定可交付集合，SIGKILL/SIGSTOP 不可屏蔽。SignalIntrFut 的空快路只在普通位图和实时队列均无候选时返回 Pending。"),
        ("p", "交付发生在返回用户态的安全点：选择信号、构造对齐的 signal frame、保存通用与 FP/SIMD 状态、切换备用栈并修改用户 PC。sigreturn 对 frame 地址、标志和上下文边界重新校验，防止用户伪造内核地址或非法特权状态。"),
    ],
    ("进程、线程与 Linux 用户态语义", "futex 与 IPC"): [
        ("h3", "用户态快路与内核等待的配对"),
        ("p", "futex WAIT 在用户值等于期望时才入队，并在入队后再次检查，关闭值改变与睡眠之间的窗口。键由共享/私有映射语义构造，哈希分片让不同地址并行；WAKE/REQUEUE 在固定锁序下移动 waiter，robust list 在任务退出时修复 owner-dead。"),
        ("p", "管道、socketpair、消息队列和共享内存复用相同取消纪律：等待节点只有一个 owner，信号、超时、关闭和正常完成竞争时只有一条路径摘除并返回。资源不足与队列满返回 errno，不通过伪造空读写维持表面进度。"),
    ],
    ("文件系统、页缓存与块设备", "VFS 契约与同步/异步边界"): [
        ("h3", "路径名解析与对象缓存"),
        ("p", "VFS 通过 SuperBlock、Inode、Dentry 和 File 分离文件系统实例、持久对象、名字关系与打开状态。路径解析先在 dentry cache 查找，再调用具体文件系统；rename/unlink 需要同时维护目录项、inode 链接数和缓存失效。"),
        ("p", "元数据查找可以在短临界区同步完成，真正块 I/O 必须让出执行器。不得跨 await 持有目录或 inode 的禁中断锁；实现先获取稳定对象引用和操作意图，释放锁后执行 I/O，再重新加锁提交结果。"),
    ],
    ("文件系统、页缓存与块设备", "FilePageCache single-flight 协议"): [
        ("h3", "页缓存是文件映射与读写的共同权威"),
        ("p", "同一 inode、同一 page index 只存在一个权威 Page。read、write 的 RMW、mmap fault 和预读都通过 FilePageCache 获取它，避免用户映射看到一份数据而 read 看到另一份。ready、dirty、writeback 与失败状态通过发布顺序协调。"),
        ("p", "range 扫描把连续候选在一次 BTree 下潜中取出，fault-around 不再逐页查找。该算法优化有插件内核指令下降证据；继续换容器或扩大预读必须先证明当前树操作仍占主要预算。"),
    ],
    ("文件系统、页缓存与块设备", "文件映射与页缓存共享"): [
        ("h3", "MAP_SHARED 与 MAP_PRIVATE"),
        ("p", "共享文件映射直接安装 FilePageCache 的物理页，写入后标记同一 Page dirty；私有映射首次读也可共享缓存页，但写缺页必须复制为匿名私有页，不能污染 inode 缓存。truncate 与 unmap 需要处理 Filling、ready 和 writeback 中的页面。"),
        ("p", "页表安装与页缓存状态通过 TLB 协议关联：替换可写映射或撤销文件页后，必须等远端翻译失效才能回收或重新分配物理帧。"),
    ],
    ("文件系统、页缓存与块设备", "原生 ext4 的并发与时间语义"): [
        ("h3", "inode 唯一性、extent 与时间戳"),
        ("p", "同一磁盘 inode 号必须映射到唯一内存 inode 实例，才能共享锁、页缓存和 dirty 状态。extent、目录和块位图按对象拆锁，journal/metadata 更新遵循固定锁序，避免全局文件系统锁把并行编译串行化。"),
        ("p", "新建空 build-script 输出曾使用启动单调秒作为 mtime，Cargo 把它视为 1970 年旧文件并反复重建。修复把所有 inode 时间入口统一到 realtime；monotonic 仍只服务超时和调度。这个案例说明“数值递增”不等于 POSIX 时钟域正确。"),
    ],
    ("文件系统、页缓存与块设备", "virtio 块设备 multiflight"): [
        ("h3", "提交、完成与尾完成"),
        ("p", "multiflight 为每个请求分配 token 和完成状态，填充 descriptor 后通知设备；中断路径回收 used ring 并唯一唤醒对应 waiter。同步调用也通过同一请求对象等待，避免另建忙轮询协议。"),
        ("p", "LA PCI INTx 可能合并或丢失边沿，尾完成路径在安全点检查 used ring，保证已有完成不会因缺少新中断永久滞留。数据显示 qfull=0、direct_flush=0，说明当前主要问题不是队列深度。"),
        ("figure", "io_pipeline"),
    ],
    ("网络、设备与时间子系统", "官方拓扑下的设备发现"): [
        ("h3", "设备树、PCI 与可选设备"),
        ("p", "RV virt 机器主要通过 FDT 描述 virtio-mmio；LA 使用 PCI virtio 设备。DeviceManager 把总线枚举、资源分配、驱动匹配和中断绑定分阶段执行。第二块磁盘是可选项，根文件系统发现不能依赖其存在或非官方 bus 编号。"),
        ("p", "探测失败返回明确设备错误；已经声称存在但关键资源矛盾则视为内部不变量。正式验证逐字使用官方命令，避免本地附加设备掩盖缺少驱动或错误拓扑。"),
    ],
    ("网络、设备与时间子系统", "DMA、中断与设备所有权"): [
        ("h3", "硬件拥有缓冲区期间不能释放"),
        ("p", "virtio descriptor 发布后，DMA 缓冲区由设备拥有，直到 used ring 确认完成。Rust Arc/请求对象覆盖这一窗口，驱动不能因为提交 Future 被取消就立即释放物理页；取消只改变等待者，完成回收仍由设备路径执行。"),
    ],
    ("网络、设备与时间子系统", "per-core 网络处理与连接分片"): [
        ("h3", "接收单写者与连接局部性"),
        ("p", "CorePerCpuNet 为在线 CPU 保存本地协议推进入口，ConnShard 按连接标识分片。接收路径由单写者推进，用户 read/write 通过连接锁和 Waker 协作；不同连接分布到不同 shard，避免一把全局 socket 表锁。"),
        ("p", "分片数量和目标核只从 online mask 派生。连接迁移时先发布新归属，再唤醒目标 softirq；不能让两个核同时作为同一接收队列的权威写者。"),
    ],
    ("网络、设备与时间子系统", "TCP/UDP 与 Waker 热路径"): [
        ("h3", "协议正确性优先于局部吞吐"),
        ("p", "TCP 状态机处理握手、确认、重传、窗口、persist 和关闭；timer wheel 只触发到期事件，真正发送在网络任务中完成。WakerCell 去分配优化作用于 socket poll、收发和 timer，但不改变 TCP 条件判断。"),
        ("p", "历史上环回大 MSS 与绕过拥塞窗口看似减少包数，却造成重传和推进异常，最终恢复有限 MSS 与正常拥塞语义。高收益方案若改变协议，必须先证明端到端状态机闭合，不能以单次吞吐覆盖错误。"),
    ],
    ("网络、设备与时间子系统", "时间源、定时队列与 POSIX 时钟"): [
        ("h3", "时间域必须显式区分"),
        ("p", "monotonic 用于 sleep、deadline、重传和调度，不受墙钟设置影响；realtime 用于文件时间戳与 CLOCK_REALTIME；线程/进程 CPU time 来自调度记账。它们可以共享底层计数器换算，却不能共享纪元和调整语义。"),
        ("p", "每 CPU timer queue 保存本核截止事件，设置最早 deadline；时钟中断只把到期任务转为可运行。取消和信号与正常到期竞争时，等待节点唯一摘除。"),
    ],
    ("双架构 HAL 与 LoongArch64 专项演进", "HAL 边界：统一语义不等于统一成本"): [
        ("h3", "零成本 cfg 与真实架构分支"),
        ("p", "trait 统一上层所需能力，cfg 在编译期选择 RV 或 LA 实现，不在热路做运行时架构判断。统一的是“设置计时器”“安装映射”“发送 IPI”等语义，不是寄存器数量、异常成本或 TLB 行为。"),
        ("p", "每项 RV 优化迁移前检查前提：是否只依赖共享 Rust 数据结构，还是依赖 satp、SBI、PLIC 或硬件页表遍历。前者可批量共享，后者必须重新测量 LA。"),
    ],
    ("双架构 HAL 与 LoongArch64 专项演进", "启动、地址与页表差异"): [
        ("h3", "Sv39 与 LA 四级页表"),
        ("p", "RV64 Sv39 由 satp 选择根和 ASID，内核高地址按统一映射进入；LA 使用 DMW 建立早期直映，再通过 PGDL/PGDH 和多级页表管理翻译。LA 软件 refill 入口本身也是性能和正确性的一部分。"),
        ("p", "UserAddrSpace 对上保持 map/unmap/protect 接口，架构页表实现负责层级、PTE 位、leaf 判断和 dirty/access 语义。代码共享不能抹掉 page pair 与失效操作的差异。"),
    ],
    ("双架构 HAL 与 LoongArch64 专项演进", "trap、IRQ、IPI 与 TLB 差异"): [
        ("h3", "异常编号必须校准"),
        ("p", "RV 从 scause 解码并由 PLIC/软件中断分发；LA 从 ESTAT/ECODE、EIOINTC 和 IOCSR IPI 分发，并有独立 refill 入口。插件统计异常时必须先用短校准负载确认编号，不能把 RV 分类表复制到 LA。"),
        ("p", "IPI payload、timer clear 和 PCI INTx 都保留架构专属实现。上层 TLB mailbox 共享请求/ACK 协议，本地消费分别执行 sfence 或 INVTLB。"),
    ],
    ("双架构 HAL 与 LoongArch64 专项演进", "FP、LSX/LASX、信号 ABI 与 HWCAP"): [
        ("h3", "懒保存与能力公布是两个问题"),
        ("p", "LA 启动时关闭扩展使能，任务首次执行相应指令时建立状态并重试；从未使用的任务不承担完整 LASX 保存。切出、迁核、fork 和 signal frame 前保存已使用状态，恢复时按任务标志重新启用。"),
        ("p", "内核能够保存某组寄存器，不代表用户 ABI 已完全审计。当前 HWCAP 保守公布，避免动态加载器选择尚未验证的向量实现。RV 保存 F/D，RVV 明确列为未支持边界。"),
    ],
    ("双架构 HAL 与 LoongArch64 专项演进", "从 RV 迁移到 LA 的证据门"): [
        ("h3", "共享机制、架构机制与停止条件"),
        ("p", "迁移清单把方向分为共享、需 LA 重证和不迁移三类。共享项仍需双架构构建与短运行；LA 专属项用插件确认主要动态规模；没有高收益数据的方向直接停止，不以“不确定”长期挂起。"),
        ("p", "这种门槛防止重走 RV 早期依靠静态猜测逐项长跑的路线。批量落地已经锁定的通用项，再由细分插件统一验证，既减少测试成本，也能从事件分类中定位批次内纰漏。"),
    ],
}


EXTRA_CHAPTERS = [
    {
        "title": "复现实验、构建与测试指南",
        "intro": "本章把论文中的结论还原为可执行流程，明确正式运行、诊断运行和插件运行的边界。",
        "sections": [
            {
                "title": "构建配置与产物",
                "blocks": [
                    ("p", "正式候选必须从清理后的 target 构建，启用 smp 并生成与架构匹配的 kernel、带符号 ELF 和哈希。RV/LA 候选分别保存，不能在排队测试期间重建覆盖。AUTOTEST=y 自动剔除诊断 feature，诊断代码不进入正式产物。"),
                    ("table", {"caption": "构建产物及复核用途", "headers": ["产物", "用途", "必须记录"], "rows": [["kernel-rv/kernel-la", "QEMU 启动", "SHA-256、feature、提交"], ["带符号 ELF", "插件 PC 与反汇编", "与 kernel 同源哈希"], ["测试 IMG", "用户态工作负载", "母盘哈希与克隆关系"], ["插件二进制", "动态工作量统计", "源码与二进制哈希"], ["脚本", "阶段与退出条件", "脚本哈希和参数"]]}),
                ],
            },
            {
                "title": "官方等价启动参数",
                "blocks": [
                    ("listing", {"path": "RISC-V64 官方等价命令", "lang": "Shell", "lines": ["qemu-system-riscv64 -machine virt -kernel kernel-rv -m 16G -nographic -smp 8 \\", "  -bios default -drive file=sdcard-rv.img,if=none,format=raw,id=x0 \\", "  -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot \\", "  -device virtio-net-device,netdev=net -netdev user,id=net -rtc base=utc"], "caption": "RISC-V64 正式设备拓扑"}),
                    ("listing", {"path": "LoongArch64 官方等价命令", "lang": "Shell", "lines": ["qemu-system-loongarch64 -kernel kernel-la -m 36G -nographic -smp 12 \\", "  -drive file=sdcard-la.img,if=none,format=raw,id=x0 \\", "  -device virtio-blk-pci,drive=x0 -no-reboot \\", "  -device virtio-net-pci,netdev=net0 -netdev user,id=net0 -rtc base=utc"], "caption": "LoongArch64 正式设备拓扑"}),
                    ("p", "第二块磁盘可选，默认不挂载。所有内核运行在 Docker 中的 QEMU 完成；LA 日常优化可按准则使用 16 GiB/8 vCPU 降低迭代成本，最终正确性与提交验证必须恢复 36 GiB/12 vCPU。"),
                ],
            },
            {
                "title": "分层验证与停止条件",
                "blocks": [
                    ("table", {"caption": "从低成本到正式运行的验证层次", "headers": ["层次", "目标", "工作量", "失败处理"], "rows": [["编译检查", "语法、feature、双架构", "不启动内核", "立即修复"], ["短插件", "marker、地址、事件分类", "确定性短边界", "修脚本后重跑"], ["题目一", "用户语义与设备", "CAgent", "专项探针定位"], ["阶段 A/B", "主要机制收益", "相同 N/446 或 Phase2 边界", "无收益默认回退"], ["正式静默", "完成度与最终墙钟", "全新镜像、6250s", "只对合格候选执行"]]}),
                    ("p", "长跑前必须验证启动、阶段 marker、统计闭合、优雅停止、异常退出落盘和资源清理。一次采样无进度不等于卡死；监控结合最近有效输出、CPU、内存和事件计数。停止时使用精确 PID 或容器名。"),
                ],
            },
            {
                "title": "证据保存与清理",
                "blocks": [
                    ("p", "原始 qemu.log、plugin-summary、resources、meta、哈希和分析报告长期保留；经 A/B 证明真实提升的源码状态进入源码备份。可再生的大型镜像克隆、target 和重复二进制在建立哈希映射后清理，不能删除唯一暖盘或仍被运行进程引用的文件。"),
                    ("listing", {"path": "建议的实验目录", "lang": "Tree", "lines": ["experiment/", "  run.meta", "  qemu.log", "  plugin-summary.txt", "  resources.csv", "  hashes.sha256", "  analysis.md", "  artifacts/  # only irreplaceable paired binaries"], "caption": "可复现实验的最小目录结构"}),
                    ("p", "run.meta 不只记录命令行，还要写明样本是否具备性能比较资格。宿主睡眠、磁盘不足、人工终止、完成单元集合不同或暖盘 freshness 失败时，valid_for_ab 必须为 0，并给出稳定的 invalid_reason；原始输出仍然保留，用于解释环境与脚本故障。"),
                    ("table", {"caption": "运行元数据的最小判定字段", "headers": ["字段组", "代表字段", "复核问题"], "rows": [["输入身份", "git/kernel/elf/img/plugin SHA-256", "运行的究竟是哪一版"], ["边界", "begin/end marker、completed units", "两侧工作量是否相同"], ["环境", "QEMU 参数、Docker image、CPU/内存", "拓扑是否一致"], ["结果", "exit、panic、artifact size", "是否完整成功"], ["有效性", "valid_for_ab、invalid_reason", "能否进入性能结论"]]}),
                    ("p", "带原始 PC 的插件日志必须保留匹配 ELF；如果为释放空间删除重复 ELF，需要先完成“唯一哈希—保留路径—关联运行”的映射。仅保存 kernel 文件名或重新编译一个相近 ELF，不能保证符号地址仍一致。"),
                    ("p", "清理过程也要可审计：先确认没有容器、QEMU 或分析器引用目标，再删除可再生临时克隆和 target；清理后更新总账。这样释放存储空间不会切断论文结论与原始证据之间的路径。"),
                ],
            },
        ],
    },
    {
        "title": "Linux 用户态兼容与功能覆盖",
        "intro": (
            "RyOS 的兼容目标不是实现同名函数，而是让 glibc、动态加载器、pthread 和常用工具观察到"
            "一致的接口语义。本章按用户态启动、进程线程、文件、网络和时间五组说明基础功能与边界。"
        ),
        "sections": [
            {
                "title": "ELF、动态加载器与进程初始栈",
                "blocks": [
                    ("p", "内核验证 ELF 头、program header、架构 machine 和可装载段，按 p_vaddr/p_offset 建立文件或匿名映射；BSS 超出文件部分清零。动态程序还要解析 PT_INTERP，装载对应架构的 ld-linux，并把入口切换为解释器入口。"),
                    ("p", "初始用户栈按 ABI 对齐，依次保存 argc、argv、envp 和 auxv。AT_PHDR、AT_PHNUM、AT_ENTRY、AT_PAGESZ、AT_RANDOM、AT_EXECFN、AT_HWCAP 等值必须与实际映像和硬件能力一致。错误 HWCAP 会让动态加载器选择内核无法正确保存的指令路径，比单个系统调用缺失更隐蔽。"),
                    ("table", {"caption": "ELF 启动链的关键输入与失败语义", "headers": ["对象", "基本作用", "校验/构造", "失败结果"], "rows": [["主 ELF", "定义用户映像", "machine、段范围、权限", "ENOEXEC"], ["PT_INTERP", "选择动态加载器", "路径、架构与可访问性", "ENOENT/ENOEXEC"], ["用户栈", "传递参数和环境", "大小、对齐、跨页写入", "EFAULT/ENOMEM"], ["auxv", "传递内核与硬件事实", "入口、页大小、随机数、HWCAP", "提交前终止 exec"]]}),
                ],
            },
            {
                "title": "进程、线程与同步接口",
                "blocks": [
                    ("p", "glibc 与 pthread 依赖 clone、set_tid_address、set_robust_list、futex、tgkill、rt_sigprocmask、rt_sigaction、exit_group 和 wait 系列接口共同工作。任何一个接口只实现“正常返回”而缺少退出或信号交错，都会在高并发构建中变成稀有卡死。"),
                    ("p", "RyOS 让 clone flags 决定资源共享，用 ThreadSet 管理线程组，用 robust list 在 owner 退出时修复用户锁，用 futex 分片等待队列完成阻塞与唤醒。信号和超时能够中断等待，但取消路径必须从队列中唯一摘除节点。"),
                    ("table", {"caption": "glibc/pthread 依赖的核心接口族", "headers": ["接口族", "代表调用", "内核对象", "关键语义"], "rows": [["创建", "fork/clone/vfork", "TaskBlock、UserAddrSpace", "共享标志与发布顺序"], ["线程初始化", "set_tid_address/robust_list", "线程私有状态", "退出清理"], ["同步", "futex wait/wake/requeue", "FutexKey、waiter", "双检与唯一摘除"], ["信号", "rt_sig*/tgkill", "SigSet、实时队列", "mask、顺序与上下文"], ["回收", "exit_group/wait4", "ThreadSet、zombie", "两阶段清理"]]}),
                ],
            },
            {
                "title": "文件、目录与内存映射接口",
                "blocks": [
                    ("p", "文件兼容不仅包含 read/write，还包含 openat、fstat、getdents、rename、unlink、link、symlink、truncate、fsync、fcntl、poll/epoll 和 mmap。路径解析要处理当前目录、根目录、符号链接和权限；File 维护偏移与打开标志，Inode 维护持久元数据和页缓存。"),
                    ("p", "read/write 与 mmap 共享 FilePageCache，避免两套数据副本。MAP_SHARED 的写入进入 inode dirty 状态，MAP_PRIVATE 在首次写时 COW。fsync 需要等待数据页、文件系统元数据和块设备完成，而不是只把请求送入队列。"),
                    ("table", {"caption": "文件接口与内部权威对象", "headers": ["用户接口", "权威对象", "异步边界", "常见错误"], "rows": [["openat/getdents", "Dentry/Inode", "目录块读取", "缓存与目录项不一致"], ["read/write", "File/Page", "page fill/writeback", "并发 miss 覆盖"], ["mmap", "VMA/Page/PTE", "文件缺页", "私有写污染共享页"], ["rename/unlink", "目录+inode", "元数据提交", "锁序与链接数"], ["fsync", "dirty Page/BlockCache", "写回与设备完成", "过早返回"]]}),
                ],
            },
            {
                "title": "网络、事件等待与时间接口",
                "blocks": [
                    ("p", "socket、bind、listen、accept、connect、send/recv、shutdown 与 poll/epoll 共同组成网络接口。非阻塞调用在条件不满足时返回 EAGAIN；阻塞调用登记 Waker 并允许信号/超时竞争。被唤醒后必须重新检查协议条件，因为同一事件可能唤醒多个 waiter。"),
                    ("p", "clock_gettime、nanosleep、timer、select/poll timeout 分别依赖 realtime、monotonic 或 CPU time。接口层显式选择时钟域，底层 deadline 统一进入每 CPU 定时队列；文件时间戳始终使用 realtime。"),
                    ("table", {"caption": "事件与时间接口的等待语义", "headers": ["接口", "等待条件", "中断/超时", "完成后复查"], "rows": [["accept/connect", "连接状态变化", "EINTR/ETIMEDOUT", "TCP 状态机"], ["recv/send", "缓冲与窗口", "EINTR/EAGAIN", "可读/可写条件"], ["epoll/poll", "事件集合非空", "timeout/signal", "重新扫描 fd"], ["nanosleep", "monotonic deadline", "返回剩余时间", "当前时刻"], ["wait", "匹配子进程 ready", "WNOHANG/signal", "pid/组选项"]]}),
                ],
            },
            {
                "title": "当前覆盖边界与回归范围",
                "blocks": [
                    ("p", "官方 CAgent 双架构 10/10 证明 CPU、日期、阶乘、文件创建、目录、读写、搜索、空间统计、内核信息和网络路径在相应工作负载中成立；BuildStorm 进一步证明动态加载、进程线程、文件映射、同步和链接路径能够承受长时间并发。"),
                    ("p", "这些结果不等于全部 Linux 接口或 LTP 全通过。当前明确边界包括 RVV 未实现、LA FP/LSX/LASX 用户 ABI 与 HWCAP 保守公布，以及部分 Linux 长尾调度接口仍待覆盖。最终复测还需包含 basic、BusyBox、iperf/netperf、iozone、cyclictest、UnixBench 和必要 LTP 子集。"),
                    ("table", {"caption": "测试结果与可声明范围", "headers": ["证据", "已经覆盖", "不能外推"], "rows": [["CAgent 10/10", "十项功能路径及相应错误处理", "所有 syscall/LTP"], ["BuildStorm", "glibc、动态加载、进程、VM、文件与同步长线", "全部用户应用"], ["双架构满分", "官方 RV/LA 拓扑下完成度", "其他设备与核数"], ["插件 A/B", "同 QEMU 环境的动态工作量变化", "真实硬件 PMU/跨平台秒数"]]}),
                    ("p", "basic 与 BusyBox 侧重启动、命令行和常见文件接口；iperf/netperf 侧重 socket、事件等待与 timer；iozone 侧重文件数据、页缓存和写回；cyclictest 检查调度与时钟延迟；UnixBench 混合进程、管道、文件和计算。复测时应按这些模块建立失败归属，而不是把所有结果合成一个“兼容率”。"),
                    ("p", "LTP 适合扩大接口与错误路径覆盖，但不同用例依赖内核配置、权限模型或尚未声明的扩展。论文只把实际运行且环境匹配的结果写入结论，未运行或未闭合的长尾保持显式边界。"),
                    ("callout", "兼容性结论", "只声明由对应测试覆盖的接口和交错；没有被负载触发的长尾语义保持明确边界，不用“Linux 完全兼容”概括。"),
                ],
            },
            {
                "title": "复测矩阵与失败归属",
                "blocks": [
                    ("p", "复测采用“接口族—内核对象—设备路径”三层归属。某个命令失败时，先确认 ELF/解释器和基础文件是否成功，再观察系统调用返回与内核对象状态，最后检查设备完成；这样可以区分缺少用户态文件、ABI 错误、等待协议和驱动问题。"),
                    ("table", {"caption": "赛后复测的模块化归属矩阵", "headers": ["测试", "主要接口族", "核心对象", "首要诊断证据"], "rows": [["basic/BusyBox", "exec/open/read/stat/wait", "Task、VFS、ELF", "返回码与加载路径"], ["iperf/netperf", "socket/epoll/timer", "Socket、Waker、NIC", "连接状态与 IRQ"], ["iozone", "read/write/mmap/fsync", "Page、Inode、Block", "dirty/完成代际"], ["cyclictest", "clock/nanosleep/sched", "Timer、runqueue", "deadline 与唤醒延迟"], ["UnixBench", "fork/pipe/file/compute", "Task、Futex、Pipe", "长尾 syscall 分类"], ["LTP 子集", "错误路径与边界", "按用例确定", "errno 与内核不变量"]]}),
                    ("p", "功能回归首先使用正式静默内核，避免诊断输出改变测试语序。若失败无法由用户输出定位，再启用与候选域匹配的低频探针；只有状态机已经收敛到单一对象时才部署深度事件。修复完成后回到 AUTOTEST 静默产物，重跑原失败项和共享机制所影响的双架构邻接项。"),
                    ("p", "性能测试与功能测试使用同一官方设备拓扑，但结果口径分开：吞吐或延迟样本记录宿主负载与重复次数，功能样本记录成功条件和 errno。一个性能样本变慢不能覆盖功能成功，一个功能样本通过也不能证明没有固定热税。"),
                ],
            },
        ],
    },
    {
        "title": "术语、模块与源码索引",
        "intro": "本章为读者提供从论文概念回到源码的入口，并统一容易混淆的术语。",
        "sections": [
            {
                "title": "核心术语",
                "blocks": [
                    ("table", {"caption": "论文核心术语", "headers": ["术语", "本文含义", "不等同于"], "rows": [["Phase1", "构建 tg-xtask 的约 446 个单元", "正式计分 elapsed_s"], ["Phase2", "执行 tg-xtask 构建 ArceOS", "整个 QEMU 运行"], ["暖盘", "通过 freshness 的完整 Phase1 快照", "只有 tg-xtask 文件存在"], ["静默运行", "关闭插件与诊断输出", "没有必要错误输出"], ["插件指令", "QEMU TB 客体动态预算", "硬件 PMU retired instructions"], ["single-flight", "同一键只有一个填充 leader", "全局串行化"], ["shootdown", "跨核使旧地址翻译失效", "刷新文件数据缓存"], ["决定性 Panic", "状态已不可信时暴露根因", "处理用户输入错误"]]}),
                ],
            },
            {
                "title": "源码导航",
                "blocks": [
                    ("table", {"caption": "论文主题与源码入口", "headers": ["主题", "主要文件", "关键对象/函数"], "rows": [["执行器", "os/src/executor/mod.rs", "per-CPU queue、IDLE_MASK、wake"], ["处理器", "os/src/processor/processor.rs", "root/ASID cache、switch"], ["任务", "os/src/task/task.rs", "TaskBlock、ThreadSet、fork/exec/exit"], ["信号", "os/src/task/signal.rs", "SignalIntrFut、可中断等待"], ["内存", "os/src/mm/vm/uvm.rs", "UserAddrSpace、fault、COW"], ["TLB", "os/src/smp/tlb.rs", "mailbox、shootdown、ACK"], ["页缓存", "os/src/fs/page/cache.rs", "FilePageCache、single-flight"], ["ext4", "os/src/fs/ext4_native/native", "inode、extent、block cache"], ["块设备", "os/src/drivers/block/multiflight.rs", "IoRequest、完成配对"], ["网络", "os/src/net/core_net.rs、conn_shard.rs", "per-core、分片"], ["HAL", "hal/src/component", "entry/trap/irq/timer/pagetable"]]}),
                ],
            },
            {
                "title": "论文结论的适用边界",
                "blocks": [
                    ("p", "官方耗时只绑定所列日志、平台参数与提交阶段；本地插件数据只用于同环境归因。common3 的 29.66% 是一次完整受控批次结果，不拆分为单项收益；LA 插件的指令下降不是官方秒数。CAgent 10/10 也不等于 LTP 全通过。"),
                    ("p", "官方满分、双架构各测试组得分、分阶段耗时和队伍信息已经由最新原始输出与排行榜截图闭合。最终提交号仍属于出版元数据，不改变已经由源码与日志支撑的模块说明。"),
                ],
            },
        ],
    },
]
