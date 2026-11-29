#!/usr/bin/env python3
"""MRV-274 Single-Variable Ablation, 8-TX-Core Backoff Diagnosis & p99 Tail Latency Chart.
Reads strictly from logs/mrv274-2026-11-29/runs.jsonl (n=3) and
logs/mrv274-2026-11-29/diag_8tx_backoff.jsonl (n=1 causal diagnostic ablation, hatched).
"""
import json, pathlib, statistics
from collections import defaultdict
import numpy as np
import matplotlib.pyplot as plt
import mrvplot  # noqa: F401

REPO = pathlib.Path(__file__).resolve().parents[2]
HERE = pathlib.Path(__file__).resolve().parent
RUNS = REPO / "logs" / "mrv274-2026-11-29" / "runs.jsonl"
DIAG = REPO / "logs" / "mrv274-2026-11-29" / "diag_8tx_backoff.jsonl"

recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
grp = defaultdict(list)
for r in recs:
    grp[(r["app"], r["topo"], r["workload"], r["host_cores"], r["window"], r["batch_mmio"], r["policy"])].append(r)

diag_recs = [json.loads(ln) for ln in DIAG.read_text().splitlines() if ln.strip()]
diag_map = {}
for r in diag_recs:
    diag_map[(r["app"], r["topo"], r["policy"], r["batch_mmio"], r["bar4_backoff_ns"])] = r

def stat(key, fn):
    rs = grp.get(key, [])
    if not rs:
        return None
    vals = [fn(r) for r in rs]
    med = statistics.median(vals)
    return med, med - min(vals), max(vals) - med

COLORS = {
    "nc_u1_mbuf": "#94a3b8",
    "nc_u1_lmt":  "#38bdf8",
    "nc_vec4":    "#6366f1",
    "nc_mrv272":  "#1d4ed8",
    "nc_bk500":   "#0f766e",
    "wb_mbuf":    "#f59e0b",
    "wb_lmt":     "#dc2626",
}
LABELS = {
    "nc_u1_mbuf": "NC u1 + mbuf (MRV-259)",
    "nc_u1_lmt":  "NC u1 + LMT-Hybrid",
    "nc_vec4":    "NC adapt-u4 + Vec4 (W8)",
    "nc_mrv272":  "NC adapt-u4 + LMT-Hybrid (bk=0)",
    "nc_bk500":   "NC adapt-u4 + LMT (bk=500ns 诊断)",
    "wb_mbuf":    "Normal-WB + mbuf",
    "wb_lmt":     "Normal-WB + LMT-Hybrid",
}

fig, (ax1, ax2, ax3) = plt.subplots(1, 3, figsize=(16.5, 5.4), gridspec_kw={"width_ratios": [1.35, 1.05, 1.25]})

# Panel A: Single-variable ablation in TX-saturated topologies
abl_keys = [
    ("kv", "4mixed",    "get64",  4, 512, False),
    ("kv", "split_4_4", "get64",  4, 512, False),
    ("kv", "4mixed",    "get256", 4, 512, False),
    ("kv", "split_4_4", "get256", 4, 512, False),
    ("mc", "split_4_4", "get8",   4, 512, True),
]
abl_xlbl = ["KV64\n4mixed", "KV64\nsplit_4_4", "KV256\n4mixed", "KV256\nsplit_4_4", "MC8\nsplit_4_4"]
pols1 = ["nc_u1_mbuf", "nc_u1_lmt", "nc_vec4", "nc_mrv272", "wb_mbuf", "wb_lmt"]
x = np.arange(len(abl_xlbl))
w = 0.84 / len(pols1)
ymax = 0.0
for pi, pol in enumerate(pols1):
    meds, lo, hi, xs = [], [], [], []
    for xi, bk in enumerate(abl_keys):
        s = stat(bk + (pol,), lambda r: r["client"]["achieved_mrps"])
        if s is not None:
            xs.append(x[xi] + (pi - (len(pols1) - 1) / 2.0) * w)
            meds.append(s[0]); lo.append(s[1]); hi.append(s[2])
            ymax = max(ymax, s[0] + s[2])
    if xs:
        bars = ax1.bar(xs, meds, width=w * 0.90, color=COLORS[pol], label=LABELS[pol], edgecolor="#ffffff", linewidth=0.4, zorder=3)
        ax1.errorbar(xs, meds, yerr=[lo, hi], fmt="none", ecolor="#1e293b", elinewidth=0.9, capsize=1.6, zorder=4)
        for b, v, h_err in zip(bars, meds, hi):
            ax1.text(b.get_x() + b.get_width() / 2.0, v + h_err + ymax * 0.018, f"{v:.1f}",
                     ha="center", va="bottom", fontsize=6.8, rotation=90,
                     fontweight="bold" if pol == "nc_mrv272" else "normal",
                     color="#1e3a8a" if pol == "nc_mrv272" else "#0f172a")
