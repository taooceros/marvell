#!/usr/bin/python3
"""MRV-285 Dual-Host 100GbE Experiment Driver:
Lowering Host-Side RX CPU Occupancy (`R0 -> R1 -> R2 -> R3 -> R4 -> R5`)
on `saturn cpu40 @ 3.90 GHz` <-> CN106 `mrv285_card` <-> `mercury mrv-raw-client` (pure 64 B Raw Ethernet).

Covers all 4 de-masked experimental axes:
  Axis 1: Pure Host RX-Only Ceiling (`--workload-mode rx-sink`, ZERO MOVDIR64B TX)
          - 1A: CN106 multi-core synthetic `PEM0 WC` (`synth-rx`) at `app_rounds=0,1` + `--rx-demux`
          - 1B: Real 100GbE wire RX (`mercury txonly` -> CN106 `rx-only` -> `saturn rx-sink`)
  Axis 2: Real 100GbE E2E Stateful Maglev (`H = 1 cpu40`, `CC = 1`):
          - 2A: Fixed-rate open-loop Poisson (`40 / 60 / 80 Mpps`) Host active CPU occupancy & headroom
          - 2B: Full-rate closed-loop (`app_rounds = 0, 1, 2`, `Cached` & `SYN Flood`) compute-headroom de-masking
  Axis 3: `R5` Low/Medium-Load Idle Occupancy (`UMONITOR/UMWAIT` vs `TPAUSE C0.1/C0.2` at `1/10/20 Mpps` + `W=1`)
          including both solo `cpu40` PMU (`INST_RETIRED/s`, `active_busy_pct`, `unhalted_pct`, `p50/p99`)
          and co-scheduled SMT sibling `cpu104` physical-core compute reclamation!
  Axis 4: `W = 1` Unloaded E2E Latency (`T = 1, W = 1, CC = 0`, `s3d_compact`) across `R0 -> R5`.
"""
import argparse, ctypes, json, os, pathlib, socket, struct, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell-mrv285")
LOG_DIR = REPO / "logs" / "mrv285-2026-11-30"
LOG_DIR.mkdir(parents=True, exist_ok=True)

HOST_BIN = str(REPO / "testbed/target/release/mrv285_host")
CARD_BIN = "/root/bench/mrv285_card"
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

SMT_BENCH_RS = r'''
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const u64) -> i32;
}

fn pin_cpu(cpu: usize) {
    let mut mask = [0u64; 16];
    mask[cpu / 64] = 1u64 << (cpu % 64);
    unsafe { let _ = sched_setaffinity(0, std::mem::size_of_val(&mask), mask.as_ptr()); }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cpu: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(104);
    let dur_ms: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1200);
    pin_cpu(cpu);

    // 4-way independent integer+multiply ALU stream (high ILP, saturates Golden Cove core ports)
    let mut a: u64 = 0x1234_5678_9abc_def1;
    let mut b: u64 = 0xfedc_ba98_7654_3213;
    let mut c: u64 = 0xdead_beef_cafe_babe;
    let mut d: u64 = 0x0123_4567_89ab_cdef;
    let mut iters: u64 = 0;

    let t0 = Instant::now();
    let target = Duration::from_millis(dur_ms);
    while t0.elapsed() < target {
        for _ in 0..4096u32 {
            a = a.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(b ^ 0x517c_c1b7);
            b = b.wrapping_mul(0xbf58_476d_1ce4_e5b9).wrapping_add(c.rotate_left(13));
            c = c.wrapping_mul(0x94d0_49bb_1331_11eb).wrapping_add(d.rotate_right(17));
            d = d.wrapping_mul(0x2545_f491_4f6c_dd1d).wrapping_add(a ^ 0xa076_1d64);
        }
        iters += 4096;
    }
    let dt = t0.elapsed().as_secs_f64();
    let sink = std::hint::black_box(a ^ b ^ c ^ d);
    let mops = (iters as f64) / dt / 1e6;
    println!("{{\"cpu\":{cpu},\"dt_s\":{dt:.6},\"iters\":{iters},\"mops\":{mops:.4},\"sink\":{sink}}}");
}
'''

SMT_BENCH_BIN = "/tmp/mrv285_smt_bench"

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

def ensure_smt_bench():
    if os.path.exists(SMT_BENCH_BIN):
        return
    src = pathlib.Path("/tmp/mrv285_smt_bench.rs")
    src.write_text(SMT_BENCH_RS)
    sh(["rustc", "-O", "-C", "target-cpu=native", str(src), "-o", SMT_BENCH_BIN], timeout=60)

def topo_spec(topo):
    # Returns (lcores, card_mode, n_rx_q, n_tx, extra_card_flags, pmu_spec, card_queues_for_client)
    specs = {
        # Axis 1A: Synthetic PEM0 WC (`--mode synth-rx`)
        "synth_1":   ("4",    "synth-rx", 1, 0, [],                       "rx:4",                                1),
        "synth_4":   ("4-7",  "synth-rx", 4, 0, [],                       "rx:4,5,6,7",                          4),
        "synth_8":   ("4-11", "synth-rx", 8, 0, [],                       "rx:4,5,6,7,8,9,10,11",                8),
        "synth_4c1": ("4-7",  "synth-rx", 1, 0, ["--consolidate-1ring"],  "rx:4,5,6,7",                          1),
        # Axis 1B: Real 100GbE Wire RX-only (`--mode rx-only`)
        "rx_1":      ("4",    "rx-only",  1, 0, [],                       "rx:4",                                1),
        "rx_4":      ("4-7",  "rx-only",  4, 0, [],                       "rx:4,5,6,7",                          4),
        "rx_8":      ("4-11", "rx-only",  8, 0, [],                       "rx:4,5,6,7,8,9,10,11",                8),
        "rx_s4_3":   ("4-7",  "rx-only",  1, 0, ["--s4-workers 3"],       "rx:4,5,6,7",                          1),
        # Axis 2/3/4: Real 100GbE E2E Maglev (`--mode direct`)
        "split_1_4": ("4-8",  "direct",   1, 4, ["--split-rx 1"],         "rx:4;tx:5,6,7,8",                     1),
        "split_4_4": ("4-11", "direct",   4, 4, ["--split-rx 4"],         "rx:4,5,6,7;tx:8,9,10,11",             4),
        "split_8_4": ("4-15", "direct",   8, 4, ["--split-rx 8"],         "rx:4,5,6,7,8,9,10,11;tx:12,13,14,15", 8),
        "s4_1_3_4":  ("4-11", "direct",   1, 4, ["--s4-workers 3"],       "rx:4,5,6,7;tx:8,9,10,11",             1),
    }
    return specs[topo]

