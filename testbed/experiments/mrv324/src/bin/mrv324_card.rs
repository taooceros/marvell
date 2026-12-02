//! MRV-324 CN106 card-side engine for Header-Payload Separation & WRR Scheduling.
//!
//! Modes:
//!   - `full_pkt` (stride = pkt_bytes): delivers full 1.5 KiB or 4 KiB packet to host via CN106 DPI `ToHost` DMA.
//!   - `hdr_only` (stride = 64 B): keeps bulk payload in NIC LLC/DDR5, pushes only 64 B RxHdr + buf_handle via PEM0 WC + `dmb oshst`.
//!   - `wrr` / `fifo` (stride = 64 B, F = 8/16/64 flows): schedules backlogged flows with heterogeneous weights [1,2,4,8].

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv324_card runs on the aarch64 CN106 card");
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
    use mrv324::{CTRL_PORT, HOST_MZ_BYTES, MAX_PKT_STRIDE, RX_MASK, RX_SLOTS, RxHdr, SLOT_BYTES, flow_weight, hdr_tag};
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
        dma_dev: i16,
        dma_src_va: *mut u8,
        dma_src_iova: u64,
        host_mz_iova: AtomicU64,
        mode: AtomicU64,      // 0 = full_pkt (DPI ToHost DMA), 1 = hdr_only (PEM0 WC), 2 = wrr, 3 = fifo
        pkt_bytes: AtomicU64,
        flows: AtomicU64,
        active: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        ready_ack: AtomicU64,
        sent: AtomicU64,
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    unsafe extern "C" fn worker_main(arg: *mut std::os::raw::c_void) -> i32 {
        let sh = unsafe { &*(arg as *const Arc<Shared>) }.clone();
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

            let mode = sh.mode.load(Ordering::Relaxed);
            let pkt_bytes = sh.pkt_bytes.load(Ordering::Relaxed) as usize;
            let flows = (sh.flows.load(Ordering::Relaxed) as usize).clamp(1, 64);
            let host_iova = sh.host_mz_iova.load(Ordering::Relaxed);
            let rx_base = sh.out_ptr.load(Ordering::Acquire) as *mut u8;

            let mut seq = 1u64;
            let mut host_done = 0u64;
            let mut wrr_flow = 0usize;
            let mut wrr_rem = flow_weight(0);
            let mut fifo_flow = 0usize;
            let mut dma_inflight = 0usize;

            while sh.active.load(Ordering::Relaxed) && !sh.quit.load(Ordering::Relaxed) {
                if dma_inflight > 0 {
                    let mut last_idx = 0u16;
                    let mut has_err = false;
                    let n = unsafe {
                        ffi::rte_dma_completed(sh.dma_dev, 0, 32, &mut last_idx, &mut has_err)
                    };
                    if n > 0 {
                        dma_inflight = dma_inflight.saturating_sub(n as usize);
                    }
                }

                let cr = unsafe { load_line_nc(sh.nc_ptr) };
                if cr[0] == cr[7] && cr[0] > host_done {
                    host_done = cr[0];
                }
                if seq - 1 - host_done >= (RX_SLOTS as u64 - 64) {
                    std::hint::spin_loop();
                    continue;
                }

                let flow_id = if mode == 2 {
                    let f = wrr_flow;
                    wrr_rem -= 1;
                    if wrr_rem == 0 {
                        wrr_flow = (wrr_flow + 1) % flows;
                        wrr_rem = flow_weight(wrr_flow);
                    }
                    f
                } else if mode == 3 {
                    let f = fifo_flow;
                    fifo_flow = (fifo_flow + 1) % flows;
                    f
                } else {
                    (seq as usize) & 63
                };

                let slot = ((seq - 1) as usize) & RX_MASK;
                let buf_handle = (seq & 63) as u64;
                let tag = hdr_tag(seq, flow_id as u64, pkt_bytes as u64);
                let hdr = RxHdr {
                    seq,
                    flow_id: flow_id as u64,
                    pkt_bytes: pkt_bytes as u64,
                    buf_handle,
                    weight: flow_weight(flow_id) as u64,
                    tag,
                    flags: mode,
                    tail_seq: seq,
                };

                if mode == 0 {
                    // full_pkt: stage header + payload in NIC DMA memzone and push full packet via CN106 DPI ToHost DMA
                    if dma_inflight >= 48 {
                        std::hint::spin_loop();
                        continue;
                    }
                    let sidx = ((seq - 1) as usize) & 63;
                    let src_va = unsafe { sh.dma_src_va.add(sidx * MAX_PKT_STRIDE) };
                    let src_iova = sh.dma_src_iova + (sidx * MAX_PKT_STRIDE) as u64;
                    let dst_iova = host_iova + (slot * pkt_bytes) as u64;
                    unsafe {
                        ptr::write(src_va as *mut RxHdr, hdr);
                        ptr::write(src_va.add(pkt_bytes - 8) as *mut u64, seq);
                    }
                    dmb_oshst();
                    let rc = unsafe {
                        ffi::rte_dma_copy(sh.dma_dev, 0, src_iova, dst_iova, pkt_bytes as u32, 0)
                    };
                    if rc >= 0 {
                        let _ = unsafe { ffi::rte_dma_submit(sh.dma_dev, 0) };
                        dma_inflight += 1;
                        seq += 1;
                    }
                } else {
                    // hdr_only / wrr / fifo: 64 B header push over PEM0 WC with dmb oshst (payload stays in NIC LLC!)
                    let dst = unsafe { rx_base.add(slot * 64) };
                    unsafe {
                        let words = ptr::read(&hdr as *const RxHdr as *const [u64; 8]);
                        store64_gathered(dst, &words);
                    }
                    dmb_oshst();
                    seq += 1;
                }
            }

            while dma_inflight > 0 {
                let mut last_idx = 0u16;
                let mut has_err = false;
                let n = unsafe {
                    ffi::rte_dma_completed(sh.dma_dev, 0, 32, &mut last_idx, &mut has_err)
                };
                if n > 0 {
                    dma_inflight = dma_inflight.saturating_sub(n as usize);
                } else {
                    std::hint::spin_loop();
                }
            }
            sh.sent.store(seq - 1, Ordering::Release);
        }
        0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        init_eal()?;
        let lc = worker_lcore()?;

        let mz_name = CString::new("mrv324_bar4_slot15")?;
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

        // Open DPI VF 0000:06:00.1 as ToHost (to_host=true) for safe 1.5-4 KiB full_pkt DMA
        let dma_name = CString::new("0000:06:00.1")?;
        let dma_dev = unsafe { ffi::rte_dma_get_dev_id_by_name(dma_name.as_ptr()) } as i16;
        if dma_dev < 0 {
            return Err("DPI VF 0000:06:00.1 not found".into());
        }
        let rc = unsafe { ffi::dpdk_sys_dma_setup_pcie(dma_dev, 4096, true, 0, 0, 1) };
        if rc != 0 || unsafe { ffi::rte_dma_start(dma_dev) } != 0 {
            return Err(format!("DPI ToHost setup failed: rc={rc} {}", dpdk_err()).into());
        }

        let src_name = CString::new("mrv324_dma_src")?;
        let src_mz = unsafe {
            ffi::dpdk_sys_memzone_reserve_contig(src_name.as_ptr(), 64 * MAX_PKT_STRIDE, 0, 4096)
        };
        if src_mz.is_null() {
            return Err("dma src memzone failed".into());
        }
        let dma_src_va = unsafe { ffi::dpdk_sys_memzone_addr(src_mz) as *mut u8 };
        let dma_src_iova = unsafe { ffi::dpdk_sys_memzone_iova(src_mz) };
        unsafe { ptr::write_bytes(dma_src_va, 0xA5, 64 * MAX_PKT_STRIDE) };

        let sh = Arc::new(Shared {
            nc_ptr,
            out_ptr: AtomicU64::new(0),
            dma_dev,
            dma_src_va,
            dma_src_iova,
            host_mz_iova: AtomicU64::new(0),
            mode: AtomicU64::new(0),
            pkt_bytes: AtomicU64::new(1536),
            flows: AtomicU64::new(8),
            active: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            ready_ack: AtomicU64::new(0),
            sent: AtomicU64::new(0),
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
        eprintln!("mrv324_card: ready (bar4_pa={bar4_pa:#x}, dpi_tohost={dma_dev}, ctrl=:{CTRL_PORT})");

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
                                "START" if parts.len() >= 5 => {
                                    let host_iova = u64::from_str_radix(
                                        parts[1].trim_start_matches("0x"),
                                        16,
                                    )
                                    .unwrap_or(0);
                                    let mode: u64 = parts[2].parse().unwrap_or(0);
                                    let pkt_bytes: u64 = parts[3].parse().unwrap_or(1536);
                                    let flows: u64 = parts[4].parse().unwrap_or(8);
                                    sh.active.store(false, Ordering::Release);
                                    thread::sleep(Duration::from_millis(2));
                                    unsafe { ptr::write_bytes(sh.nc_ptr, 0, 4096) };
                                    let base_2g = host_iova & !((OUTBOUND_REGION_BYTES as u64) - 1);
                                    let region_off = (host_iova & ((OUTBOUND_REGION_BYTES as u64) - 1)) as usize;
                                    out_win.retarget_range(base_2g, region_off, HOST_MZ_BYTES)?;
                                    sh.out_ptr.store(out_win.as_ptr() as u64, Ordering::Release);
                                    sh.host_mz_iova.store(host_iova, Ordering::Release);
                                    sh.mode.store(mode, Ordering::Release);
                                    sh.pkt_bytes.store(pkt_bytes, Ordering::Release);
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
                                    thread::sleep(Duration::from_millis(5));
                                    let _ = out_win.detach();
                                    sh.out_ptr.store(0, Ordering::Release);
                                    writeln!(stream, "STATS {}", sh.sent.load(Ordering::Acquire))?;
                                }
                                "QUIT" => {
                                    sh.active.store(false, Ordering::Release);
                                    sh.quit.store(true, Ordering::Release);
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
            let _ = ffi::rte_dma_stop(dma_dev);
            ptr::write_volatile(nc_ptr.add(READY_OFFSET) as *mut u64, 0);
            ptr::write_volatile(nc_ptr.add(NONCE_OFFSET) as *mut u64, 0);
        }
        drop(arg_box);
        drop(out_win);
        drop(_bar4_win);
        drop(bar4_nc);
        eprintln!("mrv324_card: clean exit, BAR4 slot 15 and PEM0 regions restored.");
        Ok(())
    }
}
