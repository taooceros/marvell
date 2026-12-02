//! Shared wire format for MRV-325: 4 KiB Compact Per-Flow Credit Ring Scaling
//! (1K-64K active flows in CN106 48 MiB LLC) + Single-Flow Stall Isolation + Best-Effort Host Fallback.

pub const SLOT_BYTES: usize = 4 << 20;
pub const HOST_MZ_BYTES: usize = 16 << 20;
pub const RX_SLOTS: usize = 2048;
pub const RX_MASK: usize = RX_SLOTS - 1;
pub const FALLBACK_OFFSET: usize = 1 << 20; // 1 MiB offset in host memzone
pub const FALLBACK_SLOTS: usize = 4096;
pub const FALLBACK_MASK: usize = FALLBACK_SLOTS - 1;
pub const MAX_FLOWS: usize = 65536;
pub const PER_FLOW_INIT_CREDITS: u32 = 64; // 64 * 64 B = 4 KiB per-flow credit budget
pub const CTRL_PORT: u16 = 7530;

pub const FLAG_PROBE: u64 = 1 << 0;
pub const FLAG_FALLBACK: u64 = 1 << 1;
pub const FLAG_ELASTIC: u64 = 1 << 2;

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct RxMsg {
    pub seq: u64,
    pub flow_id: u64,
    pub flow_seq: u64,
    pub probe_tsc: u64,
    pub flags: u64,
    pub credit_rem: u64,
    pub tag: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<RxMsg>() == 64);

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct CreditCell {
    pub seq: u64,
    pub host_done: u64,
    pub fallback_done: u64,
    pub probe_seq: u64,
    pub probe_tsc: u64,
    pub stall_flow: u64, // u64::MAX = no stalled flow
    pub refill_credit: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<CreditCell>() == 64);

#[inline(always)]
pub fn msg_tag(seq: u64, flow_id: u64, flow_seq: u64) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(flow_id.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        .wrapping_add(flow_seq.wrapping_mul(0x94d0_49bb_1331_11eb));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^ (x >> 27)
}
