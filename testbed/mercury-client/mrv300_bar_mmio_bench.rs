//! MRV-300: PCIe Gen5 x16 on-chip BAR MMIO (ConnectX-8 MEMIC) direct-write throughput benchmark.
//!
//! Compile on mercury:
//!   gcc -O2 -c mrv300_dm_shim.c -o /tmp/mrv300_dm_shim.o
//!   rustc -O -C target-cpu=native -C target-feature=+avx512f,+movdir64b,+movdiri \
//!     mrv300_bar_mmio_bench.rs -C link-arg=/tmp/mrv300_dm_shim.o -l ibverbs -l mlx5 \
//!     -o /tmp/mrv300_bar_mmio_bench

use std::arch::asm;
use std::ffi::{c_char, c_int, c_void, CString};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

#[repr(C)]
struct DmHandle {
    _opaque: [u8; 0],
}

extern "C" {
    fn mrv300_dm_open(dev_name: *const c_char, req_len: usize, exclude_va: *mut c_void) -> *mut DmHandle;
    fn mrv300_dm_va(h: *const DmHandle) -> *mut u8;
    fn mrv300_dm_len(h: *const DmHandle) -> usize;
    fn mrv300_dm_write(h: *mut DmHandle, off: u64, src: *const c_void, len: usize) -> c_int;
    fn mrv300_dm_read(h: *mut DmHandle, off: u64, dst: *mut c_void, len: usize) -> c_int;
    fn mrv300_dm_close(h: *mut DmHandle);

    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const [u64; 16]) -> c_int;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Movdir64b,
    Movdir64bSfence,
    Avx512Wc,
    Avx512Nt,
    Store64Wc,
    Movdiri,
}

