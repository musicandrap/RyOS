#!/usr/bin/env python3
"""Compare two symbolized LA Phase2 plugin analysis directories.

This comparator deliberately uses work counters rather than plugin wall time.
"""

from __future__ import annotations

import csv
import re
import sys
from pathlib import Path


HOTSPOTS = {
    "memcpy": r"^memcpy$",
    "mailbox drain": r"drain_tlb_mailbox",
    "all vm-space tagged write paths": r"with_mut_vm_space_tag",
    "all BTree range descent": r"find_leaf_edges_spanning_range",
    "all BTree upper-bound descent": r"::upper_bound::|::upper_bound$",
    "TLB sync": r"tlb_sync_mask",
    "largest BTreeMap insert monomorphs": r"BTreeMap.*::insert",
    "memset": r"^memset$",
    "user task poll": r"UserTaskFut.*::poll",
    "TLB refill": r"^_tlb_fill$",
    "fault-around": r"fault_around_cached_file",
    "scope shootdown": r"tlb_shootdown_scope_addr_cause",
}


def parse_summary(path: Path) -> dict[str, float]:
    text = (path / "phase2-analysis.md").read_text()
    patterns = {
        "total": r"总 TB 指令预算：`(\d+)`",
        "kernel": r"内核 TB 指令预算：`(\d+)`",
        "trap_user": r"用户/内核普通异常：`(\d+)` / `(\d+)`",
        "vcpu_cv": r"变异系数 `([0-9.]+)`",
    }
    out: dict[str, float] = {}
    for key, pattern in patterns.items():
        match = re.search(pattern, text)
        if not match:
            raise SystemExit(f"{path}: missing summary field {key}")
        if key == "trap_user":
            out["trap_user"] = float(match.group(1))
            out["trap_kernel"] = float(match.group(2))
        else:
            out[key] = float(match.group(1))
    return out


def read_tsv(path: Path, key: str, value: str) -> dict[str, float]:
    with path.open(newline="") as stream:
        return {
            row[key]: float(row[value])
            for row in csv.DictReader(stream, delimiter="\t")
        }


def hotspot_budgets(path: Path) -> dict[str, float]:
    with (path / "phase2-functions.tsv").open(newline="") as stream:
        rows = list(csv.DictReader(stream, delimiter="\t"))
    return {
        label: sum(
            float(row["budget"])
            for row in rows
            if re.search(pattern, row["function"])
        )
        for label, pattern in HOTSPOTS.items()
    }


def read_meta(path: Path) -> dict[str, str]:
    for candidate in (path / "run.meta", path.parent / "run.meta"):
        if candidate.is_file():
            result: dict[str, str] = {}
            for line in candidate.read_text(errors="replace").splitlines():
                if "=" in line:
                    key, value = line.split("=", 1)
                    result[key] = value
            return result
    raise SystemExit(f"{path}: missing run.meta beside analysis directory")


def validate_provenance(
    baseline_path: Path, candidate_path: Path
) -> tuple[dict[str, str], dict[str, str]]:
    baseline = read_meta(baseline_path)
    candidate = read_meta(candidate_path)
    required_equal = (
        "master_sha256",
        "source_image_sha256",
        "docker_image_id",
        "topology",
        "phase_boundary",
        "analyzer_sha256",
    )
    for key in required_equal:
        if not baseline.get(key) or baseline.get(key) != candidate.get(key):
            raise SystemExit(
                f"provenance mismatch for {key}: "
                f"{baseline.get(key)!r} != {candidate.get(key)!r}"
            )
    if baseline.get("kernel_sha256") == candidate.get("kernel_sha256"):
        raise SystemExit("candidate kernel is identical to baseline")
    return baseline, candidate


def provenance_table(baseline: dict[str, str], candidate: dict[str, str]) -> None:
    print("\n## 来源闭合\n")
    print("| 字段 | 基线 | 候选 |")
    print("|---|---|---|")
    for key in (
        "master_sha256",
        "source_image_sha256",
        "docker_image_id",
        "topology",
        "phase_boundary",
        "analyzer_sha256",
        "kernel_sha256",
        "plugin_source_sha256",
        "ab_candidate_id",
    ):
        print(f"| {key} | `{baseline.get(key, '')}` | `{candidate.get(key, '')}` |")


def memory_totals(path: Path) -> dict[str, float]:
    with (path / "phase-memory.tsv").open(newline="") as stream:
        return {
            row["primitive"].lower() + "_gb": float(row["total_gb"])
            for row in csv.DictReader(stream, delimiter="\t")
        }


def delta(before: float, after: float) -> str:
    if before == 0:
        return "new" if after else "0.00%"
    return f"{100.0 * (after - before) / before:+.2f}%"


def value(number: float) -> str:
    return f"{number:.6f}" if 0 < abs(number) < 1 else f"{number:.0f}"


def table(title: str, before: dict[str, float], after: dict[str, float]) -> None:
    print(f"\n## {title}\n")
    print("| 指标 | 基线 | 候选 | 变化 |")
    print("|---|---:|---:|---:|")
    for key in sorted(set(before) | set(after)):
        old = before.get(key, 0.0)
        new = after.get(key, 0.0)
        print(f"| {key} | {value(old)} | {value(new)} | {delta(old, new)} |")


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: compare-la-phase-plugin.py BASELINE_DIR CANDIDATE_DIR")
    baseline = Path(sys.argv[1])
    candidate = Path(sys.argv[2])

    baseline_meta, candidate_meta = validate_provenance(baseline, candidate)
    provenance_table(baseline_meta, candidate_meta)
    table("总账", parse_summary(baseline), parse_summary(candidate))
    table("函数热点", hotspot_budgets(baseline), hotspot_budgets(candidate))
    table("内存原语字节量（GiB）", memory_totals(baseline), memory_totals(candidate))
    table(
        "特权操作",
        read_tsv(baseline / "phase-special.tsv", "operation", "kernel_count"),
        read_tsv(candidate / "phase-special.tsv", "operation", "kernel_count"),
    )
    table(
        "普通异常",
        read_tsv(baseline / "phase-traps.tsv", "name", "count"),
        read_tsv(candidate / "phase-traps.tsv", "name", "count"),
    )


if __name__ == "__main__":
    main()
