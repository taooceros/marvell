"""MRV-329: Natural L3 eviction (zero CLFLUSHOPT) — MOVDIR64B DirectPush vs real DPDK rte_pktmbuf & dma_ring."""
import json
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

ROOT = Path(__file__).resolve().parents[2]
LOG_329 = ROOT / "logs/mrv-329-2026-12-02/runs.jsonl"
LOG_DPDK = ROOT / "logs/mrv-329-2026-12-02/dpdk_mbuf.jsonl"
LOG_322 = ROOT / "logs/mrv-322-2026-12-01/runs.jsonl"

rows = [json.loads(line) for line in LOG_329.read_text().splitlines() if line.strip()]
dpdk_rows = [json.loads(line) for line in LOG_DPDK.read_text().splitlines() if line.strip()]
assert len(rows) == 68 and len(dpdk_rows) == 39
assert all(
    r["lost"] == 0 and r["corrupt"] == 0 and r["min_pmu_pct"] >= 99.99
    for r in rows + dpdk_rows
)

rows_322 = [json.loads(line) for line in LOG_322.read_text().splitlines() if line.strip()]
by_322 = {(r["cache"], r["path"], r["msg_bytes"]): r for r in rows_322}

pools = [1, 8, 16, 20, 24, 32, 48, 64, 96]
sizes = [64, 128, 256, 512, 1024, 2048, 4096]
x_sz = np.arange(len(sizes))
xlabels_sz = ["64 B", "128 B", "256 B", "512 B", "1 KiB", "2 KiB", "4 KiB"]

pool_seq = {
    r["tx_pool_mb"]: r
    for r in rows
    if r["tag"] == "pool_sweep" and r["path"] == "dma_ring"
}
pool_dpdk_fifo = {
    r["tx_pool_mb"]: r for r in dpdk_rows if r["tag"] == "dpdk_pool_fifo"
}
pool_dpdk_lifo = {
    r["tx_pool_mb"]: r for r in dpdk_rows if r["tag"] == "dpdk_pool_lifo"
}
app_solo = next(
    r for r in rows if r["tag"] == "pool_sweep" and r["path"] == "app_solo"
)
dp_1k = next(
    r for r in rows if r["tag"] == "pool_sweep" and r["path"] == "directpush"
)

co_dp = {
    r["msg_bytes"]: r
    for r in rows
    if r["tag"] == "size_co" and r["path"] == "directpush"
}
co_seq = {
    r["msg_bytes"]: r
    for r in rows
    if r["tag"] == "size_co" and r["path"] == "dma_ring"
}
co_rand = {
    r["msg_bytes"]: r
    for r in rows
    if r["tag"] == "size_co_rand" and r["path"] == "dma_ring"
}
co_dpdk_fifo = {
    r["msg_bytes"]: r for r in dpdk_rows if r["tag"] == "dpdk_size_co_fifo"
}
co_dpdk_lifo = {
    r["msg_bytes"]: r for r in dpdk_rows if r["tag"] == "dpdk_size_co_lifo"
}
solo_dpdk_fifo = {
    r["msg_bytes"]: r for r in dpdk_rows if r["tag"] == "dpdk_size_solo_fifo"
}
solo_seq = {
    r["msg_bytes"]: r
    for r in rows
    if r["tag"] == "size_solo" and r["path"] == "dma_ring"
}

fig, axes = plt.subplots(2, 2, figsize=(12.8, 8.4))

C_DP = "#1f77b4"
C_DPDK_FIFO = "#9467bd"
C_DPDK_LIFO = "#17becf"
C_SEQ = "#2ca02c"
C_RAND = "#ff7f0e"
C_EVICT = "#d62728"
C_GRAY = "#666666"

