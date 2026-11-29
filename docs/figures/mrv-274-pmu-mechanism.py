#!/usr/bin/env python3
"""MRV-274 CN106 Core + TAD Hardware PMU Proof Chart (100% non-multiplexed).
Verifies: (A) TX-core L2D invalidations (direct snoop-wall evidence);
(B) TAD EXLMN cross-core snoops (LMT zero-mbuf eliminates shared eth_pool contention);
(C) TX-core backend stalls (ns/RPC at 2.0 GHz) across single-variable ablation stages.
"""
import json, pathlib, statistics
from collections import defaultdict
import numpy as np
import matplotlib.pyplot as plt
import mrvplot  # noqa: F401

REPO = pathlib.Path(__file__).resolve().parents[2]
HERE = pathlib.Path(__file__).resolve().parent
RUNS = REPO / "logs" / "mrv274-2026-11-29" / "runs.jsonl"

recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
grp = defaultdict(list)
for r in recs:
    grp[(r["app"], r["topo"], r["workload"], r["host_cores"], r["window"], r["batch_mmio"], r["policy"])].append(r)

def med_fn(key, fn):
    rs = grp.get(key, [])
    return statistics.median([fn(r) for r in rs]) if rs else None

def tx_metric(r, k):
    g = r["card_group_per_rpc"]
    return (g["tx"] if "tx" in g else g["mixed"]).get(k, 0.0)

def exlmn_per_rpc(r):
    return r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1)

COLORS = {
    "nc_u1_mbuf": "#94a3b8",
    "nc_u1_lmt":  "#38bdf8",
    "nc_vec4":    "#6366f1",
    "nc_mrv272":  "#1d4ed8",
    "wb_mbuf":    "#f59e0b",
    "wb_lmt":     "#dc2626",
}
LABELS = {
    "nc_u1_mbuf": "NC u1 + mbuf (MRV-259)",
    "nc_u1_lmt":  "NC u1 + LMT-Hybrid",
    "nc_vec4":    "NC adapt-u4 + Vec4",
    "nc_mrv272":  "NC adapt-u4 + LMT-Hybrid",
    "wb_mbuf":    "Normal-WB + mbuf",
    "wb_lmt":     "Normal-WB + LMT-Hybrid",
}

fig, (ax1, ax2, ax3) = plt.subplots(1, 3, figsize=(15.4, 5.2))

topos = ["4mixed", "split_4_4", "split_4_8", "split_8_8"]
xlbl = ["4mixed\n(混跑)", "split_4_4", "split_4_8", "split_8_8"]
x = np.arange(len(topos))
pols = ["nc_mrv272", "wb_lmt", "wb_mbuf"]
w = 0.78 / len(pols)

# Panel A: TX-core L2D invalidations per RPC (KvStore get64)
ymax1 = 0.0
for pi, pol in enumerate(pols):
    vals = [med_fn(("kv", t, "get64", 4, 512, False, pol), lambda r: tx_metric(r, "l2d_inval_58")) or 0.0 for t in topos]
    xs = x + (pi - 1) * w
    ymax1 = max(ymax1, max(vals))
    bars = ax1.bar(xs, vals, width=w * 0.90, color=COLORS[pol], label=LABELS[pol], edgecolor="#ffffff", linewidth=0.5, zorder=3)
    for b, v in zip(bars, vals):
        ax1.text(b.get_x() + b.get_width() / 2.0, v + ymax1 * 0.02, f"{v:.2f}",
                 ha="center", va="bottom", fontsize=7.5,
                 fontweight="bold" if pol == "nc_mrv272" else "normal",
                 color="#1e3a8a" if pol == "nc_mrv272" else "#0f172a")
ax1.set_xticks(x); ax1.set_xticklabels(xlbl, fontsize=8.6)
ax1.set_ylabel("TX 核 L2D 失效 (次 / RPC)", fontsize=9.2)
ax1.set_title("A. TX 核 L2D 失效（get64，独立 TX 核趋零）", fontsize=10.0, fontweight="bold")
ax1.set_ylim(0, max(ymax1 * 1.24, 0.5))

