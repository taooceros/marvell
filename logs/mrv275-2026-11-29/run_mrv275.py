#!/usr/bin/env python3
"""MRV-275 unified benchmark & wire-verification runner.

Stages:
  - stage0 : Real UDP wire bit-exactness verification on `mercury` (10.10.100.1:54321)
             across multiple ring wraps (N = 10,000 > 2.44x 64B ring & > 4.88x 256B ring)
             verifying ALL 7 data paths (`tail60+vec4`, `toggle64` `ctrl`/`full` `nc-strb-vec4`,
             `toggle64` `lmt-imm`, `toggle256` `nc-strb-vec4`, `lmt-hybrid`, `l1copy-vec4`),
             all restored MSBs across both polarities and both wrap phases, and `phy_crc_err == 0`!
  - smoke  : Fast n=1 exploratory pass across all 4 panels (~25 s).
  - main   : Tight Occam's Razor (MRV-82) n=3 interleaved matrix (300 ms warmup + 1000 ms meas),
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

OUT_DIR = pathlib.Path("/home/hongtao/dev/marvell-mrv275/logs/mrv275-2026-11-29")
OUT_DIR.mkdir(parents=True, exist_ok=True)
HOST_BIN = "/home/hongtao/dev/marvell-mrv275/testbed/target/release/mrv275_host"
CARD_BIN = "/root/bench/mrv275_card"
CARD_SSH = ["ssh", "-o", "BatchMode=yes", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "mercury"]

MERC_AGENT = r"""
import json, subprocess, sys, time
KEYS = (
    "rx_packets_phy", "rx_bytes_phy", "rx_crc_errors_phy",
    "tx_pause_ctrl_phy", "rx_discards_phy",
    "rx_64_bytes_phy", "rx_256_to_511_bytes_phy",
    "rx_pcs_symbol_err_phy", "rx_err_lane_3_phy",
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
MSG_BYTES = int(sys.argv[2])
EXP_UDP_LEN = 18 if MSG_BYTES == 64 else 210
RING_SLOTS = 4096 if MSG_BYTES == 64 else 2048

M64 = (1 << 64) - 1

def payload_tag(seq, fid, mbytes):
    x = (((seq * 0x9e3779b97f4a7c15) & M64)
         ^ ((fid * 0xbf58476d1ce4e5b9) & M64)
         ^ ((mbytes << 48) & M64)
         ^ 0x517cc1b727220a95)
    x ^= (x >> 30)
    x = (x * 0xbf58476d1ce4e5b9) & M64
    x ^= (x >> 27)
    x = (x * 0x94d049bb133111eb) & M64
    return (x ^ (x >> 31)) & M64

def payload_word256(tag, k):
    x = (tag + ((k + 1) * 0x9e3779b97f4a7c15)) & M64
    x ^= (x >> 33)
    x = (x * 0xff51afd7ed558ccd) & M64
    return (x ^ (x >> 33)) & M64

sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 32 * 1024 * 1024)
sock.bind(("10.10.100.1", 54321))
sock.settimeout(4.0)
print("READY", flush=True)

rx = 0
len_ok = 0
seq_ok = 0
tag_ok = 0
body_ok = 0
phase1_cnt = 0
phase0_cnt = 0
bit_combos = [0] * 8  # for 64B: bit0=tag[47]; for 256B: (b63[7], b127[7], b191[7])
expected_seq = 1

pkts = []
while len(pkts) < WANT:
    try:
        data, _ = sock.recvfrom(2048)
    except socket.timeout:
        break
    pkts.append(data)

