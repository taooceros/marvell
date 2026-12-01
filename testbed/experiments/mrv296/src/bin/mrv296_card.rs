//! MRV-296 CN106 card-side engine for `eth0` RPM0 100G PCS loopback (`lpbk_mode = 1`)
//! E2E latency measurement.
//!
//! Supports:
//! - `split_1_1` (`-l 3,4`): 1 TX core (`BAR4 MT_NORMAL_NC -> NIX0 vec4 STEORL`) +
//!   1 RX core (`NIX0 s3d 1-line CQE -> PEM0 WC -> host rx_zone`).
//! - `mixed_1c` (`-l 3`): 1 card core polling both BAR4 TX and NIX0 RX.
//! - Runtime mode switch via `CTRL_MODE`:
//!   - `MODE_LPBK_RPM0 (0)`: full `NIX0 TX -> RPM0 100G PCS loopback -> NIX0 RX`
//!   - `MODE_BYPASS (1)`: direct `BAR4 -> PEM0 WC` reflection (no NIX/RPM) for exact breakdown.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv296_card runs on the aarch64 CN106 card");
    std::process::exit(2);
}

#[cfg(target_arch = "aarch64")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::error::Error;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use clap::Parser;
    use dpdk::{Cn10kRxqInfo, Cn10kTxqInfo, Eal, Mempool, Memzone, Port, PortConfigEx};
    use dpdk_sys as ffi;
    use mrv279::cn106::{dsb_st_inline, steorl_inline};
    use mrv279::zc::vec4_steor_args;
    use mrv282::cn106_raw::{load_u32_nc, store_vec4_60_const};
    use mrv283::cn106_rx::{
        NpaLmtFreer, clear_cqe_w8_w9, dmb_ishld, dmb_oshst, ldar_u64, ldadda_cq_status,
        load_cqe_w8_w9, load64_4x_ldp, write_cq_door,
    };
    use mrv296::{
        CTRL_CARD_CORES, CTRL_CARD_GEN, CTRL_HOST_GEN, CTRL_MODE, CTRL_PKT_LEN, CTRL_RX_ZONE_IOVA,
        MODE_BYPASS, MODE_LPBK_RPM0, RING_BYTES, ctrl32_offset, lines_for_l2, pack_ctrl32,
        slot_offset,
    };
    use testbed::bar4_nc::Bar4NcMapping;
    use testbed::inline::{NONCE_OFFSET, READY, READY_OFFSET, SLOT, SLOT_BYTES};
    use testbed::lease;
    use testbed::mmio::{
        Bar4Window, OUTBOUND_REGION_BYTES, OutboundWindow, restore_defaults, store64_gathered,
    };
    use testbed::rt::lock_all_memory;

    const ETH_RX_DESC: u16 = 2048;
    const ETH_POOL_MBUFS: u32 = 4095;
    const ETH_POOL_BUF_SIZE: u16 = 2048 + 128; // fits up to 1500 B L2 frames
    const OUTBOUND_REGION_IDX: usize = 255;

    #[derive(Parser, Debug)]
    #[command(name = "mrv296_card")]
    struct Args {
        /// Card 100GbE PCI device (`eth0`).
        #[arg(long, default_value = "0002:02:00.0")]
        eth_dev: String,
        /// BAR4 lease control listen address.
        #[arg(long, default_value = "0.0.0.0:7526")]
        control: String,
        /// BAR4 `MT_NORMAL_NC` device path.
        #[arg(long, default_value = "/dev/bar4_mair")]
        bar4_nc_dev: String,
        /// Restore firmware defaults and exit.
        #[arg(long)]
        restore: bool,
        /// Extra EAL arguments (after `--`).
        #[arg(last = true)]
        eal_args: Vec<String>,
    }

    struct Vec4Emitter {
        txq_info: Cn10kTxqInfo,
        sq_hi: u64,
        lmt_base: usize,
        io_addr: u64,
        lmt_id: u16,
        fc_local: i64,
        bank_off: u16,
        prev_bank_inflight: bool,
    }

    impl Vec4Emitter {
        fn new(txq_info: Cn10kTxqInfo, lcore_id: u32) -> Self {
            let sq_hi = txq_info.send_hdr_w0 & 0xFFFF_F000_0000_0000u64;
            Self {
                sq_hi,
                lmt_base: txq_info.lmt_base as usize,
                io_addr: txq_info.io_addr,
                lmt_id: (lcore_id as u16) << 5,
                txq_info,
                fc_local: 0,
                bank_off: 0,
                prev_bank_inflight: false,
            }
        }

        #[inline(always)]
        fn ensure_fc(&mut self, need: usize) -> bool {
            if self.fc_local < need as i64 {
                let mut spins = 0u32;
                loop {
                    let raw = unsafe { ffi::dpdk_sys_cn10k_tx_fc_avail(&self.txq_info) };
                    self.fc_local = raw - 128;
                    if self.fc_local >= need as i64 {
                        break;
                    }
                    spins += 1;
                    if spins > 2_000_000 {
                        return false;
                    }
                    std::hint::spin_loop();
                }
            }
            self.fc_local -= need as i64;
            true
        }

        #[inline(always)]
        fn send_one(&mut self, frame_iova: u64, l2_len: u64) -> bool {
            if !self.ensure_fc(1) {
                return false;
            }
            let cur_lmt = self.lmt_id + self.bank_off;
            let hdr_w0 = self.sq_hi | (1u64 << 40) | (1u64 << 19) | l2_len;
            let sg_w0 = (4u64 << 60) | (1u64 << 48) | l2_len;
            let (steor_data, steor_pa) = vec4_steor_args(self.io_addr, cur_lmt, 1);
            unsafe {
                if self.prev_bank_inflight {
                    dsb_st_inline();
                }
                store_vec4_60_const(self.lmt_base, cur_lmt, 0, hdr_w0, sg_w0, frame_iova);
                steorl_inline(steor_data, steor_pa);
            }
            self.bank_off ^= 16;
            self.prev_bank_inflight = true;
            true
        }

        #[inline(always)]
        fn sync_before_shared_lmt(&mut self) {
            if self.prev_bank_inflight {
                unsafe { dsb_st_inline() };
                self.prev_bank_inflight = false;
            }
        }
    }

    struct RawCqState {
        desc: usize,
        cq_door: *mut u64,
        cq_status: *mut u64,
        wdata: u64,
        qmask: u32,
        head: u32,
        data_off: u64,
        pkts_since_wd: u64,
    }

    impl RawCqState {
        fn from_info(info: Cn10kRxqInfo) -> Self {
            Self {
                desc: info.desc as usize,
                cq_door: info.cq_door as *mut u64,
                cq_status: info.cq_status as *mut u64,
                wdata: info.wdata,
                qmask: info.qmask,
                head: info.head,
                data_off: info.data_off as u64,
                pkts_since_wd: 0,
            }
        }

        #[inline(always)]
        fn try_poll_one(
            &mut self,
            expected_l2_len: usize,
            rx_zone_wc: *mut u8,
            freer: &mut NpaLmtFreer,
            rx_count: &mut u64,
        ) -> bool {
            let cq_ptr = (self.desc + ((self.head as usize) << 7)) as *mut u8;
            let (w8, w9) = unsafe { load_cqe_w8_w9(cq_ptr) };
            if w8 == 0 || w9 == 0 {
                return false;
            }
            unsafe { dmb_ishld() };

            let segs = ((w8 >> 48) & 0x3) as usize;
            let pkt_len = (w8 & 0xFFFF) as usize;

            if segs == 1 && pkt_len == expected_l2_len {
                let pkt_ptr = w9 as *const u8;
                let seq = unsafe { (pkt_ptr.add(16) as *const u64).read_unaligned() };
                if seq > 0 {
                    let s_off = slot_offset(seq);
                    let dst = unsafe { rx_zone_wc.add(s_off) };
                    let n_lines = lines_for_l2(expected_l2_len);
                    let ctrl = pack_ctrl32(seq);
                    if n_lines == 1 {
                        let mut w = unsafe { load64_4x_ldp(pkt_ptr) };
                        w[7] = (w[7] & 0x0000_0000_FFFF_FFFF) | ((ctrl as u64) << 32);
                        unsafe { store64_gathered(dst, &w) };
                    } else {
                        for line in 0..(n_lines - 1) {
                            let w = unsafe { load64_4x_ldp(pkt_ptr.add(line * 64)) };
                            unsafe { store64_gathered(dst.add(line * 64), &w) };
                        }
                        unsafe { dmb_oshst() };
                        let mut last = unsafe { load64_4x_ldp(pkt_ptr.add((n_lines - 1) * 64)) };
                        last[7] = (last[7] & 0x0000_0000_FFFF_FFFF) | ((ctrl as u64) << 32);
                        unsafe { store64_gathered(dst.add((n_lines - 1) * 64), &last) };
                    }
                    *rx_count += 1;
                }
                freer.push(w9 - self.data_off);
                freer.flush();
                unsafe {
                    clear_cqe_w8_w9(cq_ptr);
                    dmb_oshst();
                    write_cq_door(self.cq_door, self.wdata, 1);
                }
                self.head = (self.head + 1) & self.qmask;
                self.pkts_since_wd += 1;
                if (self.pkts_since_wd & 0xFFFF) == 0 {
                    let _ = unsafe { ldadda_cq_status(self.cq_status, self.wdata) };
                }
                true
            } else {
                let cq64 = cq_ptr as *mut u64;
                let w0 = unsafe { ldar_u64(cq64) };
                let ctype = w0 >> 60;
                if ctype == 1 && segs > 0 && w9 != 0 {
                    freer.push(w9 - self.data_off);
                    for s in 1..segs.min(3) {
                        let seg_ptr = unsafe { ldar_u64(cq64.add(9 + s)) };
                        if seg_ptr != 0 {
                            freer.push(seg_ptr - 128);
                        }
                    }
                    freer.flush();
                }
                for w in 0..16 {
                    unsafe { cq64.add(w).write_volatile(0) };
                }
                unsafe {
                    dmb_oshst();
                    write_cq_door(self.cq_door, self.wdata, 1);
                }
                self.head = (self.head + 1) & self.qmask;
                true
            }
        }
    }

    struct Shared {
        quit: AtomicBool,
        active_gen: AtomicU64,
        active_l2_len: AtomicUsize,
        active_mode: AtomicU64,
        rx_zone_wc_ptr: AtomicUsize,
    }

    impl Shared {
        fn new() -> Self {
            Self {
                quit: AtomicBool::new(false),
                active_gen: AtomicU64::new(0),
                active_l2_len: AtomicUsize::new(60),
                active_mode: AtomicU64::new(MODE_LPBK_RPM0),
                rx_zone_wc_ptr: AtomicUsize::new(0),
            }
        }
    }

    #[inline(always)]
    unsafe fn reflect_bypass_slot(
        bar4_nc_base: *const u8,
        rx_zone_wc: *mut u8,
        s_off: usize,
        l2_len: usize,
        ctrl: u32,
    ) {
        let src = unsafe { bar4_nc_base.add(s_off) };
        let dst = unsafe { rx_zone_wc.add(s_off) };
        let n_lines = lines_for_l2(l2_len);
        if n_lines == 1 {
            let mut w = unsafe { load64_4x_ldp(src) };
            w[7] = (w[7] & 0x0000_0000_FFFF_FFFF) | ((ctrl as u64) << 32);
            unsafe { store64_gathered(dst, &w) };
        } else {
            for line in 0..(n_lines - 1) {
                let w = unsafe { load64_4x_ldp(src.add(line * 64)) };
                unsafe { store64_gathered(dst.add(line * 64), &w) };
            }
            unsafe { dmb_oshst() };
            let mut last = unsafe { load64_4x_ldp(src.add((n_lines - 1) * 64)) };
            last[7] = (last[7] & 0x0000_0000_FFFF_FFFF) | ((ctrl as u64) << 32);
            unsafe { store64_gathered(dst.add((n_lines - 1) * 64), &last) };
        }
    }

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args = Args::parse();
        if args.restore {
            let actions = restore_defaults(SLOT)?;
            for a in actions {
                eprintln!("restore: {a}");
            }
            return Ok(());
        }

        let mut eal_argv = vec!["mrv296_card".to_string()];
        eal_argv.extend(args.eal_args.iter().cloned());
        if !eal_argv.iter().any(|a| a == "-a" || a == "--allow") {
            eal_argv.push("-a".to_string());
            eal_argv.push(args.eth_dev.clone());
        }
        let (eal, _) = Eal::init(eal_argv)?;
        let n_cores = eal.lcores();
        if n_cores == 0 {
            return Err("need at least 1 EAL lcore".into());
        }
        eprintln!("mrv296_card: n_cores={n_cores}, dev={}", args.eth_dev);

        let eth_id = Port::by_name(&eal, &args.eth_dev)?;
        let eth_sock = Port::socket_of(&eal, eth_id);
        let rx_pool = Mempool::new_with_cache(
            &eal,
            "m296_rxp",
            ETH_POOL_MBUFS,
            0,
            ETH_POOL_BUF_SIZE,
            eth_sock,
        )?;
        let cfg = PortConfigEx {
            mtu: 1500,
            lpbk_mode: true,
            rx_scatter: false,
            rx_udp_cksum: false,
            rx_ipv4_cksum: false,
            rx_keep_crc: false,
            tx_multi_segs: false,
        };
        let mut eth_port = Port::start_ex(&eal, eth_id, &rx_pool, 1, ETH_RX_DESC, cfg)?;
        eth_port.disable_flow_ctrl()?;
        eth_port.promiscuous()?;

        let rxq_info = eth_port.cn10k_rxq_info(0).ok_or("cn10k_rxq_info failed")?;
        let txq_info = eth_port.tx_queues()[0].cn10k_info().ok_or("cn10k_txq_info failed")?;
        let aura_handle = rx_pool.pool_id();
        let lmt_base = txq_info.lmt_base;

        let shared = Arc::new(Shared::new());
        {
            let sh = Arc::clone(&shared);
            ctrlc::set_handler(move || sh.quit.store(true, Ordering::Relaxed))?;
        }

        let bar4_mz =
            Memzone::reserve_contiguous(&eal, "m296_bar4", SLOT_BYTES, eth_sock, SLOT_BYTES as u32)?;
        unsafe {
            std::ptr::write_bytes(bar4_mz.as_ptr(), 0, SLOT_BYTES);
            bar4_mz.as_ptr().add(READY_OFFSET).cast::<u64>().write_volatile(READY);
            bar4_mz.as_ptr().add(NONCE_OFFSET).cast::<u64>().write_volatile(0);
            bar4_mz
                .as_ptr()
                .add(CTRL_CARD_CORES)
                .cast::<u64>()
                .write_volatile(n_cores as u64);
        }
        let bar4_pa = bar4_mz
            .phys_addr()
            .ok_or("rte_mem_virt2phy failed on BAR4 memzone")?;
        let bar4_iova = bar4_mz.iova();
        let bar4_nc = Bar4NcMapping::open_and_map(&args.bar4_nc_dev, bar4_mz.as_ptr(), bar4_pa)?;
        let bar4_nc_ptr = bar4_nc.as_ptr();

        let _bar4_win = Bar4Window::claim(SLOT, bar4_pa)?;
        let mut outbound = OutboundWindow::claim(OUTBOUND_REGION_IDX, 0, 1, true)?;

        lock_all_memory()?;

        let bar4_nc_addr = bar4_nc_ptr as usize;
        let listener = TcpListener::bind(&args.control)?;
        let nonce_ref: &AtomicU64 =
            unsafe { &*(bar4_mz.as_ptr().add(NONCE_OFFSET) as *const AtomicU64) };

        let lease_result: Result<(), Box<dyn Error>> = std::thread::scope(|scope| {
            let lease_srv = lease::serve(scope, listener, nonce_ref)?;
            eprintln!("mrv296_card: ready (lpbk_mode=1, bar4_pa=0x{bar4_pa:x})");

            // Control-plane poller thread: watches CTRL_HOST_GEN and retargets PEM0 WC window.
            let sh_ctrl = Arc::clone(&shared);
            let ctrl_handle = scope.spawn(move || {
                let mut last_gen = 0u64;
                while !sh_ctrl.quit.load(Ordering::Relaxed) {
                    let hgen = unsafe {
                        ((bar4_nc_addr + CTRL_HOST_GEN) as *const u64).read_volatile()
                    };
                    if hgen != last_gen && hgen != 0 {
                        let iova = unsafe {
                            ((bar4_nc_addr + CTRL_RX_ZONE_IOVA) as *const u64).read_volatile()
                        };
                        let pkt_len = unsafe {
                            ((bar4_nc_addr + CTRL_PKT_LEN) as *const u64).read_volatile()
                        } as usize;
                        let mode = unsafe {
                            ((bar4_nc_addr + CTRL_MODE) as *const u64).read_volatile()
                        };
                        sh_ctrl.rx_zone_wc_ptr.store(0, Ordering::Release);
                        std::thread::sleep(Duration::from_millis(5));
                        // Clear BAR4 ring slots via MT_NORMAL_NC before acking new generation.
                        unsafe {
                            let p = bar4_nc_addr as *mut u64;
                            for i in 0..(RING_BYTES / 8) {
                                p.add(i).write_volatile(0);
                            }
                            dmb_oshst();
                        }
                        let region_mask = (OUTBOUND_REGION_BYTES as u64) - 1;
                        let region_base = iova & !region_mask;
                        let map_off = (iova & region_mask) as usize;
                        if let Err(e) = outbound.retarget_range(region_base, map_off, RING_BYTES) {
                            eprintln!("mrv296_card: outbound retarget failed: {e}");
                        } else {
                            sh_ctrl.active_l2_len.store(pkt_len.clamp(60, 1496), Ordering::Release);
                            sh_ctrl.active_mode.store(mode, Ordering::Release);
                            sh_ctrl
                                .rx_zone_wc_ptr
                                .store(outbound.as_ptr() as usize, Ordering::Release);
                            sh_ctrl.active_gen.store(hgen, Ordering::Release);
                            unsafe {
                                ((bar4_nc_addr + CTRL_CARD_GEN) as *mut u64).write_volatile(hgen);
                            }
                            last_gen = hgen;
                            eprintln!(
                                "mrv296_card: gen={hgen} mode={} l2_len={pkt_len} rx_iova=0x{iova:x}",
                                if mode == MODE_BYPASS { "bypass" } else { "lpbk_rpm0" }
                            );
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = outbound.detach();
            });

            let inputs: Vec<()> = vec![(); n_cores];
            eal.on_each_lcore(inputs, |idx, ()| {
                let lcore_id = Eal::current_lcore_id();
                if n_cores >= 2 {
                    if idx == 1 {
                        // RX core
                        let mut cq = RawCqState::from_info(rxq_info);
                        let mut freer = NpaLmtFreer::new(aura_handle, lmt_base, lcore_id);
                        let mut rx_count = 0u64;
                        while !shared.quit.load(Ordering::Relaxed) {
                            let wc_addr = shared.rx_zone_wc_ptr.load(Ordering::Acquire);
                            if wc_addr == 0 {
                                std::hint::spin_loop();
                                continue;
                            }
                            if shared.active_mode.load(Ordering::Relaxed) == MODE_BYPASS {
                                std::thread::sleep(Duration::from_micros(50));
                                continue;
                            }
                            let l2_len = shared.active_l2_len.load(Ordering::Relaxed);
                            cq.try_poll_one(l2_len, wc_addr as *mut u8, &mut freer, &mut rx_count);
                        }
                        eprintln!("mrv296_card[rx lcore={lcore_id}]: rx_count={rx_count}");
                    } else if idx == 0 {
                        // TX core
                        let mut emitter = Vec4Emitter::new(txq_info, lcore_id);
                        let mut cur_gen = 0u64;
                        let mut seq = 1u64;
                        let mut tx_count = 0u64;
                        while !shared.quit.load(Ordering::Relaxed) {
                            let g = shared.active_gen.load(Ordering::Acquire);
                            if g == 0 {
                                std::hint::spin_loop();
                                continue;
                            }
                            if g != cur_gen {
                                cur_gen = g;
                                seq = 1;
                            }
                            let wc_addr = shared.rx_zone_wc_ptr.load(Ordering::Acquire);
                            if wc_addr == 0 {
                                std::hint::spin_loop();
                                continue;
                            }
                            let l2_len = shared.active_l2_len.load(Ordering::Relaxed);
                            let mode = shared.active_mode.load(Ordering::Relaxed);
                            let s_off = slot_offset(seq);
                            let c_off = s_off + ctrl32_offset(l2_len);
                            let expected_ctrl = pack_ctrl32(seq);
                            let got = unsafe { load_u32_nc((bar4_nc_addr + c_off) as *const u8) };
                            if got == expected_ctrl {
                                if mode == MODE_BYPASS {
                                    unsafe {
                                        reflect_bypass_slot(
                                            bar4_nc_addr as *const u8,
                                            wc_addr as *mut u8,
                                            s_off,
                                            l2_len,
                                            expected_ctrl,
                                        );
                                    }
                                } else {
                                    let _ = emitter.send_one(bar4_iova + (s_off as u64), l2_len as u64);
                                }
                                seq = seq.wrapping_add(1);
                                tx_count += 1;
                            }
                        }
                        eprintln!("mrv296_card[tx lcore={lcore_id}]: tx_count={tx_count}");
                    }
                } else {
                    // mixed_1c: single core polls both BAR4 TX and NIX0 RX
                    let mut emitter = Vec4Emitter::new(txq_info, lcore_id);
                    let mut cq = RawCqState::from_info(rxq_info);
                    let mut freer = NpaLmtFreer::new(aura_handle, lmt_base, lcore_id);
                    let mut cur_gen = 0u64;
                    let mut seq = 1u64;
                    let mut tx_count = 0u64;
                    let mut rx_count = 0u64;
                    while !shared.quit.load(Ordering::Relaxed) {
                        let g = shared.active_gen.load(Ordering::Acquire);
                        if g == 0 {
                            std::hint::spin_loop();
                            continue;
                        }
                        if g != cur_gen {
                            cur_gen = g;
                            seq = 1;
                        }
                        let wc_addr = shared.rx_zone_wc_ptr.load(Ordering::Acquire);
                        if wc_addr == 0 {
                            std::hint::spin_loop();
                            continue;
                        }
                        let l2_len = shared.active_l2_len.load(Ordering::Relaxed);
                        let mode = shared.active_mode.load(Ordering::Relaxed);

                        let s_off = slot_offset(seq);
                        let c_off = s_off + ctrl32_offset(l2_len);
                        let expected_ctrl = pack_ctrl32(seq);
                        let got = unsafe { load_u32_nc((bar4_nc_addr + c_off) as *const u8) };
                        if got == expected_ctrl {
                            if mode == MODE_BYPASS {
                                unsafe {
                                    reflect_bypass_slot(
                                        bar4_nc_addr as *const u8,
                                        wc_addr as *mut u8,
                                        s_off,
                                        l2_len,
                                        expected_ctrl,
                                    );
                                }
                            } else {
                                let _ = emitter.send_one(bar4_iova + (s_off as u64), l2_len as u64);
                                emitter.sync_before_shared_lmt();
                            }
                            seq = seq.wrapping_add(1);
                            tx_count += 1;
                        }
                        if mode == MODE_LPBK_RPM0 {
                            cq.try_poll_one(l2_len, wc_addr as *mut u8, &mut freer, &mut rx_count);
                        }
                    }
                    eprintln!(
                        "mrv296_card[mixed lcore={lcore_id}]: tx_count={tx_count} rx_count={rx_count}"
                    );
                }
            });

            let _ = ctrl_handle.join();
            lease_srv.close();
            Ok(())
        });

        let st = eth_port.stats();
        if let Ok(s) = st {
            eprintln!(
                "mrv296_card: eth0 stats ipkts={} opkts={} imissed={} ierrors={} oerrors={} rx_nombuf={}",
                s.ipackets, s.opackets, s.imissed, s.ierrors, s.oerrors, s.rx_nombuf
            );
        }
        // Explicitly disable RPM0 PCS loopback before closing port!
        if let Err(e) = eth_port.disable_loopback() {
            eprintln!("mrv296_card: disable_loopback warning: {e}");
        }
        drop(eth_port);
        lease_result
    }
}
