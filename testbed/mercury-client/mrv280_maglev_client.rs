//! Multi-QP 100GbE non-root hardware-bypass (`IBV_QPT_UD` RoCEv2) Stateful Maglev L4 LB client
//! running on `mercury` (`mlx5_2`, NUMA 0 `cpus 4..4+T-1`) for MRV-280 (Ensō §7.3.1 replication).
//!
//! Zero external crates; compiles in < 1 s directly on `mercury` with:
//!   gcc -O3 -c mrv195_verbs_shim.c -o mrv195_verbs_shim.o
//!   rustc -O mrv280_maglev_client.rs -C link-arg=mrv195_verbs_shim.o -C link-arg=-libverbs -o mrv280_maglev_client
//!
//! Features:
//!   - Faithful Ensō §7.3.1 workloads:
//!       * `cached`   : 16 distinct 5-tuple flows (100% flow-table hit on host L1d)
//!       * `synflood` : 1,048,576 (`2^20`) pseudo-random 5-tuple flows (>99.8% miss -> M=65,537 LUT)
//!   - Closed-loop saturation / `W=1` unloaded latency AND true open-loop Poisson arrival schedule
//!     (`t_now - t_sched`, zero coordinated omission) for Ensō-style load-latency knee curves!
//!   - Full wire-by-wire end-to-end verification on EVERY returned `52 B` inner Eth/IPv4/UDP packet:
//!       * exact `rpc_seq`, `tid`, `flow_tag`, `src_ip`, `src_port`, `dst_port=80`, `proto=17`
//!       * exact expected Maglev backend `dst_ip` & `dst_mac` matching the reference Eisenbud
//!         `M = 65,537` permutation table (`nb_backends = 1000`) for that exact 5-tuple!
//!       * valid RFC 1071 IPv4 header checksum after rewrite!

use std::ffi::CString;
use std::io::Write;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const ROCE_QKEY: u32 = 0x1111_1111;
const ROCE_CARD_QPN: u32 = 0x0001_2345;
const OP_NET: u8 = 3;
const OP_PROBE: u8 = 4;
const SEQ_MASK: u64 = (1u64 << 38) - 1;
const GRH_BYTES: usize = 40;
const RX_SLOTS: u32 = 2048;
const RX_STRIDE: u32 = 256;
const TX_SLOTS: u32 = 2048;
const TX_STRIDE: u32 = 256;
const INFLIGHT_CAP: usize = 2048;
const INFLIGHT_MASK: usize = INFLIGHT_CAP - 1;

const MAGLEV_M: usize = 65_537;
const MAGLEV_PKT_BYTES: usize = 52;
const MAGLEV_VIP_IP: [u8; 4] = [192, 168, 1, 1];
const MAGLEV_VIP_MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x01, 0x01];
const MAGLEV_DST_PORT: u16 = 80;
const MAGLEV_PROTO_UDP: u8 = 17;
const MAGLEV_CACHED_FLOWS: u32 = 16;
const MAGLEV_SYNFLOOD_FLOWS: u32 = 1 << 20;

const ROCE_HDR_LEN: usize = 62;
const ROCE_ICRC_LEN: usize = 4;
// L2 frame = 62 RoCE + 52 inner + 4 ICRC + 4 FCS = 122 B; + 20 B preamble/IFG = 142 B on wire!
const ETH_L2_BYTES: usize = ROCE_HDR_LEN + MAGLEV_PKT_BYTES + ROCE_ICRC_LEN + 4; // 122 B
const ETH_WIRE_BYTES: usize = ETH_L2_BYTES + 20; // 142 B

#[repr(C)]
struct UdClient {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RxComp {
    slot: u32,
    byte_len: u32,
    status: i32,
}

unsafe extern "C" {
    fn ud_open(
        dev_name: *const i8,
        sgid_index: i32,
        dst_ip: *const u8,
        remote_qpn: u32,
        remote_qkey: u32,
        flow_label: u32,
        rx_slots: u32,
        rx_stride: u32,
        tx_slots: u32,
        tx_stride: u32,
    ) -> *mut UdClient;
    fn ud_set_flow(u: *mut UdClient, flow_label: u32, remote_qpn: u32) -> i32;
    fn ud_rx_buf(u: *mut UdClient) -> *mut u8;
    fn ud_tx_buf(u: *mut UdClient) -> *mut u8;
    fn ud_post_send_batch(
        u: *mut UdClient,
        tx_slots: *const u32,
        seg_lens: *const u32,
        frag_cnts: *const u32,
        n_rpcs: i32,
        force_sig: i32,
    ) -> i32;
    fn ud_drain_send_cq(u: *mut UdClient) -> i32;
    fn ud_poll_rx(u: *mut UdClient, out: *mut RxComp, max_n: i32) -> i32;
    fn ud_repost_rx_batch(u: *mut UdClient, slots: *const u32, count: i32) -> i32;
    fn ud_close(u: *mut UdClient);
    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const u8) -> i32;
}

#[inline(always)]
fn rdtsc_after_loads() -> u64 {
    let mut aux: u32 = 0;
    unsafe { core::arch::x86_64::__rdtscp(&mut aux) }
}

