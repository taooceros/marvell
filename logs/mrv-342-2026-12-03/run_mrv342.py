#!/usr/bin/env python3
"""MRV-342 n=3 interleaved hardware experiment harness:
Measures 100%-duty-cycle (non-multiplexed) Socket-1 CHA, M2PCIe1, IRP1, and IIO1
request rates, queue occupancies, M2PCIe NCB backpressure/rejects, and co-running
Socket-1 neighbor L3 pointer-chase latency across 1, 2, 4, and 8 host cores for
fence-free PushIO MOVDIR64B -> CN106 BAR4 MMIO:
  - Paced PushIO (zero-SFENCE, zero-backlog pacer, chunk=32 or 4):
      * 8 Mpps    (per-flow credit / doorbell signaling regime, MRV-212/228)
      * 100 Mpps  (heavy PushIO RPC/KV TX regime)
      * 148.8 Mpps (100GbE 64 B Ethernet wire-rate ceiling)
      * 160 Mpps  (safe-knee PushIO, ~91% of PCIe Gen5x4 ceiling)
  - Fixed-per-core scaling (40 Mpps/core -> 40, 80, 160, 320 Mpps offered)
  - Unpaced saturate (unthrottled 0-SFENCE wide-ring flood across 1, 2, 4, 8 cores)
  - Cross-check confirming M2PCIe1 0x11/0x80 (rxc_ins.all) == 0x11/0x02 (rxc_ins.cha_ncb)

Logs every attempt to attempts.jsonl, accepted runs to runs.jsonl, and environment +
21 s post-restore host/card EDAC & AER audit to env.json.
"""

import hashlib
import json
import pathlib
import random
import subprocess
import sys
import time
from datetime import datetime, timezone

ROOT = pathlib.Path("/home/hongtao/dev/marvell-mrv342")
LOG_DIR = ROOT / "logs/mrv-342-2026-12-03"
RUNS_PATH = LOG_DIR / "runs.jsonl"
ATTEMPTS_PATH = LOG_DIR / "attempts.jsonl"
ENV_PATH = LOG_DIR / "env.json"

HOST_BIN = str(ROOT / "testbed/target/release/mrv196_host")
CARD_BIN = "/root/bench/mrv196_card"
CARD_SSH = ["ssh", "-o", "BatchMode=yes", "root@10.10.0.2"]

REPS = 3
MAX_ATTEMPTS = 4
DURATION_MS = 1000
WARMUP_MS = 400
MAX_WARMUP_MS = 3500
MIN_GHZ = 3.80

RUN_TAG_CURSOR = 342_000


def next_run_tag() -> int:
    global RUN_TAG_CURSOR
    RUN_TAG_CURSOR += 1
    return RUN_TAG_CURSOR


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def read_aer(bdf: str) -> dict:
    out = {}
    for k, fn in [
        ("cor", "aer_dev_correctable"),
        ("nonfatal", "aer_dev_nonfatal"),
        ("fatal", "aer_dev_fatal"),
    ]:
        p = pathlib.Path(f"/sys/bus/pci/devices/{bdf}/{fn}")
        tot = 0
        if p.exists():
            for line in p.read_text().splitlines():
                parts = line.split()
                if len(parts) == 2 and parts[1].isdigit() and not parts[0].startswith("TOTAL_"):
                    tot += int(parts[1])
        out[k] = tot
    for k, fn in [
        ("rp_total_cor", "aer_rootport_total_err_cor"),
        ("rp_total_nonfatal", "aer_rootport_total_err_nonfatal"),
        ("rp_total_fatal", "aer_rootport_total_err_fatal"),
    ]:
        p = pathlib.Path(f"/sys/bus/pci/devices/{bdf}/{fn}")
        if p.exists():
            out[k] = int(p.read_text().strip())
    return out


