//! MRV-283 Multi-QP Pure `64 B` Raw Ethernet (`IBV_QPT_RAW_PACKET`) Maglev Client on `mercury`
//! (`mlx5_2`, installed at `/home/hongtao/.local/bin/mrv-raw-client` with `cap_net_raw+ep`).
//!
//! Extends `mrv282_raw_client.rs` (100% flag-compatible) with:
//! - `--single-flow`: ALL threads transmit the exact same single 5-tuple flow (`flow_id = 0`)
//!   with per-thread strict FIFO sequence monotonicity audit (`ooo == 0` enforced!).
//! - `--cqe-compress`: enables userspace `mlx5dv_create_cq` RX CQE compression (`libmlx5`)
//!   to test whether `mercury` CX-5 PCIe Gen3 x16 RX CQE DMA limits multiflow throughput.
//!
//! Compiles directly on `mercury` with:
//!   gcc -O3 -c mrv283_raw_verbs_shim.c -o mrv283_raw_verbs_shim.o
//!   rustc -O -D warnings mrv283_raw_client.rs -C link-arg=mrv283_raw_verbs_shim.o \
//!         -C link-arg=-lmlx5 -C link-arg=-libverbs -o mrv-raw-client

use std::ffi::CString;
use std::io::Write;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

const RAW_PKT_BYTES: usize = 60;
const RAW256_L2_BYTES: usize = 252;
const ETH_L2_BYTES: usize = RAW_PKT_BYTES + 4; // 64 B
const ETH_WIRE_BYTES: usize = ETH_L2_BYTES + 20; // 84 B -> 148.81 Mpps on 100GbE
const ETH256_L2_BYTES: usize = RAW256_L2_BYTES + 4; // 256 B
const ETH256_WIRE_BYTES: usize = ETH256_L2_BYTES + 20; // 276 B -> 45.29 Mpps on 100GbE

const LINE0_MAGIC: u64 = 0x5A01_A501_C301_3C01;
const LINE1_MAGIC: u64 = 0x5A12_A512_C312_3C12;
const LINE2_MAGIC: u64 = 0x5A23_A523_C323_3C23;
const LINE3_MAGIC: u64 = 0x5A34_A534_C334_3C34;

#[inline(always)]
const fn line_tag(seq: u64, magic: u64) -> u64 {
    seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ magic
}

#[inline(always)]
fn verify_252_payload(pkt: &[u8]) -> Result<u64, u32> {
    let rpc_seq = u64::from_le_bytes(pkt[48..56].try_into().unwrap());
    let mut bad = 0u32;
    if u64::from_le_bytes(pkt[56..64].try_into().unwrap()) != line_tag(rpc_seq, LINE0_MAGIC) {
        bad |= 1;
    }
    let t1 = line_tag(rpc_seq, LINE1_MAGIC);
    if u64::from_le_bytes(pkt[64..72].try_into().unwrap()) != t1
        || u64::from_le_bytes(pkt[120..128].try_into().unwrap()) != t1
    {
        bad |= 2;
    }
    let t2 = line_tag(rpc_seq, LINE2_MAGIC);
    if u64::from_le_bytes(pkt[128..136].try_into().unwrap()) != t2
        || u64::from_le_bytes(pkt[184..192].try_into().unwrap()) != t2
    {
        bad |= 4;
    }
    let t3 = line_tag(rpc_seq, LINE3_MAGIC);
    if u64::from_le_bytes(pkt[192..200].try_into().unwrap()) != t3
        || u64::from_le_bytes(pkt[244..252].try_into().unwrap()) != t3
    {
        bad |= 8;
    }
    if bad == 0 { Ok(rpc_seq) } else { Err(bad) }
}

const OP_NET: u8 = 3;
const OP_PROBE: u8 = 4;
const RAW_SEQ_MASK: u64 = (1u64 << 48) - 1;
const LOCAL_SEQ_MASK: u64 = (1u64 << 40) - 1;

const RX_SLOTS: u32 = 4096;
const RX_STRIDE: u32 = 256;
const TX_SLOTS: u32 = 4096;
const TX_STRIDE: u32 = 128;
const INFLIGHT_CAP: usize = 4096;
const INFLIGHT_MASK: usize = INFLIGHT_CAP - 1;

const MAGLEV_M: usize = 65_537;
const MAGLEV_VIP_IP: [u8; 4] = [192, 168, 1, 1];
const MAGLEV_VIP_MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x01, 0x01];
const MAGLEV_DST_PORT: u16 = 80;
const MAGLEV_PROTO_UDP: u8 = 17;
const MAGLEV_CACHED_FLOWS: usize = 16;
const MAGLEV_SYNFLOOD_FLOWS: u32 = 1 << 20;

#[repr(C)]
struct RawClient {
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
    fn raw_open_ex2(
        dev_name: *const i8,
        match_src_mac: *const u8,
        rx_slots: u32,
        rx_stride: u32,
        tx_slots: u32,
        tx_stride: u32,
        cqe_compress: i32,
        empw_enable: i32,
        empw_max_pkts: i32,
    ) -> *mut RawClient;
    fn raw_rx_buf(r: *mut RawClient) -> *mut u8;
    fn raw_tx_buf(r: *mut RawClient) -> *mut u8;
    fn raw_max_inline(r: *mut RawClient) -> u32;
    fn raw_cqe_compress_active(r: *mut RawClient) -> u32;
    fn raw_empw_active(r: *mut RawClient) -> u32;
    fn raw_empw_max_pkts(r: *mut RawClient) -> u32;
    fn raw_empw_wqes(r: *mut RawClient) -> u64;
    fn raw_empw_pkts(r: *mut RawClient) -> u64;
    fn raw_empw_wqebbs(r: *mut RawClient) -> u64;
    fn raw_send_cq_errs(r: *mut RawClient) -> u64;
    fn raw_reset_tx_stats(r: *mut RawClient);
    fn raw_post_send_batch(
        r: *mut RawClient,
        tx_slots: *const u32,
        lens: *const u32,
        count: i32,
        force_sig: i32,
    ) -> i32;
    fn raw_drain_send_cq(r: *mut RawClient) -> i32;
    fn raw_poll_rx(r: *mut RawClient, out: *mut RxComp, max_n: i32) -> i32;
    fn raw_repost_rx_batch(r: *mut RawClient, slots: *const u32, count: i32) -> i32;
    fn raw_close(r: *mut RawClient);

    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const u64) -> i32;
}

