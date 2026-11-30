//! MRV-284: Single-Host-Core `85+ Mpps` Pure `64 B` Raw Ethernet Stateful Maglev L4 LB
//! (`saturn` <-> CN106 `mrv283_card` <-> `mercury` `mrv-raw-client --cqe-compress`).
//!
//! Preserves 100% faithful Ensō §7.3.1 Maglev (`M = 65,537`, `1000` backends, Jenkins
//! `jhash_3words`, per-core `1024`-entry 4-way FIFO connection table, full L2 `dst_mac` +
//! L3 `dst_ip` + RFC 1624 incremental IPv4 checksum + `--dst-ip-only` comparison) while
//! systematically eliminating all 3 pure-software host bottlenecks diagnosed in MRV-282
//! (`#comment-d1807c53`):
//! 1. `H1`: Eliminate `rx_zone -> Aligned64` `2x vmovdqa` stack copy & cross-32 B `[30..34]`
//!    store-forwarding stall via zero-copy in-place `rx_zone` verification/patching +
//!    collision-proof post-`MOVDIR64B` beat restoration.
//! 2. `H2`: Monomorphized zero-credit & `ONE_TO_ONE` hot loop, shift-based BAR4 stride,
//!    register-held `hits/misses/evictions`, single-mask 4-way probe, zero duplicate `tail_q3`
//!    loads, and byte-order-independent single-fold RFC 1624 LE checksum update.
//! 3. `H3`: `2x` packet-level interleaved `jhash_3words` & parallel flow lookup + `+2/+3` L1d
//!    prefetch + zero-copy 1-pair pipelined `MOVDIR64B` (draining narrow stores into L1d
//!    before `MOVDIR64B` reads the 64 B line).

use std::sync::atomic::{AtomicU32, Ordering, compiler_fence};

pub use mrv282::{
    Aligned64, FLOW_BUCKET_MASK, FLOW_BUCKETS, FLOW_ENTRIES, FLOW_ENTRIES_PER_BUCKET,
    MAGLEV_CACHED_FLOWS, MAGLEV_DEFAULT_BACKENDS, MAGLEV_DST_PORT, MAGLEV_M, MAGLEV_PROTO_UDP,
    MAGLEV_SYNFLOOD_FLOWS, MAGLEV_VIP_IP, MAGLEV_VIP_IP_BE, MAGLEV_VIP_IP_LE, MAGLEV_VIP_MAC,
    MAX_RAW_LANES, MaglevFlowTable, MaglevShared, OP_NET, OP_PROBE, RAW_HOST_CTRL_PORT,
    RAW_PKT_BYTES, RAW_SDP_PAYLOAD_BYTES, RX_LANE_BYTES, RX_SLOT_MASK, RX_SLOT_STRIDE,
    RX_SLOTS_PER_LANE, RxPollStatus, jhash_3words, poll_raw_rx_cell, raw_credit_line_offset,
    rx_ring_offset_64, unpack_raw_meta,
};

/// Constant little-endian `u32` of `MAGLEV_VIP_MAC[0..4]` (for `--dst-ip-only` restore).
pub const MAGLEV_VIP_MAC_LO32: u32 = u32::from_le_bytes([
    MAGLEV_VIP_MAC[0],
    MAGLEV_VIP_MAC[1],
    MAGLEV_VIP_MAC[2],
    MAGLEV_VIP_MAC[3],
]);

// =============================================================================
// 1. Byte-Order-Independent Single-Fold RFC 1624 LE Checksum + Compact Backend
// =============================================================================

/// Precompute RFC 1624 ones'-complement delta in little-endian wire byte order
/// for replacing `MAGLEV_VIP_IP` with `new_ip`. By RFC 1071 §1.(2)(B), ones'-complement
/// sums are endianness-independent, eliminating both `bswap16` instructions on x86_64.
#[inline(always)]
pub const fn precompute_vip_csum_delta_le(new_ip: [u8; 4]) -> u16 {
    let old_w0 = u16::from_le_bytes([MAGLEV_VIP_IP[0], MAGLEV_VIP_IP[1]]);
    let old_w1 = u16::from_le_bytes([MAGLEV_VIP_IP[2], MAGLEV_VIP_IP[3]]);
    let new_w0 = u16::from_le_bytes([new_ip[0], new_ip[1]]);
    let new_w1 = u16::from_le_bytes([new_ip[2], new_ip[3]]);
    let mut s = ((!old_w0) as u32)
        + ((!old_w1) as u32)
        + (new_w0 as u32)
        + (new_w1 as u32);
    s = (s & 0xffff) + (s >> 16);
    s = (s & 0xffff) + (s >> 16);
    s as u16
}

