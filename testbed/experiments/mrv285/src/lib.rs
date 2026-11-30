//! MRV-285: Lowering Host-Side RX CPU Occupancy on `saturn` <-> CN106 <-> `mercury` (100GbE).
//!
//! Single-variable Occam's Razor Host-RX ablation primitives (`R0 -> R1 -> R2 -> R3 -> R4 -> R5`):
//! - `R0`: Exact MRV-284 `H2` baseline (per-packet 4-beat `rx_zone` poll + 4-beat reset/restore).
//! - `R1`: Zero-writeback / minimal-reset `rx_zone` (pure read-only monotonic `rseq` in `rx-sink`,
//!         and zero `+0/+30` beat restore in E2E Maglev — mathematically proven collision-free for
//!         all `bid < 2559` because `backend_ip = [10, 0, hi<=3, lo]` guarantees `lo16 != hi16`).
//! - `R2`: Ensō-style batched `prod_idx` tail-index notification (`dmb/dsb oshst` + 1 x 64 B `PEM0 WC`
//!         write to `rx_meta[lane]` per CQE burst `B <= 64`, untouched 60 B frames, ZERO per-packet
//!         4-beat loads/verifies/restores, freeing bytes `[60..64)`).
//! - `R3`: Consolidated Host RX ring count (`8 -> 4 -> 1` rings under fixed `R2`, enabling single-line
//!         `UMONITOR`).
//! - `R4`: CN106 hardware `NIX_CQE_HDR_S.tag` (32-bit Toeplitz RSS hash) packed into freed `[60..64)`,
//!         paired with collision-proof exact-5-tuple `RssFlowTable` (`256 x 4 x 16 B = 16 KiB`,
//!         1 cache line per 4-way bucket, skipping 21-step `jhash_3words` on every connection hit!).
//! - `R5`: Sapphire Rapids userspace `UMONITOR`/`UMWAIT` (`C0.1`/`C0.2`) on `rx_meta[0].prod_idx`,
//!         woken directly by CN106 `PEM0 WC` DDIO `ItoM` writes at low/medium load.

use std::sync::atomic::{AtomicU64, Ordering};

pub use mrv282::{
    Aligned64, CREDIT_BASE_OFF, FLOW_BUCKET_MASK, FLOW_BUCKETS, FLOW_ENTRIES,
    FLOW_ENTRIES_PER_BUCKET, MAGLEV_CACHED_FLOWS, MAGLEV_DEFAULT_BACKENDS, MAGLEV_DST_PORT,
    MAGLEV_M, MAGLEV_PROTO_UDP, MAGLEV_SYNFLOOD_FLOWS, MAGLEV_VIP_IP, MAGLEV_VIP_IP_LE,
    MAGLEV_VIP_MAC, MAX_RAW_LANES, OP_NET, OP_PROBE, RAW_HOST_CTRL_PORT, RAW_PKT_BYTES,
    RX_LANE_BYTES, RX_SLOT_MASK, RX_SLOT_STRIDE, RX_SLOTS_PER_LANE, RxPollStatus,
    build_raw_maglev_request, flow_src_ip_port, flow_tag_for, jhash_3words, payload_magic32,
    probe_cookie, rx_ring_offset_64, unpack_raw_meta,
};
pub use mrv283::{check_and_pack_raw60_words, raw60_op_net_mismatch, stamp_raw_rx_cell_words};
pub use mrv284::{
    FastBackendEntry, FastFlowTable, FastMaglevShared, MAGLEV_VIP_MAC_LO32,
    extract_5tuple_vip_words, ipv4_csum_with_delta_le, load_tail_q3, patch_rx_cell_inplace,
    poll_rx_inplace, restore_rx_beats_inplace, verify_beats_q0_q12_inplace,
};

/// Dedicated TCP sync port for MRV-285 card binary (same port as MRV-282/283).
pub const MRV285_CARD_SYNC_ADDR: &str = mrv282::RAW_CARD_SYNC_ADDR;

/// Host `rx_zone` batched producer-index metadata base (`2 MiB + 64 KiB`, 64 B-aligned per lane).
/// `16` lanes x `64 B` = `1024 B`, zero false sharing across CN106 RX cores!
pub const RX_META_BASE_OFF: usize = CREDIT_BASE_OFF + 64 * 1024;
pub const RX_META_STRIDE: usize = 64;

/// BAR4 slot-15 consumer-index flow-control base for `rx-sink` / `synth-rx` backpressure
/// (`2 MiB + 4 KiB`, `128 B` stride per lane = `2 KiB`, well below `READY_OFFSET` at `4 MiB - 192 B`).
pub const BAR4_RX_CONS_BASE_OFF: usize = 2 * 1024 * 1024 + 4096;
pub const BAR4_RX_CONS_STRIDE: usize = 128;

