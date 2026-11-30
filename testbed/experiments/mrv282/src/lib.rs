//! MRV-282: Pure `64 B` Raw Ethernet (Ensō §7.3.1 aligned, ZERO RoCEv2 encapsulation)
//! Stateful Maglev L4 Load Balancer (`saturn` <-> CN106 <-> `mercury`).
//!
//! Eliminates all 5 bottlenecks identified in MRV-280 (`#comment-e34b903e`):
//! 1. True `64 B` L2 Ethernet wire frames (`60 B` Eth/IPv4/UDP + `4 B` HW FCS = `84 B` wire,
//!    `148.81 Mpps` 100GbE ceiling, ZERO RoCEv2 outer header, ZERO software ICRC).
//! 2. Zero 8-round serial SplitMix tag: 4-beat `rx_seq` stamping across all four `16 B`
//!    `PEM0 WC` beats (`q0: [0..4]`, `q1/q2: [30..34]`, `q3: [60..64]`) verified in 3 instructions
//!    with 100% immunity to `PEM0 WC` partial beat splits.
//! 3. Contiguous `64 B` stride `rx_zone` (`16` lanes x `2048` slots x `64 B` = `2 MiB`),
//!    AVX2 64 B direct load -> in-place Maglev rewrite -> direct `MOVDIR64B` (`tail60`) with
//!    ZERO stack copies, ZERO peer table lookups, and `B = 32` batch drain + `+2` prefetch.
//! 4. Single-segment `tail60 + vec4` (`32 B` SQE, 4 pkts/LMT line, `B = 64`, `load_8x_u32_stride128`,
//!    ZERO `NC strb`, ZERO payload read on CN106 TX core).
//! 5. Per-RX-queue private NPA `Mempool`s + `16 RX + 4 TX` (`cpus 4..23`) sharing 8 x `2 GiB`
//!    `PEM0 WC` windows (`w = r % 8`).

/// Maglev consistent-hashing lookup table size (prime; 65537 * 2 B = 128 KiB).
pub const MAGLEV_M: usize = 65_537;
/// Default number of backend servers matching Ensō §7.3.1.
pub const MAGLEV_DEFAULT_BACKENDS: usize = 1000;
/// Stateful per-core connection hash table geometry matching `maglev.hpp` (`rte_fbk_hash`).
pub const FLOW_ENTRIES: usize = 1024;
pub const FLOW_ENTRIES_PER_BUCKET: usize = 4;
pub const FLOW_BUCKETS: usize = FLOW_ENTRIES / FLOW_ENTRIES_PER_BUCKET; // 256
pub const FLOW_BUCKET_MASK: usize = FLOW_BUCKETS - 1;

/// Pure Ethernet/IPv4/UDP Maglev frame payload length before 4 B HW FCS (`60 + 4 = 64 B` L2!).
pub const RAW_PKT_BYTES: usize = 60;
/// SDP payload size carried after `SDP_HDR_LEN` (48 B):
/// `[0..60]` raw 60 B frame + `[60..64]` pad + `[64..72]` `seq_meta` u64 copy -> total 120 B.
pub const RAW_SDP_PAYLOAD_BYTES: usize = 72;
/// `rx_poll_tail_off` for `octeon_ep` async SDP polling (`48 + 64 = 112`, 8 B aligned, last word).
pub const RAW_SDP_POLL_TAIL_OFF: usize = mrv195::SDP_HDR_LEN + 64; // 112

/// 48-bit sequence mask (`bits 40..47` = 8-bit `tid` up to 255 threads, `bits 0..39` = local seq).
pub const RAW_SEQ_MASK: u64 = (1u64 << 48) - 1;
pub const OP_NET: u8 = 3;
pub const OP_PROBE: u8 = 4;

/// Default Virtual IP (`192.168.1.1`) and VIP MAC (`02:00:5e:00:01:01`).
pub const MAGLEV_VIP_IP: [u8; 4] = [192, 168, 1, 1];
pub const MAGLEV_VIP_IP_LE: u32 = u32::from_le_bytes(MAGLEV_VIP_IP);
pub const MAGLEV_VIP_IP_BE: u32 = u32::from_be_bytes(MAGLEV_VIP_IP);
pub const MAGLEV_VIP_MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x01, 0x01];
pub const MAGLEV_DST_PORT: u16 = 80;
pub const MAGLEV_PROTO_UDP: u8 = 17;

/// Workload flow cardinalities matching Ensō §7.3.1.
pub const MAGLEV_CACHED_FLOWS: u32 = 16;
pub const MAGLEV_SYNFLOOD_FLOWS: u32 = 1 << 20; // 1,048,576

/// Dedicated TCP control/sync ports for MRV-282 binaries.
pub const RAW_HOST_CTRL_PORT: u16 = 7561;
pub const RAW_CARD_SYNC_ADDR: &str = "0.0.0.0:7559";

