# global makefile for RyOS
PHONY_TARGET := 
.DEFAULT_GOAL := all

# 专项诊断只允许显式启用，绝不是 make all 的默认值。
RV_CAGENTDIAG ?= 0
LA_CAGENTDIAG ?= 0

# 现场赛控制面：可直接修改这些默认值，也可在命令行临时覆盖。
RV_IMG ?=/workspace/sdcard-la-pub.img
LA_IMG ?= /workspace/sdcard-la-pub.img
PROBE ?= /path/on/host/probe.sh
RV_SMP ?= 8
LA_SMP ?= 12
RV_MEM ?= 8G
LA_MEM ?= 8G

# 全局 SMP=/MEM= 可临时覆盖架构默认值，例如 `make scan-rv SMP=4 MEM=8G`。
ACTIVE_RV_SMP = $(if $(strip $(SMP)),$(SMP),$(RV_SMP))
ACTIVE_LA_SMP = $(if $(strip $(SMP)),$(SMP),$(LA_SMP))
ACTIVE_RV_MEM = $(if $(strip $(MEM)),$(MEM),$(RV_MEM))
ACTIVE_LA_MEM = $(if $(strip $(MEM)),$(MEM),$(LA_MEM))

SCAN_DEPTH ?= 4
SCAN_SCRIPT_DEPTH ?= 6
SCAN_ENTRY_LIMIT ?= 4096
SCAN_SCRIPT_LIMIT ?= 256
SCAN_FILE_LIMIT ?= 32768

PHONY_TARGET += all
# 默认构建双架构 AUTOTEST 内核；测试流程来自编译期内嵌的 scripts/autotest.sh。
all:
	$(MAKE) kernel-rv-test SMP=$(RV_SMP) CAGENTDIAG=$(RV_CAGENTDIAG)
	$(MAKE) kernel-la-test SMP=$(LA_SMP) CAGENTDIAG=$(LA_CAGENTDIAG)

PHONY_TARGET += help
help:
	@echo "RyOS 现场赛入口:"
	@echo "  make all  # 构建双架构 AUTOTEST 内核（流程见 scripts/autotest.sh）"
	@echo "  make kernel-rv-test SMP=8  # 构建 RV AUTOTEST 内核"
	@echo "  make kernel-la-test SMP=8  # 构建 LA AUTOTEST 内核"
	@echo "  make test-rv [RV_IMG=/host/rv.img] [SMP=8] [MEM=16G]  # 构建同款 AUTOTEST 内核并运行"
	@echo "  make test-la [LA_IMG=/host/la.img] [SMP=8] [MEM=16G]  # 构建同款 AUTOTEST 内核并运行"
	@echo "  make scan-rv RV_IMG=/host/rv.img [SMP=8] [MEM=16G] [SCAN_DEPTH=4] [SCAN_SCRIPT_DEPTH=6]"
	@echo "  make scan-la LA_IMG=/host/la.img [SMP=8] [MEM=16G] [SCAN_DEPTH=4] [SCAN_SCRIPT_DEPTH=6]"
	@echo "  make run-rv  RV_IMG=/host/rv.img [SMP=8] [MEM=16G]"
	@echo "  make run-la  LA_IMG=/host/la.img [SMP=8] [MEM=16G]"
	@echo "  SELF_DIAG=1 [SELF_DIAG_LEVEL=ERROR|WARN|INFO|DEBUG|TRACE]  # 默认仅输出专项探针"
	@echo "  MAC_LOG=0  # 本地运行默认保存输出；仅用此参数关闭"
	@echo "扫描上限: SCAN_ENTRY_LIMIT, SCAN_SCRIPT_LIMIT, SCAN_FILE_LIMIT"

PHONY_TARGET += setup
setup:
	chmod +x scripts/archive1.sh
	./scripts/archive1.sh extract
	rm -rf .cargo
	cp -r cargo .cargo
	

PHONY_TARGET += kernel-rv
kernel-rv: setup
	make -f Makefile.sub kernel-bin ARCH=riscv64 SMP=$(ACTIVE_RV_SMP)
	cp ./target/riscv64gc-unknown-none-elf/release/os.bin ./kernel-rv

PHONY_TARGET += kernel-la
kernel-la: setup
	make -f Makefile.sub kernel ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP)
	cp ./target/loongarch64-unknown-none/release/os ./kernel-la

PHONY_TARGET += kernel-rv-test
kernel-rv-test: setup
	make -f Makefile.sub kernel-bin ARCH=riscv64 AUTOTEST=y SMP=$(SMP) LAZYTLB=$(LAZYTLB) PERFDIAG=$(PERFDIAG) HEARTBEAT=$(HEARTBEAT) CAGENTDIAG=$(CAGENTDIAG)
	cp ./target/riscv64gc-unknown-none-elf/release/os.bin ./kernel-rv

