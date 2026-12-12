########################################################
# KERNEL (for local debug)
########################################################

# features
KERNEL_FEATURES := 

ifeq ($(FS), fat32)
KERNEL_FEATURES += fat32
endif

# `SMP` 是 QEMU 的在线核数，不是是否编译 SMP 框架的开关。单核和多核
# 始终使用同一套 SMP 内核：SMP=1 必须让 IPI、远端队列、TLB shootdown、
# work stealing 等路径按“没有远端 CPU”安全退化，而不能靠不编译代码掩盖问题。
SMP ?= 1
VALID_SMP_COUNTS := 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16

ifneq ($(strip $(SMP)),)
ifeq ($(filter $(SMP),$(VALID_SMP_COUNTS)),)
$(error SMP must be an integer between 1 and 16, got '$(SMP)')
endif
endif

SMP_FEATURE_ENABLED := 1
KERNEL_FEATURES += smp

# [现场专项探针] SELF_DIAG=1 只编译显式 `self_diag!` 调用，不隐式打开
# INFO、heartbeat、flight recorder 或周期报告。普通日志等级在下方独立选择。
ifneq ($(filter-out 0 1,$(SELF_DIAG)),)
$(error SELF_DIAG must be 0 or 1, got '$(SELF_DIAG)')
endif
ifeq ($(SELF_DIAG),1)
KERNEL_FEATURES += self_diag
endif

# ★[生产默认·RV幽灵线程根治] WORK_STEAL：被动工作窃取已经是统一 SMP 内核的一部分。前因:新生线程(fresh spawn)入目标核
#   【本地队(非可偷)】,若目标核被 exec 的 5s 忙自旋霸占(不回 run_until_idle 排空队列)→ 新生兄弟的
#   runnable 永远躺队里无人 poll → status=Running 幽灵线程 → exec 等它超时强杀 → IPI 风暴活锁(本地官方
#   盘复现坐实:tid 幽灵 cstep 恒=1)。开 work_steal 后新生任务入【可偷】队,空闲核兜底捞起跑掉 → 根治。
#   单在线核时不得发送空 IPI、等待远端 ACK 或扫描不存在的远端队列。
KERNEL_FEATURES += work_steal

# [现场赛/通用镜像] 交互启动模式：只用于本地 Docker 中挂载陌生 Linux 根盘。
# 与 AUTOTEST 严格互斥，防止宿主残留变量把 shell 入口带入官方判分内核。
ifneq ($(filter-out 0 1,$(INTERACTIVE)),)
$(error INTERACTIVE must be 0 or 1, got '$(INTERACTIVE)')
endif
ifeq ($(INTERACTIVE),1)
ifeq ($(AUTOTEST),y)
$(error INTERACTIVE=1 cannot be combined with AUTOTEST=y)
endif
KERNEL_FEATURES += interactive
endif

# [现场赛] 三种启动模式互斥：扫描、内嵌探针、交互 shell。
ifneq ($(filter-out 0 1,$(SCAN)),)
$(error SCAN must be 0 or 1, got '$(SCAN)')
endif
ifneq ($(filter-out 0 1,$(FIELD_PROBE)),)
$(error FIELD_PROBE must be 0 or 1, got '$(FIELD_PROBE)')
endif
FIELD_MODE_COUNT := $(words $(filter 1,$(SCAN) $(FIELD_PROBE) $(INTERACTIVE)))
ifneq ($(filter-out 0 1,$(FIELD_MODE_COUNT)),)
$(error SCAN=1, FIELD_PROBE=1 and INTERACTIVE=1 are mutually exclusive)
endif
ifneq ($(filter 1,$(SCAN) $(FIELD_PROBE)),)
ifeq ($(AUTOTEST),y)
$(error SCAN/FIELD_PROBE cannot be combined with AUTOTEST=y)
endif
endif

SCAN_DEPTH ?= 4
SCAN_SCRIPT_DEPTH ?= 6
SCAN_ENTRY_LIMIT ?= 4096
SCAN_SCRIPT_LIMIT ?= 256
SCAN_FILE_LIMIT ?= 32768

