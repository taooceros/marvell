//! MRV-281 CN106 100GbE SmartNIC bridge for Faithful Ensō §7.3.3 Unmodified Upstream MICA2
//! (`mercury <-> CN106 <-> saturn`).
//!
//! Built on MRV-279 / MRV-280's decoupled `(N_rx, H, N_tx)` lock-free SPSC fan-out / fan-in:
//! - RX hot-loop: `cqe-direct-safe` + MRV-279 `as_slice() + clear()` bulk-free + `+2` prefetch,
//!   writing 1 or 2 SplitMix-sealed `64 B` `PEM0 WC` cells (`cell1` before `cell0`) into `saturn`
//!   `rx_zone[2 MiB .. 4 MiB)` with EREW-exact partition routing (`h_lane = pid % n_rx_lanes`).
//! - TX hot-loop (`bar4_stride = 128 B` = 1 CN106 TAD cache line):
//!   * `mrv275_sg2_u8` (`--tx-backend zc-sg2`): zero-writeback `load_8x_u64_stride128` (`MLP = 8`,
//!     ZERO payload reads by ARM core, ZERO `NC strb`) supporting BOTH `tiny` (`zc_lines = 1`,
//!     `tail_off = 56`, `28/36 B`) AND `small` (`zc_lines = 2`, `tail_off = 120`, `GET 92 B` at
//!     `slot_iova`, `SET 28 B` at `slot_iova + 64`) + `ZcLmtEmitter` `SG2 df=1` + `fc_mem` safety.
//!   * `mrv275_sg2` (`zc-sg2` with `FLAG_NEEDS_STRB`): single-variable `1x NC strb` ablation on
//!     `small` 2-line `GET` replies (`addr_dep_ptr` + `load/store_toggle_strb::<1>` + `dsb st`).
//!   * `nc_mrv272` (`--bar4-mode nc --poll-mode adapt-u4 --tx-backend lmt-hybrid`): `MT_NORMAL_NC`
//!     `load_4x64b_ldpq_regs` (`MLP = 4`) decoding mixed 1-cell (`SET` / `tiny GET`) and 2-cell
//!     (`small GET`) SplitMix BAR4 replies + ARM64 HW `crc32d` + `LmtEmitter`.
//!   * `wb_lmt` (`--bar4-mode wb --poll-mode u1 --tx-backend lmt-hybrid`): `Normal-WB + ldar` control.
//!   * `sdp_fair` (`--mode sdp`): fair async `sdp1-1` <-> `eth0` `mbuf` bridge (`112 B` `tiny` /
//!     `176 B` `small` SDP frames, `rx_poll_tail_off = 104 / 168`).
//! - Full CN106 TAD PMU (`PMU_SNAP`) + per-core `cntvct_el0` busy accounting + `--restore`.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv281_card runs on the aarch64 CN106 card");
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
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{
        Burst, CqePeekStats, Eal, EthStats, Mbuf, Mempool, Memzone, Port, PortStats, QueuePair,
        RxQueue, TxQueue, rdtsc_after_loads,
    };
    use dpdk_sys as ffi;
    use mrv195::{
        BAR4_CELL_STRIDE_DEFAULT, BAR4_TOTAL_RING_BYTES, CTRL_BAR4_STRIDE, CTRL_CARD_ACK_GEN,
        CTRL_CARD_CORES, CTRL_CARD_TX_CORES, CTRL_CREDIT_HYST, CTRL_HOST_READY_GEN,
        CTRL_RX_ZONE_IOVA, ETH_MBUF_BUF_SIZE, FastHist, MAX_CARD_LANES, MAX_DRAIN, ROCE_HDR_LEN,
        ROCE_ICRC_LEN, ROCE_UDP_PORT, RX_ZONE_BYTES, RoceTemplate, SDP_HDR_LEN, SDP_MBUF_BUF_SIZE,
        SDP_MTU, SDP_UDP_DST_PORT,
    };
    use mrv279::cn106::{
        LMT_RING_SLOTS, LmtEmitter, cntvct_inline, crc32d_hw, load_4x64b_ldpq_regs,
        load_64b_ldpq_regs, regs_to_words,
    };
    use mrv279::zc::cn106_zc::{
        AdaptiveBackoff, ZcLmtEmitter, addr_dep_ptr, load_4x_u64_stride, load_8x_u64_stride128,
        load_toggle_bytes, load_u64_nc, store_toggle_strb,
    };
    use mrv279::zc::{
        CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, CTRL_ZC_LINES, CTRL_ZC_MODE, FLAG_NEEDS_STRB,
        PEER_TABLE_OFF, SIGN_BIT, ZC_MODE_OFF, ZC_MODE_SG2, check_and_restore_toggles,
        pack_peer_sync, phase_bit_for_seq_slots, unpack_zc_tail,
    };
    use mrv279::{
        MAX_DECOUPLED_LANES, PaddedAtomicU64, bar4_cell_offset_decoupled, pack_roce_hdr64_apad2,
    };
    use mrv281::{
        MICA_CARD_SYNC_ADDR, MICA_HDR_CLASSES, MICA_TX_LEN_SET_REP, MICA_TX_LEN_SMALL_GET_REP,
        MICA_TX_LEN_TINY_GET_REP, MICA_WIRE_HDR_BYTES, MicaProfile, OP_NET, OP_PROBE,
        pack_mica_rx_cells, partition_id_for_hash, pay_len_for_sz_cls, probe_cookie,
        rx_ring_offset_m281, sz_cls_for_tx_len, unpack_bar4_meta, unpack_mica_meta,
        unpack_seq_meta, verify_bar4_cell0, verify_bar4_cell1,
    };
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT, SLOT_BYTES};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::rt::lock_all_memory;

    const ETH_RX_DESC: u16 = 2048;
    const ETH_TX_DESC_MBUF: u16 = 2048;
    const ETH_TX_DESC_LMT: u16 = 1024; // Strictly < LMT_RING_SLOTS (2048)
    const SDP_DESC: u16 = 2048;
    const MAX_PEERS: usize = 16;

    // 16 threads x 64 sampled slots = 1024 x 128 B = 128 KiB (zero cross-core false sharing)
    const TIMING_SLOTS: usize = 1024;
    #[inline(always)]
    fn should_sample_t0(rpc_seq: u64) -> bool {
        (rpc_seq & 63) == 0
    }
    #[inline(always)]
    fn timing_index(rpc_seq: u64) -> usize {
        let tid = ((rpc_seq >> 34) & 0xf) as usize;
        let slot = ((rpc_seq >> 6) & 63) as usize;
        (tid << 6) | slot
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Sdp,
        Direct,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum ProfileArg {
        Tiny,
        Small,
    }

    impl From<ProfileArg> for MicaProfile {
        fn from(p: ProfileArg) -> Self {
            match p {
                ProfileArg::Tiny => MicaProfile::Tiny,
                ProfileArg::Small => MicaProfile::Small,
            }
        }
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
    enum PollMode {
        U1,
        AdaptU4,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum TxBackend {
        Mbuf,
        LmtHybrid,
        ZcSg2,
    }

    impl TxBackend {
        #[inline(always)]
        fn is_zc(self) -> bool {
            self == TxBackend::ZcSg2
        }
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,
        #[arg(long, value_enum, default_value_t = ProfileArg::Tiny)]
        profile: ProfileArg,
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
        #[arg(long, value_enum, default_value_t = PollMode::AdaptU4)]
        poll_mode: PollMode,
        #[arg(long, value_enum, default_value_t = TxBackend::ZcSg2)]
        tx_backend: TxBackend,
        #[arg(long, default_value_t = 32)]
        dyn_max: usize,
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
        #[arg(long, default_value = MICA_CARD_SYNC_ADDR)]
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
    // Per-core stats & peer templates (3 size classes: 24 B SET / 32 B tiny GET / 88 B small GET)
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
        bar4_tear_retries: u64,
        eth_tx_drops: u64,
        sdp_tx_drops: u64,
        probes: u64,
        bar4_empty_polls: u64,
        bar4_busy_polls: u64,
        lmt_steorl_calls: u64,
        u4_pkts: u64,
        u1_pkts: u64,
        strb_pkts: u64,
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
            self.bar4_tear_retries += o.bar4_tear_retries;
            self.eth_tx_drops += o.eth_tx_drops;
            self.sdp_tx_drops += o.sdp_tx_drops;
            self.probes += o.probes;
            self.bar4_empty_polls += o.bar4_empty_polls;
            self.bar4_busy_polls += o.bar4_busy_polls;
            self.lmt_steorl_calls += o.lmt_steorl_calls;
            self.u4_pkts += o.u4_pkts;
            self.u1_pkts += o.u1_pkts;
            self.strb_pkts += o.strb_pkts;
            self.fc_gate_stalls += o.fc_gate_stalls;
            self.rx_busy_tsc += o.rx_busy_tsc;
            self.tx_busy_tsc += o.tx_busy_tsc;
            if o.wall_tsc > self.wall_tsc {
                self.wall_tsc = o.wall_tsc;
            }
            self.cqe.peek_empty += o.cqe.peek_empty;
            self.cqe.peek_hit += o.cqe.peek_hit;
            self.cqe.ldadda_calls += o.cqe.ldadda_calls;
            self.cqe.pkts_popped += o.cqe.pkts_popped;
            self.cqe.w9_wait_retries += o.cqe.w9_wait_retries;
            self.cqe.watchdog_ldadda += o.cqe.watchdog_ldadda;
            self.cqe.watchdog_head_mismatch += o.cqe.watchdog_head_mismatch;
            self.cqe.err_pkts_freed += o.cqe.err_pkts_freed;
            self.cqe.mseg_pkts += o.cqe.mseg_pkts;
            self.cqe.fallback_ldadda += o.cqe.fallback_ldadda;
        }
    }

    #[derive(Clone, Copy)]
    struct ClientPeer {
        mac: [u8; 6],
        ip: [u8; 4],
        qpn: u32,
        tpl: [RoceTemplate; MICA_HDR_CLASSES],
        hdr64: [[u64; 8]; MICA_HDR_CLASSES],
    }

    impl ClientPeer {
        fn new(card_mac: [u8; 6], card_ip: [u8; 4], mac: [u8; 6], ip: [u8; 4], qpn: u32) -> Self {
            let t0 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, pay_len_for_sz_cls(0));
            let t1 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, pay_len_for_sz_cls(1));
            let t2 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, pay_len_for_sz_cls(2));
            let h0 = pack_roce_hdr64_apad2(&t0.hdr);
            let h1 = pack_roce_hdr64_apad2(&t1.hdr);
            let h2 = pack_roce_hdr64_apad2(&t2.hdr);
            ClientPeer {
                mac,
                ip,
                qpn,
                tpl: [t0, t1, t2],
                hdr64: [h0, h1, h2],
            }
        }
    }

    struct Shared {
        n_cores: usize,
        quit: AtomicBool,
        cmd_word: AtomicU64,
        done_cnt: AtomicU64,
        cmd_lock: Mutex<()>,
        per_core_snap: Mutex<Vec<CoreSnapshot>>,
        per_core_hist: Mutex<Vec<FastHist>>,
        peers: Mutex<[Option<ClientPeer>; MAX_PEERS]>,
        peer_gen: AtomicU64,
        host_gen: AtomicU64,
        host_retarget_done: AtomicU64,
        host_rx_iova: AtomicU64,
        credit_hyst: AtomicU64,
        bar4_stride: AtomicU64,
        zc_mode: AtomicU64,
        zc_lines: AtomicU64,
        host_rx_lanes: AtomicU64,
        host_bar4_lanes: AtomicU64,
        hdr_mz_ptr: usize,
        hdr_mz_iova: u64,
        card_mac: [u8; 6],
        card_ip: [u8; 4],
        host_t0: Vec<PaddedAtomicU64>,
    }

    impl Shared {
        fn new(
            n_cores: usize,
            n_rx: usize,
            n_tx: usize,
            card_mac: [u8; 6],
            card_ip: [u8; 4],
            hdr_mz_ptr: usize,
            hdr_mz_iova: u64,
        ) -> Self {
            Shared {
                n_cores,
                quit: AtomicBool::new(false),
                cmd_word: AtomicU64::new(0),
                done_cnt: AtomicU64::new(0),
                cmd_lock: Mutex::new(()),
                per_core_snap: Mutex::new(vec![CoreSnapshot::default(); n_cores]),
                per_core_hist: Mutex::new((0..n_cores).map(|_| FastHist::new()).collect()),
                peers: Mutex::new([None; MAX_PEERS]),
                peer_gen: AtomicU64::new(0),
                host_gen: AtomicU64::new(0),
                host_retarget_done: AtomicU64::new(0),
                host_rx_iova: AtomicU64::new(0),
                credit_hyst: AtomicU64::new(8),
                bar4_stride: AtomicU64::new(BAR4_CELL_STRIDE_DEFAULT as u64),
                zc_mode: AtomicU64::new(ZC_MODE_OFF),
                zc_lines: AtomicU64::new(1),
                host_rx_lanes: AtomicU64::new(n_rx as u64),
                host_bar4_lanes: AtomicU64::new(n_tx as u64),
                hdr_mz_ptr,
                hdr_mz_iova,
                card_mac,
                card_ip,
                host_t0: (0..TIMING_SLOTS).map(|_| PaddedAtomicU64::new(0)).collect(),
            }
        }

        fn register_peer(
            &self,
            tid: usize,
            mac: [u8; 6],
            ip: [u8; 4],
            qpn: u32,
            wc_ptr: *mut u8,
        ) -> (ClientPeer, u64) {
            let idx = tid & (MAX_PEERS - 1);
            let mut g = self.peers.lock().unwrap();
            if let Some(existing) = g[idx] {
                if existing.qpn == qpn && existing.mac == mac && existing.ip == ip {
                    return (existing, self.peer_gen.load(Ordering::Acquire));
                }
            }
            let p = ClientPeer::new(self.card_mac, self.card_ip, mac, ip, qpn);
            g[idx] = Some(p);
            if self.hdr_mz_ptr != 0 {
                let base = self.hdr_mz_ptr as *mut u8;
                unsafe {
                    for cls in 0..MICA_HDR_CLASSES {
                        let off = (idx * MICA_HDR_CLASSES + cls) * 64;
                        std::ptr::copy_nonoverlapping(p.tpl[cls].hdr.as_ptr(), base.add(off), ROCE_HDR_LEN);
                    }
                    std::arch::asm!("dmb ishst", options(nostack, preserves_flags));
                }
            }
            let new_gen = self.peer_gen.fetch_add(1, Ordering::AcqRel) + 1;
            if !wc_ptr.is_null() {
                let rec = pack_peer_sync(new_gen, self.card_mac, self.card_ip, mac, ip, qpn);
                unsafe {
                    store64_gathered(wc_ptr.add(PEER_TABLE_OFF + idx * 64), &rec);
                    std::arch::asm!("dsb st", options(nostack, preserves_flags));
                }
            }
            (p, new_gen)
        }

        fn run_cmd(&self, cmd: u64) -> Option<(CoreSnapshot, FastHist, Vec<CoreSnapshot>)> {
            let _g = self.cmd_lock.lock().unwrap();
            let prev = self.cmd_word.load(Ordering::Relaxed) >> 4;
            let next_gen = prev + 1;
            self.done_cnt.store(0, Ordering::Release);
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
                let hists = self.per_core_hist.lock().unwrap();
                let mut merged = FastHist::new();
                for h in hists.iter() {
                    merged.merge_from(h);
                }
                Some((tot, merged, snaps))
            } else {
                Some((CoreSnapshot::default(), FastHist::new(), Vec::new()))
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Bar4CellPoll {
        Empty,
        Torn,
        Ready([u64; 8]),
    }

    #[inline(always)]
    unsafe fn decode_bar4_cell0_regs(
        qs: [std::arch::aarch64::uint64x2_t; 4],
        bar_pos: u64,
    ) -> Bar4CellPoll {
        let w = unsafe { regs_to_words(qs) };
        if ((w[6] >> 32) as u32) != (bar_pos as u32) {
            return Bar4CellPoll::Empty;
        }
        if !verify_bar4_cell0(&w, bar_pos) {
            return Bar4CellPoll::Torn;
        }
        Bar4CellPoll::Ready(w)
    }

    #[inline(always)]
    unsafe fn decode_bar4_cell1_regs(
        qs: [std::arch::aarch64::uint64x2_t; 4],
        bar_pos: u64,
    ) -> Bar4CellPoll {
        let w = unsafe { regs_to_words(qs) };
        if w[6] != bar_pos {
            return Bar4CellPoll::Empty;
        }
        if !verify_bar4_cell1(&w, bar_pos) {
            return Bar4CellPoll::Torn;
        }
        Bar4CellPoll::Ready(w)
    }

    #[inline(always)]
    unsafe fn poll_bar4_cell0_nc(ptr: *const u8, bar_pos: u64) -> Bar4CellPoll {
        unsafe { decode_bar4_cell0_regs(load_64b_ldpq_regs(ptr), bar_pos) }
    }

    #[inline(always)]
    unsafe fn poll_bar4_cell1_nc(ptr: *const u8, bar_pos: u64) -> Bar4CellPoll {
        unsafe { decode_bar4_cell1_regs(load_64b_ldpq_regs(ptr), bar_pos) }
    }

    #[inline(always)]
    unsafe fn poll_bar4_cell0_wb(ptr: *const u8, bar_pos: u64) -> Bar4CellPoll {
        let p = ptr.cast::<AtomicU64>();
        let w6 = unsafe { (*p.add(6)).load(Ordering::Acquire) };
        if ((w6 >> 32) as u32) != (bar_pos as u32) {
            return Bar4CellPoll::Empty;
        }
        let mut w = [0u64; 8];
        w[6] = w6;
        w[7] = unsafe { (*p.add(7)).load(Ordering::Acquire) };
        for i in 0..6 {
            w[i] = unsafe { (*p.add(i)).load(Ordering::Acquire) };
        }
        if !verify_bar4_cell0(&w, bar_pos) {
            return Bar4CellPoll::Torn;
        }
        Bar4CellPoll::Ready(w)
    }

    #[inline(always)]
    unsafe fn poll_bar4_cell1_wb(ptr: *const u8, bar_pos: u64) -> Bar4CellPoll {
        let p = ptr.cast::<AtomicU64>();
        let w6 = unsafe { (*p.add(6)).load(Ordering::Acquire) };
        if w6 != bar_pos {
            return Bar4CellPoll::Empty;
        }
        let mut w = [0u64; 8];
        w[6] = w6;
        w[7] = unsafe { (*p.add(7)).load(Ordering::Acquire) };
        for i in 0..6 {
            w[i] = unsafe { (*p.add(i)).load(Ordering::Acquire) };
        }
        if !verify_bar4_cell1(&w, bar_pos) {
            return Bar4CellPoll::Torn;
        }
        Bar4CellPoll::Ready(w)
    }

    #[inline(always)]
    const fn sz_cls_for_rep_len(rep_len: usize) -> usize {
        match rep_len {
            24 => 0,
            32 => 1,
            88 => 2,
            _ => 0,
        }
    }

    /// Stage 1 MICA2 wire reply (`24 B` SET / `32 B` tiny GET / `88 B` small GET) into core-private
    /// L2-hot LMT staging ring, computing RoCEv2 ICRC via ARM64 hardware `crc32d` directly from regs.
    #[inline(always)]
    unsafe fn stage_mica_lmt_hybrid(
        lmt: &mut LmtEmitter,
        peer: &ClientPeer,
        w0: &[u64; 8],
        w1_opt: Option<&[u64; 8]>,
        rep_len: usize,
    ) {
        let (slot_va, slot_iova) = lmt.alloc_ring_slot();
        let sz_cls = sz_cls_for_rep_len(rep_len);
        let p64 = slot_va.cast::<u64>();
        unsafe {
            match sz_cls {
                0 => {
                    // 24 B SET reply + 4 B ICRC = 28 B
                    p64.write(w0[0]);
                    p64.add(1).write(w0[1]);
                    p64.add(2).write(w0[2]);
                    let mut crc = peer.tpl[0].crc_seed;
                    crc = crc32d_hw(crc, w0[0]);
                    crc = crc32d_hw(crc, w0[1]);
                    crc = crc32d_hw(crc, w0[2]);
                    slot_va.add(24).cast::<u32>().write_unaligned(!crc);
                    lmt.push_hybrid_roce(&peer.hdr64[0], slot_iova, MICA_TX_LEN_SET_REP);
                }
                1 => {
                    // 32 B tiny GET reply + 4 B ICRC = 36 B
                    p64.write(w0[0]);
                    p64.add(1).write(w0[1]);
                    p64.add(2).write(w0[2]);
                    p64.add(3).write(w0[3]);
                    let mut crc = peer.tpl[1].crc_seed;
                    crc = crc32d_hw(crc, w0[0]);
                    crc = crc32d_hw(crc, w0[1]);
                    crc = crc32d_hw(crc, w0[2]);
                    crc = crc32d_hw(crc, w0[3]);
                    slot_va.add(32).cast::<u32>().write_unaligned(!crc);
                    lmt.push_hybrid_roce(&peer.hdr64[1], slot_iova, MICA_TX_LEN_TINY_GET_REP);
                }
                _ => {
                    // 88 B small GET reply (48 B cell0 + 40 B cell1) + 4 B ICRC = 92 B
                    let w1 = w1_opt.unwrap();
                    p64.write(w0[0]);
                    p64.add(1).write(w0[1]);
                    p64.add(2).write(w0[2]);
                    p64.add(3).write(w0[3]);
                    p64.add(4).write(w0[4]);
                    p64.add(5).write(w0[5]);
                    p64.add(6).write(w1[0]);
                    p64.add(7).write(w1[1]);
                    p64.add(8).write(w1[2]);
                    p64.add(9).write(w1[3]);
                    p64.add(10).write(w1[4]);
                    let mut crc = peer.tpl[2].crc_seed;
                    crc = crc32d_hw(crc, w0[0]);
                    crc = crc32d_hw(crc, w0[1]);
                    crc = crc32d_hw(crc, w0[2]);
                    crc = crc32d_hw(crc, w0[3]);
                    crc = crc32d_hw(crc, w0[4]);
                    crc = crc32d_hw(crc, w0[5]);
                    crc = crc32d_hw(crc, w1[0]);
                    crc = crc32d_hw(crc, w1[1]);
                    crc = crc32d_hw(crc, w1[2]);
                    crc = crc32d_hw(crc, w1[3]);
                    crc = crc32d_hw(crc, w1[4]);
                    slot_va.add(88).cast::<u32>().write_unaligned(!crc);
                    lmt.push_hybrid_roce(&peer.hdr64[2], slot_iova, MICA_TX_LEN_SMALL_GET_REP);
                }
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
        prof: MicaProfile,
        rx_mode: RxMode,
        bar4_mode: Bar4Mode,
        poll_mode: PollMode,
        tx_backend: TxBackend,
        dyn_max: usize,
        n_cores: usize,
        n_rx: usize,
        n_tx: usize,
        n_rx_lanes: usize,
        n_bar4_lanes: usize,
        split_rx: usize,
        rx_opt: bool,
        bar4_backoff_ns: u64,
        tsc_hz: f64,
        tot: &CoreSnapshot,
        hist: &FastHist,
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
        let u4_pct = if tot.u4_pkts + tot.u1_pkts > 0 {
            100.0 * (tot.u4_pkts as f64) / ((tot.u4_pkts + tot.u1_pkts) as f64)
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
            "{{\"mode\":\"{:?}\",\"profile\":\"{}\",\"rx_mode\":\"{:?}\",\"bar4_mode\":\"{:?}\",\"poll_mode\":\"{:?}\",\"tx_backend\":\"{:?}\",\
             \"dyn_max\":{},\"n_cores\":{},\"n_rx\":{},\"n_tx\":{},\"n_rx_lanes\":{},\"n_bar4_lanes\":{},\"split\":{},\"rx_opt\":{},\
             \"wall_s\":{:.6},\"rx_busy_pct_avg\":{:.2},\"tx_busy_pct_avg\":{:.2},\"bar4_backoff_ns\":{},\"fc_gate_stalls\":{},\
             \"eth_rx_pkts\":{},\"eth_tx_pkts\":{},\"rpcs_in\":{},\"rpcs_out\":{},\
             \"bar4_empty_polls\":{},\"bar4_busy_polls\":{},\"lmt_steorl_calls\":{},\"avg_lmt_batch\":{:.2},\
             \"u4_pkts\":{},\"u1_pkts\":{},\"u4_pct\":{:.2},\"strb_pkts\":{},\
             \"per_core_in\":[{}],\"per_core_out\":[{}],\"per_core_bar4_empty\":[{}],\"per_core_bar4_busy\":[{}],\
             \"per_core_rx_busy_pct\":[{}],\"per_core_tx_busy_pct\":[{}],\
             \"bad_wire\":{},\"bad_host\":{},\"torn_bar4\":{},\"bar4_tear_retries\":{},\"dma_failed\":0,\
             \"eth_tx_drops\":{},\"sdp_tx_drops\":{},\"probes\":{},\
             \"cqe_peek_empty\":{},\"cqe_peek_hit\":{},\"cqe_ldadda\":{},\"cqe_pkts\":{},\
             \"host_rt_cnt\":{},\"host_rt_p50_us\":{:.3},\"host_rt_p99_us\":{:.3},\"host_rt_mean_us\":{:.3},\
             \"eth_ipackets\":{},\"eth_opackets\":{},\"eth_ibytes\":{},\"eth_obytes\":{},\
             \"eth_imissed\":{},\"eth_ierrors\":{},\"eth_oerrors\":{},\"eth_rx_nombuf\":{},\
             \"eth_xstats\":{{{}}}{}}}",
            mode, prof.name(), rx_mode, bar4_mode, poll_mode, tx_backend,
            dyn_max, n_cores, n_rx, n_tx, n_rx_lanes, n_bar4_lanes, split_rx > 0, rx_opt,
            wall_s, rx_busy_pct_avg, tx_busy_pct_avg, bar4_backoff_ns, tot.fc_gate_stalls,
            tot.eth_rx_pkts, tot.eth_tx_pkts, tot.rpcs_in, tot.rpcs_out,
            tot.bar4_empty_polls, tot.bar4_busy_polls, tot.lmt_steorl_calls, avg_lmt_batch,
            tot.u4_pkts, tot.u1_pkts, u4_pct, tot.strb_pkts,
            per_core_in.join(","), per_core_out.join(","), per_core_b4e.join(","), per_core_b4b.join(","),
            per_core_rx_pct.join(","), per_core_tx_pct.join(","),
            tot.bad_wire, tot.bad_host, tot.torn_bar4, tot.bar4_tear_retries,
            tot.eth_tx_drops, tot.sdp_tx_drops, tot.probes,
            tot.cqe.peek_empty, tot.cqe.peek_hit, tot.cqe.ldadda_calls, tot.cqe.pkts_popped,
            hist.count(), hist.pct_us(0.50), hist.pct_us(0.99), hist.mean_us(),
            est.ipackets, est.opackets, est.ibytes, est.obytes,
            est.imissed, est.ierrors, est.oerrors, est.rx_nombuf,
            exs, sdp_str
        )
    }

    #[inline(always)]
    fn parse_roce_packet(frame: &[u8]) -> Option<([u8; 6], [u8; 4], u32, &[u8])> {
        if frame.len() < ROCE_HDR_LEN + MICA_WIRE_HDR_BYTES + ROCE_ICRC_LEN {
            return None;
        }
        if frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
            return None;
        }
        let dport = u16::from_be_bytes([frame[36], frame[37]]);
        if dport != ROCE_UDP_PORT {
            return None;
        }
        if frame[42] != 0x64 {
            return None;
        }
        let udp_len = u16::from_be_bytes([frame[38], frame[39]]) as usize;
        if udp_len < 8 + 12 + 8 + MICA_WIRE_HDR_BYTES + ROCE_ICRC_LEN {
            return None;
        }
        let payload_len = udp_len - 8 - 12 - 8 - ROCE_ICRC_LEN;
        let payload_end = ROCE_HDR_LEN + payload_len;
        if payload_end + ROCE_ICRC_LEN > frame.len() {
            return None;
        }
        let mut src_mac = [0u8; 6];
        src_mac.copy_from_slice(&frame[6..12]);
        let mut src_ip = [0u8; 4];
        src_ip.copy_from_slice(&frame[26..30]);
        let src_qpn = u32::from_be_bytes([0, frame[59], frame[60], frame[61]]);
        Some((src_mac, src_ip, src_qpn, &frame[ROCE_HDR_LEN..payload_end]))
    }

    #[inline(always)]
    fn build_roce_tx_mbuf<'e>(
        pool: &Mempool<'e>,
        peer: &ClientPeer,
        payload: &[u8],
    ) -> Option<Mbuf<'e>> {
        let sz_cls = sz_cls_for_rep_len(payload.len());
        let exp_len = pay_len_for_sz_cls(sz_cls);
        if payload.len() != exp_len {
            return None;
        }
        let tpl = &peer.tpl[sz_cls];
        let mut m = pool.alloc()?;
        let total = ROCE_HDR_LEN + exp_len + ROCE_ICRC_LEN;
        let dst = m.append(total as u16)?;
        dst[..ROCE_HDR_LEN].copy_from_slice(&tpl.hdr);
        dst[ROCE_HDR_LEN..ROCE_HDR_LEN + exp_len].copy_from_slice(payload);
        let icrc = tpl.icrc(&dst[ROCE_HDR_LEN..ROCE_HDR_LEN + exp_len]);
        dst[ROCE_HDR_LEN + exp_len..total].copy_from_slice(&icrc.to_le_bytes());
        Some(m)
    }

    #[inline(always)]
    fn flush_qp<'e>(qp: &mut QueuePair<'_, 'e>, burst: &mut Burst<'e, MAX_DRAIN>, drops: &mut u64) {
        let mut retries = 0u32;
        while !burst.is_empty() {
            let sent = qp.tx(burst);
            if sent == 0 {
                retries += 1;
                if retries > 200_000 {
                    *drops += burst.len() as u64;
                    burst.clear();
                    break;
                }
            }
        }
    }

    #[inline(always)]
    fn flush_txq<'e>(tq: &mut TxQueue<'_, 'e>, burst: &mut Burst<'e, MAX_DRAIN>, drops: &mut u64) {
        let mut retries = 0u32;
        while !burst.is_empty() {
            let sent = tq.tx(burst);
            if sent == 0 {
                retries += 1;
                if retries > 200_000 {
                    *drops += burst.len() as u64;
                    burst.clear();
                    break;
                }
            }
        }
    }

    fn build_sdp_hdr(dst_mac: [u8; 6], src_mac: [u8; 6], core_id: usize, payload_len: usize) -> [u8; SDP_HDR_LEN] {
        let mut hdr = [0u8; SDP_HDR_LEN];
        hdr[0..6].copy_from_slice(&dst_mac);
        hdr[6..12].copy_from_slice(&src_mac);
        hdr[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip_tot = (20 + 8 + 6 + payload_len) as u16;
        hdr[14] = 0x45;
        hdr[15] = 0x00;
        hdr[16..18].copy_from_slice(&ip_tot.to_be_bytes());
        hdr[18..20].copy_from_slice(&0x2810u16.to_be_bytes());
        hdr[20..22].copy_from_slice(&0x4000u16.to_be_bytes());
        hdr[22] = 64;
        hdr[23] = 17;
        hdr[26..30].copy_from_slice(&[10, 10, 200, 2]);
        hdr[30..34].copy_from_slice(&[10, 10, 200, 1]);
        let sport = (5000 + core_id as u16).to_be_bytes();
        let dport = SDP_UDP_DST_PORT.to_be_bytes();
        let ulen = (8 + 6 + payload_len) as u16;
        hdr[34..36].copy_from_slice(&sport);
        hdr[36..38].copy_from_slice(&dport);
        hdr[38..40].copy_from_slice(&ulen.to_be_bytes());
        hdr
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum WorkerRole {
        Mixed(usize),
        Rx(usize),
        Tx(usize),
    }

    struct WorkerInput<'p, 'e> {
        role: WorkerRole,
        eth_rxq: Option<RxQueue<'p, 'e>>,
        eth_txq: TxQueue<'p, 'e>,
        sdp_qp: Option<QueuePair<'p, 'e>>,
        wc_win: Option<OutboundWindow>,
        lmt_ring_ptr: usize,
        lmt_ring_iova: u64,
        lmt_ring_stride: usize,
    }

    unsafe impl Send for WorkerInput<'_, '_> {}

    pub fn main() -> Result<(), Box<dyn Error>> {
        let mut raw_args: Vec<String> = std::env::args().collect();
        let dash = raw_args.iter().position(|a| a == "--");
        let (eal_args, app_args) = match dash {
            Some(i) => (
                raw_args[..i].to_vec(),
                std::iter::once(raw_args[0].clone()).chain(raw_args.drain(i + 1..)).collect(),
            ),
            None => (vec![raw_args[0].clone()], raw_args),
        };
        let args = Args::parse_from(app_args);

        if args.restore {
            let changed = restore_defaults(SLOT)?;
            println!("restored: {:?}", changed);
            return Ok(());
        }

        let prof: MicaProfile = args.profile.into();
        let sdp_pay_bytes = prof.sdp_pay_bytes();
        let sdp_tail_off = sdp_pay_bytes - 8;
        let is_small_prof = prof == MicaProfile::Small;

        let (eal, _) = Eal::init(eal_args)?;
        let _ = lock_all_memory();
        let n_cores = eal.lcores();
        let split_rx = args.split_rx;
        let (n_rx, n_tx) = if split_rx == 0 {
            if !matches!(n_cores, 1 | 2 | 4 | 8) {
                return Err(format!("mixed mode requires 1/2/4/8 lcores, got {n_cores}").into());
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
            if !matches!(nr, 1 | 2 | 4 | 8) || !matches!(nt, 1 | 2 | 4 | 8) {
                return Err(format!("split mode requires n_rx and n_tx in {{1,2,4,8}}, got {nr} RX + {nt} TX").into());
            }
            (nr, nt)
        };
        if n_rx > MAX_CARD_LANES || n_tx > MAX_CARD_LANES {
            return Err(format!("n_rx={n_rx} n_tx={n_tx} exceeds MAX_CARD_LANES={MAX_CARD_LANES}").into());
        }
        let tsc_hz = eal.tsc_hz() as f64;
        let ticks_to_ns = 1e9 / tsc_hz;

        let tad_pmu = Arc::new(TadPmu::open()?);

        // 1. Physical 100GbE `eth0`
        let eth_id = Port::by_name(&eal, &args.eth_dev)?;
        let eth_sock = Port::socket_of(&eal, eth_id);
        let eth_rx_q = n_rx as u16;
        let eth_tx_q = if split_rx > 0 { (n_tx + n_rx) as u16 } else { n_cores as u16 };
        let eth_pool_sz = (16384 * (n_rx.max(n_tx) as u32)).min(65535);
        let eth_pool = Mempool::new_with_buf_size(&eal, "m281_eth_pool", eth_pool_sz, ETH_MBUF_BUF_SIZE, eth_sock)?;

        let tx_offloads = match args.tx_backend {
            TxBackend::LmtHybrid | TxBackend::ZcSg2 => unsafe { ffi::dpdk_sys_tx_offload_multi_segs() },
            TxBackend::Mbuf => 0,
        };
        let eth_tx_desc = if args.tx_backend == TxBackend::Mbuf {
            ETH_TX_DESC_MBUF
        } else {
            ETH_TX_DESC_LMT
        };
        let mut eth_port = Port::start_with_opts_rss_asym_ex(
            &eal,
            eth_id,
            &eth_pool,
            eth_rx_q,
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
        let card_ip: [u8; 4] = [10, 10, 100, 2];

        // 16 peers x 3 size classes x 64 B = 3072 B (fits cleanly in 4096 B contiguous Memzone)
        let hdr_mz = Memzone::reserve_contiguous(&eal, "m281_hdrs", 4096, eth_sock, 4096)?;
        unsafe { std::ptr::write_bytes(hdr_mz.as_ptr(), 0, 4096) };
        let shared = Arc::new(Shared::new(
            n_cores,
            n_rx,
            n_tx,
            card_mac,
            card_ip,
            hdr_mz.as_ptr() as usize,
            hdr_mz.iova(),
        ));
        {
            let sh = Arc::clone(&shared);
            ctrlc::set_handler(move || sh.quit.store(true, Ordering::Relaxed))?;
        }

        // 2. Optional `sdp1-1`
        let sdp_pool: Option<Mempool<'_>>;
        let mut sdp_port: Option<Port<'_>>;
        let sdp_card_mac: [u8; 6];
        if args.mode == Mode::Sdp {
            let sdp_id = Port::by_name(&eal, &args.sdp_dev)?;
            let sdp_sock = Port::socket_of(&eal, sdp_id);
            let sp = Mempool::new_with_buf_size(&eal, "m281_sdp_pool", 16384, SDP_MBUF_BUF_SIZE, sdp_sock)?;
            let port = Port::start_with_opts_rss(
                &eal,
                sdp_id,
                &sp,
                n_cores as u16,
                SDP_DESC,
                SDP_DESC,
                Some(SDP_MTU),
                !args.no_sdp_rss && n_cores > 1,
            )?;
            port.promiscuous()?;
            sdp_card_mac = port.mac();
            sdp_port = Some(port);
            sdp_pool = Some(sp);
        } else {
            sdp_card_mac = [0x02, 0x28, 0x01, 0x00, 0x00, 0x02];
            sdp_port = None;
            sdp_pool = None;
        }

        // 3. Per-TX-lane L2-hot LMT staging ring (`128 B` stride x 2048 slots = 256 KiB per TX core)
        let lmt_ring_stride: usize = 128;
        let mut lmt_mzs: Vec<Memzone<'_>> = Vec::with_capacity(n_tx);
        for c in 0..n_tx {
            let lmz = Memzone::reserve_contiguous(
                &eal,
                &format!("m281_lmt_{c}"),
                LMT_RING_SLOTS * lmt_ring_stride,
                eth_sock,
                4096,
            )?;
            unsafe { std::ptr::write_bytes(lmz.as_ptr(), 0, LMT_RING_SLOTS * lmt_ring_stride) };
            lmt_mzs.push(lmz);
        }

        // 4. DirectPush BAR4 + PEM0 WC windows
        let bar4_mz: Option<Memzone<'_>>;
        let _bar4_win: Option<Bar4Window>;
        let _bar4_nc: Option<testbed::bar4_nc::Bar4NcMapping>;
        let mut wc_wins: Vec<Option<OutboundWindow>> = (0..n_cores).map(|_| None).collect();

        if args.mode == Mode::Direct {
            let mz = Memzone::reserve_contiguous(&eal, "m281_bar4", SLOT_BYTES, eth_sock, SLOT_BYTES as u32)?;
            unsafe {
                std::ptr::write_bytes(mz.as_ptr(), 0, SLOT_BYTES);
                mz.as_ptr().add(READY_OFFSET).cast::<u64>().write_volatile(READY);
                mz.as_ptr().add(NONCE_OFFSET).cast::<u64>().write_volatile(0);
                mz.as_ptr().add(CTRL_CARD_CORES).cast::<u64>().write_volatile(n_rx as u64);
                mz.as_ptr().add(CTRL_CARD_TX_CORES).cast::<u64>().write_volatile(n_tx as u64);
            }
            let pa = mz.phys_addr().ok_or("rte_mem_virt2phy failed on BAR4 memzone")?;
            let bw = Bar4Window::claim(SLOT, pa)?;
            let n_wc = if split_rx == 0 {
                n_cores.min(8)
            } else {
                n_rx.min(8)
            };
            for r in 0..n_wc {
                wc_wins[r] = Some(OutboundWindow::claim(255 - r, args.host_pf, args.host_vf, !args.no_wc)?);
            }
            bar4_mz = Some(mz);
            _bar4_win = Some(bw);
            _bar4_nc = if args.bar4_mode == Bar4Mode::Nc {
                let nc = testbed::bar4_nc::Bar4NcMapping::open_and_map(
                    &args.bar4_nc_dev,
                    bar4_mz.as_ref().unwrap().as_ptr(),
                    pa,
                )?;
                eprintln!("mrv281_card: BAR4 ring mapped MT_NORMAL_NC (par={:#018x})", nc.par_el1);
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
        let poll_mode = args.poll_mode;
        let tx_backend = args.tx_backend;
        let dyn_max = match tx_backend {
            TxBackend::ZcSg2 => args.dyn_max.clamp(1, 32),
            _ => args.dyn_max.clamp(1, 16),
        };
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

        let mut inputs: Vec<WorkerInput<'_, '_>> = Vec::with_capacity(n_cores);
        if split_rx == 0 {
            let mut rx_it = eth_rxqs.drain(..);
            let mut tx_it = eth_txqs.drain(..);
            for c in 0..n_cores {
                inputs.push(WorkerInput {
                    role: WorkerRole::Mixed(c),
                    eth_rxq: Some(rx_it.next().unwrap()),
                    eth_txq: tx_it.next().unwrap(),
                    sdp_qp: sdp_qps_opt[c].take(),
                    wc_win: wc_wins[c].take(),
                    lmt_ring_ptr: lmt_mzs[c].as_ptr() as usize,
                    lmt_ring_iova: lmt_mzs[c].iova(),
                    lmt_ring_stride,
                });
            }
        } else {
            let mut probe_txqs = eth_txqs.split_off(n_tx);
            let mut rx_it = eth_rxqs.drain(..);
            let mut probe_tx_it = probe_txqs.drain(..);
            let mut tx_it = eth_txqs.drain(..);
            for r in 0..n_rx {
                inputs.push(WorkerInput {
                    role: WorkerRole::Rx(r),
                    eth_rxq: Some(rx_it.next().unwrap()),
                    eth_txq: probe_tx_it.next().unwrap(),
                    sdp_qp: None,
                    wc_win: wc_wins[r].take(),
                    lmt_ring_ptr: 0,
                    lmt_ring_iova: 0,
                    lmt_ring_stride,
                });
            }
            for t in 0..n_tx {
                inputs.push(WorkerInput {
                    role: WorkerRole::Tx(t),
                    eth_rxq: None,
                    eth_txq: tx_it.next().unwrap(),
                    sdp_qp: None,
                    wc_win: None,
                    lmt_ring_ptr: lmt_mzs[t].as_ptr() as usize,
                    lmt_ring_iova: lmt_mzs[t].iova(),
                    lmt_ring_stride,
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
                                    "RESET" => {
                                        for slot in &sh_srv.host_t0 {
                                            slot.0.store(0, Ordering::Relaxed);
                                        }
                                        let _ = sh_srv.run_cmd(1);
                                        let _ = eth_stats_srv.stats_reset();
                                        let _ = eth_stats_srv.xstats_reset();
                                        if let Some(ss) = sdp_stats_srv.as_ref() {
                                            let _ = ss.stats_reset();
                                        }
                                        "{\"ok\":true}".to_string()
                                    }
                                    "RESET_PEERS" => {
                                        for slot in &sh_srv.host_t0 {
                                            slot.0.store(0, Ordering::Relaxed);
                                        }
                                        {
                                            let mut pg = sh_srv.peers.lock().unwrap();
                                            *pg = [None; MAX_PEERS];
                                            sh_srv.peer_gen.fetch_add(1, Ordering::Release);
                                        }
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
                                                (*p.add(CTRL_HOST_READY_GEN).cast::<AtomicU64>()).store(0, Ordering::Release);
                                            }
                                        }
                                        sh_srv.host_gen.store(0, Ordering::Release);
                                        let ok = sh_srv.run_cmd(3).is_some();
                                        format!("{{\"ok\":{ok}}}")
                                    }
                                    "STATS" => match sh_srv.run_cmd(2) {
                                        Some((tot, hist, per_core)) => {
                                            let est = eth_stats_srv.stats().unwrap_or_default();
                                            let exs = read_xstats_json(&eth_stats_srv);
                                            let sst = sdp_stats_srv.as_ref().and_then(|s| s.stats().ok());
                                            format_stats(
                                                mode,
                                                prof,
                                                rx_mode,
                                                bar4_mode,
                                                poll_mode,
                                                tx_backend,
                                                dyn_max,
                                                n_cores,
                                                n_rx,
                                                n_tx,
                                                sh_srv.host_rx_lanes.load(Ordering::Acquire) as usize,
                                                sh_srv.host_bar4_lanes.load(Ordering::Acquire) as usize,
                                                split_rx,
                                                rx_opt,
                                                bar4_backoff_ns,
                                                tsc_hz,
                                                &tot,
                                                &hist,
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
            };
            println!(
                "MRV281_CARD {ready_name} profile={} n_cores={} n_rx={} n_tx={} split={} rx_opt={} bar4={:?} poll={:?} tx={:?} dyn_max={} rx_mode={:?} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} tsc_hz={:.0}",
                prof.name(), n_cores, n_rx, n_tx, split_rx > 0, rx_opt, bar4_mode, poll_mode, tx_backend, dyn_max, rx_mode,
                card_mac[0], card_mac[1], card_mac[2], card_mac[3], card_mac[4], card_mac[5], tsc_hz
            );
            let _ = std::io::stdout().flush();

            let eth_pool_ref = &eth_pool;
            let sdp_pool_ref = sdp_pool.as_ref();
            let sh_ref = &shared;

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

                let mut lmt_opt = if do_tx && tx_backend == TxBackend::LmtHybrid {
                    let info = inp.eth_txq.cn10k_info().expect("cn10k_info on eth0 TXQ");
                    Some(LmtEmitter::new(
                        info,
                        lcore_id,
                        dyn_max,
                        false,
                        inp.lmt_ring_ptr as *mut u8,
                        inp.lmt_ring_iova,
                        inp.lmt_ring_stride,
                    ))
                } else {
                    None
                };
                let mut zc_opt = if do_tx && tx_backend.is_zc() {
                    let info = inp.eth_txq.cn10k_info().expect("cn10k_info on eth0 TXQ");
                    Some(ZcLmtEmitter::new(info, lcore_id, dyn_max, false, false))
                } else {
                    None
                };
                let mut backoff = AdaptiveBackoff::new(bar4_backoff_ns, adaptive_backoff, tsc_hz);
                let hdr_mz_iova = sh_ref.hdr_mz_iova;

                let mut local_peers: [Option<ClientPeer>; MAX_PEERS] = [None; MAX_PEERS];
                let mut local_peer_gen: u64 = 0;
                let mut sdp_host_mac = [0xffu8; 6];

                let mut cnt = CoreSnapshot::default();
                let mut hist = FastHist::new();
                let mut handled_cmd_gen: u64 = 0;

                let mut local_host_gen: u64 = 0;
                let mut host_rx_iova: u64;
                let mut wc_ptr: *mut u8 = std::ptr::null_mut();
                let mut n_rx_lanes: usize = n_rx;
                let mut n_bar4_lanes: usize = n_tx;
                let mut rx_fanout: usize = 1;
                let mut tx_fanin: usize = 1;
                let mut bar4_lane_start: usize = tx_lane;
                let mut bar4_lane_end: usize = tx_lane + 1;
                let mut bar4_rr: usize = tx_lane;
                let mut rx_seqs = [1u64; MAX_DECOUPLED_LANES];
                let mut bar_pos = [1u64; MAX_DECOUPLED_LANES];
                let mut lane_prev_hits = [0u8; MAX_DECOUPLED_LANES];
                let mut bar4_stride: usize = BAR4_CELL_STRIDE_DEFAULT;
                let mut local_zc_mode: u64 = ZC_MODE_OFF;
                let mut local_zc_lines: usize = 1;

                let mut in_burst = false;
                let mut consec_hits: u32 = 0;
                let mut tear_streak: u32 = 0;
                let mut reset_tsc: u64 = cntvct_inline();
                let bar_base_ptr = bar4_ptr_usize as *mut u8;
                let bar_ring_ptr = bar4_ring_ptr_usize as *mut u8;

                let mut iter: u64 = 0;
                while !sh_ref.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);

                    if (iter & 0x3ff) == 0 {
                        let pgen = sh_ref.peer_gen.load(Ordering::Acquire);
                        if pgen != local_peer_gen {
                            let g = sh_ref.peers.lock().unwrap();
                            local_peers = *g;
                            local_peer_gen = pgen;
                        }

                        let word = sh_ref.cmd_word.load(Ordering::Acquire);
                        let g = word >> 4;
                        if g > handled_cmd_gen {
                            let cmd = word & 0xf;
                            if let Some(lmt) = lmt_opt.as_mut() {
                                lmt.fence_inflight();
                            }
                            if let Some(zc) = zc_opt.as_mut() {
                                zc.fence_inflight();
                            }
                            if rx_mode == RxMode::CqeDirectSafe {
                                if let Some(rq) = inp.eth_rxq.as_mut() {
                                    let _ = rq.cn10k_cqe_direct_sync();
                                }
                            }
                            if cmd == 1 {
                                cnt = CoreSnapshot::default();
                                hist.reset();
                                in_burst = false;
                                consec_hits = 0;
                                tear_streak = 0;
                                lane_prev_hits = [0u8; MAX_DECOUPLED_LANES];
                                reset_tsc = cntvct_inline();
                                if let Some(zc) = zc_opt.as_mut() {
                                    zc.fc_gate_stalls = 0;
                                }
                                let pgen_now = sh_ref.peer_gen.load(Ordering::Acquire);
                                let pg = sh_ref.peers.lock().unwrap();
                                local_peers = *pg;
                                local_peer_gen = pgen_now;
                            } else if cmd == 2 {
                                cnt.wall_tsc = cntvct_inline().saturating_sub(reset_tsc);
                                sh_ref.per_core_snap.lock().unwrap()[core_idx] = cnt.clone();
                                sh_ref.per_core_hist.lock().unwrap()[core_idx].reset();
                                sh_ref.per_core_hist.lock().unwrap()[core_idx].merge_from(&hist);
                            } else if cmd == 3 {
                                wc_ptr = std::ptr::null_mut();
                                local_host_gen = 0;
                                in_burst = false;
                                consec_hits = 0;
                                tear_streak = 0;
                                lane_prev_hits = [0u8; MAX_DECOUPLED_LANES];
                                if let Some(win) = inp.wc_win.as_mut() {
                                    if let Err(e) = win.detach() {
                                        eprintln!("MRV281_CARD core={core_idx} win.detach failed: {e}");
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
                                    let zc_m = unsafe {
                                        (*bar_base_ptr.add(CTRL_ZC_MODE).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    let zc_l = unsafe {
                                        (*bar_base_ptr.add(CTRL_ZC_LINES).cast::<AtomicU64>())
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
                                    sh_ref.host_rx_iova.store(iova, Ordering::Release);
                                    sh_ref.credit_hyst.store(hyst.max(1), Ordering::Release);
                                    let eff_stride = match stride {
                                        64 | 128 | 256 | 512 => stride,
                                        _ => BAR4_CELL_STRIDE_DEFAULT as u64,
                                    };
                                    sh_ref.bar4_stride.store(eff_stride, Ordering::Release);
                                    sh_ref.zc_mode.store(zc_m, Ordering::Release);
                                    sh_ref.zc_lines.store(zc_l.clamp(1, 2), Ordering::Release);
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
                                host_rx_iova = sh_ref.host_rx_iova.load(Ordering::Acquire);
                                bar4_stride = sh_ref.bar4_stride.load(Ordering::Acquire) as usize;
                                local_zc_mode = sh_ref.zc_mode.load(Ordering::Acquire);
                                local_zc_lines = (sh_ref.zc_lines.load(Ordering::Acquire) as usize).clamp(1, 2);
                                n_rx_lanes = sh_ref.host_rx_lanes.load(Ordering::Acquire) as usize;
                                n_bar4_lanes = sh_ref.host_bar4_lanes.load(Ordering::Acquire) as usize;
                                rx_fanout = (n_rx_lanes / n_rx).max(1);
                                tx_fanin = (n_bar4_lanes / n_tx).max(1);
                                bar4_lane_start = tx_lane * tx_fanin;
                                bar4_lane_end = bar4_lane_start + tx_fanin;
                                bar4_rr = bar4_lane_start;
                                rx_seqs = [1u64; MAX_DECOUPLED_LANES];
                                bar_pos = [1u64; MAX_DECOUPLED_LANES];
                                lane_prev_hits = [0u8; MAX_DECOUPLED_LANES];
                                in_burst = false;
                                consec_hits = 0;
                                tear_streak = 0;
                                if let Some(win) = inp.wc_win.as_mut() {
                                    let aligned = host_rx_iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                    let off = (host_rx_iova - aligned) as usize;
                                    let r = if use_wc {
                                        win.retarget_range(aligned, off, RX_ZONE_BYTES)
                                    } else {
                                        win.retarget(aligned)
                                    };
                                    match r {
                                        Ok(()) => {
                                            wc_ptr = if use_wc {
                                                win.as_ptr()
                                            } else {
                                                unsafe { win.as_ptr().add(off) }
                                            };
                                            unsafe { std::arch::asm!("dsb sy; isb", options(nostack, preserves_flags)) };
                                        }
                                        Err(e) => {
                                            eprintln!("MRV281_CARD core={core_idx} retarget failed: {e}");
                                            wc_ptr = std::ptr::null_mut();
                                        }
                                    }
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
                    // 1. Poll 100GbE `eth0` RX (Mixed or RX cores)
                    // ---------------------------------------------------------
                    let t_rx0 = cntvct_inline();
                    let n_eth = if let Some(rq) = inp.eth_rxq.as_mut() {
                        match rx_mode {
                            RxMode::Default => rq.rx(&mut eth_rx),
                            RxMode::CqePeek => rq.rx_cqe_peek(&mut eth_rx, Some(&mut cnt.cqe), false),
                            RxMode::CqeDirectSafe => rq.rx_cqe_direct_safe(
                                &mut eth_rx,
                                Some(&mut cnt.cqe),
                                true,
                                false,
                                watchdog_interval,
                            ),
                        }
                    } else {
                        0
                    };
                    if n_eth > 0 {
                        cnt.eth_rx_pkts += n_eth as u64;
                        {
                            let mut handle_frame = |frame: &[u8]| {
                                let Some((src_mac, src_ip, src_qpn, payload)) = parse_roce_packet(frame) else {
                                    return;
                                };
                                if payload.len() < MICA_WIRE_HDR_BYTES || payload.len() > 104 {
                                    cnt.bad_wire += 1;
                                    return;
                                }
                                let w0 = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                                let (rpc_seq, op) = unpack_seq_meta(w0);
                                if rpc_seq == 0 {
                                    cnt.bad_wire += 1;
                                    return;
                                }
                                if op == OP_PROBE {
                                    if payload.len() < 32 {
                                        cnt.bad_wire += 1;
                                        return;
                                    }
                                    let cookie = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                                    if cookie == probe_cookie(rpc_seq) {
                                        cnt.probes += 1;
                                        let tmp_peer =
                                            ClientPeer::new(sh_ref.card_mac, sh_ref.card_ip, src_mac, src_ip, src_qpn);
                                        let mut rep = [0u8; 32];
                                        rep[0..8].copy_from_slice(&w0.to_le_bytes());
                                        rep[8..16].copy_from_slice(&cookie.to_le_bytes());
                                        rep[16..24].copy_from_slice(&(rx_lane as u64).to_le_bytes());
                                        rep[24..32].copy_from_slice(&cookie.to_le_bytes());
                                        if let Some(m) = build_roce_tx_mbuf(eth_pool_ref, &tmp_peer, &rep) {
                                            if let Some(lmt) = lmt_opt.as_mut() {
                                                lmt.fence_inflight();
                                            }
                                            if let Some(zc) = zc_opt.as_mut() {
                                                zc.fence_inflight();
                                            }
                                            if eth_tx.push(m).is_err() {
                                                flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                if let Some(m2) = build_roce_tx_mbuf(eth_pool_ref, &tmp_peer, &rep) {
                                                    let _ = eth_tx.push(m2);
                                                }
                                            }
                                            cnt.eth_tx_pkts += 1;
                                        }
                                    }
                                    return;
                                }
                                if op != OP_NET {
                                    cnt.bad_wire += 1;
                                    return;
                                }
                                let tid = ((rpc_seq >> 34) & 0xf) as usize;
                                let need_reg = match &local_peers[tid] {
                                    Some(p) => p.qpn != src_qpn || p.mac != src_mac || p.ip != src_ip,
                                    None => true,
                                };
                                if need_reg {
                                    let _ = sh_ref.register_peer(tid, src_mac, src_ip, src_qpn, wc_ptr);
                                    let pg = sh_ref.peers.lock().unwrap();
                                    local_peers = *pg;
                                    local_peer_gen = sh_ref.peer_gen.load(Ordering::Acquire);
                                }

                                cnt.rpcs_in += 1;

                                match mode {
                                    Mode::Sdp => {
                                        if payload.len() > sdp_tail_off {
                                            cnt.bad_wire += 1;
                                            return;
                                        }
                                        if let (Some(sqp), Some(spool)) = (inp.sdp_qp.as_mut(), sdp_pool_ref) {
                                            if should_sample_t0(rpc_seq) {
                                                sh_ref.host_t0[timing_index(rpc_seq)]
                                                    .0
                                                    .store(rdtsc_after_loads(), Ordering::Relaxed);
                                            }
                                            let flen = SDP_HDR_LEN + sdp_pay_bytes;
                                            let hdr = build_sdp_hdr(
                                                sdp_host_mac,
                                                sdp_card_mac,
                                                core_idx,
                                                sdp_pay_bytes,
                                            );
                                            if let Some(mut m) = spool.alloc() {
                                                if let Some(buf) = m.append(flen as u16) {
                                                    buf[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                    buf[SDP_HDR_LEN..SDP_HDR_LEN + payload.len()]
                                                        .copy_from_slice(payload);
                                                    buf[SDP_HDR_LEN + sdp_tail_off..SDP_HDR_LEN + sdp_pay_bytes]
                                                        .copy_from_slice(&w0.to_le_bytes());
                                                    if sdp_tx.push(m).is_err() {
                                                        flush_qp(sqp, &mut sdp_tx, &mut cnt.sdp_tx_drops);
                                                        if let Some(mut m2) = spool.alloc() {
                                                            if let Some(b2) = m2.append(flen as u16) {
                                                                b2[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                                b2[SDP_HDR_LEN..SDP_HDR_LEN + payload.len()]
                                                                    .copy_from_slice(payload);
                                                                b2[SDP_HDR_LEN + sdp_tail_off..SDP_HDR_LEN + sdp_pay_bytes]
                                                                    .copy_from_slice(&w0.to_le_bytes());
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
                                    Mode::Direct => {
                                        if local_host_gen == 0 || wc_ptr.is_null() {
                                            return;
                                        }
                                        if should_sample_t0(rpc_seq) {
                                            sh_ref.host_t0[timing_index(rpc_seq)]
                                                .0
                                                .store(rdtsc_after_loads(), Ordering::Relaxed);
                                        }
                                        // EREW-exact partition routing: preserves strict SPSC per lane AND
                                        // delivers every partition `p` to host worker `w = p % H`!
                                        let h_lane = if rx_fanout == 1 {
                                            rx_lane
                                        } else {
                                            let kh = u64::from_le_bytes(payload[16..24].try_into().unwrap());
                                            partition_id_for_hash(kh) % n_rx_lanes
                                        };
                                        let my_rx = rx_seqs[h_lane];
                                        rx_seqs[h_lane] = my_rx + 1;
                                        let (c0, opt_c1) = pack_mica_rx_cells(payload, my_rx);
                                        let slot_ptr = unsafe {
                                            wc_ptr.add(rx_ring_offset_m281(h_lane, my_rx, n_rx_lanes))
                                        };
                                        unsafe {
                                            if let Some(c1) = opt_c1 {
                                                store64_gathered(slot_ptr.add(64), &c1);
                                            }
                                            store64_gathered(slot_ptr, &c0);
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
                                        if is_small_prof {
                                            std::arch::asm!(
                                                "prfm pldl1keep, [{p}]",
                                                "prfm pldl1keep, [{p}, #64]",
                                                "prfm pldl1keep, [{p}, #128]",
                                                p = in(reg) ptr,
                                                options(nostack, preserves_flags),
                                            );
                                        } else {
                                            std::arch::asm!(
                                                "prfm pldl1keep, [{p}]",
                                                "prfm pldl1keep, [{p}, #64]",
                                                p = in(reg) ptr,
                                                options(nostack, preserves_flags),
                                            );
                                        }
                                    }
                                }
                                for i in 0..n_pkts {
                                    if i + 2 < n_pkts {
                                        let next_ptr = pkts[i + 2].data().as_ptr();
                                        unsafe {
                                            if is_small_prof {
                                                std::arch::asm!(
                                                    "prfm pldl1keep, [{p}]",
                                                    "prfm pldl1keep, [{p}, #64]",
                                                    "prfm pldl1keep, [{p}, #128]",
                                                    p = in(reg) next_ptr,
                                                    options(nostack, preserves_flags),
                                                );
                                            } else {
                                                std::arch::asm!(
                                                    "prfm pldl1keep, [{p}]",
                                                    "prfm pldl1keep, [{p}, #64]",
                                                    p = in(reg) next_ptr,
                                                    options(nostack, preserves_flags),
                                                );
                                            }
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
                            if let Some(lmt) = lmt_opt.as_mut() {
                                lmt.fence_inflight();
                            }
                            if let Some(zc) = zc_opt.as_mut() {
                                zc.fence_inflight();
                            }
                            flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                        }
                        cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                    }

                    // ---------------------------------------------------------
                    // 2. Host reply -> 100GbE `eth0` TX
                    // ---------------------------------------------------------
                    match mode {
                        Mode::Sdp => {
                            if let Some(sqp) = inp.sdp_qp.as_mut() {
                                let t_tx0 = cntvct_inline();
                                let n_sdp = sqp.rx(&mut sdp_rx);
                                if n_sdp > 0 {
                                    let now = rdtsc_after_loads();
                                    sdp_rx.drain_into(|pkt| {
                                        let frame = pkt.data();
                                        if frame.len() < SDP_HDR_LEN + sdp_pay_bytes {
                                            return;
                                        }
                                        if frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
                                            return;
                                        }
                                        sdp_host_mac.copy_from_slice(&frame[6..12]);
                                        let pay = &frame[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                        let w0 = u64::from_le_bytes(pay[0..8].try_into().unwrap());
                                        let tail_w0 = u64::from_le_bytes(
                                            pay[sdp_tail_off..sdp_tail_off + 8].try_into().unwrap(),
                                        );
                                        let (rpc_seq, _op) = unpack_seq_meta(w0);
                                        if rpc_seq == 0 || w0 != tail_w0 {
                                            cnt.bad_host += 1;
                                            return;
                                        }
                                        let w1 = u64::from_le_bytes(pay[8..16].try_into().unwrap());
                                        let (_rop, _rst, _rkl, out_vlen, _tag32) = unpack_mica_meta(w1);
                                        let rep_len = MICA_WIRE_HDR_BYTES + (out_vlen as usize);
                                        if rep_len > sdp_tail_off {
                                            cnt.bad_host += 1;
                                            return;
                                        }
                                        if should_sample_t0(rpc_seq) {
                                            let t0 = sh_ref.host_t0[timing_index(rpc_seq)].0.load(Ordering::Relaxed);
                                            if t0 != 0 {
                                                let ns = ((now.saturating_sub(t0)) as f64 * ticks_to_ns) as u64;
                                                hist.record_ns(ns);
                                            }
                                        }
                                        let tid = ((rpc_seq >> 34) & 0xf) as usize;
                                        let pgen_now = sh_ref.peer_gen.load(Ordering::Acquire);
                                        if pgen_now != local_peer_gen || local_peers[tid].is_none() {
                                            let g = sh_ref.peers.lock().unwrap();
                                            local_peers = *g;
                                            local_peer_gen = pgen_now;
                                        }
                                        if let Some(p) = local_peers[tid].as_ref() {
                                            if let Some(m) = build_roce_tx_mbuf(eth_pool_ref, p, &pay[..rep_len]) {
                                                if eth_tx.push(m).is_err() {
                                                    flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                    if let Some(m2) = build_roce_tx_mbuf(eth_pool_ref, p, &pay[..rep_len]) {
                                                        let _ = eth_tx.push(m2);
                                                    }
                                                }
                                                cnt.eth_tx_pkts += 1;
                                                cnt.rpcs_out += 1;
                                            } else {
                                                cnt.eth_tx_drops += 1;
                                            }
                                        }
                                    });
                                    if !eth_tx.is_empty() {
                                        flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                    }
                                    cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_tx0);
                                }
                            }
                        }

                        Mode::Direct => {
                            if do_tx && local_host_gen != 0 && !bar_base_ptr.is_null() {
                                let mut sweep_drained = 0usize;
                                let subring_bytes = BAR4_TOTAL_RING_BYTES / n_bar4_lanes;
                                let ring_slots = subring_bytes / bar4_stride;
                                let ring_mask = ring_slots - 1;

                                macro_rules! record_bar4_tear {
                                    () => {{
                                        cnt.bar4_tear_retries += 1;
                                        tear_streak += 1;
                                        if tear_streak > 64 {
                                            cnt.torn_bar4 += 1;
                                        }
                                    }};
                                }

                                if let Some(zc) = zc_opt.as_mut() {
                                    // Zero-Copy `SG2` (`tiny`: zc_lines=1, tail_off=56; `small`: zc_lines=2, tail_off=120)
                                    let tail_off = local_zc_lines * 64 - 8;
                                    let allow_strb = local_zc_mode == ZC_MODE_SG2 && local_zc_lines >= 2;
                                    zc.set_needs_pre_dsb(allow_strb);
                                    let drain_budget = zc.max_batch().max(32);
                                    let per_lane_budget = if tx_fanin == 1 {
                                        drain_budget
                                    } else {
                                        (drain_budget / tx_fanin).max(8)
                                    };

                                    // Returns: 0 = Empty, 1 = Ready, 2 = Torn
                                    macro_rules! try_zc_slot {
                                        ($slot_va:expr, $slot_iova:expr, $w_tail:expr, $exp_phase:expr, $is_burst:expr) => {{
                                            let wt: u64 = $w_tail;
                                            let ep: u64 = $exp_phase;
                                            if ((wt ^ ep) & SIGN_BIT) != 0 {
                                                0u8
                                            } else {
                                                let t = unpack_zc_tail(wt);
                                                let mut ok_tog = true;
                                                if (t.flags & FLAG_NEEDS_STRB) != 0 {
                                                    let p_dep = unsafe { addr_dep_ptr($slot_va, wt) };
                                                    let raw = unsafe { load_toggle_bytes::<1>(p_dep) };
                                                    if let Some(rb) = check_and_restore_toggles::<1>(raw, t.saved_msbs, ep) {
                                                        unsafe { store_toggle_strb::<1>($slot_va, rb) };
                                                        cnt.strb_pkts += 1;
                                                    } else {
                                                        ok_tog = false;
                                                    }
                                                }
                                                if !ok_tog {
                                                    record_bar4_tear!();
                                                    2u8
                                                } else {
                                                    tear_streak = 0;
                                                    if should_sample_t0(t.rpc_seq) {
                                                        let t0 = sh_ref.host_t0[timing_index(t.rpc_seq)]
                                                            .0
                                                            .load(Ordering::Relaxed);
                                                        if t0 != 0 {
                                                            let ns = ((rdtsc_after_loads().saturating_sub(t0)) as f64
                                                                * ticks_to_ns)
                                                                as u64;
                                                            hist.record_ns(ns);
                                                        }
                                                    }
                                                    let sz_cls = sz_cls_for_tx_len(t.tx_len);
                                                    let h_iova = hdr_mz_iova
                                                        + ((((t.tid as usize) & 0xf) * MICA_HDR_CLASSES + sz_cls) * 64)
                                                            as u64;
                                                    let pay_iova = if local_zc_lines == 2 && t.n_lines == 1 {
                                                        $slot_iova + 64
                                                    } else {
                                                        $slot_iova
                                                    };
                                                    zc.push_sg2(h_iova, ROCE_HDR_LEN as u16, pay_iova, t.tx_len);
                                                    cnt.rpcs_out += 1;
                                                    if $is_burst {
                                                        cnt.u4_pkts += 1;
                                                    } else {
                                                        cnt.u1_pkts += 1;
                                                    }
                                                    if zc.is_full() {
                                                        let (pkts, calls, drops) = zc.flush();
                                                        cnt.eth_tx_pkts += pkts;
                                                        cnt.lmt_steorl_calls += calls;
                                                        cnt.eth_tx_drops += drops;
                                                    }
                                                    1u8
                                                }
                                            }
                                        }};
                                    }

                                    if !in_burst {
                                        let mut found_hit = false;
                                        for step in 0..tx_fanin {
                                            let b = if tx_fanin == 1 {
                                                bar4_lane_start
                                            } else {
                                                bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin)
                                            };
                                            let t_l0 = cntvct_inline();
                                            let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                            let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                            let bp = bar_pos[b];
                                            let idx0 = ((bp - 1) as usize) & ring_mask;
                                            let off0 = idx0 * bar4_stride;
                                            let slot_va = unsafe { ring_va.add(off0) };
                                            let slot_iova = ring_iova + off0 as u64;
                                            let ep = phase_bit_for_seq_slots(bp, ring_slots);
                                            let wt = unsafe { load_u64_nc(slot_va.add(tail_off)) };
                                            if try_zc_slot!(slot_va, slot_iova, wt, ep, false) == 1 {
                                                bar_pos[b] = bp + 1;
                                                sweep_drained += 1;
                                                lane_prev_hits[b] = 1;
                                                found_hit = true;
                                                if consec_hits == 0 {
                                                    let (pkts, calls, drops) = zc.flush();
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
                                        let mut single_lane_miss = false;
                                        for step in 0..tx_fanin {
                                            let b = if tx_fanin == 1 {
                                                bar4_lane_start
                                            } else {
                                                bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin)
                                            };
                                            let t_l0 = cntvct_inline();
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
                                                let allow_u8 = bar4_stride == 128
                                                    && (tx_fanin == 1 || prev_h >= 4 || lane_drained >= 4)
                                                    && idx0 + 8 <= ring_slots
                                                    && lane_drained + 8 <= per_lane_budget;
                                                let allow_u4 = (tx_fanin == 1 || prev_h >= 1 || lane_drained >= 1)
                                                    && idx0 + 4 <= ring_slots
                                                    && lane_drained + 4 <= per_lane_budget;
                                                if allow_u8 {
                                                    let ws = unsafe { load_8x_u64_stride128(p0.add(tail_off)) };
                                                    for j in 0..8usize {
                                                        let ep = phase_bit_for_seq_slots(bp, ring_slots);
                                                        let sva = unsafe { p0.add(j * 128) };
                                                        let siova = iova0 + (j * 128) as u64;
                                                        if try_zc_slot!(sva, siova, ws[j], ep, true) == 1 {
                                                            bp += 1;
                                                            lane_drained += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else if allow_u4 {
                                                    let (w0, w1, w2, w3) =
                                                        unsafe { load_4x_u64_stride(p0.add(tail_off), bar4_stride) };
                                                    let ws = [w0, w1, w2, w3];
                                                    for j in 0..4usize {
                                                        let ep = phase_bit_for_seq_slots(bp, ring_slots);
                                                        let sva = unsafe { p0.add(j * bar4_stride) };
                                                        let siova = iova0 + (j * bar4_stride) as u64;
                                                        if try_zc_slot!(sva, siova, ws[j], ep, true) == 1 {
                                                            bp += 1;
                                                            lane_drained += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else {
                                                    let ep = phase_bit_for_seq_slots(bp, ring_slots);
                                                    let wt = unsafe { load_u64_nc(p0.add(tail_off)) };
                                                    if try_zc_slot!(p0, iova0, wt, ep, true) == 1 {
                                                        bp += 1;
                                                        lane_drained += 1;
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
                                            if lane_drained > 0 {
                                                sweep_drained += lane_drained;
                                                cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                            }
                                            if tx_fanin == 1 && hit_miss {
                                                single_lane_miss = true;
                                            }
                                        }
                                        if zc.pending() > 0 {
                                            let t_f0 = cntvct_inline();
                                            let (pkts, calls, drops) = zc.flush();
                                            cnt.eth_tx_pkts += pkts;
                                            cnt.lmt_steorl_calls += calls;
                                            cnt.eth_tx_drops += drops;
                                            cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_f0);
                                        }
                                        if single_lane_miss || sweep_drained == 0 {
                                            in_burst = false;
                                            consec_hits = 0;
                                        }
                                    }
                                    if sweep_drained > 0 {
                                        let lane_win = (1024u64 / (n_bar4_lanes as u64))
                                            .max(64)
                                            .min((ring_slots as u64) / 2);
                                        zc.wait_fc_ring_safe(ring_slots as u64, lane_win);
                                    }
                                    cnt.fc_gate_stalls = zc.fc_gate_stalls;
                                } else if let Some(lmt) = lmt_opt.as_mut() {
                                    // `nc_mrv272` (`MT_NORMAL_NC` + `adapt-u4`) & `wb_lmt` (`Normal-WB` + `u1`)
                                    // Handles mixed 1-cell (24/32 B) and 2-cell (88 B) SplitMix BAR4 replies!
                                    let drain_budget = if split_rx == 0 { dyn_max * 2 } else { dyn_max };
                                    let per_lane_budget = if tx_fanin == 1 {
                                        drain_budget
                                    } else {
                                        (drain_budget / tx_fanin).max(8)
                                    };

                                    macro_rules! emit_lmt_reply {
                                        ($w0:expr, $w1_opt:expr, $rep_len:expr, $tid:expr, $is_u4:expr) => {{
                                            let (rpc_seq, _op) = unpack_seq_meta($w0[0]);
                                            if should_sample_t0(rpc_seq) {
                                                let t0 = sh_ref.host_t0[timing_index(rpc_seq)]
                                                    .0
                                                    .load(Ordering::Relaxed);
                                                if t0 != 0 {
                                                    let ns = ((rdtsc_after_loads().saturating_sub(t0)) as f64
                                                        * ticks_to_ns)
                                                        as u64;
                                                    hist.record_ns(ns);
                                                }
                                            }
                                            let tid_i = ($tid) & (MAX_PEERS - 1);
                                            if local_peers[tid_i].is_none() {
                                                let pg = sh_ref.peers.lock().unwrap();
                                                local_peers = *pg;
                                                local_peer_gen = sh_ref.peer_gen.load(Ordering::Acquire);
                                            }
                                            if let Some(p) = local_peers[tid_i].as_ref() {
                                                unsafe { stage_mica_lmt_hybrid(lmt, p, $w0, $w1_opt, $rep_len) };
                                                cnt.rpcs_out += 1;
                                                if $is_u4 {
                                                    cnt.u4_pkts += 1;
                                                } else {
                                                    cnt.u1_pkts += 1;
                                                }
                                                if lmt.is_full() {
                                                    let (pkts, calls, drops) = lmt.flush();
                                                    cnt.eth_tx_pkts += pkts;
                                                    cnt.lmt_steorl_calls += calls;
                                                    cnt.eth_tx_drops += drops;
                                                }
                                            } else {
                                                cnt.bad_host += 1;
                                            }
                                        }};
                                    }

                                    let use_adapt_u4 = use_bar4_nc && poll_mode == PollMode::AdaptU4;
                                    for step in 0..tx_fanin {
                                        let b = if tx_fanin == 1 {
                                            bar4_lane_start
                                        } else {
                                            bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin)
                                        };
                                        let t_l0 = cntvct_inline();
                                        let mut bp = bar_pos[b];
                                        let mut lane_drained = 0usize;
                                        let prev_h = lane_prev_hits[b];
                                        while lane_drained < per_lane_budget {
                                            let try_u4 = use_adapt_u4
                                                && (in_burst || prev_h >= 4 || lane_drained >= 4)
                                                && lane_drained + 2 <= per_lane_budget;
                                            if try_u4 {
                                                let p0 = unsafe {
                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                        b, bp, bar4_stride, n_bar4_lanes,
                                                    ))
                                                };
                                                let p1 = unsafe {
                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                        b, bp + 1, bar4_stride, n_bar4_lanes,
                                                    ))
                                                };
                                                let p2 = unsafe {
                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                        b, bp + 2, bar4_stride, n_bar4_lanes,
                                                    ))
                                                };
                                                let p3 = unsafe {
                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                        b, bp + 3, bar4_stride, n_bar4_lanes,
                                                    ))
                                                };
                                                let qs4 = unsafe { load_4x64b_ldpq_regs(p0, p1, p2, p3) };
                                                let mut hit_miss = false;
                                                let mut j = 0usize;
                                                while j < 4 {
                                                    match unsafe { decode_bar4_cell0_regs(qs4[j], bp) } {
                                                        Bar4CellPoll::Ready(w0) => {
                                                            let (n_cells, rep_len, tid, _) = unpack_bar4_meta(w0[6]);
                                                            if n_cells == 1 {
                                                                tear_streak = 0;
                                                                emit_lmt_reply!(&w0, None, rep_len as usize, tid as usize, true);
                                                                bp += 1;
                                                                lane_drained += 1;
                                                                j += 1;
                                                            } else if n_cells == 2 {
                                                                let c1_poll = if j + 1 < 4 {
                                                                    unsafe { decode_bar4_cell1_regs(qs4[j + 1], bp + 1) }
                                                                } else {
                                                                    let p_next = unsafe {
                                                                        bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                                            b, bp + 1, bar4_stride, n_bar4_lanes,
                                                                        ))
                                                                    };
                                                                    unsafe { poll_bar4_cell1_nc(p_next, bp + 1) }
                                                                };
                                                                match c1_poll {
                                                                    Bar4CellPoll::Ready(w1) => {
                                                                        tear_streak = 0;
                                                                        emit_lmt_reply!(
                                                                            &w0,
                                                                            Some(&w1),
                                                                            rep_len as usize,
                                                                            tid as usize,
                                                                            true
                                                                        );
                                                                        bp += 2;
                                                                        lane_drained += 1;
                                                                        j += 2;
                                                                    }
                                                                    Bar4CellPoll::Torn | Bar4CellPoll::Empty => {
                                                                        record_bar4_tear!();
                                                                        hit_miss = true;
                                                                        break;
                                                                    }
                                                                }
                                                            } else {
                                                                cnt.bad_host += 1;
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                        Bar4CellPoll::Torn => {
                                                            record_bar4_tear!();
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                        Bar4CellPoll::Empty => {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                }
                                                if hit_miss {
                                                    if tx_fanin == 1 {
                                                        in_burst = false;
                                                        consec_hits = 0;
                                                    }
                                                    break;
                                                }
                                            } else {
                                                let ptr = unsafe {
                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                        b, bp, bar4_stride, n_bar4_lanes,
                                                    ))
                                                };
                                                let polled = if use_bar4_nc {
                                                    unsafe { poll_bar4_cell0_nc(ptr, bp) }
                                                } else {
                                                    unsafe { poll_bar4_cell0_wb(ptr, bp) }
                                                };
                                                match polled {
                                                    Bar4CellPoll::Ready(w0) => {
                                                        let (n_cells, rep_len, tid, _) = unpack_bar4_meta(w0[6]);
                                                        if n_cells == 1 {
                                                            tear_streak = 0;
                                                            emit_lmt_reply!(&w0, None, rep_len as usize, tid as usize, false);
                                                            bp += 1;
                                                            lane_drained += 1;
                                                        } else if n_cells == 2 {
                                                            let p1 = unsafe {
                                                                bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                                    b, bp + 1, bar4_stride, n_bar4_lanes,
                                                                ))
                                                            };
                                                            let c1_poll = if use_bar4_nc {
                                                                unsafe { poll_bar4_cell1_nc(p1, bp + 1) }
                                                            } else {
                                                                unsafe { poll_bar4_cell1_wb(p1, bp + 1) }
                                                            };
                                                            match c1_poll {
                                                                Bar4CellPoll::Ready(w1) => {
                                                                    tear_streak = 0;
                                                                    emit_lmt_reply!(
                                                                        &w0,
                                                                        Some(&w1),
                                                                        rep_len as usize,
                                                                        tid as usize,
                                                                        false
                                                                    );
                                                                    bp += 2;
                                                                    lane_drained += 1;
                                                                }
                                                                Bar4CellPoll::Torn | Bar4CellPoll::Empty => {
                                                                    record_bar4_tear!();
                                                                    break;
                                                                }
                                                            }
                                                        } else {
                                                            cnt.bad_host += 1;
                                                            break;
                                                        }
                                                        consec_hits = consec_hits.saturating_add(1);
                                                        if consec_hits == 1 && !in_burst {
                                                            let (pkts, calls, drops) = lmt.flush();
                                                            cnt.eth_tx_pkts += pkts;
                                                            cnt.lmt_steorl_calls += calls;
                                                            cnt.eth_tx_drops += drops;
                                                        } else if consec_hits >= 4 {
                                                            in_burst = true;
                                                        }
                                                    }
                                                    Bar4CellPoll::Torn => {
                                                        record_bar4_tear!();
                                                        break;
                                                    }
                                                    Bar4CellPoll::Empty => {
                                                        if tx_fanin == 1 {
                                                            in_burst = false;
                                                            consec_hits = 0;
                                                        }
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        bar_pos[b] = bp;
                                        lane_prev_hits[b] = lane_drained.min(255) as u8;
                                        if lane_drained > 0 {
                                            sweep_drained += lane_drained;
                                            cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                        }
                                    }
                                    if lmt.pending() > 0 {
                                        let t_f0 = cntvct_inline();
                                        let (pkts, calls, drops) = lmt.flush();
                                        cnt.eth_tx_pkts += pkts;
                                        cnt.lmt_steorl_calls += calls;
                                        cnt.eth_tx_drops += drops;
                                        cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_f0);
                                    }
                                    if sweep_drained == 0 {
                                        in_burst = false;
                                        consec_hits = 0;
                                    }
                                }

                                if tx_fanin > 1 {
                                    bar4_rr += 1;
                                    if bar4_rr >= bar4_lane_end {
                                        bar4_rr = bar4_lane_start;
                                    }
                                }
                                if sweep_drained > 0 {
                                    cnt.bar4_busy_polls += 1;
                                    backoff.on_hit(cntvct_inline());
                                } else {
                                    cnt.bar4_empty_polls += 1;
                                    backoff.on_empty(cntvct_inline());
                                }
                            }
                        }
                    }
                }
                if let Some(lmt) = lmt_opt.as_mut() {
                    lmt.fence_inflight();
                }
                if let Some(zc) = zc_opt.as_mut() {
                    zc.fence_inflight();
                }
            });
            Ok(())
        })?;

        Ok(())
    }
}
