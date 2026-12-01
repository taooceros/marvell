//! MRV-322 x86_64 host-side (`saturn` Socket 1 `cpu40 @ 3.90 GHz`) Cache-Discard Hierarchy
//! Microbenchmark.
//!
//! Sweeps working-set residency (`L1` 32 KiB / `L2` 1 MiB / `L3` 32 MiB), path
//! (`directpush` MOVDIR64B / `dma-ring` coherent DPI DMA / `dma-evict` CLFLUSHOPT + DPI DMA),
//! and packet size (`64..=4096 B`), emitting verified JSONL lines with 100% non-multiplexed
//! Socket-1 core + IIO + IMC hardware PMU counters.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv322_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::arch::asm;
    use std::error::Error;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::ptr;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{Eal, Memzone, rdtsc, rdtsc_after_loads};
    use mrv322::{
        CORE_RING_BYTES, CREDIT_RING_OFFSET, CREDIT_STRIDE, CTRL_PORT, CreditLine, HOST_MZ_BYTES,
        MAX_CARD_CORES, MAX_SLOT_STRIDE, OP_DIRECTPUSH, OP_DMA_RING, ReqLine, SLOT_MASK,
        WS_ARENA_OFFSET, payload_tag,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfSample, read_pmu_type};
    use testbed::rt;

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const MEASURED_CPU: usize = 40;

    #[repr(C, align(64))]
    struct Line64([u64; 8]);

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum PathMode {
        Directpush,
        DmaRing,
        DmaEvict,
    }

    impl PathMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::Directpush => "directpush",
                Self::DmaRing => "dma_ring",
                Self::DmaEvict => "dma_evict",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum CacheLevel {
        L1,
        L2,
        L3,
    }

    impl CacheLevel {
        fn as_str(self) -> &'static str {
            match self {
                Self::L1 => "L1",
                Self::L2 => "L2",
                Self::L3 => "L3",
            }
        }
        fn ws_bytes(self) -> usize {
            match self {
                Self::L1 => 32 * 1024,
                Self::L2 => 1024 * 1024,
                Self::L3 => 32 * 1024 * 1024,
            }
        }
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long, default_value_t = 4)]
        card_cores: usize,
        #[arg(long, default_value_t = 1.5)]
        duration_s: f64,
        #[arg(long, default_value_t = 0.25)]
        warmup_s: f64,
        #[arg(long, default_value_t = 16)]
        batch: usize,
        #[arg(long, default_value_t = 64)]
        window_per_core: u64,
        /// Optional single cache level; if omitted runs full L1/L2/L3 sweep.
        #[arg(long, value_enum)]
        cache: Option<CacheLevel>,
        /// Optional single path; if omitted runs directpush/dma-ring/dma-evict sweep.
        #[arg(long, value_enum)]
        path: Option<PathMode>,
        /// Optional single msg_bytes; if omitted runs 64,128,256,512,1024,2048,4096.
        #[arg(long)]
        msg_bytes: Option<usize>,
        /// Optional JSONL output file (appends).
        #[arg(long)]
        jsonl: Option<String>,
    }

    struct HostPmu {
        cycles: PerfCounter,
        instr: PerfCounter,
        llc_loads: PerfCounter,
        llc_load_misses: PerfCounter,
        iio1_cpu_wr: PerfCounter,
        iio1_inb_wr: PerfCounter,
        iio1_inb_rd: PerfCounter,
        imc_rd: Vec<PerfCounter>,
        imc_wr: Vec<PerfCounter>,
    }

    struct HostSnap {
        cycles: PerfSample,
        instr: PerfSample,
        #[allow(dead_code)]
        llc_loads: PerfSample,
        llc_load_misses: PerfSample,
        iio1_cpu_wr: PerfSample,
        iio1_inb_wr: PerfSample,
        iio1_inb_rd: PerfSample,
        imc_rd: Vec<PerfSample>,
        imc_wr: Vec<PerfSample>,
    }

    impl HostPmu {
        fn open(cpu: i32) -> Result<Self, Box<dyn Error>> {
            const PERF_TYPE_HARDWARE: u32 = 0;
            const PERF_TYPE_HW_CACHE: u32 = 3;
            const HW_CPU_CYCLES: u64 = 0;
            const HW_INSTRUCTIONS: u64 = 1;
            const CORE_LLC_LOADS: u64 = 0x00002;
            const CORE_LLC_LOAD_MISSES: u64 = 0x10002;
            const IIO_TXN_CPU_WR: u64 = 0x0007_0ff0_0000_01c1;
            const IIO_DATA_INB_WR: u64 = 0x0007_0ff0_0000_0184;
            const IIO_DATA_INB_RD: u64 = 0x0007_0ff0_0000_0484;
            const IMC_CAS_RD: u64 = 0xcf05;
            const IMC_CAS_WR: u64 = 0xf005;

            let cycles = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_CPU_CYCLES, 0, cpu)?;
            let instr = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_INSTRUCTIONS, 0, cpu)?;
            let llc_loads = PerfCounter::open_cpu_raw(PERF_TYPE_HW_CACHE, CORE_LLC_LOADS, 0, cpu)?;
            let llc_load_misses =
                PerfCounter::open_cpu_raw(PERF_TYPE_HW_CACHE, CORE_LLC_LOAD_MISSES, 0, cpu)?;

            let iio1_t = read_pmu_type("uncore_iio_1")?;
            let iio1_cpu_wr =
                PerfCounter::open_cpu_raw(iio1_t, IIO_TXN_CPU_WR, 0, SOCKET1_UNCORE_CPU)?;
            let iio1_inb_wr =
                PerfCounter::open_cpu_raw(iio1_t, IIO_DATA_INB_WR, 0, SOCKET1_UNCORE_CPU)?;
            let iio1_inb_rd =
                PerfCounter::open_cpu_raw(iio1_t, IIO_DATA_INB_RD, 0, SOCKET1_UNCORE_CPU)?;

            let mut imc_rd = Vec::with_capacity(8);
            let mut imc_wr = Vec::with_capacity(8);
            for i in 0..8 {
                let t = read_pmu_type(&format!("uncore_imc_{i}"))?;
                imc_rd.push(PerfCounter::open_cpu_raw(t, IMC_CAS_RD, 0, SOCKET1_UNCORE_CPU)?);
                imc_wr.push(PerfCounter::open_cpu_raw(t, IMC_CAS_WR, 0, SOCKET1_UNCORE_CPU)?);
            }
            Ok(Self {
                cycles,
                instr,
                llc_loads,
                llc_load_misses,
                iio1_cpu_wr,
                iio1_inb_wr,
                iio1_inb_rd,
                imc_rd,
                imc_wr,
            })
        }

        fn snap(&self) -> Result<HostSnap, Box<dyn Error>> {
            Ok(HostSnap {
                cycles: self.cycles.read()?,
                instr: self.instr.read()?,
                llc_loads: self.llc_loads.read()?,
                llc_load_misses: self.llc_load_misses.read()?,
                iio1_cpu_wr: self.iio1_cpu_wr.read()?,
                iio1_inb_wr: self.iio1_inb_wr.read()?,
                iio1_inb_rd: self.iio1_inb_rd.read()?,
                imc_rd: self.imc_rd.iter().map(|c| c.read().unwrap()).collect(),
                imc_wr: self.imc_wr.iter().map(|c| c.read().unwrap()).collect(),
            })
        }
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

        // Pin to Socket 1 cpu40
        rt::pin_current_thread_cpu(MEASURED_CPU)?;

        let (eal, _) = Eal::init(
            [
                "mrv322_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv322",
            ]
            .map(String::from),
        )?;

        // Reserve 64 MiB contiguous DMA-mapped memzone on Socket 1
        let mz = Memzone::reserve_contiguous(&eal, "mrv322_host_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let _ = rt::lock_all_memory();

        // Acquire MRV-26 BAR4 slot-15 lease
        let lease_addr = format!("{}:7526", args.card);
        let lease = Lease::acquire(&lease_addr)?;
        let slot = lease.map_slot("/sys/bus/pci/devices/0000:99:00.0/resource4_wc")?;
        let bar4_base = slot.as_ptr();

        // Connect control plane
        let mut ctrl = TcpStream::connect((args.card.as_str(), CTRL_PORT))?;
        let mut ctrl_rd = BufReader::new(ctrl.try_clone()?);

        let pmu = HostPmu::open(MEASURED_CPU as i32)?;
        let tsc_hz = eal.tsc_hz() as f64;

        let caches = match args.cache {
            Some(c) => vec![c],
            None => vec![CacheLevel::L1, CacheLevel::L2, CacheLevel::L3],
        };
        let paths = match args.path {
            Some(p) => vec![p],
            None => vec![PathMode::Directpush, PathMode::DmaRing, PathMode::DmaEvict],
        };
        let sizes = match args.msg_bytes {
            Some(s) => vec![s],
            None => vec![64, 128, 256, 512, 1024, 2048, 4096],
        };

        let mut jsonl_file = match &args.jsonl {
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ),
            None => None,
        };

        for &cache in &caches {
            let ws_bytes = cache.ws_bytes();
            for &msg_bytes in &sizes {
                assert!(msg_bytes >= 64 && msg_bytes <= 4096 && msg_bytes % 64 == 0);
                let num_ws_bufs = (ws_bytes / msg_bytes).max(1);
                let lines_per_pkt = msg_bytes / 64;

                for &path in &paths {
                    // Reset host credit lines
                    unsafe {
                        ptr::write_bytes(mz_va.add(CREDIT_RING_OFFSET), 0, nb_cores * CREDIT_STRIDE);
                    }
                    // Pre-touch working set so it is resident at the target cache level
                    let arena_va = unsafe { mz_va.add(WS_ARENA_OFFSET) };
                    let arena_iova = mz_iova + WS_ARENA_OFFSET as u64;
                    for i in 0..(ws_bytes / 64) {
                        unsafe {
                            ptr::write_volatile(arena_va.add(i * 64) as *mut u64, (i as u64) ^ 0x55aa);
                        }
                    }

                    let resp = ctrl_cmd(
                        &mut ctrl,
                        &mut ctrl_rd,
                        &format!("START {mz_iova:#x} {msg_bytes}"),
                    )?;
                    if resp != "OK" {
                        return Err(format!("card START failed: {resp}").into());
                    }

                    let mut next_seq = [1u64; MAX_CARD_CORES];
                    let mut done_seq = [0u64; MAX_CARD_CORES];
                    let mut ws_idx = 0usize;
                    let mut batch_cnt = 0usize;
                    let mut total_sent = 0u64;
                    let mut warmup_sent = 0u64;
                    let mut pmu_start: Option<HostSnap> = None;
                    let mut meas_start = Instant::now();
                    let t_begin = Instant::now();
                    let warmup_dur = Duration::from_secs_f64(args.warmup_s);
                    let meas_dur = Duration::from_secs_f64(args.duration_s);
                    let mut lat_ns: Vec<f64> = Vec::with_capacity(65536);

                    loop {
                        let now = Instant::now();
                        if pmu_start.is_none() && now.duration_since(t_begin) >= warmup_dur {
                            pmu_start = Some(pmu.snap()?);
                            meas_start = now;
                            warmup_sent = total_sent;
                            lat_ns.clear();
                        }
                        if pmu_start.is_some() && now.duration_since(meas_start) >= meas_dur {
                            break;
                        }

                        // Poll card credit lines
                        for c in 0..nb_cores {
                            let cptr = unsafe {
                                mz_va.add(CREDIT_RING_OFFSET + c * CREDIT_STRIDE) as *const CreditLine
                            };
                            let d0 = unsafe { ptr::read_volatile(&(*cptr).done_seq) };
                            let dt = unsafe { ptr::read_volatile(&(*cptr).tail_seq) };
                            if d0 == dt && d0 > done_seq[c] {
                                done_seq[c] = d0;
                                if pmu_start.is_some() && lat_ns.len() < 65536 {
                                    let t0 = unsafe { ptr::read_volatile(&(*cptr).last_tsc) };
                                    if t0 > 0 {
                                        let t1 = rdtsc_after_loads();
                                        lat_ns.push((t1.saturating_sub(t0) as f64) * 1e9 / tsc_hz);
                                    }
                                }
                            }
                        }

                        // Send to any card core with available credit window
                        let per_core_bufs = (num_ws_bufs / nb_cores).max(1);
                        let eff_win = if path == PathMode::Directpush {
                            args.window_per_core
                        } else {
                            args.window_per_core.min(per_core_bufs as u64)
                        };
                        for c in 0..nb_cores {
                            let inflight = next_seq[c] - 1 - done_seq[c];
                            if inflight >= eff_win {
                                continue;
                            }
                            let seq = next_seq[c];
                            let tag = payload_tag(seq, msg_bytes as u64);
                            let buf_idx = if path == PathMode::Directpush {
                                let i = ws_idx % num_ws_bufs;
                                ws_idx = ws_idx.wrapping_add(1);
                                i
                            } else {
                                c * per_core_bufs + (((seq - 1) as usize) % per_core_bufs)
                            };
                            let buf_off = buf_idx * msg_bytes;
                            let buf_va = unsafe { arena_va.add(buf_off) };
                            let buf_iova = arena_iova + buf_off as u64;

                            // 1. Produce packet payload in host L1/L2/L3 working set
                            unsafe {
                                for l in 0..lines_per_pkt {
                                    let lp = buf_va.add(l * 64) as *mut u64;
                                    ptr::write(lp, tag ^ (l as u64));
                                    ptr::write(lp.add(7), seq);
                                }
                                // Ensure line 0 word 0 == tag and last line word 0 == tag, word 7 == seq
                                ptr::write(buf_va as *mut u64, tag);
                                ptr::write(buf_va.add(msg_bytes - 64) as *mut u64, tag);
                                ptr::write(buf_va.add(msg_bytes - 8) as *mut u64, seq);
                            }

                            let slot_idx = ((seq - 1) as usize) & SLOT_MASK;
                            let bar4_slot = unsafe {
                                bar4_base.add(c * CORE_RING_BYTES + slot_idx * MAX_SLOT_STRIDE)
                            };
                            let tsc = rdtsc();

                            match path {
                                PathMode::Directpush => {
                                    // Write lines 1..N-1 first, then line 0 header atomically
                                    unsafe {
                                        for l in 1..lines_per_pkt {
                                            let src_line = &*(buf_va.add(l * 64) as *const Line64);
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
                                PathMode::DmaRing | PathMode::DmaEvict => {
                                    if path == PathMode::DmaEvict {
                                        unsafe {
                                            for l in 0..lines_per_pkt {
                                                let p = buf_va.add(l * 64);
                                                asm!("clflushopt [{}]", in(reg) p, options(nostack, preserves_flags));
                                            }
                                        }
                                    }
                                    // Descriptor ring requires SFENCE before doorbell so DMA sees payload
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
                                    batch_cnt += 1;
                                    if batch_cnt >= args.batch {
                                        sfence();
                                        batch_cnt = 0;
                                    }
                                }
                            }

                            next_seq[c] += 1;
                            total_sent += 1;
                        }
                    }
                    sfence();

                    // Wait briefly for in-flight completions
                    let drain_start = Instant::now();
                    while drain_start.elapsed() < Duration::from_millis(200) {
                        let mut all_done = true;
                        for c in 0..nb_cores {
                            let cptr = unsafe {
                                mz_va.add(CREDIT_RING_OFFSET + c * CREDIT_STRIDE) as *const CreditLine
                            };
                            let d0 = unsafe { ptr::read_volatile(&(*cptr).done_seq) };
                            let dt = unsafe { ptr::read_volatile(&(*cptr).tail_seq) };
                            if d0 == dt && d0 > done_seq[c] {
                                done_seq[c] = d0;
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

                    let pmu_end = pmu.snap()?;
                    let elapsed_s = meas_start.elapsed().as_secs_f64();
                    let pkts = total_sent.saturating_sub(warmup_sent).max(1);
                    let stop_resp = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
                    let sp: Vec<&str> = stop_resp.split_whitespace().collect();
                    let card_taken: u64 = sp.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                    let card_corrupt: u64 = sp.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                    let card_tears: u64 = sp.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
                    let lost = total_sent.saturating_sub(card_taken);

                    let p0 = pmu_start.as_ref().unwrap();
                    let d_cyc = pmu_end.cycles.delta_since(p0.cycles);
                    let d_ins = pmu_end.instr.delta_since(p0.instr);
                    let d_llc_m = pmu_end.llc_load_misses.delta_since(p0.llc_load_misses);
                    let d_cpu_wr = pmu_end.iio1_cpu_wr.delta_since(p0.iio1_cpu_wr);
                    let d_inb_wr = pmu_end.iio1_inb_wr.delta_since(p0.iio1_inb_wr);
                    let d_inb_rd = pmu_end.iio1_inb_rd.delta_since(p0.iio1_inb_rd);
                    let imc_rd_cas: u64 = pmu_end
                        .imc_rd
                        .iter()
                        .zip(p0.imc_rd.iter())
                        .map(|(a, b)| a.delta_since(*b).value)
                        .sum();
                    let imc_wr_cas: u64 = pmu_end
                        .imc_wr
                        .iter()
                        .zip(p0.imc_wr.iter())
                        .map(|(a, b)| a.delta_since(*b).value)
                        .sum();

                    let mpps = (pkts as f64) / elapsed_s / 1e6;
                    let gbps = mpps * (msg_bytes as f64) * 8.0 / 1000.0;
                    let cyc_pkt = (d_cyc.value as f64) / (pkts as f64);
                    let ins_pkt = (d_ins.value as f64) / (pkts as f64);
                    let llc_miss_pkt = (d_llc_m.value as f64) / (pkts as f64);
                    let dram_rd_b_pkt = (imc_rd_cas as f64) * 64.0 / (pkts as f64);
                    let dram_wr_b_pkt = (imc_wr_cas as f64) * 64.0 / (pkts as f64);
                    let pcie_cpu_wr_txns_pkt = (d_cpu_wr.value as f64) / (pkts as f64);
                    let pcie_inb_rd_b_pkt = (d_inb_rd.value as f64) * 4.0 / (pkts as f64);
                    let pcie_inb_wr_b_pkt = (d_inb_wr.value as f64) * 4.0 / (pkts as f64);

                    lat_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
                    let p50_us = if lat_ns.is_empty() {
                        0.0
                    } else {
                        lat_ns[lat_ns.len() / 2] / 1000.0
                    };
                    let p99_us = if lat_ns.is_empty() {
                        0.0
                    } else {
                        lat_ns[(lat_ns.len() * 99) / 100] / 1000.0
                    };
                    let rec = format!(
                        "{{\"cache\":\"{}\",\"ws_bytes\":{},\"path\":\"{}\",\"msg_bytes\":{},\"card_cores\":{},\"batch\":{},\"window_per_core\":{},\"pkts\":{},\"elapsed_s\":{:.4},\"mpps\":{:.3},\"gbps\":{:.3},\"cyc_pkt\":{:.2},\"ins_pkt\":{:.2},\"llc_miss_pkt\":{:.4},\"dram_rd_b_pkt\":{:.2},\"dram_wr_b_pkt\":{:.2},\"pcie_cpu_wr_txns_pkt\":{:.3},\"pcie_inb_rd_b_pkt\":{:.2},\"pcie_inb_wr_b_pkt\":{:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"lost\":{},\"corrupt\":{},\"tear_retries\":{},\"pmu_pct\":{:.2}}}",
                        cache.as_str(),
                        ws_bytes,
                        path.as_str(),
                        msg_bytes,
                        nb_cores,
                        args.batch,
                        args.window_per_core,
                        pkts,
                        elapsed_s,
                        mpps,
                        gbps,
                        cyc_pkt,
                        ins_pkt,
                        llc_miss_pkt,
                        dram_rd_b_pkt,
                        dram_wr_b_pkt,
                        pcie_cpu_wr_txns_pkt,
                        pcie_inb_rd_b_pkt,
                        pcie_inb_wr_b_pkt,
                        p50_us,
                        p99_us,
                        lost,
                        card_corrupt,
                        card_tears,
                        d_cyc.running_ratio() * 100.0,
                    );
                    println!("{rec}");
                    if let Some(f) = jsonl_file.as_mut() {
                        writeln!(f, "{rec}")?;
                        f.flush()?;
                    }
                    if lost > 0 || card_corrupt > 0 {
                        eprintln!(
                            "WARN: cache={} path={} size={} lost={} corrupt={}",
                            cache.as_str(),
                            path.as_str(),
                            msg_bytes,
                            lost,
                            card_corrupt
                        );
                    }
                }
            }
        }

        let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        drop(slot);
        drop(lease);
        Ok(())
    }
}