/// Contiguous 64 B-stride host `rx_zone` geometry (`16` lanes x `2048` slots x `64 B` = `2 MiB`).
pub const MAX_RAW_LANES: usize = 16;
pub const RX_SLOTS_PER_LANE: usize = 2048;
pub const RX_SLOT_MASK: usize = RX_SLOTS_PER_LANE - 1;
pub const RX_SLOT_STRIDE: usize = 64;
pub const RX_LANE_BYTES: usize = RX_SLOTS_PER_LANE * RX_SLOT_STRIDE; // 128 KiB
pub const CREDIT_BASE_OFF: usize = MAX_RAW_LANES * RX_LANE_BYTES; // 2 MiB

/// Fast shift-based offset into `rx_zone` (`lane in 0..16`, `rx_seq >= 1`).
#[inline(always)]
pub const fn rx_ring_offset_64(lane: usize, rx_seq: u64) -> usize {
    (lane << 17) | ((((rx_seq.wrapping_sub(1)) as usize) & RX_SLOT_MASK) << 6)
}

/// Credit line offset in `rx_zone` (`128 B` stride starting at `2 MiB`).
#[inline(always)]
pub const fn raw_credit_line_offset(lane: usize) -> usize {
    CREDIT_BASE_OFF + (lane << 7)
}

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Aligned64(pub [u8; 64]);

impl Default for Aligned64 {
    #[inline(always)]
    fn default() -> Self {
        Self([0u8; 64])
    }
}

const _: () = assert!(size_of::<Aligned64>() == 64 && align_of::<Aligned64>() == 64);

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

#[inline(always)]
pub const fn jhash_3words(k0: u32, k1: u32, k2: u32, initval: u32) -> u32 {
    let base = JHASH_GOLDEN_RATIO.wrapping_add(12).wrapping_add(initval);
    let a = base.wrapping_add(k0);
    let b = base.wrapping_add(k1);
    let c = base.wrapping_add(k2);
    let (_, _, out) = jhash_final(a, b, c);
    out
}

#[inline(always)]
pub const fn jhash_1word_2hashes(k0: u32, pc_init: u32, pb_init: u32) -> (u32, u32) {
    let base = JHASH_GOLDEN_RATIO.wrapping_add(4).wrapping_add(pc_init);
    let a = base.wrapping_add(k0);
    let b = base;
    let c = base.wrapping_add(pb_init);
    let (_, b_out, c_out) = jhash_final(a, b, c);
    (c_out, b_out)
}

// =============================================================================
// 2. Shared Read-Only Maglev `M = 65,537` Consistent-Hashing Table
// =============================================================================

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

#[inline(always)]
pub const fn backend_ip_bytes_for(backend_id: usize) -> [u8; 4] {
    let ip: u32 = ((10u32 << 24) | 1u32).wrapping_add(backend_id as u32);
    ip.to_be_bytes()
}

/// Precomputed RFC 1624 ones'-complement delta for replacing `MAGLEV_VIP_IP` with `new_ip_be`.
#[inline(always)]
pub const fn precompute_vip_csum_delta(new_ip_be: u32) -> u32 {
    let mut s = ((!(MAGLEV_VIP_IP_BE >> 16)) & 0xffff)
        + ((!MAGLEV_VIP_IP_BE) & 0xffff)
        + ((new_ip_be >> 16) & 0xffff)
        + (new_ip_be & 0xffff);
    s = (s & 0xffff) + (s >> 16);
    s = (s & 0xffff) + (s >> 16);
    s
}

/// Compact 16-byte backend record (1 single cache-line read per packet!).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct BackendEntry {
    pub dmac: [u8; 6],
    pub _pad: u16,
    pub ip: [u8; 4],
    pub csum_delta: u32,
}

const _: () = assert!(size_of::<BackendEntry>() == 16);

/// Read-only Maglev consistent-hashing lookup table + packed backend directory shared via `Arc`
/// across all `H` host worker cores (`128 KiB` LUT + `16 KiB` backend directory, L2-resident).
pub struct MaglevShared {
    pub nb_backends: usize,
    pub backends: Vec<BackendEntry>,
    pub lut: Box<[u16; MAGLEV_M]>,
}

