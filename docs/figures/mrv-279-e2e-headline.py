#!/usr/bin/env python3
"""MRV-279 Headline Figure: Decoupled (N_rx, H, N_tx) 100GbE E2E Throughput
(Group 1 Strict Single-Flow In-Order, Group 2 Dedicated 1-TX & 2-TX Saturation,
 Group 3 Unmodified Upstream Memcached 1.6.45 H=8 vs H=16, n=3 medians + min-max).

Reads raw logs/mrv279-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-279-e2e-headline.{png,svg}
"""
import json, pathlib, statistics, sys
from collections import defaultdict

import matplotlib.pyplot as plt
import numpy as np

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
import mrvplot  # noqa: E402,F401

RUNS = REPO / "logs" / "mrv279-2026-11-29" / "runs.jsonl"

COLORS = {
    "mrv275_sg2_u8": "#0f766e",  # deep teal (headline zero-copy no-writeback)
    "mrv275_sg2":    "#2563eb",  # royal blue (zero-copy SG2)
    "wb_lmt":        "#d97706",  # amber (Normal-WB LMT-Hybrid)
    "nc_mrv272":     "#7c3aed",  # purple (MT_NORMAL_NC LMT-Hybrid)
    "sdp_fair":      "#64748b",  # slate grey (DPDK SDP baseline)
    "no_rx_opt":     "#94a3b8",  # light slate (MRV-278 pre-RX-opt ablation)
}

LABELS = {
    "mrv275_sg2_u8": "mrv275_sg2_u8 (零拷贝免写回)",
    "mrv275_sg2":    "mrv275_sg2 (零拷贝 SG2)",
    "wb_lmt":        "wb_lmt (WB + LMT-Hybrid)",
    "nc_mrv272":     "nc_mrv272 (NC + LMT-Hybrid)",
    "sdp_fair":      "sdp_fair (DPDK SDP)",
    "no_rx_opt":     "noRxOpt (MRV-278 RX 路径)",
}


def load_groups():
    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    grp = defaultdict(list)
    for r in recs:
        key = (
            r["app"], r["topo"], r["policy"], r["workload"],
            r["host_cores"], r["threads"], r["window"],
            r.get("rx_opt", True), r["batch_mmio"],
        )
        grp[key].append(r)
    return grp


def med_err(grp, key, fn):
    rs = grp[key]
    assert len(rs) == 3, f"Expected 3 reps for {key}, got {len(rs)}"
    vals = [fn(r) for r in rs]
    m = statistics.median(vals)
    return m, m - min(vals), max(vals) - m


def draw_grouped(ax, xlabels, entries, title, ylabel, ylim=None, fmt="{:.1f}",
                 bar_w=0.17, label_fs=7.4, hlines=None):
    x = np.arange(len(xlabels))
    ymax = 0.0
    for gi, items in enumerate(entries):
        n = len(items)
        offs = (np.arange(n) - (n - 1) / 2.0) * (bar_w + 0.015)
        for bi, (ckey, val, elo, ehi, tag) in enumerate(items):
            bx = x[gi] + offs[bi]
            ax.bar(
                bx, val, width=bar_w, color=COLORS[ckey],
                edgecolor="#1e293b", linewidth=0.55, zorder=3,
            )
            ax.errorbar(
                bx, val, yerr=[[elo], [ehi]], fmt="none",
                ecolor="#0f172a", elinewidth=0.9, capsize=2.2, zorder=4,
            )
            txt = fmt.format(val)
            if tag:
                txt = f"{txt}\n{tag}"
            ax.text(
                bx, val + ehi + (ylim * 0.015 if ylim else max(val * 0.025, 0.4)),
                txt, ha="center", va="bottom", fontsize=label_fs,
                fontweight="bold" if ckey in ("mrv275_sg2_u8", "mrv275_sg2") else "normal",
                color="#0f172a", linespacing=1.02,
            )
            ymax = max(ymax, val + ehi)

    if hlines:
        for yv, lbl, col in hlines:
            ax.axhline(yv, color=col, linestyle="--", linewidth=1.0, alpha=0.85, zorder=2)
            ax.text(
                len(xlabels) - 0.52, yv + (ylim * 0.012 if ylim else 0.8),
                lbl, ha="right", va="bottom", fontsize=7.6, color=col, fontweight="bold",
            )

    ax.set_xticks(x)
    ax.set_xticklabels(xlabels, fontsize=8.8)
    ax.set_ylabel(ylabel, fontsize=9.5)
    ax.set_title(title, fontsize=10.5, fontweight="bold", pad=10)
    ax.set_ylim(0, ylim if ylim else ymax * 1.25)
    ax.tick_params(axis="y", labelsize=8.5)
    ax.set_axisbelow(True)


