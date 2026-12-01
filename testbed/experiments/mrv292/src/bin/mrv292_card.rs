//! MRV-290 CN106 Card-Side Engine with Zero-`SFENCE`, Zero-PCIe-Read Bidirectional
//! Explicit Credit Backpressure (`bar4_cons_head` + `rx_cons_head` + `NIX0 fc_mem`).

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv290_card runs on the aarch64 CN106 card");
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
        Burst, Cn10kRxqInfo, Cn10kTxqInfo, Eal, EthStats, Mbuf, Mempool, Memzone, Port, PortStats,
        RxQueue, TxQueue,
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
    use mrv282::raw_credit_line_offset;
    use mrv283::cn106_rx::{
        NpaLmtFreer, clear_cqe_w8_w9, dmb_ishld, dmb_oshst, ldar_u64, ldadda_cq_status,
        load_cqe_w8_w9, load64_4x_ldp, prfm_pldl1strm, write_cq_door,
    };
    use mrv283::{check_and_pack_raw60_words, cqe_line1_is_raw60_ok};
    use mrv285::cn106_ext::{dsb_oshst, load_cqe_rss_tag, load_u64_nc};
    use mrv292::cn106_256::{
        addr_dep_ptr, load_4x_u32_stride256, load_8x_u32_stride256, load_u8_nc, store_u8_nc,
    };
    use mrv292::{
        CTRL_BAR4_SLOTS_CAP, CTRL_BIDIR_CREDIT, CTRL_CARD_RX_PROTO, CTRL_CREDIT_STRIDE,
        CTRL_RX_RING_SLOTS, CTRL_TX256_MODE, DEFAULT_CREDIT_STRIDE, MAGLEV_CACHED_FLOWS,
        MAX_RAW_LANES, MRV290_CARD_SYNC_ADDR, OP_NET, OP_PROBE, RAW256_L2_BYTES, RAW_PKT_BYTES,
        RX_PROTO_4BEAT, RX_PROTO_BATCH_PROD, RX_PROTO_BATCH_PROD_RSS, RX_SLOTS_PER_LANE,
        S3AdaptMode, S3AdaptiveState, TOGGLE256_OFFS, TX_PROTO_TAIL252, TX_PROTO_TAIL60,
        TX_PROTO_TOGGLE256_3STRB, TX_PROTO_TOGGLE256_4STRB, bar4_rx_cons_offset,
        build_raw_maglev_request, check_and_pack_pristine_words, check_toggle256_tail,
        credit_crossed_stride, effective_bar4_ring_slots, effective_rx_ring_slots,
        fc_safe_bar4_cons, pack_bar4_cons_line, pack_prod_meta_line, pack_raw60_pristine_words,
        probe_cookie, ring_avail_space, rx_meta_offset, rx_ring_offset_masked, rx_safe_cap,
        stamp_raw_rx_cell_words, store_u64_nc, unpack_raw_meta,
    };
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT, SLOT_BYTES};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::rt::lock_all_memory;

    const ETH_RX_DESC: u16 = 2048;
    const ETH_TX_DESC_VEC4: u16 = 2048;
    const RX_POOL_MBUFS_COMPACT: u32 = 4095;
    const COMPACT_DATA_ROOM: u16 = 256;
    const COMPACT_MTU: u16 = 96;
    const MAX_RAW_BATCH: usize = 128;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Direct,
        RxOnly,
        SynthRx,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxEngine {
        S3dCompact,
        S3lCompact,
        S3Adaptive,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxNotify {
        FourBeat,
        BatchProd,
        BatchProdRss,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WcFence {
        Dmb,
        Dsb,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Bar4Mode {
        Wb,
        Nc,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum OnOff {
        Off,
        On,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxFullPolicy {
        Drop,
        Stall,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,
        #[arg(long, value_enum, default_value_t = RxEngine::S3lCompact)]
        rx_engine: RxEngine,
        #[arg(long, value_enum, default_value_t = RxNotify::BatchProd)]
        rx_notify: RxNotify,
        #[arg(long, value_enum, default_value_t = WcFence::Dmb)]
        wc_fence: WcFence,
        #[arg(long, value_enum, default_value_t = OnOff::On)]
        bidir_credit: OnOff,
        #[arg(long, default_value_t = DEFAULT_CREDIT_STRIDE)]
        credit_stride: u64,
        #[arg(long, value_enum, default_value_t = RxFullPolicy::Drop)]
        rx_full_policy: RxFullPolicy,
        #[arg(long, default_value_t = RX_SLOTS_PER_LANE)]
        rx_ring_slots: usize,
        #[arg(long, default_value_t = 0)]
        bar4_slots_cap: usize,
        #[arg(long, default_value_t = 0)]
        tx_delay_ns: u64,
        #[arg(long, default_value_t = COMPACT_MTU)]
        eth_mtu: u16,
        #[arg(long, default_value_t = 64)]
        rx_batch: usize,
        #[arg(long)]
        consolidate_1ring: bool,
        #[arg(long, default_value_t = 0)]
        s4_workers: usize,
        #[arg(long, default_value_t = 4096)]
        watchdog_interval: u64,
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        #[arg(long, value_enum, default_value_t = Bar4Mode::Nc)]
        bar4_mode: Bar4Mode,
        #[arg(long, default_value_t = 64)]
        dyn_max: usize,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_nc_dev: String,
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
        #[arg(long, default_value = MRV290_CARD_SYNC_ADDR)]
        sync: String,
        #[arg(long)]
        restore: bool,
    }

    #[inline(always)]
    unsafe fn issue_wc_fence(fence: WcFence) {
        unsafe {
            match fence {
                WcFence::Dmb => dmb_oshst(),
                WcFence::Dsb => dsb_oshst(),
            }
        }
    }

    const HANDOFF_RING_SLOTS: usize = 256;
    const HANDOFF_RING_MASK: usize = HANDOFF_RING_SLOTS - 1;
    const HANDOFF_BATCH_MAX: usize = 13;

    #[repr(C, align(128))]
    struct HandoffBatch {
        ready_gen: AtomicU64,
        base_rx_seq: u64,
        count: u64,
        ptrs: [u64; HANDOFF_BATCH_MAX],
    }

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
                self.in_high_rate = gap <= self.active_window_ticks;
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
                if now_tsc.wrapping_sub(self.last_hit_tsc) > self.active_window_ticks {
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
        needs_pre_dsb: bool,
        n: usize,
        idle_sqbs: u64,
        pub fc_gate_stalls: u64,
    }

    impl RawVec4Emitter {
        fn new(txq_info: Cn10kTxqInfo, lcore_id: u32, dyn_max: usize) -> Self {
            let sq_hi = txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64;
            let l2_len = RAW_PKT_BYTES as u64;
            let idle_sqbs = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&txq_info) };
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
                needs_pre_dsb: false,
                n: 0,
                idle_sqbs,
                fc_gate_stalls: 0,
            }
        }
        fn reconfigure(&mut self, l2_len: u64, needs_pre_dsb: bool) {
            let sq_hi = self.txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64;
            self.vec4_hdr_w0 = sq_hi | (1u64 << 40) | (1u64 << 19) | l2_len;
            self.vec4_sg_w0 = (4u64 << 60) | (1u64 << 48) | l2_len;
            self.needs_pre_dsb = needs_pre_dsb;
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
        fn used_sqbs(&self) -> u64 {
            unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) }
        }
        #[inline(always)]
        fn live_sqbs(&mut self) -> u64 {
            let u = self.used_sqbs();
            if u < self.idle_sqbs {
                self.idle_sqbs = u;
            }
            u.saturating_sub(self.idle_sqbs)
        }
        #[inline(always)]
        fn sqes_per_sqb_log2(&self) -> u16 {
            self.txq_info.sqes_per_sqb_log2
        }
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
                if self.prev_bank_inflight || self.needs_pre_dsb {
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
            let used = self.used_sqbs();
            if fc_safe_credit(ring_slots, used, self.txq_info.sqes_per_sqb_log2, ring_slots, host_window)
                >= ring_slots
            {
                return;
            }
            let mut spins = 0u32;
            loop {
                self.fc_gate_stalls += 1;
                let u2 = self.used_sqbs();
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
                for s in 1..segs.min(3) {
                    let seg_ptr = unsafe { ldar_u64(cq.add(9 + s)) };
                    if seg_ptr != 0 {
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

    #[derive(Clone, Default)]
    struct CoreSnapshot {
        eth_rx_pkts: u64,
        eth_tx_pkts: u64,
        rpcs_in: u64,
        rpcs_out: u64,
        prod_notifies: u64,
        fc_rx_stalls: u64,
        card_rx_credit_drops: u64,
        card_rx_cons_reloads: u64,
        bar4_credit_pushes: u64,
        bar4_fc_defers: u64,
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
        s3l_entries: u64,
        s3l_clean_entries: u64,
        s3d_returns: u64,
        s3d_pkts: u64,
        s3l_pkts: u64,
        s3l_clean_pkts: u64,
        strb_pkts: u64,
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
            self.fc_rx_stalls += o.fc_rx_stalls;
            self.card_rx_credit_drops += o.card_rx_credit_drops;
            self.card_rx_cons_reloads += o.card_rx_cons_reloads;
            self.bar4_credit_pushes += o.bar4_credit_pushes;
            self.bar4_fc_defers += o.bar4_fc_defers;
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
            self.s3l_entries += o.s3l_entries;
            self.s3l_clean_entries += o.s3l_clean_entries;
            self.s3d_returns += o.s3d_returns;
            self.s3d_pkts += o.s3d_pkts;
            self.s3l_pkts += o.s3l_pkts;
            self.s3l_clean_pkts += o.s3l_clean_pkts;
            self.strb_pkts += o.strb_pkts;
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
        host_rx_lanes: AtomicU64,
        host_bar4_lanes: AtomicU64,
        tx_proto: AtomicU64,
        wc_ptrs: [AtomicUsize; 8],
        one_ring_next_seq: PaddedAtomicU64,
        one_ring_commit_seq: PaddedAtomicU64,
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
                bar4_stride: AtomicU64::new(BAR4_CELL_STRIDE_DEFAULT as u64),
                host_rx_lanes: AtomicU64::new(1),
                tx_proto: AtomicU64::new(TX_PROTO_TAIL60),
                host_bar4_lanes: AtomicU64::new(n_tx.max(1) as u64),
                wc_ptrs: std::array::from_fn(|_| AtomicUsize::new(0)),
                one_ring_next_seq: PaddedAtomicU64(AtomicU64::new(1)),
                one_ring_commit_seq: PaddedAtomicU64(AtomicU64::new(0)),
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

    fn read_xstats_json(ps: Option<&PortStats<'_, '_>>) -> String {
        let mut parts = Vec::new();
        if let Some(ps) = ps {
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
        }
        parts.join(",")
    }

    #[allow(clippy::too_many_arguments)]
    fn format_stats(
        mode: Mode,
        rx_engine: RxEngine,
        rx_notify: RxNotify,
        wc_fence: WcFence,
        bidir_credit: bool,
        credit_stride: u64,
        rx_full_policy: RxFullPolicy,
        rx_ring_slots: usize,
        bar4_slots_cap: usize,
        tx_delay_ns: u64,
        rx_batch: usize,
        consolidate_1ring: bool,
        s4_workers: usize,
        n_cores: usize,
        n_rx_q: usize,
        n_rx_cores: usize,
        n_tx: usize,
        n_rx_lanes: usize,
        n_bar4_lanes: usize,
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
        } else {
            0.0
        };
        let avg_prod_batch = if tot.prod_notifies > 0 {
            (tot.rpcs_in as f64) / (tot.prod_notifies as f64)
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
        format!(
            "{{\"mode\":\"{:?}\",\"rx_engine\":\"{:?}\",\"rx_notify\":\"{:?}\",\"wc_fence\":\"{:?}\",\
             \"bidir_credit\":{},\"credit_stride\":{},\"rx_full_policy\":\"{:?}\",\
             \"rx_ring_slots\":{},\"bar4_slots_cap\":{},\"tx_delay_ns\":{},\
             \"rx_batch\":{},\"consolidate_1ring\":{},\"s4_workers\":{},\
             \"n_cores\":{},\"n_rx_q\":{},\"n_rx_cores\":{},\"n_tx\":{},\"n_rx_lanes\":{},\"n_bar4_lanes\":{},\
             \"wall_s\":{:.6},\"rx_busy_pct_avg\":{:.2},\"tx_busy_pct_avg\":{:.2},\
             \"eth_rx_pkts\":{},\"eth_tx_pkts\":{},\"rpcs_in\":{},\"rpcs_out\":{},\
             \"prod_notifies\":{},\"avg_prod_batch\":{:.2},\
             \"fc_rx_stalls\":{},\"card_rx_credit_drops\":{},\"card_rx_cons_reloads\":{},\
             \"bar4_credit_pushes\":{},\"bar4_fc_defers\":{},\"fc_gate_stalls\":{},\
             \"bar4_empty_polls\":{},\"bar4_busy_polls\":{},\"lmt_steorl_calls\":{},\"avg_lmt_batch\":{:.2},\
             \"npa_steorl_calls\":{},\"npa_freed_ptrs\":{},\"rx_cq_door_calls\":{},\"avg_rx_batch\":{:.2},\
             \"rx_ldadda_calls\":{},\"rx_slow_cqes\":{},\"rx_fatal_err\":{},\
             \"s3l_entries\":{},\"s3l_clean_entries\":{},\"s3d_returns\":{},\
             \"s3d_pkts\":{},\"s3l_pkts\":{},\"s3l_clean_pkts\":{},\"strb_pkts\":{},\
             \"rx_pool_avail_start\":{},\"rx_pool_avail_now\":{},\"rx_pool_leaked\":{},\
             \"per_core_in\":[{}],\"per_core_out\":[{}],\
             \"bad_wire\":{},\"eth_tx_drops\":{},\"probes\":{},\
             \"eth_ipackets\":{},\"eth_opackets\":{},\"eth_ibytes\":{},\"eth_obytes\":{},\
             \"eth_imissed\":{},\"eth_ierrors\":{},\"eth_oerrors\":{},\"eth_rx_nombuf\":{},\
             \"eth_xstats\":{{{}}}}}",
            mode, rx_engine, rx_notify, wc_fence,
            bidir_credit, credit_stride, rx_full_policy,
            rx_ring_slots, bar4_slots_cap, tx_delay_ns,
            rx_batch, consolidate_1ring, s4_workers,
            n_cores, n_rx_q, n_rx_cores, n_tx, n_rx_lanes, n_bar4_lanes,
            wall_s, rx_busy_pct_avg, tx_busy_pct_avg,
            tot.eth_rx_pkts, tot.eth_tx_pkts, tot.rpcs_in, tot.rpcs_out,
            tot.prod_notifies, avg_prod_batch,
            tot.fc_rx_stalls, tot.card_rx_credit_drops, tot.card_rx_cons_reloads,
            tot.bar4_credit_pushes, tot.bar4_fc_defers, tot.fc_gate_stalls,
            tot.bar4_empty_polls, tot.bar4_busy_polls, tot.lmt_steorl_calls, avg_lmt_batch,
            tot.npa_steorl_calls, tot.npa_freed_ptrs, tot.rx_cq_door_calls, avg_rx_batch,
            tot.rx_ldadda_calls, tot.rx_slow_cqes, tot.rx_fatal_err,
            tot.s3l_entries, tot.s3l_clean_entries, tot.s3d_returns,
            tot.s3d_pkts, tot.s3l_pkts, tot.s3l_clean_pkts, tot.strb_pkts,
            rx_pool_avail_start, rx_pool_avail_now,
            rx_pool_avail_start.saturating_sub(rx_pool_avail_now),
            per_core_in.join(","), per_core_out.join(","),
            tot.bad_wire, tot.eth_tx_drops, tot.probes,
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
        probe_pool: Option<&Mempool<'e>>,
        probe_txq: Option<&Mutex<TxQueue<'p, 'e>>>,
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
                if let (Some(pp), Some(ptx)) = (probe_pool, probe_txq) {
                    let mut rep = *frame;
                    rep[0..6].copy_from_slice(&[0x02, 0x4d, 0x47, 0xff, 0xff, 0xff]);
                    rep[52..56].copy_from_slice(&(rx_lane as u32).to_le_bytes());
                    if let Some(m) = alloc_raw60_mbuf(pp, &rep) {
                        let mut guard = ptx.lock().unwrap();
                        let mut pb = Burst::<MAX_DRAIN>::new();
                        let _ = pb.push(m);
                        flush_txq(&mut guard, &mut pb, &mut cnt.eth_tx_drops);
                        cnt.eth_tx_pkts += 1;
                    }
                }
            }
        } else if op == OP_NET {
            cnt.bad_wire += 1;
        }
    }

    #[inline(always)]
    unsafe fn flush_prod_idx(wc_ptr: *mut u8, lane: usize, prod_idx: u64, fence: WcFence) {
        unsafe {
            issue_wc_fence(fence);
            let meta_dst = wc_ptr.add(rx_meta_offset(lane));
            let line = pack_prod_meta_line(prod_idx);
            store64_gathered(meta_dst, &line);
        }
    }

    #[inline(always)]
    unsafe fn push_bar4_cons_wc(wc_ptr: *mut u8, bar4_lane: usize, safe_cons: u64) {
        unsafe {
            let dst = wc_ptr.add(raw_credit_line_offset(bar4_lane));
            let line = pack_bar4_cons_line(safe_cons);
            store64_gathered(dst, &line);
        }
    }

    #[derive(Clone, Copy)]
    enum WorkerRole {
        Rx(usize),
        PipeDisp,
        PipeWorker(usize),
        Synth(usize),
        Tx(usize),
    }

    struct WorkerInput<'e, 'p> {
        role: WorkerRole,
        eth_rxq: Option<RxQueue<'e, 'p>>,
        eth_txq: Option<TxQueue<'e, 'p>>,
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
        let rx_batch = args.rx_batch.clamp(1, MAX_RAW_BATCH);
        let s4_workers = args.s4_workers;
        let bidir_credit = args.bidir_credit == OnOff::On;
        let credit_stride = args.credit_stride.clamp(16, 1024);
        let rx_full_policy = args.rx_full_policy;
        let rx_ring_slots = effective_rx_ring_slots(args.rx_ring_slots);
        let rx_slot_mask = rx_ring_slots - 1;
        let rx_cap = rx_safe_cap(rx_ring_slots);
        let bar4_slots_cap = args.bar4_slots_cap;
        let rx_flow_ctrl = bidir_credit || args.mode == Mode::SynthRx;
        let consolidate_1ring = args.consolidate_1ring && args.mode == Mode::SynthRx;
        let rx_proto_code = match args.rx_notify {
            RxNotify::FourBeat => RX_PROTO_4BEAT,
            RxNotify::BatchProd => RX_PROTO_BATCH_PROD,
            RxNotify::BatchProdRss => RX_PROTO_BATCH_PROD_RSS,
        };

        let (n_rx_q, n_rx_cores, n_tx, announced_rx_lanes) = match args.mode {
            Mode::SynthRx => {
                let lanes = if consolidate_1ring { 1 } else { n_cores };
                (0, n_cores, 0, lanes)
            }
            Mode::RxOnly => {
                if s4_workers > 0 {
                    let nr_c = 1 + s4_workers;
                    if nr_c != n_cores {
                        return Err(format!("rx-only s4 requires {nr_c} lcores, got {n_cores}").into());
                    }
                    (1, nr_c, 0, 1)
                } else {
                    (n_cores, n_cores, 0, n_cores)
                }
            }
            Mode::Direct => {
                if s4_workers > 0 {
                    let nr_c = 1 + s4_workers;
                    if nr_c >= n_cores {
                        return Err(format!("need > {nr_c} lcores for s4 + TX, got {n_cores}").into());
                    }
                    let nt = n_cores - nr_c;
                    (1, nr_c, nt, 1)
                } else {
                    let nr = args.split_rx;
                    if nr >= n_cores {
                        return Err(format!("--split-rx {nr} must be < n_cores {n_cores}").into());
                    }
                    let nt = n_cores - nr;
                    (nr, nr, nt, nr)
                }
            }
        };

        let tsc_hz = eal.tsc_hz() as f64;
        let tx_delay_ticks = ((args.tx_delay_ns as f64) * 1e-9 * tsc_hz) as u64;
        let tad_pmu = Arc::new(TadPmu::open()?);

        let mut eth_rx_pools: Vec<Mempool<'_>> = Vec::new();
        let mut probe_pool_opt: Option<Mempool<'_>> = None;
        let mut eth_port_opt: Option<Port<'_>> = None;
        let mut eth_sock: i32 = 0;

        if args.mode != Mode::SynthRx {
            let eth_id = Port::by_name(&eal, &args.eth_dev)?;
            eth_sock = Port::socket_of(&eal, eth_id);
            let rx_data_room = if args.eth_mtu <= COMPACT_MTU {
                COMPACT_DATA_ROOM
            } else {
                args.eth_mtu.saturating_add(256).max(512)
            };
            for q in 0..n_rx_q {
                let mp = Mempool::new_with_cache(
                    &eal,
                    &format!("m292_rxp_{q}"),
                    RX_POOL_MBUFS_COMPACT,
                    0,
                    rx_data_room,
                    eth_sock,
                )?;
                eth_rx_pools.push(mp);
            }
            probe_pool_opt = Some(Mempool::new_with_buf_size(
                &eal,
                "m292_probe_p",
                2047,
                ETH_MBUF_BUF_SIZE,
                eth_sock,
            )?);
            let eth_tx_q = (n_tx + 1) as u16;
            let tx_offloads = unsafe { ffi::dpdk_sys_tx_offload_mbuf_fast_free() };
            let rx_pool_refs: Vec<&Mempool<'_>> = eth_rx_pools.iter().collect();
            let eth_port = Port::start_with_opts_rss_asym_per_queue_ex(
                &eal,
                eth_id,
                &rx_pool_refs,
                eth_tx_q,
                ETH_RX_DESC,
                ETH_TX_DESC_VEC4,
                Some(args.eth_mtu),
                n_rx_q > 1,
                tx_offloads,
                true,
                Some(100_000),
            )?;
            eth_port.promiscuous()?;
            eth_port_opt = Some(eth_port);
        }

        let rx_pool_auras: Vec<u64> = eth_rx_pools.iter().map(|mp| mp.pool_id()).collect();
        let rx_pool_avail_start: u64 = eth_rx_pools.iter().map(|mp| mp.avail_count() as u64).sum();
        let shared = Arc::new(Shared::new(n_cores, n_tx));
        {
            let sh = Arc::clone(&shared);
            ctrlc::set_handler(move || sh.quit.store(true, Ordering::Relaxed))?;
        }

        let bar4_mz = Memzone::reserve_contiguous(&eal, "m290_bar4", SLOT_BYTES, eth_sock, SLOT_BYTES as u32)?;
        unsafe {
            std::ptr::write_bytes(bar4_mz.as_ptr(), 0, SLOT_BYTES);
            bar4_mz.as_ptr().add(READY_OFFSET).cast::<u64>().write_volatile(READY);
            bar4_mz.as_ptr().add(NONCE_OFFSET).cast::<u64>().write_volatile(0);
            bar4_mz.as_ptr().add(CTRL_CARD_CORES).cast::<u64>().write_volatile(announced_rx_lanes as u64);
            bar4_mz.as_ptr().add(CTRL_CARD_TX_CORES).cast::<u64>().write_volatile(n_tx.max(1) as u64);
            bar4_mz.as_ptr().add(CTRL_CARD_RX_PROTO).cast::<u64>().write_volatile(rx_proto_code);
            bar4_mz.as_ptr().add(CTRL_BIDIR_CREDIT).cast::<u64>().write_volatile(if bidir_credit { 1 } else { 0 });
            bar4_mz.as_ptr().add(CTRL_CREDIT_STRIDE).cast::<u64>().write_volatile(credit_stride);
            bar4_mz.as_ptr().add(CTRL_RX_RING_SLOTS).cast::<u64>().write_volatile(rx_ring_slots as u64);
            bar4_mz.as_ptr().add(CTRL_BAR4_SLOTS_CAP).cast::<u64>().write_volatile(bar4_slots_cap as u64);
        }
        let bar4_pa = bar4_mz.phys_addr().ok_or("rte_mem_virt2phy failed on BAR4 memzone")?;
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;
        let n_wc = (n_rx_cores + n_tx).min(8).max(1);
        let mut all_wc_wins: Vec<OutboundWindow> = Vec::with_capacity(n_wc);
        for r in 0..n_wc {
            all_wc_wins.push(OutboundWindow::claim(255 - r, args.host_pf, args.host_vf, true)?);
        }
        let _bar4_nc = if args.bar4_mode == Bar4Mode::Nc {
            let nc = testbed::bar4_nc::Bar4NcMapping::open_and_map(
                &args.bar4_nc_dev,
                bar4_mz.as_ptr(),
                bar4_pa,
            )?;
            eprintln!("mrv290_card: BAR4 ring mapped MT_NORMAL_NC (par={:#018x})", nc.par_el1);
            Some(nc)
        } else {
            None
        };

        let bar4_ptr_usize = bar4_mz.as_ptr() as usize;
        let bar4_iova = bar4_mz.iova();
        let bar4_ring_ptr_usize = _bar4_nc.as_ref().map_or(bar4_ptr_usize, |m| m.as_ptr() as usize);

        let sync_listener = TcpListener::bind(&args.sync)?;
        sync_listener.set_nonblocking(true)?;
        let lease_listener = TcpListener::bind(&args.control)?;

        let (eth_stats_opt, mut eth_rxqs, mut eth_txqs, global_lmt_base, shared_probe_txq_opt, sqb_log2, nb_sqb_adj, init_used_sqbs) =
            if let Some(ep) = eth_port_opt.as_mut() {
                let (es, rxqs, mut txqs) = ep.split_rx_tx_queues();
                let _ = es.stats_reset();
                let _ = es.xstats_reset();
                let probe_txq_raw = txqs.pop().unwrap();
                let pinfo = probe_txq_raw.cn10k_info().expect("cn10k_info on probe TXQ");
                let init_u = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&pinfo) };
                (
                    Some(es),
                    rxqs,
                    txqs,
                    pinfo.lmt_base,
                    Some(Mutex::new(probe_txq_raw)),
                    pinfo.sqes_per_sqb_log2,
                    pinfo.nb_sqb_bufs_adj,
                    init_u,
                )
            } else {
                (None, Vec::new(), Vec::new(), 0u64, None, 0u16, 0i16, 0u64)
            };

        let handoff_rings: Vec<HandoffRing> = (0..s4_workers).map(|_| HandoffRing::new()).collect();

        let mut inputs: Vec<WorkerInput<'_, '_>> = Vec::with_capacity(n_cores);
        let mut rx_it = eth_rxqs.drain(..);
        let mut tx_it = eth_txqs.drain(..);
        if args.mode == Mode::SynthRx {
            for r in 0..n_cores {
                inputs.push(WorkerInput {
                    role: WorkerRole::Synth(r),
                    eth_rxq: None,
                    eth_txq: None,
                    wc_wins: if r == 0 { std::mem::take(&mut all_wc_wins) } else { Vec::new() },
                });
            }
        } else if s4_workers > 0 {
            inputs.push(WorkerInput {
                role: WorkerRole::PipeDisp,
                eth_rxq: Some(rx_it.next().unwrap()),
                eth_txq: None,
                wc_wins: std::mem::take(&mut all_wc_wins),
            });
            for w in 0..s4_workers {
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
        let rx_notify = args.rx_notify;
        let wc_fence = args.wc_fence;
        let dyn_max = args.dyn_max.clamp(1, 64);
        let bar4_backoff_ns = args.bar4_backoff_ns;
        let adaptive_backoff = args.adaptive_backoff;
        let watchdog_interval = args.watchdog_interval;
        let tx_delay_ns = args.tx_delay_ns;

        let eth_rx_pools_ref = &eth_rx_pools;
        let rx_pool_auras_ref = &rx_pool_auras;
        let handoff_ref = &handoff_rings;
        let probe_pool_ref = probe_pool_opt.as_ref();
        let probe_txq_ref = shared_probe_txq_opt.as_ref();
        let sh_ref = &shared;

        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let nonce_ref: &AtomicU64 = unsafe { &*bar4_mz.as_ptr().add(NONCE_OFFSET).cast::<AtomicU64>() };
            let _lease_srv = lease::serve(scope, lease_listener, nonce_ref)?;

            let sh_srv = Arc::clone(&shared);
            let pmu_srv = Arc::clone(&tad_pmu);
            let eth_stats_srv = eth_stats_opt;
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
                                        if let Some(es) = eth_stats_srv.as_ref() {
                                            let _ = es.stats_reset();
                                            let _ = es.xstats_reset();
                                        }
                                        "{\"ok\":true}".to_string()
                                    }
                                    "DETACH" => {
                                        unsafe {
                                            let p = bar4_ptr_usize as *mut u8;
                                            (*p.add(CTRL_HOST_READY_GEN).cast::<AtomicU64>())
                                                .store(0, Ordering::Release);
                                        }
                                        sh_srv.host_gen.store(0, Ordering::Release);
                                        let ok = sh_srv.run_cmd(3).is_some();
                                        format!("{{\"ok\":{ok}}}")
                                    }
                                    "STATS" => match sh_srv.run_cmd(2) {
                                        Some((tot, per_core)) => {
                                            let est = eth_stats_srv
                                                .as_ref()
                                                .and_then(|es| es.stats().ok())
                                                .unwrap_or_default();
                                            let exs = read_xstats_json(eth_stats_srv.as_ref());
                                            let avail_now: u64 = eth_rx_pools_ref
                                                .iter()
                                                .map(|mp| mp.avail_count() as u64)
                                                .sum();
                                            format_stats(
                                                mode,
                                                rx_engine,
                                                rx_notify,
                                                wc_fence,
                                                bidir_credit,
                                                credit_stride,
                                                rx_full_policy,
                                                rx_ring_slots,
                                                bar4_slots_cap,
                                                tx_delay_ns,
                                                rx_batch,
                                                consolidate_1ring,
                                                s4_workers,
                                                n_cores,
                                                n_rx_q,
                                                n_rx_cores,
                                                n_tx,
                                                sh_srv.host_rx_lanes.load(Ordering::Acquire) as usize,
                                                sh_srv.host_bar4_lanes.load(Ordering::Acquire) as usize,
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
                "MRV290_CARD ready mode={:?} rx_engine={:?} rx_notify={:?} wc_fence={:?} bidir_credit={} credit_stride={} rx_full_policy={:?} rx_ring_slots={} rx_safe_cap={} bar4_slots_cap={} tx_delay_ns={} n_wc={} sqes_per_sqb_log2={} nb_sqb_adj={} init_used_sqbs={} n_cores={} n_rx_q={} n_rx_cores={} n_tx={} pool_avail={} tsc_hz={:.0}",
                mode, rx_engine, rx_notify, wc_fence, bidir_credit, credit_stride, rx_full_policy,
                rx_ring_slots, rx_cap, bar4_slots_cap, tx_delay_ns, n_wc, sqb_log2, nb_sqb_adj, init_used_sqbs,
                n_cores, n_rx_q, n_rx_cores, n_tx, rx_pool_avail_start, tsc_hz
            );
            let _ = std::io::stdout().flush();

            eal.on_each_lcore(inputs, move |core_idx, mut inp| {
                let lcore_id = Eal::current_lcore_id();

                let mut raw_cq = if let Some(rq) = inp.eth_rxq.as_mut() {
                    let _ = rq.cn10k_cqe_direct_sync();
                    let cq = rq.cn10k_info().map(RawCqState::from_info);
                    if let Some(c) = &cq {
                        if matches!(inp.role, WorkerRole::PipeDisp) {
                            sh_ref.pipe_data_off.store(c.data_off, Ordering::Release);
                        }
                    }
                    cq
                } else {
                    None
                };
                let my_aura = match inp.role {
                    WorkerRole::Rx(r) => rx_pool_auras_ref[r],
                    WorkerRole::PipeDisp | WorkerRole::PipeWorker(_) => rx_pool_auras_ref[0],
                    WorkerRole::Synth(_) | WorkerRole::Tx(_) => 0,
                };
                let mut npa_freer = if my_aura != 0 {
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
                    WorkerRole::Synth(r) => (if consolidate_1ring { 0 } else { r }, 0),
                    WorkerRole::PipeDisp | WorkerRole::PipeWorker(_) => (0, 0),
                    WorkerRole::Tx(t) => (0, t),
                };
                let mut n_bar4_lanes: usize = n_tx.max(1);
                let mut tx_fanin: usize = 1;
                let mut bar4_lane_start: usize = tx_lane;
                let mut bar4_rr: usize = tx_lane;
                let mut my_rx_seq: u64 = 1;
                let mut bar_pos = [1u64; MAX_RAW_LANES];
                let mut last_bar4_credit_pushed = [0u64; MAX_RAW_LANES];
                let mut last_fc_poll_bp = [0u64; MAX_RAW_LANES];
                let mut tx_idle_polls: u64 = 0;
                let mut lane_prev_hits = [0u8; MAX_RAW_LANES];
                let mut tx_proto: u64 = TX_PROTO_TAIL60;
                let mut s3_adapt = S3AdaptiveState::new(
                    raw_cq.as_ref().map(|c| c.qmask + 1).unwrap_or(ETH_RX_DESC as u32 * 2),
                );
                let mut bar4_stride: usize = BAR4_CELL_STRIDE_DEFAULT;
                let mut cached_host_cons: u64 = 0;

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
                let wd_timeout_ticks: u64 = (tsc_hz * 500e-6) as u64;
                let fc_poll_min_step: u64 = (credit_stride / 2).max(16);

                let mut batch_w9 = [0u64; MAX_RAW_BATCH];
                let mut batch_tags = [0u32; MAX_RAW_BATCH];
                let mut disp_ptrs = [0u64; HANDOFF_BATCH_MAX];

                const SYNTH_FLOWS: usize = MAGLEV_CACHED_FLOWS as usize;
                let mut synth_templates = [[0u64; 8]; SYNTH_FLOWS];
                let mut synth_tags = [0u32; SYNTH_FLOWS];
                if mode == Mode::SynthRx {
                    for f in 0..SYNTH_FLOWS {
                        let fid = f as u32;
                        let mut raw = [0u8; 64];
                        let seq0 = ((core_idx as u64) << 40) | ((f as u64) + 1);
                        build_raw_maglev_request((&mut raw[..60]).try_into().unwrap(), core_idx as u8, seq0, fid, OP_NET);
                        synth_templates[f] = unsafe { std::ptr::read_unaligned(raw.as_ptr() as *const [u64; 8]) };
                        synth_tags[f] = fid.wrapping_mul(0x9e37_79b1) ^ 0x55aa_0001;
                    }
                }
                let mut synth_idx: usize = 0;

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
                                        let base_seq = b.base_rx_seq;
                                        for i in 0..n_p {
                                            let p = b.ptrs[i];
                                            if local_host_gen != 0 && !wc_ptr.is_null() {
                                                let words = unsafe { load64_4x_ldp(p as *const u8) };
                                                let my_rx = base_seq + (i as u64);
                                                let cell_opt = match rx_notify {
                                                    RxNotify::FourBeat => check_and_pack_raw60_words(words, my_rx),
                                                    RxNotify::BatchProd => check_and_pack_pristine_words(words, my_rx as u32),
                                                    RxNotify::BatchProdRss => check_and_pack_pristine_words(words, 0),
                                                };
                                                if let Some(cell) = cell_opt {
                                                    let dst = unsafe { wc_ptr.add(rx_ring_offset_masked(0, my_rx, rx_slot_mask)) };
                                                    unsafe { store64_gathered(dst, &cell) };
                                                    cnt.rpcs_in += 1;
                                                }
                                            }
                                            freer.push(p - pipe_data_off);
                                        }
                                        if rx_notify != RxNotify::FourBeat && n_p > 0 && local_host_gen != 0 && !wc_ptr.is_null() {
                                            let expect_prev = base_seq - 1;
                                            while sh_ref.one_ring_commit_seq.0.load(Ordering::Acquire) != expect_prev {
                                                std::hint::spin_loop();
                                            }
                                            let new_prod = expect_prev + (n_p as u64);
                                            unsafe { flush_prod_idx(wc_ptr, 0, new_prod, wc_fence) };
                                            sh_ref.one_ring_commit_seq.0.store(new_prod, Ordering::Release);
                                            cnt.prod_notifies += 1;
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
                            if let Some(cq) = raw_cq.as_ref() {
                                cnt.rx_cq_door_calls = cq.cq_door_calls;
                                cnt.rx_ldadda_calls = cq.ldadda_calls;
                                cnt.rx_slow_cqes = cq.slow_cqes;
                                cnt.rx_fatal_err = cq.fatal_err;
                            }
                            cnt.s3l_entries = s3_adapt.s3l_entries;
                            cnt.s3l_clean_entries = s3_adapt.s3l_clean_entries;
                            cnt.s3d_returns = s3_adapt.s3d_returns;
                            cnt.s3d_pkts = s3_adapt.s3d_pkts;
                            cnt.s3l_pkts = s3_adapt.s3l_pkts;
                            cnt.s3l_clean_pkts = s3_adapt.s3l_clean_pkts;
                            if let Some(v) = vec4_opt.as_ref() {
                                cnt.fc_gate_stalls = v.fc_gate_stalls;
                            }

                            let now = cntvct_inline();
                            cnt.wall_tsc = now.wrapping_sub(reset_tsc);
                            if cmd == 1 {
                                cnt = CoreSnapshot::default();
                                if let Some(cq) = raw_cq.as_mut() {
                                    cq.cq_door_calls = 0;
                                    cq.ldadda_calls = 0;
                                    cq.slow_cqes = 0;
                                    cq.fatal_err = 0;
                                }
                                if let Some(f) = npa_freer.as_mut() {
                                    f.steorl_calls = 0;
                                    f.freed_ptrs = 0;
                                }
                                if let Some(v) = vec4_opt.as_mut() {
                                    v.fc_gate_stalls = 0;
                                }
                                s3_adapt.s3l_entries = 0;
                                s3_adapt.s3l_clean_entries = 0;
                                s3_adapt.s3d_returns = 0;
                                s3_adapt.s3d_pkts = 0;
                                s3_adapt.s3l_pkts = 0;
                                s3_adapt.s3l_clean_pkts = 0;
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

                        // Host Handshake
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
                                let tp = unsafe {
                                    (*bar_base_ptr.add(CTRL_TX256_MODE).cast::<AtomicU64>())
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
                                            eprintln!("MRV290_CARD wc_win[{w}] retarget failed: {e}");
                                            sh_ref.wc_ptrs[w].store(0, Ordering::Release);
                                        }
                                    }
                                }
                                unsafe {
                                    let mut off_z = 0usize;
                                    while off_z < BAR4_TOTAL_RING_BYTES {
                                        store_u64_nc(bar_ring_ptr.add(off_z + 56), 0);
                                        store_u64_nc(bar_ring_ptr.add(off_z + 120), 0);
                                        store_u64_nc(bar_ring_ptr.add(off_z + 184), 0);
                                        store_u64_nc(bar_ring_ptr.add(off_z + 248), 0);
                                        off_z += 256;
                                    }
                                    for l in 0..MAX_RAW_LANES {
                                        store_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(l)), 0);
                                    }
                                    std::arch::asm!("dsb sy; isb", options(nostack, preserves_flags));
                                }
                                sh_ref.one_ring_next_seq.0.store(1, Ordering::Release);
                                sh_ref.one_ring_commit_seq.0.store(0, Ordering::Release);
                                sh_ref.bar4_stride.store(
                                    match stride {
                                        64 | 128 | 256 | 512 => stride,
                                        _ => BAR4_CELL_STRIDE_DEFAULT as u64,
                                    },
                                    Ordering::Release,
                                );
                                sh_ref.host_rx_lanes.store(
                                    h_rx_l.max(announced_rx_lanes as u64),
                                    Ordering::Release,
                                );
                                sh_ref.host_bar4_lanes.store(
                                    h_b4_l.max(n_tx.max(1) as u64),
                                    Ordering::Release,
                                );
                                sh_ref.tx_proto.store(
                                    if tp <= TX_PROTO_TOGGLE256_4STRB { tp } else { TX_PROTO_TAIL60 },
                                    Ordering::Release,
                                );
                                sh_ref.host_retarget_done.store(0, Ordering::Release);
                                sh_ref.host_gen.store(hgen, Ordering::Release);
                                pending_ack_gen = hgen;
                            }
                        }
                        let hgen_now = sh_ref.host_gen.load(Ordering::Acquire);
                        if hgen_now != 0 && hgen_now != local_host_gen {
                            bar4_stride = sh_ref.bar4_stride.load(Ordering::Acquire) as usize;
                            tx_proto = sh_ref.tx_proto.load(Ordering::Acquire);
                            if let Some(v) = vec4_opt.as_mut() {
                                let l2_len = if tx_proto == TX_PROTO_TAIL60 {
                                    RAW_PKT_BYTES as u64
                                } else {
                                    RAW256_L2_BYTES as u64
                                };
                                let pre_dsb = tx_proto >= TX_PROTO_TOGGLE256_3STRB;
                                v.reconfigure(l2_len, pre_dsb);
                            }
                            n_bar4_lanes = sh_ref.host_bar4_lanes.load(Ordering::Acquire) as usize;
                            tx_fanin = if n_tx > 0 { (n_bar4_lanes / n_tx).max(1) } else { 1 };
                            bar4_lane_start = tx_lane * tx_fanin;
                            bar4_rr = bar4_lane_start;
                            my_rx_seq = 1;
                            bar_pos = [1u64; MAX_RAW_LANES];
                            last_bar4_credit_pushed = [0u64; MAX_RAW_LANES];
                            last_fc_poll_bp = [0u64; MAX_RAW_LANES];
                            tx_idle_polls = 0;
                            lane_prev_hits = [0u8; MAX_RAW_LANES];
                            cached_host_cons = 0;
                            disp_next_seq = 1;
                            pipe_data_off = sh_ref.pipe_data_off.load(Ordering::Acquire);
                            in_burst = false;
                            consec_hits = 0;
                            wc_ptr = match inp.role {
                                WorkerRole::Rx(r) => sh_ref.wc_ptrs[r % n_wc].load(Ordering::Acquire) as *mut u8,
                                WorkerRole::Synth(r) => sh_ref.wc_ptrs[r % n_wc].load(Ordering::Acquire) as *mut u8,
                                WorkerRole::PipeWorker(w) => sh_ref.wc_ptrs[w % n_wc].load(Ordering::Acquire) as *mut u8,
                                WorkerRole::Tx(t) => sh_ref.wc_ptrs[(n_rx_cores + t) % n_wc].load(Ordering::Acquire) as *mut u8,
                                WorkerRole::PipeDisp => std::ptr::null_mut(),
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

                    match inp.role {
                        WorkerRole::Rx(_) => {
                            let cq = raw_cq.as_mut().unwrap();
                            let freer = npa_freer.as_mut().unwrap();
                            let desc = cq.desc;
                            let qmask = cq.qmask;
                            let data_off = cq.data_off;
                            let mut lim = rx_batch.min(MAX_RAW_BATCH);
                            let need_rss = rx_notify == RxNotify::BatchProdRss;
                            let do_wc = local_host_gen != 0 && !wc_ptr.is_null();

                            if rx_flow_ctrl && rx_full_policy == RxFullPolicy::Stall && do_wc {
                                let produced = my_rx_seq - 1;
                                let mut avail_sp = ring_avail_space(produced, cached_host_cons, rx_cap);
                                if avail_sp < (lim as u64) {
                                    cached_host_cons = unsafe {
                                        load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(rx_lane)))
                                    };
                                    cnt.card_rx_cons_reloads += 1;
                                    avail_sp = ring_avail_space(produced, cached_host_cons, rx_cap);
                                    if avail_sp == 0 {
                                        cnt.fc_rx_stalls += 1;
                                        continue;
                                    }
                                    lim = lim.min(avail_sp as usize);
                                }
                            }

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
                                            cq.wd_ldadda += 1;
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
                                            if need_rss {
                                                prfm_pldl1strm(pf_cqe);
                                            }
                                        }
                                        let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                        let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                        if w9 == 0 {
                                            break;
                                        }
                                        if cqe_line1_is_raw60_ok(w8, w9) {
                                            batch_w9[n] = w9;
                                            if need_rss {
                                                batch_tags[n] = unsafe { load_cqe_rss_tag(cqe) };
                                            }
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
                                    if cq.available == 0 {
                                        if cq.refresh_ldadda() == 0 {
                                            continue;
                                        }
                                    }
                                    t_rx0 = cntvct_inline();
                                    let todo = (cq.available as usize).min(lim);
                                    while n < todo {
                                        let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                        unsafe {
                                            prfm_pldl1strm(pf_cqe.add(64));
                                            if need_rss {
                                                prfm_pldl1strm(pf_cqe);
                                            }
                                        }
                                        let cqe = (desc + ((head as usize) << 7)) as *const u8;
                                        let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                        if cqe_line1_is_raw60_ok(w8, w9) {
                                            batch_w9[n] = w9;
                                            if need_rss {
                                                batch_tags[n] = unsafe { load_cqe_rss_tag(cqe) };
                                            }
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
                                RxEngine::S3Adaptive => {
                                    match s3_adapt.mode {
                                        S3AdaptMode::S3d => {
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
                                                    cq.wd_ldadda += 1;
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
                                                    if need_rss {
                                                        prfm_pldl1strm(pf_cqe);
                                                    }
                                                }
                                                let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                                let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                                if w9 == 0 {
                                                    break;
                                                }
                                                if cqe_line1_is_raw60_ok(w8, w9) {
                                                    batch_w9[n] = w9;
                                                    if need_rss {
                                                        batch_tags[n] = unsafe { load_cqe_rss_tag(cqe) };
                                                    }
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
                                                s3_adapt.on_s3d_batch(n);
                                            }
                                        }
                                        S3AdaptMode::S3l => {
                                            if cq.available == 0 {
                                                if cq.refresh_ldadda() == 0 {
                                                    s3_adapt.on_s3l_empty();
                                                    continue;
                                                }
                                            }
                                            t_rx0 = cntvct_inline();
                                            let todo = (cq.available as usize).min(lim);
                                            while n < todo {
                                                let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                                unsafe {
                                                    prfm_pldl1strm(pf_cqe.add(64));
                                                    if need_rss {
                                                        prfm_pldl1strm(pf_cqe);
                                                    }
                                                }
                                                let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                                let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                                if cqe_line1_is_raw60_ok(w8, w9) {
                                                    batch_w9[n] = w9;
                                                    if need_rss {
                                                        batch_tags[n] = unsafe { load_cqe_rss_tag(cqe) };
                                                    }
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
                                                s3_adapt.on_s3l_batch(n);
                                            }
                                        }
                                        S3AdaptMode::S3lClean => {
                                            if cq.available == 0 {
                                                if cq.refresh_ldadda() == 0 {
                                                    continue;
                                                }
                                            }
                                            t_rx0 = cntvct_inline();
                                            let todo = (cq.available as usize).min(lim);
                                            while n < todo {
                                                let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                                unsafe {
                                                    prfm_pldl1strm(pf_cqe.add(64));
                                                    if need_rss {
                                                        prfm_pldl1strm(pf_cqe);
                                                    }
                                                }
                                                let cqe = (desc + ((head as usize) << 7)) as *mut u8;
                                                let (w8, w9) = unsafe { load_cqe_w8_w9(cqe) };
                                                if cqe_line1_is_raw60_ok(w8, w9) {
                                                    batch_w9[n] = w9;
                                                    if need_rss {
                                                        batch_tags[n] = unsafe { load_cqe_rss_tag(cqe) };
                                                    }
                                                    unsafe { clear_cqe_w8_w9(cqe) };
                                                    head = (head + 1) & qmask;
                                                    n += 1;
                                                } else {
                                                    slow_hit = true;
                                                    break;
                                                }
                                            }
                                            if n > 0 {
                                                unsafe { dmb_oshst() };
                                                cq.head = head;
                                                cq.available -= n as u32;
                                                unsafe { write_cq_door(cq.cq_door, cq.wdata, n as u32) };
                                                cq.cq_door_calls += 1;
                                                cnt.eth_rx_pkts += n as u64;
                                                s3_adapt.on_s3l_clean_batch(n);
                                            }
                                        }
                                    }
                                }
                            }

                            if n > 0 {
                                let mut avail_sp = u64::MAX;
                                if rx_flow_ctrl && rx_full_policy == RxFullPolicy::Drop && do_wc {
                                    let produced = my_rx_seq - 1;
                                    avail_sp = ring_avail_space(produced, cached_host_cons, rx_cap);
                                    if avail_sp < (n as u64) {
                                        cached_host_cons = unsafe {
                                            load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(rx_lane)))
                                        };
                                        cnt.card_rx_cons_reloads += 1;
                                        avail_sp = ring_avail_space(produced, cached_host_cons, rx_cap);
                                    }
                                }

                                for p in 0..n.min(4) {
                                    unsafe { prfm_pldl1strm(batch_w9[p] as *const u8) };
                                }
                                let mut emitted = 0u64;
                                for i in 0..n {
                                    if i + 4 < n {
                                        unsafe { prfm_pldl1strm(batch_w9[i + 4] as *const u8) };
                                    }
                                    let ptr = batch_w9[i];
                                    let words = unsafe { load64_4x_ldp(ptr as *const u8) };
                                    let cell_opt = match rx_notify {
                                        RxNotify::FourBeat => check_and_pack_raw60_words(words, my_rx_seq),
                                        RxNotify::BatchProd => check_and_pack_pristine_words(words, my_rx_seq as u32),
                                        RxNotify::BatchProdRss => {
                                            check_and_pack_pristine_words(words, batch_tags[i])
                                        }
                                    };
                                    if let Some(cell) = cell_opt {
                                        if do_wc {
                                            if avail_sp > 0 {
                                                let dst = unsafe {
                                                    wc_ptr.add(rx_ring_offset_masked(rx_lane, my_rx_seq, rx_slot_mask))
                                                };
                                                unsafe { store64_gathered(dst, &cell) };
                                                my_rx_seq += 1;
                                                emitted += 1;
                                                cnt.rpcs_in += 1;
                                                if rx_flow_ctrl && rx_full_policy == RxFullPolicy::Drop {
                                                    avail_sp -= 1;
                                                }
                                            } else {
                                                cnt.card_rx_credit_drops += 1;
                                            }
                                        } else {
                                            cnt.rpcs_in += 1;
                                            std::hint::black_box(cell[7]);
                                        }
                                    } else {
                                        let frame = unsafe { &*(ptr as *const [u8; RAW_PKT_BYTES]) };
                                        handle_slow_payload(frame, rx_lane, probe_pool_ref, probe_txq_ref, &mut cnt);
                                    }
                                    freer.push(ptr - data_off);
                                }
                                if rx_notify != RxNotify::FourBeat && emitted > 0 && do_wc {
                                    unsafe { flush_prod_idx(wc_ptr, rx_lane, my_rx_seq - 1, wc_fence) };
                                    cnt.prod_notifies += 1;
                                }
                                freer.flush();
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                            }

                            if slow_hit {
                                cq.head = head;
                                cq.consume_slow_cqe(
                                    freer,
                                    rx_engine == RxEngine::S3dCompact
                                        || (rx_engine == RxEngine::S3Adaptive
                                            && s3_adapt.mode != S3AdaptMode::S3l),
                                );
                                freer.flush();
                            }
                        }

                        WorkerRole::Synth(_) => {
                            if local_host_gen == 0 || wc_ptr.is_null() {
                                std::thread::sleep(Duration::from_micros(50));
                                continue;
                            }
                            let b = rx_batch.min(64) as u64;
                            if consolidate_1ring {
                                let next_peek = sh_ref.one_ring_next_seq.0.load(Ordering::Relaxed);
                                if ring_avail_space(next_peek.saturating_sub(1), cached_host_cons, rx_cap) < b {
                                    cached_host_cons = unsafe {
                                        load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(0)))
                                    };
                                    cnt.card_rx_cons_reloads += 1;
                                    if ring_avail_space(next_peek.saturating_sub(1), cached_host_cons, rx_cap) < b {
                                        cnt.fc_rx_stalls += 1;
                                        continue;
                                    }
                                }
                                let base_seq = sh_ref.one_ring_next_seq.0.fetch_add(b, Ordering::Relaxed);
                                while ring_avail_space(base_seq.saturating_sub(1), cached_host_cons, rx_cap) < b {
                                    if sh_ref.quit.load(Ordering::Relaxed) || sh_ref.host_gen.load(Ordering::Acquire) != local_host_gen {
                                        break;
                                    }
                                    cached_host_cons = unsafe {
                                        load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(0)))
                                    };
                                    cnt.fc_rx_stalls += 1;
                                }
                                let t0 = cntvct_inline();
                                for i in 0..b {
                                    let seq = base_seq + i;
                                    let f = synth_idx & (SYNTH_FLOWS - 1);
                                    synth_idx += 1;
                                    let w = synth_templates[f];
                                    let cell = match rx_notify {
                                        RxNotify::FourBeat => stamp_raw_rx_cell_words(w, seq),
                                        RxNotify::BatchProd => pack_raw60_pristine_words(w, seq as u32),
                                        RxNotify::BatchProdRss => pack_raw60_pristine_words(w, synth_tags[f]),
                                    };
                                    let dst = unsafe { wc_ptr.add(rx_ring_offset_masked(0, seq, rx_slot_mask)) };
                                    unsafe { store64_gathered(dst, &cell) };
                                }
                                if rx_notify != RxNotify::FourBeat {
                                    let expect_prev = base_seq - 1;
                                    while sh_ref.one_ring_commit_seq.0.load(Ordering::Acquire) != expect_prev {
                                        if sh_ref.quit.load(Ordering::Relaxed) || sh_ref.host_gen.load(Ordering::Acquire) != local_host_gen {
                                            break;
                                        }
                                        std::hint::spin_loop();
                                    }
                                    let new_prod = expect_prev + b;
                                    unsafe { flush_prod_idx(wc_ptr, 0, new_prod, wc_fence) };
                                    sh_ref.one_ring_commit_seq.0.store(new_prod, Ordering::Release);
                                    cnt.prod_notifies += 1;
                                }
                                cnt.rpcs_in += b;
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t0);
                            } else {
                                let produced = my_rx_seq - 1;
                                if ring_avail_space(produced, cached_host_cons, rx_cap) < b {
                                    cached_host_cons = unsafe {
                                        load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(rx_lane)))
                                    };
                                    cnt.card_rx_cons_reloads += 1;
                                    if ring_avail_space(produced, cached_host_cons, rx_cap) < b {
                                        cnt.fc_rx_stalls += 1;
                                        continue;
                                    }
                                }
                                let t0 = cntvct_inline();
                                for _ in 0..b {
                                    let f = synth_idx & (SYNTH_FLOWS - 1);
                                    synth_idx += 1;
                                    let w = synth_templates[f];
                                    let cell = match rx_notify {
                                        RxNotify::FourBeat => stamp_raw_rx_cell_words(w, my_rx_seq),
                                        RxNotify::BatchProd => pack_raw60_pristine_words(w, my_rx_seq as u32),
                                        RxNotify::BatchProdRss => pack_raw60_pristine_words(w, synth_tags[f]),
                                    };
                                    let dst = unsafe { wc_ptr.add(rx_ring_offset_masked(rx_lane, my_rx_seq, rx_slot_mask)) };
                                    unsafe { store64_gathered(dst, &cell) };
                                    my_rx_seq += 1;
                                }
                                if rx_notify != RxNotify::FourBeat {
                                    unsafe { flush_prod_idx(wc_ptr, rx_lane, my_rx_seq - 1, wc_fence) };
                                    cnt.prod_notifies += 1;
                                }
                                cnt.rpcs_in += b;
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t0);
                            }
                        }

                        WorkerRole::PipeDisp => {
                            let cq = raw_cq.as_mut().unwrap();
                            let freer = npa_freer.as_mut().unwrap();
                            let desc = cq.desc;
                            let qmask = cq.qmask;
                            let data_off = cq.data_off;
                            let n_w = handoff_ref.len();
                            let use_direct = rx_engine == RxEngine::S3dCompact;
                            let mut head = cq.head;
                            let mut n = 0usize;
                            let mut slow_hit = false;
                            let t_rx0: u64;

                            if use_direct {
                                let cqe0 = (desc + ((head as usize) << 7)) as *mut u8;
                                if unsafe { ldar_u64(cqe0.add(72) as *const u64) } == 0 {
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
                                if cq.available == 0 && cq.refresh_ldadda() == 0 {
                                    continue;
                                }
                                t_rx0 = cntvct_inline();
                                let todo = (cq.available as usize).min(HANDOFF_BATCH_MAX);
                                while n < todo {
                                    let pf_cqe = (desc + ((((head + 8) & qmask) as usize) << 7)) as *const u8;
                                    unsafe { prfm_pldl1strm(pf_cqe.add(64)) };
                                    let cqe = (desc + ((head as usize) << 7)) as *mut u8;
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

                                let mut keep = n;
                                if rx_flow_ctrl && local_host_gen != 0 {
                                    let produced = disp_next_seq - 1;
                                    let mut avail_sp = ring_avail_space(produced, cached_host_cons, rx_cap);
                                    if avail_sp < (n as u64) {
                                        cached_host_cons = unsafe {
                                            load_u64_nc(bar_ring_ptr.add(bar4_rx_cons_offset(0)))
                                        };
                                        cnt.card_rx_cons_reloads += 1;
                                        avail_sp = ring_avail_space(produced, cached_host_cons, rx_cap);
                                    }
                                    if avail_sp < (n as u64) {
                                        keep = avail_sp as usize;
                                        for k in keep..n {
                                            freer.push(disp_ptrs[k] - data_off);
                                            cnt.card_rx_credit_drops += 1;
                                        }
                                        freer.flush();
                                    }
                                }

                                if keep > 0 {
                                    let w = disp_rr;
                                    disp_rr = if disp_rr + 1 >= n_w { 0 } else { disp_rr + 1 };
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
                                    let b = unsafe { &mut *ring.slots[(pgen as usize) & HANDOFF_RING_MASK].get() };
                                    b.base_rx_seq = disp_next_seq;
                                    b.count = keep as u64;
                                    for k in 0..keep {
                                        b.ptrs[k] = disp_ptrs[k];
                                    }
                                    disp_next_seq += keep as u64;
                                    let next_pgen = pgen + 1;
                                    disp_prod_gens[w] = next_pgen;
                                    b.ready_gen.store(next_pgen, Ordering::Release);
                                    ring.prod_gen.0.store(next_pgen, Ordering::Release);
                                }
                            }
                            if slow_hit {
                                cq.head = head;
                                cq.consume_slow_cqe(freer, use_direct);
                                freer.flush();
                            }
                            cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_rx0);
                        }

                        WorkerRole::PipeWorker(w) => {
                            let ring = &handoff_ref[w];
                            let b = unsafe { &*ring.slots[(worker_cons_gen as usize) & HANDOFF_RING_MASK].get() };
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
                                for p in 0..n.min(4) {
                                    unsafe { prfm_pldl1strm(local_ptrs[p] as *const u8) };
                                }
                                let do_wc = local_host_gen != 0 && !wc_ptr.is_null();
                                let mut emitted = 0u64;
                                for i in 0..n {
                                    if i + 4 < n {
                                        unsafe { prfm_pldl1strm(local_ptrs[i + 4] as *const u8) };
                                    }
                                    let p = local_ptrs[i];
                                    let words = unsafe { load64_4x_ldp(p as *const u8) };
                                    let my_rx = base_seq + (i as u64);
                                    let cell_opt = match rx_notify {
                                        RxNotify::FourBeat => check_and_pack_raw60_words(words, my_rx),
                                        RxNotify::BatchProd => check_and_pack_pristine_words(words, my_rx as u32),
                                        RxNotify::BatchProdRss => check_and_pack_pristine_words(words, 0),
                                    };
                                    if let Some(cell) = cell_opt {
                                        cnt.rpcs_in += 1;
                                        if do_wc {
                                            let dst = unsafe { wc_ptr.add(rx_ring_offset_masked(0, my_rx, rx_slot_mask)) };
                                            unsafe { store64_gathered(dst, &cell) };
                                            emitted += 1;
                                        }
                                    } else {
                                        let frame = unsafe { &*(p as *const [u8; RAW_PKT_BYTES]) };
                                        handle_slow_payload(frame, 0, probe_pool_ref, probe_txq_ref, &mut cnt);
                                    }
                                    freer.push(p - pipe_data_off);
                                }
                                if rx_notify != RxNotify::FourBeat && do_wc {
                                    let expect_prev = base_seq - 1;
                                    while sh_ref.one_ring_commit_seq.0.load(Ordering::Acquire) != expect_prev {
                                        if sh_ref.quit.load(Ordering::Relaxed) {
                                            break;
                                        }
                                        std::hint::spin_loop();
                                    }
                                    let new_prod = expect_prev + emitted;
                                    if emitted > 0 {
                                        unsafe { flush_prod_idx(wc_ptr, 0, new_prod, wc_fence) };
                                        cnt.prod_notifies += 1;
                                    }
                                    sh_ref.one_ring_commit_seq.0.store(new_prod, Ordering::Release);
                                }
                                freer.flush();
                                cnt.rx_busy_tsc += cntvct_inline().wrapping_sub(t_w0);
                            }
                        }

                        WorkerRole::Tx(_) => {
                            if mode == Mode::Direct && local_host_gen != 0 {
                                if let Some(emit) = vec4_opt.as_mut() {
                                    let subring_bytes = BAR4_TOTAL_RING_BYTES / n_bar4_lanes;
                                    let phys_slots = subring_bytes / bar4_stride;
                                    let ring_slots = effective_bar4_ring_slots(phys_slots, bar4_slots_cap);
                                    let ring_mask = ring_slots - 1;
                                    let drain_budget = emit.max_batch();
                                    let mut sweep_drained = 0usize;
                                    let mut flushed_now = false;

                                    if tx_fanin == 1 {
                                        let b = bar4_lane_start;
                                        let ring_va = unsafe { bar_ring_ptr.add(b * subring_bytes) };
                                        let ring_iova = bar4_iova + (b * subring_bytes) as u64;
                                        let mut bp = bar_pos[b];
                                        if tx_proto >= TX_PROTO_TOGGLE256_3STRB {
                                            let n_strb = if tx_proto == TX_PROTO_TOGGLE256_4STRB { 4usize } else { 3usize };
                                            let t_l0 = cntvct_inline();
                                            let mut added = 0u64;
                                            while emit.pending() < drain_budget {
                                                let idx0 = ((bp - 1) as usize) & ring_mask;
                                                let off0 = idx0 * bar4_stride;
                                                let p0 = unsafe { ring_va.add(off0) };
                                                let wt = unsafe { load_u32_nc(p0.add(252)) };
                                                let Some((phase, saved)) = check_toggle256_tail(wt, bp, ring_slots) else {
                                                    break;
                                                };
                                                let p_dep = unsafe { addr_dep_ptr(p0, wt) };
                                                let mut b = [0u8; 4];
                                                let mut all_ok = true;
                                                for k in 0..n_strb {
                                                    let v = unsafe { load_u8_nc(p_dep.add(TOGGLE256_OFFS[k])) };
                                                    b[k] = v;
                                                    if (v >> 7) != phase {
                                                        all_ok = false;
                                                    }
                                                }
                                                if !all_ok {
                                                    break;
                                                }
                                                for k in 0..n_strb {
                                                    let orig = (b[k] & 0x7f) | (((saved >> k) & 1) << 7);
                                                    unsafe { store_u8_nc(p_dep.add(TOGGLE256_OFFS[k]), orig) };
                                                }
                                                emit.push_60(ring_iova + off0 as u64);
                                                bp += 1;
                                                sweep_drained += 1;
                                                added += 1;
                                                if consec_hits == 0 && emit.pending() == 1 {
                                                    consec_hits = 1;
                                                    break;
                                                }
                                            }
                                            if added > 0 {
                                                cnt.rpcs_out += added;
                                                cnt.strb_pkts += added;
                                                let (pkts, calls, drops) = emit.flush();
                                                cnt.eth_tx_pkts += pkts;
                                                cnt.lmt_steorl_calls += calls;
                                                cnt.eth_tx_drops += drops;
                                                flushed_now = calls > 0;
                                                if added > 1 {
                                                    consec_hits = consec_hits.saturating_add(1);
                                                }
                                                cnt.tx_busy_tsc += cntvct_inline().wrapping_sub(t_l0);
                                            } else {
                                                consec_hits = 0;
                                            }
                                            bar_pos[b] = bp;
                                        } else {
                                            let tail_off = if tx_proto == TX_PROTO_TAIL252 { 252usize } else { 60usize };
                                            if !in_burst {
                                                let idx0 = ((bp - 1) as usize) & ring_mask;
                                                let off0 = idx0 * bar4_stride;
                                                let wt = unsafe { load_u32_nc(ring_va.add(off0 + tail_off)) };
                                                if wt == (bp as u32) {
                                                    let t_l0 = cntvct_inline();
                                                    emit.push_60(ring_iova + off0 as u64);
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
                                                let mut burst_added = 0u64;
                                                while emit.pending() < drain_budget {
                                                    let idx0 = ((bp - 1) as usize) & ring_mask;
                                                    let off0 = idx0 * bar4_stride;
                                                    let p0 = unsafe { ring_va.add(off0) };
                                                    let iova0 = ring_iova + off0 as u64;
                                                    let rem = drain_budget - emit.pending();
                                                    if bar4_stride == 256 && idx0 + 8 <= ring_slots && rem >= 8 {
                                                        let ws = unsafe { load_8x_u32_stride256(p0.add(252)) };
                                                        for j in 0..8usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 256) as u64);
                                                                bp += 1;
                                                                sweep_drained += 1;
                                                                burst_added += 1;
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else if bar4_stride == 256 && idx0 + 4 <= ring_slots && rem >= 4 {
                                                        let ws = unsafe { load_4x_u32_stride256(p0.add(252)) };
                                                        for j in 0..4usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 256) as u64);
                                                                bp += 1;
                                                                sweep_drained += 1;
                                                                burst_added += 1;
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else if bar4_stride == 128 && idx0 + 8 <= ring_slots && rem >= 8 {
                                                        let ws = unsafe { load_8x_u32_stride128(p0.add(60)) };
                                                        for j in 0..8usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 128) as u64);
                                                                bp += 1;
                                                                sweep_drained += 1;
                                                                burst_added += 1;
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
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else {
                                                        let wt = unsafe { load_u32_nc(p0.add(tail_off)) };
                                                        if wt == (bp as u32) {
                                                            emit.push_60(iova0);
                                                            bp += 1;
                                                            sweep_drained += 1;
                                                            burst_added += 1;
                                                        } else {
                                                            hit_miss = true;
                                                        }
                                                    }
                                                    if hit_miss || emit.is_full() {
                                                        break;
                                                    }
                                                }
                                                if burst_added > 0 {
                                                    cnt.rpcs_out += burst_added;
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
                                        }
                                        let tx_sub = bp - 1;
                                        if bidir_credit && !wc_ptr.is_null() {
                                            if flushed_now
                                                && credit_crossed_stride(tx_sub, last_bar4_credit_pushed[b], credit_stride)
                                                && credit_crossed_stride(tx_sub, last_fc_poll_bp[b], fc_poll_min_step)
                                            {
                                                last_fc_poll_bp[b] = tx_sub;
                                                let used = emit.live_sqbs();
                                                let safe = fc_safe_bar4_cons(
                                                    tx_sub,
                                                    used,
                                                    emit.sqes_per_sqb_log2(),
                                                    last_bar4_credit_pushed[b],
                                                );
                                                if credit_crossed_stride(safe, last_bar4_credit_pushed[b], credit_stride) {
                                                    unsafe { push_bar4_cons_wc(wc_ptr, b, safe) };
                                                    last_bar4_credit_pushed[b] = safe;
                                                    cnt.bar4_credit_pushes += 1;
                                                } else {
                                                    cnt.bar4_fc_defers += 1;
                                                }
                                            }
                                        } else if flushed_now && credit_crossed_stride(tx_sub, last_fc_poll_bp[b], 1024) {
                                            last_fc_poll_bp[b] = tx_sub;
                                            emit.wait_fc_ring_safe(ring_slots as u64, 512);
                                        }
                                    } else {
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
                                            let mut lane_got = 0usize;
                                            let lane_lim = (drain_budget - emit.pending()).min(32);
                                            if lane_lim == 0 {
                                                break;
                                            }
                                            let mut hit_miss = false;
                                            if tx_proto >= TX_PROTO_TOGGLE256_3STRB {
                                                let n_strb = if tx_proto == TX_PROTO_TOGGLE256_4STRB { 4usize } else { 3usize };
                                                while lane_got < lane_lim {
                                                    let idx0 = ((bp - 1) as usize) & ring_mask;
                                                    let off0 = idx0 * bar4_stride;
                                                    let p0 = unsafe { ring_va.add(off0) };
                                                    let wt = unsafe { load_u32_nc(p0.add(252)) };
                                                    let Some((phase, saved)) = check_toggle256_tail(wt, bp, ring_slots) else {
                                                        hit_miss = true;
                                                        break;
                                                    };
                                                    let p_dep = unsafe { addr_dep_ptr(p0, wt) };
                                                    let mut bb = [0u8; 4];
                                                    let mut all_ok = true;
                                                    for k in 0..n_strb {
                                                        let v = unsafe { load_u8_nc(p_dep.add(TOGGLE256_OFFS[k])) };
                                                        bb[k] = v;
                                                        if (v >> 7) != phase {
                                                            all_ok = false;
                                                        }
                                                    }
                                                    if !all_ok {
                                                        hit_miss = true;
                                                        break;
                                                    }
                                                    for k in 0..n_strb {
                                                        let orig = (bb[k] & 0x7f) | (((saved >> k) & 1) << 7);
                                                        unsafe { store_u8_nc(p_dep.add(TOGGLE256_OFFS[k]), orig) };
                                                    }
                                                    emit.push_60(ring_iova + off0 as u64);
                                                    bp += 1;
                                                    lane_got += 1;
                                                }
                                                if lane_got > 0 {
                                                    cnt.strb_pkts += lane_got as u64;
                                                }
                                            } else {
                                                let tail_off = if tx_proto == TX_PROTO_TAIL252 { 252usize } else { 60usize };
                                                if lane_prev_hits[b] == 0 {
                                                    let idx0 = ((bp - 1) as usize) & ring_mask;
                                                    let off0 = idx0 * bar4_stride;
                                                    if unsafe { load_u32_nc(ring_va.add(off0 + tail_off)) } == (bp as u32) {
                                                        emit.push_60(ring_iova + off0 as u64);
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
                                                    if bar4_stride == 256 && idx0 + 8 <= ring_slots && rem >= 8 {
                                                        let ws = unsafe { load_8x_u32_stride256(p0.add(252)) };
                                                        for j in 0..8usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 256) as u64);
                                                                bp += 1;
                                                                lane_got += 1;
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else if bar4_stride == 256 && idx0 + 4 <= ring_slots && rem >= 4 {
                                                        let ws = unsafe { load_4x_u32_stride256(p0.add(252)) };
                                                        for j in 0..4usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 256) as u64);
                                                                bp += 1;
                                                                lane_got += 1;
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else if bar4_stride == 128 && idx0 + 8 <= ring_slots && rem >= 8 {
                                                        let ws = unsafe { load_8x_u32_stride128(p0.add(60)) };
                                                        for j in 0..8usize {
                                                            if ws[j] == (bp as u32) {
                                                                emit.push_60(iova0 + (j * 128) as u64);
                                                                bp += 1;
                                                                lane_got += 1;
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
                                                                lane_got += 1;
                                                            } else {
                                                                hit_miss = true;
                                                                break;
                                                            }
                                                        }
                                                    } else if unsafe { load_u32_nc(p0.add(tail_off)) } == (bp as u32) {
                                                        emit.push_60(iova0);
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

                                        if flushed_now {
                                            if bidir_credit && !wc_ptr.is_null() {
                                                let mut used_opt: Option<u64> = None;
                                                let log2 = emit.sqes_per_sqb_log2();
                                                for b in bar4_lane_start..(bar4_lane_start + tx_fanin) {
                                                    let tx_sub = bar_pos[b] - 1;
                                                    if credit_crossed_stride(tx_sub, last_bar4_credit_pushed[b], credit_stride)
                                                        && credit_crossed_stride(tx_sub, last_fc_poll_bp[b], fc_poll_min_step)
                                                    {
                                                        last_fc_poll_bp[b] = tx_sub;
                                                        let used = *used_opt.get_or_insert_with(|| emit.live_sqbs());
                                                        let safe = fc_safe_bar4_cons(
                                                            tx_sub,
                                                            used,
                                                            log2,
                                                            last_bar4_credit_pushed[b],
                                                        );
                                                        if credit_crossed_stride(safe, last_bar4_credit_pushed[b], credit_stride) {
                                                            unsafe { push_bar4_cons_wc(wc_ptr, b, safe) };
                                                            last_bar4_credit_pushed[b] = safe;
                                                            cnt.bar4_credit_pushes += 1;
                                                        } else {
                                                            cnt.bar4_fc_defers += 1;
                                                        }
                                                    }
                                                }
                                            } else {
                                                let b0 = bar4_lane_start;
                                                let tx_sub0 = bar_pos[b0] - 1;
                                                if credit_crossed_stride(tx_sub0, last_fc_poll_bp[b0], 1024) {
                                                    last_fc_poll_bp[b0] = tx_sub0;
                                                    emit.wait_fc_ring_safe(ring_slots as u64, 512);
                                                }
                                            }
                                        }
                                    }

                                    if flushed_now && tx_delay_ticks > 0 {
                                        let target = cntvct_inline().wrapping_add(tx_delay_ticks);
                                        while cntvct_inline() < target {
                                            unsafe { std::arch::asm!("yield", options(nomem, nostack)) };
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
                                            let mut used_opt: Option<u64> = None;
                                            let log2 = emit.sqes_per_sqb_log2();
                                            let half_ring = (ring_slots as u64) / 2;
                                            for b in bar4_lane_start..(bar4_lane_start + tx_fanin) {
                                                let tx_sub = bar_pos[b] - 1;
                                                let pending = tx_sub.wrapping_sub(last_bar4_credit_pushed[b]);
                                                if pending >= credit_stride || pending >= half_ring {
                                                    let used = *used_opt.get_or_insert_with(|| emit.live_sqbs());
                                                    let safe = fc_safe_bar4_cons(
                                                        tx_sub,
                                                        used,
                                                        log2,
                                                        last_bar4_credit_pushed[b],
                                                    );
                                                    let min_step = if pending >= half_ring { 1u64 } else { credit_stride };
                                                    if credit_crossed_stride(safe, last_bar4_credit_pushed[b], min_step) {
                                                        unsafe { push_bar4_cons_wc(wc_ptr, b, safe) };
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
                    }
                }
            });
            Ok(())
        })?;

        Ok(())
    }
}
