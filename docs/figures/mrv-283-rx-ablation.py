#!/usr/bin/env python3
"""MRV-283 Headline Figure: CN106 Single-Core RX Speedup & Strictly In-Order Single-Flow Pipelining.

  Panel A: Single-Variable RX Ablation Ladder (Pure 1-core RX-only vs Real E2E Single-Flow `ooo=0`
           + `S4` 1 Disp + 2/3 Workers `ooo=0` approaching 1-TX 69.43 Mpps hardware ceiling)
  Panel B: CN106 2.0 GHz Neoverse-N2 ARM64 PMU Attribution per Packet
           (Active Cycles vs Backend Stall Cycles + L1D Refills & Instructions across S0 -> S3l B=128)

Reads raw logs/mrv283-2026-11-30/runs.jsonl (n = 3 verified replicates) and writes:
  docs/figures/mrv-283-rx-ablation.{png,svg}
"""
import json
import pathlib
import statistics
import sys
from collections import defaultdict

import matplotlib.pyplot as plt
import numpy as np

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
import mrvplot  # noqa: E402,F401

RUNS = REPO / "logs" / "mrv283-2026-11-30" / "runs.jsonl"
MRV282_1TX_MPPS = 69.43  # Verified MRV-282 1-TX core ceiling (logs/mrv282-2026-11-30/summary.json)


def load_groups():
    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    grp = defaultdict(list)
    for r in recs:
        key = (
            r.get("group", ""),
            r["topo"],
            r["profile"],
            r["workload"],
            r["host_cores"],
            r["window"],
            bool(r.get("single_flow", False)),
            bool(r.get("cqe_compress", False)),
            bool(r.get("wc_sink", False)),
        )
        grp[key].append(r)
    return grp


def med_err(grp, key, fn):
    vals = [fn(r) for r in grp[key]]
    m = statistics.median(vals)
    return m, m - min(vals), max(vals) - m