rx = len(pkts)
for data in pkts:
    if len(data) == EXP_UDP_LEN:
        len_ok += 1
        tag, seq, fid = struct.unpack_from("<QQH", data, 0)
        if seq == expected_seq:
            seq_ok += 1
        expected_seq = seq + 1
        exp_tag = payload_tag(seq, fid, MSG_BYTES)
        if tag == exp_tag:
            tag_ok += 1
            wrap = (seq - 1) // RING_SLOTS
            if (wrap & 1) == 0:
                phase1_cnt += 1
            else:
                phase0_cnt += 1
            if MSG_BYTES == 64:
                body_ok += 1
                b47 = (tag >> 47) & 1
                bit_combos[b47] += 1
            else:
                # Verify EVERY SINGLE BYTE of the 210 B UDP payload (bytes 42..252 of L2 frame)!
                pat0_got = struct.unpack_from("<I", data, 18)[0]
                pat0_exp = payload_word256(exp_tag, 0) & 0xFFFFFFFF
                ok_b = (pat0_got == pat0_exp)
                if ok_b:
                    words = struct.unpack_from("<23Q", data, 22)
                    for k in range(23):
                        if words[k] != payload_word256(exp_tag, 1 + k):
                            ok_b = False
                            break
                if ok_b:
                    tail_got = struct.unpack_from("<I", data, 206)[0]
                    tail_exp = ((seq >> 48) & 0xFFFF) | ((fid & 0xFFFF) << 16)
                    ok_b = (tail_got == tail_exp)
                if ok_b:
                    body_ok += 1
                    # L2 offsets 63, 127, 191 correspond to UDP payload offsets 21, 85, 149
                    c = (((data[21] >> 7) & 1)
                         | (((data[85] >> 7) & 1) << 1)
                         | (((data[149] >> 7) & 1) << 2))
                    bit_combos[c] += 1

