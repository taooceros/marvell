"""MRV-346: Real 100GbE End-to-End (mercury CX-5 <-> CN106 NIX0 <-> saturn Host PushIO)
Loom hierarchical scheduler (SP + WRR 3:1:1 + 2-level Token-Bucket RL) + PushIO per-tenant credit backpressure.
Reads directly from logs/mrv-346-2026-12-04/runs_e2e_100g.jsonl (lost=bad=torn=0).
"""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot

ROOT = Path(__file__).resolve().parents[2]
RAW = ROOT / "logs/mrv-346-2026-12-04/runs_e2e_100g.jsonl"
rows = [json.loads(line) for line in RAW.read_text().splitlines() if line.strip()]
runs = {r["scenario"]: r for r in rows if r["kind"] == "e2e_run"}

for name, r in runs.items():
    assert r["lost"] == 0 and r["bad"] == 0 and r["torn"] == 0, f"{name} PushIO integrity failed"
    assert r["t0_e2e_bad"] == 0, f"{name} T0 E2E bad > 0"
    assert r["mercury_rx_crc_delta"] == 0, f"{name} mercury CRC error > 0"

fig, axes = plt.subplots(1, 2, figsize=(13.6, 5.0), gridspec_kw={"width_ratios": [1.32, 1.0]})
ax_a, ax_b = axes[0], axes[1]

C_T0 = "#16a34a"   # High-priority 100GbE RPC
C_T1 = "#1f6feb"   # Bulk High (w=3)
C_T2 = "#60a5fa"   # Bulk Low (w=1)
C_T3 = "#ea580c"   # Noisy / Capped (w=1 + RL)
C_WARN = "#dc2626" # Shared-BP failure

# --- Panel A: Real 100GbE E2E Per-Tenant Delivered Throughput ---
order = [
    ("e2e_flat_fifo", "Flat\nFIFO"),
    ("e2e_loom_sp_wrr", "Loom\n3:1:1"),
    ("e2e_loom_full_rl4", "Loom\n+RL 4M"),
    ("e2e_loom_uncapped_rl4", "Loom\n无上限"),
    ("e2e_shared_bp_slow_t3", "共享环\n慢1M"),
    ("e2e_loom_bp_slow_t3", "PushIO\n慢1M"),
    ("e2e_shared_bp_stall_t3", "共享环\n卡死"),
    ("e2e_loom_bp_stall_t3", "PushIO\n卡死"),
]
xa = np.arange(len(order))
w = 0.60

t1_v = np.array([runs[k]["t1_mpps"] for k, _ in order])
t2_v = np.array([runs[k]["t2_mpps"] for k, _ in order])
t3_v = np.array([runs[k]["t3_mpps"] for k, _ in order])
t0_v = np.array([runs[k]["t0_mpps"] for k, _ in order])

ax_a.bar(xa, t1_v, w, label="T1 (w=3)", color=C_T1)
ax_a.bar(xa, t2_v, w, bottom=t1_v, label="T2 (w=1)", color=C_T2)
ax_a.bar(xa, t3_v, w, bottom=t1_v + t2_v, label="T3 (w=1+RL/噪声)", color=C_T3)
ax_a.bar(xa, t0_v, w, bottom=t1_v + t2_v + t3_v, label="T0 (100GbE RPC)", color=C_T0)

max_y = max(runs[k]["total_mpps"] for k, _ in order)
top_y = max(48.0, max_y * 1.32)
hdr_y = top_y * 0.84

ax_a.axvline(3.5, color="#94a3b8", linestyle="--", linewidth=1.1)
ax_a.text(1.5, hdr_y, "100GbE 层级策略验证", ha="center", va="bottom", fontsize=8.8, color="#334155")
ax_a.text(5.5, hdr_y, "100GbE 噪声邻居背压隔离", ha="center", va="bottom", fontsize=8.8, color="#334155")

