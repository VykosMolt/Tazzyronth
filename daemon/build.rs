use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=c/glibc_compat.c");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    if target_os != "linux" || target_env != "gnu" || target_arch != "x86_64" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out_dir.join("glibc_compat.o");
    let lib = out_dir.join("libglibc_compat.a");
    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());

    let status = Command::new(&cc)
        .args([
            "-c",
            "-O2",
            "-fPIC",
            "-march=x86-64",
            "-mtune=generic",
            "c/glibc_compat.c",
            "-o",
        ])
        .arg(&obj)
        .status()
        .expect("failed to invoke C compiler for glibc_compat.c");
    assert!(status.success(), "cc failed compiling c/glibc_compat.c");

    let ar_status = Command::new("ar")
        .args(["crs"])
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("failed to invoke ar for libglibc_compat.a");
    assert!(ar_status.success(), "ar failed creating libglibc_compat.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=glibc_compat");
    println!("cargo:rustc-link-arg=-Wl,--wrap=__isoc23_strtol");
    println!("cargo:rustc-link-arg=-Wl,--wrap=__isoc23_sscanf");
    println!("cargo:rustc-link-arg=-Wl,--wrap=hypot");
    // Suppress weak GLIBC_2.39 VERNEED emitted by GNU ld for Rust std's optional pidfd_spawnp/pidfd_getpid probes.
    println!("cargo:rustc-link-arg=-Wl,--defsym=pidfd_spawnp=0");
    println!("cargo:rustc-link-arg=-Wl,--defsym=pidfd_getpid=0");
}
