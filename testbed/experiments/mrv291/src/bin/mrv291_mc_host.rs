//! MRV-291 Host-Side Unmodified Upstream `Memcached 1.6.45` Server on `saturn` (Raw Ethernet Base).
//!
//! Runs 100% unmodified upstream Memcached 1.6.45 (`github.com/memcached/memcached`, `git diff == 0`)
//! via `libmrv206_mc.a` (`proto_bin.c`, Murmur3, `assoc.c`, `slabs.c`, `items.c` segmented LRU, CAS)
//! across BOTH:
//! - `--mode direct`: MRV-282..285 + MRV-290 raw-Ethernet base (0 RoCEv2, 0 software ICRC,
//!   `R2`/`R4` batched `prod_idx`, zero-copy RX into `mrv206_mc_exec_tid`, batch-deferred `MOVDIR64B`
//!   into zero-writeback `SG2` BAR4 rings, bidirectional explicit credit)
//! - `--mode sdp`:    Fair apples-to-apples `Stock DPDK` VF (`rx_poll_mem=1`, compact pool,
//!   in-place zero-copy `mbuf`, identical `mrv206_mc_exec_tid`).

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv291_mc_host runs on the x86_64 host");
    std::process::exit(2);
}

#[cfg(target_arch = "x86_64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::error::Error;
    use std::ffi::CStr;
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
        BAR4_TOTAL_RING_BYTES, CTRL_BAR4_STRIDE, CTRL_CARD_ACK_GEN, CTRL_CARD_CORES,
        CTRL_CARD_TX_CORES, CTRL_HOST_READY_GEN, CTRL_RX_ZONE_IOVA, MAX_DRAIN, RX_ZONE_BYTES,
        SDP_HDR_LEN, SDP_MBUF_BUF_SIZE, SDP_MTU, SDP_UDP_DST_PORT,
    };
    use mrv206::{
        MC_CMD_GET, MC_CMD_SET, MC_STATUS_ENOENT, MC_STATUS_OK, build_mc_set_udp,
    };
    use mrv279::zc::{CTRL_HOST_BAR4_LANES, CTRL_HOST_RX_LANES, CTRL_ZC_LINES};
    use mrv291::{
        Aligned64, Aligned192, CTRL_BAR4_SLOTS_CAP, CTRL_CREDIT_STRIDE, CTRL_RX_RING_SLOTS,
        CTRL_RX_SLOT_SHIFT, DEFAULT_CREDIT_STRIDE, MAX_LANES, MRV291_HOST_CTRL_PORT,
        bar4_rx_cons_offset, credit_crossed_stride, effective_bar4_ring_slots,
        effective_rx_slots_m291, load_bar4_cons_m291, load_prod_idx_m291, mc_sz_cls_for_pay_len,
        pack_mc_rx_meta, pack_raw_tail, ring_avail_space, rx_ring_offset_m291, unpack_mc_rx_meta,
    };
    use testbed::lease::Lease;
    use testbed::mmio::{has_movdir64b, movdir64b, sfence};
    use testbed::rt::{PageFaults, lock_all_memory};
    use testbed::swap_macs;

    const CTRL_CPU: usize = 60;
    const MRV206_MC_MAX_IOVS: usize = 8;
    const MRV206_MC_MAX_UDP_DGRAMS: usize = 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct McReply {
        udp_hdrs: [[u8; 8]; MRV206_MC_MAX_UDP_DGRAMS],
        udp_dgram_cnt: u32,
        iov: [libc::iovec; MRV206_MC_MAX_IOVS],
        iovcnt: u32,
        bin_len: u32,
        total_len: u32,
        status: u16,
        opcode: u8,
        _pad: u8,
    }
    impl Default for McReply {
        fn default() -> Self {
            unsafe { std::mem::zeroed() }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct McStats {
        get_cmds: u64,
        get_hits: u64,
        get_misses: u64,
        set_cmds: u64,
        delete_hits: u64,
        delete_misses: u64,
        evictions: u64,
        reclaimed: u64,
        curr_items: u64,
        total_items: u64,
        bytes_stored: u64,
        bytes_read: u64,
        bytes_written: u64,
        hashpower: u32,
        maxbytes_mib: u32,
    }

    unsafe extern "C" {
        fn mrv206_mc_init_mt(maxbytes: usize, hashpower: u32, maint_cpu: i32, n_threads: i32) -> i32;
        fn mrv206_mc_exec_tid(tid: i32, udp_req: *const u8, udp_req_len: usize, out: *mut McReply) -> i32;
        fn mrv206_mc_release_tid(tid: i32);
        fn mrv206_mc_tick_clock();
        fn mrv206_mc_get_stats(st: *mut McStats);
        fn mrv206_mc_reset_stats();
        fn mrv206_mc_shutdown();
        fn mrv206_mc_version() -> *const libc::c_char;
    }

    #[inline(always)]
    fn copy_mc_reply_single(reply: &McReply, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&reply.udp_hdrs[0]);
        let mut off = 8usize;
        for i in 0..(reply.iovcnt as usize) {
            let len = reply.iov[i].iov_len;
            if len > 0 {
                let src = unsafe { std::slice::from_raw_parts(reply.iov[i].iov_base.cast::<u8>(), len) };
                dst[off..off + len].copy_from_slice(src);
                off += len;
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Direct,
        Sdp,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum SdpArch {
        BatchEnd,
        PerThreadB1,
        MpscAgg,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum McProfile {
        V8,
        V128,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum OnOff {
        Off,
        On,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Mode::Direct)]
        mode: Mode,
        #[arg(long, value_enum, default_value_t = McProfile::V8)]
        mc_profile: McProfile,
        #[arg(long, value_enum, default_value_t = OnOff::On)]
        bidir_credit: OnOff,
        #[arg(long, default_value_t = DEFAULT_CREDIT_STRIDE)]
        credit_stride: u64,
        #[arg(long, default_value_t = 0)]
        rx_ring_slots: usize,
        #[arg(long, default_value_t = 0)]
        bar4_slots_cap: usize,
        #[arg(long, default_value_t = 65_536)]
        num_keys: usize,
        #[arg(long, default_value_t = 256)]
        mc_mem_mb: usize,
        #[arg(long, default_value_t = 18)]
        mc_hashpower: u32,
        #[arg(long, default_value = "10.10.0.2:7526")]
        card: String,
        #[arg(long, default_value = "10.10.0.2:7563")]
        card_sync: String,
        #[arg(long, default_value = "127.0.0.1:7565")]
        ctrl: String,
        #[arg(long, default_value = "/sys/bus/pci/devices/0000:99:00.0/resource4")]
        bar4: String,
        #[arg(long, default_value_t = 1)]
        host_cores: usize,
        #[arg(long, default_value_t = 1)]
        sdp_queues: u16,
        #[arg(long, default_value_t = 1024)]
        sdp_rx_desc: u16,
        #[arg(long, default_value_t = 2048)]
        sdp_tx_desc: u16,
        #[arg(long, default_value_t = 208)]
        sdp_pay_bytes: usize,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pmu: bool,
        #[arg(long, value_enum, default_value_t = SdpArch::BatchEnd)]
        sdp_arch: SdpArch,
        #[arg(long, default_value_t = 1)]
        agg_cores: usize,
        #[arg(long)]
        immediate_push: bool,
    }

    fn populate_memcached(prof: McProfile, num_keys: usize) -> Result<(), Box<dyn Error>> {
        let vlen = match prof {
            McProfile::V8 => 8usize,
            McProfile::V128 => 128usize,
        };
        let mut req = [0u8; 512];
        let mut reply = McReply::default();
        for k in 0..num_keys {
            let n = build_mc_set_udp((k & 0xffff) as u16, (k as u32) | 1, k as u64, 1, vlen, &mut req);
            let rc = unsafe { mrv206_mc_exec_tid(0, req.as_ptr(), n, &mut reply) };
            unsafe { mrv206_mc_release_tid(0) };
            if rc != 0 || reply.status != MC_STATUS_OK {
                return Err(format!("populate_memcached failed k={k} rc={rc} st={}", reply.status).into());
            }
        }
        unsafe { mrv206_mc_reset_stats() };
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Embedded 100% Non-Multiplexed Host Core + Socket-1 Uncore PMU
    // -------------------------------------------------------------------------
    const SOCKET1_UNCORE_CPU: i32 = 32;
    const REF_HZ: f64 = 2.2e9;
    const PERF_TYPE_HARDWARE: u32 = 0;
    const PERF_TYPE_HW_CACHE: u32 = 3;
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const PERF_COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;
    const PERF_COUNT_HW_BRANCH_MISSES: u64 = 5;
    const PERF_COUNT_HW_REF_CPU_CYCLES: u64 = 9;
    const CORE_LLC_LOADS: u64 = 2;
    const CORE_LLC_LOAD_MISSES: u64 = 2 | (1 << 16);
    const CORE_DTLB_LOAD_MISSES: u64 = 3 | (1 << 16);
    const CHA_TOR_INSERTS_IA_WCILF: u64 = 0x00c8_67ff_0000_0135;
    const CHA_TOR_INSERTS_IO_HIT_ITOM: u64 = 0x00cc_43fd_0000_0435;
    const CHA_TOR_INSERTS_IO_MISS_ITOM: u64 = 0x00cc_43fe_0000_0435;
    const IIO_TXN_REQ_BY_CPU_MEM_WRITE: u64 = 0x0007_0ff0_0000_01c1;
    const IIO_DATA_REQ_OF_CPU_MEM_WRITE: u64 = 0x0007_0ff0_0000_0184;
    const IIO_DATA_REQ_OF_CPU_MEM_READ: u64 = 0x0007_0ff0_0000_0484;
    const IMC_CAS_COUNT_READ: u64 = 0xcf05;
    const IMC_CAS_COUNT_WRITE: u64 = 0xf005;
    const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
    const PERF_ATTR_FLAG_DISABLED: u64 = 1 << 0;
    const PERF_EVENT_IOC_ENABLE: libc::c_ulong = 0x2400;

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
        enabled: u64,
        running: u64,
    }
    impl Sample {
        fn delta(self, o: Self) -> Self {
            Self {
                val: self.val.saturating_sub(o.val),
                enabled: self.enabled.saturating_sub(o.enabled),
                running: self.running.saturating_sub(o.running),
            }
        }
        fn pct(self) -> f64 {
            if self.enabled == 0 { 100.0 } else { (self.running as f64 / self.enabled as f64) * 100.0 }
        }
    }

    struct PerfCounter(RawFd);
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
                libc::syscall(libc::SYS_perf_event_open, &raw const attr, -1i32 as libc::pid_t, cpu as libc::c_int, -1i32 as libc::c_int, 0 as libc::c_ulong)
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            unsafe { libc::ioctl(fd as RawFd, PERF_EVENT_IOC_ENABLE, 0) };
            Ok(Self(fd as RawFd))
        }
        fn read(&self) -> Sample {
            let mut buf = [0u64; 3];
            let n = unsafe { libc::read(self.0, buf.as_mut_ptr().cast::<libc::c_void>(), size_of::<[u64; 3]>()) };
            if n == size_of::<[u64; 3]>() as isize {
                Sample { val: buf[0], enabled: buf[1], running: buf[2] }
            } else {
                Sample::default()
            }
        }
    }
    impl Drop for PerfCounter {
        fn drop(&mut self) {
            unsafe { libc::close(self.0) };
        }
    }

    fn pmu_types(prefix: &str) -> Vec<u32> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir("/sys/bus/event_source/devices") {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                if name.starts_with(prefix) {
                    if let Ok(s) = fs::read_to_string(ent.path().join("type")) {
                        if let Ok(t) = s.trim().parse::<u32>() {
                            out.push(t);
                        }
                    }
                }
            }
        }
        out.sort_unstable();
        out
    }

    struct HostPmu {
        core_cpus: Vec<i32>,
        core: Vec<(PerfCounter, PerfCounter, PerfCounter, PerfCounter, PerfCounter, PerfCounter, PerfCounter, PerfCounter)>,
        cha_wcilf: Vec<PerfCounter>,
        cha_hit: Vec<PerfCounter>,
        cha_miss: Vec<PerfCounter>,
        iio_wr_txn: Vec<PerfCounter>,
        iio_wr_data: Vec<PerfCounter>,
        iio_rd_data: Vec<PerfCounter>,
        imc_rd: Vec<PerfCounter>,
        imc_wr: Vec<PerfCounter>,
    }

    struct PmuSnap {
        core: Vec<[Sample; 8]>,
        cha_wcilf: Vec<Sample>,
        cha_hit: Vec<Sample>,
        cha_miss: Vec<Sample>,
        iio_wr_txn: Vec<Sample>,
        iio_wr_data: Vec<Sample>,
        iio_rd_data: Vec<Sample>,
        imc_rd: Vec<Sample>,
        imc_wr: Vec<Sample>,
    }

    impl HostPmu {
        fn open(base_cpu: i32, host_cores: usize) -> Result<Self, Box<dyn Error>> {
            let mut core_cpus = Vec::with_capacity(host_cores);
            let mut core = Vec::with_capacity(host_cores);
            for w in 0..host_cores {
                let c = base_cpu + (w as i32);
                core_cpus.push(c);
                core.push((
                    PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_CPU_CYCLES, c)?,
                    PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_INSTRUCTIONS, c)?,
                    PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_REF_CPU_CYCLES, c)?,
                    PerfCounter::open(PERF_TYPE_HW_CACHE, CORE_LLC_LOADS, c)?,
                    PerfCounter::open(PERF_TYPE_HW_CACHE, CORE_LLC_LOAD_MISSES, c)?,
                    PerfCounter::open(PERF_TYPE_HW_CACHE, CORE_DTLB_LOAD_MISSES, c)?,
                    PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_BRANCH_INSTRUCTIONS, c)?,
                    PerfCounter::open(PERF_TYPE_HARDWARE, PERF_COUNT_HW_BRANCH_MISSES, c)?,
                ));
            }
            let open_multi = |prefix: &str, cfg: u64| -> Vec<PerfCounter> {
                pmu_types(prefix).into_iter().filter_map(|t| PerfCounter::open(t, cfg, SOCKET1_UNCORE_CPU).ok()).collect()
            };
            Ok(Self {
                core_cpus,
                core,
                cha_wcilf: open_multi("uncore_cha_", CHA_TOR_INSERTS_IA_WCILF),
                cha_hit: open_multi("uncore_cha_", CHA_TOR_INSERTS_IO_HIT_ITOM),
                cha_miss: open_multi("uncore_cha_", CHA_TOR_INSERTS_IO_MISS_ITOM),
                iio_wr_txn: open_multi("uncore_iio_", IIO_TXN_REQ_BY_CPU_MEM_WRITE),
                iio_wr_data: open_multi("uncore_iio_", IIO_DATA_REQ_OF_CPU_MEM_WRITE),
                iio_rd_data: open_multi("uncore_iio_", IIO_DATA_REQ_OF_CPU_MEM_READ),
                imc_rd: open_multi("uncore_imc_", IMC_CAS_COUNT_READ),
                imc_wr: open_multi("uncore_imc_", IMC_CAS_COUNT_WRITE),
            })
        }
        fn snapshot(&self) -> PmuSnap {
            let rd_v = |v: &[PerfCounter]| v.iter().map(|c| c.read()).collect();
            PmuSnap {
                core: self.core.iter().map(|t| [t.0.read(), t.1.read(), t.2.read(), t.3.read(), t.4.read(), t.5.read(), t.6.read(), t.7.read()]).collect(),
                cha_wcilf: rd_v(&self.cha_wcilf),
                cha_hit: rd_v(&self.cha_hit),
                cha_miss: rd_v(&self.cha_miss),
                iio_wr_txn: rd_v(&self.iio_wr_txn),
                iio_wr_data: rd_v(&self.iio_wr_data),
                iio_rd_data: rd_v(&self.iio_rd_data),
                imc_rd: rd_v(&self.imc_rd),
                imc_wr: rd_v(&self.imc_wr),
            }
        }
    }

    fn sum_d(a: &[Sample], b: &[Sample], min_pct: &mut f64) -> u64 {
        let mut s = 0u64;
        for (x, y) in a.iter().zip(b.iter()) {
            let d = y.delta(*x);
            let p = d.pct();
            if p < *min_pct {
                *min_pct = p;
            }
            s = s.saturating_add(d.val);
        }
        s
    }

    fn format_host_pmu(pmu: &HostPmu, s0: &PmuSnap, s1: &PmuSnap, wall_s: f64, rpcs: u64) -> String {
        let mut min_pct = 100.0f64;
        let (mut tot_cyc, mut tot_inst, mut tot_ref) = (0u64, 0u64, 0u64);
        let (mut tot_llc, mut tot_llcm, mut tot_dtlb, mut tot_br, mut tot_brm) = (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut min_ghz = 99.0f64;
        for w in 0..pmu.core_cpus.len() {
            let mut ds = [Sample::default(); 8];
            for k in 0..8 {
                ds[k] = s1.core[w][k].delta(s0.core[w][k]);
                let p = ds[k].pct();
                if p < min_pct {
                    min_pct = p;
                }
            }
            tot_cyc += ds[0].val;
            tot_inst += ds[1].val;
            tot_ref += ds[2].val;
            tot_llc += ds[3].val;
            tot_llcm += ds[4].val;
            tot_dtlb += ds[5].val;
            tot_br += ds[6].val;
            tot_brm += ds[7].val;
            if ds[2].val > 0 {
                let g = (ds[0].val as f64 / ds[2].val as f64) * (REF_HZ / 1e9);
                if g < min_ghz {
                    min_ghz = g;
                }
            }
        }
        if min_ghz > 50.0 {
            min_ghz = 0.0;
        }
        let wcilf = sum_d(&s0.cha_wcilf, &s1.cha_wcilf, &mut min_pct);
        let hit = sum_d(&s0.cha_hit, &s1.cha_hit, &mut min_pct);
        let miss = sum_d(&s0.cha_miss, &s1.cha_miss, &mut min_pct);
        let iio_wt = sum_d(&s0.iio_wr_txn, &s1.iio_wr_txn, &mut min_pct);
        let iio_wd = sum_d(&s0.iio_wr_data, &s1.iio_wr_data, &mut min_pct);
        let iio_rd = sum_d(&s0.iio_rd_data, &s1.iio_rd_data, &mut min_pct);
        let imc_r = sum_d(&s0.imc_rd, &s1.imc_rd, &mut min_pct);
        let imc_w = sum_d(&s0.imc_wr, &s1.imc_wr, &mut min_pct);
        let div = rpcs.max(1) as f64;
        let ipc = if tot_cyc > 0 { tot_inst as f64 / tot_cyc as f64 } else { 0.0 };
        let avg_ghz = if tot_ref > 0 { (tot_cyc as f64 / tot_ref as f64) * (REF_HZ / 1e9) } else { 0.0 };
        let ddio_pct = if hit + miss > 0 { 100.0 * hit as f64 / (hit + miss) as f64 } else { 100.0 };
        let imc_gbps = if wall_s > 0.0 { ((imc_r + imc_w) as f64 * 64.0) / wall_s / 1e9 } else { 0.0 };
        format!(
            "{{\"min_running_pct\":{:.2},\"avg_ghz\":{:.3},\"min_ghz\":{:.3},\"ipc\":{:.3},\
             \"cyc_per_op\":{:.2},\"inst_per_op\":{:.2},\"llc_loads_per_op\":{:.4},\
             \"llc_miss_per_op\":{:.4},\"dtlb_miss_per_op\":{:.4},\"br_per_op\":{:.2},\
             \"br_miss_per_op\":{:.4},\"wcilf_per_op\":{:.4},\"ddio_hit_pct\":{:.2},\
             \"iio_wr_txn_per_op\":{:.4},\"iio_wr_64b_per_op\":{:.4},\"iio_rd_64b_per_op\":{:.4},\
             \"imc_gbps\":{:.3}}}",
            min_pct, avg_ghz, min_ghz, ipc,
            tot_cyc as f64 / div, tot_inst as f64 / div, tot_llc as f64 / div,
            tot_llcm as f64 / div, tot_dtlb as f64 / div, tot_br as f64 / div,
            tot_brm as f64 / div, wcilf as f64 / div, ddio_pct,
            iio_wt as f64 / div, (iio_wd as f64 / 16.0) / div, (iio_rd as f64 / 16.0) / div,
            imc_gbps
        )
    }

    #[derive(Clone, Default)]
    struct HostStats {
        t_reset_tsc: u64,
        dt_s: f64,
        rx_rpcs: u64,
        tx_rpcs: u64,
        get_rpcs: u64,
        set_rpcs: u64,
        mc_misses: u64,
        mc_errors: u64,
        bad: u64,
        torn: u64,
        tx_drops: u64,
        tx_doorbells: u64,
        bar4_lines_written: u64,
        host_tx_credit_stalls: u64,
        host_rx_credit_writes: u64,
        bar4_credit_reloads: u64,
        empty_polls: u64,
        busy_polls: u64,
        busy_tsc: u64,
        page_faults: u64,
        minor_pf: u64,
        major_pf: u64,
        mc_stats: McStats,
        pmu_json: String,
    }

    impl HostStats {
        fn reset(&mut self, now_tsc: u64) {
            *self = Self::default();
            self.t_reset_tsc = now_tsc;
            self.pmu_json = "null".to_string();
        }
        fn add_from(&mut self, o: &Self) {
            self.rx_rpcs += o.rx_rpcs;
            self.tx_rpcs += o.tx_rpcs;
            self.get_rpcs += o.get_rpcs;
            self.set_rpcs += o.set_rpcs;
            self.mc_misses += o.mc_misses;
            self.mc_errors += o.mc_errors;
            self.bad += o.bad;
            self.torn += o.torn;
            self.tx_drops += o.tx_drops;
            self.tx_doorbells += o.tx_doorbells;
            self.bar4_lines_written += o.bar4_lines_written;
            self.host_tx_credit_stalls += o.host_tx_credit_stalls;
            self.host_rx_credit_writes += o.host_rx_credit_writes;
            self.bar4_credit_reloads += o.bar4_credit_reloads;
            self.empty_polls += o.empty_polls;
            self.busy_polls += o.busy_polls;
            self.busy_tsc += o.busy_tsc;
        }
        fn to_json(&self, tsc_hz: f64, host_cores: usize, mc_ver: &str) -> String {
            let mrps = if self.dt_s > 0.0 { self.tx_rpcs as f64 / self.dt_s / 1e6 } else { 0.0 };
            let busy_ns = if self.tx_rpcs > 0 && tsc_hz > 0.0 {
                (self.busy_tsc as f64 / tsc_hz) * 1e9 / (self.tx_rpcs as f64)
            } else {
                0.0
            };
            let busy_pct = if self.dt_s > 0.0 && tsc_hz > 0.0 {
                100.0 * (self.busy_tsc as f64 / tsc_hz) / (self.dt_s * host_cores as f64)
            } else {
                0.0
            };
            let ms = &self.mc_stats;
            let avg_tx_b = if self.tx_doorbells > 0 {
                self.tx_rpcs as f64 / self.tx_doorbells as f64
            } else {
                0.0
            };
            format!(
                "{{\"mc_version\":\"{}\",\"dt_s\":{:.6},\"rx_rpcs\":{},\"tx_rpcs\":{},\"mrps\":{:.6},\
                 \"get_rpcs\":{},\"set_rpcs\":{},\"mc_misses\":{},\"mc_errors\":{},\
                 \"bad\":{},\"torn\":{},\"tx_drops\":{},\"tx_doorbells\":{},\"avg_tx_b\":{:.3},\"bar4_lines\":{},\
                 \"host_tx_credit_stalls\":{},\"host_rx_credit_writes\":{},\"bar4_credit_reloads\":{},\
                 \"empty_polls\":{},\"busy_polls\":{},\"busy_ns_per_req\":{:.2},\"active_busy_pct\":{:.2},\
                 \"page_faults\":{},\"minor_pf\":{},\"major_pf\":{},\
                 \"mc_stats\":{{\"get_cmds\":{},\"get_hits\":{},\"get_misses\":{},\"set_cmds\":{},\
                 \"evictions\":{},\"curr_items\":{}}},\"pmu\":{}}}",
                mc_ver, self.dt_s, self.rx_rpcs, self.tx_rpcs, mrps,
                self.get_rpcs, self.set_rpcs, self.mc_misses, self.mc_errors,
                self.bad, self.torn, self.tx_drops, self.tx_doorbells, avg_tx_b, self.bar4_lines_written,
                self.host_tx_credit_stalls, self.host_rx_credit_writes, self.bar4_credit_reloads,
                self.empty_polls, self.busy_polls, busy_ns, busy_pct,
                self.page_faults, self.minor_pf, self.major_pf,
                ms.get_cmds, ms.get_hits, ms.get_misses, ms.set_cmds, ms.evictions, ms.curr_items,
                self.pmu_json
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
        reset_prof: Mutex<Option<McProfile>>,
        snap: Mutex<HostStats>,
        agg_tx_doorbells: AtomicU64,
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
                reset_prof: Mutex::new(None),
                snap: Mutex::new(HostStats::default()),
                agg_tx_doorbells: AtomicU64::new(0),
            }
        }
        fn call(&self, cmd: u64, prof: Option<McProfile>) -> Option<HostStats> {
            let _g = self.cmd_lock.lock().unwrap();
            *self.reset_prof.lock().unwrap() = prof;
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

    #[repr(align(64))]
    struct CachePadded<T>(T);

    struct SpinLock<T> {
        locked: CachePadded<AtomicBool>,
        val: std::cell::UnsafeCell<T>,
    }
    unsafe impl<T: Send> Sync for SpinLock<T> {}
    unsafe impl<T: Send> Send for SpinLock<T> {}
    impl<T> SpinLock<T> {
        fn new(v: T) -> Self {
            Self {
                locked: CachePadded(AtomicBool::new(false)),
                val: std::cell::UnsafeCell::new(v),
            }
        }
        #[inline(always)]
        fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
            while self.locked.0.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                while self.locked.0.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            }
            let r = f(unsafe { &mut *self.val.get() });
            self.locked.0.store(false, Ordering::Release);
            r
        }
    }

    struct SpscRing<T, const N: usize> {
        head: CachePadded<AtomicUsize>,
        tail: CachePadded<AtomicUsize>,
        buf: Box<[std::cell::UnsafeCell<std::mem::MaybeUninit<T>>]>,
    }
    unsafe impl<T: Send, const N: usize> Sync for SpscRing<T, N> {}
    unsafe impl<T: Send, const N: usize> Send for SpscRing<T, N> {}
    impl<T, const N: usize> SpscRing<T, N> {
        fn new() -> Self {
            debug_assert!(N.is_power_of_two());
            let mut v = Vec::with_capacity(N);
            for _ in 0..N {
                v.push(std::cell::UnsafeCell::new(std::mem::MaybeUninit::uninit()));
            }
            Self {
                head: CachePadded(AtomicUsize::new(0)),
                tail: CachePadded(AtomicUsize::new(0)),
                buf: v.into_boxed_slice(),
            }
        }
        #[inline(always)]
        fn try_push(&self, item: T) -> Result<(), T> {
            let h = self.head.0.load(Ordering::Relaxed);
            let t = self.tail.0.load(Ordering::Acquire);
            if h.wrapping_sub(t) >= N {
                return Err(item);
            }
            unsafe { (*self.buf[h & (N - 1)].get()).write(item) };
            self.head.0.store(h.wrapping_add(1), Ordering::Release);
            Ok(())
        }
        #[inline(always)]
        fn try_pop(&self) -> Option<T> {
            let t = self.tail.0.load(Ordering::Relaxed);
            let h = self.head.0.load(Ordering::Acquire);
            if h == t {
                return None;
            }
            let item = unsafe { (*self.buf[t & (N - 1)].get()).assume_init_read() };
            self.tail.0.store(t.wrapping_add(1), Ordering::Release);
            Some(item)
        }
    }
    impl<T, const N: usize> Drop for SpscRing<T, N> {
        fn drop(&mut self) {
            while self.try_pop().is_some() {}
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
        let mut buf = [0u8; 128 * 1024];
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

    #[inline(always)]
    unsafe fn report_rx_cons_bar4(bar_base: *mut u8, lane: usize, cons_idx: u64) {
        let mut cell = Aligned64([0u8; 64]);
        cell.0[0..8].copy_from_slice(&cons_idx.to_le_bytes());
        unsafe {
            movdir64b(bar_base.add(bar4_rx_cons_offset(lane)), &cell);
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
        let bidir_credit = args.bidir_credit == OnOff::On;

        let (eal, _) = Eal::init(eal_args)?;
        let tsc_hz = eal.tsc_hz() as f64;
        let cpu = unsafe { libc::sched_getcpu() };
        let socket = Port::socket_of(&eal, 0);

        let n_sdp_q = if args.mode == Mode::Sdp { args.sdp_queues.max(1) } else { 1 };
        let host_cores = if args.mode == Mode::Sdp && args.sdp_arch == SdpArch::BatchEnd {
            args.host_cores.clamp(1, n_sdp_q as usize)
        } else {
            args.host_cores.clamp(1, MAX_LANES)
        };
        let agg_cores = if args.mode == Mode::Sdp && args.sdp_arch == SdpArch::MpscAgg {
            args.agg_cores.clamp(1, n_sdp_q as usize)
        } else {
            0
        };

        let mc_rc = unsafe {
            mrv206_mc_init_mt(args.mc_mem_mb * 1024 * 1024, args.mc_hashpower, CTRL_CPU as i32, host_cores as i32)
        };
        if mc_rc != 0 {
            return Err(format!("mrv206_mc_init_mt failed rc={mc_rc}").into());
        }
        let mc_ver = unsafe { CStr::from_ptr(mrv206_mc_version()).to_string_lossy().into_owned() };
        // Pre-warm slab classes, replacement pages, tick clock, and all worker tids BEFORE mlockall!
        for p in [McProfile::V128, McProfile::V128, McProfile::V8, McProfile::V8, args.mc_profile] {
            populate_memcached(p, args.num_keys)?;
        }
        unsafe { mrv206_mc_tick_clock() };
        {
            let mut warm_req = [0u8; 64];
            let mut warm_rep = McReply::default();
            let mut kbuf = [0u8; 16];
            kbuf.copy_from_slice(b"k000000000000000");
            warm_req[4..6].copy_from_slice(&1u16.to_be_bytes());
            warm_req[8] = 0x80;
            warm_req[9] = MC_CMD_GET;
            warm_req[10..12].copy_from_slice(&16u16.to_be_bytes());
            warm_req[16..20].copy_from_slice(&16u32.to_be_bytes());
            warm_req[32..48].copy_from_slice(&kbuf);
            for tid in 0..host_cores {
                let _ = unsafe { mrv206_mc_exec_tid(tid as i32, warm_req.as_ptr(), 48, &mut warm_rep) };
                unsafe { mrv206_mc_release_tid(tid as i32) };
            }
        }
        std::thread::sleep(Duration::from_millis(if host_cores == 1 { 1100 } else { 80 }));
        unsafe { mrv206_mc_tick_clock() };
        if host_cores == 1 {
            std::thread::sleep(Duration::from_millis(120));
            unsafe { mrv206_mc_tick_clock() };
        }
        let rx_desc = if args.mode == Mode::Sdp { args.sdp_rx_desc } else { 2048 };
        let tx_desc = if args.mode == Mode::Sdp { args.sdp_tx_desc } else { 2048 };
        let rx_pool_sz: u32 = if args.mode == Mode::Sdp {
            let extra = if args.sdp_arch == SdpArch::MpscAgg { (host_cores as u32) * 512 } else { 0 };
            ((n_sdp_q as u32) * (rx_desc as u32 + 512) + extra + 1023).max(4095)
        } else {
            8192
        };
        let rx_pool = Mempool::new_with_buf_size(&eal, "m291_mc_rx", rx_pool_sz, SDP_MBUF_BUF_SIZE, socket)?;
        let mut port = Port::start_with_opts_rss(&eal, 0, &rx_pool, n_sdp_q, rx_desc, tx_desc, Some(SDP_MTU), false)?;
        let _ = port.promiscuous();
        let (_eth_stats, mut all_qps) = port.split_queues();

        let _lease_guard = if args.mode == Mode::Direct { Some(Lease::acquire(&args.card)?) } else { None };
        let bar4_slot = _lease_guard.as_ref().map(|l| l.map_slot(&args.bar4)).transpose()?;

        let (zc_lines_eff, bar4_stride_eff, rx_slot_shift): (usize, usize, usize) = match args.mc_profile {
            McProfile::V8 => (1, 128, 7),    // 128 B RX slot fits both get8 (56B) & set8 (72B); 1 x 64 B BAR4 TX!
            McProfile::V128 => (3, 256, 8),  // 256 B RX slot fits set128 (192B); 3 x 64 B BAR4 TX (get128 164B)!
        };

        let mut n_rx_lanes: usize = n_sdp_q as usize;
        let mut n_tx_lanes: usize = n_sdp_q as usize;
        let mut rx_ring_slots: usize = effective_rx_slots_m291(args.rx_ring_slots, rx_slot_shift);
        let mut credit_stride: u64 = args.credit_stride.clamp(16, 1024);
        let mut bar4_slots_cap: usize = args.bar4_slots_cap;

        let rx_zone = if args.mode == Mode::Direct {
            let rz = Memzone::reserve_contiguous(&eal, "m291_mc_rxz", RX_ZONE_BYTES, socket, 8 * 1024 * 1024)?;
            unsafe { std::ptr::write_bytes(rz.as_ptr(), 0, RX_ZONE_BYTES) };
            let slot = bar4_slot.as_ref().unwrap();
            let n_card_rx = (slot.read_u64(CTRL_CARD_CORES) as usize).clamp(1, MAX_LANES);
            let n_card_tx = (slot.read_u64(CTRL_CARD_TX_CORES) as usize).clamp(1, MAX_LANES);
            let c_slots = slot.read_u64(CTRL_RX_RING_SLOTS) as usize;
            let c_stride = slot.read_u64(CTRL_CREDIT_STRIDE);
            let c_b4cap = slot.read_u64(CTRL_BAR4_SLOTS_CAP) as usize;
            if c_slots > 0 {
                rx_ring_slots = effective_rx_slots_m291(c_slots, rx_slot_shift);
            }
            if c_stride >= 16 {
                credit_stride = c_stride;
            }
            if c_b4cap > 0 {
                bar4_slots_cap = c_b4cap;
            }
            n_rx_lanes = n_card_rx.max(host_cores);
            n_tx_lanes = host_cores.max(n_card_tx);
            if !matches!(n_rx_lanes, 1 | 2 | 4 | 8 | 16)
                || !matches!(n_tx_lanes, 1 | 2 | 4 | 8 | 16)
                || (n_rx_lanes % host_cores) != 0
                || (n_tx_lanes % host_cores) != 0
            {
                return Err(format!("invalid topology: rx={n_card_rx} H={host_cores} tx={n_card_tx}").into());
            }
            let run_gen = ((std::process::id() as u64) << 16) | (rdtsc_after_loads() & 0xffff) | 1;
            slot.write_u64(CTRL_RX_ZONE_IOVA, rz.iova());
            slot.write_u64(CTRL_BAR4_STRIDE, bar4_stride_eff as u64);
            slot.write_u64(CTRL_ZC_LINES, zc_lines_eff as u64);
            slot.write_u64(CTRL_RX_SLOT_SHIFT, rx_slot_shift as u64);
            slot.write_u64(CTRL_HOST_RX_LANES, n_rx_lanes as u64);
            slot.write_u64(CTRL_HOST_BAR4_LANES, n_tx_lanes as u64);
            sfence();
            slot.write_u64(CTRL_HOST_READY_GEN, run_gen);
            sfence();
            let t0 = Instant::now();
            while slot.read_u64(CTRL_CARD_ACK_GEN) != run_gen {
                if slot.lease().check().is_err() || t0.elapsed() > Duration::from_secs(5) {
                    return Err("card handshake failed/timeout".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Some(rz)
        } else {
            None
        };

        let rx_zone_ptr: *mut u8 = rx_zone.as_ref().map_or(std::ptr::null_mut(), |rz| rz.as_ptr());
        let host_pmu = if args.pmu { Some(HostPmu::open(cpu, host_cores)?) } else { None };
        let _ = lock_all_memory();
        prefault_stack();

        let coord = Arc::new(Coord::new());
        {
            let c = Arc::clone(&coord);
            ctrlc::set_handler(move || c.quit.store(true, Ordering::Relaxed))?;
        }
        let ctrl_addr = if args.ctrl.is_empty() {
            format!("127.0.0.1:{MRV291_HOST_CTRL_PORT}")
        } else {
            args.ctrl.clone()
        };
        let listener = TcpListener::bind(&ctrl_addr)?;
        listener.set_nonblocking(true)?;

        let bar4_base_usize = bar4_slot.as_ref().map_or(0usize, |s| s.as_ptr() as usize);
        let rx_zone_usize = rx_zone_ptr as usize;
        let lease_ref = _lease_guard.as_ref();
        let rx_slot_mask = rx_ring_slots - 1;
        let phys_bar4_slots = (BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1)) / bar4_stride_eff;
        let bar4_ring_slots = effective_bar4_ring_slots(phys_bar4_slots, bar4_slots_cap);
        let bar4_ring_mask = bar4_ring_slots - 1;
        let bar4_subring_bytes = BAR4_TOTAL_RING_BYTES / n_tx_lanes.max(1);
        let sdp_pay_bytes = args.sdp_pay_bytes;
        let sdp_tail_off = sdp_pay_bytes - 8;

        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let coord_srv = Arc::clone(&coord);
            let mc_ver_srv = mc_ver.clone();
            scope.spawn(move || {
                pin_thread(CTRL_CPU);
                prefault_stack();
                let mut rx_buf = [0u8; 256];
                let mut reply_buf = String::with_capacity(4096);
                let mut last_tick = Instant::now();
                while !coord_srv.quit.load(Ordering::Relaxed) {
                    if last_tick.elapsed() >= Duration::from_millis(500) {
                        unsafe { mrv206_mc_tick_clock() };
                        last_tick = Instant::now();
                    }
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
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
                                let mut it = line.trim().split_whitespace();
                                let cmd = it.next().unwrap_or("");
                                let arg1 = it.next();
                                reply_buf.clear();
                                match cmd {
                                    "PING" => reply_buf.push_str("{\"ok\":true}"),
                                    "RESET" => {
                                        let ok = coord_srv.call(1, None).is_some();
                                        reply_buf.push_str(if ok { "{\"ok\":true}" } else { "{\"ok\":false}" });
                                    }
                                    "RESET_TABLE" => {
                                        let prof = match arg1 {
                                            Some("v8") => Some(McProfile::V8),
                                            Some("v128") => Some(McProfile::V128),
                                            _ => None,
                                        };
                                        let ok = coord_srv.call(4, prof).is_some();
                                        reply_buf.push_str(if ok { "{\"ok\":true}" } else { "{\"ok\":false}" });
                                    }
                                    "STATS" => match coord_srv.call(2, None) {
                                        Some(st) => reply_buf.push_str(&st.to_json(tsc_hz, host_cores, &mc_ver_srv)),
                                        None => reply_buf.push_str("{\"err\":\"timeout\"}"),
                                    },
                                    "QUIT" => {
                                        match coord_srv.call(3, None) {
                                            Some(st) => reply_buf.push_str(&st.to_json(tsc_hz, host_cores, &mc_ver_srv)),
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
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(2)),
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });

            if let Some(p) = host_pmu.as_ref() {
                for _ in 0..4 {
                    let s0 = p.snapshot();
                    let s1 = p.snapshot();
                    let mut warm = HostStats::default();
                    warm.pmu_json = format_host_pmu(p, &s0, &s1, 0.001, 1);
                    std::hint::black_box(warm.to_json(tsc_hz, host_cores, &mc_ver));
                }
            }

            println!(
                "MRV291_MC_HOST READY mode={:?} mc_version={} profile={:?} cpu={} host_cores={} \
                 n_rx_lanes={} n_tx_lanes={} rx_slots={} bar4_slots={} zc_lines={} bar4_stride={} \
                 bidir_credit={} credit_stride={} pmu={}",
                args.mode, mc_ver, args.mc_profile, cpu, host_cores,
                n_rx_lanes, n_tx_lanes, rx_ring_slots, bar4_ring_slots, zc_lines_eff, bar4_stride_eff,
                bidir_credit, credit_stride, host_pmu.is_some()
            );
            let _ = std::io::stdout().flush();

            let shared_qps: Vec<Arc<SpinLock<dpdk::QueuePair<'_, '_>>>> = if args.mode == Mode::Sdp && args.sdp_arch == SdpArch::PerThreadB1 {
                all_qps.drain(..).map(|qp| Arc::new(SpinLock::new(qp))).collect()
            } else {
                Vec::new()
            };
            let mut agg_qps: Vec<Vec<dpdk::QueuePair<'_, '_>>> = (0..agg_cores).map(|_| Vec::new()).collect();
            let mut qps_per_worker: Vec<Vec<dpdk::QueuePair<'_, '_>>> = (0..host_cores).map(|_| Vec::new()).collect();
            if args.mode == Mode::Sdp && args.sdp_arch == SdpArch::MpscAgg {
                for (qi, qp) in all_qps.drain(..).enumerate() {
                    agg_qps[qi % agg_cores].push(qp);
                }
            } else {
                for (qi, qp) in all_qps.drain(..).enumerate() {
                    qps_per_worker[qi % host_cores].push(qp);
                }
            }
            let to_workers: Vec<Arc<SpscRing<dpdk::Mbuf<'_>, 1024>>> = if agg_cores > 0 {
                (0..host_cores).map(|_| Arc::new(SpscRing::new())).collect()
            } else {
                Vec::new()
            };
            let from_workers: Vec<Arc<SpscRing<dpdk::Mbuf<'_>, 1024>>> = if agg_cores > 0 {
                (0..host_cores).map(|_| Arc::new(SpscRing::new())).collect()
            } else {
                Vec::new()
            };
            let sdp_arch = args.sdp_arch;
            let immediate_push = args.immediate_push;

            let run_worker = |worker_idx: usize,
                              worker_cpu: usize,
                              my_rx_lanes: Vec<usize>,
                              tx_start: usize,
                              tx_end: usize,
                              mut my_qps: Vec<dpdk::QueuePair<'_, '_>>,
                              my_shared_qp: Option<Arc<SpinLock<dpdk::QueuePair<'_, '_>>>>|
             -> HostStats {
                prefault_stack();
                if worker_idx > 0 {
                    pin_thread(worker_cpu);
                    let t_warm = Instant::now();
                    let mut s_warm = worker_cpu as u64;
                    while t_warm.elapsed() < Duration::from_millis(1000) {
                        s_warm = spin_ramp_step(s_warm);
                    }
                    std::hint::black_box(s_warm);
                }

                let mc_tid = worker_idx as i32;
                let rx_zone_ptr = rx_zone_usize as *mut u8;
                let bar_base = bar4_base_usize as *mut u8;
                let mut stats = HostStats::default();
                stats.reset(rdtsc_after_loads());
                let mut pmu_t0 = Instant::now();
                let mut pmu_s0 = if worker_idx == 0 { host_pmu.as_ref().map(|p| p.snapshot()) } else { None };
                let mut flt_base = PageFaults::snapshot().unwrap_or_default();
                let mut handled_gen: u64 = 0;

                let mut rx_burst = Burst::<MAX_DRAIN>::new();
                let mut tx_burst = Burst::<MAX_DRAIN>::new();
                let mut rx_cons = [0u64; MAX_LANES];
                let mut last_cons_rep = [0u64; MAX_LANES];
                let mut bar_pos = [1u64; MAX_LANES];
                let mut cached_bar4_cons = [0u64; MAX_LANES];
                let mut tx_rr: usize = tx_start;
                let mut empty_streak: u32 = 0;

                let mut mc_reply = McReply::default();
                let mut pending_rep = [Aligned192::default(); MAX_DRAIN];
                let mut pre_ptr: [*const Aligned64; MAX_DRAIN * 2] = [std::ptr::null(); MAX_DRAIN * 2];
                let mut pre_dst: [*mut u8; MAX_DRAIN * 2] = [std::ptr::null_mut(); MAX_DRAIN * 2];
                let mut tail_ptr: [*const Aligned64; MAX_DRAIN] = [std::ptr::null(); MAX_DRAIN];
                let mut tail_dst: [*mut u8; MAX_DRAIN] = [std::ptr::null_mut(); MAX_DRAIN];
                let bar_cap = bar4_ring_slots as u64;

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
                                // Table repopulation runs on worker 0 below after all workers sync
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
                                if cmd == 4 {
                                    if let Some(prof) = coord.reset_prof.lock().unwrap().take() {
                                        let _ = populate_memcached(prof, args.num_keys);
                                    }
                                } else if cmd == 1 {
                                    unsafe { mrv206_mc_reset_stats() };
                                    coord.agg_tx_doorbells.store(0, Ordering::Relaxed);
                                    flt_base = PageFaults::snapshot().unwrap_or_default();
                                    pmu_s0 = host_pmu.as_ref().map(|p| p.snapshot());
                                } else {
                                    let wall_s = pmu_t0.elapsed().as_secs_f64();
                                    let mut merged = stats.clone();
                                    {
                                        let mut ws = coord.worker_snaps.lock().unwrap();
                                        for w in ws.drain(..) {
                                            merged.add_from(&w);
                                        }
                                    }
                                    merged.tx_doorbells += coord.agg_tx_doorbells.load(Ordering::Relaxed);
                                    unsafe { mrv206_mc_get_stats(&mut merged.mc_stats) };
                                    merged.pmu_json = match (host_pmu.as_ref(), pmu_s0.as_ref()) {
                                        (Some(p), Some(s0)) => {
                                            let s1 = p.snapshot();
                                            format_host_pmu(p, s0, &s1, wall_s, merged.tx_rpcs)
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
                        Mode::Sdp => match sdp_arch {
                            SdpArch::BatchEnd => {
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
                                        if flen < SDP_HDR_LEN + sdp_pay_bytes {
                                            return;
                                        }
                                        let d = pkt.data();
                                        if d[12] != 0x08 || d[13] != 0x00 || d[23] != 17
                                            || u16::from_be_bytes([d[36], d[37]]) != SDP_UDP_DST_PORT
                                        {
                                            return;
                                        }
                                        let pay = &d[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                        let w0 = u64::from_le_bytes(pay[0..8].try_into().unwrap());
                                        let wt = u64::from_le_bytes(pay[sdp_tail_off..sdp_pay_bytes].try_into().unwrap());
                                        if w0 == 0 || w0 != wt {
                                            stats.torn += 1;
                                            return;
                                        }
                                        let (mc_len, tid, _rss) = unpack_mc_rx_meta(w0);
                                        if mc_len < 32 || 8 + mc_len > sdp_tail_off {
                                            stats.bad += 1;
                                            return;
                                        }
                                        stats.rx_rpcs += 1;
                                        let rc = unsafe { mrv206_mc_exec_tid(mc_tid, pay.as_ptr().add(8), mc_len, &mut mc_reply) };
                                        if rc != 0 {
                                            stats.mc_errors += 1;
                                            unsafe { mrv206_mc_release_tid(mc_tid) };
                                            return;
                                        }
                                        if mc_reply.opcode == MC_CMD_GET { stats.get_rpcs += 1; } else if mc_reply.opcode == MC_CMD_SET { stats.set_rpcs += 1; }
                                        if mc_reply.status == MC_STATUS_ENOENT { stats.mc_misses += 1; } else if mc_reply.status != MC_STATUS_OK { stats.mc_errors += 1; }
                                        let resp_len = mc_reply.total_len as usize;
                                        if 8 + resp_len > sdp_tail_off {
                                            unsafe { mrv206_mc_release_tid(mc_tid) };
                                            stats.tx_drops += 1;
                                            return;
                                        }
                                        let out_w0 = pack_mc_rx_meta(resp_len as u16, tid, 0);
                                        let data = pkt.data_mut();
                                        swap_macs(data);
                                        let out_pay = &mut data[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                        out_pay[0..8].copy_from_slice(&out_w0.to_le_bytes());
                                        copy_mc_reply_single(&mc_reply, &mut out_pay[8..8 + resp_len]);
                                        out_pay[sdp_tail_off..sdp_pay_bytes].copy_from_slice(&out_w0.to_le_bytes());
                                        unsafe { mrv206_mc_release_tid(mc_tid) };
                                        if let Err(p_back) = tx_burst.push(pkt) {
                                            while !tx_burst.is_empty() {
                                                let sent = qp.tx(&mut tx_burst);
                                                if sent > 0 { stats.tx_doorbells += 1; }
                                            }
                                            let _ = tx_burst.push(p_back);
                                        }
                                        stats.tx_rpcs += 1;
                                    });
                                    while !tx_burst.is_empty() {
                                        let sent = qp.tx(&mut tx_burst);
                                        if sent > 0 {
                                            stats.tx_doorbells += 1;
                                        } else {
                                            std::hint::spin_loop();
                                        }
                                    }
                                    stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
                                }
                                if got_any {
                                    stats.busy_polls += 1;
                                } else {
                                    stats.empty_polls += 1;
                                }
                            }
                            SdpArch::PerThreadB1 => {
                                let qp_lock = my_shared_qp.as_ref().unwrap();
                                let mut rx1 = Burst::<1>::new();
                                let t_busy0 = rdtsc();
                                let n = qp_lock.with(|qp| dpdk::QueuePair::rx(qp, &mut rx1));
                                if n == 0 {
                                    stats.empty_polls += 1;
                                } else {
                                    let mut tx1 = Burst::<1>::new();
                                    rx1.drain_into(|mut pkt| {
                                        let flen = pkt.data().len();
                                        if flen < SDP_HDR_LEN + sdp_pay_bytes {
                                            return;
                                        }
                                        let d = pkt.data();
                                        if d[12] != 0x08 || d[13] != 0x00 || d[23] != 17
                                            || u16::from_be_bytes([d[36], d[37]]) != SDP_UDP_DST_PORT
                                        {
                                            return;
                                        }
                                        let pay = &d[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                        let w0 = u64::from_le_bytes(pay[0..8].try_into().unwrap());
                                        let wt = u64::from_le_bytes(pay[sdp_tail_off..sdp_pay_bytes].try_into().unwrap());
                                        if w0 == 0 || w0 != wt {
                                            stats.torn += 1;
                                            return;
                                        }
                                        let (mc_len, tid, _rss) = unpack_mc_rx_meta(w0);
                                        if mc_len < 32 || 8 + mc_len > sdp_tail_off {
                                            stats.bad += 1;
                                            return;
                                        }
                                        stats.rx_rpcs += 1;
                                        let rc = unsafe { mrv206_mc_exec_tid(mc_tid, pay.as_ptr().add(8), mc_len, &mut mc_reply) };
                                        if rc != 0 {
                                            stats.mc_errors += 1;
                                            unsafe { mrv206_mc_release_tid(mc_tid) };
                                            return;
                                        }
                                        if mc_reply.opcode == MC_CMD_GET { stats.get_rpcs += 1; } else if mc_reply.opcode == MC_CMD_SET { stats.set_rpcs += 1; }
                                        if mc_reply.status == MC_STATUS_ENOENT { stats.mc_misses += 1; } else if mc_reply.status != MC_STATUS_OK { stats.mc_errors += 1; }
                                        let resp_len = mc_reply.total_len as usize;
                                        if 8 + resp_len > sdp_tail_off {
                                            unsafe { mrv206_mc_release_tid(mc_tid) };
                                            stats.tx_drops += 1;
                                            return;
                                        }
                                        let out_w0 = pack_mc_rx_meta(resp_len as u16, tid, 0);
                                        let data = pkt.data_mut();
                                        swap_macs(data);
                                        let out_pay = &mut data[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                        out_pay[0..8].copy_from_slice(&out_w0.to_le_bytes());
                                        copy_mc_reply_single(&mc_reply, &mut out_pay[8..8 + resp_len]);
                                        out_pay[sdp_tail_off..sdp_pay_bytes].copy_from_slice(&out_w0.to_le_bytes());
                                        unsafe { mrv206_mc_release_tid(mc_tid) };
                                        let _ = tx1.push(pkt);
                                        stats.tx_rpcs += 1;
                                    });
                                    while !tx1.is_empty() {
                                        let sent = qp_lock.with(|qp| qp.tx(&mut tx1));
                                        if sent > 0 {
                                            stats.tx_doorbells += 1;
                                        } else {
                                            std::hint::spin_loop();
                                        }
                                    }
                                    stats.busy_polls += 1;
                                    stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
                                }
                            }
                            SdpArch::MpscAgg => {
                                let rx_ring = &to_workers[worker_idx];
                                let tx_ring = &from_workers[worker_idx];
                                if let Some(mut pkt) = rx_ring.try_pop() {
                                    let t_busy0 = rdtsc();
                                    let flen = pkt.data().len();
                                    let mut send_ok = false;
                                    if flen >= SDP_HDR_LEN + sdp_pay_bytes {
                                        let d = pkt.data();
                                        if d[12] == 0x08 && d[13] == 0x00 && d[23] == 17
                                            && u16::from_be_bytes([d[36], d[37]]) == SDP_UDP_DST_PORT
                                        {
                                            let pay = &d[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                            let w0 = u64::from_le_bytes(pay[0..8].try_into().unwrap());
                                            let wt = u64::from_le_bytes(pay[sdp_tail_off..sdp_pay_bytes].try_into().unwrap());
                                            if w0 == 0 || w0 != wt {
                                                stats.torn += 1;
                                            } else {
                                                let (mc_len, tid, _rss) = unpack_mc_rx_meta(w0);
                                                if mc_len < 32 || 8 + mc_len > sdp_tail_off {
                                                    stats.bad += 1;
                                                } else {
                                                    stats.rx_rpcs += 1;
                                                    let rc = unsafe { mrv206_mc_exec_tid(mc_tid, pay.as_ptr().add(8), mc_len, &mut mc_reply) };
                                                    if rc != 0 {
                                                        stats.mc_errors += 1;
                                                        unsafe { mrv206_mc_release_tid(mc_tid) };
                                                    } else {
                                                        if mc_reply.opcode == MC_CMD_GET { stats.get_rpcs += 1; } else if mc_reply.opcode == MC_CMD_SET { stats.set_rpcs += 1; }
                                                        if mc_reply.status == MC_STATUS_ENOENT { stats.mc_misses += 1; } else if mc_reply.status != MC_STATUS_OK { stats.mc_errors += 1; }
                                                        let resp_len = mc_reply.total_len as usize;
                                                        if 8 + resp_len > sdp_tail_off {
                                                            unsafe { mrv206_mc_release_tid(mc_tid) };
                                                            stats.tx_drops += 1;
                                                        } else {
                                                            let out_w0 = pack_mc_rx_meta(resp_len as u16, tid, 0);
                                                            let data = pkt.data_mut();
                                                            swap_macs(data);
                                                            let out_pay = &mut data[SDP_HDR_LEN..SDP_HDR_LEN + sdp_pay_bytes];
                                                            out_pay[0..8].copy_from_slice(&out_w0.to_le_bytes());
                                                            copy_mc_reply_single(&mc_reply, &mut out_pay[8..8 + resp_len]);
                                                            out_pay[sdp_tail_off..sdp_pay_bytes].copy_from_slice(&out_w0.to_le_bytes());
                                                            unsafe { mrv206_mc_release_tid(mc_tid) };
                                                            send_ok = true;
                                                            stats.tx_rpcs += 1;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if send_ok {
                                        let mut cur = pkt;
                                        loop {
                                            match tx_ring.try_push(cur) {
                                                Ok(()) => break,
                                                Err(p) => {
                                                    cur = p;
                                                    if coord.quit.load(Ordering::Relaxed) {
                                                        break;
                                                    }
                                                    std::hint::spin_loop();
                                                }
                                            }
                                        }
                                    }
                                    stats.busy_polls += 1;
                                    stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
                                } else {
                                    stats.empty_polls += 1;
                                }
                            }
                        }

                        // =====================================================
                        // DirectPush (`R2`/`R4` Batched `prod_idx` + Zero-Copy MC + Batch-Deferred `MOVDIR64B` + Bidir Credit)
                        // =====================================================
                        Mode::Direct => {
                            let mut n_batch = 0usize;
                            let mut n_pre = 0usize;
                            let mut n_tail = 0usize;
                            let mut t_busy0 = 0u64;
                            let mut pending_rx_cred_lanes = [0usize; MAX_LANES];
                            let mut n_rx_cred = 0usize;

                            for &c in &my_rx_lanes {
                                let cons = rx_cons[c];
                                let prod = unsafe { load_prod_idx_m291(rx_zone_ptr, c) };
                                if prod <= cons {
                                    continue;
                                }
                                let avail = prod - cons;
                                let rem_cap = MAX_DRAIN - n_batch;
                                if rem_cap == 0 {
                                    break;
                                }
                                let n = (avail as usize).min(rem_cap);
                                let tx_c = if tx_end - tx_start == 1 {
                                    tx_start
                                } else {
                                    let t = tx_rr;
                                    tx_rr = if tx_rr + 1 == tx_end { tx_start } else { tx_rr + 1 };
                                    t
                                };

                                // Direction A credit gate: ONCE per batch!
                                let take = if bidir_credit {
                                    let produced = bar_pos[tx_c] - 1;
                                    let mut tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
                                    if tx_sp < (n as u64) {
                                        cached_bar4_cons[tx_c] = unsafe { load_bar4_cons_m291(rx_zone_ptr, tx_c) };
                                        stats.bar4_credit_reloads += 1;
                                        tx_sp = ring_avail_space(produced, cached_bar4_cons[tx_c], bar_cap);
                                        if tx_sp == 0 {
                                            stats.host_tx_credit_stalls += 1;
                                            continue;
                                        }
                                    }
                                    n.min(tx_sp as usize)
                                } else {
                                    n
                                };

                                if n_batch == 0 {
                                    t_busy0 = rdtsc();
                                }

                                for k in 0..take {
                                    let seq = cons + (k as u64) + 1;
                                    let rx_ptr = unsafe {
                                        rx_zone_ptr.add(rx_ring_offset_m291(c, seq, rx_slot_mask, rx_slot_shift))
                                    };
                                    unsafe {
                                        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                                        let pf = rx_zone_ptr.add(rx_ring_offset_m291(c, seq + 2, rx_slot_mask, rx_slot_shift));
                                        _mm_prefetch(pf as *const i8, _MM_HINT_T0);
                                    }
                                    let meta_w = unsafe { *(rx_ptr as *const u64) };
                                    let (mc_len, tid, _rss) = unpack_mc_rx_meta(meta_w);
                                    if mc_len < 32 || mc_len > 240 {
                                        stats.bad += 1;
                                        continue;
                                    }
                                    stats.rx_rpcs += 1;
                                    let rc = unsafe { mrv206_mc_exec_tid(mc_tid, rx_ptr.add(8), mc_len, &mut mc_reply) };
                                    if rc != 0 {
                                        stats.mc_errors += 1;
                                        unsafe { mrv206_mc_release_tid(mc_tid) };
                                        continue;
                                    }
                                    if mc_reply.opcode == MC_CMD_GET { stats.get_rpcs += 1; } else if mc_reply.opcode == MC_CMD_SET { stats.set_rpcs += 1; }
                                    if mc_reply.status == MC_STATUS_ENOENT { stats.mc_misses += 1; } else if mc_reply.status != MC_STATUS_OK { stats.mc_errors += 1; }

                                    let resp_len = mc_reply.total_len as usize;
                                    let sz_cls = mc_sz_cls_for_pay_len(resp_len);
                                    let my_pos = bar_pos[tx_c];
                                    bar_pos[tx_c] = my_pos + 1;
                                    let slot_off = tx_c * bar4_subring_bytes
                                        + (((my_pos - 1) as usize) & bar4_ring_mask) * bar4_stride_eff;
                                    let slot_dst = unsafe { bar_base.add(slot_off) };
                                    let rep_idx = n_batch;
                                    n_batch += 1;

                                    if zc_lines_eff == 1 {
                                        // `v8` (`get8` 44 B, `set8` 32 B): 1 x 64 B `MOVDIR64B`, ZERO `SFENCE`!
                                        let buf = &mut pending_rep[rep_idx].0;
                                        copy_mc_reply_single(&mc_reply, &mut buf[..resp_len]);
                                        unsafe { mrv206_mc_release_tid(mc_tid) };
                                        let wt = pack_raw_tail(my_pos, tid, sz_cls, 0, resp_len as u16);
                                        buf[56..64].copy_from_slice(&wt.to_le_bytes());
                                        if immediate_push {
                                            unsafe { movdir64b(slot_dst, &*(buf.as_ptr().cast::<Aligned64>())) };
                                            stats.tx_doorbells += 1;
                                        } else {
                                            tail_ptr[n_tail] = buf.as_ptr().cast::<Aligned64>();
                                            tail_dst[n_tail] = slot_dst;
                                            n_tail += 1;
                                        }
                                        stats.bar4_lines_written += 1;
                                    } else if resp_len <= 56 {
                                        // `v128` `SET` (32 B): Line 2 ONLY (`start_line = 2`, 1 x 64 B `MOVDIR64B`!)
                                        let buf = &mut pending_rep[rep_idx].0;
                                        copy_mc_reply_single(&mc_reply, &mut buf[128..128 + resp_len]);
                                        unsafe { mrv206_mc_release_tid(mc_tid) };
                                        let wt = pack_raw_tail(my_pos, tid, sz_cls, 2, resp_len as u16);
                                        buf[184..192].copy_from_slice(&wt.to_le_bytes());
                                        tail_ptr[n_tail] = unsafe { buf.as_ptr().add(128).cast::<Aligned64>() };
                                        tail_dst[n_tail] = unsafe { slot_dst.add(128) };
                                        n_tail += 1;
                                        stats.bar4_lines_written += 1;
                                    } else {
                                        // `v128` `GET` (164 B): Lines 0 & 1 + batch `SFENCE` + Line 2!
                                        let buf = &mut pending_rep[rep_idx].0;
                                        copy_mc_reply_single(&mc_reply, &mut buf[..resp_len]);
                                        unsafe { mrv206_mc_release_tid(mc_tid) };
                                        let wt = pack_raw_tail(my_pos, tid, sz_cls, 0, resp_len as u16);
                                        buf[184..192].copy_from_slice(&wt.to_le_bytes());
                                        pre_ptr[n_pre] = buf.as_ptr().cast::<Aligned64>();
                                        pre_dst[n_pre] = slot_dst;
                                        n_pre += 1;
                                        pre_ptr[n_pre] = unsafe { buf.as_ptr().add(64).cast::<Aligned64>() };
                                        pre_dst[n_pre] = unsafe { slot_dst.add(64) };
                                        n_pre += 1;
                                        tail_ptr[n_tail] = unsafe { buf.as_ptr().add(128).cast::<Aligned64>() };
                                        tail_dst[n_tail] = unsafe { slot_dst.add(128) };
                                        n_tail += 1;
                                        stats.bar4_lines_written += 3;
                                    }
                                    stats.tx_rpcs += 1;
                                }

                                let new_cons = cons + (take as u64);
                                rx_cons[c] = new_cons;
                                if bidir_credit && credit_crossed_stride(new_cons, last_cons_rep[c], credit_stride) {
                                    last_cons_rep[c] = new_cons;
                                    pending_rx_cred_lanes[n_rx_cred] = c;
                                    n_rx_cred += 1;
                                }
                            }

                            if n_batch > 0 {
                                empty_streak = 0;
                                // Batch-deferred `MOVDIR64B` preserving Sapphire Rapids `batch_mmio` isolation!
                                if n_pre > 0 {
                                    for pi in 0..n_pre {
                                        unsafe { movdir64b(pre_dst[pi], &*pre_ptr[pi]) };
                                    }
                                    sfence();
                                }
                                for pi in 0..n_tail {
                                    unsafe { movdir64b(tail_dst[pi], &*tail_ptr[pi]) };
                                }
                                stats.tx_doorbells += n_tail as u64;
                                for ci in 0..n_rx_cred {
                                    let lane = pending_rx_cred_lanes[ci];
                                    unsafe { report_rx_cons_bar4(bar_base, lane, rx_cons[lane]) };
                                }
                                let rx_cred_writes = n_rx_cred as u64;
                                stats.host_rx_credit_writes += rx_cred_writes;
                                stats.bar4_lines_written += rx_cred_writes;
                                stats.busy_polls += 1;
                                stats.busy_tsc += rdtsc().wrapping_sub(t_busy0);
                            } else {
                                stats.empty_polls += 1;
                                if bidir_credit {
                                    empty_streak = empty_streak.saturating_add(1);
                                    if empty_streak == 32 {
                                        for &c in &my_rx_lanes {
                                            if rx_cons[c] > last_cons_rep[c] {
                                                unsafe { report_rx_cons_bar4(bar_base, c, rx_cons[c]) };
                                                last_cons_rep[c] = rx_cons[c];
                                                stats.host_rx_credit_writes += 1;
                                                stats.bar4_lines_written += 1;
                                            }
                                        }
                                    }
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
                let mut handles = Vec::with_capacity(host_cores.saturating_sub(1) + agg_cores);
                // Spawn dedicated MPSC aggregator networking cores (`cpu56..56+agg_cores`) when `SdpArch::MpscAgg`.
                for (a_idx, mut a_qps) in agg_qps.into_iter().enumerate() {
                    let a_cpu = (cpu as usize) + host_cores + a_idx;
                    let my_to: Vec<Arc<SpscRing<dpdk::Mbuf<'_>, 1024>>> =
                        (a_idx..host_cores).step_by(agg_cores).map(|w| Arc::clone(&to_workers[w])).collect();
                    let my_from: Vec<Arc<SpscRing<dpdk::Mbuf<'_>, 1024>>> =
                        (a_idx..host_cores).step_by(agg_cores).map(|w| Arc::clone(&from_workers[w])).collect();
                    let coord_a = Arc::clone(&coord);
                    handles.push(wscope.spawn(move || {
                        prefault_stack();
                        pin_thread(a_cpu);
                        let t_warm = Instant::now();
                        let mut s_warm = a_cpu as u64;
                        while t_warm.elapsed() < Duration::from_millis(1000) {
                            s_warm = spin_ramp_step(s_warm);
                        }
                        std::hint::black_box(s_warm);
                        let mut rx_b = Burst::<MAX_DRAIN>::new();
                        let mut tx_b = Burst::<MAX_DRAIN>::new();
                        let n_w = my_to.len();
                        let mut rr = 0usize;
                        let mut tx_q_rr = 0usize;
                        let n_q = a_qps.len();
                        while !coord_a.quit.load(Ordering::Relaxed) {
                            // 1) Pull RX from hardware SDP queue(s) and dispatch round-robin to Memcached workers
                            for qp in a_qps.iter_mut() {
                                let n = dpdk::QueuePair::rx(qp, &mut rx_b);
                                if n > 0 {
                                    rx_b.drain_into(|pkt| {
                                        let mut cur = pkt;
                                        let mut tries = 0usize;
                                        loop {
                                            let w = rr;
                                            rr = if rr + 1 == n_w { 0 } else { rr + 1 };
                                            match my_to[w].try_push(cur) {
                                                Ok(()) => break,
                                                Err(p) => {
                                                    cur = p;
                                                    tries += 1;
                                                    if tries >= n_w * 2 {
                                                        if coord_a.quit.load(Ordering::Relaxed) {
                                                            break;
                                                        }
                                                        std::hint::spin_loop();
                                                    }
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                            // 2) MPSC fan-in: harvest replies across all assigned workers into ONE batched TX doorbell!
                            for ring in my_from.iter() {
                                while !tx_b.is_full() {
                                    match ring.try_pop() {
                                        Some(pkt) => { let _ = tx_b.push(pkt); }
                                        None => break,
                                    }
                                }
                            }
                            if !tx_b.is_empty() {
                                let q = tx_q_rr;
                                tx_q_rr = if tx_q_rr + 1 == n_q { 0 } else { tx_q_rr + 1 };
                                let qp = &mut a_qps[q];
                                while !tx_b.is_empty() {
                                    let sent = qp.tx(&mut tx_b);
                                    if sent > 0 {
                                        coord_a.agg_tx_doorbells.fetch_add(1, Ordering::Relaxed);
                                    } else if coord_a.quit.load(Ordering::Relaxed) {
                                        break;
                                    } else {
                                        std::hint::spin_loop();
                                    }
                                }
                            }
                        }
                        HostStats::default()
                    }));
                }
                for (h, w_qps) in qps_iter.enumerate() {
                    let w = h + 1;
                    let w_cpu = (cpu as usize) + w;
                    let w_rx_lanes: Vec<usize> = (w..n_rx_lanes).step_by(host_cores).collect();
                    let w_tx_start = w * tx_per_worker;
                    let w_tx_end = (w_tx_start + tx_per_worker).min(n_tx_lanes);
                    let w_sqp = if !shared_qps.is_empty() { Some(Arc::clone(&shared_qps[w % shared_qps.len()])) } else { None };
                    let rw = &run_worker;
                    handles.push(wscope.spawn(move || {
                        rw(w, w_cpu, w_rx_lanes, w_tx_start, w_tx_end, w_qps, w_sqp)
                    }));
                }
                let w0_rx_lanes: Vec<usize> = (0..n_rx_lanes).step_by(host_cores).collect();
                let w0_sqp = if !shared_qps.is_empty() { Some(Arc::clone(&shared_qps[0])) } else { None };
                let st = run_worker(0, cpu as usize, w0_rx_lanes, 0, tx_per_worker.min(n_tx_lanes), w0_qps, w0_sqp);
                for h in handles {
                    let _ = h.join();
                }
                st
            });

            if args.mode == Mode::Direct {
                if let Ok(addr) = args.card_sync.parse() {
                    if let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = writeln!(s, "DETACH");
                        let _ = s.flush();
                        let mut resp = String::new();
                        let _ = BufReader::new(s).read_line(&mut resp);
                    }
                }
            }
            stats.dt_s = rdtsc_after_loads().saturating_sub(stats.t_reset_tsc) as f64 / tsc_hz;
            unsafe { mrv206_mc_shutdown() };
            println!("MRV291_MC_HOST_DONE {}", stats.to_json(tsc_hz, host_cores, &mc_ver));
            Ok(())
        })?;
        Ok(())
    }
}
