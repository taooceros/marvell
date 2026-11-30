//! Shared wire formats, 64 B `tail60` codec, `ProdIdxCell` batched notification
//! cell, branchless `vec4` `STEORL` encoder, and `fc_mem`-gated credit safety
//! algebra for MRV-288.
//!
//! BAR4 slot-15 (`4 MiB`) memory layout:
//! - `[0 .. 2 MiB)`       : 4 per-worker data rings (`512 KiB` each = `4096 × 128 B` stride).
//! - `[2 MiB .. 2 MiB+512)`: 4 per-worker `ProdIdxCell` lines (`128 B` stride, zero TAD false sharing).
//! - `[4 MiB - 192 .. 4 MiB)`: MRV-26 lease control area (`READY` / `NONCE`).
//!
//! Because `PROD_IDX_OFFSET = 2 MiB` is 64 KiB aligned, `Bar4SplitMapping` maps
//! `[0 .. 2 MiB)` as `MT_NORMAL_NC (0x44)` and `[2 MiB .. 4 MiB)` as `Normal-WB (0xFF)`
//! without changing a single byte of the wire layout.

pub const SLOT_BYTES: usize = 4 << 20;
pub const CELL_STRIDE: usize = 128;
pub const RING_SLOTS: usize = 4096;
pub const RING_MASK: usize = RING_SLOTS - 1;
pub const RING_BYTES_PER_CORE: usize = RING_SLOTS * CELL_STRIDE; // 512 KiB/ring, 4 rings = 2 MiB
pub const MAX_CARD_CORES: usize = 4;
pub const MAX_FLOWS: usize = 64;

/// 64 KiB-aligned start of the per-worker `ProdIdxCell` notification region (`2 MiB`).
pub const PROD_IDX_OFFSET: usize = 2 << 20;
/// 128 B spacing matches CN106 TAD L3 line size (zero cross-worker false sharing).
pub const PROD_IDX_STRIDE: usize = 128;

/// Host DPDK memzone layout (`16 MiB`):
/// - `[0 .. 8 MiB)`  : Closed-loop reply rings (written by card via PEM0 WC outbound regions 248..255)
/// - `[8 MiB .. )`   : Oneway credit lines (`4 × 128 B`)
pub const HOST_MZ_BYTES: usize = 16 << 20;
pub const REPLY_RING_SLOTS: usize = 4096;
pub const REPLY_SLOT_STRIDE: usize = 64;
pub const CREDIT_LINE_OFFSET: usize = 8 << 20;

pub const MSG_BYTES: u16 = 64;
pub const L2_LEN: u16 = 60;

pub const SIGN_BIT: u64 = 1u64 << 63;
pub const CTRL31_MASK: u64 = 0x7FFF_FFFF;

/// Unmatched locally-administered destination MAC used during line-rate benchmarks
/// (so `mercury` PHY counts 100% of wire frames cleanly with 0 PAUSE).
pub const UNMATCHED_DST_MAC: [u8; 6] = [0x02, 0x15, 0x50, 0x00, 0x00, 0x01];
/// Real `mercury ens6f1np1` MAC used for Stage 0 wire capture byte-exact verification.
pub const MERCURY_DST_MAC: [u8; 6] = [0x0c, 0x42, 0xa1, 0x53, 0x96, 0x4b];
/// CN106 `eth0` (`0002:02:00.0`) source MAC.
pub const CN106_SRC_MAC: [u8; 6] = [0x40, 0x60, 0x5a, 0x02, 0xed, 0x68];

/// 64 B producer-index notification cell written by Host -> CN106 BAR4 slot 15
/// at `BAR4 + PROD_IDX_OFFSET + wid * PROD_IDX_STRIDE` after `SFENCE`.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ProdIdxCell {
    /// Monotonic 1-based highest ring sequence written to this worker's data ring.
    pub prod_seq: u64,
    /// Batch size committed in this notification (diagnostic).
    pub batch_len: u64,
    /// Worker index (0..MAX_CARD_CORES).
    pub wid: u64,
    pub pad: [u64; 4],
    /// Trailing copy of `prod_seq` at `+56` (beat 3) for tear-immune `min(prod_seq, tail_prod_seq)`.
    pub tail_prod_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ProdIdxCell>() == 64);
