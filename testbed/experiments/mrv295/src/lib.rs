//! Shared wire formats, verification tags, and layout constants for MRV-295
//! (Fence-free MOVDIR64B DirectPush vs CN106 DPI DMA packet-size crossover and
//! host memory-staging cost).

pub const SLOT_BYTES: usize = 4 << 20;
pub const MAX_CARD_CORES: usize = 4;

/// Per-card-core BAR4 sub-ring byte budget (`4 * 512 KiB = 2 MiB`, well below `READY_OFFSET`).
/// At 4 KiB this gives 128 slots/core (`lane_win = 64 > credit_step = 32`, zero stop-and-wait).
pub const BAR4_LANE_BYTES: usize = 512 * 1024;
/// Descriptor ring slots per card core for DMA modes (`4096 * 64 B = 256 KiB <= 512 KiB`).
pub const DMA_DESC_SLOTS: usize = 4096;

/// Host contiguous DPDK memzone (`128 MiB`):
/// - `[0 .. 1 MiB)`       : Reply rings (`4 * 256 KiB`, 4096 x 64 B per core, PEM0 WC)
/// - `[1 MiB .. 2 MiB)`   : Credit lines (`4 * 128 B`, PEM0 WC)
/// - `[2 MiB .. 128 MiB)` : Host payload/DMA pool (`126 MiB` usable)
pub const HOST_MZ_BYTES: usize = 128 << 20;
pub const REPLY_RING_SLOTS: usize = 4096;
pub const REPLY_SLOT_STRIDE: usize = 64;
pub const REPLY_LANE_BYTES: usize = REPLY_RING_SLOTS * REPLY_SLOT_STRIDE; // 256 KiB
pub const CREDIT_BASE_OFFSET: usize = 1 << 20;
pub const CREDIT_STRIDE: usize = 128;
pub const POOL_BASE_OFFSET: usize = 2 << 20;
pub const POOL_MAX_BYTES: usize = HOST_MZ_BYTES - POOL_BASE_OFFSET; // 126 MiB

/// Maximum packet size tested (4 KiB = 64 cache lines).
pub const MAX_MSG_BYTES: usize = 4096;

/// Number of push ring slots per card core for `msg_bytes` (always power of 2).
#[inline(always)]
pub const fn push_slots_per_core(msg_bytes: usize) -> usize {
    let raw = BAR4_LANE_BYTES / msg_bytes;
    let mut p = 1usize;
    while (p << 1) <= raw {
        p <<= 1;
    }
    p
}

