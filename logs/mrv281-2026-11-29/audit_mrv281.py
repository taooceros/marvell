#!/usr/bin/python3
"""MRV-281 Complete Self-Verification & Statistical Summary Script.

Audits every raw record in stage0_bottleneck_gate.json and runs.jsonl against:
  - zero wire/client/host/card errors (bad, status_err, val_mismatch, lost, send_err,
    get_misses, set_err, rejected, torn, drops, PHY CRC/discards, minor_pf/major_pf)
  - 50% GET / 50% SET mix fidelity (47..53% when done >= 2000) & 2 MiB MFD_HUGETLB active
  - zero-writeback vs NC strb integrity (sg2_u8 strb_pkts == 0; small sg2 strb_pkts > 0)
  - open-loop Poisson offered-rate fidelity (|achieved - offered| / offered <= 2.5%, zero lost)
  - 100.0% (>=99.9%) non-multiplexed PMU across all 4 domains (Host CPU/Uncore, Card TAD, Card Core)
  - host_min_ghz >= 3.85 (H <= 8)
  - exact n=3 replicate coverage with 0 duplicates
  - EDAC zero-delta verification across env_pre.json -> restore_audit.json (t0 == t1 after >=20s)

Writes logs/mrv281-2026-11-29/summary.json and prints all n=3 medians, ranges,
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
    for f in ("bad", "status_err", "val_mismatch", "lost", "send_err"):
        if c.get(f, 0) != 0:
            errs.append(f"c.{f}={c.get(f)}")
    if c.get("done", 0) >= 2000:
        get_pct = 100.0 * c.get("get_done", 0) / max(c.get("done", 1), 1)
        if not (47.0 <= get_pct <= 53.0):
            errs.append(f"get_pct={get_pct:.2f}%")
    if r.get("drive_mode") == "poisson":
        offered = r.get("rate_krps", 0.0) / 1000.0
        got = c.get("mops", 0.0)
        if offered > 0.0 and abs(got - offered) / offered > 0.025:
            errs.append(f"poisson.rate_err={got:.2f}/{offered:.2f}")
    for f in ("get_misses", "set_err", "rejected", "bad", "torn", "tx_drops", "minor_pf", "major_pf"):
        if h.get(f, 0) != 0:
            errs.append(f"h.{f}={h.get(f)}")
    if not h.get("mica_hugetlb", False):
        errs.append("h.mica_hugetlb=false")
    for f in (
        "bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops", "sdp_tx_drops",
        "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf",
    ):
        if k.get(f, 0) != 0:
            errs.append(f"k.{f}={k.get(f)}")
    if r.get("policy") == "mrv275_sg2_u8" and k.get("strb_pkts", 0) != 0:
        errs.append(f"k.sg2_u8_strb={k.get('strb_pkts')}")
    if r.get("policy") == "mrv275_sg2" and r.get("profile") == "small" and c.get("done", 0) >= 1000:
        if k.get("strb_pkts", 0) == 0:
            errs.append("k.sg2_strb=0")
    ghz_req = 3.85 if r.get("host_cores", 1) <= 8 else 3.00
    if r.get("host_min_ghz", 0.0) < ghz_req:
        errs.append(f"host_min_ghz={r.get('host_min_ghz')}<{ghz_req}")
    hpmu_pct = (h.get("host_pmu") or {}).get("min_pct", 100.0)
    if (
        r.get("card_tad_min_pct", 0.0) < 99.9
        or r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9
        or r.get("host_pmu_min_pct", 0.0) < 99.9
        or hpmu_pct < 99.9
    ):
        errs.append(
            f"pmu={r.get('card_tad_min_pct')}/{r.get('card_core_pmu',{}).get('min_pct')}/{r.get('host_pmu_min_pct')}/{hpmu_pct}"
        )
    return errs


def audit_batch(name, recs):
    bad = []
    tot_ops = 0
    for idx, r in enumerate(recs):
        tot_ops += r["client"].get("done", 0)
        errs = check_rec(r)
        if errs:
            bad.append((idx, r["topo"], r["policy"], r["profile"], r["drive_mode"], r.get("rep"), errs))
    print(f"[{name}] records={len(recs)} verified_ops={tot_ops:,} failures={len(bad)}")
    for b in bad[:20]:
        print("  FAIL:", b)
    if bad:
        sys.exit(1)
    return tot_ops


def med(vals):
    return round(statistics.median(vals), 4) if vals else 0.0


def main():
    tot_all = 0
    if STAGE0.exists():
        s0 = json.loads(STAGE0.read_text())
        tot_all += audit_batch("stage0", s0)

    if not RUNS.exists():
        print("runs.jsonl not present yet; Stage 0 audit complete.")
        return

    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    tot_all += audit_batch("main", recs)

    if ENV_PRE.exists() and RESTORE.exists():
        ep = json.loads(ENV_PRE.read_text())["edac"]
        ra = json.loads(RESTORE.read_text())
        ok_edac = ra.get("equal") is True and ra.get("t0") == ep and ra.get("t1") == ep
        print(f"[EDAC] env_pre == restore_t0 == restore_t1 (>=20s): {ok_edac}")
        if not ok_edac:
            print("  env_pre:", ep)
            print("  restore_t0:", ra.get("t0"))
            print("  restore_t1:", ra.get("t1"))
            sys.exit(1)

    groups = defaultdict(list)
    seen = set()
    for r in recs:
        k = (
            r["topo"], r["policy"], r["profile"], r["drive_mode"],
            r["host_cores"], r["threads"], r["window"], round(r["rate_krps"], 1),
        )
        rk = k + (r["rep"],)
        if rk in seen:
            print("DUPLICATE RECORD:", rk)
            sys.exit(1)
        seen.add(rk)
        groups[k].append(r)

    bad_cov = [k for k, v in groups.items() if len(v) != 3]
    print(f"[coverage] unique_configs={len(groups)} total_runs={len(recs)} non_n3={len(bad_cov)} total_verified_ops={tot_all:,}")
    if bad_cov:
        print("  NON-N3:", bad_cov[:10])
        sys.exit(1)

    summary = {}
    for k, v in sorted(groups.items()):
        mops = [r["client"]["mops"] for r in v]
        gbps = [r["client"]["wire_gbps"] for r in v]
        p50 = [r["client"]["p50_us"] for r in v]
        p99 = [r["client"]["p99_us"] for r in v]
        p999 = [r["client"]["p999_us"] for r in v]
        hbusy = [r["host"]["host_busy_ns_per_rpc"] for r in v]
        hpct = [r["host_busy_pct"] for r in v]
        rxpct = [r["card"]["rx_busy_pct_avg"] for r in v]
        txpct = [r["card"]["tx_busy_pct_avg"] for r in v]
        b4e = [r["card"]["bar4_empty_polls"] / max(r["card"]["rpcs_out"], 1) for r in v]
        exl = [r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1) for r in v]
        l2inv = [r["card_core_per_rpc"].get("l2d_inval_58", 0.0) for r in v]
        tx_cyc = [
            r["card_group_per_rpc"].get("tx", r["card_group_per_rpc"].get("mixed", {})).get("cycles", 0.0)
            for r in v
        ]
        tx_ins = [
            r["card_group_per_rpc"].get("tx", r["card_group_per_rpc"].get("mixed", {})).get("inst", 0.0)
            for r in v
        ]
        h_ipc = [(r["host"].get("host_pmu") or {}).get("ipc", 0.0) for r in v]
        h_llc = [(r["host"].get("host_pmu") or {}).get("llc_miss_per_rpc", 0.0) for r in v]
        h_imc = [(r["host"].get("host_pmu") or {}).get("imc_gbps", 0.0) for r in v]
        h_mem = [r["host"].get("mica_mem_mib", 0.0) for r in v]
        h_ghz = [r["host_min_ghz"] for r in v]
        strb_p = [r["card"].get("strb_pkts", 0) for r in v]
        kstr = "|".join(str(x) for x in k)
        summary[kstr] = {
            "n": len(v),
            "mops_med": med(mops), "mops_min": round(min(mops), 4), "mops_max": round(max(mops), 4),
            "wire_gbps_med": med(gbps),
            "p50_us_med": med(p50), "p99_us_med": med(p99), "p999_us_med": med(p999),
            "host_busy_ns_med": med(hbusy), "host_busy_pct_med": med(hpct),
            "rx_busy_pct_med": med(rxpct), "tx_busy_pct_med": med(txpct),
            "bar4_empty_per_rpc_med": med(b4e), "tad_exlmn_per_rpc_med": med(exl),
            "card_l2d_inval_med": med(l2inv),
            "card_tx_cyc_med": med(tx_cyc), "card_tx_inst_med": med(tx_ins),
            "host_ipc_med": med(h_ipc), "host_llc_miss_med": med(h_llc),
            "host_imc_gbps_med": med(h_imc), "mica_mem_mib": med(h_mem),
            "host_min_ghz_med": med(h_ghz), "strb_pkts_med": med(strb_p),
        }

    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print("\n=== MRV-281 n=3 Median Summary ===")
    for kstr, s in summary.items():
        print(
            f"{kstr:56s} | {s['mops_med']:6.2f} Mops ({s['wire_gbps_med']:5.1f}G) "
            f"p50={s['p50_us_med']:5.2f} p99={s['p99_us_med']:6.2f} | "
            f"hB={s['host_busy_ns_med']:5.1f}ns RX/H/TX={s['rx_busy_pct_med']:4.1f}/{s['host_busy_pct_med']:4.1f}/{s['tx_busy_pct_med']:4.1f}% "
            f"exl={s['tad_exlmn_per_rpc_med']:4.2f} llcM={s['host_llc_miss_med']:.2f}"
        )


if __name__ == "__main__":
    main()
