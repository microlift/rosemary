//! The host objects behind `EVFILT_TIMER` and `EVFILT_PROC` where a timer and a process
//! can each be a descriptor: a timerfd and a pidfd.

use libc::os::fd::{AsRawFd, OwnedFd};
use std::ffi::c_int;

use super::*;

/// Darwin's wait status: `WCOREFLAG` for a core dump, and the mask of an
/// exit code.
const WCOREFLAG: u32 = 0x80;
const EXIT_CODE_MASK: u32 = 0xff;

/// `EVFILT_TIMER`: a timerfd armed as Darwin's `filt_timervalidate` would.
pub(super) fn timer(schedule: Schedule) -> Result<OwnedFd, c_int> {
    let Schedule {
        first,
        period,
        clock,
        ..
    } = schedule;
    // SAFETY: plain flags; the descriptor is owned below.
    let fd = owned(unsafe { libc::timerfd_create(clock, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) })?;
    let spec = libc::itimerspec {
        it_interval: timespec(period),
        // A zero `it_value` disarms a timerfd, so "at once" is a nanosecond.
        it_value: timespec(first.unwrap_or(1)),
    };
    // SAFETY: the timerfd just created and a spec this function owns.
    if unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &raw const spec, std::ptr::null_mut()) }
        < 0
    {
        return Err(crate::errno::get());
    }
    Ok(fd)
}

/// How many times `timerfd` expired since the last call.
pub(super) fn expirations(timerfd: c_int) -> u64 {
    let mut expirations: u64 = 0;
    // SAFETY: eight bytes into a `u64`; the timerfd is non-blocking.
    let read = unsafe { libc::read(timerfd, (&raw mut expirations).cast(), size_of::<u64>()) };
    match read == size_of::<u64>() as isize {
        true => expirations,
        false => 0,
    }
}

/// `EVFILT_PROC`: a pidfd for host process `pid`.
pub(super) fn process(pid: libc::pid_t) -> Result<OwnedFd, c_int> {
    #[cfg(windows)]
    let fd = unsafe { libc::pidfd_open(pid, 0) };
    #[cfg(target_os = "linux")]
    // SAFETY: `pidfd_open` takes a pid and flags; the descriptor is owned below.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as c_int;
    let fd = owned(fd)?;
    // Darwin finds no process that has already exited, zombie or not.
    if exited(fd.as_raw_fd()) {
        return Err(libc::ESRCH);
    }
    Ok(fd)
}

fn exited(pidfd: c_int) -> bool {
    let mut probe = libc::pollfd {
        fd: pidfd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one `pollfd` this function owns, and no wait.
    unsafe { libc::poll(&raw mut probe, 1, 0) > 0 && probe.revents & libc::POLLIN != 0 }
}

/// Ask about `pidfd`'s process as its parent, without reaping it.
fn peek_child(pidfd: c_int) -> Option<libc::siginfo_t> {
    // SAFETY: zero is a valid `siginfo_t`, and what `WNOHANG` leaves when the
    // child is still running.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    // SAFETY: a pidfd and a `siginfo_t` this function owns.
    match unsafe { libc::waitid(libc::P_PIDFD, pidfd as libc::id_t, &raw mut info, options) } {
        0 => Some(info),
        _ => None,
    }
}

/// Whether `pidfd`'s process is this process's child.
pub(super) fn is_child(pidfd: c_int, _: libc::pid_t) -> bool {
    peek_child(pidfd).is_some()
}

/// The Darwin wait status of `pidfd`'s process once it has exited, left for
/// the guest to reap; 0 for a process that is not a child.
// FIXME (ACCURACY): Darwin records the status at exit; a child the guest
// reaped before the queue looked reports a status of 0.
pub(super) fn exit_status(pidfd: c_int) -> Option<u32> {
    if !exited(pidfd) {
        return None;
    }
    let Some(info) = peek_child(pidfd) else {
        return Some(0);
    };
    // SAFETY: `waitid` filled in a child's exit.
    let (code, status) = unsafe { (info.si_code, info.si_status()) };
    let signal = || crate::signal::signal_from_host(status).unwrap_or(status) as u32;
    Some(match code {
        libc::CLD_EXITED => (status as u32 & EXIT_CODE_MASK) << EXIT_CODE_SHIFT,
        libc::CLD_KILLED => signal(),
        libc::CLD_DUMPED => signal() | WCOREFLAG,
        _ => 0,
    })
}
