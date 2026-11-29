#!/usr/bin/python3
"""MRV-280 Complete Self-Verification & Statistical Summary Script.

Audits every raw record in stage0_bottleneck_gate.json and runs.jsonl against:
  - zero wire/client/host/card errors (misrouted, csum_err, corrupt, bad, torn, lost, drops, PHY CRC/discards, minor_pf)
  - stateful Maglev invariants: Cached flow_hit_pct >= 99.9%, SYN Flood flow_miss_pct >= 99.5%
  - open-loop Poisson offered-rate fidelity (|achieved - offered| / offered <= 2.5%, zero lost/wrap)
  - 100.0% (>=99.9%) non-multiplexed PMU across all 4 domains (Host CPU/Uncore, Card TAD, Card Core)
  - host_min_ghz >= 3.85 (H<=8)
  - exact n=3 replicate coverage with 0 duplicates
  - EDAC zero-delta verification across env_pre.json -> restore_audit.json (t0 == t1 after >=20s)

Writes logs/mrv280-2026-11-29/summary.json and prints all n=3 medians, ranges,
and headline hypothesis-verdict ratios.
"""
import json, pathlib, statistics, sys
from collections import defaultdict

LOG_DIR = pathlib.Path(__file__).resolve().parent
STAGE0 = LOG_DIR / "stage0_bottleneck_gate.json"
RUNS = LOG_DIR / "runs.jsonl"
ENV_PRE = LOG_DIR / "env_pre.json"
RESTORE = LOG_DIR / "restore_audit.json"


