#!/usr/bin/env python3
"""MRV-350 Exp 1: Inline notification (PushIO) vs Separate Doorbell ablation on CN106."""
import json, statistics
from collections import defaultdict
from pathlib import Path
import matplotlib.pyplot as plt
import numpy as np
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG = ROOT / "logs/mrv-350-2026-12-04/inline_vs_doorbell.jsonl"
OUT = Path(__file__).with_suffix("")

def main():
    rows = defaultdict(list)
    for line in LOG.read_text().splitlines():
        r = json.loads(line)
        rows[(r["exp"], r["arm"])].append(r)

    arms = ["none", "unfenced", "fenced"]
    labels = ["Inline 通知\n(PushIO)", "独立 Doorbell\n(无 SFENCE)", "独立 Doorbell\n(SFENCE + DB)"]
    colors = ["#1f77b4", "#ff7f0e", "#d62728"]

    w64_mpps = [statistics.median(r["mpps"] for r in rows[("exp1_closed_w64", a)]) for a in arms]
    h2c_mpps = [statistics.median(r["card_mpps"] for r in rows[("exp1_h2c_stream", a)]) for a in arms]
    tlps = [statistics.median(r["tlps_per_pkt"] for r in rows[("exp1_closed_w64", a)]) for a in arms]
    b_pkt = [statistics.median(r["write_b_per_pkt"] for r in rows[("exp1_closed_w64", a)]) for a in arms]

    fig, axes = plt.subplots(1, 3, figsize=(12.2, 4.0))
    x = np.arange(len(arms))

    # Panel A: W=64 closed-loop throughput
    ax = axes[0]
    bars = ax.bar(x, w64_mpps, color=colors, width=0.58)
    ax.set_title("闭环吞吐 (W=64, 1核→4卡核)")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_xticks(x, labels)
    ax.set_ylim(0, max(w64_mpps) * 1.25)
    for b, v in zip(bars, w64_mpps):
        ax.text(b.get_x() + b.get_width() / 2, v + 0.35, f"{v:.2f}", ha="center", va="bottom", fontweight="bold")
    ax.annotate("3.3×", xy=(0, w64_mpps[0]), xytext=(1.2, w64_mpps[0] * 0.85),
                arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.2), color="#1f77b4", fontweight="bold")

    # Panel B: 1-core h2c streaming throughput
    ax = axes[1]
    bars = ax.bar(x, h2c_mpps, color=colors, width=0.58)
    ax.set_title("单核单向流式吞吐 (h2c)")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_xticks(x, labels)
    ax.set_ylim(0, max(h2c_mpps) * 1.22)
    for b, v in zip(bars, h2c_mpps):
        ax.text(b.get_x() + b.get_width() / 2, v + 2.5, f"{v:.2f}", ha="center", va="bottom", fontweight="bold")
    ax.annotate("23.6×", xy=(0, h2c_mpps[0]), xytext=(1.2, h2c_mpps[0] * 0.82),
                arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.2), color="#1f77b4", fontweight="bold")

    # Panel C: PCIe CPU->NIC MWr TLPs/pkt
    ax = axes[2]
    bars = ax.bar(x, tlps, color=colors, width=0.58)
    ax.set_title("PCIe CPU→NIC MWr 事务数 (PMU)")
    ax.set_ylabel("MWr TLPs / 包")
    ax.set_xticks(x, labels)
    ax.set_ylim(0, 2.55)
    for b, t, bp in zip(bars, tlps, b_pkt):
        ax.text(b.get_x() + b.get_width() / 2, t + 0.06, f"{t:.2f} TLP\n({bp:.0f} B)", ha="center", va="bottom", fontsize=9, fontweight="bold")

    fig.suptitle("MRV-350：Inline 通知 vs 独立 Doorbell 单变量消融（64 B, cpu40 3.9 GHz, PEM0 WC, n=3, lost=0）", fontsize=11.5, y=1.02)
    fig.tight_layout()
    fig.savefig(f"{OUT}.png", dpi=180, bbox_inches="tight", facecolor="white")
    fig.savefig(f"{OUT}.svg", bbox_inches="tight", facecolor="white")
    print(f"Saved {OUT}.png and {OUT}.svg")

if __name__ == "__main__":
    main()
