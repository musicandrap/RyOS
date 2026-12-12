#!/usr/bin/env python3
"""Aggregate an LA Phase1/Phase2 QEMU-plugin log into function-level evidence."""

from __future__ import annotations

import argparse
import bisect
import collections
import math
import pathlib
import re


PHASE_HEADER = "========== [LA-PHASE1-WINDOW] top kernel basic blocks =========="
PHASE_END_RE = re.compile(
    r"^phase-hot-coverage entries=(\d+)/(\d+) budget=(\d+) coverage=\s*([\d.]+)%$"
)
TB_RE = re.compile(
    r"^\s*(\d+) pc=(0x[0-9a-f]+) budget=\s*(\d+) share=\s*([\d.]+)%$"
)
TOTAL_RE = re.compile(
    r"^PHASE1_TOTAL budget=\s*(\d+) kernel=\s*(\d+) "
    r"\(\s*([\d.]+)%\) trapU=\s*(\d+) trapK=\s*(\d+)$"
)
ADDRESS_RE = re.compile(
    r"^tlb-refill-address va=(0x[0-9a-f]+) pa=(0x[0-9a-f]+) "
    r"break_va=(0x[0-9a-f]+) break_pa=(0x[0-9a-f]+)$"
)
NM_RE = re.compile(r"^([0-9a-fA-F]+)\s+([tT])\s+(.+)$")
PHASE_VCPU_RE = re.compile(
    r"^vcpu\s*(\d+): budget=\s*(\d+) kernel=\s*(\d+) "
    r"\(\s*([\d.]+)%\) trapU=\s*(\d+) trapK=\s*(\d+)$"
)
TRAP_RE = re.compile(
    r"^(\S(?:.*?\S)?)\s+count=\s*(\d+)\s+share=\s*([\d.]+)%"
    r"(?:\s+sync_pairs=\s*(\d+)\s+span_budget=\s*(\d+)\s+avg=\s*(\d+))?$"
)
SYSCALL_RE = re.compile(
    r"^nr=\s*(\d+)\s+count=\s*(\d+)"
    r"(?:\s+sync_pairs=\s*(\d+)\s+span_budget=\s*(\d+)\s+avg=\s*(\d+))?$"
)
SPECIAL_RE = re.compile(r"^(\S+)\s+kernel=\s*(\d+)$")
MEMORY_RE = re.compile(
    r"^\[(MEMCPY|MEMSET|MEMMOVE)\] total=([\d.]+)GB "
    r"top_ra=(0x[0-9a-f]+|0) top=([\d.]+)GB share=([\d.]+)%$"
)


def read_symbols(symbols: pathlib.Path) -> tuple[list[int], dict[int, list[str]]]:
    aliases: dict[int, list[str]] = collections.defaultdict(list)
    for line in symbols.read_text(errors="replace").splitlines():
        match = NM_RE.match(line)
        if not match:
            continue
        address = int(match.group(1), 16)
        name = match.group(3)
        if name not in aliases[address]:
            aliases[address].append(name)
    return sorted(aliases), aliases


