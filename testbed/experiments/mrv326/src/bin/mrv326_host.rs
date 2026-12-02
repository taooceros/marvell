//! MRV-326 x86_64 host-side driver: BBQ (Bitmapped Bucket Queue) vs FIFO vs WRR
//! under mixed high-priority 64 B RPC + saturating background traffic.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv326_host runs on the x86_64 host");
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
    use std::time::{Duration, Instant};

    use clap::Parser;
    use dpdk::{Eal, Memzone, rdtsc_after_loads};
    use mrv326::{
        CTRL_PORT, FLAG_HIGH_PRIO_RPC, HOST_MZ_BYTES, RX_MASK, RpcReqCell, RxPkt, pkt_tag,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt;

    const MEASURED_CPU: usize = 40;
    const CN106_CORE_GHZ: f64 = 2.5;

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, default_value = "10.10.0.2")]
        card: String,
        #[arg(long, default_value_t = 1.5)]
        duration_s: f64,
        #[arg(long, default_value_t = 0.25)]
        warmup_s: f64,
        #[arg(long)]
        jsonl: Option<String>,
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

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        if !has_movdir64b() {
            return Err("CPU lacks MOVDIR64B".into());
        }
        rt::pin_current_thread_cpu(MEASURED_CPU)?;
        let tsc_ghz = calibrate_tsc_ghz();

        let (eal, _) = Eal::init(
            [
                "mrv326_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv326",
            ]
            .map(String::from),
        )?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv326_host_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let _ = rt::lock_all_memory();

        let lease = Lease::acquire(&format!("{}:7526", args.card))?;
        let slot = lease.map_slot("/sys/bus/pci/devices/0000:99:00.0/resource4")?;
        let bar4_base = slot.as_ptr();

        let mut ctrl = TcpStream::connect((args.card.as_str(), CTRL_PORT))?;
        let mut ctrl_rd = BufReader::new(ctrl.try_clone()?);

        let bench_resp = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "BENCH")?;
        let mut bp = bench_resp.split_whitespace();
        let _ = bp.next();
        let fifo_ns: f64 = bp.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let wrr_ns: f64 = bp.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let bbq_ns: f64 = bp.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);

        let mut jsonl_file = match &args.jsonl {
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ),
            None => None,
        };

        let bench_line = format!(
            "{{\"kind\":\"microbench\",\"fifo_ns\":{fifo_ns:.3},\"fifo_cycles\":{:.2},\
\"wrr_ns\":{wrr_ns:.3},\"wrr_cycles\":{:.2},\"bbq_ns\":{bbq_ns:.3},\"bbq_cycles\":{:.2}}}",
            fifo_ns * CN106_CORE_GHZ,
            wrr_ns * CN106_CORE_GHZ,
            bbq_ns * CN106_CORE_GHZ
        );
        println!("{bench_line}");
        if let Some(f) = jsonl_file.as_mut() {
            writeln!(f, "{bench_line}")?;
            f.flush()?;
        }

        // Sweep: unloaded baseline + FIFO/WRR/BBQ across buckets=4,16,64 and backlog=64,256,512
        let runs: Vec<(&str, u64, usize, usize)> = vec![
            ("unloaded", 0, 16, 0),
            ("fifo", 1, 16, 64),
            ("wrr", 2, 16, 64),
            ("bbq", 3, 16, 64),
            ("fifo", 1, 16, 256),
            ("wrr", 2, 16, 256),
            ("bbq", 3, 16, 256),
            ("fifo", 1, 16, 512),
            ("wrr", 2, 16, 512),
            ("bbq", 3, 16, 512),
            ("fifo", 1, 4, 256),
            ("wrr", 2, 4, 256),
            ("bbq", 3, 4, 256),
            ("fifo", 1, 64, 256),
            ("wrr", 2, 64, 256),
            ("bbq", 3, 64, 256),
        ];

        for (sched_name, sched_id, buckets, backlog) in runs {
            unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
            let resp = ctrl_cmd(
                &mut ctrl,
                &mut ctrl_rd,
                &format!("START {mz_iova:#x} {sched_id} {buckets} {backlog}"),
            )?;
            if resp != "OK" {
                return Err(format!("START failed: {resp}").into());
            }

            let warmup_dur = Duration::from_secs_f64(args.warmup_s);
            let meas_dur = Duration::from_secs_f64(args.duration_s);
            let t_begin = Instant::now();
            let mut meas_start = Instant::now();
            let mut measuring = false;

            let mut expected = 1u64;
            let mut warmup_seq = 0u64;
            let mut corrupt = 0u64;
            let mut cell_seq = 0u64;
            let mut last_done_sent = 0u64;
            let mut rpc_seq = 0u64;
            let mut rpc_tsc_cur = 0u64;
            let mut rpc_inflight = false;
            let mut lat_us: Vec<f64> = Vec::with_capacity(65536);

            loop {
                let now = Instant::now();
                if !measuring && now.duration_since(t_begin) >= warmup_dur {
                    measuring = true;
                    meas_start = now;
                    warmup_seq = expected - 1;
                    lat_us.clear();
                }
                if measuring && now.duration_since(meas_start) >= meas_dur {
                    break;
                }

                let slot_idx = ((expected - 1) as usize) & RX_MASK;
                let p = unsafe { mz_va.add(slot_idx * 64) as *const RxPkt };
                let s0 = unsafe { ptr::read_volatile(&(*p).seq) };
                if s0 == expected {
                    let st = unsafe { ptr::read_volatile(&(*p).tail_seq) };
                    if st == expected {
                        let prio = unsafe { ptr::read_volatile(&(*p).prio) };
                        let rseq = unsafe { ptr::read_volatile(&(*p).rpc_seq) };
                        let rtsc = unsafe { ptr::read_volatile(&(*p).rpc_tsc) };
                        let flags = unsafe { ptr::read_volatile(&(*p).flags) };
                        let tag = unsafe { ptr::read_volatile(&(*p).tag) };
                        if tag != pkt_tag(expected, prio, rseq) {
                            corrupt += 1;
                        }
                        if (flags & FLAG_HIGH_PRIO_RPC) != 0 && rtsc != 0 {
                            let rtt_cyc = rdtsc_after_loads().wrapping_sub(rtsc);
                            if measuring {
                                lat_us.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                            }
                            rpc_inflight = false;
                        }
                        expected += 1;
                    }
                }

                let done = expected - 1;
                if done - last_done_sent >= 32 || !rpc_inflight {
                    cell_seq += 1;
                    if !rpc_inflight {
                        rpc_seq += 1;
                        rpc_tsc_cur = rdtsc_after_loads();
                        rpc_inflight = true;
                    }
                    let (rseq, rtsc) = (rpc_seq, rpc_tsc_cur);
                    let cell = RpcReqCell {
                        seq: cell_seq,
                        host_done: done,
                        rpc_seq: rseq,
                        rpc_tsc: rtsc,
                        pad0: 0,
                        pad1: 0,
                        pad2: 0,
                        tail_seq: cell_seq,
                    };
                    slot.check()?;
                    unsafe {
                        movdir64b(bar4_base, &cell);
                        sfence();
                    }
                    last_done_sent = done;
                }
            }

            let elapsed = meas_start.elapsed().as_secs_f64();
            let stats = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
            let mut sp = stats.split_whitespace();
            let _ = sp.next();
            let card_total: u64 = sp.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let card_rpc: u64 = sp.next().and_then(|s| s.parse().ok()).unwrap_or(0);

            let rx_total = (expected - 1).saturating_sub(warmup_seq);
            let mmsg_s = (rx_total as f64) / elapsed / 1e6;
            lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let p50 = percentile(&lat_us, 0.50);
            let p99 = percentile(&lat_us, 0.99);
            let p999 = percentile(&lat_us, 0.999);

            let line = format!(
                "{{\"kind\":\"run\",\"sched\":\"{sched_name}\",\"buckets\":{buckets},\"backlog\":{backlog},\
\"elapsed_s\":{elapsed:.4},\"rx_total\":{rx_total},\"card_total\":{card_total},\"card_rpc\":{card_rpc},\
\"mmsg_s\":{mmsg_s:.3},\"p50_us\":{p50:.3},\"p99_us\":{p99:.3},\"p999_us\":{p999:.3},\
\"rpc_samples\":{},\"corrupt\":{corrupt}}}",
                lat_us.len()
            );
            println!("{line}");
            if let Some(f) = jsonl_file.as_mut() {
                writeln!(f, "{line}")?;
                f.flush()?;
            }
        }

        let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        drop(slot);
        drop(lease);
        Ok(())
    }
}
