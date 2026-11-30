#!/usr/bin/python3
"""MRV-283 Dual-Host 100GbE Experiment Driver:
CN106 Single-Core RX Speedup (Zero-mbuf Raw CQE + Direct NPA LMTST + 1-Line CQE + Pipeline + Compact Pool),
Strictly In-Order Single-Flow Pipelining (`S4`: 1 Disp + W Workers, `ooo == 0`),
and Multiflow RX Core Reduction + `mercury` `mlx5dv_create_cq` RX CQE Compression (`Group M`).
"""
import argparse, ctypes, json, os, pathlib, socket, struct, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv283")
LOG_DIR = REPO / "logs" / "mrv283-2026-11-30"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_BIN = str(REPO / "testbed/target/release/mrv282_host")
CARD_BIN = "/root/bench/mrv283_card"
MERC_BIN = "/home/hongtao/.local/bin/mrv-raw-client"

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
core_evs = [("cycles", 0x11), ("inst", 0x08), ("l1d_refill", 0x03), ("l2d_inval_58", 0x58),
            ("l1d_tlb_refill", 0x05), ("dtlb_walk", 0x34), ("stall_backend", 0x24)]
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

libc = ctypes.CDLL(None, use_errno=True)
SYS_perf_event_open_x86 = 298
class PerfEventAttrX86(ctypes.Structure):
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

def open_host_ev(ev_type, cfg, cpu):
    a = PerfEventAttrX86(type=ev_type, size=ctypes.sizeof(PerfEventAttrX86), config=cfg, read_format=3)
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

def topo_spec(topo):
    """Strictly skip CN106 cpus 0..3 (OS / SSH / kworker / PMU pinned on 0..3).
    Returns: (lcores, card_mode, split_rx, rx_pipe_workers, n_rx_q, n_tx, pmu_spec)
    """
    specs = {
        "rx1":          ("4",     "rx-only", 1, 0,  1, 0, "rx:4"),
        "rx1_1d2w":     ("4-6",   "rx-only", 0, 2,  1, 0, "disp:4;wkr:5,6"),
        "split_1_1":    ("4-5",   "direct",  1, 0,  1, 1, "rx:4;tx:5"),
        "split_1d2w_1": ("4-7",   "direct",  0, 2,  1, 1, "disp:4;wkr:5,6;tx:7"),
        "split_1d3w_1": ("4-8",   "direct",  0, 3,  1, 1, "disp:4;wkr:5,6,7;tx:8"),
        "split_2_4":    ("4-9",   "direct",  2, 0,  2, 4, "rx:4,5;tx:6,7,8,9"),
        "split_4_4":    ("4-11",  "direct",  4, 0,  4, 4, "rx:4,5,6,7;tx:8,9,10,11"),
        "split_8_4":    ("4-15",  "direct",  8, 0,  8, 4, "rx:4,5,6,7,8,9,10,11;tx:12,13,14,15"),
        "split_16_4":   ("4-23",  "direct", 16, 0, 16, 4,
                         "rx:" + ",".join(str(c) for c in range(4, 20)) + ";tx:20,21,22,23"),
    }
    return specs[topo]

# Named single-variable ablation profiles:
# (rx_engine, rx_pipe, compact_pool, rx_batch)
ENGINE_CFG = {
    "s0_dpdk":      ("s0-dpdk",          False, False, 32),
    "s1_raw":       ("s1-raw-direct",    False, False, 32),
    "s2d_1line":    ("s2d1line-direct",  False, False, 64),
    "s2l_1line":    ("s2l1line-ldadda",  False, False, 64),
    "s3d_pipe":     ("s2d1line-direct",  True,  False, 64),
    "s3l_pipe":     ("s2l1line-ldadda",  True,  False, 64),
    "s3d_compact":  ("s2d1line-direct",  True,  True,  64),
    "s3l_compact":  ("s2l1line-ldadda",  True,  True,  64),
    "s3l_b32":      ("s2l1line-ldadda",  True,  True,  32),
    "s3l_b128":     ("s2l1line-ldadda",  True,  True, 128),
}

