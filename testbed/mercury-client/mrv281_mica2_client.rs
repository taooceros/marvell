//! Multi-QP 100GbE non-root hardware-bypass (`IBV_QPT_UD` RoCEv2) MICA2 client
//! running on `mercury` (`mlx5_2`, NUMA 0 `cpus 4..4+T-1`) for MRV-281 (Ensō §7.3.3).
//!
//! Compiles in < 1 s directly on `mercury` with:
//!   gcc -O3 -c mrv195_verbs_shim.c -o mrv195_verbs_shim.o
//!   rustc -O mrv281_mica2_client.rs -C link-arg=mrv195_verbs_shim.o -C link-arg=-libverbs -o mrv281_mica2_client
//!
//! Features:
//!   - Faithful Ensō §7.3.3 MICA2 workloads (`50% GET / 50% SET`, Uniform random keys):
//!       * `tiny`  : `8 B` key + `8 B` value (`1,048,576` keys across 16 EREW partitions)
//!       * `small` : `16 B` key + `64 B` value (`1,048,576` keys across 16 EREW partitions)
//!   - Exact upstream `CityHash64` + deterministic zero-collision 16-partition keygen
//!     matching `saturn`'s `mrv281_host` bit-for-bit!
//!   - Disjoint partition ownership per client thread (`{p in 0..16 : p % T == tid}`) +
//!     per-key in-flight serialization so EVERY `SET` mutates the live value version in
//!     upstream MICA2 and EVERY `GET` wire-verifies EVERY SINGLE BYTE against the latest
//!     committed version (`0` val_mismatch / `0` status_err / `0` bad / `0` lost)!
//!   - Closed-loop saturation / `W=1` unloaded latency AND true open-loop Poisson arrival
//!     schedule (`t_now - t_sched`, zero coordinated omission) for Ensō Fig. 17–18 curves!

use std::collections::HashSet;
use std::ffi::CString;
use std::io::Write;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const ROCE_QKEY: u32 = 0x1111_1111;
const ROCE_CARD_QPN: u32 = 0x0001_2345;
const OP_NET: u8 = 3;
const OP_PROBE: u8 = 4;
const MICA_OP_GET: u8 = 1;
const MICA_OP_SET: u8 = 2;
const MICA_RES_SUCCESS: u8 = 0;

const SEQ_MASK: u64 = (1u64 << 38) - 1;
const GRH_BYTES: usize = 40;
const RX_SLOTS: u32 = 2048;
const RX_STRIDE: u32 = 256;
const TX_SLOTS: u32 = 2048;
const TX_STRIDE: u32 = 256;
const INFLIGHT_CAP: usize = 2048;
const INFLIGHT_MASK: usize = INFLIGHT_CAP - 1;

const MICA_PARTITIONS: usize = 16;
const MICA_KEYS_PER_PART: usize = 65_536;
const MICA_BUCKETS_PER_PART: usize = 16_384;
const MICA_BUCKET_MASK: usize = MICA_BUCKETS_PER_PART - 1;
const MICA_WIRE_HDR_BYTES: usize = 24;

const ROCE_HDR_LEN: usize = 62;
const ROCE_ICRC_LEN: usize = 4;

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
        slots: *const u32,
        lens: *const u32,
        frags: *const u32,
        count: i32,
        force_sig: i32,
    ) -> i32;
    fn ud_poll_rx(u: *mut UdClient, out: *mut RxComp, max_cqe: i32) -> i32;
    fn ud_repost_rx_batch(u: *mut UdClient, slots: *const u32, count: i32) -> i32;
    fn ud_drain_send_cq(u: *mut UdClient) -> i32;
    fn ud_close(u: *mut UdClient);
}

#[inline(always)]
fn rdtsc_after_loads() -> u64 {
    let mut aux: u32 = 0;
    unsafe { core::arch::x86_64::__rdtscp(&mut aux) }
}

