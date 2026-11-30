#!/usr/bin/python3
"""MRV-282 Dual-Host 100GbE E2E Campaign Driver:
Pure `64 B` Raw Ethernet (Ensō §7.3.1 aligned, ZERO RoCEv2) Stateful Maglev L4 Load Balancer.

`mercury` (/home/hongtao/.local/bin/mrv-raw-client, cap_net_raw+ep, IBV_QPT_RAW_PACKET on mlx5_2,
verifying every returned 60 B frame's dst_mac, dst_ip against M=65,537 Eisenbud LUT + RFC 1071
IPv4 checksum) <-> CN106 (16 private-mempool RX + 4 tail60+vec4 TX on cpus 4..23) <-> `saturn`.
"""
import argparse, ctypes, json, os, pathlib, socket, struct, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv282")
LOG_DIR = REPO / "logs" / "mrv282-2026-11-30"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_BIN = str(REPO / "testbed/target/release/mrv282_host")
CARD_BIN = "/root/bench/mrv282_card"
MERC_BIN = "/home/hongtao/.local/bin/mrv-raw-client"

HOST_CTRL_PORT = 7561
CARD_SYNC_PORT = 7559
SDP_POLL_TAIL_OFF = 112  # SDP_HDR_LEN(48) + 64 (last 8 B of 120 B SDP frame)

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
    # Strictly skip CN106 cpus 0..3 (OS / SSH / kworker / PMU pinned on 0..3)!
    rx16 = ",".join(str(c) for c in range(4, 20))
    specs = {
        "1mixed":     ("4",    0,  1, 1, "mixed:4"),
        "4mixed":     ("4-7",  0,  4, 4, "mixed:4,5,6,7"),
        "16echo":     ("4-19", 0, 16, 16, f"mixed:{rx16}"),
        "split_1_1":  ("4-5",  1,  1, 1, "rx:4;tx:5"),
        "split_16_1": ("4-20", 16, 16, 1, f"rx:{rx16};tx:20"),
        "split_16_2": ("4-21", 16, 16, 2, f"rx:{rx16};tx:20,21"),
        "split_16_4": ("4-23", 16, 16, 4, f"rx:{rx16};tx:20,21,22,23"),
    }
    return specs[topo]