ifeq ($(SCAN),1)
KERNEL_FEATURES += scan
override export RYOS_SCAN_DEPTH := $(SCAN_DEPTH)
override export RYOS_SCAN_SCRIPT_DEPTH := $(SCAN_SCRIPT_DEPTH)
override export RYOS_SCAN_ENTRY_LIMIT := $(SCAN_ENTRY_LIMIT)
override export RYOS_SCAN_SCRIPT_LIMIT := $(SCAN_SCRIPT_LIMIT)
override export RYOS_SCAN_FILE_LIMIT := $(SCAN_FILE_LIMIT)
endif

ifeq ($(FIELD_PROBE),1)
ifeq ($(strip $(PROBE_FILE)),)
$(error FIELD_PROBE=1 requires PROBE_FILE=/host/path/probe.sh)
endif
PROBE_FILE_ABS := $(abspath $(PROBE_FILE))
ifeq ($(wildcard $(PROBE_FILE_ABS)),)
$(error probe file does not exist: $(PROBE_FILE_ABS))
endif
ifneq ($(shell test -f "$(PROBE_FILE_ABS)" && echo yes),yes)
$(error probe path is not a regular file: $(PROBE_FILE_ABS))
endif
KERNEL_FEATURES += field_probe
override export RYOS_PROBE_FILE := $(PROBE_FILE_ABS)
override export RYOS_PROBE_NAME := $(notdir $(PROBE_FILE_ABS))
ifneq ($(strip $(PROBE_ARG)),)
ifneq ($(shell printf '%s' '$(PROBE_ARG)' | LC_ALL=C grep -Eq '^[A-Za-z0-9][A-Za-z0-9._:-]*$$' && echo yes),yes)
$(error PROBE_ARG may contain only letters, digits, dot, underscore, colon and hyphen)
endif
override export RYOS_PROBE_ARG := $(PROBE_ARG)
endif
endif

ifneq ($(filter-out 0 1,$(FIELD_TRACE)),)
$(error FIELD_TRACE must be 0 or 1, got '$(FIELD_TRACE)')
endif
ifeq ($(FIELD_TRACE),1)
ifneq ($(FIELD_PROBE),1)
$(error FIELD_TRACE=1 requires FIELD_PROBE=1)
endif
KERNEL_FEATURES += field_trace
endif

# [6.3] lockdep：LOCKDEP=1 时开启运行期锁依赖图死锁检测（仅排障；默认关闭、零开销）
ifneq ($(LOCKDEP),)
KERNEL_FEATURES += lockdep
endif

# [6.1] oops：OOPS=1 时增强 panic 诊断横幅（默认关闭）
ifneq ($(OOPS),)
KERNEL_FEATURES += oops
endif

# [6.2] diag：DIAG=1 时开启 per-core 飞行记录仪（默认关闭、零开销）
ifneq ($(DIAG),)
KERNEL_FEATURES += diag
endif

# [观测] heartbeat：HEARTBEAT=1 时开启 timer-IRQ 心跳（各核进度直写 UART，判死/慢；默认关、零开销）
ifneq ($(HEARTBEAT),)
KERNEL_FEATURES += heartbeat
endif

# [性能剖面] PERFDIAG=1：只开低扰动聚合计数，不改变 LOG=ERROR，也不自动打开逐事件日志。
# 诊断输出由固定栈缓冲直写 UART；默认关闭，官方评分构建不会编译任何计数调用。
ifeq ($(PERFDIAG),1)
KERNEL_FEATURES += perfdiag
endif

# [题一专项取证] CAGENTDIAG=1：只跑 CAgent，并编译 180s 内核看门狗与定向探针。
# 与广域 perfdiag/diag 分离，避免把题二性能探针和大段日志带入官方取证。
ifeq ($(CAGENTDIAG),1)
KERNEL_FEATURES += cagentdiag
endif

# [单核生命周期专项取证] 在 SMP=1 的统一 SMP 内核中观察信号退出链。
# 仅显式 LIFECYCLEDIAG=1 时启用。
ifeq ($(LIFECYCLEDIAG),1)
KERNEL_FEATURES += lifecycle_diag
endif

