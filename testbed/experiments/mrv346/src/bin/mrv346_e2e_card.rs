//! MRV-346 Real 100GbE End-to-End CN106 Card Engine:
//!   mercury CX-5 (100GbE 64 B UDP frames, dst_port 4000..4003)
//!     -> CN106 NIX0 (0002:02:00.0, 4 RSS RX/TX queues, private per-queue NPA Mempools)
//!     -> 2-level Loom Hierarchical Scheduler:
//!          Root: StrictPriority(T0 RPC, BE_Subtree)
//!          BE_Subtree: Optional Aggregate TokenBucket Cap + Work-Conserving WRR(3:1:1)
//!                      over [T1(w=3), T2(w=1), T3(w=1 + Leaf TokenBucket RL)]
//!     -> PushIO PEM0 WC per-tenant credit rings (or shared-ring ablation) into saturn host
//!     -> saturn host verifies & echoes T0 (rpc_seq, rpc_tsc) + per-tenant credits via BAR4 MOVDIR64B
//!     -> CN106 NIX0 TX returns T0 64 B Ethernet reply back over 100GbE to mercury CX-5!

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv346_e2e_card runs on the aarch64 CN106 card");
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
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::FileExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use dpdk::{Burst, Eal, Mempool, Port, RxQueue, TxQueue};
    use dpdk_sys as ffi;
    use mrv346::{
        BAR4_CORE_STRIDE, CORE_SLICE_BYTES, CREDIT_WIN_SHARED, CREDIT_WIN_TENANT_MC,
        E2E_BASE_UDP_PORT, E2E_CORES, E2E_CTRL_PORT, E2E_MAGIC_REP, E2E_MAGIC_REQ,
        E2E_RAW_PKT_BYTES, FLAG_HIGH_PRIO_RPC, MERCURY_MAC, MODE_FLAT_FIFO,
        MODE_LOOM_SHARED_BP, MODE_UNLOADED, NUM_TENANTS, PER_TENANT_MASK, RxPkt, SHARED_MASK,
        SLOT_BYTES, T0_MATCH_MAC, T0_RPC, T1_BULK_HI, T2_BULK_LO, T3_NOISY, TENANT_RING_BYTES,
        credit_tag, fast_pkt_tag, unpack_pair,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, store64_gathered};

    const ETH_RX_DESC: u16 = 4096;
    const ETH_TX_DESC: u16 = 1024;
    const RX_POOL_MBUFS: u32 = 8191;
    const TX_POOL_MBUFS: u32 = 2047;
    const ETH_MBUF_BUF_SIZE: u16 = 512;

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

    const QUEUE_CAP: usize = 512;
    const QUEUE_MASK: usize = QUEUE_CAP - 1;
    const FIFO_CAP: usize = 512;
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
        fn push(&mut self, d: Desc, max_len: usize) -> bool {
            if self.len() >= max_len {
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
        fn push(&mut self, d: Desc, max_len: usize) -> bool {
            if self.len() >= max_len {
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

    const TB_SHIFT: u32 = 24;
    const TB_ONE: u64 = 1u64 << TB_SHIFT;

    #[derive(Clone, Copy)]
    struct TokenBucket {
        enabled: bool,
        tokens: u64,
        burst_cap: u64,
        tokens_per_tick: u64,
        last_tick: u64,
    }
    impl TokenBucket {
        fn disabled(now: u64, burst_pkts: u64) -> Self {
            Self {
                enabled: false,
                tokens: burst_pkts * TB_ONE,
                burst_cap: burst_pkts * TB_ONE,
                tokens_per_tick: 0,
                last_tick: now,
            }
        }
        fn configure(&mut self, rate_kpps: u64, freq_hz: u64, now: u64, burst_pkts: u64) {
            self.burst_cap = burst_pkts * TB_ONE;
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
        fn check(&mut self) -> bool {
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
        fn new(weight: u32, now: u64) -> Self {
            Self {
                q: RingQ::new(),
                weight,
                prod: 0,
                host_done: 0,
                credit_win: CREDIT_WIN_TENANT_MC,
                limiter: TokenBucket::disabled(now, 16),
            }
        }
        fn reset(&mut self, now: u64) {
            self.q.clear();
            self.prod = 0;
            self.host_done = 0;
            self.credit_win = CREDIT_WIN_TENANT_MC;
            self.limiter.configure(0, 1, now, 16);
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
            self.limiter.check()
        }
    }

    /// 2-Level Loom Hierarchy:
    ///   Root (Strict Priority):
    ///     Prio 0: T0 High-Priority RPC (preempts BE subtree & bypasses BE aggregate cap)
    ///     Prio 1: BE Subtree (Optional Aggregate TokenBucket + Work-Conserving WRR 3:1:1)
    ///       - T1 (w=3), T2 (w=1), T3 (w=1 + Leaf TokenBucket)
    struct LoomTree {
        tenants: [TenantLeaf; NUM_TENANTS],
        be_limiter: TokenBucket,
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
                    TenantLeaf::new(1, now),
                    TenantLeaf::new(3, now),
                    TenantLeaf::new(1, now),
                    TenantLeaf::new(1, now),
                ],
                be_limiter: TokenBucket::disabled(now, 32),
                be_children: [T1_BULK_HI, T2_BULK_LO, T3_NOISY],
                wrr_cursor: 0,
                wrr_rem: 3,
                freq_hz,
            }
        }
        fn reset(&mut self, be_cap_kpps: u64, rl3_kpps: u64) {
            let now = cntvct();
            for t in &mut self.tenants {
                t.reset(now);
            }
            self.be_limiter
                .configure(be_cap_kpps, self.freq_hz, now, 32);
            self.tenants[T3_NOISY]
                .limiter
                .configure(rl3_kpps, self.freq_hz, now, 16);
            self.wrr_cursor = 0;
            self.wrr_rem = self.tenants[self.be_children[0]].weight;
        }
        #[inline(always)]
        fn enqueue(&mut self, tid: usize, d: Desc) -> bool {
            self.tenants[tid].q.push(d, 256)
        }
        #[inline(always)]
        fn dequeue(&mut self, enforce_per_tenant: bool) -> Option<Desc> {
            // Level 0: Strict Priority T0 RPC
            if !self.tenants[T0_RPC].q.is_empty()
                && self.tenants[T0_RPC].has_credit(enforce_per_tenant)
            {
                return self.tenants[T0_RPC].q.pop();
            }
            // Level 1: BE Subtree interior rate limiter + work-conserving WRR (3:1:1)
            if !self.be_limiter.check() {
                return None;
            }
            for _ in 0..3 {
                let cur = self.wrr_cursor;
                let tid = self.be_children[cur];
                if self.tenants[tid].is_eligible(enforce_per_tenant) {
                    let d = self.tenants[tid].q.pop()?;
                    self.tenants[tid].limiter.consume();
                    self.be_limiter.consume();
                    self.wrr_rem = self.wrr_rem.saturating_sub(1);
                    if self.wrr_rem == 0 || !self.tenants[tid].has_credit(enforce_per_tenant) {
                        let next_cur = if cur == 2 { 0 } else { cur + 1 };
                        self.wrr_cursor = next_cur;
                        self.wrr_rem = self.tenants[self.be_children[next_cur]].weight;
                    }
                    return Some(d);
                }
                let next_cur = if cur == 2 { 0 } else { cur + 1 };
                self.wrr_cursor = next_cur;
                self.wrr_rem = self.tenants[self.be_children[next_cur]].weight;
            }
            None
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

    struct CoreSlot {
        out_ptr: AtomicU64,
        be_cap_kpps: AtomicU64,
        rl3_kpps: AtomicU64,
        in_run: AtomicBool,
        ready_ack: AtomicU64,
        sent_tenant: [AtomicU64; NUM_TENANTS],
        nic_q_drop: [AtomicU64; NUM_TENANTS],
        eth_rx_pkts: AtomicU64,
        eth_tx_pkts: AtomicU64,
        bar4_tear_retries: AtomicU64,
    }
    impl CoreSlot {
        fn new() -> Self {
            Self {
                out_ptr: AtomicU64::new(0),
                be_cap_kpps: AtomicU64::new(0),
                rl3_kpps: AtomicU64::new(0),
                in_run: AtomicBool::new(false),
                ready_ack: AtomicU64::new(0),
                sent_tenant: std::array::from_fn(|_| AtomicU64::new(0)),
                nic_q_drop: std::array::from_fn(|_| AtomicU64::new(0)),
                eth_rx_pkts: AtomicU64::new(0),
                eth_tx_pkts: AtomicU64::new(0),
                bar4_tear_retries: AtomicU64::new(0),
            }
        }
    }

    struct Shared {
        nc_ptr: *mut u8,
        mode: AtomicU64,
        batch_size: AtomicU64,
        active: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        cores: [CoreSlot; E2E_CORES],
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    #[inline(always)]
    unsafe fn emit_pkt_raw(dst: *mut u8, pkt: &RxPkt) {
        unsafe {
            let words = ptr::read(pkt as *const RxPkt as *const [u64; 8]);
            store64_gathered(dst, &words);
        }
    }

    fn build_t0_reply_template() -> [u8; E2E_RAW_PKT_BYTES] {
        let mut f = [0u8; E2E_RAW_PKT_BYTES];
        f[0..6].copy_from_slice(&MERCURY_MAC);
        f[6..12].copy_from_slice(&T0_MATCH_MAC);
        f[12] = 0x08;
        f[13] = 0x00;
        // Minimal valid IPv4 header (20 B)
        f[14] = 0x45;
        f[16..18].copy_from_slice(&(46u16).to_be_bytes());
        f[22] = 64; // TTL
        f[23] = 17; // UDP
        f[26..30].copy_from_slice(&[10, 34, 6, 100]);
        f[30..34].copy_from_slice(&[10, 34, 6, 1]);
        // IPv4 header checksum
        let mut sum = 0u32;
        for i in (14..34).step_by(2) {
            sum += u16::from_be_bytes([f[i], f[i + 1]]) as u32;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        f[24..26].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        // UDP header (8 B)
        f[34..36].copy_from_slice(&E2E_BASE_UDP_PORT.to_be_bytes());
        f[36..38].copy_from_slice(&(14000u16).to_be_bytes());
        f[38..40].copy_from_slice(&(26u16).to_be_bytes());
        f[42..44].copy_from_slice(&E2E_MAGIC_REP.to_le_bytes());
        f
    }

    struct WorkerInput<'p, 'e> {
        rxq: RxQueue<'p, 'e>,
        txq: TxQueue<'p, 'e>,
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let raw_args: Vec<String> = std::env::args().collect();
        let (eal, _) = Eal::init(raw_args)?;
        let n_lcores = eal.lcores();
        if n_lcores != E2E_CORES {
            return Err(format!("expected {E2E_CORES} EAL lcores (-l 2-5), got {n_lcores}").into());
        }
        let freq_hz = cntfrq();

        // 1. Open physical 100GbE NIX0 (0002:02:00.0) with 4 private per-queue NPA RX pools + 4 TX queues
        let eth_id = Port::by_name(&eal, "0002:02:00.0")?;
        let eth_sock = Port::socket_of(&eal, eth_id);
        let mut rx_pools: Vec<Mempool<'_>> = Vec::with_capacity(E2E_CORES);
        let mut tx_pools: Vec<Mempool<'_>> = Vec::with_capacity(E2E_CORES);
        for q in 0..E2E_CORES {
            rx_pools.push(Mempool::new_with_buf_size(
                &eal,
                &format!("m346_rxp_{q}"),
                RX_POOL_MBUFS,
                ETH_MBUF_BUF_SIZE,
                eth_sock,
            )?);
            tx_pools.push(Mempool::new_with_buf_size(
                &eal,
                &format!("m346_txp_{q}"),
                TX_POOL_MBUFS,
                ETH_MBUF_BUF_SIZE,
                eth_sock,
            )?);
        }
        let rx_pool_refs: Vec<&Mempool<'_>> = rx_pools.iter().collect();
        let tx_offloads = unsafe { ffi::dpdk_sys_tx_offload_mbuf_fast_free() };
        let mut eth_port = Port::start_with_opts_rss_asym_per_queue_ex(
            &eal,
            eth_id,
            &rx_pool_refs,
            E2E_CORES as u16,
            ETH_RX_DESC,
            ETH_TX_DESC,
            Some(1500),
            true,
            tx_offloads,
            true,
            Some(100_000),
        )?;
        eth_port.promiscuous()?;
        let card_mac = eth_port.mac();
        let (eth_stats, mut eth_rxqs, mut eth_txqs) = eth_port.split_rx_tx_queues();
        let _ = eth_stats.stats_reset();

        // 2. BAR4 slot 15 MT_NORMAL_NC + 4 PEM0 outbound WC windows (255..=252)
        let mz_name = CString::new("mrv346_e2e_bar4")?;
        let bar4_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(mz_name.as_ptr(), SLOT_BYTES, 0, SLOT_BYTES as u32)
        };
        if bar4_mz.is_null() {
            return Err("BAR4 memzone reserve failed".into());
        }
        let bar4_va = unsafe { ffi::dpdk_sys_memzone_addr(bar4_mz) as *mut u8 };
        unsafe { ptr::write_bytes(bar4_va, 0, SLOT_BYTES) };
        let bar4_pa = virt_to_phys(bar4_va as usize)?;
        let bar4_nc = Bar4NcMapping::open_and_map("/dev/bar4_mair", bar4_va, bar4_pa)?;
        let nc_ptr = bar4_nc.as_ptr();
        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;

        let mut out_wins: Vec<OutboundWindow> = Vec::with_capacity(E2E_CORES);
        for c in 0..E2E_CORES {
            out_wins.push(OutboundWindow::claim(255 - c, 0, 1, true)?);
        }

        let sh = Arc::new(Shared {
            nc_ptr,
            mode: AtomicU64::new(0),
            batch_size: AtomicU64::new(8),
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

        unsafe {
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, READY);
        }
        let lease_listener = TcpListener::bind("0.0.0.0:7526")?;
        let nonce_ref: &AtomicU64 = unsafe { &*(nc_ptr.add(NONCE_OFFSET) as *const AtomicU64) };
        let ctrl_listener = TcpListener::bind(("0.0.0.0", E2E_CTRL_PORT))?;
        ctrl_listener.set_nonblocking(true)?;

        let mut inputs: Vec<WorkerInput<'_, '_>> = Vec::with_capacity(E2E_CORES);
        for _ in 0..E2E_CORES {
            inputs.push(WorkerInput {
                rxq: eth_rxqs.remove(0),
                txq: eth_txqs.remove(0),
            });
        }

        eprintln!(
            "mrv346_e2e_card: ready (eth0 mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, cores={E2E_CORES}, bar4_pa={bar4_pa:#x}, ctrl=:{E2E_CTRL_PORT})",
            card_mac[0], card_mac[1], card_mac[2], card_mac[3], card_mac[4], card_mac[5]
        );

        let tx_pools_ref = &tx_pools;
        let sh_ctrl = sh.clone();
        let eth_stats_ref = &eth_stats;

        thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let lease_srv = lease::serve(scope, lease_listener, nonce_ref)?;

            // Control TCP server on OS thread (off data cores)
            let ctrl_handle = scope.spawn(move || -> Result<(), String> {
                let mut wins = out_wins;
                let wait_all_stopped = |sh: &Shared| {
                    for c in 0..E2E_CORES {
                        while sh.cores[c].in_run.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                };
                while !sh_ctrl.quit.load(Ordering::Relaxed) {
                    match ctrl_listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut line = String::new();
                            let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
                            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                                let parts: Vec<&str> = line.trim().split_whitespace().collect();
                                if parts.is_empty() {
                                    line.clear();
                                    continue;
                                }
                                match parts[0] {
                                    // START <host_iova> <mode> <be_cap_total_kpps> <rl3_total_kpps> <batch>
                                    "START" if parts.len() >= 6 => {
                                        let host_iova = u64::from_str_radix(
                                            parts[1].trim_start_matches("0x"),
                                            16,
                                        )
                                        .unwrap_or(0);
                                        let mode: u64 = parts[2].parse().unwrap_or(0);
                                        let be_cap_total: u64 = parts[3].parse().unwrap_or(0);
                                        let rl3_total: u64 = parts[4].parse().unwrap_or(0);
                                        let batch_sz: u64 = parts[5].parse().unwrap_or(8).clamp(1, 16);

                                        sh_ctrl.active.store(false, Ordering::Release);
                                        wait_all_stopped(&sh_ctrl);
                                        let _ = eth_stats_ref.stats_reset();
                                        unsafe {
                                            ptr::write_bytes(
                                                sh_ctrl.nc_ptr,
                                                0,
                                                E2E_CORES * BAR4_CORE_STRIDE,
                                            )
                                        };
                                        for c in 0..E2E_CORES {
                                            let slice_iova =
                                                host_iova + (c * CORE_SLICE_BYTES) as u64;
                                            let base_2g = slice_iova
                                                & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                            let region_off = (slice_iova
                                                & ((OUTBOUND_REGION_BYTES as u64) - 1))
                                                as usize;
                                            wins[c]
                                                .retarget_range(
                                                    base_2g,
                                                    region_off,
                                                    CORE_SLICE_BYTES,
                                                )
                                                .map_err(|e| format!("retarget c={c}: {e}"))?;
                                            sh_ctrl.cores[c].out_ptr.store(
                                                wins[c].as_ptr() as u64,
                                                Ordering::Release,
                                            );
                                            let be_c = if be_cap_total == 0 {
                                                0
                                            } else {
                                                (be_cap_total / E2E_CORES as u64)
                                                    + if (c as u64)
                                                        < (be_cap_total % E2E_CORES as u64)
                                                    {
                                                        1
                                                    } else {
                                                        0
                                                    }
                                            };
                                            let rl_c = if rl3_total == 0 {
                                                0
                                            } else {
                                                (rl3_total / E2E_CORES as u64)
                                                    + if (c as u64) < (rl3_total % E2E_CORES as u64)
                                                    {
                                                        1
                                                    } else {
                                                        0
                                                    }
                                            };
                                            sh_ctrl.cores[c]
                                                .be_cap_kpps
                                                .store(be_c, Ordering::Release);
                                            sh_ctrl.cores[c]
                                                .rl3_kpps
                                                .store(rl_c, Ordering::Release);
                                        }
                                        sh_ctrl.mode.store(mode, Ordering::Release);
                                        sh_ctrl.batch_size.store(batch_sz, Ordering::Release);
                                        let ep = sh_ctrl.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                                        for c in 0..E2E_CORES {
                                            while sh_ctrl.cores[c].ready_ack.load(Ordering::Acquire)
                                                < ep
                                            {
                                                std::hint::spin_loop();
                                            }
                                        }
                                        sh_ctrl.active.store(true, Ordering::Release);
                                        let _ = writeln!(stream, "OK");
                                    }
                                    "STOP" => {
                                        sh_ctrl.active.store(false, Ordering::Release);
                                        wait_all_stopped(&sh_ctrl);
                                        for c in 0..E2E_CORES {
                                            let _ = wins[c].detach();
                                            sh_ctrl.cores[c].out_ptr.store(0, Ordering::Release);
                                        }
                                        let est = eth_stats_ref.stats().ok();
                                        let imissed = est.as_ref().map(|s| s.imissed).unwrap_or(0);
                                        let ierrors = est.as_ref().map(|s| s.ierrors).unwrap_or(0);
                                        let oerrors = est.as_ref().map(|s| s.oerrors).unwrap_or(0);
                                        let mut rx_sum = 0u64;
                                        let mut tx_sum = 0u64;
                                        let mut qdrop = [0u64; NUM_TENANTS];
                                        for c in 0..E2E_CORES {
                                            rx_sum += sh_ctrl.cores[c]
                                                .eth_rx_pkts
                                                .load(Ordering::Acquire);
                                            tx_sum += sh_ctrl.cores[c]
                                                .eth_tx_pkts
                                                .load(Ordering::Acquire);
                                            for t in 0..NUM_TENANTS {
                                                qdrop[t] += sh_ctrl.cores[c].nic_q_drop[t]
                                                    .load(Ordering::Acquire);
                                            }
                                        }
                                        // STATS <cores> <imissed> <ierrors> <oerrors> <eth_rx> <eth_tx> <qd0..3> <c0_s0..3_tears>...
                                        let mut out = format!(
                                            "STATS {E2E_CORES} {imissed} {ierrors} {oerrors} {rx_sum} {tx_sum} {} {} {} {}",
                                            qdrop[0], qdrop[1], qdrop[2], qdrop[3]
                                        );
                                        for c in 0..E2E_CORES {
                                            out.push_str(&format!(
                                                " {} {} {} {} {}",
                                                sh_ctrl.cores[c].sent_tenant[0]
                                                    .load(Ordering::Acquire),
                                                sh_ctrl.cores[c].sent_tenant[1]
                                                    .load(Ordering::Acquire),
                                                sh_ctrl.cores[c].sent_tenant[2]
                                                    .load(Ordering::Acquire),
                                                sh_ctrl.cores[c].sent_tenant[3]
                                                    .load(Ordering::Acquire),
                                                sh_ctrl.cores[c]
                                                    .bar4_tear_retries
                                                    .load(Ordering::Acquire),
                                            ));
                                        }
                                        let _ = writeln!(stream, "{out}");
                                    }
                                    "QUIT" => {
                                        sh_ctrl.active.store(false, Ordering::Release);
                                        sh_ctrl.quit.store(true, Ordering::Release);
                                        wait_all_stopped(&sh_ctrl);
                                        for c in 0..E2E_CORES {
                                            let _ = wins[c].detach();
                                            sh_ctrl.cores[c].out_ptr.store(0, Ordering::Release);
                                        }
                                        let _ = writeln!(stream, "BYE");
                                        break;
                                    }
                                    _ => {
                                        let _ = writeln!(stream, "ERR");
                                    }
                                }
                                line.clear();
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(e) => return Err(e.to_string()),
                    }
                }
                drop(wins);
                Ok(())
            });

            // Data workers on all 4 EAL lcores (2, 3, 4, 5)
            let sh_w = sh.clone();
            eal.on_each_lcore(inputs, move |idx, mut inp| {
                let slot_sh = &sh_w.cores[idx];
                let my_nc_ptr = unsafe { sh_w.nc_ptr.add(idx * BAR4_CORE_STRIDE) };
                let tx_pool = &tx_pools_ref[idx];
                let reply_tmpl = build_t0_reply_template();

                let mut rx_burst = Burst::<32>::new();
                let mut tx_burst = Burst::<16>::new();
                let mut fifo = FifoQ::new();
                let mut loom = LoomTree::new(freq_hz);
                let mut fifo_limiter = TokenBucket::disabled(cntvct(), 32);
                let mut last_epoch = 0u64;

                while !sh_w.quit.load(Ordering::Relaxed) {
                    let ep = sh_w.epoch.load(Ordering::Acquire);
                    if ep != last_epoch {
                        last_epoch = ep;
                        // Drain stale wire packets between runs
                        while inp.rxq.rx(&mut rx_burst) > 0 {
                            rx_burst.clear();
                        }
                        slot_sh.ready_ack.store(ep, Ordering::Release);
                    }
                    if !sh_w.active.load(Ordering::Acquire) {
                        // Keep draining stale wire packets while idle
                        if inp.rxq.rx(&mut rx_burst) > 0 {
                            rx_burst.clear();
                        }
                        std::hint::spin_loop();
                        continue;
                    }
                    slot_sh.in_run.store(true, Ordering::Release);

                    let mode = sh_w.mode.load(Ordering::Relaxed);
                    let be_cap = slot_sh.be_cap_kpps.load(Ordering::Relaxed);
                    let rl3 = slot_sh.rl3_kpps.load(Ordering::Relaxed);
                    let batch_sz = (sh_w.batch_size.load(Ordering::Relaxed) as usize).clamp(1, 16);
                    let rx_base = slot_sh.out_ptr.load(Ordering::Acquire) as *mut u8;

                    fifo.clear();
                    loom.reset(be_cap, rl3);
                    fifo_limiter.configure(be_cap, freq_hz, cntvct(), 32);

                    let mut shared_seq = 1u64;
                    let mut shared_done = 0u64;
                    let mut tenant_sent = [0u64; NUM_TENANTS];
                    let mut nic_drops = [0u64; NUM_TENANTS];
                    let mut eth_rx_cnt = 0u64;
                    let mut eth_tx_cnt = 0u64;
                    let mut last_cell_seq = 0u64;
                    let mut last_reply_rpc_seq = 0u64;
                    let mut bar4_tears = 0u64;
                    let mut pending_wc = 0usize;

                    while sh_w.active.load(Ordering::Relaxed) && !sh_w.quit.load(Ordering::Relaxed) {
                        // 1. Drain arriving 100GbE frames from NIX0 RX queue into Loom/FIFO
                        let n_rx = inp.rxq.rx(&mut rx_burst);
                        if n_rx > 0 {
                            eth_rx_cnt += n_rx as u64;
                            for pkt in rx_burst.as_slice() {
                                let f = pkt.data();
                                if f.len() < E2E_RAW_PKT_BYTES
                                    || f[12] != 0x08
                                    || f[13] != 0x00
                                    || f[23] != 17
                                {
                                    continue;
                                }
                                let magic = u16::from_le_bytes([f[42], f[43]]);
                                if magic != E2E_MAGIC_REQ {
                                    continue;
                                }
                                let dport = u16::from_be_bytes([f[36], f[37]]);
                                let tid = dport.wrapping_sub(E2E_BASE_UDP_PORT) as usize;
                                if tid >= NUM_TENANTS {
                                    continue;
                                }
                                let wseq = u64::from_le_bytes(f[44..52].try_into().unwrap());
                                let wtsc = u64::from_le_bytes(f[52..60].try_into().unwrap());
                                let d = Desc {
                                    tenant_id: tid as u16,
                                    rpc_seq: if tid == T0_RPC { wseq } else { 0 },
                                    rpc_tsc: if tid == T0_RPC { wtsc } else { 0 },
                                };
                                if mode == MODE_UNLOADED {
                                    if tid == T0_RPC {
                                        let _ = loom.enqueue(T0_RPC, d);
                                    }
                                } else if mode == MODE_FLAT_FIFO {
                                    // Reserve top 16 slots of 256-deep FIFO for T0 so T0 experiences
                                    // real 240-pkt FIFO queueing delay without being dropped
                                    let cap = if tid == T0_RPC { 256 } else { 240 };
                                    if !fifo.push(d, cap) {
                                        nic_drops[tid] += 1;
                                    }
                                } else if !loom.enqueue(tid, d) {
                                    nic_drops[tid] += 1;
                                }
                            }
                            rx_burst.clear();
                        }

                        // 2. Poll BAR4 MT_NORMAL_NC CreditCell from saturn host & send T0 E2E replies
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
                                // Host echoed T0 RPC -> transmit 64 B Ethernet reply back over 100GbE to mercury!
                                if cr[3] > last_reply_rpc_seq {
                                    last_reply_rpc_seq = cr[3];
                                    if let Some(mut m) = tx_pool.alloc() {
                                        if let Some(buf) = m.append(E2E_RAW_PKT_BYTES as u16) {
                                            buf.copy_from_slice(&reply_tmpl);
                                            buf[44..52].copy_from_slice(&cr[3].to_le_bytes());
                                            buf[52..60].copy_from_slice(&cr[4].to_le_bytes());
                                            let _ = tx_burst.push(m);
                                            let sent = inp.txq.tx(&mut tx_burst);
                                            eth_tx_cnt += sent as u64;
                                            tx_burst.clear();
                                        }
                                    }
                                }
                            } else {
                                bar4_tears += 1;
                            }
                        }

                        // 3. Dequeue up to 16 packets from Loom/FIFO and PushIO over PEM0 WC to saturn host
                        for _ in 0..16 {
                            if mode == MODE_UNLOADED {
                                if let Some(d) = loom.tenants[T0_RPC].q.pop() {
                                    let tseq = tenant_sent[T0_RPC] + 1;
                                    tenant_sent[T0_RPC] = tseq;
                                    loom.tenants[T0_RPC].prod = tseq;
                                    let slot = ((tseq - 1) as usize) & PER_TENANT_MASK;
                                    let pkt = RxPkt {
                                        seq: tseq,
                                        tenant_id: T0_RPC as u64,
                                        tenant_seq: tseq,
                                        rpc_seq: d.rpc_seq,
                                        rpc_tsc: d.rpc_tsc,
                                        flags: FLAG_HIGH_PRIO_RPC,
                                        tag: fast_pkt_tag(tseq, T0_RPC as u64, tseq, d.rpc_seq),
                                        tail_seq: tseq,
                                    };
                                    let dst = unsafe { rx_base.add(slot * 64) };
                                    unsafe { emit_pkt_raw(dst, &pkt) };
                                    dmb_oshst();
                                } else {
                                    break;
                                }
                            } else if mode == MODE_FLAT_FIFO {
                                if shared_seq - 1 - shared_done >= CREDIT_WIN_SHARED
                                    || !fifo_limiter.check()
                                {
                                    break;
                                }
                                if let Some(d) = fifo.pop() {
                                    fifo_limiter.consume();
                                    let tid = d.tenant_id as usize;
                                    let tseq = tenant_sent[tid] + 1;
                                    tenant_sent[tid] = tseq;
                                    let is_rpc = tid == T0_RPC;
                                    let slot = ((shared_seq - 1) as usize) & SHARED_MASK;
                                    let pkt = RxPkt {
                                        seq: shared_seq,
                                        tenant_id: tid as u64,
                                        tenant_seq: tseq,
                                        rpc_seq: d.rpc_seq,
                                        rpc_tsc: d.rpc_tsc,
                                        flags: if is_rpc { FLAG_HIGH_PRIO_RPC } else { 0 },
                                        tag: fast_pkt_tag(shared_seq, tid as u64, tseq, d.rpc_seq),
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
                                    break;
                                }
                            } else if mode == MODE_LOOM_SHARED_BP {
                                if shared_seq - 1 - shared_done >= CREDIT_WIN_SHARED {
                                    break;
                                }
                                if let Some(d) = loom.dequeue(false) {
                                    let tid = d.tenant_id as usize;
                                    let tseq = tenant_sent[tid] + 1;
                                    tenant_sent[tid] = tseq;
                                    loom.tenants[tid].prod = tseq;
                                    let is_rpc = tid == T0_RPC;
                                    let slot = ((shared_seq - 1) as usize) & SHARED_MASK;
                                    let pkt = RxPkt {
                                        seq: shared_seq,
                                        tenant_id: tid as u64,
                                        tenant_seq: tseq,
                                        rpc_seq: d.rpc_seq,
                                        rpc_tsc: d.rpc_tsc,
                                        flags: if is_rpc { FLAG_HIGH_PRIO_RPC } else { 0 },
                                        tag: fast_pkt_tag(shared_seq, tid as u64, tseq, d.rpc_seq),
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
                                    break;
                                }
                            } else {
                                // MODE_LOOM_PER_TENANT
                                if let Some(d) = loom.dequeue(true) {
                                    let tid = d.tenant_id as usize;
                                    let tseq = tenant_sent[tid] + 1;
                                    tenant_sent[tid] = tseq;
                                    loom.tenants[tid].prod = tseq;
                                    let is_rpc = tid == T0_RPC;
                                    let slot = ((tseq - 1) as usize) & PER_TENANT_MASK;
                                    let pkt = RxPkt {
                                        seq: tseq,
                                        tenant_id: tid as u64,
                                        tenant_seq: tseq,
                                        rpc_seq: d.rpc_seq,
                                        rpc_tsc: d.rpc_tsc,
                                        flags: if is_rpc { FLAG_HIGH_PRIO_RPC } else { 0 },
                                        tag: fast_pkt_tag(tseq, tid as u64, tseq, d.rpc_seq),
                                        tail_seq: tseq,
                                    };
                                    let dst =
                                        unsafe { rx_base.add(tid * TENANT_RING_BYTES + slot * 64) };
                                    unsafe { emit_pkt_raw(dst, &pkt) };
                                    pending_wc += 1;
                                    if is_rpc || pending_wc >= batch_sz {
                                        dmb_oshst();
                                        pending_wc = 0;
                                    }
                                } else {
                                    break;
                                }
                            }
                        }
                        if pending_wc > 0 {
                            dmb_oshst();
                            pending_wc = 0;
                        }
                    }

                    if pending_wc > 0 {
                        dmb_oshst();
                    }
                    for t in 0..NUM_TENANTS {
                        slot_sh.sent_tenant[t].store(tenant_sent[t], Ordering::Release);
                        slot_sh.nic_q_drop[t].store(nic_drops[t], Ordering::Release);
                    }
                    slot_sh.eth_rx_pkts.store(eth_rx_cnt, Ordering::Release);
                    slot_sh.eth_tx_pkts.store(eth_tx_cnt, Ordering::Release);
                    slot_sh
                        .bar4_tear_retries
                        .store(bar4_tears, Ordering::Release);
                    slot_sh.in_run.store(false, Ordering::Release);
                }
            });

            ctrl_handle.join().unwrap()?;
            lease_srv.close();
            Ok(())
        })?;

        unsafe {
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
        }
        drop(_bar4_win);
        drop(bar4_nc);
        drop(eth_port);
        eprintln!("mrv346_e2e_card: clean exit, BAR4 slot 15 and PEM0 regions restored.");
        Ok(())
    }
}
