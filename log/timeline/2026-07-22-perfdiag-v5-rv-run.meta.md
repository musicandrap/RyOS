# RV 性能诊断第五轮（250 Hz A/B）

- 源码副本：`/Users/chen/Desktop/工作空间/perfdiag-115f365.Og0IEH`
- 基线提交：`115f365`
- 开始时间：2026-07-22 14:00:16 +08:00
- 结束时间：2026-07-22 14:01:32 +08:00
- 宿主耗时：1 分 16 秒（与 v4c 相同，进入 `pre-build tg-xtask (untimed)` 后人工停止）。
- 唯一生产参数差异：SMP timer tick 从 1000 Hz 降到 250 Hz，时间片从 2 ms 对齐为 4 ms；网络修复与其余代码不变。
- QEMU/镜像：与 v4c 相同的官方 RV 参数；全新 APFS 写时复制官方镜像副本。
- 正确性：CAgent 10/10；`BUILDSTORM_TOOLCHAIN ok`；`BUILDSTORM_MINIBUILD ok`；进入 untimed pre-build；无 panic。
- 性能：同停止点宿主耗时 v4c 212 秒 → v5 76 秒，缩短 136 秒（约 64%）；CAgent 单项由约 7.4–9.5 秒降到约 3.2–4.4 秒。
- 固定税变化：每两秒 preempt request 约 15000 → 4000，kernel poll 约 2200 → 1070，console tick task 约 1050 → 500；保持按 tick 对应真实微秒扣减时间片。
- 剩余热点：minibuild 并发阶段仍出现 TLB ACK 等待约 297–586 万次/窗及 mutex spin chunk 约 4.3–9.5 万次/窗。
- 完整输出：`2026-07-22-perfdiag-v5-rv-run.log`