class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m283.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

    def stop_host(self):
        if self.host_proc is not None:
            try:
                tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "QUIT", timeout=2.0)
            except Exception:
                pass
            try:
                self.host_proc.wait(timeout=5)
            except Exception:
                self.host_proc.kill()
                self.host_proc.wait(timeout=3)
            self.host_proc = None
        self.host_key = None
        sh(["pkill", "-x", "mrv282_host"], check=False)
        time.sleep(0.2)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m283 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m283 2>/dev/null || true; "
            "pkill -x mrv283_card 2>/dev/null || true; "
            "pkill -x mrv282_card 2>/dev/null || true; "
            "sleep 0.2; rm -f /dev/hugepages/m283*",
            check=False,
        )
        self.card_key = None

    def ensure(self, topo, profile, host_cores, wc_sink=False, nb_backends=1000):
        lcores, card_mode, split_rx, pipe_w, n_rx_q, n_tx, _ = topo_spec(topo)
        rx_engine, rx_pipe, compact_pool, rx_batch = ENGINE_CFG[profile]
        need_host = (card_mode == "direct") or wc_sink
        c_key = (topo, profile, wc_sink)
        h_key = (topo, need_host, host_cores, nb_backends)

        if self.card_key != c_key:
            self.stop_card()
            ssh_card(
                "tmux kill-session -t refl 2>/dev/null || true; "
                "pkill -x reflector-rs 2>/dev/null || true; "
                "pkill -x inline_reflector 2>/dev/null || true; "
                "ip link set eth0 down 2>/dev/null || true; "
                f"drv=$(basename $(readlink -f /sys/bus/pci/devices/{ETH_DEV}/driver) 2>/dev/null || echo none); "
                f'if [ "$drv" != "vfio-pci" ]; then dpdk-devbind.py -b vfio-pci {ETH_DEV}; fi; '
                "lsmod | grep -q '^pem_wc ' || insmod /root/bench/pem_wc.ko; "
                "lsmod | grep -q '^bar4_mair ' || insmod /root/bench/bar4_mair.ko enable_custom_mair=0"
            )
            flags = [
                f"--mode {card_mode}",
                f"--rx-engine {rx_engine}",
                f"--rx-batch {rx_batch}",
                "--bar4-mode nc",
                "--dyn-max 64",
                "--bar4-backoff-ns 2000",
                "--adaptive-backoff",
            ]
            if rx_pipe:
                flags.append("--rx-pipe")
            if compact_pool:
                flags.append("--compact-pool")
            if wc_sink:
                flags.append("--wc-sink")
            if pipe_w > 0:
                flags.append(f"--rx-pipe-workers {pipe_w}")
            elif card_mode == "direct":
                flags.append(f"--split-rx {split_rx}")

            cmd = f"{CARD_BIN} -l {lcores} -a {ETH_DEV} --file-prefix=m283 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m283_card.log; '
                f'tmux new-session -d -s m283 "{cmd} > /tmp/m283_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV283_CARD ready" /tmp/m283_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV283_CARD ready" /tmp/m283_card.log || (cat /tmp/m283_card.log; exit 1)'
            )
            time.sleep(1.5)
            self.card_key = c_key

        if not need_host:
            self.stop_host()
            return

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            cmd = [
                HOST_BIN, "-l", "40", "-a", "0000:99:02.0",
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m283h", "--",
                "--pmu", "true", "--mode", "direct",
                "--host-cores", str(host_cores), "--nb-backends", str(nb_backends),
            ]
            log_path = pathlib.Path("/tmp/m283_host.log")
            with open(log_path, "w") as logf:
                self.host_proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 20.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if "MRV282_HOST READY" in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            if host_cores > 1:
                time.sleep(1.3)
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS")
            self.host_key = h_key

    def run_one(
        self, topo, profile, workload, drive_mode, host_cores, threads, window, rate_krps,
        warmup_ms, duration_ms, seed, rep, single_flow=False, cqe_compress=False, wc_sink=False, nb_backends=1000
    ):
        self.ensure(topo, profile, host_cores, wc_sink=wc_sink, nb_backends=nb_backends)
        _, card_mode, split_rx, pipe_w, n_rx_q, n_tx, pmu_spec = topo_spec(topo)
        is_rx_only = (card_mode == "rx-only")
        need_host = (not is_rx_only) or wc_sink

        if need_host:
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")

        sf_flag = " --single-flow" if single_flow else ""
        cc_flag = " --cqe-compress" if cqe_compress else ""
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --cpu 4 --threads {threads} --card-queues {n_rx_q} "
            f"--nb-backends {nb_backends} --mode {drive_mode} --workload {workload} "
            f"--window {window} --rate-krps {rate_krps:.3f} "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset{sf_flag}{cc_flag}"
        )
        p = subprocess.Popen(
            MERC_SSH + [mcmd], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, bufsize=1
        )
        lines, t0, warmup_seen = [], time.time(), False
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

        # Snapshot mercury ethtool BEFORE RESET so card.wall_s closely matches client.meas_s!
        merc_crc0, merc_disc0 = [
            int(x) for x in sh(
                MERC_SSH + [
                    "ethtool -S ens6f1np1 | awk '/rx_crc_errors_phy:/ {c=$2} /rx_discards_phy:/ {d=$2} END {print c+0, d+0}'"
                ]
            ).stdout.strip().split()
        ]
        # Post-warmup RESET zeroes counters while keeping warmed flow table & RQ prefetch steady!
        if need_host:
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        # Record exact steady-state NPA pool available BEFORE measurement window for exact 0-leak diff!
        pre_stats = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        pool_avail_pre = pre_stats.get("rx_pool_avail_now", 0)
        tad_s0 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        h_fds = {} if not need_host else {c: (open_host_ev(0, 0, c), open_host_ev(0, 9, c)) for c in range(40, 40 + host_cores)}
        h_s0 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        p.stdin.write("GO\n")
        p.stdin.flush()

        time.sleep(0.25)
        pmu_dur = max(0.5, (duration_ms / 1000.0) - 0.55)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"taskset -c 0,1,2,3 python3 /tmp/card_core_pmu_m283.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        out, err = p.communicate(timeout=45)

        # CRITICAL MRV-279 ORDER: Poll Host PMU + Card TAD PMU + Card STATS + Host STATS
        # IMMEDIATELY on client exit BEFORE SSHing to mercury for `ethtool -S`!
        h_s1 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        tad_s1 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        host_json = {} if not need_host else json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
        for f0, f1 in h_fds.values():
            os.close(f0)
            os.close(f1)
        cp_out, cp_err = core_pmu_proc.communicate(timeout=15)
        merc_crc1, merc_disc1 = [
            int(x) for x in sh(
                MERC_SSH + [
                    "ethtool -S ens6f1np1 | awk '/rx_crc_errors_phy:/ {c=$2} /rx_discards_phy:/ {d=$2} END {print c+0, d+0}'"
                ]
            ).stdout.strip().split()
        ]

        client_json = None
        for ln in ("".join(lines) + out).splitlines():
            ln = ln.strip()
            if "CLIENT_JSON " in ln:
                ln = ln.split("CLIENT_JSON ", 1)[1].strip()
            if ln.startswith("{") and ln.endswith("}"):
                client_json = json.loads(ln)
        if client_json is None:
            raise RuntimeError(f"client rc={p.returncode} no json:\n{''.join(lines)}{out}\n{err}")
        client_json["rc"] = p.returncode
        client_json["merc_rx_crc_err_delta"] = merc_crc1 - merc_crc0
        client_json["merc_rx_discards_delta"] = merc_disc1 - merc_disc0
        if err.strip():
            print(f"  [client stderr] {err.strip()}", flush=True)

        card_json["rx_pool_avail_pre"] = pool_avail_pre
        card_json["rx_pool_run_delta"] = pool_avail_pre - card_json.get("rx_pool_avail_now", 0)
        card_rx_mrps = card_json.get("rpcs_in", 0) / max(card_json.get("wall_s", 1e-6), 1e-6) / 1e6
        card_json["rx_mrps"] = round(card_rx_mrps, 4)

        tad_delta, tad_min_pct = {}, 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        eff_mrps = card_rx_mrps if is_rx_only else client_json["achieved_mrps"]
        rpcs_core_win = eff_mrps * 1e6 * card_core_pmu.get("dt_s", pmu_dur)
        ev_keys = ("cycles", "inst", "l1d_refill", "l2d_inval_58", "l1d_tlb_refill", "dtlb_walk", "stall_backend")
        card_core_per_rpc = {
            k: round(card_core_pmu.get("total", {}).get(k, 0) / max(rpcs_core_win, 1), 3) for k in ev_keys
        }
        card_group_per_rpc = {
            gn: {k: round(gd.get(k, 0) / max(rpcs_core_win, 1), 3) for k in ev_keys}
            for gn, gd in card_core_pmu.get("groups", {}).items()
        }

        host_per_cpu, tot_host_cyc, min_host_ghz, host_pmu_min_pct = {}, 0, (3.90 if not need_host else 99.0), 100.0
        for c in h_fds:
            dcyc = h_s1[c][0][0] - h_s0[c][0][0]
            dref = h_s1[c][1][0] - h_s0[c][1][0]
            for idx in (0, 1):
                de = h_s1[c][idx][1] - h_s0[c][idx][1]
                dr = h_s1[c][idx][2] - h_s0[c][idx][2]
                host_pmu_min_pct = min(host_pmu_min_pct, 100.0 * dr / de if de > 0 else 0.0)
            ghz = round(2.2 * dcyc / max(dref, 1), 3)
            host_per_cpu[f"cpu{c}"] = {"ghz": ghz, "cycles": dcyc, "ref_cycles": dref}
            tot_host_cyc += dcyc
            min_host_ghz = min(min_host_ghz, ghz)

        host_busy_pct = 0.0 if not need_host else round(
            host_json.get("busy_ns_per_req", 0.0) * eff_mrps * 0.1 / max(host_cores, 1),
            2,
        )

        return {
            "ts": time.time(), "topo": topo, "card_mode": card_mode, "profile": profile,
            "rx_engine": ENGINE_CFG[profile][0], "rx_pipe": ENGINE_CFG[profile][1],
            "compact_pool": ENGINE_CFG[profile][2], "rx_batch": ENGINE_CFG[profile][3],
            "n_rx_q": n_rx_q, "n_tx": n_tx, "pipe_w": pipe_w, "wc_sink": wc_sink,
            "workload": workload, "drive_mode": drive_mode, "single_flow": single_flow,
            "cqe_compress": cqe_compress, "nb_backends": nb_backends,
            "host_cores": host_cores, "threads": threads, "window": window, "rate_krps": rate_krps,
            "rep": rep, "eff_mrps": round(eff_mrps, 4),
            "client": client_json, "host": host_json, "host_busy_pct": host_busy_pct,
            "host_per_cpu": host_per_cpu, "host_min_ghz": min_host_ghz,
            "host_pmu_min_pct": round(host_pmu_min_pct, 2),
            "host_all_cores_cycles_per_req": round(tot_host_cyc / max(host_json.get("tx_rpcs", 1), 1), 1),
            "card": card_json, "card_tad_delta": tad_delta, "card_tad_min_pct": round(tad_min_pct, 2),
            "card_core_pmu": card_core_pmu, "card_core_per_rpc": card_core_per_rpc,
            "card_group_per_rpc": card_group_per_rpc,
        }

