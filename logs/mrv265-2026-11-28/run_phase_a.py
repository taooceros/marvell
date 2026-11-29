#!/usr/bin/env python3
"""MRV-265 Phase A (Step 0): NIX0 single-SQ hardware ceiling & native RVU_SSO probe.
Runs n=3 interleaved repetitions with unbiased mercury ethtool -S PHY counters + CN106 PMU.
"""

import json
import pathlib
import shlex
import socket
import subprocess
import sys
import time
from datetime import datetime, timezone

OUT_DIR = pathlib.Path("/home/hongtao/dev/marvell-mrv265/logs/mrv265-2026-11-28")
OUT_DIR.mkdir(parents=True, exist_ok=True)
NIX_RUNS = OUT_DIR / "phase_a_nix.jsonl"
SSO_RUNS = OUT_DIR / "phase_a_sso.jsonl"

CARD_SSH = ["ssh", "-o", "BatchMode=yes", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "mercury"]
CARD_BIN = "/root/bench/mrv265_nix_card"

REPS = 3
WARMUP_S = 0.4
MEAS_S = 1.0

MERC_AGENT_PY = r"""
import json, subprocess, sys, time
KEYS = ("rx_packets_phy", "rx_bytes_phy", "rx_crc_errors_phy", "rx_discards_phy", "tx_global_pause", "rx_global_pause")
def snap():
    out = subprocess.check_output(["ethtool", "-S", "ens6f1np1"], text=True)
    t = time.monotonic()
    d = {"t_mono": t}
    for line in out.splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            ks = k.strip()
            if ks in KEYS:
                d[ks] = int(v.strip())
    return d
sys.stdout.write(json.dumps({"ready": True}) + "\n")
sys.stdout.flush()
for line in sys.stdin:
    c = line.strip()
    if c == "SNAP":
        sys.stdout.write(json.dumps(snap()) + "\n")
        sys.stdout.flush()
    elif c == "QUIT":
        break
"""


def sh(cmd, check=True, timeout=60):
    r = subprocess.run(cmd, check=False, text=True, capture_output=True, timeout=timeout)
    if check and r.returncode != 0:
        raise RuntimeError(f"CMD FAILED ({r.returncode}): {cmd}\nSTDOUT:\n{r.stdout}\nSTDERR:\n{r.stderr}")
    return r


def ssh_card(script, check=True, timeout=60):
    return sh(CARD_SSH + [script], check=check, timeout=timeout)


