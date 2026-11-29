//! Shared wire formats, verification helpers, and constants for MRV-265
//! (CN106 multi-scheme single-flow ordered + multi-flow multiplexing showdown).

pub const SLOT_BYTES: usize = 4 << 20;
pub const CELL_STRIDE: usize = 128;
pub const MAX_CARD_CORES: usize = 8;
pub const MAX_FLOWS: usize = 1024;

/// Top 64 KiB of BAR4 slot 15 holds doorbell / control lines below READY_OFFSET.
pub const DOORBELL_OFFSET: usize = SLOT_BYTES - 4096;
/// Split boundary for Carbon `NC-Meta + WB-Bulk` (`256 KiB` NC + `3.75 MiB` WB, 64 KiB aligned).
pub const SPLIT_NC_BYTES: usize = 256 * 1024;
/// Offset inside BAR4 slot 15 for Argon `8-in-1` zero-copy payload ring (`512 KiB`..`3.5 MiB`).
pub const ZC_PAYLOAD_OFFSET: usize = 512 * 1024;
pub const ZC_PAYLOAD_STRIDE: usize = 512;
pub const ZC_PAYLOAD_SLOTS: usize = 4096; // 2 MiB payload ring

/// Host DPDK memzone layout:
///   [0 .. 16 MiB)       : Reply + credit ring (written by card via PEM0 WC outbound regions 248..255)
pub const HOST_MZ_BYTES: usize = 32 << 20;
pub const REPLY_RING_SLOTS: usize = 4096; // power of 2; 64 B per reply slot -> 256 KiB per worker (8 * 256 KiB = 2 MiB)
pub const REPLY_SLOT_STRIDE: usize = 64;
pub const REPLY_WORKER_BYTES: usize = REPLY_RING_SLOTS * REPLY_SLOT_STRIDE; // 256 KiB
pub const CREDIT_LINE_OFFSET: usize = 8 << 20; // 8 MiB offset inside host memzone (8 x 128 B credit lines)
pub const DMA_POOL_OFFSET: usize = 16 << 20;
pub const DMA_SLOT_BYTES: usize = 4096;
pub const DMA_POOL_SLOTS: usize = 4096; // 16 MiB

/// Operation codes encoded in cell header `meta`.
pub const OP_INLINE: u64 = 0;   // inline payload inside BAR4 cell(s)
pub const OP_DMA: u64 = 1;      // 1-4 KiB payload in host DMA pool (`host_iova` in cell)
pub const OP_WB_SPAN: u64 = 2;  // Carbon NC-Meta -> WB-Bulk span (`cnt` contiguous frames in WB arena)
pub const OP_META8: u64 = 3;    // Argon 8-in-1 compact metadata line (up to 8 descriptors in 1 64 B line)

/// Standard 64 B BAR4 request cell (full-64B verified: leading `seq` + trailing `tail_seq`).
/// Used by `s0`, `s0b`, `s1_neon`, `s2_epoch16`, `s4_nc_wb` (meta/inline), `s5_revhead`, `s6_sso`, and Phase D.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReqCell {
    /// Monotonic global sequence number (1-based; 0 = empty).
    pub seq: u64,
    /// Host RDTSC timestamp (`t0`) for closed-loop / HoL latency measurement.
    pub tsc: u64,
    /// Packed metadata:
    ///   bits [15:0]  : flow_id (0..1023)
    ///   bits [31:16] : msg_bytes (64, 256, 1024, 4096)
    ///   bits [35:32] : op (OP_INLINE / OP_DMA / OP_WB_SPAN)
    ///   bits [43:36] : batch_rem or span_cnt (0..63)
    ///   bits [63:44] : per_flow_seq low 20 bits (or wb_slot_off)
    pub meta: u64,
    /// Per-flow monotonic sequence number (1-based; verified strictly monotonic at commit!).
    pub flow_seq: u64,
    /// For `OP_DMA`: host source IOVA; for `OP_WB_SPAN`: byte offset in WB arena; for `OP_INLINE`: checksum word 0.
    pub arg0: u64,
    /// For `OP_WB_SPAN`: commit ticket; for `OP_DMA`: expected DMA payload tag; for `OP_INLINE`: checksum word 1.
    pub arg1: u64,
    /// Deterministic payload integrity tag (`payload_tag(seq, flow_id, msg_bytes)`).
    pub tag: u64,
    /// Trailing sequence copy (must equal `seq` to rule out torn 64 B writes).
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ReqCell>() == 64);