# (a) Co-running App L3 load miss vs TX pool size (1 KiB, 40 MiB App)
ax = axes[0, 0]
px = np.array(pools, dtype=float)
ax.plot(
    px,
    [pool_dpdk_fifo[p]["app_l3_miss_op"] * 100.0 for p in pools],
    label="DPDK rte_pktmbuf FIFO (cache=0)",
    color=C_DPDK_FIFO,
    marker="^",
    lw=2.2,
    ms=5.8,
)
ax.plot(
    px,
    [pool_seq[p]["app_l3_miss_op"] * 100.0 for p in pools],
    label="裸 memzone dma_ring (顺序 FIFO)",
    color=C_SEQ,
    marker="s",
    ls="--",
    lw=1.9,
    ms=5.0,
)
ax.plot(
    px,
    [pool_dpdk_lifo[p]["app_l3_miss_op"] * 100.0 for p in pools],
    label="DPDK rte_pktmbuf LIFO (cache=256, L2 常驻)",
    color=C_DPDK_LIFO,
    marker="v",
    ls="-.",
    lw=1.8,
    ms=4.8,
)
ax.axhline(
    dp_1k["app_l3_miss_op"] * 100.0,
    color=C_DP,
    lw=2.0,
    label=f"MOVDIR64B 直推 ({dp_1k['app_l3_miss_op']*100:.2f}%, {dp_1k['app_lat_ns']:.1f} ns)",
)
ax.axhline(
    app_solo["app_l3_miss_op"] * 100.0,
    color=C_GRAY,
    ls=":",
    lw=1.4,
    label=f"应用独跑基线 ({app_solo['app_l3_miss_op']*100:.2f}%, {app_solo['app_lat_ns']:.1f} ns)",
)
ax.axvline(20, color="#888888", ls="--", lw=1.0, alpha=0.8)
ax.axvline(60, color=C_EVICT, ls=":", lw=1.1, alpha=0.7)
ax.text(61.5, 58, "TX 池 > 60 MiB\n自驱逐写回", fontsize=7.8, color=C_EVICT)
ax.annotate(
    f"DPDK FIFO 32 MiB:\n{pool_dpdk_fifo[32]['app_l3_miss_op']*100:.1f}% miss, {pool_dpdk_fifo[32]['app_lat_ns']:.1f} ns",
    xy=(32, pool_dpdk_fifo[32]["app_l3_miss_op"] * 100.0),
    xytext=(62.5, 78),
    fontsize=7.9,
    color="#5b2c83",
    arrowprops=dict(arrowstyle="->", color="#5b2c83", lw=1.0),
)
ax.set_xlim(0, 100)
ax.set_ylim(-5, 112)
ax.set_xticks([1, 16, 24, 32, 48, 64, 96])
ax.set_xlabel("TX 缓冲池活跃工作集大小 (MiB，1 KiB 报文)")
ax.set_ylabel("应用 MEM_LOAD_RETIRED.L3_MISS (%)")
ax.set_title("(a) 应用侧自然 L3 Load Miss (40 MiB 读应用 @ cpu41)")
ax.legend(fontsize=7.3, loc="lower right", bbox_to_anchor=(0.99, 0.08), frameon=True)

# (b) TX-side natural RFO L3 misses (OCR.DEMAND_RFO.L3_MISS / pkt) vs msg size (96 MiB pool)
ax = axes[0, 1]
w = 0.27
ax.bar(
    x_sz - w,
    [co_dp[s]["tx_rfo_l3_miss_pkt"] for s in sizes],
    width=w,
    color=C_DP,
    label="MOVDIR64B / DPDK LIFO (≈ 0.00)",
)
ax.bar(
    x_sz,
    [co_seq[s]["tx_rfo_l3_miss_pkt"] for s in sizes],
    width=w,
    color=C_SEQ,
    label="裸 memzone 顺序 FIFO (96 MiB)",
)
ax.bar(
    x_sz + w,
    [co_dpdk_fifo[s]["tx_rfo_l3_miss_pkt"] for s in sizes],
    width=w,
    color=C_DPDK_FIFO,
    label="DPDK rte_pktmbuf FIFO (cache=0, 96 MiB)",
)
for i, s in enumerate(sizes):
    v_dpdk = co_dpdk_fifo[s]["tx_rfo_l3_miss_pkt"]
    ax.text(i + w + 0.09, v_dpdk + 0.5, f"{v_dpdk:.1f}", ha="center", va="bottom", fontsize=7.2, color="#5b2c83")
    v_seq = co_seq[s]["tx_rfo_l3_miss_pkt"]
    if v_seq >= 1.0:
        ax.text(i - 0.09, v_seq + 0.5, f"{v_seq:.1f}", ha="center", va="bottom", fontsize=7.2, color="#1d6f1d")
ax.set_xticks(x_sz, xlabels_sz)
ax.set_ylim(0, 34)
ax.set_xlabel("报文大小")
ax.set_ylabel("TX OCR.DEMAND_RFO.L3_MISS / pkt")
ax.set_title("(b) 发送侧自然 RFO L3 Miss (96 MiB 池，零 CLFLUSHOPT)")
ax.legend(fontsize=7.6, loc="upper left", frameon=True)

