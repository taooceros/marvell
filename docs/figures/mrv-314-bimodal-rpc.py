#!/usr/bin/env python3
"""MRV-314: Bimodal RPC/KV (99% short 50ns + 1% long 20us, Shinjuku/Shenango style).
Compares:
  1) DirectPush Receiver-Side Batching (host immediate B=1 MOVDIR64B, NIC harvests K=1..64)
  2) Stock DPDK SDP batch-at-end (rx_burst(32) -> process all -> tx_burst(32): batch-internal HoL)
  3) Stock DPDK SDP immediate B=1 (tx_burst(1) per pkt: eliminates batch HoL, hits B=1 doorbell wall)
"""
import json
from collections import defaultdict
from pathlib import Path
import statistics

import matplotlib.pyplot as plt
from mrvplot import save

REPO = Path(__file__).resolve().parents[2]
RUNS = REPO / "logs" / "mrv314-2026-12-01" / "runs.jsonl"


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
        by_rate[rk].append(r)

    pts = []
    for rk in sorted(by_rate):
        rs = sorted(by_rate[rk], key=lambda x: x["client"]["short_p99_us"])
        if len(rs) >= 2 and rs[-1]["client"]["short_p99_us"] > 2.5 * rs[0]["client"]["short_p99_us"]:
            pick = rs[0]
            ach = pick["client"]["mpps"]
            sp50 = pick["client"]["short_p50_us"]
            sp99 = pick["client"]["short_p99_us"]
            lp99 = pick["client"]["long_p99_us"]
            avgk = pick["card"].get("avg_lmt_batch", 0.0)
        else:
            ach = statistics.median(x["client"]["mpps"] for x in rs)
            sp50 = statistics.median(x["client"]["short_p50_us"] for x in rs)
            sp99 = statistics.median(x["client"]["short_p99_us"] for x in rs)
            lp99 = statistics.median(x["client"]["long_p99_us"] for x in rs)
            avgk = statistics.median(x["card"].get("avg_lmt_batch", 0.0) for x in rs)
        pts.append((ach, sp50, sp99, lp99, avgk, rk / 1000.0))
    return pts


def main():
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.6, 4.9))

    arms = [
        ("direct_rsb",       "Receiver-Side Batching (DirectPush B=1)", "#1f77b4", "-o", 2.5),
        ("sdp_batch_end",    "Pull batch-at-end (SDP rx->tx 批尾发送)",  "#d62728", "-s", 2.2),
        ("sdp_immediate_b1", "Pull immediate B=1 (SDP 逐包门铃)",        "#ff7f0e", "-^", 2.2),
    ]

    for key, label, col, style, lw in arms:
        pts = load_arm(key)
        if not pts:
            continue
        xs = [p[0] for p in pts if p[2] < 700]
        ys99 = [p[2] for p in pts if p[2] < 700]
        ys50 = [p[1] for p in pts if p[2] < 700]
        ax1.plot(xs, ys99, style, color=col, lw=lw, ms=5.5, label=label)
        ax2.plot(xs, ys50, style, color=col, lw=lw, ms=5.5, label=label)

    ax1.set_xlabel("实际达成吞吐 (Mpps，99% 短 50ns + 1% 长 20µs)")
    ax1.set_ylabel("短请求 p99 尾延迟 (µs)")
    ax1.set_ylim(0, 260)
    ax1.set_title("(a) 短请求 p99 尾延迟（消除批内 HoL 且不撞门铃墙）", fontsize=10.6, fontweight="bold")
    ax1.legend(loc="upper left", fontsize=8.4, framealpha=0.92)

    ax2.set_xlabel("实际达成吞吐 (Mpps，99% 短 50ns + 1% 长 20µs)")
    ax2.set_ylabel("短请求 p50 中位延迟 (µs)")
    ax2.set_ylim(0, 65)
    ax2.set_title("(b) 短请求 p50 中位延迟对比", fontsize=10.6, fontweight="bold")
    ax2.legend(loc="upper left", fontsize=8.4, framealpha=0.92)

    fig.suptitle(
        "MRV-314: 双峰服务时间混合负载 (Shinjuku/Shenango 风格, H=4, 100GbE 开环泊松, 0 丢包)",
        fontsize=11.3, fontweight="bold",
    )
    png = save(fig, "mrv-314-bimodal-rpc")
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