/// Compact 8-in-1 metadata line for Argon Scheme 2 (`s3_argon_8in1_zc`):
///   word 0..6 : up to 7 descriptors or 8 descriptors? Wait: to pack FULL 8 descriptors in 64 B
///               WITHOUT losing phase/verification, each 8 B entry carries its own 1-bit `phase`
///               (matching `epoch_phase`!), `is_dma`, `len`, `flow_id`, `slot_idx`!
///   Specifically, bit 63 of EVERY 8 B slot is `phase` (flipped every ring wrap) and bit 62 is `valid`
///   (non-zero word in first wrap). Even better: write `phase` in bit 63 + `epoch_parity` in bits [62:60]
///   so trailing word 7 flips together with words 0..6 in ONE atomic 64 B `MOVDIR64B`!
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct Meta8Line {
    pub desc: [u64; 8],
}
const _: () = assert!(std::mem::size_of::<Meta8Line>() == 64);

#[inline(always)]
pub fn pack_meta8_desc(gen_tag: u8, is_dma: bool, valid: bool, flow_id: u16, len: u16, slot_idx: u32) -> u64 {
    ((gen_tag as u64 & 0x7) << 61)
        | ((valid as u64) << 60)
        | ((is_dma as u64) << 59)
        | (((len as u64) & 0x1fff) << 46)
        | (((flow_id as u64) & 0x3ff) << 36)
        | ((slot_idx as u64) & 0xffff_ffff)
}

#[inline(always)]
pub fn unpack_meta8_desc(w: u64) -> (u8, bool, bool, u16, u16, u32) {
    let gen_tag = ((w >> 61) & 0x7) as u8;
    let valid = ((w >> 60) & 1) != 0;
    let is_dma = ((w >> 59) & 1) != 0;
    let len = ((w >> 46) & 0x1fff) as u16;
    let flow_id = ((w >> 36) & 0x3ff) as u16;
    let slot_idx = (w & 0xffff_ffff) as u32;
    (gen_tag, valid, is_dma, flow_id, len, slot_idx)
}

/// 64 B Reply cell written by card -> host via PEM0 WC outbound region.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReplyCell {
    pub seq: u64,
    pub tsc: u64,
    pub flow_id: u64,
    pub flow_seq: u64,
    pub commit_idx: u64,
    pub tag: u64,
    pub flags: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ReplyCell>() == 64);

/// 64 B Doorbell / credit line.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct CreditCell {
    pub val: u64,
    pub aux: u64,
    pub pad: [u64; 5],
    pub tail_val: u64,
}
const _: () = assert!(std::mem::size_of::<CreditCell>() == 64);

#[inline(always)]
pub fn pack_req_meta(flow_id: u16, msg_bytes: u16, op: u64, cnt: u8, aux20: u32) -> u64 {
    (flow_id as u64)
        | ((msg_bytes as u64) << 16)
        | ((op & 0xf) << 32)
        | ((cnt as u64) << 36)
        | (((aux20 as u64) & 0xfffff) << 44)
}

#[inline(always)]
pub fn unpack_req_meta(m: u64) -> (u16, u16, u64, u8, u32) {
    let flow_id = (m & 0xffff) as u16;
    let msg_bytes = ((m >> 16) & 0xffff) as u16;
    let op = (m >> 32) & 0xf;
    let cnt = ((m >> 36) & 0xff) as u8;
    let aux20 = ((m >> 44) & 0xfffff) as u32;
    (flow_id, msg_bytes, op, cnt, aux20)
}

#[inline(always)]
pub fn payload_tag(seq: u64, flow_id: u16, msg_bytes: u16) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ ((flow_id as u64) << 32)
        ^ ((msg_bytes as u64) << 48)
        ^ 0xa5a5_5a5a_1234_5678;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x
}

#[inline(always)]
pub fn make_req_cell(
    seq: u64,
    tsc: u64,
    flow_id: u16,
    flow_seq: u64,
    msg_bytes: u16,
    op: u64,
    cnt: u8,
    aux20: u32,
    arg0: u64,
    arg1: u64,
) -> ReqCell {
    ReqCell {
        seq,
        tsc,
        meta: pack_req_meta(flow_id, msg_bytes, op, cnt, aux20),
        flow_seq,
        arg0,
        arg1,
        tag: payload_tag(seq, flow_id, msg_bytes),
        tail_seq: seq,
    }
}

#[inline(always)]
pub fn make_reply_cell(
    seq: u64,
    tsc: u64,
    flow_id: u16,
    flow_seq: u64,
    commit_idx: u64,
    tag: u64,
    flags: u64,
) -> ReplyCell {
    ReplyCell {
        seq,
        tsc,
        flow_id: flow_id as u64,
        flow_seq,
        commit_idx,
        tag,
        flags,
        tail_seq: seq,
    }
}

/// Deterministic fast PRNG for Zipf/skew & HoL traffic generation (zero allocation).
#[inline(always)]
pub fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
