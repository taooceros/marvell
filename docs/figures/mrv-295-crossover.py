#!/usr/bin/env python3
"""Plot MRV-295: Fence-free MOVDIR64B vs CN106 DPI DMA packet-size crossover."""

import json
import statistics
from collections import defaultdict
from pathlib import Path

import matplotlib.pyplot as plt
from mrvplot import save

LOG = Path(__file__).resolve().parents[2] / "logs" / "mrv295-2026-12-01" / "runs_v2.jsonl"


def load_runs():
    rows = []
    with LOG.open() as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            r = json.loads(line)
            assert r["card"]["bad"] == 0 and r["card"]["torn"] == 0 and r["host_lost"] == 0, r
            rows.append(r)
    return rows


def med_by(rows, tag, mode, field):
    by_sz = defaultdict(list)
    for r in rows:
        if r["tag"] == tag and r["mode"] == mode:
            by_sz[r["msg_bytes"]].append(r[field])
    xs = sorted(by_sz.keys())
    ys = [statistics.median(by_sz[x]) for x in xs]
    return xs, ys


def main():
    rows = load_runs()
    fig, axes = plt.subplots(1, 3, figsize=(15.5, 4.7))

    colors = {
        "push-gen": "#1f77b4",
        "push-mem": "#17becf",
        "dma-write": "#d62728",
        "dma-write-l3": "#ff7f0e",
        "dma-write-dram": "#8c1d18",
        "dma-zerocopy": "#2ca02c",
    }

    # Panel A: Effective payload bandwidth (GB/s)
    ax = axes[0]
    for mode, label, ls, mk in [
        ("push-gen", "MOVDIR64B 直推 (L1D 生成)", "-", "o"),
        ("push-mem", "MOVDIR64B 读内存直推", "--", "s"),
        ("dma-write", "写 L2 热内存 + DPI DMA", "-", "^"),
        ("dma-zerocopy", "零拷贝 DPI DMA (不写内存)", ":", "D"),
    ]:
        xs, ys = med_by(rows, "sweep_oneway_l2", mode, "gbs")
        ax.plot(xs, ys, ls=ls, marker=mk, ms=5, lw=2.0, color=colors[mode], label=label)

    xs_l3, ys_l3 = med_by(rows, "pool_llc16m", "dma-write", "gbs")
    if xs_l3:
        ax.plot(xs_l3, ys_l3, ls=":", marker="P", ms=6, lw=1.8, color=colors["dma-write-l3"],
                label="写 L3 热池 (16 MiB) + DMA")

    xs_d, ys_d = med_by(rows, "pool_dram96m", "dma-write", "gbs")
    if xs_d:
        ax.plot(xs_d, ys_d, ls="-.", marker="v", ms=6, lw=2.0, color=colors["dma-write-dram"],
                label="写 DRAM 冷池 (96 MiB) + DMA")

    ax.set_xscale("log", base=2)
    ax.set_xticks([64, 128, 256, 512, 1024, 2048, 4096])
    ax.set_xticklabels(["64", "128", "256", "512", "1K", "2K", "4K"])
    ax.set_xlabel("包长 (Bytes)")
    ax.set_ylabel("单向有效带宽 (GB/s)")
    ax.set_title("A. 饱和带宽交叉点 (无 SFENCE, 1H→4C)")
    ax.set_ylim(0, 13.5)
    ax.legend(fontsize=7.8, loc="lower right", frameon=True)

    # Panel B: Active Host CPU cost (busy_ns_per_pkt)
    ax = axes[1]
    for mode, label, ls, mk in [
        ("push-gen", "MOVDIR64B 直推 (L1D 生成)", "-", "o"),
        ("push-mem", "MOVDIR64B 读内存直推", "--", "s"),
        ("dma-write", "写 L2 热内存 + DPI DMA", "-", "^"),
        ("dma-zerocopy", "零拷贝 DPI DMA", ":", "D"),
    ]:
        xs, ys = med_by(rows, "sweep_oneway_l2", mode, "busy_ns_per_pkt")
        ax.plot(xs, ys, ls=ls, marker=mk, ms=5, lw=2.0, color=colors[mode], label=label)

    xs_l3, ys_l3 = med_by(rows, "pool_llc16m", "dma-write", "busy_ns_per_pkt")
    if xs_l3:
        ax.plot(xs_l3, ys_l3, ls=":", marker="P", ms=6, lw=1.8, color=colors["dma-write-l3"],
                label="写 L3 热池 (16 MiB) + DMA")

    xs_d, ys_d = med_by(rows, "pool_dram96m", "dma-write", "busy_ns_per_pkt")
    if xs_d:
        ax.plot(xs_d, ys_d, ls="-.", marker="v", ms=6, lw=2.0, color=colors["dma-write-dram"],
                label="写 DRAM 冷池 (96 MiB) + DMA")

    ax.set_xscale("log", base=2)
    ax.set_yscale("log")
    ax.set_xticks([64, 128, 256, 512, 1024, 2048, 4096])
    ax.set_xticklabels(["64", "128", "256", "512", "1K", "2K", "4K"])
    ax.set_xlabel("包长 (Bytes)")
    ax.set_ylabel("主机核活跃开销 busy_ns / pkt (ns, 对数)")
    ax.set_title("B. 主机 CPU 实际开销 (剔除等信用空转)")
    ax.legend(fontsize=7.8, loc="upper left", frameon=True)

    # Panel C: W=1 closed-loop RTT p50 (us)
    ax = axes[2]
    for mode, label, ls, mk in [
        ("push-gen", "MOVDIR64B 直推 (L1D 生成)", "-", "o"),
        ("push-mem", "MOVDIR64B 读内存直推", "--", "s"),
        ("dma-write", "写 L2 热内存 + DPI DMA", "-", "^"),
        ("dma-zerocopy", "零拷贝 DPI DMA", ":", "D"),
    ]:
        xs, ys = med_by(rows, "sweep_closed_w1", mode, "p50_ns")
        ax.plot(xs, [y / 1000.0 for y in ys], ls=ls, marker=mk, ms=5, lw=2.0,
                color=colors[mode], label=label)

    ax.set_xscale("log", base=2)
    ax.set_xticks([64, 128, 256, 512, 1024, 2048, 4096])
    ax.set_xticklabels(["64", "128", "256", "512", "1K", "2K", "4K"])
    ax.set_xlabel("包长 (Bytes)")
    ax.set_ylabel("W = 1 闭环 RTT p50 (µs)")
    ax.set_title("C. 空载延迟对照 (1H⇄1C, PEM0 WC 回程)")
    ax.set_ylim(0, 3.4)
    ax.legend(fontsize=7.8, loc="lower right", frameon=True)

    fig.suptitle(
        "MRV-295 (v2 卡侧 u4 去瓶颈)：无 SFENCE 下 MOVDIR64B 直推 vs 写内存/零拷贝 DPI DMA 全包长交叉点"
        "（saturn cpu40 3.9 GHz, Uncore 2.2 GHz, CN106 4C u4 + 4×DPI VF, 全部 bad=torn=stale=0）",
        fontsize=10.2,
        y=0.98,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.93])
    from mrvplot import HERE
    png = HERE / "mrv-295-crossover.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-295-crossover.svg")
    plt.close(fig)
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
