#!/usr/bin/python3
"""MRV-316: Unmodified Memcached 1.6.45 & MICA2 Open-Loop Poisson SLO Sweep (DirectPush vs Stock DPDK SDP).

Reuses the verified MRV-291 binaries (`mrv291_card`, `mrv291_mica_host`, `mrv291_mc_host`, `mrv291_raw_client`)
to measure end-to-end p50/p99 latency, achieved throughput, and NIC receiver-side harvest batch size (`avgK`)
across open-loop Poisson offered loads from idle/low load (0.5 Mops) up to burst/saturation.
"""
import argparse, json, os, pathlib, socket, statistics, subprocess, sys, time

REPO = pathlib.Path("/home/hongtao/dev/marvell")
LOG_DIR = REPO / "logs" / "mrv316-2026-12-01"
LOG_DIR.mkdir(parents=True, exist_ok=True)
RUNS_PATH = LOG_DIR / "runs.jsonl"

HOST_MICA_BIN = str(REPO / "testbed/target/release/mrv291_mica_host")
HOST_MC_BIN = str(REPO / "testbed/target/release/mrv291_mc_host")
CARD_BIN = "/root/bench/mrv291_card"
MERC_BIN = "/home/hongtao/.local/bin/mrv-raw-client"
MERC_BAK = "/home/hongtao/.local/bin/mrv-raw-client.mrv297.bak"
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
        "split_1_1": ("4-5",  "direct", 1, 1, ["--split-rx 1"], 1),
        "split_2_2": ("4-7",  "direct", 2, 2, ["--split-rx 2"], 1),
        "sdp_1":     ("4",    "sdp",    1, 1, [],               1),
        "sdp_4":     ("4-7",  "sdp",    4, 4, [],               4),
    }
    return specs[topo]


