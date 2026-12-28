//! POSIX named semaphores, whose names are escaped as [`crate::shm`]'s are:
//! Darwin takes a `/` inside one and glibc does not.
//!
//! `sem_open` is declared by the runtime above, beside `open`.

#![cfg(not(target_os = "macos"))]

use std::ffi::{c_char, c_int};

/// `int sem_unlink(const char *)`
///
/// # Safety
///
/// `name` is null or a NUL-terminated string.
pub unsafe extern "C" fn sem_unlink(name: *const c_char) -> c_int {
    // SAFETY: by contract.
    let Some(name) = (unsafe { crate::shm::host_name(name) }) else {
        return -1;
    };
    // SAFETY: a live NUL-terminated name.
    unsafe { libc::sem_unlink(name.as_ptr()) }
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "sem_unlink" => sem_unlink,
    }
}
