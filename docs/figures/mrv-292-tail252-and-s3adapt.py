#!/usr/bin/env python3
"""MRV-292 Figure:
Left panel: 256 B multi-line packet 1-TX-core throughput & ARM64 backend stall
            (toggle256 4x/3x NC strb + dsb st vs zero-NC-strb tail252, txpush & E2E).
Right panel: S3d vs S3l vs S3-Adaptive dual-objective trade-off (W=1 latency vs
             RX-saturated wc-sink/rx1 throughput + live no-restart W=1 recovery).
Reads directly from logs/mrv292-2026-12-01/summary.json.
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot

REPO = Path(__file__).resolve().parents[2]
SUMMARY = json.loads((REPO / "logs/mrv292-2026-12-01/summary.json").read_text())
CFG = SUMMARY["configs"]

fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.2, 4.6))

# ---------- Left Panel: 256 B 1-TX-core tail252 vs NC strb ----------
labels_a = [
    "4× NC strb\n+ dsb st\n(Push H=1)",
    "3× NC strb\n+ dsb st\n(Push H=1)",
    "tail252\n零 NC strb\n(Push H=1)",
    "4× NC strb\n(E2E W=1024)",
    "3× NC strb\n(E2E W=1024)",
    "tail252\n(E2E W=1024)",
]
keys_a = [
    "A1_txpush256_h1_toggle4",
    "A1_txpush256_h1_toggle3",
    "A1_txpush256_h1_tail252",
    "A2_resp256_w1024_h1_tog4",
    "A2_resp256_w1024_h1_tog3",
    "A2_resp256_w1024_h1_tail",
]
vals_a = [CFG[k]["mpps_med"] for k in keys_a]
gbps_a = [CFG[k]["wire_gbps_med"] for k in keys_a]
sb_a = [CFG[k]["tx_sb_med"] for k in keys_a]
colors_a = ["#9ca3af", "#6b7280", "#0f766e", "#cbd5e1", "#94a3b8", "#1d4ed8"]

x = np.arange(len(labels_a))
bars = ax1.bar(x, vals_a, width=0.58, color=colors_a, edgecolor="#1f2937", linewidth=0.7)
ax1.axhline(45.29, color="#dc2626", linestyle="--", linewidth=1.2, label="100GbE 256 B 线速 (45.29 Mpps)")
ax1.axvline(2.5, color="#d1d5db", linestyle=":", linewidth=1.0)
for b, v, g, sb in zip(bars, vals_a, gbps_a, sb_a):
    if v > 30:
        ax1.text(
            b.get_x() + b.get_width() / 2,
            v - 1.5,
            f"{v:.2f}\n({g:.1f}G)\nsb={sb:.0f}c",
            ha="center", va="top", fontsize=8.0, fontweight="bold", color="white",
        )
    else:
        ax1.text(
            b.get_x() + b.get_width() / 2,
            v + 0.9,
            f"{v:.2f}\n({g:.1f}G)\nsb={sb:.0f}c",
            ha="center", va="bottom", fontsize=7.8, color="#111827",
        )

ax1.set_xticks(x)
ax1.set_xticklabels(labels_a, fontsize=8.0)
ax1.set_ylabel("单卡 TX 核 256 B 吞吐 (Mpps，n=3 中位数)", fontsize=9.5)
ax1.set_ylim(0, 53.5)
ax1.set_title("A. 256 B 单卡 TX 核：零 NC strb tail252 vs 3×/4× NC strb\n(4-line 逐包验真 0 错包，W=1: 4.75 vs 4.95 µs)", fontsize=9.8, fontweight="bold")
ax1.legend(loc="upper left", fontsize=8.0, frameon=True)

# ---------- Right Panel: S3d vs S3l vs S3-Adaptive ----------
engines = ["S3d\n(零 LDADDA)", "S3l\n(零 CQE 写)", "S3-Adaptive\n(动态无税)", "S3-Adaptive\n高载→低载回切"]
w1_p50 = [
    CFG["B3_e2e_w1_s3d"]["p50_us_med"],
    CFG["B3_e2e_w1_s3l"]["p50_us_med"],
    CFG["B3_e2e_w1_s3adapt"]["p50_us_med"],
    CFG["B4_live_step3_w1_recov"]["p50_us_med"],
]
rx1_mpps = [
    CFG["B1_rx1_s3d"]["mpps_med"],
    CFG["B1_rx1_s3l"]["mpps_med"],
    CFG["B1_rx1_s3adapt"]["mpps_med"],
    None,
]
wc_mpps = [
    CFG["B2_wcsink_s3d"]["mpps_med"],
    CFG["B2_wcsink_s3l"]["mpps_med"],
    CFG["B2_wcsink_s3adapt"]["mpps_med"],
    None,
]

x2 = np.arange(len(engines))
w = 0.26

ax2_r = ax2.twinx()
ax2_r.spines["top"].set_visible(False)
ax2_r.grid(False)

# Bars for rx1 & wc-sink on left axis
b_rx = ax2.bar(x2[:3] - w / 2, rx1_mpps[:3], width=w, color="#94a3b8", edgecolor="#1f2937", linewidth=0.7, label="rx1 纯单核 RX (Mpps)")
b_wc = ax2.bar(x2[:3] + w / 2, wc_mpps[:3], width=w, color="#0f766e", edgecolor="#1f2937", linewidth=0.7, label="wc-sink 含写主机 (Mpps)")

for b, v in zip(b_rx, rx1_mpps[:3]):
    ax2.text(b.get_x() + b.get_width() / 2, v + 0.7, f"{v:.1f}", ha="center", va="bottom", fontsize=7.8, color="#334155")
for b, v in zip(b_wc, wc_mpps[:3]):
    ax2.text(b.get_x() + b.get_width() / 2, v + 0.7, f"{v:.1f}", ha="center", va="bottom", fontsize=7.8, fontweight="bold", color="#0f766e")

# W=1 latency markers on right axis
l_w1 = ax2_r.plot(x2, w1_p50, color="#dc2626", marker="D", markersize=7.5, linewidth=1.8, linestyle="-", label="W=1 空载 p50 (µs)", zorder=5)
for xi, lv in zip(x2, w1_p50):
    dy = 0.08 if lv > 4.7 else -0.11
    va = "bottom" if dy > 0 else "top"
    ax2_r.text(
        xi, lv + dy, f"{lv:.2f} µs",
        ha="center", va=va, fontsize=8.2, fontweight="bold", color="#b91c1c",
        bbox=dict(facecolor="white", alpha=0.88, edgecolor="none", pad=1.2), zorder=6,
    )

ax2.set_xticks(x2)
ax2.set_xticklabels(engines, fontsize=8.2)
ax2.set_ylabel("单核 RX 饱和吞吐 (Mpps, B=128)", fontsize=9.5)
ax2.set_ylim(50, 82)
ax2_r.set_ylabel("64 B E2E W=1 p50 延迟 (µs)", fontsize=9.5, color="#b91c1c")
ax2_r.set_ylim(4.15, 5.45)
ax2.set_title("B. S3d ↔ S3l 自适应无税切换 (64 B, R2 批量 prod_idx)\n兼得 S3d W=1 (4.55 µs, 0 ns 税) 与 S3l 饱和吞吐", fontsize=9.8, fontweight="bold")
h1, l1 = ax2.get_legend_handles_labels()
h2, l2 = ax2_r.get_legend_handles_labels()
ax2.legend(h1 + h2, l1 + l2, loc="lower right", fontsize=7.8, frameon=True)

out = mrvplot.save(fig, "mrv-292-tail252-and-s3adapt")
print(f"Saved {out}")
