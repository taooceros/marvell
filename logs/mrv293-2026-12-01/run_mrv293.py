#!/usr/bin/python3
"""MRV-293 Dual-Host 100GbE Experiment Driver:
Enable ConnectX-5 Direct Verbs eMPW (MLX5_OPCODE_ENHANCED_MPSW = 0x29) on `mercury`
to break the 96.9 Mpps H2D PCIe Gen3 x16 wall (128 B/pkt -> 68.3–68.6 B/pkt) and
verify the CN106 NIX0 single-port 100.00 Mpps silicon ceiling end-to-end.
"""
import argparse, ctypes, json, os, pathlib, socket, statistics, struct, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell")
LOG_DIR = REPO / "logs" / "mrv293-2026-12-01"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_BIN = str(REPO / "testbed/target/release/mrv284_host")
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
    specs = {
        "split_4_4":  ("4-11", 4, 4, "rx:4,5,6,7;tx:8,9,10,11"),
        "split_8_4":  ("4-15", 8, 4, "rx:4,5,6,7,8,9,10,11;tx:12,13,14,15"),
    }
    return specs[topo]

CARD_PROFILES = {
    "s3l_compact": ("s2l1line-ldadda", True, True, 64),
    "s3d_compact": ("s2d1line-direct", True, True, 64),
}

