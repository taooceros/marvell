#!/usr/bin/env python3
"""MRV-265 Phase B/C/D unified multi-scheme benchmark runner.
Supports:
  --smoke : fast 1-rep 250ms smoke test across all 14 scheme modes to verify 0 errors
  --phase b|c|d|all : formal n=3 interleaved runs (350ms warmup + 1000ms measure)
"""

import argparse
import json
import pathlib
import subprocess
import sys
import time
from datetime import datetime, timezone

OUT_DIR = pathlib.Path("/home/hongtao/dev/marvell-mrv265/logs/mrv265-2026-11-28")
OUT_DIR.mkdir(parents=True, exist_ok=True)
HOST_BIN = "/home/hongtao/dev/marvell-mrv265/testbed/target/release/mrv265_host"
CARD_BIN = "/root/bench/mrv265_card"
CARD_SSH = ["ssh", "-o", "BatchMode=yes", "root@10.10.0.2"]


def sh(cmd, check=True, timeout=60):
    r = subprocess.run(cmd, check=False, text=True, capture_output=True, timeout=timeout)
    if check and r.returncode != 0:
        raise RuntimeError(f"CMD FAILED ({r.returncode}): {cmd}\nSTDOUT:\n{r.stdout}\nSTDERR:\n{r.stderr}")
    return r


def ssh_card(script, check=True, timeout=60):
    return sh(CARD_SSH + [script], check=check, timeout=timeout)


def stop_card():
    ssh_card(
        "tmux send-keys -t m265c C-c 2>/dev/null || true; "
        "for _ in $(seq 1 25); do pgrep -x mrv265_card >/dev/null || break; sleep 0.1; done; "
        "tmux kill-session -t m265c 2>/dev/null || true; "
        "pkill -9 -x mrv265_card 2>/dev/null || true; "
        "rm -f /dev/hugepages/m265card* /var/run/dpdk/m265card/config",
        check=False,
    )


def start_card(scheme, work_mode, cores, msg_bytes, wb_civac=True, with_eth0=False):
    stop_card()
    eal_devs = "-a 0002:01:00.2 -a 0000:06:00.1 -a 0000:06:00.2 -a 0000:06:00.3 -a 0000:06:00.4"
    if scheme in ("s6-hw-sso", "d-hol-sso"):
        eal_devs += " -a 0002:07:00.0"
    if with_eth0:
        eal_devs += " -a 0002:02:00.0"
    eff_cores = 1 if scheme in ("s0-base", "s0b1c4dpi", "s5-carbon-revhead") else (8 if scheme == "d-hol6plus2" else cores)
    lcore_end = 2 + eff_cores
    cmd = (
        f"{CARD_BIN} -l 2-{lcore_end} {eal_devs} --file-prefix=m265card -- "
        f"--scheme {scheme} --work-mode {work_mode} --cores {eff_cores} --msg-bytes {msg_bytes} "
        f"--wb-civac {str(wb_civac).lower()}"
        + (" --with-eth0" if with_eth0 else "")
    )
    r = ssh_card(
        f'tmux new-session -d -s m265c "{cmd} > /tmp/m265c.log 2>&1"; '
        f'for i in $(seq 1 60); do grep -q "MRV265_CARD READY" /tmp/m265c.log && break; sleep 0.15; done; '
        f'grep "MRV265_CARD READY" /tmp/m265c.log',
        check=False,
    )
    if r.returncode != 0:
        log = ssh_card("cat /tmp/m265c.log", check=False).stdout
        raise RuntimeError(f"card start failed ({scheme}):\n{log}")
    return r.stdout.strip()


