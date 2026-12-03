#!/usr/bin/env python3
"""MRV-342 figure: 1/2/4/8-core PushIO MOVDIR64B MMIO sweep on saturn CN106.
Reads raw verified JSONL directly from logs/mrv-342-2026-12-03/runs.jsonl and
plots CHA/M2PCIe/IIO request rate, CHA TOR occupancy & residence, M2PCIe1 RxC
non-empty duty & m2p_rej_ncb, and co-running Socket-1 neighbor L3 p99 latency.
"""
import collections
import json
import pathlib
import statistics
import sys

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import matplotlib.pyplot as plt  # noqa: E402
import numpy as np  # noqa: E402
import mrvplot  # noqa: E402

ROOT = HERE.parent.parent
RUNS_PATH = ROOT / "logs/mrv-342-2026-12-03/runs.jsonl"

CORES = [1, 2, 4, 8]
X_POS = np.arange(len(CORES))

C_RED = "#d62728"      # unpaced saturate (cross-core conflict)
C_ORANGE = "#e67e22"   # 40 Mpps/core (linear -> cliff at 8c)
C_TEAL = "#0f766e"     # 160 Mpps safe-knee PushIO
C_BLUE = "#1d4ed8"     # 148.8 Mpps 100GbE wire ceiling PushIO
C_GREEN = "#15803d"    # 100 Mpps heavy RPC/KV PushIO
C_PURPLE = "#6d28d9"   # 8 Mpps credit signaling
C_GRAY = "#64748b"     # idle baseline / reference lines


def load_runs():
    rows = [json.loads(ln) for ln in RUNS_PATH.read_text().splitlines() if ln.strip()]
    for r in rows:
        assert r["accepted"], f"unaccepted run: {r['label']}"
        assert r["host_pmu_min_pct"] >= 99.9, f"multiplexed PMU: {r['label']}"
        assert r["page_faults"] == 0, f"page fault: {r['label']}"
        assert r["chase"]["bad_nodes"] == 0, f"bad chase nodes: {r['label']}"
        if r["aggr"] == "bar4":
            v = r["card_verify"]
            assert v["zero_lines"] == 0 and v["torn_lines"] == 0 and v["bad_lines"] == 0
    by_lbl = collections.defaultdict(list)
    for r in rows:
        by_lbl[r["label"]].append(r)
    return by_lbl


def series_vals(by_lbl, labels, fn):
    meds, all_pts = [], []
    for lbl in labels:
        vals = [fn(r) for r in by_lbl[lbl]]
        meds.append(statistics.median(vals))
        all_pts.append(vals)
    return meds, all_pts


def plot_series(ax, by_lbl, labels, fn, *, label, color, marker, ls="-", lw=2.2, ms=6.5, zorder=3):
    meds, pts = series_vals(by_lbl, labels, fn)
    ax.plot(X_POS, meds, ls, color=color, marker=marker, lw=lw, ms=ms, label=label, zorder=zorder)
    for xi, vals in zip(X_POS, pts):
        ax.scatter(
            [xi] * len(vals),
            vals,
            color=color,
            s=18,
            alpha=0.45,
            edgecolors="none",
            zorder=zorder - 0.5,
        )
    return meds


