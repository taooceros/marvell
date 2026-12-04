//! MRV-346 x86_64 host-side driver:
//! Drives and verifies Loom (NSDI'19) hierarchical scheduling (Strict Priority +
//! WRR 3:1:1 + Token-Bucket Rate Limit) + PushIO per-tenant credit backpressure
//! vs flat FIFO and shared-ring backpressure on CN106, plus a 4-phase dynamic timeline.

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
    use std::time::{Duration, Instant};

    use clap::Parser;
    use dpdk::{Eal, Memzone, rdtsc_after_loads};
    use mrv346::{
        CTRL_PORT, CreditCell, FLAG_HIGH_PRIO_RPC, HOST_MZ_BYTES, MODE_FLAT_FIFO,
        MODE_LOOM_PER_TENANT, MODE_LOOM_SHARED_BP, MODE_UNLOADED, NUM_TENANTS, PER_TENANT_MASK,
        RxPkt, SHARED_MASK, T0_RPC, T3_NOISY, TENANT_RING_BYTES, credit_tag, pack_pair, pkt_tag,
    };
    use testbed::lease::{Lease, LeasedSlot};
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt;

    const MEASURED_CPU: usize = 40;
    const CN106_CORE_GHZ: f64 = 2.5;

    #[derive(Parser, Debug)]
    #[command(about = "MRV-346 host driver (Loom hierarchical scheduling + PushIO credit backpressure)")]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long, default_value_t = 0.5)]
        warmup_s: f64,
        #[arg(long, default_value_t = 2.0)]
        duration_s: f64,
        #[arg(long)]
        jsonl: Option<String>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum T3Consumer {
        Fast,
        SlowKpps(u64),
        Stall,
    }

    struct Scenario {
        name: &'static str,
        mode: u64,
        rl3_kpps: u64,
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

    #[inline(always)]
    fn push_credit_cell(
        slot: &LeasedSlot,
        bar4_base: *mut u8,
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
        slot.check()?;
        unsafe {
            movdir64b(bar4_base, &cell);
            sfence();
        }
        Ok(())
    }

    struct VerifyCounters {
        bad: u64,
        torn: u64,
        partial_retries: u64,
    }

    /// Reads and verifies one packet at `p` expecting `seq == expected_ring_seq`.
    /// Returns `Some(pkt)` if ready (and advances counters); `None` if not yet written.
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
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        let tenant_id = unsafe { (*p).tenant_id };
        let tenant_seq = unsafe { (*p).tenant_seq };
        let rpc_seq = unsafe { (*p).rpc_seq };
        let rpc_tsc = unsafe { (*p).rpc_tsc };
        let flags = unsafe { (*p).flags };
        let tag = unsafe { (*p).tag };

        let expect_tag = pkt_tag(expected_ring_seq, tenant_id, tenant_seq, rpc_seq, rpc_tsc);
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

    fn run_steady(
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
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let resp = ctrl_cmd(
            ctrl,
            ctrl_rd,
            &format!("START {mz_iova:#x} {} {} {}", sc.mode, sc.rl3_kpps, sc.backlog),
        )?;
        if resp != "OK" {
            return Err(format!("START {} failed: {resp}", sc.name).into());
        }

        let shared_ring = sc.mode == MODE_FLAT_FIFO || sc.mode == MODE_LOOM_SHARED_BP;
        let warmup_dur = Duration::from_secs_f64(warmup_s);
        let meas_dur = Duration::from_secs_f64(duration_s);
        let t_begin = Instant::now();
        let mut meas_start = Instant::now();
        let mut measuring = false;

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
        let mut lat_us: Vec<f64> = Vec::with_capacity(131072);

        let t3_interval_cyc: u64 = match sc.t3_consumer {
            T3Consumer::SlowKpps(kpps) if kpps > 0 => {
                ((tsc_ghz * 1e9) / ((kpps as f64) * 1000.0)).round() as u64
            }
            _ => 0,
        };
        let mut t3_next_tsc: u64 = rdtsc_after_loads();

        loop {
            let now = Instant::now();
            if !measuring && now.duration_since(t_begin) >= warmup_dur {
                measuring = true;
                meas_start = now;
                warmup_rx = total_rx;
                lat_us.clear();
            }
            if measuring && now.duration_since(meas_start) >= meas_dur {
                break;
            }

            let mut progressed = false;

            if shared_ring {
                let slot_idx = ((shared_expected - 1) as usize) & SHARED_MASK;
                let p = unsafe { mz_va.add(slot_idx * 64) as *const RxPkt };
                let s0 = unsafe { ptr::read_volatile(&(*p).seq) };
                if s0 == shared_expected {
                    let tid = unsafe { ptr::read_volatile(&(*p).tenant_id) } as usize;
                    let can_consume = if tid == T3_NOISY {
                        match sc.t3_consumer {
                            T3Consumer::Fast => true,
                            T3Consumer::Stall => false,
                            T3Consumer::SlowKpps(_) => rdtsc_after_loads() >= t3_next_tsc,
                        }
                    } else {
                        true
                    };
                    if can_consume {
                        if let Some(pkt) =
                            try_read_verified(p, shared_expected, &mut expected_tseq, &mut vc)
                        {
                            let t = (pkt.tenant_id as usize).min(NUM_TENANTS - 1);
                            total_rx[t] += 1;
                            if t == T3_NOISY && t3_interval_cyc > 0 {
                                let now_tsc = rdtsc_after_loads();
                                t3_next_tsc = t3_next_tsc
                                    .saturating_add(t3_interval_cyc)
                                    .max(now_tsc);
                            }
                            if (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0 && pkt.rpc_tsc != 0 {
                                let rtt_cyc = rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                                if measuring {
                                    lat_us.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                                }
                                rpc_inflight = false;
                            }
                            shared_expected += 1;
                            progressed = true;
                        }
                    }
                }
            } else {
                // Per-tenant PushIO rings: drain ready bursts per tenant (up to 64/pass)
                // while polling T0 high-priority RPC between bulk tenants so host polling
                // never imposes artificial 1:1:1 backpressure on healthy tenants.
                for tid in 0..NUM_TENANTS {
                    let max_burst = if tid == T0_RPC {
                        4
                    } else if tid == T3_NOISY {
                        match sc.t3_consumer {
                            T3Consumer::Fast => 8,
                            T3Consumer::Stall => 0,
                            T3Consumer::SlowKpps(_) => 1,
                        }
                    } else {
                        8
                    };
                    for _ in 0..max_burst {
                        if tid == T3_NOISY {
                            if let T3Consumer::SlowKpps(_) = sc.t3_consumer {
                                if rdtsc_after_loads() < t3_next_tsc {
                                    break;
                                }
                            }
                        }
                        let exp = tenant_expected[tid];
                        let slot_idx = ((exp - 1) as usize) & PER_TENANT_MASK;
                        let p = unsafe {
                            mz_va.add(tid * TENANT_RING_BYTES + slot_idx * 64) as *const RxPkt
                        };
                        if let Some(pkt) = try_read_verified(p, exp, &mut expected_tseq, &mut vc) {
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
                                let rtt_cyc = rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                                if measuring {
                                    lat_us.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                                }
                                rpc_inflight = false;
                            }
                        } else {
                            break;
                        }
                    }
                    // Re-check T0 RPC promptly after draining a bulk tenant ring
                    if tid != T0_RPC {
                        let exp0 = tenant_expected[T0_RPC];
                        let slot0 = ((exp0 - 1) as usize) & PER_TENANT_MASK;
                        let p0 = unsafe { mz_va.add(slot0 * 64) as *const RxPkt };
                        if let Some(pkt) = try_read_verified(p0, exp0, &mut expected_tseq, &mut vc)
                        {
                            total_rx[T0_RPC] += 1;
                            tenant_expected[T0_RPC] = exp0 + 1;
                            progressed = true;
                            if (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0 && pkt.rpc_tsc != 0 {
                                let rtt_cyc = rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                                if measuring {
                                    lat_us.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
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
            let need_credit = cur_total.wrapping_sub(last_total_sent) >= 32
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
                push_credit_cell(
                    slot,
                    bar4_base,
                    &mut cell_seq,
                    d0,
                    d1,
                    d2,
                    d3,
                    rpc_seq,
                    rpc_tsc_cur,
                    sc.rl3_kpps,
                )?;
                last_total_sent = cur_total;
                idle_iters = 0;
            }
        }

        let elapsed = meas_start.elapsed().as_secs_f64();
        let meas_rx = [
            total_rx[0].saturating_sub(warmup_rx[0]),
            total_rx[1].saturating_sub(warmup_rx[1]),
            total_rx[2].saturating_sub(warmup_rx[2]),
            total_rx[3].saturating_sub(warmup_rx[3]),
        ];

        // Stop card and fetch authoritative per-tenant sent counts
        let stats = ctrl_cmd(ctrl, ctrl_rd, "STOP")?;
        let mut sp = stats.split_whitespace();
        let _ = sp.next(); // "STATS"
        let mut card_sent = [0u64; NUM_TENANTS];
        for s in &mut card_sent {
            *s = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }
        let bar4_tears: u64 = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let buffered_at_stop = [
            card_sent[0].saturating_sub(total_rx[0]),
            card_sent[1].saturating_sub(total_rx[1]),
            card_sent[2].saturating_sub(total_rx[2]),
            card_sent[3].saturating_sub(total_rx[3]),
        ];
        let t3_buffered_at_stop = buffered_at_stop[T3_NOISY];

        // Post-STOP full drain (including stalled T3) to prove lost=0, bad=0, torn=0
        let drain_start = Instant::now();
        while drain_start.elapsed() < Duration::from_millis(500) {
            if total_rx == card_sent {
                break;
            }
            if shared_ring {
                let slot_idx = ((shared_expected - 1) as usize) & SHARED_MASK;
                let p = unsafe { mz_va.add(slot_idx * 64) as *const RxPkt };
                if let Some(pkt) =
                    try_read_verified(p, shared_expected, &mut expected_tseq, &mut vc)
                {
                    let t = (pkt.tenant_id as usize).min(NUM_TENANTS - 1);
                    total_rx[t] += 1;
                    shared_expected += 1;
                } else {
                    std::hint::spin_loop();
                }
            } else {
                let mut any = false;
                for tid in 0..NUM_TENANTS {
                    if total_rx[tid] >= card_sent[tid] {
                        continue;
                    }
                    let exp = tenant_expected[tid];
                    let slot_idx = ((exp - 1) as usize) & PER_TENANT_MASK;
                    let p = unsafe {
                        mz_va.add(tid * TENANT_RING_BYTES + slot_idx * 64) as *const RxPkt
                    };
                    if try_read_verified(p, exp, &mut expected_tseq, &mut vc).is_some() {
                        total_rx[tid] += 1;
                        tenant_expected[tid] = exp + 1;
                        any = true;
                    }
                }
                if !any {
                    std::hint::spin_loop();
                }
            }
        }

        let mut lost = 0u64;
        for t in 0..NUM_TENANTS {
            lost += card_sent[t].abs_diff(total_rx[t]);
        }

        let mpps = [
            (meas_rx[0] as f64) / elapsed / 1e6,
            (meas_rx[1] as f64) / elapsed / 1e6,
            (meas_rx[2] as f64) / elapsed / 1e6,
            (meas_rx[3] as f64) / elapsed / 1e6,
        ];
        let total_mpps: f64 = mpps.iter().sum();
        let ratio_t1_t2 = if mpps[2] > 1e-6 {
            mpps[1] / mpps[2]
        } else {
            0.0
        };

        lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p50 = percentile(&lat_us, 0.50);
        let p99 = percentile(&lat_us, 0.99);
        let p999 = percentile(&lat_us, 0.999);

        let t3_mode_str = match sc.t3_consumer {
            T3Consumer::Fast => "fast".to_string(),
            T3Consumer::SlowKpps(k) => format!("slow_{k}kpps"),
            T3Consumer::Stall => "stall".to_string(),
        };

        let line = format!(
            "{{\"kind\":\"run\",\"scenario\":\"{}\",\"mode\":{},\"shared_ring\":{},\"rl3_kpps\":{},\"t3_consumer\":\"{}\",\
\"elapsed_s\":{:.4},\"total_mpps\":{:.3},\"t0_mpps\":{:.3},\"t1_mpps\":{:.3},\"t2_mpps\":{:.3},\"t3_mpps\":{:.3},\
\"t1_t2_ratio\":{:.4},\"p50_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"rpc_samples\":{},\
\"card_sent\":[{},{},{},{}],\"total_rx\":[{},{},{},{}],\"buffered_at_stop\":[{},{},{},{}],\"t3_buffered_at_stop\":{},\
\"lost\":{},\"bad\":{},\"torn\":{},\"partial_retries\":{},\"bar4_tear_retries\":{}}}",
            sc.name,
            sc.mode,
            shared_ring,
            sc.rl3_kpps,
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
            lat_us.len(),
            card_sent[0],
            card_sent[1],
            card_sent[2],
            card_sent[3],
            total_rx[0],
            total_rx[1],
            total_rx[2],
            total_rx[3],
            buffered_at_stop[0],
            buffered_at_stop[1],
            buffered_at_stop[2],
            buffered_at_stop[3],
            t3_buffered_at_stop,
            lost,
            vc.bad,
            vc.torn,
            vc.partial_retries,
            bar4_tears,
        );
        emit_jsonl(jsonl, &line)?;
        Ok(())
    }

    /// 4-second dynamic phase timeline (80 bins × 50 ms):
    ///   [0.0, 1.0) s: Loom SP + WRR(3:1:1) + T3 RL=2.0 Mpps (normal)
    ///   [1.0, 2.0) s: T3 host consumer stalls (0 Mpps drain) -> PushIO credit backpressure isolates T0/T1/T2
    ///   [2.0, 3.0) s: T3 host consumer recovers -> seamless resume at 2.0 Mpps with 0 loss
    ///   [3.0, 4.0) s: T3 RL lifted (0 = unlimited) -> WRR 3:1:1 gives T3 == T2
    fn run_timeline(
        mz_va: *mut u8,
        mz_iova: u64,
        slot: &LeasedSlot,
        bar4_base: *mut u8,
        ctrl: &mut TcpStream,
        ctrl_rd: &mut BufReader<TcpStream>,
        tsc_ghz: f64,
        jsonl: &mut Option<std::fs::File>,
    ) -> Result<(), Box<dyn Error>> {
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let resp = ctrl_cmd(
            ctrl,
            ctrl_rd,
            &format!("START {mz_iova:#x} {} 2000 256", MODE_LOOM_PER_TENANT),
        )?;
        if resp != "OK" {
            return Err(format!("START timeline failed: {resp}").into());
        }

        let mut tenant_expected = [1u64; NUM_TENANTS];
        let mut expected_tseq = [1u64; NUM_TENANTS];
        let mut total_rx = [0u64; NUM_TENANTS];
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

        // Short 0.25 s warmup before t=0
        let warm_start = Instant::now();
        while warm_start.elapsed() < Duration::from_millis(250) {
            for tid in 0..NUM_TENANTS {
                for _ in 0..64 {
                    let exp = tenant_expected[tid];
                    let slot_idx = ((exp - 1) as usize) & PER_TENANT_MASK;
                    let p = unsafe {
                        mz_va.add(tid * TENANT_RING_BYTES + slot_idx * 64) as *const RxPkt
                    };
                    if let Some(pkt) = try_read_verified(p, exp, &mut expected_tseq, &mut vc) {
                        total_rx[tid] += 1;
                        tenant_expected[tid] = exp + 1;
                        if tid == T0_RPC && (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0 {
                            rpc_inflight = false;
                        }
                    } else {
                        break;
                    }
                }
            }
            let cur_total: u64 = total_rx.iter().sum();
            if cur_total.wrapping_sub(last_total_sent) >= 64 || !rpc_inflight {
                if !rpc_inflight {
                    rpc_seq += 1;
                    rpc_tsc_cur = rdtsc_after_loads();
                    rpc_inflight = true;
                }
                push_credit_cell(
                    slot,
                    bar4_base,
                    &mut cell_seq,
                    total_rx[0],
                    total_rx[1],
                    total_rx[2],
                    total_rx[3],
                    rpc_seq,
                    rpc_tsc_cur,
                    2000,
                )?;
                last_total_sent = cur_total;
            }
        }

        let t0 = Instant::now();
        let bin_ms = 50u64;
        let total_bins = 80usize; // 4.0 s
        let mut bin_idx = 0usize;
        let mut bin_start_rx = total_rx;
        let mut bin_start_time = t0;
        let mut bin_lat: Vec<f64> = Vec::with_capacity(65536);
        let mut last_rl3 = 2000u64;

        while bin_idx < total_bins {
            let phase = ((bin_idx / 20) as u64).min(3);
            let t3_stalled = phase == 1;
            let cur_rl3: u64 = if phase >= 3 { 0 } else { 2000 };

            let mut progressed = false;
            for tid in 0..NUM_TENANTS {
                if tid == T3_NOISY && t3_stalled {
                    continue;
                }
                let max_burst = if tid == T0_RPC { 4 } else { 8 };
                for _ in 0..max_burst {
                    let exp = tenant_expected[tid];
                    let slot_idx = ((exp - 1) as usize) & PER_TENANT_MASK;
                    let p = unsafe {
                        mz_va.add(tid * TENANT_RING_BYTES + slot_idx * 64) as *const RxPkt
                    };
                    if let Some(pkt) = try_read_verified(p, exp, &mut expected_tseq, &mut vc) {
                        total_rx[tid] += 1;
                        tenant_expected[tid] = exp + 1;
                        progressed = true;
                        if tid == T0_RPC
                            && (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0
                            && pkt.rpc_tsc != 0
                        {
                            let rtt_cyc = rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                            bin_lat.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                            rpc_inflight = false;
                        }
                    } else {
                        break;
                    }
                }
                if tid != T0_RPC {
                    let exp0 = tenant_expected[T0_RPC];
                    let slot0 = ((exp0 - 1) as usize) & PER_TENANT_MASK;
                    let p0 = unsafe { mz_va.add(slot0 * 64) as *const RxPkt };
                    if let Some(pkt) = try_read_verified(p0, exp0, &mut expected_tseq, &mut vc) {
                        total_rx[T0_RPC] += 1;
                        tenant_expected[T0_RPC] = exp0 + 1;
                        progressed = true;
                        if (pkt.flags & FLAG_HIGH_PRIO_RPC) != 0 && pkt.rpc_tsc != 0 {
                            let rtt_cyc = rdtsc_after_loads().wrapping_sub(pkt.rpc_tsc);
                            bin_lat.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                            rpc_inflight = false;
                        }
                    }
                }
            }

            if progressed {
                idle_iters = 0;
            } else {
                idle_iters += 1;
            }

            let cur_total: u64 = total_rx.iter().sum();
            let rl_changed = cur_rl3 != last_rl3;
            if cur_total.wrapping_sub(last_total_sent) >= 32
                || !rpc_inflight
                || rl_changed
                || (cur_total != last_total_sent && idle_iters >= 200)
            {
                if !rpc_inflight {
                    rpc_seq += 1;
                    rpc_tsc_cur = rdtsc_after_loads();
                    rpc_inflight = true;
                }
                push_credit_cell(
                    slot,
                    bar4_base,
                    &mut cell_seq,
                    total_rx[0],
                    total_rx[1],
                    total_rx[2],
                    total_rx[3],
                    rpc_seq,
                    rpc_tsc_cur,
                    cur_rl3,
                )?;
                last_total_sent = cur_total;
                last_rl3 = cur_rl3;
                idle_iters = 0;
            }

            let next_edge = Duration::from_millis(((bin_idx as u64) + 1) * bin_ms);
            if t0.elapsed() >= next_edge {
                let dt = bin_start_time.elapsed().as_secs_f64();
                let mut mpps = [0.0f64; NUM_TENANTS];
                for t in 0..NUM_TENANTS {
                    mpps[t] = (total_rx[t].saturating_sub(bin_start_rx[t]) as f64) / dt / 1e6;
                }
                bin_lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let p50 = percentile(&bin_lat, 0.50);
                let p99 = percentile(&bin_lat, 0.99);
                let t_mid_s = ((bin_idx as f64) + 0.5) * (bin_ms as f64) / 1000.0;
                let phase_name = match phase {
                    0 => "rl_2mpps",
                    1 => "t3_stall_bp",
                    2 => "t3_recover_rl2",
                    _ => "rl_off_wrr311",
                };
                let line = format!(
                    "{{\"kind\":\"timeline_bin\",\"bin\":{},\"t_s\":{:.3},\"phase\":\"{}\",\
\"t0_mpps\":{:.3},\"t1_mpps\":{:.3},\"t2_mpps\":{:.3},\"t3_mpps\":{:.3},\
\"p50_us\":{:.3},\"p99_us\":{:.3},\"rpc_samples\":{}}}",
                    bin_idx,
                    t_mid_s,
                    phase_name,
                    mpps[0],
                    mpps[1],
                    mpps[2],
                    mpps[3],
                    p50,
                    p99,
                    bin_lat.len(),
                );
                emit_jsonl(jsonl, &line)?;
                bin_idx += 1;
                bin_start_rx = total_rx;
                bin_start_time = Instant::now();
                bin_lat.clear();
            }
        }

        let stats = ctrl_cmd(ctrl, ctrl_rd, "STOP")?;
        let mut sp = stats.split_whitespace();
        let _ = sp.next();
        let mut card_sent = [0u64; NUM_TENANTS];
        for s in &mut card_sent {
            *s = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }
        let bar4_tears: u64 = sp.next().and_then(|v| v.parse().ok()).unwrap_or(0);

        let drain_start = Instant::now();
        while drain_start.elapsed() < Duration::from_millis(500) {
            if total_rx == card_sent {
                break;
            }
            for tid in 0..NUM_TENANTS {
                if total_rx[tid] >= card_sent[tid] {
                    continue;
                }
                let exp = tenant_expected[tid];
                let slot_idx = ((exp - 1) as usize) & PER_TENANT_MASK;
                let p = unsafe {
                    mz_va.add(tid * TENANT_RING_BYTES + slot_idx * 64) as *const RxPkt
                };
                if try_read_verified(p, exp, &mut expected_tseq, &mut vc).is_some() {
                    total_rx[tid] += 1;
                    tenant_expected[tid] = exp + 1;
                }
            }
        }
        let mut lost = 0u64;
        for t in 0..NUM_TENANTS {
            lost += card_sent[t].abs_diff(total_rx[t]);
        }
        let summary = format!(
            "{{\"kind\":\"timeline_summary\",\"card_sent\":[{},{},{},{}],\"total_rx\":[{},{},{},{}],\
\"lost\":{},\"bad\":{},\"torn\":{},\"partial_retries\":{},\"bar4_tear_retries\":{}}}",
            card_sent[0],
            card_sent[1],
            card_sent[2],
            card_sent[3],
            total_rx[0],
            total_rx[1],
            total_rx[2],
            total_rx[3],
            lost,
            vc.bad,
            vc.torn,
            vc.partial_retries,
            bar4_tears,
        );
        emit_jsonl(jsonl, &summary)?;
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

        let bench_line = format!(
            "{{\"kind\":\"microbench\",\"tsc_ghz\":{tsc_ghz:.4},\
\"fifo_ns\":{fifo_ns:.3},\"fifo_cycles\":{:.2},\
\"loom_wrr_ns\":{loom_wrr_ns:.3},\"loom_wrr_cycles\":{:.2},\
\"loom_full_ns\":{loom_full_ns:.3},\"loom_full_cycles\":{:.2}}}",
            fifo_ns * CN106_CORE_GHZ,
            loom_wrr_ns * CN106_CORE_GHZ,
            loom_full_ns * CN106_CORE_GHZ,
        );
        emit_jsonl(&mut jsonl_file, &bench_line)?;

        let scenarios = [
            Scenario {
                name: "unloaded",
                mode: MODE_UNLOADED,
                rl3_kpps: 0,
                backlog: 0,
                t3_consumer: T3Consumer::Fast,
            },
            Scenario {
                name: "flat_fifo",
                mode: MODE_FLAT_FIFO,
                rl3_kpps: 0,
                backlog: 256,
                t3_consumer: T3Consumer::Fast,
            },
            Scenario {
                name: "loom_sp_wrr",
                mode: MODE_LOOM_PER_TENANT,
                rl3_kpps: 0,
                backlog: 256,
                t3_consumer: T3Consumer::Fast,
            },
            Scenario {
                name: "loom_full_rl2",
                mode: MODE_LOOM_PER_TENANT,
                rl3_kpps: 2000,
                backlog: 256,
                t3_consumer: T3Consumer::Fast,
            },
            Scenario {
                name: "loom_full_rl35",
                mode: MODE_LOOM_PER_TENANT,
                rl3_kpps: 3500,
                backlog: 256,
                t3_consumer: T3Consumer::Fast,
            },
            Scenario {
                name: "shared_bp_slow_t3",
                mode: MODE_LOOM_SHARED_BP,
                rl3_kpps: 5000,
                backlog: 256,
                t3_consumer: T3Consumer::SlowKpps(500),
            },
            Scenario {
                name: "loom_bp_slow_t3",
                mode: MODE_LOOM_PER_TENANT,
                rl3_kpps: 5000,
                backlog: 256,
                t3_consumer: T3Consumer::SlowKpps(500),
            },
            Scenario {
                name: "shared_bp_stall_t3",
                mode: MODE_LOOM_SHARED_BP,
                rl3_kpps: 5000,
                backlog: 256,
                t3_consumer: T3Consumer::Stall,
            },
            Scenario {
                name: "loom_bp_stall_t3",
                mode: MODE_LOOM_PER_TENANT,
                rl3_kpps: 5000,
                backlog: 256,
                t3_consumer: T3Consumer::Stall,
            },
        ];

        for sc in &scenarios {
            run_steady(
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

        run_timeline(
            mz_va,
            mz_iova,
            &slot,
            bar4_base,
            &mut ctrl,
            &mut ctrl_rd,
            tsc_ghz,
            &mut jsonl_file,
        )?;

        let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        drop(slot);
        drop(lease);
        Ok(())
    }
}
