#!/usr/bin/env python3
"""Turn one RV64 category plugin log into symbolized, machine-checkable evidence."""

from __future__ import annotations

import argparse
import bisect
import collections
import pathlib
import re


NM_RE = re.compile(r"^([0-9a-fA-F]+)\s+([tT])\s+(.+)$")
BLOCK_RE = re.compile(
    r"^\s*(\d+)\. pc=(0x[0-9a-f]+)\s+insn=\s*(\d+)\s+([\d.]+)%$"
)
TOTAL_RE = re.compile(
    r"^TOTAL\s*: insn=\s*(\d+) kern=\s*(\d+)\(\s*([\d.]+)%\) "
    r"trapU=\s*(\d+) trapK=\s*(\d+)"
)
CALLSITE_RE = re.compile(
    r"^CALLSITE primitive=(\S+) rank=(\d+) ra=(0x[0-9a-f]+) "
    r"bytes=(\d+) share=([\d.]+)%$"
)
PAIRING_RE = re.compile(
    r"^SYSCALL_PAIRING enter=(\d+) exit=(\d+) noreturn=(\d+) "
    r"pending=(\d+) replaced=(\d+) migrated=(\d+) result_read_failures=(\d+)$"
)
WINDOW_RE = re.compile(
    r"^OBS_WINDOW begin=(\d+) end=(\d+) read_failures=(\d+) "
    r"lookalikes=(\d+) active=(\d+)$"
)
COST_WINDOW_RE = re.compile(
    r"^OBS_COST_WINDOW begin=(\d+) end=(\d+) read_failures=(\d+) active=(\d+)$"
)


def load_symbols(path: pathlib.Path) -> tuple[list[int], dict[int, list[str]]]:
    aliases: dict[int, list[str]] = collections.defaultdict(list)
    for line in path.read_text(errors="replace").splitlines():
        match = NM_RE.match(line)
        if match:
            address = int(match.group(1), 16)
            aliases[address].append(match.group(3))
    return sorted(aliases), aliases


def canonical(names: list[str]) -> str:
    return min(names, key=lambda value: (len(value), value))


