"""MRV-326: CN106 NIC datapath BBQ vs FIFO vs WRR under mixed high-prio 64 B RPC + saturating bg."""
import json
from pathlib import Path
import numpy as np
import mrvplot
import matplotlib.pyplot as plt

ROOT = Path(__file__).resolve().parents[2]
rows = [json.loads(line) for line in (ROOT / "logs/mrv-326-2026-12-02/runs.jsonl").read_text().splitlines() if line.strip()]
runs = [r for r in rows if r["kind"] == "run"]
unloaded = [r for r in runs if r["sched"] == "unloaded"][0]

fig, axes = plt.subplots(1, 2, figsize=(11.5, 4.3))

# Panel A: p99 latency vs background backlog depth (B=16 buckets)
backlogs = [64, 256, 512]
x = np.arange(len(backlogs))
w = 0.25
for idx, (sched, label, color) in enumerate([
    ("fifo", "FIFO", "#8a8f98"),
    ("wrr", "WRR (8:1)", "#d97706"),
    ("bbq", "BBQ (O(1) 位图)", "#1f6feb"),
]):
    vals = [next(r["p99_us"] for r in runs if r["sched"] == sched and r["buckets"] == 16 and r["backlog"] == bl) for bl in backlogs]
    bars = axes[0].bar(x + (idx - 1) * w, vals, w, label=label, color=color)
    for rect, v in zip(bars, vals):
        axes[0].text(rect.get_x() + rect.get_width()/2, v + 0.35, f"{v:.2f}", ha="center", va="bottom", fontsize=8.5, color=color if sched == "bbq" else "#333", fontweight="bold" if sched == "bbq" else "normal")
axes[0].axhline(unloaded["p99_us"], color="#16a34a", linestyle="--", linewidth=1.2, label=f"空载基线 p99 ({unloaded['p99_us']:.2f} µs)")
axes[0].set_xticks(x)
axes[0].set_xticklabels([f"Q={bl}" for bl in backlogs])
axes[0].set_xlabel("背景队列积压深度 (B=16 优先级桶)")
axes[0].set_ylabel("高优 64 B RPC p99 延迟 (µs)")
axes[0].set_title("A. 积压深度对高优 RPC p99 的影响")
axes[0].set_ylim(0, 22.0)
axes[0].legend(frameon=False, fontsize=8.5, loc="upper left")

# Panel B: p99 & p999 latency vs priority bucket count B = 4, 16, 64 (backlog=256)
buckets = [4, 16, 64]
xb = np.arange(len(buckets))
wrr_p99 = [next(r["p99_us"] for r in runs if r["sched"] == "wrr" and r["buckets"] == b and r["backlog"] == 256) for b in buckets]
bbq_p99 = [next(r["p99_us"] for r in runs if r["sched"] == "bbq" and r["buckets"] == b and r["backlog"] == 256) for b in buckets]
wrr_p999 = [next(r["p999_us"] for r in runs if r["sched"] == "wrr" and r["buckets"] == b and r["backlog"] == 256) for b in buckets]
bbq_p999 = [next(r["p999_us"] for r in runs if r["sched"] == "bbq" and r["buckets"] == b and r["backlog"] == 256) for b in buckets]
axes[1].plot(xb, wrr_p99, "s-", color="#d97706", linewidth=2, label="WRR p99")
axes[1].plot(xb, wrr_p999, "s--", color="#f59e0b", linewidth=1.5, label="WRR p999")
axes[1].plot(xb, bbq_p99, "o-", color="#1f6feb", linewidth=2.2, label="BBQ p99")
axes[1].plot(xb, bbq_p999, "o--", color="#60a5fa", linewidth=1.5, label="BBQ p999")
for xi, v in zip(xb, bbq_p99):
    axes[1].annotate(f"{v:.2f} µs", (xi, v), textcoords="offset points", xytext=(0, -14), ha="center", fontsize=8.5, color="#1f6feb", fontweight="bold")
for xi, v in zip(xb, wrr_p99):
    axes[1].annotate(f"{v:.2f} µs", (xi, v), textcoords="offset points", xytext=(0, 6), ha="center", fontsize=8.5, color="#b45309")
axes[1].axhline(unloaded["p99_us"], color="#16a34a", linestyle=":", linewidth=1.2, label=f"空载 p99 ({unloaded['p99_us']:.2f} µs)")
axes[1].set_xticks(xb)
axes[1].set_xticklabels([f"{b} 桶" for b in buckets])
axes[1].set_xlabel("优先级桶数 B (背景积压 Q=256)")
axes[1].set_ylabel("高优 64 B RPC 尾延迟 (µs)")
axes[1].set_title("B. 优先级桶数扩展：BBQ O(1) vs WRR 线性退化")
axes[1].set_ylim(0.5, 4.8)
axes[1].legend(frameon=False, fontsize=8, loc="upper left")

fig.suptitle("MRV-326: CN106 ARM datapath 集成 BBQ 整数优先级队列实测 (corrupt=0)", fontsize=11, y=0.98)
out = mrvplot.save(fig, "mrv-326-bbq-prio")
print(f"saved {out}")
