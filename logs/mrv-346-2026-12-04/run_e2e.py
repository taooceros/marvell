#!/usr/bin/env python3
"""Orchestrator for MRV-346 Real 100GbE End-to-End (mercury CX-5 <-> CN106 NIX0 <-> saturn Host)
Loom hierarchical scheduler + PushIO per-tenant credit backpressure benchmark.
"""
import json
import subprocess
import sys
import time
from pathlib import Path

WS = Path("/home/hongtao/dev/marvell-mrv346-e2e")
HOST_BIN = WS / "testbed/target/release/mrv346_e2e_host"
OUT_JSONL = WS / "logs/mrv-346-2026-12-04/runs_e2e_100g.jsonl"

SCENARIOS = [
    # (name, mode, be_cap_kpps, rl3_kpps, t3_consumer, tx_threads, target_bulk_mpps)
    ("e2e_unloaded", "unloaded", 0, 0, "fast", 0, 0.0),
    ("e2e_flat_fifo", "flat_fifo", 32000, 0, "fast", 6, 72.0),
    ("e2e_loom_sp_wrr", "loom_per_tenant", 32000, 0, "fast", 6, 72.0),
    ("e2e_loom_full_rl4", "loom_per_tenant", 32000, 4000, "fast", 6, 72.0),
    ("e2e_loom_uncapped_rl4", "loom_per_tenant", 0, 4000, "fast", 6, 72.0),
    ("e2e_shared_bp_slow_t3", "loom_shared_bp", 32000, 4000, "slow:1000", 6, 72.0),
    ("e2e_loom_bp_slow_t3", "loom_per_tenant", 32000, 4000, "slow:1000", 6, 72.0),
    ("e2e_shared_bp_stall_t3", "loom_shared_bp", 32000, 4000, "stall", 6, 72.0),
    ("e2e_loom_bp_stall_t3", "loom_per_tenant", 32000, 4000, "stall", 6, 72.0),
]


def mercury_ethtool_counters():
    out = subprocess.check_output(
        ["ssh", "mercury", "ethtool -S ens6f1np1 | grep -E 'rx_crc_errors_phy|rx_discards_phy'"],
        text=True,
    )
    res = {}
    for line in out.splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            res[k.strip()] = int(v.strip())
    return res