def run_one(cfg, rep, warmup_ms, duration_ms):
    name = cfg["name"]
    scheme = cfg["scheme"]
    work_mode = cfg["work_mode"]
    cores = cfg.get("cores", 4)
    msg_bytes = cfg.get("msg_bytes", 64)
    window = cfg.get("window", 2048)
    batch = cfg.get("batch", 16)
    flows = cfg.get("flows", 1)
    skew = cfg.get("skew", "uniform")
    wb_civac = cfg.get("wb_civac", True)
    with_eth0 = cfg.get("with_eth0", False)
    w_flow = cfg.get("w_flow", 16)
    eleph = cfg.get("elephant_flows", 4)

    ready = start_card(scheme, work_mode, cores, msg_bytes, wb_civac=wb_civac, with_eth0=with_eth0)
    try:
        sh(["rm", "-f", "/dev/hugepages/m265host*"], check=False)
        hcmd = [
            HOST_BIN,
            "--scheme", scheme,
            "--work-mode", work_mode,
            "--card-cores", str(cores),
            "--msg-bytes", str(msg_bytes),
            "--window", str(window),
            "--batch", str(batch),
            "--flows", str(flows),
            "--skew", skew,
            "--elephant-flows", str(eleph),
            "--w-flow", str(w_flow),
            "--warmup-ms", str(warmup_ms),
            "--duration-ms", str(duration_ms),
            "--exp", name,
            "--rep", str(rep),
        ]
        r = sh(hcmd, timeout=45)
        res = None
        for line in r.stdout.splitlines():
            if line.startswith("MRV265_RESULT "):
                res = json.loads(line[len("MRV265_RESULT "):])
        if res is None:
            raise RuntimeError(f"missing MRV265_RESULT for {name}:\n{r.stdout}\n{r.stderr}")
    finally:
        stop_card()

    card = res["card"]
    verified = (
        res["lost"] == 0
        and res["bad"] == 0
        and res["torn"] == 0
        and res["ooo"] == 0
        and card.get("corrupt", 1) == 0
        and card.get("ooo", 1) == 0
        and res["host_min_pct"] >= 99.9
        and card["pmu"]["min_running_pct"] >= 99.9
        and card["taken_win"] > 0
    )
    res["ts"] = datetime.now(timezone.utc).isoformat()
    res["wb_civac"] = wb_civac
    res["with_eth0"] = with_eth0
    res["card_ready"] = ready
    res["verified"] = verified
    return res


def smoke_matrix():
    return [
        {"name": "smoke_s0_64b",      "scheme": "s0-base",          "work_mode": "closed", "cores": 1, "msg_bytes": 64,   "window": 1},
        {"name": "smoke_s0b_4k",      "scheme": "s0b1c4dpi",      "work_mode": "oneway", "cores": 1, "msg_bytes": 4096, "window": 512},
        {"name": "smoke_s1_neon",     "scheme": "s1-neon-rob",      "work_mode": "oneway", "cores": 4, "msg_bytes": 64,   "window": 2048},
        {"name": "smoke_s2_epoch16",  "scheme": "s2-argon-epoch16", "work_mode": "closed", "cores": 4, "msg_bytes": 64,   "window": 256},
        {"name": "smoke_s3_8in1_zc",  "scheme": "s3-argon8in1",    "work_mode": "oneway", "cores": 1, "msg_bytes": 64,   "window": 2048, "with_eth0": True},
        {"name": "smoke_s4_nc_wb",    "scheme": "s4-carbon-nc-wb",  "work_mode": "oneway", "cores": 4, "msg_bytes": 256,  "window": 1024, "batch": 32},
        {"name": "smoke_s5_revhead",  "scheme": "s5-carbon-revhead","work_mode": "closed", "cores": 1, "msg_bytes": 64,   "window": 256,  "batch": 16},
        {"name": "smoke_s6_sso",      "scheme": "s6-hw-sso",        "work_mode": "closed", "cores": 4, "msg_bytes": 64,   "window": 256,  "batch": 16},
        {"name": "smoke_d_static4",   "scheme": "d-static4",        "work_mode": "oneway", "cores": 4, "msg_bytes": 64,   "window": 2048, "flows": 64},
        {"name": "smoke_d_hol_indma", "scheme": "d-hol-indma",      "work_mode": "hol",    "cores": 4, "msg_bytes": 64,   "window": 256,  "flows": 64},
        {"name": "smoke_d_hol_62",    "scheme": "d-hol6plus2",     "work_mode": "hol",    "cores": 8, "msg_bytes": 64,   "window": 256,  "flows": 64},
        {"name": "smoke_d_hol_sso",   "scheme": "d-hol-sso",        "work_mode": "hol",    "cores": 4, "msg_bytes": 64,   "window": 256,  "flows": 64},
    ]


