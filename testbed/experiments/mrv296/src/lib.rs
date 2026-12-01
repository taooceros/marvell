//! MRV-296: CN106 `eth0` (`0002:02:00.0`) RPM0 100G PCS internal loopback
//! (`lpbk_mode = 1`) end-to-end latency measurement over the fastest
//! DirectPush (`BAR4 MT_NORMAL_NC` + `MOVDIR64B`) + `PEM0 WC` datapath.

/// Number of ring slots in BAR4 and host `rx_zone` (power of 2).
pub const RING_SLOTS: usize = 1024;
pub const RING_MASK: usize = RING_SLOTS - 1;
/// Per-slot stride (2 KiB: fits up to 1500 B wire frames + ctrl32 trailer).
pub const SLOT_STRIDE: usize = 2048;
/// Total ring bytes (`1024 * 2048 = 2 MiB`).
pub const RING_BYTES: usize = RING_SLOTS * SLOT_STRIDE;

/// BAR4 slot-15 control block offsets (`2 MiB + ...`).
pub const CTRL_RX_ZONE_IOVA: usize = 2 * 1024 * 1024 + 32;
pub const CTRL_HOST_GEN: usize = 2 * 1024 * 1024 + 40;
pub const CTRL_CARD_GEN: usize = 2 * 1024 * 1024 + 48;
pub const CTRL_PKT_LEN: usize = 2 * 1024 * 1024 + 56;
pub const CTRL_MODE: usize = 2 * 1024 * 1024 + 64;
pub const CTRL_CARD_CORES: usize = 2 * 1024 * 1024 + 72;

/// Mode codes written to `CTRL_MODE`.
pub const MODE_LPBK_RPM0: u64 = 0;
pub const MODE_BYPASS: u64 = 1;

/// Frame magic constant at bytes `[32..40)`.
pub const FRAME_MAGIC: u64 = 0x4D52_5632_3936_504Bu64;

/// IEEE 802 Local Experimental 1 EtherType (`0x88B5`).
pub const ETHERTYPE_EXP: u16 = 0x88B5;

/// Fixed L2 MACs for loopback frames.
pub const DST_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x02, 0x96];
pub const SRC_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x01, 0x96];

/// Compute number of 64 B cache lines required to hold `l2_len` bytes + 4 B `ctrl32`.
#[inline(always)]
pub const fn lines_for_l2(l2_len: usize) -> usize {
    (l2_len + 4 + 63) / 64
}

/// Byte offset of `ctrl32` within a slot for a given `l2_len` (last 4 B of final 64 B line).
#[inline(always)]
pub const fn ctrl32_offset(l2_len: usize) -> usize {
    lines_for_l2(l2_len) * 64 - 4
}

/// Byte offset of slot for 1-based `seq`.
#[inline(always)]
pub const fn slot_offset(seq: u64) -> usize {
    (((seq.wrapping_sub(1)) as usize) & RING_MASK) * SLOT_STRIDE
}

/// Pack 1-bit wrap phase + 31-bit seq into `ctrl32` (non-zero for all `seq >= 1`).
#[inline(always)]
pub const fn pack_ctrl32(seq: u64) -> u32 {
    let phase = (((seq.wrapping_sub(1)) >> 10) & 1) as u32;
    (phase << 31) | ((seq as u32) & 0x7FFF_FFFF)
}

/// Nonlinear SplitMix64 integrity tag over `(seq, t0, l2_len)`.
#[inline(always)]
pub const fn frame_tag(seq: u64, t0: u64, l2_len: u64) -> u64 {
    let mut x = seq
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ t0.wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ l2_len.wrapping_mul(0x94D0_49BB_1331_11EB);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
