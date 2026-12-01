//! Shared wire format for MRV-323: BlueFlame (fenced/unfenced WC) vs DirectPush
//! Loaded Latency & Multi-Core Neighbor L3 Interference.

pub const SLOT_BYTES: usize = 4 << 20;
pub const MAX_HOST_CORES: usize = 8;
pub const MAX_CARD_CORES: usize = 4;
/// 4096 slots * 64 B = 256 KiB per host core * 8 cores = 2 MiB (fits in BAR4 slot 15).
pub const RING_SLOTS: usize = 4096;
pub const RING_MASK: usize = RING_SLOTS - 1;
pub const CELL_BYTES: usize = 64;
pub const HOST_RING_BYTES: usize = RING_SLOTS * CELL_BYTES; // 256 KiB

/// Host memzone: 8 * 256 KiB reply rings = 2 MiB (round up to 4 MiB).
pub const HOST_MZ_BYTES: usize = 4 << 20;
pub const CTRL_PORT: u16 = 7528;

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReqCell {
    pub seq: u64,
    pub tsc: u64,
    pub host_id: u64,
    pub mode: u64,
    pub tag: u64,
    pub pad0: u64,
    pub pad1: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ReqCell>() == 64);

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReplyCell {
    pub seq: u64,
    pub tsc: u64,
    pub host_id: u64,
    pub tag: u64,
    pub pad0: u64,
    pub pad1: u64,
    pub pad2: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ReplyCell>() == 64);

#[inline(always)]
pub fn cell_tag(host_id: u64, seq: u64) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(host_id.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ 0x1234_5678_9abc_def0);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x ^ (x >> 31)
}
