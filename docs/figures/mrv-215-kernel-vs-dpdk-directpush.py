"""MRV-215: 3-tier comparison of 100% unmodified Linux kernel octeon_ep_vf UDP Socket
Memcached 1.6.45 (NAPI vs busy_poll=50) against MRV-206 DPDK SDP fair-full and
DirectPush (cqe-direct-safe) on the same dual-host 100GbE link (mercury <-> CN106 <-> saturn cpu40).

100% dynamically computed from:
  - logs/mrv215-2026-12-01/runs.jsonl
  - logs/mrv206-2026-11-26/runs.jsonl
"""
import json
import statistics
from collections import defaultdict
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

import mrvplot

ROOT = Path(__file__).resolve().parents[2]
MRV215_RUNS = ROOT / "logs/mrv215-2026-12-01/runs.jsonl"
MRV206_RUNS = ROOT / "logs/mrv206-2026-11-26/runs.jsonl"


def med(xs):
    return statistics.median(xs)


def load_verified(path: Path, is_kernel: bool):
    rows = [json.loads(ln) for ln in path.read_text().splitlines() if ln.strip()]
    for r in rows:
        assert r.get("verified") is True and not r.get("errors"), f"unverified: {r.get('run_id')}"
        c, h, k = r["client"], r["host"], r["card"]
        p = h["pmu"]
        assert c["lost"] == 0 and c["bad"] == 0 and c.get("proto_err", 0) == 0
        assert c.get("val_err", 0) == 0 and c["torn"] == 0 and c["send_err"] == 0
        assert h["mc_misses"] == 0 and h["mc_errors"] == 0
        assert h["page_faults"] == 0 and p["page_faults"] == 0 and p["min_running_pct"] >= 99.5
        assert k["bad_wire"] == 0 and k["bad_host"] == 0
        if is_kernel:
            assert k.get("sdp_reasm_err", 0) == 0
            assert (h.get("kernel") or {}).get("udp_rcvbuf_errors", 0) == 0
    return rows


