#!/usr/bin/env python3
"""MRV-275 Figure 2: 256 B multi-line (len=252) head-to-head + 4-core scaling.

Panel (a): 256 B sf1c oneway W=1024 & mf4c 4-core throughput comparison
           (nc-strb-vec4 vs lmt-hybrid vs l1copy-vec4, batch B=1/16/64), n=3 median + range.
Panel (b): 256 B sf1c closed-loop W=1, 64, 256 throughput vs p99 latency Pareto + W=1 inset.

Reads raw logs/mrv275-2026-11-29/runs.jsonl and writes docs/figures/mrv-275-256b-head2head.{png,svg}.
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

RUNS = ROOT / "logs/mrv275-2026-11-29/runs.jsonl"


def load_grouped():
    by = {}
    with RUNS.open() as f:
        for line in f:
            if line.strip():
                r = json.loads(line)
                assert r["verified"], f"unverified record: {r['exp']}"
                by.setdefault(r["exp"], []).append(r)
    return by


def med_minmax(recs, fn):
    vals = [fn(r) for r in recs]
    return statistics.median(vals), min(vals), max(vals)


def main():
    by = load_grouped()

    fig, (ax1, ax2) = plt.subplots(
        1, 2, figsize=(14.8, 5.7), gridspec_kw={"width_ratios": [1.22, 1.0]}
    )

    # ── Panel (a): 256 B sf1c & mf4c oneway W=1024 ─────────────────────────────
    bars_spec = [
        ("ow_mf4c_256_ncstrb_vec4_b64",    "4核 mf4c · NC strb + vec4 (B=64)",   "#1d4ed8"),
        ("ow_mf4c_256_lmt_hybrid_k16",     "4核 mf4c · LMT-Hybrid (K=16)",       "#ea580c"),
        ("ow_mf4c_256_l1copy_vec4_b64",    "4核 mf4c · l1copy + vec4 (B=64)",    "#64748b"),
        ("ow_sf1c_256_ncstrb_vec4_a4_b64", "1核 sf1c · NC strb + vec4 (B=64)",   "#0f766e"),
        ("ow_sf1c_256_ncstrb_vec4_a4_b16", "1核 sf1c · NC strb + vec4 (B=16)",   "#14b8a6"),
        ("ow_sf1c_256_ncstrb_vec4_a4_b1",  "1核 sf1c · NC strb + vec4 (B=1)",    "#5eead4"),
        ("ow_sf1c_256_lmt_hybrid_k16",     "1核 sf1c · LMT-Hybrid (K=16)",       "#f97316"),
        ("ow_sf1c_256_lmt_hybrid_k1",      "1核 sf1c · LMT-Hybrid (K=1)",        "#fdba74"),
        ("ow_sf1c_256_l1copy_vec4_b64",    "1核 sf1c · l1copy + vec4 (B=64)",    "#94a3b8"),
    ]
    y = np.arange(len(bars_spec))
    meds, lo_err, hi_err, colors, labels, wgbps, exls = [], [], [], [], [], [], []
    for exp, lbl, col in bars_spec:
        rs = by[exp]
        m, lo, hi = med_minmax(rs, lambda r: r["mpps"])
        wg = statistics.median(r["wire_gbps"] for r in rs)
        ex = statistics.median(r["exlmn_per_pkt"] for r in rs)
        meds.append(m)
        lo_err.append(m - lo)
        hi_err.append(hi - m)
        colors.append(col)
        labels.append(lbl)
        wgbps.append(wg)
        exls.append(ex)

    ax1.barh(y, meds, height=0.64, color=colors, edgecolor="#1e293b", linewidth=0.6, zorder=3)
    ax1.errorbar(
        meds, y, xerr=[lo_err, hi_err], fmt="none",
        ecolor="#0f172a", elinewidth=1.2, capsize=3, zorder=4
    )
    ax1.axhline(2.5, color="#cbd5e1", linestyle="--", linewidth=1.1, zorder=2)
    ax1.set_yticks(y)
    ax1.set_yticklabels(labels, fontsize=9.2)
    ax1.set_ylim(len(bars_spec) - 0.35, -0.75)
    ax1.set_xlabel("实测发包吞吐 (Mpps，256 B 线速帧，n=3 中位数 ± 极差)", fontsize=10)
    ax1.set_title(
        "(a) 256 B 多行帧单核 / 4 核满载吞吐对决\n(单向 W=1024，批 SFENCE 隔离 line 3，实发 eth0 → mercury)",
        fontsize=10.6, fontweight="bold", pad=10,
    )
    ax1.set_xlim(0, max(meds) * 1.48)

    for i, (m, wg, ex) in enumerate(zip(meds, wgbps, exls)):
        tag = f" {m:.2f}M ({wg:.1f}Gw, EXL={ex:.2f})"
        ax1.text(
            m + max(hi_err[i], 0.2) + 0.35, y[i], tag,
            va="center", ha="left", fontsize=8.3,
            fontweight="bold" if i in (0, 3, 6, 8) else "normal",
            color="#0f172a",
        )

    # ── Panel (b): 256 B sf1c closed-loop W=1, 64, 256 Pareto ──────────────────
    ws = [1, 64, 256]
    series = [
        ("ncstrb_vec4", "NC strb + vec4 (4 标量读, B=64)", "#0f766e", "o", "-"),
        ("lmt_hybrid",  "LMT-Hybrid (42B IMM+SG1, K=16)",   "#ea580c", "s", "--"),
        ("l1copy_vec4", "l1copy + vec4 (256B 全拷, B=64)",  "#64748b", "^", "-."),
    ]
    max_x, max_y = 0.0, 0.0
    for key, lbl, col, mk, ls in series:
        xs, ys = [], []
        for w in ws:
            rs = by[f"cl_sf1c_256_w{w}_{key}"]
            xs.append(statistics.median(r["mpps"] for r in rs))
            ys.append(statistics.median(r["p99_ns"] for r in rs) / 1000.0)
        max_x = max(max_x, max(xs))
        max_y = max(max_y, max(ys))
        ax2.plot(xs, ys, label=lbl, color=col, marker=mk, linestyle=ls, linewidth=2.1, markersize=6.8, zorder=4)
        for w, xv, yv in zip(ws, xs, ys):
            if w in (64, 256):
                if key == "ncstrb_vec4":
                    dx, dy = (-2.3, 1.4) if w == 64 else (-1.8, 1.5)
                elif key == "lmt_hybrid":
                    dx, dy = (0.45, -1.0) if w == 64 else (0.45, 0.6)
                else:
                    dx, dy = (0.45, 0.5) if w == 64 else (-2.9, -1.4)
                ax2.annotate(
                    f"W={w}", (xv, yv), xytext=(xv + dx, yv + dy),
                    fontsize=8.0, color=col, fontweight="bold",
                )

    ax2.set_xlim(0, max_x * 1.18)
    ax2.set_ylim(0, max_y * 1.28)
    ax2.set_xlabel("闭环实测吞吐 (Mpps，sf1c 单核单流，H=1)", fontsize=10)
    ax2.set_ylabel("闭环 p99 尾延迟 (µs，越低越好)", fontsize=10)
    ax2.set_title(
        "(b) 256 B 单核闭环 W=1, 64, 256 吞吐–尾延迟帕累托\n(免核内 256 B 拷贝的吞吐与尾延迟优势)",
        fontsize=10.6, fontweight="bold", pad=10,
    )
    ax2.legend(loc="upper left", fontsize=8.4, frameon=True, framealpha=0.95)

    w1_nc_50 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_256_w1_ncstrb_vec4"])
    w1_nc_99 = statistics.median(r["p99_ns"] for r in by["cl_sf1c_256_w1_ncstrb_vec4"])
    w1_hy_50 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_256_w1_lmt_hybrid"])
    w1_hy_99 = statistics.median(r["p99_ns"] for r in by["cl_sf1c_256_w1_lmt_hybrid"])
    w1_l1_50 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_256_w1_l1copy_vec4"])
    w1_l1_99 = statistics.median(r["p99_ns"] for r in by["cl_sf1c_256_w1_l1copy_vec4"])
    box_txt = (
        "256 B W=1 空载 RTT (p50 / p99):\n"
        f"• NC strb vec4 : {w1_nc_50:.1f} / {w1_nc_99:.1f} ns\n"
        f"• LMT-Hybrid   : {w1_hy_50:.1f} / {w1_hy_99:.1f} ns\n"
        f"• l1copy vec4  : {w1_l1_50:.1f} / {w1_l1_99:.1f} ns"
    )
    ax2.text(
        0.97, 0.96, box_txt, transform=ax2.transAxes,
        ha="right", va="top", fontsize=8.2,
        bbox=dict(boxstyle="round,pad=0.45", facecolor="#f8fafc", edgecolor="#94a3b8", linewidth=1.0),
    )

    out = mrvplot.save(fig, "mrv-275-256b-head2head")
    print(f"saved {out}")


if __name__ == "__main__":
    main()
