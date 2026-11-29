//! MRV-281 Host-Side Faithful Ensō §7.3.3 Unmodified Upstream MICA2 Server on `saturn`.
//!
//! Links 100% unmodified upstream `github.com/efficient/mica2` (commit `d54007c`, `git diff == 0`)
//! via `testbed/mica2-adapter/` (`libmrv281_mica2.a`), executing real:
//!   - `Partitions::process` 3-stage software prefetching pipeline (`stage_gap = 2`)
//!   - `LTable<BasicLossyLTableConfig>` (15-way 128 B buckets, 16-bit tag filter, approx-LRU)
//!   - `CircularLog` double-mapped virtual wrap-around item pool (`2 MiB MFD_HUGETLB`)
//!   - Strict EREW per-core partitioning (`concurrent_read = false, concurrent_write = false`)
//!   - `CityHash64` key hashing over `1,048,576` (`1 M`) keys (`tiny 8B+8B` / `small 16B+64B`)
//!
//! Identical MICA2 batch execution across ALL transport policies:
//!   - `--mode direct --zc-mode sg2-u8`: zero-writeback `SG2` (`tiny`: 1x64B, 0 SFENCE;
//!     `small`: GET 2x64B same-128B-TAD-line + batch SFENCE, SET 1x64B, 0 NC strb)
//!   - `--mode direct --zc-mode sg2`:    `small` GET with 1-bit toggle + 1x NC strb ablation
//!   - `--mode direct --zc-mode off`:    tear-proof SplitMix BAR4 cell stream (`nc_mrv272`/`wb_lmt`)
//!   - `--mode sdp`:                     fair async `octeon_ep` DPDK VF (`rx_poll_mem=1`,
//!     in-place zero-copy `mbuf`, batched into identical `mrv281_mica2_process_batch`)

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv281_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::ffi::c_void;
    use std::fs;
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::mem::size_of;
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
        FLAG_NEEDS_STRB, MAX_SYNC_PEERS, PEER_TABLE_OFF, ZC_MODE_OFF, ZC_MODE_SG2, ZC_MODE_SG2_U8,
        apply_line_toggles, icrc_fast, pack_zc_tail, peek_peer_sync_gen, phase_bit_for_seq_slots,
        poll_peer_sync,
    };
    use mrv279::{MAX_DECOUPLED_LANES, bar4_cell_offset_decoupled};
    use mrv281::ffi::{
        Mica2BatchStats, Mica2Req, mrv281_mica2_bind_thread, mrv281_mica2_create,
        mrv281_mica2_destroy, mrv281_mica2_mem_bytes, mrv281_mica2_populate_one,
        mrv281_mica2_process_batch, mrv281_mica2_used_hugetlb, mrv281_mica2_verify_one,
    };
    use mrv281::{
        MICA_HOST_CTRL_PORT, MICA_KEYS_PER_PART, MICA_OP_GET, MICA_OP_SET, MICA_PARTITIONS,
        MICA_RES_SUCCESS, MICA_TOTAL_ITEM_CAP, MICA_TX_LEN_SET_REP, MICA_TX_LEN_SMALL_GET_REP,
        MICA_TX_LEN_TINY_GET_REP, MICA_WIRE_HDR_BYTES, MicaProfile, OP_NET, RxSlotPoll,
        generate_partition_keys, make_key_bytes, make_val_bytes, pack_mica_bar4_cells,
        pack_mica_meta, pack_seq_meta, poll_mica_rx_slot, rx_ring_offset_m281, unpack_mica_meta,
        unpack_seq_meta,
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
        Sg2,
    }

    impl ZcMode {
        fn as_u64(self) -> u64 {
            match self {
                ZcMode::Off => ZC_MODE_OFF,
                ZcMode::Sg2 => ZC_MODE_SG2,
                ZcMode::Sg2U8 => ZC_MODE_SG2_U8,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum ProfileArg {
        Tiny,
        Small,
    }

    impl From<ProfileArg> for MicaProfile {
        fn from(p: ProfileArg) -> Self {
            match p {
                ProfileArg::Tiny => MicaProfile::Tiny,
                ProfileArg::Small => MicaProfile::Small,
            }
        }
    }

    #[derive(Parser)]
    #[command(about = "MRV-281 host unmodified upstream MICA2 server (DirectPush vs SDP)")]
    struct Args {
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,

        #[arg(long, value_enum, default_value_t = ProfileArg::Tiny)]
        profile: ProfileArg,

        #[arg(long, default_value = "10.10.0.2:7526")]
        card: String,

        #[arg(long, default_value = "127.0.0.1:7553")]
        ctrl: String,

        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar4: String,

        #[arg(long, default_value_t = 1)]
        host_cores: usize,

        #[arg(long, default_value_t = 2)]
        stage_gap: u8,

        #[arg(long, value_enum, default_value_t = ZcMode::Sg2U8)]
        zc_mode: ZcMode,

        /// Disable batch-end `MOVDIR64B` deferral (single-variable ablation).
        #[arg(long)]
        no_batch_mmio: bool,

        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        hugetlb: bool,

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
        tpl_24: RoceTemplate,
        tpl_32: RoceTemplate,
        tpl_88: RoceTemplate,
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
                    let tpl_24 = RoceTemplate::new(
                        info.card_mac, info.cli_mac, info.card_ip, info.cli_ip, info.cli_qpn, 24,
                    );
                    let tpl_32 = RoceTemplate::new(
                        info.card_mac, info.cli_mac, info.card_ip, info.cli_ip, info.cli_qpn, 32,
                    );
                    let tpl_88 = RoceTemplate::new(
                        info.card_mac, info.cli_mac, info.card_ip, info.cli_ip, info.cli_qpn, 88,
                    );
                    peers[idx] = Some(HostRocePeer {
                        peer_gen: info.peer_gen,
                        tpl_24,
                        tpl_32,
                        tpl_88,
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

    /// Thread-safe raw handle to unmodified upstream MICA2 `Partitions` (each core accesses
    /// ONLY its strictly exclusive EREW partitions during hot loops and `RESET_TABLE`).
    struct Mica2Handle(*mut c_void);
    unsafe impl Send for Mica2Handle {}
    unsafe impl Sync for Mica2Handle {}
    impl Drop for Mica2Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { mrv281_mica2_destroy(self.0) };
                self.0 = std::ptr::null_mut();
            }
        }
    }

    // =========================================================================
    // Embedded 100% Non-Multiplexed Host Core + Socket-1 Uncore PMU (MRV-280)
    // =========================================================================

    const PERF_TYPE_HARDWARE: u32 = 0;
    const PERF_TYPE_SOFTWARE: u32 = 1;
    const PERF_TYPE_HW_CACHE: u32 = 3;
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const PERF_COUNT_HW_REF_CPU_CYCLES: u64 = 9;
    const PERF_COUNT_SW_PAGE_FAULTS: u64 = 2;
    const CORE_LLC_LOADS: u64 = 2;
    const CORE_LLC_LOAD_MISSES: u64 = 2 | (1 << 16);
    const CORE_DTLB_LOAD_MISSES: u64 = 3 | (1 << 16);

    const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
    const PERF_ATTR_FLAG_DISABLED: u64 = 1 << 0;
    const PERF_EVENT_IOC_ENABLE: libc::c_ulong = 0x2400;
    const PERF_EVENT_IOC_DISABLE: libc::c_ulong = 0x2401;

    const SOCKET1_UNCORE_CPU: i32 = 32;
    const REF_HZ: f64 = 2.2e9;

    const CHA_TOR_INSERTS_IA_WCILF: u64 = 0x35 | (0x01 << 8) | (0x18c << 32);
    const CHA_TOR_INSERTS_IO_HIT_ITOM: u64 = 0x35 | (0x04 << 8) | (0x1c8 << 32);
    const CHA_TOR_INSERTS_IO_MISS_ITOM: u64 = 0x35 | (0x08 << 8) | (0x1c8 << 32);
    const IIO_TXN_REQ_BY_CPU_MEM_WRITE: u64 = 0xc1 | (0x01 << 8) | (0xff << 36) | (0x07 << 44);
    const IIO_DATA_REQ_OF_CPU_MEM_WRITE: u64 = 0x83 | (0x01 << 8) | (0xff << 36) | (0x07 << 44);
    const IIO_DATA_REQ_OF_CPU_MEM_READ: u64 = 0x83 | (0x04 << 8) | (0xff << 36) | (0x07 << 44);
    const IMC_CAS_COUNT_READ: u64 = 0x05 | (0xcf << 8);
    const IMC_CAS_COUNT_WRITE: u64 = 0x05 | (0xf0 << 8);
    const UNCORE_CLOCKTICKS: u64 = 0x00;

    #[repr(C)]
    #[derive(Default)]
    struct PerfEventAttr {
        type_: u32,
        size: u32,
        config: u64,
        sample_period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events: u32,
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
        reserved_2: u16,
        aux_sample_size: u32,
        reserved_3: u32,
        sig_data: u64,
        config3: u64,
    }

    #[derive(Clone, Copy, Default)]
    struct Sample {
        val: u64,
        enabled_ns: u64,
        running_ns: u64,
    }

    impl Sample {
        fn delta(self, base: Sample) -> Sample {
            Sample {
                val: self.val.saturating_sub(base.val),
                enabled_ns: self.enabled_ns.saturating_sub(base.enabled_ns),
                running_ns: self.running_ns.saturating_sub(base.running_ns),
            }
        }
        fn pct(self) -> f64 {
            if self.enabled_ns == 0 {
                100.0
            } else {
                (self.running_ns as f64) * 100.0 / (self.enabled_ns as f64)
            }
        }
    }

    struct PerfCounter {
        fd: RawFd,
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
                libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), size_of::<[u64; 3]>())
            };
            if n == size_of::<[u64; 3]>() as isize {
                Sample { val: buf[0], enabled_ns: buf[1], running_ns: buf[2] }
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
        let imc_gbps = if wall_s > 0.0 { ((imc_r + imc_w) * 64) as f64 / wall_s / 1e9 } else { 0.0 };
        let iio_inb_wr_gbps = if wall_s > 0.0 { (iio_iwr * 4) as f64 / wall_s / 1e9 } else { 0.0 };
        let iio_inb_rd_gbps = if wall_s > 0.0 { (iio_ird * 4) as f64 / wall_s / 1e9 } else { 0.0 };
        let rpcs = tx_rpcs.max(1) as f64;
        format!(
            "{{\"cpu\":{},\"wall_s\":{:.4},\"min_pct\":{:.2},\"cycles\":{},\"ref_cycles\":{},\"ghz\":{:.3},\
             \"instr\":{},\"ipc\":{:.3},\"pmu_pf\":{},\"llc_loads\":{},\"llc_load_misses\":{},\
             \"llc_miss_per_rpc\":{:.4},\"dtlb_load_misses\":{},\"dtlb_miss_per_rpc\":{:.4},\
             \"mesh_ghz\":{:.3},\"cha_wcilf\":{},\"cha_wcilf_per_rpc\":{:.3},\
             \"cha_io_hit\":{},\"cha_io_miss\":{},\"ddio_hit_pct\":{:.2},\
             \"iio1_cpu_wr\":{},\"iio1_cpu_wr_per_rpc\":{:.3},\
             \"iio1_inb_wr_gbps\":{:.3},\"iio1_inb_rd_gbps\":{:.3},\
             \"imc_rd_cas\":{},\"imc_wr_cas\":{},\"imc_gbps\":{:.3}}}",
            s0.cpu,
            wall_s,
            min_pct,
            cyc,
            ref_cyc,
            ghz,
            ins,
            ipc,
            pf,
            llc_l,
            llc_m,
            llc_m as f64 / rpcs,
            dtlb_m,
            dtlb_m as f64 / rpcs,
            mesh_ghz,
            wcilf,
            wcilf as f64 / rpcs,
            io_hit,
            io_miss,
            ddio_hit_pct,
            iio_cwr,
            iio_cwr as f64 / rpcs,
            iio_inb_wr_gbps,
            iio_inb_rd_gbps,
            imc_r,
            imc_w,
            imc_gbps
        )
    }

    #[derive(Default, Clone)]
    struct HostStats {
        rx_rpcs: u64,
        tx_rpcs: u64,
        get_hits: u64,
        get_misses: u64,
        set_ok: u64,
        set_err: u64,
        rejected: u64,
        bad: u64,
        torn: u64,
        wc_split_retries: u64,
        tx_drops: u64,
        empty_polls: u64,
        busy_polls: u64,
        credit_waits: u64,
        bar4_lines_written: u64,
        busy_tsc: u64,
        t_reset_tsc: u64,
        dt_s: f64,
        minor_pf: u64,
        major_pf: u64,
        page_faults: u64,
        n_workers: usize,
        pmu_json: String,
    }

    impl HostStats {
        fn reset(&mut self, now_tsc: u64) {
            *self = Self::default();
            self.t_reset_tsc = now_tsc;
            self.n_workers = 1;
        }

        fn add_from(&mut self, o: &HostStats) {
            self.rx_rpcs += o.rx_rpcs;
            self.tx_rpcs += o.tx_rpcs;
            self.get_hits += o.get_hits;
            self.get_misses += o.get_misses;
            self.set_ok += o.set_ok;
            self.set_err += o.set_err;
            self.rejected += o.rejected;
            self.bad += o.bad;
            self.torn += o.torn;
            self.wc_split_retries += o.wc_split_retries;
            self.tx_drops += o.tx_drops;
            self.empty_polls += o.empty_polls;
            self.busy_polls += o.busy_polls;
            self.credit_waits += o.credit_waits;
            self.bar4_lines_written += o.bar4_lines_written;
            self.busy_tsc += o.busy_tsc;
            self.n_workers += o.n_workers.max(1);
        }

        fn to_json(&self, tsc_hz: f64, numa: &str, mem_bytes: u64, hugetlb: bool) -> String {
            let busy_s = self.busy_tsc as f64 / tsc_hz;
            let nw = self.n_workers.max(1) as f64;
            let util = if self.dt_s > 0.0 { (busy_s / (self.dt_s * nw)).min(1.0) * 100.0 } else { 0.0 };
            let busy_ns_per_rpc = if self.tx_rpcs > 0 { busy_s * 1e9 / self.tx_rpcs as f64 } else { 0.0 };
            let avg_batch = if self.busy_polls > 0 { self.rx_rpcs as f64 / self.busy_polls as f64 } else { 0.0 };
            let pmu_field = if self.pmu_json.is_empty() { "null" } else { &self.pmu_json };
            format!(
                "{{\"rx_rpcs\":{},\"tx_rpcs\":{},\"get_hits\":{},\"get_misses\":{},\"set_ok\":{},\"set_err\":{},\
                 \"rejected\":{},\"bad\":{},\"torn\":{},\"wc_split_retries\":{},\"tx_drops\":{},\
                 \"empty_polls\":{},\"busy_polls\":{},\"avg_batch\":{:.2},\"credit_waits\":{},\
                 \"bar4_lines_written\":{},\"dt_s\":{:.4},\"n_workers\":{},\"host_util_pct\":{:.2},\
                 \"host_busy_ns_per_rpc\":{:.1},\"minor_pf\":{},\"major_pf\":{},\"page_faults\":{},\
                 \"mica_mem_mib\":{:.1},\"mica_hugetlb\":{},\"numa\":\"{}\",\"host_pmu\":{}}}",
                self.rx_rpcs,
                self.tx_rpcs,
                self.get_hits,
                self.get_misses,
                self.set_ok,
                self.set_err,
                self.rejected,
                self.bad,
                self.torn,
                self.wc_split_retries,
                self.tx_drops,
                self.empty_polls,
                self.busy_polls,
                avg_batch,
                self.credit_waits,
                self.bar4_lines_written,
                self.dt_s,
                self.n_workers.max(1),
                util,
                busy_ns_per_rpc,
                self.minor_pf,
                self.major_pf,
                self.page_faults,
                mem_bytes as f64 / (1024.0 * 1024.0),
                hugetlb,
                numa,
                pmu_field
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
                worker_snaps: Mutex::new(Vec::with_capacity(16)),
                cmd_lock: Mutex::new(()),
                snap: Mutex::new(HostStats::default()),
            }
        }

        fn call(&self, cmd: u64) -> Option<HostStats> {
            let _g = self.cmd_lock.lock().unwrap();
            let next_g = (self.cmd_word.load(Ordering::Relaxed) >> 4) + 1;
            self.cmd_word.store((next_g << 4) | (cmd & 0xf), Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.done_gen.load(Ordering::Acquire) < next_g {
                if Instant::now() > deadline {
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

    fn pin_thread(cpu: usize) {
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            let _ = libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set);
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

    /// Populate/reset partitions owned by `worker_idx` (`p % host_cores == worker_idx`) to `ver = 1`.
    fn reset_worker_partitions(
        mica: &Mica2Handle,
        part_keys: &[Vec<(u64, u64)>],
        worker_idx: usize,
        host_cores: usize,
        prof: MicaProfile,
    ) {
        let klen = prof.key_len();
        let vlen = prof.val_len();
        let mut kbuf = [0u8; 16];
        let mut vbuf = [0u8; 64];
        for p in (worker_idx..MICA_PARTITIONS).step_by(host_cores) {
            for &(cand, h) in &part_keys[p] {
                make_key_bytes(cand, klen, &mut kbuf[..klen]);
                make_val_bytes(cand, 1, vlen, &mut vbuf[..vlen]);
                let res = unsafe {
                    mrv281_mica2_populate_one(mica.0, h, kbuf.as_ptr(), klen, vbuf.as_ptr(), vlen)
                };
                debug_assert_eq!(res, MICA_RES_SUCCESS);
            }
        }
    }

    #[derive(Clone, Copy, Default)]
    struct BatchMeta {
        rpc_seq: u64,
        tid: u8,
        tag32: u32,
        tx_c: usize,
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
        let prof: MicaProfile = args.profile.into();

        let (eal, _) = Eal::init(eal_args)?;
        let tsc_hz = eal.tsc_hz() as f64;
        let cpu = unsafe { libc::sched_getcpu() };
        let socket = Port::socket_of(&eal, 0);

        // 1. Open VF0 DPDK port FIRST (required in Mode::Direct too so VFIO IOMMU maps rx_zone!).
        let n_sdp_q = if args.mode == Mode::Sdp { args.sdp_queues.max(1) } else { 1 };
        let rx_desc = if args.mode == Mode::Sdp { args.sdp_rx_desc } else { 2048 };
        let tx_desc = if args.mode == Mode::Sdp { args.sdp_tx_desc } else { 2048 };
        let rx_pool_sz: u32 = if args.mode == Mode::Sdp && args.sdp_compact_pool {
            ((n_sdp_q as u32) * (rx_desc as u32) + 1023).max(2047)
        } else {
            8192
        };
        let rx_pool = Mempool::new_with_buf_size(&eal, "m281_sdp_rx", rx_pool_sz, SDP_MBUF_BUF_SIZE, socket)?;
        let tx_mbuf_pool = if args.mode == Mode::Sdp && !args.sdp_zero_copy {
            Some(Mempool::new_with_buf_size(&eal, "m281_sdp_tx", 2047, SDP_MBUF_BUF_SIZE, socket)?)
        } else {
            None
        };
        let mut port = Port::start_with_opts_rss(&eal, 0, &rx_pool, n_sdp_q, rx_desc, tx_desc, Some(SDP_MTU), false)?;
        let _ = port.promiscuous();
        let (_eth_stats, mut all_qps) = port.split_queues();

        // 2. Acquire BAR4 lease & negotiate decoupled topology with CN106 card.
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

        let zc_lines_eff = prof.zc_lines();
        let bar4_stride_eff: usize = BAR4_CELL_STRIDE_DEFAULT; // 128 B (1 CN106 TAD cache line)
        let mut n_rx_lanes: usize = n_sdp_q as usize;
        let mut n_tx_lanes: usize = n_sdp_q as usize;
        let mut host_cores: usize = args.host_cores.clamp(1, (n_sdp_q as usize).max(1));

        let rx_zone = if args.mode == Mode::Direct {
            let rz = Memzone::reserve_contiguous(&eal, "m281_rx_zone", RX_ZONE_BYTES, socket, 8 * 1024 * 1024)?;
            unsafe { std::ptr::write_bytes(rz.as_ptr(), 0, RX_ZONE_BYTES) };
            let slot = bar4_slot.as_ref().unwrap();
            let cc = slot.read_u64(CTRL_CARD_CORES) as usize;
            let n_card_rx = if cc >= 1 && cc <= MAX_CARD_LANES { cc } else { 1 };
            let tc = slot.read_u64(CTRL_CARD_TX_CORES) as usize;
            let n_card_tx = if tc >= 1 && tc <= MAX_CARD_LANES { tc } else { n_card_rx };
            host_cores = args.host_cores.clamp(1, 8);
            n_rx_lanes = n_card_rx.max(host_cores);
            n_tx_lanes = host_cores.max(n_card_tx);
            if (MICA_PARTITIONS % host_cores) != 0
                || !matches!(n_rx_lanes, 1 | 2 | 4 | 8 | 16)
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
            if (MICA_PARTITIONS % host_cores) != 0 {
                return Err(format!("SDP host_cores={host_cores} must divide {MICA_PARTITIONS}").into());
            }
            None
        };

        // 3. Build deterministic zero-collision 16-partition 1 M keyset + unmodified upstream MICA2!
        let t_init0 = Instant::now();
        let part_keys = Arc::new(generate_partition_keys(prof.key_len(), MICA_KEYS_PER_PART));
        let lcores: Vec<u16> = (0..host_cores).map(|w| (cpu as u16) + (w as u16)).collect();
        let mica_raw = unsafe {
            mrv281_mica2_create(
                lcores.as_ptr(),
                lcores.len(),
                MICA_PARTITIONS as u16,
                prof.pool_total_bytes(),
                MICA_TOTAL_ITEM_CAP,
                args.stage_gap,
                if args.hugetlb { 1 } else { 0 },
            )
        };
        if mica_raw.is_null() {
            return Err("mrv281_mica2_create failed".into());
        }
        let mica = Arc::new(Mica2Handle(mica_raw));
        let mica_mem_bytes = unsafe { mrv281_mica2_mem_bytes(mica.0) };
        let mica_hugetlb = unsafe { mrv281_mica2_used_hugetlb(mica.0) != 0 };

        // Pre-populate all 1,048,576 keys and spot-verify 0 evictions before opening data plane.
        let mut kbuf = [0u8; 16];
        let mut vbuf = [0u8; 64];
        for p in 0..MICA_PARTITIONS {
            for &(cand, h) in &part_keys[p] {
                make_key_bytes(cand, prof.key_len(), &mut kbuf[..prof.key_len()]);
                make_val_bytes(cand, 1, prof.val_len(), &mut vbuf[..prof.val_len()]);
                let res = unsafe {
                    mrv281_mica2_populate_one(
                        mica.0,
                        h,
                        kbuf.as_ptr(),
                        prof.key_len(),
                        vbuf.as_ptr(),
                        prof.val_len(),
                    )
                };
                if res != MICA_RES_SUCCESS {
                    return Err(format!("MICA2 populate failed p={p} cand={cand} res={res}").into());
                }
            }
        }
        for p in 0..MICA_PARTITIONS {
            for &(cand, h) in part_keys[p].iter().step_by(64) {
                make_key_bytes(cand, prof.key_len(), &mut kbuf[..prof.key_len()]);
                make_val_bytes(cand, 1, prof.val_len(), &mut vbuf[..prof.val_len()]);
                let ok = unsafe {
                    mrv281_mica2_verify_one(
                        mica.0,
                        h,
                        kbuf.as_ptr(),
                        prof.key_len(),
                        vbuf.as_ptr(),
                        prof.val_len(),
                    )
                };
                if ok != 1 {
                    return Err(format!("MICA2 verify failed p={p} cand={cand}").into());
                }
            }
        }
        let init_ms = t_init0.elapsed().as_secs_f64() * 1e3;

        let rx_zone_ptr: *mut u8 = rx_zone.as_ref().map_or(std::ptr::null_mut(), |rz| rz.as_ptr());
        let host_pmu = if args.pmu { Some(HostPmu::open(cpu)?) } else { None };
        let numa_str = read_numa_maps_huge();

        if let Err(e) = lock_all_memory() {
            eprintln!("mrv281_host: lock_all_memory warning: {e}");
        }
        prefault_stack();

        let coord = Arc::new(Coord::new());
        {
            let c = Arc::clone(&coord);
            ctrlc::set_handler(move || c.quit.store(true, Ordering::Relaxed))?;
        }

        let ctrl_addr = if args.ctrl.is_empty() {
            format!("127.0.0.1:{MICA_HOST_CTRL_PORT}")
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
                                        let ok = coord_srv.call(1).is_some();
                                        reply_buf.push_str(if ok {
                                            "{\"ok\":true}"
                                        } else {
                                            "{\"ok\":false}"
                                        });
                                    }
                                    "RESET_TABLE" | "RESET_PEERS" => {
                                        let ok = coord_srv.call(4).is_some();
                                        reply_buf.push_str(if ok {
                                            "{\"ok\":true}"
                                        } else {
                                            "{\"ok\":false}"
                                        });
                                    }
                                    "STATS" => match coord_srv.call(2) {
                                        Some(st) => reply_buf.push_str(&st.to_json(
                                            tsc_hz,
                                            &numa_srv,
                                            mica_mem_bytes,
                                            mica_hugetlb,
                                        )),
                                        None => reply_buf.push_str("{\"err\":\"timeout\"}"),
                                    },
                                    "QUIT" => {
                                        match coord_srv.call(3) {
                                            Some(st) => reply_buf.push_str(&st.to_json(
                                                tsc_hz,
                                                &numa_srv,
                                                mica_mem_bytes,
                                                mica_hugetlb,
                                            )),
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
                std::hint::black_box(warm.to_json(tsc_hz, &numa_str, mica_mem_bytes, mica_hugetlb));
            }

            println!(
                "MRV281_HOST READY mode={:?} profile={} cpu={} host_cores={} n_rx_lanes={} n_tx_lanes={} \
                 zc_mode={:?} zc_lines={} bar4_stride={} batch_mmio={} sdp_queues={} sdp_rx_desc={} \
                 mica_mem_mib={:.1} hugetlb={} init_ms={:.1} numa={} pmu={}",
                args.mode,
                prof.name(),
                cpu,
                host_cores,
                n_rx_lanes,
                n_tx_lanes,
                args.zc_mode,
                zc_lines_eff,
                bar4_stride_eff,
                batch_mmio,
                n_sdp_q,
                rx_desc,
                mica_mem_bytes as f64 / (1024.0 * 1024.0),
                mica_hugetlb,
                init_ms,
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
                              my_rx_lanes: Vec<usize>,
                              tx_start: usize,
                              tx_end: usize,
                              mut my_qps: Vec<_>,
                              mica_h: Arc<Mica2Handle>,
                              pkeys: Arc<Vec<Vec<(u64, u64)>>>|
             -> HostStats {
                // Pin thread AND initialize upstream `::mica::util::lcore` TLS ID for Partitions::process!
                unsafe { mrv281_mica2_bind_thread(worker_cpu as u16) };
                if worker_idx > 0 {
                    prefault_stack();
                    // Ramp Socket-1 worker core turbo frequency before entering measurement (MRV-24)
                    let t_warm = Instant::now();
                    let mut s_warm = worker_cpu as u64;
                    while t_warm.elapsed() < Duration::from_millis(1200) {
                        s_warm = spin_ramp_step(s_warm);
                    }
                    std::hint::black_box(s_warm);
                }

                let rx_zone_ptr = rx_zone_usize as *mut u8;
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
                let mut rx_rr_idx: usize = 0;
                let mut tx_rr: usize = tx_start;
                let card_credit_cap = if args.credit_lines > 0 {
                    (args.credit_lines / (n_tx_lanes as u64)).max(4)
                } else {
                    0
                };

                let mut host_peers: [Option<HostRocePeer>; MAX_SYNC_PEERS] = [None; MAX_SYNC_PEERS];
                let mut mica_reqs = [Mica2Req::default(); MAX_DRAIN];
                let mut batch_meta = [BatchMeta::default(); MAX_DRAIN];
                let mut pending_l0 = [Aligned64::default(); MAX_DRAIN];
                let mut pending_l0_dst: [*mut u8; MAX_DRAIN] = [std::ptr::null_mut(); MAX_DRAIN];
                let mut pending_l1 = [Aligned64::default(); MAX_DRAIN];
                let mut pending_l1_dst: [*mut u8; MAX_DRAIN] = [std::ptr::null_mut(); MAX_DRAIN];
                let zc_ring_slots = (BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1)) / bar4_stride_eff;
                let sdp_pay_bytes = prof.sdp_pay_bytes();
                let sdp_tail_off = sdp_pay_bytes - 8;

                // Pre-allocated SDP packet batch slots (for batched MICA2 execution in Mode::Sdp)
                let mut sdp_pkts = Vec::with_capacity(MAX_DRAIN);
                let mut sdp_meta = [BatchMeta::default(); MAX_DRAIN];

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
                                stats.reset(now);
                                pmu_t0 = Instant::now();
                                flt_base = PageFaults::snapshot().unwrap_or_default();
                            } else if cmd == 4 {
                                host_peers = [None; MAX_SYNC_PEERS];
                                reset_worker_partitions(&mica_h, &pkeys, worker_idx, host_cores, prof);
                            } else {
                                stats.dt_s = now.saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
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
                                sdp_pkts.clear();
                                let mut n_valid = 0usize;
                                rx_burst.drain_into(|pkt| {
                                    let flen = pkt.data().len();
                                    if flen < SDP_HDR_LEN + sdp_pay_bytes {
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
                                    let pay = &pkt.data()[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                    let w0 = u64::from_le_bytes(pay[0..8].try_into().unwrap());
                                    let tail_w0 = u64::from_le_bytes(
                                        pay[sdp_tail_off..sdp_tail_off + 8].try_into().unwrap(),
                                    );
                                    if w0 == 0 || w0 != tail_w0 {
                                        stats.torn += 1;
                                        return;
                                    }
                                    let (rpc_seq, wire_op) = unpack_seq_meta(w0);
                                    if rpc_seq == 0 || wire_op != OP_NET {
                                        stats.bad += 1;
                                        return;
                                    }
                                    let w1 = u64::from_le_bytes(pay[8..16].try_into().unwrap());
                                    let w2 = u64::from_le_bytes(pay[16..24].try_into().unwrap());
                                    let (mica_op, _st, klen, vlen, tag32) = unpack_mica_meta(w1);
                                    let kl = klen as usize;
                                    let vl = vlen as usize;
                                    if kl > 32 || vl > 128 || MICA_WIRE_HDR_BYTES + kl + (if mica_op == MICA_OP_SET { vl } else { 0 }) > sdp_tail_off {
                                        stats.bad += 1;
                                        return;
                                    }
                                    let req = &mut mica_reqs[n_valid];
                                    req.op = mica_op;
                                    req.result = 0;
                                    req.key_len = klen;
                                    req.val_len = if mica_op == MICA_OP_SET { vlen } else { 0 };
                                    req.key_hash = w2;
                                    req.key[..kl].copy_from_slice(&pay[24..24 + kl]);
                                    if mica_op == MICA_OP_SET {
                                        req.val[..vl].copy_from_slice(&pay[24 + kl..24 + kl + vl]);
                                    }
                                    sdp_meta[n_valid] = BatchMeta {
                                        rpc_seq,
                                        tid: ((rpc_seq >> 34) & 0xf) as u8,
                                        tag32,
                                        tx_c: 0,
                                    };
                                    sdp_pkts.push(pkt);
                                    n_valid += 1;
                                });

                                if n_valid > 0 {
                                    stats.rx_rpcs += n_valid as u64;
                                    let mut bst = Mica2BatchStats::default();
                                    unsafe {
                                        mrv281_mica2_process_batch(
                                            mica_h.0,
                                            mica_reqs.as_mut_ptr(),
                                            n_valid,
                                            &mut bst,
                                        );
                                    }
                                    stats.get_hits += bst.get_hits;
                                    stats.get_misses += bst.get_misses;
                                    stats.set_ok += bst.set_ok;
                                    stats.set_err += bst.set_err;
                                    stats.rejected += bst.rejected;

                                    for (i, mut pkt) in sdp_pkts.drain(..).enumerate() {
                                        let req = &mica_reqs[i];
                                        let bm = sdp_meta[i];
                                        let out_vlen = if req.op == MICA_OP_GET && req.result == MICA_RES_SUCCESS {
                                            req.val_len as usize
                                        } else {
                                            0
                                        };
                                        let w0 = pack_seq_meta(bm.rpc_seq, OP_NET);
                                        let w1 = pack_mica_meta(
                                            req.op,
                                            req.result,
                                            0,
                                            out_vlen as u8,
                                            bm.tag32,
                                        );
                                        let out_pkt = if args.sdp_zero_copy {
                                            let data = pkt.data_mut();
                                            swap_macs(data);
                                            let pay = &mut data[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                            pay[0..8].copy_from_slice(&w0.to_le_bytes());
                                            pay[8..16].copy_from_slice(&w1.to_le_bytes());
                                            pay[16..24].copy_from_slice(&req.key_hash.to_le_bytes());
                                            if out_vlen > 0 {
                                                pay[24..24 + out_vlen].copy_from_slice(&req.val[..out_vlen]);
                                            }
                                            pay[sdp_tail_off..sdp_tail_off + 8].copy_from_slice(&w0.to_le_bytes());
                                            pkt
                                        } else if let Some(pool) = tx_pool_opt {
                                            let Some(mut m) = pool.alloc() else {
                                                stats.tx_drops += 1;
                                                continue;
                                            };
                                            let flen = SDP_HDR_LEN + sdp_pay_bytes;
                                            let Some(dst) = m.append(flen as u16) else {
                                                stats.tx_drops += 1;
                                                continue;
                                            };
                                            let src = pkt.data();
                                            dst[0..6].copy_from_slice(&src[6..12]);
                                            dst[6..12].copy_from_slice(&src[0..6]);
                                            dst[12..SDP_HDR_LEN].copy_from_slice(&src[12..SDP_HDR_LEN]);
                                            let pay = &mut dst[SDP_HDR_LEN..flen];
                                            pay[0..8].copy_from_slice(&w0.to_le_bytes());
                                            pay[8..16].copy_from_slice(&w1.to_le_bytes());
                                            pay[16..24].copy_from_slice(&req.key_hash.to_le_bytes());
                                            if out_vlen > 0 {
                                                pay[24..24 + out_vlen].copy_from_slice(&req.val[..out_vlen]);
                                            }
                                            pay[sdp_tail_off..sdp_tail_off + 8].copy_from_slice(&w0.to_le_bytes());
                                            m
                                        } else {
                                            stats.tx_drops += 1;
                                            continue;
                                        };
                                        if let Err(p_back) = tx_burst.push(out_pkt) {
                                            while !tx_burst.is_empty() {
                                                let _ = qp.tx(&mut tx_burst);
                                            }
                                            let _ = tx_burst.push(p_back);
                                        }
                                        stats.tx_rpcs += 1;
                                    }
                                    while !tx_burst.is_empty() {
                                        if qp.tx(&mut tx_burst) == 0 {
                                            std::hint::spin_loop();
                                        }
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
                            let mut n_batch = 0usize;
                            let mut blocked_credit = false;
                            let n_my_rx = my_rx_lanes.len();
                            let t_busy0 = rdtsc();

                            // 1. Drain up to MAX_DRAIN=32 ready requests across this worker's strided RX lanes
                            for _ in 0..MAX_DRAIN {
                                let mut found_any = false;
                                let mut idx_r = rx_rr_idx;
                                for _ in 0..n_my_rx {
                                    let c = my_rx_lanes[idx_r];
                                    let rseq = rx_seq[c];
                                    let rx_ptr = unsafe {
                                        rx_zone_ptr.add(rx_ring_offset_m281(c, rseq, n_rx_lanes))
                                    };
                                    let (req_len, req_buf) = match unsafe { poll_mica_rx_slot(rx_ptr, rseq) } {
                                        RxSlotPoll::Empty => {
                                            idx_r += 1;
                                            if idx_r == n_my_rx {
                                                idx_r = 0;
                                            }
                                            continue;
                                        }
                                        RxSlotPoll::Torn => {
                                            stats.wc_split_retries += 1;
                                            let t_wait = rdtsc();
                                            let wait_limit = (tsc_hz / 1_000.0) as u64;
                                            let mut resolved = None;
                                            loop {
                                                match unsafe { poll_mica_rx_slot(rx_ptr, rseq) } {
                                                    RxSlotPoll::Ready { len, buf } => {
                                                        resolved = Some((len, buf));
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
                                                Some(v) => v,
                                                None => {
                                                    stats.torn += 1;
                                                    idx_r += 1;
                                                    if idx_r == n_my_rx {
                                                        idx_r = 0;
                                                    }
                                                    continue;
                                                }
                                            }
                                        }
                                        RxSlotPoll::Ready { len, buf } => (len, buf),
                                    };

                                    let tx_c = if n_rx_lanes == n_tx_lanes { c } else { tx_rr };
                                    if card_credit_cap > 0 {
                                        let written = bar_pos[tx_c] - 1;
                                        if written.saturating_sub(bar_consumed[tx_c]) + 2 > card_credit_cap {
                                            let cptr = unsafe { rx_zone_ptr.add(credit_line_offset(tx_c)) };
                                            if let Some(v) = unsafe { RpcCell::poll_credit(cptr) } {
                                                if v > bar_consumed[tx_c] {
                                                    bar_consumed[tx_c] = v;
                                                }
                                            }
                                            if written.saturating_sub(bar_consumed[tx_c]) + 2 > card_credit_cap {
                                                blocked_credit = true;
                                                idx_r += 1;
                                                if idx_r == n_my_rx {
                                                    idx_r = 0;
                                                }
                                                continue;
                                            }
                                        }
                                    }

                                    rx_seq[c] = rseq + 1;
                                    found_any = true;
                                    rx_rr_idx = if idx_r + 1 == n_my_rx { 0 } else { idx_r + 1 };
                                    if n_rx_lanes != n_tx_lanes {
                                        tx_rr = if tx_rr + 1 == tx_end { tx_start } else { tx_rr + 1 };
                                    }

                                    let w0 = u64::from_le_bytes(req_buf[0..8].try_into().unwrap());
                                    let (rpc_seq, wire_op) = unpack_seq_meta(w0);
                                    if rpc_seq == 0 || wire_op != OP_NET {
                                        stats.bad += 1;
                                        break;
                                    }
                                    let w1 = u64::from_le_bytes(req_buf[8..16].try_into().unwrap());
                                    let w2 = u64::from_le_bytes(req_buf[16..24].try_into().unwrap());
                                    let (mica_op, _st, klen, vlen, tag32) = unpack_mica_meta(w1);
                                    let kl = klen as usize;
                                    let vl = vlen as usize;
                                    if kl > 32 || vl > 128 || MICA_WIRE_HDR_BYTES + kl + (if mica_op == MICA_OP_SET { vl } else { 0 }) > req_len {
                                        stats.bad += 1;
                                        break;
                                    }

                                    let req = &mut mica_reqs[n_batch];
                                    req.op = mica_op;
                                    req.result = 0;
                                    req.key_len = klen;
                                    req.val_len = if mica_op == MICA_OP_SET { vlen } else { 0 };
                                    req.key_hash = w2;
                                    req.key[..kl].copy_from_slice(&req_buf[24..24 + kl]);
                                    if mica_op == MICA_OP_SET {
                                        req.val[..vl].copy_from_slice(&req_buf[24 + kl..24 + kl + vl]);
                                    }
                                    batch_meta[n_batch] = BatchMeta {
                                        rpc_seq,
                                        tid: ((rpc_seq >> 34) & 0xf) as u8,
                                        tag32,
                                        tx_c,
                                    };
                                    n_batch += 1;
                                    break;
                                }
                                if !found_any {
                                    break;
                                }
                            }

                            // 2. Run UNMODIFIED UPSTREAM MICA2 Partitions::process(ra) on the entire batch!
                            if n_batch > 0 {
                                stats.rx_rpcs += n_batch as u64;
                                let mut bst = Mica2BatchStats::default();
                                unsafe {
                                    mrv281_mica2_process_batch(
                                        mica_h.0,
                                        mica_reqs.as_mut_ptr(),
                                        n_batch,
                                        &mut bst,
                                    );
                                }
                                stats.get_hits += bst.get_hits;
                                stats.get_misses += bst.get_misses;
                                stats.set_ok += bst.set_ok;
                                stats.set_err += bst.set_err;
                                stats.rejected += bst.rejected;

                                // 3. Stage all replies and batch-emit via MOVDIR64B (zero MOVDIR64B inside MICA2 loop!)
                                let mut n_l0 = 0usize;
                                let mut n_l1 = 0usize;
                                let mut rep_buf = [0u8; 96];

                                for i in 0..n_batch {
                                    let req = &mica_reqs[i];
                                    let bm = batch_meta[i];
                                    let out_vlen = if req.op == MICA_OP_GET && req.result == MICA_RES_SUCCESS {
                                        req.val_len as usize
                                    } else {
                                        0
                                    };
                                    let rep_len = MICA_WIRE_HDR_BYTES + out_vlen;
                                    let w0 = pack_seq_meta(bm.rpc_seq, OP_NET);
                                    let w1 = pack_mica_meta(
                                        req.op,
                                        req.result,
                                        0,
                                        out_vlen as u8,
                                        bm.tag32,
                                    );
                                    rep_buf[0..8].copy_from_slice(&w0.to_le_bytes());
                                    rep_buf[8..16].copy_from_slice(&w1.to_le_bytes());
                                    rep_buf[16..24].copy_from_slice(&req.key_hash.to_le_bytes());
                                    if out_vlen > 0 {
                                        rep_buf[24..24 + out_vlen].copy_from_slice(&req.val[..out_vlen]);
                                    }

                                    let tx_c = bm.tx_c;
                                    let my_pos = bar_pos[tx_c];

                                    if args.zc_mode != ZcMode::Off {
                                        let Some(peer) =
                                            ensure_host_peer(rx_zone_ptr, &mut host_peers, bm.tid as usize)
                                        else {
                                            stats.tx_drops += 1;
                                            continue;
                                        };
                                        let (crc_seed, tx_len) = match rep_len {
                                            24 => (peer.tpl_24.crc_seed, MICA_TX_LEN_SET_REP),
                                            32 => (peer.tpl_32.crc_seed, MICA_TX_LEN_TINY_GET_REP),
                                            88 => (peer.tpl_88.crc_seed, MICA_TX_LEN_SMALL_GET_REP),
                                            _ => (peer.tpl_24.crc_seed, MICA_TX_LEN_SET_REP),
                                        };
                                        let icrc = icrc_fast(crc_seed, &rep_buf[..rep_len]);
                                        let phase = phase_bit_for_seq_slots(my_pos, zc_ring_slots);
                                        let slot_dst = unsafe {
                                            bar_base.add(bar4_cell_offset_decoupled(
                                                tx_c,
                                                my_pos,
                                                bar4_stride_eff,
                                                n_tx_lanes,
                                            ))
                                        };

                                        if zc_lines_eff == 1 {
                                            // `tiny`: 1 x 64 B zero-writeback (tail_off = 56, 0 SFENCE, 0 NC strb!)
                                            let w_tail = pack_zc_tail(
                                                phase, 0, bm.tid, tx_len, 1, bm.rpc_seq, 0,
                                            );
                                            let mut line = Aligned64::default();
                                            line.0[..rep_len].copy_from_slice(&rep_buf[..rep_len]);
                                            line.0[rep_len..rep_len + 4].copy_from_slice(&icrc.to_le_bytes());
                                            line.0[56..64].copy_from_slice(&w_tail.to_le_bytes());
                                            if batch_mmio {
                                                pending_l1[n_l1] = line;
                                                pending_l1_dst[n_l1] = slot_dst;
                                                n_l1 += 1;
                                            } else {
                                                unsafe { movdir64b(slot_dst, &line) };
                                            }
                                            bar_pos[tx_c] = my_pos + 1;
                                            stats.bar4_lines_written += 1;
                                            stats.tx_rpcs += 1;
                                        } else if rep_len > 48 {
                                            // `small` GET (88 B + 4 B ICRC = 92 B): 2 x 64 B same 128 B TAD line!
                                            let mut l0 = Aligned64::default();
                                            let mut l1 = Aligned64::default();
                                            l0.0[0..64].copy_from_slice(&rep_buf[0..64]);
                                            let rem = rep_len - 64; // 24 B
                                            l1.0[0..rem].copy_from_slice(&rep_buf[64..rep_len]);
                                            l1.0[rem..rem + 4].copy_from_slice(&icrc.to_le_bytes());

                                            let (saved_msbs, flags) = if args.zc_mode == ZcMode::Sg2 {
                                                let mut arr = [l0];
                                                let msbs = apply_line_toggles::<1>(&mut arr, phase);
                                                l0 = arr[0];
                                                (msbs, FLAG_NEEDS_STRB)
                                            } else {
                                                (0u8, 0u8)
                                            };
                                            let w_tail = pack_zc_tail(
                                                phase, saved_msbs, bm.tid, tx_len, 2, bm.rpc_seq, flags,
                                            );
                                            l1.0[56..64].copy_from_slice(&w_tail.to_le_bytes());

                                            if batch_mmio {
                                                pending_l0[n_l0] = l0;
                                                pending_l0_dst[n_l0] = slot_dst;
                                                n_l0 += 1;
                                                pending_l1[n_l1] = l1;
                                                pending_l1_dst[n_l1] = unsafe { slot_dst.add(64) };
                                                n_l1 += 1;
                                            } else {
                                                unsafe {
                                                    movdir64b(slot_dst, &l0);
                                                    sfence();
                                                    movdir64b(slot_dst.add(64), &l1);
                                                }
                                            }
                                            bar_pos[tx_c] = my_pos + 1;
                                            stats.bar4_lines_written += 2;
                                            stats.tx_rpcs += 1;
                                        } else {
                                            // `small` SET (24 B + 4 B ICRC = 28 B): Line 1 ONLY (1 x MOVDIR64B!)
                                            let w_tail = pack_zc_tail(
                                                phase, 0, bm.tid, tx_len, 1, bm.rpc_seq, 0,
                                            );
                                            let mut l1 = Aligned64::default();
                                            l1.0[..rep_len].copy_from_slice(&rep_buf[..rep_len]);
                                            l1.0[rep_len..rep_len + 4].copy_from_slice(&icrc.to_le_bytes());
                                            l1.0[56..64].copy_from_slice(&w_tail.to_le_bytes());
                                            let dst1 = unsafe { slot_dst.add(64) };
                                            if batch_mmio {
                                                pending_l1[n_l1] = l1;
                                                pending_l1_dst[n_l1] = dst1;
                                                n_l1 += 1;
                                            } else {
                                                unsafe { movdir64b(dst1, &l1) };
                                            }
                                            bar_pos[tx_c] = my_pos + 1;
                                            stats.bar4_lines_written += 1;
                                            stats.tx_rpcs += 1;
                                        }
                                    } else {
                                        // `nc_mrv272` / `wb_lmt`: 1-cell (24/32 B) or 2-cell (88 B) SplitMix stream
                                        let (c0, opt_c1) = pack_mica_bar4_cells(&rep_buf[..rep_len], bm.tid, my_pos);
                                        let mut l_c0 = Aligned64::default();
                                        for wi in 0..8 {
                                            l_c0.0[wi * 8..(wi + 1) * 8].copy_from_slice(&c0[wi].to_le_bytes());
                                        }
                                        let dst0 = unsafe {
                                            bar_base.add(bar4_cell_offset_decoupled(
                                                tx_c,
                                                my_pos,
                                                bar4_stride_eff,
                                                n_tx_lanes,
                                            ))
                                        };
                                        if let Some(c1) = opt_c1 {
                                            let mut l_c1 = Aligned64::default();
                                            for wi in 0..8 {
                                                l_c1.0[wi * 8..(wi + 1) * 8].copy_from_slice(&c1[wi].to_le_bytes());
                                            }
                                            let dst1 = unsafe {
                                                bar_base.add(bar4_cell_offset_decoupled(
                                                    tx_c,
                                                    my_pos + 1,
                                                    bar4_stride_eff,
                                                    n_tx_lanes,
                                                ))
                                            };
                                            if batch_mmio {
                                                pending_l0[n_l0] = l_c1;
                                                pending_l0_dst[n_l0] = dst1;
                                                n_l0 += 1;
                                                pending_l1[n_l1] = l_c0;
                                                pending_l1_dst[n_l1] = dst0;
                                                n_l1 += 1;
                                            } else {
                                                unsafe {
                                                    movdir64b(dst1, &l_c1);
                                                    sfence();
                                                    movdir64b(dst0, &l_c0);
                                                }
                                            }
                                            bar_pos[tx_c] = my_pos + 2;
                                            stats.bar4_lines_written += 2;
                                            stats.tx_rpcs += 1;
                                        } else {
                                            if batch_mmio {
                                                pending_l1[n_l1] = l_c0;
                                                pending_l1_dst[n_l1] = dst0;
                                                n_l1 += 1;
                                            } else {
                                                unsafe { movdir64b(dst0, &l_c0) };
                                            }
                                            bar_pos[tx_c] = my_pos + 1;
                                            stats.bar4_lines_written += 1;
                                            stats.tx_rpcs += 1;
                                        }
                                    }
                                }

                                // Emit all Line 0s / Cell 1s first, ONE batch-amortized SFENCE only if n_l0 > 0,
                                // then emit all Line 1s / Cell 0s (zero SFENCE on `tiny`!).
                                if n_l0 > 0 {
                                    for pi in 0..n_l0 {
                                        unsafe { movdir64b(pending_l0_dst[pi], &pending_l0[pi]) };
                                    }
                                    sfence();
                                }
                                for pi in 0..n_l1 {
                                    unsafe { movdir64b(pending_l1_dst[pi], &pending_l1[pi]) };
                                }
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

            let tx_per_worker = (n_tx_lanes / host_cores).max(1);
            let mut qps_iter = qps_per_worker.into_iter();
            let w0_qps = qps_iter.next().unwrap();
            let mut stats = std::thread::scope(|wscope| {
                let mut handles = Vec::with_capacity(host_cores.saturating_sub(1));
                for (h, w_qps) in qps_iter.enumerate() {
                    let w = h + 1;
                    let w_cpu = (cpu as usize) + w;
                    let w_rx_lanes: Vec<usize> = (w..n_rx_lanes).step_by(host_cores).collect();
                    let w_tx_start = w * tx_per_worker;
                    let w_tx_end = (w_tx_start + tx_per_worker).min(n_tx_lanes);
                    let mh = Arc::clone(&mica);
                    let pk = Arc::clone(&part_keys);
                    let rw = &run_worker;
                    handles.push(wscope.spawn(move || {
                        rw(w, w_cpu, w_rx_lanes, w_tx_start, w_tx_end, w_qps, mh, pk)
                    }));
                }
                let w0_rx_lanes: Vec<usize> = (0..n_rx_lanes).step_by(host_cores).collect();
                let st = run_worker(
                    0,
                    cpu as usize,
                    w0_rx_lanes,
                    0,
                    tx_per_worker.min(n_tx_lanes),
                    w0_qps,
                    Arc::clone(&mica),
                    Arc::clone(&part_keys),
                );
                for h in handles {
                    let _ = h.join();
                }
                st
            });

            if args.mode == Mode::Direct {
                let card_ip = args.card.split(':').next().unwrap_or("10.10.0.2");
                if let Ok(addr) = format!("{card_ip}:7552").parse() {
                    if let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = writeln!(s, "DETACH");
                        let _ = s.flush();
                        let mut resp = String::new();
                        let _ = BufReader::new(s).read_line(&mut resp);
                    }
                }
            }
            let now_end = rdtsc_after_loads();
            stats.dt_s = now_end.saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
            println!(
                "MRV281_HOST_DONE {}",
                stats.to_json(tsc_hz, &numa_str, mica_mem_bytes, mica_hugetlb)
            );
            Ok(())
        })?;

        Ok(())
    }
}
