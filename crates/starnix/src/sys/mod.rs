//! One backend per host, each answering the same set of functions.
//!
//! This is the only place in the crate that branches on the host.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
pub use freebsd::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(not(target_os = "macos"))]
pub fn set_background(background: bool) -> std::io::Result<()> {
    const BACKGROUND_NICE: libc::c_int = 19;
    let nice = if background { BACKGROUND_NICE } else { 0 };
    // Use the PID since zero can mean just the calling thread.
    // SAFETY: plain system calls on this process.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::getpid() as _, nice) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{CAN_FORK, detach, roots, start_detached};

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
mod sysctl;

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
mod ifmedia;
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
pub use ifmedia::{hardware_address, link_medium};

#[cfg(target_os = "linux")]
mod procmap;

#[cfg(any(target_os = "linux", windows))]
mod ucontext;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
mod kinfo;

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos",
    windows
)))]
mod other;
#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos",
    windows
)))]
pub use other::*;