#[inline(always)]
fn rdtsc_after_loads() -> u64 {
    let mut aux: u32 = 0;
    unsafe { std::arch::x86_64::__rdtscp(&mut aux) }
}

fn read_cpu_khz(cpu: usize) -> u64 {
    let p = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq");
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn calibrate_tsc_hz(cpu: usize) -> f64 {
    let t0 = Instant::now();
    let c0 = rdtsc_after_loads();
    std::thread::sleep(Duration::from_millis(25));
    let c1 = rdtsc_after_loads();
    let dt = t0.elapsed().as_secs_f64();
    let _ = read_cpu_khz(cpu);
    (c1.saturating_sub(c0) as f64) / dt
}

fn pin_cpu(cpu: usize) {
    let mut mask = [0u64; 16];
    mask[cpu / 64] = 1u64 << (cpu % 64);
    unsafe {
        let _ = sched_setaffinity(0, std::mem::size_of_val(&mask), mask.as_ptr());
    }
}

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
            let ip = backend_ip_bytes_for(i);
            backend_ips.push(ip);
            backend_dmacs.push(backend_dmac_for(i));
            let ip_word = u32::from_le_bytes(ip);
            let (h1, h2) = jhash_1word_2hashes(ip_word, 0, 1);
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
        let sp_be = src_port.to_be_bytes();
        let dp_be = MAGLEV_DST_PORT.to_be_bytes();
        let w2 = u32::from_le_bytes([sp_be[0], sp_be[1], dp_be[0], dp_be[1]]);
        let h = jhash_3words(w0, w1, w2, 0);
        self.lut[(h as usize) % MAGLEV_M]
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

const IPV4_REQ_BASE_SUM: u32 = 0x4500 + 0x002e + 0x4011 + 0xc0a8 + 0x0101;

#[inline(always)]
fn ipv4_req_csum_fast(ip_id_be: u16, src_ip: [u8; 4]) -> u16 {
    let mut s = IPV4_REQ_BASE_SUM
        + (ip_id_be as u32)
        + (u16::from_be_bytes([src_ip[0], src_ip[1]]) as u32)
        + (u16::from_be_bytes([src_ip[2], src_ip[3]]) as u32);
    s = (s & 0xffff) + (s >> 16);
    s = (s & 0xffff) + (s >> 16);
    !(s as u16)
}

#[inline(always)]
const fn pack_raw_meta(rpc_seq: u64, op: u8) -> u64 {
    (rpc_seq & RAW_SEQ_MASK) | ((op as u64) << 56)
}

#[inline(always)]
const fn unpack_raw_meta(meta: u64) -> (u64, u8) {
    (meta & RAW_SEQ_MASK, (meta >> 56) as u8)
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
const fn payload_magic32(flow_id: u32, rpc_seq: u64) -> u32 {
    flow_id.wrapping_mul(0x9e37_79b1) ^ (rpc_seq as u32) ^ 0x2820_cafe
}

#[inline(always)]
fn build_raw_maglev_request(
    pkt: &mut [u8],
    tid: u8,
    rpc_seq: u64,
    flow_id: u32,
    src_ip: [u8; 4],
    src_port: u16,
    op: u8,
) {
    pkt[0..6].copy_from_slice(&MAGLEV_VIP_MAC);
    pkt[6..12].copy_from_slice(&[0x02, 0x4d, 0x43, 0x00, 0x00, tid]);
    pkt[12] = 0x08;
    pkt[13] = 0x00;

    let ip_id = (rpc_seq & 0xffff) as u16;
    let csum = ipv4_req_csum_fast(ip_id, src_ip);
    pkt[14] = 0x45;
    pkt[15] = 0x00;
    pkt[16..18].copy_from_slice(&46u16.to_be_bytes());
    pkt[18..20].copy_from_slice(&ip_id.to_be_bytes());
    pkt[20] = 0x00;
    pkt[21] = 0x00;
    pkt[22] = 64;
    pkt[23] = MAGLEV_PROTO_UDP;
    pkt[24..26].copy_from_slice(&csum.to_be_bytes());
    pkt[26..30].copy_from_slice(&src_ip);
    pkt[30..34].copy_from_slice(&MAGLEV_VIP_IP);

    pkt[34..36].copy_from_slice(&src_port.to_be_bytes());
    pkt[36..38].copy_from_slice(&MAGLEV_DST_PORT.to_be_bytes());
    pkt[38..40].copy_from_slice(&26u16.to_be_bytes());
    pkt[40] = 0;
    pkt[41] = 0;

    let meta = pack_raw_meta(rpc_seq, op);
    let tag = flow_tag_for(flow_id, rpc_seq);
    pkt[42..50].copy_from_slice(&meta.to_le_bytes());
    pkt[50..52].copy_from_slice(&tag.to_le_bytes());
    if op == OP_PROBE {
        let cookie = probe_cookie(rpc_seq);
        pkt[52..60].copy_from_slice(&cookie.to_le_bytes());
    } else {
        let magic = payload_magic32(flow_id, rpc_seq);
        pkt[52..56].copy_from_slice(&flow_id.to_le_bytes());
        pkt[56..60].copy_from_slice(&magic.to_le_bytes());
    }
}

struct Rng64(u64);
impl Rng64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed })
    }
    #[inline(always)]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    #[inline(always)]
    fn next_f64(&mut self) -> f64 {
        let v = (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64));
        if v < 1e-12 { 1e-12 } else { v }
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
        if ns < self.min_ns {
            self.min_ns = ns;
        }
        if ns > self.max_ns {
            self.max_ns = ns;
        }
        let idx = (ns as usize) / HIST_STEP_NS;
        if idx < HIST_BINS {
            self.bins[idx] += 1;
        } else {
            self.overflow += 1;
        }
    }
    fn merge(&mut self, o: &FastHist) {
        for (a, b) in self.bins.iter_mut().zip(o.bins.iter()) {
            *a += *b;
        }
        self.overflow += o.overflow;
        self.count += o.count;
        self.sum_ns += o.sum_ns;
        if o.min_ns < self.min_ns {
            self.min_ns = o.min_ns;
        }
        if o.max_ns > self.max_ns {
            self.max_ns = o.max_ns;
        }
    }
    fn pct_us(&self, q: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let target = ((self.count as f64) * q).ceil() as u64;
        let mut acc = 0u64;
        for (i, &c) in self.bins.iter().enumerate() {
            acc += c;
            if acc >= target {
                return ((i * HIST_STEP_NS + HIST_STEP_NS / 2) as f64) / 1000.0;
            }
        }
        (HIST_MAX_NS as f64) / 1000.0
    }
    fn mean_us(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            (self.sum_ns as f64 / self.count as f64) / 1000.0
        }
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
    TxOnly,
    RxOnly256,
}