class MercAgent:
    def __init__(self):
        self.p = subprocess.Popen(
            MERC_SSH + ["python3 -u -c " + shlex.quote(MERC_AGENT_PY)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        info = json.loads(self.p.stdout.readline().strip())
        assert info.get("ready")

    def snap(self):
        self.p.stdin.write("SNAP\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline().strip())

    def close(self):
        try:
            self.p.stdin.write("QUIT\n")
            self.p.stdin.flush()
            self.p.wait(timeout=5)
        except Exception:
            self.p.kill()


def tcp_cmd(host, port, cmd, timeout=5.0):
    with socket.create_connection((host, port), timeout=timeout) as s:
        s.settimeout(timeout)
        s.sendall((cmd + "\n").encode())
        buf = b""
        while not buf.endswith(b"\n"):
            c = s.recv(4096)
            if not c:
                break
            buf += c
        return json.loads(buf.decode().strip())


def phy_delta(a, b):
    dt = max(b["t_mono"] - a["t_mono"], 1e-9)
    pkts = b["rx_packets_phy"] - a["rx_packets_phy"]
    by = b["rx_bytes_phy"] - a["rx_bytes_phy"]
    return {
        "dt_s": dt,
        "rx_pkts": pkts,
        "rx_bytes": by,
        "avg_l2_bytes": (by / pkts) if pkts > 0 else 0.0,
        "rx_mpps": pkts / dt / 1e6,
        "l2_gbps": (by * 8.0) / dt / 1e9,
        "wire_gbps": ((by + pkts * 20) * 8.0) / dt / 1e9,
        "crc_err": b.get("rx_crc_errors_phy", 0) - a.get("rx_crc_errors_phy", 0),
        "discards": b.get("rx_discards_phy", 0) - a.get("rx_discards_phy", 0),
        "tx_pause": b.get("tx_global_pause", 0) - a.get("tx_global_pause", 0),
    }


NIX_CONFIGS = [
    ("sq1_stock_1c_64b",      "sq1-stock",         1, 64,   32, 4096, 1448),
    ("sq1_scalar_1c_64b",     "sq1-scalar-steorl", 1, 64,   32, 4096, 1448),
    ("sq1_vec4_1c_64b",       "sq1-vec4-steorl",   1, 64,   32, 4096, 1448),
    ("sq1_mt_ticket_2c_64b",  "sq1-mt-ticket",     2, 64,   32, 4096, 1448),
    ("sq1_mt_ticket_4c_64b",  "sq1-mt-ticket",     4, 64,   32, 4096, 1448),
    ("sq1_sg2_zc_1c_64b",     "sq1-sg2-zc",        1, 64,   32, 4096, 1448),
    ("sq1_sg2_zc_1c_256b",    "sq1-sg2-zc",        1, 256,  32, 4096, 1448),
    ("sq4_sg2_zc_4c_64b",     "sq4-sg2-zc",        4, 64,   32, 4096, 1448),
    ("sq1_lso_1c_64b",        "sq1-lso",           1, 64,   32, 4096, 64),
    ("sq1_lso_1c_1448b",      "sq1-lso",           1, 64,   32, 4096, 1448),
    ("sq4_rlimit_4c_64b",     "sq4-rlimit",        4, 64,   32, 4096, 1448),
]

SSO_CONFIGS = [
    ("sso_k1_f1_b1",   1,  1,  1),
    ("sso_k4_f1_b1",   4,  1,  1),
    ("sso_k4_f16_b1",  4, 16,  1),
    ("sso_k4_f1_b16",  4,  1, 16),
    ("sso_k8_f16_b16", 8, 16, 16),
]


def run_nix_one(merc, name, mode, cores, pkt_bytes, tbatch, lso_pay, tso_mss, rep):
    ssh_card("tmux kill-session -t m265nix 2>/dev/null || true; for _ in $(seq 1 20); do pgrep -x mrv265_nix_card >/dev/null || break; sleep 0.1; done; pkill -9 -x mrv265_nix_card 2>/dev/null || true; rm -f /dev/hugepages/m265nix* /var/run/dpdk/m265nix/config /tmp/m265nix.log")
    cmd = (
        f"{CARD_BIN} -l 2-{2+cores} -a 0002:02:00.0 --file-prefix=m265nix -- "
        f"--mode {mode} --cores {cores} --pkt-bytes {pkt_bytes} "
        f"--ticket-batch {tbatch} --lso-payload {lso_pay} --tso-segsz {tso_mss} --rpc 10.10.0.2:7528"
    )
    r = ssh_card(
        f'tmux new-session -d -s m265nix "{cmd} > /tmp/m265nix.log 2>&1"; '
        f'for i in $(seq 1 60); do grep -q "MRV265_NIX READY" /tmp/m265nix.log && break; sleep 0.15; done; '
        f'grep "MRV265_NIX READY" /tmp/m265nix.log',
        check=False,
    )
    if r.returncode != 0:
        raise RuntimeError(f"start {name} failed:\n" + ssh_card("cat /tmp/m265nix.log", check=False).stdout)
    try:
        time.sleep(WARMUP_S)
        tcp_cmd("10.10.0.2", 7528, "SNAP_START")
        m0 = merc.snap()
        time.sleep(MEAS_S)
        m1 = merc.snap()
        card = tcp_cmd("10.10.0.2", 7528, "SNAP_END")
        tcp_cmd("10.10.0.2", 7528, "QUIT")
    finally:
        ssh_card("for _ in $(seq 1 25); do pgrep -x mrv265_nix_card >/dev/null || break; sleep 0.1; done; tmux kill-session -t m265nix 2>/dev/null || true; pkill -9 -x mrv265_nix_card 2>/dev/null || true; rm -f /dev/hugepages/m265nix*", check=False)

    phy = phy_delta(m0, m1)
    verified = (
        card.get("eth_oerrors", 1) == 0
        and card.get("ooo_errors", 1) == 0
        and card["pmu"]["min_running_pct"] >= 99.9
        and phy["rx_pkts"] > 0
        and phy["tx_pause"] == 0
    )
    rec = {
        "ts": datetime.now(timezone.utc).isoformat(),
        "config": name,
        "rep": rep,
        "mode": mode,
        "cores": cores,
        "pkt_bytes": pkt_bytes,
        "tso_segsz": tso_mss if mode == "sq1-lso" else 0,
        "verified": verified,
        "card": card,
        "mercury": phy,
    }
    return rec


def run_sso_one(name, cores, flows, batch, rep):
    ssh_card("rm -f /dev/hugepages/m265sso*")
    cmd = (
        f"timeout 15 {CARD_BIN} -l 2-{2+cores} -a 0002:07:00.0 --file-prefix=m265sso -- "
        f"--mode sso-probe --cores {cores} --sso-flows {flows} --sso-batch {batch} --duration-ms 800"
    )
    r = ssh_card(cmd)
    probe = None
    for line in r.stdout.splitlines():
        if line.startswith("MRV265_SSO_PROBE "):
            probe = json.loads(line[len("MRV265_SSO_PROBE "):])
    if probe is None:
        raise RuntimeError(f"missing MRV265_SSO_PROBE for {name}:\n{r.stdout}\n{r.stderr}")
    verified = (
        probe["order_stress"]["ooo_errors"] == 0
        and probe["throughput"]["ooo_errors"] == 0
        and probe["throughput"]["pmu"]["min_running_pct"] >= 99.9
    )
    return {
        "ts": datetime.now(timezone.utc).isoformat(),
        "config": name,
        "rep": rep,
        "verified": verified,
        "probe": probe,
    }


def main():
    merc = MercAgent()
    NIX_RUNS.write_text("")
    SSO_RUNS.write_text("")
    try:
        print("=== Running Phase A NIX0 Single-SQ Ceiling (11 configs x 3 reps interleaved) ===", flush=True)
        for rep in range(REPS):
            for cfg in NIX_CONFIGS:
                rec = run_nix_one(merc, *cfg, rep)
                with NIX_RUNS.open("a") as f:
                    f.write(json.dumps(rec) + "\n")
                m = rec["mercury"]
                c = rec["card"]
                print(
                    f"[rep {rep}] {cfg[0]:22s} | merc={m['rx_mpps']:6.2f} Mpps ({m['l2_gbps']:5.2f} Gbps L2, avg={m['avg_l2_bytes']:6.1f}B) "
                    f"| card={c['eth_mpps']:6.2f} Mpps | ooo={c['ooo_errors']} | occ={c['pmu']['tad_req_occ']/1e6:6.1f}M | ok={rec['verified']}",
                    flush=True,
                )
        print("=== Running Phase A RVU_SSO Silicon Probe (5 configs x 3 reps interleaved) ===", flush=True)
        for rep in range(REPS):
            for cfg in SSO_CONFIGS:
                rec = run_sso_one(*cfg, rep)
                with SSO_RUNS.open("a") as f:
                    f.write(json.dumps(rec) + "\n")
                p = rec["probe"]
                print(
                    f"[rep {rep}] {cfg[0]:16s} | w1={p['w1_rtt_ns']:5.1f}ns "
                    f"| stress={p['order_stress']['ev_mps']:5.2f}M/s (hw={p['order_stress']['avg_head_wait_ns']:5.1f}ns ooo={p['order_stress']['ooo_errors']}) "
                    f"| tp={p['throughput']['ev_mps']:5.2f}M ev/s ({p['throughput']['pkt_mpps']:5.2f} Mpps) | ok={rec['verified']}",
                    flush=True,
                )
    finally:
        merc.close()


if __name__ == "__main__":
    main()
