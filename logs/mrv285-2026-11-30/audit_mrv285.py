#!/usr/bin/python3
"""MRV-285 Comprehensive Self-Verification & Statistical Summary Audit Script."""
import json, pathlib, statistics, sys

LOG_DIR = pathlib.Path("/home/hongtao/dev/marvell-mrv285/logs/mrv285-2026-11-30")

def med(xs):
    return statistics.median(xs) if xs else 0.0

def check_record(r):
    c, h, k = r["client"], r["host"], r["card"]
    errs = []
    if c is not None:
        if c.get("rc", 0) != 0: errs.append(f"rc={c.get('rc')}")
        if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"crc={c.get('merc_rx_crc_err_delta')}")
        if c.get("merc_rx_discards_delta", 0) != 0: errs.append(f"disc={c.get('merc_rx_discards_delta')}")
        for f in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
            if c.get(f, 0) != 0: errs.append(f"c.{f}={c.get(f)}")
        if r["client_mode"] == "poisson" and r["rate_krps"] > 0:
            off = r["rate_krps"] / 1000.0
            rel = abs(r["eff_mrps"] - off) / off
            if rel > 0.03:
                errs.append(f"poisson_err={rel*100:.2f}%")
        if r["workload_mode"] == "maglev" and c.get("done", 0) >= 1000:
            if r["workload"] == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
                errs.append(f"cached_hit={h.get('flow_hit_pct')}")
            if r["workload"] == "synflood" and h.get("flow_hit_pct", 100.0) > 0.6:
                errs.append(f"syn_hit={h.get('flow_hit_pct')}")
    for f in ("bad", "torn", "minor_pf", "major_pf"):
        if h.get(f, 0) != 0: errs.append(f"h.{f}={h.get(f)}")
    if r["client_mode"] == "txonly":
        if abs(k.get("eth_rx_pkts", 0) - h.get("rx_rpcs", 0)) > 1024:
            errs.append(f"txonly.mismatch={k.get('eth_rx_pkts')}/{h.get('rx_rpcs')}")
    elif r["client_mode"] != "synth" and c is not None:
        if k.get("eth_rx_pkts") != c.get("sent") or h.get("rx_rpcs") != c.get("sent") or k.get("eth_tx_pkts") != c.get("sent"):
            errs.append("e2e.pkt_conservation")
    if r["card_mode"] != "synth-rx":
        for f in ("bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err", "eth_imissed", "eth_ierrors"):
            if k.get(f, 0) != 0: errs.append(f"k.{f}={k.get(f)}")
        if abs(k.get("rx_pool_run_delta", 0)) > 64:
            errs.append(f"npa_delta={k.get('rx_pool_run_delta')}")
    if r["umwait"] == "off" and r.get("host_min_ghz", 0.0) < 3.85:
        errs.append(f"ghz={r.get('host_min_ghz')}")
    hp = h.get("pmu") or {}
    if (r.get("card_tad_min_pct", 0.0) < 99.9 or
        r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9 or
        r.get("host_pmu_min_pct", 0.0) < 99.9 or
        hp.get("min_running_pct", 0.0) < 99.9):
        errs.append("pmu_multiplexed")
    return errs

