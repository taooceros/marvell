#!/usr/bin/env python3
"""MRV-265 data figure generator (MRV-34 compliant).

Reads ONLY verified raw JSONL logs under `logs/mrv265-2026-11-28/`:
  - phase_b_runs.jsonl (96/96 verified)
  - phase_c_runs.jsonl (69/69 verified)
  - phase_d_runs.jsonl (102/102 verified)

Uses `docs/figures/mrvplot.py` (Chinese labels, white background, saves both .png and .svg).
Run with:
    uv run --with matplotlib python docs/figures/mrv-265-results.py
"""

import json
import pathlib
import statistics
import sys
from collections import defaultdict

import matplotlib.pyplot as plt
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import mrvplot  # noqa: E402

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
LOG_DIR = REPO_ROOT / "logs" / "mrv265-2026-11-28"

# Colorblind-safe Okabe-Ito palette
C_BASE = "#6c757d"    # gray
C_NEON = "#0072B2"    # blue
C_ARGON = "#E69F00"   # orange
C_ARGON2 = "#D55E00"  # vermilion
C_CARBON = "#009E73"  # bluish green
C_CARB2 = "#56B4E9"   # sky blue
C_SSO = "#CC79A7"     # reddish purple
C_SSO_DARK = "#882255"
C_ETH_A = "#f4a261"
C_ETH_C = "#2ec4b6"


