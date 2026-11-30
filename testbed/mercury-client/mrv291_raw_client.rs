//! MRV-291 Multi-QP Pure Raw-Ethernet (`IBV_QPT_RAW_PACKET` + `mlx5_mini_cqe8` RX CQE Compression)
//! Dual-Application Client on `mercury` (`mlx5_2`, `/home/hongtao/.local/bin/mrv-raw-client`, `cap_net_raw+ep`).
//!
//! Supports BOTH unmodified upstream applications over 100% pure Ethernet/IPv4/UDP (zero RoCEv2, zero ICRC):
//!   - `--app mica2`: Faithful Ensō §7.3.3 MICA2 (`tiny 8B+8B` / `small 16B+64B`, 1 M uniform keys,
//!                    50% GET / 50% SET, 16 EREW partitions, per-key versioned byte-for-byte verify)
//!   - `--app mc`:    Genuine Memcached 1.6.45 Binary UDP (`get8`, `rw8` 95/5, `get128`, `rw128` 95/5,
//!                    65,536 keys, Zipf s=0.99 or uniform, full binary header + value checksum verify)
//!
//! Compiles directly on `mercury` with `mrv283_raw_verbs_shim.c` (verbatim, zero shim edits!):
//!   gcc -O3 -c mrv283_raw_verbs_shim.c -o mrv283_raw_verbs_shim.o
//!   rustc -O -D warnings mrv291_raw_client.rs -C link-arg=mrv283_raw_verbs_shim.o \
//!         -C link-arg=-lmlx5 -C link-arg=-libverbs -o mrv291_raw_client

use std::convert::TryInto;
use std::collections::HashSet;
use std::ffi::CString;
use std::io::Write;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const RAW_HDR_LEN: usize = 42;
const SRV_MAC: [u8; 6] = [0x02, 0x91, 0x53, 0x00, 0x00, 0x01];
const SRV_IP: [u8; 4] = [10, 10, 100, 2];
const MICA_UDP_PORT: u16 = 11212;
const MC_UDP_PORT: u16 = 11211;
const PROBE_MAGIC: u64 = 0xFE29_10CA_FE29_10FE;
const CLI_IP_COMMON: [u8; 4] = [10, 10, 100, 10];
const CLI_UDP_PORT_BASE: u16 = 20000;

const OP_NET: u8 = 3;
const MICA_OP_GET: u8 = 1;
const MICA_OP_SET: u8 = 2;
const MICA_RES_SUCCESS: u8 = 0;
const MICA_PARTITIONS: usize = 16;
const MICA_KEYS_PER_PART: usize = 65_536;
const MICA_BUCKETS_PER_PART: usize = 16_384;
const MICA_BUCKET_MASK: usize = MICA_BUCKETS_PER_PART - 1;
const SEQ_MASK: u64 = (1u64 << 38) - 1;

const MC_KEY_LEN: usize = 16;
const MC_MAGIC_REQ: u8 = 0x80;
const MC_MAGIC_RES: u8 = 0x81;
const MC_CMD_GET: u8 = 0x00;
const MC_CMD_SET: u8 = 0x01;
const MC_STATUS_OK: u16 = 0x0000;
const MC_ITEM_FLAGS: u32 = 0x2060_0001;
const MC_LOCAL_SEQ_MASK: u32 = (1u32 << 28) - 1;

const RX_SLOTS: u32 = 4096;
const RX_STRIDE: u32 = 256;
const TX_SLOTS: u32 = 4096;
const TX_STRIDE: u32 = 256;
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
    fn raw_cqe_compress_active(r: *mut RawClient) -> u32;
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
const fn srv_reply_src_mac(tid: u8) -> [u8; 6] {
    [0x02, 0x91, 0x53, 0x00, 0x00, tid & 0x0f]
}
#[inline(always)]
const fn cli_mac_for_tid(tid: u8) -> [u8; 6] {
    [0x02, 0x91, 0x00, 0x00, 0x00, tid & 0x0f]
}
#[inline(always)]
const fn cli_ip_for_tid(_tid: u8) -> [u8; 4] {
    CLI_IP_COMMON
}
#[inline(always)]
const fn probe_cookie(rpc_seq: u64) -> u64 {
    rpc_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x55aa_55aa_0f0f_f0f0
}
#[inline(always)]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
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
fn write_raw_req_hdr42(dst: &mut [u8], tid: u8, src_port: u16, dst_port: u16, udp_pay_len: u16) {
    dst[0..6].copy_from_slice(&SRV_MAC);
    dst[6..12].copy_from_slice(&cli_mac_for_tid(tid));
    dst[12] = 0x08;
    dst[13] = 0x00;
    let ip_tot = 20u16 + 8u16 + udp_pay_len;
    dst[14] = 0x45;
    dst[15] = 0x00;
    dst[16..18].copy_from_slice(&ip_tot.to_be_bytes());
    dst[18..20].copy_from_slice(&0x2911u16.to_be_bytes());
    dst[20] = 0x40;
    dst[21] = 0x00;
    dst[22] = 64;
    dst[23] = 17;
    dst[24] = 0;
    dst[25] = 0;
    dst[26..30].copy_from_slice(&cli_ip_for_tid(tid));
    dst[30..34].copy_from_slice(&SRV_IP);
    let csum = ipv4_checksum(&dst[14..34]);
    dst[24..26].copy_from_slice(&csum.to_be_bytes());
    let udp_len = 8u16 + udp_pay_len;
    dst[34..36].copy_from_slice(&src_port.to_be_bytes());
    dst[36..38].copy_from_slice(&dst_port.to_be_bytes());
    dst[38..40].copy_from_slice(&udp_len.to_be_bytes());
    dst[40] = 0;
    dst[41] = 0;
}

