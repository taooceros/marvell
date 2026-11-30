#!/usr/bin/python3
"""MRV-291 Dual-Host 100GbE Experiment Driver:
Porting MRV-282..285 + MRV-290 Raw-Ethernet + 78 Mpps S3d-compact RX + R2/R4 Batched prod_idx
+ Zero-Writeback SG2 + Bidirectional Explicit Credit Base into Unmodified Upstream MICA2 & Memcached.

Stages:
  --stage stage0  : Pre-experiment bottleneck gate + wire correctness check across MICA2 & Memcached
  --stage main    : Clean n>=3 apples-to-apples DirectPush vs Stock DPDK (SDP) matrix
  --stage restore : Full CN106 restore + mercury client restore + 22 s Host & Card EDAC audit
"""
import argparse, json, os, pathlib, socket, statistics, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv291")
LOG_DIR = REPO / "logs" / "mrv291-2026-11-30"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_MICA_BIN = str(REPO / "testbed/target/release/mrv291_mica_host")
HOST_MC_BIN = str(REPO / "testbed/target/release/mrv291_mc_host")
CARD_BIN = "/root/bench/mrv291_card"
MERC_BIN = "/home/hongtao/.local/bin/mrv-raw-client"
MERC_BAK = "/home/hongtao/.local/bin/mrv-raw-client.mrv283.bak"
MERC_BUILD_BIN = "/tmp/mrv291/mrv291_raw_client"

HOST_CTRL_PORT = 7565
CARD_SYNC_PORT = 7563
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


def sh(cmd, check=True, timeout=90):
    return subprocess.run(cmd, text=True, capture_output=True, check=check, timeout=timeout)


def ssh_card(script, check=True, timeout=90):
    return sh(CARD_SSH + [script], check=check, timeout=timeout)


def ssh_merc(script, check=True, timeout=90):
    return sh(MERC_SSH + [script], check=check, timeout=timeout)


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


def read_merc_phy():
    r = ssh_merc("ethtool -S ens6f1np1 | grep -E 'rx_crc_errors_phy|rx_discards_phy'")
    d = {}
    for ln in r.stdout.splitlines():
        if ":" in ln:
            k, v = ln.split(":", 1)
            d[k.strip()] = int(v.strip())
    return d


def topo_spec(topo):
    # (lcores, mode, n_rx_q, n_tx, extra_card_flags, pmu_groups, sdp_queues)
    specs = {
        "split_1_1": ("4-5",  "direct", 1, 1, ["--split-rx 1"], "rx:4;tx:5",          1),
        "split_2_2": ("4-7",  "direct", 2, 2, ["--split-rx 2"], "rx:4,5;tx:6,7",      1),
        "split_4_2": ("4-9",  "direct", 4, 2, ["--split-rx 4"], "rx:4,5,6,7;tx:8,9",  1),
        "split_4_4": ("4-11", "direct", 4, 4, ["--split-rx 4"], "rx:4,5,6,7;tx:8,9,10,11", 1),
        "sdp_1":     ("4",    "sdp",    1, 1, [],               "mix:4",              1),
        "sdp_4":     ("4-7",  "sdp",    4, 4, [],               "mix:4,5,6,7",        4),
    }
    return specs[topo]


def ensure_mercury_installed():
    ssh_merc(
        f'if [ ! -f "{MERC_BAK}" ] && [ -f "{MERC_BIN}" ]; then cp -a "{MERC_BIN}" "{MERC_BAK}"; fi; '
        f'cp -f "{MERC_BUILD_BIN}" "{MERC_BIN}"; '
        f'sudo /usr/sbin/setcap cap_net_raw+ep "{MERC_BIN}"; '
        f'getcap "{MERC_BIN}"'
    )


def restore_mercury_client():
    ssh_merc(
        f'if [ -f "{MERC_BAK}" ]; then cp -f "{MERC_BAK}" "{MERC_BIN}"; '
        f'sudo /usr/sbin/setcap cap_net_raw+ep "{MERC_BIN}"; fi; getcap "{MERC_BIN}"',
        check=False,
    )


