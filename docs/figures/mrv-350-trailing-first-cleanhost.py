#!/usr/bin/env python3
"""MRV-350: Clean-host (fixed 64-pkt chunk, cached avail credits, 4096-pkt timer cadence)
W=2048, credit_step=64, --tx-mode none, --tx-no-sfence sweep across B=1..64.
Puts 4C and 1C on shared axes: 4C NC u1 is ruler-flat 119.6 Mpps (3.92x of 1C 30.5, CHA=12.3),
4C NC adapt-u4 hits 129.3 Mpps at B=1 (zero batching) & 132.8 at B=64,
while 4C WB u1 collapses to 62.7 Mpps (1.11x of 1C 56.3) with CHA=467 (38x) through B=4
and still burns CHA=250-402 through B=8..32.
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
LOG = ROOT / "logs/mrv-350-2026-12-04/trailing_first_cleanhost_w2048.jsonl"
OUT_PNG = ROOT / "docs/figures/mrv-350-trailing-first-cleanhost.png"
OUT_SVG = ROOT / "docs/figures/mrv-350-trailing-first-cleanhost.svg"

BATCHES = [1, 2, 4, 8, 16, 32, 64]
B1C = [1, 16, 64]
X1C = [0, 4, 6]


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

    wb_4c = [med(by_exp, f"ch_c4_wb_u1_w2048_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    nc_4c = [med(by_exp, f"ch_c4_nc_u1_w2048_b{b}", lambda r: r["mpps"]) for b in BATCHES]
    a4_4c = [med(by_exp, f"ch_c4_nc_adaptu4_w2048_b{b}", lambda r: r["mpps"]) for b in BATCHES]

    wb_4c_cha = [med(by_exp, f"ch_c4_wb_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in BATCHES]
    nc_4c_cha = [med(by_exp, f"ch_c4_nc_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in BATCHES]
    a4_4c_cha = [med(by_exp, f"ch_c4_nc_adaptu4_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in BATCHES]

    wb_1c = [med(by_exp, f"ch_c1_wb_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    nc_1c = [med(by_exp, f"ch_c1_nc_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    a4_1c = [med(by_exp, f"ch_c1_nc_adaptu4_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    wb_1c_cha = [med(by_exp, f"ch_c1_wb_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B1C]
    nc_1c_cha = [med(by_exp, f"ch_c1_nc_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B1C]

    print("=== Clean-Host W=2048, credit_step=64, NO-ETH, NO-SFENCE Median Table (n=3, lost=0) ===")
    for i, b in enumerate(BATCHES):
        hcyc_nc = med(by_exp, f"ch_c4_nc_u1_w2048_b{b}", lambda r: r["host_cyc_per_pkt"])
        hcyc_wb = med(by_exp, f"ch_c4_wb_u1_w2048_b{b}", lambda r: r["host_cyc_per_pkt"])
        inv_wb = med(by_exp, f"ch_c4_wb_u1_w2048_b{b}", lambda r: r["l2d_inval_per_pkt"])
        inv_nc = med(by_exp, f"ch_c4_nc_u1_w2048_b{b}", lambda r: r["l2d_inval_per_pkt"])
        print(
            f"4C B={b:<2d} | WB u1={wb_4c[i]:6.2f} (CHA={wb_4c_cha[i]:5.1f}, hCyc={hcyc_wb:4.1f}, L2inv={inv_wb:.3f}) | "
            f"NC u1={nc_4c[i]:6.2f} (CHA={nc_4c_cha[i]:4.1f}, hCyc={hcyc_nc:4.1f}, L2inv={inv_nc:.4f}) | "
            f"NC a4={a4_4c[i]:6.2f} (CHA={a4_4c_cha[i]:5.1f})"
        )
    print(f"1C ref  | WB u1={statistics.median(wb_1c):.2f} | NC a4={statistics.median(a4_1c):.2f} | NC u1={statistics.median(nc_1c):.2f}")

    fig, axes = plt.subplots(1, 2, figsize=(14.6, 5.5), dpi=180)
    fig.suptitle(
        "MRV-350：消除 Host 外循环偏差后的 1C vs 4C 同图对比 (W=2048, credit_step=64, 去 NIX0, 去 SFENCE)\n"
        "4C NC u1 全线拉直 119.6 Mpps (3.92× 线性扩展, CHA=12.3)；4C WB B=1..4 仅 62.7 Mpps (1.11×) 且爆占 467 条 CHA",
        fontsize=10.9, fontweight="bold", y=0.99,
    )
    # Panel (a): 4C + 1C Throughput on shared axes
    ax = axes[0]
    ax.plot(xs, nc_4c, "o-", color="#1d4ed8", lw=2.8, ms=6.8, label="4C MT_NORMAL_NC (u1) — 全线拉直 119.6")
    ax.plot(xs, a4_4c, "^-.", color="#0284c7", lw=2.2, ms=6.2, label="4C MT_NORMAL_NC (adapt-u4) — B=1 即 129.3")
    ax.plot(xs, wb_4c, "s-", color="#dc2626", lw=2.8, ms=6.6, label="4C Normal-WB (u1)")
    ax.plot(X1C, wb_1c, "s--", color="#f87171", lw=2.0, ms=5.2, label="1C Normal-WB (u1, 56.7)")
    ax.plot(X1C, a4_1c, "^:", color="#38bdf8", lw=2.0, ms=5.2, label="1C MT_NORMAL_NC (adapt-u4, 42.5)")
    ax.plot(X1C, nc_1c, "o:", color="#93c5fd", lw=2.0, ms=5.0, label="1C MT_NORMAL_NC (u1, 30.5)")

    for i, b in enumerate(BATCHES):
        if b in (1, 4, 8, 16, 32):
            off = -9.5 if b in (1, 4) else -9.0
            ax.text(i, wb_4c[i] + off, f"{wb_4c[i]:.1f}", ha="center", va="bottom",
                    fontsize=7.7, color="#991b1b", fontweight="bold")
    ax.text(0, a4_4c[0] + 3.5, f"{a4_4c[0]:.1f}", ha="center", va="bottom", fontsize=7.8, color="#0369a1", fontweight="bold")
    ax.text(6, a4_4c[6] + 4.5, "132.8", ha="center", va="bottom", fontsize=7.9, color="#1f2937", fontweight="bold")

    ax.annotate("4C NC u1 彻底拉平 119.6 Mpps!\n(30.5→119.6 = 3.92× 线性扩展,\nHost hCyc=32.6 全线恒定, 零偏差)",
                xy=(2, nc_4c[2]), xytext=(0.40, 140),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.2),
                fontsize=7.4, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.annotate("4C WB B=1..4 仅 62.7 Mpps\n(相对 1C 56.7 仅 1.11× 扩展!)\n需 B=64 才追平 NC a4 (132.8)",
                xy=(1, wb_4c[1]), xytext=(0.55, 76),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.2),
                fontsize=7.4, color="#b91c1c", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.annotate("1C 基准线 (Host 恒快于单卡核)\nWB 56.7 > NC a4 42.5 > NC u1 30.5",
                xy=(4, a4_1c[1]), xytext=(1.9, 10),
                arrowprops=dict(arrowstyle="->", color="#0284c7", lw=1.1),
                fontsize=7.3, color="#0284c7", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels([str(b) for b in BATCHES])
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核; W=2048, B=1 为 FIFO)")
    ax.set_ylabel("纯 PCIe BAR4 吞吐量 (Mpps)")
    ax.set_ylim(0, 198)
    ax.set_title("(a) 1C 与 4C 吞吐同图：NC 3.92× 线性扩展 vs WB 1.11× 卡死")
    ax.legend(loc="upper right", fontsize=6.7, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): 4C + 1C Host CHA_WCILF_OCC on shared axes
    ax = axes[1]
    ax.plot(xs, wb_4c_cha, "s-", color="#dc2626", lw=2.8, ms=6.8, label="4C Normal-WB (u1) Host CHA")
    ax.plot(xs, a4_4c_cha, "^-.", color="#0284c7", lw=2.1, ms=5.8, label="4C MT_NORMAL_NC (adapt-u4) Host CHA")
    ax.plot(xs, nc_4c_cha, "o-", color="#1d4ed8", lw=2.6, ms=6.4, label="4C MT_NORMAL_NC (u1) — 恒定 12.3 条!")
    ax.plot(X1C, wb_1c_cha, "s--", color="#f87171", lw=1.8, ms=4.8, label="1C Normal-WB Host CHA (5.8)")
    ax.plot(X1C, nc_1c_cha, "o:", color="#93c5fd", lw=1.8, ms=4.8, label="1C MT_NORMAL_NC Host CHA (3.1)")
    ax.axhline(526, color="#7c3aed", ls="--", lw=1.6, label="MRV-323 Neighbor L3 5.7× 拐点 (526 条)")

    for i in (0, 2, 3, 4, 5, 6):
        ax.text(i, wb_4c_cha[i] + 13, f"{wb_4c_cha[i]:.0f}", ha="center", va="bottom",
                fontsize=7.9, color="#991b1b", fontweight="bold")
    ax.text(0, nc_4c_cha[0] + 14, "12", ha="center", va="bottom", fontsize=7.9, color="#1e3a8a", fontweight="bold")
    ax.text(4, nc_4c_cha[4] + 14, "12", ha="center", va="bottom", fontsize=7.9, color="#1e3a8a", fontweight="bold")

    ax.annotate("4C WB 在 B=1..32 持续爆占\n250–467 条 Host CHA TOR!\n(比 4C NC u1 12.3 条高 20–38×)\n直到 B=64 才回落至 24 条",
                xy=(3, wb_4c_cha[3]), xytext=(3.15, 365),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.2),
                fontsize=7.5, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.90))
    ax.annotate("4C NC u1 全线 B=1..64:\nCHA 稳如直线 12.3 条\nL2_INVAL = 0.0001 (低 >4000×)",
                xy=(4, nc_4c_cha[4]), xytext=(2.85, 85),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.4, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(xs)
    ax.set_xticklabels([str(b) for b in BATCHES])
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核; W=2048)")
    ax.set_ylabel("Socket-1 Host CHA_WCILF 平均占用 (条)")
    ax.set_ylim(-12, 625)
    ax.set_title("(b) 1C 与 4C Host CHA 占用同图：4C WB 爆占 467 vs NC 恒定 12")
    ax.legend(loc="upper right", fontsize=6.7, frameon=True)
    ax.grid(True, alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.90])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
