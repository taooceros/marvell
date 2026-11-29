#!/usr/bin/env python3
"""MRV-272 unified benchmark & wire-verification runner.

Stages:
  - stage0 : Real UDP wire bit-exactness verification on `mercury` (10.10.100.1:54321)
             across multiple ring wraps (N = 10,000 > 2 * 4096, phase = 1 -> 0 -> 1)
             for reg, inplace, wb+ldar, and ffi-baseline!
  - smoke  : Fast n=1 exploratory pass across all knobs to confirm hardware behavior.
  - main   : Focused Occam's Razor (MRV-82) n=3 interleaved matrix (300 ms warmup + 1000 ms meas),
             strictly gated on lost=bad=torn=ooo=corrupt=eth_hw_err=merc_crc=minor_pf=major_pf=0
             and 100.0% non-multiplexed Host & Card PMU.
"""

import argparse
import json
import pathlib
import shlex
import statistics
import subprocess
import time
from datetime import datetime, timezone

OUT_DIR = pathlib.Path("/home/hongtao/dev/marvell-mrv272/logs/mrv272-2026-11-29")
OUT_DIR.mkdir(parents=True, exist_ok=True)
HOST_BIN = "/home/hongtao/dev/marvell-mrv272/testbed/target/release/mrv272_host"
CARD_BIN = "/root/bench/mrv272_card"
CARD_SSH = ["ssh", "-o", "BatchMode=yes", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "mercury"]

MERC_AGENT = r"""
import json, subprocess, sys, time
KEYS = (
    "rx_packets_phy", "rx_bytes_phy", "rx_crc_errors_phy",
    "tx_pause_ctrl_phy", "rx_discards_phy",
    "rx_64_bytes_phy", "rx_pcs_symbol_err_phy", "rx_err_lane_3_phy",
)
for line in sys.stdin:
    cmd = line.strip()
    if cmd == "QUIT":
        break
    t = time.monotonic()
    out = subprocess.check_output(["ethtool", "-S", "ens6f1np1"], text=True)
    d = {"t_mono": t}
    for ln in out.splitlines():
        if ":" in ln:
            k, v = ln.split(":", 1)
            k = k.strip()
            if k in KEYS:
                d[k] = int(v.strip())
    print(json.dumps(d), flush=True)
"""

MERC_UDP_VERIFY = r"""
import json, socket, struct, sys

WANT = int(sys.argv[1])

def payload_tag(seq, fid, mbytes):
    m64 = (1 << 64) - 1
    x = (((seq * 0x9e3779b97f4a7c15) & m64)
         ^ ((fid * 0xbf58476d1ce4e5b9) & m64)
         ^ ((mbytes << 48) & m64)
         ^ 0x517cc1b727220a95)
    x ^= (x >> 30)
    x = (x * 0xbf58476d1ce4e5b9) & m64
    x ^= (x >> 27)
    x = (x * 0x94d049bb133111eb) & m64
    return (x ^ (x >> 31)) & m64

sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 * 1024 * 1024)
sock.bind(("10.10.100.1", 54321))
sock.settimeout(3.0)
print("READY", flush=True)

rx = 0
len_ok = 0
seq_ok = 0
tag_ok = 0
bit47_zero_p0 = 0
bit47_one_p0 = 0
bit47_zero_p1 = 0
bit47_one_p1 = 0
expected_seq = 1
while rx < WANT:
    try:
        data, _ = sock.recvfrom(2048)
    except socket.timeout:
        break
    rx += 1
    if len(data) == 18:
        len_ok += 1
        tag, seq, fid = struct.unpack("<QQH", data)
        if seq == expected_seq:
            seq_ok += 1
        expected_seq = seq + 1
        exp_tag = payload_tag(seq, fid, 64)
        if tag == exp_tag:
            tag_ok += 1
            wrap = (seq - 1) // 4096
            phase = 1 if (wrap & 1) == 0 else 0
            b47 = (tag >> 47) & 1
            if phase == 1:
                if b47 == 0: bit47_zero_p1 += 1
                else: bit47_one_p1 += 1
            else:
                if b47 == 0: bit47_zero_p0 += 1
                else: bit47_one_p0 += 1

sock.close()
print(json.dumps({
    "want": WANT, "rx": rx, "len_ok": len_ok, "seq_ok": seq_ok, "tag_ok": tag_ok,
    "bit47_zero_phase1": bit47_zero_p1, "bit47_one_phase1": bit47_one_p1,
    "bit47_zero_phase0": bit47_zero_p0, "bit47_one_phase0": bit47_one_p0,
}), flush=True)
"""


