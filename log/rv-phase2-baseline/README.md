# RISC-V64 Phase2 完整插件基线

本目录补充仓库证据包此前缺失的 RISC-V64 完整插件原件。运行时间为
2026-07-28，内核基线提交为 `0ccb8a1`，使用认证 Phase1 暖盘、16 GiB 内存、
8 vCPU、无第二磁盘，内核诊断关闭。

文件：

- `qemu.log`：完整 QEMU 输出和插件退出总账；
- `plugin-summary.txt`：从完整日志提取的主要指标；
- `plugin-symbols.txt`：该轮 kernel/ELF 的关键符号地址；
- `run.meta`：镜像、二进制哈希、QEMU 命令和完成状态；
- `common3-vs-latest-analysis.md`：后续相同插件对源码回归嫌疑的复核；
- `source-SHA256SUMS`：该轮 RV 插件源码身份。
- `PROVENANCE.md`：本地原件、仓库副本及行结束规范化的哈希对照。

该轮插件墙钟 `5749.33s` 包含插件回调成本，不代表 quiet 生产性能。其用途是建立
完整动态指令、异常、系统调用、缺页、时钟、TLB 和 vCPU 分布总账。

插件源码现由 [`tools/qemu-plugin`](../../tools/qemu-plugin/README.md) 维护。
