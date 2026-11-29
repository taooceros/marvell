#!/usr/bin/python3
"""MRV-278 Complete Self-Verification & Statistical Summary Script.

Audits every raw record in stage0_wire_verify.json and runs.jsonl against
zero-error / zero-fault / zero-phy-CRC / 100% non-multiplexed PMU /
host_min_ghz >= 3.85 / exact n=3 replicate gates, verifies restore_audit.json
vs env_pre.json (if present), prints exact n=3 medians & ranges for every
condition, and writes summary.json.
"""
import json, pathlib, statistics, sys
from collections import defaultdict

LOG_DIR = pathlib.Path(__file__).resolve().parent
STAGE0 = LOG_DIR / "stage0_wire_verify.json"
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
    for f in ("bad", "corrupt", "timeouts", "lost", "torn", "send_err", "proto_err", "val_err", "ooo"):
        if c.get(f, 0) != 0:
            errs.append(f"c.{f}={c.get(f)}")
    for f in ("bad", "torn", "tx_drops", "mc_errors", "minor_pf", "major_pf"):
        if h.get(f, 0) != 0:
            errs.append(f"h.{f}={h.get(f)}")
    for f in (
        "bad_wire", "bad_host", "torn_bar4", "dma_failed",
        "eth_tx_drops", "sdp_tx_drops", "eth_imissed",
        "eth_ierrors", "eth_oerrors", "eth_rx_nombuf",
    ):
        if k.get(f, 0) != 0:
            errs.append(f"k.{f}={k.get(f)}")
    if r.get("host_min_ghz", 0.0) < 3.85:
        errs.append(f"host_min_ghz={r.get('host_min_ghz')}")
    hpmu_pct = h.get("pmu", {}).get("min_running_pct", 100.0)
    if (
        r.get("card_tad_min_pct", 0.0) < 99.9
        or r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9
        or r.get("host_pmu_min_pct", 0.0) < 99.9
        or hpmu_pct < 99.9
    ):
        errs.append(
            f"pmu_pct={r.get('card_tad_min_pct')}/{r.get('card_core_pmu',{}).get('min_pct')}/"
            f"{r.get('host_pmu_min_pct')}/{hpmu_pct}"
        )
    return errs


def audit_batch(name, recs):
    bad = []
    min_ghz = 99.0
    min_tad = min_core = min_host = min_hpmu = 100.0
    max_tear = max_fc = 0
    tot_pkts = 0
    for i, r in enumerate(recs):
        errs = check_rec(r)
        if errs:
            bad.append((i, r.get("app"), r.get("topo"), r.get("policy"), r.get("workload"), errs))
        min_ghz = min(min_ghz, r["host_min_ghz"])
        min_tad = min(min_tad, r["card_tad_min_pct"])
        min_core = min(min_core, r["card_core_pmu"].get("min_pct", 0.0))
        min_host = min(min_host, r.get("host_pmu_min_pct", 0.0))
        min_hpmu = min(min_hpmu, r["host"].get("pmu", {}).get("min_running_pct", 100.0))
        max_tear = max(max_tear, r["card"].get("bar4_tear_retries", 0))
        max_fc = max(max_fc, r["card"].get("fc_gate_stalls", 0))
        tot_pkts += r["client"].get("done_measured", 0)
    print(
        f"[{name}] total={len(recs)} bad={len(bad)} verified_rpcs={tot_pkts:,} "
        f"min_host_ghz={min_ghz:.3f} min_pmu_pct(tad/core/host/hpmu)="
        f"{min_tad:.2f}/{min_core:.2f}/{min_host:.2f}/{min_hpmu:.2f} "
        f"max_tear_retries={max_tear} max_fc_gate_stalls={max_fc}"
    )
    if bad:
        for item in bad[:10]:
            print("  FAIL:", item)
        sys.exit(1)


