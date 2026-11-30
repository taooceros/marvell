//! MRV-283: CN106 Single-Core RX Speedup & Strictly In-Order Single-Flow Pipelining.
//!
//! Core zero-`mbuf` RX primitives on CN106:
//! 1. Fused register-only 60 B header validation + 4-beat tear-proof `PEM0 WC` cell packing
//!    (`check_and_pack_raw60_words`): checks Eth/IPv4/UDP + VIP MAC + VIP IP + `OP_NET` using
//!    the exact 8 `u64` words already loaded by `4 x ldp` (ZERO extra byte loads, 1 branch).
//! 2. Bank-double-buffered direct `NPA_LF_AURA_BATCH_FREE0` hardware `LMTST STEORL` encoding
//!    (`npa_batch_free_steor_args`): frees up to 240 buffers (16 LMT lines x 15 ptrs/line)
//!    in ONE single `STEORL` with ZERO `rte_mbuf` / `rte_mempool` cache overhead.

use mrv282::{OP_NET, RAW_PKT_BYTES};

/// Dedicated CN106 sync port for MRV-283 (same as MRV-282 for seamless `mrv282_host` reuse).
pub const MRV283_CARD_SYNC_ADDR: &str = mrv282::RAW_CARD_SYNC_ADDR;

// Expected little-endian bit patterns in the 8 x u64 words of a valid 60 B `OP_NET` Maglev frame:
//   w0 [ 0.. 8]: bytes [0..6]  = MAGLEV_VIP_MAC [0x02, 0x00, 0x5e, 0x00, 0x01, 0x01]
//   w1 [ 8..16]: bytes [12..14] = EtherType 0x08, 0x00
//   w2 [16..24]: byte  [23]     = IPv4 proto 17 (UDP)
//   w3 [24..32]: bytes [30..32] = MAGLEV_VIP_IP[0..2] [192, 168] = [0xc0, 0xa8]
//   w4 [32..40]: bytes [32..34] = MAGLEV_VIP_IP[2..4] [1, 1]     = [0x01, 0x01]
//   w6 [48..56]: byte  [49]     = OP_NET (3)
const EXP_W0_VIP_MAC: u64 = 0x0000_0101_005e_0002;
const MASK_W0_VIP_MAC: u64 = 0x0000_ffff_ffff_ffff;
const EXP_W1_ETHTYPE: u64 = 0x0000_0008_0000_0000;
const MASK_W1_ETHTYPE: u64 = 0x0000_ffff_0000_0000;
const EXP_W2_PROTO: u64 = 17u64 << 56;
const MASK_W2_PROTO: u64 = 0xff00_0000_0000_0000;
const EXP_W3_VIP_HI: u64 = 0xa8c0u64 << 48;
const MASK_W3_VIP_HI: u64 = 0xffff_0000_0000_0000;
const EXP_W4_VIP_LO: u64 = 0x0101u64;
const MASK_W4_VIP_LO: u64 = 0x0000_0000_0000_ffff;
const EXP_W6_OP_NET: u64 = (OP_NET as u64) << 8;
const MASK_W6_OP_NET: u64 = 0x0000_0000_0000_ff00;

/// Fast branchless check of all 6 header invariants directly in registers `w0..w7`.
/// Returns `0` iff the frame is a valid IPv4/UDP `OP_NET` packet addressed to `MAGLEV_VIP_MAC` & `MAGLEV_VIP_IP`.
#[inline(always)]
pub const fn raw60_op_net_mismatch(w: &[u64; 8]) -> u64 {
    ((w[0] ^ EXP_W0_VIP_MAC) & MASK_W0_VIP_MAC)
        | ((w[1] ^ EXP_W1_ETHTYPE) & MASK_W1_ETHTYPE)
        | ((w[2] ^ EXP_W2_PROTO) & MASK_W2_PROTO)
        | ((w[3] ^ EXP_W3_VIP_HI) & MASK_W3_VIP_HI)
        | ((w[4] ^ EXP_W4_VIP_LO) & MASK_W4_VIP_LO)
        | ((w[6] ^ EXP_W6_OP_NET) & MASK_W6_OP_NET)
}

