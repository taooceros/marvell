#!/usr/bin/env python3
"""Plot MRV-259 v2 clean 2x2 figure strictly from logs/mrv259-2026-11-28-v2/runs.jsonl:
  (A) KvStore E2E saturation throughput (mercury <-> saturn, W=512, shared 32.5 MiB)
  (B) Unmodified Memcached 1.6.45 E2E saturation throughput (H=1 vs H=4, W=512)
  (C) Unloaded W=1 E2E RTT p50 (mercury <-> saturn)
  (D) CN106 NIC-core cycle breakdown (100% non-multiplexed PMU: active vs stall_backend)
"""
import json, pathlib, statistics, sys
import matplotlib.pyplot as plt
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import mrvplot  # noqa: E402

RUNS_PATH = pathlib.Path(__file__).resolve().parents[2] / "logs" / "mrv259-2026-11-28-v2" / "runs.jsonl"

def load_runs():
    return [json.loads(ln) for ln in open(RUNS_PATH) if ln.strip()]

def agg(rows, app, pol, wl, hc, w_cond, fn):
    vals = [
        fn(r) for r in rows
        if r["app"] == app and r["policy"] == pol and r["workload"] == wl
        and r["host_cores"] == hc and w_cond(r["window"])
    ]
    if not vals:
        return 0.0, 0.0, 0.0, 0
    med = statistics.median(vals)
    return med, med - min(vals), max(vals) - med, len(vals)

