//! MRV-291: Porting the MRV-282..285 + MRV-290 Raw-Ethernet + 78 Mpps `S3d-compact` RX
//! + `R2`/`R4` Batched `prod_idx` + Zero-Writeback `SG2` + Bidirectional Explicit Credit Base
//! into Unmodified Upstream `MICA2` and `Memcached 1.6.45`.
//!
//! Zero RoCEv2 framing, zero software CRC-32 ICRC, zero per-packet RX SplitMix/4-beat polling,
//! zero `rx_zone` writebacks, zero `NC strb`, and strict mathematical `NIX_SQB_PREFETCH = 1`
//! `fc_mem` credit safety!

use std::sync::atomic::{AtomicU64, Ordering};

pub use mrv281::{
    MICA_BUCKET_MASK, MICA_BUCKETS_PER_PART, MICA_KEYS_PER_PART, MICA_OP_GET, MICA_OP_SET,
    MICA_PARTITIONS, MICA_RES_NOT_FOUND, MICA_RES_REJECTED, MICA_RES_SUCCESS, MICA_TOTAL_ITEM_CAP,
    MICA_TOTAL_KEYS, MICA_WIRE_HDR_BYTES, MicaProfile, OP_NET, OP_PROBE, cityhash64_8_16,
    generate_partition_keys, make_key_bytes, make_val_bytes, pack_mica_meta, pack_seq_meta,
    partition_id_for_hash, probe_cookie, splitmix64, unpack_mica_meta, unpack_seq_meta,
};
pub use mrv282::{ipv4_checksum};
pub use mrv285::{
    BAR4_RX_CONS_BASE_OFF, BAR4_RX_CONS_STRIDE, RX_PROTO_BATCH_PROD, RX_PROTO_BATCH_PROD_RSS,
    bar4_rx_cons_offset, load_prod_idx, pack_prod_meta_line,
};
pub use mrv290::{
    CTRL_BAR4_SLOTS_CAP, CTRL_BIDIR_CREDIT, CTRL_CARD_RX_PROTO, CTRL_CREDIT_STRIDE,
    CTRL_RX_RING_SLOTS, DEFAULT_CREDIT_STRIDE, RX_CREDIT_GUARD, credit_crossed_stride,
    credit_has_pending, effective_bar4_ring_slots, load_bar4_cons, pack_bar4_cons_line,
    ring_avail_space, ring_has_space,
};
#[cfg(target_arch = "aarch64")]
pub use mrv290::store_u64_nc;

/// Dedicated TCP sync / host control ports for MRV-291.
pub const MRV291_CARD_SYNC_ADDR: &str = "0.0.0.0:7563";
pub const MRV291_HOST_CTRL_PORT: u16 = 7565;

/// Pure Raw Ethernet/IPv4/UDP header length (`14 Eth + 20 IPv4 + 8 UDP`).
pub const RAW_HDR_LEN: usize = 42;
pub const MAX_LANES: usize = 16;
pub const MAX_PEERS: usize = 16;
pub const MAX_SZ_CLS: usize = 4;

/// Deterministic L2/L3/L4 addresses shared between `mercury` (`mrv-raw-client`) and CN106.
pub const SRV_MAC: [u8; 6] = [0x02, 0x91, 0x53, 0x00, 0x00, 0x01];
pub const SRV_IP: [u8; 4] = [10, 10, 100, 2];
pub const MICA_UDP_PORT: u16 = 11212;
pub const MC_UDP_PORT: u16 = 11211;
pub const PROBE_UDP_PORT: u16 = 11213;
/// 8-byte probe magic at UDP payload `[0..8]` (`frame[42..50]`) carried on the actual
/// `app_udp_port` so CN106 RSS 4-tuple `(src_ip, dst_ip, src_port, dst_port)` matches data frames!
pub const PROBE_MAGIC: u64 = 0xFE29_10CA_FE29_10FE;
/// Common client IPv4 address used by all client threads and probes so CN106 RSS depends
/// solely on `(CLI_IP_COMMON, SRV_IP, src_port, app_udp_port)`.
pub const CLI_IP_COMMON: [u8; 4] = [10, 10, 100, 10];
pub const CLI_UDP_PORT_BASE: u16 = 20000;

