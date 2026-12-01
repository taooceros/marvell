#!/usr/bin/python3
"""MRV-292 Dual-Host 100GbE Experiment Driver:
Track A: 256 B multi-line packet zero-NC-strb single-tail `tail252` (host amortized SFENCE +
         card zero-writeback vec4 len=252) vs `toggle256-3strb` (3x NC strb + dsb st) &
         `toggle256-4strb` (4x NC strb + dsb st) on 1 CN106 TX core.
Track B: `S3d <-> S3l` zero-tax, zero-race adaptive RX engine (`s3-adaptive`) vs `s3d-compact`
         and `s3l-compact` on 64 B pure RX (`rx1`), `wc-sink`, `split_1_1` E2E (`W=1` & `W=1024`),
         plus live no-restart `W=1 -> W=1024 -> W=1` transition proof.
"""
import argparse, json, os, pathlib, socket, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell")
LOG_DIR = REPO / "logs" / "mrv292-2026-12-01"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_BIN = str(REPO / "testbed/target/release/mrv292_host")
CARD_BIN = "/root/bench/mrv292_card"
MERC_BIN = "/home/hongtao/.local/bin/mrv-raw-client"
MERC_BAK = "/home/hongtao/.local/bin/mrv-raw-client.mrv292.bak"

HOST_CTRL_PORT = 7561
CARD_SYNC_PORT = 7559
ETH_DEV = "0002:02:00.0"

CARD_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "mercury"]

CARD_CORE_PMU_SCRIPT = r'''
import ctypes, fcntl, json, os, struct, sys, time
libc = ctypes.CDLL(None, use_errno=True)
SYS_perf_event_open = 241
class PerfEventAttr(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_uint32), ("size", ctypes.c_uint32), ("config", ctypes.c_uint64),
        ("sample_period", ctypes.c_uint64), ("sample_type", ctypes.c_uint64),
        ("read_format", ctypes.c_uint64), ("flags", ctypes.c_uint64),
        ("wakeup_events", ctypes.c_uint32), ("bp_type", ctypes.c_uint32),
        ("config1", ctypes.c_uint64), ("config2", ctypes.c_uint64),
        ("branch_sample_type", ctypes.c_uint64), ("sample_regs_user", ctypes.c_uint64),
        ("sample_stack_user", ctypes.c_uint32), ("clockid", ctypes.c_int32),
        ("sample_regs_intr", ctypes.c_uint64), ("aux_watermark", ctypes.c_uint32),
        ("sample_max_stack", ctypes.c_uint16), ("reserved_2", ctypes.c_uint16),
        ("aux_sample_size", ctypes.c_uint32), ("reserved_3", ctypes.c_uint32),
        ("sig_data", ctypes.c_uint64), ("config3", ctypes.c_uint64),
    ]
def open_ev(pmu_type, config, cpu):
    attr = PerfEventAttr(type=pmu_type, size=ctypes.sizeof(PerfEventAttr), config=config, read_format=3, flags=1)
    fd = libc.syscall(SYS_perf_event_open, ctypes.byref(attr), -1, cpu, -1, 0)
    if fd < 0:
        err = ctypes.get_errno()
        raise OSError(err, f"perf_event_open cfg={hex(config)} cpu={cpu}: {os.strerror(err)}")
    fcntl.ioctl(fd, 0x2400, 0)
    return fd
def read_ev(fd):
    return struct.unpack("QQQ", os.read(fd, 24))
dur, group_spec = float(sys.argv[1]), sys.argv[2]
groups = {}
for part in group_spec.split(";"):
    if part.strip():
        gname, clist = part.split(":")
        groups[gname] = [int(x) for x in clist.split(",") if x.strip()]
arm_type = int(open("/sys/bus/event_source/devices/armv8_pmuv3/type").read().strip())
core_evs = [("cycles", 0x11), ("inst", 0x08), ("l1d_refill", 0x03), ("l2d_inval_58", 0x58), ("stall_backend", 0x24)]
fds = {g: {ev: [open_ev(arm_type, cfg, c) for c in cores] for ev, cfg in core_evs} for g, cores in groups.items()}
s0 = {g: {ev: [read_ev(fd) for fd in fl] for ev, fl in evd.items()} for g, evd in fds.items()}
t0 = time.monotonic()
time.sleep(dur)
dt = time.monotonic() - t0
s1 = {g: {ev: [read_ev(fd) for fd in fl] for ev, fl in evd.items()} for g, evd in fds.items()}
out = {"dt_s": round(dt, 4), "min_pct": 100.0, "groups": {}, "total": {ev: 0 for ev, _ in core_evs}}
for gname, evd in fds.items():
    gout = {"cores": groups[gname]}
    for ev in evd:
        tot_v = 0
        for (v0, e0, r0), (v1, e1, r1) in zip(s0[gname][ev], s1[gname][ev]):
            dv, de, dr = v1 - v0, e1 - e0, r1 - r0
            pct = 100.0 * dr / de if de > 0 else 0.0
            if pct < out["min_pct"]:
                out["min_pct"] = round(pct, 2)
            tot_v += int(dv * (de / dr)) if dr > 0 else dv
        gout[ev] = tot_v
        out["total"][ev] += tot_v
    out["groups"][gname] = gout
for evd in fds.values():
    for fl in evd.values():
        for fd in fl:
            os.close(fd)
print(json.dumps(out))
'''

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