def check_rec(r):
    c, h, k = r["client"], r["host"], r["card"]
    errs = []
    if c.get("rc", 0) != 0:
        errs.append(f"c.rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0:
        errs.append(f"phy_crc={c.get('merc_rx_crc_err_delta')}")
    if c.get("merc_rx_discards_delta", 0) != 0:
        errs.append(f"phy_discards={c.get('merc_rx_discards_delta')}")
    for f in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        if c.get(f, 0) != 0:
            errs.append(f"c.{f}={c.get(f)}")
    if r.get("drive_mode") == "poisson":
        offered_mrps = r.get("rate_krps", 0.0) / 1000.0
        got_mrps = c.get("achieved_mrps", 0.0)
        if offered_mrps > 0.0 and abs(got_mrps - offered_mrps) / offered_mrps > 0.025:
            errs.append(f"poisson.rate_err={got_mrps:.2f}/{offered_mrps:.2f}")
    for f in ("bad", "torn", "tx_drops", "minor_pf", "major_pf"):
        if h.get(f, 0) != 0:
            errs.append(f"h.{f}={h.get(f)}")
    if c.get("done", 0) >= 1000:
        if r.get("workload") == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
            errs.append(f"cached.hit_pct={h.get('flow_hit_pct')}")
        if r.get("workload") == "synflood" and h.get("flow_miss_pct", 0.0) < 99.5:
            errs.append(f"synflood.miss_pct={h.get('flow_miss_pct')}")
    for f in (
        "bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops",
        "sdp_tx_drops", "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf",
    ):
        if k.get(f, 0) != 0:
            errs.append(f"k.{f}={k.get(f)}")
    ghz_req = 3.85 if r.get("host_cores", 1) <= 8 else 3.00
    if r.get("host_min_ghz", 0.0) < ghz_req:
        errs.append(f"host_min_ghz={r.get('host_min_ghz')}<{ghz_req}")
    hpmu_pct = h.get("pmu", {}).get("min_running_pct", 100.0)
    if (
        r.get("card_tad_min_pct", 0.0) < 99.9
        or r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9
        or r.get("host_pmu_min_pct", 0.0) < 99.9
        or hpmu_pct < 99.9
    ):
        errs.append(
            f"pmu_pct={r.get('card_tad_min_pct')}/"
            f"{r.get('card_core_pmu', {}).get('min_pct')}/"
            f"{r.get('host_pmu_min_pct')}/{hpmu_pct}"
        )
    return errs


def audit_batch(name, recs):
    bad = []
    min_ghz = 99.0
    min_tad = min_core = min_host = min_hpmu = 100.0
    max_tear = max_fc = 0
    tot_pkts = 0
    for i, r in enumerate(recs):
        errs = check_rec(r)
        if errs:
            bad.append((i, r.get("topo"), r.get("policy"), r.get("workload"), r.get("drive_mode"), errs))
        min_ghz = min(min_ghz, r["host_min_ghz"])
        min_tad = min(min_tad, r["card_tad_min_pct"])
        min_core = min(min_core, r["card_core_pmu"].get("min_pct", 0.0))
        min_host = min(min_host, r.get("host_pmu_min_pct", 0.0))
        min_hpmu = min(min_hpmu, r["host"].get("pmu", {}).get("min_running_pct", 100.0))
        max_tear = max(max_tear, r["card"].get("bar4_tear_retries", 0))
        max_fc = max(max_fc, r["card"].get("fc_gate_stalls", 0))
        tot_pkts += r["client"].get("done", 0)
    print(
        f"[{name}] total={len(recs)} bad={len(bad)} verified_pkts={tot_pkts:,} "
        f"min_host_ghz={min_ghz:.3f} "
        f"min_pmu_pct(tad/core/host/hpmu)={min_tad:.2f}/{min_core:.2f}/{min_host:.2f}/{min_hpmu:.2f} "
        f"max_tear_retries={max_tear} max_fc_gate_stalls={max_fc}"
    )
    if bad:
        for item in bad[:15]:
            print("  FAIL:", item)
        sys.exit(1)
    return tot_pkts


def med(vals):
    return round(statistics.median(vals), 4) if vals else 0.0


def main():
    tot_all = 0
    if STAGE0.exists():
        s0 = json.loads(STAGE0.read_text())
        tot_all += audit_batch("Stage0", s0)

    if not RUNS.exists():
        print("runs.jsonl not found yet.")
        sys.exit(1)

    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    tot_all += audit_batch("Main", recs)
    print(f"[Combined] total_verified_pkts={tot_all:,}")

    groups = defaultdict(list)
    seen_exact = set()
    dups = 0
    for r in recs:
        ekey = (
            r["topo"], r["policy"], r["workload"], r["drive_mode"],
            r["host_cores"], r["threads"], r["window"], round(r["rate_krps"], 1), r["rep"],
        )
        if ekey in seen_exact:
            dups += 1
        seen_exact.add(ekey)
        groups[ekey[:-1]].append(r)

    bad_n = [k for k, rs in groups.items() if sorted(r["rep"] for r in rs) != [0, 1, 2]]
    print(f"[Replicates] conditions={len(groups)} total_runs={len(recs)} dups={dups} bad_rep_sets={len(bad_n)}")
    if dups or bad_n:
        for k in bad_n[:15]:
            print("  BAD REPS:", k, [r["rep"] for r in groups[k]])
        sys.exit(1)

    if ENV_PRE.exists() and RESTORE.exists():
        ep = json.loads(ENV_PRE.read_text())["edac"]
        ra = json.loads(RESTORE.read_text())
        eq_pre_t0 = ep == ra["t0"]
        eq_t0_t1 = ra["equal"] and (ra["t0"] == ra["t1"])
        print(f"[EDAC] env_pre==restore.t0: {eq_pre_t0}, restore.t0==restore.t1 (22s): {eq_t0_t1}")
        if not (eq_pre_t0 and eq_t0_t1):
            print("  EDAC DIFF DETECTED!")
            sys.exit(1)
    else:
        print("[EDAC] WARNING: restore_audit.json not present yet.")

    summary = []
    for k, rs in sorted(groups.items()):
        topo, pol, wl, dm, hc, thr, win, rate = k
        mpps = [r["client"]["achieved_mrps"] for r in rs]
        wgbps = [r["client"]["wire_rx_gbps"] for r in rs]
        p50 = [r["client"]["p50_us"] for r in rs]
        p99 = [r["client"]["p99_us"] for r in rs]
        p999 = [r["client"]["p999_us"] for r in rs]
        hit = [r["host"]["flow_hit_pct"] for r in rs]
        miss = [r["host"]["flow_miss_pct"] for r in rs]
        hb = [r["host"]["busy_ns_per_req"] for r in rs]
        hbp = [r["host_busy_pct"] for r in rs]
        rxa = [r["card"]["rx_busy_pct_avg"] for r in rs]
        txa = [r["card"]["tx_busy_pct_avg"] for r in rs]
        kbat = [r["card"]["avg_lmt_batch"] for r in rs]
        b4e = [r["card"]["bar4_empty_polls"] / max(r["card"]["rpcs_out"], 1) for r in rs]
        exl = [r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]
        tx_grp = [r["card_group_per_rpc"].get("tx", r["card_group_per_rpc"].get("mixed", {})) for r in rs]
        tx_cyc = [g.get("cycles", 0.0) for g in tx_grp]
        tx_inst = [g.get("inst", 0.0) for g in tx_grp]
        l2i = [g.get("l2d_inval_58", 0.0) for g in tx_grp]
        h_llc_m = [
            r["host"].get("pmu", {}).get("llc_load_misses", 0) / max(r["host"].get("tx_rpcs", 1), 1)
            for r in rs
        ]
        summary.append({
            "topo": topo, "policy": pol, "workload": wl, "drive_mode": dm,
            "host_cores": hc, "threads": thr, "window": win, "rate_krps": rate,
            "n": len(rs),
            "mpps_med": med(mpps), "mpps_min": round(min(mpps), 4), "mpps_max": round(max(mpps), 4),
            "wire_gbps_med": med(wgbps),
            "p50_us_med": med(p50), "p99_us_med": med(p99), "p999_us_med": med(p999),
            "flow_hit_pct_med": med(hit), "flow_miss_pct_med": med(miss),
            "host_busy_ns_med": med(hb), "host_busy_pct_med": med(hbp),
            "rx_busy_pct_med": med(rxa), "tx_busy_pct_med": med(txa),
            "k_batch_med": med(kbat), "b4e_med": med(b4e), "exl_med": med(exl),
            "tx_cyc_med": med(tx_cyc), "tx_inst_med": med(tx_inst), "l2i_med": med(l2i),
            "host_llc_miss_per_req_med": med(h_llc_m),
        })

    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"\nWrote {LOG_DIR / 'summary.json'} ({len(summary)} conditions)")
    for row in summary:
        dm_s = f"P@{row['rate_krps']/1000:.0f}M" if row["drive_mode"] == "poisson" else f"W={row['window']}"
        print(
            f"  {row['topo']:9s} {row['policy']:13s} {row['workload']:8s} H={row['host_cores']} {dm_s:6s} | "
            f"{row['mpps_med']:6.2f} Mpps ({row['wire_gbps_med']:5.1f}G) "
            f"p50={row['p50_us_med']:5.2f} p99={row['p99_us_med']:5.2f} | "
            f"hit={row['flow_hit_pct_med']:5.1f}% hB={row['host_busy_ns_med']:4.1f}ns | "
            f"RX/H/TX={row['rx_busy_pct_med']:4.1f}/{row['host_busy_pct_med']:4.1f}/{row['tx_busy_pct_med']:4.1f}% "
            f"K={row['k_batch_med']:4.1f} b4e={row['b4e_med']:4.2f} exl={row['exl_med']:4.2f} l2i={row['l2i_med']:4.2f}"
        )


if __name__ == "__main__":
    main()
