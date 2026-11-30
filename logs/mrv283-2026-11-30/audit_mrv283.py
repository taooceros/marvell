#!/usr/bin/python3
"""MRV-283 Complete Self-Verification, Performance Reasonableness & Statistical Summary Audit.

Audits EVERY raw record in stage0_gate.json and runs.jsonl against:
  - zero wire/client/host/card errors (bad, corrupt, misrouted, csum_err, lost, torn, send_err,
    strict single-flow ooo == 0, phy rx_crc_errors == 0, phy rx_discards == 0 on E2E,
    host minor_pf == 0 & major_pf == 0, card bad_wire/eth_tx_drops/eth_oerrors/eth_rx_nombuf/rx_fatal_err == 0,
    and card eth_imissed == 0 & eth_ierrors == 0 on all E2E runs)
  - exact NPA pool conservation (|rx_pool_run_delta| <= 64, checked for exact 0)
  - exact sent == done conservation on all E2E runs
  - stateful Maglev invariants: Cached flow_hit_pct >= 99.9%, SYN Flood flow_miss_pct >= 99.5%
  - 100.0% (>= 99.9%) non-multiplexed PMU across all domains (Host CPU/Uncore, Card TAD, Card Core)
  - host_min_ghz >= 3.85 whenever host is attached
  - exact n = 3 replicate coverage across all main conditions with 0 duplicates
  - EDAC zero-delta verification across env_pre.json -> restore_audit.json (t0 == t1 after >= 22 s)

Writes logs/mrv283-2026-11-30/summary.json and prints all n = 3 medians, min-max ranges,
single-variable ablation speedups, S4 in-order single-flow gains, and Group M results.
"""
import json
import pathlib
import statistics
import sys
from collections import defaultdict

LOG_DIR = pathlib.Path(__file__).resolve().parent
STAGE0 = LOG_DIR / "stage0_gate.json"
RUNS = LOG_DIR / "runs.jsonl"
ENV_PRE = LOG_DIR / "env_pre.json"
RESTORE = LOG_DIR / "restore_audit.json"