sock.close()
print(json.dumps({
    "want": WANT, "msg_bytes": MSG_BYTES, "rx": rx, "len_ok": len_ok,
    "seq_ok": seq_ok, "tag_ok": tag_ok, "body_ok": body_ok,
    "phase1_cnt": phase1_cnt, "phase0_cnt": phase0_cnt,
    "bit_combos": bit_combos,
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
        "tmux send-keys -t m275c C-c 2>/dev/null || true; "
        "for _ in $(seq 1 25); do pgrep -x mrv275_card >/dev/null || break; sleep 0.08; done; "
        "tmux kill-session -t m275c 2>/dev/null || true; "
        "pkill -9 -x mrv275_card 2>/dev/null || true; "
        "rm -f /dev/hugepages/m275card* /var/run/dpdk/m275card/config /tmp/m275c.log",
        check=False,
    )


def start_card(topo, proto, read_width, poll_mode, tx_mode, work_mode, dyn_max=64, dst_mac=None):
    stop_card()
    eff_cores = 1 if topo == "sf1c" else 4
    lcore_end = 2 + eff_cores
    eal_devs = "-a 0002:01:00.2"
    if tx_mode != "none":
        eal_devs += " -a 0002:02:00.0"
    mac_arg = f" --dst-mac {dst_mac}" if dst_mac else ""
    cmd = (
        f"{CARD_BIN} -l 2-{lcore_end} {eal_devs} --file-prefix=m275card -- "
        f"--topo {topo} --proto {proto} --read-width {read_width} "
        f"--poll-mode {poll_mode} --tx-mode {tx_mode} --work-mode {work_mode} "
        f"--dyn-max {dyn_max}{mac_arg}"
    )
    r = ssh_card(
        f'tmux new-session -d -s m275c "{cmd} > /tmp/m275c.log 2>&1"; '
        f'for _ in $(seq 1 60); do grep -q "MRV275_CARD READY" /tmp/m275c.log && break; sleep 0.12; done; '
        f'grep "MRV275_CARD READY" /tmp/m275c.log',
        check=False,
    )
    if r.returncode != 0:
        log = ssh_card("cat /tmp/m275c.log", check=False).stdout
        raise RuntimeError(f"card start failed ({topo}/{proto}/{read_width}/{poll_mode}/{tx_mode}):\n{log}")
    return r.stdout.strip()


def run_stage0(merc):
    """Real `mercury` UDP wire bit-exactness verification across all 7 data paths & multiple wraps."""
    want = 10000  # > 2.44x 64B ring (4096) & > 4.88x 256B ring (2048)!
    cases = [
        # (name, proto, read_width, poll_mode, tx_mode, dyn_max, msg_bytes)
        ("s0_64b_tail60_u8_vec4",         "tail60",    "ctrl", "adapt-u8", "vec4",        64, 64),
        ("s0_64b_toggle_ncstrb_ctrl",     "toggle64",  "ctrl", "adapt-u4", "nc-strb-vec4", 64, 64),
        ("s0_64b_toggle_ncstrb_full",     "toggle64",  "full", "adapt-u4", "nc-strb-vec4", 64, 64),
        ("s0_64b_toggle_lmt_imm",         "toggle64",  "full", "adapt-u4", "lmt-imm",     16, 64),
        ("s0_256b_toggle_ncstrb_vec4",    "toggle256", "ctrl", "adapt-u4", "nc-strb-vec4", 64, 256),
        ("s0_256b_toggle_lmt_hybrid",     "toggle256", "ctrl", "adapt-u4", "lmt-hybrid",  16, 256),
        ("s0_256b_toggle_l1copy_vec4",    "toggle256", "full", "u1",       "l1copy-vec4", 64, 256),
    ]
    results = []
    for name, proto, rw, pm, tx, dk, mbytes in cases:
        ready = start_card("sf1c", proto, rw, pm, tx, "oneway", dyn_max=dk, dst_mac="0c:42:a1:53:96:4b")
        try:
            sh(["rm", "-f", "/dev/hugepages/m275host*"], check=False)
            time.sleep(0.35)
            vp = subprocess.Popen(
                MERC_SSH + [f"python3 -c {shlex.quote(MERC_UDP_VERIFY)} {want} {mbytes}"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            rdy = vp.stdout.readline().strip()
            if rdy != "READY":
                raise RuntimeError(f"mercury verifier failed to start: {rdy} / {vp.stderr.read()}")
            m0 = merc.snap()
            hcmd = [
                HOST_BIN, "--topo", "sf1c", "--proto", proto, "--work-mode", "oneway",
                "--window", "256", "--pace-mpps", "0.02", "--count", str(want),
                "--dst-mac", "0c:42:a1:53:96:4b", "--exp", name,
            ]
            hr = sh(hcmd, timeout=30)
            m1 = merc.snap()
            vout = vp.stdout.readline().strip()
            vp.wait(timeout=5)
            vjson = json.loads(vout)
            res = None
            for ln in hr.stdout.splitlines():
                if ln.startswith("MRV275_RESULT "):
                    res = json.loads(ln[len("MRV275_RESULT "):])
            crc = m1["rx_crc_errors_phy"] - m0["rx_crc_errors_phy"]
            combos = vjson["bit_combos"]
            combos_ok = (combos[0] > 0 and combos[1] > 0) if mbytes == 64 else all(c > 0 for c in combos)
            ok = (
                vjson["rx"] == want
                and vjson["len_ok"] == want
                and vjson["seq_ok"] == want
                and vjson["tag_ok"] == want
                and vjson["body_ok"] == want
                and vjson["phase1_cnt"] > 0
                and vjson["phase0_cnt"] > 0
                and combos_ok
                and crc == 0
                and res["lost"] == 0
                and res["card"]["corrupt"] == 0
                and res["card"]["ooo"] == 0
                and res["card"]["eth_hw_err"] == 0
            )
            entry = {
                "name": name, "proto": proto, "read_width": rw, "poll_mode": pm, "tx_mode": tx,
                "msg_bytes": mbytes, "verify": vjson, "phy_crc_err": crc,
                "host_lost": res["lost"],
                "card_corrupt": res["card"]["corrupt"], "card_ooo": res["card"]["ooo"],
                "card_eth_hw_err": res["card"]["eth_hw_err"],
                "card_partial": res["card"]["partial_tot"],
                "fc_gate_stalls": res["card"]["fc_gate_stalls_tot"],
                "ok": ok, "ready": ready,
            }
            results.append(entry)
            print(
                f"[STAGE0] {name:28s} {mbytes:3d}B rx={vjson['rx']}/{want} len={vjson['len_ok']} "
                f"seq={vjson['seq_ok']} tag={vjson['tag_ok']} body={vjson['body_ok']} "
                f"p1/p0={vjson['phase1_cnt']}/{vjson['phase0_cnt']} lost={res['lost']} par={res['card']['partial_tot']} crc={crc} ok={ok}",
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
    proto = cfg["proto"]
    read_width = cfg.get("read_width", "ctrl")
    poll_mode = cfg["poll_mode"]
    tx_mode = cfg["tx_mode"]
    work_mode = cfg.get("work_mode", "oneway")
    default_win = (1024 if proto == "toggle256" else 2048) if work_mode == "oneway" else 256
    window = cfg.get("window", default_win)
    dyn_max = cfg.get("dyn_max", 16 if tx_mode in ("lmt-imm", "lmt-hybrid") else 64)
    flows = cfg.get("flows", 64 if topo == "mf4c" else 1)
    pace_mpps = cfg.get("pace_mpps", 0.0)

    ready = start_card(topo, proto, read_width, poll_mode, tx_mode, work_mode, dyn_max=dyn_max)
    try:
        sh(["rm", "-f", "/dev/hugepages/m275host*"], check=False)
        if tx_mode != "none":
            time.sleep(0.35)
        m0 = merc.snap()
        hcmd = [
            HOST_BIN,
            "--topo", topo,
            "--proto", proto,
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
            if line.startswith("MRV275_RESULT "):
                res = json.loads(line[len("MRV275_RESULT "):])
        if res is None:
            raise RuntimeError(f"missing MRV275_RESULT for {name}:\n{r.stdout}\n{r.stderr}")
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
            and card.get("eth_hw_pkts", 0) == card.get("eth_sw_win", -1) == card["taken_win"]
            and merc_rx_pkts >= card.get("eth_hw_pkts", 0)
        ))
    )
    verified = core_ok and (tx_mode == "none" or merc_crc == 0)
    taken_w = max(card["taken_win"], 1)
    exlmn_pkt = card["pmu"]["tad_snp_msh_out_exlmn"] / taken_w
    l1r_pkt = card["pmu"]["l1d_refill"] / taken_w
    l2i_pkt = card["pmu"]["l2d_inval"] / taken_w
    emp_pkt = card.get("empty_polls_win", 0) / taken_w
    cyc_pkt = card["pmu"]["cpu_cycles"] / taken_w
    ipc = card["pmu"]["inst_retired"] / max(card["pmu"]["cpu_cycles"], 1)

    res["ts"] = datetime.now(timezone.utc).isoformat()
    res["read_width"] = read_width
    res["poll_mode"] = poll_mode
    res["tx_mode"] = tx_mode
    res["dyn_max"] = dyn_max
    res["exlmn_per_pkt"] = exlmn_pkt
    res["l1d_refill_per_pkt"] = l1r_pkt
    res["l2d_inval_per_pkt"] = l2i_pkt
    res["empty_polls_per_pkt"] = emp_pkt
    res["cyc_per_pkt"] = cyc_pkt
    res["card_ipc"] = ipc
    res["merc_rx_pkts_total"] = merc_rx_pkts
    res["merc_crc_err"] = merc_crc
    res["merc_pcs_sym_err"] = merc_pcs_err
    res["merc_lane3_sym_err"] = merc_lane3_err
    res["card_ready"] = ready
    res["verified"] = verified
    bh = card["batch_hist"]
    print(
        f"[r{rep}] {name:34s} {res['mpps']:6.2f}M ({res['gbps']:5.2f}G / {res['wire_gbps']:5.2f}Gw) "
        f"p50={res['p50_ns']:6.1f} p99={res['p99_ns']:6.1f} K={bh['avg_k']:5.2f} "
        f"cyc={cyc_pkt:5.1f} IPC={ipc:4.2f} EXL={exlmn_pkt:4.2f} CHA={res['host_pmu']['cha_wcilf_occ_avg']:4.1f} "
        f"fcg={card['fc_gate_stalls_win']} par={card['partial_win']} crc={merc_crc} ok={verified}",
        flush=True,
    )
    return res


def smoke_matrix():
    """Fast n=1 sanity check across all 4 panels."""
    return [
        {"name": "smk_64_tail60_u1_b64",       "topo": "sf1c", "proto": "tail60",    "read_width": "ctrl", "poll_mode": "u1",       "tx_mode": "vec4",        "work_mode": "oneway", "window": 2048, "dyn_max": 64},
        {"name": "smk_64_tail60_adapt_u8_b64", "topo": "sf1c", "proto": "tail60",    "read_width": "ctrl", "poll_mode": "adapt-u8", "tx_mode": "vec4",        "work_mode": "oneway", "window": 2048, "dyn_max": 64},
        {"name": "smk_64_tail60_noeth",        "topo": "sf1c", "proto": "tail60",    "read_width": "ctrl", "poll_mode": "adapt-u8", "tx_mode": "none",        "work_mode": "oneway", "window": 2048, "dyn_max": 64},
        {"name": "smk_64_lmt_imm_k16",         "topo": "sf1c", "proto": "toggle64",  "read_width": "full", "poll_mode": "adapt-u4", "tx_mode": "lmt-imm",     "work_mode": "oneway", "window": 2048, "dyn_max": 16},
        {"name": "smk_64_ncstrb_full_b64",     "topo": "sf1c", "proto": "toggle64",  "read_width": "full", "poll_mode": "adapt-u4", "tx_mode": "nc-strb-vec4","work_mode": "oneway", "window": 2048, "dyn_max": 64},
        {"name": "smk_64_ncstrb_ctrl_b64",     "topo": "sf1c", "proto": "toggle64",  "read_width": "ctrl", "poll_mode": "adapt-u4", "tx_mode": "nc-strb-vec4","work_mode": "oneway", "window": 2048, "dyn_max": 64},
        {"name": "smk_64_w1_tail60_vec4",      "topo": "sf1c", "proto": "tail60",    "read_width": "ctrl", "poll_mode": "adapt-u8", "tx_mode": "vec4",        "work_mode": "closed", "window": 1,    "dyn_max": 64},
        {"name": "smk_64_w1_lmt_imm",          "topo": "sf1c", "proto": "toggle64",  "read_width": "full", "poll_mode": "adapt-u4", "tx_mode": "lmt-imm",     "work_mode": "closed", "window": 1,    "dyn_max": 16},
        {"name": "smk_64_w1_ncstrb_vec4",      "topo": "sf1c", "proto": "toggle64",  "read_width": "ctrl", "poll_mode": "adapt-u4", "tx_mode": "nc-strb-vec4","work_mode": "closed", "window": 1,    "dyn_max": 64},
        {"name": "smk_64_mf4c_tail60_u8",      "topo": "mf4c", "proto": "tail60",    "read_width": "ctrl", "poll_mode": "adapt-u8", "tx_mode": "vec4",        "work_mode": "oneway", "window": 2048, "dyn_max": 64},
        {"name": "smk_256_ncstrb_vec4_b64",    "topo": "sf1c", "proto": "toggle256", "read_width": "ctrl", "poll_mode": "adapt-u4", "tx_mode": "nc-strb-vec4","work_mode": "oneway", "window": 1024, "dyn_max": 64},
        {"name": "smk_256_lmt_hybrid_k16",     "topo": "sf1c", "proto": "toggle256", "read_width": "ctrl", "poll_mode": "adapt-u4", "tx_mode": "lmt-hybrid",  "work_mode": "oneway", "window": 1024, "dyn_max": 16},
        {"name": "smk_256_l1copy_vec4_b64",    "topo": "sf1c", "proto": "toggle256", "read_width": "full", "poll_mode": "u1",       "tx_mode": "l1copy-vec4", "work_mode": "oneway", "window": 1024, "dyn_max": 64},
        {"name": "smk_256_w1_ncstrb_vec4",     "topo": "sf1c", "proto": "toggle256", "read_width": "ctrl", "poll_mode": "adapt-u4", "tx_mode": "nc-strb-vec4","work_mode": "closed", "window": 1,    "dyn_max": 64},
        {"name": "smk_256_w1_lmt_hybrid",      "topo": "sf1c", "proto": "toggle256", "read_width": "ctrl", "poll_mode": "adapt-u4", "tx_mode": "lmt-hybrid",  "work_mode": "closed", "window": 1,    "dyn_max": 16},
        {"name": "smk_256_mf4c_ncstrb_vec4",   "topo": "mf4c", "proto": "toggle256", "read_width": "ctrl", "poll_mode": "adapt-u4", "tx_mode": "nc-strb-vec4","work_mode": "oneway", "window": 1024, "dyn_max": 64},
    ]


def main_matrix():
    """Tight Occam's Razor (MRV-82) single-variable matrix (58 configs x 3 reps = 174 runs)."""
    cfgs = []

    # =========================================================================
    # Panel 1: 64 B Scalar 8 B Control-Word-Only NC Read (`tail60`, ZERO L3 writeback)
    #          + `vec4` `df=1` `len=60` (unroll u1/u4/u8/adapt-u4/adapt-u8 & batch B=1/16/64)
    # =========================================================================
    for name, topo, pm, tx, k in [
        ("ow_sf1c_64_tail60_u1_b64",       "sf1c", "u1",       "vec4", 64),
        ("ow_sf1c_64_tail60_u4_b64",       "sf1c", "u4",       "vec4", 64),
        ("ow_sf1c_64_tail60_u8_b64",       "sf1c", "u8",       "vec4", 64),
        ("ow_sf1c_64_tail60_adapt_u4_b64", "sf1c", "adapt-u4", "vec4", 64),
        ("ow_sf1c_64_tail60_adapt_u8_b64", "sf1c", "adapt-u8", "vec4", 64),
        ("ow_sf1c_64_tail60_adapt_u8_b16", "sf1c", "adapt-u8", "vec4", 16),
        ("ow_sf1c_64_tail60_adapt_u8_b1",  "sf1c", "adapt-u8", "vec4",  1),
        ("ow_sf1c_64_tail60_u8_noeth",     "sf1c", "adapt-u8", "none", 64),
        ("ow_mf4c_64_tail60_adapt_u8_b64", "mf4c", "adapt-u8", "vec4", 64),
    ]:
        cfgs.append({
            "name": name, "topo": topo, "proto": "tail60", "read_width": "ctrl",
            "poll_mode": pm, "tx_mode": tx, "work_mode": "oneway", "window": 2048, "dyn_max": k,
        })

    # =========================================================================
    # Panel 2: 64 B Head-to-Head (`toggle64` 4-beat 1-bit strip):
    #          BAR4 In-Place `3x NC strb + batch dsb st + vec4` (B=1/16/64, full vs ctrl)
    #          vs Register Strip + Copy-to-LMT `LMT-IMM` (K=1, 16)
    # =========================================================================
    for name, topo, rw, pm, tx, k in [
        ("ow_sf1c_64_lmt_imm_k1",          "sf1c", "full", "adapt-u4", "lmt-imm",      1),
        ("ow_sf1c_64_lmt_imm_k16",         "sf1c", "full", "adapt-u4", "lmt-imm",     16),
        ("ow_sf1c_64_ncstrb_full_b1",      "sf1c", "full", "adapt-u4", "nc-strb-vec4", 1),
        ("ow_sf1c_64_ncstrb_full_b16",     "sf1c", "full", "adapt-u4", "nc-strb-vec4",16),
        ("ow_sf1c_64_ncstrb_full_b64",     "sf1c", "full", "adapt-u4", "nc-strb-vec4",64),
        ("ow_sf1c_64_ncstrb_ctrl_u1_b64",  "sf1c", "ctrl", "u1",       "nc-strb-vec4",64),
        ("ow_sf1c_64_ncstrb_ctrl_u4_b64",  "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4",64),
        ("ow_sf1c_64_ncstrb_ctrl_u4_b16",  "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4",16),
        ("ow_sf1c_64_ncstrb_ctrl_u4_b1",   "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4", 1),
        ("ow_mf4c_64_lmt_imm_k16",         "mf4c", "full", "adapt-u4", "lmt-imm",     16),
        ("ow_mf4c_64_ncstrb_ctrl_b64",     "mf4c", "ctrl", "adapt-u4", "nc-strb-vec4",64),
    ]:
        cfgs.append({
            "name": name, "topo": topo, "proto": "toggle64", "read_width": rw,
            "poll_mode": pm, "tx_mode": tx, "work_mode": "oneway", "window": 2048, "dyn_max": k,
        })

    # =========================================================================
    # Panel 3: 64 B Closed-Loop `W = 1, 16, 64, 256, 512` (`sf1c`):
    #          `tail60_vec4` vs `ncstrb_vec4` vs `lmt_imm` (W=1 idle latency & saturation Pareto!)
    # =========================================================================
    for w in (1, 16, 64, 256, 512):
        for sname, proto, rw, pm, tx, k in [
            ("tail60_vec4", "tail60",   "ctrl", "adapt-u8", "vec4",        64),
            ("ncstrb_vec4", "toggle64", "ctrl", "adapt-u4", "nc-strb-vec4",64),
            ("lmt_imm",     "toggle64", "full", "adapt-u4", "lmt-imm",     16),
        ]:
            cfgs.append({
                "name": f"cl_sf1c_64_w{w}_{sname}", "topo": "sf1c", "proto": proto,
                "read_width": rw, "poll_mode": pm, "tx_mode": tx,
                "work_mode": "closed", "window": w, "dyn_max": k,
            })
    # W=1 single-variable isolation references (full-read nc-strb + fixed B=1/K=1 floors)
    for name, proto, rw, pm, tx, k in [
        ("cl_sf1c_64_w1_ncstrb_full",   "toggle64", "full", "adapt-u4", "nc-strb-vec4", 64),
        ("cl_sf1c_64_w1_tail60_u1_b1",  "tail60",   "ctrl", "u1",       "vec4",          1),
        ("cl_sf1c_64_w1_lmt_imm_k1",    "toggle64", "full", "u1",       "lmt-imm",       1),
    ]:
        cfgs.append({
            "name": name, "topo": "sf1c", "proto": proto, "read_width": rw,
            "poll_mode": pm, "tx_mode": tx, "work_mode": "closed", "window": 1, "dyn_max": k,
        })

    # =========================================================================
    # Panel 4: 256 B (`len=252` L2, `toggle256`) Head-to-Head:
    #          `nc-strb-vec4` (4 scalar NC reads + 3x NC strb + dsb st + vec4)
    #          vs `lmt-hybrid` (42 B inline LMT hdr + 210 B SG1 df=1)
    #          vs `l1copy-vec4` (full 256 B NC read + copy to L1 ring + vec4)
    # =========================================================================
    for name, topo, rw, pm, tx, wm, win, k in [
        # sf1c Oneway W=1024
        ("ow_sf1c_256_ncstrb_vec4_u1_b64", "sf1c", "ctrl", "u1",       "nc-strb-vec4", "oneway", 1024, 64),
        ("ow_sf1c_256_ncstrb_vec4_u4_b64", "sf1c", "ctrl", "u4",       "nc-strb-vec4", "oneway", 1024, 64),
        ("ow_sf1c_256_ncstrb_vec4_a4_b64", "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4", "oneway", 1024, 64),
        ("ow_sf1c_256_ncstrb_vec4_a4_b16", "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4", "oneway", 1024, 16),
        ("ow_sf1c_256_ncstrb_vec4_a4_b1",  "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4", "oneway", 1024,  1),
        ("ow_sf1c_256_lmt_hybrid_k16",     "sf1c", "ctrl", "adapt-u4", "lmt-hybrid",   "oneway", 1024, 16),
        ("ow_sf1c_256_lmt_hybrid_k1",      "sf1c", "ctrl", "adapt-u4", "lmt-hybrid",   "oneway", 1024,  1),
        ("ow_sf1c_256_l1copy_vec4_b64",    "sf1c", "full", "u1",       "l1copy-vec4",  "oneway", 1024, 64),
        # sf1c Closed W=1, 64, 256
        ("cl_sf1c_256_w1_ncstrb_vec4",     "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4", "closed",    1, 64),
        ("cl_sf1c_256_w1_lmt_hybrid",      "sf1c", "ctrl", "adapt-u4", "lmt-hybrid",   "closed",    1, 16),
        ("cl_sf1c_256_w1_l1copy_vec4",     "sf1c", "full", "u1",       "l1copy-vec4",  "closed",    1, 64),
        ("cl_sf1c_256_w64_ncstrb_vec4",    "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4", "closed",   64, 64),
        ("cl_sf1c_256_w64_lmt_hybrid",     "sf1c", "ctrl", "adapt-u4", "lmt-hybrid",   "closed",   64, 16),
        ("cl_sf1c_256_w64_l1copy_vec4",    "sf1c", "full", "u1",       "l1copy-vec4",  "closed",   64, 64),
        ("cl_sf1c_256_w256_ncstrb_vec4",   "sf1c", "ctrl", "adapt-u4", "nc-strb-vec4", "closed",  256, 64),
        ("cl_sf1c_256_w256_lmt_hybrid",    "sf1c", "ctrl", "adapt-u4", "lmt-hybrid",   "closed",  256, 16),
        ("cl_sf1c_256_w256_l1copy_vec4",   "sf1c", "full", "u1",       "l1copy-vec4",  "closed",  256, 64),
        # mf4c Oneway W=1024 (100GbE line-rate check!)
        ("ow_mf4c_256_ncstrb_vec4_b64",    "mf4c", "ctrl", "adapt-u4", "nc-strb-vec4", "oneway", 1024, 64),
        ("ow_mf4c_256_lmt_hybrid_k16",     "mf4c", "ctrl", "adapt-u4", "lmt-hybrid",   "oneway", 1024, 16),
        ("ow_mf4c_256_l1copy_vec4_b64",    "mf4c", "full", "u1",       "l1copy-vec4",  "oneway", 1024, 64),
    ]:
        cfgs.append({
            "name": name, "topo": topo, "proto": "toggle256", "read_width": rw,
            "poll_mode": pm, "tx_mode": tx, "work_mode": wm, "window": win, "dyn_max": k,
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
        gb = statistics.median(r["gbps"] for r in rs)
        wg = statistics.median(r["wire_gbps"] for r in rs)
        p50 = statistics.median(r["p50_ns"] for r in rs)
        p99 = statistics.median(r["p99_ns"] for r in rs)
        ak = statistics.median(r["card"]["batch_hist"]["avg_k"] for r in rs)
        cyc = statistics.median(r["cyc_per_pkt"] for r in rs)
        ex = statistics.median(r["exlmn_per_pkt"] for r in rs)
        cha = statistics.median(r["host_pmu"]["cha_wcilf_occ_avg"] for r in rs)
        vc = sum(1 for r in rs if r["verified"])
        print(
            f"{cfg['name']:34s} | {mp:6.2f}M ({gb:5.2f}G / {wg:5.2f}Gw) | "
            f"p50={p50:6.1f} p99={p99:6.1f} | K={ak:5.2f} cyc={cyc:5.1f} EXL={ex:4.2f} CHA={cha:4.1f} | ver={vc}/{reps}",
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
