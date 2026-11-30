#!/usr/bin/env python3
"""Self-verification audit for MRV-288 (MRV-37 automatic review retired).

Audits EVERY raw record in runs.jsonl (and optional stage0_wire_verify.json / extra.jsonl)
against correctness, zero-fault, non-multiplexed PMU, wire-parity, and WFE hardware-wakeup
(`wfe_watchdog_kicks_win == 0`) gates, and prints exact medians + [min..max] ranges.
"""

import argparse
import json
import statistics
import sys
from pathlib import Path

LOG_DIR = Path(__file__).resolve().parent


def audit_stage0(path: Path):
    if not path.exists():
        print(f"=== STAGE 0: {path.name} not present (skipped) ===")
        return
    s0 = json.loads(path.read_text())
    print(f"=== STAGE 0 WIRE VERIFICATION ({len(s0)} configs) ===")
    for item in s0:
        v = item["verify"]
        ok = (
            item["ok"] is True
            and item["phy_crc_err"] == 0
            and item["host_lost"] == 0
            and item["card_corrupt"] == 0
            and item["card_ooo"] == 0
            and item["card_eth_hw_err"] == 0
            and item["wfe_watchdog_kicks_win"] == 0
            and v["rx"] == v["want"]
            and v["len_ok"] == v["want"]
            and v["seq_ok"] == v["want"]
            and v["tag_ok"] == v["want"]
            and v["phase1_cnt"] > 0
            and v["phase0_cnt"] > 0
        )
        print(
            f"  {item['name']:26s} rx={v['rx']}/{v['want']} seq={v['seq_ok']} tag={v['tag_ok']} "
            f"p1/p0={v['phase1_cnt']}/{v['phase0_cnt']} wfe={item['wfe_sleeps_win']} "
            f"wd={item['wfe_watchdog_kicks_win']} ivac={item['dc_civac_win']} crc={item['phy_crc_err']} ok={ok}"
        )
        if not ok:
            sys.exit(f"FAIL Stage 0: {item['name']}")