def phase_b_matrix():
    # Single-flow ordered throughput across 64 B / 256 B / 1 KiB / 4 KiB
    cfgs = []
    # 64 B (all 7 schemes + S3 eth0 zero-copy + S4 civac=off single-var)
    for name, sc, cores, batch, civac, eth0 in [
        ("pb_64b_s0_1c",           "s0-base",           1, 1,  True,  False),
        ("pb_64b_s1_neon_4c",      "s1-neon-rob",       4, 32, True,  False),
        ("pb_64b_s2_epoch16_4c",   "s2-argon-epoch16",  4, 16, True,  False),
        ("pb_64b_s3_8in1_1c",      "s3-argon8in1",     1, 8,  True,  False),
        ("pb_64b_s3_8in1_1c_eth0", "s3-argon8in1",     1, 8,  True,  True),
        ("pb_64b_s3_8in1_4c",      "s3-argon8in1",     4, 8,  True,  False),
        ("pb_64b_s4_ncwb_4c",      "s4-carbon-nc-wb",   4, 32, True,  False),
        ("pb_64b_s4_ncwb_eth0",    "s4-carbon-nc-wb",   4, 32, True,  True),
        ("pb_64b_s4_ncwb_nocivac", "s4-carbon-nc-wb",   4, 32, False, False),
        ("pb_64b_s5_revhead_1c",   "s5-carbon-revhead", 1, 16, True,  False),
        ("pb_64b_s6_sso_b1_4c",    "s6-hw-sso",         4, 1,  True,  False),
        ("pb_64b_s6_sso_b16_4c",   "s6-hw-sso",         4, 16, True,  False),
    ]:
        cfgs.append({"name": name, "scheme": sc, "work_mode": "oneway", "cores": cores, "msg_bytes": 64, "window": 2048, "batch": batch, "wb_civac": civac, "with_eth0": eth0})
    # 256 B (tests 4-line NC stall vs WB prefetch vs 8-in-1 zero-copy!)
    for name, sc, cores, batch, eth0 in [
        ("pb_256b_s0_1c",           "s0-base",           1, 1,  False),
        ("pb_256b_s1_neon_4c",      "s1-neon-rob",       4, 32, False),
        ("pb_256b_s2_epoch16_4c",   "s2-argon-epoch16",  4, 16, False),
        ("pb_256b_s3_8in1_1c_eth0", "s3-argon8in1",     1, 8,  True),
        ("pb_256b_s4_ncwb_4c",      "s4-carbon-nc-wb",   4, 32, False),
        ("pb_256b_s4_ncwb_eth0",    "s4-carbon-nc-wb",   4, 32, True),
        ("pb_256b_s5_revhead_1c",   "s5-carbon-revhead", 1, 16, False),
        ("pb_256b_s6_sso_b16_4c",   "s6-hw-sso",         4, 16, False),
    ]:
        cfgs.append({"name": name, "scheme": sc, "work_mode": "oneway", "cores": cores, "msg_bytes": 256, "window": 1024, "batch": batch, "with_eth0": eth0})
    # 1 KiB and 4 KiB (real DPI FromHost VFs: 1c 1-VF vs 1c 4-VF vs 4c ordered schemes!)
    for mb in (1024, 4096):
        tag = "1k" if mb == 1024 else "4k"
        for name, sc, cores, batch in [
            (f"pb_{tag}_s0_1c_1dpi",  "s0-base",          1, 1),
            (f"pb_{tag}_s0b_1c_4dpi", "s0b1c4dpi",      1, 1),
            (f"pb_{tag}_s1_neon_4c",  "s1-neon-rob",      4, 32),
            (f"pb_{tag}_s2_epoch16",  "s2-argon-epoch16", 4, 16),
            (f"pb_{tag}_s4_ncwb_4c",  "s4-carbon-nc-wb",  4, 16),
            (f"pb_{tag}_s6_sso_4c",   "s6-hw-sso",        4, 1),
        ]:
            cfgs.append({"name": name, "scheme": sc, "work_mode": "oneway", "cores": cores, "msg_bytes": mb, "window": 512, "batch": batch})
    return cfgs


def phase_c_matrix():
    # Closed-loop W = 1 (idle latency), W = 256, W = 512 (64 B single-flow)
    cfgs = []
    schemes = [
        ("s0_1c",      "s0-base",           1, 1),
        ("s1_neon",    "s1-neon-rob",       4, 32),
        ("s2_epoch16", "s2-argon-epoch16",  4, 16),
        ("s3_8in1_1c", "s3-argon8in1",     1, 8),
        ("s4_ncwb",    "s4-carbon-nc-wb",   4, 32),
        ("s5_revhead", "s5-carbon-revhead", 1, 16),
        ("s6_sso_b1",  "s6-hw-sso",         4, 1),
        ("s6_sso_b16", "s6-hw-sso",         4, 16),
    ]
    for w in (1, 256, 512):
        for sname, sc, cores, batch in schemes:
            if w == 1 and sname == "s6_sso_b16":
                continue  # W=1 has cnt=1 identical to s6_sso_b1
            cfgs.append({"name": f"pc_w{w}_{sname}", "scheme": sc, "work_mode": "closed", "cores": cores, "msg_bytes": 64, "window": w, "batch": batch})
    return cfgs


