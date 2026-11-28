#!/usr/bin/env python3
"""Summarize logs/mrv259-split-2026-11-28/runs.jsonl with full n, medians, min/max spreads,
card RX/TX PMU, TAD PMU, BAR4 empty-poll ratio, and host PMU."""
import json, pathlib, statistics
from collections import defaultdict

RUNS = pathlib.Path(__file__).resolve().parent / "runs.jsonl"

def main():
    rows = [json.loads(ln) for ln in open(RUNS) if ln.strip()]
    print(f"Total verified runs: {len(rows)}")
    g = defaultdict(list)
    for r in rows:
        k = (r["app"], r["workload"], r["host_cores"], r["window"], r["topo"], r["policy"], r.get("bar4_backoff_ns", 0), r.get("batch_mmio", False))
        g[k].append(r)

    hdr = (
        f"{'app':2} {'wl':6} {'H':1} {'W':3} {'topo':9} {'pol':13} {'bk':4} {'bm':1} {'n':1} | "
        f"{'Mrps':6} {'spr%':4} {'p50':5} {'p99':5} {'hrtt':5} | "
        f"{'hBusy':5} {'GHz':4} {'b4e/r':6} | "
        f"{'rxStl':5} {'txStl':5} {'tx58':5} {'exl':5} {'dss':6}"
    )
    print(hdr)
    print("-" * len(hdr))
    for k in sorted(g.keys()):
        app, wl, hc, win, topo, pol, bk, bm = k
        rs = g[k]
        med = lambda fn: statistics.median(fn(r) for r in rs)
        mrps_vals = [r["client"]["achieved_mrps"] for r in rs]
        mrps = statistics.median(mrps_vals)
        spr = (max(mrps_vals) - min(mrps_vals)) / mrps * 100.0 if len(mrps_vals) > 1 and mrps > 0 else 0.0
        p50 = med(lambda r: r["client"]["tot_p50_us"])
        p99 = med(lambda r: r["client"]["tot_p99_us"])
        hrtt = med(lambda r: r["card"]["host_rtt_p50_us"])
        hbusy = med(lambda r: r["host"].get("busy_ns_per_req", 0.0))
        ghz = min(r["host_min_ghz"] for r in rs)
        b4e = med(lambda r: r["card"].get("bar4_empty_polls", 0) / max(r["card"]["rpcs_out"], 1))
        exl = med(lambda r: r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1))
        dss = med(lambda r: r["card_tad_delta"].get("tad_req_msh_out_dss_rd", 0) / max(r["card"]["rpcs_out"], 1))
        if "rx" in rs[0]["card_group_per_rpc"]:
            rxstl = med(lambda r: r["card_group_per_rpc"]["rx"]["stall_backend"] / 2.0)
            txstl = med(lambda r: r["card_group_per_rpc"]["tx"]["stall_backend"] / 2.0)
            tx58 = med(lambda r: r["card_group_per_rpc"]["tx"]["l2d_inval_58"])
        else:
            rxstl = med(lambda r: r["card_group_per_rpc"]["mixed"]["stall_backend"] / 2.0)
            txstl = 0.0
            tx58 = med(lambda r: r["card_group_per_rpc"]["mixed"]["l2d_inval_58"])
        print(
            f"{app:2} {wl:6} {hc:1} {win:3} {topo:9} {pol:13} {bk:4} {int(bm):1} {len(rs):1} | "
            f"{mrps:6.2f} {spr:4.1f} {p50:5.2f} {p99:5.2f} {hrtt:5.2f} | "
            f"{hbusy:5.1f} {ghz:4.2f} {b4e:6.2f} | "
            f"{rxstl:5.1f} {txstl:5.1f} {tx58:5.2f} {exl:5.2f} {dss:6.3f}"
        )

if __name__ == "__main__":
    main()
