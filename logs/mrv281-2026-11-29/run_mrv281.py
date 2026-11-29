#!/usr/bin/python3
"""MRV-281 Dual-Host 100GbE E2E Campaign Driver:
Faithful OSDI '23 Ensō §7.3.3 Unmodified Upstream MICA2 KV Store
(`github.com/efficient/mica2`, commit `d54007c`, `git diff == 0`).

`mercury` (mlx5_2 100GbE, /tmp/mrv281/mrv281_mica2_client, byte-for-byte wire value
verification across live 50% GET / 50% SET Uniform updates on 1,048,576 keys) <-> CN106 <-> `saturn`.

Measures:
  - Group 1 (Single-Core Efficiency): split_1_1 (H=1, T=4, W=512) + 1mixed baselines
    across tiny (8B+8B) & small (16B+64B).
  - Group 2a (Host-Core Scaling, Enso Fig. 16): H=1, 2, 4, 8 (split_8_1/2, T=16, W=1024)
    + equal-H=4 4mixed sdp_fair reference.
  - Group 2b/2c (Dedicated 1-TX & 2-TX Saturation): split_8_1 & split_8_2 (H=8, T=16, W=1024)
    across mrv275_sg2_u8, mrv275_sg2 (small 1x NC strb ablation), wb_lmt, nc_mrv272.
  - Group 3a (Unloaded W=1 Latency): split_1_1 / split_8_1 mrv275_sg2_u8 vs 1mixed sdp_fair.
  - Group 3b (Open-Loop Poisson Load-p99 Knee, Enso Fig. 17-18):
    H=1 (split_1_1 vs 1mixed sdp_fair, tiny) & multi-core (split_8_1 vs 4mixed sdp_fair, tiny & small).
"""
import argparse, ctypes, json, os, pathlib, socket, struct, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv281")
LOG_DIR = REPO / "logs" / "mrv281-2026-11-29"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_BIN = str(REPO / "testbed/target/release/mrv281_host")
CARD_BIN = "/root/bench/mrv281_card"
MERC_BIN = "/tmp/mrv281/mrv281_mica2_client"

HOST_CTRL_PORT = 7553
CARD_SYNC_PORT = 7552
SDP_POLL_TAIL_OFF = {"tiny": 104, "small": 168}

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

def tcp_cmd(host, port, msg, timeout=15.0):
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
        "split_1_1": ("3-4",  1, 1, 1, "rx:3;tx:4"),
        "split_8_1": ("3-11", 8, 8, 1, "rx:3,4,5,6,7,8,9,10;tx:11"),
        "split_8_2": ("3-12", 8, 8, 2, "rx:3,4,5,6,7,8,9,10;tx:11,12"),
    }
    return specs[topo]

