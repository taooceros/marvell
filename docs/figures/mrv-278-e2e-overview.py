#!/usr/bin/env python3
"""MRV-278 Headline Figure: Dual-Host 100GbE E2E Throughput & W=1 Latency
(KvStore get64 / get256 + Unmodified Upstream Memcached 1.6.45 get8, n=3 medians).

Reads raw logs/mrv278-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-278-e2e-overview.{png,svg}
"""
import json, pathlib, statistics, sys
from collections import defaultdict

import matplotlib.pyplot as plt
import numpy as np

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
import mrvplot  # noqa: E402,F401

RUNS = REPO / "logs" / "mrv278-2026-11-29" / "runs.jsonl"

recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
grp = defaultdict(list)
for r in recs:
    grp[(r["app"], r["topo"], r["workload"], r["host_cores"], r["window"], r["batch_mmio"], r["policy"])].append(r)


def stat(key, fn):
    rs = grp.get(key, [])
    if not rs:
        return None
    vals = [fn(r) for r in rs]
    med = statistics.median(vals)
    return med, med - min(vals), max(vals) - med


COLORS = {
    "sg2_u8":    "#1d4ed8",
    "sg2":       "#0284c7",
    "vec4":      "#0f766e",
    "nc_mrv272": "#d97706",
    "wb_lmt":    "#dc2626",
    "sdp_fair":  "#64748b",
    "sg2_fbk":   "#9333ea",
}
LABELS = {
    "sg2_u8":    "MRV-275 SG2-u8 (0写回/同128B行)",
    "sg2":       "MRV-275 SG2 (0拷贝 + NC strb)",
    "vec4":      "MRV-275 vec4 (全帧入BAR4)",
    "nc_mrv272": "MRV-274 nc_mrv272 (LMT-Hybrid)",
    "wb_lmt":    "Normal-WB + LMT-Hybrid",
    "sdp_fair":  "SDP fair-full",
    "sg2_fbk":   "固定退避 500ns (对照组)",
}


def plot_dynamic_grouped(ax, xlabels, group_entries, title, ylabel, fn,
                         fmt="{:.1f}", ylim_pad=1.28, label_fs=7.2, hline=None,
                         rotate_deg=0, custom_tags=None):
    x = np.arange(len(xlabels))
    seen_leg = set()
    ymax = 0.0
    # First pass to get global ymax for uniform label offset
    cache = []
    for gi, entries in enumerate(group_entries):
        present = []
        for leg_id, key in entries:
            st = stat(key, fn)
            if st is not None:
                present.append((leg_id, st))
                ymax = max(ymax, st[0] + st[2])
        cache.append(present)

    if hline is not None:
        ymax = max(ymax, hline[0])

    for gi, present in enumerate(cache):
        n = len(present)
        if n == 0:
            continue
        bw = min(0.17, 0.86 / n)
        for bi, (leg_id, (med, lo, hi)) in enumerate(present):
            off = (bi - (n - 1) / 2.0) * bw
            lbl = LABELS[leg_id] if leg_id not in seen_leg else None
            seen_leg.add(leg_id)
            hatch = "//" if (custom_tags and (gi, bi) == (2, 1)) else None
            ax.bar(
                x[gi] + off, med, bw * 0.88,
                color=COLORS[leg_id], edgecolor="#1e293b", linewidth=0.5,
                hatch=hatch,
                yerr=[[lo], [hi]], capsize=2.0,
                error_kw={"elinewidth": 0.9, "ecolor": "#0f172a"},
                label=lbl, zorder=3,
            )
            txt = custom_tags[(gi, bi)] if (custom_tags and (gi, bi) in custom_tags) else fmt.format(med)
            rot = 0 if (custom_tags and (gi, bi) in custom_tags) else (rotate_deg if rotate_deg else (0 if n <= 4 else 28))
            ax.text(
                x[gi] + off, med + hi + 0.022 * max(ymax, 1.0), txt,
                ha="center", va="bottom", fontsize=label_fs,
                fontweight="bold" if leg_id in ("sg2_u8", "sg2") else "normal",
                color="#1e3a8a" if leg_id == "sg2_u8" else ("#0369a1" if leg_id == "sg2" else "#0f172a"),
                rotation=rot,
            )

    if hline is not None:
        hv, htxt = hline
        ax.axhline(hv, color="#475569", linestyle="--", linewidth=1.1, zorder=2)
        ax.text(len(xlabels) - 0.52, hv * 1.018, htxt, ha="right", va="bottom",
                fontsize=7.8, color="#475569", fontweight="bold")

    ax.set_xticks(x)
    ax.set_xticklabels(xlabels, fontsize=8.6)
    ax.set_ylabel(ylabel, fontsize=9.2)
    ax.set_title(title, fontsize=10.2, fontweight="bold", pad=8)
    ax.set_ylim(0, ymax * ylim_pad)


