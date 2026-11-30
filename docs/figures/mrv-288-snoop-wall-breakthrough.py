#!/usr/bin/env python3
"""MRV-288 Hero Chart: Part 2 vs Part 3 throughput, TAD CHA pressure, and 1-core ceiling.

Reads raw logs/mrv288-2026-11-30/runs.jsonl and logs/mrv288-2026-11-30/extra.jsonl.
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
            assert r["verified"], f"unverified record in {fn}: {r['exp']}"
            assert r["card"]["wfe_watchdog_kicks_win"] == 0, f"wd > 0 in {r['exp']}"
            by_exp.setdefault(r["exp"], []).append(r)
    return by_exp


def med_minmax(recs, key_fn):
    vals = [key_fn(r) for r in recs]
    return statistics.median(vals), min(vals), max(vals)


def main():
    by_exp = load_by_exp()

    fig, (ax1, ax2) = plt.subplots(
        1, 2, figsize=(13.2, 5.4), gridspec_kw={"width_ratios": [1.35, 1.0]}
    )

    # ------------------------------------------------------------------
    # Panel A: 4-core mf4c W=512 (MRV-272 13.4 Mpps TAD snoop-wall zone)
    # ------------------------------------------------------------------
    p_a = [
        ("p2_mf4c_w512_wb_slot_ldr",           "WB 逐槽 ldr\n(自旋基线)",     "#b83227"),
        ("p2_mf4c_w512_wb_slot_ldxr_wfe",      "WB 逐槽\nLDXR+WFE",          "#d95f43"),
        ("p3_mf4c_w512_b32_wb_batch_ldxr_ivac","WB 批量+WFE\ndc civac滞后",  "#8c96a0"),
        ("p2_mf4c_w512_nc_slot_ldr",           "NC 逐槽 ldr\n(MRV-275基线)", "#4c78a8"),
        ("p3_mf4c_w512_b32_split_batch_ldxr",  "Split 批量\nLDXR+WFE",       "#2b8cbe"),
        ("p3_mf4c_w512_b32_wb_batch_ldr",      "WB 批量 ldr\n(B=32)",        "#54a24b"),
        ("p3_mf4c_w512_b32_wb_batch_ldxr_wfe", "WB 批量\nLDXR+WFE",          "#1b7837"),
    ]
    xs = np.arange(len(p_a))
    meds, lo_err, hi_err, colors, ghzs, chas = [], [], [], [], [], []
    for exp, _, col in p_a:
        m, lo, hi = med_minmax(by_exp[exp], lambda r: r["mpps"])
        meds.append(m)
        lo_err.append(m - lo)
        hi_err.append(hi - m)
        colors.append(col)
        ghzs.append(statistics.median(r["card"]["pmu"]["avg_ghz"] for r in by_exp[exp]))
        chas.append(statistics.median(r["host_pmu"]["cha_wcilf_occ_avg"] for r in by_exp[exp]))

    bars1 = ax1.bar(
        xs, meds, width=0.62, color=colors, edgecolor="#222222", linewidth=0.7, zorder=3
    )
    ax1.errorbar(
        xs, meds, yerr=[lo_err, hi_err], fmt="none", ecolor="#222222",
        elinewidth=1.1, capsize=3.5, zorder=4
    )
    ax1.axhline(13.42, color="#b83227", linestyle="--", linewidth=1.0, alpha=0.55, zorder=2)
    ax1.annotate(
        "13.4 Mpps TAD 监听墙",
        xy=(1.52, 13.42),
        xytext=(0.75, 42.0),
        color="#b83227",
        fontsize=8.6,
        fontweight="bold",
        ha="center",
        arrowprops=dict(arrowstyle="->", color="#b83227", lw=1.1, connectionstyle="arc3,rad=-0.22"),
        bbox=dict(boxstyle="round,pad=0.25", fc="#fff8f7", ec="#d98a82", lw=0.8),
        zorder=5,
    )
    for i, (b, m, g, c) in enumerate(zip(bars1, meds, ghzs, chas)):
        y_top = m + hi_err[i] + 1.8
        txt = f"{m:.1f}M\n{g:.2f}GHz\nCHA {c:.0f}"
        fw = "bold" if i in (0, 1, 6) else "normal"
        ax1.text(
            b.get_x() + b.get_width() / 2, y_top, txt,
            ha="center", va="bottom", fontsize=7.6, fontweight=fw, color="#1a1a1a"
        )

    ax1.set_xticks(xs)
    ax1.set_xticklabels([x[1] for x in p_a], fontsize=8.2)
    ax1.set_ylabel("单向满载吞吐量 (Mpps，64 B 实发 100GbE)", fontsize=9.5)
    ax1.set_ylim(0, 95)
    ax1.set_title("A. 4核 mf4c W=512（TAD 撞墙区，B=32，n=3）", fontsize=10.5, fontweight="bold", pad=10)

    # ------------------------------------------------------------------
    # Panel B: 1-core sf1c W=2048 ceiling (B=64 vs per-slot)
    # ------------------------------------------------------------------
    p_b = [
        ("p3_sf1c_w2048_b64_nc_batch_ldr",      "NC 批量\nldr",           "#7aa6c2"),
        ("p2_sf1c_w2048_nc_slot_ldr",           "NC 逐槽\nldr",           "#4c78a8"),
        ("p3_sf1c_w2048_b64_split_batch_ldxr",  "Split 批量\nLDXR+WFE",   "#2b8cbe"),
        ("p2_sf1c_w2048_wb_slot_ldr",           "WB 逐槽\nldr",           "#74c476"),
        ("p3_sf1c_w2048_b64_wb_batch_ldxr_wfe", "WB 批量\nLDXR+WFE",      "#1b7837"),
        ("p3_sf1c_w2048_b64_wb_batch_ldr",      "WB 批量\nldr",           "#005a32"),
    ]
    xs2 = np.arange(len(p_b))
    meds2, lo2, hi2, cols2, cycs2 = [], [], [], [], []
    for exp, _, col in p_b:
        m, lo, hi = med_minmax(by_exp[exp], lambda r: r["mpps"])
        meds2.append(m)
        lo2.append(m - lo)
        hi2.append(hi - m)
        cols2.append(col)
        cycs2.append(statistics.median(r["cyc_per_pkt"] for r in by_exp[exp]))

    bars2 = ax2.bar(
        xs2, meds2, width=0.60, color=cols2, edgecolor="#222222", linewidth=0.7, zorder=3
    )
    ax2.errorbar(
        xs2, meds2, yerr=[lo2, hi2], fmt="none", ecolor="#222222",
        elinewidth=1.1, capsize=3.5, zorder=4
    )
    for i, (b, m, cyc) in enumerate(zip(bars2, meds2, cycs2)):
        y_top = m + hi2[i] + 1.8
        fw = "bold" if i in (1, 4, 5) else "normal"
        ax2.text(
            b.get_x() + b.get_width() / 2, y_top, f"{m:.1f}M\n{cyc:.1f}cyc",
            ha="center", va="bottom", fontsize=7.8, fontweight=fw, color="#1a1a1a"
        )

    ax2.set_xticks(xs2)
    ax2.set_xticklabels([x[1] for x in p_b], fontsize=8.2)
    ax2.set_ylabel("单核吞吐天花板 (Mpps，64 B 实发 100GbE)", fontsize=9.5)
    ax2.set_ylim(0, 118)
    ax2.set_title("B. 1核 sf1c W=2048 单核上限（B=64，n=3）", fontsize=10.5, fontweight="bold", pad=10)

    fig.suptitle(
        "MRV-288：逐槽 LDXR+WFE 仍撞 13.4 Mpps TAD 墙；批量 prod_idx 彻底破墙（0 watchdog、0 错包）",
        fontsize=11.5, fontweight="bold", y=0.99,
    )
    png = save(fig, "mrv-288-snoop-wall-breakthrough")
    print("Wrote", png)


if __name__ == "__main__":
    main()
