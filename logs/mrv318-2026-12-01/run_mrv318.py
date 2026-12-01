#!/usr/bin/python3
"""MRV-318: Per-request service-time fairness sweep (0 / 100 ns / 1 us / 10 us).

Shows where Receiver-Side Batching (DirectPush) holds its throughput & tail-latency advantage
and where Amdahl's Law converges the throughput speedup to 1.0x as per-request service time grows.
Fixed baseline: 64 B Raw Ethernet 100GbE (saturn CN106 + mercury CX-5), single host core H=1 (cpu40).
"""
import json, pathlib, socket, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell")
LOG_DIR = REPO / "logs" / "mrv318-2026-12-01"
LOG_DIR.mkdir(parents=True, exist_ok=True)
RUNS_PATH = LOG_DIR / "runs.jsonl"

HOST_BIN = str(REPO / "testbed/target/release/mrv297_host")
CARD_BIN = "/root/bench/mrv297_card"
MERC_BIN = "/home/hongtao/.local/bin/mrv-raw-client"

HOST_CTRL_PORT = 7561
CARD_SYNC_PORT = 7559
ETH_DEV = "0002:02:00.0"
SDP_DEV = "0002:01:00.2"

CARD_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "mercury"]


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


def read_merc_phy():
    r = ssh_merc("ethtool -S ens6f1np1 | grep -E 'rx_crc_errors_phy|rx_discards_phy'")
    d = {}
    for ln in r.stdout.splitlines():
        if ":" in ln:
            k, v = ln.split(":", 1)
            d[k.strip()] = int(v.strip())
    return d


