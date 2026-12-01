//! MRV-296 host-side closed-loop E2E latency benchmark for CN106 `eth0`
//! RPM0 100G PCS internal loopback (`lpbk_mode = 1`) and `bypass` baseline.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv296_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{Eal, Mempool, Memzone, Port, rdtsc_after_loads};
    use mrv296::{
        CTRL_CARD_CORES, CTRL_CARD_GEN, CTRL_HOST_GEN, CTRL_MODE, CTRL_PKT_LEN, CTRL_RX_ZONE_IOVA,
        DST_MAC, ETHERTYPE_EXP, FRAME_MAGIC, MODE_BYPASS, MODE_LPBK_RPM0, RING_BYTES, RING_SLOTS,
        SRC_MAC, ctrl32_offset, frame_tag, lines_for_l2, pack_ctrl32, slot_offset,
    };
    use testbed::hist::FastHist;
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt::{PageFaults, lock_all_memory};

    #[derive(Clone, Copy, Debug, ValueEnum)]
    enum Mode {
        Lpbk,
        Bypass,
    }

    #[derive(Parser, Debug)]
    #[command(name = "mrv296_host")]
    struct Args {
        /// Card BAR4 lease server (`ip:port`).
        #[arg(long, default_value = "10.10.0.2:7526")]
        card: String,
        /// Host BAR4 sysfs resource path.
        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar: String,
        /// Datapath mode (`lpbk` = RPM0 PCS loopback, `bypass` = direct BAR4->WC reflect).
        #[arg(long, value_enum, default_value = "lpbk")]
        mode: Mode,
        /// Wire L2+FCS packet size in bytes (`64`, `256`, `1024`, `1500`).
        #[arg(long, default_value_t = 64)]
        pkt_bytes: usize,
        /// Closed-loop concurrency window `W` (`1..=512`).
        #[arg(short = 'w', long, default_value_t = 1)]
        window: usize,
        /// Warmup packet count.
        #[arg(long, default_value_t = 50_000)]
        warmup: u64,
        /// Measured packet count.
        #[arg(long, default_value_t = 500_000)]
        count: u64,
        /// Handshake generation number (increment per run if reusing card process).
        #[arg(long, default_value_t = 1)]
        gen_id: u64,
        /// Emit a single JSON result line to stdout.
        #[arg(long)]
        json: bool,
        /// Extra EAL arguments (after `--`).
        #[arg(last = true)]
        eal_args: Vec<String>,
    }

    #[repr(C, align(64))]
    struct Line64([u8; 64]);

    #[repr(C, align(64))]
    struct AlignedBuf([u8; 2048]);

    #[inline(always)]
    fn build_and_send(
        buf: &mut AlignedBuf,
        bar4_base: *mut u8,
        seq: u64,
        t0: u64,
        l2_len: usize,
        n_lines: usize,
        c_off: usize,
    ) {
        let s_off = slot_offset(seq);
        let tag = frame_tag(seq, t0, l2_len as u64);
        let ctrl = pack_ctrl32(seq);

        // Header fields in line 0
        buf.0[16..24].copy_from_slice(&seq.to_le_bytes());
        buf.0[24..32].copy_from_slice(&t0.to_le_bytes());
        buf.0[32..40].copy_from_slice(&FRAME_MAGIC.to_le_bytes());
        buf.0[40..48].copy_from_slice(&tag.to_le_bytes());
        // Trailing seq copy inside wire L2 payload `[l2_len - 8 .. l2_len)`
        buf.0[(l2_len - 8)..l2_len].copy_from_slice(&seq.to_le_bytes());
        // ctrl32 in last 4 B of final 64 B line
        buf.0[c_off..(c_off + 4)].copy_from_slice(&ctrl.to_le_bytes());

        unsafe {
            let dst = bar4_base.add(s_off);
            let src = buf.0.as_ptr();
            if n_lines == 1 {
                movdir64b(dst, &*(src as *const Line64));
            } else {
                for line in 0..(n_lines - 1) {
                    movdir64b(
                        dst.add(line * 64),
                        &*(src.add(line * 64) as *const Line64),
                    );
                }
                sfence();
                movdir64b(
                    dst.add((n_lines - 1) * 64),
                    &*(src.add((n_lines - 1) * 64) as *const Line64),
                );
            }
        }
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        if !has_movdir64b() {
            return Err("CPU lacks MOVDIR64B".into());
        }
        if args.pkt_bytes < 64 || args.pkt_bytes > 1500 {
            return Err(format!("pkt_bytes must be in 64..=1500, got {}", args.pkt_bytes).into());
        }
        let l2_len = args.pkt_bytes - 4; // 4 B HW FCS
        let n_lines = lines_for_l2(l2_len);
        let c_off = ctrl32_offset(l2_len);
        if args.window == 0 || args.window > RING_SLOTS / 2 {
            return Err(format!("window must be in 1..={}", RING_SLOTS / 2).into());
        }

        let mut eal_argv = vec!["mrv296_host".to_string()];
        eal_argv.extend(args.eal_args.iter().cloned());
        if !eal_argv.iter().any(|a| a == "-a" || a == "--allow") {
            eal_argv.push("-a".to_string());
            eal_argv.push("0000:99:02.0".to_string());
        }
        let (eal, _) = Eal::init(eal_argv)?;
        let tsc_hz = eal.tsc_hz() as f64;
        let socket = Port::socket_of(&eal, 0);

        // Start VF0 so VFIO enables Bus Master Enable (BME) and IOMMU DMA for PEM0 WC writes.
        let sdp_pool = Mempool::new_with_buf_size(&eal, "m296_sdp", 4096, 2176, socket)?;
        let _vf_port = Port::start_with_opts_rss(&eal, 0, &sdp_pool, 1, 2048, 2048, None, false)?;

        let lease = Lease::acquire(&args.card)?;
        let slot = lease.map_slot(&args.bar)?;
        slot.check()?;

        let rx_mz = Memzone::reserve_contiguous(&eal, "m296_rx_zone", RING_BYTES, socket, 2 * 1024 * 1024)?;
        unsafe { std::ptr::write_bytes(rx_mz.as_ptr(), 0, RING_BYTES) };
        let rx_iova = rx_mz.iova();
        let mode_code = match args.mode {
            Mode::Lpbk => MODE_LPBK_RPM0,
            Mode::Bypass => MODE_BYPASS,
        };

        // Handshake with card
        let card_cores = slot.read_u64(CTRL_CARD_CORES);
        slot.write_u64(CTRL_RX_ZONE_IOVA, rx_iova);
        slot.write_u64(CTRL_PKT_LEN, l2_len as u64);
        slot.write_u64(CTRL_MODE, mode_code);
        sfence();
        slot.write_u64(CTRL_HOST_GEN, args.gen_id);

        let hs_start = Instant::now();
        loop {
            slot.check()?;
            if slot.read_u64(CTRL_CARD_GEN) == args.gen_id {
                break;
            }
            if hs_start.elapsed() > Duration::from_secs(5) {
                return Err("timed out waiting for card CTRL_CARD_GEN ack".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        let _ = lock_all_memory();
        let mut pf_before = PageFaults::snapshot()?;
        let mut tx_buf = AlignedBuf([0u8; 2048]);
        tx_buf.0[0..6].copy_from_slice(&DST_MAC);
        tx_buf.0[6..12].copy_from_slice(&SRC_MAC);
        tx_buf.0[12..14].copy_from_slice(&ETHERTYPE_EXP.to_be_bytes());
        for i in 48..(l2_len - 8) {
            tx_buf.0[i] = (i as u8).wrapping_mul(31).wrapping_add(7);
        }

        let bar4_base = slot.as_ptr();
        let rx_base = rx_mz.as_ptr();
        let w = args.window;
        let total = args.warmup + args.count;
        let mut hist = FastHist::new();
        hist.record_ns(1000);
        hist.reset();
        let mut sent = 0u64;
        let mut recvd = 0u64;
        let mut bad = 0u64;
        let mut torn = 0u64;
        let mut lost = 0u64;

        let mut meas_start = Instant::now();
        let mut t0_ring = vec![0u64; RING_SLOTS];

        // Prime initial window W
        while (sent - recvd) < w as u64 && sent < total {
            let seq = sent + 1;
            let t0 = rdtsc_after_loads();
            t0_ring[((seq - 1) as usize) & (RING_SLOTS - 1)] = t0;
            build_and_send(&mut tx_buf, bar4_base, seq, t0, l2_len, n_lines, c_off);
            sent += 1;
        }

        let mut stall_spins = 0u64;
        while recvd < total {
            let expect_seq = recvd + 1;
            let s_off = slot_offset(expect_seq);
            let expect_ctrl = pack_ctrl32(expect_seq);
            let rx_slot = unsafe { rx_base.add(s_off) };
            let got_ctrl = unsafe { (rx_slot.add(c_off) as *const u32).read_volatile() };
            if got_ctrl == expect_ctrl {
                let t1 = rdtsc_after_loads();
                stall_spins = 0;

                // Verify payload integrity
                let got_seq = unsafe { (rx_slot.add(16) as *const u64).read_unaligned() };
                let got_t0 = unsafe { (rx_slot.add(24) as *const u64).read_unaligned() };
                let got_magic = unsafe { (rx_slot.add(32) as *const u64).read_unaligned() };
                let got_tag = unsafe { (rx_slot.add(40) as *const u64).read_unaligned() };
                let got_tail_seq =
                    unsafe { (rx_slot.add(l2_len - 8) as *const u64).read_unaligned() };
                let expect_t0 = t0_ring[((expect_seq - 1) as usize) & (RING_SLOTS - 1)];
                let expect_tag = frame_tag(expect_seq, expect_t0, l2_len as u64);

                if got_seq != expect_seq || got_magic != FRAME_MAGIC || got_tag != expect_tag {
                    bad += 1;
                } else if got_tail_seq != expect_seq || got_t0 != expect_t0 {
                    torn += 1;
                }

                recvd += 1;
                if recvd == args.warmup {
                    pf_before = PageFaults::snapshot()?;
                    meas_start = Instant::now();
                } else if recvd > args.warmup {
                    let cyc = t1.saturating_sub(expect_t0);
                    let ns = ((cyc as f64) * 1e9 / tsc_hz) as u64;
                    hist.record_ns(ns);
                }

                // Replenish window
                if sent < total {
                    let next_seq = sent + 1;
                    let t0 = rdtsc_after_loads();
                    t0_ring[((next_seq - 1) as usize) & (RING_SLOTS - 1)] = t0;
                    build_and_send(&mut tx_buf, bar4_base, next_seq, t0, l2_len, n_lines, c_off);
                    sent += 1;
                }
            } else {
                stall_spins += 1;
                if (stall_spins & 0xFFFFF) == 0 {
                    slot.check()?;
                    if stall_spins > 500_000_000 {
                        lost = total - recvd;
                        break;
                    }
                }
            }
        }

        let elapsed_s = meas_start.elapsed().as_secs_f64();
        let pf_after = PageFaults::snapshot()?;
        let minor_pf = pf_after.minor.saturating_sub(pf_before.minor);
        let major_pf = pf_after.major.saturating_sub(pf_before.major);

        let measured = recvd.saturating_sub(args.warmup);
        let mpps = (measured as f64) / elapsed_s / 1e6;
        let wire_bytes = (args.pkt_bytes + 20) as f64; // +20 B preamble/SFD/IFG
        let gbps = mpps * wire_bytes * 8.0 / 1000.0;
        let inv_rate_us = if mpps > 0.0 { 1.0 / mpps } else { 0.0 };

        let avg_us = hist.mean_us();
        let p50_us = hist.pct_us(0.50);
        let p90_us = hist.pct_us(0.90);
        let p99_us = hist.pct_us(0.99);
        let p999_us = hist.pct_us(0.999);
        let min_us = hist.min_us();
        let max_us = hist.max_us();
        let w_actual = mpps * avg_us;

        let mode_str = match args.mode {
            Mode::Lpbk => "lpbk_rpm0",
            Mode::Bypass => "bypass",
        };
        let topo_str = if card_cores >= 2 { "split_1_1" } else { "mixed_1c" };

        if args.json {
            println!(
                "{{\"mode\":\"{mode_str}\",\"topology\":\"{topo_str}\",\"card_cores\":{card_cores},\"pkt_bytes\":{},\"l2_len\":{l2_len},\"w\":{w},\"count\":{measured},\"elapsed_s\":{elapsed_s:.6},\"mpps\":{mpps:.4},\"gbps\":{gbps:.3},\"avg_us\":{avg_us:.4},\"p50_us\":{p50_us:.4},\"p90_us\":{p90_us:.4},\"p99_us\":{p99_us:.4},\"p999_us\":{p999_us:.4},\"min_us\":{min_us:.4},\"max_us\":{max_us:.4},\"inv_rate_us\":{inv_rate_us:.4},\"w_actual\":{w_actual:.3},\"bad\":{bad},\"torn\":{torn},\"lost\":{lost},\"minor_pf\":{minor_pf},\"major_pf\":{major_pf}}}",
                args.pkt_bytes
            );
        } else {
            println!(
                "mode={mode_str} topo={topo_str} pkt={}B(l2={l2_len}B) W={w} n={measured} rate={mpps:.4} Mpps ({gbps:.2} Gbps) | avg={avg_us:.3} p50={p50_us:.3} p90={p90_us:.3} p99={p99_us:.3} p99.9={p999_us:.3} min={min_us:.3} max={max_us:.3} us | 1/rate={inv_rate_us:.3} us W_act={w_actual:.2} | bad={bad} torn={torn} lost={lost} pf={minor_pf}/{major_pf}",
                args.pkt_bytes
            );
        }

        if bad > 0 || torn > 0 || lost > 0 {
            return Err(format!("verification failed: bad={bad} torn={torn} lost={lost}").into());
        }
        Ok(())
    }
}
