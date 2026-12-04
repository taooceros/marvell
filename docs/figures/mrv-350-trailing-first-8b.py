#!/usr/bin/env python3
"""Plot MRV-350 8 B-only trailing-word read (w7 ldr) vs 64 B full read (W=2048, credit_step=64, --tx-mode none --tx-no-sfence)."""
import json
import statistics
from collections import defaultdict
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

REPO = Path(__file__).resolve().parents[2]
LOG_8B = REPO / "logs/mrv-350-2026-12-04/trailing_first_8b_w2048.jsonl"
LOG_64B = REPO / "logs/mrv-350-2026-12-04/trailing_first_cleanhost_w2048.jsonl"
OUT_PNG = REPO / "docs/figures/mrv-350-trailing-first-8b.png"
OUT_SVG = REPO / "docs/figures/mrv-350-trailing-first-8b.svg"

BATCHES = [1, 4, 16, 64]
X = np.arange(len(BATCHES))


def load_grouped(path: Path):
    g = defaultdict(list)
    with path.open() as f:
        for line in f:
            r = json.loads(line)
            g[r["exp"]].append(r)
    return g


def mean_sd(rows, key):
    vals = [r[key] for r in rows]
    return statistics.mean(vals), (statistics.stdev(vals) if len(vals) > 1 else 0.0)


def series_vals(g, prefix, key, batches=BATCHES):
    means, sds = [], []
    for b in batches:
        m, s = mean_sd(g[f"{prefix}_w2048_b{b}"], key)
        means.append(m)
        sds.append(s)
    return np.array(means), np.array(sds)


