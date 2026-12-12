qemu-system-loongarch64 -kernel kernel-la -m 36G -nographic -smp 12 -drive file=sdcard-la.img,if=none,format=raw,id=x0 -device virtio-blk-pci,drive=x0 -no-reboot -device virtio-net-pci,netdev=net0 -netdev user,id=net0 -rtc base=utc 
Linux version 6.12.96-grader-baseline (root@6fd0c61ac193) (loongarch64-linux-musl-gcc (GCC) 13.2.0, GNU ld (GNU Binutils) 2.43) #1 SMP Sat Jul 25 12:30:42 Aisa 2026
Loongson-64bit Processor probed (LA464 Core)
CPU0 revision is: 0014c010 (Loongson-64bit)
FPU0 revision is: 00000001
efi: EFI v0.12 by 
efi: INITRD=0x20200 FDTPTR=0x100000 
ACPI: OSL: System description tables not found
random: crng init done
ACPI: Early table checksum verification disabled
ACPI: OSL: System description tables not found
earlycon: ns16550a0 at MMIO 0x000000001fe001e0 (options '')
printk: legacy bootconsole [ns16550a0] enabled
OF: reserved mem: Reserved memory: No reserved-memory node in the DT
DMI not present or invalid.
The BIOS Version: (null)
software IO TLB: area num 1.
software IO TLB: mapped [mem 0x0000000001e40000-0x0000000005e40000] (64MB)
Detected 8 available CPU(s)
SMP: Allowing 8 CPUs, 0 hotplug CPUs
Zone ranges:
  DMA32    [mem 0x0000000000000000-0x00000000ffffffff]
  Normal   [mem 0x0000000100000000-0x000000096fffffff]
Movable zone start for each node
Early memory node ranges
  node   0: [mem 0x0000000000000000-0x000000000fffffff]
  node   0: [mem 0x0000000080000000-0x000000096fffffff]
