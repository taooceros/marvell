//! MRV-323: Real-hardware BlueFlame (fenced / unfenced WC / MOVDIR64B) vs unpaced BAR0 MEMIC
//! loaded latency, 1-8 core scaling, and neighbor 16 MiB L3 pointer-chase interference on `mercury`.
//!
//! Compile on mercury:
//!   gcc -O2 -Wall -Wextra -Werror -c mrv323_bf_shim.c -o /tmp/mrv323_bf_shim.o
//!   rustc --edition 2021 -O -C target-cpu=native mrv323_bf_bench.rs \
//!     -C link-arg=/tmp/mrv323_bf_shim.o -C link-arg=-libverbs -C link-arg=-lmlx5 \
//!     -o /tmp/mrv323_bf_bench

use std::arch::asm;
use std::ffi::{c_char, c_int, CString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[repr(C)]
struct BfChan {
    _opaque: [u8; 0],
}

#[repr(C)]
struct DmHandle {
    _opaque: [u8; 0],
}

extern "C" {
    fn mrv323_bf_open(dev_name: *const c_char, gid_idx: c_int) -> *mut BfChan;
    fn mrv323_bf_rx_ring(ch: *const BfChan) -> *mut u8;
    fn mrv323_bf_post(
        ch: *mut BfChan,
        slot: u32,
        seq: u64,
        tsc: u64,
        tag: u64,
        mode: c_int,
        signaled: c_int,
        do_fence: c_int,
    ) -> c_int;
    fn mrv323_bf_flush();
    fn mrv323_bf_poll_cq(ch: *mut BfChan, max_n: c_int, errs: *mut u64) -> c_int;
    fn mrv323_bf_close(ch: *mut BfChan);

    fn mrv323_dm_open(dev_name: *const c_char, max_len: usize) -> *mut DmHandle;
    fn mrv323_dm_va(h: *const DmHandle) -> *mut u8;
    fn mrv323_dm_len(h: *const DmHandle) -> usize;
    fn mrv323_dm_close(h: *mut DmHandle);

    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const [u64; 16]) -> c_int;
    fn mmap(
        addr: *mut std::ffi::c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut std::ffi::c_void;
    fn munmap(addr: *mut std::ffi::c_void, length: usize) -> c_int;
    fn madvise(addr: *mut std::ffi::c_void, length: usize, advice: c_int) -> c_int;
}

const VICTIM_CPU: usize = 8; // NUMA 0 physical core
const SENDER_CPUS: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 7]; // NUMA 0 physical cores
const RING_SLOTS: usize = 1024;
const RING_MASK: usize = RING_SLOTS - 1;
const CELL_BYTES: usize = 64;
const SIG_INTERVAL: u64 = 16;
const WIN_CAP: u64 = 256;

#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Line64([u64; 8]);

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, nomem, preserves_flags));
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[inline(always)]
fn rdtscp() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdtscp", out("eax") lo, out("edx") hi, out("ecx") _, options(nostack, nomem, preserves_flags));
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[inline(always)]
unsafe fn movdir64b(dst: *mut u8, src: *const Line64) {
    asm!(
        ".byte 0x66, 0x0f, 0x38, 0xf8, 0x02",
        in("rax") dst,
        in("rdx") src,
        options(nostack, preserves_flags),
    );
}

#[inline(always)]
fn sfence() {
    unsafe { asm!("sfence", options(nostack, preserves_flags)) };
}

fn pin_cpu(cpu: usize) {
    let mut mask = [0u64; 16];
    mask[cpu / 64] |= 1u64 << (cpu % 64);
    let rc = unsafe { sched_setaffinity(0, std::mem::size_of_val(&mask), &mask) };
    assert_eq!(rc, 0, "sched_setaffinity({cpu}) failed");
}

fn read_cpu_mhz(cpu: usize) -> f64 {
    let p = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|khz| khz / 1000.0)
        .unwrap_or(0.0)
}

#[inline(always)]
fn cell_tag(tid: u64, seq: u64) -> u64 {
    seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ tid.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ 0xa5a5_5a5a_dead_beef
}