# [观测] INFO：INFO=1 → 一键打开全部内置异步/同步 debug（心跳 + 飞行记录仪）并把日志级别设为 INFO。
# 否则（生产/评测）默认 LOG=WARN：内核默认日志级别本为 Info（每个 syscall 都打日志），会刷爆控制台并
# 把 lmbench lat_syscall（百万次循环系统调用）拖垮成超时；判分用的用户态输出(echo/测试程序 stdout)不受
# 日志级别影响，故 WARN 既清噪又不丢分。INFO=1 仍恢复全量 Info 以便排障。HAL 默认值不动,仅在此覆盖 env。
ifneq ($(PERF),)
# ★[性能基准] PERF=1：关日志(仅 ERROR)、不挂 heartbeat/diag。UART 输出是 TCG 下性能骤降的主因，
#   性能基准必须静默——syscall/net 的 info/warn 全关，心跳/飞行记录仪不编译，只留 error 兜底。
export LOG := ERROR
else ifeq ($(SCAN),1)
export LOG := ERROR
else ifeq ($(FIELD_PROBE),1)
ifeq ($(PROBE_VERBOSE),1)
export LOG := INFO
else
export LOG := ERROR
endif
else ifneq ($(INFO),)
# INFO 下 heartbeat 观测统一 SMP 框架；SMP=1 时只报告 CPU0。
KERNEL_FEATURES += heartbeat
KERNEL_FEATURES += diag
export LOG := INFO
else ifeq ($(AUTOTEST),y)
# ★[测试] AUTOTEST(make test / make all):静默到 ERROR —— 测试只看用户态 stdout,
#   内核 WARN/INFO 噪声全关(INFO=1 仍可恢复全量日志排障)。
export LOG := ERROR
else
export LOG := WARN
endif

# SELF_DIAG 的普通日志等级：
#   SELF_DIAG=1                        -> 只输出 SELF_DIAG，关闭普通 log
#   SELF_DIAG=1 SELF_DIAG_LEVEL=WARN   -> SELF_DIAG + WARN/ERROR
#   SELF_DIAG=1 SELF_DIAG_LEVEL=INFO   -> SELF_DIAG + INFO/WARN/ERROR
#   SELF_DIAG=1 INFO=1                 -> SELF_DIAG + 现有完整 INFO 诊断体系
# 显式 SELF_DIAG_LEVEL 优先于 INFO=1；正式 AUTOTEST 会在后面再次强制 ERROR。
ifneq ($(strip $(SELF_DIAG_LEVEL)),)
ifeq ($(SELF_DIAG),1)
ifeq ($(filter $(SELF_DIAG_LEVEL),ERROR WARN INFO DEBUG TRACE),)
$(error SELF_DIAG_LEVEL must be ERROR, WARN, INFO, DEBUG or TRACE, got '$(SELF_DIAG_LEVEL)')
endif
override export LOG := $(SELF_DIAG_LEVEL)
else
$(error SELF_DIAG_LEVEL requires SELF_DIAG=1)
endif
else ifeq ($(SELF_DIAG),1)
ifeq ($(strip $(INFO)),)
override export LOG := OFF
endif
endif

# [测试] VERIFYPERF：VERIFYPERF=1 → make verify 综合性能套件。
ifneq ($(VERIFYPERF),)
KERNEL_FEATURES += verifyperf
endif

# [排障] FRAMEDIAG=1 → 帧泄漏诊断(每 64 次 fork 打一帧账快照)。仅排障用，默认零开销。
ifneq ($(FRAMEDIAG),)
KERNEL_FEATURES += framediag
endif

# [S1+S2 lazy-TLB] ★[生产默认] 用户页表根惰性驻留。RV 缓存 satp；LA 缓存并校验
#   `(PGDL, ASID)` 与 per-CPU 世代。默认【开】——避免每个 poll 在用户根与内核根之间反复
#   写 CSR；同步 full shootdown、WFI 与页表回收会先强制 unpark。LAZYTLB=0 只用于
#   已验证优秀路径直接进入统一内核；SMP=1 时远端驻留集合为空，不能发送 IPI
#   或等待 ACK。需要消融时应使用专门实验分支，不再由生产构建参数关闭。
KERNEL_FEATURES += lazytlb

# 真实 VirtIO 网络是生产内核的基础能力，不再由宿主参数选择性开启。
# 单机回环流量仍由同一协议栈的 loopback 快路处理；发现 VirtIO 网卡时则同时
# 发布真实的 10.0.2.15/eth0 配置，保证 AI_ADDRCONFIG、Git、SSH、netperf 等
# 标准 Linux 程序看到的接口信息与实际数据面一致。
KERNEL_FEATURES += net_outbound
# [netcheck] NETCHECK=1 → 内核内出站 TCP bring-up 自检(隐含 net_outbound)。仅调试。
ifneq ($(NETCHECK),)
KERNEL_FEATURES += netcheck
endif

