echo "start iozone+forkstorm test"
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64d.so.1
ln -s /riscv/glibc/lib/ld-linux-riscv64-lp64d.so.1 /lib/ld-linux-riscv64-lp64.so.1
ln -s /riscv/glibc/lib/libc.so /lib/libc.so.6
ln -s /riscv/glibc/lib/libm.so /lib/libm.so.6
cd /riscv/glibc
echo "#### IOZONE begin ####"
./iozone -t 4 -i 0 -i 1 -i 2 -r 16k -s 256k
echo "#### IOZONE end ####"
cd /
echo "#### FORKSTORM begin ####"
/riscv/forkstorm 8 30 8
echo "#### FORKSTORM N8 done ####"
/riscv/forkstorm 16 30 8
echo "#### FORKSTORM end ####"
echo "ALL_CUSTOM_DONE"
exit
