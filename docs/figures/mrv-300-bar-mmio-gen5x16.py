"""MRV-300: PCIe Gen5 x16 on-chip BAR MMIO (ConnectX-8 MEMIC) direct-write throughput on mercury.

Reads raw verified JSONL data from logs/mrv300-2026-12-01/runs.jsonl (111 runs, 0 verify errors).
"""
from collections import defaultdict
import json
from pathlib import Path
import statistics

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

ROOT = Path(__file__).resolve().parents[2]
LOG = ROOT / "logs" / "mrv300-2026-12-01" / "runs.jsonl"

rows = [json.loads(line) for line in LOG.read_text(encoding="utf-8").splitlines() if line.strip()]
assert len(rows) > 0, "empty runs.jsonl"
assert all(r["verify_errors"] == 0 for r in rows), "found verify_errors > 0"


def med(predicate, key="gb_s"):
    vals = [r[key] for r in rows if predicate(r)]
    assert vals, f"no rows matched predicate for {key}"
    return statistics.median(vals)


fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.6, 4.9), gridspec_kw={"width_ratios": [1.15, 1.0]})

# ---------------- Panel (a): Core scaling & link comparison ----------------
cx8_t = [1, 2, 4, 8, 16, 32]
cx8_local = [med(lambda r, t=t: r["tag"] == "series_a_scale" and r["threads"] == t) for t in cx8_t]

rem_t = [1, 2, 4, 8]
cx8_remote = [med(lambda r, t=t: r["tag"] == "series_c_remote_numa" and r["threads"] == t) for t in rem_t]

cx5_t = [1, 2, 4]
cx5_local = [med(lambda r, t=t: r["tag"] == "series_c_cx5_gen3" and r["threads"] == t) for t in cx5_t]

x_pos = {t: i for i, t in enumerate(cx8_t)}
ax1.plot([x_pos[t] for t in cx8_t], cx8_local, "o-", color="#1f6feb", lw=2.4, ms=7,
         label="CX-8 Gen5×16 本地 NUMA0 (mlx5_0)")
ax1.plot([x_pos[t] for t in rem_t], cx8_remote, "s--", color="#d97706", lw=2.0, ms=6.5,
         label="CX-8 Gen5×16 跨 NUMA1 (经 UPI)")
ax1.plot([x_pos[t] for t in cx5_t], cx5_local, "^-", color="#64748b", lw=2.0, ms=6.5,
         label="CX-5 Gen3×16 本地对照 (mlx5_1)")

# Theoretical Gen5 x16 64B MWr ceiling: 32 GT/s * 16 * 128/130 / 8 * 64/88 = 45.829 GB/s
theo_gen5_64b = 32.0 * 16.0 * (128.0 / 130.0) / 8.0 * (64.0 / 88.0)
ax1.axhline(theo_gen5_64b, color="#dc2626", ls=":", lw=1.6,
            label=f"Gen5×16 64 B MWr 线速理论顶 ({theo_gen5_64b:.2f} GB/s)")

# Annotate key points cleanly
ax1.annotate(f"{cx8_local[0]:.2f} GB/s\n(434 M/s)", xy=(0, cx8_local[0]),
             xytext=(-0.15, cx8_local[0] + 3.0), fontsize=8.4, color="#1f6feb", fontweight="bold")
ax1.annotate(f"2–32 核恒定 {cx8_local[2]:.2f} GB/s\n(600.0 M writes/s, 307.2 Gbps)",
             xy=(2, cx8_local[2]), xytext=(1.55, cx8_local[2] + 2.2),
             fontsize=8.6, color="#1f6feb", fontweight="bold")
ax1.annotate(f"{cx8_remote[2]:.2f} GB/s\n(481 M/s, -19.8%)", xy=(2, cx8_remote[2]),
             xytext=(2.15, cx8_remote[2] - 5.2), fontsize=8.3, color="#b45309")
ax1.annotate(f"{cx5_local[2]:.2f} GB/s (178 M/s, 99.4% 线速)",
             xy=(2, cx5_local[2]), xytext=(0.05, cx5_local[2] + 2.0),
             fontsize=8.1, color="#475569")