ax1.set_xticks(x); ax1.set_xticklabels(abl_xlbl, fontsize=8.5)
ax1.set_ylabel("端到端吞吐 (Mrps)", fontsize=9.2)
ax1.set_title("A. TX 满载区单变量消融 (H=4, W=512)", fontsize=10.0, fontweight="bold")
ax1.set_ylim(0, ymax * 1.28)

# Panel B: 8-TX-core frontier & backoff causal diagnosis (KV split_4_8 get64 + MC split_8_8 bm=0)
d_groups = [
    ("KV64 split_4_8\n(4RX+8TX, H=4)", [
        ("wb_lmt",     stat(("kv", "split_4_8", "get64", 4, 512, False, "wb_lmt"), lambda r: r["client"]["achieved_mrps"])[0], False),
        ("nc_mrv272",  stat(("kv", "split_4_8", "get64", 4, 512, False, "nc_mrv272"), lambda r: r["client"]["achieved_mrps"])[0], False),
        ("nc_u1_mbuf", stat(("kv", "split_4_8", "get64", 4, 512, False, "nc_u1_mbuf"), lambda r: r["client"]["achieved_mrps"])[0], False),
        ("nc_u1_lmt",  diag_map[("kv", "split_4_8", "nc_u1_lmt", False, 0)]["client"]["achieved_mrps"], True),
        ("nc_bk500",   diag_map[("kv", "split_4_8", "nc_mrv272", False, 500)]["client"]["achieved_mrps"], True),
    ]),
    ("MC8 split_8_8 bm=0\n(8RX+8TX, H=8)", [
        ("wb_lmt",     stat(("mc", "split_8_8", "get8", 8, 512, False, "wb_lmt"), lambda r: r["client"]["achieved_mrps"])[0], False),
        ("nc_mrv272",  stat(("mc", "split_8_8", "get8", 8, 512, False, "nc_mrv272"), lambda r: r["client"]["achieved_mrps"])[0], False),
        ("nc_u1_mbuf", stat(("mc", "split_8_8", "get8", 8, 512, False, "nc_u1_mbuf"), lambda r: r["client"]["achieved_mrps"])[0], False),
        ("nc_u1_lmt",  diag_map[("mc", "split_8_8", "nc_u1_lmt", False, 0)]["client"]["achieved_mrps"], True),
        ("nc_bk500",   diag_map[("mc", "split_8_8", "nc_mrv272", False, 500)]["client"]["achieved_mrps"], True),
    ]),
]
x_b = np.arange(len(d_groups))
w_b = 0.80 / 5
ymax_b = 0.0
seen_lbl = set(LABELS[p] for p in pols1)
for gi, (_, items) in enumerate(d_groups):
    for pi, (pol, val, is_diag) in enumerate(items):
        pos = x_b[gi] + (pi - 2.0) * w_b
        ymax_b = max(ymax_b, val)
        lbl = LABELS[pol] if LABELS[pol] not in seen_lbl else None
        if lbl:
            seen_lbl.add(lbl)
        b = ax2.bar([pos], [val], width=w_b * 0.90, color=COLORS[pol], label=lbl,
                    hatch="//" if is_diag else None, edgecolor="#ffffff", linewidth=0.5, zorder=3)
        ax2.text(pos, val + 0.8, f"{val:.1f}", ha="center", va="bottom", fontsize=7.2,
                 fontweight="bold" if pol in ("nc_bk500", "nc_mrv272") else "normal",
                 color="#0f766e" if pol == "nc_bk500" else "#0f172a")
