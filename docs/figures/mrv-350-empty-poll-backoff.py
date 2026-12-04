#!/usr/bin/env python3
"""Plot MRV-350 empty-poll backoff ablation: 4C --read-8b B=1 W=2048 throughput vs W=1 RTT latency."""
import json
import statistics
from collections import defaultdict
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

REPO = Path(__file__).resolve().parents[2]
LOG = REPO / "logs/mrv-350-2026-12-04/empty_poll_backoff.jsonl"
OUT_PNG = REPO / "docs/figures/mrv-350-empty-poll-backoff.png"
OUT_SVG = REPO / "docs/figures/mrv-350-empty-poll-backoff.svg"

BACKOFFS = ["none", "yield", "isb1", "isb4", "isb16"]
X = np.arange(len(BACKOFFS))


def load_grouped(path: Path):
    g = defaultdict(list)
    with path.open() as f:
        for line in f:
            r = json.loads(line)
            g[r["exp"]].append(r)
    return g


def msd(rows, key):
    vals = [r[key] for r in rows]
    return statistics.mean(vals), (statistics.stdev(vals) if len(vals) > 1 else 0.0)


def series(g, prefix, key):
    ms, ss = [], []
    for bo in BACKOFFS:
        m, s = msd(g[f"{prefix}_{bo}"], key)
        ms.append(m)
        ss.append(s)
    return np.array(ms), np.array(ss)