class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m291.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

    def stop_host(self):
        if self.host_proc is not None:
            try:
                tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "QUIT", timeout=3.0)
            except Exception:
                pass
            try:
                self.host_proc.wait(timeout=6)
            except Exception:
                self.host_proc.kill()
                self.host_proc.wait(timeout=3)
            self.host_proc = None
        self.host_key = None
        sh(["pkill", "-x", "mrv291_mica_host"], check=False)
        sh(["pkill", "-x", "mrv291_mc_host"], check=False)
        time.sleep(0.15)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m291 C-c 2>/dev/null || true; sleep 0.35; "
            "tmux kill-session -t m291 2>/dev/null || true; "
            "pkill -x mrv291_card 2>/dev/null || true; "
            "sleep 0.15; rm -f /dev/hugepages/m291*",
            check=False,
        )
        self.card_key = None

    def ensure(self, app, topo, profile, host_cores=1, bidir_credit="on", credit_stride=128, rx_engine="s3d-compact"):
        lcores, card_mode, n_rx_q, n_tx, extra_flags, _, sdp_q = topo_spec(topo)
        if app == "mica2":
            sdp_pay = 64 if profile == "tiny" else 128
        else:
            sdp_pay = 208 if "128" in profile else 128
        c_key = (app, topo, card_mode, bidir_credit, credit_stride, rx_engine, sdp_pay)
        h_key = (c_key, profile, host_cores)
        if self.card_key != c_key:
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
            eal_devs = f"-a {ETH_DEV}" if card_mode == "direct" else f"-a {ETH_DEV} -a {SDP_DEV}"
            bk_ns = 2000 if n_tx >= 4 else 0
            flags = [
                f"--app {app}",
                f"--mode {card_mode}",
                f"--rx-engine {rx_engine}",
                f"--bidir-credit {bidir_credit}",
                f"--credit-stride {credit_stride}",
                "--rx-batch 64",
                "--dyn-max 32",
                f"--bar4-backoff-ns {bk_ns}",
                f"--sdp-queues {sdp_q}",
                f"--sdp-pay-bytes {sdp_pay}",
            ] + (["--adaptive-backoff"] if bk_ns > 0 else []) + extra_flags
            cmd = f"{CARD_BIN} -l {lcores} {eal_devs} --file-prefix=m291 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m291_card.log; '
                f'tmux new-session -d -s m291 "{cmd} > /tmp/m291_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV291_CARD ready" /tmp/m291_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV291_CARD ready" /tmp/m291_card.log || (cat /tmp/m291_card.log; exit 1)'
            )
            time.sleep(0.6)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            vf_dev = "0000:99:02.0"
            if card_mode == "sdp":
                tail_off = 48 + sdp_pay - 8
                vf_dev = f"0000:99:02.0,rx_poll_mem=1,rx_poll_tail_off={tail_off},ism_enable=1,allow_small_oq=1"
            if app == "mica2":
                bin_path = HOST_MICA_BIN
                ready_str = "MRV291_MICA_HOST READY"
                app_flags = [
                    "--mode", card_mode,
                    "--profile", profile,
                    "--bidir-credit", bidir_credit,
                    "--credit-stride", str(credit_stride),
                    "--host-cores", str(host_cores),
                    "--sdp-queues", str(sdp_q),
                    "--sdp-pay-bytes", str(sdp_pay),
                    "--pmu", "true",
                ]
            else:
                bin_path = HOST_MC_BIN
                ready_str = "MRV291_MC_HOST READY"
                mc_prof = "v128" if "128" in profile else "v8"
                app_flags = [
                    "--mode", card_mode,
                    "--mc-profile", mc_prof,
                    "--num-keys", "65536",
                    "--bidir-credit", bidir_credit,
                    "--credit-stride", str(credit_stride),
                    "--host-cores", str(host_cores),
                    "--sdp-queues", str(sdp_q),
                    "--sdp-pay-bytes", str(sdp_pay),
                    "--pmu", "true",
                ]
            cmd = [
                bin_path, "-l", "40", "-a", vf_dev,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m291h", "--",
            ] + app_flags
            log_path = pathlib.Path("/tmp/m291_host.log")
            with open(log_path, "w") as lf:
                self.host_proc = subprocess.Popen(cmd, stdout=lf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 25.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if ready_str in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            self.host_key = h_key

    def run_case(self, spec, rep=0, seed=29100):
        app = spec["app"]
        topo = spec["topo"]
        workload = spec["workload"]
        profile = workload if app == "mica2" else ("v128" if "128" in workload else "v8")
        host_cores = spec["H"]
        bidir_credit = spec.get("bidir_credit", "on")
        credit_stride = spec.get("credit_stride", 128)
        rx_engine = spec.get("rx_engine", "s3d-compact")
        threads = spec["T"]
        window = spec["W"]
        rate_krps = spec.get("rate_krps", 0.0)
        dist = spec.get("dist", "uniform")
        dur = spec.get("dur", 1.5)
        warmup = spec.get("warmup", 0.45)
        # Disable CX-5 mini_cqe8 compression for W=1 and open-loop latency sweeps (zero coalescing jitter;
        # uncompressed CX-5 handles up to 84.8 Mpps, MRV-283 nuance). Enable for high-window saturation.
        cqe_comp = 1 if (rate_krps == 0.0 and threads >= 16 and window >= 1536) else 0

        self.ensure(app, topo, profile, host_cores=host_cores, bidir_credit=bidir_credit, credit_stride=credit_stride, rx_engine=rx_engine)
        _, card_mode, n_rx_q, _, _, pmu_groups, _ = topo_spec(topo)

        if app == "mica2":
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        else:
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, f"RESET_TABLE {profile}")
        phy0 = read_merc_phy()

        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --app {app} --workload {workload} --dist {dist} "
            f"--num-keys 65536 --threads {threads} --window {window} --dur {dur} --warmup {warmup} "
            f"--rate-krps {rate_krps} --card-rx-q {n_rx_q} --cqe-compress {cqe_comp} --seed {seed} --sync-reset"
        )
        mp = subprocess.Popen(
            MERC_SSH + [mcmd],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, bufsize=1,
        )
        lines, t0, warm_seen = [], time.time(), False
        while time.time() - t0 < 35.0:
            ln = mp.stdout.readline()
            if not ln:
                if mp.poll() is not None:
                    break
                time.sleep(0.01)
                continue
            lines.append(ln)
            if "WARMUP_DONE" in ln:
                warm_seen = True
                break
        if not warm_seen:
            out, err = mp.communicate(timeout=5)
            raise RuntimeError(f"mercury client failed before WARMUP_DONE:\n{''.join(lines)}{out}\n{err}")

        # Post-warmup RESET aligns host+card PMU & stats to exact steady-state measurement window!
        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        tad0 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))

        mp.stdin.write("GO\n")
        mp.stdin.flush()

        # Start off-datapath card core PMU monitor right after GO (pinned off data cores, MRV-280)
        pmu_dur = max(0.7, dur - 0.35)
        pmu_proc = subprocess.Popen(
            CARD_SSH + [f"sleep 0.15; taskset -c 0,1,20-23 python3 /tmp/card_core_pmu_m291.py {pmu_dur:.2f} '{pmu_groups}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        out, err = mp.communicate(timeout=90)
        if mp.returncode != 0:
            pmu_proc.kill()
            raise RuntimeError(f"mercury rc={mp.returncode}:\n{out}\n{err}")

        # Snapshot host/card immediately on client exit before SSHing for ethtool (MRV-279 nuance)
        host_st = json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
        card_st = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        tad1 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        pmu_out, _ = pmu_proc.communicate(timeout=20)
        card_pmu = json.loads(pmu_out.strip()) if pmu_out.strip().startswith("{") else {}
        phy1 = read_merc_phy()

        cli_lines = [ln for ln in (lines + out.splitlines()) if ln.strip().startswith("{")]
        cli_st = json.loads(cli_lines[-1])
        tad_delta = {k: tad1[k]["val"] - tad0[k]["val"] for k in tad0 if k in tad1}
        phy_delta = {k: phy1.get(k, 0) - phy0.get(k, 0) for k in phy1}
        return {
            "ts": time.time(),
            "rep": rep,
            "seed": seed,
            "spec": spec,
            "card_mode": card_mode,
            "client": cli_st,
            "host": host_st,
            "card": card_st,
            "tad_delta": tad_delta,
            "card_core_pmu": card_pmu,
            "merc_phy_delta": phy_delta,
        }


def check_clean(rec):
    errs = []
    c, h, k = rec["client"], rec["host"], rec["card"]
    for fld in ("bad", "lost", "status_err", "val_mismatch"):
        if c.get(fld, 0) != 0:
            errs.append(f"cli.{fld}={c[fld]}")
    if c.get("done", 0) == 0:
        errs.append("cli.done=0")
    for fld in ("bad", "torn", "tx_drops", "rejected", "set_err", "mc_errors", "minor_pf", "major_pf"):
        if h.get(fld, 0) != 0:
            errs.append(f"host.{fld}={h[fld]}")
    for fld in ("bad_wire", "eth_tx_drops", "sdp_tx_drops", "eth_imissed", "eth_ierrors", "eth_oerrors", "eth_rx_nombuf", "rx_pool_leaked", "rx_fatal_err", "card_rx_credit_drops"):
        if k.get(fld, 0) != 0:
            errs.append(f"card.{fld}={k[fld]}")
    pmu = h.get("pmu") or {}
    if pmu and pmu.get("min_running_pct", 100.0) < 99.9:
        errs.append(f"host.pmu_pct={pmu.get('min_running_pct')}")
    min_ghz_floor = 3.20 if rec["spec"]["H"] > 8 else 3.70
    if pmu and pmu.get("min_ghz", 4.0) < min_ghz_floor:
        errs.append(f"host.min_ghz={pmu.get('min_ghz')}")
    cpmu = rec.get("card_core_pmu") or {}
    if cpmu and cpmu.get("min_pct", 100.0) < 99.9:
        errs.append(f"card.pmu_pct={cpmu.get('min_pct')}")
    pd = rec.get("merc_phy_delta") or {}
    if pd.get("rx_crc_errors_phy", 0) > 0:
        errs.append(f"phy_crc={pd['rx_crc_errors_phy']}")
    if pd.get("rx_discards_phy", 0) > 0:
        errs.append(f"phy_disc={pd['rx_discards_phy']}")
    rate = rec["spec"].get("rate_krps", 0.0)
    if rate > 0.0:
        actual_krps = c.get("mops", 0.0) * 1e3
        rel_err = abs(actual_krps - rate) / rate
        if rel_err > 0.03:
            errs.append(f"rate_err={rel_err*100:.1f}%")
    return errs


def is_retryable(errs):
    return bool(errs) and all(e.startswith(("phy_crc=", "phy_disc=", "host.min_ghz=", "cli.lost=", "host.minor_pf=")) for e in errs)


def fmt_line(rec):
    s, c, h, k = rec["spec"], rec["client"], rec["host"], rec["card"]
    pmu = h.get("pmu") or {}
    return (
        f"{s['group']:10s} {s['app']:5s} {s['workload']:6s} {s['topo']:9s} H={s['H']:<2d} W={s['W']:<4d} "
        f"cr={s.get('bidir_credit','on'):3s} r={s.get('rate_krps',0):5.0f} | "
        f"{c['mops']:6.2f} Mops ({c['tx_gbps']:4.1f}/{c['rx_gbps']:4.1f}G) "
        f"p50={c['p50_us']:5.2f} p99={c['p99_us']:6.2f}us | "
        f"H%={h.get('active_busy_pct',0):5.1f} {pmu.get('cyc_per_op',0):5.0f}cyc {pmu.get('min_ghz',0):.2f}GHz "
        f"RX%={k.get('rx_busy_pct_avg',0):4.1f} TX%={k.get('tx_busy_pct_avg',0):4.1f}"
    )


def stage0_cases():
    return [
        # MICA2 DirectPush vs SDP sanity & bottleneck gate
        {"group": "s0_mica", "app": "mica2", "workload": "tiny",  "topo": "split_1_1", "H": 1, "T": 1,  "W": 1,    "bidir_credit": "on"},
        {"group": "s0_mica", "app": "mica2", "workload": "tiny",  "topo": "split_1_1", "H": 1, "T": 4,  "W": 512,  "bidir_credit": "on"},
        {"group": "s0_mica", "app": "mica2", "workload": "small", "topo": "split_1_1", "H": 1, "T": 4,  "W": 512,  "bidir_credit": "on"},
        {"group": "s0_mica", "app": "mica2", "workload": "tiny",  "topo": "split_4_2", "H": 8, "T": 16, "W": 2048, "bidir_credit": "on"},
        {"group": "s0_mica", "app": "mica2", "workload": "small", "topo": "split_4_2", "H": 8, "T": 16, "W": 2048, "bidir_credit": "on"},
        {"group": "s0_mica", "app": "mica2", "workload": "tiny",  "topo": "sdp_1",     "H": 1, "T": 4,  "W": 512,  "bidir_credit": "off"},
        {"group": "s0_mica", "app": "mica2", "workload": "tiny",  "topo": "sdp_4",     "H": 4, "T": 16, "W": 1024, "bidir_credit": "off"},
        # Memcached DirectPush vs SDP sanity & bottleneck gate (uniform scaling + Zipf skew check)
        {"group": "s0_mc",   "app": "mc",    "workload": "get8",  "dist": "uniform", "topo": "split_1_1", "H": 1, "T": 1,  "W": 1,    "bidir_credit": "on"},
        {"group": "s0_mc",   "app": "mc",    "workload": "get8",  "dist": "uniform", "topo": "split_1_1", "H": 1, "T": 4,  "W": 512,  "bidir_credit": "on"},
        {"group": "s0_mc",   "app": "mc",    "workload": "rw8",   "dist": "zipf",    "topo": "split_4_2", "H": 8, "T": 16, "W": 1536, "bidir_credit": "on"},
        {"group": "s0_mc",   "app": "mc",    "workload": "get8",  "dist": "uniform", "topo": "split_4_2", "H": 16,"T": 16, "W": 2048, "bidir_credit": "on"},
        {"group": "s0_mc",   "app": "mc",    "workload": "get128","dist": "uniform", "topo": "split_4_2", "H": 8, "T": 16, "W": 1024, "bidir_credit": "on"},
        {"group": "s0_mc",   "app": "mc",    "workload": "get8",  "dist": "uniform", "topo": "sdp_1",     "H": 1, "T": 4,  "W": 512,  "bidir_credit": "off"},
        {"group": "s0_mc",   "app": "mc",    "workload": "get8",  "dist": "uniform", "topo": "sdp_4",     "H": 4, "T": 16, "W": 1024, "bidir_credit": "off"},
    ]


def main_cases():
    cases = []
    # Group 1: MICA2 (tiny & small, 50/50 GET/SET, 1 M uniform keys, grouped by topo/profile to minimize restarts)
    for wl in ("tiny", "small"):
        cases += [
            {"group": "g1_mica_w1",  "app": "mica2", "workload": wl, "topo": "split_1_1", "H": 1, "T": 1,  "W": 1,    "bidir_credit": "on",  "dur": 1.3},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "split_1_1", "H": 1, "T": 4,  "W": 512,  "bidir_credit": "on"},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "split_1_1", "H": 1, "T": 4,  "W": 512,  "bidir_credit": "off"},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "split_2_2", "H": 2, "T": 8,  "W": 1024, "bidir_credit": "on"},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "split_4_2", "H": 4, "T": 16, "W": 1536, "bidir_credit": "on"},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "split_4_2", "H": 8, "T": 16, "W": 2048, "bidir_credit": "on"},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "split_4_4", "H": 8, "T": 16, "W": 2048, "bidir_credit": "on"},
            {"group": "g1_mica_w1",  "app": "mica2", "workload": wl, "topo": "sdp_1",     "H": 1, "T": 1,  "W": 1,    "bidir_credit": "off", "dur": 1.3},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "sdp_1",     "H": 1, "T": 4,  "W": 512,  "bidir_credit": "off"},
            {"group": "g1_mica_sat", "app": "mica2", "workload": wl, "topo": "sdp_4",     "H": 4, "T": 16, "W": 1024, "bidir_credit": "off"},
        ]
    # MICA2 Open-Loop Poisson p99 knee (tiny, H=1 and H=4)
    for r in (2000.0, 5000.0, 8000.0, 10000.0, 11500.0):
        cases.append({"group": "g1_mica_lat1", "app": "mica2", "workload": "tiny", "topo": "split_1_1", "H": 1, "T": 4, "W": 1024, "rate_krps": r, "bidir_credit": "on"})
    for r in (1500.0, 3000.0, 4200.0):
        cases.append({"group": "g1_mica_lat1", "app": "mica2", "workload": "tiny", "topo": "sdp_1",     "H": 1, "T": 4, "W": 1024, "rate_krps": r, "bidir_credit": "off"})
    for r in (10000.0, 20000.0, 30000.0, 40000.0, 44000.0):
        cases.append({"group": "g1_mica_lat4", "app": "mica2", "workload": "tiny", "topo": "split_4_2", "H": 4, "T": 16, "W": 2048, "rate_krps": r, "bidir_credit": "on"})
    for r in (8000.0, 12000.0, 15500.0, 17000.0):
        cases.append({"group": "g1_mica_lat4", "app": "mica2", "workload": "tiny", "topo": "sdp_4",     "H": 4, "T": 16, "W": 1024, "rate_krps": r, "bidir_credit": "off"})

    # Group 2: Memcached 1.6.45 (65,536 keys: uniform multi-core scaling + Zipf s=0.99 contention comparison)
    cases += [
        {"group": "g2_mc_w1",  "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "split_1_1", "H": 1,  "T": 1,  "W": 1,    "bidir_credit": "on",  "dur": 1.3},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "split_1_1", "H": 1,  "T": 4,  "W": 512,  "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "rw8",    "dist": "uniform", "topo": "split_1_1", "H": 1,  "T": 4,  "W": 512,  "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "split_4_2", "H": 4,  "T": 16, "W": 1024, "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "rw8",    "dist": "uniform", "topo": "split_4_2", "H": 4,  "T": 16, "W": 1024, "bidir_credit": "on"},
        {"group": "g2_mc_zipf","app": "mc", "workload": "rw8",    "dist": "zipf",    "topo": "split_4_2", "H": 4,  "T": 16, "W": 1024, "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "split_4_2", "H": 8,  "T": 16, "W": 1536, "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "rw8",    "dist": "uniform", "topo": "split_4_2", "H": 8,  "T": 16, "W": 1536, "bidir_credit": "on"},
        {"group": "g2_mc_zipf","app": "mc", "workload": "rw8",    "dist": "zipf",    "topo": "split_4_2", "H": 8,  "T": 16, "W": 1536, "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "split_4_2", "H": 16, "T": 16, "W": 2048, "bidir_credit": "on"},
        {"group": "g2_mc_w1",  "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "sdp_1",     "H": 1,  "T": 1,  "W": 1,    "bidir_credit": "off", "dur": 1.3},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "sdp_1",     "H": 1,  "T": 4,  "W": 512,  "bidir_credit": "off"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get8",   "dist": "uniform", "topo": "sdp_4",     "H": 4,  "T": 16, "W": 1024, "bidir_credit": "off"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "rw8",    "dist": "uniform", "topo": "sdp_4",     "H": 4,  "T": 16, "W": 1024, "bidir_credit": "off"},
        {"group": "g2_mc_w1",  "app": "mc", "workload": "get128", "dist": "uniform", "topo": "split_1_1", "H": 1,  "T": 1,  "W": 1,    "bidir_credit": "on",  "dur": 1.3},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get128", "dist": "uniform", "topo": "split_1_1", "H": 1,  "T": 4,  "W": 512,  "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get128", "dist": "uniform", "topo": "split_4_2", "H": 4,  "T": 16, "W": 1024, "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get128", "dist": "uniform", "topo": "split_4_2", "H": 8,  "T": 16, "W": 1024, "bidir_credit": "on"},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get128", "dist": "uniform", "topo": "split_4_2", "H": 16, "T": 16, "W": 1536, "bidir_credit": "on"},
        {"group": "g2_mc_w1",  "app": "mc", "workload": "get128", "dist": "uniform", "topo": "sdp_1",     "H": 1,  "T": 1,  "W": 1,    "bidir_credit": "off", "dur": 1.3},
        {"group": "g2_mc_sat", "app": "mc", "workload": "get128", "dist": "uniform", "topo": "sdp_4",     "H": 4,  "T": 16, "W": 1024, "bidir_credit": "off"},
    ]
    # Memcached Open-Loop Poisson p99 knee (get8 uniform, H=4)
    for r in (4000.0, 8000.0, 12000.0, 14000.0):
        cases.append({"group": "g2_mc_lat4", "app": "mc", "workload": "get8", "dist": "uniform", "topo": "split_4_2", "H": 4, "T": 16, "W": 1536, "rate_krps": r, "bidir_credit": "on"})
    for r in (4000.0, 8000.0, 11000.0, 12500.0):
        cases.append({"group": "g2_mc_lat4", "app": "mc", "workload": "get8", "dist": "uniform", "topo": "sdp_4",     "H": 4, "T": 16, "W": 1024, "rate_krps": r, "bidir_credit": "off"})
    return cases

