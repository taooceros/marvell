//! MRV-290: Zero-`SFENCE`, Zero-PCIe-Read Bidirectional Explicit Credit Backpressure
//! (`bar4_cons_head` + `rx_cons_head` + `NIX0 fc_mem`) Integrated into the `mrv285`
//! (`R2`/`R4`) DirectPush Mainline (`saturn` <-> CN106 <-> `mercury`, 100GbE).
//!
//! Two orthogonal hardware-friendly credit paths:
//! 1. **Direction A (Host -> Card `BAR4`, `bar4_cons_head`, gated by `NIX0 fc_mem`)**:
//!    - CN106 TX core computes exact `NIX0`-safe consumed cursor
//!      `safe = (tx_submitted - fc_in_nix_upper(used_sqbs, sqes_per_sqb_log2)).max(last_pushed)`
//!      and emits 1 x `64 B` `PEM0 WC` posted write to `rx_zone + raw_credit_line_offset(lane)`
//!      directly into `saturn` DDIO L3 whenever `safe - last_pushed >= credit_stride` (or on idle).
//!    - Host checks local L3 `bar4_cons_head` (~1 cyc, 0 PCIe reads, 0 `SFENCE`!) before issuing
//!      `MOVDIR64B`: if `produced - bar4_cons >= bar4_safe_cap`, stalls cleanly (`host_tx_credit_stalls`)
//!      and NEVER overwrites an unread or `NIX0`-in-flight BAR4 slot!
//! 2. **Direction B (Card -> Host `rx_zone`, `rx_cons_head`, ZERO `SFENCE`, ZERO PCIe reads)**:
//!    - Host emits 1 x `64 B` zero-`SFENCE` `MOVDIR64B` to `BAR4_RX_CONS_BASE_OFF + (lane << 7)`
//!      whenever `rx_cons - last_rx_cred >= credit_stride` (and flushes remainder off-critical-path
//!      on idle `empty_streak == 32`).
//!    - CN106 RX core reads local `MT_NORMAL_NC` BAR4 `rx_cons_head` (0 PCIe reads!): if
//!      `rx_prod - rx_cons >= rx_safe_cap`, cleanly tail-drops the newly arrived packet into NPA
//!      `LMTST` free (`card_rx_credit_drops += 1`, 0 NPA leaks, 0 `eth_imissed`) — or stalls CQ
//!      under `--rx-full-policy stall` — and NEVER overwrites an unread `rx_zone` slot!

use std::sync::atomic::{AtomicU64, Ordering};
pub use mrv282::raw_credit_line_offset;

pub use mrv285::*;

/// Dedicated TCP sync port for MRV-290 card binary (same port as MRV-282/283/285).
pub const MRV290_CARD_SYNC_ADDR: &str = mrv285::MRV285_CARD_SYNC_ADDR;

// =============================================================================
// 1. BAR4 Slot-15 Control Block Extensions (`+96 .. +128`, well below +4096)
// =============================================================================

/// `0` = bidirectional credit OFF (control baseline), `1` = bidirectional credit ON.
pub const CTRL_BIDIR_CREDIT: usize = 2 * 1024 * 1024 + 96;
/// Amortized credit push stride (packets per credit update, e.g. `64`, `128`, `256`).
pub const CTRL_CREDIT_STRIDE: usize = 2 * 1024 * 1024 + 104;
/// Active `rx_zone` ring slots per lane (power of 2, `<= RX_SLOTS_PER_LANE = 2048`; e.g. `2048` or `512`).
pub const CTRL_RX_RING_SLOTS: usize = 2 * 1024 * 1024 + 112;
/// Active `BAR4` sub-ring slots cap (`0` = full physical sub-ring, or power-of-2 cap e.g. `512`).
pub const CTRL_BAR4_SLOTS_CAP: usize = 2 * 1024 * 1024 + 120;

/// Default credit push stride when `--bidir-credit on`.
pub const DEFAULT_CREDIT_STRIDE: u64 = 64;