def rx_opt_to_notify(rx_opt):
    return {
        "r0": "four-beat",
        "r1": "four-beat",
        "r2": "batch-prod",
        "r4": "batch-prod-rss",
    }[rx_opt]

class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None
        ssh_card(f"cat <<'EOF' > /tmp/card_core_pmu_m285.py\n{CARD_CORE_PMU_SCRIPT}\nEOF")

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
        sh(["pkill", "-x", "mrv285_host"], check=False)
        time.sleep(0.15)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m285 C-c 2>/dev/null || true; sleep 0.35; "
            "tmux kill-session -t m285 2>/dev/null || true; "
            "pkill -x mrv285_card 2>/dev/null || true; "
            "sleep 0.2; rm -f /dev/hugepages/m285*",
            check=False,
        )
        self.card_key = None

    def ensure(
        self, topo, rx_engine, rx_opt, wc_fence="dmb", rx_batch=64,
        workload_mode="maglev", umwait="off", umwait_spin=0, umwait_tsc=90000,
        app_rounds=0, rx_demux=False, verify_rx=False, dst_ip_only=False,
        host_cores=1, nb_backends=1000
    ):
        lcores, card_mode, n_rx_q, n_tx, extra_card_flags, _, _ = topo_spec(topo)
        rx_notify = rx_opt_to_notify(rx_opt)
        c_key = (topo, rx_engine, rx_notify, wc_fence, rx_batch)
        h_key = (c_key, workload_mode, rx_opt, umwait, umwait_spin, umwait_tsc,
                 app_rounds, rx_demux, verify_rx, dst_ip_only, host_cores, nb_backends)

        if self.card_key != c_key:
            self.stop_card()
            prep = [
                "tmux kill-session -t refl 2>/dev/null || true",
                "pkill -x reflector-rs 2>/dev/null || true",
                "pkill -x inline_reflector 2>/dev/null || true",
                "lsmod | grep -q '^pem_wc ' || insmod /root/bench/pem_wc.ko",
                "lsmod | grep -q '^bar4_mair ' || insmod /root/bench/bar4_mair.ko enable_custom_mair=0",
            ]
            if card_mode != "synth-rx":
                prep.extend([
                    "ip link set eth0 down 2>/dev/null || true",
                    f"drv=$(basename $(readlink -f /sys/bus/pci/devices/{ETH_DEV}/driver) 2>/dev/null || echo none)",
                    f'if [ "$drv" != "vfio-pci" ]; then dpdk-devbind.py -b vfio-pci {ETH_DEV}; fi',
                ])
            ssh_card("; ".join(prep))

            flags = [
                f"--mode {card_mode}",
                f"--rx-engine {rx_engine}",
                f"--rx-notify {rx_notify}",
                f"--wc-fence {wc_fence}",
                f"--rx-batch {rx_batch}",
                "--bar4-mode nc",
                "--dyn-max 64",
                "--bar4-backoff-ns 2000",
                "--adaptive-backoff",
            ] + extra_card_flags
            dev_arg = "--no-pci" if card_mode == "synth-rx" else f"-a {ETH_DEV}"
            cmd = f"{CARD_BIN} -l {lcores} {dev_arg} --file-prefix=m285 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m285_card.log; '
                f'tmux new-session -d -s m285 "{cmd} > /tmp/m285_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV285_CARD ready" /tmp/m285_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV285_CARD ready" /tmp/m285_card.log || (cat /tmp/m285_card.log; exit 1)'
            )
            time.sleep(0.9 if card_mode == "synth-rx" else 1.2)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            cmd = [
                HOST_BIN, "-l", "40", "-a", "0000:99:02.0",
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m285h", "--",
                "--workload-mode", workload_mode,
                "--rx-opt", rx_opt,
                "--umwait", umwait,
                "--umwait-spin", str(umwait_spin),
                "--umwait-tsc", str(umwait_tsc),
                "--app-rounds", str(app_rounds),
                "--host-cores", str(host_cores),
                "--nb-backends", str(nb_backends),
                "--pmu", "true",
            ]
            if rx_demux:
                cmd.append("--rx-demux")
            if verify_rx:
                cmd.append("--verify-rx")
            if dst_ip_only:
                cmd.append("--dst-ip-only")

            log_path = pathlib.Path("/tmp/m285_host.log")
            with open(log_path, "w") as logf:
                self.host_proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 20.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if "MRV285_HOST READY" in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS")
            self.host_key = h_key

    def run_synth(
        self, group, topo, rx_opt, wc_fence="dmb", rx_batch=64,
        app_rounds=0, rx_demux=False, verify_rx=False,
        warmup_ms=450, duration_ms=1500, rep=0
    ):
        self.ensure(
            topo=topo, rx_engine="s3l-compact", rx_opt=rx_opt, wc_fence=wc_fence, rx_batch=rx_batch,
            workload_mode="rx-sink", app_rounds=app_rounds, rx_demux=rx_demux, verify_rx=verify_rx,
        )
        _, card_mode, n_rx_q, n_tx, _, pmu_spec, _ = topo_spec(topo)
        assert card_mode == "synth-rx"
        time.sleep(warmup_ms / 1000.0)

        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        tad_s0 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))

        dur_s = duration_ms / 1000.0
        pmu_dur = max(0.5, dur_s - 0.35)
        t_start = time.monotonic()
        time.sleep(0.15)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"taskset -c 0,1,2,3 python3 /tmp/card_core_pmu_m285.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        rem = dur_s - (time.monotonic() - t_start)
        if rem > 0:
            time.sleep(rem)

        tad_s1 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        host_json = json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
        cp_out, cp_err = core_pmu_proc.communicate(timeout=15)
        return self._assemble_record(
            group=group, topo=topo, card_mode="synth-rx", rx_engine="s3l-compact",
            rx_opt=rx_opt, wc_fence=wc_fence, rx_batch=rx_batch,
            workload_mode="rx-sink", client_mode="synth", workload="synth_cached",
            umwait="off", umwait_spin=0, umwait_tsc=90000,
            app_rounds=app_rounds, rx_demux=rx_demux, verify_rx=verify_rx,
            dst_ip_only=False, cqe_compress=False, threads=0, window=0, rate_krps=0.0,
            rep=rep, client_json=None, host_json=host_json, card_json=card_json,
            pool_avail_pre=0, tad_s0=tad_s0, tad_s1=tad_s1,
            cp_out=cp_out, cp_err=cp_err, pmu_dur=pmu_dur, smt_json=None,
        )

    def run_wire(
        self, group, topo, rx_engine, rx_opt, wc_fence="dmb", rx_batch=64,
        workload_mode="maglev", client_mode="closed", workload="cached",
        umwait="off", umwait_spin=0, umwait_tsc=90000,
        app_rounds=0, rx_demux=False, verify_rx=False, dst_ip_only=False,
        cqe_compress=True, threads=16, window=3072, rate_krps=0.0,
        warmup_ms=450, duration_ms=1500, seed=285, rep=0,
        smt_co_run=False
    ):
        if smt_co_run:
            ensure_smt_bench()
        self.ensure(
            topo=topo, rx_engine=rx_engine, rx_opt=rx_opt, wc_fence=wc_fence, rx_batch=rx_batch,
            workload_mode=workload_mode, umwait=umwait, umwait_spin=umwait_spin, umwait_tsc=umwait_tsc,
            app_rounds=app_rounds, rx_demux=rx_demux, verify_rx=verify_rx, dst_ip_only=dst_ip_only,
        )
        _, card_mode, n_rx_q, n_tx, _, pmu_spec, client_card_q = topo_spec(topo)

        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")

        cc_flag = " --cqe-compress" if cqe_compress else ""
        dip_flag = " --dst-ip-only" if dst_ip_only else ""
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --cpu 4 --threads {threads} --card-queues {client_card_q} "
            f"--nb-backends 1000 --mode {client_mode} --workload {workload} "
            f"--window {window} --rate-krps {rate_krps:.3f} "
            f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset{cc_flag}{dip_flag}"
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

        time.sleep(0.20)
        pmu_dur = max(0.5, (duration_ms / 1000.0) - 0.50)
        core_pmu_proc = subprocess.Popen(
            CARD_SSH + [f"taskset -c 0,1,2,3 python3 /tmp/card_core_pmu_m285.py {pmu_dur:.2f} '{pmu_spec}'"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        smt_proc = None
        if smt_co_run:
            smt_ms = max(400, int(pmu_dur * 1000))
            smt_proc = subprocess.Popen(
                [SMT_BENCH_BIN, "104", str(smt_ms)],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )

        out, err = p.communicate(timeout=45)

        # CRITICAL MRV-279 ORDER: Snapshot Host/Card PMU & STATS IMMEDIATELY BEFORE SSHing to mercury!
        tad_s1 = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP"))
        card_json = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        host_json = json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
        cp_out, cp_err = core_pmu_proc.communicate(timeout=15)
        smt_json = None
        if smt_proc is not None:
            so, se = smt_proc.communicate(timeout=15)
            smt_json = json.loads(so.strip()) if so.strip().startswith("{") else {"err": se}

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

        return self._assemble_record(
            group=group, topo=topo, card_mode=card_mode, rx_engine=rx_engine,
            rx_opt=rx_opt, wc_fence=wc_fence, rx_batch=rx_batch,
            workload_mode=workload_mode, client_mode=client_mode, workload=workload,
            umwait=umwait, umwait_spin=umwait_spin, umwait_tsc=umwait_tsc,
            app_rounds=app_rounds, rx_demux=rx_demux, verify_rx=verify_rx,
            dst_ip_only=dst_ip_only, cqe_compress=cqe_compress,
            threads=threads, window=window, rate_krps=rate_krps,
            rep=rep, client_json=client_json, host_json=host_json, card_json=card_json,
            pool_avail_pre=pool_avail_pre, tad_s0=tad_s0, tad_s1=tad_s1,
            cp_out=cp_out, cp_err=cp_err, pmu_dur=pmu_dur, smt_json=smt_json,
        )

    def _assemble_record(
        self, group, topo, card_mode, rx_engine, rx_opt, wc_fence, rx_batch,
        workload_mode, client_mode, workload, umwait, umwait_spin, umwait_tsc,
        app_rounds, rx_demux, verify_rx, dst_ip_only, cqe_compress,
        threads, window, rate_krps, rep, client_json, host_json, card_json,
        pool_avail_pre, tad_s0, tad_s1, cp_out, cp_err, pmu_dur, smt_json
    ):
        card_json["rx_pool_avail_pre"] = pool_avail_pre
        card_json["rx_pool_run_delta"] = (
            pool_avail_pre - card_json.get("rx_pool_avail_now", 0)
            if card_mode != "synth-rx" else 0
        )

        tad_delta, tad_min_pct = {}, 100.0
        for k in tad_s1:
            if k in tad_s0:
                tad_delta[k] = tad_s1[k]["val"] - tad_s0[k]["val"]
                tad_min_pct = min(tad_min_pct, tad_s1[k]["pct"])

        card_core_pmu = json.loads(cp_out.strip()) if cp_out.strip().startswith("{") else {"err": cp_err}
        if client_mode == "synth":
            eff_mrps = host_json.get("rx_mpps", 0.0)
        else:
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

        hpmu = host_json.get("pmu") or {}
        ghz = round(hpmu.get("ghz", 0.0), 3)
        min_host_ghz = ghz
        host_per_cpu = {
            f"cpu{hpmu.get('cpu', 40)}": {
                "ghz": ghz,
                "cycles": hpmu.get("cycles", 0),
                "ref_cycles": hpmu.get("ref_cycles", 0),
            }
        }
        host_pmu_min_pct = hpmu.get("min_running_pct", 0.0)
        dt_s = max(host_json.get("dt_s", 1.0), 1e-6)
        mips = round(hpmu.get("instructions", 0) / dt_s / 1e6, 2)
        active_cyc_per_pkt = round(host_json.get("busy_ns_per_pkt", 0.0) * hpmu.get("ghz", min_host_ghz), 2)
        eff_active_busy_pct = round(host_json.get("busy_ns_per_pkt", 0.0) * eff_mrps * 0.1, 2)
        return {
            "ts": time.time(),
            "group": group,
            "topo": topo,
            "card_mode": card_mode,
            "rx_engine": rx_engine,
            "rx_opt": rx_opt,
            "rx_notify": rx_opt_to_notify(rx_opt),
            "wc_fence": wc_fence,
            "rx_batch": rx_batch,
            "workload_mode": workload_mode,
            "client_mode": client_mode,
            "workload": workload,
            "umwait": umwait,
            "umwait_spin": umwait_spin,
            "umwait_tsc": umwait_tsc,
            "app_rounds": app_rounds,
            "rx_demux": rx_demux,
            "verify_rx": verify_rx,
            "dst_ip_only": dst_ip_only,
            "cqe_compress": cqe_compress,
            "threads": threads,
            "window": window,
            "rate_krps": rate_krps,
            "rep": rep,
            "eff_mrps": round(eff_mrps, 4),
            "eff_active_busy_pct": eff_active_busy_pct,
            "active_cyc_per_pkt": active_cyc_per_pkt,
            "host_mips": mips,
            "host_min_ghz": min_host_ghz,
            "host_pmu_min_pct": round(host_pmu_min_pct, 2),
            "client": client_json,
            "host": host_json,
            "host_per_cpu": host_per_cpu,
            "card": card_json,
            "card_tad_delta": tad_delta,
            "card_tad_min_pct": round(tad_min_pct, 2),
            "card_core_pmu": card_core_pmu,
            "card_core_per_rpc": card_core_per_rpc,
            "card_group_per_rpc": card_group_per_rpc,
            "smt_sibling": smt_json,
        }

def check_clean(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    errs = []
    if c is not None:
        if c.get("rc", 0) != 0: errs.append(f"client.rc={c.get('rc')}")
        if c.get("merc_rx_crc_err_delta", 0) != 0: errs.append(f"phy.rx_crc_err={c.get('merc_rx_crc_err_delta')}")
        if c.get("merc_rx_discards_delta", 0) != 0: errs.append(f"phy.rx_discards={c.get('merc_rx_discards_delta')}")
        for fld in ("bad", "corrupt", "misrouted", "csum_err", "lost", "torn", "send_err"):
            if c.get(fld, 0) != 0: errs.append(f"client.{fld}={c.get(fld)}")
        if rec["client_mode"] == "poisson" and rec["rate_krps"] > 0:
            offered = rec["rate_krps"] / 1000.0
            rel_err = abs(rec["eff_mrps"] - offered) / offered
            if rel_err > 0.03:
                errs.append(f"poisson.rate_err={rel_err*100:.2f}% (got={rec['eff_mrps']:.2f}, off={offered:.2f})")
        if rec["workload_mode"] == "maglev" and c.get("done", 0) >= 1000:
            if rec["workload"] == "cached" and h.get("flow_hit_pct", 0.0) < 99.9:
                errs.append(f"cached.hit_pct={h.get('flow_hit_pct')}")
            if rec["workload"] == "synflood" and h.get("flow_hit_pct", 100.0) > 0.6:
                errs.append(f"synflood.hit_pct={h.get('flow_hit_pct')}")
    for fld in ("bad", "torn", "minor_pf", "major_pf"):
        if h.get(fld, 0) != 0: errs.append(f"host.{fld}={h.get(fld)}")
    if rec["client_mode"] == "txonly":
        if abs(k.get("eth_rx_pkts", 0) - h.get("rx_rpcs", 0)) > 1024:
            errs.append(f"txonly.rx_mismatch(card={k.get('eth_rx_pkts')},host={h.get('rx_rpcs')})")
    if rec["card_mode"] != "synth-rx":
        for fld in ("bad_wire", "eth_tx_drops", "eth_oerrors", "eth_rx_nombuf", "rx_fatal_err", "eth_imissed", "eth_ierrors"):
            if k.get(fld, 0) != 0: errs.append(f"card.{fld}={k.get(fld)}")
        if abs(k.get("rx_pool_run_delta", 0)) > 64:
            errs.append(f"npa.run_delta={k.get('rx_pool_run_delta')}")
    if rec["umwait"] == "off" and rec.get("host_min_ghz", 0) < 3.85:
        errs.append(f"host_min_ghz={rec.get('host_min_ghz')}")
    hp = h.get("pmu") or {}
    if (rec.get("card_tad_min_pct", 0) < 99.9 or
        rec.get("card_core_pmu", {}).get("min_pct", 0) < 99.9 or
        rec.get("host_pmu_min_pct", 0) < 99.9 or
        hp.get("min_running_pct", 0) < 99.9):
        errs.append(
            f"pmu_pct={rec.get('card_tad_min_pct')}/{rec.get('card_core_pmu',{}).get('min_pct')}/{rec.get('host_pmu_min_pct')}/{hp.get('min_running_pct')}"
        )
    return errs

def fmt_summary(rec):
    c, h, k = rec["client"], rec["host"], rec["card"]
    hp = h.get("pmu") or {}
    p_str = f"p50={c.get('p50_us',0):5.2f} p99={c.get('p99_us',0):5.2f}" if (c and rec["client_mode"] not in ("synth", "txonly")) else "rx-sink        "
    smt_str = f" smt={rec['smt_sibling']['mops']:6.1f}M" if rec.get("smt_sibling") and "mops" in rec["smt_sibling"] else ""
    tag = f"{rec['rx_opt']}"
    if rec["wc_fence"] != "dmb": tag += f"/{rec['wc_fence']}"
    if rec["rx_demux"]: tag += "+dmx"
    if rec["verify_rx"]: tag += "+vrf"
    if rec["app_rounds"] > 0: tag += f"+a{rec['app_rounds']}"
    if rec["umwait"] != "off": tag += f"+{rec['umwait']}({rec['umwait_tsc']})"
    return (
        f"{rec['group']:10s} {rec['topo']:9s} {tag:24s} {rec['workload']:8s} r={rec['rep']} | "
        f"{rec['eff_mrps']:6.2f}M | {p_str} | "
        f"act%={rec.get('eff_active_busy_pct', h.get('active_busy_pct',0)):5.1f} actC={rec['active_cyc_per_pkt']:5.1f} "
        f"totC={hp.get('cycles_per_pkt',0):5.1f} I={hp.get('instr_per_pkt',0):5.1f} "
        f"LD={hp.get('loads_per_pkt',0):4.1f} ST={hp.get('stores_per_pkt',0):4.1f} "
        f"SF={hp.get('ld_blocks_sf_per_pkt',0):4.2f} MIPS={rec['host_mips']:7.1f} "
        f"ghz={hp.get('ghz',0):4.2f}{smt_str}"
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

def is_retryable_phy_crc(rec, errs):
    if not errs:
        return False
    if all(e.startswith("poisson.rate_err=") or e.startswith("pmu_pct=") for e in errs):
        return True
    if rec.get("client_mode") == "txonly" and all(e.startswith("txonly.rx_mismatch") or e.startswith("host.torn=") for e in errs):
        return True
    c, k = rec.get("client"), rec.get("card")
    if c is None or k is None:
        return False
    allowed_prefixes = ("client.rc=1", "phy.rx_crc_err=", "client.lost=")
    if all(any(e.startswith(p) for p in allowed_prefixes) for e in errs):
        if 0 < c.get("lost", 0) <= 4 and k.get("eth_tx_pkts", -1) == c.get("sent", -2):
            return True
    return False

def run_case_with_retry(h, spec, rep, seed_base, max_retries=4):
    kind = spec["kind"]
    for attempt in range(max_retries + 1):
        seed = seed_base + rep * 17 + attempt * 997
        if kind == "synth":
            rec = h.run_synth(
                group=spec["group"], topo=spec["topo"], rx_opt=spec["rx_opt"],
                wc_fence=spec.get("wc_fence", "dmb"), rx_batch=spec.get("rx_batch", 64),
                app_rounds=spec.get("app_rounds", 0), rx_demux=spec.get("rx_demux", False),
                verify_rx=spec.get("verify_rx", False),
                warmup_ms=spec.get("warmup_ms", 400), duration_ms=spec.get("duration_ms", 1400),
                rep=rep,
            )
        else:
            rec = h.run_wire(
                group=spec["group"], topo=spec["topo"], rx_engine=spec.get("rx_engine", "s3l-compact"),
                rx_opt=spec["rx_opt"], wc_fence=spec.get("wc_fence", "dmb"), rx_batch=spec.get("rx_batch", 64),
                workload_mode=spec.get("workload_mode", "maglev"),
                client_mode=spec.get("client_mode", "closed"),
                workload=spec.get("workload", "cached"),
                umwait=spec.get("umwait", "off"),
                umwait_spin=spec.get("umwait_spin", 0),
                umwait_tsc=spec.get("umwait_tsc", 90000),
                app_rounds=spec.get("app_rounds", 0),
                rx_demux=spec.get("rx_demux", False),
                verify_rx=spec.get("verify_rx", False),
                dst_ip_only=spec.get("dst_ip_only", False),
                cqe_compress=spec.get("cqe_compress", True),
                threads=spec.get("threads", 16),
                window=spec.get("window", 3072),
                rate_krps=spec.get("rate_krps", 0.0),
                warmup_ms=spec.get("warmup_ms", 400),
                duration_ms=spec.get("duration_ms", 1400),
                seed=seed, rep=rep,
                smt_co_run=spec.get("smt_co_run", False),
            )
        errs = check_clean(rec)
        if not errs or not is_retryable_phy_crc(rec, errs) or attempt == max_retries:
            return rec, errs
        print(f"  [retry {attempt+1}/{max_retries}] transient {errs}", flush=True)
        if rec.get("client_mode") == "txonly":
            h.stop_card()
        time.sleep(0.25)
    return rec, errs

def stage0b_cases():
    return [
        {"kind": "wire", "group": "S0b_w8", "topo": "rx_8", "rx_opt": "r0", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_w8", "topo": "rx_8", "rx_opt": "r1", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_w8", "topo": "rx_8", "rx_opt": "r2", "wc_fence": "dmb", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "verify_rx": True, "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_w8", "topo": "rx_8", "rx_opt": "r2", "wc_fence": "dmb", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_w8", "topo": "rx_8", "rx_opt": "r4", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "rx_demux": True, "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "synth", "group": "S0b_s3", "topo": "synth_4",   "rx_opt": "r0", "app_rounds": 3, "duration_ms": 1200},
        {"kind": "synth", "group": "S0b_s3", "topo": "synth_4",   "rx_opt": "r1", "app_rounds": 3, "duration_ms": 1200},
        {"kind": "synth", "group": "S0b_s3", "topo": "synth_4",   "rx_opt": "r2", "app_rounds": 3, "duration_ms": 1200},
        {"kind": "synth", "group": "S0b_s3", "topo": "synth_4c1", "rx_opt": "r2", "app_rounds": 3, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e0", "topo": "split_8_4", "rx_opt": "r0", "workload": "cached",   "app_rounds": 0, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e0", "topo": "split_8_4", "rx_opt": "r4", "workload": "cached",   "app_rounds": 0, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e2", "topo": "split_8_4", "rx_opt": "r0", "workload": "cached",   "app_rounds": 2, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e2", "topo": "split_8_4", "rx_opt": "r1", "workload": "cached",   "app_rounds": 2, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e2", "topo": "split_8_4", "rx_opt": "r2", "workload": "cached",   "app_rounds": 2, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e2", "topo": "split_8_4", "rx_opt": "r4", "workload": "cached",   "app_rounds": 2, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e2s","topo": "split_8_4", "rx_opt": "r0", "workload": "synflood", "app_rounds": 2, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0b_e2s","topo": "split_8_4", "rx_opt": "r4", "workload": "synflood", "app_rounds": 2, "window": 3072, "duration_ms": 1200},
    ]

def stage0_cases():
    return [
        # --- Axis 1A: Synth-RX bit-exactness + zero-tear verify (`dmb` vs `dsb`) + saturation check ---
        {"kind": "synth", "group": "S0_A1_vrf", "topo": "synth_4",   "rx_opt": "r0", "verify_rx": True, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_vrf", "topo": "synth_4",   "rx_opt": "r1", "verify_rx": True, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_vrf", "topo": "synth_4",   "rx_opt": "r2", "wc_fence": "dmb", "verify_rx": True, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_vrf", "topo": "synth_4",   "rx_opt": "r2", "wc_fence": "dsb", "verify_rx": True, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_raw", "topo": "synth_4",   "rx_opt": "r0", "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_raw", "topo": "synth_4",   "rx_opt": "r1", "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_raw", "topo": "synth_4",   "rx_opt": "r2", "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_raw", "topo": "synth_8",   "rx_opt": "r2", "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_raw", "topo": "synth_4c1", "rx_opt": "r2", "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_sat", "topo": "synth_4",   "rx_opt": "r0", "app_rounds": 1, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_sat", "topo": "synth_4",   "rx_opt": "r1", "app_rounds": 1, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_sat", "topo": "synth_4",   "rx_opt": "r2", "app_rounds": 1, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_dmx", "topo": "synth_4",   "rx_opt": "r2", "rx_demux": True, "duration_ms": 1200},
        {"kind": "synth", "group": "S0_A1_dmx", "topo": "synth_4",   "rx_opt": "r4", "rx_demux": True, "duration_ms": 1200},
        # --- Axis 1B: Real 100GbE Wire RX-only (`txonly`) + zero-tear verify ---
        {"kind": "wire", "group": "S0_A1_w", "topo": "rx_4", "rx_opt": "r0", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A1_w", "topo": "rx_4", "rx_opt": "r2", "wc_fence": "dmb", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "verify_rx": True, "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A1_w", "topo": "rx_4", "rx_opt": "r2", "wc_fence": "dmb", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A1_w", "topo": "rx_4", "rx_opt": "r4", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "rx_demux": True, "threads": 16, "window": 1024, "cqe_compress": False, "duration_ms": 1200},
        # --- Axis 2: E2E Maglev (`R0 -> R1 -> R2 -> R4` + `app_rounds=0,1` + `Cached/SYN` + Poisson 60M + 1-ring `s4_1_3_4`) ---
        {"kind": "wire", "group": "S0_A2_c0", "topo": "split_4_4", "rx_opt": "r0", "workload": "cached",   "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_c0", "topo": "split_4_4", "rx_opt": "r1", "workload": "cached",   "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_c0", "topo": "split_4_4", "rx_opt": "r2", "workload": "cached",   "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_c0", "topo": "split_4_4", "rx_opt": "r4", "workload": "cached",   "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_s0", "topo": "split_4_4", "rx_opt": "r4", "workload": "synflood", "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_a1", "topo": "split_4_4", "rx_opt": "r0", "workload": "cached",   "app_rounds": 1, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_a1", "topo": "split_4_4", "rx_opt": "r2", "workload": "cached",   "app_rounds": 1, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_a1", "topo": "split_4_4", "rx_opt": "r4", "workload": "cached",   "app_rounds": 1, "window": 3072, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_p60","topo": "split_4_4", "rx_opt": "r0", "client_mode": "poisson", "workload": "cached", "rate_krps": 60000.0, "window": 2048, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_p60","topo": "split_4_4", "rx_opt": "r4", "client_mode": "poisson", "workload": "cached", "rate_krps": 60000.0, "window": 2048, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A2_r3", "topo": "s4_1_3_4",  "rx_opt": "r2", "workload": "cached",   "window": 1536, "duration_ms": 1200},
        # --- Axis 3 & 4: `R5` (`UMWAIT` vs `TPAUSE C0.1/C0.2`) + `W = 1` Latency (`s3d_compact`) ---
        {"kind": "wire", "group": "S0_A3_10", "topo": "split_1_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "client_mode": "poisson", "workload": "cached", "rate_krps": 10000.0, "threads": 8, "window": 1024, "cqe_compress": False, "umwait": "off",        "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A3_10", "topo": "split_1_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "client_mode": "poisson", "workload": "cached", "rate_krps": 10000.0, "threads": 8, "window": 1024, "cqe_compress": False, "umwait": "c02",        "umwait_tsc": 90000, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A3_10", "topo": "split_1_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "client_mode": "poisson", "workload": "cached", "rate_krps": 10000.0, "threads": 8, "window": 1024, "cqe_compress": False, "umwait": "tpause-c02", "umwait_tsc": 2200,  "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A3_smt","topo": "split_1_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "client_mode": "poisson", "workload": "cached", "rate_krps": 10000.0, "threads": 8, "window": 1024, "cqe_compress": False, "umwait": "off",        "smt_co_run": True, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A3_smt","topo": "split_1_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "client_mode": "poisson", "workload": "cached", "rate_krps": 10000.0, "threads": 8, "window": 1024, "cqe_compress": False, "umwait": "tpause-c02", "umwait_tsc": 2200, "smt_co_run": True, "duration_ms": 1200},
        {"kind": "wire", "group": "S0_A4_w1", "topo": "split_4_4", "rx_engine": "s3d-compact", "rx_opt": "r0", "threads": 1, "window": 1, "cqe_compress": False, "duration_ms": 1000},
        {"kind": "wire", "group": "S0_A4_w1", "topo": "split_4_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "wc_fence": "dmb", "threads": 1, "window": 1, "cqe_compress": False, "duration_ms": 1000},
        {"kind": "wire", "group": "S0_A4_w1", "topo": "split_4_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "wc_fence": "dsb", "threads": 1, "window": 1, "cqe_compress": False, "duration_ms": 1000},
        {"kind": "wire", "group": "S0_A4_w1", "topo": "split_4_4", "rx_engine": "s3d-compact", "rx_opt": "r4", "threads": 1, "window": 1, "cqe_compress": False, "duration_ms": 1000},
        {"kind": "wire", "group": "S0_A4_w1", "topo": "split_1_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "umwait": "c02", "umwait_tsc": 90000, "threads": 1, "window": 1, "cqe_compress": False, "duration_ms": 1000},
        {"kind": "wire", "group": "S0_A4_w1", "topo": "split_1_4", "rx_engine": "s3d-compact", "rx_opt": "r2", "umwait": "tpause-c02", "umwait_tsc": 2200, "threads": 1, "window": 1, "cqe_compress": False, "duration_ms": 1000},
    ]

def main_cases():
    cases = []
    # =========================================================================
    # AXIS 1: Pure Host RX-Only Ceiling (`--workload-mode rx-sink`, ZERO TX)
    # =========================================================================
    # 1A-i: Synth-RX `app_rounds = 0` (PCIe Gen5 x4 `174.7-177.5 Mpps` ceiling)
    for opt in ("r0", "r1", "r2"):
        cases.append({"kind": "synth", "group": "A1_s0", "topo": "synth_4", "rx_opt": opt})
    cases.append({"kind": "synth", "group": "A1_s0",    "topo": "synth_4",   "rx_opt": "r2", "wc_fence": "dsb"})
    cases.append({"kind": "synth", "group": "A1_s0_r3", "topo": "synth_8",   "rx_opt": "r2"})
    cases.append({"kind": "synth", "group": "A1_s0_r3", "topo": "synth_4c1", "rx_opt": "r2"})
    cases.append({"kind": "synth", "group": "A1_s0_r3", "topo": "synth_1",   "rx_opt": "r2"})
    # 1A-ii: Synth-RX CPU-saturated (`app_rounds = 3`, 99.4% busy, 0 empty polls -> pure PMU delta)
    for opt in ("r0", "r1", "r2"):
        cases.append({"kind": "synth", "group": "A1_s3", "topo": "synth_4", "rx_opt": opt, "app_rounds": 3})
    cases.append({"kind": "synth", "group": "A1_s3_r3", "topo": "synth_8",   "rx_opt": "r2", "app_rounds": 3})
    cases.append({"kind": "synth", "group": "A1_s3_r3", "topo": "synth_4c1", "rx_opt": "r2", "app_rounds": 3})
    # 1A-iii: Synth-RX `--rx-demux` hash isolation (`R2` SW jhash vs `R4` HW RSS tag)
    cases.append({"kind": "synth", "group": "A1_dmx", "topo": "synth_4", "rx_opt": "r2", "rx_demux": True})
    cases.append({"kind": "synth", "group": "A1_dmx", "topo": "synth_4", "rx_opt": "r4", "rx_demux": True})
    # 1B: Real 100GbE Wire RX-only (`mercury txonly --threads 8`, ~98.4 Mpps, ZERO `eth_imissed`!)
    for opt in ("r0", "r1", "r2"):
        cases.append({"kind": "wire", "group": "A1_wire", "topo": "rx_4", "rx_opt": opt, "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "threads": 8, "window": 1024, "cqe_compress": False})
    cases.append({"kind": "wire", "group": "A1_wire", "topo": "rx_8", "rx_opt": "r2", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "threads": 8, "window": 1024, "cqe_compress": False})
    cases.append({"kind": "wire", "group": "A1_wdmx", "topo": "rx_4", "rx_opt": "r2", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "rx_demux": True, "threads": 8, "window": 1024, "cqe_compress": False})
    cases.append({"kind": "wire", "group": "A1_wdmx", "topo": "rx_4", "rx_opt": "r4", "workload_mode": "rx-sink", "client_mode": "txonly", "workload": "synflood", "rx_demux": True, "threads": 8, "window": 1024, "cqe_compress": False})

    # =========================================================================
    # AXIS 2: Real 100GbE E2E Stateful Maglev (`H = 1 cpu40`, `CC = 1`)
    # =========================================================================
    # 2A: Fixed-Rate Open-Loop Poisson (`40 / 60 / 80 Mpps`, `Cached`, `split_4_4`, `W = 2048`)
    for rate in (40000.0, 60000.0, 80000.0):
        for opt in ("r0", "r1", "r2", "r4"):
            cases.append({
                "kind": "wire", "group": f"A2_p{int(rate/1000)}", "topo": "split_4_4",
                "rx_opt": opt, "client_mode": "poisson", "workload": "cached",
                "rate_krps": rate, "threads": 16, "window": 2048, "cqe_compress": True,
            })
    # 2A-R3: Ring count at fixed 40 Mpps (unsaturated 8->4->1!) & 60 Mpps (`W = 1536`)
    for topo in ("split_8_4", "split_4_4", "split_1_4", "s4_1_3_4"):
        cases.append({
            "kind": "wire", "group": "A2_r3_p40", "topo": topo, "rx_opt": "r2",
            "client_mode": "poisson", "workload": "cached",
            "rate_krps": 40000.0, "threads": 16, "window": 1536, "cqe_compress": True,
        })
    for topo in ("split_8_4", "split_4_4", "s4_1_3_4"):
        cases.append({
            "kind": "wire", "group": "A2_r3_p60", "topo": topo, "rx_opt": "r2",
            "client_mode": "poisson", "workload": "cached",
            "rate_krps": 60000.0, "threads": 16, "window": 1536, "cqe_compress": True,
        })
    # 2B: Full-Rate Closed-Loop (`app_rounds = 0`, `split_8_4`, `W = 3072`, `Cached` & `SYN Flood`)
    for opt in ("r0", "r1", "r2", "r4"):
        cases.append({"kind": "wire", "group": "A2_e0_c", "topo": "split_8_4", "rx_opt": opt, "workload": "cached", "app_rounds": 0, "window": 3072, "cqe_compress": True})
    for opt in ("r0", "r2", "r4"):
        cases.append({"kind": "wire", "group": "A2_e0_s", "topo": "split_8_4", "rx_opt": opt, "workload": "synflood", "app_rounds": 0, "window": 3072, "cqe_compress": True})
    # 2C: CPU-Saturated Compute-Headroom De-Masking (`split_8_4`, `W = 2048`, 0 `rx_discards`)
    for opt in ("r0", "r1", "r2", "r4"):
        cases.append({"kind": "wire", "group": "A2_e4_c", "topo": "split_8_4", "rx_opt": opt, "workload": "cached", "app_rounds": 4, "window": 2048, "cqe_compress": True})
    for opt in ("r0", "r2", "r4"):
        cases.append({"kind": "wire", "group": "A2_e2_s", "topo": "split_8_4", "rx_opt": opt, "workload": "synflood", "app_rounds": 2, "window": 2048, "cqe_compress": True})

    # =========================================================================
    # AXIS 3: `R5` Low/Medium-Load Idle Occupancy (`1 / 10 / 20 Mpps`, `split_1_4`)
    # =========================================================================
    for rate, pairs in (
        (1000.0,  (("off", 90000), ("c01", 90000), ("c02", 90000), ("tpause-c01", 2200), ("tpause-c02", 2200), ("tpause-c02", 11000))),
        (10000.0, (("off", 90000), ("c01", 90000), ("c02", 90000), ("tpause-c01", 2200), ("tpause-c02", 2200), ("tpause-c02", 11000))),
        (20000.0, (("off", 90000), ("c02", 90000), ("tpause-c02", 2200), ("tpause-c02", 11000))),
    ):
        thr = 4 if rate <= 1000.0 else 8
        for um, tsc in pairs:
            cases.append({
                "kind": "wire", "group": f"A3_p{int(rate/1000)}", "topo": "split_1_4",
                "rx_engine": "s3d-compact", "rx_opt": "r2",
                "client_mode": "poisson", "workload": "cached",
                "rate_krps": rate, "threads": thr, "window": 1024, "cqe_compress": False,
                "umwait": um, "umwait_tsc": tsc,
            })
    # 3B: Co-scheduled SMT sibling `cpu104` physical-core compute reclamation at `1` & `10 Mpps`
    for rate in (1000.0, 10000.0):
        thr = 4 if rate <= 1000.0 else 8
        for um, tsc in (("off", 90000), ("c02", 90000), ("tpause-c02", 2200), ("tpause-c02", 11000)):
            cases.append({
                "kind": "wire", "group": f"A3_smt{int(rate/1000)}", "topo": "split_1_4",
                "rx_engine": "s3d-compact", "rx_opt": "r2",
                "client_mode": "poisson", "workload": "cached",
                "rate_krps": rate, "threads": thr, "window": 1024, "cqe_compress": False,
                "umwait": um, "umwait_tsc": tsc, "smt_co_run": True,
            })

    # =========================================================================
    # AXIS 4: `W = 1` Unloaded E2E Latency (`T = 1, W = 1, CC = 0, s3d_compact`)
    # =========================================================================
    w1_specs = [
        ("split_4_4", "r0", "dmb", "off",        90000),
        ("split_4_4", "r1", "dmb", "off",        90000),
        ("split_4_4", "r2", "dmb", "off",        90000),
        ("split_4_4", "r2", "dsb", "off",        90000),
        ("split_4_4", "r4", "dmb", "off",        90000),
        ("split_8_4", "r2", "dmb", "off",        90000),
        ("split_1_4", "r2", "dmb", "off",        90000),
        ("split_1_4", "r2", "dmb", "c01",        90000),
        ("split_1_4", "r2", "dmb", "c02",        90000),
        ("split_1_4", "r2", "dmb", "tpause-c01", 2200),
        ("split_1_4", "r2", "dmb", "tpause-c02", 2200),
        ("split_1_4", "r2", "dmb", "tpause-c02", 11000),
    ]
    for topo, opt, fence, um, tsc in w1_specs:
        cases.append({
            "kind": "wire", "group": "A4_w1", "topo": topo, "rx_engine": "s3d-compact",
            "rx_opt": opt, "wc_fence": fence, "umwait": um, "umwait_tsc": tsc,
            "workload": "cached", "threads": 1, "window": 1, "cqe_compress": False,
            "warmup_ms": 300, "duration_ms": 1000,
        })
    return cases

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", choices=["stage0", "stage0b", "main", "smt_solo", "restore"], required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--resume", action="store_true")
    args = ap.parse_args()

    if args.stage == "smt_solo":
        ensure_smt_bench()
        vals = []
        for r in range(args.reps):
            o = json.loads(sh([SMT_BENCH_BIN, "104", "1000"]).stdout.strip())
            vals.append(o)
            print(f"SMT solo rep={r}: {o['mops']:.2f} Mops/s", flush=True)
        (LOG_DIR / "smt_solo.json").write_text(json.dumps(vals, indent=2))
        return

    h = Harness()
    if args.stage == "restore":
        out = restore_card(h)
        print(out, flush=True)
        ed0 = read_edac()
        print("Waiting 22 s for delayed EDAC/SEI settle...", flush=True)
        time.sleep(22.0)
        ed1 = read_edac()
        env_pre_path = LOG_DIR / "env_pre.json"
        env_pre_edac = json.loads(env_pre_path.read_text()).get("edac") if env_pre_path.exists() else None
        audit = {
            "ts": time.time(),
            "restore_out": out,
            "edac_t0": ed0,
            "edac_t22": ed1,
            "equal": (ed0 == ed1),
            "equal_to_env_pre": (env_pre_edac == ed1) if env_pre_edac is not None else None,
        }
        (LOG_DIR / "restore_audit.json").write_text(json.dumps(audit, indent=2))
        print(f"EDAC equal={audit['equal']} equal_to_env_pre={audit['equal_to_env_pre']}", flush=True)
        if not audit["equal"] or audit["equal_to_env_pre"] is False:
            sys.exit(1)
        return

    # Save pre-run env snapshot if not present
    env_pre_path = LOG_DIR / "env_pre.json"
    if not env_pre_path.exists():
        env_pre = {
            "ts": time.time(),
            "edac": read_edac(),
            "host_cpu40_gov": pathlib.Path("/sys/devices/system/cpu/cpu40/cpufreq/scaling_governor").read_text().strip(),
            "host_cpu104_gov": pathlib.Path("/sys/devices/system/cpu/cpu104/cpufreq/scaling_governor").read_text().strip(),
        }
        env_pre_path.write_text(json.dumps(env_pre, indent=2))
        print("Saved env_pre.json (EDAC baseline locked)", flush=True)

    if args.stage in ("stage0", "stage0b"):
        ensure_smt_bench()
        solo = json.loads(sh([SMT_BENCH_BIN, "104", "1000"]).stdout.strip())
        print(f"[{args.stage}] cpu104 solo baseline: {solo['mops']:.2f} Mops/s", flush=True)
        cases = stage0_cases() if args.stage == "stage0" else stage0b_cases()
        out_recs = []
        failed = 0
        try:
            for idx, spec in enumerate(cases):
                rec, errs = run_case_with_retry(h, spec, rep=0, seed_base=28500 + idx * 31)
                rec["clean"] = (len(errs) == 0)
                rec["errs"] = errs
                out_recs.append(rec)
                status = "PASS" if not errs else f"FAIL({','.join(errs)})"
                print(f"[{idx+1:02d}/{len(cases):02d}] {status:10s} | {fmt_summary(rec)}", flush=True)
                if errs:
                    failed += 1
        finally:
            h.stop_card()
        out_name = "stage0_gate.json" if args.stage == "stage0" else "stage0b_gate.json"
        (LOG_DIR / out_name).write_text(json.dumps({"smt_solo": solo, "runs": out_recs}, indent=2))
        print(f"\n=== {args.stage.upper()} COMPLETE: {len(out_recs)-failed}/{len(out_recs)} PASS ===", flush=True)
        if failed > 0:
            sys.exit(1)
        return

    if args.stage == "main":
        ensure_smt_bench()
        solo_vals = [json.loads(sh([SMT_BENCH_BIN, "104", "1000"]).stdout.strip()) for _ in range(args.reps)]
        (LOG_DIR / "smt_solo.json").write_text(json.dumps(solo_vals, indent=2))
        print(f"[Main] cpu104 solo baselines: {[round(x['mops'],2) for x in solo_vals]} Mops/s", flush=True)

        cases = main_cases()
        runs_path = LOG_DIR / "runs.jsonl"
        done_keys = set()
        if args.resume and runs_path.exists():
            for ln in runs_path.read_text().splitlines():
                if ln.strip():
                    r = json.loads(ln)
                    done_keys.add((
                        r["group"], r["topo"], r["rx_engine"], r["rx_opt"], r["wc_fence"],
                        r["workload_mode"], r["client_mode"], r["workload"],
                        r["umwait"], r["umwait_tsc"], r["app_rounds"], r["rx_demux"],
                        r["window"], r["rate_krps"], bool(r.get("smt_sibling")), r["rep"]
                    ))
            print(f"[Main] resuming: {len(done_keys)} runs already complete", flush=True)
        elif not args.resume and runs_path.exists():
            runs_path.unlink()

        total = len(cases) * args.reps
        done_n = len(done_keys)
        failed = 0
        try:
            for rep in range(args.reps):
                # Interleave across reps (reverse order on odd reps to cancel any thermal/drift bias)
                order = list(enumerate(cases))
                if rep % 2 == 1:
                    order.reverse()
                for idx, spec in order:
                    key = (
                        spec["group"], spec["topo"], spec.get("rx_engine", "s3l-compact"),
                        spec["rx_opt"], spec.get("wc_fence", "dmb"),
                        "rx-sink" if spec["kind"] == "synth" else spec.get("workload_mode", "maglev"),
                        "synth" if spec["kind"] == "synth" else spec.get("client_mode", "closed"),
                        "synth_cached" if spec["kind"] == "synth" else spec.get("workload", "cached"),
                        spec.get("umwait", "off"), spec.get("umwait_tsc", 90000),
                        spec.get("app_rounds", 0), spec.get("rx_demux", False),
                        0 if spec["kind"] == "synth" else spec.get("window", 3072),
                        spec.get("rate_krps", 0.0), spec.get("smt_co_run", False), rep
                    )
                    if key in done_keys:
                        continue
                    rec, errs = run_case_with_retry(h, spec, rep=rep, seed_base=30000 + idx * 53)
                    done_n += 1
                    status = "PASS" if not errs else f"FAIL({','.join(errs)})"
                    print(f"[{done_n:03d}/{total:03d}] {status:10s} | {fmt_summary(rec)}", flush=True)
                    if errs:
                        failed += 1
                        with open(LOG_DIR / "failed_runs.jsonl", "a") as ff:
                            ff.write(json.dumps({"errs": errs, "rec": rec}) + "\n")
                    else:
                        with open(runs_path, "a") as rf:
                            rf.write(json.dumps(rec) + "\n")
        finally:
            h.stop_card()
        print(f"\n=== MAIN MATRIX COMPLETE: done={done_n}/{total}, failed={failed} ===", flush=True)
        if failed > 0:
            sys.exit(1)

if __name__ == "__main__":
    main()
