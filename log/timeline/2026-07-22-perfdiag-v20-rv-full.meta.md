# RV perfdiag v20 广撒网样本

- 测试源码：`/Users/chen/Desktop/工作空间/perfdiag-f878fab-20260722`
- 主仓库：未修改
- 镜像：官方 `sdcards-final/sdcard-rv-pub.img` 的独立新克隆
- 容器：`zhouzhouyi/os-contest:20260510`（linux/amd64）
- 启动：2026-07-22 21:23:11 +0800
- 人工停止后日志最终更新时间：2026-07-22 21:33:58 +0800
- 运行时长：约 10 分 47 秒
- 最终已输出正式构建进度：112/446
- 停止方式：达到约定的 100/446 广撒网基线后，主动停止容器；未设置运行超时
- QEMU：严格采用官方 RV 8 核、8 GiB、单官方系统盘参数，未添加第二盘或其他 QEMU 参数
- 内核日志级别：ERROR；仅开启低扰动 `perfdiag` 聚合计数，无逐事件日志
- 串口日志：`/Users/chen/Desktop/工作空间/测试日志/2026-07-22-perfdiag-v20-rv-full.log`
- 异常检查：未发现 kernel panic、shutdown failure、ext4 error、VirtIO IoError 或 QueueFull

## 宿主抽样

- 41/446：CPU 787.02%，内存 3.058 GiB，20 PIDs
- 52/446：CPU 768.97%，内存 3.208 GiB，20 PIDs
- 98/446：CPU 793.37%，内存 3.567 GiB，21 PIDs
- 105/446：CPU 670.75%，内存 3.691 GiB，21 PIDs

## 首轮核心发现

- 最重 4 秒窗口出现 12,546 个 TLB batch，其中 12,399 个为 RV 整 ASID 刷新；对应约 3.23M 页 mmap、3.22M 页 munmap、3.17M 页 mprotect。
- 大多数 batch 没有远端目标，说明本阶段主要固定税是本地逐 VMA `sfence.vma ASID`，不是持续 IPI 风暴；多线程共享 mm 的少数窗口仍会放大为远端 ACK 等待。
- 块队列始终无 QueueFull，设备完成持续前进；BlockCache 仅在后段触及软压力，首 100 项不是设备饱和。
- `sched_getaffinity` 在线程中高比例/全部失败；`rseq(293)` 多次落入未知 syscall；`getcpu` 暂未实际调用。
- ext4 目录快照、管道/futex、异步 Future 装箱、BlockCache 扫描均已得到首轮频率画像，可用于第二轮定向探针。
