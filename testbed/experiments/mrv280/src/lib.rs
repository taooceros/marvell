//! MRV-280: Faithful OSDI '23 Ensō §7.3.1 Stateful Maglev L4 Load Balancer
//! (Eisenbud et al., NSDI '16; `crossroadsfpga/enso_eval/maglev/src/maglev.hpp`).
//!
//! Core components shared verbatim across DirectPush (`mrv275_sg2_u8`, `nc_mrv272`,
//! `wb_lmt`) and `sdp_fair` host paths, plus reference wire verification on `mercury`:
//! - Exact Jenkins `jhash` (`rte_jhash_3words` + `rte_jhash_32b_2hashes`).
//! - Exact `M = 65,537` prime consistent-hashing lookup table (`128 KiB`, L2-resident
//!   on Sapphire Rapids) populated via Eisenbud et al. round-robin permutations over
//!   `nb_backends` (default `1000`, `10.0.0.1 .. 10.0.3.232`).
//! - Exact per-core `1024`-entry 4-way FIFO-evict stateful connection hash table
//!   (`256` buckets x `4` ways x `8 B` = `8 KiB`, L1d-resident), matching `maglev.hpp`.
//! - Real L2 `dst_mac` + L3 `dst_ip` header rewrite + RFC 1624 incremental IPv4 checksum
//!   over a `52 B` inner Ethernet/IPv4/UDP packet (`64 B`-class minimum Ethernet frame
//!   before 8 B zero-padding + 4 B FCS) fitting in ONE `1 x 64 B` `PEM0 WC` RX cell and
//!   ONE `1 x 64 B` `MOVDIR64B` BAR4 TX cell (`52 B + 4 B ICRC + 8 B w_tail = 64 B`).

use mrv195::SEQ_MASK;

/// Maglev consistent-hashing lookup table size (prime; 65537 * 2 B = 128 KiB).
pub const MAGLEV_M: usize = 65_537;
/// Default number of backend servers matching `crossroadsfpga/enso_eval` §7.3.1.
pub const MAGLEV_DEFAULT_BACKENDS: usize = 1000;
/// Stateful per-core connection hash table geometry matching `maglev.hpp` (`rte_fbk_hash`).
pub const FLOW_ENTRIES: usize = 1024;
pub const FLOW_ENTRIES_PER_BUCKET: usize = 4;
pub const FLOW_BUCKETS: usize = FLOW_ENTRIES / FLOW_ENTRIES_PER_BUCKET; // 256
pub const FLOW_BUCKET_MASK: usize = FLOW_BUCKETS - 1;

/// Inner L2/L3/L4 Maglev packet size (52 B = 14 B Eth + 20 B IPv4 + 8 B UDP + 10 B meta).
/// Fits cleanly in 1 x 64 B RX cell and 1 x 64 B zero-copy BAR4 TX cell (`52 + 4 ICRC + 8 tail`).
pub const MAGLEV_PKT_BYTES: usize = 52;
/// Zero-copy BAR4 SG2 segment 1 length (`52 B` inner packet + `4 B` RoCEv2 ICRC).
pub const MAGLEV_ROCE_TX_LEN: u16 = (MAGLEV_PKT_BYTES + 4) as u16; // 56 B
/// SDP payload size carried after `SDP_HDR_LEN` (48 B): `[0..52]` pkt + `[52..56]` tid + `[56..64]` meta.
pub const MAGLEV_SDP_PAYLOAD_BYTES: usize = 64;
/// `rx_poll_tail_off` for `octeon_ep` async SDP polling (`48 + 56 = 104`, 8 B aligned, last word).
pub const MAGLEV_SDP_POLL_TAIL_OFF: usize = mrv195::SDP_HDR_LEN + 56; // 104

/// Default Virtual IP (`192.168.1.1`) and VIP MAC (`02:00:5e:00:01:01`) matching `test_maglev.cpp`.
pub const MAGLEV_VIP_IP: [u8; 4] = [192, 168, 1, 1];
pub const MAGLEV_VIP_MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x01, 0x01];
pub const MAGLEV_DST_PORT: u16 = 80;
pub const MAGLEV_PROTO_UDP: u8 = 17;

/// Workload flow cardinalities matching Ensō §7.3.1 (`experiment.py:1229,1234`).
pub const MAGLEV_CACHED_FLOWS: u32 = 16;
pub const MAGLEV_SYNFLOOD_FLOWS: u32 = 1 << 20; // 1,048,576

