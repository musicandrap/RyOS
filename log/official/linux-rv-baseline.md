qemu-system-riscv64 -machine virt -kernel kernel-rv -m 16G -nographic -smp 8 -bios default -drive file=sdcard-rv.img,if=none,format=raw,id=x0 -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot -device virtio-net-device,netdev=net -netdev user,id=net -rtc base=utc 

OpenSBI v1.5.1
   ____                    _____ ____ _____
  / __ \                  / ____|  _ \_   _|
 | |  | |_ __   ___ _ __ | (___ | |_) || |
 | |  | | '_ \ / _ \ '_ \ \___ \|  _ < | |
 | |__| | |_) |  __/ | | |____) | |_) || |_
  \____/| .__/ \___|_| |_|_____/|____/_____|
        | |
        |_|

Platform Name             : riscv-virtio,qemu
Platform Features         : medeleg
Platform HART Count       : 8
Platform IPI Device       : aclint-mswi
Platform Timer Device     : aclint-mtimer @ 10000000Hz
Platform Console Device   : uart8250
Platform HSM Device       : ---
Platform PMU Device       : ---
Platform Reboot Device    : syscon-reboot
Platform Shutdown Device  : syscon-poweroff
Platform Suspend Device   : ---
Platform CPPC Device      : ---
Firmware Base             : 0x80000000
Firmware Size             : 399 KB
Firmware RW Offset        : 0x40000
Firmware RW Size          : 143 KB
Firmware Heap Offset      : 0x57000
Firmware Heap Size        : 51 KB (total), 3 KB (reserved), 11 KB (used), 36 KB (free)
Firmware Scratch Size     : 4096 B (total), 416 B (used), 3680 B (free)
Runtime SBI Version       : 2.0

Domain0 Name              : root
Domain0 Boot HART         : 3
Domain0 HARTs             : 0*,1*,2*,3*,4*,5*,6*,7*
Domain0 Region00          : 0x0000000000100000-0x0000000000100fff M: (I,R,W) S/U: (R,W)
Domain0 Region01          : 0x0000000010000000-0x0000000010000fff M: (I,R,W) S/U: (R,W)
Domain0 Region02          : 0x0000000002000000-0x000000000200ffff M: (I,R,W) S/U: ()
Domain0 Region03          : 0x0000000080000000-0x000000008003ffff M: (R,X) S/U: ()
Domain0 Region04          : 0x0000000080040000-0x000000008007ffff M: (R,W) S/U: ()
Domain0 Region05          : 0x000000000c400000-0x000000000c5fffff M: (I,R,W) S/U: (R,W)
Domain0 Region06          : 0x000000000c000000-0x000000000c3fffff M: (I,R,W) S/U: (R,W)
Domain0 Region07          : 0x0000000000000000-0xffffffffffffffff M: () S/U: (R,W,X)
Domain0 Next Address      : 0x0000000080200000
Domain0 Next Arg1         : 0x000000047fe00000
Domain0 Next Mode         : S-mode
Domain0 SysReset          : yes
Domain0 SysSuspend        : yes

Boot HART ID              : 3
Boot HART Domain          : root
Boot HART Priv Version    : v1.12
Boot HART Base ISA        : rv64imafdch
Boot HART ISA Extensions  : sstc,zicntr,zihpm,zicboz,zicbom,sdtrig,svadu
Boot HART PMP Count       : 16
Boot HART PMP Granularity : 2 bits
Boot HART PMP Address Bits: 54
Boot HART MHPM Info       : 16 (0x0007fff8)
Boot HART Debug Triggers  : 2 triggers
Boot HART MIDELEG         : 0x0000000000001666
Boot HART MEDELEG         : 0x0000000000f0b509
Linux version 6.12.96-grader-baseline (root@6fd0c61ac193) (riscv64-linux-musl-gcc (GCC) 11.2.1 20211120, GNU ld (GNU Binutils) 2.37) #1 SMP Sat Jul 25 12:31:21 Aisa 2026
random: crng init done
Machine model: riscv-virtio,qemu
Forcing kernel command line to: console=ttyS0,115200 earlycon rdinit=/bin/init-console panic=-1
SBI specification v2.0 detected
SBI implementation ID=0x1 Version=0x10005
SBI TIME extension detected
SBI IPI extension detected
SBI RFENCE extension detected
SBI SRST extension detected
SBI DBCN extension detected
earlycon: ns16550a0 at MMIO 0x0000000010000000 (options '')
printk: legacy bootconsole [ns16550a0] enabled
efi: UEFI not found.
OF: reserved mem: 0x0000000080040000..0x000000008007ffff (256 KiB) nomap non-reusable mmode_resv1@80040000
OF: reserved mem: 0x0000000080000000..0x000000008003ffff (256 KiB) nomap non-reusable mmode_resv0@80000000
Zone ranges:
  DMA32    [mem 0x0000000080000000-0x00000000ffffffff]
  Normal   [mem 0x0000000100000000-0x000000047fffffff]
Movable zone start for each node
Early memory node ranges
  node   0: [mem 0x0000000080000000-0x000000008007ffff]
  node   0: [mem 0x0000000080080000-0x000000047fffffff]