def run_one(sc, is_last: bool):
    name, mode, be_cap, rl3, t3_cons, tx_thr, target_mpps = sc
    c0 = mercury_ethtool_counters()

    host_cmd = [
        str(HOST_BIN),
        "--card", "10.10.0.2",
        "--scenario", name,
        "--mode", mode,
        "--be-cap-kpps", str(be_cap),
        "--rl3-kpps", str(rl3),
        "--batch", "8",
        "--t3-consumer", t3_cons,
        "--warmup-s", "0.8",
        "--duration-s", "1.8",
    ]
    if is_last:
        host_cmd.append("--quit-card")

    host_proc = subprocess.Popen(
        host_cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    # Wait for host to signal E2E_HOST_READY on stderr
    ready = False
    t_wait = time.time()
    while time.time() - t_wait < 15.0:
        line = host_proc.stderr.readline()
        if not line:
            break
        if "E2E_HOST_READY" in line:
            ready = True
            break
    if not ready:
        err = host_proc.stderr.read()
        host_proc.kill()
        raise RuntimeError(f"{name}: host did not become ready:\n{err}")

    # Launch mercury client slightly overlapping host warmup/measurement
    merc_cmd = [
        "ssh", "mercury",
        f"/home/hongtao/.local/bin/mrv-raw-client --dev mlx5_2 "
        f"--tx-threads {tx_thr} --warmup-s 0.5 --duration-s 1.5 "
        f"--target-bulk-mpps {target_mpps:.1f}",
    ]
    merc_out = subprocess.check_output(merc_cmd, text=True)
    host_out, host_err = host_proc.communicate(timeout=20)
    if host_proc.returncode != 0:
        raise RuntimeError(f"{name}: host exited {host_proc.returncode}:\n{host_err}")

    c1 = mercury_ethtool_counters()
    crc_delta = c1.get("rx_crc_errors_phy", 0) - c0.get("rx_crc_errors_phy", 0)
    disc_delta = c1.get("rx_discards_phy", 0) - c0.get("rx_discards_phy", 0)

    host_json = None
    for line in host_out.splitlines():
        if line.strip().startswith("{"):
            host_json = json.loads(line)
    merc_json = None
    for line in merc_out.splitlines():
        if line.strip().startswith("{"):
            merc_json = json.loads(line)
    if not host_json or not merc_json:
        raise RuntimeError(f"{name}: missing json\nhost={host_out}\nmerc={merc_out}")

    merged = {
        "kind": "e2e_run",
        "scenario": name,
        "mode": mode,
        "cores": host_json["cores"],
        "batch": host_json["batch"],
        "be_cap_kpps": be_cap,
        "rl3_kpps": rl3,
        "t3_consumer": t3_cons,
        "tx_threads": tx_thr,
        "bulk_offered_mpps": merc_json["bulk_tx_total_mpps"],
        "bulk_offered_per_tenant": [
            merc_json["bulk_tx_t1_mpps"],
            merc_json["bulk_tx_t2_mpps"],
            merc_json["bulk_tx_t3_mpps"],
        ],
        "total_mpps": host_json["total_mpps"],
        "t0_mpps": host_json["t0_mpps"],
        "t1_mpps": host_json["t1_mpps"],
        "t2_mpps": host_json["t2_mpps"],
        "t3_mpps": host_json["t3_mpps"],
        "t1_t2_ratio": host_json["t1_t2_ratio"],
        "t0_e2e_tx": merc_json["t0_tx"],
        "t0_e2e_rx": merc_json["t0_rx"],
        "t0_e2e_timeouts": merc_json["t0_timeouts"],
        "t0_e2e_bad": merc_json["t0_bad"],
        "t0_p50_us": merc_json["t0_p50_us"],
        "t0_p99_us": merc_json["t0_p99_us"],
        "t0_p999_us": merc_json["t0_p999_us"],
        "eth_rx_pkts": host_json["eth_rx_pkts"],
        "eth_tx_pkts": host_json["eth_tx_pkts"],
        "eth_imissed": host_json["eth_imissed"],
        "eth_ierrors": host_json["eth_ierrors"],
        "eth_oerrors": host_json["eth_oerrors"],
        "nic_q_drop": host_json["nic_q_drop"],
        "card_sent": host_json["card_sent"],
        "total_rx": host_json["total_rx"],
        "t3_buffered_at_stop": host_json["t3_buffered_at_stop"],
        "lost": host_json["lost"],
        "bad": host_json["bad"],
        "torn": host_json["torn"],
        "bar4_tear_retries": host_json["bar4_tear_retries"],
        "mercury_rx_crc_delta": crc_delta,
        "mercury_rx_discards_delta": disc_delta,
    }
    return merged


def main():
    OUT_JSONL.parent.mkdir(parents=True, exist_ok=True)
    results = []
    for idx, sc in enumerate(SCENARIOS):
        is_last = idx == len(SCENARIOS) - 1
        rec = run_one(sc, is_last)
        # Retry once if physical lane-3 CRC bitflip occurred on mercury (NUANCES.md)
        if rec["mercury_rx_crc_delta"] > 0 and not is_last:
            print(f"RETRY {sc[0]} due to mercury rx_crc_errors_phy_delta={rec['mercury_rx_crc_delta']}", file=sys.stderr)
            rec = run_one(sc, is_last)
        line = json.dumps(rec)
        print(line, flush=True)
        results.append(line)
        time.sleep(0.3)

    OUT_JSONL.write_text("\n".join(results) + "\n")
    print(f"Wrote {len(results)} E2E runs to {OUT_JSONL}", file=sys.stderr)


if __name__ == "__main__":
    main()