/// Deterministic reply `src_mac` for client thread `tid` (`0..15`), matching `mercury`'s
/// `ibv_create_flow(IBV_FLOW_SPEC_ETH src_mac)` steering rule verbatim!
#[inline(always)]
pub const fn srv_reply_src_mac(tid: u8) -> [u8; 6] {
    [0x02, 0x91, 0x53, 0x00, 0x00, tid & 0x0f]
}

/// Deterministic client `src_mac` (used as reply `dst_mac`) for client thread `tid`.
#[inline(always)]
pub const fn cli_mac_for_tid(tid: u8) -> [u8; 6] {
    [0x02, 0x91, 0x00, 0x00, 0x00, tid & 0x0f]
}

/// Deterministic client IPv4 address for thread `tid`.
#[inline(always)]
pub const fn cli_ip_for_tid(_tid: u8) -> [u8; 4] {
    CLI_IP_COMMON
}

/// Deterministic client UDP port for thread `tid`.
#[inline(always)]
pub const fn cli_udp_port_for_tid(tid: u8) -> u16 {
    CLI_UDP_PORT_BASE + ((tid & 0x0f) as u16)
}

/// Application IDs exchanged in BAR4 control block.
pub const APP_MICA2: u64 = 1;
pub const APP_MC: u64 = 2;

/// BAR4 control block extensions (`+128 .. +160`, disjoint from MRV-195/279/285/290).
pub const CTRL_APP_TYPE: usize = 2 * 1024 * 1024 + 128;
pub const CTRL_RX_SLOT_SHIFT: usize = 2 * 1024 * 1024 + 136;
pub const CTRL_PROFILE_ID: usize = 2 * 1024 * 1024 + 144;

/// Host `rx_zone` (`8 MiB`) disjoint memory map:
/// - `[0 .. 4 MiB)`           : `16` RX ring lanes x `256 KiB` (`lane << 18`)
/// - `[4 MiB .. 4 MiB + 1K)`  : `RX_META_BASE_OFF_M291` (`16` lanes x `64 B` `prod_idx`)
/// - `[4 MiB + 64K .. +65K)`  : `CREDIT_BASE_OFF_M291` (`16` BAR4 lanes x `64 B` `bar4_cons`)
pub const RX_LANE_SHIFT_BYTES: usize = 18; // 256 KiB per lane
pub const RX_META_BASE_OFF_M291: usize = 4 * 1024 * 1024;
pub const CREDIT_BASE_OFF_M291: usize = 4 * 1024 * 1024 + 64 * 1024;

#[inline(always)]
pub const fn rx_meta_offset_m291(lane: usize) -> usize {
    RX_META_BASE_OFF_M291 + (lane << 6)
}

#[inline(always)]
pub const fn credit_line_offset_m291(bar4_lane: usize) -> usize {
    CREDIT_BASE_OFF_M291 + (bar4_lane << 6)
}

#[inline(always)]
pub const fn rx_ring_offset_m291(
    lane: usize,
    seq_1based: u64,
    slot_mask: usize,
    slot_shift: usize,
) -> usize {
    (lane << RX_LANE_SHIFT_BYTES) | ((((seq_1based.wrapping_sub(1)) as usize) & slot_mask) << slot_shift)
}

/// Default `rx_zone` slot count per lane for a given `slot_shift` (`6 -> 2048`, `7 -> 2048`, `8 -> 1024`).
#[inline(always)]
pub const fn default_rx_slots_for_shift(slot_shift: usize) -> usize {
    let max_in_lane = (1usize << RX_LANE_SHIFT_BYTES) >> slot_shift;
    if max_in_lane > 2048 { 2048 } else { max_in_lane }
}

/// Effective power-of-2 `rx_zone` slot count clamped to lane geometry (`<= 256 KiB / slot_bytes`).
#[inline(always)]
pub const fn effective_rx_slots_m291(requested: usize, slot_shift: usize) -> usize {
    let max_slots = default_rx_slots_for_shift(slot_shift);
    let r = if requested == 0 || requested > max_slots {
        max_slots
    } else if requested < 128 {
        128
    } else {
        requested
    };
    let mut p = 128usize;
    while (p << 1) <= r {
        p <<= 1;
    }
    p
}