def main():
    rows = load_runs()
    fig, axes = plt.subplots(2, 2, figsize=(13.6, 9.2))
    ax_kv, ax_mc, ax_w1, ax_pmu = axes[0, 0], axes[0, 1], axes[1, 0], axes[1, 1]

    policies = [
        ("direct_wb", "DirectPush (Normal-WB)", "#1f77b4"),
        ("direct_nc_u1q", "DirectPush (MT_NORMAL_NC + u1_ldpq)", "#d62728"),
        ("sdp_fair", "SDP fair-full", "#7f7f7f"),
    ]

    # (A) KvStore saturation throughput
    kv_groups = [
        ("get64\nH=1", "get64", 1),
        ("get64\nH=4", "get64", 4),
        ("get256\nH=1", "get256", 1),
        ("get256\nH=4", "get256", 4),
        ("mix\nH=1", "mix", 1),
        ("mix\nH=4", "mix", 4),
    ]
    x = np.arange(len(kv_groups))
    w = 0.26
    for pi, (pol, lbl, col) in enumerate(policies):
        ys, lo, hi, ns = [], [], [], []
        for _, wl, hc in kv_groups:
            m, l, h, n = agg(rows, "kv", pol, wl, hc, lambda win: win > 1, lambda r: r["client"]["achieved_mrps"])
            ys.append(m); lo.append(l); hi.append(h); ns.append(n)
        bars = ax_kv.bar(x + (pi - 1) * w, ys, w, yerr=[lo, hi], capsize=2.5, label=lbl, color=col, alpha=0.92)
        for b, v, h_e, n in zip(bars, ys, hi, ns):
            if v > 0:
                txt = f"{v:.1f}\n(n={n})" if n < 3 else f"{v:.1f}"
                ax_kv.text(b.get_x() + b.get_width() / 2, v + h_e + 0.35, txt, ha="center", va="bottom", fontsize=7.8)
    ax_kv.set_xticks(x); ax_kv.set_xticklabels([g[0] for g in kv_groups], fontsize=9)
    ax_kv.set_ylabel("端到端饱和吞吐 (Mrps)")
    ax_kv.set_title("(a) KvStore 双机饱和吞吐（W=512，共享 32.5 MiB）")
    ax_kv.legend(fontsize=8, loc="upper right")
    ax_kv.set_ylim(0, max(24.0, ax_kv.get_ylim()[1] * 1.18))

    # (B) Memcached 1.6.45 saturation throughput
    mc_groups = [
        ("get8\nH=1", "get8", 1),
        ("get8\nH=4", "get8", 4),
        ("etc_mix\nH=1", "etc_mix", 1),
        ("etc_mix\nH=4", "etc_mix", 4),
    ]
    x2 = np.arange(len(mc_groups))
    for pi, (pol, lbl, col) in enumerate(policies):
        ys, lo, hi, ns = [], [], [], []
        for _, wl, hc in mc_groups:
            m, l, h, n = agg(rows, "mc", pol, wl, hc, lambda win: win > 1, lambda r: r["client"]["achieved_mrps"])
            ys.append(m); lo.append(l); hi.append(h); ns.append(n)
        bars = ax_mc.bar(x2 + (pi - 1) * w, ys, w, yerr=[lo, hi], capsize=2.5, label=lbl, color=col, alpha=0.92)
        for b, v, h_e, n in zip(bars, ys, hi, ns):
            if v > 0:
                txt = f"{v:.2f}\n(n={n})" if n < 3 else f"{v:.2f}"
                ax_mc.text(b.get_x() + b.get_width() / 2, v + h_e + 0.25, txt, ha="center", va="bottom", fontsize=8)
    ax_mc.set_xticks(x2); ax_mc.set_xticklabels([g[0] for g in mc_groups], fontsize=9)
    ax_mc.set_ylabel("端到端饱和吞吐 (Mrps)")
    ax_mc.set_title("(b) 零修改原版 Memcached 1.6.45 双机饱和吞吐（W=512）")
    ax_mc.legend(fontsize=8, loc="upper left")
    ax_mc.set_ylim(0, max(18.0, ax_mc.get_ylim()[1] * 1.18))

    # (C) Unloaded W=1 E2E RTT (p50)
    w1_groups = [
        ("KV get64", "kv", "get64"),
        ("KV get256", "kv", "get256"),
        ("KV put4096", "kv", "put4096"),
        ("MC get8", "mc", "get8"),
    ]
    x3 = np.arange(len(w1_groups))
    for pi, (pol, lbl, col) in enumerate(policies):
        ys, lo, hi = [], [], []
        for _, app, wl in w1_groups:
            m, l, h, _ = agg(rows, app, pol, wl, 1, lambda win: win == 1, lambda r: r["client"]["tot_p50_us"])
            ys.append(m); lo.append(l); hi.append(h)
        bars = ax_w1.bar(x3 + (pi - 1) * w, ys, w, yerr=[lo, hi], capsize=2.5, label=lbl, color=col, alpha=0.92)
        for b, v, h_e in zip(bars, ys, hi):
            if v > 0:
                ax_w1.text(b.get_x() + b.get_width() / 2, v + h_e + 0.2, f"{v:.2f}", ha="center", va="bottom", fontsize=8)
    ax_w1.set_xticks(x3); ax_w1.set_xticklabels([g[0] for g in w1_groups], fontsize=9)
    ax_w1.set_ylabel("端到端 W=1 p50 RTT (µs)")
    ax_w1.set_title("(c) 双机低载 W=1 端到端往返延迟（mercury 实测）")
    ax_w1.legend(fontsize=8, loc="upper left")
    ax_w1.set_ylim(0, max(16.0, ax_w1.get_ylim()[1] * 1.18))

    # (D) CN106 NIC-core cycle breakdown (active vs stall_backend) proving why NC is slower
    pmu_cases = [
        ("KV get64\nNormal-WB", "kv", "direct_wb", "get64", 1),
        ("KV get64\nMT_NORMAL_NC", "kv", "direct_nc_u1q", "get64", 1),
        ("MC get8 H=4\nNormal-WB", "mc", "direct_wb", "get8", 4),
        ("MC get8 H=4\nMT_NORMAL_NC", "mc", "direct_nc_u1q", "get8", 4),
    ]
    x4 = np.arange(len(pmu_cases))
    act_ns, stl_ns = [], []
    for _, app, pol, wl, hc in pmu_cases:
        tot_cyc, _, _, _ = agg(rows, app, pol, wl, hc, lambda win: win > 1, lambda r: r["card_core_per_rpc"].get("cycles", 0.0))
        stl_cyc, _, _, _ = agg(rows, app, pol, wl, hc, lambda win: win > 1, lambda r: r["card_core_per_rpc"].get("stall_backend", 0.0))
        stl_ns.append(stl_cyc / 2.0)  # 2.0 GHz CN106
        act_ns.append(max(0.0, (tot_cyc - stl_cyc) / 2.0))
    b_act = ax_pmu.bar(x4, act_ns, 0.52, label="网卡核活跃执行 (cycles - stall_backend)", color="#4b5563", alpha=0.88)
    b_stl = ax_pmu.bar(x4, stl_ns, 0.52, bottom=act_ns, label="后端访存停顿 (stall_backend)", color="#d62728", alpha=0.88)
    for xi, a, s in zip(x4, act_ns, stl_ns):
        ax_pmu.text(xi, a / 2, f"{a:.0f} ns", ha="center", va="center", color="white", fontsize=8.5, fontweight="bold")
        ax_pmu.text(xi, a + s / 2, f"{s:.0f} ns", ha="center", va="center", color="white", fontsize=8.5, fontweight="bold")
        ax_pmu.text(xi, a + s + 6, f"共 {a+s:.0f} ns/RPC", ha="center", va="bottom", fontsize=8.5, fontweight="bold", color="#111827")
    ax_pmu.set_xticks(x4); ax_pmu.set_xticklabels([c[0] for c in pmu_cases], fontsize=8.5)
    ax_pmu.set_ylabel("单卡核每请求耗时 (ns/RPC @ 2.0 GHz)")
    ax_pmu.set_title("(d) CN106 网卡核硬件 PMU 拆解（100% 非复用，W=512）")
    ax_pmu.legend(fontsize=8, loc="upper left")
    ax_pmu.set_ylim(0, max(370, max(a + s for a, s in zip(act_ns, stl_ns)) * 1.25))

    fig.tight_layout(pad=1.6)
    mrvplot.save(fig, "mrv-259-e2e-clean")

if __name__ == "__main__":
    main()
