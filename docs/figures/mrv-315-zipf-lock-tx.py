#!/usr/bin/env python3
"""MRV-315: Zipf-Contended Multi-Hop Chained Transactions (LOCK -> READ -> UNLOCK, 3 hops).
Plots Committed TPS vs C, Abort Rate vs Committed TPS (Little's Law), and Lock Hold Time p50 vs C:
  1) DirectPush Receiver-Side Batching (B=1 immediate, zero wait)
  2) Stock DPDK SDP immediate B=1 (zero wait)
  3) Stock DPDK SDP coalescing (10us timer / B=16)
"""
import json
from collections import defaultdict
from pathlib import Path
import statistics

import matplotlib.pyplot as plt
from mrvplot import save

REPO = Path(__file__).resolve().parents[2]
RUNS = REPO / "logs" / "mrv315-2026-12-01" / "runs.jsonl"


def load_arm(arm_name):
    by_c = defaultdict(list)
    for line in RUNS.read_text().splitlines():
        if not line.strip():
            continue
        r = json.loads(line)
        if r.get("unclean_reason"):
            continue
        if r["arm"] != arm_name:
            continue
        c = r["spec"]["cli"]["threads"] * r["spec"]["cli"]["coros_per_thr"]
        by_c[c].append(r)

    pts = []
    for c in sorted(by_c):
        rs = by_c[c]
        ktps = statistics.median(x["client"]["committed_ktps"] for x in rs)
        abrt = statistics.median(x["client"]["abort_rate_pct"] for x in rs)
        hold = statistics.median(x["client"]["hold_p50_us"] for x in rs)
        tx50 = statistics.median(x["client"]["tx_p50_us"] for x in rs)
        avgk = statistics.median(x["card"].get("avg_lmt_batch", 0.0) for x in rs)
        pts.append((c, ktps, abrt, hold, tx50, avgk))
    return pts


def main():
    fig, axes = plt.subplots(1, 3, figsize=(14.5, 4.7))

    arms_zipf = [
        ("direct_rsb_zipf099",   "Receiver-Side Batching (DirectPush)", "#1f77b4", "-o", 2.4),
        ("sdp_imm_zipf099",      "SDP Pull immediate B=1",              "#ff7f0e", "-^", 2.1),
        ("sdp_coal10us_zipf099", "SDP Pull coalescing (10µs/B=16)",     "#d62728", "-s", 2.1),
    ]

    for key, label, col, style, lw in arms_zipf:
        pts = load_arm(key)
        if not pts:
            continue
        cs = [p[0] for p in pts]
        mtps = [p[1] / 1000.0 for p in pts]
        axes[0].plot(cs, mtps, style, color=col, lw=lw, ms=5.5, label=label)
        axes[1].plot(mtps, [p[2] for p in pts], style, color=col, lw=lw, ms=5.5, label=label)
        axes[2].plot(cs, [p[3] for p in pts], style, color=col, lw=lw, ms=5.5, label=label)

    axes[0].set_title("(a) Zipf s=0.99 有效提交吞吐 (Committed MTPS)", fontsize=10.2, fontweight="bold")
    axes[0].set_xlabel("并发协程数 C (每协程严格 W=1)")
    axes[0].set_ylabel("Committed TPS (Mtx/s)")
    axes[0].legend(loc="upper left", fontsize=8.0, framealpha=0.92)

    axes[1].set_title("(b) 同吞吐下锁冲突中止率 (少并发 → 低中止)", fontsize=10.2, fontweight="bold")
    axes[1].set_xlabel("有效提交吞吐 Committed TPS (Mtx/s)")
    axes[1].set_ylabel("Abort Rate (%)")
    axes[1].legend(loc="lower right", fontsize=8.0, framealpha=0.92)

    axes[2].set_title("(c) 锁持有时间中位数 (Lock Hold p50)", fontsize=10.2, fontweight="bold")
    axes[2].set_xlabel("并发协程数 C")
    axes[2].set_ylabel("Lock Hold Time p50 (µs)")
    axes[2].legend(loc="upper left", fontsize=8.0, framealpha=0.92)

    fig.suptitle(
        "MRV-315: Zipf s=0.99 高争用 3 跳链式事务 (LOCK→READ→UNLOCK, 1024 锁, H=4, 100GbE, 0 丢包)",
        fontsize=11.3, fontweight="bold",
    )
    png = save(fig, "mrv-315-zipf-lock-tx")
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
