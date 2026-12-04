//! MRV-346 x86_64 Host Driver for Real 100GbE E2E Loom Experiment:
//! Runs 4 pinned Socket-1 host threads (cpu40..43) receiving real 100GbE traffic
//! pushed from CN106 NIX0 via Loom + PushIO PEM0 WC, verifying every packet
//! (lost=0, bad=0, torn=0), immediately echoing T0 RPCs + per-tenant credits via
//! BAR4 MOVDIR64B back to CN106 NIX0 TX -> mercury CX-5.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv346_e2e_host runs on the x86_64 host");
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::Parser;
    use dpdk::{Eal, Memzone, rdtsc_after_loads};
    use mrv346::{
        BAR4_CORE_STRIDE, CORE_SLICE_BYTES, CreditCell, E2E_CORES, E2E_CTRL_PORT,
        FLAG_HIGH_PRIO_RPC, HOST_MZ_BYTES, MODE_FLAT_FIFO, MODE_LOOM_PER_TENANT,
        MODE_LOOM_SHARED_BP, MODE_UNLOADED, NUM_TENANTS, PER_TENANT_MASK, RxPkt, SHARED_MASK,
        T0_RPC, T3_NOISY, TENANT_RING_BYTES, credit_tag, fast_pkt_tag, pack_pair,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt;

    const HOST_CPUS: [usize; E2E_CORES] = [40, 41, 42, 43];

    #[derive(Parser, Debug)]
    #[command(about = "MRV-346 100GbE E2E host worker")]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long)]
        scenario: String,
        /// Mode: unloaded | flat_fifo | loom_per_tenant | loom_shared_bp
        #[arg(long)]
        mode: String,
        #[arg(long, default_value_t = 32000)]
        be_cap_kpps: u64,
        #[arg(long, default_value_t = 0)]
        rl3_kpps: u64,
        #[arg(long, default_value_t = 8)]
        batch: usize,
        /// T3 consumer: fast | slow:<total_kpps> | stall
        #[arg(long, default_value = "fast")]
        t3_consumer: String,
        #[arg(long, default_value_t = 0.8)]
        warmup_s: f64,
        #[arg(long, default_value_t = 2.0)]
        duration_s: f64,
        /// Send QUIT to card after this run
        #[arg(long, default_value_t = false)]
        quit_card: bool,
    }

    #[derive(Clone, Copy)]
    enum T3Consumer {
        Fast,
        SlowTotalKpps(u64),
        Stall,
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

    fn warmup_host_cpus(dur_ms: u64) {
        thread::scope(|s| {
            for &cpu in &HOST_CPUS {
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
            rl3_kpps: 0,
            tag: credit_tag(s, done_0_1, done_2_3, rpc_seq, rpc_tsc, 0),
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

        let expect_tag = fast_pkt_tag(expected_ring_seq, tenant_id, tenant_seq, rpc_seq);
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

    struct WorkerState {
        shared_expected: u64,
        tenant_expected: [u64; NUM_TENANTS],
        expected_tseq: [u64; NUM_TENANTS],
        total_rx: [u64; NUM_TENANTS],
        meas_rx: [u64; NUM_TENANTS],
        vc: VerifyCounters,
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        if !has_movdir64b() {
            return Err("CPU lacks MOVDIR64B".into());
        }
        let mode = match args.mode.as_str() {
            "unloaded" => MODE_UNLOADED,
            "flat_fifo" => MODE_FLAT_FIFO,
            "loom_per_tenant" => MODE_LOOM_PER_TENANT,
            "loom_shared_bp" => MODE_LOOM_SHARED_BP,
            other => return Err(format!("unknown mode {other}").into()),
        };
        let t3_consumer = if args.t3_consumer == "fast" {
            T3Consumer::Fast
        } else if args.t3_consumer == "stall" {
            T3Consumer::Stall
        } else if let Some(rest) = args.t3_consumer.strip_prefix("slow:") {
            T3Consumer::SlowTotalKpps(rest.parse()?)
        } else {
            return Err(format!("unknown t3_consumer {}", args.t3_consumer).into());
        };

        rt::pin_current_thread_cpu(HOST_CPUS[0])?;
        warmup_host_cpus(400);
        let tsc_ghz = calibrate_tsc_ghz();

        let (eal, _) = Eal::init(
            [
                "mrv346_e2e_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv346e2e",
            ]
            .map(String::from),
        )?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv346_e2e_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, E2E_CORES * CORE_SLICE_BYTES) };
        let _ = rt::lock_all_memory();

        let lease = Lease::acquire(&format!("{}:7526", args.card))?;
        let slot = lease.map_slot("/sys/bus/pci/devices/0000:99:00.0/resource4")?;
        let bar4_base = slot.as_ptr();
        let lease_ref = slot.lease();
        lease_ref.check()?;

        let mut ctrl = TcpStream::connect((args.card.as_str(), E2E_CTRL_PORT))?;
        let mut ctrl_rd = BufReader::new(ctrl.try_clone()?);

        let resp = ctrl_cmd(
            &mut ctrl,
            &mut ctrl_rd,
            &format!(
                "START {mz_iova:#x} {mode} {} {} {}",
                args.be_cap_kpps, args.rl3_kpps, args.batch
            ),
        )?;
        if resp != "OK" {
            return Err(format!("START failed: {resp}").into());
        }

        // Signal orchestrator that saturn host + CN106 NIX0 are armed and polling
        eprintln!("E2E_HOST_READY");

        let shared_ring = mode == MODE_FLAT_FIFO || mode == MODE_LOOM_SHARED_BP;
        let start_barrier = Arc::new(Barrier::new(E2E_CORES));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mz_addr = mz_va as usize;
        let bar4_addr = bar4_base as usize;

        let mut results: Vec<WorkerState> = Vec::with_capacity(E2E_CORES);
        thread::scope(|scope| {
            let mut handles = Vec::with_capacity(E2E_CORES);
            for c in 0..E2E_CORES {
                let b = start_barrier.clone();
                let sf = stop_flag.clone();
                let cpu = HOST_CPUS[c];
                let t3_interval_cyc: u64 = match t3_consumer {
                    T3Consumer::SlowTotalKpps(tot_kpps) if tot_kpps > 0 => {
                        let per_core_pps = (tot_kpps as f64) * 1000.0 / (E2E_CORES as f64);
                        ((tsc_ghz * 1e9) / per_core_pps).round() as u64
                    }
                    _ => 0,
                };
                let warmup_s = args.warmup_s;
                let duration_s = args.duration_s;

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
                    let mut last_rpc_seq = 0u64;
                    let mut last_rpc_tsc = 0u64;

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
                        let mut got_t0 = false;

                        if shared_ring {
                            for _ in 0..16 {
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
                                ) {
                                    let t = (pkt.tenant_id as usize).min(NUM_TENANTS - 1);
                                    total_rx[t] += 1;
                                    if t == T3_NOISY && t3_interval_cyc > 0 {
                                        let now_tsc = rdtsc_after_loads();
                                        t3_next_tsc = t3_next_tsc
                                            .saturating_add(t3_interval_cyc)
                                            .max(now_tsc);
                                    }
                                    if (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0
                                        && pkt.rpc_seq > last_rpc_seq
                                    {
                                        last_rpc_seq = pkt.rpc_seq;
                                        last_rpc_tsc = pkt.rpc_tsc;
                                        got_t0 = true;
                                    }
                                    shared_expected += 1;
                                    progressed = true;
                                    if got_t0 {
                                        break;
                                    }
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
                                        T3Consumer::Fast => 16,
                                        T3Consumer::Stall => 0,
                                        T3Consumer::SlowTotalKpps(_) => 1,
                                    }
                                } else {
                                    16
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
                                    if let Some(pkt) =
                                        try_read_verified(p, exp, &mut expected_tseq, &mut vc)
                                    {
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
                                            && pkt.rpc_seq > last_rpc_seq
                                        {
                                            last_rpc_seq = pkt.rpc_seq;
                                            last_rpc_tsc = pkt.rpc_tsc;
                                            got_t0 = true;
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                if tid != T0_RPC {
                                    let exp0 = tenant_expected[T0_RPC];
                                    let slot0 = ((exp0 - 1) as usize) & PER_TENANT_MASK;
                                    let p0 = unsafe { my_mz.add(slot0 * 64) as *const RxPkt };
                                    if let Some(pkt) =
                                        try_read_verified(p0, exp0, &mut expected_tseq, &mut vc)
                                    {
                                        total_rx[T0_RPC] += 1;
                                        tenant_expected[T0_RPC] = exp0 + 1;
                                        progressed = true;
                                        if (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0
                                            && pkt.rpc_seq > last_rpc_seq
                                        {
                                            last_rpc_seq = pkt.rpc_seq;
                                            last_rpc_tsc = pkt.rpc_tsc;
                                            got_t0 = true;
                                        }
                                    }
                                }
                                if got_t0 {
                                    break;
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
                        let need_credit = got_t0
                            || cur_total.wrapping_sub(last_total_sent) >= 32
                            || (cur_total != last_total_sent && idle_iters >= 200);
                        if need_credit {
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
                                last_rpc_seq,
                                last_rpc_tsc,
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
                    }
                }));
            }
            for h in handles {
                results.push(h.join().unwrap());
            }
        });

        let stats = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
        let mut sp = stats.split_whitespace();
        let _ = sp.next(); // "STATS"
        let n_resp: usize = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let eth_imissed: u64 = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let eth_ierrors: u64 = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let eth_oerrors: u64 = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let eth_rx_pkts: u64 = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let eth_tx_pkts: u64 = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut nic_q_drop = [0u64; NUM_TENANTS];
        for qd in &mut nic_q_drop {
            *qd = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }

        let mut card_sent_cores = vec![[0u64; NUM_TENANTS]; n_resp];
        let mut total_bar4_tears = 0u64;
        for c in 0..n_resp {
            for t in 0..NUM_TENANTS {
                card_sent_cores[c][t] = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            total_bar4_tears += sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }

        let mut t3_buffered_at_stop = 0u64;
        for c in 0..E2E_CORES {
            t3_buffered_at_stop +=
                card_sent_cores[c][T3_NOISY].saturating_sub(results[c].total_rx[T3_NOISY]);
        }

        // Post-STOP full drain on all 4 cores -> prove lost=0, bad=0, torn=0 on PushIO!
        for c in 0..E2E_CORES {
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
                    if let Some(pkt) =
                        try_read_verified(p, st.shared_expected, &mut st.expected_tseq, &mut st.vc)
                    {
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
                        if try_read_verified(p, exp, &mut st.expected_tseq, &mut st.vc).is_some() {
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
        for c in 0..E2E_CORES {
            for t in 0..NUM_TENANTS {
                agg_meas[t] += results[c].meas_rx[t];
                agg_card_sent[t] += card_sent_cores[c][t];
                agg_total_rx[t] += results[c].total_rx[t];
                lost += card_sent_cores[c][t].abs_diff(results[c].total_rx[t]);
            }
            bad += results[c].vc.bad;
            torn += results[c].vc.torn;
            partial_retries += results[c].vc.partial_retries;
        }

        let mpps = [
            (agg_meas[0] as f64) / args.duration_s / 1e6,
            (agg_meas[1] as f64) / args.duration_s / 1e6,
            (agg_meas[2] as f64) / args.duration_s / 1e6,
            (agg_meas[3] as f64) / args.duration_s / 1e6,
        ];
        let total_mpps: f64 = mpps.iter().sum();
        let ratio_t1_t2 = if mpps[2] > 1e-6 {
            mpps[1] / mpps[2]
        } else {
            0.0
        };

        println!(
            "{{\"kind\":\"host_e2e\",\"scenario\":\"{}\",\"mode\":\"{}\",\"cores\":{E2E_CORES},\"batch\":{},\
\"be_cap_kpps\":{},\"rl3_kpps\":{},\"t3_consumer\":\"{}\",\"duration_s\":{:.3},\
\"total_mpps\":{:.3},\"t0_mpps\":{:.3},\"t1_mpps\":{:.3},\"t2_mpps\":{:.3},\"t3_mpps\":{:.3},\
\"t1_t2_ratio\":{:.4},\"eth_rx_pkts\":{eth_rx_pkts},\"eth_tx_pkts\":{eth_tx_pkts},\
\"eth_imissed\":{eth_imissed},\"eth_ierrors\":{eth_ierrors},\"eth_oerrors\":{eth_oerrors},\
\"nic_q_drop\":[{},{},{},{}],\"card_sent\":[{},{},{},{}],\"total_rx\":[{},{},{},{}],\
\"t3_buffered_at_stop\":{t3_buffered_at_stop},\"lost\":{lost},\"bad\":{bad},\"torn\":{torn},\
\"partial_retries\":{partial_retries},\"bar4_tear_retries\":{total_bar4_tears}}}",
            args.scenario,
            args.mode,
            args.batch,
            args.be_cap_kpps,
            args.rl3_kpps,
            args.t3_consumer,
            args.duration_s,
            total_mpps,
            mpps[0],
            mpps[1],
            mpps[2],
            mpps[3],
            ratio_t1_t2,
            nic_q_drop[0],
            nic_q_drop[1],
            nic_q_drop[2],
            nic_q_drop[3],
            agg_card_sent[0],
            agg_card_sent[1],
            agg_card_sent[2],
            agg_card_sent[3],
            agg_total_rx[0],
            agg_total_rx[1],
            agg_total_rx[2],
            agg_total_rx[3],
        );

        if args.quit_card {
            let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        }
        drop(slot);
        drop(lease);
        Ok(())
    }
}
