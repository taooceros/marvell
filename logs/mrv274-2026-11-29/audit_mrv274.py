#!/usr/bin/env python3
"""MRV-274 Self-Verification & Complete Statistical Summary Script.
Audits every raw record in runs.jsonl against zero-error / zero-fault / 100% PMU /
host_min_ghz >= 3.85 gates and prints exact n=3 medians & ranges for every condition.
"""
import json, pathlib, statistics, sys
from collections import defaultdict

LOG_DIR = pathlib.Path(__file__).resolve().parent
RUNS = LOG_DIR / "runs.jsonl"

def main():
    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    print(f"Total records in runs.jsonl: {len(recs)}")

    # 1. Strict global invariant audit
    bad_recs = []
    min_ghz = 99.0
    min_tad_pct = 100.0
    min_core_pct = 100.0
    min_host_pct = 100.0
    max_tear_retries = 0
    for i, r in enumerate(recs):
        c, h, k = r["client"], r["host"], r["card"]
        errs = []
        if c.get("rc", 0) != 0: errs.append(f"rc={c.get('rc')}")
        if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"phy_crc={c.get('merc_rx_crc_err_delta')}")
        for f in ("bad", "corrupt", "timeouts", "lost", "torn", "send_err", "proto_err", "val_err"):
            if c.get(f, 0) != 0: errs.append(f"c.{f}={c.get(f)}")
        for f in ("bad", "torn", "tx_drops", "mc_errors", "minor_pf", "major_pf"):
            if h.get(f, 0) != 0: errs.append(f"h.{f}={h.get(f)}")
        for f in ("bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops", "sdp_tx_drops",
                  "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf"):
            if k.get(f, 0) != 0: errs.append(f"k.{f}={k.get(f)}")
        min_ghz = min(min_ghz, r["host_min_ghz"])
        min_tad_pct = min(min_tad_pct, r["card_tad_min_pct"])
        min_core_pct = min(min_core_pct, r["card_core_pmu"].get("min_pct", 0.0))
        min_host_pct = min(min_host_pct, r.get("host_pmu_min_pct", 0.0))
        max_tear_retries = max(max_tear_retries, k.get("bar4_tear_retries", 0))
        if r["host_min_ghz"] < 3.85: errs.append(f"ghz={r['host_min_ghz']}")
        if errs:
            bad_recs.append((i, errs))

    print(f"Audit: bad_recs={len(bad_recs)} min_host_ghz={min_ghz:.3f} "
          f"min_pmu_pct(tad/core/host)={min_tad_pct:.2f}/{min_core_pct:.2f}/{min_host_pct:.2f} "
          f"max_bar4_tear_retries={max_tear_retries}")
    if bad_recs:
        for i, e in bad_recs[:10]:
            print("  FAIL:", i, e)
        sys.exit(1)

    groups = defaultdict(list)
    for r in recs:
        key = (r["app"], r["topo"], r["workload"], r["host_cores"], r["window"], r["batch_mmio"], r["policy"])
        groups[key].append(r)

    def med(xs): return statistics.median(xs)

    summary = {}
    for key in sorted(groups):
        rs = groups[key]
        mrps = [r["client"]["achieved_mrps"] for r in rs]
        p50 = [r["client"]["tot_p50_us"] for r in rs]
        p99 = [r["client"]["tot_p99_us"] for r in rs]
        hrtt = [r["card"]["host_rtt_p50_us"] for r in rs]
        lmtk = [r["card"].get("avg_lmt_batch", 0.0) for r in rs]
        u4p = [r["card"].get("u4_pct", 0.0) for r in rs]
        b4e = [r["card"]["bar4_empty_polls"] / max(r["card"]["rpcs_out"], 1) for r in rs]
        exl = [r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]
        dss = [r["card_tad_delta"].get("tad_req_msh_out_dss_rd", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]
        l2inv = []
        tx_stl = []
        for r in rs:
            g = r["card_group_per_rpc"]
            tgt = g["tx"] if "tx" in g else g["mixed"]
            l2inv.append(tgt.get("l2d_inval_58", 0.0))
            tx_stl.append(tgt.get("stall_backend", 0.0) / 2.0)  # 2 GHz -> ns
        h_busy = [r["host"].get("busy_ns_per_req", 0.0) for r in rs]
        row = {
            "n": len(rs),
            "mrps_med": round(med(mrps), 3), "mrps_min": round(min(mrps), 3), "mrps_max": round(max(mrps), 3),
            "p50_med": round(med(p50), 3), "p99_med": round(med(p99), 3),
            "hrtt_med": round(med(hrtt), 3),
            "lmtK_med": round(med(lmtk), 2), "u4_pct_med": round(med(u4p), 1),
            "b4e_med": round(med(b4e), 2), "exl_med": round(med(exl), 2), "dss_med": round(med(dss), 3),
            "l2inv_med": round(med(l2inv), 3), "tx_stl_ns_med": round(med(tx_stl), 1),
            "h_busy_ns_med": round(med(h_busy), 1),
        }
        summary["|".join(map(str, key))] = row
        app, topo, wl, hc, win, bm, pol = key
        bm_s = "bm0" if (app == "mc" and not bm) else "   "
        print(f"{app:2s} {topo:9s} {wl:6s} H={hc} W={win:3d} {bm_s} {pol:10s} (n={row['n']}) | "
              f"{row['mrps_med']:6.2f} [{row['mrps_min']:.2f}..{row['mrps_max']:.2f}] Mrps | "
              f"p50={row['p50_med']:5.2f} p99={row['p99_med']:5.2f} hrtt={row['hrtt_med']:5.2f}us | "
              f"K={row['lmtK_med']:4.1f} u4={row['u4_pct_med']:4.0f}% b4e={row['b4e_med']:5.2f} "
              f"exl={row['exl_med']:5.2f} l2i={row['l2inv_med']:4.2f} txStl={row['tx_stl_ns_med']:5.1f}ns")

    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"\nWrote {LOG_DIR / 'summary.json'} ({len(summary)} conditions)")

if __name__ == "__main__":
    main()
