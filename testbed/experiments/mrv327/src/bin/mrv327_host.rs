//! MRV-327 x86_64 host-side driver for the 4 Extended Application Prototypes:
//!   App 1: MoE All-to-All Token Dispatch/Combine (64B, 512B, 1536B, 4096B)
//!   App 2: High-Density Container Isolation (64, 256, 1024 containers)
//!   App 3: Userspace QUIC Receiver-Side Stream Batching (B = 1, 4, 8, 16, 32) with L1d/LLC PMU
//!   App 4: POSIX Socket-Compatible TOE vs Linux Kernel TCP (64B, 512B, 1536B, 4096B)

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv327_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::ptr;
    use std::time::{Duration, Instant};

    use clap::Parser;
    use dpdk::{Eal, Memzone, rdtsc_after_loads};
    use mrv327::{
        AppHdr, CTRL_PORT, FLAG_PROBE, HOST_MZ_BYTES, HostCmdCell, RX_MASK, TCP_ECHO_PORT, app_tag,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfSample};
    use testbed::rt;

    const MEASURED_CPU: usize = 40;

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long, default_value_t = 1.2)]
        duration_s: f64,
        #[arg(long, default_value_t = 0.2)]
        warmup_s: f64,
        #[arg(long)]
        jsonl: Option<String>,
    }

    struct QuicPmu {
        cycles: PerfCounter,
        l1d_loads: PerfCounter,
        l1d_misses: PerfCounter,
        llc_misses: PerfCounter,
    }
    struct QuicSnap {
        cycles: PerfSample,
        l1d_loads: PerfSample,
        l1d_misses: PerfSample,
        llc_misses: PerfSample,
    }
    impl QuicPmu {
        fn open(cpu: i32) -> Result<Self, Box<dyn Error>> {
            const PERF_TYPE_HARDWARE: u32 = 0;
            const PERF_TYPE_HW_CACHE: u32 = 3;
            const HW_CPU_CYCLES: u64 = 0;
            // L1D=0, READ=0<<8, ACCESS=0<<16 / MISS=1<<16
            const L1D_LOADS: u64 = 0x00000;
            const L1D_MISSES: u64 = 0x10000;
            // LL=2, READ=0<<8, MISS=1<<16
            const LLC_MISSES: u64 = 0x10002;
            Ok(Self {
                cycles: PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_CPU_CYCLES, 0, cpu)?,
                l1d_loads: PerfCounter::open_cpu_raw(PERF_TYPE_HW_CACHE, L1D_LOADS, 0, cpu)?,
                l1d_misses: PerfCounter::open_cpu_raw(PERF_TYPE_HW_CACHE, L1D_MISSES, 0, cpu)?,
                llc_misses: PerfCounter::open_cpu_raw(PERF_TYPE_HW_CACHE, LLC_MISSES, 0, cpu)?,
            })
        }
        fn snap(&self) -> Result<QuicSnap, Box<dyn Error>> {
            Ok(QuicSnap {
                cycles: self.cycles.read()?,
                l1d_loads: self.l1d_loads.read()?,
                l1d_misses: self.l1d_misses.read()?,
                llc_misses: self.llc_misses.read()?,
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

    fn calibrate_tsc_ghz() -> f64 {
        let t0 = Instant::now();
        let c0 = rdtsc_after_loads();
        std::thread::sleep(Duration::from_millis(50));
        let c1 = rdtsc_after_loads();
        let dt = t0.elapsed().as_secs_f64();
        (c1.wrapping_sub(c0) as f64) / (dt * 1e9)
    }

    fn percentile(sorted: &[f64], p: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    fn emit(jsonl: &mut Option<std::fs::File>, line: &str) -> Result<(), Box<dyn Error>> {
        println!("{line}");
        if let Some(f) = jsonl.as_mut() {
            writeln!(f, "{line}")?;
            f.flush()?;
        }
        Ok(())
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        if !has_movdir64b() {
            return Err("CPU lacks MOVDIR64B".into());
        }
        rt::pin_current_thread_cpu(MEASURED_CPU)?;
        let tsc_ghz = calibrate_tsc_ghz();

        let (eal, _) = Eal::init(
            [
                "mrv327_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv327",
            ]
            .map(String::from),
        )?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv327_host_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let _ = rt::lock_all_memory();

        let lease = Lease::acquire(&format!("{}:7526", args.card))?;
        let slot = lease.map_slot("/sys/bus/pci/devices/0000:99:00.0/resource4")?;
        let bar4_base = slot.as_ptr();

        let mut ctrl = TcpStream::connect((args.card.as_str(), CTRL_PORT))?;
        let mut ctrl_rd = BufReader::new(ctrl.try_clone()?);
        let pmu = QuicPmu::open(MEASURED_CPU as i32)?;

        let mut jsonl_file = match &args.jsonl {
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ),
            None => None,
        };

        // --- App 1: MoE All-to-All (16 tokens/iter, 64B, 512B, 1536B, 4096B) ---
        for &pkt_bytes in &[64usize, 512, 1536, 4096] {
            for &(variant, mode_id) in &[("directpush", 10u64), ("desc_ring", 11u64)] {
                unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
                let resp = ctrl_cmd(
                    &mut ctrl,
                    &mut ctrl_rd,
                    &format!("START {mz_iova:#x} {mode_id} {pkt_bytes} 0"),
                )?;
                if resp != "OK" {
                    return Err(format!("START failed: {resp}").into());
                }
                let stride = pkt_bytes.max(64);
                let mut expected = 1u64;
                let mut cell_seq = 0u64;
                let mut req_seq = 0u64;
                let mut inflight = false;
                let mut corrupt = 0u64;
                let mut lat_us = Vec::with_capacity(32768);
                let t_begin = Instant::now();
                let mut meas_start = Instant::now();
                let mut measuring = false;
                let warmup = Duration::from_secs_f64(args.warmup_s);
                let dur = Duration::from_secs_f64(args.duration_s);

                loop {
                    let now = Instant::now();
                    if !measuring && now.duration_since(t_begin) >= warmup {
                        measuring = true;
                        meas_start = now;
                        lat_us.clear();
                    }
                    if measuring && now.duration_since(meas_start) >= dur {
                        break;
                    }
                    if !inflight {
                        cell_seq += 1;
                        req_seq += 1;
                        inflight = true;
                        let cell = HostCmdCell {
                            seq: cell_seq,
                            host_done: expected - 1,
                            req_seq,
                            req_tsc: rdtsc_after_loads(),
                            arg0: pkt_bytes as u64,
                            arg1: 0,
                            arg2: 0,
                            tail_seq: cell_seq,
                        };
                        slot.check()?;
                        unsafe {
                            movdir64b(bar4_base, &cell);
                            sfence();
                        }
                    }
                    let slot_idx = ((expected - 1) as usize) & RX_MASK;
                    let p = unsafe { mz_va.add(slot_idx * stride) as *const AppHdr };
                    if unsafe { ptr::read_volatile(&(*p).seq) } == expected
                        && unsafe { ptr::read_volatile(&(*p).tail_seq) } == expected
                    {
                        if stride > 64 {
                            let tw = unsafe {
                                ptr::read_volatile(mz_va.add(slot_idx * stride + stride - 8) as *const u64)
                            };
                            if tw != expected {
                                continue;
                            }
                        }
                        let sid = unsafe { ptr::read_volatile(&(*p).stream_id) };
                        let pb = unsafe { ptr::read_volatile(&(*p).payload_bytes) };
                        let tag = unsafe { ptr::read_volatile(&(*p).tag) };
                        let flags = unsafe { ptr::read_volatile(&(*p).flags) };
                        let ptsc = unsafe { ptr::read_volatile(&(*p).probe_tsc) };
                        if tag != app_tag(expected, sid, pb) {
                            corrupt += 1;
                        }
                        expected += 1;
                        if (flags & FLAG_PROBE) != 0 && ptsc != 0 {
                            let rtt = rdtsc_after_loads().wrapping_sub(ptsc);
                            if measuring {
                                lat_us.push((rtt as f64) / (tsc_ghz * 1000.0));
                            }
                            inflight = false;
                        }
                    }
                }
                let elapsed = meas_start.elapsed().as_secs_f64();
                let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
                lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let iters = lat_us.len();
                let kiter_s = (iters as f64) / elapsed / 1e3;
                let line = format!(
                    "{{\"app\":\"moe_alltoall\",\"variant\":\"{variant}\",\"token_bytes\":{pkt_bytes},\
\"iters\":{iters},\"kiter_s\":{kiter_s:.2},\"p50_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"corrupt\":{corrupt}}}",
                    percentile(&lat_us, 0.50),
                    percentile(&lat_us, 0.99),
                    percentile(&lat_us, 0.999)
                );
                emit(&mut jsonl_file, &line)?;
            }
        }

        // --- App 2: High-Density Container Isolation (64, 256, 1024 containers) ---
        for &containers in &[64usize, 256, 1024] {
            for &(variant, mode_id) in &[("directpush_iso", 20u64), ("shared_ring", 21u64)] {
                unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
                let resp = ctrl_cmd(
                    &mut ctrl,
                    &mut ctrl_rd,
                    &format!("START {mz_iova:#x} {mode_id} {containers} 0"),
                )?;
                if resp != "OK" {
                    return Err(format!("START failed: {resp}").into());
                }
                let mut expected = 1u64;
                let mut cell_seq = 0u64;
                let mut req_seq = 0u64;
                let mut req_tsc_cur = 0u64;
                let mut last_done = 0u64;
                let mut inflight = false;
                let mut corrupt = 0u64;
                let mut lat_us = Vec::with_capacity(32768);
                let t_begin = Instant::now();
                let mut meas_start = Instant::now();
                let mut measuring = false;
                let warmup = Duration::from_secs_f64(args.warmup_s);
                let dur = Duration::from_secs_f64(args.duration_s);

                loop {
                    let now = Instant::now();
                    if !measuring && now.duration_since(t_begin) >= warmup {
                        measuring = true;
                        meas_start = now;
                        lat_us.clear();
                    }
                    if measuring && now.duration_since(meas_start) >= dur {
                        break;
                    }
                    let slot_idx = ((expected - 1) as usize) & RX_MASK;
                    let p = unsafe { mz_va.add(slot_idx * 64) as *const AppHdr };
                    if unsafe { ptr::read_volatile(&(*p).seq) } == expected
                        && unsafe { ptr::read_volatile(&(*p).tail_seq) } == expected
                    {
                        let sid = unsafe { ptr::read_volatile(&(*p).stream_id) };
                        let pb = unsafe { ptr::read_volatile(&(*p).payload_bytes) };
                        let tag = unsafe { ptr::read_volatile(&(*p).tag) };
                        let flags = unsafe { ptr::read_volatile(&(*p).flags) };
                        let ptsc = unsafe { ptr::read_volatile(&(*p).probe_tsc) };
                        if tag != app_tag(expected, sid, pb) {
                            corrupt += 1;
                        }
                        if (flags & FLAG_PROBE) != 0 && ptsc != 0 {
                            let rtt = rdtsc_after_loads().wrapping_sub(ptsc);
                            if measuring {
                                lat_us.push((rtt as f64) / (tsc_ghz * 1000.0));
                            }
                            inflight = false;
                        }
                        expected += 1;
                    }
                    let done = expected - 1;
                    if done - last_done >= 32 || !inflight {
                        cell_seq += 1;
                        if !inflight {
                            req_seq += 1;
                            req_tsc_cur = rdtsc_after_loads();
                            inflight = true;
                        }
                        let (rseq, rtsc) = (req_seq, req_tsc_cur);
                        let cell = HostCmdCell {
                            seq: cell_seq,
                            host_done: done,
                            req_seq: rseq,
                            req_tsc: rtsc,
                            arg0: containers as u64,
                            arg1: 0,
                            arg2: 0,
                            tail_seq: cell_seq,
                        };
                        slot.check()?;
                        unsafe {
                            movdir64b(bar4_base, &cell);
                            sfence();
                        }
                        last_done = done;
                    }
                }
                let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
                lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let dp_mem_mib = (containers as f64 * 4.0) / 1024.0;
                let sriov_mem_mib = containers as f64 * 2.0;
                let line = format!(
                    "{{\"app\":\"container_iso\",\"variant\":\"{variant}\",\"containers\":{containers},\
\"dp_mem_mib\":{dp_mem_mib:.3},\"sriov_mem_mib\":{sriov_mem_mib:.1},\"samples\":{},\
\"p50_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"corrupt\":{corrupt}}}",
                    lat_us.len(),
                    percentile(&lat_us, 0.50),
                    percentile(&lat_us, 0.99),
                    percentile(&lat_us, 0.999)
                );
                emit(&mut jsonl_file, &line)?;
            }
        }

        // --- App 3: Userspace QUIC Receiver-Side Stream Batching (B = 1, 4, 8, 16, 32) ---
        // 64 QUIC streams * 8 KiB per-stream state = 512 KiB (> L1d 48 KiB, > L2 2 MiB pressure)
        let mut quic_state = vec![0u64; 64 * 1024]; // 64 streams * 8 KiB = 512 KiB
        for &batch in &[1usize, 4, 8, 16, 32] {
            unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
            let resp = ctrl_cmd(
                &mut ctrl,
                &mut ctrl_rd,
                &format!("START {mz_iova:#x} 30 {batch} 0"),
            )?;
            if resp != "OK" {
                return Err(format!("START failed: {resp}").into());
            }
            let mut expected = 1u64;
            let mut warmup_seq = 0u64;
            let mut cell_seq = 0u64;
            let mut last_done = 0u64;
            let mut corrupt = 0u64;
            let mut snap0: Option<QuicSnap> = None;
            let t_begin = Instant::now();
            let mut meas_start = Instant::now();
            let warmup = Duration::from_secs_f64(args.warmup_s);
            let dur = Duration::from_secs_f64(args.duration_s);

            loop {
                let now = Instant::now();
                if snap0.is_none() && now.duration_since(t_begin) >= warmup {
                    snap0 = Some(pmu.snap()?);
                    meas_start = now;
                    warmup_seq = expected - 1;
                }
                if snap0.is_some() && now.duration_since(meas_start) >= dur {
                    break;
                }
                let slot_idx = ((expected - 1) as usize) & RX_MASK;
                let p = unsafe { mz_va.add(slot_idx * 64) as *const AppHdr };
                if unsafe { ptr::read_volatile(&(*p).seq) } == expected
                    && unsafe { ptr::read_volatile(&(*p).tail_seq) } == expected
                {
                    let sid = (unsafe { ptr::read_volatile(&(*p).stream_id) } as usize) & 63;
                    let pb = unsafe { ptr::read_volatile(&(*p).payload_bytes) };
                    let tag = unsafe { ptr::read_volatile(&(*p).tag) };
                    if tag != app_tag(expected, sid as u64, pb) {
                        corrupt += 1;
                    }
                    // Simulate QUIC per-stream crypto/reassembly state touch across 8 cache lines of stream state
                    let base = sid * 1024;
                    let mut acc = tag;
                    for k in 0..8 {
                        let idx = base + k * 128;
                        acc = acc.wrapping_add(quic_state[idx]);
                        quic_state[idx] = acc;
                    }
                    expected += 1;
                }
                let done = expected - 1;
                if done - last_done >= 32 {
                    cell_seq += 1;
                    let cell = HostCmdCell {
                        seq: cell_seq,
                        host_done: done,
                        req_seq: 0,
                        req_tsc: 0,
                        arg0: batch as u64,
                        arg1: 0,
                        arg2: 0,
                        tail_seq: cell_seq,
                    };
                    slot.check()?;
                    unsafe {
                        movdir64b(bar4_base, &cell);
                        sfence();
                    }
                    last_done = done;
                }
            }
            let elapsed = meas_start.elapsed().as_secs_f64();
            let snap1 = pmu.snap()?;
            let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
            let rx_frames = (expected - 1).saturating_sub(warmup_seq);
            let mframes_s = (rx_frames as f64) / elapsed / 1e6;
            let s0 = snap0.unwrap();
            let d_cyc = snap1.cycles.value.saturating_sub(s0.cycles.value);
            let d_l1_ld = snap1.l1d_loads.value.saturating_sub(s0.l1d_loads.value);
            let d_l1_ms = snap1.l1d_misses.value.saturating_sub(s0.l1d_misses.value);
            let d_llc_ms = snap1.llc_misses.value.saturating_sub(s0.llc_misses.value);
            let l1_hit_pct = if d_l1_ld > 0 {
                100.0 * (1.0 - (d_l1_ms as f64) / (d_l1_ld as f64))
            } else {
                100.0
            };
            let cyc_per_frame = if rx_frames > 0 {
                (d_cyc as f64) / (rx_frames as f64)
            } else {
                0.0
            };
            let line = format!(
                "{{\"app\":\"quic_batch\",\"batch\":{batch},\"rx_frames\":{rx_frames},\
\"mframes_s\":{mframes_s:.3},\"cyc_per_frame\":{cyc_per_frame:.1},\"l1d_hit_pct\":{l1_hit_pct:.2},\
\"l1d_misses_per_frame\":{:.3},\"llc_misses_per_frame\":{:.4},\"corrupt\":{corrupt}}}",
                (d_l1_ms as f64) / (rx_frames.max(1) as f64),
                (d_llc_ms as f64) / (rx_frames.max(1) as f64)
            );
            emit(&mut jsonl_file, &line)?;
        }

        // --- App 4: POSIX Socket-Compatible TOE vs Linux Kernel TCP (64B, 512B, 1536B, 4096B) ---
        for &pkt_bytes in &[64usize, 512, 1536, 4096] {
            // 4a. DirectPush POSIX-compatible TOE over BAR4 MOVDIR64B + PEM0 WC / DPI DMA
            unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
            let resp = ctrl_cmd(
                &mut ctrl,
                &mut ctrl_rd,
                &format!("START {mz_iova:#x} 40 {pkt_bytes} 0"),
            )?;
            if resp != "OK" {
                return Err(format!("START failed: {resp}").into());
            }
            let stride = pkt_bytes.max(64);
            let mut expected = 1u64;
            let mut cell_seq = 0u64;
            let mut req_seq = 0u64;
            let mut inflight = false;
            let mut corrupt = 0u64;
            let mut lat_us = Vec::with_capacity(65536);
            let t_begin = Instant::now();
            let mut meas_start = Instant::now();
            let mut measuring = false;
            let warmup = Duration::from_secs_f64(args.warmup_s);
            let dur = Duration::from_secs_f64(args.duration_s);

            loop {
                let now = Instant::now();
                if !measuring && now.duration_since(t_begin) >= warmup {
                    measuring = true;
                    meas_start = now;
                    lat_us.clear();
                }
                if measuring && now.duration_since(meas_start) >= dur {
                    break;
                }
                if !inflight {
                    cell_seq += 1;
                    req_seq += 1;
                    inflight = true;
                    let cell = HostCmdCell {
                        seq: cell_seq,
                        host_done: expected - 1,
                        req_seq,
                        req_tsc: rdtsc_after_loads(),
                        arg0: pkt_bytes as u64,
                        arg1: 0,
                        arg2: 0,
                        tail_seq: cell_seq,
                    };
                    slot.check()?;
                    unsafe {
                        movdir64b(bar4_base, &cell);
                        sfence();
                    }
                }
                let slot_idx = ((expected - 1) as usize) & RX_MASK;
                let p = unsafe { mz_va.add(slot_idx * stride) as *const AppHdr };
                if unsafe { ptr::read_volatile(&(*p).seq) } == expected
                    && unsafe { ptr::read_volatile(&(*p).tail_seq) } == expected
                {
                    if stride > 64 {
                        let tw = unsafe {
                            ptr::read_volatile(mz_va.add(slot_idx * stride + stride - 8) as *const u64)
                        };
                        if tw != expected {
                            continue;
                        }
                    }
                    let sid = unsafe { ptr::read_volatile(&(*p).stream_id) };
                    let pb = unsafe { ptr::read_volatile(&(*p).payload_bytes) };
                    let tag = unsafe { ptr::read_volatile(&(*p).tag) };
                    let ptsc = unsafe { ptr::read_volatile(&(*p).probe_tsc) };
                    if tag != app_tag(expected, sid, pb) {
                        corrupt += 1;
                    }
                    let rtt = rdtsc_after_loads().wrapping_sub(ptsc);
                    if measuring {
                        lat_us.push((rtt as f64) / (tsc_ghz * 1000.0));
                    }
                    expected += 1;
                    inflight = false;
                }
            }
            let elapsed = meas_start.elapsed().as_secs_f64();
            let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
            lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let krpc_s = (lat_us.len() as f64) / elapsed / 1e3;
            let line = format!(
                "{{\"app\":\"posix_toe\",\"variant\":\"directpush_toe\",\"pkt_bytes\":{pkt_bytes},\
\"rpcs\":{},\"krpc_s\":{krpc_s:.2},\"p50_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"corrupt\":{corrupt}}}",
                lat_us.len(),
                percentile(&lat_us, 0.50),
                percentile(&lat_us, 0.99),
                percentile(&lat_us, 0.999)
            );
            emit(&mut jsonl_file, &line)?;

            // 4b. Linux Kernel TCP over ens1 <-> sdp1-0 (10.10.0.2:7533, TCP_NODELAY=1)
            let mut tcp = TcpStream::connect((args.card.as_str(), TCP_ECHO_PORT))?;
            tcp.set_nodelay(true)?;
            let mut tx_buf = vec![0x5Au8; 4 + pkt_bytes];
            tx_buf[0..4].copy_from_slice(&(pkt_bytes as u32).to_le_bytes());
            let mut rx_buf = vec![0u8; pkt_bytes];
            let mut tcp_lat = Vec::with_capacity(32768);
            let mut tcp_corrupt = 0u64;
            let t_begin = Instant::now();
            let mut meas_start = Instant::now();
            let mut measuring = false;
            let mut tseq = 0u64;
            loop {
                let now = Instant::now();
                if !measuring && now.duration_since(t_begin) >= warmup {
                    measuring = true;
                    meas_start = now;
                    tcp_lat.clear();
                }
                if measuring && now.duration_since(meas_start) >= dur {
                    break;
                }
                tseq += 1;
                tx_buf[4..12].copy_from_slice(&tseq.to_le_bytes());
                let c0 = rdtsc_after_loads();
                tcp.write_all(&tx_buf)?;
                tcp.read_exact(&mut rx_buf)?;
                let c1 = rdtsc_after_loads();
                let echoed = u64::from_le_bytes(rx_buf[0..8].try_into().unwrap());
                if echoed != tseq {
                    tcp_corrupt += 1;
                }
                if measuring {
                    tcp_lat.push((c1.wrapping_sub(c0) as f64) / (tsc_ghz * 1000.0));
                }
            }
            let elapsed = meas_start.elapsed().as_secs_f64();
            tcp_lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let krpc_s = (tcp_lat.len() as f64) / elapsed / 1e3;
            let line = format!(
                "{{\"app\":\"posix_toe\",\"variant\":\"linux_tcp\",\"pkt_bytes\":{pkt_bytes},\
\"rpcs\":{},\"krpc_s\":{krpc_s:.2},\"p50_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"corrupt\":{tcp_corrupt}}}",
                tcp_lat.len(),
                percentile(&tcp_lat, 0.50),
                percentile(&tcp_lat, 0.99),
                percentile(&tcp_lat, 0.999)
            );
            emit(&mut jsonl_file, &line)?;
        }

        let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        drop(slot);
        drop(lease);
        Ok(())
    }
}
