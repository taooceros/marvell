#!/usr/bin/env python3
"""MRV-350: Pure PCIe BAR4 (--tx-mode none, zero NIX0/LMT/STEORL) apples-to-apples sweep
of Host TX trailing-first batching B ∈ {1..64} for Normal-WB (u1) vs MT_NORMAL_NC (u1)
+ MT_NORMAL_NC (adapt-u4) at B ∈ {1, 4, 16, 64} (W=256, 4 card cores, n=3, lost=0).
"""
import json
import statistics
from pathlib import Path
import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG = ROOT / "logs/mrv-350-2026-12-04/trailing_first_batch_noeth.jsonl"
OUT_PNG = ROOT / "docs/figures/mrv-350-trailing-first-batch-noeth.png"
OUT_SVG = ROOT / "docs/figures/mrv-350-trailing-first-batch-noeth.svg"

BATCHES = [1, 2, 4, 8, 16, 32, 64]
ADAPT_IDX = [0, 2, 4, 6]
ADAPT_B = [1, 4, 16, 64]


def load_grouped():
    rows = [json.loads(line) for line in LOG.read_text().splitlines() if line.strip()]
    by_exp = {}
    for r in rows:
        by_exp.setdefault(r["exp"], []).append(r)
    return by_exp


def med(by_exp, exp, fn):
    return statistics.median(fn(r) for r in by_exp[exp])


