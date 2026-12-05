#!/usr/bin/env python3
"""MRV-330 Figure 3a: one-core MOVDIR64B + SFENCE (a fence after every write) on ConnectX-8 vs. the number of
distinct cache lines the sender cycles through, the same sweep as the unfenced MRV-332 `cx8_window` phase
(marvell 237de056), so the fenced case is a line instead of one point at 64 lines.

Host mercury (Xeon Gold 6438M), ConnectX-8 mlx5_0 MEMIC on-chip BAR memory (PCIe Gen5 x16), one thread on cpu0
(NUMA 0), binary /tmp/mrv332_cx8/mrv300_bar_mmio_bench built from testbed/mercury-client/mrv300_bar_mmio_bench.rs
(same binary as MRV-332). Protocol of the MRV-332 cx8_window phase: one invocation per point with --reps 4,
rep 0 discarded as settling, a rep counts only with avg_mhz >= 3850 and verify_errors == 0 (every written line
read back), invocations repeat until n = 3 reps are accepted.

Phases:
    cx8_window_sfence  movdir64b_sfence at 1 .. 2048 lines (plotted).
    cx8_window_ctrl    unfenced movdir64b at 1 / 64 / 2048 lines in the same session (not plotted): checks the
                       host still matches the 2026-12-02 unfenced curve that Figure 3a keeps.

Run from the repo root (writes attempts.jsonl, runs.jsonl and env.json next to this script):
    python3 logs/mrv-330-2026-12-05/run_cx8_sfence_window.py
"""
import json
import subprocess
from datetime import datetime, timezone
from pathlib import Path

OUT = Path(__file__).resolve().parent
SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "mercury"]
BENCH = "/tmp/mrv332_cx8/mrv300_bar_mmio_bench"
DEV = "mlx5_0"
LINES = [1, 2, 4, 8, 16, 32, 64, 256, 2048]
PHASES = (("cx8_window_sfence", "movdir64b_sfence", LINES),
          ("cx8_window_ctrl", "movdir64b", [1, 64, 2048]))
N = 3
REPS = 4
MIN_MHZ = 3850.0
MAX_INVOCATIONS = 5


def utc_now():
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def remote(cmd):
    return subprocess.run(SSH + [cmd], check=True, capture_output=True, text=True).stdout


def env():
    sh = ("hostname; uname -r; lscpu | sed -n 's/^Model name: *//p'; "
          "cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor "
          "/sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference "
          "/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq /sys/devices/system/cpu/intel_pstate/no_turbo; "
          f"d=/sys/class/infiniband/{DEV}/device; basename $(readlink -f $d); cat $d/current_link_speed "
          f"$d/current_link_width $d/numa_node; sha256sum {BENCH} | cut -d' ' -f1; uptime")
    keys = ("hostname", "kernel", "cpu", "governor", "epp", "max_khz", "no_turbo", "pci", "link_speed",
            "link_width", "dev_numa", "bench_sha256", "uptime")
    vals = remote(sh).strip().splitlines()
    assert len(vals) == len(keys), vals
    return {"ts_utc": utc_now(), "dev": DEV, "bench": BENCH, **dict(zip(keys, vals))}


def main():
    (OUT / "env.json").write_text(json.dumps(env(), indent=1) + "\n")
    attempts, runs = [], []
    for phase, method, lines_list in PHASES:
        for lines in lines_list:
            accepted = 0
            for inv in range(MAX_INVOCATIONS):
                if accepted >= N:
                    break
                ts = utc_now()
                out = remote(f"{BENCH} --dev {DEV} --method {method} --threads 1 --numa 0 "
                             f"--lines-per-thread {lines} --reps {REPS} --tag mrv330_{phase}")
                for attempt, line in enumerate(l for l in out.splitlines() if l.startswith("{")):
                    r = json.loads(line)
                    if r["rep"] == 0:
                        reason = "settling rep 0 discarded"
                    elif r["verify_errors"]:
                        reason = f"verify_errors={r['verify_errors']}"
                    elif r["avg_mhz"] < MIN_MHZ:
                        reason = f"avg_mhz={r['avg_mhz']}"
                    elif accepted >= N:
                        reason = f"n={N} already reached (top-up rule)"
                    else:
                        reason = ""
                    ok = not reason
                    accepted += ok
                    rec = {"ts_utc": ts, "phase": phase, "arm": method, "invocation": inv, "attempt": attempt,
                           "accepted": ok, "reject_reason": reason, "host": "mercury", "link": "Gen5 x16",
                           "msg_bytes": 64, **r}
                    attempts.append(rec)
                    if ok:
                        runs.append(rec)
                    print(f"{phase} {method} lines={lines} inv={inv} rep={r['rep']} {r['gbps']:.2f} Gbps "
                          f"{r['avg_mhz']:.0f} MHz verify={r['verify_errors']} {'ok' if ok else reason}",
                          flush=True)
            assert accepted >= N, (phase, lines, accepted)
    (OUT / "attempts.jsonl").write_text("".join(json.dumps(r) + "\n" for r in attempts))
    (OUT / "runs.jsonl").write_text("".join(json.dumps(r) + "\n" for r in runs))


if __name__ == "__main__":
    main()
