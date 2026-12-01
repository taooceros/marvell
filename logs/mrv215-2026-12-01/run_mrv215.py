#!/usr/bin/env python3
"""MRV-215 Dual-Host 100GbE Linux Kernel `octeon_ep_vf` Zero-Modification
Upstream Memcached 1.6.45 UDP Socket Control Harness.

Compares 100% unmodified upstream Memcached 1.6.45 (`memcached -U 11211 -t 1`,
`github.com/memcached/memcached`, commit `2d51e364799bc9698bd4b11728ea978cea12da6e`,
0 lines modified) over the Linux kernel `octeon_ep_vf` UDP network stack on
`saturn cpu40` (NUMA-1 membind, 256 MiB mlocked slabs, hashpower=16, Murmur3,
segmented LRU) against MRV-206's DPDK SDP fair-full and DirectPush tiers:
  - `kernel_napi`        : Default interrupt-driven NAPI (`busy_poll=0, busy_read=0`),
                           1Q (`-l 3`, VF IRQs pinned to `cpu40`)
  - `kernel_busypoll`    : Kernel NAPI busy-polling (`busy_poll=50, busy_read=50`),
                           1Q (`-l 3`, single NAPI ID so `ep_busy_loop` polls 100% of RX)
  - `kernel_napi_4q`     : 4-core card / 4Q VF control (`-l 3-6`, `busy_poll=0`)
  - `kernel_busypoll_4q` : 4-core card / 4Q VF control (`-l 3-6`, `busy_poll=50`)

IRONCLAD HARDWARE SAFETY INVARIANTS:
  - NEVER touches control-plane PF `0000:99:00.0` (`ens1`, `10.10.0.1/24`) or
    card-side `sdp1-0` (`10.10.0.2/24`).
  - Operates EXCLUSIVELY on data-plane VF `0000:99:02.0` after verifying PCI
    `physfn == 0000:99:00.0`, `virtfn*` membership, Cavium/Marvell VF ID, and
    netdev name `!= ens1` / `!= sdp1-0`.
  - Saves pre-run sysctls and `irqbalance` state to `/tmp/mrv215_saved_state.json`,
    and ALWAYS restores `0000:99:02.0` -> `vfio-pci` (including `/dev/vfio/<group>`
    ownership), original sysctls, `irqbalance`, and CN106 `eth0/refl/pem_wc`
    baseline in `try ... finally` and `--restore`, followed by the 21 s EDAC/AER audit.
"""

import argparse
import getpass
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone

REPO_ROOT = pathlib.Path("/home/hongtao/dev/marvell")
MAIN_REPO_READONLY = pathlib.Path("/home/hongtao/dev/marvell")
LOG_DIR = REPO_ROOT / "logs" / "mrv215-2026-12-01"
HOST_MON_BIN = str(REPO_ROOT / "testbed" / "target" / "release" / "mrv215_host_mon")
CARD_LOCAL_BIN = str(REPO_ROOT / "testbed" / "target" / "aarch64-unknown-linux-gnu" / "release" / "mrv215_card")
CARD_BIN = "/root/bench/mrv215_card"
MERC_BIN = "/tmp/mrv215/mrv215_client"
UPSTREAM_MC_DIR = pathlib.Path("/tmp/mrv206-upstream/memcached")
UPSTREAM_MC_BIN = str(UPSTREAM_MC_DIR / "memcached")
UPSTREAM_MC_EXPECTED_HEAD = "2d51e364799bc9698bd4b11728ea978cea12da6e"
OCTEP_VF_SRC_DIR = MAIN_REPO_READONLY / "pcie_ep_octeon_host" / "drivers" / "octeon_ep_vf"
OCTEP_VF_BUILD_DIR = pathlib.Path("/tmp/mrv215-octeon-ep-vf-build")
VF_HELPER_INSTALLED = pathlib.Path("/usr/local/sbin/mrv215-vf-ctl")
VF_HELPER_LOCAL = REPO_ROOT / "bench" / "host_vf_kernel.sh"
HELPER_STATE_FILE = pathlib.Path("/run/mrv215_saved_state.json")
STATE_FILE = pathlib.Path("/tmp/mrv215_saved_state.json")
CARD_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "root@10.10.0.2"]
MERC_SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "mercury"]
ETH_DEV = "0002:02:00.0,scalar_enable=1"
SDP_CARD_DEV = "0002:01:00.2"
CARD_SYNC_PORT = 7539
HOST_MON_PORT = 7545

# Isolated data-plane VF subnet (disjoint from control plane 10.10.0.0/24 and 100GbE 10.10.100.0/24)
VF_HOST_IP = "10.10.200.1"
VF_HOST_CIDR = "10.10.200.1/24"
VF_CARD_IP = "10.10.200.2"
MC_PORT = 11211
DATA_CPU = 40
CTRL_CPU = 44

# Ironclad safety invariants
EXPECTED_PF_BDF = "0000:99:00.0"
DEFAULT_VF_BDF = "0000:99:02.0"
FORBIDDEN_BDFS = frozenset({EXPECTED_PF_BDF})
FORBIDDEN_IFACES = frozenset({"ens1", "sdp1-0", "lo"})
EXPECTED_VF_VENDOR = "0x177d"
EXPECTED_VF_DEVICES = frozenset({"0xb903", "0xba03", "0xb900", "0xba00"})
BDF_RE = re.compile(r"^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$")
IFACE_RE = re.compile(r"^[a-zA-Z0-9_.-]{1,15}$")

MANAGED_SYSCTLS = (
    "net.core.busy_poll",
    "net.core.busy_read",
    "net.core.rmem_default",
    "net.core.rmem_max",
    "net.core.wmem_default",
    "net.core.wmem_max",
    "net.core.netdev_max_backlog",
)


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat()


def sh(cmd, check=True, timeout=120):
    return subprocess.run(cmd, text=True, capture_output=True, check=check, timeout=timeout)


def sudo_sh(cmd, check=True, timeout=120):
    return sh(["sudo", "-n"] + cmd, check=check, timeout=timeout)


def detect_vf_control_mode(vf_helper: str = str(VF_HELPER_INSTALLED)) -> str:
    """Detect how host VF privileged transitions can be performed without interactive prompts."""
    if pathlib.Path(vf_helper).is_file():
        chk = sh(["sudo", "-n", vf_helper, "status"], check=False, timeout=10)
        if chk.returncode == 0:
            return "helper"
    if sh(["sudo", "-n", "true"], check=False, timeout=10).returncode == 0:
        return "direct_sudo"
    return "manual_no_sudo"


def prime_vf_arp(
    vf_host_ip: str = VF_HOST_IP,
    card_ip: str = VF_CARD_IP,
    expected_mac: str = None,
    timeout_s: float = 3.0,
) -> bool:
    """Trigger kernel ARP resolution for `card_ip` via non-root UDP probe so mrv215_card's
    built-in ARP responder populates the neighbor table without needing root `ip neigh`."""
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
                s.bind((vf_host_ip, 0))
                s.sendto(b"", (card_ip, 9))
        except OSError:
            pass
        out = sh(["ip", "neigh", "show", "to", card_ip], check=False).stdout.strip().lower()
        if expected_mac:
            if expected_mac.lower() in out and any(
                st in out for st in ("reachable", "stale", "delay", "permanent")
            ):
                return True
        elif out and any(st in out for st in ("reachable", "stale", "delay", "permanent")):
            return True
        time.sleep(0.05)
    return False
def ssh_card(script, check=True, timeout=60):
    return sh(CARD_SSH + [script], check=check, timeout=timeout)


def tcp_cmd(host: str, port: int, cmd: str, timeout: float = 20.0):
    with socket.create_connection((host, port), timeout=timeout) as s:
        s.settimeout(timeout)
        s.sendall((cmd + "\n").encode())
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
        return json.loads(buf.decode().strip())


# -----------------------------------------------------------------------------
# Ironclad VF & Control-Plane Safety Validators
# -----------------------------------------------------------------------------

def assert_safe_data_vf(vf_bdf: str, sysfs_root: str = "/sys") -> dict:
    """Strictly verify `vf_bdf` is a CN10K data-plane VF of PF 0000:99:00.0
    and NEVER the control-plane PF `0000:99:00.0` (`ens1`)."""
    if not isinstance(vf_bdf, str) or not BDF_RE.match(vf_bdf):
        raise ValueError(f"SAFETY REFUSED: malformed PCI BDF '{vf_bdf}'")
    if vf_bdf in FORBIDDEN_BDFS:
        raise ValueError(f"SAFETY REFUSED: BDF '{vf_bdf}' is the forbidden control-plane PF")

    sysfs = pathlib.Path(sysfs_root)
    pf_dir = sysfs / "bus" / "pci" / "devices" / EXPECTED_PF_BDF
    vf_dir = sysfs / "bus" / "pci" / "devices" / vf_bdf

    if not pf_dir.exists():
        raise RuntimeError(f"SAFETY REFUSED: expected PF {EXPECTED_PF_BDF} missing under {sysfs}")
    if not (pf_dir / "net" / "ens1").exists():
        raise RuntimeError(f"SAFETY REFUSED: control-plane interface ens1 missing on PF {EXPECTED_PF_BDF}")
    if not vf_dir.exists():
        raise RuntimeError(f"SAFETY REFUSED: VF {vf_bdf} does not exist under {sysfs}")

    physfn = vf_dir / "physfn"
    if not physfn.exists():
        raise ValueError(f"SAFETY REFUSED: {vf_bdf} has no physfn link (not a VF!)")
    physfn_target = os.path.basename(os.path.realpath(physfn))
    if physfn_target != EXPECTED_PF_BDF:
        raise ValueError(
            f"SAFETY REFUSED: {vf_bdf} physfn is '{physfn_target}', expected '{EXPECTED_PF_BDF}'"
        )

    virtfns = {os.path.basename(os.path.realpath(p)) for p in pf_dir.glob("virtfn*")}
    if vf_bdf not in virtfns:
        raise ValueError(
            f"SAFETY REFUSED: {vf_bdf} is not listed under {EXPECTED_PF_BDF}/virtfn* ({sorted(virtfns)})"
        )

    vendor = (vf_dir / "vendor").read_text().strip().lower()
    device = (vf_dir / "device").read_text().strip().lower()
    if vendor != EXPECTED_VF_VENDOR or device not in EXPECTED_VF_DEVICES:
        raise ValueError(
            f"SAFETY REFUSED: {vf_bdf} PCI ID {vendor}:{device} is not an allowed CN10K VF"
        )

    net_dir = vf_dir / "net"
    if net_dir.exists():
        for child in net_dir.iterdir():
            if child.name in FORBIDDEN_IFACES or child.name.startswith("sdp1-0"):
                raise ValueError(f"SAFETY REFUSED: {vf_bdf} owns forbidden interface '{child.name}'")

    iommu_link = vf_dir / "iommu_group"
    iommu_group = os.path.basename(os.path.realpath(iommu_link)) if iommu_link.exists() else None
    drv_link = vf_dir / "driver"
    cur_driver = os.path.basename(os.path.realpath(drv_link)) if drv_link.exists() else None

    return {
        "vf_bdf": vf_bdf,
        "physfn": physfn_target,
        "vendor": vendor,
        "device": device,
        "iommu_group": iommu_group,
        "driver": cur_driver,
    }


