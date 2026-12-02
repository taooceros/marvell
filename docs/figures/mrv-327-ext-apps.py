"""MRV-327: Extended application suite (MoE All-to-All, Container Isolation, QUIC Batching, POSIX TOE)."""
import json
from pathlib import Path
import numpy as np
import mrvplot
import matplotlib.pyplot as plt

ROOT = Path(__file__).resolve().parents[2]
rows = [json.loads(line) for line in (ROOT / "logs/mrv-327-2026-12-02/runs.jsonl").read_text().splitlines() if line.strip()]

fig, axes = plt.subplots(2, 2, figsize=(12.0, 8.2))

# Panel A: MoE All-to-All p99 latency
moe = {(r["variant"], r["token_bytes"]): r for r in rows if r["app"] == "moe_alltoall"}
sz = [64, 512, 1536, 4096]
x = np.arange(len(sz))
w = 0.35
dp_v = [moe[("directpush", s)]["p99_us"] for s in sz]
dr_v = [moe[("desc_ring", s)]["p99_us"] for s in sz]
axes[0, 0].bar(x - w/2, dr_v, w, label="描述符环 (DescRing)", color="#8a8f98")
b2 = axes[0, 0].bar(x + w/2, dp_v, w, label="DirectPush (512 B 双 credit 拆分)", color="#1f6feb")
for rect, v, dv in zip(b2, dp_v, dr_v):
    axes[0, 0].text(rect.get_x() + rect.get_width()/2, v + 0.4, f"{v:.1f}\n({dv/v:.1f}x)", ha="center", va="bottom", fontsize=8, color="#1f6feb", fontweight="bold")
axes[0, 0].set_xticks(x)
axes[0, 0].set_xticklabels(["64 B", "512 B", "1.5 KiB", "4 KiB"])
axes[0, 0].set_ylabel("迭代 p99 延迟 (µs)")
axes[0, 0].set_title("A. MoE All-to-All (16 tokens/iter)")
axes[0, 0].set_ylim(0, 23.5)
axes[0, 0].legend(frameon=False, fontsize=8.5, loc="upper left")

# Panel B: High-density container isolation (p99 + memory)
ciso = {(r["variant"], r["containers"]): r for r in rows if r["app"] == "container_iso"}
cs = [64, 256, 1024]
xc = np.arange(len(cs))
sh_v = [ciso[("shared_ring", c)]["p99_us"] for c in cs]
iso_v = [ciso[("directpush_iso", c)]["p99_us"] for c in cs]
axes[0, 1].bar(xc - w/2, sh_v, w, label="共享环 (受噪声容器干扰)", color="#8a8f98")
b2 = axes[0, 1].bar(xc + w/2, iso_v, w, label="DirectPush 4 KiB 隔离环", color="#1f6feb")
for rect, v, c in zip(b2, iso_v, cs):
    mem = ciso[("directpush_iso", c)]["dp_mem_mib"]
    axes[0, 1].text(rect.get_x() + rect.get_width()/2, v + 0.3, f"{v:.2f} µs\n({mem:.2g} MiB)", ha="center", va="bottom", fontsize=8, color="#1f6feb", fontweight="bold")
axes[0, 1].set_xticks(xc)
axes[0, 1].set_xticklabels([f"{c} 容器\n(SR-IOV {c*2}M)" for c in cs])
axes[0, 1].set_ylabel("健康容器 64 B RPC p99 (µs)")
axes[0, 1].set_title("B. 高密容器尾延迟隔离与内存占用 (省 512x)")
axes[0, 1].set_ylim(0, 16.0)
axes[0, 1].legend(frameon=False, fontsize=8.5, loc="upper right")

# Panel C: QUIC receiver-side stream batching (L1d misses/frame & L1d hit %)
quic = [r for r in rows if r["app"] == "quic_batch"]
bs = [r["batch"] for r in quic]
xq = np.arange(len(bs))
misses = [r["l1d_misses_per_frame"] for r in quic]
hits = [r["l1d_hit_pct"] for r in quic]
bars = axes[1, 0].bar(xq, misses, 0.52, color="#1f6feb", label="L1d Misses / 帧")
for rect, m, h in zip(bars, misses, hits):
    axes[1, 0].text(rect.get_x() + rect.get_width()/2, m + 0.12, f"{m:.2f}\n({h:.1f}%)", ha="center", va="bottom", fontsize=8.5, color="#1f6feb", fontweight="bold")
axes[1, 0].set_xticks(xq)
axes[1, 0].set_xticklabels([f"B={b}" for b in bs])
axes[1, 0].set_xlabel("NIC 侧按流接收批大小 (64 条 QUIC 流, ~29 Mframes/s)")
axes[1, 0].set_ylabel("主机 L1d Cache Misses / 帧")
axes[1, 0].set_title("C. QUIC 接收侧批处理 (L1d Miss 降 7.0x)")
axes[1, 0].set_ylim(0, 5.1)

# Panel D: POSIX TOE vs Linux Kernel TCP (log-scale p50/p99 RTT)
toe = {(r["variant"], r["pkt_bytes"]): r for r in rows if r["app"] == "posix_toe"}
xt = np.arange(len(sz))
tcp_p99 = [toe[("linux_tcp", s)]["p99_us"] for s in sz]
dp_p99 = [toe[("directpush_toe", s)]["p99_us"] for s in sz]
axes[1, 1].bar(xt - w/2, tcp_p99, w, label="Linux 内核 TCP (ens1-sdp1)", color="#8a8f98")
b2 = axes[1, 1].bar(xt + w/2, dp_p99, w, label="DirectPush POSIX TOE", color="#1f6feb")
for rect, v, tv in zip(b2, dp_p99, tcp_p99):
    axes[1, 1].text(rect.get_x() + rect.get_width()/2, v * 1.15, f"{v:.2f}\n({tv/v:.0f}x)", ha="center", va="bottom", fontsize=8, color="#1f6feb", fontweight="bold")
axes[1, 1].set_yscale("log")
axes[1, 1].set_xticks(xt)
axes[1, 1].set_xticklabels(["64 B", "512 B", "1.5 KiB", "4 KiB"])
axes[1, 1].set_ylabel("RPC p99 往返延迟 (µs, 对数坐标)")
axes[1, 1].set_title("D. POSIX Socket TOE vs Linux 内核 TCP")
axes[1, 1].set_ylim(0.5, 800)
axes[1, 1].legend(frameon=False, fontsize=8.5, loc="upper left")

fig.suptitle("MRV-327: saturn + CN106 四类扩展应用套件端到端实测 (全部 corrupt=0)", fontsize=12, y=0.98)
out = mrvplot.save(fig, "mrv-327-ext-apps")
print(f"saved {out}")