def read_edac():
    host_edac = {}
    for p in sorted(pathlib.Path("/sys/devices/system/edac/mc").glob("mc*/*_count")):
        host_edac[f"{p.parent.name}/{p.name}"] = int(p.read_text().strip())
    r = ssh_card(
        'for f in $(find /sys/devices/system/edac -maxdepth 3 -name "*_count" | sort); do '
        'echo "${f#/sys/devices/system/edac/}=$(cat "$f")"; done'
    )
    card_edac = {}
    for ln in r.stdout.splitlines():
        if "=" in ln:
            k, v = ln.split("=", 1)
            card_edac[k.strip()] = int(v.strip())
    return {"host": host_edac, "card": card_edac}

def read_merc_phy_counters():
    r = sh(MERC_SSH + ["ethtool -S ens3f0np0 2>/dev/null | grep -E 'rx_crc_errors_phy|rx_discards_phy|rx_out_of_buffer'"], check=False)
    out = {}
    for ln in r.stdout.splitlines():
        if ":" in ln:
            k, v = ln.split(":", 1)
            try:
                out[k.strip()] = int(v.strip())
            except ValueError:
                pass
    return out

def topo_spec(topo):
    # (lcores, card_mode, n_rx_q, n_tx, extra_card_flags, pmu_group_spec)
    specs = {
        "rx_1":      ("4",   "rx-only", 1, 0, [],               "rx:4"),
        "split_1_1": ("4-5", "direct",  1, 1, ["--split-rx 1"], "rx:4;tx:5"),
    }
    return specs[topo]