/// Safe capacity in `rx_zone` before Card RX backpressure triggers.
#[inline(always)]
pub const fn rx_safe_cap_m291(rx_ring_slots: usize) -> u64 {
    if rx_ring_slots > RX_CREDIT_GUARD {
        (rx_ring_slots - RX_CREDIT_GUARD) as u64
    } else {
        (rx_ring_slots / 2) as u64
    }
}

// =============================================================================
// 1. Aligned Staging Buffers for Zero-Copy `MOVDIR64B`
// =============================================================================

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Aligned64(pub [u8; 64]);
impl Default for Aligned64 {
    fn default() -> Self {
        Self([0u8; 64])
    }
}

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Aligned128(pub [u8; 128]);
impl Default for Aligned128 {
    fn default() -> Self {
        Self([0u8; 128])
    }
}

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Aligned192(pub [u8; 192]);
impl Default for Aligned192 {
    fn default() -> Self {
        Self([0u8; 192])
    }
}

const _: () = assert!(size_of::<Aligned64>() == 64 && align_of::<Aligned64>() == 64);
const _: () = assert!(size_of::<Aligned128>() == 128 && align_of::<Aligned128>() == 64);
const _: () = assert!(size_of::<Aligned192>() == 192 && align_of::<Aligned192>() == 64);

// =============================================================================
// 2. Zero-Writeback Raw-Ethernet BAR4 Tail Word (`w_tail`) & Size Classes
// =============================================================================
//
// `w_tail` (always stored at the last 8 B of the BAR4 slot's tail 64 B line):
//   bits  0..32 : `bar_pos as u32` (monotonic 1-based sequence — wrap-safe for 4B ops!)
//   bits 32..36 : `tid` (client thread ID `0..15`)
//   bits 36..40 : `sz_cls` (card `hdr_iova[tid][sz_cls]` index `0..3`)
//   bits 40..44 : `start_line` (`0, 1, or 2` — payload start = `slot_iova + (start_line << 6)`)
//   bits 44..56 : `pay_len` (exact UDP payload bytes `24..164`)
//   bits 56..64 : `RAW_TAIL_MAGIC` (`0xA5`)

pub const RAW_TAIL_MAGIC: u64 = 0xA5;