def restore_card(h):
    h.stop_card()
    restore_mercury_client()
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


def run_with_retry(h, spec, rep, seed_base, max_retries=3):
    for attempt in range(max_retries + 1):
        seed = seed_base + rep * 17 + attempt * 997
        rec = h.run_case(spec, rep=rep, seed=seed)
        errs = check_clean(rec)
        if not errs or not is_retryable(errs) or attempt == max_retries:
            return rec, errs
        print(f"  [retry {attempt+1}/{max_retries}] transient {errs}", flush=True)
        time.sleep(0.25)
    return rec, errs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "main", "restore"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--resume", action="store_true")
    args = ap.parse_args()

    h = Harness()
    if args.stage == "restore":
        out = restore_card(h)
        print(out, flush=True)
        ed0 = read_edac()
        print("Waiting 22 s for delayed EDAC/SEI settle...", flush=True)
        time.sleep(22.0)
        ed1 = read_edac()
        env_pre_p = LOG_DIR / "env_pre.json"
        env_pre_ed = json.loads(env_pre_p.read_text()).get("edac") if env_pre_p.exists() else None
        audit = {
            "ts": time.time(), "restore_out": out, "edac_t0": ed0, "edac_t22": ed1,
            "equal": (ed0 == ed1), "equal_to_env_pre": (env_pre_ed == ed1) if env_pre_ed is not None else None,
        }
        (LOG_DIR / "restore_audit.json").write_text(json.dumps(audit, indent=2))
        print(f"EDAC equal={audit['equal']} equal_to_env_pre={audit['equal_to_env_pre']}", flush=True)
        if not audit["equal"] or audit["equal_to_env_pre"] is False:
            sys.exit(1)
        return

    ensure_mercury_installed()
    env_pre_p = LOG_DIR / "env_pre.json"
    if not env_pre_p.exists():
        env_pre = {
            "ts": time.time(), "edac": read_edac(),
            "host_cpu40_gov": pathlib.Path("/sys/devices/system/cpu/cpu40/cpufreq/scaling_governor").read_text().strip(),
        }
        env_pre_p.write_text(json.dumps(env_pre, indent=2))
        print("Saved env_pre.json (EDAC baseline locked)", flush=True)

    if args.stage == "stage0":
        cases = stage0_cases()
        recs, failed = [], 0
        try:
            for idx, spec in enumerate(cases):
                rec, errs = run_with_retry(h, spec, rep=0, seed_base=29100 + idx * 31)
                rec["clean"] = (len(errs) == 0)
                rec["errs"] = errs
                recs.append(rec)
                st = "PASS" if not errs else f"FAIL({','.join(errs)})"
                print(f"[{idx+1:02d}/{len(cases):02d}] {st:18s} | {fmt_line(rec)}", flush=True)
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
                    s = r["spec"]
                    done_keys.add((s["group"], s["app"], s["workload"], s["topo"], s["H"], s["W"], s.get("bidir_credit", "on"), s.get("rate_krps", 0.0), r["rep"]))
        elif runs_p.exists():
            runs_p.unlink()

        total = len(cases) * args.reps
        done_n, failed = len(done_keys), 0
        try:
            for rep in range(args.reps):
                order = list(enumerate(cases))
                if rep % 2 == 1:
                    order.reverse()
                for idx, spec in order:
                    key = (spec["group"], spec["app"], spec["workload"], spec["topo"], spec["H"], spec["W"], spec.get("bidir_credit", "on"), spec.get("rate_krps", 0.0), rep)
                    if key in done_keys:
                        continue
                    rec, errs = run_with_retry(h, spec, rep=rep, seed_base=31000 + idx * 53)
                    done_n += 1
                    st = "PASS" if not errs else f"FAIL({','.join(errs)})"
                    print(f"[{done_n:03d}/{total:03d}] {st:18s} | {fmt_line(rec)}", flush=True)
                    if errs:
                        failed += 1
                        with open(LOG_DIR / "failed_runs.jsonl", "a") as ff:
                            ff.write(json.dumps({"errs": errs, "rec": rec}) + "\n")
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
