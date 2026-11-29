//! MRV-278 zero-copy BAR4 TX protocol, host-side x86_64 PCLMULQDQ IEEE CRC-32,
//! CN106 -> saturn peer table sync, branchless `SG2` / `vec4` `STEORL` encoding,
//! `fc_mem` credit safety algebra, and CN106 ARM64 scalar `u8` / in-place `NC strb`
//! emitters.

use std::sync::atomic::{AtomicU64, Ordering};

/// Extended BAR4 slot-15 control block offsets (`[2 MiB .. 4 MiB)`).
pub const CTRL_ZC_MODE: usize = 2 * 1024 * 1024 + 56;
pub const CTRL_ZC_LINES: usize = 2 * 1024 * 1024 + 64;
pub const CTRL_HOST_RX_LANES: usize = 2 * 1024 * 1024 + 72;
pub const CTRL_HOST_BAR4_LANES: usize = 2 * 1024 * 1024 + 80;

/// Host `rx_zone` peer-sync table (`[6 MiB .. 6 MiB + 1024 B)`, unused in 8 MiB `rx_zone`).
/// CN106 RX cores write one 64 B tear-proof record per `tid in 0..16` via PEM0 WC
/// whenever a `mercury` client registers/re-registers, so `saturn` builds exact
/// RoCEv2 templates + `crc_seed` in L1 with ZERO host BAR4 reads.
pub const PEER_TABLE_OFF: usize = 6 * 1024 * 1024;
pub const MAX_SYNC_PEERS: usize = 16;
pub const SIGN_BIT: u64 = 1u64 << 63;
pub const SEQ38_MASK: u64 = (1u64 << 38) - 1;

/// Wire/BAR4 zero-copy mode exchanged in `CTRL_ZC_MODE`.
pub const ZC_MODE_OFF: u64 = 0;
pub const ZC_MODE_SG2: u64 = 1;
pub const ZC_MODE_SG2_U8: u64 = 2;
pub const ZC_MODE_VEC4: u64 = 3;

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Aligned64(pub [u8; 64]);

impl Default for Aligned64 {
    fn default() -> Self {
        Self([0u8; 64])
    }
}

const _: () = assert!(size_of::<Aligned64>() == 64 && align_of::<Aligned64>() == 64);

// =============================================================================
// 1. CN106 -> Saturn Peer Table Sync (PEM0 WC, Tear-Proof)
// =============================================================================

#[inline(always)]
pub const fn peer_sync_tag(w0: u64, w1: u64, w2: u64, w3: u64) -> u64 {
    w0 ^ w1.rotate_left(11) ^ w2.rotate_left(23) ^ w3.rotate_left(37) ^ 0x5a5a_a5a5_1234_5678
}

