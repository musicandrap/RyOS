#!/usr/bin/env python3
"""Render the core-scaling summary as a dependency-free monochrome SVG."""

from __future__ import annotations

import argparse
import csv
from pathlib import Path


def read_rows(path: Path) -> dict[str, list[dict[str, float]]]:
    grouped: dict[str, list[dict[str, float]]] = {"rv": [], "la": []}
    with path.open(encoding="utf-8", newline="") as source:
        for raw in csv.DictReader(source, delimiter="\t"):
            if raw["validity"] != "VALID":
                continue
            grouped[raw["arch"]].append(
                {
                    "smp": float(raw["smp"]),
                    "time": float(raw["phase2_elapsed_s"]),
                    "speedup": float(raw["speedup"]),
                    "mem_min": float(raw["phase2_mem_min_gib"]),
                    "mem_peak": float(raw["phase2_mem_max_gib"]),
                    "mem_mean": float(raw["phase2_mem_mean_gib"]),
                }
            )
    for rows in grouped.values():
        rows.sort(key=lambda row: row["smp"])
    if any(len(rows) != 3 for rows in grouped.values()):
        raise SystemExit("expected three VALID samples for each architecture")
    return grouped


def scale(value: float, low: float, high: float, start: float, span: float) -> float:
    return start + span * (value - low) / (high - low)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("summary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    data = read_rows(args.summary)

    width, height = 1536, 520
    panel_w, panel_h = 430, 330
    panel_x = [72, 553, 1034]
    top = 104
    styles = {
        "rv": ("RISC-V64", "#111111", "circle", ""),
        "la": ("LoongArch64", "#747474", "square", "7 5"),
    }
    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">',
        '<rect width="100%" height="100%" fill="#fff"/>',
        '<style>text{font-family:Arial,"Noto Sans CJK SC",sans-serif;fill:#202020}'
        '.title{font-size:20px;font-weight:600}.subtitle{font-size:13px;fill:#555}'
        '.axis{font-size:12px;fill:#4b4b4b}.panel{font-size:15px;font-weight:600}'
        '.legend{font-size:12px}.grid{stroke:#d8d8d8;stroke-width:1}'
        '.frame{stroke:#222;stroke-width:1.2;fill:none}</style>',
        f'<text class="title" x="{width/2}" y="34" text-anchor="middle">RyOS Phase2 core scaling</text>',
        f'<text class="subtitle" x="{width/2}" y="58" text-anchor="middle">12 GiB · quiet production kernel · fresh official IMG clones</text>',
    ]

    specs = [
        ("Phase2 elapsed time", "Seconds (lower is better)", "time", 1200.0, 3400.0),
        ("Speedup over one vCPU", "Speedup", "speedup", 0.8, 2.3),
        ("Observed QEMU memory", "GiB, mean and min–max", "memory", 1.4, 5.2),
    ]
    x_values = [1.0, 4.0, 8.0]

    for index, (title, ylabel, key, y_low, y_high) in enumerate(specs):
        left = panel_x[index]
        x0, y0 = left + 66, top + panel_h
        plot_w, plot_h = panel_w - 86, panel_h - 48
        parts.append(f'<text class="panel" x="{left + panel_w/2}" y="{top - 18}" text-anchor="middle">{title}</text>')
        for step in range(5):
            value = y_low + (y_high - y_low) * step / 4
            y = y0 - plot_h * step / 4
            parts.append(f'<line class="grid" x1="{x0}" y1="{y:.1f}" x2="{x0+plot_w}" y2="{y:.1f}"/>')
            parts.append(f'<text class="axis" x="{x0-9}" y="{y+4:.1f}" text-anchor="end">{value:.1f}</text>')
        parts.append(f'<path class="frame" d="M{x0} {top} V{y0} H{x0+plot_w}"/>')
        for value in x_values:
            x = scale(value, 1, 8, x0, plot_w)
            parts.append(f'<text class="axis" x="{x:.1f}" y="{y0+22}" text-anchor="middle">{int(value)}</text>')
        parts.append(f'<text class="axis" x="{x0+plot_w/2}" y="{y0+43}" text-anchor="middle">vCPU</text>')
        parts.append(f'<text class="axis" x="{left+13}" y="{top+plot_h/2}" text-anchor="middle" transform="rotate(-90 {left+13} {top+plot_h/2})">{ylabel}</text>')

        if key == "speedup":
            ideal = [(scale(x, 1, 8, x0, plot_w), y0 - scale(x, y_low, y_high, 0, plot_h)) for x in (1.0, y_high)]
            points = " ".join(f"{x:.1f},{y:.1f}" for x, y in ideal)
            parts.append(f'<polyline points="{points}" fill="none" stroke="#b5b5b5" stroke-width="1" stroke-dasharray="2 4"/>')

        for arch, rows in data.items():
            label, color, marker, dash = styles[arch]
            dash_attr = f' stroke-dasharray="{dash}"' if dash else ""
            if key != "memory":
                points = []
                for row in rows:
                    x = scale(row["smp"], 1, 8, x0, plot_w)
                    y = y0 - scale(row[key], y_low, y_high, 0, plot_h)
                    points.append((x, y))
                serialized = " ".join(f"{x:.1f},{y:.1f}" for x, y in points)
                parts.append(f'<polyline points="{serialized}" fill="none" stroke="{color}" stroke-width="2.2"{dash_attr}/>')
                for x, y in points:
                    if marker == "circle":
                        parts.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="4.7" fill="#fff" stroke="{color}" stroke-width="2"/>')
                    else:
                        parts.append(f'<rect x="{x-4.5:.1f}" y="{y-4.5:.1f}" width="9" height="9" fill="#fff" stroke="{color}" stroke-width="2"/>')
            else:
                offset = -7 if arch == "rv" else 7
                for row in rows:
                    x = scale(row["smp"], 1, 8, x0, plot_w) + offset
                    y_min = y0 - scale(row["mem_min"], y_low, y_high, 0, plot_h)
                    y_max = y0 - scale(row["mem_peak"], y_low, y_high, 0, plot_h)
                    y_mean = y0 - scale(row["mem_mean"], y_low, y_high, 0, plot_h)
                    parts.append(f'<path d="M{x:.1f} {y_min:.1f} V{y_max:.1f} M{x-4:.1f} {y_min:.1f} H{x+4:.1f} M{x-4:.1f} {y_max:.1f} H{x+4:.1f}" stroke="{color}" stroke-width="1.7" fill="none"/>')
                    parts.append(f'<circle cx="{x:.1f}" cy="{y_mean:.1f}" r="4.2" fill="{color}"/>')

        legend_y = height - 26
        for offset, arch in enumerate(("rv", "la")):
            label, color, _, dash = styles[arch]
            lx = left + 105 + offset * 145
            dash_attr = f' stroke-dasharray="{dash}"' if dash else ""
            parts.append(f'<line x1="{lx}" y1="{legend_y-4}" x2="{lx+30}" y2="{legend_y-4}" stroke="{color}" stroke-width="2"{dash_attr}/>')
            parts.append(f'<text class="legend" x="{lx+38}" y="{legend_y}">{label}</text>')

    parts.append('</svg>')
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text("\n".join(parts) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
