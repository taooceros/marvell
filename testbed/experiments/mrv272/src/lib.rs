//! Shared wire format, 4-beat 1-bit ordering toggle encode/restore, and
//! Ethernet/IPv4/UDP header helpers for MRV-272.
//!
//! Each 64 B BAR4 request cell (`CELL_STRIDE = 128 B` between slots) carries a
//! complete 60 B L2 (`64 B` wire) Ethernet(14)+IPv4(20)+UDP(8)+18 B clean UDP
//! payload PLUS a 4-byte BAR4 trailer (`bytes 60..64`, stripped before TX by
//! `NIX_SEND_IMM_S apad=0, size=60`):
//!   - Beat 0 (`w0, w1` = bytes `0..16`) : `w1[63]` carries 1-bit `phase` toggle
//!   - Beat 1 (`w2, w3` = bytes `16..32`): `w3[63]` carries 1-bit `phase` toggle
//!   - Beat 2 (`w4, w5` = bytes `32..48`): `w5[63]` carries 1-bit `phase` toggle (steals `tag` bit 47!)
//!   - Beat 3 (`w6, w7` = bytes `48..64`): `w7[63]` carries 1-bit `phase` toggle,
//!                                         `w7[62:60]` stores original `(w5[63], w3[63], w1[63])`.
//!
//! Because `tag = payload_tag(seq, flow_id, 64)` has pseudorandom bit 47 (~50% 0 / ~50% 1)
//! and IPv4 header checksum validates bytes 15 (`w1[63]`) and 31 (`w3[63]`), any missing or
//! wrong 1-bit strip/restore immediately fails both card-side audit AND `mercury` wire verification.

pub const SLOT_BYTES: usize = 4 << 20;
pub const CELL_STRIDE: usize = 128;
pub const RING_SLOTS: usize = 4096;
pub const RING_MASK: usize = RING_SLOTS - 1;
pub const RING_BYTES: usize = RING_SLOTS * CELL_STRIDE; // 512 KiB per ring (4 rings = 2 MiB <= 4 MiB BAR4)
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

/// Unmatched locally-administered destination MAC used during line-rate benchmarks
/// (so `mercury` PHY counts 100% of wire frames cleanly with 0 PAUSE).
pub const UNMATCHED_DST_MAC: [u8; 6] = [0x02, 0x15, 0x50, 0x00, 0x00, 0x01];
/// Real `mercury ens6f1np1` MAC used for Stage 0 wire capture byte-exact verification.
pub const MERCURY_DST_MAC: [u8; 6] = [0x0c, 0x42, 0xa1, 0x53, 0x96, 0x4b];
/// CN106 `eth0` (`0002:02:00.0`) source MAC.
pub const CN106_SRC_MAC: [u8; 6] = [0x40, 0x60, 0x5a, 0x02, 0xed, 0x68];

/// 64 B Reply cell written by card -> host via PEM0 WC outbound region.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReplyCell {
    pub seq: u64,       // global or per-ring sequence
    pub flow_id: u64,   // flow ID
    pub flow_seq: u64,  // per-flow sequence (strictly monotonic)
    pub commit_idx: u64,
    pub tag: u64,       // verified restored payload_tag
    pub dyn_k: u64,     // realized dynamic batch size on STEORL
    pub aux: u64,       // worker id
    pub tail_seq: u64,  // trailing seq copy for WC split detection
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

/// Phase toggle bit (`SIGN_BIT` on even ring wraps `0, 2, ...`, `0` on odd wraps `1, 3, ...`)
/// for 1-based ring sequence `ring_seq >= 1` on a `RING_SLOTS`-slot ring.
#[inline(always)]
pub fn phase_bit_for_seq(ring_seq: u64) -> u64 {
    let wrap = (ring_seq - 1) / (RING_SLOTS as u64);
    if (wrap & 1) == 0 { SIGN_BIT } else { 0 }
}

