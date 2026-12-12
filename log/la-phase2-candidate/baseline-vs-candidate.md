
## 来源闭合

| 字段 | 基线 | 候选 |
|---|---|---|
| master_sha256 | `989f322fb66910fef208ef8b5394596bff3a63c316b5c9eb45a990f6c7d55def` | `989f322fb66910fef208ef8b5394596bff3a63c316b5c9eb45a990f6c7d55def` |
| source_image_sha256 | `cc175200c62f1c6a8b5084c02bf1de6d2b40431ce5c0138fddfe4c71714b23fd` | `cc175200c62f1c6a8b5084c02bf1de6d2b40431ce5c0138fddfe4c71714b23fd` |
| docker_image_id | `sha256:85dec949df7cef41fd03d30c6ad69f952204540e18d2c62bced9d2e262fef12d` | `sha256:85dec949df7cef41fd03d30c6ad69f952204540e18d2c62bced9d2e262fef12d` |
| topology | `loongarch64 16G 8-vCPU no-second-disk` | `loongarch64 16G 8-vCPU no-second-disk` |
| phase_boundary | `guest write(64),fd=1,exact-line-prefix` | `guest write(64),fd=1,exact-line-prefix` |
| analyzer_sha256 | `00394a627dc6c99927cc14cd24dc18b7004b48c5464c3a56b1cc89d6932cde6a` | `00394a627dc6c99927cc14cd24dc18b7004b48c5464c3a56b1cc89d6932cde6a` |
| kernel_sha256 | `a270e4c85257a32c624112be191373d64330daa51b7d07e2ccb10ba9f52ad5cc` | `41d23b74a045e86a5e6a38c65f1d5217a46919495aa514a85356a09527d7936a` |
| plugin_source_sha256 | `cf9c9157ac339b53af24157dd5d0d649089ff60090d9ca42ed3310488e2a4ee8` | `8714b970c0f8070d6c7233c4364e3030f3671b2e31d53432a859494e179b70c8` |
| ab_candidate_id | `baseline` | `batch1-vma-faultaround-cow-schedule` |

## 总账

| 指标 | 基线 | 候选 | 变化 |
|---|---:|---:|---:|
| kernel | 92190546066 | 75286879750 | -18.34% |
| total | 765119616730 | 748177325009 | -2.21% |
| trap_kernel | 614733 | 431833 | -29.75% |
| trap_user | 12050637 | 11097993 | -7.91% |
| vcpu_cv | 0.052000 | 0.060000 | +15.38% |

## 函数热点

| 指标 | 基线 | 候选 | 变化 |
|---|---:|---:|---:|
| TLB refill | 1931787767 | 1692996408 | -12.36% |
| TLB sync | 3087836857 | 996879283 | -67.72% |
| all BTree range descent | 4520195894 | 816316742 | -81.94% |
| all BTree upper-bound descent | 0 | 2396422753 | new |
| all vm-space tagged write paths | 5348837404 | 2498105108 | -53.30% |
| fault-around | 1650600641 | 1465998249 | -11.18% |
| largest BTreeMap insert monomorphs | 2992178428 | 2986313529 | -0.20% |
| mailbox drain | 7192229746 | 2609416409 | -63.72% |
| memcpy | 15599327373 | 12656629748 | -18.86% |
| memset | 2847014164 | 4172346318 | +46.55% |
| scope shootdown | 877717665 | 116621999 | -86.71% |
| user task poll | 2795061099 | 2605253601 | -6.79% |

## 内存原语字节量（GiB）

| 指标 | 基线 | 候选 | 变化 |
|---|---:|---:|---:|
| memcpy_gb | 31 | 23 | -26.01% |
| memmove_gb | 0.873000 | 0.867000 | -0.69% |
| memset_gb | 15 | 22 | +51.01% |

## 特权操作

| 指标 | 基线 | 候选 | 变化 |
|---|---:|---:|---:|
| asid-write | 169097 | 152779 | -9.65% |
| csr-write | 500161373 | 436678128 | -12.69% |
| csrrd | 867378233 | 771915449 | -11.01% |
| dbar | 1624166250 | 867041174 | -46.62% |
| ertn | 161280439 | 141776316 | -12.09% |
| fa-dbar-other | 0 | 0 | 0.00% |
| fa-dbar0 | 442472 | 0 | -100.00% |
| fa-dbar18 | 5164771 | 5165889 | +0.02% |
| fa-dbar20 | 668627 | 668873 | +0.04% |
| fa-entry | 787895 | 812778 | +3.16% |
| fa-invtlb-op0 | 0 | 0 | 0.00% |
| fa-invtlb-op4 | 0 | 0 | 0.00% |
| fa-invtlb-op5 | 3009598 | 0 | -100.00% |
| fa-invtlb-other | 0 | 0 | 0.00% |
| idle | 632474 | 565899 | -10.53% |
| invtlb | 9390359 | 5735447 | -38.92% |
| invtlb-op0 | 30778 | 30705 | -0.24% |
| invtlb-op4 | 154278 | 117755 | -23.67% |
| invtlb-op5 | 9205303 | 5586987 | -39.31% |
| invtlb-other | 0 | 0 | 0.00% |
| iocsr-write | 1822780 | 596421 | -67.28% |
| lddir | 445842287 | 390736549 | -12.36% |
| ldpte | 297149222 | 260412132 | -12.36% |
| pgdh-write | 489 | 492 | +0.61% |
| pgdl-write | 168608 | 152287 | -9.68% |
| timer-csr-write | 1580352 | 1065087 | -32.60% |
| tlbfill | 148615069 | 130246490 | -12.36% |

## 普通异常

| 指标 | 基线 | 候选 | 变化 |
|---|---:|---:|---:|
| ipi | 766903 | 203412 | -73.48% |
| lsx-disabled | 482 | 482 | +0.00% |
| page-fetch | 440131 | 457379 | +3.92% |
| page-load | 348184 | 380910 | +9.40% |
| page-store/modify | 4407562 | 4364922 | -0.97% |
| syscall | 4977364 | 4962825 | -0.29% |
| timer-irq | 1110010 | 728063 | -34.41% |