for i, (k, _) in enumerate(order):
    r = runs[k]
    tot = r["total_mpps"]
    if k == "e2e_shared_bp_stall_t3":
        ax_a.text(i, top_y * 0.02, "0.00\nHoL死锁", ha="center", va="bottom", fontsize=7.8, color=C_WARN)
    elif k == "e2e_shared_bp_slow_t3":
        ax_a.text(i, tot + top_y * 0.015, f"{tot:.1f}\n(HoL)", ha="center", va="bottom", fontsize=7.8, color=C_WARN)
    elif k == "e2e_flat_fifo":
        ax_a.text(i, tot + top_y * 0.015, f"{tot:.1f}\n1:1:1", ha="center", va="bottom", fontsize=7.8, color="#475569")
    else:
        ratio = r["t1_t2_ratio"]
        ax_a.text(i, tot + top_y * 0.015, f"{tot:.1f}\n{ratio:.2f}:1", ha="center", va="bottom", fontsize=7.8, color="#0f172a")
        if k in ("e2e_loom_full_rl4", "e2e_loom_uncapped_rl4") and t3_v[i] >= 2.5:
            ax_a.text(i, t1_v[i] + t2_v[i] + t3_v[i] / 2, f"{t3_v[i]:.1f}", ha="center", va="center", fontsize=7.4, color="white")

ax_a.set_xticks(xa)
ax_a.set_xticklabels([lbl for _, lbl in order], fontsize=7.8)
ax_a.set_ylabel("端到端交付主机吞吐量 (Mpps, 64 B UDP)")
ax_a.set_ylim(0, top_y)
ax_a.set_title("A. 真实 100GbE 端到端吞吐分配：Loom 策略与 PushIO 每租户背压")
ax_a.legend(frameon=False, fontsize=7.8, ncol=4, loc="upper center", bbox_to_anchor=(0.5, 1.005))

# --- Panel B: Real End-to-End 100GbE T0 RPC p99 Latency (mercury -> CN106 -> saturn -> CN106 -> mercury) ---
lat_order = [
    ("e2e_unloaded", "空载\n100GbE", "#16a34a"),
    ("e2e_flat_fifo", "Flat\nFIFO", "#64748b"),
    ("e2e_loom_sp_wrr", "Loom\n3:1:1", C_T1),
    ("e2e_loom_full_rl4", "Loom\n+RL 4M", C_T1),
    ("e2e_loom_uncapped_rl4", "Loom\n无上限", C_T1),
    ("e2e_shared_bp_slow_t3", "共享环\n慢1M", C_WARN),
    ("e2e_loom_bp_slow_t3", "PushIO\n慢1M", C_T1),
    ("e2e_loom_bp_stall_t3", "PushIO\n卡死", C_T1),
]
xb = np.arange(len(lat_order))
p99_v = [runs[k]["t0_p99_us"] for k, _, _ in lat_order]
p50_v = [runs[k]["t0_p50_us"] for k, _, _ in lat_order]
cols_b = [c for _, _, c in lat_order]

bars_b = ax_b.bar(xb, p99_v, 0.56, color=cols_b, alpha=0.9, label="E2E p99")
ax_b.scatter(xb, p50_v, color="#0f172a", s=22, zorder=5, label="E2E p50")
ax_b.axhline(runs["e2e_unloaded"]["t0_p99_us"], color="#16a34a", linestyle="--", linewidth=1.1)
ax_b.set_yscale("log")
ax_b.set_ylim(2.0, max(600.0, max(p99_v) * 2.2))

for rect, v in zip(bars_b, p99_v):
    ax_b.text(
        rect.get_x() + rect.get_width() / 2,
        v * 1.14,
        f"{v:.1f}",
        ha="center",
        va="bottom",
        fontsize=8.0,
        color=C_WARN if v > 80 else "#0f172a",
    )

ax_b.set_xticks(xb)
ax_b.set_xticklabels([lbl for _, lbl, _ in lat_order], fontsize=7.6)
ax_b.set_ylabel("T0 100GbE 端到端往返延迟 (µs, 对数轴)")
ax_b.set_title("B. 真实 100GbE 端到端 T0 尾延迟 (mercury ⇄ CN106 ⇄ saturn)")
ax_b.legend(frameon=False, fontsize=8.0, loc="upper left")

fig.suptitle(
    "MRV-346: 真实 100GbE 端到端 (mercury CX-5 ⇄ CN106 NIX0 4c ⇄ saturn 主机) Loom 层级调度 + PushIO 信用背压 (lost=bad=torn=0)",
    fontsize=10.6,
    y=0.985,
)
fig.subplots_adjust(top=0.87, bottom=0.14, left=0.055, right=0.98, wspace=0.22)
png = mrvplot.HERE / "mrv-346-loom-e2e.png"
fig.savefig(png)
fig.savefig(mrvplot.HERE / "mrv-346-loom-e2e.svg")
plt.close(fig)
print(f"saved {png}")
