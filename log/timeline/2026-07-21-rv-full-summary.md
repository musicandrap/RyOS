# RV64 全量测试运行摘要

- 状态：已于 2026-07-22 08:30:18 +0800 按用户指令人工终止（容器退出码 137）
- 整体测试开始：2026-07-21 20:41:22 +0800
- QEMU 启动：2026-07-21 20:43:04 +0800
- 架构与资源：RISC-V 64，8 核，8 GiB
- QEMU：Docker 内运行，参数与官方命令一致
- 内核构建特征：`smp work_steal net autotest`
- 内核 SHA-256：`02e9b8642a4b7f65de18e7c8c0d0cb193137fd79415fa9a3d6f55d421013572b`
- 诊断日志：未启用；保留完整串口、测试程序和 Cargo 输出

## 已完成项目

- 清理所有旧 target、kernel 和测试镜像后重新构建内核：成功
- CAgent：10/10 全部通过并正常结束
- BuildStorm 工具链检查：通过
- BuildStorm Minibuild：通过

## 最终 BuildStorm 状态

- 非计时 `tg-xtask` 预构建：`446/446`，耗时 `484m 42s`
- 正式计时阶段的 `cargo xtask` 重编译：完成，耗时 `90m 08s`
- 随后进入真正的 ArceOS `arceos-helloworld` 构建
- 人工终止时最后输出：`Compiling ax-posix-api v0.5.29`
- `BUILDSTORM_END` 未出现，ArceOS 构建未完成
- 未发现 `MADV_DONTNEED does not work`
- 未发现 panic、DEADLOCK 或 ERROR

## 日志文件

- `2026-07-21-rv-full-build.log`：本轮干净构建的完整输出
- `2026-07-21-rv-full-running-snapshot.log`：截至快照时的完整串口输出
- `2026-07-21-rv-full-timing.log`：完整开始、结束与终止原因
- `2026-07-21-rv-full-official.log`：终止前的完整串口输出（661 行）
