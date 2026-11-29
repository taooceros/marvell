use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=../../mica2-adapter/mrv281_mica2_adapter.cc");
    println!("cargo:rerun-if-changed=../../mica2-adapter/mrv281_mica2_adapter.h");
    println!("cargo:rerun-if-changed=/tmp/mrv281-upstream/libmrv281_mica2.a");

    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch == "x86_64" && Path::new("/tmp/mrv281-upstream/libmrv281_mica2.a").exists() {
        println!("cargo:rustc-link-search=native=/tmp/mrv281-upstream");
        println!("cargo:rustc-link-lib=static=mrv281_mica2");
        println!("cargo:rustc-link-lib=dylib=stdc++");
        println!("cargo:rustc-link-lib=dylib=numa");
    }
}
