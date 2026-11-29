//! MRV-274 CN106 100GbE SmartNIC bridge for Dual-Host E2E Real Upstream Memcached 1.6.45.
//!
//! Upgrades MRV-259's card-side hot path with MRV-272's winning configuration:
//!   - `--bar4-mode nc|wb`: standard Linux `MT_NORMAL_NC (0x44, enable_custom_mair=0)` vs `Normal-WB + ldar`
//!   - `--poll-mode adapt-u4|u1`: MRV-272 hit-adaptive `u1 <-> u4_ldpq` (`8x ldp q`, `MLP = 4`,
//!     zero `W=1` lookahead tax + 4-packet parallel fetch for `get8` / 4-cell parallel fetch for `get128`)
//!   - `--tx-backend lmt-hybrid|vec4|mbuf`: double-buffered 16-line CN106 hardware LMT dynamic batch
//!     (`Bank A 0..15 / Bank B 16..31`, deferred `dsb st`, `NIX_SEND_IMM_S` 62 B RoCEv2 header inline +
//!     1-seg `NIX_SEND_SG_S df=1` into core-private L2-hot payload+ICRC ring, zero `mbuf` alloc/free,
//!     fused register hardware CRC-32 ICRC), plus `vec4` (`W8`) and stock `mbuf` single-variable controls.
//!   - 128 B cache-line-isolated sampled `host_t0` (`1/64`) eliminating MRV-259 cross-core false sharing.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv274_mc_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::collections::VecDeque;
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
        Burst, CqePeekStats, Eal, EthStats, HostDma, Mbuf, Mempool, Memzone, PcieFunction, Port,
        PortStats, QueuePair, RxQueue, TxQueue, rdtsc_after_loads,
    };
    use dpdk_sys as ffi;
    use mrv206::{
        BAR4_CELL_STRIDE_DEFAULT, BAR4_TOTAL_RING_BYTES, CELL_SEQ_MASK, CTRL_BAR4_STRIDE,
        CTRL_CARD_ACK_GEN, CTRL_CARD_CORES, CTRL_CARD_TX_CORES, CTRL_CREDIT_HYST,
        CTRL_HOST_READY_GEN, CTRL_RX_ZONE_IOVA, CellPoll, ETH_MBUF_BUF_SIZE, FastHist,
        LARGE_SLOT_MASK, MAX_CARD_LANES, MAX_DRAIN, MAX_FRAG_PAYLOAD, MAX_MC_BYTES, MAX_RPC_BYTES,
        MAX_SEG_BYTES, MC_MAGIC_REQ, MC_UDP_MAX_PAYLOAD, MC_UDP_PORT, McCell, OP_DMA, OP_FRAG,
        OP_NET, OP_PROBE_WIRE, OP_PUSH, OP_PUSH_MAX_MC_BYTES, ROCE_HDR_LEN, ROCE_ICRC_LEN,
        ROCE_UDP_PORT, RX_ZONE_BYTES, RoceTemplate, SDP_HDR_LEN, SDP_MBUF_BUF_SIZE, SDP_MTU,
        SDP_UDP_DST_PORT, SYNC_ADDR, cell_tail_tag, credit_line_offset, large_rx_offset,
        mc_udp_opaque, pack_cell_meta, pack_wire_meta, probe_cookie, push_cells_for_mc_len,
        roce_frag_cnt, unpack_cell_meta, unpack_wire_meta, wire_frag_cnt, wire_total_bytes,
    };
    use mrv279::cn106::{
        LMT_RING_SLOTS, LmtEmitter, cntvct_inline, crc32b_hw, crc32d_hw, crc32w_hw,
        load_3x64b_ldpq_regs, load_4x64b_ldpq_regs, load_64b_ldpq_regs, regs_to_words,
    };
    use mrv279::zc::cn106_zc::{
        AdaptiveBackoff, ZcLmtEmitter, addr_dep_ptr, load_4x_u64_stride, load_8x_u64_stride128,
        load_toggle_bytes, load_u64_nc, store_toggle_strb,
    };
    use mrv279::zc::{
        CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, CTRL_ZC_LINES, CTRL_ZC_MODE, PEER_TABLE_OFF,
        SIGN_BIT, ZC_MODE_OFF, ZC_MODE_SG2_U8, check_and_restore_toggles, pack_peer_sync,
        phase_bit_for_seq_slots, unpack_zc_tail,
    };
    use mrv279::{
        MAX_DECOUPLED_LANES, PaddedAtomicU64, bar4_cell_offset_decoupled,
        mc_rpc_seq_from_opaque_16, pack_roce_hdr64_apad2, rx_ring_offset_decoupled,
    };
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT, SLOT_BYTES};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::rt::lock_all_memory;

    const ETH_RX_DESC: u16 = 2048;
    const ETH_TX_DESC_MBUF: u16 = 2048;
    const ETH_TX_DESC_LMT: u16 = 1024; // Strictly < LMT_RING_SLOTS (2048) -> wrap-safe!
    const SDP_DESC: u16 = 2048;
    const DMA_DESC: u16 = 4096;
    const REASM_SLOTS: usize = 2048;
    const REASM_MASK: usize = REASM_SLOTS - 1;
    const STAGE_SLOTS: usize = 256;
    const STAGE_MASK: usize = STAGE_SLOTS - 1;
    const MAX_PEERS: usize = 16;

    // 16 threads x 64 sampled slots = 1024 x 128 B = 128 KiB (zero cross-core false sharing!)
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
    const VCHAN_TO_HOST: u16 = 0;
    const VCHAN_FROM_HOST: u16 = 1;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        CardEcho,
        Sdp,
        Direct,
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
        LmtHybrid,
        Vec4,
        Mbuf,
        ZcSg2,
        ZcVec4,
    }

    impl TxBackend {
        #[inline(always)]
        fn is_zc(self) -> bool {
            matches!(self, TxBackend::ZcSg2 | TxBackend::ZcVec4)
        }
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
        #[arg(long, default_value = "0000:06:00.1,0000:06:00.2,0000:06:00.3,0000:06:00.4")]
        dma_devs: String,
        #[arg(long)]
        no_wc: bool,
        #[arg(long, value_enum, default_value_t = Bar4Mode::Nc)]
        bar4_mode: Bar4Mode,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_nc_dev: String,
        #[arg(long, value_enum, default_value_t = PollMode::AdaptU4)]
        poll_mode: PollMode,
        #[arg(long, value_enum, default_value_t = TxBackend::LmtHybrid)]
        tx_backend: TxBackend,
        #[arg(long, default_value_t = 16)]
        dyn_max: usize,
        /// TX/RX split-core mode (DirectPush only): first `split_rx` lcores are dedicated RX cores,
        /// remaining `n_cores - split_rx` lcores are dedicated TX cores. Default 0 = mixed mode.
        #[arg(long, default_value_t = 0)]
        split_rx: usize,
        /// Optional empty-poll backoff in nanoseconds on TX BAR4 polling (default 0 = tight poll).
        #[arg(long, default_value_t = 0)]
        bar4_backoff_ns: u64,
        /// Rate-adaptive empty-poll backoff (0 ns at W=1, engages `bar4_backoff_ns` only under high rate).
        #[arg(long)]
        adaptive_backoff: bool,
        #[arg(long)]
        no_dma: bool,
        /// Disable RX hot-loop optimization (`as_slice() + clear()` bulk free + payload prefetch) for ablation.
        #[arg(long)]
        no_rx_opt: bool,
        #[arg(long, default_value_t = 0)]
        host_pf: u8,
        #[arg(long, default_value_t = 1)]
        host_vf: u16,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        control: String,
        #[arg(long, default_value = SYNC_ADDR)]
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
                    libc::read(*fd, buf.as_mut_ptr().cast::<libc::c_void>(), std::mem::size_of::<[u64; 3]>())
                };
                if n == std::mem::size_of::<[u64; 3]>() as isize {
                    let pct = if buf[1] == 0 { 100.0 } else { (buf[2] as f64 / buf[1] as f64) * 100.0 };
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
    // Per-core stats and peer tables
    // -------------------------------------------------------------------------
    #[derive(Clone, Default)]
    struct CoreSnapshot {
        eth_rx_pkts: u64,
        eth_tx_pkts: u64,
        rpcs_in: u64,
        rpcs_out: u64,
        small_in: u64,
        large_in: u64,
        small_out: u64,
        large_out: u64,
        bad_wire: u64,
        bad_host: u64,
        torn_bar4: u64,
        bar4_tear_retries: u64,
        dma_failed: u64,
        eth_tx_drops: u64,
        sdp_tx_drops: u64,
        probes: u64,
        bar4_empty_polls: u64,
        bar4_busy_polls: u64,
        lmt_steorl_calls: u64,
        u4_pkts: u64,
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
            self.small_in += o.small_in;
            self.large_in += o.large_in;
            self.small_out += o.small_out;
            self.large_out += o.large_out;
            self.bad_wire += o.bad_wire;
            self.bad_host += o.bad_host;
            self.torn_bar4 += o.torn_bar4;
            self.bar4_tear_retries += o.bar4_tear_retries;
            self.dma_failed += o.dma_failed;
            self.eth_tx_drops += o.eth_tx_drops;
            self.sdp_tx_drops += o.sdp_tx_drops;
            self.probes += o.probes;
            self.bar4_empty_polls += o.bar4_empty_polls;
            self.bar4_busy_polls += o.bar4_busy_polls;
            self.lmt_steorl_calls += o.lmt_steorl_calls;
            self.u4_pkts += o.u4_pkts;
            self.u1_pkts += o.u1_pkts;
            self.fc_gate_stalls += o.fc_gate_stalls;
            self.rx_busy_tsc += o.rx_busy_tsc;
            self.tx_busy_tsc += o.tx_busy_tsc;
            self.wall_tsc += o.wall_tsc;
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

    /// Precomputed RoCEv2 UD templates for hot standard Memcached UDP sizes (`32, 44, 64, 164, 1024 B`),
    /// with automatic on-demand template fallback for any other 4-byte-aligned payload length.
    #[derive(Clone, Copy)]
    struct RocePeer {
        mac: [u8; 6],
        ip: [u8; 4],
        qpn: u32,
        card_mac: [u8; 6],
        card_ip: [u8; 4],
        tpl_32: RoceTemplate,
        hdr64_32: [u64; 8],
        tpl_44: RoceTemplate,
        hdr64_44: [u64; 8],
        tpl_64: RoceTemplate,
        hdr64_64: [u64; 8],
        tpl_164: RoceTemplate,
        hdr64_164: [u64; 8],
        tpl_1024: RoceTemplate,
    }

    impl RocePeer {
        fn new(card_mac: [u8; 6], card_ip: [u8; 4], mac: [u8; 6], ip: [u8; 4], qpn: u32) -> Self {
            let tpl_32 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, 32);
            let tpl_44 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, 44);
            let tpl_64 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, 64);
            let tpl_164 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, 164);
            let tpl_1024 = RoceTemplate::new(card_mac, mac, card_ip, ip, qpn, 1024);
            RocePeer {
                mac,
                ip,
                qpn,
                card_mac,
                card_ip,
                hdr64_32: pack_roce_hdr64_apad2(&tpl_32.hdr),
                tpl_32,
                hdr64_44: pack_roce_hdr64_apad2(&tpl_44.hdr),
                tpl_44,
                hdr64_64: pack_roce_hdr64_apad2(&tpl_64.hdr),
                tpl_64,
                hdr64_164: pack_roce_hdr64_apad2(&tpl_164.hdr),
                tpl_164,
                tpl_1024,
            }
        }

        #[inline(always)]
        fn template_for(&self, payload_len: usize) -> RoceTemplate {
            match payload_len {
                32 => self.tpl_32,
                44 => self.tpl_44,
                64 => self.tpl_64,
                164 => self.tpl_164,
                1024 => self.tpl_1024,
                _ => RoceTemplate::new(self.card_mac, self.mac, self.card_ip, self.ip, self.qpn, payload_len),
            }
        }

        #[inline(always)]
        fn template_and_hdr64_ref(&self, payload_len: usize) -> Option<(&RoceTemplate, &[u64; 8])> {
            match payload_len {
                32 => Some((&self.tpl_32, &self.hdr64_32)),
                44 => Some((&self.tpl_44, &self.hdr64_44)),
                64 => Some((&self.tpl_64, &self.hdr64_64)),
                164 => Some((&self.tpl_164, &self.hdr64_164)),
                _ => None,
            }
        }
    }

    /// Standard IPv4/UDP port 11211 Memcached peer (direct raw Ethernet/IPv4/UDP interoperability).
    #[derive(Clone, Copy)]
    struct StdUdpPeer {
        mac: [u8; 6],
        ip: [u8; 4],
        sport: u16,
        card_mac: [u8; 6],
        card_ip: [u8; 4],
    }

    #[derive(Clone, Copy)]
    enum ClientPeer {
        Roce(RocePeer),
        StdUdp(StdUdpPeer),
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

        fn register_roce_peer(
            &self,
            tid: usize,
            mac: [u8; 6],
            ip: [u8; 4],
            qpn: u32,
            wc_ptr: *mut u8,
        ) -> ClientPeer {
            let idx = tid & (MAX_PEERS - 1);
            let mut g = self.peers.lock().unwrap();
            if let Some(existing @ ClientPeer::Roce(ep)) = g[idx] {
                if ep.qpn == qpn && ep.mac == mac && ep.ip == ip {
                    return existing;
                }
            }
            let rp = RocePeer::new(self.card_mac, self.card_ip, mac, ip, qpn);
            let p = ClientPeer::Roce(rp);
            g[idx] = Some(p);
            if self.hdr_mz_ptr != 0 {
                let base = self.hdr_mz_ptr as *mut u8;
                unsafe {
                    std::ptr::copy_nonoverlapping(rp.tpl_44.hdr.as_ptr(), base.add((idx * 4) * 64), ROCE_HDR_LEN);
                    std::ptr::copy_nonoverlapping(rp.tpl_32.hdr.as_ptr(), base.add((idx * 4 + 1) * 64), ROCE_HDR_LEN);
                    std::ptr::copy_nonoverlapping(rp.tpl_64.hdr.as_ptr(), base.add((idx * 4 + 2) * 64), ROCE_HDR_LEN);
                    std::ptr::copy_nonoverlapping(rp.tpl_164.hdr.as_ptr(), base.add((idx * 4 + 3) * 64), ROCE_HDR_LEN);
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
            p
        }
        fn register_std_udp_peer(&self, tid: usize, mac: [u8; 6], ip: [u8; 4], sport: u16) -> ClientPeer {
            let p = ClientPeer::StdUdp(StdUdpPeer {
                mac,
                ip,
                sport,
                card_mac: self.card_mac,
                card_ip: self.card_ip,
            });
            let mut g = self.peers.lock().unwrap();
            g[tid & (MAX_PEERS - 1)] = Some(p);
            self.peer_gen.fetch_add(1, Ordering::Release);
            p
        }
        fn run_cmd(&self, cmd: u64) -> Option<(CoreSnapshot, FastHist, Vec<CoreSnapshot>)> {
            let _guard = self.cmd_lock.lock().unwrap();
            self.done_cnt.store(0, Ordering::Release);
            let prev_gen = self.cmd_word.load(Ordering::Relaxed) >> 4;
            let next_gen = prev_gen + 1;
            self.cmd_word.store((next_gen << 4) | (cmd & 0xf), Ordering::Release);
            let t0 = Instant::now();
            while self.done_cnt.load(Ordering::Acquire) < self.n_cores as u64 {
                if self.quit.load(Ordering::Relaxed) || t0.elapsed() > Duration::from_secs(3) {
                    return None;
                }
                std::thread::sleep(Duration::from_micros(100));
            }
            if cmd == 2 {
                let per = self.per_core_snap.lock().unwrap().clone();
                let mut tot = CoreSnapshot::default();
                for p in &per {
                    tot.add_assign(p);
                }
                let mut merged = FastHist::new();
                for h in self.per_core_hist.lock().unwrap().iter() {
                    merged.merge_from(h);
                }
                Some((tot, merged, per))
            } else {
                Some((CoreSnapshot::default(), FastHist::new(), Vec::new()))
            }
        }
    }

    #[derive(Clone, Copy, Default)]
    struct ReasmMeta {
        rpc_seq: u64,
        mc_len: u16,
        mask: u16,
        frag_cnt: u8,
    }

    struct ToHostJob {
        rpc_seq: u64,
        mc_len: u16,
        total_bytes: usize,
        frag_cnt: u8,
        tid: u8,
        large_slot: usize,
    }

    struct FromHostJob {
        tx_slot: usize,
        rpc_seq: u64,
        mc_len: u16,
        frag_cnt: u8,
        tid: u8,
    }

    #[derive(Clone, Copy)]
    struct DrainedPush {
        mc_len: u16,
        tid: u8,
        cells: u8,
        extra: [McCell; 4],
    }

    #[inline(always)]
    unsafe fn decode_mc_regs(
        qs: [std::arch::aarch64::uint64x2_t; 4],
        expected_seq: u64,
    ) -> CellPoll {
        let w = unsafe { regs_to_words(qs) };
        if (w[0] & CELL_SEQ_MASK) != (expected_seq & CELL_SEQ_MASK) {
            return CellPoll::Empty;
        }
        if w[7] != cell_tail_tag(&w) {
            return CellPoll::Torn;
        }
        CellPoll::Ready(McCell { w })
    }

    /// Fused register -> core-private L2-hot staging ring + ARM64 hardware CRC-32 + LMT-Hybrid/Vec4 push
    /// for Memcached Binary UDP replies (`mc_len <= 192 B` over RoCEv2 UD).
    #[target_feature(enable = "crc")]
    #[inline]
    unsafe fn stage_mc_push_lmt(
        lmt: &mut LmtEmitter,
        tx_backend: TxBackend,
        rp: &RocePeer,
        mc_len: usize,
        cells: usize,
        extra: &[McCell; 4],
    ) -> bool {
        let (slot_va, slot_iova) = lmt.alloc_ring_slot();
        if mc_len == 44 && cells == 1 {
            // Ultra-hot Memcached get8 fast path: 44 B reply + 4 B ICRC = 48 B (single cache line!)
            let tpl = &rp.tpl_44;
            let pay_ptr = if tx_backend == TxBackend::Vec4 {
                unsafe {
                    std::ptr::copy_nonoverlapping(tpl.hdr.as_ptr(), slot_va, ROCE_HDR_LEN);
                    slot_va.add(ROCE_HDR_LEN)
                }
            } else {
                slot_va
            };
            let w = &extra[0].w;
            let mut crc = tpl.crc_seed;
            unsafe {
                let p = pay_ptr.cast::<u64>();
                p.write_unaligned(w[1]);
                p.add(1).write_unaligned(w[2]);
                p.add(2).write_unaligned(w[3]);
                p.add(3).write_unaligned(w[4]);
                p.add(4).write_unaligned(w[5]);
                crc = crc32d_hw(crc, w[1]);
                crc = crc32d_hw(crc, w[2]);
                crc = crc32d_hw(crc, w[3]);
                crc = crc32d_hw(crc, w[4]);
                crc = crc32d_hw(crc, w[5]);
                let tail4 = w[6] as u32;
                crc = crc32w_hw(crc, tail4);
                let icrc = !crc;
                let w6_icrc = (tail4 as u64) | ((icrc as u64) << 32);
                p.add(5).write_unaligned(w6_icrc);
            }
            if tx_backend == TxBackend::Vec4 {
                lmt.push_vec4(slot_iova, (ROCE_HDR_LEN + 44 + ROCE_ICRC_LEN) as u16);
            } else {
                lmt.push_hybrid_roce(&rp.hdr64_44, slot_iova, (44 + ROCE_ICRC_LEN) as u16);
            }
            return true;
        }

        let pad_cnt = (4 - (mc_len & 3)) & 3;
        let roce_pay_len = mc_len + pad_cnt;
        #[allow(unused_assignments)]
        let mut tpl_owned: Option<RoceTemplate> = None;
        #[allow(unused_assignments)]
        let mut hdr64_owned: Option<[u64; 8]> = None;
        let (tpl_ref, hdr64_ref): (&RoceTemplate, &[u64; 8]) =
            if pad_cnt == 0 {
                if let Some((tr, hr)) = rp.template_and_hdr64_ref(roce_pay_len) {
                    (tr, hr)
                } else {
                    let t = rp.template_for(roce_pay_len);
                    let h = pack_roce_hdr64_apad2(&t.hdr);
                    tpl_owned = Some(t);
                    hdr64_owned = Some(h);
                    (tpl_owned.as_ref().unwrap(), hdr64_owned.as_ref().unwrap())
                }
            } else {
                let mut t = rp.template_for(roce_pay_len);
                t.hdr[43] = (pad_cnt as u8) << 4;
                let mut masked = [0u8; 56];
                masked[0..8].fill(0xff);
                masked[8..56].copy_from_slice(&t.hdr[14..62]);
                masked[8 + 1] = 0xff;
                masked[8 + 8] = 0xff;
                masked[8 + 10] = 0xff;
                masked[8 + 11] = 0xff;
                masked[8 + 20 + 6] = 0xff;
                masked[8 + 20 + 7] = 0xff;
                masked[8 + 28 + 4] = 0xff;
                t.crc_seed = mrv206::crc32_sw_update(0xffff_ffff, &masked);
                let h = pack_roce_hdr64_apad2(&t.hdr);
                tpl_owned = Some(t);
                hdr64_owned = Some(h);
                (tpl_owned.as_ref().unwrap(), hdr64_owned.as_ref().unwrap())
            };

        let pay_ptr = if tx_backend == TxBackend::Vec4 {
            unsafe {
                std::ptr::copy_nonoverlapping(tpl_ref.hdr.as_ptr(), slot_va, ROCE_HDR_LEN);
                slot_va.add(ROCE_HDR_LEN)
            }
        } else {
            slot_va
        };

        unsafe {
            for c in 0..cells {
                let off = c * 48;
                let take = mc_len.saturating_sub(off).min(48);
                std::ptr::copy_nonoverlapping(
                    extra[c].payload_bytes().as_ptr(),
                    pay_ptr.add(off),
                    take,
                );
            }
            if pad_cnt > 0 {
                std::ptr::write_bytes(pay_ptr.add(mc_len), 0, pad_cnt);
            }
            let mut crc = tpl_ref.crc_seed;
            let mut p = pay_ptr as *const u8;
            let mut rem = roce_pay_len;
            while rem >= 8 {
                crc = crc32d_hw(crc, p.cast::<u64>().read_unaligned());
                p = p.add(8);
                rem -= 8;
            }
            if rem >= 4 {
                crc = crc32w_hw(crc, p.cast::<u32>().read_unaligned());
                p = p.add(4);
                rem -= 4;
            }
            while rem > 0 {
                crc = crc32b_hw(crc, *p);
                p = p.add(1);
                rem -= 1;
            }
            let icrc = !crc;
            pay_ptr.add(roce_pay_len).cast::<u32>().write_unaligned(icrc);
        }

        if tx_backend == TxBackend::Vec4 {
            lmt.push_vec4(slot_iova, (ROCE_HDR_LEN + roce_pay_len + ROCE_ICRC_LEN) as u16);
        } else {
            lmt.push_hybrid_roce(hdr64_ref, slot_iova, (roce_pay_len + ROCE_ICRC_LEN) as u16);
        }
        true
    }
    fn read_xstats_json(st: &PortStats<'_, '_>) -> String {
        let Ok(xs) = st.xstats() else {
            return "{}".to_string();
        };
        let mut parts = Vec::new();
        for (name, val) in xs {
            if name.contains("drop")
                || name.contains("err")
                || name.contains("miss")
                || name.contains("nombuf")
                || name.contains("pause")
                || name.contains("fcs")
            {
                if val > 0 {
                    parts.push(format!("\"{name}\":{val}"));
                }
            }
        }
        format!("{{{}}}", parts.join(","))
    }

    #[allow(clippy::too_many_arguments)]
    fn format_stats(
        mode: Mode,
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
        eth_st: &EthStats,
        eth_xstats: &str,
        sdp_st: Option<&EthStats>,
    ) -> String {
        let per_in: Vec<String> = per_core.iter().map(|c| c.rpcs_in.to_string()).collect();
        let per_out: Vec<String> = per_core.iter().map(|c| c.rpcs_out.to_string()).collect();
        let per_b4e: Vec<String> = per_core.iter().map(|c| c.bar4_empty_polls.to_string()).collect();
        let per_b4b: Vec<String> = per_core.iter().map(|c| c.bar4_busy_polls.to_string()).collect();
        let per_rx_pct_v: Vec<f64> = per_core
            .iter()
            .map(|c| if c.wall_tsc > 0 { 100.0 * (c.rx_busy_tsc as f64) / (c.wall_tsc as f64) } else { 0.0 })
            .collect();
        let per_tx_pct_v: Vec<f64> = per_core
            .iter()
            .map(|c| if c.wall_tsc > 0 { 100.0 * (c.tx_busy_tsc as f64) / (c.wall_tsc as f64) } else { 0.0 })
            .collect();
        let per_rx_pct: Vec<String> = per_rx_pct_v.iter().map(|v| format!("{v:.2}")).collect();
        let per_tx_pct: Vec<String> = per_tx_pct_v.iter().map(|v| format!("{v:.2}")).collect();
        let rx_busy_pct_avg = if split_rx > 0 {
            per_rx_pct_v.iter().take(n_rx).sum::<f64>() / (n_rx.max(1) as f64)
        } else {
            per_rx_pct_v.iter().sum::<f64>() / (n_cores.max(1) as f64)
        };
        let tx_busy_pct_avg = if split_rx > 0 {
            per_tx_pct_v.iter().skip(n_rx).take(n_tx).sum::<f64>() / (n_tx.max(1) as f64)
        } else {
            per_tx_pct_v.iter().sum::<f64>() / (n_cores.max(1) as f64)
        };
        let wall_s = per_core
            .first()
            .map_or(0.0, |c| if tsc_hz > 0.0 { (c.wall_tsc as f64) / tsc_hz } else { 0.0 });
        let avg_lmt_batch = if tot.lmt_steorl_calls > 0 {
            (tot.small_out as f64) / (tot.lmt_steorl_calls as f64)
        } else {
            0.0
        };
        let u4_pct = if tot.u4_pkts + tot.u1_pkts > 0 {
            100.0 * (tot.u4_pkts as f64) / ((tot.u4_pkts + tot.u1_pkts) as f64)
        } else {
            0.0
        };
        let sdp_str = match sdp_st {
            Some(s) => format!(
                ",\"sdp_ipackets\":{},\"sdp_opackets\":{},\"sdp_imissed\":{},\"sdp_ierrors\":{},\"sdp_oerrors\":{},\"sdp_rx_nombuf\":{}",
                s.ipackets, s.opackets, s.imissed, s.ierrors, s.oerrors, s.rx_nombuf
            ),
            None => String::new(),
        };
        format!(
            "{{\"mode\":\"{:?}\",\"rx_mode\":\"{:?}\",\"bar4_mode\":\"{:?}\",\"poll_mode\":\"{:?}\",\"tx_backend\":\"{:?}\",\"dyn_max\":{},\"n_cores\":{},\"n_rx\":{},\"n_tx\":{},\"n_rx_lanes\":{},\"n_bar4_lanes\":{},\"split\":{},\"rx_opt\":{},\"wall_s\":{:.6},\"rx_busy_pct_avg\":{:.2},\"tx_busy_pct_avg\":{:.2},\"bar4_backoff_ns\":{},\"fc_gate_stalls\":{},\"eth_rx_pkts\":{},\"eth_tx_pkts\":{},\"rpcs_in\":{},\"rpcs_out\":{},\"small_in\":{},\"large_in\":{},\"small_out\":{},\"large_out\":{},\"bar4_empty_polls\":{},\"bar4_busy_polls\":{},\"lmt_steorl_calls\":{},\"avg_lmt_batch\":{:.2},\"u4_pkts\":{},\"u1_pkts\":{},\"u4_pct\":{:.2},\"per_core_in\":[{}],\"per_core_out\":[{}],\"per_core_bar4_empty\":[{}],\"per_core_bar4_busy\":[{}],\"per_core_rx_busy_pct\":[{}],\"per_core_tx_busy_pct\":[{}],\"bad_wire\":{},\"bad_host\":{},\"torn_bar4\":{},\"bar4_tear_retries\":{},\"dma_failed\":{},\"eth_tx_drops\":{},\"sdp_tx_drops\":{},\"probes\":{},\"cqe\":{{\"peek_empty\":{},\"peek_hit\":{},\"ldadda_calls\":{},\"pkts_popped\":{},\"w9_wait_retries\":{},\"watchdog_ldadda\":{},\"watchdog_head_mismatch\":{},\"err_pkts_freed\":{},\"mseg_pkts\":{},\"fallback_ldadda\":{}}},\"host_rtt_cnt\":{},\"host_rtt_p50_us\":{:.3},\"host_rtt_p99_us\":{:.3},\"host_rtt_mean_us\":{:.3},\"eth_ipackets\":{},\"eth_opackets\":{},\"eth_ibytes\":{},\"eth_obytes\":{},\"eth_imissed\":{},\"eth_ierrors\":{},\"eth_oerrors\":{},\"eth_rx_nombuf\":{},\"eth_xstats_nz\":{}{}}}",
            mode,
            rx_mode,
            bar4_mode,
            poll_mode,
            tx_backend,
            dyn_max,
            n_cores,
            n_rx,
            n_tx,
            n_rx_lanes,
            n_bar4_lanes,
            split_rx > 0,
            rx_opt,
            wall_s,
            rx_busy_pct_avg,
            tx_busy_pct_avg,
            bar4_backoff_ns,
            tot.fc_gate_stalls,
            tot.eth_rx_pkts,
            tot.eth_tx_pkts,
            tot.rpcs_in,
            tot.rpcs_out,
            tot.small_in,
            tot.large_in,
            tot.small_out,
            tot.large_out,
            tot.bar4_empty_polls,
            tot.bar4_busy_polls,
            tot.lmt_steorl_calls,
            avg_lmt_batch,
            tot.u4_pkts,
            tot.u1_pkts,
            u4_pct,
            per_in.join(","),
            per_out.join(","),
            per_b4e.join(","),
            per_b4b.join(","),
            per_rx_pct.join(","),
            per_tx_pct.join(","),
            tot.bad_wire,
            tot.bad_host,
            tot.torn_bar4,
            tot.bar4_tear_retries,
            tot.dma_failed,
            tot.eth_tx_drops,
            tot.sdp_tx_drops,
            tot.probes,
            tot.cqe.peek_empty,
            tot.cqe.peek_hit,
            tot.cqe.ldadda_calls,
            tot.cqe.pkts_popped,
            tot.cqe.w9_wait_retries,
            tot.cqe.watchdog_ldadda,
            tot.cqe.watchdog_head_mismatch,
            tot.cqe.err_pkts_freed,
            tot.cqe.mseg_pkts,
            tot.cqe.fallback_ldadda,
            hist.count(),
            hist.quantile_us(0.50),
            hist.quantile_us(0.99),
            hist.mean_us(),
            eth_st.ipackets,
            eth_st.opackets,
            eth_st.ibytes,
            eth_st.obytes,
            eth_st.imissed,
            eth_st.ierrors,
            eth_st.oerrors,
            eth_st.rx_nombuf,
            eth_xstats,
            sdp_str
        )
    }

    enum EthRxKind<'a> {
        Roce { src_mac: [u8; 6], src_ip: [u8; 4], src_qpn: u32, payload: &'a [u8] },
        StdUdp { src_mac: [u8; 6], src_ip: [u8; 4], sport: u16, payload: &'a [u8] },
        ArpReq { src_mac: [u8; 6], src_ip: [u8; 4] },
    }

    #[inline(always)]
    fn parse_eth_packet<'a>(frame: &'a [u8], card_ip: [u8; 4]) -> Option<EthRxKind<'a>> {
        if frame.len() < 42 {
            return None;
        }
        if frame[12] == 0x08 && frame[13] == 0x06 {
            // ARP request for card_ip (supports standard IPv4/UDP port 11211 clients)
            if frame[20] == 0x00 && frame[21] == 0x01 && frame[38..42] == card_ip {
                let mut src_mac = [0u8; 6];
                src_mac.copy_from_slice(&frame[22..28]);
                let mut src_ip = [0u8; 4];
                src_ip.copy_from_slice(&frame[28..32]);
                return Some(EthRxKind::ArpReq { src_mac, src_ip });
            }
            return None;
        }
        if frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
            return None;
        }
        let sport = u16::from_be_bytes([frame[34], frame[35]]);
        let dport = u16::from_be_bytes([frame[36], frame[37]]);
        let udp_len = u16::from_be_bytes([frame[38], frame[39]]) as usize;
        if dport == ROCE_UDP_PORT {
            if frame.len() < ROCE_HDR_LEN + 32 + ROCE_ICRC_LEN || frame[42] != 0x64 {
                return None;
            }
            if udp_len < 8 + 12 + 8 + 32 + ROCE_ICRC_LEN {
                return None;
            }
            let payload_len = udp_len - 8 - 12 - 8 - ROCE_ICRC_LEN;
            let pad_cnt = ((frame[43] >> 4) & 3) as usize;
            let payload_end = ROCE_HDR_LEN + payload_len;
            if payload_end + ROCE_ICRC_LEN > frame.len() || pad_cnt > payload_len {
                return None;
            }
            let mut src_mac = [0u8; 6];
            src_mac.copy_from_slice(&frame[6..12]);
            let mut src_ip = [0u8; 4];
            src_ip.copy_from_slice(&frame[26..30]);
            let src_qpn = u32::from_be_bytes([0, frame[59], frame[60], frame[61]]);
            return Some(EthRxKind::Roce {
                src_mac,
                src_ip,
                src_qpn,
                payload: &frame[ROCE_HDR_LEN..payload_end - pad_cnt],
            });
        }
        if dport == MC_UDP_PORT {
            if udp_len < 8 + 32 {
                return None;
            }
            let mc_len = udp_len - 8;
            if 42 + mc_len > frame.len() {
                return None;
            }
            let mut src_mac = [0u8; 6];
            src_mac.copy_from_slice(&frame[6..12]);
            let mut src_ip = [0u8; 4];
            src_ip.copy_from_slice(&frame[26..30]);
            return Some(EthRxKind::StdUdp {
                src_mac,
                src_ip,
                sport,
                payload: &frame[42..42 + mc_len],
            });
        }
        None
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

    fn build_arp_reply_mbuf<'e>(
        pool: &Mempool<'e>,
        card_mac: [u8; 6],
        card_ip: [u8; 4],
        dst_mac: [u8; 6],
        dst_ip: [u8; 4],
    ) -> Option<Mbuf<'e>> {
        let mut m = pool.alloc()?;
        let dst = m.append(60)?;
        dst.fill(0);
        dst[0..6].copy_from_slice(&dst_mac);
        dst[6..12].copy_from_slice(&card_mac);
        dst[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        dst[14..16].copy_from_slice(&1u16.to_be_bytes());
        dst[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
        dst[18] = 6;
        dst[19] = 4;
        dst[20..22].copy_from_slice(&2u16.to_be_bytes());
        dst[22..28].copy_from_slice(&card_mac);
        dst[28..32].copy_from_slice(&card_ip);
        dst[32..38].copy_from_slice(&dst_mac);
        dst[38..42].copy_from_slice(&dst_ip);
        Some(m)
    }

    #[inline(always)]
    fn build_roce_raw_mbuf<'e>(pool: &Mempool<'e>, peer: &RocePeer, payload: &[u8]) -> Option<Mbuf<'e>> {
        let pad_cnt = (4 - (payload.len() & 3)) & 3;
        let roce_pay_len = payload.len() + pad_cnt;
        let mut tpl = peer.template_for(roce_pay_len);
        if pad_cnt != 0 {
            tpl.hdr[43] = (pad_cnt as u8) << 4;
            let mut masked = [0u8; 56];
            masked[0..8].fill(0xff);
            masked[8..56].copy_from_slice(&tpl.hdr[14..62]);
            masked[8 + 1] = 0xff;
            masked[8 + 8] = 0xff;
            masked[8 + 10] = 0xff;
            masked[8 + 11] = 0xff;
            masked[8 + 20 + 6] = 0xff;
            masked[8 + 20 + 7] = 0xff;
            masked[8 + 28 + 4] = 0xff;
            tpl.crc_seed = mrv206::crc32_sw_update(0xffff_ffff, &masked);
        }
        let mut m = pool.alloc()?;
        let total = ROCE_HDR_LEN + roce_pay_len + ROCE_ICRC_LEN;
        let dst = m.append(total as u16)?;
        dst[..ROCE_HDR_LEN].copy_from_slice(&tpl.hdr);
        dst[ROCE_HDR_LEN..ROCE_HDR_LEN + payload.len()].copy_from_slice(payload);
        if pad_cnt > 0 {
            dst[ROCE_HDR_LEN + payload.len()..ROCE_HDR_LEN + roce_pay_len].fill(0);
        }
        let icrc = tpl.icrc(&dst[ROCE_HDR_LEN..ROCE_HDR_LEN + roce_pay_len]);
        dst[ROCE_HDR_LEN + roce_pay_len..total].copy_from_slice(&icrc.to_le_bytes());
        Some(m)
    }

    fn build_std_udp_mbuf<'e>(pool: &Mempool<'e>, peer: &StdUdpPeer, dgram: &[u8]) -> Option<Mbuf<'e>> {
        let mut m = pool.alloc()?;
        let total = 42 + dgram.len();
        let dst = m.append(total as u16)?;
        dst[0..6].copy_from_slice(&peer.mac);
        dst[6..12].copy_from_slice(&peer.card_mac);
        dst[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip_tot = (20 + 8 + dgram.len()) as u16;
        dst[14] = 0x45;
        dst[15] = 0x00;
        dst[16..18].copy_from_slice(&ip_tot.to_be_bytes());
        dst[18..20].copy_from_slice(&0x2060u16.to_be_bytes());
        dst[20..22].copy_from_slice(&0x4000u16.to_be_bytes());
        dst[22] = 64;
        dst[23] = 17;
        dst[24..26].copy_from_slice(&0u16.to_be_bytes());
        dst[26..30].copy_from_slice(&peer.card_ip);
        dst[30..34].copy_from_slice(&peer.ip);
        let mut sum: u32 = 0;
        for i in (14..34).step_by(2) {
            sum += u16::from_be_bytes([dst[i], dst[i + 1]]) as u32;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        dst[24..26].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        let ulen = (8 + dgram.len()) as u16;
        dst[34..36].copy_from_slice(&MC_UDP_PORT.to_be_bytes());
        dst[36..38].copy_from_slice(&peer.sport.to_be_bytes());
        dst[38..40].copy_from_slice(&ulen.to_be_bytes());
        dst[40..42].copy_from_slice(&0u16.to_be_bytes());
        dst[42..total].copy_from_slice(dgram);
        Some(m)
    }

    /// Emit standard Memcached Binary UDP reply (`mc_slice[0..mc_len]`) out `eth0`:
    ///   - `ClientPeer::StdUdp`: native IPv4/UDP port 11211 packets (1..N `<= 1400 B` standard Memcached datagrams)
    ///   - `ClientPeer::Roce`:   raw zero-wrapper Memcached Binary UDP when `mc_len <= 1024 B`;
    ///                           `1024 B` RoCEv2 UD link-MTU segments (`OP_FRAG`) only when `mc_len > 1024 B`.
    #[inline(always)]
    fn send_mc_to_eth<'e>(
        eth_pool: &Mempool<'e>,
        tq: &mut TxQueue<'_, 'e>,
        eth_tx: &mut Burst<'e, MAX_DRAIN>,
        peer: &ClientPeer,
        rpc_seq: u64,
        mc_slice: &[u8],
        cnt: &mut CoreSnapshot,
    ) {
        let mc_len = mc_slice.len();
        match peer {
            ClientPeer::StdUdp(up) => {
                let mut off = 0usize;
                while off < mc_len {
                    let take = MC_UDP_MAX_PAYLOAD.min(mc_len - off);
                    if let Some(m) = build_std_udp_mbuf(eth_pool, up, &mc_slice[off..off + take]) {
                        if let Err(m_back) = eth_tx.push(m) {
                            flush_txq(tq, eth_tx, &mut cnt.eth_tx_drops);
                            let _ = eth_tx.push(m_back);
                        }
                        cnt.eth_tx_pkts += 1;
                    } else {
                        cnt.eth_tx_drops += 1;
                    }
                    off += take;
                }
            }
            ClientPeer::Roce(rp) => {
                let frag_cnt = roce_frag_cnt(mc_len);
                if frag_cnt == 1 {
                    if let Some(m) = build_roce_raw_mbuf(eth_pool, rp, mc_slice) {
                        if let Err(m_back) = eth_tx.push(m) {
                            flush_txq(tq, eth_tx, &mut cnt.eth_tx_drops);
                            let _ = eth_tx.push(m_back);
                        }
                        cnt.eth_tx_pkts += 1;
                    } else {
                        cnt.eth_tx_drops += 1;
                    }
                } else {
                    let tpl = rp.template_for(MAX_SEG_BYTES);
                    for f in 0..(frag_cnt as usize) {
                        let start = f * MAX_FRAG_PAYLOAD;
                        let end = (start + MAX_FRAG_PAYLOAD).min(mc_len);
                        let chunk = &mc_slice[start..end];
                        let Some(mut m) = eth_pool.alloc() else {
                            cnt.eth_tx_drops += 1;
                            continue;
                        };
                        let total = ROCE_HDR_LEN + MAX_SEG_BYTES + ROCE_ICRC_LEN;
                        let Some(dst) = m.append(total as u16) else {
                            cnt.eth_tx_drops += 1;
                            continue;
                        };
                        dst[..ROCE_HDR_LEN].copy_from_slice(&tpl.hdr);
                        let pay = &mut dst[ROCE_HDR_LEN..ROCE_HDR_LEN + MAX_SEG_BYTES];
                        let wf = pack_wire_meta(rpc_seq, mc_len as u16, f as u8, frag_cnt, OP_FRAG);
                        pay[0..8].copy_from_slice(&wf.to_le_bytes());
                        pay[8..8 + chunk.len()].copy_from_slice(chunk);
                        if chunk.len() < MAX_FRAG_PAYLOAD {
                            pay[8 + chunk.len()..MAX_SEG_BYTES - 8].fill(0);
                        }
                        pay[MAX_SEG_BYTES - 8..MAX_SEG_BYTES].copy_from_slice(&wf.to_le_bytes());
                        let icrc = tpl.icrc(&dst[ROCE_HDR_LEN..ROCE_HDR_LEN + MAX_SEG_BYTES]);
                        dst[ROCE_HDR_LEN + MAX_SEG_BYTES..total].copy_from_slice(&icrc.to_le_bytes());
                        if let Err(m_back) = eth_tx.push(m) {
                            flush_txq(tq, eth_tx, &mut cnt.eth_tx_drops);
                            let _ = eth_tx.push(m_back);
                        }
                        cnt.eth_tx_pkts += 1;
                    }
                }
            }
        }
        if eth_tx.len() >= 16 {
            flush_txq(tq, eth_tx, &mut cnt.eth_tx_drops);
        }
    }

    #[inline(always)]
    fn reasm_index(rpc_seq: u64) -> usize {
        let tid = ((rpc_seq >> 34) & 0xf) as usize;
        let lseq = (rpc_seq & 127) as usize;
        (tid * 128 + lseq) & REASM_MASK
    }

    /// Build 48 B aligned Eth(14) + IPv4(20) + UDP(8) + Pad(6) template for SDP frames.
    fn build_sdp_hdr(dst_mac: [u8; 6], src_mac: [u8; 6], core_id: usize, payload_len: usize) -> [u8; SDP_HDR_LEN] {
        let mut hdr = [0u8; SDP_HDR_LEN];
        hdr[0..6].copy_from_slice(&dst_mac);
        hdr[6..12].copy_from_slice(&src_mac);
        hdr[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip_tot = (20 + 8 + 6 + payload_len) as u16;
        hdr[14] = 0x45;
        hdr[15] = 0x00;
        hdr[16..18].copy_from_slice(&ip_tot.to_be_bytes());
        hdr[18..20].copy_from_slice(&0x2060u16.to_be_bytes());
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
        dma: Option<HostDma<'e>>,
        reasm_ptr: usize,
        reasm_iova: u64,
        tx_stage_ptr: usize,
        tx_stage_iova: u64,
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
        let _ = lock_all_memory();
        let (eal, _) = Eal::init(eal_args)?;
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

        // 1. Physical 100GbE `eth0` (n_rx RxQ RSS, n_tx (+ n_rx probe in split mode) TxQ)
        let eth_id = Port::by_name(&eal, &args.eth_dev)?;
        let eth_sock = Port::socket_of(&eal, eth_id);
        let eth_rx_q = n_rx as u16;
        let eth_tx_q = if split_rx > 0 { (n_tx + n_rx) as u16 } else { n_cores as u16 };
        let eth_pool_sz = (16384 * (n_rx.max(n_tx) as u32)).min(65535);
        let eth_pool = Mempool::new_with_buf_size(&eal, "m274_mc_eth_pool", eth_pool_sz, ETH_MBUF_BUF_SIZE, eth_sock)?;
        let tx_offloads = match args.tx_backend {
            TxBackend::LmtHybrid | TxBackend::ZcSg2 => unsafe {
                ffi::dpdk_sys_tx_offload_multi_segs()
            },
            TxBackend::Vec4 | TxBackend::ZcVec4 => unsafe {
                ffi::dpdk_sys_tx_offload_mbuf_fast_free()
            },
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
        let hdr_mz = Memzone::reserve_contiguous(&eal, "m279_mc_hdrs", 8192, eth_sock, 4096)?;
        unsafe { std::ptr::write_bytes(hdr_mz.as_ptr(), 0, 8192) };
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

        // 2. Optional 4-queue `sdp1-1` in `--mode sdp`
        let sdp_pool: Option<Mempool<'_>>;
        let mut sdp_port: Option<Port<'_>>;
        let sdp_card_mac: [u8; 6];
        if args.mode == Mode::Sdp {
            let sdp_id = Port::by_name(&eal, &args.sdp_dev)?;
            let sdp_sock = Port::socket_of(&eal, sdp_id);
            let sp = Mempool::new_with_buf_size(&eal, "m206_sdp_pool", 16384, SDP_MBUF_BUF_SIZE, sdp_sock)?;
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
            sdp_card_mac = [0x02, 0x20, 0x60, 0x00, 0x00, 0x02];
            sdp_port = None;
            sdp_pool = None;
        }

        // 3. Per-lane contiguous reasm (n_rx) & tx_stage (n_tx) memzones
        let mut reasm_mzs: Vec<Memzone<'_>> = Vec::with_capacity(n_rx);
        for c in 0..n_rx {
            let rmz = Memzone::reserve_contiguous(
                &eal,
                &format!("m206_reasm_{c}"),
                REASM_SLOTS * MAX_RPC_BYTES,
                eth_sock,
                4096,
            )?;
            unsafe { std::ptr::write_bytes(rmz.as_ptr(), 0, REASM_SLOTS * MAX_RPC_BYTES) };
            reasm_mzs.push(rmz);
        }
        let mut stage_mzs: Vec<Memzone<'_>> = Vec::with_capacity(n_tx);
        for c in 0..n_tx {
            let smz = Memzone::reserve_contiguous(
                &eal,
                &format!("m206_stage_{c}"),
                STAGE_SLOTS * MAX_RPC_BYTES,
                eth_sock,
                4096,
            )?;
            unsafe { std::ptr::write_bytes(smz.as_ptr(), 0, STAGE_SLOTS * MAX_RPC_BYTES) };
            stage_mzs.push(smz);
        }
        let lmt_ring_stride: usize = if args.tx_backend == TxBackend::Vec4 { 320 } else { 256 };
        let mut lmt_mzs: Vec<Memzone<'_>> = Vec::with_capacity(n_tx);
        for c in 0..n_tx {
            let lmz = Memzone::reserve_contiguous(
                &eal,
                &format!("m274_mc_lmt_{c}"),
                LMT_RING_SLOTS * lmt_ring_stride,
                eth_sock,
                4096,
            )?;
            unsafe { std::ptr::write_bytes(lmz.as_ptr(), 0, LMT_RING_SLOTS * lmt_ring_stride) };
            lmt_mzs.push(lmz);
        }

        // 4. DirectPush BAR4 + up to 8 PEM0 WC windows (regions 255..255-n_rx+1) + optional DPI VFs
        let bar4_mz: Option<Memzone<'_>>;
        let _bar4_win: Option<Bar4Window>;
        let _bar4_nc: Option<testbed::bar4_nc::Bar4NcMapping>;
        let mut wc_wins: Vec<Option<OutboundWindow>> = (0..n_cores).map(|_| None).collect();
        let mut dmas: Vec<Option<HostDma<'_>>> = (0..n_cores).map(|_| None).collect();

        if args.mode == Mode::Direct {
            let mz = Memzone::reserve_contiguous(&eal, "m206_bar4", SLOT_BYTES, eth_sock, SLOT_BYTES as u32)?;
            unsafe {
                std::ptr::write_bytes(mz.as_ptr(), 0, SLOT_BYTES);
                mz.as_ptr().add(READY_OFFSET).cast::<u64>().write_volatile(READY);
                mz.as_ptr().add(NONCE_OFFSET).cast::<u64>().write_volatile(0);
                mz.as_ptr().add(CTRL_CARD_CORES).cast::<u64>().write_volatile(n_rx as u64);
                mz.as_ptr().add(CTRL_CARD_TX_CORES).cast::<u64>().write_volatile(n_tx as u64);
            }
            let pa = mz.phys_addr().ok_or("rte_mem_virt2phy failed on BAR4 memzone")?;
            let bw = Bar4Window::claim(SLOT, pa)?;
            let dma_list: Vec<&str> = if args.no_dma {
                Vec::new()
            } else {
                args.dma_devs.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect()
            };
            let host = PcieFunction { core: 0, pf: args.host_pf, vf: args.host_vf };
            let n_wc = if split_rx == 0 {
                n_cores.min(8)
            } else if n_rx + n_tx <= 8 {
                n_cores
            } else {
                n_rx.min(8)
            };
            for r in 0..n_wc {
                wc_wins[r] = Some(OutboundWindow::claim(255 - r, args.host_pf, args.host_vf, !args.no_wc)?);
            }
            if split_rx == 0 && !dma_list.is_empty() && dma_list.len() >= n_cores {
                for c in 0..n_cores {
                    let dma = HostDma::start_bidir(&eal, dma_list[c], DMA_DESC, host)?;
                    dmas[c] = Some(dma);
                }
            }
            bar4_mz = Some(mz);
            _bar4_win = Some(bw);
            _bar4_nc = if args.bar4_mode == Bar4Mode::Nc {
                let nc = testbed::bar4_nc::Bar4NcMapping::open_and_map(
                    &args.bar4_nc_dev,
                    bar4_mz.as_ref().unwrap().as_ptr(),
                    pa,
                )?;
                eprintln!("mrv274_mc_card: BAR4 response ring mapped MT_NORMAL_NC (par={:#018x})", nc.par_el1);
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
            TxBackend::ZcVec4 => args.dyn_max.clamp(1, 64),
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
                    dma: dmas[c].take(),
                    reasm_ptr: reasm_mzs[c].as_ptr() as usize,
                    reasm_iova: reasm_mzs[c].iova(),
                    tx_stage_ptr: stage_mzs[c].as_ptr() as usize,
                    tx_stage_iova: stage_mzs[c].iova(),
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
                    dma: None,
                    reasm_ptr: reasm_mzs[r].as_ptr() as usize,
                    reasm_iova: reasm_mzs[r].iova(),
                    tx_stage_ptr: 0,
                    tx_stage_iova: 0,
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
                    wc_win: wc_wins[n_rx + t].take(),
                    dma: None,
                    reasm_ptr: 0,
                    reasm_iova: 0,
                    tx_stage_ptr: stage_mzs[t].as_ptr() as usize,
                    tx_stage_iova: stage_mzs[t].iova(),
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
                Mode::CardEcho => "card_echo ready",
                Mode::Sdp => "sdp ready",
                Mode::Direct => "direct ready",
            };
            println!(
                "MRV279_MC_CARD {ready_name} n_cores={} n_rx={} n_tx={} split={} rx_opt={} rx_mode={:?} bar4_mode={:?} poll_mode={:?} tx_backend={:?} dyn_max={} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} tsc_hz={:.0}",
                n_cores,
                n_rx,
                n_tx,
                split_rx > 0,
                rx_opt,
                rx_mode,
                bar4_mode,
                poll_mode,
                tx_backend,
                dyn_max,
                card_mac[0],
                card_mac[1],
                card_mac[2],
                card_mac[3],
                card_mac[4],
                card_mac[5],
                tsc_hz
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

                let mut lmt_opt = if do_tx && tx_backend != TxBackend::Mbuf && !tx_backend.is_zc() {
                    let info = inp.eth_txq.cn10k_info().expect("cn10k_info on eth0 TXQ");
                    Some(LmtEmitter::new(
                        info,
                        lcore_id,
                        dyn_max,
                        tx_backend == TxBackend::Vec4,
                        inp.lmt_ring_ptr as *mut u8,
                        inp.lmt_ring_iova,
                        inp.lmt_ring_stride,
                    ))
                } else {
                    None
                };
                let mut zc_opt = if do_tx && tx_backend.is_zc() {
                    let info = inp.eth_txq.cn10k_info().expect("cn10k_info on eth0 TXQ");
                    Some(ZcLmtEmitter::new(
                        info,
                        lcore_id,
                        dyn_max,
                        tx_backend == TxBackend::ZcVec4,
                        false,
                    ))
                } else {
                    None
                };
                let mut backoff = AdaptiveBackoff::new(bar4_backoff_ns, adaptive_backoff, tsc_hz);
                let mut local_zc_mode: u64 = ZC_MODE_OFF;
                let mut local_zc_lines: usize = 1;
                let hdr_mz_iova = sh_ref.hdr_mz_iova;
                let mut local_peers: [Option<ClientPeer>; MAX_PEERS] = [None; MAX_PEERS];
                let mut local_peer_gen: u64 = 0;

                let mut sdp_host_mac = [0xffu8; 6];
                let mut reasm_meta = vec![ReasmMeta::default(); REASM_SLOTS];
                let mut to_inflight: VecDeque<ToHostJob> = VecDeque::with_capacity(256);
                let mut from_inflight: VecDeque<FromHostJob> = VecDeque::with_capacity(256);
                let mut drained_push: Vec<DrainedPush> = Vec::with_capacity(MAX_DRAIN);
                let mut push_mc_buf = [0u8; 256];

                let mut cnt = CoreSnapshot::default();
                let mut hist = FastHist::new();
                let mut handled_cmd_gen: u64 = 0;

                let mut local_host_gen: u64 = 0;
                let mut host_rx_iova: u64 = 0;
                let mut wc_ptr: *mut u8 = std::ptr::null_mut();
                let mut n_rx_lanes: usize = n_rx;
                let mut n_bar4_lanes: usize = n_tx;
                let mut rx_fanout: usize = 1;
                let mut rx_lane_start: usize = rx_lane;
                let mut rx_lane_end: usize = rx_lane + 1;
                let mut rx_rr: usize = rx_lane;
                let mut tx_fanin: usize = 1;
                let mut bar4_lane_start: usize = tx_lane;
                let mut bar4_lane_end: usize = tx_lane + 1;
                let mut bar4_rr: usize = tx_lane;
                let mut rx_seqs = [1u64; MAX_DECOUPLED_LANES];
                let mut bar_pos = [1u64; MAX_DECOUPLED_LANES];
                let mut last_credit_sent = [0u64; MAX_DECOUPLED_LANES];
                let mut lane_prev_hits = [0u8; MAX_DECOUPLED_LANES];
                let mut credit_hyst: u64 = 8;
                let mut bar4_stride: usize = BAR4_CELL_STRIDE_DEFAULT;
                let mut large_rx_next: usize = 0;
                let mut tx_stage_next: usize = 0;
                let mut in_burst = false;
                let mut consec_hits: u32 = 0;
                let mut tear_streak: u32 = 0;
                let mut reset_tsc: u64 = cntvct_inline();

                let reasm_ptr = inp.reasm_ptr as *mut u8;
                let tx_stage_ptr = inp.tx_stage_ptr as *mut u8;
                let bar_base_ptr = bar4_ptr_usize as *mut u8;
                let bar_ring_ptr = bar4_ring_ptr_usize as *mut u8;

                let mut iter: u64 = 0;
                let mut std_udp_seq: u64 = 0;

                while !sh_ref.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);

                    // Periodic control & handshake check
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
                                        eprintln!("MRV279_MC_CARD core={core_idx} win.detach failed: {e}");
                                    }
                                }
                            }
                            handled_cmd_gen = g;
                            sh_ref.done_cnt.fetch_add(1, Ordering::Release);
                        }

                        // DirectPush host-reconnect handshake (coordinated by core 0)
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
                                    sh_ref.zc_lines.store(zc_l.clamp(1, 6), Ordering::Release);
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
                            let cur_gen = sh_ref.host_gen.load(Ordering::Acquire);
                            if cur_gen != 0 && cur_gen != local_host_gen {
                                local_host_gen = cur_gen;
                                host_rx_iova = sh_ref.host_rx_iova.load(Ordering::Acquire);
                                credit_hyst = sh_ref.credit_hyst.load(Ordering::Acquire);
                                bar4_stride = sh_ref.bar4_stride.load(Ordering::Acquire) as usize;
                                local_zc_mode = sh_ref.zc_mode.load(Ordering::Acquire);
                                local_zc_lines = sh_ref.zc_lines.load(Ordering::Acquire) as usize;
                                n_rx_lanes = sh_ref.host_rx_lanes.load(Ordering::Acquire) as usize;
                                n_bar4_lanes = sh_ref.host_bar4_lanes.load(Ordering::Acquire) as usize;
                                rx_fanout = (n_rx_lanes / n_rx).max(1);
                                rx_lane_start = rx_lane * rx_fanout;
                                rx_lane_end = rx_lane_start + rx_fanout;
                                rx_rr = rx_lane_start;
                                tx_fanin = (n_bar4_lanes / n_tx).max(1);
                                bar4_lane_start = tx_lane * tx_fanin;
                                bar4_lane_end = bar4_lane_start + tx_fanin;
                                bar4_rr = bar4_lane_start;
                                rx_seqs = [1u64; MAX_DECOUPLED_LANES];
                                bar_pos = [1u64; MAX_DECOUPLED_LANES];
                                last_credit_sent = [0u64; MAX_DECOUPLED_LANES];
                                lane_prev_hits = [0u8; MAX_DECOUPLED_LANES];
                                large_rx_next = 0;
                                tx_stage_next = 0;
                                in_burst = false;
                                consec_hits = 0;
                                tear_streak = 0;
                                to_inflight.clear();
                                from_inflight.clear();
                                if let Some(win) = inp.wc_win.as_mut() {
                                    let aligned_base = host_rx_iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                    let off = (host_rx_iova - aligned_base) as usize;
                                    if off + RX_ZONE_BYTES <= (OUTBOUND_REGION_BYTES as usize) {
                                        let r = if use_wc {
                                            win.retarget_range(aligned_base, off, RX_ZONE_BYTES)
                                        } else {
                                            win.retarget(aligned_base)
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
                                                eprintln!("MRV279_MC_CARD FATAL core={core_idx} win.retarget_range failed: {e}");
                                                sh_ref.quit.store(true, Ordering::Release);
                                                break;
                                            }
                                        }
                                    } else {
                                        eprintln!("MRV279_MC_CARD FATAL core={core_idx} host_rx_iova crosses 2 GiB PEM0 region");
                                        sh_ref.quit.store(true, Ordering::Release);
                                        break;
                                    }
                                } else {
                                    wc_ptr = std::ptr::null_mut();
                                }
                                sh_ref.host_retarget_done.fetch_add(1, Ordering::Release);
                            }
                            if pending_ack_gen != 0 {
                                let t_ack = Instant::now();
                                while sh_ref.host_retarget_done.load(Ordering::Acquire) < sh_ref.n_cores as u64 {
                                    if sh_ref.quit.load(Ordering::Relaxed) || t_ack.elapsed() > Duration::from_secs(2) {
                                        break;
                                    }
                                    std::hint::spin_loop();
                                }
                                if !sh_ref.quit.load(Ordering::Relaxed) {
                                    unsafe {
                                        (*bar_base_ptr.add(CTRL_CARD_ACK_GEN).cast::<AtomicU64>())
                                            .store(pending_ack_gen, Ordering::Release);
                                    }
                                }
                            }
                        }
                    }

                    // ---------------------------------------------------------
                    // 1. Poll `eth0` RX queue (default / cqe-peek / cqe-direct-safe)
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
                                true,
                                watchdog_interval,
                            ),
                        }
                    } else {
                        0
                    };

                    if n_eth > 0 {
                        let mut dma_to_queued = false;
                        {
                            let mut handle_frame = |frame: &[u8]| {
                                let Some(rxk) = parse_eth_packet(frame, sh_ref.card_ip) else {
                                    return;
                                };
                                let (rpc_seq, mc_len, frag_cnt, tid, mc_slice, reasm_slot): (u64, usize, u8, usize, &[u8], usize) =
                                    match rxk {
                                        EthRxKind::ArpReq { src_mac, src_ip } => {
                                            if let Some(m) = build_arp_reply_mbuf(
                                                eth_pool_ref,
                                                sh_ref.card_mac,
                                                sh_ref.card_ip,
                                                src_mac,
                                                src_ip,
                                            ) {
                                                if let Err(m_back) = eth_tx.push(m) {
                                                    flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                    let _ = eth_tx.push(m_back);
                                                }
                                            }
                                            return;
                                        }
                                        EthRxKind::StdUdp { src_mac, src_ip, sport, payload } => {
                                            cnt.eth_rx_pkts += 1;
                                            let mc_len = payload.len();
                                            if mc_len < 32
                                                || mc_len > MAX_MC_BYTES
                                                || payload[4] != 0
                                                || payload[5] != 1
                                                || payload[8] != MC_MAGIC_REQ
                                            {
                                                cnt.bad_wire += 1;
                                                return;
                                            }
                                            let tid = MAX_PEERS - 1;
                                            let need_reg = match &local_peers[tid] {
                                                Some(ClientPeer::StdUdp(u)) => {
                                                    u.mac != src_mac || u.ip != src_ip || u.sport != sport
                                                }
                                                _ => true,
                                            };
                                            if need_reg {
                                                let _ = sh_ref.register_std_udp_peer(tid, src_mac, src_ip, sport);
                                                let pg = sh_ref.peers.lock().unwrap();
                                                local_peers = *pg;
                                                local_peer_gen = sh_ref.peer_gen.load(Ordering::Acquire);
                                            }
                                            std_udp_seq = std_udp_seq.wrapping_add(1);
                                            let rpc_seq = ((tid as u64) << 34) | ((std_udp_seq & 0x0fff_ffff).max(1));
                                            let fc = wire_frag_cnt(mc_len);
                                            let total_bytes = wire_total_bytes(mc_len);
                                            if mode == Mode::Direct && mc_len > OP_PUSH_MAX_MC_BYTES {
                                                let slot = reasm_index(rpc_seq);
                                                let head_w0 = pack_wire_meta(rpc_seq, mc_len as u16, 0, fc, OP_NET);
                                                unsafe {
                                                    let base = reasm_ptr.add(slot * MAX_RPC_BYTES);
                                                    std::ptr::copy_nonoverlapping(head_w0.to_le_bytes().as_ptr(), base, 8);
                                                    std::ptr::copy_nonoverlapping(payload.as_ptr(), base.add(8), mc_len);
                                                    std::ptr::copy_nonoverlapping(
                                                        head_w0.to_le_bytes().as_ptr(),
                                                        base.add(total_bytes - 8),
                                                        8,
                                                    );
                                                }
                                                let sl = unsafe {
                                                    std::slice::from_raw_parts(
                                                        reasm_ptr.add(slot * MAX_RPC_BYTES + 8),
                                                        mc_len,
                                                    )
                                                };
                                                (rpc_seq, mc_len, fc, tid, sl, slot)
                                            } else {
                                                (rpc_seq, mc_len, fc, tid, payload, 0)
                                            }
                                        }
                                        EthRxKind::Roce { src_mac, src_ip, src_qpn, payload } => {
                                            cnt.eth_rx_pkts += 1;
                                            let tag_byte = payload[7];
                                            if tag_byte == OP_PROBE_WIRE {
                                                if payload.len() < 64 {
                                                    cnt.bad_wire += 1;
                                                    return;
                                                }
                                                let w0 = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                                                let w_tail = u64::from_le_bytes(payload[payload.len() - 8..payload.len()].try_into().unwrap());
                                                let (rpc_seq, _, _, _, _) = unpack_wire_meta(w0);
                                                let cookie = u64::from_le_bytes(payload[16..24].try_into().unwrap());
                                                if w0 == w_tail && cookie == probe_cookie(rpc_seq) {
                                                    cnt.probes += 1;
                                                    let tmp_peer = RocePeer::new(sh_ref.card_mac, sh_ref.card_ip, src_mac, src_ip, src_qpn);
                                                    let mut rep = [0u8; 64];
                                                    rep[0..8].copy_from_slice(&w0.to_le_bytes());
                                                    rep[8..16].copy_from_slice(&(rx_lane as u64).to_le_bytes());
                                                    rep[16..24].copy_from_slice(&cookie.to_le_bytes());
                                                    rep[56..64].copy_from_slice(&w0.to_le_bytes());
                                                    if let Some(m) = build_roce_raw_mbuf(eth_pool_ref, &tmp_peer, &rep) {
                                                        if let Err(m_back) = eth_tx.push(m) {
                                                            flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                            let _ = eth_tx.push(m_back);
                                                        }
                                                        cnt.eth_tx_pkts += 1;
                                                    }
                                                }
                                                return;
                                            } else if tag_byte == 0 {
                                                // Raw zero-wrapper standard Memcached Binary UDP datagram (<= 1024 B)
                                                let mc_len = payload.len();
                                                if mc_len < 32
                                                    || mc_len > MAX_SEG_BYTES
                                                    || payload[4] != 0
                                                    || payload[5] != 1
                                                    || payload[6] != 0
                                                    || payload[8] != MC_MAGIC_REQ
                                                {
                                                    cnt.bad_wire += 1;
                                                    return;
                                                }
                                                let rpc_seq = mc_rpc_seq_from_opaque_16(mc_udp_opaque(payload));
                                                if rpc_seq == 0 {
                                                    cnt.bad_wire += 1;
                                                    return;
                                                }
                                                let tid = ((rpc_seq >> 34) & 0xf) as usize;
                                                let need_reg = match &local_peers[tid] {
                                                    Some(ClientPeer::Roce(p)) => {
                                                        p.qpn != src_qpn || p.mac != src_mac || p.ip != src_ip
                                                    }
                                                    _ => true,
                                                };
                                                if need_reg {
                                                    let _ = sh_ref.register_roce_peer(tid, src_mac, src_ip, src_qpn, wc_ptr);
                                                    let pg = sh_ref.peers.lock().unwrap();
                                                    local_peers = *pg;
                                                    local_peer_gen = sh_ref.peer_gen.load(Ordering::Acquire);
                                                }
                                                let fc = wire_frag_cnt(mc_len);
                                                let total_bytes = wire_total_bytes(mc_len);
                                                if mode == Mode::Direct && mc_len > OP_PUSH_MAX_MC_BYTES {
                                                    let slot = reasm_index(rpc_seq);
                                                    let head_w0 = pack_wire_meta(rpc_seq, mc_len as u16, 0, fc, OP_NET);
                                                    unsafe {
                                                        let base = reasm_ptr.add(slot * MAX_RPC_BYTES);
                                                        std::ptr::copy_nonoverlapping(head_w0.to_le_bytes().as_ptr(), base, 8);
                                                        std::ptr::copy_nonoverlapping(payload.as_ptr(), base.add(8), mc_len);
                                                        std::ptr::copy_nonoverlapping(
                                                            head_w0.to_le_bytes().as_ptr(),
                                                            base.add(total_bytes - 8),
                                                            8,
                                                        );
                                                    }
                                                    let sl = unsafe {
                                                        std::slice::from_raw_parts(
                                                            reasm_ptr.add(slot * MAX_RPC_BYTES + 8),
                                                            mc_len,
                                                        )
                                                    };
                                                    (rpc_seq, mc_len, fc, tid, sl, slot)
                                                } else {
                                                    (rpc_seq, mc_len, fc, tid, payload, 0)
                                                }
                                            } else if tag_byte == OP_FRAG {
                                                if payload.len() != MAX_SEG_BYTES {
                                                    cnt.bad_wire += 1;
                                                    return;
                                                }
                                                let w0 = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                                                let w_tail = u64::from_le_bytes(payload[MAX_SEG_BYTES - 8..MAX_SEG_BYTES].try_into().unwrap());
                                                let (rpc_seq, mc_len_u16, frag_idx, frag_cnt, _op) = unpack_wire_meta(w0);
                                                let mc_len = mc_len_u16 as usize;
                                                if rpc_seq == 0
                                                    || w0 != w_tail
                                                    || frag_cnt < 2
                                                    || frag_cnt > 4
                                                    || frag_idx >= frag_cnt
                                                    || mc_len <= MAX_SEG_BYTES
                                                    || mc_len > MAX_MC_BYTES
                                                {
                                                    cnt.bad_wire += 1;
                                                    return;
                                                }
                                                let tid = ((rpc_seq >> 34) & 0xf) as usize;
                                                let need_reg = match &local_peers[tid] {
                                                    Some(ClientPeer::Roce(p)) => {
                                                        p.qpn != src_qpn || p.mac != src_mac || p.ip != src_ip
                                                    }
                                                    _ => true,
                                                };
                                                if need_reg {
                                                    let _ = sh_ref.register_roce_peer(tid, src_mac, src_ip, src_qpn, wc_ptr);
                                                    let pg = sh_ref.peers.lock().unwrap();
                                                    local_peers = *pg;
                                                    local_peer_gen = sh_ref.peer_gen.load(Ordering::Acquire);
                                                }
                                                let slot = reasm_index(rpc_seq);
                                                let rm = &mut reasm_meta[slot];
                                                if rm.rpc_seq != rpc_seq {
                                                    rm.rpc_seq = rpc_seq;
                                                    rm.mc_len = mc_len_u16;
                                                    rm.mask = 0;
                                                    rm.frag_cnt = frag_cnt;
                                                }
                                                let start = (frag_idx as usize) * MAX_FRAG_PAYLOAD;
                                                let copy_len = MAX_FRAG_PAYLOAD.min(mc_len.saturating_sub(start));
                                                unsafe {
                                                    std::ptr::copy_nonoverlapping(
                                                        payload.as_ptr().add(8),
                                                        reasm_ptr.add(slot * MAX_RPC_BYTES + 8 + start),
                                                        copy_len,
                                                    );
                                                }
                                                rm.mask |= 1u16 << frag_idx;
                                                let full_mask = (1u16 << frag_cnt) - 1;
                                                if rm.mask != full_mask {
                                                    return;
                                                }
                                                rm.mask = 0;
                                                let total_bytes = wire_total_bytes(mc_len);
                                                let head_w0 = pack_wire_meta(rpc_seq, mc_len_u16, 0, frag_cnt, OP_NET);
                                                unsafe {
                                                    let base = reasm_ptr.add(slot * MAX_RPC_BYTES);
                                                    std::ptr::copy_nonoverlapping(head_w0.to_le_bytes().as_ptr(), base, 8);
                                                    std::ptr::copy_nonoverlapping(
                                                        head_w0.to_le_bytes().as_ptr(),
                                                        base.add(total_bytes - 8),
                                                        8,
                                                    );
                                                }
                                                let sl = unsafe {
                                                    std::slice::from_raw_parts(
                                                        reasm_ptr.add(slot * MAX_RPC_BYTES + 8),
                                                        mc_len,
                                                    )
                                                };
                                                (rpc_seq, mc_len, frag_cnt, tid, sl, slot)
                                            } else {
                                                cnt.bad_wire += 1;
                                                return;
                                            }
                                        }
                                    };

                                let mc_len_u16 = mc_len as u16;
                                let total_bytes = wire_total_bytes(mc_len);
                                cnt.rpcs_in += 1;
                                if mc_len <= OP_PUSH_MAX_MC_BYTES {
                                    cnt.small_in += 1;
                                } else {
                                    cnt.large_in += 1;
                                }
                                match mode {
                                    Mode::CardEcho => {
                                        let mut tmp = [0u8; MAX_MC_BYTES];
                                        tmp[..mc_len].copy_from_slice(mc_slice);
                                        tmp[8] = 0x81; // PROTOCOL_BINARY_RES
                                        tmp[14] = 0;
                                        tmp[15] = 0;
                                        if let Some(p) = local_peers[tid].as_ref() {
                                            send_mc_to_eth(
                                                eth_pool_ref,
                                                &mut inp.eth_txq,
                                                &mut eth_tx,
                                                p,
                                                rpc_seq,
                                                &tmp[..mc_len],
                                                &mut cnt,
                                            );
                                            cnt.rpcs_out += 1;
                                        }
                                    }
                                    Mode::Sdp => {
                                        if let (Some(sqp), Some(spool)) = (inp.sdp_qp.as_mut(), sdp_pool_ref) {
                                            if should_sample_t0(rpc_seq) {
                                                sh_ref.host_t0[timing_index(rpc_seq)].0.store(rdtsc_after_loads(), Ordering::Relaxed);
                                            }
                                            if let Some(mut m) = spool.alloc() {
                                                let flen = SDP_HDR_LEN + total_bytes;
                                                if let Some(buf) = m.append(flen as u16) {
                                                    let hdr = build_sdp_hdr(sdp_host_mac, sdp_card_mac, core_idx, total_bytes);
                                                    buf[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                    let head_w0 = pack_wire_meta(rpc_seq, mc_len_u16, 0, frag_cnt, OP_NET);
                                                    buf[SDP_HDR_LEN..SDP_HDR_LEN + 8].copy_from_slice(&head_w0.to_le_bytes());
                                                    buf[SDP_HDR_LEN + 8..SDP_HDR_LEN + 8 + mc_len].copy_from_slice(mc_slice);
                                                    buf[flen - 8..flen].copy_from_slice(&head_w0.to_le_bytes());
                                                    if let Err(m_back) = sdp_tx.push(m) {
                                                        flush_qp(sqp, &mut sdp_tx, &mut cnt.sdp_tx_drops);
                                                        let _ = sdp_tx.push(m_back);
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
                                            sh_ref.host_t0[timing_index(rpc_seq)].0.store(rdtsc_after_loads(), Ordering::Relaxed);
                                        }
                                        if mc_len <= OP_PUSH_MAX_MC_BYTES {
                                            let cells = push_cells_for_mc_len(mc_len);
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
                                            let slot_ptr = unsafe {
                                                wc_ptr.add(rx_ring_offset_decoupled(h_lane, my_rx, n_rx_lanes))
                                            };
                                            // Write extra cells 1..cells FIRST, then Cell 0 LAST
                                            for c in 1..cells {
                                                let mut cell = McCell::default();
                                                cell.w[0] = pack_cell_meta(my_rx, mc_len_u16, c as u8, tid as u8, OP_PUSH);
                                                let start = c * 48;
                                                let end = (start + 48).min(mc_len);
                                                cell.payload_bytes_mut()[..(end - start)]
                                                    .copy_from_slice(&mc_slice[start..end]);
                                                cell.seal();
                                                unsafe { store64_gathered(slot_ptr.add(c * 64), &cell.w) };
                                            }
                                            let mut cell0 = McCell::default();
                                            cell0.w[0] = pack_cell_meta(my_rx, mc_len_u16, cells as u8, tid as u8, OP_PUSH);
                                            let first_len = mc_len.min(48);
                                            cell0.payload_bytes_mut()[..first_len].copy_from_slice(&mc_slice[..first_len]);
                                            cell0.seal();
                                            unsafe { store64_gathered(slot_ptr, &cell0.w) };
                                        } else if let Some(dma) = inp.dma.as_mut() {
                                            let lslot = large_rx_next & LARGE_SLOT_MASK;
                                            large_rx_next = large_rx_next.wrapping_add(1);
                                            let src_iova = inp.reasm_iova + (reasm_slot * MAX_RPC_BYTES) as u64;
                                            let dst_iova = host_rx_iova + large_rx_offset(rx_lane, lslot) as u64;
                                            loop {
                                                match dma.copy_vchan(VCHAN_TO_HOST, src_iova, dst_iova, total_bytes as u32) {
                                                    Ok(true) => {
                                                        dma_to_queued = true;
                                                        to_inflight.push_back(ToHostJob {
                                                            rpc_seq,
                                                            mc_len: mc_len_u16,
                                                            total_bytes,
                                                            frag_cnt,
                                                            tid: tid as u8,
                                                            large_slot: lslot,
                                                        });
                                                        break;
                                                    }
                                                    Ok(false) => {
                                                        let _ = dma.submit_vchan(VCHAN_TO_HOST);
                                                        let (n, failed) = dma.completed_vchan(VCHAN_TO_HOST, 32);
                                                        if failed {
                                                            cnt.dma_failed += 1;
                                                        }
                                                        for _ in 0..n {
                                                            if let Some(job) = to_inflight.pop_front() {
                                                                let h_lane = rx_lane_start;
                                                                let my_rx = rx_seqs[h_lane];
                                                                rx_seqs[h_lane] = my_rx + 1;
                                                                let mut notify = McCell::default();
                                                                notify.w[0] = pack_cell_meta(
                                                                    my_rx,
                                                                    job.mc_len,
                                                                    job.frag_cnt,
                                                                    job.tid,
                                                                    OP_DMA,
                                                                );
                                                                notify.w[1] = job.rpc_seq;
                                                                notify.w[2] = job.large_slot as u64;
                                                                notify.w[3] = job.total_bytes as u64;
                                                                notify.seal();
                                                                unsafe {
                                                                    store64_gathered(
                                                                        wc_ptr.add(rx_ring_offset_decoupled(h_lane, my_rx, n_rx_lanes)),
                                                                        &notify.w,
                                                                    )
                                                                };
                                                            }
                                                        }
                                                    }
                                                    Err(_) => {
                                                        cnt.dma_failed += 1;
                                                        break;
                                                    }
                                                }
                                            }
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
                                            "prfm pldl1keep, [{p}, #64]",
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
                                                "prfm pldl1keep, [{p}, #64]",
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

                        if dma_to_queued {
                            if let Some(dma) = inp.dma.as_mut() {
                                let _ = dma.submit_vchan(VCHAN_TO_HOST);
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
                    // 2. Host-side completion & reply forwarding to `eth0`
                    // ---------------------------------------------------------
                    match mode {
                        Mode::CardEcho => {}
                        Mode::Sdp => {
                            if let Some(sqp) = inp.sdp_qp.as_mut() {
                                let t_tx0 = cntvct_inline();
                                let n_sdp = sqp.rx(&mut sdp_rx);
                                if n_sdp > 0 {
                                    let now = rdtsc_after_loads();
                                    sdp_rx.drain_into(|pkt| {
                                        let frame = pkt.data();
                                        if frame.len() < SDP_HDR_LEN + 64 {
                                            return;
                                        }
                                        if frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
                                            return;
                                        }
                                        sdp_host_mac.copy_from_slice(&frame[6..12]);
                                        let payload = &frame[SDP_HDR_LEN..];
                                        let w0 = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                                        let (rpc_seq, mc_len_u16, _fi, _fc, _op) = unpack_wire_meta(w0);
                                        let mc_len = mc_len_u16 as usize;
                                        if rpc_seq == 0 || mc_len < 32 || 8 + mc_len + 8 > payload.len() {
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
                                            send_mc_to_eth(
                                                eth_pool_ref,
                                                &mut inp.eth_txq,
                                                &mut eth_tx,
                                                p,
                                                rpc_seq,
                                                &payload[8..8 + mc_len],
                                                &mut cnt,
                                            );
                                            cnt.rpcs_out += 1;
                                            if mc_len <= OP_PUSH_MAX_MC_BYTES {
                                                cnt.small_out += 1;
                                            } else {
                                                cnt.large_out += 1;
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
                            // 2a. Reap DPI ToHost completions -> notify host via PEM0 WC
                            if !to_inflight.is_empty() {
                                if let Some(dma) = inp.dma.as_mut() {
                                    let (n, failed) = dma.completed_vchan(VCHAN_TO_HOST, 32);
                                    if failed {
                                        cnt.dma_failed += 1;
                                    }
                                    for _ in 0..n {
                                        if let Some(job) = to_inflight.pop_front() {
                                            let h_lane = rx_lane_start;
                                            let my_rx = rx_seqs[h_lane];
                                            rx_seqs[h_lane] = my_rx + 1;
                                            let mut notify = McCell::default();
                                            notify.w[0] = pack_cell_meta(
                                                my_rx,
                                                job.mc_len,
                                                job.frag_cnt,
                                                job.tid,
                                                OP_DMA,
                                            );
                                            notify.w[1] = job.rpc_seq;
                                            notify.w[2] = job.large_slot as u64;
                                            notify.w[3] = job.total_bytes as u64;
                                            notify.seal();
                                            unsafe {
                                                store64_gathered(
                                                    wc_ptr.add(rx_ring_offset_decoupled(h_lane, my_rx, n_rx_lanes)),
                                                    &notify.w,
                                                )
                                            };
                                        }
                                    }
                                }
                            }

                            // 2b. Poll exclusive BAR4 sub-ring(s) (`bar4_lane_start..bar4_lane_end`) for host replies
                            if do_tx && local_host_gen != 0 && !bar_base_ptr.is_null() {
                                let mut from_queued = false;
                                let mut sweep_drained = 0usize;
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
                                    // MRV-275 Zero-Copy BAR4 TX (`ZcSg2` / `ZcVec4`) with decoupled lock-free fan-in!
                                    let subring_bytes = BAR4_TOTAL_RING_BYTES / n_bar4_lanes;
                                    let ring_slots = subring_bytes / bar4_stride;
                                    let ring_mask = ring_slots - 1;
                                    let tail_off = local_zc_lines * 64 - 8;
                                    let needs_strb = local_zc_lines > 1
                                        && !(local_zc_mode == ZC_MODE_SG2_U8 && local_zc_lines <= 2);
                                    let n_tog = if needs_strb { local_zc_lines.saturating_sub(1) } else { 0 };
                                    zc.set_needs_pre_dsb(needs_strb);
                                    let drain_budget = zc.max_batch().max(32);
                                    let per_lane_budget = if tx_fanin == 1 {
                                        drain_budget
                                    } else {
                                        (drain_budget / tx_fanin).max(8)
                                    };
                                    let is_vec4_zc = tx_backend == TxBackend::ZcVec4;

                                    macro_rules! try_mc_zc_slot {
                                        ($slot_va:expr, $slot_iova:expr, $w_tail:expr, $exp_phase:expr, $is_burst:expr) => {{
                                            let wt: u64 = $w_tail;
                                            let ep: u64 = $exp_phase;
                                            if ((wt ^ ep) & SIGN_BIT) != 0 {
                                                0u8
                                            } else {
                                                let t = unpack_zc_tail(wt);
                                                let mut ok_tog = true;
                                                if n_tog > 0 {
                                                    let p_dep = unsafe { addr_dep_ptr($slot_va, wt) };
                                                    match n_tog {
                                                        1 => {
                                                            let raw = unsafe { load_toggle_bytes::<1>(p_dep) };
                                                            if let Some(rb) = check_and_restore_toggles::<1>(raw, t.saved_msbs, ep) {
                                                                unsafe { store_toggle_strb::<1>($slot_va, rb) };
                                                            } else {
                                                                ok_tog = false;
                                                            }
                                                        }
                                                        2 => {
                                                            let raw = unsafe { load_toggle_bytes::<2>(p_dep) };
                                                            if let Some(rb) = check_and_restore_toggles::<2>(raw, t.saved_msbs, ep) {
                                                                unsafe { store_toggle_strb::<2>($slot_va, rb) };
                                                            } else {
                                                                ok_tog = false;
                                                            }
                                                        }
                                                        3 => {
                                                            let raw = unsafe { load_toggle_bytes::<3>(p_dep) };
                                                            if let Some(rb) = check_and_restore_toggles::<3>(raw, t.saved_msbs, ep) {
                                                                unsafe { store_toggle_strb::<3>($slot_va, rb) };
                                                            } else {
                                                                ok_tog = false;
                                                            }
                                                        }
                                                        4 => {
                                                            let raw = unsafe { load_toggle_bytes::<4>(p_dep) };
                                                            if let Some(rb) = check_and_restore_toggles::<4>(raw, t.saved_msbs, ep) {
                                                                unsafe { store_toggle_strb::<4>($slot_va, rb) };
                                                            } else {
                                                                ok_tog = false;
                                                            }
                                                        }
                                                        _ => {
                                                            let raw = unsafe { load_toggle_bytes::<5>(p_dep) };
                                                            if let Some(rb) = check_and_restore_toggles::<5>(raw, t.saved_msbs, ep) {
                                                                unsafe { store_toggle_strb::<5>($slot_va, rb) };
                                                            } else {
                                                                ok_tog = false;
                                                            }
                                                        }
                                                    }
                                                }
                                                if !ok_tog {
                                                    record_bar4_tear!();
                                                    2u8
                                                } else {
                                                    if should_sample_t0(t.rpc_seq) {
                                                        let t0 = sh_ref.host_t0[timing_index(t.rpc_seq)].0.load(Ordering::Relaxed);
                                                        if t0 != 0 {
                                                            let ns = ((rdtsc_after_loads().saturating_sub(t0)) as f64 * ticks_to_ns) as u64;
                                                            hist.record_ns(ns);
                                                        }
                                                    }
                                                    if is_vec4_zc {
                                                        zc.push_vec4($slot_iova, t.tx_len);
                                                    } else {
                                                        let sz_cls = match t.tx_len {
                                                            48 => 0usize,
                                                            36 => 1usize,
                                                            68 => 2usize,
                                                            _ => 3usize,
                                                        };
                                                        let h_iova = hdr_mz_iova + (((t.tid as usize) * 4 + sz_cls) * 64) as u64;
                                                        zc.push_sg2(h_iova, ROCE_HDR_LEN as u16, $slot_iova, t.tx_len);
                                                    }
                                                    cnt.rpcs_out += 1;
                                                    cnt.small_out += 1;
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
                                            let exp_phase = phase_bit_for_seq_slots(bp, ring_slots);
                                            let wt = unsafe { load_u64_nc(slot_va.add(tail_off)) };
                                            if try_mc_zc_slot!(slot_va, slot_iova, wt, exp_phase, false) == 1 {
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
                                                let allow_u8 = !needs_strb
                                                    && bar4_stride == 128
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
                                                        if try_mc_zc_slot!(sva, siova, ws[j], ep, true) == 1 {
                                                            bp += 1;
                                                            lane_drained += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else if allow_u4 {
                                                    let (w0, w1, w2, w3) = unsafe { load_4x_u64_stride(p0.add(tail_off), bar4_stride) };
                                                    let ws = [w0, w1, w2, w3];
                                                    for j in 0..4usize {
                                                        let ep = phase_bit_for_seq_slots(bp, ring_slots);
                                                        let sva = unsafe { p0.add(j * bar4_stride) };
                                                        let siova = iova0 + (j * bar4_stride) as u64;
                                                        if try_mc_zc_slot!(sva, siova, ws[j], ep, true) == 1 {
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
                                                    if try_mc_zc_slot!(p0, iova0, wt, ep, true) == 1 {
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
                                        let lane_win = (1024u64 / (n_bar4_lanes as u64)).max(64).min((ring_slots as u64) / 2);
                                        zc.wait_fc_ring_safe(ring_slots as u64, lane_win);
                                    }
                                    cnt.fc_gate_stalls = zc.fc_gate_stalls;
                                } else if let Some(lmt) = lmt_opt.as_mut() {
                                    // Hardware LMT fast path (`LmtHybrid` or `Vec4`), double-buffered 16-line banks!
                                    let drain_budget = if split_rx == 0 { dyn_max * 2 } else { dyn_max };
                                    let per_lane_budget = if tx_fanin == 1 {
                                        drain_budget
                                    } else {
                                        (drain_budget / tx_fanin).max(8)
                                    };
                                    macro_rules! emit_mc_push {
                                        ($extra:expr, $cells:expr, $mc_len_u16:expr, $tid_u8:expr, $is_u4:expr) => {{
                                            let mc_len = $mc_len_u16 as usize;
                                            let opaque = u32::from_be(($extra[0].w[3] >> 32) as u32);
                                            let rpc_seq = mc_rpc_seq_from_opaque_16(opaque);
                                            if should_sample_t0(rpc_seq) {
                                                let t0 = sh_ref.host_t0[timing_index(rpc_seq)].0.load(Ordering::Relaxed);
                                                if t0 != 0 {
                                                    let ns = ((rdtsc_after_loads().saturating_sub(t0)) as f64 * ticks_to_ns) as u64;
                                                    hist.record_ns(ns);
                                                }
                                            }
                                            let tid = ($tid_u8 as usize) & (MAX_PEERS - 1);
                                            let pgen_now = sh_ref.peer_gen.load(Ordering::Relaxed);
                                            if pgen_now != local_peer_gen || local_peers[tid].is_none() {
                                                let pgen_acq = sh_ref.peer_gen.load(Ordering::Acquire);
                                                let g = sh_ref.peers.lock().unwrap();
                                                local_peers = *g;
                                                local_peer_gen = pgen_acq;
                                            }
                                            match local_peers[tid].as_ref() {
                                                Some(ClientPeer::Roce(rp)) => {
                                                    if unsafe {
                                                        stage_mc_push_lmt(
                                                            lmt,
                                                            tx_backend,
                                                            rp,
                                                            mc_len,
                                                            $cells,
                                                            &$extra,
                                                        )
                                                    } {
                                                        cnt.rpcs_out += 1;
                                                        cnt.small_out += 1;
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
                                                        cnt.eth_tx_drops += 1;
                                                    }
                                                }
                                                Some(p @ ClientPeer::StdUdp(_)) => {
                                                    if lmt.pending() > 0 {
                                                        let (pkts, calls, drops) = lmt.flush();
                                                        cnt.eth_tx_pkts += pkts;
                                                        cnt.lmt_steorl_calls += calls;
                                                        cnt.eth_tx_drops += drops;
                                                    }
                                                    lmt.fence_inflight();
                                                    for c in 0..$cells {
                                                        let off = c * 48;
                                                        let take = mc_len.saturating_sub(off).min(48);
                                                        push_mc_buf[off..off + take]
                                                            .copy_from_slice(&$extra[c].payload_bytes()[..take]);
                                                    }
                                                    send_mc_to_eth(
                                                        eth_pool_ref,
                                                        &mut inp.eth_txq,
                                                        &mut eth_tx,
                                                        p,
                                                        rpc_seq,
                                                        &push_mc_buf[..mc_len],
                                                        &mut cnt,
                                                    );
                                                    if !eth_tx.is_empty() {
                                                        flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                                    }
                                                    cnt.rpcs_out += 1;
                                                    cnt.small_out += 1;
                                                    cnt.u1_pkts += 1;
                                                }
                                                None => {
                                                    cnt.bad_host += 1;
                                                }
                                            }
                                        }};
                                    }

                                    if use_bar4_nc && poll_mode == PollMode::AdaptU4 {
                                        if !in_burst {
                                            let mut found_hit = false;
                                            for step in 0..tx_fanin {
                                                let b = if tx_fanin == 1 {
                                                    bar4_lane_start
                                                } else {
                                                    bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin)
                                                };
                                                let t_l0 = cntvct_inline();
                                                let bp = bar_pos[b];
                                                let p0 = unsafe {
                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp, bar4_stride, n_bar4_lanes))
                                                };
                                                let qs0 = unsafe { load_64b_ldpq_regs(p0) };
                                                match unsafe { decode_mc_regs(qs0, bp) } {
                                                    CellPoll::Empty => {}
                                                    CellPoll::Torn => {
                                                        record_bar4_tear!();
                                                    }
                                                    CellPoll::Ready(c0) => {
                                                        let (_bseq, mc_len_u16, aux, tid, op) = unpack_cell_meta(c0.w[0]);
                                                        if op == OP_PUSH {
                                                            let cells = aux as usize;
                                                            if cells == 1 && (mc_len_u16 as usize) <= OP_PUSH_MAX_MC_BYTES {
                                                                let mut extra = [McCell::default(); 4];
                                                                extra[0] = c0;
                                                                bar_pos[b] = bp + 1;
                                                                emit_mc_push!(extra, 1, mc_len_u16, tid, false);
                                                                sweep_drained += 1;
                                                                lane_prev_hits[b] = 1;
                                                                found_hit = true;
                                                                if consec_hits == 0 {
                                                                    let (pkts, calls, drops) = lmt.flush();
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
                                                            } else if cells == 4 && (mc_len_u16 as usize) <= OP_PUSH_MAX_MC_BYTES {
                                                                let p1 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp + 1, bar4_stride, n_bar4_lanes)) };
                                                                let p2 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp + 2, bar4_stride, n_bar4_lanes)) };
                                                                let p3 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp + 3, bar4_stride, n_bar4_lanes)) };
                                                                let q123 = unsafe { load_3x64b_ldpq_regs(p1, p2, p3) };
                                                                match (
                                                                    unsafe { decode_mc_regs(q123[0], bp + 1) },
                                                                    unsafe { decode_mc_regs(q123[1], bp + 2) },
                                                                    unsafe { decode_mc_regs(q123[2], bp + 3) },
                                                                ) {
                                                                    (CellPoll::Ready(c1), CellPoll::Ready(c2), CellPoll::Ready(c3)) => {
                                                                        let extra = [c0, c1, c2, c3];
                                                                        bar_pos[b] = bp + 4;
                                                                        emit_mc_push!(extra, 4, mc_len_u16, tid, false);
                                                                        sweep_drained += 1;
                                                                        lane_prev_hits[b] = 1;
                                                                        found_hit = true;
                                                                        if consec_hits == 0 {
                                                                            let (pkts, calls, drops) = lmt.flush();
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
                                                                    (CellPoll::Torn, _, _) | (_, CellPoll::Torn, _) | (_, _, CellPoll::Torn) => {
                                                                        record_bar4_tear!();
                                                                    }
                                                                    _ => {}
                                                                }
                                                            } else if (2..=3).contains(&cells) && (mc_len_u16 as usize) <= OP_PUSH_MAX_MC_BYTES {
                                                                let mut extra = [McCell::default(); 4];
                                                                extra[0] = c0;
                                                                let mut all_ok = true;
                                                                for c in 1..cells {
                                                                    let cp = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp + c as u64, bar4_stride, n_bar4_lanes)) };
                                                                    match unsafe { McCell::poll_seq_ldpq(cp, bp + c as u64) } {
                                                                        CellPoll::Ready(ec) => extra[c] = ec,
                                                                        CellPoll::Torn => {
                                                                            record_bar4_tear!();
                                                                            all_ok = false;
                                                                            break;
                                                                        }
                                                                        CellPoll::Empty => {
                                                                            all_ok = false;
                                                                            break;
                                                                        }
                                                                    }
                                                                }
                                                                if all_ok {
                                                                    bar_pos[b] = bp + cells as u64;
                                                                    emit_mc_push!(extra, cells, mc_len_u16, tid, false);
                                                                    sweep_drained += 1;
                                                                    lane_prev_hits[b] = 1;
                                                                    found_hit = true;
                                                                    if consec_hits == 0 {
                                                                        let (pkts, calls, drops) = lmt.flush();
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
                                                            } else {
                                                                bar_pos[b] = bp + 1;
                                                                cnt.bad_host += 1;
                                                            }
                                                        } else if op == OP_DMA {
                                                            bar_pos[b] = bp + 1;
                                                            let rpc_seq = c0.w[1];
                                                            let src_iova = c0.w[2];
                                                            let total_bytes = c0.w[3] as usize;
                                                            let tx_slot = tx_stage_next & STAGE_MASK;
                                                            tx_stage_next = tx_stage_next.wrapping_add(1);
                                                            let dst_iova = inp.tx_stage_iova + (tx_slot * MAX_RPC_BYTES) as u64;
                                                            if total_bytes == 0 || total_bytes > MAX_RPC_BYTES {
                                                                cnt.bad_host += 1;
                                                            } else if let Some(dma) = inp.dma.as_mut() {
                                                                match dma.copy_vchan(VCHAN_FROM_HOST, src_iova, dst_iova, total_bytes as u32) {
                                                                    Ok(true) => {
                                                                        from_queued = true;
                                                                        from_inflight.push_back(FromHostJob {
                                                                            tx_slot,
                                                                            rpc_seq,
                                                                            mc_len: mc_len_u16,
                                                                            frag_cnt: aux,
                                                                            tid,
                                                                        });
                                                                    }
                                                                    _ => cnt.dma_failed += 1,
                                                                }
                                                            }
                                                            cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                                        } else {
                                                            bar_pos[b] = bp + 1;
                                                            cnt.bad_host += 1;
                                                        }
                                                    }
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
                                                let mut bp = bar_pos[b];
                                                let mut lane_drained = 0usize;
                                                let mut hit_miss = false;
                                                while lane_drained < per_lane_budget {
                                                    if tx_fanin > 1 && lane_prev_hits[b] == 0 && lane_drained == 0 {
                                                        let p0 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp, bar4_stride, n_bar4_lanes)) };
                                                        let qs0 = unsafe { load_64b_ldpq_regs(p0) };
                                                        match unsafe { decode_mc_regs(qs0, bp) } {
                                                            CellPoll::Empty => {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                            CellPoll::Torn => {
                                                                record_bar4_tear!();
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                            CellPoll::Ready(c0) => {
                                                                let (_bseq, mc_len_u16, aux, tid, op) = unpack_cell_meta(c0.w[0]);
                                                                if op == OP_PUSH && aux == 1 && (mc_len_u16 as usize) <= OP_PUSH_MAX_MC_BYTES {
                                                                    let mut extra = [McCell::default(); 4];
                                                                    extra[0] = c0;
                                                                    bp += 1;
                                                                    emit_mc_push!(extra, 1, mc_len_u16, tid, false);
                                                                    lane_drained += 1;
                                                                    continue;
                                                                }
                                                            }
                                                        }
                                                    }
                                                    let p0 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp, bar4_stride, n_bar4_lanes)) };
                                                    let p1 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp + 1, bar4_stride, n_bar4_lanes)) };
                                                    let p2 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp + 2, bar4_stride, n_bar4_lanes)) };
                                                    let p3 = unsafe { bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp + 3, bar4_stride, n_bar4_lanes)) };
                                                    let batch4 = unsafe { load_4x64b_ldpq_regs(p0, p1, p2, p3) };

                                                    let mut j = 0usize;
                                                    while j < 4 && lane_drained < per_lane_budget {
                                                        let cur_seq = bp;
                                                        match unsafe { decode_mc_regs(batch4[j], cur_seq) } {
                                                            CellPoll::Empty => {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                            CellPoll::Torn => {
                                                                record_bar4_tear!();
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                            CellPoll::Ready(cj) => {
                                                                let (_bseq, mc_len_u16, aux, tid, op) = unpack_cell_meta(cj.w[0]);
                                                                if op == OP_PUSH {
                                                                    let cells = aux as usize;
                                                                    if cells == 1 && (mc_len_u16 as usize) <= OP_PUSH_MAX_MC_BYTES {
                                                                        let mut extra = [McCell::default(); 4];
                                                                        extra[0] = cj;
                                                                        bp += 1;
                                                                        emit_mc_push!(extra, 1, mc_len_u16, tid, true);
                                                                        lane_drained += 1;
                                                                        j += 1;
                                                                    } else if (2..=4).contains(&cells) && (mc_len_u16 as usize) <= OP_PUSH_MAX_MC_BYTES {
                                                                        let mut extra = [McCell::default(); 4];
                                                                        extra[0] = cj;
                                                                        let mut all_ok = true;
                                                                        for c in 1..cells {
                                                                            let res = if j + c < 4 {
                                                                                unsafe { decode_mc_regs(batch4[j + c], cur_seq + c as u64) }
                                                                            } else {
                                                                                let cp = unsafe {
                                                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                                                        b,
                                                                                        cur_seq + c as u64,
                                                                                        bar4_stride,
                                                                                        n_bar4_lanes,
                                                                                    ))
                                                                                };
                                                                                unsafe { McCell::poll_seq_ldpq(cp, cur_seq + c as u64) }
                                                                            };
                                                                            match res {
                                                                                CellPoll::Ready(ec) => extra[c] = ec,
                                                                                CellPoll::Torn => {
                                                                                    record_bar4_tear!();
                                                                                    all_ok = false;
                                                                                    break;
                                                                                }
                                                                                CellPoll::Empty => {
                                                                                    all_ok = false;
                                                                                    break;
                                                                                }
                                                                            }
                                                                        }
                                                                        if !all_ok {
                                                                            hit_miss = true;
                                                                            break;
                                                                        }
                                                                        bp += cells as u64;
                                                                        emit_mc_push!(extra, cells, mc_len_u16, tid, true);
                                                                        lane_drained += 1;
                                                                        j += cells;
                                                                    } else {
                                                                        bp += 1;
                                                                        cnt.bad_host += 1;
                                                                        j += 1;
                                                                    }
                                                                } else if op == OP_DMA {
                                                                    bp += 1;
                                                                    let rpc_seq = cj.w[1];
                                                                    let src_iova = cj.w[2];
                                                                    let total_bytes = cj.w[3] as usize;
                                                                    let tx_slot = tx_stage_next & STAGE_MASK;
                                                                    tx_stage_next = tx_stage_next.wrapping_add(1);
                                                                    let dst_iova = inp.tx_stage_iova + (tx_slot * MAX_RPC_BYTES) as u64;
                                                                    if total_bytes == 0 || total_bytes > MAX_RPC_BYTES {
                                                                        cnt.bad_host += 1;
                                                                    } else if let Some(dma) = inp.dma.as_mut() {
                                                                        match dma.copy_vchan(VCHAN_FROM_HOST, src_iova, dst_iova, total_bytes as u32) {
                                                                            Ok(true) => {
                                                                                from_queued = true;
                                                                                from_inflight.push_back(FromHostJob {
                                                                                    tx_slot,
                                                                                    rpc_seq,
                                                                                    mc_len: mc_len_u16,
                                                                                    frag_cnt: aux,
                                                                                    tid,
                                                                                });
                                                                            }
                                                                            _ => cnt.dma_failed += 1,
                                                                        }
                                                                    }
                                                                    lane_drained += 1;
                                                                    j += 1;
                                                                } else {
                                                                    bp += 1;
                                                                    cnt.bad_host += 1;
                                                                    j += 1;
                                                                }
                                                            }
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
                                            if lmt.pending() > 0 {
                                                let t_f0 = cntvct_inline();
                                                let (pkts, calls, drops) = lmt.flush();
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
                                    } else {
                                        // Single-slot `u1` (`Normal-WB + ldar` or `MT_NORMAL_NC u1`) + LMT-Hybrid/Vec4
                                        for step in 0..tx_fanin {
                                            let b = if tx_fanin == 1 {
                                                bar4_lane_start
                                            } else {
                                                bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin)
                                            };
                                            let t_l0 = cntvct_inline();
                                            let mut bp = bar_pos[b];
                                            let mut lane_drained = 0usize;
                                            for _ in 0..per_lane_budget {
                                                let cell_ptr = unsafe {
                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp, bar4_stride, n_bar4_lanes))
                                                };
                                                let poll_res = if use_bar4_nc {
                                                    unsafe { McCell::poll_seq_ldpq(cell_ptr, bp) }
                                                } else {
                                                    unsafe { McCell::poll_seq(cell_ptr, bp) }
                                                };
                                                match poll_res {
                                                    CellPoll::Empty => break,
                                                    CellPoll::Torn => {
                                                        record_bar4_tear!();
                                                        break;
                                                    }
                                                    CellPoll::Ready(cell) => {
                                                        let (_bseq, mc_len_u16, aux, tid, op) = unpack_cell_meta(cell.w[0]);
                                                        if op == OP_PUSH {
                                                            let cells = aux as usize;
                                                            if cells == 0 || cells > 4 || (mc_len_u16 as usize) > OP_PUSH_MAX_MC_BYTES {
                                                                bp += 1;
                                                                cnt.bad_host += 1;
                                                                continue;
                                                            }
                                                            let mut extra = [McCell::default(); 4];
                                                            extra[0] = cell;
                                                            let mut all_ready = true;
                                                            for c in 1..cells {
                                                                let cp = unsafe {
                                                                    bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                                        b,
                                                                        bp + c as u64,
                                                                        bar4_stride,
                                                                        n_bar4_lanes,
                                                                    ))
                                                                };
                                                                let epoll = if use_bar4_nc {
                                                                    unsafe { McCell::poll_seq_ldpq(cp, bp + c as u64) }
                                                                } else {
                                                                    unsafe { McCell::poll_seq(cp, bp + c as u64) }
                                                                };
                                                                match epoll {
                                                                    CellPoll::Ready(ec) => extra[c] = ec,
                                                                    CellPoll::Torn => {
                                                                        record_bar4_tear!();
                                                                        all_ready = false;
                                                                        break;
                                                                    }
                                                                    CellPoll::Empty => {
                                                                        all_ready = false;
                                                                        break;
                                                                    }
                                                                }
                                                            }
                                                            if !all_ready {
                                                                break;
                                                            }
                                                            bp += cells as u64;
                                                            emit_mc_push!(extra, cells, mc_len_u16, tid, false);
                                                            lane_drained += 1;
                                                        } else if op == OP_DMA {
                                                            bp += 1;
                                                            let rpc_seq = cell.w[1];
                                                            let src_iova = cell.w[2];
                                                            let total_bytes = cell.w[3] as usize;
                                                            let tx_slot = tx_stage_next & STAGE_MASK;
                                                            tx_stage_next = tx_stage_next.wrapping_add(1);
                                                            let dst_iova = inp.tx_stage_iova + (tx_slot * MAX_RPC_BYTES) as u64;
                                                            if total_bytes == 0 || total_bytes > MAX_RPC_BYTES {
                                                                cnt.bad_host += 1;
                                                                continue;
                                                            }
                                                            if let Some(dma) = inp.dma.as_mut() {
                                                                match dma.copy_vchan(VCHAN_FROM_HOST, src_iova, dst_iova, total_bytes as u32) {
                                                                    Ok(true) => {
                                                                        from_queued = true;
                                                                        from_inflight.push_back(FromHostJob {
                                                                            tx_slot,
                                                                            rpc_seq,
                                                                            mc_len: mc_len_u16,
                                                                            frag_cnt: aux,
                                                                            tid,
                                                                        });
                                                                    }
                                                                    _ => cnt.dma_failed += 1,
                                                                }
                                                            }
                                                            lane_drained += 1;
                                                        } else {
                                                            bp += 1;
                                                            cnt.bad_host += 1;
                                                        }
                                                    }
                                                }
                                            }
                                            bar_pos[b] = bp;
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
                                    }
                                } else {
                                    // Stock `mbuf` baseline
                                    drained_push.clear();
                                    let t_m0 = cntvct_inline();
                                    let per_lane_mbuf = (MAX_DRAIN / tx_fanin).max(4);
                                    for step in 0..tx_fanin {
                                        let b = if tx_fanin == 1 {
                                            bar4_lane_start
                                        } else {
                                            bar4_lane_start + ((bar4_rr - bar4_lane_start + step) % tx_fanin)
                                        };
                                        let mut bp = bar_pos[b];
                                        for _ in 0..per_lane_mbuf {
                                            if drained_push.len() >= MAX_DRAIN {
                                                break;
                                            }
                                            let cell_ptr = unsafe {
                                                bar_ring_ptr.add(bar4_cell_offset_decoupled(b, bp, bar4_stride, n_bar4_lanes))
                                            };
                                            let poll_res = if use_bar4_nc {
                                                unsafe { McCell::poll_seq_ldpq(cell_ptr, bp) }
                                            } else {
                                                unsafe { McCell::poll_seq(cell_ptr, bp) }
                                            };
                                            match poll_res {
                                                CellPoll::Empty => break,
                                                CellPoll::Torn => {
                                                    record_bar4_tear!();
                                                    break;
                                                }
                                                CellPoll::Ready(cell) => {
                                                    let (_bseq, mc_len_u16, aux, tid, op) = unpack_cell_meta(cell.w[0]);
                                                    if op == OP_PUSH {
                                                        let cells = aux as usize;
                                                        if cells == 0 || cells > 4 || (mc_len_u16 as usize) > OP_PUSH_MAX_MC_BYTES {
                                                            bp += 1;
                                                            cnt.bad_host += 1;
                                                            continue;
                                                        }
                                                        let mut extra = [McCell::default(); 4];
                                                        extra[0] = cell;
                                                        let mut all_ready = true;
                                                        for c in 1..cells {
                                                            let cp = unsafe {
                                                                bar_ring_ptr.add(bar4_cell_offset_decoupled(
                                                                    b,
                                                                    bp + c as u64,
                                                                    bar4_stride,
                                                                    n_bar4_lanes,
                                                                ))
                                                            };
                                                            let epoll = if use_bar4_nc {
                                                                unsafe { McCell::poll_seq_ldpq(cp, bp + c as u64) }
                                                            } else {
                                                                unsafe { McCell::poll_seq(cp, bp + c as u64) }
                                                            };
                                                            match epoll {
                                                                CellPoll::Ready(ec) => extra[c] = ec,
                                                                CellPoll::Torn => {
                                                                    record_bar4_tear!();
                                                                    all_ready = false;
                                                                    break;
                                                                }
                                                                CellPoll::Empty => {
                                                                    all_ready = false;
                                                                    break;
                                                                }
                                                            }
                                                        }
                                                        if !all_ready {
                                                            break;
                                                        }
                                                        bp += cells as u64;
                                                        drained_push.push(DrainedPush {
                                                            mc_len: mc_len_u16,
                                                            tid,
                                                            cells: cells as u8,
                                                            extra,
                                                        });
                                                        sweep_drained += 1;
                                                    } else if op == OP_DMA {
                                                        bp += 1;
                                                        let rpc_seq = cell.w[1];
                                                        let src_iova = cell.w[2];
                                                        let total_bytes = cell.w[3] as usize;
                                                        let tx_slot = tx_stage_next & STAGE_MASK;
                                                        tx_stage_next = tx_stage_next.wrapping_add(1);
                                                        let dst_iova = inp.tx_stage_iova + (tx_slot * MAX_RPC_BYTES) as u64;
                                                        if total_bytes == 0 || total_bytes > MAX_RPC_BYTES {
                                                            cnt.bad_host += 1;
                                                            continue;
                                                        }
                                                        if let Some(dma) = inp.dma.as_mut() {
                                                            match dma.copy_vchan(
                                                                VCHAN_FROM_HOST,
                                                                src_iova,
                                                                dst_iova,
                                                                total_bytes as u32,
                                                            ) {
                                                                Ok(true) => {
                                                                    from_queued = true;
                                                                    from_inflight.push_back(FromHostJob {
                                                                        tx_slot,
                                                                        rpc_seq,
                                                                        mc_len: mc_len_u16,
                                                                        frag_cnt: aux,
                                                                        tid,
                                                                    });
                                                                }
                                                                _ => {
                                                                    cnt.dma_failed += 1;
                                                                }
                                                            }
                                                        }
                                                        sweep_drained += 1;
                                                    } else {
                                                        bp += 1;
                                                        cnt.bad_host += 1;
                                                    }
                                                }
                                            }
                                        }
                                        bar_pos[b] = bp;
                                    }
                                    if !drained_push.is_empty() {
                                        let now = rdtsc_after_loads();
                                        for dr in &drained_push {
                                            let mc_len = dr.mc_len as usize;
                                            for c in 0..(dr.cells as usize) {
                                                let off = c * 48;
                                                let take = (mc_len.saturating_sub(off)).min(48);
                                                push_mc_buf[off..off + take]
                                                    .copy_from_slice(&dr.extra[c].payload_bytes()[..take]);
                                            }
                                            let mc_slice = &push_mc_buf[..mc_len];
                                            let rpc_seq = mc_rpc_seq_from_opaque_16(mc_udp_opaque(mc_slice));
                                            if should_sample_t0(rpc_seq) {
                                                let t0 = sh_ref.host_t0[timing_index(rpc_seq)].0.load(Ordering::Relaxed);
                                                if t0 != 0 {
                                                    let ns = ((now.saturating_sub(t0)) as f64 * ticks_to_ns) as u64;
                                                    hist.record_ns(ns);
                                                }
                                            }
                                            let tid = (dr.tid as usize) & (MAX_PEERS - 1);
                                            let pgen_now = sh_ref.peer_gen.load(Ordering::Acquire);
                                            if pgen_now != local_peer_gen || local_peers[tid].is_none() {
                                                let g = sh_ref.peers.lock().unwrap();
                                                local_peers = *g;
                                                local_peer_gen = pgen_now;
                                            }
                                            if let Some(p) = local_peers[tid].as_ref() {
                                                send_mc_to_eth(
                                                    eth_pool_ref,
                                                    &mut inp.eth_txq,
                                                    &mut eth_tx,
                                                    p,
                                                    rpc_seq,
                                                    mc_slice,
                                                    &mut cnt,
                                                );
                                                cnt.rpcs_out += 1;
                                                cnt.small_out += 1;
                                                cnt.u1_pkts += 1;
                                            } else {
                                                cnt.bad_host += 1;
                                            }
                                        }
                                        if !eth_tx.is_empty() {
                                            flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                        }
                                        cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_m0);
                                    }
                                }

                                if tx_fanin > 1 {
                                    bar4_rr += 1;
                                    if bar4_rr >= bar4_lane_end {
                                        bar4_rr = bar4_lane_start;
                                    }
                                }

                                if sweep_drained > 0 || from_queued {
                                    tear_streak = 0;
                                    cnt.bar4_busy_polls += 1;
                                    if bar4_backoff_ns > 0 {
                                        backoff.on_hit(rdtsc_after_loads());
                                    }
                                    if !wc_ptr.is_null() {
                                        let ring_slots = (BAR4_TOTAL_RING_BYTES / n_bar4_lanes) / bar4_stride;
                                        let lane_win = (1024u64 / (n_bar4_lanes as u64)).max(64).min((ring_slots as u64) / 2);
                                        for b in bar4_lane_start..bar4_lane_end {
                                            let consumed = if let Some(zc) = zc_opt.as_mut() {
                                                let sc = zc.safe_credit(bar_pos[b] - 1, ring_slots as u64, lane_win);
                                                cnt.fc_gate_stalls = zc.fc_gate_stalls;
                                                sc
                                            } else {
                                                bar_pos[b] - 1
                                            };
                                            if consumed.saturating_sub(last_credit_sent[b]) >= credit_hyst {
                                                last_credit_sent[b] = consumed;
                                                let cw = [consumed, 0, 0, 0, 0, 0, 0, consumed];
                                                unsafe { store64_gathered(wc_ptr.add(credit_line_offset(b)), &cw) };
                                            }
                                        }
                                    }
                                } else {
                                    cnt.bar4_empty_polls += 1;
                                    if bar4_backoff_ns > 0 {
                                        backoff.on_empty(rdtsc_after_loads());
                                    }
                                }

                                if from_queued {
                                    if let Some(dma) = inp.dma.as_mut() {
                                        let _ = dma.submit_vchan(VCHAN_FROM_HOST);
                                    }
                                }
                            }

                            // 2c. Reap DPI FromHost completions -> transmit out `eth0`
                            if !from_inflight.is_empty() {
                                if let Some(dma) = inp.dma.as_mut() {
                                    let (n, failed) = dma.completed_vchan(VCHAN_FROM_HOST, 32);
                                    if failed {
                                        cnt.dma_failed += 1;
                                    }
                                    if n > 0 {
                                        std::sync::atomic::fence(Ordering::Acquire);
                                        let now = rdtsc_after_loads();
                                        if let Some(lmt) = lmt_opt.as_mut() {
                                            lmt.fence_inflight();
                                        }
                                        for _ in 0..n {
                                            if let Some(job) = from_inflight.pop_front() {
                                                if should_sample_t0(job.rpc_seq) {
                                                    let t0 = sh_ref.host_t0[timing_index(job.rpc_seq)].0.load(Ordering::Relaxed);
                                                    if t0 != 0 {
                                                        let ns = ((now.saturating_sub(t0)) as f64 * ticks_to_ns) as u64;
                                                        hist.record_ns(ns);
                                                    }
                                                }
                                                let mc_len = job.mc_len as usize;
                                                let _ = job.frag_cnt;
                                                let mc_slice = unsafe {
                                                    std::slice::from_raw_parts(
                                                        tx_stage_ptr.add(job.tx_slot * MAX_RPC_BYTES + 8),
                                                        mc_len,
                                                    )
                                                };
                                                let tid = (job.tid as usize) & (MAX_PEERS - 1);
                                                let pgen_now = sh_ref.peer_gen.load(Ordering::Acquire);
                                                if pgen_now != local_peer_gen || local_peers[tid].is_none() {
                                                    let g = sh_ref.peers.lock().unwrap();
                                                    local_peers = *g;
                                                    local_peer_gen = pgen_now;
                                                }
                                                if let Some(p) = local_peers[tid].as_ref() {
                                                    send_mc_to_eth(
                                                        eth_pool_ref,
                                                        &mut inp.eth_txq,
                                                        &mut eth_tx,
                                                        p,
                                                        job.rpc_seq,
                                                        mc_slice,
                                                        &mut cnt,
                                                    );
                                                    cnt.rpcs_out += 1;
                                                    cnt.large_out += 1;
                                                }
                                            }
                                        }
                                        if !eth_tx.is_empty() {
                                            flush_txq(&mut inp.eth_txq, &mut eth_tx, &mut cnt.eth_tx_drops);
                                        }
                                    }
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

            if let Some(srv) = _lease_srv {
                srv.close();
            }
            Ok(())
        })?;

        Ok(())
    }
}