impl MaglevShared {
    pub fn new(nb_backends: usize) -> Self {
        assert!(
            nb_backends > 0 && nb_backends <= 65_534,
            "nb_backends must be in 1..=65534"
        );
        let mut backends = Vec::with_capacity(nb_backends);
        let mut offsets = Vec::with_capacity(nb_backends);
        let mut skips = Vec::with_capacity(nb_backends);

        for i in 0..nb_backends {
            let ip = backend_ip_bytes_for(i);
            let dmac = backend_dmac_for(i);
            let csum_delta = precompute_vip_csum_delta(u32::from_be_bytes(ip));
            backends.push(BackendEntry {
                dmac,
                _pad: 0,
                ip,
                csum_delta,
            });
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

        Self {
            nb_backends,
            backends,
            lut,
        }
    }

    #[inline(always)]
    pub fn hash_pkt_5tuple_vip(pkt: &[u8]) -> u32 {
        let proto = unsafe { *pkt.get_unchecked(23) } as u32;
        let w0 = u32::from_le_bytes(unsafe { *(pkt.as_ptr().add(26) as *const [u8; 4]) });
        let w1 = MAGLEV_VIP_IP_LE ^ proto;
        let w2 = u32::from_le_bytes(unsafe { *(pkt.as_ptr().add(34) as *const [u8; 4]) });
        jhash_3words(w0, w1, w2, 0)
    }

    #[inline(always)]
    pub fn hash_pkt_5tuple(pkt: &[u8]) -> u32 {
        let proto = unsafe { *pkt.get_unchecked(23) } as u32;
        let w0 = u32::from_le_bytes(unsafe { *(pkt.as_ptr().add(26) as *const [u8; 4]) });
        let w1 = u32::from_le_bytes(unsafe { *(pkt.as_ptr().add(30) as *const [u8; 4]) }) ^ proto;
        let w2 = u32::from_le_bytes(unsafe { *(pkt.as_ptr().add(34) as *const [u8; 4]) });
        jhash_3words(w0, w1, w2, 0)
    }

    #[inline(always)]
    pub fn reference_backend(&self, pkt: &[u8]) -> u16 {
        let h = Self::hash_pkt_5tuple(pkt);
        self.lut[(h as usize) % MAGLEV_M]
    }
}

// =============================================================================
// 3. Per-Core Stateful 4-Way FIFO-Evict Connection Hash Table (`maglev.hpp`)
// =============================================================================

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

    pub fn reset_all(&mut self) {
        self.entries.fill(0);
        self.hits = 0;
        self.misses = 0;
        self.evictions = 0;
    }

    pub fn reset_counters(&mut self) {
        self.hits = 0;
        self.misses = 0;
        self.evictions = 0;
    }

    /// Exact stateful 4-way lookup / insert / FIFO eviction matching `maglev.hpp:147-184`.
    #[inline(always)]
    pub fn lookup_or_insert(&mut self, shared: &MaglevShared, hash: u32) -> u16 {
        let bucket = ((hash as usize) & FLOW_BUCKET_MASK) << 2;
        // Unrolled 4-way probe inside a single 32 B L1d half-line.
        let e0 = unsafe { *self.entries.get_unchecked(bucket) };
        if entry_key(e0) == hash && entry_meta(e0) != 0 {
            self.hits += 1;
            return entry_val(e0);
        }
        if entry_meta(e0) == 0 {
            return self.insert_empty(shared, bucket, 0, hash);
        }

        let e1 = unsafe { *self.entries.get_unchecked(bucket + 1) };
        if entry_key(e1) == hash && entry_meta(e1) != 0 {
            self.hits += 1;
            return entry_val(e1);
        }
        if entry_meta(e1) == 0 {
            return self.insert_empty(shared, bucket, 1, hash);
        }

        let e2 = unsafe { *self.entries.get_unchecked(bucket + 2) };
        if entry_key(e2) == hash && entry_meta(e2) != 0 {
            self.hits += 1;
            return entry_val(e2);
        }
        if entry_meta(e2) == 0 {
            return self.insert_empty(shared, bucket, 2, hash);
        }

        let e3 = unsafe { *self.entries.get_unchecked(bucket + 3) };
        if entry_key(e3) == hash && entry_meta(e3) != 0 {
            self.hits += 1;
            return entry_val(e3);
        }
        if entry_meta(e3) == 0 {
            return self.insert_empty(shared, bucket, 3, hash);
        }

        self.evict_and_insert(shared, bucket, e0, hash)
    }

    #[cold]
    #[inline(never)]
    fn insert_empty(&mut self, shared: &MaglevShared, bucket: usize, way: usize, hash: u32) -> u16 {
        let bid = unsafe { *shared.lut.get_unchecked((hash as usize) % MAGLEV_M) };
        unsafe {
            *self.entries.get_unchecked_mut(bucket + way) = pack_flow_entry(hash, bid, 1);
            let e0 = *self.entries.get_unchecked(bucket);
            *self.entries.get_unchecked_mut(bucket) =
                (e0 & !0xffffu64) | (((way as u64) << 1) | 1);
        }
        self.misses += 1;
        bid
    }

    #[inline(always)]
    fn evict_and_insert(&mut self, shared: &MaglevShared, bucket: usize, e0: u64, hash: u32) -> u16 {
        let bid = unsafe { *shared.lut.get_unchecked((hash as usize) % MAGLEV_M) };
        let victim = (((entry_meta(e0) >> 1) as usize) + 1) & (FLOW_ENTRIES_PER_BUCKET - 1);
        unsafe {
            *self.entries.get_unchecked_mut(bucket + victim) = pack_flow_entry(hash, bid, 1);
            let e0_after = *self.entries.get_unchecked(bucket);
            *self.entries.get_unchecked_mut(bucket) =
                (e0_after & !0xffffu64) | (((victim as u64) << 1) | 1);
        }
        self.misses += 1;
        self.evictions += 1;
        bid
    }

