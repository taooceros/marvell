//! MRV-329 x86_64 host-side (`saturn` Socket 1 `cpu40` TX + `cpu41` co-running read App)
//! Natural L3 Eviction Benchmark (ZERO `CLFLUSHOPT`!).
//!
//! Compares `MOVDIR64B` DirectPush (4 KiB L1-hot staging buffer, zero host TX pool footprint)
//! vs `dma_ring` (host TX buffer pool `1..=128 MiB`, real CN106 4-core DPI `FromHost` DMA,
//! zero `CLFLUSHOPT`) under natural Socket-1 60 MiB non-inclusive LLC competition with a
//! co-running 2 MiB-hugepage random pointer-chasing read application on `cpu41`.
//!
//! Collects 100.00% non-multiplexed hardware PMU counters simultaneously on:
//!   - App core (`cpu41`): `cycles`, `instructions`, `ref-cycles`, `MEM_LOAD_RETIRED.L3_MISS`,
//!     `MEM_LOAD_L3_MISS_RETIRED.LOCAL_DRAM`, `LLC-load-misses`.
//!   - TX core (`cpu40`): `cycles`, `instructions`, `ref-cycles`, `MEM_LOAD_RETIRED.L3_MISS`,
//!     `OCR.DEMAND_RFO.L3_MISS`, `LLC-load-misses`, `L2_RQSTS.RFO_MISS`.
//!   - Socket-1 uncore (`cpu32`): 8× `uncore_imc` `CAS_COUNT.RD/WR`, 32× `uncore_cha`
//!     `TOR_INSERTS.IA_MISS/IO_MISS`, `uncore_iio_1` CPU wr / inbound DMA rd/wr.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv329_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::cell::UnsafeCell;
    use std::collections::VecDeque;
    use std::error::Error;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{Eal, Mbuf, Mempool, Memzone, rdtsc, rdtsc_after_loads};
    use mrv322::{
        CORE_RING_BYTES, CREDIT_RING_OFFSET, CREDIT_STRIDE, CTRL_PORT, CreditLine, MAX_CARD_CORES,
        MAX_SLOT_STRIDE, OP_DIRECTPUSH, OP_DMA_RING, ReqLine, SLOT_MASK, SLOTS_PER_CORE,
        payload_tag,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfDelta, PerfSample, read_pmu_type, spr};
    use testbed::rt;

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const TX_CPU: usize = 40;
    const APP_CPU: usize = 41;

    /// Host TX memzone (160 MiB on Socket 1):
    ///   [0 .. 4 MiB)     : Credit lines written by CN106 card cores via PEM0 WC
    ///   [4 MiB .. 8 MiB) : DirectPush 4 KiB L1 staging buffer (zero host L3 TX footprint)
    ///   [8 MiB .. 136 MiB): DMA TX packet pool (up to 128 MiB contiguous IOVA)
    const TX_MZ_BYTES: usize = 160 << 20;
    const DP_STAGE_OFFSET: usize = 4 << 20;
    const TX_POOL_OFFSET: usize = 8 << 20;
    const MAX_TX_POOL_MB: usize = 128;

    /// Separate 2 MiB-hugepage memzone on Socket 1 for the co-running read application.
    const APP_MZ_BYTES: usize = 64 << 20;
    const MAX_APP_WS_MB: usize = 64;

    const NUM_IMC: usize = 8;
    const NUM_CHA: usize = 32;

    #[repr(C, align(64))]
    struct Line64([u64; 8]);

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum PathMode {
        AppSolo,
        Directpush,
        DmaRing,
        DpdkMbufFifo,
        DpdkMbufLifo,
        DpdkMbufXcore,
    }

    impl PathMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::AppSolo => "app_solo",
                Self::Directpush => "directpush",
                Self::DmaRing => "dma_ring",
                Self::DpdkMbufFifo => "dpdk_mbuf_fifo",
                Self::DpdkMbufLifo => "dpdk_mbuf_lifo",
                Self::DpdkMbufXcore => "dpdk_mbuf_xcore",
            }
        }
        fn is_dpdk_mbuf(self) -> bool {
            matches!(
                self,
                Self::DpdkMbufFifo | Self::DpdkMbufLifo | Self::DpdkMbufXcore
            )
        }
        fn dpdk_cache_size(self) -> u32 {
            match self {
                Self::DpdkMbufLifo | Self::DpdkMbufXcore => 256,
                _ => 0,
            }
        }
    }

    const XCORE_RING_LEN: usize = 4096;
    const XCORE_RING_MASK: usize = XCORE_RING_LEN - 1;

    #[repr(align(128))]
    struct AlignedAtomicUsize(AtomicUsize);

    /// Lock-free SPSC handoff ring transferring completed `Mbuf`s from EAL lcore 40
    /// (producer/TX) to EAL lcore 42 (cross-core `rte_pktmbuf_free` with its own cache=256).
    struct XcoreFreeRing<'e> {
        slots: Vec<UnsafeCell<Option<Mbuf<'e>>>>,
        prod: AlignedAtomicUsize,
        cons: AlignedAtomicUsize,
        stop: AtomicBool,
    }
    unsafe impl Sync for XcoreFreeRing<'_> {}

    impl<'e> XcoreFreeRing<'e> {
        fn new() -> Self {
            Self {
                slots: (0..XCORE_RING_LEN).map(|_| UnsafeCell::new(None)).collect(),
                prod: AlignedAtomicUsize(AtomicUsize::new(0)),
                cons: AlignedAtomicUsize(AtomicUsize::new(0)),
                stop: AtomicBool::new(false),
            }
        }

        #[inline(always)]
        fn push(&self, m: Mbuf<'e>) {
            let p = self.prod.0.load(Ordering::Relaxed);
            while p.wrapping_sub(self.cons.0.load(Ordering::Acquire)) >= XCORE_RING_LEN {
                std::hint::spin_loop();
            }
            unsafe {
                *self.slots[p & XCORE_RING_MASK].get() = Some(m);
            }
            self.prod.0.store(p.wrapping_add(1), Ordering::Release);
        }

        fn signal_stop(&self) {
            self.stop.store(true, Ordering::Release);
        }

        fn drain_worker(&self) {
            let mut c = self.cons.0.load(Ordering::Relaxed);
            loop {
                let p = self.prod.0.load(Ordering::Acquire);
                if c == p {
                    if self.stop.load(Ordering::Acquire) {
                        if c == self.prod.0.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    std::hint::spin_loop();
                    continue;
                }
                while c != p {
                    let m = unsafe { (*self.slots[c & XCORE_RING_MASK].get()).take() };
                    drop(m); // real rte_pktmbuf_free on EAL lcore 42 (cache_size = 256)
                    c = c.wrapping_add(1);
                }
                self.cons.0.store(c, Ordering::Release);
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum TxOrder {
        Seq,
        Rand,
    }

    impl TxOrder {
        fn as_str(self) -> &'static str {
            match self {
                Self::Seq => "seq",
                Self::Rand => "rand",
            }
        }
    }

    /// Zero-memory 4-round Feistel bijection over `0..n` (cycle-walking).
    /// Models a fragmented multi-core slab/mempool without periodic stride resonance
    /// or extra cache-polluting lookup tables.
    #[inline(always)]
    fn feistel_bijection(x: usize, n: usize, hr: u32, ml: usize, mr: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        let mut v = x;
        loop {
            let mut l = (v >> hr) & ml;
            let mut r = v & mr;
            l ^= (((r.wrapping_mul(0x9e37_79b1)) ^ (r >> 5) ^ 0x517c_c1b7)
                .wrapping_mul(0x85eb_ca6b))
                & ml;
            r ^= (((l.wrapping_mul(0xc2b2_ae35)) ^ (l >> 5) ^ 0x27d4_eb2f)
                .wrapping_mul(0x9e37_79b1))
                & mr;
            l ^= (((r.wrapping_mul(0x85eb_ca6b)) ^ (r >> 4) ^ 0x1656_67b1)
                .wrapping_mul(0xc2b2_ae35))
                & ml;
            r ^= (((l.wrapping_mul(0x27d4_eb2f)) ^ (l >> 4) ^ 0x9e37_79b9)
                .wrapping_mul(0x85eb_ca6b))
                & mr;
            v = (l << hr) | r;
            if v < n {
                return v;
            }
        }
    }

    #[derive(Parser, Debug)]
    #[command(about = "MRV-329 natural L3 eviction benchmark (zero CLFLUSHOPT)")]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar4: String,
        #[arg(long, default_value_t = 4)]
        card_cores: usize,
        #[arg(long, default_value_t = 1.5)]
        duration_s: f64,
        #[arg(long, default_value_t = 0.6)]
        warmup_s: f64,
        #[arg(long, default_value_t = 16)]
        batch: usize,
        #[arg(long, default_value_t = 64)]
        window_per_core: u64,
        /// Optional tag stored in JSONL output (e.g. pool_sweep, size_co, size_solo, cal).
        #[arg(long, default_value = "default")]
        tag: String,
        /// Comma-separated path modes: app-solo, directpush, dma-ring.
        #[arg(long, value_delimiter = ',', value_enum, default_values_t = vec![PathMode::AppSolo, PathMode::Directpush, PathMode::DmaRing])]
        paths: Vec<PathMode>,
        /// Comma-separated App working-set sizes in MiB (0 disables App thread).
        #[arg(long, value_delimiter = ',', default_values_t = vec![40usize])]
        app_ws_mb: Vec<usize>,
        /// Number of parallel pointer-chase chains on the App core (1 = pure latency, 4 = MLP=4).
        #[arg(long, default_value_t = 1)]
        app_mlp: usize,
        /// Comma-separated TX buffer pool sizes in MiB (used for dma-ring).
        #[arg(long, value_delimiter = ',', default_values_t = vec![1usize, 8, 16, 24, 32, 48, 64, 96])]
        tx_pool_mb: Vec<usize>,
        /// Comma-separated packet sizes in bytes (64..=4096, multiple of 64).
        #[arg(long, value_delimiter = ',', default_values_t = vec![1024usize])]
        msg_bytes: Vec<usize>,
        /// Optional JSONL output path (appends).
        #[arg(long)]
        jsonl: Option<String>,
        /// TX buffer allocation order in dma_ring: seq (FIFO ring) or rand (fragmented slab).
        #[arg(long, value_enum, default_value_t = TxOrder::Seq)]
        tx_order: TxOrder,
        /// Send QUIT to card receiver on exit (default keeps card alive across invocations).
        #[arg(long, default_value_t = false)]
        quit_card: bool,
        /// Comma-separated delayed-free in-flight mbuf hold depths (models TCP retransmit/pacing queues).
        #[arg(long, value_delimiter = ',', default_values_t = vec![0usize])]
        mbuf_hold: Vec<usize>,
    }

    #[repr(align(128))]
    struct AlignedAtomicU64(AtomicU64);

    struct AppShared {
        buf_ptr: usize,
        ws_lines: AtomicUsize,
        mlp: AtomicUsize,
        active: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        ack_gen: AtomicU64,
        ops: AlignedAtomicU64,
        sink: AlignedAtomicU64,
    }

    /// Build a single Sattolo random cycle over `n_lines` 64-byte cachelines in `base`.
    /// Each cacheline `i` stores `next_byte_offset = next_line * 64` at byte offset 0.
    fn init_pointer_chase(base: *mut u8, n_lines: usize) {
        let mut perm: Vec<usize> = (0..n_lines).collect();
        let mut rng: u64 = 0x243f_6a88_85a3_08d3 ^ (n_lines as u64);
        let mut next_rand = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        // Sattolo's algorithm: produces a uniformly random single cycle of length `n_lines`.
        for i in (1..n_lines).rev() {
            let j = (next_rand() as usize) % i;
            perm.swap(i, j);
        }
        unsafe {
            for (i, &nxt) in perm.iter().enumerate() {
                let p = base.add(i * 64) as *mut usize;
                ptr::write(p, nxt * 64);
            }
        }
    }

    fn run_app_worker(sh: Arc<AppShared>) {
        rt::pin_current_thread_cpu(APP_CPU).expect("pin app thread to cpu41");
        let base = sh.buf_ptr as *const u8;
        let mut local_ops = 0u64;
        let mut last_gen = 0u64;
        let mut o0 = 0usize;
        let mut o1 = 0usize;
        let mut o2 = 0usize;
        let mut o3 = 0usize;

        while !sh.quit.load(Ordering::Relaxed) {
            let g = sh.epoch.load(Ordering::Acquire);
            if g != last_gen {
                last_gen = g;
                let n = sh.ws_lines.load(Ordering::Acquire);
                if n > 0 {
                    o0 = 0;
                    o1 = (n / 4) * 64;
                    o2 = (n / 2) * 64;
                    o3 = ((3 * n) / 4) * 64;
                }
                local_ops = 0;
                sh.ops.0.store(0, Ordering::Release);
                sh.ack_gen.store(g, Ordering::Release);
            }
            if !sh.active.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            let mlp = sh.mlp.load(Ordering::Relaxed);
            if mlp <= 1 {
                // Pure serial dependent pointer chase (1024 loads per batch, 8x unrolled).
                let mut off = o0;
                unsafe {
                    for _ in 0..128 {
                        off = *(base.add(off) as *const usize);
                        off = *(base.add(off) as *const usize);
                        off = *(base.add(off) as *const usize);
                        off = *(base.add(off) as *const usize);
                        off = *(base.add(off) as *const usize);
                        off = *(base.add(off) as *const usize);
                        off = *(base.add(off) as *const usize);
                        off = *(base.add(off) as *const usize);
                    }
                }
                o0 = off;
                local_ops += 1024;
                sh.ops.0.store(local_ops, Ordering::Relaxed);
            } else {
                // 4 parallel independent pointer chains (MLP = 4).
                let (mut a, mut b, mut c, mut d) = (o0, o1, o2, o3);
                unsafe {
                    for _ in 0..256 {
                        a = *(base.add(a) as *const usize);
                        b = *(base.add(b) as *const usize);
                        c = *(base.add(c) as *const usize);
                        d = *(base.add(d) as *const usize);
                    }
                }
                o0 = a;
                o1 = b;
                o2 = c;
                o3 = d;
                local_ops += 1024;
                sh.ops.0.store(local_ops, Ordering::Relaxed);
            }
        }
        sh.sink
            .0
            .store((o0 ^ o1 ^ o2 ^ o3) as u64, Ordering::Relaxed);
    }

    struct PmuSuite {
        // TX core (cpu40): 3 Fixed + 4 GP (100% non-multiplexed)
        tx_cyc: PerfCounter,
        tx_ins: PerfCounter,
        tx_ref: PerfCounter,
        tx_l3_load_miss: PerfCounter,
        tx_rfo_l3_miss: PerfCounter,
        tx_llc_load_miss: PerfCounter,
        tx_l2_rfo_miss: PerfCounter,
        // App core (cpu41): 3 Fixed + 3 GP (100% non-multiplexed)
        app_cyc: PerfCounter,
        app_ins: PerfCounter,
        app_ref: PerfCounter,
        app_l3_load_miss: PerfCounter,
        app_local_dram: PerfCounter,
        app_llc_load_miss: PerfCounter,
        // Socket-1 Uncore (cpu32)
        iio1_cpu_wr: PerfCounter,
        iio1_inb_wr: PerfCounter,
        iio1_inb_rd: PerfCounter,
        imc_rd: Vec<PerfCounter>,
        imc_wr: Vec<PerfCounter>,
        cha_ia_miss: Vec<PerfCounter>,
        cha_io_miss: Vec<PerfCounter>,
    }

    struct PmuSnap {
        tx_cyc: PerfSample,
        tx_ins: PerfSample,
        tx_ref: PerfSample,
        tx_l3_load_miss: PerfSample,
        tx_rfo_l3_miss: PerfSample,
        tx_llc_load_miss: PerfSample,
        tx_l2_rfo_miss: PerfSample,
        app_cyc: PerfSample,
        app_ins: PerfSample,
        app_ref: PerfSample,
        app_l3_load_miss: PerfSample,
        app_local_dram: PerfSample,
        app_llc_load_miss: PerfSample,
        iio1_cpu_wr: PerfSample,
        iio1_inb_wr: PerfSample,
        iio1_inb_rd: PerfSample,
        imc_rd: Vec<PerfSample>,
        imc_wr: Vec<PerfSample>,
        cha_ia_miss: Vec<PerfSample>,
        cha_io_miss: Vec<PerfSample>,
    }

    impl PmuSuite {
        fn open() -> Result<Self, Box<dyn Error>> {
            let tx = TX_CPU as i32;
            let app = APP_CPU as i32;
            let unc = SOCKET1_UNCORE_CPU;

            let tx_cyc =
                PerfCounter::open_cpu_raw(spr::PERF_TYPE_HARDWARE, spr::HW_CPU_CYCLES, 0, tx)?;
            let tx_ins =
                PerfCounter::open_cpu_raw(spr::PERF_TYPE_HARDWARE, spr::HW_INSTRUCTIONS, 0, tx)?;
            let tx_ref =
                PerfCounter::open_cpu_raw(spr::PERF_TYPE_HARDWARE, spr::HW_REF_CPU_CYCLES, 0, tx)?;
            let tx_l3_load_miss = PerfCounter::open_cpu_raw(
                spr::PERF_TYPE_RAW,
                spr::MEM_LOAD_RETIRED_L3_MISS,
                0,
                tx,
            )?;
            let tx_rfo_l3_miss = PerfCounter::open_cpu_raw(
                spr::PERF_TYPE_RAW,
                spr::OCR_EVENT_0,
                spr::OCR_DEMAND_RFO_L3_MISS_CFG1,
                tx,
            )?;
            let tx_llc_load_miss = PerfCounter::open_cpu_raw(
                spr::PERF_TYPE_HW_CACHE,
                spr::HW_CACHE_LLC_LOAD_MISSES,
                0,
                tx,
            )?;
            let tx_l2_rfo_miss =
                PerfCounter::open_cpu_raw(spr::PERF_TYPE_RAW, spr::L2_RQSTS_RFO_MISS, 0, tx)?;

            let app_cyc =
                PerfCounter::open_cpu_raw(spr::PERF_TYPE_HARDWARE, spr::HW_CPU_CYCLES, 0, app)?;
            let app_ins =
                PerfCounter::open_cpu_raw(spr::PERF_TYPE_HARDWARE, spr::HW_INSTRUCTIONS, 0, app)?;
            let app_ref =
                PerfCounter::open_cpu_raw(spr::PERF_TYPE_HARDWARE, spr::HW_REF_CPU_CYCLES, 0, app)?;
            let app_l3_load_miss = PerfCounter::open_cpu_raw(
                spr::PERF_TYPE_RAW,
                spr::MEM_LOAD_RETIRED_L3_MISS,
                0,
                app,
            )?;
            let app_local_dram = PerfCounter::open_cpu_raw(
                spr::PERF_TYPE_RAW,
                spr::MEM_LOAD_L3_MISS_RETIRED_LOCAL_DRAM,
                0,
                app,
            )?;
            let app_llc_load_miss = PerfCounter::open_cpu_raw(
                spr::PERF_TYPE_HW_CACHE,
                spr::HW_CACHE_LLC_LOAD_MISSES,
                0,
                app,
            )?;

            let iio1_t = read_pmu_type("uncore_iio_1")?;
            let iio1_cpu_wr = PerfCounter::open_cpu_raw(iio1_t, spr::IIO_TXN_CPU_WR, 0, unc)?;
            let iio1_inb_wr = PerfCounter::open_cpu_raw(iio1_t, spr::IIO_DATA_INB_WR, 0, unc)?;
            let iio1_inb_rd = PerfCounter::open_cpu_raw(iio1_t, spr::IIO_DATA_INB_RD, 0, unc)?;

            let mut imc_rd = Vec::with_capacity(NUM_IMC);
            let mut imc_wr = Vec::with_capacity(NUM_IMC);
            for i in 0..NUM_IMC {
                let t = read_pmu_type(&format!("uncore_imc_{i}"))?;
                imc_rd.push(PerfCounter::open_cpu_raw(t, spr::IMC_CAS_RD, 0, unc)?);
                imc_wr.push(PerfCounter::open_cpu_raw(t, spr::IMC_CAS_WR, 0, unc)?);
            }

            let mut cha_ia_miss = Vec::with_capacity(NUM_CHA);
            let mut cha_io_miss = Vec::with_capacity(NUM_CHA);
            for i in 0..NUM_CHA {
                let t = read_pmu_type(&format!("uncore_cha_{i}"))?;
                cha_ia_miss.push(PerfCounter::open_cpu_raw(
                    t,
                    spr::CHA_TOR_INSERTS_IA_MISS,
                    0,
                    unc,
                )?);
                cha_io_miss.push(PerfCounter::open_cpu_raw(
                    t,
                    spr::CHA_TOR_INSERTS_IO_MISS,
                    0,
                    unc,
                )?);
            }

            Ok(Self {
                tx_cyc,
                tx_ins,
                tx_ref,
                tx_l3_load_miss,
                tx_rfo_l3_miss,
                tx_llc_load_miss,
                tx_l2_rfo_miss,
                app_cyc,
                app_ins,
                app_ref,
                app_l3_load_miss,
                app_local_dram,
                app_llc_load_miss,
                iio1_cpu_wr,
                iio1_inb_wr,
                iio1_inb_rd,
                imc_rd,
                imc_wr,
                cha_ia_miss,
                cha_io_miss,
            })
        }

        fn snap(&self) -> Result<PmuSnap, Box<dyn Error>> {
            Ok(PmuSnap {
                tx_cyc: self.tx_cyc.read()?,
                tx_ins: self.tx_ins.read()?,
                tx_ref: self.tx_ref.read()?,
                tx_l3_load_miss: self.tx_l3_load_miss.read()?,
                tx_rfo_l3_miss: self.tx_rfo_l3_miss.read()?,
                tx_llc_load_miss: self.tx_llc_load_miss.read()?,
                tx_l2_rfo_miss: self.tx_l2_rfo_miss.read()?,
                app_cyc: self.app_cyc.read()?,
                app_ins: self.app_ins.read()?,
                app_ref: self.app_ref.read()?,
                app_l3_load_miss: self.app_l3_load_miss.read()?,
                app_local_dram: self.app_local_dram.read()?,
                app_llc_load_miss: self.app_llc_load_miss.read()?,
                iio1_cpu_wr: self.iio1_cpu_wr.read()?,
                iio1_inb_wr: self.iio1_inb_wr.read()?,
                iio1_inb_rd: self.iio1_inb_rd.read()?,
                imc_rd: self
                    .imc_rd
                    .iter()
                    .map(|c| c.read())
                    .collect::<Result<Vec<_>, _>>()?,
                imc_wr: self
                    .imc_wr
                    .iter()
                    .map(|c| c.read())
                    .collect::<Result<Vec<_>, _>>()?,
                cha_ia_miss: self
                    .cha_ia_miss
                    .iter()
                    .map(|c| c.read())
                    .collect::<Result<Vec<_>, _>>()?,
                cha_io_miss: self
                    .cha_io_miss
                    .iter()
                    .map(|c| c.read())
                    .collect::<Result<Vec<_>, _>>()?,
            })
        }
    }

    fn track_ratio(min_ratio: &mut f64, d: PerfDelta) -> u64 {
        let r = d.running_ratio();
        if r < *min_ratio {
            *min_ratio = r;
        }
        d.value
    }

    fn ctrl_cmd(
        stream: &mut TcpStream,
        reader: &mut BufReader<TcpStream>,
        cmd: &str,
    ) -> Result<String, Box<dyn Error>> {
        writeln!(stream, "{cmd}")?;
        stream.flush()?;
        let mut resp = String::new();
        reader.read_line(&mut resp)?;
        Ok(resp.trim().to_string())
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        if !has_movdir64b() {
            return Err("CPU does not support MOVDIR64B".into());
        }
        let nb_cores = args.card_cores.clamp(1, MAX_CARD_CORES);
        for &mb in &args.app_ws_mb {
            if mb > MAX_APP_WS_MB {
                return Err(format!("app_ws_mb={mb} exceeds max {MAX_APP_WS_MB}").into());
            }
        }
        for &mb in &args.tx_pool_mb {
            if mb == 0 || mb > MAX_TX_POOL_MB {
                return Err(format!("tx_pool_mb={mb} must be in 1..={MAX_TX_POOL_MB}").into());
            }
        }
        for &sz in &args.msg_bytes {
            if sz < 64 || sz > 4096 || sz % 64 != 0 {
                return Err(format!("msg_bytes={sz} must be 64..=4096 and multiple of 64").into());
            }
        }

        // Pin main/TX thread to Socket 1 cpu40
        rt::pin_current_thread_cpu(TX_CPU)?;

        let need_xcore = args.paths.contains(&PathMode::DpdkMbufXcore);
        let lcore_arg = if need_xcore { "40,42" } else { "40" };
        let (eal, _) = Eal::init(
            [
                "mrv329_host",
                "-l",
                lcore_arg,
                "--main-lcore",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,2560",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv329",
            ]
            .map(String::from),
        )?;

        // Contiguous 2 MiB-hugepage DMA memzone on Socket 1 for credits + L1 staging + TX pool
        let tx_mz = Memzone::reserve_contiguous(&eal, "mrv329_tx_mz", TX_MZ_BYTES, 1, 2 << 20)?;
        let tx_mz_va = tx_mz.as_ptr();
        let tx_mz_iova = tx_mz.iova();
        unsafe { ptr::write_bytes(tx_mz_va, 0, TX_MZ_BYTES) };

        // Contiguous 2 MiB-hugepage memzone on Socket 1 for the co-running App pointer-chase array
        let app_mz = Memzone::reserve_contiguous(&eal, "mrv329_app_mz", APP_MZ_BYTES, 1, 2 << 20)?;
        let app_mz_va = app_mz.as_ptr();
        unsafe { ptr::write_bytes(app_mz_va, 0, APP_MZ_BYTES) };

        let _ = rt::lock_all_memory();

        // Only connect to card if at least one TX path is requested
        let need_card = args.paths.iter().any(|&p| p != PathMode::AppSolo);
        let mut lease_opt = None;
        let mut ctrl_opt: Option<(TcpStream, BufReader<TcpStream>)> = None;
        if need_card {
            let lease_addr = format!("{}:7526", args.card);
            let lease = Lease::acquire(&lease_addr)?;
            lease_opt = Some(lease);
            let ctrl = TcpStream::connect((args.card.as_str(), CTRL_PORT))?;
            let ctrl_rd = BufReader::new(ctrl.try_clone()?);
            ctrl_opt = Some((ctrl, ctrl_rd));
        }
        let slot_opt = match lease_opt.as_ref() {
            Some(l) => Some(l.map_slot(&args.bar4)?),
            None => None,
        };
        let bar4_base = slot_opt.as_ref().map(|s| s.as_ptr());

        let pmu = PmuSuite::open()?;
        let _ = pmu.snap()?;
        let tsc_hz = eal.tsc_hz() as f64;
        let ref_ghz = tsc_hz / 1e9;

        // Spawn co-running App worker on Socket 1 cpu41
        let app_sh = Arc::new(AppShared {
            buf_ptr: app_mz_va as usize,
            ws_lines: AtomicUsize::new(0),
            mlp: AtomicUsize::new(args.app_mlp.max(1)),
            active: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            ack_gen: AtomicU64::new(0),
            ops: AlignedAtomicU64(AtomicU64::new(0)),
            sink: AlignedAtomicU64(AtomicU64::new(0)),
        });
        let app_handle = {
            let sh = app_sh.clone();
            thread::Builder::new()
                .name("mrv329_app".into())
                .spawn(move || run_app_worker(sh))?
        };

        // Pre-warm cpu41 frequency (schedutil -> 3.90 GHz) if any app_ws_mb > 0
        let mut last_built_app_mb: usize = usize::MAX;
        if let Some(&first_nonzero) = args.app_ws_mb.iter().find(|&&m| m > 0) {
            let n_lines = (first_nonzero << 20) / 64;
            init_pointer_chase(app_mz_va, n_lines);
            last_built_app_mb = first_nonzero;
            app_sh.ws_lines.store(n_lines, Ordering::Release);
            let g = app_sh.epoch.fetch_add(1, Ordering::AcqRel) + 1;
            while app_sh.ack_gen.load(Ordering::Acquire) < g {
                std::hint::spin_loop();
            }
            app_sh.active.store(true, Ordering::Release);
            thread::sleep(Duration::from_millis(2000));
            app_sh.active.store(false, Ordering::Release);
        }

        let mut jsonl_file = match &args.jsonl {
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ),
            None => None,
        };

        let mut gen_counter = app_sh.epoch.load(Ordering::Relaxed);

        for &app_mb in &args.app_ws_mb {
            // Configure or park the co-running App worker for this working-set size
            app_sh.active.store(false, Ordering::Release);
            thread::sleep(Duration::from_millis(5));
            if app_mb > 0 && app_mb != last_built_app_mb {
                let n_lines = (app_mb << 20) / 64;
                init_pointer_chase(app_mz_va, n_lines);
                last_built_app_mb = app_mb;
            }
            app_sh
                .ws_lines
                .store((app_mb << 20) / 64, Ordering::Release);

            for &msg_bytes in &args.msg_bytes {
                let lines_per_pkt = msg_bytes / 64;

                for &path in &args.paths {
                    // Skip meaningless combinations (app-solo with app_ws=0)
                    if path == PathMode::AppSolo && app_mb == 0 {
                        continue;
                    }
                    // For app_solo and directpush, tx_pool_mb is 0 (no host TX buffer pool)
                    let pools: Vec<usize> = match path {
                        PathMode::DmaRing
                        | PathMode::DpdkMbufFifo
                        | PathMode::DpdkMbufLifo
                        | PathMode::DpdkMbufXcore => args.tx_pool_mb.clone(),
                        PathMode::AppSolo | PathMode::Directpush => vec![0usize],
                    };
                    let holds: Vec<usize> = if path.is_dpdk_mbuf() {
                        args.mbuf_hold.clone()
                    } else {
                        vec![0usize]
                    };

                    for pool_mb in pools {
                        for &mbuf_hold in &holds {
                        // Reset App thread state for this run
                        app_sh.active.store(false, Ordering::Release);
                        thread::sleep(Duration::from_millis(3));
                        gen_counter += 1;
                        app_sh.epoch.store(gen_counter, Ordering::Release);
                        while app_sh.ack_gen.load(Ordering::Acquire) < gen_counter {
                            std::hint::spin_loop();
                        }

                        // Pre-touch TX buffers when running TX paths
                        let dp_stage_va = unsafe { tx_mz_va.add(DP_STAGE_OFFSET) };
                        let pool_va = unsafe { tx_mz_va.add(TX_POOL_OFFSET) };
                        let pool_iova = tx_mz_iova + TX_POOL_OFFSET as u64;
                        let pool_bytes = pool_mb << 20;
                        let num_pool_bufs = if pool_bytes > 0 {
                            (pool_bytes / msg_bytes).max(1)
                        } else {
                            1
                        };
                        let per_core_bufs = (num_pool_bufs / nb_cores).max(1);

                        let is_mbuf = path.is_dpdk_mbuf();
                        let dpdk_cache_size = path.dpdk_cache_size();
                        let data_room_size: u16 =
                            ((128 + msg_bytes) as u16).max(Mempool::default_data_room());
                        let touched_per_mbuf = 128 + msg_bytes;
                        let dpdk_n_mbufs: u32 = if is_mbuf {
                            ((pool_bytes / touched_per_mbuf) as u32)
                                .max((mbuf_hold as u32).saturating_add(2048))
                                .max(1024)
                        } else {
                            0
                        };
                        let mbuf_pool: Option<Mempool<'_>> = if is_mbuf {
                            let mp_name = format!("mrv329_mp_{gen_counter}");
                            let mp = Mempool::new_with_cache(
                                &eal,
                                &mp_name,
                                dpdk_n_mbufs,
                                dpdk_cache_size,
                                data_room_size,
                                1,
                            )?;
                            Some(mp)
                        } else {
                            None
                        };
                        let mut inflight_mbufs: Vec<Vec<Option<Mbuf<'_>>>> = if is_mbuf {
                            (0..nb_cores)
                                .map(|_| (0..SLOTS_PER_CORE).map(|_| None).collect())
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let mut hold_q: VecDeque<Mbuf<'_>> =
                            VecDeque::with_capacity(mbuf_hold.saturating_add(16));
                        let is_xcore = path == PathMode::DpdkMbufXcore;
                        if path != PathMode::AppSolo {
                            unsafe {
                                ptr::write_bytes(
                                    tx_mz_va.add(CREDIT_RING_OFFSET),
                                    0,
                                    nb_cores * CREDIT_STRIDE,
                                );
                            }
                            if path == PathMode::DmaRing {
                                // Pre-touch pool pages once so minor_pf == 0 during measurement.
                                for i in 0..(pool_bytes / 64) {
                                    unsafe {
                                        ptr::write_volatile(
                                            pool_va.add(i * 64) as *mut u64,
                                            (i as u64) ^ 0x55aa,
                                        );
                                    }
                                }
                            } else if path == PathMode::Directpush {
                                unsafe {
                                    ptr::write_bytes(dp_stage_va, 0, msg_bytes);
                                }
                            }
                            let (ctrl, ctrl_rd) = ctrl_opt.as_mut().unwrap();
                            let resp = ctrl_cmd(
                                ctrl,
                                ctrl_rd,
                                &format!("START {tx_mz_iova:#x} {msg_bytes}"),
                            )?;
                            if resp != "OK" {
                                return Err(format!("card START failed: {resp}").into());
                            }
                        }

                        // Start co-running App worker (if enabled)
                        if app_mb > 0 {
                            app_sh.active.store(true, Ordering::Release);
                        }

                        let warmup_dur = Duration::from_secs_f64(args.warmup_s);
                        let meas_dur = Duration::from_secs_f64(args.duration_s);
                        let t_begin = Instant::now();

                        let mut total_sent = 0u64;
                        let mut meas_pkts_snap = 0u64;
                        let app_ops_start;
                        let app_ops_end;
                        let pmu_start;
                        let pmu_end_opt;
                        let pf_start;
                        let pf_end;
                        let elapsed_s;
                        let mut lat_ns = vec![0.0f64; 65536];
                        lat_ns.clear();

                        if path == PathMode::AppSolo {
                            // Uncontended App baseline: cpu40 sleeps so it causes zero LLC/IMC activity.
                            thread::sleep(warmup_dur);
                            pmu_start = Some(pmu.snap()?);
                            app_ops_start = app_sh.ops.0.load(Ordering::Relaxed);
                            pf_start = rt::PageFaults::snapshot()?;
                            let meas_start = Instant::now();
                            thread::sleep(meas_dur);
                            pmu_end_opt = Some(pmu.snap()?);
                            app_ops_end = app_sh.ops.0.load(Ordering::Relaxed);
                            pf_end = rt::PageFaults::snapshot()?;
                            elapsed_s = meas_start.elapsed().as_secs_f64();
                        } else {
                            let bar4 = bar4_base.unwrap();
                            let xcore_ring = if is_xcore {
                                Some(XcoreFreeRing::new())
                            } else {
                                None
                            };
                            let bar4_addr = bar4 as usize;
                            let tx_mz_addr = tx_mz_va as usize;
                            let dp_stage_addr = dp_stage_va as usize;
                            let pool_addr = pool_va as usize;
                            let xcore_ring_ref = xcore_ring.as_ref();
                            let mbuf_pool_ref = mbuf_pool.as_ref();
                            let mut run_tx = || -> Result<
                                (
                                    Option<PmuSnap>,
                                    Option<PmuSnap>,
                                    u64,
                                    u64,
                                    rt::PageFaults,
                                    rt::PageFaults,
                                    f64,
                                    u64,
                                    u64,
                                    Vec<f64>,
                                ),
                                String,
                            > {
                            let bar4 = bar4_addr as *mut u8;
                            let tx_mz_va = tx_mz_addr as *mut u8;
                            let dp_stage_va = dp_stage_addr as *mut u8;
                            let pool_va = pool_addr as *mut u8;
                            let mut next_seq = [1u64; MAX_CARD_CORES];
                            let mut done_seq = [0u64; MAX_CARD_CORES];
                            let mut reclaimed_seq = [0u64; MAX_CARD_CORES];
                            let mut batch_cnt = 0usize;
                            let mut pmu_start: Option<PmuSnap> = None;
                            let pmu_end_opt;
                            let mut app_ops_start = 0u64;
                            let app_ops_end;
                            let mut pf_start = rt::PageFaults::default();
                            let pf_end;
                            let mut meas_start = Instant::now();
                            let elapsed_s;
                            let mut total_sent = 0u64;
                            let mut warmup_sent = 0u64;
                            let meas_pkts_snap;
                            let mut lat_ns = std::mem::take(&mut lat_ns);
                            let eff_win = if path == PathMode::Directpush || is_mbuf {
                                args.window_per_core
                            } else {
                                args.window_per_core.min(per_core_bufs as u64)
                            };
                            let bits = if per_core_bufs > 1 {
                                usize::BITS - (per_core_bufs - 1).leading_zeros()
                            } else {
                                1
                            };
                            let f_hr = bits / 2;
                            let f_hl = bits - f_hr;
                            let f_mr = (1usize << f_hr) - 1;
                            let f_ml = (1usize << f_hl) - 1;

                            loop {
                                let now = Instant::now();
                                if pmu_start.is_none() && now.duration_since(t_begin) >= warmup_dur
                                {
                                    pmu_start = Some(pmu.snap().map_err(|e| e.to_string())?);
                                    app_ops_start = app_sh.ops.0.load(Ordering::Relaxed);
                                    pf_start = rt::PageFaults::snapshot().map_err(|e| e.to_string())?;
                                    meas_start = now;
                                    warmup_sent = total_sent;
                                    lat_ns.clear();
                                }
                                if pmu_start.is_some()
                                    && now.duration_since(meas_start) >= meas_dur
                                {
                                    // Snapshot steady-state PMU & ops BEFORE stopping TX or App!
                                    pmu_end_opt = Some(pmu.snap().map_err(|e| e.to_string())?);
                                    app_ops_end = app_sh.ops.0.load(Ordering::Relaxed);
                                    pf_end = rt::PageFaults::snapshot().map_err(|e| e.to_string())?;
                                    elapsed_s = meas_start.elapsed().as_secs_f64();
                                    meas_pkts_snap = total_sent.saturating_sub(warmup_sent);
                                    break;
                                }

                                // Poll card credit lines
                                for c in 0..nb_cores {
                                    let cptr = unsafe {
                                        tx_mz_va.add(CREDIT_RING_OFFSET + c * CREDIT_STRIDE)
                                            as *const CreditLine
                                    };
                                    let d0 = unsafe { ptr::read_volatile(&(*cptr).done_seq) };
                                    let dt = unsafe { ptr::read_volatile(&(*cptr).tail_seq) };
                                    if d0 == dt && d0 > done_seq[c] {
                                        done_seq[c] = d0;
                                        if is_mbuf {
                                            while reclaimed_seq[c] < done_seq[c] {
                                                reclaimed_seq[c] += 1;
                                                let rslot =
                                                    ((reclaimed_seq[c] - 1) as usize) & SLOT_MASK;
                                                if let Some(m) = inflight_mbufs[c][rslot].take() {
                                                    if let Some(xr) = xcore_ring_ref {
                                                        xr.push(m);
                                                    } else if mbuf_hold > 0 {
                                                        hold_q.push_back(m);
                                                        if hold_q.len() > mbuf_hold {
                                                            drop(hold_q.pop_front());
                                                        }
                                                    } else {
                                                        drop(m);
                                                    }
                                                }
                                            }
                                        }
                                        if pmu_start.is_some() && lat_ns.len() < 65536 {
                                            let t0 =
                                                unsafe { ptr::read_volatile(&(*cptr).last_tsc) };
                                            if t0 > 0 {
                                                let t1 = rdtsc_after_loads();
                                                lat_ns.push(
                                                    (t1.saturating_sub(t0) as f64) * 1e9 / tsc_hz,
                                                );
                                            }
                                        }
                                    }
                                }

                                // Send to any card core with available credit window
                                for c in 0..nb_cores {
                                    let inflight = next_seq[c] - 1 - done_seq[c];
                                    if inflight >= eff_win {
                                        continue;
                                    }
                                    let seq = next_seq[c];
                                    let tag = payload_tag(seq, msg_bytes as u64);
                                    let mut alloc_mbuf: Option<Mbuf<'_>> = None;
                                    let (buf_va, buf_iova) = if path == PathMode::Directpush {
                                        // DirectPush uses a single 4 KiB L1-hot staging buffer (zero L3 TX pool)
                                        (dp_stage_va, 0u64)
                                    } else if let Some(mp) = mbuf_pool_ref {
                                        // Real DPDK rte_pktmbuf_alloc from Socket-1 rte_mempool
                                        let mut m = mp
                                            .alloc()
                                            .ok_or_else(|| "DPDK rte_pktmbuf_alloc exhausted".to_string())?;
                                        m.set_len(msg_bytes as u16);
                                        let va = m.data_mut_ptr();
                                        let iova = m.iova();
                                        alloc_mbuf = Some(m);
                                        (va, iova)
                                    } else {
                                        let raw_slot = ((seq - 1) as usize) % per_core_bufs;
                                        let slot_in_core = if args.tx_order == TxOrder::Rand {
                                            feistel_bijection(raw_slot, per_core_bufs, f_hr, f_ml, f_mr)
                                        } else {
                                            raw_slot
                                        };
                                        let buf_idx = c * per_core_bufs + slot_in_core;
                                        let buf_off = buf_idx * msg_bytes;
                                        (
                                            unsafe { pool_va.add(buf_off) },
                                            pool_iova + buf_off as u64,
                                        )
                                    };

                                    // 1. Produce identical packet payload into target buffer
                                    unsafe {
                                        for l in 0..lines_per_pkt {
                                            let lp = buf_va.add(l * 64) as *mut u64;
                                            ptr::write(lp, tag ^ (l as u64));
                                            ptr::write(lp.add(7), seq);
                                        }
                                        ptr::write(buf_va as *mut u64, tag);
                                        ptr::write(buf_va.add(msg_bytes - 64) as *mut u64, tag);
                                        ptr::write(buf_va.add(msg_bytes - 8) as *mut u64, seq);
                                    }

                                    let slot_idx = ((seq - 1) as usize) & SLOT_MASK;
                                    let bar4_slot = unsafe {
                                        bar4.add(c * CORE_RING_BYTES + slot_idx * MAX_SLOT_STRIDE)
                                    };
                                    let tsc = rdtsc();

                                    match path {
                                        PathMode::Directpush => {
                                            unsafe {
                                                for l in 1..lines_per_pkt {
                                                    let src_line =
                                                        &*(buf_va.add(l * 64) as *const Line64);
                                                    movdir64b(bar4_slot.add(l * 64), src_line);
                                                }
                                                let hdr = ReqLine {
                                                    seq,
                                                    tsc,
                                                    op: OP_DIRECTPUSH,
                                                    msg_bytes: msg_bytes as u64,
                                                    host_iova: 0,
                                                    tag,
                                                    aux: 0,
                                                    tail_seq: seq,
                                                };
                                                movdir64b(bar4_slot, &hdr);
                                            }
                                            batch_cnt += 1;
                                            if batch_cnt >= args.batch {
                                                sfence();
                                                batch_cnt = 0;
                                            }
                                        }
                                        PathMode::DmaRing
                                        | PathMode::DpdkMbufFifo
                                        | PathMode::DpdkMbufLifo
                                        | PathMode::DpdkMbufXcore => {
                                            // ZERO CLFLUSHOPT! Standard coherent descriptor ring:
                                            // SFENCE ensures payload stores are globally visible before doorbell.
                                            sfence();
                                            let hdr = ReqLine {
                                                seq,
                                                tsc,
                                                op: OP_DMA_RING,
                                                msg_bytes: msg_bytes as u64,
                                                host_iova: buf_iova,
                                                tag,
                                                aux: 0,
                                                tail_seq: seq,
                                            };
                                            unsafe {
                                                movdir64b(bar4_slot, &hdr);
                                            }
                                            if let Some(m) = alloc_mbuf {
                                                inflight_mbufs[c][slot_idx] = Some(m);
                                            }
                                            batch_cnt += 1;
                                            if batch_cnt >= args.batch {
                                                sfence();
                                                batch_cnt = 0;
                                            }
                                        }
                                        PathMode::AppSolo => unreachable!(),
                                    }
                                    next_seq[c] += 1;
                                    total_sent += 1;
                                }
                            }
                            sfence();

                            // Drain remaining in-flight packets so we can verify lost == 0, corrupt == 0
                            let drain_start = Instant::now();
                            while drain_start.elapsed() < Duration::from_millis(500) {
                                let mut all_done = true;
                                for c in 0..nb_cores {
                                    let cptr = unsafe {
                                        tx_mz_va.add(CREDIT_RING_OFFSET + c * CREDIT_STRIDE)
                                            as *const CreditLine
                                    };
                                    let d0 = unsafe { ptr::read_volatile(&(*cptr).done_seq) };
                                    let dt = unsafe { ptr::read_volatile(&(*cptr).tail_seq) };
                                    if d0 == dt && d0 > done_seq[c] {
                                        done_seq[c] = d0;
                                        if is_mbuf {
                                            while reclaimed_seq[c] < done_seq[c] {
                                                reclaimed_seq[c] += 1;
                                                let rslot =
                                                    ((reclaimed_seq[c] - 1) as usize) & SLOT_MASK;
                                                if let Some(m) = inflight_mbufs[c][rslot].take() {
                                                    if let Some(xr) = xcore_ring_ref {
                                                        xr.push(m);
                                                    } else {
                                                        drop(m);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if done_seq[c] < next_seq[c] - 1 {
                                        all_done = false;
                                    }
                                }
                                if all_done {
                                    break;
                                }
                                std::hint::spin_loop();
                            }
                            // Free any remaining held or in-flight mbufs before stopping xcore worker
                            hold_q.clear();
                            for core_slots in &mut inflight_mbufs {
                                for slot in core_slots.iter_mut() {
                                    if let Some(m) = slot.take() {
                                        if let Some(xr) = xcore_ring_ref {
                                            xr.push(m);
                                        } else {
                                            drop(m);
                                        }
                                    }
                                }
                            }
                            if let Some(xr) = xcore_ring_ref {
                                xr.signal_stop();
                            }
                            Ok((
                                pmu_start,
                                pmu_end_opt,
                                app_ops_start,
                                app_ops_end,
                                pf_start,
                                pf_end,
                                elapsed_s,
                                meas_pkts_snap,
                                total_sent,
                                lat_ns,
                            ))
                            };

                            let res = if is_xcore {
                                let tx_fn = Mutex::new(Some(run_tx));
                                let xr = xcore_ring.as_ref().unwrap();
                                let mut outs = eal.on_each_lcore(vec![0u8, 1u8], |idx, _| {
                                    if idx == 0 {
                                        let mut f = tx_fn.lock().unwrap().take().unwrap();
                                        Some(f())
                                    } else {
                                        xr.drain_worker();
                                        None
                                    }
                                });
                                outs.remove(0).unwrap()?
                            } else {
                                run_tx()?
                            };
                            pmu_start = res.0;
                            pmu_end_opt = res.1;
                            app_ops_start = res.2;
                            app_ops_end = res.3;
                            pf_start = res.4;
                            pf_end = res.5;
                            elapsed_s = res.6;
                            meas_pkts_snap = res.7;
                            total_sent = res.8;
                            lat_ns = res.9;
                        }

                        if let Some(mp) = &mbuf_pool {
                            let leaked = mp.in_use_count();
                            if leaked != 0 {
                                return Err(format!("DPDK mbuf leak detected: {leaked}").into());
                            }
                        }
                        drop(mbuf_pool);
                        app_sh.active.store(false, Ordering::Release);

                        // Query card integrity counters if TX ran
                        let (lost, card_corrupt, card_tears) = if path != PathMode::AppSolo {
                            let (ctrl, ctrl_rd) = ctrl_opt.as_mut().unwrap();
                            let stop_resp = ctrl_cmd(ctrl, ctrl_rd, "STOP")?;
                            let sp: Vec<&str> = stop_resp.split_whitespace().collect();
                            let card_taken: u64 =
                                sp.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                            let card_corrupt: u64 =
                                sp.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                            let card_tears: u64 =
                                sp.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
                            (total_sent.saturating_sub(card_taken), card_corrupt, card_tears)
                        } else {
                            (0, 0, 0)
                        };

                        let p0 = pmu_start.as_ref().unwrap();
                        let p1 = pmu_end_opt.as_ref().unwrap();
                        let mut min_ratio = 1.0f64;

                        let tx_cyc = track_ratio(&mut min_ratio, p1.tx_cyc.delta_since(p0.tx_cyc));
                        let tx_ins = track_ratio(&mut min_ratio, p1.tx_ins.delta_since(p0.tx_ins));
                        let tx_ref = track_ratio(&mut min_ratio, p1.tx_ref.delta_since(p0.tx_ref));
                        let tx_l3_ld = track_ratio(
                            &mut min_ratio,
                            p1.tx_l3_load_miss.delta_since(p0.tx_l3_load_miss),
                        );
                        let tx_rfo_l3 = track_ratio(
                            &mut min_ratio,
                            p1.tx_rfo_l3_miss.delta_since(p0.tx_rfo_l3_miss),
                        );
                        let tx_llc_ld = track_ratio(
                            &mut min_ratio,
                            p1.tx_llc_load_miss.delta_since(p0.tx_llc_load_miss),
                        );
                        let tx_l2_rfo = track_ratio(
                            &mut min_ratio,
                            p1.tx_l2_rfo_miss.delta_since(p0.tx_l2_rfo_miss),
                        );

                        let app_cyc =
                            track_ratio(&mut min_ratio, p1.app_cyc.delta_since(p0.app_cyc));
                        let _app_ins =
                            track_ratio(&mut min_ratio, p1.app_ins.delta_since(p0.app_ins));
                        let app_ref =
                            track_ratio(&mut min_ratio, p1.app_ref.delta_since(p0.app_ref));
                        let app_l3_ld = track_ratio(
                            &mut min_ratio,
                            p1.app_l3_load_miss.delta_since(p0.app_l3_load_miss),
                        );
                        let app_dram = track_ratio(
                            &mut min_ratio,
                            p1.app_local_dram.delta_since(p0.app_local_dram),
                        );
                        let app_llc_ld = track_ratio(
                            &mut min_ratio,
                            p1.app_llc_load_miss.delta_since(p0.app_llc_load_miss),
                        );

                        let cpu_wr = track_ratio(
                            &mut min_ratio,
                            p1.iio1_cpu_wr.delta_since(p0.iio1_cpu_wr),
                        );
                        let inb_wr = track_ratio(
                            &mut min_ratio,
                            p1.iio1_inb_wr.delta_since(p0.iio1_inb_wr),
                        );
                        let inb_rd = track_ratio(
                            &mut min_ratio,
                            p1.iio1_inb_rd.delta_since(p0.iio1_inb_rd),
                        );

                        let imc_rd_cas: u64 = p1
                            .imc_rd
                            .iter()
                            .zip(p0.imc_rd.iter())
                            .map(|(a, b)| track_ratio(&mut min_ratio, a.delta_since(*b)))
                            .sum();
                        let imc_wr_cas: u64 = p1
                            .imc_wr
                            .iter()
                            .zip(p0.imc_wr.iter())
                            .map(|(a, b)| track_ratio(&mut min_ratio, a.delta_since(*b)))
                            .sum();
                        let cha_ia: u64 = p1
                            .cha_ia_miss
                            .iter()
                            .zip(p0.cha_ia_miss.iter())
                            .map(|(a, b)| track_ratio(&mut min_ratio, a.delta_since(*b)))
                            .sum();
                        let cha_io: u64 = p1
                            .cha_io_miss
                            .iter()
                            .zip(p0.cha_io_miss.iter())
                            .map(|(a, b)| track_ratio(&mut min_ratio, a.delta_since(*b)))
                            .sum();

                        let pf_d = pf_end.delta_since(pf_start);
                        let pkts = meas_pkts_snap;
                        let pkts_f = pkts as f64;
                        let app_ops = app_ops_end.saturating_sub(app_ops_start);
                        let app_ops_f = app_ops as f64;

                        let tx_mpps = pkts_f / elapsed_s / 1e6;
                        let tx_gbps = tx_mpps * (msg_bytes as f64) * 8.0 / 1000.0;
                        let tx_cyc_pkt = if pkts > 0 { tx_cyc as f64 / pkts_f } else { 0.0 };
                        let tx_ins_pkt = if pkts > 0 { tx_ins as f64 / pkts_f } else { 0.0 };
                        let tx_ghz = if tx_ref > 0 {
                            (tx_cyc as f64 / tx_ref as f64) * ref_ghz
                        } else {
                            0.0
                        };
                        let tx_rfo_l3_miss_pkt =
                            if pkts > 0 { tx_rfo_l3 as f64 / pkts_f } else { 0.0 };
                        let tx_l2_rfo_miss_pkt =
                            if pkts > 0 { tx_l2_rfo as f64 / pkts_f } else { 0.0 };
                        let tx_l3_load_miss_pkt =
                            if pkts > 0 { tx_l3_ld as f64 / pkts_f } else { 0.0 };
                        let tx_llc_load_miss_pkt =
                            if pkts > 0 { tx_llc_ld as f64 / pkts_f } else { 0.0 };

                        let app_mops = app_ops_f / elapsed_s / 1e6;
                        let app_lat_ns = if app_ops > 0 {
                            (elapsed_s * 1e9) / app_ops_f
                        } else {
                            0.0
                        };
                        let app_cyc_op = if app_ops > 0 {
                            app_cyc as f64 / app_ops_f
                        } else {
                            0.0
                        };
                        let app_ghz = if app_ref > 0 {
                            (app_cyc as f64 / app_ref as f64) * ref_ghz
                        } else {
                            0.0
                        };
                        let app_l3_miss_op = if app_ops > 0 {
                            app_l3_ld as f64 / app_ops_f
                        } else {
                            0.0
                        };
                        let app_local_dram_op = if app_ops > 0 {
                            app_dram as f64 / app_ops_f
                        } else {
                            0.0
                        };
                        let app_llc_miss_op = if app_ops > 0 {
                            app_llc_ld as f64 / app_ops_f
                        } else {
                            0.0
                        };

                        let dram_rd_gbps = (imc_rd_cas as f64) * 64.0 / elapsed_s / 1e9;
                        let dram_wr_gbps = (imc_wr_cas as f64) * 64.0 / elapsed_s / 1e9;
                        let dram_rd_b_pkt = if pkts > 0 {
                            (imc_rd_cas as f64) * 64.0 / pkts_f
                        } else {
                            0.0
                        };
                        let dram_wr_b_pkt = if pkts > 0 {
                            (imc_wr_cas as f64) * 64.0 / pkts_f
                        } else {
                            0.0
                        };

                        let cha_ia_miss_m_s = (cha_ia as f64) / elapsed_s / 1e6;
                        let cha_io_miss_m_s = (cha_io as f64) / elapsed_s / 1e6;
                        let cha_ia_miss_pkt =
                            if pkts > 0 { cha_ia as f64 / pkts_f } else { 0.0 };
                        let cha_io_miss_pkt =
                            if pkts > 0 { cha_io as f64 / pkts_f } else { 0.0 };

                        let pcie_cpu_wr_txns_pkt =
                            if pkts > 0 { cpu_wr as f64 / pkts_f } else { 0.0 };
                        let pcie_inb_rd_b_pkt = if pkts > 0 {
                            (inb_rd as f64) * 4.0 / pkts_f
                        } else {
                            0.0
                        };
                        let pcie_inb_wr_b_pkt = if pkts > 0 {
                            (inb_wr as f64) * 4.0 / pkts_f
                        } else {
                            0.0
                        };

                        lat_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
                        let tx_p50_us = if lat_ns.is_empty() {
                            0.0
                        } else {
                            lat_ns[lat_ns.len() / 2] / 1000.0
                        };
                        let tx_p99_us = if lat_ns.is_empty() {
                            0.0
                        } else {
                            lat_ns[(lat_ns.len() * 99) / 100] / 1000.0
                        };

                        let rec = format!(
                            "{{\"tag\":\"{}\",\"path\":\"{}\",\"tx_order\":\"{}\",\"dpdk_n_mbufs\":{},\"dpdk_cache_size\":{},\"mbuf_hold\":{},\"app_ws_mb\":{},\"app_mlp\":{},\"tx_pool_mb\":{},\"msg_bytes\":{},\"card_cores\":{},\"batch\":{},\"window_per_core\":{},\"elapsed_s\":{:.4},\"pkts\":{},\"tx_mpps\":{:.3},\"tx_gbps\":{:.3},\"tx_cyc_pkt\":{:.2},\"tx_ins_pkt\":{:.2},\"tx_ghz\":{:.3},\"tx_rfo_l3_miss_pkt\":{:.4},\"tx_l2_rfo_miss_pkt\":{:.4},\"tx_l3_load_miss_pkt\":{:.4},\"tx_llc_load_miss_pkt\":{:.4},\"tx_p50_us\":{:.2},\"tx_p99_us\":{:.2},\"app_ops\":{},\"app_mops\":{:.3},\"app_lat_ns\":{:.2},\"app_cyc_op\":{:.2},\"app_ghz\":{:.3},\"app_l3_miss_op\":{:.5},\"app_local_dram_op\":{:.5},\"app_llc_miss_op\":{:.5},\"dram_rd_gbps\":{:.3},\"dram_wr_gbps\":{:.3},\"dram_rd_b_pkt\":{:.2},\"dram_wr_b_pkt\":{:.2},\"cha_ia_miss_m_s\":{:.3},\"cha_io_miss_m_s\":{:.3},\"cha_ia_miss_pkt\":{:.4},\"cha_io_miss_pkt\":{:.4},\"pcie_cpu_wr_txns_pkt\":{:.3},\"pcie_inb_rd_b_pkt\":{:.2},\"pcie_inb_wr_b_pkt\":{:.2},\"lost\":{},\"corrupt\":{},\"tear_retries\":{},\"minor_pf\":{},\"major_pf\":{},\"min_pmu_pct\":{:.2}}}",
                            args.tag,
                            path.as_str(),
                            args.tx_order.as_str(),
                            dpdk_n_mbufs,
                            dpdk_cache_size,
                            mbuf_hold,
                            app_mb,
                            args.app_mlp,
                            pool_mb,
                            msg_bytes,
                            nb_cores,
                            args.batch,
                            args.window_per_core,
                            elapsed_s,
                            pkts,
                            tx_mpps,
                            tx_gbps,
                            tx_cyc_pkt,
                            tx_ins_pkt,
                            tx_ghz,
                            tx_rfo_l3_miss_pkt,
                            tx_l2_rfo_miss_pkt,
                            tx_l3_load_miss_pkt,
                            tx_llc_load_miss_pkt,
                            tx_p50_us,
                            tx_p99_us,
                            app_ops,
                            app_mops,
                            app_lat_ns,
                            app_cyc_op,
                            app_ghz,
                            app_l3_miss_op,
                            app_local_dram_op,
                            app_llc_miss_op,
                            dram_rd_gbps,
                            dram_wr_gbps,
                            dram_rd_b_pkt,
                            dram_wr_b_pkt,
                            cha_ia_miss_m_s,
                            cha_io_miss_m_s,
                            cha_ia_miss_pkt,
                            cha_io_miss_pkt,
                            pcie_cpu_wr_txns_pkt,
                            pcie_inb_rd_b_pkt,
                            pcie_inb_wr_b_pkt,
                            lost,
                            card_corrupt,
                            card_tears,
                            pf_d.minor,
                            pf_d.major,
                            min_ratio * 100.0,
                        );
                        println!("{rec}");
                        if let Some(f) = jsonl_file.as_mut() {
                            writeln!(f, "{rec}")?;
                            f.flush()?;
                        }
                        if lost > 0 || card_corrupt > 0 {
                            eprintln!(
                                "ERROR: tag={} path={} app_ws={}MB pool={}MB size={}B lost={} corrupt={}",
                                args.tag, path.as_str(), app_mb, pool_mb, msg_bytes, lost, card_corrupt
                            );
                        }
                        }
                    }
                }
            }
        }

        // Clean shutdown
        app_sh.active.store(false, Ordering::Release);
        app_sh.quit.store(true, Ordering::Release);
        let _ = app_handle.join();

        if args.quit_card {
            if let Some((ctrl, ctrl_rd)) = &mut ctrl_opt {
                let _ = ctrl_cmd(ctrl, ctrl_rd, "QUIT");
            }
        }
        drop(slot_opt);
        drop(lease_opt);
        Ok(())
    }
}
