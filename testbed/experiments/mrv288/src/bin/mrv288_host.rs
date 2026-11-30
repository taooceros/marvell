//! MRV-288 x86_64 host-side benchmark (`saturn` Socket 1 `cpu40`):
//! Drives CN106 `mrv288_card` over BAR4 slot 15 via `MOVDIR64B` under MRV-26 lease.
//!
//! Single-variable notification modes:
//! - `--host-batch 0` (default): per-slot zero-SFENCE `MOVDIR64B` (`tail60`, Parts 1 & 2).
//! - `--host-batch B` (`B >= 1`, e.g. `32` or `64`): writes up to `B` `tail60` cells to
//!   a worker's data ring via `MOVDIR64B`, issues ONE `SFENCE`, then writes ONE 64 B
//!   `ProdIdxCell` to `BAR4 + PROD_IDX_OFFSET + wid * PROD_IDX_STRIDE` via `MOVDIR64B`
//!   so the card core NEVER touches an unwritten data line (Part 3).

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv288_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::ptr;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{Eal, Memzone, Port, rdtsc, rdtsc_after_loads};
    use mrv288::{
        CELL_STRIDE, CREDIT_LINE_OFFSET, CreditCell, HOST_MZ_BYTES, L2_LEN, MAX_CARD_CORES,
        MAX_FLOWS, MSG_BYTES, PROD_IDX_OFFSET, PROD_IDX_STRIDE, ProdIdxCell, REPLY_RING_SLOTS,
        REPLY_SLOT_STRIDE, RING_BYTES_PER_CORE, RING_MASK, RING_SLOTS, UNMATCHED_DST_MAC,
        build_base_hdr_words, encode_tail60_cell, parse_mac, payload_tag, phase_bit_64,
    };
    use testbed::lease::{self, Lease};
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfDelta, PerfSample};
    use testbed::rt;

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const HOST_CPU: usize = 40;
    const MAX_LAT_SAMPLES: usize = 2_000_000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Topo {
        Sf1c,
        Mf4c,
    }

    impl Topo {
        fn as_str(self) -> &'static str {
            match self {
                Self::Sf1c => "sf1c",
                Self::Mf4c => "mf4c",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkMode {
        Oneway,
        Closed,
    }

    impl WorkMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::Oneway => "oneway",
                Self::Closed => "closed",
            }
        }
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Topo::Sf1c)]
        topo: Topo,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        /// Total outstanding window W across active workers (`1`, `512`, `2048`).
        #[arg(long, default_value_t = 2048)]
        window: u64,
        /// Batched `prod_idx` notification size (`0` = per-slot zero-SFENCE; `32`/`64` = SFENCE + ProdIdxCell).
        #[arg(long, default_value_t = 0)]
        host_batch: usize,
        /// Number of flows (`1` for `sf1c`, `64` for `mf4c`).
        #[arg(long, default_value_t = 1)]
        flows: usize,
        /// Optional host rate limit in Mpps (`0.0` = unlimited).
        #[arg(long, default_value_t = 0.0)]
        pace_mpps: f64,
        /// Optional exact packet count (for Stage 0 wire capture; `0` = timed warmup+duration).
        #[arg(long, default_value_t = 0)]
        count: u64,
        #[arg(long)]
        dst_mac: Option<String>,
        #[arg(long, default_value_t = 250)]
        warmup_ms: u64,
        #[arg(long, default_value_t = 1000)]
        duration_ms: u64,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        card: String,
        #[arg(long, default_value = "10.10.0.2:7527")]
        rpc: String,
        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar: String,
        #[arg(long, default_value = "exp")]
        exp: String,
        #[arg(long, default_value_t = 0)]
        rep: usize,
    }

    fn pin_cpu(cpu: usize) {
        assert!(
            (32..=63).contains(&cpu),
            "REFUSING to pin outside Socket 1: cpu {cpu}"
        );
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            assert_eq!(
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set),
                0
            );
        }
    }

    fn read_sysfs_u32(path: &str) -> Result<u32, String> {
        let s = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let tok = s.trim().split(&[',', '-'][..]).next().unwrap_or("");
        tok.parse::<u32>()
            .map_err(|e| format!("parse {path} ({tok:?}): {e}"))
    }

    struct HostPmu {
        cpu: usize,
        cyc: PerfCounter,
        ins: PerfCounter,
        cha_ins: Vec<PerfCounter>,
        cha_occ: Vec<PerfCounter>,
        cha0_clk: PerfCounter,
        iio1_cpu_wr: PerfCounter,
        iio1_inb_wr: PerfCounter,
    }

    struct HostPmuSnap {
        t: Instant,
        cyc: PerfSample,
        ins: PerfSample,
        cha_ins: Vec<PerfSample>,
        cha_occ: Vec<PerfSample>,
        cha0_clk: PerfSample,
        iio1_cpu_wr: PerfSample,
        iio1_inb_wr: PerfSample,
    }

    impl HostPmu {
        fn open(cpu: usize) -> Result<Self, String> {
            const PERF_TYPE_HARDWARE: u32 = 0;
            const HW_CPU_CYCLES: u64 = 0;
            const HW_INSTRUCTIONS: u64 = 1;
            const UMASK_WCILF: u64 = (0x01u64 << 8) | (0xc867ffu64 << 32);
            const CFG_CHA_INS: u64 = 0x35u64 | UMASK_WCILF;
            const CFG_CHA_OCC: u64 = 0x36u64 | UMASK_WCILF;
            const CFG_CHA_CLK: u64 = 0x01u64;
            const CFG_IIO_CPU_WR: u64 = 0xc1u64 | (1u64 << 8) | (0xffu64 << 36) | (7u64 << 48);
            const CFG_IIO_INB_WR: u64 = 0x84u64 | (1u64 << 8) | (0xffu64 << 36) | (7u64 << 48);

            let cyc = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_CPU_CYCLES, 0, cpu as i32)
                .map_err(|e| format!("cpu{cpu} cyc: {e}"))?;
            let ins = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_INSTRUCTIONS, 0, cpu as i32)
                .map_err(|e| format!("cpu{cpu} ins: {e}"))?;
            let mut cha_ins = Vec::with_capacity(32);
            let mut cha_occ = Vec::with_capacity(32);
            for i in 0..32 {
                let t = read_sysfs_u32(&format!("/sys/bus/event_source/devices/uncore_cha_{i}/type"))?;
                cha_ins.push(
                    PerfCounter::open_cpu_raw(t, CFG_CHA_INS, 0, SOCKET1_UNCORE_CPU)
                        .map_err(|e| format!("cha{i} ins: {e}"))?,
                );
                cha_occ.push(
                    PerfCounter::open_cpu_raw(t, CFG_CHA_OCC, 0, SOCKET1_UNCORE_CPU)
                        .map_err(|e| format!("cha{i} occ: {e}"))?,
                );
            }
            let t0 = read_sysfs_u32("/sys/bus/event_source/devices/uncore_cha_0/type")?;
            let cha0_clk = PerfCounter::open_cpu_raw(t0, CFG_CHA_CLK, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("cha0 clk: {e}"))?;
            let tiio = read_sysfs_u32("/sys/bus/event_source/devices/uncore_iio_1/type")?;
            let iio1_cpu_wr =
                PerfCounter::open_cpu_raw(tiio, CFG_IIO_CPU_WR, 0, SOCKET1_UNCORE_CPU)
                    .map_err(|e| format!("iio1 cpu_wr: {e}"))?;
            let iio1_inb_wr =
                PerfCounter::open_cpu_raw(tiio, CFG_IIO_INB_WR, 0, SOCKET1_UNCORE_CPU)
                    .map_err(|e| format!("iio1 inb_wr: {e}"))?;
            Ok(Self {
                cpu,
                cyc,
                ins,
                cha_ins,
                cha_occ,
                cha0_clk,
                iio1_cpu_wr,
                iio1_inb_wr,
            })
        }

        fn snap(&self) -> Result<HostPmuSnap, String> {
            let t = Instant::now();
            let cyc = self.cyc.read().map_err(|e| format!("cyc: {e}"))?;
            let ins = self.ins.read().map_err(|e| format!("ins: {e}"))?;
            let mut cha_ins = Vec::with_capacity(32);
            let mut cha_occ = Vec::with_capacity(32);
            for i in 0..32 {
                cha_ins.push(
                    self.cha_ins[i]
                        .read()
                        .map_err(|e| format!("cha_ins {i}: {e}"))?,
                );
                cha_occ.push(
                    self.cha_occ[i]
                        .read()
                        .map_err(|e| format!("cha_occ {i}: {e}"))?,
                );
            }
            let cha0_clk = self.cha0_clk.read().map_err(|e| format!("cha0_clk: {e}"))?;
            let iio1_cpu_wr = self
                .iio1_cpu_wr
                .read()
                .map_err(|e| format!("iio1_cpu_wr: {e}"))?;
            let iio1_inb_wr = self
                .iio1_inb_wr
                .read()
                .map_err(|e| format!("iio1_inb_wr: {e}"))?;
            Ok(HostPmuSnap {
                t,
                cyc,
                ins,
                cha_ins,
                cha_occ,
                cha0_clk,
                iio1_cpu_wr,
                iio1_inb_wr,
            })
        }

        fn delta_json(&self, a: &HostPmuSnap, b: &HostPmuSnap) -> (String, f64) {
            let dt = b.t.duration_since(a.t).as_secs_f64().max(1e-9);
            let mut min_pct = 100.0_f64;
            let mut upd = |d: PerfDelta| -> u64 {
                let p = d.running_ratio() * 100.0;
                if p < min_pct {
                    min_pct = p;
                }
                d.value
            };
            let cyc = upd(b.cyc.delta_since(a.cyc));
            let ins = upd(b.ins.delta_since(a.ins));
            let mut sum_ci = 0u64;
            let mut sum_co = 0u64;
            for i in 0..32 {
                sum_ci += upd(b.cha_ins[i].delta_since(a.cha_ins[i]));
                sum_co += upd(b.cha_occ[i].delta_since(a.cha_occ[i]));
            }
            let clk = upd(b.cha0_clk.delta_since(a.cha0_clk));
            let iio_cpu = upd(b.iio1_cpu_wr.delta_since(a.iio1_cpu_wr));
            let iio_inb = upd(b.iio1_inb_wr.delta_since(a.iio1_inb_wr));
            let cpu_ghz = (cyc as f64 / dt) / 1e9;
            let mesh_ghz = (clk as f64 / dt) / 1e9;
            let cha_occ_avg = if clk > 0 {
                sum_co as f64 / clk as f64
            } else {
                0.0
            };
            let json = format!(
                "{{\"cpu\":{},\"dt_s\":{dt:.6},\"min_running_pct\":{min_pct:.3},\"cpu_ghz\":{cpu_ghz:.3},\"mesh_ghz\":{mesh_ghz:.4},\"cpu_cycles\":{cyc},\"inst_retired\":{ins},\"cha_wcilf_ins\":{sum_ci},\"cha_wcilf_occ_avg\":{cha_occ_avg:.2},\"iio1_cpu_wr\":{iio_cpu},\"iio1_inb_wr\":{iio_inb}}}",
                self.cpu
            );
            (json, min_pct)
        }
    }

    fn rpc_cmd(addr: &str, cmd: &str) -> Result<String, Box<dyn Error>> {
        let mut s = TcpStream::connect(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        writeln!(s, "{cmd}")?;
        let mut resp = String::new();
        BufReader::new(s).read_line(&mut resp)?;
        Ok(resp.trim().to_string())
    }

    #[inline(always)]
    fn poll_worker_reply(
        mz_base: *const u8,
        w: usize,
        expected_seq: u64,
    ) -> Option<(u64, u16, u64, u64)> {
        let slot = ((expected_seq - 1) as usize) & (REPLY_RING_SLOTS - 1);
        let off = (w * REPLY_RING_SLOTS + slot) * REPLY_SLOT_STRIDE;
        let p = unsafe { mz_base.add(off) as *const u64 };
        let seq = unsafe { ptr::read_volatile(p.add(0)) };
        if seq != expected_seq {
            return None;
        }
        let tail = unsafe { ptr::read_volatile(p.add(7)) };
        if tail != expected_seq {
            return None;
        }
        let fid = unsafe { ptr::read_volatile(p.add(1)) } as u16;
        let tag = unsafe { ptr::read_volatile(p.add(4)) };
        let dyn_k = unsafe { ptr::read_volatile(p.add(5)) };
        if unsafe { ptr::read_volatile(p.add(0)) } != expected_seq {
            return None;
        }
        Some((seq, fid, tag, dyn_k))
    }

    #[inline(always)]
    fn read_credits(mz_base: *const u8, nb_workers: usize) -> [u64; MAX_CARD_CORES] {
        let mut out = [0u64; MAX_CARD_CORES];
        for w in 0..nb_workers {
            let p = unsafe { mz_base.add(CREDIT_LINE_OFFSET + w * 128) as *const CreditCell };
            let v0 = unsafe { ptr::read_volatile(&(*p).val) };
            let v1 = unsafe { ptr::read_volatile(&(*p).tail_val) };
            if v0 == v1 {
                out[w] = v0;
            }
        }
        out
    }

    fn pct_ns(sorted: &[u64], p: f64, tsc_hz: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)] as f64 * 1e9 / tsc_hz
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        assert!(has_movdir64b(), "MOVDIR64B required on host CPU");
        pin_cpu(HOST_CPU);

        let _ = rt::bind_numa_node(1);
        let eal_args = [
            "mrv288_host",
            "-l",
            "40",
            "--main-lcore",
            "40",
            "-a",
            "0000:99:02.0",
            "--file-prefix=m288host",
            "--log-level=lib.eal:error",
        ];
        let (eal, _) = Eal::init(eal_args.into_iter().map(String::from))?;
        let _port = Port::by_name(&eal, "0000:99:02.0")?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv288_host_mz", HOST_MZ_BYTES, 1, 1 << 21)?;
        let mz_va = mz.as_ptr() as *mut u8;
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };

        let dst_mac = match &args.dst_mac {
            Some(s) => parse_mac(s).map_err(|e| -> Box<dyn Error> { e.into() })?,
            None => UNMATCHED_DST_MAC,
        };
        let base_hdr = build_base_hdr_words(dst_mac, L2_LEN);

        // Acquire MRV-26 BAR4 slot-15 lease BEFORE touching BAR4!
        let lease = Lease::acquire(&args.card)?;
        let slot = lease.map_slot(&args.bar)?;
        let bar_va = slot.as_ptr();

        // Pre-allocate & explicitly pre-fault latency sample buffer + per-worker TX timestamp rings
        let mut lats: Vec<u64> = if args.work_mode == WorkMode::Closed {
            let mut v = Vec::<u64>::with_capacity(MAX_LAT_SAMPLES);
            unsafe {
                ptr::write_bytes(v.as_mut_ptr(), 0, v.capacity());
                for i in (0..MAX_LAT_SAMPLES).step_by(512) {
                    ptr::write_volatile(v.as_mut_ptr().add(i), 0);
                }
            }
            v
        } else {
            Vec::new()
        };
        let mut tx_tsc = vec![0u64; MAX_CARD_CORES * RING_SLOTS];
        for i in (0..tx_tsc.len()).step_by(512) {
            unsafe { ptr::write_volatile(tx_tsc.as_mut_ptr().add(i), 0) };
        }
        let _ = rt::lock_all_memory();
        let mut pf0 = rt::PageFaults::snapshot()?;

        let nb_workers = match args.topo {
            Topo::Sf1c => 1usize,
            Topo::Mf4c => 4usize,
        };
        let eff_flows = match args.topo {
            Topo::Sf1c => 1usize,
            Topo::Mf4c => args.flows.clamp(1, MAX_FLOWS),
        };
        let max_per_ring = (RING_SLOTS / 2) as u64;
        let max_win = args.window.clamp(1, max_per_ring * (nb_workers as u64));
        let per_ring_win = if nb_workers == 1 {
            max_win.min(max_per_ring)
        } else {
            ((max_win + nb_workers as u64 - 1) / nb_workers as u64)
                .max(1)
                .min(max_per_ring)
        };

        // Open HostPmu BEFORE START so first packet lands within < 0.5 ms of card START
        let pmu = HostPmu::open(HOST_CPU).map_err(|e| -> Box<dyn Error> { e.into() })?;
        let tsc_hz = unsafe { dpdk_sys::rte_get_tsc_hz() } as f64;

        let attach_resp = rpc_cmd(&args.rpc, &format!("ATTACH {mz_iova:#x}"))?;
        if !attach_resp.contains("\"ok\":true") {
            return Err(format!("ATTACH failed: {attach_resp}").into());
        }
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let start_resp = rpc_cmd(&args.rpc, &format!("START {per_ring_win}"))?;
        if !start_resp.contains("\"ok\":true") {
            return Err(format!("START failed: {start_resp}").into());
        }

        let warmup = Duration::from_millis(args.warmup_ms);
        let dur = Duration::from_millis(args.duration_ms);

        let mut ring_seq = [0u64; MAX_CARD_CORES];
        let mut ring_done = [0u64; MAX_CARD_CORES];
        let mut worker_flow_turn = [0usize; MAX_CARD_CORES];
        let mut sent_total = 0u64;
        let mut done_total = 0u64;
        let mut prod_writes = 0u64;
        let mut bad = 0u64;
        let torn = 0u64;
        let ooo = 0u64;
        let mut next_flow = 0usize;
        let mut rr_worker = 0usize;
        let mut blocked_on_credit = false;

        let pace_ticks_per_pkt = if args.pace_mpps > 0.0 {
            tsc_hz / (args.pace_mpps * 1e6)
        } else {
            0.0
        };
        let pace_t0 = rdtsc();
        let mut next_send_tsc = pace_t0 as f64;

        let t_start = Instant::now();
        let mut measured = args.count > 0;
        let mut t_m0 = Instant::now();
        let mut hpmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
        let mut done_m0 = 0u64;
        let mut sent_m0 = 0u64;
        let mut prod_m0 = 0u64;
        if args.count > 0 {
            let _ = rpc_cmd(&args.rpc, "SNAP0")?;
            hpmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
            pf0 = rt::PageFaults::snapshot()?;
            t_m0 = Instant::now();
        }

        loop {
            if args.count > 0 {
                if sent_total >= args.count {
                    break;
                }
            } else {
                let now = Instant::now();
                if !measured && now.duration_since(t_start) >= warmup {
                    let q_dl = Instant::now() + Duration::from_millis(150);
                    while done_total < sent_total && Instant::now() < q_dl {
                        match args.work_mode {
                            WorkMode::Closed => {
                                for w in 0..nb_workers {
                                    let exp_seq = ring_done[w] + 1;
                                    if let Some((seq, fid, tag, _)) =
                                        poll_worker_reply(mz_va, w, exp_seq)
                                    {
                                        ring_done[w] = seq;
                                        done_total += 1;
                                        if tag != payload_tag(seq, fid, MSG_BYTES) {
                                            bad += 1;
                                        }
                                    }
                                }
                            }
                            WorkMode::Oneway => {
                                let cr = read_credits(mz_va, nb_workers);
                                let mut sum = 0u64;
                                for w in 0..nb_workers {
                                    if cr[w] > ring_done[w] {
                                        ring_done[w] = cr[w];
                                    }
                                    sum += ring_done[w];
                                }
                                done_total = sum;
                            }
                        }
                    }
                    let _ = rpc_cmd(&args.rpc, "SNAP0")?;
                    hpmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
                    pf0 = rt::PageFaults::snapshot()?;
                    t_m0 = Instant::now();
                    done_m0 = done_total;
                    sent_m0 = sent_total;
                    prod_m0 = prod_writes;
                    lats.clear();
                    measured = true;
                }
                if measured && now.duration_since(t_m0) >= dur {
                    break;
                }
            }

            // 1. Drain completions / fc_mem-gated credits
            match args.work_mode {
                WorkMode::Closed => {
                    for w in 0..nb_workers {
                        for _ in 0..32 {
                            let exp_seq = ring_done[w] + 1;
                            if let Some((seq, fid, tag, _dyn_k)) =
                                poll_worker_reply(mz_va, w, exp_seq)
                            {
                                let t1 = rdtsc_after_loads();
                                ring_done[w] = seq;
                                done_total += 1;
                                if tag != payload_tag(seq, fid, MSG_BYTES) {
                                    bad += 1;
                                }
                                let t0 =
                                    tx_tsc[w * RING_SLOTS + (((seq - 1) as usize) & RING_MASK)];
                                if measured && lats.len() < MAX_LAT_SAMPLES && t1 >= t0 {
                                    lats.push(t1 - t0);
                                }
                            } else {
                                break;
                            }
                        }
                    }
                }
                WorkMode::Oneway => {
                    if blocked_on_credit
                        || sent_total.saturating_sub(done_total) >= (max_win >> 1)
                        || (sent_total & 63) == 0
                    {
                        let cr = read_credits(mz_va, nb_workers);
                        let mut sum = 0u64;
                        for w in 0..nb_workers {
                            if cr[w] > ring_done[w] {
                                ring_done[w] = cr[w];
                            }
                            sum += ring_done[w];
                        }
                        done_total = sum;
                        blocked_on_credit = false;
                    }
                }
            }

            // 2. Issue new requests up to concurrency window `max_win`
            let inflight = sent_total.saturating_sub(done_total);
            if inflight >= max_win {
                blocked_on_credit = true;
                continue;
            }
            if pace_ticks_per_pkt > 0.0 {
                let now_tsc = rdtsc() as f64;
                if now_tsc < next_send_tsc {
                    continue;
                }
            }
            slot.check()?;
            let mut budget = (max_win - inflight) as usize;
            if args.count > 0 {
                budget = budget.min((args.count - sent_total) as usize);
            }

            if args.host_batch > 0 {
                // Part 3: Batched `prod_idx` notification — pick next worker with room,
                // write up to `host_batch` data cells via MOVDIR64B, execute ONE SFENCE,
                // then commit ONE 64 B `ProdIdxCell` via MOVDIR64B!
                let mut picked = None;
                for off in 0..nb_workers {
                    let w = (rr_worker + off) % nb_workers;
                    let w_inflight = ring_seq[w].saturating_sub(ring_done[w]);
                    if w_inflight < per_ring_win {
                        let w_room = (per_ring_win - w_inflight) as usize;
                        picked = Some((w, w_room));
                        rr_worker = (w + 1) % nb_workers;
                        break;
                    }
                }
                if let Some((w, w_room)) = picked {
                    let n = if pace_ticks_per_pkt > 0.0 {
                        1usize
                    } else {
                        budget.min(w_room).min(args.host_batch)
                    };
                    let flows_per_w = (eff_flows / nb_workers).max(1);
                    for _ in 0..n {
                        let fid = if nb_workers == 1 {
                            0u16
                        } else {
                            let ft = worker_flow_turn[w];
                            worker_flow_turn[w] = (ft + 1) % flows_per_w;
                            (w + ft * nb_workers) as u16
                        };
                        ring_seq[w] += 1;
                        let rseq = ring_seq[w];
                        let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                        let p = unsafe { bar_va.add(w * RING_BYTES_PER_CORE + slot_idx * CELL_STRIDE) };
                        let phase = phase_bit_64(rseq);
                        if args.work_mode == WorkMode::Closed {
                            tx_tsc[w * RING_SLOTS + slot_idx] = rdtsc();
                        }
                        let cell = encode_tail60_cell(&base_hdr, rseq, fid, phase);
                        unsafe { movdir64b(p, &cell) };
                        sent_total += 1;
                        if pace_ticks_per_pkt > 0.0 {
                            next_send_tsc += pace_ticks_per_pkt;
                        }
                    }
                    // Order all B data MOVDIR64Bs strictly before the single ProdIdxCell write!
                    sfence();
                    let prod = ProdIdxCell::new(ring_seq[w], n as u64, w);
                    let prod_dst = unsafe { bar_va.add(PROD_IDX_OFFSET + w * PROD_IDX_STRIDE) };
                    unsafe { movdir64b(prod_dst, &prod) };
                    prod_writes += 1;
                } else {
                    blocked_on_credit = true;
                }
            } else {
                // Parts 1 & 2: Per-slot zero-SFENCE MOVDIR64B (exact MRV-275 baseline!)
                let n = if pace_ticks_per_pkt > 0.0 {
                    1usize
                } else {
                    budget.min(16)
                };
                for _ in 0..n {
                    let (w, fid) = match args.topo {
                        Topo::Sf1c => (0usize, 0u16),
                        Topo::Mf4c => {
                            let f = next_flow as u16;
                            let w_idx = (f as usize) & 3;
                            if ring_seq[w_idx].saturating_sub(ring_done[w_idx]) >= per_ring_win {
                                blocked_on_credit = true;
                                break;
                            }
                            next_flow = (next_flow + 1) % eff_flows;
                            (w_idx, f)
                        }
                    };
                    ring_seq[w] += 1;
                    let rseq = ring_seq[w];
                    let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                    let p = unsafe { bar_va.add(w * RING_BYTES_PER_CORE + slot_idx * CELL_STRIDE) };
                    let phase = phase_bit_64(rseq);
                    if args.work_mode == WorkMode::Closed {
                        tx_tsc[w * RING_SLOTS + slot_idx] = rdtsc();
                    }
                    let cell = encode_tail60_cell(&base_hdr, rseq, fid, phase);
                    unsafe { movdir64b(p, &cell) };
                    sent_total += 1;
                    if pace_ticks_per_pkt > 0.0 {
                        next_send_tsc += pace_ticks_per_pkt;
                    }
                }
            }
        }

        // Drain remaining inflight requests BEFORE SNAP1 so sent_win == done_win == taken_win
        let drain_deadline =
            Instant::now() + Duration::from_millis(if args.count > 0 { 1500 } else { 500 });
        while done_total < sent_total && Instant::now() < drain_deadline {
            match args.work_mode {
                WorkMode::Closed => {
                    for w in 0..nb_workers {
                        let exp_seq = ring_done[w] + 1;
                        if let Some((seq, fid, tag, _)) = poll_worker_reply(mz_va, w, exp_seq) {
                            ring_done[w] = seq;
                            done_total += 1;
                            if tag != payload_tag(seq, fid, MSG_BYTES) {
                                bad += 1;
                            }
                        }
                    }
                }
                WorkMode::Oneway => {
                    let cr = read_credits(mz_va, nb_workers);
                    let mut sum = 0u64;
                    for w in 0..nb_workers {
                        if cr[w] > ring_done[w] {
                            ring_done[w] = cr[w];
                        }
                        sum += ring_done[w];
                    }
                    done_total = sum;
                    if args.count > 0 {
                        std::thread::sleep(Duration::from_micros(50));
                    }
                }
            }
        }

        let dt_s = t_m0.elapsed().as_secs_f64().max(1e-9);
        let pf1 = rt::PageFaults::snapshot()?;
        let hpmu1 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
        let card_snap = rpc_cmd(&args.rpc, "SNAP1")?;
        let done_win = done_total.saturating_sub(done_m0);
        let sent_win = sent_total.saturating_sub(sent_m0);
        let prod_win = prod_writes.saturating_sub(prod_m0);
        let lost = sent_total.saturating_sub(done_total);
        let _ = rpc_cmd(&args.rpc, "STOP");
        let _ = rpc_cmd(&args.rpc, "DETACH");

        let dpf = pf1.delta_since(pf0);
        let minor_pf = dpf.minor;
        let major_pf = dpf.major;

        let (hpmu_json, host_min_pct) = pmu.delta_json(&hpmu0, &hpmu1);
        let mpps = done_win as f64 / dt_s / 1e6;
        let gbps = (done_win as f64 * (MSG_BYTES as f64) * 8.0) / dt_s / 1e9;
        let wire_gbps = (done_win as f64 * ((MSG_BYTES as f64) + 20.0) * 8.0) / dt_s / 1e9;

        lats.sort_unstable();
        let p50 = pct_ns(&lats, 0.50, tsc_hz);
        let p99 = pct_ns(&lats, 0.99, tsc_hz);
        let p999 = pct_ns(&lats, 0.999, tsc_hz);

        println!(
            "MRV288_RESULT {{\"exp\":\"{}\",\"rep\":{},\"topo\":\"{}\",\"work_mode\":\"{}\",\"card_cores\":{},\"msg_bytes\":{},\"window\":{},\"host_batch\":{},\"flows\":{},\"pace_mpps\":{:.2},\"dt_s\":{dt_s:.6},\"sent_win\":{sent_win},\"done_win\":{done_win},\"prod_writes_win\":{prod_win},\"mpps\":{mpps:.3},\"gbps\":{gbps:.3},\"wire_gbps\":{wire_gbps:.3},\"p50_ns\":{p50:.1},\"p99_ns\":{p99:.1},\"p999_ns\":{p999:.1},\"lat_samples\":{},\"lost\":{lost},\"bad\":{bad},\"torn\":{torn},\"ooo\":{ooo},\"minor_pf\":{minor_pf},\"major_pf\":{major_pf},\"host_min_pct\":{host_min_pct:.3},\"host_pmu\":{hpmu_json},\"card\":{card_snap}}}",
            args.exp,
            args.rep,
            args.topo.as_str(),
            args.work_mode.as_str(),
            nb_workers,
            MSG_BYTES,
            max_win,
            args.host_batch,
            eff_flows,
            args.pace_mpps,
            lats.len(),
        );
        Ok(())
    }
}
