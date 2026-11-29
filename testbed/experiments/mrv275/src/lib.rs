//! Shared wire formats, 64 B `len=60` tail-stash & 4-beat toggle codecs,
//! 256 B `len=252` 4-line toggle codec, branchless `vec4` `STEORL` encoder,
//! and `fc_mem`-gated credit safety math for MRV-275.
//!
//! Three wire-verified BAR4 ring protocols share the exact same host `MOVDIR64B`
//! zero-SFENCE BAR4 slot-15 transport and `PEM0 WC` reply/credit return:
//!
//! 1. **`tail60`** (`64 B` wire / `60 B` L2, `CELL_STRIDE = 128 B`, `RING_SLOTS = 4096`):
//!    - Bytes `0..60` are 100% CLEAN Ethernet(14)+IPv4(20)+UDP(8)+18 B payload (`tag, seq, flow_id`).
//!    - Bytes `60..64` (stripped on wire by `len = 60` + hardware 4 B Ethernet FCS!) stash
//!      `w7[63] = phase_bit` and `w7[62:32] = ctrl31 = (tag ^ seq) & 0x7FFF_FFFF`.
//!    - Card reads ONLY the single `8 B` scalar control word `w7` (`+56`) — ZERO SIMD `q` regs,
//!      ZERO full-64 B read, ZERO `NC strb` writeback — and emits `vec4` `df=1` `len=60`!
//!
//! 2. **`toggle64`** (`64 B` wire / `60 B` L2, `CELL_STRIDE = 128 B`, `RING_SLOTS = 4096`):
//!    - Same MRV-272 4-beat 1-bit `phase` ordering toggle (`w1[63], w3[63], w5[63], w7[63]`) with
//!      stolen original MSBs saved in `w7[62:60]` plus `ctrl28 = (tag ^ seq) & 0x0FFF_FFFF` in
//!      the stripped trailer `w7[59:32]`.
//!    - Directly compares register-strip `LMT-IMM` (`K=1, 16`) vs BAR4 in-place `3 x MT_NORMAL_NC strb`
//!      (`+15, +31, +47`) + single batch-tail `dsb st` + `vec4` `df=1` `len=60` (`B=1, 16, 64`).
//!
//! 3. **`toggle256`** (`256 B` wire / `252 B` L2, `CELL_STRIDE = 256 B`, `RING_SLOTS = 2048`):
//!    - `4 x 64 B` cache lines (`4 x MOVDIR64B`): bytes `0..252` carry Eth(14)+IPv4(20)+UDP(8)+210 B
//!      deterministic payload (`tag, seq, flow_id, deterministic words`); bytes `252..256` are the
//!      4 B stripped trailer (`len = 252`).
//!    - Each of the 4 cache lines carries 1-bit `phase` at its last byte's MSB (`+63, +127, +191, +255`);
//!      original MSBs `(b191[7], b127[7], b63[7])` are saved in `w31[62:60]`, and `ctrl28` in `w31[59:32]`.
//!    - Directly compares 4 scalar NC control reads + `3 x NC strb` (`+63, +127, +191`) + batch-tail
//!      `dsb st` + `vec4` (`len=252`) vs `LMT-Hybrid` (42 B inline hdr + 210 B `SG1 df=1`) vs
//!      `l1copy-vec4` (full 256 B NC read + copy to core-local L1 ring + `vec4`).

pub const SLOT_BYTES: usize = 4 << 20;
pub const CELL_STRIDE_64: usize = 128;
pub const RING_SLOTS_64: usize = 4096;
pub const RING_MASK_64: usize = RING_SLOTS_64 - 1;
pub const RING_BYTES_64: usize = RING_SLOTS_64 * CELL_STRIDE_64; // 512 KiB/ring

pub const CELL_STRIDE_256: usize = 256;
pub const RING_SLOTS_256: usize = 2048;
pub const RING_MASK_256: usize = RING_SLOTS_256 - 1;
pub const RING_BYTES_256: usize = RING_SLOTS_256 * CELL_STRIDE_256; // 512 KiB/ring

pub const RING_BYTES_PER_CORE: usize = 512 << 10; // 4 rings = 2 MiB <= 4 MiB BAR4 slot 15
pub const MAX_CARD_CORES: usize = 4;
pub const MAX_FLOWS: usize = 64;

/// Host DPDK memzone layout (`16 MiB`):
///   `[0 .. 8 MiB)`  : Closed-loop reply rings (written by card via PEM0 WC outbound regions 248..255)
///   `[8 MiB .. )`   : Oneway credit lines (`8 x 128 B`)
pub const HOST_MZ_BYTES: usize = 16 << 20;
pub const REPLY_RING_SLOTS: usize = 4096;
pub const REPLY_SLOT_STRIDE: usize = 64;
pub const CREDIT_LINE_OFFSET: usize = 8 << 20;

pub const SIGN_BIT: u64 = 1u64 << 63;
pub const CTRL31_MASK: u64 = 0x7FFF_FFFF;
pub const CTRL28_MASK: u64 = 0x0FFF_FFFF;

/// Unmatched locally-administered destination MAC used during line-rate benchmarks
/// (so `mercury` PHY counts 100% of wire frames cleanly with 0 PAUSE).
pub const UNMATCHED_DST_MAC: [u8; 6] = [0x02, 0x15, 0x50, 0x00, 0x00, 0x01];
/// Real `mercury ens6f1np1` MAC used for Stage 0 wire capture byte-exact verification.
pub const MERCURY_DST_MAC: [u8; 6] = [0x0c, 0x42, 0xa1, 0x53, 0x96, 0x4b];
/// CN106 `eth0` (`0002:02:00.0`) source MAC.
pub const CN106_SRC_MAC: [u8; 6] = [0x40, 0x60, 0x5a, 0x02, 0xed, 0x68];

