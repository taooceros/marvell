//! MRV-327 CN106 card-side engine for the 4 Extended Application Prototypes:
//!   mode 1: MoE All-to-All (DirectPush 512 B dual-credit split vs DescRing)
//!   mode 2: High-Density Container Isolation (per-container credit vs shared ring)
//!   mode 3: QUIC Receiver-Side Stream Batching (B = 1, 4, 8, 16, 32)
//!   mode 4: DirectPush POSIX-Compatible TOE echo (64 B - 4 KiB)
//! Plus a background TCP echo thread on TCP_ECHO_PORT (7533) for Linux Kernel TCP baseline!

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv327_card runs on the aarch64 CN106 card");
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
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::raw::c_char;
    use std::os::unix::fs::FileExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use dpdk_sys as ffi;
    use mrv327::{
        AppHdr, CTRL_PORT, FLAG_PROBE, HOST_MZ_BYTES, MAX_PKT_STRIDE, RX_MASK, RX_SLOTS,
        SLOT_BYTES, TCP_ECHO_PORT, app_tag,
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
        dma_dev: i16,
        dma_src_va: *mut u8,
        dma_src_iova: u64,
        host_mz_iova: AtomicU64,
        // app_mode:
        //   10 = MoE DirectPush (dual-credit <=512B inline / >512B DPI DMA)
        //   11 = MoE DescRing (extra descriptor+DMA staging overhead)
        //   20 = Container Isolation (DirectPush per-container credit)
        //   21 = Container Shared-Ring (noisy neighbor HoL)
        //   30 = QUIC Receiver-Side Batching (arg0 = batch size B)
        //   40 = POSIX TOE Echo (DirectPush 64B-4KiB)
        app_mode: AtomicU64,
        arg0: AtomicU64, // payload_bytes or container_count or quic_batch
        arg1: AtomicU64, // extra knob
        active: AtomicBool,
        in_run: AtomicBool,
        quit: AtomicBool,
        epoch: AtomicU64,
        ready_ack: AtomicU64,
        sent: AtomicU64,
    }
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    #[inline(always)]
    unsafe fn send_via_dma(
        sh: &Shared,
        host_iova: u64,
        slot: usize,
        stride: usize,
        hdr: AppHdr,
        dma_inflight: &mut usize,
    ) -> bool {
        if *dma_inflight >= 48 {
            return false;
        }
        let sidx = ((hdr.seq - 1) as usize) & 63;
        let src_va = unsafe { sh.dma_src_va.add(sidx * MAX_PKT_STRIDE) };
        let src_iova = sh.dma_src_iova + (sidx * MAX_PKT_STRIDE) as u64;
        let dst_iova = host_iova + (slot * stride) as u64;
        unsafe {
            ptr::write(src_va as *mut AppHdr, hdr);
            if stride > 64 {
                ptr::write(src_va.add(stride - 8) as *mut u64, hdr.seq);
            }
        }
        dmb_oshst();
        let rc = unsafe { ffi::rte_dma_copy(sh.dma_dev, 0, src_iova, dst_iova, stride as u32, 0) };
        if rc >= 0 {
            let _ = unsafe { ffi::rte_dma_submit(sh.dma_dev, 0) };
            *dma_inflight += 1;
            true
        } else {
            false
        }
    }

    #[inline(always)]
    unsafe fn poll_dma(dma_dev: i16, dma_inflight: &mut usize) {
        if *dma_inflight > 0 {
            let mut last_idx = 0u16;
            let mut has_err = false;
            let n = unsafe { ffi::rte_dma_completed(dma_dev, 0, 32, &mut last_idx, &mut has_err) };
            if n > 0 {
                *dma_inflight = dma_inflight.saturating_sub(n as usize);
            }
        }
    }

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
            sh.in_run.store(true, Ordering::Release);

            let mode = sh.app_mode.load(Ordering::Relaxed);
            let arg0 = sh.arg0.load(Ordering::Relaxed) as usize;
            let _arg1 = sh.arg1.load(Ordering::Relaxed) as usize;
            let host_iova = sh.host_mz_iova.load(Ordering::Relaxed);
            let rx_base = sh.out_ptr.load(Ordering::Acquire) as *mut u8;

            let mut seq = 1u64;
            let mut host_done = 0u64;
            let mut last_req_seq = 0u64;
            let mut dma_inflight = 0usize;

            // Mode-specific state
            let mut quic_stream = 0usize;
            let mut quic_in_batch = 0usize;
            let mut noisy_backlog: Vec<(u64, u64)> = Vec::with_capacity(512);
            let mut noisy_head = 0usize;

            while sh.active.load(Ordering::Relaxed) && !sh.quit.load(Ordering::Relaxed) {
                unsafe { poll_dma(sh.dma_dev, &mut dma_inflight) };

                let cr = unsafe { load_line_nc(sh.nc_ptr) };
                let has_cr = cr[0] == cr[7] && cr[0] > 0;
                if has_cr && cr[1] > host_done {
                    host_done = cr[1];
                }

                match mode {
                    10 | 11 | 40 => {
                        // Closed-loop RPC / MoE All-to-All / POSIX TOE Echo
                        if has_cr && cr[2] > last_req_seq {
                            let req_seq = cr[2];
                            let req_tsc = cr[3];
                            let tokens_in_iter = if mode == 40 { 1 } else { 16 };
                            let pkt_bytes = arg0.clamp(64, MAX_PKT_STRIDE);
                            let use_dma = if mode == 11 {
                                true // DescRing always stages via DPI DMA (plus extra desc write)
                            } else {
                                pkt_bytes > 512 // DirectPush 512 B dual-credit split
                            };
                            let stride = if pkt_bytes <= 64 { 64 } else { pkt_bytes };

                            // In DescRing mode (11), simulate extra descriptor-ring staging DMA round-trip
                            if mode == 11 {
                                // Extra 64 B descriptor completion DMA before payload DMA
                                while dma_inflight >= 40 && sh.active.load(Ordering::Relaxed) {
                                    unsafe { poll_dma(sh.dma_dev, &mut dma_inflight) };
                                }
                            }

                            for t in 0..tokens_in_iter {
                                while seq - 1 - host_done >= (RX_SLOTS as u64 - 64)
                                    && sh.active.load(Ordering::Relaxed)
                                {
                                    let cr2 = unsafe { load_line_nc(sh.nc_ptr) };
                                    if cr2[0] == cr2[7] && cr2[1] > host_done {
                                        host_done = cr2[1];
                                    }
                                    unsafe { poll_dma(sh.dma_dev, &mut dma_inflight) };
                                    std::hint::spin_loop();
                                }
                                let is_last = t + 1 == tokens_in_iter;
                                let slot = ((seq - 1) as usize) & RX_MASK;
                                let hdr = AppHdr {
                                    seq,
                                    app_id: mode,
                                    stream_id: t as u64,
                                    payload_bytes: pkt_bytes as u64,
                                    probe_tsc: if is_last { req_tsc } else { 0 },
                                    flags: if is_last { FLAG_PROBE } else { 0 },
                                    tag: app_tag(seq, t as u64, pkt_bytes as u64),
                                    tail_seq: seq,
                                };
                                if use_dma {
                                    // For DescRing (mode 11), issue a 64 B descriptor DMA + payload DMA
                                    if mode == 11 {
                                        while !unsafe {
                                            send_via_dma(&sh, host_iova, slot, 64, hdr, &mut dma_inflight)
                                        } && sh.active.load(Ordering::Relaxed)
                                        {
                                            unsafe { poll_dma(sh.dma_dev, &mut dma_inflight) };
                                        }
                                        // Wait for descriptor DMA before payload DMA (serialized round-trip)
                                        while dma_inflight > 0 && sh.active.load(Ordering::Relaxed) {
                                            unsafe { poll_dma(sh.dma_dev, &mut dma_inflight) };
                                        }
                                    }
                                    while !unsafe {
                                        send_via_dma(&sh, host_iova, slot, stride, hdr, &mut dma_inflight)
                                    } && sh.active.load(Ordering::Relaxed)
                                    {
                                        unsafe { poll_dma(sh.dma_dev, &mut dma_inflight) };
                                    }
                                } else {
                                    // DirectPush inline <= 512 B via PEM0 WC 64 B lines
                                    let dst = unsafe { rx_base.add(slot * stride) };
                                    if stride > 64 {
                                        // Write payload tail marker first, then header
                                        let tail_lines = (stride / 64) - 1;
                                        for l in 1..=tail_lines {
                                            let mut line = [0x5Au64; 8];
                                            if l == tail_lines {
                                                line[7] = seq;
                                            }
                                            unsafe { store64_gathered(dst.add(l * 64), &line) };
                                        }
                                        dmb_oshst();
                                    }
                                    unsafe {
                                        let words = ptr::read(&hdr as *const AppHdr as *const [u64; 8]);
                                        store64_gathered(dst, &words);
                                    }
                                    dmb_oshst();
                                }
                                seq += 1;
                            }
                            last_req_seq = req_seq;
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                    20 | 21 => {
                        // High-Density Container Isolation:
                        // mode 20: DirectPush per-container credit -> healthy container RPC preempts noisy container 0
                        // mode 21: Shared ring -> noisy container 0 fills 256-pkt backlog ahead of healthy container RPC
                        if has_cr && cr[2] > last_req_seq {
                            last_req_seq = cr[2];
                            let req_tsc = cr[3];
                            let healthy_cid = 1 + ((cr[2] as usize) % (arg0.max(2) - 1));
                            if mode == 20 {
                                // Immediate per-container isolated delivery
                                if seq - 1 - host_done < (RX_SLOTS as u64 - 64) {
                                    let slot = ((seq - 1) as usize) & RX_MASK;
                                    let hdr = AppHdr {
                                        seq,
                                        app_id: mode,
                                        stream_id: healthy_cid as u64,
                                        payload_bytes: 64,
                                        probe_tsc: req_tsc,
                                        flags: FLAG_PROBE,
                                        tag: app_tag(seq, healthy_cid as u64, 64),
                                        tail_seq: seq,
                                    };
                                    let dst = unsafe { rx_base.add(slot * 64) };
                                    unsafe {
                                        let words = ptr::read(&hdr as *const AppHdr as *const [u64; 8]);
                                        store64_gathered(dst, &words);
                                    }
                                    dmb_oshst();
                                    seq += 1;
                                }
                            } else {
                                // Shared ring: enqueue behind 256 noisy packets from container 0
                                noisy_backlog.push((healthy_cid as u64, req_tsc));
                            }
                        }

                        if seq - 1 - host_done >= (RX_SLOTS as u64 - 64) {
                            std::hint::spin_loop();
                            continue;
                        }

                        if mode == 21 {
                            while noisy_backlog.len() - noisy_head < 256 {
                                noisy_backlog.push((0, 0));
                            }
                            let (cid, ptsc) = noisy_backlog[noisy_head];
                            noisy_head += 1;
                            if noisy_head >= 1024 {
                                noisy_backlog.drain(0..noisy_head);
                                noisy_head = 0;
                            }
                            let slot = ((seq - 1) as usize) & RX_MASK;
                            let hdr = AppHdr {
                                seq,
                                app_id: mode,
                                stream_id: cid,
                                payload_bytes: 64,
                                probe_tsc: ptsc,
                                flags: if ptsc != 0 { FLAG_PROBE } else { 0 },
                                tag: app_tag(seq, cid, 64),
                                tail_seq: seq,
                            };
                            let dst = unsafe { rx_base.add(slot * 64) };
                            unsafe {
                                let words = ptr::read(&hdr as *const AppHdr as *const [u64; 8]);
                                store64_gathered(dst, &words);
                            }
                            dmb_oshst();
                            seq += 1;
                        } else {
                            // Noisy container 0 traffic runs alongside without blocking healthy containers
                            let slot = ((seq - 1) as usize) & RX_MASK;
                            let hdr = AppHdr {
                                seq,
                                app_id: mode,
                                stream_id: 0,
                                payload_bytes: 64,
                                probe_tsc: 0,
                                flags: 0,
                                tag: app_tag(seq, 0, 64),
                                tail_seq: seq,
                            };
                            let dst = unsafe { rx_base.add(slot * 64) };
                            unsafe {
                                let words = ptr::read(&hdr as *const AppHdr as *const [u64; 8]);
                                store64_gathered(dst, &words);
                            }
                            dmb_oshst();
                            seq += 1;
                        }
                    }
                    30 => {
                        // QUIC Receiver-Side Stream Batching: 64 streams, batch size B = arg0 (1,4,8,16,32)
                        if seq - 1 - host_done >= (RX_SLOTS as u64 - 64) {
                            std::hint::spin_loop();
                            continue;
                        }
                        let batch = arg0.max(1);
                        let sid = quic_stream;
                        quic_in_batch += 1;
                        if quic_in_batch >= batch {
                            quic_in_batch = 0;
                            quic_stream = (quic_stream + 1) & 63;
                        }
                        let slot = ((seq - 1) as usize) & RX_MASK;
                        let hdr = AppHdr {
                            seq,
                            app_id: mode,
                            stream_id: sid as u64,
                            payload_bytes: 64,
                            probe_tsc: 0,
                            flags: 0,
                            tag: app_tag(seq, sid as u64, 64),
                            tail_seq: seq,
                        };
                        let dst = unsafe { rx_base.add(slot * 64) };
                        unsafe {
                            let words = ptr::read(&hdr as *const AppHdr as *const [u64; 8]);
                            store64_gathered(dst, &words);
                        }
                        dmb_oshst();
                        seq += 1;
                    }
                    _ => std::hint::spin_loop(),
                }
            }

            while dma_inflight > 0 {
                unsafe { poll_dma(sh.dma_dev, &mut dma_inflight) };
                std::hint::spin_loop();
            }
            sh.sent.store(seq - 1, Ordering::Release);
            sh.in_run.store(false, Ordering::Release);
        }
        0
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        init_eal()?;
        let lc = worker_lcore()?;

        let mz_name = CString::new("mrv327_bar4_slot15")?;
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

        let dma_name = CString::new("0000:06:00.1")?;
        let dma_dev = unsafe { ffi::rte_dma_get_dev_id_by_name(dma_name.as_ptr()) } as i16;
        if dma_dev < 0 {
            return Err("DPI VF 0000:06:00.1 not found".into());
        }
        let rc = unsafe { ffi::dpdk_sys_dma_setup_pcie(dma_dev, 4096, true, 0, 0, 1) };
        if rc != 0 || unsafe { ffi::rte_dma_start(dma_dev) } != 0 {
            return Err(format!("DPI ToHost setup failed: rc={rc} {}", dpdk_err()).into());
        }

        let src_name = CString::new("mrv327_dma_src")?;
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
            app_mode: AtomicU64::new(0),
            arg0: AtomicU64::new(64),
            arg1: AtomicU64::new(0),
            active: AtomicBool::new(false),
            in_run: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            ready_ack: AtomicU64::new(0),
            sent: AtomicU64::new(0),
        });

        // Background Linux Kernel TCP Echo server on port 7533 for App 4 baseline
        let sh_tcp = sh.clone();
        let tcp_thread = thread::spawn(move || {
            if let Ok(tl) = TcpListener::bind(("0.0.0.0", TCP_ECHO_PORT)) {
                let _ = tl.set_nonblocking(true);
                let mut buf = vec![0u8; 8192];
                while !sh_tcp.quit.load(Ordering::Relaxed) {
                    match tl.accept() {
                        Ok((mut s, _)) => {
                            let _ = s.set_nodelay(true);
                            let _ = s.set_nonblocking(false);
                            let mut hdr_b = [0u8; 4];
                            while s.read_exact(&mut hdr_b).is_ok() {
                                let len = u32::from_le_bytes(hdr_b) as usize;
                                if len == 0 || len > buf.len() {
                                    break;
                                }
                                if s.read_exact(&mut buf[..len]).is_err() {
                                    break;
                                }
                                if s.write_all(&buf[..len]).is_err() {
                                    break;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            }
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
        eprintln!("mrv327_card: ready (bar4_pa={bar4_pa:#x}, dpi={dma_dev}, ctrl=:{CTRL_PORT}, tcp_echo=:{TCP_ECHO_PORT})");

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
                                    let a0: u64 = parts[3].parse().unwrap_or(64);
                                    let a1: u64 = parts[4].parse().unwrap_or(0);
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
                                    sh.host_mz_iova.store(host_iova, Ordering::Release);
                                    sh.app_mode.store(mode, Ordering::Release);
                                    sh.arg0.store(a0, Ordering::Release);
                                    sh.arg1.store(a1, Ordering::Release);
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
                                    writeln!(stream, "STATS {}", sh.sent.load(Ordering::Acquire))?;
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
        let _ = tcp_thread.join();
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
        eprintln!("mrv327_card: clean exit, BAR4 slot 15 and PEM0 regions restored.");
        Ok(())
    }
}
