#!/usr/bin/env python3
"""MRV-274 Headline Figure: Dual-Host 100GbE E2E Throughput & W=1 Latency
(KvStore get64/get256 + Upstream Memcached 1.6.45 get8, n=3 interleaved verified runs).
Reads strictly from logs/mrv274-2026-11-29/runs.jsonl.
"""
import json, pathlib, statistics
from collections import defaultdict
import numpy as np
import matplotlib.pyplot as plt
import mrvplot  # noqa: F401 (registers CJK font + white theme rcParams)

REPO = pathlib.Path(__file__).resolve().parents[2]
HERE = pathlib.Path(__file__).resolve().parent
RUNS = REPO / "logs" / "mrv274-2026-11-29" / "runs.jsonl"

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
    "nc_mrv272":  "#1d4ed8",  # Accent blue: MRV-272 config
    "wb_lmt":     "#dc2626",  # Red: Normal-WB + LMT-Hybrid
    "wb_mbuf":    "#f59e0b",  # Amber: MRV-259 Normal-WB + mbuf
    "nc_u1_mbuf": "#94a3b8",  # Slate: MRV-259 NC u1 + mbuf
    "sdp_fair":   "#64748b",  # Grey: SDP fair-full
    "nc_u1_lmt":  "#0ea5e9",  # Sky: NC u1 + LMT-Hybrid
}
LABELS = {
    "nc_mrv272":  "NC adapt-u4 + LMT-Hybrid (MRV-272)",
    "wb_lmt":     "Normal-WB + LMT-Hybrid",
    "wb_mbuf":    "Normal-WB + mbuf (MRV-259)",
    "nc_u1_mbuf": "NC u1 + mbuf (MRV-259)",
    "sdp_fair":   "SDP fair-full",
    "nc_u1_lmt":  "NC u1 + LMT-Hybrid",
}

def plot_grouped(ax, xlabels, series_keys, pols, title, ylabel, fn, fmt="{:.1f}", ylim_pad=1.24, rotate_lbl=False):
    x = np.arange(len(xlabels))
    max_present = max(
        sum(1 for pol in pols if stat(bk + (pol,), fn) is not None)
        for bk in series_keys
    )
    w = min(0.80 / max(max_present, 1), 0.22)
    ymax = 0.0
    by_pol = {pol: ([], [], [], []) for pol in pols}
    for xi, bk in enumerate(series_keys):
        present = [(pol, stat(bk + (pol,), fn)) for pol in pols]
        present = [(p, s) for p, s in present if s is not None]
        m = len(present)
        for idx, (pol, s) in enumerate(present):
            pos = x[xi] + (idx - (m - 1) / 2.0) * w
            by_pol[pol][0].append(pos)
            by_pol[pol][1].append(s[0])
            by_pol[pol][2].append(s[1])
            by_pol[pol][3].append(s[2])
            ymax = max(ymax, s[0] + s[2])

    for pol in pols:
        xs, meds, lo, hi = by_pol[pol]
        if not xs:
            continue
        bars = ax.bar(xs, meds, width=w * 0.90, color=COLORS[pol], label=LABELS[pol],
                      edgecolor="#ffffff", linewidth=0.5, zorder=3)
        ax.errorbar(xs, meds, yerr=[lo, hi], fmt="none", ecolor="#1e293b", elinewidth=1.0, capsize=2.2, zorder=4)
        for b, v, h_err in zip(bars, meds, hi):
            ax.text(b.get_x() + b.get_width() / 2.0, v + h_err + ymax * (0.022 if rotate_lbl else 0.018), fmt.format(v),
                    ha="center", va="bottom", fontsize=7.5 if rotate_lbl else 7.6,
                    rotation=90 if rotate_lbl else 0,
                    fontweight="bold" if pol == "nc_mrv272" else "normal",
                    color="#1e3a8a" if pol == "nc_mrv272" else "#0f172a")
    ax.set_xticks(x)
    ax.set_xticklabels(xlabels, fontsize=8.8)
    ax.set_title(title, fontsize=10.5, fontweight="bold", pad=8)
    ax.set_ylabel(ylabel, fontsize=9.2)
    if ymax > 0:
        ax.set_ylim(0, ymax * ylim_pad)

fig, axes = plt.subplots(2, 2, figsize=(13.8, 9.0))