/// Wire protocol selector shared between host and card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireProto {
    /// 64 B BAR4 slot (`len=60` L2): clean bytes `0..60`, 4 B FCS tail-stash in `w7[63:32]`.
    Tail60,
    /// 64 B BAR4 slot (`len=60` L2): 4-beat 1-bit ordering toggle (`+15,+31,+47,+63`) + `ctrl28`.
    Toggle64,
    /// 256 B BAR4 slot (`len=252` L2): 4-line 1-bit ordering toggle (`+63,+127,+191,+255`) + `ctrl28`.
    Toggle256,
}

impl WireProto {
    #[inline(always)]
    pub const fn msg_bytes(self) -> u16 {
        match self {
            Self::Tail60 | Self::Toggle64 => 64,
            Self::Toggle256 => 256,
        }
    }

    #[inline(always)]
    pub const fn l2_len(self) -> u16 {
        self.msg_bytes() - 4
    }

    #[inline(always)]
    pub const fn cell_stride(self) -> usize {
        match self {
            Self::Tail60 | Self::Toggle64 => CELL_STRIDE_64,
            Self::Toggle256 => CELL_STRIDE_256,
        }
    }

    #[inline(always)]
    pub const fn ring_slots(self) -> usize {
        match self {
            Self::Tail60 | Self::Toggle64 => RING_SLOTS_64,
            Self::Toggle256 => RING_SLOTS_256,
        }
    }
}

/// 64 B Reply cell written by card -> host via PEM0 WC outbound region.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReplyCell {
    pub seq: u64,
    pub flow_id: u64,
    pub flow_seq: u64,
    pub commit_idx: u64,
    pub tag: u64,
    pub dyn_k: u64,
    pub aux: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ReplyCell>() == 64);

/// 64 B Oneway credit line written by card -> host via PEM0 WC.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct CreditCell {
    pub val: u64,
    pub aux: u64,
    pub pad: [u64; 5],
    pub tail_val: u64,
}
const _: () = assert!(std::mem::size_of::<CreditCell>() == 64);