class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m292.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

    def stop_host(self):
        if self.host_proc is not None:
            try:
                tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "QUIT", timeout=2.5)
            except Exception:
                pass
            try:
                self.host_proc.wait(timeout=5)
            except Exception:
                self.host_proc.kill()
                self.host_proc.wait(timeout=3)
            self.host_proc = None
        self.host_key = None
        sh(["pkill", "-x", "mrv292_host"], check=False)
        time.sleep(0.1)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m292 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m292 2>/dev/null || true; "
            "pkill -x mrv292_card 2>/dev/null || true; "
            "sleep 0.15; rm -f /dev/hugepages/m292*",
            check=False,
        )
        self.card_key = None

    def ensure(
        self, topo, rx_engine="s3-adaptive", rx_batch=128, eth_mtu=96,
        bidir_credit="on", credit_stride=256,
        workload_mode="maglev", tx256_mode="tail252", tx256_batch=32,
        host_cores=1, need_host=True, force_restart_card=False
    ):
        lcores, card_mode, n_rx_q, n_tx, extra_card_flags, _ = topo_spec(topo)
        c_key = (topo, rx_engine, rx_batch, eth_mtu, bidir_credit, credit_stride)
        h_key = (c_key, workload_mode, tx256_mode, tx256_batch, host_cores)

        if force_restart_card or self.card_key != c_key:
            self.stop_card()
            prep = [
                "tmux kill-session -t refl 2>/dev/null || true",
                "pkill -x reflector-rs 2>/dev/null || true",
                "pkill -x inline_reflector 2>/dev/null || true",
                "lsmod | grep -q '^pem_wc ' || insmod /root/bench/pem_wc.ko",
                "lsmod | grep -q '^bar4_mair ' || insmod /root/bench/bar4_mair.ko enable_custom_mair=0",
                "ip link set eth0 down 2>/dev/null || true",
                f"drv=$(basename $(readlink -f /sys/bus/pci/devices/{ETH_DEV}/driver) 2>/dev/null || echo none)",
                f'if [ "$drv" != "vfio-pci" ]; then dpdk-devbind.py -b vfio-pci {ETH_DEV}; fi',
            ]
            ssh_card("; ".join(prep))

            flags = [
                f"--mode {card_mode}",
                f"--rx-engine {rx_engine}",
                "--rx-notify batch-prod",
                "--wc-fence dmb",
                f"--bidir-credit {bidir_credit}",
                f"--credit-stride {credit_stride}",
                "--rx-full-policy drop",
                "--rx-ring-slots 2048",
                "--bar4-slots-cap 0",
                f"--eth-mtu {eth_mtu}",
                f"--rx-batch {rx_batch}",
                "--bar4-mode nc",
                "--dyn-max 64",
                "--bar4-backoff-ns 0",
            ] + extra_card_flags
            cmd = f"{CARD_BIN} -l {lcores} -a {ETH_DEV} --file-prefix=m292 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m292_card.log; '
                f'tmux new-session -d -s m292 "{cmd} > /tmp/m292_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV290_CARD ready" /tmp/m292_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV290_CARD ready" /tmp/m292_card.log || (cat /tmp/m292_card.log; exit 1)'
            )
            time.sleep(0.6)
            self.card_key = c_key

        if not need_host:
            self.stop_host()
            return

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            hlcores = "40" if host_cores == 1 else f"40-{40 + host_cores - 1}"
            cmd = [
                HOST_BIN, "-l", hlcores, "-a", "0000:99:02.0",
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m292h", "--",
                "--workload-mode", workload_mode,
                "--rx-opt", "r2",
                "--bidir-credit", bidir_credit,
                "--credit-stride", str(credit_stride),
                "--rx-ring-slots", "2048",
                "--bar4-slots-cap", "0",
                "--tx256-mode", tx256_mode,
                "--tx256-batch", str(tx256_batch),
                "--txpush-rx-qps", "8",
                "--host-cores", str(host_cores),
                "--pmu", "true",
            ]
            log_path = pathlib.Path("/tmp/m292_host.log")
            with open(log_path, "w") as logf:
                self.host_proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 20.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if "MRV290_HOST READY" in txt:
                    break
                time.sleep(0.08)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS")
            self.host_key = h_key

    def run_case(self, spec, rep, seed):
        topo = spec["topo"]
        rx_engine = spec.get("rx_engine", "s3-adaptive")
        rx_batch = spec.get("rx_batch", 128)
        eth_mtu = spec.get("eth_mtu", 96)
        bidir_credit = spec.get("bidir_credit", "on")
        credit_stride = spec.get("credit_stride", 256)
        workload_mode = spec.get("workload_mode", "maglev")
        tx256_mode = spec.get("tx256_mode", "tail252")
        tx256_batch = spec.get("tx256_batch", 32)
        host_cores = spec.get("host_cores", 1)
        need_host = spec.get("need_host", True)
        force_restart = spec.get("force_restart_card", False)

        self.ensure(
            topo, rx_engine=rx_engine, rx_batch=rx_batch, eth_mtu=eth_mtu,
            bidir_credit=bidir_credit, credit_stride=credit_stride,
            workload_mode=workload_mode, tx256_mode=tx256_mode, tx256_batch=tx256_batch,
            host_cores=host_cores, need_host=need_host, force_restart_card=force_restart,
        )

        _, _, _, _, _, pmu_spec = topo_spec(topo)
        mode = spec.get("client_mode", "closed")
        threads = spec.get("threads", 8)
        window = spec.get("window", 1024)
        warmup_ms = spec.get("warmup_ms", 450)
        duration_ms = spec.get("duration_ms", 1500)
        single_flow = spec.get("single_flow", False)
        resp256 = spec.get("resp256", False)
        cqe_compress = spec.get("cqe_compress", False)

        phy0 = read_merc_phy_counters()
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        if need_host:
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")

        mcmd = [
            MERC_BIN, "--dev", "mlx5_2", "--cpu", "4",
            "--threads", str(threads),
            "--card-queues", "1",
            "--workload", "cached",
            "--mode", mode,
            "--window", str(window),
            "--warmup-ms", str(warmup_ms),
            "--duration-ms", str(duration_ms),
            "--seed", str(seed),
            "--sync-reset",
        ]
        if single_flow:
            mcmd.append("--single-flow")
        if resp256:
            mcmd.append("--resp256")
        if cqe_compress:
            mcmd.append("--cqe-compress")

        merc_proc = subprocess.Popen(
            MERC_SSH + [" ".join(mcmd)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )

        if workload_mode == "tx-push256":
            time.sleep(0.35)
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "START")

        pmu_dur = max(0.55, (duration_ms - 250) / 1000.0)
        pmu_proc = None
        client_json = None
        reset_done = False
        while True:
            ln = merc_proc.stdout.readline()
            if not ln:
                break
            s = ln.strip()
            if s == "WARMUP_DONE" and not reset_done:
                tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
                if need_host:
                    tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
                pmu_proc = subprocess.Popen(
                    CARD_SSH + [f"taskset -c 0-3 python3 /tmp/card_core_pmu_m292.py {pmu_dur:.2f} '{pmu_spec}'"],
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                )
                merc_proc.stdin.write("GO\n")
                merc_proc.stdin.flush()
                reset_done = True
            elif s.startswith("CLIENT_JSON "):
                client_json = json.loads(s[len("CLIENT_JSON "):])
        if workload_mode == "tx-push256":
            try:
                tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STOP")
            except Exception:
                pass

        merc_rc = merc_proc.wait(timeout=30)
        merc_err = merc_proc.stderr.read()
        card_pmu = None
        if pmu_proc is not None:
            pmu_out, _ = pmu_proc.communicate(timeout=30)
            if pmu_out.strip():
                card_pmu = json.loads(pmu_out.strip())

        card_stats = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        host_stats = json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS")) if need_host else None
        phy1 = read_merc_phy_counters()
        phy_delta = {k: phy1.get(k, 0) - phy0.get(k, 0) for k in set(phy0) | set(phy1)}

        rec = {
            "ts": time.time(),
            "rep": rep,
            "seed": seed,
            "name": spec["name"],
            "group": spec["group"],
            "spec": spec,
            "merc_rc": merc_rc,
            "merc_err": merc_err.strip(),
            "client": client_json,
            "card": card_stats,
            "host": host_stats,
            "card_pmu": card_pmu,
            "phy_delta": phy_delta,
        }
        return rec

