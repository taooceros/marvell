#!/usr/bin/python3
"""MRV-279 Complete Self-Verification & Statistical Summary Script.

Audits every raw record in stage0_bottleneck_gate.json and runs.jsonl against:
  - zero wire/client/host/card errors, zero drops, zero PHY CRC/discards, zero page faults
  - 100.0% (>=99.9%) non-multiplexed PMU across all 4 domains (Host CPU/Uncore, Card TAD, Card Core)
  - host_min_ghz >= 3.85 (H<=8) / >= 3.00 (H=16)
  - exact n=3 replicate coverage (52 conditions x 3 = 156 runs, 0 duplicates)
  - EDAC zero-delta verification across env_pre.json -> restore_audit.json (t0 == t1 after >=20s)

Writes logs/mrv279-2026-11-29/summary.json and prints all n=3 medians, ranges,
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
    for f in ("bad", "corrupt", "timeouts", "lost", "torn", "send_err", "proto_err", "val_err", "ooo"):
        if c.get(f, 0) != 0:
            errs.append(f"c.{f}={c.get(f)}")
    for f in ("bad", "torn", "tx_drops", "mc_errors", "minor_pf", "major_pf"):
        if h.get(f, 0) != 0:
            errs.append(f"h.{f}={h.get(f)}")
    for f in (
        "bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops",
        "sdp_tx_drops", "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf",
    ):
        if k.get(f, 0) != 0:
            errs.append(f"k.{f}={k.get(f)}")
    ghz_req = 3.85 if r.get("host_cores", 1) <= 8 else 3.00
    if r.get("host_min_ghz", 0.0) < ghz_req:
        errs.append(f"host_min_ghz={r.get('host_min_ghz')}<{ghz_req}")
    hpmu_pct = h.get("pmu", {}).get("min_running_pct", 100.0)
    if (
        r.get("card_tad_min_pct", 0.0) < 99.9
        or r.get("card_core_pmu", {}).get("min_pct", 0.0) < 99.9
        or r.get("host_pmu_min_pct", 0.0) < 99.9
        or hpmu_pct < 99.9
    ):
        errs.append(
            f"pmu_pct={r.get('card_tad_min_pct')}/"
            f"{r.get('card_core_pmu', {}).get('min_pct')}/"
            f"{r.get('host_pmu_min_pct')}/{hpmu_pct}"
        )
    return errs


def audit_batch(name, recs):
    bad = []
    min_ghz_le8 = 99.0
    min_ghz_16 = 99.0
    min_tad = min_core = min_host = min_hpmu = 100.0
    max_tear = max_fc = 0
    tot_pkts = 0
    for i, r in enumerate(recs):
        errs = check_rec(r)
        if errs:
            bad.append((i, r.get("app"), r.get("topo"), r.get("policy"), r.get("workload"), errs))
        if r.get("host_cores", 1) <= 8:
            min_ghz_le8 = min(min_ghz_le8, r["host_min_ghz"])
        else:
            min_ghz_16 = min(min_ghz_16, r["host_min_ghz"])
        min_tad = min(min_tad, r["card_tad_min_pct"])
        min_core = min(min_core, r["card_core_pmu"].get("min_pct", 0.0))
        min_host = min(min_host, r.get("host_pmu_min_pct", 0.0))
        min_hpmu = min(min_hpmu, r["host"].get("pmu", {}).get("min_running_pct", 100.0))
        max_tear = max(max_tear, r["card"].get("bar4_tear_retries", 0))
        max_fc = max(max_fc, r["card"].get("fc_gate_stalls", 0))
        tot_pkts += r["client"].get("done_measured", 0)
    ghz16_str = f"{min_ghz_16:.3f}" if min_ghz_16 < 90.0 else "n/a"
    print(
        f"[{name}] total={len(recs)} bad={len(bad)} verified_rpcs={tot_pkts:,} "
        f"min_host_ghz(H<=8/H=16)={min_ghz_le8:.3f}/{ghz16_str} "
        f"min_pmu_pct(tad/core/host/hpmu)={min_tad:.2f}/{min_core:.2f}/{min_host:.2f}/{min_hpmu:.2f} "
        f"max_tear_retries={max_tear} max_fc_gate_stalls={max_fc}"
    )
    if bad:
        for item in bad[:15]:
            print("  FAIL:", item)
        sys.exit(1)
    return tot_pkts


def main():
    tot_all = 0
    if STAGE0.exists():
        s0 = json.loads(STAGE0.read_text())
        tot_all += audit_batch("Stage0", s0)

    if not RUNS.exists():
        print("runs.jsonl not found yet.")
        sys.exit(1)

    recs = [json.loads(ln) for ln in RUNS.read_text().splitlines() if ln.strip()]
    tot_all += audit_batch("Main", recs)
    print(f"[Combined] total_verified_rpcs={tot_all:,}")

    groups = defaultdict(list)
    seen_exact = set()
    dups = 0
    for r in recs:
        ekey = (
            r["app"], r["topo"], r["policy"], r["workload"],
            r["host_cores"], r["threads"], r["window"],
            r.get("rx_opt", True), r["batch_mmio"], r["rep"],
        )
        if ekey in seen_exact:
            dups += 1
        seen_exact.add(ekey)
        groups[ekey[:-1]].append(r)

    bad_n = [k for k, rs in groups.items() if sorted(r["rep"] for r in rs) != [0, 1, 2]]
    print(f"[Replicates] conditions={len(groups)} total_runs={len(recs)} dups={dups} bad_rep_sets={len(bad_n)}")
    if dups or bad_n or len(groups) != 52:
        print(f"  EXPECTED 52 conditions x 3 = 156 runs; got {len(groups)} conditions, {len(recs)} runs")
        for k in bad_n[:15]:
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
    else:
        print("[EDAC] WARNING: restore_audit.json not present yet (run --stage restore before finalizing).")

    def med(xs):
        return statistics.median(xs)

    summary = {}
    print("\n=== Complete n=3 Condition Medians ===")
    for key in sorted(groups):
        rs = groups[key]
        mrps = [r["client"]["achieved_mrps"] for r in rs]
        tx_gbps = [r["client"].get("wire_tx_gbps", 0.0) for r in rs]
        rx_gbps = [r["client"].get("wire_rx_gbps", 0.0) for r in rs]
        p50 = [r["client"]["tot_p50_us"] for r in rs]
        p99 = [r["client"]["tot_p99_us"] for r in rs]
        p999 = [r["client"].get("tot_p999_us", 0.0) for r in rs]
        tmean = [r["client"].get("tot_mean_us", 0.0) for r in rs]
        w_act = [r["client"]["achieved_mrps"] * r["client"].get("tot_mean_us", 0.0) for r in rs]
        hrtt = [r["card"]["host_rtt_p50_us"] for r in rs]
        rx_raw = [r["card"].get("rx_busy_pct_avg", 0.0) for r in rs]
        tx_raw = [r["card"].get("tx_busy_pct_avg", 0.0) for r in rs]
        rx_act = [
            r["card"].get("rx_busy_pct_avg", 0.0) * r["card"].get("wall_s", 1.0) / max(r["client"].get("dt_s", 1.0), 1e-6)
            for r in rs
        ]
        tx_act = [
            r["card"].get("tx_busy_pct_avg", 0.0) * r["card"].get("wall_s", 1.0) / max(r["client"].get("dt_s", 1.0), 1e-6)
            for r in rs
        ]
        h_pct = [r.get("host_busy_pct", 0.0) for r in rs]
        lmtk = [r["card"].get("avg_lmt_batch", 0.0) for r in rs]
        u4p = [r["card"].get("u4_pct", 0.0) for r in rs]
        b4e = [r["card"]["bar4_empty_polls"] / max(r["card"]["rpcs_out"], 1) for r in rs]
        b4e_mps = [r["card"]["bar4_empty_polls"] / max(r["client"]["dt_s"], 1e-6) / 1e6 for r in rs]
        fc_stl = [r["card"].get("fc_gate_stalls", 0) for r in rs]
        tear_ret = [r["card"].get("bar4_tear_retries", 0) for r in rs]
        exl = [r["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]
        dss = [r["card_tad_delta"].get("tad_req_msh_out_dss_rd", 0) / max(r["card"]["rpcs_out"], 1) for r in rs]
        l2inv, tx_stl, tx_inst, tx_cyc, rx_cyc, rx_inst, rx_stl, rx_l1r = [], [], [], [], [], [], [], []
        for r in rs:
            g = r["card_group_per_rpc"]
            tgt = g["tx"] if "tx" in g else g["mixed"]
            rgt = g["rx"] if "rx" in g else g["mixed"]
            l2inv.append(tgt.get("l2d_inval_58", 0.0))
            tx_stl.append(tgt.get("stall_backend", 0.0) / 2.0)  # CN106 2.0 GHz -> ns
            tx_inst.append(tgt.get("inst", 0.0))
            tx_cyc.append(tgt.get("cycles", 0.0))
            rx_cyc.append(rgt.get("cycles", 0.0))
            rx_inst.append(rgt.get("inst", 0.0))
            rx_stl.append(rgt.get("stall_backend", 0.0) / 2.0)
            rx_l1r.append(rgt.get("l1d_refill", 0.0))
        h_busy = [r["host"].get("busy_ns_per_req", 0.0) for r in rs]
        b4_lines = [r["host"].get("bar4_lines", 0) / max(r["host"].get("tx_rpcs", 1), 1) for r in rs]
        wcilf = [r["host"].get("pmu", {}).get("cha_ia_wcilf", 0) / max(r["host"].get("tx_rpcs", 1), 1) for r in rs]
        iio_wr = [r["host"].get("pmu", {}).get("iio1_cpu_wr", 0) / max(r["host"].get("tx_rpcs", 1), 1) for r in rs]
        iio_inb = [r["host"].get("pmu", {}).get("iio1_inb_wr", 0) / max(r["host"].get("tx_rpcs", 1), 1) for r in rs]
        ddio = [r["host"].get("pmu", {}).get("ddio_hit_pct", 0.0) for r in rs]
        ghzs = [r["host_min_ghz"] for r in rs]
        dt_s = [r["client"]["dt_s"] for r in rs]
        wall_s = [r["card"]["wall_s"] for r in rs]

        row = {
            "n": len(rs),
            "mrps_med": round(med(mrps), 3), "mrps_min": round(min(mrps), 3), "mrps_max": round(max(mrps), 3),
            "tx_gbps_med": round(med(tx_gbps), 2), "rx_gbps_med": round(med(rx_gbps), 2),
            "p50_med": round(med(p50), 3), "p50_min": round(min(p50), 3), "p50_max": round(max(p50), 3),
            "p99_med": round(med(p99), 3), "p99_min": round(min(p99), 3), "p99_max": round(max(p99), 3),
            "p999_med": round(med(p999), 3),
            "mean_us_med": round(med(tmean), 3),
            "w_actual_med": round(med(w_act), 1),
            "hrtt_med": round(med(hrtt), 3),
            "rx_raw_pct_med": round(med(rx_raw), 2), "tx_raw_pct_med": round(med(tx_raw), 2),
            "rx_act_pct_med": round(med(rx_act), 2), "tx_act_pct_med": round(med(tx_act), 2),
            "host_busy_pct_med": round(med(h_pct), 2),
            "lmtK_med": round(med(lmtk), 2), "u4_pct_med": round(med(u4p), 1),
            "b4e_med": round(med(b4e), 2), "b4e_mps_med": round(med(b4e_mps), 2),
            "fc_stl_max": max(fc_stl), "tear_ret_max": max(tear_ret),
            "exl_med": round(med(exl), 2), "dss_med": round(med(dss), 3),
            "l2inv_med": round(med(l2inv), 3),
            "tx_stl_ns_med": round(med(tx_stl), 1),
            "tx_inst_med": round(med(tx_inst), 1),
            "tx_cyc_med": round(med(tx_cyc), 1),
            "tx_ns_med": round(med(tx_cyc) / 2.0, 1),
            "rx_cyc_med": round(med(rx_cyc), 1),
            "rx_inst_med": round(med(rx_inst), 1),
            "rx_stl_ns_med": round(med(rx_stl), 1),
            "rx_l1r_med": round(med(rx_l1r), 2),
            "h_busy_ns_med": round(med(h_busy), 1),
            "b4_lines_med": round(med(b4_lines), 2),
            "pcie_wr_mlps_med": round(med(mrps) * med(b4_lines), 2),
            "wcilf_med": round(med(wcilf), 2),
            "iio_wr_med": round(med(iio_wr), 2),
            "iio_inb_med": round(med(iio_inb), 2),
            "ddio_pct_med": round(med(ddio), 2),
            "host_min_ghz_min": round(min(ghzs), 3),
            "dt_s_med": round(med(dt_s), 3),
            "wall_s_med": round(med(wall_s), 3),
        }
        skey = "|".join(map(str, key))
        summary[skey] = row
        app, topo, pol, wl, hc, thr, win, ro, bm = key
        ro_s = "rx1" if ro else "rx0"
        print(
            f"{app:2s} {topo:9s} {pol:13s} {wl:6s} H={hc:2d} T={thr:2d} W={win:4d} {ro_s} | "
            f"{row['mrps_med']:6.2f} [{row['mrps_min']:5.2f}..{row['mrps_max']:5.2f}] ({row['rx_gbps_med']:4.1f}G) | "
            f"p50={row['p50_med']:5.2f} p99={row['p99_med']:5.2f} | "
            f"RXa={row['rx_act_pct_med']:5.1f}% H={row['host_busy_pct_med']:5.1f}% TXa={row['tx_act_pct_med']:5.1f}% | "
            f"K={row['lmtK_med']:4.1f} b4e={row['b4e_med']:4.2f} txCyc={row['tx_cyc_med']:5.1f} txI={row['tx_inst_med']:5.1f} "
            f"exl={row['exl_med']:4.2f} l2i={row['l2inv_med']:4.2f} hB={row['h_busy_ns_med']:5.1f}ns"
        )

    def get(app, topo, pol, wl, hc, thr, win, ro=True, bm=None):
        if bm is None:
            bm = (app == "mc")
        return summary["|".join(map(str, (app, topo, pol, wl, hc, thr, win, ro, bm)))]

    print("\n=== Headline Ratios & Hypothesis Verification ===")
    g1_1m_no = get("kv", "1mixed", "mrv275_sg2_u8", "get64", 1, 4, 512, ro=False)
    g1_1m_rx = get("kv", "1mixed", "mrv275_sg2_u8", "get64", 1, 4, 512, ro=True)
    g1_sp_no = get("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 4, 512, ro=False)
    g1_sp_rx = get("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 4, 512, ro=True)
    g1_sp_t1 = get("kv", "split_1_1", "mrv275_sg2_u8", "get64", 1, 1, 512, ro=True)
    g1_sp_sdp = get("kv", "1mixed", "sdp_fair", "get64", 1, 4, 512, ro=True)
    print(f"[G1 get64] 1mixed(noRx)={g1_1m_no['mrps_med']:.2f} -> 1mixed(rxOpt)={g1_1m_rx['mrps_med']:.2f} ({g1_1m_rx['mrps_med']/g1_1m_no['mrps_med']:.3f}x)")
    print(f"[G1 get64] split_1_1(noRx)={g1_sp_no['mrps_med']:.2f} -> split_1_1(rxOpt)={g1_sp_rx['mrps_med']:.2f} ({g1_sp_rx['mrps_med']/g1_sp_no['mrps_med']:.3f}x, {g1_sp_rx['mrps_med']/g1_1m_no['mrps_med']:.3f}x vs 1mixed-noRx, {g1_sp_rx['mrps_med']/g1_1m_rx['mrps_med']:.3f}x vs 1mixed-rxOpt, {g1_sp_rx['mrps_med']/g1_sp_sdp['mrps_med']:.3f}x vs sdp_fair={g1_sp_sdp['mrps_med']:.2f})")
    print(f"[G1 get64] T=1 cap ref: split_1_1={g1_sp_t1['mrps_med']:.2f} Mrps (W_actual={g1_sp_t1['w_actual_med']:.1f})")

    g1_256_1m = get("kv", "1mixed", "mrv275_sg2", "get256", 1, 4, 512, ro=True)
    g1_256_sp = get("kv", "split_1_1", "mrv275_sg2", "get256", 1, 4, 512, ro=True)
    g1_256_sp_no = get("kv", "split_1_1", "mrv275_sg2", "get256", 1, 4, 512, ro=False)
    print(f"[G1 get256] 1mixed={g1_256_1m['mrps_med']:.2f} -> split_1_1={g1_256_sp['mrps_med']:.2f} ({g1_256_sp['mrps_med']/g1_256_1m['mrps_med']:.3f}x); rxOpt ablation: {g1_256_sp_no['mrps_med']:.2f}->{g1_256_sp['mrps_med']:.2f} ({g1_256_sp['mrps_med']/g1_256_sp_no['mrps_med']:.3f}x)")

    for wl, win, pol_top in [("get64", 1024, "mrv275_sg2_u8"), ("get256", 512, "mrv275_sg2")]:
        r_top = get("kv", "split_8_1", pol_top, wl, 8, 16, win)
        r_nc = get("kv", "split_8_1", "nc_mrv272", wl, 8, 16, win)
        r_wb = get("kv", "split_8_1", "wb_lmt", wl, 8, 16, win)
        r_sdp = get("kv", "4mixed", "sdp_fair", wl, 4, 16, win)
        r_2tx = get("kv", "split_8_2", pol_top, wl, 8, 16, win)
        print(
            f"[G2 {wl} split_8_1 1-TX] {pol_top}={r_top['mrps_med']:.2f} vs nc_mrv272={r_nc['mrps_med']:.2f} ({r_top['mrps_med']/r_nc['mrps_med']:.3f}x) "
            f"vs wb_lmt={r_wb['mrps_med']:.2f} ({r_top['mrps_med']/r_wb['mrps_med']:.3f}x) vs 4mixed sdp_fair={r_sdp['mrps_med']:.2f} ({r_top['mrps_med']/r_sdp['mrps_med']:.3f}x)"
        )
        print(
            f"[G2 {wl} split_8_2 2-TX] {pol_top}={r_2tx['mrps_med']:.2f} ({r_2tx['rx_gbps_med']:.1f}G, {r_2tx['mrps_med']/r_top['mrps_med']:.3f}x vs 1-TX, PCIe_wr={r_2tx['pcie_wr_mlps_med']:.1f} M lines/s)"
        )
    r_sg2_64 = get("kv", "split_8_1", "mrv275_sg2", "get64", 8, 16, 1024)
    r_sg2u8_64 = get("kv", "split_8_1", "mrv275_sg2_u8", "get64", 8, 16, 1024)
    print(f"[G2 get64 strb ablation split_8_1] sg2(3x strb)={r_sg2_64['mrps_med']:.2f} -> sg2_u8(0 strb)={r_sg2u8_64['mrps_med']:.2f} ({r_sg2u8_64['mrps_med']/r_sg2_64['mrps_med']:.3f}x)")

    mc_h8 = get("mc", "split_8_1", "mrv275_sg2", "get8", 8, 16, 1024)
    mc_h16_sg2 = get("mc", "split_8_1", "mrv275_sg2", "get8", 16, 16, 1024)
    mc_h16_wb = get("mc", "split_8_1", "wb_lmt", "get8", 16, 16, 1024)
    mc_h16_nc = get("mc", "split_8_1", "nc_mrv272", "get8", 16, 16, 1024)
    mc_sdp = get("mc", "4mixed", "sdp_fair", "get8", 4, 16, 1024)
    print(
        f"[G3 MC get8 split_8_1] H=8 sg2={mc_h8['mrps_med']:.2f} -> H=16 sg2={mc_h16_sg2['mrps_med']:.2f} ({mc_h16_sg2['mrps_med']/mc_h8['mrps_med']:.3f}x) | "
        f"H=16 vs nc={mc_h16_nc['mrps_med']:.2f} ({mc_h16_sg2['mrps_med']/mc_h16_nc['mrps_med']:.3f}x) "
        f"vs wb={mc_h16_wb['mrps_med']:.2f} ({mc_h16_sg2['mrps_med']/mc_h16_wb['mrps_med']:.3f}x) "
        f"vs 4m sdp={mc_sdp['mrps_med']:.2f} ({mc_h16_sg2['mrps_med']/mc_sdp['mrps_med']:.3f}x)"
    )

    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"\nWrote {LOG_DIR / 'summary.json'} ({len(summary)} conditions)")


if __name__ == "__main__":
    main()