/// Deterministic pseudorandom 64-bit payload tag (every bit incl. bit 47 flips ~50/50).
#[inline(always)]
pub fn payload_tag(seq: u64, flow_id: u16, msg_bytes: u16) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ ((flow_id as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ ((msg_bytes as u64) << 48)
        ^ 0x517c_c1b7_2722_0a95;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Deterministic 64-bit payload word `k` (`k = 0..24`) for 256 B wire frames.
/// Guaranteed ~50/50 bit-63 polarity on bytes `+63, +127, +191` so Stage 0 tests every restore bit.
#[inline(always)]
pub fn payload_word256(tag: u64, k: usize) -> u64 {
    let mut x = tag.wrapping_add(((k as u64) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^ (x >> 33)
}

/// 31-bit control signature stashed in `tail60` `w7[62:32]`.
#[inline(always)]
pub fn ctrl31_for(seq: u64, tag: u64) -> u64 {
    (tag ^ seq) & CTRL31_MASK
}

/// 28-bit control signature stashed in `toggle64` `w7[59:32]` and `toggle256` `w31[59:32]`.
#[inline(always)]
pub fn ctrl28_for(seq: u64, tag: u64) -> u64 {
    (tag ^ seq) & CTRL28_MASK
}

/// Phase toggle bit (`SIGN_BIT` on even ring wraps `0, 2, ...`, `0` on odd wraps `1, 3, ...`)
/// for 1-based ring sequence `ring_seq >= 1` on a `ring_slots`-slot ring.
#[inline(always)]
pub fn phase_bit_for_seq_slots(ring_seq: u64, ring_slots: usize) -> u64 {
    let wrap = (ring_seq - 1) / (ring_slots as u64);
    if (wrap & 1) == 0 { SIGN_BIT } else { 0 }
}

/// Phase toggle bit for 64 B rings (`RING_SLOTS_64 = 4096`).
#[inline(always)]
pub fn phase_bit_64(ring_seq: u64) -> u64 {
    phase_bit_for_seq_slots(ring_seq, RING_SLOTS_64)
}

/// Phase toggle bit for 256 B rings (`RING_SLOTS_256 = 2048`).
#[inline(always)]
pub fn phase_bit_256(ring_seq: u64) -> u64 {
    phase_bit_for_seq_slots(ring_seq, RING_SLOTS_256)
}

/// Fill a valid 42 B Ethernet(14) + IPv4(20) + UDP(8) header for an L2 frame of `l2_len` bytes
/// (`60` for `64 B` wire, `252` for `256 B` wire).
pub fn fill_eth_ipv4_udp_hdr(hdr: &mut [u8; 42], dst_mac: [u8; 6], l2_len: u16) {
    assert!(l2_len >= 60, "l2_len must be >= 60");
    hdr.fill(0);
    hdr[0..6].copy_from_slice(&dst_mac);
    hdr[6..12].copy_from_slice(&CN106_SRC_MAC);
    hdr[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    // IPv4 header (20 B) at bytes 14..34
    let ip_tot: u16 = l2_len - 14;
    hdr[14] = 0x45;
    hdr[15] = 0x00;
    hdr[16..18].copy_from_slice(&ip_tot.to_be_bytes());
    hdr[18..20].copy_from_slice(&0x1234u16.to_be_bytes());
    hdr[20..22].copy_from_slice(&0x4000u16.to_be_bytes()); // DF
    hdr[22] = 64; // TTL
    hdr[23] = 17; // UDP
    hdr[24..26].copy_from_slice(&0u16.to_be_bytes());
    hdr[26..30].copy_from_slice(&[10, 10, 100, 2]); // CN106 eth0
    hdr[30..34].copy_from_slice(&[10, 10, 100, 1]); // mercury ens6f1np1
    let mut sum: u32 = 0;
    for i in (14..34).step_by(2) {
        sum += u16::from_be_bytes([hdr[i], hdr[i + 1]]) as u32;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let csum = !(sum as u16);
    hdr[24..26].copy_from_slice(&csum.to_be_bytes());
    // UDP header (8 B) at bytes 34..42
    let udp_len: u16 = l2_len - 34;
    hdr[34..36].copy_from_slice(&12345u16.to_be_bytes());
    hdr[36..38].copy_from_slice(&54321u16.to_be_bytes());
    hdr[38..40].copy_from_slice(&udp_len.to_be_bytes());
    hdr[40..42].copy_from_slice(&0u16.to_be_bytes()); // checksum = 0 (valid IPv4 UDP)
}

/// Prebuild the 6 `u64` base header words (`bytes 0..48`, bytes `42..48` zeroed) for `l2_len`.
pub fn build_base_hdr_words(dst_mac: [u8; 6], l2_len: u16) -> [u64; 6] {
    let mut raw = [0u8; 48];
    let mut hdr42 = [0u8; 42];
    fill_eth_ipv4_udp_hdr(&mut hdr42, dst_mac, l2_len);
    raw[0..42].copy_from_slice(&hdr42);
    let mut w = [0u64; 6];
    for i in 0..6 {
        w[i] = u64::from_le_bytes(raw[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    w
}

/// Prebuild the 6-word (`48 B`) apad=6 header `[6 zero bytes | 42 B Eth/IPv4/UDP]`
/// for `LMT-Hybrid` (`dpdk_sys_cn10k_lmt_write_hybrid_imm_sg1`).
pub fn build_hdr48_apad6(dst_mac: [u8; 6], l2_len: u16) -> [u64; 6] {
    let mut raw = [0u8; 48];
    let mut hdr42 = [0u8; 42];
    fill_eth_ipv4_udp_hdr(&mut hdr42, dst_mac, l2_len);
    raw[6..48].copy_from_slice(&hdr42);
    let mut out = [0u64; 6];
    for i in 0..6 {
        out[i] = u64::from_le_bytes(raw[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    out
}

// =============================================================================
// 1. 64 B `tail60` Zero-Writeback (4 B FCS tail-stash, scalar 8 B control read)
// =============================================================================

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Cell64(pub [u64; 8]);

/// Encode a clean 60 B L2 frame into a 64 B BAR4 cell with ZERO stolen payload/header bits!
/// Only the 4 B stripped tail (`w7[63:32]`, replaced on wire by Ethernet FCS) carries
/// `phase_bit` (`w7[63]`) and `ctrl31` (`w7[62:32]`).
#[inline(always)]
pub fn encode_tail60_cell(
    base_hdr60: &[u64; 6],
    seq: u64,
    flow_id: u16,
    phase_bit: u64,
) -> Cell64 {
    let tag = payload_tag(seq, flow_id, 64);
    let w0 = base_hdr60[0];
    let w1 = base_hdr60[1];
    let w2 = base_hdr60[2];
    let w3 = base_hdr60[3];
    let w4 = base_hdr60[4];
    let w5 = (base_hdr60[5] & 0xFFFF) | (tag << 16);
    let w6 = (tag >> 48) | (seq << 16);
    let ctrl31 = ctrl31_for(seq, tag);
    let w7 = (seq >> 48) | ((flow_id as u64) << 16) | (ctrl31 << 32) | phase_bit;
    Cell64([w0, w1, w2, w3, w4, w5, w6, w7])
}

/// Scalar 8 B control-word status for `tail60`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tail60Status {
    Empty,
    Ready { flow_id: u16, tag: u64, corrupt: bool },
}

/// Verify a `tail60` slot using ONLY the single `8 B` scalar control word `w7` (`+56`).
#[inline(always)]
pub fn check_tail60_w7(w7: u64, expected_seq: u64, expected_phase_bit: u64) -> Tail60Status {
    if ((w7 ^ expected_phase_bit) & SIGN_BIT) != 0 {
        return Tail60Status::Empty;
    }
    let seq_hi = w7 & 0xFFFF;
    let flow_id = ((w7 >> 16) & 0xFFFF) as u16;
    let ctrl = (w7 >> 32) & CTRL31_MASK;
    let exp_tag = payload_tag(expected_seq, flow_id, 64);
    let corrupt = (seq_hi != (expected_seq >> 48)) || (ctrl != ctrl31_for(expected_seq, exp_tag));
    Tail60Status::Ready {
        flow_id,
        tag: exp_tag,
        corrupt,
    }
}

// =============================================================================
// 2. 64 B `toggle64` (4-beat 1-bit ordering toggle + `ctrl28`)
// =============================================================================

/// Encode a clean 60 B L2 frame into a 64 B BAR4 cell with the 4-beat 1-bit `phase_bit`
/// ordering toggle stamped on `w1[63], w3[63], w5[63], w7[63]`, the 3 stolen original MSBs
/// saved in `w7[62:60]`, and `ctrl28` saved in `w7[59:32]` (bytes `60..64` stripped on TX).
#[inline(always)]
pub fn encode_toggle64_cell(
    base_hdr60: &[u64; 6],
    seq: u64,
    flow_id: u16,
    phase_bit: u64,
) -> Cell64 {
    let tag = payload_tag(seq, flow_id, 64);
    let w0 = base_hdr60[0];
    let orig_w1 = base_hdr60[1];
    let w2 = base_hdr60[2];
    let orig_w3 = base_hdr60[3];
    let w4 = base_hdr60[4];
    let orig_w5 = (base_hdr60[5] & 0xFFFF) | (tag << 16);
    let w6 = (tag >> 48) | (seq << 16);
    let ctrl28 = ctrl28_for(seq, tag);
    let base_w7 = (seq >> 48) | ((flow_id as u64) << 16) | (ctrl28 << 32);
    let saved = ((orig_w1 >> 63) << 60) | ((orig_w3 >> 63) << 61) | ((orig_w5 >> 63) << 62);
    let w1 = (orig_w1 & !SIGN_BIT) | phase_bit;
    let w3 = (orig_w3 & !SIGN_BIT) | phase_bit;
    let w5 = (orig_w5 & !SIGN_BIT) | phase_bit;
    let w7 = base_w7 | saved | phase_bit;
    Cell64([w0, w1, w2, w3, w4, w5, w6, w7])
}

/// Decode status returned by 4-beat / 4-line 1-bit toggle checkers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleStatus {
    Empty,
    PartialTear,
    Ready {
        clean_words: [u64; 8],
        seq: u64,
        tag: u64,
        flow_id: u16,
    },
}

/// Full 64 B register decode & strip for `toggle64` (used by `LMT-IMM`).
#[inline(always)]
pub fn decode_toggle64_full(w: [u64; 8], expected_phase_bit: u64) -> ToggleStatus {
    let d1 = (w[1] ^ expected_phase_bit) & SIGN_BIT;
    let d3 = (w[3] ^ expected_phase_bit) & SIGN_BIT;
    let d5 = (w[5] ^ expected_phase_bit) & SIGN_BIT;
    let d7 = (w[7] ^ expected_phase_bit) & SIGN_BIT;
    let any = d1 | d3 | d5 | d7;
    if any != 0 {
        if (d1 & d3 & d5 & d7) != 0 {
            return ToggleStatus::Empty;
        }
        return ToggleStatus::PartialTear;
    }
    let r1 = (w[1] & !SIGN_BIT) | ((w[7] << 3) & SIGN_BIT);
    let r3 = (w[3] & !SIGN_BIT) | ((w[7] << 2) & SIGN_BIT);
    let r5 = (w[5] & !SIGN_BIT) | ((w[7] << 1) & SIGN_BIT);
    let r7 = w[7] & 0x0000_0000_FFFF_FFFF;
    let tag = (r5 >> 16) | ((w[6] & 0xFFFF) << 48);
    let seq = (w[6] >> 16) | ((r7 & 0xFFFF) << 48);
    let flow_id = ((r7 >> 16) & 0xFFFF) as u16;
    ToggleStatus::Ready {
        clean_words: [w[0], r1, w[2], r3, w[4], r5, w[6], r7],
        seq,
        tag,
        flow_id,
    }
}

/// Scalar 3-byte + 1-word (`b_a, b_b, b_c, w_tail`) status for BOTH `toggle64`
/// (`+15, +31, +47, +56`) and `toggle256` (`+63, +127, +191, +248`)!
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarToggleStatus {
    Empty,
    PartialTear,
    Ready {
        rb_a: u8,
        rb_b: u8,
        rb_c: u8,
        flow_id: u16,
        tag: u64,
        corrupt: bool,
    },
}

/// Check 4 beat/line toggle bits from scalar `(b_a, b_b, b_c, w_tail)` and compute the
/// 3 restored bytes `(rb_a, rb_b, rb_c)` ready for `3 x MT_NORMAL_NC strb`!
#[inline(always)]
pub fn check_scalar_toggle_4(
    b_a: u8,
    b_b: u8,
    b_c: u8,
    w_tail: u64,
    expected_seq: u64,
    expected_phase_bit: u64,
    msg_bytes: u16,
) -> ScalarToggleStatus {
    let exp_b7 = (expected_phase_bit >> 56) as u8; // 0x80 or 0x00
    let da = (b_a ^ exp_b7) & 0x80;
    let db = (b_b ^ exp_b7) & 0x80;
    let dc = (b_c ^ exp_b7) & 0x80;
    let dt = ((w_tail ^ expected_phase_bit) >> 56) as u8 & 0x80;
    let any = da | db | dc | dt;
    if any != 0 {
        if (da & db & dc & dt) != 0 {
            return ScalarToggleStatus::Empty;
        }
        return ScalarToggleStatus::PartialTear;
    }
    let rb_a = (b_a & 0x7F) | (((w_tail >> 53) as u8) & 0x80); // bit 60 -> bit 7
    let rb_b = (b_b & 0x7F) | (((w_tail >> 54) as u8) & 0x80); // bit 61 -> bit 7
    let rb_c = (b_c & 0x7F) | (((w_tail >> 55) as u8) & 0x80); // bit 62 -> bit 7
    let seq_hi = w_tail & 0xFFFF;
    let flow_id = ((w_tail >> 16) & 0xFFFF) as u16;
    let ctrl = (w_tail >> 32) & CTRL28_MASK;
    let exp_tag = payload_tag(expected_seq, flow_id, msg_bytes);
    let corrupt = (seq_hi != (expected_seq >> 48)) || (ctrl != ctrl28_for(expected_seq, exp_tag));
    ScalarToggleStatus::Ready {
        rb_a,
        rb_b,
        rb_c,
        flow_id,
        tag: exp_tag,
        corrupt,
    }
}

// =============================================================================
// 3. 256 B `toggle256` (4 x 64 B lines, 4-line 1-bit ordering toggle + `ctrl28`)
// =============================================================================

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Cell256(pub [Cell64; 4]);

impl Cell256 {
    #[inline(always)]
    pub fn raw_lines(&self) -> [[u64; 8]; 4] {
        [self.0[0].0, self.0[1].0, self.0[2].0, self.0[3].0]
    }
}

const _: () = assert!(std::mem::size_of::<Cell256>() == 256);

/// Encode a clean `252 B` L2 (`256 B` wire) Eth/IPv4/UDP frame into 4 x 64 B aligned
/// cache lines with the 4-line 1-bit `phase_bit` ordering toggle on bytes `+63, +127, +191, +255`
/// (`line0[7][63], line1[7][63], line2[7][63], line3[7][63]`), original MSBs saved in
/// `line3[7][62:60]`, and `ctrl28` saved in `line3[7][59:32]` (bytes `252..256` stripped on TX).
#[inline(always)]
pub fn encode_toggle256_cell(
    base_hdr252: &[u64; 6],
    seq: u64,
    flow_id: u16,
    phase_bit: u64,
) -> Cell256 {
    let tag = payload_tag(seq, flow_id, 256);
    // Line 0 (bytes 0..64): 42 B Eth/IPv4/UDP + tag(8) + seq(8) + flow_id(2) + pat0_lo32(4)
    let pat0 = payload_word256(tag, 0);
    let l0_w5 = (base_hdr252[5] & 0xFFFF) | (tag << 16);
    let l0_w6 = (tag >> 48) | (seq << 16);
    let orig_l0_w7 = (seq >> 48) | ((flow_id as u64) << 16) | ((pat0 & 0xFFFF_FFFF) << 32);

    // Line 1 (bytes 64..128): words 1..=8
    let mut l1 = [0u64; 8];
    for j in 0..8 {
        l1[j] = payload_word256(tag, 1 + j);
    }
    let orig_l1_w7 = l1[7];

    // Line 2 (bytes 128..192): words 9..=16
    let mut l2 = [0u64; 8];
    for j in 0..8 {
        l2[j] = payload_word256(tag, 9 + j);
    }
    let orig_l2_w7 = l2[7];

    // Line 3 (bytes 192..256): words 17..=23 (56 B) + bytes 248..252 (`seq_hi16 | fid<<16`) + 4 B trailer
    let mut l3 = [0u64; 8];
    for j in 0..7 {
        l3[j] = payload_word256(tag, 17 + j);
    }
    let ctrl28 = ctrl28_for(seq, tag);
    let saved =
        ((orig_l0_w7 >> 63) << 60) | ((orig_l1_w7 >> 63) << 61) | ((orig_l2_w7 >> 63) << 62);
    let l0_w7 = (orig_l0_w7 & !SIGN_BIT) | phase_bit;
    l1[7] = (orig_l1_w7 & !SIGN_BIT) | phase_bit;
    l2[7] = (orig_l2_w7 & !SIGN_BIT) | phase_bit;
    l3[7] = (seq >> 48) | ((flow_id as u64) << 16) | (ctrl28 << 32) | saved | phase_bit;

    let l0 = [
        base_hdr252[0],
        base_hdr252[1],
        base_hdr252[2],
        base_hdr252[3],
        base_hdr252[4],
        l0_w5,
        l0_w6,
        l0_w7,
    ];
    Cell256([Cell64(l0), Cell64(l1), Cell64(l2), Cell64(l3)])
}

/// Full 256 B decode & restore for `l1copy-vec4` (copies 4 x 64 B lines into L1 TX ring).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle256Status {
    Empty,
    PartialTear,
    Ready {
        clean_lines: [[u64; 8]; 4],
        seq: u64,
        tag: u64,
        flow_id: u16,
    },
}

#[inline(always)]
pub fn decode_toggle256_full(mut lines: [[u64; 8]; 4], expected_phase_bit: u64) -> Toggle256Status {
    let w0 = lines[0][7];
    let w1 = lines[1][7];
    let w2 = lines[2][7];
    let w3 = lines[3][7];
    let d0 = (w0 ^ expected_phase_bit) & SIGN_BIT;
    let d1 = (w1 ^ expected_phase_bit) & SIGN_BIT;
    let d2 = (w2 ^ expected_phase_bit) & SIGN_BIT;
    let d3 = (w3 ^ expected_phase_bit) & SIGN_BIT;
    let any = d0 | d1 | d2 | d3;
    if any != 0 {
        if (d0 & d1 & d2 & d3) != 0 {
            return Toggle256Status::Empty;
        }
        return Toggle256Status::PartialTear;
    }
    lines[0][7] = (w0 & !SIGN_BIT) | ((w3 << 3) & SIGN_BIT);
    lines[1][7] = (w1 & !SIGN_BIT) | ((w3 << 2) & SIGN_BIT);
    lines[2][7] = (w2 & !SIGN_BIT) | ((w3 << 1) & SIGN_BIT);
    lines[3][7] = w3 & 0x0000_0000_FFFF_FFFF;
    let tag = (lines[0][5] >> 16) | ((lines[0][6] & 0xFFFF) << 48);
    let seq = (lines[0][6] >> 16) | ((lines[0][7] & 0xFFFF) << 48);
    let flow_id = ((lines[0][7] >> 16) & 0xFFFF) as u16;
    Toggle256Status::Ready {
        clean_lines: lines,
        seq,
        tag,
        flow_id,
    }
}

// =============================================================================
// 4. Branchless `vec4` `STEORL` encoding & `fc_mem`-gated credit safety algebra
// =============================================================================

/// Compute exact `(steor_data, steor_pa)` for a `vec4` `df=1` batch of `n` (`1..=64`)
/// packets packed 4-per-LMT-line starting at hardware LMT line `lmt_id_bank`.
/// Zero loops — compiles to ~5 ARM64 ALU instructions!
#[inline(always)]
pub fn vec4_steor_args(io_addr: u64, lmt_id_bank: u16, n: usize) -> (u64, u64) {
    debug_assert!((1..=64).contains(&n));
    let n_lines = (n + 3) >> 2; // 1..=16
    let last_chunk = ((n - 1) & 3) + 1; // 1..=4
    let last_dw_m1 = (last_chunk * 2 - 1) as u64; // 1, 3, 5, 7
    if n_lines == 1 {
        let pa = io_addr | (last_dw_m1 << 4);
        let data = lmt_id_bank as u64;
        (data, pa)
    } else {
        let pa = io_addr | (7u64 << 4); // line 0 is always full (4 pkts = 8 dwords -> dw_m1 = 7)
        let mid_lines = n_lines - 2; // 0..=14 middle full lines (all dw_m1 = 7 = 0b111)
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

/// Conservative `fc_mem`-gated credit ceiling for zero-copy `NIX0` `df=1` (`vec4` / `LMT-Hybrid`):
///
/// Guarantees that even under arbitrary `NIX0` backpressure, the host (bounded by `sent <= credit + host_window`)
/// can NEVER wrap around and overwrite an in-flight BAR4 slot still queued in `NIX0` SQBs:
///
/// - `used_sqbs` = live `*txq->fc_mem` (NPA aura used-SQB count, `fc_hyst_bits = 1` -> hysteresis <= 2 SQBs).
/// - Each W8 SQB (`vec4`) packs up to `2 * ((1 << sqes_per_sqb_log2) - 1)` 32 B SQEs (half-W8 worst-case).
/// - `in_nix_upper = 2 * ((used_sqbs + 2) * sqes_per_sqb) + 64` (DMA pipeline margin).
/// - Ring headroom beyond `host_window`: `headroom = ring_slots - host_window - 64`.
/// - Returns `safe_credit <= tx_submitted` such that:
///   `safe_credit + host_window - (tx_submitted - in_nix_upper) <= ring_slots - 64 < ring_slots`!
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

pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return Err(format!("invalid MAC {s:?}"));
    }
    let mut out = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        out[i] = u8::from_str_radix(p, 16).map_err(|e| format!("bad MAC byte {p:?}: {e}"))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell64_to_bytes(w: &[u64; 8]) -> [u8; 64] {
        let mut raw = [0u8; 64];
        for i in 0..8 {
            raw[i * 8..(i + 1) * 8].copy_from_slice(&w[i].to_le_bytes());
        }
        raw
    }

    fn cell256_to_bytes(lines: &[[u64; 8]; 4]) -> [u8; 256] {
        let mut raw = [0u8; 256];
        for l in 0..4 {
            for i in 0..8 {
                let off = l * 64 + i * 8;
                raw[off..off + 8].copy_from_slice(&lines[l][i].to_le_bytes());
            }
        }
        raw
    }

    #[test]
    fn tail60_roundtrip_bit_exact_across_wraps_and_polarities() {
        let base = build_base_hdr_words(MERCURY_DST_MAC, 60);
        let mut exp_hdr = [0u8; 42];
        fill_eth_ipv4_udp_hdr(&mut exp_hdr, MERCURY_DST_MAC, 60);

        let mut seen_p0 = 0usize;
        let mut seen_p1 = 0usize;
        let mut seen_tag47_0 = 0usize;
        let mut seen_tag47_1 = 0usize;

        for seq in [1u64, 2, 7, 4095, 4096, 4097, 8192, 8193, 12345] {
            let fid = (seq % 64) as u16;
            let phase = phase_bit_64(seq);
            if phase == 0 {
                seen_p0 += 1;
            } else {
                seen_p1 += 1;
            }
            let cell = encode_tail60_cell(&base, seq, fid, phase);
            let exp_tag = payload_tag(seq, fid, 64);
            if ((exp_tag >> 47) & 1) == 0 {
                seen_tag47_0 += 1;
            } else {
                seen_tag47_1 += 1;
            }

            // Old phase -> Empty
            assert_eq!(check_tail60_w7(cell.0[7], seq, phase ^ SIGN_BIT), Tail60Status::Empty);

            // Corrupt ctrl31 -> corrupt = true
            assert_eq!(
                check_tail60_w7(cell.0[7] ^ (1u64 << 32), seq, phase),
                Tail60Status::Ready { flow_id: fid, tag: exp_tag, corrupt: true }
            );

            // Correct phase -> Ready + clean bytes 0..60 untouched (ZERO writeback!)
            assert_eq!(
                check_tail60_w7(cell.0[7], seq, phase),
                Tail60Status::Ready { flow_id: fid, tag: exp_tag, corrupt: false }
            );

            let raw = cell64_to_bytes(&cell.0);
            assert_eq!(&raw[0..42], &exp_hdr[..]);
            assert_eq!(u64::from_le_bytes(raw[42..50].try_into().unwrap()), exp_tag);
            assert_eq!(u64::from_le_bytes(raw[50..58].try_into().unwrap()), seq);
            assert_eq!(u16::from_le_bytes(raw[58..60].try_into().unwrap()), fid);
        }
        assert!(seen_p0 > 0 && seen_p1 > 0 && seen_tag47_0 > 0 && seen_tag47_1 > 0);
    }

    #[test]
    fn toggle64_full_and_inplace_strb_match_all_8_msb_combos_and_both_phases() {
        let mut exp_hdr = [0u8; 42];
        fill_eth_ipv4_udp_hdr(&mut exp_hdr, MERCURY_DST_MAC, 60);

        // Test all 4 header-bit combos (b15[7] x b31[7]) x wraps (phase 0 & 1) x both tag[47] polarities
        let mut seen_combos = [false; 8];
        for hdr_bits in 0u8..4 {
            let mut base = build_base_hdr_words(MERCURY_DST_MAC, 60);
            if (hdr_bits & 1) != 0 {
                base[1] |= SIGN_BIT;
            }
            if (hdr_bits & 2) != 0 {
                base[3] |= SIGN_BIT;
            }
            let mut base_bytes = [0u8; 48];
            for i in 0..6 {
                base_bytes[i * 8..(i + 1) * 8].copy_from_slice(&base[i].to_le_bytes());
            }

            for seq in [1u64, 2, 3, 4, 4096, 4097, 4098, 8193] {
                let fid = (seq % 64) as u16;
                let phase = phase_bit_64(seq);
                let cell = encode_toggle64_cell(&base, seq, fid, phase);
                let exp_tag = payload_tag(seq, fid, 64);
                let combo = ((hdr_bits & 1) as usize)
                    | (((hdr_bits >> 1) & 1) as usize) << 1
                    | ((((exp_tag >> 47) & 1) as usize) << 2);
                seen_combos[combo] = true;

                // 1. Full register decode
                assert_eq!(decode_toggle64_full(cell.0, phase ^ SIGN_BIT), ToggleStatus::Empty);
                for beat_word in [1usize, 3, 5, 7] {
                    let mut torn = cell.0;
                    torn[beat_word] ^= SIGN_BIT;
                    assert_eq!(decode_toggle64_full(torn, phase), ToggleStatus::PartialTear);
                }
                let full_raw = match decode_toggle64_full(cell.0, phase) {
                    ToggleStatus::Ready { clean_words, seq: ds, tag: dt, flow_id: df } => {
                        assert_eq!((ds, dt, df), (seq, exp_tag, fid));
                        cell64_to_bytes(&clean_words)
                    }
                    other => panic!("expected Ready, got {other:?}"),
                };

                // 2. Scalar 4-beat read + in-place 3 x NC strb (+15, +31, +47)
                let mut bar_bytes = cell64_to_bytes(&cell.0);
                let w7 = u64::from_le_bytes(bar_bytes[56..64].try_into().unwrap());
                assert_eq!(
                    check_scalar_toggle_4(
                        bar_bytes[15],
                        bar_bytes[31],
                        bar_bytes[47],
                        w7,
                        seq,
                        phase ^ SIGN_BIT,
                        64
                    ),
                    ScalarToggleStatus::Empty
                );
                // Any single stale beat -> PartialTear
                assert_eq!(
                    check_scalar_toggle_4(
                        bar_bytes[15] ^ 0x80,
                        bar_bytes[31],
                        bar_bytes[47],
                        w7,
                        seq,
                        phase,
                        64
                    ),
                    ScalarToggleStatus::PartialTear
                );
                assert_eq!(
                    check_scalar_toggle_4(
                        bar_bytes[15],
                        bar_bytes[31],
                        bar_bytes[47] ^ 0x80,
                        w7,
                        seq,
                        phase,
                        64
                    ),
                    ScalarToggleStatus::PartialTear
                );
                match check_scalar_toggle_4(bar_bytes[15], bar_bytes[31], bar_bytes[47], w7, seq, phase, 64) {
                    ScalarToggleStatus::Ready { rb_a, rb_b, rb_c, flow_id, tag, corrupt } => {
                        assert!(!corrupt);
                        assert_eq!((flow_id, tag), (fid, exp_tag));
                        // Simulate exact 3 x `MT_NORMAL_NC strb` in-place writes!
                        bar_bytes[15] = rb_a;
                        bar_bytes[31] = rb_b;
                        bar_bytes[47] = rb_c;
                    }
                    other => panic!("expected Ready, got {other:?}"),
                }
                // All 60 transmitted L2 bytes MUST be bit-for-bit identical!
                assert_eq!(&bar_bytes[0..60], &full_raw[0..60]);
                assert_eq!(&bar_bytes[0..42], &base_bytes[0..42]);
                assert_eq!(u64::from_le_bytes(bar_bytes[42..50].try_into().unwrap()), exp_tag);
                assert_eq!(u64::from_le_bytes(bar_bytes[50..58].try_into().unwrap()), seq);
                assert_eq!(u16::from_le_bytes(bar_bytes[58..60].try_into().unwrap()), fid);
            }
        }
        assert!(seen_combos.iter().all(|&x| x), "missed MSB combos: {seen_combos:?}");
    }

    #[test]
    fn toggle256_inplace_3strb_and_l1copy_match_across_wraps_and_all_8_msb_combos() {
        let base = build_base_hdr_words(MERCURY_DST_MAC, 252);
        let mut exp_hdr = [0u8; 42];
        fill_eth_ipv4_udp_hdr(&mut exp_hdr, MERCURY_DST_MAC, 252);

        let mut seen_combos = [false; 8];
        let mut seen_p0 = 0usize;
        let mut seen_p1 = 0usize;

        for seq in (1u64..=64).chain([2048, 2049, 2050, 4096, 4097, 6145]) {
            let fid = (seq % 64) as u16;
            let phase = phase_bit_256(seq);
            if phase == 0 {
                seen_p0 += 1;
            } else {
                seen_p1 += 1;
            }
            let cell = encode_toggle256_cell(&base, seq, fid, phase);
            let exp_tag = payload_tag(seq, fid, 256);

            // 1. Full 256 B decode (`l1copy-vec4` path)
            let raw_lines = cell.raw_lines();
            assert_eq!(decode_toggle256_full(raw_lines, phase ^ SIGN_BIT), Toggle256Status::Empty);
            for line in 0..4 {
                let mut torn = raw_lines;
                torn[line][7] ^= SIGN_BIT;
                assert_eq!(decode_toggle256_full(torn, phase), Toggle256Status::PartialTear);
            }
            let full_raw = match decode_toggle256_full(raw_lines, phase) {
                Toggle256Status::Ready { clean_lines, seq: ds, tag: dt, flow_id: df } => {
                    assert_eq!((ds, dt, df), (seq, exp_tag, fid));
                    cell256_to_bytes(&clean_lines)
                }
                other => panic!("expected Ready, got {other:?}"),
            };

            let combo = (((full_raw[63] >> 7) as usize) & 1)
                | ((((full_raw[127] >> 7) as usize) & 1) << 1)
                | ((((full_raw[191] >> 7) as usize) & 1) << 2);
            seen_combos[combo] = true;

            // 2. Scalar 4-line read (+63, +127, +191, +248) + 3 x NC strb in-place!
            let mut bar_bytes = cell256_to_bytes(&raw_lines);
            let w31 = u64::from_le_bytes(bar_bytes[248..256].try_into().unwrap());
            assert_eq!(
                check_scalar_toggle_4(
                    bar_bytes[63],
                    bar_bytes[127],
                    bar_bytes[191],
                    w31,
                    seq,
                    phase ^ SIGN_BIT,
                    256
                ),
                ScalarToggleStatus::Empty
            );
            assert_eq!(
                check_scalar_toggle_4(
                    bar_bytes[63],
                    bar_bytes[127] ^ 0x80,
                    bar_bytes[191],
                    w31,
                    seq,
                    phase,
                    256
                ),
                ScalarToggleStatus::PartialTear
            );
            match check_scalar_toggle_4(bar_bytes[63], bar_bytes[127], bar_bytes[191], w31, seq, phase, 256) {
                ScalarToggleStatus::Ready { rb_a, rb_b, rb_c, flow_id, tag, corrupt } => {
                    assert!(!corrupt);
                    assert_eq!((flow_id, tag), (fid, exp_tag));
                    bar_bytes[63] = rb_a;
                    bar_bytes[127] = rb_b;
                    bar_bytes[191] = rb_c;
                }
                other => panic!("expected Ready, got {other:?}"),
            }

            // All 252 transmitted L2 bytes MUST match bit-for-bit!
            assert_eq!(&bar_bytes[0..252], &full_raw[0..252]);
            assert_eq!(&bar_bytes[0..42], &exp_hdr[..]);
            assert_eq!(u64::from_le_bytes(bar_bytes[42..50].try_into().unwrap()), exp_tag);
            assert_eq!(u64::from_le_bytes(bar_bytes[50..58].try_into().unwrap()), seq);
            assert_eq!(u16::from_le_bytes(bar_bytes[58..60].try_into().unwrap()), fid);
            let pat0 = payload_word256(exp_tag, 0);
            assert_eq!(u32::from_le_bytes(bar_bytes[60..64].try_into().unwrap()), pat0 as u32);
            for k in 1..=23 {
                let off = 64 + (k - 1) * 8;
                assert_eq!(
                    u64::from_le_bytes(bar_bytes[off..off + 8].try_into().unwrap()),
                    payload_word256(exp_tag, k)
                );
            }
            let tail_u32 = ((seq >> 48) as u32) | ((fid as u32) << 16);
            assert_eq!(u32::from_le_bytes(bar_bytes[248..252].try_into().unwrap()), tail_u32);
        }
        assert!(seen_p0 > 0 && seen_p1 > 0);
        assert!(seen_combos.iter().all(|&x| x), "missed 256B MSB combos: {seen_combos:?}");
    }

    #[test]
    fn vec4_steor_args_matches_reference_loop_for_all_1_to_64() {
        let io_addr = 0x87e0_1234_0000u64;
        for lmt_id in [0u16, 32, 48, 96, 112] {
            for n in 1usize..=64 {
                // Exact reference loop from `dpdk_sys_cn10k_prep_vec4_df1`
                let mut ref_data = lmt_id as u64;
                let mut ref_pa = io_addr;
                let mut idx = 0usize;
                let mut lnum = 0usize;
                while idx < n {
                    let chunk = (n - idx).min(4);
                    let dw_m1 = (chunk * 2 - 1) as u64;
                    if lnum == 0 {
                        ref_pa = io_addr | (dw_m1 << 4);
                    } else {
                        ref_data |= dw_m1 << (19 + 3 * (lnum - 1));
                    }
                    idx += chunk;
                    lnum += 1;
                }
                ref_data |= ((lnum - 1) as u64) << 12;

                let (got_data, got_pa) = vec4_steor_args(io_addr, lmt_id, n);
                assert_eq!(
                    (got_data, got_pa),
                    (ref_data, ref_pa),
                    "mismatch at lmt_id={lmt_id}, n={n}"
                );
            }
        }
    }

    #[test]
    fn fc_safe_credit_prevents_ring_overwrite_for_all_backpressure_levels() {
        for (ring_slots, host_w, log2) in [
            (4096u64, 2048u64, 3u16), // 64 B, W8 512 B SQB
            (4096, 2048, 5),          // 64 B, W8 2 KiB SQB
            (2048, 1024, 3),          // 256 B, W8 512 B SQB
            (2048, 1024, 2),          // 256 B, W16 512 B SQB
            (2048, 256, 3),           // 256 B closed W=256
            (4096, 1, 3),             // 64 B closed W=1
        ] {
            let sqes_per_sqb = (1u64 << log2) - 1;
            let tx_submitted = 100_000u64;
            // Healthy idle queue -> ZERO holdback!
            assert_eq!(
                fc_safe_credit(tx_submitted, 1, log2, ring_slots, host_w),
                tx_submitted
            );
            for used_sqbs in 0u64..=1000 {
                let credit = fc_safe_credit(tx_submitted, used_sqbs, log2, ring_slots, host_w);
                assert!(credit <= tx_submitted);
                let in_nix_upper = (used_sqbs + 2) * sqes_per_sqb * 2 + 64;
                let oldest_in_nix = tx_submitted.saturating_sub(in_nix_upper);
                let max_host_sent = credit + host_w;
                if in_nix_upper <= tx_submitted {
                    assert!(
                        max_host_sent.saturating_sub(oldest_in_nix) < ring_slots,
                        "OVERWRITE RISK: ring={ring_slots} W={host_w} log2={log2} used_sqbs={used_sqbs} credit={credit} oldest={oldest_in_nix}"
                    );
                }
            }
        }
    }
}
