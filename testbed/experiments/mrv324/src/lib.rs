//! Shared wire format for MRV-324: ZeroNIC comparison — NIC-side Header-Payload Separation
//! (1.5-4 KiB NFV/NDP trimming) & NIC-side WRR Scheduling Fairness (8-64 weighted flows).

pub const SLOT_BYTES: usize = 4 << 20;
/// Host RX ring: 2048 slots * 4096 B max slot = 8 MiB (in `full_pkt` mode) or 2048 * 64 B = 128 KiB (in `hdr_only` / `wrr` mode).
pub const RX_SLOTS: usize = 2048;
pub const RX_MASK: usize = RX_SLOTS - 1;
pub const MAX_PKT_STRIDE: usize = 4096;
pub const HOST_MZ_BYTES: usize = 16 << 20;

/// Card BAR4 slot-15 credit/decision ring (written by host via MOVDIR64B).
pub const DECISION_SLOTS: usize = 2048;
pub const DECISION_MASK: usize = DECISION_SLOTS - 1;
pub const CTRL_PORT: u16 = 7529;

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct RxHdr {
    pub seq: u64,
    pub flow_id: u64,
    pub pkt_bytes: u64,
    pub buf_handle: u64,
    pub weight: u64,
    pub tag: u64,
    pub flags: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<RxHdr>() == 64);

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct DecisionCell {
    pub done_seq: u64,
    pub buf_handle: u64,
    pub action: u64, // 1 = forward, 2 = ndp_trim_ack
    pub pad0: u64,
    pub pad1: u64,
    pub pad2: u64,
    pub pad3: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<DecisionCell>() == 64);

#[inline(always)]
pub fn hdr_tag(seq: u64, flow_id: u64, pkt_bytes: u64) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(flow_id.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        .wrapping_add(pkt_bytes.wrapping_mul(0x94d0_49bb_1331_11eb));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^ (x >> 27)
}

#[inline(always)]
pub fn flow_weight(flow_id: usize) -> u32 {
    const WEIGHTS: [u32; 4] = [1, 2, 4, 8];
    WEIGHTS[flow_id & 3]
}
