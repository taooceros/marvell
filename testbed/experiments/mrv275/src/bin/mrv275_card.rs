//! MRV-275 CN106 card-side benchmark (aarch64, root):
//! Head-to-head single-variable comparison (MRV-82) of:
//!   1. `tail60 + vec4` (`64 B` wire / `60 B` L2, Ethernet 4 B FCS tail-stash, ZERO L3 writeback!):
//!      Scalar `8 B` control-word-only `MT_NORMAL_NC` read (`u1 / u4 / u8 / adapt-u4 / adapt-u8`,
//!      ZERO SIMD `q` registers, ZERO stack spills, ZERO full-64 B read) + double-buffered inline
//!      `vec4` `df=1` `len=60`.
//!   2. `toggle64`: BAR4 in-place `3 x MT_NORMAL_NC strb` (`+15, +31, +47`) + single amortized
//!      batch-tail `dsb st` + `vec4` (`B = 1, 16, 64`, both `full` `2x ldp q` and `ctrl` scalar 4-beat)
//!      vs register-strip `LMT-IMM` (`K = 1, 16`, MRV-272 champion).
//!   3. `toggle256` (`256 B` wire / `252 B` L2): 4 scalar NC control reads (`+63, +127, +191, +248`)
//!      + `3 x NC strb` + batch-tail `dsb st` + `vec4` (`B = 1, 16, 64`)
//!      vs `LMT-Hybrid` (42 B inline LMT hdr + 210 B `SG1 df=1`, `K = 1, 16`)
//!      vs `l1copy-vec4` (full 256 B NC read + copy to core-local L1 TX ring + `vec4`).
//!
//! Enforces:
//!   - `bar4_mair.ko` (`enable_custom_mair=0`, standard Linux `MT_NORMAL_NC (0x44)`, zero `MAIR_EL1` edit)
//!   - MRV-26 BAR4 slot-15 lease (`10.10.0.2:7526`) + automatic restore on exit
//!   - `pem_wc.ko` outbound regions strictly within `248..=255`
//!   - `fc_mem`-gated credit return (`dpdk_sys_cn10k_tx_fc_used_sqbs`) so host NEVER overwrites
//!     in-flight zero-copy `vec4` / `LMT-Hybrid` BAR4 slots under backpressure!
//!   - Compile-time const-generic worker specialization (zero runtime dispatch, zero register spills!)
//!   - 100.0% non-multiplexed Card PMU (`tad` + `armv8_pmuv3`).

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv275_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::arch::aarch64::{uint64x2_t, vgetq_lane_u64};
    use std::arch::asm;
    use std::error::Error;
    use std::ffi::{CStr, CString};
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::raw::{c_char, c_void};
    use std::os::unix::fs::FileExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk_sys as ffi;
    use mrv275::{
        CELL_STRIDE_64, CELL_STRIDE_256, CREDIT_LINE_OFFSET, CreditCell, HOST_MZ_BYTES,
        MAX_CARD_CORES, REPLY_RING_SLOTS, REPLY_SLOT_STRIDE, RING_BYTES_PER_CORE, RING_SLOTS_64,
        RING_SLOTS_256, ReplyCell, SIGN_BIT, SLOT_BYTES, ScalarToggleStatus, Tail60Status,
        UNMATCHED_DST_MAC, WireProto, build_hdr48_apad6, check_scalar_toggle_4, check_tail60_w7,
        decode_toggle256_full, fc_safe_credit, parse_mac, payload_tag, phase_bit_for_seq_slots,
        vec4_steor_args,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::pmu::{PerfCounter, PerfSample};

    const TX_DESC: u16 = 4096;
    const L1_RING_SLOTS: usize = 8192;
    const L1_RING_MASK: usize = L1_RING_SLOTS - 1;

    // Const-generic tags for zero-overhead monomorphization
    const P_TAIL60: u8 = 0;
    const P_TOGGLE64: u8 = 1;
    const P_TOGGLE256: u8 = 2;

    const TX_NONE: u8 = 0;
    const TX_LMT_IMM: u8 = 1;
    const TX_VEC4: u8 = 2;
    const TX_NC_STRB_VEC4: u8 = 3;
    const TX_LMT_HYBRID: u8 = 4;
    const TX_L1COPY_VEC4: u8 = 5;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Topo {
        Sf1c,
        Mf4c,
    }

    impl Topo {
        fn as_str(self) -> &'static str {
            match self {
                Self::Sf1c => "sf1c",
                Self::Mf4c => "mf4c",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum ProtoArg {
        Tail60,
        Toggle64,
        Toggle256,
    }

    impl ProtoArg {
        fn as_wire(self) -> WireProto {
            match self {
                Self::Tail60 => WireProto::Tail60,
                Self::Toggle64 => WireProto::Toggle64,
                Self::Toggle256 => WireProto::Toggle256,
            }
        }
        fn as_str(self) -> &'static str {
            match self {
                Self::Tail60 => "tail60",
                Self::Toggle64 => "toggle64",
                Self::Toggle256 => "toggle256",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum ReadWidth {
        /// Scalar control-word-only NC read (`1 x ldr` on `tail60`; `3 x ldrb + 1 x ldr` on `toggle64`/`toggle256`).
        Ctrl,
        /// Full 64 B (`2 x ldp q`) or 256 B (`8 x ldp q`) BAR4 NC read.
        Full,
    }

    impl ReadWidth {
        fn as_str(self) -> &'static str {
            match self {
                Self::Ctrl => "ctrl",
                Self::Full => "full",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum PollMode {
        /// Single-slot sequential poll.
        U1,
        /// Static 4-slot software NC load-pipelining (`MLP = 4`).
        U4,
        /// Static 8-slot software NC load-pipelining (`MLP = 8` on `tail60`; `u4` on 4-beat/4-line).
        U8,
        /// Hit-adaptive `u1 <-> u4` (zero lookahead tax at `W=1`, `u4` burst on `>= 4` consec hits).
        AdaptU4,
        /// Hit-adaptive `u1 <-> u8` (zero lookahead tax at `W=1`, `u8` burst on `>= 4` consec hits).
        AdaptU8,
    }

    impl PollMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::U1 => "u1",
                Self::U4 => "u4",
                Self::U8 => "u8",
                Self::AdaptU4 => "adapt-u4",
                Self::AdaptU8 => "adapt-u8",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum TxMode {
        /// Pure BAR4 poll (+ optional in-place NC strb) floor, no `eth0` TX.
        None,
        /// Double-buffered hardware LMT-line inline `NIX_SEND_IMM_S` (`60 B` L2, `K <= 16`).
        LmtImm,
        /// Zero-writeback `vec4` `df=1` (`tail60` `len=60`, 4 pkts/LMT line, `B <= 64`).
        Vec4,
        /// BAR4 in-place `3 x MT_NORMAL_NC strb` + single batch-tail `dsb st` + `vec4` `df=1` (`B <= 64`).
        NcStrbVec4,
        /// `256 B` BAR4 in-place `3 x NC strb` + batch-tail `dsb st` + `LMT-Hybrid` (42 B inline hdr + 210 B `SG1 df=1`, `K <= 16`).
        LmtHybrid,
        /// `256 B` full NC read + register restore + copy to core-local L1 TX ring + `vec4` `df=1` (`B <= 64`).
        L1copyVec4,
    }

    impl TxMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::None => "none",
                Self::LmtImm => "lmt-imm",
                Self::Vec4 => "vec4",
                Self::NcStrbVec4 => "nc-strb-vec4",
                Self::LmtHybrid => "lmt-hybrid",
                Self::L1copyVec4 => "l1copy-vec4",
            }
        }
        fn uses_eth0(self) -> bool {
            self != Self::None
        }
        fn needs_w16(self) -> bool {
            matches!(self, Self::LmtImm | Self::LmtHybrid)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkMode {
        Oneway,
        Closed,
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Topo::Sf1c)]
        topo: Topo,
        #[arg(long, value_enum, default_value_t = ProtoArg::Tail60)]
        proto: ProtoArg,
        #[arg(long, value_enum, default_value_t = ReadWidth::Ctrl)]
        read_width: ReadWidth,
        #[arg(long, value_enum, default_value_t = PollMode::AdaptU8)]
        poll_mode: PollMode,
        #[arg(long, value_enum, default_value_t = TxMode::Vec4)]
        tx_mode: TxMode,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        /// Dynamic batch upper cap (`1..=16` for `lmt-imm`/`lmt-hybrid`, `1..=64` for `vec4`/`nc-strb-vec4`/`l1copy-vec4`).
        #[arg(long, default_value_t = 64)]
        dyn_max: usize,
        /// Destination MAC for `lmt-hybrid` inline header (other paths transmit host-encoded header bytes).
        #[arg(long)]
        dst_mac: Option<String>,
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_dev: String,
        #[arg(long, default_value = lease::DEFAULT_ADDR)]
        control: String,
        #[arg(long, default_value = "10.10.0.2:7527")]
        rpc: String,
        #[arg(long, default_value_t = 64)]
        credit_step: u64,
        #[arg(long)]
        restore: bool,
    }

    // -------------------------------------------------------------------------
    // Explicit ARM64 Scalar / NEON / NC strb / LMT primitives (zero FFI!)
    // -------------------------------------------------------------------------

    #[inline(always)]
    unsafe fn load_1x_w7(p: *const u8) -> u64 {
        let w7: u64;
        unsafe {
            asm!(
                "ldr {w7}, [{p}, #56]",
                p = in(reg) p,
                w7 = out(reg) w7,
                options(nostack, preserves_flags),
            );
        }
        w7
    }

    #[inline(always)]
    unsafe fn load_4x_w7_contig(p0: *const u8) -> (u64, u64, u64, u64) {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        unsafe {
            asm!(
                "ldr {r0}, [{p}, #56]",
                "ldr {r1}, [{p}, #184]",
                "ldr {r2}, [{p}, #312]",
                "ldr {r3}, [{p}, #440]",
                p = in(reg) p0,
                r0 = out(reg) r0,
                r1 = out(reg) r1,
                r2 = out(reg) r2,
                r3 = out(reg) r3,
                options(nostack, preserves_flags),
            );
        }
        (r0, r1, r2, r3)
    }

    #[inline(always)]
    unsafe fn load_8x_w7_contig(p0: *const u8) -> (u64, u64, u64, u64, u64, u64, u64, u64) {
        let (r0, r1, r2, r3, r4, r5, r6, r7): (u64, u64, u64, u64, u64, u64, u64, u64);
        unsafe {
            asm!(
                "ldr {r0}, [{p}, #56]",
                "ldr {r1}, [{p}, #184]",
                "ldr {r2}, [{p}, #312]",
                "ldr {r3}, [{p}, #440]",
                "ldr {r4}, [{p}, #568]",
                "ldr {r5}, [{p}, #696]",
                "ldr {r6}, [{p}, #824]",
                "ldr {r7}, [{p}, #952]",
                p = in(reg) p0,
                r0 = out(reg) r0,
                r1 = out(reg) r1,
                r2 = out(reg) r2,
                r3 = out(reg) r3,
                r4 = out(reg) r4,
                r5 = out(reg) r5,
                r6 = out(reg) r6,
                r7 = out(reg) r7,
                options(nostack, preserves_flags),
            );
        }
        (r0, r1, r2, r3, r4, r5, r6, r7)
    }

    /// ARMv8 architectural address dependency (`dep = w ^ w`, `out = p + dep`):
    /// guarantees subsequent `MT_NORMAL_NC` loads through `out` execute strictly after the
    /// load producing `dep_word`, WITHOUT stalling unrelated pipeline ops like `dmb ishld`!
    #[inline(always)]
    unsafe fn addr_dep_ptr(p: *const u8, dep_word: u64) -> *const u8 {
        let out: *const u8;
        unsafe {
            asm!(
                "eor {out}, {w}, {w}",
                "add {out}, {p}, {out}",
                p = in(reg) p,
                w = in(reg) dep_word,
                out = out(reg) out,
                options(nostack, preserves_flags),
            );
        }
        out
    }
    #[inline(always)]
    unsafe fn load_toggle64_b3(p: *const u8) -> (u8, u8, u8) {
        let (b0, b1, b2): (u32, u32, u32);
        unsafe {
            asm!(
                "ldrb {b0:w}, [{p}, #15]",
                "ldrb {b1:w}, [{p}, #31]",
                "ldrb {b2:w}, [{p}, #47]",
                p = in(reg) p,
                b0 = out(reg) b0,
                b1 = out(reg) b1,
                b2 = out(reg) b2,
                options(nostack, preserves_flags),
            );
        }
        (b0 as u8, b1 as u8, b2 as u8)
    }

    #[inline(always)]
    unsafe fn load_toggle64_b3_4_contig(
        p0: *const u8,
    ) -> ((u8, u8, u8), (u8, u8, u8), (u8, u8, u8), (u8, u8, u8)) {
        let (a0, b0, c0, a1, b1, c1, a2, b2, c2, a3, b3, c3): (
            u32, u32, u32, u32, u32, u32, u32, u32, u32, u32, u32, u32,
        );
        unsafe {
            asm!(
                "ldrb {a0:w}, [{p}, #15]",
                "ldrb {b0:w}, [{p}, #31]",
                "ldrb {c0:w}, [{p}, #47]",
                "ldrb {a1:w}, [{p}, #143]",
                "ldrb {b1:w}, [{p}, #159]",
                "ldrb {c1:w}, [{p}, #175]",
                "ldrb {a2:w}, [{p}, #271]",
                "ldrb {b2:w}, [{p}, #287]",
                "ldrb {c2:w}, [{p}, #303]",
                "ldrb {a3:w}, [{p}, #399]",
                "ldrb {b3:w}, [{p}, #415]",
                "ldrb {c3:w}, [{p}, #431]",
                p = in(reg) p0,
                a0 = out(reg) a0, b0 = out(reg) b0, c0 = out(reg) c0,
                a1 = out(reg) a1, b1 = out(reg) b1, c1 = out(reg) c1,
                a2 = out(reg) a2, b2 = out(reg) b2, c2 = out(reg) c2,
                a3 = out(reg) a3, b3 = out(reg) b3, c3 = out(reg) c3,
                options(nostack, preserves_flags),
            );
        }
        (
            (a0 as u8, b0 as u8, c0 as u8),
            (a1 as u8, b1 as u8, c1 as u8),
            (a2 as u8, b2 as u8, c2 as u8),
            (a3 as u8, b3 as u8, c3 as u8),
        )
    }

    #[inline(always)]
    unsafe fn load_1x_w31(p: *const u8) -> u64 {
        let w31: u64;
        unsafe {
            asm!(
                "ldr {w31}, [{p}, #248]",
                p = in(reg) p,
                w31 = out(reg) w31,
                options(nostack, preserves_flags),
            );
        }
        w31
    }

    #[inline(always)]
    unsafe fn load_4x_w31_contig(p0: *const u8) -> (u64, u64, u64, u64) {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        unsafe {
            asm!(
                "ldr {r0}, [{p}, #248]",
                "ldr {r1}, [{p}, #504]",
                "ldr {r2}, [{p}, #760]",
                "ldr {r3}, [{p}, #1016]",
                p = in(reg) p0,
                r0 = out(reg) r0,
                r1 = out(reg) r1,
                r2 = out(reg) r2,
                r3 = out(reg) r3,
                options(nostack, preserves_flags),
            );
        }
        (r0, r1, r2, r3)
    }

    #[inline(always)]
    unsafe fn store_toggle64_strb3(p: *mut u8, rb0: u8, rb1: u8, rb2: u8) {
        unsafe {
            asm!(
                "strb {rb0:w}, [{p}, #15]",
                "strb {rb1:w}, [{p}, #31]",
                "strb {rb2:w}, [{p}, #47]",
                p = in(reg) p,
                rb0 = in(reg) rb0 as u32,
                rb1 = in(reg) rb1 as u32,
                rb2 = in(reg) rb2 as u32,
                options(nostack, preserves_flags),
            );
        }
    }

    #[inline(always)]
    unsafe fn load_toggle256_b3(p: *const u8) -> (u8, u8, u8) {
        let (b0, b1, b2): (u32, u32, u32);
        unsafe {
            asm!(
                "ldrb {b0:w}, [{p}, #63]",
                "ldrb {b1:w}, [{p}, #127]",
                "ldrb {b2:w}, [{p}, #191]",
                p = in(reg) p,
                b0 = out(reg) b0,
                b1 = out(reg) b1,
                b2 = out(reg) b2,
                options(nostack, preserves_flags),
            );
        }
        (b0 as u8, b1 as u8, b2 as u8)
    }

    #[inline(always)]
    unsafe fn load_toggle256_b3_4_contig(
        p0: *const u8,
    ) -> ((u8, u8, u8), (u8, u8, u8), (u8, u8, u8), (u8, u8, u8)) {
        let (a0, b0, c0, a1, b1, c1, a2, b2, c2, a3, b3, c3): (
            u32, u32, u32, u32, u32, u32, u32, u32, u32, u32, u32, u32,
        );
        unsafe {
            asm!(
                "ldrb {a0:w}, [{p}, #63]",
                "ldrb {b0:w}, [{p}, #127]",
                "ldrb {c0:w}, [{p}, #191]",
                "ldrb {a1:w}, [{p}, #319]",
                "ldrb {b1:w}, [{p}, #383]",
                "ldrb {c1:w}, [{p}, #447]",
                "ldrb {a2:w}, [{p}, #575]",
                "ldrb {b2:w}, [{p}, #639]",
                "ldrb {c2:w}, [{p}, #703]",
                "ldrb {a3:w}, [{p}, #831]",
                "ldrb {b3:w}, [{p}, #895]",
                "ldrb {c3:w}, [{p}, #959]",
                p = in(reg) p0,
                a0 = out(reg) a0, b0 = out(reg) b0, c0 = out(reg) c0,
                a1 = out(reg) a1, b1 = out(reg) b1, c1 = out(reg) c1,
                a2 = out(reg) a2, b2 = out(reg) b2, c2 = out(reg) c2,
                a3 = out(reg) a3, b3 = out(reg) b3, c3 = out(reg) c3,
                options(nostack, preserves_flags),
            );
        }
        (
            (a0 as u8, b0 as u8, c0 as u8),
            (a1 as u8, b1 as u8, c1 as u8),
            (a2 as u8, b2 as u8, c2 as u8),
            (a3 as u8, b3 as u8, c3 as u8),
        )
    }

    #[inline(always)]
    unsafe fn store_toggle256_strb3(p: *mut u8, rb0: u8, rb1: u8, rb2: u8) {
        unsafe {
            asm!(
                "strb {rb0:w}, [{p}, #63]",
                "strb {rb1:w}, [{p}, #127]",
                "strb {rb2:w}, [{p}, #191]",
                p = in(reg) p,
                rb0 = in(reg) rb0 as u32,
                rb1 = in(reg) rb1 as u32,
                rb2 = in(reg) rb2 as u32,
                options(nostack, preserves_flags),
            );
        }
    }

    #[inline(always)]
    unsafe fn load_64b_ldpq_regs(at: *const u8) -> [uint64x2_t; 4] {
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

    #[inline(always)]
    unsafe fn load_4x64b_ldpq_regs(
        p0: *const u8,
        p1: *const u8,
        p2: *const u8,
        p3: *const u8,
    ) -> (
        [uint64x2_t; 4],
        [uint64x2_t; 4],
        [uint64x2_t; 4],
        [uint64x2_t; 4],
    ) {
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
        (
            [q0, q1, q2, q3],
            [q4, q5, q6, q7],
            [q8, q9, q10, q11],
            [q12, q13, q14, q15],
        )
    }

    #[inline(always)]
    unsafe fn load_256b_ldpq_words(p: *const u8) -> [[u64; 8]; 4] {
        let (a0, a1, a2, a3) = unsafe { load_4x64b_ldpq_regs(p, p.add(64), p.add(128), p.add(192)) };
        let qs = [a0, a1, a2, a3];
        let mut out = [[0u64; 8]; 4];
        for l in 0..4 {
            out[l][0] = unsafe { vgetq_lane_u64::<0>(qs[l][0]) };
            out[l][1] = unsafe { vgetq_lane_u64::<1>(qs[l][0]) };
            out[l][2] = unsafe { vgetq_lane_u64::<0>(qs[l][1]) };
            out[l][3] = unsafe { vgetq_lane_u64::<1>(qs[l][1]) };
            out[l][4] = unsafe { vgetq_lane_u64::<0>(qs[l][2]) };
            out[l][5] = unsafe { vgetq_lane_u64::<1>(qs[l][2]) };
            out[l][6] = unsafe { vgetq_lane_u64::<0>(qs[l][3]) };
            out[l][7] = unsafe { vgetq_lane_u64::<1>(qs[l][3]) };
        }
        out
    }

    #[inline(always)]
    unsafe fn store_lmt_imm60_apad0_aligned(
        dst: *mut u8,
        hdr_w0: u64,
        imm_w0: u64,
        w0: u64,
        r1: u64,
        w2: u64,
        r3: u64,
        w4: u64,
        r5: u64,
        w6: u64,
        r7: u64,
    ) {
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "stp {imm}, {w0}, [{dst}, #16]",
                "stp {r1}, {w2}, [{dst}, #32]",
                "stp {r3}, {w4}, [{dst}, #48]",
                "stp {r5}, {w6}, [{dst}, #64]",
                "str {r7}, [{dst}, #80]",
                dst = in(reg) dst,
                hdr = in(reg) hdr_w0,
                imm = in(reg) imm_w0,
                w0 = in(reg) w0,
                r1 = in(reg) r1,
                w2 = in(reg) w2,
                r3 = in(reg) r3,
                w4 = in(reg) w4,
                r5 = in(reg) r5,
                w6 = in(reg) w6,
                r7 = in(reg) r7,
                options(nostack, preserves_flags),
            );
        }
    }

    #[inline(always)]
    unsafe fn store_vec4_desc(
        lmt_base: usize,
        lmt_id_bank: u16,
        idx: usize,
        hdr_w0: u64,
        sg_w0: u64,
        iova: u64,
    ) {
        let line = (lmt_id_bank as usize) + (idx >> 2);
        let off = (idx & 3) << 5;
        let dst = (lmt_base + (line << 7) + off) as *mut u8;
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "stp {sg}, {iova}, [{dst}, #16]",
                dst = in(reg) dst,
                hdr = in(reg) hdr_w0,
                sg = in(reg) sg_w0,
                iova = in(reg) iova,
                options(nostack, preserves_flags),
            );
        }
    }

    #[inline(always)]
    unsafe fn store_lmt_hybrid252_aligned(
        dst: *mut u8,
        hdr_w0: u64,
        imm_w0_apad6_42: u64,
        h: &[u64; 6],
        sg_w0_pay210: u64,
        pay_iova: u64,
    ) {
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "stp {imm}, {h0}, [{dst}, #16]",
                "stp {h1}, {h2}, [{dst}, #32]",
                "stp {h3}, {h4}, [{dst}, #48]",
                "stp {h5}, xzr, [{dst}, #64]",
                "stp {sg}, {iova}, [{dst}, #80]",
                dst = in(reg) dst,
                hdr = in(reg) hdr_w0,
                imm = in(reg) imm_w0_apad6_42,
                h0 = in(reg) h[0],
                h1 = in(reg) h[1],
                h2 = in(reg) h[2],
                h3 = in(reg) h[3],
                h4 = in(reg) h[4],
                h5 = in(reg) h[5],
                sg = in(reg) sg_w0_pay210,
                iova = in(reg) pay_iova,
                options(nostack, preserves_flags),
            );
        }
    }

    #[inline(always)]
    unsafe fn dc_civac(at: *const u8) {
        unsafe {
            asm!("dc civac, {p}", p = in(reg) at, options(nostack, preserves_flags));
        }
    }

    #[inline(always)]
    unsafe fn steorl_inline(data: u64, pa: u64) {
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

    #[inline(always)]
    unsafe fn dsb_st_inline() {
        unsafe {
            asm!("dsb st", options(nostack, preserves_flags));
        }
    }

    #[inline(always)]
    unsafe fn flush_lmt_bank16_dw5_nodsb(io_addr: u64, lmt_id_bank: u16, n_lines: usize) {
        const D: u64 = 5;
        const ALL15: u64 = (D * 0x0000_0492_4924_9249u64) << 19;
        let pa = io_addr | (D << 4);
        let mask = if n_lines == 1 {
            0u64
        } else {
            ((1u64 << (3 * (n_lines - 1))) - 1) << 19
        };
        let data = (lmt_id_bank as u64) | (((n_lines - 1) as u64) << 12) | (ALL15 & mask);
        unsafe { steorl_inline(data, pa) };
    }

    // -------------------------------------------------------------------------
    // PMU & System Helpers
    // -------------------------------------------------------------------------

    fn virt_to_phys(va: usize) -> Result<u64, Box<dyn Error>> {
        let page_sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let idx = (va / page_sz) as u64;
        let f = File::open("/proc/self/pagemap")?;
        let mut buf = [0u8; 8];
        f.read_exact_at(&mut buf, idx * 8)?;
        let entry = u64::from_ne_bytes(buf);
        if (entry & (1u64 << 63)) == 0 {
            return Err(format!("pagemap entry not present for va={va:#x}").into());
        }
        let pfn = entry & ((1u64 << 55) - 1);
        Ok(pfn * (page_sz as u64) + (va % page_sz) as u64)
    }

    fn read_sysfs_u32(path: &str) -> Result<u32, String> {
        let s = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let tok = s.trim().split(&[',', '-'][..]).next().unwrap_or("");
        tok.parse::<u32>()
            .map_err(|e| format!("parse {path} ({tok:?}): {e}"))
    }

    const TAD_EVENTS: &[(&str, u64)] = &[
        ("tad_req_msh_in_any", 0x01),
        ("tad_snp_msh_out_any", 0x14),
        ("tad_snp_msh_out_exlmn", 0x16),
        ("tad_hit_any", 0x1f),
        ("tad_req_occ", 0x24),
    ];

    const CORE_EVENTS: &[(&str, u64)] = &[
        ("cpu_cycles", 0x0011),
        ("inst_retired", 0x0008),
        ("l1d_cache_refill", 0x0003),
        ("l2d_cache_inval", 0x0058),
    ];

    struct CardPmu {
        tad: Vec<(&'static str, PerfCounter)>,
        cores: Vec<(usize, Vec<(&'static str, PerfCounter)>)>,
    }

    struct CardPmuSnap {
        t: Instant,
        tad: Vec<PerfSample>,
        cores: Vec<Vec<PerfSample>>,
    }

    impl CardPmu {
        fn open(cpus: &[usize]) -> Result<Self, String> {
            let tad_type = read_sysfs_u32("/sys/bus/event_source/devices/tad/type")?;
            let tad_cpu = read_sysfs_u32("/sys/bus/event_source/devices/tad/cpumask")? as i32;
            let mut tad = Vec::new();
            for &(name, cfg) in TAD_EVENTS {
                let c = PerfCounter::open_cpu_raw(tad_type, cfg, 0, tad_cpu)
                    .map_err(|e| format!("tad {name}: {e}"))?;
                tad.push((name, c));
            }
            let core_type = read_sysfs_u32("/sys/bus/event_source/devices/armv8_pmuv3/type")?;
            let mut cores = Vec::new();
            for &cpu in cpus {
                let mut v = Vec::new();
                for &(name, cfg) in CORE_EVENTS {
                    let c = PerfCounter::open_cpu_raw(core_type, cfg, 0, cpu as i32)
                        .map_err(|e| format!("core {cpu} {name}: {e}"))?;
                    v.push((name, c));
                }
                cores.push((cpu, v));
            }
            Ok(Self { tad, cores })
        }

        fn snap(&self) -> Result<CardPmuSnap, String> {
            let t = Instant::now();
            let mut tad = Vec::with_capacity(self.tad.len());
            for (name, c) in &self.tad {
                tad.push(c.read().map_err(|e| format!("read tad {name}: {e}"))?);
            }
            let mut cores = Vec::with_capacity(self.cores.len());
            for (cpu, cs) in &self.cores {
                let mut v = Vec::with_capacity(cs.len());
                for (name, c) in cs {
                    v.push(c.read().map_err(|e| format!("read cpu{cpu} {name}: {e}"))?);
                }
                cores.push(v);
            }
            Ok(CardPmuSnap { t, tad, cores })
        }

        fn delta_json(&self, a: &CardPmuSnap, b: &CardPmuSnap) -> (String, f64) {
            let dt = b.t.duration_since(a.t).as_secs_f64().max(1e-9);
            let mut min_pct = 100.0_f64;
            let mut tad_kv = Vec::new();
            for (i, (name, _)) in self.tad.iter().enumerate() {
                let d = b.tad[i].delta_since(a.tad[i]);
                let pct = d.running_ratio() * 100.0;
                if pct < min_pct {
                    min_pct = pct;
                }
                tad_kv.push(format!("\"{name}\":{}", d.value));
            }
            let mut sum_cyc = 0u64;
            let mut sum_ins = 0u64;
            let mut sum_l1r = 0u64;
            let mut sum_l2i = 0u64;
            for (ci, (_, cs)) in self.cores.iter().enumerate() {
                for (ei, (name, _)) in cs.iter().enumerate() {
                    let d = b.cores[ci][ei].delta_since(a.cores[ci][ei]);
                    let pct = d.running_ratio() * 100.0;
                    if pct < min_pct {
                        min_pct = pct;
                    }
                    match *name {
                        "cpu_cycles" => sum_cyc += d.value,
                        "inst_retired" => sum_ins += d.value,
                        "l1d_cache_refill" => sum_l1r += d.value,
                        "l2d_cache_inval" => sum_l2i += d.value,
                        _ => {}
                    }
                }
            }
            let ncores = self.cores.len().max(1) as f64;
            let avg_ghz = (sum_cyc as f64 / ncores / dt) / 1e9;
            let json = format!(
                "{{\"dt_s\":{dt:.6},\"min_running_pct\":{min_pct:.3},\"avg_ghz\":{avg_ghz:.3},\"cpu_cycles\":{sum_cyc},\"inst_retired\":{sum_ins},\"l1d_refill\":{sum_l1r},\"l2d_inval\":{sum_l2i},{}}}",
                tad_kv.join(",")
            );
            (json, min_pct)
        }
    }

    fn dpdk_err() -> String {
        unsafe {
            let e = ffi::dpdk_sys_errno();
            let s = ffi::rte_strerror(e);
            if s.is_null() {
                format!("rte_errno={e}")
            } else {
                format!("rte_errno={e} ({})", CStr::from_ptr(s).to_string_lossy())
            }
        }
    }

    fn init_eal() -> Result<Vec<String>, Box<dyn Error>> {
        let raw: Vec<String> = std::env::args().collect();
        let split = raw.iter().position(|a| a == "--").unwrap_or(raw.len());
        let eal_args = &raw[..split];
        let cstrings: Vec<CString> = eal_args
            .iter()
            .map(|s| CString::new(s.as_str()).unwrap())
            .collect();
        let mut ptrs: Vec<*mut c_char> = cstrings
            .iter()
            .map(|c| c.as_ptr() as *mut c_char)
            .collect();
        let rc = unsafe { ffi::rte_eal_init(ptrs.len() as i32, ptrs.as_mut_ptr()) };
        if rc < 0 {
            return Err(format!("rte_eal_init failed: {}", dpdk_err()).into());
        }
        let mut app_args = vec![raw[0].clone()];
        if split < raw.len() {
            app_args.extend_from_slice(&raw[split + 1..]);
        }
        Ok(app_args)
    }

    fn worker_lcores(want: usize) -> Result<Vec<u32>, Box<dyn Error>> {
        let mut lcores = Vec::new();
        let mut lc = unsafe { ffi::rte_get_next_lcore(u32::MAX, 1, 0) };
        while lc < unsafe { ffi::dpdk_sys_max_lcore() } && lcores.len() < want {
            lcores.push(lc);
            lc = unsafe { ffi::rte_get_next_lcore(lc, 1, 0) };
        }
        if lcores.len() < want {
            return Err(format!("need {want} worker lcores, only {} available", lcores.len()).into());
        }
        Ok(lcores)
    }

    #[repr(align(128))]
    struct WorkerStats {
        taken: AtomicU64,
        empty_polls: AtomicU64,
        corrupt: AtomicU64,
        partial: AtomicU64,
        ooo: AtomicU64,
        eth_pkts: AtomicU64,
        steorl_calls: AtomicU64,
        burst_pkts: AtomicU64,
        u1_pkts: AtomicU64,
        fc_gate_stalls: AtomicU64,
        batch_hist: [AtomicU64; 65],
    }

    impl WorkerStats {
        fn new() -> Self {
            Self {
                taken: AtomicU64::new(0),
                empty_polls: AtomicU64::new(0),
                corrupt: AtomicU64::new(0),
                partial: AtomicU64::new(0),
                ooo: AtomicU64::new(0),
                eth_pkts: AtomicU64::new(0),
                steorl_calls: AtomicU64::new(0),
                burst_pkts: AtomicU64::new(0),
                u1_pkts: AtomicU64::new(0),
                fc_gate_stalls: AtomicU64::new(0),
                batch_hist: std::array::from_fn(|_| AtomicU64::new(0)),
            }
        }
        fn reset(&self) {
            self.taken.store(0, Ordering::Relaxed);
            self.empty_polls.store(0, Ordering::Relaxed);
            self.corrupt.store(0, Ordering::Relaxed);
            self.partial.store(0, Ordering::Relaxed);
            self.ooo.store(0, Ordering::Relaxed);
            self.eth_pkts.store(0, Ordering::Relaxed);
            self.steorl_calls.store(0, Ordering::Relaxed);
            self.burst_pkts.store(0, Ordering::Relaxed);
            self.u1_pkts.store(0, Ordering::Relaxed);
            self.fc_gate_stalls.store(0, Ordering::Relaxed);
            for b in &self.batch_hist {
                b.store(0, Ordering::Relaxed);
            }
        }
    }

    struct SharedState {
        topo: Topo,
        proto: WireProto,
        read_width: ReadWidth,
        poll_mode: PollMode,
        tx_mode: TxMode,
        work_mode: WorkMode,
        dyn_max: usize,
        credit_step: u64,
        bar4_poll_ptr: *mut u8,
        bar4_iova: u64,
        hdr48_apad6_252: [u64; 6],
        l1_va: *mut u8,
        l1_iova: u64,
        l1_per_core: usize,
        txq_infos: Vec<ffi::dpdk_sys_cn10k_txq_info>,
        active: AtomicBool,
        stop: AtomicBool,
        run_gen: AtomicU64,
        host_window: AtomicU64,
        out_ptrs: [AtomicU64; MAX_CARD_CORES],
        stats: Vec<WorkerStats>,
    }
    unsafe impl Send for SharedState {}
    unsafe impl Sync for SharedState {}

    impl SharedState {
        fn reset_run(&self) {
            for s in &self.stats {
                s.reset();
            }
        }
    }

    struct WorkerArg {
        shared: Arc<SharedState>,
        wid: usize,
        lcore_id: u32,
    }
    unsafe impl Send for WorkerArg {}
    unsafe impl Sync for WorkerArg {}

    #[derive(Clone, Copy, Default)]
    struct ReplyMeta {
        seq: u64,
        tag: u64,
        flow_id: u16,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SlotStatus {
        Empty,
        PartialTear,
        Ready,
    }

    #[inline(always)]
    const fn proto_ring_slots(proto: u8) -> usize {
        if proto == P_TOGGLE256 {
            RING_SLOTS_256
        } else {
            RING_SLOTS_64
        }
    }

    #[inline(always)]
    const fn proto_stride(proto: u8) -> usize {
        if proto == P_TOGGLE256 {
            CELL_STRIDE_256
        } else {
            CELL_STRIDE_64
        }
    }

    #[inline(always)]
    const fn tx_uses_eth0(tx: u8) -> bool {
        tx != TX_NONE
    }

    #[inline(always)]
    const fn tx_uses_bar4_zc(tx: u8) -> bool {
        tx == TX_VEC4 || tx == TX_NC_STRB_VEC4 || tx == TX_LMT_HYBRID
    }

    #[inline(always)]
    const fn tx_needs_pre_steorl_dsb(tx: u8) -> bool {
        tx == TX_NC_STRB_VEC4 || tx == TX_LMT_HYBRID
    }

    /// Const-generic core-private emitter: zero runtime branch dispatch on hot path!
    struct CoreEmitter<'a, const TX: u8, const CLOSED: bool> {
        sh: &'a SharedState,
        wid: usize,
        lmt_id: u16,
        lmt_base: usize,
        io_addr: u64,
        hdr_w0_imm60: u64,
        imm_w0_apad0_60: u64,
        hdr_w0_hybrid252: u64,
        imm_w0_apad6_42: u64,
        sg_w0_pay210: u64,
        vec4_hdr_w0: u64,
        vec4_sg_w0: u64,
        txq_info: ffi::dpdk_sys_cn10k_txq_info,
        ring_slots: usize,
        host_window: u64,
        out_base: *mut u8,
        reply_ring_base: *mut u8,
        l1_base_va: *mut u8,
        l1_base_iova: u64,
        l1_ring_idx: usize,
        fc_local: i64,
        credit_published: u64,
        local_taken: u64,
        local_empty: u64,
        local_corrupt: u64,
        local_partial: u64,
        local_ooo: u64,
        local_eth_pkts: u64,
        local_steorl: u64,
        local_burst_pkts: u64,
        local_u1_pkts: u64,
        local_fc_gate_stalls: u64,
        local_hist: [u64; 65],
        staged_reply: [ReplyMeta; 64],
        bank_off: u16,
        prev_bank_inflight: bool,
        n: usize,
    }

    impl<'a, const TX: u8, const CLOSED: bool> CoreEmitter<'a, TX, CLOSED> {
        fn new(sh: &'a SharedState, wid: usize, lcore_id: u32) -> Self {
            let out_base = sh.out_ptrs[wid].load(Ordering::Acquire) as *mut u8;
            let reply_ring_base = if out_base.is_null() {
                ptr::null_mut()
            } else {
                unsafe { out_base.add(wid * REPLY_RING_SLOTS * REPLY_SLOT_STRIDE) }
            };
            let txq_idx = if sh.topo == Topo::Mf4c { wid } else { 0 };
            let txq_info = sh.txq_infos[txq_idx];
            let l2_len = sh.proto.l2_len() as u64;
            let sq_hi = txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64;
            let hdr_w0_imm60 = sq_hi | (5u64 << 40) | (1u64 << 19) | 60u64;
            let imm_w0_apad0_60 = (3u64 << 60) | 60u64;
            let hdr_w0_hybrid252 = sq_hi | (5u64 << 40) | (1u64 << 19) | 252u64;
            let imm_w0_apad6_42 = (3u64 << 60) | (6u64 << 16) | 42u64;
            let sg_w0_pay210 = (4u64 << 60) | (1u64 << 48) | 210u64;
            let vec4_hdr_w0 = sq_hi | (1u64 << 40) | (1u64 << 19) | l2_len;
            let vec4_sg_w0 = (4u64 << 60) | (1u64 << 48) | l2_len;
            let ring_slots = sh.proto.ring_slots();
            let host_window = sh.host_window.load(Ordering::Acquire).clamp(1, (ring_slots / 2) as u64);
            let (l1_base_va, l1_base_iova) = if sh.l1_va.is_null() {
                (ptr::null_mut(), 0)
            } else {
                (
                    unsafe { sh.l1_va.add(wid * sh.l1_per_core) },
                    sh.l1_iova + (wid * sh.l1_per_core) as u64,
                )
            };
            Self {
                sh,
                wid,
                lmt_id: (lcore_id as u16) << 5,
                lmt_base: txq_info.lmt_base as usize,
                io_addr: txq_info.io_addr,
                hdr_w0_imm60,
                imm_w0_apad0_60,
                hdr_w0_hybrid252,
                imm_w0_apad6_42,
                sg_w0_pay210,
                vec4_hdr_w0,
                vec4_sg_w0,
                txq_info,
                ring_slots,
                host_window,
                out_base,
                reply_ring_base,
                l1_base_va,
                l1_base_iova,
                l1_ring_idx: 0,
                fc_local: 0,
                credit_published: 0,
                local_taken: 0,
                local_empty: 0,
                local_corrupt: 0,
                local_partial: 0,
                local_ooo: 0,
                local_eth_pkts: 0,
                local_steorl: 0,
                local_burst_pkts: 0,
                local_u1_pkts: 0,
                local_fc_gate_stalls: 0,
                local_hist: [0; 65],
                staged_reply: [ReplyMeta::default(); 64],
                bank_off: 0,
                prev_bank_inflight: false,
                n: 0,
            }
        }

        #[inline(always)]
        fn publish_stats(&self) {
            let st = &self.sh.stats[self.wid];
            st.taken.store(self.local_taken, Ordering::Relaxed);
            st.empty_polls.store(self.local_empty, Ordering::Relaxed);
            st.corrupt.store(self.local_corrupt, Ordering::Relaxed);
            st.partial.store(self.local_partial, Ordering::Relaxed);
            st.ooo.store(self.local_ooo, Ordering::Relaxed);
            st.eth_pkts.store(self.local_eth_pkts, Ordering::Relaxed);
            st.steorl_calls.store(self.local_steorl, Ordering::Relaxed);
            st.burst_pkts.store(self.local_burst_pkts, Ordering::Relaxed);
            st.u1_pkts.store(self.local_u1_pkts, Ordering::Relaxed);
            st.fc_gate_stalls.store(self.local_fc_gate_stalls, Ordering::Relaxed);
        }

        #[inline(always)]
        fn ensure_fc(&mut self, need: usize) -> bool {
            if self.fc_local < need as i64 {
                loop {
                    let raw = unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&self.txq_info) };
                    self.fc_local = raw - 128;
                    if self.fc_local >= need as i64 {
                        break;
                    }
                    if !self.sh.active.load(Ordering::Relaxed) {
                        return false;
                    }
                }
            }
            self.fc_local -= need as i64;
            true
        }

        #[inline(always)]
        fn push_tail60(
            &mut self,
            w7: u64,
            expected_seq: u64,
            exp_phase: u64,
            slot_iova: u64,
            from_burst: bool,
        ) -> SlotStatus {
            match check_tail60_w7(w7, expected_seq, exp_phase) {
                Tail60Status::Empty => SlotStatus::Empty,
                Tail60Status::Ready { flow_id, tag, corrupt } => {
                    if corrupt {
                        self.local_corrupt += 1;
                    }
                    let idx = self.n;
                    if TX == TX_VEC4 {
                        unsafe {
                            store_vec4_desc(
                                self.lmt_base,
                                self.lmt_id + self.bank_off,
                                idx,
                                self.vec4_hdr_w0,
                                self.vec4_sg_w0,
                                slot_iova,
                            );
                        }
                    }
                    if CLOSED {
                        self.staged_reply[idx] = ReplyMeta {
                            seq: expected_seq,
                            tag,
                            flow_id,
                        };
                    }
                    if from_burst {
                        self.local_burst_pkts += 1;
                    } else {
                        self.local_u1_pkts += 1;
                    }
                    self.n = idx + 1;
                    SlotStatus::Ready
                }
            }
        }

        #[inline(always)]
        fn push_scalar_toggle_strb<const IS_256: bool>(
            &mut self,
            b_a: u8,
            b_b: u8,
            b_c: u8,
            w_tail: u64,
            expected_seq: u64,
            exp_phase: u64,
            slot_va: *mut u8,
            slot_iova: u64,
            from_burst: bool,
        ) -> SlotStatus {
            let msg_bytes = if IS_256 { 256u16 } else { 64u16 };
            match check_scalar_toggle_4(b_a, b_b, b_c, w_tail, expected_seq, exp_phase, msg_bytes) {
                ScalarToggleStatus::Empty => SlotStatus::Empty,
                ScalarToggleStatus::PartialTear => SlotStatus::PartialTear,
                ScalarToggleStatus::Ready {
                    rb_a,
                    rb_b,
                    rb_c,
                    flow_id,
                    tag,
                    corrupt,
                } => {
                    if corrupt {
                        self.local_corrupt += 1;
                    }
                    if IS_256 {
                        unsafe { store_toggle256_strb3(slot_va, rb_a, rb_b, rb_c) };
                    } else {
                        unsafe { store_toggle64_strb3(slot_va, rb_a, rb_b, rb_c) };
                    }
                    let idx = self.n;
                    if TX == TX_NC_STRB_VEC4 {
                        unsafe {
                            store_vec4_desc(
                                self.lmt_base,
                                self.lmt_id + self.bank_off,
                                idx,
                                self.vec4_hdr_w0,
                                self.vec4_sg_w0,
                                slot_iova,
                            );
                        }
                    } else if TX == TX_LMT_HYBRID {
                        let cur_lmt = (self.lmt_id as usize) + (self.bank_off as usize) + idx;
                        let dst = (self.lmt_base + (cur_lmt << 7)) as *mut u8;
                        unsafe {
                            store_lmt_hybrid252_aligned(
                                dst,
                                self.hdr_w0_hybrid252,
                                self.imm_w0_apad6_42,
                                &self.sh.hdr48_apad6_252,
                                self.sg_w0_pay210,
                                slot_iova + 42,
                            );
                        }
                    }
                    if CLOSED {
                        self.staged_reply[idx] = ReplyMeta {
                            seq: expected_seq,
                            tag,
                            flow_id,
                        };
                    }
                    if from_burst {
                        self.local_burst_pkts += 1;
                    } else {
                        self.local_u1_pkts += 1;
                    }
                    self.n = idx + 1;
                    SlotStatus::Ready
                }
            }
        }

        #[inline(always)]
        fn push_toggle64_full_regs(
            &mut self,
            qs: [uint64x2_t; 4],
            expected_seq: u64,
            exp_phase: u64,
            slot_va: *mut u8,
            slot_iova: u64,
            from_burst: bool,
        ) -> SlotStatus {
            let w1 = unsafe { vgetq_lane_u64::<1>(qs[0]) };
            let w3 = unsafe { vgetq_lane_u64::<1>(qs[1]) };
            let w5 = unsafe { vgetq_lane_u64::<1>(qs[2]) };
            let w7 = unsafe { vgetq_lane_u64::<1>(qs[3]) };
            let d1 = (w1 ^ exp_phase) & SIGN_BIT;
            let d3 = (w3 ^ exp_phase) & SIGN_BIT;
            let d5 = (w5 ^ exp_phase) & SIGN_BIT;
            let d7 = (w7 ^ exp_phase) & SIGN_BIT;
            let any = d1 | d3 | d5 | d7;
            if any != 0 {
                if TX == TX_NC_STRB_VEC4 && d7 != 0 {
                    return SlotStatus::Empty;
                }
                return if (d1 & d3 & d5 & d7) != 0 {
                    SlotStatus::Empty
                } else {
                    SlotStatus::PartialTear
                };
            }
            let r1 = (w1 & !SIGN_BIT) | ((w7 << 3) & SIGN_BIT);
            let r3 = (w3 & !SIGN_BIT) | ((w7 << 2) & SIGN_BIT);
            let r5 = (w5 & !SIGN_BIT) | ((w7 << 1) & SIGN_BIT);
            let r7 = w7 & 0x0000_0000_FFFF_FFFF;
            let w6 = unsafe { vgetq_lane_u64::<0>(qs[3]) };
            let tag = (r5 >> 16) | ((w6 & 0xFFFF) << 48);
            let seq = (w6 >> 16) | ((r7 & 0xFFFF) << 48);
            let fid = ((r7 >> 16) & 0xFFFF) as u16;
            if seq != expected_seq {
                self.local_ooo += 1;
            }
            if tag != payload_tag(seq, fid, 64) {
                self.local_corrupt += 1;
            }
            let idx = self.n;
            if TX == TX_LMT_IMM {
                let w0 = unsafe { vgetq_lane_u64::<0>(qs[0]) };
                let w2 = unsafe { vgetq_lane_u64::<0>(qs[1]) };
                let w4 = unsafe { vgetq_lane_u64::<0>(qs[2]) };
                let cur_lmt = (self.lmt_id as usize) + (self.bank_off as usize) + idx;
                let dst = (self.lmt_base + (cur_lmt << 7)) as *mut u8;
                unsafe {
                    store_lmt_imm60_apad0_aligned(
                        dst,
                        self.hdr_w0_imm60,
                        self.imm_w0_apad0_60,
                        w0,
                        r1,
                        w2,
                        r3,
                        w4,
                        r5,
                        w6,
                        r7,
                    );
                }
            } else if TX == TX_NC_STRB_VEC4 {
                unsafe {
                    store_toggle64_strb3(
                        slot_va,
                        (r1 >> 56) as u8,
                        (r3 >> 56) as u8,
                        (r5 >> 56) as u8,
                    );
                    store_vec4_desc(
                        self.lmt_base,
                        self.lmt_id + self.bank_off,
                        idx,
                        self.vec4_hdr_w0,
                        self.vec4_sg_w0,
                        slot_iova,
                    );
                }
            }
            if CLOSED {
                self.staged_reply[idx] = ReplyMeta {
                    seq,
                    tag,
                    flow_id: fid,
                };
            }
            if from_burst {
                self.local_burst_pkts += 1;
            } else {
                self.local_u1_pkts += 1;
            }
            self.n = idx + 1;
            SlotStatus::Ready
        }

        #[inline(always)]
        fn push_toggle256_l1copy(
            &mut self,
            slot_va: *const u8,
            expected_seq: u64,
            exp_phase: u64,
        ) -> SlotStatus {
            let w31 = unsafe { load_1x_w31(slot_va) };
            if ((w31 ^ exp_phase) & SIGN_BIT) != 0 {
                return SlotStatus::Empty;
            }
            let p_dep = unsafe { addr_dep_ptr(slot_va, w31) };
            let lines = unsafe { load_256b_ldpq_words(p_dep) };
            match decode_toggle256_full(lines, exp_phase) {
                mrv275::Toggle256Status::Empty => SlotStatus::Empty,
                mrv275::Toggle256Status::PartialTear => SlotStatus::PartialTear,
                mrv275::Toggle256Status::Ready {
                    clean_lines,
                    seq,
                    tag,
                    flow_id,
                } => {
                    if seq != expected_seq {
                        self.local_ooo += 1;
                    }
                    if tag != payload_tag(seq, flow_id, 256) {
                        self.local_corrupt += 1;
                    }
                    let idx = self.n;
                    if TX == TX_L1COPY_VEC4 {
                        let ring_slot = (self.l1_ring_idx + idx) & L1_RING_MASK;
                        let off = ring_slot * 256;
                        let dst = unsafe { self.l1_base_va.add(off) as *mut [u64; 8] };
                        unsafe {
                            ptr::write(dst.add(0), clean_lines[0]);
                            ptr::write(dst.add(1), clean_lines[1]);
                            ptr::write(dst.add(2), clean_lines[2]);
                            ptr::write(dst.add(3), clean_lines[3]);
                            store_vec4_desc(
                                self.lmt_base,
                                self.lmt_id + self.bank_off,
                                idx,
                                self.vec4_hdr_w0,
                                self.vec4_sg_w0,
                                self.l1_base_iova + off as u64,
                            );
                        }
                    }
                    if CLOSED {
                        self.staged_reply[idx] = ReplyMeta {
                            seq,
                            tag,
                            flow_id,
                        };
                    }
                    self.local_u1_pkts += 1;
                    self.n = idx + 1;
                    SlotStatus::Ready
                }
            }
        }

        #[inline(always)]
        fn flush_batch(&mut self) {
            let n = self.n;
            if n == 0 {
                return;
            }
            self.local_taken += n as u64;
            if TX == TX_L1COPY_VEC4 {
                self.l1_ring_idx = (self.l1_ring_idx + n) & L1_RING_MASK;
            }
            if tx_uses_eth0(TX) && self.ensure_fc(n) {
                let lmt_bank = self.lmt_id + self.bank_off;
                if tx_needs_pre_steorl_dsb(TX) {
                    unsafe { dsb_st_inline() };
                } else if self.prev_bank_inflight {
                    unsafe { dsb_st_inline() };
                }
                if TX == TX_LMT_IMM || TX == TX_LMT_HYBRID {
                    unsafe { flush_lmt_bank16_dw5_nodsb(self.io_addr, lmt_bank, n) };
                } else {
                    let (data, pa) = vec4_steor_args(self.io_addr, lmt_bank, n);
                    unsafe { steorl_inline(data, pa) };
                }
                self.prev_bank_inflight = true;
                self.bank_off ^= 16;
                self.local_eth_pkts += n as u64;
                self.local_steorl += 1;
            }

            let bidx = n.min(64);
            self.local_hist[bidx] += 1;
            self.sh.stats[self.wid].batch_hist[bidx].store(self.local_hist[bidx], Ordering::Relaxed);

            if !self.out_base.is_null() {
                if CLOSED {
                    if tx_uses_bar4_zc(TX) {
                        loop {
                            let used = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
                            let safe = fc_safe_credit(
                                self.local_taken,
                                used,
                                self.txq_info.sqes_per_sqb_log2,
                                self.ring_slots as u64,
                                self.host_window,
                            );
                            if safe >= self.local_taken || !self.sh.active.load(Ordering::Relaxed) {
                                break;
                            }
                            self.local_fc_gate_stalls += 1;
                            std::hint::spin_loop();
                        }
                    }
                    for i in 0..n {
                        let rm = self.staged_reply[i];
                        let r = ReplyCell {
                            seq: rm.seq,
                            flow_id: rm.flow_id as u64,
                            flow_seq: rm.seq,
                            commit_idx: rm.seq,
                            tag: rm.tag,
                            dyn_k: n as u64,
                            aux: self.wid as u64,
                            tail_seq: rm.seq,
                        };
                        let words: [u64; 8] = unsafe { std::mem::transmute(r) };
                        let slot = ((rm.seq - 1) as usize) & (REPLY_RING_SLOTS - 1);
                        let dst = unsafe { self.reply_ring_base.add(slot * REPLY_SLOT_STRIDE) };
                        unsafe { store64_gathered(dst, &words) };
                    }
                } else {
                    self.maybe_flush_credit(false);
                }
            }
            self.publish_stats();
            self.n = 0;
        }

        #[inline(always)]
        fn maybe_flush_credit(&mut self, force: bool) {
            if CLOSED || self.out_base.is_null() {
                return;
            }
            let safe = if tx_uses_bar4_zc(TX) {
                let used = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
                let s = fc_safe_credit(
                    self.local_taken,
                    used,
                    self.txq_info.sqes_per_sqb_log2,
                    self.ring_slots as u64,
                    self.host_window,
                );
                if s < self.local_taken {
                    self.local_fc_gate_stalls += 1;
                }
                s
            } else {
                self.local_taken
            };
            if safe > self.credit_published
                && (force || safe.saturating_sub(self.credit_published) >= self.sh.credit_step)
            {
                let c = CreditCell {
                    val: safe,
                    aux: self.wid as u64,
                    pad: [0; 5],
                    tail_val: safe,
                };
                let words: [u64; 8] = unsafe { std::mem::transmute(c) };
                let dst = unsafe { self.out_base.add(CREDIT_LINE_OFFSET + self.wid * 128) };
                unsafe { store64_gathered(dst, &words) };
                self.credit_published = safe;
            }
        }
    }

    // -------------------------------------------------------------------------
    // Monomorphized Zero-Spill Worker Core
    // -------------------------------------------------------------------------

    #[inline(always)]
    unsafe fn poll_one_spec<const PROTO: u8, const TX: u8, const FULL_READ: bool, const CLOSED: bool>(
        emit: &mut CoreEmitter<'_, TX, CLOSED>,
        ring_va: *mut u8,
        ring_iova: u64,
        expected_seq: u64,
    ) -> SlotStatus {
        let slots = proto_ring_slots(PROTO);
        let stride = proto_stride(PROTO);
        let idx = ((expected_seq - 1) as usize) & (slots - 1);
        let off = idx * stride;
        let p = unsafe { ring_va.add(off) };
        let iova = ring_iova + off as u64;
        let exp_phase = phase_bit_for_seq_slots(expected_seq, slots);

        if PROTO == P_TAIL60 {
            let w7 = unsafe { load_1x_w7(p) };
            emit.push_tail60(w7, expected_seq, exp_phase, iova, false)
        } else if PROTO == P_TOGGLE64 {
            if FULL_READ {
                let p_rd = if TX == TX_NC_STRB_VEC4 {
                    let w7 = unsafe { load_1x_w7(p) };
                    if ((w7 ^ exp_phase) & SIGN_BIT) != 0 {
                        return SlotStatus::Empty;
                    }
                    unsafe { addr_dep_ptr(p, w7) }
                } else {
                    p
                };
                let qs = unsafe { load_64b_ldpq_regs(p_rd) };
                emit.push_toggle64_full_regs(qs, expected_seq, exp_phase, p, iova, false)
            } else {
                let w7 = unsafe { load_1x_w7(p) };
                if ((w7 ^ exp_phase) & SIGN_BIT) != 0 {
                    return SlotStatus::Empty;
                }
                let p_dep = unsafe { addr_dep_ptr(p, w7) };
                let (b0, b1, b2) = unsafe { load_toggle64_b3(p_dep) };
                emit.push_scalar_toggle_strb::<false>(
                    b0, b1, b2, w7, expected_seq, exp_phase, p, iova, false,
                )
            }
        } else if TX == TX_L1COPY_VEC4 || FULL_READ {
            emit.push_toggle256_l1copy(p, expected_seq, exp_phase)
        } else {
            let w31 = unsafe { load_1x_w31(p) };
            if ((w31 ^ exp_phase) & SIGN_BIT) != 0 {
                return SlotStatus::Empty;
            }
            let p_dep = unsafe { addr_dep_ptr(p, w31) };
            let (b0, b1, b2) = unsafe { load_toggle256_b3(p_dep) };
            emit.push_scalar_toggle_strb::<true>(
                b0, b1, b2, w31, expected_seq, exp_phase, p, iova, false,
            )
        }
    }

    /// Fully unrolled register-resident burst step (`u4` / `u8`) — ZERO stack array indexing/spills!
    #[inline(always)]
    unsafe fn poll_burst_spec<
        const PROTO: u8,
        const TX: u8,
        const FULL_READ: bool,
        const CLOSED: bool,
        const WANT_U8: bool,
    >(
        emit: &mut CoreEmitter<'_, TX, CLOSED>,
        ring_va: *mut u8,
        ring_iova: u64,
        expected_seq: &mut u64,
    ) -> bool {
        let slots = proto_ring_slots(PROTO);
        let mask = slots - 1;
        let stride = proto_stride(PROTO);
        let idx0 = ((*expected_seq - 1) as usize) & mask;
        let off0 = idx0 * stride;
        let p0 = unsafe { ring_va.add(off0) };
        let iova0 = ring_iova + off0 as u64;

        macro_rules! step_tail60 {
            ($w:expr, $j:expr) => {{
                let seq = *expected_seq;
                let exp_phase = phase_bit_for_seq_slots(seq, slots);
                match emit.push_tail60($w, seq, exp_phase, iova0 + ($j * stride) as u64, true) {
                    SlotStatus::Ready => *expected_seq = seq + 1,
                    SlotStatus::Empty => {
                        emit.local_empty += 1;
                        return true;
                    }
                    SlotStatus::PartialTear => {
                        emit.local_partial += 1;
                        return true;
                    }
                }
            }};
        }

        macro_rules! step_scalar_toggle {
            ($is256:expr, $tup:expr, $j:expr) => {{
                let (b0, b1, b2, wt) = $tup;
                let seq = *expected_seq;
                let exp_phase = phase_bit_for_seq_slots(seq, slots);
                let pj = unsafe { p0.add($j * stride) };
                match emit.push_scalar_toggle_strb::<$is256>(
                    b0,
                    b1,
                    b2,
                    wt,
                    seq,
                    exp_phase,
                    pj,
                    iova0 + ($j * stride) as u64,
                    true,
                ) {
                    SlotStatus::Ready => *expected_seq = seq + 1,
                    SlotStatus::Empty => {
                        emit.local_empty += 1;
                        return true;
                    }
                    SlotStatus::PartialTear => {
                        emit.local_partial += 1;
                        return true;
                    }
                }
            }};
        }

        if PROTO == P_TAIL60 {
            if WANT_U8 && idx0 + 8 <= slots {
                let (w0, w1, w2, w3, w4, w5, w6, w7) = unsafe { load_8x_w7_contig(p0) };
                step_tail60!(w0, 0);
                step_tail60!(w1, 1);
                step_tail60!(w2, 2);
                step_tail60!(w3, 3);
                step_tail60!(w4, 4);
                step_tail60!(w5, 5);
                step_tail60!(w6, 6);
                step_tail60!(w7, 7);
                return false;
            }
            if idx0 + 4 <= slots {
                let (w0, w1, w2, w3) = unsafe { load_4x_w7_contig(p0) };
                step_tail60!(w0, 0);
                step_tail60!(w1, 1);
                step_tail60!(w2, 2);
                step_tail60!(w3, 3);
                return false;
            }
        } else if PROTO == P_TOGGLE64 {
            if !FULL_READ {
                if idx0 + 4 <= slots {
                    let (w0, w1, w2, w3) = unsafe { load_4x_w7_contig(p0) };
                    let r0 = ((w0 ^ phase_bit_for_seq_slots(*expected_seq, slots)) & SIGN_BIT) == 0;
                    if !r0 {
                        emit.local_empty += 1;
                        return true;
                    }
                    let r1 = ((w1 ^ phase_bit_for_seq_slots(*expected_seq + 1, slots)) & SIGN_BIT) == 0;
                    let r2 = r1 && ((w2 ^ phase_bit_for_seq_slots(*expected_seq + 2, slots)) & SIGN_BIT) == 0;
                    let r3 = r2 && ((w3 ^ phase_bit_for_seq_slots(*expected_seq + 3, slots)) & SIGN_BIT) == 0;
                    if r3 {
                        let p_dep = unsafe { addr_dep_ptr(p0, w0 | w1 | w2 | w3) };
                        let (b0, b1, b2, b3) = unsafe { load_toggle64_b3_4_contig(p_dep) };
                        step_scalar_toggle!(false, (b0.0, b0.1, b0.2, w0), 0);
                        step_scalar_toggle!(false, (b1.0, b1.1, b1.2, w1), 1);
                        step_scalar_toggle!(false, (b2.0, b2.1, b2.2, w2), 2);
                        step_scalar_toggle!(false, (b3.0, b3.1, b3.2, w3), 3);
                        return false;
                    }
                    let b0 = unsafe { load_toggle64_b3(addr_dep_ptr(p0, w0)) };
                    step_scalar_toggle!(false, (b0.0, b0.1, b0.2, w0), 0);
                    if r1 {
                        let b1 = unsafe { load_toggle64_b3(addr_dep_ptr(p0.add(stride), w1)) };
                        step_scalar_toggle!(false, (b1.0, b1.1, b1.2, w1), 1);
                        if r2 {
                            let b2 = unsafe { load_toggle64_b3(addr_dep_ptr(p0.add(2 * stride), w2)) };
                            step_scalar_toggle!(false, (b2.0, b2.1, b2.2, w2), 2);
                        }
                    }
                    emit.local_empty += 1;
                    return true;
                }
            } else {
                let mut p_base = p0 as *const u8;
                if TX == TX_NC_STRB_VEC4 && idx0 + 4 <= slots {
                    let (w0, w1, w2, w3) = unsafe { load_4x_w7_contig(p0) };
                    let r0 = ((w0 ^ phase_bit_for_seq_slots(*expected_seq, slots)) & SIGN_BIT) == 0;
                    if !r0 {
                        emit.local_empty += 1;
                        return true;
                    }
                    let r1 = ((w1 ^ phase_bit_for_seq_slots(*expected_seq + 1, slots)) & SIGN_BIT) == 0;
                    let r2 = r1 && ((w2 ^ phase_bit_for_seq_slots(*expected_seq + 2, slots)) & SIGN_BIT) == 0;
                    let r3 = r2 && ((w3 ^ phase_bit_for_seq_slots(*expected_seq + 3, slots)) & SIGN_BIT) == 0;
                    if !r3 {
                        match unsafe { poll_one_spec::<PROTO, TX, FULL_READ, CLOSED>(emit, ring_va, ring_iova, *expected_seq) } {
                            SlotStatus::Ready => { *expected_seq += 1; return false; }
                            SlotStatus::Empty => { emit.local_empty += 1; return true; }
                            SlotStatus::PartialTear => { emit.local_partial += 1; return true; }
                        }
                    }
                    p_base = unsafe { addr_dep_ptr(p0, w0 | w1 | w2 | w3) };
                }
                let p1 = unsafe { ring_va.add(((*expected_seq as usize) & mask) * stride) };
                let p2 = unsafe { ring_va.add((((*expected_seq + 1) as usize) & mask) * stride) };
                let p3 = unsafe { ring_va.add((((*expected_seq + 2) as usize) & mask) * stride) };
                let (q0, q1, q2, q3) = if TX == TX_NC_STRB_VEC4 && idx0 + 4 <= slots {
                    unsafe { load_4x64b_ldpq_regs(p_base, p_base.add(stride), p_base.add(2 * stride), p_base.add(3 * stride)) }
                } else {
                    unsafe { load_4x64b_ldpq_regs(p0, p1, p2, p3) }
                };
                macro_rules! step_full64 {
                    ($q:expr, $p:expr) => {{
                        let seq = *expected_seq;
                        let exp_phase = phase_bit_for_seq_slots(seq, slots);
                        let slot_idx = ((seq - 1) as usize) & mask;
                        let ij = ring_iova + (slot_idx * stride) as u64;
                        match emit.push_toggle64_full_regs($q, seq, exp_phase, $p, ij, true) {
                            SlotStatus::Ready => *expected_seq = seq + 1,
                            SlotStatus::Empty => {
                                emit.local_empty += 1;
                                return true;
                            }
                            SlotStatus::PartialTear => {
                                emit.local_partial += 1;
                                return true;
                            }
                        }
                    }};
                }
                step_full64!(q0, p0);
                step_full64!(q1, p1);
                step_full64!(q2, p2);
                step_full64!(q3, p3);
                return false;
            }
        } else if TX != TX_L1COPY_VEC4 && !FULL_READ && idx0 + 4 <= slots {
            let (w0, w1, w2, w3) = unsafe { load_4x_w31_contig(p0) };
            let r0 = ((w0 ^ phase_bit_for_seq_slots(*expected_seq, slots)) & SIGN_BIT) == 0;
            if !r0 {
                emit.local_empty += 1;
                return true;
            }
            let r1 = ((w1 ^ phase_bit_for_seq_slots(*expected_seq + 1, slots)) & SIGN_BIT) == 0;
            let r2 = r1 && ((w2 ^ phase_bit_for_seq_slots(*expected_seq + 2, slots)) & SIGN_BIT) == 0;
            let r3 = r2 && ((w3 ^ phase_bit_for_seq_slots(*expected_seq + 3, slots)) & SIGN_BIT) == 0;
            if r3 {
                let p_dep = unsafe { addr_dep_ptr(p0, w0 | w1 | w2 | w3) };
                let (b0, b1, b2, b3) = unsafe { load_toggle256_b3_4_contig(p_dep) };
                step_scalar_toggle!(true, (b0.0, b0.1, b0.2, w0), 0);
                step_scalar_toggle!(true, (b1.0, b1.1, b1.2, w1), 1);
                step_scalar_toggle!(true, (b2.0, b2.1, b2.2, w2), 2);
                step_scalar_toggle!(true, (b3.0, b3.1, b3.2, w3), 3);
                return false;
            }
            let b0 = unsafe { load_toggle256_b3(addr_dep_ptr(p0, w0)) };
            step_scalar_toggle!(true, (b0.0, b0.1, b0.2, w0), 0);
            if r1 {
                let b1 = unsafe { load_toggle256_b3(addr_dep_ptr(p0.add(stride), w1)) };
                step_scalar_toggle!(true, (b1.0, b1.1, b1.2, w1), 1);
                if r2 {
                    let b2 = unsafe { load_toggle256_b3(addr_dep_ptr(p0.add(2 * stride), w2)) };
                    step_scalar_toggle!(true, (b2.0, b2.1, b2.2, w2), 2);
                }
            }
            emit.local_empty += 1;
            return true;
        }

        match unsafe { poll_one_spec::<PROTO, TX, FULL_READ, CLOSED>(emit, ring_va, ring_iova, *expected_seq) } {
            SlotStatus::Ready => {
                *expected_seq += 1;
                false
            }
            SlotStatus::Empty => {
                emit.local_empty += 1;
                true
            }
            SlotStatus::PartialTear => {
                emit.local_partial += 1;
                true
            }
        }
    }

    #[inline(never)]
    fn run_worker_spec<const PROTO: u8, const TX: u8, const FULL_READ: bool, const CLOSED: bool>(
        arg: &WorkerArg,
    ) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let ring_va = unsafe { sh.bar4_poll_ptr.add(wid * RING_BYTES_PER_CORE) };
        let ring_iova = sh.bar4_iova + (wid * RING_BYTES_PER_CORE) as u64;
        let max_cap = if TX == TX_LMT_IMM || TX == TX_LMT_HYBRID { 16usize } else { 64usize };
        let max_k = sh.dyn_max.clamp(1, max_cap);
        let mut emit = CoreEmitter::<TX, CLOSED>::new(sh, wid, arg.lcore_id);
        let mut expected_seq = 1u64;
        let mut empty_sync_cnt = 0u32;

        match sh.poll_mode {
            PollMode::U1 => {
                while sh.active.load(Ordering::Relaxed) {
                    while emit.n < max_k {
                        match unsafe {
                            poll_one_spec::<PROTO, TX, FULL_READ, CLOSED>(
                                &mut emit,
                                ring_va,
                                ring_iova,
                                expected_seq,
                            )
                        } {
                            SlotStatus::Ready => expected_seq += 1,
                            SlotStatus::Empty => {
                                emit.local_empty += 1;
                                break;
                            }
                            SlotStatus::PartialTear => {
                                emit.local_partial += 1;
                                continue;
                            }
                        }
                    }
                    if emit.n > 0 {
                        emit.flush_batch();
                        empty_sync_cnt = 0;
                    } else {
                        emit.maybe_flush_credit(true);
                        empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                        if (empty_sync_cnt & 63) == 0 {
                            emit.publish_stats();
                        }
                    }
                }
            }
            PollMode::U4 => {
                while sh.active.load(Ordering::Relaxed) {
                    while emit.n < max_k {
                        let rem = max_k - emit.n;
                        if rem >= 4 {
                            if unsafe {
                                poll_burst_spec::<PROTO, TX, FULL_READ, CLOSED, false>(
                                    &mut emit,
                                    ring_va,
                                    ring_iova,
                                    &mut expected_seq,
                                )
                            } {
                                break;
                            }
                        } else {
                            match unsafe {
                                poll_one_spec::<PROTO, TX, FULL_READ, CLOSED>(
                                    &mut emit,
                                    ring_va,
                                    ring_iova,
                                    expected_seq,
                                )
                            } {
                                SlotStatus::Ready => expected_seq += 1,
                                SlotStatus::Empty => {
                                    emit.local_empty += 1;
                                    break;
                                }
                                SlotStatus::PartialTear => {
                                    emit.local_partial += 1;
                                    continue;
                                }
                            }
                        }
                    }
                    if emit.n > 0 {
                        emit.flush_batch();
                        empty_sync_cnt = 0;
                    } else {
                        emit.maybe_flush_credit(true);
                        empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                        if (empty_sync_cnt & 63) == 0 {
                            emit.publish_stats();
                        }
                    }
                }
            }
            PollMode::U8 => {
                while sh.active.load(Ordering::Relaxed) {
                    while emit.n < max_k {
                        let rem = max_k - emit.n;
                        if PROTO == P_TAIL60 && rem >= 8 {
                            if unsafe {
                                poll_burst_spec::<PROTO, TX, FULL_READ, CLOSED, true>(
                                    &mut emit,
                                    ring_va,
                                    ring_iova,
                                    &mut expected_seq,
                                )
                            } {
                                break;
                            }
                        } else if rem >= 4 {
                            if unsafe {
                                poll_burst_spec::<PROTO, TX, FULL_READ, CLOSED, false>(
                                    &mut emit,
                                    ring_va,
                                    ring_iova,
                                    &mut expected_seq,
                                )
                            } {
                                break;
                            }
                        } else {
                            match unsafe {
                                poll_one_spec::<PROTO, TX, FULL_READ, CLOSED>(
                                    &mut emit,
                                    ring_va,
                                    ring_iova,
                                    expected_seq,
                                )
                            } {
                                SlotStatus::Ready => expected_seq += 1,
                                SlotStatus::Empty => {
                                    emit.local_empty += 1;
                                    break;
                                }
                                SlotStatus::PartialTear => {
                                    emit.local_partial += 1;
                                    continue;
                                }
                            }
                        }
                    }
                    if emit.n > 0 {
                        emit.flush_batch();
                        empty_sync_cnt = 0;
                    } else {
                        emit.maybe_flush_credit(true);
                        empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                        if (empty_sync_cnt & 63) == 0 {
                            emit.publish_stats();
                        }
                    }
                }
            }
            PollMode::AdaptU4 | PollMode::AdaptU8 => {
                let want_u8 = sh.poll_mode == PollMode::AdaptU8;
                let mut in_burst = false;
                let mut consec_hits: u32 = 0;
                while sh.active.load(Ordering::Relaxed) {
                    if !in_burst {
                        match unsafe {
                            poll_one_spec::<PROTO, TX, FULL_READ, CLOSED>(
                                &mut emit,
                                ring_va,
                                ring_iova,
                                expected_seq,
                            )
                        } {
                            SlotStatus::Ready => {
                                expected_seq += 1;
                                emit.flush_batch(); // immediate k=1 fast-fire: ZERO lookahead tax!
                                empty_sync_cnt = 0;
                                consec_hits += 1;
                                if consec_hits >= 4 && max_k > 1 {
                                    in_burst = true;
                                }
                            }
                            SlotStatus::Empty => {
                                emit.local_empty += 1;
                                consec_hits = 0;
                                emit.maybe_flush_credit(true);
                                empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                                if (empty_sync_cnt & 63) == 0 {
                                    emit.publish_stats();
                                }
                            }
                            SlotStatus::PartialTear => {
                                emit.local_partial += 1;
                                emit.maybe_flush_credit(true);
                                empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                                if (empty_sync_cnt & 63) == 0 {
                                    emit.publish_stats();
                                }
                            }
                        }
                    } else {
                        let mut hit_miss = false;
                        while emit.n < max_k {
                            let rem = max_k - emit.n;
                            if PROTO == P_TAIL60 && want_u8 && rem >= 8 {
                                if unsafe {
                                    poll_burst_spec::<PROTO, TX, FULL_READ, CLOSED, true>(
                                        &mut emit,
                                        ring_va,
                                        ring_iova,
                                        &mut expected_seq,
                                    )
                                } {
                                    hit_miss = true;
                                    break;
                                }
                            } else if rem >= 4 {
                                if unsafe {
                                    poll_burst_spec::<PROTO, TX, FULL_READ, CLOSED, false>(
                                        &mut emit,
                                        ring_va,
                                        ring_iova,
                                        &mut expected_seq,
                                    )
                                } {
                                    hit_miss = true;
                                    break;
                                }
                            } else {
                                match unsafe {
                                    poll_one_spec::<PROTO, TX, FULL_READ, CLOSED>(
                                        &mut emit,
                                        ring_va,
                                        ring_iova,
                                        expected_seq,
                                    )
                                } {
                                    SlotStatus::Ready => expected_seq += 1,
                                    SlotStatus::Empty => {
                                        emit.local_empty += 1;
                                        hit_miss = true;
                                        break;
                                    }
                                    SlotStatus::PartialTear => {
                                        emit.local_partial += 1;
                                        hit_miss = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if emit.n > 0 {
                            emit.flush_batch();
                            empty_sync_cnt = 0;
                        } else {
                            emit.maybe_flush_credit(true);
                            empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                            if (empty_sync_cnt & 63) == 0 {
                                emit.publish_stats();
                            }
                        }
                        if hit_miss {
                            in_burst = false;
                            consec_hits = 0;
                        }
                    }
                }
            }
        }
        emit.flush_batch();
        if emit.prev_bank_inflight {
            unsafe { dsb_st_inline() };
        }
        for _ in 0..200 {
            emit.maybe_flush_credit(true);
            if emit.credit_published >= emit.local_taken {
                break;
            }
            thread::sleep(Duration::from_micros(50));
        }
        emit.publish_stats();
    }

    fn dispatch_worker(arg: &WorkerArg) {
        let sh = &arg.shared;
        let closed = sh.work_mode == WorkMode::Closed;
        let full = sh.read_width == ReadWidth::Full;
        match (sh.proto, sh.tx_mode, full, closed) {
            (WireProto::Tail60, TxMode::Vec4, _, false) => run_worker_spec::<P_TAIL60, TX_VEC4, false, false>(arg),
            (WireProto::Tail60, TxMode::Vec4, _, true) => run_worker_spec::<P_TAIL60, TX_VEC4, false, true>(arg),
            (WireProto::Tail60, TxMode::None, _, false) => run_worker_spec::<P_TAIL60, TX_NONE, false, false>(arg),
            (WireProto::Tail60, TxMode::None, _, true) => run_worker_spec::<P_TAIL60, TX_NONE, false, true>(arg),

            (WireProto::Toggle64, TxMode::LmtImm, _, false) => run_worker_spec::<P_TOGGLE64, TX_LMT_IMM, true, false>(arg),
            (WireProto::Toggle64, TxMode::LmtImm, _, true) => run_worker_spec::<P_TOGGLE64, TX_LMT_IMM, true, true>(arg),
            (WireProto::Toggle64, TxMode::NcStrbVec4, false, false) => run_worker_spec::<P_TOGGLE64, TX_NC_STRB_VEC4, false, false>(arg),
            (WireProto::Toggle64, TxMode::NcStrbVec4, false, true) => run_worker_spec::<P_TOGGLE64, TX_NC_STRB_VEC4, false, true>(arg),
            (WireProto::Toggle64, TxMode::NcStrbVec4, true, false) => run_worker_spec::<P_TOGGLE64, TX_NC_STRB_VEC4, true, false>(arg),
            (WireProto::Toggle64, TxMode::NcStrbVec4, true, true) => run_worker_spec::<P_TOGGLE64, TX_NC_STRB_VEC4, true, true>(arg),
            (WireProto::Toggle64, TxMode::None, false, false) => run_worker_spec::<P_TOGGLE64, TX_NONE, false, false>(arg),
            (WireProto::Toggle64, TxMode::None, true, false) => run_worker_spec::<P_TOGGLE64, TX_NONE, true, false>(arg),

            (WireProto::Toggle256, TxMode::NcStrbVec4, _, false) => run_worker_spec::<P_TOGGLE256, TX_NC_STRB_VEC4, false, false>(arg),
            (WireProto::Toggle256, TxMode::NcStrbVec4, _, true) => run_worker_spec::<P_TOGGLE256, TX_NC_STRB_VEC4, false, true>(arg),
            (WireProto::Toggle256, TxMode::LmtHybrid, _, false) => run_worker_spec::<P_TOGGLE256, TX_LMT_HYBRID, false, false>(arg),
            (WireProto::Toggle256, TxMode::LmtHybrid, _, true) => run_worker_spec::<P_TOGGLE256, TX_LMT_HYBRID, false, true>(arg),
            (WireProto::Toggle256, TxMode::L1copyVec4, _, false) => run_worker_spec::<P_TOGGLE256, TX_L1COPY_VEC4, true, false>(arg),
            (WireProto::Toggle256, TxMode::L1copyVec4, _, true) => run_worker_spec::<P_TOGGLE256, TX_L1COPY_VEC4, true, true>(arg),
            (WireProto::Toggle256, TxMode::None, _, false) => run_worker_spec::<P_TOGGLE256, TX_NONE, false, false>(arg),
            _ => unreachable!("validated in main()"),
        }
    }

    extern "C" fn worker_main(arg: *mut c_void) -> i32 {
        let wa = unsafe { &*(arg as *const WorkerArg) };
        let sh = &wa.shared;
        let mut last_gen = 0u64;
        while !sh.stop.load(Ordering::Acquire) {
            let g = sh.run_gen.load(Ordering::Acquire);
            if g != last_gen && sh.active.load(Ordering::Acquire) {
                last_gen = g;
                dispatch_worker(wa);
            } else {
                thread::sleep(Duration::from_micros(100));
            }
        }
        0
    }

    fn hist_summary_json(h0: &[u64; 65], h1: &[u64; 65]) -> String {
        let mut total_calls = 0u64;
        let mut total_pkts = 0u64;
        let mut d = [0u64; 65];
        for k in 1..=64 {
            let v = h1[k].saturating_sub(h0[k]);
            d[k] = v;
            total_calls += v;
            total_pkts += v * (k as u64);
        }
        if total_calls == 0 {
            return "{\"calls\":0,\"avg_k\":0.0,\"p50_k\":0,\"p99_k\":0,\"max_k\":0,\"pct_k1\":0.0,\"pct_kmax\":0.0}".to_string();
        }
        let avg_k = total_pkts as f64 / total_calls as f64;
        let mut p50_k = 0usize;
        let mut p99_k = 0usize;
        let mut max_k = 0usize;
        let mut acc = 0u64;
        let t50 = (total_calls + 1) / 2;
        let t99 = (total_calls * 99 + 99) / 100;
        for k in 1..=64 {
            if d[k] > 0 {
                max_k = k;
                acc += d[k];
                if p50_k == 0 && acc >= t50 {
                    p50_k = k;
                }
                if p99_k == 0 && acc >= t99 {
                    p99_k = k;
                }
            }
        }
        let pct_k1 = (d[1] as f64) * 100.0 / (total_calls as f64);
        let pct_kmax = if max_k > 0 {
            (d[max_k] as f64) * 100.0 / (total_calls as f64)
        } else {
            0.0
        };
        format!(
            "{{\"calls\":{total_calls},\"avg_k\":{avg_k:.3},\"p50_k\":{p50_k},\"p99_k\":{p99_k},\"max_k\":{max_k},\"pct_k1\":{pct_k1:.2},\"pct_kmax\":{pct_kmax:.2}}}"
        )
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let app_args = init_eal()?;
        let args = Args::parse_from(app_args);

        if args.restore {
            let r = restore_defaults(SLOT)?;
            println!("mrv275_card --restore: {r:?}");
            unsafe { ffi::rte_eal_cleanup() };
            return Ok(());
        }

        let wire = args.proto.as_wire();
        match (wire, args.tx_mode) {
            (WireProto::Tail60, TxMode::Vec4 | TxMode::None) => {}
            (WireProto::Toggle64, TxMode::LmtImm | TxMode::NcStrbVec4 | TxMode::None) => {}
            (WireProto::Toggle256, TxMode::NcStrbVec4 | TxMode::LmtHybrid | TxMode::L1copyVec4 | TxMode::None) => {}
            (p, t) => {
                return Err(format!("invalid combination --proto {p:?} --tx-mode {}", t.as_str()).into());
            }
        }
        if args.tx_mode == TxMode::LmtImm && args.read_width != ReadWidth::Full {
            return Err("--tx-mode lmt-imm requires --read-width full".into());
        }
        if args.tx_mode == TxMode::None && args.work_mode == WorkMode::Closed && wire != WireProto::Tail60 {
            return Err("--tx-mode none --work-mode closed only supported for tail60".into());
        }

        let nb_workers = match args.topo {
            Topo::Sf1c => 1usize,
            Topo::Mf4c => 4usize,
        };
        let lcores = worker_lcores(nb_workers)?;
        let cpus: Vec<usize> = lcores.iter().map(|&c| c as usize).collect();

        // 1. Reserve 4 MiB BAR4 slot-15 backing memzone (physically contiguous, 4 MiB aligned)
        let bar4_name = CString::new("mrv275_bar4_slot15")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(bar4_name.as_ptr(), SLOT_BYTES, 0, SLOT_BYTES as u32)
        };
        if bar4_mz.is_null() {
            return Err(format!("bar4 memzone reserve failed: {}", dpdk_err()).into());
        }
        let bar4_wb_va = unsafe { ffi::dpdk_sys_memzone_addr(bar4_mz) as *mut u8 };
        let bar4_iova = unsafe { ffi::dpdk_sys_memzone_iova(bar4_mz) };
        unsafe { ptr::write_bytes(bar4_wb_va, 0, SLOT_BYTES) };
        let bar4_pa = virt_to_phys(bar4_wb_va as usize)?;
        if (bar4_pa & (SLOT_BYTES as u64 - 1)) != 0 {
            return Err(format!("bar4_pa {bar4_pa:#x} not 4 MiB aligned").into());
        }
        unsafe {
            ptr::write_volatile(bar4_wb_va.add(READY_OFFSET) as *mut u64, READY);
            ptr::write_volatile(bar4_wb_va.add(NONCE_OFFSET) as *mut u64, 0);
            dc_civac(bar4_wb_va.add(READY_OFFSET));
            dc_civac(bar4_wb_va.add(NONCE_OFFSET));
            asm!("dsb sy", options(nostack));
        }

        let nc_guard = Bar4NcMapping::open_and_map(&args.bar4_dev, bar4_wb_va, bar4_pa)?;
        let bar4_poll_ptr = nc_guard.as_ptr();
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;

        // 2. Optional core-local L1 TX ring memzone for `l1copy-vec4` (`256 B`)
        let l1_per_core = L1_RING_SLOTS * 256;
        let (l1_va, l1_iova) = if args.tx_mode == TxMode::L1copyVec4 {
            let lname = CString::new("mrv275_l1_tx_ring")?;
            let lmz = unsafe {
                ffi::dpdk_sys_memzone_reserve_contig(lname.as_ptr(), l1_per_core * nb_workers, 0, 128)
            };
            if lmz.is_null() {
                return Err(format!("l1 tx ring reserve failed: {}", dpdk_err()).into());
            }
            let va = unsafe { ffi::dpdk_sys_memzone_addr(lmz) as *mut u8 };
            let iova = unsafe { ffi::dpdk_sys_memzone_iova(lmz) };
            unsafe { ptr::write_bytes(va, 0, l1_per_core * nb_workers) };
            (va, iova)
        } else {
            (ptr::null_mut(), 0u64)
        };

        // 3. Initialize eth0 (`0002:02:00.0`) when `tx_mode != none`
        let dst_mac = match &args.dst_mac {
            Some(s) => parse_mac(s).map_err(|e| -> Box<dyn Error> { e.into() })?,
            None => UNMATCHED_DST_MAC,
        };
        let hdr48_apad6_252 = build_hdr48_apad6(dst_mac, 252);

        let mut eth_port = 0u16;
        let mut txq_infos = Vec::new();
        let mut pools = Vec::new();
        let uses_eth0 = args.tx_mode.uses_eth0();

        if uses_eth0 {
            let dev_c = CString::new(args.eth_dev.as_str())?;
            if unsafe { ffi::rte_eth_dev_get_port_by_name(dev_c.as_ptr(), &mut eth_port) } != 0 {
                return Err(format!("eth0 {} not found: {}", args.eth_dev, dpdk_err()).into());
            }
            let socket_id = unsafe { ffi::rte_eth_dev_socket_id(eth_port) };
            let nb_tx_q = nb_workers as u16;
            let tx_offloads = if args.tx_mode.needs_w16() {
                unsafe { ffi::dpdk_sys_tx_offload_multi_segs() }
            } else {
                unsafe { ffi::dpdk_sys_tx_offload_mbuf_fast_free() }
            };
            let rc = unsafe {
                ffi::dpdk_sys_eth_dev_configure_ex(eth_port, 1, nb_tx_q, 1500, 0, 0, tx_offloads)
            };
            if rc != 0 {
                return Err(format!("eth0 configure failed: rc={rc} {}", dpdk_err()).into());
            }
            let pname = CString::new("m275c_rx_mp")?;
            let mp = unsafe {
                ffi::rte_pktmbuf_pool_create(pname.as_ptr(), 1024, 128, 0, 2048, socket_id)
            };
            if mp.is_null() {
                return Err(format!("pool create failed: {}", dpdk_err()).into());
            }
            pools.push(mp);
            for q in 0..nb_tx_q {
                let rc = unsafe {
                    ffi::dpdk_sys_eth_dev_tx_queue_setup_fast(
                        eth_port,
                        q,
                        TX_DESC,
                        socket_id as u32,
                        tx_offloads,
                    )
                };
                if rc != 0 {
                    return Err(format!("txq setup q={q} failed: rc={rc} {}", dpdk_err()).into());
                }
            }
            let rc = unsafe {
                ffi::rte_eth_rx_queue_setup(eth_port, 0, 512, socket_id as u32, ptr::null(), pools[0])
            };
            if rc != 0 {
                return Err(format!("rxq setup failed: rc={rc}").into());
            }
            let _ = unsafe { ffi::dpdk_sys_eth_disable_flow_ctrl(eth_port) };
            let rc = unsafe { ffi::rte_eth_dev_start(eth_port) };
            if rc != 0 {
                return Err(format!("eth0 start failed: rc={rc}").into());
            }
            if nb_tx_q > 1 {
                let rc = unsafe { ffi::rte_eth_set_queue_rate_limit(eth_port, 0, 100_000) };
                eprintln!("mrv275_card: rte_eth_set_queue_rate_limit(q=0, 100000) -> {rc}");
            }
            for q in 0..nb_tx_q {
                let mut info = ffi::dpdk_sys_cn10k_txq_info::default();
                if unsafe { ffi::dpdk_sys_cn10k_txq_inspect(eth_port, q, &mut info) } != 0 {
                    return Err(format!("txq_inspect q={q} failed").into());
                }
                txq_infos.push(info);
            }
        } else {
            for _ in 0..nb_workers {
                txq_infos.push(ffi::dpdk_sys_cn10k_txq_info::default());
            }
        }

        let sqes_log2 = txq_infos[0].sqes_per_sqb_log2;
        let sqb_adj = txq_infos[0].nb_sqb_bufs_adj;

        let shared = Arc::new(SharedState {
            topo: args.topo,
            proto: wire,
            read_width: args.read_width,
            poll_mode: args.poll_mode,
            tx_mode: args.tx_mode,
            work_mode: args.work_mode,
            dyn_max: args.dyn_max,
            credit_step: args.credit_step,
            bar4_poll_ptr,
            bar4_iova,
            hdr48_apad6_252,
            l1_va,
            l1_iova,
            l1_per_core,
            txq_infos,
            active: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            run_gen: AtomicU64::new(0),
            host_window: AtomicU64::new((wire.ring_slots() / 2) as u64),
            out_ptrs: std::array::from_fn(|_| AtomicU64::new(0)),
            stats: (0..nb_workers).map(|_| WorkerStats::new()).collect(),
        });

        // 4. Claim PEM0 outbound WC windows (strictly 255..=248, host VF0 = pf 0 vf 1)
        let mut out_windows: Vec<OutboundWindow> = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            out_windows.push(OutboundWindow::claim(255 - w, 0, 1, true)?);
        }

        let sh_sig = shared.clone();
        ctrlc::set_handler(move || {
            sh_sig.active.store(false, Ordering::Release);
            sh_sig.stop.store(true, Ordering::Release);
        })?;

        // 5. Launch card worker threads via DPDK EAL
        let mut wargs: Vec<Box<WorkerArg>> = Vec::new();
        for (i, &lc) in lcores.iter().enumerate() {
            wargs.push(Box::new(WorkerArg {
                shared: shared.clone(),
                wid: i,
                lcore_id: lc,
            }));
        }
        for (i, &lc) in lcores.iter().enumerate() {
            let p = &mut *wargs[i] as *mut WorkerArg as *mut c_void;
            let rc = unsafe { ffi::rte_eal_remote_launch(Some(worker_main), p, lc) };
            if rc != 0 {
                return Err(format!("remote_launch lc={lc} failed: rc={rc}").into());
            }
        }

        let pmu = CardPmu::open(&cpus).map_err(|e| -> Box<dyn Error> { e.into() })?;
        let lease_listener = TcpListener::bind(&args.control)?;
        let rpc_listener = TcpListener::bind(&args.rpc)?;
        rpc_listener.set_nonblocking(true)?;
        let nonce_word: &AtomicU64 =
            unsafe { &*(bar4_wb_va.add(NONCE_OFFSET) as *const AtomicU64) };

        thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let _lease_srv = lease::serve(scope, lease_listener, nonce_word)?;
            println!(
                "MRV275_CARD READY topo={} proto={} width={} poll={} tx={} mode={} cores={} dyn_max={} sqes_log2={} sqb_adj={}",
                args.topo.as_str(),
                args.proto.as_str(),
                args.read_width.as_str(),
                args.poll_mode.as_str(),
                args.tx_mode.as_str(),
                match args.work_mode {
                    WorkMode::Oneway => "oneway",
                    WorkMode::Closed => "closed",
                },
                nb_workers,
                args.dyn_max,
                sqes_log2,
                sqb_adj,
            );
            let _ = std::io::stdout().flush();

            let mut snap_pmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
            let mut snap_taken0 = 0u64;
            let mut snap_eth0_sw = 0u64;
            let mut snap_steorl0 = 0u64;
            let mut snap_empty0 = 0u64;
            let mut snap_partial0 = 0u64;
            let mut snap_burst0 = 0u64;
            let mut snap_u1_0 = 0u64;
            let mut snap_fc_stalls0 = 0u64;
            let mut snap_hist0 = [0u64; 65];
            let mut snap_eth0_hw = unsafe { std::mem::zeroed::<ffi::rte_eth_stats>() };

            while !shared.stop.load(Ordering::Acquire) {
                match rpc_listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let mut line = String::new();
                        let mut br = BufReader::new(stream.try_clone()?);
                        if br.read_line(&mut line).is_err() {
                            continue;
                        }
                        let cmd = line.trim();
                        if let Some(rest) = cmd.strip_prefix("ATTACH ") {
                            let host_iova =
                                u64::from_str_radix(rest.trim().trim_start_matches("0x"), 16)
                                    .unwrap_or(0);
                            shared.active.store(false, Ordering::Release);
                            thread::sleep(Duration::from_millis(2));
                            let aligned_base = host_iova & !(OUTBOUND_REGION_BYTES - 1);
                            let sub_off = (host_iova - aligned_base) as usize;
                            for (w, win) in out_windows.iter_mut().enumerate() {
                                win.retarget_range(aligned_base, sub_off, HOST_MZ_BYTES)?;
                                shared.out_ptrs[w].store(win.as_ptr() as u64, Ordering::Release);
                            }
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "START" || cmd.starts_with("START ") {
                            let req_win = cmd
                                .strip_prefix("START ")
                                .and_then(|s| s.trim().parse::<u64>().ok())
                                .unwrap_or((wire.ring_slots() / 2) as u64);
                            shared.host_window.store(req_win, Ordering::Release);
                            shared.active.store(false, Ordering::Release);
                            thread::sleep(Duration::from_millis(2));
                            unsafe {
                                ptr::write_bytes(bar4_wb_va, 0, SLOT_BYTES - 65536);
                                for off in (0..(SLOT_BYTES - 65536)).step_by(64) {
                                    dc_civac(bar4_wb_va.add(off));
                                }
                                asm!("dsb sy", options(nostack));
                            }
                            let _ = nc_guard.clean_inval();
                            shared.reset_run();
                            if uses_eth0 {
                                unsafe { ffi::rte_eth_stats_reset(eth_port) };
                            }
                            shared.run_gen.fetch_add(1, Ordering::AcqRel);
                            shared.active.store(true, Ordering::Release);
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "SNAP0" {
                            snap_pmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
                            snap_taken0 = shared.stats.iter().map(|s| s.taken.load(Ordering::Relaxed)).sum();
                            snap_eth0_sw = shared.stats.iter().map(|s| s.eth_pkts.load(Ordering::Relaxed)).sum();
                            snap_steorl0 = shared.stats.iter().map(|s| s.steorl_calls.load(Ordering::Relaxed)).sum();
                            snap_empty0 = shared.stats.iter().map(|s| s.empty_polls.load(Ordering::Relaxed)).sum();
                            snap_partial0 = shared.stats.iter().map(|s| s.partial.load(Ordering::Relaxed)).sum();
                            snap_burst0 = shared.stats.iter().map(|s| s.burst_pkts.load(Ordering::Relaxed)).sum();
                            snap_u1_0 = shared.stats.iter().map(|s| s.u1_pkts.load(Ordering::Relaxed)).sum();
                            snap_fc_stalls0 = shared.stats.iter().map(|s| s.fc_gate_stalls.load(Ordering::Relaxed)).sum();
                            for k in 0..=64 {
                                snap_hist0[k] = shared
                                    .stats
                                    .iter()
                                    .map(|s| s.batch_hist[k].load(Ordering::Relaxed))
                                    .sum();
                            }
                            if uses_eth0 {
                                unsafe { ffi::rte_eth_stats_get(eth_port, &mut snap_eth0_hw) };
                            }
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "SNAP1" {
                            let snap_pmu1 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
                            let taken1: u64 = shared.stats.iter().map(|s| s.taken.load(Ordering::Relaxed)).sum();
                            let eth1_sw: u64 = shared.stats.iter().map(|s| s.eth_pkts.load(Ordering::Relaxed)).sum();
                            let steorl1: u64 = shared.stats.iter().map(|s| s.steorl_calls.load(Ordering::Relaxed)).sum();
                            let empty1: u64 = shared.stats.iter().map(|s| s.empty_polls.load(Ordering::Relaxed)).sum();
                            let corrupt1: u64 = shared.stats.iter().map(|s| s.corrupt.load(Ordering::Relaxed)).sum();
                            let partial1: u64 = shared.stats.iter().map(|s| s.partial.load(Ordering::Relaxed)).sum();
                            let ooo1: u64 = shared.stats.iter().map(|s| s.ooo.load(Ordering::Relaxed)).sum();
                            let burst1: u64 = shared.stats.iter().map(|s| s.burst_pkts.load(Ordering::Relaxed)).sum();
                            let u1_1: u64 = shared.stats.iter().map(|s| s.u1_pkts.load(Ordering::Relaxed)).sum();
                            let fc_stalls1: u64 = shared.stats.iter().map(|s| s.fc_gate_stalls.load(Ordering::Relaxed)).sum();
                            let mut hist1 = [0u64; 65];
                            for k in 0..=64 {
                                hist1[k] = shared
                                    .stats
                                    .iter()
                                    .map(|s| s.batch_hist[k].load(Ordering::Relaxed))
                                    .sum();
                            }
                            let mut d_hw_pkts = 0u64;
                            let mut d_hw_bytes = 0u64;
                            let mut d_hw_err = 0u64;
                            if uses_eth0 {
                                let mut hw1 = unsafe { std::mem::zeroed::<ffi::rte_eth_stats>() };
                                unsafe { ffi::rte_eth_stats_get(eth_port, &mut hw1) };
                                d_hw_pkts = hw1.opackets.saturating_sub(snap_eth0_hw.opackets);
                                d_hw_bytes = hw1.obytes.saturating_sub(snap_eth0_hw.obytes);
                                d_hw_err = hw1.oerrors.saturating_sub(snap_eth0_hw.oerrors);
                            }
                            let taken_win = taken1.saturating_sub(snap_taken0);
                            let empty_win = empty1.saturating_sub(snap_empty0);
                            let partial_win = partial1.saturating_sub(snap_partial0);
                            let burst_win = burst1.saturating_sub(snap_burst0);
                            let u1_win = u1_1.saturating_sub(snap_u1_0);
                            let fc_stalls_win = fc_stalls1.saturating_sub(snap_fc_stalls0);
                            let burst_pct = if burst_win + u1_win > 0 {
                                (burst_win as f64) * 100.0 / ((burst_win + u1_win) as f64)
                            } else {
                                0.0
                            };
                            let (pmu_json, _) = pmu.delta_json(&snap_pmu0, &snap_pmu1);
                            let bhist_json = hist_summary_json(&snap_hist0, &hist1);
                            let _ = writeln!(
                                stream,
                                "{{\"ok\":true,\"taken_win\":{taken_win},\"eth_sw_win\":{},\"eth_hw_pkts\":{d_hw_pkts},\"eth_hw_bytes\":{d_hw_bytes},\"eth_hw_err\":{d_hw_err},\"steorl_win\":{},\"empty_polls_win\":{empty_win},\"empty_polls_tot\":{empty1},\"partial_win\":{partial_win},\"partial_tot\":{partial1},\"corrupt\":{corrupt1},\"ooo\":{ooo1},\"burst_win\":{burst_win},\"u1_win\":{u1_win},\"burst_pct\":{burst_pct:.2},\"fc_gate_stalls_win\":{fc_stalls_win},\"fc_gate_stalls_tot\":{fc_stalls1},\"batch_hist\":{bhist_json},\"pmu\":{pmu_json}}}",
                                eth1_sw.saturating_sub(snap_eth0_sw),
                                steorl1.saturating_sub(snap_steorl0),
                            );
                        } else if cmd == "STOP" {
                            shared.active.store(false, Ordering::Release);
                            thread::sleep(Duration::from_millis(5));
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "DETACH" {
                            shared.active.store(false, Ordering::Release);
                            thread::sleep(Duration::from_millis(5));
                            for (w, win) in out_windows.iter_mut().enumerate() {
                                shared.out_ptrs[w].store(0, Ordering::Release);
                                let _ = win.detach();
                            }
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "QUIT" {
                            shared.active.store(false, Ordering::Release);
                            shared.stop.store(true, Ordering::Release);
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
            Ok(())
        })?;

        shared.active.store(false, Ordering::Release);
        shared.stop.store(true, Ordering::Release);
        for &lc in &lcores {
            unsafe { ffi::rte_eal_wait_lcore(lc) };
        }
        for (w, win) in out_windows.iter_mut().enumerate() {
            shared.out_ptrs[w].store(0, Ordering::Release);
            let _ = win.detach();
        }
        out_windows.clear();
        if uses_eth0 {
            thread::sleep(Duration::from_millis(30));
            unsafe { ffi::rte_eth_dev_stop(eth_port) };
        }
        drop(nc_guard);
        drop(_bar4_win);
        unsafe { ffi::rte_eal_cleanup() };
        Ok(())
    }
}
