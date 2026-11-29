#!/usr/bin/env python3
"""MRV-275 Figure 1: 64 B single-variable comparison on unified MT_NORMAL_NC (0x44) base.

Panel (a): sf1c oneway W=2048 throughput ceiling (tail60 zero-writeback scalar 8B u8 + vec4
           vs toggle64 LMT-IMM vs toggle64 in-place 3x NC strb + dsb st + vec4), n=3 median + range.
Panel (b): sf1c closed-loop W=1..512 throughput vs p99 tail-latency Pareto + W=1 idle p50/p99 inset.

Reads raw logs/mrv275-2026-11-29/runs.jsonl and writes docs/figures/mrv-275-64b-vs-lmt.{png,svg}.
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
        1, 2, figsize=(14.8, 5.9), gridspec_kw={"width_ratios": [1.22, 1.0]}
    )

    # ── Panel (a): 64 B sf1c oneway W=2048 ceiling ─────────────────────────────
    bars_spec = [
        ("ow_sf1c_64_tail60_u8_noeth",      "tail60 u8 底座 (无 eth0)",          "#94a3b8"),
        ("ow_sf1c_64_tail60_adapt_u8_b64",  "tail60 adapt-u8 + vec4 (B=64)",     "#1d4ed8"),
        ("ow_sf1c_64_tail60_adapt_u8_b16",  "tail60 adapt-u8 + vec4 (B=16)",     "#3b82f6"),
        ("ow_sf1c_64_tail60_u1_b64",        "tail60 u1 + vec4 (B=64)",           "#60a5fa"),
        ("ow_sf1c_64_tail60_adapt_u8_b1",   "tail60 adapt-u8 + vec4 (B=1)",      "#93c5fd"),
        ("ow_sf1c_64_lmt_imm_k16",          "toggle64 LMT-IMM (K=16)",           "#ea580c"),
        ("ow_sf1c_64_ncstrb_ctrl_u4_b64",   "toggle64 NC strb + vec4 (ctrl,B=64)", "#0f766e"),
        ("ow_sf1c_64_ncstrb_full_b64",      "toggle64 NC strb + vec4 (full,B=64)", "#14b8a6"),
        ("ow_sf1c_64_ncstrb_ctrl_u4_b1",    "toggle64 NC strb + vec4 (ctrl,B=1)",  "#5eead4"),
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
    ax1.set_yticks(y)
    ax1.set_yticklabels(labels, fontsize=9.2)
    ax1.set_ylim(len(bars_spec) - 0.35, -0.95)
    ax1.set_xlabel("实测发包吞吐 (Mpps，64 B 线速帧，n=3 中位数 ± 极差)", fontsize=10)
    ax1.set_title(
        "(a) 64 B 单核单流满载吞吐单变量对照\n(MT_NORMAL_NC 0x44 底座，单向 W=2048，实发 eth0 → mercury)",
        fontsize=10.6, fontweight="bold", pad=10,
    )
    xmax = max(meds) * 1.44
    ax1.set_xlim(0, xmax)

    # Reference line for MRV-272 LMT-IMM champion (37.07 Mpps)
    ax1.axvline(37.07, color="#64748b", linestyle=":", linewidth=1.3, zorder=2)
    ax1.text(38.0, -0.58, "MRV-272 LMT-IMM 37.1M", fontsize=8.4, color="#475569", va="center", fontweight="bold")

    for i, (m, wg, ex) in enumerate(zip(meds, wgbps, exls)):
        tag = f" {m:.2f}M ({wg:.1f}Gw, EXL={ex:.2f})"
        ax1.text(
            m + max(hi_err[i], 0.4) + 0.6, y[i], tag,
            va="center", ha="left", fontsize=8.3,
            fontweight="bold" if i in (1, 5, 6) else "normal",
            color="#0f172a",
        )

    # ── Panel (b): 64 B closed-loop W=1..512 Pareto ────────────────────────────
    ws = [1, 16, 64, 256, 512]
    series = [
        ("tail60_vec4", "tail60 adapt-u8 + vec4 (0 写回)", "#1d4ed8", "o", "-"),
        ("lmt_imm",     "toggle64 LMT-IMM (K=16)",         "#ea580c", "s", "--"),
        ("ncstrb_vec4", "toggle64 NC strb + vec4 (B=64)",  "#0f766e", "^", "-."),
    ]
    max_x, max_y = 0.0, 0.0
    for key, lbl, col, mk, ls in series:
        xs, ys = [], []
        for w in ws:
            rs = by[f"cl_sf1c_64_w{w}_{key}"]
            xs.append(statistics.median(r["mpps"] for r in rs))
            ys.append(statistics.median(r["p99_ns"] for r in rs) / 1000.0)
        max_x = max(max_x, max(xs))
        max_y = max(max_y, max(ys))
        ax2.plot(xs, ys, label=lbl, color=col, marker=mk, linestyle=ls, linewidth=2.1, markersize=6.5, zorder=4)
        for w, xv, yv in zip(ws, xs, ys):
            if key == "tail60_vec4":
                if w == 512:
                    ax2.annotate(
                        f"tail60 W=256/512\n({yv:.2f} µs)",
                        (xv, yv), xytext=(xv - 8.6, yv + 2.6),
                        fontsize=8.0, color=col, fontweight="bold",
                        arrowprops=dict(arrowstyle="->", color=col, lw=1.1),
                    )
            elif key == "lmt_imm" and w in (64, 256, 512):
                dx, dy = (0.6, 0.3) if w > 64 else (0.6, 0.5)
                ax2.annotate(f"W={w}", (xv, yv), xytext=(xv + dx, yv + dy), fontsize=7.8, color=col, fontweight="bold")
            elif key == "ncstrb_vec4" and w in (64, 256, 512):
                if w == 64:
                    dx, dy = (-2.8, 1.1)
                elif w == 256:
                    dx, dy = (-4.8, 0.6)
                else:
                    dx, dy = (-4.2, 0.5)
                ax2.annotate(f"W={w}", (xv, yv), xytext=(xv + dx, yv + dy), fontsize=7.8, color=col, fontweight="bold")

    ax2.set_xlim(0, max_x * 1.19)
    ax2.set_ylim(0, max_y * 1.16)
    ax2.set_xlabel("闭环实测吞吐 (Mpps，sf1c 单核单流，H=1)", fontsize=10)
    ax2.set_ylabel("闭环 p99 尾延迟 (µs，越低越好)", fontsize=10)
    ax2.set_title(
        "(b) 64 B 单核闭环 W=1..512 吞吐–尾延迟帕累托\n(空载延迟与饱和吞吐全窗口对照)",
        fontsize=10.6, fontweight="bold", pad=10,
    )
    ax2.legend(loc="upper left", fontsize=8.7, frameon=True, framealpha=0.95)

    w1_t60_50 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_64_w1_tail60_vec4"])
    w1_t60_99 = statistics.median(r["p99_ns"] for r in by["cl_sf1c_64_w1_tail60_vec4"])
    w1_lmt_50 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_64_w1_lmt_imm"])
    w1_lmt_99 = statistics.median(r["p99_ns"] for r in by["cl_sf1c_64_w1_lmt_imm"])
    w1_ncs_50 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_64_w1_ncstrb_vec4"])
    w1_ncs_99 = statistics.median(r["p99_ns"] for r in by["cl_sf1c_64_w1_ncstrb_vec4"])
    w1_full_50 = statistics.median(r["p50_ns"] for r in by["cl_sf1c_64_w1_ncstrb_full"])
    box_txt = (
        "W=1 空载 RTT (p50 / p99):\n"
        f"• tail60 vec4 : {w1_t60_50:.1f} / {w1_t60_99:.1f} ns\n"
        f"• LMT-IMM    : {w1_lmt_50:.1f} / {w1_lmt_99:.1f} ns\n"
        f"• NC strb ctrl: {w1_ncs_50:.1f} / {w1_ncs_99:.1f} ns\n"
        f"• NC strb full: {w1_full_50:.1f} ns (p50)"
    )
    ax2.text(
        0.03, 0.56, box_txt, transform=ax2.transAxes,
        ha="left", va="center", fontsize=8.3,
        bbox=dict(boxstyle="round,pad=0.45", facecolor="#f8fafc", edgecolor="#94a3b8", linewidth=1.0),
    )

    out = mrvplot.save(fig, "mrv-275-64b-vs-lmt")
    print(f"saved {out}")


if __name__ == "__main__":
    main()