Initmem setup node 0 [mem 0x0000000080000000-0x000000047fffffff]
SBI HSM extension detected
riscv: base ISA extensions acdfhim
riscv: ELF capabilities acdfim
percpu: Embedded 15 pages/cpu s32600 r0 d28840 u61440
Kernel command line: console=ttyS0,115200 earlycon rdinit=/bin/init-console panic=-1
Dentry cache hash table entries: 2097152 (order: 12, 16777216 bytes, linear)
Inode-cache hash table entries: 1048576 (order: 11, 8388608 bytes, linear)
Built 1 zonelists, mobility grouping on.  Total pages: 4194304
mem auto-init: stack:off, heap alloc:off, heap free:off
software IO TLB: area num 8.
software IO TLB: mapped [mem 0x00000000fbfff000-0x00000000fffff000] (64MB)
SLUB: HWalign=64, Order=0-1, MinObjects=0, CPUs=8, Nodes=1
rcu: Hierarchical RCU implementation.
rcu: RCU calculated value of scheduler-enlistment delay is 25 jiffies.
NR_IRQS: 64, nr_irqs: 64, preallocated irqs: 0
riscv-intc: 64 local interrupts mapped
riscv: providing IPIs using SBI IPI extension
rcu: srcu_init: Setting srcu_struct sizes based on contention.
clocksource: riscv_clocksource: mask: 0xffffffffffffffff max_cycles: 0x24e6a1710, max_idle_ns: 440795202120 ns
sched_clock: 64 bits at 10MHz, resolution 100ns, wraps every 4398046511100ns
riscv-timer: Timer interrupt in S-mode is available via sstc extension
Calibrating delay loop (skipped), value calculated using timer frequency.. 20.00 BogoMIPS (lpj=40000)
pid_max: default: 32768 minimum: 301
Mount-cache hash table entries: 32768 (order: 6, 262144 bytes, linear)
Mountpoint-cache hash table entries: 32768 (order: 6, 262144 bytes, linear)
ASID allocator using 16 bits (65536 entries)
rcu: Hierarchical SRCU implementation.
rcu: 	Max phase no-delay instances is 1000.
Timer migration: 1 hierarchy levels; 8 children per group; 1 crossnode level
EFI services will not be available.
smp: Bringing up secondary CPUs ...
smp: Brought up 1 node, 8 CPUs
Memory: 16431212K/16777216K available (2743K kernel code, 657K rwdata, 509K rodata, 17620K init, 280K bss, 343168K reserved, 0K cma-reserved)
devtmpfs: initialized
clocksource: jiffies: mask: 0xffffffff max_cycles: 0xffffffff, max_idle_ns: 7645041785100000 ns
futex hash table entries: 2048 (order: 5, 131072 bytes, linear)
NET: Registered PF_NETLINK/PF_ROUTE protocol family
DMA: preallocated 2048 KiB GFP_KERNEL pool for atomic allocations
DMA: preallocated 2048 KiB GFP_KERNEL|GFP_DMA32 pool for atomic allocations
cpu6: Ratio of byte access time to unaligned word access is 6.96, unaligned accesses are fast
cpu4: Ratio of byte access time to unaligned word access is 6.96, unaligned accesses are fast
cpu1: Ratio of byte access time to unaligned word access is 7.24, unaligned accesses are fast
cpu7: Ratio of byte access time to unaligned word access is 7.24, unaligned accesses are fast
cpu5: Ratio of byte access time to unaligned word access is 7.03, unaligned accesses are fast
cpu2: Ratio of byte access time to unaligned word access is 6.96, unaligned accesses are fast
cpu3: Ratio of byte access time to unaligned word access is 6.67, unaligned accesses are fast
cpu0: Ratio of byte access time to unaligned word access is 7.20, unaligned accesses are fast
pps_core: LinuxPPS API ver. 1 registered
pps_core: Software ver. 5.3.6 - Copyright 2005-2007 Rodolfo Giometti 
PTP clock support registered
clocksource: Switched to clocksource riscv_clocksource
NET: Registered PF_INET protocol family
IP idents hash table entries: 262144 (order: 9, 2097152 bytes, linear)
tcp_listen_portaddr_hash hash table entries: 8192 (order: 5, 131072 bytes, linear)
Table-perturb hash table entries: 65536 (order: 6, 262144 bytes, linear)
TCP established hash table entries: 131072 (order: 8, 1048576 bytes, linear)
TCP bind hash table entries: 65536 (order: 9, 2097152 bytes, linear)
TCP: Hash tables configured (established 131072 bind 65536)
UDP hash table entries: 8192 (order: 6, 262144 bytes, linear)
UDP-Lite hash table entries: 8192 (order: 6, 262144 bytes, linear)
NET: Registered PF_UNIX/PF_LOCAL protocol family
workingset: timestamp_bits=62 max_order=22 bucket_order=0
io scheduler mq-deadline registered
io scheduler kyber registered
riscv-plic: plic@c000000: mapped 95 interrupts with 8 handlers for 16 contexts.
Serial: 8250/16550 driver, 4 ports, IRQ sharing disabled
printk: legacy console [ttyS0] disabled
10000000.serial: ttyS0 at MMIO 0x10000000 (irq = 12, base_baud = 230400) is a 16550A
printk: legacy console [ttyS0] enabled
printk: legacy console [ttyS0] enabled
printk: legacy bootconsole [ns16550a0] disabled
printk: legacy bootconsole [ns16550a0] disabled
virtio_blk virtio1: 1/0/0 default/read/poll queues
virtio_blk virtio1: [vda] 29360128 512-byte logical blocks (15.0 GB/14.0 GiB)
goldfish_rtc 101000.rtc: registered as rtc0
goldfish_rtc 101000.rtc: setting system clock to 2026-07-25T12:32:59 UTC (1784982779)
NET: Registered PF_INET6 protocol family
Segment Routing with IPv6
In-situ OAM (IOAM) with IPv6
sit: IPv6, IPv4 and MPLS over IPv4 tunneling driver
NET: Registered PF_PACKET protocol family
clk: Disabling unused clocks
Warning: unable to open an initial console.
Freeing unused kernel image (initmem) memory: 17620K
Kernel memory protection not selected by kernel config.
Run /bin/init-console as init process
LINUX_BASELINE_BOOT arch=riscv64 cpus=8 uptime=1.36
EXT4-fs (vda): mounted filesystem 4457e1a8-b9de-4d5b-87aa-ab9c6638f105 r/w with ordered data mode. Quota mode: disabled.
#### OS COMP TEST GROUP START cagent-glibc ####
Simple LLM Server listening on http://127.0.0.1:8080
API endpoint: http://127.0.0.1:8080/v1/chat/completions
Press Ctrl+C to stop