def assert_safe_vf_iface(vf_bdf: str, iface: str, sysfs_root: str = "/sys") -> str:
    """Strictly verify `iface` belongs to `vf_bdf` and is NEVER `ens1`, `sdp1-0`, or `lo`."""
    if not isinstance(iface, str) or not IFACE_RE.match(iface):
        raise ValueError(f"SAFETY REFUSED: invalid interface name '{iface}'")
    if iface in FORBIDDEN_IFACES or iface.startswith("sdp1-0") or iface == "ens1":
        raise ValueError(f"SAFETY REFUSED: interface '{iface}' is forbidden control plane")

    sysfs = pathlib.Path(sysfs_root)
    dev_link = sysfs / "class" / "net" / iface / "device"
    if not dev_link.exists():
        raise RuntimeError(f"SAFETY REFUSED: interface '{iface}' has no PCI device symlink")
    real_bdf = os.path.basename(os.path.realpath(dev_link))
    if real_bdf in FORBIDDEN_BDFS or real_bdf != vf_bdf:
        raise ValueError(
            f"SAFETY REFUSED: interface '{iface}' maps to PCI '{real_bdf}', expected data VF '{vf_bdf}'"
        )
    return iface


def discover_vf_iface(vf_bdf: str, sysfs_root: str = "/sys", timeout_s: float = 10.0) -> str:
    assert_safe_data_vf(vf_bdf, sysfs_root=sysfs_root)
    net_dir = pathlib.Path(sysfs_root) / "bus" / "pci" / "devices" / vf_bdf / "net"
    deadline = time.time() + timeout_s
    while True:
        if net_dir.exists():
            names = sorted(p.name for p in net_dir.iterdir() if p.is_dir())
            if len(names) == 1:
                return assert_safe_vf_iface(vf_bdf, names[0], sysfs_root=sysfs_root)
            if len(names) > 1:
                raise RuntimeError(f"Unexpected multiple netdevs on {vf_bdf}: {names}")
        if time.time() >= deadline:
            raise RuntimeError(f"Timed out waiting for netdev under {net_dir}")
        time.sleep(0.1)


def read_sysctl(key: str) -> str:
    p = pathlib.Path("/proc/sys") / key.replace(".", "/")
    return p.read_text().strip()


def write_sysctl(key: str, val: str):
    sudo_sh(["sysctl", "-w", f"{key}={val}"])


def read_merc_ethtool() -> dict:
    out = sh(
        MERC_SSH
        + [
            "ethtool -S ens6f1np1 | grep -E 'rx_out_of_buffer|rx_discards_phy|rx_crc_errors_phy|rx_err_lane' || true"
        ],
        check=False,
    ).stdout
    res = {}
    for line in out.splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            try:
                res[k.strip()] = int(v.strip())
            except ValueError:
                pass
    return res


def read_clocks_edac():
    gov = pathlib.Path(f"/sys/devices/system/cpu/cpu{DATA_CPU}/cpufreq/scaling_governor").read_text().strip()
    khz = int(pathlib.Path(f"/sys/devices/system/cpu/cpu{DATA_CPU}/cpufreq/scaling_cur_freq").read_text().strip())
    uncore = {}
    for p in sorted(pathlib.Path("/sys/devices/system/cpu/intel_uncore_frequency").glob("package_*")):
        uncore[p.name] = int((p / "current_freq_khz").read_text().strip())
    host_ue = []
    for p in sorted(pathlib.Path("/sys/devices/system/edac/mc").glob("mc*/ue_count")):
        host_ue.append(int(p.read_text().strip()))
    rp_aer = {}
    rp = pathlib.Path("/sys/bus/pci/devices/0000:98:01.0")
    for name in ("aer_rootport_total_err_cor", "aer_rootport_total_err_nonfatal", "aer_rootport_total_err_fatal"):
        f = rp / name
        rp_aer[name] = int(f.read_text().strip()) if f.exists() else -1
    card_raw = ssh_card(
        "echo mc0_ue=$(cat /sys/devices/system/edac/mc/mc0/ue_count 2>/dev/null || echo 0) "
        "mc0_ce=$(cat /sys/devices/system/edac/mc/mc0/ce_count 2>/dev/null || echo 0) "
        "ea0_ue=$(cat /sys/devices/system/edac/ea/ea0/ue_count 2>/dev/null || echo 0) "
        "ea0_ce=$(cat /sys/devices/system/edac/ea/ea0/ce_count 2>/dev/null || echo 0) "
        "sei_total=$(dmesg | grep -c 'EDAC DEVICE4' || echo 0)"
    ).stdout.strip()
    card_edac = {}
    for tok in card_raw.split():
        if "=" in tok:
            k, v = tok.split("=", 1)
            card_edac[k] = int(v)
    return {
        "ts": utc_now(),
        "saturn_cpu40_gov": gov,
        "saturn_cpu40_khz": khz,
        "saturn_uncore_khz": uncore,
        "saturn_edac_ue": host_ue,
        "saturn_edac_ue_sum": sum(host_ue),
        "saturn_rp_aer": rp_aer,
        "card_edac": card_edac,
    }


def profile_for_workload(wl: str) -> str:
    if wl in ("get8", "set8", "rw8", "8"):
        return "8"
    if wl in ("get128", "set128", "rw128", "128"):
        return "128"
    if wl in ("get1024", "set1024", "1024"):
        return "1024"
    if wl in ("get3840", "set3840", "3840"):
        return "3840"
    if wl in ("small_mix", "etc_small"):
        return "small_mix"
    return "etc_mix"


def parse_vf_irqs(interrupts_text: str, vf_iface: str) -> list:
    """Return list of `(irq_num_str, label)` for `<vf_iface>-q*` MSI-X IRQs only."""
    if vf_iface in FORBIDDEN_IFACES or vf_iface == "ens1":
        raise ValueError(f"SAFETY REFUSED: cannot query IRQs for forbidden iface '{vf_iface}'")
    q_prefix = f"{vf_iface}-q"
    found = []
    for line in interrupts_text.splitlines()[1:]:
        if ":" not in line:
            continue
        irq_str, rest = line.split(":", 1)
        irq_str = irq_str.strip()
        if not irq_str.isdigit():
            continue
        toks = rest.split()
        label = toks[-1] if toks else ""
        if label.startswith(q_prefix) or label == vf_iface:
            found.append((irq_str, label))
    return found


def verify_upstream_memcached_clean() -> dict:
    if not pathlib.Path(UPSTREAM_MC_BIN).is_file():
        raise RuntimeError(f"Upstream memcached binary missing: {UPSTREAM_MC_BIN}")
    head = sh(["git", "-C", str(UPSTREAM_MC_DIR), "rev-parse", "HEAD"]).stdout.strip()
    diff = sh(["git", "-C", str(UPSTREAM_MC_DIR), "diff", "--stat"]).stdout.strip()
    if head != UPSTREAM_MC_EXPECTED_HEAD:
        raise RuntimeError(f"Upstream memcached HEAD mismatch: {head} != {UPSTREAM_MC_EXPECTED_HEAD}")
    if diff != "":
        raise RuntimeError(f"Upstream memcached working tree is dirty:\n{diff}")
    ver = sh([UPSTREAM_MC_BIN, "-V"]).stdout.strip()
    return {"head": head, "diff": diff, "version": ver}


def ensure_octeon_ep_vf_module() -> bool:
    """Ensure `octeon_ep_vf` kernel module is loaded. Returns True if we loaded it."""
    if pathlib.Path("/sys/module/octeon_ep_vf").exists():
        return False
    kver = os.uname().release
    if sh(["modinfo", "octeon_ep_vf"], check=False).returncode == 0:
        sudo_sh(["modprobe", "octeon_ep_vf"])
        return True

    ko_path = OCTEP_VF_BUILD_DIR / "octeon_ep_vf.ko"
    need_build = True
    if ko_path.is_file():
        vm = sh(["modinfo", "-F", "vermagic", str(ko_path)], check=False).stdout.strip()
        if vm.startswith(kver + " "):
            need_build = False
    if need_build:
        if not OCTEP_VF_SRC_DIR.is_dir():
            raise RuntimeError(f"octeon_ep_vf source directory missing: {OCTEP_VF_SRC_DIR}")
        if OCTEP_VF_BUILD_DIR.exists():
            shutil.rmtree(OCTEP_VF_BUILD_DIR)
        shutil.copytree(OCTEP_VF_SRC_DIR, OCTEP_VF_BUILD_DIR)
        sh(
            [
                "taskset", "-c", "0-31",
                "make", "-C", f"/lib/modules/{kver}/build",
                f"M={OCTEP_VF_BUILD_DIR}", "CONFIG_OCTEON_EP_VF=m", "modules",
            ],
            timeout=180,
        )
        vm = sh(["modinfo", "-F", "vermagic", str(ko_path)]).stdout.strip()
        if not vm.startswith(kver + " "):
            raise RuntimeError(f"Built octeon_ep_vf.ko vermagic '{vm}' does not match kernel '{kver}'")
    sudo_sh(["insmod", str(ko_path)])
    if not pathlib.Path("/sys/module/octeon_ep_vf").exists():
        raise RuntimeError("octeon_ep_vf failed to load via insmod")
    return True


def is_octeon_ep_vf_loaded() -> bool:
    return pathlib.Path("/sys/module/octeon_ep_vf").exists()


def deploy_binaries():
    """Deploy compiled `mrv215_card` to CN106 and verify `mrv215_client` on mercury."""
    if not pathlib.Path(CARD_LOCAL_BIN).is_file():
        raise RuntimeError(f"Missing compiled card binary: {CARD_LOCAL_BIN}")
    sh(["scp", "-o", "BatchMode=yes", CARD_LOCAL_BIN, f"root@10.10.0.2:{CARD_BIN}"])
    ssh_card(f"chmod +x {CARD_BIN} && ls -lh {CARD_BIN}")
    chk = sh(MERC_SSH + [f"test -x {MERC_BIN} && echo OK || echo MISSING"]).stdout.strip()
    if chk != "OK":
        merc_src = REPO_ROOT / "testbed" / "mercury-client"
        sh(MERC_SSH + ["mkdir -p /tmp/mrv215"])
        sh([
            "scp", "-o", "BatchMode=yes",
            str(merc_src / "mrv206_client.rs"),
            str(merc_src / "mrv206_verbs_shim.c"),
            "mercury:/tmp/mrv215/",
        ])
        sh(
            MERC_SSH
            + [
                'export PATH="$HOME/.cargo/bin:$PATH"; '
                'RUSTC_BIN="$(command -v rustc || echo /home/hongtao/.cargo/bin/rustc)"; '
                'cd /tmp/mrv215 && gcc -O3 -c mrv206_verbs_shim.c -o mrv206_verbs_shim.o && '
                '"$RUSTC_BIN" --edition 2024 -O mrv206_client.rs '
                '-C link-arg=mrv206_verbs_shim.o -C link-arg=-libverbs -o mrv215_client'
            ],
            timeout=120,
        )
    print(f"Deployed {CARD_BIN} on CN106 and verified {MERC_BIN} on mercury.", flush=True)


def policy_params(policy: str) -> dict:
    table = {
        "kernel_napi":        {"ncores": 1, "busy_poll": 0,  "busy_read": 0,  "rx_mode": "cqe-peek"},
        "kernel_busypoll":    {"ncores": 1, "busy_poll": 50, "busy_read": 50, "rx_mode": "cqe-peek"},
        "kernel_napi_4q":     {"ncores": 4, "busy_poll": 0,  "busy_read": 0,  "rx_mode": "cqe-peek"},
        "kernel_busypoll_4q": {"ncores": 4, "busy_poll": 50, "busy_read": 50, "rx_mode": "cqe-peek"},
    }
    if policy not in table:
        raise ValueError(f"Unknown MRV-215 policy: {policy}")
    return table[policy]


def filter_policies(policies: list, policy_filter: str) -> list:
    if policy_filter == "all":
        return list(policies)
    if policy_filter == "napi":
        return [p for p in policies if policy_params(p)["busy_poll"] == 0]
    if policy_filter == "busypoll":
        return [p for p in policies if policy_params(p)["busy_poll"] > 0]
    raise ValueError(f"Unknown policy filter: {policy_filter}")