def main():
    if STAGE0.exists():
        s0 = json.loads(STAGE0.read_text())
        audit_batch("Stage0", s0)

    if not RUNS.exists():
        print("runs.jsonl not found yet.")
        sys.exit(1)

    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    audit_batch("Main", recs)

    groups = defaultdict(list)
    seen_exact = set()
    dups = 0
    for r in recs:
        ekey = (
            r["app"], r["topo"], r["workload"], r["host_cores"],
            r["window"], r["batch_mmio"], r["policy"], r["rep"],
        )
        if ekey in seen_exact:
            dups += 1
        seen_exact.add(ekey)
        gkey = ekey[:-1]
        groups[gkey].append(r)

    bad_n = [k for k, rs in groups.items() if sorted(r["rep"] for r in rs) != [0, 1, 2]]
    print(f"[Replicates] conditions={len(groups)} dups={dups} bad_rep_sets={len(bad_n)}")
    if dups or bad_n:
        for k in bad_n[:10]:
            print("  BAD REPS:", k, [r["rep"] for r in groups[k]])
        sys.exit(1)

    if ENV_PRE.exists() and RESTORE.exists():
        ep = json.loads(ENV_PRE.read_text())["edac"]
        ra = json.loads(RESTORE.read_text())
        eq_pre_t0 = ep == ra["t0"]
        eq_t0_t1 = ra["equal"] and (ra["t0"] == ra["t1"])
        print(f"[EDAC] env_pre==restore.t0: {eq_pre_t0}, restore.t0==restore.t1 (22s): {eq_t0_t1}")
        if not (eq_pre_t0 and eq_t0_t1):
            print("  EDAC DIFF DETECTED!")
            sys.exit(1)

    def med(xs):
        return statistics.median(xs)

    summary = {}
    print("\n=== Complete n=3 Condition Medians ===")
    for key in sorted(groups):
        rs = groups[key]
        mrps = [r["client"]["achieved_mrps"] for r in rs]
        wgbps = [r["client"].get("wire_rx_gbps", 0.0) for r in rs]
        p50 = [r["client"]["tot_p50_us"] for r in rs]
        p99 = [r["client"]["tot_p99_us"] for r in rs]
        p999 = [r["client"].get("tot_p999_us", 0.0) for r in rs]
        tmean = [r["client"].get("tot_mean_us", 0.0) for r in rs]
        w_act = [r["client"]["achieved_mrps"] * r["client"].get("tot_mean_us", 0.0) for r in rs]
        hrtt = [r["card"]["host_rtt_p50_us"] for r in rs]
        lmtk = [r["card"].get("avg_lmt_batch", 0.0) for r in rs]
        u4p = [r["card"].get("u4_pct", 0.0) for r in rs]
        b4e = [r["card"]["bar4_empty_polls"] / max(r["card"]["rpcs_out"], 1) for r in rs]
        b4e_mps = [
            r["card"]["bar4_empty_polls"] / max(r["client"]["dt_s"], 1e-6) / 1e6
            for r in rs
        ]
        fc_stl = [r["card"].get("fc_gate_stalls", 0) for r in rs]
        tear_ret = [r["card"].get("bar4_tear_retries", 0) for r in rs]
        exl = [r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]
        dss = [r["card_tad_delta"].get("tad_req_msh_out_dss_rd", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]
        l2inv, tx_stl, tx_inst, tx_cyc = [], [], [], []
        for r in rs:
            g = r["card_group_per_rpc"]
            tgt = g["tx"] if "tx" in g else g["mixed"]
            l2inv.append(tgt.get("l2d_inval_58", 0.0))
            tx_stl.append(tgt.get("stall_backend", 0.0) / 2.0)  # CN106 2.0 GHz -> ns
            tx_inst.append(tgt.get("inst", 0.0))
            tx_cyc.append(tgt.get("cycles", 0.0))
        h_busy = [r["host"].get("busy_ns_per_req", 0.0) for r in rs]
        b4_lines = [r["host"].get("bar4_lines", 0) / max(r["host"].get("tx_rpcs", 1), 1) for r in rs]
        wcilf = [r["host"].get("pmu", {}).get("cha_ia_wcilf", 0) / max(r["host"].get("tx_rpcs", 1), 1) for r in rs]
        iio_wr = [r["host"].get("pmu", {}).get("iio1_cpu_wr", 0) / max(r["host"].get("tx_rpcs", 1), 1) for r in rs]
        ddio = [r["host"].get("pmu", {}).get("ddio_hit_pct", 0.0) for r in rs]

        row = {
            "n": len(rs),
            "mrps_med": round(med(mrps), 3), "mrps_min": round(min(mrps), 3), "mrps_max": round(max(mrps), 3),
            "wgbps_med": round(med(wgbps), 2),
            "p50_med": round(med(p50), 3), "p50_min": round(min(p50), 3), "p50_max": round(max(p50), 3),
            "p99_med": round(med(p99), 3), "p99_min": round(min(p99), 3), "p99_max": round(max(p99), 3),
            "p999_med": round(med(p999), 3),
            "mean_us_med": round(med(tmean), 3),
            "w_actual_med": round(med(w_act), 1),
            "hrtt_med": round(med(hrtt), 3),
            "lmtK_med": round(med(lmtk), 2), "u4_pct_med": round(med(u4p), 1),
            "b4e_med": round(med(b4e), 2), "b4e_mps_med": round(med(b4e_mps), 2),
            "fc_stl_max": max(fc_stl), "tear_ret_max": max(tear_ret),
            "exl_med": round(med(exl), 2), "dss_med": round(med(dss), 3),
            "l2inv_med": round(med(l2inv), 3),
            "tx_stl_ns_med": round(med(tx_stl), 1),
            "tx_inst_med": round(med(tx_inst), 1),
            "tx_cyc_med": round(med(tx_cyc), 1),
            "h_busy_ns_med": round(med(h_busy), 1),
            "b4_lines_med": round(med(b4_lines), 2),
            "wcilf_med": round(med(wcilf), 2),
            "iio_wr_med": round(med(iio_wr), 2),
            "ddio_pct_med": round(med(ddio), 2),
        }
        summary["|".join(map(str, key))] = row
        app, topo, wl, hc, win, bm, pol = key
        bm_s = "bm0" if (app == "mc" and not bm) else "   "
        print(
            f"{app:2s} {topo:9s} {wl:6s} H={hc} W={win:3d} {bm_s} {pol:17s} | "
            f"{row['mrps_med']:6.2f} [{row['mrps_min']:5.2f}..{row['mrps_max']:5.2f}] ({row['wgbps_med']:5.1f}G) | "
            f"p50={row['p50_med']:5.2f} p99={row['p99_med']:5.2f} hrtt={row['hrtt_med']:5.2f} | "
            f"K={row['lmtK_med']:4.1f} b4e={row['b4e_med']:4.2f}({row['b4e_mps_med']:5.1f}M/s) "
            f"exl={row['exl_med']:5.2f} l2i={row['l2inv_med']:4.2f} txStl={row['tx_stl_ns_med']:5.1f}ns "
            f"hB={row['h_busy_ns_med']:5.1f}ns ln={row['b4_lines_med']:4.2f} wc={row['wcilf_med']:5.2f}"
        )

    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"\nWrote {LOG_DIR / 'summary.json'} ({len(summary)} conditions)")


if __name__ == "__main__":
    main()
