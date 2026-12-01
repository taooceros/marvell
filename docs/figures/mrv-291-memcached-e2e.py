#!/usr/bin/env python3
"""MRV-291 Figure 2: Unmodified Upstream Memcached 1.6.45 (Binary UDP, 65,536 keys)
Raw-Ethernet DirectPush Base vs Fair Stock DPDK (SDP) & MRV-279 RoCEv2 Reference.

  Panel A: Host-Core Scaling (H = 1, 4, 8, 16) across get8 (uniform), rw8 (95/5 uniform & Zipf),
           and get128 (uniform) vs Stock DPDK (H = 1, 4) and MRV-279 RoCEv2+ICRC reference
  Panel B: Apples-to-Apples H = 4 & W = 1 Comparison (Throughput, Host cyc/op, W = 1 RTT floor)
  Panel C: Open-Loop Poisson Load-Latency Knee (get8 uniform, H = 4, DirectPush vs Stock DPDK)

Reads raw logs/mrv291-2026-11-30/runs.jsonl (and logs/mrv279-2026-11-29/summary.json for
MRV-279 RoCEv2+ICRC reference) and writes:
  docs/figures/mrv-291-memcached-e2e.{png,svg}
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
SUM_279 = REPO / "logs" / "mrv279-2026-11-29" / "summary.json"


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
    s279 = json.loads(SUM_279.read_text())

    mops_fn = lambda r: r["client"]["mops"]
    gbps_fn = lambda r: r["client"]["tx_gbps"] + r["client"]["rx_gbps"]
    rx_gbps_fn = lambda r: r["client"]["rx_gbps"]
    p50_fn = lambda r: r["client"]["p50_us"]
    p99_fn = lambda r: r["client"]["p99_us"]
    cyc_fn = lambda r: (r["host"].get("pmu") or {}).get("cyc_per_op", 0.0)

    fig, axes = plt.subplots(
        1, 3, figsize=(18.2, 5.7),
        gridspec_kw={"width_ratios": [1.14, 1.10, 1.12]},
    )

    # =========================================================================
    # Panel A: Memcached 1.6.45 Host-Core Scaling (H = 1, 4, 8, 16)
    # =========================================================================
    ax = axes[0]
    x_pos = np.arange(4)  # H = 1, 4, 8, 16

    g8_keys = [
        ("g2_mc_sat", "mc", "get8", "uniform", "split_1_1",  1,  512, "on", 0.0),
        ("g2_mc_sat", "mc", "get8", "uniform", "split_4_2",  4, 1024, "on", 0.0),
        ("g2_mc_sat", "mc", "get8", "uniform", "split_4_2",  8, 1536, "on", 0.0),
        ("g2_mc_sat", "mc", "get8", "uniform", "split_4_2", 16, 2048, "on", 0.0),
    ]
    g128_keys = [
        ("g2_mc_sat", "mc", "get128", "uniform", "split_1_1",  1,  512, "on", 0.0),
        ("g2_mc_sat", "mc", "get128", "uniform", "split_4_2",  4, 1024, "on", 0.0),
        ("g2_mc_sat", "mc", "get128", "uniform", "split_4_2",  8, 1024, "on", 0.0),
        ("g2_mc_sat", "mc", "get128", "uniform", "split_4_2", 16, 1536, "on", 0.0),
    ]
    rw8_u_keys = [
        ("g2_mc_sat", "mc", "rw8", "uniform", "split_1_1", 1,  512, "on", 0.0),
        ("g2_mc_sat", "mc", "rw8", "uniform", "split_4_2", 4, 1024, "on", 0.0),
        ("g2_mc_sat", "mc", "rw8", "uniform", "split_4_2", 8, 1536, "on", 0.0),
    ]
    rw8_z_keys = [
        ("g2_mc_zipf", "mc", "rw8", "zipf", "split_4_2", 4, 1024, "on", 0.0),
        ("g2_mc_zipf", "mc", "rw8", "zipf", "split_4_2", 8, 1536, "on", 0.0),
    ]

    g8 = [med_err(grp, k, mops_fn) for k in g8_keys]
    g128 = [med_err(grp, k, mops_fn) for k in g128_keys]
    rw8_u = [med_err(grp, k, mops_fn) for k in rw8_u_keys]
    rw8_z = [med_err(grp, k, mops_fn) for k in rw8_z_keys]
    g8_h16_g = med_err(grp, g8_keys[-1], gbps_fn)[0]
    g128_h16_rxg = med_err(grp, g128_keys[-1], rx_gbps_fn)[0]

    sdp_g8 = [
        med_err(grp, ("g2_mc_sat", "mc", "get8", "uniform", "sdp_1", 1, 512, "off", 0.0), mops_fn),
        med_err(grp, ("g2_mc_sat", "mc", "get8", "uniform", "sdp_4", 4, 1024, "off", 0.0), mops_fn),
    ]
    m279_g8_h8 = s279["mc|split_8_1|mrv275_sg2|get8|8|16|1024|True|True"]["mrps_med"]
    m279_g8_h16 = s279["mc|split_8_1|mrv275_sg2|get8|16|16|1024|True|True"]["mrps_med"]

    ax.errorbar(
        x_pos, [v[0] for v in g8], yerr=[[v[1] for v in g8], [v[2] for v in g8]],
        color="#0f766e", marker="o", markersize=7.2, linewidth=2.4, capsize=3,
        label="MRV-291 DirectPush · get8 (uniform)", zorder=6,
    )
    ax.errorbar(
        x_pos, [v[0] for v in g128], yerr=[[v[1] for v in g128], [v[2] for v in g128]],
        color="#0284c7", marker="s", markersize=6.4, linewidth=2.1, linestyle="--", capsize=3,
        label="MRV-291 DirectPush · get128 (uniform)", zorder=5,
    )
    ax.errorbar(
        [0, 1, 2], [v[0] for v in rw8_u], yerr=[[v[1] for v in rw8_u], [v[2] for v in rw8_u]],
        color="#7c3aed", marker="D", markersize=5.6, linewidth=1.8, linestyle="-.", capsize=3,
        label="MRV-291 DirectPush · rw8 95/5 (uniform)", zorder=4,
    )
    ax.errorbar(
        [1, 2], [v[0] for v in rw8_z], yerr=[[v[1] for v in rw8_z], [v[2] for v in rw8_z]],
        color="#dc2626", marker="X", markersize=6.5, linewidth=1.7, linestyle=":", capsize=3,
        label="MRV-291 DirectPush · rw8 Zipf s=0.99 (锁竞争)", zorder=4,
    )
    ax.plot(
        [2, 3], [m279_g8_h8, m279_g8_h16], color="#d97706", marker="P", markersize=6.2,
        linewidth=1.8, linestyle="--", label="MRV-279 旧底座 (RoCEv2+ICRC, 9核卡) · get8", zorder=4,
    )
    ax.errorbar(
        [0, 1], [v[0] for v in sdp_g8], yerr=[[v[1] for v in sdp_g8], [v[2] for v in sdp_g8]],
        color="#475569", marker="^", markersize=6.6, linewidth=1.9, capsize=3,
        label="Stock DPDK (SDP) · get8 (H=1,4)", zorder=3,
    )

    ax.annotate(f"{g8[0][0]:.2f}M", (0, g8[0][0]), xytext=(0, 8), textcoords="offset points",
                ha="center", va="bottom", fontsize=8.0, fontweight="bold", color="#0f766e")
    ax.annotate(f"{g8[1][0]:.1f}M", (1, g8[1][0]), xytext=(-4, 8), textcoords="offset points",
                ha="center", va="bottom", fontsize=8.1, fontweight="bold", color="#0f766e")
    ax.annotate(f"{g8[2][0]:.1f}M", (2, g8[2][0]), xytext=(-6, 8), textcoords="offset points",
                ha="center", va="bottom", fontsize=8.2, fontweight="bold", color="#0f766e")
    gain_279 = (g8[3][0] / m279_g8_h16 - 1.0) * 100.0
    ax.annotate(f"{g8[3][0]:.1f}M (+{gain_279:.1f}% vs 279)\n({g8_h16_g:.0f}G 双工, 仅6核卡)",
                (3, g8[3][0]), xytext=(-8, 8), textcoords="offset points",
                ha="right", va="bottom", fontsize=8.2, fontweight="bold", color="#0f766e", linespacing=1.05)
    ax.annotate(f"{g128[3][0]:.1f}M\n(RX {g128_h16_rxg:.1f}G)", (3, g128[3][0]), xytext=(-8, -14), textcoords="offset points",
                ha="right", va="top", fontsize=7.9, fontweight="bold", color="#0284c7", linespacing=1.05)
    ax.annotate(f"{rw8_z[1][0]:.1f}M\n(Zipf锁)", (2, rw8_z[1][0]), xytext=(6, -4), textcoords="offset points",
                ha="left", va="top", fontsize=7.6, fontweight="bold", color="#dc2626", linespacing=1.05)

    ax.set_xticks(x_pos)
    ax.set_xticklabels(["H=1\n(1R+1T)", "H=4\n(4R+2T)", "H=8\n(4R+2T)", "H=16\n(4R+2T)"], fontsize=9)
    ax.set_ylabel("端到端吞吐 (Mops/s, 65,536 键)", fontsize=9.8)
    ax.set_ylim(0, max(g8[-1][0], g128[-1][0]) * 1.25)
    ax.set_title("A. 上游 Memcached 1.6.45 多核扩展与 Zipf 锁竞争", fontsize=10.5, fontweight="bold")
    ax.legend(loc="upper left", fontsize=7.3, frameon=True, framealpha=0.92)

    # =========================================================================
    # Panel B: Apples-to-Apples H = 4 & W = 1 Comparison (DirectPush vs Stock DPDK)
    # =========================================================================
    ax = axes[1]
    dp_h4_g8 = med_err(grp, ("g2_mc_sat", "mc", "get8", "uniform", "split_4_2", 4, 1024, "on", 0.0), mops_fn)[0]
    sdp_h4_g8 = med_err(grp, ("g2_mc_sat", "mc", "get8", "uniform", "sdp_4", 4, 1024, "off", 0.0), mops_fn)[0]
    dp_h4_rw8 = med_err(grp, ("g2_mc_sat", "mc", "rw8", "uniform", "split_4_2", 4, 1024, "on", 0.0), mops_fn)[0]
    sdp_h4_rw8 = med_err(grp, ("g2_mc_sat", "mc", "rw8", "uniform", "sdp_4", 4, 1024, "off", 0.0), mops_fn)[0]
    dp_h4_g128 = med_err(grp, ("g2_mc_sat", "mc", "get128", "uniform", "split_4_2", 4, 1024, "on", 0.0), mops_fn)[0]
    sdp_h4_g128 = med_err(grp, ("g2_mc_sat", "mc", "get128", "uniform", "sdp_4", 4, 1024, "off", 0.0), mops_fn)[0]

    dp_c_g8 = med_err(grp, ("g2_mc_sat", "mc", "get8", "uniform", "split_4_2", 4, 1024, "on", 0.0), cyc_fn)[0]
    sdp_c_g8 = med_err(grp, ("g2_mc_sat", "mc", "get8", "uniform", "sdp_4", 4, 1024, "off", 0.0), cyc_fn)[0]
    w1_dp_g8 = med_err(grp, ("g2_mc_w1", "mc", "get8", "uniform", "split_1_1", 1, 1, "on", 0.0), p50_fn)[0]
    w1_sdp_g8 = med_err(grp, ("g2_mc_w1", "mc", "get8", "uniform", "sdp_1", 1, 1, "off", 0.0), p50_fn)[0]
    w1_dp_g128 = med_err(grp, ("g2_mc_w1", "mc", "get128", "uniform", "split_1_1", 1, 1, "on", 0.0), p50_fn)[0]
    w1_sdp_g128 = med_err(grp, ("g2_mc_w1", "mc", "get128", "uniform", "sdp_1", 1, 1, "off", 0.0), p50_fn)[0]

    cats = ["get8\n(H=4)", "rw8 95/5\n(H=4)", "get128\n(H=4)"]
    dp_v = [dp_h4_g8, dp_h4_rw8, dp_h4_g128]
    sdp_v = [sdp_h4_g8, sdp_h4_rw8, sdp_h4_g128]
    xb = np.arange(len(cats))
    w = 0.34
    b1 = ax.bar(xb - w / 2, dp_v, w, color="#0f766e", edgecolor="#0f172a", linewidth=0.7, label="MRV-291 DirectPush (4R+2T)")
    b2 = ax.bar(xb + w / 2, sdp_v, w, color="#64748b", edgecolor="#0f172a", linewidth=0.7, label="Stock DPDK SDP (4核)")

    for i in range(len(cats)):
        ratio = dp_v[i] / sdp_v[i]
        ax.text(xb[i] - w / 2, dp_v[i] + 0.35, f"{dp_v[i]:.2f}M\n({ratio:.2f}×)", ha="center", va="bottom",
                fontsize=8.0, fontweight="bold", color="#0f766e", linespacing=1.05)
        ax.text(xb[i] + w / 2, sdp_v[i] + 0.35, f"{sdp_v[i]:.2f}M", ha="center", va="bottom",
                fontsize=8.0, color="#475569")

    ax.text(
        1.0, max(dp_v) * 1.24,
        f"W=1 RTT 下界: get8 {w1_dp_g8:.2f} vs {w1_sdp_g8:.2f}µs ({w1_sdp_g8/w1_dp_g8:.2f}×)\n"
        f"get128 {w1_dp_g128:.2f} vs {w1_sdp_g128:.2f}µs | H=4 cyc/op: {dp_c_g8:.0f} vs {sdp_c_g8:.0f}",
        ha="center", va="top", fontsize=7.8,
        bbox=dict(boxstyle="round,pad=0.32", fc="#f0fdfa", ec="#0f766e", lw=0.8),
    )

    ax.set_xticks(xb)
    ax.set_xticklabels(cats, fontsize=9)
    ax.set_ylabel("同 4 主机核吞吐 (Mops/s, W=1024)", fontsize=9.8)
    ax.set_ylim(0, max(dp_v) * 1.38)
    ax.set_title("B. 同核 (H=4) 公平对照与 W=1 延迟下界", fontsize=10.5, fontweight="bold")
    ax.legend(loc="lower right", fontsize=7.8, frameon=True, framealpha=0.92)

    # =========================================================================
    # Panel C: Open-Loop Poisson Load-Latency Knee (get8 uniform, H = 4)
    # =========================================================================
    ax = axes[2]
    dp_rates = [4000.0, 8000.0, 12000.0, 14000.0]
    sdp_rates = [4000.0, 8000.0, 11000.0, 12500.0]
    max_y = 20.0
    for topo, win, cr, rates, col, mk, ls, lbl_p99, lbl_p50 in [
        ("split_4_2", 1536, "on",  dp_rates,  "#0f766e", "o", "-",  "DirectPush H=4 (p99)", "DirectPush H=4 (p50)"),
        ("sdp_4",     1024, "off", sdp_rates, "#475569", "^", "--", "Stock DPDK H=4 (p99)", "Stock DPDK H=4 (p50)"),
    ]:
        xs, y99, l99, h99, y50 = [], [], [], [], []
        for r in rates:
            k = ("g2_mc_lat4", "mc", "get8", "uniform", topo, 4, win, cr, r)
            if k not in grp:
                continue
            xs.append(med_err(grp, k, mops_fn)[0])
            m9, lo, hi = med_err(grp, k, p99_fn)
            y99.append(m9); l99.append(lo); h99.append(hi)
            y50.append(med_err(grp, k, p50_fn)[0])
            max_y = max(max_y, m9 + hi)
        ax.plot(xs, y99, color=col, marker=mk, markersize=6.4,
                linewidth=2.2, linestyle=ls, label=lbl_p99, zorder=5)
        ax.plot(xs, y50, color=col, marker=mk, markersize=4.5, linewidth=1.3,
                linestyle=":", alpha=0.8, label=lbl_p50, zorder=4)
        in_pts = [(x, y) for x, y in zip(xs, y99) if y <= 115.0]
        if in_pts:
            lx, ly = in_pts[-1]
            ax.annotate(f"{ly:.1f}µs", (lx, ly), xytext=(-6, 6), textcoords="offset points",
                        ha="right", fontsize=7.8, fontweight="bold", color=col)

    ax.axhline(w1_dp_g8, color="#0f766e", linestyle=":", linewidth=1.1, alpha=0.75)
    ax.text(0.3, w1_dp_g8 - 0.8, f"W=1 DP {w1_dp_g8:.2f}µs", ha="left", va="top", fontsize=7.4, color="#0f766e", fontweight="bold")
    ax.axhline(w1_sdp_g8, color="#64748b", linestyle=":", linewidth=1.1, alpha=0.75)
    ax.text(0.3, w1_sdp_g8 + 0.8, f"W=1 SDP {w1_sdp_g8:.2f}µs", ha="left", va="bottom", fontsize=7.4, color="#475569")
    ax.set_xlabel("实测吞吐 (Mops/s, 开环泊松到达)", fontsize=9.8)
    ax.set_ylabel("端到端延迟 (µs)", fontsize=9.8)
    ax.set_xlim(0, 15.8)
    ax.set_ylim(0, min(max_y * 1.18, 120.0))
    ax.set_title("C. Memcached get8 (H=4) 开环泊松负载-尾延迟", fontsize=10.5, fontweight="bold")
    ax.legend(loc="upper left", fontsize=7.5, frameon=True, framealpha=0.92)

    fig.tight_layout(rect=[0, 0, 1, 0.93])
    fig.suptitle(
        "MRV-291: 原生以太网新底座回灌上游零改 Memcached 1.6.45 (CN106 + mercury 100GbE, n=3 中位数, 0 错误)",
        fontsize=12.0, fontweight="bold", y=0.98,
    )
    png = mrvplot.save(fig, "mrv-291-memcached-e2e")
    print("Saved", png)


if __name__ == "__main__":
    main()
