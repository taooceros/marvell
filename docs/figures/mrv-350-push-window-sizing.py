#!/usr/bin/env python3
"""MRV-350 Exp 2: Push-window sizing with high-throughput PushIO host-RAM credit return (up to 165 Mpps)."""
import json, statistics
from collections import defaultdict
from pathlib import Path
import matplotlib.pyplot as plt
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG = ROOT / "logs/mrv-350-2026-12-04/push_window_sizing_streaming.jsonl"
OUT = Path(__file__).with_suffix("")

def main():
    rows = defaultdict(list)
    for line in LOG.read_text().splitlines():
        r = json.loads(line)
        rows[(r["exp"], r["S"])].append(r)

    S = [4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192]
    t1 = [statistics.median(r["card_mpps"] for r in rows[("h2c_1c_host_credit", s)]) for s in S]
    t4 = [statistics.median(r["card_mpps"] for r in rows[("h2c_4c_host_credit", s)]) for s in S]
    b64_p99 = [rows[("burst_64_host_credit", s)][0]["p99_us"] for s in S]
    b256_p99 = [rows[("burst_256_host_credit", s)][0]["p99_us"] for s in S]

    fig, axes = plt.subplots(1, 2, figsize=(11.8, 4.3))

    # Panel A: High-throughput streaming vs S (1 host core & 4 host cores)
    ax = axes[0]
    ax.plot(S, t4, "o-", color="#1f77b4", lw=2.2, label="4 主机核→4 卡核 (峰值 164.8 Mpps)")
    ax.plot(S, t1, "s--", color="#2ca02c", lw=2.0, label="1 主机核→4 卡核 (峰值 88.6 Mpps)")
    ax.axvline(4096, color="#7f7f7f", ls=":", lw=1.3)
    ax.annotate("S=4096 (256 KiB)\n1核 87.2 / 4核 155.0 Mpps",
                xy=(4096, t4[-2]), xytext=(128, 118),
                arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.2),
                fontsize=8.5, color="#1f77b4", fontweight="bold")
    ax.text(80, 26, "S≤512: 频繁 credit 写回\n触发 PEM0 双向竞争 (~13.2 Mpps)", fontsize=8.0, color="#666666")
    ax.set_xscale("log", base=2)
    ax.set_xticks(S, [str(s) for s in S], rotation=35, fontsize=8.5)
    ax.set_xlabel("Push-Window 槽位数 S（64 B/槽，总 BAR4 占用 = 64·S）")
    ax.set_ylabel("单向流式吞吐量 (Mpps)")
    ax.set_ylim(0, 182)
    ax.set_title("流式吞吐 vs Push-Window 大小（Host-RAM Credit 写回）")
    ax.legend(loc="upper left", fontsize=8.5, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel B: Bursty arrival B=64 / B=256 p99 latency
    ax = axes[1]
    ax.plot(S, b64_p99, "o-", color="#ff7f0e", lw=2, label="突发 B=64 完成 p99 (µs)")
    ax.plot(S, b256_p99, "D-", color="#d62728", lw=2, label="突发 B=256 完成 p99 (µs)")
    ax.axvline(64, color="#ff7f0e", ls=":", lw=1.2, alpha=0.8)
    ax.axvline(256, color="#d62728", ls=":", lw=1.2, alpha=0.8)
    ax.text(72, 26, "S=64 (4 KiB)\nB=64 p99=5.5µs", fontsize=8.5, color="#cc6600")
    ax.text(290, 36, "S≥256 (16 KiB)\nB=256 stall<0.1%", fontsize=8.5, color="#b22222")
    ax.set_xscale("log", base=2)
    ax.set_yscale("log")
    ax.set_xticks(S, [str(s) for s in S], rotation=35, fontsize=8.5)
    ax.set_xlabel("Push-Window 槽位数 S（64 B/槽）")
    ax.set_ylabel("突发完成 p99 延迟 (µs, 对数)")
    ax.set_title("突发负载 (B=64 / B=256) 完成延迟 vs S")
    ax.legend(loc="upper right", fontsize=8.5, frameon=True)
    ax.grid(True, alpha=0.3)

    fig.suptitle("MRV-350：Push-Window 高吞吐尺寸扫描（64 B, Host-RAM PEM0 WC Credit, n=3, lost=0）", fontsize=11.5, y=1.02)
    fig.tight_layout()
    fig.savefig(f"{OUT}.png", dpi=180, bbox_inches="tight", facecolor="white")
    fig.savefig(f"{OUT}.svg", bbox_inches="tight", facecolor="white")
    print(f"Saved {OUT}.png and {OUT}.svg")

if __name__ == "__main__":
    main()
