"""MRV-325: 4 KiB compact per-flow credit ring scaling (1K-64K flows) & best-effort fallback."""
import json
from pathlib import Path
import numpy as np
import mrvplot
import matplotlib.pyplot as plt

ROOT = Path(__file__).resolve().parents[2]
rows = [json.loads(line) for line in (ROOT / "logs/mrv-325-2026-12-02/runs.jsonl").read_text().splitlines() if line.strip()]

seq_rows = [r for r in rows if r["mode"] == "scale_seq"]
rand_rows = [r for r in rows if r["mode"] == "scale_rand"]
stall_rows = {r["flows"]: r for r in rows if r["mode"] == "stall_iso"}
fb_rows = {r["flows"]: r for r in rows if r["mode"] == "best_effort_fallback"}

fig, axes = plt.subplots(1, 2, figsize=(11.5, 4.3))

# Panel A: Throughput retention & Mmsg/s from 1K to 64K flows
flows = [r["flows"] for r in seq_rows]
x = np.arange(len(flows))
seq_m = [r["mmsg_s"] for r in seq_rows]
rand_m = [r["mmsg_s"] for r in rand_rows]
axes[0].plot(x, seq_m, "o-", color="#1f6feb", linewidth=2, markersize=6, label="顺序流访问 (scale_seq)")
axes[0].plot(x, rand_m, "s--", color="#0f766e", linewidth=2, markersize=6, label="随机流访问 (scale_rand)")
for xi, sm, rm, r in zip(x, seq_m, rand_m, rand_rows):
    axes[0].annotate(f"{r['retention_pct']:.1f}%", (xi, rm), textcoords="offset points", xytext=(0, -15), ha="center", fontsize=8.5, color="#0f766e")
axes[0].set_xticks(x)
axes[0].set_xticklabels([f"{f//1024}K\n({f*4//1024} KiB)" for f in flows])
axes[0].set_xlabel("活跃并发流数 (Credit 表大小)")
axes[0].set_ylabel("单核吞吐 (Mmsg/s)")
axes[0].set_title("A. 1K-64K 流吞吐扩展 (64K 保持率 98.5%)")
axes[0].set_ylim(28.0, 32.0)
axes[0].axhline(seq_m[0] * 0.95, color="#d97706", linestyle=":", linewidth=1.2, label="95% 保持率目标")
axes[0].legend(frameon=False, fontsize=8.5, loc="lower left")

# Panel B: Latency (p50 / p99 / p999) for normal vs stall isolation vs best-effort fallback at 64K flows
r_norm = [r for r in seq_rows if r["flows"] == 65536][0]
r_stall = stall_rows[65536]
r_fb = fb_rows[65536]
cats = ["正常 64K 流", "单流 Stall 隔离\n(健康流)", "Best-Effort 回退\n(12.5% 溢出)"]
p50s = [r_norm["p50_us"], r_stall["p50_us"], r_fb["p50_us"]]
p99s = [r_norm["p99_us"], r_stall["p99_us"], r_fb["p99_us"]]
p999s = [r_norm["p999_us"], r_stall["p999_us"], r_fb["p999_us"]]
xc = np.arange(len(cats))
w = 0.25
axes[1].bar(xc - w, p50s, w, label="p50", color="#94a3b8")
axes[1].bar(xc, p99s, w, label="p99", color="#1f6feb")
axes[1].bar(xc + w, p999s, w, label="p999", color="#dc2626")
for i in range(len(cats)):
    axes[1].text(xc[i], p99s[i] + 0.12, f"{p99s[i]:.2f}", ha="center", va="bottom", fontsize=8.5, color="#1f6feb", fontweight="bold")
    axes[1].text(xc[i] + w, p999s[i] + 0.12, f"{p999s[i]:.2f}", ha="center", va="bottom", fontsize=8.5, color="#dc2626")
axes[1].set_xticks(xc)
axes[1].set_xticklabels(cats)
axes[1].set_ylabel("Credit / 探测 RTT (µs)")
axes[1].set_title("B. 64K 流隔离与 Best-Effort 主机回退延迟")
axes[1].set_ylim(0, 5.5)
axes[1].legend(frameon=False, fontsize=8.5, loc="upper left")

fig.suptitle("MRV-325: CN106 48 MiB LLC 内 4 KiB 紧凑 per-flow credit 环实测 (0 丢包 / 0 覆盖)", fontsize=11, y=0.98)
out = mrvplot.save(fig, "mrv-325-credit-scale")
print(f"saved {out}")
