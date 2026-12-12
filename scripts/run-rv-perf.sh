echo "start to test riscv"
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64d.so.1
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64.so.1
ln -s /riscv/glibc/lib/libc.so /lib/libc.so.6
ln -s /riscv/glibc/lib/libm.so /lib/libm.so.6
cd /riscv/glibc

echo "#### PERF GROUP cyclictest ####"
./cyclictest -a -i 1000 -t1 -p99 -D 1s -q
./cyclictest -a -i 1000 -t4 -p99 -D 1s -q
echo "#### PERF cyclictest DONE ####"

echo "#### PERF GROUP lua ####"
./test.sh date.lua
./test.sh sort.lua
./test.sh strings.lua
echo "#### PERF lua DONE ####"

echo "#### PERF GROUP libcbench ####"
./libc-bench
echo "#### PERF libcbench DONE ####"

echo "#### PERF GROUP iozone-mid ####"
./iozone -a -i 0 -i 1 -i 2 -r 16k -s 512k
echo "#### PERF iozone DONE ####"

echo "#### PERF GROUP unixbench ####"
./dhry2reg 2
./whetstone-double 2
./syscall 2
./context1 2
./pipe 2
./spawn 2
UB_BINDIR=./ ./execl 2
./fstime -w -t 3 -b 1024 -m 2000
./fstime -r -t 3 -b 1024 -m 2000
./fstime -c -t 3 -b 1024 -m 2000
./looper 3 ./multi.sh 1
./looper 3 ./multi.sh 8
./arithoh 2
./int 2
./float 2
./double 2
./hanoi 2
./syscall 2 exec
echo "#### PERF unixbench DONE ####"

echo "#### PERF GROUP lmbench ####"
export ENOUGH=100000
./busybox mkdir -p /var/tmp
./busybox touch /var/tmp/lmbench
./lmbench_all lat_syscall -P 1 null
./lmbench_all lat_syscall -P 1 read
./lmbench_all lat_syscall -P 1 write
./lmbench_all lat_sig -P 1 install
./lmbench_all lat_pipe -P 1
./lmbench_all lat_proc -P 1 fork
./lmbench_all lat_proc -P 1 exec
./lmbench_all lmdd label="write bw:" of=/var/tmp/XXX move=1m fsync=1 print=3
./lmbench_all lat_pagefault -P 1 /var/tmp/XXX
./lmbench_all lat_mmap -P 1 512k /var/tmp/XXX
./lmbench_all bw_pipe -P 1
./lmbench_all bw_mmap_rd -P 1 512k mmap_only /var/tmp/XXX
./lmbench_all lat_ctx -P 1 -s 16 2 4 8
echo "#### PERF lmbench DONE ####"

echo "#### PERF GROUP libctest ####"
./run-static.sh
./run-dynamic.sh
echo "#### PERF libctest DONE ####"

echo "PERF_SUITE_DONE"
exit