class KernelSdpStack:
    def __init__(
        self,
        vf_bdf: str = DEFAULT_VF_BDF,
        data_cpu: int = DATA_CPU,
        ctrl_cpu: int = CTRL_CPU,
        control_mode: str = None,
        vf_helper: str = str(VF_HELPER_INSTALLED),
    ):
        self.vf_bdf = vf_bdf
        self.data_cpu = data_cpu
        self.ctrl_cpu = ctrl_cpu
        self.vf_helper = vf_helper
        self.control_mode = control_mode if control_mode is not None else detect_vf_control_mode(vf_helper)
        self.vf_iface = None
        self.vf_mac = None
        self.vf_mtu = 9000
        self.vf_bound_kernel = False
        self.loaded_vf_module = False
        self.card_key = None
        self.card_sdp_mac = None
        self.host_key = None
        self.mc_proc = None
        self.mc_worker_tid = None
        self.mon_proc = None
    def _save_state_if_absent(self, loaded_mod: bool):
        if STATE_FILE.exists():
            return
        sysctls = {}
        for k in MANAGED_SYSCTLS:
            try:
                sysctls[k] = read_sysctl(k)
            except Exception:
                pass
        irqbal_active = sh(["systemctl", "is-active", "irqbalance"], check=False).stdout.strip() == "active"
        STATE_FILE.write_text(
            json.dumps(
                {
                    "ts": utc_now(),
                    "vf_bdf": self.vf_bdf,
                    "user": getpass.getuser(),
                    "sysctls": sysctls,
                    "irqbalance_was_active": irqbal_active,
                    "loaded_octeon_ep_vf": loaded_mod,
                },
                indent=2,
            )
        )

    def _run_helper(self, subcmd: str):
        return sudo_sh([self.vf_helper, subcmd])

    def bind_vf_to_kernel(self):
        if self.vf_bound_kernel and self.vf_iface is not None:
            assert_safe_vf_iface(self.vf_bdf, self.vf_iface)
            return

        info = assert_safe_data_vf(self.vf_bdf)

        if info["driver"] == "vfio-pci" and info.get("iommu_group"):
            # CN106 VF PCIe FLR does NOT clear SDP_R_IN_CNTS_ISM / SDP_R_OUT_CNTS_ISM
            # written by prior DPDK runs (ISM_EN|MSIX_DIS pointing to dead IOVAs).
            # Clear all 8 rings' ISM registers via VFIO before binding octeon_ep_vf.
            grp = info["iommu_group"]
            ism_py = (
                "import ctypes,mmap,os,struct; "
                "libc=ctypes.CDLL(None,use_errno=True); "
                "libc.ioctl.argtypes=[ctypes.c_int,ctypes.c_ulong,ctypes.c_void_p]; "
                "libc.ioctl.restype=ctypes.c_int; "
                f"c=os.open('/dev/vfio/vfio',os.O_RDWR); g=os.open('/dev/vfio/{grp}',os.O_RDWR); "
                "cv=ctypes.c_int(c); assert libc.ioctl(g,0x3b68,ctypes.byref(cv))==0; "
                "assert libc.ioctl(c,0x3b66,ctypes.c_void_p(1))==0; "
                f"d=libc.ioctl(g,0x3b6a,ctypes.create_string_buffer(b'{self.vf_bdf}')); assert d>=0; "
                "b=(ctypes.c_ubyte*32)(); struct.pack_into('IIIIQQ',b,0,32,0,0,0,0,0); "
                "assert libc.ioctl(d,0x3b6c,b)==0; _,_,_,_,sz,off=struct.unpack('IIIIQQ',bytes(b)); "
                "m=mmap.mmap(d,sz,mmap.MAP_SHARED,mmap.PROT_READ|mmap.PROT_WRITE,offset=off); "
                "[struct.pack_into('<Q',m,(q<<17)+r,v) for q in range(8) for r,v in ((0x10510,0),(0x10520,0),(0x10060,0xffffffff),(0x10110,0xffffffff),(0x10050,1<<59),(0x10100,1<<59))]; "
                "m.close(); os.close(d); os.close(g); os.close(c)"
            )
            sh(["/usr/bin/python3", "-c", ism_py], check=True, timeout=15)

        if self.control_mode == "helper":
            last_err = None
            for attempt in range(3):
                try:
                    self._run_helper("up")
                    last_err = None
                    break
                except subprocess.CalledProcessError as e:
                    last_err = e
                    time.sleep(0.4)
            if last_err is not None:
                raise last_err
            iface = discover_vf_iface(self.vf_bdf)
            assert_safe_vf_iface(self.vf_bdf, iface)
            self.vf_iface = iface
            self.vf_mtu = int(pathlib.Path(f"/sys/class/net/{iface}/mtu").read_text().strip())
            self.vf_mac = pathlib.Path(f"/sys/class/net/{iface}/address").read_text().strip()
            self.vf_bound_kernel = True
            print(
                f"[VF-UP/helper] {self.vf_bdf} -> octeon_ep_vf iface={self.vf_iface} mac={self.vf_mac} "
                f"ip={VF_HOST_CIDR} mtu={self.vf_mtu} irqs_pinned=cpu{self.data_cpu}",
                flush=True,
            )
            return

        if self.control_mode == "manual_no_sudo":
            if info["driver"] != "octeon_ep_vf":
                raise RuntimeError(
                    f"Root permission required to bind {self.vf_bdf} (currently '{info['driver']}') to octeon_ep_vf.\n"
                    f"Run as root first: sudo {VF_HELPER_LOCAL} up"
                )
            iface = discover_vf_iface(self.vf_bdf, timeout_s=2.0)
            assert_safe_vf_iface(self.vf_bdf, iface)
            addr_out = sh(["ip", "-4", "-br", "addr", "show", "dev", iface], check=False).stdout.strip()
            if VF_HOST_IP not in addr_out:
                raise RuntimeError(
                    f"Data VF {iface} is missing {VF_HOST_CIDR} (got: '{addr_out}').\n"
                    f"Run as root first: sudo {VF_HELPER_LOCAL} up"
                )
            if int(read_sysctl("net.core.rmem_max")) < 16777216:
                raise RuntimeError(
                    f"Socket buffer net.core.rmem_max={read_sysctl('net.core.rmem_max')} < 16777216.\n"
                    f"Run as root first: sudo {VF_HELPER_LOCAL} up"
                )
            self.vf_iface = iface
            self.vf_mtu = int(pathlib.Path(f"/sys/class/net/{iface}/mtu").read_text().strip())
            self.vf_mac = pathlib.Path(f"/sys/class/net/{iface}/address").read_text().strip()
            self.verify_vf_irqs_pinned()
            self.vf_bound_kernel = True
            print(
                f"[VF-UP/manual] {self.vf_bdf} -> octeon_ep_vf iface={self.vf_iface} mac={self.vf_mac} "
                f"ip={VF_HOST_CIDR} mtu={self.vf_mtu} irqs_pinned=cpu{self.data_cpu}",
                flush=True,
            )
            return

        # direct_sudo mode
        iommu_group = info["iommu_group"]
        if iommu_group is not None:
            vfio_dev = f"/dev/vfio/{iommu_group}"
            if pathlib.Path(vfio_dev).exists():
                chk = sh(["fuser", vfio_dev], check=False)
                if chk.returncode == 0 and chk.stdout.strip():
                    raise RuntimeError(
                        f"SAFETY REFUSED: {vfio_dev} is currently open by PID(s) {chk.stdout.strip()}"
                    )

        loaded_mod = ensure_octeon_ep_vf_module()
        self.loaded_vf_module = self.loaded_vf_module or loaded_mod
        self._save_state_if_absent(loaded_mod)

        # Stop irqbalance cleanly during measurement so VF IRQs never drift off cpu40
        if sh(["systemctl", "is-active", "irqbalance"], check=False).stdout.strip() == "active":
            sudo_sh(["systemctl", "stop", "irqbalance"])

        cur_drv = info["driver"]
        if cur_drv != "octeon_ep_vf":
            if cur_drv is not None:
                sudo_sh([
                    "sh", "-c",
                    f"echo {self.vf_bdf} > /sys/bus/pci/drivers/{cur_drv}/unbind",
                ])
            sudo_sh([
                "sh", "-c",
                f"echo octeon_ep_vf > /sys/bus/pci/devices/{self.vf_bdf}/driver_override && "
                f"echo {self.vf_bdf} > /sys/bus/pci/drivers_probe",
            ])

        iface = discover_vf_iface(self.vf_bdf)
        assert_safe_vf_iface(self.vf_bdf, iface)
        self.vf_iface = iface

        # Configure isolated data-plane VF IP & MTU (never touches ens1!)
        sudo_sh(["ip", "addr", "flush", "dev", iface])
        mtu_res = sudo_sh(["ip", "link", "set", "dev", iface, "mtu", "9000"], check=False)
        if mtu_res.returncode == 0:
            self.vf_mtu = 9000
        else:
            sudo_sh(["ip", "link", "set", "dev", iface, "mtu", "1500"])
            self.vf_mtu = 1500
        sudo_sh(["ip", "addr", "replace", VF_HOST_CIDR, "dev", iface])
        sudo_sh(["ip", "link", "set", "dev", iface, "up"])

        # Wait briefly for carrier and read VF MAC
        for _ in range(40):
            carrier_p = pathlib.Path(f"/sys/class/net/{iface}/carrier")
            if carrier_p.exists() and carrier_p.read_text().strip() == "1":
                break
            time.sleep(0.1)
        self.vf_mac = pathlib.Path(f"/sys/class/net/{iface}/address").read_text().strip()

        # Disable RPS on VF queues so softirq stays strictly on data_cpu
        for rps in pathlib.Path(f"/sys/class/net/{iface}/queues").glob("rx-*/rps_cpus"):
            sudo_sh(["sh", "-c", f"echo 0 > {rps}"], check=False)

        # Raise socket buffer sysctls before starting unmodified memcached
        write_sysctl("net.core.rmem_default", "16777216")
        write_sysctl("net.core.rmem_max", "16777216")
        write_sysctl("net.core.wmem_default", "16777216")
        write_sysctl("net.core.wmem_max", "16777216")
        write_sysctl("net.core.netdev_max_backlog", "16384")

        self.pin_vf_irqs()
        self.vf_bound_kernel = True
        print(
            f"[VF-UP] {self.vf_bdf} -> octeon_ep_vf iface={self.vf_iface} mac={self.vf_mac} "
            f"ip={VF_HOST_CIDR} mtu={self.vf_mtu} irqs_pinned=cpu{self.data_cpu}",
            flush=True,
        )

    def set_busy_poll(self, busy_poll: int, busy_read: int):
        cur_bp = int(read_sysctl("net.core.busy_poll"))
        cur_br = int(read_sysctl("net.core.busy_read"))
        if cur_bp == busy_poll and cur_br == busy_read:
            return
        if self.control_mode == "helper":
            self._run_helper("busypoll-on" if busy_poll > 0 else "busypoll-off")
        elif self.control_mode == "direct_sudo":
            write_sysctl("net.core.busy_poll", str(busy_poll))
            write_sysctl("net.core.busy_read", str(busy_read))
        else:
            sub = "busypoll-on" if busy_poll > 0 else "busypoll-off"
            raise RuntimeError(
                f"Root permission required to set busy_poll={busy_poll}/busy_read={busy_read} "
                f"(currently {cur_bp}/{cur_br}).\nRun as root: sudo {VF_HELPER_LOCAL} {sub}"
            )

    def pin_vf_irqs(self):
        assert self.vf_iface is not None
        assert_safe_vf_iface(self.vf_bdf, self.vf_iface)
        if self.control_mode == "helper":
            self._run_helper("pin-irqs")
            return
        txt = pathlib.Path("/proc/interrupts").read_text()
        irqs = parse_vf_irqs(txt, self.vf_iface)
        if not irqs:
            raise RuntimeError(f"No MSI-X IRQs found in /proc/interrupts for {self.vf_iface}")
        for irq_num, _label in irqs:
            sudo_sh(["sh", "-c", f"echo {self.data_cpu} > /proc/irq/{irq_num}/smp_affinity_list"])

    def verify_vf_irqs_pinned(self):
        assert self.vf_iface is not None
        txt = pathlib.Path("/proc/interrupts").read_text()
        irqs = parse_vf_irqs(txt, self.vf_iface)
        if not irqs:
            raise RuntimeError(f"No MSI-X IRQs found in /proc/interrupts for {self.vf_iface}")
        mismatched = []
        for irq_num, label in irqs:
            aff = pathlib.Path(f"/proc/irq/{irq_num}/smp_affinity_list").read_text().strip()
            if aff != str(self.data_cpu):
                mismatched.append((irq_num, label, aff))
        if not mismatched:
            return
        if self.control_mode == "helper":
            self._run_helper("pin-irqs")
        elif self.control_mode == "direct_sudo":
            for irq_num, _label, _aff in mismatched:
                sudo_sh(["sh", "-c", f"echo {self.data_cpu} > /proc/irq/{irq_num}/smp_affinity_list"])
        else:
            raise RuntimeError(
                f"VF IRQ affinity mismatch {mismatched} != cpu{self.data_cpu}.\n"
                f"Run as root: sudo {VF_HELPER_LOCAL} pin-irqs"
            )
        for irq_num, label, _ in mismatched:
            aff2 = pathlib.Path(f"/proc/irq/{irq_num}/smp_affinity_list").read_text().strip()
            if aff2 != str(self.data_cpu):
                raise RuntimeError(f"IRQ {irq_num} ({label}) affinity is '{aff2}', expected '{self.data_cpu}'")
    def stop_host(self):
        if self.mon_proc is not None:
            try:
                tcp_cmd("127.0.0.1", HOST_MON_PORT, "QUIT", timeout=3.0)
            except Exception:
                pass
            try:
                self.mon_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.mon_proc.terminate()
                try:
                    self.mon_proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    self.mon_proc.kill()
            self.mon_proc = None

        if self.mc_proc is not None:
            self.mc_proc.terminate()
            try:
                self.mc_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.mc_proc.kill()
            self.mc_proc = None
            self.mc_worker_tid = None
        self.host_key = None

    def stop_card(self):
        ssh_card(
            "tmux send-keys -t m215 C-c 2>/dev/null || true; sleep 0.6; "
            "tmux kill-session -t m215 2>/dev/null || true; sleep 0.2; rm -f /dev/hugepages/m215*",
            check=False,
        )
        self.card_key = None
        self.card_sdp_mac = None

    def stop_all_procs(self):
        self.stop_host()
        self.stop_card()
        sh(MERC_SSH + ["pkill -x mrv215_client 2>/dev/null || true"], check=False)
    def restore_vf_to_vfio(self) -> dict:
        """Strictly restore data-plane VF `0000:99:02.0` back to `vfio-pci`, restore
        `/dev/vfio/<group>` ownership, sysctls, and `irqbalance`, without touching `ens1`."""
        self.stop_host()
        if self.control_mode == "helper":
            self._run_helper("down")
            info_after = assert_safe_data_vf(self.vf_bdf)
            if info_after["driver"] != "vfio-pci":
                raise RuntimeError(f"Helper failed to restore {self.vf_bdf} to vfio-pci (driver={info_after['driver']})")
            self.vf_iface = None
            self.vf_mac = None
            self.vf_bound_kernel = False
            self.loaded_vf_module = False
            ens1_ip = sh(["ip", "-br", "addr", "show", "ens1"], check=False).stdout.strip()
            return {
                "vf_bdf": self.vf_bdf,
                "vf_driver": info_after["driver"],
                "iommu_group": info_after["iommu_group"],
                "ens1_status": ens1_ip,
                "octeon_ep_vf_loaded": is_octeon_ep_vf_loaded(),
            }

        if self.control_mode == "manual_no_sudo":
            info_now = assert_safe_data_vf(self.vf_bdf)
            ens1_ip = sh(["ip", "-br", "addr", "show", "ens1"], check=False).stdout.strip()
            return {
                "vf_bdf": self.vf_bdf,
                "vf_driver": info_now["driver"],
                "iommu_group": info_now["iommu_group"],
                "ens1_status": ens1_ip,
                "octeon_ep_vf_loaded": is_octeon_ep_vf_loaded(),
                "manual_down_required": info_now["driver"] != "vfio-pci" or is_octeon_ep_vf_loaded(),
                "manual_down_cmd": f"sudo {VF_HELPER_LOCAL} down",
            }

        saved = None
        if STATE_FILE.exists():
            try:
                saved = json.loads(STATE_FILE.read_text())
            except Exception:
                saved = None
        try:
            info = assert_safe_data_vf(self.vf_bdf)

            # Bring down and flush ONLY the verified data VF interface (never ens1!)
            vf_net_dir = pathlib.Path(f"/sys/bus/pci/devices/{self.vf_bdf}/net")
            if vf_net_dir.exists():
                for child in vf_net_dir.iterdir():
                    if child.is_dir():
                        iface = assert_safe_vf_iface(self.vf_bdf, child.name)
                        sudo_sh(["ip", "neigh", "flush", "dev", iface], check=False)
                        sudo_sh(["ip", "addr", "flush", "dev", iface], check=False)
                        sudo_sh(["ip", "link", "set", "dev", iface, "down"], check=False)

            cur_drv = info["driver"]
            if cur_drv != "vfio-pci":
                if cur_drv is not None:
                    sudo_sh([
                        "sh", "-c",
                        f"echo {self.vf_bdf} > /sys/bus/pci/drivers/{cur_drv}/unbind",
                    ])
                sudo_sh([
                    "sh", "-c",
                    f"echo vfio-pci > /sys/bus/pci/devices/{self.vf_bdf}/driver_override && "
                    f"echo {self.vf_bdf} > /sys/bus/pci/drivers_probe",
                ])

            # Verify vfio-pci binding and restore /dev/vfio/<group> ownership for non-root DPDK
            info_after = assert_safe_data_vf(self.vf_bdf)
            if info_after["driver"] != "vfio-pci":
                raise RuntimeError(f"Failed to restore {self.vf_bdf} to vfio-pci (driver={info_after['driver']})")
            owner = (saved or {}).get("user") or getpass.getuser()
            if info_after["iommu_group"] is not None:
                sudo_sh(["chown", owner, f"/dev/vfio/{info_after['iommu_group']}"])
        finally:
            # Restore original sysctls
            if saved and "sysctls" in saved:
                for k, v in saved["sysctls"].items():
                    try:
                        write_sysctl(k, str(v))
                    except Exception:
                        pass
            else:
                for k in ("net.core.busy_poll", "net.core.busy_read"):
                    try:
                        write_sysctl(k, "0")
                    except Exception:
                        pass

            # Unload octeon_ep_vf if we loaded it and nothing uses it
            should_rmmod = self.loaded_vf_module or bool((saved or {}).get("loaded_octeon_ep_vf", False))
            if should_rmmod and is_octeon_ep_vf_loaded():
                sudo_sh(["rmmod", "octeon_ep_vf"], check=False)

            # Restore irqbalance if it was active before MRV-215
            if saved and saved.get("irqbalance_was_active"):
                sudo_sh(["systemctl", "start", "irqbalance"], check=False)

            if STATE_FILE.exists():
                STATE_FILE.unlink()

            self.vf_iface = None
            self.vf_mac = None
            self.vf_bound_kernel = False
            self.loaded_vf_module = False

        ens1_ip = sh(["ip", "-br", "addr", "show", "ens1"], check=False).stdout.strip()
        return {
            "vf_bdf": self.vf_bdf,
            "vf_driver": info_after["driver"],
            "iommu_group": info_after["iommu_group"],
            "ens1_status": ens1_ip,
            "octeon_ep_vf_loaded": is_octeon_ep_vf_loaded(),
        }

    def ensure_stack(self, policy: str):
        p = policy_params(policy)
        ncores = p["ncores"]
        busy_poll = p["busy_poll"]
        busy_read = p["busy_read"]
        rx_mode = p["rx_mode"]

        # 1. Bind data VF to octeon_ep_vf (never touches ens1!)
        self.bind_vf_to_kernel()

        # 2. Configure busy_poll / busy_read sysctls for this policy
        self.set_busy_poll(busy_poll, busy_read)
        # 3. Start/ensure CN106 card bridge `mrv215_card`
        c_key = (ncores, rx_mode, self.vf_mtu)
        if self.card_key != c_key:
            self.stop_card()
            ssh_card(
                "tmux send-keys -t refl C-c 2>/dev/null || true; sleep 0.3; "
                "tmux kill-session -t refl 2>/dev/null || true; rm -f /dev/hugepages/refl*; "
                "ip link set eth0 down 2>/dev/null || true; "
                "drv=$(basename $(readlink -f /sys/bus/pci/devices/0002:02:00.0/driver) 2>/dev/null || echo none); "
                'if [ "$drv" != "vfio-pci" ]; then dpdk-devbind.py -b vfio-pci 0002:02:00.0; fi; '
                f"drv2=$(basename $(readlink -f /sys/bus/pci/devices/{SDP_CARD_DEV}/driver) 2>/dev/null || echo none); "
                f'if [ "$drv2" != "vfio-pci" ]; then sh /root/bench/dpdk_up.sh {SDP_CARD_DEV}; fi'
            )
            lcores = "3-6" if ncores == 4 else "3"
            rss_flag = " --no-sdp-rss" if ncores == 1 else ""
            cmd = (
                f"{CARD_BIN} -l {lcores} -a {ETH_DEV} -a {SDP_CARD_DEV} --file-prefix=m215 -- "
                f"--rx-mode {rx_mode} --sdp-mtu {self.vf_mtu} --host-mac {self.vf_mac} "
                f"--host-ip {VF_HOST_IP} --card-sdp-ip {VF_CARD_IP}{rss_flag}"
            )
            out = ssh_card(
                f'rm -f /tmp/m215_card.log; '
                f'tmux new-session -d -s m215 "{cmd} > /tmp/m215_card.log 2>&1"; '
                f'for i in $(seq 1 80); do grep -q "MRV215_CARD kernel_sdp ready" /tmp/m215_card.log 2>/dev/null && break; sleep 0.15; done; '
                f'grep "MRV215_CARD kernel_sdp ready" /tmp/m215_card.log'
            ).stdout.strip()
            m = re.search(r"sdp_mac=([0-9a-f:]{17})", out)
            if not m:
                raise RuntimeError(f"Could not parse sdp_mac from mrv215_card banner:\n{out}")
            self.card_sdp_mac = m.group(1)
            self.card_key = c_key
            # Populate ARP entry on host VF for card sdp1-1 (direct sudo or live ARP responder)
            if self.control_mode == "direct_sudo":
                sudo_sh([
                    "ip", "neigh", "replace", VF_CARD_IP,
                    "lladdr", self.card_sdp_mac,
                    "dev", self.vf_iface,
                    "nud", "permanent",
                ])
            else:
                if not prime_vf_arp(VF_HOST_IP, VF_CARD_IP, expected_mac=self.card_sdp_mac, timeout_s=4.0):
                    raise RuntimeError(
                        f"ARP resolution for {VF_CARD_IP} ({self.card_sdp_mac}) on {self.vf_iface} timed out"
                    )
        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, f"SET_HOST_MAC {self.vf_mac}")

        # 4. Ensure 100% unmodified upstream Memcached + non-intrusive `mrv215_host_mon`
        h_key = (self.vf_iface, self.data_cpu)
        if (
            self.host_key != h_key
            or self.mc_proc is None
            or self.mc_proc.poll() is not None
            or self.mon_proc is None
            or self.mon_proc.poll() is not None
        ):
            self.stop_host()
            verify_upstream_memcached_clean()
            # Start unmodified upstream memcached with main/maint on ctrl_cpu and memory on NUMA 1
            prefix = ["numactl", "--membind=1"] if shutil.which("numactl") else []
            mc_cmd = prefix + [
                "taskset", "-c", str(self.ctrl_cpu),
                UPSTREAM_MC_BIN,
                "-l", VF_HOST_IP,
                "-p", str(MC_PORT),
                "-U", str(MC_PORT),
                "-t", "1",
                "-m", "256",
                "-k",
                "-c", "1024",
                "-o", "hashpower=16,hash_algorithm=murmur3,no_lru_crawler,no_slab_reassign,slab_automove=0",
            ]
            mc_log = pathlib.Path("/tmp/m215_memcached.log")
            with open(mc_log, "w") as f:
                self.mc_proc = subprocess.Popen(mc_cmd, stdout=f, stderr=subprocess.STDOUT)

            # Wait for TCP 11211 ready and discover/pin `mc-worker` exclusively to data_cpu (cpu40)
            worker_tid = None
            for _ in range(100):
                if self.mc_proc.poll() is not None:
                    raise RuntimeError(f"memcached exited early:\n{mc_log.read_text()}")
                tdir = pathlib.Path(f"/proc/{self.mc_proc.pid}/task")
                if tdir.exists():
                    for ent in tdir.iterdir():
                        try:
                            if (ent / "comm").read_text().strip() == "mc-worker":
                                worker_tid = int(ent.name)
                                break
                        except OSError:
                            pass
                if worker_tid is not None:
                    try:
                        with socket.create_connection((VF_HOST_IP, MC_PORT), timeout=0.5):
                            break
                    except OSError:
                        pass
                time.sleep(0.05)
            if worker_tid is None:
                raise RuntimeError(f"Could not find mc-worker thread for memcached pid={self.mc_proc.pid}")
            sh(["taskset", "-pc", str(self.data_cpu), str(worker_tid)])
            self.mc_worker_tid = worker_tid

            # Launch non-intrusive monitor/populator on ctrl_cpu (cpu44)
            mon_cmd = [
                HOST_MON_BIN,
                "--mc-addr", f"{VF_HOST_IP}:{MC_PORT}",
                "--mc-pid", str(self.mc_proc.pid),
                "--mc-worker-tid", str(worker_tid),
                "--vf-iface", self.vf_iface,
                "--data-cpu", str(self.data_cpu),
                "--ctrl-cpu", str(self.ctrl_cpu),
                "--mc-profile", "etc_mix",
                "--prewarm-all", "true",
                "--pmu", "true",
                "--ctrl", f"127.0.0.1:{HOST_MON_PORT}",
            ]
            mon_log = pathlib.Path("/tmp/m215_host_mon.log")
            with open(mon_log, "w") as f:
                self.mon_proc = subprocess.Popen(mon_cmd, stdout=f, stderr=subprocess.STDOUT)
            for _ in range(150):
                if self.mon_proc.poll() is not None:
                    raise RuntimeError(f"mrv215_host_mon exited early:\n{mon_log.read_text()}")
                txt = mon_log.read_text()
                if "MRV215_HOST_MON READY" in txt:
                    time.sleep(0.05)
                    self.host_key = h_key
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"mrv215_host_mon ready timeout:\n{mon_log.read_text()}")

        self.verify_vf_irqs_pinned()

    def restore_baseline(self, skip_vf_restore: bool = False) -> dict:
        self.stop_all_procs()
        vf_res = {"skipped": True} if skip_vf_restore else self.restore_vf_to_vfio()
        out = ssh_card(
            "dpdk-devbind.py -b rvu_nicpf 0002:02:00.0; "
            "sleep 1.5; "
            "ip addr flush dev eth0 2>/dev/null || true; "
            "ip addr add 10.10.100.2/24 dev eth0; "
            "ip link set eth0 up; "
            "sleep 2.0; "
            "lsmod | grep -q '^pem_wc ' && rmmod pem_wc || true; "
            "tmux kill-session -t refl 2>/dev/null || true; "
            "rm -f /dev/hugepages/refl*; "
            "tmux new-session -d -s refl /root/bench/reflector-rs -l 3 -a 0002:01:00.2 --file-prefix=refl; "
            "sleep 1.0; "
            "ethtool eth0 | grep -E 'Speed|Link detected'; "
            "ping -c 2 -W 1 10.10.100.1 | tail -n 2; "
            "tmux ls; "
            "lsmod | grep pem_wc || echo 'pem_wc unloaded'"
        ).stdout.strip()
        merc_chk = sh(MERC_SSH + ["pgrep -x mrv215_client || echo 'mercury clean'"], check=False).stdout.strip()
        return {"vf_restore": vf_res, "card_restore_stdout": out, "mercury_check": merc_chk}