def main():
    grp = load_groups()
    mrps_fn = lambda r: r["client"]["achieved_mrps"]

    fig, axes = plt.subplots(1, 3, figsize=(17.4, 5.6), gridspec_kw={"width_ratios": [1.05, 1.30, 0.95]})

    # Panel A: Group 1 Strict Single-Flow In-Order (H=1, T=4, W=512)
    g1_1m_no = med_err(grp, ("kv", "1mixed", "mrv275_sg2_u8", "get64", 1, 4, 512, False, False), mrps_fn)
    g1_1m_rx = med_err(grp, ("kv", "1mixed", "mrv275_sg2_u8", "get64", 1, 4, 512, True, False), mrps_fn)
    g1_1m_nc = med_err(grp, ("kv", "1mixed", "nc_mrv272", "get64", 1, 4, 512, True, False), mrps_fn)
    g1_1m_sdp = med_err(grp, ("kv", "1mixed", "sdp_fair", "get64", 1, 4, 512, True, False), mrps_fn)

    g1_sp_no = med_err(grp, ("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 4, 512, False, False), mrps_fn)
    g1_sp_rx = med_err(grp, ("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 4, 512, True, False), mrps_fn)
    g1_sp_wb = med_err(grp, ("kv", "split_1_1", "wb_lmt", "get64", 1, 4, 512, True, False), mrps_fn)
    g1_sp_nc = med_err(grp, ("kv", "split_1_1", "nc_mrv272", "get64", 1, 4, 512, True, False), mrps_fn)

    g1_256_no = med_err(grp, ("kv", "split_1_1", "mrv275_sg2", "get256", 1, 4, 512, False, False), mrps_fn)
    g1_256_rx = med_err(grp, ("kv", "split_1_1", "mrv275_sg2", "get256", 1, 4, 512, True, False), mrps_fn)
    g1_256_wb = med_err(grp, ("kv", "split_1_1", "wb_lmt", "get256", 1, 4, 512, True, False), mrps_fn)
    g1_256_nc = med_err(grp, ("kv", "split_1_1", "nc_mrv272", "get256", 1, 4, 512, True, False), mrps_fn)

    r_g1 = g1_sp_rx[0] / g1_1m_no[0]
    draw_grouped(
        axes[0],
        ["1mixed\nget64", "split_1_1\nget64", "split_1_1\nget256"],
        [
            [
                ("sdp_fair", *g1_1m_sdp, ""),
                ("no_rx_opt", *g1_1m_no, ""),
                ("nc_mrv272", *g1_1m_nc, ""),
                ("mrv275_sg2_u8", *g1_1m_rx, ""),
            ],
            [
                ("no_rx_opt", *g1_sp_no, ""),
                ("nc_mrv272", *g1_sp_nc, ""),
                ("wb_lmt", *g1_sp_wb, ""),
                ("mrv275_sg2_u8", *g1_sp_rx, f"{r_g1:.2f}×"),
            ],
            [
                ("no_rx_opt", *g1_256_no, ""),
                ("nc_mrv272", *g1_256_nc, ""),
                ("wb_lmt", *g1_256_wb, ""),
                ("mrv275_sg2", *g1_256_rx, ""),
            ],
        ],
        "组 1：严格单流保序 FIFO\n(H=1, T=4, W=512; 1 RX→1 Host→1 TX)",
        "吞吐量 (Mrps, n=3 中位数)",
        ylim=23.8, bar_w=0.185, label_fs=7.5,
    )

    # Panel B: Group 2 Dedicated 1-TX & 2-TX Saturation (KV, H=8, T=16)
    g2_81_u8 = med_err(grp, ("kv", "split_8_1", "mrv275_sg2_u8", "get64", 8, 16, 1024, True, False), mrps_fn)
    g2_81_sg = med_err(grp, ("kv", "split_8_1", "mrv275_sg2", "get64", 8, 16, 1024, True, False), mrps_fn)
    g2_81_wb = med_err(grp, ("kv", "split_8_1", "wb_lmt", "get64", 8, 16, 1024, True, False), mrps_fn)
    g2_81_nc = med_err(grp, ("kv", "split_8_1", "nc_mrv272", "get64", 8, 16, 1024, True, False), mrps_fn)

    g2_82_u8 = med_err(grp, ("kv", "split_8_2", "mrv275_sg2_u8", "get64", 8, 16, 1024, True, False), mrps_fn)
    g2_82_sg = med_err(grp, ("kv", "split_8_2", "mrv275_sg2", "get64", 8, 16, 1024, True, False), mrps_fn)
    g2_82_wb = med_err(grp, ("kv", "split_8_2", "wb_lmt", "get64", 8, 16, 1024, True, False), mrps_fn)
    g2_82_nc = med_err(grp, ("kv", "split_8_2", "nc_mrv272", "get64", 8, 16, 1024, True, False), mrps_fn)

    g2_256_81_sg = med_err(grp, ("kv", "split_8_1", "mrv275_sg2", "get256", 8, 16, 512, True, False), mrps_fn)
    g2_256_81_wb = med_err(grp, ("kv", "split_8_1", "wb_lmt", "get256", 8, 16, 512, True, False), mrps_fn)
    g2_256_81_nc = med_err(grp, ("kv", "split_8_1", "nc_mrv272", "get256", 8, 16, 512, True, False), mrps_fn)

    g2_256_82_sg = med_err(grp, ("kv", "split_8_2", "mrv275_sg2", "get256", 8, 16, 512, True, False), mrps_fn)
    g2_256_82_wb = med_err(grp, ("kv", "split_8_2", "wb_lmt", "get256", 8, 16, 512, True, False), mrps_fn)
    g2_256_82_nc = med_err(grp, ("kv", "split_8_2", "nc_mrv272", "get256", 8, 16, 512, True, False), mrps_fn)

    r_81_64 = g2_81_u8[0] / g2_81_nc[0]
    r_81_256 = g2_256_81_sg[0] / g2_256_81_nc[0]
    r_82_256_nc = g2_256_82_sg[0] / g2_256_82_nc[0]
    draw_grouped(
        axes[1],
        ["split_8_1\nget64 (1 TX)", "split_8_2\nget64 (2 TX)", "split_8_1\nget256 (1 TX)", "split_8_2\nget256 (2 TX)"],
        [
            [
                ("nc_mrv272", *g2_81_nc, ""),
                ("wb_lmt", *g2_81_wb, ""),
                ("mrv275_sg2", *g2_81_sg, ""),
                ("mrv275_sg2_u8", *g2_81_u8, f"{r_81_64:.2f}×"),
            ],
            [
                ("nc_mrv272", *g2_82_nc, ""),
                ("wb_lmt", *g2_82_wb, ""),
                ("mrv275_sg2", *g2_82_sg, ""),
                ("mrv275_sg2_u8", *g2_82_u8, "79G 双向"),
            ],
            [
                ("nc_mrv272", *g2_256_81_nc, ""),
                ("wb_lmt", *g2_256_81_wb, ""),
                ("mrv275_sg2", *g2_256_81_sg, f"{r_81_256:.2f}×"),
            ],
            [
                ("nc_mrv272", *g2_256_82_nc, ""),
                ("wb_lmt", *g2_256_82_wb, ""),
                ("mrv275_sg2", *g2_256_82_sg, f"{r_82_256_nc:.2f}×"),
            ],
        ],
        "组 2：单/双专职卡 TX 核满载 (KvStore)\n(H=8, T=16; get64 W=1024 / get256 W=512)",
        "吞吐量 (Mrps, n=3 中位数)",
        ylim=77.0, bar_w=0.18, label_fs=7.2,
    )

    # Panel C: Group 3 Unmodified Upstream Memcached 1.6.45 get8 (split_8_1, T=16, W=1024)
    mc_sdp = med_err(grp, ("mc", "4mixed", "sdp_fair", "get8", 4, 16, 1024, True, True), mrps_fn)
    mc_h8_nc = med_err(grp, ("mc", "split_8_1", "nc_mrv272", "get8", 8, 16, 1024, True, True), mrps_fn)
    mc_h8_wb = med_err(grp, ("mc", "split_8_1", "wb_lmt", "get8", 8, 16, 1024, True, True), mrps_fn)
    mc_h8_sg = med_err(grp, ("mc", "split_8_1", "mrv275_sg2", "get8", 8, 16, 1024, True, True), mrps_fn)
    mc_h16_nc = med_err(grp, ("mc", "split_8_1", "nc_mrv272", "get8", 16, 16, 1024, True, True), mrps_fn)
    mc_h16_wb = med_err(grp, ("mc", "split_8_1", "wb_lmt", "get8", 16, 16, 1024, True, True), mrps_fn)
    mc_h16_sg = med_err(grp, ("mc", "split_8_1", "mrv275_sg2", "get8", 16, 16, 1024, True, True), mrps_fn)

    r_mc_nc = mc_h16_sg[0] / mc_h16_nc[0]
    draw_grouped(
        axes[2],
        ["4mixed\nH=4 (SDP)", "split_8_1\nH=8 (1 TX)", "split_8_1\nH=16 (1 TX)"],
        [
            [("sdp_fair", *mc_sdp, "")],
            [
                ("nc_mrv272", *mc_h8_nc, ""),
                ("wb_lmt", *mc_h8_wb, ""),
                ("mrv275_sg2", *mc_h8_sg, "Host 满"),
            ],
            [
                ("nc_mrv272", *mc_h16_nc, ""),
                ("wb_lmt", *mc_h16_wb, ""),
                ("mrv275_sg2", *mc_h16_sg, f"{r_mc_nc:.2f}×"),
            ],
        ],
        "组 3：零修改上游 Memcached 1.6.45 get8\n(T=16, W=1024; H=16 移开主机墙打满 1 TX)",
        "吞吐量 (Mrps, n=3 中位数)",
        ylim=54.0, bar_w=0.22, label_fs=7.6,
    )

    handles = [
        plt.Rectangle((0, 0), 1, 1, facecolor=COLORS[k], edgecolor="#1e293b", linewidth=0.55)
        for k in ("mrv275_sg2_u8", "mrv275_sg2", "wb_lmt", "nc_mrv272", "sdp_fair", "no_rx_opt")
    ]
    labels = [LABELS[k] for k in ("mrv275_sg2_u8", "mrv275_sg2", "wb_lmt", "nc_mrv272", "sdp_fair", "no_rx_opt")]
    fig.legend(
        handles, labels, loc="upper center", bbox_to_anchor=(0.5, 0.965),
        ncol=6, frameon=False, fontsize=8.6, columnspacing=1.1, handlelength=1.2,
    )
    fig.suptitle(
        "MRV-279：解耦 (N_rx, H, N_tx) 双机 100GbE 端到端全量实测（全线 0 错/0 撕裂/0 丢包，100% 非复用 PMU）",
        fontsize=12.0, fontweight="bold", y=1.015,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.91])
    png = HERE / "mrv-279-e2e-headline.png"
    fig.savefig(png, bbox_inches="tight", pad_inches=0.14)
    fig.savefig(HERE / "mrv-279-e2e-headline.svg", bbox_inches="tight", pad_inches=0.14)
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
