#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
用法: backtrace.sh <RyOS崩溃日志> [带符号内核ELF]
示例:
  backtrace.sh 运行记录/panic.log
  backtrace.sh 运行记录/panic.log target/riscv64gc-unknown-none-elf/release/os

只读取日志中最后一个 `backtrace:` 块。若日志带有 `Panicked at`，会先用
文件与行号校验 ELF；不匹配时拒绝生成伪调用链。RV 必须使用带符号的 os。
EOF
}

case "${1:-}" in -h|--help) usage; exit 0 ;; esac
[ "$#" -ge 1 ] && [ "$#" -le 2 ] || { usage >&2; exit 2; }

log_file=$1
explicit_elf=${2:-}
[ -f "$log_file" ] || { echo "错误：找不到崩溃日志：$log_file" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "错误：缺少 python3" >&2; exit 2; }

find_tool() {
    local name
    for name in "$@"; do
        command -v "$name" >/dev/null 2>&1 && { command -v "$name"; return 0; }
    done
    return 1
}

addr2line_tool=$(find_tool llvm-addr2line rust-addr2line addr2line) || {
    echo "错误：缺少 addr2line" >&2; exit 2;
}
objdump_tool=$(find_tool llvm-objdump rust-objdump objdump) || {
    echo "错误：缺少 objdump" >&2; exit 2;
}

tmp_addresses=$(mktemp "${TMPDIR:-/tmp}/ryos-backtrace-addresses.XXXXXX")
tmp_meta=$(mktemp "${TMPDIR:-/tmp}/ryos-backtrace-meta.XXXXXX")
tmp_resolved=$(mktemp "${TMPDIR:-/tmp}/ryos-backtrace-resolved.XXXXXX")
trap 'rm -f "$tmp_addresses" "$tmp_meta" "$tmp_resolved"' EXIT HUP INT TERM

python3 - "$log_file" "$tmp_addresses" "$tmp_meta" <<'PY'
import re
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace")
text = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", text)
starts = list(re.finditer(r"(?im)^\s*backtrace:\s*$", text))
if not starts:
    raise SystemExit("错误：日志中没有 RyOS 的 backtrace: 块")

# 一个内核崩溃只分析最后一次 Backtrace；异步诊断行不会被误当成栈帧。
tail = text[starts[-1].end():]
panic_match = re.search(
    r"(?im)^.*?Panicked at\s+(.+?):(\d+)(?::(\d+))?\s*(.*?)\s*$", tail
)
block = tail[:panic_match.start()] if panic_match else tail

addresses = []
for line in block.splitlines():
    match = re.fullmatch(r"\s*(0x[0-9a-fA-F]{8,16})\s*", line)
    if match:
        addresses.append(match.group(1).lower())
Path(sys.argv[2]).write_text("\n".join(addresses) + ("\n" if addresses else ""))

if panic_match:
    path, line, column, message = panic_match.groups()
    Path(sys.argv[3]).write_text(
        "\t".join((path.strip(), line, column or "0", message.strip())) + "\n"
    )
else:
    Path(sys.argv[3]).write_text("")
PY

frame_count=$(wc -l <"$tmp_addresses" | tr -d ' ')
[ "$frame_count" -gt 0 ] || { echo "错误：最后一个 backtrace: 块中没有栈帧地址" >&2; exit 1; }

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -d "$script_dir/../../target" ]; then
    repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
elif [ -d "$script_dir/../内核源码/target" ]; then
    repo_root=$(CDPATH= cd -- "$script_dir/../内核源码" && pwd)
else
    repo_root=$PWD
fi

if [ -n "$explicit_elf" ]; then
    elf=$explicit_elf
else
    first_address=$(sed -n '1p' "$tmp_addresses")
    case "$first_address" in
        0xffffff*) elf="$repo_root/target/riscv64gc-unknown-none-elf/release/os" ;;
        0x900000*) elf="$repo_root/target/loongarch64-unknown-none/release/os" ;;
        *)
            echo "错误：无法从地址 $first_address 判断架构，请显式指定带符号内核 ELF" >&2
            exit 2
            ;;
    esac
fi
[ -f "$elf" ] || {
    echo "错误：找不到带符号内核 ELF：$elf" >&2
    echo "提示：第二个参数应指向 target/.../release/os。" >&2
    exit 2
}

# 一个错误 ELF 往往仍能把地址解析成“某个”合法函数。只有日志自身记录的
# Panic 文件:行号也出现在逐帧 DWARF 中，才能证明这份 ELF 与现场闭合。
while IFS= read -r address; do
    printf '%s\n' "--- $address ---" >>"$tmp_resolved"
    "$addr2line_tool" -e "$elf" -f -C -i "$address" 2>/dev/null >>"$tmp_resolved" || true
done <"$tmp_addresses"

if [ -s "$tmp_meta" ]; then
    IFS="$(printf '\t')" read -r panic_path panic_line panic_column panic_message <"$tmp_meta"
    panic_suffix=$(python3 - "$panic_path" <<'PY'
import re
import sys
path = sys.argv[1].replace("\\", "/")
match = re.search(r"(?:^|/)((?:os|hal|user|utils)/.+)$", path)
print(match.group(1) if match else path)
PY
)
    panic_location="$panic_path:$panic_line"
    [ "$panic_column" = "0" ] || panic_location="$panic_location:$panic_column"
    echo "[PANIC] $panic_location ${panic_message}"
    if ! grep -Fq -- "$panic_suffix:$panic_line" "$tmp_resolved"; then
        echo "错误：ELF 与日志不匹配；所有栈帧均未解析到 $panic_suffix:$panic_line" >&2
        echo "提示：请使用产生该日志时保存的 target/.../release/os，不能使用后来重建的 ELF。" >&2
        exit 1
    fi
else
    echo "[BACKTRACE] 日志没有 Panicked at 元数据，无法严格验证 ELF 版本。" >&2
fi

echo "[BACKTRACE] log=$log_file"
echo "[BACKTRACE] elf=$elf frames=$frame_count"

index=0
while IFS= read -r address; do
    index=$((index + 1))
    echo
    echo "===== frame $index: $address ====="
    "$addr2line_tool" -e "$elf" -f -C -i "$address" 2>/dev/null || true

    if [ "$index" -le 3 ]; then
        range=$(python3 - "$address" <<'PY'
import sys
address = int(sys.argv[1], 16)
print(hex(max(0, address - 16)), hex(address + 32))
PY
)
        start=${range%% *}
        stop=${range##* }
        "$objdump_tool" -d -C --source --line-numbers \
            --start-address="$start" --stop-address="$stop" "$elf" 2>/dev/null || true
    fi
done <"$tmp_addresses"