/// BAR4 control register published by card specifying active Host-RX notification protocol.
pub const CTRL_CARD_RX_PROTO: usize = 2 * 1024 * 1024 + 88;
pub const RX_PROTO_4BEAT: u64 = 0;
pub const RX_PROTO_BATCH_PROD: u64 = 1;
pub const RX_PROTO_BATCH_PROD_RSS: u64 = 2;

/// Offset of lane `lane`'s 64 B `prod_idx` cache line inside Host `rx_zone`.
#[inline(always)]
pub const fn rx_meta_offset(lane: usize) -> usize {
    RX_META_BASE_OFF + (lane << 6)
}

/// Offset of lane `lane`'s 128 B `cons_idx` cache line inside BAR4 slot 15.
#[inline(always)]
pub const fn bar4_rx_cons_offset(lane: usize) -> usize {
    BAR4_RX_CONS_BASE_OFF + (lane << 7)
}

// =============================================================================
// 1. Card-Side Pristine 60 B Frame Packing & Batched `prod_idx` Line (`R2`/`R4`)
// =============================================================================

/// Pack an untouched 60 B wire frame (`w[0..8]`) into a 64 B `rx_zone` cell, placing `tail32`
/// (`0` for `R2/R3/R5`, or CN106 `NIX_CQE_HDR_S.tag` 32-bit HW RSS hash for `R4`) in bytes `[60..64)`.
/// Preserves ALL 60 bytes `[0..60)` bit-for-bit untouched (2 ALU ops vs 8 for 4-beat stamping!).
#[inline(always)]
pub const fn pack_raw60_pristine_words(mut w: [u64; 8], tail32: u32) -> [u64; 8] {
    w[7] = (w[7] & 0x0000_0000_ffff_ffff) | ((tail32 as u64) << 32);
    w
}

/// Fused register-only validation + pristine 60 B packing with optional `tail32` (`hw_rss_tag`).
#[inline(always)]
pub const fn check_and_pack_pristine_words(w: [u64; 8], tail32: u32) -> Option<[u64; 8]> {
    if raw60_op_net_mismatch(&w) == 0 {
        Some(pack_raw60_pristine_words(w, tail32))
    } else {
        None
    }
}

/// Build a full 64 B `PEM0 WC` notification cache line for `rx_meta[lane]` carrying `prod_idx`.
/// Writing a full 64 B line via `store64_gathered` guarantees immediate WC buffer flush and a
/// 100% full-line PCIe Posted Write (`ItoM` full-line into `saturn` DDIO L3, zero partial-line RMW).
#[inline(always)]
pub const fn pack_prod_meta_line(prod_idx: u64) -> [u64; 8] {
    [prod_idx, prod_idx, 0, 0, 0, 0, 0, prod_idx]
}

// =============================================================================
// 2. Host-Side RX Helpers (`R0` Reset, `R1` Zero/Min Reset, `R2` `prod_idx`, Verify)
// =============================================================================

/// Acquire-load `prod_idx` from `rx_meta[lane]` (`+0` of the 64 B metadata line).
#[inline(always)]
pub unsafe fn load_prod_idx(meta_ptr: *const u8) -> u64 {
    unsafe { (*meta_ptr.cast::<AtomicU64>()).load(Ordering::Acquire) }
}

/// `R0` pure RX-sink slot clear/reset: zeros `q0`, `q12`, and `q3` (3 stores to `rx_zone`,
/// dirtying the L1d cache line — models classic descriptor/flag-reset RX rings).
#[inline(always)]
pub unsafe fn reset_rx_slot_4beat_zero(rx_ptr: *mut u8) {
    unsafe {
        std::ptr::write_unaligned(rx_ptr as *mut u32, 0u32);
        std::ptr::write_unaligned(rx_ptr.add(30) as *mut u32, 0u32);
        std::ptr::write_unaligned(rx_ptr.add(60) as *mut u32, 0u32);
    }
}