/// Update an IPv4 header checksum directly in wire LE `u16` representation (ZERO byte swaps,
/// SINGLE fold since `(!old_csum_le) <= 0xffff` and `delta_le <= 0xffff` => `sum <= 0x1fffe`,
/// so `(sum & 0xffff) + (sum >> 16) <= 0xffff` always).
#[inline(always)]
pub const fn ipv4_csum_with_delta_le(old_csum_le: u16, delta_le: u16) -> u16 {
    let s = ((!old_csum_le) as u32) + (delta_le as u32);
    let folded = (s & 0xffff) + (s >> 16);
    !(folded as u16)
}

/// Compact 16-byte backend record laid out for direct scalar stores (`1000 x 16 B = 16 KiB`, L1d-hot).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct FastBackendEntry {
    pub dmac_lo32: u32,
    pub dmac_hi16: u16,
    pub csum_delta_le: u16,
    pub ip_le: u32,
    pub _pad: u32,
}

const _: () = assert!(size_of::<FastBackendEntry>() == 16 && align_of::<FastBackendEntry>() == 16);

/// Shared read-only Maglev `M = 65,537` LUT + fast packed backend directory (built directly
/// from `mrv282::MaglevShared` so consistent-hashing table entries are 100% bit-identical).
pub struct FastMaglevShared {
    pub nb_backends: usize,
    pub backends: Box<[FastBackendEntry]>,
    pub lut: Box<[u16; MAGLEV_M]>,
    pub raw: MaglevShared,
}

impl FastMaglevShared {
    pub fn new(nb_backends: usize) -> Self {
        let raw = MaglevShared::new(nb_backends);
        let mut backends = Vec::with_capacity(nb_backends);
        for b in &raw.backends {
            backends.push(FastBackendEntry {
                dmac_lo32: u32::from_le_bytes([b.dmac[0], b.dmac[1], b.dmac[2], b.dmac[3]]),
                dmac_hi16: u16::from_le_bytes([b.dmac[4], b.dmac[5]]),
                csum_delta_le: precompute_vip_csum_delta_le(b.ip),
                ip_le: u32::from_le_bytes(b.ip),
                _pad: 0,
            });
        }
        let lut = raw.lut.clone();
        Self {
            nb_backends,
            backends: backends.into_boxed_slice(),
            lut,
            raw,
        }
    }
}

// =============================================================================
// 2. 2x Interleaved Jenkins `jhash_3words` (Scalar + Optional AVX-512VL 128-bit)
// =============================================================================

const JHASH_3W_BASE: u32 = 0xdead_beefu32.wrapping_add(12);

/// Interleaved `2x` scalar Jenkins 3-word hash: overlaps the 21-step serial dependency chain
/// of two adjacent packets across Golden Cove's 5 integer ALU + 2 shift/rotate ports.
#[inline(always)]
pub const fn jhash_3words_x2(
    k0_a: u32,
    k1_a: u32,
    k2_a: u32,
    k0_b: u32,
    k1_b: u32,
    k2_b: u32,
) -> (u32, u32) {
    let mut a0 = JHASH_3W_BASE.wrapping_add(k0_a);
    let mut b0 = JHASH_3W_BASE.wrapping_add(k1_a);
    let mut c0 = JHASH_3W_BASE.wrapping_add(k2_a);
    let mut a1 = JHASH_3W_BASE.wrapping_add(k0_b);
    let mut b1 = JHASH_3W_BASE.wrapping_add(k1_b);
    let mut c1 = JHASH_3W_BASE.wrapping_add(k2_b);

    c0 ^= b0;
    c0 = c0.wrapping_sub(b0.rotate_left(14));
    c1 ^= b1;
    c1 = c1.wrapping_sub(b1.rotate_left(14));

    a0 ^= c0;
    a0 = a0.wrapping_sub(c0.rotate_left(11));
    a1 ^= c1;
    a1 = a1.wrapping_sub(c1.rotate_left(11));

    b0 ^= a0;
    b0 = b0.wrapping_sub(a0.rotate_left(25));
    b1 ^= a1;
    b1 = b1.wrapping_sub(a1.rotate_left(25));

    c0 ^= b0;
    c0 = c0.wrapping_sub(b0.rotate_left(16));
    c1 ^= b1;
    c1 = c1.wrapping_sub(b1.rotate_left(16));

    a0 ^= c0;
    a0 = a0.wrapping_sub(c0.rotate_left(4));
    a1 ^= c1;
    a1 = a1.wrapping_sub(c1.rotate_left(4));

    b0 ^= a0;
    b0 = b0.wrapping_sub(a0.rotate_left(14));
    b1 ^= a1;
    b1 = b1.wrapping_sub(a1.rotate_left(14));

    c0 ^= b0;
    c0 = c0.wrapping_sub(b0.rotate_left(24));
    c1 ^= b1;
    c1 = c1.wrapping_sub(b1.rotate_left(24));

    (c0, c1)
}

