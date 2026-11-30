#!/usr/bin/python3
"""MRV-290 Ultra-Tight Dual-Host 100GbE Experiment Driver:
Bidirectional Explicit Credit Backpressure (`bar4_cons + rx_cons + fc_mem`, zero SFENCE, zero PCIe read)
on `saturn cpu40 @ 3.90 GHz` <-> CN106 `mrv290_card` <-> `mercury mrv-raw-client`.

3 Tight Occam's Razor Groups:
  Group 1: Latency (`W = 1` unloaded + Open-Loop Poisson `10 / 40 / 80 / 90 Mpps`, `off` vs `on@64/256`)
  Group 2: Peak Throughput & Host CPU (`H = 1` `Cached` & `SYN Flood`, `off` vs `on@64` vs `on@256`)
  Group 3: Zero-`W` True Overload Torture Proofs:
           3a: RX slow-host (`app_rounds=14`) vs `98.8 Mpps` wire `txonly` (`off` corruption vs `on` 0 overwrite + NPA tail-drop)
           3b: TX overload `W=2048 >> BAR4_SLOTS=512` (`off` wrap corruption vs `on` `host_tx_credit_stalls>0`, 0 corrupt/lost)
           3c: Combined bidirectional `W=3072 >> RX=512, BAR4=512` (`on`, both directions engaged, 0 corrupt/torn/lost)
"""
import argparse, json, os, pathlib, socket, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv290")
LOG_DIR = REPO / "logs" / "mrv290-2026-11-30"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_BIN = str(REPO / "testbed/target/release/mrv290_host")
CARD_BIN = "/root/bench/mrv290_card"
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

def topo_spec(topo):
    specs = {
        "rx_4":      ("4-7",  "rx-only", 4, 0, [],               "rx:4,5,6,7",               4),
        "split_1_1": ("4-5",  "direct",  1, 1, ["--split-rx 1"], "rx:4;tx:5",                1),
        "split_4_4": ("4-11", "direct",  4, 4, ["--split-rx 4"], "rx:4,5,6,7;tx:8,9,10,11",  4),
    }
    return specs[topo]

def rx_opt_to_notify(rx_opt):
    return {"r2": "batch-prod", "r4": "batch-prod-rss"}[rx_opt]

