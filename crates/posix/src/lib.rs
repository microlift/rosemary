//! The host's C library, under the names POSIX gives it.
//!
//! On a Unix host this is the `libc` crate and nothing else. Windows has no such
//! library, so there the same names are implemented over Win32, with Linux's values
//! and layouts: every non-macOS path in this workspace already translates Darwin's
//! to and from those, and so needs no third spelling.
//!
//! [`os`] does the same for the parts of `std` that exist only on Unix, and for the
//! errors `std` reports, which on Windows are not errno values.

#[cfg(unix)]
pub use libc::*;

#[cfg(windows)]
#[allow(non_camel_case_types, non_snake_case)]
mod win;
#[cfg(windows)]
pub use win::*;

pub mod os;