/// Dedicated TCP control/sync ports for MRV-280 binaries.
pub const MAGLEV_HOST_CTRL_PORT: u16 = 7551;
pub const MAGLEV_CARD_SYNC_ADDR: &str = "0.0.0.0:7549";

/// Wire opcodes in `seq_meta` bits `56..63`.
pub const OP_NET: u8 = 3;
pub const OP_PROBE: u8 = 4;

// =============================================================================
// 1. Exact Jenkins `jhash` (DPDK `rte_jhash_3words` & `rte_jhash_32b_2hashes`)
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

/// Exact DPDK `rte_jhash_32b(k, 3, initval)` / `rte_jhash_3words(a, b, c, initval)`.
#[inline(always)]
pub const fn jhash_3words(k0: u32, k1: u32, k2: u32, initval: u32) -> u32 {
    let base = JHASH_GOLDEN_RATIO
        .wrapping_add(12)
        .wrapping_add(initval);
    let a = base.wrapping_add(k0);
    let b = base.wrapping_add(k1);
    let c = base.wrapping_add(k2);
    let (_, _, out) = jhash_final(a, b, c);
    out
}

/// Exact DPDK `rte_jhash_32b_2hashes(&k0, 1, &pc, &pb)`.
#[inline(always)]
pub const fn jhash_1word_2hashes(k0: u32, pc_init: u32, pb_init: u32) -> (u32, u32) {
    let base = JHASH_GOLDEN_RATIO
        .wrapping_add(4)
        .wrapping_add(pc_init);
    let a = base.wrapping_add(k0);
    let b = base;
    let c = base.wrapping_add(pb_init);
    let (_, b_out, c_out) = jhash_final(a, b, c);
    (c_out, b_out)
}

// =============================================================================
// 2. Shared Read-Only Maglev `M = 65,537` Consistent-Hashing Table
// =============================================================================

/// Backend MAC address uniquely encoding `backend_id` (`02:4d:47:00:hi:lo`).
#[inline(always)]
pub const fn backend_dmac_for(backend_id: usize) -> [u8; 6] {
    [
        0x02,
        0x4d,
        0x47,
        0x00,
        ((backend_id >> 8) & 0xff) as u8,
        (backend_id & 0xff) as u8,
    ]
}

/// Backend IPv4 address (`10.0.0.1 + backend_id`) in network byte order (big-endian bytes).
#[inline(always)]
pub const fn backend_ip_bytes_for(backend_id: usize) -> [u8; 4] {
    let host_u32 = ((10u32 << 24) | 1u32).wrapping_add(backend_id as u32);
    host_u32.to_be_bytes()
}

/// Read-only Maglev consistent-hashing lookup table + backend directory shared via `Arc`
/// across all `H` host worker cores (avoiding per-core table duplication in LLC).
pub struct MaglevShared {
    pub nb_backends: usize,
    /// Backend IPv4 addresses stored as raw network-byte-order `[u8; 4]` (`10.0.0.1 + i`).
    pub backend_ips: Vec<[u8; 4]>,
    /// Backend Ethernet destination MACs (`02:4d:47:00:hi:lo`).
    pub backend_dmacs: Vec<[u8; 6]>,
    /// Prime-sized `M = 65,537` Maglev consistent-hashing lookup table (`128 KiB`).
    pub lut: Box<[u16; MAGLEV_M]>,
}

