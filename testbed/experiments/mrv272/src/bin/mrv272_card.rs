//! MRV-272 CN106 card-side benchmark (aarch64, root):
//! Single-core (`sf1c`) & 4-core (`mf4c`) 64 B (`60 B` L2) real clean-payload
//! 4-beat 1-bit ordering toggle stripping + CN106 hardware LMT-IMM dynamic batch (`1..K`),
//! comparing:
//!   - LMT strip paths: `reg` (register strip -> NEON `stp q` to LMT) vs `inplace`
//!     (copy BAR4 -> Normal-WB LMT line -> in-place L1D verify & restore -> `STEORL`)
//!     vs `ffi-baseline` (MRV-267 volatile scalar C FFI).
//!   - BAR4 polling / software prefetch modes: `nc` (`u1`, `u1-prfm`, `u4`, `adapt-u4`)
//!     vs `wb` (`u1` = `WB+ldar`, `u1-prfm` = `WB+ldar+prfm pldl1strm`, `u1-prfm-keep` = `WB+ldar+prfm pldl1keep`).
//!   - `Normal-WB` 13.4 M/s snoop-wall phase boundary (`oneway W=2048` vs `closed W=1..512`, `K=1` vs `K=4`).

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv272_card runs on the aarch64 CN106 card");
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
    use mrv272::{
        CELL_STRIDE, CREDIT_LINE_OFFSET, CreditCell, HOST_MZ_BYTES, MAX_CARD_CORES,
        REPLY_RING_SLOTS, REPLY_SLOT_STRIDE, RING_BYTES, RING_MASK, ReplyCell, SIGN_BIT,
        SLOT_BYTES, UNMATCHED_DST_MAC, build_hdr48_apad6, parse_mac, payload_tag,
        phase_bit_for_seq,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::pmu::{PerfCounter, PerfSample};

    const TX_DESC: u16 = 4096;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Topo {
        /// Single-flow, 1 card core -> SQ[0].
        Sf1c,
        /// Multi-flow (`F = 64`), 4 independent BAR4 rings -> 4 card cores -> 4 SQ[0..3] (`RLIMIT`).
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
    enum Bar4Mode {
        /// Full 4 MiB standard Linux `MT_NORMAL_NC (0x44)` via `/dev/bar4_mair` (`enable_custom_mair=0`).
        Nc,
        /// Full 4 MiB standard `Normal-WB (0xFF)` DPDK memzone VA (`ldar` Acquire guarded).
        Wb,
    }

    impl Bar4Mode {
        fn as_str(self) -> &'static str {
            match self {
                Self::Nc => "nc",
                Self::Wb => "wb",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum PollMode {
        /// Single-slot 1-pass `2x ldp q` (`WB` uses `ldar` guard first).
        U1,
        /// `u1` + confirmed-hit `prfm pldl1strm` (`+4` slots ahead).
        U1Prfm,
        /// `u1` + confirmed-hit `prfm pldl1keep` (`+4` slots ahead).
        U1PrfmKeep,
        /// Static 4-slot software load-pipelining (`8x ldp q` into 16 NEON regs, `MLP = 4`).
        U4,
        /// Zero-compromise adaptive mode: Idle fast-fire `u1` (`k=1`, zero lookahead tax),
        /// transitions on `consec_hits >= 2` to `u4_ldpq` pipelined dynamic batch `1..K`,
        /// drops immediately back to `u1` on first empty slot (frontier reached).
        AdaptU4,
        /// Static 8-slot software load-pipelining (`8x ldr` for `--read-8b`, `MLP = 8`).
        U8,
    }

    impl PollMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::U1 => "u1",
                Self::U1Prfm => "u1-prfm",
                Self::U1PrfmKeep => "u1-prfm-keep",
                Self::U4 => "u4",
                Self::AdaptU4 => "adapt-u4",
                Self::U8 => "u8",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum LmtPath {
        /// Verify & restore 1-bit toggle in ARM registers, then inline NEON `stp q` into LMT (`apad=0`).
        Reg,
        /// Copy raw 64 B from BAR4 straight into Normal-WB LMT line, then read-back, verify &
        /// restore 1-bit toggle IN-PLACE inside the LMT line in L1D before `STEORL`.
        Inplace,
        /// MRV-267 style C FFI `dpdk_sys_cn10k_lmt_write_imm60_apad6` (`12x volatile u64`).
        FfiBaseline,
    }

    impl LmtPath {
        fn as_str(self) -> &'static str {
            match self {
                Self::Reg => "reg",
                Self::Inplace => "inplace",
                Self::FfiBaseline => "ffi-baseline",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum TxMode {
        /// Pure BAR4 poll + 1-bit toggle strip + credit/reply floor (no `eth0` TX).
        None,
        /// Hardware LMT-line inline `NIX_SEND_IMM_S` (`60 B` L2 / `64 B` wire) dynamic batch `1..K`.
        LmtImm,
    }

    impl TxMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::None => "none",
                Self::LmtImm => "lmt-imm",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkMode {
        Oneway,
        Closed,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum EmptyBackoff {
        None,
        Yield,
        Isb1,
        Isb4,
        Isb16,
    }


    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Topo::Sf1c)]
        topo: Topo,
        #[arg(long, value_enum, default_value_t = Bar4Mode::Nc)]
        bar4_mode: Bar4Mode,
        #[arg(long, value_enum, default_value_t = PollMode::AdaptU4)]
        poll_mode: PollMode,
        #[arg(long, value_enum, default_value_t = LmtPath::Reg)]
        lmt_path: LmtPath,
        #[arg(long, value_enum, default_value_t = TxMode::LmtImm)]
        tx_mode: TxMode,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        /// Dynamic batch upper cap `K` (`1..=32`, default `16`).
        #[arg(long, default_value_t = 16)]
        dyn_max: usize,
        /// Issue `dc civac` after reading each Normal-WB BAR4 slot (default `false`).
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        wb_civac: bool,
        /// Read ONLY the trailing 8 B word (`w7`, offset +56) per slot instead of full 64 B (`--tx-mode none`).
        #[arg(long, default_value_t = false)]
        read_8b: bool,
        /// Backoff executed on pure-empty poll iterations (`emit.n == 0`) to throttle frontier spin-polling.
        #[arg(long, value_enum, default_value_t = EmptyBackoff::None)]
        empty_backoff: EmptyBackoff,
        /// Destination MAC for `ffi-baseline` (`reg`/`inplace` preserve the host-encoded wire header).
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
    // Explicit ARM64 NEON / LMT / Prefetch primitives (zero FFI on hot path!)
    // -------------------------------------------------------------------------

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

    /// Issue 4 independent 64 B BAR4 reads (`8x ldp q` into 16 NEON vregs) back-to-back
    /// with ZERO stack spills, achieving `MLP = 4` across CN106 shared L3 (`TAD`).
    #[inline(always)]
    unsafe fn load_4x64b_ldpq_regs(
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
    unsafe fn store_lmt_imm60_apad0_neon(
        dst: *mut u8,
        hdr_w0: u64,
        imm_w0: u64,
        q0: uint64x2_t,
        q1: uint64x2_t,
        q2: uint64x2_t,
        q3: uint64x2_t,
    ) {
        let dst_pay = unsafe { dst.add(24) };
        unsafe {
            asm!(
                "stp {hdr}, xzr, [{dst}, #0]",
                "str {imm}, [{dst}, #16]",
                "stp {q0:q}, {q1:q}, [{pay}, #0]",
                "stp {q2:q}, {q3:q}, [{pay}, #32]",
                dst = in(reg) dst,
                pay = in(reg) dst_pay,
                hdr = in(reg) hdr_w0,
                imm = in(reg) imm_w0,
                q0 = in(vreg) q0,
                q1 = in(vreg) q1,
                q2 = in(vreg) q2,
                q3 = in(vreg) q3,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Zero-cache-line-split 16 B aligned store of 96 B `NIX_SEND_IMM_S (apad=0, size=60)` into LMT.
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
    unsafe fn prfm_pldl1strm(at: *const u8) {
        unsafe {
            asm!("prfm pldl1strm, [{p}]", p = in(reg) at, options(nostack, preserves_flags));
        }
    }

    #[inline(always)]
    unsafe fn prfm_pldl1keep(at: *const u8) {
        unsafe {
            asm!("prfm pldl1keep, [{p}]", p = in(reg) at, options(nostack, preserves_flags));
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
    unsafe fn flush_lmt_uniform_dw5(io_addr: u64, lmt_id: u16, n_lines: usize) {
        const D: u64 = 5; // 6 x 16 B = 96 B SQE (`NIX_SEND_IMM_S`, 60 B L2 frame)
        const ALL15: u64 = (D * 0x0000_0492_4924_9249u64) << 19;
        let pa = io_addr | (D << 4);
        if n_lines <= 16 {
            let mask = if n_lines == 1 {
                0u64
            } else {
                ((1u64 << (3 * (n_lines - 1))) - 1) << 19
            };
            let data = (lmt_id as u64) | (((n_lines - 1) as u64) << 12) | (ALL15 & mask);
            unsafe { steorl_inline(data, pa) };
        } else {
            let data0 = (lmt_id as u64) | (15u64 << 12) | ALL15;
            unsafe { steorl_inline(data0, pa) };
            let rem = n_lines - 16;
            let mask1 = if rem == 1 {
                0u64
            } else {
                ((1u64 << (3 * (rem - 1))) - 1) << 19
            };
            let data1 = ((lmt_id as u64) + 16) | (((rem - 1) as u64) << 12) | (ALL15 & mask1);
            unsafe { steorl_inline(data1, pa) };
        }
        unsafe { dsb_st_inline() };
    }

    #[inline(always)]
    unsafe fn flush_lmt_bank16_nodsb(io_addr: u64, lmt_id: u16, n_lines: usize) {
        const D: u64 = 5;
        const ALL15: u64 = (D * 0x0000_0492_4924_9249u64) << 19;
        let pa = io_addr | (D << 4);
        let mask = if n_lines == 1 {
            0u64
        } else {
            ((1u64 << (3 * (n_lines - 1))) - 1) << 19
        };
        let data = (lmt_id as u64) | (((n_lines - 1) as u64) << 12) | (ALL15 & mask);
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

    /// Cache-line isolated per-worker stats published with plain `store(Relaxed)` (zero atomic RMW on hot path!).
    #[repr(align(128))]
    struct WorkerStats {
        taken: AtomicU64,
        empty_polls: AtomicU64,
        corrupt: AtomicU64,
        partial: AtomicU64,
        ooo: AtomicU64,
        eth_pkts: AtomicU64,
        steorl_calls: AtomicU64,
        u4_pkts: AtomicU64,
        u1_pkts: AtomicU64,
        batch_hist: [AtomicU64; 33],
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
                u4_pkts: AtomicU64::new(0),
                u1_pkts: AtomicU64::new(0),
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
            self.u4_pkts.store(0, Ordering::Relaxed);
            self.u1_pkts.store(0, Ordering::Relaxed);
            for b in &self.batch_hist {
                b.store(0, Ordering::Relaxed);
            }
        }
    }

    struct SharedState {
        topo: Topo,
        bar4_mode: Bar4Mode,
        poll_mode: PollMode,
        lmt_path: LmtPath,
        tx_mode: TxMode,
        work_mode: WorkMode,
        dyn_max: usize,
        wb_civac: bool,
        read_8b: bool,
        empty_backoff: EmptyBackoff,
        credit_step: u64,
        bar4_poll_ptr: *mut u8,
        hdr48_apad6: [u64; 6],
        txq_infos: Vec<ffi::dpdk_sys_cn10k_txq_info>,
        active: AtomicBool,
        stop: AtomicBool,
        run_gen: AtomicU64,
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

    /// Zero-atomic core-private emitter writing directly to this core's hardware LMT lines.
    struct CoreEmitter<'a> {
        sh: &'a SharedState,
        wid: usize,
        lmt_id: u16,
        lmt_base: usize,
        io_addr: u64,
        hdr_w0_imm60: u64,
        imm_w0_apad0: u64,
        txq_info: ffi::dpdk_sys_cn10k_txq_info,
        out_base: *mut u8,
        reply_ring_base: *mut u8,
        fc_local: i64,
        credit_acc: u64,
        credit_total: u64,
        // Local non-atomic counters (flushed to WorkerStats via plain relaxed stores)
        local_taken: u64,
        local_empty: u64,
        local_corrupt: u64,
        local_partial: u64,
        local_ooo: u64,
        local_eth_pkts: u64,
        local_steorl: u64,
        local_u4_pkts: u64,
        local_u1_pkts: u64,
        local_hist: [u64; 33],
        staged_reply: [ReplyMeta; 32],
        bank_off: u16,
        prev_bank_inflight: bool,
        n: usize,
    }

    impl<'a> CoreEmitter<'a> {
        fn new(sh: &'a SharedState, wid: usize, lcore_id: u32) -> Self {
            let out_base = sh.out_ptrs[wid].load(Ordering::Acquire) as *mut u8;
            let reply_ring_base = if out_base.is_null() {
                ptr::null_mut()
            } else {
                unsafe { out_base.add(wid * REPLY_RING_SLOTS * REPLY_SLOT_STRIDE) }
            };
            let txq_idx = if sh.topo == Topo::Mf4c { wid } else { 0 };
            let txq_info = sh.txq_infos[txq_idx];
            let hdr_w0_imm60 = (txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64)
                | (5u64 << 40)
                | (1u64 << 19)
                | 60u64;
            let imm_w0_apad0 = (3u64 << 60) | 60u64;
            Self {
                sh,
                wid,
                lmt_id: (lcore_id as u16) << 5,
                lmt_base: txq_info.lmt_base as usize,
                io_addr: txq_info.io_addr,
                hdr_w0_imm60,
                imm_w0_apad0,
                txq_info,
                out_base,
                reply_ring_base,
                fc_local: 0,
                credit_acc: 0,
                credit_total: 0,
                local_taken: 0,
                local_empty: 0,
                local_corrupt: 0,
                local_partial: 0,
                local_ooo: 0,
                local_eth_pkts: 0,
                local_steorl: 0,
                local_u4_pkts: 0,
                local_u1_pkts: 0,
                local_hist: [0; 33],
                staged_reply: [ReplyMeta::default(); 32],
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
            st.u4_pkts.store(self.local_u4_pkts, Ordering::Relaxed);
            st.u1_pkts.store(self.local_u1_pkts, Ordering::Relaxed);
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

        /// Process 1 loaded 64 B BAR4 slot `[q0..q3]` into LMT line `lmt_id + self.n`.
        /// Implements all 3 LMT paths (`reg`, `inplace`, `ffi-baseline`) on the exact same
        /// 4-beat 1-bit ordering toggle protocol!
        #[inline(always)]
        fn process_slot_regs(
            &mut self,
            qs: [uint64x2_t; 4],
            exp_phase: u64,
            expected_seq: u64,
            from_u4: bool,
        ) -> SlotStatus {
            let idx = self.n;
            match self.sh.lmt_path {
                LmtPath::Reg => {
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
                        return if (d1 & d3 & d5 & d7) != 0 {
                            SlotStatus::Empty
                        } else {
                            SlotStatus::PartialTear
                        };
                    }
                    // Restore 3 stolen payload/header bits in registers + strip 4-byte trailer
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
                    if self.sh.tx_mode == TxMode::LmtImm {
                        let w0 = unsafe { vgetq_lane_u64::<0>(qs[0]) };
                        let w2 = unsafe { vgetq_lane_u64::<0>(qs[1]) };
                        let w4 = unsafe { vgetq_lane_u64::<0>(qs[2]) };
                        let cur_lmt = (self.lmt_id as usize) + (self.bank_off as usize) + idx;
                        let dst = (self.lmt_base + (cur_lmt << 7)) as *mut u8;
                        unsafe {
                            store_lmt_imm60_apad0_aligned(
                                dst,
                                self.hdr_w0_imm60,
                                self.imm_w0_apad0,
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
                    }
                    if self.sh.work_mode == WorkMode::Closed {
                        self.staged_reply[idx] = ReplyMeta { seq, tag, flow_id: fid };
                    }
                }
                LmtPath::Inplace => {
                    // User's literal BAR4 -> LMT (Normal-WB L1D) -> in-place LMT verify & restore!
                    let cur_lmt = (self.lmt_id as usize) + (self.bank_off as usize) + idx;
                    let dst = (self.lmt_base + (cur_lmt << 7)) as *mut u8;
                    unsafe {
                        store_lmt_imm60_apad0_neon(
                            dst,
                            self.hdr_w0_imm60,
                            self.imm_w0_apad0,
                            qs[0],
                            qs[1],
                            qs[2],
                            qs[3],
                        );
                    }
                    // Read back from the coherent Normal-WB LMT line in L1D (volatile forces real L1D read!)
                    let line_u64 = dst as *mut u64;
                    let w1 = unsafe { ptr::read_volatile(line_u64.add(4)) };
                    let w3 = unsafe { ptr::read_volatile(line_u64.add(6)) };
                    let w5 = unsafe { ptr::read_volatile(line_u64.add(8)) };
                    let w6 = unsafe { ptr::read_volatile(line_u64.add(9)) };
                    let w7 = unsafe { ptr::read_volatile(line_u64.add(10)) };
                    let d1 = (w1 ^ exp_phase) & SIGN_BIT;
                    let d3 = (w3 ^ exp_phase) & SIGN_BIT;
                    let d5 = (w5 ^ exp_phase) & SIGN_BIT;
                    let d7 = (w7 ^ exp_phase) & SIGN_BIT;
                    let any = d1 | d3 | d5 | d7;
                    if any != 0 {
                        return if (d1 & d3 & d5 & d7) != 0 {
                            SlotStatus::Empty
                        } else {
                            SlotStatus::PartialTear
                        };
                    }
                    // Patch the 3 stolen original bits IN-PLACE inside the LMT line!
                    let r1 = (w1 & !SIGN_BIT) | ((w7 << 3) & SIGN_BIT);
                    let r3 = (w3 & !SIGN_BIT) | ((w7 << 2) & SIGN_BIT);
                    let r5 = (w5 & !SIGN_BIT) | ((w7 << 1) & SIGN_BIT);
                    let r7 = w7 & 0x0000_0000_FFFF_FFFF;
                    unsafe {
                        ptr::write_volatile(line_u64.add(4), r1);
                        ptr::write_volatile(line_u64.add(6), r3);
                        ptr::write_volatile(line_u64.add(8), r5);
                        ptr::write_volatile(line_u64.add(10), r7);
                    }
                    let tag = (r5 >> 16) | ((w6 & 0xFFFF) << 48);
                    let seq = (w6 >> 16) | ((r7 & 0xFFFF) << 48);
                    let fid = ((r7 >> 16) & 0xFFFF) as u16;
                    if seq != expected_seq {
                        self.local_ooo += 1;
                    }
                    if tag != payload_tag(seq, fid, 64) {
                        self.local_corrupt += 1;
                    }
                    if self.sh.work_mode == WorkMode::Closed {
                        self.staged_reply[idx] = ReplyMeta { seq, tag, flow_id: fid };
                    }
                }
                LmtPath::FfiBaseline => {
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
                        return if (d1 & d3 & d5 & d7) != 0 {
                            SlotStatus::Empty
                        } else {
                            SlotStatus::PartialTear
                        };
                    }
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
                    if self.sh.tx_mode == TxMode::LmtImm {
                        unsafe {
                            ffi::dpdk_sys_cn10k_lmt_write_imm60_apad6(
                                &self.txq_info,
                                self.lmt_id,
                                idx as u16,
                                self.sh.hdr48_apad6.as_ptr(),
                                tag,
                                seq,
                                fid,
                            );
                        }
                    }
                    if self.sh.work_mode == WorkMode::Closed {
                        self.staged_reply[idx] = ReplyMeta { seq, tag, flow_id: fid };
                    }
                }
            }
            if from_u4 {
                self.local_u4_pkts += 1;
            } else {
                self.local_u1_pkts += 1;
            }
            self.n = idx + 1;
            SlotStatus::Ready
        }

        #[inline(always)]
        fn flush_batch(&mut self) {
            let n = self.n;
            if n == 0 {
                return;
            }
            self.local_taken += n as u64;
            if self.sh.tx_mode == TxMode::LmtImm && self.ensure_fc(n) {
                match self.sh.lmt_path {
                    LmtPath::FfiBaseline => unsafe {
                        ffi::dpdk_sys_cn10k_lmt_flush_uniform(
                            &self.txq_info,
                            self.lmt_id,
                            n as u16,
                            5,
                        );
                    },
                    LmtPath::Reg | LmtPath::Inplace => {
                        if self.sh.dyn_max <= 16 {
                            if self.prev_bank_inflight {
                                unsafe { dsb_st_inline() };
                            }
                            unsafe {
                                flush_lmt_bank16_nodsb(self.io_addr, self.lmt_id + self.bank_off, n);
                            }
                            self.prev_bank_inflight = true;
                            self.bank_off ^= 16;
                        } else {
                            unsafe { flush_lmt_uniform_dw5(self.io_addr, self.lmt_id, n) };
                        }
                    }
                }
                self.local_eth_pkts += n as u64;
                self.local_steorl += 1;
            }
            let bidx = n.min(32);
            self.local_hist[bidx] += 1;
            self.sh.stats[self.wid].batch_hist[bidx].store(self.local_hist[bidx], Ordering::Relaxed);

            if !self.out_base.is_null() {
                match self.sh.work_mode {
                    WorkMode::Closed => {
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
                    }
                    WorkMode::Oneway => {
                        self.credit_acc += n as u64;
                        self.credit_total += n as u64;
                        if self.credit_acc >= self.sh.credit_step {
                            self.flush_credit();
                        }
                    }
                }
            }
            self.publish_stats();
            self.n = 0;
        }

        #[inline(always)]
        fn flush_credit(&mut self) {
            if self.sh.work_mode == WorkMode::Oneway
                && self.credit_acc > 0
                && !self.out_base.is_null()
            {
                let c = CreditCell {
                    val: self.credit_total,
                    aux: self.wid as u64,
                    pad: [0; 5],
                    tail_val: self.credit_total,
                };
                let words: [u64; 8] = unsafe { std::mem::transmute(c) };
                let dst = unsafe { self.out_base.add(CREDIT_LINE_OFFSET + self.wid * 128) };
                unsafe { store64_gathered(dst, &words) };
                self.credit_acc = 0;
            }
        }
    }

    #[inline(always)]
    unsafe fn poll_one_slot(
        sh: &SharedState,
        emit: &mut CoreEmitter<'_>,
        ring_base: *const u8,
        expected_seq: u64,
        do_prfm: bool,
        prfm_keep: bool,
    ) -> SlotStatus {
        let idx = ((expected_seq - 1) as usize) & RING_MASK;
        let p = unsafe { ring_base.add(idx * CELL_STRIDE) };
        let exp_phase = phase_bit_for_seq(expected_seq);
        if sh.bar4_mode == Bar4Mode::Wb {
            // Normal-WB requires `ldar` (Acquire) guard on w1 (offset +8) so Neoverse N2
            // cannot speculatively read stale q1/q2 from L1D ahead of a PCIe snoop invalidation.
            let w1_guard = unsafe { (&*(p.add(8) as *const AtomicU64)).load(Ordering::Acquire) };
            if ((w1_guard ^ exp_phase) & SIGN_BIT) != 0 {
                return SlotStatus::Empty;
            }
        }
        let qs = unsafe { load_64b_ldpq_regs(p) };
        let st = emit.process_slot_regs(qs, exp_phase, expected_seq, false);
        if st == SlotStatus::Ready {
            if do_prfm {
                let p_ahead = unsafe {
                    ring_base.add((((expected_seq + 3) as usize) & RING_MASK) * CELL_STRIDE)
                };
                if prfm_keep {
                    unsafe { prfm_pldl1keep(p_ahead) };
                } else {
                    unsafe { prfm_pldl1strm(p_ahead) };
                }
            }
            if sh.bar4_mode == Bar4Mode::Wb && sh.wb_civac {
                unsafe { dc_civac(p) };
            }
        }
        st
    }

    #[inline(always)]
    unsafe fn load_8b_w7(at: *const u8) -> u64 {
        let v: u64;
        unsafe {
            asm!(
                "ldr {v}, [{p}, #56]",
                p = in(reg) at,
                v = out(reg) v,
                options(nostack, preserves_flags),
            );
        }
        v
    }

    #[inline(always)]
    unsafe fn load_4x8b_w7(p0: *const u8, p1: *const u8, p2: *const u8, p3: *const u8) -> [u64; 4] {
        let (v0, v1, v2, v3): (u64, u64, u64, u64);
        unsafe {
            asm!(
                "ldr {v0}, [{p0}, #56]",
                "ldr {v1}, [{p1}, #56]",
                "ldr {v2}, [{p2}, #56]",
                "ldr {v3}, [{p3}, #56]",
                p0 = in(reg) p0,
                p1 = in(reg) p1,
                p2 = in(reg) p2,
                p3 = in(reg) p3,
                v0 = out(reg) v0,
                v1 = out(reg) v1,
                v2 = out(reg) v2,
                v3 = out(reg) v3,
                options(nostack, preserves_flags),
            );
        }
        [v0, v1, v2, v3]
    }

    #[inline(always)]
    unsafe fn load_8x8b_w7(
        p0: *const u8,
        p1: *const u8,
        p2: *const u8,
        p3: *const u8,
        p4: *const u8,
        p5: *const u8,
        p6: *const u8,
        p7: *const u8,
    ) -> [u64; 8] {
        let (v0, v1, v2, v3, v4, v5, v6, v7): (u64, u64, u64, u64, u64, u64, u64, u64);
        unsafe {
            asm!(
                "ldr {v0}, [{p0}, #56]",
                "ldr {v1}, [{p1}, #56]",
                "ldr {v2}, [{p2}, #56]",
                "ldr {v3}, [{p3}, #56]",
                "ldr {v4}, [{p4}, #56]",
                "ldr {v5}, [{p5}, #56]",
                "ldr {v6}, [{p6}, #56]",
                "ldr {v7}, [{p7}, #56]",
                p0 = in(reg) p0,
                p1 = in(reg) p1,
                p2 = in(reg) p2,
                p3 = in(reg) p3,
                p4 = in(reg) p4,
                p5 = in(reg) p5,
                p6 = in(reg) p6,
                p7 = in(reg) p7,
                v0 = out(reg) v0,
                v1 = out(reg) v1,
                v2 = out(reg) v2,
                v3 = out(reg) v3,
                v4 = out(reg) v4,
                v5 = out(reg) v5,
                v6 = out(reg) v6,
                v7 = out(reg) v7,
                options(nostack, preserves_flags),
            );
        }
        [v0, v1, v2, v3, v4, v5, v6, v7]
    }

    #[inline(always)]
    fn do_empty_backoff(mode: EmptyBackoff) {
        match mode {
            EmptyBackoff::None => {}
            EmptyBackoff::Yield => unsafe {
                asm!("yield", options(nomem, nostack, preserves_flags));
            },
            EmptyBackoff::Isb1 => unsafe {
                asm!("isb", options(nomem, nostack, preserves_flags));
            },
            EmptyBackoff::Isb4 => unsafe {
                asm!(
                    "isb", "isb", "isb", "isb",
                    options(nomem, nostack, preserves_flags),
                );
            },
            EmptyBackoff::Isb16 => unsafe {
                asm!(
                    "isb", "isb", "isb", "isb",
                    "isb", "isb", "isb", "isb",
                    "isb", "isb", "isb", "isb",
                    "isb", "isb", "isb", "isb",
                    options(nomem, nostack, preserves_flags),
                );
            },
        }
    }

    #[inline(always)]
    fn verify_8b_w7(sh: &SharedState, wid: usize, emit: &mut CoreEmitter<'_>, w7: u64, exp_seq: u64) -> bool {
        let exp_phase = phase_bit_for_seq(exp_seq);
        if ((w7 ^ exp_phase) & SIGN_BIT) != 0 {
            return false;
        }
        let fid = ((w7 >> 16) & 0xFFFF) as usize;
        let ok_fid = match sh.topo {
            Topo::Sf1c => fid == 0,
            Topo::Mf4c => (fid & 3) == wid,
        };
        if (w7 & 0xFFFF) != (exp_seq >> 48) || !ok_fid {
            emit.local_corrupt += 1;
        }
        if sh.work_mode == WorkMode::Closed {
            let fid16 = fid as u16;
            emit.staged_reply[emit.n] = ReplyMeta {
                seq: exp_seq,
                tag: payload_tag(exp_seq, fid16, 64),
                flow_id: fid16,
            };
        }
        emit.n += 1;
        true
    }

    fn run_worker_read_8b(
        sh: &SharedState,
        wid: usize,
        ring_base: *const u8,
        max_k: usize,
        emit: &mut CoreEmitter<'_>,
    ) {
        let mut expected_seq = 1u64;
        let mut empty_sync_cnt = 0u32;
        while sh.active.load(Ordering::Relaxed) {
            while emit.n < max_k {
                let rem = max_k - emit.n;
                match sh.poll_mode {
                    PollMode::U8 if rem >= 8 && sh.bar4_mode == Bar4Mode::Nc => {
                        let p0 = unsafe { ring_base.add((((expected_seq - 1) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p1 = unsafe { ring_base.add(((expected_seq as usize) & RING_MASK) * CELL_STRIDE) };
                        let p2 = unsafe { ring_base.add((((expected_seq + 1) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p3 = unsafe { ring_base.add((((expected_seq + 2) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p4 = unsafe { ring_base.add((((expected_seq + 3) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p5 = unsafe { ring_base.add((((expected_seq + 4) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p6 = unsafe { ring_base.add((((expected_seq + 5) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p7 = unsafe { ring_base.add((((expected_seq + 6) as usize) & RING_MASK) * CELL_STRIDE) };
                        let vs = unsafe { load_8x8b_w7(p0, p1, p2, p3, p4, p5, p6, p7) };
                        let mut broke = false;
                        for v in vs {
                            if verify_8b_w7(sh, wid, emit, v, expected_seq) {
                                expected_seq += 1;
                            } else {
                                emit.local_empty += 1;
                                broke = true;
                                break;
                            }
                        }
                        if broke {
                            break;
                        }
                    }
                    PollMode::U4 | PollMode::AdaptU4 if rem >= 4 && sh.bar4_mode == Bar4Mode::Nc => {
                        let p0 = unsafe { ring_base.add((((expected_seq - 1) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p1 = unsafe { ring_base.add(((expected_seq as usize) & RING_MASK) * CELL_STRIDE) };
                        let p2 = unsafe { ring_base.add((((expected_seq + 1) as usize) & RING_MASK) * CELL_STRIDE) };
                        let p3 = unsafe { ring_base.add((((expected_seq + 2) as usize) & RING_MASK) * CELL_STRIDE) };
                        let vs = unsafe { load_4x8b_w7(p0, p1, p2, p3) };
                        let mut broke = false;
                        for v in vs {
                            if verify_8b_w7(sh, wid, emit, v, expected_seq) {
                                expected_seq += 1;
                            } else {
                                emit.local_empty += 1;
                                broke = true;
                                break;
                            }
                        }
                        if broke {
                            break;
                        }
                    }
                    _ => {
                        let idx = ((expected_seq - 1) as usize) & RING_MASK;
                        let p = unsafe { ring_base.add(idx * CELL_STRIDE) };
                        let w7 = if sh.bar4_mode == Bar4Mode::Wb {
                            unsafe { (&*(p.add(56) as *const AtomicU64)).load(Ordering::Acquire) }
                        } else {
                            unsafe { load_8b_w7(p) }
                        };
                        if verify_8b_w7(sh, wid, emit, w7, expected_seq) {
                            expected_seq += 1;
                        } else {
                            emit.local_empty += 1;
                            break;
                        }
                    }
                }
            }
            if emit.n > 0 {
                emit.flush_batch();
                empty_sync_cnt = 0;
            } else {
                empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                if empty_sync_cnt == 4096 {
                    emit.flush_credit();
                }
                if (empty_sync_cnt & 63) == 0 {
                    emit.publish_stats();
                }
                do_empty_backoff(sh.empty_backoff);
            }
        }
    }

    fn run_worker(arg: &WorkerArg) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let ring_base = unsafe { sh.bar4_poll_ptr.add(wid * RING_BYTES) };
        let max_k = sh.dyn_max.clamp(1, 32);
        let mut emit = CoreEmitter::new(sh, wid, arg.lcore_id);
        if sh.read_8b {
            run_worker_read_8b(sh, wid, ring_base, max_k, &mut emit);
            emit.flush_batch();
            emit.flush_credit();
            emit.publish_stats();
            return;
        }
        let mut expected_seq = 1u64;
        let mut empty_sync_cnt = 0u32;

        match sh.poll_mode {
            PollMode::U1 | PollMode::U1Prfm | PollMode::U1PrfmKeep | PollMode::U8 => {
                let do_prfm = matches!(sh.poll_mode, PollMode::U1Prfm | PollMode::U1PrfmKeep);
                let prfm_keep = sh.poll_mode == PollMode::U1PrfmKeep;
                let mut hit_streak = 0u32;
                while sh.active.load(Ordering::Relaxed) {
                    while emit.n < max_k {
                        let prfm_now = do_prfm && hit_streak >= 1;
                        match unsafe {
                            poll_one_slot(sh, &mut emit, ring_base, expected_seq, prfm_now, prfm_keep)
                        } {
                            SlotStatus::Ready => {
                                expected_seq += 1;
                                hit_streak = hit_streak.saturating_add(1);
                            }
                            SlotStatus::Empty => {
                                emit.local_empty += 1;
                                hit_streak = 0;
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
                        empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                        if empty_sync_cnt == 4096 {
                            emit.flush_credit();
                        }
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
                        if rem >= 4 && sh.bar4_mode == Bar4Mode::Nc {
                            let p0 = unsafe { ring_base.add((((expected_seq - 1) as usize) & RING_MASK) * CELL_STRIDE) };
                            let p1 = unsafe { ring_base.add(((expected_seq as usize) & RING_MASK) * CELL_STRIDE) };
                            let p2 = unsafe { ring_base.add((((expected_seq + 1) as usize) & RING_MASK) * CELL_STRIDE) };
                            let p3 = unsafe { ring_base.add((((expected_seq + 2) as usize) & RING_MASK) * CELL_STRIDE) };
                            let batch4 = unsafe { load_4x64b_ldpq_regs(p0, p1, p2, p3) };
                            let mut broke = false;
                            for j in 0..4 {
                                let exp_phase = phase_bit_for_seq(expected_seq);
                                match emit.process_slot_regs(batch4[j], exp_phase, expected_seq, true) {
                                    SlotStatus::Ready => {
                                        expected_seq += 1;
                                    }
                                    SlotStatus::Empty => {
                                        emit.local_empty += 1;
                                        broke = true;
                                        break;
                                    }
                                    SlotStatus::PartialTear => {
                                        emit.local_partial += 1;
                                        broke = true;
                                        break;
                                    }
                                }
                            }
                            if broke {
                                break;
                            }
                        } else {
                            match unsafe { poll_one_slot(sh, &mut emit, ring_base, expected_seq, false, false) } {
                                SlotStatus::Ready => {
                                    expected_seq += 1;
                                }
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
                        empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                        if empty_sync_cnt == 4096 {
                            emit.flush_credit();
                        }
                        if (empty_sync_cnt & 63) == 0 {
                            emit.publish_stats();
                        }
                    }
                }
            }
            PollMode::AdaptU4 => {
                // Zero-compromise two-state adaptive pipeline:
                //   State 0 (Idle / W=1 Fast-Fire): `u1`, immediate `STEORL(k=1)` with ZERO lookahead read!
                //   State 1 (Loaded / Burst): `u4_ldpq` software load-pipelining (`MLP=4`) + dynamic `1..K`,
                //                             dropping back to State 0 on the very first miss (frontier reached).
                let mut in_burst = false;
                let mut consec_hits: u32 = 0;
                while sh.active.load(Ordering::Relaxed) {
                    if !in_burst {
                        match unsafe { poll_one_slot(sh, &mut emit, ring_base, expected_seq, false, false) } {
                            SlotStatus::Ready => {
                                expected_seq += 1;
                                emit.flush_batch(); // immediate k=1 STEORL: ZERO lookahead tax!
                                empty_sync_cnt = 0;
                                consec_hits += 1;
                                if consec_hits >= 4 && max_k > 1 {
                                    in_burst = true;
                                }
                            }
                            SlotStatus::Empty => {
                                emit.local_empty += 1;
                                consec_hits = 0;
                                empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                                if empty_sync_cnt == 4096 {
                                    emit.flush_credit();
                                }
                                if (empty_sync_cnt & 63) == 0 {
                                    emit.publish_stats();
                                }
                            }
                            SlotStatus::PartialTear => {
                                emit.local_partial += 1;
                            }
                        }
                    } else {
                        let mut hit_miss = false;
                        while emit.n < max_k {
                            let rem = max_k - emit.n;
                            if rem >= 4 && sh.bar4_mode == Bar4Mode::Nc {
                                let p0 = unsafe { ring_base.add((((expected_seq - 1) as usize) & RING_MASK) * CELL_STRIDE) };
                                let p1 = unsafe { ring_base.add(((expected_seq as usize) & RING_MASK) * CELL_STRIDE) };
                                let p2 = unsafe { ring_base.add((((expected_seq + 1) as usize) & RING_MASK) * CELL_STRIDE) };
                                let p3 = unsafe { ring_base.add((((expected_seq + 2) as usize) & RING_MASK) * CELL_STRIDE) };
                                let batch4 = unsafe { load_4x64b_ldpq_regs(p0, p1, p2, p3) };
                                for j in 0..4 {
                                    let exp_phase = phase_bit_for_seq(expected_seq);
                                    match emit.process_slot_regs(batch4[j], exp_phase, expected_seq, true) {
                                        SlotStatus::Ready => {
                                            expected_seq += 1;
                                        }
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
                                if hit_miss {
                                    break;
                                }
                            } else {
                                // Tail < 4 or WB burst mode
                                let do_prfm = sh.bar4_mode == Bar4Mode::Wb;
                                match unsafe { poll_one_slot(sh, &mut emit, ring_base, expected_seq, do_prfm, false) } {
                                    SlotStatus::Ready => {
                                        expected_seq += 1;
                                    }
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
                            empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                            if empty_sync_cnt == 4096 {
                                emit.flush_credit();
                            }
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
        emit.flush_credit();
        emit.publish_stats();
    }

    extern "C" fn worker_main(arg: *mut c_void) -> i32 {
        let wa = unsafe { &*(arg as *const WorkerArg) };
        let sh = &wa.shared;
        let mut last_gen = 0u64;
        while !sh.stop.load(Ordering::Acquire) {
            let g = sh.run_gen.load(Ordering::Acquire);
            if g != last_gen && sh.active.load(Ordering::Acquire) {
                last_gen = g;
                run_worker(wa);
            } else {
                thread::sleep(Duration::from_micros(100));
            }
        }
        0
    }

    fn hist_summary_json(h0: &[u64; 33], h1: &[u64; 33]) -> String {
        let mut total_calls = 0u64;
        let mut total_pkts = 0u64;
        let mut d = [0u64; 33];
        for k in 1..=32 {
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
        for k in 1..=32 {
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
            println!("mrv272_card --restore: {r:?}");
            unsafe { ffi::rte_eal_cleanup() };
            return Ok(());
        }
        if args.lmt_path == LmtPath::Inplace && args.tx_mode == TxMode::None {
            return Err("--lmt-path inplace requires --tx-mode lmt-imm".into());
        }

        let nb_workers = match args.topo {
            Topo::Sf1c => 1usize,
            Topo::Mf4c => 4usize,
        };
        let lcores = worker_lcores(nb_workers)?;
        let cpus: Vec<usize> = lcores.iter().map(|&c| c as usize).collect();

        // 1. Reserve 4 MiB BAR4 slot-15 backing memzone (physically contiguous, 4 MiB aligned)
        let bar4_name = CString::new("mrv272_bar4_slot15")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(bar4_name.as_ptr(), SLOT_BYTES, 0, SLOT_BYTES as u32)
        };
        if bar4_mz.is_null() {
            return Err(format!("bar4 memzone reserve failed: {}", dpdk_err()).into());
        }
        let bar4_wb_va = unsafe { ffi::dpdk_sys_memzone_addr(bar4_mz) as *mut u8 };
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

        let mut _nc_guard: Option<Bar4NcMapping> = None;
        let bar4_poll_ptr = match args.bar4_mode {
            Bar4Mode::Nc => {
                let m = Bar4NcMapping::open_and_map(&args.bar4_dev, bar4_wb_va, bar4_pa)?;
                let p = m.as_ptr();
                _nc_guard = Some(m);
                p
            }
            Bar4Mode::Wb => bar4_wb_va,
        };
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;

        // 2. Initialize eth0 (`0002:02:00.0`) when `tx_mode == lmt-imm`
        let dst_mac = match &args.dst_mac {
            Some(s) => parse_mac(s).map_err(|e| -> Box<dyn Error> { e.into() })?,
            None => UNMATCHED_DST_MAC,
        };
        let hdr48_apad6 = build_hdr48_apad6(dst_mac);

        let mut eth_port = 0u16;
        let mut txq_infos = Vec::new();
        let mut pools = Vec::new();
        let uses_eth0 = args.tx_mode == TxMode::LmtImm;

        if uses_eth0 {
            let dev_c = CString::new(args.eth_dev.as_str())?;
            if unsafe { ffi::rte_eth_dev_get_port_by_name(dev_c.as_ptr(), &mut eth_port) } != 0 {
                return Err(format!("eth0 {} not found: {}", args.eth_dev, dpdk_err()).into());
            }
            let socket_id = unsafe { ffi::rte_eth_dev_socket_id(eth_port) };
            let nb_tx_q = nb_workers as u16;
            // `NIX_SEND_IMM_S` (96 B SQE, dw_m1=5) requires `NIX_MAXSQESZ_W16` via `MULTI_SEGS`
            let tx_offloads = unsafe { ffi::dpdk_sys_tx_offload_multi_segs() };
            let rc = unsafe {
                ffi::dpdk_sys_eth_dev_configure_ex(eth_port, 1, nb_tx_q, 1500, 0, 0, tx_offloads)
            };
            if rc != 0 {
                return Err(format!("eth0 configure failed: rc={rc} {}", dpdk_err()).into());
            }
            let pname = CString::new("m272c_rx_mp")?;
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
                eprintln!("mrv272_card: rte_eth_set_queue_rate_limit(q=0, 100000) -> {rc}");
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

        let shared = Arc::new(SharedState {
            topo: args.topo,
            bar4_mode: args.bar4_mode,
            poll_mode: args.poll_mode,
            lmt_path: args.lmt_path,
            tx_mode: args.tx_mode,
            work_mode: args.work_mode,
            dyn_max: args.dyn_max,
            wb_civac: args.wb_civac,
            read_8b: args.read_8b,
            empty_backoff: args.empty_backoff,
            credit_step: args.credit_step,
            bar4_poll_ptr,
            hdr48_apad6,
            txq_infos,
            active: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            run_gen: AtomicU64::new(0),
            out_ptrs: std::array::from_fn(|_| AtomicU64::new(0)),
            stats: (0..nb_workers).map(|_| WorkerStats::new()).collect(),
        });

        // 3. Claim PEM0 outbound WC windows (strictly 255..=248, host VF0 = pf 0 vf 1)
        let mut out_windows: Vec<OutboundWindow> = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            out_windows.push(OutboundWindow::claim(255 - w, 0, 1, true)?);
        }

        let sh_sig = shared.clone();
        ctrlc::set_handler(move || {
            sh_sig.active.store(false, Ordering::Release);
            sh_sig.stop.store(true, Ordering::Release);
        })?;

        // 4. Launch card worker threads via DPDK EAL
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
                "MRV272_CARD READY topo={} bar4={} poll={} lmt={} tx={} mode={} cores={} dyn_max={}",
                args.topo.as_str(),
                args.bar4_mode.as_str(),
                args.poll_mode.as_str(),
                args.lmt_path.as_str(),
                args.tx_mode.as_str(),
                match args.work_mode {
                    WorkMode::Oneway => "oneway",
                    WorkMode::Closed => "closed",
                },
                nb_workers,
                args.dyn_max,
            );
            let _ = std::io::stdout().flush();

            let mut snap_pmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
            let mut snap_taken0 = 0u64;
            let mut snap_eth0_sw = 0u64;
            let mut snap_steorl0 = 0u64;
            let mut snap_empty0 = 0u64;
            let mut snap_partial0 = 0u64;
            let mut snap_u4_0 = 0u64;
            let mut snap_u1_0 = 0u64;
            let mut snap_hist0 = [0u64; 33];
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
                        } else if cmd == "START" {
                            shared.active.store(false, Ordering::Release);
                            thread::sleep(Duration::from_millis(2));
                            unsafe {
                                ptr::write_bytes(bar4_wb_va, 0, SLOT_BYTES - 65536);
                                for off in (0..(SLOT_BYTES - 65536)).step_by(64) {
                                    dc_civac(bar4_wb_va.add(off));
                                }
                                asm!("dsb sy", options(nostack));
                            }
                            if let Some(m) = &_nc_guard {
                                let _ = m.clean_inval();
                            }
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
                            snap_u4_0 = shared.stats.iter().map(|s| s.u4_pkts.load(Ordering::Relaxed)).sum();
                            snap_u1_0 = shared.stats.iter().map(|s| s.u1_pkts.load(Ordering::Relaxed)).sum();
                            for k in 0..=32 {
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
                            let u4_1: u64 = shared.stats.iter().map(|s| s.u4_pkts.load(Ordering::Relaxed)).sum();
                            let u1_1: u64 = shared.stats.iter().map(|s| s.u1_pkts.load(Ordering::Relaxed)).sum();
                            let mut hist1 = [0u64; 33];
                            for k in 0..=32 {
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
                            let u4_win = u4_1.saturating_sub(snap_u4_0);
                            let u1_win = u1_1.saturating_sub(snap_u1_0);
                            let burst_pct = if u4_win + u1_win > 0 {
                                (u4_win as f64) * 100.0 / ((u4_win + u1_win) as f64)
                            } else {
                                0.0
                            };
                            let (pmu_json, _) = pmu.delta_json(&snap_pmu0, &snap_pmu1);
                            let bhist_json = hist_summary_json(&snap_hist0, &hist1);
                            let _ = writeln!(
                                stream,
                                "{{\"ok\":true,\"taken_win\":{taken_win},\"eth_sw_win\":{},\"eth_hw_pkts\":{d_hw_pkts},\"eth_hw_bytes\":{d_hw_bytes},\"eth_hw_err\":{d_hw_err},\"steorl_win\":{},\"empty_polls_win\":{empty_win},\"empty_polls_tot\":{empty1},\"partial_win\":{partial_win},\"partial_tot\":{partial1},\"corrupt\":{corrupt1},\"ooo\":{ooo1},\"u4_win\":{u4_win},\"u1_win\":{u1_win},\"burst_pct\":{burst_pct:.2},\"batch_hist\":{bhist_json},\"pmu\":{pmu_json}}}",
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

        // Clean shutdown: stop workers, detach outbound WC, drain eth0, restore BAR4 & PEM0!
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
        drop(_nc_guard);
        drop(_bar4_win);
        unsafe { ffi::rte_eal_cleanup() };
        Ok(())
    }
}
