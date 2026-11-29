//! MRV-265 Phase A (Step 0): CN106 NIX0 single-SQ hardware ceiling & native
//! RVU_SSO (`0002:07:00.0`) silicon ordering probe.
//!
//! Single-variable NIX0 TX modes on `eth0` (`0002:02:00.0` -> `mercury ens6f1np1`):
//!   - `sq1-stock`         : 1 core -> SQ[0], stock `rte_eth_tx_burst` (MRV-163 ~39.7 Mpps baseline)
//!   - `sq1-scalar-steorl` : 1 core -> SQ[0], raw 1 SQE/LMT (`16` pkts/STEORL, `df=1`)
//!   - `sq1-vec4-steorl`   : 1 core -> SQ[0], raw 4 SQEs/LMT (`64` pkts/STEORL, `df=1`)
//!   - `sq1-mt-ticket`     : K cores -> SAME SQ[0], per-core private LMT + ticketed `STEORL` (strictly ordered!)
//!   - `sq1-sg2-zc`        : 1 core -> SQ[0], 2-seg zero-copy `NIX_SEND_SG_S (df=1, LDD)` into BAR4-style memzone
//!   - `sq4-sg2-zc`        : 4 cores -> SQ[0..3] (`RLIMIT`), 2-seg zero-copy `NIX_SEND_SG_S (df=1, LDD)`
//!   - `sq1-lso`           : 1 core -> SQ[0], hardware `NIX LSO` (`tso_segsz=64|1448`)
//!   - `sq4-rlimit`        : 4 cores -> SQ[0..3] (`RLIMIT`, `~100.0 Mpps` reference line)
//!   - `sso-probe`         : CN106 native `RVU_SSO` (`0002:07:00.0`) `ATOMIC -> ORDERED + head_wait` verification & ceiling

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv265_nix_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::error::Error;
    use std::ffi::{CStr, CString};
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::raw::{c_char, c_void};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk_sys as ffi;
    use testbed::pmu::{PerfCounter, PerfSample};

    const BURST_MAX: usize = 64;
    const TX_DESC: u16 = 2048;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        Sq1Stock,
        Sq1ScalarSteorl,
        Sq1Vec4Steorl,
        Sq1MtTicket,
        Sq1Sg2Zc,
        Sq4Sg2Zc,
        Sq1Lso,
        Sq4Rlimit,
        SsoProbe,
    }

    impl Mode {
        fn as_str(self) -> &'static str {
            match self {
                Mode::Sq1Stock => "sq1-stock",
                Mode::Sq1ScalarSteorl => "sq1-scalar-steorl",
                Mode::Sq1Vec4Steorl => "sq1-vec4-steorl",
                Mode::Sq1MtTicket => "sq1-mt-ticket",
                Mode::Sq1Sg2Zc => "sq1-sg2-zc",
                Mode::Sq4Sg2Zc => "sq4-sg2-zc",
                Mode::Sq1Lso => "sq1-lso",
                Mode::Sq4Rlimit => "sq4-rlimit",
                Mode::SsoProbe => "sso-probe",
            }
        }
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum)]
        mode: Mode,
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        #[arg(long, default_value_t = 1)]
        cores: usize,
        /// Wire frame size in bytes (including 4 B FCS; L2 data len = pkt_bytes - 4).
        #[arg(long, default_value_t = 64)]
        pkt_bytes: u16,
        /// Ticket batch size for `sq1-mt-ticket` (16, 32, or 64).
        #[arg(long, default_value_t = 32)]
        ticket_batch: u16,
        /// LSO payload bytes per mbuf (e.g., 4096) and MSS (`tso_segsz`, e.g., 64 or 1448).
        #[arg(long, default_value_t = 4096)]
        lso_payload: u16,
        #[arg(long, default_value_t = 1448)]
        tso_segsz: u16,
        /// TCP control port for synchronized `mercury` PHY snapshots.
        #[arg(long, default_value = "10.10.0.2:7528")]
        rpc: String,
        /// SSO probe events count / duration in ms.
        #[arg(long, default_value_t = 1000)]
        duration_ms: u64,
        /// SSO probe micro-batch multiplier (1 or 16).
        #[arg(long, default_value_t = 1)]
        sso_batch: u64,
        /// Number of distinct flows for SSO probe.
        #[arg(long, default_value_t = 1)]
        sso_flows: u32,
        /// Standalone run without waiting for TCP RPC (for quick smoke tests).
        #[arg(long)]
        standalone: bool,
    }

    fn read_sysfs_u32(path: &str) -> Result<u32, String> {
        let s = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let tok = s.trim().split(&[',', '-'][..]).next().unwrap_or("");
        tok.parse::<u32>()
            .map_err(|e| format!("parse {path} ({tok:?}): {e}"))
    }

    const TAD_EVENTS: &[(&str, u64)] = &[
        ("tad_req_msh_in_any", 0x01),
        ("tad_snp_msh_out_any", 0x14),
        ("tad_snp_msh_out_exlmn", 0x16),
        ("tad_hit_any", 0x1f),
        ("tad_req_occ", 0x24),
    ];

    const CORE_EVENTS: &[(&str, u64)] = &[
        ("cpu_cycles", 0x0011),
        ("inst_retired", 0x0008),
        ("l1d_cache_refill", 0x0003),
        ("l2d_cache_inval", 0x0058),
    ];

    struct CardPmu {
        tad: Vec<(&'static str, PerfCounter)>,
        cores: Vec<(usize, Vec<(&'static str, PerfCounter)>)>,
    }

    struct CardPmuSnap {
        t: Instant,
        tad: Vec<PerfSample>,
        cores: Vec<Vec<PerfSample>>,
    }

    impl CardPmu {
        fn open(cpus: &[usize]) -> Result<Self, String> {
            let tad_type = read_sysfs_u32("/sys/bus/event_source/devices/tad/type")?;
            let tad_cpu = read_sysfs_u32("/sys/bus/event_source/devices/tad/cpumask")? as i32;
            let mut tad = Vec::new();
            for &(name, cfg) in TAD_EVENTS {
                let c = PerfCounter::open_cpu_raw(tad_type, cfg, 0, tad_cpu)
                    .map_err(|e| format!("tad {name}: {e}"))?;
                tad.push((name, c));
            }
            let core_type = read_sysfs_u32("/sys/bus/event_source/devices/armv8_pmuv3/type")?;
            let mut cores = Vec::new();
            for &cpu in cpus {
                let mut v = Vec::new();
                for &(name, cfg) in CORE_EVENTS {
                    let c = PerfCounter::open_cpu_raw(core_type, cfg, 0, cpu as i32)
                        .map_err(|e| format!("core {cpu} {name}: {e}"))?;
                    v.push((name, c));
                }
                cores.push((cpu, v));
            }
            Ok(Self { tad, cores })
        }

        fn snap(&self) -> Result<CardPmuSnap, String> {
            let t = Instant::now();
            let mut tad = Vec::with_capacity(self.tad.len());
            for (name, c) in &self.tad {
                tad.push(c.read().map_err(|e| format!("read tad {name}: {e}"))?);
            }
            let mut cores = Vec::with_capacity(self.cores.len());
            for (cpu, cs) in &self.cores {
                let mut v = Vec::with_capacity(cs.len());
                for (name, c) in cs {
                    v.push(c.read().map_err(|e| format!("read cpu{cpu} {name}: {e}"))?);
                }
                cores.push(v);
            }
            Ok(CardPmuSnap { t, tad, cores })
        }

        fn delta_json(&self, a: &CardPmuSnap, b: &CardPmuSnap) -> (String, f64) {
            let dt = b.t.duration_since(a.t).as_secs_f64().max(1e-9);
            let mut min_pct = 100.0_f64;
            let mut tad_kv = Vec::new();
            for (i, (name, _)) in self.tad.iter().enumerate() {
                let d = b.tad[i].delta_since(a.tad[i]);
                let pct = d.running_ratio() * 100.0;
                if pct < min_pct {
                    min_pct = pct;
                }
                tad_kv.push(format!("\"{name}\":{}", d.value));
            }
            let mut sum_cyc = 0u64;
            let mut sum_ins = 0u64;
            let mut sum_l1r = 0u64;
            let mut sum_l2i = 0u64;
            for (ci, (_, cs)) in self.cores.iter().enumerate() {
                for (ei, (name, _)) in cs.iter().enumerate() {
                    let d = b.cores[ci][ei].delta_since(a.cores[ci][ei]);
                    let pct = d.running_ratio() * 100.0;
                    if pct < min_pct {
                        min_pct = pct;
                    }
                    match *name {
                        "cpu_cycles" => sum_cyc += d.value,
                        "inst_retired" => sum_ins += d.value,
                        "l1d_cache_refill" => sum_l1r += d.value,
                        "l2d_cache_inval" => sum_l2i += d.value,
                        _ => {}
                    }
                }
            }
            let ncores = self.cores.len().max(1) as f64;
            let avg_ghz = (sum_cyc as f64 / ncores / dt) / 1e9;
            let json = format!(
                "{{\"dt_s\":{dt:.6},\"min_running_pct\":{min_pct:.3},\"avg_ghz\":{avg_ghz:.3},\"cpu_cycles\":{sum_cyc},\"inst_retired\":{sum_ins},\"l1d_refill\":{sum_l1r},\"l2d_inval\":{sum_l2i},{}}}",
                tad_kv.join(",")
            );
            (json, min_pct)
        }
    }

    fn dpdk_err() -> String {
        unsafe {
            let e = ffi::dpdk_sys_errno();
            let s = ffi::rte_strerror(e);
            if s.is_null() {
                format!("rte_errno={e}")
            } else {
                format!("rte_errno={e} ({})", CStr::from_ptr(s).to_string_lossy())
            }
        }
    }

    fn init_eal() -> Result<Vec<String>, Box<dyn Error>> {
        let raw: Vec<String> = std::env::args().collect();
        let split = raw.iter().position(|a| a == "--").unwrap_or(raw.len());
        let eal_args = &raw[..split];
        let cstrings: Vec<CString> = eal_args
            .iter()
            .map(|s| CString::new(s.as_str()).unwrap())
            .collect();
        let mut ptrs: Vec<*mut c_char> = cstrings
            .iter()
            .map(|c| c.as_ptr() as *mut c_char)
            .collect();
        let rc = unsafe { ffi::rte_eal_init(ptrs.len() as i32, ptrs.as_mut_ptr()) };
        if rc < 0 {
            return Err(format!("rte_eal_init failed: {}", dpdk_err()).into());
        }
        let mut app_args = vec![raw[0].clone()];
        if split < raw.len() {
            app_args.extend_from_slice(&raw[split + 1..]);
        }
        Ok(app_args)
    }

    fn worker_lcores(want: usize) -> Result<Vec<u32>, Box<dyn Error>> {
        let mut lcores = Vec::new();
        let mut lc = unsafe { ffi::rte_get_next_lcore(u32::MAX, 1, 0) };
        while lc < unsafe { ffi::dpdk_sys_max_lcore() } && lcores.len() < want {
            lcores.push(lc);
            lc = unsafe { ffi::rte_get_next_lcore(lc, 1, 0) };
        }
        if lcores.len() < want {
            return Err(format!(
                "need {want} worker lcores, only {} available (check EAL -l)",
                lcores.len()
            )
            .into());
        }
        Ok(lcores)
    }

    fn fill_eth_ipv4_udp(buf: &mut [u8], seq: u64) {
        buf.fill(0);
        // Unmatched locally-administered dst MAC (MRV-163: mercury PHY counts 100%, MAC drops cleanly with 0 PAUSE)
        buf[0..6].copy_from_slice(&[0x02, 0x15, 0x50, 0x00, 0x00, 0x01]);
        // src MAC (cn106 eth0: 40:60:5a:02:ed:68)
        buf[6..12].copy_from_slice(&[0x40, 0x60, 0x5a, 0x02, 0xed, 0x68]);
        // EtherType IPv4
        buf[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip_len = (buf.len().saturating_sub(14)) as u16;
        // IPv4 header (20 B)
        buf[14] = 0x45;
        buf[15] = 0x00;
        buf[16..18].copy_from_slice(&ip_len.to_be_bytes());
        buf[18..20].copy_from_slice(&0x1234u16.to_be_bytes());
        buf[20..22].copy_from_slice(&0x4000u16.to_be_bytes());
        buf[22] = 64;
        buf[23] = 17; // UDP
        buf[26..30].copy_from_slice(&[10, 10, 100, 2]);
        buf[30..34].copy_from_slice(&[10, 10, 100, 1]);
        // IPv4 header checksum
        let mut sum = 0u32;
        for i in (14..34).step_by(2) {
            sum += u16::from_be_bytes([buf[i], buf[i + 1]]) as u32;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        let cksum = !(sum as u16);
        buf[24..26].copy_from_slice(&cksum.to_be_bytes());
        // UDP header (8 B)
        let udp_len = (buf.len().saturating_sub(34)) as u16;
        buf[34..36].copy_from_slice(&12345u16.to_be_bytes());
        buf[36..38].copy_from_slice(&54321u16.to_be_bytes());
        buf[38..40].copy_from_slice(&udp_len.to_be_bytes());
        buf[40..42].copy_from_slice(&0u16.to_be_bytes());
        if buf.len() >= 50 {
            buf[42..50].copy_from_slice(&seq.to_le_bytes());
        }
    }

    fn fill_eth_ipv4_tcp(buf: &mut [u8], payload_len: usize) {
        buf.fill(0);
        buf[0..6].copy_from_slice(&[0x02, 0x15, 0x50, 0x00, 0x00, 0x01]);
        buf[6..12].copy_from_slice(&[0x40, 0x60, 0x5a, 0x02, 0xed, 0x68]);
        buf[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip_len = (20 + 20 + payload_len) as u16;
        buf[14] = 0x45;
        buf[15] = 0x00;
        buf[16..18].copy_from_slice(&ip_len.to_be_bytes());
        buf[18..20].copy_from_slice(&0x0001u16.to_be_bytes());
        buf[20..22].copy_from_slice(&0x4000u16.to_be_bytes());
        buf[22] = 64;
        buf[23] = 6; // TCP
        buf[24..26].copy_from_slice(&0u16.to_be_bytes()); // HW IP cksum
        buf[26..30].copy_from_slice(&[10, 10, 100, 2]);
        buf[30..34].copy_from_slice(&[10, 10, 100, 1]);
        // TCP header (20 B) at offset 34..54
        buf[34..36].copy_from_slice(&12345u16.to_be_bytes());
        buf[36..38].copy_from_slice(&54321u16.to_be_bytes());
        buf[38..42].copy_from_slice(&1u32.to_be_bytes()); // seq
        buf[42..46].copy_from_slice(&1u32.to_be_bytes()); // ack
        buf[46] = 0x50; // data offset = 5 (20 B)
        buf[47] = 0x10; // ACK
        buf[48..50].copy_from_slice(&65535u16.to_be_bytes());
        // Pseudo-header checksum seed for DPDK TSO (IP src+dst + proto=6, length=0)
        let mut psum = 0u32;
        psum += u16::from_be_bytes([10, 10]) as u32;
        psum += u16::from_be_bytes([100, 2]) as u32;
        psum += u16::from_be_bytes([10, 10]) as u32;
        psum += u16::from_be_bytes([100, 1]) as u32;
        psum += 6u32;
        while (psum >> 16) != 0 {
            psum = (psum & 0xffff) + (psum >> 16);
        }
        buf[50..52].copy_from_slice(&(psum as u16).to_be_bytes());
        for i in 54..buf.len() {
            buf[i] = (i & 0xff) as u8;
        }
    }

    #[repr(align(128))]
    struct AlignedAtomic(AtomicU64);

    struct TxWorkerCtx {
        mode: Mode,
        worker_idx: usize,
        lcore_id: u32,
        port_id: u16,
        queue_id: u16,
        nb_workers: usize,
        pkt_l2_len: u16,
        ticket_batch: u16,
        lso_payload: u16,
        tso_segsz: u16,
        txq_info: ffi::dpdk_sys_cn10k_txq_info,
        pool: *mut ffi::rte_mempool,
        hdr_iova: u64,
        bar4_iova: u64,
        bar4_slots: usize,
        stop: *const AtomicBool,
        ticket: *const AlignedAtomic,
        committed_seq: *const AlignedAtomic,
        tx_pkts: AtomicU64,
        tx_retries: AtomicU64,
        ooo_errors: AtomicU64,
    }
    unsafe impl Send for TxWorkerCtx {}
    unsafe impl Sync for TxWorkerCtx {}

    extern "C" fn tx_worker_entry(arg: *mut c_void) -> i32 {
        let ctx = unsafe { &*(arg as *const TxWorkerCtx) };
        let stop = unsafe { &*ctx.stop };
        let lmt_id = (ctx.lcore_id as u16) << 5;

        match ctx.mode {
            Mode::Sq1Stock | Mode::Sq4Rlimit => {
                let mut mbufs: [*mut ffi::rte_mbuf; BURST_MAX] = [ptr::null_mut(); BURST_MAX];
                let rc = unsafe {
                    ffi::dpdk_sys_pktmbuf_alloc_bulk(ctx.pool, mbufs.as_mut_ptr(), BURST_MAX as u32)
                };
                if rc != 0 {
                    return -1;
                }
                for (i, &m) in mbufs.iter().enumerate() {
                    unsafe {
                        ffi::dpdk_sys_pktmbuf_set_len(m, ctx.pkt_l2_len);
                        let p = ffi::dpdk_sys_mbuf_data(m);
                        let slice = std::slice::from_raw_parts_mut(p, ctx.pkt_l2_len as usize);
                        fill_eth_ipv4_udp(slice, i as u64);
                        // High refcnt prevents NPA free (equivalent to MRV-163 reuse / df=1)
                        ffi::dpdk_sys_mbuf_set_refcnt(m, 30000);
                    }
                }
                let mut total = 0u64;
                let mut retries = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for &m in &mbufs {
                        unsafe { ffi::dpdk_sys_mbuf_set_refcnt(m, 30000) };
                    }
                    let sent = unsafe {
                        ffi::rte_eth_tx_burst(ctx.port_id, ctx.queue_id, mbufs.as_mut_ptr(), BURST_MAX as u16)
                    };
                    total += sent as u64;
                    if (sent as usize) < BURST_MAX {
                        retries += 1;
                    }
                    ctx.tx_pkts.store(total, Ordering::Relaxed);
                    ctx.tx_retries.store(retries, Ordering::Relaxed);
                }
            }
            Mode::Sq1Lso => {
                const LSO_BURST: usize = 16;
                let mut mbufs: [*mut ffi::rte_mbuf; LSO_BURST] = [ptr::null_mut(); LSO_BURST];
                let rc = unsafe {
                    ffi::dpdk_sys_pktmbuf_alloc_bulk(ctx.pool, mbufs.as_mut_ptr(), LSO_BURST as u32)
                };
                if rc != 0 {
                    return -1;
                }
                let total_len = 54 + ctx.lso_payload;
                let tso_flags = unsafe { ffi::dpdk_sys_mbuf_tx_tso_flags() };
                for &m in &mbufs {
                    unsafe {
                        ffi::dpdk_sys_pktmbuf_set_len(m, total_len);
                        let p = ffi::dpdk_sys_mbuf_data(m);
                        let slice = std::slice::from_raw_parts_mut(p, total_len as usize);
                        fill_eth_ipv4_tcp(slice, ctx.lso_payload as usize);
                        ffi::dpdk_sys_mbuf_set_tso(m, 14, 20, 20, ctx.tso_segsz, tso_flags);
                        ffi::dpdk_sys_mbuf_set_refcnt(m, 30000);
                    }
                }
                let segs_per_mbuf = ((ctx.lso_payload as u64) + (ctx.tso_segsz as u64) - 1)
                    / (ctx.tso_segsz as u64);
                let mut total = 0u64;
                let mut retries = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for &m in &mbufs {
                        unsafe { ffi::dpdk_sys_mbuf_set_refcnt(m, 30000) };
                    }
                    let sent = unsafe {
                        ffi::rte_eth_tx_burst(ctx.port_id, ctx.queue_id, mbufs.as_mut_ptr(), LSO_BURST as u16)
                    };
                    total += (sent as u64) * segs_per_mbuf;
                    if (sent as usize) < LSO_BURST {
                        retries += 1;
                    }
                    ctx.tx_pkts.store(total, Ordering::Relaxed);
                    ctx.tx_retries.store(retries, Ordering::Relaxed);
                }
            }
            Mode::Sq1ScalarSteorl | Mode::Sq1Vec4Steorl => {
                let batch: u16 = if ctx.mode == Mode::Sq1ScalarSteorl { 16 } else { 64 };
                let mut iovas = [0u64; 64];
                let mut lens = [ctx.pkt_l2_len; 64];
                for i in 0..(batch as usize) {
                    iovas[i] = ctx.bar4_iova + ((i * 128) as u64);
                    lens[i] = ctx.pkt_l2_len;
                }
                let mut fc_local = 0i64;
                let mut total = 0u64;
                let mut retries = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    if fc_local < batch as i64 {
                        let raw = unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&ctx.txq_info) };
                        fc_local = raw - 128;
                        if fc_local < batch as i64 {
                            retries += 1;
                            ctx.tx_retries.store(retries, Ordering::Relaxed);
                            continue;
                        }
                    }
                    let prep = unsafe {
                        if ctx.mode == Mode::Sq1ScalarSteorl {
                            ffi::dpdk_sys_cn10k_prep_scalar_df1(
                                &ctx.txq_info,
                                lmt_id,
                                iovas.as_ptr(),
                                lens.as_ptr(),
                                batch,
                            )
                        } else {
                            ffi::dpdk_sys_cn10k_prep_vec4_df1(
                                &ctx.txq_info,
                                lmt_id,
                                iovas.as_ptr(),
                                lens.as_ptr(),
                                batch,
                            )
                        }
                    };
                    unsafe { ffi::dpdk_sys_cn10k_fire_prepared(&prep) };
                    fc_local -= batch as i64;
                    total += batch as u64;
                    ctx.tx_pkts.store(total, Ordering::Relaxed);
                }
            }
            Mode::Sq1MtTicket => {
                let batch = ctx.ticket_batch.clamp(16, 64);
                let ticket = unsafe { &*ctx.ticket };
                let committed_seq = unsafe { &*ctx.committed_seq };
                let mut my_epoch = ctx.worker_idx as u64;
                let mut iovas = [0u64; 64];
                let mut lens = [ctx.pkt_l2_len; 64];
                let mut total = 0u64;
                let mut retries = 0u64;
                let mut ooo = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    // 1. Parallel prepare into core-private LMT lines (NO lock held!)
                    let base_slot = (my_epoch as usize * batch as usize) & (ctx.bar4_slots - 1);
                    for i in 0..(batch as usize) {
                        let s = (base_slot + i) & (ctx.bar4_slots - 1);
                        iovas[i] = ctx.bar4_iova + ((s * 128) as u64);
                        lens[i] = ctx.pkt_l2_len;
                    }
                    let prep = unsafe {
                        ffi::dpdk_sys_cn10k_prep_vec4_df1(
                            &ctx.txq_info,
                            lmt_id,
                            iovas.as_ptr(),
                            lens.as_ptr(),
                            batch,
                        )
                    };
                    // 2. Wait for strict epoch order on single 128 B ticket cache line
                    while ticket.0.load(Ordering::Acquire) != my_epoch {
                        if stop.load(Ordering::Relaxed) {
                            return 0;
                        }
                        std::hint::spin_loop();
                    }
                    // 3. Check SQB space under ticket (guaranteed single-writer to SQ[0]!)
                    while unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&ctx.txq_info) } < (batch as i64 + 128) {
                        retries += 1;
                        if stop.load(Ordering::Relaxed) {
                            ticket.0.store(my_epoch + 1, Ordering::Release);
                            return 0;
                        }
                    }
                    // Strict monotonic order audit
                    let expected_seq = my_epoch * (batch as u64);
                    let prev = committed_seq.0.swap(expected_seq + batch as u64, Ordering::Relaxed);
                    if prev != expected_seq {
                        ooo += 1;
                    }
                    // 4. Fire single STEORL into shared SQ[0] and hand off ticket
                    unsafe { ffi::dpdk_sys_cn10k_fire_prepared(&prep) };
                    ticket.0.store(my_epoch + 1, Ordering::Release);

                    total += batch as u64;
                    my_epoch += ctx.nb_workers as u64;
                    ctx.tx_pkts.store(total, Ordering::Relaxed);
                    ctx.tx_retries.store(retries, Ordering::Relaxed);
                    ctx.ooo_errors.store(ooo, Ordering::Relaxed);
                }
            }
            Mode::Sq1Sg2Zc | Mode::Sq4Sg2Zc => {
                const SG_BATCH: u16 = 32; // 16 LMT lines * 2 SQEs/line
                let hdr_len: u16 = 42;
                let pay_len: u16 = ctx.pkt_l2_len.saturating_sub(hdr_len).max(18);
                let mut hdr_iovas = [0u64; 32];
                let hdr_lens = [hdr_len; 32];
                let pay_lens = [pay_len; 32];
                let mut pay_iovas = [0u64; 32];
                let slot_base = ctx.worker_idx * 512;
                for i in 0..32 {
                    hdr_iovas[i] = ctx.hdr_iova + ((i * 128) as u64);
                    pay_iovas[i] = ctx.bar4_iova + (((slot_base + i) * 128 + 8) as u64);
                }
                let mut fc_local = 0i64;
                let mut total = 0u64;
                let mut retries = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    if fc_local < SG_BATCH as i64 {
                        let raw = unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&ctx.txq_info) };
                        fc_local = raw - 128;
                        if fc_local < SG_BATCH as i64 {
                            retries += 1;
                            ctx.tx_retries.store(retries, Ordering::Relaxed);
                            continue;
                        }
                    }
                    let prep = unsafe {
                        ffi::dpdk_sys_cn10k_prep_sg2_df1(
                            &ctx.txq_info,
                            lmt_id,
                            hdr_iovas.as_ptr(),
                            hdr_lens.as_ptr(),
                            pay_iovas.as_ptr(),
                            pay_lens.as_ptr(),
                            SG_BATCH,
                        )
                    };
                    unsafe { ffi::dpdk_sys_cn10k_fire_prepared(&prep) };
                    fc_local -= SG_BATCH as i64;
                    total += SG_BATCH as u64;
                    ctx.tx_pkts.store(total, Ordering::Relaxed);
                }
            }
            Mode::SsoProbe => {}
        }
        0
    }

    // -------------------------------------------------------------------------
    // Native CN106 RVU_SSO (`0002:07:00.0`) Hardware Ordering & Throughput Probe
    // -------------------------------------------------------------------------
    struct SsoWorkerCtx {
        dev_id: u8,
        port_id: u8,
        ws_base: u64,
        nb_flows: u32,
        batch_mult: u64,
        inject_delay: bool,
        stop: *const AtomicBool,
        flow_expected: *const [AlignedAtomic; 64],
        events_done: AtomicU64,
        pkts_done: AtomicU64,
        ooo_errors: AtomicU64,
        head_wait_ns_sum: AtomicU64,
    }
    unsafe impl Send for SsoWorkerCtx {}
    unsafe impl Sync for SsoWorkerCtx {}

    #[inline(always)]
    fn read_cntvct() -> u64 {
        let v: u64;
        unsafe { std::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
        v
    }
    #[inline(always)]
    fn read_cntfrq() -> u64 {
        let v: u64;
        unsafe { std::arch::asm!("mrs {}, cntfrq_el0", out(reg) v, options(nomem, nostack)) };
        v
    }

    extern "C" fn sso_worker_entry(arg: *mut c_void) -> i32 {
        let ctx = unsafe { &*(arg as *const SsoWorkerCtx) };
        let stop = unsafe { &*ctx.stop };
        let expected = unsafe { &*ctx.flow_expected };
        const RING_ATOMIC_TAG: u32 = 0x7FFFF;

        let mut ev_cnt = 0u64;
        let mut ooo = 0u64;
        let mut wait_ticks = 0u64;

        while !stop.load(Ordering::Relaxed) {
            let mut fid = 0u32;
            let mut st = 0u8;
            let mut u64_val = 0u64;
            let n = unsafe {
                ffi::dpdk_sys_sso_dequeue_one(ctx.dev_id, ctx.port_id, &mut fid, &mut st, &mut u64_val)
            };
            if n == 0 {
                continue;
            }
            // 8-byte aligned non-zero WQP (CN10K SSO hardware masks WQP bits [2:0] to 0!):
            let seq = (u64_val >> 3) - 1;
            let flow = (seq as u32) % ctx.nb_flows;
            let next_u64 = (seq + 2) << 3;

            // 1. Re-enqueue NEXT ATOMIC ring-probe token BEFORE switching off RING_ATOMIC_TAG
            while unsafe {
                ffi::dpdk_sys_sso_enqueue_one(
                    ctx.dev_id,
                    ctx.port_id,
                    0,
                    0, // RTE_EVENT_OP_NEW
                    1, // RTE_SCHED_TYPE_ATOMIC
                    RING_ATOMIC_TAG,
                    next_u64,
                )
            } == 0
            {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
            }

            // 2. Atomically switch THIS HWS from ATOMIC(RING) -> ORDERED(flow)
            //    Silicon guarantees we enter ORDERED(flow) chain BEFORE next core gets next_u64!
            let flow_tag = 0x1000u32 + flow;
            unsafe { ffi::dpdk_sys_sso_swtag_norm(ctx.ws_base, flow_tag, 0 /* SSO_TT_ORDERED */) };

            // 3. Simulated parallel work (asymmetric delay in correctness phase to force overtaking attempts!)
            if ctx.inject_delay {
                // Make even seqs slower than odd seqs so odd seqs ALWAYS try to overtake!
                let spins = if (seq & 1) == 0 { 80 } else { 5 };
                for _ in 0..spins {
                    std::hint::spin_loop();
                }
            }

            // 4. Silicon head_wait: wait for tag-switch completion + BIT(35) HEAD_BIT!
            let t0 = read_cntvct();
            unsafe {
                ffi::dpdk_sys_sso_swtag_wait(ctx.ws_base);
                ffi::dpdk_sys_sso_head_wait(ctx.ws_base);
            }
            wait_ticks += read_cntvct().wrapping_sub(t0);

            // 5. Critical ordered commit: verify strict per-flow monotonic sequence!
            let fidx = (flow as usize) & 63;
            let per_flow_seq = seq / (ctx.nb_flows as u64);
            let prev = expected[fidx].0.swap(per_flow_seq + 1, Ordering::Relaxed);
            if prev != per_flow_seq {
                ooo += 1;
            }

            // 6. Release ORDERED head immediately so next core wakes up in silicon!
            unsafe { ffi::dpdk_sys_sso_swtag_flush(ctx.ws_base) };

            ev_cnt += 1;
            ctx.events_done.store(ev_cnt, Ordering::Relaxed);
            ctx.pkts_done.store(ev_cnt * ctx.batch_mult, Ordering::Relaxed);
            ctx.ooo_errors.store(ooo, Ordering::Relaxed);
            ctx.head_wait_ns_sum.store(wait_ticks, Ordering::Relaxed);
        }
        0
    }

    fn run_sso_probe(args: &Args) -> Result<(), Box<dyn Error>> {
        let mut dev_id = 0u8;
        let mut max_q = 0u32;
        let mut max_p = 0u32;
        let nb_ports = args.cores.clamp(1, 12) as u8;
        let rc = unsafe {
            ffi::dpdk_sys_sso_init_ordered(&mut dev_id, 1, nb_ports, 4096, &mut max_q, &mut max_p)
        };
        if rc != 0 {
            return Err(format!("dpdk_sys_sso_init_ordered failed: rc={rc} ({})", dpdk_err()).into());
        }
        let lcores = worker_lcores(args.cores)?;
        let cpus: Vec<usize> = lcores.iter().map(|&c| c as usize).collect();
        let pmu = CardPmu::open(&cpus)?;
        let cntfrq = read_cntfrq() as f64;

        // First: inspect live SSOW_LF_GWS_TAG register transitions on CN106 silicon!
        let ws0 = unsafe { ffi::dpdk_sys_sso_hws_base(dev_id, 0) };
        eprintln!("SSO_TRACE: dev_id={dev_id} max_q={max_q} max_p={max_p} ws0={ws0:#x}");
        let rd_tag = |base: u64| -> u64 {
            unsafe { ptr::read_volatile((base + 0x200) as *const u64) }
        };
        // Trace A: enqueue ORDERED directly -> dequeue -> check bit 35 (HEAD)
        let enq_o = unsafe { ffi::dpdk_sys_sso_enqueue_one(dev_id, 0, 0, 0, 0 /* ORDERED */, 0x1000, 1 << 3) };
        let mut fid = 0u32;
        let mut st = 0u8;
        let mut u = 0u64;
        let mut deq_o = 0u16;
        for _ in 0..100_000 {
            deq_o = unsafe { ffi::dpdk_sys_sso_dequeue_one(dev_id, 0, &mut fid, &mut st, &mut u) };
            if deq_o != 0 { break; }
        }
        let tag_ord_deq = rd_tag(ws0);
        eprintln!("SSO_TRACE_A (direct ORDERED): enq={enq_o} deq={deq_o} fid={fid:#x} st={st} u={u} GWS_TAG={tag_ord_deq:#018x} head_bit={}", (tag_ord_deq >> 35) & 1);
        if deq_o != 0 {
            unsafe { ffi::dpdk_sys_sso_swtag_flush(ws0) };
        }
        // Trace B: enqueue ATOMIC -> dequeue -> swtag_norm(ORDERED) -> inspect GWS_TAG
        let enq_a = unsafe { ffi::dpdk_sys_sso_enqueue_one(dev_id, 0, 0, 0, 1 /* ATOMIC */, 0x7FFFF, 2 << 3) };
        let mut deq_a = 0u16;
        for _ in 0..100_000 {
            deq_a = unsafe { ffi::dpdk_sys_sso_dequeue_one(dev_id, 0, &mut fid, &mut st, &mut u) };
            if deq_a != 0 { break; }
        }
        let tag_atom_deq = rd_tag(ws0);
        eprintln!("SSO_TRACE_B1 (ATOMIC deq): enq={enq_a} deq={deq_a} fid={fid:#x} st={st} u={u} GWS_TAG={tag_atom_deq:#018x} head_bit={}", (tag_atom_deq >> 35) & 1);
        if deq_a != 0 {
            unsafe { ffi::dpdk_sys_sso_swtag_norm(ws0, 0x1000, 0 /* ORDERED */) };
            let tag_after_sw = unsafe { ffi::dpdk_sys_sso_swtag_wait(ws0) };
            eprintln!("SSO_TRACE_B2 (after swtag_norm->ORDERED): GWS_TAG={tag_after_sw:#018x} tt={} head_bit={}", (tag_after_sw >> 32) & 3, (tag_after_sw >> 35) & 1);
            unsafe { ffi::dpdk_sys_sso_swtag_flush(ws0) };
        }
        // W=1 latency loop using direct ORDERED (always has HEAD_BIT!)
        let w1_iters = 50_000u64;
        let t0 = Instant::now();
        for i in 1..=w1_iters {
            while unsafe { ffi::dpdk_sys_sso_enqueue_one(dev_id, 0, 0, 0, 0, 0x1000, i << 3) } == 0 {}
            while unsafe { ffi::dpdk_sys_sso_dequeue_one(dev_id, 0, &mut fid, &mut st, &mut u) } == 0 {}
            unsafe {
                ffi::dpdk_sys_sso_head_wait(ws0);
                ffi::dpdk_sys_sso_swtag_flush(ws0);
            }
        }
        let w1_ns = t0.elapsed().as_nanos() as f64 / w1_iters as f64;
        eprintln!("SSO_TRACE_W1 (direct ORDERED): w1_ns={w1_ns:.1}");

        // Second: Multi-core ATOMIC -> ORDERED stress test WITH asymmetric delay (proves OOO==0!)
        // followed by full-speed throughput run (no injected delay).
        let mut results = Vec::new();
        for (phase_name, inject_delay, dur_ms) in [
            ("order_stress", true, 400u64),
            ("throughput", false, args.duration_ms),
        ] {
            let stop = AtomicBool::new(false);
            let flow_expected: [AlignedAtomic; 64] = std::array::from_fn(|_| AlignedAtomic(AtomicU64::new(0)));
            let mut ctxs: Vec<SsoWorkerCtx> = (0..args.cores)
                .map(|i| SsoWorkerCtx {
                    dev_id,
                    port_id: i as u8,
                    ws_base: unsafe { ffi::dpdk_sys_sso_hws_base(dev_id, i as u8) },
                    nb_flows: args.sso_flows.clamp(1, 64),
                    batch_mult: args.sso_batch.max(1),
                    inject_delay,
                    stop: &stop as *const AtomicBool,
                    flow_expected: &flow_expected as *const [AlignedAtomic; 64],
                    events_done: AtomicU64::new(0),
                    pkts_done: AtomicU64::new(0),
                    ooo_errors: AtomicU64::new(0),
                    head_wait_ns_sum: AtomicU64::new(0),
                })
                .collect();

            // Seed single ATOMIC ring probe token (u64 = 1<<3 => seq = 0)
            let enq = unsafe { ffi::dpdk_sys_sso_enqueue_one(dev_id, 0, 0, 0, 1, 0x7FFFF, 1 << 3) };
            assert_eq!(enq, 1, "failed to seed SSO ATOMIC token");

            for i in 0..args.cores {
                let rc = unsafe {
                    ffi::rte_eal_remote_launch(
                        Some(sso_worker_entry),
                        (&mut ctxs[i] as *mut SsoWorkerCtx).cast(),
                        lcores[i],
                    )
                };
                assert_eq!(rc, 0, "remote_launch failed on lcore {}", lcores[i]);
            }

            thread::sleep(Duration::from_millis(200));
            let s0 = pmu.snap()?;
            let e0: u64 = ctxs.iter().map(|c| c.events_done.load(Ordering::Relaxed)).sum();
            let p0: u64 = ctxs.iter().map(|c| c.pkts_done.load(Ordering::Relaxed)).sum();
            let w0: u64 = ctxs.iter().map(|c| c.head_wait_ns_sum.load(Ordering::Relaxed)).sum();
            let m0 = Instant::now();

            thread::sleep(Duration::from_millis(dur_ms));

            let dt = m0.elapsed().as_secs_f64();
            let s1 = pmu.snap()?;
            let e1: u64 = ctxs.iter().map(|c| c.events_done.load(Ordering::Relaxed)).sum();
            let p1: u64 = ctxs.iter().map(|c| c.pkts_done.load(Ordering::Relaxed)).sum();
            let w1: u64 = ctxs.iter().map(|c| c.head_wait_ns_sum.load(Ordering::Relaxed)).sum();

            stop.store(true, Ordering::Release);
            for &lc in &lcores {
                unsafe { ffi::rte_eal_wait_lcore(lc) };
            }
            // Drain the remaining 1 seeded token so next phase starts clean
            let mut fid = 0u32;
            let mut st = 0u8;
            let mut u = 0u64;
            for _ in 0..1000 {
                if unsafe { ffi::dpdk_sys_sso_dequeue_one(dev_id, 0, &mut fid, &mut st, &mut u) } != 0 {
                    unsafe { ffi::dpdk_sys_sso_swtag_flush(ws0) };
                    break;
                }
            }

            let ooo: u64 = ctxs.iter().map(|c| c.ooo_errors.load(Ordering::Relaxed)).sum();
            let total_ev: u64 = ctxs.iter().map(|c| c.events_done.load(Ordering::Relaxed)).sum();
            let d_ev = e1 - e0;
            let d_pkts = p1 - p0;
            let ev_mps = d_ev as f64 / dt / 1e6;
            let pkt_mpps = d_pkts as f64 / dt / 1e6;
            let avg_hw_ns = if d_ev > 0 {
                ((w1 - w0) as f64 / d_ev as f64) * 1e9 / cntfrq
            } else {
                0.0
            };
            let (pmu_json, _) = pmu.delta_json(&s0, &s1);
            results.push(format!(
                "\"{phase_name}\":{{\"dt_s\":{dt:.4},\"total_events\":{total_ev},\"win_events\":{d_ev},\"ev_mps\":{ev_mps:.3},\"pkt_mpps\":{pkt_mpps:.3},\"avg_head_wait_ns\":{avg_hw_ns:.1},\"ooo_errors\":{ooo},\"pmu\":{pmu_json}}}"
            ));
        }

        unsafe { ffi::dpdk_sys_sso_stop_close(dev_id) };
        println!(
            "MRV265_SSO_PROBE {{\"max_event_queues\":{max_q},\"max_event_ports\":{max_p},\"cores\":{},\"sso_flows\":{},\"sso_batch\":{},\"w1_rtt_ns\":{w1_ns:.1},{}}}",
            args.cores,
            args.sso_flows,
            args.sso_batch,
            results.join(",")
        );
        Ok(())
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let app_args = init_eal()?;
        let args = Args::parse_from(app_args);

        if args.mode == Mode::SsoProbe {
            let res = run_sso_probe(&args);
            unsafe { ffi::rte_eal_cleanup() };
            return res;
        }

        let nb_workers = match args.mode {
            Mode::Sq1Stock | Mode::Sq1ScalarSteorl | Mode::Sq1Vec4Steorl | Mode::Sq1Sg2Zc | Mode::Sq1Lso => 1,
            Mode::Sq4Sg2Zc | Mode::Sq4Rlimit => 4,
            Mode::Sq1MtTicket => args.cores.clamp(1, 8),
            Mode::SsoProbe => unreachable!(),
        };
        let nb_tx_q: u16 = match args.mode {
            Mode::Sq4Sg2Zc | Mode::Sq4Rlimit => 4,
            _ => 1,
        };

        let lcores = worker_lcores(nb_workers)?;
        let cpus: Vec<usize> = lcores.iter().map(|&c| c as usize).collect();

        let mut port_id = 0u16;
        let dev_c = CString::new(args.eth_dev.as_str())?;
        if unsafe { ffi::rte_eth_dev_get_port_by_name(dev_c.as_ptr(), &mut port_id) } != 0 {
            return Err(format!("port {} not found: {}", args.eth_dev, dpdk_err()).into());
        }
        let socket_id = unsafe { ffi::rte_eth_dev_socket_id(port_id) };
        let tx_offloads = match args.mode {
            Mode::Sq1Lso => unsafe {
                ffi::dpdk_sys_tx_offload_ipv4_cksum()
                    | ffi::dpdk_sys_tx_offload_tcp_cksum()
                    | ffi::dpdk_sys_tx_offload_tcp_tso()
            },
            Mode::Sq1Sg2Zc | Mode::Sq4Sg2Zc => unsafe { ffi::dpdk_sys_tx_offload_multi_segs() },
            Mode::Sq1MtTicket => unsafe { ffi::dpdk_sys_tx_offload_mt_lockfree() },
            _ => unsafe { ffi::dpdk_sys_tx_offload_mbuf_fast_free() },
        };

        let mtu: u32 = if args.mode == Mode::Sq1Lso { 9000 } else { 1500 };
        let rc = unsafe {
            ffi::dpdk_sys_eth_dev_configure_ex(port_id, 1, nb_tx_q, mtu, 0, 0, tx_offloads)
        };
        if rc != 0 {
            return Err(format!("eth_dev_configure_ex failed: rc={rc} {}", dpdk_err()).into());
        }

        let mbuf_room: u16 = if args.mode == Mode::Sq1Lso { 8192 } else { 2048 };
        let mut pools = Vec::new();
        for q in 0..nb_tx_q {
            let pname = CString::new(format!("mp_tx_{q}"))?;
            let mp = unsafe {
                ffi::rte_pktmbuf_pool_create(pname.as_ptr(), 4096, 256, 0, mbuf_room, socket_id)
            };
            if mp.is_null() {
                return Err(format!("pool create failed: {}", dpdk_err()).into());
            }
            pools.push(mp);
            let rc = unsafe {
                ffi::dpdk_sys_eth_dev_tx_queue_setup_fast(
                    port_id,
                    q,
                    TX_DESC,
                    socket_id as u32,
                    tx_offloads,
                )
            };
            if rc != 0 {
                return Err(format!("tx_queue_setup q={q} failed: rc={rc} {}", dpdk_err()).into());
            }
        }
        let rc = unsafe {
            ffi::rte_eth_rx_queue_setup(port_id, 0, 512, socket_id as u32, ptr::null(), pools[0])
        };
        if rc != 0 {
            return Err(format!("rx_queue_setup failed: rc={rc}").into());
        }
        let _ = unsafe { ffi::dpdk_sys_eth_disable_flow_ctrl(port_id) };
        let rc = unsafe { ffi::rte_eth_dev_start(port_id) };
        if rc != 0 {
            return Err(format!("eth_dev_start failed: rc={rc}").into());
        }
        if nb_tx_q > 1 {
            // Enable per-SQ dedicated SMQ (ROC_NIX_TM_RLIMIT per MRV-163!)
            let rc = unsafe { ffi::rte_eth_set_queue_rate_limit(port_id, 0, 100_000) };
            eprintln!("mrv265_nix_card: rte_eth_set_queue_rate_limit(q=0, 100000) -> {rc}");
        }

        // Allocate a 4 MiB physically contiguous BAR4-style payload memzone + 4 KiB header template memzone
        let bar4_name = CString::new("mrv265_bar4_zc")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(bar4_name.as_ptr(), 4 << 20, socket_id, 4 << 20)
        };
        if bar4_mz.is_null() {
            return Err(format!("bar4 memzone reserve failed: {}", dpdk_err()).into());
        }
        let bar4_addr = unsafe { ffi::dpdk_sys_memzone_addr(bar4_mz) as *mut u8 };
        let bar4_iova = unsafe { ffi::dpdk_sys_memzone_iova(bar4_mz) };
        let bar4_slots = (4 << 20) / 128;
        let pkt_l2_len = args.pkt_bytes.saturating_sub(4).max(60);
        for s in 0..bar4_slots.min(4096) {
            let slice = unsafe {
                std::slice::from_raw_parts_mut(bar4_addr.add(s * 128), pkt_l2_len as usize)
            };
            fill_eth_ipv4_udp(slice, s as u64);
        }

        let hdr_name = CString::new("mrv265_hdr_tpl")?;
        let hdr_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(hdr_name.as_ptr(), 4096, socket_id, 128)
        };
        if hdr_mz.is_null() {
            return Err("hdr memzone reserve failed".into());
        }
        let hdr_addr = unsafe { ffi::dpdk_sys_memzone_addr(hdr_mz) as *mut u8 };
        let hdr_iova = unsafe { ffi::dpdk_sys_memzone_iova(hdr_mz) };
        {
            let mut tmp = vec![0u8; pkt_l2_len as usize];
            fill_eth_ipv4_udp(&mut tmp, 0);
            for i in 0..32 {
                unsafe { ptr::copy_nonoverlapping(tmp.as_ptr(), hdr_addr.add(i * 128), 42) };
            }
        }

        let mut txq_infos = Vec::new();
        for q in 0..nb_tx_q {
            let mut info = ffi::dpdk_sys_cn10k_txq_info {
                send_hdr_w0: 0,
                fc_mem_addr: 0,
                lmt_base: 0,
                io_addr: 0,
                sqes_per_sqb_log2: 0,
                nb_sqb_bufs_adj: 0,
                flag: 0,
            };
            let rc = unsafe { ffi::dpdk_sys_cn10k_txq_inspect(port_id, q, &mut info) };
            if rc != 0 {
                return Err(format!("cn10k_txq_inspect q={q} failed").into());
            }
            txq_infos.push(info);
        }
        eprintln!(
            "mrv265_nix_card: mode={} cores={} txq0 w0={:#x} lmt_base={:#x} io_addr={:#x} sqes_log2={} nb_sqb_adj={}",
            args.mode.as_str(),
            nb_workers,
            txq_infos[0].send_hdr_w0,
            txq_infos[0].lmt_base,
            txq_infos[0].io_addr,
            txq_infos[0].sqes_per_sqb_log2,
            txq_infos[0].nb_sqb_bufs_adj
        );

        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = stop.clone();
        ctrlc::set_handler(move || {
            stop_c.store(true, Ordering::Release);
        })?;

        let ticket = AlignedAtomic(AtomicU64::new(0));
        let committed_seq = AlignedAtomic(AtomicU64::new(0));
        let mut ctxs: Vec<TxWorkerCtx> = (0..nb_workers)
            .map(|i| {
                let q = if nb_tx_q == 1 { 0 } else { i as u16 };
                TxWorkerCtx {
                    mode: args.mode,
                    worker_idx: i,
                    lcore_id: lcores[i],
                    port_id,
                    queue_id: q,
                    nb_workers,
                    pkt_l2_len,
                    ticket_batch: args.ticket_batch,
                    lso_payload: args.lso_payload,
                    tso_segsz: args.tso_segsz,
                    txq_info: txq_infos[q as usize],
                    pool: pools[q as usize],
                    hdr_iova,
                    bar4_iova,
                    bar4_slots: 4096,
                    stop: Arc::as_ptr(&stop),
                    ticket: &ticket as *const AlignedAtomic,
                    committed_seq: &committed_seq as *const AlignedAtomic,
                    tx_pkts: AtomicU64::new(0),
                    tx_retries: AtomicU64::new(0),
                    ooo_errors: AtomicU64::new(0),
                }
            })
            .collect();

        let pmu = CardPmu::open(&cpus)?;

        // Wait briefly for link up
        thread::sleep(Duration::from_millis(200));

        // Launch TX workers
        for i in 0..nb_workers {
            let rc = unsafe {
                ffi::rte_eal_remote_launch(
                    Some(tx_worker_entry),
                    (&mut ctxs[i] as *mut TxWorkerCtx).cast(),
                    lcores[i],
                )
            };
            if rc != 0 {
                return Err(format!("remote_launch failed on lcore {}", lcores[i]).into());
            }
        }

        let snap_eth = || -> (u64, u64, u64) {
            let mut st: ffi::rte_eth_stats = unsafe { std::mem::zeroed() };
            unsafe { ffi::rte_eth_stats_get(port_id, &mut st) };
            (st.opackets, st.obytes, st.oerrors)
        };

        if args.standalone {
            thread::sleep(Duration::from_millis(400));
            let p0 = pmu.snap()?;
            let e0 = snap_eth();
            let sw0: u64 = ctxs.iter().map(|c| c.tx_pkts.load(Ordering::Relaxed)).sum();
            let r0: u64 = ctxs.iter().map(|c| c.tx_retries.load(Ordering::Relaxed)).sum();
            let t0 = Instant::now();
            thread::sleep(Duration::from_millis(args.duration_ms));
            let dt = t0.elapsed().as_secs_f64();
            let p1 = pmu.snap()?;
            let e1 = snap_eth();
            let sw1: u64 = ctxs.iter().map(|c| c.tx_pkts.load(Ordering::Relaxed)).sum();
            let r1: u64 = ctxs.iter().map(|c| c.tx_retries.load(Ordering::Relaxed)).sum();
            let ooo: u64 = ctxs.iter().map(|c| c.ooo_errors.load(Ordering::Relaxed)).sum();
            let (pmu_json, _) = pmu.delta_json(&p0, &p1);
            println!(
                "MRV265_NIX_RESULT {{\"mode\":\"{}\",\"cores\":{},\"dt_s\":{dt:.4},\"sw_mpps\":{:.3},\"eth_opkts\":{},\"eth_mpps\":{:.3},\"eth_oerrors\":{},\"retries_mps\":{:.3},\"ooo_errors\":{ooo},\"pmu\":{pmu_json}}}",
                args.mode.as_str(),
                nb_workers,
                (sw1 - sw0) as f64 / dt / 1e6,
                e1.0 - e0.0,
                (e1.0 - e0.0) as f64 / dt / 1e6,
                e1.2 - e0.2,
                (r1 - r0) as f64 / dt / 1e6
            );
        } else {
            let listener = TcpListener::bind(&args.rpc)?;
            println!("MRV265_NIX READY mode={} cores={}", args.mode.as_str(), nb_workers);
            let mut start_snap: Option<(CardPmuSnap, (u64, u64, u64), u64, u64, Instant)> = None;
            for stream in listener.incoming() {
                let mut stream = stream?;
                let mut reader = BufReader::new(stream.try_clone()?);
                let mut line = String::new();
                while reader.read_line(&mut line)? > 0 {
                    let cmd = line.trim();
                    if cmd == "SNAP_START" {
                        let p0 = pmu.snap()?;
                        let e0 = snap_eth();
                        let sw0: u64 = ctxs.iter().map(|c| c.tx_pkts.load(Ordering::Relaxed)).sum();
                        let r0: u64 = ctxs.iter().map(|c| c.tx_retries.load(Ordering::Relaxed)).sum();
                        start_snap = Some((p0, e0, sw0, r0, Instant::now()));
                        writeln!(stream, "{{\"ok\":true}}")?;
                    } else if cmd == "SNAP_END" {
                        let p1 = pmu.snap()?;
                        let e1 = snap_eth();
                        let sw1: u64 = ctxs.iter().map(|c| c.tx_pkts.load(Ordering::Relaxed)).sum();
                        let r1: u64 = ctxs.iter().map(|c| c.tx_retries.load(Ordering::Relaxed)).sum();
                        let ooo: u64 = ctxs.iter().map(|c| c.ooo_errors.load(Ordering::Relaxed)).sum();
                        if let Some((p0, e0, sw0, r0, t0)) = start_snap.take() {
                            let dt = t0.elapsed().as_secs_f64();
                            let (pmu_json, _) = pmu.delta_json(&p0, &p1);
                            writeln!(
                                stream,
                                "{{\"ok\":true,\"mode\":\"{}\",\"cores\":{},\"dt_s\":{dt:.4},\"sw_mpps\":{:.3},\"eth_opkts\":{},\"eth_obytes\":{},\"eth_mpps\":{:.3},\"eth_oerrors\":{},\"retries_mps\":{:.3},\"ooo_errors\":{ooo},\"pmu\":{pmu_json}}}",
                                args.mode.as_str(),
                                nb_workers,
                                (sw1 - sw0) as f64 / dt / 1e6,
                                e1.0 - e0.0,
                                e1.1 - e0.1,
                                (e1.0 - e0.0) as f64 / dt / 1e6,
                                e1.2 - e0.2,
                                (r1 - r0) as f64 / dt / 1e6
                            )?;
                        } else {
                            writeln!(stream, "{{\"ok\":false,\"err\":\"no start\"}}")?;
                        }
                    } else if cmd == "QUIT" {
                        writeln!(stream, "{{\"ok\":true}}")?;
                        stop.store(true, Ordering::Release);
                        break;
                    }
                    line.clear();
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
            }
        }

        stop.store(true, Ordering::Release);
        for &lc in &lcores {
            unsafe { ffi::rte_eal_wait_lcore(lc) };
        }
        unsafe {
            ffi::rte_eth_dev_stop(port_id);
            ffi::rte_memzone_free(bar4_mz);
            ffi::rte_memzone_free(hdr_mz);
            ffi::rte_eal_cleanup();
        }
        Ok(())
    }
}
