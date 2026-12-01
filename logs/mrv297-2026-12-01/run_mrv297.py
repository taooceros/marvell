#!/usr/bin/python3
"""MRV-297 Unified 100GbE Experiment Driver for Sub-Issues:
  --exp fig1    -> MRV-313: Unified Open-Loop Poisson Offered-Load Sweep (Adaptive vs K=1 vs Hold-K=64 vs SDP)
  --exp bimodal -> MRV-314: Bimodal RPC/KV (99% short 50ns + 1% long 20us: Batch-End vs Immediate B=1 vs DirectPush)
  --exp lock    -> MRV-315: Zipf-Contended 3-Hop Chained Transactions (LOCK->READ->UNLOCK: Committed TPS & Abort Rate)
"""
import argparse, json, os, pathlib, socket, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell")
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
            "tmux send-keys -t m297 C-c 2>/dev/null || true; sleep 0.35; "
            "tmux kill-session -t m297 2>/dev/null || true; "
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
            if card_cfg.get("adaptive_backoff", False):
                flags.append("--adaptive-backoff")
            cmd = f"{CARD_BIN} -l {lcores} {eal_devs} --file-prefix=m297 -- " + " ".join(flags)
            ssh_card(
                f'rm -f /tmp/m297_card.log; '
                f'tmux new-session -d -s m297 "{cmd} > /tmp/m297_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV282_CARD " /tmp/m297_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV282_CARD " /tmp/m297_card.log || (cat /tmp/m297_card.log; exit 1)'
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
                "--workload", host_cfg.get("workload", "echo"),
                "--host-cores", str(host_cfg.get("host_cores", 1)),
                "--sdp-queues", str(host_cfg.get("sdp_queues", 1)),
                "--sdp-tx-policy", host_cfg.get("sdp_tx_policy", "batch-end"),
                "--sdp-coalesce-us", str(host_cfg.get("sdp_coalesce_us", 10)),
                "--sdp-coalesce-b", str(host_cfg.get("sdp_coalesce_b", 16)),
                "--short-ns", str(host_cfg.get("short_ns", 50)),
                "--long-ns", str(host_cfg.get("long_ns", 20000)),
                "--read-ns", str(host_cfg.get("read_ns", 200)),
                "--num-locks", str(host_cfg.get("num_locks", 65536)),
                "--pmu", "false",
            ]
            cmd = [
                HOST_BIN, "-l", "40", "-a", vf_dev,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m297h", "--",
            ] + app_flags
            log_path = pathlib.Path("/tmp/m297_host.log")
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

    def run_one(self, spec, rep=0, seed=29700):
        self.ensure(spec["card"], spec["host"])
        tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        phy0 = read_merc_phy()

        c = spec["cli"]
        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --workload {c['workload']} "
            f"--threads {c['threads']} --window {c.get('window', 1024)} "
            f"--dur {c.get('dur', 1.0)} --warmup {c.get('warmup', 0.35)} "
            f"--rate-krps {c.get('rate_krps', 0.0)} "
            f"--long-pct {c.get('long_pct', 0.0)} "
            f"--coros-per-thr {c.get('coros_per_thr', 1)} "
            f"--hops {c.get('hops', 3)} "
            f"--num-locks {c.get('num_locks', 1024)} "
            f"--zipf {c.get('zipf', 0.99)} "
            f"--abort-backoff-ns {c.get('abort_backoff_ns', 0)} "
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


