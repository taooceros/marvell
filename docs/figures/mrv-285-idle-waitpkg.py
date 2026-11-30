#!/usr/bin/env python3
"""MRV-285 Figure 2: Fixed-Rate Open-Loop Host CPU Occupancy (Axis 2A)
& R5 Low/Medium-Load Idle Occupancy (`UMONITOR/UMWAIT` vs `TPAUSE C0.2`) + SMT Reclamation (Axis 3/4).
Reads strictly from logs/mrv285-2026-11-30/summary.json (n=3 medians).
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot  # noqa: F401 - shared MRV CJK font & style

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
SUMMARY = json.loads((REPO / "logs/mrv285-2026-11-30/summary.json").read_text())
CFGS = SUMMARY["configs"]


def find(**kw):
    matches = []
    for c in CFGS:
        if all(c.get(k) == v for k, v in kw.items()):
            matches.append(c)
    if len(matches) != 1:
        raise KeyError(f"Expected 1 match for {kw}, got {len(matches)}")
    return matches[0]


def main():
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(13.6, 5.4), gridspec_kw={"width_ratios": [1.0, 1.08]})

    # =========================================================================
    # LEFT PANEL: Axis 2A Fixed-Rate Open-Loop 40/60/80 Mpps Host Active CPU %
    # =========================================================================
    rates = [40, 60, 80]
    opts = [
        ("r0", "R0 (MRV-284 H2 基线)", "#64748b", "o"),
        ("r1", "R1 (最小复位)", "#94a3b8", "s"),
        ("r2", "R2 (批量 prod_idx)", "#0d9488", "^"),
        ("r4", "R4 (R2 + 硬件 RSS 哈希)", "#0f766e", "D"),
    ]
    x = np.arange(len(rates))
    w = 0.19
    for idx, (opt, label, color, _) in enumerate(opts):
        vals = [find(group=f"A2_p{r}", topo="split_4_4", rx_opt=opt)["active_busy_pct_med"] for r in rates]
        pos = x + (idx - 1.5) * w
        bars = ax1.bar(pos, vals, width=w * 0.92, label=label, color=color,
                       edgecolor="#1e293b", linewidth=0.65, zorder=3)
        for b, v in zip(bars, vals):
            if opt in ("r0", "r4"):
                ax1.text(b.get_x() + b.get_width() / 2, v + 1.3, f"{v:.1f}%",
                         ha="center", va="bottom", fontsize=7.8, fontweight="bold",
                         color="#0f766e" if opt == "r4" else "#334155")

    for i, r in enumerate(rates):
        v0 = find(group=f"A2_p{r}", topo="split_4_4", rx_opt="r0")["active_busy_pct_med"]
        v4 = find(group=f"A2_p{r}", topo="split_4_4", rx_opt="r4")["active_busy_pct_med"]
        diff = round(v0, 1) - round(v4, 1)
        ax1.annotate(
            f"−{diff:.1f} pp",
            xy=(i + 1.5 * w, v4 + 6.5),
            xytext=(i + 0.35, max(v0, v4) + 10.5),
            ha="center", fontsize=8.3, fontweight="bold", color="#0f766e",
            arrowprops=dict(arrowstyle="->", color="#0f766e", lw=1.0),
        )

    ax1.set_xticks(x)
    ax1.set_xticklabels([f"{r} Mpps\n({r*0.672:.1f} Gbps 线速)" for r in rates], fontsize=9.2)
    ax1.set_ylim(0, 114)
    ax1.set_ylabel("单主机核活跃占用率 active_busy_pct（%）", fontsize=9.8, fontweight="bold")
    ax1.set_title("固定线速开环 Poisson 下单核占用率（Cached，H=1 cpu40）",
                  fontsize=10.3, fontweight="bold", pad=10)
    ax1.legend(loc="upper left", fontsize=8.2, frameon=True, facecolor="white", framealpha=0.92)
    ax1.grid(axis="y", alpha=0.35, zorder=0)
    ax1.grid(axis="x", visible=False)

    # =========================================================================
    # RIGHT PANEL: Axis 3/4 R5 Idle Occupancy (`MIPS` & SMT `cpu104` vs `p50`)
    # =========================================================================
    modes = [
        ("R2 自旋\n(off)", "off", 90000, "#64748b"),
        ("R5 UMWAIT\nC0.2", "c02", 90000, "#0284c7"),
        ("R5 TPAUSE\nC0.2 (1µs)", "tpause-c02", 2200, "#0d9488"),
        ("R5 TPAUSE\nC0.2 (5µs)", "tpause-c02", 11000, "#0f766e"),
    ]
    x2 = np.arange(len(modes))
    mips_10 = [find(group="A3_p10", topo="split_1_4", umwait=m[1], umwait_tsc=m[2], smt_co_run=False)["host_mips_med"] / 1000.0 for m in modes]
    smt_10 = [find(group="A3_smt10", topo="split_1_4", umwait=m[1], umwait_tsc=m[2], smt_co_run=True)["smt_reclaim_pct"] for m in modes]
    smt_1 = [find(group="A3_smt1", topo="split_1_4", umwait=m[1], umwait_tsc=m[2], smt_co_run=True)["smt_reclaim_pct"] for m in modes]
    w1_p50 = [find(group="A4_w1", topo="split_1_4", umwait=m[1], umwait_tsc=m[2])["p50_us_med"] for m in modes]
    p10_p50 = [find(group="A3_p10", topo="split_1_4", umwait=m[1], umwait_tsc=m[2], smt_co_run=False)["p50_us_med"] for m in modes]

    bw = 0.34
    b_m = ax2.bar(x2 - bw / 2, mips_10, width=bw, color=[m[3] for m in modes],
                  edgecolor="#1e293b", linewidth=0.7, zorder=3, label="cpu40 退休指令速率 (GIPS @ 10M)")
    for b, gips, lat in zip(b_m, mips_10, w1_p50):
        ax2.text(b.get_x() + b.get_width() / 2, gips + 0.35, f"{gips:.2f}G\nW1={lat:.2f}µs",
                 ha="center", va="bottom", fontsize=7.6, fontweight="bold", color="#0f172a", linespacing=1.05)

    ax2.set_ylim(0, max(mips_10) * 1.35)
    ax2.set_ylabel("cpu40 退休指令速率（GIPS，越低空转越少）", fontsize=9.5, fontweight="bold", color="#0f172a")
    ax2.set_xticks(x2)
    ax2.set_xticklabels([f"{m[0]}\n(10M p50={p:.2f}µs)" for m, p in zip(modes, p10_p50)], fontsize=8.0)

    ax2r = ax2.twinx()
    ax2r.spines["top"].set_visible(False)
    ax2r.plot(x2 + bw / 2, smt_10, color="#d97706", marker="o", linewidth=2.2, markersize=7,
              label="SMT 兄弟核 cpu104 算力保留 (% @ 10M)", zorder=5)
    ax2r.plot(x2 + bw / 2, smt_1, color="#b45309", marker="s", linestyle="--", linewidth=1.8, markersize=6,
              label="SMT 兄弟核 cpu104 算力保留 (% @ 1M)", zorder=5)
    for xi, s10, s1 in zip(x2 + bw / 2, smt_10, smt_1):
        ax2r.text(xi, s10 - 3.6, f"{s10:.1f}%", ha="center", va="top", fontsize=7.9, fontweight="bold", color="#b45309")
        ax2r.text(xi, s1 + 1.3, f"{s1:.1f}%", ha="center", va="bottom", fontsize=7.9, fontweight="bold", color="#92400e")
    ax2r.set_ylim(68, 108)
    ax2r.set_ylabel("同物理核 SMT 兄弟核 cpu104 算力保留（%）", fontsize=9.4, fontweight="bold", color="#b45309")

    h1, l1 = ax2.get_legend_handles_labels()
    h2, l2 = ax2r.get_legend_handles_labels()
    ax2.legend(h1 + h2, l1 + l2, loc="upper right", fontsize=7.6, frameon=True, facecolor="white", framealpha=0.92)
    ax2.set_title("R5 低中载硅片让渡：UMWAIT vs TPAUSE 退休指令与 SMT 算力回收",
                  fontsize=10.2, fontweight="bold", pad=10)
    ax2.grid(axis="y", alpha=0.32, zorder=0)
    ax2.grid(axis="x", visible=False)

    png = mrvplot.save(fig, "mrv-285-idle-waitpkg")
    print("Saved", png)


if __name__ == "__main__":
    main()