KERNEL_FEATURES += net

# ★[2026-07-27 提交纪律] AUTOTEST(判题的 make all 走的就是它)强制静默:
#   官方跑分绝不能带周期性 [MEM]/pie 输出与活性看门狗。
#   这些观测现在全部由正向 diag feature 门控，AUTOTEST 剔除 diag 即为静默构建。
ifeq ($(AUTOTEST),y)
# 判题构建无条件剔除所有诊断 feature；即使宿主环境残留 INFO/DIAG/PERFDIAG
# 变量，也不能把探针和日志带进官方镜像。命令行 LOG 同样不得覆盖静默级别。
KERNEL_FEATURES := $(filter-out diag heartbeat perfdiag memdiag framediag lockdep oops netcheck verifyperf cagentdiag lifecycle_diag interactive field_probe field_trace self_diag,$(KERNEL_FEATURES))
KERNEL_FEATURES += autotest
# 官方判题构建通常禁止诊断 feature；唯一例外是显式的题一专项取证。
# CAGENTDIAG=0（正式形态）时这里不会加入任何探针。
ifeq ($(CAGENTDIAG),1)
KERNEL_FEATURES += cagentdiag
endif
ifeq ($(LIFECYCLEDIAG),1)
KERNEL_FEATURES += lifecycle_diag
endif
# 本地 Phase2 性能取证也必须复用 AUTOTEST 的启动/磁盘流程。只有调用方
# 明确传入 PERFDIAG=1 时才重新加入低扰动计数器；默认值为空，官方
# `make all` 仍会在上面的 filter-out 中彻底剔除所有性能探针。
ifeq ($(PERFDIAG),1)
KERNEL_FEATURES += perfdiag
endif
override export LOG := ERROR
endif

# kernel target
ifeq ($(ARCH), riscv64)
KERNEL_TARGET := riscv64gc-unknown-none-elf
else ifeq ($(ARCH), loongarch64)
KERNEL_TARGET := loongarch64-unknown-none
endif
KERNEL_TARGET_ARG := --target $(KERNEL_TARGET)

# kernel build mode
# default using release to speed up
KERNEL_MODE := release
ifeq ($(KERNEL_MODE), debug)
	KERNEL_MODE_ARG := 
else
	KERNEL_MODE_ARG := --release
endif


# kernel entry
ifeq ($(ARCH), riscv64)
KERNEL_ENTRY_PA := 0x80200000
else ifeq ($(ARCH), loongarch64)
KERNEL_ENTRY_PA := 0x1c000000
endif

KERNEL_ELF := ./target/$(KERNEL_TARGET)/$(KERNEL_MODE)/os
KERNEL_BIN := $(KERNEL_ELF).bin
DISASM_TMP := $(KERNEL_ELF).asm

# kernel in binary
kernel-bin: kernel
	@$(OBJCOPY) $(KERNEL_ELF) --strip-all -O binary $(KERNEL_BIN)

# kernel in elf
kernel:
	$(call building, "Architecture: $(ARCH)")
	$(call building, "Platform: $(BOARD)")
	@cp os/src/linker-$(ARCH)-$(BOARD).ld os/src/linker.ld
	@rm -rf os/.cargo
	@rm -rf hal/.cargo
	@cp -r os/cargo os/.cargo
	@cp -r hal/cargo hal/.cargo
	$(call building, "Kernel features: $(KERNEL_FEATURES)")
ifeq ($(KERNEL_FEATURES), ) 
	@cd os && cargo build $(KERNEL_TARGET_ARG) $(KERNEL_MODE_ARG)
else
	@cd os && cargo build $(KERNEL_TARGET_ARG) $(KERNEL_MODE_ARG) --features "$(KERNEL_FEATURES)"
endif
	@rm os/src/linker.ld
	$(call success, "kernel $(KERNEL_ELF) finish building")

# Disassembly
DISASM ?= -x
disasm: kernel
	@$(OBJDUMP) $(DISASM) $(KERNEL_ELF) | less

disasm-vim: kernel
	@$(OBJDUMP) $(DISASM) $(KERNEL_ELF) > $(DISASM_TMP)
	@vim $(DISASM_TMP)
	@rm $(DISASM_TMP)

# code format
fmt:
	cd os ; cargo fmt;  cd ..

.PHONY: kernel disasm disasm-vim fmt kernel-bin
