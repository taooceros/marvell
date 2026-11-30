#!/usr/bin/python3
"""MRV-284 Comprehensive Self-Verification & Statistical Summary Audit Script."""
import json, pathlib, statistics, sys

LOG_DIR = pathlib.Path("/home/hongtao/dev/marvell-mrv284/logs/mrv284-2026-11-30")

def med(xs):
    return statistics.median(xs)

def check_record(r):
    c, h, k = r["client"], r["host"], r["card"]
    errs = []
    if c.get("rc", 0) != 0: errs.append(f"rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"crc={c.get('merc_rx_crc_err_delta')}")
    if c.get("merc_rx_discards_delta", 0) != 0: errs.append(f"disc={c.get('merc_rx_discards_delta')}")
    for f in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        if c.get(f, 0) != 0: errs.append(f"c.{f}={c.get(f)}")
    for f in ("bad", "torn", "tx_drops", "minor_pf", "major_pf"):
        if h.get(f, 0) != 0: errs.append(f"h.{f}={h.get(f)}")
    for f in ("bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err", "eth_imissed", "eth_ierrors"):
        if k.get(f, 0) != 0: errs.append(f"k.{f}={k.get(f)}")
    if abs(k.get("rx_pool_run_delta", 0)) > 64:
        errs.append(f"npa_delta={k.get('rx_pool_run_delta')}")
    if c.get("done", 0) >= 1000:
        if r["workload"] == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
            errs.append(f"hit={h.get('flow_hit_pct')}")
        if r["workload"] == "synflood" and h.get("flow_miss_pct", 0.0) < 99.5:
            errs.append(f"miss={h.get('flow_miss_pct')}")
    if r.get("host_min_ghz", 0.0) < 3.85:
        errs.append(f"ghz={r.get('host_min_ghz')}")
    hp = h.get("pmu") or {}
    if (r.get("card_tad_min_pct", 0.0) < 99.9 or
        r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9 or
        r.get("host_pmu_min_pct", 0.0) < 99.9 or
        hp.get("min_running_pct", 0.0) < 99.9):
        errs.append("pmu_multiplexed")
    return errs

def main():
    runs = [json.loads(ln) for ln in (LOG_DIR / "runs.jsonl").read_text().splitlines() if ln.strip()]
    s0 = json.loads((LOG_DIR / "stage0_gate.json").read_text()) if (LOG_DIR / "stage0_gate.json").exists() else []
    s0v2 = json.loads((LOG_DIR / "stage0_v2_gate.json").read_text()) if (LOG_DIR / "stage0_v2_gate.json").exists() else []

    bad_runs = []
    tot_main_pkts = 0
    min_ghz = 99.0
    min_pmu = 100.0
    for idx, r in enumerate(runs):
        e = check_record(r)
        if e:
            bad_runs.append((idx, e))
        tot_main_pkts += r["client"].get("done", 0)
        min_ghz = min(min_ghz, r.get("host_min_ghz", 99.0))
        min_pmu = min(
            min_pmu,
            r.get("card_tad_min_pct", 100.0),
            r.get("card_core_pmu", {}).get("min_pct", 100.0),
            r.get("host_pmu_min_pct", 100.0),
            (r["host"].get("pmu") or {}).get("min_running_pct", 100.0),
        )

    tot_s0_pkts = sum(r["client"].get("done", 0) for r in s0 + s0v2 if not check_record(r))
    tot_all_pkts = tot_main_pkts + tot_s0_pkts

    # Group main runs by config key
    groups = {}
    for r in runs:
        key = (
            r.get("group", ""), r["topo"], r["card_profile"], r["opt_level"], r["workload"],
            r["host_cores"], r["threads"], r["window"], r["dst_ip_only"], r["pipe_emit"], r["cqe_compress"]
        )
        groups.setdefault(key, []).append(r)

    summary = []
    for key, rs in groups.items():
        grp, topo, cprof, opt, wl, hc, thr, win, dip, pe, cc = key
        mrps = [x["eff_mrps"] for x in rs]
        p50 = [x["client"]["p50_us"] for x in rs]
        p99 = [x["client"]["p99_us"] for x in rs]
        mean_us = [x["client"].get("mean_us", x["client"]["p50_us"]) for x in rs]
        hC = [x["host_all_cores_cycles_per_req"] for x in rs]
        hI = [(x["host"].get("pmu") or {}).get("instr_per_req", 0.0) for x in rs]
        hIPC = [(x["host"].get("pmu") or {}).get("ipc", 0.0) for x in rs]
        hSF = [(x["host"].get("pmu") or {}).get("ld_blocks_sf_per_req", 0.0) for x in rs]
        hB = [x["host"]["busy_ns_per_req"] for x in rs]
        hPct = [x["host_busy_pct"] for x in rs]
        ddio = [(x["host"].get("pmu") or {}).get("ddio_hit_pct", 0.0) for x in rs]
        wcilf = [(x["host"].get("pmu") or {}).get("cha_ia_wcilf", 0) / max(x["host"].get("tx_rpcs", 1), 1) for x in rs]
        llcm = [(x["host"].get("pmu") or {}).get("llc_load_misses", 0) / max(x["host"].get("tx_rpcs", 1), 1) for x in rs]
        rxC = [x["card_group_per_rpc"].get("rx", {}).get("cycles", 0.0) for x in rs]
        txC = [x["card_group_per_rpc"].get("tx", {}).get("cycles", 0.0) for x in rs]
        K_bar4 = [x["card"].get("avg_lmt_batch", 0.0) for x in rs]
        rx_busy = [x["card"].get("rx_busy_pct_avg", 0.0) for x in rs]
        tx_busy = [
            (sum(v for v in x["card"].get("per_core_tx_busy_pct", []) if v > 0) / max(x["card"].get("n_tx", 1), 1))
            for x in rs
        ]
        tad_exl = [x["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(x["card"].get("rpcs_out", 1), 1) for x in rs]
        w_act = [x["eff_mrps"] * x["client"].get("mean_us", x["client"]["p50_us"]) for x in rs]
        m_mrps = round(med(mrps), 3)
        # Pure 64 B L2 frame = 84 B on wire (7B preamble + 1B SFD + 64B L2 + 12B IFG) = 672 bits/pkt
        wire_gbps = round(m_mrps * 0.672, 2)
        summary.append({
            "group": grp, "topo": topo, "card_profile": cprof, "opt_level": opt,
            "workload": wl, "host_cores": hc, "threads": thr, "window": win,
            "dst_ip_only": dip, "pipe_emit": pe, "cqe_compress": cc, "n": len(rs),
            "mrps_med": m_mrps, "mrps_min": round(min(mrps), 3), "mrps_max": round(max(mrps), 3),
            "wire_gbps_med": wire_gbps,
            "p50_us_med": round(med(p50), 2), "p99_us_med": round(med(p99), 2),
            "mean_us_med": round(med(mean_us), 2), "w_actual_med": round(med(w_act), 1),
            "hC_med": round(med(hC), 1), "hI_med": round(med(hI), 1),
            "hIPC_med": round(med(hIPC), 2), "hSF_med": round(med(hSF), 3),
            "hB_ns_med": round(med(hB), 2), "hBusy_pct_med": round(med(hPct), 1),
            "ddio_pct_med": round(med(ddio), 2), "wcilf_med": round(med(wcilf), 3),
            "llcm_med": round(med(llcm), 5),
            "rxC_med": round(med(rxC), 1), "txC_med": round(med(txC), 1),
            "rx_busy_pct_med": round(med(rx_busy), 1), "tx_busy_pct_med": round(med(tx_busy), 1),
            "K_bar4_med": round(med(K_bar4), 1), "tad_exl_med": round(med(tad_exl), 2),
        })

    restore_path = LOG_DIR / "restore_audit.json"
    restore_ok = False
    if restore_path.exists():
        ra = json.loads(restore_path.read_text())
        restore_ok = bool(ra.get("equal") and ra.get("equal_to_env_pre"))

    out = {
        "main_runs": len(runs),
        "stage0_runs": len(s0),
        "stage0_v2_runs": len(s0v2),
        "unique_configs": len(summary),
        "bad_runs": bad_runs,
        "total_main_pkts": tot_main_pkts,
        "total_all_verified_pkts": tot_all_pkts,
        "min_host_ghz": round(min_ghz, 4),
        "min_pmu_running_pct": round(min_pmu, 2),
        "restore_edac_zero_delta": restore_ok,
        "configs": summary,
    }
    (LOG_DIR / "summary.json").write_text(json.dumps(out, indent=2))

    print(f"=== MRV-284 AUDIT ===")
    print(f"Main runs: {len(runs)} ({len(summary)} configs) | Stage0: {len(s0)} + {len(s0v2)} | Bad: {len(bad_runs)}")
    print(f"Total verified pkts: main={tot_main_pkts:,} | all={tot_all_pkts:,} ({tot_all_pkts/1e9:.2f} B)")
    print(f"min_host_ghz={min_ghz:.4f} | min_pmu_pct={min_pmu:.2f}% | restore_edac_ok={restore_ok}")
    print("-" * 124)
    print(f"{'Group':11s} {'Topo':9s} {'Opt':4s} {'WL':8s} {'H':1s} {'W':4s} {'Flags':11s} {'n':1s} | {'Mpps [min..max]':22s} {'p50/p99':12s} | {'hC':5s} {'hI':5s} {'IPC':4s} {'SF':5s} {'hB':6s} {'H%':5s}")
    print("-" * 124)
    for s in summary:
        fl = []
        if s["dst_ip_only"]: fl.append("ip")
        if not s["pipe_emit"]: fl.append("nP")
        fl.append("CC1" if s["cqe_compress"] else "CC0")
        fstr = ",".join(fl)
        print(
            f"{s['group']:11s} {s['topo']:9s} {s['opt_level']:4s} {s['workload']:8s} {s['host_cores']:1d} {s['window']:4d} {fstr:11s} {s['n']:1d} | "
            f"{s['mrps_med']:6.2f} [{s['mrps_min']:5.2f}..{s['mrps_max']:5.2f}] {s['p50_us_med']:5.2f}/{s['p99_us_med']:5.2f} | "
            f"{s['hC_med']:5.1f} {s['hI_med']:5.1f} {s['hIPC_med']:4.2f} {s['hSF_med']:5.3f} {s['hB_ns_med']:5.2f}ns {s['hBusy_pct_med']:5.1f}"
        )
    if bad_runs:
        print("FAILED AUDIT:", bad_runs)
        sys.exit(1)

if __name__ == "__main__":
    main()