/tmp/cagent_testcode.sh: line 125: wait: ` 122 123 124 125 129 131 133 135 137 140': not a pid or valid job spec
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

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

Request: POST /v1/chat/completions HTTP/1.1

testcase cagent factorial success 506
testcase cagent fs-create success 493
testcase cagent fs-usage success 455
testcase cagent date success 524
testcase cagent cpu success 550
Request: POST /v1/chat/completions HTTP/1.1

testcase cagent kernel success 524
testcase cagent fs-readwrite success 562
testcase cagent network success 570
testcase cagent fs-search success 555
testcase cagent fs-directory success 596

Shutting down server...
#### OS COMP TEST GROUP END cagent-glibc ####
#### OS COMP TEST GROUP START buildstorm-glibc ####
rustc 1.98.0-nightly (57d06900f 2026-05-27)
cargo 1.98.0-nightly (fbb61be30 2026-05-26)
TOOLCHAIN_RESULT status=OK
MINIBUILD_RESULT status=OK
----- pre-build tg-xtask (untimed) -----
   Compiling unicode-ident v1.0.24
   Compiling proc-macro2 v1.0.106
   Compiling quote v1.0.46
   Compiling libc v0.2.186
   Compiling cfg-if v1.0.4
   Compiling log v0.4.33
   Compiling find-msvc-tools v0.1.9
   Compiling shlex v2.0.1
   Compiling itoa v1.0.18
   Compiling pkg-config v0.3.33
   Compiling smallvec v1.15.2
   Compiling memchr v2.8.2
   Compiling serde_core v1.0.228
   Compiling scopeguard v1.2.0
   Compiling bitflags v2.13.0
   Compiling futures-core v0.3.32
   Compiling parking_lot_core v0.9.12
   Compiling lock_api v0.4.14
   Compiling pin-project-lite v0.2.17
   Compiling once_cell v1.21.4
   Compiling bytes v1.12.0
   Compiling thiserror v2.0.18
   Compiling allocator-api2 v0.2.21
   Compiling syn v2.0.118
   Compiling foldhash v0.2.0
   Compiling equivalent v1.0.2
   Compiling ident_case v1.0.1
   Compiling futures-sink v0.3.32
   Compiling version_check v0.9.5
   Compiling stable_deref_trait v1.2.1
   Compiling hashbrown v0.17.1
   Compiling typenum v1.20.1
   Compiling jobserver v0.1.34
   Compiling http v1.4.2
   Compiling futures-io v0.3.32
   Compiling cc v1.2.65
   Compiling fnv v1.0.7
   Compiling unicode-segmentation v1.13.3
   Compiling slab v0.4.12
   Compiling errno v0.3.14
   Compiling mio v1.2.1
   Compiling signal-hook-registry v1.4.8
   Compiling socket2 v0.6.4
   Compiling autocfg v1.5.1
   Compiling parking_lot v0.12.5
   Compiling cmake v0.1.58
   Compiling num-traits v0.2.19
   Compiling futures-channel v0.3.32
   Compiling tracing-core v0.1.36
   Compiling fs_extra v1.3.0
   Compiling serde v1.0.228
   Compiling dunce v1.0.5
   Compiling rustversion v1.0.22
   Compiling strsim v0.11.1
   Compiling zmij v1.0.21
   Compiling serde_json v1.0.150
   Compiling httparse v1.10.1
   Compiling futures-task v0.3.32
   Compiling heck v0.5.0
   Compiling ryu v1.0.23
   Compiling unicode-width v0.2.2
   Compiling zeroize v1.9.0
   Compiling zerocopy v0.8.52
   Compiling getrandom v0.3.4
   Compiling aws-lc-sys v0.42.0
   Compiling ring v0.17.14
   Compiling aws-lc-rs v1.17.1
   Compiling castaway v0.2.4
   Compiling signal-hook v0.3.18
   Compiling writeable v0.6.3
   Compiling litemap v0.8.2
   Compiling percent-encoding v2.3.2
   Compiling static_assertions v1.1.0
   Compiling compact_str v0.9.1
   Compiling rustls-pki-types v1.15.0
   Compiling http-body v1.0.1
   Compiling generic-array v0.14.7
   Compiling icu_properties_data v2.2.0
   Compiling icu_normalizer_data v2.2.0
   Compiling vcpkg v0.2.15
   Compiling rustix v1.1.4
   Compiling utf8_iter v1.0.4
   Compiling getrandom v0.2.17
   Compiling synstructure v0.13.2
   Compiling darling_core v0.23.0
   Compiling tower-service v0.3.3
   Compiling untrusted v0.9.0
   Compiling linux-raw-sys v0.12.1
   Compiling libz-sys v1.1.29
   Compiling crc32fast v1.5.0
   Compiling utf8parse v0.2.2
   Compiling either v1.16.0
   Compiling anstyle-parse v1.0.0
   Compiling itertools v0.14.0
   Compiling signal-hook-mio v0.2.5
   Compiling indexmap v2.14.0
   Compiling hashbrown v0.16.1
   Compiling simd-adler32 v0.3.9
   Compiling atomic-waker v1.1.2
   Compiling try-lock v0.2.5
   Compiling rustls v0.23.41
   Compiling httpdate v1.0.3
   Compiling anstyle v1.0.14
   Compiling instability v0.3.12
   Compiling is_terminal_polyfill v1.70.2
   Compiling anstyle-query v1.1.5
   Compiling adler2 v2.0.1
   Compiling colorchoice v1.0.5
   Compiling base64 v0.22.1
   Compiling anstream v1.0.0
   Compiling thiserror-impl v2.0.18
   Compiling zerofrom-derive v0.1.7
   Compiling yoke-derive v0.8.2
   Compiling tokio-macros v2.7.0
   Compiling zerovec-derive v0.11.3
   Compiling displaydoc v0.2.6
   Compiling futures-macro v0.3.32
   Compiling tokio v1.52.3
   Compiling serde_derive v1.0.228
   Compiling tracing-attributes v0.1.31
   Compiling darling_macro v0.23.0
   Compiling futures-util v0.3.32
   Compiling strum_macros v0.28.0
   Compiling darling v0.23.0
   Compiling kasuari v0.4.12
   Compiling zerofrom v0.1.8
   Compiling yoke v0.8.3
   Compiling zerovec v0.11.6
   Compiling zerotrie v0.2.4
   Compiling tinystr v0.8.3
   Compiling potential_utf v0.1.5
   Compiling icu_locale_core v2.2.0
   Compiling icu_collections v2.2.0
   Compiling tracing v0.1.44
   Compiling miniz_oxide v0.8.9
   Compiling want v0.3.1
   Compiling unicode-truncate v2.0.1
   Compiling icu_provider v2.2.0
   Compiling strum v0.28.0
   Compiling icu_properties v2.2.0
   Compiling icu_normalizer v2.2.0
   Compiling darling_core v0.21.3
   Compiling form_urlencoded v1.2.2
   Compiling hybrid-array v0.4.13
   Compiling convert_case v0.10.0
   Compiling lru v0.18.0
   Compiling libudev-sys v0.1.4
   Compiling sync_wrapper v1.0.2
   Compiling ref-cast v1.0.25
   Compiling subtle v2.6.1
   Compiling winnow v1.0.3
   Compiling critical-section v1.2.0
   Compiling num_threads v0.1.7
   Compiling time-core v0.1.9
   Compiling indoc v2.0.7
   Compiling tower-layer v0.3.3
   Compiling tokio-util v0.7.18
   Compiling num-conv v0.2.2
   Compiling powerfmt v0.2.0
   Compiling mime v0.3.17
   Compiling deranged v0.5.8
   Compiling unicase v2.9.0
   Compiling mime_guess v2.0.5
   Compiling toml_parser v1.1.2+spec-1.1.0
   Compiling h2 v0.4.15
   Compiling idna_adapter v1.2.2
   Compiling ratatui-core v0.1.2
   Compiling derive_more-impl v2.1.1
   Compiling flate2 v1.1.9
   Compiling time v0.3.53
   Compiling ref-cast-impl v1.0.25
   Compiling block-buffer v0.10.4
   Compiling crypto-common v0.1.7
   Compiling serde_derive_internals v0.29.1
   Compiling http-body-util v0.1.3
   Compiling darling_macro v0.21.3
   Compiling num-integer v0.1.46
   Compiling serde_spanned v1.1.1
   Compiling aho-corasick v1.1.4
   Compiling cfg_aliases v0.2.1
   Compiling anyhow v1.0.103
   Compiling regex-syntax v0.8.11
   Compiling crossbeam-utils v0.8.21
   Compiling ipnet v2.12.0
   Compiling litrs v1.0.0
   Compiling jiff v0.2.31
   Compiling camino v1.2.4
   Compiling clap_lex v1.1.0
   Compiling toml_writer v1.1.1+spec-1.1.0
   Compiling clap_builder v4.6.0
   Compiling document-features v0.2.12
   Compiling schemars_derive v1.2.1
   Compiling hyper v1.10.1
   Compiling nix v0.31.3
   Compiling regex-automata v0.4.14
   Compiling hyper-util v0.1.20
   Compiling darling v0.21.3
   Compiling digest v0.10.7
   Compiling derive_more v2.1.1
   Compiling idna v1.1.0
   Compiling tower v0.5.3
   Compiling crypto-common v0.2.2
   Compiling block-buffer v0.12.1
   Compiling ppv-lite86 v0.2.21
   Compiling clap_derive v4.6.1
   Compiling rand_core v0.9.5
   Compiling ahash v0.8.12
   Compiling line-clipping v0.3.7
   Compiling twox-hash v2.1.2
   Compiling const-oid v0.10.2
   Compiling rustix v0.38.44
   Compiling dyn-clone v1.0.20
   Compiling lazy_static v1.5.0
   Compiling bitflags v1.3.2
   Compiling nix v0.26.4
   Compiling schemars v1.2.1
   Compiling digest v0.11.3
   Compiling ruzstd v0.8.3
   Compiling ratatui-widgets v0.3.2
   Compiling clap v4.6.1
   Compiling rand_chacha v0.9.0
   Compiling regex v1.12.4
   Compiling url v2.5.8
   Compiling libudev v0.3.0
   Compiling crossterm v0.29.0
   Compiling enumset_derive v0.15.0
   Compiling num-rational v0.4.2
   Compiling num-iter v0.1.45
   Compiling unescaper v0.1.8
   Compiling enum-map-derive v0.17.0
   Compiling num-complex v0.4.6
   Compiling toml_datetime v1.1.1+spec-1.1.0
   Compiling semver v1.0.28
   Compiling cargo-platform v0.3.3
   Compiling portable-atomic v1.13.1
   Compiling crc-catalog v2.5.0
   Compiling http-range-header v0.4.2
   Compiling object v0.39.1
   Compiling rust_decimal v1.42.1
   Compiling linux-raw-sys v0.4.15
   Compiling openssl-probe v0.2.1
   Compiling tower-http v0.6.11
   Compiling rustls-native-certs v0.8.4
   Compiling crc v3.4.0
   Compiling enumset v1.1.13
   Compiling cargo_metadata v0.23.1
   Compiling num v0.4.3
   Compiling enum-map v2.7.3
   Compiling toml v1.1.2+spec-1.1.0
   Compiling ratatui-crossterm v0.1.2
   Compiling serialport v4.9.0
   Compiling crossbeam-channel v0.5.15
   Compiling ratatui-macros v0.7.2
   Compiling env_filter v2.0.0
   Compiling rand v0.9.4
   Compiling sha1 v0.10.6
   Compiling futures-executor v0.3.32
   Compiling lzma-sys v0.1.20
   Compiling network-interface v2.0.5
   Compiling cursive-macros v0.1.0
   Compiling tftpd v0.5.3
   Compiling data-encoding v2.11.0
   Compiling byteorder v1.5.0
   Compiling iana-time-zone v0.1.65
   Compiling bitmaps v3.2.1
   Compiling getrandom v0.4.3
   Compiling arrayvec v0.7.7
   Compiling cpp_demangle v0.5.1
   Compiling utf-8 v0.7.6
   Compiling xi-unicode v0.3.0
   Compiling cursive_core v0.4.7
   Compiling tungstenite v0.28.0
   Compiling ax-cpumask v0.3.5 (/work/tgoskits/components/cpumask)
   Compiling chrono v0.4.45
   Compiling futures v0.3.32
   Compiling mio-serial v5.0.7
   Compiling env_logger v0.11.11
   Compiling crossterm v0.28.1
   Compiling ratatui v0.30.2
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
   Compiling futures-timer v3.0.4
   Compiling object v0.38.1
   Compiling hex v0.4.3
   Compiling winnow v0.7.15
   Compiling matchit v0.8.4
   Compiling ax-memory-addr v0.6.9 (/work/tgoskits/memory/memory_addr)
   Compiling colored v3.1.1
   Compiling utf8-zero v0.8.1
   Compiling utf8-width v0.1.8
   Compiling md5 v0.8.0
   Compiling rustls-webpki v0.103.13
   Compiling unit-prefix v0.5.2
   Compiling vm-fdt v0.3.0
   Compiling unicode-width v0.1.14
   Compiling device_tree v1.1.0
   Compiling fitimage v0.1.5
   Compiling cursive v0.21.1
   Compiling toml v0.9.12+spec-1.1.0
   Compiling indicatif v0.18.6
   Compiling uboot-shell v0.2.6
   Compiling byte-unit v5.2.5
   Compiling axvm-types v0.7.0 (/work/tgoskits/virtualization/axvm-types)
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
   Compiling tokio-rustls v0.26.4
   Compiling rustls-platform-verifier v0.7.0
   Compiling ureq v3.3.0
   Compiling hyper-rustls v0.27.9
   Compiling async-trait v0.1.89
   Compiling reqwest v0.13.4
   Compiling tracing-log v0.2.0
   Compiling memmap2 v0.9.11
   Compiling thread_local v1.1.9
   Compiling rustc-demangle v0.1.27
   Compiling same-file v1.0.6
   Compiling nu-ansi-term v0.50.3
   Compiling fastrand v2.4.1
   Compiling fallible-iterator v0.3.0
   Compiling typed-arena v2.0.2
   Compiling gimli v0.33.0
   Compiling tracing-subscriber v0.3.23
   Compiling tempfile v3.27.0
   Compiling jkconfig v0.1.8
   Compiling ostool v0.24.0
   Compiling walkdir v2.5.0
   Compiling axvmconfig v0.8.1 (/work/tgoskits/virtualization/axvmconfig)
   Compiling xz2 v0.1.7
   Compiling addr2line v0.26.1
   Compiling sha2 v0.10.9
   Compiling raw-cpuid v11.6.0
   Compiling axbuild v0.4.20 (/work/tgoskits/scripts/axbuild)
   Compiling tg-xtask v0.5.11 (/work/tgoskits/xtask)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 58m 27s
----- build arceos-helloworld (timed, arch=riscv64) -----
BUILDSTORM_BEGIN mode=multi
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 12.48s
     Running `target/debug/tg-xtask arceos build -p arceos-helloworld --arch riscv64`
[2026-07-25T13:34:02Z INFO  axbuild::context] Workspace root: /work/tgoskits
Using build config: /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-riscv64gc-unknown-none-elf.toml
[2026-07-25T13:34:06Z INFO  axbuild::build::config_file] Found build config at /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-riscv64gc-unknown-none-elf.toml
Using build config: /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-riscv64gc-unknown-none-elf.toml
[2026-07-25T13:34:09Z INFO  axbuild::build::config_file] Found build config at /work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-riscv64gc-unknown-none-elf.toml
[axbuild] cargo build package=arceos-helloworld target=scripts/targets/std/pie/riscv64gc-unknown-linux-musl.json config=/work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-riscv64gc-unknown-none-elf.toml ...
sh -c /work/tgoskits/tmp/axbuild/std/prebuild/prebuild-riscv64gc-unknown-linux-musl-5d5e8c438d29430d.sh
AR_riscv64gc_unknown_linux_musl=riscv64-linux-musl-ar
AX_LOG=warn
AX_TARGET=riscv64gc-unknown-none-elf
CARGO_UNSTABLE_JSON_TARGET_SPEC=true
CC_riscv64gc_unknown_linux_musl=riscv64-linux-musl-cc
CFLAGS_riscv64gc_unknown_linux_musl=-march=rv64gc -mabi=lp64d -mcmodel=medany -fno-stack-protector
CXXFLAGS_riscv64gc_unknown_linux_musl=-march=rv64gc -mabi=lp64d -mcmodel=medany -fno-stack-protector
SMP=1
cargo build --config /work/tgoskits/tmp/axbuild/std/config-riscv64gc-unknown-linux-musl-dynamic.toml -p arceos-helloworld --target scripts/targets/std/pie/riscv64gc-unknown-linux-musl.json -Z unstable-options --target-dir /work/tgoskits/target --features arceos,ax-std/irq,ax-std/paging,ax-std/smp,ax-std/std-compat -Z json-target-spec --release --message-format json-render-diagnostics
   Compiling compiler_builtins v0.1.160 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/compiler-builtins/compiler-builtins)
   Compiling core v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/core)
   Compiling libc v0.2.185
   Compiling std v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/std)
   Compiling proc-macro2 v1.0.106
   Compiling unicode-ident v1.0.24
   Compiling quote v1.0.46
   Compiling thiserror v2.0.18
   Compiling paste v1.0.15
   Compiling heapless v0.9.3
   Compiling unicode-segmentation v1.13.3
   Compiling cfg-if v1.0.4
   Compiling unicode-xid v0.2.6
   Compiling once_cell v1.21.4
   Compiling prettyplease v0.2.37
   Compiling heck v0.5.0
   Compiling autocfg v1.5.1
   Compiling ax-percpu v0.4.14 (/work/tgoskits/components/percpu/percpu)
   Compiling syn v1.0.109
   Compiling libc v0.2.186
   Compiling ident_case v1.0.1
   Compiling convert_case v0.10.0
   Compiling semver v1.0.28
   Compiling strsim v0.11.1
   Compiling rustversion v1.0.22
   Compiling num-traits v0.2.19
   Compiling radium v0.7.0
   Compiling syn v2.0.118
   Compiling lenient_semver_version_builder v0.4.2
   Compiling rust_decimal v1.42.1
   Compiling unicode-width v0.1.14
   Compiling anyhow v1.0.103
   Compiling ax-errno v0.6.1 (/work/tgoskits/components/axerrno)
   Compiling base64 v0.13.1
   Compiling lenient_semver_parser v0.4.2
   Compiling pastey v0.2.3
   Compiling ax-alloc v0.8.12 (/work/tgoskits/os/arceos/modules/axalloc)
   Compiling lenient_semver v0.4.2
   Compiling convert_case v0.8.0
   Compiling somehal v0.8.0 (/work/tgoskits/platforms/somehal)
   Compiling ax-driver v0.12.0 (/work/tgoskits/drivers/ax-driver)
   Compiling axplat-dyn v0.7.12 (/work/tgoskits/platforms/axplat-dyn)
   Compiling ax-hal v0.5.28 (/work/tgoskits/os/arceos/modules/axhal)
   Compiling glob v0.3.3
   Compiling regex-syntax v0.8.11
   Compiling memchr v2.8.2
   Compiling minimal-lexical v0.2.1
   Compiling ax-task v0.6.4 (/work/tgoskits/os/arceos/modules/axtask)
   Compiling clang-sys v1.8.1
   Compiling libloading v0.8.9
   Compiling nom v7.1.3
   Compiling bindgen v0.72.1
   Compiling either v1.16.0
   Compiling ax-runtime v0.10.4 (/work/tgoskits/os/arceos/modules/axruntime)
   Compiling itertools v0.13.0
   Compiling log v0.4.33
   Compiling rustc-hash v2.1.2
   Compiling shlex v1.3.0
   Compiling bitflags v2.13.0
   Compiling regex-automata v0.4.14
   Compiling scope-local v0.4.2 (/work/tgoskits/components/scope-local)
   Compiling indoc v2.0.7
   Compiling svgbobdoc v0.3.0
   Compiling cexpr v0.6.0
   Compiling regex v1.12.4
   Compiling darling_core v0.23.0
   Compiling thiserror-impl v2.0.18
   Compiling async-trait v0.1.89
   Compiling ax-crate-interface v0.5.7 (/work/tgoskits/components/crate_interface)
   Compiling derive_more-impl v2.1.1
   Compiling enum_dispatch v0.3.13
   Compiling strum_macros v0.27.2
   Compiling rdrive-macros v0.4.2 (/work/tgoskits/drivers/rdrive-macros)
   Compiling ax-percpu-macros v0.4.10 (/work/tgoskits/components/percpu/percpu_macros)
   Compiling ax-plat-macros v0.3.9 (/work/tgoskits/platforms/ax-plat-macros)
   Compiling someboot v0.3.5 (/work/tgoskits/platforms/someboot)
   Compiling trait-ffi v0.2.11
   Compiling ax-ctor-bare-macros v0.4.8 (/work/tgoskits/components/ctor_bare/ctor_bare_macros)
   Compiling darling_macro v0.23.0
   Compiling darling v0.23.0
   Compiling somehal-macros v0.1.5 (/work/tgoskits/platforms/somehal-macros)
   Compiling ax-posix-api v0.5.29 (/work/tgoskits/os/arceos/api/arceos_posix_api)
   Compiling rustc-std-workspace-core v1.99.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/rustc-std-workspace-core)
   Compiling alloc v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/alloc)
   Compiling rustc-demangle v0.1.27
   Compiling panic_abort v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/panic_abort)
   Compiling rustc-literal-escaper v0.0.7
   Compiling unwind v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/unwind)
   Compiling rustc-std-workspace-alloc v1.99.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/rustc-std-workspace-alloc)
   Compiling panic_unwind v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/panic_unwind)
   Compiling std_detect v0.1.5 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/std_detect)
   Compiling hashbrown v0.17.1
   Compiling proc_macro v0.0.0 (/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/src/rust/library/proc_macro)
   Compiling byteorder v1.5.0
   Compiling rdif-def v0.3.0 (/work/tgoskits/drivers/interface/rdif-def)
   Compiling as-any v0.3.2
   Compiling rdif-base v0.8.3 (/work/tgoskits/drivers/interface/rdif-base)
   Compiling scopeguard v1.2.0
   Compiling stable_deref_trait v1.2.1
   Compiling hash32 v0.3.1
   Compiling lock_api v0.4.14
   Compiling bit_field v0.10.3
   Compiling ax-kernel-guard v0.3.11 (/work/tgoskits/components/kernel_guard)
   Compiling ax-kspin v0.3.15 (/work/tgoskits/components/kspin)
   Compiling derive_more v2.1.1
   Compiling pci_types v0.10.1
   Compiling tock-registers v0.10.1
   Compiling irq-framework v0.3.0 (/work/tgoskits/components/irq-framework)
   Compiling ax-memory-addr v0.6.9 (/work/tgoskits/memory/memory_addr)
   Compiling spin v0.12.0
   Compiling spinning_top v0.3.0
   Compiling mmio-api v0.2.2 (/work/tgoskits/memory/mmio-api)
   Compiling strum v0.27.2
   Compiling futures-sink v0.3.32
   Compiling futures-core v0.3.32
   Compiling acpi v6.1.1
   Compiling rdif-pcie v0.2.5 (/work/tgoskits/drivers/interface/rdif-pcie)
   Compiling rdif-power v0.8.0 (/work/tgoskits/drivers/interface/rdif-power)
   Compiling rdif-msi v0.2.0 (/work/tgoskits/drivers/interface/rdif-msi)
   Compiling rdif-clk v0.5.4 (/work/tgoskits/drivers/interface/rdif-clk)
   Compiling rdif-reset v0.1.0 (/work/tgoskits/drivers/interface/rdif-reset)
   Compiling pin-project-lite v0.2.17
   Compiling futures-task v0.3.32
   Compiling slab v0.4.12
   Compiling rdif-intc v0.15.0 (/work/tgoskits/drivers/interface/rdif-intc)
   Compiling futures-channel v0.3.32
   Compiling pcie v0.6.7 (/work/tgoskits/drivers/pci/pcie)
   Compiling futures-io v0.3.32
   Compiling futures-util v0.3.32
   Compiling arrayvec v0.7.7
   Compiling tap v1.0.1
   Compiling wyz v0.5.1
   Compiling fdt-raw v0.3.0
   Compiling embedded-hal v1.0.0
   Compiling bytemuck v1.25.0
   Compiling const-default v1.0.0
   Compiling riscv-types v0.1.0
   Compiling funty v2.0.0
   Compiling fdt-edit v0.2.3
   Compiling num-align v0.1.0
   Compiling const-str v1.1.0
   Compiling critical-section v1.2.0
   Compiling rdif-pinctrl v0.1.2 (/work/tgoskits/drivers/interface/rdif-pinctrl)
   Compiling rdrive v0.23.6 (/work/tgoskits/drivers/rdrive)
   Compiling bitvec v1.1.1
   Compiling riscv v0.16.1
   Compiling futures v0.3.32
   Compiling rdif-serial v0.9.0 (/work/tgoskits/drivers/interface/rdif-serial)
   Compiling rlsf v0.2.2
   Compiling ax-plat v0.12.0 (/work/tgoskits/platforms/ax-plat)
   Compiling rgb v0.8.53
   Compiling ranges-ext v0.6.4 (/work/tgoskits/memory/ranges-ext)
   Compiling spinning_top v0.2.5
   Compiling buddy-slab-allocator v0.4.6 (/work/tgoskits/memory/buddy-slab-allocator)
   Compiling sbi-spec v0.0.9
   Compiling axpanic v0.1.1 (/work/tgoskits/components/axpanic)
   Compiling mbarrier v0.1.3
   Compiling utf8-width v0.1.8
   Compiling byte-unit v5.2.5
   Compiling sbi-rt v0.0.4
   Compiling dma-api v0.9.3 (/work/tgoskits/memory/dma-api)
   Compiling ansi_rgb v0.2.0
   Compiling kernutil v0.2.2 (/work/tgoskits/components/kernutil)
   Compiling some-serial v0.7.0 (/work/tgoskits/drivers/serial/some-serial)
   Compiling page-table-generic v0.7.4 (/work/tgoskits/memory/page-table-generic)
   Compiling ax-page-table-entry v0.8.10 (/work/tgoskits/memory/page_table_entry)
   Compiling uguid v2.2.1
   Compiling numeric-enum-macro v0.2.0
   Compiling axklib v0.7.5 (/work/tgoskits/components/axklib)
   Compiling axbacktrace v0.4.5 (/work/tgoskits/components/axbacktrace)
   Compiling ax-riscv-plic v0.4.9 (/work/tgoskits/drivers/intc/riscv_plic)
   Compiling riscv_goldfish v0.1.1
   Compiling ax-cpu v0.8.3 (/work/tgoskits/components/axcpu)
   Compiling ax-page-table-multiarch v0.8.13 (/work/tgoskits/memory/page_table_multiarch)
   Compiling fdt-parser v0.4.19
   Compiling ax-memory-set v0.6.12 (/work/tgoskits/memory/memory_set)
   Compiling ax-lazyinit v0.4.8 (/work/tgoskits/components/ax-lazyinit)
   Compiling ax-log v0.5.18 (/work/tgoskits/os/arceos/modules/axlog)
   Compiling chrono v0.4.45
   Compiling linux-raw-sys v0.12.1
   Compiling ax-ctor-bare v0.4.8 (/work/tgoskits/components/ctor_bare/ctor_bare)
   Compiling bitmaps v3.2.1
   Compiling aml v0.16.4
   Compiling axpoll v0.5.1 (/work/tgoskits/components/axpoll)
   Compiling ax-io v0.6.1 (/work/tgoskits/components/axio)
   Compiling flatten_objects v0.2.4
warning: function `set_fdt_addr_phys_if_valid` is never used
  --> platforms/someboot/src/fdt/mod.rs:32:15
   |
32 | pub(crate) fn set_fdt_addr_phys_if_valid(fdt_addr: usize) -> bool {
   |               ^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default

warning: `someboot` (lib) generated 1 warning
   Compiling ax-mm v0.5.28 (/work/tgoskits/os/arceos/modules/axmm)
   Compiling ax-sync v0.5.28 (/work/tgoskits/os/arceos/modules/axsync)
   Compiling ax-api v0.7.4 (/work/tgoskits/os/arceos/api/arceos_api)
   Compiling ax-std v0.5.28 (/work/tgoskits/os/arceos/ulib/axstd)
   Compiling arceos-helloworld v0.1.0 (/work/tgoskits/apps/arceos/helloworld)
    Finished `release` profile [optimized] target(s) in 26m 18s
Converting ELF to BIN format...

  elf: /work/tgoskits/target/riscv64gc-unknown-linux-musl/release/arceos-helloworld

  bin: /work/tgoskits/target/riscv64gc-unknown-linux-musl/release/arceos-helloworld.bin
/root/.rustup/toolchains/nightly-2026-05-28-riscv64gc-unknown-linux-gnu/lib/rustlib/riscv64gc-unknown-linux-gnu/bin/llvm-objcopy --strip-all -O binary /work/tgoskits/target/riscv64gc-unknown-linux-musl/release/arceos-helloworld /work/tgoskits/target/riscv64gc-unknown-linux-musl/release/arceos-helloworld.bin
[axbuild] cargo build package=arceos-helloworld target=scripts/targets/std/pie/riscv64gc-unknown-linux-musl.json config=/work/tgoskits/tmp/axbuild/config/arceos-helloworld/build-riscv64gc-unknown-none-elf.toml ... done (1594.15s)
[axbuild] cargo build elf=/work/tgoskits/target/riscv64gc-unknown-linux-musl/release/arceos-helloworld
[axbuild] cargo build artifact_dir=/work/tgoskits/target/riscv64gc-unknown-linux-musl/release
----- boot arceos-helloworld in qemu (untimed, arch=riscv64) -----
BUILDSTORM_RESULT mode=multi status=OK rc=0 cores=8 elapsed_s=1616.09 artifact=target/riscv64gc-unknown-linux-musl/release/arceos-helloworld bytes=1681000 run=OK
#### OS COMP TEST GROUP END buildstorm-glibc ####
LINUX_BASELINE_RESULT status=0 start_uptime=116.11 end_uptime=5283.64
reboot: Power down