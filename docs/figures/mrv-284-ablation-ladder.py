#!/usr/bin/env python3
"""MRV-284 Figure 1: H=1 Single-Host-Core Ablation Ladder (H0->H1->H2->H3/H3s)
& Sapphire Rapids Hardware PMU Store-Forwarding / Cycle Attribution.
Reads strictly from logs/mrv284-2026-11-30/summary.json (n=3 medians + min..max).
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot  # noqa: F401 - applies shared MRV CJK font & style

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
SUMMARY = json.loads((REPO / "logs/mrv284-2026-11-30/summary.json").read_text())
CFGS = SUMMARY["configs"]

def find(topo, opt, wl, hc=1, dip=False, pe=True, cc=True):
    for c in CFGS:
        if (c["topo"] == topo and c["opt_level"] == opt and c["workload"] == wl
                and c["host_cores"] == hc and c["dst_ip_only"] == dip
                and c["pipe_emit"] == pe and c["cqe_compress"] == cc):
            return c
    raise KeyError((topo, opt, wl, hc, dip, pe, cc))

def main():
    steps_c = [
        ("H0\n基线",         find("split_8_4", "h0",  "cached")),
        ("H1\n原地零拷贝",   find("split_8_4", "h1",  "cached")),
        ("H2\n单态+无分支",  find("split_8_4", "h2",  "cached")),
        ("H3\n2×(无流水)",   find("split_8_4", "h3",  "cached", pe=False)),
        ("H3\n2×+流水发射",  find("split_8_4", "h3",  "cached", pe=True)),
        ("H3s\nSIMD哈希",    find("split_8_4", "h3s", "cached", pe=True)),
    ]
    steps_s = [
        ("H0\n基线",         find("split_8_4", "h0",  "synflood")),
        ("H1\n原地零拷贝",   find("split_8_4", "h1",  "synflood")),
        ("H2\n单态+无分支",  find("split_8_4", "h2",  "synflood")),
        ("H3\n2×+流水发射",  find("split_8_4", "h3",  "synflood", pe=True)),
        ("H3s\nSIMD哈希",    find("split_8_4", "h3s", "synflood", pe=True)),
    ]
    h2_c = find("split_8_4", "h2", "cached", hc=2)
    h2_s = find("split_8_4", "h2", "synflood", hc=2)

    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(13.8, 5.5), gridspec_kw={"width_ratios": [1.22, 1.0]})

    # --- Panel A: Throughput Ablation Ladder (Cached & SYN Flood) ---
    labels_a = ["H0\n基线", "H1\n原地零拷贝", "H2\n单态+无分支", "H3\n2×+流水", "H3s\nSIMD哈希"]
    c_sel = [steps_c[0][1], steps_c[1][1], steps_c[2][1], steps_c[4][1], steps_c[5][1]]
    s_sel = [x[1] for x in steps_s]
    x = np.arange(len(labels_a))
    w = 0.36

    c_med = [d["mrps_med"] for d in c_sel]
    c_err = [[d["mrps_med"] - d["mrps_min"] for d in c_sel], [d["mrps_max"] - d["mrps_med"] for d in c_sel]]
    s_med = [d["mrps_med"] for d in s_sel]
    s_err = [[d["mrps_med"] - d["mrps_min"] for d in s_sel], [d["mrps_max"] - d["mrps_med"] for d in s_sel]]

    b1 = ax1.bar(x - w/2, c_med, w, yerr=c_err, capsize=3, color="#0f766e", edgecolor="#0f172a", linewidth=0.7,
                 label="Cached (16 流, 100% 命中, 完整改写)")
    b2 = ax1.bar(x + w/2, s_med, w, yerr=s_err, capsize=3, color="#d97706", edgecolor="#0f172a", linewidth=0.7,
                 label="SYN Flood (2²⁰ 流, 99.9% 穿透, 完整改写)")

    ax1.axhline(85.0, color="#dc2626", linestyle="--", linewidth=1.4, label="单核冲刺目标 (85.0 Mpps)")
    ax1.axhline(h2_c["mrps_med"], color="#334155", linestyle=":", linewidth=1.4,
                label=f"双核 H=2 整机线顶 ({h2_c['mrps_med']:.1f} / {h2_s['mrps_med']:.1f} Mpps)")

    for rect, val in zip(b1, c_med):
        ax1.text(rect.get_x() + rect.get_width()/2, val + 1.2, f"{val:.1f}", ha="center", va="bottom",
                 fontsize=8.6, fontweight="bold", color="#0f766e")
    for rect, val in zip(b2, s_med):
        ax1.text(rect.get_x() + rect.get_width()/2, val + 1.2, f"{val:.1f}", ha="center", va="bottom",
                 fontsize=8.6, fontweight="bold", color="#b45309")

    ax1.set_xticks(x)
    ax1.set_xticklabels(labels_a, fontsize=9)
    ax1.set_ylabel("端到端实测吞吐 (Mpps, 纯 64 B 原生以太网)", fontsize=10)
    ax1.set_ylim(0, 112)
    ax1.set_title("(a) 单主机核 H=1 消融阶梯（split_8_4, CC=1, W=3072, n=3）", fontsize=10.5, fontweight="bold", pad=8)
    ax1.legend(loc="lower right", fontsize=8.3, framealpha=0.95)

    # --- Panel B: Hardware PMU Store-Forwarding Stalls & Host Cycles/pkt ---
    pmu_labels = ["H0\n基线", "H1\n原地", "H2\n单态化", "H3\n(无流水)", "H3\n(流水)"]
    pmu_c = [steps_c[0][1], steps_c[1][1], steps_c[2][1], steps_c[3][1], steps_c[4][1]]
    pmu_s_map = {"h0": steps_s[0][1], "h1": steps_s[1][1], "h2": steps_s[2][1], "h3": steps_s[3][1]}
    xp = np.arange(len(pmu_labels))

    sf_c = [d["hSF_med"] for d in pmu_c]
    cy_c = [d["hC_med"] for d in pmu_c]
    sf_s_x = [0, 1, 2, 4]
    sf_s = [pmu_s_map["h0"]["hSF_med"], pmu_s_map["h1"]["hSF_med"], pmu_s_map["h2"]["hSF_med"], pmu_s_map["h3"]["hSF_med"]]
    cy_s = [pmu_s_map["h0"]["hC_med"], pmu_s_map["h1"]["hC_med"], pmu_s_map["h2"]["hC_med"], pmu_s_map["h3"]["hC_med"]]

    ax2.bar(xp, sf_c, 0.44, color="#99f6e4", edgecolor="#0f766e", linewidth=1.0,
            label="LD_BLOCKS.STORE_FORWARD / 包 (Cached)")
    ax2.scatter(sf_s_x, sf_s, color="#b45309", marker="D", s=46, zorder=5,
                label="LD_BLOCKS.STORE_FORWARD / 包 (SYN Flood)")
    for xi, v in zip(xp, sf_c):
        dy = 0.11 if xi == 0 else 0.08
        ax2.text(xi, v + dy, f"{v:.2f}", ha="center", va="bottom", fontsize=8.4, color="#0f766e", fontweight="bold")
    ax2.annotate(f"SYN: {sf_s[-1]:.2f}", xy=(4, sf_s[-1]), xytext=(3.18, 0.22),
                 fontsize=8.2, fontweight="bold", color="#b45309",
                 arrowprops=dict(arrowstyle="->", color="#b45309", lw=1.0))

    ax2.set_xticks(xp)
    ax2.set_xticklabels(pmu_labels, fontsize=8.8)
    ax2.set_ylabel("Store-Forwarding 停顿次数 (次/包, 柱/菱形)", fontsize=9.5, color="#0f766e")
    ax2.set_ylim(0, 2.55)

    ax2r = ax2.twinx()
    ax2r.spines["top"].set_visible(False)
    ax2r.plot(xp, cy_c, color="#0f172a", marker="o", linewidth=2.0, markersize=5.5, label="主机周期/包 (Cached)")
    ax2r.plot(sf_s_x, cy_s, color="#dc2626", marker="s", linestyle="--", linewidth=1.8, markersize=5.2,
              label="主机周期/包 (SYN Flood)")
    for xi, v in zip(xp, cy_c):
        if xi == 4:
            ax2r.text(xi, v + 1.3, f"{v:.1f}c", ha="center", va="bottom", fontsize=8.1, color="#0f172a", fontweight="bold")
        else:
            ax2r.text(xi, v - 1.5, f"{v:.1f}c", ha="center", va="top", fontsize=8.1, color="#0f172a", fontweight="bold")
    ax2r.text(0.18, cy_s[0], f"{cy_s[0]:.1f}c", ha="left", va="center", fontsize=8.1, color="#dc2626", fontweight="bold")
    ax2r.text(2.0, cy_s[2] + 1.4, f"{cy_s[2]:.1f}c", ha="center", va="bottom", fontsize=8.1, color="#dc2626", fontweight="bold")
    ax2r.set_ylabel("主机核周期 (cyc/包 @ 3.90 GHz, 折线)", fontsize=9.5, color="#0f172a")
    ax2r.set_ylim(30, 70)
    ax2.set_title("(b) Sapphire Rapids 硬件 PMU 归因（SF 停顿 vs 主机周期）", fontsize=10.5, fontweight="bold", pad=8)

    h1, l1 = ax2.get_legend_handles_labels()
    h2, l2 = ax2r.get_legend_handles_labels()
    ax2.legend(h1 + h2, l1 + l2, loc="upper right", fontsize=7.6, framealpha=0.95)

    fig.suptitle("MRV-284 单主机核有状态 Maglev 冲刺 96.4 Mpps：零拷贝原地改写、无分支单态化与硬件 PMU 实证",
                 fontsize=12.0, fontweight="bold", y=0.98)
    fig.tight_layout(rect=[0, 0, 1, 0.935])
    png = HERE / "mrv-284-ablation-ladder.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-284-ablation-ladder.svg")
    plt.close(fig)
    print("Saved", png)

if __name__ == "__main__":
    main()
