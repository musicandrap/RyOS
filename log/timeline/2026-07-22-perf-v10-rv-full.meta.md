# RV performance baseline v10

- Kernel source: `/Users/chen/Desktop/工作空间/perfdiag-115f365.Og0IEH`
- Production build completed: 2026-07-22 16:34:29 +0800
- QEMU log created / run started: 2026-07-22 16:36:29 +0800
- Stop requested at observation: 2026-07-22 17:06:10 +0800
- QEMU termination recorded: 2026-07-22 17:06:59 +0800
- Final emitted build progress before termination: 102/446
- Agreed baseline threshold: stop at 100/446 (the guest advanced to 102 while host status and stop were being collected)
- Final host container sample before stop: CPU 851.24%, memory 3.647 GiB, 14 processes
- CAgent result: 10/10 passed
- BuildStorm prechecks: toolchain passed; minibuild passed
- Panic / kernel fault: none observed
- Runtime timeout: none; termination was deliberate after the agreed baseline threshold
- QEMU: Docker `zhouzhouyi/os-contest:20260510`, official RV command topology, 8 GiB, 8 vCPUs, one fresh official system-disk clone, no diagnostic features
- Serial log: `/Users/chen/Desktop/工作空间/测试日志/2026-07-22-perf-v10-rv-full.log`

This baseline contains the previous integrated optimization batch. The scheduler/MM/TLB/ext4/VFS optimizations implemented concurrently during this run were not present in the frozen kernel binary and therefore are intentionally not represented by these numbers.