def ensure_mercury_installed():
    ssh_merc(
        f'if [ ! -f "{MERC_BAK}" ] && [ -f "{MERC_BIN}" ]; then cp -a "{MERC_BIN}" "{MERC_BAK}"; fi; '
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
        sh(["pkill", "-x", "mrv291_mica_host"], check=False)
        sh(["pkill", "-x", "mrv291_mc_host"], check=False)
        time.sleep(0.15)

    def stop_card(self):
        self.stop_host()
        ssh_card(
            "tmux send-keys -t m316 C-c 2>/dev/null || true; sleep 0.35; "
            "tmux kill-session -t m316 2>/dev/null || true; "
            "pkill -x mrv291_card 2>/dev/null || true; "
            "sleep 0.15; rm -f /dev/hugepages/m291*",
            check=False,
        )
        self.card_key = None

    def ensure(self, app, topo, profile, host_cores=1):
        lcores, card_mode, n_rx_q, n_tx, extra_flags, sdp_q = topo_spec(topo)
        sdp_pay = 64 if (app == "mica2" and profile == "tiny") else 128
        c_key = (app, topo, card_mode, sdp_pay)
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
            flags = [
                f"--app {app}",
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
                f'rm -f /tmp/m316_card.log; '
                f'tmux new-session -d -s m316 "{cmd} > /tmp/m316_card.log 2>&1"; '
                f'for i in $(seq 1 90); do grep -q "MRV291_CARD ready" /tmp/m316_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV291_CARD ready" /tmp/m316_card.log || (cat /tmp/m316_card.log; exit 1)'
            )
            time.sleep(0.5)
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
                    "--mode", card_mode, "--profile", profile,
                    "--bidir-credit", "on", "--credit-stride", "128",
                    "--host-cores", str(host_cores),
                    "--sdp-queues", str(sdp_q), "--sdp-pay-bytes", str(sdp_pay),
                    "--pmu", "false",
                ]
            else:
                bin_path = HOST_MC_BIN
                ready_str = "MRV291_MC_HOST READY"
                app_flags = [
                    "--mode", card_mode, "--mc-profile", "v8", "--num-keys", "65536",
                    "--bidir-credit", "on", "--credit-stride", "128",
                    "--host-cores", str(host_cores),
                    "--sdp-queues", str(sdp_q), "--sdp-pay-bytes", str(sdp_pay),
                    "--pmu", "false",
                ]
            cmd = [
                bin_path, "-l", "40", "-a", vf_dev,
                "--socket-mem=0,1024", "--iova-mode=va", "--file-prefix=m291h", "--",
            ] + app_flags
            log_path = pathlib.Path("/tmp/m316_host.log")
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

    def run_one(self, spec, rep=0, seed=31600):
        app = spec["app"]
        topo = spec["topo"]
        workload = spec["workload"]
        profile = workload if app == "mica2" else "v8"
        host_cores = spec["H"]
        threads = spec["T"]
        window = spec["W"]
        rate_krps = spec["rate_krps"]
        dur = spec.get("dur", 1.0)
        warmup = spec.get("warmup", 0.35)

        self.ensure(app, topo, profile, host_cores=host_cores)
        _, card_mode, n_rx_q, _, _, _ = topo_spec(topo)

        if app == "mica2":
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE")
        else:
            tcp_cmd("127.0.0.1", HOST_CTRL_PORT, "RESET_TABLE v8")
        phy0 = read_merc_phy()

        mcmd = (
            f"{MERC_BIN} --dev mlx5_2 --app {app} --workload {workload} --dist uniform "
            f"--num-keys 65536 --threads {threads} --window {window} --dur {dur} --warmup {warmup} "
            f"--rate-krps {rate_krps} --card-rx-q {n_rx_q} --cqe-compress 0 --seed {seed} --sync-reset"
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


def main():
    ensure_mercury_installed()
    specs = []
    # 1) MICA2 tiny, H = 1 core: DirectPush (split_1_1) vs Stock DPDK (sdp_1)
    for r in [0.0, 500.0, 1000.0, 2000.0, 4000.0, 6000.0, 8000.0, 10000.0, 11200.0]:
        w = 1 if r == 0.0 else 512
        t = 1 if r == 0.0 else 8
        specs.append({"app": "mica2", "workload": "tiny", "topo": "split_1_1", "H": 1, "T": t, "W": w, "rate_krps": r})
    for r in [0.0, 500.0, 1000.0, 2000.0, 3000.0, 4000.0, 4500.0]:
        w = 1 if r == 0.0 else 512
        t = 1 if r == 0.0 else 8
        specs.append({"app": "mica2", "workload": "tiny", "topo": "sdp_1", "H": 1, "T": t, "W": w, "rate_krps": r})

    # 2) Memcached 1.6.45 get8, H = 4 cores (equal 4 card cores): DirectPush (split_2_2) vs Stock DPDK (sdp_4)
    for r in [0.0, 500.0, 1000.0, 2000.0, 4000.0, 6000.0, 8000.0, 10000.0, 12000.0, 14000.0, 15500.0]:
        w = 1 if r == 0.0 else 1024
        t = 1 if r == 0.0 else 16
        specs.append({"app": "mc", "workload": "get8", "topo": "split_2_2", "H": 4, "T": t, "W": w, "rate_krps": r})
    for r in [0.0, 500.0, 1000.0, 2000.0, 4000.0, 6000.0, 8000.0, 9500.0, 10500.0]:
        w = 1 if r == 0.0 else 1024
        t = 1 if r == 0.0 else 16
        specs.append({"app": "mc", "workload": "get8", "topo": "sdp_4", "H": 4, "T": t, "W": w, "rate_krps": r})

    h = Harness()
    recs = []
    try:
        for idx, sp in enumerate(specs):
            for rep in range(2):
                seed = 31600 + idx * 10 + rep
                for attempt in range(3):
                    rec = h.run_one(sp, rep=rep, seed=seed + attempt * 1000)
                    ok, reason = is_clean(rec)
                    if ok:
                        break
                    print(f"  [retry {attempt+1}] {sp['app']} {sp['topo']} r={sp['rate_krps']} rep={rep}: {reason}", flush=True)
                else:
                    print(f"  [WARN unclean] {sp['app']} {sp['topo']} r={sp['rate_krps']} rep={rep}: {reason}", flush=True)
                    rec["unclean_reason"] = reason
                recs.append(rec)
                with open(RUNS_PATH, "a") as f:
                    f.write(json.dumps(rec) + "\n")
                c, k = rec["client"], rec["card"]
                print(
                    f"[{idx+1}/{len(specs)} r{rep}] {sp['app']:5s} {sp['topo']:9s} "
                    f"off={sp['rate_krps']/1000.0:5.2f}M -> ach={c['mops']:5.2f}M "
                    f"p50={c['p50_us']:5.2f}us p99={c['p99_us']:6.2f}us avgK={k.get('avg_lmt_batch', 0.0):5.2f} "
                    f"clean={ok}",
                    flush=True,
                )
    finally:
        h.stop_card()
    print(f"DONE: {len(recs)} runs written to {RUNS_PATH}")


if __name__ == "__main__":
    main()