/// Fill a valid 42 B Ethernet(14) + IPv4(20) + UDP(8) header for a `60 B` L2 (`64 B` wire) frame.
pub fn fill_eth_ipv4_udp_hdr60(hdr: &mut [u8; 42], dst_mac: [u8; 6]) {
    hdr.fill(0);
    hdr[0..6].copy_from_slice(&dst_mac);
    hdr[6..12].copy_from_slice(&CN106_SRC_MAC);
    hdr[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    // IPv4 header (20 B) at bytes 14..34
    let ip_tot: u16 = 60 - 14; // 46 B
    hdr[14] = 0x45;
    hdr[15] = 0x00; // DSCP/ECN (byte 15 bit 7 = w1[63]!)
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
    let udp_len: u16 = 60 - 34; // 26 B (8 B hdr + 18 B payload)
    hdr[34..36].copy_from_slice(&12345u16.to_be_bytes());
    hdr[36..38].copy_from_slice(&54321u16.to_be_bytes());
    hdr[38..40].copy_from_slice(&udp_len.to_be_bytes());
    hdr[40..42].copy_from_slice(&0u16.to_be_bytes()); // checksum = 0 (valid for IPv4 UDP)
}

/// Prebuild the 6 `u64` base header words (`bytes 0..48`, bytes `42..48` zeroed) for fast encoding.
pub fn build_base_hdr_words(dst_mac: [u8; 6]) -> [u64; 6] {
    let mut raw = [0u8; 48];
    let mut hdr42 = [0u8; 42];
    fill_eth_ipv4_udp_hdr60(&mut hdr42, dst_mac);
    raw[0..42].copy_from_slice(&hdr42);
    let mut w = [0u64; 6];
    for i in 0..6 {
        w[i] = u64::from_le_bytes(raw[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    w
}

/// Prebuild the 6-word (`48 B`) apad=6 header `[6 zero bytes | 42 B Eth/IPv4/UDP]`
/// for the MRV-267 FFI baseline (`dpdk_sys_cn10k_lmt_write_imm60_apad6`).
pub fn build_hdr48_apad6(dst_mac: [u8; 6]) -> [u64; 6] {
    let mut raw = [0u8; 48];
    let mut hdr42 = [0u8; 42];
    fill_eth_ipv4_udp_hdr60(&mut hdr42, dst_mac);
    raw[6..48].copy_from_slice(&hdr42);
    let mut out = [0u64; 6];
    for i in 0..6 {
        out[i] = u64::from_le_bytes(raw[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    out
}

/// Encode a clean 60 B L2 Ethernet/IPv4/UDP frame (`seq`, `tag`, `flow_id`) into a
/// 64 B aligned BAR4 cell with the 4-beat 1-bit `phase_bit` ordering toggle stamped
/// on `w1[63], w3[63], w5[63], w7[63]` and the 3 stolen original bits saved in `w7[62:60]`.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct ToggleCell64(pub [u64; 8]);

#[inline(always)]
pub fn encode_toggle_cell64(
    base_hdr: &[u64; 6],
    seq: u64,
    flow_id: u16,
    phase_bit: u64,
) -> ToggleCell64 {
    let tag = payload_tag(seq, flow_id, 64);
    let w0 = base_hdr[0];
    let orig_w1 = base_hdr[1];
    let w2 = base_hdr[2];
    let orig_w3 = base_hdr[3];
    let w4 = base_hdr[4];
    let orig_w5 = (base_hdr[5] & 0xFFFF) | (tag << 16);
    let w6 = (tag >> 48) | (seq << 16);
    let base_w7 = (seq >> 48) | ((flow_id as u64) << 16);
    // Save original bits 63 of w1, w3, w5 into w7[60..=62]
    let saved = ((orig_w1 >> 63) << 60) | ((orig_w3 >> 63) << 61) | ((orig_w5 >> 63) << 62);
    let w1 = (orig_w1 & !SIGN_BIT) | phase_bit;
    let w3 = (orig_w3 & !SIGN_BIT) | phase_bit;
    let w5 = (orig_w5 & !SIGN_BIT) | phase_bit;
    let w7 = base_w7 | saved | phase_bit;
    ToggleCell64([w0, w1, w2, w3, w4, w5, w6, w7])
}

/// Decode status returned by the 4-beat 1-bit toggle checker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleStatus {
    /// All 4 beats still hold the previous wrap's phase bit (slot cleanly empty).
    Empty,
    /// Mixed phase bits across the 4×16 B beats (in-flight `MOVDIR64B` beat tear caught!).
    PartialTear,
    /// All 4 beats match `expected_phase_bit`; stolen bits restored and trailer stripped.
    Ready {
        clean_words: [u64; 8],
        seq: u64,
        tag: u64,
        flow_id: u16,
    },
}

/// Verify all 4 beats' 1-bit ordering toggle, restore the 3 original bits from `w7[62:60]`,
/// strip the 4-byte trailer, and extract `(seq, tag, flow_id)`.
#[inline(always)]
pub fn decode_strip_toggle_words(w: [u64; 8], expected_phase_bit: u64) -> ToggleStatus {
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
    fn toggle_roundtrip_bit_exact_across_wraps_and_both_bit_polarities() {
        let base = build_base_hdr_words(MERCURY_DST_MAC);
        let mut seen_tag_b47_zero = 0usize;
        let mut seen_tag_b47_one = 0usize;

        for seq in [1u64, 2, 7, 4096, 4097, 8192, 8193, 12345] {
            let fid = (seq % 64) as u16;
            let phase = phase_bit_for_seq(seq);
            let cell = encode_toggle_cell64(&base, seq, fid, phase);
            let exp_tag = payload_tag(seq, fid, 64);
            if ((exp_tag >> 47) & 1) == 0 {
                seen_tag_b47_zero += 1;
            } else {
                seen_tag_b47_one += 1;
            }

            // Old phase must report Empty
            assert_eq!(decode_strip_toggle_words(cell.0, phase ^ SIGN_BIT), ToggleStatus::Empty);

            // Corrupting a single beat's phase bit must be caught as PartialTear
            let mut torn = cell.0;
            torn[5] ^= SIGN_BIT;
            assert_eq!(decode_strip_toggle_words(torn, phase), ToggleStatus::PartialTear);

            // Correct phase must restore 100% bit-exact 60 B frame
            match decode_strip_toggle_words(cell.0, phase) {
                ToggleStatus::Ready { clean_words, seq: dseq, tag: dtag, flow_id: dfid } => {
                    assert_eq!(dseq, seq);
                    assert_eq!(dtag, exp_tag);
                    assert_eq!(dfid, fid);
                    // Verify exact byte serialization of all 60 bytes!
                    let mut raw = [0u8; 64];
                    for i in 0..8 {
                        raw[i * 8..(i + 1) * 8].copy_from_slice(&clean_words[i].to_le_bytes());
                    }
                    let mut exp_hdr = [0u8; 42];
                    fill_eth_ipv4_udp_hdr60(&mut exp_hdr, MERCURY_DST_MAC);
                    assert_eq!(&raw[0..42], &exp_hdr[..]);
                    assert_eq!(u64::from_le_bytes(raw[42..50].try_into().unwrap()), exp_tag);
                    assert_eq!(u64::from_le_bytes(raw[50..58].try_into().unwrap()), seq);
                    assert_eq!(u16::from_le_bytes(raw[58..60].try_into().unwrap()), fid);
                    assert_eq!(&raw[60..64], &[0, 0, 0, 0]);
                }
                other => panic!("expected Ready, got {other:?}"),
            }
        }
        assert!(seen_tag_b47_zero > 0 && seen_tag_b47_one > 0);
    }
}
