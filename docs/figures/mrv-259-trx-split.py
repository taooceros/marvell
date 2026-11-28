#!/usr/bin/env python3
"""Plot MRV-259 TX/RX split-core 2x2 data figure strictly from
logs/mrv259-split-2026-11-28/runs.jsonl (every bar is verified n=3 median + min/max error bar):
  (a) KvStore get64 (H=4, W=512): 4mixed vs 8mixed vs 4RX+4TX vs 4RX+8TX vs 8RX+8TX
  (b) KvStore get256 (H=4, W=512, 4x BAR4 lines/reply): same 5 topologies
  (c) Causal pacing intervention on KvStore get64 split_4_8 (WB backoff 0/200/1000/3000 ns vs NC bk=0)
  (d) Unmodified Memcached 1.6.45 get8 (H=4 topologies + H=8 split_8_8 host batch_mmio ON vs OFF)
"""
import json, pathlib, statistics, sys
import matplotlib.pyplot as plt
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import mrvplot  # noqa: E402

RUNS_PATH = pathlib.Path(__file__).resolve().parents[2] / "logs" / "mrv259-split-2026-11-28" / "runs.jsonl"

def load_runs():
    rows = [json.loads(ln) for ln in open(RUNS_PATH) if ln.strip()]
    for r in rows:
        c, h, k = r["client"], r["host"], r["card"]
        for fld in ("bad", "corrupt", "timeouts", "lost", "torn", "send_err", "proto_err", "val_err"):
            assert c.get(fld, 0) == 0, f"dirty client.{fld}"
        for fld in ("bad", "torn", "tx_drops", "mc_errors"):
            assert h.get(fld, 0) == 0, f"dirty host.{fld}"
        for fld in ("bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops"):
            assert k.get(fld, 0) == 0, f"dirty card.{fld}"
    return rows

def agg(rows, fn, **filt):
    vals = []
    for r in rows:
        ok = True
        for k, v in filt.items():
            if r.get(k) != v:
                ok = False
                break
        if ok:
            vals.append(fn(r))
    if not vals:
        return 0.0, 0.0, 0.0, 0
    med = statistics.median(vals)
    return med, med - min(vals), max(vals) - med, len(vals)

