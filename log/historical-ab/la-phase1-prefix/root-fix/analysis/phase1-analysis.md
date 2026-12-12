# LA Phase1 插件函数级汇总

- 总 TB 指令预算：`155555613835`
- 内核 TB 指令预算：`25256307636`（`16.20%`）
- 用户/内核普通异常：`2933032` / `212428`
- 热块覆盖：`5000/25250`，`98.92%`
- Top 20 函数覆盖内核预算：`56.64%`
- TLB refill 地址：VA `0x90000000802c9000` / PA `0x802c9000`

## Top 20 函数

| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |
|---:|---:|---:|---:|---|
| 1 | 4572034686 | 18.103% | 28 | `memcpy` |
| 2 | 1091705483 | 4.323% | 23 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::h7332e7b4c960a727` |
| 3 | 996822932 | 3.947% | 15 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::h6e9e50d3f55f0122` |
| 4 | 920479262 | 3.645% | 17 | `memset` |
| 5 | 717713267 | 2.842% | 4 | `_tlb_fill` |
| 6 | 677602166 | 2.683% | 114 | `_$LT$os..task..schedule..UserTaskFut$LT$F$GT$$u20$as$u20$core..future..future..Future$GT$::poll::hffc289576c9e9661` |
| 7 | 627534216 | 2.485% | 72 | `os::mm::vm::uvm::_$LT$impl$u20$os..mm..vm..VmRegion$GT$::fault_around_cached_file::h453ea726dbfddd5c` |
| 8 | 560870442 | 2.221% | 80 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::alloc::hb2ba23dc4156674a (.llvm.17526438325004899270)` |
| 9 | 513609431 | 2.034% | 81 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::dealloc::hb62b9f660c2cf5ca (.llvm.17526438325004899270)` |
| 10 | 480318366 | 1.902% | 5 | `os::smp::ipi::drain_tlb_mailbox::hdf3363b25eeb0c11` |
| 11 | 440120811 | 1.743% | 24 | `compiler_builtins::mem::memmove::h901c901ef1a20d78` |
| 12 | 378863895 | 1.500% | 32 | `os::task::task::TaskBlock::with_mut_vm_space_tag::hb5cbd2997c79f2b5` |
| 13 | 345822140 | 1.369% | 10 | `_$LT$hal..component..pagetable..loongarch64..PageTable$LT$A$GT$$u20$as$u20$hal..component..pagetable..PageTableHal$LT$hal..component..pagetable..loongarch64..PageTableEntry$C$A$GT$$GT$::find_pte::hf29de7a4d40ddc0b` |
| 14 | 309715657 | 1.226% | 11 | `os::fs::ext4_native::native::Ext4FileSystem::lock_group::h64ba787d4abbcd74` |
| 15 | 297176290 | 1.177% | 25 | `os::smp::tlb::tlb_sync_mask::h5a1af3a194dbb4f4` |
| 16 | 293402187 | 1.162% | 17 | `buddy_system_allocator::Heap::alloc::h4aa115319cdae85b` |
| 17 | 285966689 | 1.132% | 22 | `buddy_system_allocator::Heap::dealloc::h61ebc05749e89743` |
| 18 | 273078891 | 1.081% | 52 | `alloc::collections::btree::node::Handle$LT$alloc..collections..btree..node..NodeRef$LT$alloc..collections..btree..node..marker..Mut$C$K$C$V$C$alloc..collections..btree..node..marker..Leaf$GT$$C$alloc..collections..btree..node..marker..Edge$GT$::insert_recursing::h0d14c0c239583ea4` |
| 19 | 270120664 | 1.070% | 16 | `os::smp::tlb::tlb_shootdown_scope_addr_cause::h7011a5efcd11534c (.llvm.6466690741471968662)` |
| 20 | 252340833 | 0.999% | 15 | `os::task::signal::_$LT$impl$u20$os..task..task..TaskBlock$GT$::check_and_handle::hd1b3d881da78ab67` |
