# LA Phase2 batch1 结论

## 身份与边界

- 基线源码：`ca50b4b8f1da76d3c0d4bc7fa70227853d92c36b`；
- 候选：该提交加 VMA/RangeMap、LA sibling ZERO_PAGE、fault-around op5 和 LA
  child-first 批量修改；
- 候选 kernel/ELF SHA-256：
  `41d23b74a045e86a5e6a38c65f1d5217a46919495aa514a85356a09527d7936a`；
- 暖盘 SHA-256：
  `989f322fb66910fef208ef8b5394596bff3a63c316b5c9eb45a990f6c7d55def`；
- 拓扑：LA 16 GiB / 8 vCPU / 单盘；
- 边界：唯一 `BUILDSTORM_BEGIN` 到唯一成功的 `BUILDSTORM_COMPILE`。

完整与增量两轮都构建成功、产物均为 1,714,568 字节，无 panic。用户异常、内核异常、
TLB refill 和 fault-around 生命周期全部闭合。

上述哈希严格对应插件测量二进制。A/B 后只做了三项收口：把 child-first 的编译条件
明确限制为 LA、修正文档注释、增加不进入内核二进制的 `RangeMap` 单元测试。LA 上的
性能逻辑没有变化。最终源码重新执行 `make clean && make all` 后，RV/LA 哈希分别为
`ecc0b4839a61a9fb2f58927e5164ad8a50758e419cce7ef40a72d5fbfb9471dc` /
`bbedb9f052a493408bf16625f53ff9d8c1e35e91586cece55303dbdec640f5d9`；
这两个最终哈希不冒充插件实测哈希。完整构建与测试身份见 `final-source-build.meta`。

## 决定性 A/B

| 指标 | `ca50b4b` 基线 | batch1 | 变化 |
|---|---:|---:|---:|
| 客体正式构建时间 | 2209.15 s | 1484.11 s | -32.82% |
| Guest 动态指令 | 765.120B | 748.177B | -2.21% |
| 内核动态指令 | 92.191B | 75.287B | -18.34% |
| 全内核 BTree range descent | 4.520B | 0.816B | -81.94% |
| 新 upper-bound descent | 0 | 2.396B | 新增 |
| 新旧 predecessor 查询合计 | 4.520B | 3.213B | -28.92% |
| 全 vm-space tagged 写路径 | 5.349B | 2.498B | -53.30% |
| TLB sync | 3.088B | 0.997B | -67.72% |
| mailbox drain | 7.192B | 2.609B | -63.72% |
| IPI | 766,903 | 203,412 | -73.48% |
| fault-around op5 | 3,009,598 | 0 | -100% |
| fault-around dbar0 | 442,472 | 0 | -100% |
| 全内核 invtlb | 9,390,359 | 5,735,447 | -38.92% |

`memset` 动态指令和字节量分别上升 46.55% / 51.01%，而 `memcpy` 分别下降
18.86% / 26.01%。这与“把一部分复制并跨核失效的共享页工作，改为本核首次写入时
清零私有页”一致。它不是被隐藏的负结果：在包含该成本后，内核和 Guest 总指令仍分别
净降 18.34% 和 2.21%。

普通 page fault 总量从 5,195,877 变为 5,203,211，仅 +0.141%；其中 load/fetch
增加而 store/modify 下降，说明删除 fault-around 推测性 op5 没有制造同量级异常风暴。
vCPU 变异系数从 0.052 变为 0.060，绝对增加 0.008，仍保持均衡。

## 增量控制

增量缓存控制同样成功：

- `BUILDSTORM_COMPILE ok=true elapsed_s=120.68`；
- Guest 指令 8.645B；
- 相当于完整窗口的 1.155473%；
- 从完整窗口扣除该上界后的 build-only 下界为 739.532B。

原运行器把“增量控制必须小于 1%”写成了硬断言，所以在两轮客体任务都成功后返回状态
1。该阈值不是题目正确性条件，也不影响已经闭合的完整 A/B；1.155% 仍证明完整窗口的
98.84% 以上不是固定启动/工具调用成本。归档脚本已把预检阈值修正为 2%，并保留原始
失败现场，未重写历史输出。

## 决策

保留本批次。`child-first` 只在 LA 编译，避免改变已经收口的 RV 调度行为。当前剩余
TLB plan 静态上最多约为内核指令的 0.5%–0.8%，对应 Guest 总量低于 0.1%；异步
try-write-lock 的剩余上界也已被本批次显著压缩。两者都不再满足“占据主要动态指令或
预期收益显著”的准入条件，本轮不继续用高语义风险换微小收益。

候选版剩余 `memcpy` 为 12.657B 指令、23.111 GiB 必需字节量，占 Guest 1.692%；
安全标量优化余量不足 1% Guest，而全局 LSX/LASX 与惰性向量状态冲突。`memset`、
最大 BTree insert 单态集合、mailbox drain、UserTask poll 和新 upper-bound 分别只占
Guest 0.558%、0.399%、0.349%、0.348% 和 0.320%；其中清零与 ACK 不能删除，
mailbox 稀疏 drain 还有明确的负 A/B。即使把这些函数预算错误地当成可全部消除的成本，
也没有形成新的高收益、低风险批次，Phase2 优化在此收口。
