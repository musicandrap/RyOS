#!/usr/bin/env bash
set -u

if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ]; then
    echo "用法: $0 [日志文件或目录]"
    echo "不写路径时，检查仓库运行记录中最新的 .log/.txt/.out 文件。"
    exit 0
fi
command -v python3 >/dev/null 2>&1 || { echo "错误：缺少 python3" >&2; exit 2; }

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)

exec python3 - "${1:-}" "$repo_root" <<'PY'
from __future__ import annotations
import os, re, sys, unicodedata
from collections import Counter
from pathlib import Path

def die(message: str):
    print(f"错误：{message}", file=sys.stderr)
    raise SystemExit(2)

given, root = sys.argv[1], Path(sys.argv[2])
suffixes = {".log", ".txt", ".out"}
if given:
    target = Path(given).expanduser()
    if not target.exists(): die(f"路径不存在：{target}")
    files = ([target] if target.is_file() else sorted(
        (p for p in target.rglob("*") if p.is_file() and p.suffix.lower() in suffixes),
        key=lambda p: (p.stat().st_mtime, str(p))))
else:
    candidates, seen = [], set()
    for base in (Path.cwd() / "运行记录", root / "运行记录", root / "log"):
        if not base.is_dir(): continue
        for path in base.rglob("*"):
            if path.is_file() and path.suffix.lower() in suffixes and path.resolve() not in seen:
                seen.add(path.resolve()); candidates.append(path)
    if not candidates: die("没有找到日志；请显式传入文件或目录")
    files = [max(candidates, key=lambda p: p.stat().st_mtime)]
    print(f"[LOGCHECK] 自动选择最新日志：{files[0]}")
if not files: die("目录中没有 .log、.txt 或 .out 文件")

ansi = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
cursor = re.compile(r"\x1b\[[0-9;?]*[ABCDEFGHJKSTfhl]")
structured = re.compile(r"\[(?:SELF_DIAG\s+[^\]]+|[A-Z][A-Z0-9_.:/ -]{1,31})\]")
prompt = re.compile(r"(?:^|\s)(?:root@[^\s]+|[A-Za-z0-9_.-]+@[^\s]+|[#$>]\s)")
mojibake = re.compile(r"(?:\ufffd|锟斤拷|烫烫烫|屯屯屯|Ã.|Â.|â€|ï»¿|ðŸ)")
orphan = re.compile(r"^(?:`|\d{1,3}%\)|\d+\)\s*\|)")
limit = int(os.environ.get("LOGCHECK_LIMIT", "200"))
total = shown = 0
all_counts = Counter()

for path in files:
    raw, counts = path.read_bytes(), Counter()
    try: text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        text = raw.decode("utf-8", errors="replace"); counts["INVALID_UTF8"] += 1
        if shown < limit: print(f"[INVALID_UTF8] {path}:byte={exc.start} {exc.reason}"); shown += 1
    if b"\x00" in raw:
        counts["NUL"] += raw.count(b"\x00")
        if shown < limit: print(f"[NUL] {path}: 含 {raw.count(b'\x00')} 个 NUL 字节"); shown += 1
    for lineno, physical in enumerate(text.split("\n"), 1):
        line = physical[:-1] if physical.endswith("\r") else physical
        reasons = []
        if "\r" in line: reasons.append("OVERWRITE")
        if mojibake.search(line): reasons.append("MOJIBAKE")
        if cursor.search(line): reasons.append("CURSOR_CTRL")
        visible = ansi.sub("", line)
        if any(ch not in "\t\r" and unicodedata.category(ch) in {"Cc", "Cf"} for ch in visible):
            reasons.append("CONTROL")
        marks = list(structured.finditer(visible))
        if len(marks) >= 2: reasons.append("MERGED_PREFIX")
        elif marks and marks[0].start() > 0:
            before = visible[:marks[0].start()]
            if before.strip() and (prompt.search(before) or not before.endswith((" ", "\t", ":"))):
                reasons.append("MIDLINE_PREFIX")
        if prompt.search(visible) and marks and marks[0].start() > 0: reasons.append("PROMPT_MIX")
        if orphan.search(visible) and len(visible) >= 12: reasons.append("ORPHAN_FRAGMENT")
        boundaries = sum(visible.count(x) for x in ("[MEM]", "[DIAG", "[SELF_DIAG", "root@"))
        boundaries += len(re.findall(r"\b(?:panic|Backtrace)(?:!|:|\s)", visible, re.IGNORECASE))
        if boundaries >= 2: reasons.append("INTERLEAVED")
        if reasons:
            reasons = list(dict.fromkeys(reasons))
            counts.update(reasons)
            if shown < limit:
                sample = visible.replace("\t", "\\t")
                print(f"[{'+'.join(reasons)}] {path}:{lineno}: {sample[:237] + ('...' if len(sample) > 240 else '')}")
                shown += 1
    count = sum(counts.values()); total += count; all_counts.update(counts)
    details = " ".join(f"{k}={v}" for k, v in sorted(counts.items())) or "issues=0"
    print(f"[FILE_SUMMARY] status={'SUSPECT' if count else 'CLEAN'} file={path} {details}")

if shown >= limit and total > shown: print(f"[NOTE] 只展示前 {limit} 项；可用 LOGCHECK_LIMIT=N 调整")
details = " ".join(f"{k}={v}" for k, v in sorted(all_counts.items())) or "issues=0"
print(f"[LOGCHECK_SUMMARY] files={len(files)} status={'SUSPECT' if total else 'CLEAN'} {details}")
print("[NOTE] 字节/控制符问题可确定；文字揉合为启发式判定，命中后需结合相邻行和输出代码复核。")
raise SystemExit(1 if total else 0)
PY