Initmem setup node 0 [mem 0x0000000000000000-0x000000096fffffff]
percpu: Embedded 4 pages/cpu s34776 r0 d30760 u65536
Kernel command line: console=ttyS0,115200 earlycon rdinit=/bin/init-console panic=-1
Dentry cache hash table entries: 8388608 (order: 12, 67108864 bytes, linear)
Inode-cache hash table entries: 4194304 (order: 11, 33554432 bytes, linear)
Built 1 zonelists, mobility grouping on.  Total pages: 2359296
mem auto-init: stack:all(zero), heap alloc:off, heap free:off
SLUB: HWalign=64, Order=0-1, MinObjects=0, CPUs=8, Nodes=1
rcu: Hierarchical RCU implementation.
rcu: RCU calculated value of scheduler-enlistment delay is 25 jiffies.
NR_IRQS: 4160, nr_irqs: 320, preallocated irqs: 16
rcu: srcu_init: Setting srcu_struct sizes based on contention.
Constant clock event device register
clocksource: Constant: mask: 0xffffffffffffffff max_cycles: 0x171024e7e0, max_idle_ns: 440795205315 ns
sched_clock: 64 bits at 100MHz, resolution 10ns, wraps every 4398046511100ns
Constant clock source device register
Calibrating delay loop (skipped), value calculated using timer frequency.. 200.00 BogoMIPS (lpj=400000)
pid_max: default: 32768 minimum: 301
Mount-cache hash table entries: 131072 (order: 6, 1048576 bytes, linear)
Mountpoint-cache hash table entries: 131072 (order: 6, 1048576 bytes, linear)
ACPI PPTT: No PPTT table found, CPU and cache topology may be inaccurate
Invalid BIOS PPTT
rcu: Hierarchical SRCU implementation.
rcu: 	Max phase no-delay instances is 1000.
Timer migration: 1 hierarchy levels; 8 children per group; 1 crossnode level
smp: Bringing up secondary CPUs ...
Booting CPU#1...
Loongson-64bit Processor probed (LA464 Core)
CPU1 revision is: 0014c010 (Loongson-64bit)
FPU1 revision is: 00000001
CPU#1 finished
Booting CPU#2...
Loongson-64bit Processor probed (LA464 Core)
CPU2 revision is: 0014c010 (Loongson-64bit)
FPU2 revision is: 00000001
CPU#2 finished
Booting CPU#3...
Loongson-64bit Processor probed (LA464 Core)
CPU3 revision is: 0014c010 (Loongson-64bit)
FPU3 revision is: 00000001
CPU#3 finished
Booting CPU#4...
Loongson-64bit Processor probed (LA464 Core)
CPU4 revision is: 0014c010 (Loongson-64bit)
FPU4 revision is: 00000001
CPU#4 finished
Booting CPU#5...
Loongson-64bit Processor probed (LA464 Core)
CPU5 revision is: 0014c010 (Loongson-64bit)
FPU5 revision is: 00000001
CPU#5 finished
Booting CPU#6...
Loongson-64bit Processor probed (LA464 Core)
CPU6 revision is: 0014c010 (Loongson-64bit)
FPU6 revision is: 00000001
CPU#6 finished
Booting CPU#7...
Loongson-64bit Processor probed (LA464 Core)
CPU7 revision is: 0014c010 (Loongson-64bit)
FPU7 revision is: 00000001
CPU#7 finished
smp: Brought up 1 node, 8 CPUs
Memory: 37412448K/37748736K available (4288K kernel code, 731K rwdata, 656K rodata, 22592K init, 525K bss, 332512K reserved, 0K cma-reserved)
devtmpfs: initialized
clocksource: jiffies: mask: 0xffffffff max_cycles: 0xffffffff, max_idle_ns: 7645041785100000 ns
futex hash table entries: 2048 (order: 3, 131072 bytes, linear)
NET: Registered PF_NETLINK/PF_ROUTE protocol family
ACPI: Interpreter disabled.
pps_core: LinuxPPS API ver. 1 registered
pps_core: Software ver. 5.3.6 - Copyright 2005-2007 Rodolfo Giometti 
PTP clock support registered
clocksource: Switched to clocksource Constant
pnp: PnP ACPI: disabled
NET: Registered PF_INET protocol family
IP idents hash table entries: 262144 (order: 7, 2097152 bytes, linear)
tcp_listen_portaddr_hash hash table entries: 32768 (order: 5, 524288 bytes, linear)
Table-perturb hash table entries: 65536 (order: 4, 262144 bytes, linear)
TCP established hash table entries: 524288 (order: 8, 4194304 bytes, linear)
TCP bind hash table entries: 65536 (order: 7, 2097152 bytes, linear)
TCP: Hash tables configured (established 524288 bind 65536)
UDP hash table entries: 32768 (order: 6, 1048576 bytes, linear)
UDP-Lite hash table entries: 32768 (order: 6, 1048576 bytes, linear)
NET: Registered PF_UNIX/PF_LOCAL protocol family
PCI: CLS 0 bytes, default 64
workingset: timestamp_bits=62 max_order=22 bucket_order=0
io scheduler mq-deadline registered
io scheduler kyber registered
pci-host-generic 20000000.pcie: host bridge /pcie@20000000 ranges:
pci-host-generic 20000000.pcie:       IO 0x0018004000..0x001800ffff -> 0x0000004000
pci-host-generic 20000000.pcie:      MEM 0x0040000000..0x007fffffff -> 0x0040000000
pci-host-generic 20000000.pcie: ECAM at [mem 0x20000000-0x27ffffff] for [bus 00-7f]
pci-host-generic 20000000.pcie: PCI host bridge to bus 0000:00
pci_bus 0000:00: root bus resource [bus 00-7f]
pci_bus 0000:00: root bus resource [io  0x0000-0xbfff] (bus address [0x4000-0xffff])
pci_bus 0000:00: root bus resource [mem 0x40000000-0x7fffffff]
pci 0000:00:00.0: [1b36:0008] type 00 class 0x060000 conventional PCI endpoint
pci 0000:00:01.0: [1af4:1001] type 00 class 0x010000 conventional PCI endpoint
pci 0000:00:01.0: BAR 0: initial BAR value 0x00000000 invalid
pci 0000:00:01.0: BAR 0 [io  size 0x0080]
pci 0000:00:01.0: BAR 1 [mem 0x00000000-0x00000fff]
pci 0000:00:01.0: BAR 4 [mem 0x00000000-0x00003fff 64bit pref]
pci 0000:00:02.0: [1af4:1000] type 00 class 0x020000 conventional PCI endpoint
pci 0000:00:02.0: BAR 0: initial BAR value 0x00000000 invalid
pci 0000:00:02.0: BAR 0 [io  size 0x0020]
pci 0000:00:02.0: BAR 1 [mem 0x00000000-0x00000fff]
pci 0000:00:02.0: BAR 4 [mem 0x00000000-0x00003fff 64bit pref]
pci 0000:00:02.0: ROM [mem 0x00000000-0x0003ffff pref]
pci 0000:00:02.0: ROM [mem 0x40000000-0x4003ffff pref]: assigned
pci 0000:00:01.0: BAR 4 [mem 0x40040000-0x40043fff 64bit pref]: assigned
pci 0000:00:02.0: BAR 4 [mem 0x40044000-0x40047fff 64bit pref]: assigned
pci 0000:00:01.0: BAR 1 [mem 0x40048000-0x40048fff]: assigned
pci 0000:00:02.0: BAR 1 [mem 0x40049000-0x40049fff]: assigned
pci 0000:00:01.0: BAR 0 [io  0x4000-0x407f]: assigned
pci 0000:00:02.0: BAR 0 [io  0x4080-0x409f]: assigned
pci_bus 0000:00: resource 4 [io  0x0000-0xbfff]
pci_bus 0000:00: resource 5 [mem 0x40000000-0x7fffffff]
virtio-pci 0000:00:01.0: of_irq_parse_pci: failed with rc=-22
virtio-pci 0000:00:01.0: enabling device (0000 -> 0003)
virtio-pci 0000:00:02.0: of_irq_parse_pci: failed with rc=-22
virtio-pci 0000:00:02.0: enabling device (0000 -> 0003)
Serial: 8250/16550 driver, 4 ports, IRQ sharing disabled
printk: legacy console [ttyS0] disabled
1fe001e0.serial: ttyS0 at MMIO 0x1fe001e0 (irq = 19, base_baud = 6250000) is a 16550A
printk: legacy console [ttyS0] enabled
printk: legacy console [ttyS0] enabled
printk: legacy bootconsole [ns16550a0] disabled
printk: legacy bootconsole [ns16550a0] disabled
1fe002e0.serial: ttyS1 at MMIO 0x1fe002e0 (irq = 20, base_baud = 6250000) is a 16550A
1fe003e0.serial: ttyS2 at MMIO 0x1fe003e0 (irq = 21, base_baud = 6250000) is a 16550A
1fe004e0.serial: ttyS3 at MMIO 0x1fe004e0 (irq = 22, base_baud = 6250000) is a 16550A
virtio_blk virtio0: 8/0/0 default/read/poll queues
virtio_blk virtio0: [vda] 29360128 512-byte logical blocks (15.0 GB/14.0 GiB)
loongson-rtc 100d0100.rtc: registered as rtc0
loongson-rtc 100d0100.rtc: hctosys: unable to read the hardware clock
NET: Registered PF_INET6 protocol family
Segment Routing with IPv6
In-situ OAM (IOAM) with IPv6
sit: IPv6, IPv4 and MPLS over IPv4 tunneling driver
NET: Registered PF_PACKET protocol family
clk: Disabling unused clocks
Warning: unable to open an initial console.
Freeing unused kernel image (initmem) memory: 22592K
This architecture does not have kernel memory protection.
Run /bin/init-console as init process
LINUX_BASELINE_BOOT arch=loongarch64 cpus=8 uptime=0.96
EXT4-fs (vda): mounted filesystem 07c07ae8-0ef5-4558-bbfb-5fd4fffabcde r/w with ordered data mode. Quota mode: disabled.
#### OS COMP TEST GROUP START cagent-glibc ####
Simple LLM Server listening on http://127.0.0.1:8080
API endpoint: http://127.0.0.1:8080/v1/chat/completions
Press Ctrl+C to stop

