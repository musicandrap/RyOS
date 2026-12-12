echo "start to test riscv"
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64d.so.1
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64.so.1
ln -s /riscv/glibc/lib/libc.so /lib/libc.so.6
ln -s /riscv/glibc/lib/libm.so /lib/libm.so.6
cd /riscv/glibc
echo "#### IOZONE-A begin ####"
./iozone -a -i 0 -i 1 -i 2 -r 16k -s 512k
echo "#### IOZONE-A end ####"
echo "#### BUSYBOX begin ####"
./busybox_testcode.sh
echo "#### BUSYBOX end ####"
echo "RA_TEST_DONE"
exit