def validate_rec(rec):
    errs = []
    c = rec["client"]
    cd = rec["card"]
    hs = rec["host"]
    pmu = rec["card_pmu"]
    phy = rec["phy_delta"]
    spec = rec["spec"]

    if c is None:
        return ["no_client_json"]
    if rec["merc_rc"] != 0:
        errs.append(f"merc_rc={rec['merc_rc']}")
    for k in ("bad", "torn", "corrupt", "misrouted", "csum_err", "lost", "send_err"):
        if c.get(k, 0) > 0:
            errs.append(f"client_{k}={c[k]}")
    if spec.get("single_flow") and c.get("ooo", 0) > 0:
        errs.append(f"ooo={c['ooo']}")
    if phy.get("rx_crc_errors_phy", 0) > 0:
        errs.append(f"phy_crc={phy['rx_crc_errors_phy']}")
    if spec.get("client_mode") != "rxonly256" and phy.get("rx_discards_phy", 0) > 0:
        errs.append(f"phy_disc={phy['rx_discards_phy']}")
    if cd.get("rx_pool_leaked", 0) > 0:
        errs.append(f"rx_pool_leaked={cd['rx_pool_leaked']}")
    if cd.get("eth_tx_drops", 0) > 0:
        errs.append(f"eth_tx_drops={cd['eth_tx_drops']}")
    if pmu is None or pmu.get("min_pct", 0) < 99.5:
        errs.append(f"card_pmu_pct={pmu.get('min_pct') if pmu else None}")
    if hs is not None:
        if hs.get("bad", 0) > 0 or hs.get("torn", 0) > 0:
            errs.append(f"host_bad_torn={hs.get('bad')}/{hs.get('torn')}")
        if hs.get("major_pf", 0) > 0 or hs.get("minor_pf", 0) > 0:
            errs.append(f"host_pf={hs.get('minor_pf')}/{hs.get('major_pf')}")
        hpmu = hs.get("pmu")
        if hpmu and hpmu.get("min_running_pct", 0) < 99.5:
            errs.append(f"host_pmu_pct={hpmu.get('min_running_pct')}")
    return errs

