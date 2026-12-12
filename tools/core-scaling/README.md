# RyOS Phase2 核数伸缩基线

本目录用于可复现地采集 RISC-V64 与 LoongArch64 在 1、2、4、8 vCPU 下的
BuildStorm Phase2 裸运行基线。默认口径固定为：

- 8 GiB guest 内存；
- Docker 内的 QEMU；
- 官方公开压缩 IMG 的全新可写克隆；
- `AUTOTEST=y` 静默生产内核，不编译探针，不加载 QEMU 插件；
- RV 8→LA 8→RV 4→LA 4→RV 2→LA 2→RV 1→LA 1 顺序运行；
- 完整串口日志，并每 5 秒采集一次容器当前 CPU 和内存工作集。

内存时序使用 `docker stats` 的当前 cgroup 内存用量，每个样本都是采样时刻的
实际动态值，不是历史高水位。`memory-series.tsv` 保留所有原始样本；峰值只是
汇总列，不代替时序。

## 环境

脚本不包含个人绝对路径。运行前显式指定两个官方 IMG 和本次日志目录：

```bash
export RYOS_RV_IMAGE=/path/to/sdcard-rv-pub.img.gz
export RYOS_LA_IMAGE=/path/to/sdcard-la-pub.img.gz
export RYOS_LOG_DIR=/path/to/log/core-scaling-$(date +%Y%m%d-%H%M%S)
```

`RYOS_LOG_DIR` 应位于源码仓库之外。首次 `validate` 会锁定源码 HEAD、工作树差异、
本工具自身哈希、官方 IMG 内容哈希和 Docker 镜像 ID；后续阶段发现任一身份变化都会
拒绝继续，避免把不同候选或不同测量器混入同一组数据。

支持 `.img`、`.gz`、`.xz` 和 `.zst`/`.zstd`。可选环境变量：

```bash
export RYOS_DOCKER_IMAGE=zhouzhouyi/os-contest:20260510
export RYOS_CASES='rv:8 la:8 rv:4 la:4 rv:2 la:2 rv:1 la:1'
```

`RYOS_CASES` 只用于单独重测已标记为 `INVALID` 的样本；正式基线保持默认顺序。

## 流程

```bash
# 静态审查、资产哈希、Docker/QEMU 能力和磁盘容量检查
tools/core-scaling/core-scaling.sh validate

# 每次彻底 clean，顺序构建六个静默内核
tools/core-scaling/core-scaling.sh build

# 使用全新克隆短跑 RV/LA，确认可进入 BUILDSTORM_BEGIN
tools/core-scaling/core-scaling.sh preflight

# 顺序运行完整 Phase2，不设额外超时
tools/core-scaling/core-scaling.sh run

# 生成 summary.md/tsv、analysis.json 和完整内存时序
tools/core-scaling/core-scaling.sh analyze

# 从 summary.tsv 生成统一黑白风格的时间、加速比与实际内存 SVG
python3 tools/core-scaling/render-results.py \
  "$RYOS_LOG_DIR/summary.tsv" "$RYOS_LOG_DIR/core-scaling.svg"
```

构建器清除可能从宿主环境泄漏的诊断与 feature 变量，并校验构建日志：每个在线核数都必须
使用 `smp work_steal lazytlb net_outbound net autotest` 生产组合，且不得混入任何诊断 feature。
当前内核以统一 SMP 实现覆盖 `SMP=1` 的无远端 CPU 退化路径；旧基线仓库仍按其自身真 UP
构建规则采样，两者的差异会作为实现差异记录，不能把 current 的单核结果误称为真 UP。

`preflight` 只在看到严格的 `BUILDSTORM_BEGIN mode=multi` 后停止自己的临时
QEMU，不会修改只读 master。`run` 不会覆盖已有样本。

## 有效性

以下任意一项会把运行标记为 `INVALID`：

- 相邻资源样本间隔超过 30 秒（宿主睡眠、Docker 暂停或监控断裂）；
- Phase2 开始或结束边界重复；
- 既没有唯一的 `BUILDSTORM_COMPILE ... ok=true`，也没有唯一的
  `BUILDSTORM_RESULT ... status=OK ... run=OK`；
- kernel panic、死锁诊断或容器异常退出。

无效数据不进入加速比计算。如需重测，使用新的 `RYOS_LOG_DIR`，保留旧日志作为
失效原因记录。
