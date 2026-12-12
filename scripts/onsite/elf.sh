#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
用法: elf.sh <带符号ELF> [函数名或地址]
示例:
  elf.sh target/riscv64gc-unknown-none-elf/release/os
  elf.sh target/riscv64gc-unknown-none-elf/release/os kernel_trap_handler
  elf.sh target/riscv64gc-unknown-none-elf/release/os 0xffffffc080200000

不写查询：查看 ELF 架构、入口和关键段。
写函数名：查看符号名、类型和地址。
写十六进制地址：反查函数、源码行和附近汇编。
EOF
}

case "${1:-}" in -h|--help) usage; exit 0 ;; esac
[ "$#" -ge 1 ] && [ "$#" -le 2 ] || { usage >&2; exit 2; }
elf=$1
query=${2:-}
[ -f "$elf" ] || { echo "错误：找不到 ELF：$elf" >&2; exit 2; }

find_tool() {
    local name
    for name in "$@"; do
        command -v "$name" >/dev/null 2>&1 && { command -v "$name"; return 0; }
    done
    return 1
}

if [ -z "$query" ]; then
    readelf_tool=$(find_tool llvm-readelf readelf greadelf) || { echo "错误：缺少 readelf" >&2; exit 2; }
    size_tool=$(find_tool llvm-size rust-size size) || { echo "错误：缺少 size" >&2; exit 2; }
    echo "[ELF] $elf"
    command -v file >/dev/null 2>&1 && file "$elf"
    "$readelf_tool" -h "$elf" | grep -E 'Class:|Data:|Type:|Machine:|Entry point address:' || true
    echo "[LOAD SEGMENTS]"
    "$readelf_tool" -l "$elf" | grep -E 'Entry point|^[[:space:]]*LOAD' || true
    echo "[SECTION SIZES]"
    "$size_tool" -A "$elf" | grep -E '(^section|^\.text|^\.rodata|^\.data|^\.bss|^\.symtab|^\.debug|Total)' || true
    exit 0
fi

if printf '%s\n' "$query" | grep -Eq '^(0x)?[0-9a-fA-F]{8,16}$'; then
    case "$query" in 0x*) address=$query ;; *) address=0x$query ;; esac
    addr2line_tool=$(find_tool llvm-addr2line rust-addr2line addr2line) || { echo "错误：缺少 addr2line" >&2; exit 2; }
    objdump_tool=$(find_tool llvm-objdump rust-objdump objdump) || { echo "错误：缺少 objdump" >&2; exit 2; }
    command -v python3 >/dev/null 2>&1 || { echo "错误：缺少 python3" >&2; exit 2; }
    echo "[ADDRESS] $address"
    "$addr2line_tool" -e "$elf" -f -C -i "$address" 2>/dev/null || true
    range=$(python3 - "$address" <<'PY'
import sys
address = int(sys.argv[1], 16)
print(hex(max(0, address - 16)), hex(address + 32))
PY
)
    "$objdump_tool" -d -C --source --line-numbers \
        --start-address="${range%% *}" --stop-address="${range##* }" "$elf" 2>/dev/null || true
    exit 0
fi

nm_tool=$(find_tool llvm-nm rust-nm nm) || { echo "错误：缺少 nm" >&2; exit 2; }
echo "[SYMBOL] query=$query"
matches=$($nm_tool -n -C "$elf" 2>/dev/null | grep -F -- "$query" || true)
[ -n "$matches" ] || { echo "没有找到包含该文字的符号" >&2; exit 1; }
printf '%s\n' "$matches" | sed -n '1,30p'