def fmt_rec(rec):
    c = rec["client"] or {}
    cd = rec["card"] or {}
    hs = rec["host"] or {}
    name = rec["name"]
    mode = rec["spec"].get("client_mode", "closed")
    if mode == "txonly":
        mpps = cd.get("eth_rx_pkts", 0) / max(cd.get("wall_s", 1e-9), 1e-9) / 1e6
        return f"{name:34s} card_rx={mpps:6.2f} Mpps s3d/s3l/cln={cd.get('s3d_pkts',0)}/{cd.get('s3l_pkts',0)}/{cd.get('s3l_clean_pkts',0)} leak={cd.get('rx_pool_leaked',0)}"
    elif mode == "rxonly256":
        mpps = c.get("achieved_mrps", 0.0)
        wgbps = c.get("wire_rx_gbps", 0.0)
        tx_mpps = cd.get("eth_tx_pkts", 0) / max(cd.get("wall_s", 1e-9), 1e-9) / 1e6
        return f"{name:34s} wire_rx={mpps:6.2f} Mpps ({wgbps:5.1f} Gbps) card_tx={tx_mpps:6.2f} Mpps strb={cd.get('strb_pkts',0)}"
    else:
        mpps = c.get("achieved_mrps", 0.0)
        p50 = c.get("p50_us", 0.0)
        p99 = c.get("p99_us", 0.0)
        return f"{name:34s} {mpps:6.2f} Mpps p50={p50:5.2f} p99={p99:5.2f} us s3(e/c/r)={cd.get('s3l_entries',0)}/{cd.get('s3l_clean_entries',0)}/{cd.get('s3d_returns',0)}"

