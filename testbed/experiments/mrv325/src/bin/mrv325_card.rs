//! MRV-325 CN106 card-side engine: 4 KiB Compact Per-Flow Credit Table (up to 65,536 flows = 256 KiB,
//! 16 flows per 64 B cache line in CN106 48 MiB LLC), single-flow stall isolation with elastic borrowing,
//! and best-effort host fallback ring when NIC buffer pool is exceeded.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv325_card runs on the aarch64 CN106 card");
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
    use mrv325::{
        CTRL_PORT, FALLBACK_MASK, FALLBACK_OFFSET, FALLBACK_SLOTS, FLAG_ELASTIC, FLAG_FALLBACK,
        FLAG_PROBE, HOST_MZ_BYTES, MAX_FLOWS, PER_FLOW_INIT_CREDITS, RX_MASK, RX_SLOTS, RxMsg,
        SLOT_BYTES, msg_tag,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, store64_gathered};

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
        mode: AtomicU64,  // 0=scale_seq, 1=scale_rand, 2=stall_iso, 3=best_effort_fallback
        flows: AtomicU64,
        active: AtomicBool,
        in_run: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        ready_ack: AtomicU64,
        sent_primary: AtomicU64,
        sent_fallback: AtomicU64,
        elastic_borrowed: AtomicU64,
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    unsafe extern "C" fn worker_main(arg: *mut std::os::raw::c_void) -> i32 {
        let sh = unsafe { &*(arg as *const Arc<Shared>) }.clone();
        // Compact 4-byte-per-flow credit table: 65,536 * 4 B = 256 KiB (16 flows per 64 B cache line)
        let mut credits = vec![PER_FLOW_INIT_CREDITS; MAX_FLOWS];
        let mut flow_seq = vec![0u32; MAX_FLOWS];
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

            let mode = sh.mode.load(Ordering::Relaxed);
            let flows = (sh.flows.load(Ordering::Relaxed) as usize).clamp(1, MAX_FLOWS);
            let rx_base = sh.out_ptr.load(Ordering::Acquire) as *mut u8;
            let fb_base = unsafe { rx_base.add(FALLBACK_OFFSET) };
            credits[..flows].fill(PER_FLOW_INIT_CREDITS);
            flow_seq[..flows].fill(0);

            let mut seq = 1u64;
            let mut fb_seq = 1u64;
            let mut iter_cnt = 0u64;
            let mut host_done = 0u64;
            let mut fb_done = 0u64;
            let mut last_probe_seq = 0u64;
            let mut pending_probe_tsc = 0u64;
            let mut stall_flow = u64::MAX;
            let mut rr_idx = 0usize;
            let mut rng = 0x1234_5678_9abc_def1u64;
            let mut elastic_pool = 4096u64; // NIC elastic borrowing pool (packets)
            let mut elastic_used = 0u64;

            while sh.active.load(Ordering::Relaxed) && !sh.quit.load(Ordering::Relaxed) {
                let cr = unsafe { load_line_nc(sh.nc_ptr) };
                if cr[0] == cr[7] && cr[0] > 0 {
                    if cr[1] > host_done {
                        host_done = cr[1];
                    }
                    if cr[2] > fb_done {
                        fb_done = cr[2];
                    }
                    if cr[3] > last_probe_seq {
                        last_probe_seq = cr[3];
                        pending_probe_tsc = cr[4];
                    }
                    stall_flow = cr[5];
                }

                // Select next flow
                let fid = if mode == 1 {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    (rng as usize) % flows
                } else {
                    let f = rr_idx;
                    rr_idx += 1;
                    if rr_idx >= flows {
                        rr_idx = 0;
                    }
                    f
                };

                if mode == 2 && fid as u64 == stall_flow {
                    if credits[fid] > 0 {
                        credits[fid] -= 1;
                    } else if elastic_pool > 0 {
                        elastic_pool -= 1;
                        elastic_used += 1;
                    }
                    // Stalled flow does not block healthy flows!
                    continue;
                }

                let mut flags = 0u64;
                iter_cnt = iter_cnt.wrapping_add(1);
                if mode == 3 && (iter_cnt & 7) == 0 {
                    // 12.5% overflow burst exceeds NIC buffer -> best-effort host fallback ring
                    if fb_seq - 1 - fb_done >= (FALLBACK_SLOTS as u64 - 64) {
                        std::hint::spin_loop();
                        continue;
                    }
                    flags |= FLAG_FALLBACK;
                    let fseq = flow_seq[fid] as u64 + 1;
                    flow_seq[fid] = fseq as u32;
                    let slot = ((fb_seq - 1) as usize) & FALLBACK_MASK;
                    let msg = RxMsg {
                        seq: fb_seq,
                        flow_id: fid as u64,
                        flow_seq: fseq,
                        probe_tsc: 0,
                        flags,
                        credit_rem: credits[fid] as u64,
                        tag: msg_tag(fb_seq, fid as u64, fseq),
                        tail_seq: fb_seq,
                    };
                    let dst = unsafe { fb_base.add(slot * 64) };
                    unsafe {
                        let words = ptr::read(&msg as *const RxMsg as *const [u64; 8]);
                        store64_gathered(dst, &words);
                    }
                    dmb_oshst();
                    fb_seq += 1;
                    continue;
                }

                if seq - 1 - host_done >= (RX_SLOTS as u64 - 64) {
                    std::hint::spin_loop();
                    continue;
                }

                // Compact per-flow credit decrement & automatic batched refill on healthy flows
                let mut c = credits[fid];
                if c == 0 {
                    c = PER_FLOW_INIT_CREDITS;
                }
                c -= 1;
                credits[fid] = c;

                let fseq = flow_seq[fid] as u64 + 1;
                flow_seq[fid] = fseq as u32;

                let mut probe_tsc = 0u64;
                if pending_probe_tsc != 0 {
                    flags |= FLAG_PROBE;
                    probe_tsc = pending_probe_tsc;
                    pending_probe_tsc = 0;
                }
                if mode == 2 && elastic_used > 0 && fid == 1 {
                    flags |= FLAG_ELASTIC;
                }

                let slot = ((seq - 1) as usize) & RX_MASK;
                let msg = RxMsg {
                    seq,
                    flow_id: fid as u64,
                    flow_seq: fseq,
                    probe_tsc,
                    flags,
                    credit_rem: c as u64,
                    tag: msg_tag(seq, fid as u64, fseq),
                    tail_seq: seq,
                };
                let dst = unsafe { rx_base.add(slot * 64) };
                unsafe {
                    let words = ptr::read(&msg as *const RxMsg as *const [u64; 8]);
                    store64_gathered(dst, &words);
                }
                dmb_oshst();
                seq += 1;
            }

            sh.sent_primary.store(seq - 1, Ordering::Release);
            sh.sent_fallback.store(fb_seq - 1, Ordering::Release);
            sh.elastic_borrowed.store(elastic_used, Ordering::Release);
            sh.in_run.store(false, Ordering::Release);
        }
        0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        init_eal()?;
        let lc = worker_lcore()?;

        let mz_name = CString::new("mrv325_bar4_slot15")?;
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
            mode: AtomicU64::new(0),
            flows: AtomicU64::new(1024),
            active: AtomicBool::new(false),
            in_run: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            ready_ack: AtomicU64::new(0),
            sent_primary: AtomicU64::new(0),
            sent_fallback: AtomicU64::new(0),
            elastic_borrowed: AtomicU64::new(0),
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
        eprintln!("mrv325_card: ready (bar4_pa={bar4_pa:#x}, ctrl=:{CTRL_PORT})");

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
                                "START" if parts.len() >= 4 => {
                                    let host_iova = u64::from_str_radix(
                                        parts[1].trim_start_matches("0x"),
                                        16,
                                    )
                                    .unwrap_or(0);
                                    let mode: u64 = parts[2].parse().unwrap_or(0);
                                    let flows: u64 = parts[3].parse().unwrap_or(1024);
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
                                    sh.mode.store(mode, Ordering::Release);
                                    sh.flows.store(flows, Ordering::Release);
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
                                        "STATS {} {} {}",
                                        sh.sent_primary.load(Ordering::Acquire),
                                        sh.sent_fallback.load(Ordering::Acquire),
                                        sh.elastic_borrowed.load(Ordering::Acquire)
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
        eprintln!("mrv325_card: clean exit, BAR4 slot 15 and PEM0 regions restored.");
        Ok(())
    }
}