#[inline(always)]
pub const fn pack_raw_tail(
    bar_pos: u64,
    tid: u8,
    sz_cls: u8,
    start_line: u8,
    pay_len: u16,
) -> u64 {
    ((bar_pos as u32) as u64)
        | (((tid as u64) & 0xf) << 32)
        | (((sz_cls as u64) & 0xf) << 36)
        | (((start_line as u64) & 0xf) << 40)
        | (((pay_len as u64) & 0xfff) << 44)
        | (RAW_TAIL_MAGIC << 56)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawTail {
    pub seq32: u32,
    pub tid: u8,
    pub sz_cls: u8,
    pub start_line: u8,
    pub pay_len: u16,
}

#[inline(always)]
pub const fn decode_raw_tail(w: u64, expected_bp: u64) -> Option<RawTail> {
    if (w >> 56) != RAW_TAIL_MAGIC || (w as u32) != (expected_bp as u32) {
        return None;
    }
    Some(RawTail {
        seq32: w as u32,
        tid: ((w >> 32) & 0xf) as u8,
        sz_cls: ((w >> 36) & 0xf) as u8,
        start_line: ((w >> 40) & 0xf) as u8,
        pay_len: ((w >> 44) & 0xfff) as u16,
    })
}

/// MICA2 reply UDP payload lengths per `sz_cls`:
/// - `0`: `24 B` (`SET` reply -> `66 B` L2 excl. FCS)
/// - `1`: `32 B` (`tiny GET` reply -> `74 B` L2 excl. FCS)
/// - `2`: `88 B` (`small GET` reply -> `130 B` L2 excl. FCS)
pub const MICA_REP_LENS: [u16; MAX_SZ_CLS] = [24, 32, 88, 24];

/// Memcached reply UDP payload lengths per `sz_cls`:
/// - `0`: `32 B` (`SET` reply -> `74 B` L2 excl. FCS)
/// - `1`: `44 B` (`get8` reply -> `86 B` L2 excl. FCS)
/// - `2`: `164 B` (`get128` reply -> `206 B` L2 excl. FCS)
/// - `3`: `24 B` (error/miss reply -> `66 B` L2 excl. FCS)
pub const MC_REP_LENS: [u16; MAX_SZ_CLS] = [32, 44, 164, 32];

#[inline(always)]
pub const fn mica_sz_cls_for_pay_len(pay_len: usize) -> u8 {
    match pay_len {
        24 => 0,
        32 => 1,
        88 => 2,
        _ => 0,
    }
}

#[inline(always)]
pub const fn mc_sz_cls_for_pay_len(pay_len: usize) -> u8 {
    match pay_len {
        32 => 0,
        44 => 1,
        164 => 2,
        _ => 3,
    }
}

/// Build an exact `42 B` Ethernet + IPv4 + UDP reply header (valid RFC 1071 IPv4 checksum,
/// UDP checksum = 0) with `src_mac = srv_reply_src_mac(tid)` for `mercury` hardware flow steering.
pub fn build_raw_reply_hdr42(tid: u8, src_port: u16, udp_pay_len: u16) -> [u8; RAW_HDR_LEN] {
    let mut h = [0u8; RAW_HDR_LEN];
    h[0..6].copy_from_slice(&cli_mac_for_tid(tid));
    h[6..12].copy_from_slice(&srv_reply_src_mac(tid));
    h[12] = 0x08;
    h[13] = 0x00;

    let ip_tot = 20u16 + 8u16 + udp_pay_len;
    h[14] = 0x45;
    h[15] = 0x00;
    h[16..18].copy_from_slice(&ip_tot.to_be_bytes());
    h[18..20].copy_from_slice(&0x2910u16.to_be_bytes());
    h[20] = 0x40;
    h[21] = 0x00;
    h[22] = 64;
    h[23] = 17; // UDP
    h[24] = 0;
    h[25] = 0;
    h[26..30].copy_from_slice(&SRV_IP);
    h[30..34].copy_from_slice(&cli_ip_for_tid(tid));
    let ip_hdr: &[u8; 20] = h[14..34].try_into().unwrap();
    let csum = ipv4_checksum(ip_hdr);
    h[24..26].copy_from_slice(&csum.to_be_bytes());

    let udp_len = 8u16 + udp_pay_len;
    h[34..36].copy_from_slice(&src_port.to_be_bytes());
    h[36..38].copy_from_slice(&cli_udp_port_for_tid(tid).to_be_bytes());
    h[38..40].copy_from_slice(&udp_len.to_be_bytes());
    h[40] = 0;
    h[41] = 0;
    h
}

// =============================================================================
// 3. Memcached RX Metadata Word (`rx_zone` `[0..8]`)
// =============================================================================

#[inline(always)]
pub const fn pack_mc_rx_meta(mc_len: u16, tid: u8, hw_rss_tag: u32) -> u64 {
    (mc_len as u64) | (((tid as u64) & 0xf) << 16) | ((hw_rss_tag as u64) << 32)
}

#[inline(always)]
pub const fn unpack_mc_rx_meta(meta: u64) -> (usize, u8, u32) {
    let mc_len = (meta & 0xffff) as usize;
    let tid = ((meta >> 16) & 0xf) as u8;
    let rss = (meta >> 32) as u32;
    (mc_len, tid, rss)
}

// =============================================================================
// 4. `fc_mem`-Gated `bar4_cons_head` Math (`NIX_SQB_PREFETCH = 1`, Strict Upper Bound!)
// =============================================================================

/// CN106 `NIX0` SQ hardware prefetch count at idle: subtract strictly `1` (not `2`!)
/// so `fc_in_nix_upper_sg2` stays a strict mathematical upper bound even under `fc_hyst_bits = 1`.
pub const NIX_SQB_PREFETCH: u64 = 1;

/// Live SQBs holding unconsumed SQEs (`raw_used.saturating_sub(NIX_SQB_PREFETCH)`).
#[inline(always)]
pub const fn live_sqbs_strict(raw_used_sqbs: u64) -> u64 {
    raw_used_sqbs.saturating_sub(NIX_SQB_PREFETCH)
}

/// Strict upper bound on `SG2` (`48 B` SQE) packets still in CN106 `NIX0` SQBs / LMT pipeline.
/// On CN106 (`sqes_per_sqb_log2 = 6`, `4096 B` SQB = `63` 64-B WQE slots -> `84` 48-B SG2 SQEs),
/// using `86` SQEs/SQB (`((1 << log2) * 4) / 3 + 1`) + `1` `fc_hyst` SQB + `64` LMT inflight gives
/// `2 * 86 + 64 = 236` at idle (`live = 1`), safely `< 512` for all `H <= 16` BAR4 rings!
#[inline(always)]
pub const fn fc_in_nix_upper_sg2(live_sqbs: u64, sqes_per_sqb_log2: u16) -> u64 {
    let slots64 = 1u64 << (sqes_per_sqb_log2 as u32);
    let sg2_per_sqb = ((slots64 * 4) / 3) + 1;
    (live_sqbs.saturating_add(1))
        .saturating_mul(sg2_per_sqb)
        .saturating_add(64)
}

/// Compute strictly monotonic `NIX0`-safe `bar4_cons_head` for `SG2` TX rings.
#[inline(always)]
pub const fn fc_safe_bar4_cons_sg2(
    tx_submitted: u64,
    raw_used_sqbs: u64,
    sqes_per_sqb_log2: u16,
    prev_published: u64,
) -> u64 {
    let live = live_sqbs_strict(raw_used_sqbs);
    let in_nix = fc_in_nix_upper_sg2(live, sqes_per_sqb_log2);
    let cand = tx_submitted.saturating_sub(in_nix);
    if cand > prev_published { cand } else { prev_published }
}

/// Validate a CN10K Line-1 RX CQE (`w8 = NIX_RX_SG_S`, `w9 = seg1_addr`) for healthy single-seg
/// raw Ethernet frame with length in `[min_len, max_len]`. Returns `Some(pkt_len)` on fast-path hit.
#[inline(always)]
pub const fn cqe_line1_raw_len(w8: u64, w9: u64, min_len: usize, max_len: usize) -> Option<usize> {
    const EXP_TOP: u64 = (4u64 << 60) | (1u64 << 48);
    const MASK_TOP: u64 = (0xfu64 << 60) | (0x3u64 << 48);
    if w9 == 0 || ((w8 ^ EXP_TOP) & MASK_TOP) != 0 {
        return None;
    }
    let len = (w8 & 0xffff) as usize;
    if len >= min_len && len <= max_len {
        Some(len)
    } else {
        None
    }
}

/// Host-side local L3 load of `prod_idx` from `rx_meta[lane]` (`RX_META_BASE_OFF_M291`).
#[inline(always)]
pub unsafe fn load_prod_idx_m291(rx_zone_ptr: *const u8, lane: usize) -> u64 {
    unsafe { (*rx_zone_ptr.add(rx_meta_offset_m291(lane)).cast::<AtomicU64>()).load(Ordering::Acquire) }
}

/// Host-side local L3 load of `bar4_cons_head` (`CREDIT_BASE_OFF_M291`).
#[inline(always)]
pub unsafe fn load_bar4_cons_m291(rx_zone_ptr: *const u8, bar4_lane: usize) -> u64 {
    unsafe { load_bar4_cons(rx_zone_ptr.add(credit_line_offset_m291(bar4_lane))) }
}

// =============================================================================
// 5. x86_64 Zero-Copy MICA2 FFI Extension (`mrv281_mica2_process_batch_zc`)
// =============================================================================

#[cfg(target_arch = "x86_64")]
pub mod mica_ffi {
    use std::ffi::c_void;
    pub use mrv281::ffi::{
        Mica2BatchStats, mrv281_mica2_bind_thread, mrv281_mica2_cityhash64, mrv281_mica2_create,
        mrv281_mica2_destroy, mrv281_mica2_mem_bytes, mrv281_mica2_owner_worker,
        mrv281_mica2_partition_id, mrv281_mica2_populate_one, mrv281_mica2_used_hugetlb,
        mrv281_mica2_verify_one,
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Mica2ZcReq {
        pub op: u8,
        pub result: u8,
        pub key_len: u8,
        pub val_len: u8,
        pub out_cap: u32,
        pub key_hash: u64,
        pub key: *const u8,
        pub val: *const u8,
        pub out_val: *mut u8,
    }

    impl Default for Mica2ZcReq {
        fn default() -> Self {
            Self {
                op: 0,
                result: 0,
                key_len: 0,
                val_len: 0,
                out_cap: 0,
                key_hash: 0,
                key: std::ptr::null(),
                val: std::ptr::null(),
                out_val: std::ptr::null_mut(),
            }
        }
    }

    unsafe extern "C" {
        pub fn mrv281_mica2_process_batch_zc(
            ctx: *mut c_void,
            reqs: *mut Mica2ZcReq,
            n_reqs: usize,
            st: *mut Mica2BatchStats,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_tail_pack_decode_exact() {
        for tid in 0u8..16 {
            for cls in 0u8..4 {
                for sl in 0u8..3 {
                    let bp = 0x1_0000_0000u64 + ((tid as u64) * 97) + 1;
                    let plen = MC_REP_LENS[cls as usize];
                    let w = pack_raw_tail(bp, tid, cls, sl, plen);
                    let d = decode_raw_tail(w, bp).expect("valid tail");
                    assert_eq!(d.tid, tid);
                    assert_eq!(d.sz_cls, cls);
                    assert_eq!(d.start_line, sl);
                    assert_eq!(d.pay_len, plen);
                    assert!(decode_raw_tail(w, bp + 1).is_none());
                    assert!(decode_raw_tail(w ^ (1u64 << 60), bp).is_none());
                }
            }
        }
    }

    #[test]
    fn raw_reply_hdr42_valid_ipv4_checksum_and_macs() {
        for tid in 0u8..16 {
            for &plen in &[24u16, 32, 44, 88, 164] {
                let h = build_raw_reply_hdr42(tid, MICA_UDP_PORT, plen);
                assert_eq!(&h[0..6], &cli_mac_for_tid(tid));
                assert_eq!(&h[6..12], &srv_reply_src_mac(tid));
                assert_eq!(&h[12..14], &[0x08, 0x00]);
                assert_eq!(h[23], 17);
                assert_eq!(ipv4_checksum(h[14..34].try_into().unwrap()), 0);
                let udp_len = u16::from_be_bytes([h[38], h[39]]);
                assert_eq!(udp_len, 8 + plen);
            }
        }
    }

    #[test]
    fn fc_safe_sg2_strict_prefetch_one_algebra() {
        // At idle raw_used = 2 -> live = 1 -> in_nix = 2 * 86 + 64 = 236 (< 512!)
        assert_eq!(live_sqbs_strict(2), 1);
        assert_eq!(fc_in_nix_upper_sg2(1, 6), 236);
        assert_eq!(fc_safe_bar4_cons_sg2(200, 2, 6, 0), 0);
        assert_eq!(fc_safe_bar4_cons_sg2(500, 2, 6, 0), 264);
        // Strictly monotonic even if used_sqbs spikes temporarily!
        assert_eq!(fc_safe_bar4_cons_sg2(510, 5, 6, 264), 264);
    }

    #[test]
    fn rx_zone_disjoint_all_16_lanes() {
        for shift in [6usize, 7, 8] {
            let slots = default_rx_slots_for_shift(shift);
            let mask = slots - 1;
            let last_end = rx_ring_offset_m291(MAX_LANES - 1, slots as u64, mask, shift) + (1 << shift);
            assert!(last_end <= RX_META_BASE_OFF_M291);
        }
        assert!(rx_meta_offset_m291(MAX_LANES - 1) + 64 <= CREDIT_BASE_OFF_M291);
        assert!(credit_line_offset_m291(MAX_LANES - 1) + 64 <= mrv195::RX_ZONE_BYTES);
    }

    #[test]
    fn cqe_line1_raw_len_accepts_all_app_sizes() {
        let mk = |len: u16| (4u64 << 60) | (1u64 << 48) | (len as u64);
        assert_eq!(cqe_line1_raw_len(mk(74), 0x1000, 60, 256), Some(74));
        assert_eq!(cqe_line1_raw_len(mk(226), 0x1000, 60, 256), Some(226));
        assert_eq!(cqe_line1_raw_len(mk(226), 0, 60, 256), None);
        assert_eq!(cqe_line1_raw_len((4u64 << 60) | (2u64 << 48) | 74, 0x1000, 60, 256), None);
    }
}