#[derive(Clone)]
struct Config {
    dev: String,
    base_cpu: usize,
    threads: usize,
    card_queues: usize,
    nb_backends: usize,
    workload: Workload,
    mode: DriveMode,
    window: usize,
    rate_krps: f64,
    warmup_ms: u64,
    duration_ms: u64,
    max_tx_batch: usize,
    seed: u64,
    sync_reset: bool,
    dst_ip_only: bool,
    single_flow: bool,
    cqe_compress: bool,
    resp256: bool,
    empw: bool,
    empw_max_pkts: i32,
}

#[derive(Clone, Copy, Default)]
struct CachedFlow {
    flow_id: u32,
    src_ip: [u8; 4],
    src_port: u16,
    exp_bid: u16,
    rx_queue: usize,
}

#[derive(Clone, Copy, Default)]
struct Inflight {
    active: bool,
    measured: bool,
    rpc_seq: u64,
    sched_tsc: u64,
    send_tsc: u64,
    flow_id: u32,
    src_ip: [u8; 4],
    src_port: u16,
    exp_bid: u16,
    flow_tag: u16,
    magic32: u32,
}

struct ThreadResult {
    sent_measured: u64,
    done_measured: u64,
    bad: u64,
    torn: u64,
    corrupt: u64,
    misrouted: u64,
    csum_err: u64,
    ooo: u64,
    lost: u64,
    send_err: u64,
    window_cap_hits: u64,
    max_inflight: usize,
    meas_s: f64,
    cqe_compress_active: bool,
    empw_active: bool,
    empw_max_pkts_actual: u32,
    empw_wqes: u64,
    empw_pkts: u64,
    empw_wqebbs: u64,
    send_cq_errs: u64,
    hist_tot: FastHist,
    hist_wire: FastHist,
}

fn probe_balanced_cached_flows(
    r: *mut RawClient,
    rx_base: *mut u8,
    tx_base: *mut u8,
    card_queues: usize,
    maglev_ref: &MaglevRef,
) -> (Vec<CachedFlow>, usize) {
    let cq = card_queues.max(1);
    let per_q_target = if MAGLEV_CACHED_FLOWS % cq == 0 {
        MAGLEV_CACHED_FLOWS / cq
    } else {
        1
    };
    let mut per_q_cnt = vec![0usize; cq];
    let mut chosen: Vec<CachedFlow> = Vec::with_capacity(MAGLEV_CACHED_FLOWS);
    let mut comps = [RxComp::default(); 32];
    let mut repost = [0u32; 32];
    let mut probe_seq: u64 = 1;
    let mut total_probes = 0usize;

    let mut cand_fid: u32 = 0;
    while chosen.len() < MAGLEV_CACHED_FLOWS && cand_fid < 4096 {
        let (src_ip, src_port) = flow_src_ip_port(cand_fid);
        let mut got_q: Option<usize> = None;

        for _retry in 0..3 {
            let rpc_seq = probe_seq;
            probe_seq += 1;
            total_probes += 1;
            let tx_slot = (rpc_seq as u32) & ((TX_SLOTS - 1) as u32);
            let tx_ptr = unsafe { tx_base.add((tx_slot as usize) * (TX_STRIDE as usize)) };
            let buf = unsafe { std::slice::from_raw_parts_mut(tx_ptr, RAW_PKT_BYTES) };
            build_raw_maglev_request(buf, 0, rpc_seq, cand_fid, src_ip, src_port, OP_PROBE);
            let len = RAW_PKT_BYTES as u32;
            let _ = unsafe { raw_post_send_batch(r, &tx_slot, &len, 1, 1) };

            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(8) {
                let _ = unsafe { raw_drain_send_cq(r) };
                let n = unsafe { raw_poll_rx(r, comps.as_mut_ptr(), 32) };
                if n > 0 {
                    for i in 0..(n as usize) {
                        repost[i] = comps[i].slot;
                        if comps[i].status == 0 && (comps[i].byte_len as usize) >= RAW_PKT_BYTES {
                            let p = unsafe { rx_base.add((comps[i].slot as usize) * (RX_STRIDE as usize)) };
                            let pkt = unsafe { std::slice::from_raw_parts(p, RAW_PKT_BYTES) };
                            let meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
                            let (rseq, op) = unpack_raw_meta(meta);
                            if op == OP_PROBE && rseq == rpc_seq {
                                let rx_q = u32::from_le_bytes(pkt[52..56].try_into().unwrap()) as usize;
                                got_q = Some(rx_q);
                            }
                        }
                    }
                    unsafe { raw_repost_rx_batch(r, repost.as_ptr(), n) };
                    if got_q.is_some() {
                        break;
                    }
                }
            }
            if got_q.is_some() {
                break;
            }
        }

        if let Some(q) = got_q {
            if q < cq && per_q_cnt[q] < per_q_target {
                per_q_cnt[q] += 1;
                let exp_bid = maglev_ref.expected_backend(src_ip, src_port);
                chosen.push(CachedFlow {
                    flow_id: cand_fid,
                    src_ip,
                    src_port,
                    exp_bid,
                    rx_queue: q,
                });
            }
        }
        cand_fid += 1;
    }

    while chosen.len() < MAGLEV_CACHED_FLOWS {
        let fid = chosen.len() as u32;
        let (src_ip, src_port) = flow_src_ip_port(fid);
        let exp_bid = maglev_ref.expected_backend(src_ip, src_port);
        chosen.push(CachedFlow {
            flow_id: fid,
            src_ip,
            src_port,
            exp_bid,
            rx_queue: 0,
        });
    }

    (chosen, total_probes)
}

