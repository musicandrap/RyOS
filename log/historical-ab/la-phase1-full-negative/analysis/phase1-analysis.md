# LA Phase1 插件函数级汇总

- 总 TB 指令预算：`1949732025068`
- 内核 TB 指令预算：`402925034409`（`20.70%`）
- 用户/内核普通异常：`28793573` / `1139657`
- 热块覆盖：`5000/28108`，`99.39%`
- Top 20 函数覆盖内核预算：`70.23%`
- TLB refill 地址：VA `0x90000000802da000` / PA `0x802da000`

## Top 20 函数

| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |
|---:|---:|---:|---:|---|
| 1 | 46128882141 | 11.449% | 27 | `memcpy` |
| 2 | 33155635655 | 8.229% | 60 | `os::smp::tlb::tlb_sync_mask::h5a1af3a194dbb4f4` |
| 3 | 30569567838 | 7.587% | 16 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::hdaf30d7bd089181c` |
| 4 | 28974885985 | 7.191% | 23 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::hacb88be06ce05485` |
| 5 | 28479989408 | 7.068% | 24 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::h922c63ea10f185eb` |
| 6 | 20733267564 | 5.146% | 16 | `os::fs::ext4_native::native::Ext4FileSystem::lock_group::h64ba787d4abbcd74` |
| 7 | 9697913828 | 2.407% | 23 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::h7332e7b4c960a727` |
| 8 | 8830507181 | 2.192% | 56 | `alloc::collections::btree::node::Handle$LT$alloc..collections..btree..node..NodeRef$LT$alloc..collections..btree..node..marker..Mut$C$K$C$V$C$alloc..collections..btree..node..marker..Leaf$GT$$C$alloc..collections..btree..node..marker..Edge$GT$::insert_recursing::hb534a23aef999076` |
| 9 | 8200050960 | 2.035% | 17 | `memset` |
| 10 | 7673796584 | 1.905% | 22 | `os::fs::ext4_native::native::extent::push_extent_run::h5019e8d671ef74fc` |
| 11 | 7619392267 | 1.891% | 80 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::alloc::hb2ba23dc4156674a (.llvm.6453220950886181070)` |
| 12 | 7402047698 | 1.837% | 78 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::dealloc::hb62b9f660c2cf5ca (.llvm.6453220950886181070)` |
| 13 | 6618639350 | 1.643% | 35 | `os::fs::ext4_native::native::extent::parse_leaf_entries_checked::h06c73361b2438876` |
| 14 | 6616791867 | 1.642% | 104 | `_$LT$os..task..schedule..UserTaskFut$LT$F$GT$$u20$as$u20$core..future..future..Future$GT$::poll::hffc289576c9e9661` |
| 15 | 6575286275 | 1.632% | 4 | `_tlb_fill` |
| 16 | 6351994311 | 1.576% | 15 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::h6e9e50d3f55f0122` |
| 17 | 6225762101 | 1.545% | 20 | `compiler_builtins::mem::memmove::h901c901ef1a20d78` |
| 18 | 5304037547 | 1.316% | 35 | `os::task::task::TaskBlock::with_mut_vm_space_tag::hb5cbd2997c79f2b5` |
| 19 | 4368243994 | 1.084% | 28 | `os::fs::ext4_native::native::extent::claim_physical_range::h166ecacff2d53488` |
| 20 | 3462293448 | 0.859% | 22 | `buddy_system_allocator::Heap::dealloc::h61ebc05749e89743` |
