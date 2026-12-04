//! MRV-346 CN106 ARM64 card-side engine:
//! Loom (NSDI'19) hierarchical scheduler:
//!   Root (Strict Priority)
//!     ├── Prio 0: T0 (High-priority latency-sensitive 64 B RPC)
//!     └── Prio 1: Best-Effort Subtree (Work-Conserving WRR 3:1:1)
//!           ├── T1 (Bulk-High, weight = 3)
//!           ├── T2 (Bulk-Low,  weight = 1)
//!           └── T3 (Noisy,     weight = 1 + Token-Bucket Rate Limit)
//! paired with PushIO per-tenant explicit credit backpressure (vs shared-ring backpressure).
//! Supports 1..=8 worker lcores with disjoint PEM0 WC regions (255..=248) and
//! configurable PEM0 WC / BAR4 poll batching (`batch = 1` legacy or `batch = 8` fast path).

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv346_card runs on the aarch64 CN106 card");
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
    use std::fs::File;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::raw::c_char;
    use std::os::unix::fs::FileExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use dpdk_sys as ffi;
    use mrv346::{
        BAR4_CORE_STRIDE, CORE_SLICE_BYTES, CREDIT_WIN_SHARED, CREDIT_WIN_TENANT,
        CREDIT_WIN_TENANT_MC, CTRL_PORT, FLAG_HIGH_PRIO_RPC, MAX_CORES, MODE_FLAT_FIFO,
        MODE_LOOM_PER_TENANT, MODE_LOOM_SHARED_BP, MODE_UNLOADED, NUM_TENANTS, PER_TENANT_MASK,
        SHARED_MASK, SLOT_BYTES, T0_RPC, T1_BULK_HI, T2_BULK_LO, T3_NOISY, TENANT_RING_BYTES,
        RxPkt, credit_tag, fast_pkt_tag, pkt_tag, unpack_pair,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, store64_gathered};

    #[inline(always)]
    fn cntvct() -> u64 {
        let v: u64;
        unsafe { asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
        v
    }

    #[inline(always)]
    fn cntfrq() -> u64 {
        let v: u64;
        unsafe { asm!("mrs {}, cntfrq_el0", out(reg) v, options(nomem, nostack)) };
        v
    }

    #[inline(always)]
    fn dmb_oshst() {
        unsafe { asm!("dmb oshst", options(nostack, preserves_flags)) };
    }

    #[inline(always)]
    unsafe fn load_line_nc(ptr: *const u8) -> [u64; 8] {
        unsafe {
            let q0: uint64x2_t;
            let q1: uint64x2_t;
            let q2: uint64x2_t;
            let q3: uint64x2_t;
            asm!(
                "ldp {q0:q}, {q1:q}, [{p}]",
                "ldp {q2:q}, {q3:q}, [{p}, #32]",
                p = in(reg) ptr,
                q0 = lateout(vreg) q0,
                q1 = lateout(vreg) q1,
                q2 = lateout(vreg) q2,
                q3 = lateout(vreg) q3,
                options(nostack, readonly),
            );
            [
                vgetq_lane_u64(q0, 0),
                vgetq_lane_u64(q0, 1),
                vgetq_lane_u64(q1, 0),
                vgetq_lane_u64(q1, 1),
                vgetq_lane_u64(q2, 0),
                vgetq_lane_u64(q2, 1),
                vgetq_lane_u64(q3, 0),
                vgetq_lane_u64(q3, 1),
            ]
        }
    }

    #[derive(Clone, Copy, Default)]
    struct Desc {
        tenant_id: u16,
        rpc_seq: u64,
        rpc_tsc: u64,
    }

    const QUEUE_CAP: usize = 1024;
    const QUEUE_MASK: usize = QUEUE_CAP - 1;
    const FIFO_CAP: usize = 2048;
    const FIFO_MASK: usize = FIFO_CAP - 1;

    struct RingQ {
        head: usize,
        tail: usize,
        buf: Box<[Desc; QUEUE_CAP]>,
    }
    impl RingQ {
        fn new() -> Self {
            Self {
                head: 0,
                tail: 0,
                buf: vec![Desc::default(); QUEUE_CAP]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap_or_else(|_| unreachable!()),
            }
        }
        fn clear(&mut self) {
            self.head = 0;
            self.tail = 0;
        }
        #[inline(always)]
        fn is_empty(&self) -> bool {
            self.head == self.tail
        }
        #[inline(always)]
        fn len(&self) -> usize {
            self.tail.wrapping_sub(self.head)
        }
        #[inline(always)]
        fn push(&mut self, d: Desc) -> bool {
            if self.len() >= QUEUE_CAP {
                return false;
            }
            self.buf[self.tail & QUEUE_MASK] = d;
            self.tail = self.tail.wrapping_add(1);
            true
        }
        #[inline(always)]
        fn pop(&mut self) -> Option<Desc> {
            if self.is_empty() {
                return None;
            }
            let d = self.buf[self.head & QUEUE_MASK];
            self.head = self.head.wrapping_add(1);
            Some(d)
        }
    }

    struct FifoQ {
        head: usize,
        tail: usize,
        buf: Vec<Desc>,
    }
    impl FifoQ {
        fn new() -> Self {
            Self {
                head: 0,
                tail: 0,
                buf: vec![Desc::default(); FIFO_CAP],
            }
        }
        fn clear(&mut self) {
            self.head = 0;
            self.tail = 0;
        }
        #[inline(always)]
        fn len(&self) -> usize {
            self.tail.wrapping_sub(self.head)
        }
        #[inline(always)]
        fn push(&mut self, d: Desc) -> bool {
            if self.len() >= FIFO_CAP {
                return false;
            }
            self.buf[self.tail & FIFO_MASK] = d;
            self.tail = self.tail.wrapping_add(1);
            true
        }
        #[inline(always)]
        fn pop(&mut self) -> Option<Desc> {
            if self.head == self.tail {
                return None;
            }
            let d = self.buf[self.head & FIFO_MASK];
            self.head = self.head.wrapping_add(1);
            Some(d)
        }
    }

    /// Fixed-point Q40.24 Token Bucket rate limiter driven by ARM64 `cntvct_el0`.
    const TB_SHIFT: u32 = 24;
    const TB_ONE: u64 = 1u64 << TB_SHIFT;
    const TB_BURST_PKTS: u64 = 16;

    #[derive(Clone, Copy)]
    struct TokenBucket {
        enabled: bool,
        tokens: u64,
        burst_cap: u64,
        tokens_per_tick: u64,
        last_tick: u64,
        rate_kpps: u64,
    }
    impl TokenBucket {
        fn disabled(now: u64) -> Self {
            Self {
                enabled: false,
                tokens: TB_BURST_PKTS * TB_ONE,
                burst_cap: TB_BURST_PKTS * TB_ONE,
                tokens_per_tick: 0,
                last_tick: now,
                rate_kpps: 0,
            }
        }
        fn configure(&mut self, rate_kpps: u64, freq_hz: u64, now: u64) {
            self.rate_kpps = rate_kpps;
            self.last_tick = now;
            if rate_kpps == 0 {
                self.enabled = false;
                self.tokens_per_tick = 0;
                self.tokens = self.burst_cap;
            } else {
                self.enabled = true;
                let pps = (rate_kpps as u128) * 1000u128;
                let tpt = (pps << TB_SHIFT) / (freq_hz as u128);
                self.tokens_per_tick = tpt.max(1) as u64;
                self.tokens = self.burst_cap;
            }
        }
        #[inline(always)]
        fn refill_and_check(&mut self) -> bool {
            if !self.enabled {
                return true;
            }
            if self.tokens >= TB_ONE {
                return true;
            }
            let now = cntvct();
            let dt = now.wrapping_sub(self.last_tick);
            if dt > 0 {
                self.last_tick = now;
                let add = (dt as u128).saturating_mul(self.tokens_per_tick as u128);
                let next = (self.tokens as u128).saturating_add(add);
                self.tokens = if next > self.burst_cap as u128 {
                    self.burst_cap
                } else {
                    next as u64
                };
            }
            self.tokens >= TB_ONE
        }
        #[inline(always)]
        fn consume(&mut self) {
            if self.enabled {
                self.tokens = self.tokens.saturating_sub(TB_ONE);
            }
        }
    }

    struct TenantLeaf {
        q: RingQ,
        weight: u32,
        prod: u64,
        host_done: u64,
        credit_win: u64,
        limiter: TokenBucket,
    }
    impl TenantLeaf {
        fn new(weight: u32, credit_win: u64, now: u64) -> Self {
            Self {
                q: RingQ::new(),
                weight,
                prod: 0,
                host_done: 0,
                credit_win,
                limiter: TokenBucket::disabled(now),
            }
        }
        fn reset(&mut self, credit_win: u64, now: u64) {
            self.q.clear();
            self.prod = 0;
            self.host_done = 0;
            self.credit_win = credit_win;
            self.limiter.configure(0, 1, now);
        }
        #[inline(always)]
        fn has_credit(&self, enforce_per_tenant: bool) -> bool {
            if !enforce_per_tenant {
                true
            } else {
                self.prod.wrapping_sub(self.host_done) < self.credit_win
            }
        }
        #[inline(always)]
        fn is_eligible(&mut self, enforce_per_tenant: bool) -> bool {
            if self.q.is_empty() || !self.has_credit(enforce_per_tenant) {
                return false;
            }
            self.limiter.refill_and_check()
        }
        #[inline(always)]
        fn dequeue_checked(&mut self) -> Option<Desc> {
            let d = self.q.pop()?;
            self.limiter.consume();
            Some(d)
        }
    }

    /// Loom (NSDI'19) 2-level scheduling hierarchy:
    /// Root: StrictPriority(T0_RPC, BE_WRR)
    /// BE_WRR: Work-conserving WRR over [T1(w=3), T2(w=1), T3(w=1 + TokenBucket)]
    /// Each leaf additionally honors PushIO per-tenant credit eligibility.
    struct LoomTree {
        tenants: [TenantLeaf; NUM_TENANTS],
        be_children: [usize; 3],
        wrr_cursor: usize,
        wrr_rem: u32,
        freq_hz: u64,
    }
    impl LoomTree {
        fn new(freq_hz: u64) -> Self {
            let now = cntvct();
            Self {
                tenants: [
                    TenantLeaf::new(1, CREDIT_WIN_TENANT, now),
                    TenantLeaf::new(3, CREDIT_WIN_TENANT, now),
                    TenantLeaf::new(1, CREDIT_WIN_TENANT, now),
                    TenantLeaf::new(1, CREDIT_WIN_TENANT, now),
                ],
                be_children: [T1_BULK_HI, T2_BULK_LO, T3_NOISY],
                wrr_cursor: 0,
                wrr_rem: 3,
                freq_hz,
            }
        }
        fn reset(&mut self, rl3_kpps: u64, credit_win: u64) {
            let now = cntvct();
            for t in &mut self.tenants {
                t.reset(credit_win, now);
            }
            self.tenants[T3_NOISY]
                .limiter
                .configure(rl3_kpps, self.freq_hz, now);
            self.wrr_cursor = 0;
            self.wrr_rem = self.tenants[self.be_children[0]].weight;
        }
        #[inline(always)]
        fn set_t3_rate(&mut self, rl3_kpps: u64) {
            if self.tenants[T3_NOISY].limiter.rate_kpps != rl3_kpps {
                let now = cntvct();
                self.tenants[T3_NOISY]
                    .limiter
                    .configure(rl3_kpps, self.freq_hz, now);
            }
        }
        #[inline(always)]
        fn enqueue(&mut self, tid: usize, d: Desc) -> bool {
            self.tenants[tid].q.push(d)
        }
        #[inline(always)]
        fn dequeue(&mut self, enforce_per_tenant: bool) -> Option<Desc> {
            // Level 0 (Root Strict Priority): T0 high-priority RPC preempts BE subtree
            if !self.tenants[T0_RPC].q.is_empty()
                && self.tenants[T0_RPC].has_credit(enforce_per_tenant)
            {
                return self.tenants[T0_RPC].q.pop();
            }

            // Level 1 (Best-Effort WRR Subtree): work-conserving WRR (3:1:1) with
            // per-tenant credit backpressure and lazy cntvct_el0 TokenBucket on T3.
            for _ in 0..3 {
                let cur = self.wrr_cursor;
                let tid = self.be_children[cur];
                if self.tenants[tid].is_eligible(enforce_per_tenant) {
                    let d = self.tenants[tid].dequeue_checked();
                    self.wrr_rem = self.wrr_rem.saturating_sub(1);
                    if self.wrr_rem == 0 || !self.tenants[tid].has_credit(enforce_per_tenant) {
                        let next_cur = if cur == 2 { 0 } else { cur + 1 };
                        self.wrr_cursor = next_cur;
                        self.wrr_rem = self.tenants[self.be_children[next_cur]].weight;
                    }
                    return d;
                }
                let next_cur = if cur == 2 { 0 } else { cur + 1 };
                self.wrr_cursor = next_cur;
                self.wrr_rem = self.tenants[self.be_children[next_cur]].weight;
            }
            None
        }
    }

    fn bench_sched_ns(freq_hz: u64) -> (f64, f64, f64) {
        let freq = freq_hz as f64;
        const N: usize = 1_000_000;

        let mut fifo = FifoQ::new();
        let t0 = cntvct();
        for i in 0..N {
            let _ = fifo.push(Desc {
                tenant_id: ((i % 3) + 1) as u16,
                rpc_seq: i as u64,
                rpc_tsc: 0,
            });
            std::hint::black_box(fifo.pop());
        }
        let fifo_ns = (cntvct().wrapping_sub(t0) as f64) * 1e9 / (freq * N as f64);

        let mut loom = LoomTree::new(freq_hz);
        loom.reset(0, CREDIT_WIN_TENANT);
        for t in 1..4 {
            for _ in 0..64 {
                let _ = loom.enqueue(
                    t,
                    Desc {
                        tenant_id: t as u16,
                        rpc_seq: 0,
                        rpc_tsc: 0,
                    },
                );
            }
        }
        let t1 = cntvct();
        for i in 0..N {
            let d = loom.dequeue(true);
            if let Some(pkt) = d {
                let tid = pkt.tenant_id as usize;
                loom.tenants[tid].prod += 1;
                loom.tenants[tid].host_done = loom.tenants[tid].prod;
                if tid != T0_RPC {
                    let _ = loom.enqueue(tid, pkt);
                }
            }
            if (i & 31) == 0 {
                let _ = loom.enqueue(
                    T0_RPC,
                    Desc {
                        tenant_id: T0_RPC as u16,
                        rpc_seq: i as u64,
                        rpc_tsc: 0,
                    },
                );
            }
            std::hint::black_box(d);
        }
        let loom_wrr_ns = (cntvct().wrapping_sub(t1) as f64) * 1e9 / (freq * N as f64);

        loom.reset(2000, CREDIT_WIN_TENANT);
        for t in 1..4 {
            for _ in 0..64 {
                let _ = loom.enqueue(
                    t,
                    Desc {
                        tenant_id: t as u16,
                        rpc_seq: 0,
                        rpc_tsc: 0,
                    },
                );
            }
        }
        let t2 = cntvct();
        for i in 0..N {
            let d = loom.dequeue(true);
            if let Some(pkt) = d {
                let tid = pkt.tenant_id as usize;
                loom.tenants[tid].prod += 1;
                loom.tenants[tid].host_done = loom.tenants[tid].prod;
                if tid != T0_RPC {
                    let _ = loom.enqueue(tid, pkt);
                }
            }
            if (i & 31) == 0 {
                let _ = loom.enqueue(
                    T0_RPC,
                    Desc {
                        tenant_id: T0_RPC as u16,
                        rpc_seq: i as u64,
                        rpc_tsc: 0,
                    },
                );
            }
            std::hint::black_box(d);
        }
        let loom_full_ns = (cntvct().wrapping_sub(t2) as f64) * 1e9 / (freq * N as f64);
        (fifo_ns, loom_wrr_ns, loom_full_ns)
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

    fn virt_to_phys(va: usize) -> Result<u64, Box<dyn Error>> {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let f = File::open("/proc/self/pagemap")?;
        let mut buf = [0u8; 8];
        f.read_exact_at(&mut buf, ((va / page_size) * 8) as u64)?;
        let entry = u64::from_le_bytes(buf);
        if (entry & (1u64 << 63)) == 0 {
            return Err(format!("va {va:#x} not present in pagemap").into());
        }
        let pfn = entry & ((1u64 << 55) - 1);
        Ok(pfn * (page_size as u64) + (va % page_size) as u64)
    }

    fn init_eal() -> Result<(), Box<dyn Error>> {
        let raw: Vec<String> = std::env::args().collect();
        let split = raw.iter().position(|a| a == "--").unwrap_or(raw.len());
        let cstrings: Vec<CString> = raw[..split]
            .iter()
            .map(|s| CString::new(s.as_str()).unwrap())
            .collect();
        let mut ptrs: Vec<*mut c_char> =
            cstrings.iter().map(|c| c.as_ptr() as *mut c_char).collect();
        let rc = unsafe { ffi::rte_eal_init(ptrs.len() as i32, ptrs.as_mut_ptr()) };
        if rc < 0 {
            return Err(format!("rte_eal_init failed: {}", dpdk_err()).into());
        }
        Ok(())
    }

    fn collect_worker_lcores() -> Result<Vec<u32>, Box<dyn Error>> {
        let max = unsafe { ffi::dpdk_sys_max_lcore() };
        let mut lcores = Vec::new();
        let mut prev = u32::MAX;
        loop {
            let lc = unsafe { ffi::rte_get_next_lcore(prev, 1, 0) };
            if lc >= max {
                break;
            }
            lcores.push(lc);
            prev = lc;
            if lcores.len() >= MAX_CORES {
                break;
            }
        }
        if lcores.is_empty() {
            return Err("need at least 1 worker lcore".into());
        }
        Ok(lcores)
    }

    struct CoreSlot {
        out_ptr: AtomicU64,
        rl3_kpps: AtomicU64,
        in_run: AtomicBool,
        ready_ack: AtomicU64,
        sent_tenant: [AtomicU64; NUM_TENANTS],
        bar4_tear_retries: AtomicU64,
    }
    impl CoreSlot {
        fn new() -> Self {
            Self {
                out_ptr: AtomicU64::new(0),
                rl3_kpps: AtomicU64::new(0),
                in_run: AtomicBool::new(false),
                ready_ack: AtomicU64::new(0),
                sent_tenant: [
                    AtomicU64::new(0),
                    AtomicU64::new(0),
                    AtomicU64::new(0),
                    AtomicU64::new(0),
                ],
                bar4_tear_retries: AtomicU64::new(0),
            }
        }
    }

    struct Shared {
        nc_ptr: *mut u8,
        mode: AtomicU64,
        backlog: AtomicU64,
        active_cores: AtomicU64,
        batch_size: AtomicU64, // 1 = legacy per-pkt SplitMix+dmb, >=2 = fast_tag + batched dmb/BAR4
        active: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        cores: [CoreSlot; MAX_CORES],
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    struct WorkerArg {
        sh: Arc<Shared>,
        idx: usize,
    }

    #[inline(always)]
    unsafe fn emit_pkt_raw(dst: *mut u8, pkt: &RxPkt) {
        unsafe {
            let words = ptr::read(pkt as *const RxPkt as *const [u64; 8]);
            store64_gathered(dst, &words);
        }
    }

    unsafe extern "C" fn worker_main(arg: *mut std::os::raw::c_void) -> i32 {
        let wa = unsafe { &*(arg as *const WorkerArg) };
        let sh = wa.sh.clone();
        let idx = wa.idx;
        let slot_sh = &sh.cores[idx];
        let my_nc_ptr = unsafe { sh.nc_ptr.add(idx * BAR4_CORE_STRIDE) };

        let freq_hz = cntfrq();
        let mut fifo = FifoQ::new();
        let mut loom = LoomTree::new(freq_hz);
        let mut last_epoch = 0u64;

        while !sh.quit.load(Ordering::Relaxed) {
            let ep = sh.epoch.load(Ordering::Acquire);
            if ep != last_epoch {
                last_epoch = ep;
                slot_sh.ready_ack.store(ep, Ordering::Release);
            }
            if !sh.active.load(Ordering::Acquire) {
                std::hint::spin_loop();
                continue;
            }
            let n_active = sh.active_cores.load(Ordering::Relaxed) as usize;
            if idx >= n_active {
                std::hint::spin_loop();
                continue;
            }
            slot_sh.in_run.store(true, Ordering::Release);

            let mode = sh.mode.load(Ordering::Relaxed);
            let init_rl3 = slot_sh.rl3_kpps.load(Ordering::Relaxed);
            let target_backlog = (sh.backlog.load(Ordering::Relaxed) as usize).clamp(16, 512);
            let batch_sz = (sh.batch_size.load(Ordering::Relaxed) as usize).clamp(1, 16);
            let fast_mode = batch_sz > 1;
            let credit_win = if fast_mode {
                CREDIT_WIN_TENANT_MC
            } else {
                CREDIT_WIN_TENANT
            };
            let rx_base = slot_sh.out_ptr.load(Ordering::Acquire) as *mut u8;

            fifo.clear();
            loom.reset(init_rl3, credit_win);

            let mut shared_seq = 1u64;
            let mut shared_done = 0u64;
            let mut tenant_sent = [0u64; NUM_TENANTS];
            let mut last_rpc_seq = 0u64;
            let mut last_cell_seq = 0u64;
            let mut bar4_tears = 0u64;
            let mut rr_fill = T1_BULK_HI;
            let mut pending_wc = 0usize;
            let mut poll_cd = 0usize;

            if mode == MODE_FLAT_FIFO {
                for _ in 0..target_backlog {
                    let t = rr_fill;
                    rr_fill = if rr_fill == T3_NOISY {
                        T1_BULK_HI
                    } else {
                        rr_fill + 1
                    };
                    let _ = fifo.push(Desc {
                        tenant_id: t as u16,
                        rpc_seq: 0,
                        rpc_tsc: 0,
                    });
                }
            } else if mode == MODE_LOOM_PER_TENANT || mode == MODE_LOOM_SHARED_BP {
                let per_t = (target_backlog / 3).max(64);
                for t in T1_BULK_HI..=T3_NOISY {
                    for _ in 0..per_t {
                        let _ = loom.enqueue(
                            t,
                            Desc {
                                tenant_id: t as u16,
                                rpc_seq: 0,
                                rpc_tsc: 0,
                            },
                        );
                    }
                }
            }

            while sh.active.load(Ordering::Relaxed) && !sh.quit.load(Ordering::Relaxed) {
                // Poll BAR4 MT_NORMAL_NC CreditCell (every packet when batch=1, amortized when batch>1)
                if poll_cd == 0 {
                    poll_cd = batch_sz - 1;
                    let cr = unsafe { load_line_nc(my_nc_ptr) };
                    if cr[0] > last_cell_seq {
                        if cr[0] == cr[7]
                            && cr[6] == credit_tag(cr[0], cr[1], cr[2], cr[3], cr[4], cr[5])
                        {
                            last_cell_seq = cr[0];
                            let (d0, d1) = unpack_pair(cr[1]);
                            let (d2, d3) = unpack_pair(cr[2]);
                            if mode == MODE_FLAT_FIFO || mode == MODE_LOOM_SHARED_BP {
                                let sd = d0 as u64;
                                if sd > shared_done {
                                    shared_done = sd;
                                }
                            } else {
                                let ds = [d0 as u64, d1 as u64, d2 as u64, d3 as u64];
                                for t in 0..NUM_TENANTS {
                                    if ds[t] > loom.tenants[t].host_done {
                                        loom.tenants[t].host_done = ds[t];
                                    }
                                }
                            }
                            if mode == MODE_LOOM_PER_TENANT || mode == MODE_LOOM_SHARED_BP {
                                loom.set_t3_rate(cr[5]);
                            }
                            if cr[3] > last_rpc_seq {
                                last_rpc_seq = cr[3];
                                let d = Desc {
                                    tenant_id: T0_RPC as u16,
                                    rpc_seq: cr[3],
                                    rpc_tsc: cr[4],
                                };
                                if mode == MODE_UNLOADED {
                                    if loom.tenants[T0_RPC].has_credit(true) {
                                        let tseq = tenant_sent[T0_RPC] + 1;
                                        tenant_sent[T0_RPC] = tseq;
                                        loom.tenants[T0_RPC].prod = tseq;
                                        let slot = ((tseq - 1) as usize) & PER_TENANT_MASK;
                                        let tag = if fast_mode {
                                            fast_pkt_tag(tseq, T0_RPC as u64, tseq, d.rpc_seq)
                                        } else {
                                            pkt_tag(
                                                tseq,
                                                T0_RPC as u64,
                                                tseq,
                                                d.rpc_seq,
                                                d.rpc_tsc,
                                            )
                                        };
                                        let pkt = RxPkt {
                                            seq: tseq,
                                            tenant_id: T0_RPC as u64,
                                            tenant_seq: tseq,
                                            rpc_seq: d.rpc_seq,
                                            rpc_tsc: d.rpc_tsc,
                                            flags: FLAG_HIGH_PRIO_RPC,
                                            tag,
                                            tail_seq: tseq,
                                        };
                                        let dst = unsafe { rx_base.add(slot * 64) };
                                        unsafe { emit_pkt_raw(dst, &pkt) };
                                        dmb_oshst();
                                    }
                                    poll_cd = 0;
                                    continue;
                                } else if mode == MODE_FLAT_FIFO {
                                    let _ = fifo.push(d);
                                } else {
                                    let _ = loom.enqueue(T0_RPC, d);
                                }
                            }
                        } else {
                            bar4_tears += 1;
                        }
                    }
                } else {
                    poll_cd -= 1;
                }

                if mode == MODE_UNLOADED {
                    poll_cd = 0;
                    std::hint::spin_loop();
                    continue;
                }

                if mode == MODE_FLAT_FIFO {
                    if fifo.len() < target_backlog {
                        let t = rr_fill;
                        rr_fill = if rr_fill == T3_NOISY {
                            T1_BULK_HI
                        } else {
                            rr_fill + 1
                        };
                        let _ = fifo.push(Desc {
                            tenant_id: t as u16,
                            rpc_seq: 0,
                            rpc_tsc: 0,
                        });
                    }
                    if shared_seq - 1 - shared_done >= CREDIT_WIN_SHARED {
                        if pending_wc > 0 {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                        poll_cd = 0;
                        std::hint::spin_loop();
                        continue;
                    }
                    if let Some(d) = fifo.pop() {
                        let tid = d.tenant_id as usize;
                        let tseq = tenant_sent[tid] + 1;
                        tenant_sent[tid] = tseq;
                        let is_rpc = tid == T0_RPC;
                        let slot = ((shared_seq - 1) as usize) & SHARED_MASK;
                        let tag = if fast_mode {
                            fast_pkt_tag(shared_seq, tid as u64, tseq, d.rpc_seq)
                        } else {
                            pkt_tag(shared_seq, tid as u64, tseq, d.rpc_seq, d.rpc_tsc)
                        };
                        let pkt = RxPkt {
                            seq: shared_seq,
                            tenant_id: tid as u64,
                            tenant_seq: tseq,
                            rpc_seq: d.rpc_seq,
                            rpc_tsc: d.rpc_tsc,
                            flags: if is_rpc { FLAG_HIGH_PRIO_RPC } else { 0 },
                            tag,
                            tail_seq: shared_seq,
                        };
                        let dst = unsafe { rx_base.add(slot * 64) };
                        unsafe { emit_pkt_raw(dst, &pkt) };
                        shared_seq += 1;
                        pending_wc += 1;
                        if is_rpc || pending_wc >= batch_sz {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                    }
                } else if mode == MODE_LOOM_SHARED_BP {
                    if shared_seq - 1 - shared_done >= CREDIT_WIN_SHARED {
                        if pending_wc > 0 {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                        poll_cd = 0;
                        std::hint::spin_loop();
                        continue;
                    }
                    if let Some(d) = loom.dequeue(false) {
                        let tid = d.tenant_id as usize;
                        if tid != T0_RPC && loom.tenants[tid].q.len() < 64 {
                            let _ = loom.enqueue(
                                tid,
                                Desc {
                                    tenant_id: tid as u16,
                                    rpc_seq: 0,
                                    rpc_tsc: 0,
                                },
                            );
                        }
                        let tseq = tenant_sent[tid] + 1;
                        tenant_sent[tid] = tseq;
                        loom.tenants[tid].prod = tseq;
                        let is_rpc = tid == T0_RPC;
                        let slot = ((shared_seq - 1) as usize) & SHARED_MASK;
                        let tag = if fast_mode {
                            fast_pkt_tag(shared_seq, tid as u64, tseq, d.rpc_seq)
                        } else {
                            pkt_tag(shared_seq, tid as u64, tseq, d.rpc_seq, d.rpc_tsc)
                        };
                        let pkt = RxPkt {
                            seq: shared_seq,
                            tenant_id: tid as u64,
                            tenant_seq: tseq,
                            rpc_seq: d.rpc_seq,
                            rpc_tsc: d.rpc_tsc,
                            flags: if is_rpc { FLAG_HIGH_PRIO_RPC } else { 0 },
                            tag,
                            tail_seq: shared_seq,
                        };
                        let dst = unsafe { rx_base.add(slot * 64) };
                        unsafe { emit_pkt_raw(dst, &pkt) };
                        shared_seq += 1;
                        pending_wc += 1;
                        if is_rpc || pending_wc >= batch_sz {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                    } else {
                        if pending_wc > 0 {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                        poll_cd = 0;
                        std::hint::spin_loop();
                    }
                } else {
                    // MODE_LOOM_PER_TENANT: Full Loom hierarchy + PushIO per-tenant credit backpressure
                    if let Some(d) = loom.dequeue(true) {
                        let tid = d.tenant_id as usize;
                        if tid != T0_RPC && loom.tenants[tid].q.len() < 64 {
                            let _ = loom.enqueue(
                                tid,
                                Desc {
                                    tenant_id: tid as u16,
                                    rpc_seq: 0,
                                    rpc_tsc: 0,
                                },
                            );
                        }
                        let tseq = tenant_sent[tid] + 1;
                        tenant_sent[tid] = tseq;
                        loom.tenants[tid].prod = tseq;
                        let is_rpc = tid == T0_RPC;
                        let slot = ((tseq - 1) as usize) & PER_TENANT_MASK;
                        let tag = if fast_mode {
                            fast_pkt_tag(tseq, tid as u64, tseq, d.rpc_seq)
                        } else {
                            pkt_tag(tseq, tid as u64, tseq, d.rpc_seq, d.rpc_tsc)
                        };
                        let pkt = RxPkt {
                            seq: tseq,
                            tenant_id: tid as u64,
                            tenant_seq: tseq,
                            rpc_seq: d.rpc_seq,
                            rpc_tsc: d.rpc_tsc,
                            flags: if is_rpc { FLAG_HIGH_PRIO_RPC } else { 0 },
                            tag,
                            tail_seq: tseq,
                        };
                        let dst = unsafe { rx_base.add(tid * TENANT_RING_BYTES + slot * 64) };
                        unsafe { emit_pkt_raw(dst, &pkt) };
                        pending_wc += 1;
                        if is_rpc || pending_wc >= batch_sz {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                    } else {
                        if pending_wc > 0 {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                        poll_cd = 0;
                        std::hint::spin_loop();
                    }
                }
            }

            if pending_wc > 0 {
                dmb_oshst();
            }
            for t in 0..NUM_TENANTS {
                slot_sh.sent_tenant[t].store(tenant_sent[t], Ordering::Release);
            }
            slot_sh
                .bar4_tear_retries
                .store(bar4_tears, Ordering::Release);
            slot_sh.in_run.store(false, Ordering::Release);
        }
        0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        init_eal()?;
        let lcores = collect_worker_lcores()?;
        let n_workers = lcores.len();
        let freq_hz = cntfrq();

        let (fifo_ns, loom_wrr_ns, loom_full_ns) = bench_sched_ns(freq_hz);
        eprintln!(
            "mrv346_card: workers={n_workers} (lcores={lcores:?}), cntfrq={freq_hz} Hz, micro-bench ns/pkt: fifo={fifo_ns:.2}, loom_wrr={loom_wrr_ns:.2}, loom_full={loom_full_ns:.2}"
        );

        let mz_name = CString::new("mrv346_bar4_slot15")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(mz_name.as_ptr(), SLOT_BYTES, 0, SLOT_BYTES as u32)
        };
        if bar4_mz.is_null() {
            return Err(format!("BAR4 memzone reserve failed: {}", dpdk_err()).into());
        }
        let bar4_va = unsafe { ffi::dpdk_sys_memzone_addr(bar4_mz) as *mut u8 };
        unsafe { ptr::write_bytes(bar4_va, 0, SLOT_BYTES) };
        let bar4_pa = virt_to_phys(bar4_va as usize)?;

        let bar4_nc = Bar4NcMapping::open_and_map("/dev/bar4_mair", bar4_va, bar4_pa)?;
        let nc_ptr = bar4_nc.as_ptr();
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;

        // Claim dedicated PEM0 outbound WC regions (255..=255-(n_workers-1)), all restored on drop
        let mut out_wins: Vec<OutboundWindow> = Vec::with_capacity(n_workers);
        for c in 0..n_workers {
            out_wins.push(OutboundWindow::claim(255 - c, 0, 1, true)?);
        }

        let sh = Arc::new(Shared {
            nc_ptr,
            mode: AtomicU64::new(0),
            backlog: AtomicU64::new(256),
            active_cores: AtomicU64::new(1),
            batch_size: AtomicU64::new(1),
            active: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            cores: std::array::from_fn(|_| CoreSlot::new()),
        });

        let sh_sig = sh.clone();
        ctrlc::set_handler(move || {
            sh_sig.active.store(false, Ordering::Release);
            sh_sig.quit.store(true, Ordering::Release);
        })?;

        let mut arg_boxes: Vec<Box<WorkerArg>> = Vec::with_capacity(n_workers);
        for (idx, &lc) in lcores.iter().enumerate() {
            let b = Box::new(WorkerArg {
                sh: sh.clone(),
                idx,
            });
            let ptr_arg = &*b as *const WorkerArg as *mut std::os::raw::c_void;
            let rc = unsafe { ffi::rte_eal_remote_launch(Some(worker_main), ptr_arg, lc) };
            if rc != 0 {
                return Err(format!("remote_launch lcore {lc} failed: {rc}").into());
            }
            arg_boxes.push(b);
        }

        unsafe {
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, READY);
        }
        let lease_listener = TcpListener::bind("0.0.0.0:7526")?;
        let nonce_ref: &AtomicU64 = unsafe { &*(nc_ptr.add(NONCE_OFFSET) as *const AtomicU64) };
        let listener = TcpListener::bind(("0.0.0.0", CTRL_PORT))?;
        listener.set_nonblocking(true)?;
        eprintln!(
            "mrv346_card: ready (bar4_pa={bar4_pa:#x}, workers={n_workers}, ctrl=:{CTRL_PORT})"
        );

        let wait_all_stopped = |sh: &Shared, n: usize| {
            for c in 0..n {
                while sh.cores[c].in_run.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        };

        thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let lease_srv = lease::serve(scope, lease_listener, nonce_ref)?;
            while !sh.quit.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let mut line = String::new();
                        let mut reader = BufReader::new(stream.try_clone()?);
                        while reader.read_line(&mut line)? > 0 {
                            let parts: Vec<&str> = line.trim().split_whitespace().collect();
                            if parts.is_empty() {
                                line.clear();
                                continue;
                            }
                            match parts[0] {
                                "BENCH" => {
                                    writeln!(
                                        stream,
                                        "BENCH {fifo_ns:.3} {loom_wrr_ns:.3} {loom_full_ns:.3} {n_workers}"
                                    )?;
                                }
                                // START <host_iova> <mode> <rl3_total_kpps> <backlog> [num_cores=1] [batch=1]
                                "START" if parts.len() >= 5 => {
                                    let host_iova = u64::from_str_radix(
                                        parts[1].trim_start_matches("0x"),
                                        16,
                                    )
                                    .unwrap_or(0);
                                    let mode: u64 = parts[2].parse().unwrap_or(0);
                                    let rl3_total_kpps: u64 = parts[3].parse().unwrap_or(0);
                                    let backlog: u64 = parts[4].parse().unwrap_or(256);
                                    let req_cores: usize = parts
                                        .get(5)
                                        .and_then(|s| s.parse().ok())
                                        .unwrap_or(1)
                                        .clamp(1, n_workers);
                                    let batch_sz: u64 = parts
                                        .get(6)
                                        .and_then(|s| s.parse().ok())
                                        .unwrap_or(1)
                                        .clamp(1, 16);

                                    sh.active.store(false, Ordering::Release);
                                    wait_all_stopped(&sh, n_workers);
                                    unsafe {
                                        ptr::write_bytes(sh.nc_ptr, 0, MAX_CORES * BAR4_CORE_STRIDE)
                                    };

                                    for c in 0..req_cores {
                                        let slice_iova = host_iova + (c * CORE_SLICE_BYTES) as u64;
                                        let base_2g =
                                            slice_iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                        let region_off = (slice_iova
                                            & ((OUTBOUND_REGION_BYTES as u64) - 1))
                                            as usize;
                                        out_wins[c].retarget_range(
                                            base_2g,
                                            region_off,
                                            CORE_SLICE_BYTES,
                                        )?;
                                        sh.cores[c]
                                            .out_ptr
                                            .store(out_wins[c].as_ptr() as u64, Ordering::Release);
                                        let rl_c = if rl3_total_kpps == 0 {
                                            0
                                        } else {
                                            (rl3_total_kpps / (req_cores as u64))
                                                + if (c as u64)
                                                    < (rl3_total_kpps % (req_cores as u64))
                                                {
                                                    1
                                                } else {
                                                    0
                                                }
                                        };
                                        sh.cores[c].rl3_kpps.store(rl_c, Ordering::Release);
                                    }
                                    sh.mode.store(mode, Ordering::Release);
                                    sh.backlog.store(backlog, Ordering::Release);
                                    sh.active_cores.store(req_cores as u64, Ordering::Release);
                                    sh.batch_size.store(batch_sz, Ordering::Release);

                                    let ep = sh.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                                    for c in 0..n_workers {
                                        while sh.cores[c].ready_ack.load(Ordering::Acquire) < ep {
                                            std::hint::spin_loop();
                                        }
                                    }
                                    sh.active.store(true, Ordering::Release);
                                    writeln!(stream, "OK")?;
                                }
                                "STOP" => {
                                    sh.active.store(false, Ordering::Release);
                                    wait_all_stopped(&sh, n_workers);
                                    let n_act = sh.active_cores.load(Ordering::Acquire) as usize;
                                    for c in 0..n_act {
                                        let _ = out_wins[c].detach();
                                        sh.cores[c].out_ptr.store(0, Ordering::Release);
                                    }
                                    // Emit per-core sent counts in one line:
                                    // STATS <n_act> <c0_t0> <c0_t1> <c0_t2> <c0_t3> <c0_tears> ...
                                    let mut out = format!("STATS {n_act}");
                                    for c in 0..n_act {
                                        out.push_str(&format!(
                                            " {} {} {} {} {}",
                                            sh.cores[c].sent_tenant[0].load(Ordering::Acquire),
                                            sh.cores[c].sent_tenant[1].load(Ordering::Acquire),
                                            sh.cores[c].sent_tenant[2].load(Ordering::Acquire),
                                            sh.cores[c].sent_tenant[3].load(Ordering::Acquire),
                                            sh.cores[c].bar4_tear_retries.load(Ordering::Acquire),
                                        ));
                                    }
                                    writeln!(stream, "{out}")?;
                                }
                                "QUIT" => {
                                    sh.active.store(false, Ordering::Release);
                                    sh.quit.store(true, Ordering::Release);
                                    wait_all_stopped(&sh, n_workers);
                                    for c in 0..n_workers {
                                        let _ = out_wins[c].detach();
                                        sh.cores[c].out_ptr.store(0, Ordering::Release);
                                    }
                                    writeln!(stream, "BYE")?;
                                    break;
                                }
                                _ => writeln!(stream, "ERR")?,
                            }
                            line.clear();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            lease_srv.close();
            Ok(())
        })?;

        sh.active.store(false, Ordering::Release);
        sh.quit.store(true, Ordering::Release);
        for &lc in &lcores {
            unsafe { ffi::rte_eal_wait_lcore(lc) };
        }
        unsafe {
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
        }
        drop(arg_boxes);
        drop(out_wins);
        drop(_bar4_win);
        drop(bar4_nc);
        eprintln!(
            "mrv346_card: clean exit, BAR4 slot 15 and {n_workers} PEM0 regions restored."
        );
        Ok(())
    }
}
