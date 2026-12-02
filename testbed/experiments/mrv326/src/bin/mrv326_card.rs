//! MRV-326 CN106 card-side engine: BBQ (Bitmapped Bucket Queue) vs FIFO vs WRR
//! in CN106 ARM64 datapath with real per-packet scheduler cost measurement.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv326_card runs on the aarch64 CN106 card");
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
    use mrv326::{
        CTRL_PORT, FLAG_HIGH_PRIO_RPC, HOST_MZ_BYTES, MAX_BUCKETS, RX_MASK, RX_SLOTS, RxPkt,
        SLOT_BYTES, pkt_tag,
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

    #[derive(Clone, Copy, Default)]
    struct Desc {
        prio: u16,
        rpc_seq: u64,
        rpc_tsc: u64,
    }

    const BUCKET_CAP: usize = 1024;
    const BUCKET_MASK: usize = BUCKET_CAP - 1;
    const FIFO_CAP: usize = 2048;
    const FIFO_MASK: usize = FIFO_CAP - 1;

    struct Bucket {
        head: usize,
        tail: usize,
        buf: [Desc; BUCKET_CAP],
    }
    impl Bucket {
        fn new() -> Self {
            Self { head: 0, tail: 0, buf: [Desc::default(); BUCKET_CAP] }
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
            if self.len() >= BUCKET_CAP {
                return false;
            }
            self.buf[self.tail & BUCKET_MASK] = d;
            self.tail = self.tail.wrapping_add(1);
            true
        }
        #[inline(always)]
        fn pop(&mut self) -> Option<Desc> {
            if self.is_empty() {
                return None;
            }
            let d = self.buf[self.head & BUCKET_MASK];
            self.head = self.head.wrapping_add(1);
            Some(d)
        }
        fn clear(&mut self) {
            self.head = 0;
            self.tail = 0;
        }
    }

    /// Real BBQ (Bitmapped Bucket Queue, NSDI'24): 64 integer priority buckets with O(1) 64-bit bitmap lookup.
    struct Bbq {
        bitmap: u64,
        buckets: Vec<Bucket>,
        total: usize,
    }
    impl Bbq {
        fn new() -> Self {
            let mut buckets = Vec::with_capacity(MAX_BUCKETS);
            for _ in 0..MAX_BUCKETS {
                buckets.push(Bucket::new());
            }
            Self { bitmap: 0, buckets, total: 0 }
        }
        fn clear(&mut self) {
            self.bitmap = 0;
            self.total = 0;
            for b in &mut self.buckets {
                b.clear();
            }
        }
        #[inline(always)]
        fn enqueue(&mut self, prio: usize, d: Desc) -> bool {
            let p = prio & 63;
            if self.buckets[p].push(d) {
                self.bitmap |= 1u64 << p;
                self.total += 1;
                true
            } else {
                false
            }
        }
        #[inline(always)]
        fn dequeue_bbq(&mut self) -> Option<Desc> {
            if self.bitmap == 0 {
                return None;
            }
            let p = self.bitmap.trailing_zeros() as usize;
            let d = self.buckets[p].pop()?;
            self.total -= 1;
            if self.buckets[p].is_empty() {
                self.bitmap &= !(1u64 << p);
            }
            Some(d)
        }
        #[inline(always)]
        fn dequeue_wrr(&mut self, cursor: &mut usize, rem: &mut u32, num_buckets: usize) -> Option<Desc> {
            if self.bitmap == 0 {
                return None;
            }
            for _ in 0..num_buckets {
                let p = *cursor;
                if (self.bitmap & (1u64 << p)) != 0 {
                    let d = self.buckets[p].pop()?;
                    self.total -= 1;
                    if self.buckets[p].is_empty() {
                        self.bitmap &= !(1u64 << p);
                    }
                    *rem = rem.saturating_sub(1);
                    if *rem == 0 || self.buckets[p].is_empty() {
                        *cursor = (p + 1) % num_buckets;
                        *rem = if *cursor == 0 { 8 } else { 1 };
                    }
                    return Some(d);
                }
                *cursor = (p + 1) % num_buckets;
                *rem = if *cursor == 0 { 8 } else { 1 };
            }
            None
        }
    }

    struct FifoQ {
        head: usize,
        tail: usize,
        buf: Vec<Desc>,
    }
    impl FifoQ {
        fn new() -> Self {
            Self { head: 0, tail: 0, buf: vec![Desc::default(); FIFO_CAP] }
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

    fn bench_sched_ns() -> (f64, f64, f64) {
        let freq = cntfrq() as f64;
        const N: usize = 1_000_000;
        let mut fifo = FifoQ::new();
        let mut bbq = Bbq::new();

        // FIFO enq+deq
        let t0 = cntvct();
        for i in 0..N {
            let _ = fifo.push(Desc { prio: (i & 63) as u16, rpc_seq: i as u64, rpc_tsc: 0 });
            std::hint::black_box(fifo.pop());
        }
        let fifo_ns = (cntvct().wrapping_sub(t0) as f64) * 1e9 / (freq * N as f64);

        // WRR enq+deq across 64 buckets
        let mut cur = 0usize;
        let mut rem = 8u32;
        for b in 0..16 {
            let _ = bbq.enqueue(b, Desc { prio: b as u16, rpc_seq: 0, rpc_tsc: 0 });
        }
        let t1 = cntvct();
        for i in 0..N {
            let _ = bbq.enqueue((i & 15) as usize, Desc { prio: (i & 15) as u16, rpc_seq: i as u64, rpc_tsc: 0 });
            std::hint::black_box(bbq.dequeue_wrr(&mut cur, &mut rem, 16));
        }
        let wrr_ns = (cntvct().wrapping_sub(t1) as f64) * 1e9 / (freq * N as f64);
        bbq.clear();

        // BBQ enq+deq across 64 buckets
        for b in 1..16 {
            let _ = bbq.enqueue(b, Desc { prio: b as u16, rpc_seq: 0, rpc_tsc: 0 });
        }
        let t2 = cntvct();
        for i in 0..N {
            let _ = bbq.enqueue((i & 63) as usize, Desc { prio: (i & 63) as u16, rpc_seq: i as u64, rpc_tsc: 0 });
            std::hint::black_box(bbq.dequeue_bbq());
        }
        let bbq_ns = (cntvct().wrapping_sub(t2) as f64) * 1e9 / (freq * N as f64);
        (fifo_ns, wrr_ns, bbq_ns)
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
        let mut ptrs: Vec<*mut c_char> = cstrings.iter().map(|c| c.as_ptr() as *mut c_char).collect();
        let rc = unsafe { ffi::rte_eal_init(ptrs.len() as i32, ptrs.as_mut_ptr()) };
        if rc < 0 {
            return Err(format!("rte_eal_init failed: {}", dpdk_err()).into());
        }
        Ok(())
    }

    fn worker_lcore() -> Result<u32, Box<dyn Error>> {
        let lc = unsafe { ffi::rte_get_next_lcore(u32::MAX, 1, 0) };
        if lc >= unsafe { ffi::dpdk_sys_max_lcore() } {
            return Err("need at least 1 worker lcore".into());
        }
        Ok(lc)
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

    #[inline(always)]
    fn dmb_oshst() {
        unsafe { asm!("dmb oshst", options(nostack, preserves_flags)) };
    }

    struct Shared {
        nc_ptr: *mut u8,
        out_ptr: AtomicU64,
        sched_mode: AtomicU64, // 0=unloaded, 1=fifo, 2=wrr, 3=bbq
        buckets: AtomicU64,
        backlog: AtomicU64,
        active: AtomicBool,
        in_run: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        ready_ack: AtomicU64,
        sent_total: AtomicU64,
        sent_rpc: AtomicU64,
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    unsafe extern "C" fn worker_main(arg: *mut std::os::raw::c_void) -> i32 {
        let sh = unsafe { &*(arg as *const Arc<Shared>) }.clone();
        let mut fifo = FifoQ::new();
        let mut bbq = Bbq::new();
        let mut last_epoch = 0u64;

        while !sh.quit.load(Ordering::Relaxed) {
            let ep = sh.epoch.load(Ordering::Acquire);
            if ep != last_epoch {
                last_epoch = ep;
                sh.ready_ack.store(ep, Ordering::Release);
            }
            if !sh.active.load(Ordering::Acquire) {
                std::hint::spin_loop();
                continue;
            }
            sh.in_run.store(true, Ordering::Release);

            let sched = sh.sched_mode.load(Ordering::Relaxed);
            let nb = (sh.buckets.load(Ordering::Relaxed) as usize).clamp(4, MAX_BUCKETS);
            let target_backlog = (sh.backlog.load(Ordering::Relaxed) as usize).min(1024);
            let rx_base = sh.out_ptr.load(Ordering::Acquire) as *mut u8;

            fifo.clear();
            bbq.clear();

            let mut seq = 1u64;
            let mut rpc_sent = 0u64;
            let mut host_done = 0u64;
            let mut last_rpc_seq = 0u64;
            let mut bg_bucket = 1usize;
            let mut wrr_cur = 0usize;
            let mut wrr_rem = 8u32;

            // Pre-fill background backlog for loaded schedulers
            if sched != 0 && target_backlog > 0 {
                for _ in 0..target_backlog {
                    let b = bg_bucket;
                    bg_bucket = if bg_bucket + 1 >= nb { 1 } else { bg_bucket + 1 };
                    let d = Desc { prio: b as u16, rpc_seq: 0, rpc_tsc: 0 };
                    if sched == 1 {
                        let _ = fifo.push(d);
                    } else {
                        let _ = bbq.enqueue(b, d);
                    }
                }
            }

            while sh.active.load(Ordering::Relaxed) && !sh.quit.load(Ordering::Relaxed) {
                let cr = unsafe { load_line_nc(sh.nc_ptr) };
                if cr[0] == cr[7] && cr[0] > 0 {
                    if cr[1] > host_done {
                        host_done = cr[1];
                    }
                    if cr[2] > last_rpc_seq {
                        last_rpc_seq = cr[2];
                        let d = Desc { prio: 0, rpc_seq: cr[2], rpc_tsc: cr[3] };
                        if sched == 1 {
                            let _ = fifo.push(d);
                        } else if sched == 2 || sched == 3 {
                            let _ = bbq.enqueue(0, d);
                        } else {
                            // Unloaded immediate echo
                            let slot = ((seq - 1) as usize) & RX_MASK;
                            let pkt = RxPkt {
                                seq,
                                prio: 0,
                                rpc_seq: d.rpc_seq,
                                rpc_tsc: d.rpc_tsc,
                                flags: FLAG_HIGH_PRIO_RPC,
                                q_depth: 0,
                                tag: pkt_tag(seq, 0, d.rpc_seq),
                                tail_seq: seq,
                            };
                            let dst = unsafe { rx_base.add(slot * 64) };
                            unsafe {
                                let words = ptr::read(&pkt as *const RxPkt as *const [u64; 8]);
                                store64_gathered(dst, &words);
                            }
                            dmb_oshst();
                            seq += 1;
                            rpc_sent += 1;
                            continue;
                        }
                    }
                }

                if sched == 0 {
                    std::hint::spin_loop();
                    continue;
                }

                // Replenish saturating background traffic to maintain target_backlog
                let cur_q = if sched == 1 { fifo.len() } else { bbq.total };
                if cur_q < target_backlog {
                    let b = bg_bucket;
                    bg_bucket = if bg_bucket + 1 >= nb { 1 } else { bg_bucket + 1 };
                    let d = Desc { prio: b as u16, rpc_seq: 0, rpc_tsc: 0 };
                    if sched == 1 {
                        let _ = fifo.push(d);
                    } else {
                        let _ = bbq.enqueue(b, d);
                    }
                }

                if seq - 1 - host_done >= (RX_SLOTS as u64 - 64) {
                    std::hint::spin_loop();
                    continue;
                }

                let next = match sched {
                    1 => fifo.pop(),
                    2 => bbq.dequeue_wrr(&mut wrr_cur, &mut wrr_rem, nb),
                    _ => bbq.dequeue_bbq(),
                };
                if let Some(d) = next {
                    let is_rpc = d.rpc_seq != 0;
                    let slot = ((seq - 1) as usize) & RX_MASK;
                    let qd = if sched == 1 { fifo.len() } else { bbq.total } as u64;
                    let pkt = RxPkt {
                        seq,
                        prio: d.prio as u64,
                        rpc_seq: d.rpc_seq,
                        rpc_tsc: d.rpc_tsc,
                        flags: if is_rpc { FLAG_HIGH_PRIO_RPC } else { 0 },
                        q_depth: qd,
                        tag: pkt_tag(seq, d.prio as u64, d.rpc_seq),
                        tail_seq: seq,
                    };
                    let dst = unsafe { rx_base.add(slot * 64) };
                    unsafe {
                        let words = ptr::read(&pkt as *const RxPkt as *const [u64; 8]);
                        store64_gathered(dst, &words);
                    }
                    dmb_oshst();
                    seq += 1;
                    if is_rpc {
                        rpc_sent += 1;
                    }
                }
            }

            sh.sent_total.store(seq - 1, Ordering::Release);
            sh.sent_rpc.store(rpc_sent, Ordering::Release);
            sh.in_run.store(false, Ordering::Release);
        }
        0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        init_eal()?;
        let lc = worker_lcore()?;

        let (fifo_ns, wrr_ns, bbq_ns) = bench_sched_ns();
        eprintln!("mrv326_card: micro-bench enq+deq ns/pkt: fifo={fifo_ns:.2}, wrr={wrr_ns:.2}, bbq={bbq_ns:.2}");

        let mz_name = CString::new("mrv326_bar4_slot15")?;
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
        let mut out_win = OutboundWindow::claim(255, 0, 1, true)?;

        let sh = Arc::new(Shared {
            nc_ptr,
            out_ptr: AtomicU64::new(0),
            sched_mode: AtomicU64::new(0),
            buckets: AtomicU64::new(16),
            backlog: AtomicU64::new(256),
            active: AtomicBool::new(false),
            in_run: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            ready_ack: AtomicU64::new(0),
            sent_total: AtomicU64::new(0),
            sent_rpc: AtomicU64::new(0),
        });

        let sh_sig = sh.clone();
        ctrlc::set_handler(move || {
            sh_sig.active.store(false, Ordering::Release);
            sh_sig.quit.store(true, Ordering::Release);
        })?;

        let arg_box = Box::new(sh.clone());
        let rc = unsafe {
            ffi::rte_eal_remote_launch(
                Some(worker_main),
                &*arg_box as *const Arc<Shared> as *mut std::os::raw::c_void,
                lc,
            )
        };
        if rc != 0 {
            return Err(format!("remote_launch failed: {rc}").into());
        }

        unsafe {
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, READY);
        }
        let lease_listener = TcpListener::bind("0.0.0.0:7526")?;
        let nonce_ref: &AtomicU64 = unsafe { &*(nc_ptr.add(NONCE_OFFSET) as *const AtomicU64) };
        let listener = TcpListener::bind(("0.0.0.0", CTRL_PORT))?;
        listener.set_nonblocking(true)?;
        eprintln!("mrv326_card: ready (bar4_pa={bar4_pa:#x}, ctrl=:{CTRL_PORT})");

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
                                    writeln!(stream, "BENCH {fifo_ns:.3} {wrr_ns:.3} {bbq_ns:.3}")?;
                                }
                                "START" if parts.len() >= 5 => {
                                    let host_iova = u64::from_str_radix(
                                        parts[1].trim_start_matches("0x"),
                                        16,
                                    )
                                    .unwrap_or(0);
                                    let sched: u64 = parts[2].parse().unwrap_or(0);
                                    let buckets: u64 = parts[3].parse().unwrap_or(16);
                                    let backlog: u64 = parts[4].parse().unwrap_or(256);
                                    sh.active.store(false, Ordering::Release);
                                    while sh.in_run.load(Ordering::Acquire) {
                                        thread::sleep(Duration::from_millis(1));
                                    }
                                    unsafe { ptr::write_bytes(sh.nc_ptr, 0, 4096) };
                                    let base_2g = host_iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                    let region_off =
                                        (host_iova & ((OUTBOUND_REGION_BYTES as u64) - 1)) as usize;
                                    out_win.retarget_range(base_2g, region_off, HOST_MZ_BYTES)?;
                                    sh.out_ptr.store(out_win.as_ptr() as u64, Ordering::Release);
                                    sh.sched_mode.store(sched, Ordering::Release);
                                    sh.buckets.store(buckets, Ordering::Release);
                                    sh.backlog.store(backlog, Ordering::Release);
                                    let ep = sh.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                                    while sh.ready_ack.load(Ordering::Acquire) < ep {
                                        std::hint::spin_loop();
                                    }
                                    sh.active.store(true, Ordering::Release);
                                    writeln!(stream, "OK")?;
                                }
                                "STOP" => {
                                    sh.active.store(false, Ordering::Release);
                                    while sh.in_run.load(Ordering::Acquire) {
                                        thread::sleep(Duration::from_millis(1));
                                    }
                                    let _ = out_win.detach();
                                    sh.out_ptr.store(0, Ordering::Release);
                                    writeln!(
                                        stream,
                                        "STATS {} {}",
                                        sh.sent_total.load(Ordering::Acquire),
                                        sh.sent_rpc.load(Ordering::Acquire)
                                    )?;
                                }
                                "QUIT" => {
                                    sh.active.store(false, Ordering::Release);
                                    sh.quit.store(true, Ordering::Release);
                                    while sh.in_run.load(Ordering::Acquire) {
                                        thread::sleep(Duration::from_millis(1));
                                    }
                                    let _ = out_win.detach();
                                    sh.out_ptr.store(0, Ordering::Release);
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
        unsafe { ffi::rte_eal_wait_lcore(lc) };
        unsafe {
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
        }
        drop(arg_box);
        drop(out_win);
        drop(_bar4_win);
        drop(bar4_nc);
        eprintln!("mrv326_card: clean exit, BAR4 slot 15 and PEM0 regions restored.");
        Ok(())
    }
}
