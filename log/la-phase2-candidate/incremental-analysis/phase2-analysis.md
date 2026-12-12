# LA Phase2 增量控制插件函数级汇总

- 总 TB 指令预算：`8644985850`
- 内核 TB 指令预算：`1988627980`（`23.00%`）
- 用户/内核普通异常：`198479` / `89956`
- 热块覆盖：`5000/21224`，`99.24%`
- Top 20 函数覆盖内核预算：`55.59%`
- TLB refill 地址：VA `0x90000000802d8000` / PA `0x802d8000`

- vCPU 工作量最大/最小：`3820800130` / `170859644`，变异系数 `1.167`
- 已解析 Phase syscall / trap / 特权操作：`64` / `7` / `27`

## Top 20 函数

| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |
|---:|---:|---:|---:|---|
| 1 | 296447263 | 14.907% | 32 | `memcpy` |
| 2 | 97802991 | 4.918% | 17 | `memset` |
| 3 | 72661620 | 3.654% | 113 | `_$LT$os..fs..ext4_native..dentry..Ext4Dentry$u20$as$u20$os..fs..vfs..dentry..Dentry$GT$::get_child::h8cd6fdead0562939 (.llvm.17093518203036937599)` |
| 4 | 64955873 | 3.266% | 6 | `memcmp` |
| 5 | 59344285 | 2.984% | 15 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::he49c00259101655f` |
| 6 | 59104385 | 2.972% | 77 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::alloc::h74d9faef81e639d7 (.llvm.14630851696635700276)` |
| 7 | 52242245 | 2.627% | 73 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::dealloc::hbca66ad7fd86f9cd (.llvm.14630851696635700276)` |
| 8 | 51626857 | 2.596% | 19 | `core::slice::memchr::memchr_aligned::h2f01858bf9b78f28` |
| 9 | 50387580 | 2.534% | 107 | `_$LT$os..task..schedule..UserTaskFut$LT$F$GT$$u20$as$u20$core..future..future..Future$GT$::poll::hfc858323ad89f2cc` |
| 10 | 31989052 | 1.609% | 93 | `_$LT$os..fs..ext4_native..dentry..Ext4Dentry$u20$as$u20$os..fs..vfs..dentry..Dentry$GT$::inode::h86af97214722bb4e (.llvm.17093518203036937599)` |
| 11 | 31083008 | 1.563% | 65 | `os::mm::vm::uvm::_$LT$impl$u20$os..mm..vm..VmRegion$GT$::fault_around_cached_file::h218c9a7693c672e2` |
| 12 | 28627884 | 1.440% | 29 | `core::iter::traits::iterator::Iterator::try_fold::h65b5a8e849989359` |
| 13 | 28597275 | 1.438% | 38 | `_$LT$dyn$u20$os..fs..vfs..dentry..Dentry$GT$::walk_with_depth::h8073ae2b4fc203a0 (.llvm.1642197909004363125)` |
| 14 | 27968569 | 1.406% | 11 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::upper_bound::h3be6e05c0c74cdaf` |
| 15 | 27110881 | 1.363% | 33 | `os::task::task::TaskBlock::with_mut_vm_space_tag::hffafe7021972c495` |
| 16 | 26708451 | 1.343% | 71 | `os::mm::vm::uvm::UserAddrSpace::access_metadata_ready::h0f40f28d0d618547` |
| 17 | 26675250 | 1.341% | 47 | `os::task::task::TaskBlock::mm_release::h2312abc241970699` |
| 18 | 24759069 | 1.245% | 24 | `os::mm::vm::uvm::UserAddrSpace::ensure_access_in_lock::h949a075556279eb1` |
| 19 | 23814735 | 1.198% | 25 | `_$LT$core..str..iter..Split$LT$P$GT$$u20$as$u20$core..iter..traits..iterator..Iterator$GT$::next::h2c1873cd135bf9b1` |
| 20 | 23514277 | 1.182% | 25 | `core::str::iter::SplitInternal$LT$P$GT$::next::h6db35bc8f82287d1` |

## Top syscall（按同步跨度预算）

| nr | 次数 | 同步配对 | 跨度预算 | 平均预算 |
|---:|---:|---:|---:|---:|
| 291 | 39536 | 39535 | 447227063 | 11312 |
| 56 | 14512 | 14512 | 223150766 | 15376 |
| 63 | 12710 | 12595 | 171069609 | 13582 |
| 61 | 3327 | 3327 | 92092083 | 27680 |
| 221 | 74 | 74 | 54874564 | 741548 |
| 113 | 9258 | 9258 | 25738146 | 2780 |
| 57 | 11587 | 11587 | 20646230 | 1781 |
| 222 | 1915 | 1915 | 18329136 | 9571 |
| 64 | 479 | 464 | 17274210 | 37228 |
| 226 | 624 | 624 | 16969948 | 27195 |
| 98 | 5953 | 5260 | 15029948 | 2857 |
| 135 | 512 | 512 | 10348540 | 20211 |
| 25 | 4906 | 4906 | 8600364 | 1753 |
| 215 | 620 | 620 | 6211367 | 10018 |
| 214 | 1680 | 1680 | 5567997 | 3314 |
| 278 | 163 | 163 | 4701913 | 28846 |
| 132 | 286 | 286 | 3660464 | 12798 |
| 34 | 271 | 271 | 3591324 | 13252 |
| 17 | 762 | 762 | 3482319 | 4569 |
| 260 | 80 | 56 | 2690197 | 48039 |

## 普通异常（按同步跨度预算）

| 类别 | 次数 | 占比 | 同步配对 | 跨度预算 | 平均预算 |
|---|---:|---:|---:|---:|---:|
| syscall | 112036 | 56.45% | 111061 | 1170891932 | 10542 |
| page-store/modify | 68628 | 34.58% | 68598 | 301633022 | 4397 |
| page-fetch | 10868 | 5.48% | 10256 | 168900717 | 16468 |
| page-load | 5161 | 2.60% | 5022 | 98581291 | 19629 |
| timer-irq | 1710 | 0.86% | 1709 | 2461046 | 1440 |
| lsx-disabled | 46 | 0.02% | 46 | 56902 | 1237 |
| ipi | 30 | 0.02% | 30 | 43778 | 1459 |

## 内存原语

| 原语 | 总量 | 最大调用点 | 调用点量 | 占原语比例 |
|---|---:|---:|---:|---:|
| MEMCPY | 0.566 GB | `0x9000000080073008` | 0.114 GB | 20.2% |
| MEMSET | 0.511 GB | `0x90000000800f7c84` | 0.293 GB | 57.3% |
| MEMMOVE | 0.007 GB | `0x9000000080004dcc` | 0.002 GB | 22.9% |