fn read_cpu_khz(cpu: usize) -> u64 {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn calibrate_tsc_hz(cpu: usize) -> f64 {
    let t0 = Instant::now();
    let c0 = rdtsc_after_loads();
    std::thread::sleep(Duration::from_millis(60));
    let c1 = rdtsc_after_loads();
    let hz = (c1 - c0) as f64 / t0.elapsed().as_secs_f64();
    let mut buf = vec![0u64; 4 * 1024 * 1024];
    let ramp = Instant::now();
    let mut idx = 0usize;
    let mut acc = 1u64;
    while ramp.elapsed() < Duration::from_millis(800) {
        for _ in 0..4096 {
            idx = (idx + 8) & (buf.len() - 1);
            let v = unsafe { *buf.get_unchecked(idx) };
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(v ^ 1);
            unsafe { *buf.get_unchecked_mut(idx) = acc };
        }
        std::hint::black_box(acc);
        if ramp.elapsed() >= Duration::from_millis(350) && read_cpu_khz(cpu) >= 3_500_000 {
            break;
        }
    }
    hz
}

fn pin_cpu(cpu: usize) {
    let mut mask = [0u8; 128];
    mask[cpu / 8] |= 1u8 << (cpu % 8);
    unsafe {
        sched_setaffinity(0, mask.len(), mask.as_ptr());
    }
}

// =============================================================================
// Reference Maglev Engine (bit-exact match to `mrv280::MaglevShared`)
// =============================================================================

const JHASH_GOLDEN_RATIO: u32 = 0xdead_beef;

#[inline(always)]
const fn rot32(x: u32, k: u32) -> u32 {
    x.rotate_left(k)
}

#[inline(always)]
const fn jhash_final(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    c ^= b;
    c = c.wrapping_sub(rot32(b, 14));
    a ^= c;
    a = a.wrapping_sub(rot32(c, 11));
    b ^= a;
    b = b.wrapping_sub(rot32(a, 25));
    c ^= b;
    c = c.wrapping_sub(rot32(b, 16));
    a ^= c;
    a = a.wrapping_sub(rot32(c, 4));
    b ^= a;
    b = b.wrapping_sub(rot32(a, 14));
    c ^= b;
    c = c.wrapping_sub(rot32(b, 24));
    (a, b, c)
}

#[inline(always)]
const fn jhash_3words(k0: u32, k1: u32, k2: u32, initval: u32) -> u32 {
    let base = JHASH_GOLDEN_RATIO.wrapping_add(12).wrapping_add(initval);
    let (_, _, out) = jhash_final(base.wrapping_add(k0), base.wrapping_add(k1), base.wrapping_add(k2));
    out
}

#[inline(always)]
const fn jhash_1word_2hashes(k0: u32, pc_init: u32, pb_init: u32) -> (u32, u32) {
    let base = JHASH_GOLDEN_RATIO.wrapping_add(4).wrapping_add(pc_init);
    let (_, b_out, c_out) = jhash_final(base.wrapping_add(k0), base, base.wrapping_add(pb_init));
    (c_out, b_out)
}

#[inline(always)]
const fn backend_dmac_for(bid: usize) -> [u8; 6] {
    [0x02, 0x4d, 0x47, 0x00, ((bid >> 8) & 0xff) as u8, (bid & 0xff) as u8]
}

#[inline(always)]
const fn backend_ip_bytes_for(bid: usize) -> [u8; 4] {
    (((10u32 << 24) | 1u32).wrapping_add(bid as u32)).to_be_bytes()
}

struct MaglevRef {
    backend_ips: Vec<[u8; 4]>,
    backend_dmacs: Vec<[u8; 6]>,
    lut: Box<[u16; MAGLEV_M]>,
}

impl MaglevRef {
    fn new(nb_backends: usize) -> Self {
        let mut backend_ips = Vec::with_capacity(nb_backends);
        let mut backend_dmacs = Vec::with_capacity(nb_backends);
        let mut offsets = Vec::with_capacity(nb_backends);
        let mut skips = Vec::with_capacity(nb_backends);
        for i in 0..nb_backends {
            let ip_b = backend_ip_bytes_for(i);
            backend_ips.push(ip_b);
            backend_dmacs.push(backend_dmac_for(i));
            let (h1, h2) = jhash_1word_2hashes(u32::from_le_bytes(ip_b), 0, 1);
            offsets.push((h1 as usize) % MAGLEV_M);
            skips.push(((h2 as usize) % (MAGLEV_M - 1)) + 1);
        }
        let mut lut = Box::new([0xffffu16; MAGLEV_M]);
        let mut next = vec![0usize; nb_backends];
        let mut filled = 0usize;
        'outer: loop {
            for i in 0..nb_backends {
                let off = offsets[i];
                let skip = skips[i];
                let mut j = next[i];
                let mut c = (off + j * skip) % MAGLEV_M;
                while lut[c] != 0xffff {
                    j += 1;
                    c = (off + j * skip) % MAGLEV_M;
                }
                lut[c] = i as u16;
                next[i] = j + 1;
                filled += 1;
                if filled == MAGLEV_M {
                    break 'outer;
                }
            }
        }
        Self { backend_ips, backend_dmacs, lut }
    }

    #[inline(always)]
    fn expected_backend(&self, src_ip: [u8; 4], src_port: u16) -> u16 {
        let w0 = u32::from_le_bytes(src_ip);
        let w1 = u32::from_le_bytes(MAGLEV_VIP_IP) ^ (MAGLEV_PROTO_UDP as u32);
        let sp = src_port.to_be_bytes();
        let dp = MAGLEV_DST_PORT.to_be_bytes();
        let w2 = u32::from_le_bytes([sp[0], sp[1], dp[0], dp[1]]);
        let h = jhash_3words(w0, w1, w2, 0);
        unsafe { *self.lut.get_unchecked((h as usize) % MAGLEV_M) }
    }
}

