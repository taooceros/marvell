#!/usr/bin/env python3
"""MRV-259 v2 (bug-fixed, verified) end-to-end MT_NORMAL_NC (0x44, enable_custom_mair=0)
+ zero-lookahead u1_ldpq vs Normal-WB vs SDP fair-full on dual-host 100GbE:
  mercury (100GbE client) <-> CN106 (ARM SmartNIC, K=4) <-> saturn (x86 server, H=1/4).

Fixes vs v1:
  1. Shared collision-free host_t0 across card cores (fixes sdp_fair 475-3315 us RSS bug)
     + per-RPC t_arr inside DirectPush drain loop.
  2. Single shared 32.5 MiB KvStore with per-key seqlock on saturn (fixes H=4 130 MiB LLC blowup).
  3. True saturation window W=512 (fixes W=256 convoy cap on MC H=4 and KV get64).
  4. Worker turbo warm-spin + per-CPU host GHz & all-core cycles_per_req measurement on cpu40..43.
  5. Fair Mode::Sdp busy_tsc timing (includes qp.rx(), apples-to-apples with Mode::Direct).
  6. 100% non-multiplexed CN106 Core PMU + TAD PMU (correct 0x16 exlmn, cpumask CPU 3) on every run.
"""
import argparse, ctypes, json, os, pathlib, socket, struct, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv259")
LOG_DIR = REPO / "logs" / "mrv259-2026-11-28-v2"
LOG_DIR.mkdir(parents=True, exist_ok=True)

KV_HOST_BIN = str(REPO / "testbed/target/release/mrv259_kv_host")
MC_HOST_BIN = str(REPO / "testbed/target/release/mrv259_mc_host")
KV_CARD_BIN = "/tmp/mrv259_kv_card"
MC_CARD_BIN = "/tmp/mrv259_mc_card"
KV_MERC_BIN = "/tmp/mrv195/mrv195_client"
MC_MERC_BIN = "/tmp/mrv206/mrv206_client"

ETH_DEV = "0002:02:00.0"
CARD_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "mercury"]

CARD_CORE_PMU_SCRIPT = r'''
import ctypes, fcntl, json, os, struct, sys, time

libc = ctypes.CDLL(None, use_errno=True)
SYS_perf_event_open = 241  # aarch64

class PerfEventAttr(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_uint32),
        ("size", ctypes.c_uint32),
        ("config", ctypes.c_uint64),
        ("sample_period", ctypes.c_uint64),
        ("sample_type", ctypes.c_uint64),
        ("read_format", ctypes.c_uint64),
        ("flags", ctypes.c_uint64),
        ("wakeup_events", ctypes.c_uint32),
        ("bp_type", ctypes.c_uint32),
        ("config1", ctypes.c_uint64),
        ("config2", ctypes.c_uint64),
        ("branch_sample_type", ctypes.c_uint64),
        ("sample_regs_user", ctypes.c_uint64),
        ("sample_stack_user", ctypes.c_uint32),
        ("clockid", ctypes.c_int32),
        ("sample_regs_intr", ctypes.c_uint64),
        ("aux_watermark", ctypes.c_uint32),
        ("sample_max_stack", ctypes.c_uint16),
        ("reserved_2", ctypes.c_uint16),
        ("aux_sample_size", ctypes.c_uint32),
        ("reserved_3", ctypes.c_uint32),
        ("sig_data", ctypes.c_uint64),
        ("config3", ctypes.c_uint64),
    ]

def open_ev(pmu_type, config, cpu):
    attr = PerfEventAttr()
    attr.type = pmu_type
    attr.size = ctypes.sizeof(PerfEventAttr)
    attr.config = config
    attr.read_format = 3
    attr.flags = 1
    fd = libc.syscall(SYS_perf_event_open, ctypes.byref(attr), -1, cpu, -1, 0)
    if fd < 0:
        err = ctypes.get_errno()
        raise OSError(err, f"perf_event_open failed type={pmu_type} cfg={hex(config)} cpu={cpu}: {os.strerror(err)}")
    fcntl.ioctl(fd, 0x2400, 0)
    return fd

def read_ev(fd):
    return struct.unpack("QQQ", os.read(fd, 24))

dur = float(sys.argv[1])
cores = [int(x) for x in sys.argv[2].split(",")]
arm_type = int(open("/sys/bus/event_source/devices/armv8_pmuv3/type").read().strip())
core_evs = [
    ("cycles", 0x0011),
    ("inst", 0x0008),
    ("l1d_refill", 0x0003),
    ("l2d_inval_58", 0x0058),
    ("l1d_tlb_refill", 0x0005),
    ("dtlb_walk", 0x0034),
    ("stall_backend", 0x0024),
]
fds = {name: [open_ev(arm_type, cfg, c) for c in cores] for name, cfg in core_evs}
s0 = {k: [read_ev(fd) for fd in fl] for k, fl in fds.items()}
t0 = time.monotonic()
time.sleep(dur)
dt = time.monotonic() - t0
s1 = {k: [read_ev(fd) for fd in fl] for k, fl in fds.items()}
out = {"dt_s": round(dt, 4), "min_pct": 100.0}
for k in fds:
    tot_v = 0
    for (v0, e0, r0), (v1, e1, r1) in zip(s0[k], s1[k]):
        dv, de, dr = v1 - v0, e1 - e0, r1 - r0
        pct = 100.0 * dr / de if de > 0 else 0.0
        if pct < out["min_pct"]:
            out["min_pct"] = round(pct, 2)
        tot_v += int(dv * (de / dr)) if dr > 0 else dv
    out[k] = tot_v
for fl in fds.values():
    for fd in fl:
        os.close(fd)
print(json.dumps(out))
'''

