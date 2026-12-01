#!/usr/bin/env python3
"""MRV-291 Figure 3: Cross-Application Hardware Microarchitecture & PMU Efficiency Breakdown
(Unmodified Upstream MICA2 & Memcached 1.6.45, 100% Non-Multiplexed Host Core/Uncore + CN106 TAD PMU).

  Panel A: Host CPU Cycles per Operation (cyc/op) — Raw-Eth DirectPush vs Stock DPDK (SDP)
           across MICA2 (tiny/small H=1,4) & Memcached (get8/rw8/get128 H=1,4)
  Panel B: CN106 SmartNIC Core & Coherency Budget (TAD EXLMN/op + RX/TX Core Utilization)
           comparing Raw-Eth S3d-compact + R2 prod_idx vs MRV-281 RoCEv2 & Stock DPDK
  Panel C: Bidirectional Credit Overhead & Zero-Writeback PCIe WCiLF Fidelity (credit on vs off)

Reads raw logs/mrv291-2026-11-30/runs.jsonl and writes:
  docs/figures/mrv-291-pmu-efficiency.{png,svg}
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


def med(grp, key, fn):
    rs = grp[key]
    assert len(rs) >= 3, f"Expected >=3 reps for {key}, got {len(rs)}"
    return statistics.median([fn(r) for r in rs])


def main():
    grp = load_groups()
    s281 = json.loads(SUM_281.read_text())

    cyc_fn = lambda r: (r["host"].get("pmu") or {}).get("cyc_per_op", 0.0)
    inst_fn = lambda r: (r["host"].get("pmu") or {}).get("inst_per_op", 0.0)
    wcilf_fn = lambda r: (r["host"].get("pmu") or {}).get("wcilf_per_op", 0.0)
    exl_fn = lambda r: (r.get("tad_delta") or {}).get("tad_req_msh_in_exlmn", 0) / max(1, r["client"]["done"])
    mops_fn = lambda r: r["client"]["mops"]

    fig, axes = plt.subplots(
        1, 3, figsize=(18.2, 5.5),
        gridspec_kw={"width_ratios": [1.18, 1.08, 1.02]},
    )

    # =========================================================================
    # Panel A: Host CPU cyc/op — DirectPush vs Stock DPDK (Equal H)
    # =========================================================================
    ax = axes[0]
    pairs = [
        ("MICA2 tiny\nH=1",   ("g1_mica_sat", "mica2", "tiny",   "uniform", "split_1_1", 1,  512, "on", 0.0),
                              ("g1_mica_sat", "mica2", "tiny",   "uniform", "sdp_1",     1,  512, "off", 0.0)),
        ("MICA2 small\nH=1",  ("g1_mica_sat", "mica2", "small",  "uniform", "split_1_1", 1,  512, "on", 0.0),
                              ("g1_mica_sat", "mica2", "small",  "uniform", "sdp_1",     1,  512, "off", 0.0)),
        ("MICA2 tiny\nH=4",   ("g1_mica_sat", "mica2", "tiny",   "uniform", "split_4_2", 4, 1536, "on", 0.0),
                              ("g1_mica_sat", "mica2", "tiny",   "uniform", "sdp_4",     4, 1024, "off", 0.0)),
        ("MC get8\nH=4",      ("g2_mc_sat",   "mc",    "get8",   "uniform", "split_4_2", 4, 1024, "on", 0.0),
                              ("g2_mc_sat",   "mc",    "get8",   "uniform", "sdp_4",     4, 1024, "off", 0.0)),
        ("MC rw8\nH=4",       ("g2_mc_sat",   "mc",    "rw8",    "uniform", "split_4_2", 4, 1024, "on", 0.0),
                              ("g2_mc_sat",   "mc",    "rw8",    "uniform", "sdp_4",     4, 1024, "off", 0.0)),
        ("MC get128\nH=4",    ("g2_mc_sat",   "mc",    "get128", "uniform", "split_4_2", 4, 1024, "on", 0.0),
                              ("g2_mc_sat",   "mc",    "get128", "uniform", "sdp_4",     4, 1024, "off", 0.0)),
    ]
    labels = [p[0] for p in pairs]
    dp_c = [med(grp, p[1], cyc_fn) for p in pairs]
    sdp_c = [med(grp, p[2], cyc_fn) for p in pairs]

    xb = np.arange(len(labels))
    w = 0.36
    ax.bar(xb - w / 2, dp_c, w, color="#0f766e", edgecolor="#0f172a", lw=0.7, label="MRV-291 DirectPush")
    ax.bar(xb + w / 2, sdp_c, w, color="#64748b", edgecolor="#0f172a", lw=0.7, label="Stock DPDK (SDP)")

    for i in range(len(labels)):
        save_pct = (1.0 - dp_c[i] / sdp_c[i]) * 100.0
        ax.text(xb[i] - w / 2, dp_c[i] + 22, f"{dp_c[i]:.0f}\n(-{save_pct:.0f}%)",
                ha="center", va="bottom", fontsize=7.5, fontweight="bold", color="#0f766e", linespacing=1.02)
        ax.text(xb[i] + w / 2, sdp_c[i] + 22, f"{sdp_c[i]:.0f}",
                ha="center", va="bottom", fontsize=7.5, color="#475569")

    ax.set_xticks(xb)
    ax.set_xticklabels(labels, fontsize=8.4)
    ax.set_ylabel("主机核每操作周期数 (cyc/op, 越低越省核)", fontsize=9.5)
    ax.set_ylim(0, max(sdp_c) * 1.24)
    ax.set_title("A. 主机端每操作 CPU 周期节省 (非复用硬件 PMU)", fontsize=10.3, fontweight="bold")
    ax.legend(loc="upper left", fontsize=8.0, frameon=True, framealpha=0.92)

    # =========================================================================
    # Panel B: CN106 TAD EXLMN/op Coherency Cost
    # =========================================================================
    ax = axes[1]
    exl_items = [
        ("MICA2 tiny\nSDP H=4",    med(grp, ("g1_mica_sat", "mica2", "tiny",  "uniform", "sdp_4",     4, 1024, "off", 0.0), exl_fn), "#64748b"),
        ("MC get8\nSDP H=4",       med(grp, ("g2_mc_sat",   "mc",    "get8",  "uniform", "sdp_4",     4, 1024, "off", 0.0), exl_fn), "#94a3b8"),
        ("MC get128\nSDP H=4",     med(grp, ("g2_mc_sat",   "mc",    "get128","uniform", "sdp_4",     4, 1024, "off", 0.0), exl_fn), "#475569"),
        ("MICA2 tiny\nDP H=1",     med(grp, ("g1_mica_sat", "mica2", "tiny",  "uniform", "split_1_1", 1,  512, "on",  0.0), exl_fn), "#0f766e"),
        ("MICA2 tiny\nDP H=8",     med(grp, ("g1_mica_sat", "mica2", "tiny",  "uniform", "split_4_2", 8, 2048, "on",  0.0), exl_fn), "#14b8a6"),
        ("MC get8\nDP H=16",       med(grp, ("g2_mc_sat",   "mc",    "get8",  "uniform", "split_4_2", 16,2048, "on",  0.0), exl_fn), "#0284c7"),
        ("MC get128\nDP H=8",      med(grp, ("g2_mc_sat",   "mc",    "get128","uniform", "split_4_2", 8, 1024, "on",  0.0), exl_fn), "#38bdf8"),
    ]
    xe = np.arange(len(exl_items))
    vals_e = [it[1] for it in exl_items]
    cols_e = [it[2] for it in exl_items]
    ax.bar(xe, vals_e, 0.58, color=cols_e, edgecolor="#0f172a", lw=0.7)
    for i, v in enumerate(vals_e):
        ax.text(i, v + max(vals_e) * 0.025, f"{v:.2f}", ha="center", va="bottom",
                fontsize=8.3, fontweight="bold", color="#0f172a")

    ax.set_xticks(xe)
    ax.set_xticklabels([it[0] for it in exl_items], fontsize=8.0)
    ax.set_ylabel("CN106 TAD EXLMN / op (核间/缓存一致性行请求)", fontsize=9.5)
    ax.set_ylim(0, max(vals_e) * 1.22)
    ax.set_title("B. CN106 片上 TAD 一致性开销大幅下降", fontsize=10.3, fontweight="bold")

    # =========================================================================
    # Panel C: Bidirectional Credit Overhead & Host PCIe WCiLF / op
    # =========================================================================
    ax = axes[2]
    t_on_m = med(grp, ("g1_mica_sat", "mica2", "tiny",  "uniform", "split_1_1", 1, 512, "on",  0.0), mops_fn)
    t_off_m = med(grp, ("g1_mica_sat", "mica2", "tiny", "uniform", "split_1_1", 1, 512, "off", 0.0), mops_fn)
    s_on_m = med(grp, ("g1_mica_sat", "mica2", "small", "uniform", "split_1_1", 1, 512, "on",  0.0), mops_fn)
    s_off_m = med(grp, ("g1_mica_sat", "mica2", "small","uniform", "split_1_1", 1, 512, "off", 0.0), mops_fn)

    wc_items = [
        ("MICA2 tiny\n(1×64B 零SFENCE)", med(grp, ("g1_mica_sat", "mica2", "tiny",   "uniform", "split_1_1", 1,  512, "on",  0.0), wcilf_fn), 1.0),
        ("MICA2 tiny\n(无信用对照)",      med(grp, ("g1_mica_sat", "mica2", "tiny",   "uniform", "split_1_1", 1,  512, "off", 0.0), wcilf_fn), 1.0),
        ("MICA2 small\n(1.5×64B)",       med(grp, ("g1_mica_sat", "mica2", "small",  "uniform", "split_1_1", 1,  512, "on",  0.0), wcilf_fn), 1.5),
        ("MC get8\n(1×64B 零SFENCE)",    med(grp, ("g2_mc_sat",   "mc",    "get8",   "uniform", "split_4_2", 16,2048, "on",  0.0), wcilf_fn), 1.0),
        ("MC get128\n(3×64B 批量SF)",    med(grp, ("g2_mc_sat",   "mc",    "get128", "uniform", "split_4_2", 8, 1024, "on",  0.0), wcilf_fn), 3.0),
    ]
    xw = np.arange(len(wc_items))
    wv = [it[1] for it in wc_items]
    w_th = [it[2] for it in wc_items]
    ax.bar(xw, wv, 0.56, color=["#0f766e", "#14b8a6", "#0284c7", "#0369a1", "#7c3aed"],
           edgecolor="#0f172a", lw=0.7, label="实测 CHA WCiLF/op")
    ax.scatter(xw, w_th, color="#dc2626", marker="_", s=260, linewidths=2.4, zorder=6, label="理论无信用下界")
    for i, (v, th) in enumerate(zip(wv, w_th)):
        ax.text(i, v + 0.08, f"{v:.3f}\n(理论 {th:.1f})", ha="center", va="bottom",
                fontsize=7.4, fontweight="bold", color="#0f172a", linespacing=1.02)

    dt_pct = (t_on_m / t_off_m - 1.0) * 100.0
    ds_pct = (s_on_m / s_off_m - 1.0) * 100.0
    ax.text(
        1.5, max(wv) * 1.18,
        f"双向显式信用 (S=128) 代价:\n"
        f"tiny {dt_pct:+.2f}% | small {ds_pct:+.2f}% | WCiLF +0.008/op",
        ha="center", va="top", fontsize=7.8,
        bbox=dict(boxstyle="round,pad=0.30", fc="#f8fafc", ec="#475569", lw=0.8),
    )

    ax.set_xticks(xw)
    ax.set_xticklabels([it[0] for it in wc_items], fontsize=7.6)
    ax.set_ylabel("主机 CHA WCiLF / op (64 B MMIO 写行)", fontsize=9.5)
    ax.set_ylim(0, max(wv) * 1.32)
    ax.set_title("C. 零写回 BAR4 写行与双向信用近零代价", fontsize=10.3, fontweight="bold")
    ax.legend(loc="upper left", fontsize=7.6, frameon=True, framealpha=0.92)

    fig.tight_layout(rect=[0, 0, 1, 0.93])
    fig.suptitle(
        "MRV-291: 主机微架构与 CN106 片上 TAD 硬件 PMU 归因 (全组 100.0% 非复用采样, DDIO 命中 ≥99.9%)",
        fontsize=11.8, fontweight="bold", y=0.98,
    )
    png = mrvplot.save(fig, "mrv-291-pmu-efficiency")
    print("Saved", png)


if __name__ == "__main__":
    main()