def read_host_env() -> dict:
    uncore = {}
    for pkg in ("package_00_die_00", "package_01_die_01"):
        base = pathlib.Path(f"/sys/devices/system/cpu/intel_uncore_frequency/{pkg}")
        uncore[pkg] = {
            k: int((base / f"{k}_freq_khz").read_text().strip())
            for k in ("min", "max", "current")
        }
    edac_ce, edac_ue = {}, {}
    for mc in sorted(pathlib.Path("/sys/devices/system/edac/mc").glob("mc*")):
        edac_ce[mc.name] = int((mc / "ce_count").read_text().strip())
        edac_ue[mc.name] = int((mc / "ue_count").read_text().strip())
    return {
        "ts_utc": utc_now(),
        "cpu40_gov": pathlib.Path(
            "/sys/devices/system/cpu/cpu40/cpufreq/scaling_governor"
        ).read_text().strip(),
        "cpu40_cur_khz": int(
            pathlib.Path("/sys/devices/system/cpu/cpu40/cpufreq/scaling_cur_freq")
            .read_text()
            .strip()
        ),
        "uncore": uncore,
        "edac_ce": edac_ce,
        "edac_ue": edac_ue,
        "aer_ep_99_00_0": read_aer("0000:99:00.0"),
        "aer_rp_98_01_0": read_aer("0000:98:01.0"),
        "perf_event_paranoid": int(
            pathlib.Path("/proc/sys/kernel/perf_event_paranoid").read_text().strip()
        ),
        "host_bin_sha256": sha256_file(HOST_BIN),
    }


def read_card_env() -> dict:
    cmd = (
        "cat /sys/devices/system/cpu/cpu3/cpufreq/scaling_cur_freq 2>/dev/null || echo 2000000; "
        "cat /sys/devices/system/edac/mc/mc0/ce_count; "
        "cat /sys/devices/system/edac/mc/mc0/ue_count; "
        "dmesg | grep -ciE 'SEI-UER|SError' || true; "
        "dmesg | grep -ciE 'smmu|iommu.*fault' || true; "
        "basename $(readlink -f /sys/bus/pci/devices/0002:01:00.2/driver 2>/dev/null) 2>/dev/null || echo unbound; "
        "grep -m1 '^HugePages_Total:' /proc/meminfo | awk '{print $2}'; "
        f"sha256sum {CARD_BIN} | awk '{{print $1}}'"
    )
    out = subprocess.check_output(CARD_SSH + [cmd], text=True).strip().splitlines()
    return {
        "ts_utc": utc_now(),
        "card_cpu3_khz": int(out[0]),
        "mc0_ce": int(out[1]),
        "mc0_ue": int(out[2]),
        "sei_uer": int(out[3]),
        "smmu_fault_lines": int(out[4]),
        "sdp1_1_driver": out[5],
        "hugepages_total": int(out[6]),
        "card_bin_sha256": out[7],
    }


def stop_card():
    subprocess.run(
        CARD_SSH + ["pkill -INT -f '[/]root/bench/mrv196_card' || true"], check=False
    )
    for _ in range(50):
        time.sleep(0.15)
        p = subprocess.run(
            CARD_SSH + ["pgrep -f '[/]root/bench/mrv196_card' || true"],
            capture_output=True,
            text=True,
        )
        if not p.stdout.strip():
            return
    raise RuntimeError("mrv196_card did not stop cleanly")


def start_card() -> str:
    stop_card()
    subprocess.check_call(
        CARD_SSH + ["[ $(awk '/^HugePages_Free:/{print $2}' /proc/meminfo) -ge 2 ] || /root/bench/dpdk_up.sh"],
        stdout=subprocess.DEVNULL,
    )
    cmd = (
        f"rm -f /tmp/mrv196_card.log; "
        f"nohup {CARD_BIN} -l 3,4 -a 0002:01:00.2 -a 0000:06:00.1 --file-prefix=mrv196c "
        f"--log-level=lib.eal:warning -- --control 10.10.0.2:7526 --sync 10.10.0.2:7527 "
        f"--dpi-vf 0000:06:00.1 > /tmp/mrv196_card.log 2>&1 < /dev/null & echo $!"
    )
    subprocess.check_call(CARD_SSH + [cmd], stdout=subprocess.DEVNULL)
    for _ in range(60):
        time.sleep(0.15)
        log = subprocess.check_output(
            CARD_SSH + ["cat /tmp/mrv196_card.log 2>/dev/null || true"], text=True
        )
        if "mrv196_card: BAR4 slot 15 ready" in log:
            return log.strip()
    log = subprocess.check_output(
        CARD_SSH + ["cat /tmp/mrv196_card.log 2>/dev/null || true"], text=True
    )
    raise RuntimeError(f"mrv196_card failed to start:\n{log}")


