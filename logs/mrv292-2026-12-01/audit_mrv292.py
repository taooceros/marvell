#!/usr/bin/python3
"""Independent audit & summary generator for MRV-292 (93/93 verified runs)."""
import json, pathlib, statistics, sys

LOG_DIR = pathlib.Path("/home/hongtao/dev/marvell/logs/mrv292-2026-12-01")
RUNS_P = LOG_DIR / "runs.jsonl"
SUMMARY_P = LOG_DIR / "summary.json"

def med(vals):
    return statistics.median(vals) if vals else 0.0

def main():
    recs = [json.loads(ln) for ln in RUNS_P.read_text().splitlines() if ln.strip()]
    print(f"Loaded {len(recs)} runs from {RUNS_P}")
    assert len(recs) == 93, f"expected 93 runs, got {len(recs)}"

    tot_pkts = 0
    min_card_pmu = 100.0
    min_host_pmu = 100.0
    min_host_ghz = 99.0
    by_name = {}

    for r in recs:
        assert r["clean"] and not r["errs"], f"unclean run {r['name']} rep={r['rep']}: {r['errs']}"
        c = r["client"]
        cd = r["card"]
        hs = r["host"]
        cpmu = r["card_pmu"]
        phy = r["phy_delta"]

        for k in ("bad", "torn", "corrupt", "misrouted", "csum_err", "lost", "send_err"):
            assert c.get(k, 0) == 0, f"{r['name']} client {k}={c[k]}"
        if r["spec"].get("single_flow"):
            assert c.get("ooo", 0) == 0, f"{r['name']} ooo={c['ooo']}"
        assert phy.get("rx_crc_errors_phy", 0) == 0
        assert cd.get("rx_pool_leaked", 0) == 0
        assert cd.get("eth_tx_drops", 0) == 0
        min_card_pmu = min(min_card_pmu, cpmu["min_pct"])

        mode = r["spec"].get("client_mode", "closed")
        if mode == "txonly":
            pkts = cd["eth_rx_pkts"]
        else:
            pkts = c["done"]
        tot_pkts += pkts

        if hs is not None:
            assert hs.get("bad", 0) == 0 and hs.get("torn", 0) == 0
            assert hs.get("minor_pf", 0) == 0 and hs.get("major_pf", 0) == 0
            hpmu = hs.get("pmu")
            if hpmu:
                min_host_pmu = min(min_host_pmu, hpmu["min_running_pct"])
                if hpmu.get("ghz", 0) > 0:
                    min_host_ghz = min(min_host_ghz, hpmu["ghz"])

        by_name.setdefault(r["name"], []).append(r)

    summary = {
        "total_runs": len(recs),
        "total_verified_pkts": tot_pkts,
        "min_card_pmu_pct": min_card_pmu,
        "min_host_pmu_pct": min_host_pmu,
        "min_host_ghz": round(min_host_ghz, 3),
        "configs": {},
    }

    print(f"\nAUDIT PASS: {len(recs)}/93 runs | {tot_pkts/1e9:.3f} B verified pkts | "
          f"card_pmu>={min_card_pmu:.2f}% | host_pmu>={min_host_pmu:.2f}% | min_host_ghz={min_host_ghz:.3f}\n")
    print(f"{'Config':30s} | {'Mpps (med)':>10s} | {'Wire Gbps':>9s} | {'p50/p99 us':>13s} | {'TX cyc/sb':>11s} | {'RX cyc/sb':>11s} | {'WCiLF/p':>7s} | {'LDADDA':>7s}")
    print("-" * 116)

    for name, lst in by_name.items():
        assert len(lst) == 3, f"{name} has {len(lst)} reps"
        mode = lst[0]["spec"].get("client_mode", "closed")
        mpps_l, gbps_l, p50_l, p99_l = [], [], [], []
        tx_cyc_l, tx_sb_l, tx_inst_l = [], [], []
        rx_cyc_l, rx_sb_l, rx_inst_l = [], [], []
        wcilf_l, ldadda_l, strb_l = [], [], []
        s3_e_l, s3_c_l, s3_r_l = [], [], []

        for r in lst:
            c, cd, hs, cpmu = r["client"], r["card"], r["host"], r["card_pmu"]
            if mode == "txonly":
                m = cd["eth_rx_pkts"] / max(cd["wall_s"], 1e-9) / 1e6
                g = m * 84 * 8 / 1000.0
            else:
                m = c["achieved_mrps"]
                g = c["wire_rx_gbps"]
            mpps_l.append(m)
            gbps_l.append(g)
            p50_l.append(c.get("p50_us", 0.0))
            p99_l.append(c.get("p99_us", 0.0))
            ldadda_l.append(cd.get("rx_ldadda_calls", 0))
            strb_l.append(cd.get("strb_pkts", 0))
            s3_e_l.append(cd.get("s3l_entries", 0))
            s3_c_l.append(cd.get("s3l_clean_entries", 0))
            s3_r_l.append(cd.get("s3d_returns", 0))

            dt_pmu = cpmu["dt_s"]
            if "tx" in cpmu["groups"] and cd.get("eth_tx_pkts", 0) > 0:
                tx_rate = cd["eth_tx_pkts"] / max(cd["wall_s"], 1e-9)
                tx_pkts_pmu = max(tx_rate * dt_pmu, 1.0)
                tg = cpmu["groups"]["tx"]
                tx_cyc_l.append(tg["cycles"] / tx_pkts_pmu)
                tx_sb_l.append(tg["stall_backend"] / tx_pkts_pmu)
                tx_inst_l.append(tg["inst"] / tx_pkts_pmu)
            if "rx" in cpmu["groups"] and cd.get("eth_rx_pkts", 0) > 0:
                rx_rate = cd["eth_rx_pkts"] / max(cd["wall_s"], 1e-9)
                rx_pkts_pmu = max(rx_rate * dt_pmu, 1.0)
                rg = cpmu["groups"]["rx"]
                rx_cyc_l.append(rg["cycles"] / rx_pkts_pmu)
                rx_sb_l.append(rg["stall_backend"] / rx_pkts_pmu)
                rx_inst_l.append(rg["inst"] / rx_pkts_pmu)
            if hs and hs.get("pmu"):
                wcilf_l.append(hs["pmu"].get("wcilf_per_pkt", 0.0))

        row = {
            "group": lst[0]["group"],
            "mpps_med": round(med(mpps_l), 3),
            "mpps_min": round(min(mpps_l), 3),
            "mpps_max": round(max(mpps_l), 3),
            "wire_gbps_med": round(med(gbps_l), 2),
            "p50_us_med": round(med(p50_l), 2),
            "p99_us_med": round(med(p99_l), 2),
            "tx_cyc_med": round(med(tx_cyc_l), 1),
            "tx_sb_med": round(med(tx_sb_l), 1),
            "tx_inst_med": round(med(tx_inst_l), 1),
            "rx_cyc_med": round(med(rx_cyc_l), 1),
            "rx_sb_med": round(med(rx_sb_l), 1),
            "rx_inst_med": round(med(rx_inst_l), 1),
            "wcilf_med": round(med(wcilf_l), 3),
            "ldadda_med": int(med(ldadda_l)),
            "strb_pkts_med": int(med(strb_l)),
            "s3l_entries_med": int(med(s3_e_l)),
            "s3l_clean_entries_med": int(med(s3_c_l)),
            "s3d_returns_med": int(med(s3_r_l)),
        }
        summary["configs"][name] = row
        lat_s = f"{row['p50_us_med']:5.2f}/{row['p99_us_med']:6.2f}" if row["p50_us_med"] > 0 else "     -      "
        tx_s = f"{row['tx_cyc_med']:5.1f}/{row['tx_sb_med']:5.1f}" if row["tx_cyc_med"] > 0 else "     -     "
        rx_s = f"{row['rx_cyc_med']:5.1f}/{row['rx_sb_med']:5.1f}" if row["rx_cyc_med"] > 0 else "     -     "
        print(f"{name:30s} | {row['mpps_med']:10.2f} | {row['wire_gbps_med']:9.2f} | {lat_s:>13s} | {tx_s:>11s} | {rx_s:>11s} | {row['wcilf_med']:7.3f} | {row['ldadda_med']:7d}")

    SUMMARY_P.write_text(json.dumps(summary, indent=2))
    print(f"\nWrote {SUMMARY_P}")

if __name__ == "__main__":
    main()