fn calibrate_tsc_hz() -> f64 {
    let t0 = Instant::now();
    let c0 = rdtsc();
    thread::sleep(Duration::from_millis(200));
    let c1 = rdtsc();
    let dt = t0.elapsed().as_secs_f64();
    (c1 - c0) as f64 / dt
}

/// Independent 16 MiB L3 pointer-chase victim on NUMA 0 `cpu8` (32-hop burst latency in ns).
fn run_l3_victim(
    stop: Arc<AtomicBool>,
    measuring: Arc<AtomicBool>,
    tsc_hz: f64,
) -> thread::JoinHandle<(f64, f64, f64)> {
    thread::spawn(move || {
        pin_cpu(VICTIM_CPU);
        const LINES: usize = (16 << 20) / 64; // 262,144 cache lines = 16 MiB
        let mut perm: Vec<usize> = (0..LINES).collect();
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for i in (1..LINES).rev() {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let j = (rng as usize) % (i + 1);
            perm.swap(i, j);
        }
        const BYTES: usize = LINES * 64;
        // PROT_READ|PROT_WRITE=3, MAP_PRIVATE|MAP_ANONYMOUS=0x22, MADV_HUGEPAGE=14
        let raw = unsafe { mmap(ptr::null_mut(), BYTES, 3, 0x22, -1, 0) };
        assert!(!raw.is_null() && raw as isize != -1, "mmap 16MiB failed");
        unsafe { madvise(raw, BYTES, 14) };
        let next = unsafe { std::slice::from_raw_parts_mut(raw as *mut usize, LINES * 8) };
        for i in 0..LINES {
            next[perm[i] * 8] = perm[(i + 1) % LINES] * 8;
        }
        // Warm up L3 & boost cpu8 frequency
        let mut idx = 0usize;
        for _ in 0..(LINES * 4) {
            idx = unsafe { *next.get_unchecked(idx) };
        }
        let mut samples_ns: Vec<f64> = Vec::with_capacity(65536);
        let mut mhz = 0.0;
        let mut sampled_mhz = false;
        let mut alu = 0x1234_5678_9abc_def0u64;
        while !stop.load(Ordering::Relaxed) {
            // Brief ALU work outside timed window keeps HWP powersave core+uncore at turbo
            for _ in 0..512 {
                alu = alu.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            }
            std::hint::black_box(alu);
            let t0 = rdtsc();
            for _ in 0..32 {
                idx = unsafe { *next.get_unchecked(idx) };
            }
            let t1 = rdtscp();
            std::hint::black_box(idx);
            if measuring.load(Ordering::Relaxed) {
                if !sampled_mhz {
                    mhz = read_cpu_mhz(VICTIM_CPU);
                    sampled_mhz = true;
                }
                if samples_ns.len() < 65536 {
                    let per_hop_ns = ((t1.saturating_sub(t0) as f64) * 1e9 / tsc_hz) / 32.0;
                    samples_ns.push(per_hop_ns);
                }
            }
        }
        unsafe { munmap(raw, BYTES) };
        if samples_ns.is_empty() {
            return (0.0, 0.0, mhz);
        }
        samples_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = samples_ns.iter().sum::<f64>() / samples_ns.len() as f64;
        let p99 = samples_ns[(samples_ns.len() * 99) / 100];
        (mean, p99, mhz)
    })
}

#[derive(Clone, Copy, Debug)]
enum BfMode {
    Ibv = 0,
    Fenced = 1,
    UnfencedB16 = 2,
    Movdir64bB16 = 3,
}

impl BfMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ibv => "bf_ibv",
            Self::Fenced => "bf_fenced",
            Self::UnfencedB16 => "bf_unfenced",
            Self::Movdir64bB16 => "bf_movdir64b",
        }
    }
}

fn emit_line(out: &mut Option<fs::File>, line: &str) {
    println!("{line}");
    if let Some(f) = out.as_mut() {
        let _ = writeln!(f, "{line}");
        let _ = f.flush();
    }
}

