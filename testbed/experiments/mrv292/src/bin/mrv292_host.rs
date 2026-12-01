//! MRV-290 Host-Side DirectPush Engine with Zero-`SFENCE`, Zero-PCIe-Read
//! Bidirectional Explicit Credit Backpressure (`bar4_cons_head` + `rx_cons_head`).
//!
//! Single-variable toggle `--bidir-credit off|on` (and `--credit-stride S`, `--rx-ring-slots`,
//! `--bar4-slots-cap`) monomorphized into `sweep_maglev_batch` and `sweep_rx_sink_batch`:
//! - `BIDIR_CREDIT = false`: exact `mrv285` `R2`/`R4` baseline (zero credit branches/writes).
//! - `BIDIR_CREDIT = true`:
//!   - Direction A (`Host -> Card BAR4`): ONCE per batch, checks local register `cached_bar4_cons[tx_c]`
//!     (reloading DDIO L3 `bar4_cons_head` via Acquire load only when full — 0 PCIe reads, 0 `SFENCE`!).
//!     If full, increments `host_tx_credit_stalls` and pauses RX drain on that lane so backpressure
//!     propagates cleanly end-to-end!
//!   - Direction B (`Card -> Host rx_zone`): emits 1 x `64 B` zero-`SFENCE` `MOVDIR64B` to
//!     `BAR4_RX_CONS_BASE_OFF + (c << 7)` whenever `rx_cons - last_cons_rep >= credit_stride`
//!     (and off-critical-path idle flush at `empty_streak == 32`).

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv290_host runs on the x86_64 host");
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
    use mrv282::raw_credit_line_offset;
    use mrv292::{
        Aligned64, BAR4_STRIDE_256, CTRL_BAR4_SLOTS_CAP, CTRL_BIDIR_CREDIT, CTRL_CARD_RX_PROTO,
        CTRL_CREDIT_STRIDE, CTRL_RX_RING_SLOTS, CTRL_TX256_MODE, DEFAULT_CREDIT_STRIDE,
        FastFlowTable, FastMaglevShared, MAGLEV_DEFAULT_BACKENDS, MAX_RAW_LANES,
        RAW_HOST_CTRL_PORT, RX_PROTO_BATCH_PROD, RX_PROTO_BATCH_PROD_RSS, RX_SLOTS_PER_LANE,
        RssFlowTable, TX_PROTO_TAIL252, TX_PROTO_TAIL60, TX_PROTO_TOGGLE256_3STRB,
        TX_PROTO_TOGGLE256_4STRB, bar4_rx_cons_offset, build_template_256, credit_crossed_stride,
        effective_bar4_ring_slots, effective_rx_ring_slots, encode_tail252_word,
        encode_toggle256_inplace, extract_5tuple_vip_words, jhash_3words, load_bar4_cons,
        load_exact_key64, load_hw_rss_tag, load_prod_idx, load_tail_q3, patch_rx_cell_r2,
        ring_avail_space, run_app_compute_rounds, rx_meta_offset, stamp_256_payload,
        verify_pristine_rx_pkt,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt::{PageFaults, lock_all_memory};

    const CTRL_CPU: usize = 56;
    const LANE_DRAIN_CAP: usize = 64;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkloadMode {
        Maglev,
        RxSink,
        Resp256,
        TxPush256,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Tx256Mode {
        Tail252,
        Toggle256_3strb,
        Toggle256_4strb,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum RxOpt {
        R2,
        R4,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum OnOff {
        Off,
        On,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = WorkloadMode::Maglev)]
        workload_mode: WorkloadMode,
        #[arg(long, value_enum, default_value_t = RxOpt::R2)]
        rx_opt: RxOpt,
        #[arg(long, value_enum, default_value_t = OnOff::On)]
        bidir_credit: OnOff,
        #[arg(long, default_value_t = DEFAULT_CREDIT_STRIDE)]
        credit_stride: u64,
        #[arg(long, default_value_t = RX_SLOTS_PER_LANE)]
        rx_ring_slots: usize,
        #[arg(long, default_value_t = 0)]
        bar4_slots_cap: usize,
        #[arg(long, default_value_t = 0)]
        app_rounds: u32,
        #[arg(long, value_enum, default_value_t = Tx256Mode::Tail252)]
        tx256_mode: Tx256Mode,
        #[arg(long, default_value_t = 32)]
        tx256_batch: usize,
        #[arg(long, default_value_t = 8)]
        txpush_rx_qps: usize,
        #[arg(long)]
        rx_demux: bool,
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
        let wcilf_p = if rx_pkts > 0 { wcilf as f64 / div } else { 0.0 };

        format!(
            "{{\"cpu\":{},\"cycles\":{},\"ref_cycles\":{},\"instructions\":{},\"ghz\":{:.4},\"ipc\":{:.4},\
             \"unhalted_pct\":{:.2},\"cycles_per_pkt\":{:.2},\"instr_per_pkt\":{:.2},\
             \"loads_per_pkt\":{:.2},\"stores_per_pkt\":{:.2},\
             \"branches_per_pkt\":{:.2},\"branch_misses_per_pkt\":{:.4},\
             \"ld_blocks_sf\":{},\"ld_blocks_sf_per_pkt\":{:.4},\
             \"page_faults\":{},\"llc_load_misses\":{},\"llc_misses_per_pkt\":{:.5},\
             \"cha_ia_wcilf\":{},\"wcilf_per_pkt\":{:.4},\
             \"cha_io_hit_itom\":{},\"cha_io_miss_itom\":{},\"ddio_hit_pct\":{:.3},\
             \"mesh_ghz\":{:.4},\"iio1_cpu_wr\":{},\"iio1_inb_wr\":{},\"iio1_inb_rd\":{},\
             \"imc_cas_rd\":{},\"imc_cas_wr\":{},\"imc_gbps\":{:.4},\"min_running_pct\":{:.2}}}",
            s1.cpu, cyc, ref_cyc, ins, ghz, ipc, unhalted_pct, cyc_p, ins_p, ld_p, st_p, br_p, brm_p,
            ld_sf, sf_p, pf, llc_m, llcm_p, wcilf, wcilf_p, io_hit, io_miss, ddio_hit_pct, mesh_ghz,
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
        rx_overwrites: u64,
        rx_lag_overruns: u64,
        host_tx_credit_stalls: u64,
        host_rx_credit_writes: u64,
        bar4_credit_reloads: u64,
        bar4_lines_written: u64,
        empty_polls: u64,
        busy_polls: u64,
        prod_batches: u64,
        busy_tsc: u64,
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
            self.rx_overwrites += o.rx_overwrites;
            self.rx_lag_overruns += o.rx_lag_overruns;
            self.host_tx_credit_stalls += o.host_tx_credit_stalls;
            self.host_rx_credit_writes += o.host_rx_credit_writes;
            self.bar4_credit_reloads += o.bar4_credit_reloads;
            self.bar4_lines_written += o.bar4_lines_written;
            self.empty_polls += o.empty_polls;
            self.busy_polls += o.busy_polls;
            self.prod_batches += o.prod_batches;
            self.busy_tsc += o.busy_tsc;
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
                 \"bad\":{},\"torn\":{},\"rx_overwrites\":{},\"rx_lag_overruns\":{},\
                 \"host_tx_credit_stalls\":{},\"host_rx_credit_writes\":{},\"bar4_credit_reloads\":{},\
                 \"bar4_lines\":{},\"empty_polls\":{},\"busy_polls\":{},\"prod_batches\":{},\
                 \"avg_drain\":{:.2},\"avg_batch_avail\":{:.2},\
                 \"active_busy_pct\":{:.2},\"busy_ns_per_pkt\":{:.3},\
                 \"page_faults\":{},\"minor_pf\":{},\"major_pf\":{},\"numa\":\"{}\",\"pmu\":{}}}",
                self.dt_s, self.rx_rpcs, self.tx_rpcs, rx_mpps, tx_mpps,
                self.rx_acc, self.flow_hits, self.flow_misses, self.flow_evictions, hit_pct,
                self.bad, self.torn, self.rx_overwrites, self.rx_lag_overruns,
                self.host_tx_credit_stalls, self.host_rx_credit_writes, self.bar4_credit_reloads,
                self.bar4_lines_written, self.empty_polls, self.busy_polls, self.prod_batches,
                avg_drain, avg_batch_avail,
                active_busy_pct, busy_ns_per_pkt,
                self.page_faults, self.minor_pf, self.major_pf, numa, self.pmu_json
            )
        }
    }

    struct Coord {
        quit: AtomicBool,
        push_active: AtomicBool,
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
                push_active: AtomicBool::new(false),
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

    /// Zero-`SFENCE` 64 B `MOVDIR64B` write of `rx_cons_head` into CN106 `BAR4`.
    #[inline(always)]
    unsafe fn report_rx_cons_bar4(bar_base: *mut u8, lane: usize, cons_idx: u64) {
        let mut cell = Aligned64([0u8; 64]);
        cell.0[0..8].copy_from_slice(&cons_idx.to_le_bytes());
        unsafe {
            movdir64b(bar_base.add(bar4_rx_cons_offset(lane)), &cell);
        }
    }
    #[repr(C, align(64))]
    #[derive(Clone, Copy)]
    struct Aligned256([u8; 256]);

    #[inline(always)]
    unsafe fn movdir64b_line(dst: *mut u8, src: *const u8) {
        unsafe { movdir64b(dst, &*(src as *const Aligned64)) };
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_resp256_batch<const BIDIR_CREDIT: bool>(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        rx_ring_slots: usize,
        rx_slot_mask: usize,
        bar_subring_shift: u32,
        bar_ring_slots: usize,
        bar_ring_mask: usize,
        credit_stride: u64,
        tx256_mode: Tx256Mode,
        tx256_batch: usize,
        tpl256: &[u8; 256],
        stage: &mut [Aligned256; 64],
        stage_dsts: &mut [usize; 64],
        rx_cons: &mut [u64; MAX_RAW_LANES],
        last_cons_rep: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        cached_bar4_cons: &mut [u64; MAX_RAW_LANES],
        tx_rr: &mut usize,
        stats: &mut HostStats,
    ) -> usize {
        let mut got = 0usize;
        let mut t_busy0 = 0u64;
        let bar_cap = bar_ring_slots as u64;
        let max_b = tx256_batch.clamp(1, 64);
        let is_tail252 = tx256_mode == Tx256Mode::Tail252;
        let n_strb = if tx256_mode == Tx256Mode::Toggle256_4strb { 4usize } else { 3usize };

        for c in c_start..c_end {
            let meta_ptr = unsafe { rx_zone_ptr.add(rx_meta_offset(c)) };
            let cons = rx_cons[c];
            let prod = unsafe { load_prod_idx(meta_ptr) };
            let avail = prod.wrapping_sub(cons);
            if avail == 0 {
                continue;
            }
            if avail > (rx_ring_slots as u64) {
                stats.rx_lag_overruns += 1;
            }
            let n = (avail as usize).min(max_b);
            let tx_c = if tx_w_mask > 0 {
                let t = tx_start + (*tx_rr & tx_w_mask);
                *tx_rr = tx_rr.wrapping_add(1);
                t
            } else {
                tx_start
            };
            let mut bpos = bar_pos[tx_c];
            let take = if BIDIR_CREDIT {
                let produced = bpos - 1;
                let mut tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
                if tx_sp < (n as u64) {
                    cached_bar4_cons[tx_c] = unsafe { load_bar4_cons(rx_zone_ptr.add(raw_credit_line_offset(tx_c))) };
                    stats.bar4_credit_reloads += 1;
                    tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
                }
                if tx_sp == 0 {
                    stats.host_tx_credit_stalls += 1;
                    continue;
                }
                (n as u64).min(tx_sp) as usize
            } else {
                n
            };
            if t_busy0 == 0 {
                t_busy0 = rdtsc();
            }
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let sub_off = tx_c << bar_subring_shift;
            for i in 0..take {
                let s = cons.wrapping_add(i as u64);
                let cell = unsafe { lane_base.add(((s as usize) & rx_slot_mask) << 6) };
                let pkt = unsafe { std::slice::from_raw_parts(cell, 60) };
                let req_meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
                let (rpc_seq, _) = mrv292::unpack_raw_meta(req_meta);
                let dst = &mut stage[i].0;
                dst.copy_from_slice(tpl256);
                // Preserve client src_mac so mercury mlx5 QP steering delivers reply to same thread
                dst[6..12].copy_from_slice(&pkt[6..12]);
                stamp_256_payload(dst, rpc_seq, s);
                if is_tail252 {
                    encode_tail252_word(dst, bpos);
                } else {
                    encode_toggle256_inplace(dst, bpos, bar_ring_slots, n_strb);
                }
                let b_slot = ((bpos - 1) as usize) & bar_ring_mask;
                stage_dsts[i] = sub_off + (b_slot << 8);
                bpos += 1;
            }
            if is_tail252 {
                // Lines 0..2 for all `take` packets, then 1 amortized SFENCE, then line 3 (`tail252`)!
                for i in 0..take {
                    let dst_p = unsafe { bar_base.add(stage_dsts[i]) };
                    let src_p = stage[i].0.as_ptr();
                    unsafe {
                        movdir64b_line(dst_p, src_p);
                        movdir64b_line(dst_p.add(64), src_p.add(64));
                        movdir64b_line(dst_p.add(128), src_p.add(128));
                    }
                }
                sfence();
                for i in 0..take {
                    let dst_p = unsafe { bar_base.add(stage_dsts[i]) };
                    let src_p = stage[i].0.as_ptr();
                    unsafe {
                        movdir64b_line(dst_p.add(192), src_p.add(192));
                    }
                }
            } else {
                // `toggle256`: lines 0..2 + batch SFENCE + line 3 (required on wrap >= 1 per MRV-275/NUANCES)
                for i in 0..take {
                    let dst_p = unsafe { bar_base.add(stage_dsts[i]) };
                    let src_p = stage[i].0.as_ptr();
                    unsafe {
                        movdir64b_line(dst_p, src_p);
                        movdir64b_line(dst_p.add(64), src_p.add(64));
                        movdir64b_line(dst_p.add(128), src_p.add(128));
                    }
                }
                sfence();
                for i in 0..take {
                    let dst_p = unsafe { bar_base.add(stage_dsts[i]) };
                    let src_p = stage[i].0.as_ptr();
                    unsafe {
                        movdir64b_line(dst_p.add(192), src_p.add(192));
                    }
                }
            }
            bar_pos[tx_c] = bpos;
            let new_cons = cons.wrapping_add(take as u64);
            rx_cons[c] = new_cons;
            if BIDIR_CREDIT && credit_crossed_stride(new_cons, last_cons_rep[c], credit_stride) {
                unsafe { report_rx_cons_bar4(bar_base, c, new_cons) };
                last_cons_rep[c] = new_cons;
                stats.host_rx_credit_writes += 1;
            }
            stats.bar4_lines_written += (take as u64) * 4;
            stats.prod_batches += 1;
            got += take;
        }
        if got > 0 {
            stats.rx_rpcs += got as u64;
            stats.tx_rpcs += got as u64;
            stats.busy_polls += 1;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
        }
        got
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_txpush256_batch<const BIDIR_CREDIT: bool>(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        tx_c: usize,
        worker_idx: usize,
        bar_subring_shift: u32,
        bar_ring_slots: usize,
        bar_ring_mask: usize,
        tx256_mode: Tx256Mode,
        tx256_batch: usize,
        txpush_rx_qps: usize,
        tpl256: &[u8; 256],
        stage: &mut [Aligned256; 64],
        stage_dsts: &mut [usize; 64],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        cached_bar4_cons: &mut [u64; MAX_RAW_LANES],
        push_seq: &mut u64,
        stats: &mut HostStats,
    ) -> usize {
        let max_b = tx256_batch.clamp(1, 64);
        let bar_cap = bar_ring_slots as u64;
        let mut bpos = bar_pos[tx_c];
        let take = if BIDIR_CREDIT {
            let produced = bpos - 1;
            let mut tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
            if tx_sp < (max_b as u64) {
                cached_bar4_cons[tx_c] = unsafe { load_bar4_cons(rx_zone_ptr.add(raw_credit_line_offset(tx_c))) };
                stats.bar4_credit_reloads += 1;
                tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
            }
            if tx_sp == 0 {
                stats.host_tx_credit_stalls += 1;
                stats.empty_polls += 1;
                return 0;
            }
            (max_b as u64).min(tx_sp) as usize
        } else {
            max_b
        };
        let t_busy0 = rdtsc();
        let is_tail252 = tx256_mode == Tx256Mode::Tail252;
        let n_strb = if tx256_mode == Tx256Mode::Toggle256_4strb { 4usize } else { 3usize };
        let sub_off = tx_c << bar_subring_shift;
        let qp_cnt = txpush_rx_qps.max(1);
        for i in 0..take {
            let s = *push_seq;
            *push_seq = s + 1;
            let rpc_seq = (s << 4) | (worker_idx as u64);
            let dst = &mut stage[i].0;
            dst.copy_from_slice(tpl256);
            let tid = ((s as usize) % qp_cnt) as u8;
            dst[6..12].copy_from_slice(&[0x02, 0x4d, 0x43, 0x00, 0x00, tid]);
            stamp_256_payload(dst, rpc_seq, s);
            if is_tail252 {
                encode_tail252_word(dst, bpos);
            } else {
                encode_toggle256_inplace(dst, bpos, bar_ring_slots, n_strb);
            }
            let b_slot = ((bpos - 1) as usize) & bar_ring_mask;
            stage_dsts[i] = sub_off + (b_slot << 8);
            bpos += 1;
        }
        if is_tail252 {
            for i in 0..take {
                let dst_p = unsafe { bar_base.add(stage_dsts[i]) };
                let src_p = stage[i].0.as_ptr();
                unsafe {
                    movdir64b_line(dst_p, src_p);
                    movdir64b_line(dst_p.add(64), src_p.add(64));
                    movdir64b_line(dst_p.add(128), src_p.add(128));
                }
            }
            sfence();
            for i in 0..take {
                let dst_p = unsafe { bar_base.add(stage_dsts[i]) };
                let src_p = stage[i].0.as_ptr();
                unsafe {
                    movdir64b_line(dst_p.add(192), src_p.add(192));
                }
            }
        } else {
            for i in 0..take {
                let dst_p = unsafe { bar_base.add(stage_dsts[i]) };
                let src_p = stage[i].0.as_ptr();
                unsafe {
                    movdir64b_line(dst_p, src_p);
                    movdir64b_line(dst_p.add(64), src_p.add(64));
                    movdir64b_line(dst_p.add(128), src_p.add(128));
                    movdir64b_line(dst_p.add(192), src_p.add(192));
                }
            }
        }
        bar_pos[tx_c] = bpos;
        stats.tx_rpcs += take as u64;
        stats.bar4_lines_written += (take as u64) * 4;
        stats.prod_batches += 1;
        stats.busy_polls += 1;
        stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        take
    }

    // =========================================================================
    // PATH 1: Pure RX-Sink (`R2`/`R4`) with Optional Direction B Credit + Verify
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_rx_sink_batch<
        const HW_RSS: bool,
        const SINGLE_LANE: bool,
        const RX_DEMUX: bool,
        const VERIFY_RX: bool,
        const BIDIR_CREDIT: bool,
    >(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        rx_ring_slots: usize,
        rx_slot_mask: usize,
        credit_stride: u64,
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
        let mut overwrites = 0u64;
        let mut lag_overruns = 0u64;
        let mut rx_cred_writes = 0u64;
        let loop_end = if SINGLE_LANE { c_start + 1 } else { c_end };

        for c in c_start..loop_end {
            let meta_ptr = unsafe { rx_zone_ptr.add(rx_meta_offset(c)) };
            let cons = rx_cons[c];
            let prod = unsafe { load_prod_idx(meta_ptr) };
            let avail = prod.wrapping_sub(cons);
            if avail == 0 {
                continue;
            }
            if avail > (rx_ring_slots as u64) {
                lag_overruns += 1;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }
            batches += 1;
            let n = (avail as usize).min(LANE_DRAIN_CAP);
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let mut idx = (cons as usize) & rx_slot_mask;

            for k in 0..n {
                let rx_ptr = unsafe { lane_base.add(idx << 6) };
                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf = lane_base.add(((idx + 2) & rx_slot_mask) << 6);
                    _mm_prefetch(pf as *const i8, _MM_HINT_T0);

                    if VERIFY_RX {
                        if !verify_pristine_rx_pkt(rx_ptr) {
                            bad += 1;
                        }
                        if !HW_RSS {
                            let exp_seq32 = (cons + (k as u64) + 1) as u32;
                            if load_tail_q3(rx_ptr) != exp_seq32 {
                                overwrites += 1;
                            }
                        }
                    }

                    let w_meta = std::ptr::read_unaligned(rx_ptr.add(42) as *const u64).to_le();
                    if RX_DEMUX {
                        let h = if HW_RSS {
                            load_hw_rss_tag(rx_ptr)
                        } else {
                            let (w0, w1, w2) = extract_5tuple_vip_words(rx_ptr);
                            jhash_3words(w0, w1, w2, 0)
                        };
                        let slot = demux_tbl.get_unchecked_mut((h as usize) & 1023);
                        *slot = slot.wrapping_add(1);
                        acc = acc.wrapping_add(w_meta ^ (h as u64));
                    } else {
                        let sip = std::ptr::read_unaligned(rx_ptr.add(26) as *const u32).to_le() as u64;
                        let ports = std::ptr::read_unaligned(rx_ptr.add(34) as *const u32).to_le() as u64;
                        acc = acc.wrapping_add(w_meta ^ sip ^ ports);
                    }
                    if app_rounds > 0 {
                        acc ^= run_app_compute_rounds(rx_ptr, app_rounds) as u64;
                    }
                }
                idx = (idx + 1) & rx_slot_mask;
            }
            let new_cons = cons + (n as u64);
            rx_cons[c] = new_cons;
            if BIDIR_CREDIT && credit_crossed_stride(new_cons, last_cons_rep[c], credit_stride) {
                unsafe { report_rx_cons_bar4(bar_base, c, new_cons) };
                last_cons_rep[c] = new_cons;
                rx_cred_writes += 1;
            }
            got += n;
        }

        if got > 0 {
            stats.rx_rpcs += got as u64;
            stats.rx_acc = stats.rx_acc.wrapping_add(acc);
            stats.bad += bad;
            stats.rx_overwrites += overwrites;
            stats.rx_lag_overruns += lag_overruns;
            stats.host_rx_credit_writes += rx_cred_writes;
            stats.bar4_lines_written += rx_cred_writes;
            stats.busy_polls += 1;
            stats.prod_batches += batches;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
        }
        got
    }

    // =========================================================================
    // PATH 2: E2E Maglev (`R2`/`R4`) with Monomorphized Bidirectional Credit
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_maglev_batch<
        const HW_RSS: bool,
        const DST_IP_ONLY: bool,
        const SINGLE_LANE: bool,
        const BIDIR_CREDIT: bool,
    >(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        rx_ring_slots: usize,
        rx_slot_mask: usize,
        bar_subring_shift: u32,
        bar_ring_slots: usize,
        bar_ring_mask: usize,
        credit_stride: u64,
        app_rounds: u32,
        rx_cons: &mut [u64; MAX_RAW_LANES],
        last_cons_rep: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        cached_bar4_cons: &mut [u64; MAX_RAW_LANES],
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
        let mut lag_overruns = 0u64;
        let mut tx_stalls = 0u64;
        let mut b4_reloads = 0u64;
        let mut rx_cred_writes = 0u64;
        let loop_end = if SINGLE_LANE { c_start + 1 } else { c_end };
        let bar_cap = bar_ring_slots as u64;

        for c in c_start..loop_end {
            let meta_ptr = unsafe { rx_zone_ptr.add(rx_meta_offset(c)) };
            let cons = rx_cons[c];
            let prod = unsafe { load_prod_idx(meta_ptr) };
            let avail = prod.wrapping_sub(cons);
            if avail == 0 {
                continue;
            }
            if avail > (rx_ring_slots as u64) {
                lag_overruns += 1;
            }
            let n = (avail as usize).min(LANE_DRAIN_CAP);

            let tx_c = if SINGLE_LANE && tx_w_mask > 0 {
                let t = tx_start + (*tx_rr & tx_w_mask);
                *tx_rr = tx_rr.wrapping_add(1);
                t
            } else {
                tx_start + ((c - c_start) & tx_w_mask)
            };
            let mut bpos = bar_pos[tx_c];

            // Direction A (`bar4_cons_head` check): ONCE per batch, ZERO instructions in inner pkt loop!
            let take = if BIDIR_CREDIT {
                let produced = bpos - 1;
                let mut tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
                if tx_sp < (n as u64) {
                    cached_bar4_cons[tx_c] = unsafe {
                        load_bar4_cons(rx_zone_ptr.add(raw_credit_line_offset(tx_c)))
                    };
                    b4_reloads += 1;
                    tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
                    if tx_sp == 0 {
                        tx_stalls += 1;
                        continue;
                    }
                }
                n.min(tx_sp as usize)
            } else {
                n
            };

            if got == 0 {
                t_busy0 = rdtsc();
            }
            batches += 1;

            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let bar_lane_base = unsafe { bar_base.add(tx_c << bar_subring_shift) };
            let mut idx = (cons as usize) & rx_slot_mask;

            // Counted inner loop: 0 extra instructions per packet even when BIDIR_CREDIT == true!
            for _ in 0..take {
                let rx_ptr = unsafe { lane_base.add(idx << 6) };
                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf = lane_base.add(((idx + 2) & rx_slot_mask) << 6);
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
                idx = (idx + 1) & rx_slot_mask;
                bpos += 1;
            }

            let new_cons = cons + (take as u64);
            rx_cons[c] = new_cons;
            bar_pos[tx_c] = bpos;

            // Direction B (`rx_cons_head` pushback): 1 x 64 B zero-SFENCE MOVDIR64B every `credit_stride` pkts!
            if BIDIR_CREDIT && credit_crossed_stride(new_cons, last_cons_rep[c], credit_stride) {
                unsafe { report_rx_cons_bar4(bar_base, c, new_cons) };
                last_cons_rep[c] = new_cons;
                rx_cred_writes += 1;
            }
            got += take;
        }

        if HW_RSS {
            rss_tbl.hits += l_hits;
        } else {
            flow_tbl.hits += l_hits;
        }
        stats.rx_lag_overruns += lag_overruns;
        stats.host_tx_credit_stalls += tx_stalls;
        stats.bar4_credit_reloads += b4_reloads;
        stats.host_rx_credit_writes += rx_cred_writes;
        if got > 0 {
            let g = got as u64;
            stats.rx_rpcs += g;
            stats.tx_rpcs += g;
            stats.bar4_lines_written += g + rx_cred_writes;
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

        let (eal, _) = Eal::init(eal_args)?;
        let tsc_hz = eal.tsc_hz() as f64;
        let cpu = unsafe { libc::sched_getcpu() };
        let socket = Port::socket_of(&eal, 0);

        let shared_maglev = Arc::new(FastMaglevShared::new(args.nb_backends));

        let rx_pool = Mempool::new_with_buf_size(&eal, "m290_sdp_rx", 8192, SDP_MBUF_BUF_SIZE, socket)?;
        let mut port = Port::start_with_opts_rss(&eal, 0, &rx_pool, 1, 2048, 2048, Some(SDP_MTU), false)?;
        let _ = port.promiscuous();
        let (_eth_stats, _all_qps) = port.split_queues();

        let lease_guard = Lease::acquire(&args.card)?;
        let bar4_slot = lease_guard.map_slot(&args.bar4)?;

        let card_proto = bar4_slot.read_u64(CTRL_CARD_RX_PROTO);
        let want_proto = match args.rx_opt {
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

        let bidir_credit = args.bidir_credit == OnOff::On;
        let credit_stride = args.credit_stride.clamp(16, 1024);
        let rx_ring_slots = effective_rx_ring_slots(args.rx_ring_slots);
        let bar4_slots_cap = args.bar4_slots_cap;

        let card_bidir = bar4_slot.read_u64(CTRL_BIDIR_CREDIT) != 0;
        let card_stride = bar4_slot.read_u64(CTRL_CREDIT_STRIDE);
        let card_rx_slots = bar4_slot.read_u64(CTRL_RX_RING_SLOTS) as usize;
        let card_b4_cap = bar4_slot.read_u64(CTRL_BAR4_SLOTS_CAP) as usize;
        if card_bidir != bidir_credit
            || card_stride != credit_stride
            || card_rx_slots != rx_ring_slots
            || card_b4_cap != bar4_slots_cap
        {
            return Err(format!(
                "MRV-290 config mismatch! host=(bidir={bidir_credit},stride={credit_stride},rx_slots={rx_ring_slots},b4_cap={bar4_slots_cap}) vs card=(bidir={card_bidir},stride={card_stride},rx_slots={card_rx_slots},b4_cap={card_b4_cap})"
            )
            .into());
        }

        let is_256 = matches!(args.workload_mode, WorkloadMode::Resp256 | WorkloadMode::TxPush256);
        let bar4_stride_eff: usize = if is_256 { BAR4_STRIDE_256 } else { BAR4_CELL_STRIDE_DEFAULT };
        let tx_proto_eff: u64 = if !is_256 {
            TX_PROTO_TAIL60
        } else {
            match args.tx256_mode {
                Tx256Mode::Tail252 => TX_PROTO_TAIL252,
                Tx256Mode::Toggle256_3strb => TX_PROTO_TOGGLE256_3STRB,
                Tx256Mode::Toggle256_4strb => TX_PROTO_TOGGLE256_4STRB,
            }
        };
        let rx_zone = Memzone::reserve_contiguous(&eal, "m292_rx_zone", RX_ZONE_BYTES, socket, 8 * 1024 * 1024)?;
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
        bar4_slot.write_u64(CTRL_TX256_MODE, tx_proto_eff);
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
        let app_rounds = args.app_rounds;
        let rx_demux = args.rx_demux;
        let verify_rx = args.verify_rx;
        let dst_ip_only = args.dst_ip_only;
        let rx_slot_mask = rx_ring_slots - 1;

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
                                    "START" => {
                                        coord_srv.push_active.store(true, Ordering::Release);
                                        reply_buf.push_str("{\"ok\":true}");
                                    }
                                    "STOP" => {
                                        coord_srv.push_active.store(false, Ordering::Release);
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
            let bar_subring_bytes = BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1);
            let phys_bar4_slots = bar_subring_bytes / bar4_stride_eff;
            let eff_bar4_slots = effective_bar4_ring_slots(phys_bar4_slots, bar4_slots_cap);
            println!(
                "MRV290_HOST READY mode={:?} rx_opt={:?} bidir_credit={} credit_stride={} rx_ring_slots={} bar4_ring_slots={} app_rounds={} verify_rx={} cpu={} host_cores={} n_rx_lanes={} n_tx_lanes={} numa={} pmu={}",
                workload_mode, rx_opt, bidir_credit, credit_stride, rx_ring_slots, eff_bar4_slots,
                app_rounds, verify_rx, cpu, host_cores, n_rx_lanes, n_tx_lanes, numa_str, host_pmu.is_some()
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

                let mut rx_cons = [0u64; MAX_RAW_LANES];
                let mut last_cons_rep = [0u64; MAX_RAW_LANES];
                let mut bar_pos = [1u64; MAX_RAW_LANES];
                let mut cached_bar4_cons = [0u64; MAX_RAW_LANES];
                let mut tx_rr: usize = 0;
                let mut empty_streak: u32 = 0;
                let tpl256 = build_template_256(
                    [0x02, 0x4d, 0x47, 0x00, 0x00, 0x01],
                    [0x02, 0x4d, 0x43, 0x00, 0x00, 0x00],
                    [192, 168, 0, 1],
                    [10, 0, 0, 1],
                );
                let mut stage256 = [Aligned256([0u8; 256]); 64];
                let mut stage256_dsts = [0usize; 64];
                let mut push_seq: u64 = 1;
                let tx256_mode = args.tx256_mode;
                let tx256_batch = args.tx256_batch;
                let txpush_rx_qps = args.txpush_rx_qps;

                let bar_subring_bytes = BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1);
                let bar_subring_shift = bar_subring_bytes.trailing_zeros();
                let phys_bar_slots = bar_subring_bytes / bar4_stride_eff;
                let bar_ring_slots = effective_bar4_ring_slots(phys_bar_slots, bar4_slots_cap);
                let bar_ring_mask = bar_ring_slots - 1;
                let tx_w_cnt = (tx_end - tx_start).max(1);
                let tx_w_mask = tx_w_cnt - 1;
                let single_lane = (c_end - c_start) == 1;

                let mut iter: u64 = 0;
                while !coord.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);
                    if (iter & 0xff) == 0 {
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
                                        agg.pmu_json = format_host_pmu(s0, &s1, wall_s, agg.rx_rpcs.max(agg.tx_rpcs));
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
                        WorkloadMode::RxSink => match (rx_opt, single_lane, rx_demux, verify_rx, bidir_credit) {
                            (RxOpt::R2, true, false, false, false) => sweep_rx_sink_batch::<false, true, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, false, false, false, false) => sweep_rx_sink_batch::<false, false, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, true, false, true, false) => sweep_rx_sink_batch::<false, true, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, false, false, true, false) => sweep_rx_sink_batch::<false, false, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, true, false, false, true) => sweep_rx_sink_batch::<false, true, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, false, false, false, true) => sweep_rx_sink_batch::<false, false, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, true, false, true, true) => sweep_rx_sink_batch::<false, true, false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, false, false, true, true) => sweep_rx_sink_batch::<false, false, false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, _, true, true, false) => sweep_rx_sink_batch::<false, false, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, _, true, true, true) => sweep_rx_sink_batch::<false, false, true, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, _, true, false, false) => sweep_rx_sink_batch::<false, false, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R2, _, true, false, true) => sweep_rx_sink_batch::<false, false, true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, _, _, true, false) => sweep_rx_sink_batch::<true, false, true, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, _, _, true, true) => sweep_rx_sink_batch::<true, false, true, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, _, _, false, false) => sweep_rx_sink_batch::<true, false, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                            (RxOpt::R4, _, _, false, true) => sweep_rx_sink_batch::<true, false, true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, rx_ring_slots, rx_slot_mask, credit_stride, app_rounds,
                                &mut rx_cons, &mut last_cons_rep, &mut demux_tbl, &mut stats,
                            ),
                        },
                        WorkloadMode::Maglev => match (rx_opt, dst_ip_only, single_lane, bidir_credit) {
                            (RxOpt::R2, false, true, false) => sweep_maglev_batch::<false, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, false, false, false) => sweep_maglev_batch::<false, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, false, true, true) => sweep_maglev_batch::<false, false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, false, false, true) => sweep_maglev_batch::<false, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, false, true, false) => sweep_maglev_batch::<true, false, true, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, false, false, false) => sweep_maglev_batch::<true, false, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, false, true, true) => sweep_maglev_batch::<true, false, true, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, false, false, true) => sweep_maglev_batch::<true, false, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, true, _, false) => sweep_maglev_batch::<false, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R2, true, _, true) => sweep_maglev_batch::<false, true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, true, _, false) => sweep_maglev_batch::<true, true, false, false>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                            (RxOpt::R4, true, _, true) => sweep_maglev_batch::<true, true, false, true>(
                                rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                credit_stride, app_rounds, &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                &mut cached_bar4_cons, &mut tx_rr, &mut fast_tbl, &mut rss_tbl, &maglev_shared, &mut stats,
                            ),
                        },
                        WorkloadMode::Resp256 => {
                            if bidir_credit {
                                sweep_resp256_batch::<true>(
                                    rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                    rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots,
                                    bar_ring_mask, credit_stride, tx256_mode, tx256_batch,
                                    &tpl256, &mut stage256, &mut stage256_dsts,
                                    &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                    &mut cached_bar4_cons, &mut tx_rr, &mut stats,
                                )
                            } else {
                                sweep_resp256_batch::<false>(
                                    rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                                    rx_ring_slots, rx_slot_mask, bar_subring_shift, bar_ring_slots,
                                    bar_ring_mask, credit_stride, tx256_mode, tx256_batch,
                                    &tpl256, &mut stage256, &mut stage256_dsts,
                                    &mut rx_cons, &mut last_cons_rep, &mut bar_pos,
                                    &mut cached_bar4_cons, &mut tx_rr, &mut stats,
                                )
                            }
                        }
                        WorkloadMode::TxPush256 => {
                            if !coord.push_active.load(Ordering::Acquire) {
                                std::thread::sleep(Duration::from_micros(50));
                                0
                            } else if bidir_credit {
                                sweep_txpush256_batch::<true>(
                                    rx_zone_ptr, bar_base, tx_start, worker_idx,
                                    bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                    tx256_mode, tx256_batch, txpush_rx_qps,
                                    &tpl256, &mut stage256, &mut stage256_dsts,
                                    &mut bar_pos, &mut cached_bar4_cons, &mut push_seq, &mut stats,
                                )
                            } else {
                                sweep_txpush256_batch::<false>(
                                    rx_zone_ptr, bar_base, tx_start, worker_idx,
                                    bar_subring_shift, bar_ring_slots, bar_ring_mask,
                                    tx256_mode, tx256_batch, txpush_rx_qps,
                                    &tpl256, &mut stage256, &mut stage256_dsts,
                                    &mut bar_pos, &mut cached_bar4_cons, &mut push_seq, &mut stats,
                                )
                            }
                        }
                    };

                    if got > 0 {
                        empty_streak = 0;
                    } else {
                        empty_streak = empty_streak.saturating_add(1);
                        // Flush pending rx_cons on idle only if >= half-stride accumulated (amortized at W=1, deadlock-free!)
                        if bidir_credit && empty_streak == 64 {
                            let idle_thresh = (credit_stride / 2).max(16);
                            for c in c_start..c_end {
                                let cur_c = rx_cons[c];
                                if credit_crossed_stride(cur_c, last_cons_rep[c], idle_thresh) {
                                    unsafe { report_rx_cons_bar4(bar_base, c, cur_c) };
                                    last_cons_rep[c] = cur_c;
                                    stats.host_rx_credit_writes += 1;
                                    stats.bar4_lines_written += 1;
                                }
                            }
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
            println!("MRV290_HOST_DONE {}", stats.to_json(tsc_hz, &numa_str));
            Ok(())
        })?;

        Ok(())
    }
}
