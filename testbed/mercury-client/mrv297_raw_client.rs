//! MRV-297 Unified 64 B Raw-Ethernet Client on `mercury` (`mlx5_2`, `IBV_QPT_RAW_PACKET`).
//!
//! Supports all three MRV-297 paper experiments over pure 64 B Ethernet/IPv4/UDP:
//!   - `--workload echo`:    MRV-313 Figure 1 open-loop Poisson offered-load sweep (up to 85+ Mpps)
//!   - `--workload bimodal`: MRV-314 Shinjuku/Shenango bimodal service time (95% short + 5% long,
//!                           separate short/long latency histograms)
//!   - `--workload lock`:    MRV-315 Zipf-contended multi-hop chained transactions (`LOCK -> READ* -> UNLOCK`,
//!                           strict W=1 per coroutine, measuring Committed TPS, Abort Rate, Lock Hold Time, Tx Latency)
//!
//! Compiles on `mercury` against the unmodified `mrv283_raw_verbs_shim.o`:
//!   rustc -O -D warnings mrv297_raw_client.rs -C link-arg=/tmp/mrv291/mrv283_raw_verbs_shim.o \
//!         -C link-arg=-lmlx5 -C link-arg=-libverbs -o /tmp/mrv297_raw_client

use std::convert::TryInto;
use std::ffi::CString;
use std::io::Write;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const RAW_PKT_BYTES: usize = 60;
const OP_NET: u8 = 3;
const RAW_SEQ_MASK: u64 = (1u64 << 48) - 1;
const LOCAL_SEQ_MASK: u64 = (1u64 << 40) - 1;

const CLASS_SHORT: u8 = 0;
const CLASS_LONG: u8 = 1;

const LOCK_OP_ACQUIRE: u8 = 1;
const LOCK_OP_READ: u8 = 2;
const LOCK_OP_RELEASE: u8 = 3;
const LOCK_STATUS_OK: u8 = 0;

const MAGLEV_VIP_IP: [u8; 4] = [192, 168, 1, 1];
const MAGLEV_VIP_MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x01, 0x01];
const MAGLEV_DST_PORT: u16 = 80;
const MAGLEV_PROTO_UDP: u8 = 17;

const RX_SLOTS: u32 = 4096;
const RX_STRIDE: u32 = 256;
const TX_SLOTS: u32 = 4096;
const TX_STRIDE: u32 = 128;
const INFLIGHT_CAP: usize = 4096;
const INFLIGHT_MASK: usize = INFLIGHT_CAP - 1;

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
    fn raw_open_ex(
        dev_name: *const i8,
        match_src_mac: *const u8,
        rx_slots: u32,
        rx_stride: u32,
        tx_slots: u32,
        tx_stride: u32,
        cqe_compress: i32,
    ) -> *mut RawClient;
    fn raw_rx_buf(r: *mut RawClient) -> *mut u8;
    fn raw_tx_buf(r: *mut RawClient) -> *mut u8;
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

fn calibrate_tsc_hz() -> f64 {
    let t0 = Instant::now();
    let c0 = rdtsc_after_loads();
    std::thread::sleep(Duration::from_millis(30));
    let c1 = rdtsc_after_loads();
    (c1.saturating_sub(c0) as f64) / t0.elapsed().as_secs_f64()
}

fn pin_cpu(cpu: usize) {
    let mut mask = [0u64; 16];
    mask[cpu / 64] = 1u64 << (cpu % 64);
    unsafe {
        let _ = sched_setaffinity(0, std::mem::size_of_val(&mask), mask.as_ptr());
    }
}

#[inline(always)]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline(always)]
const fn pack_meta_flags(rpc_seq: u64, flags: u8, op: u8) -> u64 {
    (rpc_seq & RAW_SEQ_MASK) | ((flags as u64) << 48) | ((op as u64) << 56)
}