ax2.set_xticks(x_b); ax2.set_xticklabels([g[0] for g in d_groups], fontsize=8.4)
ax2.set_ylabel("端到端吞吐 (Mrps)", fontsize=9.2)
ax2.set_title("B. 8-TX 稀疏前沿根因诊断（斜线为独立消融）", fontsize=10.0, fontweight="bold")
ax2.set_ylim(0, ymax_b * 1.24)

# Panel C: W=512 p99 Tail Latency across split_4_4 + snoop-wall regimes
p99_keys = [
    ("kv", "split_4_4", "get64",  4, 512, False),
    ("kv", "split_4_4", "get256", 4, 512, False),
    ("kv", "split_4_8", "get64",  4, 512, False),
    ("kv", "split_4_8", "get256", 4, 512, False),
    ("kv", "split_8_8", "get256", 4, 512, False),
    ("mc", "split_8_8", "get8",   8, 512, False),
]
p99_xlbl = ["KV64\n4_4", "KV256\n4_4", "KV64\n4_8", "KV256\n4_8", "KV256\n8_8", "MC8\n8_8 bm0"]
pols2 = ["nc_mrv272", "wb_lmt", "wb_mbuf"]
x2 = np.arange(len(p99_xlbl))
w2 = 0.78 / len(pols2)
ymax2 = 0.0
for pi, pol in enumerate(pols2):
    meds, lo, hi, xs = [], [], [], []
    for xi, bk in enumerate(p99_keys):
        s = stat(bk + (pol,), lambda r: r["client"]["tot_p99_us"])
        if s is not None:
            xs.append(x2[xi] + (pi - (len(pols2) - 1) / 2.0) * w2)
            meds.append(s[0]); lo.append(s[1]); hi.append(s[2])
            ymax2 = max(ymax2, s[0] + s[2])
    if xs:
        bars = ax3.bar(xs, meds, width=w2 * 0.90, color=COLORS[pol], edgecolor="#ffffff", linewidth=0.5, zorder=3)
        ax3.errorbar(xs, meds, yerr=[lo, hi], fmt="none", ecolor="#1e293b", elinewidth=0.9, capsize=1.8, zorder=4)
        for b, v, h_err in zip(bars, meds, hi):
            ax3.text(b.get_x() + b.get_width() / 2.0, v + h_err + ymax2 * 0.018, f"{v:.1f}",
                     ha="center", va="bottom", fontsize=7.0,
                     fontweight="bold" if pol == "nc_mrv272" else "normal",
                     color="#1e3a8a" if pol == "nc_mrv272" else "#0f172a")
ax3.set_xticks(x2); ax3.set_xticklabels(p99_xlbl, fontsize=8.3)
ax3.set_ylabel("端到端 p99 尾延迟 (µs，越低越好)", fontsize=9.2)
ax3.set_title("C. 饱和区 W=512 端到端 p99 尾延迟", fontsize=10.0, fontweight="bold")
ax3.set_ylim(0, ymax2 * 1.22)

handles, labels = [], []
for ax in (ax1, ax2):
    for h, l in zip(*ax.get_legend_handles_labels()):
        if l not in labels:
            handles.append(h); labels.append(l)

fig.suptitle("MRV-274 单变量收益拆解、8-TX 前沿退避诊断与 W=512 尾延迟实证",
             fontsize=12.2, fontweight="bold", y=0.985)
fig.legend(handles, labels, loc="upper center", bbox_to_anchor=(0.5, 0.938), ncol=4, frameon=False, fontsize=8.6)
fig.tight_layout(rect=[0, 0, 1, 0.855])
for ext in ("png", "svg"):
    fig.savefig(HERE / f"mrv-274-ablation.{ext}")
plt.close(fig)
print("Saved", HERE / "mrv-274-ablation.png")