impl Method {
    fn parse(s: &str) -> Self {
        match s {
            "movdir64b" => Self::Movdir64b,
            "movdir64b_sfence" => Self::Movdir64bSfence,
            "avx512_wc" => Self::Avx512Wc,
            "avx512_nt" => Self::Avx512Nt,
            "store64_wc" => Self::Store64Wc,
            "movdiri" => Self::Movdiri,
            _ => panic!("unknown method: {s}"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Movdir64b => "movdir64b",
            Self::Movdir64bSfence => "movdir64b_sfence",
            Self::Avx512Wc => "avx512_wc",
            Self::Avx512Nt => "avx512_nt",
            Self::Store64Wc => "store64_wc",
            Self::Movdiri => "movdiri",
        }
    }
}

#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Line64([u64; 8]);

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
unsafe fn write_line_movdir64b(dst: *mut u8, src: *const Line64) {
    asm!(
        ".byte 0x66, 0x0f, 0x38, 0xf8, 0x02",
        in("rax") dst,
        in("rdx") src,
        options(nostack, preserves_flags),
    );
}

#[inline(always)]
unsafe fn write_line_movdir64b_sfence(dst: *mut u8, src: *const Line64) {
    asm!(
        ".byte 0x66, 0x0f, 0x38, 0xf8, 0x02",
        "sfence",
        in("rax") dst,
        in("rdx") src,
        options(nostack, preserves_flags),
    );
}

#[inline(always)]
unsafe fn write_line_avx512_wc(dst: *mut u8, src: *const Line64) {
    asm!(
        "vmovdqa64 zmm0, [{src}]",
        "vmovdqu64 [{dst}], zmm0",
        dst = in(reg) dst,
        src = in(reg) src,
        out("zmm0") _,
        options(nostack, preserves_flags),
    );
}

#[inline(always)]
unsafe fn write_line_avx512_nt(dst: *mut u8, src: *const Line64) {
    asm!(
        "vmovdqa64 zmm0, [{src}]",
        "vmovntdq [{dst}], zmm0",
        dst = in(reg) dst,
        src = in(reg) src,
        out("zmm0") _,
        options(nostack, preserves_flags),
    );
}

#[inline(always)]
unsafe fn write_line_store64_wc(dst: *mut u8, src: *const Line64) {
    let s = &(*src).0;
    asm!(
        "mov [{dst} + 0], {w0}",
        "mov [{dst} + 8], {w1}",
        "mov [{dst} + 16], {w2}",
        "mov [{dst} + 24], {w3}",
        "mov [{dst} + 32], {w4}",
        "mov [{dst} + 40], {w5}",
        "mov [{dst} + 48], {w6}",
        "mov [{dst} + 56], {w7}",
        dst = in(reg) dst,
        w0 = in(reg) s[0],
        w1 = in(reg) s[1],
        w2 = in(reg) s[2],
        w3 = in(reg) s[3],
        w4 = in(reg) s[4],
        w5 = in(reg) s[5],
        w6 = in(reg) s[6],
        w7 = in(reg) s[7],
        options(nostack, preserves_flags),
    );
}

#[inline(always)]
unsafe fn write_line_movdiri(dst: *mut u8, src: *const Line64) {
    let s = &(*src).0;
    asm!(
        "movdiri [{dst} + 0], {w0}",
        "movdiri [{dst} + 8], {w1}",
        "movdiri [{dst} + 16], {w2}",
        "movdiri [{dst} + 24], {w3}",
        "movdiri [{dst} + 32], {w4}",
        "movdiri [{dst} + 40], {w5}",
        "movdiri [{dst} + 48], {w6}",
        "movdiri [{dst} + 56], {w7}",
        dst = in(reg) dst,
        w0 = in(reg) s[0],
        w1 = in(reg) s[1],
        w2 = in(reg) s[2],
        w3 = in(reg) s[3],
        w4 = in(reg) s[4],
        w5 = in(reg) s[5],
        w6 = in(reg) s[6],
        w7 = in(reg) s[7],
        options(nostack, preserves_flags),
    );
}

#[inline(always)]
unsafe fn sfence() {
    asm!("sfence", options(nostack, preserves_flags));
}

#[inline(never)]
unsafe fn run_burst(method: Method, base: *mut u8, lines: usize, src: *const Line64, rounds: usize) {
    match method {
        Method::Movdir64b => {
            for _ in 0..rounds {
                let mut p = base;
                for _ in 0..lines {
                    write_line_movdir64b(p, src);
                    p = p.add(64);
                }
            }
        }
        Method::Movdir64bSfence => {
            for _ in 0..rounds {
                let mut p = base;
                for _ in 0..lines {
                    write_line_movdir64b_sfence(p, src);
                    p = p.add(64);
                }
            }
        }
        Method::Avx512Wc => {
            for _ in 0..rounds {
                let mut p = base;
                for _ in 0..lines {
                    write_line_avx512_wc(p, src);
                    p = p.add(64);
                }
            }
        }
        Method::Avx512Nt => {
            for _ in 0..rounds {
                let mut p = base;
                for _ in 0..lines {
                    write_line_avx512_nt(p, src);
                    p = p.add(64);
                }
            }
        }
        Method::Store64Wc => {
            for _ in 0..rounds {
                let mut p = base;
                for _ in 0..lines {
                    write_line_store64_wc(p, src);
                    p = p.add(64);
                }
            }
        }
        Method::Movdiri => {
            for _ in 0..rounds {
                let mut p = base;
                for _ in 0..lines {
                    write_line_movdiri(p, src);
                    p = p.add(64);
                }
            }
        }
    }
}

fn make_pattern(rep: usize, tid: usize) -> Line64 {
    let base = 0x5A00_0000_0000_0000u64 ^ ((rep as u64 + 1) << 44) ^ ((tid as u64 + 1) << 28);
    Line64([
        base | 0x01,
        base | 0x02,
        base | 0x03,
        base | 0x04,
        base | 0x05,
        base | 0x06,
        base | 0x07,
        base | 0x08,
    ])
}

fn build_cpu_list(numa: usize, n: usize) -> Vec<usize> {
    // mercury: NUMA 0 physical cores 0..31 (SMT 64..95), NUMA 1 physical cores 32..63 (SMT 96..127)
    let mut cpus = Vec::with_capacity(n);
    let phys_start = if numa == 0 { 0 } else { 32 };
    let smt_start = if numa == 0 { 64 } else { 96 };
    for i in 0..n {
        if i < 32 {
            cpus.push(phys_start + i);
        } else {
            cpus.push(smt_start + (i - 32));
        }
    }
    cpus
}

struct WorkerSpec {
    tid: usize,
    cpu: usize,
    base_va: usize,
    slice_off: usize,
    lines: usize,
    dev_idx: usize,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut dev = String::from("mlx5_0");
    let mut dev2: Option<String> = None;
    let mut method = Method::Movdir64b;
    let mut threads: usize = 1;
    let mut numa: usize = 0;
    let mut lines_per_thread: usize = 64;
    let mut warmup_ms: u64 = 250;
    let mut duration_ms: u64 = 1000;
    let mut reps: usize = 3;
    let mut tag = String::from("run");

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dev" => { i += 1; dev = args[i].clone(); }
            "--dev2" => { i += 1; dev2 = Some(args[i].clone()); }
            "--method" => { i += 1; method = Method::parse(&args[i]); }
            "--threads" => { i += 1; threads = args[i].parse().unwrap(); }
            "--numa" => { i += 1; numa = args[i].parse().unwrap(); }
            "--lines-per-thread" => { i += 1; lines_per_thread = args[i].parse().unwrap(); }
            "--warmup-ms" => { i += 1; warmup_ms = args[i].parse().unwrap(); }
            "--duration-ms" => { i += 1; duration_ms = args[i].parse().unwrap(); }
            "--reps" => { i += 1; reps = args[i].parse().unwrap(); }
            "--tag" => { i += 1; tag = args[i].clone(); }
            other => panic!("unknown arg: {other}"),
        }
        i += 1;
    }

    let c_dev = CString::new(dev.as_str()).unwrap();
    let h1 = unsafe { mrv300_dm_open(c_dev.as_ptr(), 131072, std::ptr::null_mut()) };
    assert!(!h1.is_null(), "failed to open DM on {dev}");
    let va1 = unsafe { mrv300_dm_va(h1) } as usize;
    let len1 = unsafe { mrv300_dm_len(h1) };

    let (h2, va2, len2) = if let Some(d2) = &dev2 {
        let c_dev2 = CString::new(d2.as_str()).unwrap();
        let h = unsafe { mrv300_dm_open(c_dev2.as_ptr(), 131072, va1 as *mut c_void) };
        assert!(!h.is_null(), "failed to open DM on {d2}");
        let va = unsafe { mrv300_dm_va(h) } as usize;
        let len = unsafe { mrv300_dm_len(h) };
        (Some(h), va, len)
    } else {
        (None, 0usize, 0usize)
    };

    let mut specs = Vec::new();
    if h2.is_some() {
        // Dual card: threads/2 on dev1 (NUMA 0) + threads/2 on dev2 (NUMA 1)
        assert!(threads % 2 == 0, "dual-dev requires even --threads");
        let per_dev = threads / 2;
        assert!(per_dev * lines_per_thread * 64 <= len1 && per_dev * lines_per_thread * 64 <= len2);
        let cpus0 = build_cpu_list(0, per_dev);
        let cpus1 = build_cpu_list(1, per_dev);
        for t in 0..per_dev {
            let off = t * lines_per_thread * 64;
            specs.push(WorkerSpec { tid: t, cpu: cpus0[t], base_va: va1 + off, slice_off: off, lines: lines_per_thread, dev_idx: 0 });
        }
        for t in 0..per_dev {
            let off = t * lines_per_thread * 64;
            specs.push(WorkerSpec { tid: per_dev + t, cpu: cpus1[t], base_va: va2 + off, slice_off: off, lines: lines_per_thread, dev_idx: 1 });
        }
    } else {
        assert!(threads * lines_per_thread * 64 <= len1, "threads * lines * 64 exceeds DM len {len1}");
        let cpus = build_cpu_list(numa, threads);
        for t in 0..threads {
            let off = t * lines_per_thread * 64;
            specs.push(WorkerSpec { tid: t, cpu: cpus[t], base_va: va1 + off, slice_off: off, lines: lines_per_thread, dev_idx: 0 });
        }
    }

    let zeros = vec![0u8; len1];
    let mut readback = vec![0u8; len1];

    for rep in 0..reps {
        // Zero DM before each rep
        assert_eq!(unsafe { mrv300_dm_write(h1, 0, zeros.as_ptr() as *const c_void, len1) }, 0);
        if let Some(h) = h2 {
            assert_eq!(unsafe { mrv300_dm_write(h, 0, zeros.as_ptr() as *const c_void, len2) }, 0);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let start_barrier = Arc::new(Barrier::new(threads + 1));
        let end_barrier = Arc::new(Barrier::new(threads + 1));
        let total_writes = Arc::new(AtomicU64::new(0));
        let sum_mhz_x10 = Arc::new(AtomicU64::new(0));
        let min_mhz_x10 = Arc::new(AtomicU64::new(u64::MAX));

        // Burst size: ~4096 writes per stop-flag check (or fewer for slow methods)
        let target_burst = if method == Method::Movdir64bSfence || method == Method::Movdiri { 512 } else { 4096 };
        let rounds_per_burst = (target_burst / lines_per_thread).max(1);
        let writes_per_burst = (rounds_per_burst * lines_per_thread) as u64;

        let mut handles = Vec::with_capacity(threads);
        for sp in &specs {
            let tid = sp.tid;
            let cpu = sp.cpu;
            let base_va = sp.base_va;
            let lines = sp.lines;
            let stop_c = Arc::clone(&stop);
            let sb = Arc::clone(&start_barrier);
            let eb = Arc::clone(&end_barrier);
            let tw = Arc::clone(&total_writes);

            handles.push(thread::spawn(move || {
                pin_cpu(cpu);
                let pat = make_pattern(rep, tid);
                let dst = base_va as *mut u8;

                // Warmup to ramp HWP turbo frequency
                let w_ms = if rep == 0 { warmup_ms } else { warmup_ms.min(100) };
                let wt = Instant::now();
                while wt.elapsed().as_millis() < w_ms as u128 {
                    unsafe { run_burst(method, dst, lines, &pat, rounds_per_burst); }
                }
                unsafe { sfence(); }

                sb.wait();
                let mut local_writes: u64 = 0;
                while !stop_c.load(Ordering::Relaxed) {
                    unsafe { run_burst(method, dst, lines, &pat, rounds_per_burst); }
                    local_writes += writes_per_burst;
                }
                unsafe { sfence(); }
                tw.fetch_add(local_writes, Ordering::Relaxed);
                eb.wait();
            }));
        }

        start_barrier.wait();
        let t0 = Instant::now();
        thread::sleep(std::time::Duration::from_millis(duration_ms / 2));
        // Sample active worker core frequencies at midpoint of timed window
        for sp in &specs {
            let mhz = (read_cpu_mhz(sp.cpu) * 10.0) as u64;
            sum_mhz_x10.fetch_add(mhz, Ordering::Relaxed);
            min_mhz_x10.fetch_min(mhz, Ordering::Relaxed);
        }
        let remaining_ms = duration_ms.saturating_sub(t0.elapsed().as_millis() as u64);
        if remaining_ms > 0 {
            thread::sleep(std::time::Duration::from_millis(remaining_ms));
        }
        stop.store(true, Ordering::Relaxed);
        end_barrier.wait();
        let elapsed_s = t0.elapsed().as_secs_f64();

        for h in handles {
            h.join().unwrap();
        }

        // Verify readback of every written line across all threads
        let mut verify_errors: u64 = 0;
        assert_eq!(unsafe { mrv300_dm_read(h1, 0, readback.as_mut_ptr() as *mut c_void, len1) }, 0);
        for sp in specs.iter().filter(|s| s.dev_idx == 0) {
            let expected = make_pattern(rep, sp.tid);
            for l in 0..sp.lines {
                let off = sp.slice_off + l * 64;
                let got: [u64; 8] = unsafe { std::ptr::read_unaligned(readback.as_ptr().add(off) as *const [u64; 8]) };
                if got != expected.0 {
                    verify_errors += 1;
                }
            }
        }
        if let Some(h) = h2 {
            assert_eq!(unsafe { mrv300_dm_read(h, 0, readback.as_mut_ptr() as *mut c_void, len2) }, 0);
            for sp in specs.iter().filter(|s| s.dev_idx == 1) {
                let expected = make_pattern(rep, sp.tid);
                for l in 0..sp.lines {
                    let off = sp.slice_off + l * 64;
                    let got: [u64; 8] = unsafe { std::ptr::read_unaligned(readback.as_ptr().add(off) as *const [u64; 8]) };
                    if got != expected.0 {
                        verify_errors += 1;
                    }
                }
            }
        }

        let writes = total_writes.load(Ordering::Relaxed);
        let mops = (writes as f64) / elapsed_s / 1e6;
        let gbs = (writes as f64 * 64.0) / elapsed_s / 1e9;
        let gbps = gbs * 8.0;
        let avg_mhz = (sum_mhz_x10.load(Ordering::Relaxed) as f64) / 10.0 / (threads as f64);
        let min_mhz = (min_mhz_x10.load(Ordering::Relaxed) as f64) / 10.0;
        let dev_label = match &dev2 {
            Some(d2) => format!("{dev}+{d2}"),
            None => dev.clone(),
        };

        println!(
            "{{\"tag\":\"{tag}\",\"dev\":\"{dev_label}\",\"method\":\"{}\",\"threads\":{threads},\"numa\":{numa},\"lines_per_thread\":{lines_per_thread},\"rep\":{rep},\"elapsed_s\":{elapsed_s:.6},\"writes\":{writes},\"mops\":{mops:.3},\"gb_s\":{gbs:.3},\"gbps\":{gbps:.2},\"avg_mhz\":{avg_mhz:.1},\"min_mhz\":{min_mhz:.1},\"verify_errors\":{verify_errors}}}",
            method.as_str()
        );
    }

    unsafe {
        if let Some(h) = h2 { mrv300_dm_close(h); }
        mrv300_dm_close(h1);
    }
}
