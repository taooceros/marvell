//! MRV-288 CN106 card-side benchmark (aarch64, root):
//! Empirically tests ARM64 `SEVL + LDAXR + WFE` on CN106 `Normal-WB` BAR4 slot 15
//! across three single-variable experiments (MRV-82):
//!
//! 1. **Part 1 — Hardware Wakeup & `W = 1` RTT Proof**:
//!    Does Host `MOVDIR64B` to CN106 `Normal-WB` BAR4 clear EL0 `LDXR` and wake `WFE`
//!    with `wfe_watchdog_kicks_win == 0` and `wfe_sleeps_per_pkt ~ 1.0`?
//! 2. **Part 2 — Saturated Per-Slot `Normal-WB` Throughput & TAD Snoop Audit**:
//!    `wb + slot-ldr` (tight `ldar` spin, known `13.4 Mpps` TAD snoop wall on `mf4c W=512`)
//!    vs `wb + slot-ldxr-wfe` (`SEVL + LDAXR + WFE`) vs `nc + slot-ldr` (`MT_NORMAL_NC` `tail60`).
//! 3. **Part 3 — Zero-Speculative-Poll Batched `prod_idx` + `--wb-dc-ivac` + `split` Hybrid**:
//!    Card core NEVER touches any unwritten data slot — waits ONLY on a dedicated `ProdIdxCell`
//!    cacheline (`batch-ldr` or `batch-ldxr-wfe`), then drains `B` ready data lines, with
//!    single-variable `--wb-dc-ivac none|delayed|immediate` wraparound eviction and
//!    `--bar4-mode split` (`MT_NORMAL_NC` data rings + `Normal-WB` `prod_idx` page).
//!
//! Safety guarantees:
//! - Spare-core `WFE` safety watchdog (checks every 20 ms; issues `dsb ish; sev` after 50 ms stall)
//!   ensures `WFE` can NEVER hang CN106 despite `# CONFIG_ARM_ARCH_TIMER_EVTSTREAM is not set`.
//! - Refuses `LDXR` on `MT_NORMAL_NC` unless `--allow-unsafe-nc-ldxr` is explicitly passed
//!   (protects Neoverse-N2 from IMPLEMENTATION DEFINED CHI `ReadNoSnp Excl=1` External Abort/SError).
//! - MRV-26 BAR4 slot-15 lease + automatic restore on exit; `pem_wc.ko` regions `248..=255`;
//!   `fc_mem`-gated credit return; 100.0% non-multiplexed 8-TAD + 6-Core PMU.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv288_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::arch::asm;
    use std::error::Error;
    use std::ffi::{CStr, CString};
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::raw::{c_char, c_void};
    use std::os::unix::fs::FileExt;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::{Parser, ValueEnum};
    use dpdk_sys as ffi;
    use mrv288::{
        CELL_STRIDE, CREDIT_LINE_OFFSET, CreditCell, HOST_MZ_BYTES, L2_LEN, MAX_CARD_CORES,
        PROD_IDX_OFFSET, PROD_IDX_STRIDE, REPLY_RING_SLOTS, REPLY_SLOT_STRIDE, RING_BYTES_PER_CORE,
        RING_MASK, RING_SLOTS, ReplyCell, SLOT_BYTES, Tail60Status, check_tail60_w7,
        fc_safe_credit, phase_bit_64, vec4_steor_args,
    };
    use testbed::bar4_nc::{Bar4NcMapping, Bar4SplitMapping};
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::pmu::{PerfCounter, PerfSample};

    const TX_DESC: u16 = 4096;
    const DC_CIVAC_LAG: u64 = 256;

    // Const-generic tags for zero-overhead monomorphization
    const WAIT_SLOT_LDR: u8 = 0;
    const WAIT_SLOT_LDXR_WFE: u8 = 1;
    const WAIT_BATCH_LDR: u8 = 2;
    const WAIT_BATCH_LDXR_WFE: u8 = 3;

    const IVAC_NONE: u8 = 0;
    const IVAC_IMMEDIATE: u8 = 1;
    const IVAC_DELAYED: u8 = 2;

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
    enum Bar4Mode {
        /// Full 4 MiB standard `Normal-WB (0xFF)` (DPDK memzone VA directly).
        Wb,
        /// Full 4 MiB standard Linux `MT_NORMAL_NC (0x44)` via `/dev/bar4_mair`.
        Nc,
        /// Dual-attribute split: `[0..2 MiB)` data rings = `MT_NORMAL_NC (0x44)`,
        /// `[2 MiB..4 MiB)` `prod_idx` notification lines = `Normal-WB (0xFF)`.
        Split,
    }

    impl Bar4Mode {
        fn as_str(self) -> &'static str {
            match self {
                Self::Wb => "wb",
                Self::Nc => "nc",
                Self::Split => "split",
            }
        }
        fn data_is_wb(self) -> bool {
            self == Self::Wb
        }
        fn prod_is_wb(self) -> bool {
            matches!(self, Self::Wb | Self::Split)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WaitMode {
        /// Per-slot `tail60` polling (`ldar` spin on WB; `adapt-u8` scalar `ldr` on NC).
        SlotLdr,
        /// Per-slot `tail60` `SEVL + LDAXR + WFE` wait on each slot's `w7` (`Normal-WB` only).
        SlotLdxrWfe,
        /// Zero-speculative-poll batched `prod_idx` waiting via tight `ldar`/`ldr` spin.
        BatchLdr,
        /// Zero-speculative-poll batched `prod_idx` waiting via `SEVL + LDAXR + WFE`.
        BatchLdxrWfe,
    }

    impl WaitMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::SlotLdr => "slot-ldr",
                Self::SlotLdxrWfe => "slot-ldxr-wfe",
                Self::BatchLdr => "batch-ldr",
                Self::BatchLdxrWfe => "batch-ldxr-wfe",
            }
        }
        fn uses_ldxr_wfe(self) -> bool {
            matches!(self, Self::SlotLdxrWfe | Self::BatchLdxrWfe)
        }
        fn uses_batch_prod(self) -> bool {
            matches!(self, Self::BatchLdr | Self::BatchLdxrWfe)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WbDcIvac {
        /// No `dc civac` on consumed `Normal-WB` data lines.
        None,
        /// Issue `dc civac` immediately after reading `w7` of each `Normal-WB` data line.
        Immediate,
        /// Issue `dc civac` 256 slots behind after `flush_batch` (lets `NIX0` hit TAD L3 hot,
        /// then evicts L1d/L2 cleanly before the next wraparound `MOVDIR64B`).
        Delayed,
    }

    impl WbDcIvac {
        fn as_str(self) -> &'static str {
            match self {
                Self::None => "none",
                Self::Immediate => "immediate",
                Self::Delayed => "delayed",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum TxMode {
        /// Zero-copy `NIX0` `vec4` `df=1` `len=60` over `eth0`.
        Vec4,
        /// Pure BAR4 poll/wait + credit/reply floor (no `eth0` TX).
        None,
    }

    impl TxMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::Vec4 => "vec4",
                Self::None => "none",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WorkMode {
        Oneway,
        Closed,
    }

    impl WorkMode {
        fn as_str(self) -> &'static str {
            match self {
                Self::Oneway => "oneway",
                Self::Closed => "closed",
            }
        }
    }

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Topo::Sf1c)]
        topo: Topo,
        #[arg(long, value_enum, default_value_t = Bar4Mode::Wb)]
        bar4_mode: Bar4Mode,
        #[arg(long, value_enum, default_value_t = WaitMode::SlotLdr)]
        wait_mode: WaitMode,
        #[arg(long, value_enum, default_value_t = WbDcIvac::None)]
        wb_dc_ivac: WbDcIvac,
        #[arg(long, value_enum, default_value_t = TxMode::Vec4)]
        tx_mode: TxMode,
        #[arg(long, value_enum, default_value_t = WorkMode::Oneway)]
        work_mode: WorkMode,
        /// Max `vec4` batch size per `STEORL` (`1..=64`).
        #[arg(long, default_value_t = 64)]
        dyn_max: usize,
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
        /// Off-datapath spare CN106 CPU for the `WFE` safety watchdog thread.
        #[arg(long, default_value_t = 20)]
        watchdog_cpu: usize,
        /// Explicitly allow `LDXR + WFE` on `MT_NORMAL_NC` (DANGEROUS: IMPLEMENTATION DEFINED
        /// on Neoverse-N2 CHI; refused by default to guarantee zero External Abort / SError!).
        #[arg(long, default_value_t = false)]
        allow_unsafe_nc_ldxr: bool,
        #[arg(long)]
        restore: bool,
    }

    enum Bar4Guard {
        Wb,
        Nc(Bar4NcMapping),
        Split(Bar4SplitMapping),
    }

    impl Bar4Guard {
        fn clean_inval(&self) {
            match self {
                Self::Wb => {}
                Self::Nc(m) => {
                    let _ = m.clean_inval();
                }
                Self::Split(m) => {
                    let _ = m.clean_inval();
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // ARM64 Scalar / WFE+LDAXR / Barrier / DC CIVAC / LMT Primitives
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
    unsafe fn load_1x_w7_ldar(p: *const u8) -> u64 {
        let w7: u64;
        let ptr = unsafe { p.add(56) };
        unsafe {
            asm!(
                "ldar {w7}, [{p}]",
                p = in(reg) ptr,
                w7 = out(reg) w7,
                options(nostack, preserves_flags),
            );
        }
        w7
    }

    #[inline(always)]
    unsafe fn load_u64_ldar(ptr: *const u64) -> u64 {
        let v: u64;
        unsafe {
            asm!(
                "ldar {v}, [{p}]",
                p = in(reg) ptr,
                v = out(reg) v,
                options(nostack, preserves_flags),
            );
        }
        v
    }

    #[inline(always)]
    unsafe fn dmb_ishld() {
        unsafe {
            asm!("dmb ishld", options(nostack, preserves_flags));
        }
    }

    #[inline(always)]
    unsafe fn send_sev() {
        unsafe {
            asm!("dsb ish", "sev", options(nostack, preserves_flags));
        }
    }

    /// Wait on a `Normal-WB` `tail60` `w7` (`+56`) word using `SEVL + LDAXR + WFE`.
    /// Returns `(w7, wfe_sleeps)` where `wfe_sleeps` counts actual `wfe` sleeps
    /// (excluding the initial `sevl`-consumed pass).
    ///
    /// Zero memory accesses occur between `ldaxr` and the conditional branch back to `wfe`
    /// so Neoverse-N2's local exclusive monitor stays intact across the wait loop.
    #[inline(always)]
    unsafe fn wait_slot_w7_ldxr_wfe(
        w7_ptr: *const u64,
        exp_phase: u64,
        active_ptr: *const u8,
    ) -> (u64, u64) {
        let mut val: u64 = 0;
        let mut iters: u64 = 0;
        let _tmp: u64;
        let _act: u32;
        unsafe {
            asm!(
                "sevl",
                "1:",
                "wfe",
                "ldrb {act:w}, [{active}]",
                "cbz {act:w}, 2f",
                "ldaxr {val}, [{ptr}]",
                "add {iters}, {iters}, #1",
                "eor {tmp}, {val}, {phase}",
                "tbnz {tmp}, #63, 1b",
                "2:",
                ptr = in(reg) w7_ptr,
                phase = in(reg) exp_phase,
                active = in(reg) active_ptr,
                val = inout(reg) val,
                iters = inout(reg) iters,
                tmp = out(reg) _tmp,
                act = out(reg) _act,
                options(nostack, preserves_flags),
            );
        }
        (val, iters.saturating_sub(1))
    }

    /// Wait on a `Normal-WB` `ProdIdxCell.prod_seq` (`+0`) word until `prod_seq >= need_seq`
    /// using `SEVL + LDAXR + WFE`.
    /// Returns `(prod_seq, wfe_sleeps)`.
    #[inline(always)]
    unsafe fn wait_prod_idx_ldxr_wfe(
        prod_ptr: *const u64,
        need_seq: u64,
        active_ptr: *const u8,
    ) -> (u64, u64) {
        let mut val: u64 = 0;
        let mut iters: u64 = 0;
        let _act: u32;
        unsafe {
            asm!(
                "sevl",
                "1:",
                "wfe",
                "ldrb {act:w}, [{active}]",
                "cbz {act:w}, 2f",
                "ldaxr {val}, [{ptr}]",
                "add {iters}, {iters}, #1",
                "cmp {val}, {need}",
                "b.lo 1b",
                "2:",
                ptr = in(reg) prod_ptr,
                need = in(reg) need_seq,
                active = in(reg) active_ptr,
                val = inout(reg) val,
                iters = inout(reg) iters,
                act = out(reg) _act,
                options(nostack),
            );
        }
        (val, iters.saturating_sub(1))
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

    // -------------------------------------------------------------------------
    // PMU & System Helpers (100.0% non-multiplexed 8-TAD + 6-Core PMU)
    // -------------------------------------------------------------------------

    fn try_pin_cpu(cpu: usize) {
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
        }
    }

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
        ("tad_rsp_msh_out_retry_mn", 0x11),
        ("tad_req_msh_out_dss_rd", 0x0c),
        ("tad_req_msh_out_dss_wr", 0x0d),
        ("tad_snp_msh_out_any", 0x14),
        ("tad_snp_msh_out_exlmn", 0x16),
        ("tad_hit_any", 0x1f),
        ("tad_req_occ", 0x24),
    ];

    const CORE_EVENTS: &[(&str, u64)] = &[
        ("cpu_cycles", 0x0011),
        ("inst_retired", 0x0008),
        ("l1d_cache_refill", 0x0003),
        ("l2d_cache_refill", 0x0017),
        ("l2d_cache_inval", 0x0058),
        ("mem_access", 0x0013),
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
            let mut sum_l2r = 0u64;
            let mut sum_l2i = 0u64;
            let mut sum_mem = 0u64;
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
                        "l2d_cache_refill" => sum_l2r += d.value,
                        "l2d_cache_inval" => sum_l2i += d.value,
                        "mem_access" => sum_mem += d.value,
                        _ => {}
                    }
                }
            }
            let ncores = self.cores.len().max(1) as f64;
            let avg_ghz = (sum_cyc as f64 / ncores / dt) / 1e9;
            let json = format!(
                "{{\"dt_s\":{dt:.6},\"min_running_pct\":{min_pct:.3},\"avg_ghz\":{avg_ghz:.3},\"cpu_cycles\":{sum_cyc},\"inst_retired\":{sum_ins},\"l1d_refill\":{sum_l1r},\"l2d_refill\":{sum_l2r},\"l2d_inval\":{sum_l2i},\"mem_access\":{sum_mem},{}}}",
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
            return Err(format!(
                "need {want} worker lcores, only {} available",
                lcores.len()
            )
            .into());
        }
        Ok(lcores)
    }

    #[repr(align(128))]
    struct WorkerStats {
        in_run: AtomicBool,
        in_wfe: AtomicBool,
        taken: AtomicU64,
        empty_polls: AtomicU64,
        corrupt: AtomicU64,
        partial: AtomicU64,
        ooo: AtomicU64,
        eth_pkts: AtomicU64,
        steorl_calls: AtomicU64,
        fc_gate_stalls: AtomicU64,
        wfe_entries: AtomicU64,
        wfe_sleeps: AtomicU64,
        dc_civac_ops: AtomicU64,
        batch_hist: [AtomicU64; 65],
    }

    impl WorkerStats {
        fn new() -> Self {
            Self {
                in_run: AtomicBool::new(false),
                in_wfe: AtomicBool::new(false),
                taken: AtomicU64::new(0),
                empty_polls: AtomicU64::new(0),
                corrupt: AtomicU64::new(0),
                partial: AtomicU64::new(0),
                ooo: AtomicU64::new(0),
                eth_pkts: AtomicU64::new(0),
                steorl_calls: AtomicU64::new(0),
                fc_gate_stalls: AtomicU64::new(0),
                wfe_entries: AtomicU64::new(0),
                wfe_sleeps: AtomicU64::new(0),
                dc_civac_ops: AtomicU64::new(0),
                batch_hist: std::array::from_fn(|_| AtomicU64::new(0)),
            }
        }
        fn reset(&self) {
            self.in_wfe.store(false, Ordering::Release);
            self.taken.store(0, Ordering::Relaxed);
            self.empty_polls.store(0, Ordering::Relaxed);
            self.corrupt.store(0, Ordering::Relaxed);
            self.partial.store(0, Ordering::Relaxed);
            self.ooo.store(0, Ordering::Relaxed);
            self.eth_pkts.store(0, Ordering::Relaxed);
            self.steorl_calls.store(0, Ordering::Relaxed);
            self.fc_gate_stalls.store(0, Ordering::Relaxed);
            self.wfe_entries.store(0, Ordering::Relaxed);
            self.wfe_sleeps.store(0, Ordering::Relaxed);
            self.dc_civac_ops.store(0, Ordering::Relaxed);
            for b in &self.batch_hist {
                b.store(0, Ordering::Relaxed);
            }
        }
    }

    struct SharedState {
        topo: Topo,
        bar4_mode: Bar4Mode,
        wait_mode: WaitMode,
        wb_dc_ivac: WbDcIvac,
        tx_mode: TxMode,
        work_mode: WorkMode,
        dyn_max: usize,
        credit_step: u64,
        bar4_data_va: *mut u8,
        bar4_prod_va: *mut u8,
        bar4_iova: u64,
        txq_infos: Vec<ffi::dpdk_sys_cn10k_txq_info>,
        active: AtomicBool,
        stop: AtomicBool,
        run_gen: AtomicU64,
        host_window: AtomicU64,
        wfe_watchdog_kicks: AtomicU64,
        wfe_stop_kicks: AtomicU64,
        out_ptrs: [AtomicU64; MAX_CARD_CORES],
        stats: Vec<WorkerStats>,
    }
    unsafe impl Send for SharedState {}
    unsafe impl Sync for SharedState {}

    impl SharedState {
        fn reset_run(&self) {
            self.wfe_watchdog_kicks.store(0, Ordering::Relaxed);
            for s in &self.stats {
                s.reset();
            }
        }
        fn stop_and_quiesce(&self) {
            self.active.store(false, Ordering::Release);
            unsafe { send_sev() };
            let dl = Instant::now() + Duration::from_millis(250);
            while Instant::now() < dl {
                if self.stats.iter().all(|s| !s.in_run.load(Ordering::Acquire)) {
                    break;
                }
                unsafe { send_sev() };
                thread::sleep(Duration::from_millis(1));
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
        Ready,
    }

    struct CoreEmitter<'a, const USES_ETH0: bool, const CLOSED: bool> {
        sh: &'a SharedState,
        wid: usize,
        lmt_id: u16,
        lmt_base: usize,
        io_addr: u64,
        vec4_hdr_w0: u64,
        vec4_sg_w0: u64,
        txq_info: ffi::dpdk_sys_cn10k_txq_info,
        host_window: u64,
        eff_credit_step: u64,
        out_base: *mut u8,
        reply_ring_base: *mut u8,
        fc_local: i64,
        credit_published: u64,
        local_taken: u64,
        local_empty: u64,
        local_corrupt: u64,
        local_partial: u64,
        local_ooo: u64,
        local_eth_pkts: u64,
        local_steorl: u64,
        local_fc_gate_stalls: u64,
        local_wfe_entries: u64,
        local_wfe_sleeps: u64,
        local_dc_civac: u64,
        local_hist: [u64; 65],
        staged_reply: [ReplyMeta; 64],
        bank_off: u16,
        prev_bank_inflight: bool,
        n: usize,
    }

    impl<'a, const USES_ETH0: bool, const CLOSED: bool> CoreEmitter<'a, USES_ETH0, CLOSED> {
        fn new(sh: &'a SharedState, wid: usize, lcore_id: u32) -> Self {
            let out_base = sh.out_ptrs[wid].load(Ordering::Acquire) as *mut u8;
            let reply_ring_base = if out_base.is_null() {
                ptr::null_mut()
            } else {
                unsafe { out_base.add(wid * REPLY_RING_SLOTS * REPLY_SLOT_STRIDE) }
            };
            let txq_idx = if sh.topo == Topo::Mf4c { wid } else { 0 };
            let txq_info = sh.txq_infos[txq_idx];
            let l2_len = L2_LEN as u64;
            let sq_hi = txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64;
            let vec4_hdr_w0 = sq_hi | (1u64 << 40) | (1u64 << 19) | l2_len;
            let vec4_sg_w0 = (4u64 << 60) | (1u64 << 48) | l2_len;
            let host_window = sh
                .host_window
                .load(Ordering::Acquire)
                .clamp(1, (RING_SLOTS / 2) as u64);
            let eff_credit_step = sh.credit_step.min((host_window / 4).max(1));
            Self {
                sh,
                wid,
                lmt_id: (lcore_id as u16) << 5,
                lmt_base: txq_info.lmt_base as usize,
                io_addr: txq_info.io_addr,
                vec4_hdr_w0,
                vec4_sg_w0,
                txq_info,
                host_window,
                eff_credit_step,
                out_base,
                reply_ring_base,
                fc_local: 0,
                credit_published: 0,
                local_taken: 0,
                local_empty: 0,
                local_corrupt: 0,
                local_partial: 0,
                local_ooo: 0,
                local_eth_pkts: 0,
                local_steorl: 0,
                local_fc_gate_stalls: 0,
                local_wfe_entries: 0,
                local_wfe_sleeps: 0,
                local_dc_civac: 0,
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
            st.fc_gate_stalls
                .store(self.local_fc_gate_stalls, Ordering::Relaxed);
            st.wfe_entries
                .store(self.local_wfe_entries, Ordering::Relaxed);
            st.wfe_sleeps
                .store(self.local_wfe_sleeps, Ordering::Relaxed);
            st.dc_civac_ops
                .store(self.local_dc_civac, Ordering::Relaxed);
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
        ) -> SlotStatus {
            match check_tail60_w7(w7, expected_seq, exp_phase) {
                Tail60Status::Empty => SlotStatus::Empty,
                Tail60Status::Ready {
                    flow_id,
                    tag,
                    corrupt,
                } => {
                    if corrupt {
                        self.local_corrupt += 1;
                    }
                    let idx = self.n;
                    if USES_ETH0 {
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
                    self.n = idx + 1;
                    SlotStatus::Ready
                }
            }
        }

        #[inline(always)]
        fn flush_batch(&mut self) -> usize {
            let n = self.n;
            if n == 0 {
                return 0;
            }
            self.local_taken += n as u64;
            if USES_ETH0 && self.ensure_fc(n) {
                let lmt_bank = self.lmt_id + self.bank_off;
                if self.prev_bank_inflight {
                    unsafe { dsb_st_inline() };
                }
                let (data, pa) = vec4_steor_args(self.io_addr, lmt_bank, n);
                unsafe { steorl_inline(data, pa) };
                self.prev_bank_inflight = true;
                self.bank_off ^= 16;
                self.local_eth_pkts += n as u64;
                self.local_steorl += 1;
            }

            let bidx = n.min(64);
            self.local_hist[bidx] += 1;
            self.sh.stats[self.wid].batch_hist[bidx]
                .store(self.local_hist[bidx], Ordering::Relaxed);

            if !self.out_base.is_null() {
                if CLOSED {
                    if USES_ETH0 {
                        loop {
                            let used =
                                unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
                            let safe = fc_safe_credit(
                                self.local_taken,
                                used,
                                self.txq_info.sqes_per_sqb_log2,
                                RING_SLOTS as u64,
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
            n
        }

        #[inline(always)]
        fn maybe_flush_credit(&mut self, force: bool) {
            if CLOSED || self.out_base.is_null() {
                return;
            }
            let safe = if USES_ETH0 {
                let used = unsafe { ffi::dpdk_sys_cn10k_tx_fc_used_sqbs(&self.txq_info) };
                let s = fc_safe_credit(
                    self.local_taken,
                    used,
                    self.txq_info.sqes_per_sqb_log2,
                    RING_SLOTS as u64,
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
                && (force || safe.saturating_sub(self.credit_published) >= self.eff_credit_step)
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

        /// Returns `true` if all credits have been returned (safe to enter `WFE` sleep!).
        #[inline(always)]
        fn flush_credits_before_wfe(&mut self) -> bool {
            if CLOSED || self.out_base.is_null() {
                return true;
            }
            if self.credit_published < self.local_taken {
                self.maybe_flush_credit(true);
            }
            self.credit_published >= self.local_taken
        }
    }

    // -------------------------------------------------------------------------
    // Helper: delayed `dc civac` 256 slots behind (evicts Normal-WB L1d/L2
    // AFTER NIX0 hits TAD L3 hot and BEFORE next lap's MOVDIR64B arrives!)
    // -------------------------------------------------------------------------

    #[inline(always)]
    unsafe fn evict_delayed_range(
        ring_va: *const u8,
        end_seq_excl: u64,
        batch_n: usize,
        dc_counter: &mut u64,
    ) {
        let start_seq = end_seq_excl - (batch_n as u64);
        for s in start_seq..end_seq_excl {
            if s > DC_CIVAC_LAG {
                let ev_idx = ((s - DC_CIVAC_LAG - 1) as usize) & RING_MASK;
                unsafe { dc_civac(ring_va.add(ev_idx * CELL_STRIDE)) };
                *dc_counter += 1;
            }
        }
    }

    // -------------------------------------------------------------------------
    // Monomorphized Zero-Spill Worker Loop
    // -------------------------------------------------------------------------

    fn run_worker_spec<
        const DATA_WB: bool,
        const PROD_WB: bool,
        const WAIT: u8,
        const IVAC: u8,
        const USES_ETH0: bool,
        const CLOSED: bool,
    >(
        arg: &WorkerArg,
    ) {
        let sh = &arg.shared;
        let wid = arg.wid;
        let ring_off = wid * RING_BYTES_PER_CORE;
        let ring_va = unsafe { sh.bar4_data_va.add(ring_off) };
        let ring_iova = sh.bar4_iova + ring_off as u64;
        let prod_va = unsafe { sh.bar4_prod_va.add(wid * PROD_IDX_STRIDE) };
        let prod_seq_ptr = prod_va as *const u64;
        let prod_tail_ptr = unsafe { prod_va.add(56) as *const u64 };
        let active_ptr = &sh.active as *const AtomicBool as *const u8;
        let max_k = sh.dyn_max.clamp(1, 64);

        let mut emit = CoreEmitter::<USES_ETH0, CLOSED>::new(sh, wid, arg.lcore_id);
        let mut expected_seq = 1u64;
        let mut empty_sync_cnt = 0u32;

        if WAIT == WAIT_SLOT_LDR && !DATA_WB {
            // Proven MRV-275 `MT_NORMAL_NC` `tail60` `adapt-u8` fast path
            let mut in_burst = false;
            let mut consec_hits = 0u32;
            while sh.active.load(Ordering::Relaxed) {
                if !in_burst {
                    let idx = ((expected_seq - 1) as usize) & RING_MASK;
                    let off = idx * CELL_STRIDE;
                    let w7 = unsafe { load_1x_w7(ring_va.add(off)) };
                    let exp_phase = phase_bit_64(expected_seq);
                    if emit.push_tail60(w7, expected_seq, exp_phase, ring_iova + off as u64)
                        == SlotStatus::Ready
                    {
                        expected_seq += 1;
                        emit.flush_batch();
                        empty_sync_cnt = 0;
                        consec_hits += 1;
                        if consec_hits >= 4 {
                            in_burst = true;
                        }
                    } else {
                        emit.local_empty += 1;
                        consec_hits = 0;
                        emit.maybe_flush_credit(true);
                        empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                        if (empty_sync_cnt & 63) == 0 {
                            emit.publish_stats();
                        }
                    }
                } else {
                    let mut hit_miss = false;
                    while emit.n < max_k {
                        let rem = max_k - emit.n;
                        let idx0 = ((expected_seq - 1) as usize) & RING_MASK;
                        if rem >= 8 && idx0 + 8 <= RING_SLOTS {
                            let off0 = idx0 * CELL_STRIDE;
                            let (w0, w1, w2, w3, w4, w5, w6, w7) =
                                unsafe { load_8x_w7_contig(ring_va.add(off0)) };
                            let ws = [w0, w1, w2, w3, w4, w5, w6, w7];
                            for (j, &wj) in ws.iter().enumerate() {
                                let seq = expected_seq;
                                let ph = phase_bit_64(seq);
                                let iova = ring_iova + (off0 + j * CELL_STRIDE) as u64;
                                if emit.push_tail60(wj, seq, ph, iova) == SlotStatus::Ready {
                                    expected_seq += 1;
                                } else {
                                    emit.local_empty += 1;
                                    hit_miss = true;
                                    break;
                                }
                            }
                            if hit_miss {
                                break;
                            }
                        } else if rem >= 4 && idx0 + 4 <= RING_SLOTS {
                            let off0 = idx0 * CELL_STRIDE;
                            let (w0, w1, w2, w3) =
                                unsafe { load_4x_w7_contig(ring_va.add(off0)) };
                            let ws = [w0, w1, w2, w3];
                            for (j, &wj) in ws.iter().enumerate() {
                                let seq = expected_seq;
                                let ph = phase_bit_64(seq);
                                let iova = ring_iova + (off0 + j * CELL_STRIDE) as u64;
                                if emit.push_tail60(wj, seq, ph, iova) == SlotStatus::Ready {
                                    expected_seq += 1;
                                } else {
                                    emit.local_empty += 1;
                                    hit_miss = true;
                                    break;
                                }
                            }
                            if hit_miss {
                                break;
                            }
                        } else {
                            let off = idx0 * CELL_STRIDE;
                            let w7 = unsafe { load_1x_w7(ring_va.add(off)) };
                            let ph = phase_bit_64(expected_seq);
                            if emit.push_tail60(w7, expected_seq, ph, ring_iova + off as u64)
                                == SlotStatus::Ready
                            {
                                expected_seq += 1;
                            } else {
                                emit.local_empty += 1;
                                hit_miss = true;
                                break;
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
        } else if WAIT == WAIT_SLOT_LDR && DATA_WB {
            // Part 1 & 2: `Normal-WB` per-slot tight `ldar` spin baseline
            while sh.active.load(Ordering::Relaxed) {
                while emit.n < max_k {
                    let idx = ((expected_seq - 1) as usize) & RING_MASK;
                    let off = idx * CELL_STRIDE;
                    let p = unsafe { ring_va.add(off) };
                    let w7 = unsafe { load_1x_w7_ldar(p) };
                    let exp_phase = phase_bit_64(expected_seq);
                    if emit.push_tail60(w7, expected_seq, exp_phase, ring_iova + off as u64)
                        == SlotStatus::Ready
                    {
                        if IVAC == IVAC_IMMEDIATE {
                            unsafe { dc_civac(p) };
                            emit.local_dc_civac += 1;
                        }
                        expected_seq += 1;
                    } else {
                        emit.local_empty += 1;
                        break;
                    }
                }
                if emit.n > 0 {
                    let flushed = emit.flush_batch();
                    if IVAC == IVAC_DELAYED {
                        unsafe {
                            evict_delayed_range(
                                ring_va,
                                expected_seq,
                                flushed,
                                &mut emit.local_dc_civac,
                            );
                        }
                    }
                    empty_sync_cnt = 0;
                } else {
                    emit.maybe_flush_credit(true);
                    empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                    if (empty_sync_cnt & 63) == 0 {
                        emit.publish_stats();
                    }
                }
            }
        } else if WAIT == WAIT_SLOT_LDXR_WFE {
            // Part 1 & 2: `Normal-WB` per-slot `SEVL + LDAXR + WFE` wait!
            // Fast-path: drain any already-ready slots via `ldar`; on first empty slot,
            // flush batch & credits, then arm exclusive monitor & sleep in `WFE`!
            while sh.active.load(Ordering::Relaxed) {
                let mut hit_empty = false;
                while emit.n < max_k {
                    let idx = ((expected_seq - 1) as usize) & RING_MASK;
                    let off = idx * CELL_STRIDE;
                    let p = unsafe { ring_va.add(off) };
                    let w7 = unsafe { load_1x_w7_ldar(p) };
                    let exp_phase = phase_bit_64(expected_seq);
                    if emit.push_tail60(w7, expected_seq, exp_phase, ring_iova + off as u64)
                        == SlotStatus::Ready
                    {
                        if IVAC == IVAC_IMMEDIATE {
                            unsafe { dc_civac(p) };
                            emit.local_dc_civac += 1;
                        }
                        expected_seq += 1;
                    } else {
                        emit.local_empty += 1;
                        hit_empty = true;
                        break;
                    }
                }
                if emit.n > 0 {
                    let flushed = emit.flush_batch();
                    if IVAC == IVAC_DELAYED {
                        unsafe {
                            evict_delayed_range(
                                ring_va,
                                expected_seq,
                                flushed,
                                &mut emit.local_dc_civac,
                            );
                        }
                    }
                    continue;
                }
                if hit_empty {
                    // Never sleep in WFE while withholding credits from Host!
                    if !emit.flush_credits_before_wfe() {
                        std::hint::spin_loop();
                        continue;
                    }
                    emit.publish_stats();
                    let idx = ((expected_seq - 1) as usize) & RING_MASK;
                    let off = idx * CELL_STRIDE;
                    let p = unsafe { ring_va.add(off) };
                    let w7_ptr = unsafe { p.add(56) as *const u64 };
                    let exp_phase = phase_bit_64(expected_seq);

                    sh.stats[wid].in_wfe.store(true, Ordering::Release);
                    let (w7, sleeps) =
                        unsafe { wait_slot_w7_ldxr_wfe(w7_ptr, exp_phase, active_ptr) };
                    sh.stats[wid].in_wfe.store(false, Ordering::Release);
                    emit.local_wfe_entries += 1;
                    emit.local_wfe_sleeps += sleeps;

                    if !sh.active.load(Ordering::Acquire) {
                        break;
                    }
                    if emit.push_tail60(w7, expected_seq, exp_phase, ring_iova + off as u64)
                        == SlotStatus::Ready
                    {
                        if IVAC == IVAC_IMMEDIATE {
                            unsafe { dc_civac(p) };
                            emit.local_dc_civac += 1;
                        }
                        expected_seq += 1;
                        // At W=1 (or whenever burst continues), let outer loop grab any
                        // additional slots that arrived while waking; at W=1 next iter
                        // immediately misses once and flushes this single packet!
                        if CLOSED && emit.host_window == 1 {
                            let flushed = emit.flush_batch();
                            if IVAC == IVAC_DELAYED {
                                unsafe {
                                    evict_delayed_range(
                                        ring_va,
                                        expected_seq,
                                        flushed,
                                        &mut emit.local_dc_civac,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        } else {
            // Part 3: Zero-Speculative-Poll Batched `prod_idx` (`WAIT_BATCH_LDR` or `WAIT_BATCH_LDXR_WFE`)!
            // Card core NEVER touches ANY unwritten data line: it waits ONLY on `prod_va`,
            // then reads the `avail = known_prod - expected_seq + 1` ready data slots!
            let mut known_prod = 0u64;
            while sh.active.load(Ordering::Relaxed) {
                // Step 1: If no known ready packets, wait on `prod_idx` ONLY.
                if expected_seq > known_prod {
                    // Quick check of `prod_idx` without sleeping first
                    let (p0, p1) = if PROD_WB {
                        let v0 = unsafe { load_u64_ldar(prod_seq_ptr) };
                        let v1 = unsafe { ptr::read_volatile(prod_tail_ptr) };
                        (v0, v1)
                    } else {
                        let v0 = unsafe { ptr::read_volatile(prod_seq_ptr) };
                        let v1 = unsafe { ptr::read_volatile(prod_tail_ptr) };
                        (v0, v1)
                    };
                    let committed = p0.min(p1);
                    if committed >= expected_seq {
                        if !PROD_WB {
                            unsafe { dmb_ishld() };
                        }
                        known_prod = committed;
                    } else {
                        emit.local_empty += 1;
                        if WAIT == WAIT_BATCH_LDXR_WFE {
                            if !emit.flush_credits_before_wfe() {
                                std::hint::spin_loop();
                                continue;
                            }
                            emit.publish_stats();
                            sh.stats[wid].in_wfe.store(true, Ordering::Release);
                            let (p_val, sleeps) = unsafe {
                                wait_prod_idx_ldxr_wfe(prod_seq_ptr, expected_seq, active_ptr)
                            };
                            sh.stats[wid].in_wfe.store(false, Ordering::Release);
                            emit.local_wfe_entries += 1;
                            emit.local_wfe_sleeps += sleeps;
                            if !sh.active.load(Ordering::Acquire) {
                                break;
                            }
                            let t_val = unsafe { ptr::read_volatile(prod_tail_ptr) };
                            let committed = p_val.min(t_val);
                            if committed >= expected_seq {
                                known_prod = committed;
                            } else {
                                emit.local_partial += 1;
                                continue;
                            }
                        } else {
                            emit.maybe_flush_credit(true);
                            empty_sync_cnt = empty_sync_cnt.wrapping_add(1);
                            if (empty_sync_cnt & 63) == 0 {
                                emit.publish_stats();
                            }
                            continue;
                        }
                    }
                }

                // Step 2: Drain up to `min(avail, max_k)` ALREADY-WRITTEN data slots!
                let avail = (known_prod - expected_seq + 1) as usize;
                let mut take = avail.min(max_k);
                while take > 0 {
                    let idx0 = ((expected_seq - 1) as usize) & RING_MASK;
                    if !DATA_WB && take >= 8 && idx0 + 8 <= RING_SLOTS {
                        let off0 = idx0 * CELL_STRIDE;
                        let (w0, w1, w2, w3, w4, w5, w6, w7) =
                            unsafe { load_8x_w7_contig(ring_va.add(off0)) };
                        let ws = [w0, w1, w2, w3, w4, w5, w6, w7];
                        let mut partial_hit = false;
                        for (j, &wj) in ws.iter().enumerate() {
                            let seq = expected_seq;
                            let ph = phase_bit_64(seq);
                            let iova = ring_iova + (off0 + j * CELL_STRIDE) as u64;
                            if emit.push_tail60(wj, seq, ph, iova) == SlotStatus::Ready {
                                expected_seq += 1;
                                take -= 1;
                            } else {
                                emit.local_partial += 1;
                                partial_hit = true;
                                break;
                            }
                        }
                        if partial_hit {
                            break;
                        }
                    } else if !DATA_WB && take >= 4 && idx0 + 4 <= RING_SLOTS {
                        let off0 = idx0 * CELL_STRIDE;
                        let (w0, w1, w2, w3) = unsafe { load_4x_w7_contig(ring_va.add(off0)) };
                        let ws = [w0, w1, w2, w3];
                        let mut partial_hit = false;
                        for (j, &wj) in ws.iter().enumerate() {
                            let seq = expected_seq;
                            let ph = phase_bit_64(seq);
                            let iova = ring_iova + (off0 + j * CELL_STRIDE) as u64;
                            if emit.push_tail60(wj, seq, ph, iova) == SlotStatus::Ready {
                                expected_seq += 1;
                                take -= 1;
                            } else {
                                emit.local_partial += 1;
                                partial_hit = true;
                                break;
                            }
                        }
                        if partial_hit {
                            break;
                        }
                    } else {
                        let off = idx0 * CELL_STRIDE;
                        let p = unsafe { ring_va.add(off) };
                        // Note: Acquire ordering was already established by `ldar`/`ldaxr` (or `dmb ishld`) on `prod_idx`!
                        let w7 = unsafe { load_1x_w7(p) };
                        let ph = phase_bit_64(expected_seq);
                        if emit.push_tail60(w7, expected_seq, ph, ring_iova + off as u64)
                            == SlotStatus::Ready
                        {
                            if DATA_WB && IVAC == IVAC_IMMEDIATE {
                                unsafe { dc_civac(p) };
                                emit.local_dc_civac += 1;
                            }
                            expected_seq += 1;
                            take -= 1;
                        } else {
                            emit.local_partial += 1;
                            break;
                        }
                    }
                }
                if emit.n > 0 {
                    let flushed = emit.flush_batch();
                    if DATA_WB && IVAC == IVAC_DELAYED {
                        unsafe {
                            evict_delayed_range(
                                ring_va,
                                expected_seq,
                                flushed,
                                &mut emit.local_dc_civac,
                            );
                        }
                    }
                    empty_sync_cnt = 0;
                }
            }
        }

        // Flush any remaining staged packets & return all credits before exiting
        let flushed = emit.flush_batch();
        if DATA_WB && IVAC == IVAC_DELAYED && flushed > 0 {
            unsafe {
                evict_delayed_range(ring_va, expected_seq, flushed, &mut emit.local_dc_civac);
            }
        }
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

    fn dispatch_worker_ivac<
        const DATA_WB: bool,
        const PROD_WB: bool,
        const WAIT: u8,
        const USES_ETH0: bool,
        const CLOSED: bool,
    >(
        arg: &WorkerArg,
    ) {
        match arg.shared.wb_dc_ivac {
            WbDcIvac::None => {
                run_worker_spec::<DATA_WB, PROD_WB, WAIT, IVAC_NONE, USES_ETH0, CLOSED>(arg)
            }
            WbDcIvac::Immediate => {
                run_worker_spec::<DATA_WB, PROD_WB, WAIT, IVAC_IMMEDIATE, USES_ETH0, CLOSED>(arg)
            }
            WbDcIvac::Delayed => {
                run_worker_spec::<DATA_WB, PROD_WB, WAIT, IVAC_DELAYED, USES_ETH0, CLOSED>(arg)
            }
        }
    }

    fn dispatch_worker_tx<const DATA_WB: bool, const PROD_WB: bool, const WAIT: u8>(
        arg: &WorkerArg,
    ) {
        let uses_eth0 = arg.shared.tx_mode == TxMode::Vec4;
        let closed = arg.shared.work_mode == WorkMode::Closed;
        match (uses_eth0, closed) {
            (true, false) => dispatch_worker_ivac::<DATA_WB, PROD_WB, WAIT, true, false>(arg),
            (true, true) => dispatch_worker_ivac::<DATA_WB, PROD_WB, WAIT, true, true>(arg),
            (false, false) => dispatch_worker_ivac::<DATA_WB, PROD_WB, WAIT, false, false>(arg),
            (false, true) => dispatch_worker_ivac::<DATA_WB, PROD_WB, WAIT, false, true>(arg),
        }
    }

    fn dispatch_worker(arg: &WorkerArg) {
        let sh = &arg.shared;
        match (sh.bar4_mode.data_is_wb(), sh.bar4_mode.prod_is_wb(), sh.wait_mode) {
            (true, true, WaitMode::SlotLdr) => dispatch_worker_tx::<true, true, WAIT_SLOT_LDR>(arg),
            (false, false, WaitMode::SlotLdr) => {
                dispatch_worker_tx::<false, false, WAIT_SLOT_LDR>(arg)
            }
            (false, true, WaitMode::SlotLdr) => {
                dispatch_worker_tx::<false, true, WAIT_SLOT_LDR>(arg)
            }
            (true, true, WaitMode::SlotLdxrWfe) => {
                dispatch_worker_tx::<true, true, WAIT_SLOT_LDXR_WFE>(arg)
            }
            (false, false, WaitMode::SlotLdxrWfe) => {
                dispatch_worker_tx::<false, false, WAIT_SLOT_LDXR_WFE>(arg)
            }
            (true, true, WaitMode::BatchLdr) => {
                dispatch_worker_tx::<true, true, WAIT_BATCH_LDR>(arg)
            }
            (false, false, WaitMode::BatchLdr) => {
                dispatch_worker_tx::<false, false, WAIT_BATCH_LDR>(arg)
            }
            (false, true, WaitMode::BatchLdr) => {
                dispatch_worker_tx::<false, true, WAIT_BATCH_LDR>(arg)
            }
            (true, true, WaitMode::BatchLdxrWfe) => {
                dispatch_worker_tx::<true, true, WAIT_BATCH_LDXR_WFE>(arg)
            }
            (false, true, WaitMode::BatchLdxrWfe) => {
                dispatch_worker_tx::<false, true, WAIT_BATCH_LDXR_WFE>(arg)
            }
            (false, false, WaitMode::BatchLdxrWfe) => {
                dispatch_worker_tx::<false, false, WAIT_BATCH_LDXR_WFE>(arg)
            }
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
                sh.stats[wa.wid].in_run.store(true, Ordering::Release);
                dispatch_worker(wa);
                sh.stats[wa.wid].in_wfe.store(false, Ordering::Release);
                sh.stats[wa.wid].in_run.store(false, Ordering::Release);
            } else {
                thread::sleep(Duration::from_micros(100));
            }
        }
        0
    }

    /// Spare-core `WFE` safety watchdog: checks every 20 ms and fires `dsb ish; sev` if any
    /// worker in `WFE` has made zero progress for >= 50 ms (or if shutdown/stop is active).
    /// Guarantees CN106 (`no evtstrm`) can NEVER hang on `WFE`, while cleanly separating
    /// genuine PCIe-snoop wakeups (`wfe_watchdog_kicks_win == 0`) from non-waking `WFE`.
    fn run_wfe_watchdog(sh: &SharedState, watchdog_cpu: usize) {
        try_pin_cpu(watchdog_cpu);
        let n = sh.stats.len();
        let mut prev_taken = [0u64; MAX_CARD_CORES];
        let mut stalled_ms = [0u64; MAX_CARD_CORES];
        while !sh.stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(20));
            if sh.stop.load(Ordering::Acquire) {
                unsafe { send_sev() };
                break;
            }
            if !sh.active.load(Ordering::Acquire) {
                let any_wfe = sh.stats.iter().any(|s| s.in_wfe.load(Ordering::Acquire));
                if any_wfe {
                    sh.wfe_stop_kicks.fetch_add(1, Ordering::Relaxed);
                    unsafe { send_sev() };
                }
                prev_taken = [0; MAX_CARD_CORES];
                stalled_ms = [0; MAX_CARD_CORES];
                continue;
            }
            let mut need_kick = false;
            for w in 0..n {
                let cur_taken = sh.stats[w].taken.load(Ordering::Relaxed);
                let in_wfe = sh.stats[w].in_wfe.load(Ordering::Acquire);
                if in_wfe && cur_taken == prev_taken[w] {
                    stalled_ms[w] += 20;
                    if stalled_ms[w] >= 50 {
                        need_kick = true;
                        stalled_ms[w] = 0;
                    }
                } else {
                    prev_taken[w] = cur_taken;
                    stalled_ms[w] = 0;
                }
            }
            if need_kick {
                sh.wfe_watchdog_kicks.fetch_add(1, Ordering::Relaxed);
                unsafe { send_sev() };
            }
        }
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
            println!("mrv288_card --restore: {r:?}");
            unsafe { ffi::rte_eal_cleanup() };
            return Ok(());
        }

        // Strict ARMv9 Neoverse-N2 SError safety validation!
        if args.wait_mode == WaitMode::SlotLdxrWfe && !args.bar4_mode.data_is_wb() {
            if args.bar4_mode == Bar4Mode::Split {
                return Err(
                    "--bar4-mode split has MT_NORMAL_NC data rings; use --wait-mode batch-ldxr-wfe (LDXR on Normal-WB prod_idx)"
                        .into(),
                );
            }
            if !args.allow_unsafe_nc_ldxr {
                return Err(
                    "REFUSING slot-ldxr-wfe on MT_NORMAL_NC (ARMv9 IMPLEMENTATION DEFINED CHI ReadNoSnp Excl=1 may fault/SError; pass --allow-unsafe-nc-ldxr to override)"
                        .into(),
                );
            }
        }
        if args.wait_mode == WaitMode::BatchLdxrWfe
            && !args.bar4_mode.prod_is_wb()
            && !args.allow_unsafe_nc_ldxr
        {
            return Err(
                "REFUSING batch-ldxr-wfe on MT_NORMAL_NC prod_idx (use --bar4-mode wb or --bar4-mode split; pass --allow-unsafe-nc-ldxr to override)"
                    .into(),
            );
        }
        if args.bar4_mode == Bar4Mode::Split && !args.wait_mode.uses_batch_prod() {
            return Err(
                "--bar4-mode split requires --wait-mode batch-ldr or batch-ldxr-wfe".into(),
            );
        }
        if args.wb_dc_ivac != WbDcIvac::None && !args.bar4_mode.data_is_wb() {
            return Err("--wb-dc-ivac requires --bar4-mode wb".into());
        }

        let nb_workers = match args.topo {
            Topo::Sf1c => 1usize,
            Topo::Mf4c => 4usize,
        };
        let lcores = worker_lcores(nb_workers)?;
        let cpus: Vec<usize> = lcores.iter().map(|&c| c as usize).collect();

        // 1. Reserve 4 MiB physically contiguous BAR4 slot-15 backing memzone
        let bar4_name = CString::new("mrv288_bar4_slot15")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(
                bar4_name.as_ptr(),
                SLOT_BYTES,
                0,
                SLOT_BYTES as u32,
            )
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

        let (bar4_data_va, bar4_prod_va, bar4_guard) = match args.bar4_mode {
            Bar4Mode::Wb => (
                bar4_wb_va,
                unsafe { bar4_wb_va.add(PROD_IDX_OFFSET) },
                Bar4Guard::Wb,
            ),
            Bar4Mode::Nc => {
                let m = Bar4NcMapping::open_and_map(&args.bar4_dev, bar4_wb_va, bar4_pa)?;
                let p = m.as_ptr();
                (p, unsafe { p.add(PROD_IDX_OFFSET) }, Bar4Guard::Nc(m))
            }
            Bar4Mode::Split => {
                let m = Bar4SplitMapping::open_and_map_split(
                    &args.bar4_dev,
                    bar4_wb_va,
                    bar4_pa,
                    PROD_IDX_OFFSET,
                )?;
                let data_p = m.nc_ptr();
                let prod_p = m.wb_ptr(); // Mapped directly at physical bar4_pa + PROD_IDX_OFFSET!
                (data_p, prod_p, Bar4Guard::Split(m))
            }
        };
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;

        // 2. Initialize eth0 (`0002:02:00.0`) when `tx_mode == vec4`
        let mut eth_port = 0u16;
        let mut txq_infos = Vec::new();
        let mut pools = Vec::new();
        let uses_eth0 = args.tx_mode == TxMode::Vec4;

        if uses_eth0 {
            let dev_c = CString::new(args.eth_dev.as_str())?;
            if unsafe { ffi::rte_eth_dev_get_port_by_name(dev_c.as_ptr(), &mut eth_port) } != 0 {
                return Err(format!("eth0 {} not found: {}", args.eth_dev, dpdk_err()).into());
            }
            let socket_id = unsafe { ffi::rte_eth_dev_socket_id(eth_port) };
            let nb_tx_q = nb_workers as u16;
            let tx_offloads = unsafe { ffi::dpdk_sys_tx_offload_mbuf_fast_free() };
            let rc = unsafe {
                ffi::dpdk_sys_eth_dev_configure_ex(eth_port, 1, nb_tx_q, 1500, 0, 0, tx_offloads)
            };
            if rc != 0 {
                return Err(format!("eth0 configure failed: rc={rc} {}", dpdk_err()).into());
            }
            let pname = CString::new("m288c_rx_mp")?;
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
                ffi::rte_eth_rx_queue_setup(
                    eth_port,
                    0,
                    512,
                    socket_id as u32,
                    ptr::null(),
                    pools[0],
                )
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
                eprintln!("mrv288_card: rte_eth_set_queue_rate_limit(q=0, 100000) -> {rc}");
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
            bar4_mode: args.bar4_mode,
            wait_mode: args.wait_mode,
            wb_dc_ivac: args.wb_dc_ivac,
            tx_mode: args.tx_mode,
            work_mode: args.work_mode,
            dyn_max: args.dyn_max,
            credit_step: args.credit_step,
            bar4_data_va,
            bar4_prod_va,
            bar4_iova,
            txq_infos,
            active: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            run_gen: AtomicU64::new(0),
            host_window: AtomicU64::new((RING_SLOTS / 2) as u64),
            wfe_watchdog_kicks: AtomicU64::new(0),
            wfe_stop_kicks: AtomicU64::new(0),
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
            unsafe { send_sev() };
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
            // Launch spare-core WFE safety watchdog whenever `ldxr-wfe` is active!
            let sh_wd = shared.clone();
            let wd_cpu = args.watchdog_cpu;
            let _wd_handle = if args.wait_mode.uses_ldxr_wfe() {
                Some(scope.spawn(move || run_wfe_watchdog(&sh_wd, wd_cpu)))
            } else {
                None
            };

            println!(
                "MRV288_CARD READY topo={} bar4={} wait={} ivac={} tx={} mode={} cores={} dyn_max={} wd_cpu={} sqes_log2={} sqb_adj={}",
                args.topo.as_str(),
                args.bar4_mode.as_str(),
                args.wait_mode.as_str(),
                args.wb_dc_ivac.as_str(),
                args.tx_mode.as_str(),
                args.work_mode.as_str(),
                nb_workers,
                args.dyn_max,
                if args.wait_mode.uses_ldxr_wfe() {
                    args.watchdog_cpu as i32
                } else {
                    -1
                },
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
            let mut snap_fc_stalls0 = 0u64;
            let mut snap_wfe_entries0 = 0u64;
            let mut snap_wfe_sleeps0 = 0u64;
            let mut snap_wd_kicks0 = 0u64;
            let mut snap_dc_civac0 = 0u64;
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
                            shared.stop_and_quiesce();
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
                                .unwrap_or((RING_SLOTS / 2) as u64);
                            shared.host_window.store(req_win, Ordering::Release);
                            shared.stop_and_quiesce();
                            unsafe {
                                ptr::write_bytes(bar4_wb_va, 0, SLOT_BYTES - 65536);
                                for off in (0..(SLOT_BYTES - 65536)).step_by(64) {
                                    dc_civac(bar4_wb_va.add(off));
                                }
                                asm!("dsb sy", options(nostack));
                            }
                            bar4_guard.clean_inval();
                            shared.reset_run();
                            if uses_eth0 {
                                unsafe { ffi::rte_eth_stats_reset(eth_port) };
                            }
                            shared.run_gen.fetch_add(1, Ordering::AcqRel);
                            shared.active.store(true, Ordering::Release);
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "SNAP0" {
                            snap_pmu0 = pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
                            snap_taken0 = shared
                                .stats
                                .iter()
                                .map(|s| s.taken.load(Ordering::Relaxed))
                                .sum();
                            snap_eth0_sw = shared
                                .stats
                                .iter()
                                .map(|s| s.eth_pkts.load(Ordering::Relaxed))
                                .sum();
                            snap_steorl0 = shared
                                .stats
                                .iter()
                                .map(|s| s.steorl_calls.load(Ordering::Relaxed))
                                .sum();
                            snap_empty0 = shared
                                .stats
                                .iter()
                                .map(|s| s.empty_polls.load(Ordering::Relaxed))
                                .sum();
                            snap_partial0 = shared
                                .stats
                                .iter()
                                .map(|s| s.partial.load(Ordering::Relaxed))
                                .sum();
                            snap_fc_stalls0 = shared
                                .stats
                                .iter()
                                .map(|s| s.fc_gate_stalls.load(Ordering::Relaxed))
                                .sum();
                            snap_wfe_entries0 = shared
                                .stats
                                .iter()
                                .map(|s| s.wfe_entries.load(Ordering::Relaxed))
                                .sum();
                            snap_wfe_sleeps0 = shared
                                .stats
                                .iter()
                                .map(|s| s.wfe_sleeps.load(Ordering::Relaxed))
                                .sum();
                            snap_wd_kicks0 = shared.wfe_watchdog_kicks.load(Ordering::Relaxed);
                            snap_dc_civac0 = shared
                                .stats
                                .iter()
                                .map(|s| s.dc_civac_ops.load(Ordering::Relaxed))
                                .sum();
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
                            let snap_pmu1 =
                                pmu.snap().map_err(|e| -> Box<dyn Error> { e.into() })?;
                            let taken1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.taken.load(Ordering::Relaxed))
                                .sum();
                            let eth1_sw: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.eth_pkts.load(Ordering::Relaxed))
                                .sum();
                            let steorl1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.steorl_calls.load(Ordering::Relaxed))
                                .sum();
                            let empty1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.empty_polls.load(Ordering::Relaxed))
                                .sum();
                            let corrupt1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.corrupt.load(Ordering::Relaxed))
                                .sum();
                            let partial1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.partial.load(Ordering::Relaxed))
                                .sum();
                            let ooo1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.ooo.load(Ordering::Relaxed))
                                .sum();
                            let fc_stalls1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.fc_gate_stalls.load(Ordering::Relaxed))
                                .sum();
                            let wfe_entries1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.wfe_entries.load(Ordering::Relaxed))
                                .sum();
                            let wfe_sleeps1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.wfe_sleeps.load(Ordering::Relaxed))
                                .sum();
                            let wd_kicks1 = shared.wfe_watchdog_kicks.load(Ordering::Relaxed);
                            let stop_kicks1 = shared.wfe_stop_kicks.load(Ordering::Relaxed);
                            let dc_civac1: u64 = shared
                                .stats
                                .iter()
                                .map(|s| s.dc_civac_ops.load(Ordering::Relaxed))
                                .sum();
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
                            let fc_stalls_win = fc_stalls1.saturating_sub(snap_fc_stalls0);
                            let wfe_entries_win = wfe_entries1.saturating_sub(snap_wfe_entries0);
                            let wfe_sleeps_win = wfe_sleeps1.saturating_sub(snap_wfe_sleeps0);
                            let wd_kicks_win = wd_kicks1.saturating_sub(snap_wd_kicks0);
                            let dc_civac_win = dc_civac1.saturating_sub(snap_dc_civac0);
                            let (pmu_json, _) = pmu.delta_json(&snap_pmu0, &snap_pmu1);
                            let bhist_json = hist_summary_json(&snap_hist0, &hist1);
                            let _ = writeln!(
                                stream,
                                "{{\"ok\":true,\"taken_win\":{taken_win},\"eth_sw_win\":{},\"eth_hw_pkts\":{d_hw_pkts},\"eth_hw_bytes\":{d_hw_bytes},\"eth_hw_err\":{d_hw_err},\"steorl_win\":{},\"empty_polls_win\":{empty_win},\"empty_polls_tot\":{empty1},\"partial_win\":{partial_win},\"partial_tot\":{partial1},\"corrupt\":{corrupt1},\"ooo\":{ooo1},\"fc_gate_stalls_win\":{fc_stalls_win},\"fc_gate_stalls_tot\":{fc_stalls1},\"wfe_entries_win\":{wfe_entries_win},\"wfe_sleeps_win\":{wfe_sleeps_win},\"wfe_watchdog_kicks_win\":{wd_kicks_win},\"wfe_watchdog_kicks_tot\":{wd_kicks1},\"wfe_stop_kicks_tot\":{stop_kicks1},\"dc_civac_win\":{dc_civac_win},\"batch_hist\":{bhist_json},\"pmu\":{pmu_json}}}",
                                eth1_sw.saturating_sub(snap_eth0_sw),
                                steorl1.saturating_sub(snap_steorl0),
                            );
                        } else if cmd == "STOP" {
                            shared.stop_and_quiesce();
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "DETACH" {
                            shared.stop_and_quiesce();
                            for (w, win) in out_windows.iter_mut().enumerate() {
                                shared.out_ptrs[w].store(0, Ordering::Release);
                                let _ = win.detach();
                            }
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        } else if cmd == "QUIT" {
                            shared.stop.store(true, Ordering::Release);
                            shared.stop_and_quiesce();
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
            shared.stop.store(true, Ordering::Release);
            shared.stop_and_quiesce();
            if let Some(h) = _wd_handle {
                let _ = h.join();
            }
            Ok(())
        })?;

        shared.stop.store(true, Ordering::Release);
        shared.stop_and_quiesce();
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
        drop(bar4_guard);
        drop(_bar4_win);
        unsafe { ffi::rte_eal_cleanup() };
        Ok(())
    }
}