def main():
    fig, axes = plt.subplots(2, 2, figsize=(15.4, 9.8))

    # Panel A: KvStore get64 (130 B L2, W=512)
    kv64_xlbl = [
        "1mixed\n(1核, H=1)",
        "2mixed\n(2核, H=2)",
        "4mixed\n(4核, H=4)",
        "split_4_4\n(4RX+4TX)",
        "split_4_8\n(4RX+8TX, abk)",
    ]
    kv64_entries = [
        [("sg2_u8", ("kv", "1mixed", "get64", 1, 512, False, "mrv275_sg2_u8")),
         ("sg2",    ("kv", "1mixed", "get64", 1, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "1mixed", "get64", 1, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "1mixed", "get64", 1, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "1mixed", "get64", 1, 512, False, "wb_lmt"))],
        [("sg2_u8", ("kv", "2mixed", "get64", 2, 512, False, "mrv275_sg2_u8")),
         ("sg2",    ("kv", "2mixed", "get64", 2, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "2mixed", "get64", 2, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "2mixed", "get64", 2, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "2mixed", "get64", 2, 512, False, "wb_lmt"))],
        [("sg2_u8", ("kv", "4mixed", "get64", 4, 512, False, "mrv275_sg2_u8")),
         ("sg2",    ("kv", "4mixed", "get64", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "4mixed", "get64", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "4mixed", "get64", 4, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "4mixed", "get64", 4, 512, False, "wb_lmt")),
         ("sdp_fair", ("kv", "4mixed", "get64", 4, 512, False, "sdp_fair"))],
        [("sg2_u8", ("kv", "split_4_4", "get64", 4, 512, False, "mrv275_sg2_u8")),
         ("sg2",    ("kv", "split_4_4", "get64", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "split_4_4", "get64", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "split_4_4", "get64", 4, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "split_4_4", "get64", 4, 512, False, "wb_lmt"))],
        [("sg2_u8", ("kv", "split_4_8", "get64", 4, 512, False, "mrv275_sg2_u8_abk")),
         ("sg2",    ("kv", "split_4_8", "get64", 4, 512, False, "mrv275_sg2_abk")),
         ("vec4",   ("kv", "split_4_8", "get64", 4, 512, False, "mrv275_vec4_abk")),
         ("nc_mrv272", ("kv", "split_4_8", "get64", 4, 512, False, "nc_mrv272_abk"))],
    ]
    plot_dynamic_grouped(
        axes[0, 0], kv64_xlbl, kv64_entries,
        "A. KvStore get64 核数扩展与分核满载吞吐（130 B 线速帧，W=512）",
        "端到端吞吐 (Mrps)", lambda r: r["client"]["achieved_mrps"],
        fmt="{:.1f}", ylim_pad=1.28, label_fs=7.0, rotate_deg=35,
    )

    # Panel B: KvStore get256 (322 B L2, W=512)
    kv256_entries = [
        [("sg2",    ("kv", "1mixed", "get256", 1, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "1mixed", "get256", 1, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "1mixed", "get256", 1, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "1mixed", "get256", 1, 512, False, "wb_lmt"))],
        [("sg2",    ("kv", "2mixed", "get256", 2, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "2mixed", "get256", 2, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "2mixed", "get256", 2, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "2mixed", "get256", 2, 512, False, "wb_lmt"))],
        [("sg2",    ("kv", "4mixed", "get256", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "4mixed", "get256", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "4mixed", "get256", 4, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "4mixed", "get256", 4, 512, False, "wb_lmt")),
         ("sdp_fair", ("kv", "4mixed", "get256", 4, 512, False, "sdp_fair"))],
        [("sg2",    ("kv", "split_4_4", "get256", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "split_4_4", "get256", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "split_4_4", "get256", 4, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "split_4_4", "get256", 4, 512, False, "wb_lmt"))],
        [("sg2",    ("kv", "split_4_8", "get256", 4, 512, False, "mrv275_sg2_abk")),
         ("vec4",   ("kv", "split_4_8", "get256", 4, 512, False, "mrv275_vec4_abk")),
         ("nc_mrv272", ("kv", "split_4_8", "get256", 4, 512, False, "nc_mrv272_abk"))],
    ]
    plot_dynamic_grouped(
        axes[0, 1], kv64_xlbl, kv256_entries,
        "B. KvStore get256 核数扩展与分核满载吞吐（322 B 线速帧，W=512）",
        "端到端吞吐 (Mrps)", lambda r: r["client"]["achieved_mrps"],
        fmt="{:.1f}", ylim_pad=1.22, label_fs=7.4, rotate_deg=0,
        hline=(36.13, "100GbE L1 线速 36.1 Mrps"),
    )

    # Panel C: Upstream Memcached 1.6.45 get8 (110 B L2, W=512)
    mc_xlbl = [
        "1mixed\nH=1",
        "2mixed\nH=2",
        "4mixed\nH=4",
        "split_8_8\nH=8 bm=1",
        "split_8_8\nH=8 bm=0",
    ]
    mc_entries = [
        [("sg2",    ("mc", "1mixed", "get8", 1, 512, True, "mrv275_sg2")),
         ("vec4",   ("mc", "1mixed", "get8", 1, 512, True, "mrv275_vec4")),
         ("nc_mrv272", ("mc", "1mixed", "get8", 1, 512, True, "nc_mrv272"))],
        [("sg2",    ("mc", "2mixed", "get8", 2, 512, True, "mrv275_sg2")),
         ("vec4",   ("mc", "2mixed", "get8", 2, 512, True, "mrv275_vec4")),
         ("nc_mrv272", ("mc", "2mixed", "get8", 2, 512, True, "nc_mrv272"))],
        [("sg2",    ("mc", "4mixed", "get8", 4, 512, True, "mrv275_sg2")),
         ("vec4",   ("mc", "4mixed", "get8", 4, 512, True, "mrv275_vec4")),
         ("nc_mrv272", ("mc", "4mixed", "get8", 4, 512, True, "nc_mrv272")),
         ("wb_lmt", ("mc", "4mixed", "get8", 4, 512, True, "wb_lmt")),
         ("sdp_fair", ("mc", "4mixed", "get8", 4, 512, True, "sdp_fair"))],
        [("sg2",    ("mc", "split_8_8", "get8", 8, 512, True, "mrv275_sg2_abk")),
         ("vec4",   ("mc", "split_8_8", "get8", 8, 512, True, "mrv275_vec4_abk")),
         ("nc_mrv272", ("mc", "split_8_8", "get8", 8, 512, True, "nc_mrv272_abk"))],
        [("sg2",    ("mc", "split_8_8", "get8", 8, 512, False, "mrv275_sg2_abk")),
         ("vec4",   ("mc", "split_8_8", "get8", 8, 512, False, "mrv275_vec4_abk")),
         ("nc_mrv272", ("mc", "split_8_8", "get8", 8, 512, False, "nc_mrv272_abk"))],
    ]
    plot_dynamic_grouped(
        axes[1, 0], mc_xlbl, mc_entries,
        "C. 零修改上游 Memcached 1.6.45 get8 满载吞吐（110 B 线速帧，W=512）",
        "端到端吞吐 (Mrps)", lambda r: r["client"]["achieved_mrps"],
        fmt="{:.1f}", ylim_pad=1.24, label_fs=7.5, rotate_deg=0,
    )

    # Panel D: Empty-load W=1 E2E p50 Latency (H=1, T=1)
    w1_xlbl = [
        "KV get64\n4mixed",
        "KV get256\n4mixed",
        "KV get64\nsplit_4_8 退避",
        "MC get8\n4mixed",
    ]
    w1_entries = [
        [("sg2_u8", ("kv", "4mixed", "get64", 1, 1, False, "mrv275_sg2_u8")),
         ("sg2",    ("kv", "4mixed", "get64", 1, 1, False, "mrv275_sg2")),
         ("vec4",   ("kv", "4mixed", "get64", 1, 1, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "4mixed", "get64", 1, 1, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "4mixed", "get64", 1, 1, False, "wb_lmt")),
         ("sdp_fair", ("kv", "4mixed", "get64", 1, 1, False, "sdp_fair"))],
        [("sg2",    ("kv", "4mixed", "get256", 1, 1, False, "mrv275_sg2")),
         ("vec4",   ("kv", "4mixed", "get256", 1, 1, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "4mixed", "get256", 1, 1, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "4mixed", "get256", 1, 1, False, "wb_lmt"))],
        [("sg2",    ("kv", "split_4_8", "get64", 1, 1, False, "mrv275_sg2")),
         ("sg2",    ("kv", "split_4_8", "get64", 1, 1, False, "mrv275_sg2_abk")),
         ("sg2_fbk", ("kv", "split_4_8", "get64", 1, 1, False, "mrv275_sg2_fbk"))],
        [("sg2",    ("mc", "4mixed", "get8", 1, 1, True, "mrv275_sg2")),
         ("vec4",   ("mc", "4mixed", "get8", 1, 1, True, "mrv275_vec4")),
         ("nc_mrv272", ("mc", "4mixed", "get8", 1, 1, True, "nc_mrv272")),
         ("wb_lmt", ("mc", "4mixed", "get8", 1, 1, True, "wb_lmt")),
         ("sdp_fair", ("mc", "4mixed", "get8", 1, 1, True, "sdp_fair"))],
    ]
    ax_d = axes[1, 1]
    plot_dynamic_grouped(
        ax_d, w1_xlbl, w1_entries,
        "D. 空载 W=1 端到端 p50 延迟（H=1, T=1，越低越好）",
        "端到端 p50 延迟 (µs)", lambda r: r["client"]["tot_p50_us"],
        fmt="{:.2f}", ylim_pad=1.28, label_fs=6.9, rotate_deg=38,
        custom_tags={(2, 0): "4.88\nbk=0", (2, 1): "4.88\nabk", (2, 2): "5.16\nfbk"},
    )
    ax_d.annotate(
        "自适应退避 (abk): 0 ns 税\n固定 500ns (fbk): +280 ns",
        xy=(2.0, 6.2), xytext=(2.0, 7.6),
        ha="center", va="bottom", fontsize=7.6, color="#1e3a8a", fontweight="bold",
        bbox=dict(boxstyle="round,pad=0.32", fc="#eff6ff", ec="#93c5fd", lw=0.8),
    )

    handles, labels = [], []
    order = ["sg2_u8", "sg2", "vec4", "nc_mrv272", "wb_lmt", "sdp_fair", "sg2_fbk"]
    hl_map = {}
    for ax in axes.flat:
        for h, l in zip(*ax.get_legend_handles_labels()):
            if l not in hl_map:
                hl_map[l] = h
    for k in order:
        l = LABELS[k]
        if l in hl_map:
            handles.append(hl_map[l])
            labels.append(l)

    fig.suptitle(
        "MRV-278 双机 100GbE 端到端实测（MRV-275 零拷贝 SG2/vec4 vs MRV-274 nc_mrv272 / wb_lmt / SDP，n=3 交错中位数）",
        fontsize=12.4, fontweight="bold", y=0.985,
    )
    fig.legend(handles, labels, loc="upper center", bbox_to_anchor=(0.5, 0.952), ncol=4, frameon=False, fontsize=8.8)
    fig.tight_layout(rect=[0, 0, 1, 0.895])
    for ext in ("png", "svg"):
        fig.savefig(HERE / f"mrv-278-e2e-overview.{ext}")
    plt.close(fig)
    print("Saved", HERE / "mrv-278-e2e-overview.png")


if __name__ == "__main__":
    main()