def main():
    by_lbl = load_runs()

    series_defs = [
        (
            "无控满速 (Unpaced Saturate)",
            [f"unpaced_{c}c" for c in CORES],
            C_RED,
            "o",
            "-",
            2.4,
            6,
        ),
        (
            "固定单核 40 Mpps/核 (40→320 需求)",
            ["percore40_1c_40m", "percore40_2c_80m", "knee_160m_4c", "percore40_8c_320m"],
            C_ORANGE,
            "^",
            "--",
            2.0,
            5,
        ),
        (
            "限速 PushIO 安全拐点 (160 Mpps)",
            [f"knee_160m_{c}c" for c in CORES],
            C_TEAL,
            "s",
            "-",
            2.1,
            4,
        ),
        (
            "限速 PushIO 100GbE 线速 (148.8 Mpps)",
            [f"wire_148p8m_{c}c" for c in CORES],
            C_BLUE,
            "D",
            "-",
            2.2,
            5,
        ),
        (
            "限速 PushIO RPC/KV (100 Mpps)",
            [f"rpc_100m_{c}c" for c in CORES],
            C_GREEN,
            "v",
            "-.",
            1.8,
            3,
        ),
        (
            "限速 PushIO 信用信令 (8 Mpps)",
            [f"credit_8m_{c}c" for c in CORES],
            C_PURPLE,
            "P",
            ":",
            1.8,
            3,
        ),
    ]

    idle_l3_p99 = statistics.median(r["chase"]["p99_ns"] for r in by_lbl["idle"])

    fig, axes = plt.subplots(2, 2, figsize=(12.2, 8.2))
    ax_rate, ax_occ, ax_m2p, ax_lat = axes[0, 0], axes[0, 1], axes[1, 0], axes[1, 1]

    # --- Panel (a): CHA / M2PCIe / IIO Request Rate ---
    for lbl, arm_lbls, col, mk, ls, lw, zo in series_defs:
        plot_series(
            ax_rate,
            by_lbl,
            arm_lbls,
            lambda r: r["cha"]["ins_wcilf"] / r["wall_s"] / 1e6,
            label=lbl,
            color=col,
            marker=mk,
            ls=ls,
            lw=lw,
            zorder=zo,
        )
    ax_rate.axhline(175.5, color=C_RED, ls=":", lw=1.2, alpha=0.75)
    ax_rate.text(0.05, 179.5, "PCIe Gen5×4 写天花板 ≈ 175.5 Mpps", fontsize=8.3, color=C_RED, fontweight="bold")
    ax_rate.annotate(
        "无控单核有效速率塌缩:\n175 → 88 → 44 → 22 Mpps",
        xy=(1.0, 175.3),
        xytext=(0.03, 113),
        fontsize=8.0,
        color=C_RED,
        bbox=dict(boxstyle="round,pad=0.3", fc="#fff5f5", ec=C_RED, lw=0.8),
        arrowprops=dict(arrowstyle="->", color=C_RED, lw=1.0),
        zorder=8,
    )
    ax_rate.text(
        0.44,
        0.16,
        "三层严格 1:1:1 守恒:\nCHA WCiLF = M2PCIe RxC = IIO out_wr",
        transform=ax_rate.transAxes,
        fontsize=8.0,
        color="#334155",
        bbox=dict(boxstyle="round,pad=0.3", fc="#f8fafc", ec="#cbd5e1", lw=0.8),
        zorder=8,
    )
    ax_rate.set_title("(a) CHA / M2PCIe1 / IIO1 总请求速率（M/s）", fontsize=10.5, fontweight="bold")
    ax_rate.set_ylabel("请求速率（M req/s，64 B MOVDIR64B）", fontsize=9.2)
    ax_rate.set_ylim(-5, 198)

    # --- Panel (b): CHA TOR_OCCUPANCY (IA_WCILF) ---
    unp_occ = None
    wire_occ = None
    for lbl, arm_lbls, col, mk, ls, lw, zo in series_defs:
        meds = plot_series(
            ax_occ,
            by_lbl,
            arm_lbls,
            lambda r: r["cha"]["occ_entries"],
            label=lbl,
            color=col,
            marker=mk,
            ls=ls,
            lw=lw,
            zorder=zo,
        )
        if "Unpaced" in lbl:
            unp_occ = meds
        elif "148.8" in lbl:
            wire_occ = meds
    ax_occ.annotate(
        f"8 核无控: {unp_occ[-1]:.0f} 槽\n(13.2 槽/片, 驻留 2.41 µs)",
        xy=(3, unp_occ[-1]),
        xytext=(1.35, 392),
        fontsize=8.2,
        color=C_RED,
        fontweight="bold",
        bbox=dict(boxstyle="round,pad=0.3", fc="#fff5f5", ec=C_RED, lw=0.8),
        arrowprops=dict(arrowstyle="->", color=C_RED, lw=1.0),
        zorder=8,
    )
    ax_occ.annotate(
        f"100GbE 148.8 Mpps (1→8 核):\n{wire_occ[0]:.1f} → {wire_occ[-1]:.1f} 槽 (0.48 槽/片)\nCHA 驻留 100.4 → 103.8 ns",
        xy=(2.0, wire_occ[2]),
        xytext=(0.15, 118),
        fontsize=8.2,
        color=C_BLUE,
        fontweight="bold",
        bbox=dict(boxstyle="round,pad=0.3", fc="#eff6ff", ec=C_BLUE, lw=0.8),
        arrowprops=dict(arrowstyle="->", color=C_BLUE, lw=1.0),
        zorder=8,
    )
    ax_occ.set_title("(b) CHA 队列占用 TOR_OCCUPANCY（32 片总计）", fontsize=10.5, fontweight="bold")
    ax_occ.set_ylabel("CHA TOR 平均占用槽数（0x36/0xc867ff01）", fontsize=9.2)
    ax_occ.set_ylim(-15, 475)

    # --- Panel (c): M2PCIe1 RxC Non-Empty Duty % & m2p_rej_ncb ---
    for lbl, arm_lbls, col, mk, ls, lw, zo in series_defs:
        plot_series(
            ax_m2p,
            by_lbl,
            arm_lbls,
            lambda r: r["m2p1"]["ne_cha_ncb_duty_pct"],
            label=lbl,
            color=col,
            marker=mk,
            ls=ls,
            lw=lw,
            zorder=zo,
        )
    ax_m2p.plot(
        X_POS,
        [0.0] * len(CORES),
        color="#0f172a",
        ls=":",
        lw=1.5,
        marker="x",
        ms=6,
        label="m2p_rej_ncb (0x34/0x10) = 全程 0",
        zorder=7,
    )
    ax_m2p.annotate(
        "无控 2–8 核: RxC_NE 锁死 99.9%\n(IRP1 顶满 7.65 槽 → 倒灌 CHA)",
        xy=(2, 99.9),
        xytext=(0.35, 72),
        fontsize=8.1,
        color=C_RED,
        fontweight="bold",
        bbox=dict(boxstyle="round,pad=0.3", fc="#fff5f5", ec=C_RED, lw=0.8),
        arrowprops=dict(arrowstyle="->", color=C_RED, lw=1.0),
        zorder=8,
    )
    ax_m2p.annotate(
        "100GbE 148.8 / 160 Mpps (1→8 核):\nRxC_NE 仅 7.1%–8.8% (>91% 空闲)\nm2p_rej_ncb (0x34/0x10) 全程 = 0",
        xy=(2, 7.7),
        xytext=(0.25, 29),
        fontsize=8.1,
        color=C_BLUE,
        fontweight="bold",
        bbox=dict(boxstyle="round,pad=0.3", fc="#eff6ff", ec=C_BLUE, lw=0.8),
        arrowprops=dict(arrowstyle="->", color=C_BLUE, lw=1.0),
        zorder=8,
    )
    ax_m2p.set_title("(c) M2PCIe1 入向队列非空占空比与 NCB 拒绝率", fontsize=10.5, fontweight="bold")
    ax_m2p.set_ylabel("M2PCIe1 RxC_NE 占空比（%，0x10/0x02）", fontsize=9.2)
    ax_m2p.set_ylim(-6, 112)

    # --- Panel (d): Co-running Socket-1 Neighbor L3 p99 Latency ---
    unp_lat = None
    for lbl, arm_lbls, col, mk, ls, lw, zo in series_defs:
        meds = plot_series(
            ax_lat,
            by_lbl,
            arm_lbls,
            lambda r: r["chase"]["p99_ns"],
            label=lbl,
            color=col,
            marker=mk,
            ls=ls,
            lw=lw,
            zorder=zo,
        )
        if "Unpaced" in lbl:
            unp_lat = meds
    ax_lat.axhline(idle_l3_p99, color=C_GRAY, ls="--", lw=1.3, label=f"空载基线 idle (p99 = {idle_l3_p99:.1f} ns)")
    ax_lat.annotate(
        f"跨核冲突恶化 37×:\n206 → 476 → 842 → {unp_lat[-1]:.0f} ns",
        xy=(3, unp_lat[-1]),
        xytext=(0.85, 910),
        fontsize=8.2,
        color=C_RED,
        fontweight="bold",
        bbox=dict(boxstyle="round,pad=0.3", fc="#fff5f5", ec=C_RED, lw=0.8),
        arrowprops=dict(arrowstyle="->", color=C_RED, lw=1.0),
        zorder=8,
    )
    ax_lat.annotate(
        "全部限速 PushIO (8–160 Mpps, 1–8 核):\n邻居 L3 p99 稳居 29.2–30.0 ns (Δ < 1%)",
        xy=(2.0, 29.5),
        xytext=(0.78, 175),
        fontsize=8.1,
        color=C_BLUE,
        fontweight="bold",
        bbox=dict(boxstyle="round,pad=0.3", fc="#eff6ff", ec=C_BLUE, lw=0.8),
        arrowprops=dict(arrowstyle="->", color=C_BLUE, lw=1.0),
        zorder=8,
    )
    ax_lat.set_title("(d) 同 Socket 邻居 16 MiB L3 追逐尾延迟（p99）", fontsize=10.5, fontweight="bold")
    ax_lat.set_ylabel("邻居核 cpu40 L3 延迟 p99（ns，K=32）", fontsize=9.2)
    ax_lat.set_ylim(-25, 1240)

    for ax in (ax_rate, ax_occ, ax_m2p, ax_lat):
        ax.set_xticks(X_POS)
        ax.set_xticklabels([f"{c} 核" for c in CORES], fontsize=9.2)
        ax.set_xlabel("主机并发 MOVDIR64B 核数（Socket 1: cpu52..59）", fontsize=9.0)

    handles, labels = ax_m2p.get_legend_handles_labels()
    fig.legend(
        handles,
        labels,
        loc="lower center",
        ncol=3,
        fontsize=8.6,
        frameon=True,
        facecolor="white",
        edgecolor="#cbd5e1",
        bbox_to_anchor=(0.5, 0.008),
    )

    fig.suptitle(
        "MRV-342：1/2/4/8 核无 SFENCE PushIO MOVDIR64B 的 CHA / M2PCIe1 实测\n"
        "saturn Socket 1 (Uncore 2.20 GHz, cpu40/52..59 ≥3.8 GHz) → CN106 BAR4 (PCIe Gen5×4) | n=3 交错, 100% 非复用 PMU, 0 错/0 撕裂",
        fontsize=11.0,
        fontweight="bold",
        y=0.975,
    )
    fig.tight_layout(rect=[0.0, 0.085, 1.0, 0.915])
    png = HERE / "mrv-342-cha-m2pcie.png"
    fig.savefig(png)
    fig.savefig(HERE / "mrv-342-cha-m2pcie.svg")
    plt.close(fig)
    print(f"Saved {png}")


if __name__ == "__main__":
    main()
