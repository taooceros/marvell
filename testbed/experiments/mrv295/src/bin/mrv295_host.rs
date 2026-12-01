//! MRV-295 x86_64 host-side benchmark (`saturn` Socket 1 `cpu40 @ 3.90 GHz`).
//!
//! Compares fence-free `MOVDIR64B` DirectPush (`push-gen`, `push-mem`) against
//! CN106 DPI `FromHost` DMA (`dma-write`, `dma-zerocopy`) across packet sizes
//! `64 B .. 4096 B` in both `oneway` (credit-paced streaming throughput) and
//! `closed` (`W = 1` RTT) modes, with 100.0% non-multiplexed Host Core + Uncore
//! IIO/CHA PMU.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv295_host runs on the x86_64 host");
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{Eal, Memzone, Port, rdtsc, rdtsc_after_loads};
    use mrv295::{
        BAR4_LANE_BYTES, CREDIT_BASE_OFFSET, CREDIT_STRIDE, DMA_DESC_SLOTS, DmaDesc, HOST_MZ_BYTES,
        Line64, MAX_CARD_CORES, MAX_MSG_BYTES, POOL_BASE_OFFSET, POOL_MAX_BYTES, REPLY_LANE_BYTES,
        REPLY_RING_SLOTS, REPLY_SLOT_STRIDE, push_slots_per_core,
    };
    use testbed::lease::{self, Lease};
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfSample};
    use testbed::rt::{PageFaults, bind_numa_node, pin_current_thread_cpu};

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const HOST_CPU: usize = 40;
    const MAX_LAT_SAMPLES: usize = 1_000_000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        PushGen,
        PushMem,
        DmaWrite,
        DmaZerocopy,
    }

    impl Mode {
        fn as_str(self) -> &'static str {
            match self {
                Self::PushGen => "push-gen",
                Self::PushMem => "push-mem",
                Self::DmaWrite => "dma-write",
                Self::DmaZerocopy => "dma-zerocopy",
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
        #[arg(long, value_enum)]
        mode: Mode,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        #[arg(long, default_value_t = 64)]
        msg_bytes: usize,
        #[arg(long, default_value_t = 4)]
        card_cores: usize,
        /// Per-lane credit window in `oneway` mode (0 = auto: min(slots/2, 256) for push, 256 for dma).
        #[arg(long, default_value_t = 0)]
        window: u64,
        /// Per-lane host memory pool slots (odd number recommended so wraps rotate vs power-of-2 BAR4 ring).
        /// Default 127 (~2 MiB total at 4 KiB x 4 cores = L2-hot best case).
        #[arg(long, default_value_t = 127)]
        pool_slots_per_core: usize,
        #[arg(long, default_value_t = 32)]
        credit_step: u64,
        /// Optional SFENCE control toggle (default false = strictly fence-free).
        #[arg(long, default_value_t = false)]
        use_sfence: bool,
        #[arg(long, default_value_t = 250)]
        warmup_ms: u64,
        #[arg(long, default_value_t = 800)]
        duration_ms: u64,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        card: String,
        #[arg(long, default_value = "10.10.0.2:7527")]
        rpc: String,
        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar: String,
        #[arg(long, default_value_t = 0)]
        rep: usize,
        #[arg(long, default_value = "default")]
        tag: String,
    }

    fn read_sysfs_u32(path: &str) -> Result<u32, String> {
        let s = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let tok = s.trim().split(&[',', '-'][..]).next().unwrap_or("");
        tok.parse::<u32>()
            .map_err(|e| format!("parse {path} ({tok:?}): {e}"))
    }

    struct HostPmu {
        cyc: PerfCounter,
        ins: PerfCounter,
        llc_miss: PerfCounter,
        l1d_repl: PerfCounter,
        all_stores: PerfCounter,
        sb_bound: PerfCounter,
        cha0_clk: PerfCounter,
        iio1_cpu_wr: PerfCounter,
        iio1_inb_rd: PerfCounter,
        iio1_inb_wr: PerfCounter,
    }

    struct HostPmuSnap {
        t: Instant,
        cyc: PerfSample,
        ins: PerfSample,
        llc_miss: PerfSample,
        l1d_repl: PerfSample,
        all_stores: PerfSample,
        sb_bound: PerfSample,
        cha0_clk: PerfSample,
        iio1_cpu_wr: PerfSample,
        iio1_inb_rd: PerfSample,
        iio1_inb_wr: PerfSample,
    }

    impl HostPmu {
        fn open(cpu: usize) -> Result<Self, String> {
            const PERF_TYPE_HARDWARE: u32 = 0;
            const PERF_TYPE_RAW: u32 = 4;
            const HW_CPU_CYCLES: u64 = 0;
            const HW_INSTRUCTIONS: u64 = 1;
            const HW_CACHE_MISSES: u64 = 3;
            // Sapphire Rapids core raw events (4 GP counters <= 6 GP cap!)
            const RAW_L1D_REPLACEMENT: u64 = 0x0151;
            const RAW_MEM_ALL_STORES: u64 = 0x82d0;
            const RAW_BOUND_ON_STORES: u64 = 0x40a6;
            // Uncore Socket 1 IIO1 + CHA0 clock
            const CFG_CHA_CLK: u64 = 0x01;
            const CFG_IIO_CPU_WR: u64 = 0xc1u64 | (1u64 << 8) | (0xffu64 << 36) | (7u64 << 48);
            const CFG_IIO_INB_RD: u64 = 0x84u64 | (4u64 << 8) | (0xffu64 << 36) | (7u64 << 48);
            const CFG_IIO_INB_WR: u64 = 0x84u64 | (1u64 << 8) | (0xffu64 << 36) | (7u64 << 48);

            let cyc = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_CPU_CYCLES, 0, cpu as i32)
                .map_err(|e| format!("cyc: {e}"))?;
            let ins = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_INSTRUCTIONS, 0, cpu as i32)
                .map_err(|e| format!("ins: {e}"))?;
            let llc_miss = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_CACHE_MISSES, 0, cpu as i32)
                .map_err(|e| format!("llc_miss: {e}"))?;
            let l1d_repl = PerfCounter::open_cpu_raw(PERF_TYPE_RAW, RAW_L1D_REPLACEMENT, 0, cpu as i32)
                .map_err(|e| format!("l1d_repl: {e}"))?;
            let all_stores = PerfCounter::open_cpu_raw(PERF_TYPE_RAW, RAW_MEM_ALL_STORES, 0, cpu as i32)
                .map_err(|e| format!("all_stores: {e}"))?;
            let sb_bound = PerfCounter::open_cpu_raw(PERF_TYPE_RAW, RAW_BOUND_ON_STORES, 0, cpu as i32)
                .map_err(|e| format!("sb_bound: {e}"))?;

            let cha0_t = read_sysfs_u32("/sys/bus/event_source/devices/uncore_cha_0/type")?;
            let cha0_clk = PerfCounter::open_cpu_raw(cha0_t, CFG_CHA_CLK, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("cha0_clk: {e}"))?;
            let iio1_t = read_sysfs_u32("/sys/bus/event_source/devices/uncore_iio_1/type")?;
            let iio1_cpu_wr = PerfCounter::open_cpu_raw(iio1_t, CFG_IIO_CPU_WR, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("iio1_cpu_wr: {e}"))?;
            let iio1_inb_rd = PerfCounter::open_cpu_raw(iio1_t, CFG_IIO_INB_RD, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("iio1_inb_rd: {e}"))?;
            let iio1_inb_wr = PerfCounter::open_cpu_raw(iio1_t, CFG_IIO_INB_WR, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("iio1_inb_wr: {e}"))?;

            Ok(Self {
                cyc,
                ins,
                llc_miss,
                l1d_repl,
                all_stores,
                sb_bound,
                cha0_clk,
                iio1_cpu_wr,
                iio1_inb_rd,
                iio1_inb_wr,
            })
        }

        fn snap(&self) -> Result<HostPmuSnap, String> {
            let t = Instant::now();
            Ok(HostPmuSnap {
                t,
                cyc: self.cyc.read().map_err(|e| format!("{e}"))?,
                ins: self.ins.read().map_err(|e| format!("{e}"))?,
                llc_miss: self.llc_miss.read().map_err(|e| format!("{e}"))?,
                l1d_repl: self.l1d_repl.read().map_err(|e| format!("{e}"))?,
                all_stores: self.all_stores.read().map_err(|e| format!("{e}"))?,
                sb_bound: self.sb_bound.read().map_err(|e| format!("{e}"))?,
                cha0_clk: self.cha0_clk.read().map_err(|e| format!("{e}"))?,
                iio1_cpu_wr: self.iio1_cpu_wr.read().map_err(|e| format!("{e}"))?,
                iio1_inb_rd: self.iio1_inb_rd.read().map_err(|e| format!("{e}"))?,
                iio1_inb_wr: self.iio1_inb_wr.read().map_err(|e| format!("{e}"))?,
            })
        }

        fn delta_json(&self, a: &HostPmuSnap, b: &HostPmuSnap, pkts: u64) -> (String, f64) {
            let dt = b.t.duration_since(a.t).as_secs_f64().max(1e-9);
            let mut min_pct = 100.0_f64;
            let mut upd = |d: testbed::pmu::PerfDelta| {
                min_pct = min_pct.min(d.running_ratio() * 100.0);
            };
            let dc = b.cyc.delta_since(a.cyc);
            let di = b.ins.delta_since(a.ins);
            let dllc = b.llc_miss.delta_since(a.llc_miss);
            let dl1r = b.l1d_repl.delta_since(a.l1d_repl);
            let dsto = b.all_stores.delta_since(a.all_stores);
            let dsb = b.sb_bound.delta_since(a.sb_bound);
            let dclk = b.cha0_clk.delta_since(a.cha0_clk);
            let dcpuw = b.iio1_cpu_wr.delta_since(a.iio1_cpu_wr);
            let dinbr = b.iio1_inb_rd.delta_since(a.iio1_inb_rd);
            let dinbw = b.iio1_inb_wr.delta_since(a.iio1_inb_wr);
            for d in [dc, di, dllc, dl1r, dsto, dsb, dclk, dcpuw, dinbr, dinbw] {
                upd(d);
            }
            let p = pkts.max(1) as f64;
            let ghz = (dc.value as f64 / dt) / 1e9;
            let mesh_ghz = (dclk.value as f64 / dt) / 1e9;
            let ipc = if dc.value > 0 { di.value as f64 / dc.value as f64 } else { 0.0 };
            let json = format!(
                "{{\"dt_s\":{dt:.6},\"min_running_pct\":{min_pct:.3},\"cpu_ghz\":{ghz:.3},\"mesh_ghz\":{mesh_ghz:.3},\"ipc\":{ipc:.3},\"cyc_per_pkt\":{:.2},\"inst_per_pkt\":{:.2},\"llc_miss_per_pkt\":{:.4},\"l1d_repl_per_pkt\":{:.3},\"stores_per_pkt\":{:.2},\"sb_bound_per_pkt\":{:.2},\"iio_cpu_wr_per_pkt\":{:.3},\"iio_inb_rd_per_pkt\":{:.3},\"iio_inb_wr_per_pkt\":{:.3}}}",
                dc.value as f64 / p,
                di.value as f64 / p,
                dllc.value as f64 / p,
                dl1r.value as f64 / p,
                dsto.value as f64 / p,
                dsb.value as f64 / p,
                dcpuw.value as f64 / p,
                dinbr.value as f64 / p,
                dinbw.value as f64 / p,
            );
            (json, min_pct)
        }
    }

    struct RpcClient {
        stream: TcpStream,
        reader: BufReader<TcpStream>,
    }

    impl RpcClient {
        fn connect(addr: &str) -> Result<Self, Box<dyn Error>> {
            let stream = TcpStream::connect(addr)?;
            stream.set_nodelay(true)?;
            let reader = BufReader::new(stream.try_clone()?);
            Ok(Self { stream, reader })
        }

        fn call(&mut self, cmd: &str) -> Result<String, Box<dyn Error>> {
            writeln!(self.stream, "{cmd}")?;
            self.stream.flush()?;
            let mut resp = String::new();
            let n = self.reader.read_line(&mut resp)?;
            if n == 0 {
                return Err(format!("EOF from card RPC on {cmd}").into());
            }
            Ok(resp.trim().to_string())
        }
    }

    fn pct_ns(samples: &mut Vec<u64>, tsc_hz: f64) -> (f64, f64, f64, f64) {
        if samples.is_empty() {
            return (0.0, 0.0, 0.0, 0.0);
        }
        samples.sort_unstable();
        let n = samples.len();
        let to_ns = |c: u64| (c as f64) * 1e9 / tsc_hz;
        let p50 = to_ns(samples[n / 2]);
        let p99 = to_ns(samples[((n as f64 * 0.99) as usize).min(n - 1)]);
        let p999 = to_ns(samples[((n as f64 * 0.999) as usize).min(n - 1)]);
        let avg = (samples.iter().map(|&x| x as u128).sum::<u128>() as f64 / n as f64) * 1e9 / tsc_hz;
        (p50, p99, p999, avg)
    }

    #[inline(always)]
    fn poll_credit(credit_ptr: *const u8) -> (u64, u64) {
        unsafe {
            let cons = (&*(credit_ptr as *const AtomicU64)).load(Ordering::Acquire);
            let bad = (&*(credit_ptr.add(8) as *const AtomicU64)).load(Ordering::Relaxed);
            let tail = (&*(credit_ptr.add(56) as *const AtomicU64)).load(Ordering::Acquire);
            if cons == tail { (cons, bad) } else { (0, 0) }
        }
    }

    #[inline(always)]
    fn poll_reply(reply_ptr: *const u8, expected_seq: u64) -> Option<(u64, bool)> {
        unsafe {
            let seq = (&*(reply_ptr as *const AtomicU64)).load(Ordering::Acquire);
            if seq != expected_seq {
                return None;
            }
            let tail = (&*(reply_ptr.add(56) as *const AtomicU64)).load(Ordering::Acquire);
            if tail != expected_seq {
                return None;
            }
            let tsc = ptr::read_volatile(reply_ptr.add(8) as *const u64);
            let flags = ptr::read_volatile(reply_ptr.add(16) as *const u64);
            Some((tsc, flags == 1))
        }
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        assert!(has_movdir64b(), "MOVDIR64B required on saturn");
        assert!(
            args.msg_bytes >= 64 && args.msg_bytes <= MAX_MSG_BYTES && args.msg_bytes % 64 == 0,
            "msg_bytes must be a multiple of 64 in 64..={MAX_MSG_BYTES}"
        );
        let n_cores = args.card_cores.clamp(1, MAX_CARD_CORES);
        let n_lines = args.msg_bytes / 64;

        pin_current_thread_cpu(HOST_CPU)?;
        let _ = bind_numa_node(1);

        let (eal, _) = Eal::init(
            [
                "mrv295_host",
                "-l",
                "40",
                "--main-lcore",
                "40",
                "-a",
                "0000:99:02.0",
                "--file-prefix=m295host",
                "--log-level=lib.eal:error",
            ]
            .into_iter()
            .map(String::from),
        )?;
        let socket = Port::socket_of(&eal, 0);
        let mz = Memzone::reserve_contiguous(&eal, "mrv295_host_mz", HOST_MZ_BYTES, socket, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        unsafe { libc::mlockall(libc::MCL_CURRENT) };
        let tsc_hz = eal.tsc_hz() as f64;

        // Validate host pool geometry
        let max_slots_per_core = POOL_MAX_BYTES / (n_cores * args.msg_bytes);
        let pool_slots = args.pool_slots_per_core.clamp(8, max_slots_per_core);
        let pool_lane_bytes = pool_slots * args.msg_bytes;
        let pool_total_bytes = pool_lane_bytes * n_cores;

        // Pre-populate host pool for `push-mem` and `dma-zerocopy`
        if matches!(args.mode, Mode::PushMem | Mode::DmaZerocopy) {
            for c in 0..n_cores {
                let lane_base = unsafe { mz_va.add(POOL_BASE_OFFSET + c * pool_lane_bytes) };
                for s in 0..pool_slots {
                    let pkt_ptr = unsafe { lane_base.add(s * args.msg_bytes) as *mut Line64 };
                    for k in 0..n_lines {
                        unsafe {
                            ptr::write(pkt_ptr.add(k), Line64::make_static(s as u64, k as u64));
                        }
                    }
                }
            }
        }

        // Acquire BAR4 slot 15 lease
        let lease = Lease::acquire(&args.card)?;
        let bar4_slot = lease.map_slot(&args.bar)?;
        let bar4 = bar4_slot.as_ptr();

        let mut rpc = RpcClient::connect(&args.rpc)?;
        let cfg_resp = rpc.call(&format!(
            "CONFIG {} {} {} {} {}",
            args.mode.as_str(),
            args.work_mode.as_str(),
            args.msg_bytes,
            args.credit_step,
            n_cores
        ))?;
        if !cfg_resp.contains("\"ok\":true") {
            return Err(format!("CONFIG failed: {cfg_resp}").into());
        }
        let att_resp = rpc.call(&format!("ATTACH {mz_iova:#x} {HOST_MZ_BYTES}"))?;
        if !att_resp.contains("\"ok\":true") {
            return Err(format!("ATTACH failed: {att_resp}").into());
        }
        let start_resp = rpc.call("START")?;
        if !start_resp.contains("\"ok\":true") {
            return Err(format!("START failed: {start_resp}").into());
        }

        let pmu = HostPmu::open(HOST_CPU)?;
        let push_slots = push_slots_per_core(args.msg_bytes);
        let push_mask = push_slots - 1;
        let desc_mask = DMA_DESC_SLOTS - 1;

        // Choose safe credit window per lane (must never wrap BAR4 ring OR host DMA ring!)
        let max_safe_win = match args.mode {
            Mode::PushGen | Mode::PushMem => (push_slots / 2).max(1) as u64,
            Mode::DmaWrite => (pool_slots / 2).min(DMA_DESC_SLOTS / 2).max(1) as u64,
            Mode::DmaZerocopy => (DMA_DESC_SLOTS / 2).min(pool_slots).max(1) as u64,
        };
        let lane_win = if args.window == 0 {
            max_safe_win.min(256)
        } else {
            args.window.min(max_safe_win)
        };

        let mut lane_seq = [1u64; MAX_CARD_CORES];
        let mut lane_cons = [0u64; MAX_CARD_CORES];
        let mut scratch = [Line64::default(); 8];
        let mut lat_samples: Vec<u64> = if args.work_mode == WorkMode::Closed {
            let mut v = vec![0u64; MAX_LAT_SAMPLES];
            v.clear();
            v
        } else {
            Vec::new()
        };

        let mut host_bad_replies = 0u64;
        let mut host_lost = 0u64;
        let mut meas_pkts = 0u64;
        let mut spin_tsc = 0u64;
        let mut t_meas0_tsc = 0u64;
        let tsc_per_ms = (tsc_hz / 1000.0) as u64;
        let t_begin_tsc = rdtsc();
        let warmup_end_tsc = t_begin_tsc.wrapping_add(args.warmup_ms * tsc_per_ms);
        let total_end_tsc = t_begin_tsc.wrapping_add((args.warmup_ms + args.duration_ms) * tsc_per_ms);
        let reply_timeout_tsc = 200u64 * tsc_per_ms;
        let mut warmed = false;
        let mut pmu0 = pmu.snap()?;
        let mut pf0 = PageFaults::snapshot()?;
        let mut t_meas0 = Instant::now();
        let mut lane_idx = 0usize;
        let mut iter_cnt = 0u64;

        loop {
            if (iter_cnt & 1023) == 0 {
                let now_tsc = rdtsc();
                if now_tsc >= total_end_tsc {
                    break;
                }
                if !warmed && now_tsc >= warmup_end_tsc {
                    warmed = true;
                    let _ = rpc.call("PMU_RESET")?;
                    pmu0 = pmu.snap()?;
                    pf0 = PageFaults::snapshot()?;
                    t_meas0 = Instant::now();
                    t_meas0_tsc = rdtsc();
                    meas_pkts = 0;
                    spin_tsc = 0;
                    lat_samples.clear();
                }
            }
            iter_cnt = iter_cnt.wrapping_add(1);
            // Pick next lane (round-robin across active card cores)
            let c = lane_idx;
            lane_idx = if lane_idx + 1 == n_cores { 0 } else { lane_idx + 1 };

            if args.work_mode == WorkMode::Oneway {
                let sent = lane_seq[c] - 1;
                if sent - lane_cons[c] >= lane_win {
                    let cptr = unsafe { mz_va.add(CREDIT_BASE_OFFSET + c * CREDIT_STRIDE) };
                    let (cons, _) = poll_credit(cptr);
                    if cons > lane_cons[c] {
                        lane_cons[c] = cons;
                    }
                    if sent - lane_cons[c] >= lane_win {
                        let s0 = rdtsc();
                        while sent - lane_cons[c] >= lane_win {
                            let (cons2, _) = poll_credit(cptr);
                            if cons2 > lane_cons[c] {
                                lane_cons[c] = cons2;
                                break;
                            }
                            if rdtsc() >= total_end_tsc {
                                break;
                            }
                            std::hint::spin_loop();
                        }
                        if warmed {
                            spin_tsc = spin_tsc.wrapping_add(rdtsc().saturating_sub(s0));
                        }
                        if sent - lane_cons[c] >= lane_win {
                            break;
                        }
                    }
                }
            }

            let seq = lane_seq[c];
            let t0 = if args.work_mode == WorkMode::Closed { rdtsc() } else { 0 };
            let bar4_lane = unsafe { bar4.add(c * BAR4_LANE_BYTES) };

            match args.mode {
                Mode::PushGen => {
                    let slot = ((seq - 1) as usize) & push_mask;
                    let dst = unsafe { bar4_lane.add(slot * args.msg_bytes) };
                    // Write lines 0..n_lines-1 sequentially (line L-1 is card's trigger line!)
                    for k in 0..n_lines {
                        let s = &mut scratch[k & 7];
                        *s = Line64::make_dynamic(seq, t0, k as u64);
                        unsafe { movdir64b(dst.add(k * 64), s) };
                    }
                    if args.use_sfence {
                        sfence();
                    }
                }
                Mode::PushMem => {
                    let slot = ((seq - 1) as usize) & push_mask;
                    let dst = unsafe { bar4_lane.add(slot * args.msg_bytes) };
                    let pslot = ((seq - 1) as usize) % pool_slots;
                    let src_pkt = unsafe {
                        mz_va.add(POOL_BASE_OFFSET + c * pool_lane_bytes + pslot * args.msg_bytes)
                    };
                    // Push lines 1..n_lines-1 directly from host memory via MOVDIR64B (zero staging copy!)
                    for k in 1..n_lines {
                        let line_ref = unsafe { &*(src_pkt.add(k * 64) as *const Line64) };
                        unsafe { movdir64b(dst.add(k * 64), line_ref) };
                    }
                    // Read word 2 from host memory line 0 so even 64 B touches host memory, then push line 0 LAST
                    let src_w2 = unsafe { ptr::read(src_pkt.add(16) as *const u64) };
                    let s = &mut scratch[0];
                    *s = Line64::make_push_mem_head(seq, t0, pslot as u64, src_w2);
                    unsafe { movdir64b(dst, s) };
                    if args.use_sfence {
                        sfence();
                    }
                }
                Mode::DmaWrite => {
                    let pslot = ((seq - 1) as usize) % pool_slots;
                    let pkt_off = POOL_BASE_OFFSET + c * pool_lane_bytes + pslot * args.msg_bytes;
                    let dst_mem = unsafe { mz_va.add(pkt_off) as *mut Line64 };
                    // Write the exact same L lines into Host WB memory ("把包 cache 到内存里")
                    for k in 0..n_lines {
                        unsafe {
                            ptr::write(dst_mem.add(k), Line64::make_dynamic(seq, t0, k as u64));
                        }
                    }
                    if args.use_sfence {
                        sfence();
                    }
                    // Issue 1 x 64 B MOVDIR64B descriptor to BAR4
                    let dslot = ((seq - 1) as usize) & desc_mask;
                    let desc = DmaDesc::new(
                        seq,
                        t0,
                        mz_iova + pkt_off as u64,
                        args.msg_bytes as u64,
                        pslot as u64,
                        false,
                    );
                    unsafe { movdir64b(bar4_lane.add(dslot * 64), &desc) };
                }
                Mode::DmaZerocopy => {
                    let pslot = ((seq - 1) as usize) % pool_slots;
                    let pkt_off = POOL_BASE_OFFSET + c * pool_lane_bytes + pslot * args.msg_bytes;
                    // Zero host payload touch: only 1 x 64 B MOVDIR64B descriptor
                    let dslot = ((seq - 1) as usize) & desc_mask;
                    let desc = DmaDesc::new(
                        seq,
                        t0,
                        mz_iova + pkt_off as u64,
                        args.msg_bytes as u64,
                        pslot as u64,
                        true,
                    );
                    unsafe { movdir64b(bar4_lane.add(dslot * 64), &desc) };
                    if args.use_sfence {
                        sfence();
                    }
                }
            }

            if args.work_mode == WorkMode::Closed {
                // W = 1 closed-loop: wait for card PEM0 WC reply
                let rslot = ((seq - 1) as usize) & (REPLY_RING_SLOTS - 1);
                let rptr = unsafe { mz_va.add(c * REPLY_LANE_BYTES + rslot * REPLY_SLOT_STRIDE) };
                let mut got = false;
                let mut spin_i = 0u32;
                loop {
                    if let Some((rt0, ok)) = poll_reply(rptr, seq) {
                        let t1 = rdtsc_after_loads();
                        if !ok || rt0 != t0 {
                            host_bad_replies += 1;
                        }
                        if warmed && lat_samples.len() < MAX_LAT_SAMPLES {
                            lat_samples.push(t1.saturating_sub(t0));
                        }
                        got = true;
                        break;
                    }
                    spin_i = spin_i.wrapping_add(1);
                    if (spin_i & 0x3fff) == 0 && rdtsc().saturating_sub(t0) >= reply_timeout_tsc {
                        break;
                    }
                    std::hint::spin_loop();
                }
                if !got {
                    host_lost += 1;
                }
            }

            lane_seq[c] = seq + 1;
            if warmed {
                meas_pkts += 1;
            }

            // Periodic lease liveness check every 4096 packets
            if (seq & 0xfff) == 0 {
                bar4_slot.check()?;
            }
        }

        let meas_tsc = rdtsc().saturating_sub(t_meas0_tsc).max(1);
        let dt_meas = t_meas0.elapsed().as_secs_f64().max(1e-9);
        let pmu1 = pmu.snap()?;
        let pf1 = PageFaults::snapshot()?;
        let pf_delta = pf1.delta_since(pf0);
        // Wait briefly for in-flight oneway packets to drain at card before SNAP
        if args.work_mode == WorkMode::Oneway {
            let drain_deadline = Instant::now() + Duration::from_millis(250);
            loop {
                let mut all_drained = true;
                for c in 0..n_cores {
                    let sent = lane_seq[c] - 1;
                    let cptr = unsafe { mz_va.add(CREDIT_BASE_OFFSET + c * CREDIT_STRIDE) };
                    let (cons, _) = poll_credit(cptr);
                    if cons > lane_cons[c] {
                        lane_cons[c] = cons;
                    }
                    if sent.saturating_sub(lane_cons[c]) > args.credit_step {
                        all_drained = false;
                    }
                }
                if all_drained || Instant::now() >= drain_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        let card_snap = rpc.call("SNAP")?;
        let _ = rpc.call("DETACH")?;

        let (host_pmu_json, host_min_pct) = pmu.delta_json(&pmu0, &pmu1, meas_pkts);
        let mpps = (meas_pkts as f64 / dt_meas) / 1e6;
        let gbs = (meas_pkts as f64 * args.msg_bytes as f64 / dt_meas) / 1e9;
        let gbps = gbs * 8.0;
        let ns_per_pkt = (dt_meas * 1e9) / meas_pkts.max(1) as f64;
        let spin_frac = (spin_tsc as f64 / meas_tsc as f64).clamp(0.0, 1.0);
        let busy_frac = 1.0 - spin_frac;
        let busy_ns_per_pkt = ns_per_pkt * busy_frac;
        let (p50, p99, p999, avg) = pct_ns(&mut lat_samples, tsc_hz);
        let total_sent: u64 = lane_seq.iter().take(n_cores).map(|&s| s - 1).sum();

        println!(
            "{{\"tag\":\"{}\",\"rep\":{},\"mode\":\"{}\",\"work_mode\":\"{}\",\"msg_bytes\":{},\"n_lines\":{},\"card_cores\":{},\"use_sfence\":{},\"lane_win\":{},\"pool_slots_per_core\":{},\"pool_total_kb\":{:.1},\"dt_s\":{:.6},\"meas_pkts\":{},\"total_sent\":{},\"mpps\":{:.4},\"gbs\":{:.3},\"gbps\":{:.2},\"ns_per_pkt\":{:.2},\"busy_frac\":{:.4},\"busy_ns_per_pkt\":{:.2},\"p50_ns\":{:.1},\"p99_ns\":{:.1},\"p999_ns\":{:.1},\"avg_ns\":{:.1},\"host_bad_replies\":{},\"host_lost\":{},\"minor_pf\":{},\"major_pf\":{},\"host_pmu_min_pct\":{:.2},\"host_pmu\":{},\"card\":{}}}",
            args.tag,
            args.rep,
            args.mode.as_str(),
            args.work_mode.as_str(),
            args.msg_bytes,
            n_lines,
            n_cores,
            args.use_sfence,
            lane_win,
            pool_slots,
            pool_total_bytes as f64 / 1024.0,
            dt_meas,
            meas_pkts,
            total_sent,
            mpps,
            gbs,
            gbps,
            ns_per_pkt,
            busy_frac,
            busy_ns_per_pkt,
            p50,
            p99,
            p999,
            avg,
            host_bad_replies,
            host_lost,
            pf_delta.minor,
            pf_delta.major,
            host_min_pct,
            host_pmu_json,
            card_snap,
        );

        Ok(())
    }
}