#[inline(always)]
const fn unpack_meta_flags(meta: u64) -> (u64, u8, u8) {
    (
        meta & RAW_SEQ_MASK,
        ((meta >> 48) & 0xff) as u8,
        ((meta >> 56) & 0xff) as u8,
    )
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
const fn flow_tag_for(key: u32, rpc_seq: u64) -> u16 {
    ((key ^ (rpc_seq as u32) ^ 0xa55a) & 0xffff) as u16
}

#[inline(always)]
const fn payload_magic32(key: u32, rpc_seq: u64) -> u32 {
    key.wrapping_mul(0x9e37_79b1) ^ (rpc_seq as u32) ^ 0x2820_cafe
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

fn build_base_pkt(tid: u8, flow_id: u32) -> [u8; RAW_PKT_BYTES] {
    let mut pkt = [0u8; RAW_PKT_BYTES];
    let (src_ip, src_port) = flow_src_ip_port(flow_id);
    pkt[0..6].copy_from_slice(&MAGLEV_VIP_MAC);
    pkt[6..12].copy_from_slice(&[0x02, 0x4d, 0x43, 0x00, 0x00, tid]);
    pkt[12] = 0x08;
    pkt[13] = 0x00;
    pkt[14] = 0x45;
    pkt[16..18].copy_from_slice(&46u16.to_be_bytes());
    pkt[22] = 64;
    pkt[23] = MAGLEV_PROTO_UDP;
    pkt[26..30].copy_from_slice(&src_ip);
    pkt[30..34].copy_from_slice(&MAGLEV_VIP_IP);
    let csum = ipv4_checksum(&pkt[14..34]);
    pkt[24..26].copy_from_slice(&csum.to_be_bytes());
    pkt[34..36].copy_from_slice(&src_port.to_be_bytes());
    pkt[36..38].copy_from_slice(&MAGLEV_DST_PORT.to_be_bytes());
    pkt[38..40].copy_from_slice(&26u16.to_be_bytes());
    pkt
}

#[inline(always)]
fn stamp_pkt(dst: &mut [u8], base: &[u8; RAW_PKT_BYTES], rpc_seq: u64, flags: u8, key: u32, aux32: u32) {
    dst[..RAW_PKT_BYTES].copy_from_slice(base);
    let meta = pack_meta_flags(rpc_seq, flags, OP_NET);
    let tag = flow_tag_for(key, rpc_seq);
    dst[42..50].copy_from_slice(&meta.to_le_bytes());
    dst[50..52].copy_from_slice(&tag.to_le_bytes());
    dst[52..56].copy_from_slice(&key.to_le_bytes());
    dst[56..60].copy_from_slice(&aux32.to_le_bytes());
}

// Fine-grained 0.1 us histogram up to 5000 us + coarse tail up to 50 ms
struct Hist {
    fine: Vec<u64>,   // 0..50000 -> 0.1 us bins (0..5000 us)
    coarse: Vec<u64>, // 0..4500  -> 10 us bins (5000..50000 us)
    overflow: u64,
    total: u64,
    sum_us: f64,
}

impl Hist {
    fn new() -> Self {
        Self {
            fine: vec![0u64; 50_000],
            coarse: vec![0u64; 4_500],
            overflow: 0,
            total: 0,
            sum_us: 0.0,
        }
    }
    #[inline(always)]
    fn record(&mut self, us: f64) {
        self.total += 1;
        self.sum_us += us;
        if us < 5000.0 {
            let b = ((us * 10.0) as usize).min(49_999);
            self.fine[b] += 1;
        } else if us < 50_000.0 {
            let b = (((us - 5000.0) * 0.1) as usize).min(4_499);
            self.coarse[b] += 1;
        } else {
            self.overflow += 1;
        }
    }
    fn merge(&mut self, o: &Hist) {
        for (a, b) in self.fine.iter_mut().zip(&o.fine) {
            *a += *b;
        }
        for (a, b) in self.coarse.iter_mut().zip(&o.coarse) {
            *a += *b;
        }
        self.overflow += o.overflow;
        self.total += o.total;
        self.sum_us += o.sum_us;
    }
    fn pct(&self, q: f64) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        let target = ((self.total as f64) * q).ceil() as u64;
        let mut acc = 0u64;
        for (i, &c) in self.fine.iter().enumerate() {
            acc += c;
            if acc >= target {
                return (i as f64 + 0.5) * 0.1;
            }
        }
        for (i, &c) in self.coarse.iter().enumerate() {
            acc += c;
            if acc >= target {
                return 5000.0 + (i as f64 + 0.5) * 10.0;
            }
        }
        50_000.0
    }
    fn mean(&self) -> f64 {
        if self.total > 0 { self.sum_us / self.total as f64 } else { 0.0 }
    }
}

struct Zipf {
    cdf: Vec<f64>,
}

impl Zipf {
    fn new(n: usize, s: f64) -> Self {
        let mut cdf = Vec::with_capacity(n);
        let mut acc = 0.0;
        for k in 1..=n {
            acc += 1.0 / (k as f64).powf(s);
            cdf.push(acc);
        }
        for v in &mut cdf {
            *v /= acc;
        }
        Self { cdf }
    }
    #[inline(always)]
    fn sample(&self, u: f64) -> u32 {
        match self.cdf.binary_search_by(|v| v.partial_cmp(&u).unwrap_or(std::cmp::Ordering::Less)) {
            Ok(i) => i as u32,
            Err(i) => i.min(self.cdf.len() - 1) as u32,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    Echo,
    Bimodal,
    Lock,
}

#[derive(Clone, Copy)]
struct Inflight {
    rpc_seq: u64,
    t0: u64,
    key: u32,
    aux32: u32,
    flags: u8,
    coro_id: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoroPhase {
    Idle,
    Acquire,
    Read(u8),
    Release,
}

#[derive(Clone, Copy)]
struct CoroState {
    phase: CoroPhase,
    lock_id: u32,
    tx_id: u32,
    t_tx_start: u64,
    t_lock_acq: u64,
    backoff_until: u64,
    in_meas: bool,
}

struct ThrOut {
    done: u64,
    bad: u64,
    lost: u64,
    dt_s: f64,
    h_all: Hist,
    h_short: Hist,
    h_long: Hist,
    tx_commits: u64,
    tx_aborts: u64,
    h_tx: Hist,
    h_hold: Hist,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut dev = "mlx5_2".to_string();
    let mut wl = Workload::Echo;
    let mut threads = 8usize;
    let mut window = 1024usize;
    let mut dur_s = 1.5f64;
    let mut warmup_s = 0.4f64;
    let mut rate_krps = 0.0f64;
    let mut long_pct = 5.0f64;
    let mut coros_per_thr = 8usize;
    let mut hops = 3usize;
    let mut num_locks = 1024usize;
    let mut zipf_s = 0.99f64;
    let mut abort_backoff_ns = 0u64;
    let mut cqe_compress = 0i32;
    let mut seed = 29700u64;
    let mut sync_reset = false;

    let mut i = 1;
    while i < args.len() {
        let k = args[i].as_str();
        let next = |idx: usize| args.get(idx + 1).cloned().unwrap_or_default();
        match k {
            "--dev" => { dev = next(i); i += 2; }
            "--workload" => {
                wl = match next(i).as_str() {
                    "bimodal" => Workload::Bimodal,
                    "lock" => Workload::Lock,
                    _ => Workload::Echo,
                };
                i += 2;
            }
            "--threads" => { threads = next(i).parse().unwrap(); i += 2; }
            "--window" => { window = next(i).parse().unwrap(); i += 2; }
            "--dur" => { dur_s = next(i).parse().unwrap(); i += 2; }
            "--warmup" => { warmup_s = next(i).parse().unwrap(); i += 2; }
            "--rate-krps" => { rate_krps = next(i).parse().unwrap(); i += 2; }
            "--long-pct" => { long_pct = next(i).parse().unwrap(); i += 2; }
            "--coros-per-thr" => { coros_per_thr = next(i).parse().unwrap(); i += 2; }
            "--hops" => { hops = next(i).parse().unwrap(); i += 2; }
            "--num-locks" => { num_locks = next(i).parse().unwrap(); i += 2; }
            "--zipf" => { zipf_s = next(i).parse().unwrap(); i += 2; }
            "--abort-backoff-ns" => { abort_backoff_ns = next(i).parse().unwrap(); i += 2; }
            "--cqe-compress" => { cqe_compress = next(i).parse().unwrap(); i += 2; }
            "--seed" => { seed = next(i).parse().unwrap(); i += 2; }
            "--sync-reset" => { sync_reset = true; i += 1; }
            _ => { i += 1; }
        }
    }

    let tsc_hz = calibrate_tsc_hz();
    let us_per_tsc = 1e6 / tsc_hz;
    let per_thr_w = (window / threads.max(1)).max(1).min(INFLIGHT_CAP - 1);
    let open_loop = rate_krps > 0.0;
    let inv_rate_tsc = if open_loop {
        tsc_hz / ((rate_krps * 1000.0) / (threads as f64))
    } else {
        0.0
    };
    let zipf_opt = if wl == Workload::Lock && zipf_s > 0.0 {
        Some(Arc::new(Zipf::new(num_locks, zipf_s)))
    } else {
        None
    };

    let b_start = Arc::new(Barrier::new(threads));
    let b_warm = Arc::new(Barrier::new(threads));
    let b_go = Arc::new(Barrier::new(threads));

    let mut handles = Vec::new();
    for tid in 0..threads {
        let dev_s = dev.clone();
        let bs = Arc::clone(&b_start);
        let bw = Arc::clone(&b_warm);
        let bg = Arc::clone(&b_go);
        let z_opt = zipf_opt.clone();
        handles.push(std::thread::spawn(move || -> ThrOut {
            // Pin on NUMA-local cores of mlx5_2 on mercury (CPUs 0..31)
            pin_cpu(tid % 32);
            let dev_c = CString::new(dev_s).unwrap();
            let match_smac: [u8; 6] = [0x02, 0x4d, 0x43, 0x00, 0x00, tid as u8];
            let rc = unsafe {
                raw_open_ex(
                    dev_c.as_ptr(),
                    match_smac.as_ptr(),
                    RX_SLOTS,
                    RX_STRIDE,
                    TX_SLOTS,
                    TX_STRIDE,
                    cqe_compress,
                )
            };
            assert!(!rc.is_null(), "raw_open_ex failed for tid={tid}");
            let rx_buf = unsafe { raw_rx_buf(rc) };
            let tx_buf = unsafe { raw_tx_buf(rc) };

            // Pre-build 16 flow templates per thread so RSS distributes cleanly across CN106 RX queues
            let mut base_pkts = [[0u8; RAW_PKT_BYTES]; 16];
            for f in 0..16usize {
                base_pkts[f] = build_base_pkt(tid as u8, (tid * 16 + f) as u32);
            }

            let mut out = ThrOut {
                done: 0,
                bad: 0,
                lost: 0,
                dt_s: dur_s,
                h_all: Hist::new(),
                h_short: Hist::new(),
                h_long: Hist::new(),
                tx_commits: 0,
                tx_aborts: 0,
                h_tx: Hist::new(),
                h_hold: Hist::new(),
            };

            let mut inflight: Vec<Option<Inflight>> = vec![None; INFLIGHT_CAP];
            let mut in_flight_n = 0usize;
            let mut lseq = 1u64;
            let mut tx_slot_cur = 0u32;
            let mut tx_since_sig = 0u32;
            let mut tx_slots_b = [0u32; 64];
            let mut tx_lens_b = [RAW_PKT_BYTES as u32; 64];
            let mut rx_comps = [RxComp::default(); 64];
            let mut rx_repost = [0u32; 64];
            let mut rng = splitmix64(seed.wrapping_add((tid as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)));

            let num_reads = hops.saturating_sub(2) as u8;
            let abort_backoff_ticks = ((abort_backoff_ns as f64) * 1e-9 * tsc_hz) as u64;
            let mut coros: Vec<CoroState> = (0..coros_per_thr)
                .map(|_| CoroState {
                    phase: CoroPhase::Idle,
                    lock_id: 0,
                    tx_id: 0,
                    t_tx_start: 0,
                    t_lock_acq: 0,
                    backoff_until: 0,
                    in_meas: false,
                })
                .collect();
            let mut next_tx_id: u32 = ((tid as u32 + 1) << 24) | 1;

            bs.wait();
            let t_start = Instant::now();
            let t_warm_end = t_start + Duration::from_secs_f64(warmup_s);
            let mut meas_started = warmup_s <= 0.0 && !sync_reset;
            let mut warm_draining = false;
            let mut warm_drain_deadline = t_warm_end;
            let mut meas_t0 = Instant::now();
            let mut t_run_end = meas_t0 + Duration::from_secs_f64(dur_s);
            let mut t_drain_end = t_run_end + Duration::from_millis(80);
            let mut next_send_tsc = rdtsc_after_loads();

            loop {
                let now_inst = Instant::now();
                if !meas_started {
                    if !sync_reset {
                        if now_inst >= t_warm_end {
                            meas_started = true;
                            meas_t0 = now_inst;
                            t_run_end = meas_t0 + Duration::from_secs_f64(dur_s);
                            t_drain_end = t_run_end + Duration::from_millis(80);
                        }
                    } else {
                        if !warm_draining && now_inst >= t_warm_end {
                            warm_draining = true;
                            warm_drain_deadline = now_inst + Duration::from_millis(200);
                        }
                        let all_coros_idle = wl != Workload::Lock
                            || coros.iter().all(|c| c.phase == CoroPhase::Idle);
                        if warm_draining
                            && ((in_flight_n == 0 && all_coros_idle) || now_inst >= warm_drain_deadline)
                        {
                            bw.wait();
                            if tid == 0 {
                                println!("WARMUP_DONE");
                                let _ = std::io::stdout().flush();
                                let mut line = String::new();
                                let _ = std::io::stdin().read_line(&mut line);
                            }
                            bg.wait();
                            meas_started = true;
                            meas_t0 = Instant::now();
                            t_run_end = meas_t0 + Duration::from_secs_f64(dur_s);
                            t_drain_end = t_run_end + Duration::from_millis(80);
                            next_send_tsc = rdtsc_after_loads();
                            continue;
                        }
                    }
                }

                let sending = if !meas_started { !warm_draining } else { now_inst < t_run_end };
                if meas_started && !sending {
                    let all_coros_idle = wl != Workload::Lock
                        || coros.iter().all(|c| c.phase == CoroPhase::Idle);
                    if (in_flight_n == 0 && all_coros_idle) || now_inst >= t_drain_end {
                        break;
                    }
                }

                // 1) Transmit path
                if wl == Workload::Lock {
                    let now_tsc = rdtsc_after_loads();
                    let mut nb = 0usize;
                    if sending {
                        for cid in 0..coros.len() {
                            if nb >= 32 || in_flight_n >= INFLIGHT_CAP - 1 {
                                break;
                            }
                            if coros[cid].phase == CoroPhase::Idle && now_tsc >= coros[cid].backoff_until {
                                rng = splitmix64(rng);
                                let lock_id = if let Some(z) = z_opt.as_ref() {
                                    let u = ((rng >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
                                    z.sample(u)
                                } else {
                                    (rng as usize % num_locks) as u32
                                };
                                let tx_id = next_tx_id;
                                next_tx_id = next_tx_id.wrapping_add(2);
                                coros[cid] = CoroState {
                                    phase: CoroPhase::Acquire,
                                    lock_id,
                                    tx_id,
                                    t_tx_start: now_tsc,
                                    t_lock_acq: 0,
                                    backoff_until: 0,
                                    in_meas: meas_started,
                                };
                                let rpc_seq = (((tid as u64) & 0xff) << 40) | (lseq & LOCAL_SEQ_MASK);
                                let islot = (lseq as usize) & INFLIGHT_MASK;
                                lseq = lseq.wrapping_add(1);
                                if (lseq & LOCAL_SEQ_MASK) == 0 { lseq = 1; }
                                let tx_s = tx_slot_cur;
                                tx_slot_cur = (tx_slot_cur + 1) & (TX_SLOTS - 1);
                                let dst = unsafe {
                                    std::slice::from_raw_parts_mut(tx_buf.add((tx_s * TX_STRIDE) as usize), RAW_PKT_BYTES)
                                };
                                stamp_pkt(dst, &base_pkts[(lock_id as usize) & 15], rpc_seq, LOCK_OP_ACQUIRE, lock_id, tx_id);
                                tx_slots_b[nb] = tx_s;
                                tx_lens_b[nb] = RAW_PKT_BYTES as u32;
                                inflight[islot] = Some(Inflight {
                                    rpc_seq,
                                    t0: now_tsc,
                                    key: lock_id,
                                    aux32: tx_id,
                                    flags: LOCK_OP_ACQUIRE,
                                    coro_id: cid as u16,
                                });
                                in_flight_n += 1;
                                nb += 1;
                            }
                        }
                    }
                    if nb > 0 {
                        tx_since_sig += nb as u32;
                        let sig = if tx_since_sig >= 64 || coros_per_thr == 1 {
                            tx_since_sig = 0;
                            1
                        } else {
                            0
                        };
                        unsafe { raw_post_send_batch(rc, tx_slots_b.as_ptr(), tx_lens_b.as_ptr(), nb as i32, sig) };
                        if sig != 0 {
                            unsafe { raw_drain_send_cq(rc) };
                        }
                    }
                } else if sending && in_flight_n < per_thr_w {
                    let now_tsc = rdtsc_after_loads();
                    let max_b = (per_thr_w - in_flight_n).min(32);
                    let mut nb = 0usize;
                    while nb < max_b {
                        let sched_tsc = if open_loop {
                            if now_tsc < next_send_tsc {
                                break;
                            }
                            let s = next_send_tsc;
                            rng = splitmix64(rng);
                            let u = (((rng >> 11) as f64) + 0.5) * (1.0 / ((1u64 << 53) as f64));
                            let delta = (-u.ln() * inv_rate_tsc).max(1.0) as u64;
                            next_send_tsc = next_send_tsc.wrapping_add(delta);
                            s
                        } else {
                            now_tsc
                        };
                        rng = splitmix64(rng);
                        let flags = if wl == Workload::Bimodal {
                            let u100 = ((rng >> 11) as f64) * (100.0 / ((1u64 << 53) as f64));
                            if u100 < long_pct { CLASS_LONG } else { CLASS_SHORT }
                        } else {
                            CLASS_SHORT
                        };
                        let fidx = (rng as usize) & 15;
                        let flow_id = (tid * 16 + fidx) as u32;
                        let rpc_seq = (((tid as u64) & 0xff) << 40) | (lseq & LOCAL_SEQ_MASK);
                        let islot = (lseq as usize) & INFLIGHT_MASK;
                        lseq = lseq.wrapping_add(1);
                        if (lseq & LOCAL_SEQ_MASK) == 0 { lseq = 1; }
                        let tx_s = tx_slot_cur;
                        tx_slot_cur = (tx_slot_cur + 1) & (TX_SLOTS - 1);
                        let dst = unsafe {
                            std::slice::from_raw_parts_mut(tx_buf.add((tx_s * TX_STRIDE) as usize), RAW_PKT_BYTES)
                        };
                        let aux32 = payload_magic32(flow_id, rpc_seq);
                        stamp_pkt(dst, &base_pkts[fidx], rpc_seq, flags, flow_id, aux32);
                        tx_slots_b[nb] = tx_s;
                        tx_lens_b[nb] = RAW_PKT_BYTES as u32;
                        inflight[islot] = Some(Inflight {
                            rpc_seq,
                            t0: sched_tsc,
                            key: flow_id,
                            aux32,
                            flags,
                            coro_id: 0,
                        });
                        in_flight_n += 1;
                        nb += 1;
                    }
                    if nb > 0 {
                        tx_since_sig += nb as u32;
                        let sig = if tx_since_sig >= 64 || per_thr_w == 1 {
                            tx_since_sig = 0;
                            1
                        } else {
                            0
                        };
                        unsafe { raw_post_send_batch(rc, tx_slots_b.as_ptr(), tx_lens_b.as_ptr(), nb as i32, sig) };
                        if sig != 0 {
                            unsafe { raw_drain_send_cq(rc) };
                        }
                    }
                }

                // 2) Receive path
                let nrx = unsafe { raw_poll_rx(rc, rx_comps.as_mut_ptr(), 64) };
                if nrx > 0 {
                    let now_tsc = rdtsc_after_loads();
                    let mut nb_next = 0usize;
                    for j in 0..(nrx as usize) {
                        let comp = rx_comps[j];
                        rx_repost[j] = comp.slot;
                        if comp.status != 0 || (comp.byte_len as usize) < RAW_PKT_BYTES {
                            out.bad += 1;
                            continue;
                        }
                        let pkt = unsafe {
                            std::slice::from_raw_parts(rx_buf.add((comp.slot * RX_STRIDE) as usize), RAW_PKT_BYTES)
                        };
                        let meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
                        let (rpc_seq, rflags, _op) = unpack_meta_flags(meta);
                        let tag = u16::from_le_bytes(pkt[50..52].try_into().unwrap());
                        let key = u32::from_le_bytes(pkt[52..56].try_into().unwrap());
                        let aux32 = u32::from_le_bytes(pkt[56..60].try_into().unwrap());
                        let islot = ((rpc_seq & LOCAL_SEQ_MASK) as usize) & INFLIGHT_MASK;
                        match inflight[islot] {
                            Some(inf) if inf.rpc_seq == rpc_seq && inf.key == key && inf.aux32 == aux32 && tag == flow_tag_for(key, rpc_seq) => {
                                inflight[islot] = None;
                                in_flight_n -= 1;
                                let lat_us = (now_tsc.saturating_sub(inf.t0) as f64) * us_per_tsc;
                                if meas_started {
                                    out.done += 1;
                                    out.h_all.record(lat_us);
                                    if wl == Workload::Bimodal {
                                        if inf.flags == CLASS_LONG {
                                            out.h_long.record(lat_us);
                                        } else {
                                            out.h_short.record(lat_us);
                                        }
                                    }
                                }
                                if wl == Workload::Lock {
                                    let cid = inf.coro_id as usize;
                                    let c = &mut coros[cid];
                                    let next_op = match c.phase {
                                        CoroPhase::Acquire => {
                                            if rflags == LOCK_STATUS_OK {
                                                c.t_lock_acq = now_tsc;
                                                if num_reads > 0 {
                                                    c.phase = CoroPhase::Read(1);
                                                    Some(LOCK_OP_READ)
                                                } else {
                                                    c.phase = CoroPhase::Release;
                                                    Some(LOCK_OP_RELEASE)
                                                }
                                            } else {
                                                if meas_started && c.in_meas {
                                                    out.tx_aborts += 1;
                                                }
                                                c.phase = CoroPhase::Idle;
                                                if abort_backoff_ticks > 0 {
                                                    rng = splitmix64(rng);
                                                    c.backoff_until = now_tsc.wrapping_add(rng % abort_backoff_ticks);
                                                }
                                                None
                                            }
                                        }
                                        CoroPhase::Read(h) => {
                                            if h < num_reads {
                                                c.phase = CoroPhase::Read(h + 1);
                                                Some(LOCK_OP_READ)
                                            } else {
                                                c.phase = CoroPhase::Release;
                                                Some(LOCK_OP_RELEASE)
                                            }
                                        }
                                        CoroPhase::Release => {
                                            if meas_started && c.in_meas {
                                                out.tx_commits += 1;
                                                out.h_tx.record((now_tsc.saturating_sub(c.t_tx_start) as f64) * us_per_tsc);
                                                out.h_hold.record((now_tsc.saturating_sub(c.t_lock_acq) as f64) * us_per_tsc);
                                            }
                                            c.phase = CoroPhase::Idle;
                                            None
                                        }
                                        CoroPhase::Idle => None,
                                    };
                                    if let Some(op_next) = next_op {
                                        let nseq = (((tid as u64) & 0xff) << 40) | (lseq & LOCAL_SEQ_MASK);
                                        let nslot = (lseq as usize) & INFLIGHT_MASK;
                                        lseq = lseq.wrapping_add(1);
                                        if (lseq & LOCAL_SEQ_MASK) == 0 { lseq = 1; }
                                        let tx_s = tx_slot_cur;
                                        tx_slot_cur = (tx_slot_cur + 1) & (TX_SLOTS - 1);
                                        let dst = unsafe {
                                            std::slice::from_raw_parts_mut(tx_buf.add((tx_s * TX_STRIDE) as usize), RAW_PKT_BYTES)
                                        };
                                        stamp_pkt(dst, &base_pkts[(c.lock_id as usize) & 15], nseq, op_next, c.lock_id, c.tx_id);
                                        tx_slots_b[nb_next] = tx_s;
                                        tx_lens_b[nb_next] = RAW_PKT_BYTES as u32;
                                        inflight[nslot] = Some(Inflight {
                                            rpc_seq: nseq,
                                            t0: now_tsc,
                                            key: c.lock_id,
                                            aux32: c.tx_id,
                                            flags: op_next,
                                            coro_id: cid as u16,
                                        });
                                        in_flight_n += 1;
                                        nb_next += 1;
                                    }
                                }
                            }
                            _ => {
                                out.bad += 1;
                            }
                        }
                    }
                    unsafe { raw_repost_rx_batch(rc, rx_repost.as_ptr(), nrx) };
                    if nb_next > 0 {
                        tx_since_sig += nb_next as u32;
                        let sig = if tx_since_sig >= 64 || coros_per_thr == 1 {
                            tx_since_sig = 0;
                            1
                        } else {
                            0
                        };
                        unsafe { raw_post_send_batch(rc, tx_slots_b.as_ptr(), tx_lens_b.as_ptr(), nb_next as i32, sig) };
                        if sig != 0 {
                            unsafe { raw_drain_send_cq(rc) };
                        }
                    }
                }
            }

            out.dt_s = meas_t0.elapsed().as_secs_f64();
            out.lost = in_flight_n as u64;
            unsafe { raw_close(rc) };
            out
        }));
    }

    let mut done = 0u64;
    let mut bad = 0u64;
    let mut lost = 0u64;
    let mut dt_s = 0.0f64;
    let mut h_all = Hist::new();
    let mut h_short = Hist::new();
    let mut h_long = Hist::new();
    let mut tx_commits = 0u64;
    let mut tx_aborts = 0u64;
    let mut h_tx = Hist::new();
    let mut h_hold = Hist::new();
    for h in handles {
        let r = h.join().unwrap();
        done += r.done;
        bad += r.bad;
        lost += r.lost;
        if r.dt_s > dt_s { dt_s = r.dt_s; }
        h_all.merge(&r.h_all);
        h_short.merge(&r.h_short);
        h_long.merge(&r.h_long);
        tx_commits += r.tx_commits;
        tx_aborts += r.tx_aborts;
        h_tx.merge(&r.h_tx);
        h_hold.merge(&r.h_hold);
    }

    let mpps = (done as f64) / dt_s / 1e6;
    let committed_ktps = (tx_commits as f64) / dt_s / 1e3;
    let attempted_ktps = ((tx_commits + tx_aborts) as f64) / dt_s / 1e3;
    let abort_rate_pct = if tx_commits + tx_aborts > 0 {
        100.0 * (tx_aborts as f64) / ((tx_commits + tx_aborts) as f64)
    } else {
        0.0
    };

    println!(
        "{{\"done\":{},\"bad\":{},\"lost\":{},\"dt_s\":{:.4},\"mpps\":{:.4},\
         \"p50_us\":{:.2},\"p99_us\":{:.2},\"mean_us\":{:.2},\
         \"short_done\":{},\"short_p50_us\":{:.2},\"short_p99_us\":{:.2},\
         \"long_done\":{},\"long_p50_us\":{:.2},\"long_p99_us\":{:.2},\
         \"tx_commits\":{},\"tx_aborts\":{},\"committed_ktps\":{:.3},\"attempted_ktps\":{:.3},\
         \"abort_rate_pct\":{:.2},\"tx_p50_us\":{:.2},\"tx_p99_us\":{:.2},\
         \"hold_p50_us\":{:.2},\"hold_p99_us\":{:.2},\"hold_mean_us\":{:.2}}}",
        done, bad, lost, dt_s, mpps,
        h_all.pct(0.50), h_all.pct(0.99), h_all.mean(),
        h_short.total, h_short.pct(0.50), h_short.pct(0.99),
        h_long.total, h_long.pct(0.50), h_long.pct(0.99),
        tx_commits, tx_aborts, committed_ktps, attempted_ktps,
        abort_rate_pct, h_tx.pct(0.50), h_tx.pct(0.99),
        h_hold.pct(0.50), h_hold.pct(0.99), h_hold.mean(),
    );
}
