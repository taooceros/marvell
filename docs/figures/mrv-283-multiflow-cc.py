#!/usr/bin/env python3
"""MRV-283 Secondary Figure: Group M Multiflow Core Reduction + CX-5 RX CQE Compression Breakthrough
and W = 1 Unloaded Latency Pareto Frontier (0-LDADDA Peek vs LDADDA vs S4).

Reads raw logs/mrv283-2026-11-30/runs.jsonl (n = 3 verified replicates) and writes:
  docs/figures/mrv-283-multiflow-cc.{png,svg}
"""
import json
import pathlib
import statistics
import sys
from collections import defaultdict

import matplotlib.pyplot as plt
import numpy as np

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
import mrvplot  # noqa: E402,F401

RUNS = REPO / "logs" / "mrv283-2026-11-30" / "runs.jsonl"
MRV282_16RX_MPPS = 84.83  # Verified MRV-282 16 RX + 4 TX (20 card cores, CC=0)


def load_groups():
    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    grp = defaultdict(list)
    for r in recs:
        key = (
            r.get("group", ""),
            r["topo"],
            r["profile"],
            r["workload"],
            r["host_cores"],
            r["window"],
            bool(r.get("single_flow", False)),
            bool(r.get("cqe_compress", False)),
            bool(r.get("wc_sink", False)),
        )
        grp[key].append(r)
    return grp


def med_err(grp, key, fn):
    vals = [fn(r) for r in grp[key]]
    m = statistics.median(vals)
    return m, m - min(vals), max(vals) - m


