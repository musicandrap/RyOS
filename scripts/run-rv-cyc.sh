echo "start to test riscv"
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64d.so.1
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64.so.1
ln -s /riscv/glibc/lib/libc.so /lib/libc.so.6
ln -s /riscv/glibc/lib/libm.so /lib/libm.so.6
cd /riscv/glibc
echo "#### CYC begin ####"
./cyclictest -a -i 1000 -t4 -p99 -D 2s -q
echo "#### CYC mid ####"
./cyclictest -a -i 1000 -t8 -p99 -D 2s -q
echo "#### CYC end ####"
exit