/// `R1` minimal post-`MOVDIR64B` beat restore for E2E Maglev (`4-beat` protocol):
/// - `ONE_TO_ONE == true` (`split_4_4`): **0 stores** (`+60` already holds `rseq`, and `[30..34]`
///   holds `backend_ip = [10, 0, hi<=3, lo]` whose `lo16 (0x000a) != hi16`, so `q12` can NEVER
///   false-match `exp16 | (exp16 << 16)` for any `exp32` and any `bid < 2559`!).
/// - `ONE_TO_ONE == false` (`split_8_4`): restores ONLY `+60` (`1` store instead of `3`!).
#[inline(always)]
pub unsafe fn restore_rx_q3_only<const ONE_TO_ONE: bool>(rx_ptr: *mut u8, exp32: u32) {
    if !ONE_TO_ONE {
        unsafe {
            std::ptr::write_unaligned(rx_ptr.add(60) as *mut u32, exp32.to_le());
        }
    }
}

/// `R2`/`R4` zero-restore in-place Maglev packet patch before `MOVDIR64B`:
/// patches `dst_mac`/`csum`/`dst_ip` (or `dst_ip` only) + writes `bpos32` at `+60` for CN106
/// `tail60` TX ring. Because `R2`/`R4` never poll packet bytes for RX readiness, **0 post-`MOVDIR64B`
/// stores are needed even on `N:1` (`split_8_4`)**!
#[inline(always)]
pub unsafe fn patch_rx_cell_r2<const DST_IP_ONLY: bool>(
    rx_ptr: *mut u8,
    ent: &FastBackendEntry,
    bpos32: u32,
) {
    unsafe {
        if DST_IP_ONLY {
            std::ptr::write_unaligned(rx_ptr.add(30) as *mut u32, ent.ip_le.to_le());
        } else {
            let old_csum_le = std::ptr::read_unaligned(rx_ptr.add(24) as *const u16).to_le();
            let new_csum_le = ipv4_csum_with_delta_le(old_csum_le, ent.csum_delta_le);
            std::ptr::write_unaligned(rx_ptr as *mut u32, ent.dmac_lo32.to_le());
            std::ptr::write_unaligned(rx_ptr.add(4) as *mut u16, ent.dmac_hi16.to_le());
            std::ptr::write_unaligned(rx_ptr.add(24) as *mut u16, new_csum_le.to_le());
            std::ptr::write_unaligned(rx_ptr.add(30) as *mut u32, ent.ip_le.to_le());
        }
        std::ptr::write_unaligned(rx_ptr.add(60) as *mut u32, bpos32.to_le());
    }
}

/// Full 4-beat payload integrity check on an untouched `R2`/`R4` 60 B Maglev request packet
/// (used in Stage 0 `--verify-rx` to catch even a single torn byte across all four 16 B beats!).
#[inline(always)]
pub unsafe fn verify_pristine_rx_pkt(rx_ptr: *const u8) -> bool {
    let pkt = unsafe { std::slice::from_raw_parts(rx_ptr, RAW_PKT_BYTES) };
    // Beat 0 [0..16]: VIP MAC + EtherType 0x0800
    if pkt[0..6] != MAGLEV_VIP_MAC || pkt[12] != 0x08 || pkt[13] != 0x00 {
        return false;
    }
    // Beat 1 [16..32] & Beat 2 [32..48]: proto UDP (17), VIP IP [30..34], dst_port 80 [36..38]
    if pkt[23] != MAGLEV_PROTO_UDP
        || pkt[30..34] != MAGLEV_VIP_IP
        || u16::from_be_bytes([pkt[36], pkt[37]]) != MAGLEV_DST_PORT
    {
        return false;
    }
    // Beat 2/3 [42..60]: meta (rpc_seq, op=OP_NET), flow_tag, flow_id, payload_magic32
    let meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
    let (rpc_seq, op) = unpack_raw_meta(meta);
    if op != OP_NET || rpc_seq == 0 {
        return false;
    }
    let got_tag = u16::from_le_bytes([pkt[50], pkt[51]]);
    let flow_id = u32::from_le_bytes(pkt[52..56].try_into().unwrap());
    let got_magic = u32::from_le_bytes(pkt[56..60].try_into().unwrap());
    got_tag == flow_tag_for(flow_id, rpc_seq) && got_magic == payload_magic32(flow_id, rpc_seq)
}

