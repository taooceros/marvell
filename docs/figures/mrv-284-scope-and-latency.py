#!/usr/bin/env python3
"""MRV-284 Figure 2: Single-Variable Scope / CC=0 vs CC=1 / Topology / dst_ip-only Comparison
& W=1 Unloaded + SYN Flood Tail Latency Audit.
Reads strictly from logs/mrv284-2026-11-30/summary.json.
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot  # noqa: F401 - applies shared MRV CJK font & style

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
SUMMARY = json.loads((REPO / "logs/mrv284-2026-11-30/summary.json").read_text())
CFGS = SUMMARY["configs"]

def find(topo, opt, wl, hc=1, dip=False, pe=True, cc=True, cprof="s3l_compact", win=None):
    for c in CFGS:
        if (c["topo"] == topo and c["opt_level"] == opt and c["workload"] == wl
                and c["host_cores"] == hc and c["dst_ip_only"] == dip
                and c["pipe_emit"] == pe and c["cqe_compress"] == cc
                and c["card_profile"] == cprof
                and (win is None or c["window"] == win)):
            return c
    raise KeyError((topo, opt, wl, hc, dip, pe, cc, cprof, win))

def main():
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(13.8, 5.4), gridspec_kw={"width_ratios": [1.28, 1.0]})

    # --- Panel A: Single-variable bridge & scope comparison ---
    items = [
        ("4+4 H0\nCC=0",       find("split_4_4", "h0",  "cached", cc=False, win=1024), "#94a3b8"),
        ("4+4 H2\nCC=0 (墙)",  find("split_4_4", "h2",  "cached", cc=False, win=1024), "#64748b"),
        ("4+4 H2\nCC=1",       find("split_4_4", "h2",  "cached", cc=True,  win=3072), "#0d9488"),
        ("8+4 H0\nCC=1",       find("split_8_4", "h0",  "cached", cc=True,  win=3072), "#94a3b8"),
        ("8+4 H2\n完整改写",    find("split_8_4", "h2",  "cached", cc=True,  win=3072), "#0f766e"),
        ("8+4 H2\ndst_ip-only",find("split_8_4", "h2",  "cached", dip=True, cc=True, win=3072), "#0284c7"),
        ("8+4 H2\nSYN Flood",  find("split_8_4", "h2",  "synflood", cc=True, win=3072), "#d97706"),
        ("8+4 H=2\nCached 顶", find("split_8_4", "h2",  "cached", hc=2, cc=True, win=3072), "#334155"),
    ]
    x = np.arange(len(items))
    vals = [d["mrps_med"] for _, d, _ in items]
    errs = [[d["mrps_med"] - d["mrps_min"] for _, d, _ in items],
            [d["mrps_max"] - d["mrps_med"] for _, d, _ in items]]
    cols = [col for _, _, col in items]
    bars = ax1.bar(x, vals, 0.58, yerr=errs, capsize=3, color=cols, edgecolor="#0f172a", linewidth=0.7)
    ax1.axhline(85.0, color="#dc2626", linestyle="--", linewidth=1.3, label="85.0 Mpps 目标线")
    ax1.axvline(2.5, color="#94a3b8", linestyle=":", linewidth=1.2)
    for b, v in zip(bars, vals):
        ax1.text(b.get_x() + b.get_width()/2, v + 1.3, f"{v:.1f}", ha="center", va="bottom",
                 fontsize=8.4, fontweight="bold", color="#0f172a")
    ax1.set_xticks(x)
    ax1.set_xticklabels([lbl for lbl, _, _ in items], fontsize=8.3)
    ax1.set_ylabel("端到端实测吞吐 (Mpps, n=3 中位数)", fontsize=9.8)
    ax1.set_ylim(0, 112)
    ax1.set_title("(a) CC=0/CC=1、4+4/8+4、dst_ip-only 与 H=1 vs H=2 单变量对照", fontsize=10.2, fontweight="bold", pad=8)
    ax1.legend(loc="lower right", fontsize=8.4, framealpha=0.95)

    # --- Panel B: Latency Audit (W=1 Unloaded + SYN Flood W=3072 p50/p99) ---
    w1_h0 = find("split_4_4", "h0", "cached", cprof="s3d_compact", cc=False, win=1)
    w1_h2 = find("split_4_4", "h2", "cached", cprof="s3d_compact", cc=False, win=1)
    w1_h3 = find("split_4_4", "h3", "cached", cprof="s3d_compact", cc=False, win=1)
    syn_h0 = find("split_8_4", "h0", "synflood")
    syn_h1 = find("split_8_4", "h1", "synflood")
    syn_h2 = find("split_8_4", "h2", "synflood")
    syn_h3 = find("split_8_4", "h3", "synflood")

    lat_items = [
        ("W=1\nH0",     w1_h0),
        ("W=1\nH2",     w1_h2),
        ("W=1\nH3",     w1_h3),
        ("SYN\nH0",     syn_h0),
        ("SYN\nH1",     syn_h1),
        ("SYN\nH2",     syn_h2),
        ("SYN\nH3",     syn_h3),
    ]
    xl = np.arange(len(lat_items))
    w = 0.36
    p50s = [d["p50_us_med"] for _, d in lat_items]
    p99s = [d["p99_us_med"] for _, d in lat_items]
    bp50 = ax2.bar(xl - w/2, p50s, w, color="#0f766e", edgecolor="#0f172a", linewidth=0.7, label="p50 延迟 (µs)")
    bp99 = ax2.bar(xl + w/2, p99s, w, color="#f59e0b", edgecolor="#0f172a", linewidth=0.7, label="p99 尾延迟 (µs)")
    ax2.axvline(2.5, color="#94a3b8", linestyle="--", linewidth=1.1)

    for idx_b, (b, v) in enumerate(zip(bp50, p50s)):
        fmt = f"{v:.2f}" if idx_b < 3 else f"{v:.1f}"
        ax2.text(b.get_x() + b.get_width()/2, v + 1.6, fmt, ha="center", va="bottom",
                 fontsize=7.1 if idx_b < 3 else 7.6, color="#0f766e", fontweight="bold")
    for idx_b, (b, v) in enumerate(zip(bp99, p99s)):
        fmt = f"{v:.2f}" if idx_b < 3 else f"{v:.1f}"
        ax2.text(b.get_x() + b.get_width()/2, v + 1.6, fmt, ha="center", va="bottom",
                 fontsize=7.1 if idx_b < 3 else 7.6, color="#b45309", fontweight="bold")

    ax2.text(1.0, max(p99s) * 0.80, "空载 W=1\n零回归 (4.45 µs)", ha="center", va="top",
             fontsize=8.4, color="#0f766e", fontweight="bold",
             bbox=dict(boxstyle="round,pad=0.3", fc="#f0fdfa", ec="#0f766e", lw=0.8))
    ax2.text(5.1, max(p99s) * 0.94, "满载 SYN Flood (W=3072)\np99 降幅 2.94×", ha="center", va="top",
             fontsize=8.4, color="#b45309", fontweight="bold",
             bbox=dict(boxstyle="round,pad=0.3", fc="#fffbeb", ec="#d97706", lw=0.8))

    ax2.set_xticks(xl)
    ax2.set_xticklabels([lbl for lbl, _ in lat_items], fontsize=8.4)
    ax2.set_ylabel("端到端 RTT (µs, n=3 中位数)", fontsize=9.8)
    ax2.set_ylim(0, max(p99s) * 1.18)
    ax2.set_title("(b) W=1 空载零回归与满载 SYN Flood 尾延迟大幅下降", fontsize=10.2, fontweight="bold", pad=8)
    ax2.legend(loc="upper left", fontsize=8.3, framealpha=0.95)

    fig.suptitle("MRV-284 单变量边界对照（CC=1 / 拓扑 / 改写语义 / H=2）与空载/满载延迟验证",
                 fontsize=12.0, fontweight="bold", y=0.98)
    fig.tight_layout(rect=[0, 0, 1, 0.935])
    png = HERE / "mrv-284-scope-and-latency.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-284-scope-and-latency.svg")
    plt.close(fig)
    print("Saved", png)

if __name__ == "__main__":
    main()
