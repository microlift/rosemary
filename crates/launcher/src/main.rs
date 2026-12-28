//! The first process of a packaged Rosemary.
//!
//! A bundle carries its own glibc because the libraries in it were built
//! against a newer one than many hosts have. Using the bundled glibc on a host
//! that has a perfectly good one is worse, though: the host's graphics and
//! audio drivers, NSS modules and the like are loaded into this process, and
//! they were built for the host's glibc. So this picks: the host's when it is
//! new enough for everything in the bundle, the bundle's otherwise.
//!
//! Layout, relative to the root (the directory above this binary's own):
//!
//! ```text
//! bin/rosemary                   this program
//! libexec/rosemary               the real binary
//! lib/                           vendored libraries
//! lib-fallback/                  libraries the host should supply; used only if it does not
//! glibc/lib/ld-linux-*.so.*      vendored glibc, and its libc.so.6 and kin
//! share/rosemary/bundle.conf     see `bundle::conf`
//! ```
//!
//! Built static against musl, so it runs wherever the host glibc is too old
//! (or not glibc at all).

#[cfg(unix)]
mod bundle;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    bundle::main()
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("rosemary-launcher: there is no bundle for this system");
    std::process::ExitCode::FAILURE
}
