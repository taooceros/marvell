"""MRV-322: Cache-Discard hierarchy microbenchmark (L1/L2/L3 residency: DirectPush MOVDIR64B vs DMA)."""
import json
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

LOG = Path(__file__).resolve().parents[2] / "logs/mrv-322-2026-12-01/runs.jsonl"
rows = [json.loads(line) for line in LOG.read_text().splitlines() if line.strip()]
assert len(rows) == 63 and all(r["lost"] == 0 and r["corrupt"] == 0 for r in rows)

sizes = [64, 128, 256, 512, 1024, 2048, 4096]
x = np.arange(len(sizes))
xlabels = ["64 B", "128 B", "256 B", "512 B", "1 KiB", "2 KiB", "4 KiB"]

by_key = {(r["cache"], r["path"], r["msg_bytes"]): r for r in rows}

fig, axes = plt.subplots(1, 3, figsize=(13.5, 4.6))

# Panel (a): CPU cycles/pkt vs packet size (L2 1 MiB representative, plus L1/L3 shaded band)
ax = axes[0]
styles = [
    ("directpush", "DirectPush (MOVDIR64B)", "#1f77b4", "o", "-"),
    ("dma_ring", "Coherent DMA Ring (DDIO)", "#2ca02c", "s", "--"),
    ("dma_evict", "Cache-Evict + DMA (CLFLUSHOPT)", "#d62728", "^", ":"),
]
for path, label, color, marker, ls in styles:
    y_l2 = [by_key[("L2", path, s)]["cyc_pkt"] for s in sizes]
    y_l1 = [by_key[("L1", path, s)]["cyc_pkt"] for s in sizes]
    y_l3 = [by_key[("L3", path, s)]["cyc_pkt"] for s in sizes]
    ax.plot(x, y_l2, label=label, color=color, marker=marker, linestyle=ls, lw=2.0, ms=5.5)
    ax.fill_between(x, np.minimum(y_l1, y_l3), np.maximum(y_l1, y_l3), color=color, alpha=0.12)
ax.axvline(3.0, color="#666666", ls="--", lw=1.0, alpha=0.8)
ax.annotate("512 B 交叉点\n(DirectPush vs DDIO DMA)", xy=(3.0, 588), xytext=(1.35, 1650),
            fontsize=8.5, arrowprops=dict(arrowstyle="->", color="#555555", lw=1.0))
ax.set_xticks(x, xlabels, rotation=25)
ax.set_ylabel("主机 CPU cycles / pkt (越低越好)")
ax.set_title("(a) 每包 CPU 周期 (L1/L2/L3 范围)")
ax.legend(fontsize=7.8, loc="upper left", frameon=True)

# Panel (b): Throughput (Gbps) across L1 / L2 / L3 at 64 B, 512 B, 4 KiB
ax = axes[1]
for path, label, color, marker, ls in styles:
    y_l3 = [by_key[("L3", path, s)]["gbps"] for s in sizes]
    ax.plot(x, y_l3, label=label, color=color, marker=marker, linestyle=ls, lw=2.0, ms=5.5)
ax.axvline(3.0, color="#666666", ls="--", lw=1.0, alpha=0.8)
ax.set_xticks(x, xlabels, rotation=25)
ax.set_ylabel("单核有效吞吐 (Gbps)")
ax.set_title("(b) L3 (32 MiB) 驻留有效吞吐")
ax.legend(fontsize=7.8, loc="upper left", frameon=True)

# Panel (c): DRAM traffic (Read + Write B/pkt) from Socket-1 IMC CAS counters (L3 32 MiB)
ax = axes[2]
for path, label, color, marker, ls in styles:
    y_dram = [
        by_key[("L3", path, s)]["dram_rd_b_pkt"] + by_key[("L3", path, s)]["dram_wr_b_pkt"]
        for s in sizes
    ]
    ax.plot(x, y_dram, label=label, color=color, marker=marker, linestyle=ls, lw=2.0, ms=5.5)
ax.set_yscale("log")
ax.set_xticks(x, xlabels, rotation=25)
ax.set_ylabel("主机 IMC DRAM 流量 (B/pkt, 对数)")
ax.set_title("(c) 主机 DRAM 读写流量 (L3 32 MiB)")
ax.legend(fontsize=7.8, loc="upper left", frameon=True)
fig.suptitle(
    "MRV-322: Cache-Discard 层次微基准 (saturn cpu40 3.9 GHz / 2.2 GHz uncore ⇄ CN106 4C, B=16, 63/63 零错)",
    fontsize=10.5,
    y=0.98,
)
save(fig, "mrv-322-cache-discard")