/// Safety guard slots reserved in `rx_zone` (`rx_safe_cap = rx_ring_slots - RX_CREDIT_GUARD`).
/// Ensures Card RX cannot wrap within 64 slots of Host's active read frontier even while
/// zero-`SFENCE` `MOVDIR64B` credit updates are in flight over PCIe.
pub const RX_CREDIT_GUARD: usize = 64;

// =============================================================================
// 2. Variable-Ring Geometry Helpers (Supports `2048` Default & `512` Torture!)
// =============================================================================

/// Validate & clamp requested `rx_ring_slots` to a power of 2 in `[128, RX_SLOTS_PER_LANE]`.
#[inline(always)]
pub const fn effective_rx_ring_slots(requested: usize) -> usize {
    if requested >= 128 && requested <= RX_SLOTS_PER_LANE && requested.is_power_of_two() {
        requested
    } else {
        RX_SLOTS_PER_LANE
    }
}

/// Validate & clamp requested `bar4_slots_cap` against physical `phys_slots`.
#[inline(always)]
pub const fn effective_bar4_ring_slots(phys_slots: usize, cap: usize) -> usize {
    if cap >= 128 && cap <= phys_slots && cap.is_power_of_two() {
        cap
    } else {
        phys_slots
    }
}

/// Fast shift-based offset into `rx_zone` with configurable power-of-2 `rx_slot_mask`
/// (`lane in 0..16`, `rx_seq >= 1`). Lane base remains `lane << 17` (`128 KiB`).
#[inline(always)]
pub const fn rx_ring_offset_masked(lane: usize, rx_seq: u64, rx_slot_mask: usize) -> usize {
    (lane << 17) | ((((rx_seq.wrapping_sub(1)) as usize) & rx_slot_mask) << 6)
}

/// Maximum unread packets allowed in a single `rx_zone` lane before Card RX backpressure triggers.
#[inline(always)]
pub const fn rx_safe_cap(rx_ring_slots: usize) -> u64 {
    if rx_ring_slots > RX_CREDIT_GUARD {
        (rx_ring_slots - RX_CREDIT_GUARD) as u64
    } else {
        (rx_ring_slots / 2) as u64
    }
}

// =============================================================================
// 3. Direction A (`Host -> Card BAR4`): `fc_mem`-Gated `bar4_cons_head` Math
// =============================================================================

/// Conservative hardware upper bound on `vec4` (`32 B` SQE under `NIX_MAXSQESZ_W8`) packets
/// submitted to CN106 `NIX0` SQ whose BAR4 slots may still be unread by `NIX0` DMA:
/// - `used_sqbs` from `*txq->fc_mem` ALREADY includes the active SQB, with `fc_hyst_bits = 1`
///   lagging by at most `1` SQB (`actual_sqbs <= used_sqbs + 1`).
/// - On CN106 (`sqb_size = 4096 B`, `sqes_per_sqb_log2 = 6`), each SQB holds `63 * 2 = 126` `vec4` SQEs.
/// - `+ 64` packets for up to 1 full `STEORL` batch still traversing LMT -> NIX0 DMA pipeline.
///   At idle (`used_sqbs = 1`), bound = `2 * 126 + 64 = 316 < 512`, keeping `BAR4_SLOTS = 512` deadlock-free!
#[inline(always)]
pub const fn fc_in_nix_upper(used_sqbs: u64, sqes_per_sqb_log2: u16) -> u64 {
    let shift = if sqes_per_sqb_log2 > 12 { 12 } else { sqes_per_sqb_log2 };
    let sqes_per_sqb = (1u64 << shift) - 1;
    used_sqbs
        .saturating_add(1)
        .saturating_mul(sqes_per_sqb)
        .saturating_mul(2)
        .saturating_add(64)
}