fn run_loaded_lat(
    dev: &str,
    mode: BfMode,
    offered_mpps: f64,
    warmup_s: f64,
    duration_s: f64,
    tsc_hz: f64,
    out: &mut Option<fs::File>,
) {
    pin_cpu(SENDER_CPUS[0]);
    let cdev = CString::new(dev).unwrap();
    let ch = unsafe { mrv323_bf_open(cdev.as_ptr(), 3) };
    assert!(!ch.is_null(), "mrv323_bf_open({dev}) failed");
    let rx_ring = unsafe { mrv323_bf_rx_ring(ch) };

    let v_stop = Arc::new(AtomicBool::new(false));
    let v_meas = Arc::new(AtomicBool::new(false));
    let vh = run_l3_victim(v_stop.clone(), v_meas.clone(), tsc_hz);

    let inter_arrival_tsc = tsc_hz / (offered_mpps * 1e6);
    let warmup_dur = Duration::from_secs_f64(warmup_s);
    let meas_dur = Duration::from_secs_f64(duration_s);
    let t_begin = Instant::now();
    let mut meas_start = Instant::now();
    let mut measuring = false;

    let mut next_seq = 1u64;
    let mut done_seq = 0u64;
    let mut cq_comp = 0u64;
    let mut warmup_done = 0u64;
    let mut next_send_tsc = rdtsc() as f64;
    let mut last_send_tsc = next_send_tsc;
    let mut unflushed: u32 = 0;
    let idle_flush_tsc = 0.5e-6 * tsc_hz;
    let mut lat_us: Vec<f64> = Vec::with_capacity(200_000);
    let mut corrupt = 0u64;
    let mut wc_errs = 0u64;
    let mut post_errs = 0u64;
    let mut cpu0_mhz = 0.0;

    loop {
        let now_inst = Instant::now();
        if !measuring && now_inst.duration_since(t_begin) >= warmup_dur {
            measuring = true;
            v_meas.store(true, Ordering::Release);
            meas_start = now_inst;
            warmup_done = done_seq;
            cpu0_mhz = read_cpu_mhz(SENDER_CPUS[0]);
            lat_us.clear();
        }
        if measuring && now_inst.duration_since(meas_start) >= meas_dur {
            break;
        }

        // Drain arrived RDMA WRITE replies from rx_ring (one rdtscp per ready burst)
        let mut burst_t1 = 0u64;
        loop {
            let exp = done_seq + 1;
            let slot = ((exp - 1) as usize) & RING_MASK;
            let cell = unsafe { rx_ring.add(slot * CELL_BYTES) as *const u64 };
            let rseq = unsafe { ptr::read_volatile(cell) };
            if rseq != exp {
                break;
            }
            let rtag = unsafe { ptr::read_volatile(cell.add(2)) };
            if rtag != cell_tag(0, exp) {
                let rtag2 = unsafe { ptr::read_volatile(cell.add(2)) };
                if rtag2 != cell_tag(0, exp) {
                    break;
                }
            }
            if burst_t1 == 0 {
                burst_t1 = rdtscp();
            }
            let t0 = unsafe { ptr::read_volatile(cell.add(1)) };
            let rtag_chk = unsafe { ptr::read_volatile(cell.add(2)) };
            if rtag_chk != cell_tag(0, exp) {
                corrupt += 1;
            }
            done_seq = exp;
            if measuring && lat_us.len() < 200_000 {
                lat_us.push((burst_t1.saturating_sub(t0) as f64) * 1e6 / tsc_hz);
            }
        }

        // Drain CQEs
        if next_seq - 1 - cq_comp >= SIG_INTERVAL {
            let c = unsafe { mrv323_bf_poll_cq(ch, 64, &mut wc_errs) };
            if c > 0 {
                cq_comp += (c as u64) * SIG_INTERVAL;
            }
        }

        // Send paced request(s) up to B=16 if window allows
        let mut sent_this_iter = 0u32;
        let mut now_tsc = rdtsc() as f64;
        while sent_this_iter < 16
            && now_tsc >= next_send_tsc
            && (next_seq - 1 - done_seq) < WIN_CAP
            && (next_seq - 1 - cq_comp) < WIN_CAP
        {
            let seq = next_seq;
            let slot = ((seq - 1) as usize) & RING_MASK;
            let signaled = if (seq % SIG_INTERVAL) == 0 { 1 } else { 0 };
            let do_fence = if signaled != 0 { 1 } else { 0 };
            let rc = unsafe {
                mrv323_bf_post(
                    ch,
                    slot as u32,
                    seq,
                    now_tsc as u64,
                    cell_tag(0, seq),
                    mode as c_int,
                    signaled,
                    do_fence,
                )
            };
            if rc != 0 {
                post_errs += 1;
            }
            next_seq += 1;
            last_send_tsc = now_tsc;
            if do_fence != 0 || (mode as c_int) < 2 {
                unflushed = 0;
            } else {
                unflushed += 1;
            }
            next_send_tsc += inter_arrival_tsc;
            if next_send_tsc < now_tsc - inter_arrival_tsc * 16.0 {
                next_send_tsc = now_tsc;
            }
            sent_this_iter += 1;
            now_tsc = rdtsc() as f64;
        }
        if sent_this_iter == 0
            && (mode as c_int) >= 2
            && unflushed > 0
            && (now_tsc - last_send_tsc) > idle_flush_tsc
        {
            unsafe { mrv323_bf_flush() };
            unflushed = 0;
        }
    }

    let elapsed_s = meas_start.elapsed().as_secs_f64();
    unsafe { mrv323_bf_flush() };
    v_stop.store(true, Ordering::Release);
    let (l3_mean, l3_p99, victim_mhz) = vh.join().unwrap();

    // Drain remaining completions
    let drain_deadline = Instant::now() + Duration::from_millis(500);
    while cq_comp + SIG_INTERVAL <= next_seq - 1 && Instant::now() < drain_deadline {
        let c = unsafe { mrv323_bf_poll_cq(ch, 64, &mut wc_errs) };
        if c > 0 {
            cq_comp += (c as u64) * SIG_INTERVAL;
        }
    }

    let meas_done = done_seq.saturating_sub(warmup_done);
    let achieved_mpps = (meas_done as f64) / elapsed_s / 1e6;
    lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let (p50, p99) = if lat_us.is_empty() {
        (0.0, 0.0)
    } else {
        (
            lat_us[lat_us.len() / 2],
            lat_us[(lat_us.len() * 99) / 100],
        )
    };

    let rec = format!(
        "{{\"exp\":\"loaded_lat\",\"dev\":\"{dev}\",\"mode\":\"{}\",\"cores\":1,\"offered_mpps\":{offered_mpps:.2},\"achieved_mpps\":{achieved_mpps:.3},\"p50_us\":{p50:.3},\"p99_us\":{p99:.3},\"l3_mean_ns\":{l3_mean:.2},\"l3_p99_ns\":{l3_p99:.2},\"cpu0_mhz\":{cpu0_mhz:.0},\"victim_mhz\":{victim_mhz:.0},\"wc_errs\":{wc_errs},\"post_errs\":{post_errs},\"corrupt\":{corrupt}}}",
        mode.as_str()
    );
    emit_line(out, &rec);
    unsafe { mrv323_bf_close(ch) };
}