/// Stamp 4-beat tear-proof `rx_seq` onto preloaded 64 B frame registers `w[0..8]`.
/// Bit-exact match to `mrv282::pack_raw_rx_cell` with ZERO extra memory loads!
#[inline(always)]
pub const fn stamp_raw_rx_cell_words(w: [u64; 8], rx_seq: u64) -> [u64; 8] {
    let s32 = (rx_seq as u32) as u64;
    let s16 = rx_seq & 0xffff;
    [
        (w[0] & 0xffff_ffff_0000_0000) | s32,
        w[1],
        w[2],
        (w[3] & 0x0000_ffff_ffff_ffff) | (s16 << 48),
        (w[4] & 0xffff_ffff_ffff_0000) | s16,
        w[5],
        w[6],
        (w[7] & 0x0000_0000_ffff_ffff) | (s32 << 32),
    ]
}

/// Combined register-only check + 4-beat `rx_seq` stamp.
#[inline(always)]
pub const fn check_and_pack_raw60_words(w: [u64; 8], rx_seq: u64) -> Option<[u64; 8]> {
    if raw60_op_net_mismatch(&w) == 0 {
        Some(stamp_raw_rx_cell_words(w, rx_seq))
    } else {
        None
    }
}

/// CN10K `NPA_LF_AURA_BATCH_FREE0` register offset within NPA LF BAR.
pub const NPA_LF_AURA_BATCH_FREE0: u64 = 0x400;
/// CN10K NPA aura ID mask in `aura_handle`.
pub const ROC_AURA_ID_MASK: u64 = 0xffff;
/// Maximum pointers per single 128 B hardware LMT line (`1` header word + `15` pointers).
pub const NPA_BATCH_FREE_MAX_PER_LINE: usize = 15;
/// Maximum LMT lines per single `STEORL` burst (`16` lines = `240` pointers).
pub const NPA_BATCH_FREE_MAX_LINES: usize = 16;

/// Compute `line[0]` (`free0` header word) for an NPA batch-free LMT line holding `k` (`1..=15`) pointers.
/// Matches `marvell-dpdk/drivers/common/cnxk/roc_npa.h:517-526` (`fabs = 1`).
#[inline(always)]
pub const fn npa_batch_free0_word(aura_id: u64, k: usize) -> u64 {
    (aura_id & ROC_AURA_ID_MASK) | (1u64 << 63) | (((k as u64) & 0x3) << 32)
}

/// Compute `(steor_data, steor_pa)` for flushing `n_full` full lines (`15` ptrs each, `dw_m1 = 7`)
/// plus optional partial tail line (`tail_k` in `0..=14` ptrs, `dw_m1 = tail_k >> 1`) in ONE `STEORL`.
/// Total lines `n_lines = n_full + (tail_k > 0)` must satisfy `1 <= n_lines <= 16`.
#[inline(always)]
pub const fn npa_batch_free_steor_args(
    free_addr: u64,
    lmt_id: u16,
    n_full: usize,
    tail_k: usize,
) -> (u64, u64) {
    let has_tail = if tail_k > 0 { 1usize } else { 0usize };
    let n_lines = n_full + has_tail;
    let first_dw_m1: u64 = if n_full > 0 { 7 } else { (tail_k as u64) >> 1 };
    let tar_addr = free_addr | (first_dw_m1 << 4);

    let mut data = (lmt_id as u64) | (((n_lines - 1) as u64) << 12);
    if n_lines > 1 {
        // Lines 1 .. n_full-1 are full (dw_m1 = 7 = 0b111).
        if n_full > 1 {
            let full_rest = n_full - 1;
            let ones_mask = (1u64 << (3 * full_rest)) - 1;
            data |= ones_mask << 19;
        }
        // Optional final tail line at index `n_full` (since n_lines > 1 and has_tail == 1 => n_full >= 1).
        if has_tail != 0 {
            let tail_dw_m1 = (tail_k as u64) >> 1;
            data |= tail_dw_m1 << (19 + 3 * (n_full - 1));
        }
    }
    (data, tar_addr)
}

