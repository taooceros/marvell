//! MRV-282 CN106 100GbE SmartNIC Bridge for Pure `64 B` Raw Ethernet Stateful Maglev L4 LB
//! (`mercury` <-> CN106 <-> `saturn`, ZERO RoCEv2 outer encapsulation).
//!
//! Fixes ALL card-side bottlenecks from MRV-280 (`#comment-e34b903e`):
//! 1. Per-RX-queue private NPA `Mempool` (`Port::start_with_opts_rss_asym_per_queue_ex`) — eliminates
//!    the `l2d_inval_58 = 6.09/pkt` & `6.1x` backend-stall shared-pool collapse!
//! 2. Unlocks up to `16 RX + 4 TX` (`20` ARM cores on `cpus 4..23`, skipping OS/kworker `cpus 0..3`),
//!    sharing the 8 x `2 GiB` `PEM0 WC` outbound regions across 16 RX cores via `w = rx_lane % 8`
//!    with barrier-synchronized attach/detach.
//! 3. Pure `60 B` Ethernet/IPv4/UDP RX (`+ 4 B` HW FCS = `64 B` L2): single-line `+2` prefetch,
//!    bulk-free (`as_slice() + clear()`), zero-multiply 4-beat `pack_raw_rx_cell` into contiguous
//!    `64 B`-stride `rx_zone` (`2048` slots/lane).
//! 4. Pure single-segment `tail60 + vec4` TX (`W4` SQBs via `MBUF_FAST_FREE`, `32 B` SQE, 4 pkts/LMT
//!    line, `B = 64`, `load_8x_u32_stride128`, ZERO `NC strb`, ZERO payload read, ZERO `hdr_mz`,
//!    ZERO cross-core `host_t0` false sharing, `fc_mem` credit safety, `W = 1` `K = 1` fast fire).

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv282_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::error::Error;
    use std::fs;
    use std::io::{self, BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{
        Burst, Cn10kTxqInfo, CqePeekStats, Eal, EthStats, Mbuf, Mempool, Memzone, Port, PortStats,
        QueuePair, RxQueue, TxQueue,
    };
    use dpdk_sys as ffi;
    use mrv195::{
        BAR4_CELL_STRIDE_DEFAULT, BAR4_TOTAL_RING_BYTES, CTRL_BAR4_STRIDE, CTRL_CARD_ACK_GEN,
        CTRL_CARD_CORES, CTRL_CARD_TX_CORES, CTRL_CREDIT_HYST, CTRL_HOST_READY_GEN,
        CTRL_RX_ZONE_IOVA, ETH_MBUF_BUF_SIZE, MAX_DRAIN, RX_ZONE_BYTES, SDP_HDR_LEN,
        SDP_MBUF_BUF_SIZE, SDP_MTU, SDP_UDP_DST_PORT,
    };
    use mrv279::cn106::{cntvct_inline, dsb_st_inline, steorl_inline};
    use mrv279::zc::{
        CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, fc_safe_credit, vec4_steor_args,
    };
    use mrv282::cn106_raw::{
        load_4x_u32_stride128, load_8x_u32_stride128, load_u32_nc, store_vec4_60_const,
    };
    use mrv282::{
        MAGLEV_DEFAULT_BACKENDS, MAGLEV_VIP_IP, MAGLEV_VIP_MAC, MAX_RAW_LANES, MaglevFlowTable,
        MaglevShared, OP_NET, OP_PROBE, RAW_CARD_SYNC_ADDR,
        RAW_PKT_BYTES, RAW_SDP_PAYLOAD_BYTES, pack_raw_rx_cell, probe_cookie, rx_ring_offset_64,
        unpack_raw_meta,
    };
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT, SLOT_BYTES};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::rt::lock_all_memory;

    const ETH_RX_DESC: u16 = 2048;
    const ETH_TX_DESC_MBUF: u16 = 2048;
    const ETH_TX_DESC_VEC4: u16 = 2048;
    const SDP_DESC: u16 = 2048;
    const RX_POOL_MBUFS: u32 = 8191;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Sdp,
        Direct,
        CardEcho,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxMode {
        Default,
        CqePeek,
        CqeDirectSafe,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Bar4Mode {
        Wb,
        Nc,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum TxBackend {
        Mbuf,
        ZcVec4,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,
        #[arg(long, value_enum, default_value_t = RxMode::CqeDirectSafe)]
        rx_mode: RxMode,
        #[arg(long, default_value_t = 4096)]
        watchdog_interval: u64,
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        #[arg(long, default_value = "0002:01:00.2")]
        sdp_dev: String,
        #[arg(long)]
        no_sdp_rss: bool,
        #[arg(long)]
        no_wc: bool,
        #[arg(long, value_enum, default_value_t = Bar4Mode::Nc)]
        bar4_mode: Bar4Mode,
        #[arg(long, value_enum, default_value_t = TxBackend::ZcVec4)]
        tx_backend: TxBackend,
        #[arg(long, default_value_t = 64)]
        dyn_max: usize,
        /// Optional fixed hold-and-accumulate batch size (0 = disabled, work-conserving).
        #[arg(long, default_value_t = 0)]
        hold_batch_k: usize,
        /// Safety flush timeout (µs) when `--hold-batch-k > 0` so low-load/drain never deadlocks.
        #[arg(long, default_value_t = 50)]
        hold_timeout_us: u64,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_nc_dev: String,
        #[arg(long, default_value_t = 0)]
        split_rx: usize,
        #[arg(long, default_value_t = 0)]
        bar4_backoff_ns: u64,
        #[arg(long)]
        adaptive_backoff: bool,
        #[arg(long)]
        no_rx_opt: bool,
        #[arg(long, default_value_t = 0)]
        host_pf: u8,
        #[arg(long, default_value_t = 1)]
        host_vf: u16,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        control: String,
        #[arg(long, default_value = RAW_CARD_SYNC_ADDR)]
        sync: String,
        #[arg(long)]
        restore: bool,
    }

    // -------------------------------------------------------------------------
    // CN106 TAD PMU (100% non-multiplexed)
    // -------------------------------------------------------------------------
    #[repr(C)]
    #[derive(Default)]
    struct PerfEventAttr {
        type_: u32,
        size: u32,
        config: u64,
        sample_period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events: u32,
        bp_type: u32,
        config1: u64,
        config2: u64,
        branch_sample_type: u64,
        sample_regs_user: u64,
        sample_stack_user: u32,
        clockid: i32,
        sample_regs_intr: u64,
        aux_watermark: u32,
        sample_max_stack: u16,
        reserved2: u16,
        aux_sample_size: u32,
        reserved3: u32,
        sig_data: u64,
        config3: u64,
    }

    const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
    const PERF_ATTR_FLAG_DISABLED: u64 = 1 << 0;
    const PERF_EVENT_IOC_ENABLE: libc::c_ulong = 0x2400;
    const PERF_EVENT_IOC_DISABLE: libc::c_ulong = 0x2401;

    const TAD_EVENTS: &[(&str, u64)] = &[
        ("tad_req_msh_in_any", 0x01),
        ("tad_req_msh_in_exlmn", 0x03),
        ("tad_snp_msh_out_exlmn", 0x16),
        ("tad_hit_ltg", 0x1e),
        ("tad_req_msh_out_dss_rd", 0x0c),
    ];

    struct TadPmu {
        fds: Vec<(String, RawFd)>,
    }

    impl TadPmu {
        fn open() -> Result<Self, Box<dyn Error>> {
            let mut fds = Vec::new();
            let typ_str = match fs::read_to_string("/sys/bus/event_source/devices/tad/type") {
                Ok(s) => s,
                Err(_) => return Ok(TadPmu { fds }),
            };
            let typ: u32 = typ_str.trim().parse()?;
            let tad_cpu: i32 = fs::read_to_string("/sys/bus/event_source/devices/tad/cpumask")
                .ok()
                .and_then(|s| s.trim().split(|c| c == ',' || c == '-').next()?.parse().ok())
                .unwrap_or(0);
            for &(name, cfg) in TAD_EVENTS {
                let attr = PerfEventAttr {
                    type_: typ,
                    size: std::mem::size_of::<PerfEventAttr>() as u32,
                    config: cfg,
                    read_format: PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING,
                    flags: PERF_ATTR_FLAG_DISABLED,
                    ..Default::default()
                };
                let fd = unsafe {
                    libc::syscall(
                        libc::SYS_perf_event_open,
                        &raw const attr,
                        -1i32 as libc::pid_t,
                        tad_cpu as libc::c_int,
                        -1i32 as libc::c_int,
                        0 as libc::c_ulong,
                    )
                };
                if fd >= 0 {
                    unsafe { libc::ioctl(fd as RawFd, PERF_EVENT_IOC_ENABLE, 0) };
                    fds.push((name.to_string(), fd as RawFd));
                }
            }
            Ok(TadPmu { fds })
        }

        fn snap_json(&self) -> String {
            let mut parts = Vec::with_capacity(self.fds.len());
            for (name, fd) in &self.fds {
                let mut buf = [0u64; 3];
                let n = unsafe {
                    libc::read(
                        *fd,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        std::mem::size_of::<[u64; 3]>(),
                    )
                };
                if n == std::mem::size_of::<[u64; 3]>() as isize {
                    let pct = if buf[1] == 0 {
                        100.0
                    } else {
                        (buf[2] as f64 / buf[1] as f64) * 100.0
                    };
                    parts.push(format!("\"{name}\":{{\"val\":{},\"pct\":{:.2}}}", buf[0], pct));
                }
            }
            format!("{{{}}}", parts.join(","))
        }
    }

    impl Drop for TadPmu {
        fn drop(&mut self) {
            for (_, fd) in &self.fds {
                unsafe {
                    libc::ioctl(*fd, PERF_EVENT_IOC_DISABLE, 0);
                    libc::close(*fd);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    /// Rate-adaptive empty-poll backoff tuned for `64 B` multi-TX `DirectPush`:
    /// - At `W = 1` (`4.55 µs` RTT > `active_window = 3.5 µs`): `0 ns` backoff -> ZERO `W = 1` tax!
    /// - At high load (consecutive inter-hit gap `< active_window`): yields `backoff_ns` on every
    ///   empty poll, allowing BAR4 batches to form (`K = 6..12`) and slashing TAD NC read floods `>100x`.
    struct RawAdaptiveBackoff {
        backoff_ticks: u64,
        active_window_ticks: u64,
        adaptive: bool,
        last_hit_tsc: u64,
        in_high_rate: bool,
    }

    impl RawAdaptiveBackoff {
        fn new(backoff_ns: u64, adaptive: bool, tsc_hz: f64) -> Self {
            let backoff_ticks = ((backoff_ns as f64) * 1e-9 * tsc_hz) as u64;
            // Strictly < W=1 unloaded RTT (~4.55 us) so W=1 pays exact 0 ns tax, while > backoff_ns (2.0 us)
            // so high-rate multi-TX polling stays engaged continuously.
            let win_ns = 3_200.0_f64.max((backoff_ns as f64) + 1_000.0);
            let active_window_ticks = (win_ns * 1e-9 * tsc_hz) as u64;
            Self {
                backoff_ticks,
                active_window_ticks,
                adaptive,
                last_hit_tsc: 0,
                in_high_rate: false,
            }
        }

        #[inline(always)]
        fn on_hit(&mut self, now_tsc: u64) {
            if self.last_hit_tsc != 0 {
                let gap = now_tsc.wrapping_sub(self.last_hit_tsc);
                self.in_high_rate = gap < self.active_window_ticks;
            }
            self.last_hit_tsc = now_tsc;
        }

        #[inline(always)]
        fn on_empty(&mut self, now_tsc: u64) {
            if self.backoff_ticks == 0 {
                return;
            }
            if self.adaptive {
                if !self.in_high_rate {
                    return;
                }
                if now_tsc.wrapping_sub(self.last_hit_tsc) >= self.active_window_ticks {
                    self.in_high_rate = false;
                    return;
                }
            }
            let target = now_tsc.wrapping_add(self.backoff_ticks);
            while cntvct_inline() < target {
                unsafe { std::arch::asm!("yield", options(nomem, nostack)) };
            }
        }
    }

    // Ultra-Lean Constant-Length `60 B` `tail60 + vec4` Hardware LMT Emitter
    // -------------------------------------------------------------------------
    struct RawVec4Emitter {
        txq_info: Cn10kTxqInfo,
        vec4_hdr_w0: u64,
        vec4_sg_w0: u64,
        lmt_base: usize,
        io_addr: u64,
        lmt_id: u16,
        dyn_max: usize,
        fc_local: i64,
        bank_off: u16,
        prev_bank_inflight: bool,
        n: usize,
        pub fc_gate_stalls: u64,
    }

    impl RawVec4Emitter {
        fn new(txq_info: Cn10kTxqInfo, lcore_id: u32, dyn_max: usize) -> Self {
            let sq_hi = txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64;
            let l2_len = RAW_PKT_BYTES as u64; // 60 B (+ 4 B HW FCS = 64 B L2)
            Self {
                vec4_hdr_w0: sq_hi | (1u64 << 40) | (1u64 << 19) | l2_len,
                vec4_sg_w0: (4u64 << 60) | (1u64 << 48) | l2_len,
                lmt_base: txq_info.lmt_base as usize,
                io_addr: txq_info.io_addr,
                lmt_id: (lcore_id as u16) << 5,
                txq_info,
                dyn_max: dyn_max.clamp(1, 64),
                fc_local: 0,
                bank_off: 0,
                prev_bank_inflight: false,
                n: 0,
                fc_gate_stalls: 0,
            }
        }

        #[inline(always)]
        fn pending(&self) -> usize {
            self.n
        }

        #[inline(always)]
        fn is_full(&self) -> bool {
            self.n >= self.dyn_max
        }

        #[inline(always)]
        fn max_batch(&self) -> usize {
            self.dyn_max
        }

        #[inline(always)]
        fn push_60(&mut self, frame_iova: u64) {
            let idx = self.n;
            unsafe {
                store_vec4_60_const(
                    self.lmt_base,
                    self.lmt_id + self.bank_off,
                    idx,
                    self.vec4_hdr_w0,
                    self.vec4_sg_w0,
                    frame_iova,
                );
            }
            self.n = idx + 1;
        }

        #[inline(always)]
        fn ensure_fc(&mut self, need: usize) -> bool {
            if self.fc_local < need as i64 {
                let mut spins = 0u32;
                loop {
                    let raw = unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&self.txq_info) };
                    self.fc_local = raw - 128;
                    if self.fc_local >= need as i64 {
                        break;
                    }
                    spins += 1;
                    if spins > 2_000_000 {
                        return false;
                    }
                    std::hint::spin_loop();
                }
            }
            self.fc_local -= need as i64;
            true
        }

        #[inline(always)]
        fn flush(&mut self) -> (u64, u64, u64) {
            let n = self.n;
            if n == 0 {
                return (0, 0, 0);
            }
            self.n = 0;
            if !self.ensure_fc(n) {
                return (0, 0, n as u64);
            }
            let cur_lmt = self.lmt_id + self.bank_off;
            let (steor_data, steor_pa) = vec4_steor_args(self.io_addr, cur_lmt, n);
            unsafe {
                if self.prev_bank_inflight {
                    dsb_st_inline();
                }
                steorl_inline(steor_data, steor_pa);
            }
            self.bank_off ^= 16;
            self.prev_bank_inflight = true;
            (n as u64, 1, 0)
        }

        #[inline(always)]
        fn wait_fc_ring_safe(&mut self, ring_slots: u64, host_window: u64) {
            let used = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
            if fc_safe_credit(ring_slots, used, self.txq_info.sqes_per_sqb_log2, ring_slots, host_window)
                >= ring_slots
            {
                return;
            }
            let mut spins = 0u32;
            loop {
                self.fc_gate_stalls += 1;
                let u2 = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
                if fc_safe_credit(ring_slots, u2, self.txq_info.sqes_per_sqb_log2, ring_slots, host_window)
                    >= ring_slots
                {
                    break;
                }
                spins += 1;
                if spins > 500_000 {
                    break;
                }
                std::hint::spin_loop();
            }
        }

        #[inline(always)]
        fn fence_inflight(&mut self) {
            if self.prev_bank_inflight {
                unsafe { dsb_st_inline() };
                self.prev_bank_inflight = false;
            }
        }
    }

    // -------------------------------------------------------------------------
    // Per-core stats & Shared coordinator
    // -------------------------------------------------------------------------
    #[derive(Clone, Default)]
    struct CoreSnapshot {
        eth_rx_pkts: u64,
        eth_tx_pkts: u64,
        rpcs_in: u64,
        rpcs_out: u64,
        bad_wire: u64,
        bad_host: u64,
        torn_bar4: u64,
        eth_tx_drops: u64,
        sdp_tx_drops: u64,
        probes: u64,
        bar4_empty_polls: u64,
        bar4_busy_polls: u64,
        lmt_steorl_calls: u64,
        u8_pkts: u64,
        u1_pkts: u64,
        fc_gate_stalls: u64,
        rx_busy_tsc: u64,
        tx_busy_tsc: u64,
        wall_tsc: u64,
        cqe: CqePeekStats,
    }

    impl CoreSnapshot {
        fn add_assign(&mut self, o: &CoreSnapshot) {
            self.eth_rx_pkts += o.eth_rx_pkts;
            self.eth_tx_pkts += o.eth_tx_pkts;
            self.rpcs_in += o.rpcs_in;
            self.rpcs_out += o.rpcs_out;
            self.bad_wire += o.bad_wire;
            self.bad_host += o.bad_host;
            self.torn_bar4 += o.torn_bar4;
            self.eth_tx_drops += o.eth_tx_drops;
            self.sdp_tx_drops += o.sdp_tx_drops;
            self.probes += o.probes;
            self.bar4_empty_polls += o.bar4_empty_polls;
            self.bar4_busy_polls += o.bar4_busy_polls;
            self.lmt_steorl_calls += o.lmt_steorl_calls;
            self.u8_pkts += o.u8_pkts;
            self.u1_pkts += o.u1_pkts;
            self.fc_gate_stalls += o.fc_gate_stalls;
            self.rx_busy_tsc += o.rx_busy_tsc;
            self.tx_busy_tsc += o.tx_busy_tsc;
            self.wall_tsc = self.wall_tsc.max(o.wall_tsc);
            self.cqe.peek_empty += o.cqe.peek_empty;
            self.cqe.peek_hit += o.cqe.peek_hit;
            self.cqe.ldadda_calls += o.cqe.ldadda_calls;
            self.cqe.pkts_popped += o.cqe.pkts_popped;
        }
    }

    struct Shared {
        quit: AtomicBool,
        n_cores: usize,
        cmd_word: AtomicU64, // (gen << 4) | cmd: 1=RESET, 2=STATS, 3=DETACH
        done_cnt: AtomicU64,
        cmd_lock: Mutex<()>,
        per_core_snap: Mutex<Vec<CoreSnapshot>>,
        host_gen: AtomicU64,
        host_rx_iova: AtomicU64,
        credit_hyst: AtomicU64,
        bar4_stride: AtomicU64,
        host_rx_lanes: AtomicU64,
        host_bar4_lanes: AtomicU64,
        host_retarget_done: AtomicU64,
        detach_rx_done: AtomicU64,
        wc_ptrs: [AtomicUsize; 8],
    }

    impl Shared {
        fn new(n_cores: usize, n_rx: usize, n_tx: usize) -> Self {
            Self {
                quit: AtomicBool::new(false),
                n_cores,
                cmd_word: AtomicU64::new(0),
                done_cnt: AtomicU64::new(0),
                cmd_lock: Mutex::new(()),
                per_core_snap: Mutex::new(vec![CoreSnapshot::default(); n_cores]),
                host_gen: AtomicU64::new(0),
                host_rx_iova: AtomicU64::new(0),
                credit_hyst: AtomicU64::new(8),
                bar4_stride: AtomicU64::new(BAR4_CELL_STRIDE_DEFAULT as u64),
                host_rx_lanes: AtomicU64::new(n_rx as u64),
                host_bar4_lanes: AtomicU64::new(n_tx as u64),
                host_retarget_done: AtomicU64::new(0),
                detach_rx_done: AtomicU64::new(0),
                wc_ptrs: std::array::from_fn(|_| AtomicUsize::new(0)),
            }
        }

        fn run_cmd(&self, cmd: u64) -> Option<(CoreSnapshot, Vec<CoreSnapshot>)> {
            let _g = self.cmd_lock.lock().unwrap();
            let prev = self.cmd_word.load(Ordering::Relaxed) >> 4;
            let next_gen = prev + 1;
            self.done_cnt.store(0, Ordering::Release);
            if cmd == 3 {
                self.detach_rx_done.store(0, Ordering::Release);
            }
            self.cmd_word.store((next_gen << 4) | (cmd & 0xf), Ordering::Release);
            let t0 = Instant::now();
            while self.done_cnt.load(Ordering::Acquire) < self.n_cores as u64 {
                if self.quit.load(Ordering::Relaxed) || t0.elapsed() > Duration::from_secs(3) {
                    return None;
                }
                std::thread::sleep(Duration::from_micros(100));
            }
            if cmd == 2 {
                let snaps = self.per_core_snap.lock().unwrap().clone();
                let mut tot = CoreSnapshot::default();
                for s in &snaps {
                    tot.add_assign(s);
                }
                Some((tot, snaps))
            } else {
                Some((CoreSnapshot::default(), Vec::new()))
            }
        }
    }

    fn read_xstats_json(st: &PortStats<'_, '_>) -> String {
        let Ok(xs) = st.xstats() else {
            return String::new();
        };
        let mut parts = Vec::new();
        for (name, val) in xs {
            if val == 0 {
                continue;
            }
            if name.contains("drop")
                || name.contains("err")
                || name.contains("miss")
                || name.contains("rx_octs")
                || name.contains("tx_octs")
                || name.contains("rx_ucast")
                || name.contains("tx_ucast")
            {
                parts.push(format!("\"{name}\":{val}"));
            }
        }
        parts.join(",")
    }

    #[allow(clippy::too_many_arguments)]
    fn format_stats(
        mode: Mode,
        rx_mode: RxMode,
        bar4_mode: Bar4Mode,
        tx_backend: TxBackend,
        dyn_max: usize,
        n_cores: usize,
        n_rx: usize,
        n_tx: usize,
        n_wc: usize,
        n_rx_lanes: usize,
        n_bar4_lanes: usize,
        split_rx: usize,
        rx_opt: bool,
        bar4_backoff_ns: u64,
        tsc_hz: f64,
        tot: &CoreSnapshot,
        per_core: &[CoreSnapshot],
        est: &EthStats,
        exs: &str,
        sst: Option<&EthStats>,
    ) -> String {
        let per_core_in: Vec<String> = per_core.iter().map(|s| s.rpcs_in.to_string()).collect();
        let per_core_out: Vec<String> = per_core.iter().map(|s| s.rpcs_out.to_string()).collect();
        let per_core_b4e: Vec<String> = per_core.iter().map(|s| s.bar4_empty_polls.to_string()).collect();
        let per_core_b4b: Vec<String> = per_core.iter().map(|s| s.bar4_busy_polls.to_string()).collect();
        let per_core_rx_pct: Vec<String> = per_core
            .iter()
            .map(|s| {
                let p = if s.wall_tsc > 0 { 100.0 * (s.rx_busy_tsc as f64) / (s.wall_tsc as f64) } else { 0.0 };
                format!("{p:.2}")
            })
            .collect();
        let per_core_tx_pct: Vec<String> = per_core
            .iter()
            .map(|s| {
                let p = if s.wall_tsc > 0 { 100.0 * (s.tx_busy_tsc as f64) / (s.wall_tsc as f64) } else { 0.0 };
                format!("{p:.2}")
            })
            .collect();
        let rx_slice = if split_rx > 0 { &per_core[..n_rx] } else { per_core };
        let tx_slice = if split_rx > 0 { &per_core[n_rx..] } else { per_core };
        let rx_busy_pct_avg = if !rx_slice.is_empty() {
            rx_slice
                .iter()
                .map(|s| if s.wall_tsc > 0 { 100.0 * (s.rx_busy_tsc as f64) / (s.wall_tsc as f64) } else { 0.0 })
                .sum::<f64>()
                / (rx_slice.len() as f64)
        } else {
            0.0
        };
        let tx_busy_pct_avg = if !tx_slice.is_empty() {
            tx_slice
                .iter()
                .map(|s| if s.wall_tsc > 0 { 100.0 * (s.tx_busy_tsc as f64) / (s.wall_tsc as f64) } else { 0.0 })
                .sum::<f64>()
                / (tx_slice.len() as f64)
        } else {
            0.0
        };
        let wall_s = if tsc_hz > 0.0 { tot.wall_tsc as f64 / tsc_hz } else { 0.0 };
        let avg_lmt_batch = if tot.lmt_steorl_calls > 0 {
            (tot.eth_tx_pkts as f64) / (tot.lmt_steorl_calls as f64)
        } else {
            0.0
        };
        let u8_pct = if tot.u8_pkts + tot.u1_pkts > 0 {
            100.0 * (tot.u8_pkts as f64) / ((tot.u8_pkts + tot.u1_pkts) as f64)
        } else {
            0.0
        };
        let sdp_str = match sst {
            Some(s) => format!(
                ",\"sdp_ipackets\":{},\"sdp_opackets\":{},\"sdp_imissed\":{},\"sdp_ierrors\":{},\"sdp_oerrors\":{},\"sdp_rx_nombuf\":{}",
                s.ipackets, s.opackets, s.imissed, s.ierrors, s.oerrors, s.rx_nombuf
            ),
            None => String::new(),
        };
        format!(
            "{{\"mode\":\"{:?}\",\"rx_mode\":\"{:?}\",\"bar4_mode\":\"{:?}\",\"tx_backend\":\"{:?}\",\
             \"dyn_max\":{},\"n_cores\":{},\"n_rx\":{},\"n_tx\":{},\"rx_mempools\":{},\"wc_windows\":{},\
             \"n_rx_lanes\":{},\"n_bar4_lanes\":{},\"split\":{},\"rx_opt\":{},\
             \"wall_s\":{:.6},\"rx_busy_pct_avg\":{:.2},\"tx_busy_pct_avg\":{:.2},\"bar4_backoff_ns\":{},\"fc_gate_stalls\":{},\
             \"eth_rx_pkts\":{},\"eth_tx_pkts\":{},\"rpcs_in\":{},\"rpcs_out\":{},\
             \"bar4_empty_polls\":{},\"bar4_busy_polls\":{},\"lmt_steorl_calls\":{},\"avg_lmt_batch\":{:.2},\
             \"u8_pkts\":{},\"u1_pkts\":{},\"u8_pct\":{:.2},\
             \"per_core_in\":[{}],\"per_core_out\":[{}],\"per_core_bar4_empty\":[{}],\"per_core_bar4_busy\":[{}],\
             \"per_core_rx_busy_pct\":[{}],\"per_core_tx_busy_pct\":[{}],\
             \"bad_wire\":{},\"bad_host\":{},\"torn_bar4\":{},\"dma_failed\":0,\
             \"eth_tx_drops\":{},\"sdp_tx_drops\":{},\"probes\":{},\
             \"cqe_peek_empty\":{},\"cqe_peek_hit\":{},\"cqe_ldadda\":{},\"cqe_pkts\":{},\
             \"eth_ipackets\":{},\"eth_opackets\":{},\"eth_ibytes\":{},\"eth_obytes\":{},\
             \"eth_imissed\":{},\"eth_ierrors\":{},\"eth_oerrors\":{},\"eth_rx_nombuf\":{},\
             \"eth_xstats\":{{{}}}{}}}",
            mode, rx_mode, bar4_mode, tx_backend,
            dyn_max, n_cores, n_rx, n_tx, n_rx, n_wc,
            n_rx_lanes, n_bar4_lanes, split_rx > 0, rx_opt,
            wall_s, rx_busy_pct_avg, tx_busy_pct_avg, bar4_backoff_ns, tot.fc_gate_stalls,
            tot.eth_rx_pkts, tot.eth_tx_pkts, tot.rpcs_in, tot.rpcs_out,
            tot.bar4_empty_polls, tot.bar4_busy_polls, tot.lmt_steorl_calls, avg_lmt_batch,
            tot.u8_pkts, tot.u1_pkts, u8_pct,
            per_core_in.join(","), per_core_out.join(","), per_core_b4e.join(","), per_core_b4b.join(","),
            per_core_rx_pct.join(","), per_core_tx_pct.join(","),
            tot.bad_wire, tot.bad_host, tot.torn_bar4,
            tot.eth_tx_drops, tot.sdp_tx_drops, tot.probes,
            tot.cqe.peek_empty, tot.cqe.peek_hit, tot.cqe.ldadda_calls, tot.cqe.pkts_popped,
            est.ipackets, est.opackets, est.ibytes, est.obytes,
            est.imissed, est.ierrors, est.oerrors, est.rx_nombuf,
            exs, sdp_str
        )
    }

    #[inline(always)]
    fn build_sdp_hdr(dst_mac: [u8; 6], src_mac: [u8; 6], core_idx: usize, payload_len: usize) -> [u8; SDP_HDR_LEN] {
        let mut h = [0u8; SDP_HDR_LEN];
        h[0..6].copy_from_slice(&dst_mac);
        h[6..12].copy_from_slice(&src_mac);
        h[12] = 0x08;
        h[13] = 0x00;
        let ip_len = (20 + 8 + 6 + payload_len) as u16;
        let udp_len = (8 + 6 + payload_len) as u16;
        h[14] = 0x45;
        h[16..18].copy_from_slice(&ip_len.to_be_bytes());
        h[22] = 64;
        h[23] = 17;
        h[26..30].copy_from_slice(&[10, 10, 0, 2]);
        h[30..34].copy_from_slice(&[10, 10, 0, 1]);
        h[34..36].copy_from_slice(&((20_000 + core_idx as u16).to_be_bytes()));
        h[36..38].copy_from_slice(&SDP_UDP_DST_PORT.to_be_bytes());
        h[38..40].copy_from_slice(&udp_len.to_be_bytes());
        h
    }

    #[inline(always)]
    fn alloc_raw60_mbuf<'e>(pool: &Mempool<'e>, frame60: &[u8]) -> Option<Mbuf<'e>> {
        let mut m = pool.alloc()?;
        let dst = m.append(RAW_PKT_BYTES as u16)?;
        dst.copy_from_slice(&frame60[..RAW_PKT_BYTES]);
        Some(m)
    }

    #[inline(always)]
    fn flush_txq<'p, 'e>(txq: &mut TxQueue<'p, 'e>, burst: &mut Burst<'e, MAX_DRAIN>, drops: &mut u64) {
        let mut spins = 0u32;
        while !burst.is_empty() {
            if txq.tx(burst) == 0 {
                spins += 1;
                if spins > 4000 {
                    *drops += burst.len() as u64;
                    burst.clear();
                    break;
                }
                std::hint::spin_loop();
            }
        }
    }

    #[inline(always)]
    fn flush_qp<'p, 'e>(qp: &mut QueuePair<'p, 'e>, burst: &mut Burst<'e, MAX_DRAIN>, drops: &mut u64) {
        let mut spins = 0u32;
        while !burst.is_empty() {
            if qp.tx(burst) == 0 {
                spins += 1;
                if spins > 4000 {
                    *drops += burst.len() as u64;
                    burst.clear();
                    break;
                }
                std::hint::spin_loop();
            }
        }
    }

    #[derive(Clone, Copy)]
    enum WorkerRole {
        Mixed(usize),
        Rx(usize),
        Tx(usize),
    }

    struct WorkerInput<'e, 'p> {
        role: WorkerRole,
        eth_rxq: Option<RxQueue<'e, 'p>>,
        eth_txq: Option<TxQueue<'e, 'p>>,
        sdp_qp: Option<QueuePair<'e, 'p>>,
        wc_wins: Vec<OutboundWindow>, // non-empty ONLY on core_idx == 0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let mut raw: Vec<String> = std::env::args().collect();
        let dash = raw.iter().position(|a| a == "--");
        let (eal_args, app_args) = match dash {
            Some(i) => (
                raw[..i].to_vec(),
                std::iter::once(raw[0].clone()).chain(raw.drain(i + 1..)).collect(),
            ),
            None => (vec![raw[0].clone()], raw),
        };
        let args = Args::parse_from(app_args);
        if args.restore {
            let changed = restore_defaults(SLOT)?;
            println!("restored: {:?}", changed);
            return Ok(());
        }

        let (eal, _) = Eal::init(eal_args)?;
        let _ = lock_all_memory();
        let n_cores = eal.lcores();
        let split_rx = args.split_rx;
        let (n_rx, n_tx) = if split_rx == 0 {
            if !matches!(n_cores, 1 | 2 | 4 | 8 | 16) {
                return Err(format!("mixed mode requires 1/2/4/8/16 lcores, got {n_cores}").into());
            }
            (n_cores, n_cores)
        } else {
            if args.mode != Mode::Direct {
                return Err("--split-rx is only supported in --mode direct".into());
            }
            if split_rx >= n_cores {
                return Err(format!("--split-rx {split_rx} must be < total lcores {n_cores}").into());
            }
            let nr = split_rx;
            let nt = n_cores - split_rx;
            if !matches!(nr, 1 | 2 | 4 | 8 | 16) || !matches!(nt, 1 | 2 | 4) {
                return Err(format!(
                    "split mode requires n_rx in {{1,2,4,8,16}} and n_tx in {{1,2,4}}, got {nr} RX + {nt} TX"
                )
                .into());
            }
            (nr, nt)
        };
        let tsc_hz = eal.tsc_hz() as f64;
        let tad_pmu = Arc::new(TadPmu::open()?);

        // 1. Physical 100GbE `eth0` with PER-RX-QUEUE PRIVATE NPA `Mempool`s!
        let eth_id = Port::by_name(&eal, &args.eth_dev)?;
        let eth_sock = Port::socket_of(&eal, eth_id);
        let mut eth_rx_pools: Vec<Mempool<'_>> = Vec::with_capacity(n_rx);
        for q in 0..n_rx {
            let mp = Mempool::new_with_buf_size(
                &eal,
                &format!("m282_rxp_{q}"),
                RX_POOL_MBUFS,
                ETH_MBUF_BUF_SIZE,
                eth_sock,
            )?;
            eth_rx_pools.push(mp);
        }
        let probe_pool = Mempool::new_with_buf_size(&eal, "m282_probe_p", 4095, ETH_MBUF_BUF_SIZE, eth_sock)?;
        let mut sdp_eth_tx_pools: Vec<Mempool<'_>> = Vec::new();
        if args.mode == Mode::Sdp {
            for c in 0..n_cores {
                sdp_eth_tx_pools.push(Mempool::new_with_buf_size(
                    &eal,
                    &format!("m282_stxp_{c}"),
                    4095,
                    ETH_MBUF_BUF_SIZE,
                    eth_sock,
                )?);
            }
        }

        let eth_tx_q = if split_rx > 0 { (n_tx + 1) as u16 } else { n_cores as u16 };
        let tx_offloads = match (args.mode, args.tx_backend) {
            (Mode::CardEcho, _) | (_, TxBackend::ZcVec4) => unsafe {
                ffi::dpdk_sys_tx_offload_mbuf_fast_free()
            },
            (_, TxBackend::Mbuf) => 0,
        };
        let eth_tx_desc = match args.tx_backend {
            TxBackend::ZcVec4 => ETH_TX_DESC_VEC4,
            TxBackend::Mbuf => ETH_TX_DESC_MBUF,
        };
        let rx_pool_refs: Vec<&Mempool<'_>> = eth_rx_pools.iter().collect();
        let mut eth_port = Port::start_with_opts_rss_asym_per_queue_ex(
            &eal,
            eth_id,
            &rx_pool_refs,
            eth_tx_q,
            ETH_RX_DESC,
            eth_tx_desc,
            Some(1500),
            n_rx > 1,
            tx_offloads,
            true,
            Some(100_000),
        )?;
        eth_port.promiscuous()?;
        let card_mac = eth_port.mac();

        let shared = Arc::new(Shared::new(n_cores, n_rx, n_tx));
        let card_maglev = if args.mode == Mode::CardEcho {
            Some(Arc::new(MaglevShared::new(MAGLEV_DEFAULT_BACKENDS)))
        } else {
            None
        };
        {
            let sh = Arc::clone(&shared);
            ctrlc::set_handler(move || sh.quit.store(true, Ordering::Relaxed))?;
        }

        // 2. Optional `sdp1-1` (fair baseline, per-core private SDP pools too!)
        let mut sdp_pools: Vec<Mempool<'_>> = Vec::new();
        let mut sdp_port: Option<Port<'_>>;
        let sdp_card_mac: [u8; 6];
        if args.mode == Mode::Sdp {
            let sdp_id = Port::by_name(&eal, &args.sdp_dev)?;
            let sdp_sock = Port::socket_of(&eal, sdp_id);
            for c in 0..n_cores {
                sdp_pools.push(Mempool::new_with_buf_size(
                    &eal,
                    &format!("m282_sdp_p_{c}"),
                    8191,
                    SDP_MBUF_BUF_SIZE,
                    sdp_sock,
                )?);
            }
            let sp_refs: Vec<&Mempool<'_>> = sdp_pools.iter().collect();
            let port = Port::start_per_queue_ex(
                &eal,
                sdp_id,
                &sp_refs,
                SDP_DESC,
                SDP_DESC,
                Some(SDP_MTU),
                !args.no_sdp_rss && n_cores > 1,
            )?;
            port.promiscuous()?;
            sdp_card_mac = port.mac();
            sdp_port = Some(port);
        } else {
            sdp_card_mac = [0x02, 0x28, 0x02, 0x00, 0x00, 0x02];
            sdp_port = None;
        }

        // 3. DirectPush BAR4 + 8 shared PEM0 WC windows (`w = rx_lane % 8`)
        let bar4_mz: Option<Memzone<'_>>;
        let _bar4_win: Option<Bar4Window>;
        let _bar4_nc: Option<testbed::bar4_nc::Bar4NcMapping>;
        let mut all_wc_wins: Vec<OutboundWindow> = Vec::new();
        let n_wc = if args.mode == Mode::Direct { n_rx.min(8) } else { 0 };

        if args.mode == Mode::Direct {
            let mz = Memzone::reserve_contiguous(&eal, "m282_bar4", SLOT_BYTES, eth_sock, SLOT_BYTES as u32)?;
            unsafe {
                std::ptr::write_bytes(mz.as_ptr(), 0, SLOT_BYTES);
                mz.as_ptr().add(READY_OFFSET).cast::<u64>().write_volatile(READY);
                mz.as_ptr().add(NONCE_OFFSET).cast::<u64>().write_volatile(0);
                mz.as_ptr().add(CTRL_CARD_CORES).cast::<u64>().write_volatile(n_rx as u64);
                mz.as_ptr().add(CTRL_CARD_TX_CORES).cast::<u64>().write_volatile(n_tx as u64);
            }
            let pa = mz.phys_addr().ok_or("rte_mem_virt2phy failed on BAR4 memzone")?;
            let bw = Bar4Window::claim(SLOT, pa)?;
            for r in 0..n_wc {
                all_wc_wins.push(OutboundWindow::claim(255 - r, args.host_pf, args.host_vf, !args.no_wc)?);
            }
            bar4_mz = Some(mz);
            _bar4_win = Some(bw);
            _bar4_nc = if args.bar4_mode == Bar4Mode::Nc {
                let nc = testbed::bar4_nc::Bar4NcMapping::open_and_map(
                    &args.bar4_nc_dev,
                    bar4_mz.as_ref().unwrap().as_ptr(),
                    pa,
                )?;
                eprintln!("mrv282_card: BAR4 ring mapped MT_NORMAL_NC (par={:#018x})", nc.par_el1);
                Some(nc)
            } else {
                None
            };
        } else {
            bar4_mz = None;
            _bar4_win = None;
            _bar4_nc = None;
        }

        let bar4_ptr_usize = bar4_mz.as_ref().map_or(0usize, |m| m.as_ptr() as usize);
        let bar4_iova = bar4_mz.as_ref().map_or(0u64, |m| m.iova());
        let bar4_ring_ptr_usize = _bar4_nc.as_ref().map_or(bar4_ptr_usize, |m| m.as_ptr() as usize);
        let bar4_mode = args.bar4_mode;
        let tx_backend = args.tx_backend;
        let dyn_max = args.dyn_max.clamp(1, 64);
        let hold_batch_k = args.hold_batch_k.min(dyn_max);
        let hold_timeout_ticks = ((args.hold_timeout_us as f64) * 1e-6 * tsc_hz).max(1.0) as u64;
        let use_bar4_nc = bar4_mode == Bar4Mode::Nc;
        let bar4_backoff_ns = args.bar4_backoff_ns;
        let adaptive_backoff = args.adaptive_backoff;
        let sync_listener = TcpListener::bind(&args.sync)?;
        sync_listener.set_nonblocking(true)?;
        let lease_listener = if args.mode == Mode::Direct {
            Some(TcpListener::bind(&args.control)?)
        } else {
            None
        };

        let (eth_stats, mut eth_rxqs, mut eth_txqs) = eth_port.split_rx_tx_queues();
        let _ = eth_stats.stats_reset();
        let _ = eth_stats.xstats_reset();

        let (sdp_stats, mut sdp_qps_opt): (Option<PortStats<'_, '_>>, Vec<Option<QueuePair<'_, '_>>>) =
            if let Some(sp) = sdp_port.as_mut() {
                let (st, qps) = sp.split_queues();
                let _ = st.stats_reset();
                (Some(st), qps.into_iter().map(Some).collect())
            } else {
                (None, (0..n_cores).map(|_| None).collect())
            };

        let shared_probe_txq: Option<Mutex<TxQueue<'_, '_>>> = if split_rx > 0 {
            Some(Mutex::new(eth_txqs.pop().unwrap()))
        } else {
            None
        };

        let mut inputs: Vec<WorkerInput<'_, '_>> = Vec::with_capacity(n_cores);
        if split_rx == 0 {
            let mut rx_it = eth_rxqs.drain(..);
            let mut tx_it = eth_txqs.drain(..);
            for c in 0..n_cores {
                inputs.push(WorkerInput {
                    role: WorkerRole::Mixed(c),
                    eth_rxq: Some(rx_it.next().unwrap()),
                    eth_txq: Some(tx_it.next().unwrap()),
                    sdp_qp: sdp_qps_opt[c].take(),
                    wc_wins: if c == 0 { std::mem::take(&mut all_wc_wins) } else { Vec::new() },
                });
            }
        } else {
            let mut rx_it = eth_rxqs.drain(..);
            let mut tx_it = eth_txqs.drain(..);
            for r in 0..n_rx {
                inputs.push(WorkerInput {
                    role: WorkerRole::Rx(r),
                    eth_rxq: Some(rx_it.next().unwrap()),
                    eth_txq: None,
                    sdp_qp: None,
                    wc_wins: if r == 0 { std::mem::take(&mut all_wc_wins) } else { Vec::new() },
                });
            }
            for t in 0..n_tx {
                inputs.push(WorkerInput {
                    role: WorkerRole::Tx(t),
                    eth_rxq: None,
                    eth_txq: Some(tx_it.next().unwrap()),
                    sdp_qp: None,
                    wc_wins: Vec::new(),
                });
            }
        }

        let mode = args.mode;
        let rx_mode = args.rx_mode;
        let watchdog_interval = args.watchdog_interval;
        let use_wc = !args.no_wc;
        let rx_opt = !args.no_rx_opt;

        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let _lease_srv = if let (Some(l), Some(mz)) = (lease_listener, bar4_mz.as_ref()) {
                let nonce_ref: &AtomicU64 = unsafe { &*mz.as_ptr().add(NONCE_OFFSET).cast::<AtomicU64>() };
                Some(lease::serve(scope, l, nonce_ref)?)
            } else {
                None
            };

            let sh_srv = Arc::clone(&shared);
            let pmu_srv = Arc::clone(&tad_pmu);
            let eth_stats_srv = eth_stats;
            let sdp_stats_srv = sdp_stats;
            scope.spawn(move || {
                unsafe {
                    let mut set: libc::cpu_set_t = std::mem::zeroed();
                    libc::CPU_ZERO(&mut set);
                    libc::CPU_SET(0, &mut set);
                    libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
                }
                while !sh_srv.quit.load(Ordering::Relaxed) {
                    match sync_listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_ok() {
                                let cmd = line.trim();
                                let reply = match cmd {
                                    "PING" => "{\"ok\":true}".to_string(),
                                    "PMU_SNAP" => pmu_srv.snap_json(),
                                    "RESET" | "RESET_PEERS" => {
                                        let _ = sh_srv.run_cmd(1);
                                        let _ = eth_stats_srv.stats_reset();
                                        let _ = eth_stats_srv.xstats_reset();
                                        if let Some(ss) = sdp_stats_srv.as_ref() {
                                            let _ = ss.stats_reset();
                                        }
                                        "{\"ok\":true}".to_string()
                                    }
                                    "DETACH" => {
                                        if bar4_ptr_usize != 0 {
                                            unsafe {
                                                let p = bar4_ptr_usize as *mut u8;
                                                (*p.add(CTRL_HOST_READY_GEN).cast::<AtomicU64>())
                                                    .store(0, Ordering::Release);
                                            }
                                        }
                                        sh_srv.host_gen.store(0, Ordering::Release);
                                        let ok = sh_srv.run_cmd(3).is_some();
                                        format!("{{\"ok\":{ok}}}")
                                    }
                                    "STATS" => match sh_srv.run_cmd(2) {
                                        Some((tot, per_core)) => {
                                            let est = eth_stats_srv.stats().unwrap_or_default();
                                            let exs = read_xstats_json(&eth_stats_srv);
                                            let sst = sdp_stats_srv.as_ref().and_then(|s| s.stats().ok());
                                            format_stats(
                                                mode,
                                                rx_mode,
                                                bar4_mode,
                                                tx_backend,
                                                dyn_max,
                                                n_cores,
                                                n_rx,
                                                n_tx,
                                                n_wc,
                                                sh_srv.host_rx_lanes.load(Ordering::Acquire) as usize,
                                                sh_srv.host_bar4_lanes.load(Ordering::Acquire) as usize,
                                                split_rx,
                                                rx_opt,
                                                bar4_backoff_ns,
                                                tsc_hz,
                                                &tot,
                                                &per_core,
                                                &est,
                                                &exs,
                                                sst.as_ref(),
                                            )
                                        }
                                        None => "{\"err\":\"timeout\"}".to_string(),
                                    },
                                    _ => "{\"err\":\"unknown\"}".to_string(),
                                };
                                let _ = writeln!(stream, "{reply}");
                                let _ = stream.flush();
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
            });

            let ready_name = match mode {
                Mode::Sdp => "sdp ready",
                Mode::Direct => "direct ready",
                Mode::CardEcho => "card-echo ready",
            };
            println!(
                "MRV282_CARD {ready_name} n_cores={} n_rx={} n_tx={} rx_mempools={} wc_windows={} split={} rx_opt={} bar4={:?} tx={:?} dyn_max={} rx_mode={:?} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} tsc_hz={:.0}",
                n_cores, n_rx, n_tx, n_rx, n_wc, split_rx > 0, rx_opt, bar4_mode, tx_backend, dyn_max, rx_mode,
                card_mac[0], card_mac[1], card_mac[2], card_mac[3], card_mac[4], card_mac[5], tsc_hz
            );
            let _ = std::io::stdout().flush();

            let probe_pool_ref = &probe_pool;
            let probe_txq_ref = shared_probe_txq.as_ref();
            let sdp_pools_ref = &sdp_pools;
            let sdp_eth_tx_pools_ref = &sdp_eth_tx_pools;
            let sh_ref = &shared;
            let card_maglev_ref = card_maglev.as_ref();

            eal.on_each_lcore(inputs, move |core_idx, mut inp| {
                let lcore_id = Eal::current_lcore_id();
                let mut eth_rx = Burst::<MAX_DRAIN>::new();
                let mut eth_tx = Burst::<MAX_DRAIN>::new();
                let mut sdp_rx = Burst::<MAX_DRAIN>::new();
                let mut sdp_tx = Burst::<MAX_DRAIN>::new();

                let (_do_rx, rx_lane, do_tx, tx_lane) = match inp.role {
                    WorkerRole::Mixed(c) => (true, c, true, c),
                    WorkerRole::Rx(r) => (true, r, false, 0),
                    WorkerRole::Tx(t) => (false, 0, true, t),
                };

                let mut vec4_opt = if mode == Mode::Direct && do_tx && tx_backend == TxBackend::ZcVec4 {
                    let info = inp
                        .eth_txq
                        .as_ref()
                        .unwrap()
                        .cn10k_info()
                        .expect("cn10k_info on eth0 TXQ");
                    Some(RawVec4Emitter::new(info, lcore_id, dyn_max))
                } else {
                    None
                };
                let eff_backoff_ns = if n_tx > 1 { bar4_backoff_ns } else { 0 };
                let mut backoff = RawAdaptiveBackoff::new(eff_backoff_ns, adaptive_backoff, tsc_hz);
                let mut sdp_host_mac = [0xffu8; 6];
                let mut card_flow_tbl = MaglevFlowTable::new();

                let mut cnt = CoreSnapshot::default();
                let mut handled_cmd_gen: u64 = 0;

                let mut local_host_gen: u64 = 0;
                let mut wc_ptr: *mut u8 = std::ptr::null_mut();
                let mut n_bar4_lanes: usize = n_tx;
                let mut rx_fanout: usize = 1;
                let mut rx_lane_start: usize = rx_lane;
                let mut rx_lane_end: usize = rx_lane + 1;
                let mut rx_rr: usize = rx_lane;
                let mut tx_fanin: usize = 1;
                let mut bar4_lane_start: usize = tx_lane;
                let mut bar4_rr: usize = tx_lane;
                let mut rx_seqs = [1u64; MAX_RAW_LANES];
                let mut bar_pos = [1u64; MAX_RAW_LANES];
                let mut lane_prev_hits = [0u8; MAX_RAW_LANES];
                let mut bar4_stride: usize = BAR4_CELL_STRIDE_DEFAULT;

                let mut in_burst = false;
                let mut consec_hits: u32 = 0;
                let mut hold_first_tsc: u64 = 0;
                let mut reset_tsc: u64 = cntvct_inline();
                let bar_base_ptr = bar4_ptr_usize as *mut u8;
                let bar_ring_ptr = bar4_ring_ptr_usize as *mut u8;

                let mut iter: u64 = 0;
                while !sh_ref.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);

                    if (iter & 0x3ff) == 0 {
                        let word = sh_ref.cmd_word.load(Ordering::Acquire);
                        let g = word >> 4;
                        if g > handled_cmd_gen {
                            let cmd = word & 0xf;
                            if let Some(v) = vec4_opt.as_mut() {
                                v.fence_inflight();
                            }
                            if rx_mode == RxMode::CqeDirectSafe {
                                if let Some(rq) = inp.eth_rxq.as_mut() {
                                    let _ = rq.cn10k_cqe_direct_sync();
                                }
                            }
                            if cmd == 1 {
                                cnt = CoreSnapshot::default();
                                card_flow_tbl.reset_counters();
                                in_burst = false;
                                consec_hits = 0;
                                lane_prev_hits = [0u8; MAX_RAW_LANES];
                                reset_tsc = cntvct_inline();
                                if let Some(v) = vec4_opt.as_mut() {
                                    v.fc_gate_stalls = 0;
                                }
                            } else if cmd == 2 {
                                cnt.wall_tsc = cntvct_inline().saturating_sub(reset_tsc);
                                sh_ref.per_core_snap.lock().unwrap()[core_idx] = cnt.clone();
                            } else if cmd == 3 {
                                // Barrier-synchronized PEM0 WC detach across all 16 RX cores!
                                unsafe { std::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
                                wc_ptr = std::ptr::null_mut();
                                local_host_gen = 0;
                                in_burst = false;
                                consec_hits = 0;
                                lane_prev_hits = [0u8; MAX_RAW_LANES];
                                sh_ref.detach_rx_done.fetch_add(1, Ordering::Release);
                                if core_idx == 0 {
                                    let tw = Instant::now();
                                    while sh_ref.detach_rx_done.load(Ordering::Acquire) < n_cores as u64 {
                                        if tw.elapsed() > Duration::from_secs(2) {
                                            break;
                                        }
                                        std::hint::spin_loop();
                                    }
                                    for p in &sh_ref.wc_ptrs {
                                        p.store(0, Ordering::Release);
                                    }
                                    for win in inp.wc_wins.iter_mut() {
                                        if let Err(e) = win.detach() {
                                            eprintln!("MRV282_CARD win.detach failed: {e}");
                                        }
                                    }
                                }
                            }
                            handled_cmd_gen = g;
                            sh_ref.done_cnt.fetch_add(1, Ordering::Release);
                        }

                        if mode == Mode::Direct && !bar_base_ptr.is_null() {
                            let mut pending_ack_gen: u64 = 0;
                            if core_idx == 0 {
                                let hgen = unsafe {
                                    (*bar_base_ptr.add(CTRL_HOST_READY_GEN).cast::<AtomicU64>())
                                        .load(Ordering::Acquire)
                                };
                                if hgen != 0 && hgen != local_host_gen {
                                    let iova = unsafe {
                                        (*bar_base_ptr.add(CTRL_RX_ZONE_IOVA).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    let hyst = unsafe {
                                        (*bar_base_ptr.add(CTRL_CREDIT_HYST).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    let stride = unsafe {
                                        (*bar_base_ptr.add(CTRL_BAR4_STRIDE).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    let h_rx_l = unsafe {
                                        (*bar_base_ptr.add(CTRL_HOST_RX_LANES).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    let h_b4_l = unsafe {
                                        (*bar_base_ptr.add(CTRL_HOST_BAR4_LANES).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    unsafe {
                                        std::ptr::write_bytes(bar_ring_ptr, 0, BAR4_TOTAL_RING_BYTES);
                                        if use_bar4_nc {
                                            std::arch::asm!("dsb sy", options(nostack, preserves_flags));
                                        } else {
                                            std::arch::asm!("dmb ish", options(nostack, preserves_flags));
                                        }
                                    }
                                    // Retarget all `n_wc` (`<= 8`) shared PEM0 WC windows BEFORE waking RX cores!
                                    let aligned = iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                    let off = (iova - aligned) as usize;
                                    for (w, win) in inp.wc_wins.iter_mut().enumerate() {
                                        let r = if use_wc {
                                            win.retarget_range(aligned, off, RX_ZONE_BYTES)
                                        } else {
                                            win.retarget(aligned)
                                        };
                                        match r {
                                            Ok(()) => {
                                                let ptr = if use_wc {
                                                    win.as_ptr()
                                                } else {
                                                    unsafe { win.as_ptr().add(off) }
                                                };
                                                sh_ref.wc_ptrs[w].store(ptr as usize, Ordering::Release);
                                            }
                                            Err(e) => {
                                                eprintln!("MRV282_CARD wc_win[{w}] retarget failed: {e}");
                                                sh_ref.wc_ptrs[w].store(0, Ordering::Release);
                                            }
                                        }
                                    }
                                    unsafe { std::arch::asm!("dsb sy; isb", options(nostack, preserves_flags)) };

                                    sh_ref.host_rx_iova.store(iova, Ordering::Release);
                                    sh_ref.credit_hyst.store(hyst.max(1), Ordering::Release);
                                    let eff_stride = match stride {
                                        64 | 128 | 256 | 512 => stride,
                                        _ => BAR4_CELL_STRIDE_DEFAULT as u64,
                                    };
                                    sh_ref.bar4_stride.store(eff_stride, Ordering::Release);
                                    let eff_rx_l = if matches!(h_rx_l as usize, 1 | 2 | 4 | 8 | 16)
                                        && (h_rx_l as usize) >= n_rx
                                        && ((h_rx_l as usize) % n_rx == 0)
                                    {
                                        h_rx_l
                                    } else {
                                        n_rx as u64
                                    };
                                    let eff_b4_l = if matches!(h_b4_l as usize, 1 | 2 | 4 | 8 | 16)
                                        && (h_b4_l as usize) >= n_tx
                                        && ((h_b4_l as usize) % n_tx == 0)
                                    {
                                        h_b4_l
                                    } else {
                                        n_tx as u64
                                    };
                                    sh_ref.host_rx_lanes.store(eff_rx_l, Ordering::Release);
                                    sh_ref.host_bar4_lanes.store(eff_b4_l, Ordering::Release);
                                    sh_ref.host_retarget_done.store(0, Ordering::Release);
                                    sh_ref.host_gen.store(hgen, Ordering::Release);
                                    pending_ack_gen = hgen;
                                }
                            }
                            let hgen_now = sh_ref.host_gen.load(Ordering::Acquire);
                            if hgen_now != 0 && hgen_now != local_host_gen {
                                bar4_stride = sh_ref.bar4_stride.load(Ordering::Acquire) as usize;
                                let n_rx_lanes = sh_ref.host_rx_lanes.load(Ordering::Acquire) as usize;
                                n_bar4_lanes = sh_ref.host_bar4_lanes.load(Ordering::Acquire) as usize;
                                rx_fanout = (n_rx_lanes / n_rx).max(1);
                                rx_lane_start = rx_lane * rx_fanout;
                                rx_lane_end = rx_lane_start + rx_fanout;
                                rx_rr = rx_lane_start;
                                tx_fanin = (n_bar4_lanes / n_tx).max(1);
                                bar4_lane_start = tx_lane * tx_fanin;
                                bar4_rr = bar4_lane_start;
                                rx_seqs = [1u64; MAX_RAW_LANES];
                                bar_pos = [1u64; MAX_RAW_LANES];
                                lane_prev_hits = [0u8; MAX_RAW_LANES];
                                in_burst = false;
                                consec_hits = 0;
                                if n_wc > 0 && inp.eth_rxq.is_some() {
                                    wc_ptr = sh_ref.wc_ptrs[rx_lane % n_wc].load(Ordering::Acquire) as *mut u8;
                                    unsafe { std::arch::asm!("isb", options(nostack, preserves_flags)) };
                                } else {
                                    wc_ptr = std::ptr::null_mut();
                                }
                                local_host_gen = hgen_now;
                                sh_ref.host_retarget_done.fetch_add(1, Ordering::Release);
                            }
                            if pending_ack_gen != 0 {
                                let t_wait = Instant::now();
                                while sh_ref.host_retarget_done.load(Ordering::Acquire) < n_cores as u64 {
                                    if t_wait.elapsed() > Duration::from_secs(2) {
                                        break;
                                    }
                                    std::hint::spin_loop();
                                }
                                unsafe {
                                    (*bar_base_ptr.add(CTRL_CARD_ACK_GEN).cast::<AtomicU64>())
                                        .store(pending_ack_gen, Ordering::Release);
                                }
                            }
                        }
                    }

                    // ---------------------------------------------------------
                    // 1. Poll 100GbE `eth0` RX (Mixed or RX cores, private pool!)
                    // ---------------------------------------------------------
                    if let Some(rq) = inp.eth_rxq.as_mut() {
                        let t_rx0 = cntvct_inline();
                        let n_eth = match rx_mode {
                            RxMode::Default => rq.rx(&mut eth_rx),
                            RxMode::CqePeek => rq.rx_cqe_peek(&mut eth_rx, Some(&mut cnt.cqe), false),
                            RxMode::CqeDirectSafe => rq.rx_cqe_direct_safe(
                                &mut eth_rx,
                                Some(&mut cnt.cqe),
                                true,
                                false,
                                watchdog_interval,
                            ),
                        };
                        if n_eth > 0 {
                            cnt.eth_rx_pkts += n_eth as u64;
                            if mode == Mode::CardEcho {
                                let sh_m = card_maglev_ref.unwrap();
                                let txq = inp.eth_txq.as_mut().unwrap();
                                eth_rx.drain_into(|mut pkt| {
                                    let frame = pkt.data_mut();
                                    if frame.len() != RAW_PKT_BYTES
                                        || frame[12] != 0x08
                                        || frame[13] != 0x00
                                        || frame[23] != 17
                                    {
                                        return;
                                    }
                                    let op = frame[49];
                                    if op == OP_NET {
                                        if frame[0..6] != MAGLEV_VIP_MAC || frame[30..34] != MAGLEV_VIP_IP {
                                            cnt.bad_wire += 1;
                                            return;
                                        }
                                        cnt.rpcs_in += 1;
                                        let pkt60: &mut [u8; RAW_PKT_BYTES] = frame.try_into().unwrap();
                                        card_flow_tbl.process_pkt_60::<false>(sh_m, pkt60);
                                        if let Err(p2) = eth_tx.push(pkt) {
                                            flush_txq(txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                            let _ = eth_tx.push(p2);
                                        }
                                        cnt.eth_tx_pkts += 1;
                                        cnt.rpcs_out += 1;
                                    } else if op == OP_PROBE {
                                        let meta = u64::from_le_bytes(frame[42..50].try_into().unwrap());
                                        let (rpc_seq, _) = unpack_raw_meta(meta);
                                        let cookie = u64::from_le_bytes(frame[52..60].try_into().unwrap());
                                        if rpc_seq != 0 && cookie == probe_cookie(rpc_seq) {
                                            cnt.probes += 1;
                                            frame[0..6].copy_from_slice(&[0x02, 0x4d, 0x47, 0xff, 0xff, 0xff]);
                                            frame[52..56].copy_from_slice(&(rx_lane as u32).to_le_bytes());
                                            if let Err(p2) = eth_tx.push(pkt) {
                                                flush_txq(txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                let _ = eth_tx.push(p2);
                                            }
                                            cnt.eth_tx_pkts += 1;
                                        }
                                    }
                                });
                                if !eth_tx.is_empty() {
                                    flush_txq(txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                }
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                            } else {
                            {
                                let mut handle_frame = |frame: &[u8]| {
                                    if frame.len() != RAW_PKT_BYTES {
                                        return;
                                    }
                                    if frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
                                        return;
                                    }
                                    // Byte 49 is MSB of LE u64 `seq_meta` (`[42..50]`): 1-byte op check!
                                    let op = frame[49];
                                    if op == OP_NET {
                                        if frame[0..6] != MAGLEV_VIP_MAC || frame[30..34] != MAGLEV_VIP_IP {
                                            cnt.bad_wire += 1;
                                            return;
                                        }
                                        cnt.rpcs_in += 1;
                                        let pkt60: &[u8; RAW_PKT_BYTES] = frame.try_into().unwrap();
                                        match mode {
                                            Mode::Direct => {
                                                if local_host_gen == 0 || wc_ptr.is_null() {
                                                    return;
                                                }
                                                let h_lane = if rx_fanout == 1 {
                                                    rx_lane_start
                                                } else {
                                                    let l = rx_rr;
                                                    rx_rr += 1;
                                                    if rx_rr >= rx_lane_end {
                                                        rx_rr = rx_lane_start;
                                                    }
                                                    l
                                                };
                                                let my_rx = rx_seqs[h_lane];
                                                rx_seqs[h_lane] = my_rx + 1;
                                                let cell = pack_raw_rx_cell(pkt60, my_rx);
                                                let slot_ptr = unsafe {
                                                    wc_ptr.add(rx_ring_offset_64(h_lane, my_rx))
                                                };
                                                unsafe { store64_gathered(slot_ptr, &cell) };
                                            }
                                            Mode::Sdp => {
                                                if let Some(sqp) = inp.sdp_qp.as_mut() {
                                                    let spool = &sdp_pools_ref[core_idx];
                                                    let flen = SDP_HDR_LEN + RAW_SDP_PAYLOAD_BYTES;
                                                    let hdr = build_sdp_hdr(
                                                        sdp_host_mac,
                                                        sdp_card_mac,
                                                        core_idx,
                                                        RAW_SDP_PAYLOAD_BYTES,
                                                    );
                                                    let meta = u64::from_le_bytes(pkt60[42..50].try_into().unwrap());
                                                    if let Some(mut m) = spool.alloc() {
                                                        if let Some(buf) = m.append(flen as u16) {
                                                            buf[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                            buf[SDP_HDR_LEN..SDP_HDR_LEN + RAW_PKT_BYTES]
                                                                .copy_from_slice(pkt60);
                                                            buf[SDP_HDR_LEN + 60..SDP_HDR_LEN + 64].fill(0);
                                                            buf[SDP_HDR_LEN + 64..SDP_HDR_LEN + 72]
                                                                .copy_from_slice(&meta.to_le_bytes());
                                                            if sdp_tx.push(m).is_err() {
                                                                flush_qp(sqp, &mut sdp_tx, &mut cnt.sdp_tx_drops);
                                                                if let Some(mut m2) = spool.alloc() {
                                                                    if let Some(b2) = m2.append(flen as u16) {
                                                                        b2[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                                        b2[SDP_HDR_LEN..SDP_HDR_LEN + RAW_PKT_BYTES]
                                                                            .copy_from_slice(pkt60);
                                                                        b2[SDP_HDR_LEN + 60..SDP_HDR_LEN + 64].fill(0);
                                                                        b2[SDP_HDR_LEN + 64..SDP_HDR_LEN + 72]
                                                                            .copy_from_slice(&meta.to_le_bytes());
                                                                        let _ = sdp_tx.push(m2);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    } else {
                                                        cnt.sdp_tx_drops += 1;
                                                    }
                                                }
                                            }
                                            Mode::CardEcho => {}
                                        }
                                    } else if op == OP_PROBE {
                                        let meta = u64::from_le_bytes(frame[42..50].try_into().unwrap());
                                        let (rpc_seq, _) = unpack_raw_meta(meta);
                                        let cookie = u64::from_le_bytes(frame[52..60].try_into().unwrap());
                                        if rpc_seq != 0 && cookie == probe_cookie(rpc_seq) {
                                            cnt.probes += 1;
                                            let mut rep = [0u8; RAW_PKT_BYTES];
                                            rep.copy_from_slice(frame);
                                            // Stamp RX queue index in `[52..56]` and reply marker MAC in `[0..6]`
                                            rep[0..6].copy_from_slice(&[0x02, 0x4d, 0x47, 0xff, 0xff, 0xff]);
                                            rep[52..56].copy_from_slice(&(rx_lane as u32).to_le_bytes());
                                            if let Some(m) = alloc_raw60_mbuf(probe_pool_ref, &rep) {
                                                if let Some(ptx) = probe_txq_ref {
                                                    let mut guard = ptx.lock().unwrap();
                                                    let mut pb = Burst::<MAX_DRAIN>::new();
                                                    let _ = pb.push(m);
                                                    flush_txq(&mut guard, &mut pb, &mut cnt.eth_tx_drops);
                                                } else if let Some(txq) = inp.eth_txq.as_mut() {
                                                    if let Some(v) = vec4_opt.as_mut() {
                                                        v.fence_inflight();
                                                    }
                                                    if eth_tx.push(m).is_err() {
                                                        flush_txq(txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                        if let Some(m2) = alloc_raw60_mbuf(probe_pool_ref, &rep) {
                                                            let _ = eth_tx.push(m2);
                                                        }
                                                    }
                                                }
                                                cnt.eth_tx_pkts += 1;
                                            }
                                        }
                                    }
                                };

                                if rx_opt {
                                    let pkts = eth_rx.as_slice();
                                    let n_pkts = pkts.len();
                                    for p in 0..n_pkts.min(2) {
                                        let ptr = pkts[p].data().as_ptr();
                                        unsafe {
                                            std::arch::asm!(
                                                "prfm pldl1keep, [{p}]",
                                                p = in(reg) ptr,
                                                options(nostack, preserves_flags),
                                            );
                                        }
                                    }
                                    for i in 0..n_pkts {
                                        if i + 2 < n_pkts {
                                            let next_ptr = pkts[i + 2].data().as_ptr();
                                            unsafe {
                                                std::arch::asm!(
                                                    "prfm pldl1keep, [{p}]",
                                                    p = in(reg) next_ptr,
                                                    options(nostack, preserves_flags),
                                                );
                                            }
                                        }
                                        handle_frame(pkts[i].data());
                                    }
                                    eth_rx.clear();
                                } else {
                                    eth_rx.drain_into(|pkt| handle_frame(pkt.data()));
                                }
                            }

                            if !sdp_tx.is_empty() {
                                if let Some(sqp) = inp.sdp_qp.as_mut() {
                                    flush_qp(sqp, &mut sdp_tx, &mut cnt.sdp_tx_drops);
                                }
                            }
                            if !eth_tx.is_empty() {
                                if let Some(txq) = inp.eth_txq.as_mut() {
                                    if let Some(v) = vec4_opt.as_mut() {
                                        v.fence_inflight();
                                    }
                                    flush_txq(txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                }
                            }
                            cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                            }
                        }
                    }

                    // ---------------------------------------------------------
                    // 2. Host reply -> 100GbE `eth0` TX
                    // ---------------------------------------------------------
                    match mode {
                        Mode::CardEcho => {}
                        Mode::Sdp => {
                            if let (Some(sqp), Some(txq)) = (inp.sdp_qp.as_mut(), inp.eth_txq.as_mut()) {
                                let t_tx0 = cntvct_inline();
                                let n_sdp = sqp.rx(&mut sdp_rx);
                                if n_sdp > 0 {
                                    let tx_pool = &sdp_eth_tx_pools_ref[core_idx];
                                    sdp_rx.drain_into(|pkt| {
                                        let frame = pkt.data();
                                        if frame.len() < SDP_HDR_LEN + RAW_SDP_PAYLOAD_BYTES {
                                            return;
                                        }
                                        if frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
                                            return;
                                        }
                                        sdp_host_mac.copy_from_slice(&frame[6..12]);
                                        let pay = &frame[SDP_HDR_LEN..SDP_HDR_LEN + RAW_SDP_PAYLOAD_BYTES];
                                        let inner_meta = u64::from_le_bytes(pay[42..50].try_into().unwrap());
                                        let tail_meta = u64::from_le_bytes(pay[64..72].try_into().unwrap());
                                        let (rpc_seq, _) = unpack_raw_meta(inner_meta);
                                        if rpc_seq == 0 || inner_meta != tail_meta {
                                            cnt.bad_host += 1;
                                            return;
                                        }
                                        if let Some(m) = alloc_raw60_mbuf(tx_pool, &pay[0..RAW_PKT_BYTES]) {
                                            if eth_tx.push(m).is_err() {
                                                cnt.lmt_steorl_calls += 1;
                                                flush_txq(txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                if let Some(m2) = alloc_raw60_mbuf(tx_pool, &pay[0..RAW_PKT_BYTES]) {
                                                    let _ = eth_tx.push(m2);
                                                }
                                            }
                                            cnt.eth_tx_pkts += 1;
                                            cnt.rpcs_out += 1;
                                        } else {
                                            cnt.eth_tx_drops += 1;
                                        }
                                    });
                                    if !eth_tx.is_empty() {
                                        cnt.lmt_steorl_calls += 1;
                                        flush_txq(txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                    }
                                    cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_tx0);
                                }
                            }
                        }

                        Mode::Direct => {
                            if do_tx && local_host_gen != 0 && !bar_base_ptr.is_null() {
                                if let Some(emit) = vec4_opt.as_mut() {
                                    let subring_bytes = BAR4_TOTAL_RING_BYTES / n_bar4_lanes;
                                    let ring_slots = subring_bytes / bar4_stride;
                                    let ring_mask = ring_slots - 1;
                                    let drain_budget = emit.max_batch();
                                    let mut sweep_drained = 0usize;

                                    if tx_fanin == 1 {
                                        // =====================================================
                                        // Ultra-Fast 1:1 `tail60 + vec4 (B = 64)` TX Path!
                                        // Matches MRV-275 (`70.75 Mpps` / TX core @ 2.0 GHz)!
                                        // =====================================================
                                        let b = bar4_lane_start;
                                        let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                        let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                        let mut bp = bar_pos[b];

                                        if hold_batch_k > 0 {
                                            in_burst = true;
                                        } else if !in_burst {
                                            let idx0 = ((bp - 1) as usize) & ring_mask;
                                            let off0 = idx0 * bar4_stride;
                                            let wt = unsafe { load_u32_nc(ring_va.add(off0 + 60)) };
                                            if wt == (bp as u32) {
                                                let t_l0 = cntvct_inline();
                                                emit.push_60(ring_iova + off0 as u64);
                                                bp += 1;
                                                sweep_drained = 1;
                                                cnt.rpcs_out += 1;
                                                cnt.u1_pkts += 1;
                                                if consec_hits == 0 {
                                                    let (pkts, calls, drops) = emit.flush();
                                                    cnt.eth_tx_pkts += pkts;
                                                    cnt.lmt_steorl_calls += calls;
                                                    cnt.eth_tx_drops += drops;
                                                    consec_hits = 1;
                                                } else {
                                                    consec_hits += 1;
                                                    in_burst = true;
                                                }
                                                cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                            } else {
                                                consec_hits = 0;
                                            }
                                        }
                                        if in_burst {
                                            let t_l0 = cntvct_inline();
                                            let mut hit_miss = false;
                                            let mut burst_added = 0u64;
                                            while emit.pending() < drain_budget {
                                                let idx0 = ((bp - 1) as usize) & ring_mask;
                                                let off0 = idx0 * bar4_stride;
                                                let p0 = unsafe { ring_va.add(off0) };
                                                let iova0 = ring_iova + off0 as u64;
                                                let rem = drain_budget - emit.pending();
                                                if bar4_stride == 128 && idx0 + 8 <= ring_slots && rem >= 8 {
                                                    let ws = unsafe { load_8x_u32_stride128(p0.add(60)) };
                                                    for j in 0..8usize {
                                                        if ws[j] == (bp as u32) {
                                                            emit.push_60(iova0 + (j * 128) as u64);
                                                            bp += 1;
                                                            sweep_drained += 1;
                                                            burst_added += 1;
                                                            cnt.u8_pkts += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else if bar4_stride == 128 && idx0 + 4 <= ring_slots && rem >= 4 {
                                                    let ws = unsafe { load_4x_u32_stride128(p0.add(60)) };
                                                    for j in 0..4usize {
                                                        if ws[j] == (bp as u32) {
                                                            emit.push_60(iova0 + (j * 128) as u64);
                                                            bp += 1;
                                                            sweep_drained += 1;
                                                            burst_added += 1;
                                                            cnt.u8_pkts += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else {
                                                    let wt = unsafe { load_u32_nc(p0.add(60)) };
                                                    if wt == (bp as u32) {
                                                        emit.push_60(iova0);
                                                        bp += 1;
                                                        sweep_drained += 1;
                                                        burst_added += 1;
                                                        cnt.u8_pkts += 1;
                                                    } else {
                                                        hit_miss = true;
                                                    }
                                                }
                                                if hit_miss {
                                                    break;
                                                }
                                            }
                                            cnt.rpcs_out += burst_added;
                                            if hold_batch_k > 0 {
                                                if emit.pending() > 0 {
                                                    if hold_first_tsc == 0 {
                                                        hold_first_tsc = cntvct_inline();
                                                    }
                                                    let should_flush = emit.pending() >= hold_batch_k
                                                        || cntvct_inline().wrapping_sub(hold_first_tsc) >= hold_timeout_ticks;
                                                    if should_flush {
                                                        let (pkts, calls, drops) = emit.flush();
                                                        cnt.eth_tx_pkts += pkts;
                                                        cnt.lmt_steorl_calls += calls;
                                                        cnt.eth_tx_drops += drops;
                                                        hold_first_tsc = 0;
                                                        let lane_win = (2048u64 / (n_bar4_lanes as u64))
                                                            .max(64)
                                                            .min((ring_slots as u64) / 2);
                                                        emit.wait_fc_ring_safe(ring_slots as u64, lane_win);
                                                    }
                                                }
                                            } else {
                                                if emit.pending() > 0 {
                                                    let (pkts, calls, drops) = emit.flush();
                                                    cnt.eth_tx_pkts += pkts;
                                                    cnt.lmt_steorl_calls += calls;
                                                    cnt.eth_tx_drops += drops;
                                                    let lane_win = (2048u64 / (n_bar4_lanes as u64))
                                                        .max(64)
                                                        .min((ring_slots as u64) / 2);
                                                    emit.wait_fc_ring_safe(ring_slots as u64, lane_win);
                                                }
                                                if hit_miss || sweep_drained == 0 {
                                                    in_burst = false;
                                                    consec_hits = 0;
                                                }
                                            }
                                            if sweep_drained > 0 {
                                                cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                            }
                                        }
                                        bar_pos[b] = bp;
                                    } else {
                                        // =====================================================
                                        // Multi-Lane Fan-In (`tx_fanin > 1`, e.g. `split_16_1` H=4)
                                        // Single `cntvct_inline()` per sweep, `B = 64` `vec4`!
                                        // =====================================================
                                        let per_lane_budget = (drain_budget / tx_fanin).max(8);
                                        if !in_burst {
                                            let mut found_hit = false;
                                            for step in 0..tx_fanin {
                                                let b = bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin);
                                                let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                                let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                                let bp = bar_pos[b];
                                                let idx0 = ((bp - 1) as usize) & ring_mask;
                                                let off0 = idx0 * bar4_stride;
                                                let wt = unsafe { load_u32_nc(ring_va.add(off0 + 60)) };
                                                if wt == (bp as u32) {
                                                    let t_l0 = cntvct_inline();
                                                    emit.push_60(ring_iova + off0 as u64);
                                                    bar_pos[b] = bp + 1;
                                                    sweep_drained += 1;
                                                    lane_prev_hits[b] = 1;
                                                    cnt.rpcs_out += 1;
                                                    cnt.u1_pkts += 1;
                                                    found_hit = true;
                                                    if consec_hits == 0 {
                                                        let (pkts, calls, drops) = emit.flush();
                                                        cnt.eth_tx_pkts += pkts;
                                                        cnt.lmt_steorl_calls += calls;
                                                        cnt.eth_tx_drops += drops;
                                                        consec_hits = 1;
                                                    } else {
                                                        consec_hits += 1;
                                                        in_burst = true;
                                                    }
                                                    cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                                    break;
                                                }
                                            }
                                            if !found_hit {
                                                consec_hits = 0;
                                            }
                                        }

                                        if in_burst {
                                            let t_s0 = cntvct_inline();
                                            let mut burst_added = 0usize;
                                            for step in 0..tx_fanin {
                                                let b = bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin);
                                                let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                                let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                                let mut bp = bar_pos[b];
                                                let mut lane_drained = 0usize;
                                                let prev_h = lane_prev_hits[b];
                                                let mut hit_miss = false;
                                                while lane_drained < per_lane_budget {
                                                    let idx0 = ((bp - 1) as usize) & ring_mask;
                                                    let off0 = idx0 * bar4_stride;
                                                    let p0 = unsafe { ring_va.add(off0) };
                                                    let iova0 = ring_iova + off0 as u64;
                                                    let rem = per_lane_budget - lane_drained;
                                                    let allow_u8 = bar4_stride == 128
                                                        && (prev_h >= 4 || lane_drained >= 4)
                                                        && idx0 + 8 <= ring_slots
                                                        && rem >= 8;
                                                    let allow_u4 = bar4_stride == 128
                                                        && (prev_h >= 1 || lane_drained >= 1)
                                                        && idx0 + 4 <= ring_slots
                                                        && rem >= 4;
                                                    if allow_u8 {
                                                        let ws = unsafe { load_8x_u32_stride128(p0.add(60)) };
                                                        for j in 0..8usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 128) as u64);
                                                                bp += 1;
                                                                lane_drained += 1;
                                                                burst_added += 1;
                                                                cnt.u8_pkts += 1;
                                                                if emit.is_full() {
                                                                    let (pkts, calls, drops) = emit.flush();
                                                                    cnt.eth_tx_pkts += pkts;
                                                                    cnt.lmt_steorl_calls += calls;
                                                                    cnt.eth_tx_drops += drops;
                                                                }
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else if allow_u4 {
                                                        let ws = unsafe { load_4x_u32_stride128(p0.add(60)) };
                                                        for j in 0..4usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 128) as u64);
                                                                bp += 1;
                                                                lane_drained += 1;
                                                                burst_added += 1;
                                                                cnt.u8_pkts += 1;
                                                                if emit.is_full() {
                                                                    let (pkts, calls, drops) = emit.flush();
                                                                    cnt.eth_tx_pkts += pkts;
                                                                    cnt.lmt_steorl_calls += calls;
                                                                    cnt.eth_tx_drops += drops;
                                                                }
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else {
                                                        let wt = unsafe { load_u32_nc(p0.add(60)) };
                                                        if wt == (bp as u32) {
                                                            emit.push_60(iova0);
                                                            bp += 1;
                                                            lane_drained += 1;
                                                            burst_added += 1;
                                                            cnt.u8_pkts += 1;
                                                            if emit.is_full() {
                                                                let (pkts, calls, drops) = emit.flush();
                                                                cnt.eth_tx_pkts += pkts;
                                                                cnt.lmt_steorl_calls += calls;
                                                                cnt.eth_tx_drops += drops;
                                                            }
                                                        } else {
                                                            hit_miss = true;
                                                        }
                                                    }
                                                    if hit_miss {
                                                        break;
                                                    }
                                                }
                                                bar_pos[b] = bp;
                                                lane_prev_hits[b] = lane_drained.min(255) as u8;
                                                sweep_drained += lane_drained;
                                            }
                                            cnt.rpcs_out += burst_added as u64;
                                            if emit.pending() > 0 {
                                                let (pkts, calls, drops) = emit.flush();
                                                cnt.eth_tx_pkts += pkts;
                                                cnt.lmt_steorl_calls += calls;
                                                cnt.eth_tx_drops += drops;
                                            }
                                            if sweep_drained > 0 {
                                                let lane_win = (2048u64 / (n_bar4_lanes as u64))
                                                    .max(64)
                                                    .min((ring_slots as u64) / 2);
                                                emit.wait_fc_ring_safe(ring_slots as u64, lane_win);
                                                cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_s0);
                                            } else {
                                                in_burst = false;
                                                consec_hits = 0;
                                            }
                                        }
                                        bar4_rr = bar4_lane_start + ((bar4_rr - bar4_lane_start + 1) % tx_fanin);
                                    }

                                    cnt.fc_gate_stalls = emit.fc_gate_stalls;
                                    if sweep_drained > 0 {
                                        cnt.bar4_busy_polls += 1;
                                        if eff_backoff_ns > 0 {
                                            backoff.on_hit(cntvct_inline());
                                        }
                                    } else {
                                        cnt.bar4_empty_polls += 1;
                                        if eff_backoff_ns > 0 {
                                            backoff.on_empty(cntvct_inline());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            });
            Ok(())
        })?;

        Ok(())
    }
}
