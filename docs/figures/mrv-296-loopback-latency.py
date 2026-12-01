"""MRV-296: CN106 eth0 RPM0 100G PCS loopback (lpbk_mode=1) E2E latency chart."""
import json
from pathlib import Path
import numpy as np
import matplotlib.pyplot as plt
import mrvplot

REPO = Path(__file__).resolve().parents[2]
LOG = REPO / "logs" / "mrv296-2026-12-01" / "runs.jsonl"

rows = [json.loads(line) for line in LOG.read_text().splitlines() if line.strip()]
for r in rows:
    assert r["bad"] == 0 and r["torn"] == 0 and r["lost"] == 0, f"unverified run: {r}"

sizes = [64, 256, 1024, 1500]
bypass_w1 = {r["pkt_bytes"]: r for r in rows if r["mode"] == "bypass" and r["w"] == 1}
lpbk_s_w1 = {
    r["pkt_bytes"]: r
    for r in rows
    if r["mode"] == "lpbk_rpm0" and r["topology"] == "split_1_1" and r["w"] == 1
}
lpbk_ws = sorted(
    [r for r in rows if r["mode"] == "lpbk_rpm0" and r["topology"] == "split_1_1" and r["pkt_bytes"] == 64],
    key=lambda r: r["w"],
)

fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(11.2, 4.6))

# Panel A: W=1 E2E RTT across packet sizes
x = np.arange(len(sizes))
bp_p50 = [bypass_w1[s]["p50_us"] for s in sizes]
bp_p99 = [bypass_w1[s]["p99_us"] for s in sizes]
lp_p50 = [lpbk_s_w1[s]["p50_us"] for s in sizes]
lp_p99 = [lpbk_s_w1[s]["p99_us"] for s in sizes]

w_bar = 0.34
ax1.bar(x - w_bar / 2, bp_p50, w_bar, color="#64748b", label="纯 Host⇄Card 直通 (bypass, p50)")
ax1.bar(x + w_bar / 2, lp_p50, w_bar, color="#2563eb", label="eth0 RPM0 PCS 环回 (split 1+1, p50)")

ax1.scatter(x - w_bar / 2, bp_p99, color="#1e293b", marker="_", s=110, linewidths=2.0, zorder=5, label="p99")
ax1.scatter(x + w_bar / 2, lp_p99, color="#1e293b", marker="_", s=110, linewidths=2.0, zorder=5)

ax1.axhline(4.45, color="#dc2626", linestyle="--", linewidth=1.4, label="双机 mercury 64B W=1 (4.45 µs, MRV-283)")

for i in range(len(sizes)):
    ax1.text(x[i] - w_bar / 2, bp_p99[i] + 0.08, f"{bp_p50[i]:.2f}", ha="center", va="bottom", fontsize=8.5, color="#334155")
    ax1.text(x[i] + w_bar / 2, lp_p99[i] + 0.08, f"{lp_p50[i]:.2f}", ha="center", va="bottom", fontsize=8.5, fontweight="bold", color="#1d4ed8")

ax1.set_xticks(x)
ax1.set_xticklabels([f"{s} B" for s in sizes])
ax1.set_ylabel("端到端 RTT (µs)")
ax1.set_ylim(0, 5.2)
ax1.set_title("W = 1 端到端延迟拆解（不同包长）", fontsize=10.5, fontweight="bold")
ax1.legend(loc="upper left", fontsize=7.8, frameon=True, framealpha=0.92)

# Panel B: 64 B RPM0 PCS loopback W sweep (p50/p99 + Mpps)
ws = [r["w"] for r in lpbk_ws]
p50s = [r["p50_us"] for r in lpbk_ws]
p99s = [r["p99_us"] for r in lpbk_ws]
mpps = [r["mpps"] for r in lpbk_ws]

ax2.plot(ws, p50s, "o-", color="#2563eb", linewidth=2.0, markersize=5, label="p50 RTT (µs)")
ax2.plot(ws, p99s, "s--", color="#64748b", linewidth=1.4, markersize=4.5, label="p99 RTT (µs)")
ax2.set_xscale("log", base=2)
ax2.set_xticks(ws)
ax2.set_xticklabels([str(w) for w in ws])
ax2.set_xlabel("并发窗口 W（64 B，H = 1，卡侧 batch = 1）")
ax2.set_ylabel("端到端 RTT (µs)", color="#1d4ed8")
ax2.set_ylim(0, 42)
ax2.set_title("64 B RPM0 PCS 环回：延迟与吞吐 vs W", fontsize=10.5, fontweight="bold")

ax2_r = ax2.twinx()
ax2_r.spines["top"].set_visible(False)
ax2_r.plot(ws, mpps, "^:", color="#059669", linewidth=1.8, markersize=5, label="吞吐 (Mpps)")
ax2_r.set_ylabel("吞吐 (Mpps)", color="#047857")
ax2_r.set_ylim(0, 9.5)
ax2_r.grid(False)

h1, l1 = ax2.get_legend_handles_labels()
h2, l2 = ax2_r.get_legend_handles_labels()
ax2.legend(h1 + h2, l1 + l2, loc="upper left", fontsize=8, frameon=True, framealpha=0.92)

fig.suptitle(
    "CN106 eth0 RPM0 100G PCS 内部环回 (lpbk_mode=1) 端到端延迟（saturn cpu40 2.2 GHz uncore，0 错/丢包）",
    fontsize=10.8,
    fontweight="bold",
    y=0.97,
)
fig.tight_layout(rect=[0, 0, 1, 0.92])
png = mrvplot.HERE / "mrv-296-loopback-latency.png"
fig.savefig(png)
fig.savefig(mrvplot.HERE / "mrv-296-loopback-latency.svg")
plt.close(fig)
print(f"wrote {png}")