    /// Rewrite a `64 B` DirectPush cell in-place (`buf[0..4]` and `buf[30..34]` held the
    /// `rx_seq` beat stamps for incoming VIP requests whose original `dst_mac/dst_ip` were
    /// verified as `MAGLEV_VIP_MAC / MAGLEV_VIP_IP` on CN106 RX).
    /// Const-generic `DST_IP_ONLY` eliminates runtime branch on the hot path.
    #[inline(always)]
    pub fn process_direct_cell<const DST_IP_ONLY: bool>(
        &mut self,
        shared: &MaglevShared,
        buf: &mut [u8; 64],
    ) -> u16 {
        let hash = MaglevShared::hash_pkt_5tuple_vip(buf);
        let bid = self.lookup_or_insert(shared, hash);
        let ent = unsafe { *shared.backends.get_unchecked(bid as usize) };

        if DST_IP_ONLY {
            // Ensō `maglev.hpp` literal single-variable check: restore VIP MAC `[0..4]` and
            // rewrite `dst_ip` ONLY (no `dst_mac` rewrite, no IPv4 checksum recompute).
            unsafe {
                std::ptr::copy_nonoverlapping(MAGLEV_VIP_MAC.as_ptr(), buf.as_mut_ptr(), 4);
                std::ptr::copy_nonoverlapping(ent.ip.as_ptr(), buf.as_mut_ptr().add(30), 4);
            }
        } else {
            // Full L2 `dst_mac` + L3 `dst_ip` + RFC 1624 incremental IPv4 checksum rewrite.
            let old_csum_be = u16::from_be_bytes(unsafe { *(buf.as_ptr().add(24) as *const [u8; 2]) });
            let new_csum_be = ipv4_csum_with_delta(old_csum_be, ent.csum_delta);
            unsafe {
                std::ptr::copy_nonoverlapping(ent.dmac.as_ptr(), buf.as_mut_ptr(), 6);
                std::ptr::copy_nonoverlapping(
                    new_csum_be.to_be_bytes().as_ptr(),
                    buf.as_mut_ptr().add(24),
                    2,
                );
                std::ptr::copy_nonoverlapping(ent.ip.as_ptr(), buf.as_mut_ptr().add(30), 4);
            }
        }
        bid
    }

    /// Rewrite a standard `60 B` Ethernet/IPv4/UDP Maglev packet in-place (used by `sdp_fair`).
    #[inline(always)]
    pub fn process_pkt_60<const DST_IP_ONLY: bool>(
        &mut self,
        shared: &MaglevShared,
        pkt: &mut [u8; RAW_PKT_BYTES],
    ) -> u16 {
        let hash = MaglevShared::hash_pkt_5tuple(pkt);
        let bid = self.lookup_or_insert(shared, hash);
        let ent = unsafe { *shared.backends.get_unchecked(bid as usize) };

        if DST_IP_ONLY {
            pkt[30..34].copy_from_slice(&ent.ip);
        } else {
            let old_ip_be = u32::from_be_bytes([pkt[30], pkt[31], pkt[32], pkt[33]]);
            let old_csum_be = u16::from_be_bytes([pkt[24], pkt[25]]);
            let new_csum_be = if old_ip_be == MAGLEV_VIP_IP_BE {
                ipv4_csum_with_delta(old_csum_be, ent.csum_delta)
            } else {
                ipv4_csum_update_u32(old_csum_be, old_ip_be, u32::from_be_bytes(ent.ip))
            };
            pkt[0..6].copy_from_slice(&ent.dmac);
            pkt[24..26].copy_from_slice(&new_csum_be.to_be_bytes());
            pkt[30..34].copy_from_slice(&ent.ip);
        }
        bid
    }
}

// =============================================================================
// 4. RFC 1071 / RFC 1624 IPv4 Checksum & Raw 60 B Frame Helpers
// =============================================================================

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

#[inline(always)]
pub const fn ipv4_csum_with_delta(old_csum_be: u16, csum_delta: u32) -> u16 {
    let mut s = (!old_csum_be as u32) + csum_delta;
    s = (s & 0xffff) + (s >> 16);
    s = (s & 0xffff) + (s >> 16);
    !(s as u16)
}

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

#[inline(always)]
pub const fn pack_raw_meta(rpc_seq: u64, op: u8) -> u64 {
    (rpc_seq & RAW_SEQ_MASK) | ((op as u64) << 56)
}

#[inline(always)]
pub const fn unpack_raw_meta(meta: u64) -> (u64, u8) {
    (meta & RAW_SEQ_MASK, (meta >> 56) as u8)
}

#[inline(always)]
pub const fn probe_cookie(rpc_seq: u64) -> u64 {
    rpc_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x55aa_55aa_0f0f_f0f0
}