def main():
    by_exp = load_grouped()
    xs = np.arange(len(BATCHES))
    xlabels = [str(b) for b in BATCHES]

    wb_open = [med(by_exp, f"noeth_oneway_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_open = [med(by_exp, f"noeth_oneway_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    a4_open = [med(by_exp, f"noeth_oneway_nc_adaptu4_w256_b{b}", lambda r: r["mpps"]) for b in ADAPT_B]

    wb_closed = [med(by_exp, f"noeth_closed_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_closed = [med(by_exp, f"noeth_closed_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    a4_closed = [med(by_exp, f"noeth_closed_nc_adaptu4_w256_b{b}", lambda r: r["mpps"]) for b in ADAPT_B]

    wb_inv = [med(by_exp, f"noeth_oneway_wb_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    nc_inv = [med(by_exp, f"noeth_oneway_nc_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    wb_exl = [med(by_exp, f"noeth_oneway_wb_w256_b{b}", lambda r: r["exlmn_per_pkt"]) for b in BATCHES]
    nc_exl = [med(by_exp, f"noeth_oneway_nc_w256_b{b}", lambda r: r["exlmn_per_pkt"]) for b in BATCHES]

    wb_p50 = [med(by_exp, f"noeth_closed_wb_w256_b{b}", lambda r: r["p50_ns"] / 1e3) for b in BATCHES]
    wb_p99 = [med(by_exp, f"noeth_closed_wb_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]
    nc_p50 = [med(by_exp, f"noeth_closed_nc_w256_b{b}", lambda r: r["p50_ns"] / 1e3) for b in BATCHES]
    nc_p99 = [med(by_exp, f"noeth_closed_nc_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]
    a4_p50 = [med(by_exp, f"noeth_closed_nc_adaptu4_w256_b{b}", lambda r: r["p50_ns"] / 1e3) for b in ADAPT_B]
    a4_p99 = [med(by_exp, f"noeth_closed_nc_adaptu4_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in ADAPT_B]

    print("=== Pure PCIe BAR4 (--tx-mode none, NO NIX0) Median Table (W=256, 4 card cores, n=3, lost=0) ===")
    for i, b in enumerate(BATCHES):
        print(
            f"B={b:<2d} | open: WB={wb_open[i]:5.2f} NC={nc_open[i]:5.2f} | "
            f"closed: WB={wb_closed[i]:5.2f} ({wb_p50[i]:5.2f}/{wb_p99[i]:5.2f}us) "
            f"NC={nc_closed[i]:5.2f} ({nc_p50[i]:5.2f}/{nc_p99[i]:5.2f}us) | "
            f"L2inv: WB={wb_inv[i]:.4f} NC={nc_inv[i]:.4f} | "
            f"EXLMN: WB={wb_exl[i]:.3f} NC={nc_exl[i]:.3f}"
        )
    for j, b in enumerate(ADAPT_B):
        print(f"NC adapt-u4 B={b:<2d} | open={a4_open[j]:5.2f} | closed={a4_closed[j]:5.2f} ({a4_p50[j]:5.2f}/{a4_p99[j]:5.2f}us)")

    fig, axes = plt.subplots(1, 3, figsize=(16.0, 5.1), dpi=180)
    fig.suptitle(
        "MRV-350：去掉 NIX0 线速发包 (--tx-mode none) 后的纯 PCIe BAR4 一致性与批处理微基准\n"
        "(64 B, W=256, 4卡核, credit_step=16, n=3 中位数, eth_sw=0, lost=bad=torn=0)",
        fontsize=11.4, fontweight="bold", y=0.99,
    )

    # Panel (a): Open & Closed Throughput (NO-ETH)
    ax = axes[0]
    ax.plot(xs, wb_open, "s-", color="#d62728", lw=2.3, ms=6.0, label="Normal-WB (u1) 开环")
    ax.plot(xs, nc_open, "o--", color="#1f77b4", lw=2.3, ms=6.0, label="MT_NORMAL_NC (u1) 开环")
    ax.plot(ADAPT_IDX, a4_open, "*:", color="#0284c7", lw=2.0, ms=9.5, label="MT_NORMAL_NC (adapt-u4) 开环")
    ax.plot(xs, wb_closed, "D-", color="#ff7f0e", lw=2.0, ms=5.2, label="Normal-WB (u1) 闭环")
    ax.plot(xs, nc_closed, "^--", color="#2ca02c", lw=2.0, ms=5.4, label="MT_NORMAL_NC (u1) 闭环")
    ax.axhspan(12.0, 15.0, color="#fecaca", alpha=0.30, zorder=0)

    ax.annotate("去掉 NIX0 后 B=1 仍锁定 13.5 Mpps\n→ 悬崖 100% 源于 PCIe WB 一致性!\nNC u1 52.0 / adapt-u4 63.7 (4.7×)",
                xy=(0, wb_open[0]), xytext=(0.45, 70),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=7.3, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))
    ax.annotate("B=2..16 两线重合\n(受 Host SFENCE 封顶)",
                xy=(2, wb_open[2]), xytext=(1.95, 31),
                arrowprops=dict(arrowstyle="->", color="#374151", lw=1.1),
                fontsize=7.3, color="#374151", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.84))
    ax.annotate("B=64 开环打平:\nWB u1 93.8 vs NC adapt-u4 93.2\n(NC u1 81.9)",
                xy=(6, a4_open[-1]), xytext=(2.85, 53),
                arrowprops=dict(arrowstyle="->", color="#0284c7", lw=1.1),
                fontsize=7.3, color="#0284c7", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核; B=1 无 SFENCE)")
    ax.set_ylabel("纯 PCIe BAR4 吞吐量 (Mpps)")
    ax.set_ylim(0, 122)
    ax.set_title("(a) 吞吐：悬崖与 NIX0 无关，B=64 NC adapt-u4 打平 WB")
    ax.legend(loc="upper left", fontsize=6.7, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): Pure PCIe Coherence Tax (L2D_INVAL & TAD_EXLMN without NIX0 +2.0 floor!)
    ax = axes[1]
    ax.plot(xs, wb_exl, "^-", color="#7c3aed", lw=2.2, ms=6.0, label="WB 开环 TAD_EXLMN/包")
    ax.plot(xs, wb_inv, "s--", color="#d62728", lw=2.2, ms=5.8, label="WB 开环 L2D_INVAL/包")
    ax.plot(xs, nc_exl, "v-.", color="#059669", lw=2.2, ms=6.0, label="NC 开环 TAD_EXLMN/包 (降至 0.008!)")
    ax.plot(xs, nc_inv, "o:", color="#1f77b4", lw=2.2, ms=5.6, label="NC 开环 L2D_INVAL/包 (≈ 0.0002)")

    ax.annotate("去掉 NIX0 (+2.0 偏移) 后\n纯 BAR4 监听彻底裸露:\nWB B=1: EXLMN=2.78, L2=1.74",
                xy=(0, wb_exl[0]), xytext=(0.65, 2.15),
                arrowprops=dict(arrowstyle="->", color="#5b21b6", lw=1.1),
                fontsize=7.4, color="#5b21b6", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.86))
    ax.annotate("WB 开到 B=64 仍留高底噪:\nEXLMN=0.785, L2_INV=0.778/包",
                xy=(4, wb_inv[4]), xytext=(2.15, 1.32),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.1),
                fontsize=7.5, color="#b91c1c", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.86))
    ax.annotate("NC 几乎归零 (B=64):\nEXLMN=0.008 (低 98×!)\nL2_INV=0.0002 (低 3900×!)",
                xy=(5, nc_exl[5]), xytext=(2.35, 0.28),
                arrowprops=dict(arrowstyle="->", color="#047857", lw=1.1),
                fontsize=7.5, color="#047857", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("纯 PCIe 监听 / L2 失效计数 (次/包)")
    ax.set_ylim(-0.12, 3.15)
    ax.set_title("(b) 去 NIX0 后纯监听：NC 归零 (0.008)，WB 残留 ~0.8")
    ax.legend(loc="upper right", fontsize=6.9, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (c): Closed-loop p50 & p99 latency (NO-ETH)
    ax = axes[2]
    ax.plot(xs, wb_p99, "s-", color="#d62728", lw=2.3, ms=6.0, label="Normal-WB (u1) 闭环 p99")
    ax.plot(xs, nc_p99, "o--", color="#1f77b4", lw=2.2, ms=5.8, label="MT_NORMAL_NC (u1) 闭环 p99")
    ax.plot(xs, wb_p50, "D-", color="#ff7f0e", lw=1.8, ms=4.8, label="Normal-WB (u1) 闭环 p50")
    ax.plot(xs, nc_p50, "^--", color="#2ca02c", lw=1.8, ms=5.0, label="MT_NORMAL_NC (u1) 闭环 p50")
    ax.scatter([0], [a4_p99[0]], color="#0284c7", marker="*", s=120, zorder=6,
               label=f"NC adapt-u4 B=1 p99 ({a4_p99[0]:.2f} µs)")

    ax.annotate("B=1 WB 积压排队\np50=18.8 / p99=19.7 µs",
                xy=(0, wb_p99[0]), xytext=(0.75, 15.2),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=7.8, color="#991b1b", fontweight="bold")
    ax.annotate("B=1 NC adapt-u4\np50=1.32 / p99=2.94 µs\n(无需 Host 攒批!)",
                xy=(0, a4_p99[0]), xytext=(0.75, 8.6),
                arrowprops=dict(arrowstyle="->", color="#0284c7", lw=1.1),
                fontsize=7.6, color="#0284c7", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.85))
    ax.annotate("B=4..16 几乎重合\np99 ≈ 1.9–2.1 µs",
                xy=(3, wb_p99[3]), xytext=(2.05, 4.9),
                arrowprops=dict(arrowstyle="->", color="#047857", lw=1.1),
                fontsize=7.6, color="#047857", fontweight="bold")
    ax.annotate("B=64 批内串行回升\nWB 4.25 / NC 5.09 µs",
                xy=(6, nc_p99[6]), xytext=(3.35, 10.6),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.6, color="#1d4ed8", fontweight="bold")

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("闭环端到端延迟 (µs)")
    ax.set_ylim(0, 24.5)
    ax.set_title("(c) 闭环延迟 (W=256, 去 NIX0)：B=1 NC 低 6.7×")
    ax.legend(loc="upper right", fontsize=6.8, frameon=True)
    ax.grid(True, alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.91])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