class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m290.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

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
        sh(["pkill", "-x", "mrv290_host"], check=False)
        time.sleep(0.1)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m290 C-c 2>/dev/null || true; sleep 0.3; "
            "tmux kill-session -t m290 2>/dev/null || true; "
            "pkill -x mrv290_card 2>/dev/null || true; "
            "sleep 0.15; rm -f /dev/hugepages/m290*",
            check=False,
        )
        self.card_key = None

    def ensure(
        self, topo, rx_engine, rx_opt, bidir_credit="on", credit_stride=64,
        rx_full_policy="drop", rx_ring_slots=2048, bar4_slots_cap=0, tx_delay_ns=0,
        workload_mode="maglev", app_rounds=0, verify_rx=False, host_cores=1
    ):
        lcores, card_mode, n_rx_q, n_tx, extra_card_flags, _, _ = topo_spec(topo)
        rx_notify = rx_opt_to_notify(rx_opt)
        c_key = (topo, rx_engine, rx_notify, bidir_credit, credit_stride, rx_full_policy, rx_ring_slots, bar4_slots_cap, tx_delay_ns)
        h_key = (c_key, workload_mode, rx_opt, app_rounds, verify_rx, host_cores)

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

            flags = [
                f"--mode {card_mode}",
                f"--rx-engine {rx_engine}",
                f"--rx-notify {rx_notify}",
                "--wc-fence dmb",
                f"--bidir-credit {bidir_credit}",
                f"--credit-stride {credit_stride}",
                f"--rx-full-policy {rx_full_policy}",
                f"--rx-ring-slots {rx_ring_slots}",
                f"--bar4-slots-cap {bar4_slots_cap}",
                f"--tx-delay-ns {tx_delay_ns}",
                "--rx-batch 64",
                "--bar4-mode nc",
                "--dyn-max 64",
                "--bar4-backoff-ns 2000",
                "--adaptive-backoff",
            ] + extra_card_flags
            cmd = f"{CARD_BIN} -l {lcores} -a {ETH_DEV} --file-prefix=m290 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m290_card.log; '
                f'tmux new-session -d -s m290 "{cmd} > /tmp/m290_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV290_CARD ready" /tmp/m290_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV290_CARD ready" /tmp/m290_card.log || (cat /tmp/m290_card.log; exit 1)'
            )
            time.sleep(0.8)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            cmd = [
                HOST_BIN, "-l", "40", "-a", "0000:99:02.0",
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m290h", "--",
                "--workload-mode", workload_mode,
                "--rx-opt", rx_opt,
                "--bidir-credit", bidir_credit,
                "--credit-stride", str(credit_stride),
                "--rx-ring-slots", str(rx_ring_slots),
                "--bar4-slots-cap", str(bar4_slots_cap),
                "--app-rounds", str(app_rounds),
                "--host-cores", str(host_cores),
                "--pmu", "true",
            ]
            if verify_rx:
                cmd.append("--verify-rx")
            log_path = pathlib.Path("/tmp/m290_host.log")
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

    def run_wire(self, spec, rep, seed):
        topo = spec["topo"]
        rx_engine = spec.get("rx_engine", "s3l-compact")
        rx_opt = spec.get("rx_opt", "r4")
        bidir_credit = spec.get("bidir_credit", "on")
        credit_stride = spec.get("credit_stride", 64)
        rx_full_policy = spec.get("rx_full_policy", "drop")
        rx_ring_slots = spec.get("rx_ring_slots", 2048)
        bar4_slots_cap = spec.get("bar4_slots_cap", 0)
        tx_delay_ns = spec.get("tx_delay_ns", 0)
        workload_mode = spec.get("workload_mode", "maglev")
        client_mode = spec.get("client_mode", "closed")
        workload = spec.get("workload", "cached")
        app_rounds = spec.get("app_rounds", 0)
        verify_rx = spec.get("verify_rx", False)
        cqe_compress = spec.get("cqe_compress", True)
        threads = spec.get("threads", 16)
        window = spec.get("window", 3072)
        rate_krps = spec.get("rate_krps", 0.0)
        warmup_ms = spec.get("warmup_ms", 300)
        duration_ms = spec.get("duration_ms", 1000)

        self.ensure(
            topo=topo, rx_engine=rx_engine, rx_opt=rx_opt, bidir_credit=bidir_credit,
            credit_stride=credit_stride, rx_full_policy=rx_full_policy,
            rx_ring_slots=rx_ring_slots, bar4_slots_cap=bar4_slots_cap, tx_delay_ns=tx_delay_ns,
            workload_mode=workload_mode, app_rounds=app_rounds, verify_rx=verify_rx,
        )
        _, card_mode, _, _, _, pmu_spec, client_card_q = topo_spec(topo)

        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")

        cc_flag = " --cqe-compress" if cqe_compress else ""
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --cpu 4 --threads {threads} --card-queues {client_card_q} "
            f"--nb-backends 1000 --mode {client_mode} --workload {workload} "
            f"--window {window} --rate-krps {rate_krps:.3f} "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset{cc_flag}"
        )
        p = subprocess.Popen(
            MERC_SSH + [mcmd], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, bufsize=1
        )
        lines, t0, warmup_seen = [], time.time(), False
        while time.time() - t0 < 25.0:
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
        p.stdin.write("GO\n")
        p.stdin.flush()

        time.sleep(0.15)
        pmu_dur = max(0.4, (duration_ms / 1000.0) - 0.35)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"taskset -c 0,1,2,3 python3 /tmp/card_core_pmu_m290.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        out, err = p.communicate(timeout=35)

        # CRITICAL MRV-279 ORDER: Snapshot STATS & PMU IMMEDIATELY BEFORE SSHing to mercury!
        tad_s1 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        host_json = json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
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

        card_json["rx_pool_avail_pre"] = pool_avail_pre
        card_json["rx_pool_run_delta"] = pool_avail_pre - card_json.get("rx_pool_avail_now", 0)

        tad_delta, tad_min_pct = {}, 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        eff_mrps = client_json["achieved_mrps"]
        hpmu = host_json.get("pmu") or {}
        ghz = round(hpmu.get("ghz", 0.0), 3)
        active_cyc = round(host_json.get("busy_ns_per_pkt", 0.0) * ghz, 2)
        eff_act_pct = round(host_json.get("busy_ns_per_pkt", 0.0) * (host_json.get("rx_mpps", eff_mrps)) * 0.1, 2)

        return {
            "ts": time.time(),
            "group": spec["group"],
            "expect_fail_control": spec.get("expect_fail_control", False),
            "topo": topo, "card_mode": card_mode, "rx_engine": rx_engine, "rx_opt": rx_opt,
            "bidir_credit": bidir_credit, "credit_stride": credit_stride,
            "rx_full_policy": rx_full_policy, "rx_ring_slots": rx_ring_slots,
            "bar4_slots_cap": bar4_slots_cap, "tx_delay_ns": tx_delay_ns,
            "workload_mode": workload_mode, "client_mode": client_mode, "workload": workload,
            "app_rounds": app_rounds, "verify_rx": verify_rx, "cqe_compress": cqe_compress,
            "threads": threads, "window": window, "rate_krps": rate_krps, "rep": rep,
            "eff_mrps": round(eff_mrps, 4),
            "eff_active_busy_pct": eff_act_pct,
            "active_cyc_per_pkt": active_cyc,
            "host_min_ghz": ghz,
            "host_pmu_min_pct": round(hpmu.get("min_running_pct", 0.0), 2),
            "client": client_json, "host": host_json, "card": card_json,
            "card_tad_delta": tad_delta, "card_tad_min_pct": round(tad_min_pct, 2),
            "card_core_pmu": card_core_pmu,
        }

