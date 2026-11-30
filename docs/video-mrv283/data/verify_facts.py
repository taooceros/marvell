#!/usr/bin/env python3
"""Recompute every number in data/FACTS.md (and on screen) from the raw MRV-283 / MRV-282 logs."""

import json
import statistics
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
L283 = REPO / "logs" / "mrv283-2026-11-30"
L282 = REPO / "logs" / "mrv282-2026-11-30"


def approx(got, want, tol, label):
    if abs(got - want) > tol:
        raise AssertionError(f"MISMATCH {label}: got {got}, expected {want} (tol {tol})")


def main():
    s283 = json.loads((L283 / "summary.json").read_text())
    main_runs = [json.loads(x) for x in (L283 / "runs.jsonl").read_text().splitlines() if x.strip()]
    st0 = json.loads((L283 / "stage0_gate.json").read_text())
    s282 = json.loads((L282 / "summary.json").read_text())
    assert (len(main_runs), len(st0)) == (117, 40)

    def g(group, topo, profile, workload="cached", h=None, w=None, cc=None):
        hits = [
            v for v in s283.values()
            if v["group"] == group and v["topo"] == topo and v["profile"] == profile and v["workload"] == workload
            and (h is None or v["host_cores"] == h) and (w is None or v["window"] == w)
            and (cc is None or v["cqe_compress"] == cc)
        ]
        assert len(hits) == 1, (group, topo, profile, workload, h, w, cc, len(hits))
        return hits[0]

    def g282(group, topo, h, w):
        hits = [v for v in s282 if v["group"] == group and v["topo"] == topo and v["host_cores"] == h
                and v["window"] == w and v["workload"] == "cached" and v["policy"] == "direct_vec4"
                and not v["dst_ip_only"] and not v["batch_mmio"] and v["drive_mode"] == "closed"]
        assert len(hits) == 1, (group, topo, h, w, len(hits))
        return hits[0]

    # §1 per-core ceilings
    host1 = g282("g1", "split_16_4", 1, 1024)
    tx1 = g282("g3", "split_16_1", 4, 1536)
    plateau = g282("g2", "split_16_4", 2, 1024)
    approx(host1["mpps_med"], 76.69, 0.005, "1 host core")
    approx(host1["host_all_cyc_med"], 52.4, 0.05, "host cyc")
    approx(tx1["mpps_med"], 69.43, 0.005, "1 TX core")
    approx(tx1["tx_cyc_med"], 28.39, 0.005, "TX cyc")
    approx(plateau["mpps_med"], 84.83, 0.005, "MRV-282 plateau")

    # §2 rx-only ladder
    lad = {p: g("A1_rxonly", "rx1", p) for p in
           ("s0_dpdk", "s1_raw", "s2d_1line", "s2l_1line", "s3l_pipe", "s3l_compact")}
    want = {
        "s0_dpdk": (27.26, 72.3, 196.2, 2.75, 29.6),
        "s1_raw": (46.47, 42.4, 90.4, 2.17, 22.8),
        "s2d_1line": (58.25, 33.8, 82.4, 1.88, 16.5),
        "s2l_1line": (61.55, 32.0, 76.3, 1.94, 15.5),
        "s3l_pipe": (69.53, 28.3, 91.4, 0.71, 8.6),
        "s3l_compact": (78.00, 25.3, 91.3, 0.40, 6.1),
    }
    for p, (mpps, cyc, inst, l1r, sb) in want.items():
        v = lad[p]
        approx(v["mpps_med"], mpps, 0.006, f"{p} mpps")
        approx(v["rx_cyc_med"], cyc, 0.05, f"{p} cyc")
        approx(v["rx_inst_med"], inst, 0.05, f"{p} inst")
        approx(v["rx_l1r_med"], l1r, 0.005, f"{p} l1r")
        approx(v["rx_sb_med"], sb, 0.05, f"{p} sb")
    approx(lad["s1_raw"]["mpps_med"] / lad["s0_dpdk"]["mpps_med"], 1.70, 0.006, "S1 +70%")
    approx(lad["s3l_compact"]["mpps_med"] / lad["s0_dpdk"]["mpps_med"], 2.86, 0.005, "2.86x")
    approx(lad["s3l_compact"]["rx_inst_med"] / lad["s3l_compact"]["rx_cyc_med"], 3.61, 0.005, "IPC rx-only")
    approx(tx1["mpps_med"] / lad["s0_dpdk"]["mpps_med"], 2.55, 0.005, "TX/RX ratio")
    approx(host1["mpps_med"] / lad["s0_dpdk"]["mpps_med"], 2.81, 0.005, "host/RX ratio")

    # §3 wc-sink and single-flow E2E
    wc = g("A2_wcsink", "rx1", "s3l_compact")
    approx(wc["mpps_med"], 70.98, 0.005, "wc-sink")
    approx(wc["rx_inst_med"] / wc["rx_cyc_med"], 3.85, 0.005, "IPC wc")
    approx(g("A2_wcsink", "rx1", "s0_dpdk")["mpps_med"], 25.10, 0.005, "wc-sink S0")
    e2e = {p: g("B1_e2e_sf", "split_1_1", p)["mpps_med"] for p in
           ("s0_dpdk", "s1_raw", "s2d_1line", "s2l_1line", "s3l_pipe", "s3l_compact", "s3l_b128")}
    for p, mpps in {"s0_dpdk": 30.56, "s1_raw": 43.98, "s2d_1line": 50.92, "s2l_1line": 50.72,
                    "s3l_pipe": 65.00, "s3l_compact": 65.29, "s3l_b128": 66.10}.items():
        approx(e2e[p], mpps, 0.006, f"e2e {p}")
    approx(e2e["s3l_b128"] / e2e["s0_dpdk"], 2.16, 0.005, "e2e 2.16x")

    # §4 idle latency
    approx(g("B2_w1", "split_1_1", "s0_dpdk")["p50_med"], 4.45, 1e-6, "W1 S0")
    approx(g("B2_w1", "split_1_1", "s3d_compact")["p50_med"], 4.45, 1e-6, "W1 s3d")
    approx(g("B2_w1", "split_1_1", "s3l_compact")["p50_med"], 4.85, 1e-6, "W1 s3l")
    approx(g("C_s4_w1", "split_1d2w_1", "s3d_compact")["p50_med"], 4.75, 1e-6, "W1 S4 s3d")
    approx(g("C_s4_w1", "split_1d2w_1", "s3l_compact")["p50_med"], 5.15, 1e-6, "W1 S4 s3l")

    # §5 S4
    s4 = g("C_s4_sf", "split_1d3w_1", "s3l_compact")
    approx(s4["mpps_med"], 68.91, 0.005, "S4 1d3w")
    approx(g("C_s4_sf", "split_1d2w_1", "s3l_compact")["mpps_med"], 67.32, 0.005, "S4 1d2w")
    approx(s4["mpps_med"] / tx1["mpps_med"], 0.993, 0.0005, "S4 99.3%")
    approx(s4["mpps_med"] / e2e["s0_dpdk"], 2.25, 0.005, "single flow S0 -> S4 2.25x")
    s4runs = [r for r in main_runs if r["topo"] == "split_1d3w_1"]
    assert len(s4runs) == 3
    wk = sorted(b for r in s4runs for b in r["card"]["per_core_rx_busy_pct"][1:4])
    approx(statistics.median(wk), 34.1, 0.05, "worker busy median")
    approx(min(wk), 32.3, 0.05, "worker busy min")
    approx(max(wk), 35.7, 0.05, "worker busy max")
    for r in s4runs:
        assert 82.0 <= r["card"]["per_core_rx_busy_pct"][0] <= 82.4
        assert 84.9 <= r["card"]["tx_busy_pct_avg"] <= 85.4

    # §6 multiflow
    approx(g("M_mf", "split_4_4", "s3l_compact", h=4, w=1536, cc=False)["mpps_med"], 84.20, 0.005, "4+4 CC0")
    approx(g("M_mf", "split_8_4", "s3l_compact", h=4, w=1536, cc=False)["mpps_med"], 84.66, 0.005, "8+4 CC0")
    approx(g("M_mf_cc", "split_4_4", "s3l_compact", h=4, w=3072, cc=True)["mpps_med"], 91.83, 0.005, "4+4 CC1")
    approx(g("M_mf_cc", "split_4_4", "s3l_compact", workload="synflood", h=4, w=3072, cc=True)["mpps_med"], 92.26, 0.005, "4+4 CC1 syn")
    cc84 = g("M_mf_cc", "split_8_4", "s3l_compact", h=4, w=3072, cc=True)
    approx(cc84["mpps_med"], 94.72, 0.005, "8+4 CC1")
    assert cc84["cqe_compress_active"]
    approx(2 * cc84["mpps_med"], 189.4, 0.05, "189.4 both ways")
    approx(cc84["mpps_med"] / plateau["mpps_med"], 1.117, 0.0005, "multiflow +11.7%")
    approx(4095 * 512 / 2**20, 2.0, 0.005, "compact pool 2.0 MiB")
    approx(8191 * 2176 / 2**20, 17.0, 0.05, "default pool > 16 MiB")
    w1536 = g("M_mf_cc", "split_4_4", "s3l_compact", h=4, w=1536, cc=True)
    approx(w1536["mpps_med"], 71.80, 0.005, "CC1 W1536")
    approx(w1536["p99_med"], 28.15, 1e-6, "CC1 W1536 p99")

    # §7 verification totals
    allr = st0 + main_runs
    rx_only = [r for r in allr if r["card_mode"] == "rx-only"]
    e2e_runs = [r for r in allr if r["card_mode"] != "rx-only"]
    total = sum(r["card"]["rpcs_in"] for r in rx_only) + sum(r["client"]["done"] for r in e2e_runs)
    assert total == 12_475_403_312, total
    for f in ("bad", "torn", "corrupt", "misrouted", "csum_err"):
        assert sum(r["client"][f] for r in allr) == 0, f
    for f in ("bad_wire", "eth_tx_drops", "rx_fatal_err", "rx_pool_leaked", "rx_pool_run_delta"):
        assert sum(r["card"].get(f, 0) for r in allr) == 0, f
    assert len(e2e_runs) == 113
    assert all(r["client"]["sent"] == r["client"]["done"] for r in e2e_runs)
    assert sum(r["client"]["lost"] + r["client"]["merc_rx_discards_delta"] for r in e2e_runs) == 0
    assert sum(r["client"]["merc_rx_discards_delta"] for r in allr) == 0
    sf = [r for r in e2e_runs if r["single_flow"]]
    assert sum(r["client"]["ooo"] for r in sf) == 0
    assert sum(r["client"]["done"] for r in sf) == 3_934_384_117
    assert sum(r["client"]["done"] for r in allr if r["topo"].startswith("split_1d")) == 1_131_866_089
    print("ALL FACTS VERIFIED")


if __name__ == "__main__":
    main()
