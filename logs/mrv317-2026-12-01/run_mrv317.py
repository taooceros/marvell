#!/usr/bin/python3
"""MRV-317: Cross-Thread Receiver-Side Batching on 16-Thread Unmodified Memcached 1.6.45 (get8).

Compares 4 host-to-NIC TX architectures under identical H=16 unmodified Memcached worker threads
(cpu40..55) driven by mercury 100GbE open-loop Poisson load:
  1. direct_push_b1   : H=16 app + 0 net cores (16 total), strict B=1 immediate MOVDIR64B, NIC harvests avgK
  2. pull_per_thread_b1: H=16 app + 0 net cores (16 total), per-thread B=1 SDP doorbell
  3. pull_mpsc_agg_1c : H=16 app + 1 net core  (17 total), 1 MPSC aggregator thread batching across 16 workers
  4. pull_mpsc_agg_4c : H=16 app + 4 net cores (20 total), 4 MPSC aggregator threads (1 per SDP queue)
"""
import json, pathlib, socket, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell")
LOG_DIR = REPO / "logs" / "mrv317-2026-12-01"
LOG_DIR.mkdir(parents=True, exist_ok=True)
RUNS_PATH = LOG_DIR / "runs.jsonl"

HOST_MC_BIN = str(REPO / "testbed/target/release/mrv291_mc_host")
CARD_BIN = "/root/bench/mrv291_card"
MERC_BIN = "/home/hongtao/.local/bin/mrv-raw-client"
MERC_BUILD_BIN = "/tmp/mrv291/mrv291_raw_client"

HOST_CTRL_PORT = 7565
CARD_SYNC_PORT = 7563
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


def topo_spec(topo):
    specs = {
        "split_4_2": ("4-9", "direct", 4, 2, ["--split-rx 4"], 1),
        "sdp_4":     ("4-7", "sdp",    4, 4, [],               4),
    }
    return specs[topo]