libc = ctypes.CDLL(None, use_errno=True)
SYS_perf_event_open_x86 = 298

class PerfEventAttrX86(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_uint32),
        ("size", ctypes.c_uint32),
        ("config", ctypes.c_uint64),
        ("sample_period", ctypes.c_uint64),
        ("sample_type", ctypes.c_uint64),
        ("read_format", ctypes.c_uint64),
        ("flags", ctypes.c_uint64),
        ("wakeup_events", ctypes.c_uint32),
        ("bp_type", ctypes.c_uint32),
        ("config1", ctypes.c_uint64),
        ("config2", ctypes.c_uint64),
        ("branch_sample_type", ctypes.c_uint64),
        ("sample_regs_user", ctypes.c_uint64),
        ("sample_stack_user", ctypes.c_uint32),
        ("clockid", ctypes.c_int32),
        ("sample_regs_intr", ctypes.c_uint64),
        ("aux_watermark", ctypes.c_uint32),
        ("sample_max_stack", ctypes.c_uint16),
        ("reserved_2", ctypes.c_uint16),
        ("aux_sample_size", ctypes.c_uint32),
        ("reserved_3", ctypes.c_uint32),
        ("sig_data", ctypes.c_uint64),
        ("config3", ctypes.c_uint64),
    ]

def open_host_ev(ev_type, cfg, cpu):
    a = PerfEventAttrX86()
    a.type = ev_type
    a.size = ctypes.sizeof(PerfEventAttrX86)
    a.config = cfg
    a.read_format = 3
    fd = libc.syscall(SYS_perf_event_open_x86, ctypes.byref(a), -1, cpu, -1, 0)
    if fd < 0:
        err = ctypes.get_errno()
        raise OSError(err, f"host perf_event_open cpu={cpu} cfg={cfg}: {os.strerror(err)}")
    return fd

def read_fd(fd):
    return struct.unpack("QQQ", os.read(fd, 24))

def sh(cmd, check=True, timeout=60):
    return subprocess.run(cmd, text=True, capture_output=True, check=check, timeout=timeout)

def ssh_card(script, check=True, timeout=60):
    return sh(CARD_SSH + [script], check=check, timeout=timeout)

def tcp_cmd(host, port, msg, timeout=10.0):
    with socket.create_connection((host, port), timeout=timeout) as s:
        s.settimeout(timeout)
        s.sendall((msg + "\n").encode())
        chunks = []
        while True:
            b = s.recv(65536)
            if not b:
                break
            chunks.append(b)
            if b"\n" in b:
                break
        return b"".join(chunks).decode().strip()

