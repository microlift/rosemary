//! The BSM audit session a guest asks about.
//!
//! Darwin puts every process in an audit session, and Security's
//! `SessionGetInfo` reads its flags to decide whether the caller may put up UI.
//! Linux's audit subsystem has the same two ids - the login uid and the session
//! id - so those are answered where the host has them, and the flags are
//! derived from what this process can actually reach.

use std::ffi::c_int;

const AU_IPV4: u32 = 4;

/// `audit_token_t`: audit uid, effective ids, real ids, pid, session, generation.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuditToken {
    pub values: [u32; 8],
}

pub extern "C" fn audit_token_to_pid(token: AuditToken) -> libc::pid_t {
    token.values[5] as libc::pid_t
}

pub fn token_for_process(process: &server::protocol::Process) -> Option<AuditToken> {
    let _host = crate::syscall::ScopedHostSyscallContext::new();
    let host_pid = crate::process::host_pid(process.pid);
    let identity = starnix::process::identity(host_pid)?;
    let audit = starnix::process::audit_of(host_pid);
    Some(AuditToken {
        values: [
            audit.login_uid.unwrap_or(process.uid),
            process.euid,
            process.egid,
            process.uid,
            process.gid,
            process.pid as u32,
            audit.session.unwrap_or(process.sid as u32),
            identity.start as u32,
        ],
    })
}

pub fn current_token() -> Option<AuditToken> {
    crate::process::describe(crate::process::getpid())
        .and_then(|process| token_for_process(&process))
}

const AU_SESSION_FLAG_HAS_GRAPHIC_ACCESS: u64 = 0x0010;
const AU_SESSION_FLAG_HAS_TTY: u64 = 0x0020;
const AU_SESSION_FLAG_IS_REMOTE: u64 = 0x1000;
const AU_SESSION_FLAG_HAS_CONSOLE_ACCESS: u64 = 0x2000;
const AU_SESSION_FLAG_HAS_AUTHENTICATED: u64 = 0x4000;

/// Darwin's `struct auditinfo_addr`, from `<bsm/audit.h>`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AuditinfoAddr {
    auid: u32,
    /// `au_mask_t`: success and failure. No event is preselected here, since
    /// nothing on this host would record it.
    mask: [u32; 2],
    /// `au_tid_addr_t`: port, address type, and up to an IPv6 address.
    port: i32,
    kind: u32,
    addr: [u32; 4],
    asid: i32,
    flags: u64,
}

const _: () = {
    assert!(size_of::<AuditinfoAddr>() == 48);
    assert!(std::mem::offset_of!(AuditinfoAddr, asid) == 36);
    assert!(std::mem::offset_of!(AuditinfoAddr, flags) == 40);
};

/// Whether this process has a controlling terminal.
fn has_tty() -> bool {
    starnix::process::process(crate::process::host_self()).is_some_and(|me| me.has_tty())
}

fn session() -> AuditinfoAddr {
    let env = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let remote = env("SSH_CONNECTION") || env("SSH_CLIENT");
    let graphic = env("WAYLAND_DISPLAY") || env("DISPLAY");
    let mut flags = AU_SESSION_FLAG_HAS_AUTHENTICATED;
    if graphic {
        flags |= AU_SESSION_FLAG_HAS_GRAPHIC_ACCESS;
        if !remote {
            flags |= AU_SESSION_FLAG_HAS_CONSOLE_ACCESS;
        }
    }
    if remote {
        flags |= AU_SESSION_FLAG_IS_REMOTE;
    }
    if has_tty() {
        flags |= AU_SESSION_FLAG_HAS_TTY;
    }
    let audit = starnix::process::audit();
    AuditinfoAddr {
        // Without host audit (containers, audit off) the guest is still a
        // user's app, and Darwin would have given it that user's login.
        // SAFETY: `getuid` takes nothing and cannot fail.
        auid: audit.login_uid.unwrap_or_else(|| unsafe { libc::getuid() }),
        kind: AU_IPV4,
        // Callers compare the id to tell sessions apart, and 0 is Darwin's
        // "no session", so the POSIX session stands in when audit has none.
        // SAFETY: `getsid(0)` asks about this process only.
        asid: audit
            .session
            .map(|id| id as i32)
            .unwrap_or_else(|| unsafe { libc::getsid(0) }),
        flags,
        ..Default::default()
    }
}

/// `int getaudit_addr(struct auditinfo_addr *, u_int length)`
///
/// # Safety
///
/// `out` is writable for `length` bytes.
pub unsafe extern "C" fn getaudit_addr(out: *mut AuditinfoAddr, length: u32) -> c_int {
    // XNU refuses a short buffer outright rather than truncating.
    if (length as usize) < size_of::<AuditinfoAddr>() {
        crate::errno::set(libc::EOVERFLOW);
        return -1;
    }
    if out.is_null() {
        crate::errno::set(libc::EFAULT);
        return -1;
    }
    // SAFETY: the caller's obligation; the guest's buffer need not be aligned.
    unsafe { out.write_unaligned(session()) };
    0
}