def run_client_synced(
    workload: str,
    key_dist: str,
    drive_mode: str,
    window: int,
    rate_krps: float,
    threads: int,
    warmup_ms: int,
    duration_ms: int,
    seed: int,
    set_pct: int = 5,
    timeout: int = 60,
    card_queues: int = 1,
):
    prof = profile_for_workload(workload)
    r_host = tcp_cmd("127.0.0.1", HOST_MON_PORT, f"RESET {prof}", timeout=30.0)
    if not r_host.get("ok"):
        raise RuntimeError(f"host RESET {prof} failed: {r_host}")
    tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET_PEERS")
    merc_eth_before = read_merc_ethtool()

    mcmd = (
        f"{MERC_BIN} --dev mlx5_2 --sgid 3 --cpu 4 --threads {threads} --card-queues {card_queues} "
        f"--mode {drive_mode} --workload {workload} --key-dist {key_dist} --set-pct {set_pct} "
        f"--window {window} --rate-krps {rate_krps:.3f} "
        f"--warmup-ms {warmup_ms} --duration-ms {duration_ms} --seed {seed} --sync-reset"
    )
    p = subprocess.Popen(
        MERC_SSH + [mcmd],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    lines = []
    warmup_seen = False
    t0 = time.time()
    try:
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
            p.kill()
            out, err = p.communicate(timeout=5)
            raise RuntimeError(f"mercury client did not emit WARMUP_DONE:\n{''.join(lines)}{out}\n{err}")

        tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "RESET")
        r_mon = tcp_cmd("127.0.0.1", HOST_MON_PORT, "RESET")
        if not r_mon.get("ok"):
            raise RuntimeError(f"host RESET post-warmup failed: {r_mon}")
        tad_before = tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP")

        p.stdin.write("GO\n")
        p.stdin.flush()
        p.stdin.close()

        t1 = time.time()
        while time.time() - t1 < timeout:
            line = p.stdout.readline()
            if not line:
                break
            lines.append(line)
            if "MEAS_DONE" in line:
                break

        host_stats = tcp_cmd("127.0.0.1", HOST_MON_PORT, "STATS")
        card_stats = tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "STATS")
        tad_after = tcp_cmd("10.10.0.2", CARD_SYNC_PORT, "PMU_SNAP")

        rest_out, err = p.communicate(timeout=timeout)
        lines.append(rest_out or "")
        full_out = "".join(lines)

        client_json = None
        for l in full_out.splitlines():
            if l.startswith("MRV206_CLIENT_JSON "):
                client_json = json.loads(l[len("MRV206_CLIENT_JSON "):])
                break
        merc_eth_after = read_merc_ethtool()
        merc_eth_delta = {
            k: merc_eth_after.get(k, 0) - merc_eth_before.get(k, 0)
            for k in set(merc_eth_before) | set(merc_eth_after)
        }
        if client_json is None:
            raise RuntimeError(f"Missing MRV206_CLIENT_JSON (rc={p.returncode}):\n{full_out}\n{err}")
        client_json["merc_ethtool_delta"] = merc_eth_delta
        client_json["client_rc"] = p.returncode

        tad_delta = {}
        for k in tad_after:
            if k in tad_before:
                tad_delta[k] = {
                    "val": tad_after[k]["val"] - tad_before[k]["val"],
                    "pct": min(tad_before[k]["pct"], tad_after[k]["pct"]),
                }
        return client_json, host_stats, card_stats, tad_delta
    except Exception:
        if p.poll() is None:
            p.kill()
            try:
                p.communicate(timeout=3)
            except Exception:
                pass
        raise


