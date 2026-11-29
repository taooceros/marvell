#!/usr/bin/env python3
"""MRV-281 Hardware & Four-Domain PMU Attribution + H=1 Poisson Knee Figure:
  Panel A: Three-stage active utilization (Card RX_act% / Host% / Card TX_act%) & Host hBusy (tiny & small)
  Panel B: Dedicated 1-TX (split_8_1 H=8) ARM64 cycles/RPC (compute vs backend stall) + TAD EXLMN
           — isolating why small same-128B-TAD-line 0-NC-strb ties tiny while 1x NC strb drops -36%!
  Panel C: H=1 Single-Core Open-Loop Poisson Load-p99 Knee (tiny) + W=1 Unloaded Latency (tiny & small)

Reads raw logs/mrv281-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-281-bottleneck-pmu.{png,svg}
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


def med(grp, key, fn):
    rs = grp[key]
    assert len(rs) == 3, f"Expected 3 reps for {key}, got {len(rs)}"
    return statistics.median([fn(r) for r in rs])


def rx_act(r):
    return min(100.0, r["card"]["rx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["meas_s"], 1e-6))


def tx_act(r):
    return min(100.0, r["card"]["tx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["meas_s"], 1e-6))


def main():
    grp = load_groups()
    fig, axes = plt.subplots(
        1, 3, figsize=(18.0, 5.5),
        gridspec_kw={"width_ratios": [1.22, 1.18, 1.05]},
    )

    # =========================================================================
    # Panel A: Three-Stage Active Utilization & Host hBusy / iMC Attribution
    # =========================================================================
    ax = axes[0]
    cfgs_a = [
        ("H=1\ntiny",     ("split_1_1", "mrv275_sg2_u8", "tiny",  "closed", 1, 4,  512,  0.0)),
        ("H=1\nsmall",    ("split_1_1", "mrv275_sg2_u8", "small", "closed", 1, 4,  512,  0.0)),
        ("1-TX\ntiny",    ("split_8_1", "mrv275_sg2_u8", "tiny",  "closed", 8, 16, 1024, 0.0)),
        ("1-TX\nsmall",   ("split_8_1", "mrv275_sg2_u8", "small", "closed", 8, 16, 1024, 0.0)),
        ("2-TX\ntiny",    ("split_8_2", "mrv275_sg2_u8", "tiny",  "closed", 8, 16, 1024, 0.0)),
        ("2-TX\nsmall",   ("split_8_2", "mrv275_sg2_u8", "small", "closed", 8, 16, 1024, 0.0)),
        ("4m SDP\ntiny",  ("4mixed",    "sdp_fair",      "tiny",  "closed", 4, 16, 1024, 0.0)),
        ("4m SDP\nsmall", ("4mixed",    "sdp_fair",      "small", "closed", 4, 16, 1024, 0.0)),
    ]
    x_a = np.arange(len(cfgs_a))
    w_a = 0.25
    rxs = [med(grp, k, rx_act) for _, k in cfgs_a]
    hs  = [med(grp, k, lambda r: r["host_busy_pct"]) for _, k in cfgs_a]
    txs = [med(grp, k, tx_act) for _, k in cfgs_a]
    hb  = [med(grp, k, lambda r: r["host"]["host_busy_ns_per_rpc"]) for _, k in cfgs_a]

    ax.bar(x_a - w_a, rxs, width=w_a, color="#0284c7", edgecolor="#1e293b", linewidth=0.5, label="Card RX 活跃占比 (%)", zorder=3)
    ax.bar(x_a,       hs,  width=w_a, color="#0f766e", edgecolor="#1e293b", linewidth=0.5, label="Host MICA2 忙碌 (%)", zorder=3)
    ax.bar(x_a + w_a, txs, width=w_a, color="#d97706", edgecolor="#1e293b", linewidth=0.5, label="Card TX 活跃占比 (%)", zorder=3)

    for i in range(len(cfgs_a)):
        top_v = max(rxs[i], hs[i], txs[i])
        ax.text(x_a[i], top_v + 2.2, f"{hb[i]:.0f}ns", ha="center", va="bottom", fontsize=7.0, fontweight="bold", color="#0f172a")

    ax.axhline(95.0, color="#dc2626", linestyle=":", linewidth=0.9, alpha=0.7)
    ax.set_xticks(x_a)
    ax.set_xticklabels([c[0] for c in cfgs_a], fontsize=7.6)
    ax.set_ylim(0, 118)
    ax.set_ylabel("三级流水线活跃占比 (%, 顶部为 Host hBusy)", fontsize=9.0)
    ax.set_title("(a) 三级瓶颈占比实证 (Stage 0/主矩阵瓶颈归因)", fontsize=10.0, fontweight="bold", pad=10)
    ax.legend(loc="upper right", fontsize=7.1, frameon=True, framealpha=0.95, edgecolor="#cbd5e1", ncol=1)
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel B: Dedicated 1-TX ARM64 Cycles/RPC (Compute vs Backend Stall) + EXLMN
    # =========================================================================
    ax = axes[1]
    cfgs_b = [
        ("tiny\nsg2_u8\n(0 strb)",   ("split_8_1", "mrv275_sg2_u8", "tiny",  "closed", 8, 16, 1024, 0.0), "tx"),
        ("small\nsg2_u8\n(0 strb)",  ("split_8_1", "mrv275_sg2_u8", "small", "closed", 8, 16, 1024, 0.0), "tx"),
        ("small\nsg2\n(1× strb)",    ("split_8_1", "mrv275_sg2",    "small", "closed", 8, 16, 1024, 0.0), "tx"),
        ("tiny\nwb_lmt",             ("split_8_1", "wb_lmt",        "tiny",  "closed", 8, 16, 1024, 0.0), "tx"),
        ("small\nwb_lmt",            ("split_8_1", "wb_lmt",        "small", "closed", 8, 16, 1024, 0.0), "tx"),
        ("tiny\nnc_272",             ("split_8_1", "nc_mrv272",     "tiny",  "closed", 8, 16, 1024, 0.0), "tx"),
        ("small\nnc_272",            ("split_8_1", "nc_mrv272",     "small", "closed", 8, 16, 1024, 0.0), "tx"),
    ]
    x_b = np.arange(len(cfgs_b))
    tot_cyc = [med(grp, k, lambda r, g=g: r["card_group_per_rpc"][g]["cycles"]) for _, k, g in cfgs_b]
    stl_cyc = [med(grp, k, lambda r, g=g: r["card_group_per_rpc"][g]["stall_backend"]) for _, k, g in cfgs_b]
    cmp_cyc = [max(0.0, t - s) for t, s in zip(tot_cyc, stl_cyc)]
    ins_rpc = [med(grp, k, lambda r, g=g: r["card_group_per_rpc"][g]["inst"]) for _, k, g in cfgs_b]
    mops_b  = [med(grp, k, lambda r: r["client"]["mops"]) for _, k, _ in cfgs_b]
    exl_b   = [med(grp, k, lambda r: r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1)) for _, k, _ in cfgs_b]

    ax.bar(x_b, cmp_cyc, width=0.56, color="#0f766e", edgecolor="#1e293b", linewidth=0.55, label="有效计算/前端周期 (cyc/RPC)", zorder=3)
    ax.bar(x_b, stl_cyc, bottom=cmp_cyc, width=0.56, color="#f59e0b", edgecolor="#1e293b", linewidth=0.55, label="后端停顿 stall_backend (cyc/RPC)", zorder=3)

    for i in range(len(cfgs_b)):
        ax.text(
            x_b[i], tot_cyc[i] + 2.5,
            f"{tot_cyc[i]:.0f}c\n({mops_b[i]:.1f}M)",
            ha="center", va="bottom", fontsize=7.0, fontweight="bold", color="#0f172a", linespacing=1.0,
        )
        ax.text(
            x_b[i], 4.0, f"{ins_rpc[i]:.0f}i",
            ha="center", va="bottom", fontsize=6.6, color="white", fontweight="bold",
        )

    ax2 = ax.twinx()
    ax2.plot(x_b, exl_b, color="#dc2626", marker="D", markersize=5.2, linewidth=1.7, linestyle="--", label="TAD EXLMN / RPC", zorder=5)
    ax2.set_ylabel("CN106 TAD EXLMN / RPC", fontsize=8.8, color="#dc2626")
    ax2.tick_params(axis="y", labelcolor="#dc2626", labelsize=8.0)
    ax2.set_ylim(0, 15.2)
    ax2.spines["top"].set_visible(False)

    ax.set_xticks(x_b)
    ax.set_xticklabels([c[0] for c in cfgs_b], fontsize=7.5)
    ax.set_ylim(0, 212)
    ax.set_ylabel("专职 1-TX 核 ARM64 周期 / RPC (柱底为指令数)", fontsize=9.0)
    ax.set_title("(b) 专职 1-TX 核微架构周期拆解 (0 strb vs 1× NC strb)", fontsize=10.0, fontweight="bold", pad=10)
    h1, l1 = ax.get_legend_handles_labels()
    h2, l2 = ax2.get_legend_handles_labels()
    ax.legend(h1 + h2, l1 + l2, loc="upper left", fontsize=6.9, frameon=True, framealpha=0.95, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel C: H=1 Single-Core Poisson Knee (tiny) + W=1 Unloaded Latency Inset
    # =========================================================================
    ax = axes[2]
    h1_sdp_rates = [1.0, 2.5, 3.5, 4.2, 4.7, 5.0, 5.15]
    h1_dp_rates  = [1.0, 3.0, 5.0, 6.5, 7.5, 8.2, 8.6, 8.8]

    def get_h1_curve(topo, pol, rates):
        xs, y50, y99 = [], [], []
        for rm in rates:
            k = (topo, pol, "tiny", "poisson", 1, 4, 1024, rm * 1000.0)
            xs.append(med(grp, k, lambda r: r["client"]["mops"]))
            y50.append(med(grp, k, lambda r: r["client"]["p50_us"]))
            y99.append(med(grp, k, lambda r: r["client"]["p99_us"]))
        return xs, y50, y99

    s1x, s1_50, s1_99 = get_h1_curve("1mixed", "sdp_fair", h1_sdp_rates)
    d1x, d1_50, d1_99 = get_h1_curve("split_1_1", "mrv275_sg2_u8", h1_dp_rates)

    ax.plot(d1x, d1_99, color="#0f766e", marker="o", markersize=5.4, linewidth=2.2, label="DirectPush split_1_1 (H=1) p99", zorder=5)
    ax.plot(d1x, d1_50, color="#0f766e", linewidth=1.3, linestyle="--", alpha=0.65, label="DirectPush split_1_1 p50", zorder=3)
    ax.plot(s1x, s1_99, color="#475569", marker="^", markersize=5.6, linewidth=2.1, label="sdp_fair 1mixed (H=1) p99", zorder=5)
    ax.plot(s1x, s1_50, color="#475569", linewidth=1.3, linestyle="--", alpha=0.6, label="sdp_fair 1mixed p50", zorder=3)

    ax.axhline(50.0, color="#dc2626", linestyle=":", linewidth=1.0, alpha=0.75)
    ax.text(8.9, 52.0, "p99 = 50 µs SLO", ha="right", va="bottom", fontsize=7.1, color="#dc2626", fontweight="bold")

    # W=1 unloaded box
    w1_dp_t = med(grp, ("split_1_1", "mrv275_sg2_u8", "tiny", "closed", 1, 1, 1, 0.0), lambda r: r["client"]["p50_us"])
    w1_dp_s = med(grp, ("split_1_1", "mrv275_sg2_u8", "small", "closed", 1, 1, 1, 0.0), lambda r: r["client"]["p50_us"])
    w1_sd_t = med(grp, ("1mixed", "sdp_fair", "tiny", "closed", 1, 1, 1, 0.0), lambda r: r["client"]["p50_us"])
    w1_sd_s = med(grp, ("1mixed", "sdp_fair", "small", "closed", 1, 1, 1, 0.0), lambda r: r["client"]["p50_us"])

    box_txt = (
        "W=1 空载 p50 (µs):\n"
        f"tiny: DP {w1_dp_t:.2f} vs SDP {w1_sd_t:.2f} ({w1_sd_t/w1_dp_t:.2f}×)\n"
        f"small: DP {w1_dp_s:.2f} vs SDP {w1_sd_s:.2f} ({w1_sd_s/w1_dp_s:.2f}×)"
    )
    ax.text(
        0.025, 0.72, box_txt, transform=ax.transAxes, fontsize=6.7,
        verticalalignment="top",
        bbox=dict(boxstyle="round,pad=0.32", facecolor="#f8fafc", edgecolor="#cbd5e1", alpha=0.95),
    )

    ax.annotate(
        f"DirectPush ≤50µs:\n7.5M (24.6µs, {7.5/4.7:.2f}×)",
        xy=(d1x[4], d1_99[4]), xytext=(5.35, 92.0),
        fontsize=7.0, fontweight="bold", color="#0f766e",
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )
    ax.set_xlim(0.4, 9.2)
    ax.set_ylim(0, 165)
    ax.set_xlabel("单核 H=1 开环泊松吞吐 (Mops, tiny, T=4)", fontsize=9.0)
    ax.set_ylabel("端到端延迟 (µs, 含排队时间)", fontsize=9.0)
    ax.set_title("(c) 单核 H=1 泊松拐点与 W=1 空载延迟", fontsize=10.0, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=6.9, frameon=True, framealpha=0.95, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    fig.suptitle(
        "MRV-281: 四域非复用 PMU 三级瓶颈归因、专职 1-TX ARM64 周期拆解与 H=1 泊松拐点 (100% 非复用 · n=3 中位数)",
        fontsize=11.2, fontweight="bold", y=0.99,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.955])
    png = HERE / "mrv-281-bottleneck-pmu.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-281-bottleneck-pmu.svg")
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
