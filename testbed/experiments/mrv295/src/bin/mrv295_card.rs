//! MRV-295 CN106 card-side benchmark (aarch64, root).
//!
//! Compares fence-free `MOVDIR64B` DirectPush (`push-gen`, `push-mem`) against
//! CN106 DPI `FromHost` DMA (`dma-write`, `dma-zerocopy`) across packet sizes
//! 64 B .. 4096 B with full per-64B-line integrity verification and 100%
//! non-multiplexed Card PMU (TAD + PMUv3).

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv295_card runs on the aarch64 CN106 card");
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
    use std::error::Error;
    use std::ffi::{CStr, CString};
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::raw::{c_char, c_void};
    use std::os::unix::fs::FileExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::Parser;
    use dpdk_sys as ffi;
    use mrv295::{
        BAR4_LANE_BYTES, CREDIT_BASE_OFFSET, CREDIT_STRIDE, CreditCell, DMA_DESC_SLOTS, DmaDesc,
        Line64, MAX_CARD_CORES, MAX_MSG_BYTES, REPLY_LANE_BYTES, REPLY_RING_SLOTS,
        REPLY_SLOT_STRIDE, ReplyCell, SLOT_BYTES, push_slots_per_core,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::pmu::{PerfCounter, PerfSample};

    const MODE_PUSH_GEN: u64 = 0;
    const MODE_PUSH_MEM: u64 = 1;
    const MODE_DMA_WRITE: u64 = 2;
    const MODE_DMA_ZEROCOPY: u64 = 3;

    const WORK_ONEWAY: u64 = 0;
    const WORK_CLOSED: u64 = 1;

    const DMA_RING_SLOTS: usize = 512;
    const DMA_RING_MASK: usize = DMA_RING_SLOTS - 1;
    const MAX_DMA_INFLIGHT: usize = 256;

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, default_value_t = 4)]
        cores: usize,
        #[arg(long, default_value = "0000:06:00.1,0000:06:00.2,0000:06:00.3,0000:06:00.4")]
        dma_devs: String,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_dev: String,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        control: String,
        #[arg(long, default_value = "10.10.0.2:7527")]
        rpc: String,
        #[arg(long)]
        restore: bool,
    }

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
    unsafe fn load_4x64b_ldpq(base: *const u8) -> [[u64; 8]; 4] {
        let (q0, q1, q2, q3): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q4, q5, q6, q7): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q8, q9, q10, q11): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q12, q13, q14, q15): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        unsafe {
            let p1 = base.add(64);
            let p2 = base.add(128);
            let p3 = base.add(192);
            asm!(
                "ldp {q0:q}, {q1:q}, [{p0}, #0]",
                "ldp {q2:q}, {q3:q}, [{p0}, #32]",
                "ldp {q4:q}, {q5:q}, [{p1}, #0]",
                "ldp {q6:q}, {q7:q}, [{p1}, #32]",
                "ldp {q8:q}, {q9:q}, [{p2}, #0]",
                "ldp {q10:q}, {q11:q}, [{p2}, #32]",
                "ldp {q12:q}, {q13:q}, [{p3}, #0]",
                "ldp {q14:q}, {q15:q}, [{p3}, #32]",
                p0 = in(reg) base, p1 = in(reg) p1, p2 = in(reg) p2, p3 = in(reg) p3,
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
    unsafe fn write_cell_wc(dst: *mut u8, cell: &[u64; 8]) {
        unsafe { store64_gathered(dst, cell) };
    }

    // -------------------------------------------------------------------------
    // Card PMU (TAD + ARMv8 PMUv3, 100.0% non-multiplexed)
    // -------------------------------------------------------------------------
    fn read_sysfs_u32(path: &str) -> Result<u32, String> {
        let s = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let tok = s.trim().split(&[',', '-'][..]).next().unwrap_or("");
        tok.parse::<u32>()
            .map_err(|e| format!("parse {path} ({tok:?}): {e}"))
    }

    const TAD_EVENTS: &[(&str, u64)] = &[
        ("tad_req_msh_in_any", 0x01),
        ("tad_snp_msh_out_any", 0x14),
        ("tad_snp_msh_out_exlmn", 0x16),
        ("tad_hit_any", 0x1f),
    ];

    const CORE_EVENTS: &[(&str, u64)] = &[
        ("cpu_cycles", 0x0011),
        ("inst_retired", 0x0008),
        ("l1d_cache_refill", 0x0003),
        ("l2d_cache_refill", 0x0017),
        ("l2d_cache_inval", 0x0058),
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
                min_pct = min_pct.min(d.running_ratio() * 100.0);
                tad_kv.push(format!("\"{name}\":{}", d.value));
            }
            let (mut s_cyc, mut s_ins, mut s_l1r, mut s_l2r, mut s_l2i) = (0u64, 0, 0, 0, 0);
            for (ci, (_, cs)) in self.cores.iter().enumerate() {
                for (ei, (name, _)) in cs.iter().enumerate() {
                    let d = b.cores[ci][ei].delta_since(a.cores[ci][ei]);
                    min_pct = min_pct.min(d.running_ratio() * 100.0);
                    match *name {
                        "cpu_cycles" => s_cyc += d.value,
                        "inst_retired" => s_ins += d.value,
                        "l1d_cache_refill" => s_l1r += d.value,
                        "l2d_cache_refill" => s_l2r += d.value,
                        "l2d_cache_inval" => s_l2i += d.value,
                        _ => {}
                    }
                }
            }
            let ncores = self.cores.len().max(1) as f64;
            let avg_ghz = (s_cyc as f64 / ncores / dt) / 1e9;
            let json = format!(
                "{{\"dt_s\":{dt:.6},\"min_running_pct\":{min_pct:.3},\"avg_ghz\":{avg_ghz:.3},\"cpu_cycles\":{s_cyc},\"inst_retired\":{s_ins},\"l1d_refill\":{s_l1r},\"l2d_refill\":{s_l2r},\"l2d_inval\":{s_l2i},{}}}",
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
        let mut cstrings: Vec<CString> = Vec::with_capacity(eal_args.len());
        for a in eal_args {
            cstrings.push(CString::new(a.as_str())?);
        }
        let mut ptrs: Vec<*mut c_char> = cstrings.iter().map(|s| s.as_ptr() as *mut c_char).collect();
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

    fn worker_lcores(nb: usize) -> Result<Vec<u32>, Box<dyn Error>> {
        let mut out = Vec::new();
        let mut id = unsafe { ffi::rte_get_next_lcore(u32::MAX, 1, 0) };
        while id < unsafe { ffi::dpdk_sys_max_lcore() } && out.len() < nb {
            out.push(id);
            id = unsafe { ffi::rte_get_next_lcore(id, 1, 0) };
        }
        if out.len() < nb {
            return Err(format!("need {nb} worker lcores, found {}", out.len()).into());
        }
        Ok(out)
    }
    #[repr(C, align(64))]
    struct WorkerStats {
        done: AtomicU64,
        bad: AtomicU64,
        torn: AtomicU64,
        ooo_retries: AtomicU64,
        dma_stale: AtomicU64,
        dma_failed: AtomicU64,
        parked_gen: AtomicU64,
    }

    impl WorkerStats {
        fn new() -> Self {
            Self {
                done: AtomicU64::new(0),
                bad: AtomicU64::new(0),
                torn: AtomicU64::new(0),
                ooo_retries: AtomicU64::new(0),
                dma_stale: AtomicU64::new(0),
                dma_failed: AtomicU64::new(0),
                parked_gen: AtomicU64::new(0),
            }
        }
        fn reset(&self) {
            self.done.store(0, Ordering::Relaxed);
            self.bad.store(0, Ordering::Relaxed);
            self.torn.store(0, Ordering::Relaxed);
            self.ooo_retries.store(0, Ordering::Relaxed);
            self.dma_stale.store(0, Ordering::Relaxed);
            self.dma_failed.store(0, Ordering::Relaxed);
        }
    }

    struct SharedState {
        nc_ptr: *mut u8,
        dma_devs: Vec<i16>,
        mode: AtomicU64,
        work_mode: AtomicU64,
        msg_bytes: AtomicUsize,
        credit_step: AtomicU64,
        active_cores: AtomicUsize,
        active: AtomicBool,
        stop: AtomicBool,
        run_gen: AtomicU64,
        out_ptrs: [AtomicU64; MAX_CARD_CORES],
        stats: Vec<WorkerStats>,
    }

    unsafe impl Send for SharedState {}
    unsafe impl Sync for SharedState {}

    struct WorkerArg {
        shared: Arc<SharedState>,
        wid: usize,
        dma_buf_va: *mut u8,
        dma_buf_iova: u64,
    }

    #[derive(Clone, Copy, Default)]
    struct DmaInflight {
        seq: u64,
        tsc: u64,
        slot_idx: u64,
        buf_slot: usize,
        zerocopy: bool,
    }

    extern "C" fn worker_main(arg: *mut c_void) -> i32 {
        let wa = unsafe { &*(arg as *const WorkerArg) };
        let sh = &wa.shared;
        let wid = wa.wid;
        let st = &sh.stats[wid];
        let lane_nc = unsafe { sh.nc_ptr.add(wid * BAR4_LANE_BYTES) };
        let vf = sh.dma_devs[wid % sh.dma_devs.len()];

        let mut dma_ring = [DmaInflight::default(); DMA_RING_SLOTS];
        let mut last_gen = 0u64;

        while !sh.stop.load(Ordering::Relaxed) {
            let cur_gen = sh.run_gen.load(Ordering::Acquire);
            if !sh.active.load(Ordering::Acquire) || cur_gen == last_gen {
                st.parked_gen.store(cur_gen, Ordering::Release);
                thread::sleep(Duration::from_micros(50));
                continue;
            }
            last_gen = cur_gen;
            let active_cores = sh.active_cores.load(Ordering::Acquire);
            if wid >= active_cores {
                while sh.active.load(Ordering::Acquire) && !sh.stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_micros(100));
                }
                st.parked_gen.store(cur_gen, Ordering::Release);
                continue;
            }

            let mode = sh.mode.load(Ordering::Acquire);
            let work_mode = sh.work_mode.load(Ordering::Acquire);
            let msg_bytes = sh.msg_bytes.load(Ordering::Acquire);
            let n_lines = msg_bytes / 64;
            let credit_step = sh.credit_step.load(Ordering::Acquire).max(1);
            let out_base = sh.out_ptrs[wid].load(Ordering::Acquire) as *mut u8;
            let reply_base = unsafe { out_base.add(wid * REPLY_LANE_BYTES) };
            let credit_dst = unsafe { out_base.add(CREDIT_BASE_OFFSET + wid * CREDIT_STRIDE) };

            let mut local_done = 0u64;
            let mut local_bad = 0u64;
            let mut local_torn = 0u64;
            let mut local_ooo = 0u64;
            let mut local_stale = 0u64;
            let mut local_dma_fail = 0u64;
            let mut last_cred = 0u64;

            if mode == MODE_PUSH_GEN || mode == MODE_PUSH_MEM {
                let slots = push_slots_per_core(msg_bytes);
                let slot_mask = slots - 1;
                let mut next_seq = 1u64;

                while sh.active.load(Ordering::Relaxed) && !sh.stop.load(Ordering::Relaxed) {
                    let slot = ((next_seq - 1) as usize) & slot_mask;
                    let pkt_ptr = unsafe { lane_nc.add(slot * msg_bytes) };

                    if mode == MODE_PUSH_GEN {
                        // Fast path: 4-packet u4 (MLP=4) pipelined MT_NORMAL_NC polling for 64 B oneway
                        if work_mode == WORK_ONEWAY && n_lines == 1 && (slot & 3) == 0 {
                            let ws = unsafe { load_4x64b_ldpq(pkt_ptr) };
                            let mut hit = 0u64;
                            for i in 0..4usize {
                                if Line64::verify_dynamic(&ws[i], next_seq + i as u64, 0) {
                                    hit += 1;
                                } else {
                                    break;
                                }
                            }
                            if hit > 0 {
                                local_done += hit;
                                next_seq += hit;
                                if local_done - last_cred >= credit_step {
                                    last_cred = local_done;
                                    let cc = CreditCell::new(local_done, local_bad);
                                    let words: [u64; 8] = unsafe { std::mem::transmute(cc) };
                                    unsafe { write_cell_wc(credit_dst, &words) };
                                }
                            }
                            continue;
                        }
                        // Poll trigger line (last line L-1) first so lines 0..L-2 have likely landed.
                        let trigger_idx = (n_lines - 1) as u64;
                        let trig_w = unsafe { load_64b_ldpq(pkt_ptr.add((n_lines - 1) * 64)) };
                        if !Line64::verify_dynamic(&trig_w, next_seq, trigger_idx) {
                            continue;
                        }
                        let mut t0 = if n_lines == 1 { trig_w[1] } else { 0 };
                        let mut ok = true;

                        // Verify lines 0..n_lines-1 in batches of 4 where possible
                        let rem = n_lines - 1;
                        let mut k = 0usize;
                        while k + 4 <= rem {
                            let mut batch_ok = false;
                            for retry in 0..40_000u32 {
                                let ws = unsafe { load_4x64b_ldpq(pkt_ptr.add(k * 64)) };
                                if Line64::verify_dynamic(&ws[0], next_seq, k as u64)
                                    && Line64::verify_dynamic(&ws[1], next_seq, (k + 1) as u64)
                                    && Line64::verify_dynamic(&ws[2], next_seq, (k + 2) as u64)
                                    && Line64::verify_dynamic(&ws[3], next_seq, (k + 3) as u64)
                                {
                                    if k == 0 {
                                        t0 = ws[0][1];
                                    }
                                    if retry > 0 {
                                        local_ooo += 1;
                                    }
                                    batch_ok = true;
                                    break;
                                }
                                if !sh.active.load(Ordering::Relaxed) {
                                    break;
                                }
                            }
                            if !batch_ok {
                                ok = false;
                                break;
                            }
                            k += 4;
                        }
                        if ok {
                            while k < rem {
                                let mut line_ok = false;
                                for retry in 0..40_000u32 {
                                    let w = unsafe { load_64b_ldpq(pkt_ptr.add(k * 64)) };
                                    if Line64::verify_dynamic(&w, next_seq, k as u64) {
                                        if k == 0 {
                                            t0 = w[1];
                                        }
                                        if retry > 0 {
                                            local_ooo += 1;
                                        }
                                        line_ok = true;
                                        break;
                                    }
                                    if !sh.active.load(Ordering::Relaxed) {
                                        break;
                                    }
                                }
                                if !line_ok {
                                    ok = false;
                                    break;
                                }
                                k += 1;
                            }
                        }

                        if !ok {
                            if sh.active.load(Ordering::Relaxed) {
                                local_torn += 1;
                                local_bad += 1;
                            } else {
                                break;
                            }
                        }
                        local_done += 1;
                        if work_mode == WORK_CLOSED {
                            let rslot = ((next_seq - 1) as usize) & (REPLY_RING_SLOTS - 1);
                            let rc = ReplyCell::new(next_seq, t0, ok);
                            let words: [u64; 8] = unsafe { std::mem::transmute(rc) };
                            unsafe { write_cell_wc(reply_base.add(rslot * REPLY_SLOT_STRIDE), &words) };
                        } else if local_done - last_cred >= credit_step {
                            last_cred = local_done;
                            let cc = CreditCell::new(local_done, local_bad);
                            let words: [u64; 8] = unsafe { std::mem::transmute(cc) };
                            unsafe { write_cell_wc(credit_dst, &words) };
                        }
                        next_seq += 1;
                    } else {
                        // MODE_PUSH_MEM: host sends lines 1..L-1 first, line 0 LAST.
                        if work_mode == WORK_ONEWAY && n_lines == 1 && (slot & 3) == 0 {
                            let ws = unsafe { load_4x64b_ldpq(pkt_ptr) };
                            let mut hit = 0u64;
                            for i in 0..4usize {
                                if Line64::verify_push_mem_head(&ws[i], next_seq + i as u64).is_some() {
                                    hit += 1;
                                } else {
                                    break;
                                }
                            }
                            if hit > 0 {
                                local_done += hit;
                                next_seq += hit;
                                if local_done - last_cred >= credit_step {
                                    last_cred = local_done;
                                    let cc = CreditCell::new(local_done, local_bad);
                                    let words: [u64; 8] = unsafe { std::mem::transmute(cc) };
                                    unsafe { write_cell_wc(credit_dst, &words) };
                                }
                            }
                            continue;
                        }
                        let head_w = unsafe { load_64b_ldpq(pkt_ptr) };
                        let Some(slot_idx) = Line64::verify_push_mem_head(&head_w, next_seq) else {
                            continue;
                        };
                        let t0 = head_w[1];
                        let mut ok = true;
                        let mut k = 1usize;
                        while k + 4 <= n_lines {
                            let mut batch_ok = false;
                            for retry in 0..40_000u32 {
                                let ws = unsafe { load_4x64b_ldpq(pkt_ptr.add(k * 64)) };
                                if Line64::verify_static(&ws[0], slot_idx, k as u64)
                                    && Line64::verify_static(&ws[1], slot_idx, (k + 1) as u64)
                                    && Line64::verify_static(&ws[2], slot_idx, (k + 2) as u64)
                                    && Line64::verify_static(&ws[3], slot_idx, (k + 3) as u64)
                                {
                                    if retry > 0 {
                                        local_ooo += 1;
                                    }
                                    batch_ok = true;
                                    break;
                                }
                                if !sh.active.load(Ordering::Relaxed) {
                                    break;
                                }
                            }
                            if !batch_ok {
                                ok = false;
                                break;
                            }
                            k += 4;
                        }
                        if ok {
                            while k < n_lines {
                                let mut line_ok = false;
                                for retry in 0..40_000u32 {
                                    let w = unsafe { load_64b_ldpq(pkt_ptr.add(k * 64)) };
                                    if Line64::verify_static(&w, slot_idx, k as u64) {
                                        if retry > 0 {
                                            local_ooo += 1;
                                        }
                                        line_ok = true;
                                        break;
                                    }
                                    if !sh.active.load(Ordering::Relaxed) {
                                        break;
                                    }
                                }
                                if !line_ok {
                                    ok = false;
                                    break;
                                }
                                k += 1;
                            }
                        }
                        if !ok {
                            if sh.active.load(Ordering::Relaxed) {
                                local_torn += 1;
                                local_bad += 1;
                            } else {
                                break;
                            }
                        }
                        local_done += 1;
                        if work_mode == WORK_CLOSED {
                            let rslot = ((next_seq - 1) as usize) & (REPLY_RING_SLOTS - 1);
                            let rc = ReplyCell::new(next_seq, t0, ok);
                            let words: [u64; 8] = unsafe { std::mem::transmute(rc) };
                            unsafe { write_cell_wc(reply_base.add(rslot * REPLY_SLOT_STRIDE), &words) };
                        } else if local_done - last_cred >= credit_step {
                            last_cred = local_done;
                            let cc = CreditCell::new(local_done, local_bad);
                            let words: [u64; 8] = unsafe { std::mem::transmute(cc) };
                            unsafe { write_cell_wc(credit_dst, &words) };
                        }
                        next_seq += 1;
                    }
                }
            } else {
                // MODE_DMA_WRITE / MODE_DMA_ZEROCOPY
                let desc_mask = DMA_DESC_SLOTS - 1;
                let mut rx_seq = 1u64;
                let mut head_idx = 0usize; // next completion index
                let mut tail_idx = 0usize; // next submission index

                while sh.active.load(Ordering::Relaxed) && !sh.stop.load(Ordering::Relaxed) {
                    // 1. Poll up to 32 BAR4 descriptors (using u4 MLP=4 in oneway mode!) and enqueue DPI DMAs
                    let mut queued = 0usize;
                    while (tail_idx.wrapping_sub(head_idx)) < MAX_DMA_INFLIGHT && queued < 16 {
                        let dslot = ((rx_seq - 1) as usize) & desc_mask;
                        if work_mode == WORK_ONEWAY
                            && (dslot & 3) == 0
                            && (tail_idx.wrapping_sub(head_idx)) + 4 <= MAX_DMA_INFLIGHT
                            && queued + 4 <= 16
                        {
                            let ws = unsafe { load_4x64b_ldpq(lane_nc.add(dslot * 64)) };
                            let mut batch_ok = 0usize;
                            for i in 0..4usize {
                                let desc = DmaDesc::from_words(ws[i]);
                                if !desc.verify(rx_seq) {
                                    break;
                                }
                                let buf_slot = tail_idx & DMA_RING_MASK;
                                let dst_iova = wa.dma_buf_iova + (buf_slot * MAX_MSG_BYTES) as u64;
                                let rc = unsafe {
                                    ffi::rte_dma_copy(vf, 0, desc.host_iova, dst_iova, msg_bytes as u32, 0)
                                };
                                if rc < 0 {
                                    break;
                                }
                                dma_ring[buf_slot] = DmaInflight {
                                    seq: desc.seq,
                                    tsc: desc.tsc,
                                    slot_idx: desc.slot_idx,
                                    buf_slot,
                                    zerocopy: (desc.flags & 1) != 0,
                                };
                                tail_idx = tail_idx.wrapping_add(1);
                                rx_seq += 1;
                                queued += 1;
                                batch_ok += 1;
                            }
                            if batch_ok < 4 {
                                break;
                            }
                            continue;
                        }
                        let w = unsafe { load_64b_ldpq(lane_nc.add(dslot * 64)) };
                        let desc = DmaDesc::from_words(w);
                        if !desc.verify(rx_seq) {
                            break;
                        }
                        let buf_slot = tail_idx & DMA_RING_MASK;
                        let dst_iova = wa.dma_buf_iova + (buf_slot * MAX_MSG_BYTES) as u64;
                        let rc = unsafe {
                            ffi::rte_dma_copy(vf, 0, desc.host_iova, dst_iova, msg_bytes as u32, 0)
                        };
                        if rc < 0 {
                            break;
                        }
                        dma_ring[buf_slot] = DmaInflight {
                            seq: desc.seq,
                            tsc: desc.tsc,
                            slot_idx: desc.slot_idx,
                            buf_slot,
                            zerocopy: (desc.flags & 1) != 0,
                        };
                        tail_idx = tail_idx.wrapping_add(1);
                        rx_seq += 1;
                        queued += 1;
                    }
                    if queued > 0 {
                        let _ = unsafe { ffi::rte_dma_submit(vf, 0) };
                    }

                    // 2. Poll completed DPI DMAs
                    let inflight = tail_idx.wrapping_sub(head_idx);
                    if inflight > 0 {
                        let mut last = 0u16;
                        let mut failed = false;
                        let n = unsafe {
                            ffi::rte_dma_completed(vf, 0, inflight.min(32) as u16, &mut last, &mut failed)
                        };
                        if failed {
                            local_dma_fail += 1;
                            local_bad += 1;
                        }
                        if n > 0 {
                            // Mandatory Acquire fence (dmb ishld) before reading DMA buffers (MRV-265 nuance)
                            std::sync::atomic::fence(Ordering::Acquire);
                            for _ in 0..n {
                                let ent = dma_ring[head_idx & DMA_RING_MASK];
                                head_idx = head_idx.wrapping_add(1);
                                let buf_ptr = unsafe { wa.dma_buf_va.add(ent.buf_slot * MAX_MSG_BYTES) };
                                let mut ok = true;
                                if ent.zerocopy {
                                    for k in 0..n_lines {
                                        let w = unsafe { *(buf_ptr.add(k * 64) as *const [u64; 8]) };
                                        if !Line64::verify_static(&w, ent.slot_idx, k as u64) {
                                            ok = false;
                                            break;
                                        }
                                    }
                                } else {
                                    for k in 0..n_lines {
                                        let w = unsafe { *(buf_ptr.add(k * 64) as *const [u64; 8]) };
                                        if !Line64::verify_dynamic(&w, ent.seq, k as u64) {
                                            local_stale += 1;
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if !ok {
                                    local_bad += 1;
                                }
                                local_done += 1;
                                if work_mode == WORK_CLOSED {
                                    let rslot = ((ent.seq - 1) as usize) & (REPLY_RING_SLOTS - 1);
                                    let rc = ReplyCell::new(ent.seq, ent.tsc, ok);
                                    let words: [u64; 8] = unsafe { std::mem::transmute(rc) };
                                    unsafe { write_cell_wc(reply_base.add(rslot * REPLY_SLOT_STRIDE), &words) };
                                } else if local_done - last_cred >= credit_step {
                                    last_cred = local_done;
                                    let cc = CreditCell::new(local_done, local_bad);
                                    let words: [u64; 8] = unsafe { std::mem::transmute(cc) };
                                    unsafe { write_cell_wc(credit_dst, &words) };
                                }
                            }
                        }
                    }
                }

                // Drain any remaining inflight DMAs before parking so host can safely unmap
                let drain_deadline = Instant::now() + Duration::from_millis(200);
                while tail_idx.wrapping_sub(head_idx) > 0 && Instant::now() < drain_deadline {
                    let mut last = 0u16;
                    let mut failed = false;
                    let n = unsafe { ffi::rte_dma_completed(vf, 0, 32, &mut last, &mut failed) };
                    if n > 0 {
                        head_idx = head_idx.wrapping_add(n as usize);
                    }
                }
            }

            // Flush final credit in oneway mode
            if work_mode == WORK_ONEWAY && local_done > last_cred && !out_base.is_null() {
                let cc = CreditCell::new(local_done, local_bad);
                let words: [u64; 8] = unsafe { std::mem::transmute(cc) };
                unsafe { write_cell_wc(credit_dst, &words) };
            }

            st.done.store(local_done, Ordering::Relaxed);
            st.bad.store(local_bad, Ordering::Relaxed);
            st.torn.store(local_torn, Ordering::Relaxed);
            st.ooo_retries.store(local_ooo, Ordering::Relaxed);
            st.dma_stale.store(local_stale, Ordering::Relaxed);
            st.dma_failed.store(local_dma_fail, Ordering::Relaxed);
            st.parked_gen.store(cur_gen, Ordering::Release);
        }
        0
    }

    fn parse_mode(s: &str) -> Option<u64> {
        match s {
            "push-gen" => Some(MODE_PUSH_GEN),
            "push-mem" => Some(MODE_PUSH_MEM),
            "dma-write" => Some(MODE_DMA_WRITE),
            "dma-zerocopy" => Some(MODE_DMA_ZEROCOPY),
            _ => None,
        }
    }

    fn parse_work(s: &str) -> Option<u64> {
        match s {
            "oneway" => Some(WORK_ONEWAY),
            "closed" => Some(WORK_CLOSED),
            _ => None,
        }
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        if std::env::args().any(|a| a == "--restore") {
            restore_defaults(SLOT)?;
            println!("MRV295_CARD RESTORED");
            return Ok(());
        }

        let app_args = init_eal()?;
        let args = Args::parse_from(app_args);
        let nb_workers = args.cores.clamp(1, MAX_CARD_CORES);
        let lcores = worker_lcores(nb_workers)?;
        let cpus: Vec<usize> = lcores.iter().map(|&c| c as usize).collect();

        // 1. Reserve 4 MiB physically contiguous BAR4 slot-15 memzone
        let bar4_name = CString::new("mrv295_bar4_slot15")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(bar4_name.as_ptr(), SLOT_BYTES, 0, SLOT_BYTES as u32)
        };
        if bar4_mz.is_null() {
            return Err(format!("bar4 memzone reserve failed: {}", dpdk_err()).into());
        }
        let bar4_wb_va = unsafe { ffi::dpdk_sys_memzone_addr(bar4_mz) as *mut u8 };
        unsafe { ptr::write_bytes(bar4_wb_va, 0, SLOT_BYTES) };
        let bar4_pa = virt_to_phys(bar4_wb_va as usize)?;
        if (bar4_pa & (SLOT_BYTES as u64 - 1)) != 0 {
            return Err(format!("bar4_pa {bar4_pa:#x} not 4 MiB aligned").into());
        }
        unsafe {
            ptr::write_volatile(bar4_wb_va.add(READY_OFFSET) as *mut u64, READY);
            ptr::write_volatile(bar4_wb_va.add(NONCE_OFFSET) as *mut u64, 0);
        }

        // 2. Map BAR4 slot 15 as MT_NORMAL_NC (enable_custom_mair=0)
        let nc_map = Bar4NcMapping::open_and_map(&args.bar4_dev, bar4_wb_va, bar4_pa)?;
        let nc_ptr = nc_map.as_ptr();
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;

        // 3. Open CN106 DPI FromHost VFs (0000:06:00.1-.4 -> host pf 0 vf 1)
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
            return Err("no DPI VFs initialized".into());
        }

        // 4. Claim PEM0 outbound WC windows (255..=252)
        let mut out_wins = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            out_wins.push(OutboundWindow::claim(255 - w, 0, 1, true)?);
        }

        // 5. Allocate per-worker 2 MiB DMA destination rings
        let mut dma_mzs = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            let dn = CString::new(format!("m295_dma_buf_{w}"))?;
            let mz = unsafe { ffi::dpdk_sys_memzone_reserve_contig(dn.as_ptr(), 2 << 20, 0, 4096) };
            if mz.is_null() {
                return Err(format!("dma_buf_{w} reserve failed").into());
            }
            dma_mzs.push(mz);
        }

        let shared = Arc::new(SharedState {
            nc_ptr,
            dma_devs: dma_devs.clone(),
            mode: AtomicU64::new(MODE_PUSH_GEN),
            work_mode: AtomicU64::new(WORK_ONEWAY),
            msg_bytes: AtomicUsize::new(64),
            credit_step: AtomicU64::new(32),
            active_cores: AtomicUsize::new(nb_workers),
            active: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            run_gen: AtomicU64::new(0),
            out_ptrs: std::array::from_fn(|_| AtomicU64::new(0)),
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

        let wait_workers_parked = |sh: &SharedState| {
            let g = sh.run_gen.load(Ordering::Acquire);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if sh.stats.iter().all(|s| s.parked_gen.load(Ordering::Acquire) == g) {
                    break;
                }
                thread::sleep(Duration::from_micros(100));
            }
        };

        thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let _lease_srv = lease::serve(scope, lease_listener, nonce_word)?;
            println!(
                "MRV295_CARD READY cores={} dma_vfs={} par_el1={:#x}",
                nb_workers,
                dma_devs.len(),
                nc_map.par_el1
            );

            let out_wins_mtx = Mutex::new(out_wins);
            let mut snap0: Option<CardPmuSnap> = None;

            while !shared.stop.load(Ordering::Relaxed) {
                match rpc_listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let mut reader = BufReader::new(stream.try_clone()?);
                        let mut line = String::new();
                        while reader.read_line(&mut line)? > 0 {
                            let cmd = line.trim();
                            let resp = if cmd.starts_with("CONFIG ") {
                                // CONFIG <mode> <work_mode> <msg_bytes> <credit_step> <active_cores>
                                let parts: Vec<&str> = cmd.split_whitespace().collect();
                                if parts.len() >= 6 {
                                    shared.active.store(false, Ordering::Release);
                                    wait_workers_parked(&shared);
                                    let m = parse_mode(parts[1]);
                                    let wm = parse_work(parts[2]);
                                    let mb = parts[3].parse::<usize>().ok();
                                    let cs = parts[4].parse::<u64>().ok();
                                    let ac = parts[5].parse::<usize>().ok();
                                    match (m, wm, mb, cs, ac) {
                                        (Some(m), Some(wm), Some(mb), Some(cs), Some(ac))
                                            if mb >= 64 && mb <= MAX_MSG_BYTES && mb % 64 == 0 =>
                                        {
                                            // Zero BAR4 data lanes via MT_NORMAL_NC (no WB/NC aliasing)
                                            unsafe {
                                                ptr::write_bytes(nc_ptr, 0, nb_workers * BAR4_LANE_BYTES);
                                                asm!("dsb sy", options(nostack, preserves_flags));
                                            }
                                            for s in &shared.stats {
                                                s.reset();
                                            }
                                            shared.mode.store(m, Ordering::Release);
                                            shared.work_mode.store(wm, Ordering::Release);
                                            shared.msg_bytes.store(mb, Ordering::Release);
                                            shared.credit_step.store(cs.max(1), Ordering::Release);
                                            shared.active_cores.store(ac.clamp(1, nb_workers), Ordering::Release);
                                            "{\"ok\":true}".to_string()
                                        }
                                        _ => "{\"ok\":false,\"err\":\"bad config args\"}".to_string(),
                                    }
                                } else {
                                    "{\"ok\":false,\"err\":\"usage: CONFIG mode work msg_bytes credit_step active_cores\"}".to_string()
                                }
                            } else if cmd.starts_with("ATTACH ") {
                                let parts: Vec<&str> = cmd.split_whitespace().collect();
                                if parts.len() >= 3 {
                                    let iova = u64::from_str_radix(parts[1].trim_start_matches("0x"), 16)
                                        .unwrap_or(0);
                                    let bytes = parts[2].parse::<usize>().unwrap_or(0);
                                    let base = iova & !(OUTBOUND_REGION_BYTES - 1);
                                    let map_off = (iova - base) as usize;
                                    // Map only [0..2 MiB) of host memzone for 4x reply rings + credits!
                                    let map_len = bytes.min(2 << 20);
                                    let mut ow = out_wins_mtx.lock().unwrap();
                                    let mut err_s = None;
                                    for (w, win) in ow.iter_mut().enumerate() {
                                        if let Err(e) = win.retarget_range(base, map_off, map_len) {
                                            err_s = Some(format!("{e}"));
                                            break;
                                        }
                                        shared.out_ptrs[w].store(win.as_ptr() as u64, Ordering::Release);
                                    }
                                    match err_s {
                                        None => "{\"ok\":true}".to_string(),
                                        Some(e) => format!("{{\"ok\":false,\"err\":\"{e}\"}}"),
                                    }
                                } else {
                                    "{\"ok\":false,\"err\":\"bad ATTACH\"}".to_string()
                                }
                            } else if cmd == "START" {
                                shared.run_gen.fetch_add(1, Ordering::AcqRel);
                                shared.active.store(true, Ordering::Release);
                                snap0 = pmu.snap().ok();
                                "{\"ok\":true}".to_string()
                            } else if cmd == "PMU_RESET" {
                                snap0 = pmu.snap().ok();
                                "{\"ok\":true}".to_string()
                            } else if cmd == "SNAP" {
                                // Stop workers first so stats are exact and consistent
                                shared.active.store(false, Ordering::Release);
                                wait_workers_parked(&shared);
                                let snap1 = pmu.snap();
                                let (pmu_json, _) = match (&snap0, &snap1) {
                                    (Some(a), Ok(b)) => pmu.delta_json(a, b),
                                    _ => ("{}".to_string(), 0.0),
                                };
                                let mut done = 0u64;
                                let mut bad = 0u64;
                                let mut torn = 0u64;
                                let mut ooo = 0u64;
                                let mut stale = 0u64;
                                let mut dma_fail = 0u64;
                                for s in &shared.stats {
                                    done += s.done.load(Ordering::Relaxed);
                                    bad += s.bad.load(Ordering::Relaxed);
                                    torn += s.torn.load(Ordering::Relaxed);
                                    ooo += s.ooo_retries.load(Ordering::Relaxed);
                                    stale += s.dma_stale.load(Ordering::Relaxed);
                                    dma_fail += s.dma_failed.load(Ordering::Relaxed);
                                }
                                format!(
                                    "{{\"ok\":true,\"done\":{done},\"bad\":{bad},\"torn\":{torn},\"ooo_retries\":{ooo},\"dma_stale\":{stale},\"dma_failed\":{dma_fail},\"pmu\":{pmu_json}}}"
                                )
                            } else if cmd == "DETACH" {
                                shared.active.store(false, Ordering::Release);
                                wait_workers_parked(&shared);
                                let mut ow = out_wins_mtx.lock().unwrap();
                                for (w, win) in ow.iter_mut().enumerate() {
                                    shared.out_ptrs[w].store(0, Ordering::Release);
                                    let _ = win.detach();
                                }
                                "{\"ok\":true}".to_string()
                            } else if cmd == "QUIT" {
                                shared.active.store(false, Ordering::Release);
                                shared.stop.store(true, Ordering::Release);
                                "{\"ok\":true}".to_string()
                            } else {
                                "{\"ok\":false,\"err\":\"unknown cmd\"}".to_string()
                            };
                            writeln!(stream, "{resp}")?;
                            stream.flush()?;
                            line.clear();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        eprintln!("rpc accept error: {e}");
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }

            // Detach PEM0 outbound windows before dropping
            let mut ow = out_wins_mtx.lock().unwrap();
            for win in ow.iter_mut() {
                let _ = win.detach();
            }
            Ok(())
        })?;

        shared.active.store(false, Ordering::Release);
        shared.stop.store(true, Ordering::Release);
        for &lc in &lcores {
            let _ = unsafe { ffi::rte_eal_wait_lcore(lc) };
        }
        for &dev in &dma_devs {
            unsafe {
                ffi::rte_dma_stop(dev);
                ffi::rte_dma_close(dev);
            }
        }
        unsafe {
            ptr::write_volatile(bar4_wb_va.add(READY_OFFSET) as *mut u64, 0);
            ptr::write_volatile(bar4_wb_va.add(NONCE_OFFSET) as *mut u64, 0);
        }
        Ok(())
    }
}