/// Nonlinear SplitMix-prime line integrity tag (guards against 16 B MT_NORMAL_NC beat tears
/// and XOR bit-cancellation per MRV-280).
#[inline(always)]
pub const fn line_tail_tag(seq: u64, line_idx: u64) -> u64 {
    (seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ line_idx.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        .wrapping_mul(0x94d0_49bb_1331_11eb)
}

/// Static pre-populated payload word 0 for zero-copy (`push-mem` / `dma-zerocopy`) lines.
#[inline(always)]
pub const fn static_line_magic(slot_idx: u64, line_idx: u64) -> u64 {
    0x5a5a_0000_0000_0000u64 ^ (slot_idx.wrapping_mul(0x9e37_79b9_7f4a_7c15)) ^ line_idx
}

/// Static pre-populated payload word 7 tag for zero-copy lines.
#[inline(always)]
pub const fn static_line_tag(slot_idx: u64, line_idx: u64) -> u64 {
    line_tail_tag(static_line_magic(slot_idx, line_idx), line_idx ^ 0x55aa)
}

/// Nonlinear integrity tag for a 64 B `DmaDesc` covering all 4 x 16 B beats.
#[inline(always)]
pub const fn dma_desc_tag(seq: u64, host_iova: u64, len: u64, slot_idx: u64, flags: u64) -> u64 {
    let a = seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ host_iova;
    let b = len.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ slot_idx.wrapping_mul(0x94d0_49bb_1331_11eb);
    (a ^ b ^ flags).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Generic 64-byte cache line payload unit.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct Line64 {
    pub w: [u64; 8],
}
const _: () = assert!(std::mem::size_of::<Line64>() == 64);

impl Line64 {
    /// Construct a dynamically generated line (`push-gen` and `dma-write` use the exact same code).
    #[inline(always)]
    pub const fn make_dynamic(seq: u64, t0: u64, line_idx: u64) -> Self {
        let tag = line_tail_tag(seq, line_idx);
        let w1 = if line_idx == 0 { t0 } else { seq.wrapping_add(line_idx) };
        let w2 = seq ^ 0x1111_2222_3333_4444;
        let w3 = seq.wrapping_add(line_idx);
        let w4 = tag ^ seq;
        let w5 = tag.wrapping_add(line_idx);
        let w6 = w2 ^ tag;
        Self { w: [seq, w1, w2, w3, w4, w5, w6, tag] }
    }

    /// Construct a static pre-populated line for `push-mem` / `dma-zerocopy`.
    #[inline(always)]
    pub const fn make_static(slot_idx: u64, line_idx: u64) -> Self {
        let m = static_line_magic(slot_idx, line_idx);
        let tag = static_line_tag(slot_idx, line_idx);
        Self {
            w: [
                m,
                slot_idx,
                m ^ 0x3333_4444_5555_6666,
                slot_idx.wrapping_add(line_idx),
                tag ^ m,
                tag.wrapping_add(line_idx),
                m ^ tag,
                tag,
            ],
        }
    }

    /// Construct line 0 header for `push-mem` (carries `seq`, `t0`, `slot_idx`, and `tag`).
    #[inline(always)]
    pub const fn make_push_mem_head(seq: u64, t0: u64, slot_idx: u64, src_w2: u64) -> Self {
        let tag = line_tail_tag(seq, slot_idx ^ 0xa5a5);
        Self {
            w: [
                seq,
                t0,
                slot_idx,
                src_w2,
                tag ^ seq,
                tag ^ slot_idx,
                src_w2 ^ tag,
                tag,
            ],
        }
    }

    /// Verify a dynamic line (`push-gen` / `dma-write`).
    #[inline(always)]
    pub const fn verify_dynamic(w: &[u64; 8], expected_seq: u64, line_idx: u64) -> bool {
        if w[0] != expected_seq {
            return false;
        }
        let tag = line_tail_tag(expected_seq, line_idx);
        w[7] == tag && w[4] == (tag ^ expected_seq) && w[3] == expected_seq.wrapping_add(line_idx)
    }

    /// Verify a static line (`push-mem` lines 1..L-1 / `dma-zerocopy` lines 0..L-1).
    #[inline(always)]
    pub const fn verify_static(w: &[u64; 8], slot_idx: u64, line_idx: u64) -> bool {
        let m = static_line_magic(slot_idx, line_idx);
        if w[0] != m {
            return false;
        }
        let tag = static_line_tag(slot_idx, line_idx);
        w[7] == tag && w[4] == (tag ^ m)
    }

    /// Verify line 0 header of `push-mem`.
    #[inline(always)]
    pub const fn verify_push_mem_head(w: &[u64; 8], expected_seq: u64) -> Option<u64> {
        if w[0] != expected_seq {
            return None;
        }
        let slot_idx = w[2];
        let tag = line_tail_tag(expected_seq, slot_idx ^ 0xa5a5);
        if w[7] == tag && w[4] == (tag ^ expected_seq) && w[5] == (tag ^ slot_idx) {
            Some(slot_idx)
        } else {
            None
        }
    }
}

/// 64-byte DMA descriptor pushed to BAR4 via `MOVDIR64B` in `dma-write` / `dma-zerocopy`.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct DmaDesc {
    pub seq: u64,
    pub tsc: u64,
    pub host_iova: u64,
    pub len: u64,
    pub slot_idx: u64,
    /// bit 0: 1 = zerocopy static payload, 0 = dynamic seq-tagged payload
    pub flags: u64,
    pub tag: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<DmaDesc>() == 64);

impl DmaDesc {
    #[inline(always)]
    pub const fn new(seq: u64, tsc: u64, host_iova: u64, len: u64, slot_idx: u64, zerocopy: bool) -> Self {
        let flags = if zerocopy { 1 } else { 0 };
        let tag = dma_desc_tag(seq, host_iova, len, slot_idx, flags);
        Self { seq, tsc, host_iova, len, slot_idx, flags, tag, tail_seq: seq }
    }

    #[inline(always)]
    pub const fn from_words(w: [u64; 8]) -> Self {
        Self {
            seq: w[0],
            tsc: w[1],
            host_iova: w[2],
            len: w[3],
            slot_idx: w[4],
            flags: w[5],
            tag: w[6],
            tail_seq: w[7],
        }
    }

    #[inline(always)]
    pub const fn verify(&self, expected_seq: u64) -> bool {
        self.seq == expected_seq
            && self.tail_seq == expected_seq
            && self.tag == dma_desc_tag(self.seq, self.host_iova, self.len, self.slot_idx, self.flags)
    }
}

/// 64-byte reply cell written by card -> host via PEM0 WC in `closed` (`W=1`) mode.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReplyCell {
    pub seq: u64,
    pub tsc: u64,
    pub flags: u64,
    pub pad: [u64; 4],
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ReplyCell>() == 64);

impl ReplyCell {
    #[inline(always)]
    pub const fn new(seq: u64, tsc: u64, ok: bool) -> Self {
        Self { seq, tsc, flags: if ok { 1 } else { 0 }, pad: [0; 4], tail_seq: seq }
    }
}

/// 64-byte credit cell written by card -> host via PEM0 WC in `oneway` streaming mode.
#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct CreditCell {
    pub cons: u64,
    pub bad: u64,
    pub pad: [u64; 5],
    pub tail_cons: u64,
}
const _: () = assert!(std::mem::size_of::<CreditCell>() == 64);

impl CreditCell {
    #[inline(always)]
    pub const fn new(cons: u64, bad: u64) -> Self {
        Self { cons, bad, pad: [0; 5], tail_cons: cons }
    }
}