def verify_run(drive_mode: str, c: dict, h: dict, k: dict, data_cpu: int = DATA_CPU) -> list:
    errs = []
    if (
        not c.get("verified")
        or c["lost"] != 0
        or c["bad"] != 0
        or c.get("proto_err", 0) != 0
        or c.get("val_err", 0) != 0
        or c["torn"] != 0
        or c["send_err"] != 0
    ):
        errs.append(
            f"client lost={c['lost']} bad={c['bad']} proto={c.get('proto_err')} "
            f"val={c.get('val_err')} torn={c['torn']} serr={c['send_err']}"
        )
    if drive_mode == "poisson" and c.get("window_cap_hits", 0) != 0:
        errs.append(f"poisson window_cap_hits={c.get('window_cap_hits')}")
    eth_d = c.get("merc_ethtool_delta") or {}
    for ek in ("rx_out_of_buffer", "rx_discards_phy", "rx_crc_errors_phy"):
        if eth_d.get(ek, 0) != 0:
            errs.append(f"merc_{ek}={eth_d.get(ek)}")

    if (
        k.get("bad_wire", 0) != 0
        or k.get("bad_host", 0) != 0
        or k.get("sdp_reasm_err", 0) != 0
        or k.get("eth_imissed", 0) != 0
        or k.get("eth_ierrors", 0) != 0
        or k.get("eth_oerrors", 0) != 0
        or k.get("eth_tx_drops", 0) != 0
        or k.get("sdp_tx_drops", 0) != 0
        or k.get("sdp_imissed", 0) != 0
        or k.get("sdp_ierrors", 0) != 0
        or k.get("sdp_oerrors", 0) != 0
    ):
        errs.append(
            f"card bad_wire={k.get('bad_wire')} bad_host={k.get('bad_host')} reasm_err={k.get('sdp_reasm_err')} "
            f"eth_drop={k.get('eth_tx_drops')} sdp_drop={k.get('sdp_tx_drops')} "
            f"eth_imiss={k.get('eth_imissed')} sdp_imiss={k.get('sdp_imissed')}"
        )

    if h is None or "err" in h:
        errs.append(f"host error={h}")
        return errs

    if h.get("mc_misses", 0) != 0 or h.get("mc_errors", 0) != 0 or h.get("page_faults", 0) != 0:
        errs.append(
            f"host mc_miss={h.get('mc_misses')} mc_err={h.get('mc_errors')} pf={h.get('page_faults')}"
        )
    ms = h.get("mc_stats") or {}
    if ms.get("evictions", 0) != 0 or ms.get("get_misses", 0) != 0:
        errs.append(f"mc evictions={ms.get('evictions')} get_misses={ms.get('get_misses')}")
    pmu = h.get("pmu") or {}
    if pmu:
        if pmu.get("page_faults", 0) != 0:
            errs.append(f"pmu page_faults={pmu.get('page_faults')}")
        if pmu.get("min_running_pct", 100.0) < 99.5:
            errs.append(f"host pmu mux min_running_pct={pmu.get('min_running_pct')}")

    kern = h.get("kernel") or {}
    if kern:
        for kk in (
            "vf_rx_dropped",
            "vf_tx_dropped",
            "vf_rx_errors",
            "vf_tx_errors",
            "vf_rx_missed_errors",
            "udp_no_ports",
            "udp_in_errors",
            "udp_rcvbuf_errors",
            "udp_sndbuf_errors",
            "udp_in_csum_errors",
            "vf_irqs_other_cpus",
        ):
            if kern.get(kk, 0) != 0:
                errs.append(f"kernel {kk}={kern.get(kk)}")
        wcpu = kern.get("worker_last_cpu", data_cpu)
        if wcpu != -1 and wcpu != data_cpu:
            errs.append(f"worker_last_cpu={wcpu} != {data_cpu}")
    return errs