// =============================================================================
// Bit-Exact Upstream MICA2 CityHash64 & 16-Partition Keygen
// =============================================================================
const CITY_K2: u64 = 0x9ae1_6a3b_2f90_404f;
const KEY_HI_SEED: u64 = 0x1234_5678_9abc_def0;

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
    for i in 0..(val_len / 8) {
        let w = splitmix64(base ^ ((i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
        out[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
    }
}

#[inline(always)]
const fn ltable_tag(h: u64) -> u16 {
    let t = (h & 0xffff) as u16;
    if t == 0 { 1 } else { t }
}

#[inline(always)]
const fn partition_id_for_hash(h: u64) -> usize {
    ((h >> 48) as usize) % MICA_PARTITIONS
}

fn generate_partition_keys(key_len: usize, keys_per_part: usize) -> Vec<Vec<(u64, u64)>> {
    let mut parts: Vec<Vec<(u64, u64)>> = (0..MICA_PARTITIONS).map(|_| Vec::with_capacity(keys_per_part)).collect();
    let mut seen_bt: Vec<HashSet<u32>> = (0..MICA_PARTITIONS).map(|_| HashSet::with_capacity(keys_per_part + 1024)).collect();
    let mut bucket_fill: Vec<Vec<u8>> = (0..MICA_PARTITIONS).map(|_| vec![0u8; MICA_BUCKETS_PER_PART]).collect();
    let mut remaining = MICA_PARTITIONS;
    let mut kbuf = [0u8; 16];
    let mut cand = 1u64;
    while remaining > 0 {
        make_key_bytes(cand, key_len, &mut kbuf[..key_len]);
        let h = cityhash64_8_16(&kbuf[..key_len]);
        let p = partition_id_for_hash(h);
        if parts[p].len() < keys_per_part {
            let b = ((h >> 16) as usize) & MICA_BUCKET_MASK;
            let bt = ((b as u32) << 16) | (ltable_tag(h) as u32);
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

// =============================================================================
// Genuine Memcached Binary UDP Helpers (Exact Match to `mrv206` / `mrv279`)
// =============================================================================
#[inline(always)]
const fn mc_val_word(key: u64, ver: u64, word_idx: usize) -> u64 {
    splitmix64(
        key.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ ver.wrapping_mul(0xbf58_476d_1ce4_e5b9)
            ^ (word_idx as u64).wrapping_mul(0x94d0_49bb_1331_11eb),
    )
}
#[inline(always)]
const fn mc_val8_tag(key: u32, ver: u16) -> u16 {
    let h = splitmix64(((key as u64) << 16) | (ver as u64));
    ((h ^ (h >> 32)) & 0xffff) as u16
}
#[inline(always)]
fn format_mc_key(key: u64, dst: &mut [u8; MC_KEY_LEN]) {
    dst[0] = b'k';
    let mut v = key;
    for i in (1..MC_KEY_LEN).rev() {
        dst[i] = b'0' + ((v % 10) as u8);
        v /= 10;
    }
}
fn fill_mc_value(key: u64, ver: u64, dst: &mut [u8]) {
    let n = dst.len();
    if n == 8 {
        let k32 = key as u32;
        let v16 = (ver as u16).max(1);
        let tag = mc_val8_tag(k32, v16);
        dst[0..4].copy_from_slice(&k32.to_le_bytes());
        dst[4..6].copy_from_slice(&v16.to_le_bytes());
        dst[6..8].copy_from_slice(&tag.to_le_bytes());
        return;
    }
    let n_words = n / 8;
    dst[0..8].copy_from_slice(&key.to_le_bytes());
    dst[8..16].copy_from_slice(&ver.to_le_bytes());
    let mut acc = splitmix64(key ^ ver.rotate_left(17) ^ (n as u64).rotate_left(33));
    for wi in 2..(n_words - 1) {
        let w = mc_val_word(key, ver, wi);
        dst[wi * 8..(wi + 1) * 8].copy_from_slice(&w.to_le_bytes());
        acc = acc.rotate_left(7).wrapping_add(w ^ 0x517c_c1b7_2722_0a95);
    }
    if n_words >= 3 {
        let last = (n_words - 1) * 8;
        dst[last..last + 8].copy_from_slice(&acc.to_le_bytes());
    }
}
#[inline(always)]
fn verify_mc_value(key: u64, val: &[u8]) -> bool {
    let n = val.len();
    if n == 8 {
        let k32 = u32::from_le_bytes(val[0..4].try_into().unwrap());
        let v16 = u16::from_le_bytes(val[4..6].try_into().unwrap());
        let tag = u16::from_le_bytes(val[6..8].try_into().unwrap());
        return k32 == (key as u32) && v16 >= 1 && tag == mc_val8_tag(k32, v16);
    }
    if n < 24 || (n & 7) != 0 {
        return false;
    }
    let k = u64::from_le_bytes(val[0..8].try_into().unwrap());
    let ver = u64::from_le_bytes(val[8..16].try_into().unwrap());
    if k != key || ver == 0 {
        return false;
    }
    let n_words = n / 8;
    let mut acc = splitmix64(k ^ ver.rotate_left(17) ^ (n as u64).rotate_left(33));
    for wi in 2..(n_words - 1) {
        let got = u64::from_le_bytes(val[wi * 8..(wi + 1) * 8].try_into().unwrap());
        if got != mc_val_word(k, ver, wi) {
            return false;
        }
        acc = acc.rotate_left(7).wrapping_add(got ^ 0x517c_c1b7_2722_0a95);
    }
    let tail = u64::from_le_bytes(val[(n_words - 1) * 8..n_words * 8].try_into().unwrap());
    tail == acc
}

#[inline(always)]
fn build_mc_get_udp(key: u64, opaque: u32, dst: &mut [u8]) -> usize {
    let req_id = (opaque & 0xffff) as u16;
    dst[0..2].copy_from_slice(&req_id.to_be_bytes());
    dst[2..4].copy_from_slice(&0u16.to_be_bytes());
    dst[4..6].copy_from_slice(&1u16.to_be_bytes());
    dst[6..8].copy_from_slice(&0u16.to_be_bytes());
    let h = &mut dst[8..32];
    h.fill(0);
    h[0] = MC_MAGIC_REQ;
    h[1] = MC_CMD_GET;
    h[2..4].copy_from_slice(&(MC_KEY_LEN as u16).to_be_bytes());
    h[8..12].copy_from_slice(&(MC_KEY_LEN as u32).to_be_bytes());
    h[12..16].copy_from_slice(&opaque.to_be_bytes());
    let mut kbuf = [0u8; MC_KEY_LEN];
    format_mc_key(key, &mut kbuf);
    dst[32..48].copy_from_slice(&kbuf);
    48
}

#[inline(always)]
fn build_mc_set_udp(key: u64, ver: u64, val_len: usize, opaque: u32, dst: &mut [u8]) -> usize {
    let req_id = (opaque & 0xffff) as u16;
    dst[0..2].copy_from_slice(&req_id.to_be_bytes());
    dst[2..4].copy_from_slice(&0u16.to_be_bytes());
    dst[4..6].copy_from_slice(&1u16.to_be_bytes());
    dst[6..8].copy_from_slice(&0u16.to_be_bytes());
    let body_len = (8 + MC_KEY_LEN + val_len) as u32;
    let h = &mut dst[8..32];
    h.fill(0);
    h[0] = MC_MAGIC_REQ;
    h[1] = MC_CMD_SET;
    h[2..4].copy_from_slice(&(MC_KEY_LEN as u16).to_be_bytes());
    h[4] = 8;
    h[8..12].copy_from_slice(&body_len.to_be_bytes());
    h[12..16].copy_from_slice(&opaque.to_be_bytes());
    dst[32..36].copy_from_slice(&MC_ITEM_FLAGS.to_be_bytes());
    dst[36..40].copy_from_slice(&0u32.to_be_bytes());
    let mut kbuf = [0u8; MC_KEY_LEN];
    format_mc_key(key, &mut kbuf);
    dst[40..56].copy_from_slice(&kbuf);
    fill_mc_value(key, ver, &mut dst[56..56 + val_len]);
    56 + val_len
}

struct ZipfTable {
    cdf: Vec<f64>,
}
impl ZipfTable {
    fn new(n: usize, s: f64) -> Self {
        let mut cdf = Vec::with_capacity(n);
        let mut sum = 0.0f64;
        for i in 1..=n {
            sum += 1.0 / (i as f64).powf(s);
            cdf.push(sum);
        }
        for v in &mut cdf {
            *v /= sum;
        }
        Self { cdf }
    }
    #[inline(always)]
    fn sample(&self, u01: f64) -> usize {
        match self.cdf.binary_search_by(|v| v.partial_cmp(&u01).unwrap_or(std::cmp::Ordering::Less)) {
            Ok(i) => i,
            Err(i) => i.min(self.cdf.len() - 1),
        }
    }
}

struct LatHist {
    fine: [u32; 2048],   // 0.1 us resolution: 0 .. 204.8 us (8 KiB -> L1D hot!)
    coarse: [u32; 2048], // 1.0 us resolution: 204.8 .. 2252.8 us (8 KiB)
    overflow: u64,
    sum_us: f64,
    cnt: u64,
}
impl LatHist {
    fn new() -> Box<Self> {
        Box::new(Self {
            fine: [0u32; 2048],
            coarse: [0u32; 2048],
            overflow: 0,
            sum_us: 0.0,
            cnt: 0,
        })
    }
    #[inline(always)]
    fn record(&mut self, us: f64) {
        self.sum_us += us;
        self.cnt += 1;
        let b = (us * 10.0) as usize;
        if b < 2048 {
            self.fine[b] = self.fine[b].saturating_add(1);
        } else {
            let c = ((us - 204.8) as usize).min(2048);
            if c < 2048 {
                self.coarse[c] = self.coarse[c].saturating_add(1);
            } else {
                self.overflow += 1;
            }
        }
    }
    fn merge(&mut self, o: &Self) {
        for i in 0..2048 {
            self.fine[i] = self.fine[i].saturating_add(o.fine[i]);
            self.coarse[i] = self.coarse[i].saturating_add(o.coarse[i]);
        }
        self.overflow += o.overflow;
        self.sum_us += o.sum_us;
        self.cnt += o.cnt;
    }
    fn quantile(&self, q: f64) -> f64 {
        if self.cnt == 0 {
            return 0.0;
        }
        let target = ((self.cnt as f64) * q).ceil() as u64;
        let mut acc = 0u64;
        for (i, &c) in self.fine.iter().enumerate() {
            acc += c as u64;
            if acc >= target {
                return (i as f64 + 0.5) / 10.0;
            }
        }
        for (i, &c) in self.coarse.iter().enumerate() {
            acc += c as u64;
            if acc >= target {
                return 204.8 + (i as f64) + 0.5;
            }
        }
        2252.8
    }
}

/// Discover one UDP `src_port` per CN106 RX queue `0..n_rx_q-1` via `PROBE_MAGIC`
/// on the ACTUAL `app_udp_port` and `CLI_IP_COMMON` so the CN106 RSS 4-tuple matches 100%!
fn discover_rxq_ports(dev: &str, n_rx_q: usize, app_udp_port: u16, cqe_compress: bool) -> Vec<u16> {
    if n_rx_q <= 1 {
        return vec![CLI_UDP_PORT_BASE];
    }
    let dev_c = CString::new(dev).unwrap();
    let m_mac = srv_reply_src_mac(0);
    let rc = unsafe { raw_open_ex(dev_c.as_ptr(), m_mac.as_ptr(), 512, RX_STRIDE, 512, TX_STRIDE, if cqe_compress { 1 } else { 0 }) };
    if rc.is_null() {
        eprintln!("probe: raw_open_ex failed");
        std::process::exit(2);
    }
    let tx_buf = unsafe { raw_tx_buf(rc) };
    let rx_buf = unsafe { raw_rx_buf(rc) };
    let mut found = vec![0u16; n_rx_q];
    let mut n_found = 0usize;
    let mut seq = 1u64;
    let mut rcs = [RxComp::default(); 32];
    let mut repost = [0u32; 32];

    for port in 30_000u16..38_000u16 {
        if n_found == n_rx_q {
            break;
        }
        let slot = (seq as u32) & 255;
        let dst = unsafe { std::slice::from_raw_parts_mut(tx_buf.add((slot * TX_STRIDE) as usize), 72) };
        write_raw_req_hdr42(dst, 0, port, app_udp_port, 24);
        dst[42..50].copy_from_slice(&PROBE_MAGIC.to_le_bytes());
        dst[50..58].copy_from_slice(&seq.to_le_bytes());
        dst[58..66].copy_from_slice(&probe_cookie(seq).to_le_bytes());
        let len = 66u32;
        unsafe {
            raw_post_send_batch(rc, &slot, &len, 1, 1);
        }
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(5) {
            let n = unsafe { raw_poll_rx(rc, rcs.as_mut_ptr(), 32) };
            if n > 0 {
                for i in 0..(n as usize) {
                    repost[i] = rcs[i].slot;
                    let p = unsafe { std::slice::from_raw_parts(rx_buf.add((rcs[i].slot * RX_STRIDE) as usize), rcs[i].byte_len as usize) };
                    if p.len() >= 66 {
                        let pmagic = u64::from_le_bytes(p[42..50].try_into().unwrap());
                        let rseq = u64::from_le_bytes(p[50..58].try_into().unwrap());
                        let rmagic = u32::from_le_bytes(p[62..66].try_into().unwrap());
                        if pmagic == PROBE_MAGIC && rseq == seq && rmagic == 0x2910_cafe {
                            let rq = u32::from_le_bytes(p[58..62].try_into().unwrap()) as usize;
                            if rq < n_rx_q && found[rq] == 0 {
                                found[rq] = port;
                                n_found += 1;
                            }
                        }
                    }
                }
                unsafe { raw_repost_rx_batch(rc, repost.as_ptr(), n) };
                break;
            }
        }
        unsafe { raw_drain_send_cq(rc) };
        seq += 1;
    }
    unsafe { raw_close(rc) };
    if n_found != n_rx_q {
        eprintln!("FATAL: probe found only {n_found}/{n_rx_q} rxqs (ports={found:?})");
        std::process::exit(4);
    }
    found
}

#[derive(Clone, Copy)]
struct MicaInflight {
    seq: u64,
    t0: u64,
    part: u8,
    op: u8,
    kidx: u32,
    tag32: u32,
    ver_expected: u32,
}

#[derive(Clone, Copy)]
struct McInflight {
    opaque: u32,
    t0: u64,
    key: u64,
    op: u8,
    val_len: u16,
}

#[derive(Default)]
struct ThreadOut {
    done: u64,
    get_ok: u64,
    set_ok: u64,
    bad: u64,
    lost: u64,
    status_err: u64,
    val_mismatch: u64,
    tx_wire_bytes: u64,
    rx_wire_bytes: u64,
    cqe_compress_active: u32,
    dt_s: f64,
    hist: Option<Box<LatHist>>,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut dev = "mlx5_2".to_string();
    let mut app = "mica2".to_string();
    let mut workload = "tiny".to_string();
    let mut dist = "zipf".to_string();
    let mut threads: usize = 4;
    let mut window: usize = 512;
    let mut dur_s: f64 = 2.0;
    let mut warmup_s: f64 = 0.4;
    let mut rate_krps: f64 = 0.0;
    let mut card_rx_q: usize = 1;
    let mut num_keys: usize = 65_536;
    let mut base_cpu: usize = 4;
    let mut seed: u64 = 29100;
    let mut cqe_compress = true;
    let mut sync_reset = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dev" => { i += 1; dev = args[i].clone(); }
            "--app" => { i += 1; app = args[i].clone(); }
            "--workload" => { i += 1; workload = args[i].clone(); }
            "--dist" => { i += 1; dist = args[i].clone(); }
            "--threads" => { i += 1; threads = args[i].parse().unwrap(); }
            "--window" => { i += 1; window = args[i].parse().unwrap(); }
            "--dur" => { i += 1; dur_s = args[i].parse().unwrap(); }
            "--warmup" => { i += 1; warmup_s = args[i].parse().unwrap(); }
            "--rate-krps" => { i += 1; rate_krps = args[i].parse().unwrap(); }
            "--card-rx-q" => { i += 1; card_rx_q = args[i].parse().unwrap(); }
            "--num-keys" => { i += 1; num_keys = args[i].parse().unwrap(); }
            "--base-cpu" => { i += 1; base_cpu = args[i].parse().unwrap(); }
            "--seed" => { i += 1; seed = args[i].parse().unwrap(); }
            "--sync-reset" => { sync_reset = true; }
            "--cqe-compress" => {
                i += 1;
                cqe_compress = args[i] != "0" && args[i] != "false";
            }
            _ => {}
        }
        i += 1;
    }
    threads = threads.clamp(1, 16);
    let tsc_hz = calibrate_tsc_hz();
    let app_udp_port = if app == "mica2" { MICA_UDP_PORT } else { MC_UDP_PORT };
    let port_for_rxq = Arc::new(discover_rxq_ports(&dev, card_rx_q, app_udp_port, cqe_compress));
    let mica_keys_opt = if app == "mica2" {
        let klen = if workload == "small" { 16 } else { 8 };
        Some(Arc::new(generate_partition_keys(klen, MICA_KEYS_PER_PART)))
    } else {
        None
    };
    let zipf_opt = if app == "mc" && dist == "zipf" {
        Some(Arc::new(ZipfTable::new(num_keys, 0.99)))
    } else {
        None
    };

    let barrier = Arc::new(Barrier::new(threads));
    let bar_warm = Arc::new(Barrier::new(threads));
    let bar_go = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);

    for tid in 0..threads {
        let dev_c = CString::new(dev.as_str()).unwrap();
        let app_s = app.clone();
        let wl_s = workload.clone();
        let p_rxq = Arc::clone(&port_for_rxq);
        let mk_opt = mica_keys_opt.as_ref().map(Arc::clone);
        let z_opt = zipf_opt.as_ref().map(Arc::clone);
        let bar = Arc::clone(&barrier);
        let bw = Arc::clone(&bar_warm);
        let bg = Arc::clone(&bar_go);
        let per_thr_w = ((window + threads - 1) / threads).clamp(1, INFLIGHT_CAP - 64);
        let per_thr_rate = rate_krps * 1e3 / (threads as f64);
        handles.push(std::thread::spawn(move || -> ThreadOut {
            pin_cpu(base_cpu + tid);
            let m_mac = srv_reply_src_mac(tid as u8);
            let rc = unsafe {
                raw_open_ex(
                    dev_c.as_ptr(),
                    m_mac.as_ptr(),
                    RX_SLOTS,
                    RX_STRIDE,
                    TX_SLOTS,
                    TX_STRIDE,
                    if cqe_compress { 1 } else { 0 },
                )
            };
            if rc.is_null() {
                eprintln!("tid={tid}: raw_open_ex failed");
                std::process::exit(3);
            }
            let cc_active = unsafe { raw_cqe_compress_active(rc) };
            let tx_buf = unsafe { raw_tx_buf(rc) };
            let rx_buf = unsafe { raw_rx_buf(rc) };

            let mut out = ThreadOut { cqe_compress_active: cc_active, hist: Some(LatHist::new()), ..Default::default() };
            let mut rng = splitmix64(seed ^ ((tid as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
            let mut tx_slot_cur = 0u32;
            let mut tx_slots_b = [0u32; 64];
            let mut tx_lens_b = [0u32; 64];
            let mut rx_comps = [RxComp::default(); 64];
            let mut rx_repost = [0u32; 64];
            let mut tx_since_sig = 0u32;

            bar.wait();

            let t_start = Instant::now();
            let t_warm_end = t_start + Duration::from_secs_f64(warmup_s);
            let mut t_run_end = t_warm_end + Duration::from_secs_f64(dur_s);
            let mut t_drain_end = t_run_end + Duration::from_millis(40);
            let mut warm_draining = false;
            let mut warm_drain_deadline = t_warm_end + Duration::from_millis(150);
            let mut meas_started = false;
            let mut meas_t0 = Instant::now();
            let mut next_send_tsc = rdtsc_after_loads();
            let open_loop = per_thr_rate > 0.0;
            let inv_rate_tsc = if open_loop { tsc_hz / per_thr_rate } else { 0.0 };

            if app_s == "mica2" {
                let is_small = wl_s == "small";
                let klen = if is_small { 16usize } else { 8usize };
                let vlen = if is_small { 64usize } else { 8usize };
                let get_pay_len = (6 + 24 + klen) as u16;
                let set_pay_len = (6 + 24 + klen + vlen) as u16;
                let mut get_hdrs = vec![[0u8; RAW_HDR_LEN]; p_rxq.len()];
                let mut set_hdrs = vec![[0u8; RAW_HDR_LEN]; p_rxq.len()];
                for (q, &sport) in p_rxq.iter().enumerate() {
                    write_raw_req_hdr42(&mut get_hdrs[q], tid as u8, sport, MICA_UDP_PORT, get_pay_len);
                    write_raw_req_hdr42(&mut set_hdrs[q], tid as u8, sport, MICA_UDP_PORT, set_pay_len);
                }
                let part_keys = mk_opt.unwrap();
                let my_parts: Vec<usize> = (0..MICA_PARTITIONS).filter(|p| p % threads == tid).collect();
                let mut key_vers: Vec<Vec<u32>> = my_parts.iter().map(|_| vec![1u32; MICA_KEYS_PER_PART]).collect();
                let mut key_busy: Vec<Vec<u8>> = my_parts.iter().map(|_| vec![0u8; MICA_KEYS_PER_PART]).collect();
                let mut inflight: Vec<Option<MicaInflight>> = vec![None; INFLIGHT_CAP];
                let mut in_flight_n = 0usize;
                let mut lseq = 1u64;
                let mut kbuf = [0u8; 16];
                let mut vbuf = [0u8; 64];
                let mut exp_vbuf = [0u8; 64];
                let rxq_len = p_rxq.len();
                loop {
                    let now_inst = Instant::now();
                    if !meas_started {
                        if !sync_reset {
                            if now_inst >= t_warm_end {
                                meas_started = true;
                                meas_t0 = now_inst;
                            }
                        } else {
                            if !warm_draining && now_inst >= t_warm_end {
                                warm_draining = true;
                                warm_drain_deadline = now_inst + Duration::from_millis(150);
                            }
                            if warm_draining && (in_flight_n == 0 || now_inst >= warm_drain_deadline) {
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
                                t_drain_end = t_run_end + Duration::from_millis(40);
                                next_send_tsc = rdtsc_after_loads();
                                continue;
                            }
                        }
                    }
                    let sending = if !meas_started { !warm_draining } else { now_inst < t_run_end };
                    if meas_started && !sending && (in_flight_n == 0 || now_inst >= t_drain_end) {
                        break;
                    }
                    // 1. Transmit burst
                    if sending && in_flight_n < per_thr_w {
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

                            // Pick non-busy key in one of this thread's exclusive partitions
                            rng = splitmix64(rng);
                            let mp_i = (rng as usize) % my_parts.len();
                            let part = my_parts[mp_i];
                            let mut kidx = ((rng >> 16) as usize) & (MICA_KEYS_PER_PART - 1);
                            while key_busy[mp_i][kidx] != 0 {
                                kidx = (kidx + 1) & (MICA_KEYS_PER_PART - 1);
                            }
                            let is_set = ((rng >> 40) & 1) != 0;
                            let op = if is_set { MICA_OP_SET } else { MICA_OP_GET };
                            let (cand, khash) = part_keys[part][kidx];
                            let ver = if is_set {
                                let nv = key_vers[mp_i][kidx].wrapping_add(1).max(1);
                                key_vers[mp_i][kidx] = nv;
                                nv
                            } else {
                                key_vers[mp_i][kidx]
                            };
                            key_busy[mp_i][kidx] = 1;

                            let rpc_seq = (((tid as u64) & 0xf) << 34) | (lseq & ((1u64 << 34) - 1));
                            let islot = (lseq as usize) & INFLIGHT_MASK;
                            let tag32 = (splitmix64(rpc_seq ^ khash) & 0xffff_ffff) as u32;
                            lseq = lseq.wrapping_add(1);

                            let tx_s = tx_slot_cur;
                            tx_slot_cur = (tx_slot_cur + 1) & (TX_SLOTS - 1);
                            let dst = unsafe { std::slice::from_raw_parts_mut(tx_buf.add((tx_s * TX_STRIDE) as usize), TX_STRIDE as usize) };
                            let pay_len = if is_set { set_pay_len as usize } else { get_pay_len as usize };
                            let rq_idx = part % rxq_len;
                            dst[..RAW_HDR_LEN].copy_from_slice(if is_set { &set_hdrs[rq_idx] } else { &get_hdrs[rq_idx] });
                            dst[42..48].copy_from_slice(&[0x78, 1, tid as u8, OP_NET, 0, 0]);
                            let w0 = pack_seq_meta(rpc_seq, OP_NET);
                            let w2 = pack_mica_meta(op, 0, klen as u8, if is_set { vlen as u8 } else { 0 }, tag32);
                            dst[48..56].copy_from_slice(&w0.to_le_bytes());
                            dst[56..64].copy_from_slice(&khash.to_le_bytes());
                            dst[64..72].copy_from_slice(&w2.to_le_bytes());
                            make_key_bytes(cand, klen, &mut kbuf[..klen]);
                            dst[72..72 + klen].copy_from_slice(&kbuf[..klen]);
                            if is_set {
                                make_val_bytes(cand, ver, vlen, &mut vbuf[..vlen]);
                                dst[72 + klen..72 + klen + vlen].copy_from_slice(&vbuf[..vlen]);
                            }
                            let frame_len = (RAW_HDR_LEN + pay_len) as u32;
                            tx_slots_b[nb] = tx_s;
                            tx_lens_b[nb] = frame_len;
                            if meas_started {
                                out.tx_wire_bytes += (frame_len as u64) + 24;
                            }
                            inflight[islot] = Some(MicaInflight {
                                seq: rpc_seq,
                                t0: sched_tsc,
                                part: mp_i as u8,
                                op,
                                kidx: kidx as u32,
                                tag32,
                                ver_expected: ver,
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

                    // 2. Poll RX replies & verify every byte
                    let nr = unsafe { raw_poll_rx(rc, rx_comps.as_mut_ptr(), 64) };
                    if nr > 0 {
                        let t_rx = rdtsc_after_loads();
                        for r in 0..(nr as usize) {
                            let c = rx_comps[r];
                            rx_repost[r] = c.slot;
                            let plen = c.byte_len as usize;
                            let frame = unsafe { std::slice::from_raw_parts(rx_buf.add((c.slot * RX_STRIDE) as usize), plen) };
                            if plen < RAW_HDR_LEN + 24 {
                                if meas_started { out.bad += 1; }
                                continue;
                            }
                            let w0 = u64::from_le_bytes(frame[42..50].try_into().unwrap());
                            let (rpc_seq, op_w) = unpack_seq_meta(w0);
                            if op_w != OP_NET {
                                if meas_started { out.bad += 1; }
                                continue;
                            }
                            let islot = (rpc_seq as usize) & INFLIGHT_MASK;
                            if let Some(inf) = inflight[islot] {
                                if inf.seq == rpc_seq {
                                    inflight[islot] = None;
                                    in_flight_n -= 1;
                                    key_busy[inf.part as usize][inf.kidx as usize] = 0;
                                    let w2 = u64::from_le_bytes(frame[58..66].try_into().unwrap());
                                    let (rop, res, _kl, out_vl, rtag) = unpack_mica_meta(w2);
                                    if meas_started {
                                        out.rx_wire_bytes += (plen as u64) + 24;
                                        if res != MICA_RES_SUCCESS || rop != inf.op || rtag != inf.tag32 {
                                            out.status_err += 1;
                                        } else if inf.op == MICA_OP_GET {
                                            if (out_vl as usize) != vlen || plen < RAW_HDR_LEN + 24 + vlen {
                                                out.val_mismatch += 1;
                                            } else {
                                                let part_id = my_parts[inf.part as usize];
                                                let (cand, _) = part_keys[part_id][inf.kidx as usize];
                                                make_val_bytes(cand, inf.ver_expected, vlen, &mut exp_vbuf[..vlen]);
                                                if &frame[66..66 + vlen] != &exp_vbuf[..vlen] {
                                                    out.val_mismatch += 1;
                                                } else {
                                                    out.get_ok += 1;
                                                }
                                            }
                                        } else {
                                            out.set_ok += 1;
                                        }
                                        out.done += 1;
                                        let us = (t_rx.saturating_sub(inf.t0) as f64) * 1e6 / tsc_hz;
                                        out.hist.as_mut().unwrap().record(us);
                                    }
                                    continue;
                                }
                            }
                            if meas_started { out.bad += 1; }
                        }
                        unsafe { raw_repost_rx_batch(rc, rx_repost.as_ptr(), nr) };
                    }
                }
                out.lost = in_flight_n as u64;
                out.dt_s = meas_t0.elapsed().as_secs_f64();
            } else {
                // Memcached Binary UDP raw-Ethernet loop
                let (vlen, set_pct): (usize, u32) = match wl_s.as_str() {
                    "get8" => (8, 0),
                    "rw8" => (8, 5),
                    "get128" => (128, 0),
                    "rw128" => (128, 5),
                    _ => (8, 0),
                };
                let mut inflight: Vec<Option<McInflight>> = vec![None; INFLIGHT_CAP];
                let mut in_flight_n = 0usize;
                let mut lseq = 1u32;
                let sport = p_rxq[tid % p_rxq.len()];
                let mut mc_get_hdr = [0u8; RAW_HDR_LEN];
                let mut mc_set_hdr = [0u8; RAW_HDR_LEN];
                write_raw_req_hdr42(&mut mc_get_hdr, tid as u8, sport, MC_UDP_PORT, 48);
                write_raw_req_hdr42(&mut mc_set_hdr, tid as u8, sport, MC_UDP_PORT, (56 + vlen) as u16);

                loop {
                    let now_inst = Instant::now();
                    if !meas_started {
                        if !sync_reset {
                            if now_inst >= t_warm_end {
                                meas_started = true;
                                meas_t0 = now_inst;
                            }
                        } else {
                            if !warm_draining && now_inst >= t_warm_end {
                                warm_draining = true;
                                warm_drain_deadline = now_inst + Duration::from_millis(150);
                            }
                            if warm_draining && (in_flight_n == 0 || now_inst >= warm_drain_deadline) {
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
                                t_drain_end = t_run_end + Duration::from_millis(40);
                                next_send_tsc = rdtsc_after_loads();
                                continue;
                            }
                        }
                    }
                    let sending = if !meas_started { !warm_draining } else { now_inst < t_run_end };
                    if meas_started && !sending && (in_flight_n == 0 || now_inst >= t_drain_end) {
                        break;
                    }

                    if sending && in_flight_n < per_thr_w {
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
                            let key = if let Some(z) = z_opt.as_ref() {
                                let u = ((rng >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
                                z.sample(u) as u64
                            } else {
                                (rng as usize % num_keys) as u64
                            };
                            let is_set = set_pct > 0 && (((rng >> 32) % 100) as u32) < set_pct;
                            let op = if is_set { MC_CMD_SET } else { MC_CMD_GET };
                            let opaque = (((tid as u32) & 0xf) << 28) | (lseq & MC_LOCAL_SEQ_MASK);
                            let islot = (lseq as usize) & INFLIGHT_MASK;
                            lseq = lseq.wrapping_add(1);
                            if (lseq & MC_LOCAL_SEQ_MASK) == 0 {
                                lseq = 1;
                            }

                            let tx_s = tx_slot_cur;
                            tx_slot_cur = (tx_slot_cur + 1) & (TX_SLOTS - 1);
                            let dst = unsafe { std::slice::from_raw_parts_mut(tx_buf.add((tx_s * TX_STRIDE) as usize), TX_STRIDE as usize) };
                            let mc_len = if is_set {
                                build_mc_set_udp(key, 1, vlen, opaque, &mut dst[RAW_HDR_LEN..])
                            } else {
                                build_mc_get_udp(key, opaque, &mut dst[RAW_HDR_LEN..])
                            };
                            dst[..RAW_HDR_LEN].copy_from_slice(if is_set { &mc_set_hdr } else { &mc_get_hdr });
                            let frame_len = (RAW_HDR_LEN + mc_len) as u32;
                            tx_slots_b[nb] = tx_s;
                            tx_lens_b[nb] = frame_len;
                            if meas_started {
                                out.tx_wire_bytes += (frame_len as u64) + 24;
                            }
                            inflight[islot] = Some(McInflight { opaque, t0: sched_tsc, key, op, val_len: vlen as u16 });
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

                    let nr = unsafe { raw_poll_rx(rc, rx_comps.as_mut_ptr(), 64) };
                    if nr > 0 {
                        let t_rx = rdtsc_after_loads();
                        for r in 0..(nr as usize) {
                            let c = rx_comps[r];
                            rx_repost[r] = c.slot;
                            let plen = c.byte_len as usize;
                            let frame = unsafe { std::slice::from_raw_parts(rx_buf.add((c.slot * RX_STRIDE) as usize), plen) };
                            if plen < RAW_HDR_LEN + 32 {
                                if meas_started { out.bad += 1; }
                                continue;
                            }
                            let mc = &frame[RAW_HDR_LEN..];
                            if mc[8] != MC_MAGIC_RES {
                                if meas_started { out.bad += 1; }
                                continue;
                            }
                            let rop = mc[9];
                            let status = u16::from_be_bytes([mc[14], mc[15]]);
                            let opaque = u32::from_be_bytes([mc[20], mc[21], mc[22], mc[23]]);
                            let cas = u64::from_be_bytes(mc[24..32].try_into().unwrap());
                            let islot = (opaque as usize) & INFLIGHT_MASK;
                            if let Some(inf) = inflight[islot] {
                                if inf.opaque == opaque {
                                    inflight[islot] = None;
                                    in_flight_n -= 1;
                                    if meas_started {
                                        out.rx_wire_bytes += (plen as u64) + 24;
                                        if status != MC_STATUS_OK || rop != inf.op || cas == 0 {
                                            out.status_err += 1;
                                        } else if inf.op == MC_CMD_GET {
                                            let exp_len = 36 + (inf.val_len as usize);
                                            if mc.len() < exp_len {
                                                out.val_mismatch += 1;
                                            } else {
                                                let flags = u32::from_be_bytes([mc[32], mc[33], mc[34], mc[35]]);
                                                if flags != MC_ITEM_FLAGS || !verify_mc_value(inf.key, &mc[36..exp_len]) {
                                                    out.val_mismatch += 1;
                                                } else {
                                                    out.get_ok += 1;
                                                }
                                            }
                                        } else {
                                            out.set_ok += 1;
                                        }
                                        out.done += 1;
                                        let us = (t_rx.saturating_sub(inf.t0) as f64) * 1e6 / tsc_hz;
                                        out.hist.as_mut().unwrap().record(us);
                                    }
                                    continue;
                                }
                            }
                            if meas_started { out.bad += 1; }
                        }
                        unsafe { raw_repost_rx_batch(rc, rx_repost.as_ptr(), nr) };
                    }
                }
                out.lost = in_flight_n as u64;
                out.dt_s = meas_t0.elapsed().as_secs_f64();
            }

            unsafe { raw_close(rc) };
            out
        }));
    }

    let mut tot = ThreadOut::default();
    let mut merged_hist = LatHist::new();
    let mut max_dt = 0.0f64;
    let mut cc_all = 1u32;
    for h in handles {
        let t = h.join().unwrap();
        tot.done += t.done;
        tot.get_ok += t.get_ok;
        tot.set_ok += t.set_ok;
        tot.bad += t.bad;
        tot.lost += t.lost;
        tot.status_err += t.status_err;
        tot.val_mismatch += t.val_mismatch;
        tot.tx_wire_bytes += t.tx_wire_bytes;
        tot.rx_wire_bytes += t.rx_wire_bytes;
        cc_all &= t.cqe_compress_active;
        if t.dt_s > max_dt {
            max_dt = t.dt_s;
        }
        if let Some(th) = t.hist {
            merged_hist.merge(&th);
        }
    }
    let dt = max_dt.max(1e-6);
    let mops = (tot.done as f64) / dt / 1e6;
    let tx_gbps = (tot.tx_wire_bytes as f64) * 8.0 / dt / 1e9;
    let rx_gbps = (tot.rx_wire_bytes as f64) * 8.0 / dt / 1e9;
    let mean_us = if merged_hist.cnt > 0 { merged_hist.sum_us / (merged_hist.cnt as f64) } else { 0.0 };
    let p50 = merged_hist.quantile(0.50);
    let p99 = merged_hist.quantile(0.99);
    let p999 = merged_hist.quantile(0.999);
    let w_actual = mops * mean_us;

    println!(
        "{{\"app\":\"{}\",\"workload\":\"{}\",\"dist\":\"{}\",\"threads\":{},\"window\":{},\
         \"rate_krps\":{:.1},\"card_rx_q\":{},\"cqe_compress_active\":{},\"dt_s\":{:.4},\
         \"done\":{},\"mops\":{:.4},\"tx_gbps\":{:.3},\"rx_gbps\":{:.3},\
         \"p50_us\":{:.2},\"p99_us\":{:.2},\"p999_us\":{:.2},\"mean_us\":{:.3},\"w_actual\":{:.2},\
         \"get_ok\":{},\"set_ok\":{},\"bad\":{},\"lost\":{},\"status_err\":{},\"val_mismatch\":{}}}",
        app, workload, dist, threads, window, rate_krps, card_rx_q, cc_active_val(cc_all),
        dt, tot.done, mops, tx_gbps, rx_gbps, p50, p99, p999, mean_us, w_actual,
        tot.get_ok, tot.set_ok, tot.bad, tot.lost, tot.status_err, tot.val_mismatch
    );
    let _ = std::io::stdout().flush();
}

#[inline(always)]
fn cc_active_val(v: u32) -> u32 {
    v
}