def resolve(
    address: int, addresses: list[int], aliases: dict[int, list[str]]
) -> tuple[int, int, str]:
    index = bisect.bisect_right(addresses, address) - 1
    if index < 0:
        return 0, address, "<unresolved>"
    base = addresses[index]
    return base, address - base, canonical(aliases[base])


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("log", type=pathlib.Path)
    parser.add_argument("symbols", type=pathlib.Path)
    parser.add_argument("outdir", type=pathlib.Path)
    parser.add_argument(
        "--allow-open-window",
        action="store_true",
        help="accept one intentional SIGINT prefix snapshot (begin=1,end=0,active=1)",
    )
    parser.add_argument(
        "--overview-only",
        action="store_true",
        help="analyze the lower-overhead overview plugin without syscall-cost data",
    )
    parser.add_argument(
        "--expected-lookalikes",
        type=int,
        default=0,
        help="require this exact number of rejected boundary-like writes",
    )
    args = parser.parse_args()

    lines = args.log.read_text(errors="replace").splitlines()
    total = None
    pairing = None
    window = None
    cost_window = None
    blocks: list[tuple[int, int, int, float]] = []
    callsites: list[tuple[str, int, int, int, float]] = []
    for line in lines:
        if match := TOTAL_RE.match(line):
            total = (
                int(match.group(1)),
                int(match.group(2)),
                float(match.group(3)),
                int(match.group(4)),
                int(match.group(5)),
            )
        elif match := BLOCK_RE.match(line):
            blocks.append(
                (
                    int(match.group(1)),
                    int(match.group(2), 16),
                    int(match.group(3)),
                    float(match.group(4)),
                )
            )
        elif match := CALLSITE_RE.match(line):
            callsites.append(
                (
                    match.group(1),
                    int(match.group(2)),
                    int(match.group(3), 16),
                    int(match.group(4)),
                    float(match.group(5)),
                )
            )
        elif match := PAIRING_RE.match(line):
            pairing = tuple(int(match.group(i)) for i in range(1, 8))
        elif match := WINDOW_RE.match(line):
            window = tuple(int(match.group(i)) for i in range(1, 6))
        elif match := COST_WINDOW_RE.match(line):
            cost_window = tuple(int(match.group(i)) for i in range(1, 5))

    if total is None or not blocks:
        raise SystemExit("missing RV64 total or kernel basic-block evidence")
    if args.overview_only:
        closed_window = window == (1, 1, 0, args.expected_lookalikes, 0)
        prefix_window = (
            args.allow_open_window
            and window == (1, 0, 0, args.expected_lookalikes, 1)
        )
    else:
        if pairing is None:
            raise SystemExit("missing TrapContext syscall pairing evidence")
        closed_window = (
            window == (1, 1, 0, args.expected_lookalikes, 0)
            and cost_window == (1, 1, 0, 0)
        )
        prefix_window = (
            args.allow_open_window
            and window == (1, 0, 0, args.expected_lookalikes, 1)
            and cost_window == (1, 0, 0, 1)
        )
    if not closed_window and not prefix_window:
        raise SystemExit(f"open or ambiguous observation window: {window=} {cost_window=}")
    if pairing is not None:
        enter, exited, noreturn, pending, replaced, _, read_failures = pairing
        if replaced or read_failures or enter != exited + noreturn + pending + read_failures:
            raise SystemExit(f"syscall lifecycle does not close: {pairing=}")
    addresses, aliases = load_symbols(args.symbols)
    if not addresses:
        raise SystemExit("empty matching ELF symbol table")

    args.outdir.mkdir(parents=True, exist_ok=True)
    functions: dict[int, dict[str, int | str]] = collections.defaultdict(
        lambda: {"insns": 0, "blocks": 0, "name": "<unresolved>"}
    )
    with (args.outdir / "kernel-basic-blocks.tsv").open("w") as output:
        output.write("rank\tpc\tinsns\tplugin_share_pct\tsymbol\toffset\tfunction\n")
        for rank, pc, insns, share in blocks:
            base, offset, name = resolve(pc, addresses, aliases)
            row = functions[base]
            row["insns"] = int(row["insns"]) + insns
            row["blocks"] = int(row["blocks"]) + 1
            row["name"] = name
            output.write(
                f"{rank}\t0x{pc:x}\t{insns}\t{share:.6f}\t0x{base:x}\t"
                f"0x{offset:x}\t{name}\n"
            )

    ordered_functions = sorted(
        (
            int(values["insns"]),
            int(values["blocks"]),
            base,
            str(values["name"]),
        )
        for base, values in functions.items()
    )
    ordered_functions.reverse()
    with (args.outdir / "kernel-functions.tsv").open("w") as output:
        output.write("rank\tinsns\tkernel_share_pct\tblocks\taddress\tfunction\n")
        for rank, (insns, count, base, name) in enumerate(ordered_functions, 1):
            share = 100.0 * insns / total[1] if total[1] else 0.0
            output.write(
                f"{rank}\t{insns}\t{share:.6f}\t{count}\t0x{base:x}\t{name}\n"
            )

    with (args.outdir / "memory-callsites.tsv").open("w") as output:
        output.write(
            "primitive\tplugin_rank\tra\tbytes\tprimitive_share_pct\t"
            "symbol\toffset\tfunction\n"
        )
        for primitive, rank, ra, byte_count, share in callsites:
            base, offset, name = resolve(ra, addresses, aliases)
            output.write(
                f"{primitive}\t{rank}\t0x{ra:x}\t{byte_count}\t{share:.6f}\t"
                f"0x{base:x}\t0x{offset:x}\t{name}\n"
            )

    with (args.outdir / "analysis.md").open("w") as output:
        output.write("# RV64 分类插件汇总\n\n")
        output.write(f"- guest 指令：`{total[0]}`\n")
        output.write(f"- 内核指令：`{total[1]}`（`{total[2]:.2f}%`）\n")
        output.write(f"- 用户/内核陷入：`{total[3]}` / `{total[4]}`\n")
        output.write(
            "- 观测边界："
            + (
                "`完整闭合`。\n"
                if closed_window
                else "`到达目标进度后主动 SIGINT 的前缀快照`；插件读取无失败。\n"
            )
        )
        if pairing is None:
            output.write("- syscall 配对：`overview-only` 模式未加载 syscall-cost 插件。\n")
        else:
            output.write(
                "- syscall 配对："
                f"entry `{enter}`，return `{exited}`，noreturn `{noreturn}`，"
                f"pending `{pending}`，migrated `{pairing[5]}`。\n"
            )
        output.write(f"- 符号化热点基本块：`{len(blocks)}`。\n")
        output.write(f"- 符号化内存原语调用点：`{len(callsites)}`。\n")


if __name__ == "__main__":
    main()
