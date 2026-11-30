//! MRV-283 CN106 High-Speed Single-Core RX & Strictly In-Order Single-Flow Pipelined Bridge
//! (`mercury` <-> CN106 <-> `saturn`, Pure `64 B` Raw Ethernet Maglev L4 LB).
//!
//! Single-variable Occam's Razor RX ablation ladder (`--rx-engine` / `--rx-pipe` / `--compact-pool` / `--rx-pipe-workers`):
//!   - `s0-dpdk`         : Exact MRV-282 baseline (`cqe-direct-safe` + `rte_mbuf` + `eth_rx.clear()`, `B=32`)
//!   - `s1-raw-direct`   : Zero-`mbuf` raw CQE (`cq[0]/cq[9]` `ldar` + 2-word clear) + direct `NPA LMTST STEORL` (`B=32`)
//!   - `s2d-1line-direct`: Skip CQE Line 0 completely! Read & clear ONLY Line 1 (`cq[8..9]`), zero `LDADDA`, `wd=4096`
//!   - `s2l-1line-ldadda`: Amortized `LDADDA` (`available` up to `256+`), 1-line `ldp [cq,#64]`, ZERO CQE writes!
//!   - `+ --rx-pipe`     : Batch CQE scan (`1x dmb ishld`) + 4-stage pipeline (`+8` CQE / `+4` payload `prfm pldl1strm`)
//!                         + fused register-only `check_and_pack_raw60_words` (ZERO extra header loads)
//!   - `+ --compact-pool`: `4095 x 256 B` data room (`512 B` block = `2.0 MiB`, 1 hugepage, L2-resident, `mtu=96`)
//!   - `+ --rx-pipe-workers W` (`S4`): Strictly in-order single-flow (`RQ 0`): `1` CQE Dispatcher (`R0`) + `W`
//!                         Payload-Mover Workers (`R1..RW`) stamping exact `rx_seq` via dedicated `PEM0 WC` windows (`ooo == 0`!)

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv283_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::cell::UnsafeCell;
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
        Burst, Cn10kRxqInfo, Cn10kTxqInfo, CqePeekStats, Eal, EthStats, Mbuf, Mempool, Memzone,
        Port, PortStats, RxQueue, TxQueue,
    };
    use dpdk_sys as ffi;
    use mrv195::{
        BAR4_CELL_STRIDE_DEFAULT, BAR4_TOTAL_RING_BYTES, CTRL_BAR4_STRIDE, CTRL_CARD_ACK_GEN,
        CTRL_CARD_CORES, CTRL_CARD_TX_CORES, CTRL_HOST_READY_GEN, CTRL_RX_ZONE_IOVA,
        ETH_MBUF_BUF_SIZE, MAX_DRAIN, RX_ZONE_BYTES,
    };
    use mrv279::cn106::{cntvct_inline, dsb_st_inline, steorl_inline};
    use mrv279::zc::{
        CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, fc_safe_credit, vec4_steor_args,
    };
    use mrv282::cn106_raw::{
        load_4x_u32_stride128, load_8x_u32_stride128, load_u32_nc, store_vec4_60_const,
    };
    use mrv282::{
        MAGLEV_VIP_IP, MAGLEV_VIP_MAC, MAX_RAW_LANES, OP_NET, OP_PROBE, RAW_PKT_BYTES,
        pack_raw_rx_cell, probe_cookie, rx_ring_offset_64, unpack_raw_meta,
    };
    use mrv283::cn106_rx::{
        NpaLmtFreer, clear_cqe_w0_w9, clear_cqe_w8_w9, dmb_ishld, dmb_oshst, ldar_u64,
        ldadda_cq_status, load_cqe_w8_w9, load64_4x_ldp, prfm_pldl1keep, prfm_pldl1strm,
        write_cq_door,
    };
    use mrv283::{
        MRV283_CARD_SYNC_ADDR, check_and_pack_raw60_words, cqe_line1_is_raw60_ok,
    };
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT, SLOT_BYTES};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::rt::lock_all_memory;

    const ETH_RX_DESC: u16 = 2048;
    const ETH_TX_DESC_VEC4: u16 = 2048;
    const RX_POOL_MBUFS_DEFAULT: u32 = 8191;
    const RX_POOL_MBUFS_COMPACT: u32 = 4095;
    const COMPACT_DATA_ROOM: u16 = 256; // 128 headroom + 128 data -> 512 B total NPA block!
    const COMPACT_MTU: u16 = 96;        // 96 + 26 = 122 <= 128 -> NEVER triggers MULTI_SEGS!
    const MAX_RAW_BATCH: usize = 128;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Direct,
        RxOnly,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxEngine {
        S0Dpdk,
        S1RawDirect,
        S2d1lineDirect,
        S2l1lineLdadda,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Bar4Mode {
        Wb,
        Nc,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,
        #[arg(long, value_enum, default_value_t = RxEngine::S0Dpdk)]
        rx_engine: RxEngine,
        /// Enable deep 4-stage software pipeline (`+8` CQE / `+4` payload `prfm pldl1strm` + fused check/pack).
        #[arg(long)]
        rx_pipe: bool,
        /// Use compact L2-resident RX NPA pool (`4095 x 512 B = 2.0 MiB`, 1 hugepage, `mtu=96`).
        #[arg(long)]
        compact_pool: bool,
        /// Max RX batch size per CQE poll / `cq_door` / `NPA LMTST` flush (`1..=128`).
        #[arg(long, default_value_t = 64)]
        rx_batch: usize,
        /// Enable `S4` strictly in-order single-flow RX pipeline: 1 CQE Dispatcher + `W` Payload Workers (`0` = off, `2..=3` = on).
        #[arg(long, default_value_t = 0)]
        rx_pipe_workers: usize,
        /// In `--mode rx-only`, also perform `PEM0 WC` stores into connected Host `rx_zone` (sink test).
        #[arg(long)]
        wc_sink: bool,
        #[arg(long, default_value_t = 4096)]
        watchdog_interval: u64,
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        #[arg(long)]
        no_wc: bool,
        #[arg(long, value_enum, default_value_t = Bar4Mode::Nc)]
        bar4_mode: Bar4Mode,
        #[arg(long, default_value_t = 64)]
        dyn_max: usize,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_nc_dev: String,
        /// Number of dedicated RX cores (when `--rx-pipe-workers == 0`).
        #[arg(long, default_value_t = 1)]
        split_rx: usize,
        #[arg(long, default_value_t = 2000)]
        bar4_backoff_ns: u64,
        #[arg(long)]
        adaptive_backoff: bool,
        #[arg(long, default_value_t = 0)]
        host_pf: u8,
        #[arg(long, default_value_t = 1)]
        host_vf: u16,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        control: String,
        #[arg(long, default_value = MRV283_CARD_SYNC_ADDR)]
        sync: String,
        #[arg(long)]
        restore: bool,
    }

    // -------------------------------------------------------------------------
    // Lock-Free Single-Flow `1 Disp -> W Workers` 128 B Cache-Line Batched Ring
    // -------------------------------------------------------------------------
    const HANDOFF_RING_SLOTS: usize = 256;
    const HANDOFF_RING_MASK: usize = HANDOFF_RING_SLOTS - 1;
    const HANDOFF_BATCH_MAX: usize = 13; // 3 metadata u64s + 13 ptrs = 16 u64s = 128 B exact!

    #[repr(C, align(128))]
    struct HandoffBatch {
        ready_gen: AtomicU64,
        base_rx_seq: u64,
        count: u64,
        ptrs: [u64; HANDOFF_BATCH_MAX],
    }

    const _: () = assert!(size_of::<HandoffBatch>() == 128 && align_of::<HandoffBatch>() == 128);

    #[repr(C, align(128))]
    struct PaddedAtomicU64(AtomicU64);

    struct HandoffRing {
        slots: Box<[UnsafeCell<HandoffBatch>]>,
        prod_gen: PaddedAtomicU64,
        cons_gen: PaddedAtomicU64,
    }

    unsafe impl Sync for HandoffRing {}

    impl HandoffRing {
        fn new() -> Self {
            let mut v = Vec::with_capacity(HANDOFF_RING_SLOTS);
            for _ in 0..HANDOFF_RING_SLOTS {
                v.push(UnsafeCell::new(HandoffBatch {
                    ready_gen: AtomicU64::new(0),
                    base_rx_seq: 0,
                    count: 0,
                    ptrs: [0u64; HANDOFF_BATCH_MAX],
                }));
            }
            Self {
                slots: v.into_boxed_slice(),
                prod_gen: PaddedAtomicU64(AtomicU64::new(0)),
                cons_gen: PaddedAtomicU64(AtomicU64::new(0)),
            }
        }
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
    // Rate-Adaptive Backoff + Ultra-Lean `tail60 + vec4` TX Emitter (from MRV-282)
    // -------------------------------------------------------------------------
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
            let l2_len = RAW_PKT_BYTES as u64;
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
    // Raw CN106 NIX0 CQE State (owned per RX core or S4 Dispatcher)
    // -------------------------------------------------------------------------
    struct RawCqState {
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
        pub ldadda_calls: u64,
        pub cq_door_calls: u64,
        pub slow_cqes: u64,
        pub wd_ldadda: u64,
        pub fatal_err: u64,
    }

    impl RawCqState {
        fn from_info(info: Cn10kRxqInfo) -> Self {
            Self {
                desc: info.desc as usize,
                cq_door: info.cq_door as *mut u64,
                cq_status: info.cq_status as *mut u64,
                wdata: info.wdata,
                qmask: info.qmask,
                head: info.head,
                available: info.available,
                data_off: info.data_off as u64,
                pkts_since_wd: 0,
                last_wd_tsc: cntvct_inline(),
                ldadda_calls: 0,
                cq_door_calls: 0,
                slow_cqes: 0,
                wd_ldadda: 0,
                fatal_err: 0,
            }
        }
        #[inline(always)]
        fn refresh_ldadda(&mut self) -> u32 {
            let reg = unsafe { ldadda_cq_status(self.cq_status, self.wdata) };
            self.ldadda_calls += 1;
            if (reg & ((1u64 << 63) | (1u64 << 46))) != 0 {
                self.fatal_err += 1;
                return 0;
            }
            let tail = (reg & 0xfffff) as u32;
            let hw_head = ((reg >> 20) & 0xfffff) as u32;
            let avail = if tail < hw_head {
                tail.wrapping_sub(hw_head).wrapping_add(self.qmask + 1)
            } else {
                tail - hw_head
            };
            self.available = avail;
            avail
        }

        /// Handle a single non-fast-path CQE at `self.head` safely (multi-seg or error or non-60B).
        /// Frees any valid segment pointers into `freer`, zeroes 128 B if `clear_slot`, rings `cq_door(+1)`.
        fn consume_slow_cqe(&mut self, freer: &mut NpaLmtFreer, clear_slot: bool) {
            self.slow_cqes += 1;
            let cq = (self.desc + ((self.head as usize) << 7)) as *mut u64;
            let w0 = unsafe { ldar_u64(cq) };
            let ctype = w0 >> 60;
            let w8 = unsafe { ldar_u64(cq.add(8)) };
            let w9 = unsafe { ldar_u64(cq.add(9)) };
            let segs = ((w8 >> 48) & 0x3) as usize;
            if ctype == 1 && segs > 0 && w9 != 0 {
                freer.push(w9 - self.data_off);
                // Free any additional segments in w10..w11 (up to 3 segs in first SG subdesc)
                for s in 1..segs.min(3) {
                    let seg_ptr = unsafe { ldar_u64(cq.add(9 + s)) };
                    if seg_ptr != 0 {
                        // Later segments skip `sizeof(rte_mbuf) = 128` (headroom = 0)
                        freer.push(seg_ptr - 128);
                    }
                }
            }
            if clear_slot {
                for w in 0..16 {
                    unsafe { cq.add(w).write_volatile(0) };
                }
                unsafe { dmb_oshst() };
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
    // Per-Core Counters & Coordinator
    // -------------------------------------------------------------------------
    #[derive(Clone, Default)]
    struct CoreSnapshot {
        eth_rx_pkts: u64,
        eth_tx_pkts: u64,
        rpcs_in: u64,
        rpcs_out: u64,
        bad_wire: u64,
        eth_tx_drops: u64,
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
            self.eth_tx_drops += o.eth_tx_drops;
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
        cmd_word: AtomicU64,
        done_cnt: AtomicU64,
        detach_rx_done: AtomicU64,
        host_gen: AtomicU64,
        host_retarget_done: AtomicU64,
        host_rx_iova: AtomicU64,
        bar4_stride: AtomicU64,
        host_rx_lanes: AtomicU64,
        host_bar4_lanes: AtomicU64,
        wc_ptrs: [AtomicUsize; 8],
        // S4 Dispatcher -> Worker pause coordination on RESET/STATS/DETACH
        disp_paused_gen: AtomicU64,
        pipe_data_off: AtomicU64,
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
                host_rx_iova: AtomicU64::new(0),
                bar4_stride: AtomicU64::new(BAR4_CELL_STRIDE_DEFAULT as u64),
                host_rx_lanes: AtomicU64::new(1),
                host_bar4_lanes: AtomicU64::new(n_tx as u64),
                wc_ptrs: std::array::from_fn(|_| AtomicUsize::new(0)),
                disp_paused_gen: AtomicU64::new(0),
                pipe_data_off: AtomicU64::new(256),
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
                    || k.contains("pause")
                    || k.contains("rx_octs")
                    || k.contains("tx_octs")
                    || k.contains("rx_ucast")
                    || k.contains("tx_ucast")
                {
                    parts.push(format!("\"{}\":{}", k.replace('"', ""), v));
                }
            }
        }
        parts.join(",")
    }

    #[allow(clippy::too_many_arguments)]
    fn format_stats(
        mode: Mode,
        rx_engine: RxEngine,
        rx_pipe: bool,
        compact_pool: bool,
        rx_batch: usize,
        rx_pipe_workers: usize,
        wc_sink: bool,
        bar4_mode: Bar4Mode,
        dyn_max: usize,
        n_cores: usize,
        n_rx_q: usize,
        n_rx_cores: usize,
        n_tx: usize,
        n_wc: usize,
        n_rx_lanes: usize,
        n_bar4_lanes: usize,
        bar4_backoff_ns: u64,
        tsc_hz: f64,
        rx_pool_avail_start: u64,
        rx_pool_avail_now: u64,
        tot: &CoreSnapshot,
        per_core: &[CoreSnapshot],
        est: &EthStats,
        exs: &str,
    ) -> String {
        let wall_s = if tsc_hz > 0.0 { (tot.wall_tsc as f64) / tsc_hz } else { 0.0 };
        let avg_lmt_batch = if tot.lmt_steorl_calls > 0 {
            (tot.eth_tx_pkts as f64) / (tot.lmt_steorl_calls as f64)
        } else {
            0.0
        };
        let avg_rx_batch = if tot.rx_cq_door_calls > 0 {
            (tot.eth_rx_pkts as f64) / (tot.rx_cq_door_calls as f64)
        } else if tot.cqe.peek_hit > 0 {
            (tot.cqe.pkts_popped as f64) / (tot.cqe.peek_hit as f64)
        } else {
            0.0
        };
        let avg_npa_batch = if tot.npa_steorl_calls > 0 {
            (tot.npa_freed_ptrs as f64) / (tot.npa_steorl_calls as f64)
        } else {
            0.0
        };
        let rx_busy_pct_avg = if tot.wall_tsc > 0 && n_rx_cores > 0 {
            100.0 * (tot.rx_busy_tsc as f64) / ((tot.wall_tsc as f64) * (n_rx_cores as f64))
        } else {
            0.0
        };
        let tx_busy_pct_avg = if tot.wall_tsc > 0 && n_tx > 0 {
            100.0 * (tot.tx_busy_tsc as f64) / ((tot.wall_tsc as f64) * (n_tx as f64))
        } else {
            0.0
        };
        let per_core_in: Vec<String> = per_core.iter().map(|s| s.rpcs_in.to_string()).collect();
        let per_core_out: Vec<String> = per_core.iter().map(|s| s.rpcs_out.to_string()).collect();
        let per_core_rx_pct: Vec<String> = per_core
            .iter()
            .map(|s| {
                if s.wall_tsc > 0 {
                    format!("{:.2}", 100.0 * (s.rx_busy_tsc as f64) / (s.wall_tsc as f64))
                } else {
                    "0.00".to_string()
                }
            })
            .collect();
        let per_core_tx_pct: Vec<String> = per_core
            .iter()
            .map(|s| {
                if s.wall_tsc > 0 {
                    format!("{:.2}", 100.0 * (s.tx_busy_tsc as f64) / (s.wall_tsc as f64))
                } else {
                    "0.00".to_string()
                }
            })
            .collect();

        format!(
            "{{\"mode\":\"{:?}\",\"rx_engine\":\"{:?}\",\"rx_pipe\":{},\"compact_pool\":{},\
             \"rx_batch\":{},\"rx_pipe_workers\":{},\"wc_sink\":{},\"bar4_mode\":\"{:?}\",\
             \"dyn_max\":{},\"n_cores\":{},\"n_rx_q\":{},\"n_rx_cores\":{},\"n_tx\":{},\"wc_windows\":{},\
             \"n_rx_lanes\":{},\"n_bar4_lanes\":{},\"wall_s\":{:.6},\
             \"rx_busy_pct_avg\":{:.2},\"tx_busy_pct_avg\":{:.2},\"bar4_backoff_ns\":{},\"fc_gate_stalls\":{},\
             \"eth_rx_pkts\":{},\"eth_tx_pkts\":{},\"rpcs_in\":{},\"rpcs_out\":{},\
             \"bar4_empty_polls\":{},\"bar4_busy_polls\":{},\"lmt_steorl_calls\":{},\"avg_lmt_batch\":{:.2},\
             \"npa_steorl_calls\":{},\"npa_freed_ptrs\":{},\"avg_npa_batch\":{:.2},\
             \"rx_cq_door_calls\":{},\"avg_rx_batch\":{:.2},\"rx_ldadda_calls\":{},\"rx_slow_cqes\":{},\"rx_fatal_err\":{},\
             \"rx_pool_avail_start\":{},\"rx_pool_avail_now\":{},\"rx_pool_leaked\":{},\
             \"per_core_in\":[{}],\"per_core_out\":[{}],\
             \"per_core_rx_busy_pct\":[{}],\"per_core_tx_busy_pct\":[{}],\
             \"bad_wire\":{},\"eth_tx_drops\":{},\"probes\":{},\
             \"cqe_peek_empty\":{},\"cqe_peek_hit\":{},\"cqe_ldadda\":{},\"cqe_pkts\":{},\
             \"eth_ipackets\":{},\"eth_opackets\":{},\"eth_ibytes\":{},\"eth_obytes\":{},\
             \"eth_imissed\":{},\"eth_ierrors\":{},\"eth_oerrors\":{},\"eth_rx_nombuf\":{},\
             \"eth_xstats\":{{{}}}}}",
            mode, rx_engine, rx_pipe, compact_pool,
            rx_batch, rx_pipe_workers, wc_sink, bar4_mode,
            dyn_max, n_cores, n_rx_q, n_rx_cores, n_tx, n_wc,
            n_rx_lanes, n_bar4_lanes, wall_s,
            rx_busy_pct_avg, tx_busy_pct_avg, bar4_backoff_ns, tot.fc_gate_stalls,
            tot.eth_rx_pkts, tot.eth_tx_pkts, tot.rpcs_in, tot.rpcs_out,
            tot.bar4_empty_polls, tot.bar4_busy_polls, tot.lmt_steorl_calls, avg_lmt_batch,
            tot.npa_steorl_calls, tot.npa_freed_ptrs, avg_npa_batch,
            tot.rx_cq_door_calls, avg_rx_batch, tot.rx_ldadda_calls, tot.rx_slow_cqes, tot.rx_fatal_err,
            rx_pool_avail_start, rx_pool_avail_now,
            rx_pool_avail_start.saturating_sub(rx_pool_avail_now),
            per_core_in.join(","), per_core_out.join(","),
            per_core_rx_pct.join(","), per_core_tx_pct.join(","),
            tot.bad_wire, tot.eth_tx_drops, tot.probes,
            tot.cqe.peek_empty, tot.cqe.peek_hit, tot.cqe.ldadda_calls, tot.cqe.pkts_popped,
            est.ipackets, est.opackets, est.ibytes, est.obytes,
            est.imissed, est.ierrors, est.oerrors, est.rx_nombuf,
            exs
        )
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

    #[cold]
    fn handle_slow_payload<'p, 'e>(
        frame: &[u8; RAW_PKT_BYTES],
        rx_lane: usize,
        probe_pool: &Mempool<'e>,
        probe_txq: &Mutex<TxQueue<'p, 'e>>,
        cnt: &mut CoreSnapshot,
    ) {
        if frame[12] != 0x08 || frame[13] != 0x00 || frame[23] != 17 {
            return;
        }
        let op = frame[49];
        if op == OP_PROBE {
            let meta = u64::from_le_bytes(frame[42..50].try_into().unwrap());
            let (rpc_seq, _) = unpack_raw_meta(meta);
            let cookie = u64::from_le_bytes(frame[52..60].try_into().unwrap());
            if rpc_seq != 0 && cookie == probe_cookie(rpc_seq) {
                cnt.probes += 1;
                let mut rep = *frame;
                rep[0..6].copy_from_slice(&[0x02, 0x4d, 0x47, 0xff, 0xff, 0xff]);
                rep[52..56].copy_from_slice(&(rx_lane as u32).to_le_bytes());
                if let Some(m) = alloc_raw60_mbuf(probe_pool, &rep) {
                    let mut guard = probe_txq.lock().unwrap();
                    let mut pb = Burst::<MAX_DRAIN>::new();
                    let _ = pb.push(m);
                    flush_txq(&mut guard, &mut pb, &mut cnt.eth_tx_drops);
                    cnt.eth_tx_pkts += 1;
                }
            }
        } else if op == OP_NET {
            cnt.bad_wire += 1;
        }
    }

    #[derive(Clone, Copy)]
    enum WorkerRole {
        Rx(usize),
        PipeDisp,
        PipeWorker(usize),
        Tx(usize),
    }

    struct WorkerInput<'e, 'p> {
        role: WorkerRole,
        eth_rxq: Option<RxQueue<'e, 'p>>,
        eth_txq: Option<TxQueue<'e, 'p>>,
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
        let rx_pipe_workers = args.rx_pipe_workers;
        let rx_batch = args.rx_batch.clamp(1, MAX_RAW_BATCH);

        let (n_rx_q, n_rx_cores, n_tx) = if args.mode == Mode::RxOnly {
            if rx_pipe_workers > 0 {
                let nr_c = 1 + rx_pipe_workers;
                if nr_c != n_cores {
                    return Err(format!("rx-only pipe requires {} lcores, got {n_cores}", nr_c).into());
                }
                (1, nr_c, 0)
            } else {
                (n_cores, n_cores, 0)
            }
        } else if rx_pipe_workers > 0 {
            if !(2..=4).contains(&rx_pipe_workers) {
                return Err("--rx-pipe-workers must be in 2..=4".into());
            }
            let nr_c = 1 + rx_pipe_workers;
            if nr_c >= n_cores {
                return Err(format!("need > {nr_c} lcores for pipe + TX, got {n_cores}").into());
            }
            let nt = n_cores - nr_c;
            if !matches!(nt, 1 | 2 | 4) {
                return Err(format!("n_tx must be 1/2/4, got {nt}").into());
            }
            (1, nr_c, nt)
        } else {
            let nr = args.split_rx;
            if nr >= n_cores {
                return Err(format!("--split-rx {nr} must be < n_cores {n_cores}").into());
            }
            let nt = n_cores - nr;
            if !matches!(nr, 1 | 2 | 4 | 8 | 16) || !matches!(nt, 1 | 2 | 4) {
                return Err(format!("invalid split: {nr} RX + {nt} TX").into());
            }
            (nr, nr, nt)
        };

        let tsc_hz = eal.tsc_hz() as f64;
        let tad_pmu = Arc::new(TadPmu::open()?);

        // 1. Physical 100GbE `eth0` with private per-RX-queue NPA Mempools!
        let eth_id = Port::by_name(&eal, &args.eth_dev)?;
        let eth_sock = Port::socket_of(&eal, eth_id);
        let rx_pool_cnt = if args.compact_pool { RX_POOL_MBUFS_COMPACT } else { RX_POOL_MBUFS_DEFAULT };
        let rx_data_room = if args.compact_pool { COMPACT_DATA_ROOM } else { ETH_MBUF_BUF_SIZE };
        let rx_cache_sz = if args.rx_engine == RxEngine::S0Dpdk { 256 } else { 0 };
        let port_mtu = if args.compact_pool { COMPACT_MTU } else { 1500 };

        let mut eth_rx_pools: Vec<Mempool<'_>> = Vec::with_capacity(n_rx_q);
        for q in 0..n_rx_q {
            let mp = Mempool::new_with_cache(
                &eal,
                &format!("m283_rxp_{q}"),
                rx_pool_cnt,
                rx_cache_sz,
                rx_data_room,
                eth_sock,
            )?;
            eth_rx_pools.push(mp);
        }
        let probe_pool = Mempool::new_with_buf_size(&eal, "m283_probe_p", 2047, ETH_MBUF_BUF_SIZE, eth_sock)?;

        // Always configure at least 1 TXQ (+1 probe TXQ) so we can read verified `lmt_base` via `txq.cn10k_info()`.
        let eth_tx_q = (n_tx + 1) as u16;
        let tx_offloads = unsafe { ffi::dpdk_sys_tx_offload_mbuf_fast_free() };
        let rx_pool_refs: Vec<&Mempool<'_>> = eth_rx_pools.iter().collect();
        let mut eth_port = Port::start_with_opts_rss_asym_per_queue_ex(
            &eal,
            eth_id,
            &rx_pool_refs,
            eth_tx_q,
            ETH_RX_DESC,
            ETH_TX_DESC_VEC4,
            Some(port_mtu),
            n_rx_q > 1,
            tx_offloads,
            true,
            Some(100_000),
        )?;
        eth_port.promiscuous()?;
        let card_mac = eth_port.mac();

        let rx_pool_auras: Vec<u64> = eth_rx_pools.iter().map(|mp| mp.pool_id()).collect();
        let rx_pool_avail_start: u64 = eth_rx_pools.iter().map(|mp| mp.avail_count() as u64).sum();
        let shared = Arc::new(Shared::new(n_cores, n_tx));
        {
            let sh = Arc::clone(&shared);
            ctrlc::set_handler(move || sh.quit.store(true, Ordering::Relaxed))?;
        }

        // 2. BAR4 + PEM0 WC windows (claimed whenever Direct OR RxOnly+wc_sink)
        let need_host = args.mode == Mode::Direct || args.wc_sink;
        let bar4_mz: Option<Memzone<'_>>;
        let _bar4_win: Option<Bar4Window>;
        let _bar4_nc: Option<testbed::bar4_nc::Bar4NcMapping>;
        let mut all_wc_wins: Vec<OutboundWindow> = Vec::new();
        let n_wc = if need_host {
            if rx_pipe_workers > 0 { rx_pipe_workers.min(8) } else { n_rx_q.min(8) }
        } else {
            0
        };

        if need_host {
            let mz = Memzone::reserve_contiguous(&eal, "m283_bar4", SLOT_BYTES, eth_sock, SLOT_BYTES as u32)?;
            unsafe {
                std::ptr::write_bytes(mz.as_ptr(), 0, SLOT_BYTES);
                mz.as_ptr().add(READY_OFFSET).cast::<u64>().write_volatile(READY);
                mz.as_ptr().add(NONCE_OFFSET).cast::<u64>().write_volatile(0);
                mz.as_ptr().add(CTRL_CARD_CORES).cast::<u64>().write_volatile(n_rx_q as u64);
                mz.as_ptr().add(CTRL_CARD_TX_CORES).cast::<u64>().write_volatile(n_tx.max(1) as u64);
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
                eprintln!("mrv283_card: BAR4 ring mapped MT_NORMAL_NC (par={:#018x})", nc.par_el1);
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

        let sync_listener = TcpListener::bind(&args.sync)?;
        sync_listener.set_nonblocking(true)?;
        let lease_listener = if need_host {
            Some(TcpListener::bind(&args.control)?)
        } else {
            None
        };

        let (eth_stats, mut eth_rxqs, mut eth_txqs) = eth_port.split_rx_tx_queues();
        let _ = eth_stats.stats_reset();
        let _ = eth_stats.xstats_reset();

        // Extract verified process-global CN106 hardware `lmt_base` from probe TXQ!
        let probe_txq_raw = eth_txqs.pop().unwrap();
        let global_lmt_base = probe_txq_raw
            .cn10k_info()
            .expect("cn10k_info on probe TXQ")
            .lmt_base;
        assert!(global_lmt_base != 0, "global_lmt_base must be non-zero");
        let shared_probe_txq = Mutex::new(probe_txq_raw);

        // Build S4 handoff rings if `--rx-pipe-workers > 0`
        let handoff_rings: Vec<HandoffRing> = (0..rx_pipe_workers).map(|_| HandoffRing::new()).collect();

        // Assign WorkerInput per EAL lcore
        let mut inputs: Vec<WorkerInput<'_, '_>> = Vec::with_capacity(n_cores);
        let mut rx_it = eth_rxqs.drain(..);
        let mut tx_it = eth_txqs.drain(..);
        if rx_pipe_workers > 0 {
            inputs.push(WorkerInput {
                role: WorkerRole::PipeDisp,
                eth_rxq: Some(rx_it.next().unwrap()),
                eth_txq: None,
                wc_wins: std::mem::take(&mut all_wc_wins),
            });
            for w in 0..rx_pipe_workers {
                inputs.push(WorkerInput {
                    role: WorkerRole::PipeWorker(w),
                    eth_rxq: None,
                    eth_txq: None,
                    wc_wins: Vec::new(),
                });
            }
            for t in 0..n_tx {
                inputs.push(WorkerInput {
                    role: WorkerRole::Tx(t),
                    eth_rxq: None,
                    eth_txq: Some(tx_it.next().unwrap()),
                    wc_wins: Vec::new(),
                });
            }
        } else {
            for r in 0..n_rx_q {
                inputs.push(WorkerInput {
                    role: WorkerRole::Rx(r),
                    eth_rxq: Some(rx_it.next().unwrap()),
                    eth_txq: None,
                    wc_wins: if r == 0 { std::mem::take(&mut all_wc_wins) } else { Vec::new() },
                });
            }
            for t in 0..n_tx {
                inputs.push(WorkerInput {
                    role: WorkerRole::Tx(t),
                    eth_rxq: None,
                    eth_txq: Some(tx_it.next().unwrap()),
                    wc_wins: Vec::new(),
                });
            }
        }

        let mode = args.mode;
        let rx_engine = args.rx_engine;
        let rx_pipe = args.rx_pipe;
        let compact_pool = args.compact_pool;
        let wc_sink = args.wc_sink;
        let bar4_mode = args.bar4_mode;
        let use_bar4_nc = bar4_mode == Bar4Mode::Nc;
        let dyn_max = args.dyn_max.clamp(1, 64);
        let bar4_backoff_ns = args.bar4_backoff_ns;
        let adaptive_backoff = args.adaptive_backoff;
        let watchdog_interval = args.watchdog_interval;
        let use_wc = !args.no_wc;

        let eth_rx_pools_ref = &eth_rx_pools;
        let rx_pool_auras_ref = &rx_pool_auras;
        let handoff_ref = &handoff_rings;
        let probe_pool_ref = &probe_pool;
        let probe_txq_ref = &shared_probe_txq;
        let sh_ref = &shared;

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
                                            let avail_now: u64 =
                                                eth_rx_pools_ref.iter().map(|mp| mp.avail_count() as u64).sum();
                                            format_stats(
                                                mode,
                                                rx_engine,
                                                rx_pipe,
                                                compact_pool,
                                                rx_batch,
                                                rx_pipe_workers,
                                                wc_sink,
                                                bar4_mode,
                                                dyn_max,
                                                n_cores,
                                                n_rx_q,
                                                n_rx_cores,
                                                n_tx,
                                                n_wc,
                                                sh_srv.host_rx_lanes.load(Ordering::Acquire) as usize,
                                                sh_srv.host_bar4_lanes.load(Ordering::Acquire) as usize,
                                                bar4_backoff_ns,
                                                tsc_hz,
                                                rx_pool_avail_start,
                                                avail_now,
                                                &tot,
                                                &per_core,
                                                &est,
                                                &exs,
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
                "MRV283_CARD ready mode={:?} rx_engine={:?} rx_pipe={} compact_pool={} rx_batch={} rx_pipe_workers={} wc_sink={} n_cores={} n_rx_q={} n_rx_cores={} n_tx={} wc_windows={} lmt_base={:#x} aura0={:#x} pool_avail={} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} tsc_hz={:.0}",
                mode, rx_engine, rx_pipe, compact_pool, rx_batch, rx_pipe_workers, wc_sink,
                n_cores, n_rx_q, n_rx_cores, n_tx, n_wc, global_lmt_base, rx_pool_auras[0], rx_pool_avail_start,
                card_mac[0], card_mac[1], card_mac[2], card_mac[3], card_mac[4], card_mac[5], tsc_hz
            );
            let _ = std::io::stdout().flush();

            eal.on_each_lcore(inputs, move |core_idx, mut inp| {
                let lcore_id = Eal::current_lcore_id();
                let mut eth_rx = Burst::<MAX_DRAIN>::new();

                // Initialize raw CQ state & direct NPA LMT freer for RX / PipeDisp / PipeWorker roles
                let mut raw_cq = if let Some(rq) = inp.eth_rxq.as_mut() {
                    // Sync & scrub CQ ring ONCE at startup while wire is quiet (NEVER during live traffic!).
                    let _ = rq.cn10k_cqe_direct_sync();
                    if rx_engine == RxEngine::S0Dpdk {
                        None
                    } else {
                        let cq = rq.cn10k_info().map(RawCqState::from_info);
                        if let Some(c) = &cq {
                            if matches!(inp.role, WorkerRole::PipeDisp) {
                                sh_ref.pipe_data_off.store(c.data_off, Ordering::Release);
                            }
                        }
                        cq
                    }
                } else {
                    None
                };
                let my_aura = match inp.role {
                    WorkerRole::Rx(r) => rx_pool_auras_ref[r],
                    WorkerRole::PipeDisp | WorkerRole::PipeWorker(_) => rx_pool_auras_ref[0],
                    WorkerRole::Tx(_) => 0,
                };
                let mut npa_freer = if my_aura != 0 && rx_engine != RxEngine::S0Dpdk {
                    Some(NpaLmtFreer::new(my_aura, global_lmt_base, lcore_id))
                } else {
                    None
                };

                let mut vec4_opt = if let Some(txq) = inp.eth_txq.as_ref() {
                    let info = txq.cn10k_info().expect("cn10k_info on TXQ");
                    Some(RawVec4Emitter::new(info, lcore_id, dyn_max))
                } else {
                    None
                };
                let eff_backoff_ns = if n_tx > 1 { bar4_backoff_ns } else { 0 };
                let mut backoff = RawAdaptiveBackoff::new(eff_backoff_ns, adaptive_backoff, tsc_hz);

                let mut cnt = CoreSnapshot::default();
                let mut handled_cmd_gen: u64 = 0;
                let mut local_host_gen: u64 = 0;
                let mut wc_ptr: *mut u8 = std::ptr::null_mut();

                let (rx_lane, tx_lane) = match inp.role {
                    WorkerRole::Rx(r) => (r, 0),
                    WorkerRole::PipeDisp | WorkerRole::PipeWorker(_) => (0, 0),
                    WorkerRole::Tx(t) => (0, t),
                };
                let mut n_bar4_lanes: usize = n_tx.max(1);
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

                // S4 Dispatcher / Worker state
                let mut disp_next_seq: u64 = 1;
                let mut disp_rr: usize = 0;
                let mut disp_prod_gens = [0u64; 4];
                let mut worker_cons_gen: u64 = 0;
                let mut pipe_data_off: u64 = sh_ref.pipe_data_off.load(Ordering::Acquire);

                let mut in_burst = false;
                let mut consec_hits: u32 = 0;
                let mut reset_tsc: u64 = cntvct_inline();
                let bar_base_ptr = bar4_ptr_usize as *mut u8;
                let bar_ring_ptr = bar4_ring_ptr_usize as *mut u8;
                let wd_timeout_ticks: u64 = (tsc_hz * 500e-6) as u64; // 500 us empty-poll watchdog

                // Scratch buffers for pipelined raw RX (stack-hot, zero heap alloc)
                let mut batch_w9 = [0u64; MAX_RAW_BATCH];
                let mut disp_ptrs = [0u64; HANDOFF_BATCH_MAX];

                let mut iter: u64 = 0;
                while !sh_ref.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);

                    // ---------------------------------------------------------
                    // Control commands (`RESET` / `STATS` / `DETACH`) & Host Handshake
                    // ---------------------------------------------------------
                    if (iter & 0x3ff) == 0 {
                        let word = sh_ref.cmd_word.load(Ordering::Acquire);
                        let g = word >> 4;
                        if g > handled_cmd_gen {
                            let cmd = word & 0xf;
                            if let Some(v) = vec4_opt.as_mut() {
                                v.fence_inflight();
                            }
                            // For S4: Dispatcher pauses first, Workers drain all pending HandoffBatches!
                            if matches!(inp.role, WorkerRole::PipeDisp) {
                                sh_ref.disp_paused_gen.store(g, Ordering::Release);
                            } else if let WorkerRole::PipeWorker(w) = inp.role {
                                let t_w = Instant::now();
                                while sh_ref.disp_paused_gen.load(Ordering::Acquire) < g {
                                    if t_w.elapsed() > Duration::from_secs(2) {
                                        break;
                                    }
                                    std::hint::spin_loop();
                                }
                                // Drain any remaining batches already queued by R0 for worker `w`
                                let ring = &handoff_ref[w];
                                let target_prod = ring.prod_gen.0.load(Ordering::Acquire);
                                if let Some(freer) = npa_freer.as_mut() {
                                    while worker_cons_gen < target_prod {
                                        let slot_idx = (worker_cons_gen as usize) & HANDOFF_RING_MASK;
                                        let b = unsafe { &*ring.slots[slot_idx].get() };
                                        while b.ready_gen.load(Ordering::Acquire) != worker_cons_gen + 1 {
                                            std::hint::spin_loop();
                                        }
                                        let n_p = b.count as usize;
                                        for i in 0..n_p {
                                            let p = b.ptrs[i];
                                            if mode == Mode::Direct || wc_sink {
                                                if local_host_gen != 0 && !wc_ptr.is_null() {
                                                    let words = unsafe { load64_4x_ldp(p as *const u8) };
                                                    let my_rx = b.base_rx_seq + (i as u64);
                                                    if let Some(cell) = check_and_pack_raw60_words(words, my_rx) {
                                                        let dst = unsafe { wc_ptr.add(rx_ring_offset_64(0, my_rx)) };
                                                        unsafe { store64_gathered(dst, &cell) };
                                                        cnt.rpcs_in += 1;
                                                    } else {
                                                        let frame = unsafe { &*(p as *const [u8; RAW_PKT_BYTES]) };
                                                        handle_slow_payload(frame, 0, probe_pool_ref, probe_txq_ref, &mut cnt);
                                                    }
                                                }
                                            }
                                            freer.push(p - pipe_data_off);
                                        }
                                        worker_cons_gen += 1;
                                        ring.cons_gen.0.store(worker_cons_gen, Ordering::Release);
                                    }
                                }
                            }

                            if let Some(freer) = npa_freer.as_mut() {
                                freer.fence_inflight();
                                cnt.npa_steorl_calls = freer.steorl_calls;
                                cnt.npa_freed_ptrs = freer.freed_ptrs;
                            }
                            if let (Some(rq), Some(cq)) = (inp.eth_rxq.as_mut(), raw_cq.as_mut()) {
                                rq.cn10k_set_head_avail(cq.head, cq.available);
                                cnt.rx_cq_door_calls = cq.cq_door_calls;
                                cnt.rx_ldadda_calls = cq.ldadda_calls;
                                cnt.rx_slow_cqes = cq.slow_cqes;
                                cnt.rx_fatal_err = cq.fatal_err;
                            }

                            if cmd == 1 {
                                cnt = CoreSnapshot::default();
                                in_burst = false;
                                consec_hits = 0;
                                lane_prev_hits = [0u8; MAX_RAW_LANES];
                                reset_tsc = cntvct_inline();
                                if let Some(v) = vec4_opt.as_mut() {
                                    v.fc_gate_stalls = 0;
                                }
                                if let Some(f) = npa_freer.as_mut() {
                                    f.steorl_calls = 0;
                                    f.freed_ptrs = 0;
                                }
                                if let Some(cq) = raw_cq.as_mut() {
                                    cq.cq_door_calls = 0;
                                    cq.ldadda_calls = 0;
                                    cq.slow_cqes = 0;
                                    cq.fatal_err = 0;
                                }
                            } else if cmd == 2 {
                                cnt.wall_tsc = cntvct_inline().saturating_sub(reset_tsc);
                                sh_ref.per_core_snap.lock().unwrap()[core_idx] = cnt.clone();
                            } else if cmd == 3 {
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
                                            eprintln!("MRV283_CARD win.detach failed: {e}");
                                        }
                                    }
                                }
                            }
                            handled_cmd_gen = g;
                            sh_ref.done_cnt.fetch_add(1, Ordering::Release);
                        }

                        if need_host && !bar_base_ptr.is_null() {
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
                                                eprintln!("MRV283_CARD wc_win[{w}] retarget failed: {e}");
                                                sh_ref.wc_ptrs[w].store(0, Ordering::Release);
                                            }
                                        }
                                    }
                                    unsafe { std::arch::asm!("dsb sy; isb", options(nostack, preserves_flags)) };
                                    sh_ref.host_rx_iova.store(iova, Ordering::Release);
                                    let eff_stride = match stride {
                                        64 | 128 | 256 | 512 => stride,
                                        _ => BAR4_CELL_STRIDE_DEFAULT as u64,
                                    };
                                    sh_ref.bar4_stride.store(eff_stride, Ordering::Release);
                                    let eff_rx_l = if matches!(h_rx_l as usize, 1 | 2 | 4 | 8 | 16)
                                        && (h_rx_l as usize) >= n_rx_q
                                        && ((h_rx_l as usize) % n_rx_q == 0)
                                    {
                                        h_rx_l
                                    } else {
                                        n_rx_q as u64
                                    };
                                    let eff_b4_l = if n_tx > 0
                                        && matches!(h_b4_l as usize, 1 | 2 | 4 | 8 | 16)
                                        && (h_b4_l as usize) >= n_tx
                                        && ((h_b4_l as usize) % n_tx == 0)
                                    {
                                        h_b4_l
                                    } else {
                                        n_tx.max(1) as u64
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
                                rx_fanout = (n_rx_lanes / n_rx_q).max(1);
                                rx_lane_start = rx_lane * rx_fanout;
                                rx_lane_end = rx_lane_start + rx_fanout;
                                rx_rr = rx_lane_start;
                                tx_fanin = if n_tx > 0 { (n_bar4_lanes / n_tx).max(1) } else { 1 };
                                bar4_lane_start = tx_lane * tx_fanin;
                                bar4_rr = bar4_lane_start;
                                rx_seqs = [1u64; MAX_RAW_LANES];
                                bar_pos = [1u64; MAX_RAW_LANES];
                                lane_prev_hits = [0u8; MAX_RAW_LANES];
                                disp_next_seq = 1;
                                pipe_data_off = sh_ref.pipe_data_off.load(Ordering::Acquire);
                                in_burst = false;
                                consec_hits = 0;
                                wc_ptr = match inp.role {
                                    WorkerRole::Rx(r) if n_wc > 0 => {
                                        sh_ref.wc_ptrs[r % n_wc].load(Ordering::Acquire) as *mut u8
                                    }
                                    WorkerRole::PipeWorker(w) if n_wc > 0 => {
                                        sh_ref.wc_ptrs[w % n_wc].load(Ordering::Acquire) as *mut u8
                                    }
                                    _ => std::ptr::null_mut(),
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

                    // ---------------------------------------------------------
                    // ROLE EXECUTION
                    // ---------------------------------------------------------
                    match inp.role {
                        // =====================================================
                        // ROLE A: Dedicated RX Core (`S0`, `S1`, `S2d`, `S2l`, `S3d`, `S3l`)
                        // =====================================================
                        WorkerRole::Rx(_) => {
                            match rx_engine {
                                // ---------- S0: Exact MRV-282 DPDK Baseline ----------
                                RxEngine::S0Dpdk => {
                                    let rq = inp.eth_rxq.as_mut().unwrap();
                                    let t_rx0 = cntvct_inline();
                                    let n_eth = rq.rx_cqe_direct_safe(
                                        &mut eth_rx,
                                        Some(&mut cnt.cqe),
                                        true,
                                        false,
                                        watchdog_interval,
                                    );
                                    if n_eth > 0 {
                                        cnt.eth_rx_pkts += n_eth as u64;
                                        let pkts = eth_rx.as_slice();
                                        let n_pkts = pkts.len();
                                        for p in 0..n_pkts.min(2) {
                                            unsafe { prfm_pldl1keep(pkts[p].data().as_ptr()) };
                                        }
                                        for i in 0..n_pkts {
                                            if i + 2 < n_pkts {
                                                unsafe { prfm_pldl1keep(pkts[i + 2].data().as_ptr()) };
                                            }
                                            let frame = pkts[i].data();
                                            if frame.len() == RAW_PKT_BYTES
                                                && frame[12] == 0x08
                                                && frame[13] == 0x00
                                                && frame[23] == 17
                                            {
                                                let op = frame[49];
                                                if op == OP_NET {
                                                    if frame[0..6] == MAGLEV_VIP_MAC
                                                        && frame[30..34] == MAGLEV_VIP_IP
                                                    {
                                                        cnt.rpcs_in += 1;
                                                        let pkt60: &[u8; RAW_PKT_BYTES] =
                                                            frame.try_into().unwrap();
                                                        if (mode == Mode::Direct || wc_sink)
                                                            && local_host_gen != 0
                                                            && !wc_ptr.is_null()
                                                        {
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
                                                            let dst = unsafe {
                                                                wc_ptr.add(rx_ring_offset_64(h_lane, my_rx))
                                                            };
                                                            unsafe { store64_gathered(dst, &cell) };
                                                        } else {
                                                            // Pure RX-only sink: still read & touch payload
                                                            let cell = pack_raw_rx_cell(pkt60, cnt.rpcs_in);
                                                            std::hint::black_box(cell[7]);
                                                        }
                                                    } else {
                                                        cnt.bad_wire += 1;
                                                    }
                                                } else if op == OP_PROBE {
                                                    let f60: &[u8; RAW_PKT_BYTES] = frame.try_into().unwrap();
                                                    handle_slow_payload(
                                                        f60,
                                                        rx_lane,
                                                        probe_pool_ref,
                                                        probe_txq_ref,
                                                        &mut cnt,
                                                    );
                                                }
                                            }
                                        }
                                        eth_rx.clear();
                                        cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                                    }
                                }

                                // ---------- S1: Raw Zero-`mbuf` Direct (`cq[0]+cq[9]` `ldar`, 2w clear, NPA LMTST) ----------
                                RxEngine::S1RawDirect => {
                                    let cq = raw_cq.as_mut().unwrap();
                                    let freer = npa_freer.as_mut().unwrap();
                                    let desc = cq.desc;
                                    let qmask = cq.qmask;
                                    let data_off = cq.data_off;
                                    let mut head = cq.head;
                                    let mut n = 0usize;
                                    let mut t_rx0 = 0u64;
                                    let lim = rx_batch.min(MAX_RAW_BATCH);

                                    while n < lim {
                                        let cqe = (desc + ((head as usize) << 7)) as *mut u64;
                                        let w0 = unsafe { ldar_u64(cqe) };
                                        let ctype = w0 >> 60;
                                        if ctype == 0 {
                                            break;
                                        }
                                        if n == 0 {
                                            t_rx0 = cntvct_inline();
                                        }
                                        let w9 = unsafe { ldar_u64(cqe.add(9)) };
                                        let w8 = unsafe { cqe.add(8).read_volatile() };
                                        if ctype == 1 && cqe_line1_is_raw60_ok(w8, w9) {
                                            batch_w9[n] = w9;
                                            unsafe { clear_cqe_w0_w9(cqe as *mut u8) };
                                            head = (head + 1) & qmask;
                                            n += 1;
                                        } else {
                                            if n > 0 {
                                                break;
                                            }
                                            cq.head = head;
                                            cq.consume_slow_cqe(freer, true);
                                            head = cq.head;
                                            break;
                                        }
                                    }

                                    if n > 0 {
                                        unsafe { dmb_oshst() };
                                        cq.head = head;
                                        unsafe { write_cq_door(cq.cq_door, cq.wdata, n as u32) };
                                        cq.cq_door_calls += 1;
                                        cnt.eth_rx_pkts += n as u64;

                                        for p in 0..n.min(2) {
                                            unsafe { prfm_pldl1keep(batch_w9[p] as *const u8) };
                                        }
                                        let do_wc = (mode == Mode::Direct || wc_sink)
                                            && local_host_gen != 0
                                            && !wc_ptr.is_null();
                                        for i in 0..n {
                                            if i + 2 < n {
                                                unsafe { prfm_pldl1keep(batch_w9[i + 2] as *const u8) };
                                            }
                                            let ptr = batch_w9[i];
                                            let frame = unsafe { &*(ptr as *const [u8; RAW_PKT_BYTES]) };
                                            if frame[12] == 0x08 && frame[13] == 0x00 && frame[23] == 17 && frame[49] == OP_NET {
                                                if frame[0..6] == MAGLEV_VIP_MAC && frame[30..34] == MAGLEV_VIP_IP {
                                                    cnt.rpcs_in += 1;
                                                    if do_wc {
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
                                                        let cell = pack_raw_rx_cell(frame, my_rx);
                                                        let dst = unsafe { wc_ptr.add(rx_ring_offset_64(h_lane, my_rx)) };
                                                        unsafe { store64_gathered(dst, &cell) };
                                                    } else {
                                                        let cell = pack_raw_rx_cell(frame, cnt.rpcs_in);
                                                        std::hint::black_box(cell[7]);
                                                    }
                                                } else {
                                                    cnt.bad_wire += 1;
                                                }
                                            } else {
                                                handle_slow_payload(frame, rx_lane, probe_pool_ref, probe_txq_ref, &mut cnt);
                                            }
                                            freer.push(ptr - data_off);
                                        }
                                        freer.flush();
                                        cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                                    }
                                }

                                // ---------- S2d / S3d: 1-Line CQE Direct (`Line 1` `cq[8..9]` ONLY, ZERO Line 0 touch!) ----------
                                RxEngine::S2d1lineDirect => {
                                    let cq = raw_cq.as_mut().unwrap();
                                    let freer = npa_freer.as_mut().unwrap();
                                    let desc = cq.desc;
                                    let qmask = cq.qmask;
                                    let data_off = cq.data_off;
                                    let mut head = cq.head;
                                    let lim = rx_batch.min(MAX_RAW_BATCH);

                                    // Fast 1-line check on first slot
                                    let cqe0 = (desc + ((head as usize) << 7)) as *mut u8;
                                    let w9_0 = unsafe { ldar_u64(cqe0.add(72) as *const u64) };
                                    if w9_0 != 0 {
                                        let t_rx0 = cntvct_inline();
                                        let mut n = 0usize;
                                        if rx_pipe {
                                            // S3d: Scan consecutive ready Line-1 CQEs with plain `ldp` + `+8` CQE L1 prefetch,
                                            // then ONE `dmb ishld` for the whole batch!
                                            while n < lim {
                                                let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                                unsafe { prfm_pldl1strm(pf_cqe.add(64)) };
                                                let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                                let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                                if w9 == 0 {
                                                    break;
                                                }
                                                if cqe_line1_is_raw60_ok(w8, w9) {
                                                    batch_w9[n] = w9;
                                                    unsafe { clear_cqe_w8_w9(cqe) };
                                                    head = (head + 1) & qmask;
                                                    n += 1;
                                                } else {
                                                    if n > 0 {
                                                        break;
                                                    }
                                                    cq.head = head;
                                                    cq.consume_slow_cqe(freer, true);
                                                    head = cq.head;
                                                    break;
                                                }
                                            }
                                            if n > 0 {
                                                // Order payload loads after CQE reads AND CQE clears before cq_door
                                                unsafe {
                                                    dmb_ishld();
                                                    dmb_oshst();
                                                }
                                            }
                                        } else {
                                            // S2d (unpipelined single-variable step): `ldar` per CQE, Line 1 only
                                            while n < lim {
                                                let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                                let w9 = if n == 0 {
                                                    w9_0
                                                } else {
                                                    unsafe { ldar_u64(cqe.add(72) as *const u64) }
                                                };
                                                if w9 == 0 {
                                                    break;
                                                }
                                                let w8 = unsafe { (cqe.add(64) as *const u64).read_volatile() };
                                                if cqe_line1_is_raw60_ok(w8, w9) {
                                                    batch_w9[n] = w9;
                                                    unsafe { clear_cqe_w8_w9(cqe) };
                                                    head = (head + 1) & qmask;
                                                    n += 1;
                                                } else {
                                                    if n > 0 {
                                                        break;
                                                    }
                                                    cq.head = head;
                                                    cq.consume_slow_cqe(freer, true);
                                                    head = cq.head;
                                                    break;
                                                }
                                            }
                                            if n > 0 {
                                                unsafe { dmb_oshst() };
                                            }
                                        }

                                        if n > 0 {
                                            cq.head = head;
                                            unsafe { write_cq_door(cq.cq_door, cq.wdata, n as u32) };
                                            cq.cq_door_calls += 1;
                                            cq.pkts_since_wd += n as u64;
                                            cnt.eth_rx_pkts += n as u64;

                                            let do_wc = (mode == Mode::Direct || wc_sink)
                                                && local_host_gen != 0
                                                && !wc_ptr.is_null();
                                            let pf_dist = if rx_pipe { 4 } else { 2 };
                                            for p in 0..n.min(pf_dist) {
                                                if rx_pipe {
                                                    unsafe { prfm_pldl1strm(batch_w9[p] as *const u8) };
                                                } else {
                                                    unsafe { prfm_pldl1keep(batch_w9[p] as *const u8) };
                                                }
                                            }
                                            for i in 0..n {
                                                if i + pf_dist < n {
                                                    if rx_pipe {
                                                        unsafe { prfm_pldl1strm(batch_w9[i + pf_dist] as *const u8) };
                                                    } else {
                                                        unsafe { prfm_pldl1keep(batch_w9[i + pf_dist] as *const u8) };
                                                    }
                                                }
                                                let ptr = batch_w9[i];
                                                if rx_pipe {
                                                    let words = unsafe { load64_4x_ldp(ptr as *const u8) };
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
                                                    if let Some(cell) = check_and_pack_raw60_words(words, my_rx) {
                                                        cnt.rpcs_in += 1;
                                                        if do_wc {
                                                            rx_seqs[h_lane] = my_rx + 1;
                                                            let dst = unsafe { wc_ptr.add(rx_ring_offset_64(h_lane, my_rx)) };
                                                            unsafe { store64_gathered(dst, &cell) };
                                                        } else {
                                                            std::hint::black_box(cell[7]);
                                                        }
                                                    } else {
                                                        let frame = unsafe { &*(ptr as *const [u8; RAW_PKT_BYTES]) };
                                                        handle_slow_payload(frame, rx_lane, probe_pool_ref, probe_txq_ref, &mut cnt);
                                                    }
                                                } else {
                                                    let frame = unsafe { &*(ptr as *const [u8; RAW_PKT_BYTES]) };
                                                    if frame[12] == 0x08 && frame[13] == 0x00 && frame[23] == 17 && frame[49] == OP_NET {
                                                        if frame[0..6] == MAGLEV_VIP_MAC && frame[30..34] == MAGLEV_VIP_IP {
                                                            cnt.rpcs_in += 1;
                                                            if do_wc {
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
                                                                let cell = pack_raw_rx_cell(frame, my_rx);
                                                                let dst = unsafe { wc_ptr.add(rx_ring_offset_64(h_lane, my_rx)) };
                                                                unsafe { store64_gathered(dst, &cell) };
                                                            } else {
                                                                let cell = pack_raw_rx_cell(frame, cnt.rpcs_in);
                                                                std::hint::black_box(cell[7]);
                                                            }
                                                        } else {
                                                            cnt.bad_wire += 1;
                                                        }
                                                    } else {
                                                        handle_slow_payload(frame, rx_lane, probe_pool_ref, probe_txq_ref, &mut cnt);
                                                    }
                                                }
                                                freer.push(ptr - data_off);
                                            }
                                            freer.flush();
                                            cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                                        }
                                    } else if watchdog_interval > 0
                                        && (cq.pkts_since_wd >= watchdog_interval
                                            || ((iter & 0xfff) == 0
                                                && cntvct_inline().wrapping_sub(cq.last_wd_tsc) >= wd_timeout_ticks))
                                    {
                                        // Bounded MRV-170 safety watchdog (catches 0-seg error CQE or head desync)
                                        cq.pkts_since_wd = 0;
                                        cq.last_wd_tsc = cntvct_inline();
                                        cq.wd_ldadda += 1;
                                        let avail = cq.refresh_ldadda();
                                        if avail > 0 {
                                            let w9_re = unsafe { ldar_u64(cqe0.add(72) as *const u64) };
                                            if w9_re == 0 {
                                                cq.consume_slow_cqe(freer, true);
                                                freer.flush();
                                            }
                                        }
                                    }
                                }

                                // ---------- S2l / S3l: 1-Line CQE + Amortized `LDADDA` + ZERO CQE WRITES!! ----------
                                RxEngine::S2l1lineLdadda => {
                                    let cq = raw_cq.as_mut().unwrap();
                                    let freer = npa_freer.as_mut().unwrap();
                                    let desc = cq.desc;
                                    let qmask = cq.qmask;
                                    let data_off = cq.data_off;
                                    let lim = rx_batch.min(MAX_RAW_BATCH);

                                    if cq.available == 0 {
                                        if cq.refresh_ldadda() == 0 {
                                            continue;
                                        }
                                    }
                                    let t_rx0 = cntvct_inline();
                                    let todo = (cq.available as usize).min(lim);
                                    let mut head = cq.head;
                                    let mut n = 0usize;

                                    if rx_pipe {
                                        // S3l: FUSED 1-PASS PIPELINE!
                                        // Zero staging array bounce when `todo >= 4`:
                                        //   - `+8` CQE Line-1 prefetch (`prfm pldl1strm [cq+64]`)
                                        //   - `+4` Payload prefetch (`prfm pldl1strm [w9]`)
                                        //   - `4 x ldp` + register-only check/pack + `4 x stp` `PEM0 WC` + `1 x str` LMT free!
                                        //   - ZERO CQE writes, ZERO `dmb oshst`, ZERO `ldar`!
                                        let do_wc = (mode == Mode::Direct || wc_sink)
                                            && local_host_gen != 0
                                            && !wc_ptr.is_null();
                                        // Prime first up-to-4 payloads into `batch_w9[0..prime]`
                                        let prime = todo.min(4);
                                        let mut slow_hit = false;
                                        for k in 0..prime {
                                            let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                            unsafe { prfm_pldl1strm(pf_cqe.add(64)) };
                                            let cqe = (desc + ((head as usize) << 7)) as *const u8;
                                            let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                            if cqe_line1_is_raw60_ok(w8, w9) {
                                                unsafe { prfm_pldl1strm(w9 as *const u8) };
                                                batch_w9[k] = w9;
                                                head = (head + 1) & qmask;
                                                n += 1;
                                            } else {
                                                slow_hit = true;
                                                break;
                                            }
                                        }

                                        let mut proc_idx = 0usize;
                                        if !slow_hit {
                                            while n < todo {
                                                // Stage A+B: read next CQE Line 1 & prefetch its payload +4 ahead
                                                let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                                unsafe { prfm_pldl1strm(pf_cqe.add(64)) };
                                                let cqe = (desc + ((head as usize) << 7)) as *const u8;
                                                let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                                if !cqe_line1_is_raw60_ok(w8, w9) {
                                                    slow_hit = true;
                                                    break;
                                                }
                                                unsafe { prfm_pldl1strm(w9 as *const u8) };

                                                // Stage C: process the packet prefetched 4 iterations ago!
                                                let p = batch_w9[proc_idx & 3];
                                                batch_w9[proc_idx & 3] = w9;
                                                proc_idx += 1;
                                                head = (head + 1) & qmask;
                                                n += 1;

                                                let words = unsafe { load64_4x_ldp(p as *const u8) };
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
                                                if let Some(cell) = check_and_pack_raw60_words(words, my_rx) {
                                                    cnt.rpcs_in += 1;
                                                    if do_wc {
                                                        rx_seqs[h_lane] = my_rx + 1;
                                                        let dst = unsafe { wc_ptr.add(rx_ring_offset_64(h_lane, my_rx)) };
                                                        unsafe { store64_gathered(dst, &cell) };
                                                    } else {
                                                        std::hint::black_box(cell[7]);
                                                    }
                                                } else {
                                                    let frame = unsafe { &*(p as *const [u8; RAW_PKT_BYTES]) };
                                                    handle_slow_payload(frame, rx_lane, probe_pool_ref, probe_txq_ref, &mut cnt);
                                                }
                                                freer.push(p - data_off);
                                            }
                                        }

                                        // Drain remaining primed packets in `batch_w9`
                                        while proc_idx < n {
                                            let p = batch_w9[proc_idx & 3];
                                            proc_idx += 1;
                                            let words = unsafe { load64_4x_ldp(p as *const u8) };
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
                                            if let Some(cell) = check_and_pack_raw60_words(words, my_rx) {
                                                cnt.rpcs_in += 1;
                                                if do_wc {
                                                    rx_seqs[h_lane] = my_rx + 1;
                                                    let dst = unsafe { wc_ptr.add(rx_ring_offset_64(h_lane, my_rx)) };
                                                    unsafe { store64_gathered(dst, &cell) };
                                                } else {
                                                    std::hint::black_box(cell[7]);
                                                }
                                            } else {
                                                let frame = unsafe { &*(p as *const [u8; RAW_PKT_BYTES]) };
                                                handle_slow_payload(frame, rx_lane, probe_pool_ref, probe_txq_ref, &mut cnt);
                                            }
                                            freer.push(p - data_off);
                                        }

                                        if n > 0 {
                                            cq.head = head;
                                            cq.available -= n as u32;
                                            // NOTE: ZERO CQE writes! Only ring cq_door + flush NPA LMTST!
                                            unsafe { write_cq_door(cq.cq_door, cq.wdata, n as u32) };
                                            cq.cq_door_calls += 1;
                                            cnt.eth_rx_pkts += n as u64;
                                            freer.flush();
                                        }
                                        if slow_hit {
                                            cq.head = head;
                                            cq.consume_slow_cqe(freer, false);
                                            freer.flush();
                                        }
                                    } else {
                                        // S2l (unpipelined single-variable step): plain 1-line `ldp [cq,#64]`, ZERO CQE writes
                                        let mut slow_hit = false;
                                        while n < todo {
                                            let cqe = (desc + ((head as usize) << 7)) as *const u8;
                                            let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                            if cqe_line1_is_raw60_ok(w8, w9) {
                                                batch_w9[n] = w9;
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

                                            for p in 0..n.min(2) {
                                                unsafe { prfm_pldl1keep(batch_w9[p] as *const u8) };
                                            }
                                            let do_wc = (mode == Mode::Direct || wc_sink)
                                                && local_host_gen != 0
                                                && !wc_ptr.is_null();
                                            for i in 0..n {
                                                if i + 2 < n {
                                                    unsafe { prfm_pldl1keep(batch_w9[i + 2] as *const u8) };
                                                }
                                                let ptr = batch_w9[i];
                                                let frame = unsafe { &*(ptr as *const [u8; RAW_PKT_BYTES]) };
                                                if frame[12] == 0x08 && frame[13] == 0x00 && frame[23] == 17 && frame[49] == OP_NET {
                                                    if frame[0..6] == MAGLEV_VIP_MAC && frame[30..34] == MAGLEV_VIP_IP {
                                                        cnt.rpcs_in += 1;
                                                        if do_wc {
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
                                                            let cell = pack_raw_rx_cell(frame, my_rx);
                                                            let dst = unsafe { wc_ptr.add(rx_ring_offset_64(h_lane, my_rx)) };
                                                            unsafe { store64_gathered(dst, &cell) };
                                                        } else {
                                                            let cell = pack_raw_rx_cell(frame, cnt.rpcs_in);
                                                            std::hint::black_box(cell[7]);
                                                        }
                                                    } else {
                                                        cnt.bad_wire += 1;
                                                    }
                                                } else {
                                                    handle_slow_payload(frame, rx_lane, probe_pool_ref, probe_txq_ref, &mut cnt);
                                                }
                                                freer.push(ptr - data_off);
                                            }
                                            freer.flush();
                                        }
                                        if slow_hit {
                                            cq.head = head;
                                            cq.consume_slow_cqe(freer, false);
                                            freer.flush();
                                        }
                                    }
                                    cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                                }
                            }
                        }

                        // =====================================================
                        // ROLE B: `S4` Single-Flow CQE Dispatcher (`R0`)
                        // Polls ONLY `RQ 0` CQE Line 1 (ZERO payload read, ZERO WC write!),
                        // assigns monotonic `rx_seq`, hands 128 B batches to `W` Workers!
                        // =====================================================
                        WorkerRole::PipeDisp => {
                            let cq = raw_cq.as_mut().unwrap();
                            let freer = npa_freer.as_mut().unwrap();
                            let desc = cq.desc;
                            let qmask = cq.qmask;
                            let n_w = handoff_ref.len();
                            let use_direct = rx_engine == RxEngine::S2d1lineDirect;

                            let mut head = cq.head;
                            let mut n = 0usize;
                            let mut slow_hit = false;
                            let t_rx0: u64;

                            if use_direct {
                                let cqe0 = (desc + ((head as usize) << 7)) as *mut u8;
                                let w9_0 = unsafe { ldar_u64(cqe0.add(72) as *const u64) };
                                if w9_0 == 0 {
                                    continue;
                                }
                                t_rx0 = cntvct_inline();
                                while n < HANDOFF_BATCH_MAX {
                                    let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                    unsafe { prfm_pldl1strm(pf_cqe.add(64)) };
                                    let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                    let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                    if w9 == 0 {
                                        break;
                                    }
                                    if cqe_line1_is_raw60_ok(w8, w9) {
                                        disp_ptrs[n] = w9;
                                        unsafe { clear_cqe_w8_w9(cqe) };
                                        head = (head + 1) & qmask;
                                        n += 1;
                                    } else {
                                        slow_hit = true;
                                        break;
                                    }
                                }
                                if n > 0 {
                                    unsafe {
                                        dmb_ishld();
                                        dmb_oshst();
                                    }
                                }
                            } else {
                                if cq.available == 0 {
                                    if cq.refresh_ldadda() == 0 {
                                        continue;
                                    }
                                }
                                t_rx0 = cntvct_inline();
                                let todo = (cq.available as usize).min(HANDOFF_BATCH_MAX);
                                while n < todo {
                                    let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                    unsafe { prfm_pldl1strm(pf_cqe.add(64)) };
                                    let cqe = (desc + ((head as usize) << 7)) as *const u8;
                                    let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                    if cqe_line1_is_raw60_ok(w8, w9) {
                                        disp_ptrs[n] = w9;
                                        head = (head + 1) & qmask;
                                        n += 1;
                                    } else {
                                        slow_hit = true;
                                        break;
                                    }
                                }
                            }

                            if n > 0 {
                                cq.head = head;
                                if !use_direct {
                                    cq.available -= n as u32;
                                }
                                unsafe { write_cq_door(cq.cq_door, cq.wdata, n as u32) };
                                cq.cq_door_calls += 1;
                                cnt.eth_rx_pkts += n as u64;

                                // Hand off 128 B batch strictly in order to next Worker `disp_rr`!
                                let w = disp_rr;
                                disp_rr += 1;
                                if disp_rr >= n_w {
                                    disp_rr = 0;
                                }
                                let ring = &handoff_ref[w];
                                let pgen = disp_prod_gens[w];
                                while pgen.wrapping_sub(ring.cons_gen.0.load(Ordering::Acquire))
                                    >= HANDOFF_RING_SLOTS as u64
                                {
                                    if sh_ref.quit.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    std::hint::spin_loop();
                                }
                                let slot_idx = (pgen as usize) & HANDOFF_RING_MASK;
                                let b = unsafe { &mut *ring.slots[slot_idx].get() };
                                b.base_rx_seq = disp_next_seq;
                                b.count = n as u64;
                                for k in 0..n {
                                    b.ptrs[k] = disp_ptrs[k];
                                }
                                disp_next_seq += n as u64;
                                let next_pgen = pgen + 1;
                                disp_prod_gens[w] = next_pgen;
                                b.ready_gen.store(next_pgen, Ordering::Release);
                                ring.prod_gen.0.store(next_pgen, Ordering::Release);
                            }
                            if slow_hit {
                                cq.head = head;
                                cq.consume_slow_cqe(freer, use_direct);
                                freer.flush();
                            }
                            cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                        }

                        // =====================================================
                        // ROLE C: `S4` Single-Flow Payload-Mover Worker (`R1..RW`)
                        // Reads payload with `+4` prefetch, stamps exact `base_rx_seq + i`,
                        // writes straight into exact ordered Host `rx_zone` slot via OWN `PEM0 WC`,
                        // and frees `ptr - data_off` directly via OWN `NpaLmtFreer`!
                        // =====================================================
                        WorkerRole::PipeWorker(w) => {
                            let ring = &handoff_ref[w];
                            let slot_idx = (worker_cons_gen as usize) & HANDOFF_RING_MASK;
                            let b = unsafe { &*ring.slots[slot_idx].get() };
                            let want_gen = worker_cons_gen + 1;
                            if b.ready_gen.load(Ordering::Acquire) == want_gen {
                                let t_w0 = cntvct_inline();
                                let freer = npa_freer.as_mut().unwrap();
                                let base_seq = b.base_rx_seq;
                                let n = b.count as usize;
                                let mut local_ptrs = [0u64; HANDOFF_BATCH_MAX];
                                for k in 0..n {
                                    local_ptrs[k] = b.ptrs[k];
                                }
                                worker_cons_gen = want_gen;
                                ring.cons_gen.0.store(want_gen, Ordering::Release);

                                // Prefetch +4 payloads ahead
                                for p in 0..n.min(4) {
                                    unsafe { prfm_pldl1strm(local_ptrs[p] as *const u8) };
                                }
                                let do_wc = (mode == Mode::Direct || wc_sink)
                                    && local_host_gen != 0
                                    && !wc_ptr.is_null();
                                for i in 0..n {
                                    if i + 4 < n {
                                        unsafe { prfm_pldl1strm(local_ptrs[i + 4] as *const u8) };
                                    }
                                    let p = local_ptrs[i];
                                    let words = unsafe { load64_4x_ldp(p as *const u8) };
                                    let my_rx = base_seq + (i as u64);
                                    if let Some(cell) = check_and_pack_raw60_words(words, my_rx) {
                                        cnt.rpcs_in += 1;
                                        if do_wc {
                                            let dst = unsafe { wc_ptr.add(rx_ring_offset_64(0, my_rx)) };
                                            unsafe { store64_gathered(dst, &cell) };
                                        } else {
                                            std::hint::black_box(cell[7]);
                                        }
                                    } else {
                                        let frame = unsafe { &*(p as *const [u8; RAW_PKT_BYTES]) };
                                        handle_slow_payload(frame, 0, probe_pool_ref, probe_txq_ref, &mut cnt);
                                    }
                                    freer.push(p - pipe_data_off);
                                }
                                freer.flush();
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_w0);
                            }
                        }

                        // =====================================================
                        // ROLE D: Dedicated TX Core (`tail60 + vec4`, proven MRV-282 69.43 Mpps)
                        // =====================================================
                        WorkerRole::Tx(_) => {
                            if mode == Mode::Direct && local_host_gen != 0 && !bar_base_ptr.is_null() {
                                if let Some(emit) = vec4_opt.as_mut() {
                                    let subring_bytes = BAR4_TOTAL_RING_BYTES / n_bar4_lanes;
                                    let ring_slots = subring_bytes / bar4_stride;
                                    let ring_mask = ring_slots - 1;
                                    let drain_budget = emit.max_batch();
                                    let mut sweep_drained = 0usize;

                                    if tx_fanin == 1 {
                                        let b = bar4_lane_start;
                                        let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                        let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                        let mut bp = bar_pos[b];

                                        if !in_burst {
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
                                            if sweep_drained > 0 {
                                                cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                            }
                                        }
                                        bar_pos[b] = bp;
                                    } else {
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
