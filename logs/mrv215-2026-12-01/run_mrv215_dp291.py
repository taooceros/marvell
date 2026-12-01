#!/usr/bin/env python3
"""MRV-215 Follow-up: Latest MRV-291 DirectPush (raw-Ethernet, 1x64B MOVDIR64B,
zero-SFENCE, zero-ICRC, S3d-compact + NpaLmtFreer) vs same-stack DPDK SDP (sdp_1)
on unmodified Memcached 1.6.45 (`get8` / `get128`, `Zipf` + `Uniform`, `H=1`).

Reuses `logs/mrv291-2026-11-30/run_mrv291.py` Runner/verify/restore directly.
"""
import json
import pathlib
import statistics
import sys
import time

REPO = pathlib.Path("/home/hongtao/dev/marvell")
sys.path.insert(0, str(REPO / "logs" / "mrv291-2026-11-30"))
import run_mrv291 as m291  # noqa: E402

OUT_DIR = REPO / "logs" / "mrv215-2026-12-01"
RUNS_PATH = OUT_DIR / "dp291_runs.jsonl"
ENV_PATH = OUT_DIR / "dp291_env.json"


def build_specs():
    specs = []
    # 1. Closed-loop saturation (W=64 matching MRV-206/215, W=512 max-batching)
    for wl in ("get8", "get128"):
        for dist in ("zipf", "uniform"):
            for win in (64, 512):
                for topo, bc in (("sdp_1", "off"), ("split_1_1", "on")):
                    specs.append({
                        "group": "sat", "app": "mc", "workload": wl, "dist": dist,
                        "topo": topo, "H": 1, "T": 4, "W": win, "bidir_credit": bc,
                        "rate_krps": 0.0, "dur": 1.5, "warmup": 0.45,
                    })
    # 2. Low-concurrency RTT (W=1 and W=4) on zipf
    for wl in ("get8", "get128"):
        for win, thr in ((1, 1), (4, 4)):
            for topo, bc in (("sdp_1", "off"), ("split_1_1", "on")):
                specs.append({
                    "group": "loww", "app": "mc", "workload": wl, "dist": "zipf",
                    "topo": topo, "H": 1, "T": thr, "W": win, "bidir_credit": bc,
                    "rate_krps": 0.0, "dur": 1.5, "warmup": 0.45,
                })
    # 3. Open-loop Poisson latency-throughput curve on get8 zipf (H=1)
    for rk in (500.0, 1000.0, 2000.0, 3000.0, 4000.0, 4500.0):
        for topo, bc in (("sdp_1", "off"), ("split_1_1", "on")):
            if topo == "sdp_1" and rk > 4000.0:
                continue
            specs.append({
                "group": "poisson", "app": "mc", "workload": "get8", "dist": "zipf",
                "topo": topo, "H": 1, "T": 4, "W": 512, "bidir_credit": bc,
                "rate_krps": rk, "dur": 1.5, "warmup": 0.45,
            })
    return specs


def main():
    if RUNS_PATH.exists():
        RUNS_PATH.unlink()
    env_pre = m291.read_edac()
    ea0_start = env_pre.get("card_edac", {}).get("ea0_ue", env_pre.get("ea0_ue", -1))
    print(f"=== MRV-215 LATEST DIRECTPUSH (MRV-291) FOLLOW-UP (n=3) pre={env_pre} ===", flush=True)

    specs = build_specs()
    m291.ensure_mercury_installed()
    runner = m291.Harness()
    reps = 3
    try:
        for rep in range(1, reps + 1):
            print(f"=== REP {rep}/{reps} ({len(specs)} cases) ===", flush=True)
            for sp in specs:
                for att in range(1, 5):
                    seed = 215000 + rep * 1000 + att * 17
                    rec = runner.run_case(sp, rep=rep, seed=seed)
                    errs = m291.check_clean(rec)
                    rec["verified"] = (len(errs) == 0)
                    rec["errors"] = errs
                    tag = "OK" if not errs else f"RETRY:{';'.join(errs)}"
                    print(f"  {m291.fmt_line(rec)} | {tag}", flush=True)
                    if not errs:
                        with open(RUNS_PATH, "a") as f:
                            f.write(json.dumps(rec) + "\n")
                        break
                    if sp["rate_krps"] > 0 and any("offered" in e or "lost" in e for e in errs):
                        print(f"    [knee-saturated] {sp['topo']} @ {int(sp['rate_krps'])}k", flush=True)
                        break
                    time.sleep(0.3)
    finally:
        m291.restore_card(runner)
        m291.restore_mercury_client()
    time.sleep(21.0)
    env_post = m291.read_edac()
    ENV_PATH.write_text(json.dumps({"pre": env_pre, "post": env_post}, indent=2))
    print(f"Done! pre={env_pre} post={env_post}", flush=True)


if __name__ == "__main__":
    main()