/tmp/cagent_testcode.sh: line 125: wait: ` 124 125 126 127 128 132 134 136 138 140': not a pid or valid job spec
Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

  [Neural Inference]
    Template 0 (factorial calculation): score=0.000
    Template 1 (date calculation): score=0.000
    Template 2 (network connections): score=0.000
    Template 3 (cpu cores): score=0.000
    Template 4 (disk usage): score=2.000
    Template 5 (system uptime): score=0.000
    Template 6 (username): score=0.000
    Template 7 (listening ports): score=0.000
    Template 8 (kernel version): score=2.500
    => Selected: kernel version (score=2.500)
Request: POST /v1/chat/completions HTTP/1.1

  [Neural Inference]
    Template 0 (factorial calculation): score=0.000
    Template 1 (date calculation): score=0.000
    Template 2 (network connections): score=3.464
    Template 3 (cpu cores): score=0.000
    Template 4 (disk usage): score=0.000
    Template 5 (system uptime): score=0.000
    Template 6 (username): score=0.000
    Template 7 (listening ports): score=1.155
    Template 8 (kernel version): score=1.155
    => Selected: network connections (score=3.464)
Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

  [Neural Inference]
    Template 0 (factorial calculation): score=0.000
    Template 1 (date calculation): score=0.000
    Template 2 (network connections): score=1.768
    Template 3 (cpu cores): score=0.000
    Template 4 (disk usage): score=1.414
    Template 5 (system uptime): score=0.000
    Template 6 (username): score=0.000
    Template 7 (listening ports): score=0.000
    Template 8 (kernel version): score=3.182
    => Selected: kernel version (score=3.182)
Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

  [Neural Inference]
    Template 0 (factorial calculation): score=0.000
    Template 1 (date calculation): score=0.000
    Template 2 (network connections): score=0.000
    Template 3 (cpu cores): score=3.182
    Template 4 (disk usage): score=0.000
    Template 5 (system uptime): score=3.182
    Template 6 (username): score=0.000
    Template 7 (listening ports): score=0.000
    Template 8 (kernel version): score=0.000
    => Selected: cpu cores (score=3.182)
Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

testcase cagent fs-usage success 2526
testcase cagent cpu success 2552
testcase cagent kernel success 2526
Request: POST /v1/chat/completions HTTP/1.1

testcase cagent network success 2783
Request: POST /v1/chat/completions HTTP/1.1

  [Neural Inference]
    Template 0 (factorial calculation): score=2.475
    Template 1 (date calculation): score=0.000
    Template 2 (network connections): score=0.000
    Template 3 (cpu cores): score=0.000
    Template 4 (disk usage): score=0.000
    Template 5 (system uptime): score=0.000
    Template 6 (username): score=0.000
    Template 7 (listening ports): score=0.000
    Template 8 (kernel version): score=0.000
    => Selected: factorial calculation (score=2.475)
Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

  [Neural Inference]
    Template 0 (factorial calculation): score=0.566
    Template 1 (date calculation): score=2.687
    Template 2 (network connections): score=0.000
    Template 3 (cpu cores): score=0.000
    Template 4 (disk usage): score=0.000
    Template 5 (system uptime): score=0.000
    Template 6 (username): score=0.000
    Template 7 (listening ports): score=0.000
    Template 8 (kernel version): score=0.000
    => Selected: date calculation (score=2.687)
Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

testcase cagent fs-create success 5199
testcase cagent factorial success 5161
testcase cagent fs-directory success 5213
testcase cagent date success 5277
Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

testcase cagent fs-readwrite success 5789
testcase cagent fs-search success 5768

Shutting down server...
#### OS COMP TEST GROUP END cagent-glibc ####
#### OS COMP TEST GROUP START buildstorm-glibc ####
rustc 1.98.0-nightly (57d06900f 2026-05-27)
cargo 1.98.0-nightly (fbb61be30 2026-05-26)
TOOLCHAIN_RESULT status=OK
MINIBUILD_RESULT status=OK
----- pre-build tg-xtask (untimed) -----
   Resolving dependency graph...
warning: failed to save last-use data
This may prevent cargo from accurately tracking what is being used in its global cache. This information is used for automatically removing unused data in the cache.

out of range integral type conversion attempted

Caused by:
  out of range integral type conversion attempted
   Compiling unicode-ident v1.0.24
   Compiling proc-macro2 v1.0.106
   Compiling quote v1.0.46
   Compiling libc v0.2.186
   Compiling cfg-if v1.0.4
   Compiling log v0.4.33
   Compiling find-msvc-tools v0.1.9
   Compiling shlex v2.0.1
   Compiling pkg-config v0.3.33
   Compiling itoa v1.0.18
   Compiling smallvec v1.15.2
   Compiling memchr v2.8.2
   Compiling serde_core v1.0.228
   Compiling bitflags v2.13.0
   Compiling scopeguard v1.2.0
   Compiling futures-core v0.3.32
   Compiling parking_lot_core v0.9.12
   Compiling lock_api v0.4.14
   Compiling once_cell v1.21.4
   Compiling pin-project-lite v0.2.17
   Compiling bytes v1.12.0
   Compiling thiserror v2.0.18
   Compiling allocator-api2 v0.2.21
   Compiling syn v2.0.118
   Compiling foldhash v0.2.0
   Compiling jobserver v0.1.34
   Compiling equivalent v1.0.2
   Compiling futures-sink v0.3.32
   Compiling ident_case v1.0.1
   Compiling stable_deref_trait v1.2.1
   Compiling version_check v0.9.5
   Compiling cc v1.2.65
   Compiling hashbrown v0.17.1
   Compiling http v1.4.2
   Compiling futures-io v0.3.32
   Compiling errno v0.3.14
   Compiling mio v1.2.1
   Compiling signal-hook-registry v1.4.8
   Compiling parking_lot v0.12.5
   Compiling socket2 v0.6.4
   Compiling typenum v1.20.1
   Compiling slab v0.4.12
   Compiling unicode-segmentation v1.13.3
   Compiling autocfg v1.5.1
   Compiling fnv v1.0.7
   Compiling cmake v0.1.58
   Compiling futures-channel v0.3.32
   Compiling tracing-core v0.1.36
   Compiling serde v1.0.228
   Compiling zmij v1.0.21
   Compiling num-traits v0.2.19
   Compiling rustversion v1.0.22
   Compiling dunce v1.0.5
   Compiling strsim v0.11.1
   Compiling fs_extra v1.3.0
   Compiling unicode-width v0.2.2
   Compiling ryu v1.0.23
   Compiling serde_json v1.0.150
   Compiling httparse v1.10.1
   Compiling heck v0.5.0
   Compiling futures-task v0.3.32
   Compiling aws-lc-sys v0.42.0
   Compiling getrandom v0.3.4
   Compiling zeroize v1.9.0
   Compiling zerocopy v0.8.52
   Compiling ring v0.17.14
   Compiling castaway v0.2.4
   Compiling percent-encoding v2.3.2
   Compiling aws-lc-rs v1.17.1
   Compiling signal-hook v0.3.18
   Compiling static_assertions v1.1.0
   Compiling writeable v0.6.3
   Compiling litemap v0.8.2
   Compiling compact_str v0.9.1
   Compiling rustls-pki-types v1.15.0
   Compiling synstructure v0.13.2
   Compiling http-body v1.0.1
   Compiling generic-array v0.14.7
   Compiling rustix v1.1.4
   Compiling icu_properties_data v2.2.0
   Compiling vcpkg v0.2.15
   Compiling icu_normalizer_data v2.2.0
   Compiling utf8_iter v1.0.4
   Compiling darling_core v0.23.0
   Compiling getrandom v0.2.17
   Compiling untrusted v0.9.0
   Compiling crc32fast v1.5.0
   Compiling tower-service v0.3.3
   Compiling utf8parse v0.2.2
   Compiling linux-raw-sys v0.12.1
   Compiling either v1.16.0
   Compiling anstyle-parse v1.0.0
   Compiling libz-sys v1.1.29
   Compiling signal-hook-mio v0.2.5
   Compiling itertools v0.14.0
   Compiling thiserror-impl v2.0.18
   Compiling zerofrom-derive v0.1.7
   Compiling yoke-derive v0.8.2
   Compiling tokio-macros v2.7.0
   Compiling zerovec-derive v0.11.3
   Compiling displaydoc v0.2.6
   Compiling serde_derive v1.0.228
   Compiling zerofrom v0.1.8
   Compiling futures-macro v0.3.32
   Compiling tokio v1.52.3
   Compiling yoke v0.8.3
   Compiling tracing-attributes v0.1.31
   Compiling zerotrie v0.2.4
   Compiling darling_macro v0.23.0
   Compiling futures-util v0.3.32
   Compiling strum_macros v0.28.0
   Compiling zerovec v0.11.6
   Compiling indexmap v2.14.0
   Compiling tinystr v0.8.3
   Compiling icu_locale_core v2.2.0
   Compiling potential_utf v0.1.5
   Compiling tracing v0.1.44
   Compiling icu_collections v2.2.0
   Compiling hashbrown v0.16.1
   Compiling simd-adler32 v0.3.9
   Compiling icu_provider v2.2.0
   Compiling atomic-waker v1.1.2
   Compiling try-lock v0.2.5
   Compiling anstyle v1.0.14
   Compiling base64 v0.22.1
   Compiling rustls v0.23.41
   Compiling instability v0.3.12
   Compiling httpdate v1.0.3
   Compiling colorchoice v1.0.5
   Compiling adler2 v2.0.1
   Compiling anstyle-query v1.1.5
   Compiling is_terminal_polyfill v1.70.2
   Compiling miniz_oxide v0.8.9
   Compiling icu_properties v2.2.0
   Compiling anstream v1.0.0
   Compiling icu_normalizer v2.2.0
   Compiling want v0.3.1
   Compiling strum v0.28.0
   Compiling kasuari v0.4.12
   Compiling darling v0.23.0
   Compiling unicode-truncate v2.0.1
   Compiling darling_core v0.21.3
   Compiling form_urlencoded v1.2.2
   Compiling hybrid-array v0.4.13
   Compiling convert_case v0.10.0
   Compiling lru v0.18.0
   Compiling tokio-util v0.7.18
   Compiling libudev-sys v0.1.4
   Compiling sync_wrapper v1.0.2
   Compiling critical-section v1.2.0
   Compiling unicase v2.9.0
   Compiling winnow v1.0.3
   Compiling num-conv v0.2.2
   Compiling mime v0.3.17
   Compiling time-core v0.1.9
   Compiling h2 v0.4.15
   Compiling deranged v0.5.8
   Compiling num_threads v0.1.7
   Compiling indoc v2.0.7
   Compiling tower-layer v0.3.3
   Compiling powerfmt v0.2.0
   Compiling ref-cast v1.0.25
   Compiling subtle v2.6.1
   Compiling toml_parser v1.1.2+spec-1.1.0
   Compiling mime_guess v2.0.5
   Compiling ratatui-core v0.1.2
   Compiling idna_adapter v1.2.2
   Compiling time v0.3.53
   Compiling derive_more-impl v2.1.1
   Compiling flate2 v1.1.9
   Compiling darling_macro v0.21.3
   Compiling ref-cast-impl v1.0.25
   Compiling crypto-common v0.1.7
   Compiling block-buffer v0.10.4
   Compiling http-body-util v0.1.3
   Compiling serde_derive_internals v0.29.1
   Compiling num-integer v0.1.46
   Compiling serde_spanned v1.1.1
   Compiling aho-corasick v1.1.4
   Compiling jiff v0.2.31
   Compiling regex-syntax v0.8.11
   Compiling cfg_aliases v0.2.1
   Compiling litrs v1.0.0
   Compiling toml_writer v1.1.1+spec-1.1.0
   Compiling anyhow v1.0.103
   Compiling camino v1.2.4
   Compiling hyper v1.10.1
   Compiling clap_lex v1.1.0
   Compiling ipnet v2.12.0
   Compiling crossbeam-utils v0.8.21
   Compiling clap_builder v4.6.0
   Compiling document-features v0.2.12
   Compiling regex-automata v0.4.14
   Compiling hyper-util v0.1.20
   Compiling schemars_derive v1.2.1
   Compiling nix v0.31.3
   Compiling darling v0.21.3
   Compiling digest v0.10.7
   Compiling derive_more v2.1.1
   Compiling idna v1.1.0
   Compiling tower v0.5.3
   Compiling block-buffer v0.12.1
   Compiling crypto-common v0.2.2
   Compiling ppv-lite86 v0.2.21
   Compiling clap_derive v4.6.1
   Compiling rand_core v0.9.5
   Compiling ahash v0.8.12
   Compiling line-clipping v0.3.7
   Compiling dyn-clone v1.0.20
   Compiling rustix v0.38.44
   Compiling lazy_static v1.5.0
   Compiling bitflags v1.3.2
   Compiling twox-hash v2.1.2
   Compiling const-oid v0.10.2
   Compiling ruzstd v0.8.3
   Compiling digest v0.11.3
   Compiling nix v0.26.4
   Compiling schemars v1.2.1
   Compiling clap v4.6.1
   Compiling ratatui-widgets v0.3.2
   Compiling rand_chacha v0.9.0
   Compiling regex v1.12.4
   Compiling url v2.5.8
   Compiling libudev v0.3.0
hrtimer: interrupt took 38204840 ns
   Compiling crossterm v0.29.0
   Compiling enumset_derive v0.15.0
   Compiling num-rational v0.4.2
   Compiling num-iter v0.1.45
   Compiling unescaper v0.1.8
   Compiling enum-map-derive v0.17.0
   Compiling num-complex v0.4.6
   Compiling cargo-platform v0.3.3
   Compiling toml_datetime v1.1.1+spec-1.1.0
   Compiling semver v1.0.28
   Compiling linux-raw-sys v0.4.15
   Compiling http-range-header v0.4.2
   Compiling openssl-probe v0.2.1
   Compiling crc-catalog v2.5.0
   Compiling portable-atomic v1.13.1
   Compiling object v0.39.1
   Compiling rust_decimal v1.42.1
   Compiling crc v3.4.0
   Compiling rustls-native-certs v0.8.4
   Compiling tower-http v0.6.11
   Compiling cargo_metadata v0.23.1
   Compiling toml v1.1.2+spec-1.1.0
   Compiling num v0.4.3
   Compiling enum-map v2.7.3
   Compiling enumset v1.1.13
   Compiling crossbeam-channel v0.5.15
   Compiling serialport v4.9.0
   Compiling ratatui-crossterm v0.1.2
   Compiling ratatui-macros v0.7.2
   Compiling env_filter v2.0.0
   Compiling rand v0.9.4
   Compiling sha1 v0.10.6
   Compiling futures-executor v0.3.32
   Compiling lzma-sys v0.1.20
   Compiling network-interface v2.0.5
   Compiling cursive-macros v0.1.0
   Compiling byteorder v1.5.0
   Compiling iana-time-zone v0.1.65
   Compiling xi-unicode v0.3.0
   Compiling tftpd v0.5.3
   Compiling cpp_demangle v0.5.1
   Compiling data-encoding v2.11.0
   Compiling utf-8 v0.7.6
   Compiling arrayvec v0.7.7
   Compiling getrandom v0.4.3
   Compiling bitmaps v3.2.1
   Compiling cursive_core v0.4.7
   Compiling chrono v0.4.45
   Compiling mio-serial v5.0.7
   Compiling futures v0.3.32
   Compiling rustls-webpki v0.103.13
   Compiling tungstenite v0.28.0
   Compiling ax-cpumask v0.3.5 (/work/tgoskits/components/cpumask)
   Compiling env_logger v0.11.11
   Compiling ratatui v0.30.2
   Compiling crossterm v0.28.1
   Compiling sha1 v0.11.0
   Compiling axum-core v0.5.6
   Compiling serde_urlencoded v0.7.1
   Compiling ureq-proto v0.6.0
   Compiling xattr v1.6.1
   Compiling webpki-roots v1.0.8
   Compiling console v0.16.4
   Compiling toml_datetime v0.7.5+spec-1.1.0
   Compiling serde_path_to_error v0.1.20
   Compiling filetime v0.2.29
   Compiling encoding_rs v0.8.35
   Compiling hex v0.4.3
   Compiling colored v3.1.1
   Compiling object v0.38.1
   Compiling matchit v0.8.4
   Compiling md5 v0.8.0
   Compiling futures-timer v3.0.4
   Compiling unicode-width v0.1.14
   Compiling utf8-width v0.1.8
   Compiling utf8-zero v0.8.1
   Compiling vm-fdt v0.3.0
   Compiling winnow v0.7.15
   Compiling device_tree v1.1.0
   Compiling unit-prefix v0.5.2
   Compiling ax-memory-addr v0.6.9 (/work/tgoskits/memory/memory_addr)
   Compiling indicatif v0.18.6
   Compiling axvm-types v0.7.0 (/work/tgoskits/virtualization/axvm-types)
   Compiling fitimage v0.1.5
   Compiling tokio-rustls v0.26.4
   Compiling hyper-rustls v0.27.9
   Compiling rustls-platform-verifier v0.7.0
   Compiling reqwest v0.13.4
   Compiling ureq v3.3.0
   Compiling uboot-shell v0.2.6
   Compiling byte-unit v5.2.5
   Compiling toml v0.9.12+spec-1.1.0
   Compiling cursive v0.21.1
   Compiling axum v0.8.9
   Compiling tar v0.4.46
   Compiling jkconfig v0.2.5
   Compiling tokio-tungstenite v0.28.0
   Compiling tokio-serial v5.5.0
   Compiling lzma-rs v0.3.0
   Compiling sha2 v0.11.0
   Compiling sharded-slab v0.1.7
   Compiling httpboot-protocol v0.1.1
   Compiling serde_repr v0.1.20
   Compiling async-trait v0.1.89
   Compiling tracing-log v0.2.0
   Compiling memmap2 v0.9.11
   Compiling thread_local v1.1.9
   Compiling rustc-demangle v0.1.27
   Compiling typed-arena v2.0.2
   Compiling fallible-iterator v0.3.0
   Compiling same-file v1.0.6
   Compiling gimli v0.33.0
   Compiling nu-ansi-term v0.50.3
   Compiling fastrand v2.4.1
   Compiling walkdir v2.5.0
   Compiling tempfile v3.27.0
   Compiling tracing-subscriber v0.3.23
   Compiling axvmconfig v0.8.1 (/work/tgoskits/virtualization/axvmconfig)
   Compiling jkconfig v0.1.8
   Compiling xz2 v0.1.7
   Compiling ostool v0.24.0
   Compiling sha2 v0.10.9
   Compiling raw-cpuid v11.6.0
   Compiling addr2line v0.26.1
   Compiling axbuild v0.4.20 (/work/tgoskits/scripts/axbuild)
   Compiling tg-xtask v0.5.11 (/work/tgoskits/xtask)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 64m 45s
----- build arceos-helloworld (timed, arch=loongarch64) -----
BUILDSTORM_BEGIN mode=multi
   Compiling ax-cpumask v0.3.5 (/work/tgoskits/components/cpumask)
   Compiling ax-memory-addr v0.6.9 (/work/tgoskits/memory/memory_addr)
   Compiling axvm-types v0.7.0 (/work/tgoskits/virtualization/axvm-types)
   Compiling axvmconfig v0.8.1 (/work/tgoskits/virtualization/axvmconfig)
   Compiling axbuild v0.4.20 (/work/tgoskits/scripts/axbuild)
   Compiling tg-xtask v0.5.11 (/work/tgoskits/xtask)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4m 47s
     Running `target/debug/tg-xtask arceos build -p arceos-helloworld --arch loongarch64`
[1970-01-01T01:11:51Z INFO  axbuild::context] Workspace root: /work/tgoskits
Using build config: /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-loongarch64-unknown-none-softfloat.toml
[1970-01-01T01:11:55Z INFO  axbuild::build::config_file] Found build config at /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-loongarch64-unknown-none-softfloat.toml
Using build config: /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-loongarch64-unknown-none-softfloat.toml
[1970-01-01T01:11:58Z INFO  axbuild::build::config_file] Found build config at /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-loongarch64-unknown-none-softfloat.toml
[axbuild] cargo build package=arceos-helloworld target=scripts/targets/std/pie/loongarch64-unknown-linux-musl.json config=/work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-loongarch64-unknown-none-softfloat.toml ...
sh -c /work/tgoskits/tmp/axbuild/std/prebuild/prebuild-loongarch64-unknown-linux-musl-bd8e59296c60d6af.sh
AR_loongarch64_unknown_linux_musl=loongarch64-linux-musl-ar
AX_LOG=info
AX_TARGET=loongarch64-unknown-none-softfloat
CARGO_UNSTABLE_JSON_TARGET_SPEC=true
CC_loongarch64_unknown_linux_musl=loongarch64-linux-musl-cc
CFLAGS_loongarch64_unknown_linux_musl=-mabi=lp64s -msoft-float -fno-stack-protector
CXXFLAGS_loongarch64_unknown_linux_musl=-mabi=lp64s -msoft-float -fno-stack-protector
SMP=1
cargo build --config /work/tgoskits/tmp/axbuild/std/config-loongarch64-unknown-linux-musl-dynamic.toml -p arceos-helloworld --target scripts/targets/std/pie/loongarch64-unknown-linux-musl.json -Z unstable-options --target-dir /work/tgoskits/target --features arceos,ax-std/irq,ax-std/paging,ax-std/smp,ax-std/std-compat -Z json-target-spec --release --message-format json-render-diagnostics
   Compiling compiler_builtins v0.1.160 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/compiler-builtins/compiler-builtins)
   Compiling core v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/core)
   Compiling libc v0.2.185
   Compiling std v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/std)
   Compiling proc-macro2 v1.0.106
   Compiling unicode-ident v1.0.24
   Compiling quote v1.0.46
   Compiling thiserror v2.0.18
   Compiling paste v1.0.15
   Compiling heapless v0.9.3
   Compiling unicode-segmentation v1.13.3
   Compiling unicode-xid v0.2.6
   Compiling cfg-if v1.0.4
   Compiling once_cell v1.21.4
   Compiling prettyplease v0.2.37
   Compiling heck v0.5.0
   Compiling autocfg v1.5.1
   Compiling syn v1.0.109
   Compiling convert_case v0.10.0
   Compiling ax-percpu v0.4.14 (/work/tgoskits/components/percpu/percpu)
   Compiling strsim v0.11.1
   Compiling semver v1.0.28
   Compiling libc v0.2.186
   Compiling ident_case v1.0.1
   Compiling num-traits v0.2.19
   Compiling rustversion v1.0.22
   Compiling radium v0.7.0
   Compiling syn v2.0.118
   Compiling lenient_semver_version_builder v0.4.2
   Compiling base64 v0.13.1
   Compiling ax-errno v0.6.1 (/work/tgoskits/components/axerrno)
   Compiling rust_decimal v1.42.1
   Compiling unicode-width v0.1.14
   Compiling anyhow v1.0.103
   Compiling lenient_semver_parser v0.4.2
   Compiling ax-alloc v0.8.12 (/work/tgoskits/os/arceos/modules/axalloc)
   Compiling convert_case v0.8.0
   Compiling ax-driver v0.12.0 (/work/tgoskits/drivers/ax-driver)
   Compiling somehal v0.8.0 (/work/tgoskits/platforms/somehal)
   Compiling lenient_semver v0.4.2
   Compiling axplat-dyn v0.7.12 (/work/tgoskits/platforms/axplat-dyn)
   Compiling ax-hal v0.5.28 (/work/tgoskits/os/arceos/modules/axhal)
   Compiling glob v0.3.3
   Compiling minimal-lexical v0.2.1
   Compiling memchr v2.8.2
   Compiling regex-syntax v0.8.11
   Compiling clang-sys v1.8.1
   Compiling ax-task v0.6.4 (/work/tgoskits/os/arceos/modules/axtask)
   Compiling nom v7.1.3
   Compiling libloading v0.8.9
   Compiling either v1.16.0
   Compiling bindgen v0.72.1
   Compiling itertools v0.13.0
   Compiling ax-runtime v0.10.4 (/work/tgoskits/os/arceos/modules/axruntime)
   Compiling log v0.4.33
   Compiling regex-automata v0.4.14
   Compiling rustc-hash v2.1.2
   Compiling svgbobdoc v0.3.0
   Compiling shlex v1.3.0
   Compiling bitflags v2.13.0
   Compiling cexpr v0.6.0
   Compiling indoc v2.0.7
   Compiling scope-local v0.4.2 (/work/tgoskits/components/scope-local)
   Compiling darling_core v0.23.0
   Compiling regex v1.12.4
   Compiling thiserror-impl v2.0.18
   Compiling async-trait v0.1.89
   Compiling ax-crate-interface v0.5.7 (/work/tgoskits/components/crate_interface)
   Compiling derive_more-impl v2.1.1
   Compiling enum_dispatch v0.3.13
   Compiling strum_macros v0.27.2
   Compiling rdrive-macros v0.4.2 (/work/tgoskits/drivers/rdrive-macros)
   Compiling ax-percpu-macros v0.4.10 (/work/tgoskits/components/percpu/percpu_macros)
   Compiling ptr_meta_derive v0.3.1
   Compiling ax-plat-macros v0.3.9 (/work/tgoskits/platforms/ax-plat-macros)
   Compiling darling_macro v0.23.0
   Compiling uefi-macros v0.19.0
   Compiling someboot v0.3.5 (/work/tgoskits/platforms/someboot)
   Compiling trait-ffi v0.2.11
   Compiling darling v0.23.0
   Compiling somehal-macros v0.1.5 (/work/tgoskits/platforms/somehal-macros)
   Compiling ax-ctor-bare-macros v0.4.8 (/work/tgoskits/components/ctor_bare/ctor_bare_macros)
   Compiling ax-posix-api v0.5.29 (/work/tgoskits/os/arceos/api/arceos_posix_api)
   Compiling rustc-std-workspace-core v1.99.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/rustc-std-workspace-core)
   Compiling alloc v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/alloc)
   Compiling rustc-demangle v0.1.27
   Compiling panic_abort v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/panic_abort)
   Compiling rustc-literal-escaper v0.0.7
   Compiling unwind v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/unwind)
   Compiling rustc-std-workspace-alloc v1.99.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/rustc-std-workspace-alloc)
   Compiling panic_unwind v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/panic_unwind)
   Compiling hashbrown v0.17.1
   Compiling std_detect v0.1.5 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/std_detect)
   Compiling proc_macro v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/src/rust/library/proc_macro)
   Compiling byteorder v1.5.0
   Compiling as-any v0.3.2
   Compiling rdif-def v0.3.0 (/work/tgoskits/drivers/interface/rdif-def)
   Compiling scopeguard v1.2.0
   Compiling stable_deref_trait v1.2.1
   Compiling bit_field v0.10.3
   Compiling lock_api v0.4.14
   Compiling rdif-base v0.8.3 (/work/tgoskits/drivers/interface/rdif-base)
   Compiling hash32 v0.3.1
   Compiling ax-kernel-guard v0.3.11 (/work/tgoskits/components/kernel_guard)
   Compiling ax-kspin v0.3.15 (/work/tgoskits/components/kspin)
   Compiling pci_types v0.10.1
   Compiling derive_more v2.1.1
   Compiling tock-registers v0.10.1
   Compiling spin v0.12.0
   Compiling irq-framework v0.3.0 (/work/tgoskits/components/irq-framework)
   Compiling spinning_top v0.3.0
   Compiling ax-memory-addr v0.6.9 (/work/tgoskits/memory/memory_addr)
   Compiling strum v0.27.2
   Compiling mmio-api v0.2.2 (/work/tgoskits/memory/mmio-api)
   Compiling futures-core v0.3.32
   Compiling rdif-pcie v0.2.5 (/work/tgoskits/drivers/interface/rdif-pcie)
   Compiling rdif-msi v0.2.0 (/work/tgoskits/drivers/interface/rdif-msi)
   Compiling acpi v6.1.1
   Compiling futures-sink v0.3.32
   Compiling rdif-power v0.8.0 (/work/tgoskits/drivers/interface/rdif-power)
   Compiling rdif-clk v0.5.4 (/work/tgoskits/drivers/interface/rdif-clk)
   Compiling rdif-reset v0.1.0 (/work/tgoskits/drivers/interface/rdif-reset)
   Compiling pcie v0.6.7 (/work/tgoskits/drivers/pci/pcie)
   Compiling slab v0.4.12
   Compiling arrayvec v0.7.7
   Compiling pin-project-lite v0.2.17
   Compiling futures-task v0.3.32
   Compiling futures-channel v0.3.32
   Compiling fdt-raw v0.3.0
   Compiling futures-util v0.3.32
   Compiling rdif-intc v0.15.0 (/work/tgoskits/drivers/interface/rdif-intc)
   Compiling tap v1.0.1
   Compiling futures-io v0.3.32
   Compiling wyz v0.5.1
   Compiling funty v2.0.0
   Compiling fdt-edit v0.2.3
   Compiling uguid v2.2.1
   Compiling const-default v1.0.0
   Compiling rdif-pinctrl v0.1.2 (/work/tgoskits/drivers/interface/rdif-pinctrl)
   Compiling num-align v0.1.0
   Compiling const-str v1.1.0
   Compiling bytemuck v1.25.0
   Compiling rdrive v0.23.6 (/work/tgoskits/drivers/rdrive)
   Compiling rgb v0.8.53
   Compiling rlsf v0.2.2
   Compiling bitvec v1.1.1
   Compiling uefi-raw v0.14.0
   Compiling ranges-ext v0.6.4 (/work/tgoskits/memory/ranges-ext)
   Compiling buddy-slab-allocator v0.4.6 (/work/tgoskits/memory/buddy-slab-allocator)
   Compiling futures v0.3.32
   Compiling ax-plat v0.12.0 (/work/tgoskits/platforms/ax-plat)
   Compiling rdif-serial v0.9.0 (/work/tgoskits/drivers/interface/rdif-serial)
   Compiling spinning_top v0.2.5
   Compiling ucs2 v0.3.3
   Compiling loongArch64 v0.2.6
   Compiling mbarrier v0.1.3
   Compiling utf8-width v0.1.8
   Compiling ptr_meta v0.3.1
   Compiling axpanic v0.1.1 (/work/tgoskits/components/axpanic)
   Compiling byte-unit v5.2.5
   Compiling dma-api v0.9.3 (/work/tgoskits/memory/dma-api)
   Compiling some-serial v0.7.0 (/work/tgoskits/drivers/serial/some-serial)
   Compiling kernutil v0.2.2 (/work/tgoskits/components/kernutil)
   Compiling ansi_rgb v0.2.0
   Compiling aml v0.16.4
   Compiling page-table-generic v0.7.4 (/work/tgoskits/memory/page-table-generic)
   Compiling ax-page-table-entry v0.8.10 (/work/tgoskits/memory/page_table_entry)
   Compiling numeric-enum-macro v0.2.0
   Compiling axklib v0.7.5 (/work/tgoskits/components/axklib)
   Compiling ax-page-table-multiarch v0.8.13 (/work/tgoskits/memory/page_table_multiarch)
   Compiling axbacktrace v0.4.5 (/work/tgoskits/components/axbacktrace)
   Compiling fdt-parser v0.4.19
   Compiling ax-cpu v0.8.3 (/work/tgoskits/components/axcpu)
   Compiling ax-memory-set v0.6.12 (/work/tgoskits/memory/memory_set)
   Compiling ax-lazyinit v0.4.8 (/work/tgoskits/components/ax-lazyinit)
   Compiling ax-log v0.5.18 (/work/tgoskits/os/arceos/modules/axlog)
   Compiling chrono v0.4.45
   Compiling uefi v0.37.0
   Compiling linux-raw-sys v0.12.1
   Compiling ax-ctor-bare v0.4.8 (/work/tgoskits/components/ctor_bare/ctor_bare)
   Compiling ax-io v0.6.1 (/work/tgoskits/components/axio)
   Compiling bitmaps v3.2.1
   Compiling axpoll v0.5.1 (/work/tgoskits/components/axpoll)
   Compiling flatten_objects v0.2.4
   Compiling ax-mm v0.5.28 (/work/tgoskits/os/arceos/modules/axmm)
   Compiling ax-sync v0.5.28 (/work/tgoskits/os/arceos/modules/axsync)
   Compiling ax-api v0.7.4 (/work/tgoskits/os/arceos/api/arceos_api)
   Compiling ax-std v0.5.28 (/work/tgoskits/os/arceos/ulib/axstd)
   Compiling arceos-helloworld v0.1.0 (/work/tgoskits/apps/arceos/helloworld)
    Finished `release` profile [optimized] target(s) in 27m 50s
Converting ELF to BIN format...

  elf: /work/tgoskits/target/loongarch64-unknown-linux-musl/release/arceos-helloworld

  bin: /work/tgoskits/target/loongarch64-unknown-linux-musl/release/arceos-helloworld.bin
/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu/lib/rustlib/loongarch64-unknown-linux-gnu/bin/llvm-objcopy --strip-all -O binary /work/tgoskits/target/loongarch64-unknown-linux-musl/release/arceos-helloworld /work/tgoskits/target/loongarch64-unknown-linux-musl/release/arceos-helloworld.bin
[axbuild] cargo build package=arceos-helloworld target=scripts/targets/std/pie/loongarch64-unknown-linux-musl.json config=/work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-loongarch64-unknown-none-softfloat.toml ... done (1688.07s)
[axbuild] cargo build elf=/work/tgoskits/target/loongarch64-unknown-linux-musl/release/arceos-helloworld
[axbuild] cargo build artifact_dir=/work/tgoskits/target/loongarch64-unknown-linux-musl/release
----- boot arceos-helloworld in qemu (untimed, arch=loongarch64) -----
BUILDSTORM_RESULT mode=multi status=OK rc=0 cores=8 elapsed_s=1985.21 artifact=target/loongarch64-unknown-linux-musl/release/arceos-helloworld bytes=1714568 run=OK
#### OS COMP TEST GROUP END buildstorm-glibc ####
LINUX_BASELINE_RESULT status=0 start_uptime=71.25 end_uptime=6077.93
reboot: Power down