fn read_cpu_khz(cpu: usize) -> u64 {
    let p = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq");
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn calibrate_tsc_hz(cpu: usize) -> f64 {
    if let Ok(s) = std::fs::read_to_string("/proc/cpuinfo") {
        for ln in s.lines() {
            if ln.starts_with("model name") {
                if let Some(pos) = ln.rfind('@') {
                    let tail = ln[pos + 1..].trim();
                    if let Some(ghz) = tail.strip_suffix("GHz") {
                        if let Ok(v) = ghz.trim().parse::<f64>() {
                            if v > 1.0 && v < 6.0 {
                                return v * 1e9;
                            }
                        }
                    }
                }
            }
        }
    }
    let _ = read_cpu_khz(cpu);
    let t0 = Instant::now();
    let c0 = rdtsc_after_loads();
    std::thread::sleep(Duration::from_millis(50));
    let c1 = rdtsc_after_loads();
    let dt = t0.elapsed().as_secs_f64();
    (c1 - c0) as f64 / dt
}

fn pin_cpu(cpu: usize) {
    unsafe {
        let mut set: [u64; 16] = [0; 16];
        set[cpu / 64] |= 1u64 << (cpu % 64);
        unsafe extern "C" {
            fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const u64) -> i32;
        }
        let _ = sched_setaffinity(0, std::mem::size_of_val(&set), set.as_ptr());
    }
}

// =============================================================================
// Bit-Exact CityHash64 & Deterministic Collision-Free 16-Partition Keygen
// =============================================================================

const CITY_K2: u64 = 0x9ae1_6a3b_2f90_404f;
const KEY_HI_SEED: u64 = 0x1234_5678_9abc_def0;

#[inline(always)]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline(always)]
fn cityhash64_8_16(key: &[u8]) -> u64 {
    let len = key.len() as u64;
    let mul = CITY_K2.wrapping_add(len.wrapping_mul(2));
    let a = u64::from_le_bytes(key[0..8].try_into().unwrap()).wrapping_add(CITY_K2);
    let b = u64::from_le_bytes(key[key.len() - 8..key.len()].try_into().unwrap());
    let c = b.rotate_right(37).wrapping_mul(mul).wrapping_add(a);
    let d = a.rotate_right(25).wrapping_add(b).wrapping_mul(mul);
    let mut x = (c ^ d).wrapping_mul(mul);
    x ^= x >> 47;
    let mut y = (d ^ x).wrapping_mul(mul);
    y ^= y >> 47;
    y.wrapping_mul(mul)
}

#[inline(always)]
fn make_key_bytes(cand: u64, key_len: usize, out: &mut [u8]) {
    out[0..8].copy_from_slice(&cand.to_le_bytes());
    if key_len == 16 {
        out[8..16].copy_from_slice(&splitmix64(cand ^ KEY_HI_SEED).to_le_bytes());
    }
}

