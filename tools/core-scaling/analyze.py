#!/usr/bin/env python3
"""Aggregate quiet RyOS Phase2 core-scaling and instantaneous memory samples."""

from __future__ import annotations

import json
import re
import statistics
import sys
from pathlib import Path

UNITS = {
    "B": 1,
    "kB": 1000,
    "KB": 1000,
    "KiB": 1024,
    "MB": 1000**2,
    "MiB": 1024**2,
    "GB": 1000**3,
    "GiB": 1024**3,
}
EXPECTED = (("rv", 1), ("rv", 4), ("rv", 8), ("la", 1), ("la", 4), ("la", 8))


def parse_size(value: str) -> int:
    match = re.fullmatch(r"\s*([0-9.]+)\s*([A-Za-z]+)\s*", value)
    if not match or match.group(2) not in UNITS:
        raise ValueError(f"unsupported memory size: {value!r}")
    return round(float(match.group(1)) * UNITS[match.group(2)])


def parse_env(path: Path) -> dict[str, str]:
    values: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if "=" in raw:
            key, value = raw.split("=", 1)
            values[key] = value
    return values


def phase2_elapsed(values: dict[str, str]) -> float | None:
    for key in ("PHASE2_RESULT", "PHASE2_COMPILE"):
        match = re.search(r"elapsed_s=([0-9.]+)", values.get(key, ""))
        if match:
            return float(match.group(1))
    return None


