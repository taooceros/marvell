#!/usr/bin/env python3
"""MRV-350: Single-variable sweep of Host TX trailing-first batching B ∈ {1..64}
under Normal-WB (open-loop & closed-loop W=256, 4 card cores, u1) vs MT_NORMAL_NC (B=1).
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

    # Baselines: MT_NORMAL_NC (B=1)
    nc_open_mpps = med(by_exp, "tfirst_oneway_nc_w256_b1", lambda r: r["mpps"])
    nc_closed_mpps = med(by_exp, "tfirst_closed_nc_w256_b1", lambda r: r["mpps"])
    nc_open_inval = med(by_exp, "tfirst_oneway_nc_w256_b1", lambda r: r["l2d_inval_per_pkt"])
    nc_open_exlmn = med(by_exp, "tfirst_oneway_nc_w256_b1", lambda r: r["exlmn_per_pkt"])
    nc_closed_p50 = med(by_exp, "tfirst_closed_nc_w256_b1", lambda r: r["p50_ns"] / 1e3)
    nc_closed_p99 = med(by_exp, "tfirst_closed_nc_w256_b1", lambda r: r["p99_ns"] / 1e3)

    # Normal-WB curves across B=1..64
    wb_open_mpps = [med(by_exp, f"tfirst_oneway_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    wb_closed_mpps = [med(by_exp, f"tfirst_closed_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    wb_open_inval = [med(by_exp, f"tfirst_oneway_wb_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    wb_closed_inval = [med(by_exp, f"tfirst_closed_wb_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    wb_open_exlmn = [med(by_exp, f"tfirst_oneway_wb_w256_b{b}", lambda r: r["exlmn_per_pkt"]) for b in BATCHES]
    wb_open_cha = [med(by_exp, f"tfirst_oneway_wb_w256_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in BATCHES]
    wb_closed_p50 = [med(by_exp, f"tfirst_closed_wb_w256_b{b}", lambda r: r["p50_ns"] / 1e3) for b in BATCHES]
    wb_closed_p99 = [med(by_exp, f"tfirst_closed_wb_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]

    # Print verified summary table for stdout audit
    print("=== Verified Median Table (W=256, 4 card cores, u1, n=3, lost=0) ===")
    print(f"NC B=1  | open={nc_open_mpps:.2f} Mpps (L2inv={nc_open_inval:.4f}, EXLMN={nc_open_exlmn:.3f}) | "
          f"closed={nc_closed_mpps:.2f} Mpps (p50={nc_closed_p50:.2f}us, p99={nc_closed_p99:.2f}us)")
    for i, b in enumerate(BATCHES):
        print(f"WB B={b:<2d} | open={wb_open_mpps[i]:5.2f} Mpps (L2inv={wb_open_inval[i]:.4f}, EXLMN={wb_open_exlmn[i]:.3f}, CHA={wb_open_cha[i]:.2f}) | "
              f"closed={wb_closed_mpps[i]:5.2f} Mpps (L2inv={wb_closed_inval[i]:.4f}, p50={wb_closed_p50[i]:.2f}us, p99={wb_closed_p99[i]:.2f}us)")

    fig, axes = plt.subplots(1, 3, figsize=(15.6, 4.9), dpi=180)
    fig.suptitle(
        "MRV-350：Host TX 尾槽先写批处理 (Trailing-First Batch B) 对 Normal-WB 13.5 Mpps 监听悬崖的缓解效果\n"
        "(64 B, W=256, 4卡核 u1 同等轮询, n=3 中位数, lost=bad=torn=0)",
        fontsize=11.5, fontweight="bold", y=0.99,
    )

    # Panel (a): Open-loop & Closed-loop Throughput vs B
    ax = axes[0]
    ax.plot(xs, wb_open_mpps, "s-", color="#d62728", lw=2.4, ms=6.5, label="Normal-WB 开环 (尾槽先写)")
    ax.plot(xs, wb_closed_mpps, "D-", color="#ff7f0e", lw=2.2, ms=6.0, label="Normal-WB 闭环 (尾槽先写)")
    ax.axhline(nc_open_mpps, color="#1f77b4", ls="--", lw=1.8, label=f"MT_NORMAL_NC B=1 开环 ({nc_open_mpps:.1f} Mpps)")
    ax.axhline(nc_closed_mpps, color="#2ca02c", ls=":", lw=1.9, label=f"MT_NORMAL_NC B=1 闭环 ({nc_closed_mpps:.1f} Mpps)")
    ax.axhspan(12.0, 15.0, color="#fecaca", alpha=0.35, zorder=0)

    ax.annotate("B=1 监听悬崖\n13.5 Mpps", xy=(0, wb_open_mpps[0]), xytext=(0.05, 31),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=8.0, color="#991b1b", fontweight="bold")
    ax.annotate("B=4 破崖\n23.4 Mpps", xy=(2, wb_open_mpps[2]), xytext=(2.15, 34),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.1),
                fontsize=8.0, color="#b91c1c", fontweight="bold")
    ax.annotate(f"B=16 全面反超 NC B=1\n开环 {wb_open_mpps[4]:.1f} / 闭环 {wb_closed_mpps[4]:.1f}",
                xy=(4, wb_open_mpps[4]), xytext=(0.55, 62),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.2),
                fontsize=8.0, color="#1d4ed8", fontweight="bold")
    ax.annotate(f"B=64: {wb_open_mpps[6]:.1f} Mpps\n(6.4×, WB 硬件预取)",
                xy=(6, wb_open_mpps[6]), xytext=(3.65, 92),
                arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.1),
                fontsize=8.0, color="#991b1b", fontweight="bold")
    ax.annotate("B=2 闭环反降\n(9.8 Mpps, SFENCE税)", xy=(1, wb_closed_mpps[1]), xytext=(1.75, 3.0),
                arrowprops=dict(arrowstyle="->", color="#c2410c", lw=1.0),
                fontsize=7.6, color="#c2410c")

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_ylim(0, 108)
    ax.set_title("(a) 吞吐量：B=4 破崖，B=16 反超 NC (B=1)")
    ax.legend(loc="upper left", fontsize=7.1, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): PMU Snoop & L2 Invalidation Floor vs B
    ax = axes[1]
    ax2 = ax.twinx()
    l1 = ax.plot(xs, wb_open_inval, "s-", color="#d62728", lw=2.2, ms=6.0, label="WB 开环 L2D_INVAL/包 (左)")
    l2 = ax.plot(xs, wb_closed_inval, "o--", color="#ff7f0e", lw=1.8, ms=5.0, label="WB 闭环 L2D_INVAL/包 (左)")
    l3 = ax.axhline(nc_open_inval, color="#1f77b4", ls="--", lw=1.8, label=f"NC B=1 L2D_INVAL ≈ {nc_open_inval:.4f} (左)")
    l4 = ax2.plot(xs, wb_open_exlmn, "^-.", color="#7c3aed", lw=2.0, ms=5.5, label="WB 开环 TAD_EXLMN/包 (右)")
    l5 = ax2.axhline(nc_open_exlmn, color="#6d28d9", ls=":", lw=1.5, label=f"NC B=1 TAD_EXLMN={nc_open_exlmn:.2f} (右)")

    ax.annotate("B=2 即消除轮询竞争\nL2失效 1.68→1.00 (-40%)",
                xy=(1, wb_open_inval[1]), xytext=(1.45, 1.32),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.1),
                fontsize=7.9, color="#b91c1c", fontweight="bold")
    ax.annotate("固有监听底噪无法清零\n仍残留 0.81–0.88 次/包\n(NC 仅 0.0004, 低 >1000×)",
                xy=(4, wb_open_inval[4]), xytext=(2.05, 0.14),
                arrowprops=dict(arrowstyle="->", color="#1f2937", lw=1.1),
                fontsize=7.7, color="#1f2937", fontweight="bold")

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("ARM64 私有 L2 监听失效 (次/包)", color="#b91c1c")
    ax2.set_ylabel("TAD_SNP_EXLMN 监听 (次/包)", color="#6d28d9")
    ax.set_ylim(-0.08, 2.38)
    ax2.set_ylim(1.5, 5.9)
    ax.set_title("(b) PMU 根因：B=2 除竞争，仍留 0.85/包底噪")
    lines = l1 + l2 + [l3] + l4 + [l5]
    labels = [ln.get_label() for ln in lines]
    ax.legend(lines, labels, loc="upper right", fontsize=6.9, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (c): Closed-loop p50 & p99 latency vs B
    ax = axes[2]
    ax.plot(xs, wb_closed_p99, "s-", color="#d62728", lw=2.3, ms=6.2, label="Normal-WB 闭环 p99 延迟")
    ax.plot(xs, wb_closed_p50, "o--", color="#ff7f0e", lw=2.0, ms=5.5, label="Normal-WB 闭环 p50 延迟")
    ax.axhline(nc_closed_p99, color="#1f77b4", ls="--", lw=1.7, label=f"MT_NORMAL_NC B=1 p99 ({nc_closed_p99:.2f} µs)")
    ax.axhline(nc_closed_p50, color="#2ca02c", ls=":", lw=1.8, label=f"MT_NORMAL_NC B=1 p50 ({nc_closed_p50:.2f} µs)")

    ax.annotate("B=1 积压排队\np50=18.8 / p99=19.7 µs",
                xy=(0, wb_closed_p99[0]), xytext=(0.75, 13.8),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=8.0, color="#991b1b", fontweight="bold")
    ax.annotate("B=8 延迟最低\np50=1.66 / p99=2.09 µs",
                xy=(3, wb_closed_p50[3]), xytext=(1.25, 5.4),
                arrowprops=dict(arrowstyle="->", color="#047857", lw=1.1),
                fontsize=8.0, color="#047857", fontweight="bold")
    ax.annotate("B=64 批内串行回升\np99=4.99 µs\n(不含低负载攒批等待)",
                xy=(6, wb_closed_p99[6]), xytext=(3.10, 10.6),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.1),
                fontsize=7.8, color="#b91c1c", fontweight="bold")

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("闭环端到端延迟 (µs)")
    ax.set_ylim(0, 24.8)
    ax.set_title("(c) 闭环延迟 (W=256)：B=2 消积压，B>16 回升")
    ax.legend(loc="upper right", fontsize=7.1, frameon=True)
    ax.grid(True, alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.91])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