/// Validate a CN10K Line-1 RX CQE (`w8 = NIX_RX_SG_S`, `w9 = seg1_addr`) for healthy single-seg `60 B` RX.
/// `w8` fields: `[63:60] subdc == 4 (NIX_SUBDC_SG)`, `[49:48] segs == 1`, `[15:0] seg1_size == 60`.
#[inline(always)]
pub const fn cqe_line1_is_raw60_ok(w8: u64, w9: u64) -> bool {
    const EXP_W8: u64 = (4u64 << 60) | (1u64 << 48) | (RAW_PKT_BYTES as u64);
    const MASK_W8: u64 = (0xfu64 << 60) | (0x3u64 << 48) | 0xffffu64;
    w9 != 0 && ((w8 ^ EXP_W8) & MASK_W8) == 0
}

#[cfg(target_arch = "aarch64")]
pub mod cn106_rx {
    use std::arch::asm;

    use crate::{
        NPA_BATCH_FREE_MAX_LINES, NPA_BATCH_FREE_MAX_PER_LINE, NPA_LF_AURA_BATCH_FREE0,
        ROC_AURA_ID_MASK, npa_batch_free_steor_args, npa_batch_free0_word,
    };
    use mrv279::cn106::{dsb_st_inline, steorl_inline};

    /// Load 64 B aligned packet line (`[0..64)`) in 4 paired 16 B loads (`4 x ldp`).
    #[inline(always)]
    pub unsafe fn load64_4x_ldp(ptr: *const u8) -> [u64; 8] {
        let (w0, w1, w2, w3, w4, w5, w6, w7): (u64, u64, u64, u64, u64, u64, u64, u64);
        unsafe {
            asm!(
                "ldp {w0}, {w1}, [{p}, #0]",
                "ldp {w2}, {w3}, [{p}, #16]",
                "ldp {w4}, {w5}, [{p}, #32]",
                "ldp {w6}, {w7}, [{p}, #48]",
                p = in(reg) ptr,
                w0 = out(reg) w0, w1 = out(reg) w1,
                w2 = out(reg) w2, w3 = out(reg) w3,
                w4 = out(reg) w4, w5 = out(reg) w5,
                w6 = out(reg) w6, w7 = out(reg) w7,
                options(nostack, preserves_flags, readonly),
            );
        }
        [w0, w1, w2, w3, w4, w5, w6, w7]
    }

    /// Streaming non-temporal L1 prefetch (`prfm pldl1strm`).
    #[inline(always)]
    pub unsafe fn prfm_pldl1strm(ptr: *const u8) {
        unsafe {
            asm!("prfm pldl1strm, [{p}]", p = in(reg) ptr, options(nostack, preserves_flags));
        }
    }

    /// L1 keep prefetch (`prfm pldl1keep`).
    #[inline(always)]
    pub unsafe fn prfm_pldl1keep(ptr: *const u8) {
        unsafe {
            asm!("prfm pldl1keep, [{p}]", p = in(reg) ptr, options(nostack, preserves_flags));
        }
    }

    /// Acquire load of 64-bit word (`ldar`).
    #[inline(always)]
    pub unsafe fn ldar_u64(ptr: *const u64) -> u64 {
        let v: u64;
        unsafe {
            asm!("ldar {v}, [{p}]", p = in(reg) ptr, v = out(reg) v, options(nostack, preserves_flags));
        }
        v
    }

    /// Paired load of CQE Line 1 words `w8, w9` at `cq + 64` (`1 x ldp`).
    #[inline(always)]
    pub unsafe fn load_cqe_w8_w9(cq_base: *const u8) -> (u64, u64) {
        let (w8, w9): (u64, u64);
        unsafe {
            asm!(
                "ldp {w8}, {w9}, [{p}, #64]",
                p = in(reg) cq_base,
                w8 = out(reg) w8,
                w9 = out(reg) w9,
                options(nostack, preserves_flags, readonly),
            );
        }
        (w8, w9)
    }

