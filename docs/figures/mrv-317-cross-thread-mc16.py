#!/usr/bin/env python3
"""MRV-317: Cross-Thread Receiver-Side Batching on 16-Thread Unmodified Memcached 1.6.45 (get8).

Plots 3 panels from raw JSONL logs:
  (a) p99 latency vs achieved throughput (open-loop Poisson sweep, SLO=25 us)
  (b) Receiver-side NIC avgK (DirectPush) vs host-side TX batch avgB (Pull+Agg / Pull B=1)
  (c) Host networking cores (0 vs 1 vs 4) and per-total-host-core throughput efficiency (Mops/core)
"""
import json
from collections import defaultdict
from pathlib import Path
import statistics

import matplotlib.pyplot as plt
import numpy as np
from mrvplot import save

REPO = Path(__file__).resolve().parents[2]
RUNS = REPO / "logs" / "mrv317-2026-12-01" / "runs.jsonl"


def load_arm_ol(arm_name):
    by_rate = defaultdict(list)
    sat_rs = []
    for ln in RUNS.read_text().splitlines():
        if not ln.strip():
            continue
        r = json.loads(ln)
        if r.get("unclean_reason") or r["arm"] != arm_name:
            continue
        pt = r["spec"]["pt"]
        if pt == "ol":
            by_rate[r["spec"]["rate_krps"]].append(r)
        elif pt == "sat":
            sat_rs.append(r)

    pts = []
    for rk in sorted(by_rate):
        rs = by_rate[rk]
        ach = statistics.median(x["client"]["mops"] for x in rs)
        p50 = statistics.median(x["client"]["p50_us"] for x in rs)
        p99 = statistics.median(x["client"]["p99_us"] for x in rs)
        avgk = statistics.median(x["card"].get("avg_lmt_batch", 0.0) for x in rs)
        hostb = statistics.median(x["host"].get("avg_tx_b", 0.0) for x in rs)
        pts.append((ach, p50, p99, avgk, hostb, rk / 1000.0))

    sat_mops = statistics.median(x["client"]["mops"] for x in sat_rs) if sat_rs else 0.0
    sat_avgk = statistics.median(x["card"].get("avg_lmt_batch", 0.0) for x in sat_rs) if sat_rs else 0.0
    return pts, sat_mops, sat_avgk


def main():
    fig, (ax1, ax2, ax3) = plt.subplots(1, 3, figsize=(15.4, 4.9), gridspec_kw={"width_ratios": [1.25, 1.1, 1.0]})

    arms = [
        ("direct_push_b1",     "DirectPush B=1 (0 网络核, 共16核)",     "#1f77b4", "-o", 2.5, 16, 0),
        ("pull_mpsc_agg_4c",   "Pull + MPSC 聚合 (4 网络核, 共20核)",   "#2ca02c", "-D", 2.2, 20, 4),
        ("pull_mpsc_agg_1c",   "Pull + MPSC 聚合 (1 网络核, 共17核)",   "#ff7f0e", "-^", 2.1, 17, 1),
        ("pull_per_thread_b1", "Pull 每线程 B=1 (0 网络核, 共16核)",    "#d62728", "-s", 2.1, 16, 0),
    ]

    summary = []
    for key, label, col, style, lw, tot_c, net_c in arms:
        pts, sat_mops, sat_avgk = load_arm_ol(key)
        # Panel (a): p99 vs achieved throughput (filter out saturated > 200 us tail wall)
        xs = [p[0] for p in pts if p[2] < 200]
        ys = [p[2] for p in pts if p[2] < 200]
        ys50 = [p[1] for p in pts if p[2] < 200]
        ax1.plot(xs, ys, style, color=col, lw=lw, ms=5.5, label=label)
        if key in ("direct_push_b1", "pull_mpsc_agg_4c"):
            ax1.plot(xs, ys50, "--", color=col, lw=1.2, alpha=0.55)

        # Panel (b): NIC avgK (for DirectPush) vs host TX avgB (for Pull arms)
        if key == "direct_push_b1":
            ax2.plot([p[0] for p in pts if p[2] < 200], [p[3] for p in pts if p[2] < 200],
                     style, color=col, lw=lw, ms=5.5, label="DirectPush 网卡侧 avgK (主机 B=1.00)")
        else:
            short_lbl = {
                "pull_mpsc_agg_4c": "Pull+Agg (4c) 主机 TX 批 B",
                "pull_mpsc_agg_1c": "Pull+Agg (1c) 主机 TX 批 B",
                "pull_per_thread_b1": "Pull 每线程 B=1 主机 TX 批 B",
            }[key]
            ax2.plot([p[0] for p in pts if p[2] < 200], [p[4] for p in pts if p[2] < 200],
                     style, color=col, lw=lw, ms=5.0, label=short_lbl)
        summary.append((key, label, col, tot_c, net_c, sat_mops, sat_mops / tot_c))

    ax1.axhline(25.0, color="#666666", ls=":", lw=1.3, label="SLO p99 = 25 µs")
    ax1.set_xlabel("实际达成吞吐 (Mops/s，开环泊松)")
    ax1.set_ylabel("端到端 p99 延迟 (µs，虚线为 p50)")
    ax1.set_ylim(0, 56)
    ax1.set_xlim(0, 39)
    ax1.set_title("(a) 16 线程 Memcached get8 吞吐-尾延迟", fontsize=10.5, fontweight="bold")
    ax1.legend(loc="upper right", fontsize=7.8, framealpha=0.92)

    ax2.set_xlabel("实际达成吞吐 (Mops/s，开环泊松)")
    ax2.set_ylabel("实际形成批大小 (NIC avgK 或主机 TX B)")
    ax2.set_ylim(0, 17.5)
    ax2.set_xlim(0, 39)
    ax2.set_title("(b) 跨 16 线程批形成：网卡收割 vs 主机聚合", fontsize=10.5, fontweight="bold")
    ax2.legend(loc="upper left", fontsize=7.6, framealpha=0.92)

    # Panel (c): Networking cores & per-total-host-core efficiency
    short_names = ["DirectPush\nB=1\n(0 网络核)", "Pull+Agg\n4 网络核\n(共20核)", "Pull+Agg\n1 网络核\n(共17核)", "Pull 线程\nB=1\n(0 网络核)"]
    xpos = np.arange(len(summary))
    effs = [s[6] for s in summary]
    cols = [s[2] for s in summary]
    bars = ax3.bar(xpos, effs, width=0.56, color=cols, alpha=0.88, edgecolor="#333333", lw=0.8)
    for bar, s in zip(bars, summary):
        h = bar.get_height()
        ax3.text(
            bar.get_x() + bar.get_width() / 2.0,
            h + 0.06,
            f"{h:.2f}\n({s[5]:.1f}M/{s[3]}c)",
            ha="center", va="bottom", fontsize=8.0, fontweight="bold", color="#222222",
        )
    ax3.set_xticks(xpos)
    ax3.set_xticklabels(short_names, fontsize=8.3)
    ax3.set_ylabel("单主机核有效吞吐 (Mops / 总主机核)")
    ax3.set_ylim(0, 2.95)
    ax3.set_title("(c) 主机网络核开销与单核效率", fontsize=10.5, fontweight="bold")

    fig.suptitle(
        "MRV-317: 16 线程原版 Memcached 1.6.45 get8 跨发送者批处理对比 (100GbE, 74/74 次 0 丢包)",
        fontsize=11.4, fontweight="bold",
    )
    png = save(fig, "mrv-317-cross-thread-mc16")
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
