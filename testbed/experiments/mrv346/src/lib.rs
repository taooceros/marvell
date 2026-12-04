//! Shared wire format and constants for MRV-346:
//! Loom (NSDI'19) hierarchical NIC scheduling (Strict Priority + WRR Weights +
//! Token-Bucket Rate Limit) combined with PushIO per-tenant credit backpressure on CN106.
//! Supports both single-core baseline mode and batched multi-core (1, 2, 4, 8 cores) mode.

pub const SLOT_BYTES: usize = 4 << 20;
pub const HOST_MZ_BYTES: usize = 16 << 20;

pub const MAX_CORES: usize = 8;
pub const CORE_SLICE_BYTES: usize = 2 << 20; // 8 * 2 MiB = 16 MiB
pub const BAR4_CORE_STRIDE: usize = 4096; // 8 * 4 KiB = 32 KiB << READY_OFFSET

pub const NUM_TENANTS: usize = 4;
pub const T0_RPC: usize = 0;
pub const T1_BULK_HI: usize = 1; // weight 3
pub const T2_BULK_LO: usize = 2; // weight 1
pub const T3_NOISY: usize = 3; // weight 1 + optional token-bucket RL / stall

pub const PER_TENANT_SLOTS: usize = 1024;
pub const PER_TENANT_MASK: usize = PER_TENANT_SLOTS - 1;
pub const TENANT_RING_BYTES: usize = PER_TENANT_SLOTS * 64;

pub const SHARED_SLOTS: usize = 2048;
pub const SHARED_MASK: usize = SHARED_SLOTS - 1;

pub const CREDIT_WIN_TENANT: u64 = 256;
pub const CREDIT_WIN_TENANT_MC: u64 = 512;
pub const CREDIT_WIN_SHARED: u64 = 512;

pub const CTRL_PORT: u16 = 7536;

pub const FLAG_HIGH_PRIO_RPC: u64 = 1 << 0;

/// Scheduler / backpressure modes passed via START command.
pub const MODE_UNLOADED: u64 = 0;
pub const MODE_FLAT_FIFO: u64 = 1;
pub const MODE_LOOM_PER_TENANT: u64 = 2;
pub const MODE_LOOM_SHARED_BP: u64 = 3;

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct RxPkt {
    pub seq: u64,        // Ring sequence (per-tenant in mode 0/2, shared in mode 1/3)
    pub tenant_id: u64,  // 0..3
    pub tenant_seq: u64, // Monotonic per-tenant sequence (1, 2, ...)
    pub rpc_seq: u64,    // Non-zero for T0 RPC replies
    pub rpc_tsc: u64,    // Host RDTSCP echo for T0 RTT
    pub flags: u64,
    pub tag: u64,        // Nonlinear integrity seal
    pub tail_seq: u64,   // Must equal seq
}
const _: () = assert!(std::mem::size_of::<RxPkt>() == 64);

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct CreditCell {
    pub seq: u64,
    pub done_0_1: u64, // low 32: done[0] (or shared_done), high 32: done[1]
    pub done_2_3: u64, // low 32: done[2], high 32: done[3]
    pub rpc_seq: u64,
    pub rpc_tsc: u64,
    pub rl3_kpps: u64, // Dynamic T3 token-bucket rate limit in kpps (0 = unlimited)
    pub tag: u64,      // SplitMix nonlinear integrity seal over w[0..6]
    pub tail_seq: u64, // Must equal seq
}
const _: () = assert!(std::mem::size_of::<CreditCell>() == 64);

#[inline(always)]
pub fn pack_pair(lo: u32, hi: u32) -> u64 {
    (lo as u64) | ((hi as u64) << 32)
}

#[inline(always)]
pub fn unpack_pair(v: u64) -> (u32, u32) {
    (v as u32, (v >> 32) as u32)
}

#[inline(always)]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline(always)]
pub fn pkt_tag(seq: u64, tenant_id: u64, tenant_seq: u64, rpc_seq: u64, rpc_tsc: u64) -> u64 {
    let mut h = splitmix64(seq ^ tenant_id.wrapping_mul(0x517c_c1b7_2722_0a95));
    h = splitmix64(h ^ tenant_seq);
    h = splitmix64(h ^ rpc_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    splitmix64(h ^ rpc_tsc)
}

/// Lightweight 2-cycle nonlinear integrity seal for batched multi-core mode (still catches
/// corruption, bit flips, reorder, and partial-beat tears alongside head/tail seq + tenant_seq).
#[inline(always)]
pub fn fast_pkt_tag(seq: u64, tenant_id: u64, tenant_seq: u64, rpc_seq: u64) -> u64 {
    let x = seq
        ^ tenant_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (tenant_id << 48)
        ^ rpc_seq.wrapping_mul(0x94d0_49bb_1331_11eb);
    x.wrapping_mul(0xbf58_476d_1ce4_e5b9)
}

#[inline(always)]
pub fn credit_tag(
    seq: u64,
    done_0_1: u64,
    done_2_3: u64,
    rpc_seq: u64,
    rpc_tsc: u64,
    rl3_kpps: u64,
) -> u64 {
    let mut h = splitmix64(seq ^ done_0_1.wrapping_mul(0x517c_c1b7_2722_0a95));
    h = splitmix64(h ^ done_2_3);
    h = splitmix64(h ^ rpc_seq.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    h = splitmix64(h ^ rpc_tsc);
    splitmix64(h ^ rl3_kpps.wrapping_mul(0xbf58_476d_1ce4_e5b9))
}

// --- Real 100GbE E2E (mercury CX-5 <-> CN106 NIX0 <-> saturn host) wire constants ---
pub const E2E_CORES: usize = 4;
pub const E2E_CTRL_PORT: u16 = 7537;
pub const E2E_RAW_PKT_BYTES: usize = 60; // + 4 B HW FCS = 64 B L2 (+ 20 B IFG = 84 B wire)
pub const E2E_BASE_UDP_PORT: u16 = 4000; // 4000=T0 RPC, 4001=T1(w=3), 4002=T2(w=1), 4003=T3(w=1+RL)
pub const E2E_MAGIC_REQ: u16 = 0x3460;
pub const E2E_MAGIC_REP: u16 = 0x3461;
pub const MERCURY_MAC: [u8; 6] = [0x0c, 0x42, 0xa1, 0x53, 0x96, 0x4b];
pub const T0_MATCH_MAC: [u8; 6] = [0x02, 0x34, 0x60, 0x00, 0x00, 0x00];
pub const CN106_ETH0_MAC: [u8; 6] = [0x40, 0x60, 0x5a, 0x02, 0xed, 0x68];
