# 早期开发时间线原件

本目录保留正文引用的早期原始摘要，不按提交编号重新解释历史。

| 文件 | 记录内容 |
|---|---|
| `2026-07-21-rv-full-summary.md` | 首次 RV 全量长跑、446 工具准备与 ArceOS 未完成现场 |
| `2026-07-22-perfdiag-v4c-rv-run.meta.md` | 1000 Hz 聚合探针基线 |
| `2026-07-22-perfdiag-v5-rv-run.meta.md` | 250 Hz 单变量 A/B |
| `2026-07-22-perfdiag-v6-rv-run.meta.md` | TLB 门铃合并及“门铃不是主瓶颈” |
| `2026-07-22-perf-v10-rv-full.meta.md` | 早期 100/446 生产基线 |
| `2026-07-22-perf-v19-rv-to100.meta.md` | 同阶段批量优化候选 |
| `2026-07-22-perfdiag-v20-rv-full.meta.md` | TLB、块层、VFS 的低扰动广域画像 |
| `2026-07-24-heapverify-j12-diag-summary.txt` | 404/446 长线样本 |
| `2026-07-25-cagent-diag-summary.txt` | CAgent 多轮稳定性结果 |
| `2026-07-25-iw10-verify.txt` | 网络 Read 重试与结果缺失现场 |
| `raw/` | 上述关键节点对应的原始 QEMU 输出与计时记录 |

这些文件来自 `/Users/chen/Desktop/工作空间/测试日志` 中的原件。为使 Git 中的
终端文本在不同平台上可稳定比较，复制时只将 `CRLF` 规范化为 `LF`；QEMU 覆盖式
进度输出中独立的 `CR` 保持不变。原件哈希、仓库哈希与规范化规则见
[`raw/PROVENANCE.md`](raw/PROVENANCE.md)。

`raw/` 只补入首次近十小时运行和 v4c/v5/v6/v10/v19/v20 等决定性节点；
重复试跑与无判别力输出仍留在本地总归档，不进入仓库。