#[inline(always)]
pub const fn flow_src_ip_port(flow_id: u32) -> ([u8; 4], u16) {
    let b2 = ((flow_id >> 8) & 0xff) as u8;
    let b3 = (flow_id & 0xff) as u8;
    let hi = (flow_id >> 16) & 0x0f;
    let src_ip = [192, 168, b2, b3];
    let src_port = 10_000u16.wrapping_add(((hi * 257) + (b3 as u32)) as u16);
    (src_ip, src_port)
}

#[inline(always)]
pub const fn flow_tag_for(flow_id: u32, rpc_seq: u64) -> u16 {
    ((flow_id ^ (rpc_seq as u32) ^ 0xa55a) & 0xffff) as u16
}

#[inline(always)]
pub const fn payload_magic32(flow_id: u32, rpc_seq: u64) -> u32 {
    flow_id.wrapping_mul(0x9e37_79b1) ^ (rpc_seq as u32) ^ 0x2820_cafe
}

/// Build a valid `60 B` pure Ethernet/IPv4/UDP Maglev request packet (+ 4 B HW FCS = `64 B` L2).
#[inline(always)]
pub fn build_raw_maglev_request(
    pkt: &mut [u8; RAW_PKT_BYTES],
    tid: u8,
    rpc_seq: u64,
    flow_id: u32,
    op: u8,
) {
    let (src_ip, src_port) = flow_src_ip_port(flow_id);
    // L2 Ethernet header (14 B)
    pkt[0..6].copy_from_slice(&MAGLEV_VIP_MAC);
    pkt[6..12].copy_from_slice(&[0x02, 0x4d, 0x43, 0x00, 0x00, tid]);
    pkt[12] = 0x08;
    pkt[13] = 0x00;

    // L3 IPv4 header (20 B, total_length = 46 = 20 IPv4 + 8 UDP + 18 payload)
    pkt[14] = 0x45;
    pkt[15] = 0x00;
    pkt[16..18].copy_from_slice(&46u16.to_be_bytes());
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

    // L4 UDP header (8 B, udp_len = 26 = 8 UDP + 18 payload)
    pkt[34..36].copy_from_slice(&src_port.to_be_bytes());
    pkt[36..38].copy_from_slice(&MAGLEV_DST_PORT.to_be_bytes());
    pkt[38..40].copy_from_slice(&26u16.to_be_bytes());
    pkt[40] = 0;
    pkt[41] = 0;

    // App verification payload (18 B: [42..60])
    let meta = pack_raw_meta(rpc_seq, op);
    let tag = flow_tag_for(flow_id, rpc_seq);
    let magic = payload_magic32(flow_id, rpc_seq);
    pkt[42..50].copy_from_slice(&meta.to_le_bytes());
    pkt[50..52].copy_from_slice(&tag.to_le_bytes());
    pkt[52..56].copy_from_slice(&flow_id.to_le_bytes());
    pkt[56..60].copy_from_slice(&magic.to_le_bytes());
}

// =============================================================================
// 5. Zero-Multiply 4-Beat Tear-Proof 64 B `PEM0 WC` RX Cell Packing & Polling
// =============================================================================
//
// Layout of the 64 B `PEM0 WC` RX cell (4 x 16 B beats `q0..q3`):
//   q0 [ 0..16]: bytes [0..4]   = `rx_seq as u32` LE (replaces constant VIP_MAC[0..4])
//   q1 [16..32]: bytes [30..32] = `rx_seq as u16` LE (replaces constant VIP_IP[0..2])
//   q2 [32..48]: bytes [32..34] = `rx_seq as u16` LE (replaces constant VIP_IP[2..4])
//   q3 [48..64]: bytes [60..64] = `rx_seq as u32` LE (free 4-byte tail after 60 B frame)
//
// Because `RX_SLOTS_PER_LANE = 2048 < 65536`, `(rx_seq - 2048) as u16 != rx_seq as u16` ALWAYS:
// ANY stale 16 B beat (`q0`, `q1`, `q2`, or `q3`) is mathematically guaranteed to fail verification!