def canonical_name(names: list[str]) -> str:
    # Identical-code folding can give one address several Rust monomorph names.
    # Keep a stable canonical label and preserve every alias in a separate TSV.
    return min(names, key=lambda value: (len(value), value))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("log", type=pathlib.Path)
    parser.add_argument("elf", type=pathlib.Path)
    parser.add_argument("outdir", type=pathlib.Path)
    parser.add_argument(
        "symbols",
        type=pathlib.Path,
        help="container-frozen output of llvm-nm -n -C for the matching ELF",
    )
    parser.add_argument(
        "--lite",
        action="store_true",
        help="accept an instruction-budget-only log with no hotspot/trap detail",
    )
    args = parser.parse_args()

    lines = args.log.read_text(errors="replace").splitlines()
    total = None
    refill_alias = None
    in_phase_hot = False
    blocks: list[tuple[int, int, int, float]] = []
    coverage = None
    phase_vcpus: list[tuple[int, int, int, float, int, int]] = []
    phase_traps: list[tuple[str, int, float, int, int, int]] = []
    phase_syscalls: list[tuple[int, int, int, int, int]] = []
    phase_special: list[tuple[str, int]] = []
    memory_primitives: list[tuple[str, float, int, float, float]] = []
    phase_user_taxonomy = False
    phase_syscall_histogram = False
    phase_privileged = False
    phase_summary = False
    for line in lines:
        if line == "========== [LA-PHASE1-WINDOW] exact boundary summary ==========":
            phase_summary = True
            continue
        if phase_summary and (match := PHASE_VCPU_RE.match(line)):
            phase_vcpus.append(
                (
                    int(match.group(1)),
                    int(match.group(2)),
                    int(match.group(3)),
                    float(match.group(4)),
                    int(match.group(5)),
                    int(match.group(6)),
                )
            )
        if match := TOTAL_RE.match(line):
            total = tuple(
                [int(match.group(1)), int(match.group(2)),
                 float(match.group(3)), int(match.group(4)),
                 int(match.group(5))]
            )
        if line == "-- phase1 ordinary user taxonomy --":
            phase_user_taxonomy = True
            phase_syscall_histogram = False
            phase_privileged = False
            continue
        if phase_user_taxonomy and line.startswith("phase-user-accounting "):
            phase_user_taxonomy = False
        if phase_user_taxonomy and (match := TRAP_RE.match(line)):
            phase_traps.append(
                (
                    match.group(1).strip(),
                    int(match.group(2)),
                    float(match.group(3)),
                    int(match.group(4) or 0),
                    int(match.group(5) or 0),
                    int(match.group(6) or 0),
                )
            )
        if line == "-- phase1 privileged operations --":
            phase_privileged = True
            phase_syscall_histogram = False
            continue
        if line == "-- phase1 syscall histogram --":
            phase_privileged = False
            phase_syscall_histogram = True
            continue
        if phase_privileged and (match := SPECIAL_RE.match(line)):
            phase_special.append((match.group(1), int(match.group(2))))
        if phase_syscall_histogram and (match := SYSCALL_RE.match(line)):
            phase_syscalls.append(
                (
                    int(match.group(1)),
                    int(match.group(2)),
                    int(match.group(3) or 0),
                    int(match.group(4) or 0),
                    int(match.group(5) or 0),
                )
            )
        if match := MEMORY_RE.match(line):
            memory_primitives.append(
                (
                    match.group(1),
                    float(match.group(2)),
                    int(match.group(3), 16),
                    float(match.group(4)),
                    float(match.group(5)),
                )
            )
        if match := ADDRESS_RE.match(line):
            refill_alias = tuple(int(match.group(i), 16) for i in range(1, 5))
        if line == PHASE_HEADER:
            in_phase_hot = True
            continue
        if in_phase_hot and (match := PHASE_END_RE.match(line)):
            coverage = (
                int(match.group(1)),
                int(match.group(2)),
                int(match.group(3)),
                float(match.group(4)),
            )
            in_phase_hot = False
            continue
        if in_phase_hot and (match := TB_RE.match(line)):
            blocks.append(
                (
                    int(match.group(1)),
                    int(match.group(2), 16),
                    int(match.group(3)),
                    float(match.group(4)),
                )
            )

    if total is None:
        raise SystemExit("missing complete PHASE1_TOTAL")
    if coverage is None or (not args.lite and not blocks):
        raise SystemExit("missing complete Phase2 top-TB window")
    if refill_alias is None:
        raise SystemExit("missing TLB refill VA/PA alias evidence")
    if not phase_vcpus:
        raise SystemExit("missing Phase window per-vCPU evidence")
    if not args.lite and (
        not phase_traps or not phase_syscalls or not phase_special
    ):
        raise SystemExit("missing Phase trap/syscall/privileged evidence")
    if len(memory_primitives) != 3:
        raise SystemExit("missing Phase memory-primitive evidence")

    if not args.elf.is_file() or not args.symbols.is_file():
        raise SystemExit("matching ELF or frozen symbol table is missing")
    symbol_addresses, aliases = read_symbols(args.symbols)
    refill_va, refill_pa, _, _ = refill_alias

    def virtualize(address: int) -> int:
        if refill_pa <= address < refill_pa + 0x1000:
            return refill_va + (address - refill_pa)
        return address

    functions: dict[int, dict[str, int]] = collections.defaultdict(
        lambda: {"budget": 0, "blocks": 0}
    )
    resolved_blocks = []
    for rank, raw_pc, budget, plugin_share in blocks:
        pc = virtualize(raw_pc)
        index = bisect.bisect_right(symbol_addresses, pc) - 1
        if index < 0:
            symbol_address = 0
            name = "<unresolved>"
        else:
            symbol_address = symbol_addresses[index]
            name = canonical_name(aliases[symbol_address])
        functions[symbol_address]["budget"] += budget
        functions[symbol_address]["blocks"] += 1
        resolved_blocks.append(
            (
                rank,
                raw_pc,
                pc,
                budget,
                plugin_share,
                symbol_address,
                pc - symbol_address if symbol_address else 0,
                name,
            )
        )

    kernel_budget = total[1]
    function_rows = sorted(
        (
            values["budget"],
            values["blocks"],
            address,
            canonical_name(aliases[address]) if address else "<unresolved>",
        )
        for address, values in functions.items()
    )
    function_rows.reverse()

    args.outdir.mkdir(parents=True, exist_ok=True)
    function_path = args.outdir / "phase2-functions.tsv"
    with function_path.open("w") as output:
        output.write("rank\tbudget\tkernel_share_pct\tblocks\taddress\tfunction\n")
        for rank, (budget, block_count, address, name) in enumerate(
            function_rows, 1
        ):
            share = 100.0 * budget / kernel_budget if kernel_budget else 0.0
            output.write(
                f"{rank}\t{budget}\t{share:.6f}\t{block_count}\t"
                f"0x{address:x}\t{name}\n"
            )

    block_path = args.outdir / "phase2-basic-blocks.tsv"
    with block_path.open("w") as output:
        output.write(
            "plugin_rank\traw_pc\tvirtual_pc\tbudget\tplugin_share_pct\t"
            "symbol_address\toffset\tfunction\n"
        )
        for row in resolved_blocks:
            output.write(
                f"{row[0]}\t0x{row[1]:x}\t0x{row[2]:x}\t{row[3]}\t"
                f"{row[4]:.6f}\t0x{row[5]:x}\t0x{row[6]:x}\t{row[7]}\n"
            )

    alias_path = args.outdir / "phase2-symbol-aliases.tsv"
    used_addresses = {row[5] for row in resolved_blocks if row[5]}
    with alias_path.open("w") as output:
        output.write("address\tcanonical\taliases\n")
        for address in sorted(used_addresses):
            names = aliases[address]
            output.write(
                f"0x{address:x}\t{canonical_name(names)}\t"
                f"{' | '.join(names)}\n"
            )

    with (args.outdir / "phase-vcpus.tsv").open("w") as output:
        output.write("vcpu\tbudget\tkernel\tkernel_pct\ttrap_user\ttrap_kernel\n")
        for row in sorted(phase_vcpus):
            output.write("\t".join(str(value) for value in row) + "\n")

    phase_traps.sort(key=lambda row: (row[4], row[1]), reverse=True)
    with (args.outdir / "phase-traps.tsv").open("w") as output:
        output.write(
            "name\tcount\tshare_pct\tsync_pairs\tspan_budget\tavg_budget\n"
        )
        for row in phase_traps:
            output.write("\t".join(str(value) for value in row) + "\n")

    phase_syscalls.sort(key=lambda row: (row[3], row[1]), reverse=True)
    with (args.outdir / "phase-syscalls.tsv").open("w") as output:
        output.write("nr\tcount\tsync_pairs\tspan_budget\tavg_budget\n")
        for row in phase_syscalls:
            output.write("\t".join(str(value) for value in row) + "\n")

    phase_special.sort(key=lambda row: row[1], reverse=True)
    with (args.outdir / "phase-special.tsv").open("w") as output:
        output.write("operation\tkernel_count\n")
        for row in phase_special:
            output.write(f"{row[0]}\t{row[1]}\n")

    with (args.outdir / "phase-memory.tsv").open("w") as output:
        output.write("primitive\ttotal_gb\ttop_ra\ttop_gb\ttop_share_pct\n")
        for name, total_gb, top_ra, top_gb, top_share in memory_primitives:
            output.write(
                f"{name}\t{total_gb:.3f}\t0x{top_ra:x}\t"
                f"{top_gb:.3f}\t{top_share:.1f}\n"
            )

    top_20_budget = sum(row[0] for row in function_rows[:20])
    vcpu_budgets = [row[1] for row in phase_vcpus]
    vcpu_mean = sum(vcpu_budgets) / len(vcpu_budgets)
    vcpu_cv = (
        math.sqrt(
            sum((value - vcpu_mean) ** 2 for value in vcpu_budgets)
            / len(vcpu_budgets)
        )
        / vcpu_mean
        if vcpu_mean
        else 0.0
    )
    report_path = args.outdir / "phase2-analysis.md"
    with report_path.open("w") as output:
        output.write("# LA Phase2 插件函数级汇总\n\n")
        output.write(f"- 总 TB 指令预算：`{total[0]}`\n")
        output.write(
            f"- 内核 TB 指令预算：`{kernel_budget}`（`{total[2]:.2f}%`）\n"
        )
        output.write(
            f"- 用户/内核普通异常：`{total[3]}` / `{total[4]}`\n"
        )
        output.write(
            f"- 热块覆盖：`{coverage[0]}/{coverage[1]}`，"
            f"`{coverage[3]:.2f}%`\n"
        )
        output.write(
            f"- Top 20 函数覆盖内核预算："
            f"`{100.0 * top_20_budget / kernel_budget:.2f}%`\n"
        )
        output.write(
            f"- TLB refill 地址：VA `0x{refill_va:x}` / "
            f"PA `0x{refill_pa:x}`\n\n"
        )
        output.write(
            f"- vCPU 工作量最大/最小：`{max(vcpu_budgets)}` / "
            f"`{min(vcpu_budgets)}`，变异系数 `{vcpu_cv:.3f}`\n"
        )
        output.write(
            f"- 已解析 Phase syscall / trap / 特权操作："
            f"`{len(phase_syscalls)}` / `{len(phase_traps)}` / "
            f"`{len(phase_special)}`\n\n"
        )
        output.write("## Top 20 函数\n\n")
        output.write("| 排名 | 指令预算 | 内核占比 | 热块数 | 函数 |\n")
        output.write("|---:|---:|---:|---:|---|\n")
        for rank, (budget, block_count, _, name) in enumerate(
            function_rows[:20], 1
        ):
            output.write(
                f"| {rank} | {budget} | "
                f"{100.0 * budget / kernel_budget:.3f}% | "
                f"{block_count} | `{name}` |\n"
            )
        output.write("\n## Top syscall（按同步跨度预算）\n\n")
        output.write("| nr | 次数 | 同步配对 | 跨度预算 | 平均预算 |\n")
        output.write("|---:|---:|---:|---:|---:|\n")
        for number, count, pairs, span, average in phase_syscalls[:20]:
            output.write(
                f"| {number} | {count} | {pairs} | {span} | {average} |\n"
            )
        output.write("\n## 普通异常（按同步跨度预算）\n\n")
        output.write("| 类别 | 次数 | 占比 | 同步配对 | 跨度预算 | 平均预算 |\n")
        output.write("|---|---:|---:|---:|---:|---:|\n")
        for name, count, share, pairs, span, average in phase_traps:
            output.write(
                f"| {name} | {count} | {share:.2f}% | {pairs} | "
                f"{span} | {average} |\n"
            )
        output.write("\n## 内存原语\n\n")
        output.write("| 原语 | 总量 | 最大调用点 | 调用点量 | 占原语比例 |\n")
        output.write("|---|---:|---:|---:|---:|\n")
        for name, total_gb, top_ra, top_gb, top_share in memory_primitives:
            output.write(
                f"| {name} | {total_gb:.3f} GB | `0x{top_ra:x}` | "
                f"{top_gb:.3f} GB | {top_share:.1f}% |\n"
            )

    print(report_path)


if __name__ == "__main__":
    main()
