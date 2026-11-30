#!/usr/bin/env python3
"""MRV-282 Four-Domain PMU & Single-Variable Mechanism Attribution Figure:
  Panel A: W=1 Unloaded Latency Breakdown (card-echo vs DirectPush +600 ns vs sdp_fair, p50 & p99)
  Panel B: H=1 Single Host Core Single-Variable Ablation (MRV-280 -> batch_mmio -> Full -> dst_ip_only + SYN Flood)
  Panel C: Multi-TX bk=0 BAR4/TAD Bistable Wall vs RawAdaptiveBackoff(2000 ns) (H=2, 4: Mpps, K, b4e M/s, p50)

Reads raw logs/mrv282-2026-11-30/runs.jsonl (and MRV-280 reference from logs/mrv280-2026-11-29/runs.jsonl)
and writes:
  docs/figures/mrv-282-bottleneck-pmu.{png,svg}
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
MRV280_RUNS = REPO / "logs" / "mrv280-2026-11-29" / "runs.jsonl"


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


def load_mrv280_h1():
    recs = [json.loads(ln) for ln in MRV280_RUNS.read_text().splitlines() if ln.strip()]
    rs = [
        r for r in recs
        if r["topo"] == "split_8_1" and r["policy"] == "mrv275_sg2_u8"
        and r["workload"] == "cached" and r["drive_mode"] == "closed"
        and r["host_cores"] == 1 and r["window"] == 1024
    ]
    assert len(rs) == 3, f"Expected 3 MRV-280 H=1 cached reps, got {len(rs)}"
    return {
        "mpps": statistics.median(r["client"]["achieved_mrps"] for r in rs),
        "cyc": statistics.median(r["host_all_cores_cycles_per_req"] for r in rs),
        "hbusy": statistics.median(r["host"]["busy_ns_per_req"] for r in rs),
    }


def med(grp, key, fn):
    rs = grp[key]
    assert len(rs) == 3, f"Expected 3 reps for {key}, got {len(rs)}"
    return statistics.median([fn(r) for r in rs])


def main():
    grp = load_groups()
    m280_h1 = load_mrv280_h1()

    fig, axes = plt.subplots(
        1, 3, figsize=(17.8, 5.4),
        gridspec_kw={"width_ratios": [1.05, 1.18, 1.05]},
    )

    # =========================================================================
    # Panel A: W=1 Unloaded Latency Breakdown (card-echo vs DirectPush vs SDP)
    # =========================================================================
    ax = axes[0]
    w1_cases = [
        ("card-echo\n16c\n(零PCIe)", ("16echo",     "card_echo",   "cached",   "closed", 0, 1, 1, 0.0, False, False), "#1e293b"),
        ("DirectPush\n1RX+1TX\nCached", ("split_1_1",  "direct_vec4", "cached",   "closed", 1, 1, 1, 0.0, False, False), "#0f766e"),
        ("DirectPush\n1RX+1TX\nSYN",    ("split_1_1",  "direct_vec4", "synflood", "closed", 1, 1, 1, 0.0, False, False), "#14b8a6"),
        ("DirectPush\n16RX+4TX\nCached",("split_16_4", "direct_vec4", "cached",   "closed", 1, 1, 1, 0.0, False, False), "#0d9488"),
        ("sdp_fair\n1mixed\nCached",    ("1mixed",     "sdp_fair",    "cached",   "closed", 1, 1, 1, 0.0, False, False), "#64748b"),
        ("sdp_fair\n4mixed\nCached",    ("4mixed",     "sdp_fair",    "cached",   "closed", 4, 1, 1, 0.0, False, False), "#475569"),
    ]
    xa = np.arange(len(w1_cases))
    p50s = [med(grp, k, lambda r: r["client"]["p50_us"]) for _, k, _ in w1_cases]
    p99s = [med(grp, k, lambda r: r["client"]["p99_us"]) for _, k, _ in w1_cases]
    cols = [c for _, _, c in w1_cases]

    ax.bar(xa - 0.18, p50s, width=0.33, color=cols, edgecolor="#1e293b", lw=0.55, label="W=1 p50", zorder=3)
    ax.bar(xa + 0.18, p99s, width=0.33, color=cols, alpha=0.42, edgecolor="#1e293b", lw=0.55, hatch="..", label="W=1 p99", zorder=3)

    for i in range(len(w1_cases)):
        ax.text(xa[i] - 0.19, p50s[i] + 0.18, f"{p50s[i]:.2f}", ha="center", va="bottom",
                fontsize=7.0, fontweight="bold", color="#0f172a")
        ax.text(xa[i] + 0.21, p99s[i] + 0.18, f"{p99s[i]:.2f}", ha="center", va="bottom",
                fontsize=6.6, color="#334155")

    delta_ns = (p50s[3] - p50s[0]) * 1000.0
    ax.annotate(
        f"主机接口往返增量仅 +{delta_ns:.0f} ns\n(16RX+4TX 与 1RX+1TX 零扩展/退避税)",
        xy=(1.0, p50s[1] + 0.65), xytext=(1.75, 7.65),
        ha="center", fontsize=7.2, fontweight="bold", color="#0f766e", linespacing=1.1,
        bbox=dict(boxstyle="round,pad=0.25", facecolor="#f0fdfa", edgecolor="#99f6e4", lw=0.8),
        arrowprops=dict(arrowstyle="->", color="#0f766e", lw=0.9),
    )

    ax.set_xticks(xa)
    ax.set_xticklabels([c[0] for c in w1_cases], fontsize=7.1)
    ax.set_ylim(0, max(p99s) * 1.26)
    ax.set_ylabel("W=1 空载端到端 RTT (µs, T=1, K=1.0)", fontsize=9.0)
    ax.set_title(f"(a) W=1 空载 RTT 拆解：仅 +{delta_ns:.0f} ns 主机税", fontsize=10.0, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=7.4, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel B: H=1 Single Host Core Single-Variable Ablation (Mpps + cyc/inst)
    # =========================================================================
    ax = axes[1]
    k_bm = ("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024, 0.0, False, True)
    k_syn = ("split_16_4", "direct_vec4", "synflood", "closed", 1, 16, 1024, 0.0, False, False)
    k_full = ("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024, 0.0, False, False)
    k_ip = ("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024, 0.0, True, False)

    ab_items = [
        ("MRV-280\nRoCEv2\n(H=1)", m280_h1["mpps"], m280_h1["cyc"], m280_h1["hbusy"], "#94a3b8"),
        ("MRV-282\n+batch_mmio\n(延迟发射)",
         med(grp, k_bm, lambda r: r["client"]["achieved_mrps"]),
         med(grp, k_bm, lambda r: r["host_all_cores_cycles_per_req"]),
         med(grp, k_bm, lambda r: r["host"]["busy_ns_per_req"]), "#d97706"),
        ("MRV-282\nSYN Flood\n(2²⁰ 流全改写)",
         med(grp, k_syn, lambda r: r["client"]["achieved_mrps"]),
         med(grp, k_syn, lambda r: r["host_all_cores_cycles_per_req"]),
         med(grp, k_syn, lambda r: r["host"]["busy_ns_per_req"]), "#0284c7"),
        ("MRV-282\nCached\n(全改写基线)",
         med(grp, k_full, lambda r: r["client"]["achieved_mrps"]),
         med(grp, k_full, lambda r: r["host_all_cores_cycles_per_req"]),
         med(grp, k_full, lambda r: r["host"]["busy_ns_per_req"]), "#0f766e"),
        ("MRV-282\n+dst_ip_only\n(Ensō 原版)",
         med(grp, k_ip, lambda r: r["client"]["achieved_mrps"]),
         med(grp, k_ip, lambda r: r["host_all_cores_cycles_per_req"]),
         med(grp, k_ip, lambda r: r["host"]["busy_ns_per_req"]), "#14b8a6"),
    ]

    xb = np.arange(len(ab_items))
    vals_b = [it[1] for it in ab_items]
    cols_b = [it[4] for it in ab_items]
    ax.bar(xb, vals_b, width=0.58, color=cols_b, edgecolor="#1e293b", lw=0.6, zorder=3)

    for i, (_, mpps, cyc, hb, _) in enumerate(ab_items):
        ax.text(xb[i], mpps + 1.8, f"{mpps:.1f}M\n{cyc:.1f} cyc",
                ha="center", va="bottom", fontsize=7.6, fontweight="bold" if i >= 2 else "normal",
                color="#0f172a", linespacing=1.08)
        ax.text(xb[i], mpps * 0.45, f"hB\n{hb:.1f}ns", ha="center", va="center",
                fontsize=7.3, fontweight="bold", color="#ffffff" if i != 0 else "#0f172a", linespacing=1.0)

    ax.set_xticks(xb)
    ax.set_xticklabels([it[0] for it in ab_items], fontsize=7.4)
    ax.set_ylim(0, max(vals_b) * 1.24)
    ax.set_ylabel("单主机核实测吞吐 (Mpps, H=1 @ 3.90 GHz)", fontsize=9.0)
    ax.set_title("(b) H=1 纯主机墙单变量消融 (H% ≥ 99.5%)", fontsize=10.0, fontweight="bold", pad=10)
    ax.set_axisbelow(True)

    # =========================================================================
    # Panel C: Multi-TX bk=0 BAR4/TAD Bistable Wall vs RawAdaptiveBackoff
    # =========================================================================
    ax = axes[2]
    k_h2_bk0 = ("split_16_4", "direct_v4_bk0", "cached", "closed", 2, 16, 1024, 0.0, False, False)
    k_h2_adp = ("split_16_4", "direct_vec4",   "cached", "closed", 2, 16, 1024, 0.0, False, False)
    k_h4_bk0 = ("split_16_4", "direct_v4_bk0", "cached", "closed", 4, 16, 1536, 0.0, False, False)
    k_h4_adp = ("split_16_4", "direct_vec4",   "cached", "closed", 4, 16, 1536, 0.0, False, False)
    ce_1536 = med(grp, ("16echo", "card_echo", "cached", "closed", 0, 24, 1536, 0.0, False, False),
                  lambda r: r["client"]["achieved_mrps"])

    def b4e_m(r):
        return r["card"]["bar4_empty_polls"] / max(r["card"]["wall_s"], 1e-6) / 1e6

    xc = np.array([0.0, 1.35])
    bw_c = 0.44
    bk0_vals = [med(grp, k_h2_bk0, lambda r: r["client"]["achieved_mrps"]),
                med(grp, k_h4_bk0, lambda r: r["client"]["achieved_mrps"])]
    adp_vals = [med(grp, k_h2_adp, lambda r: r["client"]["achieved_mrps"]),
                med(grp, k_h4_adp, lambda r: r["client"]["achieved_mrps"])]

    ax.axhline(ce_1536, color="#1e293b", linestyle="--", lw=1.4, zorder=2, label=f"card-echo 16c ({ce_1536:.1f}M)")
    ax.bar(xc - bw_c / 2 - 0.03, bk0_vals, width=bw_c, color="#dc2626", edgecolor="#1e293b", lw=0.6,
           label="bk=0 (无退避 4-TX 稳态墙)", zorder=3)
    ax.bar(xc + bw_c / 2 + 0.03, adp_vals, width=bw_c, color="#0f766e", edgecolor="#1e293b", lw=0.6,
           label="RawAdaptiveBackoff (2 µs)", zorder=3)

    for idx, (kb, ka) in enumerate([(k_h2_bk0, k_h2_adp), (k_h4_bk0, k_h4_adp)]):
        vb, va = bk0_vals[idx], adp_vals[idx]
        kb_k = med(grp, kb, lambda r: r["card"]["avg_lmt_batch"])
        ka_k = med(grp, ka, lambda r: r["card"]["avg_lmt_batch"])
        kb_e = med(grp, kb, b4e_m)
        ka_e = med(grp, ka, b4e_m)
        kb_p = med(grp, kb, lambda r: r["client"]["p50_us"])
        ka_p = med(grp, ka, lambda r: r["client"]["p50_us"])

        ax.text(xc[idx] - bw_c / 2 - 0.03, vb + 1.8,
                f"{vb:.1f}M\nK={kb_k:.1f}\np50={kb_p:.1f}µs",
                ha="center", va="bottom", fontsize=7.2, fontweight="bold", color="#b91c1c", linespacing=1.08)
        ax.text(xc[idx] - bw_c / 2 - 0.03, vb * 0.45,
                f"空轮询\n{kb_e:.0f}M/s", ha="center", va="center",
                fontsize=7.2, fontweight="bold", color="#ffffff", linespacing=1.0)

        ax.text(xc[idx] + bw_c / 2 + 0.03, va + 1.8,
                f"{va:.1f}M ({va/vb:.2f}×)\nK={ka_k:.1f} · p50={ka_p:.1f}µs",
                ha="center", va="bottom", fontsize=7.2, fontweight="bold", color="#0f766e", linespacing=1.08)
        ax.text(xc[idx] + bw_c / 2 + 0.03, va * 0.45,
                f"空轮询\n{ka_e:.1f}M/s", ha="center", va="center",
                fontsize=7.2, fontweight="bold", color="#ffffff", linespacing=1.0)

    ax.set_xticks(xc)
    ax.set_xticklabels(["H=2 (W=1024)\nsplit_16_4 Cached", "H=4 (W=1536)\nsplit_16_4 Cached"], fontsize=8.2)
    ax.set_xlim(-0.62, 2.02)
    ax.set_ylim(0, 114)
    ax.set_ylabel("实测端到端吞吐 (Mpps)", fontsize=9.0)
    ax.set_title("(c) 多 TX bk=0 稳态墙 vs 自适应退避归因", fontsize=10.0, fontweight="bold", pad=10)
    ax.legend(loc="upper left", fontsize=7.1, frameon=True, framealpha=0.94, edgecolor="#cbd5e1")
    ax.set_axisbelow(True)

    fig.suptitle(
        "MRV-282: 四域非复用 PMU 归因、H=1 单变量消融与多 TX 自适应退避解墙 (100.0% 采样率 · n=3 中位数)",
        fontsize=11.2, fontweight="bold", y=0.99,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.955])
    png = HERE / "mrv-282-bottleneck-pmu.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-282-bottleneck-pmu.svg")
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