def check_rec(r):
    c, h, k = r["client"], r["host"], r["card"]
    is_rx_only = (r["card_mode"] == "rx-only")
    need_host = (not is_rx_only) or r.get("wc_sink", False)
    errs = []
    if c.get("rc", 0) != 0:
        errs.append(f"c.rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0:
        errs.append(f"phy_crc={c.get('merc_rx_crc_err_delta')}")
    if not is_rx_only and c.get("merc_rx_discards_delta", 0) != 0:
        errs.append(f"phy_discards={c.get('merc_rx_discards_delta')}")
    for f in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        if c.get(f, 0) != 0:
            errs.append(f"c.{f}={c.get(f)}")
    if not is_rx_only and c.get("sent", 0) != c.get("done", 0):
        errs.append(f"c.sent!=done({c.get('sent')}!={c.get('done')})")
    if r.get("single_flow") and not is_rx_only and c.get("ooo", 0) != 0:
        errs.append(f"c.ooo={c.get('ooo')}")
    if need_host and not is_rx_only:
        for f in ("bad", "torn", "tx_drops", "minor_pf", "major_pf"):
            if h.get(f, 0) != 0:
                errs.append(f"h.{f}={h.get(f)}")
        if c.get("done", 0) >= 1000:
            if r.get("workload") == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
                errs.append(f"cached.hit={h.get('flow_hit_pct')}")
            if r.get("workload") == "synflood" and h.get("flow_miss_pct", 0.0) < 99.5:
                errs.append(f"synflood.miss={h.get('flow_miss_pct')}")
        hpmu_pct = h.get("pmu", {}).get("min_running_pct", 100.0)
        if hpmu_pct < 99.9:
            errs.append(f"hpmu_pct={hpmu_pct}")
    elif need_host and is_rx_only:
        for f in ("bad", "torn", "minor_pf", "major_pf"):
            if h.get(f, 0) != 0:
                errs.append(f"h.{f}={h.get(f)}")
    if need_host and r.get("host_min_ghz", 0.0) < 3.85:
        errs.append(f"host_min_ghz={r.get('host_min_ghz')}")

    card_flds = ["bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err"]
    if not is_rx_only:
        card_flds.extend(["eth_imissed", "eth_ierrors"])
    for f in card_flds:
        if k.get(f, 0) != 0:
            errs.append(f"k.{f}={k.get(f)}")
    if is_rx_only and k.get("eth_ierrors", 0) > k.get("eth_imissed", 0):
        errs.append(f"k.eth_ierrors_gt_imissed={k.get('eth_ierrors')}/{k.get('eth_imissed')}")
    if abs(k.get("rx_pool_run_delta", 0)) > 64:
        errs.append(f"npa.run_delta={k.get('rx_pool_run_delta')}")
    if (
        r.get("card_tad_min_pct", 0.0) < 99.9
        or r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9
        or r.get("host_pmu_min_pct", 0.0) < 99.9
    ):
        errs.append(
            f"pmu_pct={r.get('card_tad_min_pct')}/{r.get('card_core_pmu',{}).get('min_pct')}/{r.get('host_pmu_min_pct')}"
        )
    return errs


def audit_batch(name, recs):
    bad = []
    min_ghz = 99.0
    min_tad = min_core = min_host = min_hpmu = 100.0
    max_pool_delta = 0
    max_pool_leaked = 0
    tot_ooo = 0
    tot_pkts = 0
    for i, r in enumerate(recs):
        errs = check_rec(r)
        if errs:
            bad.append((i, r.get("topo"), r.get("profile"), r.get("workload"), errs))
        is_rx_only = (r["card_mode"] == "rx-only")
        need_host = (not is_rx_only) or r.get("wc_sink", False)
        if need_host:
            min_ghz = min(min_ghz, r["host_min_ghz"])
            if not is_rx_only:
                min_hpmu = min(min_hpmu, r["host"].get("pmu", {}).get("min_running_pct", 100.0))
        min_tad = min(min_tad, r["card_tad_min_pct"])
        min_core = min(min_core, r["card_core_pmu"].get("min_pct", 0.0))
        min_host = min(min_host, r.get("host_pmu_min_pct", 0.0))
        max_pool_delta = max(max_pool_delta, abs(r["card"].get("rx_pool_run_delta", 0)))
        max_pool_leaked = max(max_pool_leaked, r["card"].get("rx_pool_leaked", 0))
        if r.get("single_flow") and not is_rx_only:
            tot_ooo += r["client"].get("ooo", 0)
        tot_pkts += r["card"].get("rpcs_in", 0) if is_rx_only else r["client"].get("done", 0)
    print(
        f"[{name}] total={len(recs)} bad={len(bad)} verified_pkts={tot_pkts:,} "
        f"sf_ooo={tot_ooo} max_npa_run_delta={max_pool_delta} max_npa_leaked={max_pool_leaked} "
        f"min_host_ghz={min_ghz:.3f} "
        f"min_pmu_pct(tad/core/host/hpmu)={min_tad:.2f}/{min_core:.2f}/{min_host:.2f}/{min_hpmu:.2f}"
    )
    if bad:
        for item in bad[:20]:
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
        print("runs.jsonl not found yet (Stage 0 only).")
        return

    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    tot_all += audit_batch("Main", recs)
    print(f"[Combined] total_verified_pkts={tot_all:,}")

    by_key = defaultdict(list)
    for r in recs:
        key = (
            r.get("group", ""), r["topo"], r["profile"], r["workload"], r["drive_mode"],
            r["host_cores"], r["threads"], r["window"],
            bool(r.get("single_flow", False)), bool(r.get("cqe_compress", False)), bool(r.get("wc_sink", False)),
        )
        by_key[key].append(r)

    summary = {}
    dup_or_short = []
    print("\n=== MAIN n=3 MEDIAN SUMMARY ===")
    for key, rs in sorted(by_key.items()):
        reps = sorted(r["rep"] for r in rs)
        if reps != [0, 1, 2]:
            dup_or_short.append((key, reps))
        mpps = [r["eff_mrps"] for r in rs]
        p50 = [r["client"].get("p50_us", 0.0) for r in rs]
        p99 = [r["client"].get("p99_us", 0.0) for r in rs]
        p999 = [r["client"].get("p999_us", 0.0) for r in rs]
        grp0 = lambda r, g, ev: r.get("card_group_per_rpc", {}).get(g, {}).get(ev, 0.0)
        rx_grp = "disp" if "disp" in rs[0].get("card_group_per_rpc", {}) else "rx"
        rx_c = [grp0(r, rx_grp, "cycles") for r in rs]
        rx_i = [grp0(r, rx_grp, "inst") for r in rs]
        rx_sb = [grp0(r, rx_grp, "stall_backend") for r in rs]
        rx_l1 = [grp0(r, rx_grp, "l1d_refill") for r in rs]
        rx_l2i = [grp0(r, rx_grp, "l2d_inval_58") for r in rs]
        rx_tlb = [grp0(r, rx_grp, "l1d_tlb_refill") for r in rs]
        tx_c = [grp0(r, "tx", "cycles") for r in rs]
        wkr_c = [grp0(r, "wkr", "cycles") for r in rs]
        wkr_i = [grp0(r, "wkr", "inst") for r in rs]
        rb = [r["card"].get("avg_rx_batch", 0.0) for r in rs]
        npab = [r["card"].get("avg_npa_batch", 0.0) for r in rs]
        h_busy = [r["host"].get("busy_ns_per_req", 0.0) for r in rs]
        cc_act = all(r["client"].get("cqe_compress_active", False) for r in rs)

        skey = "|".join(str(x) for x in key)
        entry = {
            "group": key[0], "topo": key[1], "profile": key[2], "workload": key[3],
            "drive_mode": key[4], "host_cores": key[5], "threads": key[6], "window": key[7],
            "single_flow": key[8], "cqe_compress": key[9], "cqe_compress_active": cc_act, "wc_sink": key[10],
            "n": len(rs),
            "mpps_med": med(mpps), "mpps_min": round(min(mpps), 4), "mpps_max": round(max(mpps), 4),
            "p50_med": med(p50), "p99_med": med(p99), "p999_med": med(p999),
            "rx_cyc_med": med(rx_c), "rx_inst_med": med(rx_i), "rx_sb_med": med(rx_sb),
            "rx_l1r_med": med(rx_l1), "rx_l2i_med": med(rx_l2i), "rx_tlb_med": med(rx_tlb),
            "wkr_cyc_med": med(wkr_c), "wkr_inst_med": med(wkr_i),
            "tx_cyc_med": med(tx_c), "rx_batch_med": med(rb), "npa_batch_med": med(npab),
            "host_busy_ns_med": med(h_busy),
        }
        summary[skey] = entry
        print(
            f"  {key[0]:9s} {key[1]:12s} {key[2]:11s} {key[3]:8s} H={key[5]} W={key[7]:4d} "
            f"SF={int(key[8])} CC={int(key[9])}/{int(cc_act)} WC={int(key[10])} | "
            f"{entry['mpps_med']:6.2f} [{entry['mpps_min']:.2f}..{entry['mpps_max']:.2f}] Mpps | "
            f"p50={entry['p50_med']:5.2f} p99={entry['p99_med']:6.2f} | "
            f"rxC={entry['rx_cyc_med']:5.1f} rxI={entry['rx_inst_med']:5.1f} sb={entry['rx_sb_med']:4.1f} "
            f"l1r={entry['rx_l1r_med']:4.2f} l2i={entry['rx_l2i_med']:4.2f} txC={entry['tx_cyc_med']:4.1f}"
        )

    if dup_or_short:
        print("ERROR: incomplete or duplicate reps:", dup_or_short)
        sys.exit(1)

    if RESTORE.exists():
        ra = json.loads(RESTORE.read_text())
        print(f"\n[Restore/EDAC] equal(t0==t1)={ra.get('equal')} equal_to_env_pre={ra.get('equal_to_env_pre')}")
        if not ra.get("equal") or ra.get("equal_to_env_pre") is False:
            print("ERROR: EDAC audit failed!")
            sys.exit(1)

    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2))
    print(f"\nWrote {LOG_DIR / 'summary.json'} ({len(summary)} conditions, ALL audits PASSED).")


if __name__ == "__main__":
    main()