/// 128-bit `xmm` AVX-512VL (`vprold`) 2-lane SIMD Jenkins 3-word hash.
/// Uses strictly 128-bit vector ops (zero 512-bit frequency throttling on Sapphire Rapids),
/// cutting hash decode/retire pressure in half and freeing 6 GPRs in the `2x` unrolled loop.
#[cfg(all(target_arch = "x86_64", target_feature = "avx512vl"))]
#[inline(always)]
pub fn jhash_3words_x2_simd(
    k0_a: u32,
    k1_a: u32,
    k2_a: u32,
    k0_b: u32,
    k1_b: u32,
    k2_b: u32,
) -> (u32, u32) {
    use std::arch::x86_64::{
        _mm_add_epi32, _mm_cvtsi32_si128, _mm_cvtsi128_si32, _mm_extract_epi32, _mm_rol_epi32,
        _mm_set1_epi32, _mm_sub_epi32, _mm_unpacklo_epi32, _mm_xor_si128,
    };
    unsafe {
        let base = _mm_set1_epi32(JHASH_3W_BASE as i32);
        let mut a = _mm_add_epi32(
            base,
            _mm_unpacklo_epi32(_mm_cvtsi32_si128(k0_a as i32), _mm_cvtsi32_si128(k0_b as i32)),
        );
        let mut b = _mm_add_epi32(
            base,
            _mm_unpacklo_epi32(_mm_cvtsi32_si128(k1_a as i32), _mm_cvtsi32_si128(k1_b as i32)),
        );
        let mut c = _mm_add_epi32(
            base,
            _mm_unpacklo_epi32(_mm_cvtsi32_si128(k2_a as i32), _mm_cvtsi32_si128(k2_b as i32)),
        );

        c = _mm_sub_epi32(_mm_xor_si128(c, b), _mm_rol_epi32::<14>(b));
        a = _mm_sub_epi32(_mm_xor_si128(a, c), _mm_rol_epi32::<11>(c));
        b = _mm_sub_epi32(_mm_xor_si128(b, a), _mm_rol_epi32::<25>(a));
        c = _mm_sub_epi32(_mm_xor_si128(c, b), _mm_rol_epi32::<16>(b));
        a = _mm_sub_epi32(_mm_xor_si128(a, c), _mm_rol_epi32::<4>(c));
        b = _mm_sub_epi32(_mm_xor_si128(b, a), _mm_rol_epi32::<14>(a));
        c = _mm_sub_epi32(_mm_xor_si128(c, b), _mm_rol_epi32::<24>(b));

        (_mm_cvtsi128_si32(c) as u32, _mm_extract_epi32::<1>(c) as u32)
    }
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "avx512vl")))]
#[inline(always)]
pub fn jhash_3words_x2_simd(
    k0_a: u32,
    k1_a: u32,
    k2_a: u32,
    k0_b: u32,
    k1_b: u32,
    k2_b: u32,
) -> (u32, u32) {
    jhash_3words_x2(k0_a, k1_a, k2_a, k0_b, k1_b, k2_b)
}

// =============================================================================
// 3. Register-Counter Fast 4-Way FIFO Stateful Connection Table (Bit-Exact)
// =============================================================================

#[inline(always)]
const fn pack_flow_entry(key: u32, backend_id: u16, meta: u16) -> u64 {
    ((key as u64) << 32) | ((backend_id as u64) << 16) | (meta as u64)
}

