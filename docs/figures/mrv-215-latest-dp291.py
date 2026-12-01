"""MRV-215 Follow-up Figure: Latest MRV-291 DirectPush (raw-Ethernet, 1x64B MOVDIR64B,
zero-SFENCE, zero-ICRC) vs same-stack DPDK SDP (sdp_1), MRV-206 DirectPush, and
MRV-215 Kernel SDP on unmodified Memcached 1.6.45 (get8 / get128, Zipf, H=1 cpu40).

100% dynamically computed from:
  - logs/mrv215-2026-12-01/dp291_runs.jsonl
  - logs/mrv215-2026-12-01/runs.jsonl
  - logs/mrv206-2026-11-26/runs.jsonl
"""
import json
import statistics
from collections import defaultdict
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

import mrvplot

ROOT = Path(__file__).resolve().parents[2]
DP291_PATH = ROOT / "logs/mrv215-2026-12-01/dp291_runs.jsonl"
KERN_PATH = ROOT / "logs/mrv215-2026-12-01/runs.jsonl"
M206_PATH = ROOT / "logs/mrv206-2026-11-26/runs.jsonl"


def med(xs):
    return statistics.median(xs)


def main():
    r291 = [json.loads(l) for l in DP291_PATH.read_text().splitlines() if l.strip()]
    r215 = [json.loads(l) for l in KERN_PATH.read_text().splitlines() if l.strip()]
    r206 = [json.loads(l) for l in M206_PATH.read_text().splitlines() if l.strip()]

    for r in r291:
        assert r["verified"] and not r["errors"] and r["client"]["lost"] == 0 and r["client"]["bad"] == 0

    by291 = defaultdict(list)
    for r in r291:
        s = r["spec"]
        by291[(s["group"], s["workload"], s["dist"], s["topo"], s["W"], int(s["rate_krps"]))].append(r)

    by215 = defaultdict(list)
    for r in r215:
        by215[(r["section"], r["policy"], r["workload"], r["key_dist"], r.get("window", 0))].append(r)

    by206 = defaultdict(list)
    for r in r206:
        by206[(r["section"], r["policy"], r["workload"], r["key_dist"], r.get("window", 0))].append(r)

    C_KERN = "#6c757d"
    C_SDP = "#2b6cb0"
    C_DP_OLD = "#f59f00"
    C_DP_NEW = "#d9480f"

    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(13.6, 5.1), gridspec_kw={"width_ratios": [1.22, 1.0]})

    # ---------------- Panel A: Single-core get8/get128 Zipf Throughput (W=64 & W=4) ----------------
    cases = [
        ("get8 W=64\n(饱和)", "get8", 64, "sat"),
        ("get128 W=64\n(饱和)", "get128", 64, "sat"),
        ("get8 W=4\n(低并发)", "get8", 4, "loww"),
    ]
    x = np.arange(len(cases))
    w = 0.20

    v_kern, v_sdp, v_dp_old, v_dp_new = [], [], [], []
    c_dp_new = []
    for _, wl, win, grp in cases:
        k_rs = by215.get((grp, "kernel_napi", wl, "zipf", win), [])
        v_kern.append(med([r["client"]["achieved_mrps"] for r in k_rs]) if k_rs else 0.0)
        s_rs = by291[(grp, wl, "zipf", "sdp_1", win, 0)]
        v_sdp.append(med([r["client"]["mops"] for r in s_rs]))
        o_rs = by206.get((grp, "direct_safe", wl, "zipf", win), [])
        v_dp_old.append(med([r["client"]["achieved_mrps"] for r in o_rs]) if o_rs else 0.0)
        n_rs = by291[(grp, wl, "zipf", "split_1_1", win, 0)]
        v_dp_new.append(med([r["client"]["mops"] for r in n_rs]))
        c_dp_new.append(med([r["host"]["busy_ns_per_req"] * r["host"]["pmu"]["avg_ghz"] for r in n_rs]))

    ax1.bar(x - 1.5 * w, v_kern, w, label="Kernel SDP (NAPI, MRV-215)", color=C_KERN, edgecolor="black", linewidth=0.5)
    ax1.bar(x - 0.5 * w, v_sdp, w, label="DPDK SDP (sdp_1, MRV-291同栈)", color=C_SDP, edgecolor="black", linewidth=0.5)
    ax1.bar(x + 0.5 * w, v_dp_old, w, label="旧版 DirectPush (MRV-206 RoCE)", color=C_DP_OLD, edgecolor="black", linewidth=0.5)
    ax1.bar(x + 1.5 * w, v_dp_new, w, label="最新 DirectPush (MRV-291 1×MOVDIR64B)", color=C_DP_NEW, edgecolor="black", linewidth=0.5)

    ax1.set_ylim(0, 6.2)
    ax1.set_xticks(x)
    ax1.set_xticklabels([c[0] for c in cases], fontsize=9.8)
    ax1.set_ylabel("单核吞吐 (Mops，线性坐标)", fontsize=10)
    ax1.set_title("(a) 单核 Memcached 1.6.45 四代演进对比 (Zipf, cpu40)", fontsize=10.5, fontweight="bold")
    ax1.legend(loc="upper right", fontsize=8.0, frameon=True, framealpha=0.94)

    for i in range(len(cases)):
        if v_kern[i] > 0:
            ax1.text(x[i] - 1.5 * w, v_kern[i] + 0.08, f"{v_kern[i]:.3f}", ha="center", va="bottom", fontsize=7.6, color="#343a40")
        ax1.text(x[i] - 0.5 * w, v_sdp[i] + 0.08, f"{v_sdp[i]:.2f}", ha="center", va="bottom", fontsize=8.0, color="#1a4a7a", fontweight="bold")
        if v_dp_old[i] > 0:
            ax1.text(x[i] + 0.5 * w, v_dp_old[i] + 0.08, f"{v_dp_old[i]:.2f}", ha="center", va="bottom", fontsize=8.0, color="#b35c00", fontweight="bold")
        gain_sdp = (v_dp_new[i] / v_sdp[i] - 1.0) * 100.0
        extra = f"\n(+{gain_sdp:.0f}% vs SDP)"
        ax1.text(x[i] + 1.5 * w, v_dp_new[i] + 0.08, f"{v_dp_new[i]:.2f}{extra}", ha="center", va="bottom", fontsize=8.0, color="#a63200", fontweight="bold")

    # ---------------- Panel B: Open-loop Poisson get8 Zipf p50/p99 (sdp_1 vs split_1_1) ----------------
    rates_sdp = [500, 1000, 2000, 3000, 4000]
    rates_dp = [500, 1000, 2000, 3000, 4000]

    def get_pois(topo, rks):
        xs, p50s, p99s = [], [], []
        for rk in rks:
            rs = by291[("poisson", "get8", "zipf", topo, 512, rk)]
            if rs:
                xs.append(med([r["client"]["mops"] for r in rs]))
                p50s.append(med([r["client"]["p50_us"] for r in rs]))
                p99s.append(med([r["client"]["p99_us"] for r in rs]))
        return xs, p50s, p99s

    xs_s, p50_s, p99_s = get_pois("sdp_1", rates_sdp)
    xs_d, p50_d, p99_d = get_pois("split_1_1", rates_dp)

    ax2.plot(xs_s, p50_s, "-^", color=C_SDP, linewidth=2.0, markersize=6, label="DPDK SDP (sdp_1) p50")
    ax2.plot(xs_s, p99_s, "--^", color=C_SDP, linewidth=1.4, markersize=5, alpha=0.75, label="DPDK SDP (sdp_1) p99")
    ax2.plot(xs_d, p50_d, "-D", color=C_DP_NEW, linewidth=2.2, markersize=6, label="最新 DirectPush (split_1_1) p50")
    ax2.plot(xs_d, p99_d, "--D", color=C_DP_NEW, linewidth=1.5, markersize=5, alpha=0.80, label="最新 DirectPush (split_1_1) p99")

    # Annotate 4.0 Mops gap
    ax2.annotate(
        f"4.0M: p50 {p50_s[-1]:.1f}→{p50_d[-1]:.1f}µs (-{(1-p50_d[-1]/p50_s[-1])*100:.0f}%)\np99 {p99_s[-1]:.1f}→{p99_d[-1]:.1f}µs (-{(1-p99_d[-1]/p99_s[-1])*100:.0f}%)",
        xy=(xs_d[-1], p99_d[-1]), xytext=(1.65, 34.0),
        arrowprops=dict(arrowstyle="->", color="#a63200", lw=1.2),
        fontsize=8.3, fontweight="bold", color="#a63200",
        bbox=dict(boxstyle="round,pad=0.3", fc="#fff5f0", ec="#d9480f", alpha=0.95),
    )

    ax2.set_xlim(0.2, 4.35)
    ax2.set_ylim(0, 65)
    ax2.set_xlabel("实测吞吐 (Mops)", fontsize=10)
    ax2.set_ylabel("端到端延迟 (µs)", fontsize=10)
    ax2.set_title("(b) get8 (Zipf) 开环泊松延迟：最新 DirectPush vs DPDK SDP", fontsize=10.5, fontweight="bold")
    ax2.legend(loc="upper left", fontsize=8.0, frameon=True, framealpha=0.94)

    fig.suptitle(
        "MRV-215 补充：最新 MRV-291 DirectPush（1×64B MOVDIR64B、零 SFENCE/ICRC）在原版 Memcached 1.6.45 上的实测提升",
        fontsize=11.4, fontweight="bold", y=0.995,
    )
    out = mrvplot.save(fig, "mrv-215-latest-dp291")
    print(f"Saved {out}")


if __name__ == "__main__":
    main()
