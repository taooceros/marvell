//! MRV-265 unified CN106 card-side multi-scheme benchmark (aarch64, root).
//!
//! Enforces:
//!   - `bar4_mair.ko` with `enable_custom_mair=0` (zero `MAIR_EL1` modification)
//!   - MRV-26 BAR4 slot-15 lease (`10.10.0.2:7526`) + automatic slot restore on exit
//!   - `pem_wc.ko` outbound regions strictly within `248..=255`
//!   - 4x real CN106 `DPI FromHost` VFs (`0000:06:00.1-.4`) for 1-4 KiB payloads
//!   - Optional CN106 native `RVU_SSO` (`0002:07:00.0`) hardware `ATOMIC -> ORDERED` engine
//!   - Optional `eth0` (`0002:02:00.0`) real `NIX_SEND_SG_S (df=1, LDD)` / `STEORL` TX commit
//!   - 100.0% non-multiplexed Card PMU (8 TAD + 6 PMUv3/core + 6x2 DDR5 channels)

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv265_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::arch::aarch64::{uint64x2_t, vgetq_lane_u64};
    use std::arch::asm;
    use std::collections::VecDeque;
    use std::error::Error;
    use std::ffi::{CStr, CString};
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::raw::{c_char, c_void};
    use std::os::unix::fs::FileExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk_sys as ffi;
    use mrv265::{
        CELL_STRIDE, CREDIT_LINE_OFFSET, CreditCell, DMA_SLOT_BYTES, DOORBELL_OFFSET, MAX_CARD_CORES,
        MAX_FLOWS, OP_DMA, OP_INLINE, OP_WB_SPAN, REPLY_RING_SLOTS, REPLY_SLOT_STRIDE,
        ReqCell, SLOT_BYTES, SPLIT_NC_BYTES, ZC_PAYLOAD_OFFSET, ZC_PAYLOAD_SLOTS,
        ZC_PAYLOAD_STRIDE, make_reply_cell, payload_tag, unpack_meta8_desc, unpack_req_meta,
    };
    use testbed::bar4_nc::{Bar4NcMapping, Bar4SplitMapping};
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::pmu::{PerfCounter, PerfSample};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Scheme {
        S0Base,
        S0b1c4dpi,
        S1NeonRob,
        S2ArgonEpoch16,
        S3Argon8in1,
        S4CarbonNcWb,
        S5CarbonRevhead,
        S6HwSso,
        DStatic4,
        DHolFifo,
        DHolWflow,
        DHolIndma,
        DHol6plus2,
        DHolSso,
    }

    impl Scheme {
        fn as_str(self) -> &'static str {
            match self {
                Self::S0Base => "s0-base",
                Self::S0b1c4dpi => "s0b-1c-4dpi",
                Self::S1NeonRob => "s1-neon-rob",
                Self::S2ArgonEpoch16 => "s2-argon-epoch16",
                Self::S3Argon8in1 => "s3-argon-8in1",
                Self::S4CarbonNcWb => "s4-carbon-nc-wb",
                Self::S5CarbonRevhead => "s5-carbon-revhead",
                Self::S6HwSso => "s6-hw-sso",
                Self::DStatic4 => "d-static4",
                Self::DHolFifo => "d-hol-fifo",
                Self::DHolWflow => "d-hol-wflow",
                Self::DHolIndma => "d-hol-indma",
                Self::DHol6plus2 => "d-hol-6plus2",
                Self::DHolSso => "d-hol-sso",
            }
        }
        fn uses_sso(self) -> bool {
            matches!(self, Self::S6HwSso | Self::DHolSso)
        }
        fn uses_split_map(self) -> bool {
            matches!(self, Self::S4CarbonNcWb)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkMode {
        Oneway,
        Closed,
        Hol,
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum)]
        scheme: Scheme,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        #[arg(long, default_value_t = 4)]
        cores: usize,
        #[arg(long, default_value_t = 64)]
        msg_bytes: u16,
        /// Issue `dc civac` on consumed WB arena lines in `s4-carbon-nc-wb`.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        wb_civac: bool,
        /// Enable real `eth0` (`0002:02:00.0`) TX emission at commit point (`NIX_SEND_SG_S df=1` / `STEORL`).
        #[arg(long)]
        with_eth0: bool,
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        #[arg(long, default_value = "0000:06:00.1,0000:06:00.2,0000:06:00.3,0000:06:00.4")]
        dma_devs: String,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_dev: String,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        control: String,
        #[arg(long, default_value = "10.10.0.2:7527")]
        rpc: String,
        #[arg(long, default_value_t = 64)]
        credit_step: u64,
        #[arg(long)]
        restore: bool,
    }

    // -------------------------------------------------------------------------
    // ARM64 MT_NORMAL_NC load & WB dc civac primitives
    // -------------------------------------------------------------------------
    #[inline(always)]
    unsafe fn load_64b_ldpq(at: *const u8) -> [u64; 8] {
        let (q0, q1, q2, q3): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        unsafe {
            asm!(
                "ldp {q0:q}, {q1:q}, [{p}, #0]",
                "ldp {q2:q}, {q3:q}, [{p}, #32]",
                p = in(reg) at,
                q0 = out(vreg) q0,
                q1 = out(vreg) q1,
                q2 = out(vreg) q2,
                q3 = out(vreg) q3,
                options(nostack, preserves_flags),
            );
            [
                vgetq_lane_u64::<0>(q0),
                vgetq_lane_u64::<1>(q0),
                vgetq_lane_u64::<0>(q1),
                vgetq_lane_u64::<1>(q1),
                vgetq_lane_u64::<0>(q2),
                vgetq_lane_u64::<1>(q2),
                vgetq_lane_u64::<0>(q3),
                vgetq_lane_u64::<1>(q3),
            ]
        }
    }

    #[inline(always)]
    unsafe fn load_4x64b_ldpq(
        p0: *const u8,
        p1: *const u8,
        p2: *const u8,
        p3: *const u8,
    ) -> [[u64; 8]; 4] {
        let (q0, q1, q2, q3): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q4, q5, q6, q7): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q8, q9, q10, q11): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q12, q13, q14, q15): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        unsafe {
            asm!(
                "ldp {q0:q}, {q1:q}, [{p0}, #0]",
                "ldp {q2:q}, {q3:q}, [{p0}, #32]",
                "ldp {q4:q}, {q5:q}, [{p1}, #0]",
                "ldp {q6:q}, {q7:q}, [{p1}, #32]",
                "ldp {q8:q}, {q9:q}, [{p2}, #0]",
                "ldp {q10:q}, {q11:q}, [{p2}, #32]",
                "ldp {q12:q}, {q13:q}, [{p3}, #0]",
                "ldp {q14:q}, {q15:q}, [{p3}, #32]",
                p0 = in(reg) p0, p1 = in(reg) p1, p2 = in(reg) p2, p3 = in(reg) p3,
                q0 = out(vreg) q0, q1 = out(vreg) q1, q2 = out(vreg) q2, q3 = out(vreg) q3,
                q4 = out(vreg) q4, q5 = out(vreg) q5, q6 = out(vreg) q6, q7 = out(vreg) q7,
                q8 = out(vreg) q8, q9 = out(vreg) q9, q10 = out(vreg) q10, q11 = out(vreg) q11,
                q12 = out(vreg) q12, q13 = out(vreg) q13, q14 = out(vreg) q14, q15 = out(vreg) q15,
                options(nostack, preserves_flags),
            );
            [
                [vgetq_lane_u64::<0>(q0), vgetq_lane_u64::<1>(q0), vgetq_lane_u64::<0>(q1), vgetq_lane_u64::<1>(q1), vgetq_lane_u64::<0>(q2), vgetq_lane_u64::<1>(q2), vgetq_lane_u64::<0>(q3), vgetq_lane_u64::<1>(q3)],
                [vgetq_lane_u64::<0>(q4), vgetq_lane_u64::<1>(q4), vgetq_lane_u64::<0>(q5), vgetq_lane_u64::<1>(q5), vgetq_lane_u64::<0>(q6), vgetq_lane_u64::<1>(q6), vgetq_lane_u64::<0>(q7), vgetq_lane_u64::<1>(q7)],
                [vgetq_lane_u64::<0>(q8), vgetq_lane_u64::<1>(q8), vgetq_lane_u64::<0>(q9), vgetq_lane_u64::<1>(q9), vgetq_lane_u64::<0>(q10), vgetq_lane_u64::<1>(q10), vgetq_lane_u64::<0>(q11), vgetq_lane_u64::<1>(q11)],
                [vgetq_lane_u64::<0>(q12), vgetq_lane_u64::<1>(q12), vgetq_lane_u64::<0>(q13), vgetq_lane_u64::<1>(q13), vgetq_lane_u64::<0>(q14), vgetq_lane_u64::<1>(q14), vgetq_lane_u64::<0>(q15), vgetq_lane_u64::<1>(q15)],
            ]
        }
    }

    #[inline(always)]
    unsafe fn dc_civac(p: *const u8) {
        unsafe { asm!("dc civac, {p}", p = in(reg) p, options(nostack, preserves_flags)) };
    }

    #[inline(always)]
    fn words_to_req(w: [u64; 8]) -> ReqCell {
        ReqCell {
            seq: w[0],
            tsc: w[1],
            meta: w[2],
            flow_seq: w[3],
            arg0: w[4],
            arg1: w[5],
            tag: w[6],
            tail_seq: w[7],
        }
    }

    #[inline(always)]
    fn verify_req(c: &ReqCell) -> bool {
        if c.seq == 0 || c.seq != c.tail_seq {
            return false;
        }
        let (fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
        if op == OP_DMA && c.arg1 != c.seq {
            return false;
        }
        c.tag == payload_tag(c.seq, fid, mbytes)
    }
    #[inline(always)]
    unsafe fn read_256b_extra_lines(base: *const u8, seq: u64) -> bool {
        // Lines 1, 2, 3 immediately follow line 0 inside a 256 B slot.
        // Retry briefly if an incoming 256 B WC burst is still landing on MT_NORMAL_NC.
        for _ in 0..16 {
            let l1 = unsafe { load_64b_ldpq(base.add(64)) };
            let l2 = unsafe { load_64b_ldpq(base.add(128)) };
            let l3 = unsafe { load_64b_ldpq(base.add(192)) };
            if l1[0] == seq && l2[0] == seq && l3[7] == seq {
                return true;
            }
            std::sync::atomic::fence(Ordering::Acquire);
        }
        false
    }

    // -------------------------------------------------------------------------
    // 100.0% non-multiplexed CN106 PMU (8 TAD + 6 PMUv3/core + 6x2 DDR5)
    // -------------------------------------------------------------------------
    fn read_sysfs_u32(path: &str) -> Result<u32, String> {
        let s = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let tok = s.trim().split(&[',', '-'][..]).next().unwrap_or("");
        tok.parse::<u32>()
            .map_err(|e| format!("parse {path} ({tok:?}): {e}"))
    }

    const TAD_EVENTS: &[(&str, u64)] = &[
        ("tad_req_msh_in_any", 0x01),
        ("tad_rsp_msh_out_retry_mn", 0x11),
        ("tad_req_msh_out_dss_rd", 0x0c),
        ("tad_req_msh_out_dss_wr", 0x0d),
        ("tad_snp_msh_out_any", 0x14),
        ("tad_snp_msh_out_exlmn", 0x16),
        ("tad_hit_any", 0x1f),
        ("tad_req_occ", 0x24),
    ];

    const CORE_EVENTS: &[(&str, u64)] = &[
        ("cpu_cycles", 0x0011),
        ("inst_retired", 0x0008),
        ("l1d_cache_refill", 0x0003),
        ("l2d_cache_refill", 0x0017),
        ("l2d_cache_inval", 0x0058),
        ("mem_access", 0x0013),
    ];

    struct CardPmu {
        tad: Vec<(&'static str, PerfCounter)>,
        cores: Vec<(usize, Vec<(&'static str, PerfCounter)>)>,
    }

    struct CardPmuSnap {
        t: Instant,
        tad: Vec<PerfSample>,
        cores: Vec<Vec<PerfSample>>,
    }

    impl CardPmu {
        fn open(cpus: &[usize]) -> Result<Self, String> {
            let tad_type = read_sysfs_u32("/sys/bus/event_source/devices/tad/type")?;
            let tad_cpu = read_sysfs_u32("/sys/bus/event_source/devices/tad/cpumask")? as i32;
            let mut tad = Vec::new();
            for &(name, cfg) in TAD_EVENTS {
                tad.push((
                    name,
                    PerfCounter::open_cpu_raw(tad_type, cfg, 0, tad_cpu)
                        .map_err(|e| format!("tad {name}: {e}"))?,
                ));
            }
            let core_type = read_sysfs_u32("/sys/bus/event_source/devices/armv8_pmuv3/type")?;
            let mut cores = Vec::new();
            for &cpu in cpus {
                let mut v = Vec::new();
                for &(name, cfg) in CORE_EVENTS {
                    v.push((
                        name,
                        PerfCounter::open_cpu_raw(core_type, cfg, 0, cpu as i32)
                            .map_err(|e| format!("cpu{cpu} {name}: {e}"))?,
                    ));
                }
                cores.push((cpu, v));
            }
            Ok(Self { tad, cores })
        }

        fn snap(&self) -> Result<CardPmuSnap, String> {
            let t = Instant::now();
            let mut tad = Vec::with_capacity(self.tad.len());
            for (n, c) in &self.tad {
                tad.push(c.read().map_err(|e| format!("tad {n}: {e}"))?);
            }
            let mut cores = Vec::with_capacity(self.cores.len());
            for (cpu, cs) in &self.cores {
                let mut v = Vec::with_capacity(cs.len());
                for (n, c) in cs {
                    v.push(c.read().map_err(|e| format!("cpu{cpu} {n}: {e}"))?);
                }
                cores.push(v);
            }
            Ok(CardPmuSnap { t, tad, cores })
        }

        fn delta_json(&self, a: &CardPmuSnap, b: &CardPmuSnap) -> (String, f64) {
            let dt = b.t.duration_since(a.t).as_secs_f64().max(1e-9);
            let mut min_pct = 100.0_f64;
            let mut tad_kv = Vec::new();
            for (i, (name, _)) in self.tad.iter().enumerate() {
                let d = b.tad[i].delta_since(a.tad[i]);
                let pct = d.running_ratio() * 100.0;
                if pct < min_pct {
                    min_pct = pct;
                }
                tad_kv.push(format!("\"{name}\":{}", d.value));
            }
            let mut s_cyc = 0u64;
            let mut s_ins = 0u64;
            let mut s_l1r = 0u64;
            let mut s_l2r = 0u64;
            let mut s_l2i = 0u64;
            let mut s_mem = 0u64;
            for (ci, (_, cs)) in self.cores.iter().enumerate() {
                for (ei, (name, _)) in cs.iter().enumerate() {
                    let d = b.cores[ci][ei].delta_since(a.cores[ci][ei]);
                    let pct = d.running_ratio() * 100.0;
                    if pct < min_pct {
                        min_pct = pct;
                    }
                    match *name {
                        "cpu_cycles" => s_cyc += d.value,
                        "inst_retired" => s_ins += d.value,
                        "l1d_cache_refill" => s_l1r += d.value,
                        "l2d_cache_refill" => s_l2r += d.value,
                        "l2d_cache_inval" => s_l2i += d.value,
                        "mem_access" => s_mem += d.value,
                        _ => {}
                    }
                }
            }
            let ncores = self.cores.len().max(1) as f64;
            let avg_ghz = (s_cyc as f64 / ncores / dt) / 1e9;
            let json = format!(
                "{{\"dt_s\":{dt:.6},\"min_running_pct\":{min_pct:.3},\"avg_ghz\":{avg_ghz:.3},\"cpu_cycles\":{s_cyc},\"inst_retired\":{s_ins},\"l1d_refill\":{s_l1r},\"l2d_refill\":{s_l2r},\"l2d_inval\":{s_l2i},\"mem_access\":{s_mem},{}}}",
                tad_kv.join(",")
            );
            (json, min_pct)
        }
    }

    fn dpdk_err() -> String {
        unsafe {
            let e = ffi::dpdk_sys_errno();
            let s = ffi::rte_strerror(e);
            if s.is_null() {
                format!("rte_errno={e}")
            } else {
                format!("rte_errno={e} ({})", CStr::from_ptr(s).to_string_lossy())
            }
        }
    }

    fn virt_to_phys(va: usize) -> Result<u64, Box<dyn Error>> {
        let page_sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize };
        let f = File::open("/proc/self/pagemap")?;
        let mut buf = [0u8; 8];
        f.read_exact_at(&mut buf, ((va / page_sz) * 8) as u64)?;
        let entry = u64::from_le_bytes(buf);
        if (entry >> 63) == 0 {
            return Err(format!("va {va:#x} not present in pagemap").into());
        }
        let pfn = entry & ((1u64 << 55) - 1);
        Ok((pfn * page_sz as u64) + (va % page_sz) as u64)
    }

    fn init_eal() -> Result<Vec<String>, Box<dyn Error>> {
        let raw: Vec<String> = std::env::args().collect();
        let split = raw.iter().position(|a| a == "--").unwrap_or(raw.len());
        let eal_args = &raw[..split];
        let cstrings: Vec<CString> = eal_args
            .iter()
            .map(|s| CString::new(s.as_str()).unwrap())
            .collect();
        let mut ptrs: Vec<*mut c_char> = cstrings
            .iter()
            .map(|c| c.as_ptr() as *mut c_char)
            .collect();
        let rc = unsafe { ffi::rte_eal_init(ptrs.len() as i32, ptrs.as_mut_ptr()) };
        if rc < 0 {
            return Err(format!("rte_eal_init failed: {}", dpdk_err()).into());
        }
        let mut app_args = vec![raw[0].clone()];
        if split < raw.len() {
            app_args.extend_from_slice(&raw[split + 1..]);
        }
        Ok(app_args)
    }

    fn worker_lcores(want: usize) -> Result<Vec<u32>, Box<dyn Error>> {
        let mut lcores = Vec::new();
        let mut lc = unsafe { ffi::rte_get_next_lcore(u32::MAX, 1, 0) };
        while lc < unsafe { ffi::dpdk_sys_max_lcore() } && lcores.len() < want {
            lcores.push(lc);
            lc = unsafe { ffi::rte_get_next_lcore(lc, 1, 0) };
        }
        if lcores.len() < want {
            return Err(format!("need {want} worker lcores, only {} available", lcores.len()).into());
        }
        Ok(lcores)
    }

    // -------------------------------------------------------------------------
    // Shared synchronization & per-worker stats (128 B cache-line isolated)
    // -------------------------------------------------------------------------
    #[repr(align(128))]
    struct AlignedAtomic(AtomicU64);

    #[repr(align(128))]
    struct WorkerStats {
        taken: AtomicU64,
        empty_polls: AtomicU64,
        corrupt: AtomicU64,
        partial: AtomicU64,
        ooo: AtomicU64,
        dma_pkts: AtomicU64,
        bypass_pkts: AtomicU64,
        eth_pkts: AtomicU64,
    }
    impl WorkerStats {
        fn new() -> Self {
            Self {
                taken: AtomicU64::new(0),
                empty_polls: AtomicU64::new(0),
                corrupt: AtomicU64::new(0),
                partial: AtomicU64::new(0),
                ooo: AtomicU64::new(0),
                dma_pkts: AtomicU64::new(0),
                bypass_pkts: AtomicU64::new(0),
                eth_pkts: AtomicU64::new(0),
            }
        }
        fn reset(&self) {
            self.taken.store(0, Ordering::Relaxed);
            self.empty_polls.store(0, Ordering::Relaxed);
            self.corrupt.store(0, Ordering::Relaxed);
            self.partial.store(0, Ordering::Relaxed);
            self.ooo.store(0, Ordering::Relaxed);
            self.dma_pkts.store(0, Ordering::Relaxed);
            self.bypass_pkts.store(0, Ordering::Relaxed);
            self.eth_pkts.store(0, Ordering::Relaxed);
        }
    }

    /// Neon MRV-258 `#comment-981df428` shared Normal-WB ROB entry (deliberately compact 64 B,
    /// matching Neon's design so we empirically measure its true `0x58` L2 inval & `EXLMN` cost).
    #[repr(C, align(64))]
    struct NeonRobEntry {
        ready: AtomicU64,
        seq: u64,
        tsc: u64,
        flow_id: u64,
        flow_seq: u64,
        tag: u64,
        pad0: u64,
        pad1: u64,
    }

    const NEON_ROB_SLOTS: usize = 4096;
    const NEON_ROB_MASK: usize = NEON_ROB_SLOTS - 1;

    struct SharedState {
        scheme: Scheme,
        work_mode: WorkMode,
        nb_workers: usize,
        msg_bytes: u16,
        wb_civac: bool,
        credit_step: u64,
        nc_ptr: *mut u8,
        wb_ptr: *mut u8, // non-null for S4CarbonNcWb (`[SPLIT_NC_BYTES .. 4 MiB)`)
        bar4_iova: u64,
        hdr_iova: u64,
        with_eth0: bool,
        #[allow(dead_code)] eth_port: u16,
        txq0: ffi::dpdk_sys_cn10k_txq_info,
        dma_devs: Vec<i16>,
        sso_dev_id: u8,
        sso_ws_bases: Vec<u64>,
        active: AtomicBool,
        stop: AtomicBool,
        run_gen: AtomicU64,
        // Per-worker outbound WC base pointers (updated on ATTACH)
        out_ptrs: [AtomicU64; MAX_CARD_CORES],
        // Global ordering / epoch / ticket state (128 B cache-line isolated)
        commit_idx: AlignedAtomic,
        tx_epoch: AlignedAtomic,
        open_epoch: AlignedAtomic,
        commit_ticket: AlignedAtomic,
        neon_dispatch_seq: AlignedAtomic,
        neon_chunk_token: AlignedAtomic,
        // Per-flow strict monotonic sequence audit (128 B padded? Keep compact u64 atomic per flow
        // ONLY touched inside serialized commit or per-flow owner so zero false sharing in single-flow!)
        flow_expected: Vec<AlignedAtomic>,
        neon_rob: Vec<NeonRobEntry>,
        stats: Vec<WorkerStats>,
    }
    unsafe impl Send for SharedState {}
    unsafe impl Sync for SharedState {}

    impl SharedState {
        fn reset_run(&self) {
            self.commit_idx.0.store(0, Ordering::Relaxed);
            self.tx_epoch.0.store(0, Ordering::Relaxed);
            self.open_epoch.0.store(0, Ordering::Relaxed);
            self.commit_ticket.0.store(0, Ordering::Relaxed);
            self.neon_dispatch_seq.0.store(0, Ordering::Relaxed);
            self.neon_chunk_token.0.store(0, Ordering::Relaxed);
            for f in &self.flow_expected {
                f.0.store(1, Ordering::Relaxed);
            }
            for e in &self.neon_rob {
                e.ready.store(0, Ordering::Relaxed);
            }
            for s in &self.stats {
                s.reset();
            }
        }
    }

    struct WorkerArg {
        shared: Arc<SharedState>,
        wid: usize,
        lcore_id: u32,
        dma_buf_va: *mut u8,
        dma_buf_iova: u64,
    }
    unsafe impl Send for WorkerArg {}
    unsafe impl Sync for WorkerArg {}

    /// Emit 1 verified packet at the strict commit point:
    ///   - verifies strict per-flow monotonic sequence (`ooo == 0`)
    ///   - in `Closed`/`Hol`: writes verified 64 B `ReplyCell` to worker's dedicated host WC ring
    ///   - in `Oneway`: writes periodic 64 B `CreditCell` every `credit_step`
    ///   - if `--with-eth0`: fires `STEORL` (`vec4` or `sg2` zero-copy!) onto `SQ[0]`!
    struct CommitSink<'a> {
        shared: &'a SharedState,
        wid: usize,
        lmt_id: u16,
        out_base: *mut u8,
        reply_idx: u64,
        credit_acc: u64,
        credit_total: u64,
        // Batch buffer for eth0 STEORL
        eth_iovas: [u64; 32],
        eth_lens: [u16; 32],
        eth_hdr_iovas: [u64; 32],
        eth_hdr_lens: [u16; 32],
        eth_pay_iovas: [u64; 32],
        eth_pay_lens: [u16; 32],
        eth_n: usize,
        eth_sg2: bool,
    }

    impl<'a> CommitSink<'a> {
        fn new(shared: &'a SharedState, wid: usize, lcore_id: u32, eth_sg2: bool) -> Self {
            let out_base = shared.out_ptrs[wid].load(Ordering::Acquire) as *mut u8;
            let mut eth_hdr_iovas = [0u64; 32];
            for i in 0..32 {
                eth_hdr_iovas[i] = shared.hdr_iova + ((i * 128) as u64);
            }
            Self {
                shared,
                wid,
                lmt_id: (lcore_id as u16) << 5,
                out_base,
                reply_idx: 0,
                credit_acc: 0,
                credit_total: 0,
                eth_iovas: [0; 32],
                eth_lens: [60; 32],
                eth_hdr_iovas,
                eth_hdr_lens: [42; 32],
                eth_pay_iovas: [0; 32],
                eth_pay_lens: [18; 32],
                eth_n: 0,
                eth_sg2,
            }
        }

        #[inline(always)]
        fn flush_eth(&mut self) {
            if !self.shared.with_eth0 || self.eth_n == 0 {
                self.eth_n = 0;
                return;
            }
            let n = self.eth_n as u16;
            while unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&self.shared.txq0) } < (n as i64 + 128) {
                if !self.shared.active.load(Ordering::Relaxed) {
                    self.eth_n = 0;
                    return;
                }
            }
            let prep = unsafe {
                if self.eth_sg2 {
                    ffi::dpdk_sys_cn10k_prep_sg2_df1(
                        &self.shared.txq0,
                        self.lmt_id,
                        self.eth_hdr_iovas.as_ptr(),
                        self.eth_hdr_lens.as_ptr(),
                        self.eth_pay_iovas.as_ptr(),
                        self.eth_pay_lens.as_ptr(),
                        n,
                    )
                } else {
                    ffi::dpdk_sys_cn10k_prep_vec4_df1(
                        &self.shared.txq0,
                        self.lmt_id,
                        self.eth_iovas.as_ptr(),
                        self.eth_lens.as_ptr(),
                        n,
                    )
                }
            };
            unsafe { ffi::dpdk_sys_cn10k_fire_prepared(&prep) };
            self.shared.stats[self.wid].eth_pkts.fetch_add(n as u64, Ordering::Relaxed);
            self.eth_n = 0;
        }

        #[inline(always)]
        fn commit_one(
            &mut self,
            seq: u64,
            tsc: u64,
            flow_id: u16,
            flow_seq: u64,
            tag: u64,
            flags: u64,
            bar4_pay_iova: u64,
            wire_len: u16,
        ) {
            let fidx = (flow_id as usize) & (MAX_FLOWS - 1);
            let exp = self.shared.flow_expected[fidx].0.swap(flow_seq + 1, Ordering::Relaxed);
            if exp != flow_seq {
                self.shared.stats[self.wid].ooo.fetch_add(1, Ordering::Relaxed);
            }
            self.shared.stats[self.wid].taken.fetch_add(1, Ordering::Relaxed);

            if self.shared.with_eth0 {
                let l2_len = wire_len.saturating_sub(4).max(60);
                if self.eth_sg2 {
                    self.eth_pay_iovas[self.eth_n] = bar4_pay_iova;
                    self.eth_pay_lens[self.eth_n] = l2_len.saturating_sub(42).max(18);
                } else {
                    self.eth_iovas[self.eth_n] = bar4_pay_iova;
                    self.eth_lens[self.eth_n] = l2_len;
                }
                self.eth_n += 1;
                if self.eth_n == 32 {
                    self.flush_eth();
                }
            }

            if !self.out_base.is_null() {
                match self.shared.work_mode {
                    WorkMode::Closed | WorkMode::Hol => {
                        let cidx = self.shared.commit_idx.0.fetch_add(1, Ordering::Relaxed) + 1;
                        let r = make_reply_cell(seq, tsc, flow_id, flow_seq, cidx, tag, flags);
                        let words: [u64; 8] = unsafe { std::mem::transmute(r) };
                        // Write to unified global commit-ordered reply ring via THIS worker's own OutboundWindow!
                        let slot = ((cidx - 1) as usize) & (REPLY_RING_SLOTS - 1);
                        let dst = unsafe { self.out_base.add(slot * REPLY_SLOT_STRIDE) };
                        unsafe { store64_gathered(dst, &words) };
                        self.reply_idx += 1;
                    }
                    WorkMode::Oneway => {
                        self.credit_acc += 1;
                        self.credit_total += 1;
                        if self.credit_acc >= self.shared.credit_step {
                            self.flush_credit();
                        }
                    }
                }
            }
        }

        #[inline(always)]
        fn flush_credit(&mut self) {
            if self.shared.work_mode == WorkMode::Oneway && self.credit_acc > 0 && !self.out_base.is_null() {
                let c = CreditCell {
                    val: self.credit_total,
                    aux: self.wid as u64,
                    pad: [0; 5],
                    tail_val: self.credit_total,
                };
                let words: [u64; 8] = unsafe { std::mem::transmute(c) };
                let dst = unsafe { self.out_base.add(CREDIT_LINE_OFFSET + self.wid * 128) };
                unsafe { store64_gathered(dst, &words) };
                self.credit_acc = 0;
            }
        }
    }

    /// Blocking synchronous 1-pkt DPI FromHost read on `vf`, verifying head & tail seq.
    #[inline(always)]
    fn dma_read_sync(
        vf: i16,
        host_iova: u64,
        card_va: *mut u8,
        card_iova: u64,
        len: u32,
        expected_seq: u64,
    ) -> bool {
        let rc = unsafe { ffi::rte_dma_copy(vf, 0, host_iova, card_iova, len, 0) };
        if rc < 0 {
            return false;
        }
        if unsafe { ffi::rte_dma_submit(vf, 0) } < 0 {
            return false;
        }
        let mut last_idx = 0u16;
        let mut has_err = false;
        while unsafe { ffi::rte_dma_completed(vf, 0, 1, &mut last_idx, &mut has_err) } == 0 {
            std::hint::spin_loop();
        }
        if has_err {
            return false;
        }
        let head = unsafe { ptr::read_volatile(card_va as *const u64) };
        let tail = unsafe { ptr::read_volatile(card_va.add(len as usize - 8) as *const u64) };
        head == expected_seq && tail == expected_seq
    }

    // -------------------------------------------------------------------------
    // Worker Loops for ALL Schemes (S0..S6 + D_static4 + D_hol_*)
    // -------------------------------------------------------------------------
    fn run_s0_base(arg: &WorkerArg) {
        let sh = &arg.shared;
        if arg.wid != 0 {
            return;
        }
        let stride = if sh.msg_bytes == 256 { 256 } else { CELL_STRIDE };
        let ring_slots = if sh.msg_bytes == 256 { 2048usize } else { 4096usize };
        let mask = ring_slots - 1;
        let vf_cnt = if sh.scheme == Scheme::S0b1c4dpi { sh.dma_devs.len().min(4) } else { 1 };
        let mut sink = CommitSink::new(sh, 0, arg.lcore_id, false);
        let mut expected_seq = 1u64;

        // Pipelined async DPI queue (depth 64) so BOTH 1-VF and 4-VF saturate PCIe Gen5x4!
        struct PendingDma {
            vf: i16,
            slot: usize,
            req: ReqCell,
            fid: u16,
            mbytes: u16,
        }
        let mut pend: VecDeque<PendingDma> = VecDeque::with_capacity(64);
        let mut dma_slot_next = 0usize;
        let mut vf_inflight = [0usize; 4];

        while sh.active.load(Ordering::Relaxed) {
            // Reap head of pipelined DPI queue in strict FIFO order!
            while let Some(front) = pend.front() {
                let mut last_idx = 0u16;
                let mut err = false;
                let done = unsafe { ffi::rte_dma_completed(front.vf, 0, 1, &mut last_idx, &mut err) };
                if done == 0 {
                    break;
                }
                let p = pend.pop_front().unwrap();
                let vfi = sh.dma_devs.iter().position(|&d| d == p.vf).unwrap_or(0);
                vf_inflight[vfi] = vf_inflight[vfi].saturating_sub(1);
                let va = unsafe { arg.dma_buf_va.add(p.slot * DMA_SLOT_BYTES) };
                let head = unsafe { ptr::read_volatile(va as *const u64) };
                let tail = unsafe { ptr::read_volatile(va.add(p.mbytes as usize - 8) as *const u64) };
                if err || head != p.req.seq || tail != p.req.seq {
                    sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                sh.stats[0].dma_pkts.fetch_add(1, Ordering::Relaxed);
                sink.commit_one(p.req.seq, p.req.tsc, p.fid, p.req.flow_seq, p.req.tag, 1, arg.dma_buf_iova + (p.slot * DMA_SLOT_BYTES) as u64, p.mbytes);
                if sh.work_mode == WorkMode::Closed {
                    sink.flush_eth();
                }
            }

            if pend.len() >= 48 {
                continue;
            }

            let idx = ((expected_seq - 1) as usize) & mask;
            let p = unsafe { sh.nc_ptr.add(idx * stride) };
            let w = unsafe { load_64b_ldpq(p) };
            if w[0] != expected_seq {
                sh.stats[0].empty_polls.fetch_add(1, Ordering::Relaxed);
                sink.flush_eth();
                sink.flush_credit();
                continue;
            }
            if w[7] != expected_seq {
                sh.stats[0].partial.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let c = words_to_req(w);
            if !verify_req(&c) {
                sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
            }
            let (fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
            expected_seq += 1;

            if op == OP_DMA {
                let vfi = ((c.seq - 1) as usize) % vf_cnt;
                let vf = sh.dma_devs[vfi];
                let dslot = dma_slot_next & 255;
                dma_slot_next += 1;
                let dst_iova = arg.dma_buf_iova + (dslot * DMA_SLOT_BYTES) as u64;
                let rc = unsafe { ffi::rte_dma_copy(vf, 0, c.arg0, dst_iova, mbytes as u32, 0) };
                if rc < 0 || unsafe { ffi::rte_dma_submit(vf, 0) } < 0 {
                    sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                vf_inflight[vfi] += 1;
                pend.push_back(PendingDma { vf, slot: dslot, req: c, fid, mbytes });
            } else {
                if mbytes == 256 && !unsafe { read_256b_extra_lines(p, c.seq) } {
                    sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                // Drain any pending DMA first if mixed
                while let Some(front) = pend.front() {
                    let mut last_idx = 0u16;
                    let mut err = false;
                    if unsafe { ffi::rte_dma_completed(front.vf, 0, 1, &mut last_idx, &mut err) } == 0 {
                        continue;
                    }
                    let pd = pend.pop_front().unwrap();
                    sink.commit_one(pd.req.seq, pd.req.tsc, pd.fid, pd.req.flow_seq, pd.req.tag, 1, arg.dma_buf_iova + (pd.slot * DMA_SLOT_BYTES) as u64, pd.mbytes);
                }
                sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (idx * stride) as u64, mbytes);
                if sh.work_mode == WorkMode::Closed {
                    sink.flush_eth();
                }
            }
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    /// Neon MRV-258 `#comment-981df428`:
    /// Leader polls coalesced doorbell; light load (< 32) handled directly on Leader;
    /// heavy load splits into contiguous 32-slot sub-chunks across K=4 cores -> writes
    /// shared Normal-WB `rob[seq & mask].ready = 1` + passes 64 B `chunk_token` to commit!
    fn run_s1_neon_rob(arg: &WorkerArg) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let k = sh.nb_workers;
        let stride = if sh.msg_bytes == 256 { 256 } else { CELL_STRIDE };
        let ring_slots = if sh.msg_bytes == 256 { 2048usize } else { 4096usize };
        let mask = ring_slots - 1;
        let vf = sh.dma_devs[wid % sh.dma_devs.len()];
        let mut sink = CommitSink::new(sh, wid, arg.lcore_id, false);
        let db_ptr = unsafe { sh.nc_ptr.add(DOORBELL_OFFSET) };

        // Neon MRV-258 #comment-981df428:
        //   - Light load (backlog < 128): Leader (wid=0) handles directly (W=1 fast path)
        //   - Heavy load (backlog >= 128): Leader dispatches 4 contiguous 32-slot sub-chunks
        //     (128 pkts total) across wid=0..3 via `neon_dispatch_seq` (encoding batch base_seq)
        //     -> all 4 workers write compact shared Normal-WB `rob[seq & mask]` -> pass 64 B
        //     `neon_chunk_token` to commit strictly in seq order!
        let chunk_sz = 32u64;
        let batch_sz = chunk_sz * (k as u64); // 128 pkts = 4 x 32 contiguous sub-chunks
        if wid == 0 {
            let mut seen_prod = 0u64;
            let mut next_seq = 1u64;
            let mut batch_id = 0u64;
            while sh.active.load(Ordering::Relaxed) {
                let db = unsafe { load_64b_ldpq(db_ptr) };
                if db[0] > seen_prod && db[0] == db[7] {
                    seen_prod = db[0];
                }
                let avail = seen_prod.saturating_sub(next_seq - 1);
                if avail == 0 {
                    sh.stats[0].empty_polls.fetch_add(1, Ordering::Relaxed);
                    sink.flush_eth();
                    sink.flush_credit();
                    continue;
                }
                if avail >= batch_sz && k > 1 {
                    // Dispatch full 4 x 32 contiguous chunk wave to all K cores!
                    let base_seq = next_seq;
                    let wave_token_base = batch_id * (k as u64);
                    sh.neon_chunk_token.0.store(wave_token_base, Ordering::Release);
                    // Publish 24-bit wave_id (16M waves = 2.1B pkts) | 40-bit base_seq!
                    let dispatch_word = ((batch_id + 1) & 0x00ff_ffff) | (base_seq << 24);
                    sh.neon_dispatch_seq.0.store(dispatch_word, Ordering::Release);
                    // Leader processes sub-chunk 0: [base_seq .. base_seq + 32) into shared WB ROB!
                    for s in base_seq..(base_seq + chunk_sz) {
                        let idx = ((s - 1) as usize) & mask;
                        let p = unsafe { sh.nc_ptr.add(idx * stride) };
                        let w = unsafe { load_64b_ldpq(p) };
                        let c = words_to_req(w);
                        if !verify_req(&c) {
                            sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                        }
                        let (fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
                        if op == OP_DMA {
                            if !dma_read_sync(vf, c.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c.seq) {
                                sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                            }
                            sh.stats[0].dma_pkts.fetch_add(1, Ordering::Relaxed);
                        } else if mbytes == 256 && !unsafe { read_256b_extra_lines(p, c.seq) } {
                            sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                        }
                        let r = &sh.neon_rob[(s as usize) & NEON_ROB_MASK];
                        unsafe {
                            let rp = r as *const NeonRobEntry as *mut NeonRobEntry;
                            (*rp).seq = c.seq;
                            (*rp).tsc = c.tsc;
                            (*rp).flow_id = fid as u64;
                            (*rp).flow_seq = c.flow_seq;
                            (*rp).tag = c.tag;
                        }
                        r.ready.store(s, Ordering::Release);
                    }
                    // Commit sub-chunk 0 immediately (Leader holds wave_token_base!)
                    for s in base_seq..(base_seq + chunk_sz) {
                        let r = &sh.neon_rob[(s as usize) & NEON_ROB_MASK];
                        let idx = ((s - 1) as usize) & mask;
                        sink.commit_one(r.seq, r.tsc, r.flow_id as u16, r.flow_seq, r.tag, 0, sh.bar4_iova + (idx * stride) as u64, sh.msg_bytes);
                    }
                    sink.flush_eth();
                    // Pass 64 B chunk_token to wid=1, then wait for wave completion (`wave_token_base + k`)
                    sh.neon_chunk_token.0.store(wave_token_base + 1, Ordering::Release);
                    while sh.neon_chunk_token.0.load(Ordering::Acquire) != wave_token_base + (k as u64) {
                        if !sh.active.load(Ordering::Relaxed) { return; }
                        std::hint::spin_loop();
                    }
                    next_seq += batch_sz;
                    batch_id += 1;
                } else {
                    // Light load / W=1 / tail: direct single-core Leader path!
                    let n = avail.min(32);
                    for s in next_seq..(next_seq + n) {
                        let idx = ((s - 1) as usize) & mask;
                        let p = unsafe { sh.nc_ptr.add(idx * stride) };
                        let w = unsafe { load_64b_ldpq(p) };
                        let c = words_to_req(w);
                        if !verify_req(&c) {
                            sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        let (fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
                        if op == OP_DMA {
                            if !dma_read_sync(vf, c.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c.seq) {
                                sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                            }
                            sh.stats[0].dma_pkts.fetch_add(1, Ordering::Relaxed);
                        } else if mbytes == 256 && !unsafe { read_256b_extra_lines(p, c.seq) } {
                            sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                        }
                        sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (idx * stride) as u64, mbytes);
                    }
                    sink.flush_eth();
                    next_seq += n;
                }
            }
        } else {
            // Helpers wid = 1..k-1: wait for each wave dispatched by Leader
            let mut last_wave = 0u64;
            while sh.active.load(Ordering::Relaxed) {
                let dw = sh.neon_dispatch_seq.0.load(Ordering::Acquire);
                let wave = dw & 0x00ff_ffff;
                if wave == last_wave || dw == 0 {
                    sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                    sink.flush_credit();
                    std::hint::spin_loop();
                    continue;
                }
                last_wave = wave;
                let base_seq = dw >> 24;
                let c_start = base_seq + (wid as u64) * chunk_sz;
                for s in c_start..(c_start + chunk_sz) {
                    let idx = ((s - 1) as usize) & mask;
                    let p = unsafe { sh.nc_ptr.add(idx * stride) };
                    let w = unsafe { load_64b_ldpq(p) };
                    let c = words_to_req(w);
                    if !verify_req(&c) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    let (fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
                    if op == OP_DMA {
                        if !dma_read_sync(vf, c.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c.seq) {
                            sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                        }
                        sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                    } else if mbytes == 256 && !unsafe { read_256b_extra_lines(p, c.seq) } {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    let r = &sh.neon_rob[(s as usize) & NEON_ROB_MASK];
                    unsafe {
                        let rp = r as *const NeonRobEntry as *mut NeonRobEntry;
                        (*rp).seq = c.seq;
                        (*rp).tsc = c.tsc;
                        (*rp).flow_id = fid as u64;
                        (*rp).flow_seq = c.flow_seq;
                        (*rp).tag = c.tag;
                    }
                    r.ready.store(s, Ordering::Release);
                }
                // Wait for 64 B chunk_token handoff from wid - 1
                let my_tok = (wave - 1) * (k as u64) + (wid as u64);
                while sh.neon_chunk_token.0.load(Ordering::Acquire) != my_tok {
                    if !sh.active.load(Ordering::Relaxed) { return; }
                    std::hint::spin_loop();
                }
                for s in c_start..(c_start + chunk_sz) {
                    let r = &sh.neon_rob[(s as usize) & NEON_ROB_MASK];
                    let idx = ((s - 1) as usize) & mask;
                    sink.commit_one(r.seq, r.tsc, r.flow_id as u16, r.flow_seq, r.tag, 0, sh.bar4_iova + (idx * stride) as u64, sh.msg_bytes);
                }
                sink.flush_eth();
                sh.neon_chunk_token.0.store(my_tok + 1, Ordering::Release);
            }
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    /// Argon `#comment-7afc2345` Scheme 1:
    /// Single-ring `Epoch-16` tail-slot gated lockstep + core-private commit (`K_frontier = 1`!).
    ///   - Light load / W=1: core holding `tx_epoch == e` commits immediately on empty next slot
    ///     WITHOUT handing off `tx_epoch` (preserving ~905 ns idle RTT!).
    ///   - Load: when tail slot `16e + 15` flips, unlocks trailing cores via `open_epoch = e + k - 1`,
    ///     all K cores consume their safe-rear 16-slot epochs in parallel, then wait ONLY on `tx_epoch`
    ///     (1 atomic handoff per 16 pkts!) and commit strictly in order!
    fn run_s2_argon_epoch16(arg: &WorkerArg) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let k = sh.nb_workers as u64;
        let stride = if sh.msg_bytes == 256 { 256 } else { CELL_STRIDE };
        let ring_slots = if sh.msg_bytes == 256 { 2048usize } else { 4096usize };
        let mask = ring_slots - 1;
        let vf = sh.dma_devs[wid % sh.dma_devs.len()];
        let mut sink = CommitSink::new(sh, wid, arg.lcore_id, false);

        let mut my_epoch = wid as u64;
        let mut local_buf = [ReqCell::default(); 16];

        while sh.active.load(Ordering::Relaxed) {
            let e_start = my_epoch * 16 + 1;
            let e_tail = e_start + 15;

            // Strictly K_frontier = 1: wait until EITHER we are the frontier (`tx_epoch == my_epoch`)
            // OR the frontier has unlocked us (`open_epoch >= my_epoch`).
            loop {
                let tx_e = sh.tx_epoch.0.load(Ordering::Acquire);
                if tx_e == my_epoch || sh.open_epoch.0.load(Ordering::Acquire) >= my_epoch {
                    break;
                }
                if !sh.active.load(Ordering::Relaxed) {
                    sink.flush_eth();
                    sink.flush_credit();
                    return;
                }
                std::hint::spin_loop();
            }

            let is_frontier = sh.tx_epoch.0.load(Ordering::Acquire) == my_epoch;
            if is_frontier {
                // Check tail slot first ONLY if we want to detect burst, wait: NEVER peek empty tail
                // on idle W=1 (that would cause EXLMN!). Instead: poll slot `s = 0..16` with u1_ldpq!
                let mut s = 0usize;
                let mut unlocked_next = false;
                while s < 16 {
                    let seq = e_start + s as u64;
                    let idx = ((seq - 1) as usize) & mask;
                    let p = unsafe { sh.nc_ptr.add(idx * stride) };
                    let w = unsafe { load_64b_ldpq(p) };
                    if w[0] != seq {
                        sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                        sink.flush_eth();
                        sink.flush_credit();
                        if !sh.active.load(Ordering::Relaxed) {
                            return;
                        }
                        continue;
                    }
                    if w[7] != seq {
                        sh.stats[wid].partial.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let c = words_to_req(w);
                    if !verify_req(&c) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    let (fid, mbytes, op, batch_rem, _) = unpack_req_meta(c.meta);
                    // If host flagged a full epoch/burst (`batch_rem >= 15`) and we haven't unlocked
                    // trailing cores yet, peek tail slot (guaranteed landed!) to unlock trailing epochs!
                    if !unlocked_next && s == 0 && batch_rem >= 15 {
                        sh.open_epoch.0.store(my_epoch + k - 1, Ordering::Release);
                        unlocked_next = true;
                    }
                    if op == OP_DMA {
                        if !dma_read_sync(vf, c.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c.seq) {
                            sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                        }
                        sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                    } else if mbytes == 256 && !unsafe { read_256b_extra_lines(p, c.seq) } {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (idx * stride) as u64, mbytes);
                    if sh.work_mode == WorkMode::Closed && batch_rem == 0 {
                        sink.flush_eth();
                    }
                    s += 1;
                }
                sink.flush_eth();
                sh.tx_epoch.0.store(my_epoch + 1, Ordering::Release);
            } else {
                // Trailing core unlocked on safe-rear epoch `my_epoch`:
                // Wait for tail slot `e_tail` (safe after frontier unlocked!) then read all 16 slots in parallel!
                let tidx = ((e_tail - 1) as usize) & mask;
                let tp = unsafe { sh.nc_ptr.add(tidx * stride) };
                loop {
                    let tw = unsafe { load_64b_ldpq(tp) };
                    if tw[0] == e_tail && tw[7] == e_tail {
                        break;
                    }
                    // If we became the frontier while waiting (burst ended!), switch to frontier u1_ldpq!
                    if sh.tx_epoch.0.load(Ordering::Acquire) == my_epoch {
                        break;
                    }
                    if !sh.active.load(Ordering::Relaxed) {
                        sink.flush_eth();
                        sink.flush_credit();
                        return;
                    }
                    std::hint::spin_loop();
                }
                // Check if burst ended and we became frontier
                let mut ready_cnt = 0usize;
                for s in 0..16 {
                    let seq = e_start + s as u64;
                    let idx = ((seq - 1) as usize) & mask;
                    let p = unsafe { sh.nc_ptr.add(idx * stride) };
                    loop {
                        let w = unsafe { load_64b_ldpq(p) };
                        if w[0] == seq && w[7] == seq {
                            let c = words_to_req(w);
                            if !verify_req(&c) {
                                sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                            }
                            let (_fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
                            if op == OP_DMA {
                                if !dma_read_sync(vf, c.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c.seq) {
                                    sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                                }
                                sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                            } else if mbytes == 256 && !unsafe { read_256b_extra_lines(p, c.seq) } {
                                sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                            }
                            local_buf[s] = c;
                            ready_cnt += 1;
                            break;
                        }
                        if !sh.active.load(Ordering::Relaxed) {
                            sink.flush_eth();
                            sink.flush_credit();
                            return;
                        }
                        if sh.tx_epoch.0.load(Ordering::Acquire) == my_epoch {
                            sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                // Unlock further trailing epochs if full epoch was ready
                if ready_cnt == 16 {
                    sh.open_epoch.0.fetch_max(my_epoch + k - 1, Ordering::Release);
                }
                // Wait for strict epoch order on single 128 B `tx_epoch`
                while sh.tx_epoch.0.load(Ordering::Acquire) != my_epoch {
                    if !sh.active.load(Ordering::Relaxed) {
                        sink.flush_eth();
                        sink.flush_credit();
                        return;
                    }
                    std::hint::spin_loop();
                }
                for s in 0..16 {
                    let c = local_buf[s];
                    let (fid, mbytes, _, _, _) = unpack_req_meta(c.meta);
                    let idx = ((c.seq - 1) as usize) & mask;
                    sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (idx * stride) as u64, mbytes);
                }
                sink.flush_eth();
                sh.tx_epoch.0.store(my_epoch + 1, Ordering::Release);
            }
            my_epoch += k;
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    /// Argon `#comment-7afc2345` Scheme 2:
    /// `8-in-1` compact `MT_NORMAL_NC` metadata ring + BAR4 in-place zero-copy payload ring.
    /// ARM core reads ONLY 1 64 B metadata line per 8 packets (NEVER reads BAR4 payload bytes!),
    /// and in `--with-eth0` mode fires 2-seg `NIX_SEND_SG_S (df=1, LDD)` directly from BAR4 IOVA!
    fn run_s3_argon_8in1(arg: &WorkerArg) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let k = sh.nb_workers;
        if wid >= k {
            return;
        }
        let meta_slots = 512usize;
        let meta_mask = meta_slots - 1;
        let ring_base = unsafe { sh.nc_ptr.add(wid * meta_slots * CELL_STRIDE) };
        let vf = sh.dma_devs[wid % sh.dma_devs.len()];
        let mut sink = CommitSink::new(sh, wid, arg.lcore_id, true /* 2-seg SG zero-copy! */);

        let mut line_idx = 0u64;
        let mut flow_seq_local = [1u64; MAX_FLOWS];
        let mut seq_local = wid as u64;

        while sh.active.load(Ordering::Relaxed) {
            let slot = (line_idx as usize) & meta_mask;
            let expected_gen = ((line_idx / meta_slots as u64) % 7 + 1) as u8;
            let p = unsafe { ring_base.add(slot * CELL_STRIDE) };
            let w = unsafe { load_64b_ldpq(p) };
            let (g0, valid0, _, _, _, _) = unpack_meta8_desc(w[0]);
            if g0 != expected_gen || !valid0 {
                sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                sink.flush_eth();
                sink.flush_credit();
                continue;
            }
            // Wait for ticket if K > 1 single-flow lockstep (each 8-in-1 line = 1 ticket!)
            if k > 1 {
                let my_ticket = line_idx * (k as u64) + (wid as u64);
                while sh.commit_ticket.0.load(Ordering::Acquire) != my_ticket {
                    if !sh.active.load(Ordering::Relaxed) {
                        sink.flush_eth();
                        sink.flush_credit();
                        return;
                    }
                    std::hint::spin_loop();
                }
            }
            // Process 1..=8 descriptors packed in THIS single 64 B metadata line!
            // NOTE: ARM core NEVER touches BAR4 payload bytes for inline packets!
            let max_i = if sh.work_mode == WorkMode::Closed { 7 } else { 8 };
            for i in 0..max_i {
                let (gi, valid, is_dma, fid, len, pslot) = unpack_meta8_desc(w[i]);
                if gi != expected_gen || !valid {
                    break;
                }
                let seq = pslot as u64;
                let fidx = (fid as usize) & (MAX_FLOWS - 1);
                let fseq = if k > 1 {
                    sh.flow_expected[fidx].0.load(Ordering::Relaxed)
                } else {
                    let fs = flow_seq_local[fidx];
                    flow_seq_local[fidx] += 1;
                    fs
                };
                seq_local += 1;
                let pay_iova = if is_dma {
                    let host_iova = sh.bar4_iova; // unused when is_dma=true; DMA slot index in pslot
                    let _ = host_iova;
                    // For 1-4 KiB DMA, host placed host_iova in payload slot word 0
                    let d_va = unsafe { sh.nc_ptr.add(ZC_PAYLOAD_OFFSET + ((pslot as usize) & (ZC_PAYLOAD_SLOTS - 1)) * ZC_PAYLOAD_STRIDE) };
                    let h_iova = unsafe { ptr::read_volatile(d_va as *const u64) };
                    if !dma_read_sync(vf, h_iova, arg.dma_buf_va, arg.dma_buf_iova, len as u32, seq) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                    arg.dma_buf_iova
                } else {
                    // TRUE ZERO-COPY: NIX_SEND_SG_S (df=1, LDD) reads directly from BAR4 slot 15!
                    let zc_off = ZC_PAYLOAD_OFFSET + (((seq as usize - 1) & (ZC_PAYLOAD_SLOTS - 1)) * ZC_PAYLOAD_STRIDE);
                    sh.bar4_iova + zc_off as u64
                };
                // In closed-loop mode (W=1/256/512), word 7 carries exact host t0 (7-in-1 + t0)!
                let tsc = if sh.work_mode == WorkMode::Closed {
                    w[7]
                } else {
                    0
                };
                let tag = payload_tag(seq, fid, len);
                sink.commit_one(seq, tsc, fid, fseq, tag, 0, pay_iova, len);
            }
            if k > 1 {
                let my_ticket = line_idx * (k as u64) + (wid as u64);
                sink.flush_eth();
                sh.commit_ticket.0.store(my_ticket + 1, Ordering::Release);
            } else if sh.work_mode == WorkMode::Closed {
                sink.flush_eth();
            }
            line_idx += 1;
            let _ = seq_local;
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    /// Carbon `#comment-a44cba88` Scheme 1:
    /// `Bar4SplitMapping` (`[0..256 KiB)` `0x44 NC` meta rings + `[256 KiB..4 MiB)` `0xFF WB` bulk arenas).
    /// Each core `wid` ONLY polls its own `nc_ring[wid]` (`u1_ldpq`, NEVER empty-polls WB!).
    ///   - Idle `OP_INLINE`: 0 SFENCE, direct commit (~905 ns!)
    ///   - Load `OP_WB_SPAN(cnt=32, off, ticket)`: sweeps `wb_arena[wid]` sequentially under ARM N2
    ///     L1/L2 hardware prefetching, optionally executes `dc civac`, waits on `128 B`-aligned
    ///     `commit_ticket`, commits 32 pkts strictly in order, hands off `ticket + 1`!
    fn run_s4_carbon_nc_wb(arg: &WorkerArg) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let k = sh.nb_workers;
        let nc_slots = 256usize;
        let nc_mask = nc_slots - 1;
        let nc_ring = unsafe { sh.nc_ptr.add(wid * nc_slots * CELL_STRIDE) };
        let wb_arena_bytes = 512 * 1024usize; // 512 KiB per core inside [256 KiB .. 4 MiB) WB zone
        let wb_arena = unsafe { sh.wb_ptr.add(wid * wb_arena_bytes) };
        let vf = sh.dma_devs[wid % sh.dma_devs.len()];
        let mut sink = CommitSink::new(sh, wid, arg.lcore_id, false);

        let mut nc_idx = 0u64;
        let mut local_cells = [ReqCell::default(); 32];

        while sh.active.load(Ordering::Relaxed) {
            let slot = (nc_idx as usize) & nc_mask;
            let expected_meta_seq = nc_idx + 1;
            let p = unsafe { nc_ring.add(slot * CELL_STRIDE) };
            let w = unsafe { load_64b_ldpq(p) };
            if w[0] != expected_meta_seq {
                sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                sink.flush_eth();
                sink.flush_credit();
                continue;
            }
            if w[7] != expected_meta_seq {
                sh.stats[wid].partial.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let c = words_to_req(w);
            let (fid, mbytes, op, cnt, _) = unpack_req_meta(c.meta);
            let ticket = c.arg1;
            nc_idx += 1;

            if op == OP_INLINE {
                // Idle / low-concurrency zero-SFENCE fast path!
                while sh.commit_ticket.0.load(Ordering::Acquire) != ticket {
                    if !sh.active.load(Ordering::Relaxed) { return; }
                    std::hint::spin_loop();
                }
                let pkt_seq = c.arg0;
                if c.tag != payload_tag(pkt_seq, fid, mbytes) {
                    sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                sink.commit_one(pkt_seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (wid * nc_slots * CELL_STRIDE + slot * CELL_STRIDE) as u64, mbytes);
                sink.flush_eth();
                sh.commit_ticket.0.store(ticket + 1, Ordering::Release);
            } else if op == OP_WB_SPAN {
                let n = (cnt as usize).clamp(1, 32);
                let frame_stride = if mbytes == 256 { 256usize } else { 64usize };
                let off_base = (c.arg0 as usize) & (wb_arena_bytes - 1);
                // Sequential sweep over Normal-WB arena (full ARM N2 L1/L2 hardware prefetch!)
                for i in 0..n {
                    let foff = (off_base + i * frame_stride) & (wb_arena_bytes - 1);
                    let fp = unsafe { wb_arena.add(foff) };
                    let fw = unsafe { load_64b_ldpq(fp) };
                    let fc = words_to_req(fw);
                    if !verify_req(&fc) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    if mbytes == 256 && !unsafe { read_256b_extra_lines(fp, fc.seq) } {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    local_cells[i] = fc;
                }
                if sh.wb_civac {
                    for i in 0..n {
                        let foff = (off_base + i * frame_stride) & (wb_arena_bytes - 1);
                        let fp = unsafe { wb_arena.add(foff) };
                        for cl in (0..frame_stride).step_by(64) {
                            unsafe { dc_civac(fp.add(cl)) };
                        }
                    }
                }
                while sh.commit_ticket.0.load(Ordering::Acquire) != ticket {
                    if !sh.active.load(Ordering::Relaxed) { return; }
                    std::hint::spin_loop();
                }
                for i in 0..n {
                    let fc = local_cells[i];
                    let (ffid, fmbytes, _, _, _) = unpack_req_meta(fc.meta);
                    let foff = (off_base + i * frame_stride) & (wb_arena_bytes - 1);
                    let bar4_off = SPLIT_NC_BYTES + wid * wb_arena_bytes + foff;
                    sink.commit_one(fc.seq, fc.tsc, ffid, fc.flow_seq, fc.tag, 0, sh.bar4_iova + bar4_off as u64, fmbytes);
                }
                sink.flush_eth();
                sh.commit_ticket.0.store(ticket + 1, Ordering::Release);
            } else if op == OP_DMA {
                let n = (cnt as usize).clamp(1, 32);
                let off_base = (c.arg0 as usize) & (wb_arena_bytes - 1);
                for i in 0..n {
                    let foff = (off_base + i * 64) & (wb_arena_bytes - 1);
                    let fp = unsafe { wb_arena.add(foff) };
                    let fw = unsafe { load_64b_ldpq(fp) };
                    let fc = words_to_req(fw);
                    if !verify_req(&fc) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    let (_ffid, fmbytes, _, _, _) = unpack_req_meta(fc.meta);
                    if !dma_read_sync(vf, fc.arg0, arg.dma_buf_va, arg.dma_buf_iova, fmbytes as u32, fc.seq) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                    local_cells[i] = fc;
                }
                if sh.wb_civac {
                    for i in 0..n {
                        let foff = (off_base + i * 64) & (wb_arena_bytes - 1);
                        unsafe { dc_civac(wb_arena.add(foff)) };
                    }
                }
                while sh.commit_ticket.0.load(Ordering::Acquire) != ticket {
                    if !sh.active.load(Ordering::Relaxed) { return; }
                    std::hint::spin_loop();
                }
                for i in 0..n {
                    let fc = local_cells[i];
                    let (ffid, fmbytes, _, _, _) = unpack_req_meta(fc.meta);
                    sink.commit_one(fc.seq, fc.tsc, ffid, fc.flow_seq, fc.tag, 1, arg.dma_buf_iova, fmbytes);
                }
                sink.flush_eth();
                sh.commit_ticket.0.store(ticket + 1, Ordering::Release);
            }
            let _ = k;
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    /// Carbon `#comment-a44cba88` Scheme 3 single-core base:
    /// `Reverse-Head Commit (B=16)` + zero-frontier-EXLMN safe `u4_ldpq` (`K=1`).
    fn run_s5_carbon_revhead(arg: &WorkerArg) {
        let sh = &arg.shared;
        if arg.wid != 0 {
            return;
        }
        let stride = if sh.msg_bytes == 256 { 256 } else { CELL_STRIDE };
        let ring_slots = if sh.msg_bytes == 256 { 2048usize } else { 4096usize };
        let mask = ring_slots - 1;
        let vf = sh.dma_devs[0];
        let mut sink = CommitSink::new(sh, 0, arg.lcore_id, false);
        let mut expected_seq = 1u64;

        while sh.active.load(Ordering::Relaxed) {
            let idx0 = ((expected_seq - 1) as usize) & mask;
            let p0 = unsafe { sh.nc_ptr.add(idx0 * stride) };
            // Strictly u1_ldpq on head cell (ZERO lookahead, ZERO frontier EXLMN!)
            let w0 = unsafe { load_64b_ldpq(p0) };
            if w0[0] != expected_seq {
                sh.stats[0].empty_polls.fetch_add(1, Ordering::Relaxed);
                sink.flush_eth();
                sink.flush_credit();
                continue;
            }
            if w0[7] != expected_seq {
                sh.stats[0].partial.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let c0 = words_to_req(w0);
            if !verify_req(&c0) {
                sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
            }
            let (fid0, mbytes0, op0, batch_rem, _) = unpack_req_meta(c0.meta);
            if op0 == OP_DMA {
                if !dma_read_sync(vf, c0.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes0 as u32, c0.seq) {
                    sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                sh.stats[0].dma_pkts.fetch_add(1, Ordering::Relaxed);
            } else if mbytes0 == 256 && !unsafe { read_256b_extra_lines(p0, c0.seq) } {
                sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
            }
            sink.commit_one(c0.seq, c0.tsc, fid0, c0.flow_seq, c0.tag, 0, sh.bar4_iova + (idx0 * stride) as u64, mbytes0);
            expected_seq += 1;

            // Guaranteed-landed suffix `[0..batch_rem)`: SAFE to fire `u4_ldpq` (MLP=4, ZERO EXLMN!)
            let mut rem = batch_rem as usize;
            while rem >= 4 && op0 != OP_DMA {
                let s0 = expected_seq;
                let i0 = ((s0 - 1) as usize) & mask;
                let i1 = (s0 as usize) & mask;
                let i2 = ((s0 + 1) as usize) & mask;
                let i3 = ((s0 + 2) as usize) & mask;
                let q = unsafe {
                    load_4x64b_ldpq(
                        sh.nc_ptr.add(i0 * stride),
                        sh.nc_ptr.add(i1 * stride),
                        sh.nc_ptr.add(i2 * stride),
                        sh.nc_ptr.add(i3 * stride),
                    )
                };
                for (j, wj) in q.iter().enumerate() {
                    let cj = words_to_req(*wj);
                    let sj = s0 + j as u64;
                    if cj.seq != sj || !verify_req(&cj) {
                        sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    let (fid, mbytes, _, _, _) = unpack_req_meta(cj.meta);
                    let ij = ((sj - 1) as usize) & mask;
                    if mbytes == 256 && !unsafe { read_256b_extra_lines(sh.nc_ptr.add(ij * stride), cj.seq) } {
                        sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    sink.commit_one(cj.seq, cj.tsc, fid, cj.flow_seq, cj.tag, 0, sh.bar4_iova + (ij * stride) as u64, mbytes);
                }
                expected_seq += 4;
                rem -= 4;
            }
            while rem > 0 {
                let idx = ((expected_seq - 1) as usize) & mask;
                let p = unsafe { sh.nc_ptr.add(idx * stride) };
                let w = unsafe { load_64b_ldpq(p) };
                let c = words_to_req(w);
                if c.seq != expected_seq || !verify_req(&c) {
                    sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                let (fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
                if op == OP_DMA {
                    if !dma_read_sync(vf, c.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c.seq) {
                        sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    sh.stats[0].dma_pkts.fetch_add(1, Ordering::Relaxed);
                } else if mbytes == 256 && !unsafe { read_256b_extra_lines(p, c.seq) } {
                    sh.stats[0].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (idx * stride) as u64, mbytes);
                expected_seq += 1;
                rem -= 1;
            }
            if sh.work_mode == WorkMode::Closed {
                sink.flush_eth();
            }
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    /// Argon Scheme 3 & Carbon Scheme 2 (`s6-hw-sso` and `d-hol-sso`):
    /// CN106 Native Silicon `RVU_SSO` (`0002:07:00.0`):
    ///   - Single `SSO_TT_ATOMIC(RING)` probe token guarantees `K_frontier = 1`!
    ///   - Holder polls `cell[0]` with `u1_ldpq`; upon landing, immediately enqueues next
    ///     `ATOMIC(RING, seq + cnt)` and atomically calls `swtag_norm(flow_tag, SSO_TT_ORDERED)`!
    ///   - All K cores execute heavy work (u4_ldpq over suffix / 4 KiB DPI DMA) in parallel,
    ///     then wait on silicon `head_wait(bit 35)` -> strict per-flow commit -> `swtag_flush`!
    ///   - In `d-hol-sso`: colliding `64 B` short flows carry distinct 32-bit hardware tags,
    ///     so their `bit 35` is immediately `1` and they overtake `4 KiB` elephants in silicon!
    fn run_s6_hw_sso(arg: &WorkerArg) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let dev_id = sh.sso_dev_id;
        let port_id = wid as u8;
        let ws_base = sh.sso_ws_bases[wid];
        let stride = if sh.msg_bytes == 256 { 256 } else { CELL_STRIDE };
        let ring_slots = if sh.msg_bytes == 256 { 2048usize } else { 4096usize };
        let mask = ring_slots - 1;
        let vf = sh.dma_devs[wid % sh.dma_devs.len()];
        let mut sink = CommitSink::new(sh, wid, arg.lcore_id, false);
        const RING_ATOMIC_TAG: u32 = 0x7FFFF;

        let mut local_cells = [ReqCell::default(); 32];

        while sh.active.load(Ordering::Relaxed) {
            let mut fid_ev = 0u32;
            let mut st_ev = 0u8;
            let mut u64_val = 0u64;
            let n = unsafe {
                ffi::dpdk_sys_sso_dequeue_one(dev_id, port_id, &mut fid_ev, &mut st_ev, &mut u64_val)
            };
            if n == 0 {
                sink.flush_credit();
                continue;
            }
            // 8-byte aligned WQP encoding: expected_seq = u64_val >> 3 (1-based!)
            let expected_seq = u64_val >> 3;
            let idx0 = ((expected_seq - 1) as usize) & mask;
            let p0 = unsafe { sh.nc_ptr.add(idx0 * stride) };

            // Strictly K_frontier = 1: ONLY this ATOMIC holder polls BAR4 head cell!
            let c0;
            loop {
                let w0 = unsafe { load_64b_ldpq(p0) };
                if w0[0] == expected_seq && w0[7] == expected_seq {
                    c0 = words_to_req(w0);
                    break;
                }
                sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                sink.flush_eth();
                sink.flush_credit();
                if !sh.active.load(Ordering::Relaxed) {
                    unsafe { ffi::dpdk_sys_sso_swtag_flush(ws_base) };
                    return;
                }
            }
            let (flow_id, mbytes, op0, batch_rem, _) = unpack_req_meta(c0.meta);
            let cnt = (batch_rem as usize + 1).min(32);
            let next_seq = expected_seq + cnt as u64;

            // 1. Enqueue NEXT ATOMIC probe BEFORE switching off RING_ATOMIC_TAG
            while unsafe {
                ffi::dpdk_sys_sso_enqueue_one(dev_id, port_id, 0, 0, 1, RING_ATOMIC_TAG, next_seq << 3)
            } == 0
            {
                if !sh.active.load(Ordering::Relaxed) {
                    unsafe { ffi::dpdk_sys_sso_swtag_flush(ws_base) };
                    return;
                }
            }

            // 2. Atomically switch THIS HWS -> ORDERED(flow_id) in silicon!
            let flow_tag = 0x1000u32 + (flow_id as u32);
            unsafe { ffi::dpdk_sys_sso_swtag_norm(ws_base, flow_tag, 0 /* SSO_TT_ORDERED */) };

            // 3. Parallel heavy work across K cores (payload verify / u4_ldpq / DPI DMA)!
            if !verify_req(&c0) {
                sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
            }
            if op0 == OP_DMA {
                if !dma_read_sync(vf, c0.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c0.seq) {
                    sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
            } else if mbytes == 256 && !unsafe { read_256b_extra_lines(p0, c0.seq) } {
                sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
            }
            local_cells[0] = c0;
            for j in 1..cnt {
                let sj = expected_seq + j as u64;
                let ij = ((sj - 1) as usize) & mask;
                let pj = unsafe { sh.nc_ptr.add(ij * stride) };
                let wj = unsafe { load_64b_ldpq(pj) };
                let cj = words_to_req(wj);
                if cj.seq != sj || !verify_req(&cj) {
                    sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                let (_fj, mbj, opj, _, _) = unpack_req_meta(cj.meta);
                if opj == OP_DMA {
                    if !dma_read_sync(vf, cj.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbj as u32, cj.seq) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                } else if mbj == 256 && !unsafe { read_256b_extra_lines(pj, cj.seq) } {
                    sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                }
                local_cells[j] = cj;
            }

            // 4. Wait on CN106 silicon HEAD_BIT (bit 35) for strict per-flow order!
            unsafe {
                ffi::dpdk_sys_sso_swtag_wait(ws_base);
                ffi::dpdk_sys_sso_head_wait(ws_base);
            }

            // 5. Commit strictly in order & immediately release silicon HEAD_BIT!
            for j in 0..cnt {
                let cj = local_cells[j];
                let (fj, mbj, opj, _, _) = unpack_req_meta(cj.meta);
                let ij = ((cj.seq - 1) as usize) & mask;
                let pay_iova = if opj == OP_DMA { arg.dma_buf_iova } else { sh.bar4_iova + (ij * stride) as u64 };
                sink.commit_one(cj.seq, cj.tsc, fj, cj.flow_seq, cj.tag, if opj == OP_DMA { 1 } else { 0 }, pay_iova, mbj);
            }
            sink.flush_eth();
            unsafe { ffi::dpdk_sys_sso_swtag_flush(ws_base) };
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    /// Phase D Share-Nothing multi-ring workers:
    ///   - `d-static4`, `d-hol-fifo`, `d-hol-wflow`: 4 rings x 4 cores (1024 slots/ring)
    ///   - `d-hol-indma`: 4 rings x 4 cores + Argon/Carbon L1 `in_dma[flow]` async DPI bypass!
    ///   - `d-hol-6plus2`: Carbon 6 Fast Rings (cores 0..5, <=256 B) + 2 Bulk Rings (cores 6..7, 2 DPI VFs each)!
    fn run_phase_d_rings(arg: &WorkerArg) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let (ring_slots, ring_off, is_bulk_62, enable_bypass) = match sh.scheme {
            Scheme::DHol6plus2 => {
                // 8 rings x 512 slots x 128 B = 512 KiB total (well inside 4 MiB BAR4!)
                (512usize, wid * 512 * CELL_STRIDE, wid >= 6, false)
            }
            Scheme::DHolIndma => (1024usize, wid * 1024 * CELL_STRIDE, false, true),
            _ => (1024usize, wid * 1024 * CELL_STRIDE, false, false),
        };
        let mask = ring_slots - 1;
        let ring_base = unsafe { sh.nc_ptr.add(ring_off) };
        let mut sink = CommitSink::new(sh, wid, arg.lcore_id, false);
        let mut expected_ring_seq = 1u64;

        // Per-core L1 `in_dma[flow]` table + per-flow deferred queue (for `d-hol-indma`)
        let mut in_dma = [0u16; MAX_FLOWS];
        let mut defer_q: Vec<VecDeque<ReqCell>> = if enable_bypass {
            (0..MAX_FLOWS).map(|_| VecDeque::new()).collect()
        } else {
            Vec::new()
        };
        struct AsyncDma {
            vf: i16,
            slot: usize,
            req: ReqCell,
            fid: u16,
            mbytes: u16,
        }
        let mut pend_dma: VecDeque<AsyncDma> = VecDeque::with_capacity(64);
        let mut dslot_next = 0usize;

        let vf_pair: [i16; 2] = if sh.scheme == Scheme::DHol6plus2 && is_bulk_62 {
            let b = (wid - 6) * 2;
            [sh.dma_devs[b % sh.dma_devs.len()], sh.dma_devs[(b + 1) % sh.dma_devs.len()]]
        } else {
            let v = sh.dma_devs[wid % sh.dma_devs.len()];
            [v, v]
        };

        while sh.active.load(Ordering::Relaxed) {
            // 1. Reap completed async DPI DMAs (for `d-hol-indma` and `d-hol-6plus2` bulk rings)
            while let Some(front) = pend_dma.front() {
                let mut last_idx = 0u16;
                let mut err = false;
                if unsafe { ffi::rte_dma_completed(front.vf, 0, 1, &mut last_idx, &mut err) } == 0 {
                    break;
                }
                std::sync::atomic::fence(Ordering::Acquire);
                let p = pend_dma.pop_front().unwrap();
                let va = unsafe { arg.dma_buf_va.add(p.slot * DMA_SLOT_BYTES) };
                let mut head = unsafe { ptr::read_volatile(va as *const u64) };
                let mut tail = unsafe { ptr::read_volatile(va.add(p.mbytes as usize - 8) as *const u64) };
                if err || head != p.req.seq || tail != p.req.seq {
                    std::sync::atomic::fence(Ordering::SeqCst);
                    head = unsafe { ptr::read_volatile(va as *const u64) };
                    tail = unsafe { ptr::read_volatile(va.add(p.mbytes as usize - 8) as *const u64) };
                    if err || head != p.req.seq || tail != p.req.seq {
                        eprintln!("DMA_COR wid={wid} vf={} slot={} err={err} seq={} head={head} tail={tail}", p.vf, p.slot, p.req.seq);
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                }
                sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                sink.commit_one(p.req.seq, p.req.tsc, p.fid, p.req.flow_seq, p.req.tag, 1, arg.dma_buf_iova + (p.slot * DMA_SLOT_BYTES) as u64, p.mbytes);

                if enable_bypass {
                    let fidx = (p.fid as usize) & (MAX_FLOWS - 1);
                    in_dma[fidx] = in_dma[fidx].saturating_sub(1);
                    if in_dma[fidx] == 0 {
                        // Drain any same-flow short packets that waited behind THIS flow's DMA!
                        while let Some(dc) = defer_q[fidx].pop_front() {
                            let (dfid, dmb, dop, _, _) = unpack_req_meta(dc.meta);
                            if dop == OP_DMA {
                                // Re-submit deferred DMA for this flow
                                let dslot = dslot_next & 255;
                                dslot_next += 1;
                                let dst_iova = arg.dma_buf_iova + (dslot * DMA_SLOT_BYTES) as u64;
                                let _ = unsafe { ffi::rte_dma_copy(vf_pair[0], 0, dc.arg0, dst_iova, dmb as u32, 0) };
                                let _ = unsafe { ffi::rte_dma_submit(vf_pair[0], 0) };
                                in_dma[fidx] += 1;
                                pend_dma.push_back(AsyncDma { vf: vf_pair[0], slot: dslot, req: dc, fid: dfid, mbytes: dmb });
                                break;
                            } else {
                                sink.commit_one(dc.seq, dc.tsc, dfid, dc.flow_seq, dc.tag, 0, sh.bar4_iova, dmb);
                            }
                        }
                    }
                }
            }

            if pend_dma.len() >= 48 {
                continue;
            }

            let slot = ((expected_ring_seq - 1) as usize) & mask;
            let p = unsafe { ring_base.add(slot * CELL_STRIDE) };
            let w = unsafe { load_64b_ldpq(p) };
            if w[0] == 0 {
                sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                sink.flush_eth();
                sink.flush_credit();
                continue;
            }
            // Note: ring cells carry `aux20` = per-ring seq low 20 bits to detect wrap!
            let (_, _, _, _, aux_rseq) = unpack_req_meta(w[2]);
            if aux_rseq != ((expected_ring_seq as u32) & 0xfffff) {
                sh.stats[wid].empty_polls.fetch_add(1, Ordering::Relaxed);
                sink.flush_eth();
                sink.flush_credit();
                continue;
            }
            let mut c = words_to_req(w);
            if w[0] != w[7] || !verify_req(&c) {
                // Mid-flight 2x ldp-q split across MT_NORMAL_NC: count retry and re-poll cleanly!
                sh.stats[wid].partial.fetch_add(1, Ordering::Relaxed);
                let w2 = unsafe { load_64b_ldpq(p) };
                let c2 = words_to_req(w2);
                if w2[0] != w2[7] || !verify_req(&c2) {
                    continue;
                }
                c = c2;
            }
            let (fid, mbytes, op, _, _) = unpack_req_meta(c.meta);
            let fidx = (fid as usize) & (MAX_FLOWS - 1);
            expected_ring_seq += 1;

            if enable_bypass {
                if in_dma[fidx] > 0 {
                    // Same flow already has in-flight DMA: defer to preserve strict per-flow FIFO!
                    defer_q[fidx].push_back(c);
                } else if op == OP_DMA {
                    let dslot = dslot_next & 255;
                    dslot_next += 1;
                    let dst_iova = arg.dma_buf_iova + (dslot * DMA_SLOT_BYTES) as u64;
                    let rc = unsafe { ffi::rte_dma_copy(vf_pair[0], 0, c.arg0, dst_iova, mbytes as u32, 0) };
                    if rc < 0 || unsafe { ffi::rte_dma_submit(vf_pair[0], 0) } < 0 {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    } else {
                        in_dma[fidx] += 1;
                        pend_dma.push_back(AsyncDma { vf: vf_pair[0], slot: dslot, req: c, fid, mbytes });
                    }
                } else {
                    // O(1) BYPASS: short packet of another flow overtakes in-flight elephant DPI!
                    if !pend_dma.is_empty() {
                        sh.stats[wid].bypass_pkts.fetch_add(1, Ordering::Relaxed);
                    }
                    sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (ring_off + slot * CELL_STRIDE) as u64, mbytes);
                }
            } else if op == OP_DMA {
                if sh.scheme == Scheme::DHol6plus2 && is_bulk_62 {
                    // 2-VF pipelined async DPI on Bulk Ring!
                    let vf = vf_pair[dslot_next & 1];
                    let dslot = dslot_next & 255;
                    dslot_next += 1;
                    let dst_iova = arg.dma_buf_iova + (dslot * DMA_SLOT_BYTES) as u64;
                    let rc = unsafe { ffi::rte_dma_copy(vf, 0, c.arg0, dst_iova, mbytes as u32, 0) };
                    if rc < 0 || unsafe { ffi::rte_dma_submit(vf, 0) } < 0 {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    } else {
                        pend_dma.push_back(AsyncDma { vf, slot: dslot, req: c, fid, mbytes });
                    }
                } else {
                    // Strict synchronous FIFO DPI (m0/m1 baseline!)
                    if !dma_read_sync(vf_pair[0], c.arg0, arg.dma_buf_va, arg.dma_buf_iova, mbytes as u32, c.seq) {
                        sh.stats[wid].corrupt.fetch_add(1, Ordering::Relaxed);
                    }
                    sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                    sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 1, arg.dma_buf_iova, mbytes);
                }
            } else {
                // Drain bulk-ring pending DMAs before pinned short packet (strict FIFO on Bulk Ring!)
                if sh.scheme == Scheme::DHol6plus2 && is_bulk_62 {
                    while let Some(front) = pend_dma.front() {
                        let mut last_idx = 0u16;
                        let mut err = false;
                        if unsafe { ffi::rte_dma_completed(front.vf, 0, 1, &mut last_idx, &mut err) } == 0 {
                            continue;
                        }
                        let pd = pend_dma.pop_front().unwrap();
                        sh.stats[wid].dma_pkts.fetch_add(1, Ordering::Relaxed);
                        sink.commit_one(pd.req.seq, pd.req.tsc, pd.fid, pd.req.flow_seq, pd.req.tag, 1, arg.dma_buf_iova + (pd.slot * DMA_SLOT_BYTES) as u64, pd.mbytes);
                    }
                }
                sink.commit_one(c.seq, c.tsc, fid, c.flow_seq, c.tag, 0, sh.bar4_iova + (ring_off + slot * CELL_STRIDE) as u64, mbytes);
            }
        }
        sink.flush_eth();
        sink.flush_credit();
    }

    extern "C" fn worker_main(raw_arg: *mut c_void) -> i32 {
        let arg = unsafe { &*(raw_arg as *const WorkerArg) };
        let sh = &arg.shared;
        let mut last_gen = 0u64;
        while !sh.stop.load(Ordering::Relaxed) {
            if !sh.active.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            let g = sh.run_gen.load(Ordering::Acquire);
            if g == last_gen {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            last_gen = g;
            match sh.scheme {
                Scheme::S0Base | Scheme::S0b1c4dpi => run_s0_base(arg),
                Scheme::S1NeonRob => run_s1_neon_rob(arg),
                Scheme::S2ArgonEpoch16 => run_s2_argon_epoch16(arg),
                Scheme::S3Argon8in1 => run_s3_argon_8in1(arg),
                Scheme::S4CarbonNcWb => run_s4_carbon_nc_wb(arg),
                Scheme::S5CarbonRevhead => run_s5_carbon_revhead(arg),
                Scheme::S6HwSso | Scheme::DHolSso => run_s6_hw_sso(arg),
                Scheme::DStatic4 | Scheme::DHolFifo | Scheme::DHolWflow | Scheme::DHolIndma | Scheme::DHol6plus2 => {
                    run_phase_d_rings(arg)
                }
            }
        }
        0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let app_args = init_eal()?;
        let args = Args::parse_from(app_args);
        if args.restore {
            restore_defaults(SLOT)?;
            println!("mrv265_card: restored BAR4 slot 15 and PEM0 outbound regions");
            unsafe { ffi::rte_eal_cleanup() };
            return Ok(());
        }

        let nb_workers = match args.scheme {
            Scheme::S0Base | Scheme::S0b1c4dpi | Scheme::S5CarbonRevhead => 1,
            Scheme::DHol6plus2 => 8,
            _ => args.cores.clamp(1, MAX_CARD_CORES),
        };
        let lcores = worker_lcores(nb_workers)?;
        let cpus: Vec<usize> = lcores.iter().map(|&c| c as usize).collect();

        // 1. Reserve 4 MiB physically contiguous BAR4 slot-15 memzone (valid IOVA for NIX0 zero-copy!)
        let bar4_name = CString::new("mrv265_bar4_slot15")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(bar4_name.as_ptr(), SLOT_BYTES, 0, SLOT_BYTES as u32)
        };
        if bar4_mz.is_null() {
            return Err(format!("bar4 memzone reserve failed: {}", dpdk_err()).into());
        }
        let bar4_wb_va = unsafe { ffi::dpdk_sys_memzone_addr(bar4_mz) as *mut u8 };
        let bar4_iova = unsafe { ffi::dpdk_sys_memzone_iova(bar4_mz) };
        unsafe { ptr::write_bytes(bar4_wb_va, 0, SLOT_BYTES) };
        let bar4_pa = virt_to_phys(bar4_wb_va as usize)?;
        if (bar4_pa & (SLOT_BYTES as u64 - 1)) != 0 {
            return Err(format!("bar4_pa {bar4_pa:#x} not 4 MiB aligned").into());
        }

        // Write READY cookie & zero NONCE before mapping / claiming BAR4 slot 15
        unsafe {
            ptr::write_volatile(bar4_wb_va.add(READY_OFFSET) as *mut u64, READY);
            ptr::write_volatile(bar4_wb_va.add(NONCE_OFFSET) as *mut u64, 0);
        }

        // 2. Map BAR4 slot 15 via /dev/bar4_mair (enable_custom_mair=0)
        let _nc_map_hold: Option<Bar4NcMapping>;
        let _split_map_hold: Option<Bar4SplitMapping>;
        let (nc_ptr, wb_ptr, map_desc) = if args.scheme.uses_split_map() {
            let sm = Bar4SplitMapping::open_and_map_split(&args.bar4_dev, bar4_wb_va, bar4_pa, SPLIT_NC_BYTES)?;
            let desc = format!("split(nc={:#x},wb={:#x})", sm.nc_par_el1, sm.wb_par_el1);
            let np = sm.nc_ptr();
            let wp = sm.wb_ptr();
            _nc_map_hold = None;
            _split_map_hold = Some(sm);
            (np, wp, desc)
        } else {
            let nm = Bar4NcMapping::open_and_map(&args.bar4_dev, bar4_wb_va, bar4_pa)?;
            let desc = format!("normal_nc({:#x})", nm.par_el1);
            let np = nm.as_ptr();
            _split_map_hold = None;
            _nc_map_hold = Some(nm);
            (np, ptr::null_mut(), desc)
        };

        // Claim PEM0 BAR4 slot 15 -> bar4_pa (auto-restored on Drop!)
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;

        // 3. Open 4x CN106 DPI FromHost VFs (0000:06:00.1-.4 -> host pf 0 vf 1)
        let mut dma_devs = Vec::new();
        for name in args.dma_devs.split(',').filter(|s| !s.is_empty()) {
            let cn = CString::new(name)?;
            let dev_id = unsafe { ffi::rte_dma_get_dev_id_by_name(cn.as_ptr()) };
            if dev_id >= 0 {
                let rc = unsafe { ffi::dpdk_sys_dma_setup_pcie(dev_id as i16, 4096, false, 0, 0, 1) };
                if rc == 0 && unsafe { ffi::rte_dma_start(dev_id as i16) } == 0 {
                    dma_devs.push(dev_id as i16);
                } else {
                    return Err(format!("DPI VF {name} setup/start failed: rc={rc} {}", dpdk_err()).into());
                }
            }
        }
        if dma_devs.is_empty() {
            return Err("no DPI VFs initialized (pass -a 0000:06:00.1 .. .4 to EAL)".into());
        }

        // 4. Optional CN106 Native RVU_SSO (`0002:07:00.0`)
        let mut sso_dev_id = 0u8;
        let mut sso_ws_bases = vec![0u64; nb_workers];
        if args.scheme.uses_sso() {
            let mut mq = 0u32;
            let mut mp = 0u32;
            let rc = unsafe {
                ffi::dpdk_sys_sso_init_ordered(&mut sso_dev_id, 1, nb_workers as u8, 4096, &mut mq, &mut mp)
            };
            if rc != 0 {
                return Err(format!("SSO init failed: rc={rc} {}", dpdk_err()).into());
            }
            for w in 0..nb_workers {
                sso_ws_bases[w] = unsafe { ffi::dpdk_sys_sso_hws_base(sso_dev_id, w as u8) };
            }
            eprintln!("mrv265_card: RVU_SSO ready (dev={sso_dev_id} max_q={mq} max_p={mp} ports={nb_workers})");
        }

        // 5. Optional real `eth0` (`0002:02:00.0`) TX commit (striped 32-line header template!)
        let mut eth_port = 0u16;
        let mut txq0 = ffi::dpdk_sys_cn10k_txq_info {
            send_hdr_w0: 0,
            fc_mem_addr: 0,
            lmt_base: 0,
            io_addr: 0,
            sqes_per_sqb_log2: 0,
            nb_sqb_bufs_adj: 0,
            flag: 0,
        };
        let hdr_name = CString::new("mrv265_eth_hdr")?;
        let hdr_mz = unsafe { ffi::dpdk_sys_memzone_reserve_contig(hdr_name.as_ptr(), 4096, 0, 128) };
        let hdr_iova = unsafe { ffi::dpdk_sys_memzone_iova(hdr_mz) };
        let hdr_addr = unsafe { ffi::dpdk_sys_memzone_addr(hdr_mz) as *mut u8 };
        {
            // Fill 32 striped 128 B lines with valid 42 B Eth/IPv4/UDP header (dst MAC 02:15:50:00:00:01)
            let mut h = [0u8; 42];
            h[0..6].copy_from_slice(&[0x02, 0x15, 0x50, 0x00, 0x00, 0x01]);
            h[6..12].copy_from_slice(&[0x40, 0x60, 0x5a, 0x02, 0xed, 0x68]);
            h[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
            h[14] = 0x45;
            let ip_len: u16 = args.msg_bytes.saturating_sub(18).max(46);
            h[16..18].copy_from_slice(&ip_len.to_be_bytes());
            h[20..22].copy_from_slice(&0x4000u16.to_be_bytes());
            h[22] = 64;
            h[23] = 17;
            h[26..30].copy_from_slice(&[10, 10, 100, 2]);
            h[30..34].copy_from_slice(&[10, 10, 100, 1]);
            h[34..36].copy_from_slice(&12345u16.to_be_bytes());
            h[36..38].copy_from_slice(&54321u16.to_be_bytes());
            h[38..40].copy_from_slice(&(ip_len - 20).to_be_bytes());
            for i in 0..32 {
                unsafe { ptr::copy_nonoverlapping(h.as_ptr(), hdr_addr.add(i * 128), 42) };
            }
        }
        if args.with_eth0 {
            let ec = CString::new(args.eth_dev.as_str())?;
            if unsafe { ffi::rte_eth_dev_get_port_by_name(ec.as_ptr(), &mut eth_port) } != 0 {
                return Err(format!("eth0 {} not found", args.eth_dev).into());
            }
            let tx_off = unsafe {
                ffi::dpdk_sys_tx_offload_multi_segs() | ffi::dpdk_sys_tx_offload_mt_lockfree()
            };
            let rc = unsafe { ffi::dpdk_sys_eth_dev_configure_ex(eth_port, 1, 1, 1500, 0, 0, tx_off) };
            if rc != 0 {
                return Err(format!("eth0 configure failed: {rc}").into());
            }
            let pname = CString::new("m265_eth_mp")?;
            let mp = unsafe { ffi::rte_pktmbuf_pool_create(pname.as_ptr(), 4096, 256, 0, 2048, 0) };
            let rc = unsafe { ffi::dpdk_sys_eth_dev_tx_queue_setup_fast(eth_port, 0, 2048, 0, tx_off) };
            if rc != 0 {
                return Err(format!("eth0 tx_q setup failed: {rc}").into());
            }
            let rc = unsafe { ffi::rte_eth_rx_queue_setup(eth_port, 0, 512, 0, ptr::null(), mp) };
            if rc != 0 {
                return Err(format!("eth0 rx_q setup failed: {rc}").into());
            }
            let _ = unsafe { ffi::dpdk_sys_eth_disable_flow_ctrl(eth_port) };
            let rc = unsafe { ffi::rte_eth_dev_start(eth_port) };
            if rc != 0 {
                return Err(format!("eth0 start failed: {rc}").into());
            }
            if unsafe { ffi::dpdk_sys_cn10k_txq_inspect(eth_port, 0, &mut txq0) } != 0 {
                return Err("eth0 txq0 inspect failed".into());
            }
        }

        // 6. Claim PEM0 outbound WC windows (strictly 255..=248)
        let mut out_wins: Vec<OutboundWindow> = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            out_wins.push(OutboundWindow::claim(255 - w, 0, 1, true)?);
        }

        // 7. Allocate per-worker 2 MiB DMA staging buffers
        let mut dma_mzs = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            let dn = CString::new(format!("m265_dma_buf_{w}"))?;
            let mz = unsafe { ffi::dpdk_sys_memzone_reserve_contig(dn.as_ptr(), 2 << 20, 0, 4096) };
            if mz.is_null() {
                return Err(format!("dma_buf_{w} reserve failed").into());
            }
            dma_mzs.push(mz);
        }

        let shared = Arc::new(SharedState {
            scheme: args.scheme,
            work_mode: args.work_mode,
            nb_workers,
            msg_bytes: args.msg_bytes,
            wb_civac: args.wb_civac,
            credit_step: args.credit_step,
            nc_ptr,
            wb_ptr,
            bar4_iova,
            hdr_iova,
            with_eth0: args.with_eth0,
            eth_port,
            txq0,
            dma_devs: dma_devs.clone(),
            sso_dev_id,
            sso_ws_bases,
            active: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            run_gen: AtomicU64::new(0),
            out_ptrs: std::array::from_fn(|_| AtomicU64::new(0)),
            commit_idx: AlignedAtomic(AtomicU64::new(0)),
            tx_epoch: AlignedAtomic(AtomicU64::new(0)),
            open_epoch: AlignedAtomic(AtomicU64::new(0)),
            commit_ticket: AlignedAtomic(AtomicU64::new(0)),
            neon_dispatch_seq: AlignedAtomic(AtomicU64::new(0)),
            neon_chunk_token: AlignedAtomic(AtomicU64::new(0)),
            flow_expected: (0..MAX_FLOWS).map(|_| AlignedAtomic(AtomicU64::new(1))).collect(),
            neon_rob: (0..NEON_ROB_SLOTS)
                .map(|_| NeonRobEntry {
                    ready: AtomicU64::new(0),
                    seq: 0,
                    tsc: 0,
                    flow_id: 0,
                    flow_seq: 0,
                    tag: 0,
                    pad0: 0,
                    pad1: 0,
                })
                .collect(),
            stats: (0..nb_workers).map(|_| WorkerStats::new()).collect(),
        });

        let sh_ctrlc = shared.clone();
        ctrlc::set_handler(move || {
            sh_ctrlc.active.store(false, Ordering::Release);
            sh_ctrlc.stop.store(true, Ordering::Release);
        })?;

        let mut worker_args: Vec<WorkerArg> = (0..nb_workers)
            .map(|w| WorkerArg {
                shared: shared.clone(),
                wid: w,
                lcore_id: lcores[w],
                dma_buf_va: unsafe { ffi::dpdk_sys_memzone_addr(dma_mzs[w]) as *mut u8 },
                dma_buf_iova: unsafe { ffi::dpdk_sys_memzone_iova(dma_mzs[w]) },
            })
            .collect();

        for w in 0..nb_workers {
            let rc = unsafe {
                ffi::rte_eal_remote_launch(
                    Some(worker_main),
                    (&mut worker_args[w] as *mut WorkerArg).cast(),
                    lcores[w],
                )
            };
            if rc != 0 {
                return Err(format!("remote_launch worker {w} failed").into());
            }
        }

        let pmu = CardPmu::open(&cpus)?;
        let lease_listener = TcpListener::bind(&args.control)?;
        let rpc_listener = TcpListener::bind(&args.rpc)?;
        rpc_listener.set_nonblocking(true)?;
        let nonce_word: &AtomicU64 = unsafe { &*(bar4_wb_va.add(NONCE_OFFSET) as *const AtomicU64) };

        thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let _lease_srv = lease::serve(scope, lease_listener, nonce_word)?;
            println!(
                "MRV265_CARD READY scheme={} work_mode={:?} cores={} msg_bytes={} map={} dma_vfs={} sso={} eth0={}",
                args.scheme.as_str(),
                args.work_mode,
                nb_workers,
                args.msg_bytes,
                map_desc,
                dma_devs.len(),
                args.scheme.uses_sso(),
                args.with_eth0
            );

            let out_wins_mtx = Mutex::new(out_wins);
            let mut snap0: Option<(CardPmuSnap, u64, u64, u64)> = None;

            while !shared.stop.load(Ordering::Relaxed) {
                match rpc_listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let mut reader = BufReader::new(stream.try_clone()?);
                        let mut line = String::new();
                        while reader.read_line(&mut line)? > 0 {
                            let cmd = line.trim();
                            let parts: Vec<&str> = cmd.split_whitespace().collect();
                            if parts.is_empty() {
                                line.clear();
                                continue;
                            }
                            match parts[0] {
                                "ATTACH" => {
                                    // ATTACH <host_iova_hex> <host_len_bytes>
                                    let host_iova = u64::from_str_radix(parts[1].trim_start_matches("0x"), 16)?;
                                    let host_len: usize = parts[2].parse()?;
                                    let base = host_iova & !(OUTBOUND_REGION_BYTES - 1);
                                    let off = (host_iova - base) as usize;
                                    let mut wins = out_wins_mtx.lock().unwrap();
                                    for (w, win) in wins.iter_mut().enumerate() {
                                        win.retarget_range(base, off, host_len)?;
                                        shared.out_ptrs[w].store(win.as_ptr() as u64, Ordering::Release);
                                    }
                                    writeln!(stream, "{{\"ok\":true,\"cores\":{nb_workers}}}")?;
                                }
                                "START" => {
                                    shared.active.store(false, Ordering::Release);
                                    thread::sleep(Duration::from_millis(2));
                                    // Zero BAR4 ring body (preserve top 64 KiB READY/NONCE!)
                                    unsafe {
                                        ptr::write_bytes(bar4_wb_va, 0, SLOT_BYTES - 65536);
                                        ptr::write_bytes(bar4_wb_va.add(DOORBELL_OFFSET), 0, 256);
                                    }
                                    if let Some(nm) = &_nc_map_hold {
                                        nm.clean_inval()?;
                                    }
                                    if let Some(sm) = &_split_map_hold {
                                        sm.clean_inval()?;
                                    }
                                    shared.reset_run();
                                    if args.scheme.uses_sso() {
                                        // Seed single ATOMIC(RING) probe token (seq = 1 => u64 = 1<<3)
                                        let enq = unsafe {
                                            ffi::dpdk_sys_sso_enqueue_one(sso_dev_id, 0, 0, 0, 1, 0x7FFFF, 1 << 3)
                                        };
                                        if enq != 1 {
                                            writeln!(stream, "{{\"ok\":false,\"err\":\"sso seed failed\"}}")?;
                                            line.clear();
                                            continue;
                                        }
                                    }
                                    shared.run_gen.fetch_add(1, Ordering::AcqRel);
                                    shared.active.store(true, Ordering::Release);
                                    writeln!(stream, "{{\"ok\":true}}")?;
                                }
                                "SNAP_START" => {
                                    let p0 = pmu.snap()?;
                                    let t0: u64 = shared.stats.iter().map(|s| s.taken.load(Ordering::Relaxed)).sum();
                                    let b0: u64 = shared.stats.iter().map(|s| s.bypass_pkts.load(Ordering::Relaxed)).sum();
                                    let e0: u64 = shared.stats.iter().map(|s| s.eth_pkts.load(Ordering::Relaxed)).sum();
                                    snap0 = Some((p0, t0, b0, e0));
                                    writeln!(stream, "{{\"ok\":true}}")?;
                                }
                                "SNAP_END" => {
                                    let p1 = pmu.snap()?;
                                    let t1: u64 = shared.stats.iter().map(|s| s.taken.load(Ordering::Relaxed)).sum();
                                    let b1: u64 = shared.stats.iter().map(|s| s.bypass_pkts.load(Ordering::Relaxed)).sum();
                                    let e1: u64 = shared.stats.iter().map(|s| s.eth_pkts.load(Ordering::Relaxed)).sum();
                                    let emp: u64 = shared.stats.iter().map(|s| s.empty_polls.load(Ordering::Relaxed)).sum();
                                    let cor: u64 = shared.stats.iter().map(|s| s.corrupt.load(Ordering::Relaxed)).sum();
                                    let par: u64 = shared.stats.iter().map(|s| s.partial.load(Ordering::Relaxed)).sum();
                                    let ooo: u64 = shared.stats.iter().map(|s| s.ooo.load(Ordering::Relaxed)).sum();
                                    let dma: u64 = shared.stats.iter().map(|s| s.dma_pkts.load(Ordering::Relaxed)).sum();
                                    if let Some((p0, t0, b0, e0)) = snap0.take() {
                                        let (pmu_json, _) = pmu.delta_json(&p0, &p1);
                                        writeln!(
                                            stream,
                                            "{{\"ok\":true,\"taken_win\":{},\"taken_total\":{t1},\"bypass_win\":{},\"eth_win\":{},\"empty_polls\":{emp},\"corrupt\":{cor},\"partial\":{par},\"ooo\":{ooo},\"dma_pkts\":{dma},\"pmu\":{pmu_json}}}",
                                            t1 - t0, b1 - b0, e1 - e0
                                        )?;
                                    } else {
                                        writeln!(stream, "{{\"ok\":false,\"err\":\"no snap_start\"}}")?;
                                    }
                                }
                                "STOP" => {
                                    shared.active.store(false, Ordering::Release);
                                    thread::sleep(Duration::from_millis(5));
                                    if args.scheme.uses_sso() {
                                        // Drain leftover seeded SSO token cleanly
                                        let mut f = 0u32;
                                        let mut s = 0u8;
                                        let mut u = 0u64;
                                        for _ in 0..2000 {
                                            if unsafe { ffi::dpdk_sys_sso_dequeue_one(sso_dev_id, 0, &mut f, &mut s, &mut u) } != 0 {
                                                unsafe { ffi::dpdk_sys_sso_swtag_flush(shared.sso_ws_bases[0]) };
                                                break;
                                            }
                                        }
                                    }
                                    writeln!(stream, "{{\"ok\":true}}")?;
                                }
                                "DETACH" => {
                                    shared.active.store(false, Ordering::Release);
                                    thread::sleep(Duration::from_millis(5));
                                    let mut wins = out_wins_mtx.lock().unwrap();
                                    for (w, win) in wins.iter_mut().enumerate() {
                                        shared.out_ptrs[w].store(0, Ordering::Release);
                                        let _ = win.detach();
                                    }
                                    writeln!(stream, "{{\"ok\":true}}")?;
                                }
                                "QUIT" => {
                                    shared.active.store(false, Ordering::Release);
                                    shared.stop.store(true, Ordering::Release);
                                    writeln!(stream, "{{\"ok\":true}}")?;
                                    break;
                                }
                                _ => {
                                    writeln!(stream, "{{\"ok\":false,\"err\":\"unknown cmd\"}}")?;
                                }
                            }
                            line.clear();
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(())
        })?;

        shared.active.store(false, Ordering::Release);
        shared.stop.store(true, Ordering::Release);
        for &lc in &lcores {
            unsafe { ffi::rte_eal_wait_lcore(lc) };
        }
        if args.scheme.uses_sso() {
            unsafe { ffi::dpdk_sys_sso_stop_close(sso_dev_id) };
        }
        if args.with_eth0 {
            unsafe { ffi::rte_eth_dev_stop(eth_port) };
        }
        for d in dma_devs {
            unsafe {
                ffi::rte_dma_stop(d);
                ffi::rte_dma_close(d);
            }
        }
        unsafe {
            for mz in dma_mzs {
                ffi::rte_memzone_free(mz);
            }
            ffi::rte_memzone_free(hdr_mz);
            ffi::rte_memzone_free(bar4_mz);
            ffi::rte_eal_cleanup();
        }
        Ok(())
    }
}
