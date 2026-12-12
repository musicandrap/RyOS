# RV 性能诊断第六轮（TLB 门铃合并 A/B）

- 源码副本：`/Users/chen/Desktop/工作空间/perfdiag-115f365.Og0IEH`
- 基线提交：`115f365`
- 启动时间：2026-07-22 14:10:12 +08:00
- 官方参数：RV 8 核、8 GiB、官方镜像的全新 APFS 写时复制副本；未增加 QEMU 超时。
- 唯一生产逻辑差异：同步 TLB mailbox 已有请求时只推进最大 generation，不重复触发硬件 IPI；接收核一次 flush/ACK 覆盖此前 generation。
- 正确性：CAgent 10/10；`BUILDSTORM_TOOLCHAIN ok`；`BUILDSTORM_MINIBUILD ok`；进入 `pre-build tg-xtask (untimed)`；无 panic。
- 诊断结果：重复 TLB 门铃确有合并（CAgent 高峰窗 122 次，后续窗通常 0--2 次），但 minibuild 高峰仍有约 109--388 万次 TLB ACK 等待自旋及约 4--6 万次 mutex spin chunk；门铃重复不是主瓶颈。
- 墙钟说明：达到预定停点后日志跟随仍继续了一小段，未在停点精确记录宿主时间，因此不虚构单次 A/B 耗时；本轮只据正确性与探针计数判断。
- 完整输出：`2026-07-22-perfdiag-v6-rv-run.log`
- 收尾：Docker/QEMU、运行镜像副本和全部构建缓存均已清理。
