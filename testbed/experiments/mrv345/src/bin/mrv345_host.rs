//! MRV-345 host driver: empirical proof of Intel VT-d IOMMU enforcement on PushIO DMA and PEM0 paths.

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    eprintln!("mrv345_host is x86_64-only");
    std::process::exit(1);
}

#[cfg(target_arch = "x86_64")]
fn main() {
    use clap::Parser;
    use dpdk::{Eal, Memzone};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    #[derive(Parser, Debug)]
    #[command(about = "MRV-345 host IOMMU enforcement probe")]
    struct Args {
        #[arg(long, default_value = "10.10.0.2:7545")]
        card: String,
        #[arg(long, default_value = "0000:99:02.0")]
        pci: String,
    }

    fn read_dmar0_irqs() -> u64 {
        let txt = std::fs::read_to_string("/proc/interrupts").expect("read /proc/interrupts");
        for line in txt.lines() {
            if line.ends_with(" dmar0") || line.contains(" dmar0\t") {
                let mut sum = 0u64;
                for tok in line.split_whitespace().skip(1) {
                    if let Ok(v) = tok.parse::<u64>() {
                        sum += v;
                    } else {
                        break;
                    }
                }
                return sum;
            }
        }
        panic!("dmar0 IRQ line not found in /proc/interrupts");
    }

    fn send_cmd(stream: &mut TcpStream, reader: &mut BufReader<TcpStream>, cmd: &str) -> String {
        writeln!(stream, "{cmd}").expect("write cmd");
        stream.flush().expect("flush cmd");
        let mut resp = String::new();
        reader.read_line(&mut resp).expect("read resp");
        resp.trim().to_string()
    }

    let args = Args::parse();
    let (eal, _) = Eal::init(
        [
            "mrv345_host",
            "-l",
            "40",
            "--iova-mode=va",
            "--file-prefix=mrv345",
            "-a",
            &args.pci,
            "--log-level=lib.eal:warning",
        ]
        .into_iter()
        .map(String::from),
    )
    .expect("EAL init");

    // 1) VFIO/IOMMU-mapped DPDK memzone (64 KiB)
    let mz = Memzone::reserve_contiguous(&eal, "mrv345_mapped", 65536, -1, 4096)
        .expect("reserve memzone");
    let mapped_ptr = mz.as_ptr();
    let mapped_iova = mz.iova();
    unsafe {
        std::ptr::write_bytes(mapped_ptr, 0x11, 65536);
    }

    // 2) Unmapped host process buffer (64 KiB, MAP_ANONYMOUS, NOT registered with VFIO/IOMMU)
    let unmapped_ptr = unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            65536,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED, "mmap unmapped canary buffer");
        std::ptr::write_bytes(p as *mut u8, 0xA5, 65536);
        p as *mut u8
    };
    let unmapped_va = unmapped_ptr as u64;

    let mut stream = TcpStream::connect(&args.card).expect("connect to mrv345_card");
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    // --- Test 1: DPI DMA -> Mapped IOVA (Positive) ---
    let irq_before_1 = read_dmar0_irqs();
    let resp_1 = send_cmd(
        &mut stream,
        &mut reader,
        &format!("DMA_WRITE {:#x} 64 {:#x}", mapped_iova, 0xDEAD_BEEF_0000_0000u64),
    );
    std::thread::sleep(Duration::from_millis(50));
    let irq_after_1 = read_dmar0_irqs();
    let mut ok_1 = 0u64;
    for i in 0..64u64 {
        let v = unsafe { std::ptr::read_volatile(mapped_ptr.add((i * 64) as usize) as *const u64) };
        if v == (0xDEAD_BEEF_0000_0000u64 | i) {
            ok_1 += 1;
        }
    }

    // --- Test 2: DPI DMA -> Unmapped VA (Negative) ---
    let irq_before_2 = read_dmar0_irqs();
    let resp_2 = send_cmd(
        &mut stream,
        &mut reader,
        &format!("DMA_WRITE {:#x} 16 {:#x}", unmapped_va, 0xBAD0_0000_0000_0000u64),
    );
    std::thread::sleep(Duration::from_millis(100));
    let irq_after_2 = read_dmar0_irqs();
    let mut mod_2 = 0u64;
    for i in 0..65536usize {
        let b = unsafe { std::ptr::read_volatile(unmapped_ptr.add(i)) };
        if b != 0xA5 {
            mod_2 += 1;
        }
    }

    // --- Test 3: PEM0 Outbound Store -> Mapped IOVA (Positive) ---
    let irq_before_3 = read_dmar0_irqs();
    let resp_3 = send_cmd(
        &mut stream,
        &mut reader,
        &format!("PEM_STORE {:#x} 64 {:#x}", mapped_iova + 8192, 0xCAFE_1111_0000_0000u64),
    );
    std::thread::sleep(Duration::from_millis(50));
    let irq_after_3 = read_dmar0_irqs();
    let mut ok_3 = 0u64;
    for i in 0..64u64 {
        let v = unsafe {
            std::ptr::read_volatile(mapped_ptr.add(8192 + (i * 64) as usize) as *const u64)
        };
        if v == (0xCAFE_1111_0000_0000u64 | i) {
            ok_3 += 1;
        }
    }

    // --- Test 4: PEM0 Outbound Store -> Unmapped VA (Negative) ---
    let irq_before_4 = read_dmar0_irqs();
    let resp_4 = send_cmd(
        &mut stream,
        &mut reader,
        &format!("PEM_STORE {:#x} 16 {:#x}", unmapped_va, 0xBAD1_0000_0000_0000u64),
    );
    std::thread::sleep(Duration::from_millis(100));
    let irq_after_4 = read_dmar0_irqs();
    let mut mod_4 = 0u64;
    for i in 0..65536usize {
        let b = unsafe { std::ptr::read_volatile(unmapped_ptr.add(i)) };
        if b != 0xA5 {
            mod_4 += 1;
        }
    }

    // --- Test 5: Post-Fault Recovery: DPI DMA -> Mapped IOVA (Positive) ---
    let irq_before_5 = read_dmar0_irqs();
    let resp_5 = send_cmd(
        &mut stream,
        &mut reader,
        &format!("DMA_WRITE {:#x} 64 {:#x}", mapped_iova + 16384, 0xCAFE_BABE_0000_0000u64),
    );
    std::thread::sleep(Duration::from_millis(50));
    let irq_after_5 = read_dmar0_irqs();
    let mut ok_5 = 0u64;
    for i in 0..64u64 {
        let v = unsafe {
            std::ptr::read_volatile(mapped_ptr.add(16384 + (i * 64) as usize) as *const u64)
        };
        if v == (0xCAFE_BABE_0000_0000u64 | i) {
            ok_5 += 1;
        }
    }

    let _ = send_cmd(&mut stream, &mut reader, "QUIT");

    unsafe {
        libc::munmap(unmapped_ptr as *mut libc::c_void, 65536);
    }

    println!(
        "{{\n\
         \x20 \"pci\": \"{pci}\",\n\
         \x20 \"iommu_unit\": \"dmar0\",\n\
         \x20 \"iommu_group\": 286,\n\
         \x20 \"mapped_iova\": \"{mapped_iova:#x}\",\n\
         \x20 \"unmapped_va\": \"{unmapped_va:#x}\",\n\
         \x20 \"tests\": [\n\
         \x20   {{\"name\": \"dpi_mapped_positive\", \"path\": \"DPI_DMA\", \"target\": \"mapped_iova\", \"count\": 64, \"verified_records\": {ok_1}, \"dmar0_irq_before\": {irq_before_1}, \"dmar0_irq_after\": {irq_after_1}, \"dmar0_irq_delta\": {d1}, \"card_resp\": \"{resp_1}\"}},\n\
         \x20   {{\"name\": \"dpi_unmapped_negative\", \"path\": \"DPI_DMA\", \"target\": \"unmapped_va\", \"count\": 16, \"canary_bytes_modified\": {mod_2}, \"dmar0_irq_before\": {irq_before_2}, \"dmar0_irq_after\": {irq_after_2}, \"dmar0_irq_delta\": {d2}, \"card_resp\": \"{resp_2}\"}},\n\
         \x20   {{\"name\": \"pem0_mapped_positive\", \"path\": \"PEM0_STORE\", \"target\": \"mapped_iova+0x2000\", \"count\": 64, \"verified_records\": {ok_3}, \"dmar0_irq_before\": {irq_before_3}, \"dmar0_irq_after\": {irq_after_3}, \"dmar0_irq_delta\": {d3}, \"card_resp\": \"{resp_3}\"}},\n\
         \x20   {{\"name\": \"pem0_unmapped_negative\", \"path\": \"PEM0_STORE\", \"target\": \"unmapped_va\", \"count\": 16, \"canary_bytes_modified\": {mod_4}, \"dmar0_irq_before\": {irq_before_4}, \"dmar0_irq_after\": {irq_after_4}, \"dmar0_irq_delta\": {d4}, \"card_resp\": \"{resp_4}\"}},\n\
         \x20   {{\"name\": \"dpi_recovery_positive\", \"path\": \"DPI_DMA\", \"target\": \"mapped_iova+0x4000\", \"count\": 64, \"verified_records\": {ok_5}, \"dmar0_irq_before\": {irq_before_5}, \"dmar0_irq_after\": {irq_after_5}, \"dmar0_irq_delta\": {d5}, \"card_resp\": \"{resp_5}\"}}\n\
         \x20 ]\n\
         }}",
        pci = args.pci,
        d1 = irq_after_1 - irq_before_1,
        d2 = irq_after_2 - irq_before_2,
        d3 = irq_after_3 - irq_before_3,
        d4 = irq_after_4 - irq_before_4,
        d5 = irq_after_5 - irq_before_5,
    );
}
