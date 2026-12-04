"""MRV-346: Loom (NSDI'19) hierarchical scheduling (SP + WRR 3:1:1 + Token-Bucket RL)
combined with PushIO per-tenant credit backpressure on CN106.
Plots directly from logs/mrv-346-2026-12-04/runs.jsonl (lost=0, bad=0, torn=0).
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
RAW = ROOT / "logs/mrv-346-2026-12-04/runs.jsonl"
rows = [json.loads(line) for line in RAW.read_text().splitlines() if line.strip()]

runs = {r["scenario"]: r for r in rows if r["kind"] == "run"}
micro = next(r for r in rows if r["kind"] == "microbench")
bins = [r for r in rows if r["kind"] == "timeline_bin"]
tsum = next(r for r in rows if r["kind"] == "timeline_summary")

# Integrity guard: every single plotted run must have lost=0, bad=0, torn=0
for name, r in runs.items():
    assert r["lost"] == 0 and r["bad"] == 0 and r["torn"] == 0, f"{name} integrity failed"
assert tsum["lost"] == 0 and tsum["bad"] == 0 and tsum["torn"] == 0

fig = plt.figure(figsize=(13.2, 8.3))
gs = fig.add_gridspec(2, 2, height_ratios=[1.05, 1.05], width_ratios=[1.28, 1.0], hspace=0.40, wspace=0.25)

ax_a = fig.add_subplot(gs[0, 0])
ax_b = fig.add_subplot(gs[0, 1])
ax_c = fig.add_subplot(gs[1, :])

# Colors
C_T0 = "#16a34a"   # High-priority RPC
C_T1 = "#1f6feb"   # Bulk High (w=3)
C_T2 = "#60a5fa"   # Bulk Low (w=1)
C_T3 = "#ea580c"   # Noisy / Capped (w=1 + RL)
C_WARN = "#dc2626" # Shared-BP failure

# --- Panel A: Per-tenant throughput across policies & backpressure regimes ---
order = [
    ("flat_fifo", "Flat\nFIFO"),
    ("loom_sp_wrr", "Loom\nSP+WRR\n(3:1:1)"),
    ("loom_full_rl35", "Loom\n+RL 3.5"),
    ("loom_full_rl2", "Loom\n+RL 2.0"),
    ("shared_bp_slow_t3", "共享环\n慢0.5M"),
    ("loom_bp_slow_t3", "PushIO\n慢0.5M"),
    ("shared_bp_stall_t3", "共享环\nT3卡死"),
    ("loom_bp_stall_t3", "PushIO\nT3卡死"),
]
x = np.arange(len(order))
w = 0.60

t1_v = np.array([runs[k]["t1_mpps"] for k, _ in order])
t2_v = np.array([runs[k]["t2_mpps"] for k, _ in order])
t3_v = np.array([runs[k]["t3_mpps"] for k, _ in order])
t0_v = np.array([runs[k]["t0_mpps"] for k, _ in order])

ax_a.bar(x, t1_v, w, label="T1 (w=3)", color=C_T1)
ax_a.bar(x, t2_v, w, bottom=t1_v, label="T2 (w=1)", color=C_T2)
ax_a.bar(x, t3_v, w, bottom=t1_v + t2_v, label="T3 (w=1+RL/噪声)", color=C_T3)
ax_a.bar(x, t0_v, w, bottom=t1_v + t2_v + t3_v, label="T0 (高优RPC)", color=C_T0)

# Separator between policy verification and backpressure isolation
ax_a.axvline(3.5, color="#94a3b8", linestyle="--", linewidth=1.1)
ax_a.text(1.5, 34.4, "层级调度策略验证", ha="center", va="bottom", fontsize=8.8, color="#334155")
ax_a.text(5.5, 34.4, "噪声邻居背压隔离 (同Loom树)", ha="center", va="bottom", fontsize=8.8, color="#334155")

for i, (k, _) in enumerate(order):
    r = runs[k]
    tot = r["total_mpps"]
    if k == "shared_bp_stall_t3":
        ax_a.text(i, 0.8, "0.00\nHoL死锁", ha="center", va="bottom", fontsize=7.8, color=C_WARN)
    elif k == "shared_bp_slow_t3":
        ax_a.text(i, tot + 0.6, f"{tot:.2f}\n(HoL-90%)", ha="center", va="bottom", fontsize=7.8, color=C_WARN)
    elif k == "flat_fifo":
        ax_a.text(i, tot + 0.4, f"{tot:.1f}\n1:1:1", ha="center", va="bottom", fontsize=7.8, color="#475569")
    else:
        ratio = r["t1_t2_ratio"]
        ax_a.text(i, tot + 0.5, f"{tot:.1f}\n{ratio:.2f}:1", ha="center", va="bottom", fontsize=7.8, color="#0f172a")
        if k in ("loom_full_rl35", "loom_full_rl2"):
            ax_a.text(i, t1_v[i] + t2_v[i] + t3_v[i] / 2, f"{r['t3_mpps']:.1f}", ha="center", va="center", fontsize=7.5, color="white")

ax_a.set_xticks(x)
ax_a.set_xticklabels([lbl for _, lbl in order], fontsize=7.8)
ax_a.set_ylabel("吞吐量 (Mpps, 64 B)")
ax_a.set_ylim(0, 41.5)
ax_a.set_title("A. 租户吞吐分配：Loom 策略 (3:1:1 + RL) 与 PushIO 每租户背压隔离")
ax_a.legend(frameon=False, fontsize=7.8, ncol=4, loc="upper center", bbox_to_anchor=(0.5, 1.005))

# --- Panel B: T0 High-Priority RPC p99 Latency (log scale) ---
lat_order = [
    ("unloaded", "空载\n基线", "#16a34a"),
    ("flat_fifo", "Flat\nFIFO", "#64748b"),
    ("loom_sp_wrr", "Loom\nSP+WRR", C_T1),
    ("loom_full_rl2", "Loom\n+RL 2.0", C_T1),
    ("shared_bp_slow_t3", "共享环\n慢0.5M", C_WARN),
    ("loom_bp_slow_t3", "PushIO\n慢0.5M", C_T1),
    ("loom_bp_stall_t3", "PushIO\nT3卡死", C_T1),
]
xb = np.arange(len(lat_order))
p99_vals = [runs[k]["p99_us"] for k, _, _ in lat_order]
p50_vals = [runs[k]["p50_us"] for k, _, _ in lat_order]
colors_b = [c for _, _, c in lat_order]

bars_b = ax_b.bar(xb, p99_vals, 0.54, color=colors_b, alpha=0.9, label="p99")
ax_b.scatter(xb, p50_vals, color="#0f172a", s=22, zorder=5, label="p50")
ax_b.axhline(runs["unloaded"]["p99_us"], color="#16a34a", linestyle="--", linewidth=1.1)
ax_b.set_yscale("log")
ax_b.set_ylim(0.5, 480)
for rect, v in zip(bars_b, p99_vals):
    ax_b.text(
        rect.get_x() + rect.get_width() / 2,
        v * 1.15,
        f"{v:.2f}",
        ha="center",
        va="bottom",
        fontsize=8.2,
        color=C_WARN if v > 50 else "#0f172a",
    )
ax_b.set_xticks(xb)
ax_b.set_xticklabels([lbl for _, lbl, _ in lat_order], fontsize=7.8)
ax_b.set_ylabel("T0 高优 64 B RPC 延迟 (µs, 对数轴)")
ax_b.set_title("B. 高优 RPC 尾延迟：严格优先级 + 跨邻居背压隔离 (159× 降尾)")
ax_b.legend(frameon=False, fontsize=8.0, loc="upper left")

# --- Panel C: 4-second live dynamic timeline (50 ms bins) ---
t_s = np.array([b["t_s"] for b in bins])
ax_c.plot(t_s, [b["t1_mpps"] for b in bins], color=C_T1, linewidth=2.0, label="T1 Bulk (w=3)")
ax_c.plot(t_s, [b["t2_mpps"] for b in bins], color=C_T2, linewidth=2.6, label="T2 Bulk (w=1)")
ax_c.plot(t_s, [b["t3_mpps"] for b in bins], color=C_T3, linewidth=2.0, linestyle="-.", label="T3 Noisy (w=1 + RL)")
ax_c.plot(t_s, [b["t0_mpps"] for b in bins], color=C_T0, linewidth=1.6, linestyle="--", label="T0 High-Prio RPC")

ax_c2 = ax_c.twinx()
ax_c2.plot(t_s, [b["p99_us"] for b in bins], color="#7c3aed", linewidth=1.5, linestyle=":", label="T0 p99 (µs)")
ax_c2.set_ylabel("T0 p99 延迟 (µs)", color="#7c3aed")
ax_c2.tick_params(axis="y", labelcolor="#7c3aed")
ax_c2.set_ylim(0.5, 3.0)
ax_c2.spines["top"].set_visible(False)

ax_c.axvspan(1.0, 2.0, color="#fee2e2", alpha=0.45)
ax_c.axvspan(3.0, 4.0, color="#eff6ff", alpha=0.55)
for xv in (1.0, 2.0, 3.0):
    ax_c.axvline(xv, color="#64748b", linestyle="--", linewidth=1.0)

phase_labels = [
    (0.5, "阶段 1: RL=2.0 Mpps\nT1:T2=3.00:1, T3=2.00"),
    (1.5, "阶段 2: T3 消费端卡死\nPushIO 背压 T3→0, T1/T2 吸收带宽"),
    (2.5, "阶段 3: T3 恢复 (RL=2.0)\n0 丢包无损恢复"),
    (3.5, "阶段 4: 解除限速 (RL=Off)\nT1:T2:T3=3.00:1:1 (T2=T3=4.78)"),
]
for px, plbl in phase_labels:
    ax_c.text(px, 21.4, plbl, ha="center", va="top", fontsize=8.2, color="#1e293b")

ax_c.set_xlim(0.0, 4.0)
ax_c.set_ylim(0.0, 22.3)
ax_c.set_xlabel("时间 (s, 50 ms 采样窗口; 全程 1.02 亿包 lost=0, bad=0, torn=0)")
ax_c.set_ylabel("每租户吞吐量 (Mpps)")
ax_c.set_title("C. 动态实时切换：限速 → 噪声邻居卡死背压 → 无损恢复 → 解除限速 (T0 p99 全程稳定 1.15–1.26 µs)")

h1, l1 = ax_c.get_legend_handles_labels()
h2, l2 = ax_c2.get_legend_handles_labels()
ax_c.legend(
    h1 + h2,
    l1 + l2,
    frameon=True,
    facecolor="white",
    edgecolor="#e2e8f0",
    framealpha=0.95,
    fontsize=8.0,
    ncol=5,
    loc="center",
    bbox_to_anchor=(0.5, 0.49),
)

fig.suptitle(
    f"MRV-346: CN106 Loom 层级调度 (SP+WRR+TokenBucket, {micro['loom_full_ns']:.1f} ns/pkt) + PushIO 每租户信用背压 (64 B, 1c, lost=bad=torn=0)",
    fontsize=11.0,
    y=0.985,
)

fig.subplots_adjust(top=0.91, bottom=0.08, left=0.06, right=0.94)
png = mrvplot.HERE / "mrv-346-loom.png"
fig.savefig(png)
fig.savefig(mrvplot.HERE / "mrv-346-loom.svg")
plt.close(fig)
print(f"saved {png}")
