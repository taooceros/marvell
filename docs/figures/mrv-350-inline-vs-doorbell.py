#!/usr/bin/env python3
"""MRV-350: Clean ~171 Mpps PushIO Inline notification vs Separate doorbell (B=1..64) ablation on CN106."""
import json, statistics
from collections import defaultdict
from pathlib import Path
import matplotlib.pyplot as plt
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG = ROOT / "logs/mrv-350-2026-12-04/wc_doorbell_clean.jsonl"
OUT = Path(__file__).with_suffix("")

def main():
    rows = defaultdict(list)
    for line in LOG.read_text().splitlines():
        r = json.loads(line)
        rows[(r["arm"], r["batch"])].append(r)

    B = [1, 4, 8, 16, 32, 64]
    med = lambda arm, b, k: statistics.median(r[k] for r in rows[(arm, b)])

    inline_mpps = med("none", 1, "card_mpps")
    inline_tlp = med("none", 1, "tlps_per_pkt")

    ring_unf = [med("movdir-ring", b, "card_mpps") for b in B]
    ring_fen = [med("movdir-ring-fenced", b, "card_mpps") for b in B]
    fix64_unf = [med("movdir-unfenced", b, "card_mpps") for b in B]
    fix8_uc = [med("unfenced", b, "card_mpps") for b in B]

    tlp_64 = [med("movdir-ring", b, "tlps_per_pkt") for b in B]
    b_64 = [med("movdir-ring", b, "write_b_per_pkt") for b in B]
    b_8 = [med("unfenced", b, "write_b_per_pkt") for b in B]

    fig, axes = plt.subplots(1, 2, figsize=(12.2, 4.5))

    # Panel A: 1-core h2c throughput vs batch size B (log2 x)
    ax = axes[0]
    ax.axhline(inline_mpps, color="#1f77b4", lw=2.4, ls="--",
               label=f"Inline notification (PushIO, B=1): {inline_mpps:.1f} Mpps")
    ax.plot(B, ring_unf, "o-", color="#2ca02c", lw=2.2,
            label="Separate DB (64 B MOVDIR64B 轮转环, 无 SFENCE)")
    ax.plot(B, fix64_unf, "s-", color="#ff7f0e", lw=2.0,
            label="Separate DB (64 B MOVDIR64B 固定地址, 无 SFENCE)")
    ax.plot(B, ring_fen, "^--", color="#d62728", lw=2.0,
            label="Separate DB (SFENCE + 64 B MOVDIR64B 轮转环)")
    ax.plot(B, fix8_uc, "D:", color="#9467bd", lw=2.0,
            label="Separate DB (8 B MMIO 固定地址, PAT UC-)")
    ax.annotate(f"B=1 纯 2× TLP 代价\n{ring_unf[0]:.1f} Mpps (慢 {inline_mpps/ring_unf[0]:.2f}×)",
                xy=(1, ring_unf[0]), xytext=(2.2, 85),
                arrowprops=dict(arrowstyle="->", color="#2ca02c", lw=1.2),
                fontsize=8.3, color="#1e7e1e", fontweight="bold")
    ax.annotate(f"SFENCE / 固定地址 WAW / UC-：\nB=64 仍卡在 28–32 Mpps (慢 5.3–6.0×)",
                xy=(64, fix64_unf[-1]), xytext=(4.2, 50),
                arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.2),
                fontsize=8.3, color="#b22222", fontweight="bold")

    ax.set_xscale("log", base=2)
    ax.set_xticks(B, [str(b) for b in B])
    ax.set_xlabel("Doorbell 聚合批量 B（包/次）")
    ax.set_ylabel("单核吞吐量 (Mpps)")
    ax.set_ylim(0, 248)
    ax.set_title("单核纯净路径吞吐量（cpu40 3.9 GHz → 8 卡核 MT_NORMAL_NC）")
    ax.legend(loc="upper left", fontsize=7.5, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel B: PCIe CPU->NIC MWr TLPs/pkt & Write B/pkt (PMU)
    ax = axes[1]
    ax.axhline(inline_tlp, color="#1f77b4", lw=2.4, ls="--",
               label="Inline notification (1.000 TLP, 64 B/pkt)")
    ax.plot(B, tlp_64, "o-", color="#2ca02c", lw=2.2,
            label="Separate DB (1 + 1/B TLP/pkt)")
    for b_val, t_val, bp64, bp8 in zip(B, tlp_64, b_64, b_8):
        if b_val in (1, 4, 16, 64):
            ax.annotate(f"{t_val:.3f} TLP\n({bp64:.0f}B / {bp8:.0f}B)",
                        xy=(b_val, t_val), xytext=(0, 10), textcoords="offset points",
                        ha="center", fontsize=7.8, color="#333333")
    ax.set_xscale("log", base=2)
    ax.set_xticks(B, [str(b) for b in B])
    ax.set_xlabel("Doorbell 聚合批量 B（包/次）")
    ax.set_ylabel("PCIe CPU→NIC MWr TLPs / 包 (PMU 0xc1)")
    ax.set_ylim(0.92, 2.25)
    ax.set_title("PCIe CPU→NIC MWr 事务数与写入字节（PMU 100% 非复用）")
    ax.legend(loc="upper right", fontsize=8.2, frameon=True)
    ax.grid(True, alpha=0.3)

    fig.suptitle("MRV-350：Inline notification vs Separate doorbell (B=1..64) 单变量消融（64 B, n=3, lost=0）", fontsize=11.5, y=1.02)
    fig.tight_layout()
    fig.savefig(f"{OUT}.png", dpi=180, bbox_inches="tight", facecolor="white")
    fig.savefig(f"{OUT}.svg", bbox_inches="tight", facecolor="white")
    print(f"Saved {OUT}.png and {OUT}.svg")

if __name__ == "__main__":
    main()
