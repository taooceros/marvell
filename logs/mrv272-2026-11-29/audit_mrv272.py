#!/usr/bin/env python3
"""Self-verification audit for MRV-272 (MRV-37 automatic review retired).

Audits EVERY raw record in runs.jsonl & stage0_wire_verify.json against all
correctness, zero-fault, non-multiplexed PMU, clock, and wire-parity gates,
and prints exact n=3 medians and ranges for every reported number.
"""
import json
import statistics
import sys
from pathlib import Path

LOG_DIR = Path(__file__).resolve().parent
RUNS_PATH = LOG_DIR / "runs.jsonl"
STAGE0_PATH = LOG_DIR / "stage0_wire_verify.json"


def main():
    # 1. Audit Stage 0 wire verification
    s0 = json.loads(STAGE0_PATH.read_text())
    print(f"=== STAGE 0 WIRE VERIFICATION ({len(s0)} configs) ===")
    for item in s0:
        v = item["verify"]
        ok = (
            item["ok"] is True
            and item["phy_crc_err"] == 0
            and item["card_corrupt"] == 0
            and item["card_ooo"] == 0
            and item["card_eth_hw_err"] == 0
            and v["rx"] == v["want"]
            and v["len_ok"] == v["want"]
            and v["seq_ok"] == v["want"]
            and v["tag_ok"] == v["want"]
            and v["bit47_zero_phase1"] > 0
            and v["bit47_one_phase1"] > 0
            and v["bit47_zero_phase0"] > 0
            and v["bit47_one_phase0"] > 0
            and (v["bit47_zero_phase1"] + v["bit47_one_phase1"] + v["bit47_zero_phase0"] + v["bit47_one_phase0"]) == v["want"]
        )
        print(
            f"  {item['name']:24s} want={v['want']} rx={v['rx']} len={v['len_ok']} seq={v['seq_ok']} tag={v['tag_ok']} "
            f"p1={v['bit47_zero_phase1']}/{v['bit47_one_phase1']} p0={v['bit47_zero_phase0']}/{v['bit47_one_phase0']} "
            f"par={item['card_partial']} crc={item['phy_crc_err']} ok={ok}"
        )
        if not ok:
            sys.exit(f"FAIL Stage 0: {item['name']}")

    # 2. Audit main runs.jsonl
    recs = [json.loads(line) for line in RUNS_PATH.read_text().splitlines() if line.strip()]
    print(f"\n=== MAIN RUNS AUDIT ({len(recs)} records) ===")
    fails = []
    retries_tot = 0
    crc_seen_tot = 0
    host_ghzs, mesh_ghzs, card_ghzs = [], [], []
    by_exp = {}
    for idx, r in enumerate(recs):
        by_exp.setdefault(r["exp"], []).append(r)
        c = r["card"]
        hp = r["host_pmu"]
        cp = c["pmu"]
        host_ghzs.append(hp["cpu_ghz"])
        mesh_ghzs.append(hp["mesh_ghz"])
        card_ghzs.append(cp["avg_ghz"])
        retries_tot += r.get("lane3_crc_retries", 0)
        crc_seen_tot += r.get("lane3_crc_seen", 0)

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
        if r["tx_mode"] != "none":
            checks["eth_hw_err"] = c["eth_hw_err"] == 0
            checks["eth_eq_taken"] = (c["eth_hw_pkts"] == c["eth_sw_win"] == c["taken_win"])
            checks["merc_rx_ge"] = r["merc_rx_pkts_total"] >= c["eth_hw_pkts"]
            checks["merc_crc_0"] = r["merc_crc_err"] == 0
        bad_k = [k for k, v in checks.items() if not v]
        if bad_k:
            fails.append((idx, r["exp"], r["rep"], bad_k))

    print(f"Total verified: {len(recs) - len(fails)}/{len(recs)}")
    print(f"Unique configs: {len(by_exp)} (reps per cfg: {sorted({len(v) for v in by_exp.values()})})")
    print(f"Lane-3 DAC CRC retries: {retries_tot} (raw CRC frames skipped: {crc_seen_tot})")
    print(f"Host cpu40 GHz : min={min(host_ghzs):.3f} med={statistics.median(host_ghzs):.3f} max={max(host_ghzs):.3f}")
    print(f"Host mesh GHz  : min={min(mesh_ghzs):.4f} med={statistics.median(mesh_ghzs):.4f} max={max(mesh_ghzs):.4f}")
    print(f"Card core GHz  : min={min(card_ghzs):.3f} med={statistics.median(card_ghzs):.3f} max={max(card_ghzs):.3f}")

    if fails:
        print("\nFAILURES:")
        for f in fails:
            print(" ", f)
        sys.exit(1)

    print("\n=== PER-CONFIG MEDIANS [min..max] ===")
    hdr = (
        f"{'exp':30s} | {'Mpps':>6s} {'[min..max]':>13s} | {'Gbps':>5s} | "
        f"{'p50ns':>7s} {'p99ns':>7s} {'p999ns':>7s} | "
        f"{'avgK':>5s} {'emp':>5s} {'l1r':>4s} {'l2i':>4s} {'EXL':>4s} {'CHA':>5s} {'u4%':>5s} {'par':>6s}"
    )
    print(hdr)
    print("-" * len(hdr))
    for exp, rs in by_exp.items():
        mp = [r["mpps"] for r in rs]
        gb = statistics.median(r["gbps"] for r in rs)
        p50 = statistics.median(r["p50_ns"] for r in rs)
        p99 = statistics.median(r["p99_ns"] for r in rs)
        p999 = statistics.median(r["p999_ns"] for r in rs)
        ak = statistics.median(r["card"]["batch_hist"]["avg_k"] for r in rs)
        emp = statistics.median(r["empty_polls_per_pkt"] for r in rs)
        l1r = statistics.median(r["l1d_refill_per_pkt"] for r in rs)
        l2i = statistics.median(r["l2d_inval_per_pkt"] for r in rs)
        exl = statistics.median(r["exlmn_per_pkt"] for r in rs)
        cha = statistics.median(r["host_pmu"]["cha_wcilf_occ_avg"] for r in rs)
        u4 = statistics.median(r["card"]["burst_pct"] for r in rs)
        par = int(statistics.median(r["card"]["partial_win"] for r in rs))
        print(
            f"{exp:30s} | {statistics.median(mp):6.2f} [{min(mp):5.2f}..{max(mp):5.2f}] | {gb:5.2f} | "
            f"{p50:7.1f} {p99:7.1f} {p999:7.1f} | "
            f"{ak:5.2f} {emp:5.2f} {l1r:4.2f} {l2i:4.2f} {exl:4.2f} {cha:5.1f} {u4:5.1f} {par:6d}"
        )


if __name__ == "__main__":
    main()
