#!/usr/bin/env python3
"""MRV-280 Hardware & Four-Domain PMU Attribution Figure:
  Panel A: Three-stage active utilization (Card RX_act% / Host% / Card TX_act%) & Host hBusy (Cached vs SYN Flood)
  Panel B: Dedicated 1-TX core (split_8_1 H=8) ARM64 cycles/pkt (compute vs backend stall) & TAD EXLMN / L2D inval
  Panel C: W=1 unloaded latency (p50 / p99) across DirectPush vs SDP (Cached & SYN Flood)

Reads raw logs/mrv280-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-280-bottleneck-pmu.{png,svg}
"""
import json, pathlib, statistics, sys
from collections import defaultdict

import matplotlib.pyplot as plt
import numpy as np

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
import mrvplot  # noqa: E402,F401

RUNS = REPO / "logs" / "mrv280-2026-11-29" / "runs.jsonl"


def load_groups():
    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    grp = defaultdict(list)
    for r in recs:
        key = (
            r["topo"], r["policy"], r["workload"], r["drive_mode"],
            r["host_cores"], r["threads"], r["window"], round(r["rate_krps"], 1),
        )
        grp[key].append(r)
    return grp


def med(grp, key, fn):
    rs = grp[key]
    assert len(rs) == 3, f"Expected 3 reps for {key}, got {len(rs)}"
    return statistics.median([fn(r) for r in rs])


