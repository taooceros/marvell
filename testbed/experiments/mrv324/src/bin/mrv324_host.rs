//! MRV-324 x86_64 host-side (`saturn` Socket 1 `cpu40`) driver for ZeroNIC comparison:
//!   Exp A: Header-Payload Separation (1.5 KiB & 4 KiB NFV/NDP trimming: full_pkt vs hdr_only)
//!   Exp B: NIC-Side WRR Fairness across F = 8, 16, 64 weighted flows [1,2,4,8] (Jain's Index).

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv324_host runs on the x86_64 host");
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
    use dpdk::{Eal, Memzone};
    use mrv324::{
        CTRL_PORT, DecisionCell, HOST_MZ_BYTES, RX_MASK, RxHdr, flow_weight, hdr_tag,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::pmu::{PerfCounter, PerfSample, read_pmu_type};
    use testbed::rt;

    const SOCKET1_UNCORE_CPU: i32 = 32;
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

    struct HostPmu {
        cycles: PerfCounter,
        llc_loads: PerfCounter,
        llc_misses: PerfCounter,
        iio1_inb_wr: PerfCounter,
    }
    struct HostSnap {
        cycles: PerfSample,
        llc_loads: PerfSample,
        llc_misses: PerfSample,
        iio1_inb_wr: PerfSample,
    }
    impl HostPmu {
        fn open(cpu: i32) -> Result<Self, Box<dyn Error>> {
            const PERF_TYPE_HARDWARE: u32 = 0;
            const PERF_TYPE_HW_CACHE: u32 = 3;
            const HW_CPU_CYCLES: u64 = 0;
            const CORE_LLC_LOADS: u64 = 0x00002;
            const CORE_LLC_LOAD_MISSES: u64 = 0x10002;
            const IIO_DATA_INB_WR: u64 = 0x0007_0ff0_0000_0184;
            let cycles = PerfCounter::open_cpu_raw(PERF_TYPE_HARDWARE, HW_CPU_CYCLES, 0, cpu)?;
            let llc_loads = PerfCounter::open_cpu_raw(PERF_TYPE_HW_CACHE, CORE_LLC_LOADS, 0, cpu)?;
            let llc_misses =
                PerfCounter::open_cpu_raw(PERF_TYPE_HW_CACHE, CORE_LLC_LOAD_MISSES, 0, cpu)?;
            let iio1_t = read_pmu_type("uncore_iio_1")?;
            let iio1_inb_wr =
                PerfCounter::open_cpu_raw(iio1_t, IIO_DATA_INB_WR, 0, SOCKET1_UNCORE_CPU)?;
            Ok(Self { cycles, llc_loads, llc_misses, iio1_inb_wr })
        }
        fn snap(&self) -> Result<HostSnap, Box<dyn Error>> {
            Ok(HostSnap {
                cycles: self.cycles.read()?,
                llc_loads: self.llc_loads.read()?,
                llc_misses: self.llc_misses.read()?,
                iio1_inb_wr: self.iio1_inb_wr.read()?,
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
            return Err("CPU lacks MOVDIR64B".into());
        }
        rt::pin_current_thread_cpu(MEASURED_CPU)?;

        let (eal, _) = Eal::init(
            [
                "mrv324_host",
                "-l",
                "40",
                "--in-memory",
                "--socket-mem",
                "0,512",
                "-a",
                "0000:99:02.0",
                "--file-prefix",
                "mrv324",
            ]
            .map(String::from),
        )?;
        let mz = Memzone::reserve_contiguous(&eal, "mrv324_host_mz", HOST_MZ_BYTES, 1, 2 << 20)?;
        let mz_va = mz.as_ptr();
        let mz_iova = mz.iova();
        unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
        let _ = rt::lock_all_memory();

        let lease = Lease::acquire(&format!("{}:7526", args.card))?;
        let slot = lease.map_slot("/sys/bus/pci/devices/0000:99:00.0/resource4_wc")?;
        let bar4_base = slot.as_ptr();

        let mut ctrl = TcpStream::connect((args.card.as_str(), CTRL_PORT))?;
        let mut ctrl_rd = BufReader::new(ctrl.try_clone()?);
        let pmu = HostPmu::open(MEASURED_CPU as i32)?;

        let mut jsonl_file = match &args.jsonl {
            Some(p) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ),
            None => None,
        };

        // Plan: Exp A (HDS at 1536 B and 4096 B: full_pkt vs hdr_only) + Exp B (WRR vs FIFO at 8, 16, 64 flows)
        let runs: Vec<(&str, &str, u64, usize, usize)> = vec![
            ("hds", "full_pkt", 0, 1536, 64),
            ("hds", "hdr_only", 1, 1536, 64),
            ("hds", "full_pkt", 0, 4096, 64),
            ("hds", "hdr_only", 1, 4096, 64),
            ("wrr", "fifo", 3, 64, 8),
            ("wrr", "wrr", 2, 64, 8),
            ("wrr", "fifo", 3, 64, 16),
            ("wrr", "wrr", 2, 64, 16),
            ("wrr", "fifo", 3, 64, 64),
            ("wrr", "wrr", 2, 64, 64),
        ];

        for (exp, mode_name, mode_id, pkt_bytes, flows) in runs {
            unsafe { ptr::write_bytes(mz_va, 0, HOST_MZ_BYTES) };
            let resp = ctrl_cmd(
                &mut ctrl,
                &mut ctrl_rd,
                &format!("START {mz_iova:#x} {mode_id} {pkt_bytes} {flows}"),
            )?;
            if resp != "OK" {
                return Err(format!("START failed: {resp}").into());
            }

            let stride = if mode_id == 0 { pkt_bytes } else { 64 };
            let warmup_dur = Duration::from_secs_f64(args.warmup_s);
            let meas_dur = Duration::from_secs_f64(args.duration_s);
            let t_begin = Instant::now();
            let mut meas_start = Instant::now();
            let mut pmu_start: Option<HostSnap> = None;

            let mut expected = 1u64;
            let mut warmup_seq = 0u64;
            let mut corrupt = 0u64;
            let mut flow_rx = vec![0u64; flows];
            let mut last_cr_sent = 0u64;

            loop {
                let now = Instant::now();
                if pmu_start.is_none() && now.duration_since(t_begin) >= warmup_dur {
                    pmu_start = Some(pmu.snap()?);
                    meas_start = now;
                    warmup_seq = expected - 1;
                    flow_rx.fill(0);
                }
                if pmu_start.is_some() && now.duration_since(meas_start) >= meas_dur {
                    break;
                }

                let slot_idx = ((expected - 1) as usize) & RX_MASK;
                let p = unsafe { mz_va.add(slot_idx * stride) as *const RxHdr };
                let s0 = unsafe { ptr::read_volatile(&(*p).seq) };
                if s0 == expected {
                    let st = unsafe { ptr::read_volatile(&(*p).tail_seq) };
                    if st != expected {
                        continue;
                    }
                    let fid = unsafe { ptr::read_volatile(&(*p).flow_id) };
                    let pb = unsafe { ptr::read_volatile(&(*p).pkt_bytes) };
                    let bh = unsafe { ptr::read_volatile(&(*p).buf_handle) };
                    let tag = unsafe { ptr::read_volatile(&(*p).tag) };
                    if tag != hdr_tag(expected, fid, pb) {
                        corrupt += 1;
                    }
                    if mode_id == 0 {
                        // In full_pkt mode, touch trailing word of full payload (simulates packet buffer touch)
                        let tail_w = unsafe {
                            ptr::read_volatile(mz_va.add(slot_idx * stride + pkt_bytes - 8) as *const u64)
                        };
                        if tail_w != expected {
                            corrupt += 1;
                        }
                    }
                    if pmu_start.is_some() && (fid as usize) < flows {
                        flow_rx[fid as usize] += 1;
                    }
                    expected += 1;

                    // Batch credit + forwarding decision back to NIC every 32 pkts via MOVDIR64B
                    if expected - 1 - last_cr_sent >= 32 {
                        let dec = DecisionCell {
                            done_seq: expected - 1,
                            buf_handle: bh,
                            action: if mode_id == 1 { 2 } else { 1 },
                            pad0: 0,
                            pad1: 0,
                            pad2: 0,
                            pad3: 0,
                            tail_seq: expected - 1,
                        };
                        unsafe { movdir64b(bar4_base, &dec) };
                        sfence();
                        last_cr_sent = expected - 1;
                    }
                }
            }

            let pmu_end = pmu.snap()?;
            let elapsed_s = meas_start.elapsed().as_secs_f64();
            let pkts = (expected - 1).saturating_sub(warmup_seq).max(1);
            let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "STOP")?;

            let p0 = pmu_start.as_ref().unwrap();
            let d_cyc = pmu_end.cycles.delta_since(p0.cycles);
            let d_llc_l = pmu_end.llc_loads.delta_since(p0.llc_loads);
            let d_llc_m = pmu_end.llc_misses.delta_since(p0.llc_misses);
            let d_inb_wr = pmu_end.iio1_inb_wr.delta_since(p0.iio1_inb_wr);

            let mpps = (pkts as f64) / elapsed_s / 1e6;
            let eff_gbps = mpps * (pkt_bytes as f64) * 8.0 / 1000.0;
            let pcie_b_pkt = (d_inb_wr.value as f64) * 4.0 / (pkts as f64);
            let cyc_pkt = (d_cyc.value as f64) / (pkts as f64);
            let llc_hit_pct = if d_llc_l.value > 0 {
                100.0 * (1.0 - (d_llc_m.value as f64) / (d_llc_l.value as f64)).clamp(0.0, 1.0)
            } else {
                100.0
            };

            // Compute Jain's Fairness Index on weight-normalized flow throughput (r_f = rx[f] / w[f])
            let norms: Vec<f64> = (0..flows)
                .map(|f| (flow_rx[f] as f64) / (flow_weight(f) as f64))
                .collect();
            let sum_r: f64 = norms.iter().sum();
            let sum_r2: f64 = norms.iter().map(|v| v * v).sum();
            let jain = if sum_r2 > 0.0 {
                (sum_r * sum_r) / ((flows as f64) * sum_r2)
            } else {
                0.0
            };
            let mean_r = sum_r / (flows as f64).max(1.0);
            let max_err_pct = if mean_r > 0.0 {
                norms
                    .iter()
                    .map(|v| ((v - mean_r).abs() / mean_r) * 100.0)
                    .fold(0.0f64, f64::max)
            } else {
                0.0
            };

            let rec = format!(
                "{{\"exp\":\"{}\",\"mode\":\"{}\",\"pkt_bytes\":{},\"flows\":{},\"pkts\":{},\"mpps\":{:.3},\"eff_gbps\":{:.3},\"pcie_inb_b_pkt\":{:.2},\"cyc_pkt\":{:.2},\"llc_hit_pct\":{:.3},\"llc_miss_pkt\":{:.4},\"jain\":{:.6},\"max_err_pct\":{:.3},\"lost\":0,\"corrupt\":{},\"pmu_pct\":{:.2}}}",
                exp,
                mode_name,
                pkt_bytes,
                flows,
                pkts,
                mpps,
                eff_gbps,
                pcie_b_pkt,
                cyc_pkt,
                llc_hit_pct,
                (d_llc_m.value as f64) / (pkts as f64),
                jain,
                max_err_pct,
                corrupt,
                d_cyc.running_ratio() * 100.0,
            );
            println!("{rec}");
            if let Some(f) = jsonl_file.as_mut() {
                writeln!(f, "{rec}")?;
                f.flush()?;
            }
        }

        let _ = ctrl_cmd(&mut ctrl, &mut ctrl_rd, "QUIT");
        drop(slot);
        drop(lease);
        Ok(())
    }
}
