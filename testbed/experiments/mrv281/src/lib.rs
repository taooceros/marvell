//! MRV-281: Faithful OSDI '23 Ensō §7.3.3 Unmodified Upstream MICA2 KV Store
//! (`github.com/efficient/mica2`, commit `d54007c`, `git diff == 0`).
//!
//! Shared wire format, exact CityHash64 (8 B & 16 B), deterministic collision-free
//! 16-partition EREW keyset (`1,048,576` keys), tear-proof nonlinear SplitMix
//! `PEM0 WC` RX & `MT_NORMAL_NC` BAR4 sealing, and x86_64 FFI bindings to the
//! thin C++ adapter (`testbed/mica2-adapter/`).

use mrv195::SEQ_MASK;
use std::collections::HashSet;

/// Dedicated TCP control/sync ports for MRV-281 binaries.
pub const MICA_HOST_CTRL_PORT: u16 = 7553;
pub const MICA_CARD_SYNC_ADDR: &str = "0.0.0.0:7552";

/// Fixed EREW partition count across `H in {1, 2, 4, 8}` (`16 % H == 0`; matches Ensō `2 * H` at `H = 8`).
pub const MICA_PARTITIONS: usize = 16;
/// Keys per partition (`16 * 65,536 = 1,048,576` = 1 M keys; 160 MiB `tiny` / 288 MiB `small`).
pub const MICA_KEYS_PER_PART: usize = 65_536;
pub const MICA_TOTAL_KEYS: usize = MICA_PARTITIONS * MICA_KEYS_PER_PART;
/// 3x item_count capacity so 15-way buckets average ~3.5 items (`num_buckets = 16,384`).
pub const MICA_TOTAL_ITEM_CAP: u64 = (MICA_TOTAL_KEYS as u64) * 3;
pub const MICA_BUCKETS_PER_PART: usize = 16_384;
pub const MICA_BUCKET_MASK: usize = MICA_BUCKETS_PER_PART - 1;

/// Wire opcodes in `seq_meta` bits `56..63`.
pub const OP_NET: u8 = 3;
pub const OP_PROBE: u8 = 4;

/// MICA2 operation codes matching `mrv281_mica2_adapter.h`.
pub const MICA_OP_GET: u8 = 1;
pub const MICA_OP_SET: u8 = 2;

/// Upstream `::mica::table::Result` values.
pub const MICA_RES_SUCCESS: u8 = 0;
pub const MICA_RES_NOT_FOUND: u8 = 4;
pub const MICA_RES_REJECTED: u8 = 5;

/// Wire header size (24 B, exact match to upstream `mica::datagram::RequestHeader`).
pub const MICA_WIRE_HDR_BYTES: usize = 24;

/// RoCEv2 reply lengths (including 4 B ICRC) and corresponding `hdr_mz` size classes.
pub const MICA_TX_LEN_SET_REP: u16 = 28;        // 24 B hdr + 4 B ICRC
pub const MICA_TX_LEN_TINY_GET_REP: u16 = 36;   // 24 B hdr + 8 B val + 4 B ICRC
pub const MICA_TX_LEN_SMALL_GET_REP: u16 = 92;  // 24 B hdr + 64 B val + 4 B ICRC
pub const MICA_HDR_CLASSES: usize = 3;

/// SDP payload & `rx_poll_tail_off` geometry (`tiny`: 64 B -> 112 B frame; `small`: 128 B -> 176 B frame).
pub const MICA_TINY_SDP_PAY_BYTES: usize = 64;
pub const MICA_TINY_SDP_POLL_TAIL_OFF: usize = mrv195::SDP_HDR_LEN + 56; // 104
pub const MICA_SMALL_SDP_PAY_BYTES: usize = 128;
pub const MICA_SMALL_SDP_POLL_TAIL_OFF: usize = mrv195::SDP_HDR_LEN + 120; // 168

/// Decoupled host RX ring slot geometry in `rx_zone[0 .. 2 MiB)` (`2048 x 128 B` for `k <= 8`).
pub const MICA_RX_SLOT_BYTES: usize = 128;

