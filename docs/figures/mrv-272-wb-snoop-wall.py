#!/usr/bin/env python3
"""MRV-272 Figure 2: Normal-WB 13.4 M/s snoop-wall exact phase boundary
(a) Single-variable mf4c oneway W sweep (W=64/256/512/1024/2048): 6.5x-6.8x cliff between W=512 and W=1024
(b) mf4c closed-loop W=1..512 throughput + p99 latency + L2D_INVAL / empty_polls / CHA PMU evidence.

Reads raw logs/mrv272-2026-11-29/runs.jsonl and writes docs/figures/mrv-272-wb-snoop-wall.{png,svg}.
"""
import json
import statistics
import sys
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(Path(__file__).resolve().parent))
import mrvplot  # noqa: E402

RUNS = ROOT / "logs/mrv272-2026-11-29/runs.jsonl"


def load_grouped():
    by = {}
    with RUNS.open() as f:
        for line in f:
            r = json.loads(line)
            assert r.get("verified") is True, f"unverified record: {r['exp']} rep={r['rep']}"
            by.setdefault(r["exp"], []).append(r)
    return by


def med_mm(rs, fn):
    vals = [fn(r) for r in rs]
    return statistics.median(vals), min(vals), max(vals)


def main():
    by = load_grouped()

    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(14.4, 5.6))

    # ── Panel (a): mf4c oneway single-variable W phase transition ────────────────
    ws_ow = [64, 256, 512, 1024, 2048]
    x_ow = np.arange(len(ws_ow))

    def ow_key(w, mode):
        return f"ow_mf4c_{mode}" if w == 2048 else f"ow_mf4c_w{w}_{mode}"

    nc_m, nc_lo, nc_hi = [], [], []
    wb_m, wb_lo, wb_hi, wb_l2, wb_cha = [], [], [], [], []
    for w in ws_ow:
        rs_nc = by[ow_key(w, "nc_adapt_u4")]
        m, lo, hi = med_mm(rs_nc, lambda r: r["mpps"])
        nc_m.append(m); nc_lo.append(m - lo); nc_hi.append(hi - m)

        rs_wb = by[ow_key(w, "wb_ldar")]
        m, lo, hi = med_mm(rs_wb, lambda r: r["mpps"])
        wb_m.append(m); wb_lo.append(m - lo); wb_hi.append(hi - m)
        wb_l2.append(statistics.median(r["l2d_inval_per_pkt"] for r in rs_wb))
        wb_cha.append(statistics.median(r["host_pmu"]["cha_wcilf_occ_avg"] for r in rs_wb))

    ax1.axvspan(-0.4, 2.5, color="#fef2f2", alpha=0.85, zorder=0)
    ax1.axvline(2.5, color="#dc2626", linestyle="--", linewidth=1.4, zorder=1)
    ax1.text(1.05, 104.0, "卡核追平前沿 → Normal-WB 锁死嗅探墙", ha="center", fontsize=8.8, color="#b91c1c", fontweight="bold")
    ax1.text(3.48, 104.0, "主机领先 → 读写错峰\n(MRV-267 Stage 2 区间)", ha="center", fontsize=8.5, color="#334155")

    ax1.errorbar(x_ow, nc_m, yerr=[nc_lo, nc_hi], color="#1d4ed8", marker="o", linewidth=2.4, markersize=7, capsize=4, label="MT_NORMAL_NC 自适应 u4 (l2i=0.00)", zorder=4)
    ax1.errorbar(x_ow, wb_m, yerr=[wb_lo, wb_hi], color="#dc2626", marker="D", linewidth=2.4, markersize=7, capsize=4, label="Normal-WB + ldar", zorder=4)

    for i, w in enumerate(ws_ow):
        ax1.annotate(f"{nc_m[i]:.1f}M", (x_ow[i], nc_m[i]), xytext=(0, 8), textcoords="offset points", ha="center", fontsize=8.6, fontweight="bold", color="#1d4ed8")
        if w in (64, 256):
            ax1.annotate(f"{wb_m[i]:.1f}M\nl2i={wb_l2[i]:.2f}", (x_ow[i], wb_m[i]), xytext=(0, -30), textcoords="offset points", ha="center", fontsize=8.0, fontweight="bold", color="#b91c1c")
        elif w == 512:
            ax1.annotate(
                f"{wb_m[i]:.1f}M · l2i={wb_l2[i]:.2f}\nCHA={wb_cha[i]:.0f}",
                (x_ow[i], wb_m[i]),
                xytext=(-18, 22),
                textcoords="offset points",
                ha="right",
                fontsize=8.0,
                fontweight="bold",
                color="#b91c1c",
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.0, shrinkA=0, shrinkB=5),
            )
        elif w == 1024:
            ax1.annotate(f"{wb_m[i]:.1f}M\n(CHA={wb_cha[i]:.0f})", (x_ow[i], wb_m[i]), xytext=(26, -24), textcoords="offset points", ha="center", fontsize=8.0, color="#b91c1c")
        else:
            ax1.annotate(f"{wb_m[i]:.1f}M\n(CHA={wb_cha[i]:.0f})", (x_ow[i], wb_m[i]), xytext=(0, -28), textcoords="offset points", ha="center", fontsize=8.0, color="#b91c1c")

    ax1.axhline(13.4, color="#991b1b", linestyle=":", linewidth=1.1, zorder=2)
    ax1.set_xticks(x_ow)
    ax1.set_xticklabels([f"W={w}" for w in ws_ow], fontsize=9.8)
    ax1.set_ylim(0, 115)
    ax1.set_xlim(-0.4, 4.45)
    ax1.set_xlabel("单向在途窗口 W（单变量切换，4 核 mf4c 64 B，K=16）", fontsize=10)
    ax1.set_ylabel("实测吞吐 (Mpps，n=3 中位数 ± 极差)", fontsize=10)
    ax1.set_title("(a) 单向窗口相变边界：Normal-WB 在 W≤512 跌落 13.4 M/s 悬崖", fontsize=10.6, fontweight="bold", pad=10)
    ax1.legend(loc="center left", bbox_to_anchor=(0.01, 0.72), fontsize=8.7, frameon=True, framealpha=0.95)

    # ── Panel (b): mf4c closed-loop W=1..512 throughput + p99 latency ────────────
    ws_cl = [1, 16, 64, 256, 512]
    x_cl = np.arange(len(ws_cl))
    width = 0.34

    nc_cl_m, nc_cl_p99, wb_cl_m, wb_cl_p99 = [], [], [], []
    wb_cl_l2, wb_cl_emp = [], []
    for w in ws_cl:
        r_nc = by[f"cl_mf4c_w{w}_nc_adapt_u4"]
        r_wb = by[f"cl_mf4c_w{w}_wb_ldar"]
        nc_cl_m.append(statistics.median(r["mpps"] for r in r_nc))
        nc_cl_p99.append(statistics.median(r["p99_ns"] for r in r_nc) / 1000.0)
        wb_cl_m.append(statistics.median(r["mpps"] for r in r_wb))
        wb_cl_p99.append(statistics.median(r["p99_ns"] for r in r_wb) / 1000.0)
        wb_cl_l2.append(statistics.median(r["l2d_inval_per_pkt"] for r in r_wb))
        wb_cl_emp.append(statistics.median(r["empty_polls_per_pkt"] for r in r_wb))

    ax2.bar(x_cl - width / 2, nc_cl_m, width, color="#2563eb", alpha=0.85, edgecolor="#1e293b", linewidth=0.6, label="NC 自适应 u4 吞吐 (Mpps)", zorder=3)
    ax2.bar(x_cl + width / 2, wb_cl_m, width, color="#f87171", alpha=0.88, edgecolor="#7f1d1d", linewidth=0.6, label="Normal-WB 吞吐 (Mpps)", zorder=3)
    ax2.axhline(13.4, color="#991b1b", linestyle=":", linewidth=1.2, zorder=2)
    ax2.text(0.05, 14.0, "13.4 M/s 嗅探墙", fontsize=8.3, color="#991b1b", fontweight="bold")

    for i in range(len(ws_cl)):
        if ws_cl[i] >= 64:
            ax2.text(x_cl[i] - width / 2, nc_cl_m[i] + 0.45, f"{nc_cl_m[i]:.1f}M", ha="center", fontsize=8.1, fontweight="bold", color="#1d4ed8")
            ax2.text(x_cl[i] + width / 2, wb_cl_m[i] - 1.7, f"{wb_cl_m[i]:.1f}M", ha="center", fontsize=8.0, fontweight="bold", color="#7f1d1d")

    ax2.set_xticks(x_cl)
    ax2.set_xticklabels([f"W={w}" for w in ws_cl], fontsize=9.8)
    ax2.set_xlabel("闭环并发窗口 W（4 核 mf4c 64 B，H=1，实发 eth0）", fontsize=10)
    ax2.set_ylabel("闭环吞吐 (Mpps，柱状)", fontsize=10)
    ax2.set_ylim(0, 29.5)

    ax2r = ax2.twinx()
    ax2r.spines["top"].set_visible(False)
    ax2r.spines["right"].set_visible(True)
    ax2r.spines["right"].set_color("#475569")
    ax2r.plot(x_cl, nc_cl_p99, color="#0f172a", marker="o", linestyle="--", linewidth=2.0, markersize=6, label="NC 自适应 u4 p99 (µs)", zorder=5)
    ax2r.plot(x_cl, wb_cl_p99, color="#991b1b", marker="s", linestyle="-", linewidth=2.2, markersize=6.5, label="Normal-WB p99 (µs)", zorder=5)
    ax2r.set_ylabel("闭环 p99 尾延迟 (µs，折线)", fontsize=10, color="#7f1d1d")
    ax2r.set_ylim(0, max(wb_cl_p99) * 1.18)

    wb_p99_off = {2: (-4, 10), 3: (-32, 6), 4: (-30, 4)}
    nc_p99_off = {2: (22, -13), 3: (24, -13), 4: (0, -15)}
    pill = dict(boxstyle="round,pad=0.14", facecolor="white", edgecolor="none", alpha=0.84)
    for i in (2, 3, 4):
        ax2r.annotate(f"{wb_cl_p99[i]:.1f}µs", (x_cl[i], wb_cl_p99[i]), xytext=wb_p99_off[i], textcoords="offset points", ha="center", fontsize=8.4, fontweight="bold", color="#991b1b", bbox=pill)
        ax2r.annotate(f"{nc_cl_p99[i]:.1f}µs", (x_cl[i], nc_cl_p99[i]), xytext=nc_p99_off[i], textcoords="offset points", ha="center", fontsize=8.0, fontweight="bold", color="#0f172a")
    ax2.set_title("(b) 闭环全窗口对比：WB 撞墙且尾延迟飙升 13×，NC 免疫", fontsize=10.6, fontweight="bold", pad=10)
    h1, lb1 = ax2.get_legend_handles_labels()
    h2, lb2 = ax2r.get_legend_handles_labels()
    ax2.legend(h1 + h2, lb1 + lb2, loc="upper left", fontsize=8.2, frameon=True, framealpha=0.95)

    pmu_txt = (
        f"W=256 闭环卡侧 PMU 证据\n"
        f"· WB: emp={wb_cl_emp[3]:.1f}, l2i={wb_cl_l2[3]:.2f}\n"
        f"· NC: emp={statistics.median(r['empty_polls_per_pkt'] for r in by['cl_mf4c_w256_nc_adapt_u4']):.1f}, l2i=0.00"
    )
    ax2.text(
        0.03,
        0.62,
        pmu_txt,
        transform=ax2.transAxes,
        fontsize=8.0,
        va="top",
        bbox=dict(boxstyle="round,pad=0.4", facecolor="#fff7ed", edgecolor="#fdba74", alpha=0.95),
    )

    out = mrvplot.save(fig, "mrv-272-wb-snoop-wall")
    print(f"saved {out}")


if __name__ == "__main__":
    main()
