#!/usr/bin/python3
"""MRV-279 Dual-Host 100GbE E2E Campaign Driver (Decoupled N_rx / H / N_tx):
  mercury (mlx5_2 100GbE, mrv279_{kv,mc}_client up to T=16) <-> CN106 <-> saturn (H up to 16).

Fixes MRV-278's 0.330 s post-client tail-window artifact by snapshotting Host PMU, Card TAD PMU,
Card STATS, and Host STATS IMMEDIATELY on client exit BEFORE waiting for core PMU or SSHing to
mercury for `ethtool -S`.

Measures:
  - Group 1 (strictly single-flow in-order): 1mixed vs split_1_1 (H=1) + RX bulk-free/prefetch ablation
  - Group 2 (1-TX & 2-TX full saturation): split_8_1 & split_8_2 (H=8, T=16, W=1024), KV get64/get256
  - Group 3 (upstream Memcached 1.6.45): split_8_1 (H=16 vs H=8, T=16, W=1024), MC get8
"""
import argparse, ctypes, json, os, pathlib, socket, struct, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv279")
LOG_DIR = REPO / "logs" / "mrv279-2026-11-29"
LOG_DIR.mkdir(parents=True, exist_ok=True)

KV_HOST_BIN = str(REPO / "testbed/target/release/mrv279_kv_host")
MC_HOST_BIN = str(REPO / "testbed/target/release/mrv279_mc_host")
KV_CARD_BIN = "/root/bench/mrv279_kv_card"
MC_CARD_BIN = "/root/bench/mrv279_mc_card"
KV_MERC_BIN = "/tmp/mrv279/mrv279_kv_client"
MC_MERC_BIN = "/tmp/mrv279/mrv279_mc_client"

ETH_DEV = "0002:02:00.0"
SDP_DEV = "0002:01:00.2"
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

def topo_spec(topo):
    specs = {
        "1mixed":    ("3",    0, 1, 1, "mixed:3"),
        "4mixed":    ("3-6",  0, 4, 4, "mixed:3,4,5,6"),
        "8mixed":    ("3-10", 0, 8, 8, "mixed:3,4,5,6,7,8,9,10"),
        "split_1_1": ("3-4",  1, 1, 1, "rx:3;tx:4"),
        "split_8_1": ("3-11", 8, 8, 1, "rx:3,4,5,6,7,8,9,10;tx:11"),
        "split_8_2": ("3-12", 8, 8, 2, "rx:3,4,5,6,7,8,9,10;tx:11,12"),
    }
    return specs[topo]

# (mode, bar4_mode, poll_mode, tx_backend, dyn_max, host_zc_mode, bk_ns, adaptive_bk)
POLICY_CFG = {
    "mrv275_sg2_u8": ("direct", "nc", "adapt-u4", "zc-sg2",     32, "sg2-u8", 0, False),
    "mrv275_sg2":    ("direct", "nc", "adapt-u4", "zc-sg2",     32, "sg2",    0, False),
    "mrv275_vec4":   ("direct", "nc", "adapt-u4", "zc-vec4",    64, "vec4",   0, False),
    "nc_mrv272":     ("direct", "nc", "adapt-u4", "lmt-hybrid", 16, "off",    0, False),
    "wb_lmt":        ("direct", "wb", "u1",       "lmt-hybrid", 16, "off",    0, False),
    "sdp_fair":      ("sdp",    "wb", "u1",       "mbuf",       16, "off",    0, False),
}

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

