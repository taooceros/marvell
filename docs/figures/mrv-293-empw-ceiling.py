#!/usr/bin/env python3
"""MRV-293 Figure: ConnectX-5 Direct Verbs eMPW (0x29) breaks the 96.9 Mpps mercury
H2D PCIe wall and verifies the CN106 NIX0 100.00 Mpps single-port silicon ceiling.
Reads strictly from logs/mrv293-2026-12-01/summary.json (n=3 medians + min..max).
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
SUMMARY = json.loads((REPO / "logs/mrv293-2026-12-01/summary.json").read_text())


def main():
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(13.6, 5.4), gridspec_kw={"width_ratios": [0.85, 1.25]})

    # --- Panel (a): mercury pure TX ceiling (txonly, T=16, 64 B) ---
    tx_keys = ["A_txonly_e0", "A_txonly_e14", "A_txonly_e15"]
    tx_labels = [
        "标准 SEND\n(128 B/包 H2D)",
        "eMPW 0x29\n(max 14包, 68.6 B)",
        "eMPW 0x29\n(max 15包, 68.3 B)",
    ]
    tx_med = [SUMMARY[k]["mrps_med"] for k in tx_keys]
    tx_err = [
        [SUMMARY[k]["mrps_med"] - SUMMARY[k]["mrps_min"] for k in tx_keys],
        [SUMMARY[k]["mrps_max"] - SUMMARY[k]["mrps_med"] for k in tx_keys],
    ]
    tx_colors = ["#64748b", "#0f766e", "#0d9488"]
    x1 = np.arange(len(tx_keys))
    bars1 = ax1.bar(x1, tx_med, 0.54, yerr=tx_err, capsize=3, color=tx_colors, edgecolor="#0f172a", linewidth=0.8)
    ax1.axhline(148.81, color="#dc2626", linestyle="--", linewidth=1.5, label="100GbE 64 B 线速顶 (148.81 Mpps)")
    ax1.axhline(96.9, color="#475569", linestyle=":", linewidth=1.2, label="PCIe Gen3×16 发包假墙 (~96.9 Mpps)")

    for rect, val in zip(bars1, tx_med):
        ax1.text(
            rect.get_x() + rect.get_width() / 2,
            val + 2.2,
            f"{val:.2f}",
            ha="center",
            va="bottom",
            fontsize=9.2,
            fontweight="bold",
            color="#0f172a",
        )

    ax1.set_xticks(x1)
    ax1.set_xticklabels(tx_labels, fontsize=9)
    ax1.set_ylabel("纯发包吞吐 (Mpps, 64 B 原生以太网)", fontsize=10)
    ax1.set_ylim(0, 170)
    ax1.set_title("(a) mercury CX-5 纯发包顶（txonly, T=16, n=3）", fontsize=10.5, fontweight="bold", pad=8)
    ax1.legend(loc="lower right", fontsize=8.5, framealpha=0.95)

    # --- Panel (b): Dual-Host E2E Maglev (split_8_4, CC=1, W=3072, n=3) ---
    pairs = [
        ("H=1\nCached\n(完整改写)", "B_h1_c_e0", "B_h1_c_e14"),
        ("H=1\nCached\n(dst_ip-only)", "B_h1_ip_e0", "B_h1_ip_e14"),
        ("H=1\nSYN Flood\n(2²⁰流穿透)", "B_h1_syn_e0", "B_h1_syn_e14"),
        ("H=2\nCached\n(双主机核对照)", "C_h2_c_e0", "C_h2_c_e14"),
    ]
    x2 = np.arange(len(pairs))
    w = 0.35

    e0_med = [SUMMARY[k0]["mrps_med"] for _, k0, _ in pairs]
    e0_err = [
        [SUMMARY[k0]["mrps_med"] - SUMMARY[k0]["mrps_min"] for _, k0, _ in pairs],
        [SUMMARY[k0]["mrps_max"] - SUMMARY[k0]["mrps_med"] for _, k0, _ in pairs],
    ]
    e1_med = [SUMMARY[k1]["mrps_med"] for _, _, k1 in pairs]
    e1_err = [
        [SUMMARY[k1]["mrps_med"] - SUMMARY[k1]["mrps_min"] for _, _, k1 in pairs],
        [SUMMARY[k1]["mrps_max"] - SUMMARY[k1]["mrps_med"] for _, _, k1 in pairs],
    ]

    b0 = ax2.bar(
        x2 - w / 2, e0_med, w, yerr=e0_err, capsize=3,
        color="#94a3b8", edgecolor="#0f172a", linewidth=0.8,
        label="eMPW = 0（标准 ibv_post_send, 128 B/包）",
    )
    b1 = ax2.bar(
        x2 + w / 2, e1_med, w, yerr=e1_err, capsize=3,
        color="#0f766e", edgecolor="#0f172a", linewidth=0.8,
        label="eMPW = 1（mlx5dv 0x29, 实测 69.0 B/包）",
    )

    ax2.axhline(100.00, color="#dc2626", linestyle="--", linewidth=1.6, label="CN106 NIX0 单口硅片物理顶 (100.00 Mpps)")

    e0_max = [SUMMARY[k0]["mrps_max"] for _, k0, _ in pairs]
    e1_max = [SUMMARY[k1]["mrps_max"] for _, _, k1 in pairs]
    for rect, val, mx in zip(b0, e0_med, e0_max):
        ax2.text(
            rect.get_x() + rect.get_width() / 2,
            mx + 0.25,
            f"{val:.2f}",
            ha="center",
            va="bottom",
            fontsize=8.6,
            fontweight="bold",
            color="#334155",
        )
    for rect, val, mx in zip(b1, e1_med, e1_max):
        ax2.text(
            rect.get_x() + rect.get_width() / 2,
            max(mx + 0.25, 100.22),
            f"{val:.2f}",
            ha="center",
            va="bottom",
            fontsize=8.8,
            fontweight="bold",
            color="#0f766e",
        )

    ax2.set_xticks(x2)
    ax2.set_xticklabels([p[0] for p in pairs], fontsize=9)
    ax2.set_ylabel("双机端到端实测吞吐 (Mpps, 64 B 原生以太网)", fontsize=10)
    ax2.set_ylim(88, 104)
    ax2.set_title("(b) 双机 E2E 有状态 Maglev（split_8_4, CC=1, W=3072, n=3）", fontsize=10.5, fontweight="bold", pad=8)
    ax2.legend(loc="lower right", fontsize=8.4, framealpha=0.95)

    png = mrvplot.save(fig, "mrv-293-empw-ceiling")
    print("Saved", png)


if __name__ == "__main__":
    main()