class Harness:
    def __init__(self):
        self.card_key = None
        self.host_key = None
        self.host_proc = None

    def stop_host(self):
        if self.host_proc is not None:
            try:
                tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "QUIT", timeout=3.0)
            except Exception:
                pass
            try:
                self.host_proc.wait(timeout=5)
            except Exception:
                self.host_proc.kill()
                self.host_proc.wait(timeout=3)
            self.host_proc = None
        self.host_key = None
        sh(["pkill", "-x", "mrv297_host"], check=False)
        time.sleep(0.15)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m318 C-c 2>/dev/null || true; sleep 0.35; "
            "tmux kill-session -t m318 2>/dev/null || true; "
            "pkill -x mrv297_card 2>/dev/null || true; "
            "sleep 0.15; rm -f /dev/hugepages/m297*",
            check=False,
        )
        self.card_key = None

    def ensure(self, card_cfg, host_cfg):
        c_key = tuple(sorted(card_cfg.items()))
        h_key = (c_key, tuple(sorted(host_cfg.items())))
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
            mode = card_cfg["mode"]
            lcores = card_cfg["lcores"]
            eal_devs = f"-a {ETH_DEV}" if mode == "direct" else f"-a {ETH_DEV} -a {SDP_DEV}"
            flags = [
                f"--mode {mode}",
                f"--dyn-max {card_cfg.get('dyn_max', 64)}",
                f"--hold-batch-k {card_cfg.get('hold_batch_k', 0)}",
                f"--hold-timeout-us {card_cfg.get('hold_timeout_us', 50)}",
                f"--split-rx {card_cfg.get('split_rx', 0)}",
                f"--bar4-backoff-ns {card_cfg.get('bar4_backoff_ns', 0)}",
            ]
            cmd = f"{CARD_BIN} -l {lcores} {eal_devs} --file-prefix=m297 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m318_card.log; '
                f'tmux new-session -d -s m318 "{cmd} > /tmp/m318_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV282_CARD " /tmp/m318_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV282_CARD " /tmp/m318_card.log || (cat /tmp/m318_card.log; exit 1)'
            )
            time.sleep(0.5)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            mode = host_cfg["mode"]
            vf_dev = "0000:99:02.0"
            if mode == "sdp":
                vf_dev = "0000:99:02.0,rx_poll_mem=1,rx_poll_tail_off=112,ism_enable=1,allow_small_oq=1"
            app_flags = [
                "--mode", mode,
                "--workload", "bimodal",
                "--host-cores", "1",
                "--sdp-queues", "1",
                "--sdp-tx-policy", host_cfg.get("sdp_tx_policy", "batch-end"),
                "--short-ns", str(host_cfg["service_ns"]),
                "--long-ns", str(host_cfg["service_ns"]),
                "--pmu", "false",
            ]
            cmd = [
                HOST_BIN, "-l", "40", "-a", vf_dev,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m297h", "--",
            ] + app_flags
            log_path = pathlib.Path("/tmp/m318_host.log")
            with open(log_path, "w") as lf:
                self.host_proc = subprocess.Popen(cmd, stdout=lf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 25.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if "MRV282_HOST READY" in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            self.host_key = h_key

    def run_one(self, spec, rep=0, seed=31800):
        self.ensure(spec["card"], spec["host"])
        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        phy0 = read_merc_phy()

        c = spec["cli"]
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --workload echo "
            f"--threads {c['threads']} --window {c['window']} "
            f"--dur {c.get('dur', 0.8)} --warmup {c.get('warmup', 0.25)} "
            f"--rate-krps {c['rate_krps']} "
            f"--cqe-compress 0 --seed {seed} --sync-reset"
        )
        mp = subprocess.Popen(
            MERC_SSH + [mcmd],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, bufsize=1,
        )
        lines, t0, warm_seen = [], time.time(), False
        while time.time() - t0 < 30.0:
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
            raise RuntimeError(f"mercury failed before WARMUP_DONE:\n{''.join(lines)}{out}\n{err}")

        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET")
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        mp.stdin.write("GO\n")
        mp.stdin.flush()

        out, err = mp.communicate(timeout=60)
        if mp.returncode != 0:
            raise RuntimeError(f"mercury rc={mp.returncode}:\n{out}\n{err}")

        host_st = json.loads(tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "STATS"))
        card_st = json.loads(tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS"))
        phy1 = read_merc_phy()
        cli_lines = [ln for ln in (lines + out.splitlines()) if ln.strip().startswith("{")]
        cli_st = json.loads(cli_lines[-1])
        phy_delta = {k: phy1.get(k, 0) - phy0.get(k, 0) for k in phy1}
        return {
            "ts": time.time(),
            "rep": rep,
            "seed": seed,
            "arm": spec["arm"],
            "service_ns": spec["service_ns"],
            "point": spec["point"],
            "spec": spec,
            "client": cli_st,
            "host": host_st,
            "card": card_st,
            "merc_phy_delta": phy_delta,
        }


def is_clean(rec):
    c, k = rec["client"], rec["card"]
    for fld in ("bad", "lost"):
        if c.get(fld, 0) != 0:
            return False, f"cli.{fld}={c[fld]}"
    if c.get("done", 0) == 0:
        return False, "cli.done=0"
    for fld in ("rx_crc_errors_phy", "rx_discards_phy"):
        if rec["merc_phy_delta"].get(fld, 0) != 0:
            return False, f"phy.{fld}={rec['merc_phy_delta'][fld]}"
    for fld in ("eth_imissed", "eth_oerrors"):
        if k.get(fld, 0) != 0:
            return False, f"card.{fld}={k[fld]}"
    return True, ""


def build_specs():
    specs = []
    # Group by arm so card restarts are minimized (only 2 card configs total!)
    arms = [
        (
            "direct_rsb",
            {"mode": "direct", "lcores": "4-8", "split_rx": 4, "dyn_max": 64, "hold_batch_k": 0},
            lambda svc: {"mode": "direct", "service_ns": svc},
        ),
        (
            "sdp_immediate_b1",
            {"mode": "sdp", "lcores": "4", "split_rx": 0, "dyn_max": 64},
            lambda svc: {"mode": "sdp", "sdp_tx_policy": "immediate", "service_ns": svc},
        ),
        (
            "sdp_batch_end",
            {"mode": "sdp", "lcores": "4", "split_rx": 0, "dyn_max": 64},
            lambda svc: {"mode": "sdp", "sdp_tx_policy": "batch-end", "service_ns": svc},
        ),
    ]
    # Matched points per service_ns:
    # (point_name, threads, window, rate_krps)
    svc_points = {
        0: [
            ("w1", 1, 1, 0.0),
            ("mid_low", 8, 512, 2000.0),
            ("mid_high", 8, 512, 4000.0),
            ("sat", 16, 1024, 0.0),
        ],
        100: [
            ("w1", 1, 1, 0.0),
            ("mid_low", 8, 512, 1500.0),
            ("mid_high", 8, 512, 3000.0),
            ("sat", 8, 512, 0.0),
        ],
        1000: [
            ("w1", 1, 1, 0.0),
            ("mid_low", 4, 256, 400.0),
            ("mid_high", 4, 256, 700.0),
            ("sat", 4, 256, 0.0),
        ],
        10000: [
            ("w1", 1, 1, 0.0),
            ("mid_low", 2, 64, 50.0),
            ("mid_high", 2, 64, 80.0),
            ("sat", 2, 64, 0.0),
        ],
    }
    for arm_name, card_cfg, host_fn in arms:
        for svc_ns in [0, 100, 1000, 10000]:
            for pt_name, thr, win, r_krps in svc_points[svc_ns]:
                specs.append({
                    "arm": arm_name,
                    "service_ns": svc_ns,
                    "point": pt_name,
                    "card": card_cfg,
                    "host": host_fn(svc_ns),
                    "cli": {"threads": thr, "window": win, "rate_krps": r_krps, "dur": 0.8, "warmup": 0.25},
                })
    return specs


def main():
    if RUNS_PATH.exists():
        RUNS_PATH.unlink()
    specs = build_specs()
    h = Harness()
    recs = []
    try:
        for idx, sp in enumerate(specs):
            for rep in range(2):
                seed = 31800 + idx * 10 + rep
                for attempt in range(3):
                    rec = h.run_one(sp, rep=rep, seed=seed + attempt * 1000)
                    ok, reason = is_clean(rec)
                    if ok:
                        break
                    print(f"  [retry {attempt+1}] {sp['arm']} svc={sp['service_ns']}ns {sp['point']} r{rep}: {reason}", flush=True)
                else:
                    print(f"  [WARN unclean] {sp['arm']} svc={sp['service_ns']}ns {sp['point']} r{rep}: {reason}", flush=True)
                    rec["unclean_reason"] = reason
                recs.append(rec)
                with open(RUNS_PATH, "a") as f:
                    f.write(json.dumps(rec) + "\n")
                c, k = rec["client"], rec["card"]
                print(
                    f"[{idx+1:2d}/{len(specs)} r{rep}] {sp['arm']:17s} svc={sp['service_ns']:5d}ns {sp['point']:8s} "
                    f"ach={c['mpps']:6.3f}M p50={c['p50_us']:6.2f}us p99={c['p99_us']:7.2f}us avgK={k.get('avg_lmt_batch', 0.0):5.2f} "
                    f"clean={ok}",
                    flush=True,
                )
    finally:
        h.stop_card()
    print(f"DONE: {len(recs)} runs written to {RUNS_PATH}")


if __name__ == "__main__":
    main()
