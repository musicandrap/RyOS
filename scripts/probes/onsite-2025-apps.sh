#!/bin/sh

# 2025 现场赛真实应用行为：不止检查 --version，而是实际编辑、编译并执行。
work=/tmp/ryos-onsite-2025
rm -rf "$work"
mkdir -p "$work" || exit 2
cd "$work" || exit 2

pass=0
fail=0
record() {
    if [ "$1" -eq 0 ]; then
        pass=$((pass + 1))
        printf '[APPS2025] pass=%s\n' "$2"
    else
        fail=$((fail + 1))
        printf '[APPS2025] fail=%s rc=%s\n' "$2" "$1"
    fi
}

git -h >/tmp/git-help.txt 2>&1
record $? git-help

printf 'before\n' > vim-test.txt
vim -Nu NONE -n -es -c '%s/before/after/' -c 'wq' vim-test.txt >/tmp/vim.log 2>&1
vim_rc=$?
if [ "$vim_rc" -eq 0 ] && grep -qx 'after' vim-test.txt; then
    record 0 vim-edit-save
else
    record "${vim_rc:-1}" vim-edit-save
fi

printf '#include <stdio.h>\nint main(void){puts("RYOS_GCC_OK");return 0;}\n' > hello.c
gcc -O2 hello.c -o hello-c >/tmp/gcc.log 2>&1 && ./hello-c >gcc.out 2>&1
gcc_rc=$?
if [ "$gcc_rc" -eq 0 ] && grep -qx 'RYOS_GCC_OK' gcc.out; then
    record 0 gcc-compile-run
else
    record "${gcc_rc:-1}" gcc-compile-run
fi

printf 'fn main() { println!("RYOS_RUSTC_OK"); }\n' > hello.rs
rustc -O hello.rs -o hello-rust >/tmp/rustc.log 2>&1 && ./hello-rust >rustc.out 2>&1
rustc_rc=$?
if [ "$rustc_rc" -eq 0 ] && grep -qx 'RYOS_RUSTC_OK' rustc.out; then
    record 0 rustc-compile-run
else
    record "${rustc_rc:-1}" rustc-compile-run
fi

printf '[APPS2025] summary pass=%s fail=%s\n' "$pass" "$fail"
if [ "$fail" -eq 0 ]; then
    printf '[RYOS_PROBE_RESULT] status=PASS probe=onsite-2025-apps pass=%s\n' "$pass"
    exit 0
fi
printf '[RYOS_PROBE_RESULT] status=FAIL probe=onsite-2025-apps pass=%s fail=%s\n' "$pass" "$fail"
for log in /tmp/git-help.txt /tmp/vim.log /tmp/gcc.log /tmp/rustc.log; do
    printf '%s\n' "--- $log"
    sed -n '1,80p' "$log" 2>/dev/null || true
done
exit 1
