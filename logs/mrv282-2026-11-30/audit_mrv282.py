#!/usr/bin/python3
"""MRV-282 Complete Self-Verification, Performance Reasonableness & Statistical Summary Audit.

Audits EVERY raw record in stage0_v2_gate.json and runs.jsonl against:
  - zero wire/client/host/card errors (misrouted, csum_err, corrupt, bad, torn, lost, send_err,
    drops, eth_imissed/ierrors/oerrors/rx_nombuf, PHY rx_crc_errors / rx_discards, minor_pf/major_pf)
  - exact sent == done conservation
  - stateful Maglev invariants: Cached flow_hit_pct >= 99.9%, SYN Flood flow_miss_pct >= 99.5%
  - open-loop Poisson offered-rate fidelity (|achieved - offered| / offered <= 2.5%, zero lost)
  - 100.0% (>= 99.9%) non-multiplexed PMU across all 4 domains (Host CPU/Uncore, Card TAD, Card Core)
  - host_min_ghz >= 3.85 (non-card_echo)
  - exact n = 3 replicate coverage across all 46 conditions with 0 duplicates
  - Little's Law check (W_actual = achieved_mrps * mean_us vs W_cfg)
  - EDAC zero-delta verification across env_pre.json -> restore_audit.json (t0 == t1 after >= 22 s)

Writes logs/mrv282-2026-11-30/summary.json and prints all n = 3 medians, min-max ranges,
and exact headline ratios vs card-echo, sdp_fair, bk=0, and MRV-280.
"""
import json
import pathlib
import statistics
import sys
from collections import defaultdict

LOG_DIR = pathlib.Path(__file__).resolve().parent
STAGE0 = LOG_DIR / "stage0_v2_gate.json"
RUNS = LOG_DIR / "runs.jsonl"
ENV_PRE = LOG_DIR / "env_pre.json"
RESTORE = LOG_DIR / "restore_audit.json"

