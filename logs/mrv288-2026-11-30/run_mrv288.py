#!/usr/bin/env python3
"""MRV-288 unified benchmark & wire-verification runner.

Tests the user's hypothesis (`MRV-288 #comment-6b964248`):
  "你试一下，现在我们卡侧向host bar写的时候，hostbar不也是wb，没准用ldxr就不会有tad问题？"

3-Part Occam's Razor single-variable matrix (20 configs x n=3 = 60 runs, < 3 min live):
  - Part 1 (4 configs, sf1c closed W=1):
      Hardware PCIe-snoop wakeup & W=1 RTT proof (`wb_slot_ldr`, `wb_slot_ldxr_wfe`,
      `nc_slot_ldr`, `wb_batch_ldxr_wfe`) with spare-core WFE watchdog audit (`wd_kicks == 0`).
  - Part 2 (6 configs, sf1c W=2048 & mf4c W=512 oneway):
      Full `Normal-WB` saturated throughput & TAD snoop-wall audit (`wb_slot_ldr` vs
      `wb_slot_ldxr_wfe` vs `nc_slot_ldr`).
  - Part 3 (10 configs, mf4c W=512 B=32 & sf1c W=2048 B=64 oneway):
      Zero-speculative-poll batched `prod_idx` (`wb_batch_ldr`, `wb_batch_ldxr_wfe`,
      `wb_batch_ldxr_wfe + dc_ivac=delayed`, `split_batch_ldxr_wfe`, `nc_batch_ldr`).
"""

import argparse
import json
import pathlib
import shlex
import statistics
import subprocess
import time
from datetime import datetime, timezone

OUT_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = OUT_DIR.parents[1]
HOST_BIN = str(REPO_ROOT / "testbed/target/release/mrv288_host")
CARD_BIN = "/root/bench/mrv288_card"
CARD_SSH = ["ssh", "-o", "BatchMode=yes", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "mercury"]

MERC_AGENT = r"""
import json, subprocess, sys
KEYS = (
    "rx_packets_phy", "rx_bytes_phy", "rx_crc_errors_phy",
    "rx_in_range_len_errors_phy", "rx_symbol_err_phy",
    "rx_pcs_symbol_err_phy", "rx_err_lane_3_phy",
)
for line in sys.stdin:
    cmd = line.strip()
    if cmd == "QUIT":
        break
    out = subprocess.check_output(["ethtool", "-S", "ens6f1np1"], text=True)
    d = {}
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
RING_SLOTS = 4096
MASK64 = (1 << 64) - 1

def payload_tag(seq, flow_id):
    x = ((seq * 0x9e3779b97f4a7c15) & MASK64) ^ ((flow_id * 0xbf58476d1ce4e5b9) & MASK64) ^ (64 << 48) ^ 0x517cc1b727220a95
    x ^= (x >> 30)
    x = (x * 0xbf58476d1ce4e5b9) & MASK64
    x ^= (x >> 27)
    x = (x * 0x94d049bb133111eb) & MASK64
    return (x ^ (x >> 31)) & MASK64

s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 * 1024 * 1024)
s.bind(("10.10.100.1", 54321))
s.settimeout(3.0)
print("READY", flush=True)

rx = 0
len_ok = 0
seq_ok = 0
tag_ok = 0
phase1_cnt = 0
phase0_cnt = 0
bad_samples = []

while rx < WANT:
    try:
        data, _ = s.recvfrom(2048)
    except socket.timeout:
        break
    rx += 1
    if len(data) == 18:
        len_ok += 1
        tag, seq, fid = struct.unpack("<QQH", data)
        exp_seq = rx
        if seq == exp_seq:
            seq_ok += 1
        exp_tag = payload_tag(exp_seq, fid)
        if tag == exp_tag:
            tag_ok += 1
        elif len(bad_samples) < 5:
            bad_samples.append({"rx": rx, "seq": seq, "fid": fid, "tag": hex(tag), "exp_tag": hex(exp_tag)})
        wrap = (exp_seq - 1) // RING_SLOTS
        if (wrap & 1) == 0:
            phase1_cnt += 1
        else:
            phase0_cnt += 1

print(json.dumps({
    "want": WANT, "rx": rx, "len_ok": len_ok, "seq_ok": seq_ok, "tag_ok": tag_ok,
    "phase1_cnt": phase1_cnt, "phase0_cnt": phase0_cnt, "bad_samples": bad_samples,
}), flush=True)
"""