# (c) TX CPU cycles/pkt vs packet size: MOVDIR64B vs real DPDK mbuf (FIFO & LIFO) vs bare memzone & MRV-322
ax = axes[1, 0]
ax.plot(
    x_sz,
    [co_dp[s]["tx_cyc_pkt"] for s in sizes],
    label="DirectPush MOVDIR64B (零 TX 池)",
    color=C_DP,
    marker="o",
    lw=2.3,
    ms=5.6,
)
ax.plot(
    x_sz,
    [co_dpdk_fifo[s]["tx_cyc_pkt"] for s in sizes],
    label="DPDK rte_pktmbuf FIFO (cache=0, 96 MiB > L3)",
    color=C_DPDK_FIFO,
    marker="^",
    lw=2.2,
    ms=5.8,
)
ax.plot(
    x_sz,
    [co_dpdk_lifo[s]["tx_cyc_pkt"] for s in sizes],
    label="DPDK rte_pktmbuf LIFO (cache=256, L2 常驻)",
    color=C_DPDK_LIFO,
    marker="v",
    ls="--",
    lw=1.9,
    ms=5.0,
)
ax.plot(
    x_sz,
    [co_rand[s]["tx_cyc_pkt"] for s in sizes],
    label="裸 memzone 随机 Slab (96 MiB)",
    color=C_RAND,
    marker="D",
    ls="-.",
    lw=1.6,
    ms=4.4,
    alpha=0.85,
)
ax.plot(
    x_sz,
    [by_322[("L3", "dma_evict", s)]["cyc_pkt"] for s in sizes],
    label="MRV-322 参考: CLFLUSHOPT 上界",
    color=C_EVICT,
    ls=":",
    lw=1.5,
    alpha=0.8,
)
ax.annotate(
    "DPDK FIFO 零 CLFLUSHOPT\n64 B–4 KiB 全程 ≥ MOVDIR64B\n(1 KiB: 1,138 vs 705 cyc, 1.61×)",
    xy=(4.0, co_dpdk_fifo[1024]["tx_cyc_pkt"]),
    xytext=(1.1, 1650),
    fontsize=7.9,
    color="#5b2c83",
    arrowprops=dict(arrowstyle="->", color="#5b2c83", lw=1.0),
)
ax.annotate(
    "DPDK LIFO 常驻 L2\n无 writeback，512 B 反超",
    xy=(5.0, co_dpdk_lifo[2048]["tx_cyc_pkt"]),
    xytext=(2.6, 220),
    fontsize=7.7,
    color="#0e7c8a",
    arrowprops=dict(arrowstyle="->", color="#0e7c8a", lw=0.9),
)
ax.set_xticks(x_sz, xlabels_sz)
ax.set_ylim(0, 3250)
ax.set_xlabel("报文大小")
ax.set_ylabel("主机 TX CPU cycles / pkt (越低越好)")
ax.set_title("(c) 发送侧每包 CPU 周期：真实 DPDK mbuf vs MOVDIR64B")
ax.legend(fontsize=7.1, loc="upper left", frameon=True)

# (d) Host IMC DRAM total Read + Write B/pkt (log scale)
ax = axes[1, 1]
ax.plot(
    x_sz,
    [co_dp[s]["dram_rd_b_pkt"] + co_dp[s]["dram_wr_b_pkt"] for s in sizes],
    label="MOVDIR64B 直推 (含 40 MiB 应用)",
    color=C_DP,
    marker="o",
    lw=2.2,
    ms=5.5,
)
ax.plot(
    x_sz,
    [co_dpdk_lifo[s]["dram_rd_b_pkt"] + co_dpdk_lifo[s]["dram_wr_b_pkt"] for s in sizes],
    label="DPDK rte_pktmbuf LIFO (cache=256, L2 常驻)",
    color=C_DPDK_LIFO,
    marker="v",
    ls="--",
    lw=1.9,
    ms=5.0,
)
ax.plot(
    x_sz,
    [solo_dpdk_fifo[s]["dram_rd_b_pkt"] + solo_dpdk_fifo[s]["dram_wr_b_pkt"] for s in sizes],
    label="DPDK rte_pktmbuf FIFO 独跑 (96 MiB, IO_MISS=0)",
    color=C_DPDK_FIFO,
    marker="^",
    lw=2.2,
    ms=5.6,
)
ax.plot(
    x_sz,
    [solo_seq[s]["dram_rd_b_pkt"] + solo_seq[s]["dram_wr_b_pkt"] for s in sizes],
    label="裸 memzone 顺序 FIFO 独跑 (≈2× 报文)",
    color=C_SEQ,
    marker="s",
    ls=":",
    lw=1.7,
    ms=4.6,
)
ax.plot(
    x_sz,
    [
        by_322[("L3", "dma_evict", s)]["dram_rd_b_pkt"]
        + by_322[("L3", "dma_evict", s)]["dram_wr_b_pkt"]
        for s in sizes
    ],
    label="MRV-322 参考: CLFLUSHOPT (≈3× 报文)",
    color=C_EVICT,
    ls=":",
    lw=1.5,
    alpha=0.8,
)
ax.set_yscale("log")
ax.set_xticks(x_sz, xlabels_sz)
ax.set_ylim(5, 35000)
ax.set_xlabel("报文大小")
ax.set_ylabel("Socket-1 IMC DRAM 读+写 (B/pkt, 对数)")
ax.set_title("(d) 主机 DRAM 总流量：L3 溢出写回+RFO vs L2 常驻/直推")
ax.legend(fontsize=7.1, loc="upper left", frameon=True)

fig.suptitle(
    "MRV-329: 零 CLFLUSHOPT 自然 L3 驱逐与真实 DPDK rte_pktmbuf 验证 (saturn 60 MiB L3 @ 3.9 GHz ⇄ CN106 4C, 107/107 零错)",
    fontsize=10.1,
    y=0.985,
)
out = save(fig, "mrv-329-natural-eviction")
print(f"Saved {out}")
