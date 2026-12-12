# RV 性能诊断第四轮（有效基线）

- 源码副本：`/Users/chen/Desktop/工作空间/perfdiag-115f365.Og0IEH`
- 基线提交：`115f365`
- 开始时间：2026-07-22 13:50:55 +08:00
- 结束时间：2026-07-22 13:54:28 +08:00
- 宿主耗时：3 分 32 秒（人工停止点为进入 `pre-build tg-xtask (untimed)` 后）。
- QEMU：严格使用准则中的 RV 官方参数，8 核、8 GiB、不带第二块盘；镜像为官方源的全新 APFS 写时复制副本。
- 构建：全清理冷构建成功，1 分 31 秒。
- 正确性：CAgent 10/10 全通过；`BUILDSTORM_TOOLCHAIN ok`；`BUILDSTORM_MINIBUILD ok`；进入 untimed pre-build；无 panic。
- 网络效果：NetIrqTask 同任务旧定时器/Waker 去重后，网络阶段每两秒 net loop 约 102–264、runqueue enq 约 3–4 千；旧实现约 31–160 万和 31–161 万。同一后台任务去重成立，普通 socket 等待语义保留。
- 后续热点：I/O 装载阶段块请求 WFI 重试较多；minibuild 并发段 TLB ACK 等待最高约 330–396 万次/采样窗，mutex spin chunk 约 4.8–8.6 万次/窗。
- 结束原因：基线目标全部取得后人工停止，准备 250 Hz 定时器频率 A/B；不是超时、卡死或 panic。
- 完整输出：`2026-07-22-perfdiag-v4c-rv-run.log`