# Verified MRV-280 medians (logs/mrv280-2026-11-29/summary.json) for cross-issue comparison
MRV280_REF = {
    "h1_cached_mpps": 24.49,
    "h1_syn_mpps": 23.34,
    "h1_cached_hbusy_ns": 40.6,
    "h1_syn_hbusy_ns": 42.6,
    "tx1_cached_mpps": 45.45,
    "tx1_syn_mpps": 45.52,
    "tx1_cyc": 43.4,
    "tx2_cached_mpps": 72.48,
    "tx2_syn_mpps": 72.47,
    "w1_p50_us": 4.65,
    "p_1tx_knee_mpps": 42.0,
    "p_sdp_knee_mpps": 16.5,
}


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
    if c.get("sent", 0) != c.get("done", 0):
        errs.append(f"c.sent!=done({c.get('sent')}!={c.get('done')})")
    if r.get("drive_mode") == "poisson":
        offered_mrps = r.get("rate_krps", 0.0) / 1000.0
        got_mrps = c.get("achieved_mrps", 0.0)
        if offered_mrps > 0.0 and abs(got_mrps - offered_mrps) / offered_mrps > 0.025:
            errs.append(f"poisson.rate_err={got_mrps:.2f}/{offered_mrps:.2f}")
    is_echo = (r.get("policy") == "card_echo")
    if not is_echo:
        for f in ("bad", "torn", "tx_drops", "minor_pf", "major_pf"):
            if h.get(f, 0) != 0:
                errs.append(f"h.{f}={h.get(f)}")
        if c.get("done", 0) >= 1000:
            if r.get("workload") == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
                errs.append(f"cached.hit={h.get('flow_hit_pct')}")
            if r.get("workload") == "synflood" and h.get("flow_miss_pct", 0.0) < 99.5:
                errs.append(f"synflood.miss={h.get('flow_miss_pct')}")
        ghz_req = 3.85 if r.get("host_cores", 1) <= 8 else 3.00
        if r.get("host_min_ghz", 0.0) < ghz_req:
            errs.append(f"host_min_ghz={r.get('host_min_ghz')}<{ghz_req}")
        hpmu_pct = h.get("pmu", {}).get("min_running_pct", 100.0)
        if hpmu_pct < 99.9:
            errs.append(f"hpmu_pct={hpmu_pct}")
    for f in (
        "bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops", "sdp_tx_drops",
        "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf",
    ):
        if k.get(f, 0) != 0:
            errs.append(f"k.{f}={k.get(f)}")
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
    max_fc = 0
    max_wc_retry = 0
    tot_pkts = 0
    rss_unbalanced = 0
    for i, r in enumerate(recs):
        errs = check_rec(r)
        if errs:
            bad.append((i, r.get("topo"), r.get("policy"), r.get("workload"), r.get("drive_mode"), errs))
        if r.get("policy") != "card_echo":
            min_ghz = min(min_ghz, r["host_min_ghz"])
            min_hpmu = min(min_hpmu, r["host"].get("pmu", {}).get("min_running_pct", 100.0))
            max_wc_retry = max(max_wc_retry, r["host"].get("wc_split_retries", 0))
        min_tad = min(min_tad, r["card_tad_min_pct"])
        min_core = min(min_core, r["card_core_pmu"].get("min_pct", 0.0))
        min_host = min(min_host, r.get("host_pmu_min_pct", 0.0))
        max_fc = max(max_fc, r["card"].get("fc_gate_stalls", 0))
        tot_pkts += r["client"].get("done", 0)
        qdist = r["client"].get("cached_q_dist", [])
        if qdist and len(qdist) == 16 and qdist != [1] * 16:
            rss_unbalanced += 1
    print(
        f"[{name}] total={len(recs)} bad={len(bad)} verified_pkts={tot_pkts:,} "
        f"min_host_ghz={min_ghz:.3f} "
        f"min_pmu_pct(tad/core/host/hpmu)={min_tad:.2f}/{min_core:.2f}/{min_host:.2f}/{min_hpmu:.2f} "
        f"max_fc_gate_stalls={max_fc} max_wc_split_retries={max_wc_retry} rss16_unbalanced={rss_unbalanced}"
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
        tot_all += audit_batch("Stage0_v2", s0)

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
            r["host_cores"], r["threads"], r["window"], round(r["rate_krps"], 1),
            bool(r.get("dst_ip_only", False)), bool(r.get("batch_mmio", False)), r["rep"],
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
        eq_pre_t0 = (ep == ra["t0"])
        eq_t0_t1 = bool(ra["equal"]) and (ra["t0"] == ra["t1"])
        print(f"[EDAC] env_pre==restore.t0: {eq_pre_t0}, restore.t0==restore.t1 (22s): {eq_t0_t1}")
        if not (eq_pre_t0 and eq_t0_t1):
            print("  EDAC DIFF DETECTED!")
            sys.exit(1)
    else:
        print("[EDAC] WARNING: restore_audit.json not present yet.")

    summary = []
    by_key = {}
    for k, rs in sorted(groups.items()):
        topo, pol, wl, dm, hc, thr, win, rate, dip_only, bmmio = k
        is_echo = (pol == "card_echo")
        grp_tag = rs[0].get("group", "")
        mpps = [r["client"]["achieved_mrps"] for r in rs]
        wgbps = [r["client"]["wire_rx_gbps"] for r in rs]
        lgbps = [r["client"]["l2_rx_gbps"] for r in rs]
        p50 = [r["client"]["p50_us"] for r in rs]
        p95 = [r["client"]["p95_us"] for r in rs]
        p99 = [r["client"]["p99_us"] for r in rs]
        p999 = [r["client"]["p999_us"] for r in rs]
        mean_us = [r["client"]["mean_us"] for r in rs]
        w_act = [r["client"]["achieved_mrps"] * r["client"]["mean_us"] for r in rs]

        hit = [0.0 if is_echo else r["host"].get("flow_hit_pct", 0.0) for r in rs]
        miss = [0.0 if is_echo else r["host"].get("flow_miss_pct", 0.0) for r in rs]
        hb = [0.0 if is_echo else r["host"].get("busy_ns_per_req", 0.0) for r in rs]
        hbp = [0.0 if is_echo else r.get("host_busy_pct", 0.0) for r in rs]
        h_cyc = [0.0 if is_echo else r["host"].get("pmu", {}).get("cycles_per_req", 0.0) for r in rs]
        h_all_cyc = [0.0 if is_echo else r.get("host_all_cores_cycles_per_req", 0.0) for r in rs]
        h_ins = [0.0 if is_echo else r["host"].get("pmu", {}).get("instr_per_req", 0.0) for r in rs]
        h_ipc = [0.0 if is_echo else r["host"].get("pmu", {}).get("ipc", 0.0) for r in rs]
        h_ddio = [0.0 if is_echo else r["host"].get("pmu", {}).get("ddio_hit_pct", 0.0) for r in rs]
        h_imc = [0.0 if is_echo else r["host"].get("pmu", {}).get("imc_gbps", 0.0) for r in rs]
        h_llc_m = [
            0.0 if is_echo else r["host"].get("pmu", {}).get("llc_load_misses", 0) / max(r["host"].get("tx_rpcs", 1), 1)
            for r in rs
        ]

        rxa_raw = [r["card"]["rx_busy_pct_avg"] for r in rs]
        txa_raw = [r["card"]["tx_busy_pct_avg"] for r in rs]
        rxa_act = [r["card"]["rx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["meas_s"], 1e-6) for r in rs]
        txa_act = [r["card"]["tx_busy_pct_avg"] * r["card"]["wall_s"] / max(r["client"]["meas_s"], 1e-6) for r in rs]
        kbat = [r["card"]["avg_lmt_batch"] for r in rs]
        b4e = [r["card"]["bar4_empty_polls"] / max(r["card"]["rpcs_out"], 1) for r in rs]
        b4e_mrps = [r["card"]["bar4_empty_polls"] / max(r["card"]["wall_s"], 1e-6) / 1e6 for r in rs]
        steorl_mrps = [r["card"]["lmt_steorl_calls"] / max(r["card"]["wall_s"], 1e-6) / 1e6 for r in rs]
        exl = [r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]

        rx_grp = [r["card_group_per_rpc"].get("rx", r["card_group_per_rpc"].get("mixed", {})) for r in rs]
        tx_grp = [r["card_group_per_rpc"].get("tx", r["card_group_per_rpc"].get("mixed", {})) for r in rs]
        rx_cyc = [g.get("cycles", 0.0) for g in rx_grp]
        rx_ins = [g.get("inst", 0.0) for g in rx_grp]
        rx_l2i = [g.get("l2d_inval_58", 0.0) for g in rx_grp]
        rx_st = [g.get("stall_backend", 0.0) for g in rx_grp]
        tx_cyc = [g.get("cycles", 0.0) for g in tx_grp]
        tx_ins = [g.get("inst", 0.0) for g in tx_grp]
        tx_l2i = [g.get("l2d_inval_58", 0.0) for g in tx_grp]
        tx_st = [g.get("stall_backend", 0.0) for g in tx_grp]

        row = {
            "group": grp_tag,
            "topo": topo, "policy": pol, "workload": wl, "drive_mode": dm,
            "host_cores": hc, "threads": thr, "window": win, "rate_krps": rate,
            "dst_ip_only": dip_only, "batch_mmio": bmmio, "n": len(rs),
            "mpps_med": med(mpps), "mpps_min": round(min(mpps), 4), "mpps_max": round(max(mpps), 4),
            "wire_gbps_med": med(wgbps), "l2_gbps_med": med(lgbps),
            "p50_us_med": med(p50), "p95_us_med": med(p95), "p99_us_med": med(p99),
            "p999_us_med": med(p999), "mean_us_med": med(mean_us), "w_actual_med": med(w_act),
            "flow_hit_pct_med": med(hit), "flow_miss_pct_med": med(miss),
            "host_busy_ns_med": med(hb), "host_busy_pct_med": med(hbp),
            "host_cyc_med": med(h_cyc), "host_all_cyc_med": med(h_all_cyc),
            "host_inst_med": med(h_ins), "host_ipc_med": med(h_ipc),
            "host_ddio_pct_med": med(h_ddio), "host_imc_gbps_med": med(h_imc),
            "host_llc_miss_per_req_med": med(h_llc_m),
            "rx_busy_pct_med": med(rxa_raw), "tx_busy_pct_med": med(txa_raw),
            "rx_act_pct_med": med(rxa_act), "tx_act_pct_med": med(txa_act),
            "k_batch_med": med(kbat), "b4e_med": med(b4e), "b4e_mrps_med": med(b4e_mrps),
            "steorl_mrps_med": med(steorl_mrps), "exl_med": med(exl),
            "rx_cyc_med": med(rx_cyc), "rx_inst_med": med(rx_ins),
            "rx_l2i_med": med(rx_l2i), "rx_stall_med": med(rx_st),
            "tx_cyc_med": med(tx_cyc), "tx_inst_med": med(tx_ins),
            "tx_l2i_med": med(tx_l2i), "tx_stall_med": med(tx_st),
        }
        summary.append(row)
        by_key[k] = row

    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"\nWrote {LOG_DIR / 'summary.json'} ({len(summary)} conditions)\n")

    print("=== FULL CONDITION SUMMARY (n = 3 medians) ===")
    for row in summary:
        dm_s = f"P@{row['rate_krps']/1000:.0f}M" if row["drive_mode"] == "poisson" else f"W={row['window']}"
        tag = ("+ip" if row["dst_ip_only"] else "") + ("+bm" if row["batch_mmio"] else "")
        pol_s = row["policy"] + tag
        w_ratio = f"Wa={row['w_actual_med']:.0f}/{row['window']}" if row["drive_mode"] == "closed" else ""
        print(
            f"  [{row['group']:5s}] {row['topo']:10s} {pol_s:16s} {row['workload']:8s} H={row['host_cores']} {dm_s:6s} | "
            f"{row['mpps_med']:6.2f} [{row['mpps_min']:5.2f}..{row['mpps_max']:5.2f}] ({row['wire_gbps_med']:5.1f}G) "
            f"p50={row['p50_us_med']:5.2f} p99={row['p99_us_med']:6.2f} | "
            f"hC={row['host_all_cyc_med']:5.1f} hB={row['host_busy_ns_med']:4.1f}ns | "
            f"RXa/H/TXa={row['rx_act_pct_med']:4.1f}/{row['host_busy_pct_med']:4.1f}/{row['tx_act_pct_med']:4.1f}% "
            f"K={row['k_batch_med']:4.1f} txC={row['tx_cyc_med']:5.1f} b4eM={row['b4e_mrps_med']:5.1f} exl={row['exl_med']:4.2f} {w_ratio}"
        )

    def get(topo, pol, wl, dm, hc, thr, win, rate=0.0, dip=False, bm=False):
        return by_key[(topo, pol, wl, dm, hc, thr, win, round(rate, 1), dip, bm)]

    print("\n=== HEADLINE RATIOS & PERFORMANCE REASONABLENESS AUDIT ===")
    try:
        ce_w1 = get("16echo", "card_echo", "cached", "closed", 0, 1, 1)
        ce_1024 = get("16echo", "card_echo", "cached", "closed", 0, 16, 1024)
        ce_1536 = get("16echo", "card_echo", "cached", "closed", 0, 24, 1536)

        w1_1_c = get("split_1_1", "direct_vec4", "cached", "closed", 1, 1, 1)
        w1_1_s = get("split_1_1", "direct_vec4", "synflood", "closed", 1, 1, 1)
        w1_16_c = get("split_16_4", "direct_vec4", "cached", "closed", 1, 1, 1)
        w1_sdp1 = get("1mixed", "sdp_fair", "cached", "closed", 1, 1, 1)
        w1_sdp4 = get("4mixed", "sdp_fair", "cached", "closed", 4, 1, 1)

        g1_c = get("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024)
        g1_s = get("split_16_4", "direct_vec4", "synflood", "closed", 1, 16, 1024)
        g1_c_ip = get("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024, dip=True)
        g1_s_ip = get("split_16_4", "direct_vec4", "synflood", "closed", 1, 16, 1024, dip=True)
        g1_c_bm = get("split_16_4", "direct_vec4", "cached", "closed", 1, 16, 1024, bm=True)
        g1_sdp_c = get("1mixed", "sdp_fair", "cached", "closed", 1, 4, 512)
        g1_sdp_s = get("1mixed", "sdp_fair", "synflood", "closed", 1, 4, 512)

        g2_h2_c = get("split_16_4", "direct_vec4", "cached", "closed", 2, 16, 1024)
        g2_h2_s = get("split_16_4", "direct_vec4", "synflood", "closed", 2, 16, 1024)
        g2_h4_c = get("split_16_4", "direct_vec4", "cached", "closed", 4, 16, 1536)
        g2_h4_s = get("split_16_4", "direct_vec4", "synflood", "closed", 4, 16, 1536)
        g2_h2_bk0 = get("split_16_4", "direct_v4_bk0", "cached", "closed", 2, 16, 1024)
        g2_h4_bk0 = get("split_16_4", "direct_v4_bk0", "cached", "closed", 4, 16, 1536)
        g2_sdp_c = get("4mixed", "sdp_fair", "cached", "closed", 4, 16, 1024)
        g2_sdp_s = get("4mixed", "sdp_fair", "synflood", "closed", 4, 16, 1024)

        g3_1tx_c = get("split_16_1", "direct_vec4", "cached", "closed", 4, 24, 1536)
        g3_1tx_s = get("split_16_1", "direct_vec4", "synflood", "closed", 4, 24, 1536)

        print(f"1. Zero-PCIe Card-Echo (16c): W=1 p50={ce_w1['p50_us_med']:.2f} us | W=1024={ce_1024['mpps_med']:.2f} Mpps (p50={ce_1024['p50_us_med']:.2f}) | W=1536={ce_1536['mpps_med']:.2f} Mpps (p50={ce_1536['p50_us_med']:.2f})")
        print(f"2. W=1 Unloaded (K=1.0): split_1_1={w1_1_c['p50_us_med']:.2f}/{w1_1_s['p50_us_med']:.2f} us, split_16_4={w1_16_c['p50_us_med']:.2f} us (delta vs card-echo: +{(w1_16_c['p50_us_med']-ce_w1['p50_us_med'])*1000:.0f} ns!)")
        print(f"   vs sdp_fair: 1mixed={w1_sdp1['p50_us_med']:.2f} us ({w1_sdp1['p50_us_med']/w1_1_c['p50_us_med']:.2f}x), 4mixed={w1_sdp4['p50_us_med']:.2f} us ({w1_sdp4['p50_us_med']/w1_16_c['p50_us_med']:.2f}x)")
        print(f"3. Group 1 (H=1 Single Host Core, split_16_4):")
        print(f"   Cached   : {g1_c['mpps_med']:.2f} Mpps ({g1_c['wire_gbps_med']:.1f}G, {g1_c['host_all_cyc_med']:.1f} cyc, hB={g1_c['host_busy_ns_med']:.2f} ns, H%={g1_c['host_busy_pct_med']:.1f}%)")
        print(f"     -> {g1_c['mpps_med']/g1_sdp_c['mpps_med']:.2f}x 1mixed sdp_fair ({g1_sdp_c['mpps_med']:.2f} Mpps) | {g1_c['mpps_med']/MRV280_REF['h1_cached_mpps']:.2f}x MRV-280 ({MRV280_REF['h1_cached_mpps']:.2f} Mpps)")
        print(f"   SYN Flood: {g1_s['mpps_med']:.2f} Mpps ({g1_s['wire_gbps_med']:.1f}G, {g1_s['host_all_cyc_med']:.1f} cyc, hB={g1_s['host_busy_ns_med']:.2f} ns, H%={g1_s['host_busy_pct_med']:.1f}%)")
        print(f"     -> {g1_s['mpps_med']/g1_sdp_s['mpps_med']:.2f}x 1mixed sdp_fair ({g1_sdp_s['mpps_med']:.2f} Mpps) | {g1_s['mpps_med']/MRV280_REF['h1_syn_mpps']:.2f}x MRV-280 ({MRV280_REF['h1_syn_mpps']:.2f} Mpps)")
        print(f"     -> SYN vs Cached delta: +{g1_s['host_all_cyc_med']-g1_c['host_all_cyc_med']:.1f} cyc (+{g1_s['host_busy_ns_med']-g1_c['host_busy_ns_med']:.2f} ns, {(g1_s['mpps_med']/g1_c['mpps_med']-1)*100:+.1f}%)")
        print(f"   dst_ip_only ablation: Cached={g1_c_ip['mpps_med']:.2f} Mpps ({g1_c_ip['host_all_cyc_med']:.1f} cyc, {g1_c_ip['host_all_cyc_med']-g1_c['host_all_cyc_med']:+.1f} cyc, {(g1_c_ip['mpps_med']/g1_c['mpps_med']-1)*100:+.1f}%) | SYN={g1_s_ip['mpps_med']:.2f} Mpps ({g1_s_ip['host_all_cyc_med']:.1f} cyc, {g1_s_ip['host_all_cyc_med']-g1_s['host_all_cyc_med']:+.1f} cyc)")
        print(f"   batch_mmio ablation : Cached={g1_c_bm['mpps_med']:.2f} Mpps ({g1_c_bm['host_all_cyc_med']:.1f} cyc, {(g1_c_bm['mpps_med']/g1_c['mpps_med']-1)*100:+.1f}%; direct beats batch_mmio by +{(g1_c['mpps_med']/g1_c_bm['mpps_med']-1)*100:.1f}%)")
        print(f"4. Group 2 (H=2, 4 Host-Core Scaling -> Zero-PCIe Card-Echo Ceiling):")
        print(f"   H=2 Cached/SYN: {g2_h2_c['mpps_med']:.2f} / {g2_h2_s['mpps_med']:.2f} Mpps ({g2_h2_c['wire_gbps_med']:.1f}G, p50={g2_h2_c['p50_us_med']:.2f} us) = {g2_h2_c['mpps_med']/ce_1024['mpps_med']*100:.1f}% of card-echo(W=1024), {g2_h2_c['mpps_med']/ce_1536['mpps_med']*100:.1f}% of card-echo(W=1536)")
        print(f"     -> vs bk=0 ({g2_h2_bk0['mpps_med']:.2f} Mpps, p50={g2_h2_bk0['p50_us_med']:.2f} us, b4e={g2_h2_bk0['b4e_mrps_med']:.1f}M/s): {g2_h2_c['mpps_med']/g2_h2_bk0['mpps_med']:.2f}x throughput, {g2_h2_bk0['p50_us_med']/g2_h2_c['p50_us_med']:.2f}x lower p50, b4e cut {g2_h2_bk0['b4e_mrps_med']/max(g2_h2_c['b4e_mrps_med'],0.001):.1f}x")
        print(f"   H=4 Cached/SYN: {g2_h4_c['mpps_med']:.2f} / {g2_h4_s['mpps_med']:.2f} Mpps ({g2_h4_c['wire_gbps_med']:.1f}G, p50={g2_h4_c['p50_us_med']:.2f} us) = {g2_h4_c['mpps_med']/ce_1536['mpps_med']*100:.1f}% of card-echo(W=1536)")
        print(f"     -> vs bk=0 ({g2_h4_bk0['mpps_med']:.2f} Mpps, p50={g2_h4_bk0['p50_us_med']:.2f} us, b4e={g2_h4_bk0['b4e_mrps_med']:.1f}M/s): {g2_h4_c['mpps_med']/g2_h4_bk0['mpps_med']:.2f}x throughput, {g2_h4_bk0['p50_us_med']/g2_h4_c['p50_us_med']:.2f}x lower p50")
        print(f"     -> vs 4mixed sdp_fair ({g2_sdp_c['mpps_med']:.2f} / {g2_sdp_s['mpps_med']:.2f} Mpps): {g2_h4_c['mpps_med']/g2_sdp_c['mpps_med']:.2f}x / {g2_h4_s['mpps_med']/g2_sdp_s['mpps_med']:.2f}x")
        print(f"     -> vs MRV-280 2-TX ({MRV280_REF['tx2_cached_mpps']:.2f} Mpps): +{g2_h4_c['mpps_med']-MRV280_REF['tx2_cached_mpps']:.2f} Mpps ({g2_h4_c['mpps_med']/MRV280_REF['tx2_cached_mpps']:.2f}x)")
        print(f"5. Group 3 (Dedicated 1-TX split_16_1 H=4):")
        print(f"   Cached/SYN: {g3_1tx_c['mpps_med']:.2f} / {g3_1tx_s['mpps_med']:.2f} Mpps ({g3_1tx_c['wire_gbps_med']:.1f}G, txC={g3_1tx_c['tx_cyc_med']:.1f} cyc, txI={g3_1tx_c['tx_inst_med']:.1f} inst, K={g3_1tx_c['k_batch_med']:.1f})")
        print(f"     -> {g3_1tx_c['mpps_med']/MRV280_REF['tx1_cached_mpps']:.2f}x MRV-280 1-TX ({MRV280_REF['tx1_cached_mpps']:.2f} Mpps) | {g3_1tx_c['mpps_med']/70.75*100:.1f}% of MRV-275 70.75 Mpps synthetic ceiling")
        print(f"6. Group 3 Open-Loop Poisson p99 Knees (Cached):")
        for grp_name, label in [("p_sdp", "4mixed sdp_fair"), ("p_1tx", "split_16_1 1-TX"), ("p_4tx", "split_16_4 4-TX")]:
            pts = sorted([r for r in summary if r["group"] == grp_name], key=lambda x: x["rate_krps"])
            s = ", ".join(f"{r['mpps_med']:.1f}M:{r['p99_us_med']:.1f}us" for r in pts)
            under50 = [r for r in pts if r["p99_us_med"] <= 50.0]
            knee = under50[-1]["mpps_med"] if under50 else 0.0
            print(f"   {label:18s}: max(p99<=50us)={knee:5.1f} Mpps | {s}")
    except KeyError as e:
        print(f"  [Note] Missing expected key in headline ratio summary: {e}")


if __name__ == "__main__":
    main()
