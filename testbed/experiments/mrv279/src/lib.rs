//! Shared MRV-278 helpers (building on MRV-274 LMT-Hybrid and MRV-275 zero-copy BAR4):
//! - 128 B cache-line-isolated atomic slots (`PaddedAtomicU64`) to eliminate cross-core
//!   `host_t0` false sharing on CN106 split RX/TX topologies (MRV-259 nuance).
//! - ARM64 NEON parallel `ldp q` loaders (`1x`, `3x`, `4x` 64 B BAR4 cells -> `MLP = 1/3/4`)
//!   and double-buffered 16-line CN106 hardware LMT TX engine (`LMT-Hybrid` `NIX_SEND_IMM_S`
//!   62 B RoCEv2 header + 1-seg `NIX_SEND_SG_S df=1`, pure `LMT-IMM` for `<= 104 B` L2,
//!   and `vec4` 4-pkt/LMT-line `W8` comparison backend).

pub mod zc;
use std::sync::atomic::AtomicU64;

/// 128 B aligned atomic slot (CN106 cache line = 128 B) for zero cross-core false sharing.
#[repr(align(128))]
pub struct PaddedAtomicU64(pub AtomicU64);

impl PaddedAtomicU64 {
    pub fn new(v: u64) -> Self {
        Self(AtomicU64::new(v))
    }
}
/// Full-cell 64-bit rotated-XOR integrity tag over all 4 x 16 B beats (`w[0..7]`)
/// for `KvStore` BAR4 `RpcCell` writes. Detects any partial 16 B `MT_NORMAL_NC`
/// `2x ldp q` / `8x ldp q` tear across `q0..q3` (MRV-265 nuance) in 6 single-cycle
/// ARM64 `eor + ror` instructions (~3 ns) so torn beats are cleanly retried.
#[inline(always)]
pub const fn kv_cell_tail_tag(w: &[u64; 8]) -> u64 {
    w[0] ^ w[1].rotate_left(7)
        ^ w[2].rotate_left(17)
        ^ w[3].rotate_left(29)
        ^ w[4].rotate_left(37)
        ^ w[5].rotate_left(47)
        ^ w[6].rotate_left(57)
}