def main():
    grp = load_groups()

    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(14.5, 5.6), gridspec_kw={"width_ratios": [1.22, 1.0]})

    # --- Panel A: Single-Variable Throughput Ladder ---
    steps = [
        ("S0\nDPDK\n基线",       "s0_dpdk",     "split_1_1",    True),
        ("S1\n零mbuf\n+NPA",      "s1_raw",      "split_1_1",    True),
        ("S2d\n单行CQE\n直接",    "s2d_1line",   "split_1_1",    True),
        ("S2l\n单行CQE\nLDADDA",  "s2l_1line",   "split_1_1",    True),
        ("S3d\n+流水\n融合",      "s3d_pipe",    "split_1_1",    True),
        ("S3l\n+流水\n融合",      "s3l_pipe",    "split_1_1",    True),
        ("S3l\n+紧凑池\nB=64",    "s3l_compact", "split_1_1",    True),
        ("S3l\n+紧凑池\nB=128",   "s3l_b128",    "split_1_1",    False),
        ("S4\n1d+2w\nooo=0",      "s3l_compact", "split_1d2w_1", False),
        ("S4\n1d+3w\nooo=0",      "s3l_compact", "split_1d3w_1", False),
    ]

    x = np.arange(len(steps))
    e2e_med, e2e_lo, e2e_hi = [], [], []
    rxo_x, rxo_med, rxo_lo, rxo_hi = [], [], [], []

    for i, (_, prof, topo, has_rxonly) in enumerate(steps):
        gname = "B1_e2e_sf" if topo == "split_1_1" else "C_s4_sf"
        k_e2e = (gname, topo, prof, "cached", 1, 1024, True, False, False)
        m, lo, hi = med_err(grp, k_e2e, lambda r: r["eff_mrps"])
        e2e_med.append(m)
        e2e_lo.append(lo)
        e2e_hi.append(hi)
        if has_rxonly:
            k_rx = ("A1_rxonly", "rx1", prof, "cached", 0, 1024, True, False, False)
            rm, rlo, rhi = med_err(grp, k_rx, lambda r: r["eff_mrps"])
            rxo_x.append(i)
            rxo_med.append(rm)
            rxo_lo.append(rlo)
            rxo_hi.append(rhi)

    colors_e2e = [
        "#7f8c8d", "#5dade2", "#3498db", "#2e86c1",
        "#2874a6", "#1f618d", "#1b4f72", "#0e6251",
        "#d35400", "#c0392b",
    ]
    bars = ax1.bar(
        x, e2e_med, width=0.62, color=colors_e2e, edgecolor="#222222", linewidth=0.6,
        yerr=[e2e_lo, e2e_hi], capsize=3, error_kw={"elinewidth": 1.0, "ecolor": "#222222"},
        label="端到端严格单流保序 (ooo = 0, H=1, 1 TX)",
        zorder=3,
    )
    ax1.errorbar(
        rxo_x, rxo_med, yerr=[rxo_lo, rxo_hi],
        fmt="o--", color="#2c3e50", markerfacecolor="#ffffff", markeredgewidth=1.8,
        markersize=6.5, linewidth=1.6, capsize=3,
        label="单 RX 核纯收包上限 (rx-only, 无 PCIe/TX)",
        zorder=4,
    )
    # Mark wc-sink on S0 and S3l_compact
    wc_pts = [(0, "s0_dpdk"), (6, "s3l_compact")]
    wc_x, wc_y = [], []
    for xi, prof in wc_pts:
        k_wc = ("A2_wcsink", "rx1", prof, "cached", 1, 1024, True, False, True)
        wm, _, _ = med_err(grp, k_wc, lambda r: r["eff_mrps"])
        wc_x.append(xi)
        wc_y.append(wm)
    ax1.scatter(
        wc_x, wc_y, marker="D", s=58, color="#8e44ad", edgecolor="white", linewidth=0.8,
        zorder=5, label="单 RX 核 + 真实 PEM0 WC 写主机 (wc-sink)",
    )

    ax1.axhline(MRV282_1TX_MPPS, color="#c0392b", linestyle=":", linewidth=1.5, zorder=2)
    ax1.text(0.1, MRV282_1TX_MPPS + 1.1, f"单 CN106 TX 核硬件上限 ({MRV282_1TX_MPPS:.2f} Mpps, MRV-282)", color="#c0392b", fontsize=8.8, fontweight="bold")
    for i, m in enumerate(e2e_med):
        if i in (0, 1, 5):
            ax1.text(i, m - 4.2, f"{m:.1f}", ha="center", va="top", fontsize=8.0, fontweight="bold", color="#ffffff")
        else:
            ax1.text(i, m + e2e_hi[i] + 1.0, f"{m:.1f}", ha="center", va="bottom", fontsize=8.2, fontweight="bold", color="#111111")
    for xi, rm in zip(rxo_x, rxo_med):
        if xi == 0:
            ax1.text(xi + 0.08, rm + 4.4, f"{rm:.1f}", ha="center", va="bottom", fontsize=7.8, color="#2c3e50")
        elif xi == 4:
            ax1.text(xi, rm - 4.8, f"{rm:.1f}", ha="center", va="top", fontsize=7.8, color="#ffffff", fontweight="bold")
        else:
            ax1.text(xi, rm + 2.3, f"{rm:.1f}", ha="center", va="bottom", fontsize=7.8, color="#2c3e50")
    ax1.annotate(
        f"WC-sink\n{wc_y[1]:.1f} Mpps",
        xy=(wc_x[1], wc_y[1]), xytext=(wc_x[1] + 1.1, wc_y[1] + 5.5),
        fontsize=8.0, color="#6c3483", fontweight="bold",
        arrowprops={"arrowstyle": "->", "color": "#8e44ad", "lw": 1.1},
    )

    ax1.set_xticks(x)
    ax1.set_xticklabels([s[0] for s in steps], fontsize=8.0)
    ax1.set_ylabel("吞吐 (Mpps, 原生 64 B 以太网 Maglev)", fontsize=9.8)
    ax1.set_ylim(0, 88)
    ax1.set_title("A. 单核 RX 单变量消融阶梯与 S4 严格单流保序 (n=3 中位数)", fontsize=10.5, fontweight="bold")
    ax1.legend(loc="upper left", fontsize=8.0, framealpha=0.92)

    # --- Panel B: CN106 ARM64 Core PMU Cycle Breakdown (E2E split_1_1) ---
    pmu_steps = [
        ("S0\nDPDK",      "s0_dpdk"),
        ("S1\n零mbuf",    "s1_raw"),
        ("S2d\n单行直接",  "s2d_1line"),
        ("S2l\nLDADDA",   "s2l_1line"),
        ("S3d\n流水",     "s3d_pipe"),
        ("S3l\n流水",     "s3l_pipe"),
        ("S3l\n紧凑B64",  "s3l_compact"),
        ("S3l\n紧凑B128", "s3l_b128"),
    ]
    xp = np.arange(len(pmu_steps))
    tot_c, sb_c, act_c, insts, l1rs = [], [], [], [], []
    for _, prof in pmu_steps:
        k = ("B1_e2e_sf", "split_1_1", prof, "cached", 1, 1024, True, False, False)
        tc, _, _ = med_err(grp, k, lambda r: r["card_group_per_rpc"]["rx"]["cycles"])
        sc, _, _ = med_err(grp, k, lambda r: r["card_group_per_rpc"]["rx"]["stall_backend"])
        ins, _, _ = med_err(grp, k, lambda r: r["card_group_per_rpc"]["rx"]["inst"])
        l1r, _, _ = med_err(grp, k, lambda r: r["card_group_per_rpc"]["rx"]["l1d_refill"])
        tot_c.append(tc)
        sb_c.append(sc)
        act_c.append(max(tc - sc, 0.0))
        insts.append(ins)
        l1rs.append(l1r)

    ax2.bar(xp, act_c, width=0.58, color="#2980b9", edgecolor="#222222", linewidth=0.6, label="有效执行周期 (cycles - stall_backend)", zorder=3)
    ax2.bar(xp, sb_c, bottom=act_c, width=0.58, color="#e67e22", edgecolor="#222222", linewidth=0.6, label="后端停顿周期 (stall_backend)", zorder=3)

    ax2_r = ax2.twinx()
    ax2_r.spines["top"].set_visible(False)
    ax2_r.plot(xp, l1rs, "s-", color="#117a65", linewidth=1.8, markersize=6, label="L1D 缺失 / 包 (右轴)", zorder=4)
    ax2_r.set_ylabel("L1D 缓存缺失 / 包 (l1d_refill)", fontsize=9.5, color="#117a65")
    ax2_r.tick_params(axis="y", labelcolor="#117a65")
    ax2_r.set_ylim(0, 3.6)

    for i, (tc, ins) in enumerate(zip(tot_c, insts)):
        ax2.text(i, tc + 1.2, f"{tc:.1f}c\n({ins:.0f}i)", ha="center", va="bottom", fontsize=7.6, color="#111111", fontweight="bold")

    ax2.set_xticks(xp)
    ax2.set_xticklabels([s[0] for s in pmu_steps], fontsize=8.2)
    ax2.set_ylabel("单 RX 核 ARM64 周期 / 包 (2.00 GHz)", fontsize=9.8)
    ax2.set_ylim(0, 78)
    ax2.set_title("B. 单核 RX ARM64 PMU 周期与 L1D 缺失归因 (split_1_1 端到端)", fontsize=10.5, fontweight="bold")

    h1, l1 = ax2.get_legend_handles_labels()
    h2, l2 = ax2_r.get_legend_handles_labels()
    ax2.legend(h1 + h2, l1 + l2, loc="upper right", fontsize=8.0, framealpha=0.92)

    fig.suptitle(
        f"MRV-283：CN106 单核 RX 提速 ({rxo_med[0]:.1f}→{rxo_med[-1]:.1f} Mpps 纯收包 / "
        f"{e2e_med[0]:.1f}→{e2e_med[7]:.1f} Mpps 单流端到端) 与 S4 单流零乱序直抵 1-TX 顶 ({e2e_med[-1]:.1f} Mpps)",
        fontsize=11.0, fontweight="bold", y=0.985,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.94])
    png = HERE / "mrv-283-rx-ablation.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-283-rx-ablation.svg")
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