def append_jsonl(path: pathlib.Path, rec: dict):
    with open(path, "a") as f:
        f.write(json.dumps(rec) + "\n")


def run_verified_repeat(
    stack: KernelSdpStack,
    runs_path: pathlib.Path,
    attempts_path: pathlib.Path,
    section: str,
    run_id: str,
    rep: int,
    policy: str,
    workload: str,
    key_dist: str,
    drive_mode: str,
    window: int,
    rate_krps: float,
    threads: int = 4,
    warmup_ms: int = 400,
    duration_ms: int = 3000,
    set_pct: int = 5,
    max_attempts: int = 4,
    seed_base: int = 215000,
):
    cq = policy_params(policy)["ncores"]
    for att in range(1, max_attempts + 1):
        stack.ensure_stack(policy)
        seed = seed_base + rep * 997 + att * 31
        c, h, k, tad = run_client_synced(
            workload, key_dist, drive_mode, window, rate_krps, threads,
            warmup_ms=warmup_ms, duration_ms=duration_ms, seed=seed,
            set_pct=set_pct, card_queues=cq,
        )
        errs = verify_run(drive_mode, c, h, k, data_cpu=stack.data_cpu)
        rec = {
            "ts": utc_now(),
            "section": section,
            "run_id": run_id,
            "rep": rep,
            "attempt": att,
            "verified": len(errs) == 0,
            "errors": errs,
            "policy": policy,
            "policy_params": policy_params(policy),
            "vf_bdf": stack.vf_bdf,
            "vf_iface": stack.vf_iface,
            "vf_mtu": stack.vf_mtu,
            "workload": workload,
            "key_dist": key_dist,
            "drive_mode": drive_mode,
            "window": window,
            "rate_krps": rate_krps,
            "threads": threads,
            "set_pct": set_pct,
            "warmup_ms": warmup_ms,
            "duration_ms": duration_ms,
            "client": c,
            "host": h,
            "card": k,
            "tad_delta": tad,
        }
        append_jsonl(attempts_path, rec)
        pmu = (h or {}).get("pmu") or {}
        kern = (h or {}).get("kernel") or {}
        print(
            f"  [{section}] {run_id} r={rep} a={att} | {c['achieved_mrps']:6.3f} Mrps "
            f"p50={c['tot_p50_us']:7.2f}us p99={c['tot_p99_us']:7.2f}us sm99={c['small_p99_us']:7.2f}us "
            f"cyc={pmu.get('cycles_per_req',0):7.0f} imc={pmu.get('imc_bytes_per_req',0):6.1f}B "
            f"irq/op={kern.get('irqs_per_req',0):.3f} rx_sirq/op={kern.get('net_rx_softirqs_per_req',0):.3f} "
            f"| {'OK' if not errs else 'RETRY:' + ';'.join(errs)}",
            flush=True,
        )
        if not errs:
            append_jsonl(runs_path, rec)
            return rec
        eth_d = c.get("merc_ethtool_delta") or {}
        if (
            drive_mode == "poisson"
            and eth_d.get("rx_crc_errors_phy", 0) == 0
            and (c.get("window_cap_hits", 0) > 1000 or c.get("lost", 0) > 50 or kern.get("udp_rcvbuf_errors", 0) > 50)
        ):
            raise RuntimeError(f"Open-loop knee saturated for {run_id} rep={rep}: {'; '.join(errs)}")
        time.sleep(0.3)
    raise RuntimeError(f"Exhausted {max_attempts} attempts for {run_id} rep={rep}")


def build_campaign_plan():
    """Return deterministic MRV-215 campaign specification matching MRV-206 workloads."""
    sat_workloads = [
        ("get8",      "zipf",    64, 3000),
        ("get8",      "zipf",     4, 2000),
        ("set8",      "zipf",    64, 3000),
        ("get128",    "zipf",    64, 3000),
        ("set128",    "zipf",    64, 3000),
        ("get1024",   "zipf",    64, 3000),
        ("get3840",   "zipf",    64, 3000),
        ("set3840",   "zipf",    64, 3000),
        ("small_mix", "zipf",    64, 3000),
        ("etc_mix",   "zipf",    64, 3000),
        ("etc_mix",   "zipf",     4, 2000),
        ("etc_mix",   "uniform", 64, 3000),
    ]
    poisson_curves = [
        ("get8",    "zipf", [10.0, 25.0, 50.0, 75.0, 100.0, 150.0, 200.0, 250.0, 300.0, 400.0, 500.0, 600.0, 800.0, 1000.0]),
        ("get128",  "zipf", [10.0, 25.0, 50.0, 75.0, 100.0, 150.0, 200.0, 250.0, 300.0, 400.0, 500.0, 600.0, 800.0]),
        ("etc_mix", "zipf", [10.0, 25.0, 50.0, 75.0, 100.0, 125.0, 150.0, 200.0, 250.0, 300.0, 400.0, 500.0, 600.0]),
    ]
    ctrl_4q_cases = [
        ("get8",    "zipf", 64, 3000),
        ("get128",  "zipf", 64, 3000),
        ("etc_mix", "zipf", 64, 3000),
        ("etc_mix", "zipf",  4, 2000),
    ]
    return {
        "main_policies": ["kernel_napi", "kernel_busypoll"],
        "ctrl_4q_policies": ["kernel_napi_4q", "kernel_busypoll_4q"],
        "sat_workloads": sat_workloads,
        "poisson_curves": poisson_curves,
        "ctrl_4q_cases": ctrl_4q_cases,
    }


def run_smoke(stack: KernelSdpStack, policy_filter: str = "all", skip_vf_restore: bool = False):
    print(f"=== MRV-215 LINUX KERNEL octeon_ep_vf ZERO-MOD MEMCACHED 1.6.45 SMOKE (filter={policy_filter}, mode={stack.control_mode}) ===", flush=True)
    mc_info = verify_upstream_memcached_clean()
    print(f"Upstream Memcached verified clean: {mc_info}", flush=True)
    edac0 = read_clocks_edac()
    ea0_start = edac0["card_edac"].get("ea0_ue", -1)
    print(f"Pre-smoke clocks/EDAC: cpu40={edac0['saturn_cpu40_khz']} kHz ({edac0['saturn_cpu40_gov']}) card_ea0_ue={ea0_start}", flush=True)

    cases = [
        ("kernel_napi",        "get8",    "zipf",    "closed",   64,  0.0),
        ("kernel_napi",        "get8",    "zipf",    "closed",    4,  0.0),
        ("kernel_napi",        "set8",    "zipf",    "closed",   64,  0.0),
        ("kernel_napi",        "get128",  "zipf",    "closed",   64,  0.0),
        ("kernel_napi",        "get1024", "zipf",    "closed",   64,  0.0),
        ("kernel_napi",        "get3840", "zipf",    "closed",   64,  0.0),
        ("kernel_napi",        "set3840", "zipf",    "closed",   64,  0.0),
        ("kernel_napi",        "etc_mix", "zipf",    "closed",   64,  0.0),
        ("kernel_napi",        "etc_mix", "uniform", "closed",   64,  0.0),
        ("kernel_napi",        "etc_mix", "zipf",    "poisson", 256, 25.0),
        ("kernel_busypoll",    "get8",    "zipf",    "closed",   64,  0.0),
        ("kernel_busypoll",    "get8",    "zipf",    "closed",    4,  0.0),
        ("kernel_busypoll",    "get128",  "zipf",    "closed",   64,  0.0),
        ("kernel_busypoll",    "get3840", "zipf",    "closed",   64,  0.0),
        ("kernel_busypoll",    "etc_mix", "zipf",    "closed",   64,  0.0),
        ("kernel_busypoll",    "etc_mix", "zipf",    "poisson", 256, 25.0),
        ("kernel_napi_4q",     "etc_mix", "zipf",    "closed",   64,  0.0),
        ("kernel_busypoll_4q", "etc_mix", "zipf",    "closed",   64,  0.0),
    ]

    allowed_pols = set(filter_policies(
        ["kernel_napi", "kernel_busypoll", "kernel_napi_4q", "kernel_busypoll_4q"],
        policy_filter,
    ))
    cases = [c for c in cases if c[0] in allowed_pols]
    smoke_out = LOG_DIR / "smoke.jsonl"
    all_ok = True
    with open(smoke_out, "w") as sf:
        for idx, (pol, wl, kd, dm, win, rk) in enumerate(cases, 1):
            stack.ensure_stack(pol)
            cq = policy_params(pol)["ncores"]
            c, h, k, tad = run_client_synced(
                wl, kd, dm, win, rk, threads=4, warmup_ms=300, duration_ms=1000,
                seed=21500 + idx, card_queues=cq,
            )
            errs = verify_run(dm, c, h, k, data_cpu=stack.data_cpu)
            if errs:
                all_ok = False
            pmu = (h or {}).get("pmu") or {}
            kern = (h or {}).get("kernel") or {}
            status = "OK" if not errs else f"FAIL({'; '.join(errs)})"
            print(
                f"[{idx:02d}/{len(cases)}] {pol:18s} {wl:8s} {kd:7s} {dm:7s} W={win:3d} r={rk:5.0f} | "
                f"{c['achieved_mrps']:6.3f} Mrps p50={c['tot_p50_us']:7.2f}us p99={c['tot_p99_us']:7.2f}us "
                f"cyc={pmu.get('cycles_per_req',0):7.0f} imc={pmu.get('imc_bytes_per_req',0):6.1f}B "
                f"irq/op={kern.get('irqs_per_req',0):.3f} sirq/op={kern.get('net_rx_softirqs_per_req',0):.3f} | {status}",
                flush=True,
            )
            sf.write(json.dumps({
                "ts": utc_now(), "policy": pol, "workload": wl, "key_dist": kd, "drive_mode": dm,
                "window": win, "rate_krps": rk, "vf_mtu": stack.vf_mtu,
                "errors": errs, "client": c, "host": h, "card": k, "tad_delta": tad,
            }) + "\n")
            sf.flush()

    restore_res = stack.restore_baseline(skip_vf_restore=skip_vf_restore)
    print(f"Post-smoke restore: {restore_res['vf_restore']}", flush=True)
    edac1 = read_clocks_edac()
    ea0_end = edac1["card_edac"].get("ea0_ue", -1)
    print(f"Post-smoke EDAC: card_ea0_ue {ea0_start} -> {ea0_end} (delta={ea0_end - ea0_start}), saturn_ue_sum={edac1['saturn_edac_ue_sum']}")
    if not all_ok or (ea0_end != ea0_start):
        sys.exit(1)