#[inline(always)]
pub const fn sz_cls_for_tx_len(tx_len: u16) -> usize {
    match tx_len {
        MICA_TX_LEN_SET_REP => 0,
        MICA_TX_LEN_TINY_GET_REP => 1,
        MICA_TX_LEN_SMALL_GET_REP => 2,
        _ => 0,
    }
}

#[inline(always)]
pub const fn pay_len_for_sz_cls(sz_cls: usize) -> usize {
    match sz_cls {
        0 => 24,
        1 => 32,
        2 => 88,
        _ => 24,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicaProfile {
    Tiny,
    Small,
}

impl MicaProfile {
    pub const fn name(self) -> &'static str {
        match self {
            MicaProfile::Tiny => "tiny",
            MicaProfile::Small => "small",
        }
    }

    pub const fn key_len(self) -> usize {
        match self {
            MicaProfile::Tiny => 8,
            MicaProfile::Small => 16,
        }
    }

    pub const fn val_len(self) -> usize {
        match self {
            MicaProfile::Tiny => 8,
            MicaProfile::Small => 64,
        }
    }

    /// Total `CircularLog` pool bytes across all 16 partitions (sized so working set < 0.5 * pool_size).
    pub const fn pool_total_bytes(self) -> u64 {
        match self {
            // 16 parts x 8 MiB = 128 MiB (+ 32 MiB buckets = 160 MiB; 2.5/8.0 = 31.3% < 50% mth_threshold)
            MicaProfile::Tiny => (MICA_PARTITIONS as u64) * 8 * 1024 * 1024,
            // 16 parts x 16 MiB = 256 MiB (+ 32 MiB buckets = 288 MiB; 6.5/16.0 = 40.6% < 50% mth_threshold)
            MicaProfile::Small => (MICA_PARTITIONS as u64) * 16 * 1024 * 1024,
        }
    }

    /// Number of 64 B lines in each 128 B ZC BAR4 slot (`1` -> tail_off=56, `2` -> tail_off=120).
    pub const fn zc_lines(self) -> usize {
        match self {
            MicaProfile::Tiny => 1,
            MicaProfile::Small => 2,
        }
    }

    pub const fn sdp_pay_bytes(self) -> usize {
        match self {
            MicaProfile::Tiny => MICA_TINY_SDP_PAY_BYTES,
            MicaProfile::Small => MICA_SMALL_SDP_PAY_BYTES,
        }
    }

    pub const fn sdp_poll_tail_off(self) -> usize {
        match self {
            MicaProfile::Tiny => MICA_TINY_SDP_POLL_TAIL_OFF,
            MicaProfile::Small => MICA_SMALL_SDP_POLL_TAIL_OFF,
        }
    }
}

// =============================================================================
// 1. Exact Upstream CityHash64 (8 B & 16 B) + Deterministic Collision-Free Keygen
// =============================================================================

const CITY_K2: u64 = 0x9ae1_6a3b_2f90_404f;
const KEY_HI_SEED: u64 = 0x1234_5678_9abc_def0;

#[inline(always)]
pub const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Bit-exact match to upstream `::mica::util::hash` (`CityHash64`) for `8 <= len <= 16`.
#[inline(always)]
pub fn cityhash64_8_16(key: &[u8]) -> u64 {
    debug_assert!(key.len() >= 8 && key.len() <= 16);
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

/// Build deterministic 8 B (`tiny`) or 16 B (`small`) key bytes for candidate ID `cand`.
#[inline(always)]
pub fn make_key_bytes(cand: u64, key_len: usize, out: &mut [u8]) {
    out[0..8].copy_from_slice(&cand.to_le_bytes());
    if key_len == 16 {
        out[8..16].copy_from_slice(&splitmix64(cand ^ KEY_HI_SEED).to_le_bytes());
    }
}

/// Build deterministic 8 B (`tiny`) or 64 B (`small`) value bytes for `(cand, ver)`.
#[inline(always)]
pub fn make_val_bytes(cand: u64, ver: u32, val_len: usize, out: &mut [u8]) {
    let base = cand ^ ((ver as u64) << 32);
    let n_words = val_len / 8;
    for i in 0..n_words {
        let w = splitmix64(base ^ ((i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
        out[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
    }
}

/// Upstream `LTable::calc_tag(key_hash)` (`ltable_impl/item.h:24`).
#[inline(always)]
pub const fn ltable_tag(key_hash: u64) -> u16 {
    let t = (key_hash & 0xffff) as u16;
    if t == 0 { 1 } else { t }
}

/// Upstream `Partitions::get_partition_id(key_hash)` (`partitions_impl/info.h:175`).
#[inline(always)]
pub const fn partition_id_for_hash(key_hash: u64) -> usize {
    ((key_hash >> 48) as usize) % MICA_PARTITIONS
}

/// Deterministic zero-collision 16-partition keyset (`16 x keys_per_part` keys).
/// Identical output on `saturn` and `mercury` in ~25 ms so `BasicLossyLTableConfig`
/// (`kEviction=true, kBucketSize=15`) experiences 0 `(bucket, 16-bit tag)` ghost evictions
/// and 0 >15-way bucket overflows.
pub fn generate_partition_keys(key_len: usize, keys_per_part: usize) -> Vec<Vec<(u64, u64)>> {
    let mut parts: Vec<Vec<(u64, u64)>> =
        (0..MICA_PARTITIONS).map(|_| Vec::with_capacity(keys_per_part)).collect();
    let mut seen_bt: Vec<HashSet<u32>> =
        (0..MICA_PARTITIONS).map(|_| HashSet::with_capacity(keys_per_part + 1024)).collect();
    let mut bucket_fill: Vec<Vec<u8>> =
        (0..MICA_PARTITIONS).map(|_| vec![0u8; MICA_BUCKETS_PER_PART]).collect();

    let mut remaining = MICA_PARTITIONS;
    let mut kbuf = [0u8; 16];
    let mut cand = 1u64;
    while remaining > 0 {
        make_key_bytes(cand, key_len, &mut kbuf[..key_len]);
        let h = cityhash64_8_16(&kbuf[..key_len]);
        let p = partition_id_for_hash(h);
        if parts[p].len() < keys_per_part {
            let b = ((h >> 16) as usize) & MICA_BUCKET_MASK;
            let tag = ltable_tag(h);
            let bt = ((b as u32) << 16) | (tag as u32);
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

// =============================================================================
// 2. Wire Metadata Helpers & Decoupled RX Ring Offset
// =============================================================================

#[inline(always)]
pub const fn pack_seq_meta(rpc_seq: u64, wire_op: u8) -> u64 {
    (rpc_seq & SEQ_MASK) | ((wire_op as u64) << 56)
}

#[inline(always)]
pub const fn unpack_seq_meta(meta: u64) -> (u64, u8) {
    (meta & SEQ_MASK, (meta >> 56) as u8)
}

#[inline(always)]
pub const fn pack_mica_meta(mica_op: u8, status: u8, key_len: u8, val_len: u8, tag32: u32) -> u64 {
    (mica_op as u64)
        | ((status as u64) << 8)
        | ((key_len as u64) << 16)
        | ((val_len as u64) << 24)
        | ((tag32 as u64) << 32)
}

#[inline(always)]
pub const fn unpack_mica_meta(m: u64) -> (u8, u8, u8, u8, u32) {
    (
        (m & 0xff) as u8,
        ((m >> 8) & 0xff) as u8,
        ((m >> 16) & 0xff) as u8,
        ((m >> 24) & 0xff) as u8,
        (m >> 32) as u32,
    )
}

#[inline(always)]
pub const fn probe_cookie(rpc_seq: u64) -> u64 {
    rpc_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x55aa_55aa_0f0f_f0f0
}

/// Host `rx_zone` sub-ring offset inside `rx_zone[2 MiB .. 4 MiB)` (`2048 x 128 B` per lane for `k <= 8`).
/// Placed at `[2 MiB .. 4 MiB)` (unused `LARGE_RX_OFF` area) so `[1 MiB .. 2 MiB)` (`CREDIT_OFF`)
/// and `[6 MiB .. 6 MiB + 1 KiB)` (`PEER_TABLE_OFF`) remain 100% disjoint.
#[inline(always)]
pub const fn rx_ring_offset_m281(lane: usize, rx_seq: u64, k_rx_lanes: usize) -> usize {
    let slots = if k_rx_lanes <= 8 { 2048usize } else { 1024usize };
    let lane_bytes = slots * MICA_RX_SLOT_BYTES;
    let idx = ((rx_seq - 1) as usize) & (slots - 1);
    2 * 1024 * 1024 + lane * lane_bytes + idx * MICA_RX_SLOT_BYTES
}

// =============================================================================
// 3. Tear-Proof Nonlinear SplitMix RX & Non-ZC BAR4 Cell Sealing (MRV-280 Rule)
// =============================================================================

#[inline(always)]
pub const fn mix64(x: u64) -> u64 {
    let z = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let z = (z ^ (z >> 30)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Full 64-bit nonlinear tag over `w[0..6]` (48 B) mixed with `rx_seq`.
#[inline(always)]
pub const fn rx_line0_tag(w: &[u64; 6], rx_seq: u64) -> u64 {
    let mut h = rx_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xa5a5_5a5a_f0f0_0f0f;
    h = (h ^ w[0]).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h.rotate_left(17) ^ w[1]).wrapping_mul(0x94d0_49bb_1331_11eb);
    h = (h.rotate_left(23) ^ w[2]).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h.rotate_left(13) ^ w[3]).wrapping_mul(0x94d0_49bb_1331_11eb);
    h = (h.rotate_left(29) ^ w[4]).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h.rotate_left(19) ^ w[5]).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Full 64-bit nonlinear tag over `w[0..7]` (56 B) mixed with `seq` (used for RX Cell 1 & BAR4 cells).
#[inline(always)]
pub const fn cell56_tag(w: &[u64; 7], seq: u64) -> u64 {
    let mut h = seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5a5a_a5a5_0f0f_f0f0;
    h = (h ^ w[0]).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h.rotate_left(17) ^ w[1]).wrapping_mul(0x94d0_49bb_1331_11eb);
    h = (h.rotate_left(23) ^ w[2]).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h.rotate_left(13) ^ w[3]).wrapping_mul(0x94d0_49bb_1331_11eb);
    h = (h.rotate_left(29) ^ w[4]).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h.rotate_left(19) ^ w[5]).wrapping_mul(0x94d0_49bb_1331_11eb);
    h = (h.rotate_left(11) ^ w[6]).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^ (h >> 31)
}

/// Pack incoming MICA2 wire request (`32`, `40`, or `104 B`) into 1 or 2 tear-proof `64 B` RX cells.
/// Returns `(cell0, Option<cell1>)`. Caller writes `cell1` BEFORE `cell0` via `PEM0 WC`.
#[inline(always)]
pub fn pack_mica_rx_cells(pay: &[u8], rx_seq: u64) -> ([u64; 8], Option<[u64; 8]>) {
    let mut c0_bytes = [0u8; 48];
    let n0 = pay.len().min(48);
    c0_bytes[..n0].copy_from_slice(&pay[..n0]);
    let mut w0_6 = [0u64; 6];
    for i in 0..6 {
        w0_6[i] = u64::from_le_bytes(c0_bytes[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    let tag0 = rx_line0_tag(&w0_6, rx_seq);
    let c0 = [w0_6[0], w0_6[1], w0_6[2], w0_6[3], w0_6[4], w0_6[5], tag0, rx_seq];

    if pay.len() <= 48 {
        return (c0, None);
    }

    let mut c1_bytes = [0u8; 56];
    let n1 = (pay.len() - 48).min(56);
    c1_bytes[..n1].copy_from_slice(&pay[48..48 + n1]);
    let mut w1_7 = [0u64; 7];
    for i in 0..7 {
        w1_7[i] = u64::from_le_bytes(c1_bytes[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    let tag1 = cell56_tag(&w1_7, rx_seq);
    let c1 = [w1_7[0], w1_7[1], w1_7[2], w1_7[3], w1_7[4], w1_7[5], w1_7[6], tag1];
    (c0, Some(c1))
}

#[derive(Clone, Copy)]
pub enum RxSlotPoll {
    Empty,
    Torn,
    Ready { len: usize, buf: [u8; 104] },
}

/// Tear-proof host polling of a `128 B` `PEM0 WC` MICA2 RX slot on `saturn`.
#[inline(always)]
pub unsafe fn poll_mica_rx_slot(ptr: *const u8, expected_seq: u64) -> RxSlotPoll {
    use std::sync::atomic::{AtomicU64, Ordering};
    let p0 = ptr.cast::<AtomicU64>();
    let seq = unsafe { (*p0.add(7)).load(Ordering::Acquire) };
    if seq != expected_seq {
        return RxSlotPoll::Empty;
    }
    let mut w0 = [0u64; 6];
    for i in 0..6 {
        w0[i] = unsafe { (*p0.add(i)).load(Ordering::Relaxed) };
    }
    let tag0 = unsafe { (*p0.add(6)).load(Ordering::Relaxed) };
    if tag0 != rx_line0_tag(&w0, expected_seq) {
        return RxSlotPoll::Torn;
    }

    let (mica_op, _status, key_len, val_len, _tag32) = unpack_mica_meta(w0[1]);
    let req_len = MICA_WIRE_HDR_BYTES + (key_len as usize) + if mica_op == MICA_OP_SET { val_len as usize } else { 0 };
    if req_len > 104 {
        return RxSlotPoll::Torn;
    }

    let mut buf = [0u8; 104];
    for i in 0..6 {
        buf[i * 8..(i + 1) * 8].copy_from_slice(&w0[i].to_le_bytes());
    }
    if req_len > 48 {
        let p1 = unsafe { ptr.add(64) }.cast::<AtomicU64>();
        let tag1 = unsafe { (*p1.add(7)).load(Ordering::Acquire) };
        let mut w1 = [0u64; 7];
        for i in 0..7 {
            w1[i] = unsafe { (*p1.add(i)).load(Ordering::Relaxed) };
        }
        if tag1 != cell56_tag(&w1, expected_seq) {
            return RxSlotPoll::Torn;
        }
        for i in 0..7 {
            buf[48 + i * 8..48 + (i + 1) * 8].copy_from_slice(&w1[i].to_le_bytes());
        }
    }
    RxSlotPoll::Ready { len: req_len, buf }
}

/// Pack metadata word `w[6]` for non-ZC BAR4 `Cell 0` (`nc_mrv272` / `wb_lmt`):
/// bits `0..8` = `n_cells (1 or 2)`, bits `8..16` = `rep_len (24, 32, or 88)`,
/// bits `16..24` = `tid (0..15)`, bits `32..64` = `bar_pos as u32`.
#[inline(always)]
pub const fn pack_bar4_meta(n_cells: u8, rep_len: u8, tid: u8, bar_pos: u64) -> u64 {
    (n_cells as u64)
        | ((rep_len as u64) << 8)
        | ((tid as u64) << 16)
        | ((bar_pos & 0xffff_ffff) << 32)
}

#[inline(always)]
pub const fn unpack_bar4_meta(m: u64) -> (u8, u8, u8, u32) {
    (
        (m & 0xff) as u8,
        ((m >> 8) & 0xff) as u8,
        ((m >> 16) & 0xff) as u8,
        (m >> 32) as u32,
    )
}

/// Pack MICA2 wire reply (`24`, `32`, or `88 B`) into 1 or 2 tear-proof `64 B` non-ZC BAR4 cells.
/// Returns `(cell0, Option<cell1>)`. Caller emits `cell1` (at `bar_pos + 1`) BEFORE `cell0` (`bar_pos`).
#[inline(always)]
pub fn pack_mica_bar4_cells(rep: &[u8], tid: u8, bar_pos: u64) -> ([u64; 8], Option<[u64; 8]>) {
    let n_cells: u8 = if rep.len() <= 48 { 1 } else { 2 };
    let mut b0 = [0u8; 48];
    let n0 = rep.len().min(48);
    b0[..n0].copy_from_slice(&rep[..n0]);
    let mut w0_7 = [0u64; 7];
    for i in 0..6 {
        w0_7[i] = u64::from_le_bytes(b0[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    w0_7[6] = pack_bar4_meta(n_cells, rep.len() as u8, tid, bar_pos);
    let tag0 = cell56_tag(&w0_7, bar_pos);
    let c0 = [w0_7[0], w0_7[1], w0_7[2], w0_7[3], w0_7[4], w0_7[5], w0_7[6], tag0];

    if n_cells == 1 {
        return (c0, None);
    }

    let mut b1 = [0u8; 48];
    let n1 = (rep.len() - 48).min(48);
    b1[..n1].copy_from_slice(&rep[48..48 + n1]);
    let mut w1_7 = [0u64; 7];
    for i in 0..6 {
        w1_7[i] = u64::from_le_bytes(b1[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    w1_7[6] = bar_pos + 1;
    let tag1 = cell56_tag(&w1_7, bar_pos + 1);
    let c1 = [w1_7[0], w1_7[1], w1_7[2], w1_7[3], w1_7[4], w1_7[5], w1_7[6], tag1];
    (c0, Some(c1))
}

#[inline(always)]
pub const fn verify_bar4_cell0(w: &[u64; 8], bar_pos: u64) -> bool {
    let (_, _, _, bp32) = unpack_bar4_meta(w[6]);
    if bp32 != (bar_pos as u32) {
        return false;
    }
    let w7 = [w[0], w[1], w[2], w[3], w[4], w[5], w[6]];
    w[7] == cell56_tag(&w7, bar_pos)
}

#[inline(always)]
pub const fn verify_bar4_cell1(w: &[u64; 8], bar_pos: u64) -> bool {
    if w[6] != bar_pos {
        return false;
    }
    let w7 = [w[0], w[1], w[2], w[3], w[4], w[5], w[6]];
    w[7] == cell56_tag(&w7, bar_pos)
}

// =============================================================================
// 4. x86_64 FFI Bindings to Unmodified Upstream MICA2 C++ Adapter
// =============================================================================

#[cfg(target_arch = "x86_64")]
pub mod ffi {
    use std::ffi::c_void;

    #[repr(C, align(64))]
    #[derive(Clone, Copy)]
    pub struct Mica2Req {
        pub op: u8,
        pub result: u8,
        pub key_len: u8,
        pub val_len: u8,
        pub reserved: u32,
        pub key_hash: u64,
        pub key: [u8; 32],
        pub val: [u8; 128],
    }

    impl Default for Mica2Req {
        fn default() -> Self {
            Self {
                op: 0,
                result: 0,
                key_len: 0,
                val_len: 0,
                reserved: 0,
                key_hash: 0,
                key: [0u8; 32],
                val: [0u8; 128],
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug)]
    pub struct Mica2BatchStats {
        pub get_hits: u64,
        pub get_misses: u64,
        pub set_ok: u64,
        pub set_err: u64,
        pub rejected: u64,
    }

    unsafe extern "C" {
        pub fn mrv281_mica2_cityhash64(key: *const u8, key_len: usize) -> u64;
        pub fn mrv281_mica2_create(
            lcores: *const u16,
            n_lcores: usize,
            partition_count: u16,
            total_size_bytes: u64,
            total_item_count: u64,
            stage_gap: u8,
            use_hugetlb: i32,
        ) -> *mut c_void;
        pub fn mrv281_mica2_destroy(ctx: *mut c_void);
        pub fn mrv281_mica2_bind_thread(lcore_id: u16);
        pub fn mrv281_mica2_partition_id(ctx: *const c_void, key_hash: u64) -> u16;
        pub fn mrv281_mica2_owner_worker(ctx: *const c_void, key_hash: u64) -> u16;
        pub fn mrv281_mica2_populate_one(
            ctx: *mut c_void,
            key_hash: u64,
            key: *const u8,
            key_len: usize,
            val: *const u8,
            val_len: usize,
        ) -> u8;
        pub fn mrv281_mica2_verify_one(
            ctx: *const c_void,
            key_hash: u64,
            key: *const u8,
            key_len: usize,
            expected_val: *const u8,
            val_len: usize,
        ) -> i32;
        pub fn mrv281_mica2_process_batch(
            ctx: *mut c_void,
            reqs: *mut Mica2Req,
            n_reqs: usize,
            st: *mut Mica2BatchStats,
        );
        pub fn mrv281_mica2_mem_bytes(ctx: *const c_void) -> u64;
        pub fn mrv281_mica2_used_hugetlb(ctx: *const c_void) -> i32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rx_and_bar4_nonlinear_tags_catch_single_and_double_bit_tears() {
        let mut req_tiny = [0u8; 40];
        req_tiny[0..8].copy_from_slice(&pack_seq_meta(12345, OP_NET).to_le_bytes());
        req_tiny[8..16].copy_from_slice(&pack_mica_meta(MICA_OP_SET, 0, 8, 8, 0xabcd).to_le_bytes());
        req_tiny[16..24].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        req_tiny[24..32].copy_from_slice(&99u64.to_le_bytes());
        req_tiny[32..40].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());

        let (c0, c1) = pack_mica_rx_cells(&req_tiny, 77);
        assert!(c1.is_none());
        let mut slot = [0u64; 16];
        slot[0..8].copy_from_slice(&c0);
        match unsafe { poll_mica_rx_slot(slot.as_ptr().cast::<u8>(), 77) } {
            RxSlotPoll::Ready { len, buf } => {
                assert_eq!(len, 40);
                assert_eq!(&buf[..40], &req_tiny);
            }
            _ => panic!("expected Ready"),
        }
        // Flip 2 bits in q0 (exact MRV-280 cancellation test!)
        slot[0] ^= 1u64 << 32;
        slot[1] ^= 1u64 << 24;
        assert!(matches!(unsafe { poll_mica_rx_slot(slot.as_ptr().cast::<u8>(), 77) }, RxSlotPoll::Torn));

        // Test 104 B small SET (2 cells)
        let mut req_small = [0u8; 104];
        req_small[0..8].copy_from_slice(&pack_seq_meta(999, OP_NET).to_le_bytes());
        req_small[8..16].copy_from_slice(&pack_mica_meta(MICA_OP_SET, 0, 16, 64, 7).to_le_bytes());
        for i in 16..104 {
            req_small[i] = (i as u8).wrapping_mul(37);
        }
        let (sc0, sc1) = pack_mica_rx_cells(&req_small, 42);
        let sc1 = sc1.expect("small SET must emit Cell 1");
        slot[0..8].copy_from_slice(&sc0);
        slot[8..16].copy_from_slice(&sc1);
        match unsafe { poll_mica_rx_slot(slot.as_ptr().cast::<u8>(), 42) } {
            RxSlotPoll::Ready { len, buf } => {
                assert_eq!(len, 104);
                assert_eq!(&buf[..104], &req_small);
            }
            _ => panic!("expected Ready for 104 B small SET"),
        }
        // Corrupt 1 bit in Cell 1 -> must detect Torn!
        slot[10] ^= 1u64 << 5;
        assert!(matches!(unsafe { poll_mica_rx_slot(slot.as_ptr().cast::<u8>(), 42) }, RxSlotPoll::Torn));

        // Test BAR4 2-cell small GET reply (88 B)
        let mut rep88 = [0u8; 88];
        for i in 0..88 {
            rep88[i] = (i as u8).wrapping_mul(13).wrapping_add(5);
        }
        let (bc0, bc1) = pack_mica_bar4_cells(&rep88, 5, 100);
        let bc1 = bc1.expect("88 B reply must emit 2 BAR4 cells");
        assert!(verify_bar4_cell0(&bc0, 100));
        assert!(verify_bar4_cell1(&bc1, 101));
        assert!(!verify_bar4_cell0(&bc0, 101));
        let mut bad0 = bc0;
        bad0[0] ^= 1u64 << 32;
        bad0[1] ^= 1u64 << 24;
        assert!(!verify_bar4_cell0(&bad0, 100));

        // Verify rx_ring_offset_m281 stays strictly within [2 MiB .. 4 MiB) for all lane counts.
        for k in [1usize, 2, 4, 8, 16] {
            for lane in 0..k {
                for seq in [1u64, 2, 1024, 2048, 4097] {
                    let off = rx_ring_offset_m281(lane, seq, k);
                    assert!(off >= 2 * 1024 * 1024 && off + MICA_RX_SLOT_BYTES <= 4 * 1024 * 1024);
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn upstream_mica2_cityhash_and_get_set_roundtrip() {
        let mut k8 = [0u8; 8];
        let mut k16 = [0u8; 16];
        for c in 0u64..10_000 {
            make_key_bytes(c, 8, &mut k8);
            assert_eq!(cityhash64_8_16(&k8), unsafe { ffi::mrv281_mica2_cityhash64(k8.as_ptr(), 8) });
            make_key_bytes(c, 16, &mut k16);
            assert_eq!(cityhash64_8_16(&k16), unsafe { ffi::mrv281_mica2_cityhash64(k16.as_ptr(), 16) });
        }

        // End-to-end upstream MICA2 Partitions::process roundtrip on both tiny (8+8) and small (16+64)
        for prof in [MicaProfile::Tiny, MicaProfile::Small] {
            let klen = prof.key_len();
            let vlen = prof.val_len();
            let parts = generate_partition_keys(klen, 256);
            let lcores = [0u16];
            let ctx = unsafe {
                ffi::mrv281_mica2_create(
                    lcores.as_ptr(),
                    1,
                    MICA_PARTITIONS as u16,
                    (MICA_PARTITIONS as u64) * 2 * 1024 * 1024,
                    (MICA_PARTITIONS * 256 * 3) as u64,
                    2,
                    0, // non-hugetlb safe for unit tests on Socket 0
                )
            };
            assert!(!ctx.is_null());
            unsafe { ffi::mrv281_mica2_bind_thread(0) };

            let mut kbuf = [0u8; 16];
            let mut vbuf = [0u8; 64];
            for (p, keys) in parts.iter().enumerate() {
                for &(cand, h) in keys {
                    assert_eq!(unsafe { ffi::mrv281_mica2_partition_id(ctx, h) } as usize, p);
                    make_key_bytes(cand, klen, &mut kbuf[..klen]);
                    make_val_bytes(cand, 1, vlen, &mut vbuf[..vlen]);
                    let res = unsafe {
                        ffi::mrv281_mica2_populate_one(ctx, h, kbuf.as_ptr(), klen, vbuf.as_ptr(), vlen)
                    };
                    assert_eq!(res, MICA_RES_SUCCESS);
                }
            }
            for keys in &parts {
                for &(cand, h) in keys {
                    make_key_bytes(cand, klen, &mut kbuf[..klen]);
                    make_val_bytes(cand, 1, vlen, &mut vbuf[..vlen]);
                    assert_eq!(
                        unsafe { ffi::mrv281_mica2_verify_one(ctx, h, kbuf.as_ptr(), klen, vbuf.as_ptr(), vlen) },
                        1
                    );
                }
            }

            // Execute a batch of 16 SETs (ver=2) followed by 16 GETs verifying exact updated bytes!
            let mut reqs = [ffi::Mica2Req::default(); 16];
            let mut st = ffi::Mica2BatchStats::default();
            for i in 0..16 {
                let (cand, h) = parts[i][i];
                reqs[i].op = MICA_OP_SET;
                reqs[i].key_len = klen as u8;
                reqs[i].val_len = vlen as u8;
                reqs[i].key_hash = h;
                make_key_bytes(cand, klen, &mut reqs[i].key[..klen]);
                make_val_bytes(cand, 2, vlen, &mut reqs[i].val[..vlen]);
            }
            unsafe { ffi::mrv281_mica2_process_batch(ctx, reqs.as_mut_ptr(), 16, &mut st) };
            assert_eq!(st.set_ok, 16);
            assert_eq!(st.rejected, 0);

            for i in 0..16 {
                let (cand, h) = parts[i][i];
                reqs[i].op = MICA_OP_GET;
                reqs[i].key_len = klen as u8;
                reqs[i].val_len = 0;
                reqs[i].key_hash = h;
                reqs[i].val.fill(0);
                make_key_bytes(cand, klen, &mut reqs[i].key[..klen]);
            }
            unsafe { ffi::mrv281_mica2_process_batch(ctx, reqs.as_mut_ptr(), 16, &mut st) };
            assert_eq!(st.get_hits, 16);
            assert_eq!(st.get_misses, 0);
            for i in 0..16 {
                let (cand, _) = parts[i][i];
                make_val_bytes(cand, 2, vlen, &mut vbuf[..vlen]);
                assert_eq!(reqs[i].result, MICA_RES_SUCCESS);
                assert_eq!(reqs[i].val_len as usize, vlen);
                assert_eq!(&reqs[i].val[..vlen], &vbuf[..vlen]);
            }
            unsafe { ffi::mrv281_mica2_destroy(ctx) };
        }
    }
}
