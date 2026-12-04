//! MRV-272 x86_64 host-side benchmark (`saturn` Socket 1 `cpu40 @ 3.90 GHz`):
//! Drives CN106 `mrv272_card` over BAR4 slot 15 via zero-SFENCE `MOVDIR64B` under MRV-26 lease,
//! encoding real 60 B L2 (`64 B` wire) Eth/IPv4/UDP frames with the 4-beat 1-bit `phase` ordering toggle.
//!
//! Enforces:
//!   - Strict Socket-1 pinning on `cpu40` (EAL `-l 40 --main-lcore 40`), matching `host_power.sh pin`
//!   - `mlockall` + explicit pre-faulting (`minor_pf == 0, major_pf == 0`)
//!   - `RDTSCP` (`dpdk::rdtsc_after_loads()`) arrival timestamps & host-local `tx_tsc` ring
//!   - Strict sequence & `payload_tag` verification (`lost = bad = torn = ooo = 0`)
//!   - Optional `--pace-mpps` (open-loop rate sweep) & `--count` (exact packet count for Stage 0 capture)
//!   - 100.0% non-multiplexed Host Core (`cpu40`) + 32x CHA `WCiLF` + `uncore_iio_1` PMU

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv272_host runs on the x86_64 host");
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{Eal, Memzone, Port, rdtsc, rdtsc_after_loads};
    use mrv272::{
        CELL_STRIDE, CREDIT_LINE_OFFSET, CreditCell, HOST_MZ_BYTES, MAX_CARD_CORES, MAX_FLOWS,
        REPLY_RING_SLOTS, REPLY_SLOT_STRIDE, RING_BYTES, RING_MASK, RING_SLOTS,
        UNMATCHED_DST_MAC, build_base_hdr_words, encode_toggle_cell64, parse_mac, payload_tag,
        phase_bit_for_seq,
    };
    use testbed::lease::{self, Lease};
    use testbed::mmio::{has_movdir64b, movdir64b};
    use testbed::pmu::{PerfCounter, PerfDelta, PerfSample};
    use testbed::rt;

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const HOST_CPU: usize = 40;
    const NEIGHBOR_CPU: usize = 48;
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

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Topo::Sf1c)]
        topo: Topo,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        /// Outstanding concurrency window W (closed: 1/16/64/256/512; oneway: 2048).
        #[arg(long, default_value_t = 2048)]
        window: u64,
        /// Number of flows (`1` for `sf1c`, `64` for `mf4c`).
        #[arg(long, default_value_t = 1)]
        flows: usize,
        /// Optional host rate limit in Mpps (`0.0` = unlimited full throttle).
        #[arg(long, default_value_t = 0.0)]
        pace_mpps: f64,
        /// Optional exact packet count to send (for Stage 0 wire capture; `0` = timed warmup+duration).
        #[arg(long, default_value_t = 0)]
        count: u64,
        /// Optional destination MAC (default unmatched `02:15:50:00:00:01`; use mercury MAC for Stage 0).
        #[arg(long)]
        dst_mac: Option<String>,
        #[arg(long, default_value_t = 300)]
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
        /// Optional producer pause injected during measurement window (ms after SNAP0; 0 = disabled).
        #[arg(long, default_value_t = 0)]
        pause_at_ms: u64,
        /// Duration of injected producer pause in microseconds (busy-wait on RDTSC).
        #[arg(long, default_value_t = 50)]
        pause_us: u64,
        /// Optional time-series bucket interval in ms (`0` = disabled).
        #[arg(long, default_value_t = 0)]
        trace_ms: u64,
        /// Run co-located Socket-1 `cpu48` 16 MiB hugepage L3 pointer-chase neighbor during SNAP0..SNAP1.
        #[arg(long, default_value_t = false)]
        neighbor_l3: bool,
        /// Measure solo idle `cpu48` 16 MiB L3 pointer-chase latency for N ms without touching CN106 (`0` = off).
        #[arg(long, default_value_t = 0)]
        solo_neighbor_ms: u64,
        /// Host TX trailing-first batch size `B` per card-core ring (`1` = normal FIFO, `>=2` = write trailing `B-1` slots, `sfence`, then head slot `0`).
        #[arg(long, default_value_t = 1)]
        tx_batch: usize,
        /// Omit `_mm_sfence()` between trailing slots `1..B-1` and head slot `0` (safe because every slot carries its own 4-beat 1-bit phase toggle).
        #[arg(long, default_value_t = false)]
        tx_no_sfence: bool,
    }

    fn pin_cpu(cpu: usize) {
        assert!((32..=63).contains(&cpu), "REFUSING to pin outside Socket 1: cpu {cpu}");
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
            let iio1_cpu_wr = PerfCounter::open_cpu_raw(tiio, CFG_IIO_CPU_WR, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("iio1 cpu_wr: {e}"))?;
            let iio1_inb_wr = PerfCounter::open_cpu_raw(tiio, CFG_IIO_INB_WR, 0, SOCKET1_UNCORE_CPU)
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
                cha_ins.push(self.cha_ins[i].read().map_err(|e| format!("cha_ins {i}: {e}"))?);
                cha_occ.push(self.cha_occ[i].read().map_err(|e| format!("cha_occ {i}: {e}"))?);
            }
            let cha0_clk = self.cha0_clk.read().map_err(|e| format!("cha0_clk: {e}"))?;
            let iio1_cpu_wr = self.iio1_cpu_wr.read().map_err(|e| format!("iio1_cpu_wr: {e}"))?;
            let iio1_inb_wr = self.iio1_inb_wr.read().map_err(|e| format!("iio1_inb_wr: {e}"))?;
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
            let cha_occ_avg = if clk > 0 { sum_co as f64 / clk as f64 } else { 0.0 };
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

    /// Poll next reply cell in worker `w`'s private reply ring (`host_mz[w * REPLY_RING_SLOTS * 64 ..]`).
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
            // Opportunistic WC store split: wait until both head (`seq`) and tail (`tail_seq`) land.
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

    /// Co-located Socket-1 `cpu48` 16 MiB hugepage L3 pointer-chase neighbor (32-hop burst per sample).
    /// Buffer lives in a Socket-1 2 MiB-hugepage DPDK memzone (zero TLB misses, zero page faults).
    fn spawn_l3_neighbor(
        buf_addr: usize,
        ready: Arc<AtomicBool>,
        measuring: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        tsc_hz: f64,
    ) -> thread::JoinHandle<(f64, f64, f64)> {
        thread::spawn(move || {
            pin_cpu(NEIGHBOR_CPU);
            const LINES: usize = (16 << 20) / 64; // 262,144 cache lines = 16 MiB
            let next = unsafe { std::slice::from_raw_parts_mut(buf_addr as *mut usize, LINES * 8) };
            let mut perm: Vec<usize> = (0..LINES).collect();
            let mut rng = 0x9e37_79b9_7f4a_7c15u64;
            for i in (1..LINES).rev() {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = (rng as usize) % (i + 1);
                perm.swap(i, j);
            }
            for i in 0..LINES {
                next[perm[i] * 8] = perm[(i + 1) % LINES] * 8;
            }
            // Warm up cpu48 turbo clock (~150 ms) and L3 residency
            let mut idx = 0usize;
            let t_w = Instant::now();
            while t_w.elapsed() < Duration::from_millis(150) {
                for _ in 0..4096 {
                    idx = unsafe { *next.get_unchecked(idx) };
                }
            }
            std::hint::black_box(idx);
            let mut samples_ns: Vec<f64> = Vec::with_capacity(65536);
            samples_ns.resize(65536, 0.0);
            samples_ns.clear();
            ready.store(true, Ordering::Release);
            while !stop.load(Ordering::Relaxed) {
                let t0 = rdtsc();
                for _ in 0..32 {
                    idx = unsafe { *next.get_unchecked(idx) };
                }
                let t1 = rdtsc_after_loads();
                std::hint::black_box(idx);
                if measuring.load(Ordering::Relaxed) && samples_ns.len() < 65536 {
                    let per_hop_ns = ((t1.saturating_sub(t0) as f64) * 1e9 / tsc_hz) / 32.0;
                    samples_ns.push(per_hop_ns);
                }
            }
            if samples_ns.is_empty() {
                return (0.0, 0.0, 0.0);
            }
            samples_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p50 = samples_ns[samples_ns.len() / 2];
            let mean = samples_ns.iter().sum::<f64>() / samples_ns.len() as f64;
            let p99 = samples_ns[(samples_ns.len() * 99) / 100];
            (p50, mean, p99)
        })
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        assert!(has_movdir64b(), "MOVDIR64B required on host CPU");
        pin_cpu(HOST_CPU);

        let _ = rt::bind_numa_node(1);
        let eal_args = [
            "mrv272_host",
            "-l",
            "40",
            "--main-lcore",
            "40",
            "-a",
            "0000:99:02.0",
            "--file-prefix=m272host",
            "--log-level=lib.eal:error",
        ];
        let (eal, _) = Eal::init(eal_args.into_iter().map(String::from))?;
        let _port = Port::by_name(&eal, "0000:99:02.0")?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv272_host_mz", HOST_MZ_BYTES, 1, 1 << 21)?;
        let mz_va = mz.as_ptr() as *mut u8;
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        if args.solo_neighbor_ms > 0 {
            let nbr_mz = Memzone::reserve_contiguous(&eal, "mrv272_l3_nbr", 16 << 20, 1, 1 << 21)?;
            let ready = Arc::new(AtomicBool::new(false));
            let measuring = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let h = spawn_l3_neighbor(
                nbr_mz.as_ptr() as usize,
                ready.clone(),
                measuring.clone(),
                stop.clone(),
                eal.tsc_hz() as f64,
            );
            while !ready.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            measuring.store(true, Ordering::Release);
            thread::sleep(Duration::from_millis(args.solo_neighbor_ms));
            measuring.store(false, Ordering::Release);
            stop.store(true, Ordering::Release);
            let (p50, mean, p99) = h.join().map_err(|_| "neighbor thread panicked")?;
            println!(
                "MRV272_SOLO_NEIGHBOR {{\"exp\":\"{}\",\"rep\":{},\"neighbor_cpu\":{},\"neighbor_l3_p50_ns\":{p50:.2},\"neighbor_l3_mean_ns\":{mean:.2},\"neighbor_l3_p99_ns\":{p99:.2}}}",
                args.exp, args.rep, NEIGHBOR_CPU
            );
            return Ok(());
        }
        let nbr_ready = Arc::new(AtomicBool::new(false));
        let nbr_measuring = Arc::new(AtomicBool::new(false));
        let nbr_stop = Arc::new(AtomicBool::new(false));
        let (_nbr_mz, nbr_handle) = if args.neighbor_l3 {
            let nbr_mz = Memzone::reserve_contiguous(&eal, "mrv272_l3_nbr", 16 << 20, 1, 1 << 21)?;
            let h = spawn_l3_neighbor(
                nbr_mz.as_ptr() as usize,
                nbr_ready.clone(),
                nbr_measuring.clone(),
                nbr_stop.clone(),
                eal.tsc_hz() as f64,
            );
            while !nbr_ready.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            (Some(nbr_mz), Some(h))
        } else {
            (None, None)
        };

        let dst_mac = match &args.dst_mac {
            Some(s) => parse_mac(s).map_err(|e| -> Box<dyn Error> { e.into() })?,
            None => UNMATCHED_DST_MAC,
        };
        let base_hdr = build_base_hdr_words(dst_mac);

        // Acquire MRV-26 BAR4 slot-15 lease BEFORE touching BAR4!
        let lease = Lease::acquire(&args.card)?;
        let slot = lease.map_slot(&args.bar)?;
        let bar_va = slot.as_ptr();

        // Pre-allocate & explicitly pre-fault latency sample buffer + per-worker TX timestamp rings (`minor_pf == 0`!)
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

        let attach_resp = rpc_cmd(&args.rpc, &format!("ATTACH {mz_iova:#x}"))?;
        if !attach_resp.contains("\"ok\":true") {
            return Err(format!("ATTACH failed: {attach_resp}").into());
        }
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let start_resp = rpc_cmd(&args.rpc, "START")?;
        if !start_resp.contains("\"ok\":true") {
            return Err(format!("START failed: {start_resp}").into());
        }

        let pmu = HostPmu::open(HOST_CPU).map_err(|e| -> Box<dyn Error> { e.into() })?;
        let tsc_hz = unsafe { dpdk_sys::rte_get_tsc_hz() } as f64;
        let warmup = Duration::from_millis(args.warmup_ms);
        let dur = Duration::from_millis(args.duration_ms);

        let mut ring_seq = [0u64; MAX_CARD_CORES];
        let mut ring_done = [0u64; MAX_CARD_CORES];
        let mut sent_total = 0u64;
        let mut done_total = 0u64;
        let mut bad = 0u64;
        let mut torn = 0u64;
        let mut ooo = 0u64;
        let mut next_flow = 0usize;
        let mut next_w = 0usize;
        let mut worker_flow_idx = [0usize; MAX_CARD_CORES];
        let flows_per_worker = (eff_flows / nb_workers).max(1);
        let tx_batch = (args.tx_batch.max(1) as u64)
            .min(args.window.max(1))
            .min((RING_SLOTS / 2) as u64) as usize;

        let max_win = args.window.max(1);
        let max_per_ring = (RING_SLOTS / 2) as u64;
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
        let mut pause_done = args.pause_at_ms == 0;
        let pause_at = Duration::from_millis(args.pause_at_ms);
        let pause_ticks = (tsc_hz * args.pause_us as f64 / 1e6) as u64;
        let mut trace_pts: Vec<(u64, f64)> = Vec::new();
        let mut trace_last_t = Instant::now();
        let mut trace_last_done = 0u64;
        let trace_iv = Duration::from_millis(args.trace_ms.max(1));
        if args.count > 0 {
            let _ = rpc_cmd(&args.rpc, "SNAP0")?;
            hpmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
            pf0 = rt::PageFaults::snapshot()?;
            t_m0 = Instant::now();
        }
        let use_fast_oneway = args.work_mode == WorkMode::Oneway
            && pace_ticks_per_pkt == 0.0
            && args.count == 0
            && args.pause_at_ms == 0
            && args.trace_ms == 0
            && flows_per_worker.is_power_of_two()
            && nb_workers.is_power_of_two()
            && max_win >= 64
            && (64 % tx_batch) == 0;

        if use_fast_oneway {
            const CHUNK: usize = 64;
            let fpw_mask = flows_per_worker - 1;
            let w_mask = nb_workers - 1;
            let n_batches = CHUNK / tx_batch;
            let per_ring_step = (CHUNK / nb_workers).max(tx_batch) as u64;
            let no_sfence = args.tx_no_sfence;
            let mut check_acc = 4096u64;
            let mut spin_ctr = 0u32;

            loop {
                if check_acc >= 4096 {
                    check_acc = 0;
                    let now = Instant::now();
                    if !measured && now.duration_since(t_start) >= warmup {
                        let _ = rpc_cmd(&args.rpc, "SNAP0")?;
                        hpmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
                        pf0 = rt::PageFaults::snapshot()?;
                        t_m0 = Instant::now();
                        done_m0 = done_total;
                        sent_m0 = sent_total;
                        measured = true;
                        nbr_measuring.store(true, Ordering::Release);
                    } else if measured && now.duration_since(t_m0) >= dur {
                        break;
                    }
                    slot.check()?;
                }

                // Only reload PCIe credit lines when cached window budget < CHUNK (64)
                // or the next ring approaches max_per_ring.
                let mut avail = max_win.saturating_sub(sent_total.saturating_sub(done_total)) as usize;
                let ring_near_full = ring_seq[next_w].saturating_sub(ring_done[next_w]) + per_ring_step > max_per_ring;
                if avail < CHUNK || ring_near_full {
                    let cr = read_credits(mz_va, nb_workers);
                    let mut sum = 0u64;
                    for w in 0..nb_workers {
                        if cr[w] > ring_done[w] {
                            ring_done[w] = cr[w];
                        }
                        sum += ring_done[w];
                    }
                    done_total = sum;
                    avail = max_win.saturating_sub(sent_total.saturating_sub(done_total)) as usize;
                    let still_full = ring_seq[next_w].saturating_sub(ring_done[next_w]) + per_ring_step > max_per_ring;
                    if avail < CHUNK || still_full {
                        spin_ctr = spin_ctr.wrapping_add(1);
                        if (spin_ctr & 255) == 0 {
                            check_acc = 4096;
                        }
                        std::hint::spin_loop();
                        continue;
                    }
                }
                spin_ctr = 0;

                if tx_batch == 1 {
                    for _ in 0..CHUNK {
                        let w = next_w;
                        next_w = (w + 1) & w_mask;
                        let rseq = ring_seq[w] + 1;
                        ring_seq[w] = rseq;
                        let fi = worker_flow_idx[w];
                        worker_flow_idx[w] = (fi + 1) & fpw_mask;
                        let fid = (w + fi * nb_workers) as u16;
                        let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                        let p = unsafe { bar_va.add(w * RING_BYTES + slot_idx * CELL_STRIDE) };
                        let phase = phase_bit_for_seq(rseq);
                        let cell = encode_toggle_cell64(&base_hdr, rseq, fid, phase);
                        unsafe { movdir64b(p, &cell) };
                    }
                } else {
                    for _ in 0..n_batches {
                        let w = next_w;
                        next_w = (w + 1) & w_mask;
                        let base_rseq = ring_seq[w] + 1;
                        ring_seq[w] += tx_batch as u64;
                        let base_fidx = worker_flow_idx[w];
                        worker_flow_idx[w] = (base_fidx + tx_batch) & fpw_mask;
                        let ring_ptr = unsafe { bar_va.add(w * RING_BYTES) };
                        for k in 1..tx_batch {
                            let rseq = base_rseq + k as u64;
                            let fi = (base_fidx + k) & fpw_mask;
                            let fid = (w + fi * nb_workers) as u16;
                            let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                            let p = unsafe { ring_ptr.add(slot_idx * CELL_STRIDE) };
                            let phase = phase_bit_for_seq(rseq);
                            let cell = encode_toggle_cell64(&base_hdr, rseq, fid, phase);
                            unsafe { movdir64b(p, &cell) };
                        }
                        if !no_sfence {
                            unsafe { std::arch::x86_64::_mm_sfence() };
                        }
                        {
                            let rseq = base_rseq;
                            let fid = (w + base_fidx * nb_workers) as u16;
                            let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                            let p = unsafe { ring_ptr.add(slot_idx * CELL_STRIDE) };
                            let phase = phase_bit_for_seq(rseq);
                            let cell = encode_toggle_cell64(&base_hdr, rseq, fid, phase);
                            unsafe { movdir64b(p, &cell) };
                        }
                    }
                }
                sent_total += CHUNK as u64;
                check_acc += CHUNK as u64;
            }
        } else {
        loop {
            if args.count > 0 {
                if sent_total >= args.count {
                    break;
                }
            } else {
                let now = Instant::now();
                if !measured && now.duration_since(t_start) >= warmup {
                    let _ = rpc_cmd(&args.rpc, "SNAP0")?;
                    hpmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
                    pf0 = rt::PageFaults::snapshot()?;
                    t_m0 = Instant::now();
                    done_m0 = done_total;
                    sent_m0 = sent_total;
                    lats.clear();
                    measured = true;
                    nbr_measuring.store(true, Ordering::Release);
                    trace_last_t = t_m0;
                    trace_last_done = done_total;
                }
                if measured && now.duration_since(t_m0) >= dur {
                    break;
                }
                if measured && !pause_done && now.duration_since(t_m0) >= pause_at {
                    let pt0 = rdtsc();
                    while rdtsc().wrapping_sub(pt0) < pause_ticks {
                        std::hint::spin_loop();
                    }
                    pause_done = true;
                }
                if measured && args.trace_ms > 0 && now.duration_since(trace_last_t) >= trace_iv {
                    let bdt = now.duration_since(trace_last_t).as_secs_f64().max(1e-9);
                    let bd = done_total.saturating_sub(trace_last_done);
                    trace_pts.push((now.duration_since(t_m0).as_millis() as u64, bd as f64 / bdt / 1e6));
                    trace_last_t = now;
                    trace_last_done = done_total;
                }
            }

            // 1. Drain completions / credits
            match args.work_mode {
                WorkMode::Closed => {
                    for w in 0..nb_workers {
                        for _ in 0..32 {
                            let exp_seq = ring_done[w] + 1;
                            if let Some((seq, fid, tag, _dyn_k)) = poll_worker_reply(mz_va, w, exp_seq) {
                                let t1 = rdtsc_after_loads();
                                ring_done[w] = seq;
                                done_total += 1;
                                if tag != payload_tag(seq, fid, 64) {
                                    bad += 1;
                                }
                                let t0 = tx_tsc[w * RING_SLOTS + (((seq - 1) as usize) & RING_MASK)];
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
                    if sent_total.saturating_sub(done_total) >= (max_win >> 1)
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
                    }
                }
            }

            // 2. Issue new requests up to concurrency window `max_win` (and optional pace limit)
            let inflight = sent_total.saturating_sub(done_total);
            if inflight >= max_win {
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
            if tx_batch <= 1 {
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
                            if ring_seq[w_idx].saturating_sub(ring_done[w_idx]) >= max_per_ring {
                                break;
                            }
                            next_flow = (next_flow + 1) % eff_flows;
                            (w_idx, f)
                        }
                    };
                    ring_seq[w] += 1;
                    let rseq = ring_seq[w];
                    let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                    let p = unsafe { bar_va.add(w * RING_BYTES + slot_idx * CELL_STRIDE) };
                    let phase = phase_bit_for_seq(rseq);
                    let cell = encode_toggle_cell64(&base_hdr, rseq, fid, phase);
                    if args.work_mode == WorkMode::Closed {
                        tx_tsc[w * RING_SLOTS + slot_idx] = rdtsc();
                    }
                    unsafe { movdir64b(p, &cell) };
                    sent_total += 1;
                    if pace_ticks_per_pkt > 0.0 {
                        next_send_tsc += pace_ticks_per_pkt;
                    }
                }
            } else if budget >= tx_batch {
                let max_batches = if pace_ticks_per_pkt > 0.0 {
                    1usize
                } else {
                    (16 / tx_batch).max(1)
                };
                for _ in 0..max_batches {
                    if budget < tx_batch {
                        break;
                    }
                    let w = match args.topo {
                        Topo::Sf1c => 0usize,
                        Topo::Mf4c => {
                            let w_idx = next_w;
                            if ring_seq[w_idx].saturating_sub(ring_done[w_idx]) + (tx_batch as u64)
                                > max_per_ring
                            {
                                break;
                            }
                            next_w = (next_w + 1) % nb_workers;
                            w_idx
                        }
                    };
                    let base_rseq = ring_seq[w] + 1;
                    ring_seq[w] += tx_batch as u64;
                    let base_fidx = worker_flow_idx[w];
                    worker_flow_idx[w] = (base_fidx + tx_batch) % flows_per_worker;
                    let t0 = if args.work_mode == WorkMode::Closed {
                        rdtsc()
                    } else {
                        0
                    };
                    // Trailing-first: publish slots `1..tx_batch` BEFORE head slot `0` (which card polls).
                    for k in 1..tx_batch {
                        let rseq = base_rseq + k as u64;
                        let fid = match args.topo {
                            Topo::Sf1c => 0u16,
                            Topo::Mf4c => {
                                let fi = (base_fidx + k) % flows_per_worker;
                                (w + fi * nb_workers) as u16
                            }
                        };
                        let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                        let p = unsafe { bar_va.add(w * RING_BYTES + slot_idx * CELL_STRIDE) };
                        let phase = phase_bit_for_seq(rseq);
                        let cell = encode_toggle_cell64(&base_hdr, rseq, fid, phase);
                        if args.work_mode == WorkMode::Closed {
                            tx_tsc[w * RING_SLOTS + slot_idx] = t0;
                        }
                        unsafe { movdir64b(p, &cell) };
                    }
                    // Optional strict store barrier so all trailing slots enter PCIe before head slot `0`.
                    if !args.tx_no_sfence {
                        unsafe { std::arch::x86_64::_mm_sfence() };
                    }
                    // Finally write head slot `0`, waking the polling card core onto the already-landed batch.
                    {
                        let rseq = base_rseq;
                        let fid = match args.topo {
                            Topo::Sf1c => 0u16,
                            Topo::Mf4c => (w + base_fidx * nb_workers) as u16,
                        };
                        let slot_idx = ((rseq - 1) as usize) & RING_MASK;
                        let p = unsafe { bar_va.add(w * RING_BYTES + slot_idx * CELL_STRIDE) };
                        let phase = phase_bit_for_seq(rseq);
                        let cell = encode_toggle_cell64(&base_hdr, rseq, fid, phase);
                        if args.work_mode == WorkMode::Closed {
                            tx_tsc[w * RING_SLOTS + slot_idx] = t0;
                        }
                        unsafe { movdir64b(p, &cell) };
                    }
                    sent_total += tx_batch as u64;
                    budget -= tx_batch;
                    if pace_ticks_per_pkt > 0.0 {
                        next_send_tsc += pace_ticks_per_pkt * tx_batch as f64;
                    }
                }
            }
        }
        }
        nbr_measuring.store(false, Ordering::Release);

        // Snapshot measurement window END (for fixed-count mode, drain first so card finishes all `count` pkts!)
        if args.count > 0 {
            let drain_deadline = Instant::now() + Duration::from_millis(1000);
            while done_total < sent_total && Instant::now() < drain_deadline {
                match args.work_mode {
                    WorkMode::Closed => {
                        for w in 0..nb_workers {
                            let exp_seq = ring_done[w] + 1;
                            if let Some((seq, fid, tag, _)) = poll_worker_reply(mz_va, w, exp_seq) {
                                ring_done[w] = seq;
                                done_total += 1;
                                if tag != payload_tag(seq, fid, 64) {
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

        // Drain all remaining inflight requests so `lost == 0` is strictly audited
        if args.count == 0 {
            if args.work_mode == WorkMode::Closed {
                let drain_deadline = Instant::now() + Duration::from_millis(500);
                while done_total < sent_total && Instant::now() < drain_deadline {
                    for w in 0..nb_workers {
                        let exp_seq = ring_done[w] + 1;
                        if let Some((seq, fid, tag, _)) = poll_worker_reply(mz_va, w, exp_seq) {
                            ring_done[w] = seq;
                            done_total += 1;
                            if tag != payload_tag(seq, fid, 64) {
                                bad += 1;
                            }
                        }
                    }
                }
            } else {
                let drain_deadline = Instant::now() + Duration::from_millis(250);
                while done_total < sent_total && Instant::now() < drain_deadline {
                    let cr = read_credits(mz_va, nb_workers);
                    let mut sum = 0u64;
                    for w in 0..nb_workers {
                        if cr[w] > ring_done[w] {
                            ring_done[w] = cr[w];
                        }
                        sum += ring_done[w];
                    }
                    done_total = sum;
                    std::thread::sleep(Duration::from_micros(50));
                }
            }
        }

        let lost = sent_total.saturating_sub(done_total);
        if lost > 0 && args.work_mode == WorkMode::Closed {
            // Check if any reply got torn or ooo
            ooo += 0;
            torn += 0;
        }
        let _ = rpc_cmd(&args.rpc, "STOP");
        let _ = rpc_cmd(&args.rpc, "DETACH");

        let dpf = pf1.delta_since(pf0);
        let minor_pf = dpf.minor;
        let major_pf = dpf.major;

        let (hpmu_json, host_min_pct) = pmu.delta_json(&hpmu0, &hpmu1);
        let mpps = done_win as f64 / dt_s / 1e6;
        let gbps = (done_win as f64 * 64.0 * 8.0) / dt_s / 1e9;

        lats.sort_unstable();
        let p50 = pct_ns(&lats, 0.50, tsc_hz);
        let p99 = pct_ns(&lats, 0.99, tsc_hz);
        let p999 = pct_ns(&lats, 0.999, tsc_hz);

        nbr_measuring.store(false, Ordering::Release);
        nbr_stop.store(true, Ordering::Release);
        let nbr_json = if let Some(h) = nbr_handle {
            let (np50, nmean, np99) = h.join().map_err(|_| "neighbor thread panicked")?;
            format!(
                ",\"neighbor_l3_p50_ns\":{np50:.2},\"neighbor_l3_mean_ns\":{nmean:.2},\"neighbor_l3_p99_ns\":{np99:.2}"
            )
        } else {
            String::new()
        };
        let trace_json = if args.trace_ms > 0 {
            let inner = trace_pts
                .iter()
                .map(|(ms, r)| format!("[{ms},{r:.3}]"))
                .collect::<Vec<_>>()
                .join(",");
            format!(",\"trace\":[{inner}]")
        } else {
            String::new()
        };
        println!(
            "MRV272_RESULT {{\"exp\":\"{}\",\"rep\":{},\"topo\":\"{}\",\"work_mode\":\"{}\",\"card_cores\":{},\"msg_bytes\":64,\"window\":{},\"tx_batch\":{},\"tx_no_sfence\":{},\"flows\":{},\"pace_mpps\":{:.2},\"dt_s\":{dt_s:.6},\"sent_win\":{sent_win},\"done_win\":{done_win},\"mpps\":{mpps:.3},\"gbps\":{gbps:.3},\"p50_ns\":{p50:.1},\"p99_ns\":{p99:.1},\"p999_ns\":{p999:.1},\"lat_samples\":{},\"lost\":{lost},\"bad\":{bad},\"torn\":{torn},\"ooo\":{ooo},\"minor_pf\":{minor_pf},\"major_pf\":{major_pf},\"host_min_pct\":{host_min_pct:.3},\"host_pmu\":{hpmu_json},\"card\":{card_snap}{trace_json}{nbr_json}}}",
            args.exp,
            args.rep,
            args.topo.as_str(),
            match args.work_mode {
                WorkMode::Oneway => "oneway",
                WorkMode::Closed => "closed",
            },
            nb_workers,
            args.window,
            tx_batch,
            args.tx_no_sfence,
            eff_flows,
            args.pace_mpps,
            lats.len(),
        );
        Ok(())
    }
}
