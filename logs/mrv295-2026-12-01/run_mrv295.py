#!/usr/bin/env python3
"""MRV-295 experiment driver (v2: card-de-bottlenecked 4C u4 MLP=4 polling + 256 DMA inflight)."""

import json
import subprocess
import time
from pathlib import Path

BIN = "/home/hongtao/dev/marvell-mrv295/testbed/target/release/mrv295_host"
OUT_DIR = Path("/home/hongtao/dev/marvell-mrv295/logs/mrv295-2026-12-01")
OUT_JSONL = OUT_DIR / "runs_v2.jsonl"


def odd_slots(target_bytes: int, msg_bytes: int, cores: int = 4) -> int:
    s = max(9, target_bytes // (cores * msg_bytes))
    if s % 2 == 0:
        s -= 1
    return max(9, s)


def run_one(tag: str, rep: int, mode: str, work_mode: str, msg_bytes: int,
            card_cores: int = 4, pool_slots: int = 255, use_sfence: bool = False,
            warmup_ms: int = 200, duration_ms: int = 600) -> dict:
    cmd = [
        BIN,
        "--tag", tag,
        "--rep", str(rep),
        "--mode", mode,
        "--work-mode", work_mode,
        "--msg-bytes", str(msg_bytes),
        "--card-cores", str(card_cores),
        "--pool-slots-per-core", str(pool_slots),
        "--warmup-ms", str(warmup_ms),
        "--duration-ms", str(duration_ms),
    ]
    if use_sfence:
        cmd.append("--use-sfence")

    p = subprocess.run(cmd, capture_output=True, text=True, check=True)
    line = [l for l in p.stdout.splitlines() if l.startswith("{")][-1]
    rec = json.loads(line)

    bad = rec["card"]["bad"]
    torn = rec["card"]["torn"]
    stale = rec["card"]["dma_stale"]
    lost = rec["host_lost"]
    hbad = rec["host_bad_replies"]
    hpmu = rec["host_pmu_min_pct"]
    cpmu = rec["card"]["pmu"].get("min_running_pct", 0.0)
    if bad != 0 or torn != 0 or lost != 0 or hbad != 0 or stale != 0:
        print(f"  [WARN] integrity: {tag} {mode} {msg_bytes}B rep={rep} bad={bad} torn={torn} stale={stale} lost={lost}", flush=True)
    if hpmu < 99.9 or cpmu < 99.9:
        print(f"  [WARN] pmu: {tag} {mode} {msg_bytes}B rep={rep} hpmu={hpmu:.1f}% cpmu={cpmu:.1f}%", flush=True)
    return rec


def main():
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    if OUT_JSONL.exists():
        OUT_JSONL.unlink()

    t0 = time.time()
    total = 0

    with OUT_JSONL.open("w") as f:
        # Sweep 1: Fine-grained packet-size crossover (oneway, L2-hot pool, n=3 interleaved)
        sizes_ow = [64, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048, 4096]
        modes = ["push-gen", "dma-write", "push-mem", "dma-zerocopy"]
        print("=== Sweep 1: Oneway packet-size crossover (4 modes x 11 sizes x 3 reps) ===", flush=True)
        for rep in range(3):
            for sz in sizes_ow:
                ps_l2 = 255 if sz <= 1024 else 127
                for mode in modes:
                    rec = run_one("sweep_oneway_l2", rep, mode, "oneway", sz,
                                  card_cores=4, pool_slots=ps_l2, warmup_ms=200, duration_ms=600)
                    f.write(json.dumps(rec) + "\n")
                    f.flush()
                    total += 1
            print(f"  Sweep 1 rep {rep} done ({total} runs, {time.time()-t0:.1f}s)", flush=True)

        # Sweep 2: W=1 closed-loop latency crossover (n=3 interleaved)
        sizes_cl = [64, 128, 256, 512, 1024, 2048, 4096]
        print("=== Sweep 2: Closed W=1 latency crossover (4 modes x 7 sizes x 3 reps) ===", flush=True)
        for rep in range(3):
            for sz in sizes_cl:
                for mode in modes:
                    rec = run_one("sweep_closed_w1", rep, mode, "closed", sz,
                                  card_cores=1, pool_slots=127, warmup_ms=100, duration_ms=350)
                    f.write(json.dumps(rec) + "\n")
                    f.flush()
                    total += 1
            print(f"  Sweep 2 rep {rep} done ({total} runs, {time.time()-t0:.1f}s)", flush=True)

        # Sweep 3: Cache-residency ablation (LLC 16 MiB vs DRAM 96 MiB)
        print("=== Sweep 3: Host pool residency ablation (LLC 16MiB vs DRAM 96MiB) ===", flush=True)
        for rep in range(3):
            for sz in [256, 1024, 4096]:
                for tier, target_mb in [("pool_llc16m", 16), ("pool_dram96m", 96)]:
                    ps = odd_slots(target_mb * 1024 * 1024, sz, 4)
                    for mode in ["dma-write", "dma-zerocopy", "push-mem"]:
                        rec = run_one(tier, rep, mode, "oneway", sz,
                                      card_cores=4, pool_slots=ps, warmup_ms=200, duration_ms=600)
                        f.write(json.dumps(rec) + "\n")
                        f.flush()
                        total += 1
            print(f"  Sweep 3 rep {rep} done ({total} runs, {time.time()-t0:.1f}s)", flush=True)

        # Sweep 4: SFENCE control (per-packet SFENCE vs fence-free)
        print("=== Sweep 4: SFENCE control (2 modes x 4 sizes x 2 reps) ===", flush=True)
        for rep in range(2):
            for sz in [64, 256, 1024, 4096]:
                ps_l2 = 255 if sz <= 1024 else 127
                for mode in ["push-gen", "dma-write"]:
                    rec = run_one("sfence_ctrl", rep, mode, "oneway", sz,
                                  card_cores=4, pool_slots=ps_l2, use_sfence=True,
                                  warmup_ms=200, duration_ms=500)
                    f.write(json.dumps(rec) + "\n")
                    f.flush()
                    total += 1
            print(f"  Sweep 4 rep {rep} done ({total} runs, {time.time()-t0:.1f}s)", flush=True)

    print(f"ALL DONE: {total} runs in {time.time()-t0:.1f}s -> {OUT_JSONL}", flush=True)


if __name__ == "__main__":
    main()
