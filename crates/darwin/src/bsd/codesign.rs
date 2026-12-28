//! What the kernel says of a process's code signature and its MAC policies.

use std::ffi::{c_char, c_int, c_void};

/// `CS_OPS_STATUS`: the code-signing flags word.
pub const CS_OPS_STATUS: u32 = 0;

/// `int csops(pid_t, unsigned int ops, void *useraddr, size_t usersize)`
///
/// Only `CS_OPS_STATUS` of this process, answered with no flags: nothing here
/// is code-signed, and a Mac reports an unsigned process the same way. Apple's
/// bash asks to learn whether it runs under the installer's restrictions.
///
/// FIXME (ACCURACY): No real code signing, this always reports success!
///
/// # Safety
///
/// `useraddr` is writable for `usersize` bytes.
pub unsafe extern "C" fn csops(
    pid: libc::pid_t,
    ops: u32,
    useraddr: *mut c_void,
    usersize: usize,
) -> c_int {
    if pid != 0 && pid != crate::process::host_self() {
        crate::errno::set(libc::ESRCH);
        return -1;
    }
    if ops != CS_OPS_STATUS {
        crate::errno::set(libc::ENOTSUP);
        return -1;
    }
    // The kernel's own check: the flags word and nothing else.
    if useraddr.is_null() || usersize != size_of::<u32>() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    // SAFETY: the caller's obligation, checked to be four bytes.
    unsafe { useraddr.cast::<u32>().write_unaligned(0) };
    0
}

/// `int __mac_syscall(const char *policy, int call, void *arg)`
///
/// Every MAC policy module is a kernel extension, and this host loads none, so
/// each policy is unregistered - what a Mac reports for a name it does not
/// know. Chromium asks AMFI for its boot-arg status and records the failure.
pub extern "C" fn mac_syscall(_policy: *const c_char, _call: c_int, _arg: *mut c_void) -> c_int {
    crate::errno::set_guest(crate::errno::DARWIN_ENOPOLICY);
    -1
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "csops" => csops,
        "__mac_syscall" => mac_syscall,
        // libsystem_kernel's older name for the same trap.
        "__sandbox_ms" => mac_syscall,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csops_reports_an_unsigned_process() {
        let mut flags = u32::MAX;
        // SAFETY: a live four-byte local.
        let rc = unsafe { csops(0, CS_OPS_STATUS, (&raw mut flags).cast(), 4) };
        assert_eq!((rc, flags), (0, 0));
        let rc = unsafe { csops(0, 99, (&raw mut flags).cast(), 4) };
        assert_eq!(rc, -1);
    }

    #[test]
    fn a_mac_policy_call_finds_no_policy() {
        let mut status = 0_u64;
        let rc = mac_syscall(c"AMFI".as_ptr(), 0x60, (&raw mut status).cast());
        assert_eq!(rc, -1);
        assert_eq!(crate::errno::guest_errno(), crate::errno::DARWIN_ENOPOLICY);
        assert_eq!(status, 0);
    }
}
