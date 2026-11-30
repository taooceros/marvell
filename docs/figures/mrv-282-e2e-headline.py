#!/usr/bin/env python3
"""MRV-282 Headline Figure: Pure 64 B Raw Ethernet Enso §7.3.1 Stateful Maglev (100GbE E2E).

  Panel A: Host-Core Scaling (H = 1, 2, 4) vs Zero-PCIe card-echo (16c) Full-Duplex Ceiling,
           bk=0 Multi-TX Bistable Wall Ablation, and sdp_fair Baseline
  Panel B: Single-Variable Key Regimes (H=1 Single Core, Dedicated 1-TX, Full-Card 4-TX)
           compared against MRV-280 (RoCEv2), bk=0, sdp_fair, and Zero-PCIe card-echo
  Panel C: Open-Loop Poisson Load-Latency Knee (p99 & p50 vs Achieved Mpps, 4-TX vs 1-TX vs SDP)
           plus W=1 Unloaded Floor (card-echo vs DirectPush +600 ns vs SDP)

Reads raw logs/mrv282-2026-11-30/runs.jsonl (and verified MRV-280 medians from
logs/mrv280-2026-11-29/summary.json) and writes:
  docs/figures/mrv-282-e2e-headline.{png,svg}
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

RUNS = REPO / "logs" / "mrv282-2026-11-30" / "runs.jsonl"
MRV280_SUMMARY = REPO / "logs" / "mrv280-2026-11-29" / "summary.json"


def load_groups():
    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    grp = defaultdict(list)
    for r in recs:
        key = (
            r["topo"], r["policy"], r["workload"], r["drive_mode"],
            r["host_cores"], r["threads"], r["window"], round(r["rate_krps"], 1),
            bool(r.get("dst_ip_only", False)), bool(r.get("batch_mmio", False)),
        )
        grp[key].append(r)
    return grp


def load_mrv280():
    rows = json.loads(MRV280_SUMMARY.read_text())
    out = {}
    for row in rows:
        k = (
            row["topo"], row["policy"], row["workload"], row["drive_mode"],
            row["host_cores"], row["threads"], row["window"], round(row["rate_krps"], 1),
        )
        out[k] = row
    return out


def med_err(grp, key, fn):
    rs = grp[key]
    assert len(rs) == 3, f"Expected 3 reps for {key}, got {len(rs)}"
    vals = [fn(r) for r in rs]
    m = statistics.median(vals)
    return m, m - min(vals), max(vals) - m


def main():
    grp = load_groups()
    m280 = load_mrv280()

    mrps_fn = lambda r: r["client"]["achieved_mrps"]
    gbps_fn = lambda r: r["client"]["wire_rx_gbps"]
    p50_fn = lambda r: r["client"]["p50_us"]
    p99_fn = lambda r: r["client"]["p99_us"]

    fig, axes = plt.subplots(
        1, 3, figsize=(18.4, 5.8),
        gridspec_kw={"width_ratios": [1.05, 1.32, 1.15]},
    )

    # =========================================================================
    # Panel A: Host-Core Scaling (H = 1, 2, 4) vs Zero-PCIe card-echo & bk=0
    # =========================================================================
    ax = axes[0]
    ce_1536, _, _ = med_err(grp, ("16echo", "card_echo", "cached", "closed", 0, 24, 1536, 0.0, False, False), mrps_fn)
    ce_1024, _, _ = med_err(grp, ("16echo", "card_echo", "cached", "closed", 0, 16, 1024, 0.0, False, False), mrps_fn)

    dp_c = [
        med_err(grp, ("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024, 0.0, False, False), mrps_fn),
        med_err(grp, ("split_16_4", "direct_vec4", "cached", "closed", 2, 16, 1024, 0.0, False, False), mrps_fn),
        med_err(grp, ("split_16_4", "direct_vec4", "cached", "closed", 4, 16, 1536, 0.0, False, False), mrps_fn),
    ]
    dp_s = [
        med_err(grp, ("split_16_4", "direct_vec4", "synflood", "closed", 1, 16, 1024, 0.0, False, False), mrps_fn),
        med_err(grp, ("split_16_4", "direct_vec4", "synflood", "closed", 2, 16, 1024, 0.0, False, False), mrps_fn),
        med_err(grp, ("split_16_4", "direct_vec4", "synflood", "closed", 4, 16, 1536, 0.0, False, False), mrps_fn),
    ]
    bk0_c = [
        med_err(grp, ("split_16_4", "direct_v4_bk0", "cached", "closed", 2, 16, 1024, 0.0, False, False), mrps_fn),
        med_err(grp, ("split_16_4", "direct_v4_bk0", "cached", "closed", 4, 16, 1536, 0.0, False, False), mrps_fn),
    ]
    sdp_c = [
        med_err(grp, ("1mixed", "sdp_fair", "cached", "closed", 1, 4, 512, 0.0, False, False), mrps_fn),
        med_err(grp, ("4mixed", "sdp_fair", "cached", "closed", 4, 16, 1024, 0.0, False, False), mrps_fn),
    ]
    sdp_s = [
        med_err(grp, ("1mixed", "sdp_fair", "synflood", "closed", 1, 4, 512, 0.0, False, False), mrps_fn),
        med_err(grp, ("4mixed", "sdp_fair", "synflood", "closed", 4, 16, 1024, 0.0, False, False), mrps_fn),
    ]

    x_h = np.array([0, 1, 2])
    x_bk = np.array([1, 2])
    x_sdp = np.array([0, 2])

    ax.axhline(ce_1536, color="#1e293b", linestyle="--", linewidth=1.6, zorder=2,
               label=f"零 PCIe card-echo 16c ({ce_1536:.1f} Mpps)")
    ax.axhspan(min(ce_1024, ce_1536), max(ce_1024, ce_1536), color="#cbd5e1", alpha=0.35, zorder=1)

    ax.errorbar(
        x_h, [v[0] for v in dp_c], yerr=[[v[1] for v in dp_c], [v[2] for v in dp_c]],
        color="#0f766e", marker="o", markersize=7.2, linewidth=2.4, capsize=3,
        label="DirectPush · Cached (16 流)", zorder=5,
    )
    ax.errorbar(
        x_h, [v[0] for v in dp_s], yerr=[[v[1] for v in dp_s], [v[2] for v in dp_s]],
        color="#0284c7", marker="s", markersize=6.4, linewidth=2.1, linestyle="--", capsize=3,
        label="DirectPush · SYN Flood (2²⁰ 流)", zorder=4,
    )
    ax.errorbar(
        x_bk, [v[0] for v in bk0_c], yerr=[[v[1] for v in bk0_c], [v[2] for v in bk0_c]],
        color="#dc2626", marker="D", markersize=6.2, linewidth=1.9, linestyle=":", capsize=3,
        label="DirectPush · bk=0 (4-TX 稳态墙)", zorder=4,
    )
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_c], yerr=[[v[1] for v in sdp_c], [v[2] for v in sdp_c]],
        color="#475569", marker="^", markersize=6.8, linewidth=2.0, capsize=3,
        label="sdp_fair · Cached / SYN (H=1, 4)", zorder=4,
    )
    ax.errorbar(
        x_sdp, [v[0] for v in sdp_s], yerr=[[v[1] for v in sdp_s], [v[2] for v in sdp_s]],
        color="#94a3b8", marker="v", markersize=5.8, linewidth=1.6, linestyle=":", capsize=3,
        zorder=3,
    )

    # Direct labels with generous vertical spacing (keep H=1 label cleanly below the 84.1M dashed line)
    ax.text(-0.36, dp_c[0][0] + 1.8, f"{dp_c[0][0]:.1f}M ({dp_c[0][0]/sdp_c[0][0]:.1f}× SDP)",
            ha="left", va="bottom", fontsize=7.5, fontweight="bold", color="#0f766e")
    ax.text(0.04, dp_s[0][0] - 3.6, f"SYN {dp_s[0][0]:.1f}M",
            ha="center", va="top", fontsize=7.6, fontweight="bold", color="#0284c7")

    ax.text(1, dp_c[1][0] + 3.2, f"{dp_c[1][0]:.1f}M\n(100% 卡顶)",
            ha="center", va="bottom", fontsize=7.9, fontweight="bold", color="#0f766e", linespacing=1.05)
    ax.text(1, dp_s[1][0] - 4.2, f"SYN {dp_s[1][0]:.1f}M",
            ha="center", va="top", fontsize=7.5, fontweight="bold", color="#0284c7")

    h4_gbps, _, _ = med_err(grp, ("split_16_4", "direct_vec4", "cached", "closed", 4, 16, 1536, 0.0, False, False), gbps_fn)
    ax.text(2, dp_c[2][0] + 3.2, f"{dp_c[2][0]:.1f}M ({h4_gbps:.0f}G)\n({dp_c[2][0]/sdp_c[1][0]:.2f}× SDP)",
            ha="center", va="bottom", fontsize=7.9, fontweight="bold", color="#0f766e", linespacing=1.05)
    ax.text(2, dp_s[2][0] - 4.2, f"SYN {dp_s[2][0]:.1f}M",
            ha="center", va="top", fontsize=7.5, fontweight="bold", color="#0284c7")

    ax.text(1, bk0_c[0][0] - 3.6, f"bk=0: {bk0_c[0][0]:.1f}M\n(-{(1 - bk0_c[0][0]/dp_c[1][0])*100:.0f}%)",
            ha="center", va="top", fontsize=7.4, fontweight="bold", color="#dc2626", linespacing=1.05)
    ax.text(2, bk0_c[1][0] - 3.6, f"bk=0: {bk0_c[1][0]:.1f}M\n(-{(1 - bk0_c[1][0]/dp_c[2][0])*100:.0f}%)",
            ha="center", va="top", fontsize=7.4, fontweight="bold", color="#dc2626", linespacing=1.05)

    ax.text(0, sdp_c[0][0] + 2.6, f"SDP {sdp_c[0][0]:.1f}", ha="center", va="bottom", fontsize=7.5, fontweight="bold", color="#475569")
    ax.text(2, sdp_s[1][0] - 3.2, f"SDP {sdp_c[1][0]:.1f}/{sdp_s[1][0]:.1f}", ha="center", va="top", fontsize=7.5, fontweight="bold", color="#475569")

    ax.set_xticks(x_h)
    ax.set_xticklabels(["H=1\n(16RX+4TX)", "H=2\n(16RX+4TX)", "H=4\n(16RX+4TX)"], fontsize=8.4)
    ax.set_xlim(-0.42, 2.45)
    ax.set_ylim(0, 112)
    ax.set_ylabel("双向端到端吞吐 (Mpps, 64 B 原生以太网)", fontsize=9.1)
    ax.set_title("(a) 主机核扩展 vs 零 PCIe 卡顶与 bk=0 墙", fontsize=10.1, fontweight="bold", pad=10)
    ax.legend(loc="lower left", bbox_to_anchor=(0.01, 0.14), fontsize=7.0, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel B: Single-Variable Comparison Across 3 Regimes (Cached, n=3)
    # =========================================================================
    ax = axes[1]
    m280_h1 = m280[("split_8_1", "mrv275_sg2_u8", "cached", "closed", 1, 16, 1024, 0.0)]
    m280_1tx = m280[("split_8_1", "mrv275_sg2_u8", "cached", "closed", 8, 16, 1024, 0.0)]

    h1_sdp = med_err(grp, ("1mixed", "sdp_fair", "cached", "closed", 1, 4, 512, 0.0, False, False), mrps_fn)
    h1_dp = dp_c[0]
    h1_ip = med_err(grp, ("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024, 0.0, True, False), mrps_fn)

    tx1_dp = med_err(grp, ("split_16_1", "direct_vec4", "cached", "closed", 4, 24, 1536, 0.0, False, False), mrps_fn)
    tx1_dp_syn = med_err(grp, ("split_16_1", "direct_vec4", "synflood", "closed", 4, 24, 1536, 0.0, False, False), mrps_fn)

    h4_sdp = sdp_c[1]
    h4_bk0 = bk0_c[1]
    h4_dp = dp_c[2]
    ce_bar = med_err(grp, ("16echo", "card_echo", "cached", "closed", 0, 24, 1536, 0.0, False, False), mrps_fn)

    bars_spec = [
        # (x, label, val, elo, ehi, color, bold)
        (0.0, "1m\nSDP",        h1_sdp[0], h1_sdp[1], h1_sdp[2], "#64748b", False),
        (0.9, "MRV-280\nRoCEv2", m280_h1["mpps_med"], m280_h1["mpps_med"] - m280_h1["mpps_min"], m280_h1["mpps_max"] - m280_h1["mpps_med"], "#94a3b8", False),
        (1.8, "DirectPush\n全改写", h1_dp[0], h1_dp[1], h1_dp[2], "#0f766e", True),
        (2.7, "DirectPush\nipOnly", h1_ip[0], h1_ip[1], h1_ip[2], "#14b8a6", False),

        (4.1, "MRV-280\n1-TX",   m280_1tx["mpps_med"], m280_1tx["mpps_med"] - m280_1tx["mpps_min"], m280_1tx["mpps_max"] - m280_1tx["mpps_med"], "#94a3b8", False),
        (5.0, "DirectPush\n1-TX", tx1_dp[0], tx1_dp[1], tx1_dp[2], "#0284c7", True),

        (6.4, "4m\nSDP",        h4_sdp[0], h4_sdp[1], h4_sdp[2], "#64748b", False),
        (7.3, "4-TX\nbk=0",     h4_bk0[0], h4_bk0[1], h4_bk0[2], "#dc2626", False),
        (8.2, "DirectPush\n4-TX", h4_dp[0], h4_dp[1], h4_dp[2], "#0f766e", True),
        (9.1, "card-echo\n(零PCIe)", ce_bar[0], ce_bar[1], ce_bar[2], "#334155", False),
    ]

    bw = 0.68
    for bx, lbl, val, elo, ehi, col, is_bold in bars_spec:
        ax.bar(bx, val, width=bw, color=col, edgecolor="#1e293b", linewidth=0.6, zorder=3)
        ax.errorbar(bx, val, yerr=[[elo], [ehi]], fmt="none", ecolor="#0f172a", elinewidth=0.9, capsize=2.2, zorder=4)
        ax.text(bx, val + ehi + 1.4, f"{val:.1f}", ha="center", va="bottom",
                fontsize=7.6, fontweight="bold" if is_bold else "normal", color="#0f172a")

    ax.axvline(3.4, color="#cbd5e1", linestyle=":", linewidth=1.2)
    ax.axvline(5.7, color="#cbd5e1", linestyle=":", linewidth=1.2)

    # Section headers & ratio badges cleanly placed at top
    ax.text(1.35, 99.0, f"H=1 单主机核 ({h1_dp[0]/m280_h1['mpps_med']:.2f}× MRV-280)",
            ha="center", va="top", fontsize=7.9, fontweight="bold", color="#0f766e",
            bbox=dict(boxstyle="round,pad=0.22", facecolor="#f0fdfa", edgecolor="#99f6e4", lw=0.8))
    ax.text(4.55, 99.0, f"专职 1-TX\n({tx1_dp[0]/m280_1tx['mpps_med']:.2f}× MRV-280)",
            ha="center", va="top", fontsize=7.7, fontweight="bold", color="#0284c7", linespacing=1.05,
            bbox=dict(boxstyle="round,pad=0.22", facecolor="#f0f9ff", edgecolor="#bae6fd", lw=0.8))
    ax.text(7.75, 99.0, f"整卡 4-TX = {h4_dp[0]/ce_bar[0]*100:.1f}% 卡顶",
            ha="center", va="top", fontsize=7.9, fontweight="bold", color="#0f766e",
            bbox=dict(boxstyle="round,pad=0.22", facecolor="#f0fdfa", edgecolor="#99f6e4", lw=0.8))

    # Note SYN Flood parity on 1-TX
    ax.text(5.0, tx1_dp[0] * 0.48, f"SYN\n{tx1_dp_syn[0]:.1f}M", ha="center", va="center",
            fontsize=7.2, fontweight="bold", color="#ffffff", linespacing=1.0)

    ax.set_xticks([b[0] for b in bars_spec])
    ax.set_xticklabels([b[1] for b in bars_spec], fontsize=7.2)
    ax.set_xlim(-0.55, 9.65)
    ax.set_ylim(0, 104)
    ax.set_ylabel("实测端到端吞吐 (Mpps, Cached)", fontsize=9.1)
    ax.set_title("(b) 单核 / 专职 1-TX / 4-TX 单变量对照 (n=3)", fontsize=10.1, fontweight="bold", pad=10)
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel C: Open-Loop Poisson Load-Latency Knee + W=1 Unloaded Floor
    # =========================================================================
    ax = axes[2]
    sdp_rates = [2.0, 8.0, 12.0, 16.0, 18.0, 20.0]
    tx1_rates = [2.0, 20.0, 40.0, 50.0, 56.0, 60.0, 64.0]
    tx4_rates = [2.0, 20.0, 40.0, 60.0, 68.0, 70.0, 72.0, 75.0]

    def get_curve(topo, pol, hc, win, rates):
        xs, y50, y99 = [], [], []
        for rm in rates:
            k = (topo, pol, "cached", "poisson", hc, 16, win, rm * 1000.0, False, False)
            mx, _, _ = med_err(grp, k, mrps_fn)
            m50, _, _ = med_err(grp, k, p50_fn)
            m99, _, _ = med_err(grp, k, p99_fn)
            xs.append(mx)
            y50.append(m50)
            y99.append(m99)
        return xs, y50, y99

    sx, s50, s99 = get_curve("4mixed", "sdp_fair", 4, 8192, sdp_rates)
    x1, p50_1, p99_1 = get_curve("split_16_1", "direct_vec4", 4, 2048, tx1_rates)
    x4, p50_4, p99_4 = get_curve("split_16_4", "direct_vec4", 4, 2048, tx4_rates)

    w1_ce_x, _, _ = med_err(grp, ("16echo", "card_echo", "cached", "closed", 0, 1, 1, 0.0, False, False), mrps_fn)
    w1_ce_p50, _, _ = med_err(grp, ("16echo", "card_echo", "cached", "closed", 0, 1, 1, 0.0, False, False), p50_fn)
    w1_dp_x, _, _ = med_err(grp, ("split_16_4", "direct_vec4", "cached", "closed", 1, 1, 1, 0.0, False, False), mrps_fn)
    w1_dp_p50, _, _ = med_err(grp, ("split_16_4", "direct_vec4", "cached", "closed", 1, 1, 1, 0.0, False, False), p50_fn)
    w1_sdp_x, _, _ = med_err(grp, ("4mixed", "sdp_fair", "cached", "closed", 4, 1, 1, 0.0, False, False), mrps_fn)
    w1_sdp_p50, _, _ = med_err(grp, ("4mixed", "sdp_fair", "cached", "closed", 4, 1, 1, 0.0, False, False), p50_fn)

    ax.plot(x4, p99_4, color="#0f766e", marker="o", markersize=5.5, linewidth=2.3, label="DirectPush 4-TX · p99", zorder=5)
    ax.plot(x4, p50_4, color="#0f766e", linewidth=1.3, linestyle="--", alpha=0.6, label="DirectPush 4-TX · p50", zorder=3)

    ax.plot(x1, p99_1, color="#0284c7", marker="s", markersize=5.0, linewidth=2.1, label="DirectPush 1-TX · p99", zorder=4)
    ax.plot(x1, p50_1, color="#0284c7", linewidth=1.2, linestyle="--", alpha=0.55, zorder=3)

    ax.plot(sx, s99, color="#475569", marker="^", markersize=5.6, linewidth=2.1, label="sdp_fair 4c · p99", zorder=4)
    ax.plot(sx, s50, color="#475569", linewidth=1.2, linestyle="--", alpha=0.55, zorder=3)

    ax.scatter([w1_ce_x], [w1_ce_p50], color="#1e293b", marker="*", s=78, zorder=6)
    ax.scatter([w1_dp_x], [w1_dp_p50], color="#0f766e", marker="*", s=92, zorder=6)
    ax.scatter([w1_sdp_x], [w1_sdp_p50], color="#475569", marker="*", s=78, zorder=6)

    ax.axhline(50.0, color="#dc2626", linestyle=":", linewidth=1.1, alpha=0.8)
    ax.text(44.5, 52.0, "p99 = 50 µs SLO", ha="center", va="bottom", fontsize=7.3, fontweight="bold", color="#dc2626")

    delta_ns = (w1_dp_p50 - w1_ce_p50) * 1000.0
    ax.annotate(
        f"W=1 空载 p50:\nDirectPush {w1_dp_p50:.2f} µs\nvs card-echo {w1_ce_p50:.2f} µs (+{delta_ns:.0f} ns)\nvs SDP {w1_sdp_p50:.2f} µs ({w1_sdp_p50/w1_dp_p50:.2f}×)",
        xy=(w1_dp_x + 0.3, w1_dp_p50 + 0.6), xytext=(2.5, 96.0),
        fontsize=6.9, fontweight="bold", color="#0f766e", linespacing=1.12,
        bbox=dict(boxstyle="round,pad=0.25", facecolor="#f0fdfa", edgecolor="#99f6e4", lw=0.8),
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )

    def last_under50(xs, ys):
        return max(i for i, y in enumerate(ys) if y <= 50.0)

    i_s = last_under50(sx, s99)
    i_1 = last_under50(x1, p99_1)
    i_4 = last_under50(x4, p99_4)

    ax.annotate(
        f"SDP 20M ({s99[i_s]:.1f} µs)\n闭环顶 {h4_sdp[0]:.1f}M",
        xy=(sx[i_s], s99[i_s]), xytext=(21.5, 68.0),
        fontsize=7.1, fontweight="bold", color="#475569", linespacing=1.08,
        arrowprops=dict(arrowstyle="->", color="#475569", lw=0.9),
    )
    ax.annotate(
        f"1-TX {x1[i_1]:.0f}M\n({p99_1[i_1]:.1f} µs)",
        xy=(x1[i_1], p99_1[i_1]), xytext=(41.5, 31.0),
        fontsize=7.2, fontweight="bold", color="#0284c7", linespacing=1.05,
        arrowprops=dict(arrowstyle="->", color="#0284c7", lw=0.9),
    )
    ax.annotate(
        f"4-TX 拐点 {x4[i_4]:.0f}M ({p99_4[i_4]:.1f} µs)\n75M 陡升至 {p99_4[-1]:.1f} µs",
        xy=(x4[i_4], p99_4[i_4]), xytext=(38.5, 86.0),
        fontsize=7.2, fontweight="bold", color="#0f766e", linespacing=1.08,
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )

    ax.set_xlim(-1.5, 78.5)
    ax.set_ylim(0, 148)
    ax.set_xlabel("开环泊松实测吞吐 (Mpps, T=16, Cached)", fontsize=9.1)
    ax.set_ylabel("端到端延迟 (µs, 含排队时间)", fontsize=9.1)
    ax.set_title("(c) 开环泊松 p99 拐点与 W=1 空载下界", fontsize=10.1, fontweight="bold", pad=10)
    ax.legend(loc="upper right", fontsize=6.9, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    fig.suptitle(
        "MRV-282: 原生 64 B 以太网有状态 Maglev (M=65,537 · 1000 后端 · 0 错包 · n=3 中位数 · 同机同硬件对照)",
        fontsize=11.3, fontweight="bold", y=0.99,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.955])
    png = HERE / "mrv-282-e2e-headline.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-282-e2e-headline.svg")
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