fn run_multicore_bf(
    dev: &str,
    mode: BfMode,
    hcores: usize,
    warmup_s: f64,
    duration_s: f64,
    tsc_hz: f64,
    out: &mut Option<fs::File>,
) {
    let stop = Arc::new(AtomicBool::new(false));
    let meas = Arc::new(AtomicBool::new(false));
    let vh = run_l3_victim(stop.clone(), meas.clone(), tsc_hz);

    let meas_cnts: Vec<Arc<AtomicU64>> = (0..hcores).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let err_cnts: Vec<Arc<AtomicU64>> = (0..hcores).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let corrupt_cnts: Vec<Arc<AtomicU64>> = (0..hcores).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let ready_cnt = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::with_capacity(hcores);
    for h in 0..hcores {
        let dev_s = dev.to_string();
        let s_stop = stop.clone();
        let s_meas = meas.clone();
        let mc = meas_cnts[h].clone();
        let ec = err_cnts[h].clone();
        let cc = corrupt_cnts[h].clone();
        let rc_ready = ready_cnt.clone();
        let cpu = SENDER_CPUS[h];
        handles.push(thread::spawn(move || {
            pin_cpu(cpu);
            let cdev = CString::new(dev_s).unwrap();
            let ch = unsafe { mrv323_bf_open(cdev.as_ptr(), 3) };
            assert!(!ch.is_null(), "mrv323_bf_open failed on core {cpu}");
            let rx_ring = unsafe { mrv323_bf_rx_ring(ch) };
            rc_ready.fetch_add(1, Ordering::Release);

            let mut seq = 1u64;
            let mut cq_comp = 0u64;
            let mut start_seq = 1u64;
            let mut was_meas = false;
            let mut wc_errs = 0u64;
            let mut corrupt = 0u64;

            while !s_stop.load(Ordering::Relaxed) {
                if !was_meas && s_meas.load(Ordering::Acquire) {
                    was_meas = true;
                    start_seq = seq;
                }
                while (seq - 1).saturating_sub(cq_comp) >= WIN_CAP {
                    let c = unsafe { mrv323_bf_poll_cq(ch, 64, &mut wc_errs) };
                    if c > 0 {
                        cq_comp += (c as u64) * SIG_INTERVAL;
                    }
                    if s_stop.load(Ordering::Relaxed) {
                        break;
                    }
                }
                if s_stop.load(Ordering::Relaxed) {
                    break;
                }
                let slot = ((seq - 1) as usize) & RING_MASK;
                let signaled = if (seq % SIG_INTERVAL) == 0 { 1 } else { 0 };
                let do_fence = if signaled != 0 { 1 } else { 0 };
                let rc = unsafe {
                    mrv323_bf_post(
                        ch,
                        slot as u32,
                        seq,
                        0,
                        cell_tag(h as u64, seq),
                        mode as c_int,
                        signaled,
                        do_fence,
                    )
                };
                if rc != 0 {
                    wc_errs += 1;
                }
                seq += 1;
            }
            unsafe { mrv323_bf_flush() };
            // Wait for final writes to land and verify last ring slot
            let drain_deadline = Instant::now() + Duration::from_millis(500);
            while cq_comp + SIG_INTERVAL <= seq - 1 && Instant::now() < drain_deadline {
                let c = unsafe { mrv323_bf_poll_cq(ch, 64, &mut wc_errs) };
                if c > 0 {
                    cq_comp += (c as u64) * SIG_INTERVAL;
                }
            }
            thread::sleep(Duration::from_millis(2));
            if seq > 1 {
                let last_seq = seq - 1;
                let slot = ((last_seq - 1) as usize) & RING_MASK;
                let cell = unsafe { rx_ring.add(slot * CELL_BYTES) as *const u64 };
                let rseq = unsafe { ptr::read_volatile(cell) };
                let rtag = unsafe { ptr::read_volatile(cell.add(2)) };
                if rseq != last_seq || rtag != cell_tag(h as u64, last_seq) {
                    corrupt += 1;
                }
            }
            mc.store(if was_meas { seq.saturating_sub(start_seq) } else { 0 }, Ordering::Release);
            ec.store(wc_errs, Ordering::Release);
            cc.store(corrupt, Ordering::Release);
            unsafe { mrv323_bf_close(ch) };
        }));
    }

    while ready_cnt.load(Ordering::Acquire) < hcores as u64 {
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_secs_f64(warmup_s));
    let cpu0_mhz = read_cpu_mhz(SENDER_CPUS[0]);
    let t0 = Instant::now();
    meas.store(true, Ordering::Release);
    thread::sleep(Duration::from_secs_f64(duration_s));
    let elapsed_s = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::Release);
    for h in handles {
        h.join().unwrap();
    }
    let (l3_mean, l3_p99, victim_mhz) = vh.join().unwrap();
    let total_meas: u64 = meas_cnts.iter().map(|c| c.load(Ordering::Acquire)).sum();
    let total_errs: u64 = err_cnts.iter().map(|c| c.load(Ordering::Acquire)).sum();
    let total_corrupt: u64 = corrupt_cnts.iter().map(|c| c.load(Ordering::Acquire)).sum();
    let achieved_mpps = (total_meas as f64) / elapsed_s / 1e6;

    let rec = format!(
        "{{\"exp\":\"multicore_l3\",\"dev\":\"{dev}\",\"mode\":\"{}\",\"cores\":{hcores},\"offered_mpps\":0.0,\"achieved_mpps\":{achieved_mpps:.3},\"p50_us\":0.0,\"p99_us\":0.0,\"l3_mean_ns\":{l3_mean:.2},\"l3_p99_ns\":{l3_p99:.2},\"cpu0_mhz\":{cpu0_mhz:.0},\"victim_mhz\":{victim_mhz:.0},\"wc_errs\":{total_errs},\"post_errs\":0,\"corrupt\":{total_corrupt}}}",
        mode.as_str()
    );
    emit_line(out, &rec);
}