def restore_card() -> str:
    stop_card()
    out = subprocess.check_output(
        CARD_SSH + ["/root/bench/inline_reflector --restore && /root/bench/dpdk_down.sh"],
        text=True,
        stderr=subprocess.STDOUT,
    )
    return out.strip()


def append_jsonl(path: pathlib.Path, rec: dict):
    with open(path, "a") as f:
        f.write(json.dumps(rec, separators=(",", ":")) + "\n")


def build_arms() -> list[dict]:
    cores_map = {
        1: "52",
        2: "52,53",
        4: "52,53,54,55",
        8: "52,53,54,55,56,57,58,59",
    }
    arms: list[dict] = []

    def add(
        suite: str,
        label: str,
        aggr: str,
        n_cores: int,
        target_mpps: float,
        pace_chunk: int,
        *,
        m2p_ins_all: bool = True,
        reps: int = REPS,
    ):
        arms.append(
            {
                "suite": suite,
                "label": label,
                "victim": "llc-chase",
                "vcpus": "40",
                "aggr": aggr,
                "n_cores": n_cores,
                "acpus": cores_map[n_cores] if n_cores > 0 else "52",
                "target_mpps": target_mpps,
                "sfence_batch": 0,
                "pace_chunk": pace_chunk,
                "m2p_ins_all": m2p_ins_all,
                "reps": reps,
            }
        )

    # Baseline idle (0 aggressors)
    add("baseline", "idle", "idle", 0, 0.0, 32)

    # Core sweeps: 1, 2, 4, 8 cores across paced PushIO regimes vs unpaced saturate
    for nc in (1, 2, 4, 8):
        add("paced_credit", f"credit_8m_{nc}c", "bar4", nc, 8.0, 4)
        add("paced_rpc", f"rpc_100m_{nc}c", "bar4", nc, 100.0, 32)
        add("paced_100gbe", f"wire_148p8m_{nc}c", "bar4", nc, 148.8, 32)
        add("paced_knee", f"knee_160m_{nc}c", "bar4", nc, 160.0, 32)
        add("unpaced_sat", f"unpaced_{nc}c", "bar4", nc, 0.0, 512)

    # Fixed per-core scaling (40 Mpps/core: 1c=40, 2c=80, 4c=160 [shared], 8c=320->clamped)
    add("per_core_40", "percore40_1c_40m", "bar4", 1, 40.0, 32)
    add("per_core_40", "percore40_2c_80m", "bar4", 2, 80.0, 32)
    add("per_core_40", "percore40_8c_320m", "bar4", 8, 320.0, 32)

    # Cross-check: M2PCIe1 event=0x11,umask=0x02 (cha_ncb) vs 0x11,umask=0x80 (all)
    for nc in (1, 8):
        add("xcheck_cha_ncb", f"xcheck_ncb_148p8m_{nc}c", "bar4", nc, 148.8, 32, m2p_ins_all=False, reps=1)
        add("xcheck_cha_ncb", f"xcheck_ncb_unpaced_{nc}c", "bar4", nc, 0.0, 512, m2p_ins_all=False, reps=1)

    return arms