PHONY_TARGET += kernel-la-test
kernel-la-test: setup
	make -f Makefile.sub kernel ARCH=loongarch64 AUTOTEST=y SMP=$(SMP) LAZYTLB=$(LAZYTLB) PERFDIAG=$(PERFDIAG) HEARTBEAT=$(HEARTBEAT) CAGENTDIAG=$(CAGENTDIAG)
	cp ./target/loongarch64-unknown-none/release/os ./kernel-la


# 现场赛单盘交互启动：不附加第二块盘，不自动运行测试。
PHONY_TARGET += run-rv
run-rv:
	@test -f "$(RV_IMG)" || { echo "set RV_IMG to an existing RISC-V rootfs image: $(RV_IMG)" >&2; exit 1; }
	$(MAKE) setup
	$(MAKE) -f Makefile.sub kernel-bin ARCH=riscv64 SMP=$(ACTIVE_RV_SMP) INTERACTIVE=1
	cp ./target/riscv64gc-unknown-none-elf/release/os.bin ./kernel-rv
	$(MAKE) -f Makefile.sub run ARCH=riscv64 SMP=$(ACTIVE_RV_SMP) MEM=$(ACTIVE_RV_MEM) ROOTFS_IMG="$(RV_IMG)"

PHONY_TARGET += run-la
run-la:
	@test -f "$(LA_IMG)" || { echo "set LA_IMG to an existing LoongArch rootfs image: $(LA_IMG)" >&2; exit 1; }
	$(MAKE) setup
	$(MAKE) -f Makefile.sub kernel ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP) INTERACTIVE=1
	cp ./target/loongarch64-unknown-none/release/os ./kernel-la
	$(MAKE) -f Makefile.sub run ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP) MEM=$(ACTIVE_LA_MEM) ROOTFS_IMG="$(LA_IMG)"

# AUTOTEST 本地运行入口：与 make all 使用完全相同的内核构建目标，只额外启动 QEMU。
PHONY_TARGET += test-rv
test-rv:
	@test -f "$(RV_IMG)" || { echo "set RV_IMG to an existing RISC-V rootfs image: $(RV_IMG)" >&2; exit 1; }
	$(MAKE) kernel-rv-test SMP=$(ACTIVE_RV_SMP) CAGENTDIAG=$(RV_CAGENTDIAG)
	$(MAKE) -f Makefile.sub run ARCH=riscv64 SMP=$(ACTIVE_RV_SMP) MEM=$(ACTIVE_RV_MEM) ROOTFS_IMG="$(RV_IMG)"

PHONY_TARGET += test-la
test-la:
	@test -f "$(LA_IMG)" || { echo "set LA_IMG to an existing LoongArch rootfs image: $(LA_IMG)" >&2; exit 1; }
	$(MAKE) kernel-la-test SMP=$(ACTIVE_LA_SMP) CAGENTDIAG=$(LA_CAGENTDIAG)
	$(MAKE) -f Makefile.sub run ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP) MEM=$(ACTIVE_LA_MEM) ROOTFS_IMG="$(LA_IMG)"

# 将宿主机 Shell 脚本编译进诊断内核；客户机通过现有 shell 的 `-c` 执行，根盘无需注入文件。
PHONY_TARGET += probe-rv
probe-rv: setup
	@test -f "$(RV_IMG)" || { echo "set RV_IMG to an existing RISC-V rootfs image: $(RV_IMG)" >&2; exit 1; }
	@test -f "$(PROBE)" || { echo "set PROBE to an existing host shell script: $(PROBE)" >&2; exit 1; }
	@test -d vendor && test -f .cargo/config.toml || { echo "offline vendor setup is incomplete" >&2; exit 1; }
	@grep -q 'replace-with = "vendored-sources"' .cargo/config.toml || { echo "Cargo is not pinned to vendored sources" >&2; exit 1; }
	$(MAKE) -f Makefile.sub kernel-bin ARCH=riscv64 SMP=$(ACTIVE_RV_SMP) FIELD_PROBE=1 PROBE_FILE="$(abspath $(PROBE))"
	cp ./target/riscv64gc-unknown-none-elf/release/os.bin ./kernel-rv
	$(MAKE) -f Makefile.sub run ARCH=riscv64 SMP=$(ACTIVE_RV_SMP) MEM=$(ACTIVE_RV_MEM) ROOTFS_IMG="$(RV_IMG)"