/// Pack a verified VIP `60 B` Ethernet request into a 4-beat tear-proof `64 B` `PEM0 WC` cell.
/// Compiles on ARM64 to 8 word loads + 4 register bit-insert ops (ZERO stack copy, ZERO multiply).
#[inline(always)]
pub fn pack_raw_rx_cell(frame60: &[u8; RAW_PKT_BYTES], rx_seq: u64) -> [u64; 8] {
    let p = frame60.as_ptr();
    let s32 = rx_seq as u32;
    let s16 = (rx_seq & 0xffff) as u64;
    unsafe {
        let mut w0 = std::ptr::read_unaligned(p as *const u64);
        let w1 = std::ptr::read_unaligned(p.add(8) as *const u64);
        let w2 = std::ptr::read_unaligned(p.add(16) as *const u64);
        let mut w3 = std::ptr::read_unaligned(p.add(24) as *const u64);
        let mut w4 = std::ptr::read_unaligned(p.add(32) as *const u64);
        let w5 = std::ptr::read_unaligned(p.add(40) as *const u64);
        let w6 = std::ptr::read_unaligned(p.add(48) as *const u64);
        let lo56 = std::ptr::read_unaligned(p.add(56) as *const u32);

        // Stamp q0[0..4] = s32
        w0 = (w0 & 0xffff_ffff_0000_0000u64) | (s32 as u64);
        // Stamp q1[30..32] = s16 (top 16 bits of w3, bytes 30..31)
        w3 = (w3 & 0x0000_ffff_ffff_ffffu64) | (s16 << 48);
        // Stamp q2[32..34] = s16 (bottom 16 bits of w4, bytes 32..33)
        w4 = (w4 & 0xffff_ffff_ffff_0000u64) | s16;
        // Stamp q3[60..64] = s32 (top 32 bits of w7)
        let w7 = (lo56 as u64) | ((s32 as u64) << 32);

        [w0, w1, w2, w3, w4, w5, w6, w7]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxPollStatus {
    Empty,
    Torn,
    Ready,
}

/// Ultra-fast zero-multiply 4-beat tear-proof poll of a 64 B `PEM0 WC` cell on `saturn`.
/// Copies the 64 B line straight into `dst` (2 x AVX2 `vmovdqa` on x86_64) and verifies
/// all 4 x 16 B beats (`q0`, `q1`, `q2`, `q3`) in 3 instructions.
#[inline(always)]
pub unsafe fn poll_raw_rx_cell(rx_ptr: *const u8, expected_seq: u64, dst: &mut Aligned64) -> RxPollStatus {
    let exp32 = expected_seq as u32;
    let tail_q3 = unsafe {
        (*rx_ptr.add(60).cast::<std::sync::atomic::AtomicU32>())
            .load(std::sync::atomic::Ordering::Acquire)
    };
    if tail_q3 != exp32 {
        return RxPollStatus::Empty;
    }

    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    unsafe {
        use std::arch::x86_64::{__m256i, _mm256_load_si256, _mm256_store_si256};
        let y0 = _mm256_load_si256(rx_ptr as *const __m256i);
        let y1 = _mm256_load_si256(rx_ptr.add(32) as *const __m256i);
        _mm256_store_si256(dst.0.as_mut_ptr() as *mut __m256i, y0);
        _mm256_store_si256(dst.0.as_mut_ptr().add(32) as *mut __m256i, y1);
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    unsafe {
        std::ptr::copy_nonoverlapping(rx_ptr, dst.0.as_mut_ptr(), 64);
    }

    let got_q0 = u32::from_le_bytes(unsafe { *(dst.0.as_ptr() as *const [u8; 4]) });
    let got_q12 = u32::from_le_bytes(unsafe { *(dst.0.as_ptr().add(30) as *const [u8; 4]) });
    let got_q3 = u32::from_le_bytes(unsafe { *(dst.0.as_ptr().add(60) as *const [u8; 4]) });
    let exp16 = exp32 & 0xffff;
    let exp16_dup = exp16 | (exp16 << 16);

    if ((got_q0 ^ exp32) | (got_q12 ^ exp16_dup) | (got_q3 ^ exp32)) == 0 {
        RxPollStatus::Ready
    } else {
        RxPollStatus::Torn
    }
}

// =============================================================================
// 6. CN106 ARM64 `tail60` 32-bit Scalar `u8` Poll Helper
// =============================================================================

#[cfg(target_arch = "aarch64")]
pub mod cn106_raw {
    use std::arch::asm;

    #[inline(always)]
    pub unsafe fn load_u32_nc(p: *const u8) -> u32 {
        let v: u32;
        unsafe {
            asm!("ldr {v:w}, [{p}]", p = in(reg) p, v = out(reg) v, options(nostack, preserves_flags));
        }
        v
    }

    #[inline(always)]
    pub unsafe fn load_4x_u32_stride128(p0: *const u8) -> [u32; 4] {
        let (r0, r1, r2, r3): (u32, u32, u32, u32);
        unsafe {
            asm!(
                "ldr {r0:w}, [{p}, #0]",
                "ldr {r1:w}, [{p}, #128]",
                "ldr {r2:w}, [{p}, #256]",
                "ldr {r3:w}, [{p}, #384]",
                p = in(reg) p0,
                r0 = out(reg) r0, r1 = out(reg) r1, r2 = out(reg) r2, r3 = out(reg) r3,
                options(nostack, preserves_flags),
            );
        }
        [r0, r1, r2, r3]
    }

    /// Issue 8 independent 32-bit `MT_NORMAL_NC` loads at `p0 + k*128` (`MLP = 8`) for
    /// zero-writeback `tail60 + vec4` polling (`p0 = slot_va + 60`).
    #[inline(always)]
    pub unsafe fn load_8x_u32_stride128(p0: *const u8) -> [u32; 8] {
        let (r0, r1, r2, r3, r4, r5, r6, r7): (u32, u32, u32, u32, u32, u32, u32, u32);
        unsafe {
            asm!(
                "ldr {r0:w}, [{p}, #0]",
                "ldr {r1:w}, [{p}, #128]",
                "ldr {r2:w}, [{p}, #256]",
                "ldr {r3:w}, [{p}, #384]",
                "ldr {r4:w}, [{p}, #512]",
                "ldr {r5:w}, [{p}, #640]",
                "ldr {r6:w}, [{p}, #768]",
                "ldr {r7:w}, [{p}, #896]",
                p = in(reg) p0,
                r0 = out(reg) r0, r1 = out(reg) r1, r2 = out(reg) r2, r3 = out(reg) r3,
                r4 = out(reg) r4, r5 = out(reg) r5, r6 = out(reg) r6, r7 = out(reg) r7,
                options(nostack, preserves_flags),
            );
        }
        [r0, r1, r2, r3, r4, r5, r6, r7]
    }

    /// Constant-length 60 B `vec4` `df=1` SQE store (`32 B`, 4 pkts/LMT line, 2 x `stp`).
    #[inline(always)]
    pub unsafe fn store_vec4_60_const(
        lmt_base: usize,
        lmt_id_bank: u16,
        idx: usize,
        vec4_hdr_w0: u64,
        vec4_sg_w0: u64,
        frame_iova: u64,
    ) {
        let line = (lmt_id_bank as usize) + (idx >> 2);
        let off = (idx & 3) << 5;
        let dst = (lmt_base + (line << 7) + off) as *mut u8;
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "stp {sg}, {iova}, [{dst}, #16]",
                dst = in(reg) dst,
                hdr = in(reg) vec4_hdr_w0,
                sg = in(reg) vec4_sg_w0,
                iova = in(reg) frame_iova,
                options(nostack, preserves_flags),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maglev_lut_uniform_1000_backends() {
        let sh = MaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut counts = vec![0usize; MAGLEV_DEFAULT_BACKENDS];
        for &b in sh.lut.iter() {
            counts[b as usize] += 1;
        }
        let min_c = *counts.iter().min().unwrap();
        let max_c = *counts.iter().max().unwrap();
        assert_eq!(min_c, 65);
        assert_eq!(max_c, 66);
    }

    #[test]
    fn precomputed_csum_delta_exact_all_backends() {
        let sh = MaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut pkt = [0u8; RAW_PKT_BYTES];
        for fid in 0..256u32 {
            let rpc_seq = ((fid as u64) << 1) | 1;
            build_raw_maglev_request(&mut pkt, (fid & 15) as u8, rpc_seq, fid, OP_NET);
            assert_eq!(ipv4_checksum(pkt[14..34].try_into().unwrap()), 0);
            let old_csum = u16::from_be_bytes([pkt[24], pkt[25]]);
            for b in [0usize, 1, 17, 255, 512, 999, (fid as usize) % 1000] {
                let ent = sh.backends[b];
                let c_delta = ipv4_csum_with_delta(old_csum, ent.csum_delta);
                let c_ref = ipv4_csum_update_u32(old_csum, MAGLEV_VIP_IP_BE, u32::from_be_bytes(ent.ip));
                assert_eq!(c_delta, c_ref);
                let mut hdr = [0u8; 20];
                hdr.copy_from_slice(&pkt[14..34]);
                hdr[10..12].copy_from_slice(&c_delta.to_be_bytes());
                hdr[16..20].copy_from_slice(&ent.ip);
                assert_eq!(ipv4_checksum(&hdr), 0, "RFC 1071 verify failed for fid={fid} b={b}");
            }
        }
    }

    #[test]
    fn direct_cell_matches_pkt60_bit_exact() {
        let sh = MaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut ft_dir = MaglevFlowTable::new();
        let mut ft_sdp = MaglevFlowTable::new();
        let mut ft_ip_dir = MaglevFlowTable::new();
        let mut ft_ip_sdp = MaglevFlowTable::new();

        for i in 1..=2000u64 {
            let fid = ((i * 7919) & ((1 << 20) - 1)) as u32;
            let tid = (i & 31) as u8;
            let rpc_seq = ((tid as u64) << 40) | i;
            let mut pkt = [0u8; RAW_PKT_BYTES];
            build_raw_maglev_request(&mut pkt, tid, rpc_seq, fid, OP_NET);
            let exp_bid = sh.reference_backend(&pkt);

            // Pack -> poll -> direct rewrite (full)
            let words = pack_raw_rx_cell(&pkt, i);
            let mut rx_slot = Aligned64::default();
            for wi in 0..8 {
                rx_slot.0[wi * 8..(wi + 1) * 8].copy_from_slice(&words[wi].to_le_bytes());
            }
            let mut work = Aligned64::default();
            let st = unsafe { poll_raw_rx_cell(rx_slot.0.as_ptr(), i, &mut work) };
            assert_eq!(st, RxPollStatus::Ready);
            let bid_d = ft_dir.process_direct_cell::<false>(&sh, &mut work.0);

            // SDP pkt60 rewrite (full)
            let mut pkt_sdp = pkt;
            let bid_s = ft_sdp.process_pkt_60::<false>(&sh, &mut pkt_sdp);
            assert_eq!(bid_d, exp_bid);
            assert_eq!(bid_s, exp_bid);
            assert_eq!(&work.0[..RAW_PKT_BYTES], &pkt_sdp[..]);
            assert_eq!(ipv4_checksum(work.0[14..34].try_into().unwrap()), 0);

            // Also test `dst_ip_only = true` bit-exact equivalence!
            let mut work_ip = Aligned64::default();
            let st2 = unsafe { poll_raw_rx_cell(rx_slot.0.as_ptr(), i, &mut work_ip) };
            assert_eq!(st2, RxPollStatus::Ready);
            let bid_ip_d = ft_ip_dir.process_direct_cell::<true>(&sh, &mut work_ip.0);
            let mut pkt_ip_sdp = pkt;
            let bid_ip_s = ft_ip_sdp.process_pkt_60::<true>(&sh, &mut pkt_ip_sdp);
            assert_eq!(bid_ip_d, exp_bid);
            assert_eq!(bid_ip_s, exp_bid);
            assert_eq!(&work_ip.0[..RAW_PKT_BYTES], &pkt_ip_sdp[..]);
            assert_eq!(&work_ip.0[0..6], &MAGLEV_VIP_MAC);
        }
    }

    #[test]
    fn four_beat_wc_tear_detection_exhaustive() {
        let seq_old = 100u64;
        let seq_new = seq_old + (RX_SLOTS_PER_LANE as u64);
        let mut pkt_old = [0u8; RAW_PKT_BYTES];
        let mut pkt_new = [0u8; RAW_PKT_BYTES];
        build_raw_maglev_request(&mut pkt_old, 1, 100, 7, OP_NET);
        build_raw_maglev_request(&mut pkt_new, 2, 200, 99, OP_NET);

        let w_old = pack_raw_rx_cell(&pkt_old, seq_old);
        let w_new = pack_raw_rx_cell(&pkt_new, seq_new);

        let to_aligned = |w: [u64; 8]| {
            let mut a = Aligned64::default();
            for i in 0..8 {
                a.0[i * 8..(i + 1) * 8].copy_from_slice(&w[i].to_le_bytes());
            }
            a
        };

        let a_old = to_aligned(w_old);
        let a_new = to_aligned(w_new);
        let mut dst = Aligned64::default();

        // Any non-empty subset of stale 16 B beats (q0..q3) MUST NOT return Ready!
        for mask in 1u8..15u8 {
            let mut mixed = a_new;
            for beat in 0..4 {
                if ((mask >> beat) & 1) != 0 {
                    mixed.0[beat * 16..(beat + 1) * 16]
                        .copy_from_slice(&a_old.0[beat * 16..(beat + 1) * 16]);
                }
            }
            let st = unsafe { poll_raw_rx_cell(mixed.0.as_ptr(), seq_new, &mut dst) };
            assert_ne!(
                st,
                RxPollStatus::Ready,
                "stale beat mask={mask:#06b} escaped 4-beat verification!"
            );
        }

        // All 4 fresh beats -> Ready
        assert_eq!(
            unsafe { poll_raw_rx_cell(a_new.0.as_ptr(), seq_new, &mut dst) },
            RxPollStatus::Ready
        );
    }

    #[test]
    fn cached_vs_synflood_hit_rates() {
        let sh = MaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut ft = MaglevFlowTable::new();
        let mut pkt = [0u8; RAW_PKT_BYTES];

        // Warm 16 cached flows
        for fid in 0..MAGLEV_CACHED_FLOWS {
            build_raw_maglev_request(&mut pkt, 0, (fid + 1) as u64, fid, OP_NET);
            ft.process_pkt_60::<false>(&sh, &mut pkt);
        }
        ft.reset_counters();
        for i in 0..10_000u32 {
            let fid = i & (MAGLEV_CACHED_FLOWS - 1);
            build_raw_maglev_request(&mut pkt, 0, (i + 100) as u64, fid, OP_NET);
            ft.process_pkt_60::<false>(&sh, &mut pkt);
        }
        assert_eq!(ft.hits, 10_000);
        assert_eq!(ft.misses, 0);

        // SYN Flood 2^20 pseudo-random flows
        ft.reset_all();
        let mut rng = 0x1234_5678_9abc_def0u64;
        for i in 0..50_000u64 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let fid = ((rng >> 24) as u32) & (MAGLEV_SYNFLOOD_FLOWS - 1);
            build_raw_maglev_request(&mut pkt, 0, i + 1, fid, OP_NET);
            ft.process_pkt_60::<false>(&sh, &mut pkt);
        }
        let miss_pct = 100.0 * (ft.misses as f64) / ((ft.hits + ft.misses) as f64);
        assert!(miss_pct > 99.5, "SYN Flood miss_pct={miss_pct:.2}%");
    }
}