def sh(cmd, check=True, timeout=60):
    r = subprocess.run(cmd, check=False, text=True, capture_output=True, timeout=timeout)
    if check and r.returncode != 0:
        raise RuntimeError(f"cmd failed ({r.returncode}): {cmd}\nSTDOUT:\n{r.stdout}\nSTDERR:\n{r.stderr}")
    return r


def ssh_card(script, check=True, timeout=60):
    return sh(CARD_SSH + [script], check=check, timeout=timeout)


class MercAgent:
    def __init__(self):
        self.p = subprocess.Popen(
            MERC_SSH + [f"python3 -u -c {shlex.quote(MERC_AGENT)}"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    def snap(self):
        self.p.stdin.write("SNAP\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError(f"mercury agent died: {self.p.stderr.read()}")
        return json.loads(line)

    def close(self):
        try:
            self.p.stdin.write("QUIT\n")
            self.p.stdin.flush()
            self.p.wait(timeout=3)
        except Exception:
            self.p.kill()


def stop_card():
    ssh_card(
        "tmux send-keys -t m288c C-c 2>/dev/null || true; "
        "for _ in $(seq 1 25); do pgrep -x mrv288_card >/dev/null || break; sleep 0.08; done; "
        "tmux kill-session -t m288c 2>/dev/null || true; "
        "pkill -9 -x mrv288_card 2>/dev/null || true; "
        "rm -f /dev/hugepages/m288card* /var/run/dpdk/m288card/config /tmp/m288c.log",
        check=False,
    )


def start_card(topo, bar4_mode, wait_mode, wb_dc_ivac, tx_mode, work_mode, dyn_max=64):
    stop_card()
    eff_cores = 1 if topo == "sf1c" else 4
    lcore_end = 2 + eff_cores
    eal_devs = "-a 0002:01:00.2"
    if tx_mode != "none":
        eal_devs += " -a 0002:02:00.0"
    cmd = (
        f"{CARD_BIN} -l 2-{lcore_end} {eal_devs} --file-prefix=m288card -- "
        f"--topo {topo} --bar4-mode {bar4_mode} --wait-mode {wait_mode} "
        f"--wb-dc-ivac {wb_dc_ivac} --tx-mode {tx_mode} --work-mode {work_mode} "
        f"--dyn-max {dyn_max}"
    )
    r = ssh_card(
        f'tmux new-session -d -s m288c "{cmd} > /tmp/m288c.log 2>&1"; '
        f'for _ in $(seq 1 60); do grep -q "MRV288_CARD READY" /tmp/m288c.log && break; sleep 0.12; done; '
        f'grep "MRV288_CARD READY" /tmp/m288c.log',
        check=False,
    )
    if r.returncode != 0:
        log = ssh_card("cat /tmp/m288c.log", check=False).stdout
        raise RuntimeError(f"card start failed ({topo}/{bar4_mode}/{wait_mode}/{wb_dc_ivac}/{tx_mode}):\n{log}")
    return r.stdout.strip()


def run_stage0(merc):
    """Real `mercury` UDP wire bit-exactness verification across all MRV-288 modes (> 2.44 ring wraps)."""
    want = 10000
    cases = [
        # (name, bar4_mode, wait_mode, wb_dc_ivac, host_batch)
        ("s0_wb_slot_ldxr_wfe",       "wb",    "slot-ldxr-wfe",  "none",    0),
        ("s0_wb_batch_ldxr_wfe",      "wb",    "batch-ldxr-wfe", "none",    32),
        ("s0_wb_batch_ldxr_ivac_del", "wb",    "batch-ldxr-wfe", "delayed", 32),
        ("s0_split_batch_ldxr_wfe",   "split", "batch-ldxr-wfe", "none",    32),
        ("s0_nc_slot_ldr",            "nc",    "slot-ldr",       "none",    0),
    ]
    results = []
    for name, b4, wm, ivac, hb in cases:
        ready = start_card("sf1c", b4, wm, ivac, "vec4", "oneway", dyn_max=64)
        try:
            sh(["rm", "-f", "/dev/hugepages/m288host*"], check=False)
            time.sleep(0.35)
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
                "--window", "256", "--host-batch", str(hb),
                "--pace-mpps", "0.02", "--count", str(want),
                "--dst-mac", "0c:42:a1:53:96:4b", "--exp", name,
            ]
            hr = sh(hcmd, timeout=30)
            m1 = merc.snap()
            vout = vp.stdout.readline().strip()
            vp.wait(timeout=5)
            vjson = json.loads(vout)
            res = None
            for ln in hr.stdout.splitlines():
                if ln.startswith("MRV288_RESULT "):
                    res = json.loads(ln[len("MRV288_RESULT "):])
            crc = m1["rx_crc_errors_phy"] - m0["rx_crc_errors_phy"]
            ok = (
                vjson["rx"] == want
                and vjson["len_ok"] == want
                and vjson["seq_ok"] == want
                and vjson["tag_ok"] == want
                and vjson["phase1_cnt"] > 0
                and vjson["phase0_cnt"] > 0
                and crc == 0
                and res["lost"] == 0
                and res["card"]["corrupt"] == 0
                and res["card"]["ooo"] == 0
                and res["card"]["eth_hw_err"] == 0
                and res["card"]["wfe_watchdog_kicks_win"] == 0
            )
            entry = {
                "name": name, "bar4_mode": b4, "wait_mode": wm, "wb_dc_ivac": ivac,
                "host_batch": hb, "verify": vjson, "phy_crc_err": crc,
                "host_lost": res["lost"],
                "card_corrupt": res["card"]["corrupt"],
                "card_ooo": res["card"]["ooo"],
                "card_eth_hw_err": res["card"]["eth_hw_err"],
                "card_partial": res["card"]["partial_tot"],
                "wfe_sleeps_win": res["card"]["wfe_sleeps_win"],
                "wfe_watchdog_kicks_win": res["card"]["wfe_watchdog_kicks_win"],
                "dc_civac_win": res["card"]["dc_civac_win"],
                "ok": ok, "ready": ready,
            }
            results.append(entry)
            print(
                f"[STAGE0] {name:26s} rx={vjson['rx']}/{want} seq={vjson['seq_ok']} tag={vjson['tag_ok']} "
                f"p1/p0={vjson['phase1_cnt']}/{vjson['phase0_cnt']} wfe={res['card']['wfe_sleeps_win']} "
                f"wd={res['card']['wfe_watchdog_kicks_win']} ivac={res['card']['dc_civac_win']} "
                f"crc={crc} ok={ok}",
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


def run_host_once(merc, cfg, rep, warmup_ms, duration_ms, ready):
    name = cfg["name"]
    topo = cfg["topo"]
    bar4_mode = cfg["bar4_mode"]
    wait_mode = cfg["wait_mode"]
    wb_dc_ivac = cfg.get("wb_dc_ivac", "none")
    tx_mode = cfg.get("tx_mode", "vec4")
    work_mode = cfg["work_mode"]
    window = cfg["window"]
    host_batch = cfg.get("host_batch", 0)
    dyn_max = cfg.get("dyn_max", 64)
    flows = cfg.get("flows", 64 if topo == "mf4c" else 1)

    sh(["rm", "-f", "/dev/hugepages/m288host*"], check=False)
    m0 = merc.snap()
    hcmd = [
        HOST_BIN,
        "--topo", topo,
        "--work-mode", work_mode,
        "--window", str(window),
        "--host-batch", str(host_batch),
        "--flows", str(flows),
        "--warmup-ms", str(warmup_ms),
        "--duration-ms", str(duration_ms),
        "--exp", name,
        "--rep", str(rep),
    ]
    r = sh(hcmd, timeout=45)
    m1 = merc.snap()
    res = None
    for line in r.stdout.splitlines():
        if line.startswith("MRV288_RESULT "):
            res = json.loads(line[len("MRV288_RESULT "):])
    if res is None:
        raise RuntimeError(f"missing MRV288_RESULT for {name}:\n{r.stdout}\n{r.stderr}")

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
    pmu = card["pmu"]
    exlmn_pkt = pmu["tad_snp_msh_out_exlmn"] / taken_w
    snp_any_pkt = pmu["tad_snp_msh_out_any"] / taken_w
    tad_retry_pkt = pmu["tad_rsp_msh_out_retry_mn"] / taken_w
    dss_rd_pkt = pmu["tad_req_msh_out_dss_rd"] / taken_w
    l1r_pkt = pmu["l1d_refill"] / taken_w
    l2r_pkt = pmu["l2d_refill"] / taken_w
    l2i_pkt = pmu["l2d_inval"] / taken_w
    emp_pkt = card.get("empty_polls_win", 0) / taken_w
    wfe_pkt = card.get("wfe_sleeps_win", 0) / taken_w
    cyc_pkt = pmu["cpu_cycles"] / taken_w
    inst_pkt = pmu["inst_retired"] / taken_w
    ipc = pmu["inst_retired"] / max(pmu["cpu_cycles"], 1)

    res["ts"] = datetime.now(timezone.utc).isoformat()
    res["part"] = cfg.get("part", 0)
    res["bar4_mode"] = bar4_mode
    res["wait_mode"] = wait_mode
    res["wb_dc_ivac"] = wb_dc_ivac
    res["tx_mode"] = tx_mode
    res["dyn_max"] = dyn_max
    res["exlmn_per_pkt"] = exlmn_pkt
    res["snp_any_per_pkt"] = snp_any_pkt
    res["tad_retry_per_pkt"] = tad_retry_pkt
    res["dss_rd_per_pkt"] = dss_rd_pkt
    res["l1d_refill_per_pkt"] = l1r_pkt
    res["l2d_refill_per_pkt"] = l2r_pkt
    res["l2d_inval_per_pkt"] = l2i_pkt
    res["empty_polls_per_pkt"] = emp_pkt
    res["wfe_sleeps_per_pkt"] = wfe_pkt
    res["cyc_per_pkt"] = cyc_pkt
    res["inst_per_pkt"] = inst_pkt
    res["card_ipc"] = ipc
    res["merc_rx_pkts_total"] = merc_rx_pkts
    res["merc_crc_err"] = merc_crc
    res["merc_pcs_sym_err"] = merc_pcs_err
    res["merc_lane3_sym_err"] = merc_lane3_err
    res["card_ready"] = ready
    res["verified"] = verified

    print(
        f"[r{rep}] {name:38s} {res['mpps']:6.2f}M p50={res['p50_ns']:6.1f} "
        f"ghz={pmu['avg_ghz']:4.2f} cyc={cyc_pkt:5.1f} l2i={l2i_pkt:4.2f} EXL={exlmn_pkt:4.2f} "
        f"dss={dss_rd_pkt:4.2f} wfe={wfe_pkt:4.2f} wd={card['wfe_watchdog_kicks_win']} "
        f"CHA={res['host_pmu']['cha_wcilf_occ_avg']:4.1f} crc={merc_crc} ok={verified}",
        flush=True,
    )
    return res


def smoke_matrix():
    """Fast n=1 sanity check across Parts 1-3 (~20 seconds live)."""
    return [
        {"part": 1, "name": "smk_p1_w1_wb_slot_ldxr_wfe",          "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "slot-ldxr-wfe",  "wb_dc_ivac": "none",    "work_mode": "closed", "window": 1,    "host_batch": 0},
        {"part": 1, "name": "smk_p1_w1_wb_batch_ldxr_wfe",         "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",    "work_mode": "closed", "window": 1,    "host_batch": 32},
        {"part": 2, "name": "smk_p2_mf4c_w512_wb_slot_ldr",        "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 0},
        {"part": 2, "name": "smk_p2_mf4c_w512_wb_slot_ldxr_wfe",   "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "slot-ldxr-wfe",  "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 0},
        {"part": 3, "name": "smk_p3_mf4c_w512_wb_batch_ldxr_ivac", "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "delayed", "work_mode": "oneway", "window": 512,  "host_batch": 32},
        {"part": 3, "name": "smk_p3_mf4c_w512_split_batch_ldxr",   "topo": "mf4c", "bar4_mode": "split", "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 32},
    ]


def main_matrix():
    """Tight 20-config Occam's Razor matrix (20 configs x n=3 = 60 runs, ~2.5 min live)."""
    return [
        # =====================================================================
        # Part 1: Hardware Wakeup & W=1 RTT Proof (sf1c, closed, W=1, 64 B)
        # =====================================================================
        {"part": 1, "name": "p1_w1_wb_slot_ldr",                   "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",    "work_mode": "closed", "window": 1,    "host_batch": 0},
        {"part": 1, "name": "p1_w1_wb_slot_ldxr_wfe",              "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "slot-ldxr-wfe",  "wb_dc_ivac": "none",    "work_mode": "closed", "window": 1,    "host_batch": 0},
        {"part": 1, "name": "p1_w1_nc_slot_ldr",                   "topo": "sf1c", "bar4_mode": "nc",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",    "work_mode": "closed", "window": 1,    "host_batch": 0},
        {"part": 1, "name": "p1_w1_wb_batch_ldxr_wfe",             "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",    "work_mode": "closed", "window": 1,    "host_batch": 32},

        # =====================================================================
        # Part 2: Full Normal-WB Saturated Throughput & TAD Snoop Wall Audit
        #         (sf1c W=2048 & mf4c W=512 oneway, per-slot polling)
        # =====================================================================
        {"part": 2, "name": "p2_sf1c_w2048_wb_slot_ldr",           "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 2048, "host_batch": 0},
        {"part": 2, "name": "p2_sf1c_w2048_wb_slot_ldxr_wfe",      "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "slot-ldxr-wfe",  "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 2048, "host_batch": 0},
        {"part": 2, "name": "p2_sf1c_w2048_nc_slot_ldr",           "topo": "sf1c", "bar4_mode": "nc",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 2048, "host_batch": 0},
        {"part": 2, "name": "p2_mf4c_w512_wb_slot_ldr",            "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 0},
        {"part": 2, "name": "p2_mf4c_w512_wb_slot_ldxr_wfe",       "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "slot-ldxr-wfe",  "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 0},
        {"part": 2, "name": "p2_mf4c_w512_nc_slot_ldr",            "topo": "mf4c", "bar4_mode": "nc",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 0},

        # =====================================================================
        # Part 3: Zero-Speculative-Poll Batched `prod_idx` + `--wb-dc-ivac`
        #         + Hybrid `split` (NC data + WB prod_idx LDXR+WFE)
        # =====================================================================
        # 4-core mf4c W=512 (B=32) — exact 13.4 Mpps TAD snoop-wall trigger zone
        {"part": 3, "name": "p3_mf4c_w512_b32_wb_batch_ldr",       "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldr",      "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 32},
        {"part": 3, "name": "p3_mf4c_w512_b32_wb_batch_ldxr_wfe",  "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 32},
        {"part": 3, "name": "p3_mf4c_w512_b32_wb_batch_ldxr_ivac", "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "delayed", "work_mode": "oneway", "window": 512,  "host_batch": 32},
        {"part": 3, "name": "p3_mf4c_w512_b32_split_batch_ldxr",   "topo": "mf4c", "bar4_mode": "split", "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 32},
        {"part": 3, "name": "p3_mf4c_w512_b32_nc_batch_ldr",       "topo": "mf4c", "bar4_mode": "nc",    "wait_mode": "batch-ldr",      "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 512,  "host_batch": 32},
        # 1-core sf1c W=2048 (B=64) — single-core ceiling & wraparound comparison
        {"part": 3, "name": "p3_sf1c_w2048_b64_wb_batch_ldr",      "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "batch-ldr",      "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 2048, "host_batch": 64},
        {"part": 3, "name": "p3_sf1c_w2048_b64_wb_batch_ldxr_wfe", "topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 2048, "host_batch": 64},
        {"part": 3, "name": "p3_sf1c_w2048_b64_wb_batch_ldxr_ivac","topo": "sf1c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "delayed", "work_mode": "oneway", "window": 2048, "host_batch": 64},
        {"part": 3, "name": "p3_sf1c_w2048_b64_split_batch_ldxr",  "topo": "sf1c", "bar4_mode": "split", "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 2048, "host_batch": 64},
        {"part": 3, "name": "p3_sf1c_w2048_b64_nc_batch_ldr",      "topo": "sf1c", "bar4_mode": "nc",    "wait_mode": "batch-ldr",      "wb_dc_ivac": "none",    "work_mode": "oneway", "window": 2048, "host_batch": 64},
    ]


def extra_matrix():
    """Optional diagnostic follow-ups (mf4c W=2048, immediate dc civac, closed W=512 tail)."""
    return [
        {"part": 1, "name": "ex_p1_w1_split_batch_ldxr_wfe",          "topo": "sf1c", "bar4_mode": "split", "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",      "work_mode": "closed", "window": 1,    "host_batch": 32},
        {"part": 2, "name": "ex_p2_mf4c_w2048_wb_slot_ldr",           "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",      "work_mode": "oneway", "window": 2048, "host_batch": 0},
        {"part": 2, "name": "ex_p2_mf4c_w2048_wb_slot_ldxr_wfe",      "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "slot-ldxr-wfe",  "wb_dc_ivac": "none",      "work_mode": "oneway", "window": 2048, "host_batch": 0},
        {"part": 2, "name": "ex_p2_mf4c_w2048_nc_slot_ldr",           "topo": "mf4c", "bar4_mode": "nc",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",      "work_mode": "oneway", "window": 2048, "host_batch": 0},
        {"part": 3, "name": "ex_p3_mf4c_w512_b32_wb_ivac_imm",        "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "immediate", "work_mode": "oneway", "window": 512,  "host_batch": 32},
        {"part": 3, "name": "ex_p3_mf4c_w2048_b64_wb_batch_ldxr_wfe", "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",      "work_mode": "oneway", "window": 2048, "host_batch": 64},
        {"part": 3, "name": "ex_p3_mf4c_w2048_b64_wb_batch_ivac",     "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "delayed",   "work_mode": "oneway", "window": 2048, "host_batch": 64},
        {"part": 3, "name": "ex_p3_mf4c_w512_cl_wb_slot_ldr",         "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "slot-ldr",       "wb_dc_ivac": "none",      "work_mode": "closed", "window": 512,  "host_batch": 0},
        {"part": 3, "name": "ex_p3_mf4c_w512_cl_wb_batch_ldxr_wfe",   "topo": "mf4c", "bar4_mode": "wb",    "wait_mode": "batch-ldxr-wfe", "wb_dc_ivac": "none",      "work_mode": "closed", "window": 512,  "host_batch": 32},
    ]


def run_suite(merc, cfgs, out_path, reps, warmup_ms, duration_ms, restart_per_rep=False):
    all_recs = []
    with open(out_path, "w") as f:
        for cfg in cfgs:
            tx_mode = cfg.get("tx_mode", "vec4")
            ready = None
            if not restart_per_rep:
                ready = start_card(
                    cfg["topo"], cfg["bar4_mode"], cfg["wait_mode"],
                    cfg.get("wb_dc_ivac", "none"), tx_mode, cfg["work_mode"],
                    dyn_max=cfg.get("dyn_max", 64),
                )
                if tx_mode != "none":
                    time.sleep(0.35)
            try:
                for rep in range(reps):
                    retries = 0
                    crc_seen = 0
                    while True:
                        if restart_per_rep:
                            ready = start_card(
                                cfg["topo"], cfg["bar4_mode"], cfg["wait_mode"],
                                cfg.get("wb_dc_ivac", "none"), tx_mode, cfg["work_mode"],
                                dyn_max=cfg.get("dyn_max", 64),
                            )
                            if tx_mode != "none":
                                time.sleep(0.35)
                        try:
                            rec = run_host_once(merc, cfg, rep, warmup_ms, duration_ms, ready)
                        finally:
                            if restart_per_rep:
                                stop_card()
                        # Retry ONLY on raw mercury DAC Lane-3 (FEC=Off) CRC bit flip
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
            finally:
                if not restart_per_rep:
                    stop_card()

    by_name = {}
    for r in all_recs:
        by_name.setdefault(r["exp"], []).append(r)
    print("\n=== MRV-288 SUMMARY (median) ===", flush=True)
    for cfg in cfgs:
        rs = by_name[cfg["name"]]
        mp = statistics.median(r["mpps"] for r in rs)
        p50 = statistics.median(r["p50_ns"] for r in rs)
        p99 = statistics.median(r["p99_ns"] for r in rs)
        ghz = statistics.median(r["card"]["pmu"]["avg_ghz"] for r in rs)
        l2i = statistics.median(r["l2d_inval_per_pkt"] for r in rs)
        exl = statistics.median(r["exlmn_per_pkt"] for r in rs)
        dss = statistics.median(r["dss_rd_per_pkt"] for r in rs)
        wfe = statistics.median(r["wfe_sleeps_per_pkt"] for r in rs)
        wd = sum(r["card"]["wfe_watchdog_kicks_win"] for r in rs)
        cha = statistics.median(r["host_pmu"]["cha_wcilf_occ_avg"] for r in rs)
        vc = sum(1 for r in rs if r["verified"])
        print(
            f"P{cfg['part']} {cfg['name']:38s} | {mp:6.2f}M | p50={p50:6.1f} p99={p99:6.1f} | "
            f"ghz={ghz:4.2f} l2i={l2i:4.2f} EXL={exl:4.2f} dss={dss:4.2f} wfe={wfe:4.2f} "
            f"wd={wd:2d} CHA={cha:4.1f} | ver={vc}/{reps}",
            flush=True,
        )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "smoke", "main", "extra"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--warmup-ms", type=int, default=250)
    ap.add_argument("--duration-ms", type=int, default=1000)
    ap.add_argument("--restart-per-rep", action="store_true")
    args = ap.parse_args()

    merc = MercAgent()
    try:
        if args.stage == "stage0":
            run_stage0(merc)
        elif args.stage == "smoke":
            run_suite(merc, smoke_matrix(), OUT_DIR / "smoke.jsonl", 1, 150, 400, args.restart_per_rep)
        elif args.stage == "main":
            run_suite(merc, main_matrix(), OUT_DIR / "runs.jsonl", args.reps, args.warmup_ms, args.duration_ms, args.restart_per_rep)
        elif args.stage == "extra":
            run_suite(merc, extra_matrix(), OUT_DIR / "extra.jsonl", args.reps, args.warmup_ms, args.duration_ms, args.restart_per_rep)
    finally:
        merc.close()


if __name__ == "__main__":
    main()