def check_clean(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    is_rx_only = (rec["card_mode"] == "rx-only")
    need_host = (not is_rx_only) or rec.get("wc_sink", False)
    errs = []
    if c.get("rc", 0) != 0: errs.append(f"client.rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"phy.rx_crc_err={c.get('merc_rx_crc_err_delta')}")
    if not is_rx_only and c.get("merc_rx_discards_delta", 0) != 0:
        errs.append(f"phy.rx_discards={c.get('merc_rx_discards_delta')}")
    for fld in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
    if rec.get("single_flow") and not is_rx_only and c.get("ooo", 0) != 0:
        errs.append(f"client.ooo={c.get('ooo')}")
    if need_host and not is_rx_only:
        for fld in ("bad", "torn", "tx_drops", "minor_pf", "major_pf"):
            if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
        if c.get("done", 0) >= 1000:
            if rec["workload"] == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
                errs.append(f"cached.hit_pct={h.get('flow_hit_pct')}")
            if rec["workload"] == "synflood" and h.get("flow_miss_pct", 0.0) < 99.5:
                errs.append(f"synflood.miss_pct={h.get('flow_miss_pct')}")
    elif need_host and is_rx_only:
        # wc_sink mode: check host zero bad/torn/pf
        for fld in ("bad", "torn", "minor_pf", "major_pf"):
            if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
    card_flds = ["bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err"]
    if not is_rx_only:
        card_flds.extend(["eth_imissed", "eth_ierrors"])
    for fld in card_flds:
        if k.get(fld, 0) != 0: errs.append(f"card.{fld}={k.get(fld)}")
    if is_rx_only and k.get("eth_ierrors", 0) > k.get("eth_imissed", 0):
        errs.append(f"card.eth_ierrors_gt_imissed={k.get('eth_ierrors')}/{k.get('eth_imissed')}")
    if abs(k.get("rx_pool_run_delta", 0)) > 64:
        errs.append(f"npa.run_delta={k.get('rx_pool_run_delta')}")
    if need_host and rec.get("host_min_ghz", 0) < 3.85:
        errs.append(f"host_min_ghz={rec.get('host_min_ghz')}")
    if (rec.get("card_tad_min_pct", 0) < 99.9 or
        rec.get("card_core_pmu", {}).get("min_pct", 0) < 99.9 or
        rec.get("host_pmu_min_pct", 0) < 99.9):
        errs.append(
            f"pmu_pct={rec.get('card_tad_min_pct')}/{rec.get('card_core_pmu',{}).get('min_pct')}/{rec.get('host_pmu_min_pct')}"
        )
    return errs

def fmt_summary(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    is_rx_only = (rec["card_mode"] == "rx-only")
    grp = rec.get("card_group_per_rpc", {})
    rx_g = grp.get("rx") or grp.get("disp") or {}
    rx_c = rx_g.get("cycles", 0.0)
    rx_i = rx_g.get("inst", 0.0)
    rx_sb = rx_g.get("stall_backend", 0.0)
    rx_l1 = rx_g.get("l1d_refill", 0.0)
    rx_l2i = rx_g.get("l2d_inval_58", 0.0)
    tx_c = grp.get("tx", {}).get("cycles", 0.0)
    flags = []
    if rec.get("single_flow"): flags.append("SF")
    if rec.get("wc_sink"): flags.append("WC")
    if rec.get("cqe_compress"): flags.append("CC=" + ("1" if c.get("cqe_compress_active") else "0"))
    fstr = ",".join(flags) if flags else "-"
    mpps = rec["eff_mrps"]
    lat = "rx-only" if is_rx_only else f"p50={c.get('p50_us',0):5.2f} p99={c.get('p99_us',0):5.2f} ooo={c.get('ooo',0)}"
    return (
        f"{rec['topo']:12s} {rec['profile']:11s} {rec['workload']:8s} H={rec['host_cores']} T={rec['threads']:2d} "
        f"W={rec['window']:4d} [{fstr:6s}] r={rec['rep']} | "
        f"{mpps:6.2f} Mpps | {lat:24s} | "
        f"rxC={rx_c:5.1f} rxI={rx_i:5.1f} sb={rx_sb:4.1f} l1r={rx_l1:4.2f} l2i={rx_l2i:4.2f} txC={tx_c:4.1f} | "
        f"rB={k.get('avg_rx_batch',0):4.1f} npaB={k.get('avg_npa_batch',0):4.1f} poolD={k.get('rx_pool_run_delta',0)}/{k.get('rx_pool_leaked',0)}"
    )

def restore_card(h):
    h.stop_card()
    out = ssh_card(
        f"{CARD_BIN} -- --restore; "
        "rmmod bar4_mair 2>/dev/null || true; "
        "rmmod pem_wc 2>/dev/null || true; "
        f"dpdk-devbind.py -b rvu_nicpf {ETH_DEV}; "
        "sleep 1.0; ip link set eth0 up; ip addr replace 10.10.100.2/24 dev eth0 2>/dev/null || true; sleep 2.0; "
        "ethtool eth0 | grep -E 'Speed:|Link detected:'; "
        "ping -c 3 -W 1 10.10.100.1; "
        "tmux new-session -d -s refl '/root/bench/reflector-rs -l 3 -a 0002:01:00.2 --file-prefix=refl -- --wait-link 0'; "
        "sleep 2.0; tmux capture-pane -t refl -p | tail -n 12"
    )
    return out.stdout

def stage0_cases():
    # Tuple: (part, topo, profile, workload, drive_mode, host_cores, threads, window, single_flow, cqe_compress, wc_sink)
    return [
        # --- Part A1: Pure 1-core CN106 RX ablation ladder (rx-only, no host, 100GbE blast) ---
        ("A1_rxonly", "rx1", "s0_dpdk",     "cached", "txonly", 0, 16, 1024, True,  False, False),
        ("A1_rxonly", "rx1", "s1_raw",      "cached", "txonly", 0, 16, 1024, True,  False, False),
        ("A1_rxonly", "rx1", "s2d_1line",   "cached", "txonly", 0, 16, 1024, True,  False, False),
        ("A1_rxonly", "rx1", "s2l_1line",   "cached", "txonly", 0, 16, 1024, True,  False, False),
        ("A1_rxonly", "rx1", "s3d_pipe",    "cached", "txonly", 0, 16, 1024, True,  False, False),
        ("A1_rxonly", "rx1", "s3l_pipe",    "cached", "txonly", 0, 16, 1024, True,  False, False),
        ("A1_rxonly", "rx1", "s3d_compact", "cached", "txonly", 0, 16, 1024, True,  False, False),
        ("A1_rxonly", "rx1", "s3l_compact", "cached", "txonly", 0, 16, 1024, True,  False, False),
        # --- Part A2: 1-core RX + real PEM0 WC sink (isolates WC store cost on 1 RX core!) ---
        ("A2_wcsink", "rx1", "s0_dpdk",     "cached", "txonly", 1, 16, 1024, True,  False, True),
        ("A2_wcsink", "rx1", "s3d_compact", "cached", "txonly", 1, 16, 1024, True,  False, True),
        ("A2_wcsink", "rx1", "s3l_compact", "cached", "txonly", 1, 16, 1024, True,  False, True),
        # --- Part A3: Real E2E Strictly In-Order Single-Flow (`split_1_1`, H=1, T=8, W=1024, ooo==0!) ---
        ("A3_e2e_sf", "split_1_1", "s0_dpdk",     "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s1_raw",      "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s2d_1line",   "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s2l_1line",   "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s3d_pipe",    "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s3l_pipe",    "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s3d_compact", "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s3l_compact", "cached", "closed", 1, 8, 1024, True,  False, False),
        # Batch-size micro-ablation on S3l_compact (`B=32` vs `B=64` vs `B=128`)
        ("A3_e2e_sf", "split_1_1", "s3l_b32",     "cached", "closed", 1, 8, 1024, True,  False, False),
        ("A3_e2e_sf", "split_1_1", "s3l_b128",    "cached", "closed", 1, 8, 1024, True,  False, False),
        # W=1 unloaded latency verification (`s0_dpdk` vs `s3d_compact` vs `s3l_compact`)
        ("A4_w1",     "split_1_1", "s0_dpdk",     "cached", "closed", 1, 1,    1, True,  False, False),
        ("A4_w1",     "split_1_1", "s3d_compact", "cached", "closed", 1, 1,    1, True,  False, False),
        ("A4_w1",     "split_1_1", "s3l_compact", "cached", "closed", 1, 1,    1, True,  False, False),
        # --- Part B: S4 Strictly In-Order Single-Flow Pipeline (`1 Disp + W Workers`, ooo==0!) ---
        ("B_s4_sf",   "split_1d2w_1", "s3d_compact", "cached", "closed", 1,  8, 1024, True, False, False),
        ("B_s4_sf",   "split_1d2w_1", "s3l_compact", "cached", "closed", 1,  8, 1024, True, False, False),
        ("B_s4_sf",   "split_1d2w_1", "s3l_compact", "cached", "closed", 1, 16, 1024, True, False, False),
        ("B_s4_sf",   "split_1d3w_1", "s3l_compact", "cached", "closed", 1, 16, 1024, True, False, False),
        ("B_s4_w1",   "split_1d2w_1", "s3d_compact", "cached", "closed", 1,  1,    1, True, False, False),
        ("B_s4_w1",   "split_1d2w_1", "s3l_compact", "cached", "closed", 1,  1,    1, True, False, False),
        # --- Part C: Group M Multiflow RX Core Reduction + mercury mlx5dv CQE Compression ---
        ("C_mf",      "split_2_4",  "s3l_compact", "cached",   "closed", 2, 16, 1536, False, False, False),
        ("C_mf",      "split_4_4",  "s3l_compact", "cached",   "closed", 2, 16, 1536, False, False, False),
        ("C_mf",      "split_4_4",  "s3l_compact", "cached",   "closed", 4, 16, 1536, False, False, False),
        ("C_mf",      "split_4_4",  "s3l_compact", "synflood", "closed", 4, 16, 1536, False, False, False),
        ("C_mf",      "split_8_4",  "s3l_compact", "cached",   "closed", 4, 16, 1536, False, False, False),
        # CQE compression A/B on mercury!
        ("C_mf_cc",   "split_4_4",  "s3l_compact", "cached",   "closed", 2, 16, 1536, False, True,  False),
        ("C_mf_cc",   "split_4_4",  "s3l_compact", "cached",   "closed", 4, 16, 1536, False, True,  False),
        ("C_mf_cc",   "split_4_4",  "s3l_compact", "synflood", "closed", 4, 16, 1536, False, True,  False),
        ("C_mf_cc",   "split_8_4",  "s3l_compact", "cached",   "closed", 4, 16, 1536, False, True,  False),
        ("C_mf_cc",   "split_8_4",  "s3l_compact", "cached",   "closed", 4, 24, 1536, False, True,  False),
    ]

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "main", "restore"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--duration-ms", type=int, default=1500)
    ap.add_argument("--only-part", type=str, default="")
    args = ap.parse_args()

    h = Harness()
    try:
        if args.stage == "restore":
            out = restore_card(h)
            print("=== RESTORE OUTPUT ===\n" + out, flush=True)
            e0 = read_edac()
            print("Waiting 22 s for EDAC zero-delta audit...", flush=True)
            time.sleep(22)
            e1 = read_edac()
            eq = (e0 == e1)
            env_pre_path = LOG_DIR / "env_pre.json"
            pre_eq = None
            if env_pre_path.exists():
                pre = json.loads(env_pre_path.read_text()).get("edac")
                pre_eq = (pre == e0 == e1)
            audit = {"t0": e0, "t1": e1, "equal": eq, "equal_to_env_pre": pre_eq, "restore_out": out}
            (LOG_DIR / "restore_audit.json").write_text(json.dumps(audit, indent=2))
            print(f"EDAC equal (t0==t1): {eq} | equal_to_env_pre: {pre_eq}", flush=True)
            if not eq or (pre_eq is False):
                sys.exit(2)
            return

        if not (LOG_DIR / "env_pre.json").exists():
            env = {
                "ts": time.time(),
                "edac": read_edac(),
                "host_kernel": sh(["uname", "-r"]).stdout.strip(),
                "card_kernel": ssh_card("uname -r").stdout.strip(),
                "merc_kernel": sh(MERC_SSH + ["uname -r"]).stdout.strip(),
                "merc_cap": sh(MERC_SSH + [f"getcap {MERC_BIN}"]).stdout.strip(),
            }
            (LOG_DIR / "env_pre.json").write_text(json.dumps(env, indent=2))

        if args.stage == "stage0":
            cases = stage0_cases()
            if args.only_part:
                cases = [c for c in cases if c[0].startswith(args.only_part)]
            out_path = LOG_DIR / "stage0_gate.json"
            s0_recs = json.loads(out_path.read_text()) if out_path.exists() else []
            done_keys = {
                (r["topo"], r["profile"], r["workload"], r["drive_mode"], r["host_cores"],
                 r["threads"], r["window"], r.get("single_flow", False), r.get("cqe_compress", False), r.get("wc_sink", False))
                for r in s0_recs if not check_clean(r)
            }
            for idx, (part, topo, prof, wl, dm, hc, thr, win, sf, cc, wcs) in enumerate(cases):
                key = (topo, prof, wl, dm, hc, thr, win, sf, cc, wcs)
                if key in done_keys:
                    continue
                for attempt in range(8):
                    dur = 1000 if win == 1 else 1300
                    warm = 300 if win == 1 else 450
                    rec = h.run_one(
                        topo, prof, wl, dm, hc, thr, win, 0.0, warm, dur,
                        2830 + idx * 17 + attempt, 0,
                        single_flow=sf, cqe_compress=cc, wc_sink=wcs
                    )
                    rec["part"] = part
                    errs = check_clean(rec)
                    status = "PASS" if not errs else f"FAIL({','.join(errs)})"
                    print(f"[S0 {idx+1:2d}/{len(cases)} {part:9s}] {status} | {fmt_summary(rec)}", flush=True)
                    if not errs:
                        s0_recs.append(rec)
                        out_path.write_text(json.dumps(s0_recs, indent=2))
                        done_keys.add(key)
                        break
                    if attempt == 7:
                        s0_recs.append(rec)
                        out_path.write_text(json.dumps(s0_recs, indent=2))
                        raise RuntimeError(f"Stage 0 failed permanently on {key}: {errs}")
                    time.sleep(0.3)
            print(f"Stage 0 PASSED ({len(cases)}/{len(cases)} clean)!", flush=True)
            return

        if args.stage == "main":
            # Compact n=3 interleaved Main Campaign (all Stage-0 validated single-var steps + S4 + Group M)
            main_cases = [
                # Group A: Pure 1-core RX-only + WC-sink ablation (isolates CQE/NPA/pipeline/pool vs PEM0 WC)
                ("A1_rxonly", "rx1", "s0_dpdk",     "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A1_rxonly", "rx1", "s1_raw",      "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A1_rxonly", "rx1", "s2d_1line",   "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A1_rxonly", "rx1", "s2l_1line",   "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A1_rxonly", "rx1", "s3d_pipe",    "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A1_rxonly", "rx1", "s3l_pipe",    "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A1_rxonly", "rx1", "s3d_compact", "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A1_rxonly", "rx1", "s3l_compact", "cached", "txonly", 0, 16, 1024, True, False, False),
                ("A2_wcsink", "rx1", "s0_dpdk",     "cached", "txonly", 1, 16, 1024, True, False, True),
                ("A2_wcsink", "rx1", "s3d_compact", "cached", "txonly", 1, 16, 1024, True, False, True),
                ("A2_wcsink", "rx1", "s3l_compact", "cached", "txonly", 1, 16, 1024, True, False, True),
                # Group B: Real E2E Strictly In-Order Single-Flow (`split_1_1`, ooo==0) ablation ladder + W=1
                ("B1_e2e_sf", "split_1_1", "s0_dpdk",     "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s1_raw",      "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s2d_1line",   "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s2l_1line",   "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s3d_pipe",    "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s3l_pipe",    "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s3d_compact", "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s3l_compact", "cached", "closed", 1, 8, 1024, True, False, False),
                ("B1_e2e_sf", "split_1_1", "s3l_b128",    "cached", "closed", 1, 8, 1024, True, False, False),
                ("B2_w1",     "split_1_1", "s0_dpdk",     "cached", "closed", 1, 1,    1, True, False, False),
                ("B2_w1",     "split_1_1", "s3d_compact", "cached", "closed", 1, 1,    1, True, False, False),
                ("B2_w1",     "split_1_1", "s3l_compact", "cached", "closed", 1, 1,    1, True, False, False),
                # Group C: S4 Strictly In-Order Single-Flow Pipeline (`1 Disp + W Workers`, ooo==0) + W=1
                ("C_s4_sf",   "split_1d2w_1", "s3d_compact", "cached", "closed", 1, 16, 1024, True, False, False),
                ("C_s4_sf",   "split_1d2w_1", "s3l_compact", "cached", "closed", 1, 16, 1024, True, False, False),
                ("C_s4_sf",   "split_1d3w_1", "s3l_compact", "cached", "closed", 1, 16, 1024, True, False, False),
                ("C_s4_w1",   "split_1d2w_1", "s3d_compact", "cached", "closed", 1,  1,    1, True, False, False),
                ("C_s4_w1",   "split_1d2w_1", "s3l_compact", "cached", "closed", 1,  1,    1, True, False, False),
                # Group M: Multiflow RX Core Reduction (2/4/8 fast RX vs MRV-282 16 RX) + CX-5 CQE compression A/B
                ("M_mf",      "split_2_4", "s3l_compact", "cached",   "closed", 2, 16, 1536, False, False, False),
                ("M_mf",      "split_4_4", "s3l_compact", "cached",   "closed", 1, 16, 1024, False, False, False),
                ("M_mf",      "split_4_4", "s3l_compact", "cached",   "closed", 2, 16, 1536, False, False, False),
                ("M_mf",      "split_4_4", "s3l_compact", "cached",   "closed", 4, 16, 1536, False, False, False),
                ("M_mf",      "split_4_4", "s3l_compact", "synflood", "closed", 4, 16, 1536, False, False, False),
                ("M_mf",      "split_8_4", "s3l_compact", "cached",   "closed", 4, 16, 1536, False, False, False),
                ("M_mf_cc",   "split_4_4", "s3l_compact", "cached",   "closed", 4, 16, 1536, False, True,  False),
                ("M_mf_cc",   "split_4_4", "s3l_compact", "cached",   "closed", 4, 16, 3072, False, True,  False),
                ("M_mf_cc",   "split_4_4", "s3l_compact", "synflood", "closed", 4, 16, 3072, False, True,  False),
                ("M_mf_cc",   "split_8_4", "s3l_compact", "cached",   "closed", 4, 16, 3072, False, True,  False),
                ("M_mf_cc",   "split_8_4", "s3l_compact", "synflood", "closed", 4, 16, 3072, False, True,  False),
            ]
            runs_path = LOG_DIR / "runs.jsonl"
            done_keys = set()
            if runs_path.exists():
                for ln in runs_path.read_text().splitlines():
                    if not ln.strip(): continue
                    r = json.loads(ln)
                    if not check_clean(r):
                        done_keys.add((
                            r["topo"], r["profile"], r["workload"], r["drive_mode"], r["host_cores"],
                            r["threads"], r["window"], r.get("single_flow", False),
                            r.get("cqe_compress", False), r.get("wc_sink", False), r["rep"]
                        ))
            total_target = len(main_cases) * args.reps
            done_cnt = len(done_keys)
            print(f"Main campaign: {len(main_cases)} configs x {args.reps} reps = {total_target} runs (already done: {done_cnt})", flush=True)
            for rep in range(args.reps):
                order = list(enumerate(main_cases))
                if rep % 2 == 1:
                    order.reverse()
                for idx, (grp, topo, prof, wl, dm, hc, thr, win, sf, cc, wcs) in order:
                    key = (topo, prof, wl, dm, hc, thr, win, sf, cc, wcs, rep)
                    if key in done_keys:
                        continue
                    for attempt in range(16):
                        dur = 1100 if win == 1 else args.duration_ms
                        warm = 350 if win == 1 else 450
                        rec = h.run_one(
                            topo, prof, wl, dm, hc, thr, win, 0.0, warm, dur,
                            28300 + rep * 1000 + idx * 19 + attempt, rep,
                            single_flow=sf, cqe_compress=cc, wc_sink=wcs
                        )
                        rec["group"] = grp
                        errs = check_clean(rec)
                        status = "PASS" if not errs else f"FAIL({','.join(errs)})"
                        print(f"[M r={rep} {done_cnt+1:3d}/{total_target}] {status} | {fmt_summary(rec)}", flush=True)
                        if not errs:
                            with open(runs_path, "a") as rf:
                                rf.write(json.dumps(rec) + "\n")
                            done_keys.add(key)
                            done_cnt += 1
                            break
                        if attempt == 15:
                            raise RuntimeError(f"Main run failed permanently on {key}: {errs}")
                        time.sleep(0.3)
            print(f"Main campaign COMPLETE ({done_cnt}/{total_target} clean verified runs)!", flush=True)
            return
    finally:
        h.stop_card()

if __name__ == "__main__":
    main()
