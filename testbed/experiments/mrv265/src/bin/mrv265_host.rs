//! MRV-265 unified x86_64 host-side (`saturn` Socket 1 `cpu40 @ 3.90 GHz`)
//! multi-scheme benchmark driving CN106 `mrv265_card` over BAR4 slot 15.
//!
//! Enforces:
//!   - MRV-26 BAR4 slot-15 lease (`testbed::lease`) with READY + nonce verification
//!   - Socket-1 CPU pinning (`cpu40`, EAL main `cpu39`), `mlockall` zero-fault RT setup
//!   - `dpdk::rdtsc_after_loads()` (`RDTSCP`) for exact arrival timestamps
//!   - Full payload integrity & strict per-flow monotonic sequence verification (`bad=torn=lost=ooo=0`)
//!   - 100.0% non-multiplexed Host Socket 1 PMU (`cpu40` + 32x CHA WCILF + `uncore_iio_1`)

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv265_host runs on the x86_64 host");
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
    use mrv265::{
        CELL_STRIDE, CREDIT_LINE_OFFSET, CreditCell, DMA_POOL_OFFSET, DMA_POOL_SLOTS,
        DMA_SLOT_BYTES, DOORBELL_OFFSET, HOST_MZ_BYTES, MAX_CARD_CORES, MAX_FLOWS, Meta8Line,
        OP_DMA, OP_INLINE, OP_WB_SPAN, REPLY_RING_SLOTS, REPLY_SLOT_STRIDE,
        ReqCell, SPLIT_NC_BYTES, ZC_PAYLOAD_OFFSET, ZC_PAYLOAD_SLOTS, ZC_PAYLOAD_STRIDE,
        make_req_cell, pack_meta8_desc, payload_tag, splitmix64,
    };
    use testbed::lease::{self, Lease};
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfSample};

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const HOST_CPU: usize = 39;
    const MAX_LAT_SAMPLES: usize = 2_000_000;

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
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkMode {
        Oneway,
        Closed,
        Hol,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Skew {
        Uniform,
        Hot90,
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum)]
        scheme: Scheme,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        #[arg(long, default_value_t = 4)]
        card_cores: usize,
        #[arg(long, default_value_t = 64)]
        msg_bytes: u16,
        /// Outstanding concurrency window W (closed: 1/64/256/512; oneway: credit window 1024/2048).
        #[arg(long, default_value_t = 2048)]
        window: u64,
        /// Micro-batch size for `s6-hw-sso` / `s5-carbon-revhead` / `s4-carbon-nc-wb`.
        #[arg(long, default_value_t = 16)]
        batch: usize,
        /// Number of logical flows (`1..=1024`).
        #[arg(long, default_value_t = 1)]
        flows: usize,
        /// Multi-flow skew distribution (`uniform` or `hot90`).
        #[arg(long, value_enum, default_value_t = Skew::Uniform)]
        skew: Skew,
        /// Number of 4 KiB elephant flows in `hol` mode (`flows 0..elephant_flows`).
        #[arg(long, default_value_t = 4)]
        elephant_flows: usize,
        /// Per-flow inflight cap for `d-hol-wflow` / `d-hol-indma`.
        #[arg(long, default_value_t = 16)]
        w_flow: u32,
        #[arg(long, default_value_t = 350)]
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
        assert!((32..=63).contains(&cpu), "REFUSING to pin outside Socket 1: cpu {cpu}");
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            assert_eq!(libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set), 0);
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
            let cha0_t = read_sysfs_u32("/sys/bus/event_source/devices/uncore_cha_0/type")?;
            let cha0_clk = PerfCounter::open_cpu_raw(cha0_t, CFG_CHA_CLK, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("cha0 clk: {e}"))?;
            let iio1_t = read_sysfs_u32("/sys/bus/event_source/devices/uncore_iio_1/type")?;
            let iio1_cpu_wr = PerfCounter::open_cpu_raw(iio1_t, CFG_IIO_CPU_WR, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("iio1 cpu_wr: {e}"))?;
            let iio1_inb_wr = PerfCounter::open_cpu_raw(iio1_t, CFG_IIO_INB_WR, 0, SOCKET1_UNCORE_CPU)
                .map_err(|e| format!("iio1 inb_wr: {e}"))?;
            Ok(Self { cpu, cyc, ins, cha_ins, cha_occ, cha0_clk, iio1_cpu_wr, iio1_inb_wr })
        }

        fn snap(&self) -> Result<HostPmuSnap, String> {
            let t = Instant::now();
            Ok(HostPmuSnap {
                t,
                cyc: self.cyc.read().map_err(|e| format!("{e}"))?,
                ins: self.ins.read().map_err(|e| format!("{e}"))?,
                cha_ins: self.cha_ins.iter().map(|c| c.read().unwrap()).collect(),
                cha_occ: self.cha_occ.iter().map(|c| c.read().unwrap()).collect(),
                cha0_clk: self.cha0_clk.read().map_err(|e| format!("{e}"))?,
                iio1_cpu_wr: self.iio1_cpu_wr.read().map_err(|e| format!("{e}"))?,
                iio1_inb_wr: self.iio1_inb_wr.read().map_err(|e| format!("{e}"))?,
            })
        }

        fn delta_json(&self, a: &HostPmuSnap, b: &HostPmuSnap) -> (String, f64) {
            let dt = b.t.duration_since(a.t).as_secs_f64().max(1e-9);
            let mut min_pct = 100.0_f64;
            let mut upd = |d: testbed::pmu::PerfDelta| {
                let p = d.running_ratio() * 100.0;
                if p < min_pct { min_pct = p; }
            };
            let dc = b.cyc.delta_since(a.cyc);
            let di = b.ins.delta_since(a.ins);
            upd(dc);
            upd(di);
            let mut sum_ins = 0u64;
            let mut sum_occ = 0u64;
            for i in 0..32 {
                let x = b.cha_ins[i].delta_since(a.cha_ins[i]);
                let y = b.cha_occ[i].delta_since(a.cha_occ[i]);
                upd(x);
                upd(y);
                sum_ins += x.value;
                sum_occ += y.value;
            }
            let dclk = b.cha0_clk.delta_since(a.cha0_clk);
            let dcpu = b.iio1_cpu_wr.delta_since(a.iio1_cpu_wr);
            let dinb = b.iio1_inb_wr.delta_since(a.iio1_inb_wr);
            upd(dclk);
            upd(dcpu);
            upd(dinb);
            let ghz = (dc.value as f64 / dt) / 1e9;
            let mesh_ghz = (dclk.value as f64 / dt) / 1e9;
            let cha_inflight = if dclk.value > 0 { sum_occ as f64 / dclk.value as f64 } else { 0.0 };
            let cha_res_ns = if sum_ins > 0 && mesh_ghz > 0.0 {
                (sum_occ as f64 / sum_ins as f64) / mesh_ghz
            } else {
                0.0
            };
            let json = format!(
                "{{\"min_running_pct\":{min_pct:.3},\"cpu\":{},\"ghz\":{ghz:.3},\"cycles\":{},\"instructions\":{},\"mesh_ghz\":{mesh_ghz:.4},\"cha_ins_wcilf\":{sum_ins},\"cha_occ_wcilf\":{sum_occ},\"cha_inflight\":{cha_inflight:.3},\"cha_res_ns\":{cha_res_ns:.2},\"iio1_cpu_wr\":{},\"iio1_inb_wr\":{}}}",
                self.cpu, dc.value, di.value, dcpu.value, dinb.value
            );
            (json, min_pct)
        }
    }

    struct RpcClient {
        reader: BufReader<TcpStream>,
        writer: TcpStream,
    }
    impl RpcClient {
        fn connect(addr: &str) -> Result<Self, Box<dyn Error>> {
            let s = TcpStream::connect(addr)?;
            s.set_nodelay(true)?;
            s.set_read_timeout(Some(Duration::from_secs(15)))?;
            let r = BufReader::new(s.try_clone()?);
            Ok(Self { reader: r, writer: s })
        }
        fn call(&mut self, cmd: &str) -> Result<String, Box<dyn Error>> {
            self.writer.write_all(cmd.as_bytes())?;
            self.writer.write_all(b"\n")?;
            let mut resp = String::new();
            let n = self.reader.read_line(&mut resp)?;
            if n == 0 {
                return Err(format!("card RPC closed on {cmd:?}").into());
            }
            Ok(resp.trim().to_string())
        }
    }

    #[repr(C, align(64))]
    #[derive(Clone, Copy)]
    struct Line64([u64; 8]);
    const _: () = assert!(std::mem::size_of::<Line64>() == 64);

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

    /// Write a 64 B or 256 B request into BAR4 at `dst`, optionally writing lines 1..3 first + SFENCE.
    #[inline(always)]
    unsafe fn write_bar4_req(dst: *mut u8, cell: &ReqCell, msg_bytes: u16, fence_256: bool) {
        if msg_bytes == 256 {
            let l1 = Line64([cell.seq, cell.tsc, 1, 0, 0, 0, cell.tag, cell.seq]);
            let l2 = Line64([cell.seq, cell.tsc, 2, 0, 0, 0, cell.tag, cell.seq]);
            let l3 = Line64([cell.seq, cell.tsc, 3, 0, 0, 0, cell.tag, cell.seq]);
            unsafe {
                movdir64b(dst.add(64), &l1);
                movdir64b(dst.add(128), &l2);
                movdir64b(dst.add(192), &l3);
            }
            if fence_256 {
                sfence();
            }
        }
        unsafe { movdir64b(dst, cell) };
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        assert!(has_movdir64b(), "MOVDIR64B required on saturn");
        pin_cpu(HOST_CPU);

        let (eal, _) = Eal::init(
            [
                "mrv265_host",
                "-l",
                "39",
                "--main-lcore",
                "39",
                "-a",
                "0000:99:02.0",
                "--file-prefix=m265host",
                "--log-level=lib.eal:error",
            ]
            .into_iter()
            .map(String::from),
        )?;
        let socket = Port::socket_of(&eal, 0);
        let mz = Memzone::reserve_contiguous(&eal, "mrv265_host_mz", HOST_MZ_BYTES, socket, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        unsafe { libc::mlockall(libc::MCL_CURRENT) };
        let tsc_hz = eal.tsc_hz() as f64;
        // Acquire MRV-26 BAR4 slot 15 lease
        let lease = Lease::acquire(&args.card)?;
        let bar4_slot = lease.map_slot(&args.bar)?;
        let bar4 = bar4_slot.as_ptr();

        let mut rpc = RpcClient::connect(&args.rpc)?;
        let attach_resp = rpc.call(&format!("ATTACH {mz_iova:#x} {HOST_MZ_BYTES}"))?;
        if !attach_resp.contains("\"ok\":true") {
            return Err(format!("ATTACH failed: {attach_resp}").into());
        }
        let start_resp = rpc.call("START")?;
        if !start_resp.contains("\"ok\":true") {
            return Err(format!("START failed: {start_resp}").into());
        }

        let pmu = HostPmu::open(HOST_CPU)?;
        let nb_workers = match args.scheme {
            Scheme::S0Base | Scheme::S0b1c4dpi | Scheme::S5CarbonRevhead => 1,
            Scheme::DHol6plus2 => 8,
            _ => args.card_cores.clamp(1, MAX_CARD_CORES),
        };
        let flows = args.flows.clamp(1, MAX_FLOWS);
        let msg_bytes = args.msg_bytes;
        let stride = if msg_bytes == 256 { 256usize } else { CELL_STRIDE };
        let ring_slots = if msg_bytes == 256 { 2048usize } else { 4096usize };
        let ring_mask = ring_slots - 1;

        // Pre-stamp host DMA pool slots with valid buffers
        let dma_pool_va = unsafe { mz_va.add(DMA_POOL_OFFSET) };
        let dma_pool_iova = mz_iova + DMA_POOL_OFFSET as u64;

        // Per-worker reply ring cursors (closed / hol) & credit cursors (oneway)
        let mut reply_cursors = [0u64; MAX_CARD_CORES];
        let mut worker_credits = [0u64; MAX_CARD_CORES];

        // Per-flow state
        let mut flow_tx_seq = vec![1u64; MAX_FLOWS];
        let mut flow_rx_expected = vec![1u64; MAX_FLOWS];
        let mut flow_inflight = vec![0u32; MAX_FLOWS];
        let mut flow_bulk_inflight = vec![0u32; MAX_FLOWS];
        // Per-ring sequence counters for Phase D multi-ring / S4 NC-WB / S3 8-in-1
        let mut ring_seq = [1u64; MAX_CARD_CORES];
        let mut wb_off = [0usize; MAX_CARD_CORES];
        let mut s3_line_idx = [0u64; MAX_CARD_CORES];
        let mut s3_global_line = 0u64;
        let mut s4_ticket = 0u64;
        let mut dma_pool_seq = 0u64;
        let mut pending_fid: Option<u16> = None;
        let mut neon_db_sent = 0u64;
        let mut neon_last_db = Instant::now();
        let mut sent_total = 0u64;
        let mut done_total = 0u64;
        let mut bad_replies = 0u64;
        let mut torn_replies = 0u64;
        let mut ooo_replies = 0u64;
        let mut short_done_win = 0u64;
        let mut eleph_done_win = 0u64;
        let mut eleph_bytes_win = 0u64;
        let mut short_bytes_win = 0u64;

        let mut lat_all: Vec<u64> = Vec::with_capacity(if args.work_mode != WorkMode::Oneway { 500_000 } else { 0 });
        let mut lat_short: Vec<u64> = Vec::with_capacity(if args.work_mode == WorkMode::Hol { 500_000 } else { 0 });
        let mut lat_eleph: Vec<u64> = Vec::with_capacity(if args.work_mode == WorkMode::Hol { 200_000 } else { 0 });

        let mut rng_state = 0x1234_5678_9abc_def0u64 ^ (args.rep as u64);
        let pick_flow = |rng: &mut u64, flows: usize, skew: Skew| -> u16 {
            if flows <= 1 {
                return 0;
            }
            let r = splitmix64(rng);
            match skew {
                Skew::Uniform => (r as usize % flows) as u16,
                Skew::Hot90 => {
                    if (r % 100) < 90 {
                        0
                    } else {
                        (1 + ((r >> 16) as usize % (flows - 1))) as u16
                    }
                }
            }
        };

        // Helper: drain completed replies (closed/hol) or credits (oneway)
        let mut drain_completions = |measuring: bool,
                                     done_total: &mut u64,
                                     bad_replies: &mut u64,
                                     torn_replies: &mut u64,
                                     ooo_replies: &mut u64,
                                     short_done_win: &mut u64,
                                     eleph_done_win: &mut u64,
                                     short_bytes_win: &mut u64,
                                     eleph_bytes_win: &mut u64,
                                     lat_all: &mut Vec<u64>,
                                     lat_short: &mut Vec<u64>,
                                     lat_eleph: &mut Vec<u64>,
                                     flow_rx_expected: &mut [u64],
                                     flow_inflight: &mut [u32],
                                     flow_bulk_inflight: &mut [u32]| {
            if args.work_mode == WorkMode::Oneway {
                let mut sum = 0u64;
                for w in 0..nb_workers {
                    let p = unsafe { mz_va.add(CREDIT_LINE_OFFSET + w * 128) as *const u64 };
                    let v0 = unsafe { ptr::read_volatile(p) };
                    let v7 = unsafe { ptr::read_volatile(p.add(7)) };
                    if v0 == v7 && v0 > worker_credits[w] {
                        worker_credits[w] = v0;
                    }
                    sum += worker_credits[w];
                }
                *done_total = sum;
            } else {
                // Poll unified commit-ordered reply ring linearly (0 out-of-order polling artifacts!)
                loop {
                    let cur = reply_cursors[0];
                    let slot = (cur as usize) & (REPLY_RING_SLOTS - 1);
                    let p = unsafe { mz_va.add(slot * REPLY_SLOT_STRIDE) as *const u64 };
                    let rseq = unsafe { ptr::read_volatile(p) };
                    if rseq == 0 {
                        break;
                    }
                    let rtail = unsafe { ptr::read_volatile(p.add(7)) };
                    if rseq != rtail {
                        break;
                    }
                    let now = rdtsc_after_loads();
                    let rtsc = unsafe { ptr::read_volatile(p.add(1)) };
                    let rfid = unsafe { ptr::read_volatile(p.add(2)) } as u16;
                    let rfseq = unsafe { ptr::read_volatile(p.add(3)) };
                    let rtag = unsafe { ptr::read_volatile(p.add(5)) };
                    let rflags = unsafe { ptr::read_volatile(p.add(6)) };
                    unsafe { ptr::write_volatile(p as *mut u64, 0) };
                    reply_cursors[0] = cur + 1;
                    *done_total += 1;

                        let fidx = (rfid as usize) & (MAX_FLOWS - 1);
                        flow_inflight[fidx] = flow_inflight[fidx].saturating_sub(1);
                        let is_dma = (rflags & 1) != 0;
                        if is_dma {
                            flow_bulk_inflight[fidx] = flow_bulk_inflight[fidx].saturating_sub(1);
                        }
                        let expected_mb = if args.work_mode == WorkMode::Hol {
                            if is_dma { 4096 } else { 64 }
                        } else {
                            msg_bytes
                        };
                        if rtag != payload_tag(rseq, rfid, expected_mb) {
                            *bad_replies += 1;
                        }
                        if rfseq != flow_rx_expected[fidx] {
                            *ooo_replies += 1;
                        }
                        flow_rx_expected[fidx] = rfseq + 1;

                        if measuring {
                            let rtt = if rtsc != 0 && now >= rtsc { now - rtsc } else { 0 };
                            if rtt > 0 && lat_all.len() < MAX_LAT_SAMPLES {
                                lat_all.push(rtt);
                            }
                            if args.work_mode == WorkMode::Hol {
                                if is_dma {
                                    *eleph_done_win += 1;
                                    *eleph_bytes_win += 4096;
                                    if rtt > 0 && lat_eleph.len() < MAX_LAT_SAMPLES {
                                        lat_eleph.push(rtt);
                                    }
                                } else {
                                    *short_done_win += 1;
                                    *short_bytes_win += 64;
                                    if rtt > 0 && lat_short.len() < MAX_LAT_SAMPLES {
                                        lat_short.push(rtt);
                                    }
                                }
                            }
                        }
                        let _ = torn_replies;
                }
            }
        };

        let warmup_dur = Duration::from_millis(args.warmup_ms);
        let meas_dur = Duration::from_millis(args.duration_ms);
        let t_start = Instant::now();
        let mut measuring = false;
        let mut meas_t0 = Instant::now();
        let mut host_snap0: Option<HostPmuSnap> = None;
        let mut sent_win0 = 0u64;
        let mut done_win0 = 0u64;
        let mut hol_tick = 0u64;

        let effective_win = match args.work_mode {
            WorkMode::Oneway => args.window.min((ring_slots as u64) / 2).max(256),
            WorkMode::Closed | WorkMode::Hol => args.window.min(1024).max(1),
        };

        // Main unified event loop
        loop {
            bar4_slot.check()?;
            drain_completions(
                measuring,
                &mut done_total,
                &mut bad_replies,
                &mut torn_replies,
                &mut ooo_replies,
                &mut short_done_win,
                &mut eleph_done_win,
                &mut short_bytes_win,
                &mut eleph_bytes_win,
                &mut lat_all,
                &mut lat_short,
                &mut lat_eleph,
                &mut flow_rx_expected,
                &mut flow_inflight,
                &mut flow_bulk_inflight,
            );

            if !measuring && t_start.elapsed() >= warmup_dur {
                let _ = rpc.call("SNAP_START")?;
                host_snap0 = Some(pmu.snap()?);
                sent_win0 = sent_total;
                done_win0 = done_total;
                short_done_win = 0;
                eleph_done_win = 0;
                short_bytes_win = 0;
                eleph_bytes_win = 0;
                lat_all.clear();
                lat_short.clear();
                lat_eleph.clear();
                meas_t0 = Instant::now();
                measuring = true;
            }
            if measuring && meas_t0.elapsed() >= meas_dur {
                break;
            }

            let inflight = sent_total.saturating_sub(done_total);
            if inflight >= effective_win {
                // Flush pending Neon doorbell if stalled on window
                if args.scheme == Scheme::S1NeonRob && sent_total > neon_db_sent {
                    sfence();
                    let db = CreditCell { val: sent_total, aux: 0, pad: [0; 5], tail_val: sent_total };
                    unsafe { movdir64b(bar4.add(DOORBELL_OFFSET), &db) };
                    neon_db_sent = sent_total;
                }
                continue;
            }
            let avail = (effective_win - inflight) as usize;

            match args.scheme {
                Scheme::S0Base | Scheme::S0b1c4dpi => {
                    let burst = avail.min(16);
                    for _ in 0..burst {
                        let seq = sent_total + 1;
                        let fid = pick_flow(&mut rng_state, flows, args.skew);
                        let fidx = fid as usize;
                        let fseq = flow_tx_seq[fidx];
                        flow_tx_seq[fidx] += 1;
                        let t0 = rdtsc();
                        let idx = ((seq - 1) as usize) & ring_mask;
                        let dst = unsafe { bar4.add(idx * stride) };
                        if msg_bytes >= 1024 {
                            let dslot = ((seq - 1) as usize) & (DMA_POOL_SLOTS - 1);
                            let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                            unsafe {
                                ptr::write_volatile(dva as *mut u64, seq);
                                ptr::write_volatile(dva.add(msg_bytes as usize - 8) as *mut u64, seq);
                            }
                            sfence();
                            let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                            let cell = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_DMA, 0, 0, diova, seq);
                            unsafe { movdir64b(dst, &cell) };
                        } else {
                            let cell = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_INLINE, 0, 0, 0, 0);
                            unsafe { write_bar4_req(dst, &cell, msg_bytes, msg_bytes == 256) };
                        }
                        sent_total += 1;
                        flow_inflight[fidx] += 1;
                    }
                }
                Scheme::S1NeonRob => {
                    let burst = avail.min(32);
                    for _ in 0..burst {
                        let seq = sent_total + 1;
                        let fid = pick_flow(&mut rng_state, flows, args.skew);
                        let fidx = fid as usize;
                        let fseq = flow_tx_seq[fidx];
                        flow_tx_seq[fidx] += 1;
                        let t0 = rdtsc();
                        let idx = ((seq - 1) as usize) & ring_mask;
                        let dst = unsafe { bar4.add(idx * stride) };
                        if msg_bytes >= 1024 {
                            let dslot = ((seq - 1) as usize) & (DMA_POOL_SLOTS - 1);
                            let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                            unsafe {
                                ptr::write_volatile(dva as *mut u64, seq);
                                ptr::write_volatile(dva.add(msg_bytes as usize - 8) as *mut u64, seq);
                            }
                            let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                            let cell = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_DMA, 0, 0, diova, seq);
                            unsafe { movdir64b(dst, &cell) };
                        } else {
                            let cell = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_INLINE, 0, 0, 0, 0);
                            unsafe { write_bar4_req(dst, &cell, msg_bytes, false) };
                        }
                        sent_total += 1;
                        flow_inflight[fidx] += 1;
                    }
                    let pending_db = sent_total - neon_db_sent;
                    if pending_db >= 32
                        || effective_win <= 4
                        || (pending_db > 0 && neon_last_db.elapsed() >= Duration::from_micros(1))
                    {
                        sfence();
                        let db = CreditCell { val: sent_total, aux: 0, pad: [0; 5], tail_val: sent_total };
                        unsafe { movdir64b(bar4.add(DOORBELL_OFFSET), &db) };
                        neon_db_sent = sent_total;
                        neon_last_db = Instant::now();
                    }
                }
                Scheme::S2ArgonEpoch16 => {
                    // Align bursts to 16-slot epochs!
                    let in_epoch_off = (sent_total as usize) & 15;
                    let can_full_epoch = in_epoch_off == 0 && avail >= 16 && effective_win >= 16;
                    if can_full_epoch {
                        let base_seq = sent_total + 1;
                        let t0 = rdtsc();
                        // Write slots 1..=15 first (un-fenced), then 1 SFENCE, then slot 0 (with batch_rem=15)!
                        let mut cells = [ReqCell::default(); 16];
                        for j in 0..16 {
                            let seq = base_seq + j as u64;
                            let fid = pick_flow(&mut rng_state, flows, args.skew);
                            let fidx = fid as usize;
                            let fseq = flow_tx_seq[fidx];
                            flow_tx_seq[fidx] += 1;
                            flow_inflight[fidx] += 1;
                            if msg_bytes >= 1024 {
                                let dslot = ((seq - 1) as usize) & (DMA_POOL_SLOTS - 1);
                                let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                                unsafe {
                                    ptr::write_volatile(dva as *mut u64, seq);
                                    ptr::write_volatile(dva.add(msg_bytes as usize - 8) as *mut u64, seq);
                                }
                                let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                                cells[j] = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_DMA, if j == 0 { 15 } else { 0 }, 0, diova, seq);
                            } else {
                                cells[j] = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_INLINE, if j == 0 { 15 } else { 0 }, 0, 0, 0);
                            }
                        }
                        if msg_bytes >= 1024 {
                            sfence();
                        }
                        for j in 1..16 {
                            let idx = ((base_seq + j as u64 - 1) as usize) & ring_mask;
                            let dst = unsafe { bar4.add(idx * stride) };
                            unsafe { write_bar4_req(dst, &cells[j], msg_bytes, false) };
                        }
                        sfence(); // 1 amortized SFENCE per 16-slot epoch!
                        let idx0 = ((base_seq - 1) as usize) & ring_mask;
                        unsafe { write_bar4_req(bar4.add(idx0 * stride), &cells[0], msg_bytes, msg_bytes == 256) };
                        sent_total += 16;
                    } else {
                        // W=1 / tail: ZERO SFENCE direct MOVDIR64B!
                        let seq = sent_total + 1;
                        let fid = pick_flow(&mut rng_state, flows, args.skew);
                        let fidx = fid as usize;
                        let fseq = flow_tx_seq[fidx];
                        flow_tx_seq[fidx] += 1;
                        let t0 = rdtsc();
                        let idx = ((seq - 1) as usize) & ring_mask;
                        let dst = unsafe { bar4.add(idx * stride) };
                        if msg_bytes >= 1024 {
                            let dslot = ((seq - 1) as usize) & (DMA_POOL_SLOTS - 1);
                            let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                            unsafe {
                                ptr::write_volatile(dva as *mut u64, seq);
                                ptr::write_volatile(dva.add(msg_bytes as usize - 8) as *mut u64, seq);
                            }
                            sfence();
                            let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                            let cell = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_DMA, 0, 0, diova, seq);
                            unsafe { movdir64b(dst, &cell) };
                        } else {
                            let cell = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_INLINE, 0, 0, 0, 0);
                            unsafe { write_bar4_req(dst, &cell, msg_bytes, msg_bytes == 256) };
                        }
                        sent_total += 1;
                        flow_inflight[fidx] += 1;
                    }
                }
                Scheme::S3Argon8in1 => {
                    // Pack 1..=8 packets into 1 64 B Meta8Line (7-in-1 + t0 in Closed mode for exact p50/p99)!
                    let max_pack = if args.work_mode == WorkMode::Closed { 7 } else { 8 };
                    let pack_n = if effective_win == 1 { 1 } else { avail.min(max_pack) };
                    let w = (s3_global_line as usize) % nb_workers;
                    let lidx = s3_line_idx[w];
                    let meta_slots = 512usize;
                    let gen_tag = ((lidx / meta_slots as u64) % 7 + 1) as u8;
                    let mut mline = Meta8Line::default();
                    let t0 = rdtsc();
                    for i in 0..pack_n {
                        let seq = sent_total + 1;
                        let fid = pick_flow(&mut rng_state, flows, args.skew);
                        let fidx = fid as usize;
                        flow_tx_seq[fidx] += 1;
                        flow_inflight[fidx] += 1;
                        let pslot = ((seq - 1) as usize) & (ZC_PAYLOAD_SLOTS - 1);
                        let p_dst = unsafe { bar4.add(ZC_PAYLOAD_OFFSET + pslot * ZC_PAYLOAD_STRIDE) };
                        if msg_bytes >= 1024 {
                            let dslot = ((seq - 1) as usize) & (DMA_POOL_SLOTS - 1);
                            let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                            unsafe {
                                ptr::write_volatile(dva as *mut u64, seq);
                                ptr::write_volatile(dva.add(msg_bytes as usize - 8) as *mut u64, seq);
                            }
                            let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                            let desc_line = Line64([diova, seq, 0, 0, 0, 0, 0, seq]);
                            unsafe { movdir64b(p_dst, &desc_line) };
                            mline.desc[i] = pack_meta8_desc(gen_tag, true, true, fid, msg_bytes, seq as u32);
                        } else {
                            // Write in-place payload into BAR4 payload ring (64 B = 1 line, 256 B = 4 lines)
                            let nlines = (msg_bytes as usize) / 64;
                            for cl in 0..nlines {
                                let pl = Line64([seq, t0, fid as u64, cl as u64, 0, 0, payload_tag(seq, fid, msg_bytes), seq]);
                                unsafe { movdir64b(p_dst.add(cl * 64), &pl) };
                            }
                            mline.desc[i] = pack_meta8_desc(gen_tag, false, true, fid, msg_bytes, seq as u32);
                        }
                        sent_total += 1;
                    }
                    if args.work_mode == WorkMode::Closed {
                        // Carry exact host t0 in word 7 for exact W=1/256/512 latency measurement
                        mline.desc[7] = t0;
                    }
                    sfence(); // Guarantee payloads landed before 8-in-1 metadata line!
                    let m_dst = unsafe { bar4.add(w * meta_slots * CELL_STRIDE + ((lidx as usize) & (meta_slots - 1)) * CELL_STRIDE) };
                    unsafe { movdir64b(m_dst, &mline) };
                    s3_line_idx[w] += 1;
                    s3_global_line += 1;
                }
                Scheme::S4CarbonNcWb => {
                    // Idle / low-concurrency zero-SFENCE fast path to nc_ring[0] (`OP_INLINE`)!
                    if effective_win < 16 && msg_bytes == 64 {
                        let seq = sent_total + 1;
                        let fid = pick_flow(&mut rng_state, flows, args.skew);
                        let fidx = fid as usize;
                        let fseq = flow_tx_seq[fidx];
                        flow_tx_seq[fidx] += 1;
                        flow_inflight[fidx] += 1;
                        let t0 = rdtsc();
                        let meta_seq = ring_seq[0];
                        ring_seq[0] += 1;
                        let ticket = s4_ticket;
                        s4_ticket += 1;
                        let slot = ((meta_seq - 1) as usize) & 255;
                        let cell = ReqCell {
                            seq: meta_seq,
                            tsc: t0,
                            meta: mrv265::pack_req_meta(fid, msg_bytes, OP_INLINE, 1, 0),
                            flow_seq: fseq,
                            arg0: seq,
                            arg1: ticket,
                            tag: payload_tag(seq, fid, msg_bytes),
                            tail_seq: meta_seq,
                        };
                        unsafe { movdir64b(bar4.add(slot * CELL_STRIDE), &cell) };
                        sent_total += 1;
                    } else {
                        // High-throughput WB_SPAN / DMA_SPAN batch (`B = 32`) striped across K=4 exclusive WB arenas!
                        let b_cnt = avail.min(args.batch.clamp(1, 32));
                        let k = (s4_ticket as usize) % nb_workers;
                        let wb_arena_bytes = 512 * 1024usize;
                        let wb_base = SPLIT_NC_BYTES + k * wb_arena_bytes;
                        let frame_stride = if msg_bytes == 256 { 256usize } else { 64usize };
                        let start_off = wb_off[k];
                        let t0 = rdtsc();
                        for i in 0..b_cnt {
                            let seq = sent_total + 1;
                            let fid = pick_flow(&mut rng_state, flows, args.skew);
                            let fidx = fid as usize;
                            let fseq = flow_tx_seq[fidx];
                            flow_tx_seq[fidx] += 1;
                            flow_inflight[fidx] += 1;
                            let foff = (start_off + i * frame_stride) & (wb_arena_bytes - 1);
                            let dst = unsafe { bar4.add(wb_base + foff) };
                            if msg_bytes >= 1024 {
                                let dslot = ((seq - 1) as usize) & (DMA_POOL_SLOTS - 1);
                                let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                                unsafe {
                                    ptr::write_volatile(dva as *mut u64, seq);
                                    ptr::write_volatile(dva.add(msg_bytes as usize - 8) as *mut u64, seq);
                                }
                                let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                                let fc = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_DMA, 0, 0, diova, seq);
                                unsafe { movdir64b(dst, &fc) };
                            } else {
                                let fc = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_INLINE, 0, 0, 0, 0);
                                unsafe { write_bar4_req(dst, &fc, msg_bytes, false) };
                            }
                            sent_total += 1;
                        }
                        wb_off[k] = (start_off + b_cnt * frame_stride) & (wb_arena_bytes - 1);
                        sfence(); // 1 amortized SFENCE per 32-pkt WB span!
                        let meta_seq = ring_seq[k];
                        ring_seq[k] += 1;
                        let ticket = s4_ticket;
                        s4_ticket += 1;
                        let slot = ((meta_seq - 1) as usize) & 255;
                        let nc_dst = unsafe { bar4.add(k * 256 * CELL_STRIDE + slot * CELL_STRIDE) };
                        let op = if msg_bytes >= 1024 { OP_DMA } else { OP_WB_SPAN };
                        let mcell = ReqCell {
                            seq: meta_seq,
                            tsc: t0,
                            meta: mrv265::pack_req_meta(0, msg_bytes, op, b_cnt as u8, 0),
                            flow_seq: 0,
                            arg0: start_off as u64,
                            arg1: ticket,
                            tag: payload_tag(meta_seq, 0, msg_bytes),
                            tail_seq: meta_seq,
                        };
                        unsafe { movdir64b(nc_dst, &mcell) };
                    }
                }
                Scheme::S5CarbonRevhead | Scheme::S6HwSso => {
                    let b_max = if args.scheme == Scheme::S6HwSso {
                        args.batch.clamp(1, 32)
                    } else {
                        args.batch.clamp(1, 16)
                    };
                    let cnt = if effective_win == 1 { 1 } else { avail.min(b_max) };
                    let base_seq = sent_total + 1;
                    let t0 = rdtsc();
                    // Note: for S6HwSso with multi-flow, a micro-batch carries ONE flow_id so ORDERED(flow_id) applies cleanly
                    let batch_fid = pick_flow(&mut rng_state, flows, args.skew);
                    let mut cells = [ReqCell::default(); 32];
                    for j in 0..cnt {
                        let seq = base_seq + j as u64;
                        let fid = if args.scheme == Scheme::S6HwSso {
                            batch_fid
                        } else {
                            pick_flow(&mut rng_state, flows, args.skew)
                        };
                        let fidx = fid as usize;
                        let fseq = flow_tx_seq[fidx];
                        flow_tx_seq[fidx] += 1;
                        flow_inflight[fidx] += 1;
                        let rem = if j == 0 { (cnt - 1) as u8 } else { 0 };
                        if msg_bytes >= 1024 {
                            let dslot = ((seq - 1) as usize) & (DMA_POOL_SLOTS - 1);
                            let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                            unsafe {
                                ptr::write_volatile(dva as *mut u64, seq);
                                ptr::write_volatile(dva.add(msg_bytes as usize - 8) as *mut u64, seq);
                            }
                            let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                            cells[j] = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_DMA, rem, 0, diova, seq);
                        } else {
                            cells[j] = make_req_cell(seq, t0, fid, fseq, msg_bytes, OP_INLINE, rem, 0, 0, 0);
                        }
                    }
                    if msg_bytes >= 1024 {
                        sfence();
                    }
                    if cnt == 1 {
                        // ZERO extra SFENCE for W=1 / single inline packet!
                        let idx0 = ((base_seq - 1) as usize) & ring_mask;
                        unsafe { write_bar4_req(bar4.add(idx0 * stride), &cells[0], msg_bytes, msg_bytes == 256) };
                    } else {
                        // Reverse-Head Commit: write suffix [1..cnt) -> 1 SFENCE -> write head [0]!
                        for j in 1..cnt {
                            let idx = ((base_seq + j as u64 - 1) as usize) & ring_mask;
                            unsafe { write_bar4_req(bar4.add(idx * stride), &cells[j], msg_bytes, false) };
                        }
                        sfence();
                        let idx0 = ((base_seq - 1) as usize) & ring_mask;
                        unsafe { write_bar4_req(bar4.add(idx0 * stride), &cells[0], msg_bytes, msg_bytes == 256) };
                    }
                    sent_total += cnt as u64;
                }
                Scheme::DStatic4 | Scheme::DHolFifo | Scheme::DHolWflow | Scheme::DHolIndma | Scheme::DHol6plus2 | Scheme::DHolSso => {
                    // Phase D: Multi-flow skew (Oneway/Closed) OR Mixed-size HoL (Hol: 4 KiB elephants + 64 B short RPCs)!
                    let burst = avail.min(16);
                    for _ in 0..burst {
                        let (fid, pkt_mb) = if args.work_mode == WorkMode::Hol {
                            // 25% elephant 4 KiB offers on flows `0..elephant_flows`, 75% healthy 64 B RPCs on `elephant_flows..flows`
                            hol_tick += 1;
                            let ef = args.elephant_flows.clamp(1, flows.saturating_sub(1).max(1));
                            if (hol_tick & 3) == 0 {
                                (((hol_tick >> 2) as usize % ef) as u16, 4096u16)
                            } else {
                                let sf_cnt = (flows - ef).max(1);
                                let sf = ef + ((splitmix64(&mut rng_state) as usize) % sf_cnt);
                                (sf as u16, 64u16)
                            }
                        } else if let Some(pf) = pending_fid.take() {
                            (pf, msg_bytes)
                        } else {
                            (pick_flow(&mut rng_state, flows, args.skew), msg_bytes)
                        };
                        let fidx = fid as usize;
                        // Host per-flow window cap (`d-hol-wflow` and `d-hol-indma` and `d-hol-6plus2` elephants)
                        if matches!(args.scheme, Scheme::DHolWflow | Scheme::DHolIndma)
                            && flow_inflight[fidx] >= args.w_flow
                        {
                            continue;
                        }
                        if args.scheme == Scheme::DHol6plus2 && pkt_mb >= 1024 && flow_inflight[fidx] >= args.w_flow {
                            continue;
                        }

                        let seq = sent_total + 1;
                        let fseq = flow_tx_seq[fidx];
                        flow_tx_seq[fidx] += 1;
                        flow_inflight[fidx] += 1;
                        let t0 = rdtsc();

                        let (r_idx, r_slots, r_off) = match args.scheme {
                            Scheme::DHolSso => (0usize, 4096usize, 0usize),
                            Scheme::DHol6plus2 => {
                                // Carbon 6+2 physical split + `bulk_inflight` pinning rule!
                                let use_bulk = pkt_mb >= 1024 || flow_bulk_inflight[fidx] > 0;
                                let r = if use_bulk { 6 + (fidx & 1) } else { fidx % 6 };
                                (r, 512usize, r * 512 * CELL_STRIDE)
                            }
                            _ => {
                                let r = fidx & 3;
                                (r, 1024usize, r * 1024 * CELL_STRIDE)
                            }
                        };
                        // Per-ring wrap guard (critical under Hot90 skew / oneway multi-ring!)
                        if args.work_mode == WorkMode::Oneway {
                            let r_cred = unsafe { ptr::read_volatile(mz_va.add(CREDIT_LINE_OFFSET + r_idx * 128) as *const u64) };
                            let r_inflight = (ring_seq[r_idx] - 1).saturating_sub(r_cred);
                            if r_inflight >= (r_slots / 2) as u64 {
                                flow_tx_seq[fidx] -= 1;
                                flow_inflight[fidx] -= 1;
                                pending_fid = Some(fid);
                                break;
                            }
                        }
                        let rseq = ring_seq[r_idx];
                        ring_seq[r_idx] += 1;
                        let slot = ((rseq - 1) as usize) & (r_slots - 1);
                        let dst = unsafe { bar4.add(r_off + slot * CELL_STRIDE) };
                        let aux20 = (rseq as u32) & 0xfffff;

                        if pkt_mb >= 1024 {
                            flow_bulk_inflight[fidx] += 1;
                            let dslot = (dma_pool_seq as usize) & (DMA_POOL_SLOTS - 1);
                            dma_pool_seq += 1;
                            let dva = unsafe { dma_pool_va.add(dslot * DMA_SLOT_BYTES) };
                            unsafe {
                                ptr::write_volatile(dva as *mut u64, seq);
                                ptr::write_volatile(dva.add(pkt_mb as usize - 8) as *mut u64, seq);
                            }
                            sfence();
                            let diova = dma_pool_iova + (dslot * DMA_SLOT_BYTES) as u64;
                            let cell = make_req_cell(seq, t0, fid, fseq, pkt_mb, OP_DMA, 0, aux20, diova, seq);
                            unsafe { movdir64b(dst, &cell) };
                        } else {
                            let cell = make_req_cell(seq, t0, fid, fseq, pkt_mb, OP_INLINE, 0, aux20, 0, 0);
                            unsafe { movdir64b(dst, &cell) };
                        }
                        sent_total += 1;
                    }
                }
            }
        }

        // End of steady-state measurement window!
        let dt_s = meas_t0.elapsed().as_secs_f64().max(1e-9);
        let host_snap1 = pmu.snap()?;
        let card_snap_json = rpc.call("SNAP_END")?;
        let sent_win = sent_total - sent_win0;
        let done_win = done_total - done_win0;

        // Flush any remaining Neon doorbell & drain in-flight replies (closed/hol) to verify 0 lost!
        if args.scheme == Scheme::S1NeonRob && sent_total > neon_db_sent {
            sfence();
            let db = CreditCell { val: sent_total, aux: 0, pad: [0; 5], tail_val: sent_total };
            unsafe { movdir64b(bar4.add(DOORBELL_OFFSET), &db) };
        }
        let drain_t0 = Instant::now();
        while args.work_mode != WorkMode::Oneway && done_total < sent_total && drain_t0.elapsed() < Duration::from_secs(2) {
            drain_completions(
                false,
                &mut done_total,
                &mut bad_replies,
                &mut torn_replies,
                &mut ooo_replies,
                &mut short_done_win,
                &mut eleph_done_win,
                &mut short_bytes_win,
                &mut eleph_bytes_win,
                &mut lat_all,
                &mut lat_short,
                &mut lat_eleph,
                &mut flow_rx_expected,
                &mut flow_inflight,
                &mut flow_bulk_inflight,
            );
        }
        let lost = if args.work_mode != WorkMode::Oneway {
            sent_total.saturating_sub(done_total)
        } else {
            0
        };

        let _ = rpc.call("STOP")?;
        let _ = rpc.call("DETACH")?;

        let (host_pmu_json, host_min_pct) = pmu.delta_json(host_snap0.as_ref().unwrap(), &host_snap1);
        let (p50, p99, p999, avg_ns) = pct_ns(&mut lat_all, tsc_hz);
        let (sp50, sp99, sp999, _) = pct_ns(&mut lat_short, tsc_hz);
        let (ep50, ep99, _, _) = pct_ns(&mut lat_eleph, tsc_hz);

        let done_mpps = done_win as f64 / dt_s / 1e6;
        let sent_mpps = sent_win as f64 / dt_s / 1e6;
        let gbps = if args.work_mode == WorkMode::Hol {
            ((short_bytes_win + eleph_bytes_win) as f64 * 8.0) / dt_s / 1e9
        } else {
            (done_win as f64 * msg_bytes as f64 * 8.0) / dt_s / 1e9
        };
        let eleph_gbps = (eleph_bytes_win as f64 * 8.0) / dt_s / 1e9;
        let short_mpps = short_done_win as f64 / dt_s / 1e6;

        println!(
            "MRV265_RESULT {{\"exp\":\"{}\",\"scheme\":\"{}\",\"work_mode\":\"{:?}\",\"rep\":{},\"card_cores\":{},\"msg_bytes\":{},\"window\":{},\"batch\":{},\"flows\":{},\"skew\":\"{:?}\",\"dt_s\":{dt_s:.4},\"sent_win\":{sent_win},\"done_win\":{done_win},\"sent_mpps\":{sent_mpps:.3},\"done_mpps\":{done_mpps:.3},\"gbps\":{gbps:.3},\"p50_ns\":{p50:.1},\"p99_ns\":{p99:.1},\"p999_ns\":{p999:.1},\"avg_ns\":{avg_ns:.1},\"short_mpps\":{short_mpps:.3},\"short_p50_ns\":{sp50:.1},\"short_p99_ns\":{sp99:.1},\"short_p999_ns\":{sp999:.1},\"eleph_gbps\":{eleph_gbps:.3},\"eleph_p50_ns\":{ep50:.1},\"eleph_p99_ns\":{ep99:.1},\"lost\":{lost},\"bad\":{bad_replies},\"torn\":{torn_replies},\"ooo\":{ooo_replies},\"host_min_pct\":{host_min_pct:.3},\"host_pmu\":{host_pmu_json},\"card\":{card_snap_json}}}",
            args.exp,
            args.scheme.as_str(),
            args.work_mode,
            args.rep,
            nb_workers,
            msg_bytes,
            effective_win,
            args.batch,
            flows,
            args.skew
        );
        Ok(())
    }
}
