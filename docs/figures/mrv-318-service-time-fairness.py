#!/usr/bin/env python3
"""MRV-318: Per-request service-time fairness sweep (0 / 100 ns / 1 us / 10 us).

Shows where Receiver-Side Batching (DirectPush) holds its throughput & p99 advantage
and where Amdahl's Law converges both ratios to ~1.0x as per-request compute grows.
"""
import json
from collections import defaultdict
from pathlib import Path
import statistics

import matplotlib.pyplot as plt
import numpy as np
from mrvplot import save

REPO = Path(__file__).resolve().parents[2]
RUNS = REPO / "logs" / "mrv318-2026-12-01" / "runs.jsonl"


def load_data():
    g = defaultdict(list)
    for ln in RUNS.read_text().splitlines():
        if not ln.strip():
            continue
        r = json.loads(ln)
        if r.get("unclean_reason"):
            continue
        g[(r["arm"], r["service_ns"], r["point"])].append(r)

    def agg(arm, svc, pt):
        rs = g[(arm, svc, pt)]
        mpps = statistics.median(x["client"]["mpps"] for x in rs)
        p50 = statistics.median(x["client"]["p50_us"] for x in rs)
        p99 = statistics.median(x["client"]["p99_us"] for x in rs)
        avgk = statistics.median(x["card"].get("avg_lmt_batch", 0.0) for x in rs)
        return mpps, p50, p99, avgk

    return agg


def main():
    agg = load_data()
    svcs = [0, 100, 1000, 10000]
    x = np.arange(len(svcs))
    xlabels = ["0 ns\n(纯转发/LB)", "100 ns\n(KV/缓存)", "1 µs\n(轻逻辑)", "10 µs\n(重计算)"]

    dp_sat = [agg("direct_rsb", s, "sat")[0] for s in svcs]
    im_sat = [agg("sdp_immediate_b1", s, "sat")[0] for s in svcs]
    be_sat = [agg("sdp_batch_end", s, "sat")[0] for s in svcs]

    ratio_im = [d / p for d, p in zip(dp_sat, im_sat)]
    ratio_be = [d / p for d, p in zip(dp_sat, be_sat)]

    dp_w1_p99 = [agg("direct_rsb", s, "w1")[2] for s in svcs]
    im_w1_p99 = [agg("sdp_immediate_b1", s, "w1")[2] for s in svcs]
    dp_mid_p99 = [agg("direct_rsb", s, "mid_low")[2] for s in svcs]
    im_mid_p99 = [agg("sdp_immediate_b1", s, "mid_low")[2] for s in svcs]
    be_mid_p99 = [agg("sdp_batch_end", s, "mid_low")[2] for s in svcs]

    p99_red_w1 = [p / d for d, p in zip(dp_w1_p99, im_w1_p99)]
    p99_red_im = [p / d for d, p in zip(dp_mid_p99, im_mid_p99)]
    p99_red_be = [p / d for d, p in zip(dp_mid_p99, be_mid_p99)]

    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.6, 5.0))

    # Panel (a): Peak throughput speedup ratio (DirectPush / Pull)
    ax1.axvspan(-0.4, 1.5, color="#e8f4fd", alpha=0.55, label="优势区间 (T_svc ≤ 1 µs)")
    ax1.axhline(1.0, color="#666666", ls="--", lw=1.3, label="无优势基准线 (1.00×)")
    ax1.plot(x, ratio_im, "-o", color="#1f77b4", lw=2.5, ms=7, label="DirectPush / Pull B=1 (峰值吞吐比)")
    ax1.plot(x, ratio_be, "--s", color="#d62728", lw=2.0, ms=6, alpha=0.85, label="DirectPush / Pull batch-end")

    for i, (r, d, p) in enumerate(zip(ratio_im, dp_sat, im_sat)):
        dx = 0.24 if i == 1 else 0.0
        dy = 0.45 if i == 0 else 0.40
        ax1.annotate(
            f"{r:.2f}×\n({d:.2f} vs {p:.2f}M)",
            xy=(x[i], r),
            xytext=(x[i] + dx, r + dy),
            ha="center", va="bottom", fontsize=8.4, fontweight="bold", color="#1f77b4",
        )

    ax1.set_xticks(x)
    ax1.set_xticklabels(xlabels)
    ax1.set_ylabel("单核峰值吞吐加速比 (DirectPush / Pull)")
    ax1.set_ylim(0.4, 12.4)
    ax1.set_title("(a) 峰值吞吐加速比随服务时间收敛至 1.00×", fontsize=10.8, fontweight="bold")
    ax1.legend(loc="upper right", fontsize=8.3, framealpha=0.92)

    # Panel (b): Tail latency (p99) advantage ratio (Pull p99 / DirectPush p99)
    ax2.axvspan(-0.4, 1.5, color="#e8f4fd", alpha=0.55)
    ax2.axhline(1.0, color="#666666", ls="--", lw=1.3, label="无优势基准线 (1.00×)")
    ax2.plot(x, p99_red_im, "-o", color="#1f77b4", lw=2.5, ms=7, label="同中载 p99 降幅 (Pull B=1 / DirectPush)")
    ax2.plot(x, p99_red_be, "-s", color="#d62728", lw=2.0, ms=6, label="同中载 p99 降幅 (Pull batch-end / DirectPush)")
    ax2.plot(x, p99_red_w1, "--^", color="#2ca02c", lw=1.8, ms=6, label="空载 W=1 p99 降幅 (Pull B=1 / DirectPush)")

    for i, (r, d, p) in enumerate(zip(p99_red_im, dp_mid_p99, im_mid_p99)):
        if i in (0, 1):
            off_y, va = 0.16, "bottom"
        else:
            off_y, va = -0.15, "top"
        ax2.annotate(
            f"{r:.2f}×\n({d:.1f} vs {p:.1f}µs)",
            xy=(x[i], r),
            xytext=(x[i], r + off_y),
            ha="center", va=va,
            fontsize=8.2, fontweight="bold", color="#1f77b4",
        )

    ax2.set_xticks(x)
    ax2.set_xticklabels(xlabels)
    ax2.set_ylabel("p99 尾延迟倍数 (Pull p99 / DirectPush p99)")
    ax2.set_ylim(0.50, 3.65)
    ax2.set_title("(b) 同负载 p99 延迟优势随服务时间收窄与消失", fontsize=10.8, fontweight="bold")
    ax2.legend(loc="upper right", fontsize=8.1, framealpha=0.92)

    fig.suptitle(
        "MRV-318: 每请求服务时间诚实边界扫描 (100GbE 64 B, H=1 单核, 96/96 次 0 丢包)",
        fontsize=11.3, fontweight="bold",
    )
    png = save(fig, "mrv-318-service-time-fairness")
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