/// Core-private `1024`-entry 4-way FIFO-evict connection table (`8 KiB`, L1d-hot),
/// bit-for-bit equivalent to `mrv282::MaglevFlowTable` while keeping `hits/misses/evictions`
/// in caller registers (no per-packet memory RMW) and avoiding read-after-write reload on eviction.
#[repr(align(64))]
pub struct FastFlowTable {
    pub entries: [u64; FLOW_ENTRIES],
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

impl Default for FastFlowTable {
    fn default() -> Self {
        Self::new()
    }
}

impl FastFlowTable {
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

    /// Exact stateful 4-way lookup / insert / FIFO eviction with register-held `hits`
    /// and zero extra mask/want registers (`misses`/`evictions` updated only on miss branch).
    #[inline(always)]
    pub fn lookup_or_insert_local(
        &mut self,
        lut: &[u16; MAGLEV_M],
        hash: u32,
        hits: &mut u64,
    ) -> u16 {
        let bucket = ((hash as usize) & FLOW_BUCKET_MASK) << 2;

        let e0 = unsafe { *self.entries.get_unchecked(bucket) };
        if (e0 & 1) == 0 {
            return self.insert_empty_local(lut, bucket, 0, hash);
        }
        if ((e0 >> 32) as u32) == hash {
            *hits += 1;
            return (e0 >> 16) as u16;
        }

        let e1 = unsafe { *self.entries.get_unchecked(bucket + 1) };
        if (e1 & 1) == 0 {
            return self.insert_empty_local(lut, bucket, 1, hash);
        }
        if ((e1 >> 32) as u32) == hash {
            *hits += 1;
            return (e1 >> 16) as u16;
        }

        let e2 = unsafe { *self.entries.get_unchecked(bucket + 2) };
        if (e2 & 1) == 0 {
            return self.insert_empty_local(lut, bucket, 2, hash);
        }
        if ((e2 >> 32) as u32) == hash {
            *hits += 1;
            return (e2 >> 16) as u16;
        }

        let e3 = unsafe { *self.entries.get_unchecked(bucket + 3) };
        if (e3 & 1) == 0 {
            return self.insert_empty_local(lut, bucket, 3, hash);
        }
        if ((e3 >> 32) as u32) == hash {
            *hits += 1;
            return (e3 >> 16) as u16;
        }

        self.evict_and_insert_local(lut, bucket, e0, hash)
    }

    #[cold]
    #[inline(never)]
    fn insert_empty_local(
        &mut self,
        lut: &[u16; MAGLEV_M],
        bucket: usize,
        way: usize,
        hash: u32,
    ) -> u16 {
        let bid = unsafe { *lut.get_unchecked((hash as usize) % MAGLEV_M) };
        let new_e = pack_flow_entry(hash, bid, 1);
        unsafe {
            if way == 0 {
                *self.entries.get_unchecked_mut(bucket) = new_e;
            } else {
                *self.entries.get_unchecked_mut(bucket + way) = new_e;
                let e0 = *self.entries.get_unchecked(bucket);
                *self.entries.get_unchecked_mut(bucket) =
                    (e0 & !0xffffu64) | (((way as u64) << 1) | 1u64);
            }
        }
        self.misses += 1;
        bid
    }