#[inline(always)]
fn make_val_bytes(cand: u64, ver: u32, val_len: usize, out: &mut [u8]) {
    let base = cand ^ ((ver as u64) << 32);
    let n_words = val_len / 8;
    for i in 0..n_words {
        let w = splitmix64(base ^ ((i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
        out[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
    }
}

#[inline(always)]
const fn ltable_tag(key_hash: u64) -> u16 {
    let t = (key_hash & 0xffff) as u16;
    if t == 0 { 1 } else { t }
}

#[inline(always)]
const fn partition_id_for_hash(key_hash: u64) -> usize {
    ((key_hash >> 48) as usize) % MICA_PARTITIONS
}

fn generate_partition_keys(key_len: usize, keys_per_part: usize) -> Vec<Vec<(u64, u64)>> {
    let mut parts: Vec<Vec<(u64, u64)>> =
        (0..MICA_PARTITIONS).map(|_| Vec::with_capacity(keys_per_part)).collect();
    let mut seen_bt: Vec<HashSet<u32>> =
        (0..MICA_PARTITIONS).map(|_| HashSet::with_capacity(keys_per_part + 1024)).collect();
    let mut bucket_fill: Vec<Vec<u8>> =
        (0..MICA_PARTITIONS).map(|_| vec![0u8; MICA_BUCKETS_PER_PART]).collect();

    let mut remaining = MICA_PARTITIONS;
    let mut kbuf = [0u8; 16];
    let mut cand = 1u64;
    while remaining > 0 {
        make_key_bytes(cand, key_len, &mut kbuf[..key_len]);
        let h = cityhash64_8_16(&kbuf[..key_len]);
        let p = partition_id_for_hash(h);
        if parts[p].len() < keys_per_part {
            let b = ((h >> 16) as usize) & MICA_BUCKET_MASK;
            let tag = ltable_tag(h);
            let bt = ((b as u32) << 16) | (tag as u32);
            if bucket_fill[p][b] < 15 && seen_bt[p].insert(bt) {
                bucket_fill[p][b] += 1;
                parts[p].push((cand, h));
                if parts[p].len() == keys_per_part {
                    remaining -= 1;
                }
            }
        }
        cand += 1;
    }
    parts
}

#[inline(always)]
const fn pack_seq_meta(rpc_seq: u64, wire_op: u8) -> u64 {
    (rpc_seq & SEQ_MASK) | ((wire_op as u64) << 56)
}

#[inline(always)]
const fn unpack_seq_meta(meta: u64) -> (u64, u8) {
    (meta & SEQ_MASK, (meta >> 56) as u8)
}

#[inline(always)]
const fn pack_mica_meta(mica_op: u8, status: u8, key_len: u8, val_len: u8, tag32: u32) -> u64 {
    (mica_op as u64)
        | ((status as u64) << 8)
        | ((key_len as u64) << 16)
        | ((val_len as u64) << 24)
        | ((tag32 as u64) << 32)
}

#[inline(always)]
const fn unpack_mica_meta(m: u64) -> (u8, u8, u8, u8, u32) {
    (
        (m & 0xff) as u8,
        ((m >> 8) & 0xff) as u8,
        ((m >> 16) & 0xff) as u8,
        ((m >> 24) & 0xff) as u8,
        (m >> 32) as u32,
    )
}

#[inline(always)]
const fn probe_cookie(rpc_seq: u64) -> u64 {
    rpc_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x55aa_55aa_0f0f_f0f0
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
        let u = (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64));
        if u <= 1e-15 { 1e-15 } else { u }
    }
}

struct FastHist {
    bins: Vec<u64>,
    overflow: u64,
    total: u64,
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
            total: 0,
            sum_ns: 0,
            min_ns: u64::MAX,
            max_ns: 0,
        }
    }
    #[inline(always)]
    fn record_ns(&mut self, ns: u64) {
        self.total += 1;
        self.sum_ns += ns as u128;
        if ns < self.min_ns {
            self.min_ns = ns;
        }
        if ns > self.max_ns {
            self.max_ns = ns;
        }
        let b = (ns as usize) / HIST_STEP_NS;
        if b < HIST_BINS {
            self.bins[b] += 1;
        } else {
            self.overflow += 1;
        }
    }
    fn merge(&mut self, o: &FastHist) {
        self.total += o.total;
        self.sum_ns += o.sum_ns;
        self.overflow += o.overflow;
        if o.min_ns < self.min_ns {
            self.min_ns = o.min_ns;
        }
        if o.max_ns > self.max_ns {
            self.max_ns = o.max_ns;
        }
        for i in 0..HIST_BINS {
            self.bins[i] += o.bins[i];
        }
    }
    fn pct_us(&self, q: f64) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        let target = ((self.total as f64) * q).ceil() as u64;
        let mut acc = 0u64;
        for (i, &c) in self.bins.iter().enumerate() {
            acc += c;
            if acc >= target {
                return ((i * HIST_STEP_NS + HIST_STEP_NS / 2) as f64) / 1000.0;
            }
        }
        (self.max_ns as f64) / 1000.0
    }
    fn avg_us(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.sum_ns as f64) / (self.total as f64) / 1000.0
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Tiny,
    Small,
}

