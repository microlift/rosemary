//! Linux: `process_vm_readv` and `process_vm_writev` on this process, which
//! the kernel answers without the ptrace check another process would need.
//! Where a sandbox refuses them, the pipe does the same job a page at a time.

use core::ffi::c_void;
use libc::os::fd::{FromRawFd, OwnedFd};
use std::io;

use crate::memory::piped;

pub const NORESERVE: libc::c_int = libc::MAP_NORESERVE;

pub const HUGE_2MB: Option<crate::memory::HugePages> = Some(crate::memory::HugePages {
    flags: libc::MAP_HUGETLB | libc::MAP_HUGE_2MB,
    fd: -1,
});

/// Whether the calls were refused once, so the rest go straight to the pipe.
static REFUSED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn refused(errno: i32) -> bool {
    matches!(errno, libc::ENOSYS | libc::EPERM)
}

/// Copy as far as the kernel will, from `remote` into `local`, returning how far
/// that was. `None` when the call itself is unavailable.
fn transfer(write: bool, remote: usize, local: *mut c_void, len: usize) -> Option<usize> {
    let mut done = 0;
    while done < len {
        let local = libc::iovec {
            iov_base: local.wrapping_byte_add(done),
            iov_len: len - done,
        };
        let remote = libc::iovec {
            iov_base: (remote + done) as *mut c_void,
            iov_len: len - done,
        };
        // SAFETY: one iovec each side; the kernel checks both ranges.
        let n = unsafe {
            match write {
                false => libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0),
                true => libc::process_vm_writev(libc::getpid(), &local, 1, &remote, 1, 0),
            }
        };
        if n <= 0 {
            if n < 0 && done == 0 && refused(crate::errno::get()) {
                REFUSED.store(true, core::sync::atomic::Ordering::Relaxed);
                return None;
            }
            break;
        }
        done += n as usize;
    }
    Some(done)
}

pub fn read(address: usize, out: &mut [u8]) -> usize {
    if !REFUSED.load(core::sync::atomic::Ordering::Relaxed)
        && let Some(done) = transfer(false, address, out.as_mut_ptr().cast(), out.len())
    {
        return done;
    }
    piped::read(address, out)
}

/// # Safety
///
/// As [`crate::memory::write`].
pub unsafe fn write(address: usize, data: &[u8]) -> usize {
    if !REFUSED.load(core::sync::atomic::Ordering::Relaxed)
        && let Some(done) = transfer(true, address, data.as_ptr().cast_mut().cast(), data.len())
    {
        return done;
    }
    // SAFETY: the caller's obligation.
    unsafe { piped::write(address, data) }
}

pub fn object() -> io::Result<OwnedFd> {
    // Sealable, as a dma-buf of it needs it never to shrink.
    let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    // SAFETY: NUL-terminated name and valid memfd_create flags.
    match unsafe { libc::memfd_create(c"rosemary-memory-object".as_ptr(), flags) } {
        -1 => Err(io::Error::last_os_error()),
        // SAFETY: a descriptor the call just opened.
        fd => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
    }
}

pub fn exclude_from_fork(address: usize, len: usize) -> io::Result<()> {
    // SAFETY: advice about a range, which the kernel checks is mapped.
    match unsafe { libc::madvise(address as *mut c_void, len, libc::MADV_DONTFORK) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `struct udmabuf_create` from `linux/udmabuf.h`.
#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

const UDMABUF_FLAGS_CLOEXEC: u32 = 0x01;
const UDMABUF_CREATE: rustix::ioctl::Opcode =
    rustix::ioctl::opcode::write::<UdmabufCreate>(b'u', 0x42);

/// `/dev/udmabuf`, opened once per process. Lazily, since opening can fail
/// and most processes never make a dma-buf; a later change to the device's
/// permissions is not seen.
fn udmabuf() -> io::Result<&'static OwnedFd> {
    static DEVICE: std::sync::OnceLock<Result<OwnedFd, i32>> = std::sync::OnceLock::new();
    DEVICE
        .get_or_init(|| {
            // SAFETY: NUL-terminated path and valid open flags.
            match unsafe { libc::open(c"/dev/udmabuf".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) } {
                -1 => Err(io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO)),
                // SAFETY: a descriptor the call just opened.
                fd => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
            }
        })
        .as_ref()
        .map_err(|&errno| libc::os::error::from_errno(errno))
}

pub fn dma_buf(object: &OwnedFd, len: u64) -> io::Result<OwnedFd> {
    use libc::os::fd::AsRawFd;
    let device = udmabuf()?;
    // udmabuf pins the pages, so it refuses an object that could shrink.
    // SAFETY: valid file descriptor and F_ADD_SEALS flag.
    if unsafe { libc::fcntl(object.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let create = UdmabufCreate {
        memfd: object.as_raw_fd() as u32,
        flags: UDMABUF_FLAGS_CLOEXEC,
        offset: 0,
        size: len,
    };
    // SAFETY: the request udmabuf_create is for, with one.
    match unsafe { libc::ioctl(device.as_raw_fd(), UDMABUF_CREATE as _, &create) } {
        -1 => Err(io::Error::last_os_error()),
        // SAFETY: a descriptor the call just opened.
        fd => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
    }
}