    #[inline(always)]
    fn evict_and_insert_local(
        &mut self,
        lut: &[u16; MAGLEV_M],
        bucket: usize,
        e0: u64,
        hash: u32,
    ) -> u16 {
        let bid = unsafe { *lut.get_unchecked((hash as usize) % MAGLEV_M) };
        let victim = (((e0 >> 1) as usize) + 1) & (FLOW_ENTRIES_PER_BUCKET - 1);
        let new_e = pack_flow_entry(hash, bid, 1);
        // 100% branchless FIFO victim update (zero 25% branch mispredictions on SYN Flood,
        // zero store-forwarding reload of `entries[bucket]`)!
        let e0_meta = (e0 & !0xffffu64) | (((victim as u64) << 1) | 1u64);
        let e0_next = if victim == 0 { new_e } else { e0_meta };
        unsafe {
            *self.entries.get_unchecked_mut(bucket + victim) = new_e;
            *self.entries.get_unchecked_mut(bucket) = e0_next;
        }
        self.misses += 1;
        self.evictions += 1;
        bid
    }
}

// =============================================================================
// 4. Zero-Copy In-Place `rx_zone` 4-Beat Verify, Patch & Collision-Free Restore
// =============================================================================

/// Acquire-load the `q3` tail readiness word at `rx_ptr[60..64]`.
#[inline(always)]
pub unsafe fn load_tail_q3(rx_ptr: *const u8) -> u32 {
    unsafe { (*rx_ptr.add(60).cast::<AtomicU32>()).load(Ordering::Acquire) }
}

/// Verify `q0 [0..4]` and `q1/q2 [30..34]` directly in-place on `rx_ptr` (ZERO stack copy,
/// ZERO cross-32 B store-forwarding stall) assuming caller already verified `tail_q3 == exp32`.
#[inline(always)]
pub unsafe fn verify_beats_q0_q12_inplace(rx_ptr: *const u8, exp32: u32) -> bool {
    let got_q0 = unsafe { std::ptr::read_unaligned(rx_ptr as *const u32) }.to_le();
    let got_q12 = unsafe { std::ptr::read_unaligned(rx_ptr.add(30) as *const u32) }.to_le();
    let exp16 = exp32 & 0xffff;
    let exp16_dup = exp16 | (exp16 << 16);
    let ok = ((got_q0 ^ exp32) | (got_q12 ^ exp16_dup)) == 0;
    // Prevent LLVM from hoisting payload reads above the 4-beat verification!
    compiler_fence(Ordering::Acquire);
    ok
}

/// Full 4-beat in-place poll on `rx_ptr` (checks `tail_q3`, then `q0` & `q1/q2`).
#[inline(always)]
pub unsafe fn poll_rx_inplace(rx_ptr: *const u8, expected_seq: u64) -> RxPollStatus {
    let exp32 = expected_seq as u32;
    let tail_q3 = unsafe { load_tail_q3(rx_ptr) };
    if tail_q3 != exp32 {
        return RxPollStatus::Empty;
    }
    if unsafe { verify_beats_q0_q12_inplace(rx_ptr, exp32) } {
        RxPollStatus::Ready
    } else {
        RxPollStatus::Torn
    }
}

/// Extract the 3 Jenkins 5-tuple input words directly from `rx_ptr` (no copy!).
#[inline(always)]
pub unsafe fn extract_5tuple_vip_words(rx_ptr: *const u8) -> (u32, u32, u32) {
    unsafe {
        let proto = *rx_ptr.add(23) as u32;
        let w0 = std::ptr::read_unaligned(rx_ptr.add(26) as *const u32).to_le();
        let w1 = MAGLEV_VIP_IP_LE ^ proto;
        let w2 = std::ptr::read_unaligned(rx_ptr.add(34) as *const u32).to_le();
        (w0, w1, w2)
    }
}

/// Patch a 64 B `rx_zone` cell IN-PLACE for direct `MOVDIR64B` into BAR4 (`tail60`).
/// - When `ONE_TO_ONE == true` (`n_rx_lanes == n_tx_lanes`, e.g. `split_4_4`), `bpos == rseq`
///   holds identically so `rx_ptr[60..64]` already contains `bpos as u32` (0 stores to `+60`!).
/// - When `ONE_TO_ONE == false` (e.g. `split_8_4`), writes `bpos as u32` to `rx_ptr[60..64]`.
#[inline(always)]
pub unsafe fn patch_rx_cell_inplace<const DST_IP_ONLY: bool, const ONE_TO_ONE: bool>(
    rx_ptr: *mut u8,
    ent: &FastBackendEntry,
    bpos32: u32,
) {
    unsafe {
        if DST_IP_ONLY {
            std::ptr::write_unaligned(rx_ptr as *mut u32, MAGLEV_VIP_MAC_LO32.to_le());
            std::ptr::write_unaligned(rx_ptr.add(30) as *mut u32, ent.ip_le.to_le());
        } else {
            let old_csum_le = std::ptr::read_unaligned(rx_ptr.add(24) as *const u16).to_le();
            let new_csum_le = ipv4_csum_with_delta_le(old_csum_le, ent.csum_delta_le);
            std::ptr::write_unaligned(rx_ptr as *mut u32, ent.dmac_lo32.to_le());
            std::ptr::write_unaligned(rx_ptr.add(4) as *mut u16, ent.dmac_hi16.to_le());
            std::ptr::write_unaligned(rx_ptr.add(24) as *mut u16, new_csum_le.to_le());
            std::ptr::write_unaligned(rx_ptr.add(30) as *mut u32, ent.ip_le.to_le());
        }
        if !ONE_TO_ONE {
            std::ptr::write_unaligned(rx_ptr.add(60) as *mut u32, bpos32.to_le());
        }
    }
}

/// Restore the 4-beat `rx_seq` stamps on `rx_ptr` immediately AFTER `MOVDIR64B` completes.
/// Guarantees 100% mathematical wraparound & partial-beat tear immunity across infinite wraps:
/// since `RX_SLOTS_PER_LANE = 2048 < 65536`, for EVERY `exp32: u32`:
/// - `exp32 != exp32.wrapping_add(2048)` (q0 & q3 can NEVER false-match next wrap), AND
/// - `(exp32 & 0xffff) != (exp32.wrapping_add(2048) & 0xffff)` (q1 & q2 can NEVER false-match!).
#[inline(always)]
pub unsafe fn restore_rx_beats_inplace<const ONE_TO_ONE: bool>(rx_ptr: *mut u8, exp32: u32) {
    let exp16 = exp32 & 0xffff;
    let exp16_dup = exp16 | (exp16 << 16);
    unsafe {
        std::ptr::write_unaligned(rx_ptr as *mut u32, exp32.to_le());
        std::ptr::write_unaligned(rx_ptr.add(30) as *mut u32, exp16_dup.to_le());
        if !ONE_TO_ONE {
            std::ptr::write_unaligned(rx_ptr.add(60) as *mut u32, exp32.to_le());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mrv282::{build_raw_maglev_request, ipv4_checksum, ipv4_csum_with_delta, pack_raw_rx_cell};

    #[test]
    fn test_csum_delta_le_bit_exact() {
        let fast = FastMaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        // Exhaustive all 65,536 old_csum values for first 16 + last 16 backends
        for bid in (0..16).chain((MAGLEV_DEFAULT_BACKENDS - 16)..MAGLEV_DEFAULT_BACKENDS) {
            let ref_delta = fast.raw.backends[bid].csum_delta;
            let le_delta = fast.backends[bid].csum_delta_le;
            for old_be in 0u32..=65535u32 {
                let old_be16 = old_be as u16;
                let ref_bytes = ipv4_csum_with_delta(old_be16, ref_delta).to_be_bytes();
                let old_le16 = u16::from_le_bytes(old_be16.to_be_bytes());
                let got_bytes = ipv4_csum_with_delta_le(old_le16, le_delta).to_le_bytes();
                assert_eq!(
                    got_bytes, ref_bytes,
                    "csum mismatch bid={bid} old_be={old_be16:#06x}"
                );
            }
        }
        // All 1,000 backends across 256 strided old_csum values + full RFC 1071 header check
        let mut pkt = [0u8; RAW_PKT_BYTES];
        build_raw_maglev_request(&mut pkt, 3, 42, 777, OP_NET);
        for bid in 0..MAGLEV_DEFAULT_BACKENDS {
            let mut copy = pkt;
            let old_le = u16::from_le_bytes([copy[24], copy[25]]);
            let new_le = ipv4_csum_with_delta_le(old_le, fast.backends[bid].csum_delta_le);
            copy[24..26].copy_from_slice(&new_le.to_le_bytes());
            copy[30..34].copy_from_slice(&fast.backends[bid].ip_le.to_le_bytes());
            let hdr: &[u8; 20] = copy[14..34].try_into().unwrap();
            assert_eq!(ipv4_checksum(hdr), 0, "RFC 1071 verify failed for bid={bid}");
        }
    }

    #[test]
    fn test_jhash_x2_and_simd_bit_exact() {
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut next_u32 = || -> u32 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 32) as u32
        };
        // Edge cases
        let edges = [
            (0, 0, 0, u32::MAX, u32::MAX, u32::MAX),
            (1, 2, 3, 4, 5, 6),
            (0xdead_beef, 0, 0x1234, 0, 0xdead_beef, 0xffff_0000),
        ];
        for (a0, b0, c0, a1, b1, c1) in edges {
            let r0 = jhash_3words(a0, b0, c0, 0);
            let r1 = jhash_3words(a1, b1, c1, 0);
            assert_eq!(jhash_3words_x2(a0, b0, c0, a1, b1, c1), (r0, r1));
            assert_eq!(jhash_3words_x2_simd(a0, b0, c0, a1, b1, c1), (r0, r1));
        }
        // 20,000 pseudorandom pairs
        for _ in 0..20_000 {
            let (a0, b0, c0) = (next_u32(), next_u32(), next_u32());
            let (a1, b1, c1) = (next_u32(), next_u32(), next_u32());
            let r0 = jhash_3words(a0, b0, c0, 0);
            let r1 = jhash_3words(a1, b1, c1, 0);
            assert_eq!(jhash_3words_x2(a0, b0, c0, a1, b1, c1), (r0, r1));
            assert_eq!(jhash_3words_x2_simd(a0, b0, c0, a1, b1, c1), (r0, r1));
        }
    }

    #[test]
    fn test_fast_flow_table_bit_exact_with_mrv282() {
        let fast_sh = FastMaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut ref_tbl = MaglevFlowTable::new();
        let mut fast_tbl = FastFlowTable::new();
        let mut lh = 0u64;

        // Edge case: hash == 0
        let b_ref0 = ref_tbl.lookup_or_insert(&fast_sh.raw, 0);
        let b_fast0 = fast_tbl.lookup_or_insert_local(&fast_sh.lut, 0, &mut lh);
        assert_eq!(b_ref0, b_fast0);
        assert_eq!(ref_tbl.hits, lh);
        assert_eq!(ref_tbl.misses, fast_tbl.misses);

        // Repeat hash == 0 (hit)
        let b_ref1 = ref_tbl.lookup_or_insert(&fast_sh.raw, 0);
        let b_fast1 = fast_tbl.lookup_or_insert_local(&fast_sh.lut, 0, &mut lh);
        assert_eq!(b_ref1, b_fast1);
        assert_eq!(ref_tbl.hits, lh);

        // 50,000 mixed Cached + SYN Flood hashes triggering fills, hits, and heavy FIFO evictions
        let mut s: u64 = 0xfeed_face_cafe_babe;
        for i in 0..50_000u32 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let h = if (i & 3) == 0 {
                // Force collisions in bucket 0 and 1
                (((s >> 32) as u32) & !0xff) | (i & 1)
            } else {
                (s >> 32) as u32
            };
            let br = ref_tbl.lookup_or_insert(&fast_sh.raw, h);
            let bf = fast_tbl.lookup_or_insert_local(&fast_sh.lut, h, &mut lh);
            assert_eq!(br, bf, "bid mismatch at i={i} h={h:#x}");
        }
        assert_eq!(ref_tbl.hits, lh);
        assert_eq!(ref_tbl.misses, fast_tbl.misses);
        assert_eq!(ref_tbl.evictions, fast_tbl.evictions);
    }

