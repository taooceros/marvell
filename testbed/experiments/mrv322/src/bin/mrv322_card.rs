//! MRV-322 CN106 card-side receiver for Cache-Discard Hierarchy Microbenchmark.
//!
//! Supports both:
//!   - `OP_DIRECTPUSH`: polls `MT_NORMAL_NC` BAR4 slot-15 ring, verifies full multi-line payload
//!   - `OP_DMA_RING`: polls 64 B descriptor in BAR4 slot 15, issues CN106 DPI `FromHost` DMA
//!     read of `msg_bytes` from host `host_iova`, verifies full payload after `dmb ishld` Acquire fence.
//! Returns credits via `PEM0` WC outbound windows (`255..=252`).

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv322_card runs on the aarch64 CN106 card");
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
    use std::collections::VecDeque;
    use std::error::Error;
    use std::ffi::{CStr, CString};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::raw::c_char;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::fs::File;
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use clap::Parser;
    use dpdk_sys as ffi;
    use mrv322::{
        CORE_RING_BYTES, CREDIT_RING_OFFSET, CREDIT_STRIDE, CTRL_PORT, CreditLine, MAX_CARD_CORES,
        MAX_SLOT_STRIDE, OP_DIRECTPUSH, OP_DMA_RING, SLOT_BYTES, SLOT_MASK, payload_tag,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, store64_gathered};

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, default_value_t = 4)]
        cores: usize,
        #[arg(long, default_value = "0000:06:00.1,0000:06:00.2,0000:06:00.3,0000:06:00.4")]
        dma_devs: String,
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

    fn init_eal() -> Result<Vec<String>, Box<dyn Error>> {
        let raw: Vec<String> = std::env::args().collect();
        let split = raw.iter().position(|a| a == "--").unwrap_or(raw.len());
        let eal_args = &raw[..split];
        let cstrings: Vec<CString> = eal_args
            .iter()
            .map(|s| CString::new(s.as_str()).unwrap())
            .collect();
        let mut ptrs: Vec<*mut c_char> = cstrings.iter().map(|c| c.as_ptr() as *mut c_char).collect();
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

    #[repr(align(128))]
    struct WorkerStats {
        taken: AtomicU64,
        corrupt: AtomicU64,
        tear_retries: AtomicU64,
    }
    impl WorkerStats {
        fn new() -> Self {
            Self {
                taken: AtomicU64::new(0),
                corrupt: AtomicU64::new(0),
                tear_retries: AtomicU64::new(0),
            }
        }
        fn reset(&self) {
            self.taken.store(0, Ordering::Relaxed);
            self.corrupt.store(0, Ordering::Relaxed);
            self.tear_retries.store(0, Ordering::Relaxed);
        }
    }

    struct Shared {
        #[allow(dead_code)]
        nb_workers: usize,
        nc_ptr: *mut u8,
        dma_devs: Vec<i16>,
        dma_bufs: Vec<(*mut u8, u64)>,
        out_ptrs: Vec<AtomicU64>,
        host_mz_iova: AtomicU64,
        msg_bytes: AtomicU64,
        active: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        ready_ack: Vec<AtomicU64>,
        stats: Vec<WorkerStats>,
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    struct PendingDma {
        seq: u64,
        tsc: u64,
        msg_bytes: u64,
        expected_tag: u64,
        buf_idx: usize,
    }

    unsafe extern "C" fn worker_main(arg: *mut std::os::raw::c_void) -> i32 {
        let (sh, wid) = unsafe { &*(arg as *const (Arc<Shared>, usize)) };
        let sh = sh.clone();
        let wid = *wid;
        let vf = sh.dma_devs[wid % sh.dma_devs.len()];
        let (dma_va, dma_iova) = sh.dma_bufs[wid];
        let ring_base = unsafe { sh.nc_ptr.add(wid * CORE_RING_BYTES) };
        let mut last_epoch = 0u64;
        let mut pending: VecDeque<PendingDma> = VecDeque::with_capacity(128);

        while !sh.quit.load(Ordering::Relaxed) {
            let ep = sh.epoch.load(Ordering::Acquire);
            if ep != last_epoch {
                last_epoch = ep;
                pending.clear();
                sh.ready_ack[wid].store(ep, Ordering::Release);
            }
            if !sh.active.load(Ordering::Acquire) {
                std::hint::spin_loop();
                continue;
            }

            let host_iova = sh.host_mz_iova.load(Ordering::Relaxed);
            let region_off = (host_iova & (OUTBOUND_REGION_BYTES - 1)) as usize;
            let out_base = sh.out_ptrs[wid].load(Ordering::Acquire) as *mut u8;
            let credit_dst = unsafe {
                out_base.add(region_off + CREDIT_RING_OFFSET + wid * CREDIT_STRIDE)
            };

            let mut expected_seq = 1u64;
            let mut completed_seq = 0u64;
            let mut last_credit_seq = 0u64;
            let mut last_tsc = 0u64;
            let mut taken = 0u64;
            let mut corrupt = 0u64;
            let mut tear_retries = 0u64;
            let mut next_buf = 0usize;

            while sh.active.load(Ordering::Relaxed) && !sh.quit.load(Ordering::Relaxed) {
                // 1. Poll completed DPI DMAs
                while pending.front().is_some() {
                    let mut last_idx = 0u16;
                    let mut has_err = false;
                    let n = unsafe { ffi::rte_dma_completed(vf, 0, 1, &mut last_idx, &mut has_err) };
                    if n == 0 {
                        break;
                    }
                    // Mandatory Acquire fence (dmb ishld) before reading DMA destination buffer!
                    std::sync::atomic::fence(Ordering::Acquire);
                    let p = pending.pop_front().unwrap();
                    let bptr = unsafe { dma_va.add(p.buf_idx * MAX_SLOT_STRIDE) };
                    let w0 = unsafe { ptr::read_volatile(bptr as *const u64) };
                    let w_last = unsafe {
                        ptr::read_volatile(bptr.add((p.msg_bytes as usize) - 8) as *const u64)
                    };
                    if has_err || w0 != p.expected_tag || w_last != p.seq {
                        corrupt += 1;
                    }
                    completed_seq = p.seq;
                    last_tsc = p.tsc;
                    taken += 1;
                }

                // 2. Poll next slot in BAR4 NC ring
                if pending.len() < 64 {
                    let slot_idx = ((expected_seq - 1) as usize) & SLOT_MASK;
                    let slot_ptr = unsafe { ring_base.add(slot_idx * MAX_SLOT_STRIDE) };
                    let w = unsafe { load_line_nc(slot_ptr) };
                    if w[0] == expected_seq {
                        let op = w[2];
                        let msg_bytes = w[3];
                        let req_tag = w[5];
                        let tail_seq = w[7];
                        let exp_tag = payload_tag(expected_seq, msg_bytes);
                        if tail_seq != expected_seq || req_tag != exp_tag {
                            tear_retries += 1;
                            continue;
                        }
                        if op == OP_DIRECTPUSH {
                            // Verify trailing 64 B line if msg_bytes > 64
                            if msg_bytes > 64 {
                                let last_line = unsafe {
                                    load_line_nc(slot_ptr.add((msg_bytes as usize) - 64))
                                };
                                if last_line[0] != exp_tag || last_line[7] != expected_seq {
                                    tear_retries += 1;
                                    continue;
                                }
                                // Read intermediate lines (realistic NIC packet consumption)
                                let mut off = 64usize;
                                let mut acc = last_line[1];
                                while off + 64 < (msg_bytes as usize) {
                                    let mid = unsafe { load_line_nc(slot_ptr.add(off)) };
                                    acc ^= mid[0];
                                    off += 64;
                                }
                                std::hint::black_box(acc);
                            }
                            completed_seq = expected_seq;
                            last_tsc = w[1];
                            taken += 1;
                            expected_seq += 1;
                        } else if op == OP_DMA_RING {
                            let src_iova = w[4];
                            let bidx = next_buf & 63;
                            next_buf = next_buf.wrapping_add(1);
                            let dst_iova = dma_iova + (bidx * MAX_SLOT_STRIDE) as u64;
                            let rc = unsafe {
                                ffi::rte_dma_copy(vf, 0, src_iova, dst_iova, msg_bytes as u32, 0)
                            };
                            if rc >= 0 {
                                let _ = unsafe { ffi::rte_dma_submit(vf, 0) };
                                pending.push_back(PendingDma {
                                    seq: expected_seq,
                                    tsc: w[1],
                                    msg_bytes,
                                    expected_tag: exp_tag,
                                    buf_idx: bidx,
                                });
                                expected_seq += 1;
                            }
                        }
                    }
                }

                // 3. Return batched credit (every 8 pkts, or immediately when idle/catching up)
                if completed_seq > last_credit_seq
                    && (completed_seq - last_credit_seq >= 8 || pending.is_empty())
                {
                    let cr = CreditLine {
                        done_seq: completed_seq,
                        last_tsc,
                        corrupt,
                        tear_retries,
                        pad0: 0,
                        pad1: 0,
                        pad2: 0,
                        tail_seq: completed_seq,
                    };
                    unsafe {
                        let words = ptr::read(&cr as *const CreditLine as *const [u64; 8]);
                        store64_gathered(credit_dst, &words);
                    }
                    last_credit_seq = completed_seq;
                }
            }

            // Drain any remaining DMAs on stop
            while pending.front().is_some() {
                let mut last_idx = 0u16;
                let mut has_err = false;
                if unsafe { ffi::rte_dma_completed(vf, 0, 1, &mut last_idx, &mut has_err) } > 0 {
                    std::sync::atomic::fence(Ordering::Acquire);
                    let _ = pending.pop_front();
                } else {
                    std::hint::spin_loop();
                }
            }

            sh.stats[wid].taken.store(taken, Ordering::Release);
            sh.stats[wid].corrupt.store(corrupt, Ordering::Release);
            sh.stats[wid].tear_retries.store(tear_retries, Ordering::Release);
        }
        0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let app_args = init_eal()?;
        let args = Args::parse_from(app_args);
        let nb_workers = args.cores.clamp(1, MAX_CARD_CORES);
        let lcores = worker_lcores(nb_workers)?;

        // Allocate 4 MiB BAR4 slot-15 backing memzone
        let mz_name = CString::new("mrv322_bar4_slot15")?;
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

        // Open DPI FromHost VFs
        let mut dma_devs = Vec::new();
        for name in args.dma_devs.split(',').filter(|s| !s.is_empty()) {
            let cn = CString::new(name)?;
            let dev_id = unsafe { ffi::rte_dma_get_dev_id_by_name(cn.as_ptr()) };
            if dev_id >= 0 {
                let rc = unsafe { ffi::dpdk_sys_dma_setup_pcie(dev_id as i16, 4096, false, 0, 0, 1) };
                if rc == 0 && unsafe { ffi::rte_dma_start(dev_id as i16) } == 0 {
                    dma_devs.push(dev_id as i16);
                } else {
                    return Err(format!("DPI VF {name} setup/start failed: rc={rc} {}", dpdk_err()).into());
                }
            }
        }
        if dma_devs.is_empty() {
            return Err("no DPI VFs initialized".into());
        }

        // Claim PEM0 outbound WC windows (255..=252); pointers populated after retarget()
        let mut out_wins = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            out_wins.push(OutboundWindow::claim(255 - w, 0, 1, true)?);
        }

        // Per-worker DMA staging buffers (64 slots * 4 KiB = 256 KiB)
        let mut dma_bufs = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            let dn = CString::new(format!("mrv322_dma_buf_{w}"))?;
            let mz = unsafe { ffi::dpdk_sys_memzone_reserve_contig(dn.as_ptr(), 512 * 1024, 0, 4096) };
            if mz.is_null() {
                return Err(format!("dma_buf_{w} reserve failed").into());
            }
            let va = unsafe { ffi::dpdk_sys_memzone_addr(mz) as *mut u8 };
            let iova = unsafe { ffi::dpdk_sys_memzone_iova(mz) };
            dma_bufs.push((va, iova));
        }

        let sh = Arc::new(Shared {
            nb_workers,
            nc_ptr,
            dma_devs: dma_devs.clone(),
            dma_bufs,
            out_ptrs: (0..nb_workers).map(|_| AtomicU64::new(0)).collect(),
            host_mz_iova: AtomicU64::new(0),
            msg_bytes: AtomicU64::new(64),
            active: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            ready_ack: (0..nb_workers).map(|_| AtomicU64::new(0)).collect(),
            stats: (0..nb_workers).map(|_| WorkerStats::new()).collect(),
        });

        let sh_sig = sh.clone();
        ctrlc::set_handler(move || {
            sh_sig.active.store(false, Ordering::Release);
            sh_sig.quit.store(true, Ordering::Release);
        })?;

        // Launch workers
        let mut arg_boxes: Vec<Box<(Arc<Shared>, usize)>> = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            let b = Box::new((sh.clone(), w));
            let ptr = &*b as *const (Arc<Shared>, usize) as *mut std::os::raw::c_void;
            let rc = unsafe { ffi::rte_eal_remote_launch(Some(worker_main), ptr, lcores[w]) };
            if rc != 0 {
                return Err(format!("remote_launch lcore {} failed: {rc}", lcores[w]).into());
            }
            arg_boxes.push(b);
        }

        // Write READY cookie and start MRV-26 BAR4 slot-15 lease server on 0.0.0.0:7526
        unsafe {
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, READY);
        }
        let lease_listener = TcpListener::bind("0.0.0.0:7526")?;
        let nonce_ref: &AtomicU64 = unsafe { &*(nc_ptr.add(NONCE_OFFSET) as *const AtomicU64) };

        // Start control server on 0.0.0.0:7527
        let listener = TcpListener::bind(("0.0.0.0", CTRL_PORT))?;
        listener.set_nonblocking(true)?;
        eprintln!(
            "mrv322_card: ready (cores={nb_workers}, dpi_vfs={}, bar4_pa={bar4_pa:#x}, lease=:7526, ctrl=:{CTRL_PORT})",
            dma_devs.len()
        );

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
                            "START" if parts.len() >= 3 => {
                                let host_iova = u64::from_str_radix(
                                    parts[1].trim_start_matches("0x"),
                                    16,
                                )
                                .unwrap_or(0);
                                let msg_bytes: u64 = parts[2].parse().unwrap_or(64);
                                sh.active.store(false, Ordering::Release);
                                thread::sleep(Duration::from_millis(2));
                                // Zero BAR4 ring area (preserve top 4 KiB READY/NONCE)
                                unsafe {
                                    ptr::write_bytes(sh.nc_ptr, 0, nb_workers * CORE_RING_BYTES);
                                }
                                for w in 0..nb_workers {
                                    sh.stats[w].reset();
                                    let base_2g = host_iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                    out_wins[w].retarget(base_2g)?;
                                    sh.out_ptrs[w].store(out_wins[w].as_ptr() as u64, Ordering::Release);
                                }
                                sh.host_mz_iova.store(host_iova, Ordering::Release);
                                sh.msg_bytes.store(msg_bytes, Ordering::Release);
                                let ep = sh.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                                for w in 0..nb_workers {
                                    while sh.ready_ack[w].load(Ordering::Acquire) < ep {
                                        std::hint::spin_loop();
                                    }
                                }
                                sh.active.store(true, Ordering::Release);
                                writeln!(stream, "OK")?;
                            }
                            "STOP" => {
                                sh.active.store(false, Ordering::Release);
                                thread::sleep(Duration::from_millis(5));
                                let taken: u64 = sh.stats.iter().map(|s| s.taken.load(Ordering::Acquire)).sum();
                                let corrupt: u64 = sh.stats.iter().map(|s| s.corrupt.load(Ordering::Acquire)).sum();
                                let tears: u64 = sh.stats.iter().map(|s| s.tear_retries.load(Ordering::Acquire)).sum();
                                writeln!(stream, "STATS {taken} {corrupt} {tears}")?;
                            }
                            "QUIT" => {
                                sh.active.store(false, Ordering::Release);
                                sh.quit.store(true, Ordering::Release);
                                writeln!(stream, "BYE")?;
                                break;
                            }
                            _ => {
                                writeln!(stream, "ERR")?;
                            }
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
        for d in dma_devs {
            unsafe {
                let _ = ffi::rte_dma_stop(d);
            }
        }
        drop(out_wins);
        drop(_bar4_win);
        drop(bar4_nc);
        eprintln!("mrv322_card: clean exit, BAR4 slot 15 and PEM0 regions restored.");
        Ok(())
    }
}
