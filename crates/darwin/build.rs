fn main() {
    println!("cargo:rerun-if-changed=src/fortify.c");
    println!("cargo:rerun-if-changed=src/pthread/cleanup.c");
    println!("cargo:rerun-if-changed=src/sprintf.c");

    // Hosts where Rosemary puts the Darwin TSD array in the register Darwin code
    // reads it from, beside the host's own thread pointer: `%gs` on x86-64, and
    // `TPIDRRO_EL0` on aarch64 Linux through `kernel/linux`.
    println!("cargo::rustc-check-cfg=cfg(installs_tsd_register)");
    // Hosts where the keys guests are given index that array, which emulated guests
    // reach through a thread pointer of their own.
    println!("cargo::rustc-check-cfg=cfg(owns_tsd_keys)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let installs = matches!(
        (os.as_str(), arch.as_str()),
        ("linux" | "freebsd", "x86_64") | ("linux", "aarch64")
    );
    if installs {
        println!("cargo::rustc-cfg=installs_tsd_register");
    }
    if installs || os == "windows" {
        println!("cargo::rustc-cfg=owns_tsd_keys");
    }

    let mut build = cc::Build::new();
    build.file("src/fortify.c").file("src/sprintf.c");
    // Windows has no `pthread.h`, and `libc` says there how a cleanup is done.
    if os != "windows" {
        build.file("src/pthread/cleanup.c");
    }
    build.compile("libdarwin.a");
}