ax1.set_xticks(range(len(cx8_t)))
ax1.set_xticklabels([str(t) for t in cx8_t])
ax1.set_xlabel("本地写入核数（Xeon 6438M, MOVDIR64B, 每核 64 行 = 4 KiB）", fontsize=9.8)
ax1.set_ylabel("BAR MMIO 有效直写吞吐 (GB/s)", fontsize=10.0)
ax1.set_ylim(0, 52)
ax1.set_title("(a) 核数扩展：2 核即达 38.40 GB/s (600.0 M/s) 平台", fontsize=10.5, fontweight="bold")
ax1.legend(loc="lower right", fontsize=7.6, frameon=True, framealpha=0.94, bbox_to_anchor=(1.0, 0.01))

# Secondary y-axis in M writes/s
ax1_r = ax1.twinx()
ax1_r.set_ylim(0, 52 / 0.064)
ax1_r.set_ylabel("64 B 写入率 (M writes/s)", fontsize=9.5, color="#475569")
ax1_r.spines["top"].set_visible(False)
ax1_r.tick_params(axis="y", colors="#475569")

# ---------------- Panel (b): Causal bottleneck & method comparison ----------------
bars = [
    ("双卡异芯片 CX-8+CX-5\n(2+2 核, 主机 IIO 验证)",
     med(lambda r: r["tag"] == "series_c_cx8_plus_cx5"), "#059669"),
    ("同芯片双口 Socket-Direct\n(mlx5_0+mlx5_3, 4+4 核)",
     med(lambda r: r["tag"] == "series_c_dual_sd" and r["threads"] == 8), "#7c3aed"),
    ("CX-8 4 核 MOVDIR64B\n(= AVX-512 WC / 8B WC)",
     med(lambda r: r["tag"] == "series_b_method_4c" and r["method"] == "movdir64b"), "#1f6feb"),
    ("CX-8 4 核跨 NUMA (UPI)",
     med(lambda r: r["tag"] == "series_c_remote_numa" and r["threads"] == 4), "#d97706"),
    ("CX-8 单核 AVX-512 WC\n(64 行 = 4 KiB)",
     med(lambda r: r["tag"] == "series_b_method_1c" and r["method"] == "avx512_wc"), "#3b82f6"),
    ("CX-8 单核 MOVDIR64B\n(64 行 = 4 KiB)",
     med(lambda r: r["tag"] == "series_b_method_1c" and r["method"] == "movdir64b"), "#60a5fa"),
    ("CX-5 Gen3×16 4 核对照",
     med(lambda r: r["tag"] == "series_c_cx5_gen3" and r["threads"] == 4), "#64748b"),
    ("CX-8 单核单行 (1 行=64 B)",
     med(lambda r: r["tag"] == "series_d_lines_1c" and r["lines_per_thread"] == 1), "#94a3b8"),
    ("CX-8 单核每写 SFENCE",
     med(lambda r: r["tag"] == "series_b_method_1c" and r["method"] == "movdir64b_sfence"), "#cbd5e1"),
]

y = np.arange(len(bars))[::-1]
vals = [b[1] for b in bars]
colors = [b[2] for b in bars]
labels = [b[0] for b in bars]

ax2.barh(y, vals, height=0.68, color=colors, alpha=0.92)
for yi, v in zip(y, vals):
    mops = v / 0.064
    ax2.text(v + 0.7, yi, f"{v:.2f} GB/s ({mops:.1f} M/s)", va="center", fontsize=8.3, color="#0f172a")

ax2.set_yticks(y)
ax2.set_yticklabels(labels, fontsize=8.4)
ax2.set_xlabel("有效直写吞吐 (GB/s)", fontsize=9.8)
ax2.set_xlim(0, 66)
ax2.set_title("(b) 瓶颈归因与写入方式对照（n=3 中位数）", fontsize=10.5, fontweight="bold")
ax2.axvline(38.40, color="#7c3aed", ls="--", lw=1.1, alpha=0.65)

fig.suptitle(
    "MRV-300 mercury PCIe Gen5×16 片上 BAR MMIO（ConnectX-8 MEMIC 128 KiB）直写吞吐实测（111/111 轮零错验真）",
    fontsize=11.0,
    fontweight="bold",
    y=0.99,
)

out = save(fig, "mrv-300-bar-mmio-gen5x16")
print(f"Saved {out}")
