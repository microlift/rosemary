//! POSIX over Win32, with Linux's values and layouts.
//!
//! Descriptors ([`fd`]) are this process's own table over Win32 handles, sockets and
//! objects with neither. Signals ([`signal`]) are delivered here, from exceptions and
//! from other threads. What Windows has no counterpart to fails as it would on a Unix
//! host without it.
//!
//! Every C function here is `unsafe` under the contract POSIX gives it: a pointer is
//! valid for what the call reads or writes, a string is NUL-terminated, and an object
//! was made by the call that makes one.

mod advisory;
pub(crate) mod borrowed;
mod consts;
mod copy;
mod dl;
mod epoll;
pub(crate) mod errno;
mod event;
mod fd;
mod file;
mod library;
mod local;
mod locale;
mod lock;
mod math;
mod memory;
mod net;
mod path;
mod pipe;
mod poll;
mod process;
mod search;
mod signal;
mod socket;
mod string;
mod sync;
mod system;
mod thread;
mod time;
mod types;
mod user;
mod wide;
mod zone;

pub use consts::*;
pub use copy::copy_checked;
pub use dl::*;
pub use epoll::*;
pub use errno::__errno_location;
pub use event::*;
pub use fd::*;
pub use file::*;
pub use locale::*;
pub use memory::*;
pub use net::*;
pub use pipe::*;
pub use poll::*;
pub use process::*;
pub use search::*;
pub use signal::*;
pub use socket::*;
pub use string::*;
pub use sync::*;
pub use system::*;
pub use thread::*;
pub use time::*;
pub use types::*;
pub use user::*;
pub use wide::*;

pub(crate) use file::{device_name, kept_mode, make_symlink};
pub(crate) use path::{to_posix, to_win32};
pub(crate) use process::{end, signal_of};
