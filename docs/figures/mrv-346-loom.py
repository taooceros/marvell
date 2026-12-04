"""MRV-346: CN106 Multi-Core (1-8c, 176.9 Mpps) Loom Hierarchical Scheduler
(SP + WRR 3:1:1 + Token-Bucket RL) + PushIO Per-Tenant Credit Backpressure.
Reads directly from logs/mrv-346-2026-12-04/{runs_multicore,runs}.jsonl (lost=bad=torn=0).
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
MC_RAW = ROOT / "logs/mrv-346-2026-12-04/runs_multicore.jsonl"
SC_RAW = ROOT / "logs/mrv-346-2026-12-04/runs.jsonl"

mc_rows = [json.loads(line) for line in MC_RAW.read_text().splitlines() if line.strip()]
sc_rows = [json.loads(line) for line in SC_RAW.read_text().splitlines() if line.strip()]

mc_runs = {r["scenario"]: r for r in mc_rows if r["kind"] == "run"}
mc_micro = next(r for r in mc_rows if r["kind"] == "microbench")
bins = [r for r in sc_rows if r["kind"] == "timeline_bin"]
tsum = next(r for r in sc_rows if r["kind"] == "timeline_summary")

# Integrity guard: every single plotted run must have lost=0, bad=0, torn=0
for name, r in mc_runs.items():
    assert r["lost"] == 0 and r["bad"] == 0 and r["torn"] == 0, f"{name} integrity failed"
assert tsum["lost"] == 0 and tsum["bad"] == 0 and tsum["torn"] == 0

fig, axes = plt.subplots(2, 2, figsize=(13.8, 8.8))
ax_a, ax_b = axes[0, 0], axes[0, 1]
ax_c, ax_d = axes[1, 0], axes[1, 1]

C_T0 = "#16a34a"   # High-priority RPC
C_T1 = "#1f6feb"   # Bulk High (w=3)
C_T2 = "#60a5fa"   # Bulk Low (w=1)
C_T3 = "#ea580c"   # Noisy / Capped (w=1 + RL)
C_WARN = "#dc2626" # Shared-BP failure

# --- Panel A: Multi-Core Scaling (1, 2, 4, 8 CN106 cores, batch=8) ---
cores = [1, 2, 4, 8]
xa = np.arange(len(cores))
wrr_mpps = [mc_runs[f"mc{c}_loom_sp_wrr"]["total_mpps"] for c in cores]
rl4_mpps = [mc_runs[f"mc{c}_loom_full_rl4"]["total_mpps"] for c in cores]
wrr_p99 = [mc_runs[f"mc{c}_loom_sp_wrr"]["p99_us"] for c in cores]
fifo8_mpps = mc_runs["mc8_flat_fifo"]["total_mpps"]

w_a = 0.34
b1 = ax_a.bar(xa - w_a / 2, wrr_mpps, w_a, color=C_T1, label="Loom SP+WRR (3:1:1)")
b2 = ax_a.bar(xa + w_a / 2, rl4_mpps, w_a, color=C_T3, alpha=0.88, label="Loom 完整 (+RL 4.0M)")
ax_a.axhline(fifo8_mpps, color="#475569", linestyle="--", linewidth=1.2,
             label=f"8核 Flat FIFO 硬件天花板 ({fifo8_mpps:.1f} Mpps)")

for rect, v in zip(b1, wrr_mpps):
    ax_a.text(rect.get_x() + rect.get_width() / 2, v + 3.0, f"{v:.1f}", ha="center", va="bottom", fontsize=8.2, color=C_T1)
for rect, v in zip(b2, rl4_mpps):
    ax_a.text(rect.get_x() + rect.get_width() / 2, v + 3.0, f"{v:.1f}", ha="center", va="bottom", fontsize=8.2, color="#c2410c")

ax_a2 = ax_a.twinx()
ax_a2.plot(xa, wrr_p99, "o--", color="#7c3aed", linewidth=1.8, markersize=5.5, label="T0 p99 (µs)")
for xi, v in zip(xa, wrr_p99):
    ax_a2.annotate(
        f"{v:.2f}µs",
        (xi, v),
        textcoords="offset points",
        xytext=(0, 9),
        ha="center",
        fontsize=7.8,
        color="#6d28d9",
        bbox=dict(facecolor="white", edgecolor="none", alpha=0.88, pad=1.2),
    )
ax_a2.set_ylabel("T0 高优 RPC p99 (µs)", color="#7c3aed")
ax_a2.tick_params(axis="y", labelcolor="#7c3aed")
ax_a2.set_ylim(0.0, 5.2)
ax_a2.spines["top"].set_visible(False)

ax_a.set_xticks(xa)
ax_a.set_xticklabels([f"{c} 核" for c in cores], fontsize=9.0)
ax_a.set_xlabel("CN106 ARM64 网卡核数 (batch=8, 同步配对 Socket-1 主机核)")
ax_a.set_ylabel("总吞吐量 (Mpps, 64 B)")
ax_a.set_ylim(0, 218)
ax_a.set_title("A. 多核扩展：1→4 核线性至 150.2 Mpps，8 核打满 176.9 Mpps (-0.1%)")
h1, l1 = ax_a.get_legend_handles_labels()
h2, l2 = ax_a2.get_legend_handles_labels()
ax_a.legend(h1 + h2, l1 + l2, frameon=False, fontsize=7.6, loc="upper left", ncol=2)

# --- Panel B: 8-Core Full Policy & Cross-Neighbor Backpressure Isolation ---
order = [
    ("mc8_flat_fifo", "Flat\nFIFO"),
    ("mc8_loom_sp_wrr", "Loom\n3:1:1"),
    ("mc8_loom_full_rl10", "Loom\nRL=10M"),
    ("mc8_loom_full_rl4", "Loom\nRL=4M"),
    ("mc8_shared_bp_slow_t3", "共享环\n慢2M"),
    ("mc8_loom_bp_slow_t3", "PushIO\n慢2M"),
    ("mc8_shared_bp_stall_t3", "共享环\n卡死"),
    ("mc8_loom_bp_stall_t3", "PushIO\n卡死"),
]
xb = np.arange(len(order))
w_b = 0.60
t1_v = np.array([mc_runs[k]["t1_mpps"] for k, _ in order])
t2_v = np.array([mc_runs[k]["t2_mpps"] for k, _ in order])
t3_v = np.array([mc_runs[k]["t3_mpps"] for k, _ in order])
t0_v = np.array([mc_runs[k]["t0_mpps"] for k, _ in order])

ax_b.bar(xb, t1_v, w_b, label="T1 (w=3)", color=C_T1)
ax_b.bar(xb, t2_v, w_b, bottom=t1_v, label="T2 (w=1)", color=C_T2)
ax_b.bar(xb, t3_v, w_b, bottom=t1_v + t2_v, label="T3 (w=1+RL)", color=C_T3)
ax_b.bar(xb, t0_v, w_b, bottom=t1_v + t2_v + t3_v, label="T0 (高优RPC)", color=C_T0)
ax_b.axvline(3.5, color="#94a3b8", linestyle="--", linewidth=1.1)
ax_b.text(1.5, 206, "8 核策略验证", ha="center", va="bottom", fontsize=8.5, color="#334155")
ax_b.text(5.5, 206, "8 核噪声邻居背压隔离", ha="center", va="bottom", fontsize=8.5, color="#334155")

for i, (k, _) in enumerate(order):
    r = mc_runs[k]
    tot = r["total_mpps"]
    if k == "mc8_shared_bp_stall_t3":
        ax_b.text(i, 4, "0.0\n死锁", ha="center", va="bottom", fontsize=7.6, color=C_WARN)
    elif k == "mc8_shared_bp_slow_t3":
        ax_b.text(i, tot + 3, f"{tot:.1f}\n-94%", ha="center", va="bottom", fontsize=7.6, color=C_WARN)
    elif k == "mc8_flat_fifo":
        ax_b.text(i, tot + 3, f"{tot:.1f}\n1:1:1", ha="center", va="bottom", fontsize=7.6, color="#475569")
    else:
        ax_b.text(i, tot + 3, f"{tot:.1f}\n{r['t1_t2_ratio']:.2f}:1", ha="center", va="bottom", fontsize=7.6, color="#0f172a")
        if k == "mc8_loom_full_rl10":
            ax_b.text(i, t1_v[i] + t2_v[i] + t3_v[i] / 2, "10.0", ha="center", va="center", fontsize=7.2, color="white")

ax_b.set_xticks(xb)
ax_b.set_xticklabels([lbl for _, lbl in order], fontsize=7.6)
ax_b.set_ylabel("8 核总吞吐量 (Mpps, 64 B)")
ax_b.set_ylim(0, 245)
ax_b.set_title("B. 8 核满载吞吐分配：3.00:1 公平、精确限速与 PushIO 17.7× 背压保活")
ax_b.legend(frameon=False, fontsize=7.6, ncol=4, loc="upper center", bbox_to_anchor=(0.5, 1.005))

# --- Panel C: Multi-Core T0 High-Priority RPC p99 Latency (log scale) ---
lat_order = [
    ("mc8_unloaded", "8c空载\n基线", "#16a34a"),
    ("mc8_flat_fifo", "8c Flat\nFIFO", "#64748b"),
    ("mc4_loom_sp_wrr", "4c Loom\n150M", C_T1),
    ("mc8_loom_sp_wrr", "8c Loom\n177M", C_T1),
    ("mc8_shared_bp_slow_t3", "8c共享环\n慢2M", C_WARN),
    ("mc8_loom_bp_slow_t3", "8c PushIO\n慢2M", C_T1),
    ("mc8_loom_bp_stall_t3", "8c PushIO\nT3卡死", C_T1),
]
xc = np.arange(len(lat_order))
p99_v = [mc_runs[k]["p99_us"] for k, _, _ in lat_order]
p50_v = [mc_runs[k]["p50_us"] for k, _, _ in lat_order]
cols_c = [c for _, _, c in lat_order]

bars_c = ax_c.bar(xc, p99_v, 0.54, color=cols_c, alpha=0.9, label="p99")
ax_c.scatter(xc, p50_v, color="#0f172a", s=22, zorder=5, label="p50")
ax_c.axhline(mc_runs["mc8_unloaded"]["p99_us"], color="#16a34a", linestyle="--", linewidth=1.1)
ax_c.set_yscale("log")
ax_c.set_ylim(0.5, 950)
for rect, v in zip(bars_c, p99_v):
    ax_c.text(rect.get_x() + rect.get_width() / 2, v * 1.15, f"{v:.2f}",
              ha="center", va="bottom", fontsize=8.0, color=C_WARN if v > 50 else "#0f172a")

ax_c.set_xticks(xc)
ax_c.set_xticklabels([lbl for _, lbl, _ in lat_order], fontsize=7.7)
ax_c.set_ylabel("T0 高优 64 B RPC 延迟 (µs, 对数轴)")
ax_c.set_title("C. 多核满载 T0 尾延迟：严格优先级 + 跨邻居隔离 (162× 降尾)")
ax_c.legend(frameon=False, fontsize=8.0, loc="upper left")

# --- Panel D: 4-second live dynamic timeline (50 ms bins, lost=bad=torn=0) ---
t_s = np.array([b["t_s"] for b in bins])
ax_d.plot(t_s, [b["t1_mpps"] for b in bins], color=C_T1, linewidth=2.0, label="T1 (w=3)")
ax_d.plot(t_s, [b["t2_mpps"] for b in bins], color=C_T2, linewidth=2.5, label="T2 (w=1)")
ax_d.plot(t_s, [b["t3_mpps"] for b in bins], color=C_T3, linewidth=1.9, linestyle="-.", label="T3 (RL/噪声)")
ax_d.plot(t_s, [b["t0_mpps"] for b in bins], color=C_T0, linewidth=1.5, linestyle="--", label="T0 RPC")

ax_d2 = ax_d.twinx()
ax_d2.plot(t_s, [b["p99_us"] for b in bins], color="#7c3aed", linewidth=1.4, linestyle=":", label="T0 p99")
ax_d2.set_ylabel("T0 p99 (µs)", color="#7c3aed")
ax_d2.tick_params(axis="y", labelcolor="#7c3aed")
ax_d2.set_ylim(0.5, 3.0)
ax_d2.spines["top"].set_visible(False)

ax_d.axvspan(1.0, 2.0, color="#fee2e2", alpha=0.45)
ax_d.axvspan(3.0, 4.0, color="#eff6ff", alpha=0.55)
for xv in (1.0, 2.0, 3.0):
    ax_d.axvline(xv, color="#64748b", linestyle="--", linewidth=0.9)

for px, plbl in [
    (0.5, "RL=2.0M"),
    (1.5, "T3卡死背压\nT1/T2吸收"),
    (2.5, "无损恢复\nRL=2.0M"),
    (3.5, "解除限速\n3:1:1"),
]:
    ax_d.text(px, 21.5, plbl, ha="center", va="top", fontsize=7.6, color="#1e293b")

ax_d.set_xlim(0.0, 4.0)
ax_d.set_ylim(0.0, 22.5)
ax_d.set_xlabel("时间 (s, 单核 50 ms 动态窗口; 1.02 亿包 lost=0)")
ax_d.set_ylabel("单核每租户吞吐量 (Mpps)")
ax_d.set_title("D. 动态切换实测：限速 → 卡死背压 → 无损恢复 → 解除限速")
h1d, l1d = ax_d.get_legend_handles_labels()
h2d, l2d = ax_d2.get_legend_handles_labels()
ax_d.legend(
    h1d + h2d,
    l1d + l2d,
    frameon=True,
    facecolor="white",
    edgecolor="#e2e8f0",
    framealpha=0.95,
    fontsize=7.4,
    ncol=5,
    loc="center",
    bbox_to_anchor=(0.5, 0.49),
)

fig.suptitle(
    f"MRV-346: CN106 多核批量 Loom 层级调度 (1–8 核达 176.9 Mpps, {mc_micro['loom_full_ns']:.1f} ns/pkt) + PushIO 每租户信用背压 (lost=bad=torn=0)",
    fontsize=11.0,
    y=0.985,
)

fig.subplots_adjust(top=0.915, bottom=0.075, left=0.055, right=0.945, hspace=0.38, wspace=0.28)
png = mrvplot.HERE / "mrv-346-loom.png"
fig.savefig(png)
fig.savefig(mrvplot.HERE / "mrv-346-loom.svg")
plt.close(fig)
print(f"saved {png}")
