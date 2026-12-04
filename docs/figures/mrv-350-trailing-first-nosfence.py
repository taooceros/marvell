#!/usr/bin/env python3
"""MRV-350: Host TX trailing-first WITHOUT _mm_sfence() (per-slot 1-bit phase check only)
vs WITH _mm_sfence(), under pure PCIe BAR4 (--tx-mode none, W=256, 4 card cores, u1, n=3).
Reveals the x86 WC/LFB reorder Catch-22 for Normal-WB vs across-the-board win for MT_NORMAL_NC.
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
LOG_NOSF = ROOT / "logs/mrv-350-2026-12-04/trailing_first_batch_nosfence.jsonl"
LOG_SF = ROOT / "logs/mrv-350-2026-12-04/trailing_first_batch_noeth.jsonl"
OUT_PNG = ROOT / "docs/figures/mrv-350-trailing-first-nosfence.png"
OUT_SVG = ROOT / "docs/figures/mrv-350-trailing-first-nosfence.svg"

BATCHES = [1, 2, 4, 8, 16, 32, 64]


def load_grouped(path: Path):
    rows = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    by_exp = {}
    for r in rows:
        by_exp.setdefault(r["exp"], []).append(r)
    return by_exp


def med(by_exp, exp, fn):
    return statistics.median(fn(r) for r in by_exp[exp])


def main():
    nosf = load_grouped(LOG_NOSF)
    sf = load_grouped(LOG_SF)
    xs = np.arange(len(BATCHES))
    xlabels = [str(b) for b in BATCHES]

    # Open-loop throughput (Mpps)
    wb_open_nosf = [med(nosf, f"nosf_oneway_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    wb_open_sf = [med(sf, f"noeth_oneway_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_open_nosf = [med(nosf, f"nosf_oneway_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_open_sf = [med(sf, f"noeth_oneway_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]

    # Closed-loop throughput & p99 latency
    wb_cl_nosf = [med(nosf, f"nosf_closed_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    wb_cl_sf = [med(sf, f"noeth_closed_wb_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_cl_nosf = [med(nosf, f"nosf_closed_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_cl_sf = [med(sf, f"noeth_closed_nc_w256_b{b}", lambda r: r["mpps"]) for b in BATCHES]

    wb_p99_nosf = [med(nosf, f"nosf_closed_wb_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]
    wb_p99_sf = [med(sf, f"noeth_closed_wb_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]
    nc_p99_nosf = [med(nosf, f"nosf_closed_nc_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]
    nc_p99_sf = [med(sf, f"noeth_closed_nc_w256_b{b}", lambda r: r["p99_ns"] / 1e3) for b in BATCHES]

    # PMU: L2D_INVAL/pkt & empty_polls/pkt (open-loop)
    wb_inv_nosf = [med(nosf, f"nosf_oneway_wb_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    wb_inv_sf = [med(sf, f"noeth_oneway_wb_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    nc_inv_nosf = [med(nosf, f"nosf_oneway_nc_w256_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    wb_emp_nosf = [med(nosf, f"nosf_oneway_wb_w256_b{b}", lambda r: r["empty_polls_per_pkt"]) for b in BATCHES]
    nc_emp_nosf = [med(nosf, f"nosf_oneway_nc_w256_b{b}", lambda r: r["empty_polls_per_pkt"]) for b in BATCHES]

    print("=== NO-SFENCE vs +SFENCE Median Table (--tx-mode none, W=256, 4 card cores, u1, n=3, lost=0) ===")
    for i, b in enumerate(BATCHES):
        print(
            f"B={b:<2d} | open WB: -SF={wb_open_nosf[i]:6.2f} +SF={wb_open_sf[i]:5.2f} | "
            f"open NC: -SF={nc_open_nosf[i]:5.2f} +SF={nc_open_sf[i]:5.2f} | "
            f"closed -SF: WB={wb_cl_nosf[i]:5.2f} (p99={wb_p99_nosf[i]:5.2f}us) "
            f"NC={nc_cl_nosf[i]:5.2f} (p99={nc_p99_nosf[i]:5.2f}us) | "
            f"WB -SF L2inv={wb_inv_nosf[i]:.3f} empty={wb_emp_nosf[i]:5.1f} | NC -SF empty={nc_emp_nosf[i]:.2f}"
        )

    fig, axes = plt.subplots(1, 3, figsize=(16.2, 5.2), dpi=180)
    fig.suptitle(
        "MRV-350：去掉 Host _mm_sfence()（仅靠每槽 1-bit Phase 序检）— WB 陷入 x86 WC 乱序两难，NC 全线释放\n"
        "(纯 PCIe BAR4 --tx-mode none, 64 B, W=256, 4卡核 u1, n=3 中位数, lost=bad=torn=0)",
        fontsize=11.3, fontweight="bold", y=0.99,
    )

    # Panel (a): Open-loop Throughput (-SFENCE vs +SFENCE)
    ax = axes[0]
    ax.plot(xs, nc_open_nosf, "o-", color="#1f77b4", lw=2.5, ms=6.5, label="MT_NORMAL_NC (u1) 去 SFENCE")
    ax.plot(xs, wb_open_nosf, "s-", color="#d62728", lw=2.5, ms=6.2, label="Normal-WB (u1) 去 SFENCE")
    ax.plot(xs, nc_open_sf, "o:", color="#93c5fd", lw=1.7, ms=4.5, label="MT_NORMAL_NC (u1) 有 SFENCE")
    ax.plot(xs, wb_open_sf, "s--", color="#fca5a5", lw=1.8, ms=4.5, label="Normal-WB (u1) 有 SFENCE")
    ax.axhspan(12.0, 15.0, color="#fecaca", alpha=0.30, zorder=0)

    ax.annotate("WB 去 SFENCE B=2..16 被打回悬崖!\n(x86 WC/LFB 乱序冲出头槽 0)\nB=4: 13.5 vs NC 60.6 (4.5×)",
                xy=(2, wb_open_nosf[2]), xytext=(0.05, 70),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.2),
                fontsize=7.2, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))
    ax.annotate("NC 去 SFENCE 全线起飞\nB=32 达 97.4 (打平 WB 98.7)",
                xy=(5, nc_open_nosf[5]), xytext=(2.95, 114),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.2, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.annotate("WB 需 B≥32 (超 LFB 深度)\n才脱崖冲至 98.7 / 106.3 Mpps",
                xy=(5, wb_open_nosf[5]), xytext=(2.75, 22),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.1),
                fontsize=7.2, color="#b91c1c", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("纯 PCIe BAR4 开环吞吐量 (Mpps)")
    ax.set_ylim(0, 134)
    ax.set_title("(a) 开环吞吐：B=1..16 NC (-SF) 领先 WB 2.6–4.5×")
    ax.legend(loc="upper left", fontsize=6.7, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): PMU Proof — L2D_INVAL/pkt & empty_polls/pkt (-SFENCE vs +SFENCE)
    ax = axes[1]
    ax2 = ax.twinx()
    l1 = ax.plot(xs, wb_inv_nosf, "s-", color="#d62728", lw=2.3, ms=6.0, label="WB 去 SFENCE L2_INVAL/包 (左)")
    l2 = ax.plot(xs, wb_inv_sf, "s--", color="#fca5a5", lw=1.8, ms=4.8, label="WB 有 SFENCE L2_INVAL/包 (左)")
    l3 = ax.plot(xs, nc_inv_nosf, "o-", color="#1f77b4", lw=2.2, ms=5.8, label="NC 去 SFENCE L2_INVAL ≈ 0 (左)")
    l4 = ax2.plot(xs, wb_emp_nosf, "^-.", color="#7c3aed", lw=2.0, ms=5.5, label="WB 去 SFENCE 空轮询/包 (右)")
    l5 = ax2.plot(xs, nc_emp_nosf, "v:", color="#059669", lw=2.0, ms=5.5, label="NC 去 SFENCE 空轮询/包 (右)")

    ax.annotate("去 SFENCE 后 WB B=2..16\n空轮询重飙 29–68 次/包\nL2 失效反弹至 1.20–1.71/包",
                xy=(2, wb_inv_nosf[2]), xytext=(0.25, 0.54),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.1),
                fontsize=7.3, color="#b91c1c", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.annotate("NC 去 SFENCE 全程:\nL2 失效 ≈ 0.0002–0.0006/包\n空轮询仅 0.29–2.44 次/包",
                xy=(4, nc_inv_nosf[4]), xytext=(1.95, 0.28),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.4, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("ARM64 私有 L2 监听失效 (次/包)", color="#b91c1c")
    ax2.set_ylabel("卡核空轮询重试 (次/包)", color="#6d28d9")
    ax.set_ylim(-0.10, 2.45)
    ax2.set_ylim(-3, 88)
    ax.set_title("(b) PMU 证据：去 SFENCE 下 WB 乱序重燃监听与空轮询")
    lines = l1 + l2 + l3 + l4 + l5
    ax.legend(lines, [ln.get_label() for ln in lines], loc="upper right", fontsize=6.6, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (c): Closed-loop Throughput & p99 Latency (-SFENCE vs +SFENCE)
    ax = axes[2]
    ax2 = ax.twinx()
    c1 = ax.plot(xs, nc_cl_nosf, "o-", color="#1f77b4", lw=2.4, ms=6.0, label="NC 去 SFENCE 闭环吞吐 (左)")
    c2 = ax.plot(xs, wb_cl_nosf, "s-", color="#d62728", lw=2.3, ms=5.8, label="WB 去 SFENCE 闭环吞吐 (左)")
    c3 = ax.plot(xs, nc_cl_sf, "o:", color="#93c5fd", lw=1.6, ms=4.2, label="NC 有 SFENCE 闭环吞吐 (左)")
    c4 = ax2.plot(xs, wb_p99_nosf, "^--", color="#ea580c", lw=2.0, ms=5.5, label="WB 去 SFENCE p99 延迟 (右)")
    c5 = ax2.plot(xs, nc_p99_nosf, "v-.", color="#059669", lw=2.0, ms=5.5, label="NC 去 SFENCE p99 延迟 (右)")

    ax2.annotate("WB 去 SFENCE B=2..8\np99 飙回 14.3–19.8 µs!\n(NC 仅 2.56–3.15, 低 6–8×)",
                 xy=(2, wb_p99_nosf[2]), xytext=(2.95, 20.4),
                 arrowprops=dict(arrowstyle="->", color="#c2410c", lw=1.1),
                 fontsize=7.2, color="#c2410c", fontweight="bold",
                 bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.annotate("NC 去 SFENCE 闭环 B=2..8\n吞吐飙升 26.2→34.8 Mpps",
                xy=(2, nc_cl_nosf[2]), xytext=(0.05, 56.5),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.2, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("闭环吞吐量 (Mpps)", color="#1d4ed8")
    ax2.set_ylabel("闭环 p99 尾延迟 (µs)", color="#c2410c")
    ax.set_ylim(0, 66)
    ax2.set_ylim(0, 27)
    ax.set_title("(c) 闭环吞吐与 p99：B=2..8 NC (-SF) 双杀 WB")
    lines_c = c1 + c2 + c3 + c4 + c5
    ax.legend(lines_c, [ln.get_label() for ln in lines_c], loc="lower right", fontsize=6.5, frameon=True)
    ax.grid(True, alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.91])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