def stage0_cases():
    return [
        # Track A smoke: 256 B txpush & resp256
        {"name": "A1_txpush256_h1_toggle4",  "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "toggle256-4strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1000},
        {"name": "A1_txpush256_h1_toggle3",  "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "toggle256-3strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1000},
        {"name": "A1_txpush256_h1_tail252",  "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 1, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1000},
        {"name": "A1_txpush256_h2_tail252",  "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 2, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1000},
        {"name": "A2_resp256_w1_tail252",    "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256",    "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 1, "client_mode": "closed",    "threads": 1, "window": 1, "resp256": True, "single_flow": True, "duration_ms": 800},
        {"name": "A2_resp256_w1024_tail252", "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256",    "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 2, "client_mode": "closed",    "threads": 8, "window": 1024, "resp256": True, "duration_ms": 1000},
        # Track B smoke: S3Adaptive
        {"name": "B1_rx1_s3adapt",           "group": "B1", "topo": "rx_1",      "eth_mtu": 96,  "rx_engine": "s3-adaptive", "rx_batch": 128, "need_host": False, "client_mode": "txonly", "threads": 16, "duration_ms": 1000},
        {"name": "B3_split11_w1_s3adapt",    "group": "B3", "topo": "split_1_1", "eth_mtu": 96,  "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1, "single_flow": True, "duration_ms": 800, "force_restart_card": True},
        {"name": "B4_live_burst_s3adapt",    "group": "B4", "topo": "split_1_1", "eth_mtu": 96,  "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "single_flow": True, "duration_ms": 1000},
        {"name": "B4_live_recov_w1_s3adapt", "group": "B4", "topo": "split_1_1", "eth_mtu": 96,  "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1, "single_flow": True, "warmup_ms": 300, "duration_ms": 800},
    ]

def main_cases():
    return [
        # ---- Track A1: 1-TX-core 256 B push (zero-NC-strb tail252 vs 3x / 4x NC strb + dsb st) ----
        {"name": "A1_txpush256_h1_toggle4",   "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "toggle256-4strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h1_toggle3",   "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "toggle256-3strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h1_tail252",   "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 1, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h2_toggle4",   "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "toggle256-4strb", "tx256_batch": 32, "host_cores": 2, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h2_toggle3",   "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "toggle256-3strb", "tx256_batch": 32, "host_cores": 2, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h2_tail252_b8",  "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "tail252",       "tx256_batch": 8,  "host_cores": 2, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h2_tail252_b16", "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "tail252",       "tx256_batch": 16, "host_cores": 2, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h2_tail252_b32", "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "tail252",       "tx256_batch": 32, "host_cores": 2, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},
        {"name": "A1_txpush256_h2_tail252_b64", "group": "A1", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "tx-push256", "tx256_mode": "tail252",       "tx256_batch": 64, "host_cores": 2, "client_mode": "rxonly256", "threads": 8, "duration_ms": 1500},

        # ---- Track A2: Real 100GbE E2E 64B->256B (`1 RX S3Adaptive + 1 TX`) ----
        {"name": "A2_resp256_w1_toggle4",     "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256", "tx256_mode": "toggle256-4strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "resp256": True, "single_flow": True, "duration_ms": 1200},
        {"name": "A2_resp256_w1_toggle3",     "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256", "tx256_mode": "toggle256-3strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "resp256": True, "single_flow": True, "duration_ms": 1200},
        {"name": "A2_resp256_w1_tail252",     "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256", "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "resp256": True, "single_flow": True, "duration_ms": 1200},
        {"name": "A2_resp256_w1024_h1_tog4",  "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256", "tx256_mode": "toggle256-4strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "resp256": True, "duration_ms": 1500},
        {"name": "A2_resp256_w1024_h1_tog3",  "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256", "tx256_mode": "toggle256-3strb", "tx256_batch": 32, "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "resp256": True, "duration_ms": 1500},
        {"name": "A2_resp256_w1024_h1_tail",  "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256", "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "resp256": True, "duration_ms": 1500},
        {"name": "A2_resp256_w1024_h2_tail",  "group": "A2", "topo": "split_1_1", "eth_mtu": 512, "workload_mode": "resp256", "tx256_mode": "tail252",         "tx256_batch": 32, "host_cores": 2, "client_mode": "closed", "threads": 8, "window": 1024, "resp256": True, "duration_ms": 1500},

        # ---- Track B1: Pure 1-core RX (`rx1`, 64 B, B=128) ----
        {"name": "B1_rx1_s3d",                "group": "B1", "topo": "rx_1", "eth_mtu": 96, "rx_engine": "s3d-compact", "rx_batch": 128, "need_host": False, "client_mode": "txonly", "threads": 16, "duration_ms": 1500},
        {"name": "B1_rx1_s3l",                "group": "B1", "topo": "rx_1", "eth_mtu": 96, "rx_engine": "s3l-compact", "rx_batch": 128, "need_host": False, "client_mode": "txonly", "threads": 16, "duration_ms": 1500},
        {"name": "B1_rx1_s3adapt",            "group": "B1", "topo": "rx_1", "eth_mtu": 96, "rx_engine": "s3-adaptive", "rx_batch": 128, "need_host": False, "client_mode": "txonly", "threads": 16, "duration_ms": 1500},

        # ---- Track B2: 1-core RX + real PEM0 WC (`wc-sink`, 64 B, B=128, H=1) ----
        {"name": "B2_wcsink_s3d",             "group": "B2", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3d-compact", "rx_batch": 128, "workload_mode": "rx-sink", "host_cores": 1, "client_mode": "txonly", "threads": 16, "duration_ms": 1500},
        {"name": "B2_wcsink_s3l",             "group": "B2", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3l-compact", "rx_batch": 128, "workload_mode": "rx-sink", "host_cores": 1, "client_mode": "txonly", "threads": 16, "duration_ms": 1500},
        {"name": "B2_wcsink_s3adapt",         "group": "B2", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "rx-sink", "host_cores": 1, "client_mode": "txonly", "threads": 16, "duration_ms": 1500},

        # ---- Track B3: 64 B E2E `split_1_1` (`W=1` & `W=1024`, single_flow, ooo=0) ----
        {"name": "B3_e2e_w1_s3d",             "group": "B3", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3d-compact", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "single_flow": True, "duration_ms": 1200},
        {"name": "B3_e2e_w1_s3l",             "group": "B3", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3l-compact", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "single_flow": True, "duration_ms": 1200},
        {"name": "B3_e2e_w1_s3adapt",         "group": "B3", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "single_flow": True, "duration_ms": 1200, "force_restart_card": True},
        {"name": "B3_e2e_w1024_s3d",          "group": "B3", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3d-compact", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "single_flow": True, "duration_ms": 1500},
        {"name": "B3_e2e_w1024_s3l",          "group": "B3", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3l-compact", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "single_flow": True, "duration_ms": 1500},
        {"name": "B3_e2e_w1024_s3adapt",      "group": "B3", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "single_flow": True, "duration_ms": 1500},

        # ---- Track B4: Live no-restart W=1 -> W=1024 -> W=1 transition proof ----
        {"name": "B4_live_step1_w1_cold",     "group": "B4", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "single_flow": True, "duration_ms": 1000, "force_restart_card": True},
        {"name": "B4_live_step2_w1024_burst", "group": "B4", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 8, "window": 1024, "single_flow": True, "duration_ms": 1200},
        {"name": "B4_live_step3_w1_recov",    "group": "B4", "topo": "split_1_1", "eth_mtu": 96, "rx_engine": "s3-adaptive", "rx_batch": 128, "workload_mode": "maglev", "host_cores": 1, "client_mode": "closed", "threads": 1, "window": 1,    "single_flow": True, "warmup_ms": 350, "duration_ms": 1000},
    ]

def restore_all(h):
    h.stop_card()
    card_out = ssh_card(
        f"/root/bench/inline_reflector --restore 2>&1 || true; "
        f"rmmod bar4_mair 2>/dev/null || true; "
        f"rmmod pem_wc 2>/dev/null || true; "
        f"dpdk-devbind.py -b rvu_nicpf {ETH_DEV} 2>&1 || true; "
        f"sleep 1; ip link set eth0 up 2>/dev/null || true; "
        f"ip addr replace 10.10.100.2/24 dev eth0 2>/dev/null || true; "
        f"sleep 1; "
        f"tmux new-session -d -s refl /root/bench/reflector-rs -l 3 -a 0002:01:00.2 --file-prefix=refl -- --wait-link 0; "
        f"sleep 1; "
        f"ethtool eth0 | grep -E 'Speed|Link'; "
        f"ping -c 3 -W 1 10.10.100.1 | tail -n 2; "
        f"pgrep -af reflector-rs",
        check=False,
    ).stdout
    merc_out = sh(
        MERC_SSH + [
            f'if [ -f "{MERC_BAK}" ]; then cp -a "{MERC_BAK}" "{MERC_BIN}"; '
            f'sudo /usr/sbin/setcap cap_net_raw+ep "{MERC_BIN}"; fi; getcap "{MERC_BIN}"'
        ],
        check=False,
    ).stdout
    return {"card": card_out.strip(), "mercury": merc_out.strip()}

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "main", "restore"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--resume", action="store_true")
    args = ap.parse_args()

    h = Harness()
    env_pre_p = LOG_DIR / "env_pre.json"
    if args.stage != "restore" and not env_pre_p.exists():
        env_pre = {
            "ts": time.time(),
            "edac": read_edac(),
            "host_cpu40_gov": pathlib.Path("/sys/devices/system/cpu/cpu40/cpufreq/scaling_governor").read_text().strip(),
        }
        env_pre_p.write_text(json.dumps(env_pre, indent=2))
        print("Saved env_pre.json (EDAC baseline locked)", flush=True)

    if args.stage == "restore":
        out = restore_all(h)
        ed0 = read_edac()
        print("Waiting 22s for EDAC settle...", flush=True)
        time.sleep(22)
        ed1 = read_edac()
        env_pre_ed = json.loads(env_pre_p.read_text()).get("edac") if env_pre_p.exists() else None
        audit = {
            "ts": time.time(),
            "restore_out": out,
            "edac_t0": ed0,
            "edac_t22": ed1,
            "equal": (ed0 == ed1),
            "equal_to_env_pre": (env_pre_ed == ed1) if env_pre_ed is not None else None,
        }
        (LOG_DIR / "restore_audit.json").write_text(json.dumps(audit, indent=2))
        print(json.dumps(out, indent=2))
        print(f"EDAC equal={audit['equal']} equal_to_env_pre={audit['equal_to_env_pre']}", flush=True)
        if not audit["equal"] or audit["equal_to_env_pre"] is False:
            sys.exit(1)
        return

    if args.stage == "stage0":
        cases = stage0_cases()
        recs, failed = [], 0
        try:
            for idx, spec in enumerate(cases):
                rec = h.run_case(spec, rep=0, seed=29200 + idx * 31)
                errs = validate_rec(rec)
                rec["clean"] = (len(errs) == 0)
                rec["errs"] = errs
                recs.append(rec)
                st = "PASS" if not errs else f"FAIL({','.join(errs)})"
                print(f"[{idx+1:02d}/{len(cases):02d}] {st:18s} | {fmt_rec(rec)}", flush=True)
                if errs:
                    failed += 1
        finally:
            h.stop_card()
        (LOG_DIR / "stage0_gate.json").write_text(json.dumps({"runs": recs}, indent=2))
        print(f"\n=== STAGE0 COMPLETE: {len(recs)-failed}/{len(recs)} PASS ===", flush=True)
        if failed > 0:
            sys.exit(1)
        return

    if args.stage == "main":
        cases = main_cases()
        runs_p = LOG_DIR / "runs.jsonl"
        done_keys = set()
        if args.resume and runs_p.exists():
            for ln in runs_p.read_text().splitlines():
                if ln.strip():
                    r = json.loads(ln)
                    done_keys.add((r["name"], r["rep"]))
        elif runs_p.exists():
            runs_p.unlink()

        total = len(cases) * args.reps
        done_n, failed = len(done_keys), 0
        try:
            for rep in range(args.reps):
                for idx, spec in enumerate(cases):
                    key = (spec["name"], rep)
                    if key in done_keys:
                        continue
                    rec = h.run_case(spec, rep=rep, seed=32000 + rep * 997 + idx * 37)
                    errs = validate_rec(rec)
                    # Retry once on transient PMU/phy glitch
                    if errs:
                        rec = h.run_case(spec, rep=rep, seed=42000 + rep * 997 + idx * 37)
                        errs = validate_rec(rec)
                    rec["clean"] = (len(errs) == 0)
                    rec["errs"] = errs
                    done_n += 1
                    st = "PASS" if not errs else f"FAIL({','.join(errs)})"
                    print(f"[{done_n:02d}/{total:02d}] {st:18s} | rep={rep} | {fmt_rec(rec)}", flush=True)
                    if errs:
                        failed += 1
                        with open(LOG_DIR / "failed_runs.jsonl", "a") as ff:
                            ff.write(json.dumps(rec) + "\n")
                    else:
                        with open(runs_p, "a") as rf:
                            rf.write(json.dumps(rec) + "\n")
        finally:
            h.stop_card()
        print(f"\n=== MAIN MATRIX COMPLETE: done={done_n}/{total}, failed={failed} ===", flush=True)
        if failed > 0:
            sys.exit(1)

if __name__ == "__main__":
    main()