const _: () = assert!(std::mem::align_of::<ProdIdxCell>() == 64);

impl ProdIdxCell {
    #[inline(always)]
    pub const fn new(prod_seq: u64, batch_len: u64, wid: usize) -> Self {
        Self {
            prod_seq,
            batch_len,
            wid: wid as u64,
            pad: [0; 4],
            tail_prod_seq: prod_seq,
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

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Cell64(pub [u64; 8]);
const _: () = assert!(std::mem::size_of::<Cell64>() == 64);
const _: () = assert!(std::mem::align_of::<Cell64>() == 64);

/// Deterministic pseudorandom 64-bit payload tag (SplitMix64 finalizer).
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

/// 31-bit control signature stashed in `tail60` `w7[62:32]`.
#[inline(always)]
pub fn ctrl31_for(seq: u64, tag: u64) -> u64 {
    (tag ^ seq) & CTRL31_MASK
}

/// Phase toggle bit (`SIGN_BIT` on even ring wraps `0, 2, ...`, `0` on odd wraps `1, 3, ...`)
/// for 1-based ring sequence `ring_seq >= 1` on a `RING_SLOTS = 4096`-slot ring.
#[inline(always)]
pub fn phase_bit_64(ring_seq: u64) -> u64 {
    let wrap = (ring_seq - 1) / (RING_SLOTS as u64);
    if (wrap & 1) == 0 { SIGN_BIT } else { 0 }
}

/// Fill a valid 42 B Ethernet(14) + IPv4(20) + UDP(8) header for a 60 B L2 (`64 B` wire) frame.
pub fn fill_eth_ipv4_udp_hdr(hdr: &mut [u8; 42], dst_mac: [u8; 6], l2_len: u16) {
    assert!(l2_len >= 60, "l2_len must be >= 60");
    hdr.fill(0);
    hdr[0..6].copy_from_slice(&dst_mac);
    hdr[6..12].copy_from_slice(&CN106_SRC_MAC);
    hdr[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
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
    let udp_len: u16 = l2_len - 34;
    hdr[34..36].copy_from_slice(&12345u16.to_be_bytes());
    hdr[36..38].copy_from_slice(&54321u16.to_be_bytes());
    hdr[38..40].copy_from_slice(&udp_len.to_be_bytes());
    hdr[40..42].copy_from_slice(&0u16.to_be_bytes());
}

/// Prebuild the 6 `u64` base header words (`bytes 0..48`, bytes `42..48` zeroed).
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

/// Encode a clean 60 B L2 frame into a 64 B BAR4 `tail60` cell with zero stolen bits.
/// Bytes `60..64` (stripped on wire by `len = 60` + hardware 4 B Ethernet FCS) carry
/// `w7[63] = phase_bit` and `w7[62:32] = ctrl31`.
#[inline(always)]
pub fn encode_tail60_cell(
    base_hdr60: &[u64; 6],
    seq: u64,
    flow_id: u16,
    phase_bit: u64,
) -> Cell64 {
    let tag = payload_tag(seq, flow_id, MSG_BYTES);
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
    Ready {
        flow_id: u16,
        tag: u64,
        corrupt: bool,
    },
}

/// Verify a `tail60` slot using the single 8 B scalar control word `w7` (`+56`).
#[inline(always)]
pub fn check_tail60_w7(w7: u64, expected_seq: u64, expected_phase_bit: u64) -> Tail60Status {
    if ((w7 ^ expected_phase_bit) & SIGN_BIT) != 0 {
        return Tail60Status::Empty;
    }
    let seq_hi = w7 & 0xFFFF;
    let flow_id = ((w7 >> 16) & 0xFFFF) as u16;
    let ctrl = (w7 >> 32) & CTRL31_MASK;
    let exp_tag = payload_tag(expected_seq, flow_id, MSG_BYTES);
    let corrupt = (seq_hi != (expected_seq >> 48)) || (ctrl != ctrl31_for(expected_seq, exp_tag));
    Tail60Status::Ready {
        flow_id,
        tag: exp_tag,
        corrupt,
    }
}

/// Compute exact `(steor_data, steor_pa)` for a `vec4` `df=1` batch of `n` (`1..=64`)
/// packets packed 4-per-LMT-line starting at hardware LMT line `lmt_id_bank`.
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

/// Conservative `fc_mem`-gated credit ceiling for zero-copy `NIX0` `df=1` `vec4`.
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

    #[test]
    fn bar4_layout_is_disjoint_and_split_aligned() {
        assert_eq!(MAX_CARD_CORES * RING_BYTES_PER_CORE, PROD_IDX_OFFSET);
        assert_eq!(PROD_IDX_OFFSET & 0xffff, 0); // 64 KiB aligned for Bar4SplitMapping
        let prod_end = PROD_IDX_OFFSET + MAX_CARD_CORES * PROD_IDX_STRIDE;
        assert!(prod_end < SLOT_BYTES - 65536);
    }

    #[test]
    fn tail60_roundtrip_across_wraps() {
        let hdr = build_base_hdr_words(MERCURY_DST_MAC, L2_LEN);
        for &seq in &[1u64, 4096, 4097, 8192, 8193, 100_000] {
            let fid = (seq % 64) as u16;
            let ph = phase_bit_64(seq);
            let cell = encode_tail60_cell(&hdr, seq, fid, ph);
            assert_eq!(
                check_tail60_w7(cell.0[7], seq, ph ^ SIGN_BIT),
                Tail60Status::Empty
            );
            assert_eq!(
                check_tail60_w7(cell.0[7], seq, ph),
                Tail60Status::Ready {
                    flow_id: fid,
                    tag: payload_tag(seq, fid, MSG_BYTES),
                    corrupt: false,
                }
            );
            // Flipping a ctrl31 bit must trigger corrupt = true
            let bad = check_tail60_w7(cell.0[7] ^ (1u64 << 35), seq, ph);
            assert!(matches!(bad, Tail60Status::Ready { corrupt: true, .. }));
        }
    }

    #[test]
    fn prod_idx_cell_layout_and_min_tear_guard() {
        let c = ProdIdxCell::new(128, 32, 2);
        assert_eq!(c.prod_seq, 128);
        assert_eq!(c.tail_prod_seq, 128);
        let words: [u64; 8] = unsafe { std::mem::transmute(c) };
        assert_eq!(words[0], 128);
        assert_eq!(words[7], 128);
        // Monotonic advance (w0=160, w7=128) yields safe committed floor 128
        assert_eq!(160u64.min(128u64), 128);
    }

    #[test]
    fn vec4_steor_and_fc_safe_credit_bounds() {
        let (d1, p1) = vec4_steor_args(0x1000, 96, 1);
        assert_eq!(d1, 96);
        assert_eq!(p1, 0x1010);
        let (d64, p64) = vec4_steor_args(0x1000, 96, 64);
        assert_eq!(p64, 0x1070);
        assert_eq!((d64 >> 12) & 0x1f, 15);

        // Under zero SQB pressure, safe credit equals tx_submitted
        assert_eq!(fc_safe_credit(1000, 0, 5, RING_SLOTS as u64, 2048), 1000);
        // Under heavy SQB pressure, credit is throttled so ring never wraps
        let c = fc_safe_credit(5000, 80, 5, RING_SLOTS as u64, 2048);
        assert!(c < 5000);
    }
}
