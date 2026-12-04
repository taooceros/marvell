#!/usr/bin/env python3
"""Plot MRV-345 Intel VT-d IOMMU isolation verification results."""
import json
from pathlib import Path
import matplotlib.pyplot as plt
import numpy as np

ROOT = Path(__file__).resolve().parents[2]
DATA = ROOT / "logs" / "mrv-345-2026-12-04" / "results.json"
OUT_PNG = Path(__file__).with_suffix(".png")
OUT_SVG = Path(__file__).with_suffix(".svg")

with open(DATA) as f:
    res = json.load(f)

tests = res["tests"]
labels = [
    "1. DPI DMA\n已映射 IOVA",
    "2. DPI DMA\n未映射 VA",
    "3. PEM0 Store\n已映射 IOVA",
    "4. PEM0 Store\n未映射 VA",
    "5. DPI DMA\n故障后恢复",
]
written_pct = []
dmar_deltas = []
colors = []
for t in tests:
    if "verified_records" in t:
        written_pct.append(100.0 * t["verified_records"] / t["count"])
        colors.append("#2b6cb0")
    else:
        written_pct.append(100.0 * t["canary_bytes_modified"] / 65536.0)
        colors.append("#c53030")
    dmar_deltas.append(t["dmar0_irq_delta"])
import mrvplot
plt.rcParams["axes.unicode_minus"] = False

fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(10.5, 4.0), facecolor="white")
x = np.arange(len(labels))

bars1 = ax1.bar(x, written_pct, color=colors, width=0.55)
ax1.set_ylim(0, 118)
ax1.set_ylabel("主机内存写入校验通过率 (%)")
ax1.set_title("主机内存写入结果（已映射 64/64 vs 未映射 0/65536 B）")
ax1.set_xticks(x)
ax1.set_xticklabels(labels, fontsize=8.5)
ax1.grid(axis="y", linestyle="--", alpha=0.4)
for b, t in zip(bars1, tests):
    txt = f"{t['verified_records']}/{t['count']}" if "verified_records" in t else f"{t['canary_bytes_modified']} B"
    ax1.text(b.get_x() + b.get_width() / 2, b.get_height() + 3, txt, ha="center", va="bottom", fontsize=9, fontweight="bold")

bars2 = ax2.bar(x, dmar_deltas, color=["#718096" if d == 0 else "#c53030" for d in dmar_deltas], width=0.55)
ax2.set_ylim(0, 1.5)
ax2.set_yticks([0, 1])
ax2.set_ylabel("dmar0 硬件故障中断增量 (IRQ 37)")
ax2.set_title("Intel VT-d (dmar0, group 286) 硬件拦截中断")
ax2.set_xticks(x)
ax2.set_xticklabels(labels, fontsize=8.5)
ax2.grid(axis="y", linestyle="--", alpha=0.4)
for b, d in zip(bars2, dmar_deltas):
    ax2.text(b.get_x() + b.get_width() / 2, d + 0.06, f"+{d}" if d > 0 else "0", ha="center", va="bottom", fontsize=9.5, fontweight="bold")

fig.suptitle("MRV-345: saturn (Intel VT-d sm_on) + CN106 VF0 (0000:99:02.0) IOMMU 硬件隔离实证", fontsize=11, fontweight="bold")
fig.tight_layout()
fig.savefig(OUT_PNG, dpi=180, facecolor="white")
fig.savefig(OUT_SVG, facecolor="white")
print(f"Wrote {OUT_PNG} and {OUT_SVG}")
