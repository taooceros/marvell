use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=../../mica2-adapter/mrv281_mica2_adapter.cc");
    println!("cargo:rerun-if-changed=../../mica2-adapter/mrv281_mica2_adapter.h");
    println!("cargo:rerun-if-changed=/tmp/mrv281-upstream/libmrv281_mica2.a");
    println!("cargo:rerun-if-changed=../../mc-adapter/mrv206_mc_adapter.c");
    println!("cargo:rerun-if-changed=../../mc-adapter/mrv206_mc_adapter.h");
    println!("cargo:rerun-if-changed=/tmp/mrv206-upstream/libmrv206_mc.a");

    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch == "x86_64" {
        if Path::new("/tmp/mrv281-upstream/libmrv281_mica2.a").exists() {
            println!("cargo:rustc-link-search=native=/tmp/mrv281-upstream");
            println!("cargo:rustc-link-lib=static=mrv281_mica2");
            println!("cargo:rustc-link-lib=dylib=stdc++");
            println!("cargo:rustc-link-lib=dylib=numa");
        }
        if Path::new("/tmp/mrv206-upstream/libmrv206_mc.a").exists() {
            println!("cargo:rustc-link-search=native=/tmp/mrv206-upstream");
            println!("cargo:rustc-link-search=native=/tmp/mrv206-upstream/libevent-prefix/lib");
            println!("cargo:rustc-link-lib=static=mrv206_mc");
            println!("cargo:rustc-link-lib=dylib=event");
            println!("cargo:rustc-link-arg=-Wl,-rpath,/tmp/mrv206-upstream/libevent-prefix/lib");
        }
    }
}