def ensure_mercury_installed():
    ssh_merc(
        f'cp -f "{MERC_BUILD_BIN}" "{MERC_BIN}"; '
        f'sudo /usr/sbin/setcap cap_net_raw+ep "{MERC_BIN}"; '
        f'getcap "{MERC_BIN}"'
    )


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
                self.host_proc.wait(timeout=6)
            except Exception:
                self.host_proc.kill()
                self.host_proc.wait(timeout=3)
            self.host_proc = None
        self.host_key = None
        sh(["pkill", "-x", "mrv291_mc_host"], check=False)
        time.sleep(0.15)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m317 C-c 2>/dev/null || true; sleep 0.35; "
            "tmux kill-session -t m317 2>/dev/null || true; "
            "pkill -x mrv291_card 2>/dev/null || true; "
            "sleep 0.15; rm -f /dev/hugepages/m291*",
            check=False,
        )
        self.card_key = None

    def ensure(self, topo, host_cfg):
        lcores, card_mode, n_rx_q, n_tx, extra_flags, sdp_q = topo_spec(topo)
        sdp_pay = 128
        c_key = (topo, card_mode, sdp_pay)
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
            eal_devs = f"-a {ETH_DEV}" if card_mode == "direct" else f"-a {ETH_DEV} -a {SDP_DEV}"
            flags = [
                "--app mc",
                f"--mode {card_mode}",
                "--rx-engine s3d-compact",
                "--bidir-credit on",
                "--credit-stride 128",
                "--rx-batch 64",
                "--dyn-max 32",
                "--bar4-backoff-ns 0",
                f"--sdp-queues {sdp_q}",
                f"--sdp-pay-bytes {sdp_pay}",
            ] + extra_flags
            cmd = f"{CARD_BIN} -l {lcores} {eal_devs} --file-prefix=m291 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m317_card.log; '
                f'tmux new-session -d -s m317 "{cmd} > /tmp/m317_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV291_CARD ready" /tmp/m317_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV291_CARD ready" /tmp/m317_card.log || (cat /tmp/m317_card.log; exit 1)'
            )
            time.sleep(0.5)
            self.card_key = c_key

        if self.host_key != h_key or self.host_proc is None or self.host_proc.poll() is not None:
            self.stop_host()
            vf_dev = "0000:99:02.0"
            if card_mode == "sdp":
                tail_off = 48 + sdp_pay - 8
                vf_dev = f"0000:99:02.0,rx_poll_mem=1,rx_poll_tail_off={tail_off},ism_enable=1,allow_small_oq=1"
            app_flags = [
                "--mode", card_mode,
                "--mc-profile", "v8",
                "--num-keys", "65536",
                "--bidir-credit", "on",
                "--credit-stride", "128",
                "--host-cores", str(host_cfg["H"]),
                "--sdp-queues", str(sdp_q),
                "--sdp-pay-bytes", str(sdp_pay),
                "--sdp-arch", host_cfg.get("sdp_arch", "batch-end"),
                "--agg-cores", str(host_cfg.get("agg_cores", 1)),
                "--pmu", "false",
            ]
            if host_cfg.get("immediate_push", False):
                app_flags.append("--immediate-push")
            cmd = [
                HOST_MC_BIN, "-l", "40", "-a", vf_dev,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m291h", "--",
            ] + app_flags
            log_path = pathlib.Path("/tmp/m317_host.log")
            with open(log_path, "w") as lf:
                self.host_proc = subprocess.Popen(cmd, stdout=lf, stderr=subprocess.STDOUT)
            t0 = time.time()
            while time.time() - t0 < 25.0:
                if self.host_proc.poll() is not None:
                    raise RuntimeError(f"host exited early:\n{log_path.read_text()}")
                txt = log_path.read_text() if log_path.exists() else ""
                if "MRV291_MC_HOST READY" in txt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"host ready timeout:\n{log_path.read_text()}")
            time.sleep(1.1)  # let worker/agg threads finish 1s turbo spin-up
            self.host_key = h_key

    def run_one(self, spec, rep=0, seed=31700):
        topo = spec["topo"]
        self.ensure(topo, spec["host"])
        _, card_mode, n_rx_q, _, _, _ = topo_spec(topo)

        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE v8")
        phy0 = read_merc_phy()

        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --app mc --workload get8 --dist uniform "
            f"--num-keys 65536 --threads {spec['T']} --window {spec['W']} "
            f"--dur {spec.get('dur', 0.9)} --warmup {spec.get('warmup', 0.35)} "
            f"--rate-krps {spec['rate_krps']} --card-rx-q {n_rx_q} --cqe-compress 0 --seed {seed} --sync-reset"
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
            raise RuntimeError(f"mercury client failed:\n{''.join(lines)}{out}\n{err}")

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
            "app_cores": spec["app_cores"],
            "net_cores": spec["net_cores"],
            "total_host_cores": spec["app_cores"] + spec["net_cores"],
            "spec": spec,
            "card_mode": card_mode,
            "client": cli_st,
            "host": host_st,
            "card": card_st,
            "merc_phy_delta": phy_delta,
        }


def is_clean(rec):
    c, k = rec["client"], rec["card"]
    for fld in ("bad", "lost", "status_err", "val_mismatch"):
        if c.get(fld, 0) != 0:
            return False, f"cli.{fld}={c[fld]}"
    if c.get("done", 0) == 0:
        return False, "cli.done=0"
    for fld in ("rx_crc_errors_phy", "rx_discards_phy"):
        if rec["merc_phy_delta"].get(fld, 0) != 0:
            return False, f"phy.{fld}={rec['merc_phy_delta'][fld]}"
    for fld in ("torn_bar4", "eth_imissed", "eth_oerrors"):
        if k.get(fld, 0) != 0:
            return False, f"card.{fld}={k[fld]}"
    return True, ""