def build_fig1_specs():
    specs = []
    # 1) DirectPush Adaptive (K=1..64), 4 RX + 1 TX, H=1
    for r in [0.0, 500, 1000, 2000, 5000, 10000, 15000, 20000, 30000, 40000, 50000, 56000]:
        t = 1 if r == 0.0 else 16
        w = 1 if r == 0.0 else 2048
        specs.append({
            "arm": "adaptive_k64",
            "card": {"mode": "direct", "lcores": "4-8", "split_rx": 4, "dyn_max": 64, "hold_batch_k": 0},
            "host": {"mode": "direct", "workload": "echo", "host_cores": 1},
            "cli": {"workload": "echo", "threads": t, "window": w, "rate_krps": float(r)},
        })
    # 2) DirectPush Fixed K=1 (no receiver-side batching), 4 RX + 1 TX, H=1
    for r in [0.0, 500, 1000, 2000, 5000, 10000, 14000, 18000, 22000]:
        t = 1 if r == 0.0 else 16
        w = 1 if r == 0.0 else 2048
        specs.append({
            "arm": "fixed_k1",
            "card": {"mode": "direct", "lcores": "4-8", "split_rx": 4, "dyn_max": 1, "hold_batch_k": 0},
            "host": {"mode": "direct", "workload": "echo", "host_cores": 1},
            "cli": {"workload": "echo", "threads": t, "window": w, "rate_krps": float(r)},
        })
    # 3) DirectPush Fixed Hold K=64 (50us timeout), 4 RX + 1 TX, H=1
    for r in [0.0, 500, 1000, 2000, 5000, 10000, 15000, 20000, 30000, 40000, 50000, 56000]:
        t = 1 if r == 0.0 else 16
        w = 1 if r == 0.0 else 2048
        specs.append({
            "arm": "fixed_hold_k64",
            "card": {"mode": "direct", "lcores": "4-8", "split_rx": 4, "dyn_max": 64, "hold_batch_k": 64, "hold_timeout_us": 50},
            "host": {"mode": "direct", "workload": "echo", "host_cores": 1},
            "cli": {"workload": "echo", "threads": t, "window": w, "rate_krps": float(r)},
        })
    # 4) SDP fair-full (Stock DPDK work-conserving pull), 1 card core, H=1
    for r in [0.0, 500, 1000, 2000, 4000, 6000, 8000, 9500]:
        t = 1 if r == 0.0 else 16
        w = 1 if r == 0.0 else 1024
        specs.append({
            "arm": "sdp_fair",
            "card": {"mode": "sdp", "lcores": "4", "split_rx": 0, "dyn_max": 64},
            "host": {"mode": "sdp", "workload": "echo", "host_cores": 1, "sdp_queues": 1, "sdp_tx_policy": "batch-end"},
            "cli": {"workload": "echo", "threads": t, "window": w, "rate_krps": float(r)},
        })
    return specs


def build_bimodal_specs():
    # Shinjuku/Shenango bimodal: 99% short (50 ns) + 1% long (20 us), H=4 cores (mean=0.25us -> ~16 Mpps CPU ceiling)
    specs = []
    # 1) DirectPush (Receiver-Side Batching: host B=1 immediate MOVDIR64B, NIC harvests K=1..64)
    for r in [500, 1000, 2000, 4000, 6000, 8000, 10000, 12000, 13500]:
        specs.append({
            "arm": "direct_rsb",
            "card": {"mode": "direct", "lcores": "4-9", "split_rx": 4, "dyn_max": 64, "bar4_backoff_ns": 0},
            "host": {"mode": "direct", "workload": "bimodal", "host_cores": 4, "short_ns": 50, "long_ns": 20000},
            "cli": {"workload": "bimodal", "threads": 16, "window": 2048, "rate_krps": float(r), "long_pct": 1.0},
        })
    # 2) SDP Pull batch-at-end (rx_burst(32) -> process all -> tx_burst(32): batch-internal HoL!)
    for r in [500, 1000, 2000, 4000, 6000, 8000, 10000, 11500]:
        specs.append({
            "arm": "sdp_batch_end",
            "card": {"mode": "sdp", "lcores": "4-7", "split_rx": 0},
            "host": {"mode": "sdp", "workload": "bimodal", "host_cores": 4, "sdp_queues": 4, "sdp_tx_policy": "batch-end", "short_ns": 50, "long_ns": 20000},
            "cli": {"workload": "bimodal", "threads": 16, "window": 1024, "rate_krps": float(r), "long_pct": 1.0},
        })
    # 3) SDP Pull immediate B=1 (tx_burst(1) per packet: no batch HoL, but B=1 doorbell wall!)
    for r in [500, 1000, 2000, 4000, 6000, 8000, 10000]:
        specs.append({
            "arm": "sdp_immediate_b1",
            "card": {"mode": "sdp", "lcores": "4-7", "split_rx": 0},
            "host": {"mode": "sdp", "workload": "bimodal", "host_cores": 4, "sdp_queues": 4, "sdp_tx_policy": "immediate", "short_ns": 50, "long_ns": 20000},
            "cli": {"workload": "bimodal", "threads": 16, "window": 1024, "rate_krps": float(r), "long_pct": 1.0},
        })
    return specs


