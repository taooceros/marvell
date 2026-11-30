#!/usr/bin/env python3
"""MRV-285 Figure 1: Pure Host RX-Only CPU Occupancy Ceiling (Axis 1)
& Real 100GbE E2E Stateful Maglev Compute-Headroom De-Masking (Axis 2B/2C).
Reads strictly from logs/mrv285-2026-11-30/summary.json (n=3 medians + min..max).
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot  # noqa: F401 - shared MRV CJK font & style

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
SUMMARY = json.loads((REPO / "logs/mrv285-2026-11-30/summary.json").read_text())
CFGS = SUMMARY["configs"]


def find(**kw):
    matches = []
    for c in CFGS:
        if all(c.get(k) == v for k, v in kw.items()):
            matches.append(c)
    if len(matches) != 1:
        raise KeyError(f"Expected 1 match for {kw}, got {len(matches)}")
    return matches[0]


def main():
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(13.6, 5.4), gridspec_kw={"width_ratios": [1.08, 1.0]})

    # =========================================================================
    a1_synth = [
        ("R0\n4环\n4-beat", find(group="A1_s0", topo="synth_4", rx_opt="r0", wc_fence="dmb")),
        ("R1\n4环\n零写回", find(group="A1_s0", topo="synth_4", rx_opt="r1", wc_fence="dmb")),
        ("R2\n4环\n批量prod", find(group="A1_s0", topo="synth_4", rx_opt="r2", wc_fence="dmb")),
        ("R3\n8环\n批量prod", find(group="A1_s0_r3", topo="synth_8", rx_opt="r2")),
        ("R3\n1环\n4核汇聚", find(group="A1_s0_r3", topo="synth_4c1", rx_opt="r2")),
        ("R3\n1环\n单核直推", find(group="A1_s0_r3", topo="synth_1", rx_opt="r2")),
    ]
    a1_wire = [
        ("实线 R0\n4环\n99M", find(group="A1_wire", topo="rx_4", rx_opt="r0")),
        ("实线 R1\n4环\n99M", find(group="A1_wire", topo="rx_4", rx_opt="r1")),
        ("实线 R2\n4环\n99M", find(group="A1_wire", topo="rx_4", rx_opt="r2")),
    ]
    labels1 = [x[0] for x in a1_synth] + [x[0] for x in a1_wire]
    act_pcts = [x[1]["active_busy_pct_med"] for x in a1_synth] + [x[1]["active_busy_pct_med"] for x in a1_wire]
    act_cycs = [x[1]["active_cyc_med"] for x in a1_synth] + [x[1]["active_cyc_med"] for x in a1_wire]
    mrps_l1 = [x[1]["mrps_med"] for x in a1_synth] + [x[1]["mrps_med"] for x in a1_wire]
    x1 = np.arange(len(labels1))
    # Insert a visual separator gap between Synth (~175 Mpps) and Real 100GbE Wire (~98.4 Mpps)
    x1_pos = np.array([0, 1, 2, 3, 4, 5, 6.45, 7.45, 8.45], dtype=float)
    colors1 = ["#64748b", "#475569", "#0d9488", "#14b8a6", "#0f766e", "#115e59",
               "#94a3b8", "#64748b", "#0284c7"]

    bars1 = ax1.bar(x1_pos, act_pcts, width=0.68, color=colors1, edgecolor="#1e293b", linewidth=0.7, zorder=3)
    ax1.axvline(5.72, color="#94a3b8", linestyle="--", linewidth=1.0, zorder=2)

    for b, pct, cyc in zip(bars1, act_pcts, act_cycs):
        ax1.text(
            b.get_x() + b.get_width() / 2, pct + 1.6,
            f"{pct:.1f}%\n({cyc:.1f}c)",
            ha="center", va="bottom", fontsize=8.0, fontweight="bold", color="#0f172a", linespacing=1.05,
        )

    ax1.text(2.5, 114.5, f"CN106 合成 PEM0 WC（~{mrps_l1[2]:.0f}–{mrps_l1[0]:.0f} Mpps）",
             ha="center", va="top", fontsize=9.2, fontweight="bold", color="#0f766e",
             bbox=dict(boxstyle="round,pad=0.25", facecolor="#f0fdfa", edgecolor="#99f6e4", lw=0.8))
    ax1.text(7.45, 114.5, f"真实 100GbE 实线\n（~{mrps_l1[6]:.1f} Mpps，0 丢包）",
             ha="center", va="top", fontsize=8.6, fontweight="bold", color="#0369a1",
             bbox=dict(boxstyle="round,pad=0.25", facecolor="#f0f9ff", edgecolor="#bae6fd", lw=0.8))

    ax1.set_xticks(x1_pos)
    ax1.set_xticklabels(labels1, fontsize=8.0, linespacing=1.12)
    ax1.set_ylim(0, 120)
    ax1.set_ylabel("单主机核活跃占用率 active_busy_pct（%）", fontsize=9.8, fontweight="bold")
    ax1.set_title("纯 Host RX 接收开销单变量消融（rx-sink，零 TX，cpu40 @ 3.90 GHz）",
                  fontsize=10.4, fontweight="bold", pad=10)
    ax1.grid(axis="y", alpha=0.35, zorder=0)
    ax1.grid(axis="x", visible=False)

    # =========================================================================
    # RIGHT PANEL: Axis 2C CPU-Saturated Real 100GbE E2E Maglev (`split_8_4`)
    # =========================================================================
    e_c = [
        ("R0", find(group="A2_e4_c", topo="split_8_4", rx_opt="r0", workload="cached", app_rounds=4)),
        ("R1", find(group="A2_e4_c", topo="split_8_4", rx_opt="r1", workload="cached", app_rounds=4)),
        ("R2", find(group="A2_e4_c", topo="split_8_4", rx_opt="r2", workload="cached", app_rounds=4)),
        ("R4\n(+HW RSS)", find(group="A2_e4_c", topo="split_8_4", rx_opt="r4", workload="cached", app_rounds=4)),
    ]
    e_s = [
        ("R0", find(group="A2_e2_s", topo="split_8_4", rx_opt="r0", workload="synflood", app_rounds=2)),
        ("R2", find(group="A2_e2_s", topo="split_8_4", rx_opt="r2", workload="synflood", app_rounds=2)),
        ("R4\n(+HW RSS)", find(group="A2_e2_s", topo="split_8_4", rx_opt="r4", workload="synflood", app_rounds=2)),
    ]

    x2_c = np.array([0.0, 1.0, 2.0, 3.0])
    x2_s = np.array([4.4, 5.4, 6.4])
    m_c = [x[1]["mrps_med"] for x in e_c]
    err_c = [[x[1]["mrps_med"] - x[1]["mrps_min"] for x in e_c],
             [x[1]["mrps_max"] - x[1]["mrps_med"] for x in e_c]]
    i_c = [x[1]["instr_med"] for x in e_c]

    m_s = [x[1]["mrps_med"] for x in e_s]
    err_s = [[x[1]["mrps_med"] - x[1]["mrps_min"] for x in e_s],
             [x[1]["mrps_max"] - x[1]["mrps_med"] for x in e_s]]
    i_s = [x[1]["instr_med"] for x in e_s]

    col_c = ["#64748b", "#475569", "#0d9488", "#0f766e"]
    col_s = ["#94a3b8", "#0284c7", "#0369a1"]

    b2c = ax2.bar(x2_c, m_c, width=0.66, yerr=err_c, capsize=3, color=col_c,
                  edgecolor="#1e293b", linewidth=0.7, zorder=3)
    b2s = ax2.bar(x2_s, m_s, width=0.66, yerr=err_s, capsize=3, color=col_s,
                  edgecolor="#1e293b", linewidth=0.7, zorder=3)
    ax2.axvline(3.7, color="#94a3b8", linestyle="--", linewidth=1.0, zorder=2)

    for b, m, ins in zip(b2c, m_c, i_c):
        ax2.text(b.get_x() + b.get_width() / 2, m + 1.2, f"{m:.2f}M\n({ins:.0f}i)",
                 ha="center", va="bottom", fontsize=8.3, fontweight="bold", color="#0f172a", linespacing=1.05)
    for b, m, ins in zip(b2s, m_s, i_s):
        ax2.text(b.get_x() + b.get_width() / 2, m + 1.2, f"{m:.2f}M\n({ins:.0f}i)",
                 ha="center", va="bottom", fontsize=8.3, fontweight="bold", color="#0f172a", linespacing=1.05)

    gain_c = (m_c[-1] / m_c[0] - 1.0) * 100.0
    gain_s = (m_s[-1] / m_s[0] - 1.0) * 100.0
    ax2.text(1.5, 92.5, f"Cached + 业务计算(a4)\nR0→R4: +{gain_c:.1f}% ({i_c[0]:.0f}→{i_c[-1]:.0f} inst)",
             ha="center", va="top", fontsize=8.8, fontweight="bold", color="#0f766e",
             bbox=dict(boxstyle="round,pad=0.25", facecolor="#f0fdfa", edgecolor="#99f6e4", lw=0.8))
    ax2.text(5.4, 92.5, f"SYN Flood + 计算(a2)\nR0→R4: +{gain_s:.1f}% ({i_s[0]:.0f}→{i_s[-1]:.0f} inst)",
             ha="center", va="top", fontsize=8.8, fontweight="bold", color="#0369a1",
             bbox=dict(boxstyle="round,pad=0.25", facecolor="#f0f9ff", edgecolor="#bae6fd", lw=0.8))

    ax2.set_xticks(np.concatenate([x2_c, x2_s]))
    ax2.set_xticklabels([x[0] for x in e_c] + [x[0] for x in e_s], fontsize=8.5)
    ax2.set_ylim(0, 97)
    ax2.set_ylabel("端到端实测吞吐（Mpps，n=3 中位数）", fontsize=9.8, fontweight="bold")
    ax2.set_title("去遮蔽 CPU 饱和实测：省下 RX 周期转化为业务算力（100GbE E2E）",
                  fontsize=10.4, fontweight="bold", pad=10)
    ax2.grid(axis="y", alpha=0.35, zorder=0)
    ax2.grid(axis="x", visible=False)

    png = mrvplot.save(fig, "mrv-285-rx-ablation")
    print("Saved", png)


if __name__ == "__main__":
    main()