def resources(path: Path) -> list[dict[str, object]]:
    samples: list[dict[str, object]] = []
    for number, raw in enumerate(path.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
        if number == 1 or not raw.strip():
            continue
        fields = raw.split("|")
        if len(fields) != 9:
            raise ValueError(f"{path}:{number}: expected 9 fields, got {len(fields)}")
        used, separator, limit = fields[4].partition(" / ")
        if not separator:
            raise ValueError(f"{path}:{number}: malformed memory usage {fields[4]!r}")
        sample = {
                "epoch": int(fields[0]),
                "iso": fields[1],
                "phase": fields[2],
                "cpu_percent": float(fields[3].rstrip("%")),
                "memory_bytes": parse_size(used),
                "memory_limit_bytes": parse_size(limit),
                "memory_percent": float(fields[5].rstrip("%")),
                "block_io": fields[6],
                "network_io": fields[7],
                "pids": int(fields[8]),
            }
        # A stopped container may be reported as `0B / 0B`, 0 PIDs. The raw
        # PSV retains it as exit evidence; exclude it from the running-QEMU
        # memory curve and all first/last/mean statistics.
        if sample["memory_limit_bytes"] == 0 and sample["pids"] == 0:
            continue
        samples.append(sample)
    return samples


def stats(samples: list[dict[str, object]]) -> dict[str, int | float | str]:
    if not samples:
        return {}
    values = [int(sample["memory_bytes"]) for sample in samples]
    return {
        "samples": len(values),
        "first_bytes": values[0],
        "last_bytes": values[-1],
        "min_bytes": min(values),
        "max_bytes": max(values),
        "mean_bytes": round(statistics.fmean(values)),
        "median_bytes": round(statistics.median(values)),
        "delta_bytes": values[-1] - values[0],
        "peak_iso": str(samples[values.index(max(values))]["iso"]),
    }


def gib(value: int | float | None) -> str:
    return "" if value is None else f"{float(value) / 1024**3:.6f}"


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("usage: analyze.py LOG_ROOT")
    root = Path(sys.argv[1])
    records: list[dict[str, object]] = []
    series = [
        "arch\tsmp\telapsed_from_run_s\tepoch\tiso\tphase\tcpu_percent\t"
        "memory_bytes\tmemory_gib\tmemory_percent\tpids"
    ]
    for run_dir in sorted((root / "runs").glob("*-smp*")):
        result_path = run_dir / "result.env"
        resource_path = run_dir / "resources.psv"
        if not result_path.exists() or not resource_path.exists():
            continue
        result = parse_env(result_path)
        samples = resources(resource_path)
        phase2_samples = [sample for sample in samples if sample["phase"] != "boot"]
        start = int(result.get("START_EPOCH", samples[0]["epoch"] if samples else 0))
        record: dict[str, object] = {
            "arch": result["ARCH"],
            "smp": int(result["SMP"]),
            "validity": result.get("VALIDITY", "UNKNOWN"),
            "validity_reason": result.get("VALIDITY_REASON", "missing"),
            "phase2_elapsed_s": phase2_elapsed(result),
            "wall_seconds": int(result.get("WALL_SECONDS", "0")),
            "max_sample_gap_seconds": int(result.get("MAX_SAMPLE_GAP_SECONDS", "0")),
            "all_memory": stats(samples),
            "phase2_memory": stats(phase2_samples),
        }
        records.append(record)
        for sample in samples:
            memory = int(sample["memory_bytes"])
            series.append(
                "\t".join(
                    (
                        str(record["arch"]), str(record["smp"]),
                        str(int(sample["epoch"]) - start), str(sample["epoch"]),
                        str(sample["iso"]), str(sample["phase"]),
                        f"{float(sample['cpu_percent']):.2f}", str(memory),
                        gib(memory), f"{float(sample['memory_percent']):.3f}",
                        str(sample["pids"]),
                    )
                )
            )

    valid_times: dict[tuple[str, int], float] = {}
    for record in records:
        if record["validity"] == "VALID" and record["phase2_elapsed_s"] is not None:
            valid_times[(str(record["arch"]), int(record["smp"]))] = float(record["phase2_elapsed_s"])

    rows = [
        "arch\tsmp\tvalidity\tvalidity_reason\tphase2_elapsed_s\tspeedup\tparallel_efficiency\t"
        "wall_seconds\tmax_sample_gap_seconds\tphase2_mem_first_gib\tphase2_mem_last_gib\t"
        "phase2_mem_delta_gib\tphase2_mem_min_gib\tphase2_mem_max_gib\tphase2_mem_mean_gib\tphase2_mem_median_gib\tphase2_samples"
    ]
    markdown = [
        "# RyOS 本地 Phase2 核数伸缩基线", "",
        "口径：最新官方公开 IMG 的全新克隆、12G、静默生产内核、无探针、无 QEMU 插件。", "",
        "| 架构 | vCPU | 有效性 | Phase2 (s) | 加速比 | 并行效率 | 内存首值 (GiB) | 末值 (GiB) | Δ (GiB) | 均值 (GiB) | 样本 |",
        "|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for record in sorted(records, key=lambda item: (str(item["arch"]), int(item["smp"]))):
        arch, smp = str(record["arch"]), int(record["smp"])
        elapsed = record["phase2_elapsed_s"]
        one = valid_times.get((arch, 1))
        speedup = one / float(elapsed) if one is not None and elapsed else None
        efficiency = speedup / smp if speedup is not None else None
        memory = record["phase2_memory"]
        assert isinstance(memory, dict)
        markdown.append(
            f"| {arch} | {smp} | {record['validity']} | "
            f"{float(elapsed):.2f}" if elapsed is not None else f"| {arch} | {smp} | {record['validity']} | —"
        )
        markdown[-1] += (
            f" | {speedup:.3f}" if speedup is not None else " | —"
        )
        markdown[-1] += (
            f" | {efficiency:.3f}" if efficiency is not None else " | —"
        )
        markdown[-1] += (
            f" | {gib(memory.get('first_bytes')) or '—'} | {gib(memory.get('last_bytes')) or '—'}"
            f" | {gib(memory.get('delta_bytes')) or '—'}"
            f" | {gib(memory.get('mean_bytes')) or '—'} | {memory.get('samples', 0)} |"
        )
        rows.append(
            "\t".join(
                (
                    arch, str(smp), str(record["validity"]), str(record["validity_reason"]),
                    f"{float(elapsed):.2f}" if elapsed is not None else "",
                    f"{speedup:.6f}" if speedup is not None else "",
                    f"{efficiency:.6f}" if efficiency is not None else "",
                    str(record["wall_seconds"]), str(record["max_sample_gap_seconds"]),
                    gib(memory.get("first_bytes")), gib(memory.get("last_bytes")),
                    gib(memory.get("delta_bytes")),
                    gib(memory.get("min_bytes")), gib(memory.get("max_bytes")),
                    gib(memory.get("mean_bytes")), gib(memory.get("median_bytes")),
                    str(memory.get("samples", 0)),
                )
            )
        )

    present = {(str(item["arch"]), int(item["smp"])) for item in records}
    missing = [f"{arch}:{smp}" for arch, smp in EXPECTED if (arch, smp) not in present]
    if missing:
        markdown.extend(("", f"未完成样本：{', '.join(missing)}。"))
    (root / "analysis.json").write_text(json.dumps(records, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    (root / "summary.tsv").write_text("\n".join(rows) + "\n", encoding="utf-8")
    (root / "memory-series.tsv").write_text("\n".join(series) + "\n", encoding="utf-8")
    (root / "summary.md").write_text("\n".join(markdown) + "\n", encoding="utf-8")
    print(f"wrote {len(records)} run(s) under {root}; missing={','.join(missing) or 'none'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