impl Profile {
    fn key_len(self) -> usize {
        match self {
            Profile::Tiny => 8,
            Profile::Small => 16,
        }
    }
    fn val_len(self) -> usize {
        match self {
            Profile::Tiny => 8,
            Profile::Small => 64,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Profile::Tiny => "tiny",
            Profile::Small => "small",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DriveMode {
    Closed,
    Poisson,
}

#[derive(Clone)]
struct Config {
    dev: String,
    dst_ip: String,
    gid_idx: i32,
    profile: Profile,
    mode: DriveMode,
    threads: usize,
    card_queues: usize,
    window: usize,
    rate_krps: f64,
    get_pct: u32,
    warmup_ms: u64,
    duration_ms: u64,
    base_cpu: usize,
    max_tx_batch: usize,
    sync_reset: bool,
    seed: u64,
}

#[derive(Clone, Copy, Default)]
struct Inflight {
    active: bool,
    measured: bool,
    rpc_seq: u64,
    sched_tsc: u64,
    send_tsc: u64,
    local_k: u32,
    mica_op: u8,
    cand: u64,
    key_hash: u64,
    exp_ver: u32,
    tag32: u32,
}

struct ThreadResult {
    rxq_matched: usize,
    sent_measured: u64,
    done_measured: u64,
    get_done: u64,
    set_done: u64,
    bad: u64,
    status_err: u64,
    val_mismatch: u64,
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
    let mut comps = [RxComp::default(); 8];
    let mut repost = [0u32; 8];
    let slot0: u32 = 0;
    let len0: u32 = 32;
    let frag0: u32 = 1;
    let mut seq = 1u64;
    let mut probes = 0usize;

    let mut fl: u32 = ((tid as u32) * 131 + 17) & 0x000f_ffff;
    for attempt in 0u32..4096u32 {
        if attempt > 0 {
            fl = fl.wrapping_add(1 + (tid as u32)) & 0x000f_ffff;
            unsafe { ud_set_flow(u, fl, ROCE_CARD_QPN) };
        }
        let rpc_seq = ((tid as u64) << 34) | (0x3fff_0000u64 + seq);
        seq += 1;
        probes += 1;
        let cookie = probe_cookie(rpc_seq);
        let p = unsafe { std::slice::from_raw_parts_mut(tx_base, 32) };
        p.fill(0);
        p[0..8].copy_from_slice(&pack_seq_meta(rpc_seq, OP_PROBE).to_le_bytes());
        p[8..16].copy_from_slice(&cookie.to_le_bytes());
        p[16..24].copy_from_slice(&0u64.to_le_bytes());
        p[24..32].copy_from_slice(&cookie.to_le_bytes());
        unsafe { ud_post_send_batch(u, &slot0, &len0, &frag0, 1, 1) };

        let deadline = Instant::now() + Duration::from_millis(50);
        while Instant::now() < deadline {
            let _ = unsafe { ud_drain_send_cq(u) };
            let n = unsafe { ud_poll_rx(u, comps.as_mut_ptr(), 8) };
            if n > 0 {
                let mut matched = None;
                for i in 0..(n as usize) {
                    repost[i] = comps[i].slot;
                    if comps[i].status == 0 && (comps[i].byte_len as usize) >= GRH_BYTES + 32 {
                        let rxp = unsafe {
                            std::slice::from_raw_parts(
                                rx_base.add((comps[i].slot as usize) * (RX_STRIDE as usize) + GRH_BYTES),
                                32,
                            )
                        };
                        let m = u64::from_le_bytes(rxp[0..8].try_into().unwrap());
                        let (rseq, rop) = unpack_seq_meta(m);
                        let ck = u64::from_le_bytes(rxp[8..16].try_into().unwrap());
                        if rop == OP_PROBE && rseq == rpc_seq && ck == cookie {
                            let q = u64::from_le_bytes(rxp[16..24].try_into().unwrap()) as usize;
                            matched = Some(q);
                        }
                    }
                }
                unsafe { ud_repost_rx_batch(u, repost.as_ptr(), n) };
                if let Some(q) = matched {
                    if q == target_q {
                        return (fl, q, probes);
                    }
                    break;
                }
            }
        }
    }
    panic!("probe_rss_queue failed for tid={tid} target_q={target_q}");
}

fn parse_args() -> Config {
    let mut cfg = Config {
        dev: "mlx5_2".to_string(),
        dst_ip: "10.10.100.2".to_string(),
        gid_idx: 3,
        profile: Profile::Tiny,
        mode: DriveMode::Closed,
        threads: 4,
        card_queues: 1,
        window: 512,
        rate_krps: 0.0,
        get_pct: 50,
        warmup_ms: 500,
        duration_ms: 1600,
        base_cpu: 4,
        max_tx_batch: 16,
        sync_reset: false,
        seed: 0x2810_2026_1129,
    };
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dev" => { i += 1; cfg.dev = args[i].clone(); }
            "--dst-ip" => { i += 1; cfg.dst_ip = args[i].clone(); }
            "--gid-idx" => { i += 1; cfg.gid_idx = args[i].parse().unwrap(); }
            "--profile" => {
                i += 1;
                cfg.profile = match args[i].as_str() {
                    "tiny" => Profile::Tiny,
                    "small" => Profile::Small,
                    other => panic!("unknown profile: {other}"),
                };
            }
            "--mode" => {
                i += 1;
                cfg.mode = match args[i].as_str() {
                    "closed" => DriveMode::Closed,
                    "poisson" => DriveMode::Poisson,
                    other => panic!("unknown mode: {other}"),
                };
            }
            "--threads" => { i += 1; cfg.threads = args[i].parse().unwrap(); }
            "--card-queues" => { i += 1; cfg.card_queues = args[i].parse().unwrap(); }
            "--window" => { i += 1; cfg.window = args[i].parse().unwrap(); }
            "--rate-krps" => { i += 1; cfg.rate_krps = args[i].parse().unwrap(); }
            "--get-pct" => { i += 1; cfg.get_pct = args[i].parse().unwrap(); }
            "--warmup-ms" => { i += 1; cfg.warmup_ms = args[i].parse().unwrap(); }
            "--duration-ms" => { i += 1; cfg.duration_ms = args[i].parse().unwrap(); }
            "--base-cpu" => { i += 1; cfg.base_cpu = args[i].parse().unwrap(); }
            "--max-tx-batch" => { i += 1; cfg.max_tx_batch = args[i].parse().unwrap(); }
            "--sync-reset" => { cfg.sync_reset = true; }
            "--seed" => { i += 1; cfg.seed = args[i].parse().unwrap(); }
            other => panic!("unknown arg: {other}"),
        }
        i += 1;
    }
    assert!(cfg.threads >= 1 && cfg.threads <= 16 && (MICA_PARTITIONS % cfg.threads == 0));
    cfg
}

fn main() {
    let cfg = parse_args();
    let klen = cfg.profile.key_len();
    let vlen = cfg.profile.val_len();
    let get_req_len = MICA_WIRE_HDR_BYTES + klen;
    let set_req_len = MICA_WIRE_HDR_BYTES + klen + vlen;
    let get_rep_len = MICA_WIRE_HDR_BYTES + vlen;
    let set_rep_len = MICA_WIRE_HDR_BYTES;

    let all_parts = Arc::new(generate_partition_keys(klen, MICA_KEYS_PER_PART));
    let tsc_hz = calibrate_tsc_hz(cfg.base_cpu);
    let ticks_to_ns = 1e9 / tsc_hz;

    let b_probe = Arc::new(Barrier::new(cfg.threads));
    let b_warmup = Arc::new(Barrier::new(cfg.threads));
    let b_go = Arc::new(Barrier::new(cfg.threads));
    let b_done = Arc::new(Barrier::new(cfg.threads));

    let per_thread_win = (cfg.window / cfg.threads).max(1).min(INFLIGHT_CAP - 16);
    let per_thread_rate_krps = if cfg.mode == DriveMode::Poisson && cfg.rate_krps > 0.0 {
        cfg.rate_krps / (cfg.threads as f64)
    } else {
        0.0
    };

    let mut handles = Vec::with_capacity(cfg.threads);
    for tid in 0..cfg.threads {
        let cfg = cfg.clone();
        let all_parts = Arc::clone(&all_parts);
        let b_probe = Arc::clone(&b_probe);
        let b_warmup = Arc::clone(&b_warmup);
        let b_go = Arc::clone(&b_go);
        let b_done = Arc::clone(&b_done);

        handles.push(std::thread::spawn(move || {
            pin_cpu(cfg.base_cpu + tid);

            // Collect strictly disjoint partitions owned by this client thread: `{p : p % T == tid}`
            let mut my_keys: Vec<(u64, u64)> = Vec::new();
            for p in (tid..MICA_PARTITIONS).step_by(cfg.threads) {
                my_keys.extend_from_slice(&all_parts[p]);
            }
            let n_my_keys = my_keys.len();
            let mut key_ver: Vec<u32> = vec![1u32; n_my_keys];
            let mut key_inflight: Vec<u8> = vec![0u8; n_my_keys];

            let dev_c = CString::new(cfg.dev.as_str()).unwrap();
            let octs: Vec<u8> = cfg.dst_ip.split('.').map(|s| s.parse::<u8>().unwrap()).collect();
            assert_eq!(octs.len(), 4, "invalid dst_ip: {}", cfg.dst_ip);
            let dst_ip: [u8; 4] = [octs[0], octs[1], octs[2], octs[3]];
            let init_fl: u32 = ((tid as u32) * 131 + 17) & 0x000f_ffff;
            let u = unsafe {
                ud_open(
                    dev_c.as_ptr(),
                    cfg.gid_idx,
                    dst_ip.as_ptr(),
                    ROCE_CARD_QPN,
                    ROCE_QKEY,
                    init_fl,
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
            let mut get_done: u64 = 0;
            let mut set_done: u64 = 0;
            let mut bad: u64 = 0;
            let mut status_err: u64 = 0;
            let mut val_mismatch: u64 = 0;
            let mut send_err: u64 = 0;
            let mut window_cap_hits: u64 = 0;
            let mut max_inflight: usize = 0;

            let mut comps = [RxComp::default(); 32];
            let mut repost_slots = [0u32; 32];
            let mut batch_slots = [0u32; 16];
            let mut batch_lens = [0u32; 16];
            let mut batch_frags = [1u32; 16];
            let mut exp_val_buf = [0u8; 64];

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

                    // 1. Poll & byte-for-byte wire-verify EVERY MICA2 GET & SET reply!
                    let n = unsafe { ud_poll_rx(u, comps.as_mut_ptr(), 32) };
                    if n > 0 {
                        last_rx = Instant::now();
                        let t_now = rdtsc_after_loads();
                        let mut n_repost = 0usize;
                        for i in 0..(n as usize) {
                            let c = comps[i];
                            repost_slots[n_repost] = c.slot;
                            n_repost += 1;
                            if c.status != 0 || (c.byte_len as usize) < GRH_BYTES + MICA_WIRE_HDR_BYTES {
                                bad += 1;
                                continue;
                            }
                            let pay_len = (c.byte_len as usize) - GRH_BYTES;
                            let p = unsafe { rx_base.add((c.slot as usize) * (RX_STRIDE as usize) + GRH_BYTES) };
                            let rep = unsafe { std::slice::from_raw_parts(p, pay_len) };

                            let w0 = u64::from_le_bytes(rep[0..8].try_into().unwrap());
                            let (rpc_seq, wire_op) = unpack_seq_meta(w0);
                            if wire_op != OP_NET || rpc_seq == 0 {
                                bad += 1;
                                continue;
                            }
                            let slot_idx = (rpc_seq as usize) & INFLIGHT_MASK;
                            let slot = &mut inflight[slot_idx];
                            if !slot.active || slot.rpc_seq != rpc_seq {
                                bad += 1;
                                continue;
                            }

                            let w1 = u64::from_le_bytes(rep[8..16].try_into().unwrap());
                            let w2 = u64::from_le_bytes(rep[16..24].try_into().unwrap());
                            let (rop, rstatus, _rkl, rvl, rtag32) = unpack_mica_meta(w1);

                            let lk = slot.local_k as usize;
                            if rop != slot.mica_op || rtag32 != slot.tag32 || w2 != slot.key_hash {
                                if bad < 4 {
                                    eprintln!(
                                        "HEADER_MISMATCH tid={tid} seq={rpc_seq:#x} op={rop}/{} tag={rtag32:#x}/{:#x} hash={w2:#x}/{:#x}",
                                        slot.mica_op, slot.tag32, slot.key_hash
                                    );
                                }
                                bad += 1;
                            } else if rstatus != MICA_RES_SUCCESS {
                                if status_err < 4 {
                                    eprintln!(
                                        "STATUS_ERR tid={tid} seq={rpc_seq:#x} op={rop} status={rstatus} cand={} ver={}",
                                        slot.cand, slot.exp_ver
                                    );
                                }
                                status_err += 1;
                            } else if slot.mica_op == MICA_OP_GET {
                                if pay_len != get_rep_len || (rvl as usize) != vlen {
                                    bad += 1;
                                } else {
                                    make_val_bytes(slot.cand, slot.exp_ver, vlen, &mut exp_val_buf[..vlen]);
                                    if &rep[24..24 + vlen] != &exp_val_buf[..vlen] {
                                        if val_mismatch < 4 {
                                            eprintln!(
                                                "VAL_MISMATCH tid={tid} seq={rpc_seq:#x} cand={} ver={} got={:02x?} exp={:02x?}",
                                                slot.cand,
                                                slot.exp_ver,
                                                &rep[24..24 + vlen.min(16)],
                                                &exp_val_buf[..vlen.min(16)]
                                            );
                                        }
                                        val_mismatch += 1;
                                    }
                                }
                                if slot.measured {
                                    get_done += 1;
                                }
                            } else {
                                // MICA_OP_SET
                                if pay_len != set_rep_len || rvl != 0 {
                                    bad += 1;
                                } else {
                                    // Commit new value version for future GETs on this key!
                                    key_ver[lk] = slot.exp_ver;
                                }
                                if slot.measured {
                                    set_done += 1;
                                }
                            }

                            key_inflight[lk] = 0;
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
                        eprintln!("mrv281_mica2_client tid={tid} stalled >3s phase={phase} inflight={inflight_cnt}");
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

                    // 2. Issue next batch of Uniform 50% GET / 50% SET requests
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

                        // Uniform random key from this thread's disjoint keyset (skip any currently in-flight key)
                        let r = rng.next_u64();
                        let mut lk = (r as usize) % n_my_keys;
                        while key_inflight[lk] != 0 {
                            lk += 1;
                            if lk == n_my_keys {
                                lk = 0;
                            }
                        }
                        key_inflight[lk] = 1;
                        let (cand, key_hash) = my_keys[lk];

                        let is_get = (((r >> 32) % 100) as u32) < cfg.get_pct;
                        let mica_op = if is_get { MICA_OP_GET } else { MICA_OP_SET };
                        let exp_ver = if is_get { key_ver[lk] } else { key_ver[lk].wrapping_add(1).max(1) };
                        let tag32 = ((cand as u32) ^ exp_ver ^ (rpc_seq as u32)) as u32;
                        let req_len = if is_get { get_req_len } else { set_req_len };

                        let t_send = if n_batch == 0 { now_tsc } else { rdtsc_after_loads() };
                        let tx_ptr = unsafe { tx_base.add(tx_slot * (TX_STRIDE as usize)) };
                        let buf = unsafe { std::slice::from_raw_parts_mut(tx_ptr, req_len) };
                        buf[0..8].copy_from_slice(&pack_seq_meta(rpc_seq, OP_NET).to_le_bytes());
                        buf[8..16].copy_from_slice(
                            &pack_mica_meta(
                                mica_op,
                                0,
                                klen as u8,
                                if is_get { 0 } else { vlen as u8 },
                                tag32,
                            )
                            .to_le_bytes(),
                        );
                        buf[16..24].copy_from_slice(&key_hash.to_le_bytes());
                        make_key_bytes(cand, klen, &mut buf[24..24 + klen]);
                        if !is_get {
                            make_val_bytes(cand, exp_ver, vlen, &mut buf[24 + klen..24 + klen + vlen]);
                        }

                        batch_slots[n_batch] = tx_slot as u32;
                        batch_lens[n_batch] = req_len as u32;
                        batch_frags[n_batch] = 1;
                        n_batch += 1;

                        inflight[tx_slot] = Inflight {
                            active: true,
                            measured,
                            rpc_seq,
                            sched_tsc: t_sched,
                            send_tsc: t_send,
                            local_k: lk as u32,
                            mica_op,
                            cand,
                            key_hash,
                            exp_ver,
                            tag32,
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
                get_done,
                set_done,
                bad,
                status_err,
                val_mismatch,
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
    let mut tot_get = 0u64;
    let mut tot_set = 0u64;
    let mut tot_bad = 0u64;
    let mut tot_status_err = 0u64;
    let mut tot_val_mismatch = 0u64;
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
        tot_get += r.get_done;
        tot_set += r.set_done;
        tot_bad += r.bad;
        tot_status_err += r.status_err;
        tot_val_mismatch += r.val_mismatch;
        tot_lost += r.lost;
        tot_send_err += r.send_err;
        tot_wcap += r.window_cap_hits;
        sum_max_inf += r.max_inflight;
        if r.meas_s > max_meas_s {
            max_meas_s = r.meas_s;
        }
        h_tot.merge(&r.hist_tot);
        h_wire.merge(&r.hist_wire);
        rxqs.push(r.rxq_matched);
    }

    let mops = if max_meas_s > 0.0 { (tot_done as f64) / max_meas_s / 1e6 } else { 0.0 };
    // Wire bytes on response direction (L2 = 62 RoCE + pay + 4 ICRC + 4 FCS; + 20 preamble/IFG)
    let get_rep_wire = (ROCE_HDR_LEN + get_rep_len + ROCE_ICRC_LEN + 4 + 20) as f64;
    let set_rep_wire = (ROCE_HDR_LEN + set_rep_len + ROCE_ICRC_LEN + 4 + 20) as f64;
    let get_req_wire = (ROCE_HDR_LEN + get_req_len + ROCE_ICRC_LEN + 4 + 20) as f64;
    let set_req_wire = (ROCE_HDR_LEN + set_req_len + ROCE_ICRC_LEN + 4 + 20) as f64;
    let tx_wire_gbps = if max_meas_s > 0.0 {
        ((tot_get as f64) * get_req_wire + (tot_set as f64) * set_req_wire) * 8.0 / max_meas_s / 1e9
    } else {
        0.0
    };
    let rx_wire_gbps = if max_meas_s > 0.0 {
        ((tot_get as f64) * get_rep_wire + (tot_set as f64) * set_rep_wire) * 8.0 / max_meas_s / 1e9
    } else {
        0.0
    };
    let w_actual = mops * h_wire.avg_us();
    let offered_mops = if max_meas_s > 0.0 { (tot_sent as f64) / max_meas_s / 1e6 } else { 0.0 };

    println!(
        "{{\"profile\":\"{}\",\"mode\":\"{}\",\"threads\":{},\"card_queues\":{},\"window\":{},\
         \"target_rate_krps\":{:.1},\"offered_mops\":{:.4},\"mops\":{:.4},\
         \"req_wire_gbps\":{:.3},\"rep_wire_gbps\":{:.3},\"wire_gbps\":{:.3},\
         \"sent\":{},\"done\":{},\"get_done\":{},\"set_done\":{},\"meas_s\":{:.4},\
         \"bad\":{},\"status_err\":{},\"val_mismatch\":{},\"lost\":{},\"send_err\":{},\
         \"window_cap_hits\":{},\"max_inflight\":{},\"w_actual\":{:.1},\
         \"p50_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3},\"p999_us\":{:.3},\"avg_us\":{:.3},\
         \"wire_p50_us\":{:.3},\"wire_p99_us\":{:.3},\"wire_avg_us\":{:.3},\
         \"rxqs\":{:?}}}",
        cfg.profile.name(),
        match cfg.mode { DriveMode::Closed => "closed", DriveMode::Poisson => "poisson" },
        cfg.threads,
        cfg.card_queues,
        cfg.window,
        cfg.rate_krps,
        offered_mops,
        mops,
        tx_wire_gbps,
        rx_wire_gbps,
        tx_wire_gbps.max(rx_wire_gbps),
        tot_sent,
        tot_done,
        tot_get,
        tot_set,
        max_meas_s,
        tot_bad,
        tot_status_err,
        tot_val_mismatch,
        tot_lost,
        tot_send_err,
        tot_wcap,
        sum_max_inf,
        w_actual,
        h_tot.pct_us(0.50),
        h_tot.pct_us(0.95),
        h_tot.pct_us(0.99),
        h_tot.pct_us(0.999),
        h_tot.avg_us(),
        h_wire.pct_us(0.50),
        h_wire.pct_us(0.99),
        h_wire.avg_us(),
        rxqs,
    );
    if tot_bad + tot_status_err + tot_val_mismatch + tot_lost + tot_send_err > 0 {
        std::process::exit(1);
    }
}
