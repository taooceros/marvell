"""MRV-323: Real-hardware BlueFlame (fenced / unfenced WC / MOVDIR64B) vs unpaced BAR0 MEMIC
on mercury (ConnectX-8 Gen5x16 mlx5_0 & ConnectX-5 Gen3x16 mlx5_2).
"""
import json
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

LOG = Path(__file__).resolve().parents[2] / "logs/mrv-323-2026-12-02/mercury_runs.jsonl"
rows = [json.loads(line) for line in LOG.read_text().splitlines() if line.strip()]

# Verify every plotted row is error-free
assert all(r["wc_errs"] == 0 and r["post_errs"] == 0 and r["corrupt"] == 0 for r in rows)

fig, axes = plt.subplots(1, 3, figsize=(14.4, 4.7))

# ---------------------------------------------------------------------------
# Panel (a): 1-core loaded latency (achieved Mpps vs p99 us)
# ---------------------------------------------------------------------------
ax = axes[0]
lat_curves = [
    ("mlx5_0", "bf_ibv", "CX-8 libmlx5 (逐包 SFENCE)", "#8c564b", "v", ":", 1.8),
    ("mlx5_0", "bf_fenced", "CX-8 BF 逐包 SFENCE", "#d62728", "s", "--", 2.0),
    ("mlx5_0", "bf_unfenced", "CX-8 BF 去逐包 SFENCE (B=16)", "#1f77b4", "o", "-", 2.2),
    ("mlx5_0", "bf_movdir64b", "CX-8 BF MOVDIR64B (B=16)", "#2ca02c", "^", "-.", 1.7),
    ("mlx5_2", "bf_fenced", "CX-5 BF 逐包 SFENCE", "#e377c2", "s", ":", 1.5),
    ("mlx5_2", "bf_unfenced", "CX-5 BF 去逐包 SFENCE (B=16)", "#17becf", "o", "--", 1.8),
]
for dev, mode, label, color, marker, ls, lw in lat_curves:
    sub = [r for r in rows if r["exp"] == "loaded_lat" and r["dev"] == dev and r["mode"] == mode]
    sub.sort(key=lambda r: r["offered_mpps"])
    xs = [r["achieved_mpps"] for r in sub]
    ys = [r["p99_us"] for r in sub]
    ax.plot(xs, ys, label=label, color=color, marker=marker, linestyle=ls, lw=lw, ms=4.5)

ax.axvline(6.89, color="#d62728", ls=":", lw=1.0, alpha=0.65)
ax.annotate(
    "逐包 SFENCE 饱和\nCX-8 6.89 / CX-5 6.79 Mpps",
    xy=(6.89, 3.48),
    xytext=(8.0, 3.45),
    fontsize=7.6,
    color="#b01e1e",
    arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.0),
)
ax.annotate(
    "去逐包 SFENCE:\nCX-8 14.9 / CX-5 14.5 Mpps",
    xy=(14.92, 3.08),
    xytext=(8.6, 0.85),
    fontsize=7.8,
    color="#1f77b4",
    fontweight="bold",
    arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.1),
)
ax.set_xlabel("单核实测双向吞吐 (Mpps)")
ax.set_ylabel("双向加载延迟 p99 (µs)")
ax.set_title("(a) 单核真实 BlueFlame 加载延迟 (64 B WQE)")
ax.set_xlim(0, 16.2)
ax.set_ylim(0.68, 4.15)
ax.legend(fontsize=6.6, loc="upper left", frameon=True)

# ---------------------------------------------------------------------------
# Panel (b): 1-8 core aggregate lossless BlueFlame throughput
# ---------------------------------------------------------------------------
ax = axes[1]
cores = [1, 2, 4, 8]
x = np.arange(len(cores))
mc_curves = [
    ("mlx5_0", "bf_ibv", "CX-8 libmlx5 (逐包 SFENCE)", "#8c564b", "v", ":"),
    ("mlx5_0", "bf_fenced", "CX-8 BF 逐包 SFENCE", "#d62728", "s", "--"),
    ("mlx5_0", "bf_unfenced", "CX-8 BF 去逐包 SFENCE (B=16)", "#1f77b4", "o", "-"),
    ("mlx5_0", "bf_movdir64b", "CX-8 BF MOVDIR64B (B=16)", "#2ca02c", "^", "-."),
    ("mlx5_2", "bf_fenced", "CX-5 BF 逐包 SFENCE", "#e377c2", "s", ":"),
    ("mlx5_2", "bf_unfenced", "CX-5 BF 去逐包 SFENCE (B=16)", "#17becf", "o", "--"),
]
for dev, mode, label, color, marker, ls in mc_curves:
    ys = [
        next(
            r["achieved_mpps"]
            for r in rows
            if r["exp"] == "multicore_l3" and r["dev"] == dev and r["mode"] == mode and r["cores"] == c
        )
        for c in cores
    ]
    ax.plot(x, ys, label=label, color=color, marker=marker, linestyle=ls, lw=2.0, ms=5.5)

