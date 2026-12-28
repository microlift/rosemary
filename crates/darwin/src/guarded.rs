//! Guarded descriptors: ones only the holder of a 64-bit id may close.
//!
//! The kernel keeps the guard with the descriptor on Darwin. No host has one,
//! so they are kept here and checked by the calls a guest closes or duplicates
//! a descriptor with.
//!
//! FIXME (ACCURACY): `F_DUPFD`, `sendmsg` and `fileport_makeport` do not check
//! for a guard, and a forked child keeps the guarded descriptors that Darwin
//! would have closed in it.

use std::collections::HashMap;
use std::ffi::c_int;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// `guardid_t`
type GuardId = u64;

const GUARD_CLOSE: u32 = 1 << 0;
const GUARD_DUP: u32 = 1 << 1;
const GUARD_SOCKET_IPC: u32 = 1 << 2;
const GUARD_FILEPORT: u32 = 1 << 3;
const GUARD_WRITE: u32 = 1 << 4;

/// The attributes every guard has to include.
const GUARD_REQUIRED: u32 = GUARD_DUP;
const GUARD_ALL: u32 =
    GUARD_REQUIRED | GUARD_CLOSE | GUARD_SOCKET_IPC | GUARD_FILEPORT | GUARD_WRITE;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Guard {
    id: GuardId,
    attributes: u32,
}

struct Entry {
    guard: Guard,
    /// A forked child has none of its parent's guards.
    owner: u32,
}

/// How many entries [`GUARDS`] holds, so that a `close` in a program without
/// guards takes no lock.
static COUNT: AtomicUsize = AtomicUsize::new(0);
static GUARDS: Mutex<Option<HashMap<c_int, Entry>>> = Mutex::new(None);

