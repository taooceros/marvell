//! MRV-323 CN106 card-side responder for BlueFlame vs DirectPush Loaded Latency & L3 Interference.
//!
//! 4 ARM cores poll up to 8 per-host-core 256 KiB BAR4 slot-15 rings (`MT_NORMAL_NC`),
//! verify 64 B atomicity (`seq == tail_seq && tag == cell_tag`), count any partial/torn reads,
//! and echo `ReplyCell` back to the host's per-core 256 KiB reply ring via `PEM0` WC.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv323_card runs on the aarch64 CN106 card");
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

    use clap::Parser;
    use dpdk_sys as ffi;
    use mrv323::{
        CELL_BYTES, CTRL_PORT, HOST_RING_BYTES, MAX_CARD_CORES, MAX_HOST_CORES, RING_MASK,
        ReplyCell, SLOT_BYTES, cell_tag,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT};
    use testbed::lease;
    use testbed::mmio::{Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, store64_gathered};

    #[derive(Parser, Debug)]
    struct Args {
        #[arg(long, default_value_t = 4)]
        cores: usize,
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
        nb_workers: usize,
        nc_ptr: *mut u8,
        out_ptrs: Vec<AtomicU64>,
        host_mz_iova: AtomicU64,
        host_cores: AtomicU64,
        echo_reply: AtomicBool,
        active: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        ready_ack: Vec<AtomicU64>,
        stats: Vec<WorkerStats>,
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    unsafe extern "C" fn worker_main(arg: *mut std::os::raw::c_void) -> i32 {
        let (sh, wid) = unsafe { &*(arg as *const (Arc<Shared>, usize)) };
        let sh = sh.clone();
        let wid = *wid;
        let mut last_epoch = 0u64;

        while !sh.quit.load(Ordering::Relaxed) {
            let ep = sh.epoch.load(Ordering::Acquire);
            if ep != last_epoch {
                last_epoch = ep;
                sh.ready_ack[wid].store(ep, Ordering::Release);
            }
            if !sh.active.load(Ordering::Acquire) {
                std::hint::spin_loop();
                continue;
            }

            let hcores = (sh.host_cores.load(Ordering::Relaxed) as usize).clamp(1, MAX_HOST_CORES);
            let echo = sh.echo_reply.load(Ordering::Relaxed);
            let host_iova = sh.host_mz_iova.load(Ordering::Relaxed);
            let region_off = (host_iova & (OUTBOUND_REGION_BYTES - 1)) as usize;
            let out_base = sh.out_ptrs[wid].load(Ordering::Acquire) as *mut u8;

            let mut expected = [1u64; MAX_HOST_CORES];
            let mut taken = 0u64;
            let mut corrupt = 0u64;
            let mut tear_retries = 0u64;

            while sh.active.load(Ordering::Relaxed) && !sh.quit.load(Ordering::Relaxed) {
                let mut h = wid;
                while h < hcores {
                    let seq = expected[h];
                    let slot = ((seq - 1) as usize) & RING_MASK;
                    let req_ptr = unsafe { sh.nc_ptr.add(h * HOST_RING_BYTES + slot * CELL_BYTES) };
                    let w = unsafe { load_line_nc(req_ptr) };
                    if w[0] == seq {
                        let exp_tag = cell_tag(h as u64, seq);
                        if w[7] != seq || w[4] != exp_tag {
                            tear_retries += 1;
                            h += sh.nb_workers;
                            continue;
                        }
                        if echo {
                            let rep = ReplyCell {
                                seq,
                                tsc: w[1],
                                host_id: h as u64,
                                tag: exp_tag,
                                pad0: 0,
                                pad1: 0,
                                pad2: 0,
                                tail_seq: seq,
                            };
                            let rep_dst = unsafe {
                                out_base.add(region_off + h * HOST_RING_BYTES + slot * CELL_BYTES)
                            };
                            unsafe {
                                let words = ptr::read(&rep as *const ReplyCell as *const [u64; 8]);
                                store64_gathered(rep_dst, &words);
                            }
                        } else if (seq & 15) == 0 {
                            // Credit-only update every 16 pkts for multi-core open-loop flood
                            let rep = ReplyCell {
                                seq,
                                tsc: w[1],
                                host_id: h as u64,
                                tag: exp_tag,
                                pad0: 0,
                                pad1: 0,
                                pad2: 0,
                                tail_seq: seq,
                            };
                            let rep_dst = unsafe {
                                out_base.add(region_off + h * HOST_RING_BYTES)
                            };
                            unsafe {
                                let words = ptr::read(&rep as *const ReplyCell as *const [u64; 8]);
                                store64_gathered(rep_dst, &words);
                            }
                        }
                        expected[h] = seq + 1;
                        taken += 1;
                    } else if w[0] > seq && w[0] != u64::MAX {
                        // Out-of-order arrival (possible under unfenced WC!)
                        corrupt += 1;
                    }
                    h += sh.nb_workers;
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

        let mz_name = CString::new("mrv323_bar4_slot15")?;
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

        let mut out_wins = Vec::with_capacity(nb_workers);
        for w in 0..nb_workers {
            out_wins.push(OutboundWindow::claim(255 - w, 0, 1, true)?);
        }

        let sh = Arc::new(Shared {
            nb_workers,
            nc_ptr,
            out_ptrs: (0..nb_workers).map(|_| AtomicU64::new(0)).collect(),
            host_mz_iova: AtomicU64::new(0),
            host_cores: AtomicU64::new(1),
            echo_reply: AtomicBool::new(true),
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

        unsafe {
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, READY);
        }
        let lease_listener = TcpListener::bind("0.0.0.0:7526")?;
        let nonce_ref: &AtomicU64 = unsafe { &*(nc_ptr.add(NONCE_OFFSET) as *const AtomicU64) };

        let listener = TcpListener::bind(("0.0.0.0", CTRL_PORT))?;
        listener.set_nonblocking(true)?;
        eprintln!("mrv323_card: ready (cores={nb_workers}, bar4_pa={bar4_pa:#x}, ctrl=:{CTRL_PORT})");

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
                                    let hcores: u64 = parts[2].parse().unwrap_or(1);
                                    let echo: bool = parts[3] == "1";
                                    sh.active.store(false, Ordering::Release);
                                    thread::sleep(Duration::from_millis(2));
                                    unsafe {
                                        ptr::write_bytes(
                                            sh.nc_ptr,
                                            0,
                                            MAX_HOST_CORES * HOST_RING_BYTES,
                                        );
                                    }
                                    for w in 0..nb_workers {
                                        sh.stats[w].reset();
                                        let base_2g = host_iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                        out_wins[w].retarget(base_2g)?;
                                        sh.out_ptrs[w].store(out_wins[w].as_ptr() as u64, Ordering::Release);
                                    }
                                    sh.host_mz_iova.store(host_iova, Ordering::Release);
                                    sh.host_cores.store(hcores, Ordering::Release);
                                    sh.echo_reply.store(echo, Ordering::Release);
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
        eprintln!("mrv323_card: clean exit, BAR4 slot 15 and PEM0 regions restored.");
        Ok(())
    }
}
