#!/usr/bin/env python3
"""MRV-288 Secondary Chart:
A. Part 1 W=1 hardware wakeup latency (p50/p99) & Neoverse-N2 clock gating (avg GHz / cyc).
B. Closed-loop mf4c W=512 tail latency collapse (39.74 -> 2.05 us) & dc civac DRAM refetch audit.
"""
import json
import statistics
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

REPO = Path(__file__).resolve().parents[2]
LOG_DIR = REPO / "logs/mrv288-2026-11-30"


def load_by_exp():
    by_exp = {}
    for fn in ("runs.jsonl", "extra.jsonl"):
        p = LOG_DIR / fn
        if not p.exists():
            continue
        for ln in p.read_text().splitlines():
            if not ln.strip():
                continue
            r = json.loads(ln)
            assert r["verified"]
            assert r["card"]["wfe_watchdog_kicks_win"] == 0
            by_exp.setdefault(r["exp"], []).append(r)
    return by_exp


def main():
    by_exp = load_by_exp()

    fig, (ax1, ax2) = plt.subplots(
        1, 2, figsize=(13.2, 5.2), gridspec_kw={"width_ratios": [1.25, 1.0]}
    )

    # ------------------------------------------------------------------
    # Panel A: W=1 RTT (p50 / p99) vs ARM core effective clock (GHz)
    # ------------------------------------------------------------------
    w1_cfgs = [
        ("p1_w1_wb_slot_ldr",           "WB 逐槽\nldr 自旋"),
        ("p1_w1_wb_slot_ldxr_wfe",      "WB 逐槽\nLDXR+WFE"),
        ("p1_w1_nc_slot_ldr",           "NC 逐槽\nldr 自旋"),
        ("p1_w1_wb_batch_ldxr_wfe",     "WB 批量\nLDXR+WFE"),
        ("ex_p1_w1_split_batch_ldxr_wfe", "Split 批量\nLDXR+WFE"),
    ]
    xs = np.arange(len(w1_cfgs))
    p50s = [statistics.median(r["p50_ns"] for r in by_exp[e]) for e, _ in w1_cfgs]
    p99s = [statistics.median(r["p99_ns"] for r in by_exp[e]) for e, _ in w1_cfgs]
    ghzs = [statistics.median(r["card"]["pmu"]["avg_ghz"] for r in by_exp[e]) for e, _ in w1_cfgs]
    cycs = [statistics.median(r["cyc_per_pkt"] for r in by_exp[e]) for e, _ in w1_cfgs]

    w = 0.34
    b1 = ax1.bar(xs - w / 2, p50s, width=w, color="#2b8cbe", edgecolor="#222", linewidth=0.7, label="p50 RTT (ns)", zorder=3)
    b2 = ax1.bar(xs + w / 2, p99s, width=w, color="#a6bddb", edgecolor="#222", linewidth=0.7, label="p99 RTT (ns)", zorder=3)

    for rect, v in zip(b1, p50s):
        ax1.text(rect.get_x() + rect.get_width() / 2, v + 18, f"{v:.0f}", ha="center", va="bottom", fontsize=8.0, fontweight="bold", color="#0c4c73")
    for rect, v in zip(b2, p99s):
        ax1.text(rect.get_x() + rect.get_width() / 2, v + 18, f"{v:.0f}", ha="center", va="bottom", fontsize=7.6, color="#444")

    ax1.set_xticks(xs)
    ax1.set_xticklabels([x[1] for x in w1_cfgs], fontsize=8.5)
    ax1.set_ylabel("W=1 闭环 RTT (ns)", fontsize=9.5, color="#0c4c73")
    ax1.set_ylim(0, 1620)

    ax1r = ax1.twinx()
    ax1r.spines["top"].set_visible(False)
    ax1r.plot(xs, ghzs, color="#d95f02", marker="o", linewidth=2.0, markersize=7, label="ARM 核有效频率 (GHz)", zorder=5)
    for x, g, cyc in zip(xs, ghzs, cycs):
        off = 0.25 if g > 1.0 else -0.26
        ax1r.text(
            x, g + off, f"{g:.2f} GHz\n({cyc:.0f} cyc)",
            ha="center", va="center", fontsize=7.6, fontweight="bold", color="#9c3d00",
            bbox=dict(boxstyle="round,pad=0.22", fc="white", ec="#e0823d", lw=0.8, alpha=0.94),
            zorder=6,
        )
    ax1r.set_ylabel("Neoverse-N2 有效时钟频率 (GHz)", fontsize=9.5, color="#b34700")
    ax1r.set_ylim(0, 2.85)
    ax1r.grid(False)

    h1, l1 = ax1.get_legend_handles_labels()
    h2, l2 = ax1r.get_legend_handles_labels()
    ax1.legend(h1 + h2, l1 + l2, loc="upper center", ncol=3, fontsize=7.8, frameon=True, framealpha=0.95)
    ax1.set_title("A. W=1 硬件唤醒延迟与时钟门控（wfe=1.00/pkt，wd=0）", fontsize=10.2, fontweight="bold", pad=10)

    # ------------------------------------------------------------------
    # Panel B: dc civac tradeoff on mf4c W=512 (throughput vs DRAM dss_rd)
    # ------------------------------------------------------------------
    iv_cfgs = [
        ("p3_mf4c_w512_b32_wb_batch_ldxr_wfe",  "ivac=none\n(不刷PoC)"),
        ("ex_p3_mf4c_w512_b32_wb_ivac_imm",     "ivac=immediate\n(读完即刷)"),
        ("p3_mf4c_w512_b32_wb_batch_ldxr_ivac", "ivac=delayed\n(滞后256槽)"),
    ]
    xi = np.arange(len(iv_cfgs))
    iv_mpps = [statistics.median(r["mpps"] for r in by_exp[e]) for e, _ in iv_cfgs]
    iv_dss = [statistics.median(r["dss_rd_per_pkt"] for r in by_exp[e]) for e, _ in iv_cfgs]
    iv_exl = [statistics.median(r["exlmn_per_pkt"] for r in by_exp[e]) for e, _ in iv_cfgs]

    cols_iv = ["#1b7837", "#e6ab02", "#b83227"]
    bi = ax2.bar(xi, iv_mpps, width=0.52, color=cols_iv, edgecolor="#222", linewidth=0.7, zorder=3, label="吞吐量 (Mpps)")
    for rect, m, d, ex in zip(bi, iv_mpps, iv_dss, iv_exl):
        ax2.text(
            rect.get_x() + rect.get_width() / 2, m + 1.8,
            f"{m:.1f} Mpps\ndss_rd={d:.2f}\nEXL={ex:.2f}",
            ha="center", va="bottom", fontsize=8.2, fontweight="bold", color="#1a1a1a"
        )
    ax2.set_xticks(xs[:3])
    ax2.set_xticklabels([x[1] for x in iv_cfgs], fontsize=8.8)
    ax2.set_ylabel("mf4c W=512 吞吐量 (Mpps)", fontsize=9.5)
    ax2.set_ylim(0, 98)

    # Inset callout box summarizing closed-loop mf4c W=512 tail collapse
    cl_ldr = by_exp["ex_p3_mf4c_w512_cl_wb_slot_ldr"]
    cl_wfe = by_exp["ex_p3_mf4c_w512_cl_wb_batch_ldxr_wfe"]
    p99_ldr = statistics.median(r["p99_ns"] for r in cl_ldr) / 1000.0
    p99_wfe = statistics.median(r["p99_ns"] for r in cl_wfe) / 1000.0
    mp_ldr = statistics.median(r["mpps"] for r in cl_ldr)
    mp_wfe = statistics.median(r["mpps"] for r in cl_wfe)
    box_txt = (
        "闭环 mf4c W=512 尾延迟验证:\n"
        f"WB 逐槽 ldr : {mp_ldr:.2f}M, p99 = {p99_ldr:.2f} µs\n"
        f"WB 批量 WFE: {mp_wfe:.2f}M, p99 = {p99_wfe:.2f} µs (-{p99_ldr/p99_wfe:.1f}×)"
    )
    ax2.text(
        0.97, 0.96, box_txt, transform=ax2.transAxes,
        ha="right", va="top", fontsize=8.0,
        bbox=dict(boxstyle="round,pad=0.45", facecolor="#f4f8f4", edgecolor="#1b7837", linewidth=1.0),
    )
    ax2.set_title("B. 为何 dc civac 反而降速（踢出 TAD 迫使 NIX0 读 DRAM）", fontsize=10.2, fontweight="bold", pad=10)

    fig.suptitle(
        "MRV-288：W=1 仅 +16.4 ns 唤醒税（省 70% 时钟）与 dc civac PoC 回读 DRAM 根因",
        fontsize=11.3, fontweight="bold", y=0.99,
    )
    png = save(fig, "mrv-288-wfe-wakeup-and-latency")
    print("Wrote", png)


if __name__ == "__main__":
    main()