struct Guards(MutexGuard<'static, Option<HashMap<c_int, Entry>>>);

impl Guards {
    fn lock() -> Self {
        Self(GUARDS.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn get(&self, fd: c_int) -> Option<Guard> {
        let entry = self.0.as_ref()?.get(&fd)?;
        (entry.owner == std::process::id()).then_some(entry.guard)
    }

    fn set(&mut self, fd: c_int, guard: Option<Guard>) {
        let map = self.0.get_or_insert_default();
        match guard {
            Some(guard) => {
                let owner = std::process::id();
                map.insert(fd, Entry { guard, owner });
            }
            None => {
                map.remove(&fd);
            }
        }
        COUNT.store(map.len(), Ordering::Release);
    }
}

/// End the process if `fd` is guarded against `operation`, as the `EXC_GUARD`
/// the kernel raises does.
fn enforce(fd: c_int, attribute: u32, operation: &str) {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let guard = Guards::lock().get(fd);
    if guard.is_some_and(|guard| guard.attributes & attribute != 0) {
        eprintln!("rosemary: EXC_GUARD: {operation} of guarded descriptor {fd}");
        // SAFETY: a signal to this process only.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}

pub fn check_close(fd: c_int) {
    enforce(fd, GUARD_CLOSE, "close");
}

pub fn check_dup(fd: c_int) {
    enforce(fd, GUARD_DUP, "dup");
}

/// `int change_fdguard_np(int fd, const guardid_t *guard, u_int guardflags,
/// const guardid_t *nguard, u_int nguardflags, int *fdflagsp)`
///
/// # Safety
///
/// Each pointer is null or valid for the access its type and direction name.
pub unsafe extern "C" fn change_fdguard_np(
    fd: c_int,
    old: *const GuardId,
    old_attributes: u32,
    new: *const GuardId,
    new_attributes: u32,
    fd_flags: *mut c_int,
) -> c_int {
    // SAFETY: null or readable, per the caller.
    let (old_id, new_id, wanted_flags) =
        unsafe { (old.as_ref(), new.as_ref(), fd_flags.as_ref().copied()) };

    let mut guards = Guards::lock();
    // SAFETY: an integer descriptor, whose flags are only read.
    let host_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if host_flags < 0 {
        return fail(libc::EBADF);
    }
    if !fd_flags.is_null() {
        // `FD_CLOEXEC` is 1 on Darwin and on every host.
        // SAFETY: writable, per the caller.
        unsafe { fd_flags.write(host_flags & libc::FD_CLOEXEC) };
    }

    let current = guards.get(fd);
    match current {
        Some(_) if old_id.is_none() || old_attributes == 0 => return fail(libc::EINVAL),
        Some(_) if old_id == Some(&0) => return fail(libc::EPERM),
        None if old_id.is_some() || old_attributes != 0 => return fail(libc::EINVAL),
        _ => {}
    }
    let replacement = match new_id {
        Some(&id) => {
            if id == 0
                || new_attributes & GUARD_REQUIRED != GUARD_REQUIRED
                || new_attributes & !GUARD_ALL != 0
            {
                return fail(libc::EINVAL);
            }
            let attributes = new_attributes;
            Some(Guard { id, attributes })
        }
        None => None,
    };
    let named = old_id.map(|&id| Guard {
        id,
        attributes: old_attributes,
    });
    if current != named {
        return fail(libc::EPERM);
    }

    // A guarded descriptor is always close-on-exec. The caller's flags take
    // effect again once it is not.
    let flags = match (replacement, wanted_flags) {
        (Some(_), _) => Some(libc::FD_CLOEXEC),
        (None, wanted) => wanted.map(|flags| flags & libc::FD_CLOEXEC),
    };
    if let Some(flags) = flags {
        // SAFETY: an integer descriptor and flags.
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags) };
    }
    guards.set(fd, replacement);
    0
}

/// `int guarded_close_np(int fd, const guardid_t *guard)`
///
/// # Safety
///
/// `guard` is null or readable.
pub unsafe extern "C" fn guarded_close_np(fd: c_int, guard: *const GuardId) -> c_int {
    // SAFETY: null or readable, per the caller.
    let Some(&id) = (unsafe { guard.as_ref() }) else {
        return fail(libc::EFAULT);
    };
    {
        let mut guards = Guards::lock();
        // SAFETY: an integer descriptor, whose flags are only read.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return fail(libc::EBADF);
        }
        match guards.get(fd) {
            None => return fail(libc::EINVAL),
            Some(current) if current.id != id => return fail(libc::EPERM),
            Some(_) => guards.set(fd, None),
        }
    }
    // SAFETY: the caller's descriptor, which it asked to have closed.
    unsafe { crate::net::descriptor::close(fd) }
}

fn fail(error: c_int) -> c_int {
    crate::errno::set(error);
    -1
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "change_fdguard_np" => change_fdguard_np,
        "guarded_close_np" => guarded_close_np,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::{null, null_mut};

    const ID: GuardId = 0x1234;
    const ATTRIBUTES: u32 = GUARD_CLOSE | GUARD_DUP;

    fn descriptor() -> c_int {
        // SAFETY: a NUL-terminated device path opened without O_CREAT.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(fd >= 0);
        fd
    }

    unsafe fn guard(fd: c_int) -> c_int {
        unsafe { change_fdguard_np(fd, null(), 0, &ID, ATTRIBUTES, null_mut()) }
    }

    #[test]
    fn a_guarded_descriptor_closes_only_with_its_guard() {
        let fd = descriptor();
        unsafe {
            assert_eq!(guard(fd), 0);
            assert_eq!(guarded_close_np(fd, &(ID + 1)), -1);
            assert_eq!(crate::errno::get(), libc::EPERM);
            assert_eq!(guarded_close_np(fd, &ID), 0);
        }
    }

    #[test]
    fn removing_a_guard_needs_the_guard_it_has() {
        let fd = descriptor();
        unsafe {
            assert_eq!(guard(fd), 0);
            let wrong = ID + 1;
            let rc = change_fdguard_np(fd, &wrong, ATTRIBUTES, null(), 0, null_mut());
            assert_eq!((rc, crate::errno::get()), (-1, libc::EPERM));
            let rc = change_fdguard_np(fd, null(), 0, null(), 0, null_mut());
            assert_eq!((rc, crate::errno::get()), (-1, libc::EINVAL));
            let rc = change_fdguard_np(fd, &ID, ATTRIBUTES, null(), 0, null_mut());
            assert_eq!(rc, 0);
            assert_eq!(crate::net::descriptor::close(fd), 0);
        }
    }

    #[test]
    fn a_guard_must_forbid_duplication() {
        let fd = descriptor();
        unsafe {
            let rc = change_fdguard_np(fd, null(), 0, &ID, GUARD_CLOSE, null_mut());
            assert_eq!((rc, crate::errno::get()), (-1, libc::EINVAL));
            assert_eq!(crate::net::descriptor::close(fd), 0);
        }
    }
}