/// Compute strictly-monotonic `fc_mem`-safe `bar4_cons_head` for a BAR4 sub-ring.
///
/// Invariant: every packet with 1-based sequence `s <= safe` has been submitted to `NIX0` AND
/// at least `fc_in_nix_upper(used_sqbs)` subsequent packets were submitted after `s` (or `s <= prev_published`),
/// so `NIX0` FIFO has 100% finished DMA-reading BAR4 slot `(s - 1) & ring_mask`.
#[inline(always)]
pub const fn fc_safe_bar4_cons(
    tx_submitted: u64,
    used_sqbs: u64,
    sqes_per_sqb_log2: u16,
    prev_published: u64,
) -> u64 {
    let in_nix = fc_in_nix_upper(used_sqbs, sqes_per_sqb_log2);
    // Use modular signed difference so this remains exact even across u64 wraparound!
    let ahead = tx_submitted.wrapping_sub(prev_published);
    if ahead > in_nix && ahead < (1u64 << 63) {
        tx_submitted.wrapping_sub(in_nix)
    } else {
        prev_published
    }
}

/// True iff `current` has strictly advanced beyond `last_pushed` by at least `stride`
/// (immune to variable-batch skipping and `u64` wraparound!).
#[inline(always)]
pub const fn credit_crossed_stride(current: u64, last_pushed: u64, stride: u64) -> bool {
    let delta = current.wrapping_sub(last_pushed);
    delta >= stride && delta < (1u64 << 63)
}

/// True iff `current` is strictly ahead of `last_pushed` (used for idle drain flush).
#[inline(always)]
pub const fn credit_has_pending(current: u64, last_pushed: u64) -> bool {
    let delta = current.wrapping_sub(last_pushed);
    delta > 0 && delta < (1u64 << 63)
}

/// True iff producer has space to write 1 more slot without overwriting any unread/in-flight slot.
/// Works for both Direction A (`BAR4`, `cap = bar4_ring_slots`) and Direction B (`rx_zone`, `cap = rx_safe_cap`).
#[inline(always)]
pub const fn ring_has_space(produced: u64, consumed: u64, cap: u64) -> bool {
    produced.wrapping_sub(consumed) < cap
}

/// Number of free slots available in a ring with capacity `cap` (0 if full or transiently over cap).
#[inline(always)]
pub const fn ring_avail_space(produced: u64, consumed: u64, cap: u64) -> u64 {
    let inflight = produced.wrapping_sub(consumed);
    if inflight >= cap {
        0
    } else {
        cap - inflight
    }
}

/// Build a full 64 B `PEM0 WC` cache line for `rx_zone + raw_credit_line_offset(lane)` carrying `bar4_cons`.
/// Writing all 64 B via `store64_gathered` triggers immediate WC flush & 100% full-line `ItoM` into Host DDIO L3.
#[inline(always)]
pub const fn pack_bar4_cons_line(bar4_cons: u64) -> [u64; 8] {
    [bar4_cons, bar4_cons, 0, 0, 0, 0, 0, bar4_cons]
}

/// Host-side local L3 Acquire load of `bar4_cons_head` (`~1-4 cyc`, 0 PCIe reads, 0 `SFENCE`!).
#[inline(always)]
pub unsafe fn load_bar4_cons(credit_ptr: *const u8) -> u64 {
    unsafe { (*credit_ptr.cast::<AtomicU64>()).load(Ordering::Acquire) }
}

/// Card-side `MT_NORMAL_NC` store of a `u64` (used during handshake to clear `BAR4_RX_CONS_BASE_OFF`
/// directly through the `MT_NORMAL_NC` mapping with zero WB/NC cache aliasing!).
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub unsafe fn store_u64_nc(ptr: *mut u8, val: u64) {
    unsafe {
        std::arch::asm!(
            "str {v}, [{p}]",
            p = in(reg) ptr,
            v = in(reg) val,
            options(nostack, preserves_flags),
        );
    }
}