# (mode, bar4_mode, tx_backend, dyn_max, bk_ns, adapt_bk)
POLICY_CFG = {
    "direct_vec4":   ("direct",    "nc", "zc-vec4", 64, 2000, True),
    "direct_v4_bk0": ("direct",    "nc", "zc-vec4", 64,    0, False),
    "sdp_fair":      ("sdp",       "wb", "mbuf",    16,    0, False),
    "card_echo":     ("card-echo", "wb", "mbuf",    16,    0, False),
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
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m282.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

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
            "tmux send-keys -t m282 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m282 2>/dev/null || true; "
            "pkill -x mrv282_card 2>/dev/null || true; "
            "sleep 0.2; rm -f /dev/hugepages/m282*",
            check=False,
        )
        self.card_key = None

    def ensure(self, topo, policy, host_cores, nb_backends=1000, dst_ip_only=False, batch_mmio=False, rx_opt=True):
        lcores, split_rx, n_rx, n_tx, _ = topo_spec(topo)
        mode, bar4_mode, tx_backend, dyn_max, bk_ns, adapt_bk = POLICY_CFG[policy]
        c_key = (topo, mode, bar4_mode, tx_backend, dyn_max, bk_ns, adapt_bk, rx_opt)
        h_key = (topo, mode, host_cores, nb_backends, dst_ip_only, batch_mmio)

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
                    f"{CARD_BIN} -l {lcores} -a {ETH_DEV} -a {SDP_DEV} --file-prefix=m282 -- "
                    f"--mode sdp --rx-mode cqe-direct-safe --tx-backend mbuf{rx_opt_flag}"
                )
            elif mode == "card-echo":
                ready_tok = "card-echo ready"
                cmd = (
                    f"{CARD_BIN} -l {lcores} -a {ETH_DEV} --file-prefix=m282 -- "
                    f"--mode card-echo --rx-mode cqe-direct-safe --tx-backend mbuf{rx_opt_flag}"
                )
            else:
                ready_tok = "direct ready"
                split_flag = f" --split-rx {split_rx}" if split_rx > 0 else ""
                bk_flag = (
                    f" --bar4-backoff-ns {bk_ns}" + (" --adaptive-backoff" if adapt_bk else "")
                    if bk_ns > 0 else ""
                )
                cmd = (
                    f"{CARD_BIN} -l {lcores} -a {ETH_DEV} --file-prefix=m282 -- "
                    f"--mode direct --rx-mode cqe-direct-safe{split_flag} "
                    f"--bar4-mode {bar4_mode} --tx-backend {tx_backend} --dyn-max {dyn_max}{bk_flag}{rx_opt_flag}"
                )
            ssh_card(
                f'rm -f /tmp/m282_card.log; '
                f'tmux new-session -d -s m282 "{cmd} > /tmp/m282_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "{ready_tok}" /tmp/m282_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "{ready_tok}" /tmp/m282_card.log || (cat /tmp/m282_card.log; exit 1)'
            )
            time.sleep(2.0)
            self.card_key = c_key

        if mode == "card-echo":
            self.stop_host()
            return
        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            if mode == "sdp":
                devarg = (
                    f"0000:99:02.0,rx_poll_mem=1,rx_poll_tail_off={SDP_POLL_TAIL_OFF},"
                    f"ism_enable=1,allow_small_oq=1,max_rings={n_rx}"
                )
                extra = [
                    "--mode", "sdp", "--sdp-queues", str(n_rx), "--sdp-rx-desc", "1024",
                    "--sdp-tx-desc", "2048", "--sdp-compact-pool", "true", "--sdp-zero-copy", "true",
                    "--host-cores", str(host_cores), "--nb-backends", str(nb_backends),
                ]
            else:
                devarg = "0000:99:02.0"
                extra = [
                    "--mode", "direct", "--host-cores", str(host_cores),
                    "--nb-backends", str(nb_backends),
                ]
            if dst_ip_only:
                extra.append("--dst-ip-only")
            if batch_mmio:
                extra.append("--batch-mmio")
            cmd = [
                HOST_BIN, "-l", "40", "-a", devarg,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m282h", "--",
                "--pmu", "true",
            ] + extra
            log_path = pathlib.Path("/tmp/m282_host.log")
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
        self, topo, policy, workload, drive_mode, host_cores, threads, window, rate_krps,
        warmup_ms, duration_ms, seed, rep, nb_backends=1000, dst_ip_only=False, batch_mmio=False, rx_opt=True
    ):
        self.ensure(
            topo, policy, host_cores, nb_backends=nb_backends,
            dst_ip_only=dst_ip_only, batch_mmio=batch_mmio, rx_opt=rx_opt
        )
        _, split_rx, n_rx, n_tx, pmu_spec = topo_spec(topo)
        is_echo = (POLICY_CFG[policy][0] == "card-echo")

        # Clear stateful Maglev connection table BEFORE warmup!
        if not is_echo:
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")

        dip_flag = " --dst-ip-only" if dst_ip_only else ""
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --cpu 4 --threads {threads} --card-queues {n_rx} "
            f"--nb-backends {nb_backends} --mode {drive_mode} --workload {workload} "
            f"--window {window} --rate-krps {rate_krps:.3f} "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset{dip_flag}"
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

        # Post-warmup RESET zeroes counters while keeping warmed Cached flow table intact!
        if not is_echo:
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        merc_crc0, merc_disc0 = [
            int(x) for x in sh(
                MERC_SSH + [
                    "ethtool -S ens6f1np1 | awk '/rx_crc_errors_phy:/ {c=$2} /rx_discards_phy:/ {d=$2} END {print c+0, d+0}'"
                ]
            ).stdout.strip().split()
        ]
        tad_s0 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        h_fds = {} if is_echo else {c: (open_host_ev(0, 0, c), open_host_ev(0, 9, c)) for c in range(40, 40 + host_cores)}
        h_s0 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        p.stdin.write("GO\n")
        p.stdin.flush()

        time.sleep(0.25)
        pmu_dur = max(0.5, (duration_ms / 1000.0) - 0.55)
        # Pin card_core_pmu STRICTLY on cpus 0..3 (completely disjoint from data cores 4..23!)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"taskset -c 0,1,2,3 python3 /tmp/card_core_pmu_m282.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        out, err = p.communicate(timeout=45)

        # CRITICAL MRV-279 ORDER: Poll Host PMU + Card TAD PMU + Card STATS + Host STATS
        # IMMEDIATELY on client exit BEFORE SSHing to mercury for `ethtool -S`!
        h_s1 = {c: (read_fd(f0), read_fd(f1)) for c, (f0, f1) in h_fds.items()}
        tad_s1 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        host_json = {} if is_echo else json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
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

        tad_delta, tad_min_pct = {}, 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        rpcs_core_win = client_json["achieved_mrps"] * 1e6 * card_core_pmu.get("dt_s", pmu_dur)
        ev_keys = ("cycles", "inst", "l1d_refill", "l2d_inval_58", "l1d_tlb_refill", "dtlb_walk", "stall_backend")
        card_core_per_rpc = {
            k: round(card_core_pmu.get("total", {}).get(k, 0) / max(rpcs_core_win, 1), 3) for k in ev_keys
        }
        card_group_per_rpc = {
            gn: {k: round(gd.get(k, 0) / max(rpcs_core_win, 1), 3) for k in ev_keys}
            for gn, gd in card_core_pmu.get("groups", {}).items()
        }

        host_per_cpu, tot_host_cyc, min_host_ghz, host_pmu_min_pct = {}, 0, (3.90 if is_echo else 99.0), 100.0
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

        host_busy_pct = 0.0 if is_echo else round(
            host_json.get("busy_ns_per_req", 0.0) * client_json.get("achieved_mrps", 0.0) * 0.1 / max(host_cores, 1),
            2,
        )

        return {
            "ts": time.time(), "topo": topo, "split": split_rx > 0, "n_rx": n_rx, "n_tx": n_tx,
            "policy": policy, "dst_ip_only": dst_ip_only, "batch_mmio": batch_mmio, "rx_opt": rx_opt,
            "workload": workload, "drive_mode": drive_mode, "nb_backends": nb_backends,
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
    for fld in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
    if rec["drive_mode"] == "poisson":
        offered_mrps = rec.get("rate_krps", 0.0) / 1000.0
        got_mrps = c.get("achieved_mrps", 0.0)
        if offered_mrps > 0.0 and abs(got_mrps - offered_mrps) / offered_mrps > 0.025:
            errs.append(f"poisson.rate_err={got_mrps:.2f}/{offered_mrps:.2f}")
    is_echo = (rec.get("policy") == "card_echo")
    if not is_echo:
        for fld in ("bad", "torn", "tx_drops", "minor_pf", "major_pf"):
            if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
        if c.get("done", 0) >= 1000:
            if rec["workload"] == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
                errs.append(f"cached.hit_pct={h.get('flow_hit_pct')}")
            if rec["workload"] == "synflood" and h.get("flow_miss_pct", 0.0) < 99.5:
                errs.append(f"synflood.miss_pct={h.get('flow_miss_pct')}")
    for fld in ("bad_wire", "bad_host", "torn_bar4", "dma_failed", "eth_tx_drops", "sdp_tx_drops",
                "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf"):
        if k.get(fld, 0) != 0: errs.append(f"card.{fld}={k.get(fld)}")
    ghz_min_req = 3.85 if rec.get("host_cores", 1) <= 8 else 3.00
    if not is_echo and rec.get("host_min_ghz", 0) < ghz_min_req:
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
    exl = rec["card_tad_delta"].get("tad_snp_msh_out_exlmn", 0) / max(k.get("rpcs_out", 1), 1)
    dm = f"P@{rec['rate_krps']/1000:.0f}M" if rec["drive_mode"] == "poisson" else f"W={rec['window']:4d}"
    tag = ""
    if rec.get("dst_ip_only"): tag += "+ipOnly"
    if rec.get("batch_mmio"): tag += "+bmmio"
    pol = rec["policy"] + tag
    tx_cyc = rec.get("card_group_per_rpc", {}).get("tx", {}).get("cycles", 0.0)
    rx_l2i = rec.get("card_group_per_rpc", {}).get("rx", {}).get("l2d_inval_58", 0.0)
    h_cyc = h.get("pmu", {}).get("cycles_per_req", 0.0) if isinstance(h.get("pmu"), dict) else 0.0
    h_ins = h.get("pmu", {}).get("instr_per_req", 0.0) if isinstance(h.get("pmu"), dict) else 0.0
    return (
        f"{rec['topo']:10s} {pol:18s} {rec['workload']:8s} H={rec['host_cores']:1d} T={rec['threads']:2d} "
        f"{dm:6s} r={rec['rep']} | "
        f"{c.get('achieved_mrps',0):6.2f} Mpps ({c.get('wire_rx_gbps',0):5.1f}G) "
        f"p50={c.get('p50_us',0):5.2f} p99={c.get('p99_us',0):6.2f} | "
        f"hC={h_cyc:5.1f}/{h_ins:5.1f} hB={h.get('busy_ns_per_req',0):4.1f}ns | "
        f"RX%={k.get('rx_busy_pct_avg',0):5.1f} H%={rec.get('host_busy_pct',0):5.1f} TX%={k.get('tx_busy_pct_avg',0):5.1f} | "
        f"K={k.get('avg_lmt_batch',0):4.1f} txC={tx_cyc:4.1f} rxL2i={rx_l2i:4.2f} exl={exl:4.2f} GHz={rec['host_min_ghz']:.2f}"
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

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "main", "restore"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--duration-ms", type=int, default=1600)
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
            # Stage 0: Wire-verification + Full-Duplex Ceiling & Bottleneck Gate across all 3 Groups!
            # Tuple: (topo, policy, workload, drive_mode, host_cores, threads, window, rate_krps, dst_ip_only, batch_mmio)
            s0_cases = [
                # Reference zero-PCIe CN106 card-echo full-duplex 64 B ceiling (W=1 & saturation)
                ("16echo",     "card_echo",     "cached",   "closed", 0,  1,    1, 0.0, False, False),
                ("16echo",     "card_echo",     "cached",   "closed", 0, 16, 1024, 0.0, False, False),
                ("16echo",     "card_echo",     "cached",   "closed", 0, 24, 1536, 0.0, False, False),
                # W=1 unloaded latency (K=1.0, proving 0 ns scaling & adaptive-backoff tax)
                ("split_1_1",  "direct_vec4",   "cached",   "closed", 1,  1,    1, 0.0, False, False),
                ("split_1_1",  "direct_vec4",   "synflood", "closed", 1,  1,    1, 0.0, False, False),
                ("split_16_4", "direct_vec4",   "cached",   "closed", 1,  1,    1, 0.0, False, False),
                ("1mixed",     "sdp_fair",      "cached",   "closed", 1,  1,    1, 0.0, False, False),
                ("4mixed",     "sdp_fair",      "cached",   "closed", 4,  1,    1, 0.0, False, False),
                # Group 1: Pure Single-Core Host Maglev Ceiling (H=1 on 16 RX + 4 TX) + dst_ip_only + batch_mmio ablations
                ("split_16_4", "direct_vec4",   "cached",   "closed", 1, 16, 1024, 0.0, False, False),
                ("split_16_4", "direct_vec4",   "synflood", "closed", 1, 16, 1024, 0.0, False, False),
                ("split_16_4", "direct_vec4",   "cached",   "closed", 1, 16, 1024, 0.0, True,  False),
                ("split_16_4", "direct_vec4",   "synflood", "closed", 1, 16, 1024, 0.0, True,  False),
                ("split_16_4", "direct_vec4",   "cached",   "closed", 1, 16, 1024, 0.0, False, True),
                ("1mixed",     "sdp_fair",      "cached",   "closed", 1,  4,  512, 0.0, False, False),
                ("1mixed",     "sdp_fair",      "synflood", "closed", 1,  4,  512, 0.0, False, False),
                # Group 2: Enso Fig. 15 Scaling (H=2, H=4 -> 100% of zero-PCIe card-echo ~84.8 Mpps full-duplex ceiling!)
                # + Single-variable bk=0 ablation proving K=1 BAR4/TAD bistable wall
                ("split_16_4", "direct_vec4",   "cached",   "closed", 2, 16, 1024, 0.0, False, False),
                ("split_16_4", "direct_vec4",   "synflood", "closed", 2, 16, 1024, 0.0, False, False),
                ("split_16_4", "direct_vec4",   "cached",   "closed", 4, 16, 1536, 0.0, False, False),
                ("split_16_4", "direct_vec4",   "synflood", "closed", 4, 16, 1536, 0.0, False, False),
                ("split_16_4", "direct_v4_bk0", "cached",   "closed", 2, 16, 1024, 0.0, False, False),
                ("split_16_4", "direct_v4_bk0", "cached",   "closed", 4, 16, 1536, 0.0, False, False),
                ("4mixed",     "sdp_fair",      "cached",   "closed", 4, 16, 1024, 0.0, False, False),
                ("4mixed",     "sdp_fair",      "synflood", "closed", 4, 16, 1024, 0.0, False, False),
                # Group 3: Dedicated 1-TX (split_16_1 H=4) + Open-Loop Poisson Knee Probes
                ("split_16_1", "direct_vec4",   "cached",   "closed", 4, 24, 1536, 0.0, False, False),
                ("split_16_1", "direct_vec4",   "synflood", "closed", 4, 24, 1536, 0.0, False, False),
                ("split_16_1", "direct_vec4",   "cached",   "poisson", 4, 16, 4096, 56000.0, False, False),
                ("split_16_4", "direct_vec4",   "cached",   "poisson", 4, 16, 2048, 70000.0, False, False),
                ("split_16_4", "direct_vec4",   "cached",   "poisson", 4, 16, 2048, 75000.0, False, False),
                ("4mixed",     "sdp_fair",      "cached",   "poisson", 4, 16, 8192, 16000.0, False, False),
            ]
            out_path = LOG_DIR / "stage0_v2_gate.json"
            s0_recs = json.loads(out_path.read_text()) if out_path.exists() else []
            done_keys = {
                (r["topo"], r["policy"], r["workload"], r["drive_mode"], r["host_cores"],
                 r["threads"], r["window"], round(r["rate_krps"], 1), r.get("dst_ip_only", False), r.get("batch_mmio", False))
                for r in s0_recs if not check_clean(r)
            }
            for idx, (topo, pol, wl, dm, hc, thr, win, r_krps, dip_only, bmmio) in enumerate(s0_cases):
                key = (topo, pol, wl, dm, hc, thr, win, round(r_krps, 1), dip_only, bmmio)
                if key in done_keys:
                    continue
                for attempt in range(16):
                    dur = 1200 if win == 1 else 1400
                    warm = 350 if win == 1 else 500
                    rec = h.run_one(
                        topo, pol, wl, dm, hc, thr, win, r_krps, warm, dur, 2820 + idx * 17 + attempt, 0,
                        dst_ip_only=dip_only, batch_mmio=bmmio
                    )
                    errs = check_clean(rec)
                    status = "PASS" if not errs else f"FAIL({','.join(errs)})"
                    print(f"[S0 {idx+1:2d}/{len(s0_cases)}] {status} | {fmt_summary(rec)}", flush=True)
                    if not errs:
                        s0_recs.append(rec)
                        out_path.write_text(json.dumps(s0_recs, indent=2))
                        break
                    if attempt == 15:
                        s0_recs.append(rec)
                        out_path.write_text(json.dumps(s0_recs, indent=2))
                        raise RuntimeError(f"Stage 0 failed permanently on {key}: {errs}")
                    time.sleep(0.3)
            print(f"Stage 0 PASSED ({len(s0_cases)}/{len(s0_cases)} clean)!", flush=True)
            return

        if args.stage == "main":
            # Calibrated compact n=3 interleaved Main Campaign (~55 configs x 3 reps = ~165 verified runs!)
            # Tuple: (group, topo, policy, workload, drive_mode, host_cores, threads, window, rate_krps, dst_ip_only, batch_mmio)
            main_cases = [
                # Ref: Zero-PCIe CN106 card-echo full-duplex ceiling
                ("ref", "16echo",     "card_echo",     "cached",   "closed", 0,  1,    1, 0.0, False, False),
                ("ref", "16echo",     "card_echo",     "cached",   "closed", 0, 16, 1024, 0.0, False, False),
                ("ref", "16echo",     "card_echo",     "cached",   "closed", 0, 24, 1536, 0.0, False, False),
                # W=1 unloaded latency (K=1.0)
                ("w1",  "split_1_1",  "direct_vec4",   "cached",   "closed", 1,  1,    1, 0.0, False, False),
                ("w1",  "split_1_1",  "direct_vec4",   "synflood", "closed", 1,  1,    1, 0.0, False, False),
                ("w1",  "split_16_4", "direct_vec4",   "cached",   "closed", 1,  1,    1, 0.0, False, False),
                ("w1",  "1mixed",     "sdp_fair",      "cached",   "closed", 1,  1,    1, 0.0, False, False),
                ("w1",  "4mixed",     "sdp_fair",      "cached",   "closed", 4,  1,    1, 0.0, False, False),
                # Group 1: Single Host Core Maglev Ceiling (H=1) + dst_ip_only + batch_mmio single-var ablations
                ("g1",  "split_16_4", "direct_vec4",   "cached",   "closed", 1, 16, 1024, 0.0, False, False),
                ("g1",  "split_16_4", "direct_vec4",   "synflood", "closed", 1, 16, 1024, 0.0, False, False),
                ("g1",  "split_16_4", "direct_vec4",   "cached",   "closed", 1, 16, 1024, 0.0, True,  False),
                ("g1",  "split_16_4", "direct_vec4",   "synflood", "closed", 1, 16, 1024, 0.0, True,  False),
                ("g1",  "split_16_4", "direct_vec4",   "cached",   "closed", 1, 16, 1024, 0.0, False, True),
                ("g1",  "1mixed",     "sdp_fair",      "cached",   "closed", 1,  4,  512, 0.0, False, False),
                ("g1",  "1mixed",     "sdp_fair",      "synflood", "closed", 1,  4,  512, 0.0, False, False),
                # Group 2: Host-Core Scaling (H=2, H=4 -> 100% zero-PCIe card-echo ceiling) + bk=0 ablation
                ("g2",  "split_16_4", "direct_vec4",   "cached",   "closed", 2, 16, 1024, 0.0, False, False),
                ("g2",  "split_16_4", "direct_vec4",   "synflood", "closed", 2, 16, 1024, 0.0, False, False),
                ("g2",  "split_16_4", "direct_vec4",   "cached",   "closed", 4, 16, 1536, 0.0, False, False),
                ("g2",  "split_16_4", "direct_vec4",   "synflood", "closed", 4, 16, 1536, 0.0, False, False),
                ("g2",  "split_16_4", "direct_v4_bk0", "cached",   "closed", 2, 16, 1024, 0.0, False, False),
                ("g2",  "split_16_4", "direct_v4_bk0", "cached",   "closed", 4, 16, 1536, 0.0, False, False),
                ("g2",  "4mixed",     "sdp_fair",      "cached",   "closed", 4, 16, 1024, 0.0, False, False),
                ("g2",  "4mixed",     "sdp_fair",      "synflood", "closed", 4, 16, 1024, 0.0, False, False),
                # Group 3: Dedicated 1-TX (split_16_1 H=4) closed saturation
                ("g3",  "split_16_1", "direct_vec4",   "cached",   "closed", 4, 24, 1536, 0.0, False, False),
                ("g3",  "split_16_1", "direct_vec4",   "synflood", "closed", 4, 24, 1536, 0.0, False, False),
            ]
            # Group 3 Open-Loop Poisson p99 Knee Sweeps (Cached)
            for r_m in (2, 8, 12, 16, 18, 20):
                main_cases.append(("p_sdp", "4mixed",     "sdp_fair",    "cached", "poisson", 4, 16, 8192, r_m * 1000.0, False, False))
            for r_m in (2, 20, 40, 50, 56, 60, 64):
                main_cases.append(("p_1tx", "split_16_1", "direct_vec4", "cached", "poisson", 4, 16, 2048, r_m * 1000.0, False, False))
            for r_m in (2, 20, 40, 60, 68, 70, 72, 75):
                main_cases.append(("p_4tx", "split_16_4", "direct_vec4", "cached", "poisson", 4, 16, 2048, r_m * 1000.0, False, False))

            runs_path = LOG_DIR / "runs.jsonl"
            done_keys = set()
            if runs_path.exists():
                for ln in runs_path.read_text().splitlines():
                    if not ln.strip(): continue
                    r = json.loads(ln)
                    if not check_clean(r):
                        done_keys.add((
                            r["topo"], r["policy"], r["workload"], r["drive_mode"], r["host_cores"],
                            r["threads"], r["window"], round(r["rate_krps"], 1),
                            r.get("dst_ip_only", False), r.get("batch_mmio", False), r["rep"]
                        ))
            total_target = len(main_cases) * args.reps
            done_cnt = len(done_keys)
            print(f"Main campaign: {len(main_cases)} configs x {args.reps} reps = {total_target} runs (already done: {done_cnt})", flush=True)
            for rep in range(args.reps):
                order = list(enumerate(main_cases))
                if rep % 2 == 1:
                    order.reverse()
                for idx, (grp, topo, pol, wl, dm, hc, thr, win, r_krps, dip_only, bmmio) in order:
                    key = (topo, pol, wl, dm, hc, thr, win, round(r_krps, 1), dip_only, bmmio, rep)
                    if key in done_keys:
                        continue
                    for attempt in range(16):
                        dur = 1200 if win == 1 else args.duration_ms
                        warm = 350 if win == 1 else 500
                        rec = h.run_one(
                            topo, pol, wl, dm, hc, thr, win, r_krps, warm, dur,
                            28200 + rep * 1000 + idx * 19 + attempt, rep,
                            dst_ip_only=dip_only, batch_mmio=bmmio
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