def build_specs():
    specs = []
    # 1) DirectPush B=1 immediate (H=16 app cores, 0 host net cores -> 16 host cores)
    for pt, r, t, w in [
        ("w1", 0.0, 1, 1),
        ("ol", 2000.0, 16, 2048),
        ("ol", 5000.0, 16, 2048),
        ("ol", 10000.0, 16, 2048),
        ("ol", 15000.0, 16, 2048),
        ("ol", 20000.0, 16, 2048),
        ("ol", 25000.0, 16, 2048),
        ("ol", 30000.0, 16, 2048),
        ("ol", 35000.0, 16, 2048),
        ("ol", 40000.0, 16, 2048),
        ("ol", 45000.0, 16, 2048),
        ("sat", 0.0, 16, 2048),
    ]:
        specs.append({
            "arm": "direct_push_b1", "pt": pt, "topo": "split_4_2",
            "app_cores": 16, "net_cores": 0,
            "host": {"H": 16, "immediate_push": True},
            "T": t, "W": w, "rate_krps": r,
        })

    # 2) Pull per-thread B=1 (H=16 app cores, 0 host net cores -> 16 host cores, 4 SDP queues shared)
    for pt, r, t, w in [
        ("w1", 0.0, 1, 1),
        ("ol", 1000.0, 16, 1024),
        ("ol", 2000.0, 16, 1024),
        ("ol", 4000.0, 16, 1024),
        ("ol", 6000.0, 16, 1024),
        ("ol", 8000.0, 16, 1024),
        ("ol", 10000.0, 16, 1024),
        ("sat", 0.0, 16, 1024),
    ]:
        specs.append({
            "arm": "pull_per_thread_b1", "pt": pt, "topo": "sdp_4",
            "app_cores": 16, "net_cores": 0,
            "host": {"H": 16, "sdp_arch": "per-thread-b1"},
            "T": t, "W": w, "rate_krps": r,
        })

    # 3) Pull + MPSC Aggregator (1 net core: H=16 app + 1 net = 17 host cores)
    for pt, r, t, w in [
        ("w1", 0.0, 1, 1),
        ("ol", 1000.0, 16, 1024),
        ("ol", 2000.0, 16, 1024),
        ("ol", 4000.0, 16, 1024),
        ("ol", 6000.0, 16, 1024),
        ("ol", 8000.0, 16, 1024),
        ("sat", 0.0, 16, 1024),
    ]:
        specs.append({
            "arm": "pull_mpsc_agg_1c", "pt": pt, "topo": "sdp_4",
            "app_cores": 16, "net_cores": 1,
            "host": {"H": 16, "sdp_arch": "mpsc-agg", "agg_cores": 1},
            "T": t, "W": w, "rate_krps": r,
        })

    # 4) Pull + MPSC Aggregator (4 net cores: H=16 app + 4 net = 20 host cores, 1 per SDP queue)
    for pt, r, t, w in [
        ("w1", 0.0, 1, 1),
        ("ol", 1000.0, 16, 1024),
        ("ol", 2000.0, 16, 1024),
        ("ol", 4000.0, 16, 1024),
        ("ol", 6000.0, 16, 1024),
        ("ol", 8000.0, 16, 1024),
        ("ol", 10000.0, 16, 1024),
        ("ol", 12000.0, 16, 1024),
        ("ol", 14000.0, 16, 1024),
        ("sat", 0.0, 16, 1024),
    ]:
        specs.append({
            "arm": "pull_mpsc_agg_4c", "pt": pt, "topo": "sdp_4",
            "app_cores": 16, "net_cores": 4,
            "host": {"H": 16, "sdp_arch": "mpsc-agg", "agg_cores": 4},
            "T": t, "W": w, "rate_krps": r,
        })
    return specs


def main():
    ensure_mercury_installed()
    if RUNS_PATH.exists():
        RUNS_PATH.unlink()
    specs = build_specs()
    h = Harness()
    recs = []
    try:
        for idx, sp in enumerate(specs):
            for rep in range(2):
                seed = 31700 + idx * 10 + rep
                for attempt in range(3):
                    rec = h.run_one(sp, rep=rep, seed=seed + attempt * 1000)
                    ok, reason = is_clean(rec)
                    if ok:
                        break
                    print(f"  [retry {attempt+1}] {sp['arm']} {sp['pt']} r={sp['rate_krps']} r{rep}: {reason}", flush=True)
                else:
                    print(f"  [WARN unclean] {sp['arm']} {sp['pt']} r={sp['rate_krps']} r{rep}: {reason}", flush=True)
                    rec["unclean_reason"] = reason
                recs.append(rec)
                with open(RUNS_PATH, "a") as f:
                    f.write(json.dumps(rec) + "\n")
                c, hs, k = rec["client"], rec["host"], rec["card"]
                print(
                    f"[{idx+1:2d}/{len(specs)} r{rep}] {sp['arm']:18s} {sp['pt']:3s} off={sp['rate_krps']/1000.0:5.1f}M "
                    f"-> ach={c['mops']:5.2f}M p50={c['p50_us']:5.2f}us p99={c['p99_us']:6.2f}us "
                    f"avgK={k.get('avg_lmt_batch', 0.0):5.2f} hostB={hs.get('avg_tx_b', 0.0):5.2f} clean={ok}",
                    flush=True,
                )
    finally:
        h.stop_card()
    print(f"DONE: {len(recs)} runs written to {RUNS_PATH}")


if __name__ == "__main__":
    main()