    /// Clear ONLY CQE Line 1 words `w8, w9` (`1 x stp xzr, xzr, [cq, #64]`).
    #[inline(always)]
    pub unsafe fn clear_cqe_w8_w9(cq_base: *mut u8) {
        unsafe {
            asm!(
                "stp xzr, xzr, [{p}, #64]",
                p = in(reg) cq_base,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Clear `cq[0]` and `cq[9]` (minimal 2-word clear across Line 0 and Line 1).
    #[inline(always)]
    pub unsafe fn clear_cqe_w0_w9(cq_base: *mut u8) {
        unsafe {
            asm!(
                "str xzr, [{p}, #0]",
                "str xzr, [{p}, #72]",
                p = in(reg) cq_base,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Outer-shareable store barrier (`dmb oshst`).
    #[inline(always)]
    pub unsafe fn dmb_oshst() {
        unsafe {
            asm!("dmb oshst", options(nostack, preserves_flags));
        }
    }

    /// Inner-shareable load barrier (`dmb ishld`).
    #[inline(always)]
    pub unsafe fn dmb_ishld() {
        unsafe {
            asm!("dmb ishld", options(nostack, preserves_flags));
        }
    }

    /// Atomic `LDADDA` on `NIX_LF_CQ_OP_STATUS` (`wdata = qid << 32`).
    #[inline(always)]
    pub unsafe fn ldadda_cq_status(cq_status: *mut u64, wdata: u64) -> u64 {
        let reg: u64;
        unsafe {
            asm!(
                ".arch_extension lse",
                "ldadda {w}, {r}, [{p}]",
                w = in(reg) wdata,
                r = lateout(reg) reg,
                p = in(reg) cq_status,
                options(nostack, preserves_flags),
            );
        }
        reg
    }

    /// Ring `NIX_LF_CQ_OP_DOOR` to return `count` consumed CQEs to hardware.
    #[inline(always)]
    pub unsafe fn write_cq_door(cq_door: *mut u64, wdata: u64, count: u32) {
        unsafe {
            cq_door.write_volatile(wdata | (count as u64));
        }
    }

    /// Zero-copy direct hardware LMT bank-double-buffered `NPA_LF_AURA_BATCH_FREE0` freer.
    /// Writes freed buffer pointers straight into the core's LMT lines (`15` ptrs/line, up to
    /// `16` lines = `240` ptrs in ONE `STEORL`), alternating Banks `0..15` / `16..31` with
    /// deferred `dsb st` so NPA drain completely overlaps with the next packet batch!
    pub struct NpaLmtFreer {
        aura_id: u64,
        free_addr: u64,
        free0_full: u64,
        lmt_base: usize,
        lmt_id_base: u16,
        bank_off: u16,
        prev_bank_inflight: bool,
        n_full: usize,
        slot_in_line: usize, // 1..=15 (index inside current LMT line; 1 => empty current line)
        cur_line: *mut u64,
        pub steorl_calls: u64,
        pub freed_ptrs: u64,
    }

    impl NpaLmtFreer {
        pub fn new(aura_handle: u64, lmt_base: u64, lcore_id: u32) -> Self {
            let aura_id = aura_handle & ROC_AURA_ID_MASK;
            let aura_base = aura_handle & !ROC_AURA_ID_MASK;
            let free_addr = aura_base + NPA_LF_AURA_BATCH_FREE0;
            let lmt_id_base = (lcore_id as u16) << 5;
            let cur_line = ((lmt_base as usize) + ((lmt_id_base as usize) << 7)) as *mut u64;
            Self {
                aura_id,
                free_addr,
                free0_full: npa_batch_free0_word(aura_id, NPA_BATCH_FREE_MAX_PER_LINE),
                lmt_base: lmt_base as usize,
                lmt_id_base,
                bank_off: 0,
                prev_bank_inflight: false,
                n_full: 0,
                slot_in_line: 1,
                cur_line,
                steorl_calls: 0,
                freed_ptrs: 0,
            }
        }

        #[inline(always)]
        pub fn push(&mut self, buf_ptr: u64) {
            let s = self.slot_in_line;
            unsafe {
                self.cur_line.add(s).write(buf_ptr);
            }
            if s == NPA_BATCH_FREE_MAX_PER_LINE {
                unsafe {
                    self.cur_line.write(self.free0_full);
                }
                self.n_full += 1;
                self.slot_in_line = 1;
                if self.n_full == NPA_BATCH_FREE_MAX_LINES {
                    self.flush();
                } else {
                    self.cur_line = unsafe { self.cur_line.add(16) };
                }
            } else {
                self.slot_in_line = s + 1;
            }
        }

        #[inline(always)]
        pub fn flush(&mut self) {
            let tail_k = self.slot_in_line - 1;
            let total = self.n_full * NPA_BATCH_FREE_MAX_PER_LINE + tail_k;
            if total == 0 {
                return;
            }
            if tail_k > 0 {
                unsafe {
                    self.cur_line.write(npa_batch_free0_word(self.aura_id, tail_k));
                }
            }
            let cur_lmt = self.lmt_id_base + self.bank_off;
            let (data, pa) = npa_batch_free_steor_args(self.free_addr, cur_lmt, self.n_full, tail_k);
            unsafe {
                if self.prev_bank_inflight {
                    dsb_st_inline();
                }
                steorl_inline(data, pa);
            }
            self.steorl_calls += 1;
            self.freed_ptrs += total as u64;
            self.bank_off ^= 16;
            self.prev_bank_inflight = true;
            self.n_full = 0;
            self.slot_in_line = 1;
            let next_lmt = (self.lmt_id_base + self.bank_off) as usize;
            self.cur_line = (self.lmt_base + (next_lmt << 7)) as *mut u64;
        }

        #[inline(always)]
        pub fn fence_inflight(&mut self) {
            self.flush();
            if self.prev_bank_inflight {
                unsafe { dsb_st_inline() };
                self.prev_bank_inflight = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mrv282::{
        Aligned64, OP_PROBE, RxPollStatus, build_raw_maglev_request, pack_raw_rx_cell,
        poll_raw_rx_cell,
    };

    #[test]
    fn fused_check_and_pack_matches_mrv282_bit_exact() {
        for i in 0..256u64 {
            let mut buf = [0u8; 64];
            let frame60: &mut [u8; RAW_PKT_BYTES] = (&mut buf[..RAW_PKT_BYTES]).try_into().unwrap();
            build_raw_maglev_request(frame60, (i & 0xf) as u8, i + 1, (i * 13) as u32, OP_NET);
            let expected = pack_raw_rx_cell(frame60, i + 100);
            let mut words = [0u64; 8];
            for k in 0..8 {
                words[k] = u64::from_le_bytes(buf[k * 8..k * 8 + 8].try_into().unwrap());
            }
            let got = check_and_pack_raw60_words(words, i + 100).expect("valid OP_NET frame");
            assert_eq!(got, expected);

            // Round-trip through host `poll_raw_rx_cell`
            let mut cell_bytes = Aligned64::default();
            for k in 0..8 {
                cell_bytes.0[k * 8..k * 8 + 8].copy_from_slice(&got[k].to_le_bytes());
            }
            let mut dst = Aligned64::default();
            let st = unsafe { poll_raw_rx_cell(cell_bytes.0.as_ptr(), i + 100, &mut dst) };
            assert_eq!(st, RxPollStatus::Ready);
        }
    }

    #[test]
    fn fused_check_rejects_probe_and_bad_headers() {
        let mut buf = [0u8; 64];
        {
            let frame60: &mut [u8; RAW_PKT_BYTES] =
                (&mut buf[..RAW_PKT_BYTES]).try_into().unwrap();
            build_raw_maglev_request(frame60, 0, 42, 0, OP_PROBE);
        }
        let to_words = |b: &[u8; 64]| -> [u64; 8] {
            let mut w = [0u64; 8];
            for k in 0..8 {
                w[k] = u64::from_le_bytes(b[k * 8..k * 8 + 8].try_into().unwrap());
            }
            w
        };
        assert!(check_and_pack_raw60_words(to_words(&buf), 1).is_none());

        // Flip each checked field on a valid OP_NET frame and verify rejection
        {
            let frame60: &mut [u8; RAW_PKT_BYTES] =
                (&mut buf[..RAW_PKT_BYTES]).try_into().unwrap();
            build_raw_maglev_request(frame60, 0, 42, 7, OP_NET);
        }
        for &bad_byte in &[0usize, 5, 12, 13, 23, 30, 31, 32, 33, 49] {
            let mut mutated = buf;
            mutated[bad_byte] ^= 0x01;
            assert!(
                check_and_pack_raw60_words(to_words(&mutated), 1).is_none(),
                "mutated byte {bad_byte} should fail"
            );
        }
    }

    #[test]
    fn npa_batch_free_encoding_matches_roc_npa() {
        let free_addr = 0x1000_0400u64;
        // n = 1 (tail_k = 1, n_full = 0): dw_m1 = 0, cntm1 = 0, free0 has bit 32 = 1
        assert_eq!(npa_batch_free0_word(7, 1), 7 | (1u64 << 63) | (1u64 << 32));
        let (d1, p1) = npa_batch_free_steor_args(free_addr, 128, 0, 1);
        assert_eq!(d1, 128);
        assert_eq!(p1, free_addr);

        // n = 2 (tail_k = 2, n_full = 0): dw_m1 = 1, free0 has count_eot = 2 (bit 32 = 0)
        assert_eq!(npa_batch_free0_word(7, 2), 7 | (1u64 << 63) | (2u64 << 32));
        let (d2, p2) = npa_batch_free_steor_args(free_addr, 128, 0, 2);
        assert_eq!(d2, 128);
        assert_eq!(p2, free_addr | (1u64 << 4));

        // n = 15 (n_full = 1, tail_k = 0): dw_m1 = 7
        let (d15, p15) = npa_batch_free_steor_args(free_addr, 128, 1, 0);
        assert_eq!(d15, 128);
        assert_eq!(p15, free_addr | (7u64 << 4));

        // n = 64 (4 full lines of 15 + 1 tail line of 4): n_lines = 5, cntm1 = 4
        // line 0: dw_m1 = 7 -> tar_addr
        // lines 1..3: dw_m1 = 7 -> bits 19..27 all 1s (0x1ff << 19)
        // line 4: tail_k = 4 -> dw_m1 = 2 -> bits 28..30 (2 << 28)
        let (d64, p64) = npa_batch_free_steor_args(free_addr, 128, 4, 4);
        assert_eq!(p64, free_addr | (7u64 << 4));
        assert_eq!(d64, 128 | (4u64 << 12) | (0x1ffu64 << 19) | (2u64 << 28));

        // n = 240 (16 full lines): cntm1 = 15, bits 19..63 all 1s (45 bits)
        let (d240, p240) = npa_batch_free_steor_args(free_addr, 128, 16, 0);
        assert_eq!(p240, free_addr | (7u64 << 4));
        assert_eq!(d240, 128 | (15u64 << 12) | (((1u64 << 45) - 1) << 19));
    }

    #[test]
    fn cqe_line1_validator_works() {
        let ok_w8 = (4u64 << 60) | (1u64 << 48) | 60;
        assert!(cqe_line1_is_raw60_ok(ok_w8, 0x1000_0100));
        assert!(!cqe_line1_is_raw60_ok(ok_w8, 0));
        assert!(!cqe_line1_is_raw60_ok((4u64 << 60) | (2u64 << 48) | 60, 0x1000_0100));
        assert!(!cqe_line1_is_raw60_ok((4u64 << 60) | (1u64 << 48) | 64, 0x1000_0100));
        assert!(!cqe_line1_is_raw60_ok((3u64 << 60) | (1u64 << 48) | 60, 0x1000_0100));
    }
}