def check_clean(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    if rec.get("expect_fail_control"):
        # Negative sanity control: expect overwrite / bad / lost / corrupt when credit is OFF!
        if rec["client_mode"] == "txonly":
            ov = h.get("bad", 0) + h.get("rx_overwrites", 0) + h.get("rx_lag_overruns", 0)
            return [] if ov > 0 else ["control_did_not_overwrite"]
        else:
            bad_tot = c.get("lost", 0) + c.get("bad", 0) + c.get("corrupt", 0) + c.get("misrouted", 0) + c.get("csum_err", 0) + h.get("rx_lag_overruns", 0)
            return [] if bad_tot > 0 else ["control_did_not_corrupt_or_drop"]

    errs = []
    if c.get("rc", 0) != 0: errs.append(f"client.rc={c.get('rc')}")
    if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"phy.rx_crc_err={c.get('merc_rx_crc_err_delta')}")
    if c.get("merc_rx_discards_delta", 0) != 0: errs.append(f"phy.rx_discards={c.get('merc_rx_discards_delta')}")
    for fld in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
        if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
    if rec["client_mode"] == "poisson" and rec["rate_krps"] > 0:
        offered = rec["rate_krps"] / 1000.0
        rel_err = abs(rec["eff_mrps"] - offered) / offered
        if rel_err > 0.035:
            errs.append(f"poisson.rate_err={rel_err*100:.2f}% (got={rec['eff_mrps']:.2f}, off={offered:.2f})")
    for fld in ("bad", "torn", "rx_overwrites", "minor_pf", "major_pf"):
        if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
    if rec["bidir_credit"] == "on" and h.get("rx_lag_overruns", 0) != 0:
        errs.append(f"host.rx_lag_overruns={h.get('rx_lag_overruns')}")
    if rec["client_mode"] == "txonly":
        # Conservation: card.eth_rx_pkts == host.rx_rpcs + card.card_rx_credit_drops (within <=2048 ring inflight)
        diff = abs(k.get("eth_rx_pkts", 0) - (h.get("rx_rpcs", 0) + k.get("card_rx_credit_drops", 0)))
        if diff > 2048:
            errs.append(f"txonly.conservation_diff={diff}")
        if rec["bidir_credit"] == "on" and k.get("card_rx_credit_drops", 0) == 0:
            errs.append("g3a.no_rx_credit_drops")
    if rec["group"] == "G3b_tx":
        if h.get("host_tx_credit_stalls", 0) == 0:
            errs.append("g3b.no_tx_credit_stalls")
        if k.get("bar4_credit_pushes", 0) == 0:
            errs.append("g3b.no_bar4_credit_pushes")
    if rec["group"] == "G3c_bidir":
        if h.get("host_tx_credit_stalls", 0) == 0:
            errs.append("g3c.no_tx_credit_stalls")
        if k.get("fc_rx_stalls", 0) == 0 and k.get("card_rx_credit_drops", 0) == 0:
            errs.append("g3c.no_rx_backpressure")
    for fld in ("bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err", "eth_imissed", "eth_ierrors"):
        if k.get(fld, 0) != 0: errs.append(f"card.{fld}={k.get(fld)}")
    if abs(k.get("rx_pool_run_delta", 0)) > 64:
        errs.append(f"npa.run_delta={k.get('rx_pool_run_delta')}")
    if rec.get("host_min_ghz", 0) < 3.85:
        errs.append(f"host_min_ghz={rec.get('host_min_ghz')}")
    hp = h.get("pmu") or {}
    if (rec.get("card_tad_min_pct", 0) < 99.9 or
        rec.get("card_core_pmu", {}).get("min_pct", 0) < 99.9 or
        rec.get("host_pmu_min_pct", 0) < 99.9 or
        hp.get("min_running_pct", 0) < 99.9):
        errs.append(f"pmu_pct={rec.get('card_tad_min_pct')}/{rec.get('card_core_pmu',{}).get('min_pct')}/{rec.get('host_pmu_min_pct')}")
    return errs

