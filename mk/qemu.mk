########################################################
# QEMU
########################################################

ifeq ($(ARCH), riscv64)
QEMU := qemu-system-riscv64
else ifeq ($(ARCH), loongarch64)
QEMU := qemu-system-loongarch64
endif

# 多核核数由命令行 SMP=N 直接指定(见下方 -smp $(SMP));N 不得超过
# board 的 MAX_PROCESSORS(当前为 16；现场默认 RV/LA 均为 8)。
# SMP=1..16 均编译统一 smp feature；SMP=1 只改变在线 CPU 数，不裁掉多核代码。
# 单核正确性依靠 IPI、远端队列和 TLB shootdown 的空集合退化，而不是 cfg 掩盖。
# 内存由命令行 MEM=xxx 指定。现场赛默认让两架构使用同一资源边界，
# 便于直接比较和复现；需要专项配置时仍可在命令行覆盖。
ifeq ($(ARCH), riscv64)
MEM ?= 16G
else ifeq ($(ARCH), loongarch64)
MEM ?= 16G
else
MEM ?= 1G
endif
QEMU_ARGS :=
QEMU_ARGS += -machine virt
QEMU_ARGS += -nographic
QEMU_ARGS += -rtc base=utc
QEMU_ARGS += -no-reboot

ifeq ($(ARCH), riscv64)
QEMU_ARGS += -m $(MEM) -bios default
else ifeq ($(ARCH), loongarch64)
QEMU_ARGS += -m $(MEM)
endif


ifeq ($(ARCH), riscv64)
QEMU_RUN_ARGS := -kernel $(KERNEL_BIN)
else ifeq ($(ARCH), loongarch64)
QEMU_RUN_ARGS := -kernel $(KERNEL_ELF)
endif

ifneq ($(SMP),)
QEMU_ARGS += -smp $(SMP)
endif

# 现场赛运行统一使用一块根盘，不附加任何第二磁盘。
ifeq ($(ARCH), riscv64)
ROOTFS_IMG ?= /path/to/rv-rootfs.img
else ifeq ($(ARCH), loongarch64)
ROOTFS_IMG ?= /path/to/la-rootfs.img
endif

ifeq ($(ARCH), riscv64)
QEMU_ARGS += -drive file="$(ROOTFS_IMG)",if=none,format=raw,id=x0
QEMU_ARGS += -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0
else ifeq ($(ARCH), loongarch64)
QEMU_ARGS += -drive file="$(ROOTFS_IMG)",if=none,format=raw,id=x0
QEMU_ARGS += -device virtio-blk-pci,drive=x0
endif

$(info "enable qemu net device")
ifeq ($(ARCH), riscv64)
QEMU_ARGS += -device virtio-net-device,netdev=net0\
             -netdev user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=udp::5555-:5555
else ifeq ($(ARCH), loongarch64)
QEMU_ARGS += -device virtio-net-pci,netdev=net0\
             -netdev user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=udp::5555-:5555
endif

# [net_outbound] PCAP=1 -> dump all net0 frames to a pcap for offline inspection.
#   Gated on PCAP, which `make all` never sets, so the all/test paths are unaffected.
ifneq ($(PCAP),)
PCAP_FILE ?= net-$(ARCH).pcap
QEMU_ARGS += -object filter-dump,id=f0,netdev=net0,file=$(PCAP_FILE)
endif

# device tree
DT := $(ARCH)-$(BOARD)
DTB := $(DT).dtb
DTB_DST := hal/src/board/$(ARCH)-$(BOARD).dtb
dumpdtb:
	$(call building, "start to dumpdtb")
	$(QEMU) $(QEMU_ARGS) -machine dumpdtb=$(DTB)
	$(call building, "moving $(DTB) to $(DTB_DST)")
	mv $(DTB) $(DTB_DST)
	$(call success, "dumpdtb finish")
		

# debug configs
ifeq ($(ARCH), riscv64)
GDB ?= riscv64-unknown-elf-gdb
GDB_ARCH := riscv:rv64
else ifeq ($(ARCH), loongarch64)
GDB ?= loongarch64-linux-gnu-gdb
GDB_ARCH := Loongarch64
endif

# debug: using tmux
debug: build
	@tmux new-session -d \
		"$(QEMU) $(QEMU_ARGS) $(QEMU_RUN_ARGS) -s -S" && \
		tmux split-window -h "$(GDB) -ex 'file $(KERNEL_ELF)' -ex 'set arch $(GDB_ARCH)' -ex 'target remote localhost:1234'" && \
		tmux -2 attach-session -d

# debug: using gdb server
gdbserver: build
	$(QEMU) $(QEMU_ARGS) -s -S

# debug: using gdb cilent
gdbclient:
	$(GDB) -ex 'file $(KERNEL_ELF)' -ex 'set arch $(GDB_ARCH)' -ex 'target remote localhost:1234'

.PHONY: qemu-version-check dumpdtb debug gdbserver gdbclient
