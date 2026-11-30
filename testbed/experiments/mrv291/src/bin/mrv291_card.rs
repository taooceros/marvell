//! MRV-291 Unified CN106 100GbE SmartNIC Engine for Unmodified Upstream `MICA2` and `Memcached`.
//!
//! Combines the full MRV-282..285 + MRV-290 raw-Ethernet mainline:
//! - Pure Raw Ethernet/IPv4/UDP (`42 B` L2/L3/L4 header, ZERO RoCEv2, ZERO software ICRC)
//! - Per-RX-queue private L2-hot compact NPA `Mempool` (`4095 x 512 B = 2.0 MiB/queue`)
//! - Zero-`mbuf` 1-line CQE `S3d-compact` / `S3l-compact` RX + bank-double-buffered `NpaLmtFreer`
//! - `R2`/`R4` batched `prod_idx` (`dmb oshst` + 1 x 64 B `PEM0 WC` per burst, zero writeback)
//! - Zero-writeback `SG2 df=1` BAR4 TX (`load_8x_u64_stride128` / `load_4x_u64_stride`, zero `NC strb`)
//! - Bidirectional explicit credit (`bar4_cons_head` with strict `NIX_SQB_PREFETCH = 1` + `rx_cons_head`)
//! - Fair apples-to-apples `--mode sdp` (`Stock DPDK`) bridge carrying identical raw Ethernet frames.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv291_card runs on the aarch64 CN106 card");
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
        Burst, Cn10kRxqInfo, Cn10kTxqInfo, Eal, Mbuf, Mempool, Memzone, Port, PortStats, RxQueue,
        TxQueue,
    };
    use dpdk_sys as ffi;
    use mrv195::{
        BAR4_CELL_STRIDE_DEFAULT, BAR4_TOTAL_RING_BYTES, CTRL_BAR4_STRIDE, CTRL_CARD_ACK_GEN,
        CTRL_CARD_CORES, CTRL_CARD_TX_CORES, CTRL_HOST_READY_GEN, CTRL_RX_ZONE_IOVA,
        ETH_MBUF_BUF_SIZE, MAX_DRAIN, RX_ZONE_BYTES, SDP_HDR_LEN, SDP_MBUF_BUF_SIZE, SDP_MTU,
        SDP_UDP_DST_PORT,
    };
    use mrv279::cn106::cntvct_inline;
    use mrv279::zc::cn106_zc::{
        ZcLmtEmitter, load_4x_u64_stride, load_8x_u64_stride128, load_u64_nc as load_u64_nc_tx,
    };
    use mrv279::zc::{CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, CTRL_ZC_LINES};
    use mrv283::cn106_rx::{
        NpaLmtFreer, clear_cqe_w8_w9, dmb_ishld, dmb_oshst, ldar_u64, ldadda_cq_status,
        load_cqe_w8_w9, prfm_pldl1strm, write_cq_door,
    };
    use mrv285::cn106_ext::{load_cqe_rss_tag, load_u64_nc};
    use mrv291::{
        APP_MC, APP_MICA2, CTRL_APP_TYPE, CTRL_BAR4_SLOTS_CAP, CTRL_BIDIR_CREDIT,
        CTRL_CARD_RX_PROTO, CTRL_CREDIT_STRIDE, CTRL_RX_RING_SLOTS,
        CTRL_RX_SLOT_SHIFT, DEFAULT_CREDIT_STRIDE, MAX_LANES, MAX_PEERS, MAX_SZ_CLS, MC_REP_LENS,
        MC_UDP_PORT, MICA_REP_LENS, MICA_UDP_PORT, MRV291_CARD_SYNC_ADDR, OP_NET, PROBE_MAGIC,
        PROBE_UDP_PORT,
        RAW_HDR_LEN, RX_PROTO_BATCH_PROD_RSS, bar4_rx_cons_offset, build_raw_reply_hdr42,
        cqe_line1_raw_len, credit_crossed_stride, credit_line_offset_m291, decode_raw_tail,
        effective_bar4_ring_slots, effective_rx_slots_m291, fc_safe_bar4_cons_sg2,
        mc_sz_cls_for_pay_len, mica_sz_cls_for_pay_len, pack_bar4_cons_line, pack_mc_rx_meta,
        pack_prod_meta_line, partition_id_for_hash, probe_cookie, ring_avail_space,
        rx_meta_offset_m291, rx_ring_offset_m291, rx_safe_cap_m291, store_u64_nc, unpack_seq_meta,
    };
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT, SLOT_BYTES};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::rt::lock_all_memory;

    const ETH_RX_DESC: u16 = 2048;
    const ETH_TX_DESC: u16 = 2048;
    const SDP_DESC: u16 = 2048;
    const RX_POOL_MBUFS_COMPACT: u32 = 4095;
    const COMPACT_DATA_ROOM: u16 = 384; // 128 mbuf + 384 = 512 B -> 2.0 MiB/queue, fits <= 256 B wire!
    const COMPACT_MTU: u16 = 256;
    const MAX_RAW_BATCH: usize = 64;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum AppArg {
        Mica2,
        Mc,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Direct,
        Sdp,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxEngine {
        S3dCompact,
        S3lCompact,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum OnOff {
        Off,
        On,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = AppArg::Mica2)]
        app: AppArg,
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,
        #[arg(long, value_enum, default_value_t = RxEngine::S3dCompact)]
        rx_engine: RxEngine,
        #[arg(long, value_enum, default_value_t = OnOff::On)]
        bidir_credit: OnOff,
        #[arg(long, default_value_t = DEFAULT_CREDIT_STRIDE)]
        credit_stride: u64,
        #[arg(long, default_value_t = 0)]
        rx_ring_slots: usize,
        #[arg(long, default_value_t = 0)]
        bar4_slots_cap: usize,
        #[arg(long, default_value_t = 64)]
        rx_batch: usize,
        #[arg(long, default_value_t = 1)]
        split_rx: usize,
        #[arg(long, default_value_t = 32)]
        dyn_max: usize,
        #[arg(long, default_value_t = 2000)]
        bar4_backoff_ns: u64,
        #[arg(long)]
        adaptive_backoff: bool,
        #[arg(long, default_value_t = 4096)]
        watchdog_interval: u64,
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        #[arg(long, default_value = "0002:01:00.2")]
        sdp_dev: String,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_nc_dev: String,
        /// SDP queue count (`--mode sdp`; equals host worker count `H`).
        #[arg(long, default_value_t = 1)]
        sdp_queues: u16,
        /// SDP payload bytes (for `rx_poll_mem=1` alignment; auto-sized if 0).
        #[arg(long, default_value_t = 0)]
        sdp_pay_bytes: usize,
        #[arg(long, default_value_t = 0)]
        host_pf: u8,
        #[arg(long, default_value_t = 1)]
        host_vf: u16,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        control: String,
        #[arg(long, default_value = MRV291_CARD_SYNC_ADDR)]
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
                unsafe { libc::close(*fd) };
            }
        }
    }

    // -------------------------------------------------------------------------
    // Direct CN106 RX CQ Wrapper (`S3d-compact` / `S3l-compact`)
    // -------------------------------------------------------------------------
    struct RawCq {
        desc: usize,
        cq_door: *mut u64,
        cq_status: *mut u64,
        wdata: u64,
        qmask: u32,
        head: u32,
        available: u32,
        data_off: u64,
        pkts_since_wd: u64,
        last_wd_tsc: u64,
        cq_door_calls: u64,
        ldadda_calls: u64,
        slow_cqes: u64,
        fatal_err: u64,
    }

    impl RawCq {
        fn new(info: Cn10kRxqInfo) -> Self {
            Self {
                desc: info.desc as usize,
                cq_door: info.cq_door as *mut u64,
                cq_status: info.cq_status as *mut u64,
                wdata: info.wdata,
                qmask: info.qmask,
                head: info.head,
                available: 0,
                data_off: info.data_off as u64,
                pkts_since_wd: 0,
                last_wd_tsc: cntvct_inline(),
                cq_door_calls: 0,
                ldadda_calls: 0,
                slow_cqes: 0,
                fatal_err: 0,
            }
        }

        #[inline(always)]
        fn refresh_ldadda(&mut self) -> u32 {
            let st = unsafe { ldadda_cq_status(self.cq_status, self.wdata) };
            self.ldadda_calls += 1;
            let tail = (st & 0xfffff) as u32;
            let head = ((st >> 20) & 0xfffff) as u32;
            let avail = tail.wrapping_sub(head) & self.qmask;
            self.head = head;
            self.available = avail;
            avail
        }

        #[cold]
        fn consume_slow_cqe(&mut self, freer: &mut NpaLmtFreer, clear_line1: bool) {
            self.slow_cqes += 1;
            let cqe = (self.desc + ((self.head as usize) << 7)) as *mut u8;
            let w0 = unsafe { (cqe as *const u64).read_volatile() };
            let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
            let segs = ((w8 >> 48) & 0x3) as usize;
            if segs >= 1 && w9 != 0 {
                freer.push(w9 - self.data_off);
                if segs >= 2 {
                    let w10 = unsafe { (cqe.add(80) as *const u64).read_volatile() };
                    if w10 != 0 {
                        freer.push(w10 - self.data_off);
                    }
                }
                if segs >= 3 {
                    let w11 = unsafe { (cqe.add(88) as *const u64).read_volatile() };
                    if w11 != 0 {
                        freer.push(w11 - self.data_off);
                    }
                }
            }
            if ((w0 >> 20) & 0xff) != 0 {
                self.fatal_err += 1;
            }
            if clear_line1 {
                unsafe {
                    clear_cqe_w8_w9(cqe);
                    dmb_oshst();
                }
            }
            self.head = (self.head + 1) & self.qmask;
            if self.available > 0 {
                self.available -= 1;
            }
            unsafe { write_cq_door(self.cq_door, self.wdata, 1) };
            self.cq_door_calls += 1;
        }
    }

    // -------------------------------------------------------------------------
    // Rate-Adaptive Multi-TX Empty-Poll Backoff (MRV-282 Nuance)
    // -------------------------------------------------------------------------
    struct RawAdaptiveBackoff {
        backoff_ticks: u64,
        active_window_ticks: u64,
        enabled: bool,
        last_hit_tsc: u64,
        empty_streak: u32,
    }

    impl RawAdaptiveBackoff {
        fn new(backoff_ns: u64, enabled: bool, tsc_hz: f64) -> Self {
            Self {
                backoff_ticks: ((backoff_ns as f64) * 1e-9 * tsc_hz) as u64,
                active_window_ticks: (3_200.0 * 1e-9 * tsc_hz) as u64,
                enabled: enabled && backoff_ns > 0,
                last_hit_tsc: 0,
                empty_streak: 0,
            }
        }

        #[inline(always)]
        fn on_hit(&mut self, now: u64) {
            self.last_hit_tsc = now;
            self.empty_streak = 0;
        }

        #[inline(always)]
        fn on_empty(&mut self, now: u64) {
            if !self.enabled {
                return;
            }
            self.empty_streak = self.empty_streak.saturating_add(1);
            if self.empty_streak < 2 || now.wrapping_sub(self.last_hit_tsc) >= self.active_window_ticks {
                return;
            }
            let target = now.wrapping_add(self.backoff_ticks);
            while cntvct_inline() < target {
                unsafe { std::arch::asm!("yield", options(nomem, nostack)) };
            }
        }
    }

    #[inline(always)]
    unsafe fn load64_words(ptr: *const u8) -> [u64; 8] {
        let mut out = [0u64; 8];
        unsafe {
            std::ptr::copy_nonoverlapping(ptr, out.as_mut_ptr().cast::<u8>(), 64);
        }
        out
    }

    #[inline(always)]
    unsafe fn load_padded_64(ptr: *const u8, len: usize) -> [u64; 8] {
        let mut buf = [0u8; 64];
        let n = len.min(64);
        unsafe {
            std::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), n);
        }
        unsafe { std::mem::transmute::<[u8; 64], [u64; 8]>(buf) }
    }

    #[inline(always)]
    unsafe fn flush_prod_idx_m291(wc_ptr: *mut u8, lane: usize, prod_idx: u64) {
        unsafe {
            let meta_dst = wc_ptr.add(rx_meta_offset_m291(lane));
            let line = pack_prod_meta_line(prod_idx);
            store64_gathered(meta_dst, &line);
        }
    }

    #[inline(always)]
    unsafe fn push_bar4_cons_wc_m291(wc_ptr: *mut u8, bar4_lane: usize, safe_cons: u64) {
        unsafe {
            let dst = wc_ptr.add(credit_line_offset_m291(bar4_lane));
            let line = pack_bar4_cons_line(safe_cons);
            store64_gathered(dst, &line);
        }
    }

    #[inline(always)]
    fn build_sdp_hdr(dst_mac: [u8; 6], src_mac: [u8; 6], q: usize, pay_bytes: usize) -> [u8; SDP_HDR_LEN] {
        let mut h = [0u8; SDP_HDR_LEN];
        h[0..6].copy_from_slice(&dst_mac);
        h[6..12].copy_from_slice(&src_mac);
        h[12] = 0x08;
        h[13] = 0x00;
        let ip_tot = (20 + 8 + 6 + pay_bytes) as u16;
        let udp_len = (8 + 6 + pay_bytes) as u16;
        h[14] = 0x45;
        h[16..18].copy_from_slice(&ip_tot.to_be_bytes());
        h[20] = 0x40;
        h[22] = 64;
        h[23] = 17;
        h[26..30].copy_from_slice(&[10, 10, 0, 2]);
        h[30..34].copy_from_slice(&[10, 10, 0, 1]);
        h[34..36].copy_from_slice(&((15000 + q) as u16).to_be_bytes());
        h[36..38].copy_from_slice(&SDP_UDP_DST_PORT.to_be_bytes());
        h[38..40].copy_from_slice(&udp_len.to_be_bytes());
        h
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
    fn alloc_raw_mbuf<'e>(pool: &Mempool<'e>, hdr42: &[u8; RAW_HDR_LEN], pay: &[u8]) -> Option<Mbuf<'e>> {
        let mut m = pool.alloc()?;
        let tot = (RAW_HDR_LEN + pay.len()) as u16;
        let dst = m.append(tot)?;
        dst[..RAW_HDR_LEN].copy_from_slice(hdr42);
        dst[RAW_HDR_LEN..].copy_from_slice(pay);
        Some(m)
    }

    #[cold]
    fn handle_probe_frame<'p, 'e>(
        frame: &[u8],
        rx_lane: usize,
        reply_src_port: u16,
        probe_pool: &Mempool<'e>,
        probe_txq: &Mutex<TxQueue<'p, 'e>>,
        cnt: &mut CoreSnapshot,
    ) {
        if frame.len() < 66 {
            return;
        }
        let magic = u64::from_le_bytes(frame[42..50].try_into().unwrap());
        let rpc_seq = u64::from_le_bytes(frame[50..58].try_into().unwrap());
        let cookie = u64::from_le_bytes(frame[58..66].try_into().unwrap());
        if magic != PROBE_MAGIC || rpc_seq == 0 || cookie != probe_cookie(rpc_seq) {
            cnt.bad_wire += 1;
            return;
        }
        let tid = frame[11] & 0x0f;
        let mut pay = [0u8; 24];
        pay[0..8].copy_from_slice(&PROBE_MAGIC.to_le_bytes());
        pay[8..16].copy_from_slice(&rpc_seq.to_le_bytes());
        pay[16..20].copy_from_slice(&(rx_lane as u32).to_le_bytes());
        pay[20..24].copy_from_slice(&0x2910_cafeu32.to_le_bytes());
        let hdr = build_raw_reply_hdr42(tid, reply_src_port, 24);
        if let Some(m) = alloc_raw_mbuf(probe_pool, &hdr, &pay) {
            let mut guard = probe_txq.lock().unwrap();
            let mut pb = Burst::<MAX_DRAIN>::new();
            let _ = pb.push(m);
            flush_txq(&mut guard, &mut pb, &mut cnt.eth_tx_drops);
            cnt.eth_tx_pkts += 1;
            cnt.probes += 1;
        }
    }

    // -------------------------------------------------------------------------
    // Per-core stats & Shared Coordinator
    // -------------------------------------------------------------------------
    #[derive(Clone, Default)]
    struct CoreSnapshot {
        eth_rx_pkts: u64,
        eth_tx_pkts: u64,
        rpcs_in: u64,
        rpcs_out: u64,
        prod_notifies: u64,
        card_rx_credit_drops: u64,
        card_rx_cons_reloads: u64,
        bar4_credit_pushes: u64,
        bar4_fc_defers: u64,
        bad_wire: u64,
        eth_tx_drops: u64,
        sdp_tx_drops: u64,
        probes: u64,
        bar4_empty_polls: u64,
        bar4_busy_polls: u64,
        lmt_steorl_calls: u64,
        npa_steorl_calls: u64,
        npa_freed_ptrs: u64,
        rx_cq_door_calls: u64,
        rx_ldadda_calls: u64,
        rx_slow_cqes: u64,
        rx_fatal_err: u64,
        fc_gate_stalls: u64,
        rx_busy_tsc: u64,
        tx_busy_tsc: u64,
        wall_tsc: u64,
    }

    impl CoreSnapshot {
        fn add_assign(&mut self, o: &CoreSnapshot) {
            self.eth_rx_pkts += o.eth_rx_pkts;
            self.eth_tx_pkts += o.eth_tx_pkts;
            self.rpcs_in += o.rpcs_in;
            self.rpcs_out += o.rpcs_out;
            self.prod_notifies += o.prod_notifies;
            self.card_rx_credit_drops += o.card_rx_credit_drops;
            self.card_rx_cons_reloads += o.card_rx_cons_reloads;
            self.bar4_credit_pushes += o.bar4_credit_pushes;
            self.bar4_fc_defers += o.bar4_fc_defers;
            self.bad_wire += o.bad_wire;
            self.eth_tx_drops += o.eth_tx_drops;
            self.sdp_tx_drops += o.sdp_tx_drops;
            self.probes += o.probes;
            self.bar4_empty_polls += o.bar4_empty_polls;
            self.bar4_busy_polls += o.bar4_busy_polls;
            self.lmt_steorl_calls += o.lmt_steorl_calls;
            self.npa_steorl_calls += o.npa_steorl_calls;
            self.npa_freed_ptrs += o.npa_freed_ptrs;
            self.rx_cq_door_calls += o.rx_cq_door_calls;
            self.rx_ldadda_calls += o.rx_ldadda_calls;
            self.rx_slow_cqes += o.rx_slow_cqes;
            self.rx_fatal_err += o.rx_fatal_err;
            self.fc_gate_stalls += o.fc_gate_stalls;
            self.rx_busy_tsc += o.rx_busy_tsc;
            self.tx_busy_tsc += o.tx_busy_tsc;
            self.wall_tsc = self.wall_tsc.max(o.wall_tsc);
        }
    }

    struct Shared {
        quit: AtomicBool,
        n_cores: usize,
        cmd_word: AtomicU64,
        done_cnt: AtomicU64,
        detach_rx_done: AtomicU64,
        host_gen: AtomicU64,
        host_retarget_done: AtomicU64,
        bar4_stride: AtomicU64,
        zc_lines: AtomicU64,
        rx_slot_shift: AtomicU64,
        rx_ring_slots: AtomicU64,
        host_rx_lanes: AtomicU64,
        host_bar4_lanes: AtomicU64,
        wc_ptrs: [AtomicUsize; 8],
        per_core_snap: Mutex<Vec<CoreSnapshot>>,
    }

    impl Shared {
        fn new(n_cores: usize, n_tx: usize) -> Self {
            Self {
                quit: AtomicBool::new(false),
                n_cores,
                cmd_word: AtomicU64::new(0),
                done_cnt: AtomicU64::new(0),
                detach_rx_done: AtomicU64::new(0),
                host_gen: AtomicU64::new(0),
                host_retarget_done: AtomicU64::new(0),
                bar4_stride: AtomicU64::new(BAR4_CELL_STRIDE_DEFAULT as u64),
                zc_lines: AtomicU64::new(1),
                rx_slot_shift: AtomicU64::new(6),
                rx_ring_slots: AtomicU64::new(2048),
                host_rx_lanes: AtomicU64::new(1),
                host_bar4_lanes: AtomicU64::new(n_tx.max(1) as u64),
                wc_ptrs: std::array::from_fn(|_| AtomicUsize::new(0)),
                per_core_snap: Mutex::new(vec![CoreSnapshot::default(); n_cores]),
            }
        }

        fn run_cmd(&self, cmd: u64) -> Option<(CoreSnapshot, Vec<CoreSnapshot>)> {
            let next_gen = (self.cmd_word.load(Ordering::Relaxed) >> 4) + 1;
            self.done_cnt.store(0, Ordering::Release);
            if cmd == 3 {
                self.detach_rx_done.store(0, Ordering::Release);
            }
            self.cmd_word.store((next_gen << 4) | (cmd & 0xf), Ordering::Release);
            let t0 = Instant::now();
            while self.done_cnt.load(Ordering::Acquire) < self.n_cores as u64 {
                if t0.elapsed() > Duration::from_secs(5) {
                    return None;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            let guard = self.per_core_snap.lock().unwrap();
            let mut tot = CoreSnapshot::default();
            for s in guard.iter() {
                tot.add_assign(s);
            }
            Some((tot, guard.clone()))
        }
    }

    fn read_xstats_json(ps: &PortStats<'_, '_>) -> String {
        let mut parts = Vec::new();
        if let Ok(xs) = ps.xstats() {
            for (k, v) in xs {
                if k.contains("drop")
                    || k.contains("err")
                    || k.contains("imissed")
                    || k.contains("nombuf")
                    || k.contains("rx_octs")
                    || k.contains("tx_octs")
                {
                    parts.push(format!("\"{}\":{}", k.replace('"', ""), v));
                }
            }
        }
        parts.join(",")
    }

    #[derive(Clone, Copy)]
    enum WorkerRole {
        DirectRx(usize),
        DirectTx(usize),
        SdpBridge(usize),
    }

    struct WorkerInput<'e, 'p> {
        role: WorkerRole,
        eth_rxq: Option<RxQueue<'e, 'p>>,
        eth_txq: Option<TxQueue<'e, 'p>>,
        sdp_rxq: Option<RxQueue<'e, 'p>>,
        wc_wins: Vec<OutboundWindow>,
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
        let tsc_hz = eal.tsc_hz() as f64;
        let rx_batch = args.rx_batch.clamp(1, MAX_RAW_BATCH);
        let bidir_credit = args.bidir_credit == OnOff::On;
        let credit_stride = args.credit_stride.clamp(16, 1024);
        let app_id = match args.app {
            AppArg::Mica2 => APP_MICA2,
            AppArg::Mc => APP_MC,
        };
        let app_udp_port = match args.app {
            AppArg::Mica2 => MICA_UDP_PORT,
            AppArg::Mc => MC_UDP_PORT,
        };

        let (n_rx_q, n_tx) = match args.mode {
            Mode::Direct => {
                let nr = args.split_rx;
                if nr == 0 || nr >= n_cores {
                    return Err(format!("--split-rx {nr} must be in 1..{n_cores}").into());
                }
                (nr, n_cores - nr)
            }
            Mode::Sdp => (n_cores, n_cores),
        };

        let tad_pmu = Arc::new(TadPmu::open()?);

        // 1. Open 100GbE `eth0` with per-RX-queue private compact L2-hot NPA Mempools!
        let eth_id = Port::by_name(&eal, &args.eth_dev)?;
        let eth_sock = Port::socket_of(&eal, eth_id);
        let mut eth_rx_pools: Vec<Mempool<'_>> = Vec::with_capacity(n_rx_q);
        for q in 0..n_rx_q {
            let mp = Mempool::new_with_cache(
                &eal,
                &format!("m291_rxp_{q}"),
                RX_POOL_MBUFS_COMPACT,
                if args.mode == Mode::Direct { 0 } else { 256 },
                COMPACT_DATA_ROOM,
                eth_sock,
            )?;
            eth_rx_pools.push(mp);
        }
        let probe_pool = Mempool::new_with_buf_size(&eal, "m291_probe_p", 2047, ETH_MBUF_BUF_SIZE, eth_sock)?;
        let mut sdp_eth_tx_pools: Vec<Mempool<'_>> = Vec::new();
        let mut sdp_tx_pools: Vec<Mempool<'_>> = Vec::new();
        if args.mode == Mode::Sdp {
            for q in 0..n_cores {
                sdp_eth_tx_pools.push(Mempool::new_with_buf_size(
                    &eal,
                    &format!("m291_etx_{q}"),
                    4095,
                    ETH_MBUF_BUF_SIZE,
                    eth_sock,
                )?);
                sdp_tx_pools.push(Mempool::new_with_buf_size(
                    &eal,
                    &format!("m291_stx_{q}"),
                    4095,
                    SDP_MBUF_BUF_SIZE,
                    eth_sock,
                )?);
            }
        }

        let eth_tx_q = (n_tx + 1) as u16;
        let tx_offloads = unsafe { ffi::dpdk_sys_tx_offload_mbuf_fast_free() };
        let rx_pool_refs: Vec<&Mempool<'_>> = eth_rx_pools.iter().collect();
        let mut eth_port = Port::start_with_opts_rss_asym_per_queue_ex(
            &eal,
            eth_id,
            &rx_pool_refs,
            eth_tx_q,
            ETH_RX_DESC,
            ETH_TX_DESC,
            Some(COMPACT_MTU),
            n_rx_q > 1,
            tx_offloads,
            true,
            Some(100_000),
        )?;
        eth_port.promiscuous()?;

        let rx_pool_auras: Vec<u64> = eth_rx_pools.iter().map(|mp| mp.pool_id()).collect();
        let rx_pool_avail_start: u64 = eth_rx_pools.iter().map(|mp| mp.avail_count() as u64).sum();

        // 2. Optional `sdp1-1` port for fair `--mode sdp` (`Stock DPDK`) bridge!
        let n_sdp_q = args.sdp_queues.max(1) as usize;
        let mut sdp_rx_pool_opt: Option<Mempool<'_>> = None;
        let mut sdp_port_opt: Option<Port<'_>> = None;
        let mut sdp_card_mac = [0x02u8, 0x91, 0x5d, 0x00, 0x00, 0x02];
        if args.mode == Mode::Sdp {
            let sdp_id = Port::by_name(&eal, &args.sdp_dev)?;
            let sdp_sock = Port::socket_of(&eal, sdp_id);
            let mp = Mempool::new_with_buf_size(
                &eal,
                "m291_sdp_rx",
                ((n_sdp_q as u32) * 4096).max(8191),
                SDP_MBUF_BUF_SIZE,
                sdp_sock,
            )?;
            let sp = Port::start_with_opts_rss(
                &eal,
                sdp_id,
                &mp,
                n_sdp_q as u16,
                SDP_DESC,
                SDP_DESC,
                Some(SDP_MTU),
                n_sdp_q > 1,
            )?;
            sp.promiscuous()?;
            sdp_card_mac = sp.mac();
            sdp_rx_pool_opt = Some(mp);
            sdp_port_opt = Some(sp);
        }
        let _keep_sdp_rx_pool = sdp_rx_pool_opt;

        // 3. Pre-build L2-hot `42 B` raw Ethernet/IPv4/UDP reply headers for all `(tid, sz_cls)`!
        let hdr_mz_bytes = MAX_PEERS * MAX_SZ_CLS * 64;
        let hdr_mz = Memzone::reserve_contiguous(&eal, "m291_hdr42", hdr_mz_bytes, eth_sock, 4096)?;
        let rep_lens = match args.app {
            AppArg::Mica2 => MICA_REP_LENS,
            AppArg::Mc => MC_REP_LENS,
        };
        unsafe {
            std::ptr::write_bytes(hdr_mz.as_ptr(), 0, hdr_mz_bytes);
            for tid in 0..MAX_PEERS {
                for cls in 0..MAX_SZ_CLS {
                    let h = build_raw_reply_hdr42(tid as u8, app_udp_port, rep_lens[cls]);
                    let off = (tid * MAX_SZ_CLS + cls) << 6;
                    std::ptr::copy_nonoverlapping(h.as_ptr(), hdr_mz.as_ptr().add(off), RAW_HDR_LEN);
                }
            }
        }
        let hdr_base_iova = hdr_mz.iova();
        let hdr_base_ptr = hdr_mz.as_ptr() as usize;

        // 4. BAR4 Slot 15 + `PEM0 WC` outbound windows + `MT_NORMAL_NC` (Direct mode only)
        let mut bar4_mz_opt: Option<Memzone<'_>> = None;
        let mut _bar4_win_opt: Option<Bar4Window> = None;
        let mut _bar4_nc_opt: Option<testbed::bar4_nc::Bar4NcMapping> = None;
        let mut all_wc_wins: Vec<OutboundWindow> = Vec::new();
        let mut bar4_ptr_usize: usize = 0;
        let mut bar4_ring_ptr_usize: usize = 0;
        let mut bar4_iova: u64 = 0;
        let mut lease_listener_opt: Option<TcpListener> = None;

        if args.mode == Mode::Direct {
            let bar4_mz = Memzone::reserve_contiguous(&eal, "m291_bar4", SLOT_BYTES, eth_sock, SLOT_BYTES as u32)?;
            unsafe {
                std::ptr::write_bytes(bar4_mz.as_ptr(), 0, SLOT_BYTES);
                bar4_mz.as_ptr().add(READY_OFFSET).cast::<u64>().write_volatile(READY);
                bar4_mz.as_ptr().add(NONCE_OFFSET).cast::<u64>().write_volatile(0);
                bar4_mz.as_ptr().add(CTRL_CARD_CORES).cast::<u64>().write_volatile(n_rx_q as u64);
                bar4_mz.as_ptr().add(CTRL_CARD_TX_CORES).cast::<u64>().write_volatile(n_tx as u64);
                bar4_mz.as_ptr().add(CTRL_CARD_RX_PROTO).cast::<u64>().write_volatile(RX_PROTO_BATCH_PROD_RSS);
                bar4_mz.as_ptr().add(CTRL_BIDIR_CREDIT).cast::<u64>().write_volatile(if bidir_credit { 1 } else { 0 });
                bar4_mz.as_ptr().add(CTRL_CREDIT_STRIDE).cast::<u64>().write_volatile(credit_stride);
                bar4_mz.as_ptr().add(CTRL_RX_RING_SLOTS).cast::<u64>().write_volatile(args.rx_ring_slots as u64);
                bar4_mz.as_ptr().add(CTRL_BAR4_SLOTS_CAP).cast::<u64>().write_volatile(args.bar4_slots_cap as u64);
                bar4_mz.as_ptr().add(CTRL_APP_TYPE).cast::<u64>().write_volatile(app_id);
            }
            let bar4_pa = bar4_mz.phys_addr().ok_or("rte_mem_virt2phy failed on BAR4")?;
            _bar4_win_opt = Some(Bar4Window::claim(SLOT, bar4_pa)?);
            let n_wc = (n_rx_q + n_tx).min(8).max(1);
            for r in 0..n_wc {
                all_wc_wins.push(OutboundWindow::claim(255 - r, args.host_pf, args.host_vf, true)?);
            }
            let nc = testbed::bar4_nc::Bar4NcMapping::open_and_map(
                &args.bar4_nc_dev,
                bar4_mz.as_ptr(),
                bar4_pa,
            )?;
            eprintln!("mrv291_card: BAR4 mapped MT_NORMAL_NC (par={:#018x})", nc.par_el1);
            bar4_ptr_usize = bar4_mz.as_ptr() as usize;
            bar4_ring_ptr_usize = nc.as_ptr() as usize;
            bar4_iova = bar4_mz.iova();
            _bar4_nc_opt = Some(nc);
            bar4_mz_opt = Some(bar4_mz);
            lease_listener_opt = Some(TcpListener::bind(&args.control)?);
        }

        let shared = Arc::new(Shared::new(n_cores, n_tx));
        {
            let sh = Arc::clone(&shared);
            ctrlc::set_handler(move || sh.quit.store(true, Ordering::Relaxed))?;
        }

        let sync_listener = TcpListener::bind(&args.sync)?;
        sync_listener.set_nonblocking(true)?;

        let (eth_stats, mut eth_rxqs, mut eth_txqs) = eth_port.split_rx_tx_queues();
        let _ = eth_stats.stats_reset();
        let _ = eth_stats.xstats_reset();
        let probe_txq_raw = eth_txqs.pop().unwrap();
        let pinfo = probe_txq_raw.cn10k_info().expect("cn10k_info on probe TXQ");
        let global_lmt_base = pinfo.lmt_base;
        let sqes_per_sqb_log2 = pinfo.sqes_per_sqb_log2;
        let shared_probe_txq = Mutex::new(probe_txq_raw);

        let (sdp_stats_opt, mut sdp_rxqs, sdp_txqs_vec) = if let Some(sp) = sdp_port_opt.as_mut() {
            let (ss, rqs, tqs) = sp.split_rx_tx_queues();
            let _ = ss.stats_reset();
            let mtxs: Vec<Mutex<TxQueue<'_, '_>>> = tqs.into_iter().map(Mutex::new).collect();
            (Some(ss), rqs, mtxs)
        } else {
            (None, Vec::new(), Vec::new())
        };
        let _keep_sdp_stats = sdp_stats_opt;

        let n_wc = all_wc_wins.len().max(1);
        let mut inputs: Vec<WorkerInput<'_, '_>> = Vec::with_capacity(n_cores);
        let mut erx_it = eth_rxqs.drain(..);
        let mut etx_it = eth_txqs.drain(..);
        let mut srx_it = sdp_rxqs.drain(..);

        match args.mode {
            Mode::Direct => {
                for r in 0..n_rx_q {
                    inputs.push(WorkerInput {
                        role: WorkerRole::DirectRx(r),
                        eth_rxq: Some(erx_it.next().unwrap()),
                        eth_txq: None,
                        sdp_rxq: None,
                        wc_wins: if r == 0 { std::mem::take(&mut all_wc_wins) } else { Vec::new() },
                    });
                }
                for t in 0..n_tx {
                    inputs.push(WorkerInput {
                        role: WorkerRole::DirectTx(t),
                        eth_rxq: None,
                        eth_txq: Some(etx_it.next().unwrap()),
                        sdp_rxq: None,
                        wc_wins: Vec::new(),
                    });
                }
            }
            Mode::Sdp => {
                for c in 0..n_cores {
                    inputs.push(WorkerInput {
                        role: WorkerRole::SdpBridge(c),
                        eth_rxq: Some(erx_it.next().unwrap()),
                        eth_txq: Some(etx_it.next().unwrap()),
                        sdp_rxq: srx_it.next(),
                        wc_wins: Vec::new(),
                    });
                }
            }
        }

        let app_arg = args.app;
        let mode = args.mode;
        let rx_engine = args.rx_engine;
        let dyn_max = args.dyn_max.clamp(1, 32);
        let bar4_backoff_ns = args.bar4_backoff_ns;
        let adaptive_backoff = args.adaptive_backoff;
        let watchdog_interval = args.watchdog_interval;
        let req_rx_ring_slots = args.rx_ring_slots;
        let bar4_slots_cap = args.bar4_slots_cap;
        let sdp_pay_bytes_cfg = args.sdp_pay_bytes;

        let eth_rx_pools_ref = &eth_rx_pools;
        let rx_pool_auras_ref = &rx_pool_auras;
        let probe_pool_ref = &probe_pool;
        let probe_txq_ref = &shared_probe_txq;
        let sdp_eth_tx_pools_ref = &sdp_eth_tx_pools;
        let sdp_tx_pools_ref = &sdp_tx_pools;
        let sdp_txqs_ref = &sdp_txqs_vec;
        let sh_ref = &shared;

        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let _lease_srv = if let (Some(bmz), Some(ll)) = (bar4_mz_opt.as_ref(), lease_listener_opt) {
                let nonce_ref: &AtomicU64 = unsafe { &*bmz.as_ptr().add(NONCE_OFFSET).cast::<AtomicU64>() };
                Some(lease::serve(scope, ll, nonce_ref)?)
            } else {
                None
            };

            let sh_srv = Arc::clone(&shared);
            let pmu_srv = Arc::clone(&tad_pmu);
            let eth_stats_ref = &eth_stats;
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
                                        let _ = eth_stats_ref.stats_reset();
                                        let _ = eth_stats_ref.xstats_reset();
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
                                            let est = eth_stats_ref.stats().unwrap_or_default();
                                            let exs = read_xstats_json(eth_stats_ref);
                                            let avail_now: u64 = eth_rx_pools_ref
                                                .iter()
                                                .map(|mp| mp.avail_count() as u64)
                                                .sum();
                                            let wall_s = if tsc_hz > 0.0 { (tot.wall_tsc as f64) / tsc_hz } else { 0.0 };
                                            let rx_pct = if tot.wall_tsc > 0 && n_rx_q > 0 {
                                                100.0 * (tot.rx_busy_tsc as f64) / ((tot.wall_tsc as f64) * (n_rx_q as f64))
                                            } else {
                                                0.0
                                            };
                                            let tx_pct = if tot.wall_tsc > 0 && n_tx > 0 {
                                                100.0 * (tot.tx_busy_tsc as f64) / ((tot.wall_tsc as f64) * (n_tx as f64))
                                            } else {
                                                0.0
                                            };
                                            let avg_lmt = if tot.lmt_steorl_calls > 0 {
                                                tot.eth_tx_pkts as f64 / tot.lmt_steorl_calls as f64
                                            } else {
                                                0.0
                                            };
                                            let avg_prod = if tot.prod_notifies > 0 {
                                                tot.rpcs_in as f64 / tot.prod_notifies as f64
                                            } else {
                                                0.0
                                            };
                                            let per_in: Vec<String> = per_core.iter().map(|s| s.rpcs_in.to_string()).collect();
                                            let per_out: Vec<String> = per_core.iter().map(|s| s.rpcs_out.to_string()).collect();
                                            format!(
                                                "{{\"app\":\"{:?}\",\"mode\":\"{:?}\",\"rx_engine\":\"{:?}\",\
                                                 \"bidir_credit\":{},\"credit_stride\":{},\"n_cores\":{},\"n_rx_q\":{},\"n_tx\":{},\
                                                 \"n_rx_lanes\":{},\"n_bar4_lanes\":{},\"wall_s\":{:.6},\
                                                 \"rx_busy_pct_avg\":{:.2},\"tx_busy_pct_avg\":{:.2},\
                                                 \"eth_rx_pkts\":{},\"eth_tx_pkts\":{},\"rpcs_in\":{},\"rpcs_out\":{},\
                                                 \"prod_notifies\":{},\"avg_prod_batch\":{:.2},\
                                                 \"card_rx_credit_drops\":{},\"card_rx_cons_reloads\":{},\
                                                 \"bar4_credit_pushes\":{},\"bar4_fc_defers\":{},\"fc_gate_stalls\":{},\
                                                 \"bar4_empty_polls\":{},\"bar4_busy_polls\":{},\"lmt_steorl_calls\":{},\"avg_lmt_batch\":{:.2},\
                                                 \"npa_steorl_calls\":{},\"npa_freed_ptrs\":{},\"rx_cq_door_calls\":{},\
                                                 \"rx_ldadda_calls\":{},\"rx_slow_cqes\":{},\"rx_fatal_err\":{},\
                                                 \"rx_pool_avail_start\":{},\"rx_pool_avail_now\":{},\"rx_pool_leaked\":{},\
                                                 \"per_core_in\":[{}],\"per_core_out\":[{}],\
                                                 \"bad_wire\":{},\"eth_tx_drops\":{},\"sdp_tx_drops\":{},\"probes\":{},\
                                                 \"eth_ipackets\":{},\"eth_opackets\":{},\"eth_ibytes\":{},\"eth_obytes\":{},\
                                                 \"eth_imissed\":{},\"eth_ierrors\":{},\"eth_oerrors\":{},\"eth_rx_nombuf\":{},\
                                                 \"eth_xstats\":{{{}}}}}",
                                                app_arg, mode, rx_engine,
                                                bidir_credit, credit_stride, n_cores, n_rx_q, n_tx,
                                                sh_srv.host_rx_lanes.load(Ordering::Acquire),
                                                sh_srv.host_bar4_lanes.load(Ordering::Acquire),
                                                wall_s, rx_pct, tx_pct,
                                                tot.eth_rx_pkts, tot.eth_tx_pkts, tot.rpcs_in, tot.rpcs_out,
                                                tot.prod_notifies, avg_prod,
                                                tot.card_rx_credit_drops, tot.card_rx_cons_reloads,
                                                tot.bar4_credit_pushes, tot.bar4_fc_defers, tot.fc_gate_stalls,
                                                tot.bar4_empty_polls, tot.bar4_busy_polls, tot.lmt_steorl_calls, avg_lmt,
                                                tot.npa_steorl_calls, tot.npa_freed_ptrs, tot.rx_cq_door_calls,
                                                tot.rx_ldadda_calls, tot.rx_slow_cqes, tot.rx_fatal_err,
                                                rx_pool_avail_start, avail_now,
                                                rx_pool_avail_start.saturating_sub(avail_now),
                                                per_in.join(","), per_out.join(","),
                                                tot.bad_wire, tot.eth_tx_drops, tot.sdp_tx_drops, tot.probes,
                                                est.ipackets, est.opackets, est.ibytes, est.obytes,
                                                est.imissed, est.ierrors, est.oerrors, est.rx_nombuf, exs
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

            println!(
                "MRV291_CARD ready app={:?} mode={:?} rx_engine={:?} bidir_credit={} credit_stride={} \
                 n_cores={} n_rx_q={} n_tx={} sdp_queues={} sqes_per_sqb_log2={} pool_avail={} tsc_hz={:.0}",
                app_arg, mode, rx_engine, bidir_credit, credit_stride,
                n_cores, n_rx_q, n_tx, n_sdp_q, sqes_per_sqb_log2, rx_pool_avail_start, tsc_hz
            );
            let _ = std::io::stdout().flush();

            eal.on_each_lcore(inputs, move |core_idx, mut inp| {
                let lcore_id = unsafe { ffi::dpdk_sys_lcore_id() };
                let bar_base_ptr = bar4_ptr_usize as *mut u8;
                let bar_ring_ptr = bar4_ring_ptr_usize as *mut u8;

                let (rx_lane, tx_lane) = match inp.role {
                    WorkerRole::DirectRx(r) => (r, 0),
                    WorkerRole::DirectTx(t) => (0, t),
                    WorkerRole::SdpBridge(c) => (c, c),
                };

                let mut raw_cq = if matches!(inp.role, WorkerRole::DirectRx(_)) {
                    let rq = inp.eth_rxq.as_ref().unwrap();
                    let info = rq.cn10k_info().expect("cn10k_info on eth RXQ");
                    Some(RawCq::new(info))
                } else {
                    None
                };

                let mut npa_freer = if matches!(inp.role, WorkerRole::DirectRx(_)) {
                    Some(NpaLmtFreer::new(rx_pool_auras_ref[rx_lane], global_lmt_base, lcore_id))
                } else {
                    None
                };

                let mut sg2_opt = if matches!(inp.role, WorkerRole::DirectTx(_)) {
                    let txq = inp.eth_txq.as_ref().unwrap();
                    let tinfo = txq.cn10k_info().expect("cn10k_info on eth TXQ");
                    Some(ZcLmtEmitter::new(tinfo, lcore_id, dyn_max, false, false))
                } else {
                    None
                };
                let txq_info_opt: Option<Cn10kTxqInfo> = if matches!(inp.role, WorkerRole::DirectTx(_)) {
                    inp.eth_txq.as_ref().and_then(|q| q.cn10k_info())
                } else {
                    None
                };

                let mut cnt = CoreSnapshot::default();
                let mut reset_tsc = cntvct_inline();
                let mut handled_cmd_gen: u64 = 0;
                let mut local_host_gen: u64 = 0;
                let mut wc_ptr: *mut u8 = std::ptr::null_mut();

                let mut bar4_stride: usize = BAR4_CELL_STRIDE_DEFAULT;
                let mut zc_lines: usize = 1;
                let mut rx_slot_shift: usize = 6;
                let mut rx_slot_mask: usize = 2047;
                let mut rx_cap: u64 = rx_safe_cap_m291(2048);
                let mut n_rx_lanes: usize = n_rx_q;
                let mut n_bar4_lanes: usize = n_tx.max(1);
                let mut tx_fanin: usize = 1;
                let mut bar4_lane_start: usize = 0;
                let mut bar4_rr: usize = 0;

                let mut rx_seqs = [1u64; MAX_LANES];
                let mut cached_host_cons = [0u64; MAX_LANES];
                let mut mc_rx_rr: usize = 0;
                let mut bar_pos = [1u64; MAX_LANES];
                let mut last_bar4_credit_pushed = [0u64; MAX_LANES];
                let mut last_fc_poll_bp = [0u64; MAX_LANES];
                let mut lane_prev_hits = [0u8; MAX_LANES];
                let mut in_burst = false;
                let mut consec_hits: u32 = 0;
                let mut tx_idle_polls: u64 = 0;
                let fc_poll_min_step: u64 = (credit_stride / 2).max(32);

                let mut backoff = RawAdaptiveBackoff::new(
                    bar4_backoff_ns,
                    adaptive_backoff && n_tx > 1,
                    tsc_hz,
                );
                let wd_timeout_ticks = (0.0005 * tsc_hz) as u64;

                let mut batch_w9 = [0u64; MAX_RAW_BATCH];
                let mut batch_len = [0usize; MAX_RAW_BATCH];
                let mut batch_tags = [0u32; MAX_RAW_BATCH];

                // SDP bridge buffers
                let mut sdp_eth_rx = Burst::<MAX_DRAIN>::new();
                let mut sdp_eth_tx = Burst::<MAX_DRAIN>::new();
                let mut sdp_rx_b = Burst::<MAX_DRAIN>::new();
                let mut sdp_tx_bursts: Vec<Burst<'_, MAX_DRAIN>> = (0..n_sdp_q).map(|_| Burst::new()).collect();
                let mut sdp_host_mac = [0xffu8; 6];
                let sdp_pay_bytes = if sdp_pay_bytes_cfg > 0 {
                    sdp_pay_bytes_cfg
                } else {
                    match app_arg {
                        AppArg::Mica2 => 128,
                        AppArg::Mc => 208,
                    }
                };

                let mut iter: u64 = 0;
                while !sh_ref.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);
                    if (iter & 0x3ff) == 0 {
                        let word = sh_ref.cmd_word.load(Ordering::Acquire);
                        let g = word >> 4;
                        if g > handled_cmd_gen {
                            let cmd = word & 0xf;
                            let now = cntvct_inline();
                            cnt.wall_tsc = now.saturating_sub(reset_tsc);
                            if let Some(cq) = raw_cq.as_ref() {
                                cnt.rx_cq_door_calls = cq.cq_door_calls;
                                cnt.rx_ldadda_calls = cq.ldadda_calls;
                                cnt.rx_slow_cqes = cq.slow_cqes;
                                cnt.rx_fatal_err = cq.fatal_err;
                            }
                            if let Some(fr) = npa_freer.as_ref() {
                                cnt.npa_steorl_calls = fr.steorl_calls;
                                cnt.npa_freed_ptrs = fr.freed_ptrs;
                            }
                            if let Some(em) = sg2_opt.as_ref() {
                                cnt.fc_gate_stalls = em.fc_gate_stalls;
                            }
                            if cmd == 1 {
                                cnt = CoreSnapshot::default();
                                if let Some(cq) = raw_cq.as_mut() {
                                    cq.cq_door_calls = 0;
                                    cq.ldadda_calls = 0;
                                    cq.slow_cqes = 0;
                                    cq.fatal_err = 0;
                                }
                                if let Some(fr) = npa_freer.as_mut() {
                                    fr.steorl_calls = 0;
                                    fr.freed_ptrs = 0;
                                }
                                if let Some(em) = sg2_opt.as_mut() {
                                    em.fc_gate_stalls = 0;
                                }
                                reset_tsc = now;
                            } else if cmd == 2 {
                                sh_ref.per_core_snap.lock().unwrap()[core_idx] = cnt.clone();
                            } else if cmd == 3 {
                                local_host_gen = 0;
                                wc_ptr = std::ptr::null_mut();
                                unsafe { std::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
                                if core_idx == 0 {
                                    while sh_ref.detach_rx_done.load(Ordering::Acquire) < (n_cores - 1) as u64 {
                                        std::hint::spin_loop();
                                    }
                                    for win in inp.wc_wins.iter_mut() {
                                        let _ = win.detach();
                                    }
                                    for p in sh_ref.wc_ptrs.iter() {
                                        p.store(0, Ordering::Release);
                                    }
                                } else {
                                    sh_ref.detach_rx_done.fetch_add(1, Ordering::Release);
                                }
                            }
                            handled_cmd_gen = g;
                            sh_ref.done_cnt.fetch_add(1, Ordering::Release);
                        }

                        // Host Handshake (Direct mode)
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
                                    let stride = unsafe {
                                        (*bar_base_ptr.add(CTRL_BAR4_STRIDE).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    let zcl = unsafe {
                                        (*bar_base_ptr.add(CTRL_ZC_LINES).cast::<AtomicU64>())
                                            .load(Ordering::Acquire)
                                    };
                                    let rshift = unsafe {
                                        (*bar_base_ptr.add(CTRL_RX_SLOT_SHIFT).cast::<AtomicU64>())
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
                                    let aligned = iova & !(OUTBOUND_REGION_BYTES - 1);
                                    let off = (iova - aligned) as usize;
                                    for (w, win) in inp.wc_wins.iter_mut().enumerate() {
                                        match win.retarget_range(aligned, off, RX_ZONE_BYTES) {
                                            Ok(()) => {
                                                sh_ref.wc_ptrs[w].store(win.as_ptr() as usize, Ordering::Release);
                                            }
                                            Err(e) => {
                                                eprintln!("MRV291_CARD wc_win[{w}] retarget failed: {e}");
                                                sh_ref.wc_ptrs[w].store(0, Ordering::Release);
                                            }
                                        }
                                    }
                                    // Clear BAR4 TX ring & RX credit lines via MT_NORMAL_NC (zero WB/NC aliasing!)
                                    unsafe {
                                        for l in 0..MAX_LANES {
                                            store_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(l)), 0);
                                        }
                                        // Zero BAR4 TX ring tail words via NC so fresh host run starts clean
                                        let mut p = 0usize;
                                        while p < BAR4_TOTAL_RING_BYTES {
                                            store_u64_nc(bar_ring_ptr.add(p + 56), 0);
                                            p += 64;
                                        }
                                        std::arch::asm!("dsb sy; isb", options(nostack, preserves_flags));
                                    }
                                    let eff_shift = match rshift {
                                        6 | 7 | 8 => rshift as usize,
                                        _ => 7,
                                    };
                                    let eff_slots = effective_rx_slots_m291(req_rx_ring_slots, eff_shift);
                                    sh_ref.bar4_stride.store(
                                        match stride {
                                            128 | 256 => stride,
                                            _ => 128,
                                        },
                                        Ordering::Release,
                                    );
                                    sh_ref.zc_lines.store(zcl.clamp(1, 3), Ordering::Release);
                                    sh_ref.rx_slot_shift.store(eff_shift as u64, Ordering::Release);
                                    sh_ref.rx_ring_slots.store(eff_slots as u64, Ordering::Release);
                                    sh_ref.host_rx_lanes.store(h_rx_l.max(n_rx_q as u64), Ordering::Release);
                                    sh_ref.host_bar4_lanes.store(h_b4_l.max(n_tx as u64), Ordering::Release);
                                    sh_ref.host_retarget_done.store(0, Ordering::Release);
                                    sh_ref.host_gen.store(hgen, Ordering::Release);
                                    pending_ack_gen = hgen;
                                }
                            }
                            let hgen_now = sh_ref.host_gen.load(Ordering::Acquire);
                            if hgen_now != 0 && hgen_now != local_host_gen {
                                bar4_stride = sh_ref.bar4_stride.load(Ordering::Acquire) as usize;
                                zc_lines = sh_ref.zc_lines.load(Ordering::Acquire) as usize;
                                rx_slot_shift = sh_ref.rx_slot_shift.load(Ordering::Acquire) as usize;
                                let rx_ring_slots = sh_ref.rx_ring_slots.load(Ordering::Acquire) as usize;
                                rx_slot_mask = rx_ring_slots - 1;
                                rx_cap = rx_safe_cap_m291(rx_ring_slots);
                                n_rx_lanes = sh_ref.host_rx_lanes.load(Ordering::Acquire) as usize;
                                n_bar4_lanes = sh_ref.host_bar4_lanes.load(Ordering::Acquire) as usize;
                                tx_fanin = (n_bar4_lanes / n_tx.max(1)).max(1);
                                bar4_lane_start = tx_lane * tx_fanin;
                                bar4_rr = bar4_lane_start;
                                rx_seqs = [1u64; MAX_LANES];
                                cached_host_cons = [0u64; MAX_LANES];
                                mc_rx_rr = 0;
                                bar_pos = [1u64; MAX_LANES];
                                last_bar4_credit_pushed = [0u64; MAX_LANES];
                                last_fc_poll_bp = [0u64; MAX_LANES];
                                lane_prev_hits = [0u8; MAX_LANES];
                                in_burst = false;
                                consec_hits = 0;
                                tx_idle_polls = 0;
                                wc_ptr = match inp.role {
                                    WorkerRole::DirectRx(r) => sh_ref.wc_ptrs[r % n_wc].load(Ordering::Acquire) as *mut u8,
                                    WorkerRole::DirectTx(t) => sh_ref.wc_ptrs[(n_rx_q + t) % n_wc].load(Ordering::Acquire) as *mut u8,
                                    WorkerRole::SdpBridge(_) => std::ptr::null_mut(),
                                };
                                if !wc_ptr.is_null() {
                                    unsafe { std::arch::asm!("isb", options(nostack, preserves_flags)) };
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

                    match inp.role {
                        // =====================================================
                        // 1. DirectPush Zero-`mbuf` `S3d/S3l-compact` RX Core
                        // =====================================================
                        WorkerRole::DirectRx(_) => {
                            let cq = raw_cq.as_mut().unwrap();
                            let freer = npa_freer.as_mut().unwrap();
                            let desc = cq.desc;
                            let qmask = cq.qmask;
                            let data_off = cq.data_off;
                            let lim = rx_batch;
                            let do_wc = local_host_gen != 0 && !wc_ptr.is_null();

                            let mut head = cq.head;
                            let mut n = 0usize;
                            let mut slow_hit = false;
                            let t_rx0: u64;

                            match rx_engine {
                                RxEngine::S3dCompact => {
                                    let cqe0 = (desc + ((head as usize) << 7)) as *mut u8;
                                    let w9_0 = unsafe { ldar_u64(cqe0.add(72) as *const u64) };
                                    if w9_0 == 0 {
                                        if watchdog_interval > 0
                                            && (cq.pkts_since_wd >= watchdog_interval
                                                || ((iter & 0xfff) == 0
                                                    && cntvct_inline().wrapping_sub(cq.last_wd_tsc)
                                                        >= wd_timeout_ticks))
                                        {
                                            cq.pkts_since_wd = 0;
                                            cq.last_wd_tsc = cntvct_inline();
                                            if cq.refresh_ldadda() > 0 {
                                                let w9_re = unsafe { ldar_u64(cqe0.add(72) as *const u64) };
                                                if w9_re == 0 {
                                                    cq.consume_slow_cqe(freer, true);
                                                    freer.flush();
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                    t_rx0 = cntvct_inline();
                                    while n < lim {
                                        let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                        unsafe {
                                            prfm_pldl1strm(pf_cqe.add(64));
                                            prfm_pldl1strm(pf_cqe);
                                        }
                                        let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                        let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                        if w9 == 0 {
                                            break;
                                        }
                                        if let Some(plen) = cqe_line1_raw_len(w8, w9, 60, 256) {
                                            batch_w9[n] = w9;
                                            batch_len[n] = plen;
                                            batch_tags[n] = unsafe { load_cqe_rss_tag(cqe) };
                                            unsafe { clear_cqe_w8_w9(cqe) };
                                            head = (head + 1) & qmask;
                                            n += 1;
                                        } else {
                                            if n > 0 {
                                                break;
                                            }
                                            slow_hit = true;
                                            break;
                                        }
                                    }
                                    if n > 0 {
                                        unsafe {
                                            dmb_ishld();
                                            dmb_oshst();
                                        }
                                        cq.head = head;
                                        unsafe { write_cq_door(cq.cq_door, cq.wdata, n as u32) };
                                        cq.cq_door_calls += 1;
                                        cq.pkts_since_wd += n as u64;
                                        cnt.eth_rx_pkts += n as u64;
                                    }
                                }
                                RxEngine::S3lCompact => {
                                    if cq.available == 0 && cq.refresh_ldadda() == 0 {
                                        continue;
                                    }
                                    t_rx0 = cntvct_inline();
                                    let todo = (cq.available as usize).min(lim);
                                    while n < todo {
                                        let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                        unsafe {
                                            prfm_pldl1strm(pf_cqe.add(64));
                                            prfm_pldl1strm(pf_cqe);
                                        }
                                        let cqe = (desc + ((head as usize) << 7)) as *const u8;
                                        let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                        if let Some(plen) = cqe_line1_raw_len(w8, w9, 60, 256) {
                                            batch_w9[n] = w9;
                                            batch_len[n] = plen;
                                            batch_tags[n] = unsafe { load_cqe_rss_tag(cqe) };
                                            head = (head + 1) & qmask;
                                            n += 1;
                                        } else {
                                            slow_hit = true;
                                            break;
                                        }
                                    }
                                    if n > 0 {
                                        cq.head = head;
                                        cq.available -= n as u32;
                                        unsafe { write_cq_door(cq.cq_door, cq.wdata, n as u32) };
                                        cq.cq_door_calls += 1;
                                        cnt.eth_rx_pkts += n as u64;
                                    }
                                }
                            }

                            if n > 0 {
                                for p in 0..n.min(4) {
                                    unsafe {
                                        prfm_pldl1strm(batch_w9[p] as *const u8);
                                        prfm_pldl1strm((batch_w9[p] + 64) as *const u8);
                                    }
                                }
                                let mut dirty_mask: u16 = 0;
                                let fan_per_rx = (n_rx_lanes / n_rx_q).max(1);

                                for i in 0..n {
                                    if i + 4 < n {
                                        unsafe {
                                            prfm_pldl1strm(batch_w9[i + 4] as *const u8);
                                            prfm_pldl1strm((batch_w9[i + 4] + 64) as *const u8);
                                        }
                                    }
                                    let ptr = batch_w9[i] as *const u8;
                                    let plen = batch_len[i];
                                    let frame = unsafe { std::slice::from_raw_parts(ptr, plen) };
                                    if frame[12] == 0x08 && frame[13] == 0x00 && frame[23] == 17 {
                                        let dport = u16::from_be_bytes([frame[36], frame[37]]);
                                        if (dport == app_udp_port || dport == PROBE_UDP_PORT)
                                            && plen >= 66
                                            && u64::from_le_bytes(frame[42..50].try_into().unwrap()) == PROBE_MAGIC
                                        {
                                            handle_probe_frame(frame, rx_lane, dport, probe_pool_ref, probe_txq_ref, &mut cnt);
                                        } else if dport == app_udp_port && plen >= RAW_HDR_LEN + 24 {
                                            if do_wc {
                                                match app_arg {
                                                    AppArg::Mica2 => {
                                                        // Wire payload starts at `[48..plen]` (6 B batch pad at `[42..48]`):
                                                        // `[48..56]=w0(seq_meta)`, `[56..64]=w1(key_hash)`, `[64..72]=w2(mica_meta)`, `[72..]=key+val`
                                                        let pay_len = plen.saturating_sub(48);
                                                        if pay_len >= 32 {
                                                            let key_hash = u64::from_le_bytes(frame[56..64].try_into().unwrap());
                                                            let pid = partition_id_for_hash(key_hash);
                                                            if n_rx_q > 1 && (pid % n_rx_q) != rx_lane {
                                                                // Strict SPSC safety guard: refuse cross-core lane race!
                                                                cnt.bad_wire += 1;
                                                                freer.push(batch_w9[i] - data_off);
                                                                continue;
                                                            }
                                                            let h_lane = if n_rx_lanes == n_rx_q {
                                                                rx_lane
                                                            } else {
                                                                pid % n_rx_lanes
                                                            };
                                                            let mut can_write = true;
                                                            if bidir_credit {
                                                                let prod = rx_seqs[h_lane] - 1;
                                                                if ring_avail_space(prod, cached_host_cons[h_lane], rx_cap) == 0 {
                                                                    cached_host_cons[h_lane] = unsafe {
                                                                        load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(h_lane)))
                                                                    };
                                                                    cnt.card_rx_cons_reloads += 1;
                                                                    if ring_avail_space(prod, cached_host_cons[h_lane], rx_cap) == 0 {
                                                                        can_write = false;
                                                                        cnt.card_rx_credit_drops += 1;
                                                                    }
                                                                }
                                                            }
                                                            if can_write {
                                                                let my_seq = rx_seqs[h_lane];
                                                                let dst = unsafe {
                                                                    wc_ptr.add(rx_ring_offset_m291(h_lane, my_seq, rx_slot_mask, rx_slot_shift))
                                                                };
                                                                let pay_ptr = unsafe { ptr.add(48) };
                                                                if pay_len <= 64 {
                                                                    let mut c0 = unsafe { load_padded_64(pay_ptr, pay_len) };
                                                                    // Stash R4 HW RSS tag into spare `[56..60]` when `pay_len <= 56`
                                                                    if pay_len <= 56 {
                                                                        c0[7] = (batch_tags[i] as u64) | ((pay_len as u64) << 32);
                                                                    }
                                                                    unsafe { store64_gathered(dst, &c0) };
                                                                } else {
                                                                    let c0 = unsafe { load64_words(pay_ptr) };
                                                                    let c1 = unsafe { load_padded_64(pay_ptr.add(64), pay_len - 64) };
                                                                    unsafe {
                                                                        store64_gathered(dst, &c0);
                                                                        store64_gathered(dst.add(64), &c1);
                                                                    }
                                                                }
                                                                rx_seqs[h_lane] = my_seq + 1;
                                                                dirty_mask |= 1u16 << h_lane;
                                                                cnt.rpcs_in += 1;
                                                            }
                                                        } else {
                                                            cnt.bad_wire += 1;
                                                        }
                                                    }
                                                    AppArg::Mc => {
                                                        let mc_len = plen - RAW_HDR_LEN;
                                                        let tid = frame[11] & 0x0f;
                                                        let h_lane = if fan_per_rx == 1 {
                                                            rx_lane
                                                        } else {
                                                            let l = rx_lane + mc_rx_rr * n_rx_q;
                                                            mc_rx_rr += 1;
                                                            if mc_rx_rr >= fan_per_rx {
                                                                mc_rx_rr = 0;
                                                            }
                                                            l
                                                        };
                                                        let mut can_write = true;
                                                        if bidir_credit {
                                                            let prod = rx_seqs[h_lane] - 1;
                                                            if ring_avail_space(prod, cached_host_cons[h_lane], rx_cap) == 0 {
                                                                cached_host_cons[h_lane] = unsafe {
                                                                    load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(h_lane)))
                                                                };
                                                                cnt.card_rx_cons_reloads += 1;
                                                                if ring_avail_space(prod, cached_host_cons[h_lane], rx_cap) == 0 {
                                                                    can_write = false;
                                                                    cnt.card_rx_credit_drops += 1;
                                                                }
                                                            }
                                                        }
                                                        if can_write {
                                                            let my_seq = rx_seqs[h_lane];
                                                            let dst = unsafe {
                                                                wc_ptr.add(rx_ring_offset_m291(h_lane, my_seq, rx_slot_mask, rx_slot_shift))
                                                            };
                                                            let meta_w = pack_mc_rx_meta(mc_len as u16, tid, batch_tags[i]);
                                                            let mc_ptr = unsafe { ptr.add(RAW_HDR_LEN) };
                                                            // Line 0: `[0..8] = meta_w`, `[8..64] = mc[0..56]`
                                                            let mut b0 = [0u8; 64];
                                                            b0[0..8].copy_from_slice(&meta_w.to_le_bytes());
                                                            let take0 = mc_len.min(56);
                                                            unsafe { std::ptr::copy_nonoverlapping(mc_ptr, b0.as_mut_ptr().add(8), take0) };
                                                            let c0 = unsafe { std::mem::transmute::<[u8; 64], [u64; 8]>(b0) };
                                                            unsafe { store64_gathered(dst, &c0) };
                                                            if mc_len > 56 {
                                                                let rem1 = mc_len - 56;
                                                                let c1 = unsafe { load_padded_64(mc_ptr.add(56), rem1) };
                                                                unsafe { store64_gathered(dst.add(64), &c1) };
                                                                if rem1 > 64 {
                                                                    let c2 = unsafe { load_padded_64(mc_ptr.add(120), rem1 - 64) };
                                                                    unsafe { store64_gathered(dst.add(128), &c2) };
                                                                }
                                                            }
                                                            rx_seqs[h_lane] = my_seq + 1;
                                                            dirty_mask |= 1u16 << h_lane;
                                                            cnt.rpcs_in += 1;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    freer.push(batch_w9[i] - data_off);
                                }

                                // R2 batched `prod_idx` flush: ONE `dmb oshst` + 1 x 64 B `PEM0 WC` per touched lane!
                                if dirty_mask != 0 && do_wc {
                                    unsafe { dmb_oshst() };
                                    let mut m = dirty_mask;
                                    while m != 0 {
                                        let l = m.trailing_zeros() as usize;
                                        m &= m - 1;
                                        unsafe { flush_prod_idx_m291(wc_ptr, l, rx_seqs[l] - 1) };
                                        cnt.prod_notifies += 1;
                                    }
                                }
                                freer.flush();
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                            }

                            if slow_hit {
                                cq.head = head;
                                cq.consume_slow_cqe(freer, rx_engine == RxEngine::S3dCompact);
                                freer.flush();
                            }
                        }

                        // =====================================================
                        // 2. DirectPush Zero-Writeback `SG2` TX Core
                        // =====================================================
                        WorkerRole::DirectTx(_) => {
                            if local_host_gen != 0 && !bar_ring_ptr.is_null() {
                                if let (Some(emit), Some(tinfo)) = (sg2_opt.as_mut(), txq_info_opt.as_ref()) {
                                    let subring_bytes = BAR4_TOTAL_RING_BYTES / n_bar4_lanes;
                                    let phys_slots = subring_bytes / bar4_stride;
                                    let ring_slots = effective_bar4_ring_slots(phys_slots, bar4_slots_cap);
                                    let ring_mask = ring_slots - 1;
                                    let tail_off = zc_lines * 64 - 8;
                                    let drain_budget = emit.max_batch();
                                    let mut sweep_drained = 0usize;
                                    let mut flushed_now = false;

                                    if tx_fanin == 1 {
                                        let b = bar4_lane_start;
                                        let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                        let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                        let mut bp = bar_pos[b];

                                        if !in_burst {
                                            let idx0 = ((bp - 1) as usize) & ring_mask;
                                            let off0 = idx0 * bar4_stride;
                                            let wt = unsafe { load_u64_nc_tx(ring_va.add(off0 + tail_off)) };
                                            if let Some(t) = decode_raw_tail(wt, bp) {
                                                let t_l0 = cntvct_inline();
                                                let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                let p_iova = ring_iova + (off0 as u64) + ((t.start_line as u64) << 6);
                                                emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                bp += 1;
                                                sweep_drained = 1;
                                                cnt.rpcs_out += 1;
                                                if consec_hits == 0 {
                                                    let (pkts, calls, drops) = emit.flush();
                                                    cnt.eth_tx_pkts += pkts;
                                                    cnt.lmt_steorl_calls += calls;
                                                    cnt.eth_tx_drops += drops;
                                                    flushed_now = calls > 0;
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
                                            let mut added = 0u64;
                                            while emit.pending() < drain_budget {
                                                let idx0 = ((bp - 1) as usize) & ring_mask;
                                                let off0 = idx0 * bar4_stride;
                                                let p0 = unsafe { ring_va.add(off0) };
                                                let iova0 = ring_iova + off0 as u64;
                                                let rem = drain_budget - emit.pending();
                                                if bar4_stride == 128 && idx0 + 8 <= ring_slots && rem >= 8 {
                                                    let ws = unsafe { load_8x_u64_stride128(p0.add(tail_off)) };
                                                    for j in 0..8usize {
                                                        if let Some(t) = decode_raw_tail(ws[j], bp) {
                                                            let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                            let p_iova = iova0 + ((j * 128) as u64) + ((t.start_line as u64) << 6);
                                                            emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                            bp += 1;
                                                            sweep_drained += 1;
                                                            added += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else if idx0 + 4 <= ring_slots && rem >= 4 {
                                                    let (w0, w1, w2, w3) = unsafe { load_4x_u64_stride(p0.add(tail_off), bar4_stride) };
                                                    let ws = [w0, w1, w2, w3];
                                                    for j in 0..4usize {
                                                        if let Some(t) = decode_raw_tail(ws[j], bp) {
                                                            let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                            let p_iova = iova0 + ((j * bar4_stride) as u64) + ((t.start_line as u64) << 6);
                                                            emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                            bp += 1;
                                                            sweep_drained += 1;
                                                            added += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else {
                                                    let wt = unsafe { load_u64_nc_tx(p0.add(tail_off)) };
                                                    if let Some(t) = decode_raw_tail(wt, bp) {
                                                        let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                        let p_iova = iova0 + ((t.start_line as u64) << 6);
                                                        emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                        bp += 1;
                                                        sweep_drained += 1;
                                                        added += 1;
                                                    } else {
                                                        hit_miss = true;
                                                    }
                                                }
                                                if hit_miss || emit.is_full() {
                                                    break;
                                                }
                                            }
                                            if added > 0 {
                                                cnt.rpcs_out += added;
                                            }
                                            if emit.pending() > 0 {
                                                let (pkts, calls, drops) = emit.flush();
                                                cnt.eth_tx_pkts += pkts;
                                                cnt.lmt_steorl_calls += calls;
                                                cnt.eth_tx_drops += drops;
                                                flushed_now = calls > 0;
                                            }
                                            if hit_miss {
                                                in_burst = false;
                                                consec_hits = 0;
                                            }
                                            cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                        }
                                        bar_pos[b] = bp;

                                        let tx_sub = bp - 1;
                                        if bidir_credit && !wc_ptr.is_null() {
                                            if flushed_now
                                                && credit_crossed_stride(tx_sub, last_bar4_credit_pushed[b], credit_stride)
                                                && credit_crossed_stride(tx_sub, last_fc_poll_bp[b], fc_poll_min_step)
                                            {
                                                last_fc_poll_bp[b] = tx_sub;
                                                let raw_u = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(tinfo) };
                                                let safe = fc_safe_bar4_cons_sg2(tx_sub, raw_u, tinfo.sqes_per_sqb_log2, last_bar4_credit_pushed[b]);
                                                if credit_crossed_stride(safe, last_bar4_credit_pushed[b], credit_stride) {
                                                    unsafe { push_bar4_cons_wc_m291(wc_ptr, b, safe) };
                                                    last_bar4_credit_pushed[b] = safe;
                                                    cnt.bar4_credit_pushes += 1;
                                                } else {
                                                    cnt.bar4_fc_defers += 1;
                                                }
                                            }
                                        }
                                    } else {
                                        // Multi-lane BAR4 fan-in (`tx_fanin > 1`, e.g. `H = 8 / 16` into `1–2` TX cores)
                                        let t_l0 = cntvct_inline();
                                        let mut cur_rr = bar4_rr;
                                        for _ in 0..tx_fanin {
                                            let b = cur_rr;
                                            cur_rr += 1;
                                            if cur_rr >= bar4_lane_start + tx_fanin {
                                                cur_rr = bar4_lane_start;
                                            }
                                            let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                            let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                            let mut bp = bar_pos[b];
                                            let lane_lim = (drain_budget - emit.pending()).min(16);
                                            if lane_lim == 0 {
                                                break;
                                            }
                                            let mut lane_got = 0usize;
                                            let mut hit_miss = false;
                                            if lane_prev_hits[b] == 0 {
                                                let idx0 = ((bp - 1) as usize) & ring_mask;
                                                let off0 = idx0 * bar4_stride;
                                                let wt = unsafe { load_u64_nc_tx(ring_va.add(off0 + tail_off)) };
                                                if let Some(t) = decode_raw_tail(wt, bp) {
                                                    let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                    let p_iova = ring_iova + (off0 as u64) + ((t.start_line as u64) << 6);
                                                    emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                    bp += 1;
                                                    lane_got = 1;
                                                } else {
                                                    hit_miss = true;
                                                }
                                            }
                                            while !hit_miss && lane_got < lane_lim {
                                                let idx0 = ((bp - 1) as usize) & ring_mask;
                                                let off0 = idx0 * bar4_stride;
                                                let p0 = unsafe { ring_va.add(off0) };
                                                let iova0 = ring_iova + off0 as u64;
                                                let rem = lane_lim - lane_got;
                                                if bar4_stride == 128 && idx0 + 8 <= ring_slots && rem >= 8 {
                                                    let ws = unsafe { load_8x_u64_stride128(p0.add(tail_off)) };
                                                    for j in 0..8usize {
                                                        if let Some(t) = decode_raw_tail(ws[j], bp) {
                                                            let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                            let p_iova = iova0 + ((j * 128) as u64) + ((t.start_line as u64) << 6);
                                                            emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                            bp += 1;
                                                            lane_got += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else if idx0 + 4 <= ring_slots && rem >= 4 {
                                                    let (w0, w1, w2, w3) = unsafe { load_4x_u64_stride(p0.add(tail_off), bar4_stride) };
                                                    let ws = [w0, w1, w2, w3];
                                                    for j in 0..4usize {
                                                        if let Some(t) = decode_raw_tail(ws[j], bp) {
                                                            let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                            let p_iova = iova0 + ((j * bar4_stride) as u64) + ((t.start_line as u64) << 6);
                                                            emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                            bp += 1;
                                                            lane_got += 1;
                                                        } else {
                                                            hit_miss = true;
                                                            break;
                                                        }
                                                    }
                                                } else {
                                                    let wt = unsafe { load_u64_nc_tx(p0.add(tail_off)) };
                                                    if let Some(t) = decode_raw_tail(wt, bp) {
                                                        let h_iova = hdr_base_iova + (((t.tid as usize * MAX_SZ_CLS + t.sz_cls as usize) << 6) as u64);
                                                        let p_iova = iova0 + ((t.start_line as u64) << 6);
                                                        emit.push_sg2(h_iova, RAW_HDR_LEN as u16, p_iova, t.pay_len);
                                                        bp += 1;
                                                        lane_got += 1;
                                                    } else {
                                                        hit_miss = true;
                                                    }
                                                }
                                            }
                                            lane_prev_hits[b] = if lane_got >= 2 && !hit_miss { 1 } else { 0 };
                                            if lane_got > 0 {
                                                bar_pos[b] = bp;
                                                sweep_drained += lane_got;
                                                cnt.rpcs_out += lane_got as u64;
                                            }
                                            if emit.is_full() {
                                                break;
                                            }
                                        }
                                        bar4_rr = cur_rr;
                                        if emit.pending() > 0 {
                                            let (pkts, calls, drops) = emit.flush();
                                            cnt.eth_tx_pkts += pkts;
                                            cnt.lmt_steorl_calls += calls;
                                            cnt.eth_tx_drops += drops;
                                            flushed_now = calls > 0;
                                        }
                                        if sweep_drained > 0 {
                                            cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                        }
                                        if flushed_now && bidir_credit && !wc_ptr.is_null() {
                                            let mut raw_u_opt: Option<u64> = None;
                                            for b in bar4_lane_start..(bar4_lane_start + tx_fanin) {
                                                let tx_sub = bar_pos[b] - 1;
                                                if credit_crossed_stride(tx_sub, last_bar4_credit_pushed[b], credit_stride)
                                                    && credit_crossed_stride(tx_sub, last_fc_poll_bp[b], fc_poll_min_step)
                                                {
                                                    last_fc_poll_bp[b] = tx_sub;
                                                    let raw_u = *raw_u_opt.get_or_insert_with(|| unsafe {
                                                        ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(tinfo)
                                                    });
                                                    let safe = fc_safe_bar4_cons_sg2(tx_sub, raw_u, tinfo.sqes_per_sqb_log2, last_bar4_credit_pushed[b]);
                                                    if credit_crossed_stride(safe, last_bar4_credit_pushed[b], credit_stride) {
                                                        unsafe { push_bar4_cons_wc_m291(wc_ptr, b, safe) };
                                                        last_bar4_credit_pushed[b] = safe;
                                                        cnt.bar4_credit_pushes += 1;
                                                    } else {
                                                        cnt.bar4_fc_defers += 1;
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    let now_b = cntvct_inline();
                                    if sweep_drained > 0 {
                                        cnt.bar4_busy_polls += 1;
                                        tx_idle_polls = 0;
                                        backoff.on_hit(now_b);
                                    } else {
                                        cnt.bar4_empty_polls += 1;
                                        tx_idle_polls = tx_idle_polls.saturating_add(1);
                                        if bidir_credit && !wc_ptr.is_null() && (tx_idle_polls & 0x1f) == 0 {
                                            let mut raw_u_opt: Option<u64> = None;
                                            let half_ring = (ring_slots as u64) / 2;
                                            for b in bar4_lane_start..(bar4_lane_start + tx_fanin) {
                                                let tx_sub = bar_pos[b] - 1;
                                                let pending = tx_sub.wrapping_sub(last_bar4_credit_pushed[b]);
                                                if pending >= credit_stride || pending >= half_ring {
                                                    let raw_u = *raw_u_opt.get_or_insert_with(|| unsafe {
                                                        ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(tinfo)
                                                    });
                                                    let safe = fc_safe_bar4_cons_sg2(tx_sub, raw_u, tinfo.sqes_per_sqb_log2, last_bar4_credit_pushed[b]);
                                                    let min_step = if pending >= half_ring { 1 } else { credit_stride };
                                                    if credit_crossed_stride(safe, last_bar4_credit_pushed[b], min_step) {
                                                        unsafe { push_bar4_cons_wc_m291(wc_ptr, b, safe) };
                                                        last_bar4_credit_pushed[b] = safe;
                                                        cnt.bar4_credit_pushes += 1;
                                                    }
                                                }
                                            }
                                        }
                                        backoff.on_empty(now_b);
                                    }
                                }
                            }
                        }

                        // =====================================================
                        // 3. Fair Apples-to-Apples `Stock DPDK (SDP)` Bridge
                        // =====================================================
                        WorkerRole::SdpBridge(c_id) => {
                            let eth_rq = inp.eth_rxq.as_mut().unwrap();
                            let eth_tq = inp.eth_txq.as_mut().unwrap();
                            let t_rx0 = cntvct_inline();
                            let n_eth = eth_rq.rx_cqe_direct_safe(&mut sdp_eth_rx, None, true, false, watchdog_interval);
                            if n_eth > 0 {
                                cnt.eth_rx_pkts += n_eth as u64;
                                let pkts = sdp_eth_rx.as_slice();
                                let n_pkts = pkts.len();
                                for p in 0..n_pkts.min(2) {
                                    unsafe { prfm_pldl1strm(pkts[p].data().as_ptr()) };
                                }
                                let spool = &sdp_tx_pools_ref[c_id];
                                let mut touched_sq: u16 = 0;
                                for i in 0..n_pkts {
                                    if i + 2 < n_pkts {
                                        unsafe { prfm_pldl1strm(pkts[i + 2].data().as_ptr()) };
                                    }
                                    let frame = pkts[i].data();
                                    if frame.len() < 60 || frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
                                        continue;
                                    }
                                    let dport = u16::from_be_bytes([frame[36], frame[37]]);
                                    if (dport == app_udp_port || dport == PROBE_UDP_PORT)
                                        && frame.len() >= 66
                                        && u64::from_le_bytes(frame[42..50].try_into().unwrap()) == PROBE_MAGIC
                                    {
                                        handle_probe_frame(frame, c_id, dport, probe_pool_ref, probe_txq_ref, &mut cnt);
                                        continue;
                                    }
                                    if dport != app_udp_port {
                                        continue;
                                    }
                                    let flen = SDP_HDR_LEN + sdp_pay_bytes;
                                    let tail_off = sdp_pay_bytes - 8;
                                    match app_arg {
                                        AppArg::Mica2 => {
                                            if frame.len() < 48 + 32 {
                                                cnt.bad_wire += 1;
                                                continue;
                                            }
                                            let pay = &frame[48..];
                                            let key_hash = u64::from_le_bytes(pay[8..16].try_into().unwrap());
                                            let sq = partition_id_for_hash(key_hash) % n_sdp_q;
                                            let w0 = u64::from_le_bytes(pay[0..8].try_into().unwrap());
                                            if let Some(mut m) = spool.alloc() {
                                                if let Some(buf) = m.append(flen as u16) {
                                                    let hdr = build_sdp_hdr(sdp_host_mac, sdp_card_mac, sq, sdp_pay_bytes);
                                                    buf[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                    let copy_n = pay.len().min(tail_off);
                                                    buf[SDP_HDR_LEN..SDP_HDR_LEN + copy_n].copy_from_slice(&pay[..copy_n]);
                                                    buf[SDP_HDR_LEN + tail_off..SDP_HDR_LEN + sdp_pay_bytes]
                                                        .copy_from_slice(&w0.to_le_bytes());
                                                    if sdp_tx_bursts[sq].push(m).is_err() {
                                                        let mut g = sdp_txqs_ref[sq].lock().unwrap();
                                                        flush_txq(&mut g, &mut sdp_tx_bursts[sq], &mut cnt.sdp_tx_drops);
                                                        if let Some(mut m2) = spool.alloc() {
                                                            if let Some(b2) = m2.append(flen as u16) {
                                                                b2[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                                b2[SDP_HDR_LEN..SDP_HDR_LEN + copy_n].copy_from_slice(&pay[..copy_n]);
                                                                b2[SDP_HDR_LEN + tail_off..SDP_HDR_LEN + sdp_pay_bytes]
                                                                    .copy_from_slice(&w0.to_le_bytes());
                                                                let _ = sdp_tx_bursts[sq].push(m2);
                                                            }
                                                        }
                                                    }
                                                    touched_sq |= 1u16 << sq;
                                                    cnt.rpcs_in += 1;
                                                }
                                            } else {
                                                cnt.sdp_tx_drops += 1;
                                            }
                                        }
                                        AppArg::Mc => {
                                            let mc_len = frame.len() - RAW_HDR_LEN;
                                            let tid = frame[11] & 0x0f;
                                            let sq = c_id % n_sdp_q;
                                            let meta_w = pack_mc_rx_meta(mc_len as u16, tid, 0);
                                            if 8 + mc_len > tail_off {
                                                cnt.bad_wire += 1;
                                                continue;
                                            }
                                            if let Some(mut m) = spool.alloc() {
                                                if let Some(buf) = m.append(flen as u16) {
                                                    let hdr = build_sdp_hdr(sdp_host_mac, sdp_card_mac, sq, sdp_pay_bytes);
                                                    buf[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                    buf[SDP_HDR_LEN..SDP_HDR_LEN + 8].copy_from_slice(&meta_w.to_le_bytes());
                                                    buf[SDP_HDR_LEN + 8..SDP_HDR_LEN + 8 + mc_len]
                                                        .copy_from_slice(&frame[RAW_HDR_LEN..]);
                                                    buf[SDP_HDR_LEN + tail_off..SDP_HDR_LEN + sdp_pay_bytes]
                                                        .copy_from_slice(&meta_w.to_le_bytes());
                                                    if sdp_tx_bursts[sq].push(m).is_err() {
                                                        let mut g = sdp_txqs_ref[sq].lock().unwrap();
                                                        flush_txq(&mut g, &mut sdp_tx_bursts[sq], &mut cnt.sdp_tx_drops);
                                                        if let Some(mut m2) = spool.alloc() {
                                                            if let Some(b2) = m2.append(flen as u16) {
                                                                b2[..SDP_HDR_LEN].copy_from_slice(&hdr);
                                                                b2[SDP_HDR_LEN..SDP_HDR_LEN + 8].copy_from_slice(&meta_w.to_le_bytes());
                                                                b2[SDP_HDR_LEN + 8..SDP_HDR_LEN + 8 + mc_len]
                                                                    .copy_from_slice(&frame[RAW_HDR_LEN..]);
                                                                b2[SDP_HDR_LEN + tail_off..SDP_HDR_LEN + sdp_pay_bytes]
                                                                    .copy_from_slice(&meta_w.to_le_bytes());
                                                                let _ = sdp_tx_bursts[sq].push(m2);
                                                            }
                                                        }
                                                    }
                                                    touched_sq |= 1u16 << sq;
                                                    cnt.rpcs_in += 1;
                                                }
                                            } else {
                                                cnt.sdp_tx_drops += 1;
                                            }
                                        }
                                    }
                                }
                                sdp_eth_rx.clear();
                                let mut m = touched_sq;
                                while m != 0 {
                                    let sq = m.trailing_zeros() as usize;
                                    m &= m - 1;
                                    let mut g = sdp_txqs_ref[sq].lock().unwrap();
                                    flush_txq(&mut g, &mut sdp_tx_bursts[sq], &mut cnt.sdp_tx_drops);
                                }
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                            }

                            // SDP RX -> 100GbE `eth0` TX
                            if let Some(sdp_rq) = inp.sdp_rxq.as_mut() {
                                let t_tx0 = cntvct_inline();
                                let n_sdp = sdp_rq.rx(&mut sdp_rx_b);
                                if n_sdp > 0 {
                                    let etx_pool = &sdp_eth_tx_pools_ref[c_id];
                                    let tail_off = sdp_pay_bytes - 8;
                                    sdp_rx_b.drain_into(|pkt| {
                                        let f = pkt.data();
                                        if f.len() < SDP_HDR_LEN + sdp_pay_bytes || f[12] != 0x08 || f[13] != 0x00 || f[23] != 17 {
                                            return;
                                        }
                                        sdp_host_mac.copy_from_slice(&f[6..12]);
                                        let pay = &f[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                        let w0 = u64::from_le_bytes(pay[0..8].try_into().unwrap());
                                        let wt = u64::from_le_bytes(pay[tail_off..sdp_pay_bytes].try_into().unwrap());
                                        if w0 == 0 || w0 != wt {
                                            cnt.bad_wire += 1;
                                            return;
                                        }
                                        let (tid, sz_cls, out_pay): (usize, usize, &[u8]) = match app_arg {
                                            AppArg::Mica2 => {
                                                let (rpc_seq, op) = unpack_seq_meta(w0);
                                                if rpc_seq == 0 || op != OP_NET {
                                                    cnt.bad_wire += 1;
                                                    return;
                                                }
                                                let w2 = u64::from_le_bytes(pay[16..24].try_into().unwrap());
                                                let out_vlen = ((w2 >> 24) & 0xff) as usize;
                                                let rep_len = 24 + out_vlen;
                                                let tid = ((rpc_seq >> 34) & 0xf) as usize;
                                                let cls = mica_sz_cls_for_pay_len(rep_len) as usize;
                                                (tid, cls, &pay[0..rep_len])
                                            }
                                            AppArg::Mc => {
                                                let mc_len = (w0 & 0xffff) as usize;
                                                let tid = ((w0 >> 16) & 0xf) as usize;
                                                if mc_len < 32 || 8 + mc_len > tail_off {
                                                    cnt.bad_wire += 1;
                                                    return;
                                                }
                                                let cls = mc_sz_cls_for_pay_len(mc_len) as usize;
                                                (tid, cls, &pay[8..8 + mc_len])
                                            }
                                        };
                                        let hdr_off = (tid * MAX_SZ_CLS + sz_cls) << 6;
                                        let hdr42 = unsafe {
                                            &*((hdr_base_ptr + hdr_off) as *const [u8; RAW_HDR_LEN])
                                        };
                                        if let Some(m) = alloc_raw_mbuf(etx_pool, hdr42, out_pay) {
                                            if sdp_eth_tx.push(m).is_err() {
                                                flush_txq(eth_tq, &mut sdp_eth_tx, &mut cnt.eth_tx_drops);
                                                if let Some(m2) = alloc_raw_mbuf(etx_pool, hdr42, out_pay) {
                                                    let _ = sdp_eth_tx.push(m2);
                                                }
                                            }
                                            cnt.eth_tx_pkts += 1;
                                            cnt.rpcs_out += 1;
                                        } else {
                                            cnt.eth_tx_drops += 1;
                                        }
                                    });
                                    if !sdp_eth_tx.is_empty() {
                                        flush_txq(eth_tq, &mut sdp_eth_tx, &mut cnt.eth_tx_drops);
                                    }
                                    cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_tx0);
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