def is_retryable(rec, errs):
    if not errs or rec.get("expect_fail_control"):
        return False
    c, k = rec["client"], rec["card"]
    soft_prefixes = ("poisson.rate_err=", "pmu_pct=", "host_min_ghz=")
    crc_prefixes = ("client.rc=1", "phy.rx_crc_err=", "client.lost=")
    if all(any(e.startswith(p) for p in soft_prefixes) for e in errs):
        return True
    if all(any(e.startswith(p) for p in soft_prefixes + crc_prefixes) for e in errs):
        if 0 < c.get("lost", 0) <= 4 and k.get("eth_tx_pkts", -1) == c.get("sent", -2):
            return True
    return False

def fmt_summary(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    hp = h.get("pmu") or {}
    tag = f"{rec['bidir_credit']}@{rec['credit_stride']}"
    if rec["client_mode"] == "txonly":
        return (
            f"{rec['group']:10s} {rec['topo']:9s} {tag:8s} r={rec['rep']} | "
            f"wire={rec['eff_mrps']:5.2f}M host={h.get('rx_mpps',0):5.2f}M | "
            f"drops={k.get('card_rx_credit_drops',0):9d} bad={h.get('bad',0)} ovw={h.get('rx_overwrites',0)} lag={h.get('rx_lag_overruns',0)} imiss={k.get('eth_imissed',0)}"
        )
    return (
        f"{rec['group']:10s} {rec['topo']:9s} {tag:8s} {rec['workload']:8s} r={rec['rep']} | "
        f"{rec['eff_mrps']:6.2f}M | p50={c.get('p50_us',0):5.2f} p99={c.get('p99_us',0):5.2f} p999={c.get('p999_us',0):6.2f} | "
        f"actC={rec['active_cyc_per_pkt']:5.1f} wcilf/p={hp.get('wcilf_per_pkt',0):.3f} "
        f"txSt={h.get('host_tx_credit_stalls',0)} rxSt={k.get('fc_rx_stalls',0)} b4P={k.get('bar4_credit_pushes',0)} "
        f"lost={c.get('lost',0)} bad={c.get('bad',0)+c.get('corrupt',0)+c.get('misrouted',0)}"
    )

def stage0_cases():
    return [
        # 1. W=1 latency sanity (`off` vs `on@64` vs `on@256`)
        {"group": "S0_w1",     "topo": "split_4_4", "rx_engine": "s3d-compact", "rx_opt": "r4", "bidir_credit": "off", "credit_stride": 64,  "threads": 1, "window": 1, "cqe_compress": False, "warmup_ms": 250, "duration_ms": 700},
        {"group": "S0_w1",     "topo": "split_4_4", "rx_engine": "s3d-compact", "rx_opt": "r4", "bidir_credit": "on",  "credit_stride": 64,  "threads": 1, "window": 1, "cqe_compress": False, "warmup_ms": 250, "duration_ms": 700},
        # 2. High-rate Poisson 60 & 80 Mpps (`W=3072` avoids client per-thread cap!) + Peak Cached sanity
        {"group": "S0_p60",    "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4", "bidir_credit": "on",  "credit_stride": 256, "client_mode": "poisson", "rate_krps": 60000.0, "window": 3072, "warmup_ms": 250, "duration_ms": 800},
        {"group": "S0_p80",    "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4", "bidir_credit": "on",  "credit_stride": 256, "client_mode": "poisson", "rate_krps": 80000.0, "window": 3072, "warmup_ms": 250, "duration_ms": 800},
        {"group": "S0_p85",    "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4", "bidir_credit": "on",  "credit_stride": 256, "client_mode": "poisson", "rate_krps": 85000.0, "window": 3072, "warmup_ms": 250, "duration_ms": 800},
        # 3. Group 3b TX overload `W=2048 >> BAR4=512` (`off` control vs `on`)
        {"group": "G3b_tx_off","topo": "split_1_1", "rx_engine": "s3l-compact", "rx_opt": "r2", "bidir_credit": "off", "credit_stride": 64,  "rx_ring_slots": 2048, "bar4_slots_cap": 512, "tx_delay_ns": 500, "window": 2048, "warmup_ms": 200, "duration_ms": 800, "expect_fail_control": True},
        {"group": "G3b_tx",    "topo": "split_1_1", "rx_engine": "s3l-compact", "rx_opt": "r2", "bidir_credit": "on",  "credit_stride": 64,  "rx_full_policy": "stall", "rx_ring_slots": 2048, "bar4_slots_cap": 512, "tx_delay_ns": 500, "window": 2048, "warmup_ms": 250, "duration_ms": 800},
        {"group": "G3c_bidir", "topo": "split_1_1", "rx_engine": "s3l-compact", "rx_opt": "r2", "bidir_credit": "on",  "credit_stride": 64,  "rx_full_policy": "stall", "rx_ring_slots": 512, "bar4_slots_cap": 512, "tx_delay_ns": 500, "window": 3072, "warmup_ms": 250, "duration_ms": 800},
    ]

def main_cases(high_poisson_mpps=85):
    """Grouped by card_key to minimize CN106 restarts (~3 min total for n=3!)."""
    cases = []
    # --- Group 1A: W=1 Unloaded Latency (`s3d-compact`, `split_4_4`, `R4`) ---
    for bc, st in (("off", 64), ("on", 64), ("on", 256)):
        cases.append({
            "group": "G1_w1", "topo": "split_4_4", "rx_engine": "s3d-compact", "rx_opt": "r4",
            "bidir_credit": bc, "credit_stride": st, "workload": "cached",
            "threads": 1, "window": 1, "cqe_compress": False, "warmup_ms": 250, "duration_ms": 800,
        })

    # --- Groups 1B & 2: Share exact 3 `s3l-compact split_4_4 R4` card configs (`off`, `on@256`, `on@64`)! ---
    # (a) `bidir_credit = off`: Poisson 10/40/60/80/high + Peak Cached & SYN Flood
    for rate in (10000.0, 40000.0, 60000.0, 80000.0, float(high_poisson_mpps) * 1000.0):
        cases.append({
            "group": f"G1_p{int(rate/1000)}", "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4",
            "bidir_credit": "off", "credit_stride": 256, "client_mode": "poisson", "workload": "cached",
            "rate_krps": rate, "threads": 16, "window": 3072, "cqe_compress": True, "warmup_ms": 300, "duration_ms": 1000,
        })
    for wl in ("cached", "synflood"):
        cases.append({
            "group": f"G2_{wl[:3]}", "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4",
            "bidir_credit": "off", "credit_stride": 256, "client_mode": "closed", "workload": wl,
            "threads": 16, "window": 3072, "cqe_compress": True, "warmup_ms": 300, "duration_ms": 1000,
        })

    # (b) `bidir_credit = on, stride = 256`: Poisson 10/40/60/80/high + Peak Cached & SYN Flood
    for rate in (10000.0, 40000.0, 60000.0, 80000.0, float(high_poisson_mpps) * 1000.0):
        cases.append({
            "group": f"G1_p{int(rate/1000)}", "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4",
            "bidir_credit": "on", "credit_stride": 256, "client_mode": "poisson", "workload": "cached",
            "rate_krps": rate, "threads": 16, "window": 3072, "cqe_compress": True, "warmup_ms": 300, "duration_ms": 1000,
        })
    for wl in ("cached", "synflood"):
        cases.append({
            "group": f"G2_{wl[:3]}", "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4",
            "bidir_credit": "on", "credit_stride": 256, "client_mode": "closed", "workload": wl,
            "threads": 16, "window": 3072, "cqe_compress": True, "warmup_ms": 300, "duration_ms": 1000,
        })

    # (c) `bidir_credit = on, stride = 64`: Poisson 80 + Peak Cached & SYN Flood
    cases.append({
        "group": "G1_p80", "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4",
        "bidir_credit": "on", "credit_stride": 64, "client_mode": "poisson", "workload": "cached",
        "rate_krps": 80000.0, "threads": 16, "window": 3072, "cqe_compress": True, "warmup_ms": 300, "duration_ms": 1000,
    })
    for wl in ("cached", "synflood"):
        cases.append({
            "group": f"G2_{wl[:3]}", "topo": "split_4_4", "rx_engine": "s3l-compact", "rx_opt": "r4",
            "bidir_credit": "on", "credit_stride": 64, "client_mode": "closed", "workload": wl,
            "threads": 16, "window": 3072, "cqe_compress": True, "warmup_ms": 300, "duration_ms": 1000,
        })

    # --- Group 3: True Zero-`W` Overload Torture Proofs ---
    cases.append({
        "group": "G3a_rx_off", "topo": "rx_4", "rx_engine": "s3l-compact", "rx_opt": "r2",
        "bidir_credit": "off", "credit_stride": 64, "workload_mode": "rx-sink",
        "client_mode": "txonly", "workload": "synflood", "app_rounds": 14, "verify_rx": True,
        "threads": 8, "window": 1024, "cqe_compress": False, "warmup_ms": 200, "duration_ms": 1000,
        "expect_fail_control": True,
    })
    cases.append({
        "group": "G3a_rx_on", "topo": "rx_4", "rx_engine": "s3l-compact", "rx_opt": "r2",
        "bidir_credit": "on", "credit_stride": 64, "workload_mode": "rx-sink",
        "client_mode": "txonly", "workload": "synflood", "app_rounds": 14, "verify_rx": True,
        "threads": 8, "window": 1024, "cqe_compress": False, "warmup_ms": 200, "duration_ms": 1000,
    })
    cases.append({
        "group": "G3b_tx_off", "topo": "split_1_1", "rx_engine": "s3l-compact", "rx_opt": "r2",
        "bidir_credit": "off", "credit_stride": 64, "rx_ring_slots": 2048, "bar4_slots_cap": 512,
        "tx_delay_ns": 500, "window": 2048, "cqe_compress": True, "warmup_ms": 200, "duration_ms": 1000,
        "expect_fail_control": True,
    })
    cases.append({
        "group": "G3b_tx", "topo": "split_1_1", "rx_engine": "s3l-compact", "rx_opt": "r2",
        "bidir_credit": "on", "credit_stride": 64, "rx_full_policy": "stall",
        "rx_ring_slots": 2048, "bar4_slots_cap": 512,
        "tx_delay_ns": 500, "window": 2048, "cqe_compress": True, "warmup_ms": 250, "duration_ms": 1000,
    })
    cases.append({
        "group": "G3c_bidir", "topo": "split_1_1", "rx_engine": "s3l-compact", "rx_opt": "r2",
        "bidir_credit": "on", "credit_stride": 64, "rx_full_policy": "stall",
        "rx_ring_slots": 512, "bar4_slots_cap": 512, "tx_delay_ns": 500,
        "window": 3072, "cqe_compress": True, "warmup_ms": 250, "duration_ms": 1000,
    })
    return cases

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

def run_with_retry(h, spec, rep, seed_base, max_retries=3):
    for attempt in range(max_retries + 1):
        seed = seed_base + rep * 17 + attempt * 997
        rec = h.run_wire(spec, rep=rep, seed=seed)
        errs = check_clean(rec)
        if not errs or not is_retryable(rec, errs) or attempt == max_retries:
            return rec, errs
        print(f"  [retry {attempt+1}/{max_retries}] transient {errs}", flush=True)
        time.sleep(0.2)
    return rec, errs

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "main", "restore"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--high-poisson", type=int, default=85)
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

    env_pre_p = LOG_DIR / "env_pre.json"
    if not env_pre_p.exists():
        env_pre = {
            "ts": time.time(), "edac": read_edac(),
            "host_cpu40_gov": pathlib.Path("/sys/devices/system/cpu/cpu40/cpufreq/scaling_governor").read_text().strip(),
            "host_cpu104_gov": pathlib.Path("/sys/devices/system/cpu/cpu104/cpufreq/scaling_governor").read_text().strip(),
        }
        env_pre_p.write_text(json.dumps(env_pre, indent=2))
        print("Saved env_pre.json (EDAC baseline locked)", flush=True)

    if args.stage == "stage0":
        cases = stage0_cases()
        recs, failed = [], 0
        try:
            for idx, spec in enumerate(cases):
                rec, errs = run_with_retry(h, spec, rep=0, seed_base=29000 + idx * 31)
                rec["clean"] = (len(errs) == 0)
                rec["errs"] = errs
                recs.append(rec)
                st = "PASS" if not errs else f"FAIL({','.join(errs)})"
                print(f"[{idx+1:02d}/{len(cases):02d}] {st:14s} | {fmt_summary(rec)}", flush=True)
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
        cases = main_cases(high_poisson_mpps=args.high_poisson)
        runs_p = LOG_DIR / "runs.jsonl"
        done_keys = set()
        if args.resume and runs_p.exists():
            for ln in runs_p.read_text().splitlines():
                if ln.strip():
                    r = json.loads(ln)
                    done_keys.add((r["group"], r["topo"], r["bidir_credit"], r["credit_stride"], r["workload"], r["rate_krps"], r["rep"]))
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
                    key = (spec["group"], spec["topo"], spec.get("bidir_credit", "on"), spec.get("credit_stride", 64), spec.get("workload", "cached"), spec.get("rate_krps", 0.0), rep)
                    if key in done_keys:
                        continue
                    rec, errs = run_with_retry(h, spec, rep=rep, seed_base=31000 + idx * 53)
                    done_n += 1
                    st = "PASS" if not errs else f"FAIL({','.join(errs)})"
                    print(f"[{done_n:02d}/{total:02d}] {st:14s} | {fmt_summary(rec)}", flush=True)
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