def validate_run(arm: dict, r: dict) -> list[str]:
    errs = []
    if r.get("host_pmu_min_pct", 0.0) < 99.9:
        errs.append(f"host_pmu_min_pct={r.get('host_pmu_min_pct')}")
    if r.get("page_faults", 1) != 0 or r.get("victim_page_faults", 1) != 0 or r.get("aggr_page_faults", 1) != 0:
        errs.append(
            f"pf={r.get('page_faults')}/{r.get('victim_page_faults')}/{r.get('aggr_page_faults')}"
        )
    if r.get("victim_min_ghz", 0.0) < 3.75:
        errs.append(f"victim_min_ghz={r.get('victim_min_ghz')}")
    if arm["aggr"] == "bar4" and r.get("aggr_min_ghz", 0.0) < 3.75:
        errs.append(f"aggr_min_ghz={r.get('aggr_min_ghz')}")
    mesh_ghz = r.get("cha", {}).get("mesh_ghz", 0.0)
    if abs(mesh_ghz - 2.20) > 0.05:
        errs.append(f"mesh_ghz={mesh_ghz}")
    chase = r.get("chase") or {}
    if chase.get("bad_nodes", 1) != 0:
        errs.append(f"bad_nodes={chase.get('bad_nodes')}")
    if arm["aggr"] == "bar4":
        vfy = r.get("card_verify") or {}
        if (
            vfy.get("checked_lines", 0) != arm["n_cores"] * 4096
            or vfy.get("zero_lines", 1) != 0
            or vfy.get("torn_lines", 1) != 0
            or vfy.get("bad_lines", 1) != 0
        ):
            errs.append(f"card_verify={vfy}")
        cpmu = r.get("card_pmu") or {}
        if cpmu.get("min_pct", 0.0) < 99.9:
            errs.append(f"card_pmu_min_pct={cpmu.get('min_pct')}")
    return errs


def run_one(arm: dict, rep: int) -> dict:
    for attempt in range(1, MAX_ATTEMPTS + 1):
        tag = next_run_tag()
        cmd = [
            HOST_BIN,
            "--victim", arm["victim"],
            "--victim-cpus", arm["vcpus"],
            "--aggr", arm["aggr"],
            "--aggr-cpus", arm["acpus"],
            "--target-mpps", f"{arm['target_mpps']:.2f}",
            "--bar4-sfence-batch", str(arm["sfence_batch"]),
            "--bar4-pace-chunk", str(arm["pace_chunk"]),
            "--cha-occ", "wcilf",
            "--duration-ms", str(DURATION_MS),
            "--warmup-ms", str(WARMUP_MS),
            "--max-warmup-ms", str(MAX_WARMUP_MS),
            "--min-ghz", f"{MIN_GHZ:.2f}",
            "--run-tag", str(tag),
        ]
        if arm["m2p_ins_all"]:
            cmd.append("--m2p-ins-all")
        p = subprocess.run(cmd, capture_output=True, text=True)
        rec: dict = {
            "ts_utc": utc_now(),
            "suite": arm["suite"],
            "label": arm["label"],
            "n_cores": arm["n_cores"],
            "pace_chunk": arm["pace_chunk"],
            "m2p_ins_event": "0x11/0x80" if arm["m2p_ins_all"] else "0x11/0x02",
            "rep": rep,
            "attempt": attempt,
            "run_tag": tag,
            "rc": p.returncode,
            "cmd": cmd,
        }
        if p.returncode == 0:
            try:
                data = json.loads(p.stdout.strip().splitlines()[-1])
                rec.update(data)
                errs = validate_run(arm, data)
            except Exception as e:
                errs = [f"json_parse_error:{e}"]
        else:
            errs = [f"rc={p.returncode}:{p.stderr.strip()[:200]}"]
        rec["accepted"] = len(errs) == 0
        rec["reject_reasons"] = errs
        append_jsonl(ATTEMPTS_PATH, rec)
        if rec["accepted"]:
            append_jsonl(RUNS_PATH, rec)
            return rec
        print(f"  [RETRY {attempt}/{MAX_ATTEMPTS}] {arm['label']} rep={rep}: {errs}", flush=True)
        time.sleep(0.3)
    raise RuntimeError(f"Failed arm {arm['label']} rep={rep} after {MAX_ATTEMPTS} attempts")