class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m293.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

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
        sh(["pkill", "-x", "mrv284_host"], check=False)
        time.sleep(0.15)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m293 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m293 2>/dev/null || true; "
            "pkill -x mrv283_card 2>/dev/null || true; "
            "sleep 0.2; rm -f /dev/hugepages/m293*",
            check=False,
        )
        self.card_key = None

    def ensure(self, topo, card_profile, opt_level, host_cores, dst_ip_only=False, pipe_emit=True, nb_backends=1000):
        lcores, n_rx_q, n_tx, _ = topo_spec(topo)
        rx_engine, rx_pipe, compact_pool, rx_batch = CARD_PROFILES[card_profile]
        c_key = (topo, card_profile)
        h_key = (topo, card_profile, opt_level, host_cores, dst_ip_only, pipe_emit, nb_backends)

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
                "--mode direct",
                f"--rx-engine {rx_engine}",
                f"--rx-batch {rx_batch}",
                "--bar4-mode nc",
                "--dyn-max 64",
                "--bar4-backoff-ns 2000",
                "--adaptive-backoff",
                f"--split-rx {n_rx_q}",
            ]
            if rx_pipe:
                flags.append("--rx-pipe")
            if compact_pool:
                flags.append("--compact-pool")
            cmd = f"{CARD_BIN} -l {lcores} -a {ETH_DEV} --file-prefix=m293 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m293_card.log; '
                f'tmux new-session -d -s m293 "{cmd} > /tmp/m293_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV283_CARD ready" /tmp/m293_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV283_CARD ready" /tmp/m293_card.log || (cat /tmp/m293_card.log; exit 1)'
            )
            time.sleep(1.2)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            cmd = [
                HOST_BIN, "-l", "40", "-a", "0000:99:02.0",
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m293h", "--",
                "--pmu", "true",
                "--opt-level", opt_level,
                "--host-cores", str(host_cores),
                "--nb-backends", str(nb_backends),
            ]
            if dst_ip_only:
                cmd.append("--dst-ip-only")
            if not pipe_emit:
                cmd.append("--no-pipe-emit")
            log_path = pathlib.Path("/tmp/m293_host.log")
            with open(log_path, "w") as logf:
                self.host_proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 20.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if "MRV284_HOST READY" in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            if host_cores > 1:
                time.sleep(1.3)
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS")
            self.host_key = h_key

    def run_txonly(self, threads, warmup_ms, duration_ms, seed, rep, empw=False, empw_max_pkts=14, max_tx_batch=28):
        empw_flag = f" --empw --empw-max-pkts {empw_max_pkts}" if empw else ""
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --cpu 4 --threads {threads} --card-queues 16 "
            f"--mode txonly --workload cached --max-tx-batch {max_tx_batch} "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed}{empw_flag}"
        )
        r = sh(MERC_SSH + [mcmd], check=False, timeout=30)
        client_json = None
        for ln in r.stdout.splitlines():
            ln = ln.strip()
            if "CLIENT_JSON " in ln:
                ln = ln.split("CLIENT_JSON ", 1)[1].strip()
            if ln.startswith("{") and ln.endswith("}"):
                client_json = json.loads(ln)
        if client_json is None:
            raise RuntimeError(f"txonly no json rc={r.returncode}:\n{r.stdout}\n{r.stderr}")
        client_json["rc"] = r.returncode
        return {
            "ts": time.time(), "kind": "txonly", "empw": empw, "empw_max_pkts": empw_max_pkts,
            "max_tx_batch": max_tx_batch, "threads": threads, "rep": rep,
            "eff_mrps": round(client_json["achieved_mrps"], 4), "client": client_json,
        }

    def run_one(
        self, topo, card_profile, opt_level, workload, host_cores, threads, window,
        warmup_ms, duration_ms, seed, rep,
        dst_ip_only=False, pipe_emit=True, cqe_compress=True,
        empw=False, empw_max_pkts=14, max_tx_batch=28, nb_backends=1000
    ):
        self.ensure(topo, card_profile, opt_level, host_cores,
                    dst_ip_only=dst_ip_only, pipe_emit=pipe_emit, nb_backends=nb_backends)
        _, n_rx_q, n_tx, pmu_spec = topo_spec(topo)

        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")

        cc_flag = " --cqe-compress" if cqe_compress else ""
        dip_flag = " --dst-ip-only" if dst_ip_only else ""
        empw_flag = f" --empw --empw-max-pkts {empw_max_pkts}" if empw else ""
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --cpu 4 --threads {threads} --card-queues {n_rx_q} "
            f"--nb-backends {nb_backends} --mode closed --workload {workload} "
            f"--window {window} --max-tx-batch {max_tx_batch} --rate-krps 0.000 "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset"
            f"{cc_flag}{dip_flag}{empw_flag}"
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

        merc_crc0, merc_disc0 = [
            int(x) for x in sh(
                MERC_SSH + [
                    "ethtool -S ens6f1np1 | awk '/rx_crc_errors_phy:/ {c=$2} /rx_discards_phy:/ {d=$2} END {print c+0, d+0}'"
                ]
            ).stdout.strip().split()
        ]
        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        pre_stats = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        pool_avail_pre = pre_stats.get("rx_pool_avail_now", 0)
        tad_s0 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        h_fds = {c: (open_host_ev(0, 0, c), open_host_ev(0, 9, c)) for c in range(40, 40 + host_cores)}
        h_s0 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        p.stdin.write("GO\n")
        p.stdin.flush()

        time.sleep(0.25)
        pmu_dur = max(0.5, (duration_ms / 1000.0) - 0.55)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"taskset -c 0,1,2,3 python3 /tmp/card_core_pmu_m293.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        out, err = p.communicate(timeout=45)

        h_s1 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        tad_s1 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        host_json = json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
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

        tad_delta, tad_min_pct = {}, 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        eff_mrps = client_json["achieved_mrps"]
        rpcs_core_win = eff_mrps * 1e6 * card_core_pmu.get("dt_s", pmu_dur)
        ev_keys = ("cycles", "inst", "l1d_refill", "l2d_inval_58", "l1d_tlb_refill", "dtlb_walk", "stall_backend")
        card_core_per_rpc = {
            k: round(card_core_pmu.get("total", {}).get(k, 0) / max(rpcs_core_win, 1), 3) for k in ev_keys
        }
        card_group_per_rpc = {
            gn: {k: round(gd.get(k, 0) / max(rpcs_core_win, 1), 3) for k in ev_keys}
            for gn, gd in card_core_pmu.get("groups", {}).items()
        }

        host_per_cpu, tot_host_cyc, min_host_ghz, host_pmu_min_pct = {}, 0, 99.0, 100.0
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

        hpmu = host_json.get("pmu") or {}
        host_pmu_min_pct = min(host_pmu_min_pct, hpmu.get("min_running_pct", 0.0))
        host_busy_pct = round(
            host_json.get("busy_ns_per_req", 0.0) * eff_mrps * 0.1 / max(host_cores, 1),
            2,
        )

        return {
            "ts": time.time(), "kind": "e2e", "topo": topo, "card_profile": card_profile,
            "opt_level": opt_level, "dst_ip_only": dst_ip_only, "pipe_emit": pipe_emit,
            "cqe_compress": cqe_compress, "empw": empw, "empw_max_pkts": empw_max_pkts,
            "max_tx_batch": max_tx_batch, "workload": workload,
            "n_rx_q": n_rx_q, "n_tx": n_tx, "nb_backends": nb_backends,
            "host_cores": host_cores, "threads": threads, "window": window,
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
    if rec.get("kind") == "txonly":
        c = rec["client"]
        errs = []
        if c.get("rc", 0) != 0: errs.append(f"client.rc={c.get('rc')}")
        for fld in ("send_err", "send_cq_errs"):
            if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
        return errs

    c, h, k = rec["client"], rec["host"], rec["card"]
    errs = []
    if c.get("rc", 0) != 0: errs.append(f"client.rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"phy.rx_crc_err={c.get('merc_rx_crc_err_delta')}")
    if c.get("merc_rx_discards_delta", 0) != 0: errs.append(f"phy.rx_discards={c.get('merc_rx_discards_delta')}")
    for fld in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err", "send_cq_errs"):
        if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
    for fld in ("bad", "torn", "tx_drops", "minor_pf", "major_pf"):
        if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
    if c.get("done", 0) >= 1000:
        if rec["workload"] == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
            errs.append(f"cached.hit_pct={h.get('flow_hit_pct')}")
        if rec["workload"] == "synflood" and h.get("flow_miss_pct", 0.0) < 99.5:
            errs.append(f"synflood.miss_pct={h.get('flow_miss_pct')}")
    for fld in ("bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err", "eth_imissed", "eth_ierrors"):
        if k.get(fld, 0) != 0: errs.append(f"card.{fld}={k.get(fld)}")
    if abs(k.get("rx_pool_run_delta", 0)) > 64:
        errs.append(f"npa.run_delta={k.get('rx_pool_run_delta')}")
    if rec.get("host_min_ghz", 0) < 3.85:
        errs.append(f"host_min_ghz={rec.get('host_min_ghz')}")
    if (rec.get("card_tad_min_pct", 0) < 99.9 or
        rec.get("card_core_pmu", {}).get("min_pct", 0) < 99.9 or
        rec.get("host_pmu_min_pct", 0) < 99.9):
        errs.append(
            f"pmu_pct={rec.get('card_tad_min_pct')}/{rec.get('card_core_pmu',{}).get('min_pct')}/{rec.get('host_pmu_min_pct')}"
        )
    return errs

def fmt_summary(rec):
    c = rec["client"]
    if rec.get("kind") == "txonly":
        return (
            f"TXONLY eMPW={int(rec['empw'])} maxP={rec['empw_max_pkts']:2d} B={rec['max_tx_batch']:2d} r={rec['rep']} | "
            f"{rec['eff_mrps']:6.2f} Mpps ({c.get('wire_rx_gbps',0):6.2f} Gbps) | "
            f"pkts/wqe={c.get('empw_pkts_per_wqe',0):5.2f} h2d={c.get('empw_h2d_bytes_per_pkt',0):5.2f} B/pkt"
        )
    h = rec["host"]
    hp = h.get("pmu") or {}
    flags = []
    if rec.get("dst_ip_only"): flags.append("ip")
    flags.append(f"CC={int(bool(c.get('cqe_compress_active')))}")
    flags.append(f"E={int(bool(c.get('empw_active')))}({rec['empw_max_pkts']})" if rec["empw"] else "E=0")
    fstr = ",".join(flags)
    return (
        f"{rec['label']:18s} {rec['opt_level']:3s} {rec['workload']:8s} H={rec['host_cores']} W={rec['window']:4d} "
        f"[{fstr:13s}] r={rec['rep']} | "
        f"{rec['eff_mrps']:6.2f} Mpps | p50={c.get('p50_us',0):5.2f} p99={c.get('p99_us',0):5.2f} | "
        f"p/w={c.get('empw_pkts_per_wqe',0):4.1f} h2d={c.get('empw_h2d_bytes_per_pkt',0):5.1f}B | "
        f"hB={h.get('busy_ns_per_req',0):5.2f}ns H%={rec['host_busy_pct']:5.1f} ghz={rec['host_min_ghz']:5.3f}"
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
    # (label, kind, topo, card_profile, opt_level, workload, host_cores, threads, window, dst_ip_only, cqe_compress, empw, empw_max_pkts, max_tx_batch)
    return [
        ("A_txonly_e0",     "txonly", None,        None,          None, None,       0, 16,    0, False, False, False, 14, 28),
        ("A_txonly_e14",    "txonly", None,        None,          None, None,       0, 16,    0, False, False, True,  14, 28),
        ("A_txonly_e15",    "txonly", None,        None,          None, None,       0, 16,    0, False, False, True,  15, 30),
        ("B_h1_c_e0",       "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, False, True,  False, 14, 28),
        ("B_h1_c_e14",      "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, False, True,  True,  14, 28),
        ("B_h1_c_e15",      "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, False, True,  True,  15, 30),
        ("B_h1_ip_e0",      "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, True,  True,  False, 14, 28),
        ("B_h1_ip_e14",     "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, True,  True,  True,  14, 28),
        ("B_h1_syn_e0",     "e2e",    "split_8_4", "s3l_compact", "h2", "synflood", 1, 16, 3072, False, True,  False, 14, 28),
        ("B_h1_syn_e14",    "e2e",    "split_8_4", "s3l_compact", "h2", "synflood", 1, 16, 3072, False, True,  True,  14, 28),
        ("B_h1_h3c_e14",    "e2e",    "split_8_4", "s3l_compact", "h3", "cached",   1, 16, 3072, False, True,  True,  14, 28),
        ("B_h1_h3s_e14",    "e2e",    "split_8_4", "s3l_compact", "h3", "synflood", 1, 16, 3072, False, True,  True,  14, 28),
        ("C_h2_c_e0",       "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   2, 16, 3072, False, True,  False, 14, 28),
        ("C_h2_c_e14_w3k",  "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   2, 16, 3072, False, True,  True,  14, 28),
        ("C_h2_c_e15_w3k",  "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   2, 16, 3072, False, True,  True,  15, 30),
        ("C_h2_c_e14_w2k",  "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   2, 16, 2048, False, True,  True,  14, 28),
        ("C_h2_syn_e0",     "e2e",    "split_8_4", "s3l_compact", "h2", "synflood", 2, 16, 3072, False, True,  False, 14, 28),
        ("C_h2_syn_e14",    "e2e",    "split_8_4", "s3l_compact", "h2", "synflood", 2, 16, 3072, False, True,  True,  14, 28),
        ("D_w1_e0",         "e2e",    "split_4_4", "s3d_compact", "h2", "cached",   1,  1,    1, False, False, False, 14, 28),
        ("D_w1_e14",        "e2e",    "split_4_4", "s3d_compact", "h2", "cached",   1,  1,    1, False, False, True,  14, 28),
    ]

def main_cases():
    return [
        # Group A: Mercury pure TX ceiling (eMPW=0 vs eMPW=1 max_pkts=14/15)
        ("A_txonly_e0",     "txonly", None,        None,          None, None,       0, 16,    0, False, False, False, 14, 28),
        ("A_txonly_e14",    "txonly", None,        None,          None, None,       0, 16,    0, False, False, True,  14, 28),
        ("A_txonly_e15",    "txonly", None,        None,          None, None,       0, 16,    0, False, False, True,  15, 30),
        # Group B: Single-host-core H=1 Maglev (eMPW=0 vs eMPW=1) on split_8_4, CC=1, W=3072
        ("B_h1_c_e0",       "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, False, True,  False, 14, 28),
        ("B_h1_c_e14",      "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, False, True,  True,  14, 28),
        ("B_h1_c_e15",      "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, False, True,  True,  15, 30),
        ("B_h1_ip_e0",      "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, True,  True,  False, 14, 28),
        ("B_h1_ip_e14",     "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   1, 16, 3072, True,  True,  True,  14, 28),
        ("B_h1_syn_e0",     "e2e",    "split_8_4", "s3l_compact", "h2", "synflood", 1, 16, 3072, False, True,  False, 14, 28),
        ("B_h1_syn_e14",    "e2e",    "split_8_4", "s3l_compact", "h2", "synflood", 1, 16, 3072, False, True,  True,  14, 28),
        # Group C: Dual-host-core H=2 control on split_8_4, CC=1, W=3072
        ("C_h2_c_e0",       "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   2, 16, 3072, False, True,  False, 14, 28),
        ("C_h2_c_e14",      "e2e",    "split_8_4", "s3l_compact", "h2", "cached",   2, 16, 3072, False, True,  True,  14, 28),
        # Group D: W=1 empty-load latency regression check (split_4_4 s3d_compact, CC=0)
        ("D_w1_e0",         "e2e",    "split_4_4", "s3d_compact", "h2", "cached",   1,  1,    1, False, False, False, 14, 28),
        ("D_w1_e14",        "e2e",    "split_4_4", "s3d_compact", "h2", "cached",   1,  1,    1, False, False, True,  14, 28),
    ]

def run_suite(cases, reps, out_path, warmup_ms=450, duration_ms=1500, do_restore=False):
    h = Harness()
    edac_pre = read_edac()
    (LOG_DIR / "env_pre.json").write_text(json.dumps({"ts": time.time(), "edac": edac_pre}, indent=2))
    all_recs = []
    try:
        for rep in range(reps):
            print(f"\n=== Rep {rep + 1}/{reps} ({len(cases)} configs) ===", flush=True)
            for idx, spec in enumerate(cases):
                (label, kind, topo, card_profile, opt_level, workload,
                 host_cores, threads, window, dst_ip_only, cqe_compress,
                 empw, empw_max_pkts, max_tx_batch) = spec
                seed = 29300 + rep * 100 + idx
                rec = None
                for attempt in range(8):
                    if kind == "txonly":
                        if h.card_key is not None:
                            h.stop_card()
                        rec = h.run_txonly(threads, 250, 1000, seed + attempt * 7, rep,
                                           empw=empw, empw_max_pkts=empw_max_pkts, max_tx_batch=max_tx_batch)
                    else:
                        wm = 350 if window == 1 else warmup_ms
                        dm = 1100 if window == 1 else duration_ms
                        rec = h.run_one(
                            topo, card_profile, opt_level, workload, host_cores, threads, window,
                            wm, dm, seed + attempt * 7, rep,
                            dst_ip_only=dst_ip_only, cqe_compress=cqe_compress,
                            empw=empw, empw_max_pkts=empw_max_pkts, max_tx_batch=max_tx_batch,
                        )
                    rec["label"] = label
                    errs = check_clean(rec)
                    rec["clean_errs"] = errs
                    if not errs:
                        break
                    print(f"  [retry {attempt + 1}/2 {label}] errs={errs}", flush=True)
                    time.sleep(0.3)
                status = "OK" if not rec["clean_errs"] else f"FAIL({rec['clean_errs']})"
                print(f"  {fmt_summary(rec)}  [{status}]", flush=True)
                all_recs.append(rec)
                with open(out_path, "a") as f:
                    f.write(json.dumps(rec) + "\n")
    finally:
        if do_restore:
            print("\n=== Restoring CN106 + waiting 22s for EDAC ===", flush=True)
            rest_out = restore_card(h)
            time.sleep(22.0)
            edac_post = read_edac()
            audit = {"edac_pre": edac_pre, "edac_post": edac_post, "restore_out": rest_out}
            (LOG_DIR / "restore_audit.json").write_text(json.dumps(audit, indent=2))
            print("EDAC pre == post:", edac_pre == edac_post, flush=True)
        else:
            h.stop_card()

    return all_recs
def write_summary(recs):
    by_label = {}
    for r in recs:
        by_label.setdefault(r["label"], []).append(r)
    summary = {}
    for lbl, rs in by_label.items():
        mrps = [r["eff_mrps"] for r in rs]
        ent = {
            "n": len(rs),
            "clean": sum(1 for r in rs if not r["clean_errs"]),
            "mrps_med": round(statistics.median(mrps), 3),
            "mrps_min": round(min(mrps), 3),
            "mrps_max": round(max(mrps), 3),
            "empw": rs[0]["empw"],
            "empw_max_pkts": rs[0]["empw_max_pkts"],
            "pkts_per_wqe_med": round(statistics.median([r["client"].get("empw_pkts_per_wqe", 0.0) for r in rs]), 2),
            "h2d_bytes_per_pkt_med": round(statistics.median([r["client"].get("empw_h2d_bytes_per_pkt", 0.0) for r in rs]), 2),
        }
        if rs[0].get("kind") == "e2e":
            ent.update({
                "workload": rs[0]["workload"],
                "host_cores": rs[0]["host_cores"],
                "opt_level": rs[0]["opt_level"],
                "dst_ip_only": rs[0]["dst_ip_only"],
                "window": rs[0]["window"],
                "p50_us_med": round(statistics.median([r["client"]["p50_us"] for r in rs]), 2),
                "p99_us_med": round(statistics.median([r["client"]["p99_us"] for r in rs]), 2),
                "h_busy_ns_med": round(statistics.median([r["host"]["busy_ns_per_req"] for r in rs]), 2),
                "h_busy_pct_med": round(statistics.median([r["host_busy_pct"] for r in rs]), 1),
                "h_cyc_med": round(statistics.median([r["host_all_cores_cycles_per_req"] for r in rs]), 1),
                "h_inst_med": round(statistics.median([r["host"]["pmu"]["instr_per_req"] for r in rs]), 1),
                "h_sf_med": round(statistics.median([r["host"]["pmu"]["ld_blocks_sf_per_req"] for r in rs]), 3),
                "min_ghz": round(min(r["host_min_ghz"] for r in rs), 3),
            })
        summary[lbl] = ent
    (LOG_DIR / "summary.json").write_text(json.dumps(summary, indent=2))
    print("\n=== SUMMARY WRITTEN TO summary.json ===", flush=True)
    for lbl, ent in summary.items():
        print(f"  {lbl:18s}: {ent['mrps_med']:6.2f} [{ent['mrps_min']:6.2f}..{ent['mrps_max']:6.2f}] Mpps clean={ent['clean']}/{ent['n']}", flush=True)

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage0", action="store_true")
    ap.add_argument("--main", action="store_true")
    ap.add_argument("--topup", action="store_true")
    ap.add_argument("--restore", action="store_true")
    args = ap.parse_args()

    if args.stage0:
        out = LOG_DIR / "stage0.jsonl"
        if out.exists(): out.unlink()
        run_suite(stage0_cases(), reps=1, out_path=out, warmup_ms=350, duration_ms=1000, do_restore=args.restore)
    elif args.main:
        out = LOG_DIR / "runs.jsonl"
        if out.exists(): out.unlink()
        recs = run_suite(main_cases(), reps=3, out_path=out, warmup_ms=450, duration_ms=1500, do_restore=args.restore)
        write_summary(recs)
    elif args.topup:
        out = LOG_DIR / "runs.jsonl"
        existing = [json.loads(ln) for ln in out.read_text().splitlines() if ln.strip()]
        spec_map = {s[0]: s for s in main_cases()}
        h = Harness()
        edac_pre = read_edac()
        new_recs = []
        try:
            for i, rec in enumerate(existing):
                if not rec.get("clean_errs"):
                    new_recs.append(rec)
                    continue
                spec = spec_map[rec["label"]]
                (label, kind, topo, card_profile, opt_level, workload,
                 host_cores, threads, window, dst_ip_only, cqe_compress,
                 empw, empw_max_pkts, max_tx_batch) = spec
                rep = rec["rep"]
                seed = 29900 + rep * 100 + i
                got = None
                for attempt in range(10):
                    if kind == "txonly":
                        if h.card_key is not None:
                            h.stop_card()
                        got = h.run_txonly(threads, 250, 1000, seed + attempt * 7, rep,
                                           empw=empw, empw_max_pkts=empw_max_pkts, max_tx_batch=max_tx_batch)
                    else:
                        wm = 350 if window == 1 else 450
                        dm = 1100 if window == 1 else 1500
                        got = h.run_one(
                            topo, card_profile, opt_level, workload, host_cores, threads, window,
                            wm, dm, seed + attempt * 7, rep,
                            dst_ip_only=dst_ip_only, cqe_compress=cqe_compress,
                            empw=empw, empw_max_pkts=empw_max_pkts, max_tx_batch=max_tx_batch,
                        )
                    got["label"] = label
                    errs = check_clean(got)
                    got["clean_errs"] = errs
                    if not errs:
                        break
                    print(f"  [topup retry {attempt + 1} {label} r={rep}] errs={errs}", flush=True)
                    time.sleep(0.3)
                status = "OK" if not got["clean_errs"] else f"FAIL({got['clean_errs']})"
                print(f"  [topup] {fmt_summary(got)}  [{status}]", flush=True)
                new_recs.append(got)
        finally:
            if args.restore:
                print("\n=== Restoring CN106 + waiting 22s for EDAC ===", flush=True)
                rest_out = restore_card(h)
                time.sleep(22.0)
                edac_post = read_edac()
                audit = {"edac_pre": edac_pre, "edac_post": edac_post, "restore_out": rest_out}
                (LOG_DIR / "restore_audit.json").write_text(json.dumps(audit, indent=2))
                print("EDAC pre == post:", edac_pre == edac_post, flush=True)
            else:
                h.stop_card()
        with open(out, "w") as f:
            for r in new_recs:
                f.write(json.dumps(r) + "\n")
        write_summary(new_recs)

if __name__ == "__main__":
    main()