def main():
    runs_p = LOG_DIR / "runs.jsonl"
    if not runs_p.exists():
        print("runs.jsonl not found yet")
        sys.exit(1)
    runs = [json.loads(ln) for ln in runs_p.read_text().splitlines() if ln.strip()]
    s0_p = LOG_DIR / "stage0_gate.json"
    s0b_p = LOG_DIR / "stage0b_gate.json"
    s0 = (json.loads(s0_p.read_text()).get("runs", []) if s0_p.exists() else []) + (json.loads(s0b_p.read_text()).get("runs", []) if s0b_p.exists() else [])
    smt_solo_p = LOG_DIR / "smt_solo.json"
    smt_solo_mops = med([x["mops"] for x in json.loads(smt_solo_p.read_text())]) if smt_solo_p.exists() else 0.0

    bad_runs = []
    tot_main_pkts = 0
    min_ghz_spin = 99.0
    min_pmu = 100.0
    for idx, r in enumerate(runs):
        e = check_record(r)
        if e:
            bad_runs.append((idx, e))
        pkts = r["host"].get("rx_rpcs", 0) if r["client_mode"] in ("synth", "txonly") else r["client"].get("done", 0)
        tot_main_pkts += pkts
        if r["umwait"] == "off":
            min_ghz_spin = min(min_ghz_spin, r.get("host_min_ghz", 99.0))
        min_pmu = min(
            min_pmu,
            r.get("card_tad_min_pct", 100.0),
            r.get("card_core_pmu", {}).get("min_pct", 100.0),
            r.get("host_pmu_min_pct", 100.0),
            (r["host"].get("pmu") or {}).get("min_running_pct", 100.0),
        )

    tot_s0_pkts = sum(
        (r["host"].get("rx_rpcs", 0) if r["client_mode"] in ("synth", "txonly") else r["client"].get("done", 0))
        for r in s0 if not check_record(r)
    )
    tot_all_pkts = tot_main_pkts + tot_s0_pkts

    groups = {}
    for r in runs:
        key = (
            r["group"], r["topo"], r["rx_engine"], r["rx_opt"], r["wc_fence"],
            r["workload_mode"], r["client_mode"], r["workload"],
            r["umwait"], r["umwait_tsc"], r["app_rounds"], r["rx_demux"],
            r["window"], r["rate_krps"], bool(r.get("smt_sibling"))
        )
        groups.setdefault(key, []).append(r)

    summary = []
    for key, rs in groups.items():
        (grp, topo, eng, opt, fence, wmode, cmode, wl, um, utsc, ar, dmx, win, rate, has_smt) = key
        mrps = [x["eff_mrps"] for x in rs]
        p50 = [x["client"]["p50_us"] for x in rs if x["client"] and cmode not in ("synth", "txonly")]
        p99 = [x["client"]["p99_us"] for x in rs if x["client"] and cmode not in ("synth", "txonly")]
        act_pct = [x.get("eff_active_busy_pct", x["host"]["active_busy_pct"]) for x in rs]
        raw_act_pct = [x["host"]["active_busy_pct"] for x in rs]
        busy_ns = [x["host"]["busy_ns_per_pkt"] for x in rs]
        act_c = [x["active_cyc_per_pkt"] for x in rs]
        tot_c = [(x["host"].get("pmu") or {}).get("cycles_per_pkt", 0.0) for x in rs]
        ins = [(x["host"].get("pmu") or {}).get("instr_per_pkt", 0.0) for x in rs]
        lds = [(x["host"].get("pmu") or {}).get("loads_per_pkt", 0.0) for x in rs]
        sts = [(x["host"].get("pmu") or {}).get("stores_per_pkt", 0.0) for x in rs]
        brs = [(x["host"].get("pmu") or {}).get("branches_per_pkt", 0.0) for x in rs]
        brm = [(x["host"].get("pmu") or {}).get("branch_misses_per_pkt", 0.0) for x in rs]
        sf = [(x["host"].get("pmu") or {}).get("ld_blocks_sf_per_pkt", 0.0) for x in rs]
        llcm = [(x["host"].get("pmu") or {}).get("llc_misses_per_pkt", 0.0) for x in rs]
        ddio = [(x["host"].get("pmu") or {}).get("ddio_hit_pct", 0.0) for x in rs]
        unh = [(x["host"].get("pmu") or {}).get("unhalted_pct", 0.0) for x in rs]
        ipc = [(x["host"].get("pmu") or {}).get("ipc", 0.0) for x in rs]
        mips = [x["host_mips"] for x in rs]
        ghz = [(x["host"].get("pmu") or {}).get("ghz", 0.0) for x in rs]
        um_calls = [x["host"].get("umwait_calls", 0) for x in rs]
        um_wakes = [x["host"].get("umwait_wakes", 0) for x in rs]
        um_to = [x["host"].get("umwait_timeouts", 0) for x in rs]
        avg_prod_b = [x["card"].get("avg_prod_batch", 0.0) for x in rs]
        rx_c = [x["card_group_per_rpc"].get("rx", {}).get("cycles", 0.0) for x in rs]
        smt_m = [x["smt_sibling"]["mops"] for x in rs if x.get("smt_sibling") and "mops" in x["smt_sibling"]]
        smt_pct = round(100.0 * med(smt_m) / smt_solo_mops, 2) if (smt_m and smt_solo_mops > 0) else None

        summary.append({
            "group": grp, "topo": topo, "rx_engine": eng, "rx_opt": opt, "wc_fence": fence,
            "workload_mode": wmode, "client_mode": cmode, "workload": wl,
            "umwait": um, "umwait_tsc": utsc, "app_rounds": ar, "rx_demux": dmx,
            "window": win, "rate_krps": rate, "smt_co_run": has_smt, "n": len(rs),
            "mrps_med": round(med(mrps), 3), "mrps_min": round(min(mrps), 3), "mrps_max": round(max(mrps), 3),
            "p50_us_med": round(med(p50), 2) if p50 else None,
            "p99_us_med": round(med(p99), 2) if p99 else None,
            "active_busy_pct_med": round(med(act_pct), 2),
            "raw_active_busy_pct_med": round(med(raw_act_pct), 2),
            "busy_ns_med": round(med(busy_ns), 3),
            "active_cyc_med": round(med(act_c), 2),
            "tot_cyc_med": round(med(tot_c), 2),
            "instr_med": round(med(ins), 2),
            "loads_med": round(med(lds), 2),
            "stores_med": round(med(sts), 2),
            "branches_med": round(med(brs), 2),
            "branch_misses_med": round(med(brm), 4),
            "ld_sf_med": round(med(sf), 4),
            "llc_miss_med": round(med(llcm), 5),
            "ddio_pct_med": round(med(ddio), 2),
            "unhalted_pct_med": round(med(unh), 2),
            "ipc_med": round(med(ipc), 2),
            "host_mips_med": round(med(mips), 1),
            "ghz_med": round(med(ghz), 3),
            "umwait_calls_med": int(med(um_calls)),
            "umwait_wakes_med": int(med(um_wakes)),
            "umwait_to_med": int(med(um_to)),
            "avg_prod_batch_med": round(med(avg_prod_b), 2),
            "card_rx_cyc_med": round(med(rx_c), 2),
            "smt_mops_med": round(med(smt_m), 2) if smt_m else None,
            "smt_reclaim_pct": smt_pct,
        })

    restore_p = LOG_DIR / "restore_audit.json"
    restore_ok = False
    if restore_p.exists():
        ra = json.loads(restore_p.read_text())
        restore_ok = bool(ra.get("equal") and ra.get("equal_to_env_pre"))

    out = {
        "main_runs": len(runs),
        "stage0_runs": len(s0),
        "unique_configs": len(summary),
        "bad_runs": bad_runs,
        "total_main_pkts": tot_main_pkts,
        "total_all_verified_pkts": tot_all_pkts,
        "min_host_ghz_spin": round(min_ghz_spin, 4),
        "min_pmu_running_pct": round(min_pmu, 2),
        "smt_solo_mops": round(smt_solo_mops, 2),
        "restore_edac_zero_delta": restore_ok,
        "configs": summary,
    }
    (LOG_DIR / "summary.json").write_text(json.dumps(out, indent=2))

    print(f"=== MRV-285 AUDIT ===")
    print(f"Main runs: {len(runs)} ({len(summary)} configs) | Stage0: {len(s0)} | Bad: {len(bad_runs)}")
    print(f"Total verified pkts: main={tot_main_pkts:,} | all={tot_all_pkts:,} ({tot_all_pkts/1e9:.2f} B)")
    print(f"min_host_ghz(spin)={min_ghz_spin:.4f} | min_pmu_pct={min_pmu:.2f}% | smt_solo={smt_solo_mops:.2f}M | restore_edac_ok={restore_ok}")
    print("-" * 145)
    print(f"{'Group':10s} {'Topo':9s} {'Opt+Flags':22s} {'WL':8s} {'n':1s} | {'Mpps [min..max]':21s} {'p50/p99':11s} | {'act%':5s} {'actC':5s} {'totC':5s} {'I':5s} {'LD':4s} {'ST':4s} {'SF':4s} {'MIPS':7s} {'SMT%':5s}")
    print("-" * 145)
    for s in summary:
        fl = s["rx_opt"]
        if s["wc_fence"] != "dmb": fl += f"/{s['wc_fence']}"
        if s["rx_demux"]: fl += "+dmx"
        if s["app_rounds"] > 0: fl += f"+a{s['app_rounds']}"
        if s["umwait"] != "off": fl += f"+{s['umwait']}({s['umwait_tsc']})"
        ps = f"{s['p50_us_med']:5.2f}/{s['p99_us_med']:5.2f}" if s["p50_us_med"] is not None else "    -      "
        smts = f"{s['smt_reclaim_pct']:5.1f}" if s["smt_reclaim_pct"] is not None else "  -  "
        print(
            f"{s['group']:10s} {s['topo']:9s} {fl:22s} {s['workload']:8s} {s['n']:1d} | "
            f"{s['mrps_med']:6.2f} [{s['mrps_min']:5.2f}..{s['mrps_max']:5.2f}] {ps:11s} | "
            f"{s['active_busy_pct_med']:5.1f} {s['active_cyc_med']:5.1f} {s['tot_cyc_med']:5.1f} "
            f"{s['instr_med']:5.1f} {s['loads_med']:4.1f} {s['stores_med']:4.1f} {s['ld_sf_med']:4.2f} "
            f"{s['host_mips_med']:7.1f} {smts:5s}"
        )
    if bad_runs:
        print("FAILED AUDIT:", bad_runs)
        sys.exit(1)

if __name__ == "__main__":
    main()
