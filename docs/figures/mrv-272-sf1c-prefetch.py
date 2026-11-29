#!/usr/bin/env python3
"""MRV-272 Figure 1: sf1c 64 B LMT-IMM ceiling, 1-bit strip path & software prefetch ablation,
plus zero-compromise closed-loop W=1..512 latency vs throughput Pareto.

Reads raw logs/mrv272-2026-11-29/runs.jsonl and writes docs/figures/mrv-272-sf1c-prefetch.{png,svg}.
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


def med_minmax(recs, fn):
    vals = [fn(r) for r in recs]
    return statistics.median(vals), min(vals), max(vals)


def main():
    by = load_grouped()

    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(14.4, 5.6), gridspec_kw={"width_ratios": [1.18, 1.0]})

    # ── Panel (a): sf1c 64 B oneway W=2048 ceiling ablation ──────────────────────
    bars_spec = [
        ("ow_sf1c_nc_u1_ffi",        "NC u1 · MRV-267 FFI 基线",   "#94a3b8"),
        ("ow_sf1c_nc_u1_inplace",    "NC u1 · LMT 原地剥离",       "#cbd5e1"),
        ("ow_sf1c_nc_u1_reg",        "NC u1 · 寄存器剥离",          "#64748b"),
        ("ow_sf1c_nc_u1_prfm",       "NC u1 + prfm (无作用)",      "#94a3b8"),
        ("ow_sf1c_nc_u4_reg",        "NC 静态 u4 (MLP=4)",         "#60a5fa"),
        ("ow_sf1c_nc_adapt_inplace", "NC 自适应 u4 · LMT 原地",     "#3b82f6"),
        ("ow_sf1c_nc_adapt_u4_reg",  "NC 自适应 u4 · 寄存器 (主)",  "#1d4ed8"),
        ("ow_sf1c_wb_ldar_reg",      "Normal-WB + ldar",           "#f97316"),
        ("ow_sf1c_wb_ldar_prfm",     "Normal-WB + ldar + prfm",    "#ea580c"),
    ]
    y = np.arange(len(bars_spec))
    meds, lo_err, hi_err, colors, labels, gbpss, l2is = [], [], [], [], [], [], []
    for exp, lbl, col in bars_spec:
        rs = by[exp]
        m, lo, hi = med_minmax(rs, lambda r: r["mpps"])
        g = statistics.median(r["gbps"] for r in rs)
        l2 = statistics.median(r["l2d_inval_per_pkt"] for r in rs)
        meds.append(m)
        lo_err.append(m - lo)
        hi_err.append(hi - m)
        colors.append(col)
        labels.append(lbl)
        gbpss.append(g)
        l2is.append(l2)

    ax1.barh(y, meds, height=0.62, color=colors, edgecolor="#1e293b", linewidth=0.6, zorder=3)
    ax1.errorbar(meds, y, xerr=[lo_err, hi_err], fmt="none", ecolor="#0f172a", elinewidth=1.2, capsize=3, zorder=4)
    ax1.set_yticks(y)
    ax1.set_yticklabels(labels, fontsize=9.5)
    ax1.set_ylim(len(bars_spec) - 0.35, -0.95)
    ax1.set_xlabel("实测发包吞吐 (Mpps，64 B 线速帧，n=3 中位数 ± 极差)", fontsize=10)
    ax1.set_title("(a) 单核单流 64 B LMT-IMM 1-bit 剥离与软件预取消融\n(单向 W=2048, K=16, 实发 eth0 → mercury)", fontsize=10.8, fontweight="bold", pad=10)
    ax1.set_xlim(0, max(meds) * 1.42)

    # Highlight MRV-267 NC reference (18.60 Mpps) in clean top margin
    ax1.axvline(18.60, color="#64748b", linestyle=":", linewidth=1.3, zorder=2)
    ax1.text(19.2, -0.60, "MRV-267 NC 基线 18.6M", fontsize=8.5, color="#475569", va="center", fontweight="bold")

    for i, (m, g, l2) in enumerate(zip(meds, gbpss, l2is)):
        extra = f"l2i={l2:.2f}" if l2 >= 0.05 else "l2i=0"
        ax1.text(
            m + hi_err[i] + 0.6,
            i,
            f"{m:.2f}M ({g:.1f}G, {extra})",
            va="center",
            fontsize=8.6,
            fontweight="bold" if i in (6, 7, 8) else "normal",
            color="#1d4ed8" if i == 6 else ("#c2410c" if i in (7, 8) else "#1e293b"),
        )

    # ── Panel (b): Zero-compromise closed-loop W=1..512 (sf1c) ───────────────────
    ws = [1, 16, 64, 256, 512]
    series = [
        ("nc_u1",       "NC u1 (K=16)",         "#64748b", "s", "--"),
        ("nc_u4",       "NC 静态 u4 (K=16)",    "#60a5fa", "^", "-."),
        ("nc_adapt_u4", "NC 自适应 u4 (K=16)",  "#1d4ed8", "o", "-"),
        ("wb_ldar",     "Normal-WB + ldar",     "#ea580c", "D", "-"),
    ]
    for key, lbl, col, mk, ls in series:
        xs, y_p99 = [], []
        for w in ws:
            rs = by[f"cl_sf1c_w{w}_{key}"]
            xs.append(statistics.median(r["mpps"] for r in rs))
            y_p99.append(statistics.median(r["p99_ns"] for r in rs) / 1000.0)
        lw = 2.4 if key in ("nc_adapt_u4", "wb_ldar") else 1.5
        ax2.plot(xs, y_p99, color=col, marker=mk, linestyle=ls, linewidth=lw, markersize=6.2, label=lbl, zorder=4 if key == "nc_adapt_u4" else 3)

        if key == "nc_adapt_u4":
            offsets = {1: (0.7, 0.8), 16: (0.4, -1.5), 64: (-0.8, -1.6), 256: (-3.9, 0.2), 512: (-3.9, -0.2)}
            for w, xv, yv in zip(ws, xs, y_p99):
                dx, dy = offsets[w]
                ax2.annotate(f"W={w}", (xv, yv), xytext=(xv + dx, yv + dy), fontsize=8.2, color="#1d4ed8", fontweight="bold")
        if key == "wb_ldar":
            wb_off = {64: (0.55, -0.35), 256: (0.55, -0.25), 512: (0.55, -0.35)}
            for w, xv, yv in zip(ws, xs, y_p99):
                if w in wb_off:
                    dx, dy = wb_off[w]
                    ax2.annotate(f"WB W={w}\n({yv:.1f}µs)", (xv, yv), xytext=(xv + dx, yv + dy), fontsize=7.9, color="#c2410c", fontweight="bold")

    ax2.set_xlim(0, 32.5)
    ax2.set_ylim(0, 29.8)
    ax2.set_xlabel("闭环实测吞吐 (Mpps，sf1c 单核单流，H=1)", fontsize=10)
    ax2.set_ylabel("闭环 p99 尾延迟 (µs，越低越好)", fontsize=10)
    ax2.set_title("(b) 单核闭环 W=1..512 吞吐–尾延迟帕累托\n(空载零探空税 + 高窗无 WB 尾部抖动)", fontsize=10.8, fontweight="bold", pad=10)
    ax2.legend(loc="upper left", fontsize=8.8, frameon=True, framealpha=0.95)

    w1_u1k1 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_w1_nc_u1_k1"])
    w1_u1   = statistics.median(r["p50_ns"] for r in by["cl_sf1c_w1_nc_u1"])
    w1_u4   = statistics.median(r["p50_ns"] for r in by["cl_sf1c_w1_nc_u4"])
    w1_ad   = statistics.median(r["p50_ns"] for r in by["cl_sf1c_w1_nc_adapt_u4"])
    w1_wb   = statistics.median(r["p50_ns"] for r in by["cl_sf1c_w1_wb_ldar"])
    box_txt = (
        "空载 W=1 中位 RTT (p50)\n"
        f"· NC u1 (K=1):   {w1_u1k1:.0f} ns\n"
        f"· NC 自适应 u4:  {w1_ad:.0f} ns (零税)\n"
        f"· Normal-WB:     {w1_wb:.0f} ns\n"
        f"· NC 静态 u4:    {w1_u4:.0f} ns\n"
        f"· NC u1 (K=16):  {w1_u1:.0f} ns (+{w1_u1 - w1_u1k1:.0f} ns)"
    )
    ax2.text(
        0.03,
        0.58,
        box_txt,
        transform=ax2.transAxes,
        fontsize=8.2,
        va="top",
        bbox=dict(boxstyle="round,pad=0.45", facecolor="#f8fafc", edgecolor="#cbd5e1", alpha=0.95),
    )

    out = mrvplot.save(fig, "mrv-272-sf1c-prefetch")
    print(f"saved {out}")


if __name__ == "__main__":
    main()