def main():
    LOG_DIR.mkdir(parents=True, exist_ok=True)
    for p in (RUNS_PATH, ATTEMPTS_PATH):
        if p.exists():
            p.unlink()

    env_doc = {
        "issue": "MRV-342",
        "ts_start_utc": utc_now(),
        "host_before": read_host_env(),
        "card_before": read_card_env(),
    }
    arms = build_arms()
    rng = random.Random(3422026)

    # Interleaved schedule: per repetition, shuffle all arms having rep <= arm["reps"]
    schedule: list[tuple[int, dict]] = []
    for rep in range(1, REPS + 1):
        round_arms = [a for a in arms if rep <= a["reps"]]
        rng.shuffle(round_arms)
        for a in round_arms:
            schedule.append((rep, a))

    print(f"MRV-342: starting {len(schedule)} runs ({len(arms)} arms, interleaved n={REPS})", flush=True)
    try:
        env_doc["card_start_log"] = start_card()
        print("Card ready:", env_doc["card_start_log"].splitlines()[-1], flush=True)
        t0 = time.monotonic()
        for idx, (rep, arm) in enumerate(schedule, 1):
            r = run_one(arm, rep)
            wall = r["wall_s"]
            cha_ins = r["cha"]["ins_wcilf"] / wall / 1e6
            m2p_ins = r["m2p1"]["ins_cha_ncb"] / wall / 1e6
            print(
                f"[{idx:02d}/{len(schedule)}] rep={rep} {arm['label']:<22} "
                f"mpps={r['aggr_mpps']:6.2f} cha={cha_ins:6.2f} occ={r['cha']['occ_entries']:5.1f} "
                f"res={r['cha']['wcilf_res_ns']:6.1f}ns m2p={m2p_ins:6.2f} "
                f"ne={r['m2p1']['ne_cha_ncb_duty_pct']:5.1f}% rej={r['m2p1']['crd_reject_ncb']} "
                f"irp={r['irp1']['occ_entries']:4.2f} iio={r['iio1']['wr_mpps']:6.2f} "
                f"L3={r['chase']['p50_ns']:5.1f}/{r['chase']['p99_ns']:6.1f}ns",
                flush=True,
            )
        env_doc["sweep_elapsed_s"] = round(time.monotonic() - t0, 2)
    finally:
        print("Restoring CN106 card...", flush=True)
        env_doc["card_restore_log"] = restore_card()
        print("Waiting 21 s for post-restore EDAC/AER settle...", flush=True)
        time.sleep(21.0)
        env_doc["host_after"] = read_host_env()
        env_doc["card_after"] = read_card_env()
        env_doc["ts_end_utc"] = utc_now()

        # Check deltas
        h0, h1 = env_doc["host_before"], env_doc["host_after"]
        c0, c1 = env_doc["card_before"], env_doc["card_after"]
        env_doc["audit_deltas"] = {
            "host_edac_ue_delta": sum(h1["edac_ue"].values()) - sum(h0["edac_ue"].values()),
            "host_edac_ce_delta": sum(h1["edac_ce"].values()) - sum(h0["edac_ce"].values()),
            "card_mc0_ue_delta": c1["mc0_ue"] - c0["mc0_ue"],
            "card_mc0_ce_delta": c1["mc0_ce"] - c0["mc0_ce"],
            "card_sei_uer_delta": c1["sei_uer"] - c0["sei_uer"],
            "card_smmu_fault_delta": c1["smmu_fault_lines"] - c0["smmu_fault_lines"],
            "aer_ep_nonfatal_delta": h1["aer_ep_99_00_0"]["nonfatal"] - h0["aer_ep_99_00_0"]["nonfatal"],
            "aer_ep_fatal_delta": h1["aer_ep_99_00_0"]["fatal"] - h0["aer_ep_99_00_0"]["fatal"],
            "aer_rp_nonfatal_delta": h1["aer_rp_98_01_0"]["rp_total_nonfatal"] - h0["aer_rp_98_01_0"]["rp_total_nonfatal"],
            "aer_rp_fatal_delta": h1["aer_rp_98_01_0"]["rp_total_fatal"] - h0["aer_rp_98_01_0"]["rp_total_fatal"],
        }
        ENV_PATH.write_text(json.dumps(env_doc, indent=2) + "\n")
        print("Audit deltas:", json.dumps(env_doc["audit_deltas"]), flush=True)


if __name__ == "__main__":
    main()