def audit_jsonl(path: Path, allow_watchdog_kicks: bool):
    recs = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    print(f"\n=== AUDIT {path.name} ({len(recs)} records) ===")
    fails = []
    retries_tot = 0
    crc_seen_tot = 0
    fcg_tot = 0
    wd_tot = 0
    host_ghzs, mesh_ghzs = [], []
    spin_card_ghzs = []
    by_exp = {}
    for idx, r in enumerate(recs):
        by_exp.setdefault(r["exp"], []).append(r)
        c = r["card"]
        hp = r["host_pmu"]
        cp = c["pmu"]
        host_ghzs.append(hp["cpu_ghz"])
        mesh_ghzs.append(hp["mesh_ghz"])
        if "ldxr-wfe" not in r["wait_mode"]:
            spin_card_ghzs.append(cp["avg_ghz"])
        retries_tot += r.get("lane3_crc_retries", 0)
        crc_seen_tot += r.get("lane3_crc_seen", 0)
        fcg_tot += c.get("fc_gate_stalls_win", 0)
        wd_tot += c.get("wfe_watchdog_kicks_win", 0)

        checks = {
            "verified": r.get("verified") is True,
            "lost": r["lost"] == 0,
            "bad": r["bad"] == 0,
            "torn": r["torn"] == 0,
            "ooo": r["ooo"] == 0,
            "minor_pf": r["minor_pf"] == 0,
            "major_pf": r["major_pf"] == 0,
            "card_corrupt": c["corrupt"] == 0,
            "card_ooo": c["ooo"] == 0,
            "host_pmu_100": r["host_min_pct"] >= 99.999 and hp["min_running_pct"] >= 99.999,
            "card_pmu_100": cp["min_running_pct"] >= 99.999,
            "taken_pos": c["taken_win"] > 0,
        }
        if not allow_watchdog_kicks:
            checks["wd_kicks_0"] = c.get("wfe_watchdog_kicks_win", 0) == 0
        if r.get("tx_mode", "vec4") != "none":
            checks["eth_hw_err"] = c["eth_hw_err"] == 0
            checks["eth_eq_taken"] = (c["eth_hw_pkts"] == c["eth_sw_win"] == c["taken_win"])
            checks["merc_rx_ge"] = r["merc_rx_pkts_total"] >= c["eth_hw_pkts"]
            checks["merc_crc_0"] = r["merc_crc_err"] == 0
        bad_k = [k for k, v in checks.items() if not v]
        if bad_k:
            fails.append((idx, r["exp"], r["rep"], bad_k))

    print(f"Total verified : {len(recs) - len(fails)}/{len(recs)}")
    print(f"Unique configs : {len(by_exp)} (reps per cfg: {sorted({len(v) for v in by_exp.values()})})")
    print(f"Lane-3 retries : {retries_tot} (raw CRC frames skipped: {crc_seen_tot})")
    print(f"fc_mem stalls  : {fcg_tot}")
    print(f"WFE wd kicks   : {wd_tot} (across all windows)")
    print(f"Host cpu40 GHz : min={min(host_ghzs):.3f} med={statistics.median(host_ghzs):.3f} max={max(host_ghzs):.3f}")
    print(f"Host mesh GHz  : min={min(mesh_ghzs):.4f} med={statistics.median(mesh_ghzs):.4f} max={max(mesh_ghzs):.4f}")
    if spin_card_ghzs:
        print(f"Card spin GHz  : min={min(spin_card_ghzs):.3f} med={statistics.median(spin_card_ghzs):.3f} max={max(spin_card_ghzs):.3f}")

    if fails:
        print("\nFAILURES:")
        for f in fails:
            print(" ", f)
        sys.exit(1)

    print("\n=== PER-CONFIG MEDIANS [min..max] ===")
    hdr = (
        f"{'exp':38s} | {'Mpps':>6s} {'[min..max]':>13s} | "
        f"{'p50ns':>7s} {'p99ns':>7s} | "
        f"{'GHz':>4s} {'cyc':>5s} {'inst':>5s} {'l2i':>4s} {'EXL':>4s} {'rty':>4s} "
        f"{'dss':>4s} {'wfe':>5s} {'wd':>3s} {'CHA':>4s}"
    )
    print(hdr)
    print("-" * len(hdr))
    for exp, rs in by_exp.items():
        mp = [r["mpps"] for r in rs]
        p50 = statistics.median(r["p50_ns"] for r in rs)
        p99 = statistics.median(r["p99_ns"] for r in rs)
        ghz = statistics.median(r["card"]["pmu"]["avg_ghz"] for r in rs)
        cyc = statistics.median(r["cyc_per_pkt"] for r in rs)
        ins = statistics.median(r["inst_per_pkt"] for r in rs)
        l2i = statistics.median(r["l2d_inval_per_pkt"] for r in rs)
        exl = statistics.median(r["exlmn_per_pkt"] for r in rs)
        rty = statistics.median(r["tad_retry_per_pkt"] for r in rs)
        dss = statistics.median(r["dss_rd_per_pkt"] for r in rs)
        wfe = statistics.median(r["wfe_sleeps_per_pkt"] for r in rs)
        wd = sum(r["card"]["wfe_watchdog_kicks_win"] for r in rs)
        cha = statistics.median(r["host_pmu"]["cha_wcilf_occ_avg"] for r in rs)
        print(
            f"{exp:38s} | {statistics.median(mp):6.2f} [{min(mp):5.2f}..{max(mp):5.2f}] | "
            f"{p50:7.1f} {p99:7.1f} | "
            f"{ghz:4.2f} {cyc:5.1f} {ins:5.1f} {l2i:4.2f} {exl:4.2f} {rty:4.2f} "
            f"{dss:4.2f} {wfe:5.2f} {wd:3d} {cha:4.1f}"
        )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--file", default="runs.jsonl")
    ap.add_argument("--allow-wd-kicks", action="store_true",
                    help="Allow wfe_watchdog_kicks_win > 0 (e.g. if auditing negative-control non-waking WFE)")
    args = ap.parse_args()

    audit_stage0(LOG_DIR / "stage0_wire_verify.json")
    audit_jsonl(LOG_DIR / args.file, args.allow_wd_kicks)


if __name__ == "__main__":
    main()