def main():
    grp = load_groups()
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(14.2, 5.2), gridspec_kw={"width_ratios": [1.35, 1.0]})

    mf_items = [
        ("MRV-282\n16RX+4TX\nCC=0", None, "#95a5a6"),
        ("2RX+4TX\nH=2\nCC=0", ("M_mf", "split_2_4", "s3l_compact", "cached", 2, 1536, False, False, False), "#5dade2"),
        ("4RX+4TX\nH=1\nCC=0", ("M_mf", "split_4_4", "s3l_compact", "cached", 1, 1024, False, False, False), "#3498db"),
        ("4RX+4TX\nH=4 缓存\nCC=0", ("M_mf", "split_4_4", "s3l_compact", "cached", 4, 1536, False, False, False), "#2e86c1"),
        ("8RX+4TX\nH=4 缓存\nCC=0", ("M_mf", "split_8_4", "s3l_compact", "cached", 4, 1536, False, False, False), "#1f618d"),
        ("4RX+4TX\nW1536\nCC=1", ("M_mf_cc", "split_4_4", "s3l_compact", "cached", 4, 1536, False, True, False), "#f39c12"),
        ("4RX+4TX\nW3072 缓存\nCC=1", ("M_mf_cc", "split_4_4", "s3l_compact", "cached", 4, 3072, False, True, False), "#e67e22"),
        ("4RX+4TX\nW3072 SYN\nCC=1", ("M_mf_cc", "split_4_4", "s3l_compact", "synflood", 4, 3072, False, True, False), "#d35400"),
        ("8RX+4TX\nW3072 缓存\nCC=1", ("M_mf_cc", "split_8_4", "s3l_compact", "cached", 4, 3072, False, True, False), "#c0392b"),
        ("8RX+4TX\nW3072 SYN\nCC=1", ("M_mf_cc", "split_8_4", "s3l_compact", "synflood", 4, 3072, False, True, False), "#922b21"),
    ]
    xm = np.arange(len(mf_items))
    vals, lo, hi, cols = [], [], [], []
    for _, key, col in mf_items:
        cols.append(col)
        if key is None:
            vals.append(MRV282_16RX_MPPS)
            lo.append(0.0)
            hi.append(0.0)
        else:
            m, l, h = med_err(grp, key, lambda r: r["eff_mrps"])
            vals.append(m)
            lo.append(l)
            hi.append(h)

    ax1.bar(
        xm, vals, width=0.64, color=cols, edgecolor="#222222", linewidth=0.6,
        yerr=[lo, hi], capsize=3, error_kw={"elinewidth": 1.0, "ecolor": "#222222"}, zorder=3,
    )
    ax1.axhline(MRV282_16RX_MPPS, color="#7f8c8d", linestyle="--", linewidth=1.3, zorder=2)
    ax1.axhline(100.0, color="#27ae60", linestyle=":", linewidth=1.3, zorder=2)
    ax1.text(0.05, 101.5, "CN106 NIX0 单向 TX 硅片顶 (100.2 Mpps, MRV-163)", color="#1e8449", fontsize=8.3, fontweight="bold")
    ax1.annotate(
        f"MRV-282 20核 / CX-5 非压缩顶\n({MRV282_16RX_MPPS:.2f} Mpps)",
        xy=(5.0, MRV282_16RX_MPPS), xytext=(2.4, 91.5),
        ha="center", fontsize=7.9, color="#444444", fontweight="bold",
        arrowprops={"arrowstyle": "->", "color": "#7f8c8d", "lw": 1.0},
    )

    for i, m in enumerate(vals):
        ax1.text(i, m + hi[i] + 1.1, f"{m:.1f}", ha="center", va="bottom", fontsize=8.0, fontweight="bold")

    ax1.set_xticks(xm)
    ax1.set_xticklabels([it[0] for it in mf_items], fontsize=7.3)
    ax1.set_ylabel("多流全双工端到端吞吐 (Mpps)", fontsize=9.8)
    ax1.set_ylim(0, 110)
    ax1.set_ylim(0, 109)
    ax1.set_title("A. 多流 RX 核数缩减 (16→4/8) 与 CX-5 RX CQE 压缩破 84.8 Mpps 墙", fontsize=10.2, fontweight="bold")

    # --- Panel B: W = 1 Unloaded Latency (p50 & p99) ---
    w1_items = [
        ("S0 DPDK\n(split_1_1)",       ("B2_w1",   "split_1_1",    "s0_dpdk",     "cached", 1, 1, True, False, False)),
        ("S3d 零LDADDA\n(split_1_1)",  ("B2_w1",   "split_1_1",    "s3d_compact", "cached", 1, 1, True, False, False)),
        ("S3l LDADDA\n(split_1_1)",    ("B2_w1",   "split_1_1",    "s3l_compact", "cached", 1, 1, True, False, False)),
        ("S4 1d+2w\nS3d 零LDADDA",     ("C_s4_w1", "split_1d2w_1", "s3d_compact", "cached", 1, 1, True, False, False)),
        ("S4 1d+2w\nS3l LDADDA",       ("C_s4_w1", "split_1d2w_1", "s3l_compact", "cached", 1, 1, True, False, False)),
    ]
    xw = np.arange(len(w1_items))
    p50_m, p50_lo, p50_hi = [], [], []
    p99_m, p99_lo, p99_hi = [], [], []
    for _, k in w1_items:
        m5, l5, h5 = med_err(grp, k, lambda r: r["client"]["p50_us"])
        m9, l9, h9 = med_err(grp, k, lambda r: r["client"]["p99_us"])
        p50_m.append(m5); p50_lo.append(l5); p50_hi.append(h5)
        p99_m.append(m9); p99_lo.append(l9); p99_hi.append(h9)

    w = 0.34
    ax2.bar(xw - w / 2, p50_m, width=w, color="#2980b9", edgecolor="#222222", linewidth=0.6,
            yerr=[p50_lo, p50_hi], capsize=3, label="W=1 p50 延迟 (µs)", zorder=3)
    ax2.bar(xw + w / 2, p99_m, width=w, color="#e67e22", edgecolor="#222222", linewidth=0.6,
            yerr=[p99_lo, p99_hi], capsize=3, label="W=1 p99 延迟 (µs)", zorder=3)

    for i, (m5, m9) in enumerate(zip(p50_m, p99_m)):
        ax2.text(i - w / 2, m5 + p50_hi[i] + 0.08, f"{m5:.2f}", ha="center", va="bottom", fontsize=8.0, fontweight="bold", color="#1b4f72")
        ax2.text(i + w / 2, m9 + p99_hi[i] + 0.08, f"{m9:.2f}", ha="center", va="bottom", fontsize=8.0, fontweight="bold", color="#a04000")

    ax2.set_xticks(xw)
    ax2.set_xticklabels([it[0] for it in w1_items], fontsize=8.2)
    ax2.set_ylabel("W = 1 空载往返延迟 (µs)", fontsize=9.8)
    ax2.set_ylim(0, 6.6)
    ax2.set_title("B. W = 1 空载延迟权衡：零 LDADDA 探测 (0 ns) vs LDADDA (+400 ns)", fontsize=10.2, fontweight="bold")
    ax2.legend(loc="upper left", fontsize=8.3, framealpha=0.92)

    png = mrvplot.save(fig, "mrv-283-multiflow-cc")
    print("Saved", png)


if __name__ == "__main__":
    main()
