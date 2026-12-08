//! The Seatbelt entry points a program confines itself with.
//!
//! A profile is refused: passed through to a Mac's own `libsandbox` it
//! confines this runtime with rules written for the guest's paths, which
//! breaks the runtime itself, and no other host has Seatbelt at all.
//!
//! Supporting them means bridging a profile to the host's own confinement:
//! on a Mac, `sandbox_init_with_parameters` itself with path parameters such
//! as `ALLOWED_DIR` rewritten to their host paths in the prefix; on Linux, a
//! seccomp filter (with Landlock for paths) assembled from the profile's rules.

use std::ffi::{c_char, c_int};

use static_init::dynamic;

/// Report success without confining anything. Named so that setting it says
/// why it is not the default.
pub const UNSAFE_VAR: &str = "ROSEMARY_DISABLE_SANDBOX_SUPPORT_WARNING_THIS_IS_UNSAFE";

#[dynamic]
static UNENFORCED: bool = std::env::var_os(UNSAFE_VAR).is_some_and(|v| !v.is_empty() && v != "0");

/// Refuse a profile, or with [`UNSAFE_VAR`] set, warn and pretend.
///
/// # Safety
///
/// `errorbuf` is null or writable.
unsafe fn confine(entry: &str, errorbuf: *mut *mut c_char) -> c_int {
    if *UNENFORCED {
        eprintln!(
            "rosemary: WARNING: {entry} reported success WITHOUT CONFINING ANYTHING because \
             {UNSAFE_VAR} is set. This process runs without the sandbox it asked for; do not \
             open untrusted content with it."
        );
        return 0;
    }
    let message = c"sandbox profiles are not supported by Rosemary";
    eprintln!(
        "rosemary: {entry}: refused - {}; set {UNSAFE_VAR}=1 to run unconfined",
        message.to_string_lossy()
    );
    if !errorbuf.is_null() {
        // SAFETY: a C string literal; the copy is the caller's to give to
        // `sandbox_free_error`.
        unsafe { errorbuf.write(libc::strdup(message.as_ptr())) };
    }
    -1
}

/// `int sandbox_init(const char *profile, uint64_t flags, char **errorbuf)`.
///
/// # Safety
///
/// As [`confine`].
pub unsafe extern "C" fn sandbox_init(
    _profile: *const c_char,
    _flags: u64,
    errorbuf: *mut *mut c_char,
) -> c_int {
    unsafe { confine("sandbox_init", errorbuf) }
}

/// `int sandbox_init_with_parameters(const char *profile, uint64_t flags,
/// const char *const parameters[], char **errorbuf)`.
///
/// # Safety
///
/// As [`confine`].
pub unsafe extern "C" fn sandbox_init_with_parameters(
    _profile: *const c_char,
    _flags: u64,
    _parameters: *const *const c_char,
    errorbuf: *mut *mut c_char,
) -> c_int {
    unsafe { confine("sandbox_init_with_parameters", errorbuf) }
}

/// `void sandbox_free_error(char *errorbuf)`, for the messages made above.
///
/// # Safety
///
/// `errorbuf` is null or a message one of these entry points made.
pub unsafe extern "C" fn sandbox_free_error(errorbuf: *mut c_char) {
    // SAFETY: allocated by `strdup` in `confine`.
    unsafe { libc::free(errorbuf.cast()) };
}

exports::exports! {
    functions in crate::library::SYSTEM_SANDBOX {
        "sandbox_init" => sandbox_init,
        "sandbox_init_with_parameters" => sandbox_init_with_parameters,
        "sandbox_free_error" => sandbox_free_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_is_refused_with_a_message_to_free() {
        if *UNENFORCED {
            return;
        }
        let mut error = std::ptr::null_mut();
        // SAFETY: a C string profile and a writable out-parameter.
        let rc = unsafe {
            sandbox_init_with_parameters(c"(version 1)".as_ptr(), 0, std::ptr::null(), &mut error)
        };
        assert_eq!(rc, -1);
        assert!(!error.is_null());
        // SAFETY: the message just made.
        let text = unsafe { std::ffi::CStr::from_ptr(error) };
        assert!(text.to_bytes().starts_with(b"sandbox profiles"));
        unsafe { sandbox_free_error(error) };
    }
}
