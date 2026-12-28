//! Any other Unix. A process is known to exist and nothing more, which is
//! enough for a process list to be right and every measurement to read zero.

pub mod signal;

pub(crate) use crate::files::unsupported as files;

pub(crate) use crate::sandbox::none as sandbox;

/// No call reaches this process's memory through the kernel more directly
/// than a pipe does.
pub mod memory {
    pub use crate::memory::piped::{read, write};

    pub use crate::memory::named::object;

    /// Unknown here, and only a hint, so not asked for.
    pub const NORESERVE: libc::c_int = 0;

    pub const HUGE_2MB: Option<crate::memory::HugePages> = None;

    pub fn exclude_from_fork(_address: usize, _len: usize) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    pub(crate) use crate::memory::no_dma_buf as dma_buf;
}

use libc::os::error::ErrorExt;
use libc::os::fd::RawFd;
use std::io;
use std::path::PathBuf;

use crate::process::{Audit, Descriptor, Footprint, Identity, Process, Region, Thread, Usage};
use crate::socket::Peer;
use crate::system::{CpuTicks, Memory, Swap};

fn exists(pid: i32) -> bool {
    // SAFETY: signal zero only checks that the pid can be signalled.
    unsafe { libc::kill(pid, 0) == 0 }
    || io::Error::last_os_error().errno() == Some(libc::EPERM)
}

fn unsupported() -> io::Error {
    io::Error::from(io::ErrorKind::Unsupported)
}

pub fn identity(pid: i32) -> Option<Identity> {
    exists(pid).then(Identity::default)
}

pub fn process(pid: i32) -> Option<Process> {
    exists(pid).then(Process::default)
}

pub fn footprint(pid: i32) -> Option<Footprint> {
    exists(pid).then(Footprint::default)
}

pub fn usage(pid: i32) -> Option<Usage> {
    exists(pid).then(Usage::default)
}

pub fn threads(pid: i32) -> Option<Vec<Thread>> {
    exists(pid).then(Vec::new)
}

pub fn thread(_pid: i32, _tid: i32) -> Option<Thread> {
    None
}

pub fn has_thread(_tid: i32) -> bool {
    false
}

pub fn command_line(_pid: i32) -> Option<Vec<u8>> {
    None
}

pub fn descriptors(_pid: i32) -> io::Result<Vec<Descriptor>> {
    Err(unsupported())
}

pub fn internet_socket(_pid: i32, _fd: i32) -> Option<crate::socket::InternetSocket> {
    None
}

pub fn unix_socket(_pid: i32, _fd: i32) -> Option<crate::socket::UnixSocket> {
    None
}

pub fn region_count(pid: i32) -> Option<u32> {
    regions(pid).ok().map(|regions| regions.len() as u32)
}

pub fn regions(_pid: i32) -> io::Result<Vec<Region>> {
    Err(unsupported())
}

pub fn audit() -> Audit {
    Audit::default()
}

pub fn set_name(_name: &std::ffi::CStr) -> io::Result<()> {
    Err(unsupported())
}

pub fn memory() -> Memory {
    Memory::default()
}

pub fn cpu_ticks() -> CpuTicks {
    CpuTicks::default()
}

pub fn physical_cores() -> Option<u32> {
    None
}

pub fn cpu_brand() -> Option<String> {
    None
}

pub fn host_uuid() -> Option<[u8; 16]> {
    None
}

pub fn packages() -> Option<u32> {
    None
}

pub fn cpu_frequency() -> Option<u64> {
    None
}

pub fn booted() -> Option<std::time::SystemTime> {
    None
}

pub fn swap() -> Option<Swap> {
    None
}

pub fn max_processes() -> Option<u32> {
    None
}

pub fn peer(fd: RawFd) -> Option<Peer> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: two writable ids.
    let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    (rc == 0).then_some(Peer {
        pid: None,
        uid,
        gid,
    })
}

pub fn in_use(_pid: i32) -> Option<crate::process::InUse> {
    None
}

pub fn fd_path(_fd: RawFd) -> Option<PathBuf> {
    None
}

pub fn fd_target(fd: RawFd) -> Option<PathBuf> {
    fd_path(fd)
}

pub fn folds_case(_directory: &std::ffi::CStr) -> bool {
    false
}

pub fn full_path(_: &std::path::Path) -> io::Result<std::path::PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn reserve(_: RawFd, _: libc::off_t, _: libc::off_t) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn reflink(_: &std::path::Path, _: &std::path::Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn errno_location() -> *mut libc::c_int {
    // SAFETY: takes no argument and returns this thread's own slot.
    unsafe { libc::__error() }
}

pub fn xattr_get_fd(_: RawFd, _: &std::ffi::CStr, _: &mut [u8]) -> io::Result<usize> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn xattr_get_path(
    _: &std::ffi::CStr,
    _: &std::ffi::CStr,
    _: &mut [u8],
    _: bool,
) -> io::Result<usize> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn xattr_set_fd(_: RawFd, _: &std::ffi::CStr, _: &[u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn xattr_set_path(_: &std::ffi::CStr, _: &std::ffi::CStr, _: &[u8], _: bool) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn xattr_remove_fd(_: RawFd, _: &std::ffi::CStr) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn xattr_remove_path(_: &std::ffi::CStr, _: &std::ffi::CStr, _: bool) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn xattr_is_missing(_: &io::Error) -> bool {
    false
}

pub fn hardware_address(_name: &std::ffi::CStr) -> Option<[u8; 6]> {
    None
}

pub fn link_medium(_name: &std::ffi::CStr) -> Option<crate::net::Link> {
    None
}

pub fn enter_total_store_order() -> bool {
    false
}

/// Pages are the granule here.
pub fn protection_granule() -> Option<u64> {
    None
}
