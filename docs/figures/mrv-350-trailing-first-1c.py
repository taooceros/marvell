#!/usr/bin/env python3
"""MRV-350: Large-window (W=2048, credit_step=64, --tx-mode none, --tx-no-sfence)
1-core (1C) pure single-core ceiling (B=1..64) + 4-core (4C) large-ring control (B=1,4,16,64).
Shows both the 1C HW-prefetch vs SW-pipelining hierarchy and the 4C W=2048 CHA TOR explosion (475 entries!).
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
LOG = ROOT / "logs/mrv-350-2026-12-04/trailing_first_1c_nosfence_cred64.jsonl"
OUT_PNG = ROOT / "docs/figures/mrv-350-trailing-first-1c.png"
OUT_SVG = ROOT / "docs/figures/mrv-350-trailing-first-1c.svg"

B1C = [1, 2, 4, 8, 16, 32, 64]
B4C = [1, 4, 16, 64]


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
    x1 = np.arange(len(B1C))
    x4 = np.arange(len(B4C))

    # 1C W=2048
    wb_1c = [med(by_exp, f"c1_oneway_wb_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    nc_1c = [med(by_exp, f"c1_oneway_nc_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    a4_1c = [med(by_exp, f"c1_oneway_nc_adaptu4_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    wb_1c_inv = [med(by_exp, f"c1_oneway_wb_u1_w2048_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in B1C]
    nc_1c_inv = [med(by_exp, f"c1_oneway_nc_u1_w2048_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in B1C]

    # 4C W=2048
    wb_4c = [med(by_exp, f"c4_oneway_wb_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B4C]
    nc_4c = [med(by_exp, f"c4_oneway_nc_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B4C]
    wb_4c_cha = [med(by_exp, f"c4_oneway_wb_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B4C]
    nc_4c_cha = [med(by_exp, f"c4_oneway_nc_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B4C]
    wb_4c_inv = [med(by_exp, f"c4_oneway_wb_u1_w2048_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in B4C]
    nc_4c_inv = [med(by_exp, f"c4_oneway_nc_u1_w2048_b{b}", lambda r: r["l2d_inval_per_pkt"]) for b in B4C]

    print("=== 1C W=2048 (NO-ETH, NO-SFENCE, credit_step=64, n=3, lost=0) ===")
    for i, b in enumerate(B1C):
        print(f"1C B={b:<2d} | WB u1={wb_1c[i]:5.2f} (L2inv={wb_1c_inv[i]:.3f}) | NC adapt-u4={a4_1c[i]:5.2f} | NC u1={nc_1c[i]:5.2f} (L2inv={nc_1c_inv[i]:.4f})")
    print("=== 4C W=2048 Large-Ring Control (512 slots/core, n=3, lost=0) ===")
    for i, b in enumerate(B4C):
        print(f"4C B={b:<2d} | WB u1={wb_4c[i]:6.2f} (CHA={wb_4c_cha[i]:6.1f}, L2inv={wb_4c_inv[i]:.3f}) | NC u1={nc_4c[i]:6.2f} (CHA={nc_4c_cha[i]:5.1f}, L2inv={nc_4c_inv[i]:.4f})")

    fig, axes = plt.subplots(1, 3, figsize=(16.2, 5.1), dpi=180)
    fig.suptitle(
        "MRV-350：大窗口 W=2048 + 严格 64 包 Credit 聚合 — 1 核纯卡侧天花板 vs 4 核大 Ring CHA TOR 爆仓\n"
        "(纯 PCIe BAR4 --tx-mode none, --tx-no-sfence, 64 B, credit_step=64, n=3 中位数, lost=bad=torn=0)",
        fontsize=11.3, fontweight="bold", y=0.99,
    )

    # Panel (a): 1C W=2048 Throughput across B=1..64
    ax = axes[0]
    ax.plot(x1, wb_1c, "s-", color="#d62728", lw=2.4, ms=6.2, label="1C Normal-WB (u1, 硬件预取 ON)")
    ax.plot(x1, a4_1c, "^-", color="#0284c7", lw=2.4, ms=6.2, label="1C MT_NORMAL_NC (adapt-u4, 手动 MLP=4)")
    ax.plot(x1, nc_1c, "o--", color="#1f77b4", lw=2.3, ms=5.8, label="1C MT_NORMAL_NC (u1, 无硬件预取)")

    ax.annotate("1C 下 Host(120M) 永远快于单卡核\nring 常满 (empty≈0.1), 无监听悬崖!\nWB 凭硬件预取跑 55–72 Mpps\n(仍伴随 0.89–0.99 L2失效/包)",
                xy=(2, wb_1c[2]), xytext=(0.15, 76),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=7.2, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))
    ax.annotate("NC adapt-u4 恒定 42.5 Mpps\n(+39% vs NC u1 30.5, 零 L2 失效)",
                xy=(4, a4_1c[4]), xytext=(1.55, 13.5),
                arrowprops=dict(arrowstyle="->", color="#0284c7", lw=1.1),
                fontsize=7.3, color="#0284c7", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(x1)
    ax.set_xticklabels([str(b) for b in B1C])
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核)")
    ax.set_ylabel("单卡核纯 PCIe BAR4 吞吐量 (Mpps)")
    ax.set_ylim(0, 112)
    ax.set_title("(a) 1 卡核 (W=2048)：单核满队列天花板与 B 无关")
    ax.legend(loc="upper right", fontsize=6.8, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): 4C W=2048 Throughput (Large Ring Control, 512 slots/core!)
    ax = axes[1]
    w = 0.34
    b1 = ax.bar(x4 - w / 2, wb_4c, width=w, color="#dc2626", alpha=0.88, label="4C Normal-WB (u1)")
    b2 = ax.bar(x4 + w / 2, nc_4c, width=w, color="#2563eb", alpha=0.88, label="4C MT_NORMAL_NC (u1)")
    for bars in (b1, b2):
        for bar in bars:
            h = bar.get_height()
            ax.text(bar.get_x() + bar.get_width() / 2, h + 1.8, f"{h:.1f}",
                    ha="center", va="bottom", fontsize=8.0, fontweight="bold")

    ax.annotate("即使把 ring 放大到 W=2048:\n4 核(>200M) 仍追上 1 Host 核!\nB=1/4: NC 99.7 vs WB 53.4 (1.87×)",
                xy=(0, nc_4c[0]), xytext=(0.05, 121),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.3, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(x4)
    ax.set_xticklabels([f"B={b}" for b in B4C])
    ax.set_xlabel("4 卡核大窗口 (W=2048 = 512槽/核) 批次大小 B")
    ax.set_ylabel("4 卡核纯 PCIe BAR4 吞吐量 (Mpps)")
    ax.set_ylim(0, 148)
    ax.set_title("(b) 4 卡核大 Ring (W=2048)：B=1..16 WB 仍慢 1.3–1.9×")
    ax.legend(loc="upper right", fontsize=7.0, frameon=True)
    ax.grid(True, axis="y", alpha=0.3)

    # Panel (c): 4C W=2048 Hidden Cost — Host CHA_WCILF_OCC Explosion (475 entries from 1 core!)
    ax = axes[2]
    b1 = ax.bar(x4 - w / 2, wb_4c_cha, width=w, color="#b91c1c", alpha=0.88, label="4C Normal-WB Host CHA 占用")
    b2 = ax.bar(x4 + w / 2, nc_4c_cha, width=w, color="#0284c7", alpha=0.88, label="4C MT_NORMAL_NC Host CHA 占用")
    for bars in (b1, b2):
        for bar in bars:
            h = bar.get_height()
            ax.text(bar.get_x() + bar.get_width() / 2, h + 9, f"{h:.0f}",
                    ha="center", va="bottom", fontsize=8.0, fontweight="bold")
    ax.axhline(526, color="#7c3aed", ls="--", lw=1.6, label="MRV-323 4核 Neighbor L3 5.7× 拐点 (526)")

    ax.annotate("大 Ring 的隐蔽代价!\n仅 1 颗发送核就把 Host CHA 撑爆至 475 条\n(占整颗 Socket ~1024 TOR 近一半!)\n对比 NC B=16 跑 101.5M 仅占 10.5 条 (30×!)",
                xy=(0.83, wb_4c_cha[1]), xytext=(1.15, 365),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.1),
                fontsize=7.1, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.90))

    ax.set_xticks(x4)
    ax.set_xticklabels([f"B={b}" for b in B4C])
    ax.set_xlabel("4 卡核大窗口 (W=2048) 批次大小 B")
    ax.set_ylabel("Socket-1 Host CHA_WCILF 平均占用 (条)")
    ax.set_ylim(0, 610)
    ax.set_title("(c) 大 Ring 隐蔽代价：单发送核 WB 爆占 475 条 CHA!")
    ax.legend(loc="upper right", fontsize=6.8, frameon=True)
    ax.grid(True, axis="y", alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.91])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