/// Pack a 62-byte RoCEv2 UD Ethernet/IPv4/UDP/BTH/DETH header into 8 `u64` words with
/// `apad = 2` leading zero bytes so `hdr64[0..8]` lands 8 B aligned in `NIX_SEND_IMM_S`.
#[inline]
pub fn pack_roce_hdr64_apad2(hdr62: &[u8; 62]) -> [u64; 8] {
    let mut buf = [0u8; 64];
    buf[2..64].copy_from_slice(hdr62);
    let mut out = [0u64; 8];
    for i in 0..8 {
        out[i] = u64::from_ne_bytes(buf[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    out
}

/// Maximum decoupled RX/BAR4 SPSC ring lanes supported (`1, 2, 4, 8, 16`).
pub const MAX_DECOUPLED_LANES: usize = 16;

/// Parameterized BAR4 sub-ring offset for `k_lanes` in `{1, 2, 4, 8, 16}`
/// partitioning the lower 2 MiB of BAR4 slot 15 (`BAR4_TOTAL_RING_BYTES`).
#[inline(always)]
pub const fn bar4_cell_offset_decoupled(
    lane: usize,
    bar_pos: u64,
    stride: usize,
    k_lanes: usize,
) -> usize {
    let k = if k_lanes == 0 { 1 } else { k_lanes };
    let subring_bytes = mrv195::BAR4_TOTAL_RING_BYTES / k;
    let mask = (subring_bytes / stride) - 1;
    lane * subring_bytes + (((bar_pos - 1) as usize) & mask) * stride
}

/// Parameterized host RX sub-ring offset for `k_rx_rings` in `{1, 2, 4, 8, 16}`
/// within `rx_zone[0 .. 1 MiB)`.
/// - `k <= 4`: 1024 x 256 B slots/lane (256 KiB/lane)
/// - `k <= 8`: 512 x 256 B slots/lane (128 KiB/lane)
/// - `k <= 16`: 256 x 256 B slots/lane (64 KiB/lane -> 4096 total slots >= 4x W=1024)
#[inline(always)]
pub const fn rx_ring_offset_decoupled(lane: usize, rx_seq: u64, k_rx_rings: usize) -> usize {
    let slots = if k_rx_rings <= 4 {
        1024usize
    } else if k_rx_rings <= 8 {
        512usize
    } else {
        256usize
    };
    let subring_bytes = slots * mrv195::RX_SLOT_BYTES;
    mrv195::RX_RING_OFF
        + lane * subring_bytes
        + (((rx_seq - 1) as usize) & (slots - 1)) * mrv195::RX_SLOT_BYTES
}
/// Parameterized large-request DMA staging buffer offset within `rx_zone[2 MiB .. 6 MiB)`
/// (`4 MiB` = `1024 x 4 KiB` slots, strictly below `PEER_TABLE_OFF = 6 MiB`) for
/// `k_rx_rings` in `{1, 2, 4, 8, 16}`:
/// - `k <= 4`: 256 x 4 KiB slots/lane (1 MiB/lane, identical to `mrv195::large_rx_offset`)
/// - `k <= 8`: 128 x 4 KiB slots/lane (512 KiB/lane)
/// - `k <= 16`: 64 x 4 KiB slots/lane (256 KiB/lane)
#[inline(always)]
pub const fn large_rx_offset_decoupled(lane: usize, large_slot: usize, k_rx_rings: usize) -> usize {
    let slots = if k_rx_rings <= 4 {
        256usize
    } else if k_rx_rings <= 8 {
        128usize
    } else {
        64usize
    };
    mrv195::LARGE_RX_OFF + (lane * slots + (large_slot & (slots - 1))) * mrv195::LARGE_SLOT_BYTES
}

/// 4-bit `tid` (`0..15`) bijection between Memcached 32-bit `opaque`
/// (`bits 28..31 = tid`, `bits 0..27 = lseq`) and 38-bit transport `rpc_seq`
/// (`bits 34..37 = tid`, `bits 0..27 = lseq`).
pub const MC_LOCAL_SEQ_MASK_16: u64 = (1u64 << 28) - 1;

#[inline(always)]
pub const fn mc_rpc_seq_from_opaque_16(opaque: u32) -> u64 {
    let tid = ((opaque >> 28) & 0xf) as u64;
    let lseq = (opaque & MC_LOCAL_SEQ_MASK_16 as u32) as u64;
    (tid << 34) | lseq
}

#[inline(always)]
pub const fn mc_opaque_from_rpc_seq_16(rpc_seq: u64) -> u32 {
    let tid = ((rpc_seq >> 34) & 0xf) as u32;
    let lseq = (rpc_seq & MC_LOCAL_SEQ_MASK_16) as u32;
    (tid << 28) | lseq
}

#[cfg(target_arch = "aarch64")]
pub mod cn106 {
    use std::arch::aarch64::{uint64x2_t, vgetq_lane_u64};
    use std::arch::asm;

    use dpdk::Cn10kTxqInfo;
    use dpdk_sys as ffi;

    /// Core-private L2-hot TX payload ring slot count (power of 2, strictly > ETH_TX_DESC=1024
    /// and > cluster closed-loop W=512 so in-flight `NIX0` SQEs can never be overwritten).
    pub const LMT_RING_SLOTS: usize = 2048;
    pub const LMT_RING_MASK: usize = LMT_RING_SLOTS - 1;

    /// Zero-FFI inline CN106 timer read (`mrs cntvct_el0`, ~1 ns) for per-core busy accounting.
    #[inline(always)]
    pub fn cntvct_inline() -> u64 {
        let v: u64;
        unsafe {
            asm!("mrs {v}, cntvct_el0", v = out(reg) v, options(nomem, nostack, preserves_flags));
        }
        v
    }

    /// Load 1 x 64 B BAR4 cell into 4 NEON registers (`2x ldp q`, `MLP = 1`).
    #[inline(always)]
    pub unsafe fn load_64b_ldpq_regs(at: *const u8) -> [uint64x2_t; 4] {
        let (q0, q1, q2, q3): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        unsafe {
            asm!(
                "ldp {q0:q}, {q1:q}, [{p}, #0]",
                "ldp {q2:q}, {q3:q}, [{p}, #32]",
                p = in(reg) at,
                q0 = out(vreg) q0,
                q1 = out(vreg) q1,
                q2 = out(vreg) q2,
                q3 = out(vreg) q3,
                options(nostack, preserves_flags),
            );
        }
        [q0, q1, q2, q3]
    }

    /// Issue 3 independent 64 B BAR4 reads (`6x ldp q` into 12 NEON vregs, `MLP = 3`)
    /// to fetch cells `1..4` of a 256 B reply in one parallel TAD round-trip.
    #[inline(always)]
    pub unsafe fn load_3x64b_ldpq_regs(
        p0: *const u8,
        p1: *const u8,
        p2: *const u8,
    ) -> [[uint64x2_t; 4]; 3] {
        let (q0, q1, q2, q3): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q4, q5, q6, q7): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q8, q9, q10, q11): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        unsafe {
            asm!(
                "ldp {q0:q}, {q1:q}, [{p0}, #0]",
                "ldp {q2:q}, {q3:q}, [{p0}, #32]",
                "ldp {q4:q}, {q5:q}, [{p1}, #0]",
                "ldp {q6:q}, {q7:q}, [{p1}, #32]",
                "ldp {q8:q}, {q9:q}, [{p2}, #0]",
                "ldp {q10:q}, {q11:q}, [{p2}, #32]",
                p0 = in(reg) p0,
                p1 = in(reg) p1,
                p2 = in(reg) p2,
                q0 = out(vreg) q0, q1 = out(vreg) q1, q2 = out(vreg) q2, q3 = out(vreg) q3,
                q4 = out(vreg) q4, q5 = out(vreg) q5, q6 = out(vreg) q6, q7 = out(vreg) q7,
                q8 = out(vreg) q8, q9 = out(vreg) q9, q10 = out(vreg) q10, q11 = out(vreg) q11,
                options(nostack, preserves_flags),
            );
        }
        [[q0, q1, q2, q3], [q4, q5, q6, q7], [q8, q9, q10, q11]]
    }

    /// Issue 4 independent 64 B BAR4 reads (`8x ldp q` into 16 NEON vregs, ZERO stack spills,
    /// `MLP = 4` across CN106 shared L3 `TAD`; identical to MRV-272).
    #[inline(always)]
    pub unsafe fn load_4x64b_ldpq_regs(
        p0: *const u8,
        p1: *const u8,
        p2: *const u8,
        p3: *const u8,
    ) -> [[uint64x2_t; 4]; 4] {
        let (q0, q1, q2, q3): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q4, q5, q6, q7): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q8, q9, q10, q11): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        let (q12, q13, q14, q15): (uint64x2_t, uint64x2_t, uint64x2_t, uint64x2_t);
        unsafe {
            asm!(
                "ldp {q0:q}, {q1:q}, [{p0}, #0]",
                "ldp {q2:q}, {q3:q}, [{p0}, #32]",
                "ldp {q4:q}, {q5:q}, [{p1}, #0]",
                "ldp {q6:q}, {q7:q}, [{p1}, #32]",
                "ldp {q8:q}, {q9:q}, [{p2}, #0]",
                "ldp {q10:q}, {q11:q}, [{p2}, #32]",
                "ldp {q12:q}, {q13:q}, [{p3}, #0]",
                "ldp {q14:q}, {q15:q}, [{p3}, #32]",
                p0 = in(reg) p0,
                p1 = in(reg) p1,
                p2 = in(reg) p2,
                p3 = in(reg) p3,
                q0 = out(vreg) q0, q1 = out(vreg) q1, q2 = out(vreg) q2, q3 = out(vreg) q3,
                q4 = out(vreg) q4, q5 = out(vreg) q5, q6 = out(vreg) q6, q7 = out(vreg) q7,
                q8 = out(vreg) q8, q9 = out(vreg) q9, q10 = out(vreg) q10, q11 = out(vreg) q11,
                q12 = out(vreg) q12, q13 = out(vreg) q13, q14 = out(vreg) q14, q15 = out(vreg) q15,
                options(nostack, preserves_flags),
            );
        }
        [
            [q0, q1, q2, q3],
            [q4, q5, q6, q7],
            [q8, q9, q10, q11],
            [q12, q13, q14, q15],
        ]
    }

    #[inline(always)]
    pub unsafe fn regs_to_words(qs: [uint64x2_t; 4]) -> [u64; 8] {
        unsafe {
            [
                vgetq_lane_u64::<0>(qs[0]),
                vgetq_lane_u64::<1>(qs[0]),
                vgetq_lane_u64::<0>(qs[1]),
                vgetq_lane_u64::<1>(qs[1]),
                vgetq_lane_u64::<0>(qs[2]),
                vgetq_lane_u64::<1>(qs[2]),
                vgetq_lane_u64::<0>(qs[3]),
                vgetq_lane_u64::<1>(qs[3]),
            ]
        }
    }

    #[inline(always)]
    pub unsafe fn dsb_st_inline() {
        unsafe {
            asm!("dsb st", options(nostack, preserves_flags));
        }
    }

    #[inline(always)]
    pub unsafe fn steorl_inline(data: u64, pa: u64) {
        unsafe {
            asm!(
                ".arch_extension lse",
                "steorl {d}, [{pa}]",
                d = in(reg) data,
                pa = in(reg) pa,
                options(nostack, preserves_flags),
            );
        }
    }

    /// 16-byte aligned zero-split write of a 112 B `LMT-Hybrid` SQE (`dw_m1 = 6`):
    /// `NIX_SEND_HDR_S (16 B)` + `NIX_SEND_IMM_S (apad=2, size=62 B RoCEv2 hdr + 8 B pad)` +
    /// `NIX_SEND_SG_S (segs=1, df=1, LDD -> pay_iova, pay_len)`.
    #[inline(always)]
    pub unsafe fn store_lmt_hybrid_imm62_sg1(
        dst: *mut u8,
        hdr_w0: u64,
        hdr64: &[u64; 8],
        pay_iova: u64,
        pay_len: u16,
    ) {
        let imm_w0: u64 = (3u64 << 60) | (2u64 << 16) | 62u64;
        let sg_w0: u64 = (4u64 << 60) | (1u64 << 48) | (pay_len as u64);
        let h0 = hdr64[0];
        let h1 = hdr64[1];
        let h2 = hdr64[2];
        let h3 = hdr64[3];
        let h4 = hdr64[4];
        let h5 = hdr64[5];
        let h6 = hdr64[6];
        let h7 = hdr64[7];
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "stp {imm}, {h0}, [{dst}, #16]",
                "stp {h1}, {h2}, [{dst}, #32]",
                "stp {h3}, {h4}, [{dst}, #48]",
                "stp {h5}, {h6}, [{dst}, #64]",
                "stp {h7}, xzr, [{dst}, #80]",
                "stp {sg}, {iova}, [{dst}, #96]",
                dst = in(reg) dst,
                hdr = in(reg) hdr_w0,
                imm = in(reg) imm_w0,
                h0 = in(reg) h0,
                h1 = in(reg) h1,
                h2 = in(reg) h2,
                h3 = in(reg) h3,
                h4 = in(reg) h4,
                h5 = in(reg) h5,
                h6 = in(reg) h6,
                h7 = in(reg) h7,
                sg = in(reg) sg_w0,
                iova = in(reg) pay_iova,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Flush `1..=16` consecutive uniform LMT lines of size `(dw_m1 + 1) * 16 B` without `dsb st`.
    #[inline(always)]
    pub unsafe fn flush_lmt_bank16_nodsb(io_addr: u64, lmt_id: u16, n_lines: usize, dw_m1: u64) {
        let all15: u64 = (dw_m1 * 0x0000_0492_4924_9249u64) << 19;
        let pa = io_addr | (dw_m1 << 4);
        let mask = if n_lines == 1 {
            0u64
        } else {
            ((1u64 << (3 * (n_lines - 1))) - 1) << 19
        };
        let data = (lmt_id as u64) | (((n_lines - 1) as u64) << 12) | (all15 & mask);
        unsafe { steorl_inline(data, pa) };
    }

    /// Double-buffered 16-line hardware LMT emitter (`Bank A: 0..15` / `Bank B: 16..31`)
    /// supporting `LMT-Hybrid` (`dw_m1 = 6`, 62 B RoCEv2 IMM + 1-seg SG1 `df=1`) and
    /// `Vec4` (`W8`, 4 pkts / LMT line, 1-seg SG1 `df=1`), with per-core L2-hot staging ring.
    pub struct LmtEmitter {
        txq_info: Cn10kTxqInfo,
        send_hdr_sq_mask: u64,
        lmt_base: usize,
        io_addr: u64,
        lmt_id: u16,
        dyn_max: usize,
        is_vec4: bool,
        ring_va: *mut u8,
        ring_iova: u64,
        ring_stride: usize,
        ring_idx: usize,
        fc_local: i64,
        bank_off: u16,
        prev_bank_inflight: bool,
        n: usize,
        vec4_iovas: [u64; 16],
        vec4_lens: [u16; 16],
    }

    impl LmtEmitter {
        pub fn new(
            txq_info: Cn10kTxqInfo,
            lcore_id: u32,
            dyn_max: usize,
            is_vec4: bool,
            ring_va: *mut u8,
            ring_iova: u64,
            ring_stride: usize,
        ) -> Self {
            Self {
                send_hdr_sq_mask: txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64,
                lmt_base: txq_info.lmt_base as usize,
                io_addr: txq_info.io_addr,
                lmt_id: (lcore_id as u16) << 5,
                txq_info,
                dyn_max: dyn_max.clamp(1, 16),
                is_vec4,
                ring_va,
                ring_iova,
                ring_stride,
                ring_idx: 0,
                fc_local: 0,
                bank_off: 0,
                prev_bank_inflight: false,
                n: 0,
                vec4_iovas: [0; 16],
                vec4_lens: [0; 16],
            }
        }

        #[inline(always)]
        pub fn pending(&self) -> usize {
            self.n
        }

        #[inline(always)]
        pub fn is_full(&self) -> bool {
            self.n >= self.dyn_max
        }

        #[inline(always)]
        pub fn alloc_ring_slot(&mut self) -> (*mut u8, u64) {
            let slot = self.ring_idx & LMT_RING_MASK;
            self.ring_idx = self.ring_idx.wrapping_add(1);
            let off = slot * self.ring_stride;
            (unsafe { self.ring_va.add(off) }, self.ring_iova + off as u64)
        }

        /// Stage 1 RoCEv2 UD frame into the active LMT bank (`LMT-Hybrid`: 62 B header inline in
        /// hardware LMT + `pay_iova` (`pay_len` = payload + 4 B ICRC)).
        #[inline(always)]
        pub fn push_hybrid_roce(&mut self, hdr64: &[u64; 8], pay_iova: u64, pay_len: u16) {
            let idx = self.n;
            let cur_lmt = (self.lmt_id as usize) + (self.bank_off as usize) + idx;
            let dst = (self.lmt_base + (cur_lmt << 7)) as *mut u8;
            let total = 62u64 + (pay_len as u64);
            let hdr_w0 = self.send_hdr_sq_mask | (6u64 << 40) | (1u64 << 19) | total;
            unsafe {
                store_lmt_hybrid_imm62_sg1(dst, hdr_w0, hdr64, pay_iova, pay_len);
            }
            self.n = idx + 1;
        }

        /// Stage 1 full-frame pointer for `vec4` (`W8` 4 pkts/LMT line, `df=1`).
        #[inline(always)]
        pub fn push_vec4(&mut self, frame_iova: u64, frame_len: u16) {
            let idx = self.n;
            self.vec4_iovas[idx] = frame_iova;
            self.vec4_lens[idx] = frame_len;
            self.n = idx + 1;
        }

        /// Wait for NIX0 TX flow-control credit on this SQ (`fc_mem`).
        #[inline(always)]
        fn ensure_fc(&mut self, need: usize) -> bool {
            if self.fc_local < need as i64 {
                let mut spins = 0u32;
                loop {
                    let raw = unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&self.txq_info) };
                    self.fc_local = raw - 128;
                    if self.fc_local >= need as i64 {
                        break;
                    }
                    spins += 1;
                    if spins > 400_000 {
                        return false;
                    }
                }
            }
            self.fc_local -= need as i64;
            true
        }

        /// Fire the active LMT bank (`1..=16` packets) via double-buffered `STEORL` with
        /// deferred `dsb st`. Returns `(pkts_sent, steorl_calls, drops)`.
        #[inline(always)]
        pub fn flush(&mut self) -> (u64, u64, u64) {
            let n = self.n;
            if n == 0 {
                return (0, 0, 0);
            }
            self.n = 0;
            if !self.ensure_fc(n) {
                return (0, 0, n as u64);
            }
            if self.is_vec4 {
                // Pack 1..=16 frames into 1..=4 LMT lines starting at `lmt_id + bank_off`.
                let prep = unsafe {
                    ffi::dpdk_sys_cn10k_prep_vec4_df1(
                        &self.txq_info,
                        self.lmt_id + self.bank_off,
                        self.vec4_iovas.as_ptr(),
                        self.vec4_lens.as_ptr(),
                        n as u16,
                    )
                };
                if self.prev_bank_inflight {
                    unsafe { dsb_st_inline() };
                }
                unsafe { steorl_inline(prep.steor_data, prep.steor_pa) };
            } else {
                if self.prev_bank_inflight {
                    unsafe { dsb_st_inline() };
                }
                unsafe {
                    flush_lmt_bank16_nodsb(self.io_addr, self.lmt_id + self.bank_off, n, 6);
                }
            }
            self.prev_bank_inflight = true;
            self.bank_off ^= 16;
            (n as u64, 1, 0)
        }

        /// Drain any in-flight `STEORL` (`dsb st`) before cold-path `rte_eth_tx_burst` or reset.
        #[inline(always)]
        pub fn fence_inflight(&mut self) {
            if self.prev_bank_inflight {
                unsafe { dsb_st_inline() };
                self.prev_bank_inflight = false;
            }
        }
    }

    /// ARM64 hardware CRC-32 (`crc32x`) directly on a single `u64` in register.
    #[target_feature(enable = "crc")]
    #[inline]
    pub unsafe fn crc32d_hw(crc: u32, v: u64) -> u32 {
        core::arch::aarch64::__crc32d(crc, v)
    }

    /// ARM64 hardware CRC-32 (`crc32w`) directly on a single `u32` in register.
    #[target_feature(enable = "crc")]
    #[inline]
    pub unsafe fn crc32w_hw(crc: u32, v: u32) -> u32 {
        core::arch::aarch64::__crc32w(crc, v)
    }

    /// ARM64 hardware CRC-32 (`crc32b`) directly on a single `u8` in register.
    #[target_feature(enable = "crc")]
    #[inline]
    pub unsafe fn crc32b_hw(crc: u32, v: u8) -> u32 {
        core::arch::aarch64::__crc32b(crc, v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_roce_hdr64_apad2_preserves_all_62_bytes() {
        let mut h = [0u8; 62];
        for (i, b) in h.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let words = pack_roce_hdr64_apad2(&h);
        let mut raw = [0u8; 64];
        for i in 0..8 {
            raw[i * 8..(i + 1) * 8].copy_from_slice(&words[i].to_ne_bytes());
        }
        assert_eq!(raw[0], 0);
        assert_eq!(raw[1], 0);
        assert_eq!(&raw[2..64], &h[..]);
    }

    #[test]
    fn kv_cell_tail_tag_detects_any_beat_flip() {
        let mut w = [0x1111_2222_3333_4444u64, 1, 2, 3, 4, 5, 6, 0];
        let tag = kv_cell_tail_tag(&w);
        for i in 0..7 {
            w[i] ^= 1u64 << (i * 7);
            assert_ne!(kv_cell_tail_tag(&w), tag);
            w[i] ^= 1u64 << (i * 7);
        }
    }

    #[test]
    fn decoupled_ring_offsets_and_mc_opaque_16_roundtrip() {
        for &k in &[1usize, 2, 4, 8, 16] {
            for &stride in &[128usize, 512] {
                let sub = mrv195::BAR4_TOTAL_RING_BYTES / k;
                let slots = sub / stride;
                assert!(slots.is_power_of_two() && slots >= 256);
                let o0 = bar4_cell_offset_decoupled(k - 1, 1, stride, k);
                let ow = bar4_cell_offset_decoupled(k - 1, 1 + slots as u64, stride, k);
                assert_eq!(o0, (k - 1) * sub);
                assert_eq!(o0, ow);
                assert!(o0 + sub <= mrv195::BAR4_TOTAL_RING_BYTES);
            }
            let r_last = rx_ring_offset_decoupled(k - 1, 1, k);
            let slots = if k <= 4 { 1024 } else if k <= 8 { 512 } else { 256 };
            assert_eq!(r_last, rx_ring_offset_decoupled(k - 1, 1 + slots as u64, k));
            assert!(r_last + slots * mrv195::RX_SLOT_BYTES <= 1024 * 1024);
            let l_slots = if k <= 4 { 256 } else if k <= 8 { 128 } else { 64 };
            let l_last = large_rx_offset_decoupled(k - 1, 0, k);
            assert_eq!(l_last, large_rx_offset_decoupled(k - 1, l_slots, k));
            assert!(l_last + l_slots * mrv195::LARGE_SLOT_BYTES <= 6 * 1024 * 1024);
        }
        for tid in 0u64..16 {
            for lseq in [1u64, 42, 0x0fff_ffff] {
                let seq = (tid << 34) | lseq;
                let opq = mc_opaque_from_rpc_seq_16(seq);
                assert_eq!(mc_rpc_seq_from_opaque_16(opq), seq);
            }
        }
    }
}
