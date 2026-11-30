#!/usr/bin/env python3
"""Recompute every number in data/FACTS.md (and on screen / in the narration) from the raw MRV-285 / MRV-284 logs.

Medians are recomputed from the per-run records (`runs.jsonl`, n = 3 interleaved repeats per config), not copied
from `summary.json`; the clean/dirty gate is the experiment's own `check_record` from `audit_mrv285.py`.
"""

import importlib.util
import json
import statistics
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
L285 = REPO / "logs" / "mrv285-2026-11-30"
L284 = REPO / "logs" / "mrv284-2026-11-30"


def approx(got, want, tol, label):
    if abs(got - want) > tol:
        raise AssertionError(f"MISMATCH {label}: got {got}, expected {want} (tol {tol})")


def shown(got, text, label):
    """`text` is the on-screen rounding of `got` (half a unit in the last shown digit, plus float slack)."""
    dec = len(text.split(".")[1]) if "." in text else 0
    approx(got, float(text), 0.5 * 10**-dec + 1e-9, label)


def main():
    runs = [json.loads(x) for x in (L285 / "runs.jsonl").read_text().splitlines() if x.strip()]
    st0 = json.loads((L285 / "stage0_gate.json").read_text())["runs"]
    st0b = json.loads((L285 / "stage0b_gate.json").read_text())["runs"]
    solo = json.loads((L285 / "smt_solo.json").read_text())
    summ = json.loads((L285 / "summary.json").read_text())
    s284 = json.loads((L284 / "summary.json").read_text())["configs"]
    assert (len(runs), len(st0), len(st0b)) == (267, 40, 17)
    spec = importlib.util.spec_from_file_location("audit_mrv285", L285 / "audit_mrv285.py")
    audit = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(audit)

    def pick(pool, **kw):
        def ok(r):
            for k, v in kw.items():
                got = bool(r.get("smt_sibling")) if k == "smt" else r[k]
                if got != v:
                    return False
            return True
        return [r for r in pool if ok(r)]

    def med(rs, f, n=3):
        assert len(rs) == n, (len(rs), rs[0]["group"] if rs else None)
        return statistics.median(f(r) for r in rs)

    busy = lambda r: r["eff_active_busy_pct"]  # noqa: E731
    cyc = lambda r: r["active_cyc_per_pkt"]  # noqa: E731
    mpps = lambda r: r["eff_mrps"]  # noqa: E731
    inst = lambda r: r["host"]["pmu"]["instr_per_pkt"]  # noqa: E731
    stores = lambda r: r["host"]["pmu"]["stores_per_pkt"]  # noqa: E731
    gips = lambda r: r["host_mips"] / 1000.0  # noqa: E731
    p50 = lambda r: r["client"]["p50_us"]  # noqa: E731

    # §0 conditions
    spin = [r for r in runs if r["umwait"] == "off"]
    assert min(r["host_min_ghz"] for r in spin) >= 3.88
    assert summ["min_host_ghz_spin"] == 3.88
    shown(med(pick(runs, group="A1_s0", rx_opt="r0"), lambda r: r["host"]["pmu"]["ghz"]), "3.90", "cpu40 GHz")
    assert all(r["host"]["pmu"]["cpu"] == 40 for r in runs)

    # §1 context: MRV-284 one vs two host cores; MRV-285 full-rate Maglev (throughput hides RX savings)
    def g284(group, h):
        hits = [c for c in s284 if c["group"] == group and c["topo"] == "split_8_4" and c["opt_level"] == "h2"
                and c["workload"] == "cached" and c["host_cores"] == h and not c["dst_ip_only"] and c["pipe_emit"]]
        assert len(hits) == 1, (group, h, len(hits))
        return hits[0]["mrps_med"]
    shown(g284("A_84_cached", 1), "96.4", "MRV-284 H=1")
    shown(g284("D_84_h2", 2), "95.5", "MRV-284 H=2")
    e0c = {o: pick(runs, group="A2_e0_c", rx_opt=o) for o in ("r0", "r1", "r2", "r4")}
    shown(med(e0c["r0"], mpps), "95.6", "full-rate R0 Mpps")
    shown(med(e0c["r4"], mpps), "94.9", "full-rate R4 Mpps")
    shown(med(e0c["r0"], busy), "99.4", "full-rate R0 busy")
    shown(med(e0c["r4"], busy), "90.5", "full-rate R4 busy")

    # §2 R0 baseline, pure RX sink, card-synthesized, 4 rings
    s0 = {(o, f): pick(runs, group="A1_s0", rx_opt=o, wc_fence=f) for o, f in
          (("r0", "dmb"), ("r1", "dmb"), ("r2", "dmb"), ("r2", "dsb"))}
    r0 = s0[("r0", "dmb")]
    assert all(r["card"]["n_rx_lanes"] == 4 and r["card"]["rx_notify"] == "FourBeat" for r in r0)
    shown(med(r0, mpps), "177.5", "R0 Mpps")
    shown(med(r0, busy), "99.3", "R0 busy")
    shown(med(r0, cyc), "21.8", "R0 cyc")
    shown(med(r0, stores), "3.2", "R0 stores")
    shown(med(r0, inst), "34.4", "R0 inst")
    shown(med(r0, lambda r: r["host"]["pmu"]["ipc"]), "1.56", "R0 IPC")

    # §3 R1 zero write-back
    r1 = s0[("r1", "dmb")]
    shown(med(r1, busy), "99.25", "R1 busy")
    shown(med(r1, stores), "0.2", "R1 stores")
    shown(med(r1, cyc), "21.8", "R1 cyc")

    # §4 R2 batched prod_idx
    r2 = s0[("r2", "dmb")]
    assert all(r["rx_batch"] == 64 and r["card"]["avg_prod_batch"] == 64.0 for r in r2)
    shown(med(r2, mpps), "174.7", "R2 Mpps")
    shown(med(r2, busy), "45.4", "R2 busy")
    shown(med(r2, cyc), "10.1", "R2 cyc")
    wr = med(r2, lambda r: r["host"]["pmu"]["iio1_inb_wr"] / r["host"]["rx_rpcs"])
    approx(wr, 65 / 64, 0.0005, "R2 PCIe writes/pkt = 65/64")
    approx(med(r0, lambda r: r["host"]["pmu"]["iio1_inb_wr"] / r["host"]["rx_rpcs"]), 1.0, 0.0005, "R0 writes/pkt")
    shown(med(s0[("r2", "dsb")], mpps), "174.61", "R2 dsb Mpps")
    shown(med(r2, mpps), "174.71", "R2 dmb Mpps")
    w1 = lambda topo, o, um="off", tsc=90000, fence="dmb": pick(  # noqa: E731
        runs, group="A4_w1", topo=topo, rx_opt=o, umwait=um, umwait_tsc=tsc, wc_fence=fence)
    shown(med(w1("split_4_4", "r0"), p50), "4.45", "W=1 R0 p50")
    shown(med(w1("split_4_4", "r2"), p50), "4.55", "W=1 R2 p50")
    shown(med(w1("split_4_4", "r2", fence="dsb"), p50), "4.55", "W=1 R2 dsb p50")
    rtt = lambda rs: 1.0 / med(rs, mpps)  # noqa: E731  W = 1 closed loop: mean RTT = 1 / rate
    approx((rtt(w1("split_4_4", "r2")) - rtt(w1("split_4_4", "r0"))) * 1000, 55, 3, "R2 mean RTT tax ns")

    # §5 the latency shadow: stage-0 gates (n = 1) and CPU-saturated rx-sink (A1_s3, ar = 3)
    g0 = {(r["group"], r["rx_opt"]): r for r in st0 if r["topo"] == "synth_4" and r["wc_fence"] == "dmb"}
    raw, sat, vrf = g0[("S0_A1_raw", "r0")], g0[("S0_A1_sat", "r0")], g0[("S0_A1_vrf", "r0")]
    assert (sat["app_rounds"], vrf["verify_rx"]) == (1, True)
    shown(sat["host"]["pmu"]["instr_per_pkt"] - raw["host"]["pmu"]["instr_per_pkt"], "31", "+jhash inst")
    shown(vrf["host"]["pmu"]["instr_per_pkt"] - raw["host"]["pmu"]["instr_per_pkt"], "34", "+verify inst")
    for r in (raw, sat, vrf):
        shown(cyc(r), "21.8", f"stage0 {r['group']} cyc")
        shown(mpps(r), "177.5", f"stage0 {r['group']} Mpps")
    shown(sat["host"]["pmu"]["ipc"], "2.98", "IPC +jhash")
    shown(vrf["host"]["pmu"]["ipc"], "3.11", "IPC +verify")
    s3 = {o: pick(runs, group="A1_s3", rx_opt=o) for o in ("r0", "r1", "r2")}
    shown(med(s3["r2"], inst) - med(s3["r0"], inst), "-11.8", "ar=3 R2 inst saving")
    shown(med(s3["r0"], mpps), "133.95", "ar=3 R0 Mpps")
    shown(med(s3["r2"], mpps), "139.18", "ar=3 R2 Mpps")
    shown((med(s3["r2"], mpps) / med(s3["r0"], mpps) - 1) * 100, "3.9", "ar=3 +3.9%")
    assert min(med(s3[o], busy) for o in s3) > 99.0  # CPU-saturated: no idle polling left

    # §6 R3 ring consolidation (under R2) and the real 100 GbE wire
    r3 = {t: pick(runs, group="A1_s0_r3", topo=t) for t in ("synth_8", "synth_4c1", "synth_1")}
    lanes = {t: (r3[t][0]["card"]["n_rx_cores"], r3[t][0]["card"]["n_rx_lanes"]) for t in r3}
    assert lanes == {"synth_8": (8, 8), "synth_4c1": (4, 1), "synth_1": (1, 1)}, lanes
    shown(med(r3["synth_8"], busy), "47.0", "8 rings")
    shown(med(r2, busy), "45.4", "4 rings")
    shown(med(r3["synth_4c1"], busy), "37.7", "1 ring / 4 writers")
    one = r3["synth_1"]
    shown(med(one, busy), "32.2", "1 ring / 1 writer")
    shown(med(one, cyc), "7.2", "1 ring cyc")
    shown(med(one, lambda r: r["host"]["busy_ns_per_pkt"]), "1.84", "1 ring ns/pkt")
    shown(med(one, mpps), "174.7", "1 ring Mpps")
    shown(med(one, busy) / med(one, mpps) * 100, "18.4", "busy % per 100 Mpps")
    shown(med(r0, busy) / med(one, busy), "3.1", "99.3 -> 32.2 = 3.1x")
    wire = {o: pick(runs, group="A1_wire", topo="rx_4", rx_opt=o) for o in ("r0", "r1", "r2")}
    assert all(r["client_mode"] == "txonly" and r["card"]["eth_imissed"] == 0 for o in wire for r in wire[o])
    shown(min(med(wire[o], mpps) for o in wire), "98.8", "wire Mpps min")
    shown(max(med(wire[o], mpps) for o in wire), "99.0", "wire Mpps max")
    shown(med(wire["r0"], busy), "74.5", "wire R0 busy")
    shown(med(wire["r2"], busy), "33.4", "wire R2 busy")

    # §7 fixed-rate end-to-end Maglev (split_4_4, H = 1, W = 2048, Poisson, Cached)
    fx = {(rate, o): pick(runs, group=f"A2_p{rate}", rx_opt=o) for rate in (40, 60, 80) for o in ("r0", "r1", "r2", "r4")}
    want = {(40, "r0"): "57.49", (40, "r1"): "57.62", (40, "r2"): "52.69", (40, "r4"): "46.23",
            (60, "r0"): "73.48", (60, "r1"): "73.99", (60, "r2"): "65.41", (60, "r4"): "58.05",
            (80, "r0"): "88.72", (80, "r1"): "88.46", (80, "r2"): "78.08", (80, "r4"): "69.94"}
    for k, v in want.items():
        rs = fx[k]
        assert all(r["topo"] == "split_4_4" and r["window"] == 2048 and r["client_mode"] == "poisson" for r in rs)
        shown(med(rs, busy), v, f"fixed {k}")
        approx(med(rs, mpps), k[0], 0.02, f"fixed {k} offered rate")
    for rate, d in ((40, "11.3"), (60, "15.4"), (80, "18.8")):
        shown(med(fx[(rate, "r0")], busy) - med(fx[(rate, "r4")], busy), d, f"fixed {rate} delta")
    head0, head4 = 100 - med(fx[(80, "r0")], busy), 100 - med(fx[(80, "r4")], busy)
    shown(head0, "11.3", "80M headroom R0")
    shown(head4, "30.1", "80M headroom R4")
    shown(head4 / head0, "2.66", "80M headroom 2.66x")
    shown(med(fx[(80, "r0")], lambda r: r["client"]["p99_us"]) / 1000, "0.94", "80M R0 p99 ms")
    shown(med(fx[(80, "r4")], lambda r: r["client"]["p99_us"]) / 1000, "3.06", "80M R4 p99 ms")
    shown(min(med(fx[(80, o)], p50) for o in ("r0", "r1", "r2", "r4")), "21.6", "80M p50 min")
    shown(max(med(fx[(80, o)], p50) for o in ("r0", "r1", "r2", "r4")), "22.4", "80M p50 max")
    assert all(91.9 <= r["card"]["rx_busy_pct_avg"] <= 92.8 for o in ("r0", "r1", "r2", "r4") for r in fx[(80, o)])
    assert sum(r["client"]["lost"] for o in ("r0", "r1", "r2", "r4") for r in fx[(80, o)]) == 0
    rg = {t: pick(runs, group="A2_r3_p40", topo=t) for t in ("split_8_4", "split_4_4", "s4_1_3_4", "split_1_4")}
    assert {t: rg[t][0]["card"]["n_rx_lanes"] for t in rg} == {"split_8_4": 8, "split_4_4": 4, "s4_1_3_4": 1, "split_1_4": 1}
    assert all(r["rx_opt"] == "r2" and r["window"] == 1536 for t in rg for r in rg[t])
    shown(med(rg["split_8_4"], busy), "72.3", "40M 8 rings")
    shown(med(rg["split_4_4"], busy), "52.9", "40M 4 rings")
    shown(med(rg["s4_1_3_4"], busy), "45.8", "40M 1 ring (S4 1+3 cores)")
    shown(med(rg["split_1_4"], busy), "33.6", "40M 1 ring")
    shown(med(rg["split_8_4"], busy) - med(rg["split_1_4"], busy), "38.7", "40M rings delta")

    # §8 R4: CN106 NIX0 CQE RSS hash in the freed [60..64)
    shown(med(e0c["r0"], inst), "118.4", "full-rate R0 inst")
    shown(med(e0c["r2"], inst), "105.5", "full-rate R2 inst")
    shown(med(e0c["r4"], inst), "84.2", "full-rate R4 inst")
    shown(med(e0c["r0"], inst) - med(e0c["r4"], inst), "34.2", "R0 -> R4 inst saving")
    e4 = {o: pick(runs, group="A2_e4_c", rx_opt=o) for o in ("r0", "r1", "r2", "r4")}
    assert all(r["app_rounds"] == 4 and r["workload"] == "cached" for o in e4 for r in e4[o])
    for o, v in (("r0", "68.87"), ("r1", "68.84"), ("r2", "70.40"), ("r4", "77.18")):
        shown(med(e4[o], mpps), v, f"Cached+a4 {o}")
    shown(med(e4["r0"], inst), "245.3", "Cached+a4 R0 inst")
    shown(med(e4["r4"], inst), "197.4", "Cached+a4 R4 inst")
    shown((med(e4["r4"], mpps) / med(e4["r0"], mpps) - 1) * 100, "12.1", "Cached+a4 +12.1%")
    e2 = {o: pick(runs, group="A2_e2_s", rx_opt=o) for o in ("r0", "r2", "r4")}
    assert all(r["app_rounds"] == 2 and r["workload"] == "synflood" for o in e2 for r in e2[o])
    for o, v in (("r0", "67.96"), ("r2", "71.17"), ("r4", "71.75")):
        shown(med(e2[o], mpps), v, f"SYN+a2 {o}")
    shown((med(e2["r4"], mpps) / med(e2["r0"], mpps) - 1) * 100, "5.6", "SYN+a2 +5.6%")
    assert max(r["host"]["flow_hit_pct"] for o in e2 for r in e2[o]) < 0.2  # SYN flood: nearly every packet misses
    assert min(r["host"]["flow_hit_pct"] for o in e4 for r in e4[o]) > 99.9  # Cached: nearly every packet hits

    # §9 R5 low load: UMWAIT / TPAUSE, retired instructions, SMT sibling cpu104
    p1 = lambda um, tsc=90000, smt=False, g="A3_p1": pick(runs, group=g, umwait=um, umwait_tsc=tsc, smt=smt)  # noqa: E731
    shown(med(p1("off"), gips), "19.98", "1M spin GIPS")
    sw = {k: w1("split_1_4", "r2", um, tsc) for k, (um, tsc) in
          {"off": ("off", 90000), "c01": ("c01", 90000), "c02": ("c02", 90000), "tp1": ("tpause-c02", 2200),
           "tp5": ("tpause-c02", 11000)}.items()}
    shown(med(sw["off"], gips), "22.57", "W=1 spin GIPS")
    shown(med(sw["c02"], gips), "1.29", "W=1 UMWAIT GIPS")
    shown(med(sw["off"], gips) / med(sw["c02"], gips), "17.5", "UMWAIT /17.5")
    shown(med(sw["off"], gips) / med(sw["tp1"], gips), "94.3", "TPAUSE 1us /94.3")
    shown(med(sw["off"], p50), "4.55", "W=1 spin p50")
    shown(med(sw["c02"], p50), "4.55", "W=1 UMWAIT p50 (+0)")
    shown(med(sw["tp1"], p50) - med(sw["off"], p50), "0.40", "W=1 TPAUSE tax")
    approx((rtt(sw["c02"]) - rtt(sw["off"])) * 1000, 20, 1.5, "UMWAIT mean RTT tax ~+20 ns")
    shown(med(p1("off"), p50), "4.65", "1M spin p50")
    shown(med(p1("c02"), p50), "4.65", "1M UMWAIT p50 (+0)")
    shown(med(p1("tpause-c02", 2200), p50) - med(p1("off"), p50), "0.50", "1M TPAUSE tax")
    solo_mops = statistics.median(x["mops"] for x in solo)
    shown(solo_mops, "912.64", "cpu104 solo Mops/s")
    keep = lambda rs: med(rs, lambda r: r["smt_sibling"]["mops"]) / solo_mops * 100  # noqa: E731
    shown(keep(p1("off", smt=True, g="A3_smt1")), "86.7", "SMT 1M spin")
    shown(keep(p1("c02", smt=True, g="A3_smt1")), "92.6", "SMT 1M UMWAIT")
    shown(keep(p1("tpause-c02", 2200, smt=True, g="A3_smt1")), "97.9", "SMT 1M TPAUSE")
    shown(keep(p1("tpause-c02", 2200, smt=True, g="A3_smt10")), "92.5", "SMT 10M TPAUSE")
    assert all(r["smt_sibling"]["cpu"] == 104 for r in runs if r.get("smt_sibling"))
    waits = [r for r in runs if r["umwait"] != "off"]
    assert all(r["host"]["pmu"]["unhalted_pct"] == 100.0 for r in waits)  # CPU_CLK_UNHALTED keeps ticking in C0.x
    assert sum(r["host"]["umwait_timeouts"] for r in waits) == 0  # every UMWAIT / TPAUSE returned with CF = 0
    per_call = [med(rs, lambda r: r["host"]["dt_s"] * (1 - r["host"]["active_busy_pct"] / 100) / r["host"]["umwait_calls"] * 1e6)
                for rs in (sw["c01"], sw["c02"], p1("c01"), p1("c02"))]
    shown(min(per_call), "0.16", "UMWAIT us per call (W=1)")
    shown(max(per_call), "0.20", "UMWAIT us per call (1M)")

    # §10 verification totals (clean = the experiment's own audit gate)
    allr = runs + st0 + st0b
    assert len(allr) == 324
    dirty = [r for r in allr if audit.check_record(r)]
    clean = [r for r in allr if not audit.check_record(r)]
    assert (len(clean), len(dirty)) == (309, 15) and all(r["group"].startswith("S0") for r in dirty)
    assert not any(audit.check_record(r) for r in runs) and summ["bad_runs"] == []
    pk = lambda r: r["host"]["rx_rpcs"] if r["client_mode"] in ("synth", "txonly") else r["client"]["done"]  # noqa: E731
    total = sum(pk(r) for r in clean)
    assert total == 27_389_052_830 == summ["total_all_verified_pkts"], total
    assert sum(pk(r) for r in runs) == 22_320_509_302 == summ["total_main_pkts"]
    e2e = [r for r in clean if r["client_mode"] not in ("synth", "txonly")]
    vrx = [r for r in clean if r["client_mode"] in ("synth", "txonly") and r["verify_rx"]]
    hard = sum(r["client"]["done"] for r in e2e) + sum(r["host"]["rx_rpcs"] for r in vrx)
    assert hard == 12_374_337_043, hard
    assert sum(r["client"]["done"] for r in e2e) == 11_508_099_157
    assert sum(r["host"]["rx_rpcs"] for r in vrx) == 866_237_886
    r25 = sum(r["client"]["done"] for r in e2e if r["rx_opt"] in ("r2", "r4")) + \
        sum(r["host"]["rx_rpcs"] for r in vrx if r["rx_opt"] in ("r2", "r4"))
    assert r25 == 7_831_789_005, r25
    for f in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        assert sum((r["client"] or {}).get(f, 0) for r in clean) == 0, f
    for f in ("bad", "torn"):
        assert sum(r["host"][f] for r in clean) == 0, f
    main_e2e = [r for r in runs if r["client_mode"] not in ("synth", "txonly")]
    assert len(main_e2e) == 207 and all(
        r["client"]["sent"] == r["client"]["done"] == r["host"]["rx_rpcs"] == r["card"]["eth_rx_pkts"] == r["card"]["eth_tx_pkts"]
        for r in main_e2e)
    assert all(r["card"]["eth_rx_pkts"] == r["host"]["rx_rpcs"] for r in runs if r["client_mode"] == "txonly")
    assert sum(r["card"].get("rx_pool_leaked", 0) for r in clean) == 0
    pmu = min(min(r["card_tad_min_pct"], r["card_core_pmu"]["min_pct"], r["host_pmu_min_pct"],
                  r["host"]["pmu"]["min_running_pct"]) for r in allr)
    assert pmu == 100.0 == summ["min_pmu_running_pct"]
    causes = {"imissed": 0, "link": 0, "discard": 0}
    for r in dirty:
        e = " ".join(audit.check_record(r))
        causes["imissed" if "eth_imissed" in e else "discard" if "disc=" in e else "link"] += 1
    assert causes == {"imissed": 9, "link": 5, "discard": 1}, causes
    assert all(r["threads"] == 16 for r in dirty if r["client_mode"] == "txonly")
    print("ALL FACTS VERIFIED")


if __name__ == "__main__":
    main()
