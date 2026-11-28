#!/usr/bin/env python3
"""Summarize MRV-259 v2 runs.jsonl (all-zero-error, 100% non-multiplexed PMU, verified host GHz)."""
import collections, json, pathlib, statistics

RUNS_PATH = pathlib.Path(__file__).resolve().parent / "runs.jsonl"

def main():
    rows = [json.loads(ln) for ln in open(RUNS_PATH) if ln.strip()]
    print(f"Total verified v2 runs: {len(rows)}")
    groups = collections.defaultdict(list)
    for r in rows:
        groups[(r["app"], r["workload"], r["host_cores"], r["window"], r["policy"])].append(r)

    print(f"{'app':2s} {'wl':7s} H {'W':3s} {'policy':13s} n | {'Mrps':>6s} {'p50':>6s} {'p99':>6s} {'hrtt':>6s} | {'h_busy':>6s} {'minGHz':>6s} {'allCyc':>6s} | {'c_ns':>5s} {'stl_ns':>6s} {'exlmn':>6s} {'l1d_r':>5s} {'58_inv':>6s} {'ddr_r':>5s}")
    print("-" * 136)
    for k in sorted(groups.keys()):
        rs = groups[k]
        app, wl, hc, win, pol = k
        med = lambda fn: statistics.median(fn(r) for r in rs)
        mrps = med(lambda r: r["client"]["achieved_mrps"])
        p50 = med(lambda r: r["client"]["tot_p50_us"])
        p99 = med(lambda r: r["client"]["tot_p99_us"])
        hrtt = med(lambda r: r["card"]["host_rtt_p50_us"])
        hbusy = med(lambda r: r["host"]["busy_ns_per_req"])
        mghz = min(r["host_min_ghz"] for r in rs)
        acyc = med(lambda r: r["host_all_cores_cycles_per_req"])
        cns = med(lambda r: r["card_core_per_rpc"].get("cycles", 0) / 2.0)
        sns = med(lambda r: r["card_core_per_rpc"].get("stall_backend", 0) / 2.0)
        exl = med(lambda r: r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1))
        l1r = med(lambda r: r["card_core_per_rpc"].get("l1d_refill", 0))
        inv = med(lambda r: r["card_core_per_rpc"].get("l2d_inval_58", 0))
        ddr = med(lambda r: r["card_tad_delta"].get("tad_req_msh_out_dss_rd", 0) / max(r["card"]["rpcs_out"], 1))
        print(f"{app:2s} {wl:7s} {hc} {win:3d} {pol:13s} {len(rs)} | {mrps:6.3f} {p50:6.2f} {p99:6.2f} {hrtt:6.2f} | {hbusy:6.1f} {mghz:6.2f} {acyc:6.0f} | {cns:5.1f} {sns:6.1f} {exl:6.2f} {l1r:5.2f} {inv:6.2f} {ddr:5.3f}")

if __name__ == "__main__":
    main()
