//! MRV-284 Single-Host-Core `85+ Mpps` Pure `64 B` Raw Ethernet Stateful Maglev L4 LB
//! on `saturn` (`H = 1..4`, `cpu40..43`, reuses CN106 `mrv283_card` & `mercury` `mrv-raw-client`).
//!
//! Crisp single-variable Occam's Razor host optimization ladder (`--opt-level`):
//! - `h0` : Exact MRV-282 baseline (`Aligned64` 2xYMM stack copy + `[30..34]` cross-32B SF stall
//!          + runtime `card_credit_cap` branch + `imul` subring stride + memory `hits += 1`, B=32)
//! - `h1` : Zero-copy in-place `rx_zone` verify/patch -> immediate `MOVDIR64B` + collision-free
//!          post-`MOVDIR64B` beat restore (isolates eliminating `Aligned64` copy & reader SF stall)
//! - `h2` : `h1` + monomorphized zero-credit & `ONE_TO_ONE` hot loop, shift-based BAR4 stride,
//!          register-held flow counters, single-mask probe, zero duplicate `tail_q3` loads,
//!          single-fold LE RFC 1624 checksum, `LANE_DRAIN_CAP = 64`
//! - `h3` : `h2` + `2x` packet-level interleaved scalar `jhash_3words_x2` + parallel flow lookup
//!          + `+2/+3` L1d prefetch + zero-copy 1-pair pipelined `MOVDIR64B` (drains narrow stores
//!          into L1d before `MOVDIR64B`, eliminating writer-side store-forwarding stall!)
//! - `h3s`: `h3` with 128-bit `xmm` AVX-512VL (`vprold`) 2-lane SIMD `jhash_3words_x2_simd`

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv284_host runs on the x86_64 host");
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
        CTRL_RX_ZONE_IOVA, RX_ZONE_BYTES, RpcCell, SDP_MBUF_BUF_SIZE, SDP_MTU,
    };
    use mrv279::zc::{
        CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, CTRL_ZC_LINES, CTRL_ZC_MODE, ZC_MODE_VEC4,
    };
    use mrv284::{
        Aligned64, FastFlowTable, FastMaglevShared, MAGLEV_DEFAULT_BACKENDS, MAX_RAW_LANES,
        MaglevFlowTable, MaglevShared, RAW_HOST_CTRL_PORT, RX_SLOT_MASK, RxPollStatus,
        extract_5tuple_vip_words, jhash_3words, jhash_3words_x2, jhash_3words_x2_simd,
        load_tail_q3, patch_rx_cell_inplace, poll_raw_rx_cell, poll_rx_inplace,
        raw_credit_line_offset, restore_rx_beats_inplace, verify_beats_q0_q12_inplace,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt::{PageFaults, lock_all_memory};

    const CTRL_CPU: usize = 56;
    const LANE_DRAIN_CAP_BASE: usize = 32;
    const LANE_DRAIN_CAP_FAST: usize = 64;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum OptLevel {
        H0,
        H1,
        H2,
        H3,
        H3s,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = OptLevel::H3)]
        opt_level: OptLevel,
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
        /// Single-variable Ensō `maglev.hpp` exact check: rewrite `dst_ip` ONLY (no `dst_mac` or IPv4 csum).
        #[arg(long)]
        dst_ip_only: bool,
        /// Disable 1-pair zero-copy pipelined `MOVDIR64B` in `h3`/`h3s` (for Stage 0 micro-ablation).
        #[arg(long)]
        no_pipe_emit: bool,
        #[arg(long, default_value_t = 0)]
        credit_lines: u64,
        #[arg(long, default_value_t = 8)]
        credit_hyst: u64,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pmu: bool,
    }

    // -------------------------------------------------------------------------
    // 100% Non-Multiplexed Host Core (incl. LD_BLOCKS.STORE_FORWARD) + Socket-1 Uncore PMU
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
    const PERF_COUNT_HW_REF_CPU_CYCLES: u64 = 9;
    const PERF_COUNT_SW_PAGE_FAULTS: u64 = 2;
    const CORE_LLC_LOADS: u64 = 0x00002;
    const CORE_LLC_LOAD_MISSES: u64 = 0x10002;
    const CORE_DTLB_LOAD_MISSES: u64 = 0x10003;
    /// Intel Golden Cove (Sapphire Rapids): `LD_BLOCKS.STORE_FORWARD` (event=0x03, umask=0x02).
    const CORE_LD_BLOCKS_STORE_FORWARD: u64 = 0x0203;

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
        llc_loads: PerfCounter,
        llc_load_misses: PerfCounter,
        dtlb_load_misses: PerfCounter,
        ld_blocks_sf: PerfCounter,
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
        llc_loads: Sample,
        llc_load_misses: Sample,
        dtlb_load_misses: Sample,
        ld_blocks_sf: Sample,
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
            let llc_loads = PerfCounter::open(PERF_TYPE_HW_CACHE, CORE_LLC_LOADS, cpu)?;
            let llc_load_misses = PerfCounter::open(PERF_TYPE_HW_CACHE, CORE_LLC_LOAD_MISSES, cpu)?;
            let dtlb_load_misses = PerfCounter::open(PERF_TYPE_HW_CACHE, CORE_DTLB_LOAD_MISSES, cpu)?;
            let ld_blocks_sf = PerfCounter::open(PERF_TYPE_RAW, CORE_LD_BLOCKS_STORE_FORWARD, cpu)?;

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
                llc_loads,
                llc_load_misses,
                dtlb_load_misses,
                ld_blocks_sf,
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
                llc_loads: self.llc_loads.read(),
                llc_load_misses: self.llc_load_misses.read(),
                dtlb_load_misses: self.dtlb_load_misses.read(),
                ld_blocks_sf: self.ld_blocks_sf.read(),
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

    fn format_host_pmu(s0: &HostSnap, s1: &HostSnap, wall_s: f64, tx_rpcs: u64) -> String {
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
        let llc_l = track(s1.llc_loads.delta(s0.llc_loads));
        let llc_m = track(s1.llc_load_misses.delta(s0.llc_load_misses));
        let dtlb_m = track(s1.dtlb_load_misses.delta(s0.dtlb_load_misses));
        let ld_sf = track(s1.ld_blocks_sf.delta(s0.ld_blocks_sf));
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
        let mesh_ghz = if wall_s > 0.0 { mesh as f64 / wall_s / 1e9 } else { 0.0 };
        let itom_tot = io_hit + io_miss;
        let ddio_hit_pct = if itom_tot > 0 { io_hit as f64 * 100.0 / itom_tot as f64 } else { 0.0 };
        let imc_total_bytes = (imc_r + imc_w) * 64;
        let imc_gbps = if wall_s > 0.0 { (imc_total_bytes as f64) / wall_s / 1e9 } else { 0.0 };
        let imc_b_per_req = if tx_rpcs > 0 { (imc_total_bytes as f64) / (tx_rpcs as f64) } else { 0.0 };
        let cyc_per_req = if tx_rpcs > 0 { (cyc as f64) / (tx_rpcs as f64) } else { 0.0 };
        let ins_per_req = if tx_rpcs > 0 { (ins as f64) / (tx_rpcs as f64) } else { 0.0 };
        let sf_per_req = if tx_rpcs > 0 { (ld_sf as f64) / (tx_rpcs as f64) } else { 0.0 };

        format!(
            "{{\"cpu\":{},\"cycles\":{},\"ref_cycles\":{},\"instructions\":{},\"ghz\":{:.4},\"ipc\":{:.4},\
             \"cycles_per_req\":{:.1},\"instr_per_req\":{:.1},\
             \"ld_blocks_sf\":{},\"ld_blocks_sf_per_req\":{:.4},\
             \"page_faults\":{},\"llc_loads\":{},\"llc_load_misses\":{},\"dtlb_load_misses\":{},\
             \"cha_ia_wcilf\":{},\"cha_io_hit_itom\":{},\"cha_io_miss_itom\":{},\"ddio_hit_pct\":{:.3},\
             \"mesh_ghz\":{:.4},\"iio1_cpu_wr\":{},\"iio1_inb_wr\":{},\"iio1_inb_rd\":{},\
             \"imc_cas_rd\":{},\"imc_cas_wr\":{},\"imc_total_bytes\":{},\"imc_gbps\":{:.4},\"imc_bytes_per_req\":{:.2},\
             \"min_running_pct\":{:.2}}}",
            s1.cpu, cyc, ref_cyc, ins, ghz, ipc, cyc_per_req, ins_per_req,
            ld_sf, sf_per_req,
            pf, llc_l, llc_m, dtlb_m,
            wcilf, io_hit, io_miss, ddio_hit_pct, mesh_ghz, iio_cwr, iio_iwr, iio_ird,
            imc_r, imc_w, imc_total_bytes, imc_gbps, imc_b_per_req, min_pct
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

    #[inline(never)]
    fn spin_ramp_step(mut state: u64) -> u64 {
        for _ in 0..160 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            state ^= state >> 29;
            std::hint::black_box(state);
        }
        state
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
        flow_hits: u64,
        flow_misses: u64,
        flow_evictions: u64,
        bad: u64,
        torn: u64,
        wc_split_retries: u64,
        tx_drops: u64,
        bar4_lines_written: u64,
        credit_waits: u64,
        empty_polls: u64,
        busy_polls: u64,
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
            self.flow_hits += o.flow_hits;
            self.flow_misses += o.flow_misses;
            self.flow_evictions += o.flow_evictions;
            self.bad += o.bad;
            self.torn += o.torn;
            self.wc_split_retries += o.wc_split_retries;
            self.tx_drops += o.tx_drops;
            self.bar4_lines_written += o.bar4_lines_written;
            self.credit_waits += o.credit_waits;
            self.empty_polls += o.empty_polls;
            self.busy_polls += o.busy_polls;
            self.busy_tsc += o.busy_tsc;
        }

        fn to_json(&self, tsc_hz: f64, numa: &str) -> String {
            let rpcs_mps = if self.dt_s > 0.0 { self.tx_rpcs as f64 / self.dt_s / 1e6 } else { 0.0 };
            let busy_ns_per_req = if self.tx_rpcs > 0 && tsc_hz > 0.0 {
                (self.busy_tsc as f64 / tsc_hz) * 1e9 / (self.tx_rpcs as f64)
            } else {
                0.0
            };
            let tot_lookups = self.flow_hits + self.flow_misses;
            let hit_pct = if tot_lookups > 0 {
                100.0 * (self.flow_hits as f64) / (tot_lookups as f64)
            } else {
                0.0
            };
            let miss_pct = if tot_lookups > 0 {
                100.0 * (self.flow_misses as f64) / (tot_lookups as f64)
            } else {
                0.0
            };
            let avg_drain = if self.busy_polls > 0 {
                self.tx_rpcs as f64 / self.busy_polls as f64
            } else {
                0.0
            };
            format!(
                "{{\"dt_s\":{:.6},\"rx_rpcs\":{},\"tx_rpcs\":{},\"rpcs_mps\":{:.6},\
                 \"flow_hits\":{},\"flow_misses\":{},\"flow_evictions\":{},\
                 \"flow_hit_pct\":{:.3},\"flow_miss_pct\":{:.3},\
                 \"bad\":{},\"torn\":{},\"wc_split_retries\":{},\"tx_drops\":{},\
                 \"bar4_lines\":{},\"credit_waits\":{},\"empty_polls\":{},\"busy_polls\":{},\
                 \"avg_drain\":{:.2},\"busy_ns_per_req\":{:.2},\"page_faults\":{},\"minor_pf\":{},\"major_pf\":{},\
                 \"numa\":\"{}\",\"pmu\":{}}}",
                self.dt_s, self.rx_rpcs, self.tx_rpcs, rpcs_mps,
                self.flow_hits, self.flow_misses, self.flow_evictions,
                hit_pct, miss_pct,
                self.bad, self.torn, self.wc_split_retries, self.tx_drops,
                self.bar4_lines_written, self.credit_waits, self.empty_polls, self.busy_polls,
                avg_drain, busy_ns_per_req, self.page_faults, self.minor_pf, self.major_pf,
                numa, self.pmu_json
            )
        }
    }

    struct Coord {
        quit: AtomicBool,
        cmd_word: AtomicU64, // (gen << 4) | cmd: 1=RESET, 2=STATS, 3=QUIT, 4=RESET_TABLE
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
    fn retry_torn_rx_cell_copy(
        rx_ptr: *const u8,
        rseq: u64,
        work: &mut Aligned64,
        tsc_hz: f64,
        stats: &mut HostStats,
    ) -> bool {
        stats.wc_split_retries += 1;
        let t_wait = rdtsc();
        let wait_limit = (tsc_hz / 1_000.0) as u64;
        loop {
            match unsafe { poll_raw_rx_cell(rx_ptr, rseq, work) } {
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

    #[cold]
    #[inline(never)]
    fn retry_torn_rx_cell_inplace(
        rx_ptr: *const u8,
        rseq: u64,
        tsc_hz: f64,
        stats: &mut HostStats,
    ) -> bool {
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

    // =========================================================================
    // H0: Exact MRV-282 Baseline Hot Loop (`Aligned64` 2xYMM copy + SF stall)
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_h0<const DST_IP_ONLY: bool>(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        bar_subring_bytes: usize,
        bar_ring_mask: usize,
        card_credit_cap: u64,
        tsc_hz: f64,
        rx_seq: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        bar_consumed: &mut [u64; MAX_RAW_LANES],
        flow_tbl: &mut MaglevFlowTable,
        maglev_shared: &MaglevShared,
        stats: &mut HostStats,
    ) {
        let mut got = 0usize;
        let mut blocked_credit = false;
        let mut work = Aligned64::default();
        let mut t_busy0 = 0u64;

        for c in c_start..c_end {
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let mut rseq = rx_seq[c];
            let first_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
            let tail_first = unsafe { load_tail_q3(first_ptr) };
            if tail_first != (rseq as u32) {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }

            let tx_c = tx_start + ((c - c_start) & tx_w_mask);
            let bar_lane_base = unsafe { bar_base.add(tx_c * bar_subring_bytes) };
            let mut bpos = bar_pos[tx_c];
            let mut drained_lane = 0usize;

            while drained_lane < LANE_DRAIN_CAP_BASE {
                if card_credit_cap > 0 {
                    let written = bpos - 1;
                    if written.saturating_sub(bar_consumed[tx_c]) + 1 > card_credit_cap {
                        let cptr = unsafe { rx_zone_ptr.add(raw_credit_line_offset(tx_c)) };
                        if let Some(v) = unsafe { RpcCell::poll_credit(cptr) } {
                            if v > bar_consumed[tx_c] {
                                bar_consumed[tx_c] = v;
                            }
                        }
                        if written.saturating_sub(bar_consumed[tx_c]) + 1 > card_credit_cap {
                            blocked_credit = true;
                            break;
                        }
                    }
                }

                let rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
                match unsafe { poll_raw_rx_cell(rx_ptr, rseq, &mut work) } {
                    RxPollStatus::Empty => break,
                    RxPollStatus::Torn => {
                        if !retry_torn_rx_cell_copy(rx_ptr, rseq, &mut work, tsc_hz, stats) {
                            break;
                        }
                    }
                    RxPollStatus::Ready => {}
                }

                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf_ptr = lane_base.add((((rseq.wrapping_add(1)) as usize) & RX_SLOT_MASK) << 6);
                    _mm_prefetch(pf_ptr as *const i8, _MM_HINT_T0);
                }

                flow_tbl.process_direct_cell::<DST_IP_ONLY>(maglev_shared, &mut work.0);
                unsafe {
                    *(work.0.as_mut_ptr().add(60) as *mut u32) = (bpos as u32).to_le();
                }
                let slot_dst = unsafe {
                    bar_lane_base.add((((bpos.wrapping_sub(1)) as usize) & bar_ring_mask) << 7)
                };
                unsafe { movdir64b(slot_dst, &work) };

                rseq += 1;
                bpos += 1;
                drained_lane += 1;
            }

            rx_seq[c] = rseq;
            bar_pos[tx_c] = bpos;
            got += drained_lane;
        }

        if got > 0 {
            let g = got as u64;
            stats.rx_rpcs += g;
            stats.tx_rpcs += g;
            stats.bar4_lines_written += g;
            stats.busy_polls += 1;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
            if blocked_credit {
                stats.credit_waits += 1;
            }
        }
    }

    // =========================================================================
    // H1: Single-Var Step 1 — Zero-Copy In-Place `rx_zone` Patch -> `MOVDIR64B`
    // (Eliminates `Aligned64` 2xYMM copy & cross-32B `[30..34]` SF stall ONLY)
    // =========================================================================
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_h1<const DST_IP_ONLY: bool>(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        bar_subring_bytes: usize,
        bar_ring_mask: usize,
        card_credit_cap: u64,
        tsc_hz: f64,
        rx_seq: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        bar_consumed: &mut [u64; MAX_RAW_LANES],
        flow_tbl: &mut MaglevFlowTable,
        maglev_shared: &MaglevShared,
        stats: &mut HostStats,
    ) {
        let mut got = 0usize;
        let mut blocked_credit = false;
        let mut t_busy0 = 0u64;

        for c in c_start..c_end {
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let mut rseq = rx_seq[c];
            let first_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
            let tail_first = unsafe { load_tail_q3(first_ptr) };
            if tail_first != (rseq as u32) {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }

            let tx_c = tx_start + ((c - c_start) & tx_w_mask);
            let bar_lane_base = unsafe { bar_base.add(tx_c * bar_subring_bytes) };
            let mut bpos = bar_pos[tx_c];
            let mut drained_lane = 0usize;

            while drained_lane < LANE_DRAIN_CAP_BASE {
                if card_credit_cap > 0 {
                    let written = bpos - 1;
                    if written.saturating_sub(bar_consumed[tx_c]) + 1 > card_credit_cap {
                        let cptr = unsafe { rx_zone_ptr.add(raw_credit_line_offset(tx_c)) };
                        if let Some(v) = unsafe { RpcCell::poll_credit(cptr) } {
                            if v > bar_consumed[tx_c] {
                                bar_consumed[tx_c] = v;
                            }
                        }
                        if written.saturating_sub(bar_consumed[tx_c]) + 1 > card_credit_cap {
                            blocked_credit = true;
                            break;
                        }
                    }
                }

                let rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
                match unsafe { poll_rx_inplace(rx_ptr, rseq) } {
                    RxPollStatus::Empty => break,
                    RxPollStatus::Torn => {
                        if !retry_torn_rx_cell_inplace(rx_ptr, rseq, tsc_hz, stats) {
                            break;
                        }
                    }
                    RxPollStatus::Ready => {}
                }

                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf_ptr = lane_base.add((((rseq.wrapping_add(1)) as usize) & RX_SLOT_MASK) << 6);
                    _mm_prefetch(pf_ptr as *const i8, _MM_HINT_T0);
                }

                // Patch 64 B slot directly in-place on `rx_zone` (ZERO `Aligned64` stack copy!)
                let cell_mut = unsafe { &mut *(rx_ptr as *mut [u8; 64]) };
                flow_tbl.process_direct_cell::<DST_IP_ONLY>(maglev_shared, cell_mut);
                unsafe {
                    *(rx_ptr.add(60) as *mut u32) = (bpos as u32).to_le();
                }
                let slot_dst = unsafe {
                    bar_lane_base.add((((bpos.wrapping_sub(1)) as usize) & bar_ring_mask) << 7)
                };
                unsafe {
                    movdir64b(slot_dst, &*(rx_ptr as *const Aligned64));
                    restore_rx_beats_inplace::<false>(rx_ptr, rseq as u32);
                }

                rseq += 1;
                bpos += 1;
                drained_lane += 1;
            }

            rx_seq[c] = rseq;
            bar_pos[tx_c] = bpos;
            got += drained_lane;
        }

        if got > 0 {
            let g = got as u64;
            stats.rx_rpcs += g;
            stats.tx_rpcs += g;
            stats.bar4_lines_written += g;
            stats.busy_polls += 1;
            stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            stats.empty_polls += 1;
            if blocked_credit {
                stats.credit_waits += 1;
            }
        }
    }

    struct ColdDrainEnv<'a> {
        bar_ring_mask: usize,
        tsc_hz: f64,
        stats: &'a mut HostStats,
    }

    // =========================================================================
    // H2: Single-Var Step 2 — Monomorphized Zero-Credit + Shift Stride +
    //     Register Counters + Zero Duplicate `tail_q3` + LE Single-Fold Csum
    // =========================================================================
    #[inline(never)]
    fn drain_lane_h2<const DST_IP_ONLY: bool, const ONE_TO_ONE: bool>(
        lane_base: *mut u8,
        bar_lane_base: *mut u8,
        mut rseq: u64,
        mut bpos: u64,
        flow_tbl: &mut FastFlowTable,
        shared: &FastMaglevShared,
        env: &mut ColdDrainEnv<'_>,
    ) -> usize {
        let bar_ring_mask = env.bar_ring_mask;
        let backends = shared.backends.as_ptr();
        let lut = &shared.lut;
        let mut drained = 0usize;
        let mut l_hits = 0u64;
        let mut rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };

        loop {
            let exp32 = rseq as u32;
            if !unsafe { verify_beats_q0_q12_inplace(rx_ptr, exp32) } {
                if !retry_torn_rx_cell_inplace(rx_ptr, rseq, env.tsc_hz, env.stats) {
                    break;
                }
            }

            unsafe {
                use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                let pf_ptr = lane_base.add((((rseq.wrapping_add(1)) as usize) & RX_SLOT_MASK) << 6);
                _mm_prefetch(pf_ptr as *const i8, _MM_HINT_T0);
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
                restore_rx_beats_inplace::<ONE_TO_ONE>(rx_ptr, exp32);
            }

            rseq += 1;
            if !ONE_TO_ONE {
                bpos += 1;
            }
            drained += 1;
            if drained >= LANE_DRAIN_CAP_FAST {
                break;
            }
            rx_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
            if unsafe { load_tail_q3(rx_ptr) } != (rseq as u32) {
                break;
            }
        }

        flow_tbl.hits += l_hits;
        drained
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_h2<const DST_IP_ONLY: bool, const ONE_TO_ONE: bool>(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        bar_subring_shift: u32,
        bar_ring_mask: usize,
        tsc_hz: f64,
        rx_seq: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        flow_tbl: &mut FastFlowTable,
        shared: &FastMaglevShared,
        stats: &mut HostStats,
    ) {
        let mut got = 0usize;
        let mut t_busy0 = 0u64;
        let mut env = ColdDrainEnv { bar_ring_mask, tsc_hz, stats };

        for c in c_start..c_end {
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let rseq = rx_seq[c];
            let first_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
            if unsafe { load_tail_q3(first_ptr) } != (rseq as u32) {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }

            let tx_c = if ONE_TO_ONE {
                c
            } else {
                tx_start + ((c - c_start) & tx_w_mask)
            };
            let bar_lane_base = unsafe { bar_base.add(tx_c << bar_subring_shift) };
            let bpos = if ONE_TO_ONE { rseq } else { bar_pos[tx_c] };
            let drained = drain_lane_h2::<DST_IP_ONLY, ONE_TO_ONE>(
                lane_base, bar_lane_base, rseq, bpos, flow_tbl, shared, &mut env,
            );
            rx_seq[c] = rseq + (drained as u64);
            bar_pos[tx_c] = bpos + (drained as u64);
            got += drained;
        }

        if got > 0 {
            let g = got as u64;
            env.stats.rx_rpcs += g;
            env.stats.tx_rpcs += g;
            env.stats.bar4_lines_written += g;
            env.stats.busy_polls += 1;
            env.stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            env.stats.empty_polls += 1;
        }
    }

    // =========================================================================
    // H3 / H3s: Single-Var Step 3 — `2x` Interleaved Hash & Flow Lookup +
    //           `+2/+3` L1d Prefetch + Zero-Copy 1-Pair Pipelined `MOVDIR64B`
    // =========================================================================
    #[inline(always)]
    unsafe fn flush_pair_inplace<const ONE_TO_ONE: bool>(
        lane_base: *mut u8,
        bar_lane_base: *mut u8,
        p_rseq0: u64,
        p_bpos0: u64,
        bar_ring_mask: usize,
    ) {
        let p_rx0 = unsafe { lane_base.add((((p_rseq0.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
        let p_rx1 = unsafe { lane_base.add(((p_rseq0 as usize) & RX_SLOT_MASK) << 6) };
        let p_dst0 = unsafe { bar_lane_base.add((((p_bpos0.wrapping_sub(1)) as usize) & bar_ring_mask) << 7) };
        let p_dst1 = unsafe { bar_lane_base.add(((p_bpos0 as usize) & bar_ring_mask) << 7) };
        unsafe {
            movdir64b(p_dst0, &*(p_rx0 as *const Aligned64));
            restore_rx_beats_inplace::<ONE_TO_ONE>(p_rx0, p_rseq0 as u32);
            movdir64b(p_dst1, &*(p_rx1 as *const Aligned64));
            restore_rx_beats_inplace::<ONE_TO_ONE>(p_rx1, p_rseq0.wrapping_add(1) as u32);
        }
    }

    #[inline(never)]
    fn drain_lane_h3<
        const DST_IP_ONLY: bool,
        const ONE_TO_ONE: bool,
        const PIPE_EMIT: bool,
        const SIMD_HASH: bool,
    >(
        lane_base: *mut u8,
        bar_lane_base: *mut u8,
        mut rseq: u64,
        mut bpos: u64,
        flow_tbl: &mut FastFlowTable,
        shared: &FastMaglevShared,
        env: &mut ColdDrainEnv<'_>,
    ) -> usize {
        let bar_ring_mask = env.bar_ring_mask;
        let backends = shared.backends.as_ptr();
        let lut = &shared.lut;
        let mut drained = 0usize;
        let mut l_hits = 0u64;
        let mut rx_ptr0 = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };

        loop {
            let exp0 = rseq as u32;
            let rseq1 = rseq + 1;
            let exp1 = rseq1 as u32;
            let rx_ptr1 = unsafe { lane_base.add(((rseq as usize) & RX_SLOT_MASK) << 6) };

            // 2x fast path whenever at least 2 packets are ready in this lane!
            if drained + 2 <= LANE_DRAIN_CAP_FAST && unsafe { load_tail_q3(rx_ptr1) } == exp1 {
                let ok0 = unsafe { verify_beats_q0_q12_inplace(rx_ptr0, exp0) };
                let ok1 = unsafe { verify_beats_q0_q12_inplace(rx_ptr1, exp1) };
                if !ok0 || !ok1 {
                    if !ok0 && !retry_torn_rx_cell_inplace(rx_ptr0, rseq, env.tsc_hz, env.stats) {
                        break;
                    }
                    if !ok1 && !retry_torn_rx_cell_inplace(rx_ptr1, rseq1, env.tsc_hz, env.stats) {
                        break;
                    }
                }

                // Prefetch +2 and +3 slots ahead into L1d
                unsafe {
                    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                    let pf2 = lane_base.add((((rseq.wrapping_add(1)) as usize) & RX_SLOT_MASK) << 6);
                    let pf3 = lane_base.add((((rseq.wrapping_add(2)) as usize) & RX_SLOT_MASK) << 6);
                    _mm_prefetch(pf2 as *const i8, _MM_HINT_T0);
                    _mm_prefetch(pf3 as *const i8, _MM_HINT_T0);
                }

                let (w0_a, w1_a, w2_a) = unsafe { extract_5tuple_vip_words(rx_ptr0) };
                let (w0_b, w1_b, w2_b) = unsafe { extract_5tuple_vip_words(rx_ptr1) };

                let (h0, h1) = if SIMD_HASH {
                    jhash_3words_x2_simd(w0_a, w1_a, w2_a, w0_b, w1_b, w2_b)
                } else {
                    jhash_3words_x2(w0_a, w1_a, w2_a, w0_b, w1_b, w2_b)
                };

                let bid0 = flow_tbl.lookup_or_insert_local(lut, h0, &mut l_hits);
                let bid1 = flow_tbl.lookup_or_insert_local(lut, h1, &mut l_hits);
                let ent0 = unsafe { &*backends.add(bid0 as usize) };
                let ent1 = unsafe { &*backends.add(bid1 as usize) };

                let cur_bpos = if ONE_TO_ONE { rseq } else { bpos };
                unsafe {
                    patch_rx_cell_inplace::<DST_IP_ONLY, ONE_TO_ONE>(rx_ptr0, ent0, cur_bpos as u32);
                    patch_rx_cell_inplace::<DST_IP_ONLY, ONE_TO_ONE>(rx_ptr1, ent1, (cur_bpos + 1) as u32);
                }

                if PIPE_EMIT {
                    // Emit previous pair `(rseq - 2, rseq - 1)` with ZERO spilled pointer variables!
                    if drained > 0 {
                        unsafe {
                            flush_pair_inplace::<ONE_TO_ONE>(
                                lane_base,
                                bar_lane_base,
                                rseq - 2,
                                cur_bpos - 2,
                                bar_ring_mask,
                            );
                        }
                    }
                } else {
                    let dst0 = unsafe {
                        bar_lane_base.add((((cur_bpos.wrapping_sub(1)) as usize) & bar_ring_mask) << 7)
                    };
                    let dst1 = unsafe {
                        bar_lane_base.add(((cur_bpos as usize) & bar_ring_mask) << 7)
                    };
                    unsafe {
                        movdir64b(dst0, &*(rx_ptr0 as *const Aligned64));
                        restore_rx_beats_inplace::<ONE_TO_ONE>(rx_ptr0, exp0);
                        movdir64b(dst1, &*(rx_ptr1 as *const Aligned64));
                        restore_rx_beats_inplace::<ONE_TO_ONE>(rx_ptr1, exp1);
                    }
                }

                rseq += 2;
                if !ONE_TO_ONE {
                    bpos += 2;
                }
                drained += 2;
                if drained >= LANE_DRAIN_CAP_FAST {
                    break;
                }
                rx_ptr0 = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
                if unsafe { load_tail_q3(rx_ptr0) } != (rseq as u32) {
                    break;
                }
            } else {
                // 1x tail / W=1 low-latency fast path (0 ns tax at W=1!)
                if !unsafe { verify_beats_q0_q12_inplace(rx_ptr0, exp0) } {
                    if !retry_torn_rx_cell_inplace(rx_ptr0, rseq, env.tsc_hz, env.stats) {
                        break;
                    }
                }
                let (w0, w1, w2) = unsafe { extract_5tuple_vip_words(rx_ptr0) };
                let h = jhash_3words(w0, w1, w2, 0);
                let bid = flow_tbl.lookup_or_insert_local(lut, h, &mut l_hits);
                let ent = unsafe { &*backends.add(bid as usize) };
                let cur_bpos = if ONE_TO_ONE { rseq } else { bpos };
                let dst0 = unsafe {
                    bar_lane_base.add((((cur_bpos.wrapping_sub(1)) as usize) & bar_ring_mask) << 7)
                };
                unsafe {
                    patch_rx_cell_inplace::<DST_IP_ONLY, ONE_TO_ONE>(rx_ptr0, ent, cur_bpos as u32);
                }
                if PIPE_EMIT && drained > 0 {
                    unsafe {
                        flush_pair_inplace::<ONE_TO_ONE>(
                            lane_base,
                            bar_lane_base,
                            rseq - 2,
                            cur_bpos - 2,
                            bar_ring_mask,
                        );
                    }
                }
                unsafe {
                    movdir64b(dst0, &*(rx_ptr0 as *const Aligned64));
                    restore_rx_beats_inplace::<ONE_TO_ONE>(rx_ptr0, exp0);
                }
                flow_tbl.hits += l_hits;
                return drained + 1;
            }
        }

        if PIPE_EMIT && drained > 0 {
            let cur_bpos = if ONE_TO_ONE { rseq } else { bpos };
            unsafe {
                flush_pair_inplace::<ONE_TO_ONE>(
                    lane_base,
                    bar_lane_base,
                    rseq - 2,
                    cur_bpos - 2,
                    bar_ring_mask,
                );
            }
        }

        flow_tbl.hits += l_hits;
        drained
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sweep_h3<
        const DST_IP_ONLY: bool,
        const ONE_TO_ONE: bool,
        const PIPE_EMIT: bool,
        const SIMD_HASH: bool,
    >(
        rx_zone_ptr: *mut u8,
        bar_base: *mut u8,
        c_start: usize,
        c_end: usize,
        tx_start: usize,
        tx_w_mask: usize,
        bar_subring_shift: u32,
        bar_ring_mask: usize,
        tsc_hz: f64,
        rx_seq: &mut [u64; MAX_RAW_LANES],
        bar_pos: &mut [u64; MAX_RAW_LANES],
        flow_tbl: &mut FastFlowTable,
        shared: &FastMaglevShared,
        stats: &mut HostStats,
    ) {
        let mut got = 0usize;
        let mut t_busy0 = 0u64;
        let mut env = ColdDrainEnv { bar_ring_mask, tsc_hz, stats };

        for c in c_start..c_end {
            let lane_base = unsafe { rx_zone_ptr.add(c << 17) };
            let rseq = rx_seq[c];
            let first_ptr = unsafe { lane_base.add((((rseq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6) };
            if unsafe { load_tail_q3(first_ptr) } != (rseq as u32) {
                continue;
            }
            if got == 0 {
                t_busy0 = rdtsc();
            }

            let tx_c = if ONE_TO_ONE {
                c
            } else {
                tx_start + ((c - c_start) & tx_w_mask)
            };
            let bar_lane_base = unsafe { bar_base.add(tx_c << bar_subring_shift) };
            let bpos = if ONE_TO_ONE { rseq } else { bar_pos[tx_c] };
            let drained = drain_lane_h3::<DST_IP_ONLY, ONE_TO_ONE, PIPE_EMIT, SIMD_HASH>(
                lane_base, bar_lane_base, rseq, bpos, flow_tbl, shared, &mut env,
            );
            rx_seq[c] = rseq + (drained as u64);
            bar_pos[tx_c] = bpos + (drained as u64);
            got += drained;
        }

        if got > 0 {
            let g = got as u64;
            env.stats.rx_rpcs += g;
            env.stats.tx_rpcs += g;
            env.stats.bar4_lines_written += g;
            env.stats.busy_polls += 1;
            env.stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
        } else {
            env.stats.empty_polls += 1;
        }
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
        if args.credit_lines > 0 && !matches!(args.opt_level, OptLevel::H0 | OptLevel::H1) {
            return Err("--credit-lines > 0 is only supported on h0/h1 (h2/h3 monomorphize zero-credit)".into());
        }

        let (eal, _) = Eal::init(eal_args)?;
        let tsc_hz = eal.tsc_hz() as f64;
        let cpu = unsafe { libc::sched_getcpu() };
        let socket = Port::socket_of(&eal, 0);

        let shared_maglev = Arc::new(FastMaglevShared::new(args.nb_backends));

        let rx_pool = Mempool::new_with_buf_size(&eal, "m284_sdp_rx", 8192, SDP_MBUF_BUF_SIZE, socket)?;
        let mut port = Port::start_with_opts_rss(&eal, 0, &rx_pool, 1, 2048, 2048, Some(SDP_MTU), false)?;
        let _ = port.promiscuous();
        let (_eth_stats, _all_qps) = port.split_queues();

        let lease_guard = Lease::acquire(&args.card)?;
        let bar4_slot = lease_guard.map_slot(&args.bar4)?;

        let bar4_stride_eff: usize = BAR4_CELL_STRIDE_DEFAULT; // 128 B
        let rx_zone = Memzone::reserve_contiguous(&eal, "m284_rx_zone", RX_ZONE_BYTES, socket, 8 * 1024 * 1024)?;
        unsafe { std::ptr::write_bytes(rx_zone.as_ptr(), 0, RX_ZONE_BYTES) };

        let cc = bar4_slot.read_u64(CTRL_CARD_CORES) as usize;
        let n_card_rx = if cc >= 1 && cc <= MAX_RAW_LANES { cc } else { 1 };
        let tc = bar4_slot.read_u64(CTRL_CARD_TX_CORES) as usize;
        let n_card_tx = if tc >= 1 && tc <= MAX_RAW_LANES { tc } else { n_card_rx };
        let host_cores = args.host_cores.clamp(1, MAX_RAW_LANES);
        let n_rx_lanes = n_card_rx.max(host_cores);
        let n_tx_lanes = host_cores.max(n_card_tx);
        if !matches!(n_rx_lanes, 1 | 2 | 4 | 8 | 16)
            || !matches!(n_tx_lanes, 1 | 2 | 4 | 8 | 16)
            || (n_rx_lanes % host_cores) != 0
            || (n_rx_lanes % n_card_rx) != 0
            || (n_tx_lanes % host_cores) != 0
            || (n_tx_lanes % n_card_tx) != 0
        {
            return Err(format!(
                "invalid decoupled topology: card_rx={n_card_rx} host={host_cores} card_tx={n_card_tx} -> rx_lanes={n_rx_lanes} bar4_lanes={n_tx_lanes}"
            )
            .into());
        }

        let run_gen = ((std::process::id() as u64) << 16) | (rdtsc_after_loads() & 0xffff) | 1;
        bar4_slot.write_u64(CTRL_RX_ZONE_IOVA, rx_zone.iova());
        bar4_slot.write_u64(CTRL_CREDIT_HYST, args.credit_hyst.max(1));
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

        if let Err(e) = lock_all_memory() {
            eprintln!("mrv284_host: lock_all_memory warning: {e}");
        }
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

        let opt_level = args.opt_level;
        let dst_ip_only = args.dst_ip_only;
        let pipe_emit = !args.no_pipe_emit;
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
                "MRV284_HOST READY opt={:?} cpu={} host_cores={} nb_backends={} dst_ip_only={} pipe_emit={} one_to_one={} bar4_stride={} n_rx_lanes={} n_tx_lanes={} numa={} pmu={}",
                opt_level,
                cpu,
                host_cores,
                args.nb_backends,
                dst_ip_only,
                pipe_emit,
                one_to_one,
                bar4_stride_eff,
                n_rx_lanes,
                n_tx_lanes,
                numa_str,
                host_pmu.is_some()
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
                    let t_warm = Instant::now();
                    let mut s_warm = worker_cpu as u64;
                    while t_warm.elapsed() < Duration::from_millis(1200) {
                        s_warm = spin_ramp_step(s_warm);
                    }
                    std::hint::black_box(s_warm);
                }

                let rx_zone_ptr = rx_zone_usize as *mut u8;
                let bar_base = bar4_base_usize as *mut u8;
                let mut base_tbl = MaglevFlowTable::new();
                let mut fast_tbl = FastFlowTable::new();
                let use_fast_tbl = matches!(opt_level, OptLevel::H2 | OptLevel::H3 | OptLevel::H3s);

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
                let mut bar_pos = [1u64; MAX_RAW_LANES];
                let mut bar_consumed = [0u64; MAX_RAW_LANES];
                let card_credit_cap = if args.credit_lines > 0 {
                    (args.credit_lines / (n_tx_lanes as u64)).max(4)
                } else {
                    0
                };

                let bar_subring_bytes = BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1);
                let bar_subring_shift = bar_subring_bytes.trailing_zeros();
                let bar_ring_slots = bar_subring_bytes / bar4_stride_eff;
                let bar_ring_mask = bar_ring_slots - 1;
                let tx_w_cnt = (tx_end - tx_start).max(1);
                let tx_w_mask = tx_w_cnt - 1;
                let worker_one_to_one = one_to_one && (c_start == tx_start) && (c_end == tx_end);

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
                                base_tbl.reset_counters();
                                fast_tbl.reset_counters();
                                pmu_t0 = Instant::now();
                                flt_base = PageFaults::snapshot().unwrap_or_default();
                            } else if cmd == 4 {
                                base_tbl.reset_all();
                                fast_tbl.reset_all();
                            } else {
                                stats.dt_s = now.saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
                                if use_fast_tbl {
                                    stats.flow_hits = fast_tbl.hits;
                                    stats.flow_misses = fast_tbl.misses;
                                    stats.flow_evictions = fast_tbl.evictions;
                                } else {
                                    stats.flow_hits = base_tbl.hits;
                                    stats.flow_misses = base_tbl.misses;
                                    stats.flow_evictions = base_tbl.evictions;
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
                                        agg.pmu_json = format_host_pmu(s0, &s1, wall_s, agg.tx_rpcs);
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

                    match (opt_level, dst_ip_only, worker_one_to_one, pipe_emit) {
                        (OptLevel::H0, false, _, _) => sweep_h0::<false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_bytes, bar_ring_mask, card_credit_cap, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut bar_consumed,
                            &mut base_tbl, &maglev_shared.raw, &mut stats,
                        ),
                        (OptLevel::H0, true, _, _) => sweep_h0::<true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_bytes, bar_ring_mask, card_credit_cap, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut bar_consumed,
                            &mut base_tbl, &maglev_shared.raw, &mut stats,
                        ),
                        (OptLevel::H1, false, _, _) => sweep_h1::<false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_bytes, bar_ring_mask, card_credit_cap, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut bar_consumed,
                            &mut base_tbl, &maglev_shared.raw, &mut stats,
                        ),
                        (OptLevel::H1, true, _, _) => sweep_h1::<true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_bytes, bar_ring_mask, card_credit_cap, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut bar_consumed,
                            &mut base_tbl, &maglev_shared.raw, &mut stats,
                        ),
                        (OptLevel::H2, false, true, _) => sweep_h2::<false, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H2, false, false, _) => sweep_h2::<false, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H2, true, true, _) => sweep_h2::<true, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H2, true, false, _) => sweep_h2::<true, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, false, true, true) => sweep_h3::<false, true, true, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, false, false, true) => sweep_h3::<false, false, true, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, true, true, true) => sweep_h3::<true, true, true, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, true, false, true) => sweep_h3::<true, false, true, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, false, true, false) => sweep_h3::<false, true, false, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, false, false, false) => sweep_h3::<false, false, false, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, true, true, false) => sweep_h3::<true, true, false, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3, true, false, false) => sweep_h3::<true, false, false, false>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, false, true, true) => sweep_h3::<false, true, true, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, false, false, true) => sweep_h3::<false, false, true, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, true, true, true) => sweep_h3::<true, true, true, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, true, false, true) => sweep_h3::<true, false, true, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, false, true, false) => sweep_h3::<false, true, false, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, false, false, false) => sweep_h3::<false, false, false, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, true, true, false) => sweep_h3::<true, true, false, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
                        (OptLevel::H3s, true, false, false) => sweep_h3::<true, false, false, true>(
                            rx_zone_ptr, bar_base, c_start, c_end, tx_start, tx_w_mask,
                            bar_subring_shift, bar_ring_mask, tsc_hz,
                            &mut rx_seq, &mut bar_pos, &mut fast_tbl, &maglev_shared, &mut stats,
                        ),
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
            println!("MRV284_HOST_DONE {}", stats.to_json(tsc_hz, &numa_str));
            Ok(())
        })?;

        Ok(())
    }
}