/// `int getauid(au_id_t *)`: the login user the session was audited as.
///
/// # Safety
///
/// `out` is writable.
pub unsafe extern "C" fn getauid(out: *mut u32) -> c_int {
    if out.is_null() {
        crate::errno::set(libc::EFAULT);
        return -1;
    }
    // SAFETY: the caller's obligation.
    unsafe { out.write_unaligned(session().auid) };
    0
}

/// `int setaudit_addr(const struct auditinfo_addr *, u_int length)`
///
/// What `su` and `login` call to put the new user's session on record. Root's
/// to do on a Mac, and only root's here - by the guest's ids, see
/// `crate::credentials`.
///
/// FIXME (ACCURACY): nothing records the new session, so a later
/// `getaudit_addr` still describes the one the host gave this process. No host
/// audit trail would hold it, and the guest's only reader is itself.
///
/// # Safety
///
/// `info` is readable for `length` bytes.
pub unsafe extern "C" fn setaudit_addr(info: *const AuditinfoAddr, length: u32) -> c_int {
    if (length as usize) < size_of::<AuditinfoAddr>() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    if info.is_null() {
        crate::errno::set(libc::EFAULT);
        return -1;
    }
    if !crate::credentials::current().is_root() {
        crate::errno::set(libc::EPERM);
        return -1;
    }
    0
}

/// `int audit_submit(short au_event, au_id_t auid, char status, int reterr,
/// const char *fmt, ...)`: a BSM record of an event like a `su`.
///
/// Accepted and dropped: this host keeps no BSM trail for a guest to write to,
/// and the callers treat the record as a side effect, not a step that must
/// succeed.
pub extern "C" fn audit_submit(_event: i16, _auid: u32, _status: i8, _error: c_int) -> c_int {
    0
}

exports::exports! {
    functions {
        "getaudit_addr" => getaudit_addr,
        "getauid" => getauid,
        "setaudit_addr" => setaudit_addr,
        "audit_submit" => audit_submit,
        "audit_token_to_pid" => audit_token_to_pid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Darwin's `AU_DEFAUDITID`: no login uid.
    const AU_DEFAUDITID: u32 = u32::MAX;

    #[test]
    fn audit_token_identifies_the_current_task_and_publishes_eight_words() {
        let token = current_token().unwrap();
        assert_eq!(size_of::<AuditToken>(), 32);
        assert_eq!(token.values[5], crate::process::getpid() as u32);
        assert_eq!(token.values[1], crate::credentials::current().euid);
        assert_eq!(token, current_token().unwrap());
        let mut output = [0xfeed_cafeu32; 10];
        let mut count = 7;
        // SAFETY: the buffer holds ten writable words, including two sentinels.
        unsafe {
            assert_eq!(
                crate::mach::info::task_info(
                    crate::mach::space::TASK_SELF,
                    15,
                    output.as_mut_ptr().cast(),
                    &mut count
                ),
                crate::mach::kern::KERN_INVALID_ARGUMENT
            );
            assert_eq!(output, [0xfeed_cafe; 10]);
            count = 10;
            assert_eq!(
                crate::mach::info::task_info(
                    crate::mach::space::TASK_SELF,
                    15,
                    output.as_mut_ptr().cast(),
                    &mut count
                ),
                0
            );
        }
        assert_eq!(count, 8);
        assert_eq!(&output[..8], &token.values);
        assert_eq!(&output[8..], &[0xfeed_cafe; 2]);
    }

    #[test]
    fn a_described_process_supplies_every_credential_word() {
        let mut process = crate::process::describe(crate::process::getpid()).unwrap();
        process.euid = 501;
        process.egid = 20;
        process.uid = 502;
        process.gid = 21;
        let token = token_for_process(&process).unwrap();
        assert_eq!(&token.values[1..6], &[501, 20, 502, 21, process.pid as u32]);
        let host_pid = crate::process::host_pid(process.pid);
        let audit = starnix::process::audit_of(host_pid);
        assert_eq!(token.values[0], audit.login_uid.unwrap_or(process.uid));
        assert_eq!(token.values[6], audit.session.unwrap_or(process.sid as u32));
        assert_eq!(
            token.values[7],
            starnix::process::identity(host_pid).unwrap().start as u32
        );
    }

    #[test]
    fn getaudit_addr_describes_an_authenticated_session() {
        let mut info = AuditinfoAddr::default();
        // SAFETY: a structure of this test's own, of exactly the size given.
        let rc = unsafe { getaudit_addr(&mut info, size_of::<AuditinfoAddr>() as u32) };
        assert_eq!(rc, 0);
        assert_ne!(info.auid, AU_DEFAUDITID);
        assert_ne!(info.asid, 0);
        assert_eq!(info.kind, AU_IPV4);
        assert_ne!(info.flags & AU_SESSION_FLAG_HAS_AUTHENTICATED, 0);
    }

    #[test]
    fn getaudit_addr_refuses_a_short_buffer() {
        let mut info = AuditinfoAddr::default();
        // SAFETY: as above, but with a length one byte short.
        let rc = unsafe { getaudit_addr(&mut info, size_of::<AuditinfoAddr>() as u32 - 1) };
        assert_eq!(rc, -1);
        assert_eq!(crate::errno::get(), libc::EOVERFLOW);
        assert_eq!(info.auid, 0, "nothing was written");
    }
}
