# LA Phase1 插件函数级汇总

- 总 TB 指令预算：`1800905763392`
- 内核 TB 指令预算：`254112263182`（`14.10%`）
- 用户/内核普通异常：`29093286` / `1203443`
- 热块覆盖：`5000/27109`，`99.32%`
- Top 20 函数覆盖内核预算：`63.32%`
- TLB refill 地址：VA `0x90000000802bc000` / PA `0x802bc000`

## Top 20 函数

| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |
|---:|---:|---:|---:|---|
| 1 | 43480271512 | 17.111% | 28 | `memcpy` |
| 2 | 18517625794 | 7.287% | 22 | `os::fs::ext4_native::native::extent::find_in_leaf_stable::h84ca1c1d33c5e87c` |
| 3 | 15230717646 | 5.994% | 15 | `os::smp::ipi::drain_tlb_mailbox::hb5c7bbc0cce14829` |
| 4 | 9778424859 | 3.848% | 23 | `alloc::collections::btree::navigate::_$LT$impl$u20$alloc..collections..btree..node..NodeRef$LT$BorrowType$C$K$C$V$C$alloc..collections..btree..node..marker..LeafOrInternal$GT$$GT$::find_leaf_edges_spanning_range::h7332e7b4c960a727` |
| 5 | 8066856549 | 3.175% | 61 | `os::smp::tlb::tlb_sync_mask::h5a1af3a194dbb4f4` |
| 6 | 7927960155 | 3.120% | 16 | `memset` |
| 7 | 6668123061 | 2.624% | 107 | `_$LT$os..task..schedule..UserTaskFut$LT$F$GT$$u20$as$u20$core..future..future..Future$GT$::poll::hffc289576c9e9661` |
| 8 | 6617545439 | 2.604% | 4 | `_tlb_fill` |
| 9 | 6353727965 | 2.500% | 15 | `alloc::collections::btree::map::BTreeMap$LT$K$C$V$C$A$GT$::insert::h6e9e50d3f55f0122` |
| 10 | 6341650470 | 2.496% | 1 | `os::fs::ext4_native::native::inode::Ext4NativeInode::read_data_once::_$u7b$$u7b$closure$u7d$$u7d$::h9e48bb78651300d6` |
| 11 | 4695979468 | 1.848% | 32 | `os::task::task::TaskBlock::with_mut_vm_space_tag::hb5cbd2997c79f2b5` |
| 12 | 4269369551 | 1.680% | 79 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::alloc::hb2ba23dc4156674a (.llvm.13197471352457774553)` |
| 13 | 4063434671 | 1.599% | 80 | `_$LT$os..mm..allocator..heap_allocator..HeapAllocator$u20$as$u20$core..alloc..global..GlobalAlloc$GT$::dealloc::hb62b9f660c2cf5ca (.llvm.13197471352457774553)` |
| 14 | 3367639953 | 1.325% | 108 | `os::fs::ext4_native::native::block_cache::BlockCache::insert::h257beebabbf919e9 (.llvm.9547655366585819246)` |
| 15 | 3197514590 | 1.258% | 20 | `compiler_builtins::mem::memmove::h901c901ef1a20d78` |
| 16 | 2883551483 | 1.135% | 69 | `os::mm::vm::uvm::_$LT$impl$u20$os..mm..vm..VmRegion$GT$::fault_around_cached_file::h453ea726dbfddd5c` |
| 17 | 2501641410 | 0.984% | 14 | `os::task::signal::_$LT$impl$u20$os..task..task..TaskBlock$GT$::check_and_handle::hd1b3d881da78ab67` |
| 18 | 2382419232 | 0.938% | 22 | `buddy_system_allocator::Heap::dealloc::h61ebc05749e89743` |
| 19 | 2315122013 | 0.911% | 16 | `os::smp::tlb::tlb_shootdown_scope_addr_cause::h7011a5efcd11534c (.llvm.9418426156035181869)` |
| 20 | 2249360150 | 0.885% | 10 | `_$LT$hal..component..pagetable..loongarch64..PageTable$LT$A$GT$$u20$as$u20$hal..component..pagetable..PageTableHal$LT$hal..component..pagetable..loongarch64..PageTableEntry$C$A$GT$$GT$::find_pte::hf29de7a4d40ddc0b` |
