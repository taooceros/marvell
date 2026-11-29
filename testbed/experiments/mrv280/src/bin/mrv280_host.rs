//! MRV-280 Host-Side Faithful Ensō §7.3.1 Stateful Maglev L4 Load Balancer on `saturn`.
//!
//! Runs the EXACT SAME `MaglevShared` (`M = 65,537`, 1000 backends, Eisenbud NSDI '16 LUT) +
//! per-core `MaglevFlowTable` (`1024`-entry 4-way FIFO-evict connection cache, `8 KiB` L1d) +
//! real L2 `dst_mac` / L3 `dst_ip` / RFC 1624 incremental IPv4 checksum rewrite over:
//!   - `--mode direct --zc-mode sg2-u8`: `DirectPush` zero-writeback `1 x 64 B` `MOVDIR64B` -> BAR4
//!     (`52 B` rewritten inner packet + `4 B` `pclmulqdq` RoCEv2 ICRC + `8 B` `w_tail`, ZERO `SFENCE`)
//!   - `--mode direct --zc-mode off`:    `DirectPush` `1 x 64 B` tear-proof `MOVDIR64B` cell
//!     (`nc_mrv272` / `wb_lmt` baselines)
//!   - `--mode sdp`:                     Fair async `octeon_ep` DPDK VF (`rx_poll_mem=1,
//!     rx_poll_tail_off=104, ism_enable=1, allow_small_oq=1`, in-place zero-copy rewrite)
//!
//! Embeds 100% non-multiplexed Core + Socket-1 CHA/IIO/IMC PMU (`HostPmu`) snapshotted
//! cleanly across each `RESET` .. `STATS` measurement window.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv280_host runs on the x86_64 host");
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
    use dpdk::{Burst, Eal, Mempool, Memzone, Port, rdtsc, rdtsc_after_loads};
    use mrv195::{
        BAR4_CELL_STRIDE_DEFAULT, BAR4_TOTAL_RING_BYTES, CTRL_BAR4_STRIDE, CTRL_CARD_ACK_GEN,
        CTRL_CARD_CORES, CTRL_CARD_TX_CORES, CTRL_CREDIT_HYST, CTRL_HOST_READY_GEN,
        CTRL_RX_ZONE_IOVA, MAX_CARD_LANES, MAX_DRAIN, RX_ZONE_BYTES, RoceTemplate, RpcCell,
        SDP_HDR_LEN, SDP_MBUF_BUF_SIZE, SDP_MTU, SDP_UDP_DST_PORT, credit_line_offset,
    };
    use mrv279::zc::{
        Aligned64, CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, CTRL_ZC_LINES, CTRL_ZC_MODE,
        MAX_SYNC_PEERS, PEER_TABLE_OFF, ZC_MODE_OFF, ZC_MODE_SG2_U8, icrc_fast, pack_zc_tail,
        peek_peer_sync_gen, phase_bit_for_seq_slots, poll_peer_sync,
    };
    use mrv279::{MAX_DECOUPLED_LANES, bar4_cell_offset_decoupled, rx_ring_offset_decoupled};
    use mrv280::{
        MAGLEV_DEFAULT_BACKENDS, MAGLEV_HOST_CTRL_PORT, MAGLEV_PKT_BYTES, MAGLEV_ROCE_TX_LEN,
        MAGLEV_SDP_PAYLOAD_BYTES, MaglevFlowTable, MaglevShared, RxCellPoll, pack_maglev_bar4_cell,
        poll_maglev_rx_cell, unpack_maglev_meta,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt::{PageFaults, lock_all_memory};
    use testbed::swap_macs;

    const CTRL_CPU: usize = 56;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Sdp,
        Direct,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum ZcMode {
        Off,
        Sg2U8,
    }

    impl ZcMode {
        fn as_u64(self) -> u64 {
            match self {
                ZcMode::Off => ZC_MODE_OFF,
                ZcMode::Sg2U8 => ZC_MODE_SG2_U8,
            }
        }
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,
        #[arg(long, default_value = "10.10.0.2:7526")]
        card: String,
        #[arg(long, default_value = "127.0.0.1:7551")]
        ctrl: String,
        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar4: String,
        #[arg(long, default_value_t = 1)]
        host_cores: usize,
        #[arg(long, default_value_t = MAGLEV_DEFAULT_BACKENDS)]
        nb_backends: usize,
        #[arg(long, value_enum, default_value_t = ZcMode::Sg2U8)]
        zc_mode: ZcMode,
        /// Disable batch-end `MOVDIR64B` deferral (single-variable ablation).
        #[arg(long)]
        no_batch_mmio: bool,
        #[arg(long, default_value_t = 1)]
        sdp_queues: u16,
        #[arg(long, default_value_t = 1024)]
        sdp_rx_desc: u16,
        #[arg(long, default_value_t = 2048)]
        sdp_tx_desc: u16,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        sdp_compact_pool: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        sdp_zero_copy: bool,
        #[arg(long, default_value_t = 0)]
        credit_lines: u64,
        #[arg(long, default_value_t = 8)]
        credit_hyst: u64,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pmu: bool,
    }

    #[derive(Clone, Copy)]
    struct HostRocePeer {
        peer_gen: u64,
        tpl_52: RoceTemplate,
    }

    #[inline(always)]
    fn ensure_host_peer<'a>(
        rx_zone_ptr: *const u8,
        peers: &'a mut [Option<HostRocePeer>; MAX_SYNC_PEERS],
        tid: usize,
    ) -> Option<&'a HostRocePeer> {
        let idx = tid & (MAX_SYNC_PEERS - 1);
        let g = unsafe { peek_peer_sync_gen(rx_zone_ptr, idx) };
        let need = match &peers[idx] {
            Some(p) => g == 0 || g != p.peer_gen,
            None => true,
        };
        if need {
            let t0 = rdtsc();
            loop {
                if let Some(info) = unsafe { poll_peer_sync(rx_zone_ptr, idx) } {
                    let tpl_52 = RoceTemplate::new(
                        info.card_mac,
                        info.cli_mac,
                        info.card_ip,
                        info.cli_ip,
                        info.cli_qpn,
                        MAGLEV_PKT_BYTES,
                    );
                    peers[idx] = Some(HostRocePeer {
                        peer_gen: info.peer_gen,
                        tpl_52,
                    });
                    break;
                }
                if rdtsc().wrapping_sub(t0) > 200_000_000 {
                    return None;
                }
                std::hint::spin_loop();
            }
        }
        peers[idx].as_ref()
    }

    // -------------------------------------------------------------------------
    // 100% Non-Multiplexed Host Core + Socket-1 CHA/IIO/IMC PMU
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
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const PERF_COUNT_HW_REF_CPU_CYCLES: u64 = 9;
    const PERF_COUNT_SW_PAGE_FAULTS: u64 = 2;
    const CORE_LLC_LOADS: u64 = 0x00002;
    const CORE_LLC_LOAD_MISSES: u64 = 0x10002;
    const CORE_DTLB_LOAD_MISSES: u64 = 0x10003;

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

        format!(
            "{{\"cpu\":{},\"cycles\":{},\"ref_cycles\":{},\"instructions\":{},\"ghz\":{:.4},\"ipc\":{:.4},\
             \"cycles_per_req\":{:.1},\"instr_per_req\":{:.1},\
             \"page_faults\":{},\"llc_loads\":{},\"llc_load_misses\":{},\"dtlb_load_misses\":{},\
             \"cha_ia_wcilf\":{},\"cha_io_hit_itom\":{},\"cha_io_miss_itom\":{},\"ddio_hit_pct\":{:.3},\
             \"mesh_ghz\":{:.4},\"iio1_cpu_wr\":{},\"iio1_inb_wr\":{},\"iio1_inb_rd\":{},\
             \"imc_cas_rd\":{},\"imc_cas_wr\":{},\"imc_total_bytes\":{},\"imc_gbps\":{:.4},\"imc_bytes_per_req\":{:.2},\
             \"min_running_pct\":{:.2}}}",
            s1.cpu, cyc, ref_cyc, ins, ghz, ipc, cyc_per_req, ins_per_req, pf, llc_l, llc_m, dtlb_m,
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
            format!(
                "{{\"dt_s\":{:.6},\"rx_rpcs\":{},\"tx_rpcs\":{},\"rpcs_mps\":{:.6},\
                 \"flow_hits\":{},\"flow_misses\":{},\"flow_evictions\":{},\
                 \"flow_hit_pct\":{:.3},\"flow_miss_pct\":{:.3},\
                 \"bad\":{},\"torn\":{},\"wc_split_retries\":{},\"tx_drops\":{},\
                 \"bar4_lines\":{},\"credit_waits\":{},\"empty_polls\":{},\"busy_polls\":{},\
                 \"busy_ns_per_req\":{:.1},\"page_faults\":{},\"minor_pf\":{},\"major_pf\":{},\
                 \"numa\":\"{}\",\"pmu\":{}}}",
                self.dt_s, self.rx_rpcs, self.tx_rpcs, rpcs_mps,
                self.flow_hits, self.flow_misses, self.flow_evictions,
                hit_pct, miss_pct,
                self.bad, self.torn, self.wc_split_retries, self.tx_drops,
                self.bar4_lines_written, self.credit_waits, self.empty_polls, self.busy_polls,
                busy_ns_per_req, self.page_faults, self.minor_pf, self.major_pf,
                numa, self.pmu_json
            )
        }
    }

    struct Coord {
        quit: AtomicBool,
        cmd_word: AtomicU64, // (gen << 4) | cmd: 1=RESET(counters), 2=STATS, 3=QUIT, 4=RESET_PEERS+TABLE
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
        if args.mode == Mode::Direct && !has_movdir64b() {
            return Err("CPU lacks MOVDIR64B".into());
        }

        let (eal, _) = Eal::init(eal_args)?;
        let tsc_hz = eal.tsc_hz() as f64;
        let cpu = unsafe { libc::sched_getcpu() };
        let socket = Port::socket_of(&eal, 0);

        let shared_maglev = Arc::new(MaglevShared::new(args.nb_backends));

        let n_sdp_q = if args.mode == Mode::Sdp { args.sdp_queues.max(1) } else { 1 };
        let rx_desc = if args.mode == Mode::Sdp { args.sdp_rx_desc } else { 2048 };
        let tx_desc = if args.mode == Mode::Sdp { args.sdp_tx_desc } else { 2048 };
        let rx_pool_sz: u32 = if args.mode == Mode::Sdp && args.sdp_compact_pool {
            ((n_sdp_q as u32) * (rx_desc as u32) + 1023).max(2047)
        } else {
            8192
        };
        let rx_pool = Mempool::new_with_buf_size(&eal, "m280_sdp_rx", rx_pool_sz, SDP_MBUF_BUF_SIZE, socket)?;
        let tx_mbuf_pool = if args.mode == Mode::Sdp && !args.sdp_zero_copy {
            Some(Mempool::new_with_buf_size(&eal, "m280_sdp_tx", 2047, SDP_MBUF_BUF_SIZE, socket)?)
        } else {
            None
        };
        let mut port = Port::start_with_opts_rss(&eal, 0, &rx_pool, n_sdp_q, rx_desc, tx_desc, Some(SDP_MTU), false)?;
        let _ = port.promiscuous();
        let (_eth_stats, mut all_qps) = port.split_queues();

        let _lease_guard = if args.mode == Mode::Direct {
            Some(Lease::acquire(&args.card)?)
        } else {
            None
        };
        let bar4_slot = if let Some(l) = _lease_guard.as_ref() {
            Some(l.map_slot(&args.bar4)?)
        } else {
            None
        };

        let zc_lines_eff: usize = 1;
        let bar4_stride_eff: usize = BAR4_CELL_STRIDE_DEFAULT; // 128 B (1 CN106 TAD cache line / slot)
        let mut n_rx_lanes: usize = n_sdp_q as usize;
        let mut n_tx_lanes: usize = n_sdp_q as usize;
        let mut host_cores: usize = args.host_cores.clamp(1, (n_sdp_q as usize).max(1));

        let rx_zone = if args.mode == Mode::Direct {
            let rz = Memzone::reserve_contiguous(&eal, "m280_rx_zone", RX_ZONE_BYTES, socket, 8 * 1024 * 1024)?;
            unsafe { std::ptr::write_bytes(rz.as_ptr(), 0, RX_ZONE_BYTES) };
            let slot = bar4_slot.as_ref().unwrap();
            let cc = slot.read_u64(CTRL_CARD_CORES) as usize;
            let n_card_rx = if cc >= 1 && cc <= MAX_CARD_LANES { cc } else { 1 };
            let tc = slot.read_u64(CTRL_CARD_TX_CORES) as usize;
            let n_card_tx = if tc >= 1 && tc <= MAX_CARD_LANES { tc } else { n_card_rx };
            host_cores = args.host_cores.clamp(1, MAX_DECOUPLED_LANES);
            n_rx_lanes = n_card_rx.max(host_cores);
            n_tx_lanes = host_cores.max(n_card_tx);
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
            slot.write_u64(CTRL_RX_ZONE_IOVA, rz.iova());
            slot.write_u64(CTRL_CREDIT_HYST, args.credit_hyst.max(1));
            slot.write_u64(CTRL_BAR4_STRIDE, bar4_stride_eff as u64);
            slot.write_u64(CTRL_ZC_MODE, args.zc_mode.as_u64());
            slot.write_u64(CTRL_ZC_LINES, zc_lines_eff as u64);
            slot.write_u64(CTRL_HOST_RX_LANES, n_rx_lanes as u64);
            slot.write_u64(CTRL_HOST_BAR4_LANES, n_tx_lanes as u64);
            sfence();
            slot.write_u64(CTRL_HOST_READY_GEN, run_gen);
            sfence();
            let t0 = Instant::now();
            loop {
                if slot.lease().check().is_err() {
                    return Err("BAR4 lease lost during handshake".into());
                }
                if slot.read_u64(CTRL_CARD_ACK_GEN) == run_gen {
                    break;
                }
                if t0.elapsed() > Duration::from_secs(5) {
                    return Err("timeout waiting for card CTRL_CARD_ACK_GEN".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Some(rz)
        } else {
            None
        };

        let rx_zone_ptr: *mut u8 = rx_zone.as_ref().map_or(std::ptr::null_mut(), |rz| rz.as_ptr());
        let host_pmu = if args.pmu { Some(HostPmu::open(cpu)?) } else { None };
        let numa_str = read_numa_maps_huge();

        if let Err(e) = lock_all_memory() {
            eprintln!("mrv280_host: lock_all_memory warning: {e}");
        }
        prefault_stack();
        let coord = Arc::new(Coord::new());
        {
            let c = Arc::clone(&coord);
            ctrlc::set_handler(move || c.quit.store(true, Ordering::Relaxed))?;
        }

        let ctrl_addr = if args.ctrl.is_empty() {
            format!("127.0.0.1:{MAGLEV_HOST_CTRL_PORT}")
        } else {
            args.ctrl.clone()
        };
        let listener = TcpListener::bind(&ctrl_addr)?;
        listener.set_nonblocking(true)?;

        let batch_mmio = !args.no_batch_mmio;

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

            // Pre-warm PMU + JSON formatting before READY so first STATS incurs 0 page faults.
            if let Some(p) = host_pmu.as_ref() {
                let s0 = p.snapshot();
                let s1 = p.snapshot();
                let mut warm = HostStats::default();
                warm.pmu_json = format_host_pmu(&s0, &s1, 0.001, 1);
                std::hint::black_box(warm.to_json(tsc_hz, &numa_str));
            }
            println!(
                "MRV280_HOST READY mode={:?} cpu={} host_cores={} nb_backends={} zc_mode={:?} batch_mmio={} bar4_stride={} n_rx_lanes={} n_tx_lanes={} sdp_queues={} sdp_rx_desc={} numa={} pmu={}",
                args.mode,
                cpu,
                host_cores,
                args.nb_backends,
                args.zc_mode,
                batch_mmio,
                bar4_stride_eff,
                n_rx_lanes,
                n_tx_lanes,
                n_sdp_q,
                rx_desc,
                numa_str,
                host_pmu.is_some()
            );
            let _ = std::io::stdout().flush();

            let bar4_base_usize = bar4_slot.as_ref().map_or(0usize, |s| s.as_ptr() as usize);
            let rx_zone_usize = rx_zone_ptr as usize;
            let lease_ref = _lease_guard.as_ref();
            let tx_pool_opt = tx_mbuf_pool.as_ref();

            let mut qps_per_worker: Vec<Vec<dpdk::QueuePair<'_, '_>>> =
                (0..host_cores).map(|_| Vec::new()).collect();
            for (qi, qp) in all_qps.drain(..).enumerate() {
                qps_per_worker[qi % host_cores].push(qp);
            }

            let run_worker = |worker_idx: usize,
                              worker_cpu: usize,
                              c_start: usize,
                              c_end: usize,
                              tx_start: usize,
                              tx_end: usize,
                              mut my_qps: Vec<_>,
                              maglev_shared: Arc<MaglevShared>|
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
                let mut flow_tbl = MaglevFlowTable::new();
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

                let mut rx_burst = Burst::<MAX_DRAIN>::new();
                let mut tx_burst = Burst::<MAX_DRAIN>::new();

                let mut rx_seq = [1u64; MAX_DECOUPLED_LANES];
                let mut bar_pos = [1u64; MAX_DECOUPLED_LANES];
                let mut bar_consumed = [0u64; MAX_DECOUPLED_LANES];
                let mut rr_core: usize = c_start;
                let mut tx_rr: usize = tx_start;
                let card_credit_cap = if args.credit_lines > 0 {
                    (args.credit_lines / (n_tx_lanes as u64)).max(4)
                } else {
                    0
                };

                let mut host_peers: [Option<HostRocePeer>; MAX_SYNC_PEERS] = [None; MAX_SYNC_PEERS];
                let mut pending_lines = [Aligned64::default(); MAX_DRAIN];
                let mut pending_dst: [*mut u8; MAX_DRAIN] = [std::ptr::null_mut(); MAX_DRAIN];
                let zc_ring_slots = (BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1)) / bar4_stride_eff;

                let mut iter: u64 = 0;
                while !coord.quit.load(Ordering::Relaxed) {
                    iter = iter.wrapping_add(1);
                    if (iter & 0x3ff) == 0 {
                        if worker_idx == 0 {
                            if let Some(l) = lease_ref {
                                if l.check().is_err() {
                                    coord.quit.store(true, Ordering::Release);
                                    break;
                                }
                            }
                        }
                        let word = coord.cmd_word.load(Ordering::Acquire);
                        let g = word >> 4;
                        if g > handled_gen {
                            let cmd = word & 0xf;
                            let now = rdtsc_after_loads();
                            if cmd == 1 {
                                // RESET: zero counters, keep warmed connection table for Cached steady-state!
                                stats.reset(now);
                                flow_tbl.reset_counters();
                                pmu_t0 = Instant::now();
                                flt_base = PageFaults::snapshot().unwrap_or_default();
                            } else if cmd == 4 {
                                // RESET_PEERS / RESET_TABLE: clear peer cache AND connection table between runs!
                                host_peers = [None; MAX_SYNC_PEERS];
                                flow_tbl.reset_all();
                            } else {
                                stats.dt_s = now.saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
                                stats.flow_hits = flow_tbl.hits;
                                stats.flow_misses = flow_tbl.misses;
                                stats.flow_evictions = flow_tbl.evictions;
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
                                } else if cmd == 4 {
                                    if !rx_zone_ptr.is_null() {
                                        unsafe {
                                            std::ptr::write_bytes(
                                                rx_zone_ptr.add(PEER_TABLE_OFF),
                                                0,
                                                MAX_SYNC_PEERS * 64,
                                            );
                                        }
                                    }
                                } else {
                                    let wall_s = pmu_t0.elapsed().as_secs_f64();
                                    let mut merged = stats.clone();
                                    {
                                        let mut ws = coord.worker_snaps.lock().unwrap();
                                        for w in ws.drain(..) {
                                            merged.add_from(&w);
                                        }
                                    }
                                    merged.pmu_json = match (host_pmu.as_ref(), pmu_s0.as_ref()) {
                                        (Some(p), Some(s0)) => {
                                            let s1 = p.snapshot();
                                            format_host_pmu(s0, &s1, wall_s, merged.tx_rpcs)
                                        }
                                        _ => "null".to_string(),
                                    };
                                    *coord.snap.lock().unwrap() = merged;
                                }
                                coord.worker_done.store(0, Ordering::Release);
                                coord.done_gen.store(g, Ordering::Release);
                            }
                            if cmd == 3 {
                                break;
                            }
                        }
                    }

                    match args.mode {
                        Mode::Sdp => {
                            let mut got_any = false;
                            for qp in my_qps.iter_mut() {
                                let t_busy0 = rdtsc();
                                let n = dpdk::QueuePair::rx(qp, &mut rx_burst);
                                if n == 0 {
                                    continue;
                                }
                                got_any = true;
                                rx_burst.drain_into(|mut pkt| {
                                    let flen = pkt.data().len();
                                    if flen < SDP_HDR_LEN + MAGLEV_SDP_PAYLOAD_BYTES {
                                        return;
                                    }
                                    {
                                        let d = pkt.data();
                                        if d[12] != 0x08 || d[13] != 0x00 || d[23] != 17 {
                                            return;
                                        }
                                        if u16::from_be_bytes([d[36], d[37]]) != SDP_UDP_DST_PORT {
                                            return;
                                        }
                                    }
                                    let pay = &pkt.data()[SDP_HDR_LEN..SDP_HDR_LEN + MAGLEV_SDP_PAYLOAD_BYTES];
                                    let inner_meta = u64::from_le_bytes(pay[42..50].try_into().unwrap());
                                    let tail_meta = u64::from_le_bytes(pay[56..64].try_into().unwrap());
                                    if inner_meta == 0 || inner_meta != tail_meta {
                                        stats.torn += 1;
                                        return;
                                    }
                                    let (rpc_seq, _op) = unpack_maglev_meta(inner_meta);
                                    if rpc_seq == 0 {
                                        stats.bad += 1;
                                        return;
                                    }
                                    stats.rx_rpcs += 1;

                                    let out_pkt = if args.sdp_zero_copy {
                                        let data = pkt.data_mut();
                                        swap_macs(data);
                                        let inner: &mut [u8; MAGLEV_PKT_BYTES] =
                                            (&mut data[SDP_HDR_LEN..SDP_HDR_LEN + MAGLEV_PKT_BYTES])
                                                .try_into()
                                                .unwrap();
                                        flow_tbl.process_pkt(&maglev_shared, inner);
                                        pkt
                                    } else if let Some(pool) = tx_pool_opt {
                                        let Some(mut m) = pool.alloc() else {
                                            stats.tx_drops += 1;
                                            return;
                                        };
                                        let target_flen = SDP_HDR_LEN + MAGLEV_SDP_PAYLOAD_BYTES;
                                        let Some(dst) = m.append(target_flen as u16) else {
                                            stats.tx_drops += 1;
                                            return;
                                        };
                                        let src = pkt.data();
                                        dst[0..6].copy_from_slice(&src[6..12]);
                                        dst[6..12].copy_from_slice(&src[0..6]);
                                        dst[12..target_flen].copy_from_slice(&src[12..target_flen]);
                                        let inner: &mut [u8; MAGLEV_PKT_BYTES] =
                                            (&mut dst[SDP_HDR_LEN..SDP_HDR_LEN + MAGLEV_PKT_BYTES])
                                                .try_into()
                                                .unwrap();
                                        flow_tbl.process_pkt(&maglev_shared, inner);
                                        m
                                    } else {
                                        stats.tx_drops += 1;
                                        return;
                                    };

                                    if let Err(p_back) = tx_burst.push(out_pkt) {
                                        while !tx_burst.is_empty() {
                                            let _ = qp.tx(&mut tx_burst);
                                        }
                                        let _ = tx_burst.push(p_back);
                                    }
                                    stats.tx_rpcs += 1;
                                });
                                while !tx_burst.is_empty() {
                                    if qp.tx(&mut tx_burst) == 0 {
                                        std::hint::spin_loop();
                                    }
                                }
                                stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
                            }
                            if !got_any {
                                stats.empty_polls += 1;
                            } else {
                                stats.busy_polls += 1;
                            }
                        }

                        Mode::Direct => {
                            let bar_base = bar4_base_usize as *mut u8;
                            let mut got = 0usize;
                            let mut n_pending = 0usize;
                            let mut blocked_credit = false;
                            let t_busy0 = rdtsc();

                            for _ in 0..MAX_DRAIN {
                                let mut found_any = false;
                                let mut off_c = rr_core;
                                for _ in c_start..c_end {
                                    let c = off_c;
                                    let rseq = rx_seq[c];
                                    let rx_ptr = unsafe {
                                        rx_zone_ptr.add(rx_ring_offset_decoupled(c, rseq, n_rx_lanes))
                                    };
                                    let mut pkt = match unsafe { poll_maglev_rx_cell(rx_ptr, rseq) } {
                                        RxCellPoll::Empty => {
                                            off_c += 1;
                                            if off_c == c_end {
                                                off_c = c_start;
                                            }
                                            continue;
                                        }
                                        RxCellPoll::Torn => {
                                            stats.wc_split_retries += 1;
                                            let t_wait = rdtsc();
                                            let wait_limit = (tsc_hz / 1_000.0) as u64;
                                            let mut resolved = None;
                                            loop {
                                                match unsafe { poll_maglev_rx_cell(rx_ptr, rseq) } {
                                                    RxCellPoll::Ready(p) => {
                                                        resolved = Some(p);
                                                        break;
                                                    }
                                                    _ => {
                                                        if rdtsc().wrapping_sub(t_wait) > wait_limit {
                                                            break;
                                                        }
                                                        std::hint::spin_loop();
                                                    }
                                                }
                                            }
                                            match resolved {
                                                Some(p) => p,
                                                None => {
                                                    stats.torn += 1;
                                                    off_c += 1;
                                                    if off_c == c_end {
                                                        off_c = c_start;
                                                    }
                                                    continue;
                                                }
                                            }
                                        }
                                        RxCellPoll::Ready(p) => p,
                                    };

                                    let tx_c = if n_rx_lanes == n_tx_lanes { c } else { tx_rr };

                                    if card_credit_cap > 0 {
                                        let written = bar_pos[tx_c] - 1;
                                        if written.saturating_sub(bar_consumed[tx_c]) + 1 > card_credit_cap {
                                            let cptr = unsafe { rx_zone_ptr.add(credit_line_offset(tx_c)) };
                                            if let Some(v) = unsafe { RpcCell::poll_credit(cptr) } {
                                                if v > bar_consumed[tx_c] {
                                                    bar_consumed[tx_c] = v;
                                                }
                                            }
                                            if written.saturating_sub(bar_consumed[tx_c]) + 1 > card_credit_cap {
                                                blocked_credit = true;
                                                off_c += 1;
                                                if off_c == c_end {
                                                    off_c = c_start;
                                                }
                                                continue;
                                            }
                                        }
                                    }

                                    rx_seq[c] = rseq + 1;
                                    got += 1;
                                    found_any = true;
                                    rr_core = if c + 1 == c_end { c_start } else { c + 1 };
                                    if n_rx_lanes != n_tx_lanes {
                                        tx_rr = if tx_rr + 1 == tx_end { tx_start } else { tx_rr + 1 };
                                    }
                                    stats.rx_rpcs += 1;

                                    let meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
                                    let (rpc_seq, _op) = unpack_maglev_meta(meta);
                                    if rpc_seq == 0 {
                                        stats.bad += 1;
                                        break;
                                    }

                                    // Execute REAL stateful Maglev L4 LB: 5-tuple jhash -> 4-way cache -> M=65537 LUT
                                    // -> rewrite inner dst_mac + dst_ip + RFC 1624 incremental IPv4 checksum!
                                    flow_tbl.process_pkt(&maglev_shared, &mut pkt);

                                    let my_pos = bar_pos[tx_c];
                                    let slot_dst = unsafe {
                                        bar_base.add(bar4_cell_offset_decoupled(
                                            tx_c,
                                            my_pos,
                                            bar4_stride_eff,
                                            n_tx_lanes,
                                        ))
                                    };

                                    if args.zc_mode == ZcMode::Sg2U8 {
                                        let tid = ((rpc_seq >> 34) & 0xf) as usize;
                                        if let Some(peer) = ensure_host_peer(rx_zone_ptr, &mut host_peers, tid) {
                                            let icrc = icrc_fast(peer.tpl_52.crc_seed, &pkt);
                                            let phase = phase_bit_for_seq_slots(my_pos, zc_ring_slots);
                                            let w_tail = pack_zc_tail(
                                                phase,
                                                0,
                                                tid as u8,
                                                MAGLEV_ROCE_TX_LEN,
                                                1,
                                                rpc_seq,
                                                0,
                                            );
                                            let mut line = Aligned64::default();
                                            line.0[0..MAGLEV_PKT_BYTES].copy_from_slice(&pkt);
                                            line.0[52..56].copy_from_slice(&icrc.to_le_bytes());
                                            line.0[56..64].copy_from_slice(&w_tail.to_le_bytes());
                                            if batch_mmio {
                                                pending_lines[n_pending] = line;
                                                pending_dst[n_pending] = slot_dst;
                                                n_pending += 1;
                                            } else {
                                                unsafe { movdir64b(slot_dst, &line) };
                                            }
                                            bar_pos[tx_c] = my_pos + 1;
                                            stats.bar4_lines_written += 1;
                                            stats.tx_rpcs += 1;
                                        } else {
                                            stats.tx_drops += 1;
                                        }
                                    } else {
                                        // `nc_mrv272` / `wb_lmt`: 1 x 64 B tear-proof BAR4 cell
                                        let w = pack_maglev_bar4_cell(&pkt, my_pos);
                                        let mut line = Aligned64::default();
                                        for wi in 0..8 {
                                            line.0[wi * 8..(wi + 1) * 8].copy_from_slice(&w[wi].to_le_bytes());
                                        }
                                        if batch_mmio {
                                            pending_lines[n_pending] = line;
                                            pending_dst[n_pending] = slot_dst;
                                            n_pending += 1;
                                        } else {
                                            unsafe { movdir64b(slot_dst, &line) };
                                        }
                                        bar_pos[tx_c] = my_pos + 1;
                                        stats.bar4_lines_written += 1;
                                        stats.tx_rpcs += 1;
                                    }
                                    break;
                                }
                                if !found_any {
                                    break;
                                }
                            }

                            // Single 64 B atomic `MOVDIR64B` lines require ZERO `SFENCE`!
                            for pi in 0..n_pending {
                                unsafe { movdir64b(pending_dst[pi], &pending_lines[pi]) };
                            }

                            if got > 0 {
                                stats.busy_polls += 1;
                                stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
                            } else {
                                stats.empty_polls += 1;
                                if blocked_credit {
                                    stats.credit_waits += 1;
                                }
                            }
                        }
                    }
                }
                stats
            };

            let rx_per_worker = (n_rx_lanes / host_cores).max(1);
            let tx_per_worker = (n_tx_lanes / host_cores).max(1);
            let mut qps_iter = qps_per_worker.into_iter();
            let w0_qps = qps_iter.next().unwrap();
            let mut stats = std::thread::scope(|wscope| {
                let mut worker_handles = Vec::with_capacity(host_cores.saturating_sub(1));
                for (h, w_qps) in qps_iter.enumerate() {
                    let w = h + 1;
                    let w_cpu = (cpu as usize) + w;
                    let w_c_start = w * rx_per_worker;
                    let w_c_end = (w_c_start + rx_per_worker).min(n_rx_lanes);
                    let w_tx_start = w * tx_per_worker;
                    let w_tx_end = (w_tx_start + tx_per_worker).min(n_tx_lanes);
                    let sh = Arc::clone(&shared_maglev);
                    let rw = &run_worker;
                    worker_handles.push(wscope.spawn(move || {
                        rw(w, w_cpu, w_c_start, w_c_end, w_tx_start, w_tx_end, w_qps, sh)
                    }));
                }
                let st = run_worker(
                    0,
                    cpu as usize,
                    0,
                    rx_per_worker.min(n_rx_lanes),
                    0,
                    tx_per_worker.min(n_tx_lanes),
                    w0_qps,
                    Arc::clone(&shared_maglev),
                );
                for h in worker_handles {
                    let _ = h.join();
                }
                st
            });
            if args.mode == Mode::Direct {
                if let Ok(mut s) = std::net::TcpStream::connect_timeout(
                    &"10.10.0.2:7549".parse().unwrap(),
                    Duration::from_secs(2),
                ) {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = writeln!(s, "DETACH");
                    let _ = s.flush();
                    let mut resp = String::new();
                    let _ = BufReader::new(s).read_line(&mut resp);
                }
            }
            let now_end = rdtsc_after_loads();
            stats.dt_s = now_end.saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
            println!("MRV280_HOST_DONE {}", stats.to_json(tsc_hz, &numa_str));
            Ok(())
        })?;

        Ok(())
    }
}
