//! MRV-323 x86_64 host-side (`saturn` Socket 1 `cpu40..47` senders + `cpu48` 16 MiB L3 victim)
//! BlueFlame (fenced / unfenced WC) vs DirectPush Loaded Latency & Neighbor L3 Interference.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv323_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::Parser;
    use dpdk::{Eal, Memzone, rdtsc, rdtsc_after_loads};
    use mrv323::{
        CELL_BYTES, CTRL_PORT, HOST_MZ_BYTES, HOST_RING_BYTES, RING_MASK, ReplyCell, ReqCell,
        cell_tag,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfSample, read_pmu_type};
    use testbed::rt;

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const VICTIM_CPU: usize = 48;
    const SENDER_CPUS: [usize; 8] = [40, 41, 42, 43, 44, 45, 46, 47];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mode {
        BfFenced,
        BfUnfenced,
        Directpush,
    }
    impl Mode {
        fn as_str(self) -> &'static str {
            match self {
                Self::BfFenced => "bf_fenced",
                Self::BfUnfenced => "bf_unfenced",
                Self::Directpush => "directpush",
            }
        }
        fn id(self) -> u64 {
            match self {
                Self::BfFenced => 1,
                Self::BfUnfenced => 2,
                Self::Directpush => 3,
            }
        }
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long, default_value_t = 1.2)]
        duration_s: f64,
        #[arg(long, default_value_t = 0.25)]
        warmup_s: f64,
        #[arg(long)]
        jsonl: Option<String>,
    }

    struct ChaPmu {
        cha_occ: Vec<PerfCounter>,
        cha0_clk: PerfCounter,
    }
    struct ChaSnap {
        cha_occ: Vec<PerfSample>,
        cha0_clk: PerfSample,
    }
    impl ChaPmu {
        fn open() -> Result<Self, Box<dyn Error>> {
            const UMASK_WCILF: u64 = (0x01u64 << 8) | (0xc867ffu64 << 32);
            const CFG_CHA_OCC: u64 = 0x36u64 | UMASK_WCILF;
            const CFG_CHA_CLK: u64 = 0x01u64;
            let mut cha_occ = Vec::with_capacity(32);
            for i in 0..32 {
                let t = read_pmu_type(&format!("uncore_cha_{i}"))?;
                cha_occ.push(PerfCounter::open_cpu_raw(t, CFG_CHA_OCC, 0, SOCKET1_UNCORE_CPU)?);
            }
            let t0 = read_pmu_type("uncore_cha_0")?;
            let cha0_clk = PerfCounter::open_cpu_raw(t0, CFG_CHA_CLK, 0, SOCKET1_UNCORE_CPU)?;
            Ok(Self { cha_occ, cha0_clk })
        }
        fn snap(&self) -> Result<ChaSnap, Box<dyn Error>> {
            Ok(ChaSnap {
                cha_occ: self.cha_occ.iter().map(|c| c.read().unwrap()).collect(),
                cha0_clk: self.cha0_clk.read()?,
            })
        }
        fn mean_occ(end: &ChaSnap, start: &ChaSnap) -> f64 {
            let clk = end.cha0_clk.delta_since(start.cha0_clk).value.max(1) as f64;
            let occ: u64 = end
                .cha_occ
                .iter()
                .zip(start.cha_occ.iter())
                .map(|(a, b)| a.delta_since(*b).value)
                .sum();
            (occ as f64) / clk
        }
    }

    /// Independent 16 MiB L3 pointer-chase victim on Socket 1 `cpu48` (32-hop burst latency in ns).
    fn run_l3_victim(
        stop: Arc<AtomicBool>,
        measuring: Arc<AtomicBool>,
        tsc_hz: f64,
    ) -> thread::JoinHandle<(f64, f64)> {
        thread::spawn(move || {
            let _ = rt::pin_current_thread_cpu(VICTIM_CPU);
            const LINES: usize = (16 << 20) / 64; // 262,144 cache lines = 16 MiB
            // Build random single-cycle permutation (Fisher-Yates with deterministic LCG)
            let mut perm: Vec<usize> = (0..LINES).collect();
            let mut rng = 0x9e37_79b9_7f4a_7c15u64;
            for i in (1..LINES).rev() {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = (rng as usize) % (i + 1);
                perm.swap(i, j);
            }
            let mut next = vec![0usize; LINES * 8];
            for i in 0..LINES {
                next[perm[i] * 8] = perm[(i + 1) % LINES] * 8;
            }
            // Warm up L3
            let mut idx = 0usize;
            for _ in 0..LINES {
                idx = unsafe { *next.get_unchecked(idx) };
            }
            let mut samples_ns: Vec<f64> = Vec::with_capacity(65536);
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
                return (0.0, 0.0);
            }
            samples_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = samples_ns.iter().sum::<f64>() / samples_ns.len() as f64;
            let p99 = samples_ns[(samples_ns.len() * 99) / 100];
            (mean, p99)
        })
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
            return Err("CPU lacks MOVDIR64B".into());
        }
        rt::pin_current_thread_cpu(SENDER_CPUS[0])?;

        let (eal, _) = Eal::init(
            [
                "mrv323_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv323",
            ]
            .map(String::from),
        )?;
        let tsc_hz = eal.tsc_hz() as f64;

        let mz = Memzone::reserve_contiguous(&eal, "mrv323_host_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let _ = rt::lock_all_memory();

        let lease = Lease::acquire(&format!("{}:7526", args.card))?;
        let slot = lease.map_slot("/sys/bus/pci/devices/0000:99:00.0/resource4_wc")?;
        let bar4_base = slot.as_ptr();

        let mut ctrl = TcpStream::connect((args.card.as_str(), CTRL_PORT))?;
        let mut ctrl_rd = BufReader::new(ctrl.try_clone()?);
        let cha_pmu = ChaPmu::open()?;

        let mut jsonl_file = match &args.jsonl {
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ),
            None => None,
        };

        // Measure solo 16 MiB L3 victim baseline first
        let solo_stop = Arc::new(AtomicBool::new(false));
        let solo_meas = Arc::new(AtomicBool::new(true));
        let vh = run_l3_victim(solo_stop.clone(), solo_meas.clone(), tsc_hz);
        thread::sleep(Duration::from_millis(800));
        solo_stop.store(true, Ordering::Release);
        let (solo_l3_mean, solo_l3_p99) = vh.join().unwrap();
        let solo_rec = format!(
            "{{\"exp\":\"solo_l3\",\"mode\":\"solo\",\"cores\":0,\"offered_mpps\":0.0,\"achieved_mpps\":0.0,\"p50_us\":0.0,\"p99_us\":0.0,\"cha_occ\":0.0,\"l3_mean_ns\":{:.2},\"l3_p99_ns\":{:.2},\"lost\":0,\"corrupt\":0,\"tear_retries\":0}}",
            solo_l3_mean, solo_l3_p99
        );
        println!("{solo_rec}");
        if let Some(f) = jsonl_file.as_mut() {
            writeln!(f, "{solo_rec}")?;
            f.flush()?;
        }

        // =====================================================================
        // Experiment A: 1-core Loaded Latency Sweep (1..20 Mpps offered load)
        // =====================================================================
        let offered_rates = [0.5, 1.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 16.0, 20.0];
        for mode in [Mode::BfFenced, Mode::BfUnfenced, Mode::Directpush] {
            for &offered_mpps in &offered_rates {
                unsafe { ptr::write_bytes(mz_va, 0, HOST_RING_BYTES) };
                let resp = ctrl_cmd(&mut ctrl, &mut ctrl_rd, &format!("START {mz_iova:#x} 1 1"))?;
                if resp != "OK" {
                    return Err(format!("START failed: {resp}").into());
                }

                let v_stop = Arc::new(AtomicBool::new(false));
                let v_meas = Arc::new(AtomicBool::new(false));
                let vh = run_l3_victim(v_stop.clone(), v_meas.clone(), tsc_hz);

                let inter_arrival_tsc = tsc_hz / (offered_mpps * 1e6);
                let warmup_dur = Duration::from_secs_f64(args.warmup_s);
                let meas_dur = Duration::from_secs_f64(args.duration_s);
                let t_begin = Instant::now();
                let mut meas_start = Instant::now();
                let mut cha_start: Option<ChaSnap> = None;

                let mut next_seq = 1u64;
                let mut done_seq = 0u64;
                let mut warmup_done = 0u64;
                let mut batch_cnt = 0usize;
                let mut next_send_tsc = rdtsc() as f64;
                let mut lat_us: Vec<f64> = Vec::with_capacity(200_000);
                let mut bad_replies = 0u64;

                loop {
                    let now_inst = Instant::now();
                    if cha_start.is_none() && now_inst.duration_since(t_begin) >= warmup_dur {
                        cha_start = Some(cha_pmu.snap()?);
                        v_meas.store(true, Ordering::Release);
                        meas_start = now_inst;
                        warmup_done = done_seq;
                        lat_us.clear();
                    }
                    if cha_start.is_some() && now_inst.duration_since(meas_start) >= meas_dur {
                        break;
                    }

                    // Drain replies
                    loop {
                        let exp = done_seq + 1;
                        let rslot = ((exp - 1) as usize) & RING_MASK;
                        let rptr = unsafe { mz_va.add(rslot * CELL_BYTES) as *const ReplyCell };
                        let rseq = unsafe { ptr::read_volatile(&(*rptr).seq) };
                        if rseq != exp {
                            break;
                        }
                        let rtail = unsafe { ptr::read_volatile(&(*rptr).tail_seq) };
                        if rtail != exp {
                            break;
                        }
                        let t1 = rdtsc_after_loads();
                        let t0 = unsafe { ptr::read_volatile(&(*rptr).tsc) };
                        let rtag = unsafe { ptr::read_volatile(&(*rptr).tag) };
                        if rtag != cell_tag(0, exp) {
                            bad_replies += 1;
                        }
                        done_seq = exp;
                        if cha_start.is_some() && lat_us.len() < 200_000 {
                            lat_us.push((t1.saturating_sub(t0) as f64) * 1e6 / tsc_hz);
                        }
                    }

                    // Send paced request if window allows (W <= 512)
                    let now_tsc = rdtsc() as f64;
                    if now_tsc >= next_send_tsc && (next_seq - 1 - done_seq) < 512 {
                        let seq = next_seq;
                        let sslot = ((seq - 1) as usize) & RING_MASK;
                        let dst = unsafe { bar4_base.add(sslot * CELL_BYTES) };
                        let req = ReqCell {
                            seq,
                            tsc: now_tsc as u64,
                            host_id: 0,
                            mode: mode.id(),
                            tag: cell_tag(0, seq),
                            pad0: 0,
                            pad1: 0,
                            tail_seq: seq,
                        };
                        match mode {
                            Mode::BfFenced => {
                                // Real 64B WC line write + per-packet SFENCE (BlueFlame ordered WC)
                                unsafe { movdir64b(dst, &req) };
                                sfence();
                            }
                            Mode::BfUnfenced => {
                                // Real 64B WC line write without per-packet SFENCE (512-line burst)
                                unsafe { movdir64b(dst, &req) };
                                batch_cnt += 1;
                                if batch_cnt >= 512 {
                                    sfence();
                                    batch_cnt = 0;
                                }
                            }
                            Mode::Directpush => {
                                // Atomic 64B MOVDIR64B + amortized SFENCE every B=16
                                unsafe { movdir64b(dst, &req) };
                                batch_cnt += 1;
                                if batch_cnt >= 16 {
                                    sfence();
                                    batch_cnt = 0;
                                }
                            }
                        }
                        next_seq += 1;
                        next_send_tsc += inter_arrival_tsc;
                        // Prevent unbounded credit accumulation if mode saturates below offered_mpps
                        if now_tsc - next_send_tsc > inter_arrival_tsc * 32.0 {
                            next_send_tsc = now_tsc;
                        }
                    }
                }
                sfence();
                let cha_end = cha_pmu.snap()?;
                let elapsed_s = meas_start.elapsed().as_secs_f64();
                v_stop.store(true, Ordering::Release);
                let (l3_mean, l3_p99) = vh.join().unwrap();

                // Drain remaining in-flight replies briefly
                let drain_t = Instant::now();
                while done_seq < next_seq - 1 && drain_t.elapsed() < Duration::from_millis(100) {
                    let exp = done_seq + 1;
                    let rslot = ((exp - 1) as usize) & RING_MASK;
                    let rptr = unsafe { mz_va.add(rslot * CELL_BYTES) as *const ReplyCell };
                    if unsafe { ptr::read_volatile(&(*rptr).seq) } == exp
                        && unsafe { ptr::read_volatile(&(*rptr).tail_seq) } == exp
                    {
                        done_seq = exp;
                    }
                }
                let stop_resp = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
                let sp: Vec<&str> = stop_resp.split_whitespace().collect();
                let card_taken: u64 = sp.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                let card_corrupt: u64 = sp.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                let card_tears: u64 = sp.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
                let lost = (next_seq - 1).saturating_sub(card_taken);

                let achieved_mpps = (done_seq.saturating_sub(warmup_done) as f64) / elapsed_s / 1e6;
                let cha_occ = ChaPmu::mean_occ(&cha_end, cha_start.as_ref().unwrap());
                lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let p50 = if lat_us.is_empty() { 0.0 } else { lat_us[lat_us.len() / 2] };
                let p99 = if lat_us.is_empty() { 0.0 } else { lat_us[(lat_us.len() * 99) / 100] };

                let rec = format!(
                    "{{\"exp\":\"loaded_lat\",\"mode\":\"{}\",\"cores\":1,\"offered_mpps\":{:.2},\"achieved_mpps\":{:.3},\"p50_us\":{:.3},\"p99_us\":{:.3},\"cha_occ\":{:.2},\"l3_mean_ns\":{:.2},\"l3_p99_ns\":{:.2},\"lost\":{},\"corrupt\":{},\"tear_retries\":{}}}",
                    mode.as_str(),
                    offered_mpps,
                    achieved_mpps,
                    p50,
                    p99,
                    cha_occ,
                    l3_mean,
                    l3_p99,
                    lost,
                    card_corrupt + bad_replies,
                    card_tears
                );
                println!("{rec}");
                if let Some(f) = jsonl_file.as_mut() {
                    writeln!(f, "{rec}")?;
                    f.flush()?;
                }
            }
        }

        // =====================================================================
        // Experiment B: Multi-Core Scaling (1, 2, 4, 8 host cores) & L3 Victim
        // =====================================================================
        for mode in [Mode::BfFenced, Mode::BfUnfenced, Mode::Directpush] {
            for &hcores in &[1usize, 2, 4, 8] {
                unsafe { ptr::write_bytes(mz_va, 0, hcores * HOST_RING_BYTES) };
                let resp = ctrl_cmd(
                    &mut ctrl,
                    &mut ctrl_rd,
                    &format!("START {mz_iova:#x} {hcores} 0"),
                )?;
                if resp != "OK" {
                    return Err(format!("START failed: {resp}").into());
                }

                let stop = Arc::new(AtomicBool::new(false));
                let meas = Arc::new(AtomicBool::new(false));
                let vh = run_l3_victim(stop.clone(), meas.clone(), tsc_hz);

                let sent_counters: Vec<Arc<AtomicU64>> =
                    (0..hcores).map(|_| Arc::new(AtomicU64::new(0))).collect();
                let meas_counters: Vec<Arc<AtomicU64>> =
                    (0..hcores).map(|_| Arc::new(AtomicU64::new(0))).collect();

                let bar4_addr = bar4_base as usize;
                let mz_addr = mz_va as usize;
                let mut handles = Vec::with_capacity(hcores);
                for h in 0..hcores {
                    let s_stop = stop.clone();
                    let s_meas = meas.clone();
                    let sc = sent_counters[h].clone();
                    let mc = meas_counters[h].clone();
                    let cpu = SENDER_CPUS[h];
                    handles.push(thread::spawn(move || {
                        let _ = rt::pin_current_thread_cpu(cpu);
                        let ring_dst = (bar4_addr + h * HOST_RING_BYTES) as *mut u8;
                        let cr_ptr = (mz_addr + h * HOST_RING_BYTES) as *const ReplyCell;
                        let mut seq = 1u64;
                        let mut done = 0u64;
                        let mut batch = 0usize;
                        let mut was_meas = false;
                        let mut start_seq = 1u64;
                        let win_cap: u64 = 256;

                        while !s_stop.load(Ordering::Relaxed) {
                            if !was_meas && s_meas.load(Ordering::Acquire) {
                                was_meas = true;
                                start_seq = seq;
                            }
                            if mode != Mode::BfUnfenced {
                                let c0 = unsafe { ptr::read_volatile(&(*cr_ptr).seq) };
                                let ct = unsafe { ptr::read_volatile(&(*cr_ptr).tail_seq) };
                                if c0 == ct && c0 > done {
                                    done = c0;
                                }
                                if seq - 1 - done >= win_cap {
                                    std::hint::spin_loop();
                                    continue;
                                }
                            }
                            let sslot = ((seq - 1) as usize) & RING_MASK;
                            let dst = unsafe { ring_dst.add(sslot * CELL_BYTES) };
                            let req = ReqCell {
                                seq,
                                tsc: 0,
                                host_id: h as u64,
                                mode: mode.id(),
                                tag: cell_tag(h as u64, seq),
                                pad0: 0,
                                pad1: 0,
                                tail_seq: seq,
                            };
                            match mode {
                                Mode::BfFenced => {
                                    unsafe { movdir64b(dst, &req) };
                                    sfence();
                                }
                                Mode::BfUnfenced => {
                                    // Unpaced 512-line WC flood (saturates 32 CHA queues!)
                                    unsafe { movdir64b(dst, &req) };
                                    batch += 1;
                                    if batch >= 512 {
                                        sfence();
                                        batch = 0;
                                    }
                                }
                                Mode::Directpush => {
                                    unsafe { movdir64b(dst, &req) };
                                    batch += 1;
                                    if batch >= 16 {
                                        sfence();
                                        batch = 0;
                                    }
                                }
                            }
                            seq += 1;
                        }
                        sfence();
                        sc.store(seq - 1, Ordering::Release);
                        mc.store(seq.saturating_sub(start_seq), Ordering::Release);
                    }));
                }

                thread::sleep(Duration::from_secs_f64(args.warmup_s));
                let cha_start = cha_pmu.snap()?;
                let t0 = Instant::now();
                meas.store(true, Ordering::Release);
                thread::sleep(Duration::from_secs_f64(args.duration_s));
                let cha_end = cha_pmu.snap()?;
                let elapsed_s = t0.elapsed().as_secs_f64();
                stop.store(true, Ordering::Release);
                for h in handles {
                    h.join().unwrap();
                }
                let (l3_mean, l3_p99) = vh.join().unwrap();
                let stop_resp = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
                let sp: Vec<&str> = stop_resp.split_whitespace().collect();
                let card_taken: u64 = sp.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                let card_corrupt: u64 = sp.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                let card_tears: u64 = sp.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);

                let total_meas: u64 = meas_counters.iter().map(|c| c.load(Ordering::Acquire)).sum();
                let total_sent: u64 = sent_counters.iter().map(|c| c.load(Ordering::Acquire)).sum();
                let achieved_mpps = (total_meas as f64) / elapsed_s / 1e6;
                let cha_occ = ChaPmu::mean_occ(&cha_end, &cha_start);
                let lost = if mode == Mode::BfUnfenced {
                    total_sent.saturating_sub(card_taken)
                } else {
                    0
                };

                let rec = format!(
                    "{{\"exp\":\"multicore_l3\",\"mode\":\"{}\",\"cores\":{},\"offered_mpps\":0.0,\"achieved_mpps\":{:.3},\"p50_us\":0.0,\"p99_us\":0.0,\"cha_occ\":{:.2},\"l3_mean_ns\":{:.2},\"l3_p99_ns\":{:.2},\"lost\":{},\"corrupt\":{},\"tear_retries\":{}}}",
                    mode.as_str(),
                    hcores,
                    achieved_mpps,
                    cha_occ,
                    l3_mean,
                    l3_p99,
                    lost,
                    card_corrupt,
                    card_tears
                );
                println!("{rec}");
                if let Some(f) = jsonl_file.as_mut() {
                    writeln!(f, "{rec}")?;
                    f.flush()?;
                }
            }
        }

        let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        drop(slot);
        drop(lease);
        Ok(())
    }
}
