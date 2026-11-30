"""MRV-290 Figure 1: Full-range latency (W=1 + open-loop Poisson) and peak H=1 overhead."""
import json
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

ROOT = Path(__file__).resolve().parents[2]
SUMMARY = json.loads((ROOT / "logs/mrv290-2026-11-30/summary.json").read_text())
CONFIGS = SUMMARY["configs"]


def find_cfg(group, credit, stride=None, workload=None):
    for c in CONFIGS:
        if c["group"] != group or c["bidir_credit"] != credit:
            continue
        if stride is not None and c["credit_stride"] != stride:
            continue
        if workload is not None and c["workload"] != workload:
            continue
        return c
    raise KeyError((group, credit, stride, workload))


# ── Panel (a): W=1 + Poisson 10/40/60/80/85 Mpps ─────────────────────────────
POISSON_POINTS = [
    ("G1_w1", 0.22, "W=1"),
    ("G1_p10", 10.0, "10"),
    ("G1_p40", 40.0, "40"),
    ("G1_p60", 60.0, "60"),
    ("G1_p80", 80.0, "80"),
    ("G1_p85", 85.0, "85"),
]

xs = np.arange(len(POISSON_POINTS))
xlabels = [p[2] for p in POISSON_POINTS]

off_p50 = [find_cfg(g, "off")["p50_us_med"] for g, _, _ in POISSON_POINTS]
off_p99 = [find_cfg(g, "off")["p99_us_med"] for g, _, _ in POISSON_POINTS]

on256_p50 = [find_cfg(g, "on", stride=256)["p50_us_med"] for g, _, _ in POISSON_POINTS]
on256_p99 = [find_cfg(g, "on", stride=256)["p99_us_med"] for g, _, _ in POISSON_POINTS]

on64_w1 = find_cfg("G1_w1", "on", stride=64)
on64_p80 = find_cfg("G1_p80", "on", stride=64)

# ── Panel (b): Peak H=1 Cached & SYN Flood ───────────────────────────────────
g2_cac_off = find_cfg("G2_cac", "off")
g2_cac_256 = find_cfg("G2_cac", "on", stride=256)
g2_cac_64 = find_cfg("G2_cac", "on", stride=64)

g2_syn_off = find_cfg("G2_syn", "off")
g2_syn_256 = find_cfg("G2_syn", "on", stride=256)
g2_syn_64 = find_cfg("G2_syn", "on", stride=64)

fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.6, 4.9), gridspec_kw={"width_ratios": [1.12, 1.0]})

C_OFF = "#475569"
C_256 = "#2563eb"
C_64 = "#0891b2"

# Panel (a)
ax1.plot(xs, off_p50, "-o", color=C_OFF, lw=2.2, ms=6, label="off p50", zorder=3)
ax1.plot(xs, on256_p50, "-s", color=C_256, lw=2.0, ms=5.5, alpha=0.92, label="on@256 p50", zorder=4)
ax1.plot(xs, off_p99, "--o", color=C_OFF, lw=1.8, ms=5.5, alpha=0.85, label="off p99", zorder=3)
ax1.plot(xs, on256_p99, "--s", color=C_256, lw=1.8, ms=5.0, alpha=0.9, label="on@256 p99", zorder=4)

ax1.scatter([0, 4], [on64_w1["p50_us_med"], on64_p80["p50_us_med"]],
            marker="^", s=55, color=C_64, zorder=5, label="on@64 p50/p99")
ax1.scatter([0, 4], [on64_w1["p99_us_med"], on64_p80["p99_us_med"]],
            marker="^", s=55, facecolors="none", edgecolors=C_64, linewidths=1.6, zorder=5)

ax1.set_yscale("log")
ax1.set_ylim(2.4, 2800)
ax1.set_xticks(xs)
ax1.set_xticklabels(xlabels)
ax1.set_xlabel("开环泊松注入速率 (Mpps，左端为 W=1 闭环空载)", fontsize=10.5)
ax1.set_ylabel("端到端 RTT (µs，对数轴)", fontsize=10.5)
ax1.set_title("(a) 全段延迟曲线（split_4_4, H=1, Cached）", fontsize=11.5, fontweight="bold", pad=10)