ax.annotate("CX-8 144.7 Mpps\n(2.4× 逐包 SFENCE)", xy=(3, 144.66), xytext=(1.55, 136),
            fontsize=7.8, color="#1f77b4", fontweight="bold",
            arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.1))
ax.annotate("CX-5 79.1 Mpps", xy=(3, 79.12), xytext=(1.75, 92),
            fontsize=7.6, color="#0d8c99",
            arrowprops=dict(arrowstyle="->", color="#17becf", lw=1.0))
ax.annotate("逐包 SFENCE ~60.4 Mpps", xy=(3, 60.43), xytext=(1.3, 40),
            fontsize=7.6, color="#b01e1e",
            arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.0))

ax.set_xticks(x, [f"{c} 核" for c in cores])
ax.set_ylabel("多核总无损吞吐 (Mpps)")
ax.set_title("(b) 1–8 核真实 BlueFlame 扩展 (全零错误)")
ax.set_ylim(0, 165)
ax.legend(fontsize=6.9, loc="upper left", frameon=True)

# ---------------------------------------------------------------------------
# Panel (c): Neighbor 16 MiB L3 pointer-chase victim p99 (cpu8)
# ---------------------------------------------------------------------------
ax = axes[2]
l3_curves = [
    ("mlx5_2", "memic_unpaced", "CX-5 BAR0 无流控突发 (178 Mpps)", "#ff7f0e", "^", ":"),
    ("mlx5_0", "memic_unpaced", "CX-8 BAR0 无流控突发 (600 Mpps)", "#9467bd", "D", "--"),
    ("mlx5_0", "bf_unfenced", "CX-8 BF 去逐包 SFENCE+流控 (145 Mpps)", "#1f77b4", "o", "-"),
    ("mlx5_0", "bf_movdir64b", "CX-8 BF MOVDIR64B+流控 (142 Mpps)", "#2ca02c", "^", "-."),
    ("mlx5_2", "bf_unfenced", "CX-5 BF 去逐包 SFENCE+流控 (79 Mpps)", "#17becf", "s", "--"),
    ("mlx5_0", "bf_fenced", "CX-8 BF 逐包 SFENCE (60 Mpps)", "#d62728", "v", ":"),
]
for dev, mode, label, color, marker, ls in l3_curves:
    ys = [
        next(
            r["l3_p99_ns"]
            for r in rows
            if r["exp"] == "multicore_l3" and r["dev"] == dev and r["mode"] == mode and r["cores"] == c
        )
        for c in cores
    ]
    ax.plot(x, ys, label=label, color=color, marker=marker, linestyle=ls, lw=2.0, ms=5.5)

ax.annotate(
    "CX-5 无流控 8 核:\n600.4 ns (20.0×)",
    xy=(3, 600.37),
    xytext=(1.75, 435),
    fontsize=8.0,
    color="#b85a00",
    fontweight="bold",
    arrowprops=dict(arrowstyle="->", color="#ff7f0e", lw=1.2),
)
ax.annotate(
    "CX-8 无流控 8 核:\n182.4 ns (6.1×)",
    xy=(3, 182.36),
    xytext=(0.35, 290),
    fontsize=7.8,
    color="#6b3fa0",
    fontweight="bold",
    arrowprops=dict(arrowstyle="->", color="#9467bd", lw=1.1),
)
ax.annotate(
    "所有有流控 BlueFlame:\n29.3–30.0 ns (0% 慢化)",
    xy=(3, 29.94),
    xytext=(0.40, 125),
    fontsize=7.8,
    color="#1f77b4",
    fontweight="bold",
    arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.1),
)
ax.set_xticks(x, [f"{c} 核" for c in cores])
ax.set_ylabel("邻居核 16 MiB L3 延迟 p99 (ns)")
ax.set_title("(c) 邻居核 L3 干扰 (mercury Socket-0 cpu8)")
ax.set_ylim(0, 670)
ax.legend(fontsize=6.5, loc="upper left", frameon=True)

fig.suptitle(
    "MRV-323 (mercury 实卡): ConnectX-8 (Gen5×16) & ConnectX-5 (Gen3×16) BlueFlame 加载延迟与邻居 L3 干扰",
    fontsize=10.3,
    y=0.98,
)
save(fig, "mrv-323-mercury-blueflame")
