//! The parts of `std` that are only there on one kind of host, under one name each.
//!
//! On Unix these are `std::os`'s own. On Windows they do the same over this crate's
//! descriptors, so that a file or a socket has one number whoever opened it.

pub mod error;

#[cfg(unix)]
pub mod fd {
    pub use std::os::fd::*;
}

#[cfg(unix)]
pub mod ffi {
    pub use std::os::unix::ffi::*;
}

#[cfg(unix)]
pub mod net {
    pub use std::os::unix::net::*;
}

#[cfg(unix)]
pub mod process {
    pub use std::os::unix::process::*;
}

#[cfg(unix)]
#[path = "fs_unix.rs"]
pub mod fs;

#[cfg(windows)]
pub mod fd;
#[cfg(windows)]
pub mod ffi;
#[cfg(windows)]
#[path = "fs_windows.rs"]
pub mod fs;
#[cfg(windows)]
pub mod net;
#[cfg(windows)]
pub mod process;
