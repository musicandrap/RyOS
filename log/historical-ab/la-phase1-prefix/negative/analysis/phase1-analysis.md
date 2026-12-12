# LA Phase1 插件函数级汇总

- 总 TB 指令预算：`169889597083`
- 内核 TB 指令预算：`38556119923`（`22.70%`）
- 用户/内核普通异常：`2919565` / `171670`
- 热块覆盖：`5000/25471`，`99.20%`
- Top 20 函数覆盖内核预算：`66.18%`
- TLB refill 地址：VA `0x90000000802da000` / PA `0x802da000`

## Top 20 函数

| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |
|---:|---:|---:|---:|---|
| 1 | 4685336889 | 12.152% | 28 | `memcpy` |
| 2 | 4149229938 | 10.762% | 17 | `os::fs::ext4_native::native::Ext4FileSystem::lock_group::h64ba787d4abbcd74` |
| 3 | 2030139194 | 5.265% | 16 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::hdaf30d7bd089181c` |
| 4 | 1920992370 | 4.982% | 22 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::hacb88be06ce05485` |
| 5 | 1893410953 | 4.911% | 24 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::h922c63ea10f185eb` |
| 6 | 1326093481 | 3.439% | 30 | `os::smp::tlb::tlb_sync_mask::h5a1af3a194dbb4f4` |
| 7 | 1093748082 | 2.837% | 23 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::h7332e7b4c960a727` |
| 8 | 990388767 | 2.569% | 15 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::h6e9e50d3f55f0122` |
| 9 | 912661009 | 2.367% | 17 | `memset` |
| 10 | 735330235 | 1.907% | 79 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::alloc::hb2ba23dc4156674a (.llvm.6453220950886181070)` |
| 11 | 717438196 | 1.861% | 4 | `_tlb_fill` |
| 12 | 696689459 | 1.807% | 78 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::dealloc::hb62b9f660c2cf5ca (.llvm.6453220950886181070)` |
| 13 | 686826672 | 1.781% | 20 | `compiler_builtins::mem::memmove::h901c901ef1a20d78` |
| 14 | 675018901 | 1.751% | 109 | `_$LT$os..task..schedule..UserTaskFut$LT$F$GT$$u20$as$u20$core..future..future..Future$GT$::poll::hffc289576c9e9661` |
| 15 | 623796043 | 1.618% | 71 | `os::mm::vm::uvm::_$LT$impl$u20$os..mm..vm..VmRegion$GT$::fault_around_cached_file::h453ea726dbfddd5c` |
| 16 | 602751711 | 1.563% | 48 | `alloc::collections::btree::node::Handle$LT$alloc..collections..btree..node..NodeRef$LT$alloc..collections..btree..node..marker..Mut$C$K$C$V$C$alloc..collections..btree..node..marker..Leaf$GT$$C$alloc..collections..btree..node..marker..Edge$GT$::insert_recursing::hb534a23aef999076` |
| 17 | 515254612 | 1.336% | 22 | `os::fs::ext4_native::native::extent::push_extent_run::h5019e8d671ef74fc` |
| 18 | 466118352 | 1.209% | 35 | `os::task::task::TaskBlock::with_mut_vm_space_tag::hb5cbd2997c79f2b5` |
| 19 | 443806240 | 1.151% | 34 | `os::fs::ext4_native::native::extent::parse_leaf_entries_checked::h06c73361b2438876` |
| 20 | 352411885 | 0.914% | 22 | `buddy_system_allocator::Heap::dealloc::h61ebc05749e89743` |