def load_verified_grouped(fname):
    rows = defaultdict(list)
    p = LOG_DIR / fname
    assert p.exists(), f"missing raw log: {p}"
    for lineno, line in enumerate(p.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        d = json.loads(line)
        assert d["verified"] is True, f"{fname}:{lineno} ({d['exp']}) verified=False"
        assert d["lost"] == 0 and d["bad"] == 0 and d["torn"] == 0 and d["ooo"] == 0, (
            f"{fname}:{lineno} host errors non-zero"
        )
        c = d["card"]
        assert c.get("corrupt", 1) == 0 and c.get("ooo", 1) == 0, (
            f"{fname}:{lineno} card errors non-zero"
        )
        assert d["host_min_pct"] >= 99.9 and c["pmu"]["min_running_pct"] >= 99.9, (
            f"{fname}:{lineno} PMU multiplexed"
        )
        rows[d["exp"]].append(d)
    return rows


def med_minmax(ds, fn):
    vals = [fn(d) for d in ds]
    m = statistics.median(vals)
    return m, m - min(vals), max(vals) - m


def exlmn_per_pkt(d):
    return d["card"]["pmu"]["tad_snp_msh_out_exlmn"] / max(d["card"]["taken_win"], 1)


def l2i_per_pkt(d):
    return d["card"]["pmu"]["l2d_inval"] / max(d["card"]["taken_win"], 1)


def make_phase_b(pb):
    fig, axs = plt.subplots(2, 2, figsize=(14.2, 9.6))
    fig.suptitle(
        "MRV-265 Phase B：单流严格保序吞吐（64 B – 4 KiB）与 64 B 微架构 PMU\n"
        "条件：H=1（cpu39 3.90 GHz / Uncore 2.20 GHz），CN106 2.00 GHz（sclk 1.0 GHz），"
        "W=2048/1024/512，n=3 中位数 + min–max，0 错/0 乱序",
        fontsize=11.5,
        fontweight="bold",
        y=0.995,
    )

    # Panel A: 64 B ordered throughput (Mpps)
    ax = axs[0, 0]
    items_64 = [
        ("pb_64b_s0_1c",           "S0 单核基线 (1c, B=1)",          C_BASE),
        ("pb_64b_s5_revhead_1c",   "S5 逆序头格 (1c, B=16)",         C_CARB2),
        ("pb_64b_s1_neon_4c",      "S1 Neon ROB (4c, B=32)",        C_NEON),
        ("pb_64b_s2_epoch16_4c",   "S2 Epoch-16 (4c, B=16)",        C_ARGON),
        ("pb_64b_s6_sso_b1_4c",    "S6 RVU_SSO (4c, B=1)",          C_SSO_DARK),
        ("pb_64b_s6_sso_b16_4c",   "S6 RVU_SSO (4c, B=16)",         C_SSO),
        ("pb_64b_s3_8in1_1c",      "S3 8合1 (1c, 未读载荷*)",        C_ARGON2),
        ("pb_64b_s3_8in1_1c_eth0", "S3 8合1 + eth0 (1c, SG2*)",     C_ETH_A),
        ("pb_64b_s4_ncwb_4c",      "S4 NC+WB (4c, B=32)",           C_CARBON),
        ("pb_64b_s4_ncwb_eth0",    "S4 NC+WB + eth0 (4c, 裸帧*)",    C_ETH_C),
    ]
    labels, meds, lo, hi, cols = [], [], [], [], []
    for k, lbl, c in items_64:
        m, l, h = med_minmax(pb[k], lambda d: d["done_mpps"])
        labels.append(lbl); meds.append(m); lo.append(l); hi.append(h); cols.append(c)
    y = np.arange(len(labels))
    bars = ax.barh(y, meds, xerr=[lo, hi], color=cols, alpha=0.92, capsize=2.5, height=0.68)
    ax.set_yticks(y); ax.set_yticklabels(labels, fontsize=8.8)
    ax.invert_yaxis()
    ax.set_xlabel("单向严格保序吞吐 (Mpps，64 B)")
    ax.set_title("(a) 64 B 单流吞吐（W=2048；*S3 无 eth0 未读载荷，eth0 未线上验序）", fontsize=9.6, fontweight="bold")
    ax.set_xlim(0, max(meds) * 1.19)
    for b, m, h in zip(bars, meds, hi):
        ax.text(m + h + 0.55, b.get_y() + b.get_height() / 2, f"{m:.2f}M", va="center", fontsize=8.2, fontweight="bold")

    # Panel B: 256 B ordered throughput (Gbps)
    ax = axs[0, 1]
    items_256 = [
        ("pb_256b_s0_1c",           "S0 单核基线 (1c, B=1)",      C_BASE),
        ("pb_256b_s5_revhead_1c",   "S5 逆序头格 (1c, B=16)",     C_CARB2),
        ("pb_256b_s3_8in1_1c_eth0", "S3 8合1 + eth0 (1c, B=8)",  C_ARGON2),
        ("pb_256b_s1_neon_4c",      "S1 Neon ROB (4c, B=32)",    C_NEON),
        ("pb_256b_s2_epoch16_4c",   "S2 Epoch-16 (4c, B=16)",    C_ARGON),
        ("pb_256b_s6_sso_b16_4c",   "S6 RVU_SSO (4c, B=16)",     C_SSO),
        ("pb_256b_s4_ncwb_eth0",    "S4 NC+WB + eth0 (4c, B=32)", C_ETH_C),
        ("pb_256b_s4_ncwb_4c",      "S4 NC+WB (4c, B=32)",       C_CARBON),
    ]
    labels, meds, lo, hi, cols = [], [], [], [], []
    for k, lbl, c in items_256:
        m, l, h = med_minmax(pb[k], lambda d: d["gbps"])
        labels.append(lbl); meds.append(m); lo.append(l); hi.append(h); cols.append(c)
    y = np.arange(len(labels))
    bars = ax.barh(y, meds, xerr=[lo, hi], color=cols, alpha=0.92, capsize=2.5, height=0.68)
    ax.set_yticks(y); ax.set_yticklabels(labels, fontsize=8.8)
    ax.invert_yaxis()
    ax.set_xlabel("单向严格保序带宽 (Gbps，256 B)")
    ax.set_title("(b) 256 B 单流带宽（W=1024；纯 NC 后 3 行用串行 u1，待同 MLP 消融）", fontsize=9.6, fontweight="bold")
    ax.set_xlim(0, max(meds) * 1.19)
    for b, m, h in zip(bars, meds, hi):
        ax.text(m + h + 1.1, b.get_y() + b.get_height() / 2, f"{m:.1f}G", va="center", fontsize=8.2, fontweight="bold")

    # Panel C: 1 KiB & 4 KiB DPI DMA (Gbps)
    ax = axs[1, 0]
    cats = [
        ("s0_1c_1dpi",  "S0 1c+1VF\n(异步 d=48)"),
        ("s0b_1c_4dpi", "S0b 1c+4VF\n(异步 d=48)"),
        ("s1_neon_4c",  "S1 Neon\n(4c 同步d=1)"),
        ("s2_epoch16",  "S2 Ep16\n(4c 同步d=1)"),
        ("s4_ncwb_4c",  "S4 NC+WB\n(4c 同步d=1)"),
        ("s6_sso_4c",   "S6 SSO\n(4c 同步d=1)"),
    ]
    x = np.arange(len(cats))
    w = 0.36
    m1k = [med_minmax(pb[f"pb_1k_{k}"], lambda d: d["gbps"])[0] for k, _ in cats]
    lo1k = [med_minmax(pb[f"pb_1k_{k}"], lambda d: d["gbps"])[1] for k, _ in cats]
    hi1k = [med_minmax(pb[f"pb_1k_{k}"], lambda d: d["gbps"])[2] for k, _ in cats]
    m4k = [med_minmax(pb[f"pb_4k_{k}"], lambda d: d["gbps"])[0] for k, _ in cats]
    lo4k = [med_minmax(pb[f"pb_4k_{k}"], lambda d: d["gbps"])[1] for k, _ in cats]
    hi4k = [med_minmax(pb[f"pb_4k_{k}"], lambda d: d["gbps"])[2] for k, _ in cats]
    b1 = ax.bar(x - w / 2, m1k, w, yerr=[lo1k, hi1k], capsize=2.2, label="1 KiB (DPI FromHost)", color=C_CARB2, alpha=0.92)
    b4 = ax.bar(x + w / 2, m4k, w, yerr=[lo4k, hi4k], capsize=2.2, label="4 KiB (DPI FromHost)", color=C_CARBON, alpha=0.92)
    ax.set_xticks(x); ax.set_xticklabels([lbl for _, lbl in cats], fontsize=8.0)
    ax.set_ylabel("单流保序带宽 (Gbps)")
    ax.set_title("(c) 1 KiB & 4 KiB（W=512）：1 核异步 d=48 持平 4-VF（4 核组为同步 d=1）", fontsize=9.6, fontweight="bold")
    ax.set_ylim(0, 108)
    ax.legend(loc="upper right", fontsize=8.5, frameon=False)
    for b, m, h in zip(b1, m1k, hi1k):
        ax.text(b.get_x() + b.get_width() / 2, m + h + 1.4, f"{m:.1f}", ha="center", fontsize=7.8, fontweight="bold")
    for b, m, h in zip(b4, m4k, hi4k):
        ax.text(b.get_x() + b.get_width() / 2, m + h + 1.4, f"{m:.1f}", ha="center", fontsize=7.8, fontweight="bold")

    # Panel D: Non-multiplexed PMU (EXLMN/pkt & L2D_INVAL/pkt at 64 B)
    ax = axs[1, 1]
    pmu_items = [
        ("pb_64b_s0_1c",           "S0\n1核"),
        ("pb_64b_s5_revhead_1c",   "S5\n逆序头"),
        ("pb_64b_s3_8in1_1c",      "S3\n8合1"),
        ("pb_64b_s6_sso_b16_4c",   "S6\nB=16"),
        ("pb_64b_s4_ncwb_4c",      "S4\nCIVAC开"),
        ("pb_64b_s4_ncwb_nocivac", "S4\nCIVAC关"),
        ("pb_64b_s1_neon_4c",      "S1\nNeon"),
        ("pb_64b_s2_epoch16_4c",   "S2\nEp16"),
        ("pb_64b_s6_sso_b1_4c",    "S6\nB=1"),
    ]
    xp = np.arange(len(pmu_items))
    exs = [med_minmax(pb[k], exlmn_per_pkt)[0] for k, _ in pmu_items]
    l2s = [med_minmax(pb[k], l2i_per_pkt)[0] for k, _ in pmu_items]
    ax.bar(xp - 0.19, exs, 0.38, label="TAD EXLMN / pkt", color=C_ARGON2, alpha=0.90)
    ax.bar(xp + 0.19, l2s, 0.38, label="Core L2D_INVAL / pkt", color=C_NEON, alpha=0.90)
    ax.set_xticks(xp); ax.set_xticklabels([lbl for _, lbl in pmu_items], fontsize=8.3)
    ax.set_ylabel("每提交包硬件事件数 (次/包)")
    ax.set_title("(d) 64 B 卡侧微架构 PMU（100% 非复用，含 DC CIVAC 单变量消融）", fontsize=10.2, fontweight="bold")
    ax.set_ylim(0, max(max(exs), max(l2s)) * 1.18)
    ax.legend(loc="upper left", fontsize=8.5, frameon=False)
    for xi, e, l2 in zip(xp, exs, l2s):
        ax.text(xi - 0.22, e + 0.04, f"{e:.2f}", ha="center", fontsize=7.0, color=C_ARGON2, fontweight="bold")
        if l2 >= 0.05:
            ax.text(xi + 0.22, l2 + 0.04, f"{l2:.2f}", ha="center", fontsize=7.0, color=C_NEON)

    png = mrvplot.save(fig, "mrv-265-phase-b-single-flow")
    return png, png.with_suffix(".svg")


def make_phase_c(pc):
    fig, axs = plt.subplots(1, 2, figsize=(14.2, 5.9))
    fig.suptitle(
        "MRV-265 Phase C：空载（W = 1）与闭环（W = 256 / 512）延迟观测\n"
        "条件：64 B 单流，H=1（cpu39 3.90 / 2.20 GHz），CN106 2.00 GHz，n=3 中位数；注意：W=256/512 受 H=1 主机截断",
        fontsize=10.8,
        fontweight="bold",
        y=0.99,
    )

    # Panel A: W=1 idle RTT p50 & p99
    ax = axs[0]
    w1_items = [
        ("pc_w1_s0_1c",      "S0 单核基线 (0 SFENCE)"),
        ("pc_w1_s4_ncwb",    "S4 NC+WB (静态W<16快路径)"),
        ("pc_w1_s2_epoch16", "S2 Epoch-16 (0 SFENCE)"),
        ("pc_w1_s5_revhead", "S5 逆序头格 (1c, 0 SFENCE)"),
        ("pc_w1_s3_8in1_1c", "S3 8合1 (1c, 未读载荷*)"),
        ("pc_w1_s1_neon",    "S1 Neon ROB (门铃+SFENCE)"),
        ("pc_w1_s6_sso_b1",  "S6 硬件 RVU_SSO"),
    ]
    y = np.arange(len(w1_items))
    p50s = [med_minmax(pc[k], lambda d: d["p50_ns"])[0] for k, _ in w1_items]
    p99s = [med_minmax(pc[k], lambda d: d["p99_ns"])[0] for k, _ in w1_items]
    ax.barh(y - 0.18, p50s, 0.35, label="p50 往返延迟 (ns)", color=C_CARBON, alpha=0.92)
    ax.barh(y + 0.18, p99s, 0.35, label="p99 往返延迟 (ns)", color=C_ARGON, alpha=0.92)
    ax.set_yticks(y); ax.set_yticklabels([lbl for _, lbl in w1_items], fontsize=8.8)
    ax.invert_yaxis()
    ax.set_xlabel("往返延迟 RTT (ns)")
    ax.set_title("(a) 空载 W = 1 往返延迟（有效 batch = 1）", fontsize=10.2, fontweight="bold")
    ax.set_xlim(0, max(p99s) * 1.32)
    ax.legend(loc="upper right", fontsize=8.5, frameon=True, framealpha=0.94)
    for yi, a, b in zip(y, p50s, p99s):
        ax.text(a + 14, yi - 0.18, f"{a:.1f}", va="center", fontsize=8.0, fontweight="bold")
        ax.text(b + 14, yi + 0.18, f"{b:.1f}", va="center", fontsize=7.8)

    # Panel B: W=256 & W=512 Throughput vs p99 Pareto Frontier
    ax = axs[1]
    styles = [
        ("s0_1c",      "S0 单核基线 (B=1)",      C_BASE,     "o"),
        ("s5_revhead", "S5 逆序头格 (1c, B=16)", C_CARB2,    "s"),
        ("s3_8in1_1c", "S3 8合1 (1c, B=7+t0)",   C_ARGON2,   "^"),
        ("s1_neon",    "S1 Neon ROB (4c, B=32)", C_NEON,     "D"),
        ("s2_epoch16", "S2 Epoch-16 (4c, B=16)", C_ARGON,    "P"),
        ("s4_ncwb",    "S4 NC+WB (4c, B=32)",    C_CARBON,   "*"),
        ("s6_sso_b16", "S6 SSO (4c, B=16)",      C_SSO,      "X"),
        ("s6_sso_b1",  "S6 SSO (4c, B=1)",       C_SSO_DARK, "v"),
    ]
    offsets = {
        "s0_1c":      (-8.8, 1.25),
        "s5_revhead": (-9.0, 0.72),
        "s3_8in1_1c": (1.0,  0.92),
        "s1_neon":    (-8.8, 1.32),
        "s2_epoch16": (0.7,  1.22),
        "s4_ncwb":    (-5.0, 0.58),
        "s6_sso_b16": (1.0,  0.72),
        "s6_sso_b1":  (1.0,  0.96),
    }
    for skey, lbl, col, mk in styles:
        k256 = f"pc_w256_{skey}"
        k512 = f"pc_w512_{skey}"
        pts_x, pts_y = [], []
        for k in (k256, k512):
            tp = med_minmax(pc[k], lambda d: d["done_mpps"])[0]
            p99 = med_minmax(pc[k], lambda d: d["p99_ns"] / 1e3)[0]
            pts_x.append(tp); pts_y.append(p99)
        ax.plot(pts_x, pts_y, color=col, linewidth=1.2, linestyle=":", alpha=0.8)
        sz0 = 155 if mk == "*" else 90
        sz1 = 170 if mk == "*" else 110
        ax.scatter(pts_x[0], pts_y[0], color=col, marker=mk, s=sz0, label=lbl, zorder=4, edgecolors="black", linewidths=0.5)
        ax.scatter(pts_x[1], pts_y[1], color=col, marker=mk, s=sz1, facecolors="none", edgecolors=col, linewidths=1.5, zorder=3)
        dx, ymul = offsets[skey]
        short_name = lbl.split()[0]
        ax.annotate(
            f"{short_name} ({pts_x[0]:.1f}M, {pts_y[0]:.1f}µs)",
            (pts_x[0], pts_y[0]),
            xytext=(pts_x[0] + dx, pts_y[0] * ymul),
            fontsize=7.8,
            color=col,
            fontweight="bold",
        )
    ax.set_yscale("log")
    ax.set_xlabel("闭环严格保序吞吐 (Mpps，64 B)")
    ax.set_ylabel("p99 尾延迟 (µs，对数坐标，越低越好)")
    ax.set_title("(b) 闭环 W=256(实)/512(空)：H=1 欠载截断（仅 S1/S2/S6 B=1 满窗）", fontsize=9.6, fontweight="bold")
    ax.set_xlim(0, 34.5)
    ax.set_ylim(1.5, 420)
    ax.legend(loc="upper right", fontsize=7.5, ncol=2, frameon=True, framealpha=0.94)
    ax.text(
        0.55, 2.0,
        "Little's Law 实测在途 W_act (W=256/512):\n"
        "S3≈26/24 · S0≈43/43 · S5≈50/50 · S4≈126/122",
        fontsize=7.3,
        color="#374151",
        bbox=dict(boxstyle="round,pad=0.35", facecolor="#f9fafb", edgecolor="#d1d5db", alpha=0.92),
    )

    png = mrvplot.save(fig, "mrv-265-phase-c-latency")
    return png, png.with_suffix(".svg")


def make_phase_d1(pd):
    fig, axs = plt.subplots(1, 2, figsize=(14.2, 5.9))
    fig.suptitle(
        "MRV-265 Phase D1：多流扩展（F = 1..1024）与 90% 热点倾斜（*非等价口径，仅作基线诊断）\n"
        "条件：64 B 单向，H=1，K=4，W=2048；*S6 独享同流 16 连发，Static4 限 B=1，S2/S4 含单全局票据与共享 flow_expected",
        fontsize=10.4,
        fontweight="bold",
        y=0.99,
    )

    regimes = [
        ("f1_uniform",    "F=1\n均匀"),
        ("f16_uniform",   "F=16\n均匀"),
        ("f256_uniform",  "F=256\n均匀"),
        ("f1024_uniform", "F=1024\n均匀"),
        ("f256_hot90",    "F=256\n90%热点"),
        ("f1024_hot90",   "F=1024\n90%热点"),
    ]
    schemes = [
        ("static4", "静态 4 环 (B=1 单格*)",     C_BASE),
        ("epoch16", "S2 Epoch-16 (单票据*)",    C_ARGON),
        ("ncwb",    "S4 NC+WB (单票据*)",       C_CARBON),
        ("sso_b16", "S6 RVU_SSO (同流16连发*)", C_SSO),
    ]
    x = np.arange(len(regimes))
    w = 0.20

    # Left: Throughput (Mpps)
    ax = axs[0]
    for i, (sk, lbl, col) in enumerate(schemes):
        vals, lo, hi = [], [], []
        for rk, _ in regimes:
            k = f"pd1_{rk}_{sk}"
            m, l, h = med_minmax(pd[k], lambda d: d["done_mpps"])
            vals.append(m); lo.append(l); hi.append(h)
        off = (i - 1.5) * w
        bars = ax.bar(x + off, vals, w, yerr=[lo, hi], label=lbl, color=col, alpha=0.92, capsize=2)
        for b, m, h in zip(bars, vals, hi):
            ax.text(b.get_x() + b.get_width() / 2, m + h + 0.8, f"{m:.1f}", ha="center", va="bottom", fontsize=6.7, rotation=90)
    ax.axvline(3.5, color="#666666", linestyle="--", linewidth=1.1)
    ax.text(1.5, 60.5, "均匀多流", ha="center", fontsize=8.8, color="#444444", fontweight="bold")
    ax.text(4.5, 43.2, "90% 热点倾斜", ha="center", fontsize=8.8, color="#444444", fontweight="bold")
    ax.set_xticks(x); ax.set_xticklabels([lbl for _, lbl in regimes], fontsize=8.6)
    ax.set_ylabel("聚合吞吐 (Mpps，64 B)")
    ax.set_ylim(0, 64.5)
    ax.set_title("(a) 多流聚合吞吐：均匀多流 vs 90% 热点倾斜", fontsize=10.2, fontweight="bold")
    ax.legend(loc="upper right", fontsize=8.2, frameon=True, framealpha=0.94)

    # Right: L2D_INVAL / pkt
    ax = axs[1]
    for i, (sk, lbl, col) in enumerate(schemes):
        vals = [med_minmax(pd[f"pd1_{rk}_{sk}"], l2i_per_pkt)[0] for rk, _ in regimes]
        off = (i - 1.5) * w
        bars = ax.bar(x + off, vals, w, label=lbl, color=col, alpha=0.92)
        for b, m in zip(bars, vals):
            if m >= 0.05:
                ax.text(b.get_x() + b.get_width() / 2, m + 0.04, f"{m:.2f}", ha="center", va="bottom", fontsize=6.6, rotation=90)
    ax.axvline(3.5, color="#666666", linestyle="--", linewidth=1.1)
    ax.text(2.35, 2.86, "均匀多流", ha="center", fontsize=8.8, color="#444444", fontweight="bold")
    ax.text(4.5, 2.86, "90% 热点倾斜", ha="center", fontsize=8.8, color="#444444", fontweight="bold")
    ax.set_xticks(x); ax.set_xticklabels([lbl for _, lbl in regimes], fontsize=8.6)
    ax.set_ylabel("卡侧 Core L2D_INVAL / pkt（次/包）")
    ax.set_ylim(0, 3.05)
    ax.set_title("(b) 跨核缓存行作废代价（L2D_INVAL / pkt，100% 非复用）", fontsize=10.2, fontweight="bold")
    ax.legend(loc="upper left", fontsize=8.2, frameon=True, framealpha=0.94)

    png = mrvplot.save(fig, "mrv-265-phase-d1-multiflow")
    return png, png.with_suffix(".svg")


def make_phase_d2(pd):
    fig, axs = plt.subplots(1, 2, figsize=(14.2, 5.9))
    fig.suptitle(
        "MRV-265 Phase D2：互斥流大小包混跑防 HoL 观测（*非等核数、0 次同流大小混发）\n"
        "条件：闭环 W=256，fid 0..3 纯 4 KiB 与 fid 4..F 纯 64 B 互斥；*M3 为 8 核（6快+2慢），M4 为 B=1 同步 d=1，M2 短包占比 83%",
        fontsize=10.3,
        fontweight="bold",
        y=0.99,
    )

    schemes = [
        ("m0_fifo",   "M0 混环 FIFO\n(4核 同步d=1)",      C_BASE),
        ("m1_wflow",  "M1 主机限额\n(4核 同步d=1)",       C_NEON),
        ("m2_indma",  "M2 核内旁路\n(4核 异步;短包83%)",  C_ARGON),
        ("m3_6plus2", "M3 源端 6+2\n(8核*; 互斥流)",      C_CARBON),
        ("m4_sso",    "M4 硬件 SSO\n(4核 同步d=1*)",      C_SSO),
    ]
    x = np.arange(len(schemes))

    # Left: Short 64 B RPC p50 & p99 latency for F=64 and F=1024
    ax = axs[0]
    w = 0.20
    p50_64 = [med_minmax(pd[f"pd2_f64_{k}"], lambda d: d["short_p50_ns"] / 1e3)[0] for k, _, _ in schemes]
    p99_64 = [med_minmax(pd[f"pd2_f64_{k}"], lambda d: d["short_p99_ns"] / 1e3)[0] for k, _, _ in schemes]
    p50_1k = [med_minmax(pd[f"pd2_f1024_{k}"], lambda d: d["short_p50_ns"] / 1e3)[0] for k, _, _ in schemes]
    p99_1k = [med_minmax(pd[f"pd2_f1024_{k}"], lambda d: d["short_p99_ns"] / 1e3)[0] for k, _, _ in schemes]
    ax.bar(x - 1.5 * w, p50_64, w, label="F=64 p50", color="#56B4E9", alpha=0.92)
    b2 = ax.bar(x - 0.5 * w, p99_64, w, label="F=64 p99", color="#0072B2", alpha=0.92)
    ax.bar(x + 0.5 * w, p50_1k, w, label="F=1024 p50", color="#E69F00", alpha=0.92)
    b4 = ax.bar(x + 1.5 * w, p99_1k, w, label="F=1024 p99", color="#D55E00", alpha=0.92)
    ax.set_yscale("log")
    ax.set_xticks(x); ax.set_xticklabels([lbl for _, lbl, _ in schemes], fontsize=8.4)
    ax.set_ylabel("健康 64 B 短 RPC 延迟 (µs，对数坐标)")
    ax.set_title("(a) 4× 4 KiB 大象流冲击下健康短流尾延迟", fontsize=10.2, fontweight="bold")
    ax.set_ylim(0.8, max(max(p99_64), max(p99_1k)) * 2.8)
    ax.legend(loc="upper right", fontsize=8.0, ncol=2, frameon=True, framealpha=0.94)
    for b, m in zip(b2, p99_64):
        ax.text(b.get_x() + b.get_width() / 2, m * 1.13, f"{m:.1f}", ha="center", fontsize=7.6, fontweight="bold", color="#0072B2")
    for b, m in zip(b4, p99_1k):
        ax.text(b.get_x() + b.get_width() / 2, m * 1.13, f"{m:.1f}", ha="center", fontsize=7.6, fontweight="bold", color="#D55E00")

    # Right: Short RPC throughput (Mpps) AND Elephant Bandwidth (Gbps) at F=64
    ax = axs[1]
    ax2 = ax.twinx()
    ax2.spines["top"].set_visible(False)
    ax2.grid(False)
    short_m = [med_minmax(pd[f"pd2_f64_{k}"], lambda d: d["short_mpps"])[0] for k, _, _ in schemes]
    eleph_g = [med_minmax(pd[f"pd2_f64_{k}"], lambda d: d["eleph_gbps"])[0] for k, _, _ in schemes]
    bs = ax.bar(x - 0.19, short_m, 0.36, label="健康 64 B 短包吞吐 (Mpps，左轴)", color=C_NEON, alpha=0.90)
    be = ax2.bar(x + 0.19, eleph_g, 0.36, label="4 KiB 大象流 DPI 带宽 (Gbps，右轴)", color=C_CARBON, alpha=0.90)
    ax.set_xticks(x); ax.set_xticklabels([lbl for _, lbl, _ in schemes], fontsize=8.4)
    ax.set_ylabel("健康 64 B 短包吞吐 (Mpps)", color=C_NEON)
    ax2.set_ylabel("4 KiB DPI 大象流带宽 (Gbps)", color=C_CARBON)
    ax.set_ylim(0, max(short_m) * 1.32)
    ax2.set_ylim(0, 108)
    ax.set_title("(b) F = 64 互斥流短包吞吐与大象流带宽（非等核数对照）", fontsize=9.8, fontweight="bold")
    for b, m in zip(bs, short_m):
        ax.text(b.get_x() + b.get_width() / 2, m + 0.25, f"{m:.2f}M", ha="center", fontsize=7.8, fontweight="bold", color=C_NEON)
    for b, m in zip(be, eleph_g):
        ax2.text(b.get_x() + b.get_width() / 2, m + 1.8, f"{m:.1f}G", ha="center", fontsize=7.8, fontweight="bold", color=C_CARBON)
    lines1, labels1 = ax.get_legend_handles_labels()
    lines2, labels2 = ax2.get_legend_handles_labels()
    ax.legend(lines1 + lines2, labels1 + labels2, loc="upper left", fontsize=8.1, frameon=True, framealpha=0.94)

    png = mrvplot.save(fig, "mrv-265-phase-d2-hol")
    return png, png.with_suffix(".svg")


def write_summary(pb, pc, pd):
    summary = {"phase_b": {}, "phase_c": {}, "phase_d": {}}
    for name, grp in [("phase_b", pb), ("phase_c", pc), ("phase_d", pd)]:
        for exp, ds in grp.items():
            rec = {
                "n": len(ds),
                "ok": sum(1 for d in ds if d["verified"]),
                "window": ds[0]["window"],
                "batch": ds[0]["batch"],
                "card_cores": ds[0]["card_cores"],
                "msg_bytes": ds[0]["msg_bytes"],
                "mpps_med": round(statistics.median(d["done_mpps"] for d in ds), 4),
                "mpps_min": round(min(d["done_mpps"] for d in ds), 4),
                "mpps_max": round(max(d["done_mpps"] for d in ds), 4),
                "gbps_med": round(statistics.median(d["gbps"] for d in ds), 4),
                "p50_ns_med": round(statistics.median(d["p50_ns"] for d in ds), 1),
                "p99_ns_med": round(statistics.median(d["p99_ns"] for d in ds), 1),
                "exlmn_med": round(statistics.median(exlmn_per_pkt(d) for d in ds), 4),
                "l2i_med": round(statistics.median(l2i_per_pkt(d) for d in ds), 4),
                "cha_med": round(statistics.median(d["host_pmu"]["cha_inflight"] for d in ds), 3),
                "mesh_ghz_med": round(statistics.median(d["host_pmu"]["mesh_ghz"] for d in ds), 4),
                "card_ghz_med": round(statistics.median(d["card"]["pmu"]["avg_ghz"] for d in ds), 3),
                "host_min_pct": round(min(d["host_min_pct"] for d in ds), 2),
                "eth_pkts_med": int(statistics.median(d["card"].get("eth_win", 0) for d in ds)),
                "dma_pkts_med": int(statistics.median(d["card"].get("dma_pkts", 0) for d in ds)),
            }
            if ds[0]["work_mode"] == "Hol":
                rec.update({
                    "short_mpps_med": round(statistics.median(d["short_mpps"] for d in ds), 4),
                    "short_p50_us_med": round(statistics.median(d["short_p50_ns"] / 1e3 for d in ds), 2),
                    "short_p99_us_med": round(statistics.median(d["short_p99_ns"] / 1e3 for d in ds), 2),
                    "eleph_gbps_med": round(statistics.median(d["eleph_gbps"] for d in ds), 2),
                    "eleph_p99_us_med": round(statistics.median(d["eleph_p99_ns"] / 1e3 for d in ds), 2),
                    "bypass_med": int(statistics.median(d["card"]["bypass_win"] for d in ds)),
                })
            summary[name][exp] = rec
    out = LOG_DIR / "mrv265_summary.json"
    out.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return out


def main():
    pb = load_verified_grouped("phase_b_runs.jsonl")
    pc = load_verified_grouped("phase_c_runs.jsonl")
    pd = load_verified_grouped("phase_d_runs.jsonl")

    summary_path = write_summary(pb, pc, pd)
    print(f"Updated {summary_path} (267/267 verified)")

    for fn in (make_phase_b, make_phase_c, make_phase_d1, make_phase_d2):
        arg = pb if fn is make_phase_b else (pc if fn is make_phase_c else pd)
        png, svg = fn(arg)
        print(f"Saved {png} and {svg}")


if __name__ == "__main__":
    main()