def run_full_campaign(
    stack: KernelSdpStack,
    reps: int = 3,
    policy_filter: str = "all",
    append: bool = False,
    skip_vf_restore: bool = False,
):
    runs_path = LOG_DIR / "runs.jsonl"
    attempts_path = LOG_DIR / "attempts.jsonl"
    env_path = LOG_DIR / "env.json"
    if not append:
        for p in (runs_path, attempts_path):
            if p.exists():
                p.unlink()
    mc_info = verify_upstream_memcached_clean()
    env_before = read_clocks_edac()
    ea0_start = env_before["card_edac"].get("ea0_ue", -1)
    print(
        f"=== MRV-215 FULL CAMPAIGN (reps={reps}) pre-EDAC: cpu40={env_before['saturn_cpu40_khz']} kHz "
        f"uncore={env_before['saturn_uncore_khz']} card_ea0_ue={ea0_start} mc={mc_info['version']} ===",
        flush=True,
    )

    plan = build_campaign_plan()
    main_policies = filter_policies(plan["main_policies"], policy_filter)
    ctrl_4q_policies = filter_policies(plan["ctrl_4q_policies"], policy_filter)

    # Section 1: Closed-loop Saturation (W=64) & Low-Concurrency RTT (W=4), n=3 interleaved
    for rep in range(1, reps + 1):
        print(f"=== SECTION 1: SATURATION & W=4 RTT (rep {rep}/{reps}) ===", flush=True)
        for pol in main_policies:
            for wl, kd, win, dur in plan["sat_workloads"]:
                sec = "loww" if win == 4 else "sat"
                rid = f"{sec}_{pol}_{wl}_{kd}_w{win}"
                run_verified_repeat(
                    stack, runs_path, attempts_path, sec, rid, rep,
                    pol, wl, kd, "closed", window=win, rate_krps=0.0, threads=4,
                    warmup_ms=400, duration_ms=dur,
                )

    edac_s1 = read_clocks_edac()
    print(
        f"[Post-Section-1 EDAC] card_ea0_ue={edac_s1['card_edac'].get('ea0_ue')} "
        f"(delta={edac_s1['card_edac'].get('ea0_ue', -1) - ea0_start})",
        flush=True,
    )

    # Section 2: Open-loop Poisson Latency-Throughput Curves (p50/p99/small_p99 knees), n=3 interleaved
    for rep in range(1, reps + 1):
        print(f"=== SECTION 2: OPEN-LOOP POISSON (rep {rep}/{reps}) ===", flush=True)
        for pol in main_policies:
            for wl, kd, rates in plan["poisson_curves"]:
                for rk in rates:
                    rid = f"pois_{pol}_{wl}_{kd}_{int(rk)}k"
                    try:
                        run_verified_repeat(
                            stack, runs_path, attempts_path, "poisson", rid, rep,
                            pol, wl, kd, "poisson", window=256, rate_krps=rk, threads=4,
                            warmup_ms=400, duration_ms=2500, max_attempts=4,
                        )
                    except RuntimeError as e:
                        print(f"  [knee-reached] {rid}: {e} -> stopping higher rates for {pol}/{wl}", flush=True)
                        break

    edac_s2 = read_clocks_edac()
    print(
        f"[Post-Section-2 EDAC] card_ea0_ue={edac_s2['card_edac'].get('ea0_ue')} "
        f"(delta={edac_s2['card_edac'].get('ea0_ue', -1) - ea0_start})",
        flush=True,
    )

    # Section 3: 4Q Card/VF Queue-Count Control, n=3 interleaved
    for rep in range(1, reps + 1):
        print(f"=== SECTION 3: 4Q QUEUE-COUNT CONTROL (rep {rep}/{reps}) ===", flush=True)
        for pol in ctrl_4q_policies:
            for wl, kd, win, dur in plan["ctrl_4q_cases"]:
                rid = f"ctrl4q_{pol}_{wl}_{kd}_w{win}"
                run_verified_repeat(
                    stack, runs_path, attempts_path, "ctrl_4q", rid, rep,
                    pol, wl, kd, "closed", window=win, rate_krps=0.0, threads=4,
                    warmup_ms=400, duration_ms=dur,
                )

    restore_res = stack.restore_baseline(skip_vf_restore=skip_vf_restore)
    time.sleep(21.0)  # Mandatory 21 s delayed EDAC/AER audit (AGENTS.md rule)
    env_after = read_clocks_edac()
    env_path.write_text(
        json.dumps(
            {
                "upstream_memcached_repo": "https://github.com/memcached/memcached.git",
                "upstream_memcached_head": mc_info["head"],
                "upstream_memcached_diff": mc_info["diff"],
                "upstream_memcached_version": mc_info["version"],
                "vf_bdf": stack.vf_bdf,
                "vf_mtu": stack.vf_mtu,
                "data_cpu": stack.data_cpu,
                "ctrl_cpu": stack.ctrl_cpu,
                "before": env_before,
                "after": env_after,
                "restore": restore_res,
            },
            indent=2,
        )
    )
    print(
        f"Campaign complete! env={env_path} runs={runs_path} "
        f"card_ea0_ue {ea0_start} -> {env_after['card_edac'].get('ea0_ue')} "
        f"saturn_ue_sum={env_after['saturn_edac_ue_sum']} aer={env_after['saturn_rp_aer']}",
        flush=True,
    )


# -----------------------------------------------------------------------------
# Strictly Offline Self-Tests (ZERO hardware access, ZERO ssh, ZERO sudo)
# -----------------------------------------------------------------------------

