"""MRV-329: Natural L3 eviction (zero CLFLUSHOPT) — MOVDIR64B DirectPush vs dma_ring."""
import json
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

ROOT = Path(__file__).resolve().parents[2]
LOG_329 = ROOT / "logs/mrv-329-2026-12-02/runs.jsonl"
LOG_322 = ROOT / "logs/mrv-322-2026-12-01/runs.jsonl"

rows = [json.loads(line) for line in LOG_329.read_text().splitlines() if line.strip()]
assert len(rows) == 68
assert all(
    r["lost"] == 0 and r["corrupt"] == 0 and r["min_pmu_pct"] >= 99.99 for r in rows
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
pool_rand = {
    r["tx_pool_mb"]: r
    for r in rows
    if r["tag"] == "pool_sweep_rand" and r["path"] == "dma_ring"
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
solo_seq = {
    r["msg_bytes"]: r
    for r in rows
    if r["tag"] == "size_solo" and r["path"] == "dma_ring"
}

fig, axes = plt.subplots(2, 2, figsize=(12.6, 8.2))

C_DP = "#1f77b4"
C_SEQ = "#2ca02c"
C_RAND = "#ff7f0e"
C_EVICT = "#d62728"
C_GRAY = "#666666"

# (a) Co-running App L3 load miss & latency vs TX pool size (1 KiB, 40 MiB App)
ax = axes[0, 0]
px = np.array(pools, dtype=float)
y_seq_miss = [pool_seq[p]["app_l3_miss_op"] * 100.0 for p in pools]
y_rand_miss = [pool_rand[p]["app_l3_miss_op"] * 100.0 for p in pools]
ax.plot(px, y_seq_miss, label="dma_ring (顺序 FIFO 池)", color=C_SEQ, marker="s", lw=2.1, ms=5.5)
ax.plot(px, y_rand_miss, label="dma_ring (随机 Slab 池)", color=C_RAND, marker="D", ls="--", lw=1.9, ms=5.0)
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
ax.axvline(20, color="#888888", ls="--", lw=1.1, alpha=0.85)
ax.axvline(60, color=C_EVICT, ls=":", lw=1.2, alpha=0.75)
ax.text(21.2, 62, "App(40)+TX(20)\n= 60 MiB L3", fontsize=8.0, color="#444444")
ax.text(61.5, 42, "TX 池 > 60 MiB\nTX 开始自驱逐", fontsize=8.0, color=C_EVICT)
ax.annotate(
    f"96 MiB: 100% miss\n{pool_seq[96]['app_lat_ns']:.1f} ns (4.12× 延迟)",
    xy=(96, 100.0),
    xytext=(63, 73),
    fontsize=8.2,
    arrowprops=dict(arrowstyle="->", color="#444444", lw=1.0),
)
ax.annotate(
    f"32 MiB: {pool_seq[32]['app_lat_ns']:.1f} ns\n(2.23×)",
    xy=(32, pool_seq[32]["app_l3_miss_op"] * 100.0),
    xytext=(36, 22),
    fontsize=8.0,
    arrowprops=dict(arrowstyle="->", color="#444444", lw=1.0),
)
ax.set_xlim(0, 100)
ax.set_ylim(-5, 112)
ax.set_xticks([1, 16, 24, 32, 48, 64, 96])
ax.set_xlabel("dma_ring 主机 TX 缓冲池大小 (MiB，1 KiB 报文)")
ax.set_ylabel("应用 MEM_LOAD_RETIRED.L3_MISS (%)")
ax.set_title("(a) 应用侧自然 L3 Load Miss 拐点 (40 MiB 读应用 @ cpu41)")
ax.legend(fontsize=7.6, loc="lower right", frameon=True)

# (b) TX-side natural RFO L3 misses (OCR.DEMAND_RFO.L3_MISS / pkt) vs msg size (96 MiB pool)
ax = axes[0, 1]
w = 0.27
ax.bar(
    x_sz - w,
    [co_dp[s]["tx_rfo_l3_miss_pkt"] for s in sizes],
    width=w,
    color=C_DP,
    label="MOVDIR64B 直推 (≈ 0.00)",
)
ax.bar(
    x_sz,
    [co_seq[s]["tx_rfo_l3_miss_pkt"] for s in sizes],
    width=w,
    color=C_SEQ,
    label="dma_ring 顺序 FIFO (96 MiB)",
)
ax.bar(
    x_sz + w,
    [co_rand[s]["tx_rfo_l3_miss_pkt"] for s in sizes],
    width=w,
    color=C_RAND,
    label="dma_ring 随机 Slab (96 MiB)",
)
for i, s in enumerate(sizes):
    v_rand = co_rand[s]["tx_rfo_l3_miss_pkt"]
    ax.text(i + w + 0.06, v_rand + 0.5, f"{v_rand:.1f}", ha="center", va="bottom", fontsize=7.3, color="#b35900")
    v_seq = co_seq[s]["tx_rfo_l3_miss_pkt"]
    if v_seq >= 1.0:
        ax.text(i - 0.06, v_seq + 0.5, f"{v_seq:.1f}", ha="center", va="bottom", fontsize=7.3, color="#1d6f1d")
ax.set_xticks(x_sz, xlabels_sz)
ax.set_ylim(0, 34)
ax.set_xlabel("报文大小")
ax.set_ylabel("TX OCR.DEMAND_RFO.L3_MISS / pkt")
ax.set_title("(b) 发送侧自然 RFO L3 Miss (96 MiB 池，零 CLFLUSHOPT)")
ax.legend(fontsize=7.8, loc="upper left", frameon=True)

# (c) TX CPU cycles/pkt vs packet size: natural eviction (seq & rand) vs MRV-322 bounds
ax = axes[1, 0]
ax.plot(
    x_sz,
    [co_dp[s]["tx_cyc_pkt"] for s in sizes],
    label="DirectPush MOVDIR64B (零 TX 池)",
    color=C_DP,
    marker="o",
    lw=2.2,
    ms=5.5,
)
ax.plot(
    x_sz,
    [co_seq[s]["tx_cyc_pkt"] for s in sizes],
    label="dma_ring 自然驱逐: 顺序 FIFO (96 MiB)",
    color=C_SEQ,
    marker="s",
    ls="--",
    lw=2.0,
    ms=5.2,
)
ax.plot(
    x_sz,
    [co_rand[s]["tx_cyc_pkt"] for s in sizes],
    label="dma_ring 自然驱逐: 随机 Slab (96 MiB)",
    color=C_RAND,
    marker="D",
    ls="-.",
    lw=2.1,
    ms=5.2,
)
ax.plot(
    x_sz,
    [by_322[("L3", "dma_ring", s)]["cyc_pkt"] for s in sizes],
    label="MRV-322 参考: 相干 DMA (32 MiB 命中)",
    color="#7f7f7f",
    ls=":",
    lw=1.5,
)
ax.plot(
    x_sz,
    [by_322[("L3", "dma_evict", s)]["cyc_pkt"] for s in sizes],
    label="MRV-322 参考: CLFLUSHOPT 上界",
    color=C_EVICT,
    ls=":",
    lw=1.6,
    alpha=0.85,
)
ax.annotate(
    "随机 Slab 交叉点右移\n512 B → 2–4 KiB",
    xy=(5.0, co_rand[2048]["tx_cyc_pkt"]),
    xytext=(2.3, 1780),
    fontsize=8.2,
    arrowprops=dict(arrowstyle="->", color="#b35900", lw=1.0),
)
ax.annotate(
    "CLFLUSHOPT 含显式刷缓存\n+ DMA IO_MISS (+72% 高估)",
    xy=(6.0, by_322[("L3", "dma_evict", 4096)]["cyc_pkt"]),
    xytext=(3.2, 2650),
    fontsize=7.8,
    color=C_EVICT,
    arrowprops=dict(arrowstyle="->", color=C_EVICT, lw=1.0),
)
ax.set_xticks(x_sz, xlabels_sz)
ax.set_ylim(0, 3300)
ax.set_xlabel("报文大小")
ax.set_ylabel("主机 TX CPU cycles / pkt (越低越好)")
ax.set_title("(c) 发送侧每包 CPU 周期：自然驱逐 vs MRV-322 上下界")
ax.legend(fontsize=7.3, loc="upper left", frameon=True)

# (d) Host IMC DRAM total Read + Write B/pkt (log scale)
ax = axes[1, 1]
ax.plot(
    x_sz,
    [co_dp[s]["dram_rd_b_pkt"] + co_dp[s]["dram_wr_b_pkt"] for s in sizes],
    label="DirectPush MOVDIR64B (含 40 MiB 应用)",
    color=C_DP,
    marker="o",
    lw=2.2,
    ms=5.5,
)
ax.plot(
    x_sz,
    [solo_seq[s]["dram_rd_b_pkt"] + solo_seq[s]["dram_wr_b_pkt"] for s in sizes],
    label="dma_ring 自然驱逐 96 MiB 独跑 (≈2× 报文, IO_MISS=0)",
    color=C_SEQ,
    marker="s",
    ls="--",
    lw=2.0,
    ms=5.2,
)
ax.plot(
    x_sz,
    [co_rand[s]["dram_rd_b_pkt"] + co_rand[s]["dram_wr_b_pkt"] for s in sizes],
    label="dma_ring 随机 Slab 96 MiB + 40 MiB 应用",
    color=C_RAND,
    marker="D",
    ls="-.",
    lw=2.0,
    ms=5.0,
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
    lw=1.6,
    alpha=0.85,
)
ax.set_yscale("log")
ax.set_xticks(x_sz, xlabels_sz)
ax.set_ylim(5, 30000)
ax.set_xlabel("报文大小")
ax.set_ylabel("Socket-1 IMC DRAM 读+写 (B/pkt, 对数)")
ax.set_title("(d) 主机 DRAM 总流量：零 CLFLUSHOPT 自然驱逐 (~2×) vs 直推 (~0)")
ax.legend(fontsize=7.3, loc="upper left", frameon=True)

fig.suptitle(
    "MRV-329: 无 CLFLUSHOPT 自然 L3 驱逐实验 (saturn Socket-1 60 MiB L3, cpu40 TX + cpu41 40 MiB 应用 @ 3.9 GHz ⇄ CN106 4C, 68/68 零错)",
    fontsize=10.2,
    y=0.985,
)
out = save(fig, "mrv-329-natural-eviction")
print(f"Saved {out}")
