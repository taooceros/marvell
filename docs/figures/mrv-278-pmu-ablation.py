#!/usr/bin/env python3
"""MRV-278 Hardware PMU & Single-Variable Mechanism Proof Chart (100% non-multiplexed).

Panel A: CN106 TX/mixed-core backend stall (ns/RPC) across 4mixed get64, 4mixed get256,
         split_4_4 get256, MC 4mixed get8.
Panel B: Host CPU busy_ns/req & PCIe MOVDIR64B write lines/RPC (CHA WCiLF verified) for
         SG2 vs vec4 vs nc_mrv272.
Panel C: 8-TX sparse frontier rate-adaptive empty-poll backoff (bk=0 vs adaptive 500ns)
         on KV split_4_8 get64/get256 and MC split_8_8 bm=0, annotated with TAD flood & p99.

Reads raw logs/mrv278-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-278-pmu-ablation.{png,svg}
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


def med_fn(key, fn):
    rs = grp.get(key, [])
    return statistics.median([fn(r) for r in rs]) if rs else None


def tx_stl_ns(r):
    g = r["card_group_per_rpc"]
    tgt = g["tx"] if "tx" in g else g["mixed"]
    return tgt.get("stall_backend", 0.0) / 2.0  # CN106 2.0 GHz


def b4e_mps(r):
    return r["card"]["bar4_empty_polls"] / max(r["client"]["dt_s"], 1e-6) / 1e6


def main():
    fig, (ax1, ax2, ax3) = plt.subplots(1, 3, figsize=(16.2, 5.6))

    COLORS = {
        "sg2_u8":    "#1d4ed8",
        "sg2":       "#0284c7",
        "vec4":      "#0f766e",
        "nc_mrv272": "#d97706",
        "wb_lmt":    "#dc2626",
    }
    LABELS = {
        "sg2_u8":    "MRV-275 SG2-u8",
        "sg2":       "MRV-275 SG2",
        "vec4":      "MRV-275 vec4",
        "nc_mrv272": "MRV-274 nc_mrv272",
        "wb_lmt":    "Normal-WB LMT",
    }

    # ── Panel A: Card TX/mixed backend stall (ns/RPC) ──
    a_xlbl = ["KV get64\n4mixed", "KV get256\n4mixed", "KV get256\nsplit_4_4", "MC get8\n4mixed H=4"]
    a_entries = [
        [("sg2_u8", ("kv", "4mixed", "get64", 4, 512, False, "mrv275_sg2_u8")),
         ("sg2",    ("kv", "4mixed", "get64", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "4mixed", "get64", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "4mixed", "get64", 4, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "4mixed", "get64", 4, 512, False, "wb_lmt"))],
        [("sg2",    ("kv", "4mixed", "get256", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "4mixed", "get256", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "4mixed", "get256", 4, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "4mixed", "get256", 4, 512, False, "wb_lmt"))],
        [("sg2",    ("kv", "split_4_4", "get256", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "split_4_4", "get256", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "split_4_4", "get256", 4, 512, False, "nc_mrv272")),
         ("wb_lmt", ("kv", "split_4_4", "get256", 4, 512, False, "wb_lmt"))],
        [("sg2",    ("mc", "4mixed", "get8", 4, 512, True, "mrv275_sg2")),
         ("vec4",   ("mc", "4mixed", "get8", 4, 512, True, "mrv275_vec4")),
         ("nc_mrv272", ("mc", "4mixed", "get8", 4, 512, True, "nc_mrv272")),
         ("wb_lmt", ("mc", "4mixed", "get8", 4, 512, True, "wb_lmt"))],
    ]
    x1 = np.arange(len(a_xlbl))
    seen1 = set()
    ymax1 = 0.0
    for gi, ents in enumerate(a_entries):
        n = len(ents)
        bw = 0.84 / n
        for bi, (lid, key) in enumerate(ents):
            v = med_fn(key, tx_stl_ns) or 0.0
            off = (bi - (n - 1) / 2.0) * bw
            lbl = LABELS[lid] if lid not in seen1 else None
            seen1.add(lid)
            ax1.bar(x1[gi] + off, v, bw * 0.86, color=COLORS[lid], edgecolor="#1e293b", linewidth=0.5, label=lbl, zorder=3)
            ymax1 = max(ymax1, v)
            ax1.text(x1[gi] + off, v + 4.0, f"{v:.0f}", ha="center", va="bottom", fontsize=7.0,
                     fontweight="bold" if lid in ("sg2_u8", "sg2") else "normal", color="#0f172a")
    ax1.set_xticks(x1)
    ax1.set_xticklabels(a_xlbl, fontsize=8.4)
    ax1.set_ylabel("卡侧 TX/混跑核 stall_backend (ns / RPC)", fontsize=9.0)
    ax1.set_title("A. 卡核后端停顿（零拷贝剥离整包读与拷贝）", fontsize=10.0, fontweight="bold", pad=8)
    ax1.set_ylim(0, ymax1 * 1.24)

    # ── Panel B: Host busy_ns/req + PCIe MOVDIR64B lines/RPC (SG2 vs vec4 vs nc_mrv272) ──
    b_xlbl = ["KV get64\n(4mixed)", "KV get256\n(split_4_4)", "MC get8\n(4mixed H=4)"]
    b_entries = [
        [("sg2_u8", ("kv", "4mixed", "get64", 4, 512, False, "mrv275_sg2_u8")),
         ("sg2",    ("kv", "4mixed", "get64", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "4mixed", "get64", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "4mixed", "get64", 4, 512, False, "nc_mrv272"))],
        [("sg2",    ("kv", "split_4_4", "get256", 4, 512, False, "mrv275_sg2")),
         ("vec4",   ("kv", "split_4_4", "get256", 4, 512, False, "mrv275_vec4")),
         ("nc_mrv272", ("kv", "split_4_4", "get256", 4, 512, False, "nc_mrv272"))],
        [("sg2",    ("mc", "4mixed", "get8", 4, 512, True, "mrv275_sg2")),
         ("vec4",   ("mc", "4mixed", "get8", 4, 512, True, "mrv275_vec4")),
         ("nc_mrv272", ("mc", "4mixed", "get8", 4, 512, True, "nc_mrv272"))],
    ]
    x2 = np.arange(len(b_xlbl))
    ymax2 = 0.0
    for gi, ents in enumerate(b_entries):
        n = len(ents)
        bw = 0.84 / n
        for bi, (lid, key) in enumerate(ents):
            hb = med_fn(key, lambda r: r["host"]["busy_ns_per_req"]) or 0.0
            ln = med_fn(key, lambda r: r["host"]["bar4_lines"] / max(r["host"]["tx_rpcs"], 1)) or 0.0
            off = (bi - (n - 1) / 2.0) * bw
            ax2.bar(x2[gi] + off, hb, bw * 0.86, color=COLORS[lid], edgecolor="#1e293b", linewidth=0.5, zorder=3)
            ymax2 = max(ymax2, hb)
            ax2.text(x2[gi] + off, hb + 6.0, f"{hb:.0f}\n{ln:.0f}行", ha="center", va="bottom", fontsize=7.2,
                     fontweight="bold" if lid in ("sg2_u8", "sg2") else "normal", color="#0f172a")
    ax2.set_xticks(x2)
    ax2.set_xticklabels(b_xlbl, fontsize=8.5)
    ax2.set_ylabel("主机核忙时 busy_ns (ns / RPC)", fontsize=9.0)
    ax2.set_title("B. 主机写放大对比（SG2 少写 1 行 vs vec4）", fontsize=10.0, fontweight="bold", pad=8)
    ax2.set_ylim(0, ymax2 * 1.28)

    # ── Panel C: 8-TX sparse frontier bk=0 vs adaptive 500ns (clean 2-bar paired) ──
    c_xlbl = ["KV split_4_8\nget64", "KV split_4_8\nget256", "MC split_8_8\nget8 bm=0"]
    c_pairs = [
        (("kv", "split_4_8", "get64", 4, 512, False, "mrv275_sg2"),
         ("kv", "split_4_8", "get64", 4, 512, False, "mrv275_sg2_abk")),
        (("kv", "split_4_8", "get256", 4, 512, False, "mrv275_sg2"),
         ("kv", "split_4_8", "get256", 4, 512, False, "mrv275_sg2_abk")),
        (("mc", "split_8_8", "get8", 8, 512, False, "mrv275_sg2"),
         ("mc", "split_8_8", "get8", 8, 512, False, "mrv275_sg2_abk")),
    ]
    x3 = np.arange(len(c_xlbl))
    ymax3 = 0.0
    for gi, (k_nobk, k_abk) in enumerate(c_pairs):
        bars = [
            ("#94a3b8", "SG2 零退避 (bk=0)", k_nobk),
            ("#0284c7", "SG2 自适应退避 (500ns)", k_abk),
        ]
        bw = 0.38
        for bi, (col, lbl, key) in enumerate(bars):
            mrps = med_fn(key, lambda r: r["client"]["achieved_mrps"]) or 0.0
            flood = med_fn(key, b4e_mps) or 0.0
            p99 = med_fn(key, lambda r: r["client"]["tot_p99_us"]) or 0.0
            off = (bi - 0.5) * bw
            ax3.bar(x3[gi] + off, mrps, bw * 0.88, color=col, edgecolor="#1e293b", linewidth=0.5,
                    label=lbl if gi == 0 else None, zorder=3)
            ymax3 = max(ymax3, mrps)
            ax3.text(
                x3[gi] + off, mrps + 1.0,
                f"{mrps:.1f}M\n{flood:.0f}M空读",
                ha="center", va="bottom", fontsize=7.5,
                fontweight="bold" if bi > 0 else "normal", color="#0f172a",
            )
            ax3.text(
                x3[gi] + off, mrps * 0.48,
                f"p99\n{p99:.1f}µs",
                ha="center", va="center", fontsize=7.3,
                fontweight="bold", color="#ffffff" if bi > 0 else "#0f172a",
            )
    ax3.set_xticks(x3)
    ax3.set_xticklabels(c_xlbl, fontsize=8.5)
    ax3.set_ylabel("端到端吞吐 (Mrps)", fontsize=9.0)
    ax3.set_title("C. 8-TX 稀疏前沿：自适应退避降空读 6.5–7.4×", fontsize=10.0, fontweight="bold", pad=8)
    ax3.set_ylim(0, ymax3 * 1.32)
    ax3.legend(loc="upper right", fontsize=7.8, frameon=True, facecolor="white", edgecolor="#cbd5e1")

    handles, labels = ax1.get_legend_handles_labels()
    fig.suptitle(
        "MRV-278 硬件 PMU 与单变量机理验证（CN106 核内/TAD + Saturn CHA/IIO 100% 非复用，n=3 中位数）",
        fontsize=12.0, fontweight="bold", y=0.985,
    )
    fig.legend(handles, labels, loc="upper center", bbox_to_anchor=(0.5, 0.942), ncol=5, frameon=False, fontsize=8.6)
    fig.tight_layout(rect=[0, 0, 1, 0.880])
    for ext in ("png", "svg"):
        fig.savefig(HERE / f"mrv-278-pmu-ablation.{ext}")
    plt.close(fig)
    print("Saved", HERE / "mrv-278-pmu-ablation.png")


if __name__ == "__main__":
    main()
