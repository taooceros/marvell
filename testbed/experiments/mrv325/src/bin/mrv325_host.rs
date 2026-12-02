//! MRV-325 x86_64 host-side driver: 4 KiB Compact Per-Flow Credit Ring Scaling (1K-64K flows),
//! Single-Flow Stall Isolation, and Best-Effort Host Fallback.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv325_host runs on the x86_64 host");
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
    use mrv325::{
        CTRL_PORT, CreditCell, FALLBACK_MASK, FALLBACK_OFFSET, FLAG_PROBE, HOST_MZ_BYTES, RX_MASK,
        RxMsg, msg_tag,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt;

    const MEASURED_CPU: usize = 40;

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
                "mrv325_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv325",
            ]
            .map(String::from),
        )?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv325_host_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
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
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ),
            None => None,
        };

        // Sweep: F = 1024, 4096, 10240, 32768, 65536 (seq & rand) + stall_iso + best_effort_fallback
        let runs: Vec<(&str, u64, usize, u64)> = vec![
            ("scale_seq", 0, 1024, u64::MAX),
            ("scale_seq", 0, 4096, u64::MAX),
            ("scale_seq", 0, 10240, u64::MAX),
            ("scale_seq", 0, 32768, u64::MAX),
            ("scale_seq", 0, 65536, u64::MAX),
            ("scale_rand", 1, 1024, u64::MAX),
            ("scale_rand", 1, 4096, u64::MAX),
            ("scale_rand", 1, 10240, u64::MAX),
            ("scale_rand", 1, 32768, u64::MAX),
            ("scale_rand", 1, 65536, u64::MAX),
            ("stall_iso", 2, 10240, 0),
            ("stall_iso", 2, 65536, 0),
            ("best_effort_fallback", 3, 10240, u64::MAX),
            ("best_effort_fallback", 3, 65536, u64::MAX),
        ];

        let mut base_seq_mmsg = 0.0f64;
        let mut base_rand_mmsg = 0.0f64;

        for (mode_name, mode_id, flows, stall_flow) in runs {
            unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
            let resp = ctrl_cmd(
                &mut ctrl,
                &mut ctrl_rd,
                &format!("START {mz_iova:#x} {mode_id} {flows}"),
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
            let mut fb_expected = 1u64;
            let mut warmup_seq = 0u64;
            let mut warmup_fb = 0u64;
            let mut corrupt = 0u64;
            let mut cr_seq = 0u64;
            let mut last_cr_sent = 0u64;
            let mut last_fb_sent = 0u64;
            let mut probe_seq = 0u64;
            let mut probe_tsc_cur = 0u64;
            let mut probe_inflight = false;
            let mut lat_us: Vec<f64> = Vec::with_capacity(65536);

            let fb_base = unsafe { mz_va.add(FALLBACK_OFFSET) };

            loop {
                let now = Instant::now();
                if !measuring && now.duration_since(t_begin) >= warmup_dur {
                    measuring = true;
                    meas_start = now;
                    warmup_seq = expected - 1;
                    warmup_fb = fb_expected - 1;
                    lat_us.clear();
                }
                if measuring && now.duration_since(meas_start) >= meas_dur {
                    break;
                }

                // Poll primary RX ring
                let slot_idx = ((expected - 1) as usize) & RX_MASK;
                let p = unsafe { mz_va.add(slot_idx * 64) as *const RxMsg };
                let s0 = unsafe { ptr::read_volatile(&(*p).seq) };
                if s0 == expected {
                    let st = unsafe { ptr::read_volatile(&(*p).tail_seq) };
                    if st == expected {
                        let fid = unsafe { ptr::read_volatile(&(*p).flow_id) };
                        let fseq = unsafe { ptr::read_volatile(&(*p).flow_seq) };
                        let ptsc = unsafe { ptr::read_volatile(&(*p).probe_tsc) };
                        let flags = unsafe { ptr::read_volatile(&(*p).flags) };
                        let tag = unsafe { ptr::read_volatile(&(*p).tag) };
                        if tag != msg_tag(expected, fid, fseq) {
                            corrupt += 1;
                        }
                        if (flags & FLAG_PROBE) != 0 && ptsc != 0 {
                            let rtt_cyc = rdtsc_after_loads().wrapping_sub(ptsc);
                            if measuring {
                                lat_us.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                            }
                            probe_inflight = false;
                        }
                        expected += 1;
                    }
                }

                // Poll best-effort fallback ring (mode 3)
                if mode_id == 3 {
                    let fidx = ((fb_expected - 1) as usize) & FALLBACK_MASK;
                    let fp = unsafe { fb_base.add(fidx * 64) as *const RxMsg };
                    let fs0 = unsafe { ptr::read_volatile(&(*fp).seq) };
                    if fs0 == fb_expected {
                        let fst = unsafe { ptr::read_volatile(&(*fp).tail_seq) };
                        if fst == fb_expected {
                            let fid = unsafe { ptr::read_volatile(&(*fp).flow_id) };
                            let fseq = unsafe { ptr::read_volatile(&(*fp).flow_seq) };
                            let tag = unsafe { ptr::read_volatile(&(*fp).tag) };
                            if tag != msg_tag(fb_expected, fid, fseq) {
                                corrupt += 1;
                            }
                            fb_expected += 1;
                        }
                    }
                }

                let done_primary = expected - 1;
                let done_fb = fb_expected - 1;
                if done_primary - last_cr_sent >= 32
                    || done_fb - last_fb_sent >= 32
                    || !probe_inflight
                {
                    cr_seq += 1;
                    if !probe_inflight {
                        probe_seq += 1;
                        probe_tsc_cur = rdtsc_after_loads();
                        probe_inflight = true;
                    }
                    let (pseq, ptsc) = (probe_seq, probe_tsc_cur);
                    let cell = CreditCell {
                        seq: cr_seq,
                        host_done: done_primary,
                        fallback_done: done_fb,
                        probe_seq: pseq,
                        probe_tsc: ptsc,
                        stall_flow,
                        refill_credit: 64,
                        tail_seq: cr_seq,
                    };
                    slot.check()?;
                    unsafe {
                        movdir64b(bar4_base, &cell);
                        sfence();
                    }
                    last_cr_sent = done_primary;
                    last_fb_sent = done_fb;
                }
            }

            let elapsed = meas_start.elapsed().as_secs_f64();
            let stats = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;
            let mut sp = stats.split_whitespace();
            let _tag = sp.next();
            let card_primary: u64 = sp.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let card_fallback: u64 = sp.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let elastic_borrowed: u64 = sp.next().and_then(|s| s.parse().ok()).unwrap_or(0);

            let rx_primary = (expected - 1).saturating_sub(warmup_seq);
            let rx_fb = (fb_expected - 1).saturating_sub(warmup_fb);
            let rx_total = rx_primary + rx_fb;
            let mmsg_s = (rx_total as f64) / elapsed / 1e6;
            if mode_id == 0 && flows == 1024 {
                base_seq_mmsg = mmsg_s;
            }
            if mode_id == 1 && flows == 1024 {
                base_rand_mmsg = mmsg_s;
            }
            let retention_pct = match mode_id {
                0 if base_seq_mmsg > 0.0 => 100.0 * mmsg_s / base_seq_mmsg,
                1 if base_rand_mmsg > 0.0 => 100.0 * mmsg_s / base_rand_mmsg,
                2 | 3 if base_seq_mmsg > 0.0 => 100.0 * mmsg_s / base_seq_mmsg,
                _ => 100.0,
            };

            lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let p50 = percentile(&lat_us, 0.50);
            let p99 = percentile(&lat_us, 0.99);
            let p999 = percentile(&lat_us, 0.999);
            let credit_table_kib = (flows * 4) as f64 / 1024.0;

            let line = format!(
                "{{\"mode\":\"{mode_name}\",\"flows\":{flows},\"credit_table_kib\":{credit_table_kib:.1},\
\"elapsed_s\":{elapsed:.4},\"rx_primary\":{rx_primary},\"rx_fallback\":{rx_fb},\
\"card_primary\":{card_primary},\"card_fallback\":{card_fallback},\
\"elastic_borrowed\":{elastic_borrowed},\"mmsg_s\":{mmsg_s:.3},\"retention_pct\":{retention_pct:.2},\
\"p50_us\":{p50:.3},\"p99_us\":{p99:.3},\"p999_us\":{p999:.3},\"probes\":{},\"corrupt\":{corrupt}}}",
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
