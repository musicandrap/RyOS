# LA Phase2 根因闭合明细

本文件把 `full-plugin.log` 的原始 PC 预算、匹配 ELF 的函数/基本块表和源码调用点连接起来。除明确写为“推断”的项目外，计数均可由列出的除法关系直接复核。

## COW 复制与同步 TLB shootdown

| 项目 | 原始位置 | 原始预算 | 块指令数 | 动态次数 |
|---|---|---:|---:|---:|
| `tlb_shootdown_scope_addr_cause` 入口 | `0x9000000080287400` | 2,162,460 | 1 | 2,162,460 |
| COW owners>1 分支 | `0x90000000801f411c` | 2,157,489 | 1 | 2,157,489 |
| COW `memcpy` 调用块 | `0x90000000801f41a4` | 21,574,890 | 10 | 2,157,489 |

因此：

```text
COW copy / scope shootdown
= 2,157,489 / 2,162,460
= 99.7701%
```

`full-plugin.log` 的内存原语返回地址汇总还给出：

```text
MEMCPY top_ra=0x90000000801f41a4 top=8.837GB
```

动态次数与页大小独立闭合：

```text
2,157,489 × 4096 B = 8,837,074,944 B
```

所以“COW 页复制 → 更换 PPN → scope shootdown”不是只凭函数名做的相关性猜测；两条调用点次数、字节数和 scope 入口次数在匹配 ELF 上闭合。

原始 PC 可在：

- `full-plugin.log` 第 1379、3201、3204 行附近；
- `phase2-basic-blocks.tsv` 中搜索上述地址；
- `phase-memory.tsv` 中核对返回地址和字节总量。

## TLB mailbox 空轮询

匹配 ELF 反汇编把 `drain_tlb_mailbox+0x2c` 的基本块锁定为“邮箱无待处理请求”的返回路径：

| 项目 | PC | 动态次数 |
|---|---|---:|
| `drain_tlb_mailbox` 总调用 | 由函数入口块预算/块长换算 | 224,159,338 |
| 空邮箱路径 | `0x90000000802bcf0c` | 223,326,356 |

空率：

```text
223,326,356 / 224,159,338 = 99.6285%
```

这不等于有 2.23 亿次真实 shootdown。源码审计表明这些空调用主要位于同步 TLB ACK 等待中的双向互助循环；旧的低频/Relaxed 快检曾让 `tlb_sync_mask` 放大约 7.2 倍，因此不能仅凭空率删除权威 drain。

## fault-around 的推测性 op5

该项由插件直接分类，不需要反汇编换算：

| 指标 | 次数 |
|---|---:|
| `fa-entry` | 787,895 |
| 真正发布页的批次（`fa-dbar0`） | 442,472 |
| `fa-invtlb-op5` | 3,009,598 |
| 全内核 `invtlb-op5` | 9,205,303 |

占比：

```text
3,009,598 / 9,205,303 = 32.6942%
```

这些值在 `full-plugin.log` 的 `phase-fault-around`、`phase-special.tsv` 和插件退出汇总中三处一致。