def main():
    g8 = load_grouped(LOG_8B)
    g64 = load_grouped(LOG_64B)

    plt.rcParams.update({
        "font.size": 9.5,
        "axes.titlesize": 10.5,
        "axes.titleweight": "bold",
        "axes.labelsize": 9.5,
        "legend.fontsize": 8.0,
        "axes.grid": True,
        "grid.alpha": 0.28,
        "grid.linestyle": "--",
        "axes.spines.top": False,
        "axes.spines.right": False,
    })

    fig, axes = plt.subplots(2, 2, figsize=(12.2, 8.2), dpi=220)
    (ax_c1, ax_c4), (ax_cha, ax_coh) = axes

    c_wb = "#d62728"
    c_nc1 = "#1f77b4"
    c_nc4 = "#2ca02c"
    c_nc8 = "#9467bd"

    # ---------------- Panel (a): 1C Throughput ----------------
    for prefix, label, color, marker in [
        ("r8b_c1_wb_u1", "8 B  Normal-WB u1 (ldar)", c_wb, "o"),
        ("r8b_c1_nc_u4", "8 B  MT_NORMAL_NC u4 (4×ldr)", c_nc4, "s"),
        ("r8b_c1_nc_u8", "8 B  MT_NORMAL_NC u8 (8×ldr)", c_nc8, "^"),
        ("r8b_c1_nc_u1", "8 B  MT_NORMAL_NC u1 (1×ldr)", c_nc1, "D"),
    ]:
        m, s = series_vals(g8, prefix, "mpps")
        ax_c1.errorbar(X, m, yerr=s, label=label, color=color, marker=marker,
                       lw=2.2, ms=6.2, capsize=3)

    for prefix, label, color in [
        ("ch_c1_wb_u1", "64 B Normal-WB u1 (56.9 Mpps)", c_wb),
        ("ch_c1_nc_adaptu4", "64 B NC adapt-u4 (42.4 Mpps)", c_nc4),
        ("ch_c1_nc_u1", "64 B NC u1 (30.5 Mpps)", c_nc1),
    ]:
        ref = statistics.mean(
            statistics.mean(r["mpps"] for r in g64[f"{prefix}_w2048_b{b}"])
            for b in [1, 16, 64]
        )
        ax_c1.axhline(ref, color=color, ls="--", lw=1.25, alpha=0.65, label=label)

    ax_c1.axhline(133.0, color="#444444", ls=":", lw=1.2, alpha=0.8)
    ax_c1.text(0.05, 134.8, "1-host-core TX ceiling (~133 Mpps, 29.2 cyc/pkt)",
               fontsize=7.8, color="#444444")

    ax_c1.annotate("3.13× vs 64 B", xy=(3, 95.4), xytext=(2.18, 79.5),
                   fontsize=8.2, fontweight="bold", color=c_nc1,
                   arrowprops=dict(arrowstyle="->", color=c_nc1, lw=1.1))
    ax_c1.annotate("2.72× vs 64 B", xy=(2, 115.4), xytext=(0.95, 106.0),
                   fontsize=8.2, fontweight="bold", color=c_nc4,
                   arrowprops=dict(arrowstyle="->", color=c_nc4, lw=1.1))
    ax_c1.annotate("2.35× → host ceiling", xy=(3, 133.1), xytext=(1.55, 122.0),
                   fontsize=8.0, fontweight="bold", color=c_wb,
                   arrowprops=dict(arrowstyle="->", color=c_wb, lw=1.1))

    ax_c1.set_title("(a) 1 Card Core (1C): 8 B-Only vs 64 B Full Read")
    ax_c1.set_xticks(X)
    ax_c1.set_xticklabels([f"B={b}" for b in BATCHES])
    ax_c1.set_ylabel("Throughput (Mpps)")
    ax_c1.set_ylim(20, 146)
    ax_c1.legend(loc="lower right", ncol=1, framealpha=0.92, fontsize=7.4)

    # ---------------- Panel (b): 4C Throughput ----------------
    for prefix, label, color, marker in [
        ("r8b_c4_nc_u1", "8 B  4C NC u1 (1×ldr)", c_nc1, "D"),
        ("r8b_c4_nc_u4", "8 B  4C NC u4 (4×ldr static)", c_nc4, "s"),
        ("r8b_c4_nc_u8", "8 B  4C NC u8 (8×ldr static)", c_nc8, "^"),
        ("r8b_c4_wb_u1", "8 B  4C WB u1 (ldar)", c_wb, "o"),
    ]:
        m, s = series_vals(g8, prefix, "mpps")
        ax_c4.errorbar(X, m, yerr=s, label=label, color=color, marker=marker,
                       lw=2.2, ms=6.2, capsize=3)

    m64_nc, _ = series_vals(g64, "ch_c4_nc_u1", "mpps")
    m64_wb, _ = series_vals(g64, "ch_c4_wb_u1", "mpps")
    ax_c4.plot(X, m64_nc, color=c_nc1, ls="--", lw=1.4, alpha=0.65,
               label="64 B 4C NC u1 (flat 119.5, empty/p=0.04)")
    ax_c4.plot(X, m64_wb, color=c_wb, ls="--", lw=1.4, alpha=0.65,
               label="64 B 4C WB u1 (62.8→132.3)")

    ax_c4.axhline(133.0, color="#444444", ls=":", lw=1.2, alpha=0.8)
    ax_c4.annotate("2.06× vs 8 B WB\n(100.7 vs 48.9)", xy=(1, 100.65), xytext=(0.10, 104.0),
                   fontsize=8.1, fontweight="bold", color=c_nc1,
                   arrowprops=dict(arrowstyle="->", color=c_nc1, lw=1.1))
    ax_c4.annotate("4C WB collapses 2.5× below 1C!\n(48.4 vs 120.3; empty/p=20–22)",
                   xy=(0, 48.4), xytext=(0.02, 24.5),
                   fontsize=7.6, fontweight="bold", color=c_wb,
                   arrowprops=dict(arrowstyle="->", color=c_wb, lw=1.1))

    ax_c4.set_title("(b) 4 Card Cores (4C): Frontier-Starved Polling Storm")
    ax_c4.set_xticks(X)
    ax_c4.set_xticklabels([f"B={b}" for b in BATCHES])
    ax_c4.set_ylabel("Throughput (Mpps)")
    ax_c4.set_ylim(20, 146)
    ax_c4.legend(loc="lower right", ncol=1, framealpha=0.92, fontsize=7.4)

    # ---------------- Panel (c): Host CHA WCILF Occupancy (4C + 1C ref) ----------------
    for prefix, label, color, marker, ls in [
        ("r8b_c4_wb_u1", "8 B 4C WB u1", c_wb, "o", "-"),
        ("r8b_c4_nc_u4", "8 B 4C NC u4 (static)", c_nc4, "s", "-"),
        ("r8b_c4_nc_u8", "8 B 4C NC u8 (static)", c_nc8, "^", "-"),
        ("r8b_c4_nc_u1", "8 B 4C NC u1", c_nc1, "D", "-"),
        ("r8b_c1_wb_u1", "8 B 1C WB u1 (ref)", c_wb, "o", "--"),
        ("r8b_c1_nc_u1", "8 B 1C NC u1 (ref, 9.8)", c_nc1, "D", "--"),
    ]:
        m, s = series_vals(g8, prefix, "cha_wcilf_occ_avg")
        ax_cha.errorbar(X, m, yerr=s, label=label, color=color, marker=marker,
                        ls=ls, lw=2.0 if ls == "-" else 1.35, ms=5.5, capsize=2.5,
                        alpha=1.0 if ls == "-" else 0.7)

    ax_cha.annotate("Static u4/u8 flood TAD\nwith 4×/8× empty NC reads\n(CHA=277–285 at B=64)",
                    xy=(3, 276.7), xytext=(1.75, 165),
                    fontsize=7.6, fontweight="bold", color=c_nc4,
                    bbox=dict(boxstyle="round,pad=0.22", fc="white", ec=c_nc4, alpha=0.92, lw=0.7),
                    arrowprops=dict(arrowstyle="->", color=c_nc4, lw=1.1))
    ax_cha.set_title("(c) Host CHA WCILF Occupancy (PCIe Write Backpressure)")
    ax_cha.set_xticks(X)
    ax_cha.set_xticklabels([f"B={b}" for b in BATCHES])
    ax_cha.set_ylabel("Avg CHA WCILF Occupancy (entries)")
    ax_cha.set_ylim(-15, 620)
    ax_cha.legend(loc="upper right", ncol=2, framealpha=0.92, fontsize=7.3)

    # ---------------- Panel (d): Card Coherence & TAD Contention (4C) ----------------
    w = 0.20
    m_wb_l2, _ = series_vals(g8, "r8b_c4_wb_u1", "l2d_inval_per_pkt")
    m_wb_ex, _ = series_vals(g8, "r8b_c4_wb_u1", "exlmn_per_pkt")
    m_nc1_ex, _ = series_vals(g8, "r8b_c4_nc_u1", "exlmn_per_pkt")
    m_nc4_ex, _ = series_vals(g8, "r8b_c4_nc_u4", "exlmn_per_pkt")
    m_nc1_l2, _ = series_vals(g8, "r8b_c4_nc_u1", "l2d_inval_per_pkt")

    ax_coh.bar(X - 1.5 * w, m_wb_l2, width=w, color=c_wb, alpha=0.88,
               label="4C WB u1: L2D_INVAL / pkt")
    ax_coh.bar(X - 0.5 * w, m_wb_ex, width=w, color="#ff9896", edgecolor=c_wb, lw=0.8,
               label="4C WB u1: TAD_EXLMN / pkt")
    ax_coh.bar(X + 0.5 * w, m_nc1_ex, width=w, color=c_nc1, alpha=0.88,
               label="4C NC u1: TAD_EXLMN / pkt (L2D_INVAL≈0.0002)")
    ax_coh.bar(X + 1.5 * w, m_nc4_ex, width=w, color=c_nc4, alpha=0.88,
               label="4C NC u4: TAD_EXLMN / pkt (L2D_INVAL≈0.0003)")

    for i in range(len(BATCHES)):
        ax_coh.text(X[i] - 1.5 * w, m_wb_l2[i] + 0.02, f"{m_wb_l2[i]:.2f}",
                    ha="center", va="bottom", fontsize=7.0, color=c_wb)
        ax_coh.text(X[i] + 0.5 * w, m_nc1_ex[i] + 0.02, f"{m_nc1_ex[i]:.2f}",
                    ha="center", va="bottom", fontsize=7.0, color=c_nc1)
        ax_coh.text(X[i] + 1.5 * w, m_nc4_ex[i] + 0.02, f"{m_nc4_ex[i]:.2f}",
                    ha="center", va="bottom", fontsize=7.0, color=c_nc4)

    ax_coh.text(1.48, 0.97,
                f"All NC modes: L2D_INVAL ≤ {max(m_nc1_l2):.4f}/pkt\n(ZERO L2 snoop traffic)",
                ha="left", va="top", fontsize=7.6, fontweight="bold", color=c_nc1,
                bbox=dict(boxstyle="round,pad=0.25", fc="#eef6ff", ec=c_nc1, lw=0.8))

    ax_coh.set_title("(d) 4C Card Coherence (L2D_INVAL) & TAD Snoop (EXLMN)")
    ax_coh.set_xticks(X)
    ax_coh.set_xticklabels([f"B={b}" for b in BATCHES])
    ax_coh.set_ylabel("Events / Packet")
    ax_coh.set_ylim(0, 1.32)
    ax_coh.legend(loc="upper right", ncol=1, framealpha=0.92, fontsize=7.3)

    fig.suptitle(
        "MRV-350: 8 B-Only Trailing-Word Read (w7 ldr) vs 64 B Full Read (W=2048, credit_step=64, no-eth, no-sfence, n=3)",
        fontsize=10.3,
        fontweight="bold",
        y=0.985,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.96])
    OUT_PNG.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(OUT_PNG, dpi=220)
    fig.savefig(OUT_SVG)
    print(f"Wrote {OUT_PNG} and {OUT_SVG}")


if __name__ == "__main__":
    main()