fn parse_args() -> Config {
    let args: Vec<String> = std::env::args().collect();
    let mut cfg = Config {
        dev: "mlx5_2".to_string(),
        base_cpu: 4,
        threads: 16,
        card_queues: 16,
        nb_backends: 1000,
        workload: Workload::Cached,
        mode: DriveMode::Closed,
        window: 1024,
        rate_krps: 0.0,
        warmup_ms: 500,
        duration_ms: 1600,
        max_tx_batch: 32,
        seed: 283,
        sync_reset: false,
        dst_ip_only: false,
        single_flow: false,
        cqe_compress: false,
        resp256: false,
        empw: false,
        empw_max_pkts: 14,
    };
    let mut i = 1;
    while i < args.len() {
        let k = args[i].as_str();
        let next = |i: &mut usize| -> String {
            *i += 1;
            args[*i].clone()
        };
        match k {
            "--dev" => cfg.dev = next(&mut i),
            "--cpu" => cfg.base_cpu = next(&mut i).parse().unwrap(),
            "--threads" => cfg.threads = next(&mut i).parse().unwrap(),
            "--card-queues" => cfg.card_queues = next(&mut i).parse().unwrap(),
            "--nb-backends" => cfg.nb_backends = next(&mut i).parse().unwrap(),
            "--workload" => {
                cfg.workload = match next(&mut i).as_str() {
                    "cached" => Workload::Cached,
                    "synflood" | "syn" => Workload::SynFlood,
                    other => panic!("unknown workload {other}"),
                };
            }
            "--mode" => {
                cfg.mode = match next(&mut i).as_str() {
                    "closed" => DriveMode::Closed,
                    "poisson" | "open" => DriveMode::Poisson,
                    "txonly" => DriveMode::TxOnly,
                    "rxonly256" => DriveMode::RxOnly256,
                    other => panic!("unknown mode {other}"),
                };
            }
            "--window" => cfg.window = next(&mut i).parse().unwrap(),
            "--rate-krps" => cfg.rate_krps = next(&mut i).parse().unwrap(),
            "--warmup-ms" => cfg.warmup_ms = next(&mut i).parse().unwrap(),
            "--duration-ms" => cfg.duration_ms = next(&mut i).parse().unwrap(),
            "--max-tx-batch" => cfg.max_tx_batch = next(&mut i).parse().unwrap(),
            "--seed" => cfg.seed = next(&mut i).parse().unwrap(),
            "--sync-reset" => cfg.sync_reset = true,
            "--dst-ip-only" => cfg.dst_ip_only = true,
            "--single-flow" => cfg.single_flow = true,
            "--cqe-compress" => cfg.cqe_compress = true,
            "--resp256" => cfg.resp256 = true,
            "--empw" => cfg.empw = true,
            "--empw-max-pkts" => cfg.empw_max_pkts = next(&mut i).parse().unwrap(),
            other => panic!("unknown arg {other}"),
        }
        i += 1;
    }
    assert!(cfg.threads >= 1 && cfg.threads <= 28, "threads must be 1..=28");
    cfg
}