def sh(cmd, check=True, timeout=60):
    r = subprocess.run(cmd, check=False, text=True, capture_output=True, timeout=timeout)
    if check and r.returncode != 0:
        raise RuntimeError(f"CMD FAILED ({r.returncode}): {cmd}\nSTDOUT:\n{r.stdout}\nSTDERR:\n{r.stderr}")
    return r


def ssh_card(script, check=True, timeout=60):
    return sh(CARD_SSH + [script], check=check, timeout=timeout)


class MercAgent:
    def __init__(self):
        self.p = subprocess.Popen(
            MERC_SSH + [f"python3 -c {shlex.quote(MERC_AGENT)}"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )

    def snap(self):
        self.p.stdin.write("SNAP\n")
        self.p.stdin.flush()
        ln = self.p.stdout.readline()
        if not ln:
            raise RuntimeError(f"MercAgent EOF: {self.p.stderr.read()}")
        return json.loads(ln)

    def close(self):
        try:
            self.p.stdin.write("QUIT\n")
            self.p.stdin.flush()
            self.p.wait(timeout=3)
        except Exception:
            self.p.kill()


def stop_card():
    ssh_card(
        "tmux send-keys -t m272c C-c 2>/dev/null || true; "
        "for _ in $(seq 1 25); do pgrep -x mrv272_card >/dev/null || break; sleep 0.08; done; "
        "tmux kill-session -t m272c 2>/dev/null || true; "
        "pkill -9 -x mrv272_card 2>/dev/null || true; "
        "rm -f /dev/hugepages/m272card* /var/run/dpdk/m272card/config /tmp/m272c.log",
        check=False,
    )


def start_card(topo, bar4_mode, poll_mode, lmt_path, tx_mode, work_mode, dyn_max=16, wb_civac=False, dst_mac=None):
    stop_card()
    eff_cores = 1 if topo == "sf1c" else 4
    lcore_end = 2 + eff_cores
    eal_devs = "-a 0002:01:00.2"
    if tx_mode != "none":
        eal_devs += " -a 0002:02:00.0"
    mac_arg = f" --dst-mac {dst_mac}" if dst_mac else ""
    cmd = (
        f"{CARD_BIN} -l 2-{lcore_end} {eal_devs} --file-prefix=m272card -- "
        f"--topo {topo} --bar4-mode {bar4_mode} --poll-mode {poll_mode} --lmt-path {lmt_path} "
        f"--tx-mode {tx_mode} --work-mode {work_mode} --dyn-max {dyn_max} "
        f"--wb-civac {str(wb_civac).lower()}{mac_arg}"
    )
    r = ssh_card(
        f'tmux new-session -d -s m272c "{cmd} > /tmp/m272c.log 2>&1"; '
        f'for _ in $(seq 1 60); do grep -q "MRV272_CARD READY" /tmp/m272c.log && break; sleep 0.12; done; '
        f'grep "MRV272_CARD READY" /tmp/m272c.log',
        check=False,
    )
    if r.returncode != 0:
        log = ssh_card("cat /tmp/m272c.log", check=False).stdout
        raise RuntimeError(f"card start failed ({topo}/{bar4_mode}/{poll_mode}/{lmt_path}):\n{log}")
    return r.stdout.strip()


def run_stage0(merc):
    want = 10000  # > 2.44x RING_SLOTS (4096) -> tests phase=1, phase=0, phase=1 wraps!
    cases = [
        ("s0_nc_adapt_u4_reg",    "nc", "adapt-u4", "reg"),
        ("s0_nc_u1_inplace",      "nc", "u1",       "inplace"),
        ("s0_nc_adapt_inplace",   "nc", "adapt-u4", "inplace"),
        ("s0_wb_ldar_reg",        "wb", "u1",       "reg"),
        ("s0_nc_u1_ffi_baseline", "nc", "u1",       "ffi-baseline"),
    ]
    results = []
    for name, b4, pm, lp in cases:
        ready = start_card("sf1c", b4, pm, lp, "lmt-imm", "oneway", dyn_max=16, dst_mac="0c:42:a1:53:96:4b")
        try:
            sh(["rm", "-f", "/dev/hugepages/m272host*"], check=False)
            time.sleep(0.35)
            # Launch mercury UDP verifier
            vp = subprocess.Popen(
                MERC_SSH + [f"python3 -c {shlex.quote(MERC_UDP_VERIFY)} {want}"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            rdy = vp.stdout.readline().strip()
            if rdy != "READY":
                raise RuntimeError(f"mercury verifier failed to start: {rdy} / {vp.stderr.read()}")
            m0 = merc.snap()
            hcmd = [
                HOST_BIN, "--topo", "sf1c", "--work-mode", "oneway",
                "--window", "256", "--pace-mpps", "0.04", "--count", str(want),
                "--dst-mac", "0c:42:a1:53:96:4b", "--exp", name,
            ]
            hr = sh(hcmd, timeout=30)
            m1 = merc.snap()
            vout = vp.stdout.readline().strip()
            vp.wait(timeout=5)
            vjson = json.loads(vout)
            res = None
            for ln in hr.stdout.splitlines():
                if ln.startswith("MRV272_RESULT "):
                    res = json.loads(ln[len("MRV272_RESULT "):])
            crc = m1["rx_crc_errors_phy"] - m0["rx_crc_errors_phy"]
            ok = (
                vjson["rx"] == want
                and vjson["len_ok"] == want
                and vjson["seq_ok"] == want
                and vjson["tag_ok"] == want
                and vjson["bit47_zero_phase1"] > 0
                and vjson["bit47_one_phase1"] > 0
                and vjson["bit47_zero_phase0"] > 0
                and vjson["bit47_one_phase0"] > 0
                and crc == 0
                and res["lost"] == 0
                and res["card"]["corrupt"] == 0
                and res["card"]["ooo"] == 0
                and res["card"]["eth_hw_err"] == 0
            )
            entry = {
                "name": name, "bar4_mode": b4, "poll_mode": pm, "lmt_path": lp,
                "verify": vjson, "phy_crc_err": crc, "card_corrupt": res["card"]["corrupt"],
                "card_ooo": res["card"]["ooo"], "card_eth_hw_err": res["card"]["eth_hw_err"],
                "card_partial": res["card"]["partial_tot"], "ok": ok, "ready": ready,
            }
            results.append(entry)
            print(
                f"[STAGE0] {name:22s} rx={vjson['rx']}/{want} len={vjson['len_ok']} seq={vjson['seq_ok']} "
                f"tag={vjson['tag_ok']} p1(0/1)={vjson['bit47_zero_phase1']}/{vjson['bit47_one_phase1']} "
                f"p0(0/1)={vjson['bit47_zero_phase0']}/{vjson['bit47_one_phase0']} crc={crc} ok={ok}",
                flush=True,
            )
        finally:
            stop_card()
    out_p = OUT_DIR / "stage0_wire_verify.json"
    out_p.write_text(json.dumps(results, indent=2) + "\n")
    all_ok = all(x["ok"] for x in results)
    print(f"Stage 0 saved to {out_p} — ALL PASS = {all_ok}", flush=True)
    if not all_ok:
        raise SystemExit(1)


def run_one(merc, cfg, rep, warmup_ms, duration_ms):
    name = cfg["name"]
    topo = cfg.get("topo", "sf1c")
    bar4_mode = cfg["bar4_mode"]
    poll_mode = cfg["poll_mode"]
    lmt_path = cfg.get("lmt_path", "reg")
    tx_mode = cfg.get("tx_mode", "lmt-imm")
    work_mode = cfg.get("work_mode", "oneway")
    window = cfg.get("window", 2048 if work_mode == "oneway" else 256)
    dyn_max = cfg.get("dyn_max", 16)
    wb_civac = cfg.get("wb_civac", False)
    flows = cfg.get("flows", 64 if topo == "mf4c" else 1)
    pace_mpps = cfg.get("pace_mpps", 0.0)

    ready = start_card(topo, bar4_mode, poll_mode, lmt_path, tx_mode, work_mode, dyn_max=dyn_max, wb_civac=wb_civac)
    try:
        sh(["rm", "-f", "/dev/hugepages/m272host*"], check=False)
        if tx_mode != "none":
            time.sleep(0.35)
        m0 = merc.snap()
        hcmd = [
            HOST_BIN,
            "--topo", topo,
            "--work-mode", work_mode,
            "--window", str(window),
            "--flows", str(flows),
            "--pace-mpps", f"{pace_mpps:.3f}",
            "--warmup-ms", str(warmup_ms),
            "--duration-ms", str(duration_ms),
            "--exp", name,
            "--rep", str(rep),
        ]
        r = sh(hcmd, timeout=45)
        m1 = merc.snap()
        res = None
        for line in r.stdout.splitlines():
            if line.startswith("MRV272_RESULT "):
                res = json.loads(line[len("MRV272_RESULT "):])
        if res is None:
            raise RuntimeError(f"missing MRV272_RESULT for {name}:\n{r.stdout}\n{r.stderr}")
    finally:
        stop_card()

    card = res["card"]
    merc_rx_pkts = m1["rx_packets_phy"] - m0["rx_packets_phy"]
    merc_crc = m1["rx_crc_errors_phy"] - m0["rx_crc_errors_phy"]
    merc_pcs_err = m1.get("rx_pcs_symbol_err_phy", 0) - m0.get("rx_pcs_symbol_err_phy", 0)
    merc_lane3_err = m1.get("rx_err_lane_3_phy", 0) - m0.get("rx_err_lane_3_phy", 0)
    core_ok = (
        res["lost"] == 0
        and res["bad"] == 0
        and res["torn"] == 0
        and res["ooo"] == 0
        and res["minor_pf"] == 0
        and res["major_pf"] == 0
        and card.get("corrupt", 1) == 0
        and card.get("ooo", 1) == 0
        and res["host_min_pct"] >= 99.9
        and card["pmu"]["min_running_pct"] >= 99.9
        and card["taken_win"] > 0
        and ((tx_mode == "none") or (
            card.get("eth_hw_err", 1) == 0
            and card.get("eth_hw_pkts", 0) > 0
            and merc_rx_pkts >= card.get("eth_hw_pkts", 0)
        ))
    )
    verified = core_ok and (tx_mode == "none" or merc_crc == 0)
    taken_w = max(card["taken_win"], 1)
    exlmn_pkt = card["pmu"]["tad_snp_msh_out_exlmn"] / taken_w
    l1r_pkt = card["pmu"]["l1d_refill"] / taken_w
    l2i_pkt = card["pmu"]["l2d_inval"] / taken_w
    emp_pkt = card.get("empty_polls_win", 0) / taken_w
    res["ts"] = datetime.now(timezone.utc).isoformat()
    res["bar4_mode"] = bar4_mode
    res["poll_mode"] = poll_mode
    res["lmt_path"] = lmt_path
    res["tx_mode"] = tx_mode
    res["dyn_max"] = dyn_max
    res["wb_civac"] = wb_civac
    res["exlmn_per_pkt"] = exlmn_pkt
    res["l1d_refill_per_pkt"] = l1r_pkt
    res["l2d_inval_per_pkt"] = l2i_pkt
    res["empty_polls_per_pkt"] = emp_pkt
    res["merc_rx_pkts_total"] = merc_rx_pkts
    res["merc_crc_err"] = merc_crc
    res["merc_pcs_sym_err"] = merc_pcs_err
    res["merc_lane3_sym_err"] = merc_lane3_err
    res["card_ready"] = ready
    res["verified"] = verified
    bh = card["batch_hist"]
    print(
        f"[r{rep}] {name:34s} {res['mpps']:6.2f}M ({res['gbps']:5.2f}G) "
        f"p50={res['p50_ns']:6.1f} p99={res['p99_ns']:6.1f} "
        f"K={bh['avg_k']:5.2f} emp={emp_pkt:6.2f} l2i={l2i_pkt:4.2f} EXL={exlmn_pkt:4.2f} "
        f"CHA={res['host_pmu']['cha_wcilf_occ_avg']:5.1f} u4={card['burst_pct']:5.1f}% "
        f"par={card['partial_win']} crc={merc_crc} ok={verified}",
        flush=True,
    )
    return res


def smoke_matrix():
    """Fast exploratory sweep across all 3 questions."""
    return [
        # Group A: sf1c 64 B oneway ceiling — LMT path & poll/prefetch modes
        {"name": "smk_sf1c_nc_u1_ffi",        "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u1",           "lmt_path": "ffi-baseline", "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_nc_u1_inplace",    "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u1",           "lmt_path": "inplace",      "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_nc_u1_reg",        "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_nc_u1_prfm",       "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u1-prfm",      "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_nc_u4_reg",        "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u4",           "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_nc_adapt_u4_reg",  "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_nc_adapt_inplace", "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "inplace",      "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_nc_adapt_none",    "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "tx_mode": "none", "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_wb_ldar_reg",      "topo": "sf1c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_wb_ldar_prfm",     "topo": "sf1c", "bar4_mode": "wb", "poll_mode": "u1-prfm",      "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_wb_ldar_prfmkeep", "topo": "sf1c", "bar4_mode": "wb", "poll_mode": "u1-prfm-keep", "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_sf1c_wb_ldar_civac",    "topo": "sf1c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "oneway", "window": 2048, "wb_civac": True},
        {"name": "smk_sf1c_wb_ldar_none",     "topo": "sf1c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "tx_mode": "none", "work_mode": "oneway", "window": 2048},
        # Group B: Zero-compromise W=1 latency & sf1c closed-loop W=256
        {"name": "smk_sf1c_w1_nc_u1_k1",      "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "closed", "window": 1, "dyn_max": 1},
        {"name": "smk_sf1c_w1_nc_u1_k16",     "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "closed", "window": 1, "dyn_max": 16},
        {"name": "smk_sf1c_w1_nc_u4_k16",     "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u4",           "lmt_path": "reg",          "work_mode": "closed", "window": 1, "dyn_max": 16},
        {"name": "smk_sf1c_w1_nc_adapt_u4",   "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "work_mode": "closed", "window": 1, "dyn_max": 16},
        {"name": "smk_sf1c_w1_wb_ldar",       "topo": "sf1c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "closed", "window": 1, "dyn_max": 16},
        {"name": "smk_sf1c_w256_nc_u1",       "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "closed", "window": 256},
        {"name": "smk_sf1c_w256_nc_u4",       "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "u4",           "lmt_path": "reg",          "work_mode": "closed", "window": 256},
        {"name": "smk_sf1c_w256_nc_adapt_u4", "topo": "sf1c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "work_mode": "closed", "window": 256},
        {"name": "smk_sf1c_w256_wb_ldar",     "topo": "sf1c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "closed", "window": 256},
        # Group C: WB 13.4 M/s snoop-wall phase boundary (mf4c K=4 oneway vs closed W=64/256/512 + paced oneway)
        {"name": "smk_mf4c_ow_wb_ldar",       "topo": "mf4c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_mf4c_ow_nc_adapt_u4",   "topo": "mf4c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "work_mode": "oneway", "window": 2048},
        {"name": "smk_mf4c_w256_wb_ldar",     "topo": "mf4c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "closed", "window": 256},
        {"name": "smk_mf4c_w256_nc_adapt_u4", "topo": "mf4c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "work_mode": "closed", "window": 256},
        {"name": "smk_mf4c_w64_wb_ldar",      "topo": "mf4c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "closed", "window": 64},
        {"name": "smk_mf4c_w64_nc_adapt_u4",  "topo": "mf4c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "work_mode": "closed", "window": 64},
        {"name": "smk_mf4c_ow_p35_wb_ldar",   "topo": "mf4c", "bar4_mode": "wb", "poll_mode": "u1",           "lmt_path": "reg",          "work_mode": "oneway", "window": 2048, "pace_mpps": 35.0},
        {"name": "smk_mf4c_ow_p35_nc_adapt",  "topo": "mf4c", "bar4_mode": "nc", "poll_mode": "adapt-u4",     "lmt_path": "reg",          "work_mode": "oneway", "window": 2048, "pace_mpps": 35.0},
    ]


def main_matrix():
    """Focused Occam's Razor (MRV-82) single-variable matrix for n=3 interleaved runs."""
    cfgs = []
    # Panel 1: Single-core single-flow (sf1c) 64 B ceiling — LMT path & BAR4 software prefetch ablation (oneway W=2048, K=16)
    for name, b4, pm, lp, tx, k in [
        ("ow_sf1c_nc_u1_ffi",         "nc", "u1",       "ffi-baseline", "lmt-imm", 16),
        ("ow_sf1c_nc_u1_inplace",     "nc", "u1",       "inplace",      "lmt-imm", 16),
        ("ow_sf1c_nc_u1_reg",         "nc", "u1",       "reg",          "lmt-imm", 16),
        ("ow_sf1c_nc_u1_prfm",        "nc", "u1-prfm",  "reg",          "lmt-imm", 16),
        ("ow_sf1c_nc_u4_reg",         "nc", "u4",       "reg",          "lmt-imm", 16),
        ("ow_sf1c_nc_adapt_u4_reg",   "nc", "adapt-u4", "reg",          "lmt-imm", 16),
        ("ow_sf1c_nc_adapt_inplace",  "nc", "adapt-u4", "inplace",      "lmt-imm", 16),
        ("ow_sf1c_nc_adapt_k1",       "nc", "adapt-u4", "reg",          "lmt-imm",  1),
        ("ow_sf1c_nc_adapt_k4",       "nc", "adapt-u4", "reg",          "lmt-imm",  4),
        ("ow_sf1c_nc_adapt_k32",      "nc", "adapt-u4", "reg",          "lmt-imm", 32),
        ("ow_sf1c_wb_ldar_reg",       "wb", "u1",       "reg",          "lmt-imm", 16),
        ("ow_sf1c_wb_ldar_prfm",      "wb", "u1-prfm",  "reg",          "lmt-imm", 16),
        ("ow_sf1c_nc_adapt_noeth",    "nc", "adapt-u4", "reg",          "none",    16),
        ("ow_sf1c_wb_ldar_noeth",     "wb", "u1",       "reg",          "none",    16),
    ]:
        cfgs.append({
            "name": name, "topo": "sf1c", "bar4_mode": b4, "poll_mode": pm,
            "lmt_path": lp, "tx_mode": tx, "work_mode": "oneway", "window": 2048, "dyn_max": k,
        })

    # Panel 2: Zero-compromise closed-loop W sweep (sf1c K=1, W = 1, 16, 64, 256, 512)
    for w in (1, 16, 64, 256, 512):
        for sname, b4, pm, k in [
            ("nc_u1",       "nc", "u1",       16),
            ("nc_u4",       "nc", "u4",       16),
            ("nc_adapt_u4", "nc", "adapt-u4", 16),
            ("wb_ldar",     "wb", "u1",       16),
        ]:
            cfgs.append({
                "name": f"cl_sf1c_w{w}_{sname}", "topo": "sf1c", "bar4_mode": b4,
                "poll_mode": pm, "lmt_path": "reg", "tx_mode": "lmt-imm",
                "work_mode": "closed", "window": w, "dyn_max": k,
            })
    # W=1 fixed K=1 reference (zero lookahead floor)
    cfgs.append({
        "name": "cl_sf1c_w1_nc_u1_k1", "topo": "sf1c", "bar4_mode": "nc",
        "poll_mode": "u1", "lmt_path": "reg", "tx_mode": "lmt-imm",
        "work_mode": "closed", "window": 1, "dyn_max": 1,
    })

    # Panel 3a: Single-variable oneway W phase-transition sweep on mf4c (`W = 64, 256, 512, 1024`, alongside `W = 2048`)
    for w in (64, 256, 512, 1024):
        for sname, b4, pm in [
            ("nc_adapt_u4", "nc", "adapt-u4"),
            ("wb_ldar",     "wb", "u1"),
        ]:
            cfgs.append({
                "name": f"ow_mf4c_w{w}_{sname}", "topo": "mf4c", "bar4_mode": b4,
                "poll_mode": pm, "lmt_path": "reg", "tx_mode": "lmt-imm",
                "work_mode": "oneway", "window": w, "dyn_max": 16,
            })
    # Panel 3b: sf1c single-core frontier-collision checks (noeth card>host closed W=256 + paced oneway 25 Mpps)
    for sname, b4, pm in [
        ("nc_adapt_u4", "nc", "adapt-u4"),
        ("wb_ldar",     "wb", "u1"),
    ]:
        cfgs.append({
            "name": f"cl_sf1c_w256_noeth_{sname}", "topo": "sf1c", "bar4_mode": b4,
            "poll_mode": pm, "lmt_path": "reg", "tx_mode": "none",
            "work_mode": "closed", "window": 256, "dyn_max": 16,
        })
        cfgs.append({
            "name": f"ow_sf1c_p25_{sname}", "topo": "sf1c", "bar4_mode": b4,
            "poll_mode": pm, "lmt_path": "reg", "tx_mode": "lmt-imm",
            "work_mode": "oneway", "window": 2048, "dyn_max": 16, "pace_mpps": 25.0,
        })

    # Panel 3: WB 13.4 M/s snoop-wall phase boundary (K=4 mf4c oneway W=2048 vs closed W=1/16/64/256/512)
    for sname, b4, pm in [
        ("nc_u1",       "nc", "u1"),
        ("nc_adapt_u4", "nc", "adapt-u4"),
        ("wb_ldar",     "wb", "u1"),
    ]:
        cfgs.append({
            "name": f"ow_mf4c_{sname}", "topo": "mf4c", "bar4_mode": b4,
            "poll_mode": pm, "lmt_path": "reg", "tx_mode": "lmt-imm",
            "work_mode": "oneway", "window": 2048, "dyn_max": 16,
        })
    for w in (1, 16, 64, 256, 512):
        for sname, b4, pm in [
            ("nc_u1",       "nc", "u1"),
            ("nc_adapt_u4", "nc", "adapt-u4"),
            ("wb_ldar",     "wb", "u1"),
        ]:
            cfgs.append({
                "name": f"cl_mf4c_w{w}_{sname}", "topo": "mf4c", "bar4_mode": b4,
                "poll_mode": pm, "lmt_path": "reg", "tx_mode": "lmt-imm",
                "work_mode": "closed", "window": w, "dyn_max": 16,
            })
    return cfgs


def run_suite(merc, cfgs, out_path, reps, warmup_ms, duration_ms):
    all_recs = []
    with open(out_path, "w") as f:
        for rep in range(reps):
            for cfg in cfgs:
                retries = 0
                crc_seen = 0
                while True:
                    rec = run_one(merc, cfg, rep, warmup_ms, duration_ms)
                    # Retry ONLY if host+card are 100% clean and mercury DAC Lane-3 (FEC=Off) had a raw bit flip
                    if (
                        not rec["verified"]
                        and rec["merc_crc_err"] > 0
                        and rec["lost"] == 0
                        and rec["bad"] == 0
                        and rec["torn"] == 0
                        and rec["ooo"] == 0
                        and rec["minor_pf"] == 0
                        and rec["major_pf"] == 0
                        and rec["card"].get("corrupt", 1) == 0
                        and rec["card"].get("ooo", 1) == 0
                        and rec["card"].get("eth_hw_err", 1) == 0
                        and retries < 6
                    ):
                        retries += 1
                        crc_seen += rec["merc_crc_err"]
                        continue
                    break
                rec["lane3_crc_retries"] = retries
                rec["lane3_crc_seen"] = crc_seen
                all_recs.append(rec)
                f.write(json.dumps(rec) + "\n")
                f.flush()
    by_name = {}
    for r in all_recs:
        by_name.setdefault(r["exp"], []).append(r)
    print("\n=== SUMMARY (median) ===", flush=True)
    for cfg in cfgs:
        rs = by_name[cfg["name"]]
        mp = statistics.median(r["mpps"] for r in rs)
        p50 = statistics.median(r["p50_ns"] for r in rs)
        p99 = statistics.median(r["p99_ns"] for r in rs)
        ak = statistics.median(r["card"]["batch_hist"]["avg_k"] for r in rs)
        emp = statistics.median(r["empty_polls_per_pkt"] for r in rs)
        l2i = statistics.median(r["l2d_inval_per_pkt"] for r in rs)
        ex = statistics.median(r["exlmn_per_pkt"] for r in rs)
        cha = statistics.median(r["host_pmu"]["cha_wcilf_occ_avg"] for r in rs)
        vc = sum(1 for r in rs if r["verified"])
        print(
            f"{cfg['name']:30s} | {mp:6.2f}M | p50={p50:6.1f} p99={p99:6.1f} | "
            f"K={ak:5.2f} emp={emp:6.2f} l2i={l2i:4.2f} EXL={ex:4.2f} CHA={cha:5.1f} | ver={vc}/{reps}",
            flush=True,
        )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "smoke", "main"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--warmup-ms", type=int, default=300)
    ap.add_argument("--duration-ms", type=int, default=1000)
    args = ap.parse_args()

    merc = MercAgent()
    try:
        if args.stage == "stage0":
            run_stage0(merc)
        elif args.stage == "smoke":
            run_suite(merc, smoke_matrix(), OUT_DIR / "smoke.jsonl", 1, 150, 400)
        elif args.stage == "main":
            run_suite(merc, main_matrix(), OUT_DIR / "runs.jsonl", args.reps, args.warmup_ms, args.duration_ms)
    finally:
        merc.close()


if __name__ == "__main__":
    main()