def main():
    rows = load_runs()
    fig, axes = plt.subplots(2, 2, figsize=(14.4, 9.6))
    ax_64, ax_256, ax_bk, ax_mc = axes[0, 0], axes[0, 1], axes[1, 0], axes[1, 1]

    c_wb = "#1f77b4"
    c_nc = "#d62728"

    topos = [
        ("4mixed",    "4 混合\n(4核)"),
        ("8mixed",    "8 混合\n(8核)"),
        ("split_4_4", "4 RX + 4 TX\n(8核拆核)"),
        ("split_4_8", "4 RX + 8 TX\n(12核拆核)"),
        ("split_8_8", "8 RX + 8 TX\n(16核拆核)"),
    ]
    x = np.arange(len(topos))
    w = 0.35

    # (a) KvStore get64 H=4 W=512
    for pi, (pol, lbl, col) in enumerate([
        ("direct_wb", "DirectPush (Normal-WB)", c_wb),
        ("direct_nc_u1q", "DirectPush (MT_NORMAL_NC + u1_ldpq)", c_nc),
    ]):
        ys, lo, hi, ns = [], [], [], []
        for t, _ in topos:
            m, l, h, n = agg(rows, lambda r: r["client"]["achieved_mrps"],
                             app="kv", topo=t, policy=pol, workload="get64",
                             host_cores=4, window=512, bar4_backoff_ns=0)
            ys.append(m); lo.append(l); hi.append(h); ns.append(n)
        bars = ax_64.bar(x + (pi - 0.5) * w, ys, w, yerr=[lo, hi], capsize=2.8, label=lbl, color=col, alpha=0.92)
        for b, v, he, n in zip(bars, ys, hi, ns):
            if v > 0:
                tag = f"{v:.1f}" if n >= 3 else f"{v:.1f}\n(n={n})"
                ax_64.text(b.get_x() + b.get_width() / 2, v + he + 0.9, tag, ha="center", va="bottom", fontsize=8.5, fontweight="bold")
    ax_64.axhline(13.4, color="#6b7280", linestyle="--", linewidth=1.2, label="CN106 L1D/L2 嗅探墙 (~13.4 M/s)")
    ax_64.set_xticks(x); ax_64.set_xticklabels([t[1] for t in topos], fontsize=8.8)
    ax_64.set_ylabel("端到端饱和吞吐 (Mrps)")
    ax_64.set_title("(a) KvStore get64（H=4, W=512, 1 行/包, 逐包 MMIO bm=0）")
    ax_64.legend(fontsize=8, loc="upper left")
    ax_64.set_ylim(0, 42.5)

    # (b) KvStore get256 H=4 W=512
    for pi, (pol, lbl, col) in enumerate([
        ("direct_wb", "DirectPush (Normal-WB)", c_wb),
        ("direct_nc_u1q", "DirectPush (MT_NORMAL_NC + u1_ldpq)", c_nc),
    ]):
        ys, lo, hi, ns = [], [], [], []
        for t, _ in topos:
            m, l, h, n = agg(rows, lambda r: r["client"]["achieved_mrps"],
                             app="kv", topo=t, policy=pol, workload="get256",
                             host_cores=4, window=512, bar4_backoff_ns=0)
            ys.append(m); lo.append(l); hi.append(h); ns.append(n)
        bars = ax_256.bar(x + (pi - 0.5) * w, ys, w, yerr=[lo, hi], capsize=2.8, label=lbl, color=col, alpha=0.92)
        for b, v, he, n in zip(bars, ys, hi, ns):
            if v > 0:
                tag = f"{v:.1f}" if n >= 3 else f"{v:.1f}\n(n={n})"
                ax_256.text(b.get_x() + b.get_width() / 2, v + he + 0.5, tag, ha="center", va="bottom", fontsize=8.5, fontweight="bold")
    ax_256.set_xticks(x); ax_256.set_xticklabels([t[1] for t in topos], fontsize=8.8)
    ax_256.set_ylabel("端到端饱和吞吐 (Mrps)")
    ax_256.set_title("(b) KvStore get256（H=4, W=512, 4 行/包, 逐包 MMIO bm=0）")
    ax_256.legend(fontsize=8, loc="upper left")
    ax_256.set_ylim(0, 32.0)

    # (c) Causal pacing proof on split_4_8 get64 H=4 W=512 (throughput + card host_rtt dual axis)
    bk_pts = [
        ("WB\nbk=0",     "direct_wb",     0,    c_wb),
        ("WB\nbk=200ns", "direct_wb",     200,  c_wb),
        ("WB\nbk=1µs",   "direct_wb",     1000, c_wb),
        ("WB\nbk=3µs",   "direct_wb",     3000, "#2563eb"),
        ("NC\nbk=0",     "direct_nc_u1q", 0,    c_nc),
    ]
    x3 = np.arange(len(bk_pts))
    mrps_v, mrps_lo, mrps_hi, hrtt_v, b4e_v = [], [], [], [], []
    for _, pol, bk, _ in bk_pts:
        m, l, h, _ = agg(rows, lambda r: r["client"]["achieved_mrps"],
                         app="kv", topo="split_4_8", policy=pol, workload="get64",
                         host_cores=4, window=512, bar4_backoff_ns=bk)
        hr, _, _, _ = agg(rows, lambda r: r["card"]["host_rtt_p50_us"],
                          app="kv", topo="split_4_8", policy=pol, workload="get64",
                          host_cores=4, window=512, bar4_backoff_ns=bk)
        be, _, _, _ = agg(rows, lambda r: r["card"].get("bar4_empty_polls", 0) / max(r["card"]["rpcs_out"], 1),
                          app="kv", topo="split_4_8", policy=pol, workload="get64",
                          host_cores=4, window=512, bar4_backoff_ns=bk)
        mrps_v.append(m); mrps_lo.append(l); mrps_hi.append(h); hrtt_v.append(hr); b4e_v.append(be)

    bars3 = ax_bk.bar(x3, mrps_v, 0.52, yerr=[mrps_lo, mrps_hi], capsize=3,
                      color=[p[3] for p in bk_pts], alpha=0.9)
    for b, v, he, be in zip(bars3, mrps_v, mrps_hi, b4e_v):
        be_s = f"{be:.2f}" if be < 0.1 else f"{be:.1f}"
        ax_bk.text(b.get_x() + b.get_width() / 2, v + he + 0.6,
                   f"{v:.1f}\n(空={be_s})", ha="center", va="bottom", fontsize=8, fontweight="bold")
    ax_bk.set_xticks(x3); ax_bk.set_xticklabels([p[0] for p in bk_pts], fontsize=8.8)
    ax_bk.set_ylabel("端到端吞吐 (Mrps)")
    ax_bk.set_ylim(0, 36.0)
    ax_bk.set_title("(c) 因果验证：4+8 get64 (bm=0) 下 WB 退避 vs 零退避 NC")

    ax_bk2 = ax_bk.twinx()
    ax_bk2.spines["top"].set_visible(False)
    ax_bk2.grid(False)
    ax_bk2.plot(x3, hrtt_v, color="#111827", marker="o", linewidth=2.0, markersize=6, label="卡侧 host_rtt p50 (µs)")
    for xi, hr in zip(x3, hrtt_v):
        ax_bk2.text(xi, hr + 1.8, f"{hr:.1f}µs", ha="center", va="bottom", fontsize=8, fontweight="bold",
                    color="#111827", bbox=dict(facecolor="white", edgecolor="none", alpha=0.88, pad=1.2))
    ax_bk2.set_ylabel("卡侧 host_rtt p50 (µs)", color="#111827")
    ax_bk2.set_ylim(0, 44.0)
    ax_bk2.legend(fontsize=8, loc="upper right")

    # (d) Memcached 1.6.45 get8 (H=4 topologies + H=8 split_8_8 batch_mmio ON vs OFF)
    mc_groups = [
        ("4 混合\nH=4 合批开",       "4mixed",    4, True),
        ("4+4 拆核\nH=4 合批开",     "split_4_4", 4, True),
        ("4+8 拆核\nH=4 合批开",     "split_4_8", 4, True),
        ("8+8 拆核\nH=8 合批开",     "split_8_8", 8, True),
        ("8+8 拆核\nH=8 合批关",     "split_8_8", 8, False),
    ]
    x4 = np.arange(len(mc_groups))
    for pi, (pol, lbl, col) in enumerate([
        ("direct_wb", "DirectPush (Normal-WB)", c_wb),
        ("direct_nc_u1q", "DirectPush (MT_NORMAL_NC + u1_ldpq)", c_nc),
    ]):
        ys, lo, hi, ns = [], [], [], []
        for _, t, hc, bm in mc_groups:
            m, l, h, n = agg(rows, lambda r: r["client"]["achieved_mrps"],
                             app="mc", topo=t, policy=pol, workload="get8",
                             host_cores=hc, window=512, bar4_backoff_ns=0, batch_mmio=bm)
            ys.append(m); lo.append(l); hi.append(h); ns.append(n)
        bars = ax_mc.bar(x4 + (pi - 0.5) * w, ys, w, yerr=[lo, hi], capsize=2.8, label=lbl, color=col, alpha=0.92)
        for b, v, he, n in zip(bars, ys, hi, ns):
            if v > 0:
                tag = f"{v:.1f}" if n >= 3 else f"{v:.1f}\n(n={n})"
                ax_mc.text(b.get_x() + b.get_width() / 2, v + he + 0.4, tag, ha="center", va="bottom", fontsize=8.5, fontweight="bold")
    ax_mc.set_xticks(x4); ax_mc.set_xticklabels([g[0] for g in mc_groups], fontsize=8.6)
    ax_mc.set_ylabel("端到端饱和吞吐 (Mrps)")
    ax_mc.set_title("(d) 原版 Memcached 1.6.45 get8（主机合批 MMIO 对照）")
    ax_mc.legend(fontsize=8, loc="upper left")
    ax_mc.set_ylim(0, 30.5)

    fig.suptitle(
        "MRV-259 卡侧 TX/RX 拆核对照（mercury ⇄ CN106 ⇄ saturn，100GbE 闭环 W=512，n=3 交错中位数）",
        fontsize=12.5, fontweight="bold", y=0.995,
    )
    fig.tight_layout(rect=[0, 0, 1, 0.975], pad=1.4)
    out = mrvplot.save(fig, "mrv-259-trx-split")
    print(f"Saved {out}")

if __name__ == "__main__":
    main()
