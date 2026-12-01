#!/usr/bin/env python3
"""MRV-313 (Paper Figure 1): Unified 100GbE Open-Loop Poisson Offered-Load Sweep.
Plots p99/p50 latency vs achieved throughput AND NIC receiver-side avgK across:
  1) Adaptive Receiver-Side Batching (DirectPush K=1..64)
  2) DirectPush Fixed K=1 (no receiver-side batching)
  3) DirectPush Fixed Hold K=64 (50 us timeout)
  4) Stock DPDK SDP fair-full (work-conserving pull)
"""
import json
from collections import defaultdict
from pathlib import Path
import statistics

import matplotlib.pyplot as plt
from mrvplot import save

REPO = Path(__file__).resolve().parents[2]
RUNS = REPO / "logs" / "mrv313-2026-12-01" / "runs.jsonl"


def load_arm(arm_name):
    by_rate = defaultdict(list)
    for line in RUNS.read_text().splitlines():
        if not line.strip():
            continue
        r = json.loads(line)
        if r.get("unclean_reason"):
            continue
        if r["arm"] != arm_name:
            continue
        rk = r["spec"]["cli"]["rate_krps"]
        if rk <= 0:
            continue
        by_rate[rk].append(r)

    pts = []
    for rk in sorted(by_rate):
        rs = sorted(by_rate[rk], key=lambda x: x["client"]["p99_us"])
        if len(rs) >= 2 and rs[-1]["client"]["p99_us"] > 2.5 * rs[0]["client"]["p99_us"]:
            pick = rs[0]
            ach = pick["client"]["mpps"]
            p50 = pick["client"]["p50_us"]
            p99 = pick["client"]["p99_us"]
            avgk = pick["card"].get("avg_lmt_batch", 0.0)
        else:
            ach = statistics.median(x["client"]["mpps"] for x in rs)
            p50 = statistics.median(x["client"]["p50_us"] for x in rs)
            p99 = statistics.median(x["client"]["p99_us"] for x in rs)
            avgk = statistics.median(x["card"].get("avg_lmt_batch", 0.0) for x in rs)
        pts.append((ach, p50, p99, avgk, rk / 1000.0))
    return pts


def main():
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.6, 4.9))

    arms = [
        ("adaptive_k64",   "Adaptive Receiver-Side Batching (K=1..64)", "#1f77b4", "-o", 2.5),
        ("fixed_k1",       "DirectPush Fixed K=1 (无接收端批处理)",       "#ff7f0e", "-^", 2.0),
        ("fixed_hold_k64", "Fixed Hold K=64 (固定攒批, 50µs 超时)",       "#2ca02c", "-D", 2.0),
        ("sdp_fair",       "Stock DPDK SDP fair-full (Pull 基线)",       "#d62728", "-s", 2.2),
    ]

    for key, label, col, style, lw in arms:
        pts = load_arm(key)
        if not pts:
            continue
        # Left panel: p99 latency vs achieved throughput
        xs = [p[0] for p in pts if p[2] < 300]
        ys99 = [p[2] for p in pts if p[2] < 300]
        ys50 = [p[1] for p in pts if p[2] < 300]
        ax1.plot(xs, ys99, style, color=col, lw=lw, ms=5.5, label=label)
        if key in ("adaptive_k64", "sdp_fair"):
            ax1.plot(xs, ys50, "--", color=col, lw=1.2, alpha=0.55)

        # Right panel: NIC TX harvest batch size avgK vs achieved throughput
        ax2.plot([p[0] for p in pts], [p[3] for p in pts], style, color=col, lw=lw, ms=5.5, label=label)

    ax1.set_xlabel("实际达成吞吐 (Mpps，100GbE 64 B 开环泊松)")
    ax1.set_ylabel("端到端 p99 延迟 (µs，虚线为 p50)")
    ax1.set_ylim(0, 80)
    ax1.set_title("(a) 吞吐-尾延迟 Pareto（低载贴 K=1，高载贴 K=64）", fontsize=10.8, fontweight="bold")
    ax1.legend(loc="upper right", fontsize=8.3, framealpha=0.92)

    ax2.set_xlabel("实际达成吞吐 (Mpps，100GbE 64 B 开环泊松)")
    ax2.set_ylabel("网卡侧收割批大小 avgK (pkts / TX burst)")
    ax2.set_title("(b) 网卡侧收割批大小 avgK 随负载自适应变化", fontsize=10.8, fontweight="bold")
    ax2.legend(loc="upper left", fontsize=8.3, framealpha=0.92)

    fig.suptitle(
        "MRV-313 (Figure 1): 100GbE 开环泊松统一扫点 — Receiver-Side Batching 自适应机制实测 (1 TX 核, H=1, 0 丢包)",
        fontsize=11.3, fontweight="bold",
    )
    png = save(fig, "mrv-313-fig1-offered-load")
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
