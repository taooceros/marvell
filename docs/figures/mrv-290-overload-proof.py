"""MRV-290 Figure 2: Zero-W true overload torture proof (Group 3a/3b/3c)."""
import json
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

from mrvplot import save

ROOT = Path(__file__).resolve().parents[2]
SUMMARY = json.loads((ROOT / "logs/mrv290-2026-11-30/summary.json").read_text())
CONFIGS = SUMMARY["configs"]


def by_group(g):
    for c in CONFIGS:
        if c["group"] == g:
            return c
    raise KeyError(g)


g3a_off = by_group("G3a_rx_off")
g3a_on = by_group("G3a_rx_on")
g3b_off = by_group("G3b_tx_off")
g3b_on = by_group("G3b_tx")
g3c_on = by_group("G3c_bidir")

fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.6, 4.8), gridspec_kw={"width_ratios": [1.0, 1.1]})

C_OK = "#2563eb"
C_DROP = "#94a3b8"
C_ERR = "#dc2626"

# ── Panel (a): Group 3a RX Overload (99.1 Mpps txonly vs slow host) ──────────
x1 = np.arange(2)
w1 = 0.44

host_rx_m = [g3a_off["host_rx_rpcs_med"] / 1e6, g3a_on["host_rx_rpcs_med"] / 1e6]
credit_drop_m = [g3a_off["card_rx_credit_drops_med"] / 1e6, g3a_on["card_rx_credit_drops_med"] / 1e6]
ovw_m = [g3a_off["total_errors_or_overwrites_med"] / 1e6, g3a_on["total_errors_or_overwrites_med"] / 1e6]

ax1.bar(x1, host_rx_m, width=w1, color=C_OK, label="主机安全接收 (host_rx)")
ax1.bar(x1, credit_drop_m, width=w1, bottom=host_rx_m, color=C_DROP, label="卡侧信用尾丢弃 (NPA 回收, 0 imiss)")
ax1.bar(x1, ovw_m, width=w1, bottom=[h + d for h, d in zip(host_rx_m, credit_drop_m)],
        color=C_ERR, label="rx_zone 环绕覆盖 / 错包")

ax1.set_ylim(0, 134)
ax1.set_xlim(-0.55, 1.55)
ax1.set_xticks(x1)
ax1.set_xticklabels(["credit = off\n(对照组)", "credit = on@64\n(开启双向反压)"], fontsize=10.5)
ax1.set_ylabel("1 s 累计包数 / 事件数 (百万, M)", fontsize=10.5)
ax1.set_title("(a) Group 3a: 无 W 慢主机 RX 洪泛（99.1 Mpps txonly）", fontsize=11.3, fontweight="bold", pad=10)

ax1.annotate(
    f"覆盖/错包: {ovw_m[0]:.2f}M\n(ring 绕回灾难性损坏)",
    xy=(0, host_rx_m[0] + ovw_m[0]),
    xytext=(0.0, 56),
    ha="center",
    fontsize=9.0,
    fontweight="bold",
    color="#991b1b",
    bbox=dict(boxstyle="round,pad=0.28", fc="#fef2f2", ec="#fca5a5", lw=0.9),
    arrowprops=dict(arrowstyle="->", color=C_ERR, lw=1.0),
)
ax1.annotate(
    f"0 覆盖 · 0 撕裂 · 0 imiss\n{host_rx_m[1]:.2f}M + {credit_drop_m[1]:.2f}M = {host_rx_m[1]+credit_drop_m[1]:.2f}M\n(eth_rx = {g3a_on['eth_rx_pkts_med']/1e6:.2f}M, 100% 守恒)",
    xy=(1, host_rx_m[1] + credit_drop_m[1]),
    xytext=(1.0, 108.5),
    ha="center",
    fontsize=8.4,
    fontweight="bold",
    color="#1e3a8a",
    bbox=dict(boxstyle="round,pad=0.26", fc="#eff6ff", ec="#93c5fd", lw=0.9),
    arrowprops=dict(arrowstyle="->", color=C_OK, lw=0.9),
)
ax1.legend(loc="upper left", fontsize=8.2, frameon=True, framealpha=0.95)

# ── Panel (b): Group 3b/3c Small-Ring 4x-6x Overload (split_1_1) ─────────────
x2 = np.arange(3)
w2 = 0.48
mrps_3bc = [g3b_off["mrps_med"], g3b_on["mrps_med"], g3c_on["mrps_med"]]
colors_3bc = [C_ERR, C_OK, "#1d4ed8"]

bars2 = ax2.bar(x2, mrps_3bc, width=w2, color=colors_3bc)
ax2.set_ylim(0, 66)
ax2.set_xticks(x2)
ax2.set_xticklabels([
    "G3b off\nW=2048\n(4× BAR4=512)",
    "G3b on@64\nW=2048\n(4× BAR4=512)",
    "G3c on@64\nW=3072\n(6× 双512环)",
], fontsize=9.8)
ax2.set_ylabel("端到端校验通过吞吐 (Mpps)", fontsize=10.5)
ax2.set_title("(b) Group 3b/3c: 极小环 4×–6× 过载零覆盖（split_1_1）", fontsize=11.3, fontweight="bold", pad=10)

ax2.text(
    0, 3.0,
    f"0.00 Mpps\n100% 丢失\n(lost = {int(g3b_off['total_errors_or_overwrites_med'])})",
    ha="center", va="bottom",
    fontsize=9.2, fontweight="bold", color="#991b1b",
    bbox=dict(boxstyle="round,pad=0.3", fc="#fef2f2", ec="#fca5a5", lw=0.9),
)

for bar, cfg, extra in [
    (bars2[1], g3b_on, f"TX停顿 {g3b_on['host_tx_credit_stalls_med']/1e6:.1f}M\n0 错包 · 0 丢包"),
    (bars2[2], g3c_on, f"TX停顿 {g3c_on['host_tx_credit_stalls_med']/1e6:.1f}M\nRX停顿 {g3c_on['fc_rx_stalls_med']/1e6:.2f}M\n0 错包 · 0 丢包"),
]:
    y = bar.get_height()
    ax2.text(
        bar.get_x() + bar.get_width() / 2,
        y + 1.4,
        f"{y:.2f} Mpps\n(p50={cfg['p50_us_med']:.1f} µs)",
        ha="center", va="bottom",
        fontsize=9.3, fontweight="bold", color="#1e3a8a",
    )
    ax2.text(
        bar.get_x() + bar.get_width() / 2,
        y * 0.48,
        extra,
        ha="center", va="center",
        fontsize=8.6, fontweight="bold", color="white",
    )

out = save(fig, "mrv-290-overload-proof")
print(f"Saved {out}")