def main():
    g = load_grouped(LOG)

    plt.rcParams.update({
        "font.size": 9.3,
        "axes.titlesize": 10.2,
        "axes.titleweight": "bold",
        "axes.labelsize": 9.3,
        "legend.fontsize": 7.8,
        "axes.grid": True,
        "grid.alpha": 0.28,
        "grid.linestyle": "--",
        "axes.spines.top": False,
        "axes.spines.right": False,
    })

    fig, (ax_tput, ax_pareto, ax_cha) = plt.subplots(1, 3, figsize=(15.4, 4.9), dpi=220)

    c_wb = "#d62728"
    c_nc1 = "#1f77b4"
    c_nc4 = "#2ca02c"

    # ---------------- Panel (a): Open-Loop Throughput vs Backoff ----------------
    for tag, label, color, marker in [
        ("nc_u1", "MT_NORMAL_NC u1 (1×ldr)", c_nc1, "D"),
        ("nc_u4", "MT_NORMAL_NC u4 (4×ldr)", c_nc4, "s"),
        ("wb_u1", "Normal-WB u1 (ldar)", c_wb, "o"),
    ]:
        m, s = series(g, f"open_c4_{tag}", "mpps")
        ax_tput.errorbar(X, m, yerr=s, label=label, color=color, marker=marker,
                         lw=2.2, ms=6.2, capsize=3)

    ax_tput.annotate("+12.7% @ yield\n(81.8 vs 72.6)", xy=(1, 81.8), xytext=(0.15, 92.0),
                     fontsize=7.8, fontweight="bold", color=c_nc1,
                     arrowprops=dict(arrowstyle="->", color=c_nc1, lw=1.1))
    ax_tput.annotate("+44.2% @ isb16\n(104.7 = 2.11× WB)", xy=(4, 104.7), xytext=(2.05, 102.5),
                     fontsize=7.9, fontweight="bold", color=c_nc1,
                     arrowprops=dict(arrowstyle="->", color=c_nc1, lw=1.1))
    ax_tput.annotate("WB flat 49.6→49.7 Mpps\n(0% gain despite 34× fewer polls!)",
                     xy=(3, 49.6), xytext=(0.45, 37.5),
                     fontsize=7.6, fontweight="bold", color=c_wb,
                     arrowprops=dict(arrowstyle="->", color=c_wb, lw=1.1))

    ax_tput.set_title("(a) 4C 8 B Open-Loop Throughput (B=1, W=2048)")
    ax_tput.set_xticks(X)
    ax_tput.set_xticklabels(BACKOFFS)
    ax_tput.set_xlabel("Empty-Poll Backoff Instruction")
    ax_tput.set_ylabel("Throughput (Mpps)")
    ax_tput.set_ylim(32, 114)
    ax_tput.legend(loc="upper left", framealpha=0.92)

    # ---------------- Panel (b): Pareto Frontier (Mpps vs W=1 RTT p50) ----------------
    offsets = {
        ("nc_u1", "none"): (-12, -13),
        ("nc_u1", "yield"): (-26, 7),
        ("nc_u1", "isb1"): (-26, -3),
        ("nc_u1", "isb4"): (6, -9),
        ("nc_u1", "isb16"): (-32, -14),
        ("nc_u4", "none"): (5, -8),
        ("nc_u4", "yield"): (-30, -3),
        ("nc_u4", "isb1"): (-24, 6),
        ("nc_u4", "isb4"): (-10, 7),
        ("nc_u4", "isb16"): (-26, 7),
        ("wb_u1", "none"): (-18, -13),
        ("wb_u1", "yield"): (-10, 7),
        ("wb_u1", "isb1"): (4, -13),
        ("wb_u1", "isb4"): (-8, 8),
        ("wb_u1", "isb16"): (-30, 8),
    }
    for tag, label, color, marker in [
        ("nc_u1", "MT_NORMAL_NC u1", c_nc1, "D"),
        ("nc_u4", "MT_NORMAL_NC u4", c_nc4, "s"),
        ("wb_u1", "Normal-WB u1", c_wb, "o"),
    ]:
        tputs, _ = series(g, f"open_c4_{tag}", "mpps")
        p50s, _ = series(g, f"rtt_c4_{tag}", "p50_ns")
        ax_pareto.plot(p50s, tputs, color=color, marker=marker, lw=2.1, ms=6.2, label=label)
        for bo, x_val, y_val in zip(BACKOFFS, p50s, tputs):
            dx, dy = offsets[(tag, bo)]
            ax_pareto.annotate(bo, xy=(x_val, y_val), xytext=(dx, dy),
                               textcoords="offset points", fontsize=7.2, color=color,
                               fontweight="bold" if bo in ("yield", "isb16") else "normal")

    ax_pareto.annotate("WB: +105 ns RTT,\n0% Mpps gain",
                       xy=(955, 49.6), xytext=(945, 36.5),
                       fontsize=7.5, fontweight="bold", color=c_wb,
                       arrowprops=dict(arrowstyle="->", color=c_wb, lw=1.0))
    ax_pareto.annotate("NC u1: +88 ns RTT\nfor +44% Mpps!",
                       xy=(1028.5, 104.7), xytext=(944, 101.5),
                       fontsize=7.6, fontweight="bold", color=c_nc1,
                       arrowprops=dict(arrowstyle="->", color=c_nc1, lw=1.0))

    ax_pareto.set_title("(b) Throughput vs W=1 RTT Latency Trade-off")
    ax_pareto.set_xlabel("Closed-Loop W=1 RTT p50 (ns)  [lower is better ←]")
    ax_pareto.set_ylabel("Open-Loop Throughput (Mpps)  [higher ↑]")
    ax_pareto.set_xlim(874, 1048)
    ax_pareto.set_ylim(32, 114)
    ax_pareto.legend(loc="upper left", framealpha=0.92)

    # ---------------- Panel (c): Mechanism (CHA Occupancy & Empty Polls) ----------------
    ax_l2 = ax_cha.twinx()
    ax_l2.spines["top"].set_visible(False)

    for tag, label, color, marker in [
        ("wb_u1", "WB u1: CHA occ (L2inv=0.84–0.91)", c_wb, "o"),
        ("nc_u4", "NC u4: CHA occ (L2inv=0.0003)", c_nc4, "s"),
        ("nc_u1", "NC u1: CHA occ (L2inv=0.0002)", c_nc1, "D"),
    ]:
        m, s = series(g, f"open_c4_{tag}", "cha_wcilf_occ_avg")
        ax_cha.errorbar(X, m, yerr=s, label=label, color=color, marker=marker,
                        lw=2.1, ms=5.8, capsize=2.8)

    wb_emp, _ = series(g, "open_c4_wb_u1", "empty_polls_per_pkt")
    nc1_emp, _ = series(g, "open_c4_nc_u1", "empty_polls_per_pkt")
    ax_l2.plot(X, wb_emp, color=c_wb, ls=":", marker="x", lw=1.5, ms=5.5, alpha=0.85,
               label="WB u1: empty polls/pkt (right)")
    ax_l2.plot(X, nc1_emp, color=c_nc1, ls=":", marker="+", lw=1.5, ms=6.0, alpha=0.85,
               label="NC u1: empty polls/pkt (right)")

    ax_cha.annotate("CHA drops 449→315\nwhen NC empty polls cut 15×",
                    xy=(4, 315.4), xytext=(1.55, 345),
                    fontsize=7.4, fontweight="bold", color=c_nc1,
                    bbox=dict(boxstyle="round,pad=0.2", fc="white", ec=c_nc1, alpha=0.92, lw=0.7),
                    arrowprops=dict(arrowstyle="->", color=c_nc1, lw=1.0))

    ax_cha.set_title("(c) Why Backoff Helps NC but Not WB")
    ax_cha.set_xticks(X)
    ax_cha.set_xticklabels(BACKOFFS)
    ax_cha.set_xlabel("Empty-Poll Backoff Instruction")
    ax_cha.set_ylabel("Avg Host CHA WCILF Occupancy")
    ax_l2.set_ylabel("Open-Loop Empty Polls / Packet", color="#555555")
    ax_cha.set_ylim(175, 610)
    ax_l2.set_ylim(-5.5, 17.5)
    ax_l2.set_yticks([0, 3, 6, 9, 12, 15])

    h1, l1 = ax_cha.get_legend_handles_labels()
    h2, l2 = ax_l2.get_legend_handles_labels()
    ax_cha.legend(h1 + h2, l1 + l2, loc="lower left", ncol=1, framealpha=0.94, fontsize=6.7)

    fig.suptitle(
        "MRV-350: Empty-Poll Backoff (none / yield / isb1 / isb4 / isb16) on 4C 8 B-Read — Throughput vs W=1 RTT (n=3, lost=0)",
        fontsize=10.6,
        fontweight="bold",
        y=0.985,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.94])
    OUT_PNG.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(OUT_PNG, dpi=220)
    fig.savefig(OUT_SVG)
    print(f"Wrote {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
