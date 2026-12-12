# LA Phase2 插件函数级汇总

- 总 TB 指令预算：`765119616730`
- 内核 TB 指令预算：`92190546066`（`12.00%`）
- 用户/内核普通异常：`12050637` / `614733`
- 热块覆盖：`5000/27608`，`99.21%`
- Top 20 函数覆盖内核预算：`61.76%`
- TLB refill 地址：VA `0x90000000802d7000` / PA `0x802d7000`

- vCPU 工作量最大/最小：`104881215075` / `89263204452`，变异系数 `0.052`
- 已解析 Phase syscall / trap / 特权操作：`64` / `7` / `27`

## Top 20 函数

| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |
|---:|---:|---:|---:|---|
| 1 | 15599327373 | 16.921% | 28 | `memcpy` |
| 2 | 7192229746 | 7.801% | 15 | `os::smp::ipi::drain_tlb_mailbox::ha4809cf5a4868d46` |
| 3 | 4473883278 | 4.853% | 33 | `os::task::task::TaskBlock::with_mut_vm_space_tag::hffafe7021972c495` |
| 4 | 3796920473 | 4.119% | 23 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::hc500409956e6b482` |
| 5 | 3087836857 | 3.349% | 61 | `os::smp::tlb::tlb_sync_mask::h8abb862d890f38e2` |
| 6 | 2903319940 | 3.149% | 15 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::he49c00259101655f` |
| 7 | 2847014164 | 3.088% | 17 | `memset` |
| 8 | 2795061099 | 3.032% | 110 | `_$LT$os..task..schedule..UserTaskFut$LT$F$GT$$u20$as$u20$core..future..future..Future$GT$::poll::hfc858323ad89f2cc` |
| 9 | 1931787767 | 2.095% | 4 | `_tlb_fill` |
| 10 | 1650600641 | 1.790% | 81 | `os::mm::vm::uvm::_$LT$impl$u20$os..mm..vm..VmRegion$GT$::fault_around_cached_file::h218c9a7693c672e2` |
| 11 | 1559308926 | 1.691% | 80 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::dealloc::hbca66ad7fd86f9cd (.llvm.14787715525036038522)` |
| 12 | 1554372563 | 1.686% | 78 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::alloc::h74d9faef81e639d7 (.llvm.14787715525036038522)` |
| 13 | 1330886046 | 1.444% | 24 | `compiler_builtins::mem::memmove::h901c901ef1a20d78` |
| 14 | 1036577328 | 1.124% | 15 | `os::task::signal::_$LT$impl$u20$os..task..task..TaskBlock$GT$::check_and_handle::ha069f813dfca4b15` |
| 15 | 887710374 | 0.963% | 10 | `_$LT$hal..component..pagetable..loongarch64..PageTable$LT$A$GT$$u20$as$u20$hal..component..pagetable..PageTableHal$LT$hal..component..pagetable..loongarch64..PageTableEntry$C$A$GT$$GT$::find_pte::hfdb0079e9abf9ba1` |
| 16 | 881506167 | 0.956% | 99 | `os::syscall::syscall::_$u7b$$u7b$closure$u7d$$u7d$::h77a38297141f9f8b` |
| 17 | 877717665 | 0.952% | 16 | `os::smp::tlb::tlb_shootdown_scope_addr_cause::h3ecdeb44521a446d (.llvm.11757238072991034191)` |
| 18 | 856843184 | 0.929% | 22 | `buddy_system_allocator::Heap::dealloc::h61ebc05749e89743` |
| 19 | 843537123 | 0.915% | 15 | `os::task::task::TaskBlock::with_mut_time_recorder::h93b7ba9a3757bb11` |
| 20 | 831397528 | 0.902% | 15 | `os::task::task::TaskBlock::with_mut_time_recorder::hb5f0a1ed50e2a74d` |

## Top syscall（按同步跨度预算）

| nr | 次数 | 同步配对 | 跨度预算 | 平均预算 |
|---:|---:|---:|---:|---:|
| 63 | 893459 | 888487 | 7740258168 | 8711 |
| 64 | 424325 | 424303 | 7542515042 | 17776 |
| 222 | 339600 | 339534 | 7258895520 | 21378 |
| 62 | 2554724 | 2554720 | 4336812525 | 1697 |
| 220 | 484 | 304 | 1665428437 | 5478383 |
| 78 | 170804 | 170787 | 1546150973 | 9053 |
| 291 | 114633 | 114615 | 1481307794 | 12924 |
| 221 | 685 | 675 | 1188749754 | 1761110 |
| 56 | 53290 | 53277 | 957495846 | 17972 |
| 215 | 28106 | 28099 | 750324450 | 26702 |
| 35 | 2339 | 2326 | 491714867 | 211399 |
| 233 | 11592 | 11591 | 447920152 | 38643 |
| 98 | 154211 | 147282 | 394414429 | 2677 |
| 276 | 359 | 359 | 393642748 | 1096497 |
| 61 | 7247 | 7242 | 377981179 | 52192 |
| 113 | 70799 | 70797 | 348162640 | 4917 |
| 226 | 10506 | 10498 | 186244279 | 17740 |
| 260 | 515 | 377 | 103608179 | 274822 |
| 132 | 8039 | 8037 | 97688410 | 12154 |
| 135 | 13558 | 13556 | 95080731 | 7013 |

## 普通异常（按同步跨度预算）

| 类别 | 次数 | 占比 | 同步配对 | 跨度预算 | 平均预算 |
|---|---:|---:|---:|---:|---:|
| syscall | 4977364 | 41.30% | 4961528 | 38001537024 | 7659 |
| page-store/modify | 4407562 | 36.58% | 4406862 | 33472544647 | 7595 |
| page-fetch | 440131 | 3.65% | 419819 | 5528198195 | 13168 |
| page-load | 348184 | 2.89% | 332541 | 4207175611 | 12651 |
| timer-irq | 1110010 | 9.21% | 1107238 | 2126477871 | 1920 |
| ipi | 766903 | 6.36% | 766578 | 1031981012 | 1346 |
| lsx-disabled | 482 | 0.00% | 482 | 597784 | 1240 |

## 内存原语

| 原语 | 总量 | 最大调用点 | 调用点量 | 占原语比例 |
|---|---:|---:|---:|---:|
| MEMCPY | 31.237 GB | `0x90000000801f41a4` | 8.837 GB | 28.3% |
| MEMSET | 14.635 GB | `0x90000000800f6680` | 8.125 GB | 55.5% |
| MEMMOVE | 0.873 GB | `0x900000008000c2a0` | 0.143 GB | 16.4% |