def main():
    r215 = load_verified(MRV215_RUNS, is_kernel=True)
    r206 = load_verified(MRV206_RUNS, is_kernel=False)

    by215 = defaultdict(list)
    for r in r215:
        by215[(r["section"], r["policy"], r["workload"], r["key_dist"], r.get("window", 0), int(round(r.get("rate_krps", 0))))].append(r)

    by206 = defaultdict(list)
    for r in r206:
        by206[(r["section"], r["policy"], r["workload"], r["key_dist"], r.get("window", 0), int(round(r.get("rate_krps", 0))))].append(r)

    # Colors: clean greys for kernel, blue for DPDK SDP, accent orange/red for DirectPush
    C_NAPI = "#6c757d"
    C_BPOLL = "#adb5bd"
    C_DPDK = "#2b6cb0"
    C_DP = "#d9480f"

    fig, (ax1, ax2, ax3) = plt.subplots(
        1, 3, figsize=(16.8, 5.4), gridspec_kw={"width_ratios": [1.35, 1.05, 1.25]}
    )

    # ---------------- Panel A: Saturation Throughput (W=64, log scale) ----------------
    wls = [
        ("get8", "zipf", "get8\n(热点)"),
        ("get128", "zipf", "get128\n(热点)"),
        ("etc_mix", "zipf", "etc_mix\n(热点)"),
        ("get1024", "zipf", "get1024\n(热点)"),
        ("get3840", "zipf", "get3840\n(热点)"),
    ]
    x = np.arange(len(wls))
    w = 0.20
    vals_napi, vals_bp, vals_dpdk, vals_dp = [], [], [], []
    for wl, kd, _ in wls:
        vals_napi.append(med([r["client"]["achieved_mrps"] for r in by215[("sat", "kernel_napi", wl, kd, 64, 0)]]))
        vals_bp.append(med([r["client"]["achieved_mrps"] for r in by215[("sat", "kernel_busypoll", wl, kd, 64, 0)]]))
        vals_dpdk.append(med([r["client"]["achieved_mrps"] for r in by206[("sat", "sdp_fair", wl, kd, 64, 0)]]))
        vals_dp.append(med([r["client"]["achieved_mrps"] for r in by206[("sat", "direct_safe", wl, kd, 64, 0)]]))
    ax1.bar(x - 1.5 * w, vals_napi, w, label="Kernel SDP (NAPI)", color=C_NAPI, edgecolor="black", linewidth=0.5)
    ax1.bar(x - 0.5 * w, vals_bp, w, label="Kernel SDP (busy_poll=50)", color=C_BPOLL, edgecolor="black", linewidth=0.5)
    ax1.bar(x + 0.5 * w, vals_dpdk, w, label="DPDK SDP fair-full", color=C_DPDK, edgecolor="black", linewidth=0.5)
    ax1.bar(x + 1.5 * w, vals_dp, w, label="DirectPush (safe)", color=C_DP, edgecolor="black", linewidth=0.5)

    ax1.set_yscale("log")
    ax1.set_ylim(0.04, 18.0)
    ax1.set_xticks(x)
    ax1.set_xticklabels([t for _, _, t in wls], fontsize=9.5)
    ax1.set_ylabel("单核吞吐 (Mrps，对数坐标)", fontsize=10)
    ax1.set_title("(a) 饱和吞吐三档对比 (W=64, 1 核 cpu40, n=3)", fontsize=10.5, fontweight="bold")
    ax1.legend(loc="upper right", fontsize=8.2, frameon=True, framealpha=0.92)

    for i in range(len(wls)):
        ax1.text(x[i] - 1.5 * w, vals_napi[i] * 1.09, f"{vals_napi[i]:.3f}", ha="center", va="bottom", fontsize=7.4, color="#343a40", rotation=90)
        ax1.text(x[i] + 0.5 * w, vals_dpdk[i] * 0.72, f"{vals_dpdk[i]:.2f}", ha="center", va="top", fontsize=7.5, color="white", fontweight="bold", rotation=90)
        ratio = vals_dp[i] / vals_napi[i]
        ax1.text(x[i] + 1.5 * w, vals_dp[i] * 1.12, f"{vals_dp[i]:.2f}\n({ratio:.1f}×)", ha="center", va="bottom", fontsize=7.6, color="#a63200", fontweight="bold")

    # ---------------- Panel B: Host cycles/op decomposition (W=64) ----------------
    decomps = [("get8", "zipf", "get8 (W=64)"), ("etc_mix", "zipf", "etc_mix (W=64)")]
    x2 = np.arange(len(decomps))
    w2 = 0.25

    c_napi, c_dpdk, c_dp = [], [], []
    irq_napi, sirq_napi = [], []
    for wl, kd, _ in decomps:
        rs_n = by215[("sat", "kernel_napi", wl, kd, 64, 0)]
        c_napi.append(med([r["host"]["pmu"]["cycles_per_req"] for r in rs_n]))
        irq_napi.append(med([r["host"]["kernel"]["irqs_per_req"] for r in rs_n]))
        sirq_napi.append(med([r["host"]["kernel"]["net_rx_softirqs_per_req"] for r in rs_n]))
        c_dpdk.append(med([r["host"]["pmu"]["cycles_per_req"] for r in by206[("sat", "sdp_fair", wl, kd, 64, 0)]]))
        c_dp.append(med([r["host"]["pmu"]["cycles_per_req"] for r in by206[("sat", "direct_safe", wl, kd, 64, 0)]]))

    kern_only = [n - d for n, d in zip(c_napi, c_dpdk)]
    sdp_only = [d - p for d, p in zip(c_dpdk, c_dp)]

    ax2.bar(x2 - w2, c_dp, w2, color=C_DP, edgecolor="black", linewidth=0.5, label="DirectPush 总周期 (含 Memcached)")
    ax2.bar(x2 - w2, sdp_only, w2, bottom=c_dp, color=C_DPDK, edgecolor="black", linewidth=0.5, label="DPDK SDP 相对 DirectPush 增量")
    ax2.bar(x2 - w2, kern_only, w2, bottom=c_dpdk, color=C_NAPI, edgecolor="black", linewidth=0.5, label="内核栈/中断/系统调用增量")

    ax2.bar(x2 + 0.0 * w2, c_dpdk, w2, color=C_DPDK, edgecolor="black", linewidth=0.5)
    ax2.bar(x2 + 1.0 * w2, c_dp, w2, color=C_DP, edgecolor="black", linewidth=0.5)

    ax2.set_yscale("log")
    ax2.set_ylim(400, 260000)
    ax2.set_xticks(x2)
    ax2.set_xticklabels([t for _, _, t in decomps], fontsize=9.5)
    ax2.set_ylabel("主机单请求开销 (cycles/op，对数坐标)", fontsize=10)
    ax2.set_title("(b) 主机 CPU 开销分解 (Kernel vs DPDK vs DP)", fontsize=10.5, fontweight="bold")
    ax2.legend(loc="upper right", fontsize=7.8, frameon=True, framealpha=0.95)

    for i in range(len(decomps)):
        k_pct = 100.0 * kern_only[i] / c_napi[i]
        ax2.text(
            x2[i] - w2, c_napi[i] * 1.12,
            f"{c_napi[i]/1000:.1f}k\n(内核占 {k_pct:.1f}%)\n{irq_napi[i]:.2f} IRQ/op",
            ha="center", va="bottom", fontsize=7.5, color="#343a40", fontweight="bold"
        )
        ax2.text(x2[i], c_dpdk[i] * 1.12, f"{c_dpdk[i]:.0f}", ha="center", va="bottom", fontsize=8.0, color="#1a4a7a", fontweight="bold")
        ax2.text(x2[i] + w2, c_dp[i] * 1.12, f"{c_dp[i]:.0f}", ha="center", va="bottom", fontsize=8.0, color="#a63200", fontweight="bold")

    # ---------------- Panel C: Open-loop Poisson etc_mix (Zipf) p50 & p99 ----------------
    def collect_poisson(by_map, pol):
        pts = []
        for (sec, p, wl, kd, win, rk), rs in by_map.items():
            if sec == "poisson" and p == pol and wl == "etc_mix" and kd == "zipf" and len(rs) >= 1:
                mrps = med([r["client"]["achieved_mrps"] for r in rs])
                p50 = med([r["client"]["tot_p50_us"] for r in rs])
                p99 = med([r["client"]["tot_p99_us"] for r in rs])
                pts.append((mrps, p50, p99))
        pts.sort(key=lambda t: t[0])
        return pts

    curves = [
        ("Kernel NAPI", collect_poisson(by215, "kernel_napi"), C_NAPI, "o"),
        ("Kernel busy_poll=50", collect_poisson(by215, "kernel_busypoll"), "#495057", "s"),
        ("DPDK SDP fair-full", collect_poisson(by206, "sdp_fair"), C_DPDK, "^"),
        ("DirectPush (safe)", collect_poisson(by206, "direct_safe"), C_DP, "D"),
    ]

    for lbl, pts, col, mk in curves:
        if not pts:
            continue
        xs = [t[0] for t in pts]
        p50s = [t[1] for t in pts]
        p99s = [t[2] for t in pts]
        ls_p50 = "-" if "busy_poll" not in lbl else "-."
        ax3.plot(xs, p50s, marker=mk, markersize=4.5, linewidth=1.8, linestyle=ls_p50, color=col, label=f"{lbl} p50")
        ax3.plot(xs, p99s, marker=mk, markersize=3.8, linewidth=1.2, linestyle="--", alpha=0.72, color=col, label=f"{lbl} p99")

    ax3.set_xscale("log")
    ax3.set_yscale("log")
    ax3.set_xlim(0.008, 4.5)
    ax3.set_ylim(4.0, 400.0)
    ax3.set_xlabel("实测吞吐 (Mrps，对数坐标)", fontsize=10)
    ax3.set_ylabel("端到端延迟 (µs，对数坐标)", fontsize=10)
    ax3.set_title("(c) 开环泊松 etc_mix (Zipf) p50/p99 曲线", fontsize=10.5, fontweight="bold")
    ax3.legend(loc="lower left", fontsize=7.2, ncol=2, frameon=True, framealpha=0.92)

    fig.suptitle(
        "MRV-215：双机 100GbE 原版 Memcached 1.6.45 三档对照（Kernel SDP Socket → DPDK SDP fair-full → DirectPush）",
        fontsize=11.8, fontweight="bold", y=0.995,
    )
    out = mrvplot.save(fig, "mrv-215-kernel-vs-dpdk-directpush")
    print(f"Saved {out}")


if __name__ == "__main__":
    main()
