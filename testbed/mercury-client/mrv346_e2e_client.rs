//! MRV-346 100GbE Raw-Ethernet (`IBV_QPT_RAW_PACKET`) 4-Tenant Loom Traffic Generator
//! running on `mercury` (`mlx5_2`, NUMA 0 cores 4..11, linked with `mrv282_raw_verbs_shim.c`).
//!
//! Sends:
//! - Thread 0 (`cpu 10`): T0 closed-loop W=1 64 B RPC (dst_port=4000, src_mac=02:34:60:00:00:00),
//!   measures real end-to-end 100GbE RTT (mercury -> CN106 NIX0 -> saturn host -> CN106 NIX0 -> mercury).
//! - Threads 1..=tx_threads (`cpu 4..`): equal 1:1:1 line-rate 64 B UDP floods for
//!   T1 (dst_port=4001), T2 (dst_port=4002), T3 (dst_port=4003) with RSS-spreading src_ports.
//!
//! Compile on `mercury`:
//!   gcc -O3 -c mrv282_raw_verbs_shim.c -o mrv282_raw_verbs_shim.o
//!   rustc -O -D warnings mrv346_e2e_client.rs -C link-arg=mrv282_raw_verbs_shim.o \
//!         -C link-arg=-libverbs -o mrv346_e2e_client

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const RAW_PKT_BYTES: usize = 60;
const RX_SLOTS: u32 = 2048;
const RX_STRIDE: u32 = 128;
const TX_SLOTS: u32 = 2048;
const TX_STRIDE: u32 = 128;

const CN106_DST_MAC: [u8; 6] = [0x40, 0x60, 0x5a, 0x02, 0xed, 0x68];
const T0_SRC_MAC: [u8; 6] = [0x02, 0x34, 0x60, 0x00, 0x00, 0x00];
const BASE_UDP_PORT: u16 = 4000;
const MAGIC_REQ: u16 = 0x3460;
const MAGIC_REP: u16 = 0x3461;

#[repr(C)]
struct RawClient {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RxComp {
    slot: u32,
    byte_len: u32,
    status: i32,
}

unsafe extern "C" {
    fn raw_open(
        dev_name: *const i8,
        match_src_mac: *const u8,
        rx_slots: u32,
        rx_stride: u32,
        tx_slots: u32,
        tx_stride: u32,
    ) -> *mut RawClient;
    fn raw_rx_buf(r: *mut RawClient) -> *mut u8;
    fn raw_tx_buf(r: *mut RawClient) -> *mut u8;
    fn raw_post_send_batch(
        r: *mut RawClient,
        tx_slots: *const u32,
        lens: *const u32,
        count: i32,
        force_sig: i32,
    ) -> i32;
    fn raw_drain_send_cq(r: *mut RawClient) -> i32;
    fn raw_poll_rx(r: *mut RawClient, out: *mut RxComp, max_n: i32) -> i32;
    fn raw_repost_rx_batch(r: *mut RawClient, slots: *const u32, count: i32) -> i32;
    fn raw_close(r: *mut RawClient);
    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const u64) -> i32;
}

#[inline(always)]
fn rdtsc_after_loads() -> u64 {
    let mut aux: u32 = 0;
    unsafe { std::arch::x86_64::__rdtscp(&mut aux) }
}

fn calibrate_tsc_ghz() -> f64 {
    let t0 = Instant::now();
    let c0 = rdtsc_after_loads();
    std::thread::sleep(Duration::from_millis(50));
    let c1 = rdtsc_after_loads();
    (c1.wrapping_sub(c0) as f64) / (t0.elapsed().as_secs_f64() * 1e9)
}

fn pin_cpu(cpu: usize) {
    let mut mask = [0u64; 16];
    mask[cpu / 64] = 1u64 << (cpu % 64);
    unsafe {
        let _ = sched_setaffinity(0, std::mem::size_of_val(&mask), mask.as_ptr());
    }
}

