#!/usr/bin/env python3
"""MRV-350: Cost of Coherence (Normal-WB 13.4 Mpps cliff vs MT_NORMAL_NC),
Host CHA TOR backpressure & Socket-1 neighbor L3 latency (1-core MRV-350 + multi-core MRV-323),
and MT_NORMAL_NC manual load-pipelining (MRV-272)."""
import json, statistics
from collections import defaultdict
from pathlib import Path
import matplotlib.pyplot as plt
import numpy as np
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
LOG_COH = ROOT / "logs/mrv-350-2026-12-04/cost_of_coherence.jsonl"
LOG_NBR = ROOT / "logs/mrv-350-2026-12-04/cost_of_coherence_neighbor.jsonl"
LOG_323 = ROOT / "logs/mrv-323-2026-12-01/runs.jsonl"
LOG_272 = ROOT / "logs/mrv272-2026-11-29/runs.jsonl"
OUT = Path(__file__).with_suffix("")

def main():
    rows = defaultdict(list)
    for line in LOG_COH.read_text().splitlines():
        r = json.loads(line)
        if r["exp"].startswith("coh_"):
            rows[(r["work_mode"], r["bar4_mode"], r["window"])].append(r)

    nbr_rows = defaultdict(list)
    solo_l3 = []
    for line in LOG_NBR.read_text().splitlines():
        r = json.loads(line)
        if r.get("exp") == "solo_neighbor_l3":
            solo_l3.append(r["neighbor_l3_p50_ns"])
        elif r.get("exp", "").startswith("nbr_"):
            nbr_rows[(r["work_mode"], r["bar4_mode"], r["window"])].append(r)

    W = [16, 32, 64, 128, 256, 512, 1024]
    med = lambda d, wm, b4, w, k: statistics.median(r[k] for r in d[(wm, b4, w)])

    ow_nc = [med(rows, "oneway", "nc", w, "mpps") for w in W]
    ow_wb = [med(rows, "oneway", "wb", w, "mpps") for w in W]
    cl_nc = [med(rows, "closed", "nc", w, "mpps") for w in W]
    cl_wb = [med(rows, "closed", "wb", w, "mpps") for w in W]
    cl_nc_p99 = [med(rows, "closed", "nc", w, "p99_ns") / 1000.0 for w in W]
    cl_wb_p99 = [med(rows, "closed", "wb", w, "p99_ns") / 1000.0 for w in W]

    ow_nc_l2 = [med(rows, "oneway", "nc", w, "l2d_inval_per_pkt") for w in W]
    ow_wb_l2 = [med(rows, "oneway", "wb", w, "l2d_inval_per_pkt") for w in W]
    cl_wb_l2 = [med(rows, "closed", "wb", w, "l2d_inval_per_pkt") for w in W]

    ow_nc_cha = [med(nbr_rows, "oneway", "nc", w, "cha_wcilf_occ_avg") for w in W]
    ow_wb_cha = [med(nbr_rows, "oneway", "wb", w, "cha_wcilf_occ_avg") for w in W]
    cl_wb_cha = [med(nbr_rows, "closed", "wb", w, "cha_wcilf_occ_avg") for w in W]
    nbr_wb_p99 = [med(nbr_rows, "closed", "wb", w, "neighbor_l3_p99_ns") for w in W]
    nbr_nc_p99 = [med(nbr_rows, "closed", "nc", w, "neighbor_l3_p99_ns") for w in W]

    # MRV-323 multi-core CHA TOR saturation -> Socket-1 cpu48 neighbor L3 latency
    m323_unp, m323_dp = [], []
    for line in LOG_323.read_text().splitlines():
        r = json.loads(line)
        if r.get("exp") == "multicore_l3":
            if r["mode"] == "bf_unfenced":
                m323_unp.append((r["cores"], r["cha_occ"], r["l3_mean_ns"], r["l3_p99_ns"]))
            elif r["mode"] == "directpush":
                m323_dp.append((r["cores"], r["cha_occ"], r["l3_mean_ns"], r["l3_p99_ns"]))
    m323_unp.sort()
    m323_dp.sort()

    # MRV-272 sf1c MT_NORMAL_NC manual pipelining
    r272 = defaultdict(list)
    for line in LOG_272.read_text().splitlines():
        r = json.loads(line)
        r272[r["exp"]].append(r["mpps"])
    pipe_keys = [
        ("ow_sf1c_nc_u1_reg", "NC u1\n(P=1)", "#64748b"),
        ("ow_sf1c_nc_u1_prfm", "NC+prfm\n(NOP)", "#94a3b8"),
        ("ow_sf1c_nc_u4_reg", "NC u4\n(P=4)", "#2563eb"),
        ("ow_sf1c_nc_adapt_u4_reg", "adapt-u4\n(自适应)", "#0f766e"),
    ]
    pipe_vals = [statistics.median(r272[k]) for k, _, _ in pipe_keys]
    wb_1c_ref = statistics.median(r272["ow_sf1c_wb_ldar_reg"])

    fig, axes = plt.subplots(2, 2, figsize=(13.0, 8.2))

    # (a) Open-loop & Closed-loop Throughput vs W
    ax = axes[0, 0]
    ax.axhspan(12.2, 14.8, color="#fee2e2", alpha=0.65, zorder=0)
    ax.plot(W, ow_nc, "o-", color="#1f77b4", lw=2.3, label="PushIO (MT_NORMAL_NC) 开环")
    ax.plot(W, ow_wb, "s-", color="#d62728", lw=2.2, label="Cacheable (Normal-WB) 开环")
    ax.plot(W, cl_nc, "^--", color="#2ca02c", lw=2.0, label="PushIO (MT_NORMAL_NC) 闭环")
    ax.plot(W, cl_wb, "D:", color="#ff7f0e", lw=2.0, label="Cacheable (Normal-WB) 闭环")
    ax.annotate("W=512: 6.8× 落差\n92.2 vs 13.6 Mpps",
                xy=(512, ow_nc[-2]), xytext=(68, 76),
                arrowprops=dict(arrowstyle="->", color="#1f77b4", lw=1.2),
                fontsize=8.2, color="#1f77b4", fontweight="bold")
    ax.annotate("13.4 Mpps 负反馈自锁区\n(W=64..512 无法自愈)",
                xy=(128, 13.4), xytext=(18, 42),
                arrowprops=dict(arrowstyle="->", color="#b91c1c", lw=1.2),
                fontsize=8.1, color="#b91c1c", fontweight="bold")
    ax.annotate(f"闭环 W=1024: WB p99={cl_wb_p99[-1]:.1f}µs\n(NC {cl_nc_p99[-1]:.1f}µs, 9.8×)",
                xy=(1024, cl_wb[-1]), xytext=(140, 56),
                arrowprops=dict(arrowstyle="->", color="#c2410c", lw=1.1),
                fontsize=7.9, color="#c2410c", fontweight="bold")
    ax.set_xscale("log", base=2)
    ax.set_xticks(W, [str(w) for w in W])
    ax.set_xlabel("在途并发窗口 W（64 B 槽位，总跨 4 卡核）")
    ax.set_ylabel("吞吐量 (Mpps)")
    ax.set_ylim(0, 124)
    ax.set_title("(a) 开环与闭环吞吐相变（相同 u1 轮询代码）")
    ax.legend(loc="upper left", fontsize=7.8, frameon=True)
    ax.grid(True, alpha=0.3)

    # (b) Hardware PMU Root Cause (1-core L2D_INVAL + Host CHA WCILF)
    ax = axes[0, 1]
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
    l6 = ax2.plot(W, ow_nc_cha, ".--", color="#0d9488", lw=1.5, label="MT_NORMAL_NC Host CHA 占用 ≤14.7 (右轴)")
    ax2.set_ylabel("Host CHA WCILF 队列平均占用 (条)", color="#6d28d9")
    ax2.set_ylim(-5, 295)
    lines = l1 + l2 + l3 + l4 + l5 + l6
    ax.legend(lines, [l.get_label() for l in lines], loc="upper left", fontsize=7.2, frameon=True)
    ax.set_title("(b) 单核 PMU 根因：L2 失效与单核 Host CHA 反压（达 225 条/核）")

    # (c) Socket-1 Neighbor L3 Latency vs Host CHA TOR Occupancy (1-core MRV-350 + multi-core MRV-323)
    ax = axes[1, 0]
    # Plot MRV-323 multi-core CHA saturation curve
    unp_cha = [x[1] for x in m323_unp]
    unp_mean = [x[2] for x in m323_unp]
    unp_p99 = [x[3] for x in m323_unp]
    dp_cha = [x[1] for x in m323_dp]
    dp_p99 = [x[3] for x in m323_dp]
    ax.plot(unp_cha, unp_p99, "s-", color="#d62728", lw=2.3, label="无信用/CHA 拥塞 Neighbor L3 p99 (MRV-323, 1→8核)")
    ax.plot(unp_cha, unp_mean, "o--", color="#ff7f0e", lw=2.0, label="无信用/CHA 拥塞 Neighbor L3 mean (MRV-323)")
    ax.plot(dp_cha, dp_p99, "^-", color="#1f77b4", lw=2.2, label="PushIO 信用流控 Neighbor L3 p99 (≤102 CHA, 2→8核)")
    ax.scatter([126.1, 225.4], [nbr_wb_p99[-2], nbr_wb_p99[-1]], color="#7c3aed", s=55, zorder=5,
               label=f"1核 Normal-WB W=512/1024 (126/225 CHA, L3={nbr_wb_p99[-1]:.1f}ns)")
    ax.annotate("4核: 526 CHA\np99=183.6 ns (5.7×)", xy=(525.9, 183.6), xytext=(290, 260),
                arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.2),
                fontsize=8.1, color="#b91c1c", fontweight="bold")
    ax.annotate("8核: 649 CHA\np99=612.8 ns (18.9×)", xy=(648.6, 612.8), xytext=(415, 440),
                arrowprops=dict(arrowstyle="->", color="#d62728", lw=1.2),
                fontsize=8.1, color="#b91c1c", fontweight="bold")
    ax.annotate("1核仅占 126–225/1024 TOR\n多核叠加即打穿 Neighbor L3",
                xy=(225.4, nbr_wb_p99[-1]), xytext=(160, 115),
                arrowprops=dict(arrowstyle="->", color="#7c3aed", lw=1.1),
                fontsize=7.8, color="#5b21b6", fontweight="bold")
    ax.set_xlabel("Socket-1 Host CHA WCILF 队列平均占用 (条 / 总 ~1024 TOR)")
    ax.set_ylabel("同 Socket Neighbor cpu48 L3 延迟 (ns)")
    ax.set_xlim(-15, 700)
    ax.set_ylim(0, 680)
    ax.set_title("(c) Host CHA 占满 → 同 Socket Neighbor L3 尾延迟飙升 18.9×")
    ax.legend(loc="upper left", fontsize=7.2, frameon=True)
    ax.grid(True, alpha=0.3)

    # (d) MT_NORMAL_NC disables HW prefetcher -> Manual Load Pipelining (1 NIC core, MRV-272)
    ax = axes[1, 1]
    x = np.arange(len(pipe_keys))
    bars = ax.bar(x, pipe_vals, color=[c for _, _, c in pipe_keys], width=0.55)
    ax.axhline(wb_1c_ref, color="#d62728", ls="--", lw=1.6, label=f"1核 WB 参考 ({wb_1c_ref:.1f} Mpps, 0.97 L2 inval)")
    for b, v in zip(bars, pipe_vals):
        ax.text(b.get_x() + b.get_width() / 2, v + 0.9, f"{v:.1f}", ha="center", va="bottom", fontsize=9.0, fontweight="bold")
    ax.annotate("+46.6% (掩盖 L3 延迟)", xy=(3, pipe_vals[3] + 0.4), xytext=(0.15, 35.0),
                arrowprops=dict(arrowstyle="->", color="#0f766e", lw=1.2),
                fontsize=8.4, color="#0f766e", fontweight="bold")
    ax.set_xticks(x, [lbl for _, lbl, _ in pipe_keys], fontsize=8.4)
    ax.set_ylabel("单卡核吞吐量 (Mpps)")
    ax.set_ylim(0, 49)
    ax.set_title("(d) MT_NORMAL_NC 禁用硬件预取 → 手动加载流水线 (1核, MRV-272)")
    ax.legend(loc="upper left", fontsize=7.8, frameon=True)
    ax.grid(True, axis="y", alpha=0.3)

    fig.suptitle("MRV-350：Cost of Coherence 全景 — 13.4 Mpps 自锁负循环、CHA 反压与 Neighbor L3 干扰、NC 手动流水线（64 B, n=3, lost=0）", fontsize=11.0, y=1.01)
    fig.tight_layout()
    fig.savefig(f"{OUT}.png", dpi=180, bbox_inches="tight", facecolor="white")
    fig.savefig(f"{OUT}.svg", bbox_inches="tight", facecolor="white")
    print(f"Saved {OUT}.png and {OUT}.svg")

if __name__ == "__main__":
    main()