def build_lock_specs():
    # 3-hop chained transactions (LOCK -> READ 200ns -> UNLOCK), num_locks=1024, T=8 threads, H=4 host cores
    specs = []
    for zipf_s, ztag in [(0.99, "zipf099"), (0.0, "uniform")]:
        for c_per_t in [1, 2, 4, 8, 16, 32]:
            # 1) DirectPush (Receiver-Side Batching)
            specs.append({
                "arm": f"direct_rsb_{ztag}",
                "card": {"mode": "direct", "lcores": "4-9", "split_rx": 4, "dyn_max": 64, "bar4_backoff_ns": 0},
                "host": {"mode": "direct", "workload": "lock", "host_cores": 4, "read_ns": 200, "num_locks": 1024},
                "cli": {"workload": "lock", "threads": 8, "coros_per_thr": c_per_t, "hops": 3, "num_locks": 1024, "zipf": zipf_s},
            })
            # 2) SDP Pull immediate B=1
            specs.append({
                "arm": f"sdp_imm_{ztag}",
                "card": {"mode": "sdp", "lcores": "4-7", "split_rx": 0},
                "host": {"mode": "sdp", "workload": "lock", "host_cores": 4, "sdp_queues": 4, "sdp_tx_policy": "immediate", "read_ns": 200, "num_locks": 1024},
                "cli": {"workload": "lock", "threads": 8, "coros_per_thr": c_per_t, "hops": 3, "num_locks": 1024, "zipf": zipf_s},
            })
            # 3) SDP Pull coalescing (10us timer / B=16)
            specs.append({
                "arm": f"sdp_coal10us_{ztag}",
                "card": {"mode": "sdp", "lcores": "4-7", "split_rx": 0},
                "host": {"mode": "sdp", "workload": "lock", "host_cores": 4, "sdp_queues": 4, "sdp_tx_policy": "coalesce", "sdp_coalesce_us": 10, "sdp_coalesce_b": 16, "read_ns": 200, "num_locks": 1024},
                "cli": {"workload": "lock", "threads": 8, "coros_per_thr": c_per_t, "hops": 3, "num_locks": 1024, "zipf": zipf_s},
            })
    return specs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--exp", choices=["fig1", "bimodal", "lock"], required=True)
    ap.add_argument("--reps", type=int, default=2)
    args = ap.parse_args()

    if args.exp == "fig1":
        out_dir = REPO / "logs" / "mrv313-2026-12-01"
        specs = build_fig1_specs()
    elif args.exp == "bimodal":
        out_dir = REPO / "logs" / "mrv314-2026-12-01"
        specs = build_bimodal_specs()
    else:
        out_dir = REPO / "logs" / "mrv315-2026-12-01"
        specs = build_lock_specs()

    out_dir.mkdir(parents=True, exist_ok=True)
    runs_path = out_dir / "runs.jsonl"
    if runs_path.exists():
        runs_path.unlink()

    h = Harness()
    try:
        for idx, sp in enumerate(specs):
            for rep in range(args.reps):
                seed = 29700 + idx * 10 + rep
                for attempt in range(3):
                    rec = h.run_one(sp, rep=rep, seed=seed + attempt * 1000)
                    ok, reason = is_clean(rec)
                    if ok:
                        break
                    print(f"  [retry {attempt+1}] {sp['arm']} idx={idx} rep={rep}: {reason}", flush=True)
                else:
                    rec["unclean_reason"] = reason
                    print(f"  [WARN unclean] {sp['arm']} idx={idx} rep={rep}: {reason}", flush=True)
                with open(runs_path, "a") as f:
                    f.write(json.dumps(rec) + "\n")
                c, k = rec["client"], rec["card"]
                if args.exp == "fig1":
                    print(
                        f"[{idx+1}/{len(specs)} r{rep}] {sp['arm']:15s} off={sp['cli']['rate_krps']/1000:5.2f}M "
                        f"-> ach={c['mpps']:5.2f}M p50={c['p50_us']:5.2f}us p99={c['p99_us']:6.2f}us "
                        f"avgK={k.get('avg_lmt_batch',0):5.2f} clean={ok}",
                        flush=True,
                    )
                elif args.exp == "bimodal":
                    print(
                        f"[{idx+1}/{len(specs)} r{rep}] {sp['arm']:16s} off={sp['cli']['rate_krps']/1000:5.2f}M "
                        f"-> ach={c['mpps']:5.2f}M short(p50={c['short_p50_us']:5.2f},p99={c['short_p99_us']:6.2f}) "
                        f"long(p50={c['long_p50_us']:5.2f},p99={c['long_p99_us']:6.2f}) avgK={k.get('avg_lmt_batch',0):5.2f} clean={ok}",
                        flush=True,
                    )
                else:
                    tot_c = sp["cli"]["threads"] * sp["cli"]["coros_per_thr"]
                    print(
                        f"[{idx+1}/{len(specs)} r{rep}] {sp['arm']:22s} C={tot_c:3d} "
                        f"-> commit={c['committed_ktps']:7.1f}kTPS abort={c['abort_rate_pct']:5.1f}% "
                        f"hold_p50={c['hold_p50_us']:5.1f}us tx_p50={c['tx_p50_us']:5.1f}us avgK={k.get('avg_lmt_batch',0):5.2f} clean={ok}",
                        flush=True,
                    )
    finally:
        h.stop_card()
    print(f"DONE: {args.exp} -> {runs_path}")


if __name__ == "__main__":
    main()