class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m279.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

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
        sh(["pkill", "-x", "mrv279_kv_host"], check=False)
        sh(["pkill", "-x", "mrv279_mc_host"], check=False)
        time.sleep(0.2)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m279 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m279 2>/dev/null || true; "
            "pkill -x mrv279_kv_card 2>/dev/null || true; "
            "pkill -x mrv279_mc_card 2>/dev/null || true; "
            "sleep 0.2; rm -f /dev/hugepages/m279*",
            check=False,
        )
        self.card_key = None

    def ensure(self, app, topo, policy, workload, host_cores, rx_opt=True, batch_mmio=True):
        lcores, split_rx, n_rx, n_tx, _ = topo_spec(topo)
        mode, bar4_mode, poll_mode, tx_backend, dyn_max, zc_mode, bk_ns, adapt_bk = POLICY_CFG[policy]
        prof_for_host = ("256" if workload == "get256" else "64") if app == "kv" else "8"
        c_key = (app, topo, mode, bar4_mode, poll_mode, tx_backend, dyn_max, bk_ns, adapt_bk, rx_opt)
        h_key = (app, topo, mode, host_cores, zc_mode, prof_for_host if zc_mode != "off" else "any",
                 batch_mmio if app == "mc" else False)

        if self.card_key != c_key:
            self.stop_card()
            ssh_card(
                "tmux kill-session -t refl 2>/dev/null || true; "
                "pkill -x reflector-rs 2>/dev/null || true; "
                "pkill -x inline_reflector 2>/dev/null || true; "
                "ip link set eth0 down 2>/dev/null || true; "
                f"drv=$(basename $(readlink -f /sys/bus/pci/devices/{ETH_DEV}/driver) 2>/dev/null || echo none); "
                f'if [ "$drv" != "vfio-pci" ]; then dpdk-devbind.py -b vfio-pci {ETH_DEV}; fi; '
                f"drv2=$(basename $(readlink -f /sys/bus/pci/devices/{SDP_DEV}/driver) 2>/dev/null || echo none); "
                f'if [ "$drv2" != "vfio-pci" ]; then dpdk-devbind.py -b vfio-pci {SDP_DEV}; fi; '
                "lsmod | grep -q '^pem_wc ' || insmod /root/bench/pem_wc.ko; "
                "lsmod | grep -q '^bar4_mair ' || insmod /root/bench/bar4_mair.ko enable_custom_mair=0"
            )
            card_bin = KV_CARD_BIN if app == "kv" else MC_CARD_BIN
            rx_opt_flag = "" if rx_opt else " --no-rx-opt"
            if mode == "sdp":
                ready_tok = "sdp ready"
                cmd = (f"{card_bin} -l {lcores} -a {ETH_DEV} -a {SDP_DEV} --file-prefix=m279 -- "
                       f"--mode sdp --rx-mode cqe-direct-safe --tx-backend mbuf{rx_opt_flag}")
            else:
                ready_tok = "direct ready"
                split_flag = f" --split-rx {split_rx}" if split_rx > 0 else ""
                dma_extra = " --dma-threshold 1024" if app == "kv" else ""
                bk_flag = f" --bar4-backoff-ns {bk_ns}" + (" --adaptive-backoff" if adapt_bk else "") if bk_ns > 0 else ""
                cmd = (
                    f"{card_bin} -l {lcores} -a {ETH_DEV} --file-prefix=m279 -- "
                    f"--mode direct --rx-mode cqe-direct-safe --no-dma{dma_extra}{split_flag} "
                    f"--bar4-mode {bar4_mode} --poll-mode {poll_mode} "
                    f"--tx-backend {tx_backend} --dyn-max {dyn_max}{bk_flag}{rx_opt_flag}"
                )
            ssh_card(
                f'rm -f /tmp/m279_card.log; '
                f'tmux new-session -d -s m279 "{cmd} > /tmp/m279_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "{ready_tok}" /tmp/m279_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "{ready_tok}" /tmp/m279_card.log || (cat /tmp/m279_card.log; exit 1)'
            )
            time.sleep(2.0)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            host_bin = KV_HOST_BIN if app == "kv" else MC_HOST_BIN
            ready_tok = "MRV195_HOST READY" if app == "kv" else "MRV206_HOST READY"
            if mode == "sdp":
                devarg = f"0000:99:02.0,rx_poll_mem=1,rx_poll_tail_off=48,ism_enable=1,allow_small_oq=1,max_rings={n_rx}"
                extra = [
                    "--mode", "sdp", "--sdp-queues", str(n_rx), "--sdp-rx-desc", "1024",
                    "--sdp-tx-desc", "2048", "--sdp-compact-pool", "true", "--sdp-zero-copy", "true",
                    "--host-cores", str(host_cores),
                ]
            else:
                devarg = "0000:99:02.0"
                extra = ["--mode", "direct", "--tx-pool-slots", "1024", "--host-cores", str(host_cores),
                         "--zc-mode", zc_mode]
                if app == "kv":
                    extra += ["--dma-threshold", "1024"]
                elif not batch_mmio:
                    extra += ["--no-batch-mmio"]
            prof_args = ["--kv-profile", prof_for_host] if app == "kv" else ["--mc-profile", prof_for_host]
            cmd = [
                host_bin, "-l", "40", "-a", devarg,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m279h", "--",
            ] + prof_args + ["--pmu", "true"] + extra
            log_path = pathlib.Path("/tmp/m279_host.log")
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
                time.sleep(1.3)
            ctrl_port = 7531 if app == "kv" else 7541
            tcp_cmd("127.0.0.1", ctrl_port, "RESET")
            tcp_cmd("127.0.0.1", ctrl_port, "STATS")
            self.host_key = h_key

    def run_one(self, app, topo, policy, workload, host_cores, threads, window, warmup_ms, duration_ms, seed, rep, rx_opt=True, batch_mmio=True):
        self.ensure(app, topo, policy, workload, host_cores, rx_opt=rx_opt, batch_mmio=batch_mmio)
        _, split_rx, n_rx, n_tx, pmu_spec = topo_spec(topo)
        _, _, _, _, _, zc_mode, bk_ns, adapt_bk = POLICY_CFG[policy]
        ctrl_port = 7531 if app == "kv" else 7541
        sync_port = 7529 if app == "kv" else 7539

        prof = workload if (app == "kv" and workload in ("get64", "get256", "put64")) else "get8"
        tcp_cmd("127.0.0.1", ctrl_port, f"RESET {prof}")
        tcp_cmd("127.0.0.1", ctrl_port, "RESET_PEERS")
        tcp_cmd("10.10.0.2", sync_port, "RESET_PEERS")
        merc_crc0, merc_disc0 = [int(x) for x in sh(MERC_SSH + ["ethtool -S ens6f1np1 | awk '/rx_crc_errors_phy:/ {c=$2} /rx_discards_phy:/ {d=$2} END {print c+0, d+0}'"]).stdout.strip().split()]

        merc_bin = KV_MERC_BIN if app == "kv" else MC_MERC_BIN
        mcmd = (
            f"{merc_bin} --dev mlx5_2 --sgid 3 --cpu 4 --threads {threads} --card-queues {n_rx} "
            f"--mode closed --workload {workload} --key-dist uniform "
            f"--window {window} --rate-krps 0.000 "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset"
        )
        p = subprocess.Popen(
            MERC_SSH + [mcmd], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1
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

        tcp_cmd("127.0.0.1", ctrl_port, "RESET")
        tcp_cmd("10.10.0.2", sync_port, "RESET")
        tad_s0 = json.loads(tcp_cmd("10.10.0.2", sync_port, "PMU_SNAP"))
        h_fds = {c: (open_host_ev(0, 0, c), open_host_ev(0, 9, c)) for c in range(40, 40 + host_cores)}
        h_s0 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}

        p.stdin.write("GO\n")
        p.stdin.flush()

        time.sleep(0.25)
        pmu_dur = max(0.5, (duration_ms / 1000.0) - 0.55)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"python3 /tmp/card_core_pmu_m279.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        out, err = p.communicate(timeout=45)

        # CRITICAL MRV-279 FIX: Snapshot Host PMU + Card TAD PMU + Card STATS + Host STATS
        # IMMEDIATELY upon client exit BEFORE SSHing to mercury for ethtool -S!
        h_s1 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        tad_s1 = json.loads(tcp_cmd("10.10.0.2", sync_port, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", sync_port, "STATS"))
        host_json = json.loads(tcp_cmd("127.0.0.1", ctrl_port, "STATS"))
        for f0, f1 in h_fds.values():
            os.close(f0); os.close(f1)

        cp_out, cp_err = core_pmu_proc.communicate(timeout=15)
        merc_crc1, merc_disc1 = [int(x) for x in sh(MERC_SSH + ["ethtool -S ens6f1np1 | awk '/rx_crc_errors_phy:/ {c=$2} /rx_discards_phy:/ {d=$2} END {print c+0, d+0}'"]).stdout.strip().split()]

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

        tad_delta, tad_min_pct = {}, 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        rpcs_core_win = client_json["achieved_mrps"] * 1e6 * card_core_pmu.get("dt_s", pmu_dur)
        ev_keys = ("cycles", "inst", "l1d_refill", "l2d_inval_58", "l1d_tlb_refill", "dtlb_walk", "stall_backend")
        card_core_per_rpc = {k: round(card_core_pmu.get("total", {}).get(k, 0) / max(rpcs_core_win, 1), 3) for k in ev_keys}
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

        host_busy_pct = round(
            host_json.get("busy_ns_per_req", 0.0) * client_json.get("achieved_mrps", 0.0) * 0.1 / max(host_cores, 1),
            2,
        )

        return {
            "ts": time.time(), "app": app, "topo": topo, "split": split_rx > 0, "n_rx": n_rx, "n_tx": n_tx,
            "policy": policy, "zc_mode": zc_mode, "rx_opt": rx_opt,
            "bar4_backoff_ns": bk_ns, "adaptive_backoff": adapt_bk,
            "batch_mmio": batch_mmio if app == "mc" else False, "workload": workload,
            "host_cores": host_cores, "threads": threads, "window": window, "rep": rep,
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
    errs = []
    if c.get("rc", 0) != 0: errs.append(f"client.rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"phy.rx_crc_err={c.get('merc_rx_crc_err_delta')}")
    if c.get("merc_rx_discards_delta", 0) != 0: errs.append(f"phy.rx_discards={c.get('merc_rx_discards_delta')}")
    for fld in ("bad", "corrupt", "timeouts", "lost", "torn", "send_err", "proto_err", "val_err", "ooo"):
        if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
    for fld in ("bad", "torn", "tx_drops", "mc_errors", "minor_pf", "major_pf"):
        if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
    for fld in ("bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops", "sdp_tx_drops",
                "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf"):
        if k.get(fld, 0) != 0: errs.append(f"card.{fld}={k.get(fld)}")
    ghz_min_req = 3.85 if rec.get("host_cores", 1) <= 8 else 3.00
    if rec.get("host_min_ghz", 0) < ghz_min_req:
        errs.append(f"host_min_ghz={rec.get('host_min_ghz')}")
    if (rec.get("card_tad_min_pct", 0) < 99.9 or
        rec.get("card_core_pmu", {}).get("min_pct", 0) < 99.9 or
        rec.get("host_pmu_min_pct", 0) < 99.9):
        errs.append(f"pmu_pct={rec.get('card_tad_min_pct')}/{rec.get('card_core_pmu',{}).get('min_pct')}/{rec.get('host_pmu_min_pct')}")
    return errs

def fmt_summary(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    exl = rec["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(k.get("rpcs_out", 1), 1)
    b4e = k.get("bar4_empty_polls", 0) / max(k.get("rpcs_out", 1), 1)
    ro = "" if rec.get("rx_opt", True) else " noRxOpt"
    return (
        f"{rec['app']:2s} {rec['topo']:9s} {rec['policy']:13s}{ro} H={rec['host_cores']:2d} T={rec['threads']:2d} "
        f"{rec['workload']:6s} W={rec['window']:4d} r={rec['rep']} | "
        f"{c.get('achieved_mrps',0):6.2f} Mrps p50={c.get('tot_p50_us',0):5.2f} p99={c.get('tot_p99_us',0):5.2f} | "
        f"RX%={k.get('rx_busy_pct_avg',0):5.1f} H%={rec.get('host_busy_pct',0):5.1f} TX%={k.get('tx_busy_pct_avg',0):5.1f} | "
        f"K={k.get('avg_lmt_batch',0):4.1f} b4e={b4e:4.2f} exl={exl:4.2f} fcStl={k.get('fc_gate_stalls',0)} "
        f"dt={c.get('dt_s',0):.2f}/{k.get('wall_s',0):.2f} GHz={rec['host_min_ghz']:.2f}"
    )

def build_rep_cases(rep):
    # Tuple: (app, topo, policy, workload, host_cores, threads, window, rx_opt, batch_mmio)
    g1_pols_64 = ["mrv275_sg2_u8", "nc_mrv272", "wb_lmt"]
    g1_pols_256 = ["mrv275_sg2", "nc_mrv272", "wb_lmt"]
    g2_pols_64 = ["mrv275_sg2_u8", "mrv275_sg2", "nc_mrv272", "wb_lmt"]
    g2_pols_256 = ["mrv275_sg2", "nc_mrv272", "wb_lmt"]
    g3_pols = ["mrv275_sg2", "nc_mrv272", "wb_lmt"]
    if rep % 2 == 1:
        g1_pols_64 = list(reversed(g1_pols_64))
        g1_pols_256 = list(reversed(g1_pols_256))
        g2_pols_64 = list(reversed(g2_pols_64))
        g2_pols_256 = list(reversed(g2_pols_256))
        g3_pols = list(reversed(g3_pols))

    cases = []
    # Group 1: Strictly single-flow in-order (`1mixed` vs `split_1_1`, H=1).
    # Primary matrix uses T=4, W=512 so mercury client does not cap at ~8.2 Mrps while
    # the entire CN106 RX -> Host -> CN106 TX pipeline remains strictly single-queue FIFO.
    for topo in ("1mixed", "split_1_1"):
        for pol in g1_pols_64:
            cases.append(("kv", topo, pol, "get64",  1, 4, 512, True, True))
        for pol in g1_pols_256:
            cases.append(("kv", topo, pol, "get256", 1, 4, 512, True, True))
    # Single-variable RX optimization ablation (`noRxOpt` vs `rxOpt`) & T=1 client-cap reference
    cases.append(("kv", "1mixed",    "mrv275_sg2_u8", "get64",  1, 4, 512, False, True))
    cases.append(("kv", "split_1_1", "mrv275_sg2_u8", "get64",  1, 4, 512, False, True))
    cases.append(("kv", "split_1_1", "mrv275_sg2",    "get256", 1, 4, 512, False, True))
    cases.append(("kv", "1mixed",    "mrv275_sg2_u8", "get64",  1, 1, 512, True,  True))
    cases.append(("kv", "split_1_1", "mrv275_sg2_u8", "get64",  1, 1, 512, True,  True))
    cases.append(("kv", "1mixed",    "sdp_fair",      "get64",  1, 4, 512, True,  True))
    cases.append(("kv", "1mixed",    "sdp_fair",      "get256", 1, 4, 512, True,  True))
    # Group 1 W=1 latency
    for pol in ("mrv275_sg2_u8", "nc_mrv272", "wb_lmt"):
        cases.append(("kv", "split_1_1", pol, "get64", 1, 1, 1, True, True))
    cases.append(("kv", "1mixed",    "mrv275_sg2_u8", "get64",  1, 1, 1, True, True))
    cases.append(("kv", "1mixed",    "sdp_fair",      "get64",  1, 1, 1, True, True))
    cases.append(("kv", "split_1_1", "mrv275_sg2",    "get256", 1, 1, 1, True, True))
    cases.append(("kv", "split_1_1", "nc_mrv272",     "get256", 1, 1, 1, True, True))

    # Group 2: Dedicated 1-TX & 2-TX full saturation (`split_8_1` & `split_8_2`, H=8, T=16)
    # get64 uses W=1024; get256 uses W=512 so 326 B bursts never overflow mercury mlx5_2 ingress FIFO.
    for topo in ("split_8_1", "split_8_2"):
        for pol in g2_pols_64:
            cases.append(("kv", topo, pol, "get64",  8, 16, 1024, True, True))
        for pol in g2_pols_256:
            cases.append(("kv", topo, pol, "get256", 8, 16,  512, True, True))
    cases.append(("kv", "4mixed", "sdp_fair", "get64",  4, 16, 1024, True, True))
    cases.append(("kv", "4mixed", "sdp_fair", "get256", 4, 16,  512, True, True))

    # Group 3: Unmodified Upstream Memcached 1.6.45 (`split_8_1`, H=16 vs H=8, T=16, W=1024 + W=1)
    for hc in (16, 8):
        for pol in g3_pols:
            cases.append(("mc", "split_8_1", pol, "get8", hc, 16, 1024, True, True))
    cases.append(("mc", "4mixed",    "sdp_fair",   "get8", 4, 16, 1024, True, True))
    cases.append(("mc", "split_8_1", "mrv275_sg2", "get8", 1,  1,    1, True, True))
    cases.append(("mc", "split_8_1", "nc_mrv272",  "get8", 1,  1,    1, True, True))
    cases.append(("mc", "4mixed",    "sdp_fair",   "get8", 1,  1,    1, True, True))
    return cases

def restore_card(h):
    h.stop_card()
    out = ssh_card(
        f"{KV_CARD_BIN} -- --restore; "
        "rmmod bar4_mair 2>/dev/null || true; "
        "rmmod pem_wc 2>/dev/null || true; "
        f"dpdk-devbind.py -b rvu_nicpf {ETH_DEV}; "
        "sleep 1.0; ip link set eth0 up; ip addr replace 10.10.100.2/24 dev eth0 2>/dev/null || true; sleep 2.0; "
        "ethtool eth0 | grep -E 'Speed|Duplex|Link detected'; "
        "ping -c 3 -I eth0 10.10.100.1; "
        "tmux new-session -d -s refl '/root/bench/reflector-rs -l 3 -a 0002:01:00.2 --file-prefix=refl'; "
        "sleep 2.0; tmux capture-pane -t refl -p | tail -n 12"
    )
    return out.stdout

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "main", "restore"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--duration-ms", type=int, default=1600)
    args = ap.parse_args()

    h = Harness()
    if args.stage == "restore":
        rlog = restore_card(h)
        e0 = read_edac()
        time.sleep(22.0)
        e1 = read_edac()
        out = {"t0": e0, "t1": e1, "equal": e0 == e1, "restore_log": rlog}
        (LOG_DIR / "restore_audit.json").write_text(json.dumps(out, indent=2) + "\n")
        print(rlog)
        print(json.dumps({"equal": e0 == e1, "t0": e0, "t1": e1}, indent=2))
        sys.exit(0 if e0 == e1 else 1)

    if args.stage == "stage0":
        # (app, topo, policy, workload, hc, thr, win, rx_opt, bm, dur_ms)
        stage0_cases = [
            # Group 1: single-flow FIFO + RX optimization ablation + T=1 client-cap check + W=1
            ("kv", "1mixed",    "mrv275_sg2_u8", "get64",  1,  4,  512, False, True, 1200),
            ("kv", "1mixed",    "mrv275_sg2_u8", "get64",  1,  4,  512, True,  True, 1200),
            ("kv", "split_1_1", "mrv275_sg2_u8", "get64",  1,  4,  512, False, True, 1200),
            ("kv", "split_1_1", "mrv275_sg2_u8", "get64",  1,  4,  512, True,  True, 1200),
            ("kv", "split_1_1", "mrv275_sg2_u8", "get64",  1,  1,  512, True,  True, 1200),
            ("kv", "split_1_1", "mrv275_sg2",    "get256", 1,  4,  512, True,  True, 1200),
            ("kv", "split_1_1", "mrv275_sg2_u8", "get64",  1,  1,    1, True,  True, 1000),
            ("kv", "1mixed",    "sdp_fair",      "get64",  1,  4,  512, True,  True, 1000),
            # Group 2: 1-TX & 2-TX full saturation gate (H=8, T=16; get64 W=1024, get256 W=512)
            ("kv", "split_8_1", "mrv275_sg2_u8", "get64",  8, 16, 1024, True,  True, 1500),
            ("kv", "split_8_1", "wb_lmt",        "get64",  8, 16, 1024, True,  True, 1200),
            ("kv", "split_8_1", "nc_mrv272",     "get64",  8, 16, 1024, True,  True, 1200),
            ("kv", "split_8_2", "mrv275_sg2_u8", "get64",  8, 16, 1024, True,  True, 1500),
            ("kv", "split_8_1", "mrv275_sg2",    "get256", 8, 16,  512, True,  True, 1500),
            ("kv", "split_8_1", "nc_mrv272",     "get256", 8, 16,  512, True,  True, 1200),
            ("kv", "split_8_2", "mrv275_sg2",    "get256", 8, 16,  512, True,  True, 1500),
            # Group 3: Upstream Memcached 1.6.45 H=8 vs H=16 on split_8_1 (T=16, W=1024) + W=1
            ("mc", "split_8_1", "mrv275_sg2",    "get8",   8, 16, 1024, True,  True, 1200),
            ("mc", "split_8_1", "mrv275_sg2",    "get8",  16, 16, 1024, True,  True, 1500),
            ("mc", "split_8_1", "wb_lmt",        "get8",  16, 16, 1024, True,  True, 1200),
            ("mc", "split_8_1", "nc_mrv272",     "get8",  16, 16, 1024, True,  True, 1200),
            ("mc", "split_8_1", "mrv275_sg2",    "get8",   1,  1,    1, True,  True, 1000),
            ("mc", "4mixed",    "sdp_fair",      "get8",   4, 16, 1024, True,  True, 1000),
        ]
        results = []
        edac_pre = read_edac()
        (LOG_DIR / "env_pre.json").write_text(json.dumps({"ts": time.time(), "edac": edac_pre}, indent=2) + "\n")
        try:
            for idx, (app, topo, pol, wl, hc, thr, win, ro, bm, dur) in enumerate(stage0_cases):
                for attempt in range(4):
                    rec = h.run_one(app, topo, pol, wl, hc, thr, win, 400, dur, 27900 + idx + attempt * 11, 0, rx_opt=ro, batch_mmio=bm)
                    errs = check_clean(rec)
                    print(f"[STAGE0 a={attempt}] {fmt_summary(rec)} | errs={errs}", flush=True)
                    if not errs:
                        rec["errs"] = errs
                        results.append(rec)
                        break
                    if not any(e.startswith("phy.rx_crc_err") or e.startswith("host.minor_pf=") or e.startswith("host_min_ghz") for e in errs):
                        raise RuntimeError(f"STAGE0 NON-PHY FAILURE on {app}/{topo}/{pol}/{wl}: {errs}")
                else:
                    raise RuntimeError(f"STAGE0 FAILED 4 attempts on {app}/{topo}/{pol}/{wl}")
        finally:
            h.stop_card()
        (LOG_DIR / "stage0_bottleneck_gate.json").write_text(json.dumps(results, indent=2) + "\n")
        print(f"STAGE0 PASSED: {len(results)}/{len(stage0_cases)} wire bit-exact & bottleneck gated!", flush=True)
        return

    runs_path = LOG_DIR / "runs.jsonl"
    done_keys = set()
    if runs_path.exists():
        for ln in runs_path.read_text().splitlines():
            if ln.strip():
                r = json.loads(ln)
                done_keys.add((r["app"], r["topo"], r["policy"], r["workload"], r["host_cores"], r["threads"], r["window"], r.get("rx_opt", True), r["batch_mmio"], r["rep"]))

    edac_pre = read_edac()
    if not (LOG_DIR / "env_pre.json").exists():
        (LOG_DIR / "env_pre.json").write_text(json.dumps({"ts": time.time(), "edac": edac_pre}, indent=2) + "\n")
    try:
        for rep in range(args.reps):
            cases = build_rep_cases(rep)
            for idx, (app, topo, pol, wl, hc, thr, win, ro, bm) in enumerate(cases):
                key = (app, topo, pol, wl, hc, thr, win, ro, bm if app == "mc" else False, rep)
                if key in done_keys:
                    continue
                warmup_ms = 350 if win == 1 else 500
                dur_ms = 1200 if win == 1 else args.duration_ms
                seed = 279000 + rep * 1000 + idx
                last_errs = None
                for attempt in range(6):
                    rec = h.run_one(app, topo, pol, wl, hc, thr, win, warmup_ms, dur_ms, seed + attempt * 13, rep, rx_opt=ro, batch_mmio=bm)
                    errs = check_clean(rec)
                    if not errs:
                        with open(runs_path, "a") as f:
                            f.write(json.dumps(rec) + "\n")
                        done_keys.add(key)
                        print(f"[OK {len(done_keys):3d}] {fmt_summary(rec)}", flush=True)
                        break
                    last_errs = errs
                    print(f"[RETRY {attempt+1}] {fmt_summary(rec)} errs={errs}", flush=True)
                    if any(e.startswith("phy.rx_crc_err") for e in errs) and all(e.startswith("phy.rx_crc_err") or e.startswith("client.rc=2") or e.startswith("client.lost=") or e.startswith("host.minor_pf=") for e in errs):
                        continue
                    if all(e.startswith("host.minor_pf=") for e in errs):
                        continue
                    if any("host_min_ghz" in e for e in errs):
                        h.stop_host()
                    else:
                        h.stop_card()
                else:
                    raise RuntimeError(f"Failed 6 attempts on {key}: {last_errs}")
    finally:
        h.stop_card()

if __name__ == "__main__":
    main()
