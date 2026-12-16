//! `__mac_syscall`: calls into MAC policy modules. A call is forwarded only
//! when its answer depends on the file it names, or on a process's sandbox,
//! which the guest shares with the companion, rather than on the calling
//! process's code identity, which is the companion's. An answer from code
//! identity is worked out from the guest's own signature instead.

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

const AMFI: &[u8] = b"AMFI";
/// libsystem's `amfi_check_dyld_policy_self`.
const AMFI_CHECK_DYLD_POLICY_SELF: u64 = 90;

const SANDBOX: &[u8] = b"Sandbox";
/// libsandbox's check call: may a process perform an operation, here on a
/// filter argument. `rootless_check_trusted` asks it whether launchd may
/// write a path, which is how GPU bundles are found to be SIP-protected.
const SANDBOX_CHECK: u64 = 2;
/// The check's argument block, as libsandbox fills it; the kernel copies
/// this much. Fields past `class` are zero in every caller seen.
const SANDBOX_CHECK_SIZE: usize = 0xa0;
const SANDBOX_CHECK_RESULT: usize = 0x00;
const SANDBOX_CHECK_PID: usize = 0x08;
const SANDBOX_CHECK_OPERATION: usize = 0x10;
const SANDBOX_CHECK_TYPE: usize = 0x18;
const SANDBOX_CHECK_ARGUMENT: usize = 0x20;
const SANDBOX_CHECK_FLAGS: usize = 0x28;
const SANDBOX_CHECK_CLASS: usize = 0x38;
/// `SANDBOX_FILTER_PATH`, whose argument is a path; other filters take
/// integers such as descriptors.
const SANDBOX_FILTER_PATH: u64 = 1;
const SANDBOX_FILTER_TYPE_MASK: u64 = 0xff;
/// Longest operation or rootless class name.
const SANDBOX_NAME_MAX: usize = 256;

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
        (SANDBOX, SANDBOX_CHECK) => sandbox_check(k, a.x[2]),
        (AMFI, AMFI_CHECK_DYLD_POLICY_SELF) => dyld_policy(k, a.x[2]),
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
    let file;
    let target = if call == QTN_GETINFO_PATH {
        path = k
            .space()
            .read_cstr(target, MAXPATHLEN)
            .map_err(|_| libc::EFAULT)?;
        path.push(0);
        path.as_ptr() as u64
    } else {
        file = k.process.fds.lock().unwrap().file(target as i32)?;
        file.raw() as u64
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

/// AMFI would answer for the companion, so the guest's answer comes from
/// its own signature, or the call fails as on a host without the policy.
fn dyld_policy(k: &mut Kernel, arg: u64) -> SysResult {
    let block = copy_in(k, arg, 2 * size_of::<u64>())?;
    let input = u64::from_le_bytes(block[..8].try_into().unwrap());
    let output = u64::from_le_bytes(block[8..].try_into().unwrap());
    let identity = *k.process.code_identity.lock().unwrap();
    let allowed = crate::amfi::guest_policy(identity.as_ref(), input).ok_or(libc::ENOSYS)?;
    copy_out(k, output, &allowed.to_le_bytes())?;
    Ok((0, 0))
}

fn sandbox_check(k: &mut Kernel, arg: u64) -> SysResult {
    let mut block = copy_in(k, arg, SANDBOX_CHECK_SIZE)?;
    let word = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let path_argument =
        word(&block, SANDBOX_CHECK_TYPE) & SANDBOX_FILTER_TYPE_MASK == SANDBOX_FILTER_PATH;
    let mut strings = Vec::new();
    for (at, max) in [
        (SANDBOX_CHECK_OPERATION, SANDBOX_NAME_MAX),
        (SANDBOX_CHECK_ARGUMENT, MAXPATHLEN),
        (SANDBOX_CHECK_CLASS, SANDBOX_NAME_MAX),
    ] {
        let guest = word(&block, at);
        if guest == 0 || (at == SANDBOX_CHECK_ARGUMENT && !path_argument) {
            continue;
        }
        let mut s = k.space().read_cstr(guest, max).map_err(|_| libc::EFAULT)?;
        s.push(0);
        block[at..at + 8].copy_from_slice(&(s.as_ptr() as u64).to_le_bytes());
        strings.push(s);
    }
    // Any other guest address would reach the kernel untranslated.
    let known = [
        SANDBOX_CHECK_RESULT,
        SANDBOX_CHECK_PID,
        SANDBOX_CHECK_OPERATION,
        SANDBOX_CHECK_TYPE,
        SANDBOX_CHECK_ARGUMENT,
        SANDBOX_CHECK_FLAGS,
        SANDBOX_CHECK_CLASS,
    ];
    let foreign = (0..SANDBOX_CHECK_SIZE)
        .step_by(8)
        .find(|&at| !known.contains(&at) && k.space().is_guest_pointer(word(&block, at)));
    if let Some(at) = foreign {
        eprintln!(
            "[hv] refusing sandbox check with a guest address at +{at:#x}: {}",
            String::from_utf8_lossy(strings.first().map_or(&[][..], |s| &s[..s.len() - 1]))
        );
        return Err(libc::ENOSYS);
    }
    let guest_result = word(&block, SANDBOX_CHECK_RESULT);
    let mut result = 0u64;
    if guest_result != 0 {
        result = u64::from_le_bytes(copy_in(k, guest_result, 8)?.try_into().unwrap());
        block[..8].copy_from_slice(&(&raw mut result as u64).to_le_bytes());
    }
    let policy = c"Sandbox";
    // SAFETY: the block's pointers name `strings` and `result`, alive here.
    let ret = unsafe {
        __mac_syscall(
            policy.as_ptr(),
            SANDBOX_CHECK as c_int,
            block.as_mut_ptr().cast(),
        )
    };
    let errno = std::io::Error::last_os_error().raw_os_error();
    if guest_result != 0 {
        copy_out(k, guest_result, &result.to_le_bytes())?;
    }
    if ret != 0 {
        return Err(errno.unwrap_or(libc::EIO));
    }
    Ok((0, 0))
}