// =============================================================================
// 4. Unit Tests (Wraparound, `fc_mem` Safety Algebra, Variable-Batch Triggers)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fc_in_nix_upper_and_safe_cons_monotonic() {
        // CN106 4 KiB SQB, NIX_MAXSQESZ_W8 -> sqes_per_sqb_log2 = 6 -> sqes = 63 -> 126 vec4 pkts/SQB
        assert_eq!(fc_in_nix_upper(0, 6), 126 + 64); // 190
        assert_eq!(fc_in_nix_upper(1, 6), 2 * 126 + 64); // 316 (< 512 torture ring!)
        assert_eq!(fc_in_nix_upper(2, 6), 3 * 126 + 64); // 442 (< 512 torture ring!)

        // Before tx_submitted exceeds in_nix_upper(1, 6)=316, safe stays 0 (no premature release!)
        assert_eq!(fc_safe_bar4_cons(300, 1, 6, 0), 0);
        assert_eq!(fc_safe_bar4_cons(316, 1, 6, 0), 0);
        assert_eq!(fc_safe_bar4_cons(317, 1, 6, 0), 1);

        // BAR4_SLOTS = 512 torture ring: 512 submitted, idle used_sqbs=1 -> safe = 196 > 0 (deadlock-free!)
        let s1 = fc_safe_bar4_cons(512, 1, 6, 0);
        assert_eq!(s1, 196);

        // If used_sqbs transiently spikes to 4 (in_nix=694), safe NEVER regresses below 196!
        let s2 = fc_safe_bar4_cons(520, 4, 6, s1);
        assert_eq!(s2, 196);

        // Once NIX drains and tx_submitted advances, safe advances monotonically
        let s3 = fc_safe_bar4_cons(600, 1, 6, s2);
        assert_eq!(s3, 600 - 316); // 284
    }

    #[test]
    fn test_u64_wraparound_credit_algebra() {
        let near_max = u64::MAX - 20;
        // Producer advances across u64::MAX boundary
        let prod = near_max.wrapping_add(100);
        let cons = near_max;
        assert_eq!(prod.wrapping_sub(cons), 100);
        assert!(ring_has_space(prod, cons, 512));
        assert_eq!(ring_avail_space(prod, cons, 512), 412);
        assert!(!ring_has_space(near_max.wrapping_add(512), cons, 512));
        assert_eq!(ring_avail_space(near_max.wrapping_add(512), cons, 512), 0);

        // Variable-batch stride crossing across u64::MAX (fixes mrv285 `(bp & 0x3ff) == 0` miss!)
        assert!(!credit_crossed_stride(near_max.wrapping_add(63), near_max, 64));
        assert!(credit_crossed_stride(near_max.wrapping_add(64), near_max, 64));
        assert!(credit_crossed_stride(near_max.wrapping_add(79), near_max, 64));
        assert!(credit_has_pending(near_max.wrapping_add(1), near_max));
        assert!(!credit_has_pending(near_max, near_max));

        // fc_safe_bar4_cons across u64::MAX boundary (log2=3 -> in_nix(0,3) = 14 + 64 = 78)
        let prev = u64::MAX - 50;
        let submitted = prev.wrapping_add(200); // ahead = 200 > 78
        let safe = fc_safe_bar4_cons(submitted, 0, 3, prev);
        assert_eq!(safe, submitted.wrapping_sub(78));
        assert_eq!(safe.wrapping_sub(prev), 122);
    }

    #[test]
    fn test_variable_batch_never_misses_credit_trigger() {
        // Simulate variable batches (1..=64) stepping over powers of 2
        let mut bp = 0u64;
        let mut last_pushed = 0u64;
        let mut pushes = 0u64;
        let stride = 64u64;
        let batches = [7u64, 13, 29, 31, 64, 1, 5, 19, 63, 17, 41, 3, 55, 64, 12];
        for &b in batches.iter().cycle().take(500) {
            bp = bp.wrapping_add(b);
            if credit_crossed_stride(bp, last_pushed, stride) {
                assert!(bp - last_pushed >= stride);
                last_pushed = bp;
                pushes += 1;
            }
            assert!(bp - last_pushed < stride + 64);
        }
        assert!(pushes > 100);
    }

    #[test]
    fn test_ring_geometry_and_offsets_disjoint() {
        assert_eq!(effective_rx_ring_slots(0), 2048);
        assert_eq!(effective_rx_ring_slots(512), 512);
        assert_eq!(effective_rx_ring_slots(300), 2048); // non-pow2 -> fallback
        assert_eq!(effective_bar4_ring_slots(4096, 512), 512);
        assert_eq!(effective_bar4_ring_slots(4096, 0), 4096);
        assert_eq!(rx_safe_cap(2048), 1984);
        assert_eq!(rx_safe_cap(512), 448);

        // Verify zero overlap in rx_zone: [0..2MiB) rings, [2MiB..2MiB+2KiB) bar4_cons, [2MiB+64KiB..2MiB+65KiB) rx_meta
        let max_rx_data = rx_ring_offset_masked(15, 2048, 2047) + 64;
        assert_eq!(max_rx_data, CREDIT_BASE_OFF);
        let max_bar4_cred = raw_credit_line_offset(15) + 128;
        assert!(max_bar4_cred <= RX_META_BASE_OFF);

        // Verify zero overlap in BAR4: CTRL [2MiB..2MiB+128), BAR4_RX_CONS [2MiB+4KiB..2MiB+6KiB)
        assert!(CTRL_BAR4_SLOTS_CAP + 8 <= BAR4_RX_CONS_BASE_OFF);
    }

    #[test]
    fn test_zero_overwrite_simulation_small_ring() {
        // Simulate Host producing up to 10,000 packets into a 512-slot BAR4 ring while Card TX
        // drains at variable speed and NIX0 holds variable SQBs!
        const RING: usize = 512;
        let mut slot_owner = [0u64; RING];
        let mut slot_in_nix = [false; RING];
        let mut host_prod = 0u64;
        let mut card_sub = 0u64;
        let mut nix_done = 0u64;
        let mut bar4_cons_l3 = 0u64;
        let mut last_pushed = 0u64;
        let mut host_stalls = 0u64;

        let mut step = 0u64;
        while nix_done < 10_000 {
            step += 1;
            // 1. Host tries to write up to 16 pkts
            for _ in 0..16 {
                if host_prod >= 10_000 {
                    break;
                }
                if !ring_has_space(host_prod, bar4_cons_l3, RING as u64) {
                    host_stalls += 1;
                    break;
                }
                let seq = host_prod + 1;
                let idx = (host_prod as usize) & (RING - 1);
                // CRITICAL ASSERTION: Slot must NOT be unread by card OR still in NIX0!
                assert!(!slot_in_nix[idx], "OVERWRITE of NIX0-inflight slot {idx} (prev={}, new={seq})", slot_owner[idx]);
                if slot_owner[idx] != 0 {
                    assert!(slot_owner[idx] <= nix_done, "OVERWRITE of unfinished slot {idx} (prev={}, nix_done={nix_done})", slot_owner[idx]);
                }
                slot_owner[idx] = seq;
                host_prod = seq;
            }
            // 2. Card TX drains up to 11 pkts into NIX0
            let avail = (host_prod - card_sub).min(11);
            for _ in 0..avail {
                let idx = (card_sub as usize) & (RING - 1);
                assert_eq!(slot_owner[idx], card_sub + 1);
                slot_in_nix[idx] = true;
                card_sub += 1;
            }
            // 3. NIX0 finishes up to 9 pkts on every 2nd step (slower than Host!)
            if step % 2 == 0 {
                let fin = (card_sub - nix_done).min(9);
                for _ in 0..fin {
                    let idx = (nix_done as usize) & (RING - 1);
                    slot_in_nix[idx] = false;
                    nix_done += 1;
                }
            }
            // 4. Card computes fc_mem used_sqbs (14 pkts/SQB) and pushes bar4_cons_head
            let in_nix = card_sub - nix_done;
            let used_sqbs = (in_nix + 13) / 14;
            let safe = fc_safe_bar4_cons(card_sub, used_sqbs, 3, last_pushed);
            if credit_crossed_stride(safe, last_pushed, 64)
                || (avail == 0 && credit_has_pending(safe, last_pushed))
            {
                last_pushed = safe;
                bar4_cons_l3 = safe;
            }
        }
        assert!(host_stalls > 0, "Host should have stalled on 512-slot BAR4 ring!");
        assert_eq!(host_prod, 10_000);
        assert_eq!(card_sub, 10_000);
        assert_eq!(nix_done, 10_000);
    }
}
