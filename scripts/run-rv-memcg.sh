echo "start to test riscv"
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64d.so.1
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64.so.1
ln -s /riscv/glibc/lib/libc.so /lib/libc.so.6
ln -s /riscv/glibc/lib/libm.so /lib/libm.so.6
cd /riscv/glibc
echo "====== memcg enforce test begin ======"
./mem_limit_test
echo "MEMTEST_SCRIPT_DONE"
cd ..
echo "MEMCG_SUITE_DONE"
exit
