#!/usr/bin/env python3
"""MRV-279 Hardware & Bottleneck Attribution Figure:
  Panel A: Three-stage active utilization (Card RX_act% vs Host% vs Card TX_act%)
  Panel B: Dedicated 1-TX core cycle & instruction breakdown (compute vs backend stall)
  Panel C: W=1 E2E p50 / p99 latency verification (zero regression across decoupled fan-in)

Reads raw logs/mrv279-2026-11-29/runs.jsonl and writes:
  docs/figures/mrv-279-bottleneck-pmu.{png,svg}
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


def med(grp, key, fn):
    rs = grp[key]
    assert len(rs) == 3, f"Expected 3 reps for {key}, got {len(rs)}"
    return statistics.median([fn(r) for r in rs])


def rx_act_pct(r):
    return r["card"]["rx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["dt_s"], 1e-6)


def tx_act_pct(r):
    return r["card"]["tx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["dt_s"], 1e-6)


def main():
    grp = load_groups()
    fig, axes = plt.subplots(1, 3, figsize=(17.6, 5.5), gridspec_kw={"width_ratios": [1.22, 1.15, 0.90]})

    # Panel A: Three-stage active utilization across key configurations
    stage_cfgs = [
        ("1mixed\nnoRx", ("kv", "1mixed", "mrv275_sg2_u8", "get64", 1, 4, 512, False, False)),
        ("split_1_1\nnoRx", ("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 4, 512, False, False)),
        ("split_1_1\nrxOpt", ("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 4, 512, True, False)),
        ("split_8_1\nget64", ("kv", "split_8_1", "mrv275_sg2_u8", "get64", 8, 16, 1024, True, False)),
        ("split_8_2\nget64", ("kv", "split_8_2", "mrv275_sg2_u8", "get64", 8, 16, 1024, True, False)),
        ("split_8_1\nget256", ("kv", "split_8_1", "mrv275_sg2", "get256", 8, 16, 512, True, False)),
        ("MC H=8\n8_1", ("mc", "split_8_1", "mrv275_sg2", "get8", 8, 16, 1024, True, True)),
        ("MC H=16\n8_1", ("mc", "split_8_1", "mrv275_sg2", "get8", 16, 16, 1024, True, True)),
    ]
    x = np.arange(len(stage_cfgs))
    w = 0.25
    rx_vals = [min(med(grp, k, rx_act_pct), 100.0) for _, k in stage_cfgs]
    h_vals = [min(med(grp, k, lambda r: r["host_busy_pct"]), 100.0) for _, k in stage_cfgs]
    tx_vals = [min(med(grp, k, tx_act_pct), 100.0) for _, k in stage_cfgs]

    ax = axes[0]
    b1 = ax.bar(x - w, rx_vals, width=w, color="#0284c7", edgecolor="#1e293b", linewidth=0.5, label="卡 RX 核活跃忙碌%", zorder=3)
    b2 = ax.bar(x, h_vals, width=w, color="#f59e0b", edgecolor="#1e293b", linewidth=0.5, label="主机 Host 核忙碌%", zorder=3)
    b3 = ax.bar(x + w, tx_vals, width=w, color="#0f766e", edgecolor="#1e293b", linewidth=0.5, label="卡 TX 核活跃忙碌%", zorder=3)
    for bars in (b1, b2, b3):
        for bar in bars:
            v = bar.get_height()
            ax.text(bar.get_x() + bar.get_width() / 2, v + 1.4, f"{v:.0f}", ha="center", va="bottom", fontsize=6.7)
    ax.axhline(90, color="#dc2626", linestyle="--", linewidth=0.9, alpha=0.65)
    ax.set_xticks(x)
    ax.set_xticklabels([lbl for lbl, _ in stage_cfgs], fontsize=8.0)
    ax.set_ylim(0, 114)
    ax.set_ylabel("活跃窗口忙碌占比 (%)", fontsize=9.3)
    ax.set_title("A. 三级流水线忙碌占比与瓶颈转移验证\n(按实测活跃窗口 wall_s/dt_s 归一化)", fontsize=10.3, fontweight="bold", pad=10)
    ax.legend(loc="upper right", fontsize=7.6, frameon=True, facecolor="white", framealpha=0.9, ncol=3)
    ax.set_axisbelow(True)

    # Panel B: 1-TX Core Microarchitecture Cost Breakdown (split_8_1)
    pmu_cfgs = [
        ("KV64\nsg2_u8", ("kv", "split_8_1", "mrv275_sg2_u8", "get64", 8, 16, 1024, True, False)),
        ("KV64\nwb_lmt", ("kv", "split_8_1", "wb_lmt", "get64", 8, 16, 1024, True, False)),
        ("KV64\nnc_272", ("kv", "split_8_1", "nc_mrv272", "get64", 8, 16, 1024, True, False)),
        ("MC8\nsg2", ("mc", "split_8_1", "mrv275_sg2", "get8", 16, 16, 1024, True, True)),
        ("MC8\nwb_lmt", ("mc", "split_8_1", "wb_lmt", "get8", 16, 16, 1024, True, True)),
        ("MC8\nnc_272", ("mc", "split_8_1", "nc_mrv272", "get8", 16, 16, 1024, True, True)),
        ("KV256\nsg2", ("kv", "split_8_1", "mrv275_sg2", "get256", 8, 16, 512, True, False)),
        ("KV256\nwb_lmt", ("kv", "split_8_1", "wb_lmt", "get256", 8, 16, 512, True, False)),
        ("KV256\nnc_272", ("kv", "split_8_1", "nc_mrv272", "get256", 8, 16, 512, True, False)),
    ]
    xb = np.arange(len(pmu_cfgs))
    tot_cyc = [med(grp, k, lambda r: r["card_group_per_rpc"]["tx"]["cycles"]) for _, k in pmu_cfgs]
    stl_cyc = [med(grp, k, lambda r: r["card_group_per_rpc"]["tx"]["stall_backend"]) for _, k in pmu_cfgs]
    act_cyc = [max(t - s, 0.0) for t, s in zip(tot_cyc, stl_cyc)]
    insts = [med(grp, k, lambda r: r["card_group_per_rpc"]["tx"]["inst"]) for _, k in pmu_cfgs]

    axb = axes[1]
    axb.bar(xb, act_cyc, width=0.56, color="#0f766e", edgecolor="#1e293b", linewidth=0.5, label="有效执行周期 (cyc/RPC)", zorder=3)
    axb.bar(xb, stl_cyc, bottom=act_cyc, width=0.56, color="#fb923c", edgecolor="#1e293b", linewidth=0.5, label="后端停顿 stall_backend", zorder=3)
    for i, (tc, ins) in enumerate(zip(tot_cyc, insts)):
        axb.text(
            i, tc + 6.0, f"{tc:.0f}c\n({ins:.0f}i)",
            ha="center", va="bottom", fontsize=6.7, fontweight="bold" if i in (0, 3, 6) else "normal",
            linespacing=1.02,
        )
    axb.axvline(2.5, color="#cbd5e1", linestyle=":", linewidth=1.1)
    axb.axvline(5.5, color="#cbd5e1", linestyle=":", linewidth=1.1)
    axb.set_xticks(xb)
    axb.set_xticklabels([lbl for lbl, _ in pmu_cfgs], fontsize=7.4)
    axb.set_ylim(0, max(tot_cyc) * 1.24)
    axb.set_ylabel("单 TX 核周期 / RPC (2.0 GHz Neoverse-N2)", fontsize=9.3)
    axb.set_title("B. 单 TX 核满载微架构成本 (split_8_1)\n(标注：总周期 c / 指令数 i)", fontsize=10.3, fontweight="bold", pad=10)
    axb.legend(loc="upper left", fontsize=7.8, frameon=True, facecolor="white", framealpha=0.9)
    axb.set_axisbelow(True)

    # Panel C: W=1 E2E p50 & p99 latency
    w1_cfgs = [
        ("KV64\nsplit sg2", ("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 1, 1, True, False)),
        ("KV64\nsplit nc", ("kv", "split_1_1", "nc_mrv272", "get64", 1, 1, 1, True, False)),
        ("KV64\n1m sdp", ("kv", "1mixed", "sdp_fair", "get64", 1, 1, 1, True, False)),
        ("KV256\nsplit sg2", ("kv", "split_1_1", "mrv275_sg2", "get256", 1, 1, 1, True, False)),
        ("MC8\n8_1 sg2", ("mc", "split_8_1", "mrv275_sg2", "get8", 1, 1, 1, True, True)),
        ("MC8\n4m sdp", ("mc", "4mixed", "sdp_fair", "get8", 1, 1, 1, True, True)),
    ]
    xc = np.arange(len(w1_cfgs))
    p50s = [med(grp, k, lambda r: r["client"]["tot_p50_us"]) for _, k in w1_cfgs]
    p99s = [med(grp, k, lambda r: r["client"]["tot_p99_us"]) for _, k in w1_cfgs]

    axc = axes[2]
    axc.bar(xc - 0.18, p50s, width=0.34, color="#2563eb", edgecolor="#1e293b", linewidth=0.5, label="E2E p50 (µs)", zorder=3)
    axc.bar(xc + 0.18, p99s, width=0.34, color="#93c5fd", edgecolor="#1e293b", linewidth=0.5, label="E2E p99 (µs)", zorder=3)
    for i, (v50, v99) in enumerate(zip(p50s, p99s)):
        axc.text(i - 0.18, v50 + 0.18, f"{v50:.2f}", ha="center", va="bottom", fontsize=7.0, fontweight="bold")
        axc.text(i + 0.18, v99 + 0.18, f"{v99:.2f}", ha="center", va="bottom", fontsize=6.9)
    axc.set_xticks(xc)
    axc.set_xticklabels([lbl for lbl, _ in w1_cfgs], fontsize=7.8)
    axc.set_ylim(0, max(p99s) * 1.24)
    axc.set_ylabel("端到端 RTT (µs, W=1)", fontsize=9.3)
    axc.set_title("C. W=1 低负载延迟无回归验证\n(多子环扇入下 K=1 零额外延迟)", fontsize=10.3, fontweight="bold", pad=10)
    axc.legend(loc="upper left", fontsize=7.8, frameon=True, facecolor="white", framealpha=0.9)
    axc.set_axisbelow(True)

    fig.suptitle(
        "MRV-279 硬件 PMU 归因：三级瓶颈转移、单 TX 核微架构成本拆解与 W=1 零延迟回归",
        fontsize=11.8, fontweight="bold", y=1.02,
    )
    fig.tight_layout()
    png = HERE / "mrv-279-bottleneck-pmu.png"
    fig.savefig(png, bbox_inches="tight", pad_inches=0.14)
    fig.savefig(HERE / "mrv-279-bottleneck-pmu.svg", bbox_inches="tight", pad_inches=0.14)
    plt.close(fig)
    print("Saved", png)


if __name__ == "__main__":
    main()