ax1.annotate(
    f"W=1: {off_p50[0]:.2f} vs {on256_p50[0]:.2f} µs\n(Δ = 0.00 µs)",
    xy=(0, off_p50[0]),
    xytext=(0.75, 2.9),
    fontsize=9.2,
    fontweight="bold",
    color="#1e3a8a",
    bbox=dict(boxstyle="round,pad=0.25", fc="#eff6ff", ec="#93c5fd", lw=0.8),
    arrowprops=dict(arrowstyle="->", color="#2563eb", lw=1.0),
)
ax1.annotate(
    f"60 Mpps p50/p99\noff {off_p50[3]:.1f}/{off_p99[3]:.1f}\non  {on256_p50[3]:.1f}/{on256_p99[3]:.1f} µs",
    xy=(3, on256_p99[3]),
    xytext=(1.75, 115),
    fontsize=8.6,
    color="#334155",
    bbox=dict(boxstyle="round,pad=0.25", fc="#f8fafc", ec="#cbd5e1", lw=0.8),
    arrowprops=dict(arrowstyle="->", color="#64748b", lw=0.9),
)
ax1.annotate(
    f"85 Mpps 拐点重合\np50: {off_p50[5]:.1f} vs {on256_p50[5]:.1f} µs",
    xy=(5, on256_p50[5]),
    xytext=(3.2, 9.5),
    fontsize=8.8,
    color="#1e3a8a",
    bbox=dict(boxstyle="round,pad=0.25", fc="#eff6ff", ec="#93c5fd", lw=0.8),
    arrowprops=dict(arrowstyle="->", color="#2563eb", lw=0.9),
)
ax1.legend(loc="upper left", fontsize=8.5, ncol=2, frameon=True, framealpha=0.95)

# Panel (b)
groups = ["Cached\n(W=3072)", "SYN Flood\n(W=3072)"]
bx = np.arange(len(groups))
w = 0.25

vals_off = [g2_cac_off["mrps_med"], g2_syn_off["mrps_med"]]
vals_256 = [g2_cac_256["mrps_med"], g2_syn_256["mrps_med"]]
vals_64 = [g2_cac_64["mrps_med"], g2_syn_64["mrps_med"]]

err_off = [[g2_cac_off["mrps_med"] - g2_cac_off["mrps_min"], g2_syn_off["mrps_med"] - g2_syn_off["mrps_min"]],
           [g2_cac_off["mrps_max"] - g2_cac_off["mrps_med"], g2_syn_off["mrps_max"] - g2_syn_off["mrps_med"]]]
err_256 = [[g2_cac_256["mrps_med"] - g2_cac_256["mrps_min"], g2_syn_256["mrps_med"] - g2_syn_256["mrps_min"]],
           [g2_cac_256["mrps_max"] - g2_cac_256["mrps_med"], g2_syn_256["mrps_max"] - g2_syn_256["mrps_med"]]]
err_64 = [[g2_cac_64["mrps_med"] - g2_cac_64["mrps_min"], g2_syn_64["mrps_med"] - g2_syn_64["mrps_min"]],
          [g2_cac_64["mrps_max"] - g2_cac_64["mrps_med"], g2_syn_64["mrps_max"] - g2_syn_64["mrps_med"]]]

b1 = ax2.bar(bx - w, vals_off, width=w, color=C_OFF, label="off (基线)", yerr=err_off, capsize=3, error_kw={"lw": 1.0})
b2 = ax2.bar(bx, vals_256, width=w, color=C_256, label="on@256", yerr=err_256, capsize=3, error_kw={"lw": 1.0})
b3 = ax2.bar(bx + w, vals_64, width=w, color=C_64, label="on@64", yerr=err_64, capsize=3, error_kw={"lw": 1.0})

ax2.set_ylim(86.0, 96.8)
ax2.set_xticks(bx)
ax2.set_xticklabels(groups, fontsize=10.5)
ax2.set_ylabel("端到端吞吐 (Mpps)", fontsize=10.5)
ax2.set_title("(b) 满载吞吐与 PCIe 写入开销（split_4_4, H=1, n=3）", fontsize=11.5, fontweight="bold", pad=10)

cfgs_matrix = [
    (b1, [g2_cac_off, g2_syn_off], None),
    (b2, [g2_cac_256, g2_syn_256], [g2_cac_off, g2_syn_off]),
    (b3, [g2_cac_64, g2_syn_64], [g2_cac_off, g2_syn_off]),
]
for bars, cfgs, bases in cfgs_matrix:
    for idx, (bar, cfg) in enumerate(zip(bars, cfgs)):
        y = bar.get_height()
        y_top = max(y, cfg["mrps_max"])
        if bases is None:
            txt = f"{y:.2f}"
        else:
            delta_pct = (y - bases[idx]["mrps_med"]) / bases[idx]["mrps_med"] * 100.0
            txt = f"{y:.2f}\n({delta_pct:+.2f}%)"
        ax2.text(
            bar.get_x() + bar.get_width() / 2,
            y_top + 0.18,
            txt,
            ha="center",
            va="bottom",
            fontsize=8.3,
            fontweight="bold" if bases is not None else "normal",
            color="#1e293b",
        )
        ax2.text(
            bar.get_x() + bar.get_width() / 2,
            86.45,
            f"WCiLF\n{cfg['wcilf_per_pkt_med']:.4f}\nCPU {cfg['active_busy_pct_med']:.1f}%",
            ha="center",
            va="bottom",
            fontsize=7.6,
            color="white",
            fontweight="bold",
        )

ax2.legend(loc="upper left", fontsize=8.8, ncol=3, frameon=True, framealpha=0.95)

out = save(fig, "mrv-290-latency-and-overhead")
print(f"Saved {out}")