/// Verify integrity of a 4-beat stamped `R0`/`R1` cell (`[0..4]` and `[30..34]` hold `rx_seq` stamps,
/// `[4..6]`, `[12..14]`, `[23]`, `[36..38]`, `[42..60]` hold untouched header/payload magic!).
#[inline(always)]
pub unsafe fn verify_stamped_rx_pkt(rx_ptr: *const u8) -> bool {
    let pkt = unsafe { std::slice::from_raw_parts(rx_ptr, RAW_PKT_BYTES) };
    if pkt[4] != MAGLEV_VIP_MAC[4]
        || pkt[5] != MAGLEV_VIP_MAC[5]
        || pkt[12] != 0x08
        || pkt[13] != 0x00
        || pkt[23] != MAGLEV_PROTO_UDP
        || u16::from_be_bytes([pkt[36], pkt[37]]) != MAGLEV_DST_PORT
    {
        return false;
    }
    let meta = u64::from_le_bytes(pkt[42..50].try_into().unwrap());
    let (rpc_seq, op) = unpack_raw_meta(meta);
    if op != OP_NET || rpc_seq == 0 {
        return false;
    }
    let got_tag = u16::from_le_bytes([pkt[50], pkt[51]]);
    let flow_id = u32::from_le_bytes(pkt[52..56].try_into().unwrap());
    let got_magic = u32::from_le_bytes(pkt[56..60].try_into().unwrap());
    got_tag == flow_tag_for(flow_id, rpc_seq) && got_magic == payload_magic32(flow_id, rpc_seq)
}

// =============================================================================
// 3. `R4`: Exact-5-Tuple Zero-Collision HW-RSS-Indexed Connection Table (`16 KiB`)
// =============================================================================

/// Extract exact 64-bit variable 5-tuple key `(src_ip_le | (ports_le << 32))` directly from `rx_ptr`.
/// Since `dst_ip == MAGLEV_VIP_IP` and `proto == UDP (17)` are already validated on CN106, this
/// uniquely identifies the 5-tuple with **ZERO possibility of hash collision**!
#[inline(always)]
pub unsafe fn load_exact_key64(rx_ptr: *const u8) -> u64 {
    unsafe {
        let sip = std::ptr::read_unaligned(rx_ptr.add(26) as *const u32).to_le() as u64;
        let ports = std::ptr::read_unaligned(rx_ptr.add(34) as *const u32).to_le() as u64;
        sip | (ports << 32)
    }
}

/// Load CN106 hardware `NIX_CQE_HDR_S.tag` (32-bit Toeplitz RSS hash) stashed in `rx_ptr[60..64]`.
#[inline(always)]
pub unsafe fn load_hw_rss_tag(rx_ptr: *const u8) -> u32 {
    unsafe { std::ptr::read_unaligned(rx_ptr.add(60) as *const u32) }.to_le()
}

/// One way inside a 4-way exact-5-tuple bucket (`16 B`, so 4 ways = exact `64 B` cache line!).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RssFlowWay {
    pub key64: u64,
    pub bid_meta: u64, // bit 0 = valid, bits 1..3 = FIFO cursor (way 0 only), bits 16..32 = bid
}

const _: () = assert!(size_of::<RssFlowWay>() == 16);

#[inline(always)]
const fn pack_bid_meta(bid: u16, meta: u16) -> u64 {
    ((bid as u64) << 16) | (meta as u64)
}