def rx_act(r):
    return r["card"]["rx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["meas_s"], 1e-6)


def tx_act(r):
    return r["card"]["tx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["meas_s"], 1e-6)


def main():
    grp = load_groups()
    fig, axes = plt.subplots(1, 3, figsize=(17.2, 5.2), gridspec_kw={"width_ratios": [1.32, 1.04, 0.90]})

    # =========================================================================
    # Panel A: Three-stage Active Utilization (RX_act% / Host% / TX_act%)
    # =========================================================================
    ax = axes[0]
    cases_a = [
        ("split_1_1\nH=1 Cached", ("split_1_1", "mrv275_sg2_u8", "cached",   "closed", 1,  4,  512, 0.0)),
        ("8RX+1TX\nH=1 Cached",   ("split_8_1", "mrv275_sg2_u8", "cached",   "closed", 1, 16, 1024, 0.0)),
        ("8RX+1TX\nH=1 SYN",      ("split_8_1", "mrv275_sg2_u8", "synflood", "closed", 1, 16, 1024, 0.0)),
        ("8RX+1TX\nH=8 Cached",   ("split_8_1", "mrv275_sg2_u8", "cached",   "closed", 8, 16, 1024, 0.0)),
        ("8RX+1TX\nH=8 wb_lmt",   ("split_8_1", "wb_lmt",        "cached",   "closed", 8, 16, 1024, 0.0)),
        ("8RX+1TX\nH=8 nc_272",   ("split_8_1", "nc_mrv272",     "cached",   "closed", 8, 16, 1024, 0.0)),
        ("8RX+2TX\nH=8 Cached",   ("split_8_2", "mrv275_sg2_u8", "cached",   "closed", 8, 16, 1024, 0.0)),
    ]
    xa = np.arange(len(cases_a))
    w = 0.25
    rx_v = [med(grp, k, rx_act) for _, k in cases_a]
    h_v = [med(grp, k, lambda r: r["host_busy_pct"]) for _, k in cases_a]
    tx_v = [med(grp, k, tx_act) for _, k in cases_a]

    b1 = ax.bar(xa - w, rx_v, width=w, color="#0284c7", edgecolor="#1e293b", lw=0.5, label="卡 RX 核活跃 (RX_act%)", zorder=3)
    b2 = ax.bar(xa,     h_v,  width=w, color="#f59e0b", edgecolor="#1e293b", lw=0.5, label="主机核忙碌 (Host%)", zorder=3)
    b3 = ax.bar(xa + w, tx_v, width=w, color="#0f766e", edgecolor="#1e293b", lw=0.5, label="卡 TX 核活跃 (TX_act%)", zorder=3)

    for bars in (b1, b2, b3):
        for bar in bars:
            val = bar.get_height()
            ax.text(
                bar.get_x() + bar.get_width() / 2.0, val + 1.4, f"{val:.0f}",
                ha="center", va="bottom", fontsize=7.0, color="#0f172a",
                fontweight="bold" if val >= 85 else "normal",
            )

    hb_c = med(grp, cases_a[1][1], lambda r: r["host"]["busy_ns_per_req"])
    hb_s = med(grp, cases_a[2][1], lambda r: r["host"]["busy_ns_per_req"])
    ax.text(
        3.0, 107.5,
        f"H=1 纯主机墙: Cached hBusy={hb_c:.1f} ns (100% 命中) vs SYN={hb_s:.1f} ns (+{hb_s-hb_c:.1f} ns, 99.9% 穿透 L2 LUT)",
        ha="center", va="bottom", fontsize=7.1, fontweight="bold", color="#b45309",
        bbox=dict(boxstyle="round,pad=0.22", facecolor="#fffbeb", edgecolor="#f59e0b", lw=0.8),
    )

    ax.axhline(90, color="#dc2626", linestyle="--", lw=0.9, alpha=0.6)
    ax.set_xticks(xa)
    ax.set_xticklabels([c[0] for c in cases_a], fontsize=7.6)
    ax.set_ylim(0, 134)
    ax.set_ylabel("活跃忙碌占比 (%)", fontsize=9.2)
    ax.set_title("(a) 三级流水线瓶颈归因 (RX / Host / TX)", fontsize=10.2, fontweight="bold", pad=10)
    ax.legend(loc="upper center", ncol=3, fontsize=6.9, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel B: Dedicated 1-TX Core Cycle Breakdown (split_8_1, H=8, Cached)
    # =========================================================================
    ax = axes[1]
    pols_b = [
        ("mrv275_sg2_u8\n(免写回零拷贝)", "mrv275_sg2_u8"),
        ("wb_lmt\n(WB+LMT)",              "wb_lmt"),
        ("nc_mrv272\n(NC+LMT)",           "nc_mrv272"),
    ]
    xb = np.arange(len(pols_b))
    tot_cyc, stall_cyc, active_cyc, insts, l2is = [], [], [], [], []
    for _, pol in pols_b:
        k = ("split_8_1", pol, "cached", "closed", 8, 16, 1024, 0.0)
        c_tot = med(grp, k, lambda r: r["card_group_per_rpc"]["tx"]["cycles"])
        c_st = med(grp, k, lambda r: r["card_group_per_rpc"]["tx"]["stall_backend"])
        ins = med(grp, k, lambda r: r["card_group_per_rpc"]["tx"]["inst"])
        l2i = med(grp, k, lambda r: r["card_group_per_rpc"]["tx"]["l2d_inval_58"])
        tot_cyc.append(c_tot)
        stall_cyc.append(min(c_st, c_tot))
        active_cyc.append(max(c_tot - c_st, 0.0))
        insts.append(ins)
        l2is.append(l2i)

    bw = 0.46
    ax.bar(xb, active_cyc, width=bw, color="#0f766e", edgecolor="#1e293b", lw=0.6, label="有效执行周期 (cycles - stall)", zorder=3)
    ax.bar(xb, stall_cyc, bottom=active_cyc, width=bw, color="#cbd5e1", hatch="///", edgecolor="#475569", lw=0.6, label="后端停顿 (stall_backend)", zorder=3)

    for i in range(len(pols_b)):
        ns_pkt = tot_cyc[i] / 2.0
        ax.text(
            xb[i], tot_cyc[i] + 2.2,
            f"{tot_cyc[i]:.1f} cyc ({ns_pkt:.1f} ns)\ninst={insts[i]:.0f} · L2inv={l2is[i]:.2f}",
            ha="center", va="bottom", fontsize=7.6, fontweight="bold" if i == 0 else "normal",
            color="#0f172a", linespacing=1.1,
        )
        if stall_cyc[i] >= 12:
            ax.text(
                xb[i], active_cyc[i] + stall_cyc[i] / 2.0,
                f"stall\n{stall_cyc[i]:.1f}", ha="center", va="center",
                fontsize=7.3, fontweight="bold", color="#1e293b",
                bbox=dict(boxstyle="round,pad=0.16", facecolor="white", edgecolor="none", alpha=0.88),
            )

    ax.set_xticks(xb)
    ax.set_xticklabels([p[0] for p in pols_b], fontsize=8.3)
    ax.set_ylim(0, max(tot_cyc) * 1.28)
    ax.set_ylabel("单 TX 核每包周期数 (cycles / pkt @ 2.0 GHz)", fontsize=9.2)
    ax.set_title("(b) 专职 1-TX 核 PMU 周期与停顿拆解 (H=8)", fontsize=10.2, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=7.4, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel C: W=1 Unloaded Latency (p50 & p99)
    # =========================================================================
    ax = axes[2]
    w1_cases = [
        ("DirectPush\nsplit_1_1\nCached", ("split_1_1", "mrv275_sg2_u8", "cached",   "closed", 1, 1, 1, 0.0), "#0f766e"),
        ("DirectPush\nsplit_1_1\nSYN",    ("split_1_1", "mrv275_sg2_u8", "synflood", "closed", 1, 1, 1, 0.0), "#14b8a6"),
        ("DirectPush\nsplit_8_1\nCached", ("split_8_1", "mrv275_sg2_u8", "cached",   "closed", 1, 1, 1, 0.0), "#0d9488"),
        ("sdp_fair\n1mixed\nCached",      ("1mixed",    "sdp_fair",      "cached",   "closed", 1, 1, 1, 0.0), "#64748b"),
        ("sdp_fair\n4mixed\nCached",      ("4mixed",    "sdp_fair",      "cached",   "closed", 4, 1, 1, 0.0), "#475569"),
        ("sdp_fair\n4mixed\nSYN",         ("4mixed",    "sdp_fair",      "synflood", "closed", 4, 1, 1, 0.0), "#94a3b8"),
    ]
    xc = np.arange(len(w1_cases))
    p50s = [med(grp, k, lambda r: r["client"]["p50_us"]) for _, k, _ in w1_cases]
    p99s = [med(grp, k, lambda r: r["client"]["p99_us"]) for _, k, _ in w1_cases]
    cols = [c for _, _, c in w1_cases]

    ax.bar(xc - 0.18, p50s, width=0.33, color=cols, edgecolor="#1e293b", lw=0.55, label="W=1 p50", zorder=3)
    ax.bar(xc + 0.18, p99s, width=0.33, color=cols, alpha=0.45, edgecolor="#1e293b", lw=0.55, hatch="..", label="W=1 p99", zorder=3)

    for i in range(len(w1_cases)):
        ax.text(xc[i] - 0.20, p50s[i] + 0.22, f"{p50s[i]:.2f}", ha="center", va="bottom", fontsize=6.5, fontweight="bold", color="#0f172a")
        ax.text(xc[i] + 0.20, p99s[i] + 0.22, f"{p99s[i]:.2f}", ha="center", va="bottom", fontsize=6.4, color="#334155")

    ax.set_xticks(xc)
    ax.set_xticklabels([c[0] for c in w1_cases], fontsize=7.3)
    ax.set_ylim(0, max(p99s) * 1.25)
    ax.set_ylabel("W=1 空载端到端延迟 (µs)", fontsize=9.2)
    ax.set_title("(c) 空载延迟对比 (W=1, T=1, 零批处理税)", fontsize=10.2, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=7.5, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    fig.suptitle(
        "MRV-280: 四域非复用 PMU 瓶颈归因与 W=1 空载延迟验证 (100.0% 采样率 · n=3 中位数)",
        fontsize=11.3, fontweight="bold", y=0.99,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.955])
    png = HERE / "mrv-280-bottleneck-pmu.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-280-bottleneck-pmu.svg")
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