# (mode, bar4_mode, poll_mode, tx_backend, dyn_max, host_zc_mode, bk_ns, adaptive_bk)
POLICY_CFG = {
    "mrv275_sg2_u8": ("direct", "nc", "adapt-u4", "zc-sg2",     32, "sg2-u8", 0, False),
    "mrv275_sg2":    ("direct", "nc", "adapt-u4", "zc-sg2",     32, "sg2",    0, False),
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
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m281.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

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
        sh(["pkill", "-x", "mrv281_host"], check=False)
        time.sleep(0.2)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m281 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m281 2>/dev/null || true; "
            "pkill -x mrv281_card 2>/dev/null || true; "
            "sleep 0.2; rm -f /dev/hugepages/m281*",
            check=False,
        )
        self.card_key = None

    def ensure(self, topo, policy, profile, host_cores, rx_opt=True):
        lcores, split_rx, n_rx, n_tx, _ = topo_spec(topo)
        mode, bar4_mode, poll_mode, tx_backend, dyn_max, zc_mode, bk_ns, adapt_bk = POLICY_CFG[policy]
        c_key = (topo, mode, profile, bar4_mode, poll_mode, tx_backend, dyn_max, bk_ns, adapt_bk, rx_opt)
        h_key = (topo, mode, profile, host_cores, zc_mode)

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
            rx_opt_flag = "" if rx_opt else " --no-rx-opt"
            if mode == "sdp":
                ready_tok = "sdp ready"
                cmd = (
                    f"{CARD_BIN} -l {lcores} -a {ETH_DEV} -a {SDP_DEV} --file-prefix=m281 -- "
                    f"--mode sdp --profile {profile} --rx-mode cqe-direct-safe --tx-backend mbuf{rx_opt_flag}"
                )
            else:
                ready_tok = "direct ready"
                split_flag = f" --split-rx {split_rx}" if split_rx > 0 else ""
                bk_flag = (
                    f" --bar4-backoff-ns {bk_ns}" + (" --adaptive-backoff" if adapt_bk else "")
                    if bk_ns > 0 else ""
                )
                cmd = (
                    f"{CARD_BIN} -l {lcores} -a {ETH_DEV} --file-prefix=m281 -- "
                    f"--mode direct --profile {profile} --rx-mode cqe-direct-safe{split_flag} "
                    f"--bar4-mode {bar4_mode} --poll-mode {poll_mode} "
                    f"--tx-backend {tx_backend} --dyn-max {dyn_max}{bk_flag}{rx_opt_flag}"
                )
            ssh_card(
                f'rm -f /tmp/m281_card.log; '
                f'tmux new-session -d -s m281 "{cmd} > /tmp/m281_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "{ready_tok}" /tmp/m281_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "{ready_tok}" /tmp/m281_card.log || (cat /tmp/m281_card.log; exit 1)'
            )
            time.sleep(2.0)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            tail_off = SDP_POLL_TAIL_OFF[profile]
            if mode == "sdp":
                devarg = (
                    f"0000:99:02.0,rx_poll_mem=1,rx_poll_tail_off={tail_off},"
                    f"ism_enable=1,allow_small_oq=1,max_rings={n_rx}"
                )
                extra = [
                    "--mode", "sdp", "--profile", profile, "--sdp-queues", str(n_rx),
                    "--sdp-rx-desc", "1024", "--sdp-tx-desc", "2048",
                    "--sdp-compact-pool", "true", "--sdp-zero-copy", "true",
                    "--host-cores", str(host_cores),
                ]
            else:
                devarg = "0000:99:02.0"
                extra = [
                    "--mode", "direct", "--profile", profile, "--host-cores", str(host_cores),
                    "--zc-mode", zc_mode,
                ]
            cmd = [
                HOST_BIN, "-l", "40", "-a", devarg,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m281h", "--",
                "--pmu", "true", "--hugetlb", "true",
            ] + extra
            log_path = pathlib.Path("/tmp/m281_host.log")
            with open(log_path, "w") as logf:
                self.host_proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 25.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if "MRV281_HOST READY" in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            if host_cores > 1:
                time.sleep(1.8)
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS")
            self.host_key = h_key

    def run_one(
        self, topo, policy, profile, drive_mode, host_cores, threads, window, rate_krps,
        warmup_ms, duration_ms, seed, rep, rx_opt=True
    ):
        self.ensure(topo, policy, profile, host_cores, rx_opt=rx_opt)
        _, split_rx, n_rx, n_tx, pmu_spec = topo_spec(topo)
        _, _, _, _, _, zc_mode, bk_ns, adapt_bk = POLICY_CFG[policy]

        # Reset all 1,048,576 MICA2 keys to ver=1 + clear peer tables BEFORE client starts!
        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE", timeout=15.0)
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET_PEERS")
        merc_crc0, merc_disc0 = [
            int(x) for x in sh(
                MERC_SSH + [
                    "ethtool -S ens6f1np1 | awk '/rx_crc_errors_phy:/ {c=$2} /rx_discards_phy:/ {d=$2} END {print c+0, d+0}'"
                ]
            ).stdout.strip().split()
        ]

        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --gid-idx 3 --base-cpu 4 --threads {threads} --card-queues {n_rx} "
            f"--profile {profile} --mode {drive_mode} --get-pct 50 "
            f"--window {window} --rate-krps {rate_krps:.3f} "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset"
        )
        p = subprocess.Popen(
            MERC_SSH + [mcmd], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, bufsize=1
        )
        lines, t0, warmup_seen = [], time.time(), False
        while time.time() - t0 < 35.0:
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

        # Post-warmup RESET zeroes measurement counters while keeping warmed MICA2 versions synced!
        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        tad_s0 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        h_fds = {c: (open_host_ev(0, 0, c), open_host_ev(0, 9, c)) for c in range(40, 40 + host_cores)}
        h_s0 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}

        p.stdin.write("GO\n")
        p.stdin.flush()

        time.sleep(0.25)
        pmu_dur = max(0.5, (duration_ms / 1000.0) - 0.55)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"taskset -c 0,1,20-23 python3 /tmp/card_core_pmu_m281.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        out, err = p.communicate(timeout=45)

        # CRITICAL MRV-279 ORDER: Snapshot Host PMU + Card TAD PMU + Card STATS + Host STATS
        # IMMEDIATELY on client exit BEFORE SSHing to mercury for `ethtool -S`!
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
            if ln.startswith("{") and ln.endswith("}"):
                client_json = json.loads(ln)
        if client_json is None:
            raise RuntimeError(f"client rc={p.returncode} no json:\n{''.join(lines)}{out}\n{err}")
        client_json["rc"] = p.returncode
        client_json["merc_rx_crc_err_delta"] = merc_crc1 - merc_crc0
        client_json["merc_rx_discards_delta"] = merc_disc1 - merc_disc0
        if err.strip():
            print(f"  [client stderr] {err.strip()}", flush=True)

        tad_delta, tad_min_pct = {}, 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        rpcs_core_win = client_json["mops"] * 1e6 * card_core_pmu.get("dt_s", pmu_dur)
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

        host_busy_pct = round(
            host_json.get("host_busy_ns_per_rpc", 0.0) * client_json.get("mops", 0.0) * 0.1 / max(host_cores, 1),
            2,
        )

        return {
            "ts": time.time(), "topo": topo, "split": split_rx > 0, "n_rx": n_rx, "n_tx": n_tx,
            "policy": policy, "zc_mode": zc_mode, "rx_opt": rx_opt,
            "profile": profile, "drive_mode": drive_mode,
            "host_cores": host_cores, "threads": threads, "window": window, "rate_krps": rate_krps,
            "rep": rep,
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
    for fld in ("bad", "status_err", "val_mismatch", "lost", "send_err"):
        if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
    if c.get("done", 0) >= 2000:
        get_pct = 100.0 * c.get("get_done", 0) / max(c.get("done", 1), 1)
        if not (47.0 <= get_pct <= 53.0):
            errs.append(f"get_pct={get_pct:.2f}%")
    if rec["drive_mode"] == "poisson":
        offered_mops = rec.get("rate_krps", 0.0) / 1000.0
        got_mops = c.get("mops", 0.0)
        if offered_mops > 0.0 and abs(got_mops - offered_mops) / offered_mops > 0.025:
            errs.append(f"poisson.rate_err={got_mops:.2f}/{offered_mops:.2f}")
    for fld in ("get_misses", "set_err", "rejected", "bad", "torn", "tx_drops", "minor_pf", "major_pf"):
        if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
    if not h.get("mica_hugetlb", False):
        errs.append("host.mica_hugetlb=false")
    for fld in ("bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops", "sdp_tx_drops",
                "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf"):
        if k.get(fld, 0) != 0: errs.append(f"card.{fld}={k.get(fld)}")
    if rec["policy"] == "mrv275_sg2_u8" and k.get("strb_pkts", 0) != 0:
        errs.append(f"card.sg2_u8_strb={k.get('strb_pkts')}")
    if rec["policy"] == "mrv275_sg2" and rec["profile"] == "small" and c.get("done", 0) >= 1000:
        if k.get("strb_pkts", 0) == 0:
            errs.append("card.sg2_strb=0")
    ghz_min_req = 3.85 if rec.get("host_cores", 1) <= 8 else 3.00
    if rec.get("host_min_ghz", 0) < ghz_min_req:
        errs.append(f"host_min_ghz={rec.get('host_min_ghz')}")
    h_embed_pmu_pct = (h.get("host_pmu") or {}).get("min_pct", 100.0)
    if (rec.get("card_tad_min_pct", 0) < 99.9 or
        rec.get("card_core_pmu", {}).get("min_pct", 0) < 99.9 or
        rec.get("host_pmu_min_pct", 0) < 99.9 or
        h_embed_pmu_pct < 99.9):
        errs.append(
            f"pmu_pct={rec.get('card_tad_min_pct')}/{rec.get('card_core_pmu',{}).get('min_pct')}/{rec.get('host_pmu_min_pct')}/{h_embed_pmu_pct}"
        )
    return errs

def fmt_summary(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    exl = rec["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(k.get("rpcs_out", 1), 1)
    b4e = k.get("bar4_empty_polls", 0) / max(k.get("rpcs_out", 1), 1)
    get_pct = 100.0 * c.get("get_done", 0) / max(c.get("done", 1), 1)
    dm = f"P@{rec['rate_krps']/1000:.1f}M" if rec["drive_mode"] == "poisson" else f"W={rec['window']:4d}"
    return (
        f"{rec['topo']:9s} {rec['policy']:13s} {rec['profile']:5s} H={rec['host_cores']:1d} T={rec['threads']:2d} "
        f"{dm:7s} r={rec['rep']} | "
        f"{c.get('mops',0):6.2f} Mops ({c.get('wire_gbps',0):5.1f}G) "
        f"p50={c.get('p50_us',0):5.2f} p99={c.get('p99_us',0):5.2f} | "
        f"G={get_pct:4.1f}% hB={h.get('host_busy_ns_per_rpc',0):5.1f}ns | "
        f"RX%={k.get('rx_busy_pct_avg',0):5.1f} H%={rec.get('host_busy_pct',0):5.1f} TX%={k.get('tx_busy_pct_avg',0):5.1f} | "
        f"K={k.get('avg_lmt_batch',0):4.1f} b4e={b4e:4.2f} exl={exl:4.2f} GHz={rec['host_min_ghz']:.2f}"
    )

def build_rep_cases(rep):
    # Tuple: (topo, policy, profile, drive_mode, host_cores, threads, window, rate_krps)
    profs = ["tiny", "small"]
    pols_tiny = ["mrv275_sg2_u8", "wb_lmt", "nc_mrv272"]
    pols_small = ["mrv275_sg2_u8", "mrv275_sg2", "wb_lmt", "nc_mrv272"]
    if rep % 2 == 1:
        profs = list(reversed(profs))
        pols_tiny = list(reversed(pols_tiny))
        pols_small = list(reversed(pols_small))

    cases = []
    # Group 1: Single-Core Efficiency (split_1_1 H=1, T=4, W=512 + 1mixed baselines)
    for prof in profs:
        for pol in pols_tiny:
            cases.append(("split_1_1", pol, prof, "closed", 1, 4, 512, 0.0))
        cases.append(("1mixed", "mrv275_sg2_u8", prof, "closed", 1, 4, 512, 0.0))
        cases.append(("1mixed", "sdp_fair",      prof, "closed", 1, 4, 512, 0.0))

    # Group 2a: Host-Core Scaling (Enso Fig. 16: H=1, 2, 4, 8 with card RX bottleneck removed)
    for prof in profs:
        cases.append(("split_8_1", "mrv275_sg2_u8", prof, "closed", 1, 16, 1024, 0.0))
        cases.append(("split_8_2", "mrv275_sg2_u8", prof, "closed", 2, 16, 1024, 0.0))
        cases.append(("split_8_2", "mrv275_sg2_u8", prof, "closed", 4, 16, 1024, 0.0))
        cases.append(("4mixed",    "sdp_fair",      prof, "closed", 4, 16, 1024, 0.0))

    # Group 2b/2c: Dedicated 1-TX & 2-TX Saturation (H=8, T=16, W=1024)
    for topo in ("split_8_1", "split_8_2"):
        for prof in profs:
            pols = pols_small if prof == "small" else pols_tiny
            for pol in pols:
                cases.append((topo, pol, prof, "closed", 8, 16, 1024, 0.0))

    # Group 3a: Unloaded W=1 Latency (T=1, H=1 EREW-clean)
    for prof in profs:
        cases.append(("split_1_1", "mrv275_sg2_u8", prof, "closed", 1, 1, 1, 0.0))
        cases.append(("split_8_1", "mrv275_sg2_u8", prof, "closed", 1, 1, 1, 0.0))
        cases.append(("1mixed",    "sdp_fair",      prof, "closed", 1, 1, 1, 0.0))

    # Group 3b: Open-Loop Poisson Load-p99 Knee (tuned to exact Stage 0 measured ceilings!)
    # H=1 single-core curve (tiny): 1mixed sdp_fair (5.35M) vs split_1_1 mrv275_sg2_u8 (8.98M)
    for r_mops in (1.0, 2.5, 3.5, 4.2, 4.7, 5.0, 5.15):
        cases.append(("1mixed",    "sdp_fair",      "tiny", "poisson", 1, 4, 1024, r_mops * 1000.0))
    for r_mops in (1.0, 3.0, 5.0, 6.5, 7.5, 8.2, 8.6, 8.8):
        cases.append(("split_1_1", "mrv275_sg2_u8", "tiny", "poisson", 1, 4, 1024, r_mops * 1000.0))

    # Multi-core curves (tiny & small): 4mixed sdp_fair (17.39M / 16.50M) vs split_8_1 mrv275_sg2_u8 (41.37M / 41.31M)
    for r_mops in (2.0, 6.0, 10.0, 13.0, 15.0, 16.5, 17.0):
        cases.append(("4mixed",    "sdp_fair",      "tiny",  "poisson", 4, 16, 4096, r_mops * 1000.0))
    for r_mops in (2.0, 10.0, 18.0, 26.0, 32.0, 36.0, 39.0, 40.5):
        cases.append(("split_8_1", "mrv275_sg2_u8", "tiny",  "poisson", 8, 16, 4096, r_mops * 1000.0))

    for r_mops in (2.0, 6.0, 10.0, 13.0, 15.0, 16.0):
        cases.append(("4mixed",    "sdp_fair",      "small", "poisson", 4, 16, 4096, r_mops * 1000.0))
    for r_mops in (2.0, 10.0, 18.0, 26.0, 32.0, 36.0, 39.0, 40.5):
        cases.append(("split_8_1", "mrv275_sg2_u8", "small", "poisson", 8, 16, 4096, r_mops * 1000.0))
    return cases

def restore_card(h):
    h.stop_card()
    out = ssh_card(
        f"{CARD_BIN} -- --restore; "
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
        # (topo, policy, profile, drive_mode, hc, thr, win, rate_krps, dur_ms)
        stage0_cases = [
            # Group 1: Single-core efficiency gate (tiny & small)
            ("split_1_1", "mrv275_sg2_u8", "tiny",  "closed", 1,  4,   512,     0.0, 1200),
            ("split_1_1", "mrv275_sg2_u8", "small", "closed", 1,  4,   512,     0.0, 1200),
            ("1mixed",    "sdp_fair",      "tiny",  "closed", 1,  4,   512,     0.0, 1000),
            ("1mixed",    "sdp_fair",      "small", "closed", 1,  4,   512,     0.0, 1000),
            # Group 2a: Host-core scaling gate (H=1, 2, 4)
            ("split_8_1", "mrv275_sg2_u8", "tiny",  "closed", 1, 16,  1024,     0.0, 1200),
            ("split_8_2", "mrv275_sg2_u8", "tiny",  "closed", 2, 16,  1024,     0.0, 1200),
            ("split_8_2", "mrv275_sg2_u8", "tiny",  "closed", 4, 16,  1024,     0.0, 1200),
            ("split_8_2", "mrv275_sg2_u8", "small", "closed", 4, 16,  1024,     0.0, 1200),
            # Group 2b: Dedicated 1-TX saturation gate across all TX policies (incl. small NC strb ablation!)
            ("split_8_1", "mrv275_sg2_u8", "tiny",  "closed", 8, 16,  1024,     0.0, 1400),
            ("split_8_1", "wb_lmt",        "tiny",  "closed", 8, 16,  1024,     0.0, 1200),
            ("split_8_1", "nc_mrv272",     "tiny",  "closed", 8, 16,  1024,     0.0, 1200),
            ("split_8_1", "mrv275_sg2_u8", "small", "closed", 8, 16,  1024,     0.0, 1400),
            ("split_8_1", "mrv275_sg2",    "small", "closed", 8, 16,  1024,     0.0, 1400),
            ("split_8_1", "wb_lmt",        "small", "closed", 8, 16,  1024,     0.0, 1200),
            ("split_8_1", "nc_mrv272",     "small", "closed", 8, 16,  1024,     0.0, 1200),
            # Group 2c: Dedicated 2-TX saturation gate + 4mixed sdp_fair reference
            ("split_8_2", "mrv275_sg2_u8", "tiny",  "closed", 8, 16,  1024,     0.0, 1400),
            ("split_8_2", "mrv275_sg2_u8", "small", "closed", 8, 16,  1024,     0.0, 1400),
            ("4mixed",    "sdp_fair",      "tiny",  "closed", 4, 16,  1024,     0.0, 1200),
            ("4mixed",    "sdp_fair",      "small", "closed", 4, 16,  1024,     0.0, 1200),
            # Group 3: W=1 unloaded + Poisson knee probes
            ("split_1_1", "mrv275_sg2_u8", "tiny",  "closed",  1,  1,    1,     0.0, 1000),
            ("split_1_1", "mrv275_sg2_u8", "small", "closed",  1,  1,    1,     0.0, 1000),
            ("1mixed",    "sdp_fair",      "tiny",  "closed",  1,  1,    1,     0.0, 1000),
            ("1mixed",    "sdp_fair",      "small", "closed",  1,  1,    1,     0.0, 1000),
            ("split_1_1", "mrv275_sg2_u8", "tiny",  "poisson", 1,  4, 1024,  9000.0, 1200),
            ("split_8_1", "mrv275_sg2_u8", "tiny",  "poisson", 8, 16, 4096, 36000.0, 1200),
            ("split_8_1", "mrv275_sg2_u8", "small", "poisson", 8, 16, 4096, 30000.0, 1200),
        ]
        results = []
        edac_pre = read_edac()
        (LOG_DIR / "env_pre.json").write_text(json.dumps({"ts": time.time(), "edac": edac_pre}, indent=2) + "\n")
        try:
            for idx, (topo, pol, prof, dm, hc, thr, win, rate, dur) in enumerate(stage0_cases):
                for attempt in range(8):
                    rec = h.run_one(
                        topo, pol, prof, dm, hc, thr, win, rate,
                        400, dur, 28100 + idx + attempt * 11, 0
                    )
                    errs = check_clean(rec)
                    print(f"[STAGE0 {idx+1:2d}/{len(stage0_cases)} a={attempt}] {fmt_summary(rec)} | errs={errs}", flush=True)
                    if not errs:
                        rec["errs"] = errs
                        results.append(rec)
                        break
                    c_rec, h_rec, k_rec = rec["client"], rec["host"], rec["card"]
                    wire_only_loss = (
                        1 <= c_rec.get("lost", 0) <= 2
                        and k_rec.get("rpcs_in", -1) == k_rec.get("rpcs_out", -2)
                        and h_rec.get("rx_rpcs", -1) == h_rec.get("tx_rpcs", -2)
                        and all(
                            e.startswith("phy.rx_crc_err")
                            or e.startswith("client.rc=1")
                            or e.startswith("client.lost=")
                            or e.startswith("host.minor_pf=")
                            for e in errs
                        )
                    )
                    if not (
                        wire_only_loss
                        or any(
                            e.startswith("phy.rx_crc_err") or e.startswith("host.minor_pf=") or e.startswith("host_min_ghz")
                            for e in errs
                        )
                    ):
                        raise RuntimeError(f"STAGE0 NON-PHY FAILURE on {topo}/{pol}/{prof}/{dm}: {errs}")
                else:
                    raise RuntimeError(f"STAGE0 FAILED 8 attempts on {topo}/{pol}/{prof}/{dm}")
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
                done_keys.add((
                    r["topo"], r["policy"], r["profile"], r["drive_mode"],
                    r["host_cores"], r["threads"], r["window"], round(r["rate_krps"], 1), r["rep"]
                ))

    edac_pre = read_edac()
    if not (LOG_DIR / "env_pre.json").exists():
        (LOG_DIR / "env_pre.json").write_text(json.dumps({"ts": time.time(), "edac": edac_pre}, indent=2) + "\n")

    try:
        for rep in range(args.reps):
            cases = build_rep_cases(rep)
            for idx, (topo, pol, prof, dm, hc, thr, win, rate) in enumerate(cases):
                key = (topo, pol, prof, dm, hc, thr, win, round(rate, 1), rep)
                if key in done_keys:
                    continue
                warmup_ms = 350 if win == 1 else 500
                dur_ms = 1200 if win == 1 else args.duration_ms
                seed = 281000 + rep * 1000 + idx
                last_errs = None
                for attempt in range(12):
                    rec = h.run_one(topo, pol, prof, dm, hc, thr, win, rate, warmup_ms, dur_ms, seed + attempt * 13, rep)
                    errs = check_clean(rec)
                    if not errs:
                        with open(runs_path, "a") as f:
                            f.write(json.dumps(rec) + "\n")
                        done_keys.add(key)
                        print(f"[OK {len(done_keys):3d}] {fmt_summary(rec)}", flush=True)
                        break
                    last_errs = errs
                    print(f"[RETRY {attempt+1}] {fmt_summary(rec)} errs={errs}", flush=True)
                    c_rec, h_rec, k_rec = rec["client"], rec["host"], rec["card"]
                    wire_only_loss = (
                        1 <= c_rec.get("lost", 0) <= 2
                        and k_rec.get("rpcs_in", -1) == k_rec.get("rpcs_out", -2)
                        and h_rec.get("rx_rpcs", -1) == h_rec.get("tx_rpcs", -2)
                    )
                    if (any(e.startswith("phy.rx_crc_err") for e in errs) or wire_only_loss) and all(
                        e.startswith("phy.rx_crc_err") or e.startswith("client.rc=1") or e.startswith("client.lost=") or e.startswith("host.minor_pf=")
                        for e in errs
                    ):
                        continue
                    if all(e.startswith("host.minor_pf=") for e in errs):
                        continue
                    if any("host_min_ghz" in e for e in errs):
                        h.stop_host()
                    else:
                        h.stop_card()
                else:
                    raise RuntimeError(f"Failed 12 attempts on {key}: {last_errs}")
    finally:
        h.stop_card()

if __name__ == "__main__":
    main()
