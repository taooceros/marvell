//! MRV-345 card driver: issues DPI DMA writes and PEM0 outbound stores to host IOVAs on demand.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("mrv345_card is aarch64-only");
    std::process::exit(1);
}

#[cfg(target_arch = "aarch64")]
fn main() {
    use clap::Parser;
    use dpdk::{Eal, HostDir, HostDma, Memzone, PcieFunction};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};
    use testbed::mmio::OutboundWindow;

    #[derive(Parser, Debug)]
    #[command(about = "MRV-345 card IOMMU enforcement responder")]
    struct Args {
        #[arg(long, default_value = "0.0.0.0:7545")]
        listen: String,
        #[arg(long, default_value = "0000:06:00.1")]
        dpi: String,
    }

    let args = Args::parse();
    let (eal, _) = Eal::init(
        [
            "mrv345_card",
            "-l",
            "3",
            "--file-prefix=mrv345_card",
            "--iova-mode=va",
            "-a",
            "0002:01:00.2",
            "-a",
            &args.dpi,
            "--log-level=lib.eal:warning",
        ]
        .into_iter()
        .map(String::from),
    )
    .expect("card EAL init");

    let mut dma = HostDma::start(
        &eal,
        &args.dpi,
        4096,
        PcieFunction { core: 0, pf: 0, vf: 1 },
        HostDir::ToHost,
    )
    .expect("HostDma::start");

    let src_mz = Memzone::reserve_contiguous(&eal, "mrv345_src", 65536, -1, 4096)
        .expect("reserve card src memzone");
    let src_ptr = src_mz.as_ptr();
    let src_iova = src_mz.iova();

    let mut pem_win = OutboundWindow::claim(255, 0, 1, false).expect("claim PEM0 region 255");

    let listener = TcpListener::bind(&args.listen).expect("bind listen");
    eprintln!("mrv345_card listening on {}", args.listen);

    let (mut stream, peer) = listener.accept().expect("accept");
    eprintln!("mrv345_card connected from {peer}");
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));

    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            line.clear();
            continue;
        }
        match parts[0] {
            "DMA_WRITE" => {
                let dst = u64::from_str_radix(parts[1].trim_start_matches("0x"), 16).unwrap();
                let count: u64 = parts[2].parse().unwrap();
                let magic = u64::from_str_radix(parts[3].trim_start_matches("0x"), 16).unwrap();

                for i in 0..count {
                    unsafe {
                        let p = src_ptr.add((i * 64) as usize) as *mut u64;
                        std::ptr::write_volatile(p, magic | i);
                    }
                }
                unsafe { std::arch::asm!("dsb sy", options(nostack, preserves_flags)) };

                let mut submitted = 0u64;
                for i in 0..count {
                    if dma.copy(src_iova + i * 64, dst + i * 64, 64).expect("dma copy") {
                        submitted += 1;
                    }
                }
                dma.submit().expect("dma submit");

                let t0 = Instant::now();
                let mut done = 0u64;
                let mut any_failed = false;
                while done < submitted && t0.elapsed() < Duration::from_secs(2) {
                    let (n, failed) = dma.completed(64);
                    done += n as u64;
                    if failed {
                        any_failed = true;
                    }
                }
                writeln!(stream, "OK submitted={submitted} completed={done} failed={any_failed}")
                    .unwrap();
                stream.flush().unwrap();
            }
            "PEM_STORE" => {
                let dst = u64::from_str_radix(parts[1].trim_start_matches("0x"), 16).unwrap();
                let count: u64 = parts[2].parse().unwrap();
                let magic = u64::from_str_radix(parts[3].trim_start_matches("0x"), 16).unwrap();

                const REGION_BYTES: u64 = 2 * 1024 * 1024 * 1024;
                let region_base = dst & !(REGION_BYTES - 1);
                let region_off = (dst - region_base) as usize;
                pem_win.retarget_range(region_base, region_off, 65536).expect("pem retarget_range");
                let base = pem_win.as_ptr();
                for i in 0..count {
                    unsafe {
                        let p = base.add(region_off + (i * 64) as usize) as *mut u64;
                        std::ptr::write_volatile(p, magic | i);
                    }
                }
                unsafe { std::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
                pem_win.detach().expect("pem detach");
                writeln!(stream, "OK stored={count}").unwrap();
                stream.flush().unwrap();
            }
            "QUIT" => {
                writeln!(stream, "BYE").unwrap();
                stream.flush().unwrap();
                break;
            }
            _ => {
                writeln!(stream, "ERR unknown").unwrap();
                stream.flush().unwrap();
            }
        }
        line.clear();
    }
    drop(pem_win);
}
