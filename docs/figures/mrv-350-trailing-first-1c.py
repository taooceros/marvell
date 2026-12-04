#!/usr/bin/env python3
"""MRV-350: Combined 1C + 4C on the SAME axes (W=2048, credit_step=64, --tx-mode none, --tx-no-sfence).
Putting 1C and 4C together immediately exposes Normal-WB's negative core scaling
(4C WB B=1: 53.4 Mpps < 1C WB B=1: 56.4 Mpps, with CHA exploding 82x to 474!)
vs MT_NORMAL_NC's clean 3.27x scaling (30.5 -> 99.7 Mpps at B=1, up to 119.3 Mpps at B=64).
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
X4C = [0, 2, 4, 6]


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

    # 1C W=2048
    wb_1c = [med(by_exp, f"c1_oneway_wb_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    nc_1c = [med(by_exp, f"c1_oneway_nc_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    a4_1c = [med(by_exp, f"c1_oneway_nc_adaptu4_w2048_b{b}", lambda r: r["mpps"]) for b in B1C]
    wb_1c_cha = [med(by_exp, f"c1_oneway_wb_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B1C]
    nc_1c_cha = [med(by_exp, f"c1_oneway_nc_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B1C]

    # 4C W=2048
    wb_4c = [med(by_exp, f"c4_oneway_wb_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B4C]
    nc_4c = [med(by_exp, f"c4_oneway_nc_u1_w2048_b{b}", lambda r: r["mpps"]) for b in B4C]
    wb_4c_cha = [med(by_exp, f"c4_oneway_wb_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B4C]
    nc_4c_cha = [med(by_exp, f"c4_oneway_nc_u1_w2048_b{b}", lambda r: r["cha_wcilf_occ_avg"]) for b in B4C]

    fig, axes = plt.subplots(1, 2, figsize=(14.4, 5.4), dpi=180)
    fig.suptitle(
        "MRV-350：1 卡核 vs 4 卡核同图对比 (W=2048, credit_step=64, 去 NIX0, 去 SFENCE)\n"
        "Normal-WB 从 1C→4C 竟出现负扩展 (56.4→53.4 Mpps) 且爆占 475 条 Host CHA；MT_NORMAL_NC 线性扩展 3.3× 至 119 Mpps",
        fontsize=11.0, fontweight="bold", y=0.99,
    )

    # Panel (a): 1C + 4C Throughput overlaid on the SAME axes
    ax = axes[0]
    ax.plot(X4C, nc_4c, "o-", color="#1d4ed8", lw=2.8, ms=7.2, label="4C MT_NORMAL_NC (u1)")
    ax.plot(X4C, wb_4c, "s-", color="#dc2626", lw=2.8, ms=7.0, label="4C Normal-WB (u1)")
    ax.plot(x1, wb_1c, "s--", color="#f87171", lw=2.1, ms=5.5, label="1C Normal-WB (u1, 硬件预取 ON)")
    ax.plot(x1, a4_1c, "^-.", color="#0284c7", lw=2.1, ms=5.8, label="1C MT_NORMAL_NC (adapt-u4, MLP=4)")
    ax.plot(x1, nc_1c, "o:", color="#60a5fa", lw=2.1, ms=5.4, label="1C MT_NORMAL_NC (u1, 无预取)")

    # Direct numeric labels on key 4C points
    for xi, y in zip(X4C, nc_4c):
        off = 4.0 if xi != 6 else -9.0
        ax.text(xi, y + off, f"{y:.1f}", ha="center", va="bottom", fontsize=8.0, color="#1e3a8a", fontweight="bold")
    for xi, y in zip(X4C, wb_4c):
        off = -9.5 if xi in (0, 2) else (4.2 if xi == 6 else 3.5)
        ax.text(xi, y + off, f"{y:.1f}", ha="center", va="bottom", fontsize=8.0, color="#991b1b", fontweight="bold")

    ax.annotate("NC 1C→4C 正扩展 3.27×!\n30.5 → 99.7 Mpps (B=1)",
                xy=(0, nc_4c[0]), xytext=(0.45, 110),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.2),
                fontsize=7.6, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))
    ax.annotate("WB 1C→4C 负扩展!\nB=1: 4C 53.4 < 1C 56.4\nB=4: 4C 52.4 < 1C 54.8\n(4核反而比1核慢!)",
                xy=(0, wb_4c[0]), xytext=(0.65, 65),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.2),
                fontsize=7.6, color="#b91c1c", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))
    ax.annotate("1C NC adapt-u4: 42.5 (+39%)\n1C NC u1: 30.5 (全程零 L2 失效)",
                xy=(3, a4_1c[3]), xytext=(1.55, 9.5),
                arrowprops=dict(arrowstyle="->", color="#0284c7", lw=1.1),
                fontsize=7.5, color="#0284c7", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(x1)
    ax.set_xticklabels([str(b) for b in B1C])
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核; W=2048)")
    ax.set_ylabel("纯 PCIe BAR4 吞吐量 (Mpps)")
    ax.set_ylim(0, 162)
    ax.set_title("(a) 1C 与 4C 吞吐同图对比：WB 负扩展 vs NC 3.3× 扩展")
    ax.legend(loc="upper center", ncol=2, fontsize=7.0, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel (b): 1C + 4C Host CHA_WCILF_OCC overlaid on the SAME axes
    ax = axes[1]
    ax.plot(X4C, wb_4c_cha, "s-", color="#dc2626", lw=2.8, ms=7.2, label="4C Normal-WB Host CHA 占用")
    ax.plot(X4C, nc_4c_cha, "o-", color="#1d4ed8", lw=2.5, ms=6.8, label="4C MT_NORMAL_NC Host CHA 占用")
    ax.plot(x1, wb_1c_cha, "s--", color="#f87171", lw=2.0, ms=5.0, label="1C Normal-WB Host CHA 占用 (5.5–7.5)")
    ax.plot(x1, nc_1c_cha, "o:", color="#60a5fa", lw=2.0, ms=5.0, label="1C MT_NORMAL_NC Host CHA 占用 (3.1)")
    ax.axhline(526, color="#7c3aed", ls="--", lw=1.6, label="MRV-323 Neighbor L3 5.7× 拐点 (526 条)")

    for xi, y in zip(X4C, wb_4c_cha):
        ax.text(xi, y + 14, f"{y:.0f}", ha="center", va="bottom", fontsize=8.2, color="#991b1b", fontweight="bold")
    for xi, y in zip(X4C, nc_4c_cha):
        off = 14 if xi != 6 else 26
        ax.text(xi, y + off, f"{y:.0f}", ha="center", va="bottom", fontsize=8.0, color="#1e3a8a", fontweight="bold")

    ax.annotate("4C WB 大 Ring 隐蔽代价:\n单发送核爆占 474–475 条 CHA!\n(1C WB 仅 5.8 条 → 激增 82×!)\n对比 4C NC B=16 仅占 10.5 条 (低 30×)",
                xy=(2, wb_4c_cha[1]), xytext=(2.45, 360),
                arrowprops=dict(arrowstyle="->", color="#991b1b", lw=1.2),
                fontsize=7.7, color="#991b1b", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.22", fc="white", ec="none", alpha=0.90))
    ax.annotate("1C WB (5.5–7.5) & 1C NC (3.1)\n与 4C NC (10.5–67) 全部压在低位",
                xy=(3, wb_1c_cha[3]), xytext=(1.65, 145),
                arrowprops=dict(arrowstyle="->", color="#1d4ed8", lw=1.1),
                fontsize=7.6, color="#1d4ed8", fontweight="bold",
                bbox=dict(boxstyle="round,pad=0.2", fc="white", ec="none", alpha=0.88))

    ax.set_xticks(x1)
    ax.set_xticklabels([str(b) for b in B1C])
    ax.set_xlabel("Host TX 尾槽先写批次大小 B (槽/核; W=2048)")
    ax.set_ylabel("Socket-1 Host CHA_WCILF 平均占用 (条)")
    ax.set_ylim(-10, 610)
    ax.set_title("(b) 1C 与 4C Host CHA 占用同图对比：4C WB 飙升 82×")
    ax.legend(loc="upper right", fontsize=7.1, frameon=True)
    ax.grid(True, alpha=0.3)

    plt.tight_layout(rect=[0, 0, 1, 0.90])
    fig.savefig(OUT_PNG, dpi=180)
    fig.savefig(OUT_SVG)
    print(f"Saved {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