# Panel A: KvStore get64 (130 B L2, H=4, W=512)
kv_topos = ["4mixed", "split_4_4", "split_4_8", "split_8_8"]
kv_xlbl = ["4mixed\n(4核混跑)", "split_4_4\n(4RX+4TX)", "split_4_8\n(4RX+8TX)", "split_8_8\n(8RX+8TX)"]
plot_grouped(
    axes[0, 0], kv_xlbl,
    [("kv", t, "get64", 4, 512, False) for t in kv_topos],
    ["nc_mrv272", "wb_lmt", "wb_mbuf", "nc_u1_mbuf", "sdp_fair"],
    "A. KvStore get64 (130 B L2, H=4, W=512)",
    "端到端吞吐 (Mrps)", lambda r: r["client"]["achieved_mrps"], fmt="{:.1f}",
)

# Panel B: KvStore get256 (322 B L2, H=4, W=512)
plot_grouped(
    axes[0, 1], kv_xlbl,
    [("kv", t, "get256", 4, 512, False) for t in kv_topos],
    ["nc_mrv272", "wb_lmt", "wb_mbuf", "nc_u1_mbuf", "sdp_fair"],
    "B. KvStore get256 (322 B L2, H=4, W=512)",
    "端到端吞吐 (Mrps)", lambda r: r["client"]["achieved_mrps"], fmt="{:.1f}",
)

# Panel C: Upstream Memcached 1.6.45 get8 (110 B L2, W=512)
mc_keys = [
    ("mc", "4mixed",    "get8", 1, 512, True),
    ("mc", "4mixed",    "get8", 4, 512, True),
    ("mc", "split_4_4", "get8", 4, 512, True),
    ("mc", "split_8_8", "get8", 8, 512, True),
    ("mc", "split_8_8", "get8", 8, 512, False),
]
mc_xlbl = ["4mixed\nH=1", "4mixed\nH=4", "split_4_4\nH=4", "split_8_8\nH=8 bm=1", "split_8_8\nH=8 bm=0"]
plot_grouped(
    axes[1, 0], mc_xlbl, mc_keys,
    ["nc_mrv272", "wb_lmt", "wb_mbuf", "nc_u1_mbuf", "sdp_fair"],
    "C. 上游 Memcached 1.6.45 get8 (110 B L2, W=512)",
    "端到端吞吐 (Mrps)", lambda r: r["client"]["achieved_mrps"], fmt="{:.1f}", ylim_pad=1.28, rotate_lbl=True,
)

# Panel D: W=1 Empty-Load E2E p50 Latency (H=1)
w1_keys = [
    ("kv", "4mixed",    "get64",  1, 1, False),
    ("kv", "4mixed",    "get256", 1, 1, False),
    ("kv", "split_4_4", "get64",  1, 1, False),
    ("mc", "4mixed",    "get8",   1, 1, True),
]
w1_xlbl = ["KV get64\n4mixed", "KV get256\n4mixed", "KV get64\nsplit_4_4", "MC get8\n4mixed"]
plot_grouped(
    axes[1, 1], w1_xlbl, w1_keys,
    ["nc_mrv272", "nc_u1_lmt", "wb_lmt", "wb_mbuf", "sdp_fair"],
    "D. 空载 W=1 端到端 p50 延迟 (H=1, 零探空税检验)",
    "端到端 p50 延迟 (µs)", lambda r: r["client"]["tot_p50_us"], fmt="{:.2f}", ylim_pad=1.28, rotate_lbl=True,
)

handles, labels = [], []
for ax in axes.flat:
    for h, l in zip(*ax.get_legend_handles_labels()):
        if l not in labels:
            handles.append(h); labels.append(l)

fig.suptitle("MRV-274 双机 100GbE 端到端实测（MRV-272 配置 vs Normal-WB vs SDP，n=3 交错中位数，全零错零缺页）",
             fontsize=12.4, fontweight="bold", y=0.985)
fig.legend(handles, labels, loc="upper center", bbox_to_anchor=(0.5, 0.950), ncol=3, frameon=False, fontsize=9.0)
fig.tight_layout(rect=[0, 0, 1, 0.900])
for ext in ("png", "svg"):
    fig.savefig(HERE / f"mrv-274-e2e-overview.{ext}")
plt.close(fig)
print("Saved", HERE / "mrv-274-e2e-overview.png")
