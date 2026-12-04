#!/usr/bin/env python3
"""MRV-350 Exp 1: Inline notification (PushIO) vs Separate & Batched Doorbell (B=1..64) on CN106."""
import json, statistics
from collections import defaultdict
from pathlib import Path
import matplotlib.pyplot as plt
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG = ROOT / "logs/mrv-350-2026-12-04/batched_doorbell.jsonl"
OUT = Path(__file__).with_suffix("")

def main():
    rows = defaultdict(list)
    for line in LOG.read_text().splitlines():
        r = json.loads(line)
        rows[(r["exp"], r["arm"], r["batch"])].append(r)

    B = [1, 4, 8, 16, 32, 64]
    inline_w64 = statistics.median(r["mpps"] for r in rows[("closed_w64", "none", 1)])
    inline_h2c = statistics.median(r["card_mpps"] for r in rows[("h2c_stream", "none", 1)])
    inline_tlp = statistics.median(r["tlps_per_pkt"] for r in rows[("h2c_stream", "none", 1)])

    unf_w64 = [statistics.median(r["mpps"] for r in rows[("closed_w64", "unfenced", b)]) for b in B]
    fen_w64 = [statistics.median(r["mpps"] for r in rows[("closed_w64", "fenced", b)]) for b in B]

    unf_h2c = [statistics.median(r["card_mpps"] for r in rows[("h2c_stream", "unfenced", b)]) for b in B]
    fen_h2c = [statistics.median(r["card_mpps"] for r in rows[("h2c_stream", "fenced", b)]) for b in B]

    unf_tlp = [statistics.median(r["tlps_per_pkt"] for r in rows[("h2c_stream", "unfenced", b)]) for b in B]
    fen_tlp = [statistics.median(r["tlps_per_pkt"] for r in rows[("h2c_stream", "fenced", b)]) for b in B]

    fig, axes = plt.subplots(1, 3, figsize=(13.0, 4.2))

    # Panel A: W=64 closed-loop throughput vs B
    ax = axes[0]
    ax.axhline(inline_w64, color="#1f77b4", lw=2.2, ls="--", label=f"Inline 通知 ({inline_w64:.2f} Mpps)")
    ax.plot(B, unf_w64, "o-", color="#ff7f0e", lw=2, label="聚合 DB (无 SFENCE)")
    ax.plot(B, fen_w64, "s:", color="#d62728", lw=2, label="聚合 DB (SFENCE + DB)")
    ax.set_xscale("log", base=2)
    ax.set_xticks(B, [str(b) for b in B])
    ax.set_xlabel("Doorbell 聚合批量 B（包/次）")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_ylim(0, 15.5)
    ax.set_title("闭环吞吐 (W=64, 1核→4卡核)")
    ax.legend(loc="lower right", fontsize=8.5, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel B: 1-core h2c streaming throughput vs B
    ax = axes[1]
    ax.axhline(inline_h2c, color="#1f77b4", lw=2.2, ls="--", label=f"Inline 通知 ({inline_h2c:.1f} Mpps)")
    ax.plot(B, unf_h2c, "o-", color="#ff7f0e", lw=2, label="聚合 DB (无 SFENCE)")
    ax.plot(B, fen_h2c, "s:", color="#d62728", lw=2, label="聚合 DB (SFENCE + DB)")
    ax.annotate(f"即使 B=64 仍慢 {inline_h2c/unf_h2c[-1]:.1f}×\n(UC MMIO 排空流水线)",
                xy=(64, unf_h2c[-1]), xytext=(6.5, 32),
                arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.2),
                fontsize=8.5, color="#b22222", fontweight="bold")
    ax.set_xscale("log", base=2)
    ax.set_xticks(B, [str(b) for b in B])
    ax.set_xlabel("Doorbell 聚合批量 B（包/次）")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_ylim(0, 102)
    ax.set_title("单核单向流式吞吐 (h2c)")
    ax.legend(loc="upper left", bbox_to_anchor=(0.0, 0.80), fontsize=8.5, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel C: PCIe CPU->NIC MWr TLPs/pkt
    ax = axes[2]
    ax.axhline(inline_tlp, color="#1f77b4", lw=2.2, ls="--", label="Inline 通知 (1.000 TLP)")
    ax.plot(B, unf_tlp, "o-", color="#ff7f0e", lw=2, label="聚合 DB (1 + 1/B)")
    ax.plot(B, fen_tlp, "s:", color="#d62728", lw=1.8, label="聚合 DB + SFENCE")
    ax.set_xscale("log", base=2)
    ax.set_xticks(B, [str(b) for b in B])
    ax.set_xlabel("Doorbell 聚合批量 B（包/次）")
    ax.set_ylabel("PCIe MWr TLPs / 包 (PMU)")
    ax.set_ylim(0.9, 2.15)
    ax.set_title("CPU→NIC MWr 事务数 (PMU 0xc1)")
    ax.legend(loc="upper right", fontsize=8.5, frameon=True)
    ax.grid(True, alpha=0.3)

    fig.suptitle("MRV-350：Inline 通知 vs 聚合 Doorbell (B=1..64) 消融（64 B, cpu40 3.9 GHz, PEM0 WC, n=3, lost=0）", fontsize=11.5, y=1.02)
    fig.tight_layout()
    fig.savefig(f"{OUT}.png", dpi=180, bbox_inches="tight", facecolor="white")
    fig.savefig(f"{OUT}.svg", bbox_inches="tight", facecolor="white")
    print(f"Saved {OUT}.png and {OUT}.svg")

if __name__ == "__main__":
    main()
