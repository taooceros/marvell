//! Shared wire format for MRV-327: Extended Application Suite
//! (1) MoE All-to-All Token Dispatch/Combine
//! (2) High-Density Container Isolation (64-1024 containers)
//! (3) Userspace QUIC Receiver-Side Stream Batching (L1d/LLC hit rate & single-core throughput)
//! (4) POSIX Socket-Compatible TOE vs Linux Kernel TCP over saturn <-> CN106.

pub const SLOT_BYTES: usize = 4 << 20;
pub const HOST_MZ_BYTES: usize = 16 << 20;
pub const RX_SLOTS: usize = 2048;
pub const RX_MASK: usize = RX_SLOTS - 1;
pub const MAX_PKT_STRIDE: usize = 4096;
pub const CTRL_PORT: u16 = 7532;
pub const TCP_ECHO_PORT: u16 = 7533;

pub const FLAG_PROBE: u64 = 1 << 0;

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct AppHdr {
    pub seq: u64,
    pub app_id: u64,
    pub stream_id: u64, // expert_id / container_id / quic_stream_id
    pub payload_bytes: u64,
    pub probe_tsc: u64,
    pub flags: u64,
    pub tag: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<AppHdr>() == 64);

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct HostCmdCell {
    pub seq: u64,
    pub host_done: u64,
    pub req_seq: u64,
    pub req_tsc: u64,
    pub arg0: u64,
    pub arg1: u64,
    pub arg2: u64,
    pub tail_seq: u64,
}
const _: () = assert!(std::mem::size_of::<HostCmdCell>() == 64);

#[inline(always)]
pub fn app_tag(seq: u64, stream_id: u64, payload_bytes: u64) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(stream_id.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        .wrapping_add(payload_bytes.wrapping_mul(0x94d0_49bb_1331_11eb));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^ (x >> 27)
}
