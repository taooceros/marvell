//! MRV-285 Host-Side RX CPU Occupancy Benchmark (`saturn cpu40 @ 3.90 GHz`)
//! (`mercury` <-> CN106 `mrv285_card` <-> `saturn mrv285_host`).
//!
//! Single-variable Occam's Razor Host-RX ablation ladder (`--rx-opt` / `--umwait` / `--workload-mode`):
//! - `r0`: MRV-284 `H2` baseline (per-packet 4-beat `rx_zone` poll + full reset/restore)
//! - `r1`: Zero-writeback / minimal-reset `rx_zone` (`rx-sink`: 0 stores; `maglev`: drop `+0/+30` restore)
//! - `r2`: Ensō-style batched `prod_idx` notification (`1` load per batch of `B <= 64`, 0 per-pkt
//!         4-beat checks, 0 post-`MOVDIR64B` restores; `R3` varies ring count `8 -> 4 -> 1` under `r2`)
//! - `r4`: `r2` + CN106 `NIX_CQE_HDR_S.tag` HW RSS hash offload in `[60..64)` (`RssFlowTable` exact
//!         64-bit 5-tuple match skipping 21-step `jhash_3words` on hit; `0` collisions, `0` misrouted!)
//! - `+ --umwait c01|c02` (`R5`): Sapphire Rapids userspace `UMONITOR`/`UMWAIT` on `rx_meta[0].prod_idx`
//!         for single-ring low/medium-load silicon occupancy savings (`unhalted_pct = ref_cycles / wall_tsc`).

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv285_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::fs;
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk::{Eal, Mempool, Memzone, Port, rdtsc, rdtsc_after_loads};
    use mrv195::{
        BAR4_CELL_STRIDE_DEFAULT, BAR4_TOTAL_RING_BYTES, CTRL_BAR4_STRIDE, CTRL_CARD_ACK_GEN,
        CTRL_CARD_CORES, CTRL_CARD_TX_CORES, CTRL_CREDIT_HYST, CTRL_HOST_READY_GEN,
        CTRL_RX_ZONE_IOVA, RX_ZONE_BYTES, SDP_MBUF_BUF_SIZE, SDP_MTU,
    };
    use mrv279::zc::{
        CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, CTRL_ZC_LINES, CTRL_ZC_MODE, ZC_MODE_VEC4,
    };
    use mrv285::waitpkg::{has_waitpkg, tpause, umonitor, umwait};
    use mrv285::{
        Aligned64, CTRL_CARD_RX_PROTO, FastFlowTable, FastMaglevShared, MAGLEV_DEFAULT_BACKENDS,
        MAX_RAW_LANES, RAW_HOST_CTRL_PORT, RX_PROTO_4BEAT, RX_PROTO_BATCH_PROD,
        RX_PROTO_BATCH_PROD_RSS, RX_SLOT_MASK, RssFlowTable, RxPollStatus, bar4_rx_cons_offset,
        extract_5tuple_vip_words, jhash_3words, load_exact_key64, load_hw_rss_tag, load_prod_idx,
        load_tail_q3, patch_rx_cell_inplace, patch_rx_cell_r2, poll_rx_inplace,
        reset_rx_slot_4beat_zero, restore_rx_beats_inplace, restore_rx_q3_only,
        run_app_compute_rounds, rx_meta_offset, verify_beats_q0_q12_inplace,
        verify_pristine_rx_pkt, verify_stamped_rx_pkt,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt::{PageFaults, lock_all_memory};

    const CTRL_CPU: usize = 56;
    const LANE_DRAIN_CAP: usize = 64;
    const RX_CONS_REPORT_STEP: u64 = 256;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkloadMode {
        Maglev,
        RxSink,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxOpt {
        R0,
        R1,
        R2,
        R4,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum UmwaitMode {
        Off,
        C01,
        C02,
        TpauseC01,
        TpauseC02,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = WorkloadMode::Maglev)]
        workload_mode: WorkloadMode,
        #[arg(long, value_enum, default_value_t = RxOpt::R0)]
        rx_opt: RxOpt,
        #[arg(long, value_enum, default_value_t = UmwaitMode::Off)]
        umwait: UmwaitMode,
        /// Consecutive empty sweeps before arming `UMONITOR`/`UMWAIT` (`0` = immediate sleep).
        #[arg(long, default_value_t = 0)]
        umwait_spin: u32,
        /// `UMWAIT` TSC timeout per call (kernel `max_time = 100000` ticks ≈ `45.5 us`).
        #[arg(long, default_value_t = 90_000)]
        umwait_tsc: u64,
        /// Extra throughput-bound per-packet independent compute rounds (`0` = off, `1..=8`).
        #[arg(long, default_value_t = 0)]
        app_rounds: u32,
        /// In `--workload-mode rx-sink`, run per-flow 1024-entry table accounting (`SW jhash` vs `R4 HW RSS`).
        #[arg(long)]
        rx_demux: bool,
        /// In `--workload-mode rx-sink`, run full 4-beat payload integrity audit on every packet (Stage 0).
        #[arg(long)]
        verify_rx: bool,
        #[arg(long)]
        dst_ip_only: bool,
        #[arg(long, default_value = "10.10.0.2:7526")]
        card: String,
        #[arg(long, default_value = "10.10.0.2:7559")]
        card_sync: String,
        #[arg(long, default_value = "127.0.0.1:7561")]
        ctrl: String,
        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar4: String,
        #[arg(long, default_value_t = 1)]
        host_cores: usize,
        #[arg(long, default_value_t = MAGLEV_DEFAULT_BACKENDS)]
        nb_backends: usize,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pmu: bool,
    }

    // -------------------------------------------------------------------------
    // 100% Non-Multiplexed Host Core (3 Fixed + 6 GP) + Socket-1 Uncore PMU
    // -------------------------------------------------------------------------
    const SOCKET1_UNCORE_CPU: i32 = 32;
    const REF_HZ: f64 = 2.2e9;

    #[repr(C)]
    #[derive(Default)]
    struct PerfEventAttr {
        type_: u32,
        size: u32,
        config: u64,
        sample_period_or_freq: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events_or_watermark: u32,
        bp_type: u32,
        config1: u64,
        config2: u64,
        branch_sample_type: u64,
        sample_regs_user: u64,
        sample_stack_user: u32,
        clockid: i32,
        sample_regs_intr: u64,
        aux_watermark: u32,
        sample_max_stack: u16,
        __reserved_2: u16,
        aux_sample_size: u32,
        __reserved_3: u32,
        sig_data: u64,
        config3: u64,
    }

    const PERF_TYPE_HARDWARE: u32 = 0;
    const PERF_TYPE_SOFTWARE: u32 = 1;
    const PERF_TYPE_HW_CACHE: u32 = 3;
    const PERF_TYPE_RAW: u32 = 4;
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const PERF_COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;
    const PERF_COUNT_HW_BRANCH_MISSES: u64 = 5;
    const PERF_COUNT_HW_REF_CPU_CYCLES: u64 = 9;
    const PERF_COUNT_SW_PAGE_FAULTS: u64 = 2;
    const CORE_LLC_LOAD_MISSES: u64 = 0x10002;
    const CORE_LD_BLOCKS_STORE_FORWARD: u64 = 0x0203;
    const CORE_MEM_ALL_LOADS: u64 = 0x81d0;
    const CORE_MEM_ALL_STORES: u64 = 0x82d0;

    const CHA_TOR_INSERTS_IA_WCILF: u64 = 0x00c8_67ff_0000_0135;
    const CHA_TOR_INSERTS_IO_HIT_ITOM: u64 = 0x00cc_43fd_0000_0435;
    const CHA_TOR_INSERTS_IO_MISS_ITOM: u64 = 0x00cc_43fe_0000_0435;
    const UNCORE_CLOCKTICKS: u64 = 0x01;
    const IIO_TXN_REQ_BY_CPU_MEM_WRITE: u64 = 0x0007_0ff0_0000_01c1;
    const IIO_DATA_REQ_OF_CPU_MEM_WRITE: u64 = 0x0007_0ff0_0000_0184;
    const IIO_DATA_REQ_OF_CPU_MEM_READ: u64 = 0x0007_0ff0_0000_0484;
    const IMC_CAS_COUNT_READ: u64 = 0xcf05;
    const IMC_CAS_COUNT_WRITE: u64 = 0xf005;

    const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
    const PERF_ATTR_FLAG_DISABLED: u64 = 1 << 0;
    const PERF_EVENT_IOC_ENABLE: libc::c_ulong = 0x2400;
    const PERF_EVENT_IOC_DISABLE: libc::c_ulong = 0x2401;

    struct PerfCounter {
        fd: RawFd,
    }

    #[derive(Clone, Copy, Default)]
    struct Sample {
        val: u64,
        enabled_ns: u64,
        running_ns: u64,
    }

    impl Sample {
        fn delta(self, earlier: Self) -> Self {
            Sample {
                val: self.val.saturating_sub(earlier.val),
                enabled_ns: self.enabled_ns.saturating_sub(earlier.enabled_ns),
                running_ns: self.running_ns.saturating_sub(earlier.running_ns),
            }
        }
        fn pct(self) -> f64 {
            if self.enabled_ns == 0 {
                100.0
            } else {
                (self.running_ns as f64 / self.enabled_ns as f64) * 100.0
            }
        }
    }

    impl PerfCounter {
        fn open(type_: u32, config: u64, cpu: i32) -> io::Result<Self> {
            let attr = PerfEventAttr {
                type_,
                size: size_of::<PerfEventAttr>() as u32,
                config,
                read_format: PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING,
                flags: PERF_ATTR_FLAG_DISABLED,
                ..Default::default()
            };
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_perf_event_open,
                    &raw const attr,
                    -1i32 as libc::pid_t,
                    cpu as libc::c_int,
                    -1i32 as libc::c_int,
                    0 as libc::c_ulong,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let c = PerfCounter { fd: fd as RawFd };
            if unsafe { libc::ioctl(c.fd, PERF_EVENT_IOC_ENABLE, 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(c)
        }

        fn read(&self) -> Sample {
            let mut buf = [0u64; 3];
            let n = unsafe {
                libc::read(
                    self.fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    size_of::<[u64; 3]>(),
                )
            };
            if n == size_of::<[u64; 3]>() as isize {
                Sample {
                    val: buf[0],
                    enabled_ns: buf[1],
                    running_ns: buf[2],
                }
            } else {
                Sample::default()
            }
        }
    }

    impl Drop for PerfCounter {
        fn drop(&mut self) {
            unsafe {
                libc::ioctl(self.fd, PERF_EVENT_IOC_DISABLE, 0);
                libc::close(self.fd);
            }
        }
    }

    fn read_pmu_type(name: &str) -> Result<u32, Box<dyn Error>> {
        let p = format!("/sys/bus/event_source/devices/{name}/type");
        let s = fs::read_to_string(&p).map_err(|e| format!("read {p}: {e}"))?;
        Ok(s.trim().parse::<u32>()?)
    }

    struct HostPmu {
        cpu: i32,
        cycles: PerfCounter,
        ref_cycles: PerfCounter,
        instr: PerfCounter,
        page_faults: PerfCounter,
        llc_load_misses: PerfCounter,
        ld_blocks_sf: PerfCounter,
        mem_loads: PerfCounter,
        mem_stores: PerfCounter,
        branch_instr: PerfCounter,
        branch_misses: PerfCounter,
        cha_wcilf: Vec<PerfCounter>,
        cha_io_hit: Vec<PerfCounter>,
        cha_io_miss: Vec<PerfCounter>,
        mesh_clk: PerfCounter,
        iio1_cpu_wr: PerfCounter,
        iio1_inb_wr: PerfCounter,
        iio1_inb_rd: PerfCounter,
        imc_rd: Vec<PerfCounter>,
        imc_wr: Vec<PerfCounter>,
    }

    #[derive(Clone)]
    struct HostSnap {
        cpu: i32,
        cycles: Sample,
        ref_cycles: Sample,
        instr: Sample,
        page_faults: Sample,
        llc_load_misses: Sample,
        ld_blocks_sf: Sample,
        mem_loads: Sample,
        mem_stores: Sample,
        branch_instr: Sample,
        branch_misses: Sample,
        cha_wcilf: Vec<Sample>,
        cha_io_hit: Vec<Sample>,
        cha_io_miss: Vec<Sample>,
        mesh_clk: Sample,
        iio1_cpu_wr: Sample,
        iio1_inb_wr: Sample,
        iio1_inb_rd: Sample,
        imc_rd: Vec<Sample>,
        imc_wr: Vec<Sample>,
    }

    impl HostPmu {
        fn open(cpu: i32) -> Result<Self, Box<dyn Error>> {
            let cycles = PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_CPU_CYCLES, cpu)?;
            let ref_cycles = PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_REF_CPU_CYCLES, cpu)?;
            let instr = PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_INSTRUCTIONS, cpu)?;
            let page_faults = PerfCounter::open(PERF_TYPE_SOFTWARE, PERF_COUNT_SW_PAGE_FAULTS, cpu)?;
            // 6 GP counters: verified 100.00% non-multiplexed on Sapphire Rapids cpu40!
            let llc_load_misses = PerfCounter::open(PERF_TYPE_HW_CACHE, CORE_LLC_LOAD_MISSES, cpu)?;
            let ld_blocks_sf = PerfCounter::open(PERF_TYPE_RAW, CORE_LD_BLOCKS_STORE_FORWARD, cpu)?;
            let mem_loads = PerfCounter::open(PERF_TYPE_RAW, CORE_MEM_ALL_LOADS, cpu)?;
            let mem_stores = PerfCounter::open(PERF_TYPE_RAW, CORE_MEM_ALL_STORES, cpu)?;
            let branch_instr = PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_BRANCH_INSTRUCTIONS, cpu)?;
            let branch_misses = PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_BRANCH_MISSES, cpu)?;

            let (mut cha_wcilf, mut cha_io_hit, mut cha_io_miss) =
                (Vec::with_capacity(32), Vec::with_capacity(32), Vec::with_capacity(32));
            for i in 0..32 {
                let t = read_pmu_type(&format!("uncore_cha_{i}"))?;
                cha_wcilf.push(PerfCounter::open(t, CHA_TOR_INSERTS_IA_WCILF, SOCKET1_UNCORE_CPU)?);
                cha_io_hit.push(PerfCounter::open(t, CHA_TOR_INSERTS_IO_HIT_ITOM, SOCKET1_UNCORE_CPU)?);
                cha_io_miss.push(PerfCounter::open(t, CHA_TOR_INSERTS_IO_MISS_ITOM, SOCKET1_UNCORE_CPU)?);
            }
            let mesh_clk = PerfCounter::open(
                read_pmu_type("uncore_m2pcie_1")?,
                UNCORE_CLOCKTICKS,
                SOCKET1_UNCORE_CPU,
            )?;
            let iio1_t = read_pmu_type("uncore_iio_1")?;
            let iio1_cpu_wr = PerfCounter::open(iio1_t, IIO_TXN_REQ_BY_CPU_MEM_WRITE, SOCKET1_UNCORE_CPU)?;
            let iio1_inb_wr = PerfCounter::open(iio1_t, IIO_DATA_REQ_OF_CPU_MEM_WRITE, SOCKET1_UNCORE_CPU)?;
            let iio1_inb_rd = PerfCounter::open(iio1_t, IIO_DATA_REQ_OF_CPU_MEM_READ, SOCKET1_UNCORE_CPU)?;

            let (mut imc_rd, mut imc_wr) = (Vec::with_capacity(8), Vec::with_capacity(8));
            for i in 0..8 {
                let t = read_pmu_type(&format!("uncore_imc_{i}"))?;
                imc_rd.push(PerfCounter::open(t, IMC_CAS_COUNT_READ, SOCKET1_UNCORE_CPU)?);
                imc_wr.push(PerfCounter::open(t, IMC_CAS_COUNT_WRITE, SOCKET1_UNCORE_CPU)?);
            }
            Ok(HostPmu {
                cpu,
                cycles,
                ref_cycles,
                instr,
                page_faults,
                llc_load_misses,
                ld_blocks_sf,
                mem_loads,
                mem_stores,
                branch_instr,
                branch_misses,
                cha_wcilf,
                cha_io_hit,
                cha_io_miss,
                mesh_clk,
                iio1_cpu_wr,
                iio1_inb_wr,
                iio1_inb_rd,
                imc_rd,
                imc_wr,
            })
        }

        fn snapshot(&self) -> HostSnap {
            HostSnap {
                cpu: self.cpu,
                cycles: self.cycles.read(),
                ref_cycles: self.ref_cycles.read(),
                instr: self.instr.read(),
                page_faults: self.page_faults.read(),
                llc_load_misses: self.llc_load_misses.read(),
                ld_blocks_sf: self.ld_blocks_sf.read(),
                mem_loads: self.mem_loads.read(),
                mem_stores: self.mem_stores.read(),
                branch_instr: self.branch_instr.read(),
                branch_misses: self.branch_misses.read(),
                cha_wcilf: self.cha_wcilf.iter().map(PerfCounter::read).collect(),
                cha_io_hit: self.cha_io_hit.iter().map(PerfCounter::read).collect(),
                cha_io_miss: self.cha_io_miss.iter().map(PerfCounter::read).collect(),
                mesh_clk: self.mesh_clk.read(),
                iio1_cpu_wr: self.iio1_cpu_wr.read(),
                iio1_inb_wr: self.iio1_inb_wr.read(),
                iio1_inb_rd: self.iio1_inb_rd.read(),
                imc_rd: self.imc_rd.iter().map(PerfCounter::read).collect(),
                imc_wr: self.imc_wr.iter().map(PerfCounter::read).collect(),
            }
        }
    }

    fn format_host_pmu(s0: &HostSnap, s1: &HostSnap, wall_s: f64, rx_pkts: u64) -> String {
        let mut min_pct = 100.0f64;
        let mut track = |d: Sample| {
            let p = d.pct();
            if p < min_pct {
                min_pct = p;
            }
            d.val
        };
        let cyc = track(s1.cycles.delta(s0.cycles));
        let ref_cyc = track(s1.ref_cycles.delta(s0.ref_cycles));
        let ins = track(s1.instr.delta(s0.instr));
        let pf = track(s1.page_faults.delta(s0.page_faults));
        let llc_m = track(s1.llc_load_misses.delta(s0.llc_load_misses));
        let ld_sf = track(s1.ld_blocks_sf.delta(s0.ld_blocks_sf));
        let loads = track(s1.mem_loads.delta(s0.mem_loads));
        let stores = track(s1.mem_stores.delta(s0.mem_stores));
        let br = track(s1.branch_instr.delta(s0.branch_instr));
        let brm = track(s1.branch_misses.delta(s0.branch_misses));
        let mesh = track(s1.mesh_clk.delta(s0.mesh_clk));
        let iio_cwr = track(s1.iio1_cpu_wr.delta(s0.iio1_cpu_wr));
        let iio_iwr = track(s1.iio1_inb_wr.delta(s0.iio1_inb_wr));
        let iio_ird = track(s1.iio1_inb_rd.delta(s0.iio1_inb_rd));

        let mut sum_vec = |a: &[Sample], b: &[Sample]| -> u64 {
            a.iter().zip(b.iter()).map(|(x, y)| track(y.delta(*x))).sum()
        };
        let wcilf = sum_vec(&s0.cha_wcilf, &s1.cha_wcilf);
        let io_hit = sum_vec(&s0.cha_io_hit, &s1.cha_io_hit);
        let io_miss = sum_vec(&s0.cha_io_miss, &s1.cha_io_miss);
        let imc_r = sum_vec(&s0.imc_rd, &s1.imc_rd);
        let imc_w = sum_vec(&s0.imc_wr, &s1.imc_wr);

        let ghz = if ref_cyc > 0 { (cyc as f64 / ref_cyc as f64) * (REF_HZ / 1e9) } else { 0.0 };
        let ipc = if cyc > 0 { ins as f64 / cyc as f64 } else { 0.0 };
        let unhalted_pct = if wall_s > 0.0 {
            (ref_cyc as f64 / (wall_s * REF_HZ)) * 100.0
        } else {
            0.0
        };
        let mesh_ghz = if wall_s > 0.0 { mesh as f64 / wall_s / 1e9 } else { 0.0 };
        let itom_tot = io_hit + io_miss;
        let ddio_hit_pct = if itom_tot > 0 { io_hit as f64 * 100.0 / itom_tot as f64 } else { 0.0 };
        let imc_total_bytes = (imc_r + imc_w) * 64;
        let imc_gbps = if wall_s > 0.0 { (imc_total_bytes as f64) / wall_s / 1e9 } else { 0.0 };
        let div = rx_pkts.max(1) as f64;
        let cyc_p = if rx_pkts > 0 { cyc as f64 / div } else { 0.0 };
        let ins_p = if rx_pkts > 0 { ins as f64 / div } else { 0.0 };
        let ld_p = if rx_pkts > 0 { loads as f64 / div } else { 0.0 };
        let st_p = if rx_pkts > 0 { stores as f64 / div } else { 0.0 };
        let br_p = if rx_pkts > 0 { br as f64 / div } else { 0.0 };
        let brm_p = if rx_pkts > 0 { brm as f64 / div } else { 0.0 };
        let sf_p = if rx_pkts > 0 { ld_sf as f64 / div } else { 0.0 };
        let llcm_p = if rx_pkts > 0 { llc_m as f64 / div } else { 0.0 };

        format!(
            "{{\"cpu\":{},\"cycles\":{},\"ref_cycles\":{},\"instructions\":{},\"ghz\":{:.4},\"ipc\":{:.4},\
             \"unhalted_pct\":{:.2},\"cycles_per_pkt\":{:.2},\"instr_per_pkt\":{:.2},\
             \"loads_per_pkt\":{:.2},\"stores_per_pkt\":{:.2},\
             \"branches_per_pkt\":{:.2},\"branch_misses_per_pkt\":{:.4},\
             \"ld_blocks_sf\":{},\"ld_blocks_sf_per_pkt\":{:.4},\
             \"page_faults\":{},\"llc_load_misses\":{},\"llc_misses_per_pkt\":{:.5},\
             \"cha_ia_wcilf\":{},\"cha_io_hit_itom\":{},\"cha_io_miss_itom\":{},\"ddio_hit_pct\":{:.3},\
             \"mesh_ghz\":{:.4},\"iio1_cpu_wr\":{},\"iio1_inb_wr\":{},\"iio1_inb_rd\":{},\
             \"imc_cas_rd\":{},\"imc_cas_wr\":{},\"imc_gbps\":{:.4},\"min_running_pct\":{:.2}}}",
            s1.cpu, cyc, ref_cyc, ins, ghz, ipc, unhalted_pct, cyc_p, ins_p, ld_p, st_p, br_p, brm_p,
            ld_sf, sf_p, pf, llc_m, llcm_p, wcilf, io_hit, io_miss, ddio_hit_pct, mesh_ghz,
            iio_cwr, iio_iwr, iio_ird, imc_r, imc_w, imc_gbps, min_pct
        )
    }

    fn pin_thread(cpu: usize) {
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set);
        }
    }

    #[inline(never)]
    fn prefault_stack() {
        let mut buf = [0u8; 64 * 1024];
        for i in (0..buf.len()).step_by(4096) {
            unsafe { std::ptr::write_volatile(&mut buf[i], (i & 0xff) as u8) };
        }
        std::hint::black_box(&buf);
    }

    fn read_numa_maps_huge() -> String {
        let (mut n0, mut n1, mut kb) = (0u64, 0u64, 0u64);
        if let Ok(s) = fs::read_to_string("/proc/self/numa_maps") {
            for line in s.lines() {
                if !line.contains("huge") {
                    continue;
                }
                for tok in line.split_whitespace() {
                    if let Some(v) = tok.strip_prefix("N0=") {
                        n0 += v.parse::<u64>().unwrap_or(0);
                    } else if let Some(v) = tok.strip_prefix("N1=") {
                        n1 += v.parse::<u64>().unwrap_or(0);
                    } else if let Some(v) = tok.strip_prefix("kernelpagesize_kB=") {
                        kb = v.parse::<u64>().unwrap_or(0);
                    }
                }
            }
        }
        format!("page_kb={kb},N0={n0},N1={n1}")
    }

    #[derive(Clone, Default)]
    struct HostStats {
        t_reset_tsc: u64,
        dt_s: f64,
        rx_rpcs: u64,
        tx_rpcs: u64,
        rx_acc: u64,
        flow_hits: u64,
        flow_misses: u64,
        flow_evictions: u64,
        bad: u64,
        torn: u64,
        wc_split_retries: u64,
        bar4_lines_written: u64,
        empty_polls: u64,
        busy_polls: u64,
        prod_batches: u64,
        busy_tsc: u64,
        umwait_calls: u64,
        umwait_wakes: u64,
        umwait_timeouts: u64,
        page_faults: u64,
        minor_pf: u64,
        major_pf: u64,
        pmu_json: String,
    }

    impl HostStats {
        fn reset(&mut self, now_tsc: u64) {
            *self = HostStats::default();
            self.t_reset_tsc = now_tsc;
            self.pmu_json = "null".to_string();
        }
        fn add_from(&mut self, o: &HostStats) {
            self.rx_rpcs += o.rx_rpcs;
            self.tx_rpcs += o.tx_rpcs;
            self.rx_acc ^= o.rx_acc;
            self.flow_hits += o.flow_hits;
            self.flow_misses += o.flow_misses;
            self.flow_evictions += o.flow_evictions;
            self.bad += o.bad;
            self.torn += o.torn;
            self.wc_split_retries += o.wc_split_retries;
            self.bar4_lines_written += o.bar4_lines_written;
            self.empty_polls += o.empty_polls;
            self.busy_polls += o.busy_polls;
            self.prod_batches += o.prod_batches;
            self.busy_tsc += o.busy_tsc;
            self.umwait_calls += o.umwait_calls;
            self.umwait_wakes += o.umwait_wakes;
            self.umwait_timeouts += o.umwait_timeouts;
        }
        fn to_json(&self, tsc_hz: f64, numa: &str) -> String {
            let rx_mpps = if self.dt_s > 0.0 { self.rx_rpcs as f64 / self.dt_s / 1e6 } else { 0.0 };
            let tx_mpps = if self.dt_s > 0.0 { self.tx_rpcs as f64 / self.dt_s / 1e6 } else { 0.0 };
            let active_busy_pct = if self.dt_s > 0.0 && tsc_hz > 0.0 {
                100.0 * (self.busy_tsc as f64) / (self.dt_s * tsc_hz)
            } else {
                0.0
            };
            let busy_ns_per_pkt = if self.rx_rpcs > 0 && tsc_hz > 0.0 {
                (self.busy_tsc as f64 / tsc_hz) * 1e9 / (self.rx_rpcs as f64)
            } else {
                0.0
            };
            let avg_drain = if self.busy_polls > 0 {
                self.rx_rpcs as f64 / self.busy_polls as f64
            } else {
                0.0
            };
            let avg_batch_avail = if self.prod_batches > 0 {
                self.rx_rpcs as f64 / self.prod_batches as f64
            } else {
                0.0
            };
            let tot_l = self.flow_hits + self.flow_misses;
            let hit_pct = if tot_l > 0 { 100.0 * self.flow_hits as f64 / tot_l as f64 } else { 0.0 };
            format!(
                "{{\"dt_s\":{:.6},\"rx_rpcs\":{},\"tx_rpcs\":{},\"rx_mpps\":{:.6},\"tx_mpps\":{:.6},\
                 \"rx_acc\":{},\"flow_hits\":{},\"flow_misses\":{},\"flow_evictions\":{},\"flow_hit_pct\":{:.3},\
                 \"bad\":{},\"torn\":{},\"wc_split_retries\":{},\"bar4_lines\":{},\
                 \"empty_polls\":{},\"busy_polls\":{},\"prod_batches\":{},\"avg_drain\":{:.2},\"avg_batch_avail\":{:.2},\
                 \"active_busy_pct\":{:.2},\"busy_ns_per_pkt\":{:.3},\
                 \"umwait_calls\":{},\"umwait_wakes\":{},\"umwait_timeouts\":{},\
                 \"page_faults\":{},\"minor_pf\":{},\"major_pf\":{},\"numa\":\"{}\",\"pmu\":{}}}",
                self.dt_s, self.rx_rpcs, self.tx_rpcs, rx_mpps, tx_mpps,
                self.rx_acc, self.flow_hits, self.flow_misses, self.flow_evictions, hit_pct,
                self.bad, self.torn, self.wc_split_retries, self.bar4_lines_written,
                self.empty_polls, self.busy_polls, self.prod_batches, avg_drain, avg_batch_avail,
                active_busy_pct, busy_ns_per_pkt,
                self.umwait_calls, self.umwait_wakes, self.umwait_timeouts,
                self.page_faults, self.minor_pf, self.major_pf, numa, self.pmu_json
            )
        }
    }

    struct Coord {
        quit: AtomicBool,
        cmd_word: AtomicU64,
        done_gen: AtomicU64,
        worker_done: AtomicUsize,
        worker_snaps: Mutex<Vec<HostStats>>,
        cmd_lock: Mutex<()>,
        snap: Mutex<HostStats>,
    }

    impl Coord {
        fn new() -> Self {
            Self {
                quit: AtomicBool::new(false),
                cmd_word: AtomicU64::new(0),
                done_gen: AtomicU64::new(0),
                worker_done: AtomicUsize::new(0),
                worker_snaps: Mutex::new(Vec::new()),
                cmd_lock: Mutex::new(()),
                snap: Mutex::new(HostStats::default()),
            }
        }
        fn call(&self, cmd: u64) -> Option<HostStats> {
            let _g = self.cmd_lock.lock().unwrap();
            let prev = self.cmd_word.load(Ordering::Relaxed) >> 4;
            let next_gen = prev + 1;
            self.cmd_word.store((next_gen << 4) | (cmd & 0xf), Ordering::Release);
            let t0 = Instant::now();
            while self.done_gen.load(Ordering::Acquire) < next_gen {
                if t0.elapsed() > Duration::from_secs(5) {
                    return None;
                }
                std::thread::sleep(Duration::from_micros(100));
            }
            if cmd == 2 || cmd == 3 {
                Some(self.snap.lock().unwrap().clone())
            } else {
                Some(HostStats::default())
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn retry_torn_rx_cell(rx_ptr: *const u8, rseq: u64, tsc_hz: f64, stats: &mut HostStats) -> bool {
        stats.wc_split_retries += 1;
        let t_wait = rdtsc();
        let wait_limit = (tsc_hz / 1_000.0) as u64;
        loop {
            match unsafe { poll_rx_inplace(rx_ptr, rseq) } {
                RxPollStatus::Ready => return true,
                _ => {
                    if rdtsc().wrapping_sub(t_wait) > wait_limit {
                        stats.torn += 1;
                        return false;
                    }
                    std::hint::spin_loop();
                }
            }
        }
    }

    #[inline(always)]
    unsafe fn report_rx_cons_bar4(bar_base: *mut u8, lane: usize, cons_idx: u64) {
        let mut cell = Aligned64([0u8; 64]);
        cell.0[0..8].copy_from_slice(&cons_idx.to_le_bytes());
        unsafe {
            movdir64b(bar_base.add(bar4_rx_cons_offset(lane)), &cell);
        }
    }

    #[inline(always)]
    unsafe fn touch_rx_sink_pkt<const HW_RSS: bool, const RX_DEMUX: bool, const VERIFY_RX: bool, const FOUR_BEAT: bool>(
        rx_ptr: *const u8,
        app_rounds: u32,
        demux_tbl: &mut [u64; 1024],
        acc: &mut u64,
        bad: &mut u64,
    ) {
        if VERIFY_RX {
            let ok = if FOUR_BEAT {
                unsafe { verify_stamped_rx_pkt(rx_ptr) }
            } else {
                unsafe { verify_pristine_rx_pkt(rx_ptr) }
            };
            if !ok {
                *bad += 1;
            }
        }
        // Always touch the packet's L3/L4 header & metadata in DDIO L3 (never skip packet read!)
        let w_meta = unsafe { std::ptr::read_unaligned(rx_ptr.add(42) as *const u64) }.to_le();
        if RX_DEMUX {
            let h = if HW_RSS {
                unsafe { load_hw_rss_tag(rx_ptr) }
            } else {
                let (w0, w1, w2) = unsafe { extract_5tuple_vip_words(rx_ptr) };
                jhash_3words(w0, w1, w2, 0)
            };
            let idx = (h as usize) & 1023;
            unsafe {
                let slot = demux_tbl.get_unchecked_mut(idx);
                *slot = slot.wrapping_add(1);
            }
            *acc = acc.wrapping_add(w_meta ^ (h as u64));
        } else {
            let sip = unsafe { std::ptr::read_unaligned(rx_ptr.add(26) as *const u32) }.to_le() as u64;
            let ports = unsafe { std::ptr::read_unaligned(rx_ptr.add(34) as *const u32) }.to_le() as u64;
            *acc = acc.wrapping_add(w_meta ^ sip ^ ports);
        }
        if app_rounds > 0 {
            *acc ^= unsafe { run_app_compute_rounds(rx_ptr, app_rounds) } as u64;
        }
    }

    // =========================================================================
    // PATH 1A: Pure RX-Sink `R0` (4-beat + slot reset) & `R1` (4-beat RO)
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_rx_sink_4beat<
        const RESET_SLOT: bool,
        const SINGLE_LANE: bool,
        const RX_DEMUX: bool,
        const VERIFY_RX: bool,
    >(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        app_rounds: u32,
        tsc_hz: f64,
        rx_seq: &mut [u64; MAX_RAW_LANES],
        last_cons_rep: &mut [u64; MAX_RAW_LANES],
        demux_tbl: &mut [u64; 1024],
        stats: &mut HostStats,
    ) -> usize {
        let mut got = 0usize;
        let mut t_busy0 = 0u64;
        let mut acc = 0u64;
        let mut bad = 0u64;
        let loop_end = if SINGLE_LANE { c_start + 1 } else { c_end };

        for c in c_start..loop_end {
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let mut rseq = rx_seq[c];
            let mut rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
            if unsafe { load_tail_q3(rx_ptr) } != (rseq as u32) {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }
            let mut drained = 0usize;
            loop {
                let exp32 = rseq as u32;
                if !unsafe { verify_beats_q0_q12_inplace(rx_ptr, exp32) } {
                    if !retry_torn_rx_cell(rx_ptr, rseq, tsc_hz, stats) {
                        break;
                    }
                }
                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf = lane_base.add((((rseq.wrapping_add(1)) as usize) & RX_SLOT_MASK) << 6);
                    _mm_prefetch(pf as *const i8, _MM_HINT_T0);
                }
                unsafe {
                    touch_rx_sink_pkt::<false, RX_DEMUX, VERIFY_RX, true>(
                        rx_ptr, app_rounds, demux_tbl, &mut acc, &mut bad,
                    );
                }
                if RESET_SLOT {
                    unsafe { reset_rx_slot_4beat_zero(rx_ptr) };
                }
                rseq += 1;
                drained += 1;
                if drained >= LANE_DRAIN_CAP {
                    break;
                }
                rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
                if unsafe { load_tail_q3(rx_ptr) } != (rseq as u32) {
                    break;
                }
            }
            rx_seq[c] = rseq;
            let cons = rseq - 1;
            if cons.wrapping_sub(last_cons_rep[c]) >= RX_CONS_REPORT_STEP {
                unsafe { report_rx_cons_bar4(bar_base, c, cons) };
                last_cons_rep[c] = cons;
            }
            got += drained;
        }

        if got > 0 {
            stats.rx_rpcs += got as u64;
            stats.rx_acc = stats.rx_acc.wrapping_add(acc);
            stats.bad += bad;
            stats.busy_polls += 1;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
        }
        got
    }

    // =========================================================================
    // PATH 1B: Pure RX-Sink `R2` (batched `prod_idx`), `R3` (1-ring), `R4` (+HW RSS)
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_rx_sink_batch<
        const HW_RSS: bool,
        const SINGLE_LANE: bool,
        const RX_DEMUX: bool,
        const VERIFY_RX: bool,
    >(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        app_rounds: u32,
        rx_cons: &mut [u64; MAX_RAW_LANES],
        last_cons_rep: &mut [u64; MAX_RAW_LANES],
        demux_tbl: &mut [u64; 1024],
        stats: &mut HostStats,
    ) -> usize {
        let mut got = 0usize;
        let mut batches = 0u64;
        let mut t_busy0 = 0u64;
        let mut acc = 0u64;
        let mut bad = 0u64;
        let loop_end = if SINGLE_LANE { c_start + 1 } else { c_end };

        for c in c_start..loop_end {
            let meta_ptr = unsafe { rx_zone_ptr.add(rx_meta_offset(c)) };
            let cons = rx_cons[c];
            let prod = unsafe { load_prod_idx(meta_ptr) };
            let avail = prod.wrapping_sub(cons);
            if avail == 0 {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }
            batches += 1;
            let n = (avail as usize).min(LANE_DRAIN_CAP);
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let mut idx = (cons as usize) & RX_SLOT_MASK;
            // Counted zero-branch-mispredict loop! ZERO per-packet 4-beat checks, ZERO stores!
            for _ in 0..n {
                let rx_ptr = unsafe { lane_base.add(idx << 6) };
                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf = lane_base.add(((idx + 2) & RX_SLOT_MASK) << 6);
                    _mm_prefetch(pf as *const i8, _MM_HINT_T0);
                    touch_rx_sink_pkt::<HW_RSS, RX_DEMUX, VERIFY_RX, false>(
                        rx_ptr, app_rounds, demux_tbl, &mut acc, &mut bad,
                    );
                }
                idx = (idx + 1) & RX_SLOT_MASK;
            }
            let new_cons = cons + (n as u64);
            rx_cons[c] = new_cons;
            if new_cons.wrapping_sub(last_cons_rep[c]) >= RX_CONS_REPORT_STEP {
                unsafe { report_rx_cons_bar4(bar_base, c, new_cons) };
                last_cons_rep[c] = new_cons;
            }
            got += n;
        }

        if got > 0 {
            stats.rx_rpcs += got as u64;
            stats.rx_acc = stats.rx_acc.wrapping_add(acc);
            stats.bad += bad;
            stats.busy_polls += 1;
            stats.prod_batches += batches;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
        }
        got
    }

    // =========================================================================
    // PATH 2A: E2E Maglev `R0` (4-beat + full restore) & `R1` (4-beat + min restore)
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_maglev_4beat<
        const MIN_RESTORE: bool,
        const DST_IP_ONLY: bool,
        const ONE_TO_ONE: bool,
        const SINGLE_LANE: bool,
    >(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        bar_subring_shift: u32,
        bar_ring_mask: usize,
        app_rounds: u32,
        tsc_hz: f64,
        rx_seq: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        tx_rr: &mut usize,
        flow_tbl: &mut FastFlowTable,
        shared: &FastMaglevShared,
        stats: &mut HostStats,
    ) -> usize {
        let backends = shared.backends.as_ptr();
        let lut = &shared.lut;
        let mut got = 0usize;
        let mut t_busy0 = 0u64;
        let mut l_hits = 0u64;
        let mut acc = 0u64;
        let loop_end = if SINGLE_LANE { c_start + 1 } else { c_end };

        for c in c_start..loop_end {
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let mut rseq = rx_seq[c];
            let mut rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
            if unsafe { load_tail_q3(rx_ptr) } != (rseq as u32) {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }

            let tx_c = if ONE_TO_ONE {
                c
            } else if SINGLE_LANE && tx_w_mask > 0 {
                let t = tx_start + (*tx_rr & tx_w_mask);
                *tx_rr = tx_rr.wrapping_add(1);
                t
            } else {
                tx_start + ((c - c_start) & tx_w_mask)
            };
            let bar_lane_base = unsafe { bar_base.add(tx_c << bar_subring_shift) };
            let mut bpos = if ONE_TO_ONE { rseq } else { bar_pos[tx_c] };
            let mut drained = 0usize;

            loop {
                let exp32 = rseq as u32;
                if !unsafe { verify_beats_q0_q12_inplace(rx_ptr, exp32) } {
                    if !retry_torn_rx_cell(rx_ptr, rseq, tsc_hz, stats) {
                        break;
                    }
                }
                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf = lane_base.add((((rseq.wrapping_add(1)) as usize) & RX_SLOT_MASK) << 6);
                    _mm_prefetch(pf as *const i8, _MM_HINT_T0);
                }

                if app_rounds > 0 {
                    acc ^= unsafe { run_app_compute_rounds(rx_ptr, app_rounds) } as u64;
                }
                let (w0, w1, w2) = unsafe { extract_5tuple_vip_words(rx_ptr) };
                let h = jhash_3words(w0, w1, w2, 0);
                let bid = flow_tbl.lookup_or_insert_local(lut, h, &mut l_hits);
                let ent = unsafe { &*backends.add(bid as usize) };
                let cur_bpos = if ONE_TO_ONE { rseq } else { bpos };
                let slot_dst = unsafe {
                    bar_lane_base.add((((cur_bpos.wrapping_sub(1)) as usize) & bar_ring_mask) << 7)
                };
                unsafe {
                    patch_rx_cell_inplace::<DST_IP_ONLY, ONE_TO_ONE>(rx_ptr, ent, cur_bpos as u32);
                    movdir64b(slot_dst, &*(rx_ptr as *const Aligned64));
                    if MIN_RESTORE {
                        restore_rx_q3_only::<ONE_TO_ONE>(rx_ptr, exp32);
                        if exp32 == 0x0047_4502 {
                            std::ptr::write_unaligned(rx_ptr as *mut u32, exp32.to_le());
                        }
                    } else {
                        restore_rx_beats_inplace::<ONE_TO_ONE>(rx_ptr, exp32);
                    }
                }

                rseq += 1;
                if !ONE_TO_ONE {
                    bpos += 1;
                }
                drained += 1;
                if drained >= LANE_DRAIN_CAP {
                    break;
                }
                rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
                if unsafe { load_tail_q3(rx_ptr) } != (rseq as u32) {
                    break;
                }
            }

            rx_seq[c] = rseq;
            bar_pos[tx_c] = if ONE_TO_ONE { rseq } else { bpos };
            got += drained;
        }

        flow_tbl.hits += l_hits;
        if got > 0 {
            let g = got as u64;
            stats.rx_rpcs += g;
            stats.tx_rpcs += g;
            stats.bar4_lines_written += g;
            stats.rx_acc ^= acc;
            stats.busy_polls += 1;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
        }
        got
    }

    // =========================================================================
    // PATH 2B: E2E Maglev `R2` (batched `prod_idx`), `R3` (1-ring), `R4` (+HW RSS)
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_maglev_batch<
        const HW_RSS: bool,
        const DST_IP_ONLY: bool,
        const SINGLE_LANE: bool,
    >(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        bar_subring_shift: u32,
        bar_ring_mask: usize,
        app_rounds: u32,
        rx_cons: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        tx_rr: &mut usize,
        flow_tbl: &mut FastFlowTable,
        rss_tbl: &mut RssFlowTable,
        shared: &FastMaglevShared,
        stats: &mut HostStats,
    ) -> usize {
        let backends = shared.backends.as_ptr();
        let lut = &shared.lut;
        let mut got = 0usize;
        let mut batches = 0u64;
        let mut t_busy0 = 0u64;
        let mut l_hits = 0u64;
        let mut acc = 0u64;
        let loop_end = if SINGLE_LANE { c_start + 1 } else { c_end };

        for c in c_start..loop_end {
            let meta_ptr = unsafe { rx_zone_ptr.add(rx_meta_offset(c)) };
            let cons = rx_cons[c];
            let prod = unsafe { load_prod_idx(meta_ptr) };
            let avail = prod.wrapping_sub(cons);
            if avail == 0 {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }
            batches += 1;
            let n = (avail as usize).min(LANE_DRAIN_CAP);

            let tx_c = if SINGLE_LANE && tx_w_mask > 0 {
                let t = tx_start + (*tx_rr & tx_w_mask);
                *tx_rr = tx_rr.wrapping_add(1);
                t
            } else {
                tx_start + ((c - c_start) & tx_w_mask)
            };
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let bar_lane_base = unsafe { bar_base.add(tx_c << bar_subring_shift) };
            let mut bpos = bar_pos[tx_c];
            let mut idx = (cons as usize) & RX_SLOT_MASK;

            // Counted loop: ZERO per-pkt 4-beat verify, ZERO post-MOVDIR64B rx_zone restore!
            for _ in 0..n {
                let rx_ptr = unsafe { lane_base.add(idx << 6) };
                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf = lane_base.add(((idx + 2) & RX_SLOT_MASK) << 6);
                    _mm_prefetch(pf as *const i8, _MM_HINT_T0);
                }

                if app_rounds > 0 {
                    acc ^= unsafe { run_app_compute_rounds(rx_ptr, app_rounds) } as u64;
                }
                let bid = if HW_RSS {
                    let hw_tag = unsafe { load_hw_rss_tag(rx_ptr) };
                    let key64 = unsafe { load_exact_key64(rx_ptr) };
                    rss_tbl.lookup_or_insert_rss(lut, hw_tag, key64, &mut l_hits)
                } else {
                    let (w0, w1, w2) = unsafe { extract_5tuple_vip_words(rx_ptr) };
                    let h = jhash_3words(w0, w1, w2, 0);
                    flow_tbl.lookup_or_insert_local(lut, h, &mut l_hits)
                };
                let ent = unsafe { &*backends.add(bid as usize) };
                let slot_dst = unsafe {
                    bar_lane_base.add((((bpos.wrapping_sub(1)) as usize) & bar_ring_mask) << 7)
                };
                unsafe {
                    patch_rx_cell_r2::<DST_IP_ONLY>(rx_ptr, ent, bpos as u32);
                    movdir64b(slot_dst, &*(rx_ptr as *const Aligned64));
                }
                idx = (idx + 1) & RX_SLOT_MASK;
                bpos += 1;
            }

            rx_cons[c] = cons + (n as u64);
            bar_pos[tx_c] = bpos;
            got += n;
        }

        if HW_RSS {
            rss_tbl.hits += l_hits;
        } else {
            flow_tbl.hits += l_hits;
        }
        if got > 0 {
            let g = got as u64;
            stats.rx_rpcs += g;
            stats.tx_rpcs += g;
            stats.bar4_lines_written += g;
            stats.rx_acc ^= acc;
            stats.busy_polls += 1;
            stats.prod_batches += batches;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
        }
        got
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let mut raw: Vec<String> = std::env::args().collect();
        let dash = raw.iter().position(|a| a == "--");
        let (eal_args, app_args) = match dash {
            Some(i) => (
                raw[..i].to_vec(),
                std::iter::once(raw[0].clone()).chain(raw.drain(i + 1..)).collect(),
            ),
            None => (vec![raw[0].clone()], raw),
        };
        let args = Args::parse_from(app_args);
        if !has_movdir64b() {
            return Err("CPU lacks MOVDIR64B".into());
        }
        if args.umwait != UmwaitMode::Off && !has_waitpkg() {
            return Err("CPU lacks WAITPKG (UMONITOR/UMWAIT)".into());
        }

        let (eal, _) = Eal::init(eal_args)?;
        let tsc_hz = eal.tsc_hz() as f64;
        let cpu = unsafe { libc::sched_getcpu() };
        let socket = Port::socket_of(&eal, 0);

        let shared_maglev = Arc::new(FastMaglevShared::new(args.nb_backends));

        let rx_pool = Mempool::new_with_buf_size(&eal, "m285_sdp_rx", 8192, SDP_MBUF_BUF_SIZE, socket)?;
        let mut port = Port::start_with_opts_rss(&eal, 0, &rx_pool, 1, 2048, 2048, Some(SDP_MTU), false)?;
        let _ = port.promiscuous();
        let (_eth_stats, _all_qps) = port.split_queues();

        let lease_guard = Lease::acquire(&args.card)?;
        let bar4_slot = lease_guard.map_slot(&args.bar4)?;

        let card_proto = bar4_slot.read_u64(CTRL_CARD_RX_PROTO);
        let want_proto = match args.rx_opt {
            RxOpt::R0 | RxOpt::R1 => RX_PROTO_4BEAT,
            RxOpt::R2 => RX_PROTO_BATCH_PROD,
            RxOpt::R4 => RX_PROTO_BATCH_PROD_RSS,
        };
        if card_proto != want_proto {
            return Err(format!(
                "RX protocol mismatch: host rx_opt={:?} expects proto={want_proto}, card published proto={card_proto}",
                args.rx_opt
            )
            .into());
        }

        let bar4_stride_eff: usize = BAR4_CELL_STRIDE_DEFAULT;
        let rx_zone = Memzone::reserve_contiguous(&eal, "m285_rx_zone", RX_ZONE_BYTES, socket, 8 * 1024 * 1024)?;
        unsafe { std::ptr::write_bytes(rx_zone.as_ptr(), 0, RX_ZONE_BYTES) };

        let cc = bar4_slot.read_u64(CTRL_CARD_CORES) as usize;
        let n_card_rx = if cc >= 1 && cc <= MAX_RAW_LANES { cc } else { 1 };
        let tc = bar4_slot.read_u64(CTRL_CARD_TX_CORES) as usize;
        let n_card_tx = if tc >= 1 && tc <= MAX_RAW_LANES { tc } else { 1 };
        let host_cores = args.host_cores.clamp(1, MAX_RAW_LANES);
        let n_rx_lanes = n_card_rx.max(host_cores);
        let n_tx_lanes = host_cores.max(n_card_tx);

        let run_gen = ((std::process::id() as u64) << 16) | (rdtsc_after_loads() & 0xffff) | 1;
        bar4_slot.write_u64(CTRL_RX_ZONE_IOVA, rx_zone.iova());
        bar4_slot.write_u64(CTRL_CREDIT_HYST, 8);
        bar4_slot.write_u64(CTRL_BAR4_STRIDE, bar4_stride_eff as u64);
        bar4_slot.write_u64(CTRL_ZC_MODE, ZC_MODE_VEC4);
        bar4_slot.write_u64(CTRL_ZC_LINES, 1);
        bar4_slot.write_u64(CTRL_HOST_RX_LANES, n_rx_lanes as u64);
        bar4_slot.write_u64(CTRL_HOST_BAR4_LANES, n_tx_lanes as u64);
        sfence();
        bar4_slot.write_u64(CTRL_HOST_READY_GEN, run_gen);
        sfence();
        let t0 = Instant::now();
        loop {
            if bar4_slot.lease().check().is_err() {
                return Err("BAR4 lease lost during handshake".into());
            }
            if bar4_slot.read_u64(CTRL_CARD_ACK_GEN) == run_gen {
                break;
            }
            if t0.elapsed() > Duration::from_secs(5) {
                return Err("timeout waiting for card CTRL_CARD_ACK_GEN".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        let rx_zone_ptr = rx_zone.as_ptr();
        let host_pmu = if args.pmu { Some(HostPmu::open(cpu)?) } else { None };
        let numa_str = read_numa_maps_huge();
        let _ = lock_all_memory();
        prefault_stack();

        let coord = Arc::new(Coord::new());
        {
            let c = Arc::clone(&coord);
            ctrlc::set_handler(move || c.quit.store(true, Ordering::Relaxed))?;
        }
        let ctrl_addr = if args.ctrl.is_empty() {
            format!("127.0.0.1:{RAW_HOST_CTRL_PORT}")
        } else {
            args.ctrl.clone()
        };
        let listener = TcpListener::bind(&ctrl_addr)?;
        listener.set_nonblocking(true)?;

        let workload_mode = args.workload_mode;
        let rx_opt = args.rx_opt;
        let umwait_mode = args.umwait;
        let umwait_spin = args.umwait_spin;
        let umwait_tsc = args.umwait_tsc;
        let app_rounds = args.app_rounds;
        let rx_demux = args.rx_demux;
        let verify_rx = args.verify_rx;
        let dst_ip_only = args.dst_ip_only;
        let one_to_one = n_rx_lanes == n_tx_lanes;

        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let coord_srv = Arc::clone(&coord);
            let numa_srv = numa_str.clone();
            scope.spawn(move || {
                pin_thread(CTRL_CPU);
                prefault_stack();
                let mut rx_buf = [0u8; 256];
                let mut reply_buf = String::with_capacity(4096);
                while !coord_srv.quit.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut n_read = 0usize;
                            while n_read < rx_buf.len() {
                                match stream.read(&mut rx_buf[n_read..]) {
                                    Ok(0) => break,
                                    Ok(k) => {
                                        n_read += k;
                                        if rx_buf[..n_read].contains(&b'\n') {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            if n_read > 0 {
                                let line = std::str::from_utf8(&rx_buf[..n_read]).unwrap_or("");
                                let cmd = line.trim().split_whitespace().next().unwrap_or("");
                                reply_buf.clear();
                                match cmd {
                                    "PING" => reply_buf.push_str("{\"ok\":true}"),
                                    "RESET" => {
                                        let _ = coord_srv.call(1);
                                        reply_buf.push_str("{\"ok\":true}");
                                    }
                                    "RESET_PEERS" | "RESET_TABLE" => {
                                        let _ = coord_srv.call(4);
                                        reply_buf.push_str("{\"ok\":true}");
                                    }
                                    "STATS" => match coord_srv.call(2) {
                                        Some(st) => reply_buf.push_str(&st.to_json(tsc_hz, &numa_srv)),
                                        None => reply_buf.push_str("{\"err\":\"timeout\"}"),
                                    },
                                    "QUIT" => {
                                        match coord_srv.call(3) {
                                            Some(st) => reply_buf.push_str(&st.to_json(tsc_hz, &numa_srv)),
                                            None => reply_buf.push_str("{\"ok\":true}"),
                                        }
                                        coord_srv.quit.store(true, Ordering::Relaxed);
                                    }
                                    _ => reply_buf.push_str("{\"err\":\"unknown\"}"),
                                }
                                reply_buf.push('\n');
                                let _ = stream.write_all(reply_buf.as_bytes());
                                let _ = stream.flush();
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
            });

            if let Some(p) = host_pmu.as_ref() {
                let s0 = p.snapshot();
                let s1 = p.snapshot();
                let mut warm = HostStats::default();
                warm.pmu_json = format_host_pmu(&s0, &s1, 0.001, 1);
                std::hint::black_box(warm.to_json(tsc_hz, &numa_str));
            }
            println!(
                "MRV285_HOST READY mode={:?} rx_opt={:?} umwait={:?} app_rounds={} rx_demux={} verify_rx={} dst_ip_only={} cpu={} host_cores={} n_rx_lanes={} n_tx_lanes={} one_to_one={} card_proto={} numa={} pmu={}",
                workload_mode, rx_opt, umwait_mode, app_rounds, rx_demux, verify_rx, dst_ip_only,
                cpu, host_cores, n_rx_lanes, n_tx_lanes, one_to_one, card_proto, numa_str, host_pmu.is_some()
            );
            let _ = std::io::stdout().flush();

            let bar4_base_usize = bar4_slot.as_ptr() as usize;
            let rx_zone_usize = rx_zone_ptr as usize;
            let lease_ref = &lease_guard;

            let run_worker = |worker_idx: usize,
                              worker_cpu: usize,
                              c_start: usize,
                              c_end: usize,
                              tx_start: usize,
                              tx_end: usize,
                              maglev_shared: Arc<FastMaglevShared>|
             -> HostStats {
                if worker_idx > 0 {
                    pin_thread(worker_cpu);
                    prefault_stack();
                }

                let rx_zone_ptr = rx_zone_usize as *mut u8;
                let bar_base = bar4_base_usize as *mut u8;
                let mut fast_tbl = FastFlowTable::new();
                let mut rss_tbl = RssFlowTable::new();
                let mut demux_tbl = [0u64; 1024];

                let mut stats = HostStats::default();
                let now0 = rdtsc_after_loads();
                stats.reset(now0);
                let mut pmu_t0 = Instant::now();
                let mut pmu_s0 = if worker_idx == 0 {
                    host_pmu.as_ref().map(|p| p.snapshot())
                } else {
                    None
                };
                let mut flt_base = PageFaults::snapshot().unwrap_or_default();
                let mut handled_gen: u64 = 0;

                let mut rx_seq = [1u64; MAX_RAW_LANES];
                let mut rx_cons = [0u64; MAX_RAW_LANES];
                let mut last_cons_rep = [0u64; MAX_RAW_LANES];
                let mut bar_pos = [1u64; MAX_RAW_LANES];
                let mut tx_rr: usize = 0;
                let mut empty_streak: u32 = 0;
                let mut woke_from_umwait = false;

                let bar_subring_bytes = BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1);
                let bar_subring_shift = bar_subring_bytes.trailing_zeros();
                let bar_ring_slots = bar_subring_bytes / bar4_stride_eff;
                let bar_ring_mask = bar_ring_slots - 1;
                let tx_w_cnt = (tx_end - tx_start).max(1);
                let tx_w_mask = tx_w_cnt - 1;
                let single_lane = (c_end - c_start) == 1;
                let worker_one_to_one = one_to_one && (c_start == tx_start) && (c_end == tx_end);
                let use_umwait = matches!(umwait_mode, UmwaitMode::C01 | UmwaitMode::C02)
                    && single_lane
                    && matches!(rx_opt, RxOpt::R2 | RxOpt::R4);
                let use_tpause = matches!(umwait_mode, UmwaitMode::TpauseC01 | UmwaitMode::TpauseC02);
                let wait_c01 = matches!(umwait_mode, UmwaitMode::C01 | UmwaitMode::TpauseC01);

                let mut iter: u64 = 0;
                while !coord.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);
                    // Check control commands every 256 sweeps (OR immediately after an UMWAIT wake!)
                    if (iter & 0xff) == 0 || woke_from_umwait {
                        woke_from_umwait = false;
                        if worker_idx == 0 && lease_ref.check().is_err() {
                            coord.quit.store(true, Ordering::Release);
                            break;
                        }
                        let word = coord.cmd_word.load(Ordering::Acquire);
                        let g = word >> 4;
                        if g > handled_gen {
                            let cmd = word & 0xf;
                            let now = rdtsc_after_loads();
                            if cmd == 1 {
                                stats.reset(now);
                                fast_tbl.reset_counters();
                                rss_tbl.reset_counters();
                                pmu_t0 = Instant::now();
                                flt_base = PageFaults::snapshot().unwrap_or_default();
                            } else if cmd == 4 {
                                fast_tbl.reset_all();
                                rss_tbl.reset_all();
                                demux_tbl.fill(0);
                            } else {
                                stats.dt_s = now.saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
                                if rx_opt == RxOpt::R4 {
                                    stats.flow_hits = rss_tbl.hits;
                                    stats.flow_misses = rss_tbl.misses;
                                    stats.flow_evictions = rss_tbl.evictions;
                                } else {
                                    stats.flow_hits = fast_tbl.hits;
                                    stats.flow_misses = fast_tbl.misses;
                                    stats.flow_evictions = fast_tbl.evictions;
                                }
                                if worker_idx == 0 {
                                    let d = PageFaults::snapshot().unwrap_or_default().delta_since(flt_base);
                                    stats.minor_pf = d.minor;
                                    stats.major_pf = d.major;
                                    stats.page_faults = d.minor + d.major;
                                }
                            }
                            handled_gen = g;
                            if worker_idx > 0 {
                                if cmd != 1 && cmd != 4 {
                                    coord.worker_snaps.lock().unwrap().push(stats.clone());
                                }
                                coord.worker_done.fetch_add(1, Ordering::Release);
                                while coord.done_gen.load(Ordering::Acquire) < g {
                                    std::hint::spin_loop();
                                }
                            } else {
                                while coord.worker_done.load(Ordering::Acquire) < host_cores - 1 {
                                    std::hint::spin_loop();
                                }
                                if cmd == 1 {
                                    pmu_s0 = host_pmu.as_ref().map(|p| p.snapshot());
                                } else if cmd != 4 {
                                    let mut agg = stats.clone();
                                    let mut ws = coord.worker_snaps.lock().unwrap();
                                    for s in ws.drain(..) {
                                        agg.add_from(&s);
                                    }
                                    if let (Some(p), Some(s0)) = (host_pmu.as_ref(), pmu_s0.as_ref()) {
                                        let s1 = p.snapshot();
                                        let wall_s = pmu_t0.elapsed().as_secs_f64();
                                        agg.pmu_json = format_host_pmu(s0, &s1, wall_s, agg.rx_rpcs);
                                    }
                                    *coord.snap.lock().unwrap() = agg;
                                }
                                coord.worker_done.store(0, Ordering::Release);
                                coord.done_gen.store(g, Ordering::Release);
                            }
                            if cmd == 3 {
                                break;
                            }
                        }
                    }

                    let got = match workload_mode {
                        WorkloadMode::RxSink => match (rx_opt, single_lane, rx_demux, verify_rx) {
                            (RxOpt::R0, true, false, false) => sweep_rx_sink_4beat::<true, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R0, false, false, false) => sweep_rx_sink_4beat::<true, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R0, true, true, false) => sweep_rx_sink_4beat::<true, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R0, false, true, false) => sweep_rx_sink_4beat::<true, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R0, true, _, true) => sweep_rx_sink_4beat::<true, true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R0, false, _, true) => sweep_rx_sink_4beat::<true, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R1, true, false, false) => sweep_rx_sink_4beat::<false, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R1, false, false, false) => sweep_rx_sink_4beat::<false, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R1, true, true, false) => sweep_rx_sink_4beat::<false, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R1, false, true, false) => sweep_rx_sink_4beat::<false, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R1, true, _, true) => sweep_rx_sink_4beat::<false, true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R1, false, _, true) => sweep_rx_sink_4beat::<false, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds, tsc_hz,
                                &mut rx_seq, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, true, false, false) => sweep_rx_sink_batch::<false, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, false, false, false) => sweep_rx_sink_batch::<false, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, true, true, false) => sweep_rx_sink_batch::<false, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, false, true, false) => sweep_rx_sink_batch::<false, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, true, _, true) => sweep_rx_sink_batch::<false, true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, false, _, true) => sweep_rx_sink_batch::<false, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, true, false, false) => sweep_rx_sink_batch::<true, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, false, false, false) => sweep_rx_sink_batch::<true, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, true, true, false) => sweep_rx_sink_batch::<true, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, false, true, false) => sweep_rx_sink_batch::<true, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, true, _, true) => sweep_rx_sink_batch::<true, true, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, false, _, true) => sweep_rx_sink_batch::<true, false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                        },
                        WorkloadMode::Maglev => match (rx_opt, dst_ip_only, worker_one_to_one, single_lane) {
                            (RxOpt::R0, false, true, true) => sweep_maglev_4beat::<false, false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R0, false, true, false) => sweep_maglev_4beat::<false, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R0, false, false, true) => sweep_maglev_4beat::<false, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R0, false, false, false) => sweep_maglev_4beat::<false, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R0, true, true, _) => sweep_maglev_4beat::<false, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R0, true, false, _) => sweep_maglev_4beat::<false, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R1, false, true, true) => sweep_maglev_4beat::<true, false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R1, false, true, false) => sweep_maglev_4beat::<true, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R1, false, false, true) => sweep_maglev_4beat::<true, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R1, false, false, false) => sweep_maglev_4beat::<true, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R1, true, true, _) => sweep_maglev_4beat::<true, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R1, true, false, _) => sweep_maglev_4beat::<true, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds, tsc_hz,
                                &mut rx_seq, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, false, _, true) => sweep_maglev_batch::<false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, false, _, false) => sweep_maglev_batch::<false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, true, _, true) => sweep_maglev_batch::<false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, true, _, false) => sweep_maglev_batch::<false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, false, _, true) => sweep_maglev_batch::<true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, false, _, false) => sweep_maglev_batch::<true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, true, _, true) => sweep_maglev_batch::<true, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, true, _, false) => sweep_maglev_batch::<true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                bar_subring_shift, bar_ring_mask, app_rounds,
                                &mut rx_cons, &mut bar_pos, &mut tx_rr, &mut fast_tbl, &mut rss_tbl,
                                &maglev_shared, &mut stats,
                            ),
                        },
                    };

                    if got > 0 {
                        empty_streak = 0;
                    } else {
                        empty_streak = empty_streak.saturating_add(1);
                        // In `rx-sink`, flush any pending `< 256` `cons_idx` delta if idle so producer never stalls!
                        if workload_mode == WorkloadMode::RxSink && empty_streak == 64 {
                            for c in c_start..c_end {
                                let cur_c = if matches!(rx_opt, RxOpt::R0 | RxOpt::R1) {
                                    rx_seq[c] - 1
                                } else {
                                    rx_cons[c]
                                };
                                if cur_c > last_cons_rep[c] {
                                    unsafe { report_rx_cons_bar4(bar_base, c, cur_c) };
                                    last_cons_rep[c] = cur_c;
                                }
                            }
                        }
                        // `R5`: Sapphire Rapids `UMONITOR`/`UMWAIT` or `TPAUSE` (`C0.1`/`C0.2`)!
                        if use_umwait && empty_streak > umwait_spin {
                            let meta_ptr = unsafe { rx_zone_ptr.add(rx_meta_offset(c_start)) };
                            unsafe { umonitor(meta_ptr) };
                            if unsafe { load_prod_idx(meta_ptr) } == rx_cons[c_start] {
                                let deadline = rdtsc().wrapping_add(umwait_tsc);
                                let timed_out = unsafe { umwait(wait_c01, deadline) };
                                stats.umwait_calls += 1;
                                if timed_out {
                                    stats.umwait_timeouts += 1;
                                } else {
                                    stats.umwait_wakes += 1;
                                }
                                empty_streak = 0;
                                woke_from_umwait = true;
                            }
                        } else if use_tpause && empty_streak > umwait_spin {
                            let deadline = rdtsc().wrapping_add(umwait_tsc);
                            let timed_out = unsafe { tpause(wait_c01, deadline) };
                            stats.umwait_calls += 1;
                            if timed_out {
                                stats.umwait_timeouts += 1;
                            } else {
                                stats.umwait_wakes += 1;
                            }
                            empty_streak = 0;
                            woke_from_umwait = true;
                        }
                    }
                }
                stats
            };

            let rx_per_worker = (n_rx_lanes / host_cores).max(1);
            let tx_per_worker = (n_tx_lanes / host_cores).max(1);
            let mut stats = std::thread::scope(|wscope| {
                let mut worker_handles = Vec::with_capacity(host_cores.saturating_sub(1));
                for h in 0..host_cores.saturating_sub(1) {
                    let w = h + 1;
                    let w_cpu = (cpu as usize) + w;
                    let w_c_start = w * rx_per_worker;
                    let w_c_end = (w_c_start + rx_per_worker).min(n_rx_lanes);
                    let w_tx_start = w * tx_per_worker;
                    let w_tx_end = (w_tx_start + tx_per_worker).min(n_tx_lanes);
                    let sh = Arc::clone(&shared_maglev);
                    let rw = &run_worker;
                    worker_handles.push(wscope.spawn(move || {
                        rw(w, w_cpu, w_c_start, w_c_end, w_tx_start, w_tx_end, sh)
                    }));
                }
                let st = run_worker(
                    0,
                    cpu as usize,
                    0,
                    rx_per_worker.min(n_rx_lanes),
                    0,
                    tx_per_worker.min(n_tx_lanes),
                    Arc::clone(&shared_maglev),
                );
                for h in worker_handles {
                    let _ = h.join();
                }
                st
            });

            if let Ok(addr) = args.card_sync.parse() {
                if let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = writeln!(s, "DETACH");
                    let _ = s.flush();
                    let mut resp = String::new();
                    let _ = BufReader::new(s).read_line(&mut resp);
                }
            }
            let now_end = rdtsc_after_loads();
            stats.dt_s = now_end.saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
            println!("MRV285_HOST_DONE {}", stats.to_json(tsc_hz, &numa_str));
            Ok(())
        })?;

        Ok(())
    }
}
