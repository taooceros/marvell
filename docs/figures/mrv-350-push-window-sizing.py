#!/usr/bin/env python3
"""MRV-350 Exp 2: Push-window minimum sizing (steady + bursty B=64/256) on CN106."""
import json, statistics
from collections import defaultdict
from pathlib import Path
import matplotlib.pyplot as plt
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG = ROOT / "logs/mrv-350-2026-12-04/push_window_sizing.jsonl"
OUT = Path(__file__).with_suffix("")

def main():
    rows = defaultdict(list)
    for line in LOG.read_text().splitlines():
        r = json.loads(line)
        rows[(r["exp"], r["S"])].append(r)

    S = [4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096]
    cl_mpps = [statistics.median(r["mpps"] for r in rows[("exp2_steady_closed", s)]) for s in S]
    h2c_mpps = [statistics.median(r["card_mpps"] for r in rows[("exp2_steady_h2c", s)]) for s in S]
    b64_p99 = [rows[("exp2_burst_64", s)][0]["p99_us"] for s in S]
    b256_p99 = [rows[("exp2_burst_256", s)][0]["p99_us"] for s in S]
    b64_st = [rows[("exp2_burst_64", s)][0]["stall_pct"] for s in S]
    b256_st = [rows[("exp2_burst_256", s)][0]["stall_pct"] for s in S]

    fig, axes = plt.subplots(1, 2, figsize=(11.4, 4.2))

    # Panel A: Steady throughput vs S
    ax = axes[0]
    ax.plot(S, cl_mpps, "o-", color="#1f77b4", lw=2, label="稳态闭环吞吐 (W=S)")
    ax.plot(S, h2c_mpps, "s--", color="#2ca02c", lw=2, label="稳态单向流式吞吐 (h2c)")
    ax.axvline(32, color="#7f7f7f", ls=":", lw=1.2)
    ax.text(36, 25, "稳态拐点 S=32\n(2 KiB)", fontsize=9, color="#555555")
    ax.set_xscale("log", base=2)
    ax.set_xticks(S, [str(s) for s in S], rotation=35, fontsize=8.5)
    ax.set_xlabel("每核 Push-Window 槽位数 S（64 B/槽）")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_title("稳态吞吐 vs Push-Window 大小 S")
    ax.legend(loc="upper left", frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel B: Bursty arrival B=64 / B=256 p99 latency + stall %
    ax = axes[1]
    ax.plot(S, b64_p99, "o-", color="#ff7f0e", lw=2, label="突发 B=64 完成 p99 (µs)")
    ax.plot(S, b256_p99, "D-", color="#d62728", lw=2, label="突发 B=256 完成 p99 (µs)")
    ax.axvline(64, color="#ff7f0e", ls=":", lw=1.2, alpha=0.8)
    ax.axvline(256, color="#d62728", ls=":", lw=1.2, alpha=0.8)
    ax.text(68, 72, "S=64 (4 KiB)\nB=64 stall<0.1%", fontsize=8.5, color="#cc6600")
    ax.text(280, 48, "S=256 (16 KiB)\nB=256 stall<0.1%", fontsize=8.5, color="#b22222")
    ax.set_xscale("log", base=2)
    ax.set_yscale("log")
    ax.set_xticks(S, [str(s) for s in S], rotation=35, fontsize=8.5)
    ax.set_xlabel("每核 Push-Window 槽位数 S（64 B/槽）")
    ax.set_ylabel("突发完成 p99 延迟 (µs, 对数)")
    ax.set_title("突发负载 (B=64 / B=256) 完成延迟 vs S")
    ax.legend(loc="upper right", frameon=True)
    ax.grid(True, alpha=0.3)

    fig.suptitle("MRV-350：Push-Window 最小尺寸扫描（64 B, 1主机核+4卡核, PEM0 WC, lost=0）", fontsize=11.5, y=1.02)
    fig.tight_layout()
    fig.savefig(f"{OUT}.png", dpi=180, bbox_inches="tight", facecolor="white")
    fig.savefig(f"{OUT}.svg", bbox_inches="tight", facecolor="white")
    print(f"Saved {OUT}.png and {OUT}.svg")

if __name__ == "__main__":
    main()
