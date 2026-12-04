#!/usr/bin/env python3
"""MRV-350: Pure PCIe BAR4 (--tx-mode none, --tx-no-sfence) with strict credit_step=64
coalescing (idle-only flush at 4096 empty polls) and W=512 (128 slots/core double-buffering)
across B ∈ {1, 2, 4, 8, 16, 32, 64} for Normal-WB (u1) vs MT_NORMAL_NC (u1 + adapt-u4).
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
LOG = ROOT / "logs/mrv-350-2026-12-04/trailing_first_batch_nosfence_cred64.jsonl"
OUT_PNG = ROOT / "docs/figures/mrv-350-trailing-first-nosfence-cred64.png"
OUT_SVG = ROOT / "docs/figures/mrv-350-trailing-first-nosfence-cred64.svg"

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

    wb_mpps = [med(by_exp, f"cred64_oneway_wb_w512_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_mpps = [med(by_exp, f"cred64_oneway_nc_w512_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    a4_mpps = [med(by_exp, f"cred64_oneway_nc_adaptu4_w512_b{b}", lambda r: r["mpps"]) for b in ADAPT_B]

    wb_inv = [med(by_exp, f"cred64_oneway_wb_w512_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    nc_inv = [med(by_exp, f"cred64_oneway_nc_w512_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in BATCHES]
    wb_exl = [med(by_exp, f"cred64_oneway_wb_w512_b{b}", lambda r: r["exlmn_per_pkt"]) for b in BATCHES]
    nc_exl = [med(by_exp, f"cred64_oneway_nc_w512_b{b}", lambda r: r["exlmn_per_pkt"]) for b in BATCHES]

    wb_cha = [med(by_exp, f"cred64_oneway_wb_w512_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in BATCHES]
    nc_cha = [med(by_exp, f"cred64_oneway_nc_w512_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in BATCHES]
    wb_cred = [med(by_exp, f"cred64_oneway_wb_w512_b{b}", lambda r: r["pkts_per_credit_wr"]) for b in BATCHES]
    nc_cred = [med(by_exp, f"cred64_oneway_nc_w512_b{b}", lambda r: r["pkts_per_credit_wr"]) for b in BATCHES]

    print("=== W=512, Strict credit_step=64, NO-SFENCE, NO-ETH Median Table (4 card cores, n=3, lost=0) ===")
    for i, b in enumerate(BATCHES):
        print(
            f"B={b:<2d} | WB={wb_mpps[i]:6.2f} NC={nc_mpps[i]:6.2f} ({nc_mpps[i]/wb_mpps[i]:.2f}x) | "
            f"L2inv: WB={wb_inv[i]:.4f} NC={nc_inv[i]:.4f} | "
            f"EXLMN: WB={wb_exl[i]:.3f} NC={nc_exl[i]:.3f} | "
            f"CHA: WB={wb_cha[i]:5.2f} NC={nc_cha[i]:5.2f} | "
            f"pkts/credWr: WB={wb_cred[i]:.1f} NC={nc_cred[i]:.1f}"
        )
    for j, b in enumerate(ADAPT_B):
        print(f"NC adapt-u4 B={b:<2d} | mpps={a4_mpps[j]:6.2f}")

    fig, axes = plt.subplots(1, 3, figsize=(16.2, 5.1), dpi=180)
    fig.suptitle(
        "MRV-350：严格 PCIe Credit 64 包聚合 + W=512 双缓冲 (去 NIX0, 去 SFENCE) — WB 须 B=64 才脱崖，NC 全程直冲 120 Mpps\n"
        "(64 B, 4卡核 u1, credit_step=64 实测 64.0 包/次回传, n=3 中位数, lost=bad=torn=0)",
        fontsize=11.2, fontweight="bold", y=0.99,
    )

    # Panel (a): Open-loop Throughput (WB u1 vs NC u1 vs NC adapt-u4)
    ax = axes[0]
    ax.plot(xs, nc_mpps, "o-", color="#1f77b4", lw=2.5, ms=6.5, label="MT_NORMAL_NC (u1) 去 SFENCE")
    ax.plot(xs, wb_mpps, "s-", color="#d62728", lw=2.5, ms=6.2, label="Normal-WB (u1) 去 SFENCE")
    ax.scatter([0, 6], [a4_mpps[0], a4_mpps[-1]], color="#0284c7", marker="*", s=135, zorder=6,
               label=f"NC adapt-u4 (B=1: {a4_mpps[0]:.1f} / B=64: {a4_mpps[-1]:.1f})")
    ax.axhspan(12.0, 15.0, color="#fecaca", alpha=0.32, zorder=0)

    ax.annotate("B=1 零攒批:\nNC u1 76.5 (5.7×)\nNC adapt-u4 82.3 (6.1×)",
                xy=(0, nc_mpps[0]), xytext=(0.45, 92),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.2),
                fontsize=7.3, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.annotate("W=512 下 WB B=1..32 仍困悬崖!\nB=16: 21.3 vs NC 96.7 (4.5×)\nB=32: 44.1 vs NC 112.5 (2.5×)",
                xy=(4, wb_mpps[4]), xytext=(0.85, 36),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.2),
                fontsize=7.3, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))
    ax.annotate("B=64 共触 120 Mpps 顶:\nWB 119.9 / NC u1 119.0 / a4 120.3",
                xy=(6, wb_mpps[6]), xytext=(3.18, 130),
                arrowprops=dict(arrowstyle="->", color="#0f766e", lw=1.1),
                fontsize=7.1, color="#0f766e", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核; W=512=128槽/核)")
    ax.set_ylabel("纯 PCIe BAR4 吞吐量 (Mpps)")
    ax.set_ylim(0, 146)
    ax.set_title("(a) 吞吐：B=1..32 NC 领先 2.5–5.7×，B=64 共触 120 Mpps")
    ax.legend(loc="upper left", fontsize=6.7, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): Pure PCIe Coherence Tax (L2D_INVAL & TAD_EXLMN)
    ax = axes[1]
    ax.plot(xs, wb_exl, "^-", color="#7c3aed", lw=2.2, ms=6.0, label="WB 纯 TAD_EXLMN/包")
    ax.plot(xs, wb_inv, "s--", color="#d62728", lw=2.2, ms=5.8, label="WB L2D_INVAL/包")
    ax.plot(xs, nc_exl, "v-.", color="#059669", lw=2.2, ms=5.8, label="NC 纯 TAD_EXLMN/包 (降至 0.009)")
    ax.plot(xs, nc_inv, "o:", color="#1f77b4", lw=2.2, ms=5.6, label="NC L2D_INVAL/包 (≈ 0.0001)")

    ax.annotate("WB B=1..32 高监听不断:\nEXLMN=1.40–2.77\nL2_INV=1.12–1.73/包",
                xy=(4, wb_exl[4]), xytext=(1.55, 2.30),
                arrowprops=dict(arrowstyle="->", color="#5b21b6", lw=1.1),
                fontsize=7.4, color="#5b21b6", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.86))
    ax.annotate("即使 B=64 跑满 120 Mpps:\nWB 仍留 0.855 L2失效 / 0.877 EXLMN\nNC 仅 0.0001 (低 8500×) / 0.009 (低 97×)",
                xy=(6, nc_exl[6]), xytext=(1.25, 0.45),
                arrowprops=dict(arrowstyle="->", color="#047857", lw=1.1),
                fontsize=7.3, color="#047857", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("纯 PCIe 监听 / L2 失效计数 (次/包)")
    ax.set_ylim(-0.12, 3.15)
    ax.set_title("(b) 监听根因：B=64 同为 120 Mpps，NC 省 8500× L2 失效")
    ax.legend(loc="upper right", fontsize=6.8, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (c): Host CHA_WCILF_OCC & Verified PCIe Credit Coalescing (64.0 pkts/write)
    ax = axes[2]
    ax2 = ax.twinx()
    c1 = ax.plot(xs, wb_cha, "s-", color="#d62728", lw=2.3, ms=6.0, label="WB Host CHA_WCILF_OCC (左)")
    c2 = ax.plot(xs, nc_cha, "o-", color="#1f77b4", lw=2.3, ms=6.0, label="NC Host CHA_WCILF_OCC (左)")
    c3 = ax2.plot(xs, wb_cred, "^--", color="#0f766e", lw=1.8, ms=5.2, label="实测每回传 1 次 PCIe credit 覆盖包数 (右)")
    ax.annotate("WB B=16 吞吐仅 21.3 Mpps\nHost CHA 却积压至 31.5 条!\n(NC 96.7 Mpps 仅占 10.0 条)",
                xy=(4, wb_cha[4]), xytext=(0.45, 34.5),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=7.3, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax2.annotate("严格 64 包聚合验证:\n全线 64.0–66.5 包/次 PCIe 写\n(不再每次小读都回传!)",
                 xy=(2, wb_cred[2]), xytext=(1.55, 42),
                 arrowprops=dict(arrowstyle="->", color="#0f766e", lw=1.1),
                 fontsize=7.3, color="#0f766e", fontweight="bold",
                 bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels(xlabels)
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("Host CHA_WCILF 平均占用 (条)", color="#b91c1c")
    ax2.set_ylabel("PCIe Credit 聚合比 (包 / 次写)", color="#0f766e")
    ax.set_ylim(0, 44)
    ax2.set_ylim(0, 92)
    ax.set_title("(c) Host CHA 占用与 64 包 Credit 聚合验证")
    lines_c = c1 + c2 + c3
    ax.legend(lines_c, [ln.get_label() for ln in lines_c], loc="lower left", fontsize=6.6, frameon=True)
    ax.grid(True, alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.91])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