#[inline(always)]
pub fn pack_peer_sync(
    peer_gen: u64,
    card_mac: [u8; 6],
    card_ip: [u8; 4],
    cli_mac: [u8; 6],
    cli_ip: [u8; 4],
    cli_qpn: u32,
) -> [u64; 8] {
    let mut b1 = [0u8; 8];
    b1[0..6].copy_from_slice(&card_mac);
    b1[6..8].copy_from_slice(&card_ip[0..2]);
    let mut b2 = [0u8; 8];
    b2[0..2].copy_from_slice(&card_ip[2..4]);
    b2[2..8].copy_from_slice(&cli_mac);
    let mut b3 = [0u8; 8];
    b3[0..4].copy_from_slice(&cli_ip);
    b3[4..8].copy_from_slice(&cli_qpn.to_le_bytes());

    let w0 = peer_gen;
    let w1 = u64::from_le_bytes(b1);
    let w2 = u64::from_le_bytes(b2);
    let w3 = u64::from_le_bytes(b3);
    let w7 = peer_sync_tag(w0, w1, w2, w3);
    [w0, w1, w2, w3, 0, 0, 0, w7]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncedPeerInfo {
    pub peer_gen: u64,
    pub card_mac: [u8; 6],
    pub card_ip: [u8; 4],
    pub cli_mac: [u8; 6],
    pub cli_ip: [u8; 4],
    pub cli_qpn: u32,
}

#[inline(always)]
pub fn unpack_peer_sync(w: &[u64; 8]) -> Option<SyncedPeerInfo> {
    if w[0] == 0 || w[7] != peer_sync_tag(w[0], w[1], w[2], w[3]) {
        return None;
    }
    let b1 = w[1].to_le_bytes();
    let b2 = w[2].to_le_bytes();
    let b3 = w[3].to_le_bytes();
    let mut card_mac = [0u8; 6];
    card_mac.copy_from_slice(&b1[0..6]);
    let card_ip = [b1[6], b1[7], b2[0], b2[1]];
    let mut cli_mac = [0u8; 6];
    cli_mac.copy_from_slice(&b2[2..8]);
    let cli_ip = [b3[0], b3[1], b3[2], b3[3]];
    let cli_qpn = u32::from_le_bytes([b3[4], b3[5], b3[6], b3[7]]);
    Some(SyncedPeerInfo {
        peer_gen: w[0],
        card_mac,
        card_ip,
        cli_mac,
        cli_ip,
        cli_qpn,
    })
}

#[inline(always)]
pub unsafe fn poll_peer_sync(rx_zone_ptr: *const u8, tid: usize) -> Option<SyncedPeerInfo> {
    let p = unsafe { rx_zone_ptr.add(PEER_TABLE_OFF + tid * 64).cast::<AtomicU64>() };
    let w0 = unsafe { (*p).load(Ordering::Acquire) };
    if w0 == 0 {
        return None;
    }
    let w7 = unsafe { (*p.add(7)).load(Ordering::Acquire) };
    let w1 = unsafe { (*p.add(1)).load(Ordering::Acquire) };
    let w2 = unsafe { (*p.add(2)).load(Ordering::Acquire) };
    let w3 = unsafe { (*p.add(3)).load(Ordering::Acquire) };
    let arr = [w0, w1, w2, w3, 0, 0, 0, w7];
    unpack_peer_sync(&arr)
}

#[inline(always)]
pub unsafe fn peek_peer_sync_gen(rx_zone_ptr: *const u8, tid: usize) -> u64 {
    let p = unsafe { rx_zone_ptr.add(PEER_TABLE_OFF + tid * 64).cast::<AtomicU64>() };
    unsafe { (*p).load(Ordering::Relaxed) }
}

// =============================================================================
// 2. Zero-Copy BAR4 Trailer Word (`w_tail`) & Phase Bit Algebra
// =============================================================================
//
// Layout of `w_tail` (always in the stripped 8-byte tail of the slot's last active line):
//   bit  63     : phase_bit (`SIGN_BIT` on even wraps 0,2,...; `0` on odd wraps 1,3,...)
//   bits 62..58 : saved_msbs (up to 5 original bit-7s of preceding 64 B lines' last bytes)
//   bits 57..54 : tid (4 bits, 0..15)
//   bits 53..45 : len_div2 (9 bits, tx_len / 2; exact for all even RoCEv2 payload/L2 <= 1022)
//   bits 44..42 : n_lines (3 bits, 1..=6)
//   bits 41..4  : rpc_seq (full 38 bits, incl. bits 34..37 = 4-bit tid)
//   bits  3..0  : flags (`bit 0` = needs_strb, `bit 1` = is_vec4)
pub const FLAG_NEEDS_STRB: u8 = 1 << 0;
pub const FLAG_IS_VEC4: u8 = 1 << 1;

#[inline(always)]
pub const fn phase_bit_for_seq_slots(bar_pos: u64, ring_slots: usize) -> u64 {
    let wrap = ((bar_pos - 1) as usize) / ring_slots;
    if (wrap & 1) == 0 { SIGN_BIT } else { 0 }
}

#[inline(always)]
pub const fn pack_zc_tail(
    phase_bit: u64,
    saved_msbs: u8,
    tid: u8,
    tx_len: u16,
    n_lines: u8,
    rpc_seq: u64,
    flags: u8,
) -> u64 {
    (phase_bit & SIGN_BIT)
        | (((saved_msbs as u64) & 0x1f) << 58)
        | (((tid as u64) & 0xf) << 54)
        | ((((tx_len >> 1) as u64) & 0x1ff) << 45)
        | (((n_lines as u64) & 0x7) << 42)
        | ((rpc_seq & SEQ38_MASK) << 4)
        | ((flags as u64) & 0xf)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZcTail {
    pub saved_msbs: u8,
    pub tid: u8,
    pub tx_len: u16,
    pub n_lines: u8,
    pub rpc_seq: u64,
    pub flags: u8,
}

#[inline(always)]
pub const fn unpack_zc_tail(w_tail: u64) -> ZcTail {
    ZcTail {
        saved_msbs: ((w_tail >> 58) & 0x1f) as u8,
        tid: ((w_tail >> 54) & 0xf) as u8,
        tx_len: (((w_tail >> 45) & 0x1ff) as u16) << 1,
        n_lines: ((w_tail >> 42) & 0x7) as u8,
        rpc_seq: (w_tail >> 4) & SEQ38_MASK,
        flags: (w_tail & 0xf) as u8,
    }
}

/// Apply 1-bit `phase` toggles onto the last byte (`+63, +127, ...`) of `lines[0..n_tog]`,
/// returning the 5-bit `saved_msbs` mask (`bit i` = original bit-7 of `lines[i][63]`).
#[inline(always)]
pub fn apply_line_toggles<const N_TOG: usize>(lines: &mut [Aligned64], phase_bit: u64) -> u8 {
    let p_msb = if (phase_bit & SIGN_BIT) != 0 { 0x80u8 } else { 0u8 };
    let mut saved = 0u8;
    for i in 0..N_TOG {
        let orig = lines[i].0[63];
        saved |= ((orig >> 7) & 1) << i;
        lines[i].0[63] = (orig & 0x7f) | p_msb;
    }
    saved
}

/// Check `N_TOG` toggled bytes against `expected_phase_bit` and compute their exact restored values.
/// Returns `Some([rb0, ...])` if all `N_TOG` lines carry `expected_phase_bit`, or `None` on tear.
#[inline(always)]
pub fn check_and_restore_toggles<const N_TOG: usize>(
    raw: [u8; N_TOG],
    saved_msbs: u8,
    expected_phase_bit: u64,
) -> Option<[u8; N_TOG]> {
    let p_msb = if (expected_phase_bit & SIGN_BIT) != 0 { 0x80u8 } else { 0u8 };
    let mut restored = [0u8; N_TOG];
    for i in 0..N_TOG {
        if (raw[i] & 0x80) != p_msb {
            return None;
        }
        let orig_msb = ((saved_msbs >> i) & 1) << 7;
        restored[i] = (raw[i] & 0x7f) | orig_msb;
    }
    Some(restored)
}

// =============================================================================
// 3. Host-Side x86_64 PCLMULQDQ IEEE CRC-32 (`0xEDB88320`, RoCEv2 ICRC)
// =============================================================================

#[cfg(target_arch = "x86_64")]
mod x86_crc {
    use core::arch::x86_64::*;

    const K_16B_LO: i64 = 0x1_7519_97d0u64 as i64;
    const K_16B_HI: i64 = 0x0_ccaa_009eu64 as i64;
    const K_32B_LO: i64 = 0x0_f1da_05aau64 as i64;
    const K_32B_HI: i64 = 0x1_5a54_6366u64 as i64;
    const K_48B_LO: i64 = 0x0_3db1_ecdcu64 as i64;
    const K_48B_HI: i64 = 0x1_7435_9406u64 as i64;
    const K_64B_LO: i64 = 0x1_5444_2bd4u64 as i64;
    const K_64B_HI: i64 = 0x1_c6e4_1596u64 as i64;
    const K96: i64 = 0x0_ccaa_009eu64 as i64;
    const K64: i64 = 0x1_63cd_6124u64 as i64;
    const MU: i64 = 0x1_f701_1641u64 as i64;
    const PREF: i64 = 0x1_db71_0641u64 as i64;

    #[target_feature(enable = "pclmulqdq,sse4.1")]
    #[inline]
    unsafe fn fold128(v: __m128i, k_lo_hi: __m128i, dst: __m128i) -> __m128i {
        let lo = _mm_clmulepi64_si128::<0x00>(v, k_lo_hi);
        let hi = _mm_clmulepi64_si128::<0x11>(v, k_lo_hi);
        _mm_xor_si128(_mm_xor_si128(dst, lo), hi)
    }

    #[target_feature(enable = "pclmulqdq,sse4.1")]
    #[inline]
    unsafe fn reduce128_to_32(v: __m128i) -> u32 {
        let k96_k64 = _mm_set_epi64x(K64, K96);
        let mu_pref = _mm_set_epi64x(PREF, MU);
        let mask32 = _mm_set_epi32(0, 0, 0, -1);

        let x = _mm_xor_si128(_mm_clmulepi64_si128::<0x00>(v, k96_k64), _mm_srli_si128::<8>(v));
        let x_lo = _mm_and_si128(x, mask32);
        let y = _mm_xor_si128(_mm_clmulepi64_si128::<0x10>(x_lo, k96_k64), _mm_srli_si128::<4>(x));
        let y_lo = _mm_and_si128(y, mask32);
        let t1 = _mm_and_si128(_mm_clmulepi64_si128::<0x00>(y_lo, mu_pref), mask32);
        let t2 = _mm_clmulepi64_si128::<0x10>(t1, mu_pref);
        _mm_extract_epi32::<1>(_mm_xor_si128(y, t2)) as u32
    }

    /// Ultra-fast PCLMULQDQ IEEE CRC-32 for exact 44 B Memcached `get8` replies (~4.5 ns).
    #[target_feature(enable = "pclmulqdq,sse4.1")]
    #[inline]
    pub unsafe fn crc32_ieee_44(init: u32, p: *const u8) -> u32 {
        let w0 = unsafe { p.cast::<u32>().read_unaligned() } ^ init;
        let w1 = unsafe { p.add(4).cast::<u32>().read_unaligned() };
        let w2 = unsafe { p.add(8).cast::<u32>().read_unaligned() };
        let v0 = _mm_set_epi32(w2 as i32, w1 as i32, w0 as i32, 0);
        let v1 = unsafe { _mm_loadu_si128(p.add(12) as *const __m128i) };
        let v2 = unsafe { _mm_loadu_si128(p.add(28) as *const __m128i) };
        let k32 = _mm_set_epi64x(K_32B_HI, K_32B_LO);
        let k16 = _mm_set_epi64x(K_16B_HI, K_16B_LO);
        let t = unsafe { fold128(v0, k32, v2) };
        let t = unsafe { fold128(v1, k16, t) };
        unsafe { reduce128_to_32(t) }
    }

    /// Ultra-fast PCLMULQDQ IEEE CRC-32 for exact 64 B KvStore `get64` replies (~5.5 ns).
    #[target_feature(enable = "pclmulqdq,sse4.1")]
    #[inline]
    pub unsafe fn crc32_ieee_64(init: u32, p: *const u8) -> u32 {
        let iv = _mm_cvtsi32_si128(init as i32);
        let v0 = _mm_xor_si128(unsafe { _mm_loadu_si128(p as *const __m128i) }, iv);
        let v1 = unsafe { _mm_loadu_si128(p.add(16) as *const __m128i) };
        let v2 = unsafe { _mm_loadu_si128(p.add(32) as *const __m128i) };
        let v3 = unsafe { _mm_loadu_si128(p.add(48) as *const __m128i) };
        let k48 = _mm_set_epi64x(K_48B_HI, K_48B_LO);
        let k32 = _mm_set_epi64x(K_32B_HI, K_32B_LO);
        let k16 = _mm_set_epi64x(K_16B_HI, K_16B_LO);
        let t = unsafe { fold128(v0, k48, v3) };
        let t = unsafe { fold128(v1, k32, t) };
        let t = unsafe { fold128(v2, k16, t) };
        unsafe { reduce128_to_32(t) }
    }

    /// Ultra-fast 4-way parallel PCLMULQDQ IEEE CRC-32 for exact 256 B KvStore `get256` (~9 ns).
    #[target_feature(enable = "pclmulqdq,sse4.1")]
    #[inline]
    pub unsafe fn crc32_ieee_256(init: u32, p: *const u8) -> u32 {
        let iv = _mm_cvtsi32_si128(init as i32);
        let mut x0 = _mm_xor_si128(unsafe { _mm_loadu_si128(p as *const __m128i) }, iv);
        let mut x1 = unsafe { _mm_loadu_si128(p.add(16) as *const __m128i) };
        let mut x2 = unsafe { _mm_loadu_si128(p.add(32) as *const __m128i) };
        let mut x3 = unsafe { _mm_loadu_si128(p.add(48) as *const __m128i) };
        let k64 = _mm_set_epi64x(K_64B_HI, K_64B_LO);
        for blk in 1..4usize {
            let base = unsafe { p.add(blk * 64) };
            x0 = unsafe { fold128(x0, k64, _mm_loadu_si128(base as *const __m128i)) };
            x1 = unsafe { fold128(x1, k64, _mm_loadu_si128(base.add(16) as *const __m128i)) };
            x2 = unsafe { fold128(x2, k64, _mm_loadu_si128(base.add(32) as *const __m128i)) };
            x3 = unsafe { fold128(x3, k64, _mm_loadu_si128(base.add(48) as *const __m128i)) };
        }
        let k48 = _mm_set_epi64x(K_48B_HI, K_48B_LO);
        let k32 = _mm_set_epi64x(K_32B_HI, K_32B_LO);
        let k16 = _mm_set_epi64x(K_16B_HI, K_16B_LO);
        let t = unsafe { fold128(x0, k48, x3) };
        let t = unsafe { fold128(x1, k32, t) };
        let t = unsafe { fold128(x2, k16, t) };
        unsafe { reduce128_to_32(t) }
    }

    #[target_feature(enable = "pclmulqdq,sse4.1")]
    #[inline]
    pub unsafe fn crc32_ieee_generic(init: u32, data: &[u8]) -> u32 {
        let n = data.len();
        if n == 44 {
            return unsafe { crc32_ieee_44(init, data.as_ptr()) };
        }
        if n == 64 {
            return unsafe { crc32_ieee_64(init, data.as_ptr()) };
        }
        if n == 256 {
            return unsafe { crc32_ieee_256(init, data.as_ptr()) };
        }
        if n < 16 {
            return mrv195::crc32_sw_update(init, data);
        }
        let mut p = data.as_ptr();
        let mut rem = n;
        let iv = _mm_cvtsi32_si128(init as i32);
        let k16 = _mm_set_epi64x(K_16B_HI, K_16B_LO);
        let mut acc = _mm_xor_si128(unsafe { _mm_loadu_si128(p as *const __m128i) }, iv);
        p = unsafe { p.add(16) };
        rem -= 16;
        while rem >= 16 {
            acc = unsafe { fold128(acc, k16, _mm_loadu_si128(p as *const __m128i)) };
            p = unsafe { p.add(16) };
            rem -= 16;
        }
        let crc = unsafe { reduce128_to_32(acc) };
        if rem > 0 {
            let tail = unsafe { std::slice::from_raw_parts(p, rem) };
            mrv195::crc32_sw_update(crc, tail)
        } else {
            crc
        }
    }
}

/// Fast IEEE CRC-32 update (`0xEDB88320`) matching `mrv195::crc32_sw_update` bit-for-bit.
/// Uses PCLMULQDQ SIMD on x86_64 (`saturn`) and ARM64 hardware CRC on aarch64.
#[inline(always)]
pub fn crc32_ieee_fast(init: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { x86_crc::crc32_ieee_generic(init, data) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        mrv195::crc32_update(init, data)
    }
}

#[inline(always)]
pub fn icrc_fast(crc_seed: u32, payload: &[u8]) -> u32 {
    !crc32_ieee_fast(crc_seed, payload)
}

// =============================================================================
// 4. Branchless `vec4` & `SG2` `STEORL` Encoding + `fc_mem` Credit Safety
// =============================================================================

/// Compute `(steor_data, steor_pa)` for `vec4` `df=1` (`1..=64` packets, 4 pkts/LMT line).
#[inline(always)]
pub fn vec4_steor_args(io_addr: u64, lmt_id_bank: u16, n: usize) -> (u64, u64) {
    debug_assert!((1..=64).contains(&n));
    let n_lines = (n + 3) >> 2;
    let last_chunk = ((n - 1) & 3) + 1;
    let last_dw_m1 = (last_chunk * 2 - 1) as u64;
    if n_lines == 1 {
        let pa = io_addr | (last_dw_m1 << 4);
        let data = lmt_id_bank as u64;
        (data, pa)
    } else {
        let pa = io_addr | (7u64 << 4);
        let mid_lines = n_lines - 2;
        let mid_mask = if mid_lines == 0 {
            0u64
        } else {
            ((1u64 << (3 * mid_lines)) - 1) << 19
        };
        let shift_last = 19 + 3 * mid_lines;
        let data = (lmt_id_bank as u64)
            | (((n_lines - 1) as u64) << 12)
            | mid_mask
            | (last_dw_m1 << shift_last);
        (data, pa)
    }
}

/// Compute `(steor_data, steor_pa)` for `SG2` `df=1` (`1..=32` packets, 2 pkts/LMT line,
/// `48 B` SQE -> `dw_m1 = 2` for 1 pkt, `dw_m1 = 5` for 2 pkts).
#[inline(always)]
pub fn sg2_steor_args(io_addr: u64, lmt_id_bank: u16, n: usize) -> (u64, u64) {
    debug_assert!((1..=32).contains(&n));
    let n_lines = (n + 1) >> 1;
    let last_dw_m1: u64 = if (n & 1) == 0 { 5 } else { 2 };
    if n_lines == 1 {
        let pa = io_addr | (last_dw_m1 << 4);
        let data = lmt_id_bank as u64;
        (data, pa)
    } else {
        let pa = io_addr | (5u64 << 4);
        let mid_lines = n_lines - 2;
        const ALL15_DW5: u64 = (5u64 * 0x0000_0492_4924_9249u64) << 19;
        let mid_mask = if mid_lines == 0 {
            0u64
        } else {
            (((1u64 << (3 * mid_lines)) - 1) << 19) & ALL15_DW5
        };
        let shift_last = 19 + 3 * mid_lines;
        let data = (lmt_id_bank as u64)
            | (((n_lines - 1) as u64) << 12)
            | mid_mask
            | (last_dw_m1 << shift_last);
        (data, pa)
    }
}

/// Conservative `fc_mem`-gated credit ceiling for zero-copy `NIX0 df=1` (`vec4` / `SG2`).
/// Guarantees the host (`sent <= credit + host_window`) can NEVER overwrite an in-flight
/// BAR4 slot still queued inside CN106 `NIX0` SQBs even under arbitrary backpressure.
#[inline(always)]
pub fn fc_safe_credit(
    tx_submitted: u64,
    used_sqbs: u64,
    sqes_per_sqb_log2: u16,
    ring_slots: u64,
    host_window: u64,
) -> u64 {
    let sqes_per_sqb = (1u64 << (sqes_per_sqb_log2.min(12))) - 1;
    let in_nix_upper = (used_sqbs.saturating_add(2))
        .saturating_mul(sqes_per_sqb)
        .saturating_mul(2)
        .saturating_add(64);
    let headroom = ring_slots.saturating_sub(host_window).saturating_sub(64);
    if in_nix_upper <= headroom {
        tx_submitted
    } else {
        tx_submitted.saturating_sub(in_nix_upper - headroom)
    }
}

// =============================================================================
// 5. CN106 ARM64 Zero-Copy BAR4 Scalar Poll, In-Place `NC strb` & `ZcLmtEmitter`
// =============================================================================

#[cfg(target_arch = "aarch64")]
pub mod cn106_zc {
    use std::arch::asm;

    use dpdk::Cn10kTxqInfo;
    use dpdk_sys as ffi;

    use super::{fc_safe_credit, sg2_steor_args, vec4_steor_args};
    use crate::cn106::{dsb_st_inline, steorl_inline};

    /// ARMv8 architectural address dependency: forces subsequent `ldrb` loads from the
    /// returned pointer to execute strictly AFTER `dep_word` (`w_tail`) completes, with ZERO `dmb`.
    #[inline(always)]
    pub unsafe fn addr_dep_ptr(base: *const u8, dep_word: u64) -> *const u8 {
        let out: *const u8;
        unsafe {
            asm!(
                "eor {tmp}, {d}, {d}",
                "add {out}, {b}, {tmp}",
                b = in(reg) base,
                d = in(reg) dep_word,
                tmp = out(reg) _,
                out = out(reg) out,
                options(nostack, preserves_flags),
            );
        }
        out
    }

    #[inline(always)]
    pub unsafe fn load_u64_nc(p: *const u8) -> u64 {
        let v: u64;
        unsafe {
            asm!("ldr {v}, [{p}]", p = in(reg) p, v = out(reg) v, options(nostack, preserves_flags));
        }
        v
    }

    #[inline(always)]
    pub unsafe fn load_4x_u64_stride(p0: *const u8, stride: usize) -> (u64, u64, u64, u64) {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        let p1 = unsafe { p0.add(stride) };
        let p2 = unsafe { p0.add(stride * 2) };
        let p3 = unsafe { p0.add(stride * 3) };
        unsafe {
            asm!(
                "ldr {r0}, [{p0}]",
                "ldr {r1}, [{p1}]",
                "ldr {r2}, [{p2}]",
                "ldr {r3}, [{p3}]",
                p0 = in(reg) p0, p1 = in(reg) p1, p2 = in(reg) p2, p3 = in(reg) p3,
                r0 = out(reg) r0, r1 = out(reg) r1, r2 = out(reg) r2, r3 = out(reg) r3,
                options(nostack, preserves_flags),
            );
        }
        (r0, r1, r2, r3)
    }

    /// Issue 8 independent scalar 8 B `MT_NORMAL_NC` loads at `p0 + k*stride` (`MLP = 8`,
    /// MRV-275 `tail60 u8` winning loop!).
    #[inline(always)]
    pub unsafe fn load_8x_u64_stride128(p0: *const u8) -> [u64; 8] {
        let (r0, r1, r2, r3, r4, r5, r6, r7): (u64, u64, u64, u64, u64, u64, u64, u64);
        unsafe {
            asm!(
                "ldr {r0}, [{p}, #0]",
                "ldr {r1}, [{p}, #128]",
                "ldr {r2}, [{p}, #256]",
                "ldr {r3}, [{p}, #384]",
                "ldr {r4}, [{p}, #512]",
                "ldr {r5}, [{p}, #640]",
                "ldr {r6}, [{p}, #768]",
                "ldr {r7}, [{p}, #896]",
                p = in(reg) p0,
                r0 = out(reg) r0, r1 = out(reg) r1, r2 = out(reg) r2, r3 = out(reg) r3,
                r4 = out(reg) r4, r5 = out(reg) r5, r6 = out(reg) r6, r7 = out(reg) r7,
                options(nostack, preserves_flags),
            );
        }
        [r0, r1, r2, r3, r4, r5, r6, r7]
    }

    #[inline(always)]
    pub unsafe fn load_toggle_bytes<const N: usize>(p: *const u8) -> [u8; N] {
        let mut out = [0u8; N];
        for i in 0..N {
            let b: u32;
            let addr = unsafe { p.add(i * 64 + 63) };
            unsafe {
                asm!("ldrb {b:w}, [{a}]", a = in(reg) addr, b = out(reg) b, options(nostack, preserves_flags));
            }
            out[i] = b as u8;
        }
        out
    }

    #[inline(always)]
    pub unsafe fn store_toggle_strb<const N: usize>(p: *mut u8, rb: [u8; N]) {
        for i in 0..N {
            let addr = unsafe { p.add(i * 64 + 63) };
            let v = rb[i] as u32;
            unsafe {
                asm!("strb {v:w}, [{a}]", a = in(reg) addr, v = in(reg) v, options(nostack, preserves_flags));
            }
        }
    }

    /// Write 1 `vec4` `df=1` SQE (`32 B`, 4 pkts/LMT line) directly into hardware LMT line.
    #[inline(always)]
    pub unsafe fn store_vec4_desc(
        lmt_base: usize,
        lmt_id_bank: u16,
        idx: usize,
        send_hdr_sq_mask: u64,
        frame_iova: u64,
        frame_len: u16,
    ) {
        let line = (lmt_id_bank as usize) + (idx >> 2);
        let off = (idx & 3) << 5;
        let dst = (lmt_base + (line << 7) + off) as *mut u8;
        let hdr_w0 = send_hdr_sq_mask | (1u64 << 40) | (1u64 << 19) | (frame_len as u64);
        let sg_w0 = (4u64 << 60) | (1u64 << 48) | (frame_len as u64);
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "stp {sg}, {iova}, [{dst}, #16]",
                dst = in(reg) dst,
                hdr = in(reg) hdr_w0,
                sg = in(reg) sg_w0,
                iova = in(reg) frame_iova,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Write 1 `SG2` `df=1` SQE (`48 B`, 2 pkts/LMT line: `seg0 = hdr_iova`, `seg1 = pay_iova`)
    /// directly into hardware LMT line using 3 single-cycle `stp` stores.
    #[inline(always)]
    pub unsafe fn store_sg2_desc(
        lmt_base: usize,
        lmt_id_bank: u16,
        idx: usize,
        send_hdr_sq_mask: u64,
        hdr_iova: u64,
        hdr_len: u16,
        pay_iova: u64,
        pay_len: u16,
    ) {
        let line = (lmt_id_bank as usize) + (idx >> 1);
        let off = (idx & 1) * 48;
        let dst = (lmt_base + (line << 7) + off) as *mut u8;
        let total = (hdr_len as u64) + (pay_len as u64);
        let hdr_w0 = send_hdr_sq_mask | (2u64 << 40) | (1u64 << 19) | total;
        let sg_w0 = (4u64 << 60) | (2u64 << 48) | (hdr_len as u64) | ((pay_len as u64) << 16);
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "stp {sg}, {hiova}, [{dst}, #16]",
                "stp {piova}, xzr, [{dst}, #32]",
                dst = in(reg) dst,
                hdr = in(reg) hdr_w0,
                sg = in(reg) sg_w0,
                hiova = in(reg) hdr_iova,
                piova = in(reg) pay_iova,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Double-buffered zero-copy hardware LMT emitter (`Bank A 0..15 / Bank B 16..31`)
    /// supporting `SG2 df=1` (`B <= 32`) and `vec4 df=1` (`B <= 64`) with `fc_mem` credit gating.
    pub struct ZcLmtEmitter {
        txq_info: Cn10kTxqInfo,
        send_hdr_sq_mask: u64,
        lmt_base: usize,
        io_addr: u64,
        lmt_id: u16,
        dyn_max: usize,
        is_vec4: bool,
        needs_pre_dsb: bool,
        fc_local: i64,
        bank_off: u16,
        prev_bank_inflight: bool,
        n: usize,
        pub fc_gate_stalls: u64,
    }

    impl ZcLmtEmitter {
        pub fn new(
            txq_info: Cn10kTxqInfo,
            lcore_id: u32,
            dyn_max: usize,
            is_vec4: bool,
            needs_pre_dsb: bool,
        ) -> Self {
            let cap = if is_vec4 { 64 } else { 32 };
            Self {
                send_hdr_sq_mask: txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64,
                lmt_base: txq_info.lmt_base as usize,
                io_addr: txq_info.io_addr,
                lmt_id: (lcore_id as u16) << 5,
                txq_info,
                dyn_max: dyn_max.clamp(1, cap),
                is_vec4,
                needs_pre_dsb,
                fc_local: 0,
                bank_off: 0,
                prev_bank_inflight: false,
                n: 0,
                fc_gate_stalls: 0,
            }
        }

        #[inline(always)]
        pub fn set_needs_pre_dsb(&mut self, v: bool) {
            self.needs_pre_dsb = v;
        }

        #[inline(always)]
        pub fn pending(&self) -> usize {
            self.n
        }

        #[inline(always)]
        pub fn is_full(&self) -> bool {
            self.n >= self.dyn_max
        }

        #[inline(always)]
        pub fn max_batch(&self) -> usize {
            self.dyn_max
        }

        #[inline(always)]
        pub fn push_vec4(&mut self, frame_iova: u64, frame_len: u16) {
            let idx = self.n;
            unsafe {
                store_vec4_desc(
                    self.lmt_base,
                    self.lmt_id + self.bank_off,
                    idx,
                    self.send_hdr_sq_mask,
                    frame_iova,
                    frame_len,
                );
            }
            self.n = idx + 1;
        }

        #[inline(always)]
        pub fn push_sg2(&mut self, hdr_iova: u64, hdr_len: u16, pay_iova: u64, pay_len: u16) {
            let idx = self.n;
            unsafe {
                store_sg2_desc(
                    self.lmt_base,
                    self.lmt_id + self.bank_off,
                    idx,
                    self.send_hdr_sq_mask,
                    hdr_iova,
                    hdr_len,
                    pay_iova,
                    pay_len,
                );
            }
            self.n = idx + 1;
        }

        #[inline(always)]
        fn ensure_fc(&mut self, need: usize) -> bool {
            if self.fc_local < need as i64 {
                let mut spins = 0u32;
                loop {
                    let raw = unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&self.txq_info) };
                    self.fc_local = raw - 128;
                    if self.fc_local >= need as i64 {
                        break;
                    }
                    spins += 1;
                    if spins > 400_000 {
                        return false;
                    }
                }
            }
            self.fc_local -= need as i64;
            true
        }

        /// Query live `*txq->fc_mem` (`used_sqbs`) and compute wrap-safe credit ceiling.
        #[inline(always)]
        pub fn safe_credit(&mut self, tx_submitted: u64, ring_slots: u64, host_window: u64) -> u64 {
            let used = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
            let safe = fc_safe_credit(
                tx_submitted,
                used,
                self.txq_info.sqes_per_sqb_log2,
                ring_slots,
                host_window,
            );
            if safe < tx_submitted {
                self.fc_gate_stalls += 1;
            }
            safe
        }

        /// Wait on `fc_mem` until `NIX0` SQB depth cannot wrap `ring_slots` under `host_window`.
        #[inline(always)]
        pub fn wait_fc_ring_safe(&mut self, ring_slots: u64, host_window: u64) {
            let max_pkts_per_sqb: u64 = if self.is_vec4 { 16 } else { 11 };
            let headroom = ring_slots.saturating_sub(host_window).saturating_sub(64);
            let mut spins = 0u32;
            loop {
                let used = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
                let in_nix_upper = (used.saturating_add(2))
                    .saturating_mul(max_pkts_per_sqb)
                    .saturating_add(64);
                if in_nix_upper <= headroom || spins > 100_000 {
                    break;
                }
                self.fc_gate_stalls += 1;
                spins += 1;
                std::hint::spin_loop();
            }
        }

        /// Fire the active LMT bank (`1..=32` SG2 or `1..=64` vec4) via a single `STEORL`.
        #[inline(always)]
        pub fn flush(&mut self) -> (u64, u64, u64) {
            let n = self.n;
            if n == 0 {
                return (0, 0, 0);
            }
            self.n = 0;
            if !self.ensure_fc(n) {
                return (0, 0, n as u64);
            }
            let lmt_bank = self.lmt_id + self.bank_off;
            if self.needs_pre_dsb || self.prev_bank_inflight {
                unsafe { dsb_st_inline() };
            }
            let (data, pa) = if self.is_vec4 {
                vec4_steor_args(self.io_addr, lmt_bank, n)
            } else {
                sg2_steor_args(self.io_addr, lmt_bank, n)
            };
            unsafe { steorl_inline(data, pa) };
            self.prev_bank_inflight = true;
            self.bank_off ^= 16;
            (n as u64, 1, 0)
        }

        #[inline(always)]
        pub fn fence_inflight(&mut self) {
            if self.prev_bank_inflight {
                unsafe { dsb_st_inline() };
                self.prev_bank_inflight = false;
            }
        }
    }

    /// Rate-adaptive empty-poll backoff (MRV-274 / MRV-276):
    /// - At low rate (`W=1`, inter-hit gap > `active_window_ticks`, e.g. 2 µs): 0 ns backoff -> ZERO W=1 tax!
    /// - At high rate (`split_4_8` / `split_8_8`, inter-hit gap < 2 µs) with `empty_streak >= 2`:
    ///   yields for `backoff_ticks` (~500 ns), slashing TAD NC empty-read floods 26-30x!
    pub struct AdaptiveBackoff {
        backoff_ticks: u64,
        active_window_ticks: u64,
        adaptive: bool,
        last_hit_tsc: u64,
        empty_streak: u32,
    }

    impl AdaptiveBackoff {
        pub fn new(backoff_ns: u64, adaptive: bool, tsc_hz: f64) -> Self {
            let backoff_ticks = ((backoff_ns as f64) * 1e-9 * tsc_hz) as u64;
            let active_window_ticks = (2_000.0 * 1e-9 * tsc_hz) as u64; // 2 µs window
            Self {
                backoff_ticks,
                active_window_ticks,
                adaptive,
                last_hit_tsc: 0,
                empty_streak: 0,
            }
        }

        #[inline(always)]
        pub fn on_hit(&mut self, now_tsc: u64) {
            self.last_hit_tsc = now_tsc;
            self.empty_streak = 0;
        }

        #[inline(always)]
        pub fn on_empty(&mut self, now_tsc: u64) {
            if self.backoff_ticks == 0 {
                return;
            }
            self.empty_streak = self.empty_streak.saturating_add(1);
            if self.adaptive {
                if self.empty_streak < 2 {
                    return;
                }
                if now_tsc.wrapping_sub(self.last_hit_tsc) >= self.active_window_ticks {
                    return;
                }
            }
            let target = now_tsc.wrapping_add(self.backoff_ticks);
            while dpdk::rdtsc() < target {
                unsafe { asm!("yield", options(nomem, nostack)) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_sync_roundtrip_and_corruption_detect() {
        let cmac = [0x40, 0x60, 0x5a, 0x02, 0xed, 0x68];
        let cip = [10, 10, 100, 2];
        let dmac = [0x0c, 0x42, 0xa1, 0x53, 0x96, 0x4b];
        let dip = [10, 10, 100, 1];
        let qpn = 0x0012_3456;
        let mut w = pack_peer_sync(7, cmac, cip, dmac, dip, qpn);
        let got = unpack_peer_sync(&w).expect("valid peer sync");
        assert_eq!(got.peer_gen, 7);
        assert_eq!(got.card_mac, cmac);
        assert_eq!(got.card_ip, cip);
        assert_eq!(got.cli_mac, dmac);
        assert_eq!(got.cli_ip, dip);
        assert_eq!(got.cli_qpn, qpn);
        w[2] ^= 1;
        assert!(unpack_peer_sync(&w).is_none());
    }

    #[test]
    fn zc_tail_pack_unpack_exact() {
        for tid in 0u8..16 {
            let seq = (((tid as u64) << 34) | 0x1_2345_6789u64) & SEQ38_MASK;
            let w = pack_zc_tail(SIGN_BIT, 0x15, tid, 322, 6, seq, FLAG_NEEDS_STRB | FLAG_IS_VEC4);
            assert_eq!(w & SIGN_BIT, SIGN_BIT);
            let t = unpack_zc_tail(w);
            assert_eq!(t.saved_msbs, 0x15);
            assert_eq!(t.tid, tid);
            assert_eq!(t.tx_len, 322);
            assert_eq!(t.n_lines, 6);
            assert_eq!(t.rpc_seq, seq);
            assert_eq!(((t.rpc_seq >> 34) & 0xf) as u8, tid);
            assert_eq!(t.flags, FLAG_NEEDS_STRB | FLAG_IS_VEC4);
        }
    }

    #[test]
    fn toggle_apply_and_restore_all_polarities() {
        for phase in [SIGN_BIT, 0u64] {
            for mask in 0u8..32u8 {
                let mut lines = [Aligned64::default(); 5];
                for i in 0..5 {
                    lines[i].0[63] = (((mask >> i) & 1) << 7) | (0x20 + i as u8);
                }
                let orig: [u8; 5] = core::array::from_fn(|i| lines[i].0[63]);
                let saved = apply_line_toggles::<5>(&mut lines, phase);
                assert_eq!(saved, mask);
                let raw: [u8; 5] = core::array::from_fn(|i| lines[i].0[63]);
                let restored = check_and_restore_toggles::<5>(raw, saved, phase).expect("ready");
                assert_eq!(restored, orig);
                // Wrong phase must fail
                assert!(check_and_restore_toggles::<5>(raw, saved, phase ^ SIGN_BIT).is_none());
            }
        }
    }

    #[test]
    fn crc32_ieee_fast_matches_sw_all_lengths() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next_u8 = || -> u8 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u8
        };
        for len in [0usize, 1, 7, 15, 16, 31, 32, 44, 48, 63, 64, 65, 128, 192, 255, 256, 260, 322] {
            for _ in 0..8 {
                let init = u32::from_le_bytes([next_u8(), next_u8(), next_u8(), next_u8()]);
                let buf: Vec<u8> = (0..len).map(|_| next_u8()).collect();
                let sw = mrv195::crc32_sw_update(init, &buf);
                let fast = crc32_ieee_fast(init, &buf);
                assert_eq!(fast, sw, "mismatch at len={len}, init={init:#x}");
            }
        }
    }

    #[test]
    fn sg2_and_vec4_steor_args_match_reference_loops() {
        let io_addr = 0x0000_abcd_1234_0000u64;
        let lmt_id = 0x160u16;
        // Reference loop for SG2 (identical to dpdk_sys_cn10k_prep_sg2_df1)
        for n in 1..=32usize {
            let mut lnum = 0usize;
            let mut idx = 0usize;
            let mut data = lmt_id as u64;
            let mut pa = io_addr;
            while idx < n {
                let chunk = if n - idx >= 2 { 2 } else { 1 };
                let dw_m1 = if chunk == 2 { 5u64 } else { 2u64 };
                if lnum == 0 {
                    pa = io_addr | (dw_m1 << 4);
                } else {
                    data |= dw_m1 << (19 + 3 * (lnum - 1));
                }
                idx += chunk;
                lnum += 1;
            }
            data |= ((lnum - 1) as u64) << 12;
            assert_eq!(sg2_steor_args(io_addr, lmt_id, n), (data, pa), "sg2 n={n}");
        }
        // Reference loop for Vec4 (identical to dpdk_sys_cn10k_prep_vec4_df1)
        for n in 1..=64usize {
            let mut lnum = 0usize;
            let mut idx = 0usize;
            let mut data = lmt_id as u64;
            let mut pa = io_addr;
            while idx < n {
                let chunk = if n - idx >= 4 { 4 } else { n - idx };
                let dw_m1 = (chunk * 2 - 1) as u64;
                if lnum == 0 {
                    pa = io_addr | (dw_m1 << 4);
                } else {
                    data |= dw_m1 << (19 + 3 * (lnum - 1));
                }
                idx += chunk;
                lnum += 1;
            }
            data |= ((lnum - 1) as u64) << 12;
            assert_eq!(vec4_steor_args(io_addr, lmt_id, n), (data, pa), "vec4 n={n}");
        }
    }

    #[test]
    fn fc_safe_credit_never_wraps_ring() {
        assert_eq!(fc_safe_credit(1000, 0, 5, 4096, 512), 1000);
        // Heavy backpressure: 100 SQBs * 31 SQEs * 2 + 64 = 6264 > headroom (4096-512-64 = 3520)
        let safe = fc_safe_credit(10000, 100, 5, 4096, 512);
        assert!(safe < 10000);
        assert_eq!(safe, 10000 - (6388 - 3520));
    }
}
