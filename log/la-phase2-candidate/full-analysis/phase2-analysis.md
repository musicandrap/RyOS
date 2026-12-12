# LA Phase2 插件函数级汇总

- 总 TB 指令预算：`748177325009`
- 内核 TB 指令预算：`75286879750`（`10.10%`）
- 用户/内核普通异常：`11097993` / `431833`
- 热块覆盖：`5000/27802`，`99.06%`
- Top 20 函数覆盖内核预算：`57.39%`
- TLB refill 地址：VA `0x90000000802d8000` / PA `0x802d8000`

- vCPU 工作量最大/最小：`101185604645` / `84998262831`，变异系数 `0.060`
- 已解析 Phase syscall / trap / 特权操作：`64` / `7` / `27`

## Top 20 函数

| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |
|---:|---:|---:|---:|---|
| 1 | 12656629748 | 16.811% | 28 | `memcpy` |
| 2 | 4172346318 | 5.542% | 17 | `memset` |
| 3 | 2897028274 | 3.848% | 15 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::he49c00259101655f` |
| 4 | 2609416409 | 3.466% | 11 | `os::smp::ipi::drain_tlb_mailbox::ha4809cf5a4868d46` |
| 5 | 2605253601 | 3.460% | 111 | `_$LT$os..task..schedule..UserTaskFut$LT$F$GT$$u20$as$u20$core..future..future..Future$GT$::poll::hfc858323ad89f2cc` |
| 6 | 2146651996 | 2.851% | 33 | `os::task::task::TaskBlock::with_mut_vm_space_tag::hffafe7021972c495` |
| 7 | 1692996408 | 2.249% | 4 | `_tlb_fill` |
| 8 | 1681737922 | 2.234% | 11 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::upper_bound::h9c249083433d4022` |
| 9 | 1595406548 | 2.119% | 80 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::alloc::h74d9faef81e639d7 (.llvm.14630851696635700276)` |
| 10 | 1548971062 | 2.057% | 77 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::dealloc::hbca66ad7fd86f9cd (.llvm.14630851696635700276)` |
| 11 | 1465998249 | 1.947% | 65 | `os::mm::vm::uvm::_$LT$impl$u20$os..mm..vm..VmRegion$GT$::fault_around_cached_file::h218c9a7693c672e2` |
| 12 | 1340485719 | 1.781% | 24 | `compiler_builtins::mem::memmove::h901c901ef1a20d78` |
| 13 | 996879283 | 1.324% | 44 | `os::smp::tlb::tlb_sync_mask::h8abb862d890f38e2` |
| 14 | 954179782 | 1.267% | 15 | `os::task::signal::_$LT$impl$u20$os..task..task..TaskBlock$GT$::check_and_handle::ha069f813dfca4b15` |
| 15 | 884956493 | 1.175% | 100 | `os::syscall::syscall::_$u7b$$u7b$closure$u7d$$u7d$::h77a38297141f9f8b` |
| 16 | 851102102 | 1.130% | 22 | `buddy_system_allocator::Heap::dealloc::h61ebc05749e89743` |
| 17 | 787101709 | 1.045% | 52 | `alloc::collections::btree::node::Handle$LT$alloc..collections..btree..node..NodeRef$LT$alloc..collections..btree..node..marker..Mut$C$K$C$V$C$alloc..collections..btree..node..marker..Leaf$GT$$C$alloc..collections..btree..node..marker..Edge$GT$::insert_recursing::h3447abbc11de11ea` |
| 18 | 779804748 | 1.036% | 10 | `_$LT$hal..component..pagetable..loongarch64..PageTable$LT$A$GT$$u20$as$u20$hal..component..pagetable..PageTableHal$LT$hal..component..pagetable..loongarch64..PageTableEntry$C$A$GT$$GT$::find_pte::hfdb0079e9abf9ba1` |
| 19 | 776855970 | 1.032% | 15 | `os::task::task::TaskBlock::with_mut_time_recorder::h93b7ba9a3757bb11` |
| 20 | 765699680 | 1.017% | 15 | `os::task::task::TaskBlock::with_mut_time_recorder::hb5f0a1ed50e2a74d` |

## Top syscall（按同步跨度预算）

| nr | 次数 | 同步配对 | 跨度预算 | 平均预算 |
|---:|---:|---:|---:|---:|
| 64 | 424242 | 424223 | 8061466494 | 19002 |
| 63 | 893640 | 888669 | 7592902597 | 8544 |
| 222 | 325879 | 325836 | 6433621679 | 19744 |
| 62 | 2554724 | 2554722 | 4337529921 | 1697 |
| 220 | 484 | 292 | 1589243459 | 5442614 |
| 78 | 170741 | 170738 | 1530473545 | 8963 |
| 291 | 114633 | 114625 | 1466608325 | 12794 |
| 221 | 685 | 681 | 1181656526 | 1735178 |
| 56 | 53290 | 53277 | 981110681 | 18415 |
| 215 | 28159 | 28154 | 744983625 | 26461 |
| 35 | 2339 | 2329 | 515149367 | 221189 |
| 233 | 11719 | 11718 | 453545735 | 38705 |
| 61 | 7248 | 7245 | 368258763 | 50829 |
| 98 | 153600 | 146883 | 339825862 | 2313 |
| 113 | 70379 | 70375 | 229132277 | 3255 |
| 226 | 10491 | 10487 | 167677385 | 15989 |
| 260 | 515 | 377 | 147438217 | 391082 |
| 34 | 1544 | 1544 | 91916620 | 59531 |
| 135 | 13556 | 13555 | 81873809 | 6040 |
| 57 | 36681 | 36680 | 65651687 | 1789 |

## 普通异常（按同步跨度预算）

| 类别 | 次数 | 占比 | 同步配对 | 跨度预算 | 平均预算 |
|---|---:|---:|---:|---:|---:|
| syscall | 4962825 | 44.72% | 4947241 | 36861236617 | 7450 |
| page-store/modify | 4364922 | 39.33% | 4364015 | 20171648499 | 4622 |
| page-fetch | 457379 | 4.12% | 436843 | 5261012782 | 12043 |
| page-load | 380910 | 3.43% | 364864 | 3892772448 | 10669 |
| timer-irq | 728063 | 6.56% | 725658 | 1326919746 | 1828 |
| ipi | 203412 | 1.83% | 203074 | 268082780 | 1320 |
| lsx-disabled | 482 | 0.00% | 482 | 596611 | 1237 |

## 内存原语

| 原语 | 总量 | 最大调用点 | 调用点量 | 占原语比例 |
|---|---:|---:|---:|---:|
| MEMCPY | 23.111 GB | `0x9000000080073008` | 6.381 GB | 27.6% |
| MEMSET | 22.100 GB | `0x90000000800f7c84` | 15.656 GB | 70.8% |
| MEMMOVE | 0.867 GB | `0x900000008000c2a0` | 0.139 GB | 16.1% |