#[inline(always)]
fn ipv4_checksum(hdr: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i < 20 {
        sum += u16::from_be_bytes([hdr[i], hdr[i + 1]]) as u32;
        i += 2;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[inline(always)]
const fn pack_maglev_meta(rpc_seq: u64, op: u8) -> u64 {
    (rpc_seq & SEQ_MASK) | ((op as u64) << 56)
}

#[inline(always)]
const fn unpack_maglev_meta(meta: u64) -> (u64, u8) {
    (meta & SEQ_MASK, (meta >> 56) as u8)
}

#[inline(always)]
const fn probe_cookie(rpc_seq: u64) -> u64 {
    rpc_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x55aa_55aa_0f0f_f0f0
}

#[inline(always)]
const fn flow_src_ip_port(flow_id: u32) -> ([u8; 4], u16) {
    let b2 = ((flow_id >> 8) & 0xff) as u8;
    let b3 = (flow_id & 0xff) as u8;
    let hi = (flow_id >> 16) & 0x0f;
    let src_ip = [192, 168, b2, b3];
    let src_port = 10_000u16.wrapping_add(((hi * 257) + (b3 as u32)) as u16);
    (src_ip, src_port)
}

#[inline(always)]
const fn flow_tag_for(flow_id: u32, rpc_seq: u64) -> u16 {
    ((flow_id ^ (rpc_seq as u32) ^ 0xa55a) & 0xffff) as u16
}

#[inline(always)]
fn build_maglev_request(pkt: &mut [u8], tid: u8, rpc_seq: u64, flow_id: u32, src_ip: [u8; 4], src_port: u16) {
    pkt[0..6].copy_from_slice(&MAGLEV_VIP_MAC);
    pkt[6..12].copy_from_slice(&[0x02, 0x4d, 0x43, 0x00, 0x00, tid]);
    pkt[12] = 0x08;
    pkt[13] = 0x00;

    pkt[14] = 0x45;
    pkt[15] = 0x00;
    pkt[16..18].copy_from_slice(&38u16.to_be_bytes());
    pkt[18..20].copy_from_slice(&((rpc_seq & 0xffff) as u16).to_be_bytes());
    pkt[20] = 0x00;
    pkt[21] = 0x00;
    pkt[22] = 64;
    pkt[23] = MAGLEV_PROTO_UDP;
    pkt[24] = 0;
    pkt[25] = 0;
    pkt[26..30].copy_from_slice(&src_ip);
    pkt[30..34].copy_from_slice(&MAGLEV_VIP_IP);
    let csum = ipv4_checksum(&pkt[14..34]);
    pkt[24..26].copy_from_slice(&csum.to_be_bytes());

    pkt[34..36].copy_from_slice(&src_port.to_be_bytes());
    pkt[36..38].copy_from_slice(&MAGLEV_DST_PORT.to_be_bytes());
    pkt[38..40].copy_from_slice(&18u16.to_be_bytes());
    pkt[40] = 0;
    pkt[41] = 0;

    let meta = pack_maglev_meta(rpc_seq, OP_NET);
    let tag = flow_tag_for(flow_id, rpc_seq);
    pkt[42..50].copy_from_slice(&meta.to_le_bytes());
    pkt[50..52].copy_from_slice(&tag.to_le_bytes());
}

struct Rng64(u64);
impl Rng64 {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    #[inline(always)]
    fn next_u64(&mut self) -> u64 {
        let mut z = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.0 = z;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    #[inline(always)]
    fn next_f64(&mut self) -> f64 {
        let v = (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64));
        if v <= 1e-15 { 1e-15 } else if v >= 1.0 - 1e-15 { 1.0 - 1e-15 } else { v }
    }
}

struct FastHist {
    bins: Vec<u64>,
    overflow: u64,
    count: u64,
    sum_ns: u128,
    min_ns: u64,
    max_ns: u64,
}
const HIST_MAX_NS: usize = 5_000_000;
const HIST_STEP_NS: usize = 100;
const HIST_BINS: usize = HIST_MAX_NS / HIST_STEP_NS;

impl FastHist {
    fn new() -> Self {
        Self {
            bins: vec![0u64; HIST_BINS],
            overflow: 0,
            count: 0,
            sum_ns: 0,
            min_ns: u64::MAX,
            max_ns: 0,
        }
    }
    #[inline(always)]
    fn record_ns(&mut self, ns: u64) {
        self.count += 1;
        self.sum_ns += ns as u128;
        if ns < self.min_ns { self.min_ns = ns; }
        if ns > self.max_ns { self.max_ns = ns; }
        let idx = (ns as usize) / HIST_STEP_NS;
        if idx < HIST_BINS {
            self.bins[idx] += 1;
        } else {
            self.overflow += 1;
        }
    }
    fn merge_from(&mut self, o: &FastHist) {
        for (a, b) in self.bins.iter_mut().zip(o.bins.iter()) {
            *a += *b;
        }
        self.overflow += o.overflow;
        self.count += o.count;
        self.sum_ns += o.sum_ns;
        if o.min_ns < self.min_ns { self.min_ns = o.min_ns; }
        if o.max_ns > self.max_ns { self.max_ns = o.max_ns; }
    }
    fn pct_us(&self, q: f64) -> f64 {
        if self.count == 0 { return 0.0; }
        let target = ((self.count as f64) * q).ceil().max(1.0) as u64;
        let mut acc = 0u64;
        for (i, &c) in self.bins.iter().enumerate() {
            acc += c;
            if acc >= target {
                return ((i * HIST_STEP_NS + HIST_STEP_NS / 2) as f64) / 1000.0;
            }
        }
        (self.max_ns as f64) / 1000.0
    }
    fn mean_us(&self) -> f64 {
        if self.count == 0 { 0.0 } else { (self.sum_ns as f64 / self.count as f64) / 1000.0 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    Cached,
    SynFlood,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DriveMode {
    Closed,
    Poisson,
}

#[derive(Clone)]
struct Config {
    dev: String,
    sgid: i32,
    cpu: usize,
    threads: usize,
    card_queues: usize,
    nb_backends: usize,
    mode: DriveMode,
    workload: Workload,
    window: usize,
    rate_krps: f64,
    warmup_ms: u64,
    duration_ms: u64,
    seed: u64,
    max_tx_batch: usize,
    sync_reset: bool,
}

#[derive(Clone, Copy, Default)]
struct Inflight {
    active: bool,
    measured: bool,
    rpc_seq: u64,
    sched_tsc: u64,
    send_tsc: u64,
    src_ip: [u8; 4],
    src_port: u16,
    exp_bid: u16,
    flow_tag: u16,
}

struct ThreadResult {
    rxq_matched: usize,
    sent_measured: u64,
    done_measured: u64,
    bad: u64,
    torn: u64,
    corrupt: u64,
    misrouted: u64,
    csum_err: u64,
    lost: u64,
    send_err: u64,
    window_cap_hits: u64,
    max_inflight: usize,
    meas_s: f64,
    hist_tot: FastHist,
    hist_wire: FastHist,
}

fn probe_rss_queue(
    u: *mut UdClient,
    rx_base: *mut u8,
    tx_base: *mut u8,
    tid: usize,
    target_q: usize,
) -> (u32, usize, usize) {
    let mut comps = [RxComp::default(); 32];
    let mut repost = [0u32; 32];
    let mut fl: u32 = ((tid as u32) * 131 + 17) & 0x000f_ffff;
    let mut probes = 0usize;
    for attempt in 0..4096usize {
        if attempt > 0 {
            fl = fl.wrapping_add(1 + (tid as u32)) & 0x000f_ffff;
            unsafe { ud_set_flow(u, fl, ROCE_CARD_QPN) };
        }
        let seq = ((tid as u64) << 34) | (0x3fff_0000u64 + (attempt as u64) + 1);
        let cookie = probe_cookie(seq);
        let meta = pack_maglev_meta(seq, OP_PROBE);
        let tx_ptr = tx_base;
        let buf = unsafe { std::slice::from_raw_parts_mut(tx_ptr, MAGLEV_PKT_BYTES) };
        buf.fill(0);
        buf[26..34].copy_from_slice(&cookie.to_le_bytes());
        buf[42..50].copy_from_slice(&meta.to_le_bytes());
        let slot = 0u32;
        let slen = MAGLEV_PKT_BYTES as u32;
        let fcnt = 1u32;
        unsafe { ud_post_send_batch(u, &slot, &slen, &fcnt, 1, 1) };
        probes += 1;
        let t0 = Instant::now();
        let mut got_q: Option<usize> = None;
        while t0.elapsed() < Duration::from_millis(20) {
            let _ = unsafe { ud_drain_send_cq(u) };
            let n = unsafe { ud_poll_rx(u, comps.as_mut_ptr(), 32) };
            if n > 0 {
                let mut nr = 0usize;
                for i in 0..(n as usize) {
                    let c = comps[i];
                    repost[nr] = c.slot;
                    nr += 1;
                    if c.status == 0 && (c.byte_len as usize) >= GRH_BYTES + MAGLEV_PKT_BYTES {
                        let p = unsafe { rx_base.add((c.slot as usize) * (RX_STRIDE as usize) + GRH_BYTES) };
                        let pay = unsafe { std::slice::from_raw_parts(p, MAGLEV_PKT_BYTES) };
                        let m_in = u64::from_le_bytes(pay[42..50].try_into().unwrap());
                        let ck_in = u64::from_le_bytes(pay[26..34].try_into().unwrap());
                        if m_in == meta && ck_in == cookie {
                            got_q = Some(u64::from_le_bytes(pay[34..42].try_into().unwrap()) as usize);
                        }
                    }
                }
                unsafe { ud_repost_rx_batch(u, repost.as_ptr(), nr as i32) };
                if got_q.is_some() {
                    break;
                }
            }
        }
        if let Some(q) = got_q {
            if q == target_q {
                return (fl, q, probes);
            }
        }
    }
    (fl, 999, probes)
}

fn parse_args() -> Config {
    let args: Vec<String> = std::env::args().collect();
    let mut cfg = Config {
        dev: "mlx5_2".to_string(),
        sgid: 3,
        cpu: 4,
        threads: 4,
        card_queues: 1,
        nb_backends: 1000,
        mode: DriveMode::Closed,
        workload: Workload::Cached,
        window: 512,
        rate_krps: 0.0,
        warmup_ms: 500,
        duration_ms: 1600,
        seed: 28001,
        max_tx_batch: 16,
        sync_reset: false,
    };
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dev" => { i += 1; cfg.dev = args[i].clone(); }
            "--sgid" => { i += 1; cfg.sgid = args[i].parse().unwrap(); }
            "--cpu" => { i += 1; cfg.cpu = args[i].parse().unwrap(); }
            "--threads" => { i += 1; cfg.threads = args[i].parse().unwrap(); }
            "--card-queues" => { i += 1; cfg.card_queues = args[i].parse().unwrap(); }
            "--nb-backends" => { i += 1; cfg.nb_backends = args[i].parse().unwrap(); }
            "--mode" => {
                i += 1;
                cfg.mode = match args[i].as_str() {
                    "closed" => DriveMode::Closed,
                    "poisson" | "open" => DriveMode::Poisson,
                    other => panic!("unknown mode {other}"),
                };
            }
            "--workload" => {
                i += 1;
                cfg.workload = match args[i].as_str() {
                    "cached" => Workload::Cached,
                    "synflood" | "syn_flood" | "syn" => Workload::SynFlood,
                    other => panic!("unknown workload {other}"),
                };
            }
            "--window" => { i += 1; cfg.window = args[i].parse().unwrap(); }
            "--rate-krps" => { i += 1; cfg.rate_krps = args[i].parse().unwrap(); }
            "--warmup-ms" => { i += 1; cfg.warmup_ms = args[i].parse().unwrap(); }
            "--duration-ms" => { i += 1; cfg.duration_ms = args[i].parse().unwrap(); }
            "--seed" => { i += 1; cfg.seed = args[i].parse().unwrap(); }
            "--max-tx-batch" => { i += 1; cfg.max_tx_batch = args[i].parse().unwrap(); }
            "--sync-reset" => { cfg.sync_reset = true; }
            other => panic!("unknown arg {other}"),
        }
        i += 1;
    }
    assert!(cfg.threads >= 1 && cfg.threads <= 16, "threads must be in 1..=16");
    cfg
}

fn main() {
    let cfg = parse_args();
    pin_cpu(cfg.cpu);
    let tsc_hz = calibrate_tsc_hz(cfg.cpu);
    let ticks_to_ns = 1e9 / tsc_hz;

    let maglev_ref = Arc::new(MaglevRef::new(cfg.nb_backends));
    let b_probe = Arc::new(Barrier::new(cfg.threads));
    let b_warmup = Arc::new(Barrier::new(cfg.threads));
    let b_go = Arc::new(Barrier::new(cfg.threads));
    let b_done = Arc::new(Barrier::new(cfg.threads));

    let per_thread_win = if cfg.mode == DriveMode::Poisson {
        (cfg.window / cfg.threads).max(16).min(INFLIGHT_CAP - 1)
    } else {
        (cfg.window / cfg.threads).max(1).min(INFLIGHT_CAP - 1)
    };
    let per_thread_rate_krps = cfg.rate_krps / (cfg.threads as f64);

    let mut handles = Vec::with_capacity(cfg.threads);
    for tid in 0..cfg.threads {
        let cfg = cfg.clone();
        let maglev_ref = Arc::clone(&maglev_ref);
        let b_probe = Arc::clone(&b_probe);
        let b_warmup = Arc::clone(&b_warmup);
        let b_go = Arc::clone(&b_go);
        let b_done = Arc::clone(&b_done);

        handles.push(std::thread::spawn(move || {
            let my_cpu = cfg.cpu + tid;
            pin_cpu(my_cpu);

            let cdev = CString::new(cfg.dev.as_str()).unwrap();
            let dst_ip = [10u8, 10, 100, 2];
            let u = unsafe {
                ud_open(
                    cdev.as_ptr(),
                    cfg.sgid,
                    dst_ip.as_ptr(),
                    ROCE_CARD_QPN,
                    ROCE_QKEY,
                    (tid as u32) + 1,
                    RX_SLOTS,
                    RX_STRIDE,
                    TX_SLOTS,
                    TX_STRIDE,
                )
            };
            if u.is_null() {
                panic!("ud_open failed on thread {tid}");
            }
            let rx_base = unsafe { ud_rx_buf(u) };
            let tx_base = unsafe { ud_tx_buf(u) };

            let target_q = tid % cfg.card_queues;
            let (_fl, rxq_matched, _probes) = probe_rss_queue(u, rx_base, tx_base, tid, target_q);
            b_probe.wait();

            let mut rng = Rng64::new(cfg.seed ^ ((tid as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
            let mut rng_arr = Rng64::new(cfg.seed ^ ((tid as u64 + 17).wrapping_mul(0xbf58_476d_1ce4_e5b9)));

            let mut inflight = [Inflight::default(); INFLIGHT_CAP];
            let mut inflight_cnt: usize = 0;

            let mut hist_tot = FastHist::new();
            let mut hist_wire = FastHist::new();

            let mut local_seq: u64 = 0;
            let mut sent_measured: u64 = 0;
            let mut done_measured: u64 = 0;
            let mut bad: u64 = 0;
            let torn: u64 = 0;
            let mut corrupt: u64 = 0;
            let mut misrouted: u64 = 0;
            let mut csum_err: u64 = 0;
            let mut send_err: u64 = 0;
            let mut window_cap_hits: u64 = 0;
            let mut max_inflight: usize = 0;

            let mut comps = [RxComp::default(); 32];
            let mut repost_slots = [0u32; 32];
            let mut batch_slots = [0u32; 16];
            let mut batch_lens = [MAGLEV_PKT_BYTES as u32; 16];
            let mut batch_frags = [1u32; 16];

            let mean_gap_ticks = if per_thread_rate_krps > 0.0 {
                tsc_hz / (per_thread_rate_krps * 1e3)
            } else {
                0.0
            };

            let mut t_meas_start_tsc = 0u64;
            let mut t_meas_end_tsc = 0u64;

            for phase in 0..2 {
                let measured = phase == 1;
                let phase_ms = if measured { cfg.duration_ms } else { cfg.warmup_ms };
                if phase == 1 {
                    b_warmup.wait();
                    if tid == 0 && cfg.sync_reset {
                        println!("WARMUP_DONE");
                        let _ = std::io::stdout().flush();
                        let mut go = String::new();
                        let _ = std::io::stdin().read_line(&mut go);
                    }
                    b_go.wait();
                    t_meas_start_tsc = rdtsc_after_loads();
                }

                let t_phase_start = Instant::now();
                let mut t_next_sched = rdtsc_after_loads() as f64;
                let mut stop_sending = false;
                let mut drain_deadline: Option<Instant> = None;
                let mut last_rx = Instant::now();
                let mut iter = 0u64;

                loop {
                    iter = iter.wrapping_add(1);
                    if (iter & 0xf) == 0 {
                        let _ = unsafe { ud_drain_send_cq(u) };
                    }

                    // 1. Poll & wire-verify every returned Maglev packet!
                    let n = unsafe { ud_poll_rx(u, comps.as_mut_ptr(), 32) };
                    if n > 0 {
                        last_rx = Instant::now();
                        let t_now = rdtsc_after_loads();
                        let mut n_repost = 0usize;
                        for i in 0..(n as usize) {
                            let c = comps[i];
                            repost_slots[n_repost] = c.slot;
                            n_repost += 1;
                            if c.status != 0 || (c.byte_len as usize) != GRH_BYTES + MAGLEV_PKT_BYTES {
                                bad += 1;
                                continue;
                            }
                            let p = unsafe { rx_base.add((c.slot as usize) * (RX_STRIDE as usize) + GRH_BYTES) };
                            let pkt = unsafe { std::slice::from_raw_parts(p, MAGLEV_PKT_BYTES) };
                            let meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
                            let (rpc_seq, op) = unpack_maglev_meta(meta);
                            if op != OP_NET || rpc_seq == 0 {
                                bad += 1;
                                continue;
                            }
                            let slot_idx = (rpc_seq as usize) & INFLIGHT_MASK;
                            let slot = &mut inflight[slot_idx];
                            if !slot.active || slot.rpc_seq != rpc_seq {
                                bad += 1;
                                continue;
                            }
                            // Verify exact flow tag, inner L2 dst_mac, L3 dst_ip, src_ip, L4 ports, and RFC 1071 IPv4 checksum!
                            let got_tag = u16::from_le_bytes([pkt[50], pkt[51]]);
                            let exp_bid = slot.exp_bid as usize;
                            let exp_dmac = unsafe { *maglev_ref.backend_dmacs.get_unchecked(exp_bid) };
                            let exp_dip = unsafe { *maglev_ref.backend_ips.get_unchecked(exp_bid) };
                            if pkt[0..6] != exp_dmac || pkt[30..34] != exp_dip {
                                if misrouted < 4 {
                                    eprintln!(
                                        "MISROUTED tid={tid} phase={phase} seq={rpc_seq:#x} exp_bid={exp_bid} \
                                         got_dmac={:02x?} exp_dmac={:02x?} got_dip={:?} exp_dip={:?} \
                                         got_sip={:?} exp_sip={:?} csum={:#x} tag={:#x}/{:#x}",
                                        &pkt[0..6], exp_dmac, &pkt[30..34], exp_dip,
                                        &pkt[26..30], slot.src_ip, ipv4_checksum(&pkt[14..34]), got_tag, slot.flow_tag
                                    );
                                }
                                misrouted += 1;
                            } else if ipv4_checksum(&pkt[14..34]) != 0 {
                                csum_err += 1;
                            } else if got_tag != slot.flow_tag
                                || pkt[6..12] != [0x02, 0x4d, 0x43, 0x00, 0x00, tid as u8]
                                || pkt[26..30] != slot.src_ip
                                || pkt[34..36] != slot.src_port.to_be_bytes()
                                || pkt[36..38] != MAGLEV_DST_PORT.to_be_bytes()
                                || pkt[23] != MAGLEV_PROTO_UDP
                                || pkt[12] != 0x08
                                || pkt[13] != 0x00
                            {
                                corrupt += 1;
                            }

                            if slot.measured {
                                done_measured += 1;
                                let tot_ns = ((t_now.saturating_sub(slot.sched_tsc)) as f64 * ticks_to_ns) as u64;
                                let wire_ns = ((t_now.saturating_sub(slot.send_tsc)) as f64 * ticks_to_ns) as u64;
                                hist_tot.record_ns(tot_ns);
                                hist_wire.record_ns(wire_ns);
                            }
                            slot.active = false;
                            inflight_cnt -= 1;
                        }
                        unsafe { ud_repost_rx_batch(u, repost_slots.as_ptr(), n_repost as i32) };
                    } else if inflight_cnt > 0 && (iter & 0x3fff) == 0 && last_rx.elapsed() > Duration::from_secs(3) {
                        eprintln!("mrv280_maglev_client tid={tid} stalled >3s phase={phase} inflight={inflight_cnt}");
                        if measured {
                            t_meas_end_tsc = rdtsc_after_loads();
                        }
                        break;
                    }

                    if !stop_sending && t_phase_start.elapsed() >= Duration::from_millis(phase_ms) {
                        stop_sending = true;
                        if measured {
                            t_meas_end_tsc = rdtsc_after_loads();
                        }
                        drain_deadline = Some(Instant::now() + Duration::from_millis(1000));
                    }

                    if stop_sending {
                        if inflight_cnt == 0 {
                            break;
                        }
                        if let Some(dl) = drain_deadline {
                            if Instant::now() >= dl {
                                break;
                            }
                        }
                        continue;
                    }

                    let mut n_batch = 0usize;
                    let now_tsc = rdtsc_after_loads();
                    let batch_cap = cfg.max_tx_batch.min(16);
                    while n_batch < batch_cap {
                        if inflight_cnt >= per_thread_win {
                            if measured && cfg.mode == DriveMode::Poisson && (now_tsc as f64) >= t_next_sched {
                                window_cap_hits += 1;
                            }
                            break;
                        }
                        let t_sched = match cfg.mode {
                            DriveMode::Closed => now_tsc,
                            DriveMode::Poisson => {
                                if (now_tsc as f64) < t_next_sched {
                                    break;
                                }
                                let ts = t_next_sched as u64;
                                t_next_sched += -rng_arr.next_f64().ln() * mean_gap_ticks;
                                ts
                            }
                        };

                        local_seq += 1;
                        let rpc_seq = ((tid as u64) << 34) | (local_seq & ((1u64 << 34) - 1));
                        let tx_slot = (rpc_seq as usize) & INFLIGHT_MASK;
                        if inflight[tx_slot].active {
                            break;
                        }

                        let flow_id: u32 = match cfg.workload {
                            Workload::Cached => (local_seq as u32) & (MAGLEV_CACHED_FLOWS - 1),
                            Workload::SynFlood => (rng.next_u64() as u32) & (MAGLEV_SYNFLOOD_FLOWS - 1),
                        };
                        let (src_ip, src_port) = flow_src_ip_port(flow_id);
                        let exp_bid = maglev_ref.expected_backend(src_ip, src_port);
                        let ftag = flow_tag_for(flow_id, rpc_seq);

                        let t_send = if n_batch == 0 { now_tsc } else { rdtsc_after_loads() };
                        let tx_ptr = unsafe { tx_base.add(tx_slot * (TX_STRIDE as usize)) };
                        let buf = unsafe { std::slice::from_raw_parts_mut(tx_ptr, MAGLEV_PKT_BYTES) };
                        build_maglev_request(buf, tid as u8, rpc_seq, flow_id, src_ip, src_port);

                        batch_slots[n_batch] = tx_slot as u32;
                        batch_lens[n_batch] = MAGLEV_PKT_BYTES as u32;
                        batch_frags[n_batch] = 1;
                        n_batch += 1;

                        inflight[tx_slot] = Inflight {
                            active: true,
                            measured,
                            rpc_seq,
                            sched_tsc: t_sched,
                            send_tsc: t_send,
                            src_ip,
                            src_port,
                            exp_bid,
                            flow_tag: ftag,
                        };
                        inflight_cnt += 1;
                        if inflight_cnt > max_inflight {
                            max_inflight = inflight_cnt;
                        }
                        if measured {
                            sent_measured += 1;
                        }
                    }

                    if n_batch > 0 {
                        let force_sig = if per_thread_win <= 4 { 1 } else { 0 };
                        let rc = unsafe {
                            ud_post_send_batch(
                                u,
                                batch_slots.as_ptr(),
                                batch_lens.as_ptr(),
                                batch_frags.as_ptr(),
                                n_batch as i32,
                                force_sig,
                            )
                        };
                        if rc != 0 {
                            send_err += n_batch as u64;
                        }
                    }
                }
            }

            b_done.wait();
            let meas_s = (t_meas_end_tsc.saturating_sub(t_meas_start_tsc) as f64) / tsc_hz;
            let lost = sent_measured.saturating_sub(done_measured);
            unsafe { ud_close(u) };

            ThreadResult {
                rxq_matched,
                sent_measured,
                done_measured,
                bad,
                torn,
                corrupt,
                misrouted,
                csum_err,
                lost,
                send_err,
                window_cap_hits,
                max_inflight,
                meas_s,
                hist_tot,
                hist_wire,
            }
        }));
    }

    let mut results = Vec::with_capacity(cfg.threads);
    for h in handles {
        results.push(h.join().unwrap());
    }

    let mut tot_sent = 0u64;
    let mut tot_done = 0u64;
    let mut tot_bad = 0u64;
    let mut tot_torn = 0u64;
    let mut tot_corrupt = 0u64;
    let mut tot_misrouted = 0u64;
    let mut tot_csum_err = 0u64;
    let mut tot_lost = 0u64;
    let mut tot_send_err = 0u64;
    let mut tot_wcap = 0u64;
    let mut sum_max_inf = 0usize;
    let mut max_meas_s = 0.0f64;
    let mut h_tot = FastHist::new();
    let mut h_wire = FastHist::new();
    let mut rxqs = Vec::with_capacity(results.len());

    for r in &results {
        tot_sent += r.sent_measured;
        tot_done += r.done_measured;
        tot_bad += r.bad;
        tot_torn += r.torn;
        tot_corrupt += r.corrupt;
        tot_misrouted += r.misrouted;
        tot_csum_err += r.csum_err;
        tot_lost += r.lost;
        tot_send_err += r.send_err;
        tot_wcap += r.window_cap_hits;
        sum_max_inf += r.max_inflight;
        if r.meas_s > max_meas_s { max_meas_s = r.meas_s; }
        h_tot.merge_from(&r.hist_tot);
        h_wire.merge_from(&r.hist_wire);
        rxqs.push(r.rxq_matched.to_string());
    }

    let achieved_mrps = if max_meas_s > 0.0 { (tot_done as f64) / max_meas_s / 1e6 } else { 0.0 };
    let wire_rx_gbps = if max_meas_s > 0.0 {
        (tot_done as f64) * (ETH_WIRE_BYTES as f64) * 8.0 / max_meas_s / 1e9
    } else {
        0.0
    };
    let l2_rx_gbps = if max_meas_s > 0.0 {
        (tot_done as f64) * (ETH_L2_BYTES as f64) * 8.0 / max_meas_s / 1e9
    } else {
        0.0
    };
    let w_actual = achieved_mrps * h_wire.mean_us();
    let wl_name = match cfg.workload {
        Workload::Cached => "cached",
        Workload::SynFlood => "synflood",
    };
    let mode_name = match cfg.mode {
        DriveMode::Closed => "closed",
        DriveMode::Poisson => "poisson",
    };

    println!(
        "CLIENT_JSON {{\"mode\":\"{}\",\"workload\":\"{}\",\"threads\":{},\"card_queues\":{},\"nb_backends\":{},\
         \"window\":{},\"offered_krps\":{:.3},\"meas_s\":{:.6},\
         \"sent\":{},\"done\":{},\"achieved_mrps\":{:.6},\"wire_rx_gbps\":{:.4},\"l2_rx_gbps\":{:.4},\
         \"p50_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"mean_us\":{:.3},\
         \"wire_p50_us\":{:.3},\"wire_p99_us\":{:.3},\"wire_mean_us\":{:.3},\
         \"w_actual\":{:.2},\"max_inflight\":{},\"window_cap_hits\":{},\
         \"bad\":{},\"torn\":{},\"corrupt\":{},\"misrouted\":{},\"csum_err\":{},\"lost\":{},\"send_err\":{},\
         \"rxq_matched\":[{}]}}",
        mode_name, wl_name, cfg.threads, cfg.card_queues, cfg.nb_backends,
        cfg.window, cfg.rate_krps, max_meas_s,
        tot_sent, tot_done, achieved_mrps, wire_rx_gbps, l2_rx_gbps,
        h_tot.pct_us(0.50), h_tot.pct_us(0.99), h_tot.pct_us(0.999), h_tot.mean_us(),
        h_wire.pct_us(0.50), h_wire.pct_us(0.99), h_wire.mean_us(),
        w_actual, sum_max_inf, tot_wcap,
        tot_bad, tot_torn, tot_corrupt, tot_misrouted, tot_csum_err, tot_lost, tot_send_err,
        rxqs.join(",")
    );

    if tot_bad > 0 || tot_torn > 0 || tot_corrupt > 0 || tot_misrouted > 0 || tot_csum_err > 0 || tot_lost > 0 || tot_send_err > 0 {
        std::process::exit(1);
    }
}
