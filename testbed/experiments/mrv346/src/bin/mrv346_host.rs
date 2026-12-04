//! MRV-346 x86_64 host-side driver:
//! Supports both single-core baseline mode and `--multicore` batched 1/2/4/8-core
//! Loom (SP + WRR 3:1:1 + Token-Bucket RL) + PushIO per-tenant credit backpressure scaling.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv346_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::Parser;
    use dpdk::{Eal, Memzone, rdtsc_after_loads};
    use mrv346::{
        BAR4_CORE_STRIDE, CORE_SLICE_BYTES, CTRL_PORT, CreditCell, FLAG_HIGH_PRIO_RPC,
        HOST_MZ_BYTES, MAX_CORES, MODE_FLAT_FIFO, MODE_LOOM_PER_TENANT, MODE_LOOM_SHARED_BP,
        MODE_UNLOADED, NUM_TENANTS, PER_TENANT_MASK, RxPkt, SHARED_MASK, T0_RPC, T3_NOISY,
        TENANT_RING_BYTES, credit_tag, fast_pkt_tag, pack_pair, pkt_tag,
    };
    use testbed::lease::{Lease, LeasedSlot};
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt;

    // Socket-1 physical cores on saturn (NUMA node 1: 32..63)
    const HOST_CPUS: [usize; MAX_CORES] = [40, 41, 42, 43, 44, 45, 46, 47];
    const CN106_CORE_GHZ: f64 = 2.5;

    #[derive(Parser, Debug)]
    #[command(
        about = "MRV-346 host driver (Loom hierarchical scheduling + PushIO credit backpressure)"
    )]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long, default_value_t = 0.6)]
        warmup_s: f64,
        #[arg(long, default_value_t = 1.5)]
        duration_s: f64,
        #[arg(long, default_value_t = false)]
        multicore: bool,
        #[arg(long, default_value_t = 8)]
        batch: usize,
        #[arg(long)]
        jsonl: Option<String>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum T3Consumer {
        Fast,
        SlowTotalKpps(u64),
        Stall,
    }

    struct Scenario {
        name: &'static str,
        mode: u64,
        cores: usize,
        batch: usize,
        rl3_total_kpps: u64,
        backlog: usize,
        t3_consumer: T3Consumer,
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
        thread::sleep(Duration::from_millis(50));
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

    /// Spin all Socket-1 worker CPUs briefly so intel_cpufreq schedutil ramps to turbo (3.9 GHz).
    fn warmup_host_cpus(n_cores: usize, dur_ms: u64) {
        thread::scope(|s| {
            for &cpu in HOST_CPUS.iter().take(n_cores) {
                s.spawn(move || {
                    let _ = rt::pin_current_thread_cpu(cpu);
                    let t0 = Instant::now();
                    let mut x = 1u64;
                    while t0.elapsed() < Duration::from_millis(dur_ms) {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                        std::hint::black_box(x);
                    }
                });
            }
        });
    }

    #[inline(always)]
    fn push_credit_cell(
        lease: &Lease,
        bar4_cell_ptr: *mut u8,
        cell_seq: &mut u64,
        d0: u64,
        d1: u64,
        d2: u64,
        d3: u64,
        rpc_seq: u64,
        rpc_tsc: u64,
        rl3_kpps: u64,
    ) -> Result<(), Box<dyn Error>> {
        *cell_seq += 1;
        let s = *cell_seq;
        let done_0_1 = pack_pair(d0 as u32, d1 as u32);
        let done_2_3 = pack_pair(d2 as u32, d3 as u32);
        let cell = CreditCell {
            seq: s,
            done_0_1,
            done_2_3,
            rpc_seq,
            rpc_tsc,
            rl3_kpps,
            tag: credit_tag(s, done_0_1, done_2_3, rpc_seq, rpc_tsc, rl3_kpps),
            tail_seq: s,
        };
        lease.check()?;
        unsafe {
            movdir64b(bar4_cell_ptr, &cell);
            sfence();
        }
        Ok(())
    }

    struct VerifyCounters {
        bad: u64,
        torn: u64,
        partial_retries: u64,
    }

    #[inline(always)]
    fn try_read_verified(
        p: *const RxPkt,
        expected_ring_seq: u64,
        expected_tseq: &mut [u64; NUM_TENANTS],
        vc: &mut VerifyCounters,
        fast_mode: bool,
    ) -> Option<RxPkt> {
        let s0 = unsafe { ptr::read_volatile(&(*p).seq) };
        if s0 != expected_ring_seq {
            return None;
        }
        let mut st = unsafe { ptr::read_volatile(&(*p).tail_seq) };
        if st != expected_ring_seq {
            let mut resolved = false;
            for _ in 0..2000 {
                st = unsafe { ptr::read_volatile(&(*p).tail_seq) };
                if st == expected_ring_seq {
                    vc.partial_retries += 1;
                    resolved = true;
                    break;
                }
                std::hint::spin_loop();
            }
            if !resolved {
                vc.torn += 1;
                return None;
            }
        }
        std::sync::atomic::fence(Ordering::Acquire);
        let tenant_id = unsafe { (*p).tenant_id };
        let tenant_seq = unsafe { (*p).tenant_seq };
        let rpc_seq = unsafe { (*p).rpc_seq };
        let rpc_tsc = unsafe { (*p).rpc_tsc };
        let flags = unsafe { (*p).flags };
        let tag = unsafe { (*p).tag };

        let expect_tag = if fast_mode {
            fast_pkt_tag(expected_ring_seq, tenant_id, tenant_seq, rpc_seq)
        } else {
            pkt_tag(expected_ring_seq, tenant_id, tenant_seq, rpc_seq, rpc_tsc)
        };
        if tag != expect_tag {
            vc.torn += 1;
        } else if tenant_id as usize >= NUM_TENANTS {
            vc.bad += 1;
        } else {
            let tid = tenant_id as usize;
            if tenant_seq != expected_tseq[tid] {
                vc.bad += 1;
            }
            expected_tseq[tid] = tenant_seq + 1;
        }
        Some(RxPkt {
            seq: expected_ring_seq,
            tenant_id,
            tenant_seq,
            rpc_seq,
            rpc_tsc,
            flags,
            tag,
            tail_seq: st,
        })
    }

    fn emit_jsonl(f: &mut Option<std::fs::File>, line: &str) -> Result<(), Box<dyn Error>> {
        println!("{line}");
        if let Some(file) = f.as_mut() {
            writeln!(file, "{line}")?;
            file.flush()?;
        }
        Ok(())
    }

    struct WorkerState {
        shared_expected: u64,
        tenant_expected: [u64; NUM_TENANTS],
        expected_tseq: [u64; NUM_TENANTS],
        total_rx: [u64; NUM_TENANTS],
        meas_rx: [u64; NUM_TENANTS],
        vc: VerifyCounters,
        lat_us: Vec<f64>,
    }

    fn run_steady_mc(
        sc: &Scenario,
        mz_va: *mut u8,
        mz_iova: u64,
        slot: &LeasedSlot,
        bar4_base: *mut u8,
        ctrl: &mut TcpStream,
        ctrl_rd: &mut BufReader<TcpStream>,
        tsc_ghz: f64,
        warmup_s: f64,
        duration_s: f64,
        jsonl: &mut Option<std::fs::File>,
    ) -> Result<(), Box<dyn Error>> {
        let n_cores = sc.cores;
        let fast_mode = sc.batch > 1;
        let shared_ring = sc.mode == MODE_FLAT_FIFO || sc.mode == MODE_LOOM_SHARED_BP;

        unsafe { ptr::write_bytes(mz_va, 0, n_cores * CORE_SLICE_BYTES) };
        let resp = ctrl_cmd(
            ctrl,
            ctrl_rd,
            &format!(
                "START {mz_iova:#x} {} {} {} {} {}",
                sc.mode, sc.rl3_total_kpps, sc.backlog, n_cores, sc.batch
            ),
        )?;
        if resp != "OK" {
            return Err(format!("START {} failed: {resp}", sc.name).into());
        }

        let start_barrier = Arc::new(Barrier::new(n_cores));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mz_addr = mz_va as usize;
        let bar4_addr = bar4_base as usize;
        let lease_ref = slot.lease();
        lease_ref.check()?;
        let t_meas_global = Instant::now();
        let mut results: Vec<WorkerState> = Vec::with_capacity(n_cores);

        thread::scope(|scope| {
            let mut handles = Vec::with_capacity(n_cores);
            for c in 0..n_cores {
                let b = start_barrier.clone();
                let sf = stop_flag.clone();
                let cpu = HOST_CPUS[c];
                let rl_c = if sc.rl3_total_kpps == 0 {
                    0
                } else {
                    (sc.rl3_total_kpps / (n_cores as u64))
                        + if (c as u64) < (sc.rl3_total_kpps % (n_cores as u64)) {
                            1
                        } else {
                            0
                        }
                };
                let t3_interval_cyc: u64 = match sc.t3_consumer {
                    T3Consumer::SlowTotalKpps(tot_kpps) if tot_kpps > 0 => {
                        let per_core_pps = (tot_kpps as f64) * 1000.0 / (n_cores as f64);
                        ((tsc_ghz * 1e9) / per_core_pps).round() as u64
                    }
                    _ => 0,
                };
                let t3_consumer = sc.t3_consumer;
                let credit_batch: u64 = if fast_mode { 64 } else { 32 };
                let max_bulk_burst: usize = if fast_mode { 16 } else { 8 };

                handles.push(scope.spawn(move || -> WorkerState {
                    let _ = rt::pin_current_thread_cpu(cpu);
                    let my_mz = (mz_addr + c * CORE_SLICE_BYTES) as *mut u8;
                    let my_bar4 = (bar4_addr + c * BAR4_CORE_STRIDE) as *mut u8;

                    let mut shared_expected = 1u64;
                    let mut tenant_expected = [1u64; NUM_TENANTS];
                    let mut expected_tseq = [1u64; NUM_TENANTS];
                    let mut total_rx = [0u64; NUM_TENANTS];
                    let mut warmup_rx = [0u64; NUM_TENANTS];
                    let mut vc = VerifyCounters {
                        bad: 0,
                        torn: 0,
                        partial_retries: 0,
                    };

                    let mut cell_seq = 0u64;
                    let mut last_total_sent = 0u64;
                    let mut idle_iters = 0u64;
                    let mut rpc_seq = 0u64;
                    let mut rpc_tsc_cur = 0u64;
                    let mut rpc_inflight = false;
                    let mut lat_us: Vec<f64> = Vec::with_capacity(65536);

                    b.wait();
                    let t_begin = Instant::now();
                    let warmup_dur = Duration::from_secs_f64(warmup_s);
                    let meas_dur = Duration::from_secs_f64(duration_s);
                    let mut meas_start = t_begin;
                    let mut measuring = false;
                    let mut t3_next_tsc = rdtsc_after_loads();

                    loop {
                        if !measuring {
                            let now = Instant::now();
                            if now.duration_since(t_begin) >= warmup_dur {
                                measuring = true;
                                meas_start = now;
                                warmup_rx = total_rx;
                                lat_us.clear();
                            }
                        } else if c == 0 {
                            if meas_start.elapsed() >= meas_dur {
                                sf.store(true, Ordering::Release);
                                break;
                            }
                        } else if sf.load(Ordering::Acquire) {
                            break;
                        }

                        let mut progressed = false;

                        if shared_ring {
                            for _ in 0..max_bulk_burst {
                                let slot_idx = ((shared_expected - 1) as usize) & SHARED_MASK;
                                let p = unsafe { my_mz.add(slot_idx * 64) as *const RxPkt };
                                let s0 = unsafe { ptr::read_volatile(&(*p).seq) };
                                if s0 != shared_expected {
                                    break;
                                }
                                let tid = unsafe { ptr::read_volatile(&(*p).tenant_id) } as usize;
                                let can_consume = if tid == T3_NOISY {
                                    match t3_consumer {
                                        T3Consumer::Fast => true,
                                        T3Consumer::Stall => false,
                                        T3Consumer::SlowTotalKpps(_) => {
                                            rdtsc_after_loads() >= t3_next_tsc
                                        }
                                    }
                                } else {
                                    true
                                };
                                if !can_consume {
                                    break;
                                }
                                if let Some(pkt) = try_read_verified(
                                    p,
                                    shared_expected,
                                    &mut expected_tseq,
                                    &mut vc,
                                    fast_mode,
                                ) {
                                    let t = (pkt.tenant_id as usize).min(NUM_TENANTS - 1);
                                    total_rx[t] += 1;
                                    if t == T3_NOISY && t3_interval_cyc > 0 {
                                        let now_tsc = rdtsc_after_loads();
                                        t3_next_tsc = t3_next_tsc
                                            .saturating_add(t3_interval_cyc)
                                            .max(now_tsc);
                                    }
                                    if (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0 && pkt.rpc_tsc != 0 {
                                        let rtt_cyc =
                                            rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                                        if measuring && (c == 0 || lat_us.len() < 200_000) {
                                            lat_us.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                                        }
                                        rpc_inflight = false;
                                    }
                                    shared_expected += 1;
                                    progressed = true;
                                } else {
                                    break;
                                }
                            }
                        } else {
                            for tid in 0..NUM_TENANTS {
                                let max_burst = if tid == T0_RPC {
                                    4
                                } else if tid == T3_NOISY {
                                    match t3_consumer {
                                        T3Consumer::Fast => max_bulk_burst,
                                        T3Consumer::Stall => 0,
                                        T3Consumer::SlowTotalKpps(_) => 1,
                                    }
                                } else {
                                    max_bulk_burst
                                };
                                for _ in 0..max_burst {
                                    if tid == T3_NOISY {
                                        if let T3Consumer::SlowTotalKpps(_) = t3_consumer {
                                            if rdtsc_after_loads() < t3_next_tsc {
                                                break;
                                            }
                                        }
                                    }
                                    let exp = tenant_expected[tid];
                                    let slot_idx = ((exp - 1) as usize) & PER_TENANT_MASK;
                                    let p = unsafe {
                                        my_mz.add(tid * TENANT_RING_BYTES + slot_idx * 64)
                                            as *const RxPkt
                                    };
                                    if let Some(pkt) = try_read_verified(
                                        p,
                                        exp,
                                        &mut expected_tseq,
                                        &mut vc,
                                        fast_mode,
                                    ) {
                                        total_rx[tid] += 1;
                                        tenant_expected[tid] = exp + 1;
                                        progressed = true;
                                        if tid == T3_NOISY && t3_interval_cyc > 0 {
                                            let now_tsc = rdtsc_after_loads();
                                            t3_next_tsc = t3_next_tsc
                                                .saturating_add(t3_interval_cyc)
                                                .max(now_tsc);
                                        }
                                        if tid == T0_RPC
                                            && (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0
                                            && pkt.rpc_tsc != 0
                                        {
                                            let rtt_cyc =
                                                rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                                            if measuring && (c == 0 || lat_us.len() < 200_000) {
                                                lat_us
                                                    .push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                                            }
                                            rpc_inflight = false;
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                if tid != T0_RPC {
                                    let exp0 = tenant_expected[T0_RPC];
                                    let slot0 = ((exp0 - 1) as usize) & PER_TENANT_MASK;
                                    let p0 = unsafe { my_mz.add(slot0 * 64) as *const RxPkt };
                                    if let Some(pkt) = try_read_verified(
                                        p0,
                                        exp0,
                                        &mut expected_tseq,
                                        &mut vc,
                                        fast_mode,
                                    ) {
                                        total_rx[T0_RPC] += 1;
                                        tenant_expected[T0_RPC] = exp0 + 1;
                                        progressed = true;
                                        if (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0
                                            && pkt.rpc_tsc != 0
                                        {
                                            let rtt_cyc =
                                                rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                                            if measuring && (c == 0 || lat_us.len() < 200_000) {
                                                lat_us
                                                    .push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                                            }
                                            rpc_inflight = false;
                                        }
                                    }
                                }
                            }
                        }

                        if progressed {
                            idle_iters = 0;
                        } else {
                            idle_iters += 1;
                        }

                        let cur_total: u64 = if shared_ring {
                            shared_expected - 1
                        } else {
                            total_rx.iter().sum()
                        };
                        let need_credit = cur_total.wrapping_sub(last_total_sent) >= credit_batch
                            || (cur_total != last_total_sent && idle_iters >= 200);
                        if need_credit || !rpc_inflight {
                            if !rpc_inflight {
                                rpc_seq += 1;
                                rpc_tsc_cur = rdtsc_after_loads();
                                rpc_inflight = true;
                            }
                            let (d0, d1, d2, d3) = if shared_ring {
                                (shared_expected - 1, 0, 0, 0)
                            } else {
                                (total_rx[0], total_rx[1], total_rx[2], total_rx[3])
                            };
                            let _ = push_credit_cell(
                                lease_ref,
                                my_bar4,
                                &mut cell_seq,
                                d0,
                                d1,
                                d2,
                                d3,
                                rpc_seq,
                                rpc_tsc_cur,
                                rl_c,
                            );
                            last_total_sent = cur_total;
                            idle_iters = 0;
                        }
                    }

                    let meas_rx = [
                        total_rx[0].saturating_sub(warmup_rx[0]),
                        total_rx[1].saturating_sub(warmup_rx[1]),
                        total_rx[2].saturating_sub(warmup_rx[2]),
                        total_rx[3].saturating_sub(warmup_rx[3]),
                    ];
                    WorkerState {
                        shared_expected,
                        tenant_expected,
                        expected_tseq,
                        total_rx,
                        meas_rx,
                        vc,
                        lat_us,
                    }
                }));
            }
            for h in handles {
                results.push(h.join().unwrap());
            }
        });

        let elapsed = (t_meas_global.elapsed().as_secs_f64() - warmup_s).max(duration_s);

        // Stop card and fetch authoritative per-core sent counts
        let stats = ctrl_cmd(ctrl, ctrl_rd, "STOP")?;
        let mut sp = stats.split_whitespace();
        let _ = sp.next(); // "STATS"
        let n_resp: usize = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        if n_resp != n_cores {
            return Err(format!("STATS core count mismatch: {n_resp} != {n_cores}").into());
        }

        let mut card_sent_cores = vec![[0u64; NUM_TENANTS]; n_cores];
        let mut total_bar4_tears = 0u64;
        for c in 0..n_cores {
            for t in 0..NUM_TENANTS {
                card_sent_cores[c][t] = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            total_bar4_tears += sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }

        // Snapshot buffered T3 packets before post-STOP drain
        let mut t3_buffered_at_stop = 0u64;
        for c in 0..n_cores {
            t3_buffered_at_stop +=
                card_sent_cores[c][T3_NOISY].saturating_sub(results[c].total_rx[T3_NOISY]);
        }

        // Post-STOP full drain on every core to prove lost=0, bad=0, torn=0
        for c in 0..n_cores {
            let my_mz = unsafe { mz_va.add(c * CORE_SLICE_BYTES) };
            let st = &mut results[c];
            let cs = card_sent_cores[c];
            let drain_start = Instant::now();
            while drain_start.elapsed() < Duration::from_millis(500) {
                if st.total_rx == cs {
                    break;
                }
                if shared_ring {
                    let slot_idx = ((st.shared_expected - 1) as usize) & SHARED_MASK;
                    let p = unsafe { my_mz.add(slot_idx * 64) as *const RxPkt };
                    if let Some(pkt) = try_read_verified(
                        p,
                        st.shared_expected,
                        &mut st.expected_tseq,
                        &mut st.vc,
                        fast_mode,
                    ) {
                        let t = (pkt.tenant_id as usize).min(NUM_TENANTS - 1);
                        st.total_rx[t] += 1;
                        st.shared_expected += 1;
                    } else {
                        std::hint::spin_loop();
                    }
                } else {
                    let mut any = false;
                    for tid in 0..NUM_TENANTS {
                        if st.total_rx[tid] >= cs[tid] {
                            continue;
                        }
                        let exp = st.tenant_expected[tid];
                        let slot_idx = ((exp - 1) as usize) & PER_TENANT_MASK;
                        let p = unsafe {
                            my_mz.add(tid * TENANT_RING_BYTES + slot_idx * 64) as *const RxPkt
                        };
                        if try_read_verified(p, exp, &mut st.expected_tseq, &mut st.vc, fast_mode)
                            .is_some()
                        {
                            st.total_rx[tid] += 1;
                            st.tenant_expected[tid] = exp + 1;
                            any = true;
                        }
                    }
                    if !any {
                        std::hint::spin_loop();
                    }
                }
            }
        }

        let mut agg_meas = [0u64; NUM_TENANTS];
        let mut agg_card_sent = [0u64; NUM_TENANTS];
        let mut agg_total_rx = [0u64; NUM_TENANTS];
        let mut lost = 0u64;
        let mut bad = 0u64;
        let mut torn = 0u64;
        let mut partial_retries = 0u64;
        let mut all_lat: Vec<f64> = Vec::new();

        for c in 0..n_cores {
            for t in 0..NUM_TENANTS {
                agg_meas[t] += results[c].meas_rx[t];
                agg_card_sent[t] += card_sent_cores[c][t];
                agg_total_rx[t] += results[c].total_rx[t];
                lost += card_sent_cores[c][t].abs_diff(results[c].total_rx[t]);
            }
            bad += results[c].vc.bad;
            torn += results[c].vc.torn;
            partial_retries += results[c].vc.partial_retries;
            all_lat.extend_from_slice(&results[c].lat_us);
        }

        let mpps = [
            (agg_meas[0] as f64) / duration_s / 1e6,
            (agg_meas[1] as f64) / duration_s / 1e6,
            (agg_meas[2] as f64) / duration_s / 1e6,
            (agg_meas[3] as f64) / duration_s / 1e6,
        ];
        let total_mpps: f64 = mpps.iter().sum();
        let ratio_t1_t2 = if mpps[2] > 1e-6 {
            mpps[1] / mpps[2]
        } else {
            0.0
        };

        all_lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p50 = percentile(&all_lat, 0.50);
        let p99 = percentile(&all_lat, 0.99);
        let p999 = percentile(&all_lat, 0.999);

        let t3_mode_str = match sc.t3_consumer {
            T3Consumer::Fast => "fast".to_string(),
            T3Consumer::SlowTotalKpps(k) => format!("slow_{k}kpps"),
            T3Consumer::Stall => "stall".to_string(),
        };

        let line = format!(
            "{{\"kind\":\"run\",\"scenario\":\"{}\",\"cores\":{},\"batch\":{},\"mode\":{},\"shared_ring\":{},\"rl3_total_kpps\":{},\"t3_consumer\":\"{}\",\
\"elapsed_s\":{:.4},\"total_mpps\":{:.3},\"t0_mpps\":{:.3},\"t1_mpps\":{:.3},\"t2_mpps\":{:.3},\"t3_mpps\":{:.3},\
\"t1_t2_ratio\":{:.4},\"p50_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"rpc_samples\":{},\
\"card_sent\":[{},{},{},{}],\"total_rx\":[{},{},{},{}],\"t3_buffered_at_stop\":{},\
\"lost\":{},\"bad\":{},\"torn\":{},\"partial_retries\":{},\"bar4_tear_retries\":{}}}",
            sc.name,
            n_cores,
            sc.batch,
            sc.mode,
            shared_ring,
            sc.rl3_total_kpps,
            t3_mode_str,
            elapsed,
            total_mpps,
            mpps[0],
            mpps[1],
            mpps[2],
            mpps[3],
            ratio_t1_t2,
            p50,
            p99,
            p999,
            all_lat.len(),
            agg_card_sent[0],
            agg_card_sent[1],
            agg_card_sent[2],
            agg_card_sent[3],
            agg_total_rx[0],
            agg_total_rx[1],
            agg_total_rx[2],
            agg_total_rx[3],
            t3_buffered_at_stop,
            lost,
            bad,
            torn,
            partial_retries,
            total_bar4_tears,
        );
        emit_jsonl(jsonl, &line)?;
        Ok(())
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        if !has_movdir64b() {
            return Err("CPU lacks MOVDIR64B".into());
        }
        rt::pin_current_thread_cpu(HOST_CPUS[0])?;
        let tsc_ghz = calibrate_tsc_ghz();

        let (eal, _) = Eal::init(
            [
                "mrv346_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv346",
            ]
            .map(String::from),
        )?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv346_host_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let _ = rt::lock_all_memory();

        let lease = Lease::acquire(&format!("{}:7526", args.card))?;
        let slot = lease.map_slot("/sys/bus/pci/devices/0000:99:00.0/resource4")?;
        let bar4_base = slot.as_ptr();

        let mut ctrl = TcpStream::connect((args.card.as_str(), CTRL_PORT))?;
        let mut ctrl_rd = BufReader::new(ctrl.try_clone()?);

        let mut jsonl_file = match &args.jsonl {
            Some(p) => Some(OpenOptions::new().create(true).truncate(true).write(true).open(p)?),
            None => None,
        };

        let bench_resp = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "BENCH")?;
        let mut bp = bench_resp.split_whitespace();
        let _ = bp.next();
        let fifo_ns: f64 = bp.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let loom_wrr_ns: f64 = bp.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let loom_full_ns: f64 = bp.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let card_workers: usize = bp.next().and_then(|s| s.parse().ok()).unwrap_or(1);

        let bench_line = format!(
            "{{\"kind\":\"microbench\",\"tsc_ghz\":{tsc_ghz:.4},\"card_workers\":{card_workers},\
\"fifo_ns\":{fifo_ns:.3},\"fifo_cycles\":{:.2},\
\"loom_wrr_ns\":{loom_wrr_ns:.3},\"loom_wrr_cycles\":{:.2},\
\"loom_full_ns\":{loom_full_ns:.3},\"loom_full_cycles\":{:.2}}}",
            fifo_ns * CN106_CORE_GHZ,
            loom_wrr_ns * CN106_CORE_GHZ,
            loom_full_ns * CN106_CORE_GHZ,
        );
        emit_jsonl(&mut jsonl_file, &bench_line)?;

        if args.multicore {
            // Ramp all 8 Socket-1 host cores out of idle schedutil before measuring
            warmup_host_cpus(card_workers.min(MAX_CORES), 1200);
            let b = args.batch.clamp(2, 16);

            let scenarios = [
                // Core-scaling sweep (1, 2, 4, 8 cores): Loom SP+WRR (3:1:1) & Loom Full (RL=4 Mpps)
                Scenario {
                    name: "mc1_loom_sp_wrr",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 1,
                    batch: b,
                    rl3_total_kpps: 0,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc2_loom_sp_wrr",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 2,
                    batch: b,
                    rl3_total_kpps: 0,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc4_loom_sp_wrr",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 4,
                    batch: b,
                    rl3_total_kpps: 0,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc8_loom_sp_wrr",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 0,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc1_loom_full_rl4",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 1,
                    batch: b,
                    rl3_total_kpps: 4000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc2_loom_full_rl4",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 2,
                    batch: b,
                    rl3_total_kpps: 4000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc4_loom_full_rl4",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 4,
                    batch: b,
                    rl3_total_kpps: 4000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc8_loom_full_rl4",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 4000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                // 8-core full policy & backpressure isolation matrix
                Scenario {
                    name: "mc8_unloaded",
                    mode: MODE_UNLOADED,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 0,
                    backlog: 0,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc8_flat_fifo",
                    mode: MODE_FLAT_FIFO,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 0,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc8_loom_full_rl10",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 10000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "mc8_shared_bp_slow_t3",
                    mode: MODE_LOOM_SHARED_BP,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 10000,
                    backlog: 256,
                    t3_consumer: T3Consumer::SlowTotalKpps(2000),
                },
                Scenario {
                    name: "mc8_loom_bp_slow_t3",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 10000,
                    backlog: 256,
                    t3_consumer: T3Consumer::SlowTotalKpps(2000),
                },
                Scenario {
                    name: "mc8_shared_bp_stall_t3",
                    mode: MODE_LOOM_SHARED_BP,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 10000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Stall,
                },
                Scenario {
                    name: "mc8_loom_bp_stall_t3",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 8,
                    batch: b,
                    rl3_total_kpps: 10000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Stall,
                },
            ];

            for sc in &scenarios {
                if sc.cores > card_workers {
                    continue;
                }
                run_steady_mc(
                    sc,
                    mz_va,
                    mz_iova,
                    &slot,
                    bar4_base,
                    &mut ctrl,
                    &mut ctrl_rd,
                    tsc_ghz,
                    args.warmup_s,
                    args.duration_s,
                    &mut jsonl_file,
                )?;
            }
        } else {
            let scenarios = [
                Scenario {
                    name: "unloaded",
                    mode: MODE_UNLOADED,
                    cores: 1,
                    batch: 1,
                    rl3_total_kpps: 0,
                    backlog: 0,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "flat_fifo",
                    mode: MODE_FLAT_FIFO,
                    cores: 1,
                    batch: 1,
                    rl3_total_kpps: 0,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "loom_sp_wrr",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 1,
                    batch: 1,
                    rl3_total_kpps: 0,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
                Scenario {
                    name: "loom_full_rl2",
                    mode: MODE_LOOM_PER_TENANT,
                    cores: 1,
                    batch: 1,
                    rl3_total_kpps: 2000,
                    backlog: 256,
                    t3_consumer: T3Consumer::Fast,
                },
            ];
            for sc in &scenarios {
                run_steady_mc(
                    sc,
                    mz_va,
                    mz_iova,
                    &slot,
                    bar4_base,
                    &mut ctrl,
                    &mut ctrl_rd,
                    tsc_ghz,
                    args.warmup_s,
                    args.duration_s,
                    &mut jsonl_file,
                )?;
            }
        }

        let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        drop(slot);
        drop(lease);
        Ok(())
    }
}