/// Core-private `1024`-entry 4-way FIFO-evict stateful connection table indexed by CN106 hardware
/// `NIX_CQE_HDR_S.tag` (`16 KiB`, 100% L1d-hot, 1 cache line per 4-way bucket).
///
/// - **HIT path**: 0 `jhash_3words` instructions! Exact 64-bit `(src_ip, src_port, dst_port)` match!
/// - **MISS path**: computes exact `jhash_3words` ONLY on miss to populate `lut[jh % 65537]`,
///   guaranteeing 100% bit-exact Eisenbud Maglev wire compatibility with `mercury` `mrv-raw-client`
///   and **ZERO collision-induced misrouting** across arbitrarily many flows!
#[repr(align(64))]
pub struct RssFlowTable {
    pub ways: [RssFlowWay; FLOW_ENTRIES],
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

impl Default for RssFlowTable {
    fn default() -> Self {
        Self::new()
    }
}

impl RssFlowTable {
    pub fn new() -> Self {
        Self {
            ways: [RssFlowWay::default(); FLOW_ENTRIES],
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    pub fn reset_all(&mut self) {
        self.ways.fill(RssFlowWay::default());
        self.hits = 0;
        self.misses = 0;
        self.evictions = 0;
    }

    pub fn reset_counters(&mut self) {
        self.hits = 0;
        self.misses = 0;
        self.evictions = 0;
    }

    #[inline(always)]
    pub fn lookup_or_insert_rss(
        &mut self,
        lut: &[u16; MAGLEV_M],
        hw_rss_tag: u32,
        key64: u64,
        hits: &mut u64,
    ) -> u16 {
        let bucket = ((hw_rss_tag as usize) & FLOW_BUCKET_MASK) << 2;

        let w0 = unsafe { *self.ways.get_unchecked(bucket) };
        if (w0.bid_meta & 1) == 0 {
            return self.insert_empty(lut, bucket, 0, key64);
        }
        if w0.key64 == key64 {
            *hits += 1;
            return (w0.bid_meta >> 16) as u16;
        }

        let w1 = unsafe { *self.ways.get_unchecked(bucket + 1) };
        if (w1.bid_meta & 1) == 0 {
            return self.insert_empty(lut, bucket, 1, key64);
        }
        if w1.key64 == key64 {
            *hits += 1;
            return (w1.bid_meta >> 16) as u16;
        }

        let w2 = unsafe { *self.ways.get_unchecked(bucket + 2) };
        if (w2.bid_meta & 1) == 0 {
            return self.insert_empty(lut, bucket, 2, key64);
        }
        if w2.key64 == key64 {
            *hits += 1;
            return (w2.bid_meta >> 16) as u16;
        }

        let w3 = unsafe { *self.ways.get_unchecked(bucket + 3) };
        if (w3.bid_meta & 1) == 0 {
            return self.insert_empty(lut, bucket, 3, key64);
        }
        if w3.key64 == key64 {
            *hits += 1;
            return (w3.bid_meta >> 16) as u16;
        }

        self.evict_and_insert(lut, bucket, w0, key64)
    }

    #[inline(always)]
    fn compute_maglev_bid(lut: &[u16; MAGLEV_M], key64: u64) -> u16 {
        let w0 = key64 as u32;
        let w1 = MAGLEV_VIP_IP_LE ^ (MAGLEV_PROTO_UDP as u32);
        let w2 = (key64 >> 32) as u32;
        let h = jhash_3words(w0, w1, w2, 0);
        unsafe { *lut.get_unchecked((h as usize) % MAGLEV_M) }
    }

    #[cold]
    #[inline(never)]
    fn insert_empty(
        &mut self,
        lut: &[u16; MAGLEV_M],
        bucket: usize,
        way: usize,
        key64: u64,
    ) -> u16 {
        let bid = Self::compute_maglev_bid(lut, key64);
        let new_w = RssFlowWay {
            key64,
            bid_meta: pack_bid_meta(bid, 1),
        };
        unsafe {
            if way == 0 {
                *self.ways.get_unchecked_mut(bucket) = new_w;
            } else {
                *self.ways.get_unchecked_mut(bucket + way) = new_w;
                let m0 = self.ways.get_unchecked(bucket).bid_meta;
                self.ways.get_unchecked_mut(bucket).bid_meta =
                    (m0 & !0xffffu64) | (((way as u64) << 1) | 1u64);
            }
        }
        self.misses += 1;
        bid
    }

    #[inline(always)]
    fn evict_and_insert(
        &mut self,
        lut: &[u16; MAGLEV_M],
        bucket: usize,
        w0: RssFlowWay,
        key64: u64,
    ) -> u16 {
        let bid = Self::compute_maglev_bid(lut, key64);
        let victim = (((w0.bid_meta >> 1) as usize) + 1) & (FLOW_ENTRIES_PER_BUCKET - 1);
        let new_w = RssFlowWay {
            key64,
            bid_meta: pack_bid_meta(bid, 1),
        };
        let m0_meta = (w0.bid_meta & !0xffffu64) | (((victim as u64) << 1) | 1u64);
        let k0_next = if victim == 0 { key64 } else { w0.key64 };
        let m0_next = if victim == 0 { new_w.bid_meta } else { m0_meta };
        unsafe {
            *self.ways.get_unchecked_mut(bucket + victim) = new_w;
            let slot0 = self.ways.get_unchecked_mut(bucket);
            slot0.key64 = k0_next;
            slot0.bid_meta = m0_next;
        }
        self.misses += 1;
        self.evictions += 1;
        bid
    }
}

// =============================================================================
// 4. Throughput-Bound Independent Per-Packet App Compute (`--app-rounds R`)
// =============================================================================

/// Per-packet **independent** application compute work (ZERO multi-cycle loop-carried dependency
/// between packet `i` and packet `i+1`!) so Golden Cove OoO overlaps across packets and saturates
/// strictly on decode/issue/ALU throughput — ensuring EVERY Host-RX instruction & load saved by
/// `R0 -> R4` translates directly into measurable PMU `cycles/pkt` & `Mpps` gains!
///
/// Each round runs one `jhash_3words` (~21 ALU ops / ~33 instructions) over packet payload words.
#[inline(always)]
pub unsafe fn run_app_compute_rounds(rx_ptr: *const u8, rounds: u32) -> u32 {
    if rounds == 0 {
        return 0;
    }
    let a0 = unsafe { std::ptr::read_unaligned(rx_ptr.add(42) as *const u32) }.to_le();
    let a1 = unsafe { std::ptr::read_unaligned(rx_ptr.add(52) as *const u32) }.to_le();
    let mut a2 = unsafe { std::ptr::read_unaligned(rx_ptr.add(56) as *const u32) }.to_le();
    let mut r = 0u32;
    while r < rounds {
        a2 = jhash_3words(a0, a1, a2, r);
        r += 1;
    }
    a2
}

// =============================================================================
// 5. Arch-Specific Helpers (`aarch64` CQE tag + barriers; `x86_64` UMONITOR/UMWAIT)
// =============================================================================

#[cfg(target_arch = "aarch64")]
pub mod cn106_ext {
    use std::arch::asm;

    /// Read `NIX_CQE_HDR_S.tag` (32-bit hardware Toeplitz RSS hash at `cq_base + 0`, bits `[31:0]`).
    #[inline(always)]
    pub unsafe fn load_cqe_rss_tag(cq_base: *const u8) -> u32 {
        let tag: u32;
        unsafe {
            asm!(
                "ldr {t:w}, [{p}, #0]",
                p = in(reg) cq_base,
                t = out(reg) tag,
                options(nostack, preserves_flags, readonly),
            );
        }
        tag
    }

    /// Outer-shareable store completion barrier (`dsb oshst`): waits until all prior Normal-NC
    /// (`PEM0 WC`) stores drain from the core store/WC buffers into PEM0's strictly-ordered queue.
    #[inline(always)]
    pub unsafe fn dsb_oshst() {
        unsafe {
            asm!("dsb oshst", options(nostack, preserves_flags));
        }
    }

    /// Plain non-cached 64-bit load (`ldr x, [p]`) for reading BAR4 `MT_NORMAL_NC` `cons_idx`.
    #[inline(always)]
    pub unsafe fn load_u64_nc(ptr: *const u8) -> u64 {
        let v: u64;
        unsafe {
            asm!(
                "ldr {v}, [{p}]",
                p = in(reg) ptr,
                v = out(reg) v,
                options(nostack, preserves_flags, readonly),
            );
        }
        v
    }
}

#[cfg(target_arch = "x86_64")]
pub mod waitpkg {
    use std::arch::asm;
    use std::arch::x86_64::__cpuid_count;

    /// Check `CPUID.(EAX=7, ECX=0):ECX[5]` (`WAITPKG` = `UMONITOR`/`UMWAIT`/`TPAUSE`).
    pub fn has_waitpkg() -> bool {
        #[allow(unused_unsafe)]
        let ecx = unsafe { __cpuid_count(7, 0) }.ecx;
        (ecx & (1 << 5)) != 0
    }

    /// Arm userspace address-range monitor on the 64 B cache line containing `ptr`.
    /// Must be followed by a re-check of the monitored memory before invoking [`umwait`].
    #[inline(always)]
    pub unsafe fn umonitor(ptr: *const u8) {
        unsafe {
            asm!(
                "umonitor {p}",
                p = in(reg) ptr,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Sleep until either a store/DMA (`ItoM`) modifies the cache line armed by [`umonitor`]
    /// or `RDTSC` reaches `deadline_tsc`.
    /// - `c01 == true` (`ctrl = 1`): `C0.1` light wait (faster wakeup).
    /// - `c01 == false` (`ctrl = 0`): `C0.2` deep power-saving wait (lower unhalted power).
    /// Returns `true` if timed out (`CF = 1`), `false` if woken by monitored line / event (`CF = 0`).
    #[inline(always)]
    pub unsafe fn umwait(c01: bool, deadline_tsc: u64) -> bool {
        let ctrl: u32 = if c01 { 1 } else { 0 };
        let lo = deadline_tsc as u32;
        let hi = (deadline_tsc >> 32) as u32;
        let cf: u8;
        unsafe {
            asm!(
                "umwait {ctrl:e}",
                "setc {cf}",
                ctrl = in(reg) ctrl,
                in("eax") lo,
                in("edx") hi,
                cf = out(reg_byte) cf,
                options(nostack),
            );
        }
        cf != 0
    }

    /// Timed userspace power-optimized pause (`TPAUSE`) until `RDTSC` reaches `deadline_tsc`
    /// (or OS `IA32_UMWAIT_CONTROL.max_time` expires, returning `true` when `CF = 1`).
    /// - `c01 == true`: `C0.1` light wait; `c01 == false`: `C0.2` deeper power-saving wait.
    #[inline(always)]
    pub unsafe fn tpause(c01: bool, deadline_tsc: u64) -> bool {
        let ctrl: u32 = if c01 { 1 } else { 0 };
        let lo = deadline_tsc as u32;
        let hi = (deadline_tsc >> 32) as u32;
        let cf: u8;
        unsafe {
            asm!(
                "tpause {ctrl:e}",
                "setc {cf}",
                ctrl = in(reg) ctrl,
                in("eax") lo,
                in("edx") hi,
                cf = out(reg_byte) cf,
                options(nostack),
            );
        }
        cf != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mrv282::ipv4_checksum;

    #[test]
    fn test_layout_non_overlapping_and_aligned() {
        assert_eq!(RX_META_BASE_OFF % 64, 0);
        assert!(RX_META_BASE_OFF >= CREDIT_BASE_OFF + MAX_RAW_LANES * 128);
        assert!(RX_META_BASE_OFF + MAX_RAW_LANES * RX_META_STRIDE <= mrv195::RX_ZONE_BYTES);
        assert_eq!(BAR4_RX_CONS_BASE_OFF % 128, 0);
        assert!(BAR4_RX_CONS_BASE_OFF > CTRL_CARD_RX_PROTO + 64);
        assert!(
            BAR4_RX_CONS_BASE_OFF + MAX_RAW_LANES * BAR4_RX_CONS_STRIDE
                < testbed::inline::READY_OFFSET
        );
        for l in 0..MAX_RAW_LANES {
            assert_eq!(rx_meta_offset(l) % 64, 0);
            assert_eq!(bar4_rx_cons_offset(l) % 128, 0);
        }
    }

    #[test]
    fn test_pristine_pack_and_verify() {
        let mut raw = [0u8; 64];
        build_raw_maglev_request((&mut raw[..60]).try_into().unwrap(), 3, (3u64 << 40) | 777, 42, OP_NET);
        let words: [u64; 8] = unsafe { std::ptr::read_unaligned(raw.as_ptr() as *const [u64; 8]) };
        let hw_tag = 0x1234_abcd_u32;
        let packed = check_and_pack_pristine_words(words, hw_tag).expect("valid OP_NET frame");
        let mut out = [0u8; 64];
        unsafe { std::ptr::write_unaligned(out.as_mut_ptr() as *mut [u64; 8], packed) };
        assert_eq!(&out[..60], &raw[..60], "60 B wire frame must remain bit-exact untouched");
        assert_eq!(unsafe { load_hw_rss_tag(out.as_ptr()) }, hw_tag);
        assert!(unsafe { verify_pristine_rx_pkt(out.as_ptr()) });

        // Corrupt a single byte in each of the 4 x 16 B beats and verify detection!
        for &off in &[0usize, 12, 23, 30, 36, 49, 51, 55, 59] {
            let mut bad = out;
            bad[off] ^= 0x01;
            assert!(!unsafe { verify_pristine_rx_pkt(bad.as_ptr()) }, "missed corruption at off={off}");
        }
    }

    #[test]
    fn test_r1_zero_q12_restore_mathematical_non_collision() {
        // Exhaustively prove: for ALL 1000 backends and ALL 65536 values of exp16,
        // `backend_ip_le` at `[30..34]` NEVER equals `exp16 | (exp16 << 16)`.
        let shared = FastMaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        for bid in 0..MAGLEV_DEFAULT_BACKENDS {
            let ip_le = shared.backends[bid].ip_le;
            let lo16 = ip_le & 0xffff;
            let hi16 = ip_le >> 16;
            assert_ne!(
                lo16, hi16,
                "backend {bid} ip_le={ip_le:#010x} has lo16 == hi16!"
            );
        }
        // Also verify full patch + restore_rx_q3_only across 5 wraps on both ONE_TO_ONE and N:1.
        let mut slot = Aligned64([0u8; 64]);
        for wrap in 0u64..5 {
            let rseq = 1 + wrap * (RX_SLOTS_PER_LANE as u64);
            let bpos = 1 + wrap * 2 * (RX_SLOTS_PER_LANE as u64);
            let mut raw = [0u8; 64];
            build_raw_maglev_request((&mut raw[..60]).try_into().unwrap(), 0, rseq, 7, OP_NET);
            let w: [u64; 8] = unsafe { std::ptr::read_unaligned(raw.as_ptr() as *const [u64; 8]) };
            let cell = check_and_pack_raw60_words(w, rseq).unwrap();
            unsafe { std::ptr::write_unaligned(slot.0.as_mut_ptr() as *mut [u64; 8], cell) };
            assert_eq!(unsafe { poll_rx_inplace(slot.0.as_ptr(), rseq) }, RxPollStatus::Ready);
            unsafe {
                patch_rx_cell_inplace::<false, false>(slot.0.as_mut_ptr(), &shared.backends[42], bpos as u32);
                assert_eq!(ipv4_checksum((&slot.0[14..34]).try_into().unwrap()), 0);
                restore_rx_q3_only::<false>(slot.0.as_mut_ptr(), rseq as u32);
            }
            // Next wrap sequence MUST NOT false-match either q3 OR q12!
            let next_rseq = rseq + (RX_SLOTS_PER_LANE as u64);
            assert_eq!(unsafe { poll_rx_inplace(slot.0.as_ptr(), next_rseq) }, RxPollStatus::Empty);
            assert!(!unsafe { verify_beats_q0_q12_inplace(slot.0.as_ptr(), next_rseq as u32) });
        }
    }

    #[test]
    fn test_rss_flow_table_exact_5tuple_zero_collision_and_fifo() {
        let shared = FastMaglevShared::new(MAGLEV_DEFAULT_BACKENDS);
        let mut tbl = RssFlowTable::new();
        let mut hits = 0u64;

        // 1. Force 16 distinct flows to collide on the EXACT SAME 32-bit `hw_rss_tag`!
        //    Every single one MUST still map to its exact Eisenbud `jhash` backend (0 misrouted!).
        let forced_tag = 0xdead_0055_u32;
        let mut pkt = [0u8; 64];
        for fid in 0u32..64 {
            build_raw_maglev_request((&mut pkt[..60]).try_into().unwrap(), 0, (fid + 1) as u64, fid, OP_NET);
            let exp_bid = shared.raw.reference_backend(&pkt[..60]);
            let key64 = unsafe { load_exact_key64(pkt.as_ptr()) };
            let got_bid = tbl.lookup_or_insert_rss(&shared.lut, forced_tag, key64, &mut hits);
            assert_eq!(got_bid, exp_bid, "collision mismatch for fid={fid}");
        }
        assert_eq!(tbl.misses, 64);
        assert_eq!(tbl.evictions, 60); // 4 ways in bucket -> 60 evictions

        // 2. Cached 16-flow steady state: 100% hits after cold warm-up, bit-exact backends.
        tbl.reset_all();
        hits = 0;
        for round in 0..10 {
            for fid in 0u32..16 {
                build_raw_maglev_request((&mut pkt[..60]).try_into().unwrap(), 0, (round * 16 + fid + 1) as u64, fid, OP_NET);
                let exp_bid = shared.raw.reference_backend(&pkt[..60]);
                let key64 = unsafe { load_exact_key64(pkt.as_ptr()) };
                // Arbitrary deterministic 32-bit RSS tag per flow
                let fake_rss = fid.wrapping_mul(0x9e37_79b1) ^ 0x55aa_1234;
                let got_bid = tbl.lookup_or_insert_rss(&shared.lut, fake_rss, key64, &mut hits);
                assert_eq!(got_bid, exp_bid);
            }
        }
        assert_eq!(tbl.misses, 16);
        assert_eq!(hits, 144);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_waitpkg_umonitor_umwait_wake_on_store() {
        if !waitpkg::has_waitpkg() {
            return;
        }
        use std::sync::Arc;
        #[repr(align(64))]
        struct Line(AtomicU64);
        let line = Arc::new(Line(AtomicU64::new(0)));
        let line_w = Arc::clone(&line);
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            line_w.0.store(1, Ordering::Release);
        });
        let ptr = (&line.0 as *const AtomicU64) as *const u8;
        let mut woke_by_store = false;
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_millis(50) {
            unsafe { waitpkg::umonitor(ptr) };
            if line.0.load(Ordering::Acquire) != 0 {
                woke_by_store = true;
                break;
            }
            let now = unsafe { core::arch::x86_64::_rdtsc() };
            let _ = unsafe { waitpkg::umwait(true, now.wrapping_add(80_000)) };
            if line.0.load(Ordering::Acquire) != 0 {
                woke_by_store = true;
                break;
            }
        }
        t.join().unwrap();
        assert!(woke_by_store && line.0.load(Ordering::Acquire) == 1);
        // Also verify `tpause` honors explicit TSC deadline (~10k ticks).
        let t_a = unsafe { core::arch::x86_64::_rdtsc() };
        let _ = unsafe { waitpkg::tpause(false, t_a.wrapping_add(10_000)) };
        let t_b = unsafe { core::arch::x86_64::_rdtsc() };
        assert!(t_b.wrapping_sub(t_a) >= 9_000, "tpause returned early: {}", t_b.wrapping_sub(t_a));
    }
}
