//! Shared wire format and verification helpers for MRV-322:
//! Cache-Discard Hierarchy Microbenchmark (L1/L2/L3 residency: DirectPush MOVDIR64B vs. DMA).

pub const SLOT_BYTES: usize = 4 << 20;
pub const MAX_CARD_CORES: usize = 4;
/// 128 slots per card core * 4096 B max slot = 512 KiB/core * 4 cores = 2 MiB (fits in BAR4 slot 15).
pub const SLOTS_PER_CORE: usize = 128;
pub const SLOT_MASK: usize = SLOTS_PER_CORE - 1;
pub const MAX_SLOT_STRIDE: usize = 4096;
pub const CORE_RING_BYTES: usize = SLOTS_PER_CORE * MAX_SLOT_STRIDE; // 512 KiB

/// Host memzone layout (64 MiB):
///   [0 .. 4 MiB)    : Credit + reply lines written by card via PEM0 WC (256 KiB per card core)
///   [4 MiB .. 64 MiB): Working-set packet arena (up to 32 MiB L3 working set)
pub const HOST_MZ_BYTES: usize = 64 << 20;
pub const CREDIT_RING_OFFSET: usize = 0;
pub const CREDIT_STRIDE: usize = 128;
pub const WS_ARENA_OFFSET: usize = 4 << 20;

pub const OP_DIRECTPUSH: u64 = 0;
pub const OP_DMA_RING: u64 = 1;

pub const CTRL_PORT: u16 = 7527;

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct ReqLine {
    pub seq: u64,
    pub tsc: u64,
    pub op: u64,
    pub msg_bytes: u64,
    pub host_iova: u64,
    pub tag: u64,
    pub aux: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<ReqLine>() == 64);

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct CreditLine {
    pub done_seq: u64,
    pub last_tsc: u64,
    pub corrupt: u64,
    pub tear_retries: u64,
    pub pad0: u64,
    pub pad1: u64,
    pub pad2: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<CreditLine>() == 64);

#[inline(always)]
pub fn payload_tag(seq: u64, msg_bytes: u64) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(msg_bytes.wrapping_mul(0xbf58_476d_1ce4_e5b9));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}