    #[test]
    fn test_inplace_rx_zone_equivalence_and_wraparound_tear_safety() {
        let fast_sh = FastMaglevShared::new(MAGLEV_DEFAULT_BACKENDS);

        fn run_scenario<const DST_IP_ONLY: bool, const ONE_TO_ONE: bool>(
            fast_sh: &FastMaglevShared,
            bpos_mult: u64,
        ) {
            let mut ref_tbl = MaglevFlowTable::new();
            let mut fast_tbl = FastFlowTable::new();
            let mut lh = 0u64;

            // Simulated 2048-slot 64 B-aligned rx_zone lane
            let mut ring_ref = vec![Aligned64::default(); RX_SLOTS_PER_LANE];
            let mut ring_fast = vec![Aligned64::default(); RX_SLOTS_PER_LANE];

            // Test 5 full wraparounds (10,240 packets) plus critical collision sequence numbers:
            // - rseq = 10 (backend_ip[0..2] LE = 0x000a)
            // - rseq = 2048 / 4096 (N:1 bpos wraparound collision!)
            // - rseq = 65546 (65536 + 10)
            // - rseq = 0x0047_4d02 (backend_dmac[0..4] LE)
            let mut test_seqs: Vec<u64> = (1u64..=10_240).collect();
            for &special in &[65_546u64, 0x0047_4d02u64] {
                test_seqs.push(special - RX_SLOTS_PER_LANE as u64);
                test_seqs.push(special);
            }

            for (idx, &rseq) in test_seqs.iter().enumerate() {
                let slot = ((rseq - 1) as usize) & RX_SLOT_MASK;
                let bpos = if ONE_TO_ONE { rseq } else { rseq * bpos_mult };
                let flow_id = (idx as u32) % 4096;
                let mut frame = [0u8; RAW_PKT_BYTES];
                build_raw_maglev_request(&mut frame, (idx & 15) as u8, rseq, flow_id, OP_NET);
                let packed = pack_raw_rx_cell(&frame, rseq);
                let packed_bytes: [u8; 64] = unsafe { std::mem::transmute(packed) };

                // Before card writes `rseq`, slot MUST report Empty (never false-ready or false-torn!)
                let fast_ptr = ring_fast[slot].0.as_mut_ptr();
                assert_eq!(
                    unsafe { poll_rx_inplace(fast_ptr, rseq) },
                    RxPollStatus::Empty,
                    "false trigger before card write! rseq={rseq} bpos={bpos} one_to_one={ONE_TO_ONE} dip={DST_IP_ONLY}"
                );

                // Simulate EVERY single-beat partial `PEM0 WC` tear (3 beats arrive, 1 beat stays stale):
                // Must NEVER return Ready!
                let saved_stale = ring_fast[slot].0;
                for missing_beat in 0..4usize {
                    let mut partial = packed_bytes;
                    let b_start = missing_beat * 16;
                    partial[b_start..b_start + 16].copy_from_slice(&saved_stale[b_start..b_start + 16]);
                    ring_fast[slot].0 = partial;
                    let st = unsafe { poll_rx_inplace(ring_fast[slot].0.as_ptr(), rseq) };
                    assert_ne!(
                        st,
                        RxPollStatus::Ready,
                        "SILENT TEAR LEAK! missing_beat={missing_beat} rseq={rseq:#x} one_to_one={ONE_TO_ONE} dip={DST_IP_ONLY}"
                    );
                }

                // Now write complete 64 B cell to both rings
                ring_ref[slot].0 = packed_bytes;
                ring_fast[slot].0 = packed_bytes;

                // Reference H0 path (`mrv282`)
                let mut work_ref = Aligned64::default();
                assert_eq!(
                    unsafe { poll_raw_rx_cell(ring_ref[slot].0.as_ptr(), rseq, &mut work_ref) },
                    RxPollStatus::Ready
                );
                ref_tbl.process_direct_cell::<DST_IP_ONLY>(&fast_sh.raw, &mut work_ref.0);
                work_ref.0[60..64].copy_from_slice(&(bpos as u32).to_le_bytes());

                // Optimized in-place path (`H1..H3`)
                let p = ring_fast[slot].0.as_mut_ptr();
                assert_eq!(unsafe { poll_rx_inplace(p, rseq) }, RxPollStatus::Ready);
                let (w0, w1, w2) = unsafe { extract_5tuple_vip_words(p) };
                let h = jhash_3words(w0, w1, w2, 0);
                let bid = fast_tbl.lookup_or_insert_local(&fast_sh.lut, h, &mut lh);
                let ent = &fast_sh.backends[bid as usize];
                unsafe { patch_rx_cell_inplace::<DST_IP_ONLY, ONE_TO_ONE>(p, ent, bpos as u32) };

                // Captured 64 B line that `MOVDIR64B` sends to BAR4 MUST be 100% byte-identical!
                assert_eq!(
                    ring_fast[slot].0, work_ref.0,
                    "64B wire mismatch at rseq={rseq} one_to_one={ONE_TO_ONE} dip={DST_IP_ONLY}"
                );

                // Post-MOVDIR64B beat restoration
                unsafe { restore_rx_beats_inplace::<ONE_TO_ONE>(p, rseq as u32) };

                // Immediately after restore, next wrap `rseq + 2048` MUST poll Empty!
                assert_eq!(
                    unsafe { poll_rx_inplace(p, rseq + RX_SLOTS_PER_LANE as u64) },
                    RxPollStatus::Empty,
                    "post-restore wrap collision at rseq={rseq}"
                );
            }
        }

        run_scenario::<false, true>(&fast_sh, 1);
        run_scenario::<true, true>(&fast_sh, 1);
        run_scenario::<false, false>(&fast_sh, 2);
        run_scenario::<true, false>(&fast_sh, 2);
        run_scenario::<false, false>(&fast_sh, 4);
        run_scenario::<true, false>(&fast_sh, 4);
    }
}
