"""MRV-323: BlueFlame (fenced / unfenced WC) vs DirectPush loaded latency & neighbor L3 interference."""
import json
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

LOG = Path(__file__).resolve().parents[2] / "logs/mrv-323-2026-12-01/runs.jsonl"
rows = [json.loads(line) for line in LOG.read_text().splitlines() if line.strip()]

fig, axes = plt.subplots(1, 3, figsize=(13.8, 4.5))

styles = [
    ("bf_fenced", "BlueFlame (逐包 SFENCE)", "#d62728", "s", "--"),
    ("bf_unfenced", "BlueFlame (无 fence / 无流控)", "#ff7f0e", "^", ":"),
    ("directpush", "DirectPush (MOVDIR64B + 流控)", "#1f77b4", "o", "-"),
]

# Panel (a): 1-core loaded latency (achieved Mpps vs p99 us)
ax = axes[0]
for mode, label, color, marker, ls in styles:
    sub = [r for r in rows if r["exp"] == "loaded_lat" and r["mode"] == mode]
    sub.sort(key=lambda r: r["offered_mpps"])
    # Plot offered vs achieved & p99
    xs = [r["achieved_mpps"] for r in sub]
    ys = [r["p99_us"] for r in sub]
    ax.plot(xs, ys, label=label, color=color, marker=marker, linestyle=ls, lw=2.0, ms=5.5)
ax.axvline(5.83, color="#d62728", ls=":", lw=1.0, alpha=0.7)
ax.annotate("逐包 SFENCE 饱和\n(5.83 Mpps)", xy=(5.83, 1.095), xytext=(2.2, 1.48),
            fontsize=8.2, color="#b01e1e", arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.0))
ax.set_xlabel("实测单核双向吞吐 (Mpps)")
ax.set_ylabel("双向加载延迟 p99 (µs)")
ax.set_title("(a) 单核加载延迟曲线 (H=1, 64 B)")
ax.set_ylim(0.85, 1.80)
ax.legend(fontsize=7.6, loc="upper left", frameon=True)

# Panel (b): Multi-core aggregate verified throughput (1-8 host cores)
ax = axes[1]
cores = [1, 2, 4, 8]
x = np.arange(len(cores))
w = 0.26
for idx, (mode, label, color, _, _) in enumerate(styles):
    vals = []
    for c in cores:
        r = next(r for r in rows if r["exp"] == "multicore_l3" and r["mode"] == mode and r["cores"] == c)
        # Show verified lossless throughput for bf_fenced & directpush; raw push rate hatched for bf_unfenced
        vals.append(r["achieved_mpps"])
    bars = ax.bar(x + (idx - 1) * w, vals, width=w, label=label, color=color,
                  alpha=0.55 if mode == "bf_unfenced" else 0.9,
                  hatch="///" if mode == "bf_unfenced" else None, edgecolor="black", lw=0.6)
    if mode == "bf_unfenced":
        ax.text(x[3] + (idx - 1) * w, vals[3] + 4, "有丢包/\n覆盖!", ha="center", va="bottom",
                fontsize=7.3, color="#b85a00", fontweight="bold")
ax.set_xticks(x, [f"{c} 核" for c in cores])
ax.set_ylabel("多核总推送速率 (Mpps)")
ax.set_title("(b) 多核吞吐扩展 (斜线=无流控有丢包)")
ax.set_ylim(0, 205)
ax.legend(fontsize=7.4, loc="upper left", frameon=True)

# Panel (c): Co-located neighbor 16 MiB L3 pointer-chase p99 latency & CHA occupancy
ax = axes[2]
for mode, label, color, marker, ls in styles:
    sub = [next(r for r in rows if r["exp"] == "multicore_l3" and r["mode"] == mode and r["cores"] == c) for c in cores]
    ys = [r["l3_p99_ns"] for r in sub]
    ax.plot(x, ys, label=label, color=color, marker=marker, linestyle=ls, lw=2.2, ms=6.0)
    if mode == "bf_unfenced":
        ax.annotate(f"612.8 ns (18.9×)\nCHA={sub[3]['cha_occ']:.0f}",
                    xy=(3, sub[3]["l3_p99_ns"]), xytext=(1.45, 500),
                    fontsize=8.2, color="#b85a00", fontweight="bold",
                    arrowprops=dict(arrowstyle="->", color="#ff7f0e", lw=1.2))
    if mode == "directpush":
        ax.annotate(f"32.4 ns (0% 慢化)\nCHA={sub[3]['cha_occ']:.0f}",
                    xy=(3, sub[3]["l3_p99_ns"]), xytext=(1.35, 115),
                    fontsize=8.2, color="#1f77b4", fontweight="bold",
                    arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.2))
ax.set_xticks(x, [f"{c} 核" for c in cores])
ax.set_ylabel("邻居核 16 MiB L3 延迟 p99 (ns)")
ax.set_title("(c) 邻居核 L3 干扰 (cpu48 指针追踪)")
ax.set_ylim(0, 680)
ax.legend(fontsize=7.6, loc="upper left", frameon=True)

fig.suptitle(
    "MRV-323: BlueFlame (有/无 SFENCE) vs DirectPush 加载延迟与多核 L3 干扰 (saturn Socket-1 ⇄ CN106 4C)",
    fontsize=10.5,
    y=0.98,
)
save(fig, "mrv-323-blueflame-loaded-lat")
