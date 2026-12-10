//! `__mac_syscall`: calls into MAC policy modules. A call is forwarded only
//! when its answer depends on the file it names rather than on the calling
//! process, since the guest's process identity is not the companion's.

use std::ffi::{c_char, c_int, c_void};

use crate::kernel::Kernel;
use crate::syscall::{Args, SysResult, copy_in, copy_out};

const MAXPATHLEN: usize = 1024;

const QUARANTINE: &[u8] = b"Quarantine";
/// libquarantine's `__qtn_syscall_quarantine_getinfo_path` and `_fd`.
const QTN_GETINFO_PATH: u64 = 80;
const QTN_GETINFO_FD: u64 = 82;
/// libquarantine asks with a `QTN_SERIALIZED_DATA_MAX` buffer; anything
/// larger is not a label it could parse.
const QTN_INFO_MAX: u64 = 4096;

unsafe extern "C" {
    fn __mac_syscall(policy: *const c_char, call: c_int, arg: *mut c_void) -> c_int;
}

/// The argument block of the quarantine getinfo calls.
#[repr(C)]
struct QtnGetInfo {
    /// A path pointer, or a file descriptor.
    target: u64,
    len: *mut u64,
    buf: *mut u8,
}

pub(crate) fn dispatch(k: &mut Kernel, a: &Args) -> SysResult {
    let policy = k.space().read_cstr(a.x[0], 64).unwrap_or_default();
    match (policy.as_slice(), a.x[1]) {
        (QUARANTINE, QTN_GETINFO_PATH | QTN_GETINFO_FD) => quarantine_getinfo(k, a.x[1], a.x[2]),
        _ => {
            eprintln!(
                "[hv] unimplemented __mac_syscall({}, {})",
                String::from_utf8_lossy(&policy),
                a.x[1]
            );
            Err(libc::ENOSYS)
        }
    }
}

fn quarantine_getinfo(k: &mut Kernel, call: u64, arg: u64) -> SysResult {
    let words = copy_in(k, arg, size_of::<QtnGetInfo>())?;
    let word = |i: usize| u64::from_le_bytes(words[i * 8..i * 8 + 8].try_into().unwrap());
    let (target, guest_len, guest_buf) = (word(0), word(1), word(2));
    let len = u64::from_le_bytes(copy_in(k, guest_len, 8)?.try_into().unwrap());
    let mut buf = vec![0u8; len.min(QTN_INFO_MAX) as usize];
    let mut host_len = buf.len() as u64;
    let mut path;
    let target = if call == QTN_GETINFO_PATH {
        path = k
            .space()
            .read_cstr(target, MAXPATHLEN)
            .map_err(|_| libc::EFAULT)?;
        path.push(0);
        path.as_ptr() as u64
    } else {
        target
    };
    let mut block = QtnGetInfo {
        target,
        len: &mut host_len,
        buf: buf.as_mut_ptr(),
    };
    let policy = c"Quarantine";
    let ret = unsafe { __mac_syscall(policy.as_ptr(), call as c_int, (&raw mut block).cast()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    let n = host_len.min(buf.len() as u64);
    copy_out(k, guest_buf, &buf[..n as usize])?;
    copy_out(k, guest_len, &n.to_le_bytes())?;
    Ok((0, 0))
}