fn main() {
    let cfg = parse_args();
    let tsc_hz = calibrate_tsc_hz(cfg.base_cpu);
    let ticks_to_ns = 1e9 / tsc_hz;

    let maglev_ref = Arc::new(MaglevRef::new(cfg.nb_backends));
    let shared_cached_flows: Arc<Mutex<Vec<CachedFlow>>> = Arc::new(Mutex::new(Vec::new()));
    let shared_max_inline: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
    let shared_probe_cnt: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));

    let b_probe = Arc::new(Barrier::new(cfg.threads));
    let b_warmup = Arc::new(Barrier::new(cfg.threads));
    let b_go = Arc::new(Barrier::new(cfg.threads));
    let b_done = Arc::new(Barrier::new(cfg.threads));

    let per_thread_win = (cfg.window / cfg.threads).max(1).min(INFLIGHT_CAP / 2);
    let per_thread_rate_krps = if cfg.mode == DriveMode::Poisson {
        cfg.rate_krps / (cfg.threads as f64)
    } else {
        0.0
    };

    let mut handles = Vec::with_capacity(cfg.threads);
    for tid in 0..cfg.threads {
        let cfg = cfg.clone();
        let maglev_ref = Arc::clone(&maglev_ref);
        let shared_cached_flows = Arc::clone(&shared_cached_flows);
        let shared_max_inline = Arc::clone(&shared_max_inline);
        let shared_probe_cnt = Arc::clone(&shared_probe_cnt);
        let b_probe = Arc::clone(&b_probe);
        let b_warmup = Arc::clone(&b_warmup);
        let b_go = Arc::clone(&b_go);
        let b_done = Arc::clone(&b_done);

        handles.push(std::thread::spawn(move || {
            let cpu = cfg.base_cpu + tid;
            pin_cpu(cpu);

            let dev_c = CString::new(cfg.dev.as_str()).unwrap();
            let my_src_mac: [u8; 6] = [0x02, 0x4d, 0x43, 0x00, 0x00, tid as u8];
            let r = unsafe {
                raw_open_ex2(
                    dev_c.as_ptr(),
                    my_src_mac.as_ptr(),
                    RX_SLOTS,
                    RX_STRIDE,
                    TX_SLOTS,
                    TX_STRIDE,
                    if cfg.cqe_compress { 1 } else { 0 },
                    if cfg.empw { 1 } else { 0 },
                    cfg.empw_max_pkts,
                )
            };
            if r.is_null() {
                panic!("raw_open_ex2 failed on thread {tid}");
            }
            let rx_base = unsafe { raw_rx_buf(r) };
            let tx_base = unsafe { raw_tx_buf(r) };
            let max_inl = unsafe { raw_max_inline(r) };
            let comp_active = unsafe { raw_cqe_compress_active(r) != 0 };
            let empw_active = unsafe { raw_empw_active(r) != 0 };
            let empw_max_pkts_actual = unsafe { raw_empw_max_pkts(r) };

            if tid == 0 {
                *shared_max_inline.lock().unwrap() = max_inl;
                if cfg.mode == DriveMode::TxOnly || cfg.mode == DriveMode::RxOnly256 || cfg.resp256 || cfg.single_flow || cfg.card_queues <= 1 {
                    let mut flows = Vec::with_capacity(MAGLEV_CACHED_FLOWS);
                    for f in 0..MAGLEV_CACHED_FLOWS {
                        let fid = if cfg.single_flow { 0u32 } else { f as u32 };
                        let (sip, sp) = flow_src_ip_port(fid);
                        flows.push(CachedFlow {
                            flow_id: fid,
                            src_ip: sip,
                            src_port: sp,
                            exp_bid: maglev_ref.expected_backend(sip, sp),
                            rx_queue: 0,
                        });
                    }
                    *shared_probe_cnt.lock().unwrap() = 0;
                    *shared_cached_flows.lock().unwrap() = flows;
                } else {
                    let (flows, pcnt) = probe_balanced_cached_flows(
                        r,
                        rx_base,
                        tx_base,
                        cfg.card_queues,
                        &maglev_ref,
                    );
                    *shared_probe_cnt.lock().unwrap() = pcnt;
                    *shared_cached_flows.lock().unwrap() = flows;
                }
            }
            b_probe.wait();

            let cached_flows_vec = shared_cached_flows.lock().unwrap().clone();
            let mut cached_flows = [CachedFlow::default(); MAGLEV_CACHED_FLOWS];
            for (idx, f) in cached_flows_vec.iter().take(MAGLEV_CACHED_FLOWS).enumerate() {
                cached_flows[idx] = *f;
            }
            let single_f = cached_flows[0];

            let mut rng = Rng64::new(cfg.seed ^ ((tid as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
            let mut rng_arr = Rng64::new(cfg.seed ^ ((tid as u64 + 17).wrapping_mul(0xbf58_476d_1ce4_e5b9)));

            let mut inflight = [Inflight::default(); INFLIGHT_CAP];
            let mut inflight_cnt: usize = 0;

            let mut hist_tot = FastHist::new();
            let mut hist_wire = FastHist::new();

            let mut local_seq: u64 = 0;
            let mut expected_rx_local_seq: u64 = 0;
            let mut sent_measured: u64 = 0;
            let mut done_measured: u64 = 0;
            let mut bad: u64 = 0;
            let torn: u64 = 0;
            let mut corrupt: u64 = 0;
            let mut misrouted: u64 = 0;
            let mut csum_err: u64 = 0;
            let mut ooo: u64 = 0;
            let mut send_err: u64 = 0;
            let mut window_cap_hits: u64 = 0;
            let mut max_inflight: usize = 0;

            let mut comps = [RxComp::default(); 64];
            let mut repost_slots = [0u32; 128];
            let mut repost_cnt: usize = 0;
            let mut batch_slots = [0u32; 64];
            let batch_lens = [RAW_PKT_BYTES as u32; 64];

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
                    if repost_cnt > 0 {
                        unsafe { raw_repost_rx_batch(r, repost_slots.as_ptr(), repost_cnt as i32) };
                        repost_cnt = 0;
                    }
                    for s in inflight.iter_mut() {
                        s.active = false;
                    }
                    inflight_cnt = 0;
                    expected_rx_local_seq = 0;
                    ooo = 0;
                    b_warmup.wait();
                    if cfg.mode == DriveMode::TxOnly {
                        let _ = unsafe { raw_drain_send_cq(r) };
                        if tid == 0 {
                            std::thread::sleep(Duration::from_millis(30));
                        }
                        b_warmup.wait();
                    }
                    if tid == 0 && cfg.sync_reset {
                        println!("WARMUP_DONE");
                        let _ = std::io::stdout().flush();
                        let mut go = String::new();
                        let _ = std::io::stdin().read_line(&mut go);
                    }
                    b_go.wait();
                    unsafe { raw_reset_tx_stats(r) };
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
                    if cfg.mode == DriveMode::TxOnly || (iter & 0xf) == 0 {
                        let _ = unsafe { raw_drain_send_cq(r) };
                    }
                    let n = unsafe { raw_poll_rx(r, comps.as_mut_ptr(), 64) };
                    if n > 0 {
                        last_rx = Instant::now();
                        let t_now = rdtsc_after_loads();
                        for i in 0..(n as usize) {
                            let c = comps[i];
                            repost_slots[repost_cnt] = c.slot;
                            repost_cnt += 1;
                            let exp_len = if cfg.resp256 || cfg.mode == DriveMode::RxOnly256 {
                                RAW256_L2_BYTES
                            } else {
                                RAW_PKT_BYTES
                            };
                            if c.status != 0 || (c.byte_len as usize) != exp_len {
                                if bad < 4 {
                                    eprintln!("BAD_LEN tid={tid} status={} byte_len={} exp={exp_len}", c.status, c.byte_len);
                                }
                                bad += 1;
                                continue;
                            }
                            let p = unsafe { rx_base.add((c.slot as usize) * (RX_STRIDE as usize)) };
                            if cfg.mode == DriveMode::RxOnly256 {
                                let pkt = unsafe { std::slice::from_raw_parts(p, RAW256_L2_BYTES) };
                                match verify_252_payload(pkt) {
                                    Ok(_) => {
                                        if measured {
                                            done_measured += 1;
                                        }
                                    }
                                    Err(mask) => {
                                        if corrupt < 4 {
                                            eprintln!("CORRUPT256_RXONLY tid={tid} mask={mask:#x}");
                                        }
                                        corrupt += 1;
                                    }
                                }
                                continue;
                            }
                            if cfg.resp256 {
                                let pkt = unsafe { std::slice::from_raw_parts(p, RAW256_L2_BYTES) };
                                let rpc_seq = match verify_252_payload(pkt) {
                                    Ok(s) => s,
                                    Err(mask) => {
                                        if corrupt < 4 {
                                            eprintln!("CORRUPT256 tid={tid} mask={mask:#x}");
                                        }
                                        corrupt += 1;
                                        continue;
                                    }
                                };
                                let slot_idx = (rpc_seq as usize) & INFLIGHT_MASK;
                                let slot = &mut inflight[slot_idx];
                                if !slot.active || slot.rpc_seq != rpc_seq {
                                    bad += 1;
                                    continue;
                                }
                                if slot.measured {
                                    let lseq = rpc_seq & LOCAL_SEQ_MASK;
                                    if expected_rx_local_seq == 0 {
                                        expected_rx_local_seq = lseq;
                                    }
                                    if lseq != expected_rx_local_seq {
                                        ooo += 1;
                                    }
                                    expected_rx_local_seq = lseq + 1;
                                }
                            } else {
                                let pkt = unsafe { std::slice::from_raw_parts(p, RAW_PKT_BYTES) };
                                let meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
                                let (rpc_seq, op) = unpack_raw_meta(meta);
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

                                // Per-thread strict FIFO order check (critical for single-flow `ooo == 0` audit!)
                                if slot.measured {
                                    let lseq = rpc_seq & LOCAL_SEQ_MASK;
                                    if expected_rx_local_seq == 0 {
                                        expected_rx_local_seq = lseq;
                                    }
                                    if lseq != expected_rx_local_seq {
                                        if cfg.single_flow && ooo < 4 {
                                            eprintln!("OOO tid={tid} got={lseq} exp={expected_rx_local_seq}");
                                        }
                                        ooo += 1;
                                    }
                                    expected_rx_local_seq = lseq + 1;
                                }

                                let got_tag = u16::from_le_bytes([pkt[50], pkt[51]]);
                                let got_fid = u32::from_le_bytes(pkt[52..56].try_into().unwrap());
                                let got_magic = u32::from_le_bytes(pkt[56..60].try_into().unwrap());
                                let exp_bid = slot.exp_bid as usize;
                                let exp_dmac = if cfg.dst_ip_only {
                                    MAGLEV_VIP_MAC
                                } else {
                                    unsafe { *maglev_ref.backend_dmacs.get_unchecked(exp_bid) }
                                };
                                let exp_dip = unsafe { *maglev_ref.backend_ips.get_unchecked(exp_bid) };

                                if pkt[0..6] != exp_dmac || pkt[30..34] != exp_dip {
                                    if misrouted < 4 {
                                        eprintln!("MISROUTED tid={tid} seq={rpc_seq:#x} exp_bid={exp_bid}");
                                    }
                                    misrouted += 1;
                                } else if !cfg.dst_ip_only && ipv4_checksum(&pkt[14..34]) != 0 {
                                    if csum_err < 4 {
                                        eprintln!("CSUM_ERR tid={tid} seq={rpc_seq:#x}");
                                    }
                                    csum_err += 1;
                                } else if got_tag != slot.flow_tag
                                    || got_fid != slot.flow_id
                                    || got_magic != slot.magic32
                                    || pkt[6..12] != my_src_mac
                                    || pkt[26..30] != slot.src_ip
                                    || pkt[34..36] != slot.src_port.to_be_bytes()
                                    || pkt[36..38] != MAGLEV_DST_PORT.to_be_bytes()
                                    || pkt[23] != MAGLEV_PROTO_UDP
                                    || pkt[12] != 0x08
                                    || pkt[13] != 0x00
                                {
                                    corrupt += 1;
                                }
                            }
                            let rpc_seq_done = if cfg.resp256 {
                                let pkt = unsafe { std::slice::from_raw_parts(p, RAW256_L2_BYTES) };
                                u64::from_le_bytes(pkt[48..56].try_into().unwrap())
                            } else {
                                let pkt = unsafe { std::slice::from_raw_parts(p, RAW_PKT_BYTES) };
                                unpack_raw_meta(u64::from_le_bytes(pkt[42..50].try_into().unwrap())).0
                            };
                            let slot = &mut inflight[(rpc_seq_done as usize) & INFLIGHT_MASK];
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
                        if repost_cnt > 0 {
                            while repost_cnt > 0 {
                                let chunk = repost_cnt.min(64);
                                unsafe { raw_repost_rx_batch(r, repost_slots.as_ptr(), chunk as i32) };
                                repost_slots.copy_within(chunk..repost_cnt, 0);
                                repost_cnt -= chunk;
                            }
                        }
                    } else if cfg.mode != DriveMode::TxOnly
                        && cfg.mode != DriveMode::RxOnly256
                        && inflight_cnt > 0
                        && (iter & 0x3fff) == 0
                        && last_rx.elapsed() > Duration::from_secs(3)
                    {
                        eprintln!("mrv283_raw_client tid={tid} stalled >3s phase={phase} inflight={inflight_cnt}");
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
                        if cfg.mode == DriveMode::TxOnly || cfg.mode == DriveMode::RxOnly256 || inflight_cnt == 0 {
                            break;
                        }
                        if let Some(dl) = drain_deadline {
                            if Instant::now() >= dl {
                                break;
                            }
                        }
                        continue;
                    }

                    if cfg.mode == DriveMode::RxOnly256 {
                        continue;
                    }
                    let mut n_batch = 0usize;
                    let now_tsc = rdtsc_after_loads();
                    let batch_cap = cfg.max_tx_batch.min(64);
                    while n_batch < batch_cap {
                        if cfg.mode != DriveMode::TxOnly && inflight_cnt >= per_thread_win {
                            if measured && cfg.mode == DriveMode::Poisson && (now_tsc as f64) >= t_next_sched {
                                window_cap_hits += 1;
                            }
                            break;
                        }
                        let t_sched = match cfg.mode {
                            DriveMode::Closed | DriveMode::TxOnly | DriveMode::RxOnly256 => now_tsc,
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
                        let rpc_seq = ((tid as u64) << 40) | (local_seq & LOCAL_SEQ_MASK);
                        let tx_slot = (rpc_seq as usize) & INFLIGHT_MASK;
                        if cfg.mode != DriveMode::TxOnly && inflight[tx_slot].active {
                            break;
                        }

                        let (flow_id, src_ip, src_port, exp_bid) = if cfg.single_flow {
                            (single_f.flow_id, single_f.src_ip, single_f.src_port, single_f.exp_bid)
                        } else {
                            match cfg.workload {
                                Workload::Cached => {
                                    let cf = cached_flows[((local_seq as usize) + tid) & (MAGLEV_CACHED_FLOWS - 1)];
                                    (cf.flow_id, cf.src_ip, cf.src_port, cf.exp_bid)
                                }
                                Workload::SynFlood => {
                                    let fid = (rng.next_u64() as u32) & (MAGLEV_SYNFLOOD_FLOWS - 1);
                                    let (sip, sp) = flow_src_ip_port(fid);
                                    let bid = maglev_ref.expected_backend(sip, sp);
                                    (fid, sip, sp, bid)
                                }
                            }
                        };
                        let ftag = flow_tag_for(flow_id, rpc_seq);
                        let magic = payload_magic32(flow_id, rpc_seq);

                        let tx_ptr = unsafe { tx_base.add(tx_slot * (TX_STRIDE as usize)) };
                        let buf = unsafe { std::slice::from_raw_parts_mut(tx_ptr, RAW_PKT_BYTES) };
                        build_raw_maglev_request(buf, tid as u8, rpc_seq, flow_id, src_ip, src_port, OP_NET);

                        batch_slots[n_batch] = tx_slot as u32;
                        n_batch += 1;

                        if cfg.mode != DriveMode::TxOnly {
                            inflight[tx_slot] = Inflight {
                                active: true,
                                measured,
                                rpc_seq,
                                sched_tsc: t_sched,
                                send_tsc: now_tsc,
                                flow_id,
                                src_ip,
                                src_port,
                                exp_bid,
                                flow_tag: ftag,
                                magic32: magic,
                            };
                            inflight_cnt += 1;
                            if inflight_cnt > max_inflight {
                                max_inflight = inflight_cnt;
                            }
                        }
                        if measured && cfg.mode != DriveMode::TxOnly {
                            sent_measured += 1;
                        }
                    }

                    if n_batch > 0 {
                        let force_sig = if per_thread_win <= 4 { 1 } else { 0 };
                        let rc = unsafe {
                            raw_post_send_batch(
                                r,
                                batch_slots.as_ptr(),
                                batch_lens.as_ptr(),
                                n_batch as i32,
                                force_sig,
                            )
                        };
                        if rc == 0 {
                            if measured && cfg.mode == DriveMode::TxOnly {
                                sent_measured += n_batch as u64;
                                done_measured += n_batch as u64;
                            }
                        } else if cfg.mode == DriveMode::TxOnly {
                            // SQ temporarily full at 100GbE wire rate: drain send CQ, not an error!
                            let _ = unsafe { raw_drain_send_cq(r) };
                        } else {
                            send_err += n_batch as u64;
                        }
                    }
                }
            }

            b_done.wait();
            let meas_s = (t_meas_end_tsc.saturating_sub(t_meas_start_tsc) as f64) / tsc_hz;
            let lost = sent_measured.saturating_sub(done_measured);
            let empw_wqes = unsafe { raw_empw_wqes(r) };
            let empw_pkts = unsafe { raw_empw_pkts(r) };
            let empw_wqebbs = unsafe { raw_empw_wqebbs(r) };
            let send_cq_errs = unsafe { raw_send_cq_errs(r) };
            unsafe { raw_close(r) };

            ThreadResult {
                sent_measured,
                done_measured,
                bad,
                torn,
                corrupt,
                misrouted,
                csum_err,
                ooo,
                lost,
                send_err,
                window_cap_hits,
                max_inflight,
                meas_s,
                cqe_compress_active: comp_active,
                empw_active,
                empw_max_pkts_actual,
                empw_wqes,
                empw_pkts,
                empw_wqebbs,
                send_cq_errs,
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
    let mut tot_ooo = 0u64;
    let mut tot_lost = 0u64;
    let mut tot_send_err = 0u64;
    let mut tot_wcap = 0u64;
    let mut sum_max_inf = 0usize;
    let mut max_meas_s = 0.0f64;
    let mut all_comp_active = cfg.cqe_compress;
    let mut all_empw_active = cfg.empw;
    let mut empw_max_pkts_actual = 0u32;
    let mut tot_empw_wqes = 0u64;
    let mut tot_empw_pkts = 0u64;
    let mut tot_empw_wqebbs = 0u64;
    let mut tot_send_cq_errs = 0u64;
    let mut h_tot = FastHist::new();
    let mut h_wire = FastHist::new();

    for r in &results {
        tot_sent += r.sent_measured;
        tot_done += r.done_measured;
        tot_bad += r.bad;
        tot_torn += r.torn;
        tot_corrupt += r.corrupt;
        tot_misrouted += r.misrouted;
        tot_csum_err += r.csum_err;
        tot_ooo += r.ooo;
        tot_lost += r.lost;
        tot_send_err += r.send_err;
        tot_wcap += r.window_cap_hits;
        sum_max_inf += r.max_inflight;
        if r.meas_s > max_meas_s {
            max_meas_s = r.meas_s;
        }
        if !r.cqe_compress_active {
            all_comp_active = false;
        }
        if !r.empw_active {
            all_empw_active = false;
        }
        empw_max_pkts_actual = r.empw_max_pkts_actual;
        tot_empw_wqes += r.empw_wqes;
        tot_empw_pkts += r.empw_pkts;
        tot_empw_wqebbs += r.empw_wqebbs;
        tot_send_cq_errs += r.send_cq_errs;
        h_tot.merge(&r.hist_tot);
        h_wire.merge(&r.hist_wire);
    }

    let achieved_mrps = if max_meas_s > 0.0 {
        (tot_done as f64) / max_meas_s / 1e6
    } else {
        0.0
    };
    let l2_b = if cfg.resp256 || cfg.mode == DriveMode::RxOnly256 { ETH256_L2_BYTES } else { ETH_L2_BYTES };
    let wire_b = if cfg.resp256 || cfg.mode == DriveMode::RxOnly256 { ETH256_WIRE_BYTES } else { ETH_WIRE_BYTES };
    let wire_rx_gbps = achieved_mrps * (wire_b as f64) * 8.0 / 1000.0;
    let l2_rx_gbps = achieved_mrps * (l2_b as f64) * 8.0 / 1000.0;
    let flows_snap = shared_cached_flows.lock().unwrap();
    let mut q_dist = vec![0usize; cfg.card_queues.max(1)];
    for f in flows_snap.iter() {
        if f.rx_queue < q_dist.len() {
            q_dist[f.rx_queue] += 1;
        }
    }
    let q_dist_str = q_dist.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",");
    let max_inl = *shared_max_inline.lock().unwrap();
    let probe_cnt = *shared_probe_cnt.lock().unwrap();

    let empw_pkts_per_wqe = if tot_empw_wqes > 0 {
        (tot_empw_pkts as f64) / (tot_empw_wqes as f64)
    } else {
        0.0
    };
    let empw_h2d_bytes_per_pkt = if tot_empw_pkts > 0 {
        ((tot_empw_wqebbs as f64) * 64.0) / (tot_empw_pkts as f64)
    } else {
        0.0
    };

    println!(
        "CLIENT_JSON {{\"workload\":\"{}\",\"mode\":\"{}\",\"single_flow\":{},\"cqe_compress\":{},\"cqe_compress_active\":{},\
         \"empw\":{},\"empw_active\":{},\"empw_max_pkts\":{},\"empw_wqes\":{},\"empw_pkts_per_wqe\":{:.3},\"empw_h2d_bytes_per_pkt\":{:.2},\"send_cq_errs\":{},\
         \"dst_ip_only\":{},\"threads\":{},\"card_queues\":{},\"window\":{},\"rate_krps\":{:.3},\
         \"max_inline\":{},\"probes\":{},\"cached_q_dist\":[{}],\"l2_bytes\":{},\"wire_bytes\":{},\
         \"sent\":{},\"done\":{},\"meas_s\":{:.6},\"achieved_mrps\":{:.6},\"wire_rx_gbps\":{:.4},\"l2_rx_gbps\":{:.4},\
         \"p50_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"mean_us\":{:.3},\"max_us\":{:.3},\
         \"wire_p50_us\":{:.3},\"wire_p99_us\":{:.3},\"max_inflight\":{},\"window_cap_hits\":{},\
         \"bad\":{},\"torn\":{},\"corrupt\":{},\"misrouted\":{},\"csum_err\":{},\"ooo\":{},\"lost\":{},\"send_err\":{}}}",
        match cfg.workload { Workload::Cached => "cached", Workload::SynFlood => "synflood" },
        match cfg.mode { DriveMode::Closed => "closed", DriveMode::Poisson => "poisson", DriveMode::TxOnly => "txonly", DriveMode::RxOnly256 => "rxonly256" },
        cfg.single_flow,
        cfg.cqe_compress,
        all_comp_active,
        cfg.empw,
        all_empw_active,
        empw_max_pkts_actual,
        tot_empw_wqes,
        empw_pkts_per_wqe,
        empw_h2d_bytes_per_pkt,
        tot_send_cq_errs,
        cfg.dst_ip_only,
        cfg.threads,
        cfg.card_queues,
        cfg.window,
        cfg.rate_krps,
        max_inl,
        probe_cnt,
        q_dist_str,
        l2_b,
        wire_b,
        tot_sent,
        tot_done,
        max_meas_s,
        achieved_mrps,
        wire_rx_gbps,
        l2_rx_gbps,
        h_tot.pct_us(0.50),
        h_tot.pct_us(0.95),
        h_tot.pct_us(0.99),
        h_tot.pct_us(0.999),
        h_tot.mean_us(),
        (h_tot.max_ns as f64) / 1000.0,
        h_wire.pct_us(0.50),
        h_wire.pct_us(0.99),
        sum_max_inf,
        tot_wcap,
        tot_bad,
        tot_torn,
        tot_corrupt,
        tot_misrouted,
        tot_csum_err,
        tot_ooo,
        tot_lost,
        tot_send_err
    );

    let ooo_fail = cfg.single_flow && tot_ooo > 0;
    if tot_bad > 0 || tot_torn > 0 || tot_corrupt > 0 || tot_misrouted > 0 || tot_csum_err > 0 || tot_lost > 0 || tot_send_err > 0 || tot_send_cq_errs > 0 || ooo_fail {
        std::process::exit(1);
    }
}