PHONY_TARGET += probe-la
probe-la: setup
	@test -f "$(LA_IMG)" || { echo "set LA_IMG to an existing LoongArch rootfs image: $(LA_IMG)" >&2; exit 1; }
	@test -f "$(PROBE)" || { echo "set PROBE to an existing host shell script: $(PROBE)" >&2; exit 1; }
	@test -d vendor && test -f .cargo/config.toml || { echo "offline vendor setup is incomplete" >&2; exit 1; }
	@grep -q 'replace-with = "vendored-sources"' .cargo/config.toml || { echo "Cargo is not pinned to vendored sources" >&2; exit 1; }
	$(MAKE) -f Makefile.sub kernel ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP) FIELD_PROBE=1 PROBE_FILE="$(abspath $(PROBE))"
	cp ./target/loongarch64-unknown-none/release/os ./kernel-la
	$(MAKE) -f Makefile.sub run ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP) MEM=$(ACTIVE_LA_MEM) ROOTFS_IMG="$(LA_IMG)"

# 有界扫描：展示目录树，并打印 SCAN_SCRIPT_DEPTH 内所有 .sh 脚本的受限内容。
PHONY_TARGET += scan-rv
scan-rv:
	@test -f "$(RV_IMG)" || { echo "set RV_IMG to an existing RISC-V rootfs image: $(RV_IMG)" >&2; exit 1; }
	$(MAKE) setup
	$(MAKE) -f Makefile.sub kernel-bin ARCH=riscv64 SMP=$(ACTIVE_RV_SMP) SCAN=1 \
		SCAN_DEPTH=$(SCAN_DEPTH) SCAN_SCRIPT_DEPTH=$(SCAN_SCRIPT_DEPTH) \
		SCAN_ENTRY_LIMIT=$(SCAN_ENTRY_LIMIT) SCAN_SCRIPT_LIMIT=$(SCAN_SCRIPT_LIMIT) SCAN_FILE_LIMIT=$(SCAN_FILE_LIMIT)
	cp ./target/riscv64gc-unknown-none-elf/release/os.bin ./kernel-rv
	$(MAKE) -f Makefile.sub run ARCH=riscv64 SMP=$(ACTIVE_RV_SMP) MEM=$(ACTIVE_RV_MEM) ROOTFS_IMG="$(RV_IMG)"

PHONY_TARGET += scan-la
scan-la:
	@test -f "$(LA_IMG)" || { echo "set LA_IMG to an existing LoongArch rootfs image: $(LA_IMG)" >&2; exit 1; }
	$(MAKE) setup
	$(MAKE) -f Makefile.sub kernel ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP) SCAN=1 \
		SCAN_DEPTH=$(SCAN_DEPTH) SCAN_SCRIPT_DEPTH=$(SCAN_SCRIPT_DEPTH) \
		SCAN_ENTRY_LIMIT=$(SCAN_ENTRY_LIMIT) SCAN_SCRIPT_LIMIT=$(SCAN_SCRIPT_LIMIT) SCAN_FILE_LIMIT=$(SCAN_FILE_LIMIT)
	cp ./target/loongarch64-unknown-none/release/os ./kernel-la
	$(MAKE) -f Makefile.sub run ARCH=loongarch64 SMP=$(ACTIVE_LA_SMP) MEM=$(ACTIVE_LA_MEM) ROOTFS_IMG="$(LA_IMG)"

# replace the GDB to yours
PHONY_TARGET += debug-rv
debug-rv: kernel-rv
	make -f Makefile.sub debug ARCH=riscv64 GDB=gdb-multiarch

PHONY_TARGET += debug-la
debug-la: kernel-la
	make -f Makefile.sub debug ARCH=loongarch64 GDB=loongarch64-linux-gnu-gdb

PHONY_TARGET += zImage-rv
zImage-rv: kernel-rv
#	gzip -f kernel-rv
#	mkimage -A riscv -O linux -C gzip -T kernel -a 0x80200000 -e 0x80200000 -n RyOS -d kernel-rv.gz zImage
	mkimage -A riscv -O linux -C none -T kernel -a 0x80200000 -e 0x80200000 -n RyOS -d kernel-rv zImage


PHONY_TARGET += clean
clean:
	$(MAKE) -f Makefile.sub clean ARCH=loongarch64
	$(MAKE) -f Makefile.sub clean ARCH=riscv64
	# 删除本项目构建、启动和测试流程生成的文件，恢复到干净克隆的目录结构。
	# 官方/用户提供的根文件系统镜像不属于构建产物，绝不在这里删除。
	rm -rf target os/target user/target hal/target
	rm -rf .cargo os/.cargo user/.cargo hal/.cargo vendor testcase 运行记录
	rm -f kernel-rv kernel-la kernel-rv.gz kernel-la.gz zImage zImage-rv
	rm -f os/src/linker.ld

.PHONY: $(PHONY_TARGET)
