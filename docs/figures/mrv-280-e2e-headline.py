#!/usr/bin/env python3
"""MRV-280 Headline Figure: Faithful Enso §7.3.1 Stateful Maglev L4 LB (64 B-class, 100GbE E2E).

  Panel A: Enso Fig. 15-style Host-Core Scaling (H = 1, 2, 4, 8) — Cached (16 flows) vs SYN Flood (2^20 flows)
  Panel B: Single-Flow (split_1_1) & Dedicated 1-TX / 2-TX Saturation Strategy Comparison (n=3 medians + min-max)
  Panel C: Open-Loop Poisson Load-Latency Knee (p99 & p50 vs Achieved Mpps, T=16 + W=1 unloaded floor)

Reads raw logs/mrv280-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-280-e2e-headline.{png,svg}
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

COLORS = {
    "mrv275_sg2_u8": "#0f766e",  # deep teal (headline zero-writeback 1x64B)
    "wb_lmt":        "#d97706",  # amber (Normal-WB LMT-Hybrid)
    "nc_mrv272":     "#7c3aed",  # purple (MT_NORMAL_NC LMT-Hybrid)
    "sdp_fair":      "#64748b",  # slate grey (DPDK SDP fair baseline)
}

LABELS = {
    "mrv275_sg2_u8": "mrv275_sg2_u8 (1×64B 免写回零拷贝)",
    "wb_lmt":        "wb_lmt (WB + LMT-Hybrid)",
    "nc_mrv272":     "nc_mrv272 (NC + LMT-Hybrid)",
    "sdp_fair":      "sdp_fair (DPDK SDP 公平基线)",
}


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


def med_err(grp, key, fn):
    rs = grp[key]
    assert len(rs) == 3, f"Expected 3 reps for {key}, got {len(rs)}"
    vals = [fn(r) for r in rs]
    m = statistics.median(vals)
    return m, m - min(vals), max(vals) - m


def main():
    grp = load_groups()
    mrps_fn = lambda r: r["client"]["achieved_mrps"]
    p50_fn = lambda r: r["client"]["p50_us"]
    p99_fn = lambda r: r["client"]["p99_us"]

    fig, axes = plt.subplots(1, 3, figsize=(17.6, 5.5), gridspec_kw={"width_ratios": [1.05, 1.32, 1.08]})

    # =========================================================================
    # Panel A: Enso Fig. 15-style Host-Core Scaling (H = 1, 2, 4, 8)
    # =========================================================================
    ax = axes[0]
    hs_dp = [1, 2, 4, 8]
    dp_keys_cached = [
        ("split_8_1", "mrv275_sg2_u8", "cached", "closed", 1, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "cached", "closed", 2, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "cached", "closed", 4, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "cached", "closed", 8, 16, 1024, 0.0),
    ]
    dp_keys_syn = [
        ("split_8_1", "mrv275_sg2_u8", "synflood", "closed", 1, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "synflood", "closed", 2, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "synflood", "closed", 4, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "synflood", "closed", 8, 16, 1024, 0.0),
    ]
    dp_c = [med_err(grp, k, mrps_fn) for k in dp_keys_cached]
    dp_s = [med_err(grp, k, mrps_fn) for k in dp_keys_syn]

    sdp_c = [
        med_err(grp, ("1mixed", "sdp_fair", "cached", "closed", 1, 4, 512, 0.0), mrps_fn),
        med_err(grp, ("4mixed", "sdp_fair", "cached", "closed", 4, 16, 1024, 0.0), mrps_fn),
    ]
    sdp_s = [
        med_err(grp, ("1mixed", "sdp_fair", "synflood", "closed", 1, 4, 512, 0.0), mrps_fn),
        med_err(grp, ("4mixed", "sdp_fair", "synflood", "closed", 4, 16, 1024, 0.0), mrps_fn),
    ]

    x_pos = np.arange(len(hs_dp))
    x_sdp = np.array([0, 2])  # H=1, H=4

    ax.errorbar(
        x_pos, [v[0] for v in dp_c], yerr=[[v[1] for v in dp_c], [v[2] for v in dp_c]],
        color="#0f766e", marker="o", markersize=7, linewidth=2.3, capsize=3,
        label="DirectPush · Cached (16 流)", zorder=5,
    )
    ax.errorbar(
        x_pos, [v[0] for v in dp_s], yerr=[[v[1] for v in dp_s], [v[2] for v in dp_s]],
        color="#14b8a6", marker="s", markersize=6.2, linewidth=2.0, linestyle="--", capsize=3,
        label="DirectPush · SYN Flood (2²⁰ 流)", zorder=4,
    )
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_c], yerr=[[v[1] for v in sdp_c], [v[2] for v in sdp_c]],
        color="#475569", marker="^", markersize=7, linewidth=2.0, capsize=3,
        label="sdp_fair · Cached", zorder=4,
    )
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_s], yerr=[[v[1] for v in sdp_s], [v[2] for v in sdp_s]],
        color="#94a3b8", marker="v", markersize=6.2, linewidth=1.7, linestyle=":", capsize=3,
        label="sdp_fair · SYN Flood", zorder=3,
    )

    for xi, (vc, vs) in enumerate(zip(dp_c, dp_s)):
        if xi in (0, 1):
            ax.text(xi, vc[0] + 3.0, f"{vc[0]:.1f}", ha="center", va="bottom", fontsize=8.3, fontweight="bold", color="#0f766e")
            ax.text(xi + 0.06, vs[0] - 4.8, f"{vs[0]:.1f}", ha="center", va="top", fontsize=7.8, color="#0d9488")
        elif xi == 2:
            ratio_h4 = vc[0] / sdp_c[1][0]
            ax.text(xi, vc[0] + 2.8, f"{vc[0]:.1f}M\n({ratio_h4:.2f}× SDP)", ha="center", va="bottom", fontsize=8.2, fontweight="bold", color="#0f766e", linespacing=1.05)
        else:
            ax.text(xi - 0.06, vc[0] + 2.8, f"{vc[0]:.1f}M\n(82.3G)", ha="center", va="bottom", fontsize=8.2, fontweight="bold", color="#0f766e", linespacing=1.05)

    ax.text(0, sdp_c[0][0] + 2.8, f"{sdp_c[0][0]:.1f}", ha="center", va="bottom", fontsize=8.0, color="#475569", fontweight="bold")
    ax.text(2, sdp_c[1][0] + 2.8, f"{sdp_c[1][0]:.1f}", ha="center", va="bottom", fontsize=8.0, color="#475569", fontweight="bold")

    ax.axhline(88.0, color="#dc2626", linestyle="--", linewidth=1.0, alpha=0.75, zorder=2)
    ax.text(3.32, 89.2, "100GbE 142 B 线速 88.0 Mpps", ha="right", va="bottom", fontsize=7.6, color="#dc2626", fontweight="bold")

    ax.set_xticks(x_pos)
    ax.set_xticklabels(["H=1\n(8RX+1TX)", "H=2\n(8RX+2TX)", "H=4\n(8RX+2TX)", "H=8\n(8RX+2TX)"], fontsize=8.4)
    ax.set_xlim(-0.35, 3.4)
    ax.set_ylim(0, 96)
    ax.set_ylabel("双向端到端吞吐 (Mpps, 52 B 内层帧)", fontsize=9.2)
    ax.set_title("(a) 主机核扩展 (Ensō §7.3.1 Fig. 15 复刻)", fontsize=10.2, fontweight="bold", pad=10)
    ax.legend(loc="upper left", bbox_to_anchor=(0.01, 0.90), fontsize=7.3, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel B: Strategy Comparison across split_1_1, split_8_1 (1-TX), split_8_2 (2-TX)
    # =========================================================================
    ax = axes[1]
    groups_b = [
        ("单流 H=1\nCached",   "split_1_1", "1mixed", "cached",   1, 4,  512),
        ("单流 H=1\nSYN",      "split_1_1", "1mixed", "synflood", 1, 4,  512),
        ("1-TX H=8\nCached",   "split_8_1", "4mixed", "cached",   8, 16, 1024),
        ("1-TX H=8\nSYN",      "split_8_1", "4mixed", "synflood", 8, 16, 1024),
        ("2-TX H=8\nCached",   "split_8_2", "4mixed", "cached",   8, 16, 1024),
        ("2-TX H=8\nSYN",      "split_8_2", "4mixed", "synflood", 8, 16, 1024),
    ]
    pol_order = ["mrv275_sg2_u8", "wb_lmt", "nc_mrv272", "sdp_fair"]
    x_b = np.arange(len(groups_b))
    bar_w = 0.19
    offs = (np.arange(len(pol_order)) - (len(pol_order) - 1) / 2.0) * (bar_w + 0.015)

    for gi, (lbl, topo_dp, topo_sdp, wl, hc_dp, thr, win) in enumerate(groups_b):
        vals_g = {}
        for bi, pol in enumerate(pol_order):
            if pol == "sdp_fair":
                hc_s = 1 if topo_sdp == "1mixed" else 4
                k = (topo_sdp, "sdp_fair", wl, "closed", hc_s, thr, win, 0.0)
            else:
                k = (topo_dp, pol, wl, "closed", hc_dp, thr, win, 0.0)
            v, elo, ehi = med_err(grp, k, mrps_fn)
            vals_g[pol] = v
            bx = x_b[gi] + offs[bi]
            ax.bar(
                bx, v, width=bar_w, color=COLORS[pol],
                edgecolor="#1e293b", linewidth=0.55, zorder=3,
                label=LABELS[pol] if gi == 0 else None,
            )
            ax.errorbar(
                bx, v, yerr=[[elo], [ehi]], fmt="none",
                ecolor="#0f172a", elinewidth=0.9, capsize=2.0, zorder=4,
            )
            ax.text(
                bx, v + ehi + 1.1, f"{v:.1f}", ha="center", va="bottom",
                fontsize=6.7, fontweight="bold" if pol == "mrv275_sg2_u8" else "normal",
                color="#0f172a",
            )
        if wl == "cached":
            sp = vals_g["mrv275_sg2_u8"] / vals_g["sdp_fair"]
            bx0 = x_b[gi] + offs[0]
            ax.text(
                bx0, vals_g["mrv275_sg2_u8"] + 5.2, f"{sp:.2f}×\nvs SDP",
                ha="center", va="bottom", fontsize=7.0, fontweight="bold",
                color="#0f766e", linespacing=0.95,
            )

    ax.axvline(1.5, color="#cbd5e1", linestyle=":", linewidth=1.0)
    ax.axvline(3.5, color="#cbd5e1", linestyle=":", linewidth=1.0)
    ax.set_xticks(x_b)
    ax.set_xticklabels([g[0] for g in groups_b], fontsize=8.1)
    ax.set_ylim(0, 98)
    ax.set_ylabel("实测端到端吞吐 (Mpps)", fontsize=9.2)
    ax.set_title("(b) 单流 / 专职 1-TX / 2-TX 策略单变量对比 (n=3)", fontsize=10.2, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=7.2, frameon=True, framealpha=0.94, edgecolor="#cbd5e1", ncol=2)
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel C: Open-Loop Poisson Load-Latency Knee (p99 solid, p50 dashed)
    # =========================================================================
    ax = axes[2]
    sdp_rates = [2.0, 8.0, 12.0, 15.0, 16.5, 17.2]
    dp_rates = [2.0, 8.0, 12.0, 15.0, 24.0, 32.0, 36.0, 40.0, 42.0, 43.5]

    def get_curve(topo, pol, wl, hc, win, rates):
        xs, y50, y99 = [], [], []
        for rm in rates:
            k = (topo, pol, wl, "poisson", hc, 16, win, rm * 1000.0)
            mx, _, _ = med_err(grp, k, mrps_fn)
            m50, _, _ = med_err(grp, k, p50_fn)
            m99, _, _ = med_err(grp, k, p99_fn)
            xs.append(mx)
            y50.append(m50)
            y99.append(m99)
        return xs, y50, y99

    sx_c, s50_c, s99_c = get_curve("4mixed", "sdp_fair", "cached", 4, 8192, sdp_rates)
    sx_s, s50_s, s99_s = get_curve("4mixed", "sdp_fair", "synflood", 4, 8192, sdp_rates)
    dx_c, d50_c, d99_c = get_curve("split_8_1", "mrv275_sg2_u8", "cached", 8, 3840, dp_rates)
    dx_s, d50_s, d99_s = get_curve("split_8_1", "mrv275_sg2_u8", "synflood", 8, 3840, dp_rates)

    w1_dp_x, _, _ = med_err(grp, ("split_1_1", "mrv275_sg2_u8", "cached", "closed", 1, 1, 1, 0.0), mrps_fn)
    w1_dp_p50, _, _ = med_err(grp, ("split_1_1", "mrv275_sg2_u8", "cached", "closed", 1, 1, 1, 0.0), p50_fn)
    w1_dp_p99, _, _ = med_err(grp, ("split_1_1", "mrv275_sg2_u8", "cached", "closed", 1, 1, 1, 0.0), p99_fn)
    w1_sdp_x, _, _ = med_err(grp, ("4mixed", "sdp_fair", "cached", "closed", 4, 1, 1, 0.0), mrps_fn)
    w1_sdp_p50, _, _ = med_err(grp, ("4mixed", "sdp_fair", "cached", "closed", 4, 1, 1, 0.0), p50_fn)
    w1_sdp_p99, _, _ = med_err(grp, ("4mixed", "sdp_fair", "cached", "closed", 4, 1, 1, 0.0), p99_fn)

    ax.plot(dx_c, d99_c, color="#0f766e", marker="o", markersize=5.5, linewidth=2.3, label="DirectPush 1-TX · Cached p99", zorder=5)
    ax.plot(dx_s, d99_s, color="#14b8a6", marker="s", markersize=4.8, linewidth=1.9, linestyle="-.", label="DirectPush 1-TX · SYN p99", zorder=4)
    ax.plot(dx_c, d50_c, color="#0f766e", linewidth=1.4, linestyle="--", alpha=0.65, label="DirectPush 1-TX · Cached p50", zorder=3)

    ax.plot(sx_c, s99_c, color="#475569", marker="^", markersize=5.8, linewidth=2.2, label="sdp_fair 4c · Cached p99", zorder=5)
    ax.plot(sx_s, s99_s, color="#94a3b8", marker="v", markersize=4.8, linewidth=1.8, linestyle="-.", label="sdp_fair 4c · SYN p99", zorder=4)
    ax.plot(sx_c, s50_c, color="#475569", linewidth=1.3, linestyle="--", alpha=0.6, label="sdp_fair 4c · Cached p50", zorder=3)

    ax.scatter([w1_dp_x], [w1_dp_p99], color="#0f766e", marker="*", s=85, zorder=6)
    ax.scatter([w1_sdp_x], [w1_sdp_p99], color="#475569", marker="*", s=85, zorder=6)

    ax.annotate(
        f"W=1: {w1_dp_p50:.2f}/{w1_dp_p99:.2f} µs\n(较 SDP 降 {w1_sdp_p50/w1_dp_p50:.2f}×)",
        xy=(w1_dp_x + 0.15, w1_dp_p99 + 0.5), xytext=(1.5, 36.0),
        fontsize=7.2, fontweight="bold", color="#0f766e",
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )
    ax.annotate(
        f"SDP 拐点 ~16.5M\n(p99={s99_c[4]:.0f}→{s99_c[5]:.0f} µs)",
        xy=(sx_c[4], s99_c[4]), xytext=(1.2, 92.0),
        fontsize=7.3, fontweight="bold", color="#475569",
        arrowprops=dict(arrowstyle="->", color="#475569", lw=0.9),
    )
    ax.annotate(
        f"DirectPush 36M: p99={d99_c[6]:.1f} µs\n42M: p99={d99_c[8]:.1f} µs (~2.5× 拐点)",
        xy=(dx_c[8], d99_c[8]), xytext=(19.2, 62.0),
        fontsize=7.2, fontweight="bold", color="#0f766e",
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )

    ax.axhline(50.0, color="#dc2626", linestyle=":", linewidth=1.0, alpha=0.7)
    ax.text(28.5, 51.5, "p99 = 50 µs SLO", ha="right", va="bottom", fontsize=7.2, color="#dc2626")

    ax.set_xlim(-0.8, 45.5)
    ax.set_ylim(0, 145)
    ax.set_xlabel("开环泊松实测吞吐 (Mpps, T=16)", fontsize=9.2)
    ax.set_ylabel("端到端延迟 (µs, 含排队时间)", fontsize=9.2)
    ax.set_title("(c) 开环泊松负载–尾延迟拐点 (含 W=1 空载)", fontsize=10.2, fontweight="bold", pad=10)
    ax.legend(loc="upper center", bbox_to_anchor=(0.66, 0.99), fontsize=6.9, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    fig.suptitle(
        "MRV-280: 双机 100GbE 复刻 Ensō §7.3.1 有状态 Maglev L4 负载均衡器 (M=65,537 · 1000 后端 · 0 错包 · n=3 中位数)",
        fontsize=11.4, fontweight="bold", y=0.99,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.955])
    png = HERE / "mrv-280-e2e-headline.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-280-e2e-headline.svg")
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