# Panel B: TAD EXLMN per RPC (KvStore get64)
ymax2 = 0.0
for pi, pol in enumerate(pols):
    vals = [med_fn(("kv", t, "get64", 4, 512, False, pol), exlmn_per_rpc) or 0.0 for t in topos]
    xs = x + (pi - 1) * w
    ymax2 = max(ymax2, max(vals))
    bars = ax2.bar(xs, vals, width=w * 0.90, color=COLORS[pol], edgecolor="#ffffff", linewidth=0.5, zorder=3)
    for b, v in zip(bars, vals):
        ax2.text(b.get_x() + b.get_width() / 2.0, v + ymax2 * 0.02, f"{v:.1f}",
                 ha="center", va="bottom", fontsize=7.5,
                 fontweight="bold" if pol == "nc_mrv272" else "normal",
                 color="#1e3a8a" if pol == "nc_mrv272" else "#0f172a")
ax2.set_xticks(x); ax2.set_xticklabels(xlbl, fontsize=8.6)
ax2.set_ylabel("TAD EXLMN 跨核嗅探 (次 / RPC)", fontsize=9.2)
ax2.set_title("B. TAD 跨核嗅探 EXLMN（LMT 消除共享池竞争）", fontsize=10.0, fontweight="bold")
ax2.set_ylim(0, ymax2 * 1.24)

# Panel C: TX-core backend stall (ns/RPC) across single-variable ablation (split_4_4 get64 & get256)
ab_pols = ["nc_u1_mbuf", "nc_u1_lmt", "nc_vec4", "nc_mrv272", "wb_mbuf", "wb_lmt"]
x3 = np.arange(2)
w3 = 0.84 / len(ab_pols)
ymax3 = 0.0
for pi, pol in enumerate(ab_pols):
    vals = [
        med_fn(("kv", "split_4_4", "get64",  4, 512, False, pol), lambda r: tx_metric(r, "stall_backend") / 2.0) or 0.0,
        med_fn(("kv", "split_4_4", "get256", 4, 512, False, pol), lambda r: tx_metric(r, "stall_backend") / 2.0) or 0.0,
    ]
    xs = x3 + (pi - (len(ab_pols) - 1) / 2.0) * w3
    ymax3 = max(ymax3, max(vals))
    bars = ax3.bar(xs, vals, width=w3 * 0.90, color=COLORS[pol], label=LABELS[pol], edgecolor="#ffffff", linewidth=0.4, zorder=3)
    for b, v in zip(bars, vals):
        ax3.text(b.get_x() + b.get_width() / 2.0, v + ymax3 * 0.018, f"{v:.0f}",
                 ha="center", va="bottom", fontsize=7.4,
                 fontweight="bold" if pol == "nc_mrv272" else "normal",
                 color="#1e3a8a" if pol == "nc_mrv272" else "#0f172a")
ax3.set_xticks(x3); ax3.set_xticklabels(["split_4_4\nget64", "split_4_4\nget256"], fontsize=9.0)
ax3.set_ylabel("TX 核后端停顿 stall_backend (ns / RPC)", fontsize=9.2)
ax3.set_title("C. TX 核后端停顿拆解（LMT + adapt-u4 压降停顿）", fontsize=10.0, fontweight="bold")
ax3.set_ylim(0, ymax3 * 1.24)

handles, labels = [], []
for ax in (ax1, ax3):
    for h, l in zip(*ax.get_legend_handles_labels()):
        if l not in labels:
            handles.append(h); labels.append(l)

fig.suptitle("MRV-274 CN106 核内与 TAD 硬件 PMU 机理验证（100% 非复用，n=3 中位数）",
             fontsize=12.2, fontweight="bold", y=0.985)
fig.legend(handles, labels, loc="upper center", bbox_to_anchor=(0.5, 0.938), ncol=3, frameon=False, fontsize=8.8)
fig.tight_layout(rect=[0, 0, 1, 0.855])
for ext in ("png", "svg"):
    fig.savefig(HERE / f"mrv-274-pmu-mechanism.{ext}")
plt.close(fig)
print("Saved", HERE / "mrv-274-pmu-mechanism.png")
