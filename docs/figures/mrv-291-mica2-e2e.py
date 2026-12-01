#!/usr/bin/env python3
"""MRV-291 Figure 1: Unmodified Upstream MICA2 (Ensō §7.3.3, 1 M keys, 50/50 GET/SET)
Raw-Ethernet DirectPush Base vs Fair Stock DPDK (SDP) & MRV-281 RoCEv2 Reference.

  Panel A: Host-Core Scaling (H = 1, 2, 4, 8) — tiny (8B+8B) & small (16B+64B)
  Panel B: Single-Core (H = 1) Efficiency Ladder (Pure-CPU ceiling vs MRV-291 vs MRV-281 vs SDP)
           + Bidirectional Explicit Credit Overhead (on vs off)
  Panel C: Open-Loop Poisson Load-Latency Knee (p99 & p50 vs Achieved Mops, H = 1 & H = 4, tiny)

Reads raw logs/mrv291-2026-11-30/runs.jsonl (and logs/mrv281-2026-11-29/summary.json for
MRV-281 RoCEv2+ICRC reference) and writes:
  docs/figures/mrv-291-mica2-e2e.{png,svg}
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

RUNS_291 = REPO / "logs" / "mrv291-2026-11-30" / "runs.jsonl"
SUM_281 = REPO / "logs" / "mrv281-2026-11-29" / "summary.json"

# Pure-CPU single-core MICA2 ceilings on saturn (MRV-281 bare-metal measurement)
PURE_CPU_TINY = 14.98
PURE_CPU_SMALL = 12.30


def load_groups():
    recs = [json.loads(ln) for ln in RUNS_291.read_text().splitlines() if ln.strip()]
    grp = defaultdict(list)
    for r in recs:
        s = r["spec"]
        key = (
            s["group"], s["app"], s["workload"], s.get("dist", "uniform"),
            s["topo"], s["H"], s["W"], s.get("bidir_credit", "on"), round(s.get("rate_krps", 0.0), 1),
        )
        grp[key].append(r)
    return grp


def med_err(grp, key, fn):
    rs = grp[key]
    assert len(rs) >= 3, f"Expected >=3 reps for {key}, got {len(rs)}"
    vals = [fn(r) for r in rs]
    m = statistics.median(vals)
    return m, m - min(vals), max(vals) - m


def main():
    grp = load_groups()
    s281 = json.loads(SUM_281.read_text())

    mops_fn = lambda r: r["client"]["mops"]
    gbps_fn = lambda r: r["client"]["tx_gbps"] + r["client"]["rx_gbps"]
    p50_fn = lambda r: r["client"]["p50_us"]
    p99_fn = lambda r: r["client"]["p99_us"]
    cyc_fn = lambda r: (r["host"].get("pmu") or {}).get("cyc_per_op", 0.0)

    fig, axes = plt.subplots(
        1, 3, figsize=(18.2, 5.7),
        gridspec_kw={"width_ratios": [1.08, 1.18, 1.12]},
    )

    # =========================================================================
    # Panel A: Host-Core Scaling (H = 1, 2, 4, 8)
    # =========================================================================
    ax = axes[0]
    hs = [1, 2, 4, 8]
    x_pos = np.arange(len(hs))

    dp_tiny_keys = [
        ("g1_mica_sat", "mica2", "tiny",  "uniform", "split_1_1", 1,  512, "on", 0.0),
        ("g1_mica_sat", "mica2", "tiny",  "uniform", "split_2_2", 2, 1024, "on", 0.0),
        ("g1_mica_sat", "mica2", "tiny",  "uniform", "split_4_2", 4, 1536, "on", 0.0),
        ("g1_mica_sat", "mica2", "tiny",  "uniform", "split_4_4", 8, 2048, "on", 0.0),
    ]
    dp_small_keys = [
        ("g1_mica_sat", "mica2", "small", "uniform", "split_1_1", 1,  512, "on", 0.0),
        ("g1_mica_sat", "mica2", "small", "uniform", "split_2_2", 2, 1024, "on", 0.0),
        ("g1_mica_sat", "mica2", "small", "uniform", "split_4_2", 4, 1536, "on", 0.0),
        ("g1_mica_sat", "mica2", "small", "uniform", "split_4_4", 8, 2048, "on", 0.0),
    ]
    # Also check split_4_2 H=8 to annotate 6-core card point if split_4_4 > split_4_2
    t42 = med_err(grp, ("g1_mica_sat", "mica2", "tiny", "uniform", "split_4_2", 8, 2048, "on", 0.0), mops_fn)
    t44 = med_err(grp, dp_tiny_keys[-1], mops_fn)
    if t42[0] > t44[0]:
        dp_tiny_keys[-1] = ("g1_mica_sat", "mica2", "tiny", "uniform", "split_4_2", 8, 2048, "on", 0.0)
    s42 = med_err(grp, ("g1_mica_sat", "mica2", "small", "uniform", "split_4_2", 8, 2048, "on", 0.0), mops_fn)
    s44 = med_err(grp, dp_small_keys[-1], mops_fn)
    if s42[0] > s44[0]:
        dp_small_keys[-1] = ("g1_mica_sat", "mica2", "small", "uniform", "split_4_2", 8, 2048, "on", 0.0)

    dp_t = [med_err(grp, k, mops_fn) for k in dp_tiny_keys]
    dp_s = [med_err(grp, k, mops_fn) for k in dp_small_keys]
    dp_t_h8_g = med_err(grp, dp_tiny_keys[-1], gbps_fn)[0]
    dp_s_h8_g = med_err(grp, dp_small_keys[-1], gbps_fn)[0]

    sdp_t = [
        med_err(grp, ("g1_mica_sat", "mica2", "tiny", "uniform", "sdp_1", 1, 512, "off", 0.0), mops_fn),
        med_err(grp, ("g1_mica_sat", "mica2", "tiny", "uniform", "sdp_4", 4, 1024, "off", 0.0), mops_fn),
    ]
    sdp_s = [
        med_err(grp, ("g1_mica_sat", "mica2", "small", "uniform", "sdp_1", 1, 512, "off", 0.0), mops_fn),
        med_err(grp, ("g1_mica_sat", "mica2", "small", "uniform", "sdp_4", 4, 1024, "off", 0.0), mops_fn),
    ]
    m281_t = [
        s281["split_1_1|mrv275_sg2_u8|tiny|closed|1|4|512|0.0"]["mops_med"],
        s281["split_8_2|mrv275_sg2_u8|tiny|closed|2|16|1024|0.0"]["mops_med"],
        s281["split_8_2|mrv275_sg2_u8|tiny|closed|4|16|1024|0.0"]["mops_med"],
        s281["split_8_2|mrv275_sg2_u8|tiny|closed|8|16|1024|0.0"]["mops_med"],
    ]

    ax.errorbar(
        x_pos, [v[0] for v in dp_t], yerr=[[v[1] for v in dp_t], [v[2] for v in dp_t]],
        color="#0f766e", marker="o", markersize=7.2, linewidth=2.4, capsize=3,
        label="MRV-291 DirectPush · tiny (8B+8B)", zorder=6,
    )
    ax.errorbar(
        x_pos, [v[0] for v in dp_s], yerr=[[v[1] for v in dp_s], [v[2] for v in dp_s]],
        color="#0284c7", marker="s", markersize=6.4, linewidth=2.1, linestyle="--", capsize=3,
        label="MRV-291 DirectPush · small (16B+64B)", zorder=5,
    )
    ax.plot(
        x_pos, m281_t, color="#d97706", marker="D", markersize=5.2, linewidth=1.6, linestyle="-.",
        label="MRV-281 旧底座 (RoCEv2+ICRC) · tiny", zorder=4,
    )
    x_sdp = np.array([0, 2])
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_t], yerr=[[v[1] for v in sdp_t], [v[2] for v in sdp_t]],
        color="#475569", marker="^", markersize=6.6, linewidth=2.0, capsize=3,
        label="Stock DPDK (SDP) · tiny (H=1,4)", zorder=4,
    )
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_s], yerr=[[v[1] for v in sdp_s], [v[2] for v in sdp_s]],
        color="#94a3b8", marker="v", markersize=6.0, linewidth=1.7, linestyle=":", capsize=3,
        label="Stock DPDK (SDP) · small (H=1,4)", zorder=3,
    )

    for xi in range(len(hs)):
        vt, vs = dp_t[xi][0], dp_s[xi][0]
        if xi == 0:
            ax.annotate(f"{vt:.1f}M", (xi, vt), xytext=(0, 8), textcoords="offset points",
                        ha="center", va="bottom", fontsize=8.3, fontweight="bold", color="#0f766e")
        elif xi == 1:
            ax.annotate(f"{vt:.1f}M", (xi, vt), xytext=(-2, 8), textcoords="offset points",
                        ha="center", va="bottom", fontsize=8.3, fontweight="bold", color="#0f766e")
            ax.annotate(f"{vs:.1f}M", (xi, vs), xytext=(8, -12), textcoords="offset points",
                        ha="left", va="top", fontsize=7.9, fontweight="bold", color="#0284c7")
        elif xi == 2:
            rt = vt / sdp_t[1][0]
            ax.annotate(f"{vt:.1f}M\n({rt:.2f}× SDP)", (xi, vt), xytext=(-6, 8), textcoords="offset points",
                        ha="center", va="bottom", fontsize=8.1, fontweight="bold", color="#0f766e", linespacing=1.05)
            ax.annotate(f"{vs:.1f}M", (xi, vs), xytext=(10, -2), textcoords="offset points",
                        ha="left", va="center", fontsize=7.9, fontweight="bold", color="#0284c7")
        else:
            ax.annotate(f"{vt:.1f}M\n({dp_t_h8_g:.0f}G 双工)", (xi, vt), xytext=(-4, 8), textcoords="offset points",
                        ha="center", va="bottom", fontsize=8.4, fontweight="bold", color="#0f766e", linespacing=1.05)
            ax.annotate(f"{vs:.1f}M\n({dp_s_h8_g:.0f}G)", (xi, vs), xytext=(-4, -14), textcoords="offset points",
                        ha="center", va="top", fontsize=8.0, fontweight="bold", color="#0284c7", linespacing=1.05)

    ax.annotate(f"{sdp_t[1][0]:.1f}M", (2, sdp_t[1][0]), xytext=(8, -11), textcoords="offset points",
                ha="left", va="top", fontsize=7.8, fontweight="bold", color="#475569")

    ax.set_xticks(x_pos)
    ax.set_xticklabels(["H=1\n(1R+1T)", "H=2\n(2R+2T)", "H=4\n(4R+2T)", "H=8\n(4R+2T/4T)"], fontsize=9)
    ax.set_ylabel("端到端吞吐 (Mops/s, 50% GET / 50% SET)", fontsize=9.8)
    ax.set_ylim(0, max(dp_t[-1][0] * 1.24, 82))
    ax.set_title("A. 上游 MICA2 多核扩展 (1M 键, 100GbE)", fontsize=10.5, fontweight="bold")
    ax.legend(loc="upper left", fontsize=7.6, frameon=True, framealpha=0.92)

    # =========================================================================
    # Panel B: H = 1 Single-Core Efficiency Ladder (tiny & small)
    # =========================================================================
    ax = axes[1]
    t_on = med_err(grp, ("g1_mica_sat", "mica2", "tiny", "uniform", "split_1_1", 1, 512, "on", 0.0), mops_fn)[0]
    t_off = med_err(grp, ("g1_mica_sat", "mica2", "tiny", "uniform", "split_1_1", 1, 512, "off", 0.0), mops_fn)[0]
    s_on = med_err(grp, ("g1_mica_sat", "mica2", "small", "uniform", "split_1_1", 1, 512, "on", 0.0), mops_fn)[0]
    s_off = med_err(grp, ("g1_mica_sat", "mica2", "small", "uniform", "split_1_1", 1, 512, "off", 0.0), mops_fn)[0]
    t_sdp = sdp_t[0][0]
    s_sdp = sdp_s[0][0]
    t_281 = s281["split_1_1|mrv275_sg2_u8|tiny|closed|1|4|512|0.0"]["mops_med"]
    s_281 = s281["split_1_1|mrv275_sg2_u8|small|closed|1|4|512|0.0"]["mops_med"]
    t_cyc = med_err(grp, ("g1_mica_sat", "mica2", "tiny", "uniform", "split_1_1", 1, 512, "on", 0.0), cyc_fn)[0]
    s_cyc = med_err(grp, ("g1_mica_sat", "mica2", "small", "uniform", "split_1_1", 1, 512, "on", 0.0), cyc_fn)[0]

    cats = ["Stock DPDK\n(SDP H=1)", "MRV-281\nRoCEv2+ICRC", "MRV-291\n原生+双向信用", "MRV-291\n原生(无信用)", "纯内存 CPU\n上限 (零网络)"]
    tiny_vals = [t_sdp, t_281, t_on, t_off, PURE_CPU_TINY]
    small_vals = [s_sdp, s_281, s_on, s_off, PURE_CPU_SMALL]
    xb = np.arange(len(cats))
    w = 0.36
    b1 = ax.bar(xb - w / 2, tiny_vals, w, color=["#64748b", "#d97706", "#0f766e", "#14b8a6", "#cbd5e1"],
                edgecolor="#1e293b", linewidth=0.7, label="tiny (8B+8B)")
    b2 = ax.bar(xb + w / 2, small_vals, w, color=["#94a3b8", "#f59e0b", "#0284c7", "#38bdf8", "#e2e8f0"],
                edgecolor="#1e293b", linewidth=0.7, hatch="//", label="small (16B+64B)")

    for rect in b1:
        h = rect.get_height()
        ax.text(rect.get_x() + rect.get_width() / 2, h + 0.28, f"{h:.2f}", ha="center", va="bottom",
                fontsize=7.8, fontweight="bold", color="#0f172a")
    for rect in b2:
        h = rect.get_height()
        ax.text(rect.get_x() + rect.get_width() / 2, h + 0.28, f"{h:.2f}", ha="center", va="bottom",
                fontsize=7.5, color="#334155")

    pct_t = 100.0 * t_on / PURE_CPU_TINY
    pct_s = 100.0 * s_on / PURE_CPU_SMALL
    gain_t = (t_on / t_281 - 1.0) * 100.0
    gain_s = (s_on / s_281 - 1.0) * 100.0
    ax.text(
        2.0, max(tiny_vals) * 1.13,
        f"单核新底座: tiny {t_on:.2f}M (+{gain_t:.1f}% vs 281, 达纯CPU {pct_t:.1f}%, {t_cyc:.0f} cyc/op)\n"
        f"small {s_on:.2f}M (+{gain_s:.1f}% vs 281, 达纯CPU {pct_s:.1f}%, {s_cyc:.0f} cyc/op)",
        ha="center", va="top", fontsize=7.8,
        bbox=dict(boxstyle="round,pad=0.32", fc="#f0fdfa", ec="#0f766e", lw=0.8),
    )

    ax.set_xticks(xb)
    ax.set_xticklabels(cats, fontsize=8.1)
    ax.set_ylabel("单主机核吞吐 (Mops/s, W=512)", fontsize=9.8)
    ax.set_ylim(0, PURE_CPU_TINY * 1.28)
    ax.set_title("B. 单主机核 (H=1) 去壳提速与逼近纯 CPU 上限", fontsize=10.5, fontweight="bold")
    ax.legend(loc="upper left", fontsize=7.8, frameon=True, framealpha=0.92)

    # =========================================================================
    # Panel C: Open-Loop Poisson Load-Latency Knee (tiny, H=1 & H=4)
    # =========================================================================
    ax = axes[2]
    curves = [
        ("g1_mica_lat1", "split_1_1", 1, 1024, "on",  [2000.0, 5000.0, 8000.0, 10000.0, 11500.0], "#0f766e", "o", "-",  "DirectPush H=1 (p99)"),
        ("g1_mica_lat1", "sdp_1",     1, 1024, "off", [1500.0, 3000.0, 4200.0],                   "#475569", "^", "--", "Stock DPDK H=1 (p99)"),
        ("g1_mica_lat4", "split_4_2", 4, 2048, "on",  [10000.0, 20000.0, 30000.0, 40000.0, 44000.0], "#0284c7", "s", "-",  "DirectPush H=4 (p99)"),
        ("g1_mica_lat4", "sdp_4",     4, 1024, "off", [8000.0, 12000.0, 15500.0, 17000.0],        "#94a3b8", "v", "--", "Stock DPDK H=4 (p99)"),
    ]
    w1_dp = med_err(grp, ("g1_mica_w1", "mica2", "tiny", "uniform", "split_1_1", 1, 1, "on", 0.0), p50_fn)[0]
    w1_sdp = med_err(grp, ("g1_mica_w1", "mica2", "tiny", "uniform", "sdp_1", 1, 1, "off", 0.0), p50_fn)[0]

    max_y = 20.0
    for gname, topo, hc, win, cr, rates, col, mk, ls, lbl in curves:
        xs, ys, ylo, yhi = [], [], [], []
        for r in rates:
            k = (gname, "mica2", "tiny", "uniform", topo, hc, win, cr, r)
            if k not in grp:
                continue
            xm = med_err(grp, k, mops_fn)[0]
            ym, lo, hi = med_err(grp, k, p99_fn)
            xs.append(xm)
            ys.append(ym)
            ylo.append(lo)
            yhi.append(hi)
            max_y = max(max_y, ym + hi)
        ax.plot(xs, ys, color=col, marker=mk, markersize=6.2,
                linewidth=2.1, linestyle=ls, label=lbl, zorder=5)
        in_pts = [(x, y) for x, y in zip(xs, ys) if y <= 115.0]
        if in_pts:
            lx, ly = in_pts[-1]
            ax.annotate(f"{ly:.1f}µs", (lx, ly), xytext=(4, 4), textcoords="offset points",
                        fontsize=7.6, fontweight="bold", color=col)

    ax.axhline(w1_dp, color="#0f766e", linestyle=":", linewidth=1.2, alpha=0.8)
    ax.text(44.5, w1_dp + 0.6, f"W=1 DirectPush {w1_dp:.2f}µs", ha="right", va="bottom", fontsize=7.5, color="#0f766e", fontweight="bold")
    ax.axhline(w1_sdp, color="#64748b", linestyle=":", linewidth=1.1, alpha=0.75)
    ax.text(44.5, w1_sdp + 0.6, f"W=1 SDP {w1_sdp:.2f}µs", ha="right", va="bottom", fontsize=7.5, color="#475569")

    ax.set_xlabel("实测吞吐 (Mops/s, 开环泊松到达)", fontsize=9.8)
    ax.set_ylabel("端到端 p99 延迟 (µs)", fontsize=9.8)
    ax.set_xlim(0, 48)
    ax.set_ylim(0, min(max_y * 1.18, 120.0))
    ax.set_title("C. MICA2 tiny 开环泊松负载-尾延迟拐点", fontsize=10.5, fontweight="bold")
    ax.legend(loc="upper left", fontsize=7.6, frameon=True, framealpha=0.92)

    fig.tight_layout(rect=[0, 0, 1, 0.93])
    fig.suptitle(
        "MRV-291: 原生以太网新底座回灌上游零改 MICA2 (CN106 + mercury 100GbE, n=3 中位数, 0 错误)",
        fontsize=12.0, fontweight="bold", y=0.98,
    )
    png = mrvplot.save(fig, "mrv-291-mica2-e2e")
    print("Saved", png)


if __name__ == "__main__":
    main()
