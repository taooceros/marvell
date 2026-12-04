#!/usr/bin/env python3
"""MRV-350: Cost of Coherence (Normal-WB 13.4 Mpps self-sustaining cliff vs MT_NORMAL_NC)
+ MT_NORMAL_NC manual load-pipelining (u1 / u1+prfm / u4 / adapt-u4) from verified CN106 logs."""
import json, statistics
from collections import defaultdict
from pathlib import Path
import matplotlib.pyplot as plt
import numpy as np
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG_COH = ROOT / "logs/mrv-350-2026-12-04/cost_of_coherence.jsonl"
LOG_272 = ROOT / "logs/mrv272-2026-11-29/runs.jsonl"
OUT = Path(__file__).with_suffix("")

def main():
    rows = defaultdict(list)
    for line in LOG_COH.read_text().splitlines():
        r = json.loads(line)
        if r["exp"].startswith("coh_"):
            rows[(r["work_mode"], r["bar4_mode"], r["window"])].append(r)

    W = [16, 32, 64, 128, 256, 512, 1024]
    med = lambda wm, b4, w, k: statistics.median(r[k] for r in rows[(wm, b4, w)])

    ow_nc = [med("oneway", "nc", w, "mpps") for w in W]
    ow_wb = [med("oneway", "wb", w, "mpps") for w in W]
    cl_nc = [med("closed", "nc", w, "mpps") for w in W]
    cl_wb = [med("closed", "wb", w, "mpps") for w in W]

    cl_nc_p99 = [med("closed", "nc", w, "p99_ns") / 1000.0 for w in W]
    cl_wb_p99 = [med("closed", "wb", w, "p99_ns") / 1000.0 for w in W]

    ow_nc_l2 = [med("oneway", "nc", w, "l2d_inval_per_pkt") for w in W]
    ow_wb_l2 = [med("oneway", "wb", w, "l2d_inval_per_pkt") for w in W]
    cl_wb_l2 = [med("closed", "wb", w, "l2d_inval_per_pkt") for w in W]

    ow_nc_cha = [med("oneway", "nc", w, "cha_wcilf_occ_avg") for w in W]
    ow_wb_cha = [med("oneway", "wb", w, "cha_wcilf_occ_avg") for w in W]
    cl_wb_cha = [med("closed", "wb", w, "cha_wcilf_occ_avg") for w in W]

    # Panel C: existing verified n=3 sf1c MT_NORMAL_NC pipelining data from MRV-272
    r272 = defaultdict(list)
    for line in LOG_272.read_text().splitlines():
        r = json.loads(line)
        r272[r["exp"]].append(r["mpps"])
    pipe_keys = [
        ("ow_sf1c_nc_u1_reg", "NC u1\n(P=1 串行)", "#64748b"),
        ("ow_sf1c_nc_u1_prfm", "NC u1+prfm\n(硬件 NOP)", "#94a3b8"),
        ("ow_sf1c_nc_u4_reg", "NC u4\n(P=4 流水线)", "#2563eb"),
        ("ow_sf1c_nc_adapt_u4_reg", "NC adapt-u4\n(自适应 P=4)", "#0f766e"),
    ]
    pipe_vals = [statistics.median(r272[k]) for k, _, _ in pipe_keys]
    wb_1c_ref = statistics.median(r272["ow_sf1c_wb_ldar_reg"])

    fig, axes = plt.subplots(1, 3, figsize=(15.4, 4.6), gridspec_kw={"width_ratios": [1.15, 1.15, 0.9]})

    # Panel A: Open-loop & Closed-loop Throughput vs W
    ax = axes[0]
    ax.axhspan(12.2, 14.8, color="#fee2e2", alpha=0.65, zorder=0)
    ax.plot(W, ow_nc, "o-", color="#1f77b4", lw=2.3, label="PushIO (MT_NORMAL_NC) 开环")
    ax.plot(W, ow_wb, "s-", color="#d62728", lw=2.2, label="Cacheable (Normal-WB) 开环")
    ax.plot(W, cl_nc, "^--", color="#2ca02c", lw=2.0, label="PushIO (MT_NORMAL_NC) 闭环")
    ax.plot(W, cl_wb, "D:", color="#ff7f0e", lw=2.0, label="Cacheable (Normal-WB) 闭环")

    ax.annotate("W=512: 6.8× 落差\n92.2 vs 13.6 Mpps",
                xy=(512, ow_nc[-2]), xytext=(68, 76),
                arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.2),
                fontsize=8.1, color="#1f77b4", fontweight="bold")
    ax.annotate("13.4 Mpps 负反馈自锁区\n(W=64..512 无法自愈)",
                xy=(128, 13.4), xytext=(18, 43),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.2),
                fontsize=8.0, color="#b91c1c", fontweight="bold")
    ax.annotate(f"闭环 W=1024:\nWB p99={cl_wb_p99[-1]:.1f}µs\n(NC {cl_nc_p99[-1]:.1f}µs, 9.8×)",
                xy=(1024, cl_wb[-1]), xytext=(145, 56),
                arrowprops=dict(arrowstyle="->", color="#c2410c", lw=1.1),
                fontsize=7.7, color="#c2410c", fontweight="bold")

    ax.set_xscale("log", base=2)
    ax.set_xticks(W, [str(w) for w in W])
    ax.set_xlabel("在途并发窗口 W（64 B 槽位，总跨 4 卡核）")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_ylim(0, 124)
    ax.set_title("(a) 开环与闭环吞吐相变（相同 u1 轮询代码）")
    ax.legend(loc="upper left", fontsize=7.6, frameon=True)
    ax.grid(True, alpha=0.3)

    # Panel B: Hardware PMU Root Cause
    ax = axes[1]
    l1 = ax.plot(W, ow_wb_l2, "s-", color="#d62728", lw=2.2, label="Normal-WB 开环 L2D_INVAL/包 (左轴)")
    l2 = ax.plot(W, cl_wb_l2, "D:", color="#ff7f0e", lw=2.0, label="Normal-WB 闭环 L2D_INVAL/包 (左轴)")
    l3 = ax.plot(W, ow_nc_l2, "o-", color="#1f77b4", lw=2.2, label="MT_NORMAL_NC L2D_INVAL/包 ≈0.0002 (左轴)")
    ax.set_xscale("log", base=2)
    ax.set_xticks(W, [str(w) for w in W])
    ax.set_xlabel("在途并发窗口 W（64 B 槽位）")
    ax.set_ylabel("ARM64 私有 L2 监听失效 (次/包)", color="#b91c1c")
    ax.set_ylim(-0.08, 2.95)
    ax.grid(True, alpha=0.3)

    ax2 = ax.twinx()
    l4 = ax2.plot(W, ow_wb_cha, "x--", color="#7c3aed", lw=1.8, ms=6.2, label="Normal-WB 开环 Host CHA 占用 (右轴)")
    l5 = ax2.plot(W, cl_wb_cha, "+-.", color="#6d28d9", lw=1.8, ms=6.8, label="Normal-WB 闭环 Host CHA 占用 (右轴)")
    l6 = ax2.plot(W, ow_nc_cha, ".--", color="#0d9488", lw=1.5, label="MT_NORMAL_NC Host CHA 占用 ≤9.9 (右轴)")
    ax2.set_ylabel("Host CHA WCILF 队列平均占用 (条)", color="#6d28d9")
    ax2.set_ylim(-5, 295)

    lines = l1 + l2 + l3 + l4 + l5 + l6
    labels = [l.get_label() for l in lines]
    ax.legend(lines, labels, loc="upper left", fontsize=7.0, frameon=True)
    ax.set_title("(b) 硬件 PMU 根因：L2 失效与 CHA 反压")

    # Panel C: MT_NORMAL_NC disables HW prefetcher -> Manual Load Pipelining (1 NIC core, 100GbE)
    ax = axes[2]
    x = np.arange(len(pipe_keys))
    bars = ax.bar(x, pipe_vals, color=[c for _, _, c in pipe_keys], width=0.58)
    ax.axhline(wb_1c_ref, color="#d62728", ls="--", lw=1.6, label=f"1核 WB 参考 ({wb_1c_ref:.1f} Mpps, 0.97 L2 inval)")
    for b, v in zip(bars, pipe_vals):
        ax.text(b.get_x() + b.get_width() / 2, v + 0.9, f"{v:.1f}", ha="center", va="bottom", fontsize=8.8, fontweight="bold")
    ax.annotate("+46.6%\n(掩盖 L3 延迟)", xy=(3, pipe_vals[3] + 0.4), xytext=(0.25, 34.5),
                arrowprops=dict(arrowstyle="->", color="#0f766e", lw=1.2),
                fontsize=8.1, color="#0f766e", fontweight="bold")
    ax.set_xticks(x, [lbl for _, lbl, _ in pipe_keys], fontsize=8.0)
    ax.set_ylabel("单卡核吞吐量 (Mpps)")
    ax.set_ylim(0, 49)
    ax.set_title("(c) NC 禁用预取→手动流水线 (1核, MRV-272)")
    ax.legend(loc="upper left", fontsize=7.3, frameon=True)
    ax.grid(True, axis="y", alpha=0.3)

    fig.suptitle("MRV-350：Cost of Coherence — Normal-WB 13.4 Mpps 自锁负循环 vs. MT_NORMAL_NC 及手动加载流水线（64 B, 100GbE, n=3, lost=0）", fontsize=11.0, y=1.02)
    fig.tight_layout()
    fig.savefig(f"{OUT}.png", dpi=180, bbox_inches="tight", facecolor="white")
    fig.savefig(f"{OUT}.svg", bbox_inches="tight", facecolor="white")
    print(f"Saved {OUT}.png and {OUT}.svg")

if __name__ == "__main__":
    main()
