#!/usr/bin/python3
"""MRV-291 Automated Verification & Summary Audit Script.
Audits every record in `logs/mrv291-2026-11-30/runs.jsonl` and writes `summary.json`.
"""
import collections, json, pathlib, statistics, sys

LOG_DIR = pathlib.Path("/home/hongtao/dev/marvell-mrv291/logs/mrv291-2026-11-30")
RUNS_P = LOG_DIR / "runs.jsonl"
SUM_P = LOG_DIR / "summary.json"


def med(xs):
    return round(statistics.median(xs), 4) if xs else 0.0


def main():
    if not RUNS_P.exists():
        print(f"ERROR: {RUNS_P} missing", file=sys.stderr)
        sys.exit(1)
    recs = [json.loads(ln) for ln in RUNS_P.read_text().splitlines() if ln.strip()]
    groups = collections.defaultdict(list)
    tot_pkts = 0
    bad_cnt = 0
    min_pmu_pct = 100.0
    min_ghz = 99.0

    for r in recs:
        s, c, h, k = r["spec"], r["client"], r["host"], r["card"]
        tot_pkts += c.get("done", 0)
        dist = s.get("dist", "uniform")
        key = f"{s['group']}|{s['app']}|{s['workload']}|{dist}|{s['topo']}|H{s['H']}|W{s['W']}|{s.get('bidir_credit','on')}|{s.get('rate_krps',0.0)}"
        groups[key].append(r)

        errs = []
        for f in ("bad", "lost", "status_err", "val_mismatch"):
            if c.get(f, 0) != 0:
                errs.append(f"cli.{f}={c[f]}")
        if c.get("done", 0) == 0:
            errs.append("cli.done=0")
        for f in ("bad", "torn", "tx_drops", "rejected", "set_err", "mc_errors", "minor_pf", "major_pf"):
            if h.get(f, 0) != 0:
                errs.append(f"host.{f}={h[f]}")
        for f in ("bad_wire", "eth_tx_drops", "sdp_tx_drops", "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf", "rx_pool_leaked", "rx_fatal_err", "card_rx_credit_drops"):
            if k.get(f, 0) != 0:
                errs.append(f"card.{f}={k[f]}")
        pd = r.get("merc_phy_delta") or {}
        if pd.get("rx_crc_errors_phy", 0) != 0:
            errs.append(f"phy_crc={pd['rx_crc_errors_phy']}")
        if pd.get("rx_discards_phy", 0) != 0:
            errs.append(f"phy_disc={pd['rx_discards_phy']}")
        pmu = h.get("pmu") or {}
        if pmu:
            min_pmu_pct = min(min_pmu_pct, pmu.get("min_running_pct", 100.0))
            min_ghz = min(min_ghz, pmu.get("min_ghz", 99.0))
            if pmu.get("min_running_pct", 100.0) < 99.9:
                errs.append(f"host.pmu_pct={pmu.get('min_running_pct')}")
            ghz_floor = 3.20 if s["H"] > 8 else 3.70
            if pmu.get("min_ghz", 4.0) < ghz_floor:
                errs.append(f"host.min_ghz={pmu.get('min_ghz')}")
        cpmu = r.get("card_core_pmu") or {}
        if cpmu:
            min_pmu_pct = min(min_pmu_pct, cpmu.get("min_pct", 100.0))
            if cpmu.get("min_pct", 100.0) < 99.9:
                errs.append(f"card.pmu_pct={cpmu.get('min_pct')}")
        if errs:
            bad_cnt += 1
            print(f"FAIL {key} rep={r['rep']}: {errs}")

    summary = {}
    for key, rs in sorted(groups.items()):
        summary[key] = {
            "n": len(rs),
            "mops_med": med([x["client"]["mops"] for x in rs]),
            "mops_min": round(min(x["client"]["mops"] for x in rs), 4),
            "mops_max": round(max(x["client"]["mops"] for x in rs), 4),
            "tx_gbps_med": med([x["client"]["tx_gbps"] for x in rs]),
            "rx_gbps_med": med([x["client"]["rx_gbps"] for x in rs]),
            "wire_gbps_med": med([x["client"]["tx_gbps"] + x["client"]["rx_gbps"] for x in rs]),
            "p50_us_med": med([x["client"]["p50_us"] for x in rs]),
            "p99_us_med": med([x["client"]["p99_us"] for x in rs]),
            "p999_us_med": med([x["client"]["p999_us"] for x in rs]),
            "w_actual_med": med([x["client"]["w_actual"] for x in rs]),
            "host_busy_pct_med": med([x["host"].get("active_busy_pct", 0.0) for x in rs]),
            "host_busy_ns_med": med([x["host"].get("busy_ns_per_op", x["host"].get("busy_ns_per_req", 0.0)) for x in rs]),
            "host_cyc_med": med([(x["host"].get("pmu") or {}).get("cyc_per_op", 0.0) for x in rs]),
            "host_inst_med": med([(x["host"].get("pmu") or {}).get("inst_per_op", 0.0) for x in rs]),
            "host_ipc_med": med([(x["host"].get("pmu") or {}).get("ipc", 0.0) for x in rs]),
            "host_llc_miss_med": med([(x["host"].get("pmu") or {}).get("llc_miss_per_op", 0.0) for x in rs]),
            "host_wcilf_med": med([(x["host"].get("pmu") or {}).get("wcilf_per_op", 0.0) for x in rs]),
            "host_ddio_pct_med": med([(x["host"].get("pmu") or {}).get("ddio_hit_pct", 100.0) for x in rs]),
            "host_imc_gbps_med": med([(x["host"].get("pmu") or {}).get("imc_gbps", 0.0) for x in rs]),
            "host_min_ghz": round(min((x["host"].get("pmu") or {}).get("min_ghz", 0.0) for x in rs), 3),
            "rx_busy_pct_med": med([x["card"].get("rx_busy_pct_avg", 0.0) for x in rs]),
            "tx_busy_pct_med": med([x["card"].get("tx_busy_pct_avg", 0.0) for x in rs]),
            "lmt_batch_med": med([x["card"].get("avg_lmt_batch", 0.0) for x in rs]),
            "prod_batch_med": med([x["card"].get("avg_prod_batch", 0.0) for x in rs]),
            "tad_exlmn_per_op_med": med([(x.get("tad_delta") or {}).get("tad_req_msh_in_exlmn", 0) / max(1, x["client"]["done"]) for x in rs]),
        }

    SUM_P.write_text(json.dumps(summary, indent=2))
    print(f"Audited {len(recs)} runs across {len(summary)} configs | total_verified_ops={tot_pkts/1e9:.3f} B | min_pmu={min_pmu_pct:.2f}% | min_ghz={min_ghz:.3f} | failed={bad_cnt}")
    if bad_cnt > 0:
        sys.exit(1)

if __name__ == "__main__":
    main()
