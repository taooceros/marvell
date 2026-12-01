#!/usr/bin/env python3
"""Plot MRV-295 (English): Fence-free MOVDIR64B vs CN106 DPI DMA packet-size crossover."""

import json
import statistics
from collections import defaultdict
from pathlib import Path

import matplotlib.pyplot as plt
from mrvplot import HERE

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
        ("push-gen", "MOVDIR64B Push (L1D-generated)", "-", "o"),
        ("push-mem", "MOVDIR64B Push (from host mem)", "--", "s"),
        ("dma-write", "Write L2-hot ring + DPI DMA", "-", "^"),
        ("dma-zerocopy", "Zero-copy DPI DMA (no host write)", ":", "D"),
    ]:
        xs, ys = med_by(rows, "sweep_oneway_l2", mode, "gbs")
        ax.plot(xs, ys, ls=ls, marker=mk, ms=5, lw=2.0, color=colors[mode], label=label)

    xs_l3, ys_l3 = med_by(rows, "pool_llc16m", "dma-write", "gbs")
    if xs_l3:
        ax.plot(xs_l3, ys_l3, ls=":", marker="P", ms=6, lw=1.8, color=colors["dma-write-l3"],
                label="Write L3-hot pool (16 MiB) + DMA")

    xs_d, ys_d = med_by(rows, "pool_dram96m", "dma-write", "gbs")
    if xs_d:
        ax.plot(xs_d, ys_d, ls="-.", marker="v", ms=6, lw=2.0, color=colors["dma-write-dram"],
                label="Write DRAM-cold pool (96 MiB) + DMA")

    ax.set_xscale("log", base=2)
    ax.set_xticks([64, 128, 256, 512, 1024, 2048, 4096])
    ax.set_xticklabels(["64", "128", "256", "512", "1K", "2K", "4K"])
    ax.set_xlabel("Packet Size (Bytes)")
    ax.set_ylabel("Effective Payload Bandwidth (GB/s)")
    ax.set_title("A. Saturated Bandwidth Crossover (No SFENCE, 1H→4C)")
    ax.set_ylim(0, 13.5)
    ax.legend(fontsize=7.6, loc="lower right", frameon=True)

    # Panel B: Active Host CPU cost (busy_ns_per_pkt)
    ax = axes[1]
    for mode, label, ls, mk in [
        ("push-gen", "MOVDIR64B Push (L1D-generated)", "-", "o"),
        ("push-mem", "MOVDIR64B Push (from host mem)", "--", "s"),
        ("dma-write", "Write L2-hot ring + DPI DMA", "-", "^"),
        ("dma-zerocopy", "Zero-copy DPI DMA", ":", "D"),
    ]:
        xs, ys = med_by(rows, "sweep_oneway_l2", mode, "busy_ns_per_pkt")
        ax.plot(xs, ys, ls=ls, marker=mk, ms=5, lw=2.0, color=colors[mode], label=label)

    xs_l3, ys_l3 = med_by(rows, "pool_llc16m", "dma-write", "busy_ns_per_pkt")
    if xs_l3:
        ax.plot(xs_l3, ys_l3, ls=":", marker="P", ms=6, lw=1.8, color=colors["dma-write-l3"],
                label="Write L3-hot pool (16 MiB) + DMA")

    xs_d, ys_d = med_by(rows, "pool_dram96m", "dma-write", "busy_ns_per_pkt")
    if xs_d:
        ax.plot(xs_d, ys_d, ls="-.", marker="v", ms=6, lw=2.0, color=colors["dma-write-dram"],
                label="Write DRAM-cold pool (96 MiB) + DMA")

    ax.set_xscale("log", base=2)
    ax.set_yscale("log")
    ax.set_xticks([64, 128, 256, 512, 1024, 2048, 4096])
    ax.set_xticklabels(["64", "128", "256", "512", "1K", "2K", "4K"])
    ax.set_xlabel("Packet Size (Bytes)")
    ax.set_ylabel("Active Host CPU Cost busy_ns / pkt (ns, log)")
    ax.set_title("B. Active Host CPU Cost (Excl. Credit Spin)")
    ax.legend(fontsize=7.6, loc="upper left", frameon=True)

    # Panel C: W=1 closed-loop RTT p50 (us)
    ax = axes[2]
    for mode, label, ls, mk in [
        ("push-gen", "MOVDIR64B Push (L1D-generated)", "-", "o"),
        ("push-mem", "MOVDIR64B Push (from host mem)", "--", "s"),
        ("dma-write", "Write L2-hot ring + DPI DMA", "-", "^"),
        ("dma-zerocopy", "Zero-copy DPI DMA", ":", "D"),
    ]:
        xs, ys = med_by(rows, "sweep_closed_w1", mode, "p50_ns")
        ax.plot(xs, [y / 1000.0 for y in ys], ls=ls, marker=mk, ms=5, lw=2.0,
                color=colors[mode], label=label)

    ax.set_xscale("log", base=2)
    ax.set_xticks([64, 128, 256, 512, 1024, 2048, 4096])
    ax.set_xticklabels(["64", "128", "256", "512", "1K", "2K", "4K"])
    ax.set_xlabel("Packet Size (Bytes)")
    ax.set_ylabel("W = 1 Closed-Loop RTT p50 (µs)")
    ax.set_title("C. Unloaded Latency (1H⇄1C, PEM0 WC Reply)")
    ax.set_ylim(0, 3.4)
    ax.legend(fontsize=7.6, loc="lower right", frameon=True)

    fig.suptitle(
        "MRV-295: Fence-Free MOVDIR64B DirectPush vs. Host-Memory / Zero-Copy DPI DMA Crossover "
        "(saturn cpu40 3.9 GHz, Uncore 2.2 GHz, CN106 4C u4 + 4×DPI VF, bad=torn=stale=0)",
        fontsize=10.2,
        y=0.98,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.93])
    png = HERE / "mrv-295-crossover-en.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-295-crossover-en.svg")
    plt.close(fig)
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
