#!/usr/bin/env python3
"""MRV-350: Apples-to-apples sweep of Host TX trailing-first batching B ∈ {1..64}
for BOTH Normal-WB (u1) and MT_NORMAL_NC (u1), plus MT_NORMAL_NC (adapt-u4, B=1) reference,
under open-loop & closed-loop W=256 (4 card cores, credit_step=16, n=3, lost=0).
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
LOG = ROOT / "logs/mrv-350-2026-12-04/trailing_first_batch.jsonl"
OUT_PNG = ROOT / "docs/figures/mrv-350-trailing-first-batch.png"
OUT_SVG = ROOT / "docs/figures/mrv-350-trailing-first-batch.svg"

BATCHES = [1, 2, 4, 8, 16, 32, 64]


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

    wb_open_mpps = [med(by_exp, f"tfirst_oneway_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    wb_closed_mpps = [med(by_exp, f"tfirst_closed_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_open_mpps = [med(by_exp, f"tfirst_oneway_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_closed_mpps = [med(by_exp, f"tfirst_closed_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]

    nc_a4_open_b1 = med(by_exp, "tfirst_oneway_nc_adaptu4_w256_b1", lambda r: r["mpps"])
    nc_a4_closed_b1 = med(by_exp, "tfirst_closed_nc_adaptu4_w256_b1", lambda r: r["mpps"])
    nc_a4_closed_p50 = med(by_exp, "tfirst_closed_nc_adaptu4_w256_b1", lambda r: r["p50_ns"] / 1e3)
    nc_a4_closed_p99 = med(by_exp, "tfirst_closed_nc_adaptu4_w256_b1", lambda r: r["p99_ns"] / 1e3)

    wb_open_inval = [med(by_exp, f"tfirst_oneway_wb_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    nc_open_inval = [med(by_exp, f"tfirst_oneway_nc_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    wb_open_exlmn = [med(by_exp, f"tfirst_oneway_wb_w256_b{b}", lambda r: r["exlmn_per_pkt"]) for b in BATCHES]
    nc_open_exlmn = [med(by_exp, f"tfirst_oneway_nc_w256_b{b}", lambda r: r["exlmn_per_pkt"]) for b in BATCHES]

    wb_closed_p50 = [med(by_exp, f"tfirst_closed_wb_w256_b{b}", lambda r: r["p50_ns"] / 1e3) for b in BATCHES]
    wb_closed_p99 = [med(by_exp, f"tfirst_closed_wb_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]
    nc_closed_p50 = [med(by_exp, f"tfirst_closed_nc_w256_b{b}", lambda r: r["p50_ns"] / 1e3) for b in BATCHES]
    nc_closed_p99 = [med(by_exp, f"tfirst_closed_nc_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]

    print("=== Apples-to-Apples Median Table (W=256, 4 card cores, u1, n=3, lost=0) ===")
    for i, b in enumerate(BATCHES):
        print(
            f"B={b:<2d} | open: WB={wb_open_mpps[i]:5.2f} NC={nc_open_mpps[i]:5.2f} | "
            f"closed: WB={wb_closed_mpps[i]:5.2f} ({wb_closed_p50[i]:5.2f}/{wb_closed_p99[i]:5.2f}us) "
            f"NC={nc_closed_mpps[i]:5.2f} ({nc_closed_p50[i]:5.2f}/{nc_closed_p99[i]:5.2f}us) | "
            f"L2inv: WB={wb_open_inval[i]:.4f} NC={nc_open_inval[i]:.4f} | "
            f"EXLMN: WB={wb_open_exlmn[i]:.3f} NC={nc_open_exlmn[i]:.3f}"
        )
    print(f"NC adapt-u4 B=1 (zero SFENCE): open={nc_a4_open_b1:.2f} Mpps | closed={nc_a4_closed_b1:.2f} Mpps ({nc_a4_closed_p50:.2f}/{nc_a4_closed_p99:.2f}us)")

    fig, axes = plt.subplots(1, 3, figsize=(16.0, 5.1), dpi=180)
    fig.suptitle(
        "MRV-350：同口径对比 — Normal-WB vs MT_NORMAL_NC 在 Host TX 尾槽先写批次 B=1..64 下的表现\n"
        "(64 B, W=256, 4卡核 u1 同等轮询, credit_step=16, n=3 中位数, lost=bad=torn=0)",
        fontsize=11.4, fontweight="bold", y=0.99,
    )

    # Panel (a): Open-loop & Closed-loop Throughput (WB u1 vs NC u1 across B=1..64 + NC adapt-u4 B=1)
    ax = axes[0]
    ax.plot(xs, wb_open_mpps, "s-", color="#d62728", lw=2.3, ms=6.0, label="Normal-WB (u1) 开环")
    ax.plot(xs, nc_open_mpps, "o--", color="#1f77b4", lw=2.3, ms=6.0, label="MT_NORMAL_NC (u1) 开环")
    ax.plot(xs, wb_closed_mpps, "D-", color="#ff7f0e", lw=2.0, ms=5.3, label="Normal-WB (u1) 闭环")
    ax.plot(xs, nc_closed_mpps, "^--", color="#2ca02c", lw=2.0, ms=5.5, label="MT_NORMAL_NC (u1) 闭环")
    ax.axhline(nc_a4_open_b1, color="#0284c7", ls=":", lw=1.9,
               label=f"NC adapt-u4 B=1 零攒批开环 ({nc_a4_open_b1:.1f} Mpps)")
    ax.axhspan(12.0, 15.0, color="#fecaca", alpha=0.30, zorder=0)

    ax.annotate("B=1 零攒批：\nNC u1 47.0 vs WB 13.5 (3.5×)\nNC adapt-u4 达 81.2 (6.0×)",
                xy=(0, nc_open_mpps[0]), xytext=(0.45, 56),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.2),
                fontsize=7.6, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.85))
    ax.annotate("B=2..16 两线重合\n(受 Host 每批 SFENCE 封顶)",
                xy=(2, wb_open_mpps[2]), xytext=(2.05, 29),
                arrowprops=dict(arrowstyle="->", color="#374151", lw=1.1),
                fontsize=7.4, color="#374151", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.82))
    ax.annotate("B=32: NC 73.2 > WB 70.0\nB=64: WB 86.0 > NC u1 71.9\n(WB 靠硬件预取, NC 需 adapt-u4)",
                xy=(6, wb_open_mpps[6]), xytext=(3.05, 51),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=7.2, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核; B=1 无 SFENCE)")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_ylim(0, 114)
    ax.set_title("(a) 吞吐：B=2..32 持平，B=1 NC 碾压，B=64 WB 硬件预取领先")
    ax.legend(loc="upper left", fontsize=6.7, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): PMU Snoop & L2 Invalidation Floor (WB vs NC across B=1..64)
    ax = axes[1]
    ax2 = ax.twinx()
    l1 = ax.plot(xs, wb_open_inval, "s-", color="#d62728", lw=2.3, ms=6.0, label="WB 开环 L2D_INVAL/包 (左)")
    l2 = ax.plot(xs, nc_open_inval, "o--", color="#1f77b4", lw=2.2, ms=5.8, label="NC 开环 L2D_INVAL/包 ≈ 0 (左)")
    l3 = ax2.plot(xs, wb_open_exlmn, "^-.", color="#7c3aed", lw=2.0, ms=5.5, label="WB 开环 TAD_EXLMN/包 (右)")
    l4 = ax2.plot(xs, nc_open_exlmn, "v:", color="#059669", lw=2.0, ms=5.5, label="NC 开环 TAD_EXLMN/包 (右)")

    ax.annotate("WB B=2 除轮询竞争\n(1.68→1.00)，但仍留\n0.81–0.88 次/包底噪",
                xy=(2, wb_open_inval[2]), xytext=(1.75, 1.33),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.1),
                fontsize=7.7, color="#b91c1c", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.85))
    ax.annotate("MT_NORMAL_NC 全程零监听失效\nL2_INVAL = 0.0002–0.0013 (低 >1000×)\nTAD_EXLMN 稳定 2.01 (低 30%)",
                xy=(4, nc_open_inval[4]), xytext=(1.55, 0.25),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.5, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("ARM64 私有 L2 监听失效 (次/包)", color="#b91c1c")
    ax2.set_ylabel("TAD_SNP_EXLMN 监听 (次/包)", color="#6d28d9")
    ax.set_ylim(-0.10, 2.30)
    ax2.set_ylim(1.5, 5.8)
    ax.set_title("(b) PMU 对比：同等开批下 NC 仍省 >1000× L2 失效")
    lines = l1 + l2 + l3 + l4
    ax.legend(lines, [ln.get_label() for ln in lines], loc="upper right", fontsize=6.9, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (c): Closed-loop p50 & p99 latency (WB u1 vs NC u1 across B=1..64)
    ax = axes[2]
    ax.plot(xs, wb_closed_p99, "s-", color="#d62728", lw=2.3, ms=6.0, label="Normal-WB (u1) 闭环 p99")
    ax.plot(xs, nc_closed_p99, "o--", color="#1f77b4", lw=2.2, ms=5.8, label="MT_NORMAL_NC (u1) 闭环 p99")
    ax.plot(xs, wb_closed_p50, "D-", color="#ff7f0e", lw=1.8, ms=4.8, label="Normal-WB (u1) 闭环 p50")
    ax.plot(xs, nc_closed_p50, "^--", color="#2ca02c", lw=1.8, ms=5.0, label="MT_NORMAL_NC (u1) 闭环 p50")
    ax.scatter([0], [nc_a4_closed_p99], color="#0284c7", marker="*", s=110, zorder=6,
               label=f"NC adapt-u4 B=1 p99 ({nc_a4_closed_p99:.2f} µs)")

    ax.annotate("B=1 WB 积压排队\np50=18.8 / p99=19.7 µs",
                xy=(0, wb_closed_p99[0]), xytext=(0.75, 15.2),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=7.8, color="#991b1b", fontweight="bold")
    ax.annotate("B=1 NC adapt-u4\np50=1.44 / p99=2.91 µs\n(无需 Host 攒批!)",
                xy=(0, nc_a4_closed_p99), xytext=(0.75, 8.6),
                arrowprops=dict(arrowstyle="->", color="#0284c7", lw=1.1),
                fontsize=7.6, color="#0284c7", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.85))
    ax.annotate("B=4..8 两者几乎重叠\np99 ≈ 2.0–2.1 µs",
                xy=(3, nc_closed_p99[3]), xytext=(2.1, 4.9),
                arrowprops=dict(arrowstyle="->", color="#047857", lw=1.1),
                fontsize=7.6, color="#047857", fontweight="bold")
    ax.annotate("B=64 批内串行回升\nWB 4.99 / NC 6.01 µs",
                xy=(6, nc_closed_p99[6]), xytext=(3.4, 11.4),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.6, color="#1d4ed8", fontweight="bold")

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("闭环端到端延迟 (µs)")
    ax.set_ylim(0, 24.5)
    ax.set_title("(c) 闭环延迟 (W=256)：B=4..16 重合，B=1 NC 大幅领先")
    ax.legend(loc="upper right", fontsize=6.8, frameon=True)
    ax.grid(True, alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.91])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
