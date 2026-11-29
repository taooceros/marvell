#!/usr/bin/env python3
"""MRV-281 Headline Figure: Faithful Enso §7.3.3 Unmodified Upstream MICA2 KV Store (100GbE E2E).

  Panel A: Enso Fig. 16/17-style Host-Core Scaling (H = 1, 2, 4, 8) — tiny (8B+8B) & small (16B+64B)
  Panel B: Single-Core (H=1) & Dedicated 1-TX / 2-TX (H=8) TX Strategy Single-Variable Ablation
           (incl. small same-128B-TAD-line 0-NC-strb vs 1x-NC-strb ablation!)
  Panel C: Open-Loop Poisson Load-Latency Knee (p99 & p50 vs Achieved Mops, tiny & small, T=16 + W=1 floor)

Reads raw logs/mrv281-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-281-e2e-headline.{png,svg}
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

RUNS = REPO / "logs" / "mrv281-2026-11-29" / "runs.jsonl"

COLORS = {
    "mrv275_sg2_u8": "#0f766e",  # deep teal (headline 0-NC-strb zero-copy)
    "mrv275_sg2":    "#0284c7",  # sky blue (small 1x NC strb ablation)
    "wb_lmt":        "#d97706",  # amber (Normal-WB LMT-Hybrid)
    "nc_mrv272":     "#7c3aed",  # purple (MT_NORMAL_NC LMT-Hybrid)
    "sdp_fair":      "#64748b",  # slate grey (DPDK SDP fair baseline)
}

LABELS = {
    "mrv275_sg2_u8": "mrv275_sg2_u8 (零写回 0 strb)",
    "mrv275_sg2":    "mrv275_sg2 (small 1× NC strb)",
    "wb_lmt":        "wb_lmt (Normal-WB LMT)",
    "nc_mrv272":     "nc_mrv272 (NC LMT)",
    "sdp_fair":      "sdp_fair (DPDK SDP)",
}


def load_groups():
    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    grp = defaultdict(list)
    for r in recs:
        key = (
            r["topo"], r["policy"], r["profile"], r["drive_mode"],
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
    mops_fn = lambda r: r["client"]["mops"]
    gbps_fn = lambda r: r["client"]["wire_gbps"]
    p50_fn = lambda r: r["client"]["p50_us"]
    p99_fn = lambda r: r["client"]["p99_us"]

    fig, axes = plt.subplots(
        1, 3, figsize=(18.0, 5.7),
        gridspec_kw={"width_ratios": [1.03, 1.38, 1.12]},
    )

    # =========================================================================
    # Panel A: Enso Fig. 16/17-style Host-Core Scaling (H = 1, 2, 4, 8)
    # =========================================================================
    ax = axes[0]
    hs_dp = [1, 2, 4, 8]
    dp_keys_tiny = [
        ("split_8_1", "mrv275_sg2_u8", "tiny", "closed", 1, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "tiny", "closed", 2, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "tiny", "closed", 4, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "tiny", "closed", 8, 16, 1024, 0.0),
    ]
    dp_keys_small = [
        ("split_8_1", "mrv275_sg2_u8", "small", "closed", 1, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "small", "closed", 2, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "small", "closed", 4, 16, 1024, 0.0),
        ("split_8_2", "mrv275_sg2_u8", "small", "closed", 8, 16, 1024, 0.0),
    ]
    dp_t = [med_err(grp, k, mops_fn) for k in dp_keys_tiny]
    dp_s = [med_err(grp, k, mops_fn) for k in dp_keys_small]
    dp_t_h8_g, _, _ = med_err(grp, dp_keys_tiny[-1], gbps_fn)
    dp_s_h8_g, _, _ = med_err(grp, dp_keys_small[-1], gbps_fn)

    sdp_t = [
        med_err(grp, ("1mixed", "sdp_fair", "tiny", "closed", 1, 4, 512, 0.0), mops_fn),
        med_err(grp, ("4mixed", "sdp_fair", "tiny", "closed", 4, 16, 1024, 0.0), mops_fn),
    ]
    sdp_s = [
        med_err(grp, ("1mixed", "sdp_fair", "small", "closed", 1, 4, 512, 0.0), mops_fn),
        med_err(grp, ("4mixed", "sdp_fair", "small", "closed", 4, 16, 1024, 0.0), mops_fn),
    ]

    x_pos = np.arange(len(hs_dp))
    x_sdp = np.array([0, 2])  # H=1, H=4

    ax.errorbar(
        x_pos, [v[0] for v in dp_t], yerr=[[v[1] for v in dp_t], [v[2] for v in dp_t]],
        color="#0f766e", marker="o", markersize=7, linewidth=2.3, capsize=3,
        label="DirectPush · tiny (8B+8B, 160 MiB)", zorder=5,
    )
    ax.errorbar(
        x_pos, [v[0] for v in dp_s], yerr=[[v[1] for v in dp_s], [v[2] for v in dp_s]],
        color="#0284c7", marker="s", markersize=6.4, linewidth=2.1, linestyle="--", capsize=3,
        label="DirectPush · small (16B+64B, 288 MiB)", zorder=4,
    )
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_t], yerr=[[v[1] for v in sdp_t], [v[2] for v in sdp_t]],
        color="#475569", marker="^", markersize=6.8, linewidth=2.0, capsize=3,
        label="sdp_fair · tiny (H=1, 4)", zorder=4,
    )
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_s], yerr=[[v[1] for v in sdp_s], [v[2] for v in sdp_s]],
        color="#94a3b8", marker="v", markersize=6.2, linewidth=1.8, linestyle=":", capsize=3,
        label="sdp_fair · small (H=1, 4)", zorder=3,
    )

    for xi, (vt, vs) in enumerate(zip(dp_t, dp_s)):
        if xi == 0:
            ax.text(xi, vt[0] + 2.4, f"{vt[0]:.1f}", ha="center", va="bottom", fontsize=8.1, fontweight="bold", color="#0f766e")
            ax.text(xi + 0.20, vs[0] - 0.8, f"{vs[0]:.1f}", ha="left", va="center", fontsize=7.8, color="#0284c7", fontweight="bold")
        elif xi == 1:
            ax.text(xi - 0.06, vt[0] + 2.5, f"{vt[0]:.1f}", ha="center", va="bottom", fontsize=8.1, fontweight="bold", color="#0f766e")
            ax.text(xi + 0.08, vs[0] - 3.0, f"{vs[0]:.1f}", ha="center", va="top", fontsize=7.8, color="#0284c7", fontweight="bold")
        elif xi == 2:
            rt = vt[0] / sdp_t[1][0]
            rs = vs[0] / sdp_s[1][0]
            ax.text(xi - 0.22, vt[0] + 3.2, f"{vt[0]:.1f}M\n({rt:.2f}× SDP)", ha="center", va="bottom", fontsize=7.9, fontweight="bold", color="#0f766e", linespacing=1.05)
            ax.text(xi + 0.24, vs[0] - 3.4, f"{vs[0]:.1f}M ({rs:.2f}×)", ha="center", va="top", fontsize=7.6, fontweight="bold", color="#0284c7")
        else:
            ax.text(xi - 0.08, vt[0] + 2.2, f"{vt[0]:.1f}M\n({dp_t_h8_g:.1f}G)", ha="center", va="bottom", fontsize=8.0, fontweight="bold", color="#0f766e", linespacing=1.05)
            ax.text(xi + 0.04, vs[0] - 3.6, f"{vs[0]:.1f}M\n({dp_s_h8_g:.1f}G)", ha="center", va="top", fontsize=7.8, fontweight="bold", color="#0284c7", linespacing=1.05)

    ax.text(0, sdp_t[0][0] - 2.6, f"SDP {sdp_t[0][0]:.1f}/{sdp_s[0][0]:.1f}", ha="center", va="top", fontsize=7.4, color="#475569", fontweight="bold")
    ax.text(2, sdp_s[1][0] - 2.4, f"SDP {sdp_t[1][0]:.1f}/{sdp_s[1][0]:.1f}", ha="center", va="top", fontsize=7.5, color="#475569", fontweight="bold")

    ax.set_xticks(x_pos)
    ax.set_xticklabels(["H=1\n(8RX+1TX)", "H=2\n(8RX+2TX)", "H=4\n(8RX+2TX)", "H=8\n(8RX+2TX)"], fontsize=8.3)
    ax.set_xlim(-0.35, 3.42)
    ax.set_ylim(0, 82)
    ax.set_ylabel("双向端到端吞吐 (Mops, 50% GET / 50% SET)", fontsize=9.1)
    ax.set_title("(a) 主机核扩展 (Ensō §7.3.3 Fig. 16–17 复刻)", fontsize=10.1, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=7.2, frameon=True, framealpha=0.95, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel B: Single-Core & Dedicated 1-TX / 2-TX TX Strategy Ablation
    # =========================================================================
    ax = axes[1]
    groups_b = [
        ("单核 H=1\ntiny",   "split_1_1", "1mixed", "tiny",  1, 4,  512,  ["mrv275_sg2_u8", "wb_lmt", "nc_mrv272", "sdp_fair"]),
        ("单核 H=1\nsmall",  "split_1_1", "1mixed", "small", 1, 4,  512,  ["mrv275_sg2_u8", "wb_lmt", "nc_mrv272", "sdp_fair"]),
        ("1-TX H=8\ntiny",   "split_8_1", "4mixed", "tiny",  8, 16, 1024, ["mrv275_sg2_u8", "wb_lmt", "nc_mrv272", "sdp_fair"]),
        ("1-TX H=8\nsmall",  "split_8_1", "4mixed", "small", 8, 16, 1024, ["mrv275_sg2_u8", "mrv275_sg2", "wb_lmt", "nc_mrv272", "sdp_fair"]),
        ("2-TX H=8\ntiny",   "split_8_2", "4mixed", "tiny",  8, 16, 1024, ["mrv275_sg2_u8", "wb_lmt", "nc_mrv272"]),
        ("2-TX H=8\nsmall",  "split_8_2", "4mixed", "small", 8, 16, 1024, ["mrv275_sg2_u8", "mrv275_sg2", "wb_lmt", "nc_mrv272"]),
    ]
    x_centers = np.array([0.0, 1.05, 2.25, 3.45, 4.65, 5.75])
    bar_w = 0.175
    seen_leg = set()

    for gi, (lbl, topo_dp, topo_sdp, prof, hc_dp, thr, win, pols) in enumerate(groups_b):
        n_b = len(pols)
        offs = (np.arange(n_b) - (n_b - 1) / 2.0) * (bar_w + 0.015)
        vals_g = {}
        for bi, pol in enumerate(pols):
            if pol == "sdp_fair":
                hc_s = 1 if topo_sdp == "1mixed" else 4
                k = (topo_sdp, "sdp_fair", prof, "closed", hc_s, thr, win, 0.0)
            else:
                k = (topo_dp, pol, prof, "closed", hc_dp, thr, win, 0.0)
            v, elo, ehi = med_err(grp, k, mops_fn)
            vals_g[pol] = v
            bx = x_centers[gi] + offs[bi]
            lbl_leg = LABELS[pol] if pol not in seen_leg else None
            seen_leg.add(pol)
            ax.bar(
                bx, v, width=bar_w, color=COLORS[pol],
                edgecolor="#1e293b", linewidth=0.55, zorder=3, label=lbl_leg,
            )
            ax.errorbar(
                bx, v, yerr=[[elo], [ehi]], fmt="none",
                ecolor="#0f172a", elinewidth=0.9, capsize=1.8, zorder=4,
            )
            ax.text(
                bx, v + ehi + 1.0, f"{v:.1f}", ha="center", va="bottom",
                fontsize=6.1, fontweight="bold" if pol in ("mrv275_sg2_u8", "mrv275_sg2") else "normal",
                color="#0f172a",
            )
        bx0 = x_centers[gi] + offs[0]
        if gi == 0:
            r_sdp = vals_g["mrv275_sg2_u8"] / vals_g["sdp_fair"]
            ax.text(bx0, vals_g["mrv275_sg2_u8"] + 5.0, f"{r_sdp:.2f}×\nSDP", ha="center", va="bottom", fontsize=6.9, fontweight="bold", color="#0f766e", linespacing=0.95)
        elif gi == 2:
            r_nc = vals_g["mrv275_sg2_u8"] / vals_g["nc_mrv272"]
            ax.text(bx0, vals_g["mrv275_sg2_u8"] + 5.2, f"{r_nc:.2f}×\nNC", ha="center", va="bottom", fontsize=6.9, fontweight="bold", color="#0f766e", linespacing=0.95)
        elif gi == 3:
            r_nc = vals_g["mrv275_sg2_u8"] / vals_g["nc_mrv272"]
            r_st = vals_g["mrv275_sg2_u8"] / vals_g["mrv275_sg2"]
            ax.text(bx0 + 0.08, vals_g["mrv275_sg2_u8"] + 5.2, f"{r_nc:.2f}× NC\n({r_st:.2f}× strb)", ha="center", va="bottom", fontsize=6.8, fontweight="bold", color="#0f766e", linespacing=0.98)
        elif gi == 4:
            ax.text(bx0, vals_g["mrv275_sg2_u8"] + 5.2, f"{dp_t_h8_g:.0f}G", ha="center", va="bottom", fontsize=7.0, fontweight="bold", color="#0f766e")
        elif gi == 5:
            ax.text(bx0, vals_g["mrv275_sg2_u8"] + 5.2, f"{dp_s_h8_g:.0f}G", ha="center", va="bottom", fontsize=7.0, fontweight="bold", color="#0f766e")

    ax.axvline(1.65, color="#cbd5e1", linestyle=":", linewidth=1.0)
    ax.axvline(4.10, color="#cbd5e1", linestyle=":", linewidth=1.0)
    ax.set_xticks(x_centers)
    ax.set_xticklabels([g[0] for g in groups_b], fontsize=8.0)
    ax.set_xlim(-0.55, 6.28)
    ax.set_ylim(0, 86)
    ax.set_ylabel("实测端到端吞吐 (Mops)", fontsize=9.1)
    ax.set_title("(b) 单核 / 专职 1-TX / 2-TX 策略单变量消融 (n=3)", fontsize=10.1, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=6.9, frameon=True, framealpha=0.95, edgecolor="#cbd5e1", ncol=2)
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel C: Open-Loop Poisson Load-Latency Knee (tiny & small, multi-core)
    # =========================================================================
    ax = axes[2]
    sdp_tiny_rates = [2.0, 6.0, 10.0, 13.0, 15.0, 16.5, 17.0]
    sdp_small_rates = [2.0, 6.0, 10.0, 13.0, 15.0, 16.0]
    dp_rates = [2.0, 10.0, 18.0, 26.0, 32.0, 36.0, 39.0, 40.5]

    def get_curve(topo, pol, prof, hc, win, rates):
        xs, y50, y99 = [], [], []
        for rm in rates:
            k = (topo, pol, prof, "poisson", hc, 16, win, rm * 1000.0)
            mx, _, _ = med_err(grp, k, mops_fn)
            m50, _, _ = med_err(grp, k, p50_fn)
            m99, _, _ = med_err(grp, k, p99_fn)
            xs.append(mx)
            y50.append(m50)
            y99.append(m99)
        return xs, y50, y99

    sxt, s50t, s99t = get_curve("4mixed", "sdp_fair", "tiny", 4, 4096, sdp_tiny_rates)
    sxs, s50s, s99s = get_curve("4mixed", "sdp_fair", "small", 4, 4096, sdp_small_rates)
    dxt, d50t, d99t = get_curve("split_8_1", "mrv275_sg2_u8", "tiny", 8, 4096, dp_rates)
    dxs, d50s, d99s = get_curve("split_8_1", "mrv275_sg2_u8", "small", 8, 4096, dp_rates)

    w1_dp_x, _, _ = med_err(grp, ("split_1_1", "mrv275_sg2_u8", "tiny", "closed", 1, 1, 1, 0.0), mops_fn)
    w1_dp_p50, _, _ = med_err(grp, ("split_1_1", "mrv275_sg2_u8", "tiny", "closed", 1, 1, 1, 0.0), p50_fn)
    w1_dp_p99, _, _ = med_err(grp, ("split_1_1", "mrv275_sg2_u8", "tiny", "closed", 1, 1, 1, 0.0), p99_fn)
    w1_sdp_x, _, _ = med_err(grp, ("1mixed", "sdp_fair", "tiny", "closed", 1, 1, 1, 0.0), mops_fn)
    w1_sdp_p50, _, _ = med_err(grp, ("1mixed", "sdp_fair", "tiny", "closed", 1, 1, 1, 0.0), p50_fn)
    w1_sdp_p99, _, _ = med_err(grp, ("1mixed", "sdp_fair", "tiny", "closed", 1, 1, 1, 0.0), p99_fn)

    ax.plot(dxt, d99t, color="#0f766e", marker="o", markersize=5.4, linewidth=2.3, label="DirectPush 1-TX · tiny p99", zorder=5)
    ax.plot(dxs, d99s, color="#0284c7", marker="s", markersize=4.9, linewidth=2.0, linestyle="-.", label="DirectPush 1-TX · small p99", zorder=4)
    ax.plot(dxt, d50t, color="#0f766e", linewidth=1.3, linestyle="--", alpha=0.6, label="DirectPush 1-TX · tiny p50", zorder=3)

    ax.plot(sxt, s99t, color="#475569", marker="^", markersize=5.6, linewidth=2.1, label="sdp_fair 4c · tiny p99", zorder=5)
    ax.plot(sxs, s99s, color="#94a3b8", marker="v", markersize=4.9, linewidth=1.9, linestyle="-.", label="sdp_fair 4c · small p99", zorder=4)
    ax.plot(sxt, s50t, color="#475569", linewidth=1.3, linestyle="--", alpha=0.55, label="sdp_fair 4c · tiny p50", zorder=3)

    ax.scatter([w1_dp_x], [w1_dp_p99], color="#0f766e", marker="*", s=85, zorder=6)
    ax.scatter([w1_sdp_x], [w1_sdp_p99], color="#475569", marker="*", s=85, zorder=6)

    ax.axhline(50.0, color="#dc2626", linestyle=":", linewidth=1.1, alpha=0.75)
    ax.text(35.0, 51.8, "p99 = 50 µs SLO", ha="right", va="bottom", fontsize=7.2, color="#dc2626", fontweight="bold")

    # Find highest rate with p99 <= 50 us for clean dynamic annotations
    def max_slo(xs, y99):
        ok = [(x, y) for x, y in zip(xs, y99) if y <= 50.0]
        return ok[-1] if ok else (xs[0], y99[0])

    sdp_slo_t = max_slo(sxt, s99t)
    sdp_slo_s = max_slo(sxs, s99s)
    dp_slo_t = max_slo(dxt, d99t)
    dp_slo_s = max_slo(dxs, d99s)

    ax.annotate(
        f"W=1: {w1_dp_p50:.2f}/{w1_dp_p99:.2f} µs\n(较 SDP 降 {w1_sdp_p50/w1_dp_p50:.2f}×)",
        xy=(w1_dp_x + 0.2, w1_dp_p99 + 0.6), xytext=(1.5, 34.0),
        fontsize=7.0, fontweight="bold", color="#0f766e",
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )
    ax.annotate(
        f"SDP ≤50µs: {sdp_slo_t[0]:.1f}M / {sdp_slo_s[0]:.1f}M",
        xy=(sdp_slo_t[0], sdp_slo_t[1]), xytext=(1.0, 92.0),
        fontsize=7.1, fontweight="bold", color="#475569",
        arrowprops=dict(arrowstyle="->", color="#475569", lw=0.9),
    )
    ax.annotate(
        f"DirectPush ≤50µs:\ntiny {dp_slo_t[0]:.1f}M ({dp_slo_t[1]:.1f}µs, {dp_slo_t[0]/sdp_slo_t[0]:.2f}×)\n"
        f"small {dp_slo_s[0]:.1f}M ({dp_slo_s[1]:.1f}µs, {dp_slo_s[0]/sdp_slo_s[0]:.2f}×)",
        xy=(dp_slo_t[0], dp_slo_t[1]), xytext=(18.5, 70.0),
        fontsize=7.0, fontweight="bold", color="#0f766e",
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )

    ax.set_xlim(-0.8, 43.0)
    ax.set_ylim(0, 155)
    ax.set_xlabel("开环泊松实测吞吐 (Mops, T=16, 含排队延迟)", fontsize=9.1)
    ax.set_ylabel("端到端延迟 (µs, t_now − t_sched)", fontsize=9.1)
    ax.set_title("(c) 多核开环泊松负载–p99 拐点 (tiny & small)", fontsize=10.1, fontweight="bold", pad=10)
    ax.legend(loc="upper center", bbox_to_anchor=(0.64, 0.99), fontsize=6.7, frameon=True, framealpha=0.95, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    fig.suptitle(
        "MRV-281: 双机 100GbE 复刻 Ensō §7.3.3 上游原版 MICA2 (d54007c 零修改 · 1M 键 50/50 读写 · 逐包字节验真 · n=3 中位数)",
        fontsize=11.2, fontweight="bold", y=0.99,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.955])
    png = HERE / "mrv-281-e2e-headline.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-281-e2e-headline.svg")
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