class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None

    def stop_host(self):
        if self.host_proc is not None:
            for port in (7531, 7541):
                try:
                    tcp_cmd("127.0.0.1", port, "QUIT", timeout=2.0)
                except Exception:
                    pass
            try:
                self.host_proc.wait(timeout=5)
            except Exception:
                self.host_proc.kill()
                self.host_proc.wait(timeout=3)
            self.host_proc = None
        self.host_key = None
        sh(["pkill", "-x", "mrv259_kv_host"], check=False)
        sh(["pkill", "-x", "mrv259_mc_host"], check=False)
        time.sleep(0.2)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m259 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m259 2>/dev/null || true; "
            "pkill -x mrv259_kv_card 2>/dev/null || true; "
            "pkill -x mrv259_mc_card 2>/dev/null || true; "
            "sleep 0.2; rm -f /dev/hugepages/m259*",
            check=False,
        )
        self.card_key = None

    def ensure(self, app, policy, host_cores, card_cores=4):
        c_key = (app, policy, card_cores)
        h_key = (app, "sdp" if policy == "sdp_fair" else "direct", host_cores, card_cores)

        if self.card_key != c_key:
            self.stop_card()
            ssh_card(
                "tmux kill-session -t refl 2>/dev/null || true; "
                "pkill -x inline_reflector 2>/dev/null || true; "
                "ip link set eth0 down 2>/dev/null || true; "
                "drv=$(basename $(readlink -f /sys/bus/pci/devices/0002:02:00.0/driver) 2>/dev/null || echo none); "
                'if [ "$drv" != "vfio-pci" ]; then dpdk-devbind.py -b vfio-pci 0002:02:00.0; fi; '
                "drv2=$(basename $(readlink -f /sys/bus/pci/devices/0002:01:00.2/driver) 2>/dev/null || echo none); "
                'if [ "$drv2" != "vfio-pci" ]; then sh /root/bench/dpdk_up.sh 0002:01:00.2; fi; '
                "lsmod | grep -q '^pem_wc ' || insmod /root/bench/pem_wc.ko; "
                "lsmod | grep -q '^bar4_mair ' || insmod /root/bench/bar4_mair.ko enable_custom_mair=0"
            )
            lcores = "3-6"
            card_bin = KV_CARD_BIN if app == "kv" else MC_CARD_BIN
            if policy == "sdp_fair":
                ready_tok = "sdp ready"
                cmd = (
                    f"{card_bin} -l {lcores} -a {ETH_DEV} -a 0002:01:00.2 --file-prefix=m259 -- "
                    f"--mode sdp --rx-mode cqe-direct-safe"
                )
            else:
                ready_tok = "direct ready"
                nc_flag = " --bar4-nc" if policy == "direct_nc_u1q" else ""
                dma_extra = " --dma-threshold 1024" if app == "kv" else ""
                cmd = (
                    f"{card_bin} -l {lcores} -a {ETH_DEV} "
                    f"-a 0000:06:00.1 -a 0000:06:00.2 -a 0000:06:00.3 -a 0000:06:00.4 "
                    f"--file-prefix=m259 -- --mode direct --rx-mode cqe-direct-safe{dma_extra}{nc_flag}"
                )
            ssh_card(
                f'rm -f /tmp/m259_card.log; '
                f'tmux new-session -d -s m259 "{cmd} > /tmp/m259_card.log 2>&1"; '
                f'for i in $(seq 1 80); do grep -q "{ready_tok}" /tmp/m259_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "{ready_tok}" /tmp/m259_card.log'
            )
            time.sleep(1.0)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            hmode = h_key[1]
            host_bin = KV_HOST_BIN if app == "kv" else MC_HOST_BIN
            ready_tok = "MRV195_HOST READY" if app == "kv" else "MRV206_HOST READY"
            if hmode == "sdp":
                devarg = (
                    f"0000:99:02.0,rx_poll_mem=1,rx_poll_tail_off=48,"
                    f"ism_enable=1,allow_small_oq=1,max_rings={card_cores}"
                )
                extra = [
                    "--mode", "sdp",
                    "--sdp-queues", str(card_cores),
                    "--sdp-rx-desc", "256",
                    "--sdp-tx-desc", "2048",
                    "--sdp-compact-pool", "true",
                    "--sdp-zero-copy", "true",
                    "--host-cores", str(host_cores),
                ]
            else:
                devarg = "0000:99:02.0"
                extra = [
                    "--mode", "direct",
                    "--tx-pool-slots", "1024",
                    "--host-cores", str(host_cores),
                ]
                if app == "kv":
                    extra += ["--dma-threshold", "1024"]
            prof_args = ["--kv-profile", "mix"] if app == "kv" else ["--mc-profile", "etc_mix"]
            cmd = [
                host_bin, "-l", "40", "-a", devarg,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m259h", "--",
            ] + prof_args + ["--pmu", "true"] + extra
            log_path = pathlib.Path("/tmp/m259_host.log")
            with open(log_path, "w") as logf:
                self.host_proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 20.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if ready_tok in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            if host_cores > 1:
                # Let workers finish 1.2s turbo warm-spin before first RESET
                time.sleep(1.3)
            self.host_key = h_key

    def run_one(self, app, policy, workload, host_cores, card_cores, threads, window, warmup_ms, duration_ms, seed, rep):
        self.ensure(app, policy, host_cores, card_cores)
        ctrl_port = 7531 if app == "kv" else 7541
        sync_port = 7529 if app == "kv" else 7539
        if app == "kv":
            prof = workload if workload in ("put4096", "get256", "put64", "get64") else "mix"
        else:
            prof = "get8" if workload == "get8" else "etc_mix"

        tcp_cmd("127.0.0.1", ctrl_port, f"RESET {prof}")
        tcp_cmd("10.10.0.2", sync_port, "RESET_PEERS")
        merc_bin = KV_MERC_BIN if app == "kv" else MC_MERC_BIN
        kdist = "uniform" if app == "kv" else ("uniform" if workload == "get8" else "zipf")
        mcmd = (
            f"{merc_bin} --dev mlx5_2 --sgid 3 --cpu 4 --threads {threads} --card-queues {card_cores} "
            f"--mode closed --workload {workload} --key-dist {kdist} "
            f"--window {window} --rate-krps 0.000 "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset"
        )
        p = subprocess.Popen(
            MERC_SSH + [mcmd],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        lines = []
        t0 = time.time()
        warmup_seen = False
        while time.time() - t0 < 30.0:
            line = p.stdout.readline()
            if not line:
                if p.poll() is not None:
                    break
                time.sleep(0.01)
                continue
            lines.append(line)
            if "WARMUP_DONE" in line:
                warmup_seen = True
                break
        if not warmup_seen:
            out, err = p.communicate(timeout=5)
            raise RuntimeError(f"client no WARMUP_DONE:\n{''.join(lines)}{out}\n{err}")

        tcp_cmd("127.0.0.1", ctrl_port, "RESET")
        tcp_cmd("10.10.0.2", sync_port, "RESET")
        tad_s0 = json.loads(tcp_cmd("10.10.0.2", sync_port, "PMU_SNAP"))

        # Open per-CPU cycles/ref_cycles on all H host cores (cpu40..40+H-1)
        h_fds = {c: (open_host_ev(0, 0, c), open_host_ev(0, 9, c)) for c in range(40, 40 + host_cores)}
        h_s0 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}

        p.stdin.write("GO\n")
        p.stdin.flush()

        # Sample card Core PMU cleanly for 1.4 s inside the 2.0 s measured window
        time.sleep(0.25)
        pmu_dur = max(0.5, (duration_ms / 1000.0) - 0.55)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"python3 /tmp/card_core_pmu.py {pmu_dur:.2f} 3,4,5,6"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )

        out, err = p.communicate(timeout=45)
        h_s1 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        for f0, f1 in h_fds.values():
            os.close(f0); os.close(f1)

        cp_out, cp_err = core_pmu_proc.communicate(timeout=15)
        if p.returncode != 0:
            raise RuntimeError(f"client rc={p.returncode}:\n{''.join(lines)}{out}\n{err}")

        tad_s1 = json.loads(tcp_cmd("10.10.0.2", sync_port, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", sync_port, "STATS"))
        host_json = json.loads(tcp_cmd("127.0.0.1", ctrl_port, "STATS"))

        client_json = None
        for ln in ("".join(lines) + out).splitlines():
            ln = ln.strip()
            if "CLIENT_JSON " in ln:
                ln = ln.split("CLIENT_JSON ", 1)[1].strip()
            if ln.startswith("{") and ln.endswith("}"):
                client_json = json.loads(ln)
        if client_json is None:
            raise RuntimeError(f"no client json:\n{''.join(lines)}{out}")

        tad_delta = {}
        tad_min_pct = 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        rpcs_core_win = client_json["achieved_mrps"] * 1e6 * card_core_pmu.get("dt_s", pmu_dur)
        card_core_per_rpc = {
            k: round(card_core_pmu[k] / max(rpcs_core_win, 1), 3)
            for k in ("cycles", "inst", "l1d_refill", "l2d_inval_58", "l1d_tlb_refill", "dtlb_walk", "stall_backend")
            if k in card_core_pmu
        }

        host_per_cpu = {}
        tot_host_cyc = 0
        min_host_ghz = 99.0
        for c in h_fds:
            dcyc = h_s1[c][0][0] - h_s0[c][0][0]
            dref = h_s1[c][1][0] - h_s0[c][1][0]
            ghz = round(2.2 * dcyc / max(dref, 1), 3)
            host_per_cpu[f"cpu{c}"] = {"ghz": ghz, "cycles": dcyc, "ref_cycles": dref}
            tot_host_cyc += dcyc
            min_host_ghz = min(min_host_ghz, ghz)

        rec = {
            "ts": time.time(),
            "app": app,
            "policy": policy,
            "workload": workload,
            "host_cores": host_cores,
            "card_cores": card_cores,
            "threads": threads,
            "window": window,
            "rep": rep,
            "client": client_json,
            "host": host_json,
            "host_per_cpu": host_per_cpu,
            "host_min_ghz": min_host_ghz,
            "host_all_cores_cycles_per_req": round(tot_host_cyc / max(host_json["tx_rpcs"], 1), 1),
            "card": card_json,
            "card_tad_delta": tad_delta,
            "card_tad_min_pct": round(tad_min_pct, 2),
            "card_core_pmu": card_core_pmu,
            "card_core_per_rpc": card_core_per_rpc,
        }
        return rec

def check_clean(rec):
    c = rec["client"]
    h = rec["host"]
    k = rec["card"]
    errs = []
    for fld in ("bad", "corrupt", "timeouts", "lost", "torn", "send_err", "proto_err", "val_err"):
        if c.get(fld, 0) != 0:
            errs.append(f"client.{fld}={c.get(fld)}")
    for fld in ("bad", "torn", "tx_drops", "mc_errors"):
        if h.get(fld, 0) != 0:
            errs.append(f"host.{fld}={h.get(fld)}")
    for fld in ("bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops", "sdp_tx_drops"):
        if k.get(fld, 0) != 0:
            errs.append(f"card.{fld}={k.get(fld)}")
    if rec.get("host_min_ghz", 0) < 3.80:
        errs.append(f"host_min_ghz={rec.get('host_min_ghz')}")
    if rec.get("card_tad_min_pct", 0) < 99.9 or rec.get("card_core_pmu", {}).get("min_pct", 0) < 99.9:
        errs.append(f"pmu_pct={rec.get('card_tad_min_pct')}/{rec.get('card_core_pmu',{}).get('min_pct')}")
    return errs

def fmt_summary(rec):
    c = rec["client"]
    h = rec["host"]
    k = rec["card"]
    mrps = c.get("achieved_mrps", 0.0)
    p50 = c.get("tot_p50_us", 0.0)
    p99 = c.get("tot_p99_us", 0.0)
    hrtt = k.get("host_rtt_p50_us", 0.0)
    busy = h.get("busy_ns_per_req", 0.0)
    exlmn = rec["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(k.get("rpcs_out", 1), 1)
    stall = rec["card_core_per_rpc"].get("stall_backend", 0.0) / 2.0
    ghz = rec.get("host_min_ghz", 0.0)
    return (
        f"{rec['app']:2s} {rec['policy']:13s} H={rec['host_cores']} K={rec['card_cores']} "
        f"{rec['workload']:7s} W={rec['window']:3d} r={rec['rep']} | "
        f"{mrps:6.2f} Mrps p50={p50:5.2f} p99={p99:5.2f} hrtt={hrtt:5.2f}us | "
        f"h_busy={busy:5.1f}ns minGHz={ghz:.2f} | stall={stall:5.1f}ns exlmn={exlmn:5.2f}"
    )

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smoke", action="store_true")
    ap.add_argument("--full", action="store_true")
    ap.add_argument("--out", default=str(LOG_DIR / "runs.jsonl"))
    args = ap.parse_args()

    subprocess.run(CARD_SSH + ["cat > /tmp/card_core_pmu.py"], input=CARD_CORE_PMU_SCRIPT, text=True, check=True)
    h = Harness()
    out_path = pathlib.Path(args.out)

    try:
        if args.smoke:
            cases = [
                ("kv", "direct_wb", "get64", 1, 4, 8, 512),
                ("kv", "direct_wb", "get256", 4, 4, 8, 512),
                ("kv", "direct_nc_u1q", "get64", 1, 4, 8, 512),
                ("kv", "sdp_fair", "get64", 4, 4, 8, 512),
                ("mc", "direct_wb", "get8", 4, 4, 8, 512),
                ("mc", "sdp_fair", "get8", 4, 4, 8, 512),
            ]
            for idx, (app, pol, wl, hc, kc, th, w) in enumerate(cases):
                rec = h.run_one(app, pol, wl, hc, kc, th, w, 1200, 2000, 5000 + idx, 0)
                errs = check_clean(rec)
                print(fmt_summary(rec), "OK" if not errs else f"ERR:{errs}", flush=True)
        elif args.full:
            pol_orders = [
                ["direct_wb", "direct_nc_u1q", "sdp_fair"],
                ["direct_nc_u1q", "sdp_fair", "direct_wb"],
                ["sdp_fair", "direct_wb", "direct_nc_u1q"],
            ]
            kv_workloads = [
                # (workload, host_cores, threads, window)
                ("get64", 1, 1, 1),
                ("get256", 1, 1, 1),
                ("put4096", 1, 1, 1),
                ("get64", 1, 8, 512),
                ("get256", 1, 8, 512),
                ("put64", 1, 8, 512),
                ("put4096", 1, 8, 64),
                ("mix", 1, 8, 512),
                ("get64", 4, 8, 512),
                ("get256", 4, 8, 512),
                ("mix", 4, 8, 512),
            ]
            mc_workloads = [
                ("get8", 1, 1, 1),
                ("get8", 1, 8, 512),
                ("etc_mix", 1, 8, 512),
                ("get8", 4, 8, 512),
                ("etc_mix", 4, 8, 512),
            ]
            with open(out_path, "a") as fout:
                for rep in range(3):
                    for app, wls in [("kv", kv_workloads), ("mc", mc_workloads)]:
                        for pol in pol_orders[rep]:
                            for idx, (wl, hc, th, w) in enumerate(wls):
                                for att in range(3):
                                    try:
                                        rec = h.run_one(app, pol, wl, hc, 4, th, w, 1200, 2000, 9000 + rep * 1000 + idx * 10 + att, rep)
                                        errs = check_clean(rec)
                                        if not errs:
                                            print(fmt_summary(rec), "OK", flush=True)
                                            fout.write(json.dumps(rec) + "\n")
                                            fout.flush()
                                            break
                                        print(fmt_summary(rec), f"RETRY({att}) {errs}", flush=True)
                                    except Exception as e:
                                        print(f"RETRY({att}) {app} {pol} H={hc} {wl}: {str(e).splitlines()[0]}", flush=True)
                                        h.stop_host()
                                        time.sleep(0.5)
    finally:
        h.stop_card()

if __name__ == "__main__":
    main()