fn run_multicore_memic(
    dev: &str,
    fenced: bool,
    hcores: usize,
    warmup_s: f64,
    duration_s: f64,
    tsc_hz: f64,
    out: &mut Option<fs::File>,
) {
    let cdev = CString::new(dev).unwrap();
    let dm = unsafe { mrv323_dm_open(cdev.as_ptr(), 131072) };
    assert!(!dm.is_null(), "mrv323_dm_open({dev}) failed");
    let va = unsafe { mrv323_dm_va(dm) } as usize;
    let len = unsafe { mrv323_dm_len(dm) };
    let mask_lines = (len / 64) - 1; // 2047 (128 KiB = 2048 lines)

    let stop = Arc::new(AtomicBool::new(false));
    let meas = Arc::new(AtomicBool::new(false));
    let vh = run_l3_victim(stop.clone(), meas.clone(), tsc_hz);

    let meas_cnts: Vec<Arc<AtomicU64>> = (0..hcores).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let mut handles = Vec::with_capacity(hcores);
    for h in 0..hcores {
        let s_stop = stop.clone();
        let s_meas = meas.clone();
        let mc = meas_cnts[h].clone();
        let cpu = SENDER_CPUS[h];
        handles.push(thread::spawn(move || {
            pin_cpu(cpu);
            let line = Line64([0x5a5a_5a5a_1234_5678u64; 8]);
            let base = va as *mut u8;
            let off0 = (h * 127) & mask_lines;
            let mut cnt = 0u64;
            let mut start = 0u64;
            let mut was = false;
            while !s_stop.load(Ordering::Relaxed) {
                if !was && s_meas.load(Ordering::Acquire) {
                    was = true;
                    start = cnt;
                }
                let dst = unsafe { base.add(((off0 + cnt as usize) & mask_lines) * 64) };
                unsafe { movdir64b(dst, &line) };
                if fenced {
                    sfence();
                } else if (cnt & 511) == 511 {
                    sfence();
                }
                cnt += 1;
            }
            sfence();
            mc.store(if was { cnt.saturating_sub(start) } else { 0 }, Ordering::Release);
        }));
    }

    thread::sleep(Duration::from_secs_f64(warmup_s));
    let cpu0_mhz = read_cpu_mhz(SENDER_CPUS[0]);
    let t0 = Instant::now();
    meas.store(true, Ordering::Release);
    thread::sleep(Duration::from_secs_f64(duration_s));
    let elapsed_s = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::Release);
    for h in handles {
        h.join().unwrap();
    }
    let (l3_mean, l3_p99, victim_mhz) = vh.join().unwrap();
    let total_meas: u64 = meas_cnts.iter().map(|c| c.load(Ordering::Acquire)).sum();
    let achieved_mpps = (total_meas as f64) / elapsed_s / 1e6;
    let mode_str = if fenced { "memic_fenced" } else { "memic_unpaced" };

    let rec = format!(
        "{{\"exp\":\"multicore_l3\",\"dev\":\"{dev}\",\"mode\":\"{mode_str}\",\"cores\":{hcores},\"offered_mpps\":0.0,\"achieved_mpps\":{achieved_mpps:.3},\"p50_us\":0.0,\"p99_us\":0.0,\"l3_mean_ns\":{l3_mean:.2},\"l3_p99_ns\":{l3_p99:.2},\"cpu0_mhz\":{cpu0_mhz:.0},\"victim_mhz\":{victim_mhz:.0},\"wc_errs\":0,\"post_errs\":0,\"corrupt\":0}}"
    );
    emit_line(out, &rec);
    unsafe { mrv323_dm_close(dm) };
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut jsonl_path: Option<String> = None;
    let mut duration_s = 1.0f64;
    let mut warmup_s = 0.4f64;
    let mut only_multicore = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--jsonl" => {
                i += 1;
                jsonl_path = Some(args[i].clone());
            }
            "--duration-s" => {
                i += 1;
                duration_s = args[i].parse().unwrap();
            }
            "--warmup-s" => {
                i += 1;
                warmup_s = args[i].parse().unwrap();
            }
            "--only-multicore" => {
                only_multicore = true;
            }
            _ => {}
        }
        i += 1;
    }

    let mut out = jsonl_path.map(|p| {
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(p)
            .expect("open jsonl")
    });

    let tsc_hz = calibrate_tsc_hz();

    // 1. Solo 16 MiB L3 baseline on cpu8 (ALU-only spinner on cpu0 keeps Socket-0 uncore at 2.2 GHz, zero PCIe traffic)
    let solo_stop = Arc::new(AtomicBool::new(false));
    let solo_meas = Arc::new(AtomicBool::new(false));
    let alu_stop = solo_stop.clone();
    let ah = thread::spawn(move || {
        pin_cpu(SENDER_CPUS[0]);
        let mut x = 1u64;
        while !alu_stop.load(Ordering::Relaxed) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
        std::hint::black_box(x);
    });
    let vh = run_l3_victim(solo_stop.clone(), solo_meas.clone(), tsc_hz);
    thread::sleep(Duration::from_millis(600));
    solo_meas.store(true, Ordering::Release);
    thread::sleep(Duration::from_secs_f64(duration_s));
    solo_stop.store(true, Ordering::Release);
    ah.join().unwrap();
    let (solo_mean, solo_p99, victim_mhz) = vh.join().unwrap();
    let solo_rec = format!(
        "{{\"exp\":\"solo_l3\",\"dev\":\"none\",\"mode\":\"solo\",\"cores\":0,\"offered_mpps\":0.0,\"achieved_mpps\":0.0,\"p50_us\":0.0,\"p99_us\":0.0,\"l3_mean_ns\":{solo_mean:.2},\"l3_p99_ns\":{solo_p99:.2},\"cpu0_mhz\":0,\"victim_mhz\":{victim_mhz:.0},\"wc_errs\":0,\"post_errs\":0,\"corrupt\":0}}"
    );
    emit_line(&mut out, &solo_rec);

    // 2. Experiment A: 1-core loaded latency on ConnectX-8 (mlx5_0) and ConnectX-5 (mlx5_2)
    if !only_multicore {
        let offered_rates = [0.5, 1.0, 2.0, 4.0, 5.0, 6.0, 7.0, 8.0, 10.0, 12.0, 16.0, 20.0];
        for dev in ["mlx5_0", "mlx5_2"] {
            for mode in [BfMode::Ibv, BfMode::Fenced, BfMode::UnfencedB16, BfMode::Movdir64bB16] {
                for &rate in &offered_rates {
                    run_loaded_lat(dev, mode, rate, warmup_s, duration_s, tsc_hz, &mut out);
                }
            }
        }
    }

    // 3. Experiment B: 1-8 core scaling + neighbor 16 MiB L3 interference on CX-8 (mlx5_0) and CX-5 (mlx5_2)
    for dev in ["mlx5_0", "mlx5_2"] {
        for mode in [BfMode::Ibv, BfMode::Fenced, BfMode::UnfencedB16, BfMode::Movdir64bB16] {
            for &cores in &[1usize, 2, 4, 8] {
                run_multicore_bf(dev, mode, cores, warmup_s, duration_s, tsc_hz, &mut out);
            }
        }
        for fenced in [true, false] {
            for &cores in &[1usize, 2, 4, 8] {
                run_multicore_memic(dev, fenced, cores, warmup_s, duration_s, tsc_hz, &mut out);
            }
        }
    }
}