impl MaglevShared {
    /// Build the exact Eisenbud et al. (NSDI '16) / Ensō `maglev.hpp` Maglev lookup table.
    pub fn new(nb_backends: usize) -> Self {
        assert!(
            nb_backends > 0 && nb_backends <= 65_534,
            "nb_backends must be in 1..=65534"
        );
        let mut backend_ips = Vec::with_capacity(nb_backends);
        let mut backend_dmacs = Vec::with_capacity(nb_backends);
        let mut offsets = Vec::with_capacity(nb_backends);
        let mut skips = Vec::with_capacity(nb_backends);

        for i in 0..nb_backends {
            let ip_bytes = backend_ip_bytes_for(i);
            backend_ips.push(ip_bytes);
            backend_dmacs.push(backend_dmac_for(i));
            // Match `maglev.hpp`: `backend_ips_[i]` holds `rte_cpu_to_be_32(ip)` in memory;
            // on little-endian x86_64 reading `*(uint32_t*)&backend_ips_[i]` equals `from_le_bytes`.
            let ip_word = u32::from_le_bytes(ip_bytes);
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

        Self {
            nb_backends,
            backend_ips,
            backend_dmacs,
            lut,
        }
    }

    /// Hash a 5-tuple from the raw inner packet (`pkt[14..38]`) identically to `maglev.hpp:132-139`.
    #[inline(always)]
    pub fn hash_pkt_5tuple(pkt: &[u8; MAGLEV_PKT_BYTES]) -> u32 {
        let proto = pkt[23] as u32;
        let w0 = u32::from_le_bytes([pkt[26], pkt[27], pkt[28], pkt[29]]);
        let w1 = u32::from_le_bytes([pkt[30], pkt[31], pkt[32], pkt[33]]) ^ proto;
        let w2 = u32::from_le_bytes([pkt[34], pkt[35], pkt[36], pkt[37]]);
        jhash_3words(w0, w1, w2, 0)
    }

    /// Stateless reference Maglev LUT lookup for end-to-end verification.
    #[inline(always)]
    pub fn reference_backend(&self, pkt: &[u8; MAGLEV_PKT_BYTES]) -> u16 {
        let h = Self::hash_pkt_5tuple(pkt);
        self.lut[(h as usize) % MAGLEV_M]
    }
}

// =============================================================================
// 3. Per-Core Stateful 4-Way FIFO-Evict Connection Hash Table (`maglev.hpp`)
// =============================================================================

/// Exact 8-byte `rte_fbk_hash_entry` packing (`maglev.hpp:148-183`):
/// - bits `32..63`: `key: u32` (5-tuple `jhash`)
/// - bits `16..31`: `value: u16` (`backend_id`)
/// - bits  `0..15`: `is_entry: u16` (`bit 0` = occupied; on slot 0 of bucket, `bits 1..2` = newest slot idx)
#[inline(always)]
const fn pack_flow_entry(key: u32, backend_id: u16, is_entry: u16) -> u64 {
    ((key as u64) << 32) | ((backend_id as u64) << 16) | (is_entry as u64)
}

#[inline(always)]
const fn entry_key(e: u64) -> u32 {
    (e >> 32) as u32
}

#[inline(always)]
const fn entry_val(e: u64) -> u16 {
    ((e >> 16) & 0xffff) as u16
}

#[inline(always)]
const fn entry_meta(e: u64) -> u16 {
    (e & 0xffff) as u16
}

/// Core-private `1024`-entry 4-way FIFO-evict stateful connection table (`8 KiB`, L1d-hot).
#[repr(align(64))]
pub struct MaglevFlowTable {
    entries: [u64; FLOW_ENTRIES],
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

impl Default for MaglevFlowTable {
    fn default() -> Self {
        Self::new()
    }
}

impl MaglevFlowTable {
    pub fn new() -> Self {
        Self {
            entries: [0u64; FLOW_ENTRIES],
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Clear all cached flows AND counters (used between distinct runs / workloads).
    pub fn reset_all(&mut self) {
        self.entries.fill(0);
        self.hits = 0;
        self.misses = 0;
        self.evictions = 0;
    }

    /// Reset measurement counters while keeping warmed flows intact (used on post-warmup `RESET`).
    pub fn reset_counters(&mut self) {
        self.hits = 0;
        self.misses = 0;
        self.evictions = 0;
    }

    /// Exact stateful 4-way lookup / insert / FIFO eviction matching `maglev.hpp:147-184`.
    /// Returns `(backend_id, was_hit)`.
    #[inline(always)]
    pub fn lookup_or_insert(&mut self, shared: &MaglevShared, hash: u32) -> (u16, bool) {
        let bucket = ((hash as usize) & FLOW_BUCKET_MASK) << 2;
        // Safety: bucket in 0..1020 step 4, so bucket + 0..3 always in bounds of `entries[1024]`.
        for i in 0..FLOW_ENTRIES_PER_BUCKET {
            let e = unsafe { *self.entries.get_unchecked(bucket + i) };
            let meta = entry_meta(e);
            if meta == 0 {
                let bid = unsafe { *shared.lut.get_unchecked((hash as usize) % MAGLEV_M) };
                unsafe {
                    *self.entries.get_unchecked_mut(bucket + i) = pack_flow_entry(hash, bid, 1);
                    // Track newest slot index in bucket[0]'s `is_entry` (identical to `maglev.hpp:159`).
                    let e0 = *self.entries.get_unchecked(bucket);
                    *self.entries.get_unchecked_mut(bucket) =
                        (e0 & !0xffffu64) | (((i as u64) << 1) | 1);
                }
                self.misses += 1;
                return (bid, false);
            }
            if entry_key(e) == hash {
                self.hits += 1;
                return (entry_val(e), true);
            }
        }

        // 4-way bucket full -> look up M=65537 Maglev LUT and FIFO-evict oldest slot!
        let bid = unsafe { *shared.lut.get_unchecked((hash as usize) % MAGLEV_M) };
        let e0 = unsafe { *self.entries.get_unchecked(bucket) };
        let victim = (((entry_meta(e0) >> 1) as usize) + 1) & (FLOW_ENTRIES_PER_BUCKET - 1);
        unsafe {
            *self.entries.get_unchecked_mut(bucket + victim) = pack_flow_entry(hash, bid, 1);
            let e0_after = *self.entries.get_unchecked(bucket);
            *self.entries.get_unchecked_mut(bucket) =
                (e0_after & !0xffffu64) | (((victim as u64) << 1) | 1);
        }
        self.misses += 1;
        self.evictions += 1;
        (bid, false)
    }

    /// Execute complete stateful Maglev L4 LB forwarding on a `52 B` inner Eth/IPv4/UDP packet:
    /// 1. Compute 5-tuple `jhash`;
    /// 2. Probe stateful 4-way connection table (fallback to `M = 65,537` LUT + FIFO eviction);
    /// 3. Rewrite inner Ethernet `dst_mac` = `backend_dmac[bid]`;
    /// 4. Rewrite IPv4 `dst_ip` = `backend_ip[bid]` + RFC 1624 incremental IPv4 header checksum!
    #[inline(always)]
    pub fn process_pkt(&mut self, shared: &MaglevShared, pkt: &mut [u8; MAGLEV_PKT_BYTES]) -> (u16, bool) {
        let hash = MaglevShared::hash_pkt_5tuple(pkt);
        let (bid, was_hit) = self.lookup_or_insert(shared, hash);
        let bid_idx = bid as usize;

        let new_dmac = unsafe { *shared.backend_dmacs.get_unchecked(bid_idx) };
        let new_ip = unsafe { *shared.backend_ips.get_unchecked(bid_idx) };

        let old_ip_be = u32::from_be_bytes([pkt[30], pkt[31], pkt[32], pkt[33]]);
        let new_ip_be = u32::from_be_bytes(new_ip);
        let old_csum_be = u16::from_be_bytes([pkt[24], pkt[25]]);
        let new_csum_be = ipv4_csum_update_u32(old_csum_be, old_ip_be, new_ip_be);

        pkt[0..6].copy_from_slice(&new_dmac);
        pkt[24..26].copy_from_slice(&new_csum_be.to_be_bytes());
        pkt[30..34].copy_from_slice(&new_ip);

        (bid, was_hit)
    }
}

// =============================================================================
// 4. RFC 1071 / RFC 1624 IPv4 Header Checksum + Wire Packet Helpers
// =============================================================================

/// Compute RFC 1071 ones'-complement IPv4 header checksum (returns `0` when header checksum is valid).
#[inline(always)]
pub fn ipv4_checksum(hdr: &[u8; 20]) -> u16 {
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

/// RFC 1624 incremental IPv4 header checksum update when replacing a 32-bit field (`old_be -> new_be`).
#[inline(always)]
pub const fn ipv4_csum_update_u32(old_csum_be: u16, old_be: u32, new_be: u32) -> u16 {
    let mut sum: u32 = (!old_csum_be) as u32;
    sum += (!(old_be >> 16)) & 0xffff;
    sum += (!old_be) & 0xffff;
    sum += (new_be >> 16) & 0xffff;
    sum += new_be & 0xffff;
    sum = (sum & 0xffff) + (sum >> 16);
    sum = (sum & 0xffff) + (sum >> 16);
    !(sum as u16)
}

/// Pack `(rpc_seq, op)` into the 8-byte wire `seq_meta` field at `pkt[42..50]`.
#[inline(always)]
pub const fn pack_maglev_meta(rpc_seq: u64, op: u8) -> u64 {
    (rpc_seq & SEQ_MASK) | ((op as u64) << 56)
}

#[inline(always)]
pub const fn unpack_maglev_meta(meta: u64) -> (u64, u8) {
    (meta & SEQ_MASK, (meta >> 56) as u8)
}

/// Deterministic 5-tuple generator mapping `flow_id in 0..1_048_576` to distinct `(src_ip, src_port)`.
#[inline(always)]
pub const fn flow_src_ip_port(flow_id: u32) -> ([u8; 4], u16) {
    let b2 = ((flow_id >> 8) & 0xff) as u8;
    let b3 = (flow_id & 0xff) as u8;
    let hi = (flow_id >> 16) & 0x0f; // 0..15 for 2^20 flows
    let src_ip = [192, 168, b2, b3];
    let src_port = 10_000u16.wrapping_add(((hi * 257) + (b3 as u32)) as u16);
    (src_ip, src_port)
}

/// Extra 16-bit bit-exact flow integrity tag stored at `pkt[50..52]`.
#[inline(always)]
pub const fn flow_tag_for(flow_id: u32, rpc_seq: u64) -> u16 {
    ((flow_id ^ (rpc_seq as u32) ^ 0xa55a) & 0xffff) as u16
}

/// Build a valid `52 B` inner Ethernet/IPv4/UDP Maglev request packet with RFC 1071 checksum.
#[inline(always)]
pub fn build_maglev_request(
    pkt: &mut [u8; MAGLEV_PKT_BYTES],
    tid: u8,
    rpc_seq: u64,
    flow_id: u32,
    op: u8,
) {
    let (src_ip, src_port) = flow_src_ip_port(flow_id);
    // Inner L2 Ethernet header (14 B)
    pkt[0..6].copy_from_slice(&MAGLEV_VIP_MAC);
    pkt[6..12].copy_from_slice(&[0x02, 0x4d, 0x43, 0x00, 0x00, tid]);
    pkt[12] = 0x08;
    pkt[13] = 0x00;

    // Inner L3 IPv4 header (20 B, total_length = 38 = 20 IPv4 + 8 UDP + 10 payload)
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
    let ip_hdr: &[u8; 20] = pkt[14..34].try_into().unwrap();
    let csum = ipv4_checksum(ip_hdr);
    pkt[24..26].copy_from_slice(&csum.to_be_bytes());

    // Inner L4 UDP header (8 B)
    pkt[34..36].copy_from_slice(&src_port.to_be_bytes());
    pkt[36..38].copy_from_slice(&MAGLEV_DST_PORT.to_be_bytes());
    pkt[38..40].copy_from_slice(&18u16.to_be_bytes()); // 8 UDP + 10 payload
    pkt[40] = 0;
    pkt[41] = 0;

    // App verification payload (10 B)
    let meta = pack_maglev_meta(rpc_seq, op);
    let tag = flow_tag_for(flow_id, rpc_seq);
    pkt[42..50].copy_from_slice(&meta.to_le_bytes());
    pkt[50..52].copy_from_slice(&tag.to_le_bytes());
}

// =============================================================================
// 5. Tear-Proof 1 x 64 B RX & BAR4 Cell Packing (`nc_mrv272` / `wb_lmt`)
// =============================================================================

/// Full-cell 64-bit nonlinear multiplicative integrity tag over `w[0..7]` mixed with `bar_pos`,
/// catching 100% of transient 16 B `MT_NORMAL_NC` `ldp q` beat tears across `q0..q3` (immune to
/// linear XOR multi-bit cancellation such as `(w[0] bit 32) ^ (w[1] bit 24)` inside a torn `q0`!).
#[inline(always)]
pub const fn maglev_cell_tail_tag(w: &[u64; 8], bar_pos: u64) -> u64 {
    const P0: u64 = 0x9e37_79b9_7f4a_7c15;
    const P1: u64 = 0xbf58_476d_1ce4_e5b9;
    const P2: u64 = 0x94d0_49bb_1331_11eb;
    let mut acc = bar_pos.wrapping_mul(P0) ^ P1;
    acc = (acc ^ w[0]).wrapping_mul(P1);
    acc = (acc ^ w[1]).wrapping_mul(P2);
    acc = (acc ^ w[2]).wrapping_mul(P0);
    acc = (acc ^ w[3]).wrapping_mul(P1);
    acc = (acc ^ w[4]).wrapping_mul(P2);
    acc = (acc ^ w[5]).wrapping_mul(P0);
    acc = (acc ^ w[6]).wrapping_mul(P1);
    acc ^ (acc >> 31)
}

/// 32-bit nonlinear integrity tag over the first 52 bytes (`w[0..6]` + low 32 bits of `w[6]`)
/// mixed with `rx_seq`, stored in bytes `[52..56]` of a 64 B `PEM0 WC` host RX cell so any 32 B
/// PCIe WC beat split (`[32..64]` landing before `[0..32]`) is detected without linear cancellation.
#[inline(always)]
pub const fn rx_cell_tag(w: &[u64; 7], rx_seq: u64) -> u32 {
    const P0: u64 = 0x9e37_79b9_7f4a_7c15;
    const P1: u64 = 0xbf58_476d_1ce4_e5b9;
    const P2: u64 = 0x94d0_49bb_1331_11eb;
    let mut acc = rx_seq.wrapping_mul(P0) ^ 0x517c_c1b7_2722_0a95;
    acc = (acc ^ w[0]).wrapping_mul(P1);
    acc = (acc ^ w[1]).wrapping_mul(P2);
    acc = (acc ^ w[2]).wrapping_mul(P0);
    acc = (acc ^ w[3]).wrapping_mul(P1);
    acc = (acc ^ w[4]).wrapping_mul(P2);
    acc = (acc ^ w[5]).wrapping_mul(P0);
    acc = (acc ^ (w[6] & 0xffff_ffffu64)).wrapping_mul(P1);
    acc ^= acc >> 32;
    (acc as u32) | 1
}
/// Pack a `52 B` incoming Maglev packet into a tear-proof `64 B` `PEM0 WC` host RX cell:
/// `[0..52]` pkt, `[52..56]` `rx_cell_tag` (u32 LE), `[56..64]` `rx_seq` (word 7 written last).
#[inline(always)]
pub fn pack_maglev_rx_cell(pkt: &[u8; MAGLEV_PKT_BYTES], rx_seq: u64) -> [u64; 8] {
    let mut bytes = [0u8; 64];
    bytes[0..MAGLEV_PKT_BYTES].copy_from_slice(pkt);
    let mut w7 = [0u64; 7];
    for i in 0..7 {
        w7[i] = u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    let tag = rx_cell_tag(&w7, rx_seq);
    w7[6] = (w7[6] & 0xffff_ffffu64) | ((tag as u64) << 32);
    [w7[0], w7[1], w7[2], w7[3], w7[4], w7[5], w7[6], rx_seq]
}

/// Result of polling a single 64 B `PEM0 WC` Maglev RX cell on `saturn`.
#[derive(Clone, Copy)]
pub enum RxCellPoll {
    Empty,
    Torn,
    Ready([u8; MAGLEV_PKT_BYTES]),
}

/// Tear-proof host polling of a 64 B `PEM0 WC` Maglev RX cell.
/// Checks `w[7] == expected_seq` (Acquire) and verifies `rx_cell_tag` over all 52 bytes.
#[inline(always)]
pub unsafe fn poll_maglev_rx_cell(ptr: *const u8, expected_seq: u64) -> RxCellPoll {
    use std::sync::atomic::{AtomicU64, Ordering};
    let p = ptr.cast::<AtomicU64>();
    let seq = unsafe { (*p.add(7)).load(Ordering::Acquire) };
    if seq != expected_seq {
        return RxCellPoll::Empty;
    }
    let mut w7 = [0u64; 7];
    for i in 0..7 {
        w7[i] = unsafe { (*p.add(i)).load(Ordering::Relaxed) };
    }
    let got_tag = (w7[6] >> 32) as u32;
    if got_tag != rx_cell_tag(&w7, expected_seq) {
        return RxCellPoll::Torn;
    }
    let mut pkt = [0u8; MAGLEV_PKT_BYTES];
    for i in 0..6 {
        pkt[i * 8..(i + 1) * 8].copy_from_slice(&w7[i].to_le_bytes());
    }
    pkt[48..52].copy_from_slice(&(w7[6] as u32).to_le_bytes());
    RxCellPoll::Ready(pkt)
}

/// Pack a rewritten `52 B` Maglev packet into a tear-proof `64 B` BAR4 cell for `nc_mrv272` / `wb_lmt`:
/// `[0..52]` pkt, `[52..56]` `(bar_pos as u32)` LE, `[56..64]` `maglev_cell_tail_tag(&w, bar_pos)`.
#[inline(always)]
pub fn pack_maglev_bar4_cell(pkt: &[u8; MAGLEV_PKT_BYTES], bar_pos: u64) -> [u64; 8] {
    let mut bytes = [0u8; 64];
    bytes[0..MAGLEV_PKT_BYTES].copy_from_slice(pkt);
    bytes[52..56].copy_from_slice(&(bar_pos as u32).to_le_bytes());
    let mut w = [0u64; 8];
    for i in 0..7 {
        w[i] = u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    w[7] = maglev_cell_tail_tag(&w, bar_pos);
    w
}

/// Verify a polled `64 B` BAR4 cell against expected `bar_pos`.
#[inline(always)]
pub const fn verify_maglev_bar4_cell(w: &[u64; 8], bar_pos: u64) -> bool {
    let seq_lo = (w[6] >> 32) as u32;
    seq_lo == (bar_pos as u32) && w[7] == maglev_cell_tail_tag(w, bar_pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mrv195::RoceTemplate;
    use mrv279::zc::icrc_fast;

    #[test]
    fn maglev_lut_complete_and_balanced() {
        let shared = MaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut counts = vec![0usize; MAGLEV_DEFAULT_BACKENDS];
        for &bid in shared.lut.iter() {
            assert!((bid as usize) < MAGLEV_DEFAULT_BACKENDS);
            counts[bid as usize] += 1;
        }
        let min_c = *counts.iter().min().unwrap();
        let max_c = *counts.iter().max().unwrap();
        // Eisenbud et al. NSDI '16 guarantees max - min <= 1 (65 or 66 slots per backend for 65537/1000).
        assert_eq!(min_c, 65);
        assert_eq!(max_c, 66);
        assert_eq!(counts.iter().sum::<usize>(), MAGLEV_M);
    }

    #[test]
    fn ipv4_incremental_csum_matches_full_rfc1071_10k_cases() {
        let mut pkt = [0u8; MAGLEV_PKT_BYTES];
        let mut s = 0x1234_5678_9abc_def0u64;
        let next_u32 = |st: &mut u64| -> u32 {
            *st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (*st >> 32) as u32
        };
        let edge_ips: [[u8; 4]; 5] = [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [10, 0, 0, 1],
            [192, 168, 255, 255],
            [127, 255, 0, 255],
        ];
        for i in 0..10_000u32 {
            build_maglev_request(&mut pkt, (i & 15) as u8, (i as u64) + 1, i, OP_NET);
            let hdr0: &[u8; 20] = pkt[14..34].try_into().unwrap();
            assert_eq!(ipv4_checksum(hdr0), 0, "initial checksum invalid at {i}");

            let new_ip = if (i as usize) < edge_ips.len() {
                edge_ips[i as usize]
            } else {
                next_u32(&mut s).to_be_bytes()
            };
            let old_ip_be = u32::from_be_bytes([pkt[30], pkt[31], pkt[32], pkt[33]]);
            let old_csum_be = u16::from_be_bytes([pkt[24], pkt[25]]);
            let new_csum_be = ipv4_csum_update_u32(old_csum_be, old_ip_be, u32::from_be_bytes(new_ip));
            pkt[24..26].copy_from_slice(&new_csum_be.to_be_bytes());
            pkt[30..34].copy_from_slice(&new_ip);
            let hdr1: &[u8; 20] = pkt[14..34].try_into().unwrap();
            assert_eq!(ipv4_checksum(hdr1), 0, "updated checksum invalid at {i}");
        }
    }

    #[test]
    fn maglev_cached_16_flows_100pct_hit_and_exact_routing() {
        let shared = MaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut table = MaglevFlowTable::new();
        let mut pkt = [0u8; MAGLEV_PKT_BYTES];

        // Warmup all 16 flows once
        for f in 0..MAGLEV_CACHED_FLOWS {
            build_maglev_request(&mut pkt, 0, (f as u64) + 1, f, OP_NET);
            let exp_bid = shared.reference_backend(&pkt);
            let (bid, _hit) = table.process_pkt(&shared, &mut pkt);
            assert_eq!(bid, exp_bid);
            assert_eq!(&pkt[0..6], &shared.backend_dmacs[exp_bid as usize]);
            assert_eq!(&pkt[30..34], &shared.backend_ips[exp_bid as usize]);
            assert_eq!(ipv4_checksum(pkt[14..34].try_into().unwrap()), 0);
        }
        assert_eq!(table.evictions, 0, "16 cached flows must not evict in 1024-entry table");
        table.reset_counters();

        // Steady-state measurement: 16,000 packets -> 100.00% hit rate!
        for seq in 1..=16_000u64 {
            let f = (seq as u32) & (MAGLEV_CACHED_FLOWS - 1);
            build_maglev_request(&mut pkt, 3, seq, f, OP_NET);
            let exp_bid = shared.reference_backend(&pkt);
            let (bid, hit) = table.process_pkt(&shared, &mut pkt);
            assert!(hit, "expected 100% flow cache hit for flow {f}");
            assert_eq!(bid, exp_bid);
            assert_eq!(&pkt[0..6], &shared.backend_dmacs[exp_bid as usize]);
            assert_eq!(&pkt[30..34], &shared.backend_ips[exp_bid as usize]);
            assert_eq!(ipv4_checksum(pkt[14..34].try_into().unwrap()), 0);
        }
        assert_eq!(table.hits, 16_000);
        assert_eq!(table.misses, 0);
        assert_eq!(table.evictions, 0);
    }

    #[test]
    fn maglev_synflood_random_flows_gt_99pct_miss_and_exact_routing() {
        let shared = MaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut table = MaglevFlowTable::new();
        let mut pkt = [0u8; MAGLEV_PKT_BYTES];
        let mut st = 0xfeed_face_cafe_babeu64;

        for seq in 1..=50_000u64 {
            st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let f = ((st >> 24) as u32) & (MAGLEV_SYNFLOOD_FLOWS - 1);
            build_maglev_request(&mut pkt, (seq & 15) as u8, seq, f, OP_NET);
            let exp_bid = shared.reference_backend(&pkt);
            let (bid, _hit) = table.process_pkt(&shared, &mut pkt);
            assert_eq!(bid, exp_bid);
            assert_eq!(&pkt[0..6], &shared.backend_dmacs[exp_bid as usize]);
            assert_eq!(&pkt[30..34], &shared.backend_ips[exp_bid as usize]);
            assert_eq!(ipv4_checksum(pkt[14..34].try_into().unwrap()), 0);
        }
        let miss_pct = 100.0 * (table.misses as f64) / ((table.hits + table.misses) as f64);
        assert!(miss_pct > 99.5, "SYN flood miss rate too low: {miss_pct:.3}%");
        assert!(table.evictions > 48_000, "expected >48k evictions, got {}", table.evictions);
    }

    #[test]
    fn maglev_bar4_cell_seal_and_tear_detection() {
        let mut pkt = [0u8; MAGLEV_PKT_BYTES];
        build_maglev_request(&mut pkt, 5, 0x12345, 777, OP_NET);
        let bar_pos = 42_001u64;
        let w = pack_maglev_bar4_cell(&pkt, bar_pos);
        assert!(verify_maglev_bar4_cell(&w, bar_pos));
        assert!(!verify_maglev_bar4_cell(&w, bar_pos + 1));

        // Flip any bit in words 0..7 -> must fail verification!
        for wi in 0..8 {
            let mut torn = w;
            torn[wi] ^= 1u64 << (wi * 7);
            assert!(!verify_maglev_bar4_cell(&torn, bar_pos));
        }
        // Regression test: exact 2-bit cancellation inside q0 (`w[0] bit 32` + `w[1] bit 24`)
        // that bypassed linear rotated-XOR!
        let mut torn_q0 = w;
        torn_q0[0] ^= 1u64 << 32;
        torn_q0[1] ^= 1u64 << 24;
        assert!(!verify_maglev_bar4_cell(&torn_q0, bar_pos));
    }
    #[test]
    fn maglev_rx_cell_wc_split_tear_detection() {
        let mut pkt = [0u8; MAGLEV_PKT_BYTES];
        build_maglev_request(&mut pkt, 9, 0xabcdef, 12345, OP_NET);
        let mut cell = pack_maglev_rx_cell(&pkt, 999);
        match unsafe { poll_maglev_rx_cell(cell.as_ptr().cast::<u8>(), 999) } {
            RxCellPoll::Ready(got) => assert_eq!(got, pkt),
            _ => panic!("expected Ready"),
        }
        match unsafe { poll_maglev_rx_cell(cell.as_ptr().cast::<u8>(), 1000) } {
            RxCellPoll::Empty => {}
            _ => panic!("expected Empty"),
        }
        // Simulate PEM0 WC 32 B split: upper half [32..64] landed, lower half [0..32] stale!
        cell[1] ^= 0x1234_5678;
        match unsafe { poll_maglev_rx_cell(cell.as_ptr().cast::<u8>(), 999) } {
            RxCellPoll::Torn => {}
            _ => panic!("expected Torn on stale lower half"),
        }
    }

    #[test]
    fn icrc_fast_52b_matches_sw_crc32() {
        let tpl = RoceTemplate::new(
            [0x0c, 0x42, 0xa1, 0x01, 0x02, 0x03],
            [0x0c, 0x42, 0xa1, 0x53, 0x96, 0x4b],
            [10, 10, 100, 2],
            [10, 10, 100, 1],
            0x0012_3456,
            MAGLEV_PKT_BYTES,
        );
        let mut pkt = [0u8; MAGLEV_PKT_BYTES];
        for i in 0..64u64 {
            build_maglev_request(&mut pkt, (i & 15) as u8, i + 1, (i * 997) as u32, OP_NET);
            let sw = !mrv195::crc32_sw_update(tpl.crc_seed, &pkt);
            let fast = icrc_fast(tpl.crc_seed, &pkt);
            assert_eq!(fast, sw, "52 B ICRC mismatch at iter {i}");
        }
    }
}
