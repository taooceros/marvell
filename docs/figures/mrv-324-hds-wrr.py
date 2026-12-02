"""MRV-324: NIC-side Header-Payload Separation (1.5-4 KiB) & WRR Fairness (8-64 flows)."""
import json
from pathlib import Path
import numpy as np
import mrvplot
import matplotlib.pyplot as plt

ROOT = Path(__file__).resolve().parents[2]
rows = [json.loads(line) for line in (ROOT / "logs/mrv-324-2026-12-02/runs.jsonl").read_text().splitlines() if line.strip()]

hds = {(r["mode"], r["pkt_bytes"]): r for r in rows if r["exp"] == "hds"}
wrr = {(r["mode"], r["flows"]): r for r in rows if r["exp"] == "wrr"}

fig, axes = plt.subplots(1, 3, figsize=(13.5, 4.2))

# Panel A: PCIe inbound bytes/pkt & bandwidth savings
sizes = [1536, 4096]
x = np.arange(len(sizes))
w = 0.34
full_b = [hds[("full_pkt", s)]["pcie_inb_b_pkt"] for s in sizes]
hdr_b = [hds[("hdr_only", s)]["pcie_inb_b_pkt"] for s in sizes]
b1 = axes[0].bar(x - w/2, full_b, w, label="全包上送 (DPI DMA)", color="#8a8f98")
b2 = axes[0].bar(x + w/2, hdr_b, w, label="仅推 64 B 报文头 (PEM0 WC)", color="#1f6feb")
for rect, val in zip(b1, full_b):
    axes[0].text(rect.get_x() + rect.get_width()/2, val + 120, f"{val:.0f} B", ha="center", va="bottom", fontsize=9)
for rect, val, fb in zip(b2, hdr_b, full_b):
    save = (1.0 - val / fb) * 100.0
    axes[0].text(rect.get_x() + rect.get_width()/2, val + 120, f"{val:.0f} B\n(-{save:.1f}%)", ha="center", va="bottom", fontsize=9, color="#1f6feb", fontweight="bold")
axes[0].set_xticks(x)
axes[0].set_xticklabels(["1.5 KiB", "4 KiB"])
axes[0].set_ylabel("入向 PCIe 字节 / 包 (uncore_iio)")
axes[0].set_title("A. PCIe 数据带宽节省")
axes[0].set_ylim(0, 4800)
axes[0].legend(frameon=False, fontsize=8.5, loc="upper left")

# Panel B: Packet rate (Mpps) & host CPU cycles/pkt
full_mpps = [hds[("full_pkt", s)]["mpps"] for s in sizes]
hdr_mpps = [hds[("hdr_only", s)]["mpps"] for s in sizes]
b1 = axes[1].bar(x - w/2, full_mpps, w, label="全包上送", color="#8a8f98")
b2 = axes[1].bar(x + w/2, hdr_mpps, w, label="仅推 64 B 报文头", color="#1f6feb")
for rect, s in zip(b1, sizes):
    r = hds[("full_pkt", s)]
    axes[1].text(rect.get_x() + rect.get_width()/2, r["mpps"] + 0.8, f"{r['mpps']:.1f} Mpps\n({r['cyc_pkt']:.0f} cyc)", ha="center", va="bottom", fontsize=8.5)
for rect, s in zip(b2, sizes):
    r = hds[("hdr_only", s)]
    axes[1].text(rect.get_x() + rect.get_width()/2, r["mpps"] + 0.8, f"{r['mpps']:.1f} Mpps\n({r['cyc_pkt']:.0f} cyc)", ha="center", va="bottom", fontsize=8.5, color="#1f6feb", fontweight="bold")
axes[1].set_xticks(x)
axes[1].set_xticklabels(["1.5 KiB", "4 KiB"])
axes[1].set_ylabel("单核转发速率 (Mpps)")
axes[1].set_title("B. 转发速率与主机 CPU 开销")
axes[1].set_ylim(0, 46)
axes[1].legend(frameon=False, fontsize=8.5, loc="upper left")

# Panel C: WRR vs FIFO Jain Fairness Index across 8/16/64 flows
flows = [8, 16, 64]
xf = np.arange(len(flows))
fifo_j = [wrr[("fifo", f)]["jain"] for f in flows]
wrr_j = [wrr[("wrr", f)]["jain"] for f in flows]
b1 = axes[2].bar(xf - w/2, fifo_j, w, label="无权重轮询 (FIFO/RR)", color="#8a8f98")
b2 = axes[2].bar(xf + w/2, wrr_j, w, label="NIC 侧 WRR [1,2,4,8]", color="#1f6feb")
for rect, val in zip(b1, fifo_j):
    axes[2].text(rect.get_x() + rect.get_width()/2, val + 0.02, f"{val:.3f}", ha="center", va="bottom", fontsize=8.5)
for rect, val, f in zip(b2, wrr_j, flows):
    mpps = wrr[("wrr", f)]["mpps"]
    axes[2].text(rect.get_x() + rect.get_width()/2, val + 0.02, f"{val:.3f}\n({mpps:.1f}M)", ha="center", va="bottom", fontsize=8.5, color="#1f6feb", fontweight="bold")
axes[2].set_xticks(xf)
axes[2].set_xticklabels([f"{f} 流" for f in flows])
axes[2].set_ylabel("Jain 公平性指数 (越近 1 越公平)")
axes[2].set_title("C. NIC 侧 WRR 调度公平性 (64 B)")
axes[2].set_ylim(0, 1.22)
axes[2].axhline(0.98, color="#d97706", linestyle="--", linewidth=1, label="假设阈值 0.98")
axes[2].legend(frameon=False, fontsize=8, loc="lower right")

fig.suptitle("MRV-324: saturn (cpu40, 2.2 GHz uncore) + CN106 实测 (lost=0, corrupt=0)", fontsize=11, y=0.98)
out = mrvplot.save(fig, "mrv-324-hds-wrr")
print(f"saved {out}")