fn build_frame(src_mac: [u8; 6], src_ip_last: u8, src_port: u16, dst_port: u16) -> [u8; RAW_PKT_BYTES] {
    let mut f = [0u8; RAW_PKT_BYTES];
    f[0..6].copy_from_slice(&CN106_DST_MAC);
    f[6..12].copy_from_slice(&src_mac);
    f[12] = 0x08;
    f[13] = 0x00;
    // IPv4 (20 B)
    f[14] = 0x45;
    f[16..18].copy_from_slice(&(46u16).to_be_bytes());
    f[22] = 64;
    f[23] = 17; // UDP
    f[26..30].copy_from_slice(&[10, 34, 6, src_ip_last]);
    f[30..34].copy_from_slice(&[10, 34, 6, 100]);
    let mut sum = 0u32;
    for i in (14..34).step_by(2) {
        sum += u16::from_be_bytes([f[i], f[i + 1]]) as u32;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    f[24..26].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    // UDP (8 B)
    f[34..36].copy_from_slice(&src_port.to_be_bytes());
    f[36..38].copy_from_slice(&dst_port.to_be_bytes());
    f[38..40].copy_from_slice(&(26u16).to_be_bytes());
    f[42..44].copy_from_slice(&MAGIC_REQ.to_le_bytes());
    f
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut dev = "mlx5_2".to_string();
    let mut tx_threads: usize = 6;
    let mut warmup_s: f64 = 0.6;
    let mut duration_s: f64 = 2.0;
    let mut target_bulk_mpps: f64 = 0.0; // 0 = unpaced line-rate per thread

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dev" => {
                i += 1;
                dev = args[i].clone();
            }
            "--tx-threads" => {
                i += 1;
                tx_threads = args[i].parse().unwrap();
            }
            "--warmup-s" => {
                i += 1;
                warmup_s = args[i].parse().unwrap();
            }
            "--duration-s" => {
                i += 1;
                duration_s = args[i].parse().unwrap();
            }
            "--target-bulk-mpps" => {
                i += 1;
                target_bulk_mpps = args[i].parse().unwrap();
            }
            _ => {}
        }
        i += 1;
    }

    pin_cpu(10);
    let tsc_ghz = calibrate_tsc_ghz();
    let stop = Arc::new(AtomicBool::new(false));
    let total_threads = 1 + tx_threads;
    let barrier = Arc::new(Barrier::new(total_threads));

    let mut t0_tx = 0u64;
    let mut t0_rx = 0u64;
    let mut t0_timeouts = 0u64;
    let mut t0_bad = 0u64;
    let mut t0_lat: Vec<f64> = Vec::new();
    let mut bulk_tx_total = [0u64; 3]; // T1, T2, T3 during measurement

    std::thread::scope(|scope| {
        // Bulk flood threads (T1, T2, T3 in exact 1:1:1 round-robin)
        let mut bulk_handles = Vec::with_capacity(tx_threads);
        for tidx in 0..tx_threads {
            let dev_c = CString::new(dev.as_str()).unwrap();
            let b = barrier.clone();
            let st = stop.clone();
            let cpu = 4 + (tidx % 6);
            let per_thr_mpps = if target_bulk_mpps > 0.0 && tx_threads > 0 {
                target_bulk_mpps / (tx_threads as f64)
            } else {
                0.0
            };
            bulk_handles.push(scope.spawn(move || -> [u64; 3] {
                pin_cpu(cpu);
                let mac = [0x02, 0x34, 0x60, 0x00, 0x01, (tidx as u8) + 1];
                let r = unsafe {
                    raw_open(dev_c.as_ptr(), mac.as_ptr(), 64, RX_STRIDE, TX_SLOTS, TX_STRIDE)
                };
                assert!(!r.is_null(), "raw_open failed on bulk thread {tidx}");
                let tx_buf = unsafe { raw_tx_buf(r) };

                // Pre-fill 1536 TX slots (= 512 * 3) in exact 1:1:1 order (T1, T2, T3)
                // with varying src_port and src_ip so CN106 NIX0 RSS spreads evenly across 4 queues
                const RING_N: usize = 1536; // multiple of 24 and 3
                for s in 0..RING_N {
                    let tenant_off = s % 3; // 0=T1, 1=T2, 2=T3
                    let dport = BASE_UDP_PORT + 1 + tenant_off as u16;
                    let sport = 10000 + ((tidx * 64 + (s / 3)) & 0x3ff) as u16;
                    let sip = 10 + ((tidx * 16 + (s / 3)) & 0x7f) as u8;
                    let mut frame = build_frame(mac, sip, sport, dport);
                    frame[44..52].copy_from_slice(&(s as u64 + 1).to_le_bytes());
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            frame.as_ptr(),
                            tx_buf.add(s * (TX_STRIDE as usize)),
                            RAW_PKT_BYTES,
                        );
                    }
                }

                const BATCH: usize = 24; // 8x T1 + 8x T2 + 8x T3 per doorbell
                let lens = [RAW_PKT_BYTES as u32; BATCH];
                let mut slots = [0u32; BATCH];
                let mut cursor = 0usize;
                let mut sent_meas = [0u64; 3];
                let batch_interval_cyc: u64 = if per_thr_mpps > 0.0 {
                    ((BATCH as f64) * tsc_ghz * 1000.0 / per_thr_mpps).round() as u64
                } else {
                    0
                };

                b.wait();
                let t0 = Instant::now();
                let warm_dur = Duration::from_secs_f64(warmup_s);
                let mut next_tsc = rdtsc_after_loads();
                let mut iter = 0u64;

                while !st.load(Ordering::Relaxed) {
                    if batch_interval_cyc > 0 {
                        while rdtsc_after_loads() < next_tsc {
                            if st.load(Ordering::Relaxed) {
                                break;
                            }
                            std::hint::spin_loop();
                        }
                        next_tsc = next_tsc.wrapping_add(batch_interval_cyc);
                    }
                    for j in 0..BATCH {
                        slots[j] = ((cursor + j) % RING_N) as u32;
                    }
                    cursor = (cursor + BATCH) % RING_N;
                    let rc = unsafe {
                        raw_post_send_batch(r, slots.as_ptr(), lens.as_ptr(), BATCH as i32, 0)
                    };
                    if rc == 0 {
                        let el = t0.elapsed();
                        if el >= warm_dur && el < warm_dur + Duration::from_secs_f64(duration_s) {
                            sent_meas[0] += (BATCH / 3) as u64;
                            sent_meas[1] += (BATCH / 3) as u64;
                            sent_meas[2] += (BATCH / 3) as u64;
                        }
                    }
                    iter += 1;
                    if (iter & 3) == 0 {
                        unsafe { raw_drain_send_cq(r) };
                    }
                }
                unsafe {
                    raw_drain_send_cq(r);
                    raw_close(r);
                }
                sent_meas
            }));
        }

        // T0 closed-loop W=1 high-priority RPC thread (cpu 10)
        let dev_c = CString::new(dev.as_str()).unwrap();
        let r = unsafe {
            raw_open(
                dev_c.as_ptr(),
                T0_SRC_MAC.as_ptr(),
                RX_SLOTS,
                RX_STRIDE,
                TX_SLOTS,
                TX_STRIDE,
            )
        };
        assert!(!r.is_null(), "raw_open failed on T0 RPC thread");
        let rx_buf = unsafe { raw_rx_buf(r) };
        let tx_buf = unsafe { raw_tx_buf(r) };
        let t0_tmpl = build_frame(T0_SRC_MAC, 1, 14000, BASE_UDP_PORT);
        unsafe {
            std::ptr::copy_nonoverlapping(t0_tmpl.as_ptr(), tx_buf, RAW_PKT_BYTES);
        }

        barrier.wait();
        let t_begin = Instant::now();
        let warm_dur = Duration::from_secs_f64(warmup_s);
        let meas_dur = Duration::from_secs_f64(duration_s);
        let mut meas_start = t_begin;
        let mut measuring = false;

        let mut rpc_seq = 0u64;
        let mut rx_comps = [RxComp::default(); 16];
        let mut repost_slots = [0u32; 16];
        let timeout_cyc = (tsc_ghz * 1e9 * 0.005) as u64; // 5 ms reply timeout (for stalled shared-BP)

        loop {
            let now = Instant::now();
            if !measuring && now.duration_since(t_begin) >= warm_dur {
                measuring = true;
                meas_start = now;
                t0_lat.clear();
                t0_tx = 0;
                t0_rx = 0;
                t0_timeouts = 0;
                t0_bad = 0;
            }
            if measuring && now.duration_since(meas_start) >= meas_dur {
                break;
            }

            rpc_seq += 1;
            let send_tsc = rdtsc_after_loads();
            unsafe {
                std::ptr::copy_nonoverlapping(rpc_seq.to_le_bytes().as_ptr(), tx_buf.add(44), 8);
                std::ptr::copy_nonoverlapping(send_tsc.to_le_bytes().as_ptr(), tx_buf.add(52), 8);
                let slot0 = 0u32;
                let len0 = RAW_PKT_BYTES as u32;
                let _ = raw_post_send_batch(r, &slot0, &len0, 1, 1);
            }
            if measuring {
                t0_tx += 1;
            }

            // Wait for matching reply (or 5 ms timeout / end of run)
            let mut got = false;
            loop {
                let n = unsafe { raw_poll_rx(r, rx_comps.as_mut_ptr(), 16) };
                if n > 0 {
                    for k in 0..(n as usize) {
                        let s = rx_comps[k].slot;
                        repost_slots[k] = s;
                        if rx_comps[k].status == 0 && rx_comps[k].byte_len >= RAW_PKT_BYTES as u32 {
                            let pkt = unsafe {
                                std::slice::from_raw_parts(
                                    rx_buf.add((s as usize) * (RX_STRIDE as usize)),
                                    RAW_PKT_BYTES,
                                )
                            };
                            let magic = u16::from_le_bytes([pkt[42], pkt[43]]);
                            let rseq = u64::from_le_bytes(pkt[44..52].try_into().unwrap());
                            let rtsc = u64::from_le_bytes(pkt[52..60].try_into().unwrap());
                            if magic == MAGIC_REP && rseq == rpc_seq && rtsc == send_tsc {
                                let rtt_cyc = rdtsc_after_loads().wrapping_sub(rtsc);
                                if measuring {
                                    t0_rx += 1;
                                    t0_lat.push((rtt_cyc as f64) / (tsc_ghz * 1000.0));
                                }
                                got = true;
                            } else if magic != MAGIC_REP {
                                if measuring {
                                    t0_bad += 1;
                                }
                            }
                        }
                    }
                    unsafe { raw_repost_rx_batch(r, repost_slots.as_ptr(), n) };
                    if got {
                        break;
                    }
                }
                if rdtsc_after_loads().wrapping_sub(send_tsc) >= timeout_cyc {
                    if measuring {
                        t0_timeouts += 1;
                    }
                    break;
                }
                if measuring && meas_start.elapsed() >= meas_dur {
                    break;
                }
            }
            unsafe { raw_drain_send_cq(r) };
        }

        if tx_threads > 0 {
            std::thread::sleep(Duration::from_millis(800));
        }
        stop.store(true, Ordering::Release);
        unsafe { raw_close(r) };

        for h in bulk_handles {
            let s = h.join().unwrap();
            bulk_tx_total[0] += s[0];
            bulk_tx_total[1] += s[1];
            bulk_tx_total[2] += s[2];
        }
    });

    t0_lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p50 = percentile(&t0_lat, 0.50);
    let p99 = percentile(&t0_lat, 0.99);
    let p999 = percentile(&t0_lat, 0.999);
    let b1 = (bulk_tx_total[0] as f64) / duration_s / 1e6;
    let b2 = (bulk_tx_total[1] as f64) / duration_s / 1e6;
    let b3 = (bulk_tx_total[2] as f64) / duration_s / 1e6;

    println!(
        "{{\"kind\":\"mercury_e2e\",\"tx_threads\":{tx_threads},\"duration_s\":{duration_s:.3},\
\"t0_tx\":{t0_tx},\"t0_rx\":{t0_rx},\"t0_timeouts\":{t0_timeouts},\"t0_bad\":{t0_bad},\
\"t0_p50_us\":{p50:.3},\"t0_p99_us\":{p99:.3},\"t0_p999_us\":{p999:.3},\
\"bulk_tx_total_mpps\":{:.3},\"bulk_tx_t1_mpps\":{b1:.3},\"bulk_tx_t2_mpps\":{b2:.3},\"bulk_tx_t3_mpps\":{b3:.3}}}",
        b1 + b2 + b3
    );
}
