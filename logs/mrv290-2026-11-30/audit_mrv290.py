#!/usr/bin/python3
"""MRV-290 Comprehensive Self-Verification & Statistical Summary Audit Script."""
import json
import pathlib
import statistics
import sys

LOG_DIR = pathlib.Path(__file__).resolve().parent


def med(xs):
    return statistics.median(xs) if xs else 0.0


def check_record(r):
    c, h, k = r["client"], r["host"], r["card"]
    if r.get("expect_fail_control"):
        if r["client_mode"] == "txonly":
            ov = h.get("bad", 0) + h.get("rx_overwrites", 0) + h.get("rx_lag_overruns", 0)
            return [] if ov > 0 else ["control_did_not_overwrite"]
        bad_tot = (
            c.get("lost", 0)
            + c.get("bad", 0)
            + c.get("corrupt", 0)
            + c.get("misrouted", 0)
            + c.get("csum_err", 0)
            + h.get("rx_lag_overruns", 0)
        )
        return [] if bad_tot > 0 else ["control_did_not_corrupt_or_drop"]

    errs = []
    if c.get("rc", 0) != 0:
        errs.append(f"client.rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0:
        errs.append(f"phy.rx_crc_err={c.get('merc_rx_crc_err_delta')}")
    if c.get("merc_rx_discards_delta", 0) != 0:
        errs.append(f"phy.rx_discards={c.get('merc_rx_discards_delta')}")
    for fld in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        if c.get(fld, 0) != 0:
            errs.append(f"client.{fld}={c.get(fld)}")

    if r["client_mode"] == "poisson" and r["rate_krps"] > 0:
        offered = r["rate_krps"] / 1000.0
        rel_err = abs(r["eff_mrps"] - offered) / offered
        if rel_err > 0.035:
            errs.append(f"poisson.rate_err={rel_err*100:.2f}%")

    for fld in ("bad", "torn", "rx_overwrites", "minor_pf", "major_pf"):
        if h.get(fld, 0) != 0:
            errs.append(f"host.{fld}={h.get(fld)}")
    if r["bidir_credit"] == "on" and h.get("rx_lag_overruns", 0) != 0:
        errs.append(f"host.rx_lag_overruns={h.get('rx_lag_overruns')}")

    if r["client_mode"] == "txonly":
        diff = abs(k.get("eth_rx_pkts", 0) - (h.get("rx_rpcs", 0) + k.get("card_rx_credit_drops", 0)))
        if diff > 2048:
            errs.append(f"txonly.conservation_diff={diff}")
        if r["bidir_credit"] == "on" and k.get("card_rx_credit_drops", 0) == 0:
            errs.append("g3a.no_rx_credit_drops")
    else:
        sent = c.get("sent", -1)
        if c.get("done") != sent or k.get("eth_rx_pkts") != sent or h.get("rx_rpcs") != sent or k.get("eth_tx_pkts") != sent:
            errs.append(
                f"e2e.conservation(sent={sent},done={c.get('done')},"
                f"rx_k={k.get('eth_rx_pkts')},rx_h={h.get('rx_rpcs')},tx_k={k.get('eth_tx_pkts')})"
            )

    if r["group"] == "G3b_tx":
        if h.get("host_tx_credit_stalls", 0) == 0:
            errs.append("g3b.no_tx_credit_stalls")
        if k.get("bar4_credit_pushes", 0) == 0:
            errs.append("g3b.no_bar4_credit_pushes")
    if r["group"] == "G3c_bidir":
        if h.get("host_tx_credit_stalls", 0) == 0:
            errs.append("g3c.no_tx_credit_stalls")
        if k.get("fc_rx_stalls", 0) == 0 and k.get("card_rx_credit_drops", 0) == 0:
            errs.append("g3c.no_rx_backpressure")

    for fld in ("bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err", "eth_imissed", "eth_ierrors"):
        if k.get(fld, 0) != 0:
            errs.append(f"card.{fld}={k.get(fld)}")
    if abs(k.get("rx_pool_run_delta", 0)) > 64:
        errs.append(f"npa.run_delta={k.get('rx_pool_run_delta')}")

    if r.get("host_min_ghz", 0.0) < 3.85:
        errs.append(f"host_min_ghz={r.get('host_min_ghz')}")

    hp = h.get("pmu") or {}
    if (
        r.get("card_tad_min_pct", 0.0) < 99.9
        or r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9
        or r.get("host_pmu_min_pct", 0.0) < 99.9
        or hp.get("min_running_pct", 0.0) < 99.9
    ):
        errs.append(
            f"pmu_pct={r.get('card_tad_min_pct')}/{r.get('card_core_pmu',{}).get('min_pct')}/{r.get('host_pmu_min_pct')}"
        )
    return errs


def main():
    runs_p = LOG_DIR / "runs.jsonl"
    if not runs_p.exists():
        print("runs.jsonl not found yet")
        sys.exit(1)

    runs = [json.loads(ln) for ln in runs_p.read_text().splitlines() if ln.strip()]
    s0_p = LOG_DIR / "stage0_gate.json"
    s0 = json.loads(s0_p.read_text()).get("runs", []) if s0_p.exists() else []

    bad_runs = []
    tot_main_pkts = 0
    tot_verified_pkts = 0
    min_ghz = 99.0
    min_pmu = 100.0

    for idx, r in enumerate(runs):
        errs = check_record(r)
        if errs:
            bad_runs.append({"idx": idx, "group": r["group"], "rep": r["rep"], "errs": errs})
        c, h, k = r["client"], r["host"], r["card"]
        pkts = k.get("eth_rx_pkts", 0) if r["client_mode"] == "txonly" else c.get("sent", 0)
        tot_main_pkts += pkts
        if not r.get("expect_fail_control"):
            tot_verified_pkts += pkts
            if r.get("host_min_ghz", 0.0) > 0:
                min_ghz = min(min_ghz, r["host_min_ghz"])
            hp = h.get("pmu") or {}
            min_pmu = min(
                min_pmu,
                r.get("card_tad_min_pct", 100.0),
                r.get("card_core_pmu", {}).get("min_pct", 100.0),
                r.get("host_pmu_min_pct", 100.0),
                hp.get("min_running_pct", 100.0),
            )

    groups = {}
    for r in runs:
        key = (
            r["group"],
            r["topo"],
            r["rx_engine"],
            r["rx_opt"],
            r["bidir_credit"],
            r["credit_stride"],
            r["rx_full_policy"],
            r["rx_ring_slots"],
            r["bar4_slots_cap"],
            r["tx_delay_ns"],
            r["workload_mode"],
            r["client_mode"],
            r["workload"],
            r["window"],
            r["rate_krps"],
            bool(r.get("expect_fail_control")),
        )
        groups.setdefault(key, []).append(r)

    summary = []
    for key, rs in groups.items():
        (
            grp, topo, eng, opt, bc, st, rfp, rring, bcap, tdel,
            wmode, cmode, wl, win, rate, ctrl
        ) = key
        mrps = [x["eff_mrps"] for x in rs]
        host_mpps = [x["host"].get("rx_mpps", 0.0) for x in rs]
        p50 = [x["client"]["p50_us"] for x in rs if cmode != "txonly" and not ctrl]
        p95 = [x["client"]["p95_us"] for x in rs if cmode != "txonly" and not ctrl]
        p99 = [x["client"]["p99_us"] for x in rs if cmode != "txonly" and not ctrl]
        p999 = [x["client"]["p999_us"] for x in rs if cmode != "txonly" and not ctrl]
        act_pct = [x.get("eff_active_busy_pct", x["host"]["active_busy_pct"]) for x in rs]
        busy_ns = [x["host"]["busy_ns_per_pkt"] for x in rs]
        act_c = [x["active_cyc_per_pkt"] for x in rs]
        tot_c = [(x["host"].get("pmu") or {}).get("cycles_per_pkt", 0.0) for x in rs]
        ins = [(x["host"].get("pmu") or {}).get("instr_per_pkt", 0.0) for x in rs]
        wcilf = [(x["host"].get("pmu") or {}).get("wcilf_per_pkt", 0.0) for x in rs]
        ddio = [(x["host"].get("pmu") or {}).get("ddio_hit_pct", 0.0) for x in rs]
        ghz = [(x["host"].get("pmu") or {}).get("ghz", 0.0) for x in rs]

        tx_stalls = [x["host"].get("host_tx_credit_stalls", 0) for x in rs]
        rx_cred_wr = [x["host"].get("host_rx_credit_writes", 0) for x in rs]
        b4_reloads = [x["host"].get("bar4_credit_reloads", 0) for x in rs]
        b4_pushes = [x["card"].get("bar4_credit_pushes", 0) for x in rs]
        fc_rx_st = [x["card"].get("fc_rx_stalls", 0) for x in rs]
        rx_drops = [x["card"].get("card_rx_credit_drops", 0) for x in rs]
        eth_rx = [x["card"].get("eth_rx_pkts", 0) for x in rs]
        host_rx = [x["host"].get("rx_rpcs", 0) for x in rs]
        bad_tot = [
            x["client"].get("bad", 0)
            + x["client"].get("corrupt", 0)
            + x["client"].get("misrouted", 0)
            + x["client"].get("lost", 0)
            + x["host"].get("bad", 0)
            + x["host"].get("rx_overwrites", 0)
            + x["host"].get("rx_lag_overruns", 0)
            for x in rs
        ]

        summary.append({
            "group": grp,
            "topo": topo,
            "rx_engine": eng,
            "rx_opt": opt,
            "bidir_credit": bc,
            "credit_stride": st,
            "rx_full_policy": rfp,
            "rx_ring_slots": rring,
            "bar4_slots_cap": bcap,
            "tx_delay_ns": tdel,
            "workload_mode": wmode,
            "client_mode": cmode,
            "workload": wl,
            "window": win,
            "rate_krps": rate,
            "expect_fail_control": ctrl,
            "n": len(rs),
            "mrps_med": round(med(mrps), 4),
            "mrps_min": round(min(mrps), 4),
            "mrps_max": round(max(mrps), 4),
            "host_rx_mpps_med": round(med(host_mpps), 4),
            "p50_us_med": round(med(p50), 2) if p50 else None,
            "p95_us_med": round(med(p95), 2) if p95 else None,
            "p99_us_med": round(med(p99), 2) if p99 else None,
            "p999_us_med": round(med(p999), 2) if p999 else None,
            "active_busy_pct_med": round(med(act_pct), 2),
            "busy_ns_med": round(med(busy_ns), 3),
            "active_cyc_med": round(med(act_c), 2),
            "tot_cyc_med": round(med(tot_c), 2),
            "instr_med": round(med(ins), 2),
            "wcilf_per_pkt_med": round(med(wcilf), 4),
            "ddio_hit_pct_med": round(med(ddio), 2),
            "ghz_med": round(med(ghz), 3),
            "host_tx_credit_stalls_med": int(med(tx_stalls)),
            "host_rx_credit_writes_med": int(med(rx_cred_wr)),
            "bar4_credit_reloads_med": int(med(b4_reloads)),
            "bar4_credit_pushes_med": int(med(b4_pushes)),
            "fc_rx_stalls_med": int(med(fc_rx_st)),
            "card_rx_credit_drops_med": int(med(rx_drops)),
            "eth_rx_pkts_med": int(med(eth_rx)),
            "host_rx_rpcs_med": int(med(host_rx)),
            "total_errors_or_overwrites_med": int(med(bad_tot)),
            "total_errors_or_overwrites_min": int(min(bad_tot)),
            "total_errors_or_overwrites_max": int(max(bad_tot)),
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
        "total_verified_pkts": tot_verified_pkts,
        "min_host_ghz": round(min_ghz, 4) if min_ghz < 99.0 else None,
        "min_pmu_running_pct": round(min_pmu, 2),
        "restore_edac_zero_delta": restore_ok,
        "configs": summary,
    }
    (LOG_DIR / "summary.json").write_text(json.dumps(out, indent=2))

    print("=== MRV-290 AUDIT ===")
    print(f"Main runs: {len(runs)} ({len(summary)} configs) | Stage0: {len(s0)} | Bad: {len(bad_runs)}")
    print(f"Total main pkts: {tot_main_pkts:,} | Verified non-control pkts: {tot_verified_pkts:,} ({tot_verified_pkts/1e9:.2f} B)")
    print(f"min_host_ghz={out['min_host_ghz']} | min_pmu_pct={min_pmu:.2f}% | restore_edac_ok={restore_ok}")
    print("-" * 148)
    print(
        f"{'Group':10s} {'Topo':9s} {'Credit':8s} {'WL':8s} {'n':2s} | "
        f"{'Mpps [min..max]':23s} {'p50/p99/p999':18s} | "
        f"{'act%':5s} {'actC':5s} {'wcilf':6s} {'txSt':10s} {'rxSt/Drp':11s} {'b4Push':8s} {'err/ovw':9s}"
    )
    print("-" * 148)
    for s in summary:
        tag = f"{s['bidir_credit']}@{s['credit_stride']}"
        lat = (
            f"{s['p50_us_med']:.2f}/{s['p99_us_med']:.2f}/{s['p999_us_med']:.1f}"
            if s["p50_us_med"] is not None
            else ("CTRL-FAIL" if s["expect_fail_control"] else "txonly")
        )
        rxsd = s["card_rx_credit_drops_med"] if s["card_rx_credit_drops_med"] > 0 else s["fc_rx_stalls_med"]
        print(
            f"{s['group']:10s} {s['topo']:9s} {tag:8s} {s['workload']:8s} {s['n']:2d} | "
            f"{s['mrps_med']:6.2f} [{s['mrps_min']:5.2f}..{s['mrps_max']:5.2f}]  {lat:18s} | "
            f"{s['active_busy_pct_med']:5.1f} {s['active_cyc_med']:5.1f} {s['wcilf_per_pkt_med']:6.4f} "
            f"{s['host_tx_credit_stalls_med']:10d} {rxsd:11d} {s['bar4_credit_pushes_med']:8d} "
            f"{s['total_errors_or_overwrites_med']:9d}"
        )

    if bad_runs:
        print("\nFAILED AUDIT:", json.dumps(bad_runs, indent=2))
        sys.exit(1)
    if restore_p.exists() and not restore_ok:
        print("\nFAILED AUDIT: restore_audit.json EDAC check did not pass!")
        sys.exit(1)
    print("\nAUDIT PASSED 100%!")


if __name__ == "__main__":
    main()