def phase_d_matrix():
    cfgs = []
    # D1: Multi-flow multiplexing & 90% hot-flow skew (F = 1, 16, 256, 1024; uniform vs hot90)
    for f, skew in [(1, "uniform"), (16, "uniform"), (256, "uniform"), (1024, "uniform"), (256, "hot90"), (1024, "hot90")]:
        for sname, sc, cores, batch in [
            ("static4",   "d-static4",        4, 1),
            ("epoch16",   "s2-argon-epoch16", 4, 16),
            ("ncwb",      "s4-carbon-nc-wb",  4, 32),
            ("sso_b16",   "s6-hw-sso",        4, 16),
        ]:
            cfgs.append({"name": f"pd1_f{f}_{skew}_{sname}", "scheme": sc, "work_mode": "oneway", "cores": cores, "msg_bytes": 64, "window": 2048, "batch": batch, "flows": f, "skew": skew})
    # D2: Mixed-size HoL isolation (F = 64 & F = 1024: 64 B short RPCs + 4 x 4 KiB DPI elephants)
    for f in (64, 1024):
        for sname, sc, cores in [
            ("m0_fifo",   "d-hol-fifo",   4),
            ("m1_wflow",  "d-hol-wflow",  4),
            ("m2_indma",  "d-hol-indma",  4),
            ("m3_6plus2", "d-hol6plus2", 8),
            ("m4_sso",    "d-hol-sso",    4),
        ]:
            cfgs.append({"name": f"pd2_f{f}_{sname}", "scheme": sc, "work_mode": "hol", "cores": cores, "msg_bytes": 64, "window": 256, "flows": f, "elephant_flows": 4, "w_flow": 16})
    return cfgs


def fmt_line(r):
    c = r["card"]
    t_ex = c["pmu"]["tad_snp_msh_out_exlmn"] / max(c["taken_win"], 1)
    l2_i = c["pmu"]["l2d_inval"] / max(c["taken_win"], 1)
    cha = r["host_pmu"]["cha_inflight"]
    if r["work_mode"] == "Hol":
        return (
            f"[rep {r['rep']}] {r['exp']:24s} | short={r['short_mpps']:5.2f}M (p50={r['short_p50_ns']/1e3:5.2f}us p99={r['short_p99_ns']/1e3:6.2f}us) "
            f"| eleph={r['eleph_gbps']:5.2f}G | byp={c['bypass_win']:7d} | ooo={r['ooo']}/{c['ooo']} | ok={r['verified']}"
        )
    return (
        f"[rep {r['rep']}] {r['exp']:24s} | tp={r['done_mpps']:6.2f}M ({r['gbps']:5.2f}G) "
        f"| p50={r['p50_ns']:7.1f}ns p99={r['p99_ns']:7.1f}ns | ex={t_ex:4.2f} l2i={l2_i:4.2f} cha={cha:5.1f} "
        f"| err={r['lost']}/{r['bad']}/{r['ooo']}/{c['ooo']} | ok={r['verified']}"
    )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smoke", action="store_true")
    ap.add_argument("--phase", choices=["b", "c", "d", "all"], default="all")
    ap.add_argument("--reps", type=int, default=3)
    args = ap.parse_args()

    if args.smoke:
        out = OUT_DIR / "smoke_runs.jsonl"
        out.write_text("")
        for cfg in smoke_matrix():
            r = run_one(cfg, 0, warmup_ms=150, duration_ms=300)
            with out.open("a") as f:
                f.write(json.dumps(r) + "\n")
            print(fmt_line(r), flush=True)
        return

    phases = ["b", "c", "d"] if args.phase == "all" else [args.phase]
    for p in phases:
        cfgs = {"b": phase_b_matrix(), "c": phase_c_matrix(), "d": phase_d_matrix()}[p]
        out = OUT_DIR / f"phase_{p}_runs.jsonl"
        out.write_text("")
        print(f"=== Running Phase {p.upper()} ({len(cfgs)} configs x {args.reps} reps interleaved) ===", flush=True)
        for rep in range(args.reps):
            for cfg in cfgs:
                r = run_one(cfg, rep, warmup_ms=350, duration_ms=1000)
                with out.open("a") as f:
                    f.write(json.dumps(r) + "\n")
                print(fmt_line(r), flush=True)


if __name__ == "__main__":
    main()