def run_self_tests():
    print("=== MRV-215 OFFLINE SELF-TESTS (ZERO HARDWARE ACCESS) ===")

    # 1. Mock sysfs safety checks: reject PF 0000:99:00.0, ens1, sdp1-0, bad PCI IDs; accept valid VF 0000:99:02.0
    with tempfile.TemporaryDirectory(prefix="mrv215_mock_sysfs_") as td:
        root = pathlib.Path(td)
        pf = root / "bus" / "pci" / "devices" / EXPECTED_PF_BDF
        vf = root / "bus" / "pci" / "devices" / DEFAULT_VF_BDF
        (pf / "net" / "ens1").mkdir(parents=True)
        (vf / "net" / "ens1f0v0").mkdir(parents=True)
        (vf / "vendor").write_text("0x177d\n")
        (vf / "device").write_text("0xb903\n")
        (vf / "physfn").symlink_to(pf)
        (pf / "virtfn0").symlink_to(vf)
        (root / "kernel" / "iommu_groups" / "42").mkdir(parents=True)
        (vf / "iommu_group").symlink_to(root / "kernel" / "iommu_groups" / "42")
        (root / "bus" / "pci" / "drivers" / "vfio-pci").mkdir(parents=True)
        (vf / "driver").symlink_to(root / "bus" / "pci" / "drivers" / "vfio-pci")
        (root / "class" / "net" / "ens1f0v0").mkdir(parents=True)
        (root / "class" / "net" / "ens1f0v0" / "device").symlink_to(vf)
        (root / "class" / "net" / "ens1").mkdir(parents=True)
        (root / "class" / "net" / "ens1" / "device").symlink_to(pf)

        # Valid data VF must pass
        info = assert_safe_data_vf(DEFAULT_VF_BDF, sysfs_root=str(root))
        assert info["vf_bdf"] == DEFAULT_VF_BDF
        assert info["iommu_group"] == "42"
        assert info["driver"] == "vfio-pci"
        assert discover_vf_iface(DEFAULT_VF_BDF, sysfs_root=str(root)) == "ens1f0v0"
        assert assert_safe_vf_iface(DEFAULT_VF_BDF, "ens1f0v0", sysfs_root=str(root)) == "ens1f0v0"

        # PF 0000:99:00.0 MUST be rejected
        for bad_bdf in (EXPECTED_PF_BDF, "not-a-bdf", "0000:99:00.0; rm -rf /", "0000:00:00.0"):
            try:
                assert_safe_data_vf(bad_bdf, sysfs_root=str(root))
                raise AssertionError(f"Expected rejection for {bad_bdf}")
            except (ValueError, RuntimeError):
                pass

        # Forbidden interfaces MUST be rejected
        for bad_if in ("ens1", "sdp1-0", "sdp1-0.100", "lo", "bad;if"):
            try:
                assert_safe_vf_iface(DEFAULT_VF_BDF, bad_if, sysfs_root=str(root))
                raise AssertionError(f"Expected rejection for iface {bad_if}")
            except (ValueError, RuntimeError):
                pass

        # Mismatched vendor/device MUST be rejected
        (vf / "device").write_text("0x1234\n")
        try:
            assert_safe_data_vf(DEFAULT_VF_BDF, sysfs_root=str(root))
            raise AssertionError("Expected rejection for wrong device ID")
        except ValueError:
            pass
        (vf / "device").write_text("0xb903\n")

        # Missing ens1 control plane MUST abort
        (pf / "net" / "ens1").rmdir()
        try:
            assert_safe_data_vf(DEFAULT_VF_BDF, sysfs_root=str(root))
            raise AssertionError("Expected rejection when ens1 missing")
        except RuntimeError:
            pass
    print("  [PASS] ironclad VF/PF/interface safety validators")

    # 2. IRQ parser test
    sample_irqs = (
        "           CPU0       CPU40\n"
        " 140:         0      1000  PCI-MSIX-0000:99:02.0  0-edge  ens1f0v0-q0\n"
        " 141:         0       500  PCI-MSIX-0000:99:02.0  1-edge  ens1f0v0-q1\n"
        " 142:      9999         0  PCI-MSIX-0000:99:00.0  0-edge  ens1-q0\n"
    )
    irqs = parse_vf_irqs(sample_irqs, "ens1f0v0")
    assert irqs == [("140", "ens1f0v0-q0"), ("141", "ens1f0v0-q1")], f"bad irqs: {irqs}"
    try:
        parse_vf_irqs(sample_irqs, "ens1")
        raise AssertionError("Expected rejection for ens1 IRQ lookup")
    except ValueError:
        pass
    print("  [PASS] VF MSI-X IRQ parser (strictly excludes ens1)")

    # 3. verify_run() pass/fail logic
    good_c = {
        "verified": True, "lost": 0, "bad": 0, "proto_err": 0, "val_err": 0,
        "torn": 0, "send_err": 0, "window_cap_hits": 0,
        "merc_ethtool_delta": {"rx_out_of_buffer": 0, "rx_discards_phy": 0, "rx_crc_errors_phy": 0},
    }
    good_k = {
        "bad_wire": 0, "bad_host": 0, "sdp_reasm_err": 0,
        "eth_imissed": 0, "eth_ierrors": 0, "eth_oerrors": 0, "eth_tx_drops": 0,
        "sdp_tx_drops": 0, "sdp_imissed": 0, "sdp_ierrors": 0, "sdp_oerrors": 0,
    }
    good_h = {
        "mc_misses": 0, "mc_errors": 0, "page_faults": 0,
        "mc_stats": {"evictions": 0, "get_misses": 0},
        "pmu": {"page_faults": 0, "min_running_pct": 100.0},
        "kernel": {
            "vf_rx_dropped": 0, "vf_tx_dropped": 0, "vf_rx_errors": 0, "vf_tx_errors": 0,
            "vf_rx_missed_errors": 0, "udp_no_ports": 0, "udp_in_errors": 0,
            "udp_rcvbuf_errors": 0, "udp_sndbuf_errors": 0, "udp_in_csum_errors": 0,
            "vf_irqs_other_cpus": 0, "worker_last_cpu": 40,
        },
    }
    assert verify_run("poisson", good_c, good_h, good_k, data_cpu=40) == []

    bad_h = json.loads(json.dumps(good_h))
    bad_h["kernel"]["udp_rcvbuf_errors"] = 2
    bad_h["kernel"]["vf_irqs_other_cpus"] = 5
    bad_h["pmu"]["min_running_pct"] = 85.0
    errs = verify_run("closed", good_c, bad_h, good_k, data_cpu=40)
    assert len(errs) == 3, f"expected 3 errs, got {errs}"
    print("  [PASS] verify_run() pass/fail checks (PMU mux, UDP RcvbufErrors, IRQ pin)")

    # 4. Campaign plan & workload profile parity with MRV-206
    plan = build_campaign_plan()
    assert plan["main_policies"] == ["kernel_napi", "kernel_busypoll"]
    assert len(plan["sat_workloads"]) == 12
    assert [x[0] for x in plan["poisson_curves"]] == ["get8", "get128", "etc_mix"]
    for wl in ("get8", "set8", "get128", "set128", "get1024", "get3840", "set3840", "small_mix", "etc_mix"):
        assert profile_for_workload(wl) in ("8", "128", "1024", "3840", "small_mix", "etc_mix")
    for pol in ("kernel_napi", "kernel_busypoll", "kernel_napi_4q", "kernel_busypoll_4q"):
        p = policy_params(pol)
        assert p["ncores"] in (1, 4)
        assert p["busy_poll"] in (0, 50)
    print("  [PASS] campaign plan & policy matrix")

    # 5. Upstream Memcached repo cleanliness check (read-only git check)
    mc_info = verify_upstream_memcached_clean()
    assert mc_info["head"] == UPSTREAM_MC_EXPECTED_HEAD
    assert mc_info["diff"] == ""
    print(f"  [PASS] upstream Memcached clean ({mc_info['version']} @ {mc_info['head'][:12]})")

    # 6. Compiled binary existence checks (read-only stat)
    assert pathlib.Path(HOST_MON_BIN).is_file(), f"missing {HOST_MON_BIN}"
    assert pathlib.Path(CARD_LOCAL_BIN).is_file(), f"missing {CARD_LOCAL_BIN}"
    print("  [PASS] compiled host/card binaries present")
    # 7. SIGTERM / SIGHUP handlers raise SystemExit(128 + signum)
    prev_term = signal.getsignal(signal.SIGTERM)
    prev_hup = signal.getsignal(signal.SIGHUP)
    try:
        install_termination_signal_handlers()
        for sig in (signal.SIGTERM, signal.SIGHUP):
            try:
                os.kill(os.getpid(), sig)
                raise AssertionError(f"Expected SystemExit for signal {sig}")
            except SystemExit as exc:
                assert exc.code == 128 + int(sig), f"Expected exit code {128 + int(sig)}, got {exc.code}"
    finally:
        signal.signal(signal.SIGTERM, prev_term)
        signal.signal(signal.SIGHUP, prev_hup)
    print("  [PASS] SIGTERM / SIGHUP signal handlers raise SystemExit(128 + signum)")

    # 8. restore_vf_to_vfio() try...finally host cleanup on partial PCI rebind failure
    import unittest.mock as mock
    with tempfile.TemporaryDirectory(prefix="mrv215_restore_test_") as td:
        tmp_state = pathlib.Path(td) / "saved_state.json"
        tmp_state.write_text(json.dumps({
            "user": "hongtao",
            "loaded_octeon_ep_vf": True,
            "irqbalance_was_active": True,
            "sysctls": {"net.core.busy_poll": "0", "net.core.busy_read": "0"},
        }))
        sysctl_calls = []
        sudo_calls = []
        stack = KernelSdpStack(control_mode="direct_sudo")
        stack.vf_bound_kernel = True
        stack.loaded_vf_module = True
        with (
            mock.patch.object(sys.modules[__name__], "STATE_FILE", tmp_state),
            mock.patch.object(sys.modules[__name__], "assert_safe_data_vf", side_effect=RuntimeError("simulated rebind failure")),
            mock.patch.object(sys.modules[__name__], "write_sysctl", side_effect=lambda k, v: sysctl_calls.append((k, v))),
            mock.patch.object(sys.modules[__name__], "sudo_sh", side_effect=lambda cmd, **kw: sudo_calls.append(cmd)),
            mock.patch.object(sys.modules[__name__], "is_octeon_ep_vf_loaded", return_value=True),
        ):
            try:
                stack.restore_vf_to_vfio()
                raise AssertionError("Expected RuntimeError from simulated rebind failure")
            except RuntimeError as exc:
                assert "simulated rebind failure" in str(exc)
        assert ("net.core.busy_poll", "0") in sysctl_calls
        assert ("net.core.busy_read", "0") in sysctl_calls
        assert ["rmmod", "octeon_ep_vf"] in sudo_calls
        assert ["systemctl", "start", "irqbalance"] in sudo_calls
        assert not tmp_state.exists()
        assert stack.vf_bound_kernel is False
        assert stack.loaded_vf_module is False
    print("  [PASS] restore_vf_to_vfio() finally block cleans up sysctl/rmmod/irqbalance on partial failure")

    # 9. bench/host_vf_kernel.sh syntax check and read-only status
    assert VF_HELPER_LOCAL.is_file(), f"missing {VF_HELPER_LOCAL}"
    sh(["sh", "-n", str(VF_HELPER_LOCAL)])
    st_out = sh(["sh", str(VF_HELPER_LOCAL), "status"]).stdout
    assert "vf_bdf=0000:99:02.0" in st_out
    assert "ens1=" in st_out
    print("  [PASS] bench/host_vf_kernel.sh syntax & read-only status")

    # 10. helper dispatch, policy_filter, and manual_no_sudo safety refusal
    assert filter_policies(["kernel_napi", "kernel_busypoll"], "napi") == ["kernel_napi"]
    assert filter_policies(["kernel_napi", "kernel_busypoll"], "busypoll") == ["kernel_busypoll"]
    assert filter_policies(["kernel_napi", "kernel_busypoll"], "all") == ["kernel_napi", "kernel_busypoll"]
    helper_cmds = []
    st_helper = KernelSdpStack(control_mode="helper", vf_helper="/usr/local/sbin/mrv215-vf-ctl")
    with (
        mock.patch.object(sys.modules[__name__], "sudo_sh", side_effect=lambda cmd, **kw: helper_cmds.append(cmd)),
        mock.patch.object(sys.modules[__name__], "read_sysctl", side_effect=["0", "0", "50", "50"]),
    ):
        st_helper.set_busy_poll(50, 50)
        st_helper.set_busy_poll(0, 0)
    assert helper_cmds == [
        ["/usr/local/sbin/mrv215-vf-ctl", "busypoll-on"],
        ["/usr/local/sbin/mrv215-vf-ctl", "busypoll-off"],
    ], f"unexpected helper_cmds={helper_cmds}"
    # Verify helper-mode restore delegates exclusively to `down` and never writes/unlinks /run
    helper_restore_cmds = []
    st_helper.vf_bound_kernel = True
    with (
        mock.patch.object(sys.modules[__name__], "sudo_sh", side_effect=lambda cmd, **kw: helper_restore_cmds.append(cmd)),
        mock.patch.object(
            sys.modules[__name__],
            "assert_safe_data_vf",
            return_value={"bdf": DEFAULT_VF_BDF, "driver": "vfio-pci", "iommu_group": "286", "vendor": "0x177d", "device": "0xb903", "physfn": EXPECTED_PF_BDF},
        ),
        mock.patch.object(sys.modules[__name__], "is_octeon_ep_vf_loaded", return_value=False),
    ):
        hres = st_helper.restore_vf_to_vfio()
    assert helper_restore_cmds == [["/usr/local/sbin/mrv215-vf-ctl", "down"]]
    assert hres["vf_driver"] == "vfio-pci"
    assert st_helper.vf_bound_kernel is False
    st_manual = KernelSdpStack(control_mode="manual_no_sudo")
    with mock.patch.object(
        sys.modules[__name__],
        "assert_safe_data_vf",
        return_value={"bdf": DEFAULT_VF_BDF, "driver": "vfio-pci", "iommu_group": "286", "vendor": "0x177d", "device": "0xb903", "physfn": EXPECTED_PF_BDF},
    ):
        try:
            st_manual.bind_vf_to_kernel()
            raise AssertionError("Expected RuntimeError in manual_no_sudo when VF is on vfio-pci")
        except RuntimeError as exc:
            assert "host_vf_kernel.sh up" in str(exc)
    print("  [PASS] helper dispatch, policy_filter, and manual_no_sudo actionable refusal")
    print("ALL MRV-215 OFFLINE SELF-TESTS PASSED.")

def install_termination_signal_handlers():
    def _handle_term(signum, _frame):
        raise SystemExit(128 + signum)

    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, _handle_term)
def main():
    ap = argparse.ArgumentParser(description="MRV-215 Linux Kernel octeon_ep_vf Memcached Harness")
    ap.add_argument("--self-test", action="store_true", help="Run strictly offline self-tests (zero hardware access)")
    ap.add_argument("--deploy", action="store_true", help="Deploy mrv215_card to CN106 and verify mercury client")
    ap.add_argument("--smoke", action="store_true", help="Run end-to-end smoke suite across NAPI and busy_poll")
    ap.add_argument("--full", action="store_true", help="Run full n=3 interleaved campaign + 21s EDAC/AER audit")
    ap.add_argument("--reps", type=int, default=3, help="Interleaved repeats for --full (default: 3)")
    ap.add_argument("--vf-bdf", default=DEFAULT_VF_BDF, help="Data-plane VF PCI BDF (default: 0000:99:02.0)")
    ap.add_argument("--data-cpu", type=int, default=DATA_CPU, help="Single host core for memcached + VF IRQs (default: 40)")
    ap.add_argument("--stop-all", action="store_true", help="Stop all mrv215 host/card/mercury processes")
    ap.add_argument("--restore", action="store_true", help="Restore VF -> vfio-pci, sysctls, irqbalance, and CN106 eth0/refl")
    ap.add_argument("--policy-filter", choices=("all", "napi", "busypoll"), default="all", help="Subset of policies to run")
    ap.add_argument("--append", action="store_true", help="Append to existing runs.jsonl / attempts.jsonl")
    ap.add_argument("--skip-vf-restore", action="store_true", help="Keep VF bound to octeon_ep_vf after run (for manual split runs)")
    args = ap.parse_args()

    if args.self_test:
        run_self_tests()
        return

    LOG_DIR.mkdir(parents=True, exist_ok=True)
    if args.deploy:
        deploy_binaries()
        if not (args.smoke or args.full):
            return

    stack = KernelSdpStack(vf_bdf=args.vf_bdf, data_cpu=args.data_cpu)
    touched_vf = False
    install_termination_signal_handlers()
    try:
        if args.restore:
            print(json.dumps(stack.restore_baseline(skip_vf_restore=args.skip_vf_restore), indent=2))
            return
        if args.stop_all:
            stack.stop_all_procs()
            print("Stopped all mrv215 host/card/mercury processes cleanly.")
            return
        if args.smoke:
            touched_vf = stack.control_mode != "manual_no_sudo"
            run_smoke(stack, policy_filter=args.policy_filter, skip_vf_restore=args.skip_vf_restore)
            return
        if args.full:
            touched_vf = stack.control_mode != "manual_no_sudo"
            run_full_campaign(
                stack,
                reps=args.reps,
                policy_filter=args.policy_filter,
                append=args.append,
                skip_vf_restore=args.skip_vf_restore,
            )
            return
        ap.print_help()
    except BaseException:
        stack.stop_all_procs()
        if touched_vf and (stack.vf_bound_kernel or STATE_FILE.exists() or HELPER_STATE_FILE.exists()):
            try:
                res = stack.restore_vf_to_vfio()
            except Exception as re_err:
                print(f"[EMERGENCY-RESTORE FAILED] {re_err}", file=sys.stderr, flush=True)
        raise


if __name__ == "__main__":
    main()
